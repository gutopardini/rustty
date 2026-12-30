//! Identifies the foreground program of each PTY, without depending on the OSC title.

#[cfg(any(target_os = "linux", test))]
use std::collections::VecDeque;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::color::Rgb;

pub const ICON_BASE: u32 = 0x11_0000;
pub const SETTINGS_ICON: u32 = ICON_BASE + 6;
pub const RUSTTY_ICON: u32 = ICON_BASE + 7;
pub const ICON_COUNT: u32 = 8;

/// Distinct colors assigned sequentially to tabs with running agents in robot icon mode.
pub const ROBOT_PALETTE: [Rgb; 12] = [
    Rgb::new(0xEA, 0x7D, 0x4B), // Coral Orange
    Rgb::new(0x7B, 0x9B, 0xFF), // Periwinkle Blue
    Rgb::new(0x38, 0xBD, 0xF8), // Sky Blue
    Rgb::new(0xA8, 0x6B, 0xFF), // Vivid Violet
    Rgb::new(0x34, 0xD3, 0x99), // Mint Emerald
    Rgb::new(0xFB, 0xBF, 0x24), // Warm Amber
    Rgb::new(0xF4, 0x72, 0xB6), // Rose Pink
    Rgb::new(0x22, 0xD3, 0xEE), // Bright Cyan
    Rgb::new(0xA3, 0xE6, 0x35), // Lime
    Rgb::new(0xFB, 0x71, 0x85), // Coral Red
    Rgb::new(0x81, 0x8C, 0xF8), // Indigo
    Rgb::new(0x2D, 0xD4, 0xBF), // Teal
];

pub const fn robot_color(index: u8) -> Rgb {
    ROBOT_PALETTE[(index as usize) % ROBOT_PALETTE.len()]
}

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
    foreground_process(group, shell).map(|(agent, _)| agent)
}

/// Returns the foreground AI CLI agent along with the PID of the matching process.
pub fn foreground_process(group: i32, shell: i32) -> Option<(Agent, i32)> {
    if group <= 0 {
        return None;
    }
    #[cfg(target_os = "linux")]
    return foreground_in(Path::new("/proc"), group, shell);
    #[cfg(target_os = "macos")]
    return foreground_macos(group, shell);
}

#[cfg(target_os = "macos")]
fn foreground_macos(group: i32, shell: i32) -> Option<(Agent, i32)> {
    let identify_pid = |pid| {
        let (executable, command) = crate::macos::process_command(pid)?;
        identify(&command, Some(&executable))
    };
    if let Some(agent) = identify_pid(group) {
        return Some((agent, group));
    }
    for pid in crate::macos::group_members(group) {
        if pid > 0 && pid != group
            && let Some(agent) = identify_pid(pid)
        {
            return Some((agent, pid));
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
            agent = agent.or_else(|| identify_pid(current).map(|a| (a, current)));
        }
    }
    None
}

