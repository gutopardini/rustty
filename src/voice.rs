//! Native voice button routing for AI CLIs (`/voice` in Claude Code, `/record` in Antigravity)
//! paired with a lightweight PipeWire microphone RMS meter for the floating GPU waveform pill.

use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::agent::Agent;
use crate::cell::{BOLD, Cell, DIM};
use crate::color::Theme;

/// Number of vertical waveform bars displayed inside the floating voice pill.
pub const WAVE_BARS: usize = 12;

const CLAUDE_HOLD_PULSE: Duration = Duration::from_millis(60);
const WAVE_FRAME_STEP: Duration = Duration::from_millis(66);

/// Quick taps shorter than this lock Copilot/RightCtrl voice into Hands-Free mode.
pub const PTT_TAP_THRESHOLD: Duration = Duration::from_millis(350);
/// Hold delay before Right Ctrl activates push-to-talk so `RightCtrl+<key>` chords keep working.
pub const RIGHT_CTRL_ARM_DELAY: Duration = Duration::from_millis(150);

/// Poll interval while waiting for delayed streaming transcription and verifying submit.
pub const SUBMIT_POLL_STEP: Duration = Duration::from_millis(80);
const SUBMIT_SETTLE_AFTER_PROMPT_CHANGE: Duration = Duration::from_millis(750);
const SUBMIT_SETTLE_INITIAL_WITH_TEXT: Duration = Duration::from_millis(1100);
const SUBMIT_SETTLE_AFTER_BUSY: Duration = Duration::from_millis(700);
const SUBMIT_SETTLE_FALLBACK_OUTPUT: Duration = Duration::from_millis(1100);
const SUBMIT_WAIT_FIRST_WORDS: Duration = Duration::from_millis(3500);
const SUBMIT_VERIFY_RETRY: Duration = Duration::from_millis(550);
const SUBMIT_MAX_WAIT: Duration = Duration::from_millis(6500);
const SUBMIT_MAX_ATTEMPTS: u8 = 3;

/// Visual mode of the floating voice pill right-side action chip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VoicePillMode {
    Hold,
    HandsFree,
    Sending,
}

/// Decision returned by `PendingVoiceSubmit::poll`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmitAction {
    Wait,
    SendEnter,
    Done,
}

/// Tracks actual composer prompt text and CLI busy status after releasing push-to-talk so
/// `agy`/`claude` finishes delayed streaming transcription before Rustty sends `Enter`, and
/// verifies the prompt cleared (retrying if the first `Enter` was ignored while finalizing).
#[derive(Clone, Debug)]
pub struct PendingVoiceSubmit {
    pub tab_id: u64,
    pub agent: Agent,
    pub started: Instant,
    pub before_prompt: Option<String>,
    pub last_prompt: Option<String>,
    pub last_prompt_change: Instant,
    pub saw_prompt_change: bool,
    pub saw_composer: bool,
    pub last_output: Instant,
    pub saw_output: bool,
    pub saw_busy: bool,
    pub busy_cleared_at: Option<Instant>,
    pub submitted_prompt: Option<String>,
    pub enter_sent_at: Option<Instant>,
    pub attempts: u8,
}

impl PendingVoiceSubmit {
    pub fn new(
        tab_id: u64,
        agent: Agent,
        now: Instant,
        before_prompt: Option<String>,
        current_prompt: Option<String>,
    ) -> Self {
        let saw_composer = before_prompt.is_some() || current_prompt.is_some();
        Self {
            tab_id,
            agent,
            started: now,
            before_prompt,
            last_prompt: current_prompt,
            last_prompt_change: now,
            saw_prompt_change: false,
            saw_composer,
            last_output: now,
            saw_output: false,
            saw_busy: false,
            busy_cleared_at: None,
            submitted_prompt: None,
            enter_sent_at: None,
            attempts: 0,
        }
    }

    pub fn note_content_change(&mut self, now: Instant) {
        self.saw_output = true;
        self.last_output = now;
    }

    pub fn next_poll_at(&self, now: Instant) -> Instant {
        now + SUBMIT_POLL_STEP
    }

