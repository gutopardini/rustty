//! Identifies the foreground program of each PTY, without depending on the OSC title.

#[cfg(any(target_os = "linux", test))]
use std::collections::VecDeque;
#[cfg(any(target_os = "linux", test))]
use std::io::Read;
use std::path::Path;

use crate::color::Rgb;

pub const ICON_BASE: u32 = 0x11_0000;
pub const SETTINGS_ICON: u32 = ICON_BASE + 6;
pub const RUSTTY_ICON: u32 = ICON_BASE + 7;
pub const ICON_COUNT: u32 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Agent {
    Claude,
    Codex,
    Kiro,
    Antigravity,
    Cursor,
    Grok,
}

impl Agent {
    pub const fn icon(self) -> u32 {
        ICON_BASE + self as u32
    }

    pub const fn name(self) -> &'static str {
        match self {
            Agent::Claude => "Claude",
            Agent::Codex => "Codex",
            Agent::Kiro => "Kiro",
            Agent::Antigravity => "Antigravity",
            Agent::Cursor => "Cursor",
            Agent::Grok => "Grok",
        }
    }

    /// Dominant brand color sampled from each agent's SVG icon, shared with AI Limits and tab status bars.
    pub const fn color(self) -> Rgb {
        match self {
            Agent::Claude => Rgb::new(0xD9, 0x77, 0x57),      // claude.svg (#D97757)
            Agent::Codex => Rgb::new(0x7A, 0x9D, 0xFF),       // codex.svg (#7A9DFF)
            Agent::Antigravity => Rgb::new(0x31, 0x86, 0xFF), // antigravity.svg (#3186FF)
            Agent::Cursor => Rgb::new(0x9E, 0xA6, 0xB2),      // cursor.svg metallic silver
            Agent::Grok => Rgb::new(0xF4, 0xF4, 0xF5),        // grok.svg light mark
            Agent::Kiro => Rgb::new(0x9B, 0x5C, 0xFF),        // kiro.svg (#9B5CFF)
        }
    }
}

/// Inspects only the process group that owns the terminal.
pub fn foreground(group: i32, shell: i32) -> Option<Agent> {
    if group <= 0 {
        return None;
    }
    #[cfg(target_os = "linux")]
    return foreground_in(Path::new("/proc"), group, shell);
    #[cfg(target_os = "macos")]
    return foreground_macos(group, shell);
}

#[cfg(target_os = "macos")]
fn foreground_macos(group: i32, shell: i32) -> Option<Agent> {
    let identify_pid = |pid| {
        let (executable, command) = crate::macos::process_command(pid)?;
        identify(&command, Some(&executable))
    };
    if let Some(agent) = identify_pid(group) {
        return Some(agent);
    }
    for pid in crate::macos::group_members(group) {
        if pid > 0 && pid != group
            && let Some(agent) = identify_pid(pid)
        {
            return Some(agent);
        }
    }
    let mut current = group;
    let mut agent = None;
    for _ in 0..32 {
        if current == shell {
            return agent;
        }
        let parent = crate::macos::parent_pid(current)?;
        if parent <= 1 || parent == current {
            break;
        }
        current = parent;
        if current != shell {
            agent = agent.or_else(|| identify_pid(current));
        }
    }
    None
}

#[cfg(any(target_os = "linux", test))]
fn foreground_in(proc_root: &Path, group: i32, shell: i32) -> Option<Agent> {
    let mut queue = VecDeque::from([group]);
    let mut visited = 0;
    while let Some(pid) = queue.pop_front() {
        visited += 1;
        if visited > 64 {
            break;
        }
        let path = proc_root.join(pid.to_string());
        if pid != group && process_group(&path) != Some(group) {
            continue;
        }
        if let Some(agent) = identify_process(&path) {
            return Some(agent);
        }
        let children = path.join("task").join(pid.to_string()).join("children");
        if let Ok(children) = std::fs::read_to_string(children) {
            queue.extend(children.split_whitespace().filter_map(|pid| pid.parse::<i32>().ok()));
        }
    }
    // An agent can hand the PTY to a subprocess in another group for a moment.
    // Ancestors count only when the chain reaches this tab's shell.
    let mut current = group;
    let mut ancestor_agent = None;
    for _ in 0..32 {
        let path = proc_root.join(current.to_string());
        ancestor_agent = ancestor_agent.or_else(|| identify_process(&path));
        if current == shell {
            return ancestor_agent;
        }
        let Some(parent) = process_parent(&path) else { break };
        if parent <= 1 || parent == current {
            break;
        }
        current = parent;
    }
    None
}