#[cfg(any(target_os = "linux", test))]
fn foreground_in(proc_root: &Path, group: i32, shell: i32) -> Option<(Agent, i32)> {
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
            return Some((agent, pid));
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
        ancestor_agent = ancestor_agent.or_else(|| identify_process(&path).map(|a| (a, current)));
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

/// Best-effort discovery of the active resumable session/conversation ID for an agent process.
pub fn session_id(agent: Agent, agent_pid: i32, group: i32, cwd: Option<&Path>) -> Option<String> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut pids = Vec::with_capacity(4);
    if agent_pid > 0 {
        pids.push(agent_pid);
    }
    if group > 0 && group != agent_pid {
        pids.push(group);
    }
    #[cfg(target_os = "linux")]
    if agent_pid > 0 {
        let children_path = format!("/proc/{agent_pid}/task/{agent_pid}/children");
        if let Ok(children) = std::fs::read_to_string(children_path) {
            for child in children.split_whitespace().filter_map(|s| s.parse::<i32>().ok()) {
                if child > 0 && !pids.contains(&child) && pids.len() < 8 {
                    pids.push(child);
                }
            }
        }
    }
    let found = match agent {
        Agent::Claude => home
            .as_deref()
            .and_then(|h| claude_session_from_pid_files(h, &pids, cwd))
            .or_else(|| cmdline_resume_id(&pids, &["--resume", "-r"]))
            .or_else(|| {
                home.as_deref()
                    .zip(cwd)
                    .and_then(|(h, dir)| claude_session_from_cwd(h, dir))
            }),
        Agent::Codex => {
            #[cfg(target_os = "linux")]
            let from_fd = codex_session_from_fds(&pids);
            #[cfg(not(target_os = "linux"))]
            let from_fd: Option<String> = None;
            from_fd
                .or_else(|| cmdline_codex_resume_id(&pids))
                .or_else(|| {
                    home.as_deref()
                        .and_then(|h| codex_session_from_cwd(h, cwd))
                })
        }
        Agent::Antigravity => {
            #[cfg(target_os = "linux")]
            let from_fd = agy_session_from_fds(&pids);
            #[cfg(not(target_os = "linux"))]
            let from_fd: Option<String> = None;
            from_fd.or_else(|| cmdline_resume_id(&pids, &["--resume", "--conversation", "-r"]))
        }
        Agent::Cursor | Agent::Grok | Agent::Kiro => {
            cmdline_resume_id(&pids, &["--resume", "-r"])
        }
    };
    found.filter(|id| is_valid_session_id(id))
}

pub fn is_valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
}

/// Returns an external human-readable title for agents that do not emit OSC 0/2 titles.
pub fn session_title(agent: Agent, session_id: Option<&str>) -> Option<String> {
    match agent {
        Agent::Antigravity => {
            let id = session_id.filter(|s| is_valid_session_id(s))?;
            let home = std::env::var_os("HOME").map(PathBuf::from)?;
            agy_title_from_annotations(&home, id)
        }
        _ => None,
    }
}

fn agy_title_from_annotations(home: &Path, session_id: &str) -> Option<String> {
    let path = home
        .join(".gemini")
        .join("antigravity-cli")
        .join("annotations")
        .join(format!("{session_id}.pbtxt"));
    let text = std::fs::read_to_string(path).ok()?;
    let raw = pbtxt_string_field(&text, "title")?;
    let cleaned: String = raw
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let trimmed = cleaned.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Minimal zero-dependency parser for a string field in protobuf text format (`key:"value"`),
/// supporting UTF-8 literals as well as `\"`, `\\`, `\n`, `\t`, `\r`, `\xHH`, and `\OOO` escapes.
fn pbtxt_string_field(text: &str, key: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let key_bytes = key.as_bytes();
    let mut pos = 0usize;
    while pos + key_bytes.len() < bytes.len() {
        let found = text[pos..].find(key)?;
        let start = pos + found;
        let boundary_ok = start == 0
            || bytes[start - 1].is_ascii_whitespace()
            || matches!(bytes[start - 1], b'{' | b',' | b';');
        let mut idx = start + key_bytes.len();
        if boundary_ok {
            while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
                idx += 1;
            }
            if idx < bytes.len() && bytes[idx] == b':' {
                idx += 1;
                while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
                    idx += 1;
                }
                if idx < bytes.len() && bytes[idx] == b'"' {
                    idx += 1;
                    return decode_pbtxt_quoted(bytes, idx);
                }
            }
        }
        pos = start + key_bytes.len();
    }
    None
}

