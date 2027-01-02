//! Editable keyboard shortcuts persisted in `ui.conf`.

use winit::event::{ElementState, KeyEvent};
use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey};
use winit::platform::modifier_supplement::KeyEventExtModifierSupplement;

use crate::keymap::KeyToken as T;

/// Every user-customizable keyboard shortcut in Rustty.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum KeyAction {
    NewTab,
    ReopenTab,
    CloseTab,
    RenameTab,
    NextTab,
    PrevTab,
    Copy,
    Paste,
    Find,
    ScrollUp,
    ScrollDown,
    ScrollBottom,
    Settings,
    Limits,
    Mobile,
    MainMenu,
}

impl KeyAction {
    pub const ALL: [KeyAction; 16] = [
        Self::NewTab,
        Self::ReopenTab,
        Self::CloseTab,
        Self::RenameTab,
        Self::NextTab,
        Self::PrevTab,
        Self::Copy,
        Self::Paste,
        Self::Find,
        Self::ScrollUp,
        Self::ScrollDown,
        Self::ScrollBottom,
        Self::Settings,
        Self::Limits,
        Self::Mobile,
        Self::MainMenu,
    ];

    pub const fn index(self) -> usize {
        self as usize
    }

    pub const fn id(self) -> &'static str {
        match self {
            Self::NewTab => "new_tab",
            Self::ReopenTab => "reopen_tab",
            Self::CloseTab => "close_tab",
            Self::RenameTab => "rename_tab",
            Self::NextTab => "next_tab",
            Self::PrevTab => "prev_tab",
            Self::Copy => "copy",
            Self::Paste => "paste",
            Self::Find => "find",
            Self::ScrollUp => "scroll_up",
            Self::ScrollDown => "scroll_down",
            Self::ScrollBottom => "scroll_bottom",
            Self::Settings => "settings",
            Self::Limits => "limits",
            Self::Mobile => "mobile",
            Self::MainMenu => "main_menu",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::NewTab => "New tab",
            Self::ReopenTab => "Reopen closed tab",
            Self::CloseTab => "Close tab",
            Self::RenameTab => "Rename tab",
            Self::NextTab => "Next tab",
            Self::PrevTab => "Previous tab",
            Self::Copy => "Copy",
            Self::Paste => "Paste",
            Self::Find => "Find in tab",
            Self::ScrollUp => "Scroll up",
            Self::ScrollDown => "Scroll down",
            Self::ScrollBottom => "Jump to bottom",
            Self::Settings => "Settings",
            Self::Limits => "AI Limits",
            Self::Mobile => "Mobile companion",
            Self::MainMenu => "Main menu",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        let trimmed = id.trim();
        Self::ALL.into_iter().find(|action| action.id() == trimmed)
    }