#[cfg(any(target_os = "linux", test))]
fn identify_process(path: &Path) -> Option<Agent> {
    let mut command = Vec::new();
    if let Ok(file) = std::fs::File::open(path.join("cmdline")) {
        let _ = file.take(16 * 1024).read_to_end(&mut command);
    }
    let exe = std::fs::read_link(path.join("exe")).ok();
    identify(&command, exe.as_deref())
}

#[cfg(any(target_os = "linux", test))]
fn stat_field(path: &Path, field: usize) -> Option<i32> {
    let stat = std::fs::read_to_string(path.join("stat")).ok()?;
    // The name in parentheses can contain spaces and further parentheses.
    stat.rsplit_once(')')?.1.split_whitespace().nth(field)?.parse().ok()
}

#[cfg(any(target_os = "linux", test))]
fn process_parent(path: &Path) -> Option<i32> {
    stat_field(path, 1)
}

#[cfg(any(target_os = "linux", test))]
fn process_group(path: &Path) -> Option<i32> {
    stat_field(path, 2)
}

fn identify(command: &[u8], exe: Option<&Path>) -> Option<Agent> {
    let args: Vec<&str> = command.split(|byte| *byte == 0)
        .filter_map(|part| std::str::from_utf8(part).ok())
        .filter(|part| !part.is_empty())
        .take(12)
        .collect();
    let executable = args.first().copied().unwrap_or("");
    let name = basename(executable);
    let exe = exe.map(Path::to_string_lossy).unwrap_or_default();
    if is_grok_host(name, &exe) {
        return Some(Agent::Grok);
    }
    let direct = match name {
        "claude" | "claude-code" => Some(Agent::Claude),
        "codex" | "codex.js" | "codex-cli" => Some(Agent::Codex),
        "kiro" | "kiro-cli" | "kiro-cli.bin" | "kiro-cli-chat" => Some(Agent::Kiro),
        "agy" | "antigravity" | "antigravity-cli" => Some(Agent::Antigravity),
        "cursor" | "cursor-agent" | "cursor-cli" => Some(Agent::Cursor),
        _ => None,
    };
    if direct.is_some() {
        return direct;
    }
    if exe.contains("/.local/share/claude/versions/") {
        return Some(Agent::Claude);
    }
    let cursor_binary = exe.contains("/cursor-agent/") || basename(&exe) == "cursor-agent";
    if name == "agent" && (cursor_binary || args.iter().skip(1).any(|arg| arg.contains("/cursor-agent/"))) {
        return Some(Agent::Cursor);
    }
    // Some installers use Node or a shell to launch the real file.
    if matches!(name, "node" | "nodejs" | "bun" | "bash" | "sh") {
        for arg in args.iter().skip(1).take(5).filter(|arg| arg.contains('/')) {
            let lower = arg.to_ascii_lowercase();
            let filename = basename(&lower);
            if lower.contains("/@anthropic-ai/claude-code/") || filename == "claude-code" {
                return Some(Agent::Claude);
            }
            if lower.contains("/@openai/codex/") || matches!(filename, "codex.js" | "codex") {
                return Some(Agent::Codex);
            }
            if matches!(filename, "kiro-cli" | "kiro-cli.bin") {
                return Some(Agent::Kiro);
            }
            if matches!(filename, "agy" | "antigravity-cli") {
                return Some(Agent::Antigravity);
            }
            if lower.contains("/.grok/") || filename == "grok" || filename.starts_with("agent-host") {
                return Some(Agent::Grok);
            }
            if lower.contains("/cursor-agent/") || matches!(filename, "cursor-agent" | "cursor") {
                return Some(Agent::Cursor);
            }
        }
    }
    None
}