    pub fn poll(&mut self, now: Instant, busy: bool, prompt: Option<&str>) -> SubmitAction {
        if busy {
            self.saw_busy = true;
            self.busy_cleared_at = None;
            self.last_output = now;
        } else if self.saw_busy && self.busy_cleared_at.is_none() {
            self.busy_cleared_at = Some(now);
        }

        // Verification phase: confirm Enter actually submitted the composer draft.
        if let Some(sent_at) = self.enter_sent_at {
            if !self.saw_composer {
                return SubmitAction::Done;
            }
            let Some(cur) = prompt else {
                return SubmitAction::Done;
            };
            if cur.is_empty() || self.before_prompt.as_deref() == Some(cur) {
                return SubmitAction::Done;
            }
            let submitted = self.submitted_prompt.as_deref().unwrap_or("");
            if !same_or_extended_draft(submitted, cur) {
                return SubmitAction::Done;
            }
            if cur != submitted {
                // Trailing words landed after an ignored Enter; wait for them to settle before retrying.
                self.last_prompt = Some(cur.to_owned());
                self.last_prompt_change = now;
                self.saw_prompt_change = true;
                self.submitted_prompt = None;
                self.enter_sent_at = None;
                return SubmitAction::Wait;
            }
            if busy && now < self.started + SUBMIT_MAX_WAIT {
                return SubmitAction::Wait;
            }
            if now >= sent_at + SUBMIT_VERIFY_RETRY {
                if self.attempts < SUBMIT_MAX_ATTEMPTS {
                    self.attempts += 1;
                    self.enter_sent_at = Some(now);
                    return SubmitAction::SendEnter;
                }
                return SubmitAction::Done;
            }
            return SubmitAction::Wait;
        }

        // Waiting-for-transcript phase.
        if let Some(cur) = prompt {
            self.saw_composer = true;
            if self.last_prompt.as_deref() != Some(cur) {
                self.last_prompt = Some(cur.to_owned());
                self.last_prompt_change = now;
                self.saw_prompt_change = true;
            }
        }
        if busy && now < self.started + SUBMIT_MAX_WAIT {
            return SubmitAction::Wait;
        }
        if self.saw_composer {
            let has_dictated_text = self
                .last_prompt
                .as_deref()
                .is_some_and(|cur| !cur.is_empty() && self.before_prompt.as_deref() != Some(cur));
            if !has_dictated_text {
                return if now >= self.started + SUBMIT_WAIT_FIRST_WORDS {
                    SubmitAction::Done
                } else {
                    SubmitAction::Wait
                };
            }
            let mut deadline = if self.saw_prompt_change {
                self.last_prompt_change + SUBMIT_SETTLE_AFTER_PROMPT_CHANGE
            } else {
                self.started + SUBMIT_SETTLE_INITIAL_WITH_TEXT
            };
            if let Some(cleared) = self.busy_cleared_at {
                deadline = deadline.max(cleared + SUBMIT_SETTLE_AFTER_BUSY);
            }
            deadline = deadline.min(self.started + SUBMIT_MAX_WAIT);
            if now >= deadline {
                self.submitted_prompt = self.last_prompt.clone();
                self.enter_sent_at = Some(now);
                self.attempts += 1;
                return SubmitAction::SendEnter;
            }
            SubmitAction::Wait
        } else {
            let mut deadline = if self.saw_output {
                self.last_output + SUBMIT_SETTLE_FALLBACK_OUTPUT
            } else {
                self.started + SUBMIT_SETTLE_INITIAL_WITH_TEXT
            };
            if let Some(cleared) = self.busy_cleared_at {
                deadline = deadline.max(cleared + SUBMIT_SETTLE_AFTER_BUSY);
            }
            deadline = deadline.min(self.started + SUBMIT_MAX_WAIT);
            if now >= deadline {
                self.enter_sent_at = Some(now);
                self.attempts += 1;
                return SubmitAction::SendEnter;
            }
            SubmitAction::Wait
        }
    }
}

