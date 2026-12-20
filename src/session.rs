//! Chrome-inspired tab & session persistence, crash recovery, and GPU overlay UI.
//!
//! Stores per-instance session snapshots (`sessions/<instance>.conf`) and a shared LIFO
//! closed-tab stack (`closed.conf`) using a simple escaped `key=value` format with atomic
//! temp-file renames and zero extra crate dependencies.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::ops::Range;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use unicode_width::UnicodeWidthChar;

use crate::agent::Agent;
use crate::cell::{BOLD, Cell, DIM, SPACER, WIDE};
use crate::color::Theme;
use crate::tabs;

/// Maximum number of recently closed tabs kept in the LIFO stack.
pub const MAX_CLOSED_TABS: usize = 25;
/// Defensive upper bound on tabs restored in a single launch.
pub const MAX_RESTORE_TABS: usize = 32;
/// Maximum recently closed entries shown inline inside the tab-bar context menu.
pub const MAX_MENU_RECENT: usize = 6;
/// If a crashed session lived less than this many seconds, show the restore banner
/// instead of auto-restoring (crash-loop guard for `RestoreMode::Always`).
pub const CRASH_LOOP_SECS: u64 = 10;

const FORMAT_VERSION: &str = "1";

/// Startup restoration policy persisted in `ui.conf` as `restore=crash|always|off`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RestoreMode {
    /// Start fresh on clean exit; offer to restore tabs after an abrupt crash.
    #[default]
    Crash,
    /// Automatically reopen tabs from the previous session ("Continue where you left off").
    Always,
    /// Never restore previous sessions; keep closed tabs in memory for the current run only.
    Off,
}

impl RestoreMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "crash" | "ask" => Some(Self::Crash),
            "always" | "on" | "auto" => Some(Self::Always),
            "off" | "never" | "none" => Some(Self::Off),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Crash => "crash",
            Self::Always => "always",
            Self::Off => "off",
        }
    }

    pub const fn next(self) -> Self {
        match self {
            Self::Crash => Self::Always,
            Self::Always => Self::Off,
            Self::Off => Self::Crash,
        }
    }

    /// Compact badge displayed in the Appearance settings panel.
    pub const fn panel_badge(self) -> &'static str {
        match self {
            Self::Crash => "[crash]",
            Self::Always => "[auto ]",
            Self::Off => "[ off ]",
        }
    }
}

/// Persisted metadata for one open tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabEntry {
    pub cwd: Option<PathBuf>,
    pub label: Option<String>,
    pub title: String,
    pub agent: Option<Agent>,
    /// True when `agent` was actively running in the foreground and should be resumed on restore.
    pub resume_agent: bool,
    /// Optional agent-specific session/conversation ID to pass to `--resume` / `resume`.
    pub session_id: Option<String>,
}

/// Persisted metadata for one recently closed tab in the LIFO undo stack.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClosedTab {
    pub original_index: usize,
    pub cwd: Option<PathBuf>,
    pub label: Option<String>,
    pub title: String,
    pub agent: Option<Agent>,
    pub resume_agent: bool,
    pub session_id: Option<String>,
    pub closed_at: u64,
}

/// Builds the safe shell command used to resume a known LLM CLI inside a restored tab.
/// Arbitrary shell commands are never executed; only validated known agent CLIs and safe IDs.
pub fn agent_resume_command(agent: Agent, session_id: Option<&str>) -> String {
    let id = session_id.filter(|s| crate::agent::is_valid_session_id(s));
    match agent {
        Agent::Claude => match id {
            Some(id) => format!("claude --resume {id}"),
            None => "claude".to_string(),
        },
        Agent::Codex => match id {
            Some(id) => format!("codex resume {id}"),
            None => "codex".to_string(),
        },
        Agent::Antigravity => match id {
            Some(id) => format!("agy --resume {id}"),
            None => "agy".to_string(),
        },
        Agent::Cursor => match id {
            Some(id) => format!("cursor-agent --resume {id}"),
            None => "cursor-agent".to_string(),
        },
        Agent::Grok => match id {
            Some(id) => format!("grok --resume {id}"),
            None => "grok".to_string(),
        },
        Agent::Kiro => match id {
            Some(id) => format!("kiro-cli chat --resume {id}"),
            None => "kiro-cli chat".to_string(),
        },
    }
}

impl ClosedTab {
    pub fn display_name(&self) -> &str {
        if let Some(label) = self.label.as_deref().filter(|s| !s.trim().is_empty()) {
            return label;
        }
        let shown = tabs::display_title(&self.title);
        if shown.is_empty() { "shell" } else { shown }
    }
}

/// LIFO stack of recently closed tabs (newest at the back).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClosedStack {
    entries: Vec<ClosedTab>,
}

impl ClosedStack {
    pub fn push(&mut self, tab: ClosedTab) {
        self.entries.push(tab);
        if self.entries.len() > MAX_CLOSED_TABS {
            let excess = self.entries.len() - MAX_CLOSED_TABS;
            self.entries.drain(0..excess);
        }
    }

    pub fn pop(&mut self) -> Option<ClosedTab> {
        self.entries.pop()
    }

    /// Removes and returns the `recent_offset`-th most recently closed tab (`0` = newest).
    pub fn remove_recent(&mut self, recent_offset: usize) -> Option<ClosedTab> {
        let len = self.entries.len();
        if recent_offset >= len {
            return None;
        }
        Some(self.entries.remove(len - 1 - recent_offset))
    }

