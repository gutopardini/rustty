use std::ffi::{CStr, OsStr};
use std::mem::{MaybeUninit, size_of};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use nix::unistd::{Uid, User};

use crate::agent::Agent;

pub(crate) mod claude;
pub(crate) mod glass;
pub(crate) mod window_drag;

pub(crate) fn terminal_caption(
    cwd: &Path, home: Option<&Path>, agent: Option<Agent>, label: Option<&str>, title: &str,
) -> String {
    if let Some(label) = label {
        return label.to_owned();
    }
    let subject = agent.map(Agent::name).unwrap_or("Rustty");
    if !matches!(title, "" | "shell") && title != subject && shell_title_directory(title).is_none() {
        return crate::tabs::display_title(title).to_owned();
    }
    match home.and_then(|home| cwd.strip_prefix(home).ok()) {
        Some(relative) if relative.as_os_str().is_empty() => format!("{subject} — ~"),
        Some(relative) => format!("{subject} — ~/{}", relative.display()),
        None => format!("{subject} — {}", cwd.display()),
    }
}

pub(crate) fn tab_caption(title: &str, agent: Option<Agent>) -> &str {
    let fallback = agent.map(Agent::name).unwrap_or("Rustty");
    if matches!(title, "" | "shell") {
        return fallback;
    }
    if let Some(directory) = shell_title_directory(title) {
        if agent.is_some() || directory == "~" {
            return fallback;
        }
        return Path::new(directory).file_name().and_then(|part| part.to_str()).unwrap_or(fallback);
    }
    title
}

fn shell_title_directory(title: &str) -> Option<&str> {
    let (host, directory) = title.split_once(':')?;
    (host.contains('@') && !host.contains(char::is_whitespace) && directory.starts_with(['/', '~']))
        .then_some(directory)
}

pub(crate) fn login_shell() -> String {
    User::from_uid(Uid::current())
        .ok()
        .flatten()
        .and_then(|user| user.shell.into_os_string().into_string().ok())
        .filter(|shell| !shell.is_empty())
        .unwrap_or_else(|| "/bin/zsh".to_owned())
}

pub(crate) fn process_cwd(pid: i32) -> Option<PathBuf> {
    let info: libc::proc_vnodepathinfo = process_info(pid, libc::PROC_PIDVNODEPATHINFO)?;
    let path = info.pvi_cdir.vip_path;
    // libc represents this C character array as nested arrays of 32 bytes.
    let bytes = unsafe { std::slice::from_raw_parts(path.as_ptr().cast::<u8>(), size_of_val(&path)) };
    let path = CStr::from_bytes_until_nul(bytes).ok()?.to_bytes();
    (!path.is_empty()).then(|| PathBuf::from(OsStr::from_bytes(path)))
}

pub(crate) fn group_members(group: i32) -> [i32; 64] {
    let mut pids = [0; 64];
    // libproc fills at most the size of the buffer and leaves unused entries zero.
    unsafe { libc::proc_listpgrppids(group, pids.as_mut_ptr().cast(), size_of_val(&pids) as _) };
    pids
}

pub(crate) fn parent_pid(pid: i32) -> Option<i32> {
    let info: libc::proc_bsdinfo = process_info(pid, libc::PROC_PIDTBSDINFO)?;
    i32::try_from(info.pbi_ppid).ok()
}

pub(crate) fn process_command(pid: i32) -> Option<(PathBuf, Vec<u8>)> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut size = 0;
    let result = unsafe {
        libc::sysctl(mib.as_mut_ptr(), 3, std::ptr::null_mut(), &mut size, std::ptr::null_mut(), 0)
    };
    if result != 0 || size == 0 {
        return None;
    }
    let mut buffer = vec![0u8; size];
    let result = unsafe {
        libc::sysctl(mib.as_mut_ptr(), 3, buffer.as_mut_ptr().cast(), &mut size, std::ptr::null_mut(), 0)
    };
    if result != 0 {
        return None;
    }
    parse_process_command(buffer.get(..size)?)
}

fn parse_process_command(data: &[u8]) -> Option<(PathBuf, Vec<u8>)> {
    // KERN_PROCARGS2 stores argc, the executable path, NUL padding, argv and then envp.
    let argc = i32::from_ne_bytes(data.get(..4)?.try_into().ok()?);
    if argc <= 0 {
        return None;
    }
    let payload = data.get(4..)?;
    let executable = CStr::from_bytes_until_nul(payload).ok()?.to_bytes();
    let rest = payload.get(executable.len() + 1..)?;
    let first = rest.iter().position(|byte| *byte != 0)?;
    let argv = &rest[first..];
    let end = argv
        .iter()
        .enumerate()
        .filter(|(_, byte)| **byte == 0)
        .nth(argc.min(12) as usize - 1)?
        .0;
    Some((PathBuf::from(OsStr::from_bytes(executable)), argv[..end].to_vec()))
}

fn process_info<T>(pid: i32, flavor: libc::c_int) -> Option<T> {
    let mut info = MaybeUninit::<T>::uninit();
    let size = size_of::<T>();
    // The caller pairs the libproc flavor with its corresponding C struct.
    let result = unsafe { libc::proc_pidinfo(pid, flavor, 0, info.as_mut_ptr().cast(), size as _) };
    (result as usize == size).then(|| unsafe { info.assume_init() })
}

#[cfg(test)]
mod tests {
    #[test]
    fn caption_tracks_the_directory_and_prioritizes_a_custom_label() {
        use std::path::Path;
        use crate::agent::Agent;

        let home = Path::new("/Users/example");
        let project = home.join("projetos/rustty");
        assert_eq!(super::terminal_caption(&project, Some(home), None, None, "user@mac:~/projetos/rustty"), "Rustty — ~/projetos/rustty");
        assert_eq!(super::terminal_caption(home, Some(home), Some(Agent::Codex), None, "shell"), "Codex — ~");
        assert_eq!(super::terminal_caption(&project, Some(home), None, Some("Review"), "shell"), "Review");
        assert_eq!(super::terminal_caption(&project, Some(home), Some(Agent::Codex), None, "Review the package"), "Review the package");
    }

    #[test]
    fn tab_caption_shortens_shell_titles_and_preserves_agent_subjects() {
        use crate::agent::Agent;

        assert_eq!(super::tab_caption("shell", None), "Rustty");
        assert_eq!(super::tab_caption("user@mac:~", None), "Rustty");
        assert_eq!(super::tab_caption("user@mac:~/projetos/rustty", None), "rustty");
        assert_eq!(super::tab_caption("user@mac:~/projetos/rustty", Some(Agent::Codex)), "Codex");
        assert_eq!(super::tab_caption("Review Rustty", Some(Agent::Codex)), "Review Rustty");
    }

    #[test]
    fn process_command_excludes_environment() {
        let mut data = 2i32.to_ne_bytes().to_vec();
        data.extend(b"/bin/zsh\0\0zsh\0-c\0TOKEN=secret\0");
        let (executable, argv) = super::parse_process_command(&data).unwrap();
        assert_eq!(executable, std::path::Path::new("/bin/zsh"));
        assert_eq!(argv, b"zsh\0-c");
    }

    #[test]
    fn reports_the_current_process_directory() {
        let cwd = super::process_cwd(std::process::id() as i32).expect("process cwd");
        assert_eq!(cwd.canonicalize().unwrap(), std::env::current_dir().unwrap().canonicalize().unwrap());
    }
}