    pub const fn default_chord(self) -> KeyChord {
        #[cfg(target_os = "macos")]
        {
            match self {
                Self::NewTab => KeyChord::new(false, false, false, true, T::Char('t')),
                Self::ReopenTab => KeyChord::new(false, false, true, true, T::Char('t')),
                Self::CloseTab => KeyChord::new(false, false, false, true, T::Char('w')),
                Self::RenameTab => KeyChord::new(true, true, true, false, T::Char('w')),
                Self::NextTab => KeyChord::new(true, false, false, false, T::Tab),
                Self::PrevTab => KeyChord::new(true, false, true, false, T::Tab),
                Self::Copy => KeyChord::new(false, false, false, true, T::Char('c')),
                Self::Paste => KeyChord::new(false, false, false, true, T::Char('v')),
                Self::Find => KeyChord::new(false, false, false, true, T::Char('f')),
                Self::ScrollUp => KeyChord::new(false, false, true, false, T::PageUp),
                Self::ScrollDown => KeyChord::new(false, false, true, false, T::PageDown),
                Self::ScrollBottom => KeyChord::new(false, false, true, false, T::End),
                Self::Settings => KeyChord::new(false, false, false, true, T::Char(',')),
                Self::Limits => KeyChord::new(false, false, true, true, T::Char('l')),
                Self::Mobile => KeyChord::new(false, false, true, true, T::Char('m')),
                Self::MainMenu => KeyChord::new(false, false, false, false, T::F(10)),
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            match self {
                Self::NewTab => KeyChord::new(true, false, true, false, T::Char('t')),
                Self::ReopenTab => KeyChord::new(false, true, true, false, T::Char('t')),
                Self::CloseTab => KeyChord::new(true, false, true, false, T::Char('w')),
                Self::RenameTab => KeyChord::new(true, true, true, false, T::Char('w')),
                Self::NextTab => KeyChord::new(true, false, false, false, T::Tab),
                Self::PrevTab => KeyChord::new(true, false, true, false, T::Tab),
                Self::Copy => KeyChord::new(true, false, true, false, T::Char('c')),
                Self::Paste => KeyChord::new(true, false, true, false, T::Char('v')),
                Self::Find => KeyChord::new(true, false, false, false, T::Char('f')),
                Self::ScrollUp => KeyChord::new(false, false, true, false, T::PageUp),
                Self::ScrollDown => KeyChord::new(false, false, true, false, T::PageDown),
                Self::ScrollBottom => KeyChord::new(false, false, true, false, T::End),
                Self::Settings => KeyChord::new(true, false, false, false, T::Char(',')),
                Self::Limits => KeyChord::new(true, false, true, false, T::Char('l')),
                Self::Mobile => KeyChord::new(true, false, true, false, T::Char('m')),
                Self::MainMenu => KeyChord::new(false, false, false, false, T::F(10)),
            }
        }
    }
}

/// Normalized key identifier stored inside a `KeyChord`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum KeyToken {
    /// Lowercase ASCII printable character (`'!'..='~'`).
    Char(char),
    Tab,
    Enter,
    Space,
    Backspace,
    Delete,
    Insert,
    Home,
    End,
    PageUp,
    PageDown,
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    F(u8),
}

impl KeyToken {
    fn config_name(self) -> String {
        match self {
            Self::Char(ch) if ch.is_ascii_lowercase() => ch.to_ascii_uppercase().to_string(),
            Self::Char(ch) => ch.to_string(),
            Self::Tab => "Tab".to_string(),
            Self::Enter => "Enter".to_string(),
            Self::Space => "Space".to_string(),
            Self::Backspace => "Backspace".to_string(),
            Self::Delete => "Delete".to_string(),
            Self::Insert => "Insert".to_string(),
            Self::Home => "Home".to_string(),
            Self::End => "End".to_string(),
            Self::PageUp => "PageUp".to_string(),
            Self::PageDown => "PageDown".to_string(),
            Self::ArrowUp => "Up".to_string(),
            Self::ArrowDown => "Down".to_string(),
            Self::ArrowLeft => "Left".to_string(),
            Self::ArrowRight => "Right".to_string(),
            Self::F(n) => format!("F{n}"),
        }
    }

    fn display_name(self) -> String {
        match self {
            Self::ArrowUp => "↑".to_string(),
            Self::ArrowDown => "↓".to_string(),
            Self::ArrowLeft => "←".to_string(),
            Self::ArrowRight => "→".to_string(),
            other => other.config_name(),
        }
    }

    fn parse(token: &str) -> Option<Self> {
        let trimmed = token.trim();
        if trimmed.is_empty() {
            return None;
        }
        let lower = trimmed.to_ascii_lowercase();
        match lower.as_str() {
            "tab" => return Some(Self::Tab),
            "enter" | "return" => return Some(Self::Enter),
            "space" => return Some(Self::Space),
            "backspace" | "bs" => return Some(Self::Backspace),
            "delete" | "del" => return Some(Self::Delete),
            "insert" | "ins" => return Some(Self::Insert),
            "home" => return Some(Self::Home),
            "end" => return Some(Self::End),
            "pageup" | "pgup" => return Some(Self::PageUp),
            "pagedown" | "pgdn" => return Some(Self::PageDown),
            "up" | "arrowup" | "↑" => return Some(Self::ArrowUp),
            "down" | "arrowdown" | "↓" => return Some(Self::ArrowDown),
            "left" | "arrowleft" | "←" => return Some(Self::ArrowLeft),
            "right" | "arrowright" | "→" => return Some(Self::ArrowRight),
            _ => {}
        }
        if let Some(num) = lower.strip_prefix('f')
            && let Ok(n) = num.parse::<u8>()
            && (1..=12).contains(&n)
        {
            return Some(Self::F(n));
        }
        let mut chars = trimmed.chars();
        let ch = chars.next()?;
        if chars.next().is_none() && ch.is_ascii() && ('!'..='~').contains(&ch) {
            return Some(Self::Char(ch.to_ascii_lowercase()));
        }
        None
    }