    /// Iterates newest-first, up to `limit` entries.
    pub fn recent(&self, limit: usize) -> impl Iterator<Item = &ClosedTab> {
        self.entries.iter().rev().take(limit)
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn serialize(&self) -> String {
        let mut out = String::with_capacity(256 + self.entries.len() * 128);
        out.push_str("version=");
        out.push_str(FORMAT_VERSION);
        out.push('\n');
        for tab in &self.entries {
            out.push_str("\n[closed]\n");
            out.push_str(&format!("index={}\n", tab.original_index));
            if let Some(cwd) = &tab.cwd {
                out.push_str("cwd=");
                out.push_str(&escape(&cwd.to_string_lossy()));
                out.push('\n');
            }
            if let Some(label) = &tab.label {
                out.push_str("label=");
                out.push_str(&escape(label));
                out.push('\n');
            }
            out.push_str("title=");
            out.push_str(&escape(&tab.title));
            out.push('\n');
            if let Some(agent) = tab.agent {
                out.push_str("agent=");
                out.push_str(agent_id(agent));
                out.push('\n');
            }
            if tab.resume_agent {
                out.push_str("resume=1\n");
            }
            if let Some(session_id) = tab
                .session_id
                .as_deref()
                .filter(|s| crate::agent::is_valid_session_id(s))
            {
                out.push_str("session_id=");
                out.push_str(session_id);
                out.push('\n');
            }
            out.push_str(&format!("closed_at={}\n", tab.closed_at));
        }
        out
    }

    pub fn deserialize(text: &str) -> Self {
        let mut stack = Self::default();
        let mut version_ok = false;
        let mut current: Option<ClosedTab> = None;
        let mut in_section = false;
        for raw in text.lines() {
            let line = raw.trim_end_matches('\r');
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if trimmed == "[closed]" {
                if let Some(tab) = current.take() {
                    stack.push(tab);
                }
                in_section = true;
                current = Some(ClosedTab {
                    original_index: 0,
                    cwd: None,
                    label: None,
                    title: "shell".to_string(),
                    agent: None,
                    resume_agent: false,
                    session_id: None,
                    closed_at: 0,
                });
                continue;
            }
            if trimmed.starts_with('[') {
                if let Some(tab) = current.take() {
                    stack.push(tab);
                }
                in_section = false;
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let key = key.trim();
            if !in_section {
                if key == "version" {
                    version_ok = value.trim() == FORMAT_VERSION;
                }
                continue;
            }
            let Some(tab) = current.as_mut() else {
                continue;
            };
            match key {
                "index" => {
                    if let Ok(idx) = value.trim().parse::<usize>() {
                        tab.original_index = idx;
                    }
                }
                "cwd" => {
                    let decoded = unescape(value);
                    if !decoded.is_empty() {
                        tab.cwd = Some(PathBuf::from(decoded));
                    }
                }
                "label" => {
                    let decoded = unescape(value);
                    if !decoded.is_empty() {
                        tab.label = Some(decoded);
                    }
                }
                "title" => {
                    let decoded = unescape(value);
                    if !decoded.is_empty() {
                        tab.title = decoded;
                    }
                }
                "agent" => tab.agent = parse_agent(value.trim()),
                "resume" => tab.resume_agent = matches!(value.trim(), "1" | "true" | "yes"),
                "session_id" => {
                    let v = value.trim();
                    if crate::agent::is_valid_session_id(v) {
                        tab.session_id = Some(v.to_string());
                    }
                }
                "closed_at" => {
                    if let Ok(ts) = value.trim().parse::<u64>() {
                        tab.closed_at = ts;
                    }
                }
                _ => {}
            }
        }
        if let Some(tab) = current.take() {
            stack.push(tab);
        }
        if !version_ok {
            return Self::default();
        }
        stack
    }
}

/// Complete snapshot of one Rustty window/instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionSnapshot {
    pub instance: String,
    pub pid: u32,
    pub proc_start: u64,
    pub started_at: u64,
    pub updated_at: u64,
    pub clean: bool,
    pub active: usize,
    pub win_w: Option<u32>,
    pub win_h: Option<u32>,
    pub maximized: bool,
    pub tabs: Vec<TabEntry>,
}

impl SessionSnapshot {
    pub fn serialize(&self) -> String {
        let mut out = String::with_capacity(256 + self.tabs.len() * 128);
        out.push_str("version=");
        out.push_str(FORMAT_VERSION);
        out.push('\n');
        out.push_str(&format!("instance={}\n", escape(&self.instance)));
        out.push_str(&format!("pid={}\n", self.pid));
        out.push_str(&format!("proc_start={}\n", self.proc_start));
        out.push_str(&format!("started_at={}\n", self.started_at));
        out.push_str(&format!("updated_at={}\n", self.updated_at));
        out.push_str(&format!("clean={}\n", u8::from(self.clean)));
        out.push_str(&format!("active={}\n", self.active));
        if let Some(w) = self.win_w {
            out.push_str(&format!("win_w={w}\n"));
        }
        if let Some(h) = self.win_h {
            out.push_str(&format!("win_h={h}\n"));
        }
        out.push_str(&format!("maximized={}\n", u8::from(self.maximized)));
        for tab in self.tabs.iter().take(MAX_RESTORE_TABS) {
            out.push_str("\n[tab]\n");
            if let Some(cwd) = &tab.cwd {
                out.push_str("cwd=");
                out.push_str(&escape(&cwd.to_string_lossy()));
                out.push('\n');
            }
            if let Some(label) = &tab.label {
                out.push_str("label=");
                out.push_str(&escape(label));
                out.push('\n');
            }
            out.push_str("title=");
            out.push_str(&escape(&tab.title));
            out.push('\n');
            if let Some(agent) = tab.agent {
                out.push_str("agent=");
                out.push_str(agent_id(agent));
                out.push('\n');
            }
            if tab.resume_agent {
                out.push_str("resume=1\n");
            }
            if let Some(session_id) = tab
                .session_id
                .as_deref()
                .filter(|s| crate::agent::is_valid_session_id(s))
            {
                out.push_str("session_id=");
                out.push_str(session_id);
                out.push('\n');
            }
        }
        out
    }

