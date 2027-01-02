use std::os::fd::AsFd;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use anyhow::Context;
use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, PollTimeout};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey};
use winit::platform::modifier_supplement::KeyEventExtModifierSupplement;
#[cfg(target_os = "macos")]
use winit::platform::macos::{ActiveEventLoopExtMacOS, WindowAttributesExtMacOS};
#[cfg(target_os = "linux")]
use winit::platform::x11::WindowAttributesExtX11;
use winit::window::{CursorIcon, Icon, ResizeDirection, Window, WindowId};

#[cfg(target_os = "linux")]
use crate::activate::Activator;
use crate::activity::{self, TabActivity, TabStatus};
use crate::agent::{self, Agent};
#[cfg(target_os = "linux")]
use crate::blur::Blur;
use crate::desktop::{TitleAction, TitlebarPrefs};
#[cfg(target_os = "linux")]
use crate::dnd::{Dnd, DndEvent};
use crate::clipboard::{self, Clipboard};
use crate::color::{self, Theme};
use crate::confirm::{self, Choice, Dialog};
use crate::copy::{BlockKind, CopyBlock, TranscriptBlock, TranscriptCache};
use crate::font::{Atlas, Face};
use crate::gpu::{
    GlassShape, Renderer, GLASS_BAR, GLASS_BLOCK_CARD, GLASS_BUTTON, GLASS_COPY_BUTTON,
    GLASS_DIVIDER, GLASS_DOT, GLASS_KEYCAP, GLASS_LIMITS_ICON, GLASS_SHEET,
    GLASS_TAB_BADGE, GLASS_TAB_HOVER, GLASS_TAB_ROBOT, GLASS_TAB_STATUS, GLASS_TAB_STRIP,
    GLASS_TOGGLE, GLASS_VOICE_BAR,
    GLASS_VOICE_BUTTON,
    GLASS_VOICE_PILL, ICON_CHECK, ICON_CLOSE, ICON_COPY, ICON_LIMITS_CRIT, ICON_LIMITS_OK,
    ICON_LIMITS_WARN, ICON_MAXIMIZE, ICON_MENU, ICON_MINIMIZE, ICON_PLUS, ICON_RESTORE,
    ICON_SCROLL_DOWN,
};
use crate::input::{self, Input};
use crate::keymap::{KeyAction, KeyChord};
use crate::limits::{self, Health as LimitsHealth, Popover, PopoverHit};
use crate::menu::{self, MainMenuAction, MainMenuState, MenuCategory, MenuContext, RenderedMainMenu};
#[cfg(target_os = "linux")]
use crate::notify::Notifier;
use crate::npu::{Indexer, Scheduler};
use crate::openwith::{self, ContextMenu, MenuAction, OpenWithState};
use crate::pty::Pty;
use crate::remote::{
    self, RemoteAvailableAgent, RemoteCommand, RemoteHub, RemoteLimitInfo, RemoteServer,
    RemoteStateSnapshot, RemoteTabInfo,
};
use crate::search::{self, SearchHit, SearchState};
use crate::session::{
    self, BannerAction, BootRecovery, ClosedStack, ClosedTab, RenderedBanner, RenderedTabMenu,
    RestoreBanner, RestoreMode, SessionSnapshot, SessionStore, TabEntry, TabMenuAction,
    TabMenuState, TabMenuTarget,
};
use crate::settings::{self, Panel, PanelHit, Ui};
use crate::tabs::{self, Bar, BarHit};
use crate::term::{Snapshot, Term, TermSignals};
use crate::titlebar::{self, TitleBar, TitleHit};
use crate::voice::{self, VoiceSession, WAVE_BARS};

#[derive(Debug)]
enum Wake {
    Frame(u64),
    Closed(u64),
    Limits(limits::Snapshot),
    TabSignal(u64, TermSignals),
    #[cfg(target_os = "macos")]
    MacTitlePress { double: bool },
    #[cfg(target_os = "linux")]
    ActivateTab { tab_id: u64, token: Option<String> },
    OpenWith(OpenWithState),
    #[cfg(target_os = "linux")]
    DroppedFiles(Vec<PathBuf>),
    Remote(RemoteCommand),
    Poll(PollResult),
}

struct PollJob {
    tabs: Vec<(u64, Option<i32>, i32)>,
    screen_terms: Vec<Arc<Mutex<Term>>>,
    check_fingerprint: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PollTab {
    id: u64,
    has_fg_job: bool,
    agent: Option<Agent>,
    cwd: Option<PathBuf>,
    session_id: Option<String>,
    agent_title: Option<String>,
}

#[derive(Debug)]
struct PollResult {
    tabs: Vec<PollTab>,
    transcript_blocks: Vec<(Agent, Arc<Vec<TranscriptBlock>>)>,
    captured_limit_persisted: bool,
    fingerprint: Option<limits::Fingerprint>,
}

fn start_poll_worker(proxy: EventLoopProxy<Wake>) -> Option<std::sync::mpsc::SyncSender<PollJob>> {
    let (tx, rx) = std::sync::mpsc::sync_channel::<PollJob>(1);
    std::thread::Builder::new()
        .name("rustty-poll".into())
        .spawn(move || {
            let mut last_screen_capture: Option<(String, u8, Option<u8>)> = None;
            let mut screen_seen: Vec<(usize, u64)> = Vec::new();
            let mut transcripts = TranscriptCache::default();
            let mut last_tabs: Option<Vec<PollTab>> = None;
            let mut last_transcripts: Option<Vec<(Agent, usize)>> = None;
            let mut last_fingerprint: Option<limits::Fingerprint> = None;
            while let Ok(job) = rx.recv() {
                let mut tabs = Vec::with_capacity(job.tabs.len());
                let mut seen_agents: Vec<Agent> = Vec::new();
                for (id, fg_group, shell_pid) in job.tabs {
                    let has_fg_job = fg_group.is_some_and(|group| group > 0 && group != shell_pid);
                    let found = fg_group.and_then(|group| agent::foreground_process(group, shell_pid));
                    let agent = found.map(|(a, _)| a);
                    #[cfg(target_os = "linux")]
                    let cwd = std::fs::read_link(format!("/proc/{shell_pid}/cwd")).ok();
                    #[cfg(target_os = "macos")]
                    let cwd = crate::macos::process_cwd(shell_pid);
                    let session_id = found.and_then(|(a, pid)| {
                        agent::session_id(a, pid, fg_group.unwrap_or(0), cwd.as_deref())
                    });
                    let agent_title = agent.and_then(|a| agent::session_title(a, session_id.as_deref()));
                    if let Some(a) = agent
                        && !seen_agents.contains(&a)
                    {
                        seen_agents.push(a);
                    }
                    tabs.push(PollTab {
                        id,
                        has_fg_job,
                        agent,
                        cwd,
                        session_id,
                        agent_title,
                    });
                }
                let transcript_blocks: Vec<(Agent, Arc<Vec<TranscriptBlock>>)> = seen_agents
                    .into_iter()
                    .map(|agent| (agent, transcripts.blocks_for_agent(agent)))
                    .collect();
                let mut captured_limit_persisted = false;
                if !job.screen_terms.is_empty() {
                    let now_unix = SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    screen_seen.retain(|(key, _)| {
                        job.screen_terms.iter().any(|term| Arc::as_ptr(term) as usize == *key)
                    });
                    for term_arc in &job.screen_terms {
                        let Ok(term) = term_arc.try_lock() else {
                            continue;
                        };
                        let key = Arc::as_ptr(term_arc) as usize;
                        let stamp = term.content_stamp();
                        if screen_seen.iter().any(|(seen, prev)| *seen == key && *prev == stamp) {
                            continue;
                        }
                        let screen = term.recent_text(80);
                        let stamp = term.content_stamp();
                        drop(term);
                        if let Some(slot) = screen_seen.iter_mut().find(|(seen, _)| *seen == key) {
                            slot.1 = stamp;
                        } else {
                            screen_seen.push((key, stamp));
                        }
                        if let Some(captured) = limits::parse_screen_limits(&screen, now_unix) {
                            let key = (
                                captured.id.clone(),
                                captured.percent,
                                captured.sub.as_ref().map(|sub| sub.percent),
                            );
                            if last_screen_capture.as_ref() != Some(&key) {
                                last_screen_capture = Some(key);
                                limits::persist_captured(&captured);
                                captured_limit_persisted = true;
                            }
                            break;
                        }
                    }
                }
                let fingerprint = job.check_fingerprint.then(limits::sources_fingerprint);
                let transcript_ids: Vec<(Agent, usize)> = transcript_blocks
                    .iter()
                    .map(|(agent, blocks)| (*agent, Arc::as_ptr(blocks) as usize))
                    .collect();
                let fingerprint_same = match &fingerprint {
                    None => true,
                    Some(fp) => last_fingerprint.as_ref() == Some(fp),
                };
                let unchanged = !captured_limit_persisted
                    && fingerprint_same
                    && last_tabs.as_ref() == Some(&tabs)
                    && last_transcripts.as_ref() == Some(&transcript_ids);
                if unchanged {
                    continue;
                }
                last_tabs = Some(tabs.clone());
                last_transcripts = Some(transcript_ids);
                if let Some(fp) = fingerprint.clone() {
                    last_fingerprint = Some(fp);
                }
                if proxy
                    .send_event(Wake::Poll(PollResult {
                        tabs,
                        transcript_blocks,
                        captured_limit_persisted,
                        fingerprint,
                    }))
                    .is_err()
                {
                    break;
                }
            }
        })
        .ok()?;
    Some(tx)
}

#[derive(Default)]
struct FrameSlot {
    ready: Option<Snapshot>,
    spare: Option<Snapshot>,
}

impl FrameSlot {
    fn take(&mut self) -> Option<Snapshot> {
        self.ready.take()
    }

    fn recycle(&mut self, snap: Snapshot) {
        if self.spare.is_none() {
            self.spare = Some(snap);
        }
    }
}

struct Session {
    pty: Arc<Pty>,
    term: Arc<Mutex<Term>>,
    reader: Option<JoinHandle<()>>,
    frame_pending: Arc<AtomicBool>,
    /// The window thread only draws this tab while it is in front.
    visible: Arc<AtomicBool>,
    /// Set right before hangup so `pty_loop` exits immediately instead of waiting on child EOF.
    closing: Arc<AtomicBool>,
    /// Latest grid + recycled buffer, swapped in without the parser waiting on the GPU.
    frames: Arc<Mutex<FrameSlot>>,
}

impl Session {
    fn spawn(
        id: u64,
        cols: u16,
        rows: u16,
        indexer: Indexer,
        remote: Arc<RemoteHub>,
        proxy: EventLoopProxy<Wake>,
        cwd: Option<&std::path::Path>,
    ) -> std::io::Result<Self> {
        let pty = Arc::new(Pty::spawn(cols, rows, cwd)?);
        let mut term = Term::new(cols, rows);
        term.set_copy_blocks_enabled(false);
        let term = Arc::new(Mutex::new(term));
        remote.register_tab(id, Arc::clone(&pty), Arc::clone(&term));
        let reader_fd = pty.reader_fd()?;
        let term_reader = Arc::clone(&term);
        let pty_writer = Arc::clone(&pty);
        let frame_pending = Arc::new(AtomicBool::new(false));
        let pending = Arc::clone(&frame_pending);
        let visible = Arc::new(AtomicBool::new(false));
        let shown = Arc::clone(&visible);
        let closing = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&closing);
        let frames = Arc::new(Mutex::new(FrameSlot::default()));
        let published = Arc::clone(&frames);
        let reader = std::thread::Builder::new()
            .name("rustty-pty".into())
            .spawn(move || pty_loop(id, reader_fd, term_reader, pty_writer, indexer, remote, proxy, pending, shown, stopping, published))
            .map_err(std::io::Error::other)?;
        Ok(Self {
            pty,
            term,
            reader: Some(reader),
            frame_pending,
            visible,
            closing,
            frames,
        })
    }
}

impl Session {
    /// Mutates the grid and leaves the result in the slot the window draws.
    fn update<R>(&self, f: impl FnOnce(&mut Term) -> R) -> R {
        let frames = Arc::clone(&self.frames);
        let mut term = self.term.lock().unwrap_or_else(|err| err.into_inner());
        let result = f(&mut term);
        publish_frame(&mut term, &frames);
        result
    }

    /// Scrolls the program that owns the live screen, or this tab's history.
    fn follow_selection(&self, steps: isize, col: u16, row: u16, pixel: (u32, u32)) -> Follow {
        let frames = Arc::clone(&self.frames);
        let mut term = self.term.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(bytes) = term.selection_scroll(steps, col, row, pixel) {
            return Follow::Program(bytes);
        }
        let before = term.view_top();
        term.scroll_view(steps);
        let top = (term.view_top() != before).then(|| term.view_top());
        if top.is_some() {
            publish_frame(&mut term, &frames);
        }
        Follow::History(top)
    }

    /// Scrolls this tab, or returns bytes the program asked to receive instead.
    fn wheel(&self, steps: isize, col: u16, row: u16, pixel: (u32, u32)) -> Follow {
        let frames = Arc::clone(&self.frames);
        let mut term = self.term.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(bytes) = term.wheel_write(steps, col, row, pixel) {
            return Follow::Program(bytes);
        }
        let before = term.view_top();
        term.scroll_view(steps);
        let top = (term.view_top() != before).then(|| term.view_top());
        if top.is_some() {
            publish_frame(&mut term, &frames);
        }
        Follow::History(top)
    }

    fn take_frame(&self) -> Option<Snapshot> {
        self.frames.lock().unwrap_or_else(|err| err.into_inner()).take()
    }

    fn recycle_frame(&self, snap: Snapshot) {
        self.frames.lock().unwrap_or_else(|err| err.into_inner()).recycle(snap);
    }
}

enum Follow {
    /// Bytes for the program that owns the viewport.
    Program(Vec<u8>),
    /// `Some` is the new absolute line of the first row, after this tab's history moved.
    History(Option<u64>),
}

/// Moves a finished grid into the slot the window thread draws, reusing the spare buffer.
fn publish_frame(term: &mut Term, frames: &Mutex<FrameSlot>) -> bool {
    let mut slot = frames.lock().unwrap_or_else(|err| err.into_inner());
    if let Some(pending) = slot.ready.as_ref() {
        term.keep_pending_damage(pending);
    }
    let mut snap = slot.spare.take().unwrap_or_default();
    term.snapshot_into(&mut snap);
    if snap.suspended && let Some(ready) = slot.ready.as_mut() {
        // A partial synchronized update must leave the last complete frame drawable.
        if snap.title_changed {
            ready.title.clear();
            ready.title.push_str(&snap.title);
            ready.title_changed = true;
        }
        slot.spare = Some(snap);
        return true;
    }
    if (!snap.suspended && snap.changed) || snap.title_changed {
        if !snap.title_changed && let Some(previous) = slot.ready.as_mut().filter(|old| old.title_changed) {
            snap.title = std::mem::take(&mut previous.title);
            snap.title_changed = true;
        }
        slot.spare = slot.ready.replace(snap);
    } else {
        slot.spare = Some(snap);
    }
    slot.ready.is_some()
}

