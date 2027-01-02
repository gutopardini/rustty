//! Top bar of the window, painted with the theme colors.
//!
//! Inspired by JetBrains New UI: a clean, distraction-free bar with a single
//! hamburger menu button (`≡`) on the left and window controls on the right.
//! When opened, the hamburger expands inline into `File  Edit  View  Tools  Help`.

use std::ops::Range;

use crate::agent::Agent;
use crate::cell::{BOLD, Cell};
use crate::color::Theme;
use crate::desktop::ButtonLayout;
use crate::menu::MenuCategory;
use crate::tabs;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TitleBar {
    pub cells: Vec<Cell>,
    pub minimize: Range<u16>,
    pub maximize: Range<u16>,
    pub close: Range<u16>,
    /// Left hamburger button slot (vector `ICON_MENU` drawn over blank cells).
    pub menu: Range<u16>,
    /// Horizontal JetBrains category tabs populated while the menu bar is expanded.
    pub menu_items: Vec<(MenuCategory, Range<u16>)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TitleHit {
    Drag,
    Minimize,
    Maximize,
    Close,
    Menu,
    MenuItem(MenuCategory),
}

#[allow(clippy::too_many_arguments)]
pub fn render(
    title: &str,
    agent: Option<Agent>,
    cols: u16,
    theme: Theme,
    maximized: bool,
    layout: &ButtonLayout,
    menu_open: Option<MenuCategory>,
    glass: bool,
) -> TitleBar {
    render_with_inset(title, agent, cols, theme, maximized, layout, menu_open, glass, 0)
}

#[cfg(target_os = "macos")]
pub(crate) fn render_macos(
    title: &str,
    agent: Option<Agent>,
    cols: u16,
    theme: Theme,
    menu_open: Option<MenuCategory>,
    glass: bool,
    native_inset: u16,
) -> TitleBar {
    let layout = ButtonLayout { left: Vec::new(), right: Vec::new() };
    render_with_inset(title, agent, cols, theme, false, &layout, menu_open, glass, native_inset)
}

#[allow(clippy::too_many_arguments)]
fn render_with_inset(
    title: &str,
    agent: Option<Agent>,
    cols: u16,
    theme: Theme,
    _maximized: bool,
    layout: &ButtonLayout,
    menu_open: Option<MenuCategory>,
    glass: bool,
    native_inset: u16,
) -> TitleBar {
    let cols = usize::from(cols);
    let bg = theme.bar.pack();
    let fg = theme.fg.pack();
    let mut cells = vec![Cell::blank(fg, bg); cols];
    let button = if cols >= 16 { 3 } else { 2 };
    let count = layout.left.len() + layout.right.len();
    // The buttons go only when the title keeps at least the icon and a few letters.
    let show = count > 0 && cols >= button * count + 6.min(cols);
    let mut ranges = [0..0, 0..0, 0..0];
    let mut left_end = usize::from(native_inset).min(cols);
    let mut right_start = cols;
    if show {
        for &kind in &layout.left {
            ranges[kind as usize] = left_end..left_end + button;
            left_end += button;
        }
        right_start = cols - button * layout.right.len();
        let mut at = right_start;
        for &kind in &layout.right {
            ranges[kind as usize] = at..at + button;
            at += button;
        }
        // Control cells remain blank in both glass and opaque modes so the GPU renders
        // crisp frameless OS-like vector icons without double-drawing Unicode marks underneath.
    }

    // Reserve the left hamburger button (vector `ICON_MENU` drawn over blank cells).
    let mut menu_range = 0..0;
    if right_start.saturating_sub(left_end) >= button + 6 {
        menu_range = left_end..left_end + button;
        left_end += button;
    }

    let mut menu_items = Vec::new();
    if let Some(active_cat) = menu_open {
        // Expanded JetBrains horizontal menu bar (`File  Edit  View  Tools  Help`).
        let mut cursor = left_end + usize::from(left_end < right_start);
        for cat in MenuCategory::ALL {
            let label = format!(" {} ", cat.label());
            let w = label.len();
            if cursor + w > right_start {
                break;
            }
            let is_active = cat == active_cat;
            let item_fg = if is_active || !glass {
                fg
            } else {
                theme.tab_fg.pack()
            };
            let item_flags = if is_active { BOLD } else { 0 };
            tabs::paint(&mut cells[cursor..cursor + w], &label, item_fg, bg, item_flags);
            menu_items.push((cat, cursor as u16..(cursor + w) as u16));
            cursor += w + 1;
        }
    } else {
        // Collapsed clean JetBrains bar: centered icon + title with zero right-side clutter.
        let room = right_start.saturating_sub(left_end);
        if room > 0 {
            let prefix = if room >= 6 { 3 } else { 0 };
            let (label, label_width) = tabs::fit_plain(title, room - prefix);
            let width = prefix + label_width;
            let start = ((cols.saturating_sub(width)) / 2).clamp(left_end, right_start.saturating_sub(width));
            if prefix > 0 {
                tabs::paint_icon(&mut cells[start..right_start], agent, fg, bg);
            }
            tabs::paint(&mut cells[start + prefix..right_start], &label, fg, bg, BOLD);
        }
    }

    let [minimize, maximize, close] = ranges.map(|range| range.start as u16..range.end as u16);
    TitleBar {
        cells,
        minimize,
        maximize,
        close,
        menu: menu_range.start as u16..menu_range.end as u16,
        menu_items,
    }
}

pub fn hit(bar: &TitleBar, col: u16) -> TitleHit {
    if bar.menu.contains(&col) {
        TitleHit::Menu
    } else if let Some((cat, _)) = bar.menu_items.iter().find(|(_, range)| range.contains(&col)) {
        TitleHit::MenuItem(*cat)
    } else if bar.close.contains(&col) {
        TitleHit::Close
    } else if bar.maximize.contains(&col) {
        TitleHit::Maximize
    } else if bar.minimize.contains(&col) {
        TitleHit::Minimize
    } else {
        TitleHit::Drag
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_bar_uses_the_theme_and_keeps_the_buttons_on_the_right() {
        let night = crate::color::theme(crate::color::theme_index("night"));
        let paper = crate::color::theme(crate::color::theme_index("paper"));
        let bar = render("Codex subject", Some(Agent::Codex), 80, night, false, &ButtonLayout::default(), None, false);
        assert_eq!(bar.cells[0].bg, night.bar.pack());
        assert_ne!(bar.cells[0].bg, paper.bar.pack());
        assert_eq!(bar.menu, 0..3);
        assert!(bar.menu_items.is_empty());
        assert_eq!(bar.minimize, 71..74);
        assert_eq!(bar.maximize, 74..77);
        assert_eq!(bar.close, 77..80);
        // Control cells stay blank (cp == 0) so vector icons render cleanly on top.
        for range in [&bar.menu, &bar.minimize, &bar.maximize, &bar.close] {
            for col in range.clone() {
                assert_eq!(bar.cells[col as usize].cp, 0);
            }
        }
        let start = (80 - "Codex subject".len() - 3) / 2;
        assert_eq!(bar.cells[start].cp, Agent::Codex.icon());
        assert_eq!(bar.cells[start].flags, crate::cell::AGENT_ICON | crate::cell::WIDE);
        assert_eq!(bar.cells[start + 3].cp, u32::from('C'));
        assert_eq!(hit(&bar, bar.menu.start), TitleHit::Menu);
        assert_eq!(hit(&bar, bar.minimize.start), TitleHit::Minimize);
        assert_eq!(hit(&bar, bar.maximize.start), TitleHit::Maximize);
        assert_eq!(hit(&bar, bar.close.start), TitleHit::Close);
        assert_eq!(hit(&bar, 4), TitleHit::Drag);
        let restored = render("shell", None, 80, night, true, &ButtonLayout::default(), None, false);
        assert_eq!(restored.maximize, 74..77);
        assert_eq!(restored.cells[restored.maximize.start as usize + 1].cp, 0);
    }

    #[test]
    fn narrow_title_bar_drops_the_buttons_instead_of_overlapping_the_title() {
        let theme = crate::color::theme(0);
        let bar = render("Rustty", None, 4, theme, false, &ButtonLayout::default(), None, false);
        assert!(bar.close.is_empty());
        assert!(bar.menu.is_empty());
        assert!(bar.cells.iter().any(|cell| cell.cp == u32::from('R')));
    }

    #[test]
    fn title_and_icon_fit_between_hamburger_and_window_controls() {
        let bar = render("東京の長い話題", None, 19, crate::color::theme(0), false, &ButtonLayout::default(), None, false);
        assert_eq!(bar.menu, 0..3);
        assert_eq!(bar.minimize.start, 10);
        // room = 7, prefix = 3 + "東…" (3) = 6 -> centered at (19 - 6) / 2 = 6, clamped to [3, 4] = 4.
        assert_eq!(bar.cells[4].cp, crate::agent::RUSTTY_ICON);
        assert_eq!(bar.cells[7].cp, u32::from('東'));
        assert_eq!(bar.cells[8].flags, crate::cell::SPACER);
        assert_eq!(bar.cells[9].cp, u32::from('…'));
    }

    #[test]
    fn buttons_follow_the_desktop_layout() {
        let theme = crate::color::theme(0);
        let gnome = render("shell", None, 80, theme, false, &ButtonLayout::parse("appmenu:close"), None, false);
        assert_eq!(gnome.close, 77..80);
        assert_eq!(gnome.menu, 0..3);
        assert!(gnome.minimize.is_empty() && gnome.maximize.is_empty());
        assert_eq!(gnome.cells[78].cp, 0);
        assert_eq!(hit(&gnome, 78), TitleHit::Close);
        assert_eq!(hit(&gnome, 70), TitleHit::Drag);

        let left = render("shell", None, 80, theme, false, &ButtonLayout::parse("close,minimize:"), None, false);
        assert_eq!(left.close, 0..3);
        assert_eq!(left.minimize, 3..6);
        assert_eq!(left.menu, 6..9);
        assert_eq!(hit(&left, 7), TitleHit::Menu);
        assert_eq!(hit(&left, 4), TitleHit::Minimize);

        let none = render("shell", None, 80, theme, false, &ButtonLayout::parse(""), None, false);
        assert!(none.close.is_empty());
        assert_eq!(none.menu, 0..3);
    }

    #[test]
    fn expanded_menu_bar_lays_out_categories_and_hides_title() {
        let theme = crate::color::theme(0);
        let bar = render(
            "My Secret Title",
            None,
            80,
            theme,
            false,
            &ButtonLayout::parse("appmenu:close"),
            Some(MenuCategory::View),
            true,
        );
        assert_eq!(bar.menu, 0..3);
        assert_eq!(bar.menu_items.len(), MenuCategory::ALL.len());
        for (cat, range) in &bar.menu_items {
            assert_eq!(hit(&bar, range.start), TitleHit::MenuItem(*cat));
        }
        assert!(!bar.cells.iter().any(|c| c.cp == u32::from('M')));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn native_window_controls_have_clear_space_for_hamburger() {
        let bar = super::render_macos(
            "Rustty — a long project directory that needs truncation",
            None, 30, crate::color::theme(0), None, false, 9,
        );
        assert!(bar.cells[..9].iter().all(|cell| cell.cp == 0));
        assert!(bar.close.is_empty() && bar.minimize.is_empty() && bar.maximize.is_empty());
        assert_eq!(bar.menu, 9..12);
    }
}