    pub fn deserialize(text: &str) -> Option<Self> {
        let mut version_ok = false;
        let mut snap = Self {
            instance: String::new(),
            pid: 0,
            proc_start: 0,
            started_at: 0,
            updated_at: 0,
            clean: true,
            active: 0,
            win_w: None,
            win_h: None,
            maximized: false,
            tabs: Vec::new(),
        };
        let mut current: Option<TabEntry> = None;
        let mut in_tab = false;
        for raw in text.lines() {
            let line = raw.trim_end_matches('\r');
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if trimmed == "[tab]" {
                if let Some(tab) = current.take()
                    && snap.tabs.len() < MAX_RESTORE_TABS
                {
                    snap.tabs.push(tab);
                }
                in_tab = true;
                current = Some(TabEntry {
                    cwd: None,
                    label: None,
                    title: "shell".to_string(),
                    agent: None,
                    resume_agent: false,
                    session_id: None,
                });
                continue;
            }
            if trimmed.starts_with('[') {
                if let Some(tab) = current.take()
                    && snap.tabs.len() < MAX_RESTORE_TABS
                {
                    snap.tabs.push(tab);
                }
                in_tab = false;
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let key = key.trim();
            if !in_tab {
                match key {
                    "version" => version_ok = value.trim() == FORMAT_VERSION,
                    "instance" => snap.instance = unescape(value),
                    "pid" => snap.pid = value.trim().parse().unwrap_or(0),
                    "proc_start" => snap.proc_start = value.trim().parse().unwrap_or(0),
                    "started_at" => snap.started_at = value.trim().parse().unwrap_or(0),
                    "updated_at" => snap.updated_at = value.trim().parse().unwrap_or(0),
                    "clean" => snap.clean = matches!(value.trim(), "1" | "true" | "yes"),
                    "active" => snap.active = value.trim().parse().unwrap_or(0),
                    "win_w" => {
                        snap.win_w = value.trim().parse::<u32>().ok().filter(|&v| (200..=16384).contains(&v));
                    }
                    "win_h" => {
                        snap.win_h = value.trim().parse::<u32>().ok().filter(|&v| (150..=16384).contains(&v));
                    }
                    "maximized" => snap.maximized = matches!(value.trim(), "1" | "true" | "yes"),
                    _ => {}
                }
            } else if let Some(tab) = current.as_mut() {
                match key {
                    "cwd" => {
                        let decoded = unescape(value);
                        if !decoded.is_empty() {
                            tab.cwd = Some(PathBuf::from(decoded));
                        }
                    }
                    "label" => {
                        let decoded = unescape(value);
                        if !decoded.is_empty() {
                            tab.label = Some(decoded);
                        }
                    }
                    "title" => {
                        let decoded = unescape(value);
                        if !decoded.is_empty() {
                            tab.title = decoded;
                        }
                    }
                    "agent" => tab.agent = parse_agent(value.trim()),
                    "resume" => tab.resume_agent = matches!(value.trim(), "1" | "true" | "yes"),
                    "session_id" => {
                        let v = value.trim();
                        if crate::agent::is_valid_session_id(v) {
                            tab.session_id = Some(v.to_string());
                        }
                    }
                    _ => {}
                }
            }
        }
        if let Some(tab) = current.take()
            && snap.tabs.len() < MAX_RESTORE_TABS
        {
            snap.tabs.push(tab);
        }
        if !version_ok || snap.instance.is_empty() {
            return None;
        }
        if !snap.tabs.is_empty() {
            snap.active = snap.active.min(snap.tabs.len() - 1);
        } else {
            snap.active = 0;
        }
        Some(snap)
    }
}

/// Startup decision returned by [`SessionStore::recover_on_boot`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BootRecovery {
    None,
    AutoRestore {
        snapshot: SessionSnapshot,
        source_files: Vec<PathBuf>,
    },
    PromptBanner {
        snapshot: SessionSnapshot,
        crashed_windows: usize,
        source_files: Vec<PathBuf>,
    },
}

/// Per-instance session store managing atomic checkpoints and multi-window crash detection.
#[derive(Clone, Debug)]
pub struct SessionStore {
    state_dir: PathBuf,
    instance: String,
    pid: u32,
    proc_start: u64,
    started_at: u64,
}

impl SessionStore {
    pub fn new() -> Self {
        Self::new_in(default_state_dir())
    }

    pub fn new_in(state_dir: PathBuf) -> Self {
        let pid = std::process::id();
        let started_at = now_unix();
        let proc_start = current_proc_start(pid);
        let instance = format!("{started_at}-{pid}");
        Self {
            state_dir,
            instance,
            pid,
            proc_start,
            started_at,
        }
    }