impl Drop for Session {
    fn drop(&mut self) {
        self.closing.store(true, Ordering::Release);
        self.pty.hangup();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

fn pty_loop(
    id: u64,
    fd: std::os::fd::OwnedFd,
    term: Arc<Mutex<Term>>,
    pty: Arc<Pty>,
    indexer: Indexer,
    remote: Arc<RemoteHub>,
    proxy: EventLoopProxy<Wake>,
    frame_pending: Arc<AtomicBool>,
    visible: Arc<AtomicBool>,
    closing: Arc<AtomicBool>,
    frames: Arc<Mutex<FrameSlot>>,
) {
    let mut buf = [0u8; 64 * 1024];
    let mut pending = Vec::new();
    let mut last_output_wake: Option<Instant> = None;
    loop {
        if closing.load(Ordering::Acquire) {
            break;
        }
        let mut master_flags = PollFlags::POLLIN | PollFlags::POLLHUP;
        if pty.has_writes() {
            master_flags |= PollFlags::POLLOUT;
        }
        let (master_ready, wake_ready) = {
            let mut fds = [
                PollFd::new(fd.as_fd(), master_flags),
                PollFd::new(pty.wake_fd(), PollFlags::POLLIN),
            ];
            match nix::poll::poll(&mut fds, PollTimeout::NONE) {
                Ok(_) => {}
                Err(Errno::EINTR) => continue,
                Err(err) => {
                    tracing::debug!(%err, id, "pty poll ended");
                    if !closing.load(Ordering::Acquire) {
                        let _ = proxy.send_event(Wake::Closed(id));
                    }
                    break;
                }
            }
            (
                fds[0].revents().unwrap_or(PollFlags::empty()),
                fds[1].revents().unwrap_or(PollFlags::empty()),
            )
        };
        if closing.load(Ordering::Acquire) {
            break;
        }
        if wake_ready.contains(PollFlags::POLLIN) {
            pty.drain_wake();
        }
        if master_ready.contains(PollFlags::POLLOUT) || pty.has_writes() {
            pty.flush_writes();
        }
        let mut saw_output = false;
        if master_ready.intersects(PollFlags::POLLIN | PollFlags::POLLHUP | PollFlags::POLLERR) {
            match nix::unistd::read(&fd, &mut buf) {
                Ok(0) => {
                    if !closing.load(Ordering::Acquire) {
                        let _ = proxy.send_event(Wake::Closed(id));
                    }
                    break;
                }
                Ok(n) => {
                    fill_pending(&fd, &mut buf, n, &mut pending);
                    let mut offset = 0;
                    while offset < pending.len() {
                        let (used, job) = {
                            let mut term = term.lock().unwrap_or_else(|err| err.into_inner());
                            term.advance_until_image(&pending[offset..])
                        };
                        if used == 0 {
                            break;
                        }
                        offset += used;
                        if let Some(job) = job {
                            // Decode outside the lock, then apply before parsing the next command.
                            let image = Term::decode_image(&job);
                            let mut term = term.lock().unwrap_or_else(|err| err.into_inner());
                            term.finish_image(job, image);
                        }
                    }
                    saw_output = true;
                }
                Err(Errno::EAGAIN) | Err(Errno::EINTR) => {}
                Err(err) => {
                    tracing::debug!(%err, id, "pty read ended");
                    if !closing.load(Ordering::Acquire) {
                        let _ = proxy.send_event(Wake::Closed(id));
                    }
                    break;
                }
            }
        }
        if !saw_output {
            continue;
        }
        let (records, replies, signals, draw) = {
            let mut term = term.lock().unwrap_or_else(|err| err.into_inner());
            let records = term.take_index_records();
            let replies = term.take_replies();
            let signals = term.take_signals();
            // The grid is published here, on the reader thread. The window only swaps it in.
            let draw = visible.load(Ordering::Relaxed) && publish_frame(&mut term, &frames);
            (records, replies, signals, draw)
        };
        remote.notify_tab_output(id);
        indexer.index_records(records);
        if !replies.is_empty() {
            let _ = pty.write_all(&replies);
            pty.flush_writes();
        }
        // Urgent signals (BEL, OSC notifications/progress/title) wake the window at once.
        // Plain PTY output wakes at most every 250 ms so noisy background jobs stay cheap.
        let now = Instant::now();
        let send_signal = signals.has_urgent()
            || (signals.output
                && last_output_wake.is_none_or(|at| now.saturating_duration_since(at) >= Duration::from_millis(250)));
        if send_signal {
            if signals.output {
                last_output_wake = Some(now);
            }
            let _ = proxy.send_event(Wake::TabSignal(id, signals));
        }
        // A hidden tab keeps parsing on its own thread. Waking the window for
        // every chunk makes the key handler wait behind the other tab's frame.
        if draw && !frame_pending.swap(true, Ordering::AcqRel) {
            let _ = proxy.send_event(Wake::Frame(id));
        }
    }
}

struct Tab {
    id: u64,
    title: String,
    /// Name typed on the tab. The shell title stays in `title` and comes back when this is cleared.
    label: Option<String>,
    /// Latest known working directory (from spawn, OSC 7, or background poll).
    cwd: Option<PathBuf>,
    agent: Option<Agent>,
    /// Persistent palette index assigned the first time an AI agent runs in this tab.
    robot_color: Option<u8>,
    /// Active session/conversation ID for the currently running foreground agent.
    agent_session: Option<String>,
    /// External title for agents that do not emit OSC 0/2 titles (e.g. Antigravity `agy`).
    agent_title: Option<String>,
    /// Most recent AI agent seen on this tab, preserved for "Recently closed" metadata.
    last_agent: Option<Agent>,
    /// Optional validated LLM CLI resume command queued to run right after the shell initializes.
    pending_cmd: Option<(String, Instant)>,
    /// True once the user typed, pasted, renamed, or navigated in this tab.
    user_touched: bool,
    activity: TabActivity,
    session: Session,
}

/// Appends bytes already read, then drains whatever else is waiting, up to 1 MiB.
/// `pending` keeps its allocation across reads.
fn fill_pending(fd: &std::os::fd::OwnedFd, buf: &mut [u8], first: usize, pending: &mut Vec<u8>) {
    pending.clear();
    pending.extend_from_slice(&buf[..first]);
    while pending.len() < 1024 * 1024 {
        let mut probe = [PollFd::new(fd.as_fd(), PollFlags::POLLIN)];
        match nix::poll::poll(&mut probe, PollTimeout::ZERO) {
            Ok(ready) if ready > 0 => {}
            _ => break,
        }
        match nix::unistd::read(fd, buf) {
            Ok(0) | Err(Errno::EAGAIN) | Err(Errno::EINTR) => break,
            Ok(more) => pending.extend_from_slice(&buf[..more]),
            Err(_) => break,
        }
    }
}

fn tab_subject(tab: &Tab) -> &str {
    if let Some(title) = tab.agent_title.as_deref() {
        return title;
    }
    #[cfg(target_os = "linux")]
    return &tab.title;
    #[cfg(target_os = "macos")]
    return crate::macos::tab_caption(&tab.title, tab.agent);
}

fn visible_title(tab: &Tab) -> String {
    if let Some(label) = &tab.label {
        label.clone()
    } else {
        tabs::display_title(tab_subject(tab)).to_string()
    }
}

#[derive(Clone, Copy)]
struct TabDrag {
    index: usize,
    origin_x: f64,
    armed: bool,
}

struct TabLabelEdit {
    index: usize,
    draft: tabs::LabelDraft,
}

/// Pause between blinks of the caret in a tab label.
const LABEL_BLINK: Duration = Duration::from_millis(530);

/// Next status bar frame. Counts from the frame that was due, so late wakeups do not slow the
/// cadence, and starts over from `now` after a stall instead of catching up in a burst.
fn next_status_anim(due: Instant, now: Instant) -> Instant {
    let next = due + STATUS_ANIM_TICK;
    if next > now { next } else { now + STATUS_ANIM_TICK }
}

/// A cell as `(col, absolute line)`. The line survives scrolling, so a selection stays on its text.
type Point = (u16, u64);

/// Pause between steps of the scroll that follows a selection dragged past the grid.
const AUTOSCROLL_TICK: Duration = Duration::from_millis(35);

/// Frame cadence for the sliding bottom edge bar while a tab is actively working.
/// 60 FPS. At 20 FPS the 1.35 s sweep visibly stepped on a 120 Hz display. 120 FPS doubled
/// the compositor's work, too much for a 2 px bar.
const STATUS_ANIM_TICK: Duration = Duration::from_micros(16_667);
/// One-way sweep duration for the indeterminate ping-pong status bar.
const STATUS_SWEEP_SECS: f32 = 1.35;
/// Debounce window before coalesced session checkpoints are flushed to disk.
const SESSION_SAVE_DEBOUNCE: Duration = Duration::from_millis(1500);
/// Short delay after spawning a restored shell before sending an LLM CLI resume command.
const RESUME_CMD_DELAY: Duration = Duration::from_millis(250);

struct App {
    tabs: Vec<Tab>,
    active: usize,
    next_id: u64,
    npu: Scheduler,
    proxy: EventLoopProxy<Wake>,
    window: Option<Arc<Window>>,
    gpu: Option<Renderer>,
    /// Compositor blur behind the window. Asked for the first time glass mode is on.
    #[cfg(target_os = "linux")]
    blur: Option<Blur>,
    #[cfg(target_os = "linux")]
    blur_tried: bool,
    #[cfg(target_os = "macos")]
    backdrop: Option<crate::macos::glass::Backdrop>,
    #[cfg(target_os = "macos")]
    title_drag: Option<crate::macos::window_drag::TitleDrag>,
    /// Wayland `xdg-activation-v1` handle used to raise the window when a notification is clicked.
    #[cfg(target_os = "linux")]
    activator: Option<Activator>,
    /// Native Wayland `wl_data_device` drag-and-drop receiver (winit 0.30 omits Wayland DND).
    #[cfg(target_os = "linux")]
    dnd: Option<Dnd>,
    /// Background D-Bus notification sender and click listener.
    #[cfg(target_os = "linux")]
    notifier: Notifier,
    /// Embedded Mobile PWA server (Tailscale HTTPS + WebSocket + Web Push).
    remote: RemoteServer,
    /// True while this window has desktop focus.
    window_focused: bool,
    /// True while the compositor reports the window as completely occluded/hidden.
    window_occluded: bool,
    /// Persistent background worker for `/proc` agent scans, screen quota capture, and file fingerprints.
    poll_tx: Option<std::sync::mpsc::SyncSender<PollJob>>,
    status_anim_origin: Instant,
    status_anim_at: Option<Instant>,
    status_anim_dirty: bool,
    /// True while a desktop file drag is hovering over the window.
    file_drag_hover: bool,
    /// Files dropped in the current event burst, flushed together into the active PTY.
    dropped_files: Vec<PathBuf>,
    /// Open right-click "Open with…" context menu state, rendered layout, and card pixel geometry.
    open_with: Option<OpenWithState>,
    open_with_menu: Option<ContextMenu>,
    open_with_layout: Option<([f32; 4], f32, f32)>,
    open_with_dirty: bool,
    /// Tab & session persistence, closed-tab LIFO stack, crash restore banner, and tab bar menu.
    session_store: SessionStore,
    closed_tabs: ClosedStack,
    session_dirty_since: Option<Instant>,
    session_flushed_clean: bool,
    initial_win_size: Option<(u32, u32)>,
    initial_maximized: bool,
    restore_banner: Option<RestoreBanner>,
    restore_banner_view: Option<RenderedBanner>,
    restore_banner_layout: Option<([f32; 4], f32, f32)>,
    restore_banner_dirty: bool,
    tab_menu: Option<TabMenuState>,
    tab_menu_view: Option<RenderedTabMenu>,
    tab_menu_layout: Option<([f32; 4], f32, f32)>,
    tab_menu_dirty: bool,
    /// The tab whose complete frame is currently on the GPU.
    presented_tab: Option<u64>,
    face: Face,
    atlas: Atlas,
    mods: ModifiersState,
    font_size: f32,
    vsync: bool,
    grid_left: u32,
    /// Space between the title bar and the first row.
    grid_pad_top: u32,
    grid_cols: u16,
    grid_rows: u16,
    bar_dirty: bool,
    bar: Bar,
    title_bar: TitleBar,
    #[cfg(target_os = "macos")]
    macos_caption: String,
    last_title_click: Option<Instant>,
    title_hover: Option<TitleHit>,
    main_menu: Option<MainMenuState>,
    main_menu_view: Option<RenderedMainMenu>,
    main_menu_layout: Option<([f32; 4], f32, f32)>,
    main_menu_dirty: bool,
    limits_open: bool,
    limits_dirty: bool,
    limits_loading: bool,
    limits_selected: Option<usize>,
    /// Cached installed AI CLI agents exposed to the Mobile PWA launcher.
    available_agents: Vec<Agent>,
    limits_snap: limits::Snapshot,
    limits_popover: Option<Popover>,
    limits_fingerprint: limits::Fingerprint,
    next_limits_probe: Instant,
    last_limits_cmd: Option<Instant>,
    bar_hover: Option<tabs::BarHover>,
    tooltip_shown: bool,
    tooltip_at: Option<Instant>,
    tooltip_uploaded: bool,
    link_cell: Option<(u16, u16)>,
    hover_icon: CursorIcon,
    /// Ends of the selection as `(col, absolute line)`. See `Term::view_top`.
    selection: Option<(Point, Point)>,
    /// Last click point in the grid, kept across scrolling so click -> scroll -> Shift+click works.
    selection_anchor: Option<Point>,
    selecting: bool,
    press_moved: bool,
    press_cell: Point,
    anchor_cell: Point,
    /// Absolute line in the first row of the frame on screen.
    view_top: u64,
    /// Next step of the scroll that follows a selection dragged past the grid.
    autoscroll_at: Option<Instant>,
    /// Text under the finished selection. The selection stays while that text stays.
    selection_text: Option<String>,
    /// Output arrived since the selection text was last compared.
    selection_stale: bool,
    last_click: Option<(Instant, (u16, u16), u8)>,
    pending_link: Option<(Instant, String)>,
    selection_dirty: bool,
    clipboard: Clipboard,
    key_app_cursor: bool,
    key_alt: bool,
    key_bracketed: bool,
    panel_dirty: bool,
    panel: Option<Panel>,
    panel_hover: Option<PanelHit>,
    confirm_close: bool,
    confirm_dirty: bool,
    close_dialog: Option<Dialog>,
    exit_confirmed: bool,
    next_agent_scan: Instant,
    ui: Ui,
    /// `ui.conf` as last read, so a calibration shows up without a restart.
    glass_stamp: Option<SystemTime>,
    /// Active section inside the centered JetBrains-style Settings modal.
    settings_section: settings::SettingsSection,
    glass_scroll: u16,
    keys_scroll: u16,
    keymap_capture: Option<KeyAction>,
    keymap_notice: Option<String>,
    mobile_qr_mode: remote::MobileQrMode,
    mobile_copied_until: Option<Instant>,
    desktop: TitlebarPrefs,
    cursor: Option<(f64, f64)>,
    wheel_frac: f32,
    scroll_drag: bool,
    /// Tab being reordered. `armed` is set once the pointer has moved enough to count as a drag.
    tab_drag: Option<TabDrag>,
    /// Label opened by a double-click on its tab.
    tab_edit: Option<TabLabelEdit>,
    last_tab_click: Option<(Instant, usize)>,
    label_blink_on: bool,
    label_blink_at: Option<Instant>,
    /// Reusable per-frame scratch buffers to avoid heap allocations inside `draw()`.
    scratch_shapes: Vec<GlassShape>,
    scratch_tab_statuses: Vec<TabStatus>,
    scratch_tab_agents: Vec<Option<Agent>>,
    scratch_tab_robot_colors: Vec<Option<u8>>,
    next_robot_color: usize,
    /// Level-A copyable blocks currently visible on the active tab, plus cached pixel rects.
    copy_blocks: Vec<CopyBlock>,
    copy_block_rects: Vec<([f32; 4], [f32; 4])>,
    copy_hover_card: Option<usize>,
    copy_hover_btn: Option<usize>,
    /// Active checkmark confirmation `(tab_id, block_lines, expires_at)`.
    copy_feedback: Option<(u64, (u64, u64), Instant)>,
    blocks_dirty: bool,
    /// Prompt composer row bounds `[left, top, right, bottom]` for native voice agents (Claude / Agy).
    voice_composer: Option<[u16; 4]>,
    voice_composer_band: Option<[u16; 4]>,
    voice_btn_rect: Option<[f32; 4]>,
    voice_pill_rect: Option<[f32; 4]>,
    voice_stop_rect: Option<[f32; 4]>,
    voice_btn_hot: bool,
    voice_stop_hot: bool,
    voice: Option<VoiceSession>,
    voice_dirty: bool,
    /// Cache key `(tab_id, elapsed_secs, pill_mode, text_x, text_y, style)` for the floating voice pill label.
    voice_pill_text_key: Option<(u64, u64, voice::VoicePillMode, i32, i32, usize)>,
    /// Armed Right-Ctrl hold waiting briefly so `RightCtrl+<key>` chords keep working.
    voice_ptt_arm: Option<(VoicePttKey, Instant)>,
    /// Pending automatic `Enter` after releasing push-to-talk so trailing transcription finishes.
    pending_voice_submit: Option<voice::PendingVoiceSubmit>,
    /// Active in-tab scrollback search bar (`Ctrl+F` / `Ctrl+Shift+F` / `Cmd+F`).
    search: Option<SearchState>,
    search_view: Option<search::RenderedSearch>,
    search_layout: Option<([f32; 4], f32, f32)>,
    search_dirty: bool,
    scrolled_up: bool,
    scroll_bottom_rect: Option<[f32; 4]>,
    scroll_bottom_hot: bool,
}

impl App {
    fn open_window(&mut self, event_loop: &ActiveEventLoop) -> anyhow::Result<()> {
        #[cfg(target_os = "macos")]
        event_loop.set_allows_automatic_window_tabbing(false);
        let icon = Icon::from_rgba(
            include_bytes!("../assets/brand/rustty-window.rgba").to_vec(),
            64,
            64,
        )
        .context("loading the window icon")?;
        let attributes = Window::default_attributes().with_title("Rustty");
        #[cfg(target_os = "linux")]
        let attributes = attributes.with_name("rustty", "rustty").with_decorations(false);
        #[cfg(target_os = "macos")]
        let attributes = attributes
            .with_titlebar_transparent(true)
            .with_title_hidden(true)
            .with_fullsize_content_view(true);
        let (init_w, init_h) = self
            .initial_win_size
            .map(|(w, h)| (f64::from(w.clamp(480, 4096)), f64::from(h.clamp(320, 4096))))
            .unwrap_or((1100.0, 700.0));
        let window = Arc::new(
            event_loop
                .create_window(
                    attributes
                        .with_window_icon(Some(icon))
                        // The corners are cut round, as on the desktop's own windows.
                        .with_transparent(true)
                        .with_inner_size(LogicalSize::new(init_w, init_h)),
                )
                .context("creating the window")?,
        );
        if self.initial_maximized {
            window.set_maximized(true);
        }
        self.rescale(window.scale_factor());
        let mut gpu = Renderer::new(Arc::clone(&window), self.vsync)?;
        gpu.set_clear(color::theme(self.ui.style).bg);
        gpu.set_glass(self.ui.glass.then_some(self.ui.glass_tune.opacity));
        #[cfg(target_os = "linux")]
        {
            self.activator = Activator::new(&window);
            let dnd_proxy = self.proxy.clone();
            self.dnd = Dnd::new(&window, move |paths| {
                let _ = dnd_proxy.send_event(Wake::DroppedFiles(paths));
            });
        }
        #[cfg(target_os = "macos")]
        {
            let proxy = self.proxy.clone();
            self.title_drag = crate::macos::window_drag::TitleDrag::new(&window, move |double| {
                let _ = proxy.send_event(Wake::MacTitlePress { double });
            });
        }
        self.window = Some(window);
        self.gpu = Some(gpu);
        #[cfg(target_os = "macos")]
        self.refresh_macos_caption();
        self.ensure_blur();
        self.fit();
        self.redraw();
        Ok(())
    }

    fn redraw(&self) {
        if let Some(window) = &self.window {
            #[cfg(target_os = "macos")]
            if let Some(drag) = &self.title_drag {
                drag.update(self.macos_title_drag_region(window, self.chrome_height()));
            }
            window.request_redraw();
        }
    }

    #[cfg(target_os = "macos")]
    fn macos_title_drag_region(&self, window: &Window, height: u32) -> Option<crate::macos::window_drag::Region> {
        macos_title_drag_region(
            window, height, self.face.cell_w(), &self.title_bar,
            self.confirm_close || self.open_with.is_some() || self.tab_menu.is_some(),
        )
    }

    fn rescale(&mut self, scale: f64) {
        let px = (self.font_size * scale as f32).clamp(8.0, 64.0);
        if (px - self.face.px()).abs() < 0.1 && self.atlas.cell_w() == self.face.cell_w() {
            return;
        }
        self.face.set_px(px);
        self.atlas.sync_cell(self.face.cell_w(), self.face.cell_h());
        self.atlas.warm(&self.face);
        for tab in &self.tabs {
            tab.session.update(|term| term.damage_all());
        }
        self.bar_dirty = true;
    }

    fn fit(&mut self) {
        let Some(window) = &self.window else {
            return;
        };
        let size = window.inner_size();
        self.fit_size(size);
    }

    fn fit_size(&mut self, size: PhysicalSize<u32>) {
        if size.width == 0 || size.height == 0 {
            return;
        }
        let Some(window) = &self.window else {
            return;
        };
        let scrollbar = self.scrollbar(window, size);
        if let Some(gpu) = &mut self.gpu {
            gpu.resize(size);
        }
        let cell_w = self.face.cell_w().max(1);
        let cell_h = self.face.cell_h().max(1);
        let width = scrollbar.gutter_left();
        let padding = (12.0 * window.scale_factor()).round() as u32;
        self.grid_left = padding.min(width.saturating_sub(2 * cell_w) / 2);
        // The first row keeps the same distance from the title bar as the text from the left edge.
        self.grid_pad_top = padding.min(scrollbar.height.saturating_sub(cell_h) / 2);
        let cols = ((width - 2 * self.grid_left) / cell_w).max(2) as u16;
        let rows = ((scrollbar.height - self.grid_pad_top) / cell_h).max(1) as u16;
        self.grid_cols = cols;
        self.grid_rows = rows;
        self.bar_dirty = true;
        self.limits_dirty = true;
        for tab in &self.tabs {
            let resized = tab.session.update(|term| {
                if cols != term.cols() || rows != term.rows() {
                    term.resize(cols, rows);
                    true
                } else {
                    // The surface can resize even when the grid does not.
                    term.damage_all();
                    false
                }
            });
            if resized {
                let _ = tab.session.pty.resize(cols, rows);
            }
        }
    }

    fn open_tab(&mut self) -> std::io::Result<()> {
        let index = self.tabs.len();
        self.open_tab_at(index, None, None, None, None, None, None)
    }

    #[allow(clippy::too_many_arguments)]
    fn open_tab_at(
        &mut self,
        index: usize,
        saved_cwd: Option<PathBuf>,
        label: Option<String>,
        initial_title: Option<String>,
        last_agent: Option<Agent>,
        agent_session: Option<String>,
        resume_cmd: Option<String>,
    ) -> std::io::Result<()> {
        let cols = self.grid_cols.max(2);
        let rows = self.grid_rows.max(1);
        let id = self.next_id;
        self.next_id += 1;
        let resolved = session::resolve_cwd(saved_cwd.as_deref(), self.ui.cwd.as_deref());
        // Finder launches with "/" as its working directory. Keep terminal launches
        // and the configured directory under the same rules as Linux.
        #[cfg(target_os = "macos")]
        let finder_home = std::env::current_dir()
            .ok()
            .filter(|dir| dir == Path::new("/"))
            .and_then(|_| std::env::var_os("HOME"))
            .map(PathBuf::from);
        #[cfg(target_os = "macos")]
        let resolved = resolved.or(finder_home);
        let session = Session::spawn(
            id,
            cols,
            rows,
            self.npu.indexer(),
            self.remote.hub(),
            self.proxy.clone(),
            resolved.as_deref(),
        )?;
        let theme = color::theme(self.ui.style);
        session.update(|term| term.restyle(theme.fg, theme.bg));
        let insert_at = index.min(self.tabs.len());
        let title = initial_title
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| "shell".into());
        let initial_cwd = resolved.or_else(|| std::env::current_dir().ok());
        let pending_cmd = resume_cmd.map(|cmd| (cmd, Instant::now() + RESUME_CMD_DELAY));
        self.tabs.insert(
            insert_at,
            Tab {
                id,
                title,
                label,
                cwd: initial_cwd,
                agent: None,
                robot_color: None,
                agent_session,
                agent_title: None,
                last_agent,
                pending_cmd,
                user_touched: false,
                activity: TabActivity::new(),
                session,
            },
        );
        self.focus_tab(insert_at);
        self.mark_session_dirty();
        self.sync_remote_state();
        Ok(())
    }

    fn live_tab_cwd(&self, index: usize) -> Option<PathBuf> {
        let tab = self.tabs.get(index)?;
        let pid = tab.session.pty.shell_pid();
        #[cfg(target_os = "linux")]
        let live = std::fs::read_link(format!("/proc/{pid}/cwd")).ok();
        #[cfg(target_os = "macos")]
        let live = crate::macos::process_cwd(pid);
        live.or_else(|| tab.cwd.clone())
    }

    /// Returns `(agent, should_resume, session_id)` for a tab right before persisting or closing.
    fn live_tab_agent_state(
        &self,
        index: usize,
        cwd: Option<&Path>,
    ) -> (Option<Agent>, bool, Option<String>) {
        let Some(tab) = self.tabs.get(index) else {
            return (None, false, None);
        };
        let pty = &tab.session.pty;
        if let Some(group) = pty.foreground_group()
            && let Some((agent, pid)) = agent::foreground_process(group, pty.shell_pid())
        {
            let sid = agent::session_id(agent, pid, group, cwd).or_else(|| {
                (tab.agent == Some(agent))
                    .then(|| tab.agent_session.clone())
                    .flatten()
            });
            return (Some(agent), true, sid);
        }
        // If a restore command was still queued (closed immediately after launch), keep it intact.
        if tab.pending_cmd.is_some()
            && let Some(agent) = tab.last_agent
        {
            return (Some(agent), true, tab.agent_session.clone());
        }
        (tab.last_agent, false, None)
    }

    fn mark_session_dirty(&mut self) {
        if self.ui.restore == RestoreMode::Off {
            return;
        }
        if self.session_dirty_since.is_none() {
            self.session_dirty_since = Some(Instant::now());
        }
    }

    fn current_session_snapshot(&self, clean: bool) -> SessionSnapshot {
        let tabs: Vec<TabEntry> = self
            .tabs
            .iter()
            .enumerate()
            .map(|(i, tab)| {
                let cwd = self.live_tab_cwd(i);
                let (agent, resume_agent, session_id) = self.live_tab_agent_state(i, cwd.as_deref());
                TabEntry {
                    cwd,
                    label: tab.label.clone(),
                    title: tab.agent_title.clone().unwrap_or_else(|| tab.title.clone()),
                    agent,
                    resume_agent,
                    session_id,
                }
            })
            .collect();
        let (win_w, win_h, maximized) = self
            .window
            .as_ref()
            .map(|window| {
                let scale = window.scale_factor().max(0.5);
                let size = window.inner_size();
                let w = (f64::from(size.width) / scale).round() as u32;
                let h = (f64::from(size.height) / scale).round() as u32;
                (Some(w), Some(h), window.is_maximized())
            })
            .unwrap_or((
                self.initial_win_size.map(|(w, _)| w),
                self.initial_win_size.map(|(_, h)| h),
                self.initial_maximized,
            ));
        self.session_store
            .build_snapshot(tabs, self.active, win_w, win_h, maximized, clean)
    }

    fn flush_session(&mut self, clean: bool) {
        self.session_dirty_since = None;
        if self.ui.restore == RestoreMode::Off {
            self.session_store.remove_own_session();
            return;
        }
        let snap = self.current_session_snapshot(clean);
        self.session_store.save_session(&snap);
    }

    /// Captures final window geometry and immediately hides/drops the window & GPU surface
    /// so closing feels instantaneous while session persistence and teardown finish invisibly.
    fn dismiss_window_for_exit(&mut self) {
        if let Some(window) = &self.window {
            let scale = window.scale_factor().max(0.5);
            let size = window.inner_size();
            let w = (f64::from(size.width) / scale).round() as u32;
            let h = (f64::from(size.height) / scale).round() as u32;
            self.initial_win_size = Some((w, h));
            self.initial_maximized = window.is_maximized();
            window.set_visible(false);
        }
        #[cfg(target_os = "linux")]
        {
            self.blur = None;
        }
        #[cfg(target_os = "macos")]
        {
            self.title_drag = None;
            self.backdrop = None;
        }
        self.gpu = None;
        self.window = None;
    }

    fn begin_exit(&mut self, keep_open_tabs: bool, event_loop: &ActiveEventLoop) {
        self.dismiss_window_for_exit();
        self.flush_clean_exit(keep_open_tabs);
        event_loop.exit();
    }

    fn flush_clean_exit(&mut self, keep_open_tabs: bool) {
        if self.session_flushed_clean {
            return;
        }
        self.session_flushed_clean = true;
        self.session_dirty_since = None;
        if self.ui.restore == RestoreMode::Off {
            self.session_store.remove_own_session();
            return;
        }
        self.session_store.save_closed(&self.closed_tabs);
        if keep_open_tabs && !self.tabs.is_empty() {
            let snap = self.current_session_snapshot(true);
            self.session_store.save_session(&snap);
        } else {
            self.session_store.remove_own_session();
        }
    }

    fn reopen_closed_tab(&mut self) {
        let Some(closed) = self.closed_tabs.pop() else {
            return;
        };
        self.restore_closed_entry(closed);
    }

    fn reopen_recent_tab(&mut self, recent_offset: usize) {
        let Some(closed) = self.closed_tabs.remove_recent(recent_offset) else {
            return;
        };
        self.restore_closed_entry(closed);
    }

    fn restore_closed_entry(&mut self, closed: ClosedTab) {
        if self.ui.restore != RestoreMode::Off {
            self.session_store.save_closed(&self.closed_tabs);
        }
        let target_index = closed.original_index.min(self.tabs.len());
        let resume_cmd = closed
            .resume_agent
            .then_some(closed.agent)
            .flatten()
            .map(|agent| session::agent_resume_command(agent, closed.session_id.as_deref()));
        if let Err(err) = self.open_tab_at(
            target_index,
            closed.cwd,
            closed.label,
            Some(closed.title),
            closed.agent,
            closed.session_id,
            resume_cmd,
        ) {
            tracing::warn!(%err, "closed tab did not reopen");
        }
    }

    fn restore_snapshot_tabs(&mut self, snapshot: &SessionSnapshot, replace_untouched: bool) {
        if snapshot.tabs.is_empty() {
            return;
        }
        let replace_first = replace_untouched
            && self.tabs.len() == 1
            && !self.tabs[0].user_touched
            && self.tabs[0].label.is_none();
        let base_index = if replace_first { 0 } else { self.tabs.len() };
        let mut opened = 0usize;
        for entry in &snapshot.tabs {
            let insert_at = base_index + opened;
            let resume_cmd = entry
                .resume_agent
                .then_some(entry.agent)
                .flatten()
                .map(|agent| session::agent_resume_command(agent, entry.session_id.as_deref()));
            match self.open_tab_at(
                insert_at,
                entry.cwd.clone(),
                entry.label.clone(),
                Some(entry.title.clone()),
                entry.agent,
                entry.session_id.clone(),
                resume_cmd,
            ) {
                Ok(()) => opened += 1,
                Err(err) => tracing::warn!(%err, "restored tab did not open"),
            }
        }
        if replace_first && opened > 0 {
            // Drop the temporary untouched startup tab that shifted right to `opened`.
            if opened < self.tabs.len() {
                self.tabs.remove(opened);
            }
        }
        if opened > 0 {
            let target = (base_index + snapshot.active.min(opened - 1)).min(self.tabs.len() - 1);
            self.focus_tab(target);
            self.flush_session(false);
        }
    }

    fn accept_restore_banner(&mut self) {
        let Some(banner) = self.restore_banner.take() else {
            return;
        };
        self.restore_banner_view = None;
        self.restore_banner_layout = None;
        self.restore_banner_dirty = true;
        self.session_store.consume_files(&banner.source_files);
        self.restore_snapshot_tabs(&banner.snapshot, true);
        self.redraw();
    }

    fn dismiss_restore_banner(&mut self) {
        let Some(banner) = self.restore_banner.take() else {
            return;
        };
        self.restore_banner_view = None;
        self.restore_banner_layout = None;
        self.restore_banner_dirty = true;
        self.session_store.consume_files(&banner.source_files);
        let now = session::now_unix();
        for (idx, entry) in banner.snapshot.tabs.into_iter().enumerate() {
            self.closed_tabs.push(ClosedTab {
                original_index: idx,
                cwd: entry.cwd,
                label: entry.label,
                title: entry.title,
                agent: entry.agent,
                resume_agent: entry.resume_agent,
                session_id: entry.session_id,
                closed_at: now,
            });
        }
        if self.ui.restore != RestoreMode::Off {
            self.session_store.save_closed(&self.closed_tabs);
        }
        self.redraw();
    }

    fn focus_tab(&mut self, index: usize) {
        if index >= self.tabs.len() {
            return;
        }
        let changed = self.active != index;
        self.active = index;
        self.close_open_with();
        self.close_tab_menu();
        self.tooltip_shown = false;
        self.tooltip_at = None;
        self.clear_selection();
        self.copy_blocks.clear();
        self.copy_block_rects.clear();
        self.copy_hover_card = None;
        self.copy_hover_btn = None;
        self.blocks_dirty = true;
        self.stop_voice(true);
        self.voice_ptt_arm = None;
        self.pending_voice_submit = None;
        self.voice_composer = None;
        self.voice_composer_band = None;
        self.voice_btn_rect = None;
        self.voice_pill_rect = None;
        self.voice_stop_rect = None;
        self.voice_btn_hot = false;
        self.voice_stop_hot = false;
        self.voice_pill_text_key = None;
        self.voice_dirty = true;
        self.scroll_bottom_rect = None;
        self.scroll_bottom_hot = false;
        if self.search.as_ref().is_some_and(|s| s.tab_id != self.tabs[index].id) {
            self.close_search();
        }
        self.tabs[index].activity.clear_attention();
        #[cfg(target_os = "linux")]
        self.notifier.dismiss(self.tabs[index].id);
        for (tab_index, tab) in self.tabs.iter().enumerate() {
            tab.session.visible.store(tab_index == index, Ordering::Relaxed);
        }
        let (title, scrolled_up) = self.tabs[index].session.update(|term| {
            term.damage_all();
            (term.title().to_string(), term.view_offset() > 0)
        });
        self.scrolled_up = scrolled_up;
        if !title.is_empty() {
            self.tabs[index].title = title;
        }
        if changed {
            self.mark_session_dirty();
        }
        self.bar_dirty = true;
        self.sync_window_title();
        self.redraw();
    }

    fn close_tab(&mut self, index: usize) {
        if index >= self.tabs.len() {
            return;
        }
        self.close_tab_menu();
        let closed_cwd = self.live_tab_cwd(index);
        let (agent, resume_agent, session_id) =
            self.live_tab_agent_state(index, closed_cwd.as_deref());
        {
            let tab = &self.tabs[index];
            self.closed_tabs.push(ClosedTab {
                original_index: index,
                cwd: closed_cwd,
                label: tab.label.clone(),
                title: tab.agent_title.clone().unwrap_or_else(|| tab.title.clone()),
                agent,
                resume_agent,
                session_id,
                closed_at: session::now_unix(),
            });
        }
        if self.ui.restore != RestoreMode::Off {
            self.session_store.save_closed(&self.closed_tabs);
        }
        if self.voice.as_ref().is_some_and(|v| v.tab_id == self.tabs[index].id) {
            self.voice = None;
            self.voice_ptt_arm = None;
            self.pending_voice_submit = None;
            self.voice_dirty = true;
        }
        if self.pending_voice_submit.as_ref().is_some_and(|p| p.tab_id == self.tabs[index].id) {
            self.clear_pending_voice_submit();
        }
        if self.search.as_ref().is_some_and(|s| s.tab_id == self.tabs[index].id) {
            self.close_search();
        }
        #[cfg(target_os = "linux")]
        self.notifier.dismiss(self.tabs[index].id);
        self.remote.hub().unregister_tab(self.tabs[index].id);
        if self.tab_edit.as_ref().is_some_and(|edit| edit.index == index) {
            self.tab_edit = None;
            self.label_blink_at = None;
        } else if let Some(edit) = &mut self.tab_edit {
            if edit.index > index {
                edit.index -= 1;
            }
        }
        self.tabs.remove(index);
        self.bar_hover = None;
        self.tooltip_shown = false;
        self.tooltip_at = None;
        self.confirm_dirty |= self.confirm_close;
        if self.tabs.is_empty() {
            self.dismiss_window_for_exit();
            self.flush_clean_exit(false);
            return;
        }
        if self.active > index {
            self.active -= 1;
        }
        if self.active >= self.tabs.len() {
            self.active = self.tabs.len() - 1;
        }
        let active = self.active;
        self.focus_tab(active);
        self.mark_session_dirty();
        self.sync_remote_state();
    }

    fn emit_tab_alert(&self, index: usize, alert: &activity::Alert) {
        let Some(tab) = self.tabs.get(index) else {
            return;
        };
        let (summary, body) = activity::format_notification(
            index + 1,
            &visible_title(tab),
            tab.agent,
            alert,
        );
        #[cfg(target_os = "linux")]
        self.notifier.notify(tab.id, summary.clone(), body.clone());
        self.remote.hub().notify_alert(tab.id, summary, body);
    }

    fn sync_remote_state(&self) {
        if !self.remote.is_running() {
            return;
        }
        let tabs: Vec<RemoteTabInfo> = self
            .tabs
            .iter()
            .enumerate()
            .map(|(index, tab)| {
                let (status, progress) = match tab.activity.status() {
                    TabStatus::Idle => ("idle", None),
                    TabStatus::Working { progress } => ("working", progress),
                    TabStatus::NeedsAction | TabStatus::Done | TabStatus::Error => ("attention", None),
                };
                let agent_color = tab.agent.map(|a| {
                    let c = a.color();
                    format!("#{:02x}{:02x}{:02x}", c.r, c.g, c.b)
                });
                RemoteTabInfo {
                    id: tab.id,
                    index,
                    title: visible_title(tab),
                    agent: tab.agent.map(|a| a.name().to_string()),
                    agent_color,
                    cwd: tab.cwd.as_ref().map(|p| p.display().to_string()),
                    status: status.to_string(),
                    progress,
                    active: index == self.active,
                }
            })
            .collect();
        let limits: Vec<RemoteLimitInfo> = self
            .limits_snap
            .entries
            .iter()
            .map(|e| RemoteLimitInfo {
                id: e.id.clone(),
                label: e.label.clone(),
                percent: e.percent,
                color: format!("#{:02x}{:02x}{:02x}", e.color.r, e.color.g, e.color.b),
                hint: e.hint.clone(),
                sub_percent: e.sub.as_ref().map(|s| s.percent),
                sub_label: e.sub.as_ref().map(|s| s.label.clone()),
                agent: e.agent.map(|a| a.name().to_string()),
            })
            .collect();
        let available_agents: Vec<RemoteAvailableAgent> = self
            .available_agents
            .iter()
            .map(|&a| {
                let c = a.color();
                RemoteAvailableAgent {
                    id: remote::agent_id(a).to_string(),
                    label: a.name().to_string(),
                    color: format!("#{:02x}{:02x}{:02x}", c.r, c.g, c.b),
                }
            })
            .collect();
        let host = self.remote.hub().state_snapshot().host;
        self.remote.hub().update_state(RemoteStateSnapshot {
            host,
            tabs,
            limits,
            available_agents,
            vapid_public_key: String::new(),
            push_subscribers: 0,
        });
    }

    fn has_ping_pong_tab(&self) -> bool {
        self.tabs.iter().any(|tab| tab.activity.is_working())
    }

    fn settle_tabs(&mut self, now: Instant) {
        let mut changed = false;
        let mut alerts = Vec::new();
        let active = self.active;
        let window_focused = self.window_focused;
        for (index, tab) in self.tabs.iter_mut().enumerate() {
            let pty = &tab.session.pty;
            let fg_group = pty.foreground_group();
            let has_fg_job = fg_group.is_some_and(|group| group > 0 && group != pty.shell_pid());
            let focused = window_focused && index == active;
            let has_agent = tab.agent.is_some();
            let term = &tab.session.term;
            let (status_changed, alert) = tab.activity.on_poll(has_fg_job, focused, now, || {
                has_agent
                    .then(|| term.try_lock().ok().map(|t| t.recent_text(14)))
                    .flatten()
            });
            if status_changed {
                changed = true;
            }
            if let Some(alert) = alert {
                alerts.push((index, alert));
            }
        }
        for (index, alert) in alerts {
            self.emit_tab_alert(index, &alert);
        }
        if changed {
            self.bar_dirty = true;
            self.status_anim_dirty = true;
            self.redraw();
        }
    }

    fn request_poll(&mut self, check_fingerprint: bool) {
        let Some(tx) = &self.poll_tx else {
            return;
        };
        let active = self.active.min(self.tabs.len().saturating_sub(1));
        let tabs: Vec<_> = self
            .tabs
            .iter()
            .map(|tab| (tab.id, tab.session.pty.foreground_group(), tab.session.pty.shell_pid()))
            .collect();
        let mut screen_terms = Vec::new();
        for (idx, tab) in self.tabs.iter().enumerate() {
            if idx == active || tab.agent == Some(Agent::Antigravity) {
                screen_terms.push(Arc::clone(&tab.session.term));
            }
        }
        let _ = tx.try_send(PollJob {
            tabs,
            screen_terms,
            check_fingerprint,
        });
    }

    fn apply_poll(&mut self, result: PollResult) {
        let now = Instant::now();
        let mut changed = false;
        let mut alerts = Vec::new();
        let active = self.active;
        let window_focused = self.window_focused;
        let empty_transcript: Arc<Vec<TranscriptBlock>> = Arc::new(Vec::new());
        let mut active_blocks_updated = false;
        let mut session_changed = false;
        let mut active_title_changed = false;
        for poll_tab in result.tabs {
            let PollTab {
                id,
                has_fg_job,
                agent,
                cwd,
                session_id,
                agent_title,
            } = poll_tab;
            let Some(index) = self.tabs.iter().position(|tab| tab.id == id) else {
                continue;
            };
            let tab = &mut self.tabs[index];
            let agent_changed = agent != tab.agent;
            if agent_changed {
                tab.agent = agent;
                if agent.is_some() {
                    tab.last_agent = agent;
                    if tab.robot_color.is_none() {
                        tab.robot_color = Some((self.next_robot_color % agent::ROBOT_PALETTE.len()) as u8);
                        self.next_robot_color = self.next_robot_color.wrapping_add(1);
                    }
                } else {
                    tab.agent_session = None;
                }
                session_changed = true;
                changed = true;
            }
            if agent.is_some() && session_id.is_some() && tab.agent_session != session_id {
                tab.agent_session = session_id;
                session_changed = true;
            }
            let next_agent_title = if agent.is_some() { agent_title } else { None };
            if tab.agent_title != next_agent_title {
                tab.agent_title = next_agent_title;
                session_changed = true;
                changed = true;
                if index == active && tab.label.is_none() && self.tab_edit.is_none() {
                    active_title_changed = true;
                }
            }
            if let Some(cwd) = cwd
                && tab.cwd.as_ref() != Some(&cwd)
            {
                tab.cwd = Some(cwd);
                session_changed = true;
            }
            let copy_enabled = agent.is_some();
            let blocks = agent
                .and_then(|a| {
                    result
                        .transcript_blocks
                        .iter()
                        .find(|(ta, _)| *ta == a)
                        .map(|(_, list)| Arc::clone(list))
                })
                .unwrap_or_else(|| Arc::clone(&empty_transcript));
            let update_term = |term: &mut Term| -> Option<Vec<CopyBlock>> {
                let enabled_changed = term.set_copy_blocks_enabled(copy_enabled);
                let transcripts_changed = term.set_transcript_blocks(blocks);
                if (enabled_changed || transcripts_changed) && index == active {
                    Some(if copy_enabled {
                        term.visible_copy_blocks()
                    } else {
                        Vec::new()
                    })
                } else {
                    None
                }
            };
            let updated_blocks = if agent_changed {
                let mut term = tab.session.term.lock().unwrap_or_else(|err| err.into_inner());
                update_term(&mut term)
            } else if let Ok(mut term) = tab.session.term.try_lock() {
                update_term(&mut term)
            } else {
                None
            };
            if let Some(next_blocks) = updated_blocks {
                self.copy_blocks = next_blocks;
                if self.copy_blocks.is_empty() {
                    self.copy_block_rects.clear();
                }
                if self.copy_hover_card.is_some_and(|i| i >= self.copy_blocks.len()) {
                    self.copy_hover_card = None;
                }
                if self.copy_hover_btn.is_some_and(|i| i >= self.copy_blocks.len()) {
                    self.copy_hover_btn = None;
                }
                active_blocks_updated = true;
            }
            let focused = window_focused && index == active;
            let has_agent = tab.agent.is_some();
            let term = &tab.session.term;
            let (status_changed, alert) = tab.activity.on_poll(has_fg_job, focused, now, || {
                has_agent
                    .then(|| term.try_lock().ok().map(|t| t.recent_text(14)))
                    .flatten()
            });
            if status_changed {
                changed = true;
            }
            if let Some(alert) = alert {
                alerts.push((index, alert));
            }
            // The active title arrives with the published terminal frame.
            if index != active
                && let Ok(term) = tab.session.term.try_lock()
                && !term.title().is_empty()
                && term.title() != tab.title
            {
                tab.title = term.title().to_owned();
                changed = true;
            }
        }
        for (index, alert) in alerts {
            self.emit_tab_alert(index, &alert);
        }
        if session_changed {
            self.mark_session_dirty();
        }
        if active_title_changed {
            self.sync_window_title();
        }
        if changed || active_blocks_updated {
            if changed {
                self.bar_dirty = true;
                self.status_anim_dirty = true;
                self.sync_remote_state();
            }
            if active_blocks_updated {
                self.blocks_dirty = true;
            }
            self.redraw();
        }
        #[cfg(target_os = "macos")]
        self.refresh_macos_caption();
        let mut refresh_limits = result.captured_limit_persisted;
        if let Some(fp) = result.fingerprint
            && fp != self.limits_fingerprint
        {
            self.limits_fingerprint = fp;
            refresh_limits = true;
        }
        if refresh_limits {
            self.refresh_limits(false);
        }
    }

    /// Picks up glass keys edited in `ui.conf` while the window is open.
    fn refresh_glass_tune(&mut self) {
        let stamp = settings::config_stamp();
        if stamp == self.glass_stamp {
            return;
        }
        self.glass_stamp = stamp;
        let Some(tune) = settings::read_glass_tune() else { return };
        if tune.text() == self.ui.glass_tune.text() {
            return;
        }
        let relayout = tune.bar != self.ui.glass_tune.bar || tune.bar_pad != self.ui.glass_tune.bar_pad;
        let opacity = tune.opacity;
        self.ui.glass_tune = tune;
        if !self.ui.glass {
            return;
        }
        if let Some(gpu) = &mut self.gpu {
            gpu.set_glass(Some(opacity));
        }
        if relayout {
            self.fit();
            for tab in &self.tabs {
                tab.session.update(|term| term.damage_all());
            }
        }
        self.bar_dirty = true;
        self.panel_dirty = true;
        self.confirm_dirty = true;
        self.redraw();
    }

    fn draw(&mut self) {
        if self.tabs.is_empty() || self.gpu.is_none() {
            return;
        }
        let active = self.active.min(self.tabs.len() - 1);
        self.active = active;
        let show_terminal = !self.ui.open && !self.confirm_close;
        let show_composer = show_terminal && self.tabs[active].agent == Some(Agent::Codex);
        let snap = self.tabs[active].session.take_frame();
        // Output elsewhere, such as an agent's spinner, keeps the selection. It goes only when
        // the selected text itself changes.
        let content_changed = snap.as_ref().is_some_and(|snap| snap.content_changed);
        self.selection_stale |= content_changed;
        if content_changed
            && let Some(pending) = &mut self.pending_voice_submit
            && pending.tab_id == self.tabs[active].id
        {
            pending.note_content_change(Instant::now());
        }
        if content_changed
            && self
                .search
                .as_ref()
                .is_some_and(|s| s.tab_id == self.tabs[active].id && !s.draft.text.is_empty())
        {
            self.refresh_search(false);
        }
        let cleared = self.selection_stale && !self.selecting && self.selection_changed(active);
        let paint_selection = self.selection_dirty || cleared;
        self.selection_dirty = false;
        if let Some(snap) = snap.as_ref().filter(|snap| !snap.suspended) {
            self.view_top = snap.view_top;
            self.scrolled_up = snap.scrolled_up;
        }
        if let Some(snap) = &snap {
            if snap.title_changed && snap.title != self.tabs[active].title && !snap.title.is_empty() {
                let prev_visible = visible_title(&self.tabs[active]);
                self.tabs[active].title = snap.title.clone();
                if visible_title(&self.tabs[active]) != prev_visible {
                    self.bar_dirty = true;
                    if self.tabs[active].label.is_none() && self.tab_edit.is_none() {
                        self.sync_window_title();
                    }
                }
            }
        }
        let terminal_dirty = snap.as_ref().is_some_and(|snap| !snap.suspended && snap.changed);
        let stamp_panel = self.ui.open && (self.panel_dirty || terminal_dirty);
        let draw_confirm =
            self.confirm_dirty || (self.confirm_close && (self.bar_dirty || terminal_dirty));
        let animate_status = std::mem::replace(&mut self.status_anim_dirty, false);
        let draw_open_with = self.open_with_dirty;
        let draw_tab_menu = self.tab_menu_dirty;
        let draw_restore_banner = self.restore_banner_dirty;
        let draw_blocks = std::mem::replace(&mut self.blocks_dirty, false);
        let draw_voice = std::mem::replace(&mut self.voice_dirty, false);
        let draw_search = self.search_dirty;
        if snap.is_none()
            && !self.bar_dirty
            && !stamp_panel
            && !draw_confirm
            && !paint_selection
            && !animate_status
            && !draw_open_with
            && !draw_tab_menu
            && !draw_restore_banner
            && !draw_blocks
            && !draw_voice
            && !draw_search
        {
            return;
        }
        let Some(window) = &self.window else {
            return;
        };
        let size = window.inner_size();
        let scrollbar = self.scrollbar(window, size);
        let chrome_h = scrollbar.top as f32;
        let theme = color::theme(self.ui.style);
        let selection = self.selection_span();
        let tab_bar_px = self.tab_bar_height();
        let tab_bar_h = tab_bar_px as f32;
        let Some(gpu) = &mut self.gpu else {
            return;
        };
        gpu.set_insets(self.grid_left as f32, chrome_h, self.grid_pad_top as f32, tab_bar_h);
        gpu.set_corner_radius(corner_radius(window));
        gpu.set_clear(theme.bg);
        gpu.set_selection(selection);
        gpu.set_cursor_visible(show_terminal);
        let tab_id = self.tabs[active].id;
        if let Some(snap) = snap {
            if !snap.suspended {
                self.voice_composer = snap.voice_composer;
                self.voice_composer_band = snap.voice_composer_band;
                self.copy_blocks.clear();
                if self.tabs[active].agent.is_some() {
                    self.copy_blocks.extend_from_slice(&snap.copy_blocks);
                }
                if self.copy_hover_card.is_some_and(|i| i >= self.copy_blocks.len()) {
                    self.copy_hover_card = None;
                }
                if self.copy_hover_btn.is_some_and(|i| i >= self.copy_blocks.len()) {
                    self.copy_hover_btn = None;
                }
                gpu.upload(
                    &mut self.atlas, &self.face, &snap, show_composer, theme.accent, scrollbar.track(),
                );
                self.presented_tab = Some(tab_id);
            } else {
                gpu.refresh_cached(
                    show_composer && self.presented_tab == Some(tab_id), theme.accent, scrollbar.track(),
                );
            }
            self.tabs[active].session.recycle_frame(snap);
        } else {
            gpu.refresh_cached(
                show_composer && self.presented_tab == Some(tab_id), theme.accent, scrollbar.track(),
            );
        }
        if self.bar_dirty {
            let titles: Vec<String> = self
                .tabs
                .iter()
                .map(|tab| tab.label.clone().unwrap_or_else(|| tab_subject(tab).to_owned()))
                .collect();
            let custom: Vec<bool> = self.tabs.iter().map(|tab| tab.label.is_some()).collect();
            let statuses: Vec<TabStatus> = self.tabs.iter().map(|tab| tab.activity.status()).collect();
            let robot_mode = self.ui.tab_icons == settings::TabIconsMode::Robots;
            let robot_icons: Vec<bool> = self
                .tabs
                .iter()
                .map(|tab| robot_mode && tab.agent.is_some())
                .collect();
            let agents: Vec<Option<Agent>> = self.tabs.iter().map(|tab| tab.agent).collect();
            let edited = self.tab_edit.as_ref().map(|edit| {
                (edit.index, edit.draft.text.clone(), edit.draft.cursor, self.label_blink_on)
            });
            let cell_w = self.face.cell_w().max(1);
            let cols = (size.width / cell_w).clamp(1, 1024) as u16;
            self.bar = if tab_bar_px == 0 {
                Bar { cells: Vec::new(), spans: Vec::new(), new_tab: None, selected: 0 }
            } else {
                let track = self.ui.glass.then(|| {
                    let margin = (self.ui.glass_tune.margin * window.scale_factor() as f32).round();
                    glass_track_cols(cols, size.width, cell_w, margin)
                });
                let edit = edited.as_ref().map(|(index, text, cursor, on)| tabs::LabelEdit {
                    index: *index,
                    text,
                    cursor: *cursor,
                    cursor_on: *on,
                });
                tabs::render_bar_in(
                    &titles,
                    &agents,
                    active,
                    cols,
                    theme,
                    self.ui.glass,
                    track,
                    edit,
                    &custom,
                    &statuses,
                    &robot_icons,
                    self.bar_hover,
                )
            };
            let bottom_pad = (4.0 * window.scale_factor() as f32).round();
            gpu.upload_bar(&mut self.atlas, &self.face, &self.bar.cells, theme.bar, theme.bar, bottom_pad);
            let caption = if let Some((_, text, _, _)) = edited.as_ref().filter(|(index, ..)| *index == active) {
                text.clone()
            } else {
                #[cfg(target_os = "linux")]
                let caption = visible_title(&self.tabs[active]);
                #[cfg(target_os = "macos")]
                let caption = self.macos_caption.clone();
                caption
            };
            let tab = &self.tabs[active];
            let menu_open = self.main_menu.as_ref().map(|m| m.category);
            #[cfg(target_os = "linux")]
            {
                self.title_bar = titlebar::render(
                    &caption,
                    tab.agent,
                    cols,
                    theme,
                    window.is_maximized(),
                    &self.desktop.buttons,
                    menu_open,
                    self.ui.glass,
                );
            }
            #[cfg(target_os = "macos")]
            {
                // Leave room for the three AppKit controls over the full-size content view.
                let inset = ((crate::macos::window_drag::CONTROLS_INSET * window.scale_factor()).ceil() as u32)
                    .div_ceil(cell_w) as u16;
                self.title_bar = titlebar::render_macos(
                    &caption, tab.agent, cols, theme, menu_open, self.ui.glass, inset,
                );
                if let Some(drag) = &self.title_drag {
                    drag.update(macos_title_drag_region(
                        window, scrollbar.top, cell_w, &self.title_bar,
                        self.confirm_close || self.open_with.is_some() || self.tab_menu.is_some() || self.main_menu.is_some(),
                    ));
                }
            }
            gpu.upload_title(&mut self.atlas, &self.face, &self.title_bar.cells, theme.bar);
            self.bar_dirty = false;
        }
        #[cfg(target_os = "linux")]
        if let Some(blur) = &mut self.blur {
            // Sent before the present, whose commit applies the region.
            blur.sync(self.ui.glass, size.width, size.height, corner_radius(window), window.scale_factor());
        }
        if self.ui.open {
            let prev_rect = self
                .panel
                .as_ref()
                .map(|p| (p.origin_col, p.origin_row, p.cols, p.rows));
            let glass_page = settings::GlassPage {
                tune: self.ui.glass_tune,
                light: is_light(theme),
                scroll: self.glass_scroll,
            };
            let mobile_status = (self.settings_section == settings::SettingsSection::MobilePwa)
                .then(|| self.remote.status());
            let is_ready = mobile_status
                .as_ref()
                .is_some_and(|s| matches!(s.step, remote::WizardStep::Ready));
            let mobile_qr_slot = if is_ready {
                self.remote.qr_max_dimensions()
            } else {
                (0, 0)
            };
            let mobile_qr = if is_ready {
                self.remote
                    .qr_for_mode(self.mobile_qr_mode)
                    .map(|(w, h, c)| (w, h, c))
            } else {
                None
            };
            let mobile_copied = self
                .mobile_copied_until
                .is_some_and(|until| Instant::now() < until);
            let mobile = mobile_status.as_ref().map(|status| settings::MobilePage {
                step: &status.step,
                show_back: false,
                polling_enable: status.polling_enable,
                qr_mode: self.mobile_qr_mode,
                mobile_peers_total: status.mobile_peers_total,
                mobile_peers_online: status.mobile_peers_online,
                mode_label: &status.mode_label,
                base_url: &status.base_url,
                push_subscribers: status.push_subscribers,
                copied: mobile_copied,
                qr: mobile_qr,
                qr_slot: mobile_qr_slot,
            });
            let mut next_panel = settings::render_panel(
                self.grid_cols,
                self.grid_rows,
                theme,
                settings::SettingsRequest {
                    section: self.settings_section,
                    font_name: self.ui.font_name(),
                    size: self.ui.size,
                    style: self.ui.style,
                    glass: self.ui.glass,
                    restore: self.ui.restore,
                    tab_icons: self.ui.tab_icons,
                    remote: self.ui.remote,
                    glass_page,
                    keys_scroll: self.keys_scroll,
                    keymap: &self.ui.keymap,
                    keymap_capture: self.keymap_capture,
                    keymap_notice: self.keymap_notice.as_deref(),
                    mobile,
                },
            );
            if let Some(panel) = next_panel.as_mut() {
                let panel_bg = theme.panel.pack();
                let term_bg = theme.bg.pack();
                for cell in &mut panel.cells {
                    if cell.bg == panel_bg {
                        cell.bg = term_bg;
                    }
                }
            }
            let next_rect = next_panel
                .as_ref()
                .map(|p| (p.origin_col, p.origin_row, p.cols, p.rows));
            // Whenever a panel changes size or position, repaint the underlying terminal cells
            // before stamping the new panel so no stale edge or QR remnants remain on screen.
            if prev_rect.is_some() && prev_rect != next_rect && !terminal_dirty {
                self.tabs[active].session.update(|term| term.damage_all());
                if let Some(restored) = self.tabs[active].session.take_frame() {
                    if !restored.suspended {
                        gpu.upload(
                            &mut self.atlas,
                            &self.face,
                            &restored,
                            false,
                            theme.accent,
                            scrollbar.track(),
                        );
                    }
                    self.tabs[active].session.recycle_frame(restored);
                }
            }
            self.panel = next_panel;
            if let Some(panel) = &self.panel {
                gpu.stamp(
                    &mut self.atlas,
                    &self.face,
                    panel.origin_col,
                    panel.origin_row,
                    panel.cols,
                    &panel.cells,
                );
            }
            self.panel_dirty = false;
        } else {
            self.panel = None;
        }
        let scale = window.scale_factor();
        let tune = self.ui.glass_tune;
        let light = is_light(theme);
        let cell = (self.face.cell_w().max(1) as f32, self.face.cell_h().max(1) as f32);
        let origin = (self.grid_left as f32, (scrollbar.top + self.grid_pad_top) as f32);
        let mut tooltip_card: Option<[f32; 4]> = None;
        let mut menu_highlight_rect: Option<[f32; 4]> = None;
        let mut banner_buttons: Vec<([f32; 4], bool)> = Vec::new();
        let mut voice_pill_layout: Option<VoicePillLayout> = None;
        if draw_confirm || self.tab_edit.is_some() {
            self.tooltip_uploaded = false;
            self.open_with_dirty = false;
            self.tab_menu_dirty = false;
            self.close_dialog = if self.confirm_close {
                confirm::render_with_restore(
                    self.grid_cols,
                    self.grid_rows,
                    theme,
                    self.tabs.len(),
                    self.ui.restore == RestoreMode::Always,
                )
            } else if let Some(edit) = &self.tab_edit {
                confirm::render_rename(
                    self.grid_cols,
                    self.grid_rows,
                    theme,
                    &edit.draft.text,
                    edit.draft.cursor,
                    self.label_blink_on,
                )
            } else {
                None
            };
            if let Some(dialog) = self.close_dialog.as_mut() {
                dialog.set_background(theme.bg.pack());
            }
            gpu.upload_dialog(&mut self.atlas, &self.face, self.close_dialog.as_ref());
            self.confirm_dirty = false;
        } else if self.limits_dirty || self.limits_open {
            self.tooltip_uploaded = false;
            self.open_with_dirty = false;
            self.tab_menu_dirty = false;
            if self.limits_open {
                self.limits_popover = limits::render_popover(
                    self.grid_cols,
                    self.grid_rows,
                    theme,
                    &self.limits_snap,
                    self.tabs[active].agent,
                    self.limits_selected,
                    self.limits_loading,
                    None,
                );
            } else {
                self.limits_popover = None;
            }
            gpu.upload_popover(&mut self.atlas, &self.face, self.limits_popover.as_ref());
            self.limits_dirty = false;
        } else if let Some(state) = &self.main_menu {
            let max_cols = ((size.width / self.face.cell_w().max(1)).saturating_sub(4)).clamp(24, 48) as u16;
            let menu = state.render(theme, max_cols);
            let s = scale as f32;
            let pad_x = (4.0 * s).round();
            let pad_y = (5.0 * s).round();
            let anchor_col = self
                .title_bar
                .menu_items
                .iter()
                .find(|(cat, _)| *cat == state.category)
                .map(|(_, range)| range.start)
                .unwrap_or(self.title_bar.menu.start);
            let card_w = f32::from(menu.cols) * cell.0 + 2.0 * pad_x;
            let card_h = f32::from(menu.rows) * cell.1 + 2.0 * pad_y;
            let margin = (6.0 * s).round();
            let max_x = (size.width as f32 - card_w - margin).max(margin);
            let ideal_x = f32::from(anchor_col) * cell.0;
            let card_x = ideal_x.clamp(margin, max_x).round();
            let card_y = (chrome_h + 4.0 * s).round();
            let tx = card_x + pad_x;
            let ty = card_y + pad_y;
            let rect = [card_x, card_y, card_w, card_h];
            gpu.upload_floating_cells(&mut self.atlas, &self.face, tx, ty, menu.cols, menu.rows, &menu.cells);
            if let Some(hl_row) = menu.highlight_row {
                menu_highlight_rect = Some([
                    card_x + pad_x,
                    ty + f32::from(hl_row) * cell.1,
                    (card_w - 2.0 * pad_x).max(2.0),
                    cell.1,
                ]);
            }
            self.main_menu_view = Some(menu);
            self.main_menu_layout = Some((rect, tx, ty));
            self.main_menu_dirty = false;
            self.open_with_menu = None;
            self.open_with_layout = None;
            self.open_with_dirty = false;
            self.tab_menu_view = None;
            self.tab_menu_layout = None;
            self.tab_menu_dirty = false;
            self.voice_pill_text_key = None;
            self.tooltip_uploaded = true;
            tooltip_card = Some(rect);
        } else if let Some(state) = &self.open_with {
            let max_cols = ((size.width / self.face.cell_w().max(1)).saturating_sub(4)).clamp(30, 48) as u16;
            let menu = ContextMenu::render(state, theme, max_cols);
            let (rect, tx, ty) = context_menu_layout(state.anchor_px, menu.cols, menu.rows, size, scrollbar.top, tab_bar_px, cell, scale);
            gpu.upload_floating_cells(&mut self.atlas, &self.face, tx, ty, menu.cols, menu.rows, &menu.cells);
            if let Some(hl_row) = menu.highlight_row {
                let pad_x = (4.0 * scale as f32).round();
                menu_highlight_rect = Some([
                    rect[0] + pad_x,
                    ty + f32::from(hl_row) * cell.1,
                    (rect[2] - 2.0 * pad_x).max(2.0),
                    cell.1,
                ]);
            }
            self.open_with_menu = Some(menu);
            self.open_with_layout = Some((rect, tx, ty));
            self.open_with_dirty = false;
            self.tab_menu_view = None;
            self.tab_menu_layout = None;
            self.tab_menu_dirty = false;
            self.voice_pill_text_key = None;
            self.tooltip_uploaded = true;
            tooltip_card = Some(rect);
        } else if let Some(state) = &self.tab_menu {
            let max_cols = ((size.width / self.face.cell_w().max(1)).saturating_sub(4)).clamp(28, 48) as u16;
            let menu = state.render(theme, max_cols);
            let (rect, tx, ty) = context_menu_layout(state.anchor_px, menu.cols, menu.rows, size, scrollbar.top, tab_bar_px, cell, scale);
            gpu.upload_floating_cells(&mut self.atlas, &self.face, tx, ty, menu.cols, menu.rows, &menu.cells);
            if let Some(hl_row) = menu.highlight_row {
                let pad_x = (4.0 * scale as f32).round();
                menu_highlight_rect = Some([
                    rect[0] + pad_x,
                    ty + f32::from(hl_row) * cell.1,
                    (rect[2] - 2.0 * pad_x).max(2.0),
                    cell.1,
                ]);
            }
            self.tab_menu_view = Some(menu);
            self.tab_menu_layout = Some((rect, tx, ty));
            self.tab_menu_dirty = false;
            self.open_with_menu = None;
            self.open_with_layout = None;
            self.open_with_dirty = false;
            self.voice_pill_text_key = None;
            self.tooltip_uploaded = true;
            tooltip_card = Some(rect);
        } else if self.file_drag_hover && !self.ui.open {
            let label = "  Drop file or folder to insert path  ";
            let cols = label.chars().count() as u16;
            let fg = theme.fg.pack();
            let bg = theme.bg.pack();
            let mut cells = vec![crate::cell::Cell::blank(fg, bg); usize::from(cols)];
            tabs::paint(&mut cells, label, fg, bg, crate::cell::BOLD);
            let s = scale as f32;
            let pad_x = (12.0 * s).round();
            let pad_y = (8.0 * s).round();
            let card_w = f32::from(cols) * cell.0 + 2.0 * pad_x;
            let card_h = cell.1 + 2.0 * pad_y;
            let card_x = ((size.width as f32 - card_w) * 0.5).max(8.0 * s).round();
            let card_y = (size.height as f32 - tab_bar_h - card_h - 18.0 * s)
                .max(chrome_h + 12.0 * s)
                .round();
            let rect = [card_x, card_y, card_w, card_h];
            gpu.upload_floating_cells(&mut self.atlas, &self.face, card_x + pad_x, card_y + pad_y, cols, 1, &cells);
            self.open_with_menu = None;
            self.open_with_layout = None;
            self.open_with_dirty = false;
            self.tab_menu_view = None;
            self.tab_menu_layout = None;
            self.tab_menu_dirty = false;
            self.voice_pill_text_key = None;
            self.tooltip_uploaded = true;
            tooltip_card = Some(rect);
        } else if show_terminal
            && !self.limits_open
            && self.open_with.is_none()
            && self.tab_menu.is_none()
            && self.tab_edit.is_none()
            && let Some(search) = &self.search
            && search.tab_id == tab_id
        {
            let max_cols = ((size.width / self.face.cell_w().max(1)).saturating_sub(4)).clamp(28, 48) as u16;
            let view = search.render(theme, max_cols, self.label_blink_on);
            let s = scale as f32;
            let pad_x = (10.0 * s).round();
            let pad_y = (7.0 * s).round();
            let card_w = f32::from(view.cols) * cell.0 + 2.0 * pad_x;
            let card_h = f32::from(view.rows) * cell.1 + 2.0 * pad_y;
            let margin = (14.0 * s).round();
            let card_x = (size.width as f32 - card_w - margin).max(8.0 * s).round();
            let card_y = (chrome_h + 10.0 * s).round();
            let tx = card_x + pad_x;
            let ty = card_y + pad_y;
            let rect = [card_x, card_y, card_w, card_h];
            gpu.upload_floating_cells(&mut self.atlas, &self.face, tx, ty, view.cols, view.rows, &view.cells);
            let span_rect = |cols: std::ops::Range<u16>| {
                [
                    tx + f32::from(cols.start) * cell.0,
                    ty - (2.0 * s).round(),
                    f32::from(cols.end - cols.start) * cell.0,
                    cell.1 + (4.0 * s).round(),
                ]
            };
            banner_buttons.push((span_rect(view.field_cols.clone()), true));
            if search.case_sensitive || search.hover == Some(SearchHit::CaseToggle) {
                banner_buttons.push((span_rect(view.case_cols.clone()), true));
            }
            if search.hover == Some(SearchHit::Prev) {
                banner_buttons.push((span_rect(view.prev_cols.clone()), true));
            }
            if search.hover == Some(SearchHit::Next) {
                banner_buttons.push((span_rect(view.next_cols.clone()), true));
            }
            if search.hover == Some(SearchHit::Close) {
                banner_buttons.push((span_rect(view.close_cols.clone()), true));
            }
            self.search_view = Some(view);
            self.search_layout = Some((rect, tx, ty));
            self.search_dirty = false;
            self.open_with_menu = None;
            self.open_with_layout = None;
            self.open_with_dirty = false;
            self.tab_menu_view = None;
            self.tab_menu_layout = None;
            self.tab_menu_dirty = false;
            self.voice_pill_text_key = None;
            self.tooltip_uploaded = true;
            tooltip_card = Some(rect);
        } else if show_terminal
            && !self.limits_open
            && self.open_with.is_none()
            && self.tab_menu.is_none()
            && self.tab_edit.is_none()
            && let Some((pill_agent, pill_label, pill_mode, elapsed_key)) = self
                .voice
                .as_ref()
                .filter(|v| v.tab_id == tab_id)
                .map(|v| {
                    let secs = v.elapsed_secs();
                    let mode = if v.ptt_holding {
                        voice::VoicePillMode::Hold
                    } else {
                        voice::VoicePillMode::HandsFree
                    };
                    (v.agent, format!("{}:{:02}", secs / 60, secs % 60), mode, secs)
                })
                .or_else(|| {
                    self.pending_voice_submit
                        .as_ref()
                        .filter(|p| p.tab_id == tab_id)
                        .map(|p| (p.agent, "sending…".to_owned(), voice::VoicePillMode::Sending, u64::MAX))
                })
        {
            let badge = voice::command_badge(pill_agent);
            let (label_cols, stop_cols) = voice::pill_text_metrics(&pill_label, badge, pill_mode);
            let layout = compute_voice_pill_layout(
                label_cols,
                stop_cols,
                cell,
                origin,
                self.grid_cols,
                self.grid_rows,
                self.voice_composer_band.or(self.voice_composer),
                size,
                chrome_h,
                tab_bar_h,
                scale,
            );
            let text_key = (
                tab_id,
                elapsed_key,
                pill_mode,
                layout.text_x.round() as i32,
                layout.text_y.round() as i32,
                self.ui.style,
            );
            if self.voice_pill_text_key != Some(text_key) || !self.tooltip_uploaded {
                let (cols, cells) = voice::render_pill_text(&pill_label, badge, pill_mode, theme);
                gpu.upload_floating_cells(&mut self.atlas, &self.face, layout.text_x, layout.text_y, cols, 1, &cells);
                self.voice_pill_text_key = Some(text_key);
            }
            self.open_with_menu = None;
            self.open_with_layout = None;
            self.open_with_dirty = false;
            self.tab_menu_view = None;
            self.tab_menu_layout = None;
            self.tab_menu_dirty = false;
            self.tooltip_uploaded = true;
            voice_pill_layout = Some(layout);
        } else if !self.ui.open
            && !self.confirm_close
            && self.tab_edit.is_none()
            && self.tab_drag.is_none()
            && self.tooltip_shown
            && let Some(tabs::BarHover::Tab { tab, .. }) = self.bar_hover
            && let Some(span) = self.bar.spans.get(tab)
            && let Some(tab_state) = self.tabs.get(tab)
        {
            self.open_with_menu = None;
            self.open_with_layout = None;
            self.open_with_dirty = false;
            self.tab_menu_view = None;
            self.tab_menu_layout = None;
            self.tab_menu_dirty = false;
            self.voice_pill_text_key = None;
            let full_title = visible_title(tab_state);
            let max_cols = ((size.width / self.face.cell_w().max(1)).saturating_sub(4)).clamp(1, 72) as u16;
            if let Some(tooltip) = tabs::render_tooltip(&full_title, max_cols, span.start, theme) {
                let (rect, tx, ty) = tooltip_layout(&tooltip, size, tab_bar_px, cell, scale);
                gpu.upload_tooltip(&mut self.atlas, &self.face, Some(&tooltip), tx, ty);
                self.tooltip_uploaded = true;
                tooltip_card = Some(rect);
            } else if self.tooltip_uploaded {
                gpu.upload_tooltip(&mut self.atlas, &self.face, None, 0.0, 0.0);
                self.tooltip_uploaded = false;
            }
        } else if !self.ui.open
            && !self.confirm_close
            && !self.limits_open
            && self.tab_edit.is_none()
            && let Some(banner) = &self.restore_banner
        {
            let max_cols = ((size.width / self.face.cell_w().max(1)).saturating_sub(4)).clamp(28, 42) as u16;
            let view = banner.render(theme, max_cols);
            let s = scale as f32;
            let pad_x = (10.0 * s).round();
            let pad_y = (8.0 * s).round();
            let card_w = f32::from(view.cols) * cell.0 + 2.0 * pad_x;
            let card_h = f32::from(view.rows) * cell.1 + 2.0 * pad_y;
            let margin = (14.0 * s).round();
            let card_x = (size.width as f32 - card_w - margin).max(8.0 * s).round();
            let card_y = (chrome_h + 12.0 * s).round();
            let tx = card_x + pad_x;
            let ty = card_y + pad_y;
            let rect = [card_x, card_y, card_w, card_h];
            gpu.upload_floating_cells(&mut self.atlas, &self.face, tx, ty, view.cols, view.rows, &view.cells);
            let btn_y = ty + f32::from(view.button_row) * cell.1;
            let restore_rect = [
                tx + f32::from(view.restore_cols.start) * cell.0,
                btn_y,
                f32::from(view.restore_cols.end - view.restore_cols.start) * cell.0,
                cell.1,
            ];
            let dismiss_rect = [
                tx + f32::from(view.dismiss_cols.start) * cell.0,
                btn_y,
                f32::from(view.dismiss_cols.end - view.dismiss_cols.start) * cell.0,
                cell.1,
            ];
            banner_buttons.push((dismiss_rect, banner.hover == Some(BannerAction::Dismiss)));
            banner_buttons.push((restore_rect, true));
            self.restore_banner_view = Some(view);
            self.restore_banner_layout = Some((rect, tx, ty));
            self.restore_banner_dirty = false;
            self.open_with_menu = None;
            self.open_with_layout = None;
            self.open_with_dirty = false;
            self.tab_menu_view = None;
            self.tab_menu_layout = None;
            self.tab_menu_dirty = false;
            self.voice_pill_text_key = None;
            self.tooltip_uploaded = true;
            tooltip_card = Some(rect);
        } else if self.tooltip_uploaded
            || self.open_with_dirty
            || self.tab_menu_dirty
            || self.main_menu_dirty
            || self.restore_banner_dirty
            || self.search_dirty
        {
            gpu.upload_tooltip(&mut self.atlas, &self.face, None, 0.0, 0.0);
            self.tooltip_uploaded = false;
            self.open_with_menu = None;
            self.open_with_layout = None;
            self.open_with_dirty = false;
            self.tab_menu_view = None;
            self.tab_menu_layout = None;
            self.tab_menu_dirty = false;
            self.main_menu_view = None;
            self.main_menu_layout = None;
            self.main_menu_dirty = false;
            self.restore_banner_view = None;
            self.restore_banner_layout = None;
            self.restore_banner_dirty = false;
            self.search_view = None;
            self.search_layout = None;
            self.search_dirty = false;
            self.voice_pill_text_key = None;
        }
        self.scratch_tab_statuses.clear();
        self.scratch_tab_statuses.extend(self.tabs.iter().map(|tab| tab.activity.status()));
        self.scratch_tab_agents.clear();
        self.scratch_tab_agents.extend(self.tabs.iter().map(|tab| tab.agent));
        self.scratch_tab_robot_colors.clear();
        self.scratch_tab_robot_colors.extend(self.tabs.iter().map(|tab| tab.robot_color));
        let robot_mode = self.ui.tab_icons == settings::TabIconsMode::Robots;
        let secs = self.status_anim_origin.elapsed().as_secs_f32();
        let ping_pong = 0.5 - 0.5 * (secs * std::f32::consts::PI / STATUS_SWEEP_SECS).cos();
        let spinner_phase = (secs * 1.1).fract();
        let shapes = &mut self.scratch_shapes;
        shapes.clear();
        push_tab_bar_shapes(
            shapes,
            &self.bar,
            &self.scratch_tab_statuses,
            &self.scratch_tab_agents,
            &self.scratch_tab_robot_colors,
            robot_mode,
            ping_pong,
            self.bar_hover,
            size,
            tab_bar_px,
            self.face.cell_w().max(1),
            scale,
            theme,
            self.ui.glass,
            light,
        );
        #[cfg(target_os = "macos")]
        shapes.push(GlassShape::new(0.0, chrome_h - scale as f32, size.width as f32, scale as f32, GLASS_DIVIDER));
        if let Some(menu) = &self.main_menu {
            let cw = self.face.cell_w().max(1) as f32;
            let s = scale as f32;
            let chrome = scrollbar.top as f32;
            let pad_y = ((chrome - self.face.cell_h().max(1) as f32) * 0.5 - 3.0 * s).max(3.0 * s);
            let pill_h = (chrome - 2.0 * pad_y).max(16.0 * s);
            for &(cat, ref range) in &self.title_bar.menu_items {
                let is_active = cat == menu.category;
                let is_hover = self.title_hover == Some(TitleHit::MenuItem(cat));
                if is_active || is_hover {
                    let x = f32::from(range.start) * cw;
                    let w = f32::from(range.end - range.start) * cw;
                    shapes.push(
                        GlassShape::new(x, pad_y, w, pill_h, GLASS_TAB_HOVER)
                            .with_radius((6.0 * s).min(pill_h * 0.5))
                            .with_lit(if is_active {
                                if light { 0.12 } else { 0.16 }
                            } else if light {
                                0.07
                            } else {
                                0.09
                            }),
                    );
                }
            }
        }
        if let Some(panel) = &self.panel {
            // The panel replaces the grid cells it covers, so its unified modal sheet goes under the grid.
            let pad = (4.0 * scale) as f32;
            let raw_x = origin.0 + f32::from(panel.origin_col) * cell.0 - pad;
            let raw_y = origin.1 + f32::from(panel.origin_row) * cell.1 - pad;
            let raw_r = origin.0 + f32::from(panel.origin_col + panel.cols) * cell.0 + pad;
            let raw_b = origin.1 + f32::from(panel.origin_row + panel.rows) * cell.1 + pad;
            let min_x = (4.0 * scale) as f32;
            let min_y = chrome_h + (4.0 * scale) as f32;
            let max_r = (size.width as f32 - (4.0 * scale) as f32).max(min_x + 1.0);
            let max_b = (size.height as f32 - tab_bar_h - (4.0 * scale) as f32).max(min_y + 1.0);
            let x = raw_x.clamp(min_x, max_r);
            let y = raw_y.clamp(min_y, max_b);
            let w = (raw_r.clamp(x, max_r) - x).max(1.0);
            let h = (raw_b.clamp(y, max_b) - y).max(1.0);
            shapes.push(modal_card([x, y, w, h], tune.radius, scale, theme, self.ui.glass, tune.dialog));
        }
        let overlay = shapes.len();
        push_tab_bar_overlay_icons(
            shapes,
            &self.bar,
            &self.scratch_tab_statuses,
            &self.scratch_tab_agents,
            &self.scratch_tab_robot_colors,
            robot_mode,
            spinner_phase,
            self.bar_hover,
            size,
            tab_bar_px,
            self.face.cell_w().max(1),
            scale,
        );
        if let Some(panel) = &self.panel {
            push_keycaps(shapes, panel, origin, cell, scale);
            push_panel_decorations(
                shapes,
                panel,
                origin,
                cell,
                scale,
                theme,
                self.ui.glass,
                light,
                self.panel_hover,
            );
        }
        self.copy_block_rects.clear();
        let show_copy_blocks = show_terminal
            && !self.limits_open
            && self.open_with.is_none()
            && self.tab_menu.is_none()
            && self.tab_edit.is_none()
            && self.presented_tab == Some(tab_id)
            && self.tabs[active].agent.is_some()
            && !self.copy_blocks.is_empty();
        if show_copy_blocks {
            let accent = self.tabs[active].agent.map_or(theme.accent, Agent::color);
            let now = Instant::now();
            let active_feedback = self
                .copy_feedback
                .filter(|(fb_tab, _, at)| *fb_tab == tab_id && now < *at)
                .map(|(_, lines, _)| lines);
            let s = scale as f32;
            let btn_bg = if light {
                crate::color::Rgb::new(0xF3, 0xF5, 0xF9)
            } else {
                crate::color::Rgb::new(0x1E, 0x22, 0x2C)
            };
            let btn_alpha = if self.ui.glass { 0.86 } else { 0.92 };
            for (index, block) in self.copy_blocks.iter().enumerate() {
                let (card, btn) = copy_block_layout(
                    *block,
                    origin,
                    cell,
                    self.grid_cols,
                    self.grid_rows,
                    scale,
                );
                self.copy_block_rects.push((card, btn));
                let is_copied = active_feedback == Some(block.lines);
                let is_btn_hot = self.copy_hover_btn == Some(index);
                let is_card_hot = is_btn_hot || self.copy_hover_card == Some(index);
                let card_lit = if is_copied {
                    1.0
                } else if is_card_hot {
                    0.5
                } else {
                    0.0
                };
                shapes.push(
                    GlassShape::new(card[0], card[1], card[2], card[3], GLASS_BLOCK_CARD)
                        .with_radius(10.0 * s)
                        .with_tint(accent, 1.0)
                        .with_lit(card_lit)
                        .with_icon(if self.ui.glass { 1.0 } else { 0.0 }),
                );
                let btn_lit = if is_btn_hot {
                    1.0
                } else if is_card_hot {
                    0.45
                } else {
                    0.0
                };
                shapes.push(
                    GlassShape::new(btn[0], btn[1], btn[2], btn[3], GLASS_COPY_BUTTON)
                        .with_radius(6.5 * s)
                        .with_tint(btn_bg, btn_alpha)
                        .with_lit(btn_lit)
                        .with_icon(if is_copied { ICON_CHECK } else { ICON_COPY }),
                );
            }
        }
        // Compact circular Liquid Glass microphone button anchored at the right end of the active
        // input row, shown ONLY for agents with native voice support (Claude `/voice`, Agy `/record`).
        self.voice_btn_rect = None;
        self.voice_pill_rect = None;
        self.voice_stop_rect = None;
        self.scroll_bottom_rect = None;
        let show_scroll_bottom = show_terminal
            && !self.limits_open
            && self.open_with.is_none()
            && self.tab_edit.is_none()
            && self.presented_tab == Some(tab_id)
            && self.scrolled_up;
        if show_scroll_bottom {
            let s = scale as f32;
            let d = (34.0 * s).round();
            let x = (scrollbar.gutter_left() as f32 - d - 14.0 * s).max(8.0 * s).round();
            let y = (size.height as f32 - tab_bar_h - d - 14.0 * s)
                .max(chrome_h + 10.0 * s)
                .round();
            let (btn_bg, btn_alpha) = if light {
                (crate::color::Rgb::new(0xF5, 0xF7, 0xFA), 0.90)
            } else {
                (crate::color::Rgb::new(0x16, 0x1A, 0x22), 0.86)
            };
            self.scroll_bottom_rect = Some([x, y, d, d]);
            shapes.push(
                GlassShape::new(x, y, d, d, GLASS_COPY_BUTTON)
                    .with_radius(d * 0.5)
                    .with_tint(btn_bg, btn_alpha)
                    .with_lit(if self.scroll_bottom_hot { 1.0 } else { 0.0 })
                    .with_icon(ICON_SCROLL_DOWN),
            );
        }
        let voice_recording = self.voice.as_ref().is_some_and(|v| v.tab_id == tab_id)
            || self.pending_voice_submit.as_ref().is_some_and(|p| p.tab_id == tab_id);
        let show_voice_btn = show_terminal
            && !self.limits_open
            && self.open_with.is_none()
            && self.tab_edit.is_none()
            && self.presented_tab == Some(tab_id)
            && voice::supports_native_voice(self.tabs[active].agent)
            && (self.voice_composer.is_some() || voice_recording);
        if show_voice_btn {
            let band = self
                .voice_composer
                .unwrap_or([0, self.grid_rows.saturating_sub(3), self.grid_cols, self.grid_rows.saturating_sub(2)]);
            let btn = voice_button_layout(band, origin, cell, self.grid_cols, self.grid_rows, scale);
            let accent = self.tabs[active].agent.map_or(theme.accent, Agent::color);
            self.voice_btn_rect = Some(btn);
            shapes.push(
                GlassShape::new(btn[0], btn[1], btn[2], btn[3], GLASS_VOICE_BUTTON)
                    .with_tint(accent, 1.0)
                    .with_lit(if self.voice_btn_hot { 1.0 } else { 0.0 })
                    .with_icon(if voice_recording { 1.0 } else { 0.0 }),
            );
        }
        if let Some(layout) = voice_pill_layout
            && let Some((pill_agent, bars)) = self
                .voice
                .as_ref()
                .filter(|v| v.tab_id == tab_id)
                .map(|v| (v.agent, v.bars()))
                .or_else(|| {
                    self.pending_voice_submit
                        .as_ref()
                        .filter(|p| p.tab_id == tab_id)
                        .map(|p| (p.agent, [0.16; WAVE_BARS]))
                })
        {
            let s = scale as f32;
            let pill_alpha = if light {
                if self.ui.glass { 0.92 } else { 0.98 }
            } else if self.ui.glass {
                0.88
            } else {
                0.96
            };
            // Match the active AI's brand color (same palette as the tab's Working bar).
            let accent = pill_agent.color();
            self.voice_pill_rect = Some(layout.pill);
            self.voice_stop_rect = Some(layout.stop);
            shapes.push(
                GlassShape::new(layout.pill[0], layout.pill[1], layout.pill[2], layout.pill[3], GLASS_VOICE_PILL)
                    .with_radius(layout.pill[3] * 0.5)
                    .with_tint(accent, pill_alpha),
            );
            shapes.push(
                GlassShape::new(layout.dot[0], layout.dot[1], layout.dot[2], layout.dot[3], GLASS_DOT)
                    .with_tint(accent, 1.0)
                    .with_icon(1.0),
            );
            let bar_w = (2.2 * s).max(2.0);
            let bar_gap = (2.4 * s).max(2.0);
            let wave_cy = layout.wave[1] + layout.wave[3] * 0.5;
            let half_i = (WAVE_BARS as f32 - 1.0) * 0.5;
            for (idx, level) in bars.iter().enumerate() {
                let bh = (layout.wave[3] * level.clamp(0.14, 1.0)).max(3.5 * s);
                let bx = (layout.wave[0] + idx as f32 * (bar_w + bar_gap)).round();
                let by = (wave_cy - bh * 0.5).round();
                let center_prox = 1.0 - ((idx as f32 - half_i).abs() / half_i.max(1.0));
                let tint = if center_prox > 0.55 {
                    accent
                } else if light {
                    crate::color::Rgb::new(0x2A, 0x30, 0x3D)
                } else {
                    crate::color::Rgb::new(0xD8, 0xDE, 0xEA)
                };
                let alpha = 0.55 + 0.40 * center_prox;
                shapes.push(
                    GlassShape::new(bx, by, bar_w, bh, GLASS_VOICE_BAR)
                        .with_radius(bar_w * 0.5)
                        .with_tint(tint, alpha),
                );
            }
            shapes.push(GlassShape::new(
                layout.divider[0],
                layout.divider[1],
                layout.divider[2],
                layout.divider[3],
                GLASS_DIVIDER,
            ));
            shapes.push(
                GlassShape::new(layout.stop[0], layout.stop[1], layout.stop[2], layout.stop[3], GLASS_TAB_HOVER)
                    .with_radius(layout.stop[3] * 0.5)
                    .with_lit(if self.voice_stop_hot { 0.18 } else { 0.08 }),
            );
        }
        push_title_shapes(
            shapes,
            &self.title_bar,
            scrollbar.top,
            self.face.cell_w().max(1),
            scale,
            self.title_hover,
            self.main_menu.is_some(),
            window.is_maximized(),
            theme,
            light,
        );
        if let Some(dialog) = self.close_dialog.as_ref().filter(|_| self.confirm_close || self.tab_edit.is_some())
        {
            let rect = (dialog.origin_col, dialog.origin_row, dialog.cols, dialog.rows);
            let pad = (f64::from(tune.dialog_pad) * scale) as f32;
            shapes.push(sheet(rect, origin, cell, pad, scale, theme, tune.dialog, tune.radius).lit(self.ui.glass));
            let inset = (f64::from(tune.button_inset) * scale).round() as f32;
            for (cols, rows, choice) in dialog.buttons() {
                let x = origin.0 + f32::from(dialog.origin_col + cols.start) * cell.0 + inset;
                let y = origin.1 + f32::from(dialog.origin_row + rows.start) * cell.1 + inset;
                let w = f32::from(cols.end - cols.start) * cell.0 - 2.0 * inset;
                let h = f32::from(rows.end - rows.start) * cell.1 - 2.0 * inset;
                let button = GlassShape::new(x, y, w, h, GLASS_BUTTON);
                shapes.push(match choice {
                    confirm::Choice::Close => button.with_tint(theme.danger, tune.danger),
                    confirm::Choice::Cancel => button,
                });
            }
        } else if self.limits_open
            && let Some(popover) = &self.limits_popover
        {
            push_limits_shapes(shapes, popover, origin, cell, scale, theme, self.ui.glass, light, &tune);
        } else if let Some(rect) = tooltip_card {
            let radius = if !banner_buttons.is_empty() {
                tune.radius
            } else {
                tune.radius.min(12.0)
            };
            shapes.push(modal_card(rect, radius, scale, theme, self.ui.glass, tune.dialog));
            if let Some(hl) = menu_highlight_rect {
                shapes.push(
                    GlassShape::new(hl[0], hl[1], hl[2], hl[3], GLASS_TAB_HOVER)
                        .with_radius((6.0 * scale as f32).min(hl[3] * 0.5))
                        .with_lit(if light { 0.09 } else { 0.13 }),
                );
            }
            for (btn_rect, lit) in banner_buttons {
                if lit {
                    shapes.push(
                        GlassShape::new(btn_rect[0], btn_rect[1], btn_rect[2], btn_rect[3], GLASS_TAB_HOVER)
                            .with_radius((6.0 * scale as f32).min(btn_rect[3] * 0.5))
                            .with_lit(if light { 0.11 } else { 0.15 }),
                    );
                }
            }
        }
        gpu.set_glass_shapes(shapes, overlay, scale as f32, light, &tune);
        if let Err(err) = gpu.render(show_terminal && self.presented_tab == Some(tab_id)) {
            tracing::warn!(%err, "frame");
        }
    }

    fn theme(&self) -> Theme {
        color::theme(self.ui.style)
    }

    fn menu_context(&self) -> MenuContext<'_> {
        let active = if self.tabs.is_empty() { 0 } else { self.active.min(self.tabs.len() - 1) };
        let active_agent = self.tabs.get(active).and_then(|t| t.agent);
        let voice_supported = voice::supports_native_voice(active_agent);
        let voice_active = self.tabs.get(active).is_some_and(|t| {
            self.voice.as_ref().is_some_and(|v| v.tab_id == t.id)
                || self.pending_voice_submit.as_ref().is_some_and(|p| p.tab_id == t.id)
        });
        let maximized = self.window.as_ref().is_some_and(|w| w.is_maximized());
        MenuContext {
            tab_count: self.tabs.len(),
            active_tab: active,
            has_closed_tabs: !self.closed_tabs.is_empty(),
            has_selection: self.selection.is_some(),
            scrolled_up: self.scrolled_up,
            maximized,
            font_name: self.ui.font_name(),
            font_size: self.ui.size,
            style_index: self.ui.style,
            glass: self.ui.glass,
            limits_health: self.limits_snap.health(),
            tab_icons: self.ui.tab_icons,
            restore: self.ui.restore,
            remote_enabled: self.ui.remote,
            remote_running: self.remote.is_running(),
            voice_supported,
            voice_active,
            keymap: &self.ui.keymap,
        }
    }

