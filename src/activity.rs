//! Per-tab activity and task-completion state machine.
//!
//! Tracks whether each tab is idle, actively working (with optional explicit progress),
//! or waiting for user attention after finishing a task while out of focus.

use std::time::{Duration, Instant};

use crate::agent::Agent;
use crate::term::{TermProgress, TermSignals};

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
    /// Finished a task or requested attention while out of focus.
    Attention,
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
        self.status == TabStatus::Attention
    }

    /// Records user input sent to this tab's PTY and clears any unread attention state.
    pub fn on_input(&mut self, now: Instant) -> bool {
        self.last_input = Some(now);
        self.clear_attention()
    }

    /// Clears the unread attention badge when the user views this tab in a focused window.
    pub fn clear_attention(&mut self) -> bool {
        if self.status == TabStatus::Attention {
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
    /// Returns `(visual_changed, optional_alert_to_notify)`.
    pub fn on_signals(
        &mut self,
        signals: &TermSignals,
        title_activity: Option<TitleActivity>,
        focused: bool,
        now: Instant,
    ) -> (bool, Option<Alert>) {
        let prev = self.status;
        let mut alert: Option<Alert> = None;

        // 1. Explicit desktop notifications (OSC 9 / 99 / 777)
        if let Some(last) = signals.notifications.last() {
            self.finish_work_tracking();
            if !focused {
                self.status = TabStatus::Attention;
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
                TermProgress::Normal(pct) | TermProgress::Paused(pct) => {
                    self.osc_progress = Some(Some(pct));
                    self.begin_work(now);
                    self.status = TabStatus::Working { progress: Some(pct) };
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
                        self.status = TabStatus::Attention;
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
                        if !focused && long_enough {
                            self.status = TabStatus::Attention;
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
                        if !focused && (long_enough || activity == TitleActivity::Done) {
                            self.status = TabStatus::Attention;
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

        // 4. Standalone BEL (0x07)
        if signals.bell {
            let was_working = self.is_working();
            if was_working && self.osc_progress.is_none() && !self.title_working {
                self.finish_work_tracking();
            }
            if !focused {
                self.status = TabStatus::Attention;
                if alert.is_none() {
                    let body = if was_working {
                        "Tarefa finalizada"
                    } else {
                        "Aguardando atenção"
                    };
                    alert = self.maybe_emit_alert(now, None, body.into(), false);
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
            if !within_echo && self.has_fg_job && alert.is_none() {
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
    pub fn on_poll(
        &mut self,
        has_fg_job: bool,
        focused: bool,
        now: Instant,
    ) -> (bool, Option<Alert>) {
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
                    self.status = TabStatus::Attention;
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
            if !focused && long_enough {
                self.status = TabStatus::Attention;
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
    fn spinner_title_transitions_to_attention_and_notifies_when_unfocused() {
        let mut act = TabActivity::new();
        let t0 = Instant::now();

        let (changed, alert) = act.on_signals(&TermSignals::default(), Some(TitleActivity::Working), false, t0);
        assert!(changed);
        assert!(alert.is_none());
        assert_eq!(act.status(), TabStatus::Working { progress: None });

        let t1 = t0 + Duration::from_secs(4);
        let (changed, alert) = act.on_signals(&TermSignals::default(), Some(TitleActivity::Done), false, t1);
        assert!(changed);
        assert_eq!(act.status(), TabStatus::Attention);
        assert!(alert.is_some());

        // Focusing the tab clears attention.
        assert!(act.clear_attention());
        assert_eq!(act.status(), TabStatus::Idle);
    }

    #[test]
    fn focused_tab_never_emits_notification_or_attention() {
        let mut act = TabActivity::new();
        let t0 = Instant::now();
        let sig = TermSignals {
            notifications: vec![TermNotification { title: None, body: "Finished".into() }],
            ..Default::default()
        };
        let (_, alert) = act.on_signals(&sig, None, true, t0);
        assert!(alert.is_none());
        assert_eq!(act.status(), TabStatus::Idle);
    }

    #[test]
    fn keystroke_echo_does_not_trigger_working_state() {
        let mut act = TabActivity::new();
        let t0 = Instant::now();
        act.on_poll(true, true, t0);
        act.on_input(t0);

        let sig = TermSignals { output: true, ..Default::default() };
        let (changed, _) = act.on_signals(&sig, None, true, t0 + Duration::from_millis(100));
        assert!(!changed);
        assert_eq!(act.status(), TabStatus::Idle);

        // Output after the echo grace window starts Working.
        let (changed, _) = act.on_signals(&sig, None, true, t0 + Duration::from_millis(500));
        assert!(changed);
        assert_eq!(act.status(), TabStatus::Working { progress: None });
    }

    #[test]
    fn heuristic_output_settles_and_notifies_after_long_burst() {
        let mut act = TabActivity::new();
        let t0 = Instant::now();
        act.on_poll(true, false, t0);

        let out = TermSignals { output: true, ..Default::default() };
        act.on_signals(&out, None, false, t0);
        assert_eq!(act.status(), TabStatus::Working { progress: None });

        // Keeps outputting for 4 seconds
        act.on_signals(&out, None, false, t0 + Duration::from_secs(4));
        assert_eq!(act.status(), TabStatus::Working { progress: None });

        // Quiet for 3 seconds -> settles into Attention + Alert
        let (changed, alert) = act.on_poll(true, false, t0 + Duration::from_secs(7));
        assert!(changed);
        assert_eq!(act.status(), TabStatus::Attention);
        assert!(alert.is_some());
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
