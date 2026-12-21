//! Wayland `xdg-activation-v1` support for both incoming and outgoing window focus.
//!
//! 1. **Incoming focus**: when a user clicks a desktop notification on GNOME or KDE Wayland,
//!    passing the daemon's `ActivationToken` to `xdg_activation_v1.activate` raises Rustty.
//! 2. **Outgoing focus**: when the user clicks a URL or file in Rustty to open another app,
//!    requesting a fresh activation token bound to Rustty's surface and the latest user-input
//!    seat serial (`wl_pointer.button` / `wl_keyboard.key` / `wl_touch.down`) lets the target
//!    app take focus immediately instead of being blocked by focus-stealing prevention.

use wayland_client::backend::{Backend, ObjectId};
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{
    wl_keyboard::{self, KeyState, WlKeyboard},
    wl_pointer::{self, ButtonState, WlPointer},
    wl_registry::WlRegistry,
    wl_seat::{self, Capability, WlSeat},
    wl_surface::WlSurface,
    wl_touch::{self, WlTouch},
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols::xdg::activation::v1::client::{
    xdg_activation_token_v1::{self, XdgActivationTokenV1},
    xdg_activation_v1::XdgActivationV1,
};
use winit::raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
use winit::window::Window;

#[derive(Default)]
struct State {
    pointer: Option<WlPointer>,
    keyboard: Option<WlKeyboard>,
    touch: Option<WlTouch>,
    /// Most recent Wayland input *press* serial (matches Mutter's grab/activation serial check).
    last_serial: Option<u32>,
    pending_token: Option<String>,
}

pub struct Activator {
    conn: Connection,
    queue: EventQueue<State>,
    state: State,
    activation: XdgActivationV1,
    seat: Option<WlSeat>,
    surface: WlSurface,
}

impl Activator {
    /// Returns `None` on X11 or when the compositor does not advertise `xdg_activation_v1`.
    pub fn new(window: &Window) -> Option<Self> {
        let RawDisplayHandle::Wayland(display) = window.display_handle().ok()?.as_raw() else {
            return None;
        };
        let RawWindowHandle::Wayland(surface) = window.window_handle().ok()?.as_raw() else {
            return None;
        };
        // SAFETY: winit owns the display and the surface for the lifetime of `Window`,
        // and `App::exiting` drops `Activator` before the event loop tears down the display.
        let conn = Connection::from_backend(unsafe {
            Backend::from_foreign_display(display.display.as_ptr().cast())
        });
        let (globals, mut queue) = registry_queue_init::<State>(&conn).ok()?;
        let qh = queue.handle();
        let activation: XdgActivationV1 = globals.bind(&qh, 1..=1, ()).ok()?;
        let seat: Option<WlSeat> = globals.bind(&qh, 1..=9, ()).ok();
        // SAFETY: `surface.surface` is winit's live `wl_surface` proxy.
        let id = unsafe { ObjectId::from_ptr(WlSurface::interface(), surface.surface.as_ptr().cast()) }.ok()?;
        let surface = WlSurface::from_id(&conn, id).ok()?;
        let mut state = State::default();
        if seat.is_some() {
            let _ = queue.roundtrip(&mut state);
            let _ = conn.flush();
        }
        Some(Self { conn, queue, state, activation, seat, surface })
    }

    /// Drains queued seat input events without blocking so `last_serial` stays fresh.
    pub fn poll(&mut self) {
        let _ = self.queue.dispatch_pending(&mut self.state);
    }

    pub fn activate(&mut self, token: &str) {
        if token.is_empty() {
            return;
        }
        self.activation.activate(token.to_owned(), &self.surface);
        let _ = self.conn.flush();
    }

    /// Requests a fresh compositor activation token so an app launched from Rustty starts focused.
    pub fn request_token(&mut self, app_id: Option<&str>) -> Option<String> {
        let _ = self.queue.dispatch_pending(&mut self.state);
        let qh = self.queue.handle();
        let token = self.activation.get_activation_token(&qh, ());
        token.set_surface(&self.surface);
        if let (Some(seat), Some(serial)) = (&self.seat, self.state.last_serial) {
            token.set_serial(serial, seat);
        }
        if let Some(app_id) = app_id.filter(|s| !s.is_empty()) {
            token.set_app_id(app_id.to_owned());
        }
        self.state.pending_token = None;
        token.commit();
        let _ = self.queue.roundtrip(&mut self.state);
        token.destroy();
        let _ = self.conn.flush();
        self.state.pending_token.take().filter(|t| !t.is_empty())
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

impl Dispatch<XdgActivationV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &XdgActivationV1,
        _: wayland_protocols::xdg::activation::v1::client::xdg_activation_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<XdgActivationTokenV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &XdgActivationTokenV1,
        event: xdg_activation_token_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_activation_token_v1::Event::Done { token } = event {
            state.pending_token = Some(token);
        }
    }
}

impl Dispatch<WlSeat, ()> for State {
    fn event(
        state: &mut Self,
        seat: &WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wl_seat::Event::Capabilities { capabilities: WEnum::Value(caps) } = event else {
            return;
        };
        if caps.contains(Capability::Pointer) {
            if state.pointer.is_none() {
                state.pointer = Some(seat.get_pointer(qh, ()));
            }
        } else if let Some(pointer) = state.pointer.take() {
            if pointer.version() >= 3 {
                pointer.release();
            }
        }
        if caps.contains(Capability::Keyboard) {
            if state.keyboard.is_none() {
                state.keyboard = Some(seat.get_keyboard(qh, ()));
            }
        } else if let Some(keyboard) = state.keyboard.take() {
            if keyboard.version() >= 3 {
                keyboard.release();
            }
        }
        if caps.contains(Capability::Touch) {
            if state.touch.is_none() {
                state.touch = Some(seat.get_touch(qh, ()));
            }
        } else if let Some(touch) = state.touch.take() {
            if touch.version() >= 3 {
                touch.release();
            }
        }
    }
}

impl Dispatch<WlPointer, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_pointer::Event::Button {
            serial,
            state: WEnum::Value(ButtonState::Pressed),
            ..
        } = event
        {
            state.last_serial = Some(serial);
        }
    }
}

impl Dispatch<WlKeyboard, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_keyboard::Event::Key {
            serial,
            state: WEnum::Value(KeyState::Pressed),
            ..
        } = event
        {
            state.last_serial = Some(serial);
        }
    }
}

impl Dispatch<WlTouch, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlTouch,
        event: wl_touch::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_touch::Event::Down { serial, .. } = event {
            state.last_serial = Some(serial);
        }
    }
}

impl Dispatch<WlSurface, ()> for State {
    fn event(
        _: &mut Self,
        _: &WlSurface,
        _: wayland_client::protocol::wl_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