    fn open_main_menu(&mut self, category: MenuCategory) {
        self.close_open_with();
        self.close_tab_menu();
        self.close_limits();
        self.close_settings();
        self.tooltip_shown = false;
        self.tooltip_at = None;
        let ctx = self.menu_context();
        self.main_menu = Some(MainMenuState::build(category, &ctx));
        self.main_menu_dirty = true;
        self.bar_dirty = true;
        self.redraw();
    }

    fn close_main_menu(&mut self) {
        let cleared_hover = matches!(self.title_hover, Some(TitleHit::MenuItem(_)));
        if self.main_menu.is_some() || self.main_menu_view.is_some() || cleared_hover {
            self.main_menu = None;
            self.main_menu_view = None;
            self.main_menu_layout = None;
            if cleared_hover {
                self.title_hover = None;
            }
            self.main_menu_dirty = true;
            self.bar_dirty = true;
            if self.restore_banner.is_some() {
                self.restore_banner_dirty = true;
            }
            self.redraw();
        }
    }

    fn refresh_main_menu(&mut self) {
        if let Some(mut menu) = self.main_menu.take() {
            let ctx = self.menu_context();
            menu.refresh(&ctx);
            self.main_menu = Some(menu);
            self.main_menu_dirty = true;
            self.bar_dirty = true;
            self.redraw();
        }
    }

    fn main_menu_contains(&self, x: f64, y: f64) -> bool {
        let Some((rect, _, _)) = self.main_menu_layout else {
            return false;
        };
        let (px, py) = (x as f32, y as f32);
        px >= rect[0] && px <= rect[0] + rect[2] && py >= rect[1] && py <= rect[1] + rect[3]
    }

    fn main_menu_hit(&self, x: f64, y: f64) -> Option<(usize, MainMenuAction)> {
        let (rect, _tx, ty) = self.main_menu_layout?;
        let menu = self.main_menu_view.as_ref()?;
        let (px, py) = (x as f32, y as f32);
        if px < rect[0] || px > rect[0] + rect[2] || py < ty {
            return None;
        }
        let cell_h = self.face.cell_h().max(1) as f32;
        let local_row = ((py - ty) / cell_h).floor() as i32;
        if local_row < 0 || local_row >= i32::from(menu.rows) {
            return None;
        }
        menu.action_for_row(local_row as u16)
    }

    fn execute_main_menu(&mut self, action: MainMenuAction) {
        let keep_open = menu::keeps_menu_open(action);
        if !keep_open {
            self.close_main_menu();
        }
        match action {
            MainMenuAction::NewTab => {
                if let Err(err) = self.open_tab() {
                    tracing::warn!(%err, "new tab");
                }
            }
            MainMenuAction::DuplicateTab => {
                if !self.tabs.is_empty() {
                    let idx = self.active.min(self.tabs.len() - 1);
                    let cwd = self.live_tab_cwd(idx);
                    if let Err(err) = self.open_tab_at(idx + 1, cwd, None, None, None, None, None) {
                        tracing::warn!(%err, "duplicate tab did not open");
                    }
                }
            }
            MainMenuAction::RenameTab => {
                if !self.tabs.is_empty() {
                    let idx = self.active.min(self.tabs.len() - 1);
                    self.start_label_edit(idx);
                }
            }
            MainMenuAction::ReopenClosedTab => self.reopen_closed_tab(),
            MainMenuAction::CloseTab => {
                if !self.tabs.is_empty() {
                    let idx = self.active.min(self.tabs.len() - 1);
                    self.close_tab(idx);
                }
            }
            MainMenuAction::CloseOtherTabs => {
                if self.tabs.len() > 1 {
                    let keep = self.active.min(self.tabs.len() - 1);
                    for i in (0..self.tabs.len()).rev() {
                        if i != keep {
                            self.close_tab(i);
                        }
                    }
                }
            }
            MainMenuAction::CloseTabsToRight => {
                if !self.tabs.is_empty() {
                    let anchor = self.active.min(self.tabs.len() - 1);
                    for i in (anchor + 1..self.tabs.len()).rev() {
                        self.close_tab(i);
                    }
                }
            }
            MainMenuAction::OpenSettings => self.open_settings_section(settings::SettingsSection::Appearance),
            MainMenuAction::CycleRestore => self.cycle_restore_mode(),
            MainMenuAction::Exit => {
                if self.tabs.len() > 1 {
                    self.ask_close();
                } else {
                    self.exit_confirmed = true;
                }
            }
            MainMenuAction::Copy => self.copy_selection(),
            MainMenuAction::Paste => self.paste(false),
            MainMenuAction::Find => self.open_search(),
            MainMenuAction::JumpToBottom => self.scroll_to_bottom(),
            MainMenuAction::ClearSelection => self.clear_selection(),
            MainMenuAction::FontLarger => self.apply_size(1.0),
            MainMenuAction::FontSmaller => self.apply_size(-1.0),
            MainMenuAction::NextFont => self.apply_font(1),
            MainMenuAction::ToggleGlass => self.toggle_glass(),
            MainMenuAction::OpenGlassLook => self.open_settings_section(settings::SettingsSection::GlassLook),
            MainMenuAction::ToggleTabIcons => self.toggle_tab_icons(),
            MainMenuAction::SelectTheme(idx) => self.apply_style(idx),
            MainMenuAction::ToggleMaximize => {
                if let Some(window) = self.window.clone() {
                    window.set_maximized(!window.is_maximized());
                    self.bar_dirty = true;
                    self.redraw();
                }
            }
            MainMenuAction::OpenLimits => {
                if !self.limits_open {
                    self.toggle_limits();
                }
            }
            MainMenuAction::OpenMobile => self.open_settings_section(settings::SettingsSection::MobilePwa),
            MainMenuAction::ToggleRemote => self.toggle_remote(),
            MainMenuAction::ToggleVoice => self.toggle_voice(),
            MainMenuAction::OpenShortcuts => self.open_settings_section(settings::SettingsSection::Keymap),
            MainMenuAction::OpenConfigFile => {
                let path = settings::config_path();
                if let Some(dir) = path.parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                if !path.exists() {
                    self.ui.save();
                }
                self.open_target(&path.display().to_string());
            }
        }
        if keep_open {
            self.refresh_main_menu();
        }
    }

    fn open_settings_section(&mut self, section: settings::SettingsSection) {
        self.close_main_menu();
        self.close_open_with();
        self.close_tab_menu();
        self.close_limits();
        self.ui.open = true;
        self.settings_section = section;
        self.keymap_capture = None;
        self.keymap_notice = None;
        match section {
            settings::SettingsSection::GlassLook => self.glass_scroll = 0,
            settings::SettingsSection::Keymap => self.keys_scroll = 0,
            settings::SettingsSection::MobilePwa => {
                self.mobile_qr_mode = remote::MobileQrMode::Pair;
                self.available_agents = limits::installed_agents();
                self.sync_remote_state();
                self.remote.refresh_peers();
            }
            _ => {}
        }
        self.panel_dirty = true;
        self.bar_dirty = true;
        self.redraw();
    }

    fn toggle_settings(&mut self) {
        if self.ui.open && self.settings_section == settings::SettingsSection::Appearance {
            self.close_settings();
        } else {
            self.open_settings_section(settings::SettingsSection::Appearance);
        }
    }

    fn toggle_mobile(&mut self) {
        if self.ui.open && self.settings_section == settings::SettingsSection::MobilePwa {
            self.close_settings();
        } else {
            self.open_settings_section(settings::SettingsSection::MobilePwa);
        }
    }

    fn toggle_limits(&mut self) {
        self.close_main_menu();
        self.close_open_with();
        self.close_tab_menu();
        if self.limits_open {
            self.close_limits();
            return;
        }
        self.close_settings();
        self.request_poll(false);
        self.limits_open = true;
        self.limits_dirty = true;
        self.limits_selected = None;
        self.bar_dirty = true;
        self.refresh_limits(false);
        self.redraw();
    }

    fn close_tab_menu(&mut self) {
        if self.tab_menu.is_some() || self.tab_menu_view.is_some() {
            self.tab_menu = None;
            self.tab_menu_view = None;
            self.tab_menu_layout = None;
            self.tab_menu_dirty = true;
            if self.restore_banner.is_some() {
                self.restore_banner_dirty = true;
            }
            self.redraw();
        }
    }