fn same_or_extended_draft(submitted: &str, current: &str) -> bool {
    if current.is_empty() {
        return false;
    }
    if current == submitted {
        return true;
    }
    let sub_chars: Vec<char> = submitted.chars().flat_map(char::to_lowercase).collect();
    let cur_chars: Vec<char> = current.chars().flat_map(char::to_lowercase).collect();
    let prefix_len = sub_chars.len().min(12);
    if prefix_len >= 4
        && cur_chars.len() >= prefix_len
        && sub_chars[..prefix_len] == cur_chars[..prefix_len]
    {
        return true;
    }
    let sub_words: Vec<String> = submitted.split_whitespace().map(str::to_lowercase).collect();
    if sub_words.is_empty() {
        return false;
    }
    let cur_words: Vec<String> = current.split_whitespace().map(str::to_lowercase).collect();
    let matches = sub_words.iter().filter(|w| cur_words.contains(w)).count();
    matches * 2 >= sub_words.len()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaudeVoiceMode {
    Hold,
    Tap,
    Disabled,
}

/// Returns true when the foreground agent has a built-in native voice command supported by the MVP.
pub const fn supports_native_voice(agent: Option<Agent>) -> bool {
    matches!(agent, Some(Agent::Claude | Agent::Antigravity))
}

/// Short command badge shown inside the floating voice pill.
pub const fn command_badge(agent: Agent) -> &'static str {
    match agent {
        Agent::Claude | Agent::Antigravity => "/voice",
        _ => "voice",
    }
}

/// Reads `~/.claude/settings.json` to see whether Claude Code voice mode is enabled and whether
/// it uses push-to-talk (`hold`) or tap-to-toggle (`tap`).
pub fn read_claude_voice_mode() -> ClaudeVoiceMode {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return ClaudeVoiceMode::Hold;
    };
    let path = home.join(".claude").join("settings.json");
    let Ok(text) = std::fs::read_to_string(path) else {
        return ClaudeVoiceMode::Hold;
    };
    parse_claude_voice_mode(&text)
}

pub(crate) fn parse_claude_voice_mode(json: &str) -> ClaudeVoiceMode {
    let compact: String = json.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.contains("\"voiceEnabled\":false") || compact.contains("\"voice\":{\"enabled\":false") {
        return ClaudeVoiceMode::Disabled;
    }
    if compact.contains("\"voice\":") && compact.contains("\"mode\":\"tap\"") {
        return ClaudeVoiceMode::Tap;
    }
    if compact.contains("\"voiceEnabled\":true") || compact.contains("\"voice\":{\"enabled\":true") {
        return ClaudeVoiceMode::Hold;
    }
    ClaudeVoiceMode::Disabled
}

/// Read-only PipeWire (`pw-record`) / PulseAudio (`parec`) RMS audio level monitor.
/// PipeWire multiplexes the microphone across clients so this never conflicts with Claude or `agy`.
/// All subprocess spawning, blocking reads, and reaping run on a detached background thread so
/// starting or cancelling voice input on the UI thread never stalls.
struct AudioMeter {
    child: Arc<Mutex<Option<Child>>>,
    stop: Arc<AtomicBool>,
    level: Arc<AtomicU32>,
}