    fn from_named(named: NamedKey) -> Option<Self> {
        match named {
            NamedKey::Tab => Some(Self::Tab),
            NamedKey::Enter => Some(Self::Enter),
            NamedKey::Space => Some(Self::Space),
            NamedKey::Backspace => Some(Self::Backspace),
            NamedKey::Delete => Some(Self::Delete),
            NamedKey::Insert => Some(Self::Insert),
            NamedKey::Home => Some(Self::Home),
            NamedKey::End => Some(Self::End),
            NamedKey::PageUp => Some(Self::PageUp),
            NamedKey::PageDown => Some(Self::PageDown),
            NamedKey::ArrowUp => Some(Self::ArrowUp),
            NamedKey::ArrowDown => Some(Self::ArrowDown),
            NamedKey::ArrowLeft => Some(Self::ArrowLeft),
            NamedKey::ArrowRight => Some(Self::ArrowRight),
            NamedKey::F1 => Some(Self::F(1)),
            NamedKey::F2 => Some(Self::F(2)),
            NamedKey::F3 => Some(Self::F(3)),
            NamedKey::F4 => Some(Self::F(4)),
            NamedKey::F5 => Some(Self::F(5)),
            NamedKey::F6 => Some(Self::F(6)),
            NamedKey::F7 => Some(Self::F(7)),
            NamedKey::F8 => Some(Self::F(8)),
            NamedKey::F9 => Some(Self::F(9)),
            NamedKey::F10 => Some(Self::F(10)),
            NamedKey::F11 => Some(Self::F(11)),
            NamedKey::F12 => Some(Self::F(12)),
            _ => None,
        }
    }

    fn from_key_char(key: &Key) -> Option<Self> {
        let Key::Character(value) = key else { return None };
        let mut chars = value.chars();
        let ch = chars.next()?;
        if chars.next().is_none() && ch.is_ascii() && ('!'..='~').contains(&ch) {
            Some(Self::Char(ch.to_ascii_lowercase()))
        } else {
            None
        }
    }

    fn from_physical(code: KeyCode) -> Option<Self> {
        let ch = match code {
            KeyCode::KeyA => 'a',
            KeyCode::KeyB => 'b',
            KeyCode::KeyC => 'c',
            KeyCode::KeyD => 'd',
            KeyCode::KeyE => 'e',
            KeyCode::KeyF => 'f',
            KeyCode::KeyG => 'g',
            KeyCode::KeyH => 'h',
            KeyCode::KeyI => 'i',
            KeyCode::KeyJ => 'j',
            KeyCode::KeyK => 'k',
            KeyCode::KeyL => 'l',
            KeyCode::KeyM => 'm',
            KeyCode::KeyN => 'n',
            KeyCode::KeyO => 'o',
            KeyCode::KeyP => 'p',
            KeyCode::KeyQ => 'q',
            KeyCode::KeyR => 'r',
            KeyCode::KeyS => 's',
            KeyCode::KeyT => 't',
            KeyCode::KeyU => 'u',
            KeyCode::KeyV => 'v',
            KeyCode::KeyW => 'w',
            KeyCode::KeyX => 'x',
            KeyCode::KeyY => 'y',
            KeyCode::KeyZ => 'z',
            KeyCode::Digit0 => '0',
            KeyCode::Digit1 => '1',
            KeyCode::Digit2 => '2',
            KeyCode::Digit3 => '3',
            KeyCode::Digit4 => '4',
            KeyCode::Digit5 => '5',
            KeyCode::Digit6 => '6',
            KeyCode::Digit7 => '7',
            KeyCode::Digit8 => '8',
            KeyCode::Digit9 => '9',
            KeyCode::Comma => ',',
            KeyCode::Period => '.',
            KeyCode::Minus => '-',
            KeyCode::Equal => '=',
            KeyCode::Slash => '/',
            KeyCode::BracketLeft => '[',
            KeyCode::BracketRight => ']',
            KeyCode::Semicolon => ';',
            KeyCode::Quote => '\'',
            KeyCode::Backquote => '`',
            KeyCode::Backslash => '\\',
            _ => return None,
        };
        Some(Self::Char(ch))
    }
}