    fn open_tab_menu_at_cursor(&mut self) -> bool {
        if self.ui.open || self.confirm_close || self.limits_open || self.tab_edit.is_some() {
            return false;
        }
        self.close_main_menu();
        if self.tabs.is_empty() {
            return false;
        }
        let Some((x, y)) = self.cursor else {
            return false;
        };
        if !self.is_bar_y(y) {
            return false;
        }
        let col = strip_col(x, self.face.cell_w(), self.bar.cells.len());
        let target = match tabs::hit(&self.bar, col) {
            Some(BarHit::NewTab) => TabMenuTarget::NewTabButton,
            Some(BarHit::Select(idx) | BarHit::Close(idx)) => TabMenuTarget::Tab(idx),
            None => TabMenuTarget::EmptyBar,
        };
        self.tooltip_shown = false;
        self.tooltip_at = None;
        self.tab_menu = Some(TabMenuState::build(
            target,
            (x as f32, y as f32),
            self.tabs.len(),
            &self.closed_tabs,
        ));
        self.tab_menu_dirty = true;
        self.redraw();
        true
    }

    fn tab_menu_contains(&self, x: f64, y: f64) -> bool {
        let Some((rect, _, _)) = self.tab_menu_layout else {
            return false;
        };
        let (px, py) = (x as f32, y as f32);
        px >= rect[0] && px <= rect[0] + rect[2] && py >= rect[1] && py <= rect[1] + rect[3]
    }

    fn tab_menu_hit(&self, x: f64, y: f64) -> Option<(usize, TabMenuAction)> {
        let (rect, _tx, ty) = self.tab_menu_layout?;
        let menu = self.tab_menu_view.as_ref()?;
        let (px, py) = (x as f32, y as f32);
        if px < rect[0] || px > rect[0] + rect[2] || py < ty {
            return None;
        }
        let cell_h = self.face.cell_h().max(1) as f32;
        let local_row = ((py - ty) / cell_h).floor() as i32;
        if local_row < 0 || local_row >= i32::from(menu.rows) {
            return None;
        }
        menu.action_for_row(local_row as u16)
    }

    fn execute_tab_menu(&mut self, action: TabMenuAction) {
        self.close_tab_menu();
        match action {
            TabMenuAction::ReopenLast => self.reopen_closed_tab(),
            TabMenuAction::ReopenRecent(offset) => self.reopen_recent_tab(offset),
            TabMenuAction::DuplicateTab(idx) => {
                if idx < self.tabs.len() {
                    let cwd = self.live_tab_cwd(idx);
                    if let Err(err) = self.open_tab_at(idx + 1, cwd, None, None, None, None, None) {
                        tracing::warn!(%err, "duplicate tab did not open");
                    }
                }
            }
            TabMenuAction::RenameTab(idx) => {
                if idx < self.tabs.len() {
                    self.start_label_edit(idx);
                }
            }
            TabMenuAction::CloseTab(idx) => self.close_tab(idx),
            TabMenuAction::CloseOtherTabs(keep) => {
                if keep < self.tabs.len() {
                    for i in (0..self.tabs.len()).rev() {
                        if i != keep {
                            self.close_tab(i);
                        }
                    }
                }
            }
            TabMenuAction::CloseTabsToRight(anchor) => {
                for i in (anchor + 1..self.tabs.len()).rev() {
                    self.close_tab(i);
                }
            }
        }
    }

    fn restore_banner_contains(&self, x: f64, y: f64) -> bool {
        let Some((rect, _, _)) = self.restore_banner_layout else {
            return false;
        };
        let (px, py) = (x as f32, y as f32);
        px >= rect[0] && px <= rect[0] + rect[2] && py >= rect[1] && py <= rect[1] + rect[3]
    }

    fn restore_banner_hit(&self, x: f64, y: f64) -> Option<BannerAction> {
        let (rect, tx, ty) = self.restore_banner_layout?;
        let view = self.restore_banner_view.as_ref()?;
        let (px, py) = (x as f32, y as f32);
        if px < rect[0] || px > rect[0] + rect[2] || py < rect[1] || py > rect[1] + rect[3] {
            return None;
        }
        let cell_w = self.face.cell_w().max(1) as f32;
        let cell_h = self.face.cell_h().max(1) as f32;
        let local_col = ((px - tx) / cell_w).floor() as i32;
        let local_row = ((py - ty) / cell_h).floor() as i32;
        if local_col < 0
            || local_row < 0
            || local_col >= i32::from(view.cols)
            || local_row >= i32::from(view.rows)
        {
            return None;
        }
        view.hit(local_col as u16, local_row as u16)
    }

    fn close_open_with(&mut self) {
        if self.open_with.is_some() || self.open_with_menu.is_some() {
            self.open_with = None;
            self.open_with_menu = None;
            self.open_with_layout = None;
            self.open_with_dirty = true;
            if self.restore_banner.is_some() {
                self.restore_banner_dirty = true;
            }
            self.redraw();
        }
    }

    fn open_with_at_cursor(&mut self) -> bool {
        if self.ui.open || self.confirm_close || self.limits_open || self.tab_edit.is_some() {
            return false;
        }
        self.close_main_menu();
        let Some((x, y)) = self.cursor else {
            return false;
        };
        let Some(target) = self.link_at(x, y) else {
            return false;
        };
        self.pending_link = None;
        let anchor = (x as f32, y as f32);
        let proxy = self.proxy.clone();
        std::thread::Builder::new()
            .name("rustty-openwith".into())
            .spawn(move || {
                let state = OpenWithState::discover(target, anchor);
                let _ = proxy.send_event(Wake::OpenWith(state));
            })
            .ok();
        true
    }

    fn open_with_contains(&self, x: f64, y: f64) -> bool {
        let Some((rect, _, _)) = self.open_with_layout else {
            return false;
        };
        let (px, py) = (x as f32, y as f32);
        px >= rect[0] && px <= rect[0] + rect[2] && py >= rect[1] && py <= rect[1] + rect[3]
    }

    fn open_with_hit(&self, x: f64, y: f64) -> Option<(usize, MenuAction)> {
        let (rect, _tx, ty) = self.open_with_layout?;
        let menu = self.open_with_menu.as_ref()?;
        let (px, py) = (x as f32, y as f32);
        if px < rect[0] || px > rect[0] + rect[2] || py < ty {
            return None;
        }
        let cell_h = self.face.cell_h().max(1) as f32;
        let local_row = ((py - ty) / cell_h).floor() as i32;
        if local_row < 0 || local_row >= i32::from(menu.rows) {
            return None;
        }
        menu.action_for_row(local_row as u16)
    }

    fn execute_open_with(&mut self, action: MenuAction) {
        match action {
            MenuAction::ToggleDefault => {
                if let Some(state) = &mut self.open_with {
                    state.set_default = !state.set_default;
                    self.open_with_dirty = true;
                    self.redraw();
                }
            }
            MenuAction::OpenApp(idx) => {
                let Some(state) = self.open_with.take() else {
                    return;
                };
                self.open_with_menu = None;
                self.open_with_layout = None;
                self.open_with_dirty = true;
                self.redraw();
                if let Some(app) = state.apps.get(idx).cloned() {
                    let mime = state.mime;
                    let target = state.target;
                    let set_default = state.set_default;
                    #[cfg(target_os = "linux")]
                    let activation_token =
                        self.request_activation_token(app.desktop_id.strip_suffix(".desktop"));
                    #[cfg(not(target_os = "linux"))]
                    let activation_token: Option<String> = None;
                    std::thread::Builder::new()
                        .name("rustty-launch".into())
                        .spawn(move || {
                            if set_default {
                                openwith::set_default_app(&mime, &app.desktop_id);
                            }
                            openwith::launch_app(&app, &target, activation_token.as_deref());
                        })
                        .ok();
                }
            }
            MenuAction::OpenDefault => {
                let Some(state) = self.open_with.take() else {
                    return;
                };
                self.open_with_menu = None;
                self.open_with_layout = None;
                self.open_with_dirty = true;
                self.redraw();
                self.open_target(&state.target);
            }
            MenuAction::OpenContainingFolder => {
                let Some(state) = self.open_with.take() else {
                    return;
                };
                self.open_with_menu = None;
                self.open_with_layout = None;
                self.open_with_dirty = true;
                self.redraw();
                if let Some(folder) = state.containing_folder() {
                    self.open_containing_folder(&state.target, folder);
                }
            }
            MenuAction::CopyTarget => {
                let Some(state) = self.open_with.take() else {
                    return;
                };
                self.open_with_menu = None;
                self.open_with_layout = None;
                self.open_with_dirty = true;
                self.clipboard.set(&state.target, false);
                self.redraw();
            }
        }
    }

    fn flush_dropped_files(&mut self) {
        if self.dropped_files.is_empty() || self.tabs.is_empty() {
            self.dropped_files.clear();
            return;
        }
        let paths = std::mem::take(&mut self.dropped_files);
        let text = clipboard::format_dropped_paths(&paths);
        let active = self.active.min(self.tabs.len() - 1);
        if let Some(bracketed) = self.tabs[active]
            .session
            .term
            .try_lock()
            .ok()
            .map(|term| term.bracketed_paste())
        {
            self.key_bracketed = bracketed;
        }
        let bytes = clipboard::paste_bytes(&text, self.key_bracketed);
        self.clear_selection();
        if self.tabs[active].activity.on_input(Instant::now()) {
            self.bar_dirty = true;
        }
        if let Err(err) = self.tabs[active].session.pty.write_all(&bytes) {
            tracing::warn!(%err, "pty drop write");
        }
        self.redraw();
    }

    fn close_limits(&mut self) {
        if !self.limits_open && self.limits_popover.is_none() {
            return;
        }
        self.limits_open = false;
        self.limits_popover = None;
        self.limits_selected = None;
        self.limits_dirty = true;
        if self.restore_banner.is_some() {
            self.restore_banner_dirty = true;
        }
        self.bar_dirty = true;
        self.redraw();
    }

    fn refresh_limits(&mut self, force_cmd: bool) {
        if self.limits_loading {
            return;
        }
        let allow_cmd = self.ui.limits_cmd.is_some()
            && (force_cmd
                || self
                    .last_limits_cmd
                    .is_none_or(|at| at.elapsed() >= limits::cmd_cooldown()));
        if allow_cmd {
            self.last_limits_cmd = Some(Instant::now());
        }
        self.limits_loading = true;
        if self.limits_open {
            self.limits_dirty = true;
        }
        let cmd = self.ui.limits_cmd.clone();
        let proxy = self.proxy.clone();
        std::thread::Builder::new()
            .name("rustty-limits".into())
            .spawn(move || {
                let snap = limits::collect(cmd.as_deref(), allow_cmd);
                let _ = proxy.send_event(Wake::Limits(snap));
            })
            .ok();
    }

    fn toggle_remote(&mut self) {
        self.ui.remote = !self.ui.remote;
        if self.ui.remote {
            if let Err(err) = self.remote.start(self.ui.remote_port) {
                tracing::warn!(%err, "failed to start Mobile PWA server");
                self.ui.remote = false;
            } else {
                self.sync_remote_state();
                self.settings_section = settings::SettingsSection::MobilePwa;
            }
        } else {
            self.remote.stop();
        }
        self.panel_dirty = true;
        self.ui.save();
        self.redraw();
    }

    fn on_remote_command(&mut self, cmd: RemoteCommand) {
        match cmd {
            RemoteCommand::OpenTab { agent, cwd } => {
                let index = self.tabs.len();
                let launch_cmd = agent.map(|a| remote::agent_launch_command(a).to_string());
                if let Err(err) = self.open_tab_at(index, cwd, None, None, agent, None, launch_cmd) {
                    tracing::warn!(%err, "remote open tab failed");
                }
            }
            RemoteCommand::CloseTab { tab_id } => {
                if self.tabs.len() > 1
                    && let Some(index) = self.tabs.iter().position(|t| t.id == tab_id)
                {
                    self.close_tab(index);
                }
            }
            RemoteCommand::FocusTab { tab_id } => {
                if let Some(index) = self.tabs.iter().position(|t| t.id == tab_id) {
                    self.focus_tab(index);
                }
            }
            RemoteCommand::TabInput { tab_id } => {
                if let Some(index) = self.tabs.iter().position(|t| t.id == tab_id) {
                    let cleared = self.tabs[index].activity.on_input(Instant::now());
                    if cleared {
                        #[cfg(target_os = "linux")]
                        self.notifier.dismiss(tab_id);
                        self.bar_dirty = true;
                        self.status_anim_dirty = true;
                        self.sync_remote_state();
                        self.redraw();
                    }
                }
            }
            RemoteCommand::StatusChanged => {
                if self.ui.open && self.settings_section == settings::SettingsSection::MobilePwa {
                    self.panel_dirty = true;
                    self.redraw();
                }
            }
        }
    }

    fn set_restore_mode(&mut self, mode: RestoreMode) {
        if self.ui.restore == mode {
            return;
        }
        self.ui.restore = mode;
        if self.ui.restore == RestoreMode::Off {
            self.session_store.remove_own_session();
            self.session_dirty_since = None;
        } else {
            self.mark_session_dirty();
        }
        self.panel_dirty = true;
        self.ui.save();
        self.redraw();
    }

    fn cycle_restore_mode(&mut self) {
        self.set_restore_mode(self.ui.restore.next());
    }

    fn set_tab_icons(&mut self, mode: settings::TabIconsMode) {
        if self.ui.tab_icons == mode {
            return;
        }
        self.ui.tab_icons = mode;
        self.ui.save();
        self.bar_dirty = true;
        self.panel_dirty = true;
        self.status_anim_dirty = true;
        self.redraw();
    }

    fn toggle_tab_icons(&mut self) {
        self.set_tab_icons(self.ui.tab_icons.next());
    }

    fn ask_close(&mut self) {
        self.close_open_with();
        self.close_tab_menu();
        self.close_settings();
        self.close_limits();
        self.confirm_close = true;
        self.confirm_dirty = true;
        self.scroll_drag = false;
        self.redraw();
    }

    fn cancel_close(&mut self) {
        self.confirm_close = false;
        self.confirm_dirty = true;
        self.close_dialog = None;
        if self.restore_banner.is_some() {
            self.restore_banner_dirty = true;
        }
        self.redraw();
    }

    fn close_settings(&mut self) {
        if !self.ui.open && self.panel.is_none() {
            return;
        }
        self.ui.open = false;
        self.settings_section = settings::SettingsSection::Appearance;
        self.keymap_capture = None;
        self.keymap_notice = None;
        self.mobile_qr_mode = remote::MobileQrMode::Pair;
        self.panel = None;
        self.panel_hover = None;
        self.panel_dirty = false;
        if self.restore_banner.is_some() {
            self.restore_banner_dirty = true;
        }
        self.bar_dirty = true;
        if let Some(tab) = self.tabs.get(self.active) {
            tab.session.update(|term| term.damage_all());
        }
        self.redraw();
    }

    fn apply_style(&mut self, index: usize) {
        if index == self.ui.style || index >= color::THEMES.len() {
            return;
        }
        self.ui.style = index;
        #[cfg(target_os = "macos")]
        self.ensure_blur();
        let theme = self.theme();
        if let Some(gpu) = &mut self.gpu {
            gpu.set_clear(theme.bg);
        }
        for tab in &self.tabs {
            tab.session.update(|term| term.restyle(theme.fg, theme.bg));
        }
        self.bar_dirty = true;
        self.panel_dirty = true;
        self.limits_dirty = true;
        self.ui.save();
        self.redraw();
    }

    /// Glass mode on or off. Off draws exactly the opaque window of before.
    fn toggle_glass(&mut self) {
        self.ui.glass = !self.ui.glass;
        let opacity = self.ui.glass.then_some(self.ui.glass_tune.opacity);
        if let Some(gpu) = &mut self.gpu {
            gpu.set_glass(opacity);
            if self.ui.glass && !gpu.supports_glass() {
                tracing::warn!("the surface is not premultiplied, glass mode has no effect");
            }
        }
        self.ensure_blur();
        // The bars grow in glass mode to hold the capsules, so the grid is measured again.
        self.fit();
        for tab in &self.tabs {
            tab.session.update(|term| term.damage_all());
        }
        self.bar_dirty = true;
        self.panel_dirty = true;
        self.limits_dirty = true;
        self.ui.save();
        self.redraw();
    }

    #[cfg(target_os = "macos")]
    fn ensure_blur(&mut self) {
        let enabled = self.ui.glass && self.gpu.as_ref().is_some_and(Renderer::supports_glass);
        if enabled && self.backdrop.is_none() {
            self.backdrop = self.window.as_deref().and_then(crate::macos::glass::Backdrop::new);
        }
        if let Some(backdrop) = &self.backdrop {
            backdrop.update(enabled, is_light(self.theme()));
        }
    }

    #[cfg(target_os = "linux")]
    fn ensure_blur(&mut self) {
        if !self.ui.glass || self.blur_tried {
            return;
        }
        let Some(window) = &self.window else {
            return;
        };
        self.blur_tried = true;
        self.blur = Blur::new(window);
        if self.blur.as_ref().is_some_and(|blur| !blur.supported()) {
            tracing::info!("the compositor offers background effects but not blur");
        }
    }

    fn apply_size(&mut self, delta: f32) {
        let previous = self.ui.size;
        self.ui.nudge_size(delta);
        if (self.ui.size - previous).abs() < 0.1 {
            return;
        }
        self.font_size = self.ui.size;
        let scale = self.window.as_ref().map(|window| window.scale_factor()).unwrap_or(1.0);
        self.rescale(scale);
        self.fit();
        self.panel_dirty = true;
        self.ui.save();
        self.redraw();
    }

    fn apply_font(&mut self, delta: isize) {
        let previous = self.ui.font;
        self.ui.cycle_font(delta);
        if self.ui.font == previous {
            return;
        }
        let Some(path) = self.ui.font_path().map(|path| path.to_path_buf()) else {
            return;
        };
        let scale = self.window.as_ref().map(|window| window.scale_factor()).unwrap_or(1.0);
        let px = (self.font_size * scale as f32).clamp(8.0, 64.0);
        match Face::load_file(&path, px) {
            Ok(face) => {
                self.face = face;
                self.atlas.discard();
                self.atlas.sync_cell(self.face.cell_w(), self.face.cell_h());
                self.atlas.warm(&self.face);
                for tab in &self.tabs {
                    tab.session.update(|term| term.damage_all());
                }
                self.fit();
                self.bar_dirty = true;
                self.panel_dirty = true;
                self.ui.save();
                self.redraw();
            }
            Err(err) => {
                self.ui.font = previous;
                    tracing::warn!(%err, "font");
            }
        }
    }

    fn on_panel(&mut self, hit: PanelHit) {
        match hit {
            PanelHit::Close => self.close_settings(),
            PanelHit::Section(sec) => {
                self.settings_section = sec;
                self.keymap_capture = None;
                self.keymap_notice = None;
                match sec {
                    settings::SettingsSection::GlassLook => self.glass_scroll = 0,
                    settings::SettingsSection::Keymap => self.keys_scroll = 0,
                    settings::SettingsSection::MobilePwa => {
                        self.mobile_qr_mode = remote::MobileQrMode::Pair;
                        self.available_agents = limits::installed_agents();
                        self.sync_remote_state();
                        self.remote.refresh_peers();
                    }
                    _ => {}
                }
                self.panel_dirty = true;
                self.redraw();
            }
            PanelHit::Smaller => self.apply_size(-1.0),
            PanelHit::Larger => self.apply_size(1.0),
            PanelHit::PrevFont => self.apply_font(-1),
            PanelHit::NextFont => self.apply_font(1),
            PanelHit::Glass => self.toggle_glass(),
            PanelHit::Restore => self.cycle_restore_mode(),
            PanelHit::SetRestore(mode) => self.set_restore_mode(mode),
            PanelHit::TabIcons => self.toggle_tab_icons(),
            PanelHit::SetTabIcons(mode) => self.set_tab_icons(mode),
            PanelHit::Remote => self.toggle_remote(),
            PanelHit::RemotePage => {
                if !self.remote.is_running() {
                    if let Err(err) = self.remote.start(self.ui.remote_port) {
                        tracing::warn!(%err, "failed to start Mobile PWA server");
                    } else {
                        self.sync_remote_state();
                    }
                }
                self.settings_section = settings::SettingsSection::MobilePwa;
                self.mobile_qr_mode = remote::MobileQrMode::Pair;
                self.remote.refresh_peers();
                self.panel_dirty = true;
                self.redraw();
            }
            PanelHit::RemoteBack => {
                self.settings_section = settings::SettingsSection::Appearance;
                self.panel_dirty = true;
                self.redraw();
            }
            PanelHit::RemoteCopyUrl => {
                let url = self.remote.status().pairing_url;
                self.clipboard.set(&url, false);
                self.mobile_copied_until = Some(Instant::now() + Duration::from_secs(2));
                self.panel_dirty = true;
                self.redraw();
            }
            PanelHit::RemoteRotate => {
                self.remote.rotate_token();
                self.mobile_qr_mode = remote::MobileQrMode::Pair;
                self.panel_dirty = true;
                self.redraw();
            }
            PanelHit::RemoteQrMode(mode) => {
                self.mobile_qr_mode = mode;
                self.panel_dirty = true;
                self.redraw();
            }
            PanelHit::RemoteTestPush => {
                self.remote.hub().send_test_push();
            }
            PanelHit::RemoteRetryServe => {
                self.remote.retry_tailscale();
                self.panel_dirty = true;
                self.redraw();
            }
            PanelHit::RemoteEnableServe => {
                if let Some(url) = self.remote.status().enable_url {
                    self.open_target(&url);
                    self.remote.start_enable_poll();
                    self.panel_dirty = true;
                    self.redraw();
                }
            }
            PanelHit::RemoteOpenInstall => {
                self.open_target(remote::tailscale::INSTALL_URL);
            }
            PanelHit::RemoteCopyOperator => {
                self.clipboard.set(remote::tailscale::OPERATOR_CMD, false);
                self.mobile_copied_until = Some(Instant::now() + Duration::from_secs(2));
                self.panel_dirty = true;
                self.redraw();
            }
            PanelHit::RemoteAuthorizeOperator => {
                self.remote.authorize_operator();
                self.panel_dirty = true;
                self.redraw();
            }
            PanelHit::RemoteSkipHttps => {
                self.remote.skip_https();
                self.panel_dirty = true;
                self.bar_dirty = true;
                self.redraw();
            }
            PanelHit::RemoteStart => {
                if !self.ui.remote {
                    self.ui.remote = true;
                    self.ui.save();
                }
                if let Err(err) = self.remote.start(self.ui.remote_port) {
                    tracing::warn!(%err, "failed to start Mobile PWA server");
                    self.ui.remote = false;
                    self.ui.save();
                } else {
                    self.available_agents = limits::installed_agents();
                    self.sync_remote_state();
                }
                self.panel_dirty = true;
                self.bar_dirty = true;
                self.redraw();
            }
            PanelHit::RemoteStop => {
                self.ui.remote = false;
                self.remote.stop();
                self.ui.save();
                self.panel_dirty = true;
                self.bar_dirty = true;
                self.redraw();
            }
            PanelHit::Style(index) => self.apply_style(index),
            PanelHit::GlassLook => {
                self.settings_section = settings::SettingsSection::GlassLook;
                self.glass_scroll = 0;
                self.panel_dirty = true;
                self.redraw();
            }
            PanelHit::GlassBack => {
                self.settings_section = settings::SettingsSection::Appearance;
                self.panel_dirty = true;
                self.redraw();
            }
            PanelHit::GlassNudge(control, dir) => self.nudge_glass(control, i32::from(dir)),
            PanelHit::GlassScroll(delta) => self.scroll_glass(delta),
            PanelHit::Keys => {
                self.settings_section = settings::SettingsSection::Keymap;
                self.keys_scroll = 0;
                self.panel_dirty = true;
                self.redraw();
            }
            PanelHit::KeysBack => {
                self.settings_section = settings::SettingsSection::Appearance;
                self.panel_dirty = true;
                self.redraw();
            }
            PanelHit::KeysScroll(delta) => self.scroll_keys(delta),
            PanelHit::KeymapEdit(action) => {
                if self.keymap_capture == Some(action) {
                    self.keymap_capture = None;
                    self.keymap_notice = None;
                } else {
                    self.keymap_capture = Some(action);
                    self.keymap_notice = None;
                }
                self.panel_dirty = true;
                self.redraw();
            }
            PanelHit::KeymapReset(action) => {
                self.ui.keymap.reset(action);
                self.ui.save();
                if self.keymap_capture == Some(action) {
                    self.keymap_capture = None;
                }
                self.keymap_notice = Some(format!("Reset {} to default", action.label()));
                self.panel_dirty = true;
                self.main_menu_dirty = true;
                self.redraw();
            }
            PanelHit::KeymapResetAll => {
                self.ui.keymap.reset_all();
                self.ui.save();
                self.keymap_capture = None;
                self.keymap_notice = Some("Restored default keymap".to_string());
                self.panel_dirty = true;
                self.main_menu_dirty = true;
                self.redraw();
            }
            PanelHit::GlassReset => {
                let bars = (self.ui.glass_tune.bar, self.ui.glass_tune.bar_pad);
                self.ui.glass_tune = settings::GlassTune::default();
                self.apply_glass_tune((self.ui.glass_tune.bar, self.ui.glass_tune.bar_pad) != bars);
            }
        }
    }

    fn nudge_glass(&mut self, control: settings::GlassControl, dir: i32) {
        let light = is_light(self.theme());
        let bars = (self.ui.glass_tune.bar, self.ui.glass_tune.bar_pad);
        self.ui.glass_tune.nudge(control, dir, light);
        self.apply_glass_tune((self.ui.glass_tune.bar, self.ui.glass_tune.bar_pad) != bars);
    }

    fn apply_glass_tune(&mut self, relayout: bool) {
        if self.ui.glass {
            if let Some(gpu) = &mut self.gpu {
                gpu.set_glass(Some(self.ui.glass_tune.opacity));
            }
            if relayout {
                self.fit();
                for tab in &self.tabs {
                    tab.session.update(|term| term.damage_all());
                }
            }
            self.bar_dirty = true;
        }
        self.panel_dirty = true;
        self.ui.save();
        self.glass_stamp = settings::config_stamp();
        self.redraw();
    }

    fn scroll_glass(&mut self, delta: i16) {
        let max = settings::glass_scroll_max(self.grid_rows);
        let next = (i32::from(self.glass_scroll) + i32::from(delta)).clamp(0, i32::from(max)) as u16;
        if next == self.glass_scroll {
            return;
        }
        self.glass_scroll = next;
        self.panel_dirty = true;
        self.redraw();
    }

    fn scroll_keys(&mut self, delta: i16) {
        let max = settings::keys_scroll_max(self.grid_rows);
        let next = (i32::from(self.keys_scroll) + i32::from(delta)).clamp(0, i32::from(max)) as u16;
        if next == self.keys_scroll {
            return;
        }
        self.keys_scroll = next;
        self.panel_dirty = true;
        self.redraw();
    }

    fn wheel_on_panel(&self) -> bool {
        let Some((x, y)) = self.cursor else { return false };
        let Some((col, row)) = self.cell_at(x, y) else { return false };
        self.panel.as_ref().is_some_and(|panel| panel.contains(col, row))
    }

    fn on_key(&mut self, event: &winit::event::KeyEvent) {
        if self.tabs.is_empty() {
            return;
        }
        // Dedicated push-to-talk + hands-free voice shortcut (Copilot / F23 or Right Ctrl).
        if let Some(ptt_key) = voice_ptt_key(event) {
            if event.repeat {
                return;
            }
            let active = self.active.min(self.tabs.len() - 1);
            match event.state {
                ElementState::Pressed => {
                    if self.ui.open || self.limits_open || self.confirm_close || self.tab_edit.is_some() {
                        return;
                    }
                    self.pending_voice_submit = None;
                    let tab_id = self.tabs[active].id;
                    if self.voice.as_ref().is_some_and(|v| v.tab_id == tab_id) {
                        self.stop_voice_with_submit(false, true);
                        return;
                    }
                    match ptt_key {
                        VoicePttKey::Copilot => {
                            let chord = (self.mods.super_key(), self.mods.shift_key());
                            tracing::debug!(super_held = chord.0, shift_held = chord.1, "voice ptt press (copilot)");
                            self.start_voice(true, chord);
                        }
                        VoicePttKey::RightCtrl => {
                            if voice::supports_native_voice(self.tabs[active].agent) {
                                tracing::debug!("voice ptt arm (right_ctrl)");
                                self.voice_ptt_arm = Some((
                                    VoicePttKey::RightCtrl,
                                    Instant::now() + voice::RIGHT_CTRL_ARM_DELAY,
                                ));
                            }
                        }
                    }
                }
                ElementState::Released => {
                    if self.voice_ptt_arm.is_some_and(|(k, _)| k == ptt_key) {
                        self.voice_ptt_arm = None;
                        return;
                    }
                    self.finish_ptt_release("key_release");
                }
            }
            return;
        }
        if event.state == ElementState::Released {
            // Laptop Copilot keys (`Super+Shift+F23`) may drop a chord modifier instead of sending `F23 Released`.
            let chord_released = self.voice.as_ref().is_some_and(|v| {
                v.ptt_holding
                    && ((v.ptt_chord_mods.0
                        && matches!(event.physical_key, PhysicalKey::Code(KeyCode::SuperLeft | KeyCode::SuperRight)))
                        || (v.ptt_chord_mods.1
                            && matches!(event.physical_key, PhysicalKey::Code(KeyCode::ShiftLeft | KeyCode::ShiftRight))))
            });
            if chord_released {
                self.finish_ptt_release("chord_key_release");
            }
            return;
        }
        // Any non-PTT key press cancels Right-Ctrl arming, and non-modifier keys cancel auto-submit.
        self.voice_ptt_arm = None;
        if self.pending_voice_submit.is_some() && !is_pure_modifier(event) {
            tracing::debug!(key = ?event.physical_key, "voice auto-submit cancelled by key");
            self.clear_pending_voice_submit();
            if !self.mods.control_key()
                && !self.mods.alt_key()
                && matches!(event.logical_key, Key::Named(NamedKey::Escape))
            {
                return;
            }
        }
        if self.tab_edit.is_some() {
            self.on_label_key(event);
            return;
        }
        if self.search.is_some() {
            self.on_search_key(event);
            return;
        }
        self.pending_link = None;
        if self.confirm_close {
            match event.logical_key {
                Key::Named(winit::keyboard::NamedKey::Escape) => self.cancel_close(),
                Key::Named(winit::keyboard::NamedKey::Enter) => self.exit_confirmed = true,
                _ => {}
            }
            return;
        }
        if self.main_menu.is_some() {
            if self.ui.keymap.matches(KeyAction::MainMenu, event, self.mods) {
                self.close_main_menu();
                return;
            }
            match event.logical_key.as_ref() {
                Key::Named(NamedKey::Escape) => self.close_main_menu(),
                Key::Named(NamedKey::ArrowLeft) | Key::Character("h") => {
                    if let Some(cat) = self.main_menu.as_ref().map(|m| m.category.prev()) {
                        self.open_main_menu(cat);
                    }
                }
                Key::Named(NamedKey::ArrowRight) | Key::Character("l") => {
                    if let Some(cat) = self.main_menu.as_ref().map(|m| m.category.next()) {
                        self.open_main_menu(cat);
                    }
                }
                Key::Named(NamedKey::ArrowUp) | Key::Character("k") => {
                    if let Some(state) = &mut self.main_menu {
                        state.step_selection(-1);
                        self.main_menu_dirty = true;
                        self.redraw();
                    }
                }
                Key::Named(NamedKey::ArrowDown) | Key::Character("j") => {
                    if let Some(state) = &mut self.main_menu {
                        state.step_selection(1);
                        self.main_menu_dirty = true;
                        self.redraw();
                    }
                }
                Key::Named(NamedKey::Enter) | Key::Named(NamedKey::Space) => {
                    let act = self.main_menu.as_ref().and_then(MainMenuState::selected_action);
                    if let Some(action) = act {
                        self.execute_main_menu(action);
                    }
                }
                _ => {}
            }
            return;
        }
        if self.tab_menu.is_some() {
            match event.logical_key.as_ref() {
                Key::Named(NamedKey::Escape) => self.close_tab_menu(),
                Key::Named(NamedKey::ArrowUp) | Key::Character("k") => {
                    if let Some(state) = &mut self.tab_menu {
                        state.step_selection(-1);
                        self.tab_menu_dirty = true;
                        self.redraw();
                    }
                }
                Key::Named(NamedKey::ArrowDown) | Key::Character("j") => {
                    if let Some(state) = &mut self.tab_menu {
                        state.step_selection(1);
                        self.tab_menu_dirty = true;
                        self.redraw();
                    }
                }
                Key::Named(NamedKey::Enter) => {
                    let act = self.tab_menu.as_ref().and_then(TabMenuState::selected_action);
                    if let Some(action) = act {
                        self.execute_tab_menu(action);
                    }
                }
                _ => {}
            }
            return;
        }
        if self.open_with.is_some() {
            match event.logical_key.as_ref() {
                Key::Named(NamedKey::Escape) => self.close_open_with(),
                Key::Named(NamedKey::ArrowUp) | Key::Character("k") => {
                    if let Some(state) = &mut self.open_with {
                        state.step_selection(-1);
                        self.open_with_dirty = true;
                        self.redraw();
                    }
                }
                Key::Named(NamedKey::ArrowDown) | Key::Character("j") => {
                    if let Some(state) = &mut self.open_with {
                        state.step_selection(1);
                        self.open_with_dirty = true;
                        self.redraw();
                    }
                }
                Key::Character("d") | Key::Character("D") => {
                    self.execute_open_with(MenuAction::ToggleDefault);
                }
                Key::Named(NamedKey::Space) => {
                    let act = self
                        .open_with
                        .as_ref()
                        .and_then(|s| s.selected.and_then(|i| s.action_at(i)));
                    if act == Some(MenuAction::ToggleDefault) {
                        self.execute_open_with(MenuAction::ToggleDefault);
                    }
                }
                Key::Named(NamedKey::Enter) => {
                    let act = self
                        .open_with
                        .as_ref()
                        .and_then(|s| s.selected.and_then(|i| s.action_at(i)));
                    if let Some(action) = act {
                        self.execute_open_with(action);
                    }
                }
                _ => {}
            }
            return;
        }
        if self.limits_open {
            match event.logical_key.as_ref() {
                Key::Named(NamedKey::Escape) => {
                    self.close_limits();
                    return;
                }
                Key::Character("r") | Key::Character("R") => {
                    self.refresh_limits(true);
                    self.redraw();
                    return;
                }
                _ => {}
            }
        }
        if self.ui.open
            && self.settings_section == settings::SettingsSection::Keymap
            && let Some(action) = self.keymap_capture
        {
            self.on_keymap_capture_key(action, event);
            return;
        }
        if self.ui.open && matches!(event.logical_key, Key::Named(winit::keyboard::NamedKey::Escape)) {
            self.close_settings();
            return;
        }
        let active = self.active.min(self.tabs.len() - 1);
        // Handle Esc/Enter for active voice recording before locking `Term` for input encoding.
        if self.voice.as_ref().is_some_and(|v| v.tab_id == self.tabs[active].id) {
            if !self.mods.control_key()
                && !self.mods.alt_key()
                && matches!(event.logical_key, Key::Named(NamedKey::Escape))
            {
                self.stop_voice(true);
                return;
            }
            if !self.mods.control_key()
                && !self.mods.shift_key()
                && !self.mods.alt_key()
                && matches!(event.logical_key, Key::Named(NamedKey::Enter))
            {
                self.stop_voice_with_submit(false, true);
                return;
            }
        }
        if self.selection.is_some() && matches!(event.logical_key, Key::Named(winit::keyboard::NamedKey::Escape)) {
            self.clear_selection();
            return;
        }
        if let Some(key_action) = self.ui.keymap.match_event(event, self.mods) {
            if event.repeat && !matches!(key_action, KeyAction::ScrollUp | KeyAction::ScrollDown) {
                return;
            }
            self.execute_key_action(key_action, active);
            return;
        }
        let active = self.active.min(self.tabs.len() - 1);
        let (app_cursor, _, rows) = self.key_mode(active);
        let action = input::encode_pty(event, self.mods, &self.ui.keymap, app_cursor, rows);
        if event.repeat && !matches!(action, Some(Input::Bytes(_)) | Some(Input::Scroll(_)) | None) {
            return;
        }
        match action {
            Some(Input::Bytes(bytes)) => {
                self.clear_selection();
                if self.scrolled_up {
                    self.scroll_to_bottom();
                }
                self.tabs[active].user_touched = true;
                if self.tabs[active].activity.on_input(Instant::now()) {
                    self.bar_dirty = true;
                }
                if let Err(err) = self.tabs[active].session.pty.write_all(&bytes) {
                    tracing::warn!(%err, "pty write");
                }
            }
            Some(Input::Copy) => self.copy_selection(),
            Some(Input::Paste) => self.paste(false),
            Some(Input::Find) => self.open_search(),
            Some(Input::ScrollBottom) => self.scroll_to_bottom(),
            Some(Input::Voice) => self.toggle_voice(),
            Some(Input::Scroll(delta)) => {
                let top = self.tabs[active].session.update(|term| {
                    term.scroll_view(delta);
                    term.view_top()
                });
                self.view_top = top;
                if self.selecting {
                    if let Some((x, y)) = self.cursor {
                        self.extend_selection(x, y);
                    }
                } else if self.selection.is_some() {
                    self.selection_dirty = true;
                }
                self.redraw();
            }
            Some(Input::NewTab) => {
                if let Err(err) = self.open_tab() {
                    tracing::warn!(%err, "tab did not open");
                }
            }
            Some(Input::ReopenTab) => self.reopen_closed_tab(),
            Some(Input::CloseTab) => self.close_tab(active),
            Some(Input::NextTab) => {
                let next = (active + 1) % self.tabs.len();
                self.focus_tab(next);
            }
            Some(Input::PrevTab) => {
                let next = if active == 0 { self.tabs.len() - 1 } else { active - 1 };
                self.focus_tab(next);
            }
            Some(Input::GotoTab(index)) => self.focus_tab(index),
            Some(Input::RenameTab) => self.start_label_edit(active),
            None => {}
        }
    }

    fn on_keymap_capture_key(&mut self, action: KeyAction, event: &winit::event::KeyEvent) {
        if event.repeat || is_pure_modifier(event) {
            return;
        }
        let no_mods = !self.mods.control_key()
            && !self.mods.alt_key()
            && !self.mods.shift_key()
            && !self.mods.super_key();
        if no_mods && matches!(event.logical_key, Key::Named(NamedKey::Escape)) {
            self.keymap_capture = None;
            self.keymap_notice = None;
            self.panel_dirty = true;
            self.redraw();
            return;
        }
        if no_mods && matches!(event.logical_key, Key::Named(NamedKey::Backspace | NamedKey::Delete)) {
            self.ui.keymap.set(action, None);
            self.ui.save();
            self.keymap_capture = None;
            self.keymap_notice = Some(format!("Cleared {}", action.label()));
            self.panel_dirty = true;
            self.main_menu_dirty = true;
            self.redraw();
            return;
        }
        if let Some(chord) = KeyChord::from_event(event, self.mods)
            && chord.is_bindable()
        {
            let displaced = self.ui.keymap.bind(action, chord);
            self.ui.save();
            self.keymap_capture = None;
            self.keymap_notice = Some(match displaced {
                Some(old) => format!("Bound {} (cleared {})", chord.keycap_display(), old.label()),
                None => format!("Bound {} to {}", chord.keycap_display(), action.label()),
            });
            self.panel_dirty = true;
            self.main_menu_dirty = true;
            self.redraw();
        } else {
            self.keymap_notice = Some("Use Ctrl, Alt, Super, Shift+Nav, or F1–F12".to_string());
            self.panel_dirty = true;
            self.redraw();
        }
    }

