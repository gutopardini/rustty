//! Embedded Mobile PWA remote companion: Tailscale HTTPS + REST/WebSocket + Web Push.
//!
//! When disabled (default), the PTY reader loop performs a single relaxed atomic load
//! (`RemoteHub::is_enabled`) with zero allocations, locks, or background sockets.

pub mod http;
pub mod push;
pub mod qr;
pub mod tailscale;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use p256::elliptic_curve::rand_core::{OsRng, RngCore};
use serde::{Deserialize, Serialize};

use crate::agent::Agent;
use crate::pty::Pty;
use crate::term::Term;

/// Bounded per-WebSocket-client queue so slow phones never block `pty_loop`.
const WS_QUEUE_CAPACITY: usize = 128;

pub const DEFAULT_PORT: u16 = 7681;

/// Commands sent from remote HTTP/WebSocket handlers back to the winit event loop.
#[derive(Clone, Debug)]
pub enum RemoteCommand {
    OpenTab {
        agent: Option<Agent>,
        cwd: Option<PathBuf>,
    },
    CloseTab {
        tab_id: u64,
    },
    FocusTab {
        tab_id: u64,
    },
    TabInput {
        tab_id: u64,
    },
    StatusChanged,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RemoteTabInfo {
    pub id: u64,
    pub index: usize,
    pub title: String,
    pub agent: Option<String>,
    pub agent_color: Option<String>,
    pub cwd: Option<String>,
    /// `"idle"`, `"working"`, or `"attention"`.
    pub status: String,
    pub progress: Option<u8>,
    pub active: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RemoteLimitInfo {
    pub id: String,
    pub label: String,
    pub percent: u8,
    pub color: String,
    pub hint: Option<String>,
    pub sub_percent: Option<u8>,
    pub sub_label: Option<String>,
    pub agent: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RemoteAvailableAgent {
    pub id: String,
    pub label: String,
    pub color: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RemoteStateSnapshot {
    pub host: String,
    pub tabs: Vec<RemoteTabInfo>,
    pub limits: Vec<RemoteLimitInfo>,
    #[serde(default)]
    pub available_agents: Vec<RemoteAvailableAgent>,
    pub vapid_public_key: String,
    pub push_subscribers: usize,
}

#[derive(Clone, Debug)]
pub enum WsEvent {
    State(Arc<String>),
    Screen(Arc<String>),
    Alert { tab_id: u64, summary: String, body: String },
}

pub(crate) struct TabRemoteHandle {
    pub pty: Arc<Pty>,
    pub term: Arc<Mutex<Term>>,
    pub rev: u64,
}

struct WsClient {
    id: u64,
    subscribed_tab: Option<u64>,
    tx: mpsc::SyncSender<WsEvent>,
}

struct HubInner {
    token: String,
    state: RemoteStateSnapshot,
    state_json: Arc<String>,
    tabs: HashMap<u64, TabRemoteHandle>,
    clients: Vec<WsClient>,
    tailscale: tailscale::TailscaleInfo,
    local_port: u16,
    serve_active: bool,
    fallback_bound: Option<String>,
    checking: bool,
    skip_https: bool,
    polling_enable: bool,
}

/// Shared lock-safe state between the winit event loop, PTY readers, and remote HTTP/WS server.
pub struct RemoteHub {
    enabled: AtomicBool,
    next_client_id: AtomicU64,
    inner: Mutex<HubInner>,
    push: push::PushService,
    on_command: Arc<dyn Fn(RemoteCommand) + Send + Sync>,
}

impl RemoteHub {
    pub fn new(
        state_dir: PathBuf,
        on_command: impl Fn(RemoteCommand) + Send + Sync + 'static,
    ) -> Arc<Self> {
        let _ = push::create_private_dir(&state_dir);
        let token = load_or_create_token(&state_dir);
        let cb: Arc<dyn Fn(RemoteCommand) + Send + Sync> = Arc::new(on_command);
        let push_cb = Arc::clone(&cb);
        let push = push::PushService::open(state_dir, move || {
            push_cb(RemoteCommand::StatusChanged);
        });
        let host = hostname();
        let initial = RemoteStateSnapshot {
            host,
            tabs: Vec::new(),
            limits: Vec::new(),
            available_agents: Vec::new(),
            vapid_public_key: push.public_key().to_string(),
            push_subscribers: push.subscriber_count(),
        };
        let state_json = Arc::new(serialize_state_event(&initial));
        Arc::new(Self {
            enabled: AtomicBool::new(false),
            next_client_id: AtomicU64::new(1),
            inner: Mutex::new(HubInner {
                token,
                state: initial,
                state_json,
                tabs: HashMap::new(),
                clients: Vec::new(),
                tailscale: tailscale::TailscaleInfo::default(),
                local_port: DEFAULT_PORT,
                serve_active: false,
                fallback_bound: None,
                checking: false,
                skip_https: false,
                polling_enable: false,
            }),
            push,
            on_command: cb,
        })
    }

    #[cfg(test)]
    pub fn for_test(
        state_dir: PathBuf,
        on_command: impl Fn(RemoteCommand) + Send + Sync + 'static,
    ) -> Arc<Self> {
        let token = "test-token-0123456789abcdefghijk".to_string();
        let push = push::PushService::for_test(state_dir);
        let initial = RemoteStateSnapshot {
            host: "test-host".to_string(),
            tabs: Vec::new(),
            limits: Vec::new(),
            available_agents: Vec::new(),
            vapid_public_key: push.public_key().to_string(),
            push_subscribers: 0,
        };
        let state_json = Arc::new(serialize_state_event(&initial));
        Arc::new(Self {
            enabled: AtomicBool::new(true),
            next_client_id: AtomicU64::new(1),
            inner: Mutex::new(HubInner {
                token,
                state: initial,
                state_json,
                tabs: HashMap::new(),
                clients: Vec::new(),
                tailscale: tailscale::TailscaleInfo::default(),
                local_port: 0,
                serve_active: false,
                fallback_bound: None,
                checking: false,
                skip_https: false,
                polling_enable: false,
            }),
            push,
            on_command: Arc::new(on_command),
        })
    }

    #[inline]
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Release);
    }

    pub fn check_token(&self, candidate: &str) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        constant_time_eq(guard.token.as_bytes(), candidate.trim().as_bytes())
    }

    pub fn token(&self) -> String {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).token.clone()
    }

