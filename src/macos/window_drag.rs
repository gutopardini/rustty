//! Keep the title-bar grab point anchored in global macOS screen coordinates.

use std::cell::Cell;
use std::ptr::{self, NonNull};
use std::rc::Rc;

use block2::RcBlock;
use objc2::encode::{Encoding, RefEncode};
use objc2::{msg_send, rc::Retained, runtime::AnyObject};
use objc2_app_kit::{NSEvent, NSEventMask, NSEventType, NSView};
use objc2_foundation::{MainThreadMarker, NSPoint};
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

// Match the space reserved for the native traffic lights when painting the title.
pub(crate) const CONTROLS_INSET: f64 = 88.0;

#[repr(C)]
struct CGEvent {
    _opaque: [u8; 0],
}

// The Objective-C encoding of CGEventRef in NSEvent.h is ^{__CGEvent=}.
unsafe impl RefEncode for CGEvent {
    const ENCODING_REF: Encoding = Encoding::Pointer(&Encoding::Struct("__CGEvent", &[]));
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventGetUnflippedLocation(event: *const CGEvent) -> NSPoint;
}

fn screen_point(event: &NSEvent) -> Option<NSPoint> {
    // AppKit owns the autoreleased CGEvent. This reads it immediately, in the
    // same global coordinate system as the NSWindow frame, including off-screen origins.
    let event: *const CGEvent = unsafe { msg_send![event, CGEvent] };
    (!event.is_null()).then(|| unsafe { CGEventGetUnflippedLocation(event) })
}

#[derive(Clone, Copy)]
struct DragAnchor(NSPoint);

impl DragAnchor {
    fn new(origin: NSPoint, pointer: NSPoint) -> Self {
        Self(NSPoint::new(pointer.x - origin.x, pointer.y - origin.y))
    }

    fn origin_at(self, pointer: NSPoint) -> NSPoint {
        NSPoint::new(pointer.x - self.0.x, pointer.y - self.0.y)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Region {
    pub(crate) height: f64,
    pub(crate) right: f64,
}

impl Region {
    fn contains(self, x: f64, y: f64) -> bool {
        (CONTROLS_INSET..self.right).contains(&x) && (0.0..self.height).contains(&y)
    }
}

pub(crate) struct TitleDrag {
    monitor: Retained<AnyObject>,
    region: Rc<Cell<Option<Region>>>,
}

impl TitleDrag {
    pub(crate) fn new(window: &Window, on_press: impl Fn(bool) + 'static) -> Option<Self> {
        let _main = MainThreadMarker::new()?;
        let handle = window.window_handle().ok()?;
        let RawWindowHandle::AppKit(handle) = handle.as_raw() else { return None };
        // The borrowed window handle guarantees a live NSView. The block retains
        // the view until the monitor is removed on the main thread.
        let view = unsafe { Retained::retain(handle.ns_view.cast::<NSView>().as_ptr()) }?;
        let region = Rc::new(Cell::new(None::<Region>));
        let hit_region = Rc::clone(&region);
        let anchor = Cell::new(None::<DragAnchor>);
        let handler = RcBlock::new(move |event: NonNull<NSEvent>| {
            let pass = event.as_ptr();
            let Some(window) = view.window() else { return pass };
            // The local monitor supplies a borrowed mouse event.
            let event = unsafe { event.as_ref() };
            match unsafe { event.r#type() } {
                NSEventType::LeftMouseUp => {
                    return if anchor.take().is_some() { ptr::null_mut() } else { pass };
                }
                NSEventType::LeftMouseDragged => {
                    let Some(drag) = anchor.get() else { return pass };
                    if !window.isKeyWindow() {
                        anchor.set(None);
                        return pass;
                    }
                    if let Some(pointer) = screen_point(event) {
                        let origin = drag.origin_at(pointer);
                        if origin != window.frame().origin {
                            unsafe { window.setFrameOrigin(origin) };
                        }
                    }
                    return ptr::null_mut();
                }
                NSEventType::LeftMouseDown => anchor.set(None),
                _ => return pass,
            }
            let Some(region) = hit_region.get() else { return pass };
            if unsafe { event.windowNumber() != window.windowNumber() } || !window.isKeyWindow() {
                return pass;
            }
            let point = view.convertPoint_fromView(unsafe { event.locationInWindow() }, None);
            let bounds = view.bounds();
            let x = point.x - bounds.origin.x;
            let y = point.y - bounds.origin.y;
            let y = if view.isFlipped() { y } else { bounds.size.height - y };
            if !region.contains(x, y) {
                return pass;
            }
            let double = unsafe { event.clickCount() } == 2;
            if !double {
                let Some(pointer) = screen_point(event) else { return pass };
                anchor.set(Some(DragAnchor::new(window.frame().origin, pointer)));
            }
            on_press(double);
            // This monitor owns the gesture. Do not start a second drag via winit.
            ptr::null_mut()
        });
        let monitor = unsafe {
            NSEvent::addLocalMonitorForEventsMatchingMask_handler(
                NSEventMask::LeftMouseDown | NSEventMask::LeftMouseDragged | NSEventMask::LeftMouseUp,
                &handler,
            )
        }?;
        Some(Self { monitor, region })
    }

    pub(crate) fn update(&self, region: Option<Region>) {
        self.region.set(region);
    }
}

impl Drop for TitleDrag {
    fn drop(&mut self) {
        unsafe { NSEvent::removeMonitor(&self.monitor) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drag_region_excludes_native_controls_title_buttons_and_terminal_grid() {
        let region = Region { height: 32.0, right: 750.0 };
        assert!(region.contains(420.0, 16.0));
        assert!(!region.contains(40.0, 16.0));
        assert!(!region.contains(750.0, 16.0));
        assert!(!region.contains(420.0, 32.0));
    }

    #[test]
    fn drag_keeps_the_grab_offset_across_displays_on_either_side() {
        // The window starts on the primary display. The grab point is 420 points
        // right and 680 points above its bottom-left corner.
        let drag = DragAnchor::new(NSPoint::new(100.0, 80.0), NSPoint::new(520.0, 760.0));
        assert_eq!(drag.origin_at(NSPoint::new(1500.0, 740.0)), NSPoint::new(1080.0, 60.0));
        assert_eq!(drag.origin_at(NSPoint::new(3030.0, 740.0)), NSPoint::new(2610.0, 60.0));
        assert_eq!(drag.origin_at(NSPoint::new(-620.0, 810.0)), NSPoint::new(-1040.0, 130.0));
    }
}