    fn execute_key_action(&mut self, action: KeyAction, active: usize) {
        match action {
            KeyAction::NewTab => {
                if let Err(err) = self.open_tab() {
                    tracing::warn!(%err, "tab did not open");
                }
            }
            KeyAction::ReopenTab => self.reopen_closed_tab(),
            KeyAction::CloseTab => self.close_tab(active),
            KeyAction::RenameTab => self.start_label_edit(active),
            KeyAction::NextTab => {
                let next = (active + 1) % self.tabs.len();
                self.focus_tab(next);
            }
            KeyAction::PrevTab => {
                let next = if active == 0 { self.tabs.len() - 1 } else { active - 1 };
                self.focus_tab(next);
            }
            KeyAction::Copy => self.copy_selection(),
            KeyAction::Paste => self.paste(false),
            KeyAction::Find => self.open_search(),
            KeyAction::ScrollUp | KeyAction::ScrollDown => {
                let (_, _, rows) = self.key_mode(active);
                let page = ((rows.max(1) / 2) as isize).max(1);
                let delta = if action == KeyAction::ScrollUp { page } else { -page };
                let top = self.tabs[active].session.update(|term| {
                    term.scroll_view(delta);
                    term.view_top()
                });
                self.view_top = top;
                if self.selecting {
                    if let Some((x, y)) = self.cursor {
                        self.extend_selection(x, y);
                    }
                } else if self.selection.is_some() {
                    self.selection_dirty = true;
                }
                self.redraw();
            }
            KeyAction::ScrollBottom => self.scroll_to_bottom(),
            KeyAction::Settings => self.toggle_settings(),
            KeyAction::Limits => self.toggle_limits(),
            KeyAction::Mobile => self.toggle_mobile(),
            KeyAction::MainMenu => {
                if self.main_menu.is_some() {
                    self.close_main_menu();
                } else {
                    self.open_main_menu(MenuCategory::File);
                }
            }
        }
    }

    fn on_wheel(&mut self, delta: MouseScrollDelta) {
        if self.tabs.is_empty() {
            return;
        }
        let active = self.active.min(self.tabs.len() - 1);
        let cell_h = self.face.cell_h().max(1) as f32;
        let raw = match delta {
            MouseScrollDelta::LineDelta(_, y) => y * 3.0,
            MouseScrollDelta::PixelDelta(pos) => pos.y as f32 / cell_h,
        };
        self.wheel_frac += raw;
        let steps = self.wheel_frac.trunc() as isize;
        if steps == 0 {
            return;
        }
        self.wheel_frac -= steps as f32;
        if !self.selecting && self.ui.open && self.wheel_on_panel() {
            let delta = -(steps.clamp(-32, 32) as i16);
            if self.settings_section == settings::SettingsSection::Keymap {
                self.scroll_keys(delta);
                return;
            }
            if self.settings_section == settings::SettingsSection::GlassLook {
                self.scroll_glass(delta);
                return;
            }
        }
        let (col, row, pixel) = self.autoscroll_pointer();
        // Shift keeps the wheel on this tab's history even when the program grabbed the mouse.
        let follow = if self.mods.shift_key() {
            let top = self.tabs[active].session.update(|term| {
                let before = term.view_top();
                term.scroll_view(steps);
                (term.view_top() != before).then(|| term.view_top())
            });
            Follow::History(top)
        } else if self.selecting {
            self.tabs[active].session.follow_selection(steps, col, row, pixel)
        } else {
            self.tabs[active].session.wheel(steps, col, row, pixel)
        };
        match follow {
            Follow::Program(bytes) => {
                if let Err(err) = self.tabs[active].session.pty.write_all(&bytes) {
                    tracing::warn!(%err, "pty write");
                }
            }
            Follow::History(Some(top)) => {
                self.view_top = top;
                if self.selecting {
                    if let Some((x, y)) = self.cursor {
                        self.extend_selection(x, y);
                    }
                } else if self.selection.is_some() {
                    self.selection_dirty = true;
                }
                self.redraw();
            }
            Follow::History(None) => {}
        }
    }

    fn scrollbar(&self, window: &Window, size: PhysicalSize<u32>) -> Scrollbar {
        Scrollbar::new(size, self.chrome_height(), self.tab_bar_height(), window.scale_factor(), window.is_maximized())
    }

    fn try_scroll_drag(&mut self) -> bool {
        if self.ui.open || self.limits_open || self.tabs.is_empty() {
            return false;
        }
        let (Some((x, y)), Some(window)) = (self.cursor, &self.window) else {
            return false;
        };
        let Some(fraction) = self.scrollbar(window, window.inner_size()).hit(x, y) else {
            return false;
        };
        let active = self.active.min(self.tabs.len() - 1);
        let moved = self.tabs[active].session.update(|term| {
            let height = term.scroll_metrics().1;
            if height <= 0.0 || height >= 1.0 {
                return None;
            }
            term.scroll_to(fraction);
            Some(term.view_top())
        });
        let Some(top) = moved else {
            return false;
        };
        self.view_top = top;
        if self.selection.is_some() {
            self.selection_dirty = true;
        }
        self.scroll_drag = true;
        self.redraw();
        true
    }

    fn on_bar_press(&mut self) -> bool {
        if self.tabs.is_empty() {
            return false;
        }
        let Some((x, y)) = self.cursor else {
            return false;
        };
        if !self.is_bar_y(y) {
            return false;
        }
        let col = strip_col(x, self.face.cell_w(), self.bar.cells.len());
        let Some(hit) = tabs::hit(&self.bar, col) else {
            return false;
        };
        let BarHit::Select(index) = hit else {
            self.last_tab_click = None;
            return false;
        };
        if self.note_tab_click(index) {
            self.focus_tab(index);
            self.start_label_edit(index);
            return true;
        }
        if self.ui.open || self.limits_open {
            return false;
        }
        self.tooltip_shown = false;
        self.tooltip_at = None;
        self.focus_tab(index);
        if self.tabs.len() > 1 {
            self.tab_drag = Some(TabDrag { index, origin_x: x, armed: false });
        }
        true
    }

    fn note_tab_click(&mut self, index: usize) -> bool {
        let now = Instant::now();
        let double = self.last_tab_click.is_some_and(|(at, previous)| {
            previous == index && now.saturating_duration_since(at) < self.desktop.double_click_time
        });
        if double {
            self.last_tab_click = None;
        } else {
            self.last_tab_click = Some((now, index));
        }
        double
    }

    fn start_label_edit(&mut self, index: usize) {
        self.close_limits();
        let Some(tab) = self.tabs.get(index) else { return };
        let text = visible_title(tab);
        self.tab_drag = None;
        self.tab_edit = Some(TabLabelEdit { index, draft: tabs::LabelDraft::new(text) });
        self.confirm_dirty = true;
        self.poke_label_cursor();
    }

    fn hovering_label_edit(&self, x: f64, y: f64) -> bool {
        let Some(edit) = &self.tab_edit else { return false };
        if !self.is_bar_y(y) {
            return false;
        }
        let col = strip_col(x, self.face.cell_w(), self.bar.cells.len());
        matches!(tabs::hit(&self.bar, col), Some(BarHit::Select(index)) if index == edit.index)
    }

    fn rename_click(&mut self) -> bool {
        let Some((x, y)) = self.cursor else { return false };
        let geometry = self.close_dialog.as_ref().map(|dialog| {
            (dialog.field, dialog.origin_col, dialog.origin_row, dialog.cols, dialog.rows)
        });
        let Some((field, origin_col, origin_row, cols, rows)) = geometry else { return false };
        if self.is_title_y(y) || self.is_bar_y(y) {
            return false;
        }
        let Some((col, row)) = self.cell_at(x, y) else { return false };
        let Some(local_col) = col.checked_sub(origin_col) else { return false };
        let Some(local_row) = row.checked_sub(origin_row) else { return false };
        if local_col >= cols || local_row >= rows {
            return false;
        }
        if let Some((field_col, field_row, field_cols)) = field {
            if local_row == field_row && (field_col..field_col + field_cols).contains(&local_col) {
                let offset = usize::from(local_col - field_col);
                let width = usize::from(field_cols);
                if let Some(edit) = &mut self.tab_edit {
                    edit.draft.click(width, offset);
                }
                self.poke_label_cursor();
            }
        }
        true
    }

    fn place_label_cursor(&mut self) -> bool {
        let Some(edit) = &self.tab_edit else { return false };
        let index = edit.index;
        let Some((x, y)) = self.cursor else { return false };
        if !self.is_bar_y(y) {
            return false;
        }
        let col = strip_col(x, self.face.cell_w(), self.bar.cells.len());
        if !matches!(tabs::hit(&self.bar, col), Some(BarHit::Select(hit)) if hit == index) {
            return false;
        }
        let Some(span) = self.bar.spans.get(index) else { return false };
        let width = usize::from(span.label_cols);
        let offset = usize::from(col.saturating_sub(span.label_at)).min(width);
        if let Some(edit) = &mut self.tab_edit {
            edit.draft.click(width, offset);
        }
        self.poke_label_cursor();
        true
    }

    fn on_label_key(&mut self, event: &winit::event::KeyEvent) {
        let ctrl = self.mods.control_key();
        let word = ctrl || self.mods.alt_key();
        match &event.logical_key {
            Key::Named(NamedKey::Escape) => {
                self.cancel_label_edit();
                return;
            }
            Key::Named(NamedKey::Enter) => {
                self.commit_label_edit();
                return;
            }
            Key::Named(NamedKey::Backspace) => self.edit_draft(|draft| draft.backspace(word)),
            Key::Named(NamedKey::Delete) => self.edit_draft(|draft| draft.delete_forward(word)),
            Key::Named(NamedKey::ArrowLeft) => self.edit_draft(|draft| draft.left(word)),
            Key::Named(NamedKey::ArrowRight) => self.edit_draft(|draft| draft.right(word)),
            Key::Named(NamedKey::Home) => self.edit_draft(tabs::LabelDraft::home),
            Key::Named(NamedKey::End) => self.edit_draft(tabs::LabelDraft::end),
            _ if self.mods.super_key() => return,
            _ if label_paste(event, self.mods) => {
                self.paste_label();
                return;
            }
            _ if ctrl => return,
            _ => {
                let Some(text) = event.text.as_deref() else { return };
                let text = text.to_string();
                self.edit_draft(|draft| draft.insert(&text));
            }
        }
        self.poke_label_cursor();
    }

    fn edit_draft(&mut self, edit: impl FnOnce(&mut tabs::LabelDraft)) {
        if let Some(label) = &mut self.tab_edit {
            edit(&mut label.draft);
        }
    }

    fn paste_label(&mut self) {
        let Some(text) = self.clipboard.get(false) else { return };
        self.edit_draft(|draft| draft.insert(&text));
        self.poke_label_cursor();
    }

    fn commit_label_edit(&mut self) {
        let Some(edit) = self.tab_edit.take() else { return };
        if let Some(tab) = self.tabs.get_mut(edit.index) {
            tab.label = tabs::committed_label(&edit.draft.text, tab_subject(tab));
            tab.user_touched = true;
        }
        self.mark_session_dirty();
        self.finish_label_edit();
    }

    fn cancel_label_edit(&mut self) {
        if self.tab_edit.take().is_some() {
            self.finish_label_edit();
        }
    }

    fn finish_label_edit(&mut self) {
        self.label_blink_at = None;
        self.confirm_dirty = true;
        if self.hover_icon == CursorIcon::Text {
            self.hover_icon = CursorIcon::Default;
            if let Some(window) = &self.window {
                window.set_cursor(CursorIcon::Default);
            }
        }
        self.bar_dirty = true;
        self.sync_window_title();
        self.redraw();
    }

    fn poke_label_cursor(&mut self) {
        self.label_blink_on = true;
        self.label_blink_at = Some(Instant::now() + LABEL_BLINK);
        self.bar_dirty = true;
        self.redraw();
    }

    fn sync_window_title(&mut self) {
        let Some(tab) = self.tabs.get(self.active) else { return };
        let Some(window) = &self.window else { return };
        window.set_title(tab.label.as_deref().unwrap_or_else(|| tab_subject(tab)));
        #[cfg(target_os = "macos")]
        self.refresh_macos_caption();
    }

    #[cfg(target_os = "macos")]
    fn refresh_macos_caption(&mut self) {
        let Some(tab) = self.tabs.get(self.active) else { return };
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let caption = crate::macos::terminal_caption(
            &self.shell_cwd(self.active), home.as_deref(), tab.agent, tab.label.as_deref(), tab_subject(tab),
        );
        if self.macos_caption != caption {
            self.macos_caption = caption;
            self.bar_dirty = true;
            self.redraw();
        }
    }

    fn drag_tab(&mut self, x: f64) {
        let Some(mut drag) = self.tab_drag else {
            return;
        };
        if !drag.armed {
            let scale = self.window.as_ref().map(|window| window.scale_factor()).unwrap_or(1.0);
            let slop = (8.0 * scale).clamp(6.0, 24.0);
            if (x - drag.origin_x).abs() < slop {
                return;
            }
            drag.armed = true;
            self.tab_drag = Some(drag);
            self.hover_icon = CursorIcon::Grabbing;
            if let Some(window) = &self.window {
                window.set_cursor(CursorIcon::Grabbing);
            }
        }
        let Some(target) = self.tab_drop_index(x) else {
            return;
        };
        if target != drag.index {
            self.move_tab(drag.index, target);
        }
    }

    fn retarget_label_edit(&mut self, from: usize, to: usize) {
        let Some(edit) = &mut self.tab_edit else { return };
        let index = edit.index;
        edit.index = if index == from {
            to
        } else if from < index && index <= to {
            index - 1
        } else if to <= index && index < from {
            index + 1
        } else {
            index
        };
    }

    fn tab_drop_index(&self, x: f64) -> Option<usize> {
        let col = strip_col(x, self.face.cell_w(), self.bar.cells.len());
        tabs::drop_index(&self.bar, col)
    }

    fn selected_single_line(&self, active: usize) -> Option<String> {
        let (anchor, focus) = self.selection?;
        if anchor.1 != focus.1 {
            return None;
        }
        let (lo, hi) = ordered(anchor, focus);
        let text = self
            .tabs
            .get(active)?
            .session
            .term
            .try_lock()
            .ok()?
            .selected_text(lo, hi);
        let trimmed = text.trim();
        (!trimmed.is_empty() && !trimmed.contains('\n') && trimmed.chars().count() <= 80)
            .then(|| trimmed.to_owned())
    }

    fn open_search(&mut self) {
        if self.tabs.is_empty() || self.ui.open || self.confirm_close {
            return;
        }
        self.close_main_menu();
        self.close_open_with();
        self.close_tab_menu();
        self.close_limits();
        let active = self.active.min(self.tabs.len() - 1);
        let tab_id = self.tabs[active].id;
        let prefill = self.selected_single_line(active);
        if let Some(search) = &mut self.search
            && search.tab_id == tab_id
        {
            if let Some(text) = prefill
                && text != search.draft.text
            {
                search.draft = tabs::LabelDraft::new(text);
                self.refresh_search(true);
            } else {
                self.search_step(false);
            }
            self.poke_search_cursor();
            return;
        }
        let initial = prefill.unwrap_or_default();
        self.search = Some(SearchState::new(tab_id, initial));
        self.refresh_search(true);
        self.poke_search_cursor();
    }

    fn close_search(&mut self) {
        let Some(search) = self.search.take() else {
            return;
        };
        if let Some(tab) = self.tabs.iter().find(|t| t.id == search.tab_id) {
            tab.session.update(Term::clear_search_highlights);
        }
        self.search_view = None;
        self.search_layout = None;
        self.search_dirty = true;
        if self.tab_edit.is_none() {
            self.label_blink_at = None;
        }
        if matches!(self.hover_icon, CursorIcon::Text | CursorIcon::Pointer) {
            self.hover_icon = CursorIcon::Default;
            if let Some(window) = &self.window {
                window.set_cursor(CursorIcon::Default);
            }
        }
        self.redraw();
    }

    fn refresh_search(&mut self, jump: bool) {
        let Some(mut search) = self.search.take() else {
            return;
        };
        let Some(tab) = self.tabs.iter().find(|t| t.id == search.tab_id) else {
            self.search = Some(search);
            return;
        };
        let query = search.draft.text.clone();
        let case_sensitive = search.case_sensitive;
        let prev_matches = search.matches.clone();
        let prev_active = search.active;
        let (active_match, next_view_top) = tab.session.update(|term| {
            let matches = term.search(&query, case_sensitive);
            let view_bottom = term.view_top() + u64::from(term.rows()).saturating_sub(1);
            let picked = search.apply_matches(matches, view_bottom, !jump);
            term.set_search_highlights(search.matches.clone(), search.active);
            if jump && let Some(m) = picked {
                term.scroll_to_line(m.start.1);
            }
            (picked, term.view_top())
        });
        let changed = search.matches != prev_matches || search.active != prev_active;
        self.search = Some(search);
        if jump && active_match.is_some() {
            self.view_top = next_view_top;
        }
        if jump || changed {
            self.search_dirty = true;
            self.redraw();
        }
    }

    fn search_step(&mut self, forward_down: bool) {
        if self.search.is_none() {
            return;
        }
        self.clear_selection();
        let Some(search) = &mut self.search else {
            return;
        };
        let picked = if forward_down {
            search.step_next()
        } else {
            search.step_prev()
        };
        if let Some(tab) = self.tabs.iter().find(|t| t.id == search.tab_id) {
            let next_view_top = tab.session.update(|term| {
                term.set_search_highlights(search.matches.clone(), search.active);
                if let Some(m) = picked {
                    term.scroll_to_line(m.start.1);
                }
                term.view_top()
            });
            self.view_top = next_view_top;
        }
        self.search_dirty = true;
        self.redraw();
    }

    fn on_search_key(&mut self, event: &winit::event::KeyEvent) {
        let ctrl = self.mods.control_key();
        let alt = self.mods.alt_key();
        let shift = self.mods.shift_key();
        let super_key = self.mods.super_key();
        let word = ctrl || alt;
        let plain = event.key_without_modifiers();

        // Repeat Ctrl+F / Ctrl+Shift+F / Cmd+F steps to the previous (older) match.
        let is_find_again = (ctrl && !alt && !super_key
            && matches!(plain.as_ref(), Key::Character(s) if s.eq_ignore_ascii_case("f")))
            || (cfg!(target_os = "macos")
                && super_key
                && !ctrl
                && !alt
                && !shift
                && matches!(plain.as_ref(), Key::Character(s) if s.eq_ignore_ascii_case("f")));
        if is_find_again {
            self.search_step(false);
            return;
        }
        if alt && !ctrl && !super_key
            && matches!(plain.as_ref(), Key::Character(s) if s.eq_ignore_ascii_case("c"))
        {
            if let Some(search) = &mut self.search {
                search.case_sensitive = !search.case_sensitive;
            }
            self.refresh_search(true);
            return;
        }
        if ctrl && !alt && !shift && matches!(plain.as_ref(), Key::Character(s) if s.eq_ignore_ascii_case("u")) {
            if let Some(search) = &mut self.search {
                search.draft = tabs::LabelDraft::new(String::new());
            }
            self.refresh_search(false);
            self.poke_search_cursor();
            return;
        }
        if label_paste(event, self.mods) {
            if let Some(raw) = self.clipboard.get(false) {
                let first_line = raw.lines().next().unwrap_or("");
                if !first_line.is_empty() {
                    if let Some(search) = &mut self.search {
                        search.draft.insert(first_line);
                    }
                    self.refresh_search(true);
                }
            }
            self.poke_search_cursor();
            return;
        }

        let mut text_changed = false;
        match &event.logical_key {
            Key::Named(NamedKey::Escape) => {
                self.close_search();
                return;
            }
            Key::Named(NamedKey::Enter) | Key::Named(NamedKey::F3) => {
                self.search_step(shift);
                return;
            }
            Key::Named(NamedKey::ArrowUp) => {
                self.search_step(false);
                return;
            }
            Key::Named(NamedKey::ArrowDown) => {
                self.search_step(true);
                return;
            }
            Key::Named(NamedKey::Backspace) => {
                if let Some(search) = &mut self.search {
                    let before = search.draft.text.clone();
                    search.draft.backspace(word);
                    text_changed = search.draft.text != before;
                }
            }
            Key::Named(NamedKey::Delete) => {
                if let Some(search) = &mut self.search {
                    let before = search.draft.text.clone();
                    search.draft.delete_forward(word);
                    text_changed = search.draft.text != before;
                }
            }
            Key::Named(NamedKey::ArrowLeft) => {
                if let Some(search) = &mut self.search {
                    search.draft.left(word);
                }
            }
            Key::Named(NamedKey::ArrowRight) => {
                if let Some(search) = &mut self.search {
                    search.draft.right(word);
                }
            }
            Key::Named(NamedKey::Home) => {
                if let Some(search) = &mut self.search {
                    search.draft.home();
                }
            }
            Key::Named(NamedKey::End) => {
                if let Some(search) = &mut self.search {
                    search.draft.end();
                }
            }
            _ if super_key || ctrl => return,
            _ => {
                let Some(text) = event.text.as_deref() else { return };
                let text = text.to_string();
                if let Some(search) = &mut self.search {
                    let before = search.draft.text.clone();
                    search.draft.insert(&text);
                    text_changed = search.draft.text != before;
                }
            }
        }
        if text_changed {
            self.refresh_search(true);
        }
        self.poke_search_cursor();
    }

    fn poke_search_cursor(&mut self) {
        self.label_blink_on = true;
        self.label_blink_at = Some(Instant::now() + LABEL_BLINK);
        self.search_dirty = true;
        self.redraw();
    }

    fn search_contains(&self, x: f64, y: f64) -> bool {
        let Some((rect, _, _)) = self.search_layout else {
            return false;
        };
        let (px, py) = (x as f32, y as f32);
        px >= rect[0] && px <= rect[0] + rect[2] && py >= rect[1] && py <= rect[1] + rect[3]
    }

    fn search_hit(&self, x: f64, y: f64) -> Option<SearchHit> {
        let (rect, tx, ty) = self.search_layout?;
        let view = self.search_view.as_ref()?;
        let (px, py) = (x as f32, y as f32);
        if px < rect[0] || px > rect[0] + rect[2] || py < rect[1] || py > rect[1] + rect[3] {
            return None;
        }
        let cell_w = self.face.cell_w().max(1) as f32;
        let cell_h = self.face.cell_h().max(1) as f32;
        let local_col = ((px - tx) / cell_w).floor() as i32;
        let local_row = ((py - ty) / cell_h).floor() as i32;
        if local_col < 0
            || local_row < 0
            || local_col >= i32::from(view.cols)
            || local_row >= i32::from(view.rows)
        {
            return None;
        }
        view.hit(local_col as u16, local_row as u16)
    }

    fn move_tab(&mut self, from: usize, to: usize) {
        if from == to || from >= self.tabs.len() || to >= self.tabs.len() {
            return;
        }
        let tab = self.tabs.remove(from);
        self.tabs.insert(to, tab);
        self.active = to;
        if let Some(drag) = &mut self.tab_drag {
            drag.index = to;
        }
        self.retarget_label_edit(from, to);
        self.last_tab_click = None;
        for (index, tab) in self.tabs.iter().enumerate() {
            tab.session.visible.store(index == to, Ordering::Relaxed);
        }
        self.mark_session_dirty();
        self.bar_dirty = true;
        self.redraw();
    }

    fn drag_scroll(&mut self, y: f64) {
        let Some(window) = &self.window else {
            return;
        };
        let Some(fraction) = self.scrollbar(window, window.inner_size()).fraction(y) else {
            return;
        };
        if self.tabs.is_empty() {
            return;
        }
        let active = self.active.min(self.tabs.len() - 1);
        let top = self.tabs[active].session.update(|term| {
            term.scroll_to(fraction);
            term.view_top()
        });
        self.view_top = top;
        if self.selection.is_some() {
            self.selection_dirty = true;
        }
        self.redraw();
    }

    fn report_focus(&mut self, focused: bool) {
        if self.tabs.is_empty() {
            return;
        }
        let active = self.active.min(self.tabs.len() - 1);
        let tracking = self.tabs[active]
            .session
            .term
            .try_lock()
            .is_ok_and(|term| term.focus_tracking());
        if !tracking {
            return;
        }
        let bytes: &[u8] = if focused { b"\x1b[I" } else { b"\x1b[O" };
        let _ = self.tabs[active].session.pty.write_all(bytes);
    }

    /// Cursor-key mode without waiting on the parser. Image decode must not delay a key.
    fn key_mode(&mut self, active: usize) -> (bool, bool, u16) {
        let fresh = self.tabs[active].session.term.try_lock().ok().map(|term| {
            (
                term.app_cursor(),
                term.alt_screen(),
                term.rows(),
                term.bracketed_paste(),
            )
        });
        if let Some((app_cursor, alt, rows, bracketed)) = fresh {
            self.key_app_cursor = app_cursor;
            self.key_alt = alt;
            self.key_bracketed = bracketed;
            (app_cursor, alt, rows)
        } else {
            (self.key_app_cursor, self.key_alt, self.grid_rows)
        }
    }

    fn link_at(&self, x: f64, y: f64) -> Option<String> {
        if self.tabs.is_empty() || self.is_title_y(y) || self.is_bar_y(y) {
            return None;
        }
        let (col, row) = self.cell_at(x, y)?;
        let active = self.active.min(self.tabs.len() - 1);
        let raw = {
            let Ok(mut term) = self.tabs[active].session.term.try_lock() else {
                return None;
            };
            term.link_at(row, col)?
        };
        openable(&raw, &self.shell_cwd(active))
    }

    fn shell_cwd(&self, active: usize) -> PathBuf {
        let pid = self.tabs[active].session.pty.shell_pid();
        #[cfg(target_os = "linux")]
        let cwd = std::fs::read_link(format!("/proc/{pid}/cwd")).ok();
        #[cfg(target_os = "macos")]
        let cwd = crate::macos::process_cwd(pid);
        cwd.or_else(|| self.ui.cwd.clone())
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."))
    }

    fn cell_at(&self, x: f64, y: f64) -> Option<(u16, u16)> {
        let cell_w = self.face.cell_w().max(1) as f64;
        let cell_h = self.face.cell_h().max(1) as f64;
        let col = ((x - f64::from(self.grid_left)) / cell_w).floor();
        let row = ((y - f64::from(self.grid_top())) / cell_h).floor();
        if col < 0.0 || row < 0.0 {
            return None;
        }
        let col = col as u16;
        let row = row as u16;
        if col >= self.grid_cols || row >= self.grid_rows {
            return None;
        }
        Some((col, row))
    }

    /// The selection in the frame's cells, as a half-open range of row-major indices.
    fn selection_span(&self) -> (u32, u32) {
        let Some((anchor, focus)) = self.selection else {
            return (0, 0);
        };
        let (lo, hi) = ordered(anchor, focus);
        let cols = u64::from(self.grid_cols.max(1));
        let rows = u64::from(self.grid_rows.max(1));
        let top = self.view_top;
        if hi.1 < top || lo.1 >= top + rows {
            return (0, 0);
        }
        let last_col = u64::from(self.grid_cols.saturating_sub(1));
        let start = if lo.1 < top { 0 } else { (lo.1 - top) * cols + u64::from(lo.0).min(last_col) };
        let end = if hi.1 >= top + rows {
            rows * cols
        } else {
            (hi.1 - top) * cols + u64::from(hi.0).min(last_col) + 1
        };
        (start as u32, end as u32)
    }

    /// The cell under the pointer, held to the grid's edge when the pointer is past it.
    fn clamped_cell(&self, x: f64, y: f64) -> (u16, u16) {
        let cell_w = self.face.cell_w().max(1) as f64;
        let cell_h = self.face.cell_h().max(1) as f64;
        let col = ((x - f64::from(self.grid_left)) / cell_w).floor();
        let row = ((y - f64::from(self.grid_top())) / cell_h).floor();
        let col = col.clamp(0.0, f64::from(self.grid_cols.saturating_sub(1))) as u16;
        let row = row.clamp(0.0, f64::from(self.grid_rows.saturating_sub(1))) as u16;
        (col, row)
    }

    fn point(&self, cell: (u16, u16)) -> Point {
        (cell.0, self.view_top + u64::from(cell.1))
    }

    /// Lines to scroll while a selection is dragged to or past the grid edges. Positive reveals
    /// older lines. The farther the pointer is from the edge, the faster the view moves.
    fn autoscroll_lines(&self) -> isize {
        let Some((_, y)) = self.cursor.filter(|_| self.selecting) else {
            return 0;
        };
        let cell_h = f64::from(self.face.cell_h().max(1));
        let top = f64::from(self.grid_top());
        let bottom = top + f64::from(self.grid_rows) * cell_h;
        autoscroll_velocity(y, top, bottom, cell_h, self.press_moved)
    }

    /// One step of the scroll that follows the selection. Returns false when neither this
    /// tab nor the program can move any further that way.
    fn autoscroll_step(&mut self) -> bool {
        let lines = self.autoscroll_lines();
        if lines == 0 || self.tabs.is_empty() {
            return false;
        }
        let active = self.active.min(self.tabs.len() - 1);
        let (col, row, pixel) = self.autoscroll_pointer();
        match self.tabs[active].session.follow_selection(lines, col, row, pixel) {
            Follow::Program(bytes) => {
                if let Err(err) = self.tabs[active].session.pty.write_all(&bytes) {
                    tracing::warn!(%err, "pty write");
                    return false;
                }
                true
            }
            Follow::History(Some(top)) => {
                self.view_top = top;
                if let Some((x, y)) = self.cursor {
                    self.extend_selection(x, y);
                }
                self.redraw();
                true
            }
            Follow::History(None) => false,
        }
    }

    /// Cell at the grid edge the pointer has crossed, in the same coordinates as a wheel event.
    fn autoscroll_pointer(&self) -> (u16, u16, (u32, u32)) {
        let (x, y) = self.cursor.unwrap_or((0.0, 0.0));
        let (col, row) = self.clamped_cell(x, y);
        let cell_w = self.face.cell_w().max(1) as f64;
        let cell_h = self.face.cell_h().max(1) as f64;
        let width = f64::from(self.grid_cols.max(1)) * cell_w;
        let height = f64::from(self.grid_rows.max(1)) * cell_h;
        let grid_x = (x - f64::from(self.grid_left)).clamp(0.0, width - 1.0);
        let grid_y = (y - f64::from(self.grid_top())).clamp(0.0, height - 1.0);
        (col.saturating_add(1), row.saturating_add(1), ((grid_x as u32) + 1, (grid_y as u32) + 1))
    }

    fn note_click(&mut self, cell: (u16, u16)) -> u8 {
        let now = Instant::now();
        let count = match self.last_click {
            Some((at, prev, count))
                if prev == cell && now.saturating_duration_since(at) < Duration::from_millis(400) =>
            {
                if count >= 3 { 1 } else { count + 1 }
            }
            _ => 1,
        };
        self.last_click = Some((now, cell, count));
        count
    }

    fn begin_pointer(&mut self) {
        self.pending_link = None;
        if let Some((x, y)) = self.cursor {
            if self.begin_resize(x, y) {
                return;
            }
        }
        if self.confirm_close {
            self.on_click();
            return;
        }
        if self.main_menu.is_some() {
            if let Some((x, y)) = self.cursor {
                if self.is_title_y(y) {
                    self.on_title(x);
                    return;
                }
                if let Some((_, action)) = self.main_menu_hit(x, y) {
                    self.execute_main_menu(action);
                    return;
                }
                if self.main_menu_contains(x, y) {
                    return;
                }
            }
            self.close_main_menu();
            return;
        }
        if self.open_with.is_some() {
            if let Some((x, y)) = self.cursor {
                if let Some((_, action)) = self.open_with_hit(x, y) {
                    self.execute_open_with(action);
                    return;
                }
                if self.open_with_contains(x, y) {
                    return;
                }
            }
            self.close_open_with();
            return;
        }
        if self.tab_menu.is_some() {
            if let Some((x, y)) = self.cursor {
                if let Some((_, action)) = self.tab_menu_hit(x, y) {
                    self.execute_tab_menu(action);
                    return;
                }
                if self.tab_menu_contains(x, y) {
                    return;
                }
            }
            self.close_tab_menu();
            return;
        }
        if self.restore_banner.is_some()
            && !self.ui.open
            && !self.limits_open
            && let Some((x, y)) = self.cursor
        {
            if let Some(action) = self.restore_banner_hit(x, y) {
                match action {
                    BannerAction::Restore => self.accept_restore_banner(),
                    BannerAction::Dismiss => self.dismiss_restore_banner(),
                }
                return;
            }
            if self.restore_banner_contains(x, y) {
                return;
            }
        }
        if self.tab_edit.is_some() && !self.rename_click() && !self.place_label_cursor() {
            self.cancel_label_edit();
        }
        if self.search.is_some()
            && !self.ui.open
            && !self.limits_open
            && let Some((x, y)) = self.cursor
            && self.search_contains(x, y)
        {
            match self.search_hit(x, y) {
                Some(SearchHit::Field(col)) => {
                    if let Some(search) = &mut self.search {
                        let width = self.search_view.as_ref().map_or(16, |v| usize::from(v.field_cols.end - v.field_cols.start));
                        search.draft.click(width, col);
                    }
                    self.poke_search_cursor();
                }
                Some(SearchHit::CaseToggle) => {
                    if let Some(search) = &mut self.search {
                        search.case_sensitive = !search.case_sensitive;
                    }
                    self.refresh_search(true);
                }
                Some(SearchHit::Prev) => self.search_step(false),
                Some(SearchHit::Next) => self.search_step(true),
                Some(SearchHit::Close) => self.close_search(),
                None => self.poke_search_cursor(),
            }
            return;
        }
        if self.try_voice_click()
            || self.try_scroll_bottom_click()
            || self.try_copy_block_click()
            || self.try_scroll_drag()
            || self.on_bar_press()
            || self.begin_selection()
        {
            return;
        }
        self.on_click();
    }

    fn end_pointer(&mut self) {
        self.scroll_drag = false;
        if self.tab_drag.take().is_some() {
            self.hover_icon = CursorIcon::Default;
            if let Some(window) = &self.window {
                window.set_cursor(CursorIcon::Default);
            }
        }
        self.autoscroll_at = None;
        if !self.selecting {
            return;
        }
        self.selecting = false;
        if self.press_moved {
            self.copy_selection();
            return;
        }
        self.selection_text = None;
        if self.selection.take().is_some() {
            self.selection_dirty = true;
            self.redraw();
        }
        if let Some(url) = self.cursor.and_then(|(x, y)| self.link_at(x, y)) {
            self.pending_link = Some((Instant::now() + Duration::from_millis(400), url));
            return;
        }
        self.on_click();
    }

    fn begin_selection(&mut self) -> bool {
        if self.ui.open || self.limits_open || self.tabs.is_empty() {
            return false;
        }
        let Some((x, y)) = self.cursor else {
            return false;
        };
        if self.is_title_y(y) || self.is_bar_y(y) {
            return false;
        }
        let Some(cell) = self.cell_at(x, y) else {
            return false;
        };
        self.selecting = true;
        self.autoscroll_at = None;
        let point = self.point(cell);
        self.press_cell = point;
        self.anchor_cell = point;
        self.press_moved = false;
        let count = self.note_click(cell);
        if self.mods.shift_key() {
            let anchor = self
                .selection
                .map(|(anchor, _)| anchor)
                .or(self.selection_anchor)
                .unwrap_or(point);
            self.anchor_cell = anchor;
            self.selection_anchor = Some(anchor);
            self.selection = Some((anchor, point));
            self.selection_text = None;
            self.press_moved = point != anchor;
            self.selection_dirty = true;
            self.redraw();
            return true;
        }
        if count >= 2 {
            let active = self.active.min(self.tabs.len() - 1);
            let span = match self.tabs[active].session.term.try_lock() {
                Ok(term) if count >= 3 => ((0, cell.1), (term.cols().saturating_sub(1), cell.1)),
                Ok(term) => term.word_span(cell.0, cell.1),
                Err(_) => (cell, cell),
            };
            let span = (self.point(span.0), self.point(span.1));
            self.anchor_cell = span.0;
            self.selection_anchor = Some(span.0);
            self.selection = Some(span);
            self.selection_text = None;
            self.press_moved = true;
            self.selection_dirty = true;
            self.redraw();
            return true;
        }
        // Start fresh on a plain click so dragging never extends a stale previous selection,
        // while saving the click point as the anchor for a later scroll + Shift+click.
        self.selection_anchor = Some(point);
        self.selection_text = None;
        if self.selection.take().is_some() {
            self.selection_dirty = true;
            self.redraw();
        }
        true
    }

    fn extend_selection(&mut self, x: f64, y: f64) {
        let cell = self.point(self.clamped_cell(x, y));
        if !self.press_moved && cell == self.press_cell {
            return;
        }
        let anchor = self.anchor_cell;
        if self.selection == Some((anchor, cell)) {
            return;
        }
        self.selection = Some((anchor, cell));
        self.selection_text = None;
        self.press_moved = true;
        self.selection_dirty = true;
        self.redraw();
    }

    /// Compares the text under the selection with the text it had. Drops the selection when
    /// it differs. A parser holding the grid only postpones the check to the next frame.
    fn selection_changed(&mut self, active: usize) -> bool {
        let Some((anchor, focus)) = self.selection else {
            self.selection_stale = false;
            return false;
        };
        let Ok(term) = self.tabs[active].session.term.try_lock() else {
            return false;
        };
        let text = term.selected_text(anchor, focus);
        drop(term);
        self.selection_stale = false;
        match &self.selection_text {
            Some(kept) if *kept != text => {
                self.selection = None;
                self.selection_text = None;
                true
            }
            Some(_) => false,
            None => {
                self.selection_text = Some(text);
                false
            }
        }
    }

    fn clear_selection(&mut self) {
        self.selection_text = None;
        self.selection_anchor = None;
        self.selecting = false;
        self.autoscroll_at = None;
        self.press_moved = false;
        if self.selection.take().is_some() {
            self.selection_dirty = true;
            self.redraw();
        }
    }

    fn toggle_voice(&mut self) {
        if self.tabs.is_empty() || self.ui.open || self.limits_open || self.confirm_close {
            return;
        }
        let active = self.active.min(self.tabs.len() - 1);
        let tab_id = self.tabs[active].id;
        if self.voice.as_ref().is_some_and(|v| v.tab_id == tab_id) {
            self.stop_voice(false);
            return;
        }
        self.start_voice(false, (false, false));
    }