fn decode_pbtxt_quoted(bytes: &[u8], mut idx: usize) -> Option<String> {
    let mut out = Vec::new();
    while idx < bytes.len() {
        let b = bytes[idx];
        if b == b'"' {
            return Some(String::from_utf8_lossy(&out).into_owned());
        }
        if b != b'\\' {
            out.push(b);
            idx += 1;
            continue;
        }
        idx += 1;
        if idx >= bytes.len() {
            return None;
        }
        match bytes[idx] {
            b'"' => { out.push(b'"'); idx += 1; }
            b'\'' => { out.push(b'\''); idx += 1; }
            b'\\' => { out.push(b'\\'); idx += 1; }
            b'n' => { out.push(b'\n'); idx += 1; }
            b'r' => { out.push(b'\r'); idx += 1; }
            b't' => { out.push(b'\t'); idx += 1; }
            b'x' | b'X' if idx + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (
                    (bytes[idx + 1] as char).to_digit(16),
                    (bytes[idx + 2] as char).to_digit(16),
                ) {
                    out.push(((hi << 4) | lo) as u8);
                    idx += 3;
                } else {
                    out.push(bytes[idx]);
                    idx += 1;
                }
            }
            c @ b'0'..=b'7' => {
                let mut val = (c - b'0') as u32;
                idx += 1;
                for _ in 0..2 {
                    if idx < bytes.len() && matches!(bytes[idx], b'0'..=b'7') {
                        val = (val << 3) | (bytes[idx] - b'0') as u32;
                        idx += 1;
                    } else {
                        break;
                    }
                }
                out.push((val & 0xFF) as u8);
            }
            other => {
                out.push(other);
                idx += 1;
            }
        }
    }
    None
}

fn claude_session_from_pid_files(home: &Path, pids: &[i32], cwd: Option<&Path>) -> Option<String> {
    let sessions_dir = home.join(".claude").join("sessions");
    for &pid in pids {
        let path = sessions_dir.join(format!("{pid}.json"));
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        if let Some(id) = json_string_field(&text, "sessionId")
            && is_valid_session_id(&id)
            && claude_transcript_exists(home, &id, cwd)
        {
            return Some(id);
        }
    }
    None
}

fn claude_transcript_exists(home: &Path, session_id: &str, cwd: Option<&Path>) -> bool {
    let projects = home.join(".claude").join("projects");
    let filename = format!("{session_id}.jsonl");
    if let Some(cwd) = cwd {
        let encoded = encode_claude_project_dir(cwd);
        if projects.join(encoded).join(&filename).is_file() {
            return true;
        }
    }
    if let Ok(entries) = std::fs::read_dir(&projects) {
        for entry in entries.flatten() {
            if entry.path().join(&filename).is_file() {
                return true;
            }
        }
    }
    false
}

fn encode_claude_project_dir(cwd: &Path) -> String {
    cwd.to_string_lossy()
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() || ch == '-' { ch } else { '-' })
        .collect()
}

/// Fallback when `<pid>.json` has not recorded a persisted transcript (e.g. `/resume` inside TUI):
/// picks the most recently modified `<uuid>.jsonl` in `~/.claude/projects/<encoded_cwd>/`.
fn claude_session_from_cwd(home: &Path, cwd: &Path) -> Option<String> {
    let project_dir = home
        .join(".claude")
        .join("projects")
        .join(encode_claude_project_dir(cwd));
    let entries = std::fs::read_dir(project_dir).ok()?;
    let mut best: Option<(SystemTime, String)> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(stem) = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(".jsonl"))
        else {
            continue;
        };
        if !is_uuid(stem) {
            continue;
        }
        let Ok(mtime) = entry.metadata().and_then(|m| m.modified()) else {
            continue;
        };
        if best.as_ref().is_none_or(|(prev, _)| mtime > *prev) {
            best = Some((mtime, stem.to_string()));
        }
    }
    best.map(|(_, id)| id)
}

#[cfg(target_os = "linux")]
fn codex_session_from_fds(pids: &[i32]) -> Option<String> {
    let mut best: Option<(SystemTime, u64, String)> = None;
    for &pid in pids {
        let fd_dir = PathBuf::from(format!("/proc/{pid}/fd"));
        let Ok(entries) = std::fs::read_dir(fd_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(target) = std::fs::read_link(entry.path()) else {
                continue;
            };
            let Some(id) = codex_uuid_from_rollout_path(&target) else {
                continue;
            };
            let mtime = std::fs::metadata(&target)
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            let fd_num = entry
                .file_name()
                .to_str()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            let better = match &best {
                None => true,
                Some((prev_t, prev_fd, _)) => (mtime, fd_num) > (*prev_t, *prev_fd),
            };
            if better {
                best = Some((mtime, fd_num, id));
            }
        }
    }
    best.map(|(_, _, id)| id)
}