impl AudioMeter {
    fn start() -> Option<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let level = Arc::new(AtomicU32::new(0.0f32.to_bits()));
        let child_slot: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));
        let stop_bg = Arc::clone(&stop);
        let level_bg = Arc::clone(&level);
        let child_bg = Arc::clone(&child_slot);
        std::thread::Builder::new()
            .name("rustty-voice-meter".into())
            .spawn(move || {
                if stop_bg.load(Ordering::Acquire) {
                    return;
                }
                let mut child = match spawn_capture(
                    "pw-record",
                    &["--raw", "--latency", "32ms", "--quality", "0", "--format", "s16", "--rate", "16000", "--channels", "1", "-"],
                )
                .or_else(|| {
                    spawn_capture(
                        "parec",
                        &["--raw", "--latency-msec=32", "--format=s16le", "--rate=16000", "--channels=1"],
                    )
                }) {
                    Some(child) => child,
                    None => return,
                };
                let Some(mut stdout) = child.stdout.take() else {
                    let _ = child.kill();
                    let _ = child.wait();
                    return;
                };
                // Hold the lock only to publish or cancel the handle — never across spawn/read/wait.
                {
                    let mut slot = child_bg.lock().unwrap_or_else(|e| e.into_inner());
                    if stop_bg.load(Ordering::Acquire) {
                        drop(slot);
                        let _ = child.kill();
                        let _ = child.wait();
                        return;
                    }
                    *slot = Some(child);
                }

                // 512 s16le samples @ 16 kHz = 32 ms per RMS window.
                let mut buf = [0u8; 1024];
                let mut smooth = 0.0f32;
                while !stop_bg.load(Ordering::Relaxed) {
                    let mut filled = 0;
                    while filled < buf.len() {
                        match stdout.read(&mut buf[filled..]) {
                            Ok(0) | Err(_) => {
                                reap_child(&child_bg);
                                return;
                            }
                            Ok(n) => filled += n,
                        }
                    }
                    let mut sum_sq = 0.0f64;
                    for chunk in buf.chunks_exact(2) {
                        let sample = i16::from_le_bytes([chunk[0], chunk[1]]) as f64 / 32768.0;
                        sum_sq += sample * sample;
                    }
                    let rms = (sum_sq / 512.0).sqrt() as f32;
                    // Speech RMS typically lands in 0.01..0.18; apply a gentle curve for vivid bars.
                    let boosted = (rms * 7.5).powf(0.72).clamp(0.0, 1.0);
                    smooth = if boosted > smooth {
                        smooth * 0.35 + boosted * 0.65
                    } else {
                        smooth * 0.72 + boosted * 0.28
                    };
                    level_bg.store(smooth.to_bits(), Ordering::Relaxed);
                }
                reap_child(&child_bg);
            })
            .ok()?;
        Some(Self {
            child: child_slot,
            stop,
            level,
        })
    }

    fn level(&self) -> f32 {
        f32::from_bits(self.level.load(Ordering::Relaxed))
    }
}

fn reap_child(slot: &Mutex<Option<Child>>) {
    let child = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(mut child) = child {
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Drop for AudioMeter {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Send non-blocking SIGKILL only; the background worker unblocks from stdout and reaps `wait()`.
        if let Some(child) = self.child.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            let _ = child.kill();
        }
    }
}

fn spawn_capture(program: &str, args: &[&str]) -> Option<Child> {
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()
}

/// Active voice recording session bound to one tab.
pub struct VoiceSession {
    pub tab_id: u64,
    pub agent: Agent,
    pub started: Instant,
    pub claude_mode: ClaudeVoiceMode,
    /// True while the user is holding the push-to-talk key (Copilot / Right Ctrl).
    pub ptt_holding: bool,
    /// `(super_held, shift_held)` recorded when Copilot (`F23`) was pressed so releasing any chord modifier ends PTT.
    pub ptt_chord_mods: (bool, bool),
    /// Prompt text captured immediately before starting voice input, used to ignore unchanged placeholders.
    pub before_prompt: Option<String>,
    next_pulse: Option<Instant>,
    next_frame: Instant,
    meter: Option<AudioMeter>,
    bars: [f32; WAVE_BARS],
    phase: f32,
}

impl VoiceSession {
    /// Starts a voice session for `agent` and returns the initial PTY bytes to send.
    pub fn start(tab_id: u64, agent: Agent) -> (Self, Vec<u8>) {
        Self::start_with_ptt(tab_id, agent, false)
    }

    /// Starts a voice session, optionally in push-to-talk hold mode.
    pub fn start_with_ptt(tab_id: u64, agent: Agent, ptt_holding: bool) -> (Self, Vec<u8>) {
        Self::start_with_chord(tab_id, agent, ptt_holding, (false, false), None)
    }