/// Modifier + key combination bound to a `KeyAction`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct KeyChord {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub super_key: bool,
    pub key: KeyToken,
}

impl KeyChord {
    pub const fn new(ctrl: bool, alt: bool, shift: bool, super_key: bool, key: KeyToken) -> Self {
        Self { ctrl, alt, shift, super_key, key }
    }

    /// Rejects bare typing keys so users cannot accidentally break terminal input.
    pub fn is_bindable(self) -> bool {
        if self.ctrl || self.alt || self.super_key {
            return true;
        }
        if matches!(self.key, KeyToken::F(_)) {
            return true;
        }
        self.shift
            && matches!(
                self.key,
                KeyToken::PageUp
                    | KeyToken::PageDown
                    | KeyToken::Home
                    | KeyToken::End
                    | KeyToken::Insert
                    | KeyToken::Delete
                    | KeyToken::Tab
                    | KeyToken::ArrowUp
                    | KeyToken::ArrowDown
                    | KeyToken::ArrowLeft
                    | KeyToken::ArrowRight
            )
    }

    pub fn from_event(event: &KeyEvent, mods: ModifiersState) -> Option<Self> {
        if event.state == ElementState::Released || is_modifier_key(&event.logical_key) {
            return None;
        }
        let key = match event.logical_key.as_ref() {
            Key::Named(named) => KeyToken::from_named(named),
            _ => None,
        }
        .or_else(|| KeyToken::from_key_char(&event.key_without_modifiers()))
        .or_else(|| KeyToken::from_key_char(&event.logical_key))
        .or_else(|| match event.physical_key {
            PhysicalKey::Code(code) => KeyToken::from_physical(code),
            _ => None,
        })?;
        Some(Self {
            ctrl: mods.control_key(),
            alt: mods.alt_key(),
            shift: mods.shift_key(),
            super_key: mods.super_key(),
            key,
        })
    }

    pub fn parse(spec: &str) -> Option<Self> {
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            return None;
        }
        let (mod_part, explicit_plus) = if let Some(prefix) = trimmed.strip_suffix("++") {
            (prefix, true)
        } else {
            (trimmed, false)
        };
        let mut ctrl = false;
        let mut alt = false;
        let mut shift = false;
        let mut super_key = false;

        let parts: Vec<&str> = mod_part.split('+').map(str::trim).filter(|p| !p.is_empty()).collect();
        let (mod_tokens, key_token) = if explicit_plus {
            (parts.as_slice(), KeyToken::Char('+'))
        } else {
            let (last, rest) = parts.split_last()?;
            (rest, KeyToken::parse(last)?)
        };

        for part in mod_tokens {
            match part.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => ctrl = true,
                "alt" | "opt" | "option" => alt = true,
                "shift" => shift = true,
                "super" | "cmd" | "meta" | "win" => super_key = true,
                _ => return None,
            }
        }
        Some(Self { ctrl, alt, shift, super_key, key: key_token })
    }

    pub fn to_config_str(self) -> String {
        let mut parts: Vec<String> = Vec::with_capacity(5);
        if self.ctrl {
            parts.push("Ctrl".to_string());
        }
        if self.alt {
            parts.push("Alt".to_string());
        }
        if self.shift {
            parts.push("Shift".to_string());
        }
        if self.super_key {
            parts.push("Super".to_string());
        }
        parts.push(self.key.config_name());
        parts.join("+")
    }

    /// `+`-separated token list rendered as GPU keycaps in `Settings → Keymap`.
    pub fn keycap_display(self) -> String {
        let mut parts: Vec<String> = Vec::with_capacity(5);
        if self.ctrl {
            parts.push("Ctrl".to_string());
        }
        if self.alt {
            parts.push("Alt".to_string());
        }
        if self.shift {
            parts.push("Shift".to_string());
        }
        if self.super_key {
            parts.push(if cfg!(target_os = "macos") { "⌘" } else { "Super" }.to_string());
        }
        parts.push(self.key.display_name());
        parts.join("+")
    }

    /// Compact shortcut label for dropdown menus.
    pub fn menu_display(self) -> String {
        #[cfg(target_os = "macos")]
        if self.super_key {
            let mut out = String::new();
            if self.ctrl {
                out.push('⌃');
            }
            if self.alt {
                out.push('⌥');
            }
            if self.shift {
                out.push('⇧');
            }
            out.push('⌘');
            out.push_str(&self.key.display_name());
            return out;
        }
        self.keycap_display()
    }
}