    pub fn instance(&self) -> &str {
        &self.instance
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn proc_start(&self) -> u64 {
        self.proc_start
    }

    pub fn started_at(&self) -> u64 {
        self.started_at
    }

    fn sessions_dir(&self) -> PathBuf {
        self.state_dir.join("sessions")
    }

    fn own_session_path(&self) -> PathBuf {
        self.sessions_dir().join(format!("{}.conf", self.instance))
    }

    fn closed_path(&self) -> PathBuf {
        self.state_dir.join("closed.conf")
    }

    /// Builds a snapshot for the current running instance.
    pub fn build_snapshot(
        &self,
        tabs: Vec<TabEntry>,
        active: usize,
        win_w: Option<u32>,
        win_h: Option<u32>,
        maximized: bool,
        clean: bool,
    ) -> SessionSnapshot {
        let active = if tabs.is_empty() { 0 } else { active.min(tabs.len() - 1) };
        SessionSnapshot {
            instance: self.instance.clone(),
            pid: self.pid,
            proc_start: self.proc_start,
            started_at: self.started_at,
            updated_at: now_unix(),
            clean,
            active,
            win_w,
            win_h,
            maximized,
            tabs,
        }
    }

    /// Scans prior session files and the closed-tab stack at startup.
    pub fn recover_on_boot(&self, mode: RestoreMode) -> (BootRecovery, ClosedStack) {
        self.recover_with_liveness(mode, is_process_alive)
    }

    pub(crate) fn recover_with_liveness(
        &self,
        mode: RestoreMode,
        alive_check: impl Fn(u32, u64) -> bool,
    ) -> (BootRecovery, ClosedStack) {
        if mode == RestoreMode::Off {
            return (BootRecovery::None, ClosedStack::default());
        }
        let closed = fs::read_to_string(self.closed_path())
            .ok()
            .map(|text| ClosedStack::deserialize(&text))
            .unwrap_or_default();

        let dir = self.sessions_dir();
        let Ok(entries) = fs::read_dir(&dir) else {
            return (BootRecovery::None, closed);
        };

        let mut crashed: Vec<(PathBuf, SessionSnapshot)> = Vec::new();
        let mut clean: Vec<(PathBuf, SessionSnapshot)> = Vec::new();
        let mut garbage: Vec<PathBuf> = Vec::new();

        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("conf") {
                continue;
            }
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            let Some(snap) = SessionSnapshot::deserialize(&text) else {
                garbage.push(path);
                continue;
            };
            if snap.instance == self.instance {
                continue;
            }
            if snap.pid > 0 && alive_check(snap.pid, snap.proc_start) {
                // Belongs to another live Rustty window; never touch it.
                continue;
            }
            if snap.tabs.is_empty() {
                garbage.push(path);
            } else if !snap.clean {
                crashed.push((path, snap));
            } else {
                clean.push((path, snap));
            }
        }

        for path in garbage {
            let _ = fs::remove_file(path);
        }

        if !crashed.is_empty() {
            // Sort oldest -> newest so the most recent window's active tab wins.
            crashed.sort_by_key(|(_, snap)| snap.updated_at);
            let crashed_windows = crashed.len();
            let mut source_files = Vec::with_capacity(crashed_windows + clean.len());
            let mut merged_tabs = Vec::new();
            let mut active = 0usize;
            let mut win_w = None;
            let mut win_h = None;
            let mut maximized = false;
            let mut latest_duration = u64::MAX;

            for (path, snap) in crashed {
                source_files.push(path);
                let base = merged_tabs.len();
                let room = MAX_RESTORE_TABS.saturating_sub(base);
                if room > 0 {
                    let count = snap.tabs.len().min(room);
                    merged_tabs.extend(snap.tabs.into_iter().take(count));
                    active = base + snap.active.min(count.saturating_sub(1));
                }
                win_w = snap.win_w.or(win_w);
                win_h = snap.win_h.or(win_h);
                maximized = snap.maximized;
                latest_duration = snap.updated_at.saturating_sub(snap.started_at);
            }

            let merged = SessionSnapshot {
                instance: self.instance.clone(),
                pid: self.pid,
                proc_start: self.proc_start,
                started_at: self.started_at,
                updated_at: now_unix(),
                clean: false,
                active: if merged_tabs.is_empty() { 0 } else { active.min(merged_tabs.len() - 1) },
                win_w,
                win_h,
                maximized,
                tabs: merged_tabs,
            };

            // Also remove superseded older clean snapshots once crash recovery runs.
            for (path, _) in clean {
                source_files.push(path);
            }

            let crash_loop = latest_duration < CRASH_LOOP_SECS;
            let recovery = if mode == RestoreMode::Always && !crash_loop {
                BootRecovery::AutoRestore {
                    snapshot: merged,
                    source_files,
                }
            } else {
                BootRecovery::PromptBanner {
                    snapshot: merged,
                    crashed_windows,
                    source_files,
                }
            };
            return (recovery, closed);
        }

        if mode == RestoreMode::Always && !clean.is_empty() {
            clean.sort_by_key(|(_, snap)| snap.updated_at);
            let (latest_path, latest) = clean.pop().unwrap();
            let mut source_files: Vec<PathBuf> = clean.into_iter().map(|(p, _)| p).collect();
            source_files.push(latest_path);
            return (
                BootRecovery::AutoRestore {
                    snapshot: latest,
                    source_files,
                },
                closed,
            );
        }

        // In Crash mode with only clean prior files, drop stale clean files so the folder stays tidy.
        for (path, _) in clean {
            let _ = fs::remove_file(path);
        }
        (BootRecovery::None, closed)
    }

    /// Removes consumed prior session files after recovery was applied or dismissed.
    pub fn consume_files(&self, files: &[PathBuf]) {
        for path in files {
            let _ = fs::remove_file(path);
        }
    }

    pub fn save_session(&self, snap: &SessionSnapshot) {
        let dir = self.sessions_dir();
        if let Err(err) = ensure_private_dir(&self.state_dir)
            .and_then(|()| ensure_private_dir(&dir))
        {
            tracing::warn!(%err, path = %dir.display(), "session directory not created");
            return;
        }
        let target = self.own_session_path();
        if let Err(err) = write_atomic_private(&target, snap.serialize().as_bytes()) {
            tracing::warn!(%err, path = %target.display(), "session snapshot not saved");
        }
    }

    pub fn remove_own_session(&self) {
        let _ = fs::remove_file(self.own_session_path());
    }

    pub fn save_closed(&self, closed: &ClosedStack) {
        if let Err(err) = ensure_private_dir(&self.state_dir) {
            tracing::warn!(%err, path = %self.state_dir.display(), "state directory not created");
            return;
        }
        let target = self.closed_path();
        if let Err(err) = write_atomic_private(&target, closed.serialize().as_bytes()) {
            tracing::warn!(%err, path = %target.display(), "closed tabs not saved");
        }
    }
}

impl Default for SessionStore {
    fn default() -> Self {
        Self::new()
    }
}

/// Resolves a saved working directory safely, falling back if it no longer exists.
pub fn resolve_cwd(saved: Option<&Path>, fallback: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = saved.filter(|p| p.is_dir()) {
        return Some(path.to_path_buf());
    }
    if let Some(path) = fallback.filter(|p| p.is_dir()) {
        return Some(path.to_path_buf());
    }
    None
}

/// Checks CLI args / environment variable for `--no-restore` / `RUSTTY_NO_RESTORE=1`.
pub fn restore_disabled_by_env_or_args() -> bool {
    if std::env::args().skip(1).any(|arg| arg == "--no-restore") {
        return true;
    }
    std::env::var("RUSTTY_NO_RESTORE")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn default_state_dir() -> PathBuf {
    #[cfg(target_os = "linux")]
    {
        let base = std::env::var_os("XDG_STATE_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local").join("state"))
            })
            .unwrap_or_else(|| PathBuf::from(".local/state"));
        base.join("rustty")
    }
    #[cfg(target_os = "macos")]
    {
        let base = std::env::var_os("HOME")
            .map(|home| {
                PathBuf::from(home)
                    .join("Library")
                    .join("Application Support")
                    .join("rustty")
                    .join("state")
            })
            .unwrap_or_else(|| crate::settings::config_dir().join("state"));
        base
    }
}

fn ensure_private_dir(path: &Path) -> std::io::Result<()> {
    fs::create_dir_all(path)?;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    Ok(())
}