    fn finish_ptt_release(&mut self, source: &'static str) {
        let (should_lock, elapsed_ms) = if let Some(session) = self.voice.as_mut()
            && session.ptt_holding
        {
            let elapsed = session.started.elapsed();
            if elapsed < voice::PTT_TAP_THRESHOLD {
                session.ptt_holding = false;
                session.ptt_chord_mods = (false, false);
                (true, elapsed.as_millis() as u64)
            } else {
                (false, elapsed.as_millis() as u64)
            }
        } else {
            return;
        };
        tracing::debug!(source, elapsed_ms, lock_hands_free = should_lock, "voice ptt release");
        if should_lock {
            // Quick tap locks into hands-free mode for longer dictation.
            self.voice_pill_text_key = None;
            self.voice_dirty = true;
            self.redraw();
        } else {
            self.stop_voice_with_submit(false, true);
        }
    }

    fn clear_pending_voice_submit(&mut self) {
        self.pending_voice_submit = None;
        if self.voice.is_none() {
            self.voice_pill_rect = None;
            self.voice_stop_rect = None;
            self.voice_stop_hot = false;
            self.voice_pill_text_key = None;
        }
        self.voice_dirty = true;
        self.redraw();
    }

    fn start_voice(&mut self, ptt_holding: bool, chord_mods: (bool, bool)) {
        if self.tabs.is_empty() || self.ui.open || self.limits_open || self.confirm_close {
            return;
        }
        let active = self.active.min(self.tabs.len() - 1);
        let tab_id = self.tabs[active].id;
        let Some(agent) = self.tabs[active].agent.filter(|&a| voice::supports_native_voice(Some(a))) else {
            return;
        };
        self.stop_voice(true);
        let before_prompt = self.tabs[active]
            .session
            .term
            .try_lock()
            .ok()
            .and_then(|term| term.composer_prompt_text());
        let (session, initial_bytes) =
            VoiceSession::start_with_chord(tab_id, agent, ptt_holding, chord_mods, before_prompt);
        if !initial_bytes.is_empty() {
            if let Err(err) = self.tabs[active].session.pty.write_all(&initial_bytes) {
                tracing::warn!(%err, "voice pty write");
            }
        }
        // If Claude voice was disabled, `/voice\r` toggles the setting on; don't hold open a recording pill.
        if agent == Agent::Claude && session.claude_mode == voice::ClaudeVoiceMode::Disabled {
            return;
        }
        self.voice = Some(session);
        self.voice_pill_text_key = None;
        self.voice_dirty = true;
        self.redraw();
    }

    fn stop_voice(&mut self, cancel: bool) {
        self.stop_voice_with_submit(cancel, false);
    }

    fn stop_voice_with_submit(&mut self, cancel: bool, auto_submit: bool) {
        self.voice_ptt_arm = None;
        self.pending_voice_submit = None;
        let Some(session) = self.voice.take() else {
            return;
        };
        let bytes = if cancel { session.cancel_bytes() } else { session.stop_bytes() };
        let current_prompt = if let Some(tab) = self.tabs.iter().find(|t| t.id == session.tab_id) {
            let snap = if !cancel && auto_submit {
                tab.session
                    .term
                    .try_lock()
                    .ok()
                    .and_then(|term| term.composer_prompt_text())
            } else {
                None
            };
            if !bytes.is_empty()
                && let Err(err) = tab.session.pty.write_all(&bytes)
            {
                tracing::warn!(%err, "voice stop write");
            }
            snap
        } else {
            None
        };
        if !cancel && auto_submit {
            self.pending_voice_submit = Some(voice::PendingVoiceSubmit::new(
                session.tab_id,
                session.agent,
                Instant::now(),
                session.before_prompt,
                current_prompt,
            ));
        }
        self.voice_pill_rect = None;
        self.voice_stop_rect = None;
        self.voice_stop_hot = false;
        self.voice_pill_text_key = None;
        self.voice_dirty = true;
        self.redraw();
    }

    fn scroll_to_bottom(&mut self) {
        if self.tabs.is_empty() {
            return;
        }
        let active = self.active.min(self.tabs.len() - 1);
        let top = self.tabs[active].session.update(|term| {
            term.scroll_to(1.0);
            term.view_top()
        });
        self.view_top = top;
        self.scrolled_up = false;
        self.scroll_bottom_rect = None;
        self.scroll_bottom_hot = false;
        self.voice_dirty = true;
        self.redraw();
    }

    fn try_scroll_bottom_click(&mut self) -> bool {
        let Some((x, y)) = self.cursor else {
            return false;
        };
        if self.scroll_bottom_rect.is_some_and(|r| rect_contains(r, x as f32, y as f32)) {
            self.scroll_to_bottom();
            return true;
        }
        false
    }

    fn try_voice_click(&mut self) -> bool {
        let Some((x, y)) = self.cursor else {
            return false;
        };
        let (px, py) = (x as f32, y as f32);
        if self.voice_stop_rect.is_some_and(|r| rect_contains(r, px, py))
            || self.voice_pill_rect.is_some_and(|r| rect_contains(r, px, py))
        {
            if self.pending_voice_submit.is_some() && self.voice.is_none() {
                self.clear_pending_voice_submit();
            } else {
                self.stop_voice(false);
            }
            return true;
        }
        if self.voice_btn_rect.is_some_and(|r| rect_contains(r, px, py)) {
            self.toggle_voice();
            return true;
        }
        false
    }

    fn copy_block_hit(&self, x: f64, y: f64) -> (Option<usize>, Option<usize>) {
        if self.ui.open
            || self.limits_open
            || self.confirm_close
            || self.open_with.is_some()
            || self.tab_edit.is_some()
            || self.selecting
            || self.tabs.get(self.active).is_none_or(|tab| tab.agent.is_none())
        {
            return (None, None);
        }
        let (px, py) = (x as f32, y as f32);
        let mut card_hit = None;
        let mut btn_hit = None;
        for (index, (card, btn)) in self.copy_block_rects.iter().enumerate() {
            if rect_contains(*btn, px, py) {
                btn_hit = Some(index);
                card_hit = Some(index);
                break;
            }
            if card_hit.is_none() && rect_contains(*card, px, py) {
                card_hit = Some(index);
            }
        }
        (card_hit, btn_hit)
    }

    fn try_copy_block_click(&mut self) -> bool {
        let Some((x, y)) = self.cursor else {
            return false;
        };
        let (_, Some(index)) = self.copy_block_hit(x, y) else {
            return false;
        };
        let Some(&block) = self.copy_blocks.get(index) else {
            return false;
        };
        if self.tabs.is_empty() {
            return false;
        }
        let active = self.active.min(self.tabs.len() - 1);
        let tab_id = self.tabs[active].id;
        let text = {
            let mut term = self.tabs[active].session.term.lock().unwrap_or_else(|err| err.into_inner());
            term.copy_block_text(&block)
        };
        if !text.is_empty() {
            self.clipboard.set(&text, false);
            self.copy_feedback = Some((tab_id, block.lines, Instant::now() + COPY_FEEDBACK));
            self.blocks_dirty = true;
            self.redraw();
        }
        true
    }

    fn copy_selection(&mut self) {
        let Some((anchor, focus)) = self.selection else {
            return;
        };
        if self.tabs.is_empty() {
            return;
        }
        let active = self.active.min(self.tabs.len() - 1);
        // A busy parser holds the grid only for one chunk. Waiting for it beats losing the copy.
        let (raw, copied) = {
            let term = self.tabs[active].session.term.lock().unwrap_or_else(|err| err.into_inner());
            (term.selected_text(anchor, focus), term.selected_text_smart(anchor, focus))
        };
        self.selection_text = Some(raw);
        if copied.is_empty() {
            return;
        }
        self.clipboard.set(&copied, true);
    }

    fn paste(&mut self, primary: bool) {
        if self.tabs.is_empty() || self.ui.open || self.limits_open || self.confirm_close {
            return;
        }
        let Some(text) = self.clipboard.get(primary) else {
            return;
        };
        if text.is_empty() {
            return;
        }
        let active = self.active.min(self.tabs.len() - 1);
        if let Some(bracketed) = self.tabs[active]
            .session
            .term
            .try_lock()
            .ok()
            .map(|term| term.bracketed_paste())
        {
            self.key_bracketed = bracketed;
        }
        let bracketed = self.key_bracketed;
        let bytes = clipboard::paste_bytes(&text, bracketed);
        self.clear_selection();
        self.tabs[active].user_touched = true;
        if self.tabs[active].activity.on_input(Instant::now()) {
            self.bar_dirty = true;
        }
        if let Err(err) = self.tabs[active].session.pty.write_all(&bytes) {
            tracing::warn!(%err, "pty write");
        }
    }

    fn on_click(&mut self) {
        let Some((x, y)) = self.cursor else {
            return;
        };
        if self.confirm_close {
            let choice = self.cell_at(x, y).and_then(|(col, row)| {
                self.close_dialog.as_ref().and_then(|dialog| dialog.hit(col, row))
            });
            match choice {
                Some(Choice::Cancel) => self.cancel_close(),
                Some(Choice::Close) => self.exit_confirmed = true,
                None => {}
            }
            return;
        }
        if self.is_title_y(y) {
            self.on_title(x);
            return;
        }
        if self.is_bar_y(y) {
            let col = strip_col(x, self.face.cell_w(), self.bar.cells.len());
            self.tooltip_shown = false;
            self.tooltip_at = None;
            match tabs::hit(&self.bar, col) {
                Some(BarHit::Select(index)) => self.focus_tab(index),
                Some(BarHit::Close(index)) => self.close_tab(index),
                Some(BarHit::NewTab) => {
                    if let Err(err) = self.open_tab() {
                        tracing::warn!(%err, "new tab");
                    }
                }
                None => {}
            }
            return;
        }
        if !self.confirm_close && !self.ui.open && !self.limits_open {
                if let Some(target) = self.link_at(x, y) {
                    self.open_target(&target);
                    return;
                }
        }
        if self.limits_open {
            if let Some((col, row)) = self.cell_at(x, y)
                && let Some(popover) = &self.limits_popover
            {
                if let Some(hit) = popover.hit(col, row) {
                    match hit {
                        PopoverHit::Refresh => {
                            self.refresh_limits(true);
                            self.redraw();
                        }
                        PopoverHit::Row(idx) => {
                            self.limits_selected = if self.limits_selected == Some(idx) { None } else { Some(idx) };
                            self.limits_dirty = true;
                            self.redraw();
                        }
                    }
                    return;
                }
                if popover.contains(col, row) {
                    return;
                }
            }
            self.close_limits();
            return;
        }
        if self.ui.open {
            if let Some((col, row)) = self.cell_at(x, y) {
                if let Some(panel) = &self.panel {
                    if let Some(hit) = panel.hit(col, row) {
                        self.on_panel(hit);
                        return;
                    }
                    if panel.contains(col, row) {
                        return;
                    }
                }
            }
            self.close_settings();
        }
    }

    fn on_title(&mut self, x: f64) {
        let Some(window) = self.window.clone() else {
            return;
        };
        let col = strip_col(x, self.face.cell_w(), self.title_bar.cells.len());
        match titlebar::hit(&self.title_bar, col) {
            TitleHit::Menu => {
                if self.main_menu.is_some() {
                    self.close_main_menu();
                } else {
                    self.open_main_menu(MenuCategory::File);
                }
            }
            TitleHit::MenuItem(cat) => {
                if self.main_menu.as_ref().is_some_and(|m| m.category == cat) {
                    self.close_main_menu();
                } else {
                    self.open_main_menu(cat);
                }
            }
            TitleHit::Close => {
                if self.tabs.len() > 1 {
                    self.ask_close();
                } else {
                    self.exit_confirmed = true;
                }
            }
            TitleHit::Minimize => window.set_minimized(true),
            TitleHit::Maximize => {
                window.set_maximized(!window.is_maximized());
                self.bar_dirty = true;
                self.redraw();
            }
            TitleHit::Drag => {
                let now = Instant::now();
                let limit = self.desktop.double_click_time;
                let double = self
                    .last_title_click
                    .is_some_and(|at| now.saturating_duration_since(at) < limit);
                if double {
                    self.last_title_click = None;
                    self.title_action(self.desktop.double_click);
                } else {
                    self.last_title_click = Some(now);
                    let _ = window.drag_window();
                }
            }
        }
    }

    /// What the desktop asks a click on the title bar to do.
    fn title_action(&mut self, action: TitleAction) {
        let Some(window) = self.window.clone() else {
            return;
        };
        match action {
            TitleAction::ToggleMaximize => {
                window.set_maximized(!window.is_maximized());
                self.bar_dirty = true;
                self.redraw();
            }
            TitleAction::Minimize => window.set_minimized(true),
            TitleAction::Menu => {
                let (x, y) = self.cursor.unwrap_or((0.0, 0.0));
                window.show_window_menu(PhysicalPosition::new(x, y));
            }
            TitleAction::None => {}
        }
    }

    /// A middle or right click on the title bar. Returns false when the click is elsewhere.
    fn title_click(&mut self, button: MouseButton) -> bool {
        let on_title = self.cursor.is_some_and(|(x, y)| {
            self.is_title_y(y)
                && titlebar::hit(&self.title_bar, strip_col(x, self.face.cell_w(), self.title_bar.cells.len()))
                    == TitleHit::Drag
        });
        if !on_title || self.ui.open || self.limits_open || self.confirm_close {
            return false;
        }
        let action = match button {
            MouseButton::Middle => self.desktop.middle_click,
            MouseButton::Right => self.desktop.right_click,
            _ => return false,
        };
        self.title_action(action);
        true
    }

    fn begin_resize(&self, x: f64, y: f64) -> bool {
        let Some(window) = &self.window else {
            return false;
        };
        if window.is_maximized() || window.fullscreen().is_some() {
            return false;
        }
        let Some(direction) = resize_edge(x, y, window.inner_size(), window.scale_factor()) else {
            return false;
        };
        window.drag_resize_window(direction).is_ok()
    }

    fn is_title_y(&self, y: f64) -> bool {
        y >= 0.0 && y < f64::from(self.chrome_height())
    }

    fn is_bar_y(&self, y: f64) -> bool {
        let Some(window) = &self.window else { return false };
        let bar_h = self.tab_bar_height();
        bar_h > 0 && bar_contains_y(window.inner_size().height, bar_h, y)
    }

    fn tab_bar_height(&self) -> u32 {
        self.chrome_height()
    }

    /// Top of the first row: the title bar and the space below it.
    fn grid_top(&self) -> u32 {
        self.chrome_height() + self.grid_pad_top
    }

    fn chrome_height(&self) -> u32 {
        let scale = self.window.as_ref().map(|window| window.scale_factor()).unwrap_or(1.0);
        if self.ui.glass {
            glass_bar_height(scale, self.face.cell_h(), &self.ui.glass_tune)
        } else {
            bar_height(scale, self.face.cell_h())
        }
    }
}

fn ordered(a: Point, b: Point) -> (Point, Point) {
    if (a.1, a.0) <= (b.1, b.0) { (a, b) } else { (b, a) }
}

/// Lines per autoscroll tick when dragging a selection near or past the vertical edges of the grid.
/// Positive reveals older lines (scrolling up), negative reveals newer lines (scrolling down).
fn autoscroll_velocity(y: f64, top: f64, bottom: f64, cell_h: f64, moved: bool) -> isize {
    let cell_h = cell_h.max(1.0);
    let edge = if moved { (cell_h * 0.4).min(12.0) } else { 0.0 };
    let ramp = |distance: f64| (1.0 + distance / cell_h).min(10.0) as isize;
    if y < top {
        ramp(top - y)
    } else if y >= bottom {
        -ramp(y - bottom)
    } else if moved && y < top + edge {
        1
    } else if moved && y >= bottom - edge {
        -1
    } else {
        0
    }
}

/// A web address opens in the browser. A file path opens in the default application for its type.
fn openable(raw: &str, cwd: &Path) -> Option<String> {
    if raw.contains(['\n', '\r', '\0']) {
        return None;
    }
    if raw.starts_with("https://") || raw.starts_with("http://") {
        return Some(raw.to_string());
    }
    existing_file(raw, cwd).map(|path| path.display().to_string())
}

fn existing_file(token: &str, cwd: &Path) -> Option<PathBuf> {
    let expanded = expand_home(token)?;
    let path = if expanded.is_absolute() { expanded } else { cwd.join(expanded) };
    let canon = path.canonicalize().ok()?;
    let meta = std::fs::metadata(&canon).ok()?;
    (meta.is_file() || meta.is_dir()).then_some(canon)
}

fn expand_home(token: &str) -> Option<PathBuf> {
    if let Some(rest) = token.strip_prefix("~/") {
        let home = std::env::var_os("HOME")?;
        return Some(PathBuf::from(home).join(rest));
    }
    if token == "~" {
        return None;
    }
    Some(PathBuf::from(token))
}

impl App {
    #[cfg(target_os = "linux")]
    fn request_activation_token(&mut self, app_id: Option<&str>) -> Option<String> {
        self.activator.as_mut().and_then(|activator| activator.request_token(app_id))
    }

    fn open_target(&mut self, target: &str) {
        if target.contains(['\n', '\r', '\0']) {
            return;
        }
        let web = target.starts_with("https://") || target.starts_with("http://");
        let path = Path::new(target);
        let file = target.starts_with('/') && (path.is_file() || path.is_dir());
        if !web && !file {
            return;
        }
        #[cfg(target_os = "linux")]
        {
            let target = target.to_string();
            let activation_token = self.request_activation_token(None);
            // Run off the UI thread so desktop-ID lookup, transient scope setup, and child reaping
            // never stall rendering or leave `<defunct>` launcher processes behind.
            if let Err(err) = std::thread::Builder::new()
                .name("rustty-launch".into())
                .spawn(move || {
                    let desktop_id = openwith::default_desktop_id(&target);
                    if let Some(id) = desktop_id.as_deref()
                        && openwith::is_dbus_activatable(id)
                        && openwith::launch_dbus_activatable(id, &target, activation_token.as_deref())
                    {
                        return;
                    }
                    match crate::scope::launch_app(
                        desktop_id.as_deref(),
                        std::ffi::OsStr::new("xdg-open"),
                        &[std::ffi::OsStr::new(&target)],
                        activation_token.as_deref(),
                    ) {
                        Ok(status) if status.success() => {}
                        Ok(status) => tracing::warn!(%status, "link did not open"),
                        Err(err) => tracing::warn!(%err, "link did not open"),
                    }
                })
            {
                tracing::warn!(%err, "failed to spawn launcher thread");
            }
        }
        #[cfg(target_os = "macos")]
        if let Err(err) = std::process::Command::new("/usr/bin/open")
            .arg(target)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            tracing::warn!(%err, "failed to open link");
        }
    }

    fn open_containing_folder(&mut self, target: &str, folder: PathBuf) {
        if target.contains(['\n', '\r', '\0']) {
            return;
        }
        let target = target.to_string();
        #[cfg(target_os = "linux")]
        let activation_token = self.request_activation_token(None);
        #[cfg(not(target_os = "linux"))]
        let activation_token: Option<String> = None;
        if let Err(err) = std::thread::Builder::new()
            .name("rustty-launch".into())
            .spawn(move || {
                openwith::open_containing_folder(&target, &folder, activation_token.as_deref());
            })
        {
            tracing::warn!(%err, "failed to spawn launcher thread");
        }
    }
}

fn bar_height(scale: f64, cell_h: u32) -> u32 {
    ((32.0 * scale).ceil() as u32).max(cell_h.max(1))
}

/// Glass bars leave room around the text for the capsule and the pill inside it.
fn glass_bar_height(scale: f64, cell_h: u32, tune: &crate::settings::GlassTune) -> u32 {
    let bar = (f64::from(tune.bar) * scale).ceil() as u32;
    let pad = (f64::from(tune.bar_pad) * scale).round() as u32;
    bar.max(cell_h.max(1).saturating_add(pad))
}

fn is_light(theme: Theme) -> bool {
    let luma = 0.2126 * f32::from(theme.bg.r) + 0.7152 * f32::from(theme.bg.g) + 0.0722 * f32::from(theme.bg.b);
    luma > 128.0
}

/// Columns under the glass capsule, so the labels split the same interval the pill does.
fn glass_track_cols(cols: u16, width: u32, cell_w: u32, margin: f32) -> (u16, u16) {
    let cols = cols.max(1);
    let cw = cell_w.max(1) as f32;
    let left = (margin / cw).round().clamp(0.0, f32::from(cols - 1));
    let right = ((width as f32 - margin) / cw).round().clamp(left + 1.0, f32::from(cols));
    (left as u16, right as u16)
}

/// Maps quota health to its colored 3-layer icon variant.
fn limits_icon(health: LimitsHealth) -> f32 {
    match health {
        LimitsHealth::Ok => ICON_LIMITS_OK,
        LimitsHealth::Warn => ICON_LIMITS_WARN,
        LimitsHealth::Crit => ICON_LIMITS_CRIT,
    }
}

/// Unified OS-like frameless vector icons for the top bar (left hamburger + window controls).
/// Icons stay transparent at rest and reveal a subtle native hover surface on pointer hover
/// (soft red hover for close).
#[allow(clippy::too_many_arguments)]
fn push_title_shapes(
    shapes: &mut Vec<GlassShape>,
    title: &TitleBar,
    chrome_h: u32,
    cell_w: u32,
    scale: f64,
    hover: Option<TitleHit>,
    menu_open: bool,
    maximized: bool,
    theme: Theme,
    light: bool,
) {
    let cw = cell_w.max(1) as f32;
    let chrome = chrome_h as f32;
    let s = scale as f32;
    let maximize = if maximized { ICON_RESTORE } else { ICON_MAXIMIZE };
    let ink_alpha = if light { 0.78 } else { 0.86 };
    let buttons = [
        (&title.menu, ICON_MENU, menu_open || hover == Some(TitleHit::Menu)),
        (&title.minimize, ICON_MINIMIZE, hover == Some(TitleHit::Minimize)),
        (&title.maximize, maximize, hover == Some(TitleHit::Maximize)),
        (&title.close, ICON_CLOSE, hover == Some(TitleHit::Close)),
    ];
    for (range, icon, lit) in buttons {
        if range.is_empty() {
            continue;
        }
        let mark = f32::from(range.start + (range.end - range.start) / 2);
        let center = (mark + 0.5) * cw;
        let slot_w = f32::from(range.end - range.start) * cw;
        let side = (chrome * 0.72).min(slot_w * 0.90).clamp(18.0 * s, 28.0 * s);
        let radius = (6.0 * s).min(side * 0.30);
        shapes.push(
            GlassShape::new(center - side * 0.5, (chrome - side) * 0.5, side, side, GLASS_LIMITS_ICON)
                .with_radius(radius)
                .with_icon(icon)
                .with_tint(theme.fg, ink_alpha)
                .lit(lit),
        );
    }
}

/// Floating AI Limits card, hero 3-layer icon, divider, status dots and smooth gradient bars.
#[allow(clippy::too_many_arguments)]
fn push_limits_shapes(
    shapes: &mut Vec<GlassShape>,
    popover: &Popover,
    origin: (f32, f32),
    cell: (f32, f32),
    scale: f64,
    theme: Theme,
    glass: bool,
    light: bool,
    tune: &crate::settings::GlassTune,
) {
    let s = scale as f32;
    let pad = (f64::from(tune.dialog_pad) * scale) as f32;
    let x = origin.0 + f32::from(popover.origin_col) * cell.0 - pad;
    let y = origin.1 + f32::from(popover.origin_row) * cell.1 - pad * 0.5;
    let w = f32::from(popover.cols) * cell.0 + 2.0 * pad;
    let h = f32::from(popover.rows) * cell.1 + pad;
    let _ = light;
    shapes.push(modal_card([x, y, w, h], tune.radius, scale, theme, glass, tune.dialog));

    // Hero 3-layer icon on the left side (or header in compact layout).
    let (ic, ir, iw, ih) = popover.hero_icon;
    let ix = origin.0 + f32::from(popover.origin_col + ic) * cell.0;
    let iy = origin.1 + f32::from(popover.origin_row + ir) * cell.1;
    let icon_w = f32::from(iw) * cell.0;
    let icon_h = f32::from(ih) * cell.1;
    let side = icon_w.min(icon_h).max(16.0 * s);
    shapes.push(
        GlassShape::new(
            ix + (icon_w - side) * 0.5,
            iy + (icon_h - side) * 0.5,
            side,
            side,
            GLASS_LIMITS_ICON,
        )
        .with_icon(limits_icon(popover.health)),
    );

    // Divider hairline.
    let line_w = (1.0 * s).max(1.0);
    if let Some((col, r0, r1)) = popover.divider_v {
        let dx = origin.0 + (f32::from(popover.origin_col + col) + 0.5) * cell.0 - line_w * 0.5;
        let dy = origin.1 + f32::from(popover.origin_row + r0) * cell.1;
        let dh = f32::from(r1.saturating_sub(r0)) * cell.1;
        if dh >= 4.0 {
            shapes.push(GlassShape::new(dx.round(), dy, line_w, dh, GLASS_DIVIDER));
        }
    }
    if let Some((row, c0, c1)) = popover.divider_h {
        let dx = origin.0 + f32::from(popover.origin_col + c0) * cell.0;
        let dy = origin.1 + (f32::from(popover.origin_row + row) + 0.5) * cell.1 - line_w * 0.5;
        let dw = f32::from(c1.saturating_sub(c0)) * cell.0;
        if dw >= 8.0 {
            shapes.push(GlassShape::new(dx, dy.round(), dw, line_w, GLASS_DIVIDER));
        }
    }

    // Status dots and smooth rounded gradient progress bars.
    let glass_flag = if glass { 1.0 } else { 0.0 };
    let dot_d = (cell.1 * 0.36).clamp(6.0 * s, 10.0 * s);
    let bar_h = (cell.1 * 0.38).clamp(6.0 * s, 10.0 * s);
    for meter in &popover.meters {
        let row_cy = origin.1 + (f32::from(popover.origin_row + meter.row) + 0.5) * cell.1;
        if let Some(dot_col) = meter.dot_col {
            let dot_cx = origin.0 + (f32::from(popover.origin_col + dot_col) + 0.5) * cell.0;
            shapes.push(
                GlassShape::new(dot_cx - dot_d * 0.5, row_cy - dot_d * 0.5, dot_d, dot_d, GLASS_DOT)
                    .with_tint(meter.color, 1.0)
                    .with_icon(glass_flag),
            );
        }
        let bx = origin.0 + f32::from(popover.origin_col + meter.bar_col) * cell.0;
        let bw = f32::from(meter.bar_cols) * cell.0;
        if let Some((sub_fill, sub_color)) = meter.sub {
            let main_h = (cell.1 * 0.28).clamp(5.0 * s, 8.0 * s);
            let sub_h = (cell.1 * 0.14).clamp(2.5 * s, 4.0 * s);
            let gap = (2.0 * s).max(1.5);
            let total_h = main_h + gap + sub_h;
            let top_y = row_cy - total_h * 0.5;
            shapes.push(
                GlassShape::new(bx, top_y, bw, main_h, GLASS_BAR)
                    .with_amount(meter.fill)
                    .with_tint(meter.color, 1.0)
                    .with_icon(glass_flag),
            );
            shapes.push(
                GlassShape::new(bx, top_y + main_h + gap, bw, sub_h, GLASS_BAR)
                    .with_amount(sub_fill)
                    .with_tint(sub_color, 1.0)
                    .with_icon(glass_flag),
            );
        } else {
            shapes.push(
                GlassShape::new(bx, row_cy - bar_h * 0.5, bw, bar_h, GLASS_BAR)
                    .with_amount(meter.fill)
                    .with_tint(meter.color, 1.0)
                    .with_icon(glass_flag),
            );
        }
    }
}

const TOOLTIP_DELAY: Duration = Duration::from_millis(180);
const COPY_FEEDBACK: Duration = Duration::from_millis(1200);

fn rect_contains(rect: [f32; 4], x: f32, y: f32) -> bool {
    x >= rect[0] && x <= rect[0] + rect[2] && y >= rect[1] && y <= rect[1] + rect[3]
}

struct VoicePillLayout {
    pill: [f32; 4],
    dot: [f32; 4],
    wave: [f32; 4],
    divider: [f32; 4],
    stop: [f32; 4],
    text_x: f32,
    text_y: f32,
}

fn voice_button_layout(
    band: [u16; 4],
    origin: (f32, f32),
    cell: (f32, f32),
    grid_cols: u16,
    grid_rows: u16,
    scale: f64,
) -> [f32; 4] {
    let s = scale as f32;
    let grid_x0 = origin.0;
    let grid_y0 = origin.1;
    let grid_x1 = origin.0 + f32::from(grid_cols) * cell.0;
    let grid_y1 = origin.1 + f32::from(grid_rows) * cell.1;
    // Compact circular button matching the optical size of the top-bar glass buttons.
    let size = (cell.1 * 1.30).clamp(24.0 * s, 30.0 * s).round();
    let x = (grid_x1 - size - 10.0 * s).max(grid_x0 + 4.0 * s).round();
    let band_cy = origin.1 + (f32::from(band[1]) + f32::from(band[3])) * 0.5 * cell.1;
    let y = (band_cy - size * 0.5)
        .clamp(grid_y0 + 4.0 * s, (grid_y1 - size - 4.0 * s).max(grid_y0))
        .round();
    [x, y, size, size]
}

#[allow(clippy::too_many_arguments)]
fn compute_voice_pill_layout(
    text_cols: u16,
    stop_cols: u16,
    cell: (f32, f32),
    origin: (f32, f32),
    _grid_cols: u16,
    _grid_rows: u16,
    composer: Option<[u16; 4]>,
    size: PhysicalSize<u32>,
    chrome_h: f32,
    tab_bar_h: f32,
    scale: f64,
) -> VoicePillLayout {
    let s = scale as f32;
    let pad_x = (12.0 * s).round();
    let dot_sz = (8.0 * s).round();
    let gap = (10.0 * s).round();
    let bar_w = (2.2 * s).max(2.0);
    let bar_gap = (2.4 * s).max(2.0);
    let wave_w = (WAVE_BARS as f32 * bar_w + (WAVE_BARS - 1) as f32 * bar_gap).round();
    let div_w = (1.0 * s).max(1.0);
    let text_w = f32::from(text_cols) * cell.0;

    let pill_h = (cell.1 + 14.0 * s).clamp(32.0 * s, 38.0 * s).round();
    let pill_w = (pad_x + dot_sz + gap + wave_w + gap + div_w + gap + text_w + 6.0 * s + pad_x).round();
    let pill_x = ((size.width as f32 - pill_w) * 0.5).max(8.0 * s).round();

    let default_y = (size.height as f32 - tab_bar_h - pill_h - 14.0 * s).max(chrome_h + 12.0 * s);
    let pill_y = if let Some(band) = composer {
        let band_top_px = origin.1 + f32::from(band[1]) * cell.1;
        if band_top_px > chrome_h + pill_h + 24.0 * s {
            (band_top_px - pill_h - 18.0 * s).max(chrome_h + 12.0 * s)
        } else {
            default_y
        }
    } else {
        default_y
    }
    .round();

    let pill = [pill_x, pill_y, pill_w, pill_h];
    let dot_x = pill_x + pad_x;
    let dot_y = (pill_y + (pill_h - dot_sz) * 0.5).round();
    let wave_x = dot_x + dot_sz + gap;
    let wave_h = (pill_h * 0.56).round();
    let wave_y = (pill_y + (pill_h - wave_h) * 0.5).round();
    let div_x = wave_x + wave_w + gap;
    let div_h = (pill_h * 0.48).round();
    let div_y = (pill_y + (pill_h - div_h) * 0.5).round();
    let text_x = (div_x + div_w + gap).round();
    let text_y = (pill_y + (pill_h - cell.1) * 0.5).round();

    // Rounded hover chip wrapping the trailing action (`↑ send` or `■ Esc`).
    let stop_cols = f32::from(stop_cols).min(f32::from(text_cols));
    let stop_w = (stop_cols * cell.0 + 12.0 * s).round();
    let stop_h = (pill_h - 8.0 * s).max(20.0 * s).round();
    let stop_x = (text_x + text_w - stop_cols * cell.0 - 6.0 * s).round();
    let stop_y = (pill_y + (pill_h - stop_h) * 0.5).round();

    VoicePillLayout {
        pill,
        dot: [dot_x, dot_y, dot_sz, dot_sz],
        wave: [wave_x, wave_y, wave_w, wave_h],
        divider: [div_x, div_y, div_w, div_h],
        stop: [stop_x, stop_y, stop_w, stop_h],
        text_x,
        text_y,
    }
}

fn copy_block_layout(
    block: CopyBlock,
    origin: (f32, f32),
    cell: (f32, f32),
    grid_cols: u16,
    grid_rows: u16,
    scale: f64,
) -> ([f32; 4], [f32; 4]) {
    let s = scale as f32;
    let grid_x0 = origin.0;
    let grid_y0 = origin.1;
    let grid_x1 = origin.0 + f32::from(grid_cols) * cell.0;
    let grid_y1 = origin.1 + f32::from(grid_rows) * cell.1;
    let (pad_x, pad_y) = match block.kind {
        BlockKind::Boxed | BlockKind::Shaded => (2.0 * s, 1.0 * s),
        BlockKind::Transcript
        | BlockKind::Quoted
        | BlockKind::Fenced
        | BlockKind::Ruled
        | BlockKind::Code
        | BlockKind::Toned => (6.0 * s, 3.0 * s),
    };
    let x0 = (origin.0 + f32::from(block.rect[0]) * cell.0 - pad_x).max(grid_x0);
    let y0 = (origin.1 + f32::from(block.rect[1]) * cell.1 - pad_y).max(grid_y0);
    let x1 = (origin.0 + f32::from(block.rect[2]) * cell.0 + pad_x).min(grid_x1);
    let y1 = (origin.1 + f32::from(block.rect[3]) * cell.1 + pad_y).min(grid_y1);
    let card = [x0.round(), y0.round(), (x1 - x0).max(2.0).round(), (y1 - y0).max(2.0).round()];

    let inset = (5.0 * s).round();
    let single_row = card[3] <= cell.1 * 1.65;
    let max_btn = if single_row {
        (card[3] - 2.0 * s).max(16.0 * s)
    } else {
        (card[3] - 4.0 * s).max(16.0 * s)
    };
    let btn_size = (cell.1 * 1.15).clamp(22.0 * s, 28.0 * s).min(max_btn).round();
    let btn_x = (card[0] + card[2] - btn_size - inset).max(card[0] + 2.0 * s).round();
    let btn_y = if single_row {
        (card[1] + (card[3] - btn_size) * 0.5).round()
    } else {
        (card[1] + card[3] - btn_size - inset)
            .max(card[1] + 2.0 * s)
            .round()
    };
    (card, [btn_x, btn_y, btn_size, btn_size])
}

/// Builds the Chrome-style bottom tab bar shapes (strip + inverted concave active tab,
/// hover highlight, close circle hover, vertical dividers, and the `+` new-tab button).
#[allow(clippy::too_many_arguments)]
fn push_tab_bar_shapes(
    shapes: &mut Vec<GlassShape>,
    bar: &Bar,
    statuses: &[TabStatus],
    agents: &[Option<Agent>],
    robot_colors: &[Option<u8>],
    robot_mode: bool,
    ping_pong: f32,
    hover: Option<tabs::BarHover>,
    size: PhysicalSize<u32>,
    chrome_h: u32,
    cell_w: u32,
    scale: f64,
    theme: Theme,
    glass: bool,
    light: bool,
) {
    if bar.spans.is_empty() || chrome_h == 0 {
        return;
    }
    let cw = cell_w.max(1) as f32;
    let s = scale as f32;
    let chrome = chrome_h as f32;
    let bottom_pad = (4.0 * s).round();
    let bar_y = size.height as f32 - chrome;
    let tab_h = (chrome - bottom_pad).max(1.0);
    let (active_x0, active_x1) = bar
        .spans
        .get(bar.selected)
        .map(|span| (f32::from(span.start) * cw, f32::from(span.end) * cw))
        .unwrap_or((0.0, 0.0));
    let radius = (9.0 * s).min(tab_h * 0.36).min(active_x0.max(4.0 * s));
    let (strip_rgb, strip_alpha) = if glass {
        let alpha = if light { 0.16 } else { 0.48 };
        (crate::color::Rgb::new(0x00, 0x00, 0x00), alpha)
    } else {
        (theme.bar, 1.0)
    };
    shapes.push(
        GlassShape::new(0.0, bar_y, size.width as f32, chrome, GLASS_TAB_STRIP)
            .with_radius(radius)
            .with_icon(active_x0)
            .with_lit(active_x1)
            .with_tint(strip_rgb, strip_alpha),
    );

    let hovered_tab = match hover {
        Some(tabs::BarHover::Tab { tab, .. }) => Some(tab),
        _ => None,
    };
    if let Some(index) = hovered_tab
        && index != bar.selected
        && let Some(span) = bar.spans.get(index)
    {
        let hx0 = f32::from(span.start) * cw + 3.0 * s;
        let hx1 = f32::from(span.end) * cw - 3.0 * s;
        let hy0 = bar_y + 3.0 * s;
        let hh = (tab_h - 6.0 * s).max(1.0);
        if hx1 - hx0 >= 2.0 {
            shapes.push(
                GlassShape::new(hx0, hy0, hx1 - hx0, hh, GLASS_TAB_HOVER)
                    .with_radius((7.0 * s).min(hh * 0.5))
                    .with_lit(if light { 0.06 } else { 0.08 }),
            );
        }
    }

    // Bottom-edge activity & completion bars, semantically tinted for action/done/error.
    let status_alpha = if glass { 1.0 } else { 0.45 };
    for (index, span) in bar.spans.iter().enumerate() {
        let status = statuses.get(index).copied().unwrap_or(TabStatus::Idle);
        let (mode, amount, semantic_color) = match status {
            TabStatus::Idle => continue,
            TabStatus::NeedsAction => (0.0, 1.0, Some(crate::color::Rgb::new(0xF5, 0x9E, 0x0B))),
            TabStatus::Done => (0.0, 1.0, Some(crate::color::Rgb::new(0x22, 0xC5, 0x5E))),
            TabStatus::Error => (0.0, 1.0, Some(crate::color::Rgb::new(0xEF, 0x44, 0x44))),
            TabStatus::Working { progress: None } => (1.0, ping_pong, None),
            TabStatus::Working { progress: Some(pct) } => (2.0, f32::from(pct) / 100.0, None),
        };
        let sx0 = f32::from(span.start) * cw + 4.0 * s;
        let sx1 = f32::from(span.end) * cw - 4.0 * s;
        let sy0 = bar_y + 2.0 * s;
        let sh = (tab_h - 2.0 * s).max(4.0);
        if sx1 - sx0 >= 8.0 {
            let color = semantic_color.unwrap_or_else(|| {
                let agent = agents.get(index).copied().flatten();
                if robot_mode
                    && agent.is_some()
                    && let Some(idx) = robot_colors.get(index).copied().flatten()
                {
                    agent::robot_color(idx)
                } else {
                    agent.map(Agent::color).unwrap_or(theme.accent)
                }
            });
            shapes.push(
                GlassShape::new(sx0, sy0, sx1 - sx0, sh, GLASS_TAB_STATUS)
                    .with_icon(mode)
                    .with_lit(amount)
                    .with_tint(color, status_alpha),
            );
        }
    }

    if let Some(tabs::BarHover::Tab { tab, close: true }) = hover
        && let Some(span) = bar.spans.get(tab)
        && let Some(col) = span.close
    {
        let cx = (f32::from(col) + 0.5) * cw;
        let cy = bar_y + tab_h * 0.5;
        let side = (tab_h * 0.62).clamp(16.0 * s, 24.0 * s);
        shapes.push(
            GlassShape::new(cx - side * 0.5, cy - side * 0.5, side, side, GLASS_TAB_HOVER)
                .with_lit(if light { 0.11 } else { 0.14 }),
        );
    }

    let div_w = (1.0 * s).max(1.0);
    let div_h = (tab_h * 0.48).max(8.0);
    let div_y = bar_y + (tab_h - div_h) * 0.5;
    let count = bar.spans.len();
    for index in 1..count {
        let touch_active = index == bar.selected || index - 1 == bar.selected;
        let touch_hover = hovered_tab == Some(index) || hovered_tab == Some(index - 1);
        if !touch_active && !touch_hover {
            let div_x = (f32::from(bar.spans[index].start) * cw - div_w * 0.5).round();
            shapes.push(GlassShape::new(div_x, div_y, div_w, div_h, GLASS_DIVIDER));
        }
    }
    if let Some(last) = bar.spans.last()
        && bar.new_tab.is_some()
        && count - 1 != bar.selected
        && hovered_tab != Some(count - 1)
        && hover != Some(tabs::BarHover::NewTab)
    {
        let div_x = (f32::from(last.end) * cw - div_w * 0.5).round();
        shapes.push(GlassShape::new(div_x, div_y, div_w, div_h, GLASS_DIVIDER));
    }

    if let Some(range) = &bar.new_tab {
        let new_tab_hot = hover == Some(tabs::BarHover::NewTab);
        let cx = (f32::from(range.start) + f32::from(range.end)) * 0.5 * cw;
        let cy = bar_y + tab_h * 0.5;
        let side = (tab_h * 0.72).clamp(18.0 * s, 28.0 * s);
        let plus_color = if new_tab_hot { theme.fg } else { theme.tab_fg };
        shapes.push(
            GlassShape::new(cx - side * 0.5, cy - side * 0.5, side, side, GLASS_TAB_HOVER)
                .with_icon(ICON_PLUS)
                .with_lit(if new_tab_hot { if light { 0.10 } else { 0.13 } } else { 0.0 })
                .with_tint(plus_color, if new_tab_hot { 0.96 } else { 0.82 }),
        );
    }
}

