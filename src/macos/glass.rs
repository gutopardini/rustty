use objc2::rc::Retained;
use objc2_app_kit::{
    NSAutoresizingMaskOptions, NSView, NSVisualEffectBlendingMode, NSVisualEffectMaterial,
    NSVisualEffectState, NSVisualEffectView, NSWindowOrderingMode,
};
use objc2_foundation::MainThreadMarker;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

pub(crate) struct Backdrop(Retained<NSVisualEffectView>);

impl Backdrop {
    pub(crate) fn new(window: &Window) -> Option<Self> {
        let main = MainThreadMarker::new()?;
        let handle = window.window_handle().ok()?;
        let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
            return None;
        };
        // The borrowed winit handle keeps this AppKit view alive. All view mutations
        // happen on the main thread, and the backdrop sits behind the event-receiving view.
        unsafe {
            let content = handle.ns_view.cast::<NSView>().as_ref();
            let parent = content.superview()?;
            let effect = NSVisualEffectView::initWithFrame(main.alloc(), content.frame());
            effect.setAutoresizingMask(
                NSAutoresizingMaskOptions::NSViewWidthSizable | NSAutoresizingMaskOptions::NSViewHeightSizable,
            );
            effect.setBlendingMode(NSVisualEffectBlendingMode::BehindWindow);
            effect.setState(NSVisualEffectState::Active);
            parent.addSubview_positioned_relativeTo(&effect, NSWindowOrderingMode::NSWindowBelow, Some(content));
            Some(Self(effect))
        }
    }

    pub(crate) fn update(&self, visible: bool, light: bool) {
        if visible {
            let material = if light { NSVisualEffectMaterial::WindowBackground } else { NSVisualEffectMaterial::HUDWindow };
            unsafe { self.0.setMaterial(material) };
        }
        self.0.setHidden(!visible);
    }
}

impl Drop for Backdrop {
    fn drop(&mut self) {
        // Backdrop is main-thread-only and owns only the view we inserted.
        unsafe { self.0.removeFromSuperview() };
    }
}
