//! Per-tab activity and task-completion state machine.
//!
//! Tracks whether each tab is idle, actively working (with optional explicit progress),
//! or waiting for user attention after finishing a task while out of focus.

use std::time::{Duration, Instant};

use crate::agent::Agent;
use crate::term::{ExplicitTabStatus, TermProgress, TermSignals};

/// Ignore PTY output right after a keystroke so local shell echo is never mistaken for work.
const INPUT_ECHO_GRACE: Duration = Duration::from_millis(350);
/// How long an interactive program (e.g. an AI CLI) must stay quiet before heuristic work settles.
const OUTPUT_IDLE_SETTLE: Duration = Duration::from_millis(2500);
/// Minimum duration of heuristic work before firing a desktop notification on completion.
const MIN_NOTIFY_BURST: Duration = Duration::from_secs(3);
/// Suppress duplicate notifications on the same tab (e.g. explicit OSC 9/BEL followed by idle settle).
const NOTIFY_COOLDOWN: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TabStatus {
    /// Quiet / waiting at prompt.
    Idle,
    /// Actively working; `progress` is `Some(0..=100)` when reported via OSC `9;4`.
    Working { progress: Option<u8> },
    /// Waiting for user input, approval, or confirmation (persists until input or renewed work).
    NeedsAction,
    /// Finished a task or command while out of focus.
    Done,
    /// Finished a task or command with an error.
    Error,
}

impl TabStatus {
    pub const fn is_attention(self) -> bool {
        matches!(self, Self::NeedsAction | Self::Done | Self::Error)
    }
}

/// Classifies an OSC notification into a semantic tab status.
pub fn classify_notification(title: Option<&str>, body: &str) -> TabStatus {
    let mut combined = String::with_capacity(body.len() + title.map_or(0, str::len) + 1);
    if let Some(title) = title {
        combined.push_str(title);
        combined.push(' ');
    }
    combined.push_str(body);
    let lower = combined.to_ascii_lowercase();
    const ERROR_TERMS: &[&str] = &["error", "failed", "erro", "falhou", "crashed"];
    if ERROR_TERMS.iter().any(|term| lower.contains(term)) {
        return TabStatus::Error;
    }
    const ACTION_TERMS: &[&str] = &[
        "permission",
        "approve",
        "approval",
        "allow",
        "confirm",
        "input",
        "question",
        "waiting",
        "action",
        "consent",
        "prompt",
        "permiss",
        "aprova",
        "aguardando",
        "atenção",
        "atencao",
        "resposta",
    ];
    if ACTION_TERMS.iter().any(|term| lower.contains(term)) {
        return TabStatus::NeedsAction;
    }
    TabStatus::Done
}