    pub fn start_with_chord(
        tab_id: u64,
        agent: Agent,
        ptt_holding: bool,
        ptt_chord_mods: (bool, bool),
        before_prompt: Option<String>,
    ) -> (Self, Vec<u8>) {
        let now = Instant::now();
        let claude_mode = if agent == Agent::Claude {
            read_claude_voice_mode()
        } else {
            ClaudeVoiceMode::Disabled
        };
        let (initial_bytes, next_pulse) = match agent {
            Agent::Claude => match claude_mode {
                ClaudeVoiceMode::Hold => (b" ".to_vec(), Some(now + CLAUDE_HOLD_PULSE)),
                ClaudeVoiceMode::Tap => (b" ".to_vec(), None),
                ClaudeVoiceMode::Disabled => (b"/voice\r".to_vec(), None),
            },
            // Antigravity (`agy`) binds native `/voice` dictation toggle directly to F5 (`CSI 15 ~`),
            // which starts and stops cleanly even when the prompt already contains text.
            Agent::Antigravity => (b"\x1b[15~".to_vec(), None),
            _ => (Vec::new(), None),
        };
        let meter = if agent == Agent::Claude && claude_mode == ClaudeVoiceMode::Disabled {
            None
        } else {
            AudioMeter::start()
        };
        let session = Self {
            tab_id,
            agent,
            started: now,
            claude_mode,
            ptt_holding,
            ptt_chord_mods,
            before_prompt,
            next_pulse,
            next_frame: now + WAVE_FRAME_STEP,
            meter,
            bars: [0.16; WAVE_BARS],
            phase: 0.0,
        };
        (session, initial_bytes)
    }

    /// Bytes to send when the user finishes recording normally (Stop / Enter / toggle off).
    pub fn stop_bytes(&self) -> Vec<u8> {
        match self.agent {
            Agent::Claude => match self.claude_mode {
                // Stopping the space-repeat pulses releases Claude's push-to-talk cleanly.
                ClaudeVoiceMode::Hold => Vec::new(),
                ClaudeVoiceMode::Tap => b" ".to_vec(),
                ClaudeVoiceMode::Disabled => Vec::new(),
            },
            // Second F5 stops `agy` `/voice` dictation and transcribes straight into the prompt.
            Agent::Antigravity => b"\x1b[15~".to_vec(),
            _ => Vec::new(),
        }
    }

    /// Bytes to send when the user cancels recording (`Esc`).
    pub fn cancel_bytes(&self) -> Vec<u8> {
        b"\x1b".to_vec()
    }

    /// Earliest next wakeup needed for space-repeat pulsing or waveform animation.
    pub fn next_wake(&self) -> Instant {
        match self.next_pulse {
            Some(pulse) => pulse.min(self.next_frame),
            None => self.next_frame,
        }
    }

    /// Advances timers. Returns `(optional_pty_bytes, should_redraw_pill)`.
    pub fn tick(&mut self, now: Instant) -> (Option<&'static [u8]>, bool) {
        let mut pty_bytes = None;
        if let Some(pulse_at) = self.next_pulse
            && now >= pulse_at
        {
            self.next_pulse = Some(now + CLAUDE_HOLD_PULSE);
            pty_bytes = Some(b" ".as_slice());
        }
        let mut redraw = false;
        if now >= self.next_frame {
            self.next_frame = now + WAVE_FRAME_STEP;
            self.phase += 0.34;
            let amp = self.meter.as_ref().map_or_else(
                || 0.28 + 0.18 * (self.phase * 0.7).sin().abs(),
                AudioMeter::level,
            );
            self.update_bars(amp);
            redraw = true;
        }
        (pty_bytes, redraw)
    }

    fn update_bars(&mut self, amp: f32) {
        let half = (WAVE_BARS as f32 - 1.0) * 0.5;
        for (idx, bar) in self.bars.iter_mut().enumerate() {
            let norm = (idx as f32 - half) / half.max(1.0); // -1..1
            let envelope = (1.0 - norm * norm * 0.72).max(0.22);
            let ripple = 0.55 + 0.45 * (self.phase * 1.45 + idx as f32 * 0.92).sin().abs();
            let target = (0.14 + amp * 0.86 * envelope * ripple).clamp(0.12, 1.0);
            *bar = *bar * 0.38 + target * 0.62;
        }
    }

