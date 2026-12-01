//! Native desktop notifications over `org.freedesktop.Notifications` (GNOME, KDE, etc.).
//!
//! Uses a single persistent session D-Bus connection so the daemon can route
//! `ActivationToken` and `ActionInvoked` signals back to this process when the user
//! clicks a notification, letting Rustty focus its window and jump straight to the tab.

use std::collections::HashMap;
use std::sync::{mpsc, Arc, Mutex};

use zbus::blocking::{Connection, MessageIterator};
use zbus::zvariant::Value;
use zbus::MatchRule;

const DEST: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";
const IFACE: &str = "org.freedesktop.Notifications";

enum Cmd {
    Show {
        tab_id: u64,
        summary: String,
        body: String,
    },
    Dismiss {
        tab_id: u64,
    },
}

#[derive(Default)]
struct State {
    tab_to_notif: HashMap<u64, u32>,
    notif_to_tab: HashMap<u32, u64>,
    tokens: HashMap<u32, String>,
}

pub struct Notifier {
    tx: Option<mpsc::Sender<Cmd>>,
}

impl Notifier {
    /// Spawns background sender/receiver threads on the session bus.
    /// `on_activate(tab_id, activation_token)` fires when the user clicks a notification.
    pub fn start(on_activate: impl Fn(u64, Option<String>) + Send + Sync + 'static) -> Self {
        let (tx, rx) = mpsc::channel::<Cmd>();
        let callback = Arc::new(on_activate);
        let spawn = std::thread::Builder::new().name("rustty-notify".into()).spawn(move || {
            let conn = match Connection::session() {
                Ok(conn) => conn,
                Err(err) => {
                    tracing::debug!(%err, "session D-Bus unavailable; desktop notifications disabled");
                    return;
                }
            };
            let state = Arc::new(Mutex::new(State::default()));
            let recv_conn = conn.clone();
            let recv_state = Arc::clone(&state);
            let recv_cb = Arc::clone(&callback);
            let _ = std::thread::Builder::new().name("rustty-notify-rx".into()).spawn(move || {
                signal_loop(recv_conn, recv_state, recv_cb);
            });
            send_loop(conn, state, rx);
        });
        match spawn {
            Ok(_) => Self { tx: Some(tx) },
            Err(_) => Self { tx: None },
        }
    }

    pub fn notify(&self, tab_id: u64, summary: String, body: String) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(Cmd::Show { tab_id, summary, body });
        }
    }

    pub fn dismiss(&self, tab_id: u64) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(Cmd::Dismiss { tab_id });
        }
    }
}

fn send_loop(conn: Connection, state: Arc<Mutex<State>>, rx: mpsc::Receiver<Cmd>) {
    while let Ok(cmd) = rx.recv() {
        match cmd {
            Cmd::Show { tab_id, summary, body } => {
                let replaces_id = state
                    .lock()
                    .ok()
                    .and_then(|s| s.tab_to_notif.get(&tab_id).copied())
                    .unwrap_or(0);
                let actions: [&str; 2] = ["default", "Abrir aba"];
                let mut hints: HashMap<&str, Value<'_>> = HashMap::new();
                hints.insert("desktop-entry", Value::from("rustty"));
                let reply = conn.call_method(
                    Some(DEST),
                    PATH,
                    Some(IFACE),
                    "Notify",
                    &("Rustty", replaces_id, "rustty", summary.as_str(), body.as_str(), &actions[..], hints, -1i32),
                );
                match reply.and_then(|msg| msg.body().deserialize::<u32>()) {
                    Ok(notif_id) if notif_id != 0 => {
                        if let Ok(mut s) = state.lock() {
                            if replaces_id != 0 && replaces_id != notif_id {
                                s.notif_to_tab.remove(&replaces_id);
                                s.tokens.remove(&replaces_id);
                            }
                            s.tab_to_notif.insert(tab_id, notif_id);
                            s.notif_to_tab.insert(notif_id, tab_id);
                        }
                    }
                    Ok(_) => {}
                    Err(err) => tracing::debug!(%err, "D-Bus Notify failed"),
                }
            }
            Cmd::Dismiss { tab_id } => {
                let notif_id = state.lock().ok().and_then(|mut s| {
                    let id = s.tab_to_notif.remove(&tab_id)?;
                    s.notif_to_tab.remove(&id);
                    s.tokens.remove(&id);
                    Some(id)
                });
                if let Some(notif_id) = notif_id {
                    let _ = conn.call_method(
                        Some(DEST),
                        PATH,
                        Some(IFACE),
                        "CloseNotification",
                        &(notif_id,),
                    );
                }
            }
        }
    }
}

fn signal_loop(
    conn: Connection,
    state: Arc<Mutex<State>>,
    on_activate: Arc<dyn Fn(u64, Option<String>) + Send + Sync>,
) {
    let Ok(rule) = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(IFACE)
        .and_then(|b| b.path(PATH))
        .map(|b| b.build())
    else {
        return;
    };
    let Ok(iter) = MessageIterator::for_match_rule(rule, &conn, None) else {
        return;
    };
    for msg in iter.flatten() {
        let header = msg.header();
        let Some(member) = header.member() else {
            continue;
        };
        match member.as_str() {
            "ActivationToken" => {
                if let Ok((notif_id, token)) = msg.body().deserialize::<(u32, String)>()
                    && let Ok(mut s) = state.lock()
                    && s.notif_to_tab.contains_key(&notif_id)
                {
                    s.tokens.insert(notif_id, token);
                }
            }
            "ActionInvoked" => {
                if let Ok((notif_id, _action)) = msg.body().deserialize::<(u32, String)>() {
                    let target = state.lock().ok().and_then(|mut s| {
                        let tab_id = *s.notif_to_tab.get(&notif_id)?;
                        let token = s.tokens.remove(&notif_id);
                        Some((tab_id, token))
                    });
                    if let Some((tab_id, token)) = target {
                        on_activate(tab_id, token);
                    }
                }
            }
            "NotificationClosed" => {
                if let Ok((notif_id, _reason)) = msg.body().deserialize::<(u32, u32)>()
                    && let Ok(mut s) = state.lock()
                    && let Some(tab_id) = s.notif_to_tab.remove(&notif_id)
                {
                    if s.tab_to_notif.get(&tab_id) == Some(&notif_id) {
                        s.tab_to_notif.remove(&tab_id);
                    }
                    s.tokens.remove(&notif_id);
                }
            }
            _ => {}
        }
    }
}