fn basename(value: &str) -> &str {
    value.rsplit('/').next().unwrap_or(value).trim_start_matches('-')
}

/// The unified Grok Build binary is `grok` / `agent-host`. `agent` and `cursor-agent`
/// are the same file when the resolved executable lives under `~/.grok`.
fn is_grok_host(name: &str, exe: &str) -> bool {
    matches!(name, "grok" | "agent-host")
        || exe.contains("/.grok/")
        || basename(exe).starts_with("agent-host")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_real_cli_names_and_wrappers_without_matching_prompt_text() {
        for (cmd, expected) in [
            (b"claude\0".as_slice(), Agent::Claude),
            (b"/usr/bin/node\0/opt/@openai/codex/bin/codex.js\0".as_slice(), Agent::Codex),
            (b"/home/me/.local/bin/kiro-cli.bin\0chat\0".as_slice(), Agent::Kiro),
            (b"agy\0".as_slice(), Agent::Antigravity),
            (b"/home/me/.local/bin/agent\0--use-system-ca\0/home/me/.local/share/cursor-agent/versions/v/index.js\0".as_slice(), Agent::Cursor),
            (b"grok\0".as_slice(), Agent::Grok),
            (b"/home/me/.local/bin/cursor-agent\0".as_slice(), Agent::Cursor),
        ] {
            assert_eq!(identify(cmd, None), Some(expected), "{cmd:?}");
        }
        let host = Path::new("/home/me/.grok/downloads/agent-host-2.0.13-linux-x86_64");
        assert_eq!(identify(b"/home/me/.local/bin/grok\0", Some(host)), Some(Agent::Grok));
        assert_eq!(identify(b"/home/me/.local/bin/agent\0", Some(host)), Some(Agent::Grok));
        assert_eq!(identify(b"/home/me/.local/bin/cursor-agent\0", Some(host)), Some(Agent::Grok));
        assert_eq!(identify(b"git\0commit\0-m\0use codex\0", None), None);
        assert_eq!(identify(b"agent\0", None), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn recognizes_an_agent_in_a_real_foreground_process_group() {
        use std::os::unix::process::CommandExt;
        let mut child = std::process::Command::new("/bin/sleep")
            .arg0("codex")
            .arg("5")
            .process_group(0)
            .spawn()
            .unwrap();
        let result = foreground(child.id() as i32, std::process::id() as i32);
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(result, Some(Agent::Codex));
    }

    #[test]
    fn reads_only_children_in_the_foreground_process_group() {
        let root = std::env::temp_dir().join(format!("rustty-agent-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        fn process(root: &Path, pid: i32, parent: i32, group: i32, cmd: &[u8], children: &str) {
            let path = root.join(pid.to_string());
            std::fs::create_dir_all(path.join("task").join(pid.to_string())).unwrap();
            std::fs::write(path.join("stat"), format!("{pid} (a process) S {parent} {group} 1 0 0")).unwrap();
            std::fs::write(path.join("cmdline"), cmd).unwrap();
            std::fs::write(path.join("task").join(pid.to_string()).join("children"), children).unwrap();
        }
        process(&root, 10, 1, 10, b"bash\0", "11 12");
        process(&root, 11, 10, 11, b"claude\0", "");
        process(&root, 12, 10, 10, b"codex\0", "");
        assert_eq!(foreground_in(&root, 10, 10), Some(Agent::Codex));
        process(&root, 15, 10, 15, b"claude\0", "20");
        process(&root, 20, 15, 20, b"bash\0", "");
        assert_eq!(foreground_in(&root, 20, 10), Some(Agent::Claude));
        assert_eq!(foreground_in(&root, 20, 99), None);
        std::fs::remove_dir_all(root).unwrap();
    }
}
