//! Native voice button routing for AI CLIs (`/voice` in Claude Code, `/record` in Antigravity)
//! paired with a lightweight PipeWire microphone RMS meter for the floating GPU waveform pill.

use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::agent::Agent;
use crate::cell::{BOLD, Cell, DIM};
use crate::color::Theme;

/// Number of vertical waveform bars displayed inside the floating voice pill.
pub const WAVE_BARS: usize = 12;

const CLAUDE_HOLD_PULSE: Duration = Duration::from_millis(60);
const WAVE_FRAME_STEP: Duration = Duration::from_millis(45);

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
struct AudioMeter {
    child: Option<Child>,
    stop: Arc<AtomicBool>,
    level: Arc<AtomicU32>,
    worker: Option<JoinHandle<()>>,
}

impl AudioMeter {
    fn start() -> Option<Self> {
        let mut child = spawn_capture("pw-record", &["--format", "s16", "--rate", "16000", "--channels", "1", "-"])
            .or_else(|| spawn_capture("parec", &["--format=s16le", "--rate=16000", "--channels=1"]))?;
        let mut stdout = child.stdout.take()?;
        let stop = Arc::new(AtomicBool::new(false));
        let level = Arc::new(AtomicU32::new(0.0f32.to_bits()));
        let stop_bg = Arc::clone(&stop);
        let level_bg = Arc::clone(&level);
        let worker = std::thread::Builder::new()
            .name("rustty-voice-meter".into())
            .spawn(move || {
                // 512 s16le samples @ 16 kHz = 32 ms per RMS window.
                let mut buf = [0u8; 1024];
                let mut smooth = 0.0f32;
                while !stop_bg.load(Ordering::Relaxed) {
                    let mut filled = 0;
                    while filled < buf.len() {
                        match stdout.read(&mut buf[filled..]) {
                            Ok(0) | Err(_) => return,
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
            })
            .ok();
        Some(Self {
            child: Some(child),
            stop,
            level,
            worker,
        })
    }

    fn level(&self) -> f32 {
        f32::from_bits(self.level.load(Ordering::Relaxed))
    }
}

impl Drop for AudioMeter {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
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
    next_pulse: Option<Instant>,
    next_frame: Instant,
    meter: Option<AudioMeter>,
    bars: [f32; WAVE_BARS],
    phase: f32,
}

impl VoiceSession {
    /// Starts a voice session for `agent` and returns the initial PTY bytes to send.
    pub fn start(tab_id: u64, agent: Agent) -> (Self, Vec<u8>) {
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
        let meter = AudioMeter::start();
        let session = Self {
            tab_id,
            agent,
            started: now,
            claude_mode,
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

    pub fn elapsed_label(&self) -> String {
        let secs = self.started.elapsed().as_secs();
        format!("{}:{:02}", secs / 60, secs % 60)
    }
}

/// Renders the compact text row placed on the right half of the floating voice pill:
/// `0:04  /voice  ■ Esc`
pub fn render_pill_text(timer: &str, badge: &str, theme: Theme) -> (u16, Vec<Cell>) {
    let fg = theme.fg.pack();
    let bg = theme.bg.pack();
    let muted = theme.muted.pack();
    let text = format!("{timer}  {badge}   ■ Esc");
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
    paint_seg(&mut cells, &mut col, "   ", muted, 0);
    paint_seg(&mut cells, &mut col, "■", fg, BOLD);
    paint_seg(&mut cells, &mut col, " Esc", muted, DIM);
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
}
