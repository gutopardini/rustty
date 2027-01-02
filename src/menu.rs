//! JetBrains New UI-inspired main menu bar (`File  Edit  View  Tools  Help`)
//! expanded from the left hamburger button in the top bar.

use unicode_width::UnicodeWidthChar;

use crate::cell::{BOLD, Cell, DIM};
use crate::color::{self, Theme};
use crate::keymap::{KeyAction, Keymap};
use crate::limits::Health as LimitsHealth;
use crate::session::RestoreMode;
use crate::settings::TabIconsMode;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuCategory {
    File,
    Edit,
    View,
    Tools,
    Help,
}

impl MenuCategory {
    pub const ALL: [MenuCategory; 5] = [
        Self::File,
        Self::Edit,
        Self::View,
        Self::Tools,
        Self::Help,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::File => "File",
            Self::Edit => "Edit",
            Self::View => "View",
            Self::Tools => "Tools",
            Self::Help => "Help",
        }
    }

    pub fn next(self) -> Self {
        let idx = Self::ALL.iter().position(|&c| c == self).unwrap_or(0);
        Self::ALL[(idx + 1) % Self::ALL.len()]
    }

    pub fn prev(self) -> Self {
        let idx = Self::ALL.iter().position(|&c| c == self).unwrap_or(0);
        Self::ALL[(idx + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MainMenuAction {
    // File
    NewTab,
    DuplicateTab,
    RenameTab,
    ReopenClosedTab,
    CloseTab,
    CloseOtherTabs,
    CloseTabsToRight,
    OpenSettings,
    CycleRestore,
    Exit,
    // Edit
    Copy,
    Paste,
    Find,
    JumpToBottom,
    ClearSelection,
    // View
    FontLarger,
    FontSmaller,
    NextFont,
    ToggleGlass,
    OpenGlassLook,
    ToggleTabIcons,
    SelectTheme(usize),
    ToggleMaximize,
    // Tools
    OpenLimits,
    OpenMobile,
    ToggleRemote,
    ToggleVoice,
    // Help
    OpenShortcuts,
    OpenConfigFile,
}

/// Returns `true` for live-tweak actions that should keep the dropdown open and refresh in place.
pub fn keeps_menu_open(action: MainMenuAction) -> bool {
    matches!(
        action,
        MainMenuAction::FontLarger
            | MainMenuAction::FontSmaller
            | MainMenuAction::NextFont
            | MainMenuAction::ToggleGlass
            | MainMenuAction::ToggleTabIcons
            | MainMenuAction::CycleRestore
            | MainMenuAction::SelectTheme(_)
            | MainMenuAction::ToggleRemote
    )
}

#[derive(Clone, Copy, Debug)]
pub struct MenuContext<'a> {
    pub tab_count: usize,
    pub active_tab: usize,
    pub has_closed_tabs: bool,
    pub has_selection: bool,
    pub scrolled_up: bool,
    pub maximized: bool,
    pub font_name: &'a str,
    pub font_size: f32,
    pub style_index: usize,
    pub glass: bool,
    pub limits_health: LimitsHealth,
    pub tab_icons: TabIconsMode,
    pub restore: RestoreMode,
    pub remote_enabled: bool,
    pub remote_running: bool,
    pub voice_supported: bool,
    pub voice_active: bool,
    pub keymap: &'a Keymap,
}

#[derive(Clone, Debug)]
struct MenuItem {
    label: String,
    hint: Option<String>,
    hint_accent: bool,
    mark: Option<char>,
    mark_accent: bool,
    action: Option<MainMenuAction>,
    separator: bool,
    header: bool,
}

impl MenuItem {
    fn entry(label: impl Into<String>, hint: Option<impl Into<String>>, action: Option<MainMenuAction>) -> Self {
        Self {
            label: label.into(),
            hint: hint.map(Into::into),
            hint_accent: false,
            mark: None,
            mark_accent: false,
            action,
            separator: false,
            header: false,
        }
    }

    fn check(label: impl Into<String>, checked: bool, action: Option<MainMenuAction>) -> Self {
        Self {
            label: label.into(),
            hint: None,
            hint_accent: false,
            mark: checked.then_some('✓'),
            mark_accent: checked,
            action,
            separator: false,
            header: false,
        }
    }

    fn badge(
        label: impl Into<String>,
        badge: impl Into<String>,
        active: bool,
        action: Option<MainMenuAction>,
    ) -> Self {
        Self {
            label: label.into(),
            hint: Some(badge.into()),
            hint_accent: active,
            mark: None,
            mark_accent: false,
            action,
            separator: false,
            header: false,
        }
    }

    fn separator() -> Self {
        Self {
            label: String::new(),
            hint: None,
            hint_accent: false,
            mark: None,
            mark_accent: false,
            action: None,
            separator: true,
            header: false,
        }
    }

    fn header(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            hint: None,
            hint_accent: false,
            mark: None,
            mark_accent: false,
            action: None,
            separator: false,
            header: true,
        }
    }

    fn info(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            hint: None,
            hint_accent: false,
            mark: None,
            mark_accent: false,
            action: None,
            separator: false,
            header: false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct MainMenuState {
    pub category: MenuCategory,
    pub selected: Option<usize>,
    items: Vec<MenuItem>,
}

#[derive(Clone, Debug)]
pub struct RenderedMainMenu {
    pub cols: u16,
    pub rows: u16,
    pub cells: Vec<Cell>,
    pub row_actions: Vec<(u16, usize, MainMenuAction)>,
    pub highlight_row: Option<u16>,
}

impl RenderedMainMenu {
    pub fn action_for_row(&self, local_row: u16) -> Option<(usize, MainMenuAction)> {
        self.row_actions
            .iter()
            .find(|(row, _, _)| *row == local_row)
            .map(|(_, idx, action)| (*idx, *action))
    }
}

impl MainMenuState {
    pub fn build(category: MenuCategory, ctx: &MenuContext<'_>) -> Self {
        let items = build_items(category, ctx);
        let selected = items
            .iter()
            .enumerate()
            .find_map(|(i, item)| item.action.is_some().then_some(i));
        Self {
            category,
            selected,
            items,
        }
    }

    /// Rebuilds the item list while keeping the same highlighted row index if still interactive.
    pub fn refresh(&mut self, ctx: &MenuContext<'_>) {
        let prev = self.selected;
        self.items = build_items(self.category, ctx);
        self.selected = prev
            .filter(|&i| self.items.get(i).is_some_and(|item| item.action.is_some()))
            .or_else(|| {
                self.items
                    .iter()
                    .enumerate()
                    .find_map(|(i, item)| item.action.is_some().then_some(i))
            });
    }

    pub fn step_selection(&mut self, delta: isize) {
        let selectable: Vec<usize> = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(i, item)| item.action.is_some().then_some(i))
            .collect();
        if selectable.is_empty() {
            self.selected = None;
            return;
        }
        let next = match self.selected.and_then(|cur| selectable.iter().position(|&i| i == cur)) {
            Some(pos) => (pos as isize + delta).rem_euclid(selectable.len() as isize) as usize,
            None if delta >= 0 => 0,
            None => selectable.len() - 1,
        };
        self.selected = Some(selectable[next]);
    }

    pub fn selected_action(&self) -> Option<MainMenuAction> {
        self.selected
            .and_then(|idx| self.items.get(idx))
            .and_then(|item| item.action)
    }

    pub fn render(&self, theme: Theme, max_cols: u16) -> RenderedMainMenu {
        let has_gutter = self.items.iter().any(|item| item.mark.is_some());
        let gutter_w = if has_gutter { 2usize } else { 0 };

        let mut needed = 28usize;
        for item in &self.items {
            if item.separator {
                continue;
            }
            let label_w = str_width(&item.label);
            let hint_w = item.hint.as_deref().map(|h| str_width(h) + 3).unwrap_or(0);
            needed = needed.max(1 + gutter_w + label_w + hint_w + 1);
        }
        let min_cols = 24u16.min(max_cols.max(16));
        let cols = (needed as u16).clamp(min_cols, max_cols.max(min_cols).min(48));
        let rows = self.items.len() as u16;
        let w = usize::from(cols);
        let bg = theme.bg.pack();
        let fg = theme.fg.pack();
        let muted = theme.muted.pack();
        let accent = theme.accent.pack();
        let mut cells = vec![Cell::blank(fg, bg); w * usize::from(rows)];
        let mut row_actions = Vec::new();
        let mut highlight_row = None;

        for (idx, item) in self.items.iter().enumerate() {
            let row = idx as u16;
            let row_slice = &mut cells[idx * w..(idx + 1) * w];
            if item.separator {
                for cell in row_slice.iter_mut().take(w.saturating_sub(1)).skip(1) {
                    *cell = Cell {
                        cp: u32::from('─'),
                        fg: muted,
                        bg,
                        flags: DIM,
                    };
                }
                continue;
            }
            if item.header {
                paint_cells(
                    &mut row_slice[1..w.saturating_sub(1)],
                    &item.label,
                    muted,
                    bg,
                    DIM,
                );
                continue;
            }
            let enabled = item.action.is_some();
            let is_selected = self.selected == Some(idx) && enabled;
            if is_selected {
                highlight_row = Some(row);
            }
            if let Some(action) = item.action {
                row_actions.push((row, idx, action));
            }
            let text_fg = if !enabled {
                muted
            } else {
                fg
            };
            let text_flags = if !enabled {
                DIM
            } else if is_selected {
                BOLD
            } else {
                0
            };

            let col = 1usize + gutter_w;
            if let Some(mark) = item.mark
                && 1 < w
            {
                row_slice[1] = Cell {
                    cp: u32::from(mark),
                    fg: if item.mark_accent { accent } else { text_fg },
                    bg,
                    flags: if item.mark_accent { BOLD } else { 0 },
                };
            }

            let right_edge = w.saturating_sub(1);
            let mut label_end = right_edge;
            if let Some(hint) = item.hint.as_deref() {
                let max_hint = (right_edge.saturating_sub(col) / 2).clamp(8, 22);
                let fitted_hint = fit_tail(hint, max_hint);
                let hint_w = str_width(&fitted_hint);
                if col + 3 + hint_w <= right_edge {
                    let hint_start = right_edge - hint_w;
                    let hint_fg = if item.hint_accent && enabled {
                        accent
                    } else {
                        muted
                    };
                    let hint_flags = if !enabled { DIM } else { 0 };
                    paint_cells(&mut row_slice[hint_start..right_edge], &fitted_hint, hint_fg, bg, hint_flags);
                    label_end = hint_start.saturating_sub(1);
                }
            }
            if col < label_end {
                let room = label_end - col;
                let fitted_label = fit_head(&item.label, room);
                paint_cells(&mut row_slice[col..label_end], &fitted_label, text_fg, bg, text_flags);
            }
        }

        RenderedMainMenu {
            cols,
            rows,
            cells,
            row_actions,
            highlight_row,
        }
    }
}

fn build_items(category: MenuCategory, ctx: &MenuContext<'_>) -> Vec<MenuItem> {
    let k_new = ctx.keymap.menu_hint(KeyAction::NewTab);
    let k_reopen = ctx.keymap.menu_hint(KeyAction::ReopenTab);
    let k_rename = ctx.keymap.menu_hint(KeyAction::RenameTab);
    let k_close = ctx.keymap.menu_hint(KeyAction::CloseTab);
    let k_settings = ctx.keymap.menu_hint(KeyAction::Settings);
    let k_copy = ctx.keymap.menu_hint(KeyAction::Copy);
    let k_paste = ctx.keymap.menu_hint(KeyAction::Paste);
    let k_find = ctx.keymap.menu_hint(KeyAction::Find);
    let k_bottom = ctx.keymap.menu_hint(KeyAction::ScrollBottom);
    let k_limits = ctx.keymap.menu_hint(KeyAction::Limits);
    let k_mobile = ctx.keymap.menu_hint(KeyAction::Mobile);

    match category {
        MenuCategory::File => {
            let has_tabs = ctx.tab_count > 0;
            vec![
                MenuItem::entry("New Tab", k_new, Some(MainMenuAction::NewTab)),
                MenuItem::entry(
                    "Duplicate Tab",
                    None::<&str>,
                    has_tabs.then_some(MainMenuAction::DuplicateTab),
                ),
                MenuItem::entry(
                    "Rename Tab…",
                    k_rename,
                    has_tabs.then_some(MainMenuAction::RenameTab),
                ),
                MenuItem::entry(
                    "Reopen Closed Tab",
                    k_reopen,
                    ctx.has_closed_tabs.then_some(MainMenuAction::ReopenClosedTab),
                ),
                MenuItem::separator(),
                MenuItem::entry(
                    "Close Tab",
                    k_close,
                    has_tabs.then_some(MainMenuAction::CloseTab),
                ),
                MenuItem::entry(
                    "Close Other Tabs",
                    None::<&str>,
                    (ctx.tab_count > 1).then_some(MainMenuAction::CloseOtherTabs),
                ),
                MenuItem::entry(
                    "Close Tabs to the Right",
                    None::<&str>,
                    (ctx.active_tab + 1 < ctx.tab_count).then_some(MainMenuAction::CloseTabsToRight),
                ),
                MenuItem::separator(),
                MenuItem::entry("Settings…", k_settings, Some(MainMenuAction::OpenSettings)),
                MenuItem::badge(
                    "Restore Tabs",
                    ctx.restore.panel_badge(),
                    ctx.restore != RestoreMode::Off,
                    Some(MainMenuAction::CycleRestore),
                ),
                MenuItem::separator(),
                MenuItem::entry("Exit", None::<&str>, Some(MainMenuAction::Exit)),
            ]
        }
        MenuCategory::Edit => vec![
            MenuItem::entry(
                "Copy",
                k_copy,
                ctx.has_selection.then_some(MainMenuAction::Copy),
            ),
            MenuItem::entry("Paste", k_paste, Some(MainMenuAction::Paste)),
            MenuItem::separator(),
            MenuItem::entry("Find in Tab…", k_find, Some(MainMenuAction::Find)),
            MenuItem::entry(
                "Jump to Bottom",
                k_bottom,
                ctx.scrolled_up.then_some(MainMenuAction::JumpToBottom),
            ),
            MenuItem::separator(),
            MenuItem::entry(
                "Clear Selection",
                None::<&str>,
                ctx.has_selection.then_some(MainMenuAction::ClearSelection),
            ),
        ],
        MenuCategory::View => {
            let mut items = vec![
                MenuItem::entry(
                    "Increase Font Size",
                    Some(format!("{:.0} px  +", ctx.font_size)),
                    Some(MainMenuAction::FontLarger),
                ),
                MenuItem::entry("Decrease Font Size", Some("−"), Some(MainMenuAction::FontSmaller)),
                MenuItem::entry(
                    "Next Font",
                    Some(fit_tail(ctx.font_name, 16)),
                    Some(MainMenuAction::NextFont),
                ),
                MenuItem::separator(),
                MenuItem::check("Glass Mode", ctx.glass, Some(MainMenuAction::ToggleGlass)),
                MenuItem::entry(
                    "Glass Look Tuner…",
                    None::<&str>,
                    Some(MainMenuAction::OpenGlassLook),
                ),
                MenuItem::badge(
                    "Tab Icons",
                    ctx.tab_icons.panel_badge(),
                    ctx.tab_icons == TabIconsMode::Robots,
                    Some(MainMenuAction::ToggleTabIcons),
                ),
                MenuItem::separator(),
                MenuItem::header("THEME"),
            ];
            for (idx, theme) in color::THEMES.iter().enumerate() {
                let active = idx == ctx.style_index;
                items.push(MenuItem {
                    label: theme.name.to_string(),
                    hint: None,
                    hint_accent: false,
                    mark: active.then_some('✓'),
                    mark_accent: active,
                    action: Some(MainMenuAction::SelectTheme(idx)),
                    separator: false,
                    header: false,
                });
            }
            items.push(MenuItem::separator());
            items.push(MenuItem::entry(
                if ctx.maximized { "Restore Window" } else { "Maximize Window" },
                None::<&str>,
                Some(MainMenuAction::ToggleMaximize),
            ));
            items
        }
        MenuCategory::Tools => {
            let limits_badge = match (k_limits.as_deref(), ctx.limits_health) {
                (Some(k), LimitsHealth::Crit) => Some(format!("{k}  !")),
                (Some(k), LimitsHealth::Warn) => Some(format!("{k}  •")),
                (Some(k), LimitsHealth::Ok) => Some(k.to_string()),
                (None, LimitsHealth::Crit) => Some("!".to_string()),
                (None, LimitsHealth::Warn) => Some("•".to_string()),
                (None, LimitsHealth::Ok) => None,
            };
            let mobile_label = match (k_mobile.as_deref(), ctx.remote_running) {
                (Some(k), true) => Some(format!("{k}  • Live")),
                (Some(k), false) => Some(k.to_string()),
                (None, true) => Some("• Live".to_string()),
                (None, false) => None,
            };
            vec![
                MenuItem {
                    label: "AI Limits…".to_string(),
                    hint: limits_badge,
                    hint_accent: ctx.limits_health != LimitsHealth::Ok,
                    mark: None,
                    mark_accent: false,
                    action: Some(MainMenuAction::OpenLimits),
                    separator: false,
                    header: false,
                },
                MenuItem::separator(),
                MenuItem {
                    label: "Mobile Companion…".to_string(),
                    hint: mobile_label,
                    hint_accent: ctx.remote_running,
                    mark: None,
                    mark_accent: false,
                    action: Some(MainMenuAction::OpenMobile),
                    separator: false,
                    header: false,
                },
                MenuItem::check(
                    "Mobile Server",
                    ctx.remote_running || ctx.remote_enabled,
                    Some(MainMenuAction::ToggleRemote),
                ),
                MenuItem::separator(),
                MenuItem {
                    label: "Voice Dictation".to_string(),
                    hint: Some(if ctx.voice_active {
                        "● Recording".to_string()
                    } else {
                        "Copilot/RCtrl".to_string()
                    }),
                    hint_accent: ctx.voice_active,
                    mark: None,
                    mark_accent: false,
                    action: ctx.voice_supported.then_some(MainMenuAction::ToggleVoice),
                    separator: false,
                    header: false,
                },
            ]
        }
        MenuCategory::Help => vec![
            MenuItem::entry("Keyboard Shortcuts…", None::<&str>, Some(MainMenuAction::OpenShortcuts)),
            MenuItem::entry("Open ui.conf…", None::<&str>, Some(MainMenuAction::OpenConfigFile)),
            MenuItem::separator(),
            MenuItem::info(format!("Rustty v{}", env!("CARGO_PKG_VERSION"))),
        ],
    }
}

fn str_width(s: &str) -> usize {
    s.chars().filter_map(UnicodeWidthChar::width).sum()
}

fn fit_head(text: &str, max_w: usize) -> String {
    if str_width(text) <= max_w {
        return text.to_string();
    }
    if max_w == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let w = ch.width().unwrap_or(0);
        if used + w + 1 > max_w {
            out.push('…');
            break;
        }
        out.push(ch);
        used += w;
    }
    out
}

fn fit_tail(text: &str, max_w: usize) -> String {
    if str_width(text) <= max_w {
        return text.to_string();
    }
    if max_w <= 1 {
        return "…".to_string();
    }
    let mut chars: Vec<char> = Vec::new();
    let mut used = 1;
    for ch in text.chars().rev() {
        let w = ch.width().unwrap_or(0);
        if used + w > max_w {
            break;
        }
        chars.push(ch);
        used += w;
    }
    chars.reverse();
    let mut out = String::with_capacity(text.len());
    out.push('…');
    out.extend(chars);
    out
}

fn paint_cells(row: &mut [Cell], text: &str, fg: u32, bg: u32, flags: u32) {
    let mut col = 0usize;
    for ch in text.chars() {
        let w = ch.width().unwrap_or(0);
        if w == 0 || col >= row.len() {
            continue;
        }
        if col + w > row.len() {
            break;
        }
        row[col] = Cell {
            cp: u32::from(ch),
            fg,
            bg,
            flags,
        };
        col += w;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_ctx() -> MenuContext<'static> {
        static DEFAULT_MAP: std::sync::OnceLock<Keymap> = std::sync::OnceLock::new();
        MenuContext {
            tab_count: 3,
            active_tab: 1,
            has_closed_tabs: false,
            has_selection: false,
            scrolled_up: false,
            maximized: false,
            font_name: "JetBrainsMono Nerd Font",
            font_size: 21.0,
            style_index: 2,
            glass: true,
            limits_health: LimitsHealth::Ok,
            tab_icons: TabIconsMode::Robots,
            restore: RestoreMode::Always,
            remote_enabled: true,
            remote_running: true,
            voice_supported: false,
            voice_active: false,
            keymap: DEFAULT_MAP.get_or_init(Keymap::default),
        }
    }

    #[test]
    fn category_cycles_wrap_around() {
        assert_eq!(MenuCategory::File.prev(), MenuCategory::Help);
        assert_eq!(MenuCategory::Help.next(), MenuCategory::File);
        assert_eq!(MenuCategory::View.next(), MenuCategory::Tools);
    }

    #[test]
    fn all_five_categories_render_cleanly_and_mark_active_theme() {
        let ctx = sample_ctx();
        let theme = color::theme(ctx.style_index);
        for cat in MenuCategory::ALL {
            let state = MainMenuState::build(cat, &ctx);
            let rendered = state.render(theme, 44);
            assert!(rendered.cols >= 24 && rendered.cols <= 44);
            assert_eq!(rendered.cells.len(), usize::from(rendered.cols) * usize::from(rendered.rows));
            assert!(!rendered.row_actions.is_empty());
            assert!(rendered.highlight_row.is_some());
            let text: String = rendered.cells.iter().filter_map(|c| char::from_u32(c.cp)).collect();
            assert!(!text.contains("[ on]") && !text.contains("[off]"), "unexpected bracket badge in {cat:?}");
            if cat == MenuCategory::View {
                let has_check = rendered.cells.iter().any(|c| c.cp == u32::from('✓'));
                assert!(has_check, "active theme/glass must display a checkmark");
            }
            if cat == MenuCategory::Tools {
                assert!(text.contains("AI Limits…"));
                assert!(!text.contains("AI Limits Addon"));
                assert!(rendered.cells.iter().any(|c| c.cp == u32::from('✓')));
            }
        }
    }

    #[test]
    fn step_selection_skips_disabled_and_separators() {
        let ctx = sample_ctx();
        let mut state = MainMenuState::build(MenuCategory::Edit, &ctx);
        // has_selection is false and scrolled_up is false, so only Paste and Find are enabled.
        assert_eq!(state.selected_action(), Some(MainMenuAction::Paste));
        state.step_selection(1);
        assert_eq!(state.selected_action(), Some(MainMenuAction::Find));
        state.step_selection(1);
        assert_eq!(state.selected_action(), Some(MainMenuAction::Paste));
    }

    #[test]
    fn menu_reflects_custom_keymap_bindings() {
        let mut map = Keymap::default();
        map.apply_config("new_tab", "Ctrl+Alt+N");
        let mut ctx = sample_ctx();
        ctx.keymap = &map;
        let rendered = MainMenuState::build(MenuCategory::File, &ctx).render(color::theme(0), 44);
        let text: String = rendered.cells.iter().filter_map(|c| char::from_u32(c.cp)).collect();
        assert!(text.contains("Ctrl+Alt+N"), "menu should display custom New Tab binding");
    }
}