#[cfg(target_os = "linux")]
fn agy_session_from_fds(pids: &[i32]) -> Option<String> {
    // Prefer `presence/<uuid>.lock` (held for the currently viewed conversation even when idle
    // or immediately after `/resume`) over `conversations/<uuid>.db`.
    let mut best: Option<(u8, SystemTime, u64, String)> = None;
    for &pid in pids {
        let fd_dir = PathBuf::from(format!("/proc/{pid}/fd"));
        let Ok(entries) = std::fs::read_dir(fd_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(target) = std::fs::read_link(entry.path()) else {
                continue;
            };
            let Some((prio, id)) = agy_uuid_from_fd_path(&target) else {
                continue;
            };
            let mtime = std::fs::metadata(&target)
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            let fd_num = entry
                .file_name()
                .to_str()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            let better = match &best {
                None => true,
                Some((prev_p, prev_t, prev_fd, _)) => {
                    (prio, mtime, fd_num) > (*prev_p, *prev_t, *prev_fd)
                }
            };
            if better {
                best = Some((prio, mtime, fd_num, id));
            }
        }
    }
    best.map(|(_, _, _, id)| id)
}

fn codex_uuid_from_rollout_path(path: &Path) -> Option<String> {
    let text = path.to_string_lossy();
    if !text.contains("/.codex/sessions/") {
        return None;
    }
    let name = path.file_name()?.to_str()?;
    let stem = name.strip_prefix("rollout-")?.strip_suffix(".jsonl")?;
    extract_trailing_uuid(stem)
}

fn agy_uuid_from_fd_path(path: &Path) -> Option<(u8, String)> {
    let text = path.to_string_lossy();
    let name = path.file_name()?.to_str()?;
    if text.contains("/.gemini/antigravity-cli/presence/") {
        let stem = name.strip_suffix(".lock")?;
        return is_uuid(stem).then(|| (2, stem.to_string()));
    }
    if text.contains("/.gemini/antigravity-cli/conversations/") {
        let stem = name
            .strip_suffix(".db")
            .or_else(|| name.strip_suffix(".pb"))?;
        return is_uuid(stem).then(|| (1, stem.to_string()));
    }
    None
}

fn extract_trailing_uuid(text: &str) -> Option<String> {
    if text.len() < 36 {
        return None;
    }
    let tail = &text[text.len() - 36..];
    if is_uuid(tail) {
        Some(tail.to_string())
    } else {
        None
    }
}

fn is_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (i, &b) in bytes.iter().enumerate() {
        let dash = matches!(i, 8 | 13 | 18 | 23);
        if dash {
            if b != b'-' {
                return false;
            }
        } else if !b.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

fn codex_session_from_cwd(home: &Path, cwd: Option<&Path>) -> Option<String> {
    let root = home.join(".codex").join("sessions");
    let mut candidates: Vec<(SystemTime, String, PathBuf)> = Vec::new();
    collect_codex_rollouts(&root, &mut candidates);
    // Sort newest mtime first so resumed sessions living in older YYYY/MM/DD folders win.
    candidates.sort_by(|a, b| b.0.cmp(&a.0));
    let target_cwd = cwd.map(|p| p.to_string_lossy());
    for (_, id, path) in candidates.iter().take(24) {
        if let Some(target) = target_cwd.as_deref() {
            if codex_rollout_cwd(path).as_deref() == Some(target) {
                return Some(id.clone());
            }
        } else {
            return Some(id.clone());
        }
    }
    // If no exact cwd matched, accept a rollout actively modified within the last 5 minutes.
    if let Some((mtime, id, _)) = candidates.first()
        && mtime
            .elapsed()
            .is_ok_and(|age| age <= std::time::Duration::from_secs(300))
    {
        return Some(id.clone());
    }
    None
}

fn collect_codex_rollouts(root: &Path, out: &mut Vec<(SystemTime, String, PathBuf)>) {
    for (_, year_dir) in numeric_subdirs(root) {
        for (_, month_dir) in numeric_subdirs(&year_dir) {
            for (_, day_dir) in numeric_subdirs(&month_dir) {
                let Ok(files) = std::fs::read_dir(&day_dir) else {
                    continue;
                };
                for entry in files.flatten() {
                    let path = entry.path();
                    let Some(id) = codex_uuid_from_rollout_path(&path) else {
                        continue;
                    };
                    let Ok(mtime) = entry.metadata().and_then(|m| m.modified()) else {
                        continue;
                    };
                    out.push((mtime, id, path));
                }
            }
        }
    }
}

fn codex_rollout_cwd(path: &Path) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut head = [0u8; 2048];
    let n = file.read(&mut head).ok()?;
    let first_line = std::str::from_utf8(&head[..n]).ok()?.lines().next()?;
    json_string_field(first_line, "cwd")
}

