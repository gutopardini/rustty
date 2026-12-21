//! Puts shells and launched desktop apps in their own user scopes when systemd is available.

use std::ffi::OsStr;
use std::fmt::Write as _;
use std::io;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static NEXT_SCOPE: AtomicU64 = AtomicU64::new(0);
const TIMEOUT: Duration = Duration::from_millis(900);

pub(crate) fn enabled() -> bool {
    std::env::var_os("RUSTTY_SYSTEMD_SCOPE").as_deref() != Some(std::ffi::OsStr::new("0"))
        && Path::new("/run/systemd/system").is_dir()
}

const DEFAULT_TAB_SLICE: &str = "background.slice";

fn tab_slice() -> String {
    std::env::var("RUSTTY_TAB_SLICE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_TAB_SLICE.to_string())
}

/// The child is still blocked before exec, with no descendants.
pub(crate) fn separate(pid: i32) -> io::Result<()> {
    let serial = NEXT_SCOPE.fetch_add(1, Ordering::Relaxed);
    let unit = format!("rustty-{}-{pid}-{serial}.scope", std::process::id());
    let pid_arg = pid.to_string();
    let slice = tab_slice();
    let deadline = Instant::now() + TIMEOUT;
    let mut request = Command::new("busctl")
        .args([
            "--user",
            "--timeout=800ms",
            "call",
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
            "StartTransientUnit",
            "ssa(sv)a(sa(sv))",
            &unit,
            "fail",
            "3",
            "Description",
            "s",
            "Rustty terminal session",
            "Slice",
            "s",
            &slice,
            "PIDs",
            "au",
            "1",
            &pid_arg,
            "0",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;

    loop {
        match request.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return Err(io::Error::other("systemd refused the tab scope"));
                }
                break;
            }
            Ok(None) => {}
            Err(err) => {
                let _ = request.kill();
                let _ = request.wait();
                return Err(err);
            }
        }
        if Instant::now() >= deadline {
            let _ = request.kill();
            let _ = request.wait();
            return Err(io::Error::new(io::ErrorKind::TimedOut, "systemd timed out creating the scope"));
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    // The call returns when the job is queued; wait for the real migration.
    let cgroup_path = format!("/proc/{pid}/cgroup");
    loop {
        let cgroup = std::fs::read_to_string(&cgroup_path)?;
        if cgroup.lines().any(|line| line.rsplit('/').next() == Some(unit.as_str())) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "scope was not applied in time"));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Launches an external command inside its own transient `app.slice` systemd scope
/// before `exec`, preventing spawned desktop apps (and their zygote/child trees)
/// from inheriting Rustty's own scope. Always waits on the launcher child to reap it.
/// When `activation_token` is present, propagates it via `XDG_ACTIVATION_TOKEN` and
/// `DESKTOP_STARTUP_ID` so the target app receives focus immediately under Wayland/X11.
pub(crate) fn launch_app(
    desktop_id: Option<&str>,
    program: &OsStr,
    args: &[&OsStr],
    activation_token: Option<&str>,
) -> io::Result<ExitStatus> {
    if enabled() {
        let serial = NEXT_SCOPE.fetch_add(1, Ordering::Relaxed);
        let unit = app_unit_name(desktop_id, std::process::id(), serial);
        let mut cmd = Command::new("systemd-run");
        cmd.args([
            "--user",
            "--scope",
            "--collect",
            "--quiet",
            "--slice=app.slice",
            "--description=Application launched by rustty",
        ])
        .arg(format!("--unit={unit}"))
        .arg("--")
        .arg(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
        apply_activation_env(&mut cmd, activation_token);
        match cmd.spawn() {
            Ok(mut child) => return child.wait(),
            Err(err) => {
                tracing::debug!(%err, "systemd-run unavailable; launching app directly");
            }
        }
    }

    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    apply_activation_env(&mut cmd, activation_token);
    let mut child = cmd.spawn()?;
    child.wait()
}

fn apply_activation_env(cmd: &mut Command, token: Option<&str>) {
    if let Some(token) = token.filter(|t| !t.is_empty()) {
        cmd.env("XDG_ACTIVATION_TOKEN", token);
        cmd.env("DESKTOP_STARTUP_ID", token);
    } else {
        cmd.env_remove("XDG_ACTIVATION_TOKEN");
        cmd.env_remove("DESKTOP_STARTUP_ID");
    }
}

/// Builds an XDG-compliant systemd scope name (`app-rustty-<escaped-id>-<rand>.scope`)
/// when a desktop ID is known, or a neutral `rustty-open-<pid>-<serial>.scope` otherwise.
fn app_unit_name(desktop_id: Option<&str>, pid: u32, serial: u64) -> String {
    if let Some(id) = desktop_id {
        let stem = id.strip_suffix(".desktop").unwrap_or(id).trim();
        if !stem.is_empty() {
            let escaped = escape_unit_name(stem);
            let unit = format!("app-rustty-{escaped}-{pid}x{serial}.scope");
            if unit.len() <= 250 {
                return unit;
            }
        }
    }
    format!("rustty-open-{pid}-{serial}.scope")
}

/// Escapes a string using systemd unit-name rules (`systemd-escape`).
fn escape_unit_name(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for (idx, b) in raw.bytes().enumerate() {
        let safe = b.is_ascii_alphanumeric() || matches!(b, b':' | b'_') || (b == b'.' && idx > 0);
        if safe {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "\\x{b:02x}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_systemd_unit_names() {
        assert_eq!(escape_unit_name("google-chrome"), r"google\x2dchrome");
        assert_eq!(escape_unit_name("com.google.Chrome"), "com.google.Chrome");
        assert_eq!(escape_unit_name("org.gnome.TextEditor"), "org.gnome.TextEditor");
        assert_eq!(escape_unit_name("sublime_text"), "sublime_text");
        assert_eq!(escape_unit_name(".hidden"), r"\x2ehidden");
        assert_eq!(escape_unit_name("my app+1"), r"my\x20app\x2b1");
    }

    #[test]
    fn formats_app_unit_names_per_xdg_spec() {
        assert_eq!(
            app_unit_name(Some("google-chrome.desktop"), 42, 7),
            r"app-rustty-google\x2dchrome-42x7.scope"
        );
        assert_eq!(
            app_unit_name(Some("com.google.Chrome.desktop"), 42, 7),
            "app-rustty-com.google.Chrome-42x7.scope"
        );
        assert_eq!(app_unit_name(None, 42, 7), "rustty-open-42-7.scope");
        assert_eq!(app_unit_name(Some(""), 42, 7), "rustty-open-42-7.scope");
    }

    #[test]
    fn launch_app_isolates_child_in_app_slice_scope() {
        if !enabled() {
            return;
        }
        let available = Command::new("systemd-run")
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !available {
            return;
        }

        let out_path = std::env::temp_dir().join(format!(
            "rustty-scope-test-{}-{}.txt",
            std::process::id(),
            NEXT_SCOPE.load(Ordering::Relaxed)
        ));
        let script = format!(
            "cat /proc/self/cgroup > '{0}'; printf '%s|%s' \"$XDG_ACTIVATION_TOKEN\" \"$DESKTOP_STARTUP_ID\" > '{0}.env'",
            out_path.display()
        );
        let status = launch_app(
            Some("google-chrome.desktop"),
            OsStr::new("sh"),
            &[OsStr::new("-c"), OsStr::new(&script)],
            Some("tok-test-123"),
        )
        .expect("launch_app");
        let cgroup = std::fs::read_to_string(&out_path).unwrap_or_default();
        let env_out = std::fs::read_to_string(format!("{}.env", out_path.display())).unwrap_or_default();
        let _ = std::fs::remove_file(&out_path);
        let _ = std::fs::remove_file(format!("{}.env", out_path.display()));

        assert!(status.success(), "sh exited with {status}");
        assert_eq!(env_out, "tok-test-123|tok-test-123");
        let expected_prefix = format!("/app.slice/app-rustty-google\\x2dchrome-{}x", std::process::id());
        assert!(
            cgroup.lines().any(|line| line.contains(&expected_prefix) && line.ends_with(".scope")),
            "expected child cgroup to contain {expected_prefix}*.scope, got: {cgroup:?}"
        );
    }

    #[test]
    fn separate_places_tab_scope_in_background_slice() {
        if !enabled() {
            return;
        }
        let mut child = Command::new("sleep")
            .arg("5")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep");
        let pid = child.id() as i32;
        let res = separate(pid);
        let cgroup = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap_or_default();
        let _ = child.kill();
        let _ = child.wait();
        res.expect("separate");

        let expected_slice = format!("/{}/rustty-{}-{pid}-", tab_slice(), std::process::id());
        assert!(
            cgroup.lines().any(|line| line.contains(&expected_slice) && line.ends_with(".scope")),
            "expected child cgroup to contain {expected_slice}*.scope, got: {cgroup:?}"
        );
    }
}