/// Overlay vector icons rendered above tab bar cells in both Glass and Opaque modes:
/// colorful SDF robot heads (only on tabs with a running agent in `Robots` mode)
/// and semantic status badges (`Working` spinner, `NeedsAction` `!`, `Done` `✓`, `Error` `!`)
/// placed inside `close_slot` when the tab is not hovered.
#[allow(clippy::too_many_arguments)]
fn push_tab_bar_overlay_icons(
    shapes: &mut Vec<GlassShape>,
    bar: &Bar,
    statuses: &[TabStatus],
    agents: &[Option<Agent>],
    robot_colors: &[Option<u8>],
    robot_mode: bool,
    spinner_phase: f32,
    hover: Option<tabs::BarHover>,
    size: PhysicalSize<u32>,
    chrome_h: u32,
    cell_w: u32,
    scale: f64,
) {
    if bar.spans.is_empty() || chrome_h == 0 {
        return;
    }
    let cw = cell_w.max(1) as f32;
    let s = scale as f32;
    let chrome = chrome_h as f32;
    let bottom_pad = (4.0 * s).round();
    let bar_y = size.height as f32 - chrome;
    let tab_h = (chrome - bottom_pad).max(1.0);
    let cy = bar_y + tab_h * 0.5;
    let hovered_tab = match hover {
        Some(tabs::BarHover::Tab { tab, .. }) => Some(tab),
        _ => None,
    };

    for (index, span) in bar.spans.iter().enumerate() {
        let agent = agents.get(index).copied().flatten();
        if robot_mode
            && agent.is_some()
            && let Some(icon_at) = span.icon_at
        {
            let color_idx = robot_colors.get(index).copied().flatten().unwrap_or(index as u8);
            let color = agent::robot_color(color_idx);
            let side = (tab_h * 0.84).min(cw * 2.35).clamp(17.0 * s, 28.0 * s);
            let cx = (f32::from(icon_at) + 1.0) * cw;
            shapes.push(
                GlassShape::new(cx - side * 0.5, cy - side * 0.5, side, side, GLASS_TAB_ROBOT)
                    .with_tint(color, 1.0),
            );
        }

        if hovered_tab == Some(index) {
            continue;
        }
        let Some(col) = span.close_slot else {
            continue;
        };
        let status = statuses.get(index).copied().unwrap_or(TabStatus::Idle);
        let (icon, color, lit) = match status {
            TabStatus::Idle => continue,
            TabStatus::Working { .. } => {
                let col = if robot_mode
                    && agent.is_some()
                    && let Some(idx) = robot_colors.get(index).copied().flatten()
                {
                    agent::robot_color(idx)
                } else {
                    agent.map(Agent::color).unwrap_or(crate::color::Rgb::new(0x7A, 0x9D, 0xFF))
                };
                (0.0, col, spinner_phase)
            }
            TabStatus::NeedsAction => (1.0, crate::color::Rgb::new(0xF5, 0x9E, 0x0B), 1.0),
            TabStatus::Done => (2.0, crate::color::Rgb::new(0x22, 0xC5, 0x5E), 1.0),
            TabStatus::Error => (3.0, crate::color::Rgb::new(0xEF, 0x44, 0x44), 1.0),
        };
        let side = (tab_h * 0.56).clamp(13.0 * s, 19.0 * s);
        let cx = (f32::from(col) + 0.5) * cw;
        shapes.push(
            GlassShape::new(cx - side * 0.5, cy - side * 0.5, side, side, GLASS_TAB_BADGE)
                .with_icon(icon)
                .with_lit(lit)
                .with_tint(color, 1.0),
        );
    }
}

/// Computes `(card_rect, text_x, text_y)` for a tab tooltip anchored just above the hovered tab.
fn tooltip_layout(
    tooltip: &tabs::TabTooltip,
    size: PhysicalSize<u32>,
    bar_h: u32,
    cell: (f32, f32),
    scale: f64,
) -> ([f32; 4], f32, f32) {
    let s = scale as f32;
    let pad_x = (10.0 * s).round();
    let pad_y = (6.0 * s).round();
    let text_w = f32::from(tooltip.cols) * cell.0;
    let text_h = f32::from(tooltip.rows) * cell.1;
    let card_w = text_w + 2.0 * pad_x;
    let card_h = text_h + 2.0 * pad_y;
    let margin = (8.0 * s).round();
    let ideal_x = f32::from(tooltip.anchor_col) * cell.0;
    let max_x = (size.width as f32 - margin - card_w).max(margin);
    let card_x = ideal_x.clamp(margin, max_x).round();
    let bar_y = size.height as f32 - bar_h as f32;
    let card_y = (bar_y - 8.0 * s - card_h).max(margin).round();
    ([card_x, card_y, card_w, card_h], card_x + pad_x, card_y + pad_y)
}

/// Computes `(card_rect, text_x, text_y)` for a right-click context menu anchored at `anchor`,
/// flipping above or left when needed so the card stays inside the terminal window.
#[allow(clippy::too_many_arguments)]
fn context_menu_layout(
    anchor: (f32, f32),
    cols: u16,
    rows: u16,
    size: PhysicalSize<u32>,
    top_h: u32,
    bar_h: u32,
    cell: (f32, f32),
    scale: f64,
) -> ([f32; 4], f32, f32) {
    let s = scale as f32;
    let pad_x = (8.0 * s).round();
    let pad_y = (8.0 * s).round();
    let card_w = f32::from(cols) * cell.0 + 2.0 * pad_x;
    let card_h = f32::from(rows) * cell.1 + 2.0 * pad_y;
    let margin = (8.0 * s).round();
    let min_y = (top_h as f32 + margin).round();
    let max_x = (size.width as f32 - margin - card_w).max(margin);
    let max_y = (size.height as f32 - bar_h as f32 - margin - card_h).max(min_y);
    let ideal_x = if anchor.0 + card_w + margin <= size.width as f32 {
        anchor.0
    } else {
        anchor.0 - card_w
    };
    let ideal_y = if anchor.1 + card_h + margin <= size.height as f32 - bar_h as f32 {
        anchor.1
    } else {
        anchor.1 - card_h
    };
    let card_x = ideal_x.clamp(margin, max_x).round();
    let card_y = ideal_y.clamp(min_y, max_y).round();
    ([card_x, card_y, card_w, card_h], card_x + pad_x, card_y + pad_y)
}

/// A glass sheet behind a block of grid cells `(col, row, cols, rows)`, grown by `pad` pixels.
/// Single unified modal/popover/menu card surface used by every overlay in Rustty.
fn modal_card(
    rect: [f32; 4],
    radius: f32,
    scale: f64,
    theme: Theme,
    glass: bool,
    alpha: f32,
) -> GlassShape {
    GlassShape::new(rect[0], rect[1], rect[2], rect[3], GLASS_SHEET)
        .with_radius((f64::from(radius) * scale) as f32)
        .with_tint(theme.panel, if glass { alpha } else { 1.0 })
        .lit(glass)
}

fn sheet(
    rect: (u16, u16, u16, u16),
    origin: (f32, f32),
    cell: (f32, f32),
    pad: f32,
    scale: f64,
    theme: Theme,
    alpha: f32,
    radius: f32,
) -> GlassShape {
    let x = origin.0 + f32::from(rect.0) * cell.0 - pad;
    let y = origin.1 + f32::from(rect.1) * cell.1 - pad;
    let w = f32::from(rect.2) * cell.0 + 2.0 * pad;
    let h = f32::from(rect.3) * cell.1 + 2.0 * pad;
    modal_card([x, y, w, h], radius, scale, theme, true, alpha)
}

/// Transparent key outlines over the shortcut map. The fill stays clear, so glass mode
/// shows the sheet and opaque mode shows the panel color.
fn push_keycaps(shapes: &mut Vec<GlassShape>, panel: &Panel, origin: (f32, f32), cell: (f32, f32), scale: f64) {
    let inset_x = (0.75 * scale as f32).max(0.5);
    let inset_y = (1.25 * scale as f32).max(1.0);
    for &(col, end, row) in &panel.keycaps {
        let span = f32::from(end.saturating_sub(col));
        let x = origin.0 + f32::from(panel.origin_col + col) * cell.0 + inset_x;
        let y = origin.1 + f32::from(panel.origin_row + row) * cell.1 + inset_y;
        let w = (span * cell.0 - 2.0 * inset_x).max(1.0);
        let h = (cell.1 - 2.0 * inset_y).max(1.0);
        let radius = (h * 0.28).min(4.0 * scale as f32);
        shapes.push(GlassShape::new(x, y, w, h, GLASS_KEYCAP).with_radius(radius));
    }
}

/// Renders rounded GPU pill buttons, horizontal hairline dividers, and the live status dot
/// inside a `Panel` (such as the Mobile Companion popover).
#[allow(clippy::too_many_arguments)]
fn push_panel_decorations(
    shapes: &mut Vec<GlassShape>,
    panel: &Panel,
    origin: (f32, f32),
    cell: (f32, f32),
    scale: f64,
    theme: Theme,
    glass: bool,
    light: bool,
    hover: Option<PanelHit>,
) {
    let s = scale as f32;
    let neutral_ink = if light {
        crate::color::Rgb::new(0x00, 0x00, 0x00)
    } else {
        crate::color::Rgb::new(0xFF, 0xFF, 0xFF)
    };
    let inset_x = (1.0 * s).max(0.5);
    let inset_y = (1.5 * s).max(1.0);
    for &(col, end, row, action) in &panel.hover_rows {
        if hover != Some(action) {
            continue;
        }
        let span = f32::from(end.saturating_sub(col));
        let x = origin.0 + f32::from(panel.origin_col + col) * cell.0;
        let y = origin.1 + f32::from(panel.origin_row + row) * cell.1 + (0.5 * s);
        let w = (span * cell.0).max(1.0);
        let h = (cell.1 - s).max(1.0);
        shapes.push(
            GlassShape::new(x, y, w, h, GLASS_TAB_HOVER)
                .with_radius((4.0 * s).min(h * 0.4))
                .with_lit(if light { 0.08 } else { 0.10 }),
        );
    }
    for btn in &panel.buttons {
        let span = f32::from(btn.end.saturating_sub(btn.col));
        let x = origin.0 + f32::from(panel.origin_col + btn.col) * cell.0 + inset_x;
        let y = origin.1 + f32::from(panel.origin_row + btn.row) * cell.1 + inset_y;
        let w = (span * cell.0 - 2.0 * inset_x).max(1.0);
        let h = (cell.1 - 2.0 * inset_y).max(1.0);
        let radius = (h * 0.34).min(6.0 * s);
        let hovered = hover == Some(btn.action);
        let (rgb, alpha, lit) = match btn.kind {
            settings::PanelButtonKind::Primary => {
                (theme.accent, 0.18, if hovered { 1.0 } else { 0.15 })
            }
            settings::PanelButtonKind::Secondary => {
                (neutral_ink, 0.07, if hovered { 0.9 } else { 0.0 })
            }
            settings::PanelButtonKind::Subtle => {
                (neutral_ink, 0.02, if hovered { 0.85 } else { 0.0 })
            }
            settings::PanelButtonKind::Danger => {
                if hovered {
                    (theme.danger, 0.18, 0.9)
                } else {
                    (neutral_ink, 0.02, 0.0)
                }
            }
        };
        shapes.push(
            GlassShape::new(x, y, w, h, GLASS_KEYCAP)
                .with_radius(radius)
                .with_tint(rgb, alpha)
                .with_lit(lit),
        );
    }
    for tog in &panel.toggles {
        let slot_x = origin.0 + f32::from(panel.origin_col + tog.col) * cell.0;
        let slot_w = f32::from(tog.end.saturating_sub(tog.col)) * cell.0;
        let h = (cell.1 * 0.62).clamp(12.0 * s, 18.0 * s);
        let w = (h * 1.85).min(slot_w.max(h)).max(h);
        let x = slot_x + (slot_w - w);
        let y = origin.1 + f32::from(panel.origin_row + tog.row) * cell.1 + (cell.1 - h) * 0.5;
        let hovered = hover == Some(tog.action);
        shapes.push(
            GlassShape::new(x, y, w, h, GLASS_TOGGLE)
                .with_radius(h * 0.5)
                .lit(tog.on)
                .with_icon(if hovered { 1.0 } else { 0.0 })
                .with_tint(theme.accent, 1.0),
        );
    }
    let div_h = (1.0 * s).max(1.0);
    for &(col_start, col_end, row) in &panel.dividers {
        let div_x = origin.0 + f32::from(panel.origin_col + col_start) * cell.0;
        let div_w = (f32::from(col_end.saturating_sub(col_start)) * cell.0).max(1.0);
        let div_y = origin.1 + f32::from(panel.origin_row + row) * cell.1 + (cell.1 - div_h) * 0.5;
        shapes.push(GlassShape::new(div_x, div_y, div_w, div_h, GLASS_DIVIDER));
    }
    let vdiv_w = (1.0 * s).max(1.0);
    for &(col, row_start, row_end) in &panel.v_dividers {
        let vdiv_x = origin.0 + (f32::from(panel.origin_col + col) + 0.5) * cell.0 - vdiv_w * 0.5;
        let vdiv_y = origin.1 + f32::from(panel.origin_row + row_start) * cell.1;
        let vdiv_h = (f32::from(row_end.saturating_sub(row_start)) * cell.1).max(1.0);
        shapes.push(GlassShape::new(vdiv_x, vdiv_y, vdiv_w, vdiv_h, GLASS_DIVIDER));
    }
    if let Some((col, row, rgb)) = panel.status_dot {
        let d = (6.5 * s).max(5.0);
        let dx = origin.0 + f32::from(panel.origin_col + col) * cell.0 + (cell.0 - d) * 0.5;
        let dy = origin.1 + f32::from(panel.origin_row + row) * cell.1 + (cell.1 - d) * 0.5;
        shapes.push(
            GlassShape::new(dx, dy, d, d, GLASS_DOT)
                .with_tint(rgb, 1.0)
                .with_icon(if glass { 1.0 } else { 0.0 }),
        );
    }
}

fn bar_contains_y(height: u32, bar_h: u32, y: f64) -> bool {
    y >= f64::from(height.saturating_sub(bar_h)) && y < f64::from(height)
}

fn label_paste(event: &winit::event::KeyEvent, mods: ModifiersState) -> bool {
    if matches!(event.logical_key, Key::Named(NamedKey::Insert)) && mods.shift_key() {
        return true;
    }
    if !mods.control_key() && !(cfg!(target_os = "macos") && mods.super_key()) {
        return false;
    }
    matches!(event.key_without_modifiers().as_ref(), Key::Character(value) if value.eq_ignore_ascii_case("v"))
}

fn strip_col(x: f64, cell_w: u32, cols: usize) -> u16 {
    ((x / f64::from(cell_w)) as usize).min(cols.saturating_sub(1)) as u16
}

#[cfg(target_os = "macos")]
fn macos_title_drag_region(
    window: &Window, height: u32, cell_w: u32, title: &TitleBar, blocked: bool,
) -> Option<crate::macos::window_drag::Region> {
    if blocked || title.cells.is_empty() || window.fullscreen().is_some() {
        return None;
    }
    let scale = window.scale_factor();
    let width = f64::from(window.inner_size().width);
    let first_button = [&title.minimize, &title.maximize, &title.close]
        .into_iter()
        .filter(|range| !range.is_empty())
        .map(|range| f64::from(range.start) * f64::from(cell_w))
        .fold(width, f64::min);
    Some(crate::macos::window_drag::Region { height: f64::from(height) / scale, right: first_button / scale })
}

#[derive(Clone, Copy)]
struct Scrollbar {
    right: u32,
    width: u32,
    top: u32,
    height: u32,
}

impl Scrollbar {
    /// `top` is the title bar, `bottom` the tab bar, zero while it is hidden.
    fn new(size: PhysicalSize<u32>, top: u32, bottom: u32, scale: f64, maximized: bool) -> Self {
        let border = if maximized { 0 } else { resize_margin(scale).ceil() as u32 };
        Self {
            right: size.width.saturating_sub(border),
            width: (4.0 * scale).round().max(1.0) as u32,
            top,
            height: size.height.saturating_sub(top.saturating_add(bottom)),
        }
    }

    fn gutter_left(self) -> u32 {
        self.right.saturating_sub(self.width.saturating_mul(2))
    }

    fn track(self) -> Range<u32> {
        self.right.saturating_sub(self.width)..self.right
    }

    fn fraction(self, y: f64) -> Option<f32> {
        (self.height > 0).then(|| ((y - f64::from(self.top)) / f64::from(self.height)) as f32)
    }

    fn hit(self, x: f64, y: f64) -> Option<f32> {
        if !(f64::from(self.gutter_left())..f64::from(self.right)).contains(&x) {
            return None;
        }
        self.fraction(y).filter(|fraction| (0.0..1.0).contains(fraction))
    }
}

/// Corner radius of an Adwaita window, 15 logical pixels in libadwaita 1.10. Square when maximized
/// or fullscreen, as GNOME draws its own windows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VoicePttKey {
    Copilot,
    RightCtrl,
}

fn voice_ptt_key(event: &winit::event::KeyEvent) -> Option<VoicePttKey> {
    if matches!(event.physical_key, PhysicalKey::Code(KeyCode::F23))
        || matches!(event.logical_key, Key::Named(NamedKey::F23))
    {
        return Some(VoicePttKey::Copilot);
    }
    if matches!(event.physical_key, PhysicalKey::Code(KeyCode::ControlRight)) {
        return Some(VoicePttKey::RightCtrl);
    }
    None
}

fn is_pure_modifier(event: &winit::event::KeyEvent) -> bool {
    matches!(
        event.physical_key,
        PhysicalKey::Code(
            KeyCode::ShiftLeft
                | KeyCode::ShiftRight
                | KeyCode::SuperLeft
                | KeyCode::SuperRight
                | KeyCode::ControlLeft
                | KeyCode::ControlRight
                | KeyCode::AltLeft
                | KeyCode::AltRight
        )
    )
}

fn corner_radius(window: &Window) -> f32 {
    if window.is_maximized() || window.fullscreen().is_some() {
        0.0
    } else {
        (15.0 * window.scale_factor()) as f32
    }
}

fn resize_margin(scale: f64) -> f64 {
    (8.0 * scale).clamp(6.0, 16.0)
}

fn resize_edge(x: f64, y: f64, size: PhysicalSize<u32>, scale: f64) -> Option<ResizeDirection> {
    let edge = resize_margin(scale);
    let top_edge = (6.0 * scale).clamp(5.0, 12.0);
    let corner_top = (12.0 * scale).clamp(10.0, 24.0);
    let corner_bot = (18.0 * scale).clamp(14.0, 32.0);
    let width = f64::from(size.width);
    let height = f64::from(size.height);
    if x < corner_top && y < corner_top {
        return Some(ResizeDirection::NorthWest);
    }
    if x > width - corner_top && y < corner_top {
        return Some(ResizeDirection::NorthEast);
    }
    if x < corner_bot && y > height - corner_bot {
        return Some(ResizeDirection::SouthWest);
    }
    if x > width - corner_bot && y > height - corner_bot {
        return Some(ResizeDirection::SouthEast);
    }
    if x < edge {
        Some(ResizeDirection::West)
    } else if x > width - edge {
        Some(ResizeDirection::East)
    } else if y < top_edge {
        Some(ResizeDirection::North)
    } else if y > height - edge {
        Some(ResizeDirection::South)
    } else {
        None
    }
}

fn resize_cursor(dir: ResizeDirection) -> CursorIcon {
    match dir {
        ResizeDirection::North | ResizeDirection::South => CursorIcon::NsResize,
        ResizeDirection::East | ResizeDirection::West => CursorIcon::EwResize,
        ResizeDirection::NorthWest | ResizeDirection::SouthEast => CursorIcon::NwseResize,
        ResizeDirection::NorthEast | ResizeDirection::SouthWest => CursorIcon::NeswResize,
    }
}