fn numeric_subdirs(dir: &Path) -> Vec<(u32, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name();
            let num = name.to_str()?.parse::<u32>().ok()?;
            let path = e.path();
            path.is_dir().then_some((num, path))
        })
        .collect()
}

fn read_cmdline_args(pid: i32) -> Vec<String> {
    #[cfg(target_os = "linux")]
    {
        let mut raw = Vec::new();
        if let Ok(file) = std::fs::File::open(format!("/proc/{pid}/cmdline")) {
            let _ = file.take(16 * 1024).read_to_end(&mut raw);
        }
        raw.split(|b| *b == 0)
            .filter_map(|part| std::str::from_utf8(part).ok())
            .filter(|part| !part.is_empty())
            .map(str::to_owned)
            .collect()
    }
    #[cfg(target_os = "macos")]
    {
        let Some((_, raw)) = crate::macos::process_command(pid) else {
            return Vec::new();
        };
        raw.split(|b| *b == 0)
            .filter_map(|part| std::str::from_utf8(part).ok())
            .filter(|part| !part.is_empty())
            .map(str::to_owned)
            .collect()
    }
}

fn cmdline_resume_id(pids: &[i32], flags: &[&str]) -> Option<String> {
    for &pid in pids {
        let args = read_cmdline_args(pid);
        if let Some(id) = parse_flag_value(&args, flags) {
            return Some(id);
        }
    }
    None
}

fn cmdline_codex_resume_id(pids: &[i32]) -> Option<String> {
    for &pid in pids {
        let args = read_cmdline_args(pid);
        if let Some(id) = parse_codex_resume_arg(&args) {
            return Some(id);
        }
    }
    None
}

fn parse_flag_value(args: &[String], flags: &[&str]) -> Option<String> {
    let mut iter = args.iter().skip(1);
    while let Some(arg) = iter.next() {
        for &flag in flags {
            if arg == flag {
                if let Some(val) = iter.next()
                    && !val.starts_with('-')
                    && is_valid_session_id(val)
                {
                    return Some(val.clone());
                }
            } else if let Some(val) = arg.strip_prefix(flag).and_then(|s| s.strip_prefix('='))
                && is_valid_session_id(val)
            {
                return Some(val.to_string());
            }
        }
    }
    None
}

fn parse_codex_resume_arg(args: &[String]) -> Option<String> {
    let pos = args.iter().position(|a| a == "resume")?;
    for arg in args.iter().skip(pos + 1) {
        if arg.starts_with('-') {
            continue;
        }
        if is_uuid(arg) {
            return Some(arg.clone());
        }
        break;
    }
    None
}