    pub fn bars(&self) -> [f32; WAVE_BARS] {
        self.bars
    }

    pub fn elapsed_secs(&self) -> u64 {
        self.started.elapsed().as_secs()
    }

    pub fn elapsed_label(&self) -> String {
        let secs = self.elapsed_secs();
        format!("{}:{:02}", secs / 60, secs % 60)
    }
}

/// Returns `(total_cols, action_chip_cols)` for the floating voice pill label so the rounded
/// trailing button chip (`↑ send`, `■ Esc`, or `× Esc`) always wraps its glyph and text symmetrically.
pub fn pill_text_metrics(timer: &str, badge: &str, mode: VoicePillMode) -> (u16, u16) {
    let base = timer.chars().count() + 2 + badge.chars().count();
    match mode {
        VoicePillMode::Hold => ((base + 2 + 6) as u16, 6),
        VoicePillMode::HandsFree => ((base + 3 + 5) as u16, 5),
        VoicePillMode::Sending => ((base + 2 + 5) as u16, 5),
    }
}

/// Renders the compact text row placed on the right half of the floating voice pill:
/// - Push-to-talk hold: `0:04  /voice  ↑ send`
/// - Hands-free: `0:04  /voice   ■ Esc`
/// - Sending: `sending…  /voice  × Esc`
pub fn render_pill_text(timer: &str, badge: &str, mode: VoicePillMode, theme: Theme) -> (u16, Vec<Cell>) {
    let fg = theme.fg.pack();
    let bg = theme.bg.pack();
    let muted = theme.muted.pack();
    let (gap, glyph, hint) = match mode {
        VoicePillMode::Hold => ("  ", "↑", " send"),
        VoicePillMode::HandsFree => ("   ", "■", " Esc"),
        VoicePillMode::Sending => ("  ", "×", " Esc"),
    };
    let text = format!("{timer}  {badge}{gap}{glyph}{hint}");
    let cols = text.chars().count() as u16;
    let mut cells = vec![Cell::blank(fg, bg); usize::from(cols)];

    let mut col = 0usize;
    let paint_seg = |cells: &mut [Cell], col: &mut usize, seg: &str, color: u32, flags: u32| {
        for ch in seg.chars() {
            if *col >= cells.len() {
                break;
            }
            cells[*col] = Cell {
                cp: ch as u32,
                fg: color,
                bg,
                flags,
            };
            *col += 1;
        }
    };
    paint_seg(&mut cells, &mut col, timer, fg, BOLD);
    paint_seg(&mut cells, &mut col, "  ", muted, 0);
    paint_seg(&mut cells, &mut col, badge, muted, 0);
    paint_seg(&mut cells, &mut col, gap, muted, 0);
    paint_seg(&mut cells, &mut col, glyph, fg, BOLD);
    paint_seg(&mut cells, &mut col, hint, muted, DIM);
    (cols, cells)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_claude_voice_modes_from_settings_json() {
        assert_eq!(
            parse_claude_voice_mode(r#"{"voiceEnabled": true, "voice": {"enabled": true, "mode": "hold"}}"#),
            ClaudeVoiceMode::Hold
        );
        assert_eq!(
            parse_claude_voice_mode(r#"{"voiceEnabled": true, "voice": {"enabled": true, "mode": "tap"}}"#),
            ClaudeVoiceMode::Tap
        );
        assert_eq!(
            parse_claude_voice_mode(r#"{"voiceEnabled": false}"#),
            ClaudeVoiceMode::Disabled
        );
        assert_eq!(parse_claude_voice_mode(r#"{"theme": "dark"}"#), ClaudeVoiceMode::Disabled);
    }

    #[test]
    fn native_voice_support_targets_claude_and_antigravity() {
        assert!(supports_native_voice(Some(Agent::Claude)));
        assert!(supports_native_voice(Some(Agent::Antigravity)));
        assert!(!supports_native_voice(Some(Agent::Codex)));
        assert!(!supports_native_voice(Some(Agent::Cursor)));
        assert!(!supports_native_voice(Some(Agent::Grok)));
        assert!(!supports_native_voice(Some(Agent::Kiro)));
        assert!(!supports_native_voice(None));
    }

    #[test]
    fn audio_meter_drop_is_non_blocking() {
        let meter = AudioMeter::start();
        let t0 = Instant::now();
        drop(meter);
        assert!(t0.elapsed() < Duration::from_millis(50), "drop blocked for {:?}", t0.elapsed());
    }

    #[test]
    fn recording_clearing_immediately_does_not_fire_enter_early() {
        let t0 = Instant::now();
        let mut p = PendingVoiceSubmit::new(
            1,
            Agent::Antigravity,
            t0,
            Some(String::new()),
            Some("hello".into()),
        );
        // CLI shows Recording at +1ms and immediately removes it at +10ms.
        assert_eq!(p.poll(t0 + Duration::from_millis(1), true, Some("hello")), SubmitAction::Wait);
        assert_eq!(p.poll(t0 + Duration::from_millis(10), false, Some("hello")), SubmitAction::Wait);
        // Must NOT fire at +270ms (old premature bug).
        assert_eq!(p.poll(t0 + Duration::from_millis(270), false, Some("hello")), SubmitAction::Wait);
        assert_eq!(p.poll(t0 + Duration::from_millis(1099), false, Some("hello")), SubmitAction::Wait);
        // Fires after initial settle window (1100ms).
        assert_eq!(p.poll(t0 + Duration::from_millis(1100), false, Some("hello")), SubmitAction::SendEnter);
    }

    #[test]
    fn trailing_words_delay_enter_until_prompt_settles() {
        let t0 = Instant::now();
        let mut p = PendingVoiceSubmit::new(
            1,
            Agent::Antigravity,
            t0,
            Some(String::new()),
            Some("first".into()),
        );
        assert_eq!(p.poll(t0 + Duration::from_millis(600), false, Some("first second")), SubmitAction::Wait);
        assert_eq!(p.poll(t0 + Duration::from_millis(1200), false, Some("first second third")), SubmitAction::Wait);
        // 1200 + 750 = 1950ms.
        assert_eq!(p.poll(t0 + Duration::from_millis(1949), false, Some("first second third")), SubmitAction::Wait);
        assert_eq!(p.poll(t0 + Duration::from_millis(1950), false, Some("first second third")), SubmitAction::SendEnter);
    }

    #[test]
    fn empty_or_unchanged_prompt_waits_for_first_words_or_aborts_without_enter() {
        let t0 = Instant::now();
        let mut arrives = PendingVoiceSubmit::new(
            1,
            Agent::Antigravity,
            t0,
            Some("Auto mode placeholder".into()),
            Some("Auto mode placeholder".into()),
        );
        assert_eq!(
            arrives.poll(t0 + Duration::from_millis(1200), false, Some("Auto mode placeholder")),
            SubmitAction::Wait
        );
        assert_eq!(
            arrives.poll(t0 + Duration::from_millis(1800), false, Some("ditado")),
            SubmitAction::Wait
        );
        assert_eq!(
            arrives.poll(t0 + Duration::from_millis(2549), false, Some("ditado")),
            SubmitAction::Wait
        );
        assert_eq!(
            arrives.poll(t0 + Duration::from_millis(2550), false, Some("ditado")),
            SubmitAction::SendEnter
        );

        let mut silent = PendingVoiceSubmit::new(
            2,
            Agent::Antigravity,
            t0,
            Some(String::new()),
            Some(String::new()),
        );
        assert_eq!(silent.poll(t0 + Duration::from_millis(3499), false, Some("")), SubmitAction::Wait);
        assert_eq!(silent.poll(t0 + Duration::from_millis(3500), false, Some("")), SubmitAction::Done);
    }

    #[test]
    fn verified_submit_completes_when_prompt_clears_or_changes() {
        let t0 = Instant::now();
        let cases: Vec<Option<&str>> = vec![Some(""), Some("placeholder"), Some("unrelated text"), None];
        for after in cases {
            let mut p = PendingVoiceSubmit::new(
                1,
                Agent::Antigravity,
                t0,
                Some("placeholder".into()),
                Some("meu prompt ditado".into()),
            );
            assert_eq!(
                p.poll(t0 + Duration::from_millis(1100), false, Some("meu prompt ditado")),
                SubmitAction::SendEnter
            );
            assert_eq!(p.poll(t0 + Duration::from_millis(1200), false, after), SubmitAction::Done);
        }
    }

    #[test]
    fn ignored_enter_retries_after_550ms_and_stops_at_max_attempts() {
        let t0 = Instant::now();
        let mut p = PendingVoiceSubmit::new(
            1,
            Agent::Antigravity,
            t0,
            Some(String::new()),
            Some("teste de envio".into()),
        );
        assert_eq!(
            p.poll(t0 + Duration::from_millis(1100), false, Some("teste de envio")),
            SubmitAction::SendEnter
        );
        assert_eq!(
            p.poll(t0 + Duration::from_millis(1649), false, Some("teste de envio")),
            SubmitAction::Wait
        );
        assert_eq!(
            p.poll(t0 + Duration::from_millis(1650), false, Some("teste de envio")),
            SubmitAction::SendEnter
        );
        assert_eq!(
            p.poll(t0 + Duration::from_millis(2200), false, Some("teste de envio")),
            SubmitAction::SendEnter
        );
        assert_eq!(p.attempts, SUBMIT_MAX_ATTEMPTS);
        assert_eq!(
            p.poll(t0 + Duration::from_millis(2750), false, Some("teste de envio")),
            SubmitAction::Done
        );
    }

    #[test]
    fn late_word_after_ignored_enter_resets_settle_before_retry() {
        let t0 = Instant::now();
        let mut p = PendingVoiceSubmit::new(
            1,
            Agent::Antigravity,
            t0,
            Some(String::new()),
            Some("envia isso".into()),
        );
        assert_eq!(
            p.poll(t0 + Duration::from_millis(1100), false, Some("envia isso")),
            SubmitAction::SendEnter
        );
        // Late word arrives 200ms after first Enter was ignored.
        assert_eq!(
            p.poll(t0 + Duration::from_millis(1300), false, Some("envia isso agora")),
            SubmitAction::Wait
        );
        // Should wait 750ms after 1300ms (2050ms) rather than retrying at 1650ms.
        assert_eq!(
            p.poll(t0 + Duration::from_millis(1650), false, Some("envia isso agora")),
            SubmitAction::Wait
        );
        assert_eq!(
            p.poll(t0 + Duration::from_millis(2049), false, Some("envia isso agora")),
            SubmitAction::Wait
        );
        assert_eq!(
            p.poll(t0 + Duration::from_millis(2050), false, Some("envia isso agora")),
            SubmitAction::SendEnter
        );
    }

    #[test]
    fn pill_text_metrics_match_rendered_columns() {
        let theme = crate::color::theme(0);
        let (hold_cols, hold_chip) = pill_text_metrics("0:05", "/voice", VoicePillMode::Hold);
        let (rendered_hold, _) = render_pill_text("0:05", "/voice", VoicePillMode::Hold, theme);
        assert_eq!(hold_cols, rendered_hold);
        assert_eq!(hold_chip, 6, "covers full '↑ send'");

        let (hf_cols, hf_chip) = pill_text_metrics("0:05", "/voice", VoicePillMode::HandsFree);
        let (rendered_hf, _) = render_pill_text("0:05", "/voice", VoicePillMode::HandsFree, theme);
        assert_eq!(hf_cols, rendered_hf);
        assert_eq!(hf_chip, 5, "covers full '■ Esc'");

        let (send_cols, send_chip) = pill_text_metrics("sending…", "/voice", VoicePillMode::Sending);
        let (rendered_send, _) = render_pill_text("sending…", "/voice", VoicePillMode::Sending, theme);
        assert_eq!(send_cols, rendered_send);
        assert_eq!(send_chip, 5, "covers full '× Esc'");
    }
}