impl ApplicationHandler<Wake> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        if let Err(err) = self.open_window(event_loop) {
            tracing::error!(%err, "Rustty did not open a window");
            event_loop.exit();
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => {
                if self.tabs.len() > 1 {
                    self.ask_close();
                } else {
                    self.begin_exit(true, event_loop);
                }
            }
            WindowEvent::RedrawRequested => self.draw(),
            WindowEvent::Resized(size) => {
                self.close_open_with();
                self.close_tab_menu();
                self.fit_size(size);
                self.mark_session_dirty();
                if self.restore_banner.is_some() {
                    self.restore_banner_dirty = true;
                }
                self.redraw();
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                self.close_open_with();
                self.close_tab_menu();
                self.rescale(scale_factor);
                self.fit();
                if self.restore_banner.is_some() {
                    self.restore_banner_dirty = true;
                }
                self.redraw();
            }
            WindowEvent::Occluded(occluded) => {
                self.window_occluded = occluded;
                if !occluded {
                    self.redraw();
                }
            }
            WindowEvent::Focused(focused) => {
                self.window_focused = focused;
                self.report_focus(focused);
                if !focused {
                    self.close_open_with();
                    self.close_tab_menu();
                    self.status_anim_at = None;
                    self.voice_ptt_arm = None;
                    if self.voice.as_ref().is_some_and(|v| v.ptt_holding) {
                        self.stop_voice(true);
                    }
                }
                if focused {
                    let mut needs_redraw = false;
                    if let Some(tab) = self.tabs.get_mut(self.active) {
                        let cleared = tab.activity.clear_attention();
                        #[cfg(target_os = "linux")]
                        self.notifier.dismiss(tab.id);
                        if cleared {
                            self.bar_dirty = true;
                            needs_redraw = true;
                        }
                    }
                    if !self.window_occluded && !self.tabs.is_empty() && self.has_ping_pong_tab() {
                        self.status_anim_dirty = true;
                        needs_redraw = true;
                    }
                    if needs_redraw {
                        self.redraw();
                    }
                }
            }
            WindowEvent::HoveredFile(_) => {
                self.close_open_with();
                if !self.file_drag_hover {
                    self.file_drag_hover = true;
                    self.open_with_dirty = true;
                    self.redraw();
                }
            }
            WindowEvent::HoveredFileCancelled => {
                if self.file_drag_hover {
                    self.file_drag_hover = false;
                    self.open_with_dirty = true;
                    self.redraw();
                }
            }
            WindowEvent::DroppedFile(path) => {
                if self.file_drag_hover {
                    self.file_drag_hover = false;
                    self.open_with_dirty = true;
                }
                self.dropped_files.push(path);
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                self.mods = modifiers.state();
                let chord_dropped = self.voice.as_ref().is_some_and(|v| {
                    v.ptt_holding
                        && ((v.ptt_chord_mods.0 && !self.mods.super_key())
                            || (v.ptt_chord_mods.1 && !self.mods.shift_key()))
                });
                if chord_dropped {
                    self.finish_ptt_release("mods_changed");
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                self.on_key(&event);
                if self.exit_confirmed {
                    self.begin_exit(true, event_loop);
                } else if self.tabs.is_empty() {
                    self.begin_exit(false, event_loop);
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                if !self.confirm_close {
                    self.on_wheel(delta);
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor = Some((position.x, position.y));
                if self.open_with.is_some() {
                    let hit = self.open_with_hit(position.x, position.y);
                    let next_sel = hit.map(|(idx, _)| idx);
                    if let Some(state) = &mut self.open_with
                        && state.selected != next_sel
                    {
                        state.selected = next_sel;
                        self.open_with_dirty = true;
                        self.redraw();
                    }
                    let icon = if hit.is_some() { CursorIcon::Pointer } else { CursorIcon::Default };
                    if icon != self.hover_icon {
                        self.hover_icon = icon;
                        if let Some(window) = &self.window {
                            window.set_cursor(icon);
                        }
                    }
                    return;
                }
                if self.tab_menu.is_some() {
                    let hit = self.tab_menu_hit(position.x, position.y);
                    let next_sel = hit.map(|(idx, _)| idx);
                    if let Some(state) = &mut self.tab_menu
                        && state.selected != next_sel
                    {
                        state.selected = next_sel;
                        self.tab_menu_dirty = true;
                        self.redraw();
                    }
                    let icon = if hit.is_some() { CursorIcon::Pointer } else { CursorIcon::Default };
                    if icon != self.hover_icon {
                        self.hover_icon = icon;
                        if let Some(window) = &self.window {
                            window.set_cursor(icon);
                        }
                    }
                    return;
                }
                if self.search.is_some() && !self.ui.open && !self.limits_open && !self.confirm_close {
                    let hit = self.search_hit(position.x, position.y);
                    if let Some(search) = &mut self.search
                        && search.hover != hit
                    {
                        search.hover = hit;
                        self.search_dirty = true;
                        self.redraw();
                    }
                    if self.search_contains(position.x, position.y) {
                        let icon = match hit {
                            Some(SearchHit::Field(_)) => CursorIcon::Text,
                            Some(_) => CursorIcon::Pointer,
                            None => CursorIcon::Default,
                        };
                        if icon != self.hover_icon {
                            self.hover_icon = icon;
                            if let Some(window) = &self.window {
                                window.set_cursor(icon);
                            }
                        }
                        return;
                    }
                }
                if self.restore_banner.is_some() && !self.ui.open && !self.limits_open && !self.confirm_close {
                    let hit = self.restore_banner_hit(position.x, position.y);
                    if let Some(banner) = &mut self.restore_banner
                        && banner.hover != hit
                    {
                        banner.hover = hit;
                        self.restore_banner_dirty = true;
                        self.redraw();
                    }
                    if self.restore_banner_contains(position.x, position.y) {
                        let icon = if hit.is_some() { CursorIcon::Pointer } else { CursorIcon::Default };
                        if icon != self.hover_icon {
                            self.hover_icon = icon;
                            if let Some(window) = &self.window {
                                window.set_cursor(icon);
                            }
                        }
                        return;
                    }
                }
                if self.scroll_drag {
                    self.drag_scroll(position.y);
                }
                if self.tab_drag.is_some() {
                    self.drag_tab(position.x);
                }
                let title_col = strip_col(position.x, self.face.cell_w(), self.title_bar.cells.len());
                let on_title = !self.selecting && self.is_title_y(position.y);
                let next_title_hover = if on_title {
                    let h = titlebar::hit(&self.title_bar, title_col);
                    (h != TitleHit::Drag).then_some(h)
                } else {
                    None
                };
                let mut bar_changed = false;
                if next_title_hover != self.title_hover {
                    self.title_hover = next_title_hover;
                    bar_changed = true;
                }
                if let Some(TitleHit::MenuItem(cat)) = next_title_hover
                    && self.main_menu.as_ref().is_some_and(|m| m.category != cat)
                {
                    let ctx = self.menu_context();
                    self.main_menu = Some(MainMenuState::build(cat, &ctx));
                    self.main_menu_dirty = true;
                    bar_changed = true;
                }
                if bar_changed {
                    self.bar_dirty = true;
                    self.redraw();
                }
                let over_title_ctrl = matches!(
                    next_title_hover,
                    Some(TitleHit::Menu | TitleHit::MenuItem(_))
                );
                if self.main_menu.is_some() {
                    let hit = self.main_menu_hit(position.x, position.y);
                    if let Some((idx, _)) = hit
                        && let Some(state) = &mut self.main_menu
                        && state.selected != Some(idx)
                    {
                        state.selected = Some(idx);
                        self.main_menu_dirty = true;
                        self.redraw();
                    }
                    let over_menu = self.main_menu_contains(position.x, position.y);
                    let icon = if hit.is_some() || over_title_ctrl {
                        CursorIcon::Pointer
                    } else {
                        CursorIcon::Default
                    };
                    if (over_menu || over_title_ctrl) && icon != self.hover_icon {
                        self.hover_icon = icon;
                        if let Some(window) = &self.window {
                            window.set_cursor(icon);
                        }
                    }
                    if over_menu || over_title_ctrl {
                        return;
                    }
                }
                let bar_hover = if !self.tabs.is_empty()
                    && !self.selecting
                    && !self.ui.open
                    && !self.limits_open
                    && !self.confirm_close
                    && self.tab_drag.is_none()
                    && self.is_bar_y(position.y)
                {
                    let col = strip_col(position.x, self.face.cell_w(), self.bar.cells.len());
                    tabs::hover(&self.bar, col)
                } else {
                    None
                };
                if bar_hover != self.bar_hover {
                    let prev_tab = match self.bar_hover {
                        Some(tabs::BarHover::Tab { tab, .. }) => Some(tab),
                        _ => None,
                    };
                    let next_tab = match bar_hover {
                        Some(tabs::BarHover::Tab { tab, .. }) => Some(tab),
                        _ => None,
                    };
                    if next_tab != prev_tab {
                        if next_tab.is_some() {
                            if !self.tooltip_shown {
                                self.tooltip_at = Some(Instant::now() + TOOLTIP_DELAY);
                            }
                        } else {
                            self.tooltip_shown = false;
                            self.tooltip_at = None;
                        }
                    }
                    self.bar_hover = bar_hover;
                    self.bar_dirty = true;
                    self.redraw();
                }
                let cell = if self.ui.open
                    || self.limits_open
                    || self.confirm_close
                    || self.is_title_y(position.y)
                    || self.is_bar_y(position.y)
                {
                    None
                } else {
                    self.cell_at(position.x, position.y)
                };
                if self.selecting {
                    self.extend_selection(position.x, position.y);
                    // Past the top or bottom of the grid the view follows the selection.
                    // The first step waits for the tick so a quick pass over the edge does not jump.
                    if self.autoscroll_lines() == 0 {
                        self.autoscroll_at = None;
                    } else if self.autoscroll_at.is_none() {
                        self.autoscroll_at = Some(Instant::now() + AUTOSCROLL_TICK);
                    }
                }
                let (px, py) = (position.x as f32, position.y as f32);
                let next_voice_btn = self.voice_btn_rect.is_some_and(|r| rect_contains(r, px, py));
                let next_voice_stop = self.voice_stop_rect.is_some_and(|r| rect_contains(r, px, py));
                let next_scroll_btn = self.scroll_bottom_rect.is_some_and(|r| rect_contains(r, px, py));
                let voice_hover_changed = next_voice_btn != self.voice_btn_hot
                    || next_voice_stop != self.voice_stop_hot
                    || next_scroll_btn != self.scroll_bottom_hot;
                if voice_hover_changed {
                    self.voice_btn_hot = next_voice_btn;
                    self.voice_stop_hot = next_voice_stop;
                    self.scroll_bottom_hot = next_scroll_btn;
                    self.voice_dirty = true;
                    self.redraw();
                }
                let on_voice_btn = next_voice_btn || next_voice_stop || next_scroll_btn;
                let (next_card_hover, next_btn_hover) = self.copy_block_hit(position.x, position.y);
                let copy_hover_changed =
                    next_card_hover != self.copy_hover_card || next_btn_hover != self.copy_hover_btn;
                if copy_hover_changed {
                    self.copy_hover_card = next_card_hover;
                    self.copy_hover_btn = next_btn_hover;
                    self.blocks_dirty = true;
                    self.redraw();
                }
                let on_copy_btn = next_btn_hover.is_some();
                let on_label = self.tab_drag.is_none() && self.hovering_label_edit(position.x, position.y);
                let on_bar_btn = self.tab_drag.is_none()
                    && matches!(
                        bar_hover,
                        Some(tabs::BarHover::Tab { close: true, .. } | tabs::BarHover::NewTab)
                    );
                let on_popover_hit = self.limits_open
                    && self
                        .cell_at(position.x, position.y)
                        .and_then(|(col, row)| self.limits_popover.as_ref().and_then(|p| p.hit(col, row)))
                        .is_some();
                let (next_panel_hover, on_panel) = if self.ui.open {
                    if let (Some((col, row)), Some(panel)) =
                        (self.cell_at(position.x, position.y), self.panel.as_ref())
                    {
                        (panel.hit(col, row), panel.contains(col, row))
                    } else {
                        (None, false)
                    }
                } else {
                    (None, false)
                };
                let panel_hover_changed = next_panel_hover != self.panel_hover;
                if panel_hover_changed {
                    self.panel_hover = next_panel_hover;
                    self.panel_dirty = true;
                    self.redraw();
                }
                let on_panel_hit = next_panel_hover.is_some();
                let on_top_btn = self.title_hover.is_some();
                let resize_icon = if !self.selecting && self.tab_drag.is_none() {
                    self.window.as_ref().and_then(|w| {
                        if w.is_maximized() || w.fullscreen().is_some() {
                            None
                        } else {
                            resize_edge(position.x, position.y, w.inner_size(), w.scale_factor())
                                .map(resize_cursor)
                        }
                    })
                } else {
                    None
                };
                let was_resize = matches!(
                    self.hover_icon,
                    CursorIcon::NsResize
                        | CursorIcon::EwResize
                        | CursorIcon::NwseResize
                        | CursorIcon::NeswResize
                );
                let bar_cursor = resize_icon.is_some()
                    || was_resize
                    || on_label
                    || on_voice_btn
                    || voice_hover_changed
                    || on_copy_btn
                    || copy_hover_changed
                    || on_bar_btn
                    || on_popover_hit
                    || on_panel_hit
                    || on_panel
                    || panel_hover_changed
                    || on_top_btn
                    || (cell.is_none() && matches!(self.hover_icon, CursorIcon::Text | CursorIcon::Pointer));
                if self.tab_drag.is_none() && (cell != self.link_cell || bar_cursor) {
                    self.link_cell = cell;
                    let icon = if let Some(rc) = resize_icon {
                        rc
                    } else if on_label {
                        CursorIcon::Text
                    } else if on_voice_btn
                        || on_copy_btn
                        || on_bar_btn
                        || on_popover_hit
                        || on_panel_hit
                        || on_top_btn
                    {
                        CursorIcon::Pointer
                    } else if on_panel {
                        CursorIcon::Default
                    } else if cell.is_some() && self.link_at(position.x, position.y).is_some() {
                        CursorIcon::Pointer
                    } else if cell.is_some() {
                        CursorIcon::Text
                    } else {
                        CursorIcon::Default
                    };
                    if icon != self.hover_icon {
                        self.hover_icon = icon;
                        if let Some(window) = &self.window {
                            window.set_cursor(icon);
                        }
                    }
                }
            }
            WindowEvent::CursorLeft { .. } => {
                let cleared_bar = self.bar_hover.take().is_some();
                let cleared_tip = std::mem::replace(&mut self.tooltip_shown, false);
                self.tooltip_at = None;
                let cleared_title = self.title_hover.take().is_some();
                let cleared_panel = self.panel_hover.take().is_some();
                let cleared_copy =
                    self.copy_hover_card.take().is_some() || self.copy_hover_btn.take().is_some();
                let cleared_voice = std::mem::replace(&mut self.voice_btn_hot, false)
                    || std::mem::replace(&mut self.voice_stop_hot, false)
                    || std::mem::replace(&mut self.scroll_bottom_hot, false);
                let cleared_banner = self
                    .restore_banner
                    .as_mut()
                    .is_some_and(|banner| banner.hover.take().is_some());
                if cleared_bar || cleared_tip || cleared_title || cleared_panel || cleared_copy || cleared_voice || cleared_banner {
                    if cleared_bar || cleared_tip || cleared_title {
                        self.bar_dirty = true;
                    }
                    if cleared_panel {
                        self.panel_dirty = true;
                    }
                    if cleared_copy {
                        self.blocks_dirty = true;
                    }
                    if cleared_voice {
                        self.voice_dirty = true;
                    }
                    if cleared_banner {
                        self.restore_banner_dirty = true;
                    }
                    self.redraw();
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                match (button, state) {
                    (MouseButton::Left, ElementState::Released) => self.end_pointer(),
                    (MouseButton::Left, ElementState::Pressed) => self.begin_pointer(),
                    (MouseButton::Middle | MouseButton::Right, ElementState::Pressed)
                        if self.title_click(button) => {}
                    (MouseButton::Right, ElementState::Pressed) => {
                        if self.open_with.is_some() {
                            self.close_open_with();
                        }
                        if self.main_menu.is_some() {
                            self.close_main_menu();
                        }
                        if self.tab_menu.is_some() {
                            self.close_tab_menu();
                        }
                        if !self.open_tab_menu_at_cursor() {
                            self.open_with_at_cursor();
                        }
                    }
                    (MouseButton::Middle, ElementState::Pressed) => {
                        self.close_open_with();
                        self.close_tab_menu();
                        self.paste(true);
                    }
                    _ => {}
                }
                if self.exit_confirmed {
                    self.begin_exit(true, event_loop);
                } else if self.tabs.is_empty() {
                    self.begin_exit(false, event_loop);
                }
            }
            _ => {}
        }
    }

    #[cfg(target_os = "linux")]
    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        self.dismiss_window_for_exit();
        self.flush_clean_exit(!self.tabs.is_empty());
        // The Wayland objects ride on winit's wl_display, which closes when the loop ends.
        self.activator = None;
        self.dnd = None;
    }

    #[cfg(target_os = "macos")]
    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        self.dismiss_window_for_exit();
        self.flush_clean_exit(!self.tabs.is_empty());
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: Wake) {
        match event {
            #[cfg(target_os = "macos")]
            Wake::MacTitlePress { double } => {
                self.pending_link = None;
                self.cancel_label_edit();
                self.last_title_click = None;
                if double {
                    self.title_action(self.desktop.double_click);
                }
            }
            Wake::Frame(id) => {
                if let Some(tab) = self.tabs.iter().find(|tab| tab.id == id) {
                    tab.session.frame_pending.store(false, Ordering::Release);
                }
                let active = self.tabs.get(self.active).is_some_and(|tab| tab.id == id);
                if active {
                    self.redraw();
                }
            }
            Wake::Closed(id) => {
                if let Some(index) = self.tabs.iter().position(|tab| tab.id == id) {
                    self.close_tab(index);
                }
                if self.tabs.is_empty() {
                    self.begin_exit(false, event_loop);
                }
            }
            Wake::Limits(snap) => {
                self.limits_loading = false;
                let health_changed = snap.health() != self.limits_snap.health();
                self.limits_snap = snap;
                self.limits_fingerprint = limits::sources_fingerprint();
                if self.limits_open {
                    self.limits_dirty = true;
                }
                if health_changed || self.limits_open {
                    self.bar_dirty = true;
                    self.redraw();
                }
                self.available_agents = limits::installed_agents();
                self.sync_remote_state();
            }
            Wake::TabSignal(id, signals) => {
                let Some(index) = self.tabs.iter().position(|tab| tab.id == id) else {
                    return;
                };
                let now = Instant::now();
                let mut title_activity = None;
                let mut title_updated = false;
                if let Some(title) = &signals.title {
                    title_activity = Some(tabs::title_activity(title));
                    if !title.is_empty() && *title != self.tabs[index].title {
                        let prev_visible = visible_title(&self.tabs[index]);
                        self.tabs[index].title = title.clone();
                        title_updated = visible_title(&self.tabs[index]) != prev_visible;
                    }
                }
                if let Some(clip) = &signals.clipboard {
                    self.clipboard.set(clip, false);
                }
                if let Some(cwd) = &signals.cwd
                    && self.tabs[index].cwd.as_ref() != Some(cwd)
                {
                    self.tabs[index].cwd = Some(cwd.clone());
                    self.tabs[index].user_touched = true;
                    self.mark_session_dirty();
                }
                let focused = self.window_focused && index == self.active;
                let tab = &mut self.tabs[index];
                let has_agent = tab.agent.is_some();
                let term = &tab.session.term;
                let (status_changed, alert) = tab.activity.on_signals(
                    &signals,
                    title_activity,
                    focused,
                    now,
                    || {
                        has_agent
                            .then(|| term.try_lock().ok().map(|t| t.recent_text(14)))
                            .flatten()
                    },
                );
                if let Some(alert) = alert {
                    self.emit_tab_alert(index, &alert);
                }
                if title_updated && index == self.active && self.tabs[index].label.is_none() && self.tab_edit.is_none() {
                    self.sync_window_title();
                }
                if title_updated || status_changed {
                    self.bar_dirty = true;
                    self.status_anim_dirty = true;
                    self.sync_remote_state();
                    self.redraw();
                }
            }
            #[cfg(target_os = "linux")]
            Wake::ActivateTab { tab_id, token } => {
                if let Some(index) = self.tabs.iter().position(|tab| tab.id == tab_id) {
                    self.close_settings();
                    self.close_limits();
                    if self.confirm_close {
                        self.cancel_close();
                    }
                    self.focus_tab(index);
                }
                if let Some(token) = token.as_deref()
                    && let Some(activator) = &mut self.activator
                {
                    activator.activate(token);
                }
                if let Some(window) = &self.window {
                    window.focus_window();
                }
            }
            Wake::OpenWith(state) => {
                if !self.ui.open && !self.confirm_close && !self.limits_open {
                    self.open_with = Some(state);
                    self.open_with_dirty = true;
                    self.redraw();
                }
            }
            #[cfg(target_os = "linux")]
            Wake::DroppedFiles(paths) => {
                if let Some(dnd) = &mut self.dnd {
                    dnd.finish_drop();
                }
                if self.file_drag_hover {
                    self.file_drag_hover = false;
                    self.open_with_dirty = true;
                }
                if !paths.is_empty() {
                    self.dropped_files.extend(paths);
                    self.flush_dropped_files();
                } else {
                    self.redraw();
                }
            }
            Wake::Remote(cmd) => {
                self.on_remote_command(cmd);
            }
            Wake::Poll(result) => {
                self.apply_poll(result);
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        #[cfg(target_os = "linux")]
        if let Some(activator) = &mut self.activator {
            activator.poll();
        }
        #[cfg(target_os = "linux")]
        if let Some(dnd) = &mut self.dnd {
            for event in dnd.poll() {
                match event {
                    DndEvent::Hover(hovering) => {
                        if hovering {
                            self.close_open_with();
                        }
                        if self.file_drag_hover != hovering {
                            self.file_drag_hover = hovering;
                            self.open_with_dirty = true;
                            self.redraw();
                        }
                    }
                }
            }
        }
        if !self.dropped_files.is_empty() {
            self.flush_dropped_files();
        }
        let now = Instant::now();
        if now >= self.next_agent_scan {
            self.refresh_glass_tune();
            let check_fingerprint = if now >= self.next_limits_probe {
                self.next_limits_probe = now + Duration::from_secs(30);
                true
            } else {
                false
            };
            self.request_poll(check_fingerprint);
            self.next_agent_scan = now + Duration::from_secs(1);
        }
        let mut until = self.next_agent_scan;
        if let Some(at) = self.autoscroll_at {
            let at = if now >= at {
                if self.autoscroll_step() { Some(now + AUTOSCROLL_TICK) } else { None }
            } else {
                Some(at)
            };
            // At the end of the history the step waits for the pointer to move again.
            self.autoscroll_at = at;
            if let Some(at) = at {
                until = until.min(at);
            }
        }
        if (self.tab_edit.is_some() || self.search.is_some())
            && self.window_focused
            && !self.window_occluded
        {
            match self.label_blink_at {
                Some(at) if now >= at => {
                    self.label_blink_on = !self.label_blink_on;
                    self.label_blink_at = Some(now + LABEL_BLINK);
                    if self.tab_edit.is_some() {
                        self.bar_dirty = true;
                    }
                    if self.search.is_some() {
                        self.search_dirty = true;
                    }
                    self.redraw();
                    until = until.min(now + LABEL_BLINK);
                }
                Some(at) => until = until.min(at),
                None => {
                    self.label_blink_at = Some(now + LABEL_BLINK);
                    until = until.min(now + LABEL_BLINK);
                }
            }
        }
        if let Some(at) = self.tooltip_at {
            if now >= at {
                self.tooltip_at = None;
                self.tooltip_shown = true;
                self.bar_dirty = true;
                self.redraw();
            } else {
                until = until.min(at);
            }
        }
        if let Some((_, arm_at)) = self.voice_ptt_arm {
            if now >= arm_at {
                self.voice_ptt_arm = None;
                self.start_voice(true, (false, false));
            } else {
                until = until.min(arm_at);
            }
        }
        if let Some(mut pending) = self.pending_voice_submit.take() {
            let active_id = self.tabs.get(self.active).map(|t| t.id);
            if active_id != Some(pending.tab_id) {
                self.clear_pending_voice_submit();
            } else if let Some(tab) = self.tabs.get_mut(self.active) {
                let locked = tab
                    .session
                    .term
                    .try_lock()
                    .ok()
                    .map(|term| (term.voice_ui_busy(), term.composer_prompt_text()));
                if let Some((busy, prompt)) = locked {
                    match pending.poll(now, busy, prompt.as_deref()) {
                        voice::SubmitAction::Wait => {
                            let next_poll = pending.next_poll_at(now);
                            self.pending_voice_submit = Some(pending);
                            until = until.min(next_poll);
                        }
                        voice::SubmitAction::SendEnter => {
                            let prompt_len = pending.last_prompt.as_deref().map_or(0, str::len);
                            tracing::debug!(
                                elapsed_ms = pending.started.elapsed().as_millis() as u64,
                                attempts = pending.attempts,
                                prompt_len,
                                saw_prompt_change = pending.saw_prompt_change,
                                saw_busy = pending.saw_busy,
                                "voice auto-submit enter"
                            );
                            if tab.activity.on_input(now) {
                                self.bar_dirty = true;
                            }
                            if let Err(err) = tab.session.pty.write_all(b"\r") {
                                tracing::warn!(%err, "voice auto-submit write");
                            }
                            self.mark_session_dirty();
                            let next_poll = pending.next_poll_at(now);
                            self.pending_voice_submit = Some(pending);
                            until = until.min(next_poll);
                        }
                        voice::SubmitAction::Done => {
                            tracing::debug!(
                                elapsed_ms = pending.started.elapsed().as_millis() as u64,
                                attempts = pending.attempts,
                                "voice auto-submit done"
                            );
                            self.clear_pending_voice_submit();
                        }
                    }
                } else {
                    // Never treat a missed lock as a vanished composer.
                    self.pending_voice_submit = Some(pending);
                    until = until.min(now + Duration::from_millis(25));
                }
            }
        }
        if let Some(session) = &mut self.voice {
            let tab_id = session.tab_id;
            let (pulse, redraw_pill) = session.tick(now);
            let next_wake = session.next_wake();
            if let Some(bytes) = pulse
                && let Some(tab) = self.tabs.iter().find(|t| t.id == tab_id)
            {
                let _ = tab.session.pty.write_all(bytes);
            }
            if redraw_pill && self.window_focused && !self.window_occluded {
                self.voice_dirty = true;
                if self.has_ping_pong_tab() {
                    self.status_anim_dirty = true;
                }
                self.redraw();
            }
            until = until.min(next_wake);
        }
        if let Some((_, _, at)) = self.copy_feedback {
            if now >= at {
                self.copy_feedback = None;
                self.blocks_dirty = true;
                self.redraw();
            } else {
                until = until.min(at);
            }
        }
        if let Some((at, url)) = self.pending_link.clone() {
            if now >= at {
                self.pending_link = None;
                self.open_target(&url);
            } else {
                until = until.min(at);
            }
        }
        for tab in &mut self.tabs {
            if let Some((_, at)) = &tab.pending_cmd {
                if now >= *at {
                    if let Some((cmd, _)) = tab.pending_cmd.take() {
                        let line = format!(" {cmd}\r");
                        if let Err(err) = tab.session.pty.write_all(line.as_bytes()) {
                            tracing::warn!(%err, "resume command write");
                        }
                    }
                } else {
                    until = until.min(*at);
                }
            }
        }
        if let Some(since) = self.session_dirty_since {
            let due = since + SESSION_SAVE_DEBOUNCE;
            if now >= due {
                self.flush_session(false);
            } else {
                until = until.min(due);
            }
        }
        // Promptly settle quiet heuristic working tabs without waiting for the 1 s agent poll.
        if let Some(next_settle) = self.tabs.iter().filter_map(|tab| tab.activity.next_settle()).min() {
            if now >= next_settle {
                self.settle_tabs(now);
            } else {
                until = until.min(next_settle);
            }
        }
        // Drive the ping-pong bar ONLY while at least one tab is working, the tab bar is shown,
        // and the window is focused and visible. Wayland never delivers Occluded(true), so
        // gating on window_focused prevents invisible full-surface redraws while the
        // user is in GNOME Overview, Alt+Tab, or another app.
        // While voice is recording, coalesce status bar animation into the pill's 15 FPS tick
        // to avoid extra blurred full-surface Wayland redraws.
        if self.voice.is_none()
            && self.window_focused
            && !self.window_occluded
            && !self.tabs.is_empty()
            && self.has_ping_pong_tab()
        {
            match self.status_anim_at {
                Some(at) if now >= at => {
                    let next = next_status_anim(at, now);
                    self.status_anim_at = Some(next);
                    self.status_anim_dirty = true;
                    self.redraw();
                    until = until.min(next);
                }
                Some(at) => until = until.min(at),
                None => {
                    let next = now + STATUS_ANIM_TICK;
                    self.status_anim_at = Some(next);
                    until = until.min(next);
                }
            }
        } else {
            self.status_anim_at = None;
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(until));
    }
}

pub fn run() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let ui = Ui::load();
    let session_store = SessionStore::new();
    let no_restore = session::restore_disabled_by_env_or_args();
    let (boot_recovery, closed_tabs) = if no_restore {
        (BootRecovery::None, ClosedStack::default())
    } else {
        session_store.recover_on_boot(ui.restore)
    };
    let (initial_win_size, initial_maximized) = match &boot_recovery {
        BootRecovery::AutoRestore { snapshot, .. } => {
            (snapshot.win_w.zip(snapshot.win_h), snapshot.maximized)
        }
        _ => (None, false),
    };
    let font_size = ui.size;
    let vsync = std::env::var("RUSTTY_VSYNC").map(|value| value != "0").unwrap_or(true);
    let face = match ui.font_path() {
        Some(path) => Face::load_file(path, font_size).or_else(|_| Face::load(font_size))?,
        None => Face::load(font_size)?,
    };
    let mut atlas = Atlas::new(face.cell_w(), face.cell_h());
    atlas.warm(&face);

    let event_loop = EventLoop::<Wake>::with_user_event().build().context("event loop")?;
    let proxy = event_loop.create_proxy();
    #[cfg(target_os = "linux")]
    let notifier = {
        let notify_proxy = proxy.clone();
        Notifier::start(move |tab_id, token| {
            let _ = notify_proxy.send_event(Wake::ActivateTab { tab_id, token });
        })
    };
    let mut remote = {
        let remote_proxy = proxy.clone();
        RemoteServer::new(move |cmd| {
            let _ = remote_proxy.send_event(Wake::Remote(cmd));
        })
    };
    let remote_cli = std::env::args().any(|arg| arg == "--remote");
    if ui.remote || remote_cli {
        if let Err(err) = remote.start(ui.remote_port) {
            tracing::warn!(%err, "Mobile PWA server did not start");
        }
    }
    let poll_tx = start_poll_worker(proxy.clone());
    let npu = Scheduler::start();
    let mut app = App {
        tabs: Vec::new(),
        active: 0,
        next_id: 1,
        npu,
        proxy,
        window: None,
        gpu: None,
        #[cfg(target_os = "linux")]
        blur: None,
        #[cfg(target_os = "linux")]
        blur_tried: false,
        #[cfg(target_os = "macos")]
        backdrop: None,
        #[cfg(target_os = "macos")]
        title_drag: None,
        #[cfg(target_os = "linux")]
        activator: None,
        #[cfg(target_os = "linux")]
        dnd: None,
        #[cfg(target_os = "linux")]
        notifier,
        remote,
        window_focused: true,
        window_occluded: false,
        poll_tx,
        status_anim_origin: Instant::now(),
        status_anim_at: None,
        status_anim_dirty: false,
        file_drag_hover: false,
        dropped_files: Vec::new(),
        open_with: None,
        open_with_menu: None,
        open_with_layout: None,
        open_with_dirty: false,
        session_store,
        closed_tabs,
        session_dirty_since: None,
        session_flushed_clean: false,
        initial_win_size,
        initial_maximized,
        restore_banner: None,
        restore_banner_view: None,
        restore_banner_layout: None,
        restore_banner_dirty: false,
        tab_menu: None,
        tab_menu_view: None,
        tab_menu_layout: None,
        tab_menu_dirty: false,
        presented_tab: None,
        face,
        atlas,
        mods: ModifiersState::empty(),
        font_size,
        vsync,
        grid_left: 0,
        grid_pad_top: 0,
        grid_cols: 80,
        grid_rows: 24,
        bar_dirty: true,
        bar: Bar { cells: Vec::new(), spans: Vec::new(), new_tab: None, selected: 0 },
        title_bar: TitleBar {
            cells: Vec::new(),
            minimize: 0..0,
            maximize: 0..0,
            close: 0..0,
            menu: 0..0,
            menu_items: Vec::new(),
        },
        #[cfg(target_os = "macos")]
        macos_caption: String::new(),
        last_title_click: None,
        title_hover: None,
        main_menu: None,
        main_menu_view: None,
        main_menu_layout: None,
        main_menu_dirty: false,
        limits_open: false,
        limits_dirty: false,
        limits_loading: false,
        limits_selected: None,
        available_agents: limits::installed_agents(),
        limits_snap: limits::Snapshot::default(),
        limits_popover: None,
        limits_fingerprint: limits::Fingerprint::default(),
        next_limits_probe: Instant::now() + Duration::from_secs(30),
        last_limits_cmd: None,
        bar_hover: None,
        tooltip_shown: false,
        tooltip_at: None,
        tooltip_uploaded: false,
        link_cell: None,
        hover_icon: CursorIcon::Default,
        selection: None,
        selection_anchor: None,
        selecting: false,
        view_top: 0,
        autoscroll_at: None,
        selection_text: None,
        selection_stale: false,
        press_moved: false,
        press_cell: (0, 0),
        anchor_cell: (0, 0),
        last_click: None,
        pending_link: None,
        selection_dirty: false,
        clipboard: Clipboard::default(),
        key_app_cursor: false,
        key_alt: false,
        key_bracketed: false,
        panel_dirty: false,
        panel: None,
        panel_hover: None,
        confirm_close: false,
        confirm_dirty: false,
        close_dialog: None,
        exit_confirmed: false,
        next_agent_scan: Instant::now(),
        ui,
        glass_stamp: settings::config_stamp(),
        settings_section: settings::SettingsSection::Appearance,
        glass_scroll: 0,
        keys_scroll: 0,
        keymap_capture: None,
        keymap_notice: None,
        mobile_qr_mode: remote::MobileQrMode::Pair,
        mobile_copied_until: None,
        desktop: TitlebarPrefs::load(),
        cursor: None,
        wheel_frac: 0.0,
        scroll_drag: false,
        tab_drag: None,
        tab_edit: None,
        last_tab_click: None,
        label_blink_on: true,
        label_blink_at: None,
        scratch_shapes: Vec::with_capacity(32),
        scratch_tab_statuses: Vec::with_capacity(8),
        scratch_tab_agents: Vec::with_capacity(8),
        scratch_tab_robot_colors: Vec::with_capacity(8),
        next_robot_color: 0,
        copy_blocks: Vec::new(),
        copy_block_rects: Vec::new(),
        copy_hover_card: None,
        copy_hover_btn: None,
        copy_feedback: None,
        blocks_dirty: false,
        voice_composer: None,
        voice_composer_band: None,
        voice_btn_rect: None,
        voice_pill_rect: None,
        voice_stop_rect: None,
        voice_btn_hot: false,
        voice_stop_hot: false,
        voice: None,
        voice_dirty: false,
        voice_pill_text_key: None,
        voice_ptt_arm: None,
        pending_voice_submit: None,
        search: None,
        search_view: None,
        search_layout: None,
        search_dirty: false,
        scrolled_up: false,
        scroll_bottom_rect: None,
        scroll_bottom_hot: false,
    };
    match boot_recovery {
        BootRecovery::AutoRestore {
            snapshot,
            source_files,
        } => {
            app.session_store.consume_files(&source_files);
            app.restore_snapshot_tabs(&snapshot, false);
            if app.tabs.is_empty() {
                app.open_tab().context("opening the pty")?;
            }
            app.flush_session(false);
        }
        BootRecovery::PromptBanner {
            snapshot,
            crashed_windows,
            source_files,
        } => {
            app.open_tab().context("opening the pty")?;
            app.restore_banner = Some(RestoreBanner {
                snapshot,
                crashed_windows,
                source_files,
                hover: None,
            });
            app.restore_banner_dirty = true;
            app.flush_session(false);
        }
        BootRecovery::None => {
            app.open_tab().context("opening the pty")?;
            app.flush_session(false);
        }
    }
    app.refresh_limits(false);
    event_loop.run_app(&mut app).context("window loop")?;
    std::thread::sleep(Duration::from_millis(20));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        Agent, Mutex, PhysicalSize, ResizeDirection, STATUS_ANIM_TICK, Scrollbar, TabStatus, Term,
        autoscroll_velocity, bar_contains_y, bar_height, existing_file, glass_bar_height,
        next_status_anim, publish_frame, push_tab_bar_shapes, push_title_shapes, resize_edge, strip_col,
        tooltip_layout,
    };
    use crate::desktop::ButtonLayout;
    use crate::gpu::{
        GLASS_DIVIDER, GLASS_LIMITS_ICON, GLASS_SHEET, GLASS_TAB_HOVER, GLASS_TAB_STATUS,
        GLASS_TAB_STRIP, ICON_CLOSE, ICON_MENU, ICON_PLUS,
    };

    #[test]
    fn status_animation_keeps_its_cadence_after_late_wakeups() {
        let due = std::time::Instant::now();
        // A wakeup a little late does not push the following frames back.
        assert_eq!(next_status_anim(due, due + STATUS_ANIM_TICK / 4), due + STATUS_ANIM_TICK);
        // After a stall it starts over instead of firing the missed frames.
        let late = due + STATUS_ANIM_TICK * 10;
        assert_eq!(next_status_anim(due, late), late + STATUS_ANIM_TICK);
    }

    #[test]
    fn glass_bars_are_taller_than_the_text() {
        let tune = crate::settings::GlassTune::default();
        assert_eq!(glass_bar_height(1.0, 19, &tune), 44);
        assert_eq!(glass_bar_height(1.0, 30, &tune), 50);
        assert!(glass_bar_height(2.0, 38, &tune) >= bar_height(2.0, 38) + 16);
    }

    #[test]
    fn chrome_tab_bar_draws_strip_dividers_and_new_tab_button() {
        let theme = crate::color::theme(0);
        let titles = vec!["alpha".to_string(), "beta".to_string(), "gamma".to_string()];
        let bar = crate::tabs::render_bar(&titles, &[], 1, 100, theme, true);
        let title = crate::titlebar::render("shell", None, 100, theme, false, &ButtonLayout::parse("appmenu:close"), None, true);
        let size = PhysicalSize::new(1000, 600);
        let mut shapes = Vec::new();
        push_tab_bar_shapes(&mut shapes, &bar, &[], &[], &[], false, 0.0, None, size, 40, 10, 1.0, theme, true, false);
        push_title_shapes(
            &mut shapes,
            &title,
            40,
            10,
            1.0,
            Some(crate::titlebar::TitleHit::Menu),
            false,
            false,
            theme,
            false,
        );
        // Active tab is middle (1): strip + divider after last inactive tab (before '+') + '+' button + hamburger + close.
        let kinds: Vec<u32> = shapes.iter().map(|shape| shape.kind).collect();
        assert_eq!(kinds, vec![GLASS_TAB_STRIP, GLASS_DIVIDER, GLASS_TAB_HOVER, GLASS_LIMITS_ICON, GLASS_LIMITS_ICON]);
        let [strip, divider, plus, menu_btn, close] = [shapes[0], shapes[1], shapes[2], shapes[3], shapes[4]];
        assert_eq!(strip.rect, [0.0, 560.0, 1000.0, 40.0]);
        assert_eq!(strip.icon, f32::from(bar.spans[1].start) * 10.0);
        assert_eq!(strip.lit, f32::from(bar.spans[1].end) * 10.0);
        assert!((divider.rect[0] - (f32::from(bar.spans[2].end) * 10.0 - 0.5)).abs() < 1.0);
        assert_eq!(plus.icon, ICON_PLUS);
        assert!(menu_btn.lit > 0.0 && menu_btn.icon == ICON_MENU);
        assert_eq!(close.icon, ICON_CLOSE);
        assert_eq!(close.lit, 0.0);
        assert!(title.cells.iter().all(|cell| cell.cp != u32::from('\u{00D7}')));
        assert_eq!(menu_btn.rect[1..], close.rect[1..]);
        assert!(menu_btn.rect[0] < 40.0 && menu_btn.rect[2] == menu_btn.rect[3]);
        assert!(close.rect[1] < 40.0 && close.rect[2] == close.rect[3]);
    }

    #[test]
    fn chrome_dividers_vanish_next_to_active_and_hovered_tabs() {
        let theme = crate::color::theme(0);
        let titles = vec!["alpha".to_string(), "beta".to_string(), "gamma".to_string()];
        let size = PhysicalSize::new(1000, 600);
        // Active = 0 -> divider between 1 and 2, plus divider between 2 and '+' (2 total).
        let bar = crate::tabs::render_bar(&titles, &[], 0, 100, theme, false);
        let mut shapes = Vec::new();
        push_tab_bar_shapes(&mut shapes, &bar, &[], &[], &[], false, 0.0, None, size, 36, 10, 1.0, theme, false, false);
        let dividers: Vec<_> = shapes.iter().filter(|shape| shape.kind == GLASS_DIVIDER).collect();
        assert_eq!(dividers.len(), 2);

        // Active = 2 (last tab) -> divider only between 0 and 1 (no divider before '+').
        let bar_last = crate::tabs::render_bar(&titles, &[], 2, 100, theme, false);
        let mut shapes_last = Vec::new();
        push_tab_bar_shapes(&mut shapes_last, &bar_last, &[], &[], &[], false, 0.0, None, size, 36, 10, 1.0, theme, false, false);
        let dividers_last: Vec<_> = shapes_last.iter().filter(|shape| shape.kind == GLASS_DIVIDER).collect();
        assert_eq!(dividers_last.len(), 1);

        // Tab status bars emit GLASS_TAB_STATUS semantically tinted for Done/NeedsAction/Error/Working.
        let statuses = [
            TabStatus::Done,
            TabStatus::Working { progress: None },
            TabStatus::Idle,
        ];
        let agents = [Some(Agent::Claude), Some(Agent::Codex), Some(Agent::Antigravity)];
        let mut shapes_status = Vec::new();
        push_tab_bar_shapes(
            &mut shapes_status,
            &bar_last,
            &statuses,
            &agents,
            &[],
            false,
            0.42,
            None,
            size,
            36,
            10,
            1.0,
            theme,
            true,
            false,
        );
        let status_shapes: Vec<_> = shapes_status
            .iter()
            .filter(|shape| shape.kind == GLASS_TAB_STATUS)
            .collect();
        assert_eq!(status_shapes.len(), 2);
        assert_eq!(status_shapes[0].icon, 0.0); // Done (static full bar, green)
        assert!((status_shapes[0].tint[1] - (0xC5 as f32 / 255.0)).abs() < 1e-4);
        assert_eq!(status_shapes[1].icon, 1.0); // Working ping-pong
        assert!((status_shapes[1].lit - 0.42).abs() < 1e-4);
        assert!((status_shapes[1].tint[2] - f32::from(Agent::Codex.color().b) / 255.0).abs() < 1e-4);
        // Working/attention lights stay strictly inside their Chrome tab bounds (no outside pill overflow or extra dots).
        assert!(!shapes_status.iter().any(|shape| shape.kind == crate::gpu::GLASS_DOT));
        let tab1_x0 = f32::from(bar_last.spans[1].start) * 10.0;
        let tab1_x1 = f32::from(bar_last.spans[1].end) * 10.0;
        assert!(status_shapes[1].rect[0] >= tab1_x0);
        assert!(status_shapes[1].rect[0] + status_shapes[1].rect[2] <= tab1_x1);
        assert_eq!(status_shapes[1].rect[1] + status_shapes[1].rect[3], 600.0 - 4.0);

        // Tooltip stays inside the window and sits above the bottom bar.
        let tip = crate::tabs::render_tooltip("Full tab title for hover card", 60, 1, theme).expect("tip");
        let (rect, tx, ty) = tooltip_layout(&tip, size, 36, (10.0, 20.0), 1.0);
        assert!(rect[0] >= 8.0);
        assert!(rect[1] + rect[3] < 600.0 - 36.0);
        assert!(tx > rect[0] && ty > rect[1]);
    }

    #[test]
    fn glass_dialog_cells_turn_see_through_over_a_sheet_with_a_red_close_button() {
        let theme = crate::color::theme(0);
        let mut dialog = crate::confirm::render(80, 24, theme, 3).expect("dialog");
        dialog.set_background(theme.bg.pack());
        assert!(dialog.cells.iter().all(|cell| cell.bg == theme.bg.pack()));
        let buttons: Vec<_> = dialog.buttons().collect();
        assert_eq!(buttons.len(), 2);
        assert!(buttons.iter().any(|(_, _, choice)| *choice == crate::confirm::Choice::Close));
        let rect = (dialog.origin_col, dialog.origin_row, dialog.cols, dialog.rows);
        let shape = super::sheet(rect, (12.0, 50.0), (10.0, 20.0), 8.0, 1.0, theme, 0.94, 14.0);
        assert_eq!(shape.kind, GLASS_SHEET);
        assert_eq!(shape.rect[0], 12.0 + f32::from(dialog.origin_col) * 10.0 - 8.0);
        assert_eq!(shape.rect[2], f32::from(dialog.cols) * 10.0 + 16.0);
        assert_eq!(shape.radius, 14.0);
        assert!((shape.tint[3] - 0.94).abs() < 1e-6);
    }

    #[test]
    fn all_modals_share_unified_sheet_style_and_theme_tint() {
        let theme = crate::color::theme(crate::color::theme_index("sea"));
        let tune = crate::settings::GlassTune::default();

        // 1. Close/rename dialog sheet
        let dialog_shape = super::sheet((10, 4, 40, 8), (0.0, 0.0), (10.0, 20.0), 8.0, 1.0, theme, tune.dialog, tune.radius);
        // 2. Settings / menu / restore banner card
        let menu_shape = super::modal_card([20.0, 30.0, 320.0, 180.0], tune.radius, 1.0, theme, true, tune.dialog);
        // 3. AI Limits popover card
        let snap = crate::limits::Snapshot::default();
        let pop = crate::limits::render_popover(100, 36, theme, &snap, None, None, false, None).expect("popover");
        let mut limits_shapes = Vec::new();
        super::push_limits_shapes(&mut limits_shapes, &pop, (0.0, 0.0), (10.0, 20.0), 1.0, theme, true, false, &tune);
        let limits_card = limits_shapes[0];

        for shape in [dialog_shape, menu_shape, limits_card] {
            assert_eq!(shape.kind, GLASS_SHEET);
            assert_eq!(shape.radius, tune.radius);
            assert_eq!(shape.tint, dialog_shape.tint);
            assert!(shape.lit > 0.5);
        }

        // Opaque mode stays opaque (alpha 1.0) with glass sheen off (lit == 0.0).
        let opaque_card = super::modal_card([20.0, 30.0, 320.0, 180.0], tune.radius, 1.0, theme, false, tune.dialog);
        assert_eq!(opaque_card.kind, GLASS_SHEET);
        assert!((opaque_card.tint[3] - 1.0).abs() < 1e-6);
        assert_eq!(opaque_card.lit, 0.0);
    }

    #[test]
    fn synchronized_pet_replacement_keeps_the_complete_frame_visible() {
        let frames = Mutex::new(super::FrameSlot::default());
        let mut term = Term::new(20, 8);
        term.advance(
            "\x1b[4;1H\x1b[48;2;45;47;51m\x1b[1m›\x1b[22m           \x1b[0m\x1b[4;3H".as_bytes(),
        );
        term.advance(b"\x1b_Ga=T,f=32,s=1,v=1,i=49374,c=4,r=5,q=2,C=1;/wAA/w==\x1b\\");
        assert!(publish_frame(&mut term, &frames));

        term.advance(
            b"\x1b[?2026h\x1b7\x1b[2;9H\x1b]2;New subject\x07\x1b_Ga=d,d=I,i=49374,q=2;\x1b\\",
        );
        assert!(publish_frame(&mut term, &frames));
        let previous = frames.lock().unwrap().take().unwrap();
        assert!(!previous.suspended);
        assert_eq!(previous.title, "New subject");
        assert_eq!(previous.cursor, Some((2, 3)));
        assert_eq!(previous.composer, Some([0, 3, 12, 4]));
        assert_eq!(previous.images[0].image.rgba, [255, 0, 0, 255]);

        term.advance(b"\x1b_Ga=T,f=32,s=1,v=1,i=49374,c=4,r=5,q=2,C=1;AAD//w==\x1b\\");
        assert!(!publish_frame(&mut term, &frames));
        term.advance(b"\x1b8\x1b[?2026l");
        assert!(publish_frame(&mut term, &frames));
        let current = frames.lock().unwrap().take().unwrap();
        assert_eq!(current.cursor, previous.cursor);
        assert_eq!(current.composer, previous.composer);
        assert!(!current.full && !current.content_changed && current.rows_dirty.is_empty());
        assert_eq!(current.images.len(), 1);
        assert_eq!(current.images[0].image.rgba, [0, 0, 255, 255]);
    }

    #[test]
    fn coalesced_updates_keep_pending_rows_and_the_latest_cursor() {
        let frames = Mutex::new(super::FrameSlot::default());
        let mut term = Term::new(20, 8);
        term.snapshot();

        term.advance(b"\x1b[2;1HA\x1b]2;First update\x07");
        assert!(publish_frame(&mut term, &frames));
        term.advance(b"\x1b[4;1HB\x1b[?25l");
        assert!(publish_frame(&mut term, &frames));

        let frame = frames.lock().unwrap().take().unwrap();
        assert_eq!(frame.title, "First update");
        assert_eq!(frame.cursor, None);
        assert!(!frame.full);
        let rows: Vec<_> = frame.rows_dirty.iter().map(|(row, cells)| (*row, cells[0].cp)).collect();
        assert_eq!(rows, [(1, u32::from('A')), (3, u32::from('B'))]);
    }

    #[test]
    fn bottom_bar_scales_and_uses_its_full_height_for_clicks() {
        assert_eq!(bar_height(1.0, 19), 32);
        assert_eq!(bar_height(2.0, 38), 64);
        assert_eq!(bar_height(1.0, 40), 40);
        assert!(!bar_contains_y(700, 32, 667.9));
        assert!(bar_contains_y(700, 32, 668.0));
        assert!(bar_contains_y(700, 32, 699.9));
        assert!(!bar_contains_y(700, 32, 700.0));
    }

    #[test]
    fn scrollbar_reaches_the_window_edge_and_stops_at_the_chrome() {
        let scroll = Scrollbar::new(PhysicalSize::new(2560, 1408), 32, 32, 1.0, true);
        assert_eq!(scroll.track(), 2556..2560);
        assert_eq!(scroll.hit(2559.0, 32.0), Some(0.0));
        assert_eq!(scroll.hit(2559.0, 704.0), Some(0.5));
        assert!(scroll.hit(2559.0, 1375.0).is_some());
        assert_eq!(scroll.hit(2559.0, 1376.0), None);
        assert_eq!(scroll.hit(2551.0, 704.0), None);
        assert_eq!(strip_col(2559.0, 13, 196), 195);
    }

    #[test]
    fn floating_scrollbar_leaves_room_to_resize() {
        let size = PhysicalSize::new(2200, 1400);
        let scroll = Scrollbar::new(size, 64, 64, 2.0, false);
        assert_eq!(scroll.track(), 2176..2184);
        assert_eq!(scroll.hit(2183.0, 700.0), Some(0.5));
        assert_eq!(resize_edge(2183.0, 700.0, size, 2.0), None);
        assert_eq!(scroll.hit(2199.0, 700.0), None);
        assert_eq!(resize_edge(2199.0, 700.0, size, 2.0), Some(ResizeDirection::East));
    }

    #[test]
    fn resize_edge_covers_all_eight_directions() {
        let size = PhysicalSize::new(1100, 700);
        assert_eq!(resize_edge(550.0, 350.0, size, 1.0), None);
        assert_eq!(resize_edge(550.0, 2.0, size, 1.0), Some(ResizeDirection::North));
        assert_eq!(resize_edge(550.0, 696.0, size, 1.0), Some(ResizeDirection::South));
        assert_eq!(resize_edge(2.0, 350.0, size, 1.0), Some(ResizeDirection::West));
        assert_eq!(resize_edge(1096.0, 350.0, size, 1.0), Some(ResizeDirection::East));
        assert_eq!(resize_edge(6.0, 6.0, size, 1.0), Some(ResizeDirection::NorthWest));
        assert_eq!(resize_edge(1094.0, 6.0, size, 1.0), Some(ResizeDirection::NorthEast));
        assert_eq!(resize_edge(10.0, 690.0, size, 1.0), Some(ResizeDirection::SouthWest));
        assert_eq!(resize_edge(1090.0, 690.0, size, 1.0), Some(ResizeDirection::SouthEast));
    }

    #[test]
    fn autoscroll_triggers_past_edges_and_gently_inside_edge_band_after_move() {
        // Middle of the grid never autoscrolls.
        assert_eq!(autoscroll_velocity(200.0, 40.0, 540.0, 20.0, true), 0);
        // Clicking near an edge without moving never triggers edge-band autoscroll.
        assert_eq!(autoscroll_velocity(44.0, 40.0, 540.0, 20.0, false), 0);
        assert_eq!(autoscroll_velocity(536.0, 40.0, 540.0, 20.0, false), 0);
        // Dragging into the edge band scrolls gently (1 line/tick).
        assert_eq!(autoscroll_velocity(44.0, 40.0, 540.0, 20.0, true), 1);
        assert_eq!(autoscroll_velocity(536.0, 40.0, 540.0, 20.0, true), -1);
        // Dragging past the edge ramps speed up to 10 lines/tick.
        assert!(autoscroll_velocity(0.0, 40.0, 540.0, 20.0, true) >= 3);
        assert!(autoscroll_velocity(580.0, 40.0, 540.0, 20.0, true) <= -3);
        assert_eq!(autoscroll_velocity(-400.0, 40.0, 540.0, 20.0, true), 10);
        assert_eq!(autoscroll_velocity(980.0, 40.0, 540.0, 20.0, true), -10);
    }

    #[test]
    fn relative_path_resolves_inside_the_shell_directory() {
        let dir = std::env::temp_dir().join(format!("rustty-open-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("nota.txt"), "ok").unwrap();
        let found = existing_file("nota.txt", &dir).expect("file");
        assert_eq!(found, dir.join("nota.txt").canonicalize().unwrap());
        assert!(existing_file("ausente.txt", &dir).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn publish_frame_delivers_scrolled_search_viewport_and_active_highlight() {
        let mut term = Term::new(20, 4);
        term.advance(b"alvo antigo\r\n");
        for i in 1..20 {
            term.advance(format!("linha {i}\r\n").as_bytes());
        }
        term.advance(b"fim");
        let frames = Mutex::new(super::FrameSlot::default());
        assert!(super::publish_frame(&mut term, &frames));
        let _ = frames.lock().unwrap().take();

        let matches = term.search("alvo", false);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].start, (0, 0));

        term.set_search_highlights(matches, Some(0));
        term.scroll_to_line(0);
        assert!(super::publish_frame(&mut term, &frames));

        let snap = frames.lock().unwrap().take().expect("published search frame");
        assert_eq!(snap.view_top, 0, "frame must scroll to matched line");
        assert!(snap.cells[0].flags & crate::cell::SEARCH_ACTIVE != 0);
        assert!(snap.cells[3].flags & crate::cell::SEARCH_ACTIVE != 0);
    }
}