fn is_modifier_key(key: &Key) -> bool {
    matches!(
        key,
        Key::Named(
            NamedKey::Shift
                | NamedKey::Control
                | NamedKey::Alt
                | NamedKey::Super
                | NamedKey::AltGraph
                | NamedKey::CapsLock
                | NamedKey::NumLock
                | NamedKey::ScrollLock
                | NamedKey::Fn
                | NamedKey::FnLock
                | NamedKey::Meta
                | NamedKey::Hyper
                | NamedKey::Symbol
        )
    )
}

/// Active binding table mapping each `KeyAction` to an optional `KeyChord`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Keymap {
    bindings: [Option<KeyChord>; KeyAction::ALL.len()],
}

impl Default for Keymap {
    fn default() -> Self {
        let mut bindings = [None; KeyAction::ALL.len()];
        for action in KeyAction::ALL {
            bindings[action.index()] = Some(action.default_chord());
        }
        Self { bindings }
    }
}

impl Keymap {
    pub fn get(&self, action: KeyAction) -> Option<KeyChord> {
        self.bindings[action.index()]
    }

    pub fn is_overridden(&self, action: KeyAction) -> bool {
        self.get(action) != Some(action.default_chord())
    }

    pub fn has_overrides(&self) -> bool {
        KeyAction::ALL.into_iter().any(|action| self.is_overridden(action))
    }

    pub fn set(&mut self, action: KeyAction, chord: Option<KeyChord>) {
        self.bindings[action.index()] = chord;
    }

    /// Assigns `chord` to `action`, clearing any other action that previously held it.
    /// Returns the displaced action when a conflict was resolved.
    pub fn bind(&mut self, action: KeyAction, chord: KeyChord) -> Option<KeyAction> {
        let mut displaced = None;
        for other in KeyAction::ALL {
            if other != action && self.bindings[other.index()] == Some(chord) {
                self.bindings[other.index()] = None;
                displaced = Some(other);
            }
        }
        self.bindings[action.index()] = Some(chord);
        displaced
    }

    pub fn reset(&mut self, action: KeyAction) {
        let default = action.default_chord();
        for other in KeyAction::ALL {
            if other != action && self.bindings[other.index()] == Some(default) {
                self.bindings[other.index()] = None;
            }
        }
        self.bindings[action.index()] = Some(default);
    }

    pub fn reset_all(&mut self) {
        *self = Self::default();
    }

    pub fn match_chord(&self, chord: KeyChord) -> Option<KeyAction> {
        KeyAction::ALL
            .into_iter()
            .find(|&action| self.bindings[action.index()] == Some(chord))
    }

    pub fn match_event(&self, event: &KeyEvent, mods: ModifiersState) -> Option<KeyAction> {
        let chord = KeyChord::from_event(event, mods)?;
        self.match_chord(chord)
    }

    pub fn matches(&self, action: KeyAction, event: &KeyEvent, mods: ModifiersState) -> bool {
        self.get(action).is_some() && KeyChord::from_event(event, mods) == self.get(action)
    }

    pub fn menu_hint(&self, action: KeyAction) -> Option<String> {
        self.get(action).map(KeyChord::menu_display)
    }

    pub fn keycap_label(&self, action: KeyAction) -> Option<String> {
        self.get(action).map(KeyChord::keycap_display)
    }

    pub fn apply_config(&mut self, id: &str, value: &str) {
        let Some(action) = KeyAction::from_id(id) else {
            return;
        };
        let trimmed = value.trim();
        if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case("none")
            || trimmed.eq_ignore_ascii_case("unbound")
        {
            self.set(action, None);
            return;
        }
        if let Some(chord) = KeyChord::parse(trimmed)
            && chord.is_bindable()
        {
            self.bind(action, chord);
        }
    }