/// Minimal zero-dependency extractor for a flat JSON string property like `"sessionId":"..."`.
fn json_string_field(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let mut offset = 0usize;
    while let Some(found) = json[offset..].find(&needle) {
        let mut idx = offset + found + needle.len();
        let bytes = json.as_bytes();
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        if idx < bytes.len() && bytes[idx] == b':' {
            idx += 1;
            while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
                idx += 1;
            }
            if idx < bytes.len() && bytes[idx] == b'"' {
                idx += 1;
                let mut out = String::new();
                let mut escaped = false;
                for ch in json[idx..].chars() {
                    if escaped {
                        match ch {
                            '"' => out.push('"'),
                            '\\' => out.push('\\'),
                            '/' => out.push('/'),
                            'n' => out.push('\n'),
                            'r' => out.push('\r'),
                            't' => out.push('\t'),
                            other => out.push(other),
                        }
                        escaped = false;
                    } else if ch == '\\' {
                        escaped = true;
                    } else if ch == '"' {
                        return Some(out);
                    } else {
                        out.push(ch);
                    }
                }
                return None;
            }
        }
        offset += found + needle.len();
    }
    None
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
        assert_eq!(foreground_in(&root, 10, 10), Some((Agent::Codex, 12)));
        process(&root, 15, 10, 15, b"claude\0", "20");
        process(&root, 20, 15, 20, b"bash\0", "");
        assert_eq!(foreground_in(&root, 20, 10), Some((Agent::Claude, 15)));
        assert_eq!(foreground_in(&root, 20, 99), None);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn extracts_session_ids_from_claude_codex_agy_and_cmdline() {
        let json = r#"{"pid":37861,"sessionId":"d559a561-994a-4ef7-968b-c36cea0027f7","cwd":"/home/guto/Projects"}"#;
        assert_eq!(
            json_string_field(json, "sessionId").as_deref(),
            Some("d559a561-994a-4ef7-968b-c36cea0027f7")
        );
        assert_eq!(
            json_string_field(json, "cwd").as_deref(),
            Some("/home/guto/Projects")
        );

        let codex_path = Path::new(
            "/home/guto/.codex/sessions/2026/12/19/rollout-2026-12-19T21-06-14-01a290c5-3cb2-79e1-af00-fc4a7439f39d.jsonl",
        );
        assert_eq!(
            codex_uuid_from_rollout_path(codex_path).as_deref(),
            Some("01a290c5-3cb2-79e1-af00-fc4a7439f39d")
        );

        let agy_lock = Path::new(
            "/home/guto/.gemini/antigravity-cli/presence/d85972dd-2f48-4e50-881d-23a932564d5b.lock",
        );
        assert_eq!(
            agy_uuid_from_fd_path(agy_lock),
            Some((2, "d85972dd-2f48-4e50-881d-23a932564d5b".to_string()))
        );
        let agy_path = Path::new(
            "/home/guto/.gemini/antigravity-cli/conversations/8960cf1e-8962-4cd1-8a90-008886b14022.db",
        );
        assert_eq!(
            agy_uuid_from_fd_path(agy_path),
            Some((1, "8960cf1e-8962-4cd1-8a90-008886b14022".to_string()))
        );
        assert_eq!(
            agy_uuid_from_fd_path(Path::new("/home/guto/.gemini/antigravity-cli/conversations/8960cf1e-8962-4cd1-8a90-008886b14022.db-wal")),
            None
        );

        let args = vec!["claude".into(), "--resume".into(), "abc-123".into()];
        assert_eq!(parse_flag_value(&args, &["--resume", "-r"]).as_deref(), Some("abc-123"));
        let codex_args = vec![
            "codex".into(),
            "resume".into(),
            "01a290c5-3cb2-79e1-af00-fc4a7439f39d".into(),
        ];
        assert_eq!(
            parse_codex_resume_arg(&codex_args).as_deref(),
            Some("01a290c5-3cb2-79e1-af00-fc4a7439f39d")
        );
        assert!(!is_valid_session_id("bad;rm -rf /"));

        // Protobuf text format title extraction (UTF-8, octal UTF-8, escaped quotes, word boundaries).
        assert_eq!(
            pbtxt_string_field(
                r#"subtitle:"ignore" title:"Criação de \"LLMs.txt\"" marked_as_unread:false"#,
                "title"
            )
            .as_deref(),
            Some("Criação de \"LLMs.txt\"")
        );
        assert_eq!(
            pbtxt_string_field(r#"title:"Cria\303\247\303\243o de LLMs""#, "title").as_deref(),
            Some("Criação de LLMs")
        );
    }
}