/// Checks the last 12 non-empty lines of terminal output for interactive approval or choice cues.
pub fn detect_needs_action_prompt(recent_text: &str) -> bool {
    const PROMPT_CUES: &[&str] = &[
        "do you want to proceed",
        "do you want to run",
        "do you want to",
        "would you like to",
        "allow once",
        "allow always",
        "allow for this session",
        "yes, allow",
        "yes, proceed",
        "esc to cancel",
        "[y/n]",
        "(y/n)",
        "press enter to continue",
        "waiting for your",
        "needs your",
        "choose an option",
        "select an option",
        "enter to select",
        "needs you",
        "enter select",
    ];
    let tail: Vec<&str> = recent_text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .rev()
        .take(12)
        .collect();
    tail.into_iter().any(|line| {
        let lower = line.to_ascii_lowercase();
        PROMPT_CUES.iter().any(|cue| lower.contains(cue))
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TitleActivity {
    None,
    Working,
    Done,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Alert {
    pub title: Option<String>,
    pub body: String,
}

pub struct TabActivity {
    status: TabStatus,
    /// Explicit OSC `9;4` progress state when active.
    osc_progress: Option<Option<u8>>,
    /// True while the OSC title carries a spinner prefix (e.g. Claude's Braille spinner).
    title_working: bool,
    /// True while a foreground process other than the shell itself owns the PTY.
    has_fg_job: bool,
    /// Start of the current continuous working span.
    working_since: Option<Instant>,
    /// Last time the tab produced substantive PTY output outside input echo grace.
    last_output: Option<Instant>,
    /// Last time the user sent keyboard/paste input to this tab.
    last_input: Option<Instant>,
    /// Last time a desktop notification was emitted for this tab.
    last_notified: Option<Instant>,
}

impl Default for TabActivity {
    fn default() -> Self {
        Self::new()
    }
}

impl TabActivity {
    pub fn new() -> Self {
        Self {
            status: TabStatus::Idle,
            osc_progress: None,
            title_working: false,
            has_fg_job: false,
            working_since: None,
            last_output: None,
            last_input: None,
            last_notified: None,
        }
    }

    pub fn status(&self) -> TabStatus {
        self.status
    }

    pub fn is_working(&self) -> bool {
        matches!(self.status, TabStatus::Working { .. })
    }

    pub fn is_attention(&self) -> bool {
        self.status.is_attention()
    }

    /// Records user input sent to this tab's PTY and clears any attention badge including `NeedsAction`.
    pub fn on_input(&mut self, now: Instant) -> bool {
        self.last_input = Some(now);
        if self.status.is_attention() {
            self.status = if self.active_work_signal() {
                TabStatus::Working { progress: self.osc_progress.flatten() }
            } else {
                TabStatus::Idle
            };
            true
        } else {
            false
        }
    }

    /// Clears `Done`/`Error` badges when the user views this tab in a focused window.
    /// `NeedsAction` is preserved until the user actually sends input or renewed work begins.
    pub fn clear_attention(&mut self) -> bool {
        if matches!(self.status, TabStatus::Done | TabStatus::Error) {
            self.status = if self.active_work_signal() {
                TabStatus::Working { progress: self.osc_progress.flatten() }
            } else {
                TabStatus::Idle
            };
            true
        } else {
            false
        }
    }

    /// Applies terminal signals drained from the PTY reader.
    /// `focused` is true only when this tab is the active tab AND the window has desktop focus.
    /// `recent_text` is evaluated lazily only when work settles or standalone BEL arrives.
    /// Returns `(visual_changed, optional_alert_to_notify)`.
    pub fn on_signals<F>(
        &mut self,
        signals: &TermSignals,
        title_activity: Option<TitleActivity>,
        focused: bool,
        now: Instant,
        mut recent_text: F,
    ) -> (bool, Option<Alert>)
    where
        F: FnMut() -> Option<String>,
    {
        let prev = self.status;
        let mut alert: Option<Alert> = None;

        // 0. Explicit Rustty status protocol (OSC 777;rustty-status;<state>)
        if let Some(explicit) = signals.explicit_status {
            match explicit {
                ExplicitTabStatus::Working => {
                    self.begin_work(now);
                    self.status = TabStatus::Working { progress: self.osc_progress.flatten() };
                }
                ExplicitTabStatus::NeedsAction => {
                    self.finish_work_tracking();
                    self.status = TabStatus::NeedsAction;
                    if !focused {
                        alert = self.maybe_emit_alert(
                            now,
                            None,
                            "Aguardando sua ação".into(),
                            true,
                        );
                    }
                }
                ExplicitTabStatus::Done => {
                    self.osc_progress = None;
                    self.title_working = false;
                    self.finish_work_tracking();
                    if !focused {
                        self.status = TabStatus::Done;
                        alert = self.maybe_emit_alert(
                            now,
                            None,
                            "Tarefa finalizada".into(),
                            true,
                        );
                    } else {
                        self.status = TabStatus::Idle;
                    }
                }
                ExplicitTabStatus::Error => {
                    self.osc_progress = None;
                    self.title_working = false;
                    self.finish_work_tracking();
                    if !focused {
                        self.status = TabStatus::Error;
                        alert = self.maybe_emit_alert(
                            now,
                            None,
                            "Tarefa finalizada com erro".into(),
                            true,
                        );
                    } else {
                        self.status = TabStatus::Idle;
                    }
                }
                ExplicitTabStatus::Idle => {
                    self.osc_progress = None;
                    self.title_working = false;
                    self.finish_work_tracking();
                    self.status = TabStatus::Idle;
                }
            }
        }

        // 1. Explicit desktop notifications (OSC 9 / 99 / 777)
        if let Some(last) = signals.notifications.last() {
            self.finish_work_tracking();
            let classified = classify_notification(last.title.as_deref(), &last.body);
            if classified == TabStatus::NeedsAction {
                self.status = TabStatus::NeedsAction;
                if !focused {
                    alert = self.maybe_emit_alert(
                        now,
                        last.title.clone(),
                        last.body.clone(),
                        true,
                    );
                }
            } else if !focused {
                self.status = classified;
                alert = self.maybe_emit_alert(
                    now,
                    last.title.clone(),
                    last.body.clone(),
                    true,
                );
            } else {
                self.status = TabStatus::Idle;
            }
        }

        // 2. Explicit OSC 9;4 progress
        if let Some(progress) = signals.progress {
            match progress {
                TermProgress::Normal(pct) => {
                    self.osc_progress = Some(Some(pct));
                    self.begin_work(now);
                    self.status = TabStatus::Working { progress: Some(pct) };
                }
                TermProgress::Paused(_) => {
                    self.osc_progress = None;
                    self.finish_work_tracking();
                    self.status = TabStatus::NeedsAction;
                    if !focused && alert.is_none() {
                        alert = self.maybe_emit_alert(
                            now,
                            None,
                            "Aguardando sua ação".into(),
                            false,
                        );
                    }
                }
                TermProgress::Indeterminate => {
                    self.osc_progress = Some(None);
                    self.begin_work(now);
                    self.status = TabStatus::Working { progress: None };
                }
                TermProgress::Error(_) => {
                    self.osc_progress = None;
                    self.finish_work_tracking();
                    if !focused {
                        self.status = TabStatus::Error;
                        if alert.is_none() {
                            alert = self.maybe_emit_alert(
                                now,
                                None,
                                "Tarefa finalizada com erro".into(),
                                false,
                            );
                        }
                    } else {
                        self.status = TabStatus::Idle;
                    }
                }
                TermProgress::Clear => {
                    let was_working = self.osc_progress.take().is_some() || self.is_working();
                    if was_working && !self.title_working {
                        let long_enough = self.burst_long_enough(now);
                        self.finish_work_tracking();
                        let needs_action = recent_text()
                            .as_deref()
                            .is_some_and(detect_needs_action_prompt);
                        if needs_action {
                            self.status = TabStatus::NeedsAction;
                            if !focused && alert.is_none() {
                                alert = self.maybe_emit_alert(
                                    now,
                                    None,
                                    "Aguardando sua ação".into(),
                                    false,
                                );
                            }
                        } else if !focused && long_enough {
                            self.status = TabStatus::Done;
                            if alert.is_none() {
                                alert = self.maybe_emit_alert(
                                    now,
                                    None,
                                    "Tarefa finalizada".into(),
                                    false,
                                );
                            }
                        } else if !self.is_attention() {
                            self.status = TabStatus::Idle;
                        }
                    }
                }
            }
        }

        // 3. OSC title activity (e.g. Claude's Braille spinner -> idle glyph)
        if let Some(activity) = title_activity {
            match activity {
                TitleActivity::Working => {
                    self.title_working = true;
                    self.begin_work(now);
                    self.status = TabStatus::Working { progress: self.osc_progress.flatten() };
                }
                TitleActivity::Done | TitleActivity::None => {
                    let was_title_working = std::mem::replace(&mut self.title_working, false);
                    if was_title_working && self.osc_progress.is_none() {
                        let long_enough = self.burst_long_enough(now);
                        self.finish_work_tracking();
                        let needs_action = recent_text()
                            .as_deref()
                            .is_some_and(detect_needs_action_prompt);
                        if needs_action {
                            self.status = TabStatus::NeedsAction;
                            if !focused && alert.is_none() {
                                alert = self.maybe_emit_alert(
                                    now,
                                    None,
                                    "Aguardando sua ação".into(),
                                    false,
                                );
                            }
                        } else if !focused && (long_enough || activity == TitleActivity::Done) {
                            self.status = TabStatus::Done;
                            if alert.is_none() {
                                alert = self.maybe_emit_alert(
                                    now,
                                    None,
                                    "Tarefa finalizada".into(),
                                    false,
                                );
                            }
                        } else if !self.is_attention() {
                            self.status = TabStatus::Idle;
                        }
                    }
                }
            }
        }

        // 3.5. OSC 133;D shell command completion
        if let Some(code) = signals.command_exit {
            let was_working = self.is_working();
            let long_enough = self.burst_long_enough(now);
            if was_working && self.osc_progress.is_none() && !self.title_working {
                self.finish_work_tracking();
            }
            if code != 0 {
                if !focused {
                    self.status = TabStatus::Error;
                    if alert.is_none() {
                        alert = self.maybe_emit_alert(
                            now,
                            None,
                            "Comando falhou".into(),
                            false,
                        );
                    }
                } else {
                    self.status = TabStatus::Idle;
                }
            } else if was_working {
                if !focused && long_enough {
                    self.status = TabStatus::Done;
                    if alert.is_none() {
                        alert = self.maybe_emit_alert(
                            now,
                            None,
                            "Comando finalizado".into(),
                            false,
                        );
                    }
                } else if !self.is_attention() {
                    self.status = TabStatus::Idle;
                }
            }
        }

        // 4. Standalone BEL (0x07)
        if signals.bell {
            let was_working = self.is_working();
            if was_working && self.osc_progress.is_none() && !self.title_working {
                self.finish_work_tracking();
            }
            let needs_action = !was_working
                || recent_text()
                    .as_deref()
                    .is_some_and(detect_needs_action_prompt);
            if needs_action {
                self.status = TabStatus::NeedsAction;
                if !focused && alert.is_none() {
                    alert = self.maybe_emit_alert(
                        now,
                        None,
                        "Aguardando sua ação".into(),
                        false,
                    );
                }
            } else if !focused {
                self.status = TabStatus::Done;
                if alert.is_none() {
                    alert = self.maybe_emit_alert(now, None, "Tarefa finalizada".into(), false);
                }
            } else if was_working && !self.active_work_signal() {
                self.status = TabStatus::Idle;
            }
        }

        // 5. Substantive PTY output heuristic (for CLIs / commands without explicit OSC signals)
        if signals.output {
            let within_echo = self
                .last_input
                .is_some_and(|at| now.saturating_duration_since(at) < INPUT_ECHO_GRACE);
            if !within_echo && self.has_fg_job && alert.is_none() && signals.explicit_status.is_none() {
                self.last_output = Some(now);
                self.begin_work(now);
                if !self.is_attention() || focused {
                    self.status = TabStatus::Working { progress: self.osc_progress.flatten() };
                }
            }
        }

        (self.status != prev, alert)
    }

    /// Updates foreground job status (from `/proc` / `tcgetpgrp`) and settles quiet heuristic work.
    pub fn on_poll<F>(
        &mut self,
        has_fg_job: bool,
        focused: bool,
        now: Instant,
        mut recent_text: F,
    ) -> (bool, Option<Alert>)
    where
        F: FnMut() -> Option<String>,
    {
        let prev = self.status;
        let prev_fg = self.has_fg_job;
        self.has_fg_job = has_fg_job;
        let mut alert = None;

        // Case A: foreground shell command exited back to the shell prompt.
        if prev_fg && !has_fg_job {
            let was_working = self.is_working();
            let long_enough = self.burst_long_enough(now);
            self.osc_progress = None;
            self.title_working = false;
            self.finish_work_tracking();
            if was_working {
                if !focused && long_enough {
                    self.status = TabStatus::Done;
                    alert = self.maybe_emit_alert(now, None, "Comando finalizado".into(), false);
                } else if !self.is_attention() {
                    self.status = TabStatus::Idle;
                }
            }
        }

        // Case B: interactive CLI (agent stays in foreground) went quiet after producing output.
        if self.is_working()
            && self.osc_progress.is_none()
            && !self.title_working
            && let Some(last_out) = self.last_output
            && now.saturating_duration_since(last_out) >= OUTPUT_IDLE_SETTLE
        {
            let long_enough = self.burst_long_enough(last_out);
            self.finish_work_tracking();
            let needs_action = recent_text()
                .as_deref()
                .is_some_and(detect_needs_action_prompt);
            if needs_action {
                self.status = TabStatus::NeedsAction;
                if !focused {
                    alert = self.maybe_emit_alert(now, None, "Aguardando sua ação".into(), false);
                }
            } else if !focused && long_enough {
                self.status = TabStatus::Done;
                alert = self.maybe_emit_alert(now, None, "Tarefa finalizada".into(), false);
            } else if !self.is_attention() {
                self.status = TabStatus::Idle;
            }
        }

        (self.status != prev, alert)
    }

    /// Next instant when heuristic quiet-settle should be re-checked, if any.
    pub fn next_settle(&self) -> Option<Instant> {
        if self.is_working() && self.osc_progress.is_none() && !self.title_working {
            self.last_output.map(|at| at + OUTPUT_IDLE_SETTLE)
        } else {
            None
        }
    }

    fn active_work_signal(&self) -> bool {
        self.osc_progress.is_some() || self.title_working || self.last_output.is_some()
    }

    fn begin_work(&mut self, now: Instant) {
        if self.working_since.is_none() {
            self.working_since = Some(now);
        }
    }

    fn finish_work_tracking(&mut self) {
        self.working_since = None;
        self.last_output = None;
    }

    fn burst_long_enough(&self, end: Instant) -> bool {
        self.working_since
            .is_some_and(|start| end.saturating_duration_since(start) >= MIN_NOTIFY_BURST)
    }

    fn maybe_emit_alert(
        &mut self,
        now: Instant,
        title: Option<String>,
        body: String,
        explicit: bool,
    ) -> Option<Alert> {
        if !explicit
            && self
                .last_notified
                .is_some_and(|at| now.saturating_duration_since(at) < NOTIFY_COOLDOWN)
        {
            return None;
        }
        self.last_notified = Some(now);
        Some(Alert { title, body })
    }
}

/// Formats a desktop notification `(summary, body)` referencing the exact tab and agent.
pub fn format_notification(
    tab_number: usize,
    tab_title: &str,
    agent: Option<Agent>,
    alert: &Alert,
) -> (String, String) {
    let tab_ref = format!("Aba {tab_number}");
    let clean_title = tab_title.trim();
    let summary = match agent {
        Some(agent) => {
            let name = agent.name();
            if clean_title.is_empty() || clean_title.eq_ignore_ascii_case(name) {
                format!("{name} · {tab_ref}")
            } else {
                format!("{name} · {tab_ref} — {clean_title}")
            }
        }
        None => {
            if clean_title.is_empty() || clean_title == "shell" {
                tab_ref
            } else {
                format!("{tab_ref} — {clean_title}")
            }
        }
    };
    let body = match &alert.title {
        Some(extra) if !extra.is_empty() && !summary.contains(extra.as_str()) => {
            format!("{extra}: {}", alert.body)
        }
        _ => alert.body.clone(),
    };
    (summary, body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::term::TermNotification;

    #[test]
    fn spinner_title_transitions_to_done_and_notifies_when_unfocused() {
        let mut act = TabActivity::new();
        let t0 = Instant::now();

        let (changed, alert) = act.on_signals(&TermSignals::default(), Some(TitleActivity::Working), false, t0, || None);
        assert!(changed);
        assert!(alert.is_none());
        assert_eq!(act.status(), TabStatus::Working { progress: None });

        let t1 = t0 + Duration::from_secs(4);
        let (changed, alert) = act.on_signals(&TermSignals::default(), Some(TitleActivity::Done), false, t1, || None);
        assert!(changed);
        assert_eq!(act.status(), TabStatus::Done);
        assert!(alert.is_some());

        // Focusing the tab clears Done.
        assert!(act.clear_attention());
        assert_eq!(act.status(), TabStatus::Idle);
    }

    #[test]
    fn focused_tab_never_emits_notification_or_done() {
        let mut act = TabActivity::new();
        let t0 = Instant::now();
        let sig = TermSignals {
            notifications: vec![TermNotification { title: None, body: "Finished".into() }],
            ..Default::default()
        };
        let (_, alert) = act.on_signals(&sig, None, true, t0, || None);
        assert!(alert.is_none());
        assert_eq!(act.status(), TabStatus::Idle);
    }

    #[test]
    fn keystroke_echo_does_not_trigger_working_state() {
        let mut act = TabActivity::new();
        let t0 = Instant::now();
        act.on_poll(true, true, t0, || None);
        act.on_input(t0);

        let sig = TermSignals { output: true, ..Default::default() };
        let (changed, _) = act.on_signals(&sig, None, true, t0 + Duration::from_millis(100), || None);
        assert!(!changed);
        assert_eq!(act.status(), TabStatus::Idle);

        // Output after the echo grace window starts Working.
        let (changed, _) = act.on_signals(&sig, None, true, t0 + Duration::from_millis(500), || None);
        assert!(changed);
        assert_eq!(act.status(), TabStatus::Working { progress: None });
    }

    #[test]
    fn heuristic_output_settles_and_notifies_after_long_burst() {
        let mut act = TabActivity::new();
        let t0 = Instant::now();
        act.on_poll(true, false, t0, || None);

        let out = TermSignals { output: true, ..Default::default() };
        act.on_signals(&out, None, false, t0, || None);
        assert_eq!(act.status(), TabStatus::Working { progress: None });

        // Keeps outputting for 4 seconds
        act.on_signals(&out, None, false, t0 + Duration::from_secs(4), || None);
        assert_eq!(act.status(), TabStatus::Working { progress: None });

        // Quiet for 3 seconds -> settles into Done + Alert
        let (changed, alert) = act.on_poll(true, false, t0 + Duration::from_secs(7), || None);
        assert!(changed);
        assert_eq!(act.status(), TabStatus::Done);
        assert!(alert.is_some());
    }

    #[test]
    fn needs_action_persists_on_focus_and_clears_on_input() {
        let mut act = TabActivity::new();
        let t0 = Instant::now();
        let sig = TermSignals {
            notifications: vec![TermNotification {
                title: Some("Claude".into()),
                body: "Permission needed to run command".into(),
            }],
            ..Default::default()
        };
        let (changed, alert) = act.on_signals(&sig, None, false, t0, || None);
        assert!(changed);
        assert!(alert.is_some());
        assert_eq!(act.status(), TabStatus::NeedsAction);

        // Glancing at the tab does NOT clear NeedsAction.
        assert!(!act.clear_attention());
        assert_eq!(act.status(), TabStatus::NeedsAction);

        // Sending input clears NeedsAction.
        assert!(act.on_input(t0 + Duration::from_secs(2)));
        assert_eq!(act.status(), TabStatus::Idle);
    }

    #[test]
    fn semantic_signals_map_paused_error_exit_and_explicit_states() {
        let mut act = TabActivity::new();
        let t0 = Instant::now();

        let paused = TermSignals { progress: Some(TermProgress::Paused(50)), ..Default::default() };
        act.on_signals(&paused, None, false, t0, || None);
        assert_eq!(act.status(), TabStatus::NeedsAction);

        let err = TermSignals { progress: Some(TermProgress::Error(0)), ..Default::default() };
        act.on_signals(&err, None, false, t0 + Duration::from_secs(6), || None);
        assert_eq!(act.status(), TabStatus::Error);
        assert!(act.clear_attention());
        assert_eq!(act.status(), TabStatus::Idle);

        let fail_exit = TermSignals { command_exit: Some(1), ..Default::default() };
        act.on_signals(&fail_exit, None, false, t0 + Duration::from_secs(12), || None);
        assert_eq!(act.status(), TabStatus::Error);

        let explicit = TermSignals {
            explicit_status: Some(ExplicitTabStatus::NeedsAction),
            ..Default::default()
        };
        act.on_signals(&explicit, None, true, t0 + Duration::from_secs(18), || None);
        assert_eq!(act.status(), TabStatus::NeedsAction);
    }

    #[test]
    fn prompt_detection_and_notification_classification() {
        assert_eq!(classify_notification(None, "Build failed"), TabStatus::Error);
        assert_eq!(classify_notification(Some("Claude"), "Waiting for approval"), TabStatus::NeedsAction);
        assert_eq!(classify_notification(Some("Codex"), "Tests passed"), TabStatus::Done);

        assert!(detect_needs_action_prompt("Running...\nDo you want to proceed?\n> Yes, allow once"));
        assert!(detect_needs_action_prompt("Continue? [y/N]"));
        assert!(!detect_needs_action_prompt("All 42 tests passed.\nReady for next task."));
    }

    #[test]
    fn formats_notification_with_agent_and_tab_reference() {
        let alert = Alert { title: None, body: "Build concluído".into() };
        let (sum, body) = format_notification(2, "rustty", Some(Agent::Claude), &alert);
        assert_eq!(sum, "Claude · Aba 2 — rustty");
        assert_eq!(body, "Build concluído");

        let (sum2, _) = format_notification(1, "Claude", Some(Agent::Claude), &alert);
        assert_eq!(sum2, "Claude · Aba 1");
    }
}