    pub fn config_lines(&self) -> String {
        let mut out = String::new();
        for action in KeyAction::ALL {
            if !self.is_overridden(action) {
                continue;
            }
            let val = self
                .get(action)
                .map(KeyChord::to_config_str)
                .unwrap_or_else(|| "none".to_string());
            out.push_str(&format!("keymap_{}={val}\n", action.id()));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_roundtrip_and_are_all_bindable_and_unique() {
        let map = Keymap::default();
        assert!(!map.has_overrides());
        for (i, action) in KeyAction::ALL.into_iter().enumerate() {
            let chord = map.get(action).expect("default binding");
            assert!(chord.is_bindable(), "{action:?} default must be bindable: {chord:?}");
            let parsed = KeyChord::parse(&chord.to_config_str()).expect("roundtrip parse");
            assert_eq!(parsed, chord, "{action:?} roundtrip failed");
            for other in KeyAction::ALL.into_iter().skip(i + 1) {
                assert_ne!(map.get(other), Some(chord), "duplicate default between {action:?} and {other:?}");
            }
        }
    }

    #[test]
    fn bind_resolves_conflicts_and_reset_restores_default() {
        let mut map = Keymap::default();
        let new_tab_chord = KeyAction::NewTab.default_chord();
        let displaced = map.bind(KeyAction::CloseTab, new_tab_chord);
        assert_eq!(displaced, Some(KeyAction::NewTab));
        assert_eq!(map.get(KeyAction::NewTab), None);
        assert_eq!(map.get(KeyAction::CloseTab), Some(new_tab_chord));
        assert_eq!(map.match_chord(new_tab_chord), Some(KeyAction::CloseTab));
        assert!(map.has_overrides());

        map.reset(KeyAction::NewTab);
        assert_eq!(map.get(KeyAction::NewTab), Some(new_tab_chord));
        assert_eq!(map.get(KeyAction::CloseTab), None);

        map.reset_all();
        assert!(!map.has_overrides());
        assert_eq!(map.get(KeyAction::CloseTab), Some(KeyAction::CloseTab.default_chord()));
    }

    #[test]
    fn config_lines_roundtrip_custom_and_unbound() {
        let mut map = Keymap::default();
        map.apply_config("new_tab", "Ctrl+Alt+K");
        map.apply_config("find", "none");
        map.apply_config("settings", "Ctrl+,");
        map.apply_config("main_menu", "F12");
        map.apply_config("paste", "Ctrl++");

        let lines = map.config_lines();
        assert!(lines.contains("keymap_new_tab=Ctrl+Alt+K\n"));
        assert!(lines.contains("keymap_find=none\n"));
        assert!(lines.contains("keymap_main_menu=F12\n"));
        assert!(lines.contains("keymap_paste=Ctrl++\n"));
        assert!(!lines.contains("keymap_settings="));

        let mut loaded = Keymap::default();
        for line in lines.lines() {
            if let Some((k, v)) = line.split_once('=')
                && let Some(id) = k.strip_prefix("keymap_")
            {
                loaded.apply_config(id, v);
            }
        }
        assert_eq!(loaded, map);
    }

    #[test]
    fn bindable_rules_protect_typing_keys() {
        assert!(!KeyChord::parse("a").unwrap().is_bindable());
        assert!(!KeyChord::parse("1").unwrap().is_bindable());
        assert!(!KeyChord::parse("Space").unwrap().is_bindable());
        assert!(!KeyChord::parse("Enter").unwrap().is_bindable());
        assert!(!KeyChord::parse("Shift+A").unwrap().is_bindable());
        assert!(KeyChord::parse("Ctrl+A").unwrap().is_bindable());
        assert!(KeyChord::parse("Alt+Left").unwrap().is_bindable());
        assert!(KeyChord::parse("Shift+PageUp").unwrap().is_bindable());
        assert!(KeyChord::parse("F10").unwrap().is_bindable());
        assert!(KeyChord::parse("Super+C").unwrap().is_bindable());
    }
}