fn write_atomic_private(target: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("session");
    let tmp = target.with_file_name(format!(".{file_name}.tmp.{}", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(bytes)?;
    file.flush()?;
    drop(file);
    fs::rename(&tmp, target)?;
    Ok(())
}

fn escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\0' => out.push_str("\\0"),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

fn unescape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('\\') => out.push('\\'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('0') => {}
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn agent_id(agent: Agent) -> &'static str {
    match agent {
        Agent::Claude => "claude",
        Agent::Codex => "codex",
        Agent::Kiro => "kiro",
        Agent::Antigravity => "antigravity",
        Agent::Cursor => "cursor",
        Agent::Grok => "grok",
    }
}

fn parse_agent(value: &str) -> Option<Agent> {
    match value.to_ascii_lowercase().as_str() {
        "claude" => Some(Agent::Claude),
        "codex" => Some(Agent::Codex),
        "kiro" => Some(Agent::Kiro),
        "antigravity" | "agy" => Some(Agent::Antigravity),
        "cursor" => Some(Agent::Cursor),
        "grok" => Some(Agent::Grok),
        _ => None,
    }
}

#[cfg(target_os = "linux")]
fn current_proc_start(pid: u32) -> u64 {
    linux_proc_start(Path::new("/proc"), pid).unwrap_or(0)
}

#[cfg(target_os = "linux")]
fn linux_proc_start(proc_root: &Path, pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(proc_root.join(pid.to_string()).join("stat")).ok()?;
    // After the last `)`, field 0 is state (3rd field overall); field 19 is starttime (22nd overall).
    stat.rsplit_once(')')?.1.split_whitespace().nth(19)?.parse().ok()
}

#[cfg(target_os = "linux")]
pub fn is_process_alive(pid: u32, expected_start: u64) -> bool {
    let Some(actual) = linux_proc_start(Path::new("/proc"), pid) else {
        return false;
    };
    expected_start == 0 || actual == expected_start
}

#[cfg(target_os = "macos")]
fn current_proc_start(_pid: u32) -> u64 {
    0
}

#[cfg(target_os = "macos")]
pub fn is_process_alive(pid: u32, _expected_start: u64) -> bool {
    if pid == 0 {
        return false;
    }
    let alive = unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
        || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
    if !alive {
        return false;
    }
    crate::macos::process_command(pid as i32)
        .map(|(exe, _)| exe.to_string_lossy().to_ascii_lowercase().contains("rustty"))
        .unwrap_or(true)
}

// ============================================================================
// Crash Recovery Banner (non-blocking floating GPU card)
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BannerAction {
    Restore,
    Dismiss,
}

#[derive(Clone, Debug)]
pub struct RestoreBanner {
    pub snapshot: SessionSnapshot,
    pub crashed_windows: usize,
    pub source_files: Vec<PathBuf>,
    pub hover: Option<BannerAction>,
}

#[derive(Clone, Debug)]
pub struct RenderedBanner {
    pub cols: u16,
    pub rows: u16,
    pub cells: Vec<Cell>,
    pub restore_cols: Range<u16>,
    pub dismiss_cols: Range<u16>,
    pub close_col: u16,
    pub button_row: u16,
}

impl RenderedBanner {
    pub fn hit(&self, local_col: u16, local_row: u16) -> Option<BannerAction> {
        if local_row == 0 && local_col >= self.close_col && local_col < self.cols {
            return Some(BannerAction::Dismiss);
        }
        if local_row == self.button_row {
            if self.restore_cols.contains(&local_col) {
                return Some(BannerAction::Restore);
            }
            if self.dismiss_cols.contains(&local_col) {
                return Some(BannerAction::Dismiss);
            }
        }
        None
    }
}

impl RestoreBanner {
    pub fn render(&self, theme: Theme, max_cols: u16) -> RenderedBanner {
        let cols = max_cols.clamp(28, 42);
        let rows = 4u16;
        let bg = theme.bg.pack();
        let fg = theme.fg.pack();
        let muted = theme.muted.pack();
        let accent = theme.accent.pack();
        let mut cells = vec![Cell::blank(fg, bg); usize::from(cols) * usize::from(rows)];
        let w = usize::from(cols);

        let title = "Rustty didn't shut down cleanly.";
        paint_line(&mut cells, w, 0, 1, w.saturating_sub(4), title, fg, bg, BOLD);
        let close_col = cols.saturating_sub(2);
        cells[usize::from(close_col)] = Cell {
            cp: u32::from('×'),
            fg: if self.hover == Some(BannerAction::Dismiss) { fg } else { muted },
            bg,
            flags: if self.hover == Some(BannerAction::Dismiss) { BOLD } else { 0 },
        };

        let tab_count = self.snapshot.tabs.len();
        let subtitle = if self.crashed_windows > 1 {
            format!(
                "{tab_count} {} from {} windows",
                if tab_count == 1 { "tab" } else { "tabs" },
                self.crashed_windows
            )
        } else {
            format!(
                "{tab_count} {} from previous session",
                if tab_count == 1 { "tab" } else { "tabs" }
            )
        };
        paint_line(&mut cells, w, 1, 1, w.saturating_sub(2), &subtitle, muted, bg, 0);

        let button_row = 3u16;
        let restore_label = " Restore ";
        let dismiss_label = " Dismiss ";
        let restore_w = restore_label.chars().count() as u16;
        let dismiss_w = dismiss_label.chars().count() as u16;
        let restore_start = cols.saturating_sub(restore_w + 1);
        let dismiss_start = restore_start.saturating_sub(dismiss_w + 1);

        let dismiss_fg = if self.hover == Some(BannerAction::Dismiss) { fg } else { theme.tab_fg.pack() };
        paint_line(
            &mut cells,
            w,
            button_row,
            usize::from(dismiss_start),
            usize::from(dismiss_w),
            dismiss_label,
            dismiss_fg,
            bg,
            0,
        );
        paint_line(
            &mut cells,
            w,
            button_row,
            usize::from(restore_start),
            usize::from(restore_w),
            restore_label,
            accent,
            bg,
            BOLD,
        );

        RenderedBanner {
            cols,
            rows,
            cells,
            restore_cols: restore_start..restore_start + restore_w,
            dismiss_cols: dismiss_start..dismiss_start + dismiss_w,
            close_col,
            button_row,
        }
    }
}

// ============================================================================
// Tab Bar Context Menu (right-click on `+`, tab, or empty bar)
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TabMenuTarget {
    NewTabButton,
    Tab(usize),
    EmptyBar,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TabMenuAction {
    ReopenLast,
    ReopenRecent(usize),
    DuplicateTab(usize),
    RenameTab(usize),
    CloseTab(usize),
    CloseOtherTabs(usize),
    CloseTabsToRight(usize),
}

#[derive(Clone, Debug)]
struct TabMenuItem {
    label: String,
    hint: Option<String>,
    agent: Option<Agent>,
    show_icon: bool,
    action: Option<TabMenuAction>,
    separator: bool,
    header: bool,
}

#[derive(Clone, Debug)]
pub struct TabMenuState {
    pub target: TabMenuTarget,
    pub anchor_px: (f32, f32),
    pub selected: Option<usize>,
    items: Vec<TabMenuItem>,
}

#[derive(Clone, Debug)]
pub struct RenderedTabMenu {
    pub cols: u16,
    pub rows: u16,
    pub cells: Vec<Cell>,
    pub row_actions: Vec<(u16, usize, TabMenuAction)>,
    pub highlight_row: Option<u16>,
}

impl RenderedTabMenu {
    pub fn action_for_row(&self, local_row: u16) -> Option<(usize, TabMenuAction)> {
        self.row_actions
            .iter()
            .find(|(row, _, _)| *row == local_row)
            .map(|(_, idx, action)| (*idx, *action))
    }
}

impl TabMenuState {
    pub fn build(
        target: TabMenuTarget,
        anchor_px: (f32, f32),
        tab_count: usize,
        closed: &ClosedStack,
    ) -> Self {
        let shortcut = if cfg!(target_os = "macos") {
            "⌘⇧T"
        } else {
            "Alt+Shift+T"
        };
        let mut items = Vec::new();
        let has_closed = !closed.is_empty();

        items.push(TabMenuItem {
            label: if has_closed {
                "Reopen closed tab".to_string()
            } else {
                "No recently closed tabs".to_string()
            },
            hint: has_closed.then(|| shortcut.to_string()),
            agent: None,
            show_icon: false,
            action: has_closed.then_some(TabMenuAction::ReopenLast),
            separator: false,
            header: false,
        });

        if let TabMenuTarget::Tab(idx) = target {
            items.push(TabMenuItem::separator());
            items.push(TabMenuItem::simple("Duplicate tab", Some(TabMenuAction::DuplicateTab(idx))));
            items.push(TabMenuItem::simple("Rename tab", Some(TabMenuAction::RenameTab(idx))));
            items.push(TabMenuItem::simple("Close tab", Some(TabMenuAction::CloseTab(idx))));
            items.push(TabMenuItem::simple(
                "Close other tabs",
                (tab_count > 1).then_some(TabMenuAction::CloseOtherTabs(idx)),
            ));
            items.push(TabMenuItem::simple(
                "Close tabs to the right",
                (idx + 1 < tab_count).then_some(TabMenuAction::CloseTabsToRight(idx)),
            ));
        }

        if has_closed {
            let home = std::env::var_os("HOME").map(PathBuf::from);
            items.push(TabMenuItem::separator());
            items.push(TabMenuItem {
                label: "Recently closed".to_string(),
                hint: None,
                agent: None,
                show_icon: false,
                action: None,
                separator: false,
                header: true,
            });
            for (offset, tab) in closed.recent(MAX_MENU_RECENT).enumerate() {
                let path_hint = tab
                    .cwd
                    .as_deref()
                    .map(|p| compact_path(p, home.as_deref()));
                items.push(TabMenuItem {
                    label: tab.display_name().to_string(),
                    hint: path_hint,
                    agent: tab.agent,
                    show_icon: true,
                    action: Some(TabMenuAction::ReopenRecent(offset)),
                    separator: false,
                    header: false,
                });
            }
        }

        let selected = items
            .iter()
            .enumerate()
            .find_map(|(i, item)| item.action.is_some().then_some(i));
        Self {
            target,
            anchor_px,
            selected,
            items,
        }
    }

    pub fn step_selection(&mut self, delta: isize) {
        let selectable: Vec<usize> = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(i, item)| item.action.is_some().then_some(i))
            .collect();
        if selectable.is_empty() {
            self.selected = None;
            return;
        }
        let next = match self.selected.and_then(|cur| selectable.iter().position(|&i| i == cur)) {
            Some(pos) => (pos as isize + delta).rem_euclid(selectable.len() as isize) as usize,
            None if delta >= 0 => 0,
            None => selectable.len() - 1,
        };
        self.selected = Some(selectable[next]);
    }

    pub fn selected_action(&self) -> Option<TabMenuAction> {
        self.selected
            .and_then(|idx| self.items.get(idx))
            .and_then(|item| item.action)
    }

    pub fn render(&self, theme: Theme, max_cols: u16) -> RenderedTabMenu {
        let mut needed = 28usize;
        for item in &self.items {
            if item.separator {
                continue;
            }
            let icon_w = if item.show_icon { 3 } else { 0 };
            let label_w = str_width(&item.label);
            let hint_w = item.hint.as_deref().map(|h| str_width(h) + 2).unwrap_or(0);
            needed = needed.max(2 + icon_w + label_w + hint_w + 1);
        }
        let cols = (needed as u16).clamp(28, max_cols.clamp(28, 48));
        let rows = self.items.len() as u16;
        let w = usize::from(cols);
        let bg = theme.bg.pack();
        let fg = theme.fg.pack();
        let muted = theme.muted.pack();
        let accent = theme.accent.pack();
        let mut cells = vec![Cell::blank(fg, bg); w * usize::from(rows)];
        let mut row_actions = Vec::new();
        let mut highlight_row = None;

        for (idx, item) in self.items.iter().enumerate() {
            let row = idx as u16;
            let row_slice = &mut cells[idx * w..(idx + 1) * w];
            if item.separator {
                for cell in row_slice.iter_mut().take(w.saturating_sub(1)).skip(1) {
                    *cell = Cell {
                        cp: u32::from('─'),
                        fg: muted,
                        bg,
                        flags: DIM,
                    };
                }
                continue;
            }
            if item.header {
                paint_line(&mut cells, w, row, 1, w.saturating_sub(2), &item.label, muted, bg, DIM);
                continue;
            }
            let is_selected = self.selected == Some(idx) && item.action.is_some();
            if is_selected {
                highlight_row = Some(row);
            }
            if let Some(action) = item.action {
                row_actions.push((row, idx, action));
            }
            let enabled = item.action.is_some();
            let text_fg = if !enabled {
                muted
            } else if is_selected {
                fg
            } else {
                theme.fg.pack()
            };
            let text_flags = if !enabled {
                DIM
            } else if is_selected {
                BOLD
            } else {
                0
            };

            let mut col = 1usize;
            if item.show_icon && col + 2 < w {
                tabs::paint_icon(&mut row_slice[col..col + 2], item.agent, text_fg, bg);
                col += 3;
            }

            let right_edge = w.saturating_sub(1);
            let mut label_end = right_edge;
            if let Some(hint) = item.hint.as_deref() {
                let max_hint = (right_edge.saturating_sub(col) / 2).max(8).min(20);
                let fitted_hint = fit_tail(hint, max_hint);
                let hint_w = str_width(&fitted_hint);
                if col + 4 + hint_w < right_edge {
                    let hint_start = right_edge - hint_w;
                    let hint_fg = if matches!(item.action, Some(TabMenuAction::ReopenLast)) {
                        accent
                    } else {
                        muted
                    };
                    paint_cells(&mut row_slice[hint_start..right_edge], &fitted_hint, hint_fg, bg, 0);
                    label_end = hint_start.saturating_sub(1);
                }
            }
            let room = label_end.saturating_sub(col);
            let fitted_label = fit_head(&item.label, room);
            paint_cells(&mut row_slice[col..label_end], &fitted_label, text_fg, bg, text_flags);
        }

        RenderedTabMenu {
            cols,
            rows,
            cells,
            row_actions,
            highlight_row,
        }
    }
}

impl TabMenuItem {
    fn separator() -> Self {
        Self {
            label: String::new(),
            hint: None,
            agent: None,
            show_icon: false,
            action: None,
            separator: true,
            header: false,
        }
    }

    fn simple(label: &str, action: Option<TabMenuAction>) -> Self {
        Self {
            label: label.to_string(),
            hint: None,
            agent: None,
            show_icon: false,
            action,
            separator: false,
            header: false,
        }
    }
}

fn compact_path(path: &Path, home: Option<&Path>) -> String {
    let text = if let Some(home) = home
        && let Ok(rel) = path.strip_prefix(home)
    {
        if rel.as_os_str().is_empty() {
            "~".to_string()
        } else {
            format!("~/{}", rel.display())
        }
    } else {
        path.display().to_string()
    };
    let parts: Vec<&str> = text.split('/').filter(|p| !p.is_empty()).collect();
    if text.starts_with("~/") && parts.len() > 3 {
        format!("~/…/{}", parts[parts.len() - 1])
    } else if text.starts_with('/') && parts.len() > 2 {
        format!("…/{}", parts[parts.len() - 1])
    } else {
        text
    }
}

fn str_width(text: &str) -> usize {
    text.chars().filter_map(UnicodeWidthChar::width).sum()
}

fn fit_head(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if str_width(text) <= width {
        return text.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if w == 0 {
            continue;
        }
        if used + w >= width {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}

fn fit_tail(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if str_width(text) <= width {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut used = 1; // leading '…'
    let mut start = chars.len();
    while start > 0 {
        let w = UnicodeWidthChar::width(chars[start - 1]).unwrap_or(0);
        if used + w > width {
            break;
        }
        used += w;
        start -= 1;
    }
    let mut out = String::from("…");
    for ch in &chars[start..] {
        out.push(*ch);
    }
    out
}

fn paint_line(
    cells: &mut [Cell],
    stride: usize,
    row: u16,
    col: usize,
    max_width: usize,
    text: &str,
    fg: u32,
    bg: u32,
    flags: u32,
) {
    let start = usize::from(row) * stride + col;
    let end = (start + max_width).min((usize::from(row) + 1) * stride).min(cells.len());
    if start >= end {
        return;
    }
    let fitted = fit_head(text, end - start);
    paint_cells(&mut cells[start..end], &fitted, fg, bg, flags);
}

fn paint_cells(cells: &mut [Cell], text: &str, fg: u32, bg: u32, flags: u32) {
    let mut col = 0usize;
    for ch in text.chars() {
        if col >= cells.len() {
            break;
        }
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if w == 0 {
            continue;
        }
        if col + w > cells.len() {
            break;
        }
        cells[col] = Cell {
            cp: ch as u32,
            fg,
            bg,
            flags: flags | if w == 2 { WIDE } else { 0 },
        };
        if w == 2 {
            cells[col + 1] = Cell {
                cp: 0,
                fg,
                bg,
                flags: SPACER,
            };
        }
        col += w;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_state_dir(tag: &str) -> PathBuf {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rustty-session-test-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn session_snapshot_roundtrip_preserves_special_characters_and_agents() {
        let snap = SessionSnapshot {
            instance: "1700000000-42".into(),
            pid: 42,
            proc_start: 99911,
            started_at: 1700000000,
            updated_at: 1700000200,
            clean: false,
            active: 1,
            win_w: Some(1280),
            win_h: Some(800),
            maximized: true,
            tabs: vec![
                TabEntry {
                    cwd: Some(PathBuf::from("/home/guto/my repo\\dir=1")),
                    label: Some("API = dev\nline2".into()),
                    title: "claude".into(),
                    agent: Some(Agent::Claude),
                    resume_agent: true,
                    session_id: Some("d559a561-994a-4ef7-968b-c36cea0027f7".into()),
                },
                TabEntry {
                    cwd: Some(PathBuf::from("/tmp/東京")),
                    label: None,
                    title: "codex [tab]".into(),
                    agent: Some(Agent::Antigravity),
                    resume_agent: false,
                    session_id: None,
                },
            ],
        };
        let encoded = snap.serialize();
        let decoded = SessionSnapshot::deserialize(&encoded).expect("valid snapshot");
        assert_eq!(decoded, snap);
        assert_eq!(
            agent_resume_command(Agent::Claude, Some("d559a561-994a-4ef7-968b-c36cea0027f7")),
            "claude --resume d559a561-994a-4ef7-968b-c36cea0027f7"
        );
        assert_eq!(
            agent_resume_command(Agent::Codex, Some("01a290c5-3cb2-79e1-af00-fc4a7439f39d")),
            "codex resume 01a290c5-3cb2-79e1-af00-fc4a7439f39d"
        );
        assert_eq!(
            agent_resume_command(Agent::Antigravity, Some("8960cf1e-8962-4cd1-8a90-008886b14022")),
            "agy --resume 8960cf1e-8962-4cd1-8a90-008886b14022"
        );
        // Unsafe session IDs are dropped and never interpolated.
        assert_eq!(agent_resume_command(Agent::Claude, Some("id; rm -rf /")), "claude");
    }

    #[test]
    fn corrupt_or_unknown_version_session_is_rejected() {
        assert!(SessionSnapshot::deserialize("").is_none());
        assert!(SessionSnapshot::deserialize("version=99\ninstance=x\n").is_none());
        assert!(SessionSnapshot::deserialize("garbage without header").is_none());
    }

    #[test]
    fn closed_stack_enforces_lifo_cap_and_recent_removal() {
        let mut stack = ClosedStack::default();
        for i in 0..30usize {
            stack.push(ClosedTab {
                original_index: i,
                cwd: Some(PathBuf::from(format!("/tmp/dir-{i}"))),
                label: Some(format!("Tab {i}")),
                title: "shell".into(),
                agent: None,
                resume_agent: false,
                session_id: None,
                closed_at: 1000 + i as u64,
            });
        }
        assert_eq!(stack.len(), MAX_CLOSED_TABS);
        let newest = stack.recent(3).map(|t| t.original_index).collect::<Vec<_>>();
        assert_eq!(newest, vec![29, 28, 27]);

        // Remove second most recent (28).
        let picked = stack.remove_recent(1).unwrap();
        assert_eq!(picked.original_index, 28);
        assert_eq!(stack.pop().unwrap().original_index, 29);
        assert_eq!(stack.pop().unwrap().original_index, 27);

        let serialized = stack.serialize();
        let restored = ClosedStack::deserialize(&serialized);
        assert_eq!(restored, stack);
    }

    #[test]
    fn recovery_distinguishes_live_crashed_and_clean_instances() {
        let dir = temp_state_dir("recover");
        let store = SessionStore::new_in(dir.clone());
        let sessions = dir.join("sessions");
        fs::create_dir_all(&sessions).unwrap();

        let make = |instance: &str, pid: u32, clean: bool, started: u64, updated: u64, label: &str| {
            let snap = SessionSnapshot {
                instance: instance.into(),
                pid,
                proc_start: pid as u64 * 10,
                started_at: started,
                updated_at: updated,
                clean,
                active: 0,
                win_w: Some(1100),
                win_h: Some(700),
                maximized: false,
                tabs: vec![TabEntry {
                    cwd: Some(PathBuf::from("/tmp")),
                    label: Some(label.into()),
                    title: "shell".into(),
                    agent: Some(Agent::Codex),
                    resume_agent: true,
                    session_id: None,
                }],
            };
            fs::write(sessions.join(format!("{instance}.conf")), snap.serialize()).unwrap();
        };

        // PID 100 is live (another window), PID 200 crashed cleanly long after boot, PID 300 exited cleanly.
        make("live-100", 100, false, 1000, 1200, "Live");
        make("dead-200", 200, false, 1000, 1500, "Crashed");
        make("clean-300", 300, true, 900, 1400, "Clean");

        // Crash mode: prompts banner with crashed session, ignores live window.
        let (rec, _) = store.recover_with_liveness(RestoreMode::Crash, |pid, _| pid == 100);
        match rec {
            BootRecovery::PromptBanner {
                snapshot,
                crashed_windows,
                ..
            } => {
                assert_eq!(crashed_windows, 1);
                assert_eq!(snapshot.tabs.len(), 1);
                assert_eq!(snapshot.tabs[0].label.as_deref(), Some("Crashed"));
            }
            other => panic!("expected PromptBanner, got {other:?}"),
        }
        assert!(sessions.join("live-100.conf").exists(), "live window file untouched");

        // Always mode: auto-restores crashed session (duration >= CRASH_LOOP_SECS).
        let (rec, _) = store.recover_with_liveness(RestoreMode::Always, |pid, _| pid == 100);
        match rec {
            BootRecovery::AutoRestore { snapshot, .. } => {
                assert_eq!(snapshot.tabs[0].label.as_deref(), Some("Crashed"));
            }
            other => panic!("expected AutoRestore, got {other:?}"),
        }

        // Crash-loop guard: short-lived crash (< 10s) prompts banner even in Always mode.
        fs::remove_file(sessions.join("dead-200.conf")).unwrap();
        make("loop-201", 201, false, 2000, 2003, "Looping");
        let (rec, _) = store.recover_with_liveness(RestoreMode::Always, |pid, _| pid == 100);
        assert!(matches!(rec, BootRecovery::PromptBanner { .. }));

        // Off mode: never restores.
        let (rec, closed) = store.recover_with_liveness(RestoreMode::Off, |pid, _| pid == 100);
        assert_eq!(rec, BootRecovery::None);
        assert!(closed.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn banner_and_tab_menu_hit_testing_work() {
        let theme = crate::color::theme(0);
        let snap = SessionSnapshot {
            instance: "i".into(),
            pid: 1,
            proc_start: 1,
            started_at: 1,
            updated_at: 20,
            clean: false,
            active: 0,
            win_w: None,
            win_h: None,
            maximized: false,
            tabs: vec![TabEntry {
                cwd: None,
                label: Some("Work".into()),
                title: "shell".into(),
                agent: None,
                resume_agent: false,
                session_id: None,
            }],
        };
        let banner = RestoreBanner {
            snapshot: snap,
            crashed_windows: 1,
            source_files: Vec::new(),
            hover: None,
        };
        let rendered = banner.render(theme, 44);
        assert_eq!(rendered.hit(rendered.restore_cols.start, rendered.button_row), Some(BannerAction::Restore));
        assert_eq!(rendered.hit(rendered.dismiss_cols.start, rendered.button_row), Some(BannerAction::Dismiss));
        assert_eq!(rendered.hit(rendered.close_col, 0), Some(BannerAction::Dismiss));

        let mut closed = ClosedStack::default();
        closed.push(ClosedTab {
            original_index: 0,
            cwd: Some(PathBuf::from("/home/guto/Projects/personal/rustty")),
            label: Some("Rustty".into()),
            title: "claude".into(),
            agent: Some(Agent::Claude),
            resume_agent: true,
            session_id: Some("d559a561-994a-4ef7-968b-c36cea0027f7".into()),
            closed_at: 100,
        });
        let menu_state = TabMenuState::build(TabMenuTarget::NewTabButton, (100.0, 500.0), 2, &closed);
        let menu = menu_state.render(theme, 48);
        assert_eq!(menu.action_for_row(0), Some((0, TabMenuAction::ReopenLast)));
        assert!(menu.row_actions.iter().any(|(_, _, act)| *act == TabMenuAction::ReopenRecent(0)));
    }
}