    pub fn rotate_token(&self, state_dir: &std::path::Path) -> String {
        let next = generate_token();
        let _ = push::write_private_atomic(&state_dir.join("token"), next.as_bytes());
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.token = next.clone();
        // Disconnect all existing WebSocket sessions by clearing them on rotate.
        guard.clients.clear();
        next
    }

    pub fn register_tab(&self, tab_id: u64, pty: Arc<Pty>, term: Arc<Mutex<Term>>) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.tabs.insert(
            tab_id,
            TabRemoteHandle { pty, term, rev: 1 },
        );
    }

    pub fn unregister_tab(&self, tab_id: u64) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.tabs.remove(&tab_id);
        for client in &mut guard.clients {
            if client.subscribed_tab == Some(tab_id) {
                client.subscribed_tab = None;
            }
        }
    }

    /// Marks a tab's parsed `Term` grid as updated for subscribed mobile clients.
    /// Zero lock/allocation cost when remote mode is disabled.
    #[inline]
    pub fn notify_tab_output(&self, tab_id: u64) {
        if !self.is_enabled() {
            return;
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tab) = guard.tabs.get_mut(&tab_id) {
            tab.rev = tab.rev.wrapping_add(1);
        }
    }

    pub(crate) fn tab_rev(&self, tab_id: u64) -> Option<u64> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.tabs.get(&tab_id).map(|t| t.rev)
    }

    pub fn update_state(&self, mut snap: RemoteStateSnapshot) {
        snap.vapid_public_key = self.push.public_key().to_string();
        snap.push_subscribers = self.push.subscriber_count();
        let event = Arc::new(serialize_state_event(&snap));
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.state = snap;
        guard.state_json = Arc::clone(&event);
        if self.is_enabled() {
            guard.clients.retain(|client| {
                match client.tx.try_send(WsEvent::State(Arc::clone(&event))) {
                    Ok(()) | Err(mpsc::TrySendError::Full(_)) => true,
                    Err(mpsc::TrySendError::Disconnected(_)) => false,
                }
            });
        }
    }

    pub fn state_snapshot(&self) -> RemoteStateSnapshot {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.state.push_subscribers = self.push.subscriber_count();
        guard.state.vapid_public_key = self.push.public_key().to_string();
        guard.state.clone()
    }

    pub fn state_event_json(&self) -> Arc<String> {
        Arc::clone(&self.inner.lock().unwrap_or_else(|e| e.into_inner()).state_json)
    }

    pub fn tab_screen(&self, tab_id: u64) -> Option<(u16, u16, u64, String, String)> {
        let (term_arc, rev) = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let tab = guard.tabs.get(&tab_id)?;
            (Arc::clone(&tab.term), tab.rev)
        };
        let (cols, rows, html, text) = {
            let term = term_arc.lock().unwrap_or_else(|e| e.into_inner());
            (
                term.cols(),
                term.rows(),
                term.render_remote_html(120),
                term.recent_text(160),
            )
        };
        Some((cols, rows, rev, html, text))
    }

    pub fn send_input(&self, tab_id: u64, data: &[u8]) -> Result<(), String> {
        if data.is_empty() {
            return Ok(());
        }
        let pty = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let tab = guard
                .tabs
                .get(&tab_id)
                .ok_or_else(|| "tab not found".to_string())?;
            Arc::clone(&tab.pty)
        };
        pty.write_all(data).map_err(|err| err.to_string())?;
        (self.on_command)(RemoteCommand::TabInput { tab_id });
        Ok(())
    }

    pub fn is_agent_available(&self, agent: Agent) -> bool {
        let target_id = agent_id(agent);
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.state.available_agents.iter().any(|a| a.id == target_id)
    }

    pub fn emit_command(&self, cmd: RemoteCommand) {
        (self.on_command)(cmd);
    }

    pub fn notify_alert(&self, tab_id: u64, summary: String, body: String) {
        if !self.is_enabled() {
            return;
        }
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.clients.retain(|client| {
                match client.tx.try_send(WsEvent::Alert {
                    tab_id,
                    summary: summary.clone(),
                    body: body.clone(),
                }) {
                    Ok(()) | Err(mpsc::TrySendError::Full(_)) => true,
                    Err(mpsc::TrySendError::Disconnected(_)) => false,
                }
            });
        }
        self.push.notify(tab_id, summary, body);
    }

    pub fn send_test_push(&self) {
        let host = self.inner.lock().unwrap_or_else(|e| e.into_inner()).state.host.clone();
        self.push.notify(
            0,
            format!("Rustty · {host}"),
            "Push notifications are active on this device.".to_string(),
        );
    }

    pub fn subscribe_push(&self, sub: push::PushSubscription) -> Result<usize, String> {
        let count = self.push.subscribe(sub)?;
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.state.push_subscribers = count;
            guard.state_json = Arc::new(serialize_state_event(&guard.state));
        }
        (self.on_command)(RemoteCommand::StatusChanged);
        Ok(count)
    }

    pub fn unsubscribe_push(&self, endpoint: &str) -> Result<usize, String> {
        let count = self.push.unsubscribe(endpoint)?;
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.state.push_subscribers = count;
            guard.state_json = Arc::new(serialize_state_event(&guard.state));
        }
        (self.on_command)(RemoteCommand::StatusChanged);
        Ok(count)
    }

    pub fn push_subscriber_count(&self) -> usize {
        self.push.subscriber_count()
    }

    pub(crate) fn add_ws_client(&self) -> (u64, mpsc::Receiver<WsEvent>) {
        let id = self.next_client_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::sync_channel(WS_QUEUE_CAPACITY);
        let state_event = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.clients.push(WsClient {
                id,
                subscribed_tab: None,
                tx,
            });
            Arc::clone(&guard.state_json)
        };
        let _ = self.send_ws_direct(id, WsEvent::State(state_event));
        (id, rx)
    }

    pub(crate) fn remove_ws_client(&self, client_id: u64) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.clients.retain(|c| c.id != client_id);
    }

    pub(crate) fn subscribe_ws_tab(&self, client_id: u64, tab_id: u64) -> Option<u64> {
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(client) = guard.clients.iter_mut().find(|c| c.id == client_id) {
                client.subscribed_tab = Some(tab_id);
            }
        }
        let (cols, rows, rev, html, text) = self.tab_screen(tab_id)?;
        let payload = serde_json::json!({
            "type": "screen",
            "tab_id": tab_id,
            "cols": cols,
            "rows": rows,
            "html": html,
            "text": text,
        })
        .to_string();
        let _ = self.send_ws_direct(client_id, WsEvent::Screen(Arc::new(payload)));
        Some(rev)
    }

    fn send_ws_direct(&self, client_id: u64, event: WsEvent) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(client) = guard.clients.iter().find(|c| c.id == client_id) else {
            return false;
        };
        client.tx.try_send(event).is_ok()
    }

    pub(crate) fn set_tailscale_status(
        &self,
        info: tailscale::TailscaleInfo,
        local_port: u16,
        serve_active: bool,
        fallback_bound: Option<String>,
    ) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.tailscale = info;
        guard.local_port = local_port;
        guard.serve_active = serve_active;
        if fallback_bound.is_some() {
            guard.fallback_bound = fallback_bound;
        } else if serve_active {
            guard.fallback_bound = None;
        }
        guard.checking = false;
        if serve_active {
            guard.skip_https = false;
            guard.polling_enable = false;
        }
    }

    pub(crate) fn set_checking(&self, checking: bool) {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).checking = checking;
    }

    pub(crate) fn set_polling_enable(&self, polling: bool) {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).polling_enable = polling;
    }

    pub(crate) fn set_skip_https(&self, skip: bool) {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).skip_https = skip;
    }

    pub fn status(&self) -> RemoteStatus {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let base_url = if let Some(https) = &guard.tailscale.serve_https_url {
            https.clone()
        } else if let Some(ip) = &guard.fallback_bound {
            format!("http://{ip}:{}", guard.local_port)
        } else if let Some(ip) = &guard.tailscale.ipv4 {
            format!("http://{ip}:{}", guard.local_port)
        } else {
            format!("http://127.0.0.1:{}", guard.local_port)
        };
        let mode_label = if guard.tailscale.serve_https_url.is_some() {
            "Tailscale HTTPS".to_string()
        } else if guard.fallback_bound.is_some() {
            "HTTP fallback (no Push)".to_string()
        } else {
            "Local only".to_string()
        };
        let pairing_url = format!("{base_url}/#t={}", guard.token);
        let step = if !self.is_enabled() {
            WizardStep::Off
        } else if guard.checking {
            WizardStep::Checking
        } else if guard.tailscale.serve_https_url.is_some() || guard.skip_https {
            WizardStep::Ready
        } else if !guard.tailscale.installed {
            WizardStep::InstallTailscale
        } else if !guard.tailscale.running {
            WizardStep::ConnectTailscale
        } else if let Some(cmd) = &guard.tailscale.serve_operator_cmd {
            WizardStep::NeedsOperator {
                command: cmd.clone(),
            }
        } else if let Some(url) = &guard.tailscale.serve_enable_url {
            WizardStep::EnableServe { url: url.clone() }
        } else if let Some(err) = &guard.tailscale.serve_error {
            WizardStep::ServeError {
                message: err.clone(),
            }
        } else {
            WizardStep::Ready
        };
        let enable_url = guard.tailscale.serve_enable_url.clone();
        let hint = guard.tailscale.serve_error.clone().or_else(|| {
            if !guard.tailscale.running {
                Some("Start Tailscale for phone access".to_string())
            } else {
                None
            }
        });
        RemoteStatus {
            running: self.is_enabled(),
            step,
            polling_enable: guard.polling_enable,
            mode_label,
            base_url,
            pairing_url,
            enable_url,
            mobile_peers_total: guard.tailscale.mobile_peers_total,
            mobile_peers_online: guard.tailscale.mobile_peers_online,
            push_subscribers: self.push.subscriber_count(),
            hint,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MobileQrMode {
    #[default]
    Pair,
    AndroidStore,
    IosStore,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WizardStep {
    Off,
    Checking,
    InstallTailscale,
    ConnectTailscale,
    NeedsOperator { command: String },
    EnableServe { url: String },
    ServeError { message: String },
    Ready,
}

#[derive(Clone, Debug)]
pub struct RemoteStatus {
    pub running: bool,
    pub step: WizardStep,
    pub polling_enable: bool,
    pub mode_label: String,
    pub base_url: String,
    pub pairing_url: String,
    pub enable_url: Option<String>,
    pub mobile_peers_total: usize,
    pub mobile_peers_online: usize,
    pub push_subscribers: usize,
    pub hint: Option<String>,
}

/// Lifecycle controller for the background HTTP/WS server and Tailscale Serve hook.
pub struct RemoteServer {
    hub: Arc<RemoteHub>,
    state_dir: PathBuf,
    stop: Option<Arc<AtomicBool>>,
    poll_stop: Option<Arc<AtomicBool>>,
    threads: Vec<JoinHandle<()>>,
    serve_started: bool,
    https_port: u16,
    cached_qr: Option<(String, u16, u16, Vec<char>)>,
    cached_qr_slot: Option<(String, u16, u16)>,
}

impl RemoteServer {
    pub fn new(on_command: impl Fn(RemoteCommand) + Send + Sync + 'static) -> Self {
        let state_dir = remote_state_dir();
        let hub = RemoteHub::new(state_dir.clone(), on_command);
        Self {
            hub,
            state_dir,
            stop: None,
            poll_stop: None,
            threads: Vec::new(),
            serve_started: false,
            https_port: tailscale::DEFAULT_HTTPS_PORT,
            cached_qr: None,
            cached_qr_slot: None,
        }
    }

    pub fn hub(&self) -> Arc<RemoteHub> {
        Arc::clone(&self.hub)
    }

    pub fn is_running(&self) -> bool {
        self.hub.is_enabled()
    }

    pub fn start(&mut self, local_port: u16) -> Result<(), String> {
        if self.hub.is_enabled() {
            return Ok(());
        }
        let port = if local_port == 0 { DEFAULT_PORT } else { local_port };
        let stop = Arc::new(AtomicBool::new(false));
        let (listener, bound_port) = http::bind_localhost(port).map_err(|err| err.to_string())?;
        let mut threads = Vec::new();
        threads.push(http::spawn_accept_loop(
            listener,
            Arc::clone(&self.hub),
            Arc::clone(&stop),
        ));

        self.hub.set_enabled(true);
        self.hub.set_skip_https(false);
        self.hub.set_tailscale_status(
            tailscale::TailscaleInfo::default(),
            bound_port,
            false,
            None,
        );
        self.hub.set_checking(true);
        self.stop = Some(Arc::clone(&stop));
        self.threads = threads;
        self.cached_qr = None;
        self.cached_qr_slot = None;

        // Detect Tailscale and configure `tailscale serve` off the UI thread.
        self.refresh_tailscale(bound_port, stop);
        Ok(())
    }

    pub fn retry_tailscale(&mut self) {
        if !self.hub.is_enabled() {
            return;
        }
        self.cancel_enable_poll();
        let Some(stop) = self.stop.clone() else {
            return;
        };
        let port = self.hub.inner.lock().unwrap_or_else(|e| e.into_inner()).local_port;
        self.hub.set_skip_https(false);
        self.hub.set_checking(true);
        self.cached_qr = None;
        self.cached_qr_slot = None;
        self.refresh_tailscale(port, stop);
    }

    pub fn skip_https(&mut self) {
        self.cancel_enable_poll();
        let Some(stop) = self.stop.clone() else {
            return;
        };
        let (local_port, ipv4, already_bound) = {
            let guard = self.hub.inner.lock().unwrap_or_else(|e| e.into_inner());
            (
                guard.local_port,
                guard.tailscale.ipv4.clone(),
                guard.fallback_bound.is_some(),
            )
        };
        if !already_bound
            && let Some(ip) = ipv4
            && let Ok(ts_listener) = http::bind_ip(&ip, local_port)
        {
            let _ = http::spawn_accept_loop(ts_listener, Arc::clone(&self.hub), stop);
            self.hub.inner.lock().unwrap_or_else(|e| e.into_inner()).fallback_bound = Some(ip);
        }
        self.hub.set_skip_https(true);
        self.cached_qr = None;
        self.cached_qr_slot = None;
        self.hub.emit_command(RemoteCommand::StatusChanged);
    }

    /// Starts background polling after opening Tailscale's Serve approval link so the wizard
    /// automatically advances from Step 2 to Step 3 (QR + HTTPS) without manual clicks.
    pub fn start_enable_poll(&mut self) {
        if !self.hub.is_enabled() {
            return;
        }
        self.cancel_enable_poll();
        let Some(stop) = self.stop.clone() else {
            return;
        };
        let poll_stop = Arc::new(AtomicBool::new(false));
        self.poll_stop = Some(Arc::clone(&poll_stop));
        let local_port = self.hub.inner.lock().unwrap_or_else(|e| e.into_inner()).local_port;
        let hub = Arc::clone(&self.hub);
        let https_port = self.https_port;
        hub.set_polling_enable(true);
        hub.emit_command(RemoteCommand::StatusChanged);

        let _ = std::thread::Builder::new()
            .name("rustty-ts-poll".into())
            .spawn(move || {
                for _ in 0..30 {
                    for _ in 0..30 {
                        if poll_stop.load(Ordering::Acquire) || stop.load(Ordering::Acquire) {
                            hub.set_polling_enable(false);
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    match tailscale::start_serve(local_port, https_port) {
                        tailscale::ServeOutcome::Ready(url) => {
                            let mut info = tailscale::detect();
                            info.serve_https_url = Some(url);
                            info.serve_enable_url = None;
                            info.serve_operator_cmd = None;
                            info.serve_error = None;
                            hub.set_tailscale_status(info, local_port, true, None);
                            hub.emit_command(RemoteCommand::StatusChanged);
                            return;
                        }
                        tailscale::ServeOutcome::NeedsOperator { command } => {
                            let mut info = tailscale::detect();
                            info.serve_operator_cmd = Some(command);
                            info.serve_enable_url = None;
                            info.serve_error = None;
                            hub.set_tailscale_status(info, local_port, false, None);
                            hub.set_polling_enable(false);
                            hub.emit_command(RemoteCommand::StatusChanged);
                            return;
                        }
                        tailscale::ServeOutcome::NeedsEnable { .. } => {}
                        tailscale::ServeOutcome::Error(err) => {
                            let mut info = tailscale::detect();
                            info.serve_enable_url = None;
                            info.serve_operator_cmd = None;
                            info.serve_error = Some(err);
                            hub.set_tailscale_status(info, local_port, false, None);
                            hub.set_polling_enable(false);
                            hub.emit_command(RemoteCommand::StatusChanged);
                            return;
                        }
                    }
                }
                hub.set_polling_enable(false);
                hub.emit_command(RemoteCommand::StatusChanged);
            });
    }

    /// Launches native Polkit elevation (`pkexec tailscale set --operator=$USER`) on Linux
    /// and immediately enables Tailscale HTTPS Serve once authorized.
    pub fn authorize_operator(&mut self) {
        if !self.hub.is_enabled() {
            return;
        }
        self.cancel_enable_poll();
        let Some(stop) = self.stop.clone() else {
            return;
        };
        let local_port = self.hub.inner.lock().unwrap_or_else(|e| e.into_inner()).local_port;
        let hub = Arc::clone(&self.hub);
        let https_port = self.https_port;
        hub.set_skip_https(false);
        hub.set_checking(true);
        hub.emit_command(RemoteCommand::StatusChanged);

        let _ = std::thread::Builder::new()
            .name("rustty-ts-auth".into())
            .spawn(move || {
                match tailscale::authorize_operator_pkexec() {
                    Ok(()) => {
                        let mut info = tailscale::detect();
                        let mut serve_active = false;
                        let mut fallback_bound = None;
                        match tailscale::start_serve(local_port, https_port) {
                            tailscale::ServeOutcome::Ready(url) => {
                                info.serve_https_url = Some(url);
                                info.serve_enable_url = None;
                                info.serve_operator_cmd = None;
                                info.serve_error = None;
                                serve_active = true;
                            }
                            tailscale::ServeOutcome::NeedsOperator { command } => {
                                info.serve_operator_cmd = Some(command);
                            }
                            tailscale::ServeOutcome::NeedsEnable { url, message } => {
                                info.serve_enable_url = Some(url);
                                info.serve_error = Some(message);
                            }
                            tailscale::ServeOutcome::Error(err) => {
                                info.serve_error = Some(err);
                            }
                        }
                        let has_fallback = hub
                            .inner
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .fallback_bound
                            .is_some();
                        if !serve_active
                            && !has_fallback
                            && let Some(ip) = &info.ipv4
                            && let Ok(ts_listener) = http::bind_ip(ip, local_port)
                        {
                            let _ = http::spawn_accept_loop(ts_listener, Arc::clone(&hub), stop);
                            fallback_bound = Some(ip.clone());
                        }
                        hub.set_tailscale_status(info, local_port, serve_active, fallback_bound);
                    }
                    Err(_err) => {
                        let mut info = tailscale::detect();
                        info.serve_operator_cmd = Some(tailscale::OPERATOR_CMD.to_string());
                        hub.set_tailscale_status(info, local_port, false, None);
                    }
                }
                hub.emit_command(RemoteCommand::StatusChanged);
            });
    }

    fn cancel_enable_poll(&mut self) {
        if let Some(poll_stop) = self.poll_stop.take() {
            poll_stop.store(true, Ordering::Release);
        }
        self.hub.set_polling_enable(false);
    }

    fn refresh_tailscale(&mut self, local_port: u16, stop: Arc<AtomicBool>) {
        let hub = Arc::clone(&self.hub);
        let https_port = self.https_port;
        let _ = std::thread::Builder::new()
            .name("rustty-tailscale".into())
            .spawn(move || {
                let mut info = tailscale::detect();
                let mut serve_active = false;
                let mut fallback_bound = None;
                if info.installed && info.running {
                    match tailscale::start_serve(local_port, https_port) {
                        tailscale::ServeOutcome::Ready(url) => {
                            info.serve_https_url = Some(url);
                            info.serve_enable_url = None;
                            info.serve_operator_cmd = None;
                            info.serve_error = None;
                            serve_active = true;
                        }
                        tailscale::ServeOutcome::NeedsOperator { command } => {
                            info.serve_operator_cmd = Some(command);
                            info.serve_enable_url = None;
                            info.serve_error = None;
                        }
                        tailscale::ServeOutcome::NeedsEnable { url, message } => {
                            info.serve_enable_url = Some(url);
                            info.serve_operator_cmd = None;
                            info.serve_error = Some(message);
                        }
                        tailscale::ServeOutcome::Error(err) => {
                            info.serve_enable_url = None;
                            info.serve_operator_cmd = None;
                            info.serve_error = Some(err);
                        }
                    }
                    // Keep the Tailscale IP fallback ready only if HTTPS failed.
                    let has_fallback = hub
                        .inner
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .fallback_bound
                        .is_some();
                    if !serve_active
                        && !has_fallback
                        && let Some(ip) = &info.ipv4
                        && let Ok(ts_listener) = http::bind_ip(ip, local_port)
                    {
                        let _ = http::spawn_accept_loop(
                            ts_listener,
                            Arc::clone(&hub),
                            stop,
                        );
                        fallback_bound = Some(ip.clone());
                    }
                }
                hub.set_tailscale_status(info, local_port, serve_active, fallback_bound);
                hub.emit_command(RemoteCommand::StatusChanged);
            });
    }

    pub fn stop(&mut self) {
        self.cancel_enable_poll();
        let was_running = self.hub.is_enabled();
        self.hub.set_enabled(false);
        self.hub.set_skip_https(false);
        self.hub.set_checking(false);
        if let Some(stop) = self.stop.take() {
            stop.store(true, Ordering::Release);
        }
        for handle in self.threads.drain(..) {
            let _ = handle.join();
        }
        let serve_active = {
            let mut guard = self.hub.inner.lock().unwrap_or_else(|e| e.into_inner());
            let active = guard.serve_active || self.serve_started;
            guard.serve_active = false;
            guard.fallback_bound = None;
            active
        };
        self.serve_started = false;
        self.cached_qr = None;
        self.cached_qr_slot = None;
        if was_running && serve_active {
            let https_port = self.https_port;
            let _ = std::thread::Builder::new()
                .name("rustty-ts-stop".into())
                .spawn(move || tailscale::stop_serve(https_port));
        }
    }

    pub fn rotate_token(&mut self) -> String {
        self.cached_qr = None;
        self.cached_qr_slot = None;
        self.hub.rotate_token(&self.state_dir)
    }

    pub fn status(&self) -> RemoteStatus {
        self.hub.status()
    }

    /// Refreshes mobile peer online/offline status from `tailscale status --json` off the UI thread.
    pub fn refresh_peers(&self) {
        if !self.hub.is_enabled() {
            return;
        }
        let hub = Arc::clone(&self.hub);
        let _ = std::thread::Builder::new()
            .name("rustty-ts-peers".into())
            .spawn(move || {
                let info = tailscale::detect();
                let changed = {
                    let mut guard = hub.inner.lock().unwrap_or_else(|e| e.into_inner());
                    let prev = (guard.tailscale.mobile_peers_total, guard.tailscale.mobile_peers_online);
                    let next = (info.mobile_peers_total, info.mobile_peers_online);
                    guard.tailscale.mobile_peers_total = next.0;
                    guard.tailscale.mobile_peers_online = next.1;
                    prev != next
                };
                if changed {
                    hub.emit_command(RemoteCommand::StatusChanged);
                }
            });
    }

    pub fn qr_for_current_url(&mut self) -> Option<(u16, u16, &[char])> {
        self.qr_for_mode(MobileQrMode::Pair)
    }

    pub fn qr_for_mode(&mut self, mode: MobileQrMode) -> Option<(u16, u16, &[char])> {
        let payload = match mode {
            MobileQrMode::Pair => self.hub.status().pairing_url,
            MobileQrMode::AndroidStore => tailscale::ANDROID_STORE_URL.to_string(),
            MobileQrMode::IosStore => tailscale::IOS_STORE_URL.to_string(),
        };
        if self
            .cached_qr
            .as_ref()
            .is_none_or(|(cached, _, _, _)| cached != &payload)
        {
            let (cols, rows, chars) = qr::render_qr_halfblocks(&payload)?;
            self.cached_qr = Some((payload, cols, rows, chars));
        }
        self.cached_qr
            .as_ref()
            .map(|(_, cols, rows, chars)| (*cols, *rows, chars.as_slice()))
    }

    /// Returns the maximum QR code `(cols, rows)` across Pair, Android, and iOS payloads
    /// so Step 3/3 keeps a fixed popover size when switching between QR modes.
    pub fn qr_max_dimensions(&mut self) -> (u16, u16) {
        let pairing_url = self.hub.status().pairing_url;
        if let Some((cached, w, h)) = &self.cached_qr_slot
            && cached == &pairing_url
        {
            return (*w, *h);
        }
        let mut max_w = 0u16;
        let mut max_h = 0u16;
        for payload in [
            pairing_url.as_str(),
            tailscale::ANDROID_STORE_URL,
            tailscale::IOS_STORE_URL,
        ] {
            if let Some((w, h, _)) = qr::render_qr_halfblocks(payload) {
                max_w = max_w.max(w);
                max_h = max_h.max(h);
            }
        }
        let slot = if max_w > 0 && max_h > 0 {
            (max_w, max_h)
        } else {
            (35, 18)
        };
        self.cached_qr_slot = Some((pairing_url, slot.0, slot.1));
        slot
    }
}

impl Drop for RemoteServer {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn agent_id(agent: Agent) -> &'static str {
    match agent {
        Agent::Claude => "claude",
        Agent::Codex => "codex",
        Agent::Antigravity => "antigravity",
        Agent::Cursor => "cursor",
        Agent::Grok => "grok",
        Agent::Kiro => "kiro",
    }
}

/// Safe shell command to launch a known AI agent CLI inside a remotely opened tab.
pub fn agent_launch_command(agent: Agent) -> &'static str {
    match agent {
        Agent::Claude => "claude",
        Agent::Codex => "codex",
        Agent::Antigravity => "agy",
        Agent::Cursor => "cursor-agent",
        Agent::Grok => "grok",
        Agent::Kiro => "kiro-cli",
    }
}

pub fn parse_agent_name(name: &str) -> Option<Agent> {
    match name.trim().to_ascii_lowercase().as_str() {
        "claude" => Some(Agent::Claude),
        "codex" => Some(Agent::Codex),
        "antigravity" | "agy" | "gemini" => Some(Agent::Antigravity),
        "cursor" | "cursor-agent" => Some(Agent::Cursor),
        "grok" => Some(Agent::Grok),
        "kiro" | "kiro-cli" => Some(Agent::Kiro),
        _ => None,
    }
}

pub fn remote_state_dir() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join("Library/Application Support/rustty/remote");
        }
    }
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .unwrap_or_else(|| PathBuf::from(".local/state"));
    base.join("rustty").join("remote")
}

fn load_or_create_token(dir: &std::path::Path) -> String {
    let path = dir.join("token");
    if let Ok(text) = std::fs::read_to_string(&path) {
        let trimmed = text.trim();
        if trimmed.len() >= 16 {
            return trimmed.to_string();
        }
    }
    let token = generate_token();
    let _ = push::write_private_atomic(&path, token.as_bytes());
    token
}

fn generate_token() -> String {
    // 128-bit cryptographic token (22 base64url chars) keeps pairing QR codes compact.
    let mut bytes = [0u8; 16];
    OsRng.fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn serialize_state_event(snap: &RemoteStateSnapshot) -> String {
    serde_json::json!({
        "type": "state",
        "host": snap.host,
        "tabs": snap.tabs,
        "limits": snap.limits,
        "available_agents": snap.available_agents,
        "vapid_public_key": snap.vapid_public_key,
        "push_subscribers": snap.push_subscribers,
    })
    .to_string()
}

fn hostname() -> String {
    if let Ok(name) = std::fs::read_to_string("/etc/hostname") {
        let clean = name.trim();
        if !clean.is_empty() {
            return clean.to_string();
        }
    }
    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("HOST"))
        .unwrap_or_else(|_| "rustty".to_string())
}

pub(crate) fn _now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
