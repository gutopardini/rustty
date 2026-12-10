use objc2::rc::Retained;
use objc2_app_kit::{
    NSAutoresizingMaskOptions, NSView, NSVisualEffectBlendingMode, NSVisualEffectMaterial,
    NSVisualEffectState, NSVisualEffectView, NSWindowOrderingMode,
};
use objc2_foundation::MainThreadMarker;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

use crate::gpu::{GLASS_CONTAINER, GLASS_PILL, GlassShape};
use crate::settings::GlassTune;
use crate::tabs::Bar;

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

pub(crate) fn push_tab_shapes(
    shapes: &mut Vec<GlassShape>,
    bar: &Bar,
    size: (f32, f32),
    bar_height: f32,
    cell_width: f32,
    scale: f32,
    tune: &GlassTune,
) {
    let Some(active) = bar.spans.get(bar.selected) else { return };
    let (width, height) = size;
    let margin = (tune.margin * scale).clamp(0.0, width * 0.25);
    let inset = (tune.inset * scale).clamp(0.0, bar_height * 0.25);
    let track_height = (bar_height - 2.0 * inset - (4.0 * scale).round()).max(1.0);
    let y = height - bar_height + inset;
    let right = width - margin;
    shapes.push(
        GlassShape::new(margin, y, right - margin, track_height, GLASS_CONTAINER)
            .with_radius(tune.radius * scale),
    );

    let gap = (tune.gap * scale)
        .min(track_height * 0.35)
        .min(f32::from(active.end - active.start) * cell_width * 0.4);
    let left = (f32::from(active.start) * cell_width).max(margin) + gap;
    let end = (f32::from(active.end) * cell_width).min(right) - gap;
    if end > left {
        shapes.push(
            GlassShape::new(left, y + gap, end - left, track_height - 2.0 * gap, GLASS_PILL)
                .with_radius(tune.radius * scale),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glass_tab_gap_insets_the_selected_pill_without_moving_the_capsule() {
        let titles = ["Shell".to_owned(), "Codex".to_owned()];
        let bar = crate::tabs::render_bar(&titles, &[], 0, 100, crate::color::theme(0), true);
        let mut tune = GlassTune::default();
        let mut initial = Vec::new();
        let mut adjusted = Vec::new();
        tune.gap = 0.0;
        push_tab_shapes(&mut initial, &bar, (1000.0, 700.0), 48.0, 10.0, 1.0, &tune);
        tune.gap = 6.0;
        push_tab_shapes(&mut adjusted, &bar, (1000.0, 700.0), 48.0, 10.0, 1.0, &tune);
        assert_eq!(adjusted[0], initial[0]);
        assert_eq!(adjusted[1].kind, GLASS_PILL);
        assert!(adjusted[1].rect[2] < initial[1].rect[2]);
        assert!(adjusted[1].rect[3] < initial[1].rect[3]);
    }
}
