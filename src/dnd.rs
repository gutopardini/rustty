//! Native Wayland drag-and-drop (`wl_data_device`) for dropping files and folders onto Rustty.
//!
//! `winit 0.30` does not implement Wayland `wl_data_device` file drops, so Rustty binds
//! `wl_data_device_manager` and `wl_seat` on a private event queue over winit's `wl_display`
//! (the same pattern as `blur.rs` and `activate.rs`). Because both queues share one Wayland
//! socket, polling this queue from `about_to_wait` receives every drag event immediately.

use std::collections::HashMap;
use std::io::Read;
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;
use std::sync::Arc;

use wayland_client::backend::{Backend, ObjectId};
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{
    wl_data_device::{self, WlDataDevice},
    wl_data_device_manager::{self, DndAction, WlDataDeviceManager},
    wl_data_offer::{self, WlDataOffer},
    wl_registry::WlRegistry,
    wl_seat::WlSeat,
    wl_surface::WlSurface,
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use winit::raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
use winit::window::Window;

const URI_LIST: &str = "text/uri-list";
const MAX_DROP_BYTES: usize = 512 * 1024;

#[derive(Debug)]
pub enum DndEvent {
    Hover(bool),
}

struct State {
    surface_proto_id: u32,
    offers: HashMap<u32, Vec<String>>,
    active: Option<WlDataOffer>,
    dropping: Option<WlDataOffer>,
    hovering: bool,
    events: Vec<DndEvent>,
    on_drop: Arc<dyn Fn(Vec<PathBuf>) + Send + Sync>,
}

pub struct Dnd {
    conn: Connection,
    queue: EventQueue<State>,
    state: State,
    _manager: WlDataDeviceManager,
    _seat: WlSeat,
    _device: WlDataDevice,
}

impl Dnd {
    /// Returns `None` on X11 or when the compositor lacks `wl_data_device_manager` / `wl_seat`.
    pub fn new(
        window: &Window,
        on_drop: impl Fn(Vec<PathBuf>) + Send + Sync + 'static,
    ) -> Option<Self> {
        let RawDisplayHandle::Wayland(display) = window.display_handle().ok()?.as_raw() else {
            return None;
        };
        let RawWindowHandle::Wayland(surface) = window.window_handle().ok()?.as_raw() else {
            return None;
        };
        // SAFETY: winit owns the display and surface for the lifetime of `Window`,
        // and `App::exiting` drops `Dnd` before the event loop tears down the display.
        let conn = Connection::from_backend(unsafe {
            Backend::from_foreign_display(display.display.as_ptr().cast())
        });
        let (globals, mut queue) = registry_queue_init::<State>(&conn).ok()?;
        let qh = queue.handle();
        let manager: WlDataDeviceManager = globals.bind(&qh, 1..=3, ()).ok()?;
        let seat: WlSeat = globals.bind(&qh, 1..=9, ()).ok()?;
        let device = manager.get_data_device(&seat, &qh, ());
        // SAFETY: `surface.surface` is winit's live `wl_surface` proxy.
        let surface_proto_id =
            unsafe { ObjectId::from_ptr(WlSurface::interface(), surface.surface.as_ptr().cast()) }
                .ok()?
                .protocol_id();

        let mut state = State {
            surface_proto_id,
            offers: HashMap::new(),
            active: None,
            dropping: None,
            hovering: false,
            events: Vec::new(),
            on_drop: Arc::new(on_drop),
        };
        let _ = queue.roundtrip(&mut state);
        Some(Self {
            conn,
            queue,
            state,
            _manager: manager,
            _seat: seat,
            _device: device,
        })
    }

    /// Dispatches pending Wayland DND events without blocking and returns hover transitions.
    pub fn poll(&mut self) -> Vec<DndEvent> {
        let _ = self.queue.dispatch_pending(&mut self.state);
        let _ = self.conn.flush();
        std::mem::take(&mut self.state.events)
    }

    /// Completes the Wayland drop handshake after the pipe read finishes.
    pub fn finish_drop(&mut self) {
        if let Some(offer) = self.state.dropping.take() {
            if offer.version() >= 3 {
                offer.finish();
            }
            offer.destroy();
            let _ = self.conn.flush();
        }
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wayland_client::protocol::wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlDataDeviceManager, ()> for State {
    fn event(
        _: &mut Self,
        _: &WlDataDeviceManager,
        _: wl_data_device_manager::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlSeat, ()> for State {
    fn event(
        _: &mut Self,
        _: &WlSeat,
        _: wayland_client::protocol::wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlDataOffer, ()> for State {
    fn event(
        state: &mut Self,
        offer: &WlDataOffer,
        event: wl_data_offer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_data_offer::Event::Offer { mime_type } = event {
            state.offers.entry(offer.id().protocol_id()).or_default().push(mime_type);
        }
    }
}

impl Dispatch<WlDataDevice, ()> for State {
    wayland_client::event_created_child!(State, WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, ()),
    ]);

    fn event(
        state: &mut Self,
        _: &WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        conn: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_device::Event::DataOffer { id } => {
                state.offers.insert(id.id().protocol_id(), Vec::new());
            }
            wl_data_device::Event::Enter { serial, surface, id, .. } => {
                if let Some(prev) = state.active.take() {
                    state.offers.remove(&prev.id().protocol_id());
                    prev.destroy();
                }
                let on_ours = surface.id().protocol_id() == state.surface_proto_id;
                let mut accepted = false;
                if let Some(offer) = id {
                    let offer_id = offer.id().protocol_id();
                    let has_uri = state
                        .offers
                        .get(&offer_id)
                        .is_some_and(|mimes| mimes.iter().any(|m| m == URI_LIST));
                    tracing::debug!(on_ours, has_uri, surface = surface.id().protocol_id(), expected = state.surface_proto_id, "wayland dnd enter");
                    if on_ours && has_uri {
                        offer.accept(serial, Some(URI_LIST.to_string()));
                        if offer.version() >= 3 {
                            offer.set_actions(DndAction::Copy, DndAction::Copy);
                        }
                        state.active = Some(offer);
                        accepted = true;
                    } else {
                        offer.accept(serial, None);
                        state.offers.remove(&offer_id);
                        offer.destroy();
                    }
                    let _ = conn.flush();
                }
                if state.hovering != accepted {
                    state.hovering = accepted;
                    state.events.push(DndEvent::Hover(accepted));
                }
            }
            wl_data_device::Event::Leave => {
                if let Some(offer) = state.active.take() {
                    state.offers.remove(&offer.id().protocol_id());
                    offer.destroy();
                }
                if state.hovering {
                    state.hovering = false;
                    state.events.push(DndEvent::Hover(false));
                }
            }
            wl_data_device::Event::Drop => {
                if state.hovering {
                    state.hovering = false;
                    state.events.push(DndEvent::Hover(false));
                }
                let Some(offer) = state.active.take() else {
                    return;
                };
                state.offers.remove(&offer.id().protocol_id());
                let Ok((read_fd, write_fd)) = nix::unistd::pipe() else {
                    offer.destroy();
                    return;
                };
                offer.receive(URI_LIST.to_string(), write_fd.as_fd());
                let _ = conn.flush();
                drop(write_fd);
                if let Some(prev) = state.dropping.replace(offer) {
                    prev.destroy();
                }
                let on_drop = Arc::clone(&state.on_drop);
                let _ = std::thread::Builder::new().name("rustty-dnd".into()).spawn(move || {
                    let mut file = std::fs::File::from(read_fd);
                    let mut data = Vec::new();
                    let _ = file.by_ref().take(MAX_DROP_BYTES as u64).read_to_end(&mut data);
                    let paths = parse_uri_list(&data);
                    tracing::debug!(count = paths.len(), "wayland dnd drop received");
                    on_drop(paths);
                });
            }
            wl_data_device::Event::Selection { id } => {
                // Rustty reads clipboard via wl-paste; release unused selection offers.
                if let Some(offer) = id {
                    state.offers.remove(&offer.id().protocol_id());
                    offer.destroy();
                }
            }
            _ => {}
        }
    }
}

/// Parses an RFC 2483 `text/uri-list` payload into local filesystem paths.
pub fn parse_uri_list(data: &[u8]) -> Vec<PathBuf> {
    let text = String::from_utf8_lossy(data);
    let mut paths = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(rest) = line.strip_prefix("file://") else {
            continue;
        };
        // Strip optional authority (`file://localhost/path` or `file:///path`).
        let encoded_path = if rest.starts_with('/') {
            rest
        } else if let Some(idx) = rest.find('/') {
            &rest[idx..]
        } else {
            continue;
        };
        let bytes = percent_decode(encoded_path);
        if !bytes.is_empty() {
            paths.push(PathBuf::from(std::ffi::OsString::from_vec(bytes)));
        }
    }
    paths
}

fn percent_decode(input: &str) -> Vec<u8> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_uri_list_with_spaces_utf8_comments_and_localhost() {
        let payload = b"# comment\r\nfile:///home/user/My%20File%20%281%29.png\r\nfile://localhost/tmp/caf%C3%A9.txt\r\nhttps://example.com\r\n";
        let paths = parse_uri_list(payload);
        assert_eq!(
            paths,
            vec![
                PathBuf::from("/home/user/My File (1).png"),
                PathBuf::from("/tmp/café.txt"),
            ]
        );
    }
}
