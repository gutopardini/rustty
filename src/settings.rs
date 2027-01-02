//! Appearance panel and the file that stores the choice.

use std::path::PathBuf;

use crate::cell::Cell;
use crate::color::{self, Theme, THEMES};
use crate::font::{self, FontChoice};
use crate::keymap::{KeyAction, Keymap};
use crate::session::RestoreMode;

/// Icon style displayed on tabs that have a running AI agent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TabIconsMode {
    #[default]
    Agents,
    Robots,
}

impl TabIconsMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "agents" | "agent" | "logos" => Some(Self::Agents),
            "robots" | "robot" => Some(Self::Robots),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Agents => "agents",
            Self::Robots => "robots",
        }
    }

    pub const fn next(self) -> Self {
        match self {
            Self::Agents => Self::Robots,
            Self::Robots => Self::Agents,
        }
    }

    pub const fn panel_badge(self) -> &'static str {
        match self {
            Self::Agents => "Agents",
            Self::Robots => "Robots",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Ui {
    pub open: bool,
    pub size: f32,
    pub style: usize,
    pub fonts: Vec<FontChoice>,
    pub font: usize,
    /// Directory where each new tab starts its shell.
    pub cwd: Option<PathBuf>,
    /// Translucent window with the desktop blurred behind it, and glass controls in the bars.
    pub glass: bool,
    /// Tab/session restoration policy (`crash`, `always`, `off`).
    pub restore: RestoreMode,
    /// Icon style on tabs with a running AI agent (`agents` or `robots`).
    pub tab_icons: TabIconsMode,
    /// Enables the embedded Mobile PWA server (Tailscale HTTPS + Web Push).
    pub remote: bool,
    /// Local loopback port for the Mobile PWA HTTP/WebSocket server.
    pub remote_port: u16,
    /// Optional shell command that prints JSON quota entries on demand when refreshing AI Limits.
    pub limits_cmd: Option<String>,
    /// Editable keyboard shortcuts persisted as `keymap_<id>=...` entries.
    pub keymap: Keymap,
    /// Frost, shadow, pill, sheets and spacing of glass mode. Each field is a key in the file.
    pub glass_tune: GlassTune,
}

/// Window tint used when `ui.conf` does not set `glass_opacity`.
pub const DEFAULT_GLASS_OPACITY: f32 = GlassTune::DEFAULT.opacity;

impl Ui {
    pub fn load() -> Self {
        let text = std::fs::read_to_string(config_path()).unwrap_or_default();
        let mut ui = Self {
            open: false,
            size: std::env::var("RUSTTY_FONT_SIZE")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(15.0f32)
                .clamp(11.0, 28.0),
            style: 0,
            fonts: font::font_choices(),
            font: 0,
            cwd: None,
            glass: false,
            restore: RestoreMode::default(),
            tab_icons: TabIconsMode::default(),
            remote: false,
            remote_port: crate::remote::DEFAULT_PORT,
            limits_cmd: None,
            keymap: Keymap::default(),
            glass_tune: GlassTune::default(),
        };
        ui.apply_text(&text);
        // The calibration keys are written once, so the file shows what can be tuned.
        if !text.contains("glass_body_top=") {
            ui.save();
        }
        ui
    }

    fn apply_text(&mut self, text: &str) {
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else { continue };
            let key = key.trim();
            let value = value.trim();
            if key.is_empty() || key.starts_with('#') {
                continue;
            }
            match key {
                "size" => {
                    if let Ok(size) = value.parse::<f32>() {
                        self.size = size.clamp(11.0, 28.0);
                    }
                }
                "style" => self.style = color::theme_index(value),
                "font" => self.select_path(PathBuf::from(value)),
                "glass" => self.glass = matches!(value, "on" | "true" | "1" | "yes"),
                // Legacy key kept accepted silently so older ui.conf files load cleanly.
                "limits" => {}
                "restore" => {
                    if let Some(mode) = RestoreMode::parse(value) {
                        self.restore = mode;
                    }
                }
                "tab_icons" => {
                    if let Some(mode) = TabIconsMode::parse(value) {
                        self.tab_icons = mode;
                    }
                }
                "remote" => self.remote = matches!(value, "on" | "true" | "1" | "yes"),
                "remote_port" => {
                    if let Ok(port) = value.parse::<u16>()
                        && port >= 1024
                    {
                        self.remote_port = port;
                    }
                }
                "limits_cmd" => {
                    self.limits_cmd = (!value.is_empty()).then(|| value.to_string());
                }
                "cwd" => {
                    let path = PathBuf::from(value);
                    if path.is_dir() {
                        self.cwd = Some(path);
                    }
                }
                _ if key.starts_with("keymap_") => {
                    if let Some(id) = key.strip_prefix("keymap_") {
                        self.keymap.apply_config(id, value);
                    }
                }
                _ => self.glass_tune.apply(key, value),
            }
        }
    }

    pub fn save(&self) {
        let path = config_path();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let font = self.fonts.get(self.font).map(|font| font.path.display().to_string()).unwrap_or_default();
        let cwd = self
            .cwd
            .as_ref()
            .map(|path| format!("cwd={}\n", path.display()))
            .unwrap_or_default();
        let limits_cmd = self
            .limits_cmd
            .as_ref()
            .map(|cmd| format!("limits_cmd={cmd}\n"))
            .unwrap_or_default();
        let glass = if self.glass { "on" } else { "off" };
        let restore = self.restore.as_str();
        let tab_icons = self.tab_icons.as_str();
        let remote = if self.remote { "on" } else { "off" };
        let remote_port = self.remote_port;
        let text = format!(
            "size={}\nstyle={}\nfont={}\nglass={glass}\nrestore={restore}\ntab_icons={tab_icons}\nremote={remote}\nremote_port={remote_port}\n{}{}{limits_cmd}{cwd}",
            self.size,
            color::theme(self.style).id,
            font,
            self.glass_tune.text(),
            self.keymap.config_lines()
        );
        if let Err(err) = std::fs::write(&path, text) {
            tracing::warn!(%err, path = %path.display(), "appearance was not saved");
        }
    }

    pub fn font_name(&self) -> &str {
        self.fonts.get(self.font).map(|font| font.name.as_str()).unwrap_or("mono")
    }

    pub fn font_path(&self) -> Option<&std::path::Path> {
        self.fonts.get(self.font).map(|font| font.path.as_path())
    }

    pub fn nudge_size(&mut self, delta: f32) {
        self.size = (self.size + delta).clamp(11.0, 28.0);
    }

    pub fn cycle_font(&mut self, delta: isize) {
        if self.fonts.is_empty() {
            return;
        }
        let len = self.fonts.len() as isize;
        self.font = (self.font as isize + delta).rem_euclid(len) as usize;
    }

    fn select_path(&mut self, path: PathBuf) {
        if let Some(index) = self.fonts.iter().position(|font| font.path == path) {
            self.font = index;
            return;
        }
        if path.is_file() {
            let name = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or("mono")
                .to_string();
            self.fonts.insert(0, FontChoice { name, path });
            self.font = 0;
        }
    }
}

/// One glass amount the appearance panel can nudge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlassControl {
    Opacity,
    BodyTop,
    BodyBottom,
    Lit,
    Shadow,
    ShadowBlur,
    ShadowY,
    PillTop,
    PillBottom,
    PillRim,
    PillRimSize,
    PillSoft,
    Groove,
    GrooveStrength,
    Sheet,
    Dialog,
    Danger,
    SheetShadow,
    SheetSpread,
    SheetY,
    FrostTop,
    FrostBottom,
    Ink,
    InkAlpha,
    InkLit,
    Bar,
    BarPad,
    Inset,
    Gap,
    Margin,
    Radius,
    DialogPad,
    ButtonInset,
}

impl GlassControl {
    pub const ALL: [GlassControl; 33] = [
        GlassControl::Opacity,
        GlassControl::BodyTop,
        GlassControl::BodyBottom,
        GlassControl::Lit,
        GlassControl::Shadow,
        GlassControl::ShadowBlur,
        GlassControl::ShadowY,
        GlassControl::PillTop,
        GlassControl::PillBottom,
        GlassControl::PillRim,
        GlassControl::PillRimSize,
        GlassControl::PillSoft,
        GlassControl::Groove,
        GlassControl::GrooveStrength,
        GlassControl::Sheet,
        GlassControl::Dialog,
        GlassControl::Danger,
        GlassControl::SheetShadow,
        GlassControl::SheetSpread,
        GlassControl::SheetY,
        GlassControl::FrostTop,
        GlassControl::FrostBottom,
        GlassControl::Ink,
        GlassControl::InkAlpha,
        GlassControl::InkLit,
        GlassControl::Bar,
        GlassControl::BarPad,
        GlassControl::Inset,
        GlassControl::Gap,
        GlassControl::Margin,
        GlassControl::Radius,
        GlassControl::DialogPad,
        GlassControl::ButtonInset,
    ];

    fn label(self) -> &'static str {
        match self {
            GlassControl::Opacity => "Tint",
            GlassControl::BodyTop => "Frost top",
            GlassControl::BodyBottom => "Frost bottom",
            GlassControl::Lit => "Hover",
            GlassControl::Shadow => "Shadow",
            GlassControl::ShadowBlur => "Shadow blur",
            GlassControl::ShadowY => "Shadow shift",
            GlassControl::PillTop => "Tab top",
            GlassControl::PillBottom => "Tab bottom",
            GlassControl::PillRim => "Tab rim",
            GlassControl::PillRimSize => "Rim size",
            GlassControl::PillSoft => "Tab edge",
            GlassControl::Groove => "Groove",
            GlassControl::GrooveStrength => "Groove depth",
            GlassControl::Sheet => "Panel",
            GlassControl::Dialog => "Dialog",
            GlassControl::Danger => "Close",
            GlassControl::SheetShadow => "Sheet shadow",
            GlassControl::SheetSpread => "Sheet spread",
            GlassControl::SheetY => "Sheet shift",
            GlassControl::FrostTop => "Sheet frost",
            GlassControl::FrostBottom => "Sheet fade",
            GlassControl::Ink => "Icon",
            GlassControl::InkAlpha => "Icon fade",
            GlassControl::InkLit => "Icon hover",
            GlassControl::Bar => "Bar height",
            GlassControl::BarPad => "Bar pad",
            GlassControl::Inset => "Inset",
            GlassControl::Gap => "Gap",
            GlassControl::Margin => "Margin",
            GlassControl::Radius => "Corner",
            GlassControl::DialogPad => "Dialog pad",
            GlassControl::ButtonInset => "Button",
        }
    }

    fn step(self) -> f32 {
        match self.kind() {
            Knob::Unit => 0.01,
            Knob::Soft => 0.1,
            _ => 1.0,
        }
    }

    fn clamp(self, value: f32) -> f32 {
        match self.kind() {
            Knob::Unit => unit(value),
            Knob::Pixel => px(value),
            Knob::Signed => signed(value),
            Knob::Soft => soft(value),
            Knob::Bar => bar_height(value),
        }
    }

    fn kind(self) -> Knob {
        match self {
            GlassControl::Opacity
            | GlassControl::BodyTop
            | GlassControl::BodyBottom
            | GlassControl::Lit
            | GlassControl::Shadow
            | GlassControl::PillTop
            | GlassControl::PillBottom
            | GlassControl::PillRim
            | GlassControl::GrooveStrength
            | GlassControl::Sheet
            | GlassControl::Dialog
            | GlassControl::Danger
            | GlassControl::SheetShadow
            | GlassControl::FrostTop
            | GlassControl::FrostBottom
            | GlassControl::Ink
            | GlassControl::InkAlpha
            | GlassControl::InkLit => Knob::Unit,
            GlassControl::ShadowY | GlassControl::SheetY => Knob::Signed,
            GlassControl::PillSoft => Knob::Soft,
            GlassControl::Bar => Knob::Bar,
            _ => Knob::Pixel,
        }
    }

    fn is_tone(self) -> bool {
        !matches!(
            self,
            GlassControl::Opacity
                | GlassControl::ShadowBlur
                | GlassControl::ShadowY
                | GlassControl::PillRimSize
                | GlassControl::PillSoft
                | GlassControl::Groove
                | GlassControl::Sheet
                | GlassControl::Dialog
                | GlassControl::Danger
                | GlassControl::SheetSpread
                | GlassControl::SheetY
                | GlassControl::InkLit
                | GlassControl::Bar
                | GlassControl::BarPad
                | GlassControl::Inset
                | GlassControl::Gap
                | GlassControl::Margin
                | GlassControl::Radius
                | GlassControl::DialogPad
                | GlassControl::ButtonInset
        )
    }
}

enum Knob {
    Unit,
    Pixel,
    Signed,
    Soft,
    Bar,
}

/// One amount for a dark theme and the same amount for a light theme.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tone {
    pub dark: f32,
    pub light: f32,
}

impl Tone {
    const fn new(dark: f32, light: f32) -> Self {
        Self { dark, light }
    }

    pub fn pick(self, light: bool) -> f32 {
        if light { self.light } else { self.dark }
    }
}

/// The glass look. Opacities are 0 to 1. Distances are logical pixels.
///
/// A `Tone` is stored as `dark,light` in `ui.conf`. One number sets both themes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GlassTune {
    /// Tint of the window behind the text.
    pub opacity: f32,
    /// Frost of the capsule and the round buttons, at the top edge and the bottom edge.
    pub body_top: Tone,
    pub body_bottom: Tone,
    /// Extra frost on a hovered or open control.
    pub lit: Tone,
    /// Shadow under the capsule and the buttons: strength, blur and downward offset.
    pub shadow: Tone,
    pub shadow_blur: f32,
    pub shadow_y: f32,
    /// The selected tab. `pill_rim` is the dark band along its top, `pill_soft` its edge.
    pub pill_top: Tone,
    pub pill_bottom: Tone,
    pub pill_rim: Tone,
    pub pill_rim_size: f32,
    pub pill_soft: f32,
    /// Groove under the top edge of the capsule.
    pub groove: f32,
    pub groove_strength: Tone,
    /// Settings sheet, close dialog, and the red close button.
    pub sheet: f32,
    pub dialog: f32,
    pub danger: f32,
    pub sheet_shadow: Tone,
    pub sheet_spread: f32,
    pub sheet_y: f32,
    /// White frost over a sheet, at its top and its bottom.
    pub frost_top: Tone,
    pub frost_bottom: Tone,
    /// Icons on the glass buttons.
    pub ink: Tone,
    pub ink_alpha: Tone,
    pub ink_lit: f32,
    /// Bar height, and how much it grows past the text.
    pub bar: f32,
    pub bar_pad: f32,
    /// Gap inside the bar, gap inside the pill, room for the shadow, sheet corner, dialog pad,
    /// and how far the round buttons sit inside the bar.
    pub inset: f32,
    pub gap: f32,
    pub margin: f32,
    pub radius: f32,
    pub dialog_pad: f32,
    pub button_inset: f32,
}

impl Default for GlassTune {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl GlassTune {
    pub const DEFAULT: Self = Self {
        opacity: 0.78,
        body_top: Tone::new(0.035, 0.22),
        body_bottom: Tone::new(0.11, 0.40),
        lit: Tone::new(0.06, 0.10),
        shadow: Tone::new(0.28, 0.12),
        shadow_blur: 7.0,
        shadow_y: 3.0,
        pill_top: Tone::new(0.42, 0.62),
        pill_bottom: Tone::new(0.26, 0.78),
        pill_rim: Tone::new(0.30, 0.10),
        pill_rim_size: 6.0,
        pill_soft: 1.2,
        groove: 9.0,
        groove_strength: Tone::new(0.26, 0.08),
        sheet: 0.86,
        dialog: 0.94,
        danger: 0.9,
        sheet_shadow: Tone::new(0.40, 0.18),
        sheet_spread: 16.0,
        sheet_y: 6.0,
        frost_top: Tone::new(0.06, 0.10),
        frost_bottom: Tone::new(0.015, 0.03),
        ink: Tone::new(0.86, 0.22),
        ink_alpha: Tone::new(0.90, 0.85),
        ink_lit: 0.14,
        bar: 44.0,
        bar_pad: 20.0,
        inset: 4.0,
        gap: 4.0,
        margin: 10.0,
        radius: 14.0,
        dialog_pad: 8.0,
        button_inset: 2.0,
    };

    /// Reads the glass keys and leaves the rest of the file alone.
    pub fn from_text(text: &str) -> Self {
        let mut tune = Self::default();
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else { continue };
            let key = key.trim();
            if key.is_empty() || key.starts_with('#') {
                continue;
            }
            tune.apply(key, value.trim());
        }
        tune
    }

    /// The glass block of `ui.conf`, comments included, ending in a newline.
    pub fn text(self) -> String {
        format!(
            "\
# Glass mode. A pair is the dark theme, then the light theme.
# Opacities run from 0 to 1. Distances are logical pixels and follow the display scale.
# glass_margin is the room left around a shape for its shadow. Raise it with the blur.
glass_opacity={opacity}
# Capsule and round buttons, frosted from the top edge toward the bottom.
glass_body_top={body_top}
glass_body_bottom={body_bottom}
glass_lit={lit}
# Shadow under the capsule and the buttons.
glass_shadow={shadow}
glass_shadow_blur={shadow_blur}
glass_shadow_y={shadow_y}
# The selected tab, sunk into the capsule.
glass_pill_top={pill_top}
glass_pill_bottom={pill_bottom}
glass_pill_rim={pill_rim}
glass_pill_rim_size={pill_rim_size}
glass_pill_soft={pill_soft}
# Groove under the top edge of the capsule.
glass_groove={groove}
glass_groove_strength={groove_strength}
# Settings sheet, the close dialog, and the red close button.
glass_sheet={sheet}
glass_dialog={dialog}
glass_danger={danger}
glass_sheet_shadow={sheet_shadow}
glass_sheet_spread={sheet_spread}
glass_sheet_y={sheet_y}
glass_frost_top={frost_top}
glass_frost_bottom={frost_bottom}
# Icons drawn on the glass buttons.
glass_ink={ink}
glass_ink_alpha={ink_alpha}
glass_ink_lit={ink_lit}
# Bar height, and the gaps around the capsule, the pill and the sheets.
glass_bar={bar}
glass_bar_pad={bar_pad}
glass_inset={inset}
glass_gap={gap}
glass_margin={margin}
glass_radius={radius}
glass_dialog_pad={dialog_pad}
glass_button_inset={button_inset}
",
            opacity = num(self.opacity),
            body_top = pair(self.body_top),
            body_bottom = pair(self.body_bottom),
            lit = pair(self.lit),
            shadow = pair(self.shadow),
            shadow_blur = num(self.shadow_blur),
            shadow_y = num(self.shadow_y),
            pill_top = pair(self.pill_top),
            pill_bottom = pair(self.pill_bottom),
            pill_rim = pair(self.pill_rim),
            pill_rim_size = num(self.pill_rim_size),
            pill_soft = num(self.pill_soft),
            groove = num(self.groove),
            groove_strength = pair(self.groove_strength),
            sheet = num(self.sheet),
            dialog = num(self.dialog),
            danger = num(self.danger),
            sheet_shadow = pair(self.sheet_shadow),
            sheet_spread = num(self.sheet_spread),
            sheet_y = num(self.sheet_y),
            frost_top = pair(self.frost_top),
            frost_bottom = pair(self.frost_bottom),
            ink = pair(self.ink),
            ink_alpha = pair(self.ink_alpha),
            ink_lit = num(self.ink_lit),
            bar = num(self.bar),
            bar_pad = num(self.bar_pad),
            inset = num(self.inset),
            gap = num(self.gap),
            margin = num(self.margin),
            radius = num(self.radius),
            dialog_pad = num(self.dialog_pad),
            button_inset = num(self.button_inset),
        )
    }

    fn apply(&mut self, key: &str, value: &str) {
        match key {
            "glass_opacity" => self.opacity = unit_of(value).unwrap_or(self.opacity),
            "glass_body_top" => self.body_top = tone(value).unwrap_or(self.body_top),
            "glass_body_bottom" => self.body_bottom = tone(value).unwrap_or(self.body_bottom),
            "glass_lit" => self.lit = tone(value).unwrap_or(self.lit),
            "glass_shadow" => self.shadow = tone(value).unwrap_or(self.shadow),
            "glass_shadow_blur" => self.shadow_blur = px_of(value).unwrap_or(self.shadow_blur),
            "glass_shadow_y" => self.shadow_y = signed_of(value).unwrap_or(self.shadow_y),
            "glass_pill_top" => self.pill_top = tone(value).unwrap_or(self.pill_top),
            "glass_pill_bottom" => self.pill_bottom = tone(value).unwrap_or(self.pill_bottom),
            "glass_pill_rim" => self.pill_rim = tone(value).unwrap_or(self.pill_rim),
            "glass_pill_rim_size" => self.pill_rim_size = px_of(value).unwrap_or(self.pill_rim_size),
            "glass_pill_soft" => self.pill_soft = soft_of(value).unwrap_or(self.pill_soft),
            "glass_groove" => self.groove = px_of(value).unwrap_or(self.groove),
            "glass_groove_strength" => self.groove_strength = tone(value).unwrap_or(self.groove_strength),
            "glass_sheet" => self.sheet = unit_of(value).unwrap_or(self.sheet),
            "glass_dialog" => self.dialog = unit_of(value).unwrap_or(self.dialog),
            "glass_danger" => self.danger = unit_of(value).unwrap_or(self.danger),
            "glass_sheet_shadow" => self.sheet_shadow = tone(value).unwrap_or(self.sheet_shadow),
            "glass_sheet_spread" => self.sheet_spread = px_of(value).unwrap_or(self.sheet_spread),
            "glass_sheet_y" => self.sheet_y = signed_of(value).unwrap_or(self.sheet_y),
            "glass_frost_top" => self.frost_top = tone(value).unwrap_or(self.frost_top),
            "glass_frost_bottom" => self.frost_bottom = tone(value).unwrap_or(self.frost_bottom),
            "glass_ink" => self.ink = tone(value).unwrap_or(self.ink),
            "glass_ink_alpha" => self.ink_alpha = tone(value).unwrap_or(self.ink_alpha),
            "glass_ink_lit" => self.ink_lit = unit_of(value).unwrap_or(self.ink_lit),
            "glass_bar" => self.bar = bar_of(value).unwrap_or(self.bar),
            "glass_bar_pad" => self.bar_pad = px_of(value).unwrap_or(self.bar_pad),
            "glass_inset" => self.inset = px_of(value).unwrap_or(self.inset),
            "glass_gap" => self.gap = px_of(value).unwrap_or(self.gap),
            "glass_margin" => self.margin = px_of(value).unwrap_or(self.margin),
            "glass_radius" => self.radius = px_of(value).unwrap_or(self.radius),
            "glass_dialog_pad" => self.dialog_pad = px_of(value).unwrap_or(self.dialog_pad),
            "glass_button_inset" => self.button_inset = px_of(value).unwrap_or(self.button_inset),
            _ => {}
        }
    }

    /// The amount on screen for the current style. A pair keeps the other style untouched.
    pub fn get(self, control: GlassControl, light: bool) -> f32 {
        let tone = |tone: Tone| tone.pick(light);
        match control {
            GlassControl::Opacity => self.opacity,
            GlassControl::BodyTop => tone(self.body_top),
            GlassControl::BodyBottom => tone(self.body_bottom),
            GlassControl::Lit => tone(self.lit),
            GlassControl::Shadow => tone(self.shadow),
            GlassControl::ShadowBlur => self.shadow_blur,
            GlassControl::ShadowY => self.shadow_y,
            GlassControl::PillTop => tone(self.pill_top),
            GlassControl::PillBottom => tone(self.pill_bottom),
            GlassControl::PillRim => tone(self.pill_rim),
            GlassControl::PillRimSize => self.pill_rim_size,
            GlassControl::PillSoft => self.pill_soft,
            GlassControl::Groove => self.groove,
            GlassControl::GrooveStrength => tone(self.groove_strength),
            GlassControl::Sheet => self.sheet,
            GlassControl::Dialog => self.dialog,
            GlassControl::Danger => self.danger,
            GlassControl::SheetShadow => tone(self.sheet_shadow),
            GlassControl::SheetSpread => self.sheet_spread,
            GlassControl::SheetY => self.sheet_y,
            GlassControl::FrostTop => tone(self.frost_top),
            GlassControl::FrostBottom => tone(self.frost_bottom),
            GlassControl::Ink => tone(self.ink),
            GlassControl::InkAlpha => tone(self.ink_alpha),
            GlassControl::InkLit => self.ink_lit,
            GlassControl::Bar => self.bar,
            GlassControl::BarPad => self.bar_pad,
            GlassControl::Inset => self.inset,
            GlassControl::Gap => self.gap,
            GlassControl::Margin => self.margin,
            GlassControl::Radius => self.radius,
            GlassControl::DialogPad => self.dialog_pad,
            GlassControl::ButtonInset => self.button_inset,
        }
    }

    pub fn nudge(&mut self, control: GlassControl, dir: i32, light: bool) {
        if dir == 0 {
            return;
        }
        let dir = if dir > 0 { 1.0 } else { -1.0 };
        let value = control.clamp(self.get(control, light) + dir * control.step());
        if control.is_tone() {
            let mut tone = match control {
                GlassControl::BodyTop => self.body_top,
                GlassControl::BodyBottom => self.body_bottom,
                GlassControl::Lit => self.lit,
                GlassControl::Shadow => self.shadow,
                GlassControl::PillTop => self.pill_top,
                GlassControl::PillBottom => self.pill_bottom,
                GlassControl::PillRim => self.pill_rim,
                GlassControl::GrooveStrength => self.groove_strength,
                GlassControl::SheetShadow => self.sheet_shadow,
                GlassControl::FrostTop => self.frost_top,
                GlassControl::FrostBottom => self.frost_bottom,
                GlassControl::Ink => self.ink,
                GlassControl::InkAlpha => self.ink_alpha,
                _ => return,
            };
            if light { tone.light = value } else { tone.dark = value }
            match control {
                GlassControl::BodyTop => self.body_top = tone,
                GlassControl::BodyBottom => self.body_bottom = tone,
                GlassControl::Lit => self.lit = tone,
                GlassControl::Shadow => self.shadow = tone,
                GlassControl::PillTop => self.pill_top = tone,
                GlassControl::PillBottom => self.pill_bottom = tone,
                GlassControl::PillRim => self.pill_rim = tone,
                GlassControl::GrooveStrength => self.groove_strength = tone,
                GlassControl::SheetShadow => self.sheet_shadow = tone,
                GlassControl::FrostTop => self.frost_top = tone,
                GlassControl::FrostBottom => self.frost_bottom = tone,
                GlassControl::Ink => self.ink = tone,
                GlassControl::InkAlpha => self.ink_alpha = tone,
                _ => {}
            }
            return;
        }
        match control {
            GlassControl::Opacity => self.opacity = value,
            GlassControl::ShadowBlur => self.shadow_blur = value,
            GlassControl::ShadowY => self.shadow_y = value,
            GlassControl::PillRimSize => self.pill_rim_size = value,
            GlassControl::PillSoft => self.pill_soft = value,
            GlassControl::Groove => self.groove = value,
            GlassControl::Sheet => self.sheet = value,
            GlassControl::Dialog => self.dialog = value,
            GlassControl::Danger => self.danger = value,
            GlassControl::SheetSpread => self.sheet_spread = value,
            GlassControl::SheetY => self.sheet_y = value,
            GlassControl::InkLit => self.ink_lit = value,
            GlassControl::Bar => self.bar = value,
            GlassControl::BarPad => self.bar_pad = value,
            GlassControl::Inset => self.inset = value,
            GlassControl::Gap => self.gap = value,
            GlassControl::Margin => self.margin = value,
            GlassControl::Radius => self.radius = value,
            GlassControl::DialogPad => self.dialog_pad = value,
            GlassControl::ButtonInset => self.button_inset = value,
            _ => {}
        }
    }
}

fn tone(value: &str) -> Option<Tone> {
    let mut parts = value.split([',', ' ']).filter(|part| !part.is_empty());
    let dark = parts.next()?.parse().ok()?;
    let light = match parts.next() {
        Some(part) => part.parse().ok()?,
        None => dark,
    };
    Some(Tone { dark: unit(dark), light: unit(light) })
}

fn unit(value: f32) -> f32 {
    value.clamp(0.0, 1.0)
}

fn unit_of(value: &str) -> Option<f32> {
    value.parse().ok().map(unit)
}

fn px(value: f32) -> f32 {
    value.clamp(0.0, 96.0)
}

fn px_of(value: &str) -> Option<f32> {
    value.parse().ok().map(px)
}

fn signed(value: f32) -> f32 {
    value.clamp(-96.0, 96.0)
}

fn signed_of(value: &str) -> Option<f32> {
    value.parse().ok().map(signed)
}

fn bar_height(value: f32) -> f32 {
    value.clamp(16.0, 160.0)
}

fn bar_of(value: &str) -> Option<f32> {
    value.parse().ok().map(bar_height)
}

fn soft(value: f32) -> f32 {
    value.clamp(0.05, 32.0)
}

fn soft_of(value: &str) -> Option<f32> {
    value.parse().ok().map(soft)
}

fn num(value: f32) -> String {
    let mut text = format!("{value:.4}");
    if text.contains('.') {
        while text.ends_with('0') {
            text.pop();
        }
        if text.ends_with('.') {
            text.pop();
        }
    }
    if text.is_empty() || text == "-" { "0".to_string() } else { text }
}

fn pair(tone: Tone) -> String {
    format!("{},{}", num(tone.dark), num(tone.light))
}

/// Modification time of `ui.conf`, so a running window can pick up a calibration.
pub fn config_stamp() -> Option<std::time::SystemTime> {
    std::fs::metadata(config_path()).ok().and_then(|meta| meta.modified().ok())
}

/// Glass keys currently in `ui.conf`.
pub fn read_glass_tune() -> Option<GlassTune> {
    let text = std::fs::read_to_string(config_path()).ok()?;
    Some(GlassTune::from_text(&text))
}

/// Top-level category in the centered JetBrains-style Settings modal sidebar.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SettingsSection {
    #[default]
    Appearance,
    GlassLook,
    Keymap,
    MobilePwa,
}

impl SettingsSection {
    pub const ALL: [SettingsSection; 4] = [
        Self::Appearance,
        Self::GlassLook,
        Self::Keymap,
        Self::MobilePwa,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Appearance => "Appearance",
            Self::GlassLook => "Glass & Look",
            Self::Keymap => "Keymap",
            Self::MobilePwa => "Mobile PWA",
        }
    }

    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Appearance => "Style",
            Self::GlassLook => "Glass",
            Self::Keymap => "Keys",
            Self::MobilePwa => "Mobile",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanelHit {
    Close,
    Section(SettingsSection),
    Smaller,
    Larger,
    PrevFont,
    NextFont,
    Glass,
    Restore,
    SetRestore(RestoreMode),
    TabIcons,
    SetTabIcons(TabIconsMode),
    Remote,
    RemotePage,
    RemoteBack,
    RemoteCopyUrl,
    RemoteRotate,
    RemoteTestPush,
    RemoteRetryServe,
    RemoteEnableServe,
    RemoteOpenInstall,
    RemoteCopyOperator,
    RemoteAuthorizeOperator,
    RemoteSkipHttps,
    RemoteStart,
    RemoteStop,
    RemoteQrMode(crate::remote::MobileQrMode),
    Style(usize),
    /// Opens the glass controls.
    GlassLook,
    /// Returns from the glass controls to appearance.
    GlassBack,
    /// Puts every glass value back to its original amount.
    GlassReset,
    /// `dir` is -1 or +1.
    GlassNudge(GlassControl, i8),
    /// Moves the glass list by this many rows.
    GlassScroll(i16),
    /// Opens the shortcut map.
    Keys,
    /// Returns from the shortcut map.
    KeysBack,
    /// Moves the shortcut map by this many rows.
    KeysScroll(i16),
    /// Starts (or cancels) live key capture for an action.
    KeymapEdit(KeyAction),
    /// Restores a single action's shortcut back to default.
    KeymapReset(KeyAction),
    /// Restores all customizable shortcuts back to defaults.
    KeymapResetAll,
}

/// Non-remappable reference shortcuts shown below editable actions.
const BUILTIN_KEYS: &[(&str, &str)] = &[
    ("Ctrl+Shift+1–9", "jump to a tab"),
    ("Ctrl+PageUp", "previous tab (alt)"),
    ("Ctrl+PageDown", "next tab (alt)"),
    ("Ctrl+Shift+←", "previous tab (alt)"),
    ("Ctrl+Shift+→", "next tab (alt)"),
    ("Copilot / RCtrl", "voice (hold/tap)"),
    ("Ctrl+Enter", "insert a newline"),
    ("Shift+Enter", "insert a newline"),
    ("middle-click", "paste selection"),
    ("drag", "select text"),
    ("Shift+click", "extend selection"),
    ("double-click", "select a word"),
    ("triple-click", "select the line"),
    ("drag a tab", "move the tab"),
    ("click a link", "open it"),
    ("Esc", "back or close"),
];

const fn keymap_row_count() -> u16 {
    (KeyAction::ALL.len() + 1 + BUILTIN_KEYS.len()) as u16
}

/// Visual emphasis tier for a rounded GPU pill button inside a `Panel`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanelButtonKind {
    Primary,
    Secondary,
    Subtle,
    Danger,
}

/// Interactive rounded pill button rendered by the GPU overlay shader on top of a `Panel`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PanelButton {
    pub col: u16,
    pub end: u16,
    pub row: u16,
    pub kind: PanelButtonKind,
    pub action: PanelHit,
}

/// JetBrains-style rounded pill toggle switch rendered by the GPU overlay shader on a `Panel`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PanelToggle {
    pub col: u16,
    pub end: u16,
    pub row: u16,
    pub on: bool,
    pub action: PanelHit,
}

/// Live pairing state shown in the `Mobile PWA` guided setup wizard.
#[derive(Clone, Copy)]
pub struct MobilePage<'a> {
    pub step: &'a crate::remote::WizardStep,
    pub show_back: bool,
    pub polling_enable: bool,
    pub qr_mode: crate::remote::MobileQrMode,
    pub mobile_peers_total: usize,
    pub mobile_peers_online: usize,
    pub mode_label: &'a str,
    pub base_url: &'a str,
    pub push_subscribers: usize,
    pub copied: bool,
    pub qr: Option<(u16, u16, &'a [char])>,
    /// Fixed max `(cols, rows)` slot across Pair/Android/iOS QRs so switching modes never resizes the popover.
    pub qr_slot: (u16, u16),
}

/// The glass controls, showing the values for the style on screen.
#[derive(Clone, Copy)]
pub struct GlassPage {
    pub tune: GlassTune,
    pub light: bool,
    pub scroll: u16,
}

#[derive(Clone, Copy, Debug)]
struct Zone {
    col: u16,
    end: u16,
    row: u16,
    action: PanelHit,
}

pub struct Panel {
    pub origin_col: u16,
    pub origin_row: u16,
    pub cols: u16,
    pub rows: u16,
    pub cells: Vec<Cell>,
    /// Shortcut keycaps in panel-local cells: `(start_col, end_col, row)`.
    pub keycaps: Vec<(u16, u16, u16)>,
    /// Rounded GPU pill buttons in panel-local cells.
    pub buttons: Vec<PanelButton>,
    /// JetBrains-style GPU pill toggle switches in panel-local cells.
    pub toggles: Vec<PanelToggle>,
    /// Subtle hover-highlight row strips `(col_start, col_end, row, action)`.
    pub hover_rows: Vec<(u16, u16, u16, PanelHit)>,
    /// Panel-local horizontal GPU hairline dividers: `(col_start, col_end, row)`.
    pub dividers: Vec<(u16, u16, u16)>,
    /// Panel-local vertical GPU hairline dividers: `(col, row_start, row_end)`.
    pub v_dividers: Vec<(u16, u16, u16)>,
    /// Optional GPU status dot `(col, row, rgb)` in panel-local coordinates.
    pub status_dot: Option<(u16, u16, color::Rgb)>,
    /// Optional QR code cell region `(col, row, cols, rows)` in panel-local coordinates.
    pub qr_rect: Option<(u16, u16, u16, u16)>,
    zones: Vec<Zone>,
}

impl Panel {
    pub fn hit(&self, col: u16, row: u16) -> Option<PanelHit> {
        let local_col = col.checked_sub(self.origin_col)?;
        let local_row = row.checked_sub(self.origin_row)?;
        if local_col >= self.cols || local_row >= self.rows {
            return None;
        }
        self.zones
            .iter()
            .find(|zone| zone.row == local_row && (zone.col..zone.end).contains(&local_col))
            .map(|zone| zone.action)
    }

    pub fn contains(&self, col: u16, row: u16) -> bool {
        col >= self.origin_col
            && row >= self.origin_row
            && col < self.origin_col.saturating_add(self.cols)
            && row < self.origin_row.saturating_add(self.rows)
    }
}

/// Minimum grid dimensions for the two-pane JetBrains Settings modal.
const WIDE_MIN_COLS: u16 = 58;
const WIDE_MIN_ROWS: u16 = 16;
const SIDEBAR_DIV_COL: u16 = 18;
const CONTENT_OFFSET_COL: u16 = 20;

/// Inputs for the centered JetBrains-style Settings modal.
#[derive(Clone, Copy)]
pub struct SettingsRequest<'a> {
    pub section: SettingsSection,
    pub font_name: &'a str,
    pub size: f32,
    pub style: usize,
    pub glass: bool,
    pub restore: RestoreMode,
    pub tab_icons: TabIconsMode,
    pub remote: bool,
    pub glass_page: GlassPage,
    pub keys_scroll: u16,
    pub keymap: &'a Keymap,
    pub keymap_capture: Option<KeyAction>,
    pub keymap_notice: Option<&'a str>,
    pub mobile: Option<MobilePage<'a>>,
}

/// Helper to register a clickable row backed by a right-aligned GPU pill toggle switch.
#[allow(clippy::too_many_arguments)]
fn push_modal_toggle(
    zones: &mut Vec<Zone>,
    toggles: &mut Vec<PanelToggle>,
    row: u16,
    row_start: u16,
    toggle_col: u16,
    end: u16,
    on: bool,
    action: PanelHit,
) {
    zones.push(Zone { col: row_start, end, row, action });
    toggles.push(PanelToggle { col: toggle_col, end, row, on, action });
}

/// Helper to push a rounded pill button into the modal cell grid.
#[allow(clippy::too_many_arguments)]
fn push_modal_btn(
    cells: &mut [Cell],
    zones: &mut Vec<Zone>,
    buttons: &mut Vec<PanelButton>,
    stride: u16,
    max_col: u16,
    row: u16,
    col: u16,
    label: &str,
    text_fg: u32,
    bg: u32,
    kind: PanelButtonKind,
    action: PanelHit,
) -> u16 {
    let len = label.chars().count() as u16;
    if col + len > max_col {
        return col;
    }
    paint(cells, usize::from(stride), row, col, label, text_fg, bg, 0);
    let end = col + len;
    zones.push(Zone { col, end, row, action });
    buttons.push(PanelButton { col, end, row, kind, action });
    end
}

#[allow(clippy::too_many_arguments)]
pub fn render_panel(
    grid_cols: u16,
    grid_rows: u16,
    theme: Theme,
    req: SettingsRequest<'_>,
) -> Option<Panel> {
    if grid_cols < 24 || grid_rows < 10 {
        return None;
    }
    if grid_cols >= WIDE_MIN_COLS && grid_rows >= WIDE_MIN_ROWS {
        render_wide(grid_cols, grid_rows, theme, req)
    } else {
        render_narrow(grid_cols, grid_rows, theme, req)
    }
}

fn wide_modal_dims(grid_cols: u16, grid_rows: u16, section: SettingsSection, mobile: Option<&MobilePage<'_>>) -> (u16, u16) {
    let max_cols = grid_cols.saturating_sub(4).max(WIDE_MIN_COLS).min(grid_cols);
    let max_rows = grid_rows.saturating_sub(2).max(WIDE_MIN_ROWS).min(grid_rows);
    let mut cols = max_cols.clamp(WIDE_MIN_COLS.min(max_cols), 80.min(max_cols));
    let mut rows = max_rows.clamp(WIDE_MIN_ROWS.min(max_rows), 25.min(max_rows));

    if section == SettingsSection::MobilePwa
        && let Some(mp) = mobile
        && matches!(mp.step, crate::remote::WizardStep::Ready)
    {
        let slot_w = mp.qr_slot.0.max(mp.qr.map_or(0, |(w, _, _)| w)).max(35);
        let slot_h = mp.qr_slot.1.max(mp.qr.map_or(0, |(_, h, _)| h)).max(18);
        let need_vert_rows = 14 + slot_h;
        let need_vert_cols = CONTENT_OFFSET_COL + slot_w + 6;
        if need_vert_rows <= max_rows {
            rows = rows.max(need_vert_rows);
            cols = cols.max(need_vert_cols.min(max_cols));
        } else {
            let need_horiz_cols = CONTENT_OFFSET_COL + 28 + slot_w + 6;
            cols = cols.max(need_horiz_cols.min(max_cols).min(96));
            rows = rows.max((slot_h + 6).min(max_rows));
        }
    }
    (cols, rows)
}

fn pane_content_rows(rows: u16) -> (u16, u16) {
    // Header row 0, divider row 1, content starts at row 2, footer divider row rows-2, footer row rows-1.
    let body_top = 2u16;
    let body_bot = rows.saturating_sub(2);
    (body_top, body_bot)
}

fn wide_glass_visible(grid_rows: u16) -> u16 {
    let (_, rows) = wide_modal_dims(80, grid_rows.max(WIDE_MIN_ROWS), SettingsSection::GlassLook, None);
    let (body_top, body_bot) = pane_content_rows(rows);
    let list_top = body_top + 3;
    let avail = body_bot.saturating_sub(list_top);
    let count = GlassControl::ALL.len() as u16;
    if count <= avail {
        count
    } else {
        avail.saturating_sub(1).max(1)
    }
}

fn wide_keys_visible(grid_rows: u16) -> u16 {
    let (_, rows) = wide_modal_dims(80, grid_rows.max(WIDE_MIN_ROWS), SettingsSection::Keymap, None);
    let (body_top, body_bot) = pane_content_rows(rows);
    let list_top = body_top + 2;
    let avail = body_bot.saturating_sub(list_top);
    let count = keymap_row_count();
    if count <= avail {
        count
    } else {
        avail.saturating_sub(1).max(1)
    }
}

/// How far the glass list can scroll for a grid of `grid_rows`.
pub fn glass_scroll_max(grid_rows: u16) -> u16 {
    let visible = wide_glass_visible(grid_rows);
    (GlassControl::ALL.len() as u16).saturating_sub(visible)
}

/// How far the shortcut list can scroll for a grid of `grid_rows`.
pub fn keys_scroll_max(grid_rows: u16) -> u16 {
    let visible = wide_keys_visible(grid_rows);
    keymap_row_count().saturating_sub(visible)
}

fn render_wide(
    grid_cols: u16,
    grid_rows: u16,
    theme: Theme,
    req: SettingsRequest<'_>,
) -> Option<Panel> {
    let (cols, rows) = wide_modal_dims(grid_cols, grid_rows, req.section, req.mobile.as_ref());
    let origin_col = grid_cols.saturating_sub(cols) / 2;
    let origin_row = grid_rows.saturating_sub(rows) / 2;
    let width = usize::from(cols);
    let bg = theme.panel.pack();
    let fg = theme.fg.pack();
    let muted = theme.muted.pack();
    let accent = theme.accent.pack();
    let bold = crate::cell::BOLD;
    let dim = crate::cell::DIM;

    let mut cells = vec![Cell::blank(fg, bg); width * usize::from(rows)];
    let mut zones = Vec::new();
    let mut keycaps = Vec::new();
    let mut buttons = Vec::new();
    let mut toggles = Vec::new();
    let mut hover_rows = Vec::new();
    let mut dividers = Vec::new();
    let mut v_dividers = Vec::new();
    let mut status_dot = None;
    let mut qr_rect = None;

    // ── Header (row 0 + divider row 1) ──────────────────────────────────
    let title = "Settings";
    let title_col = cols.saturating_sub(title.len() as u16) / 2;
    paint(&mut cells, width, 0, title_col, title, fg, bg, bold);
    let close_col = cols.saturating_sub(3);
    put(&mut cells, width, close_col, 0, '×', muted, bg, 0);
    zones.push(Zone { col: close_col.saturating_sub(1), end: cols, row: 0, action: PanelHit::Close });
    dividers.push((0, cols, 1));

    // ── Left Navigation Sidebar (cols 1..17) ────────────────────────────
    let (body_top, body_bot) = pane_content_rows(rows);
    for (idx, sec) in SettingsSection::ALL.iter().copied().enumerate() {
        let row = body_top + 1 + idx as u16;
        if row >= body_bot {
            break;
        }
        let active = sec == req.section;
        let label = format!(" {:<14}", sec.label());
        paint(&mut cells, width, row, 1, &label, if active { fg } else { muted }, bg, if active { bold } else { 0 });
        let action = PanelHit::Section(sec);
        zones.push(Zone { col: 1, end: SIDEBAR_DIV_COL - 1, row, action });
        buttons.push(PanelButton {
            col: 1,
            end: SIDEBAR_DIV_COL - 1,
            row,
            kind: if active { PanelButtonKind::Primary } else { PanelButtonKind::Subtle },
            action,
        });
    }
    v_dividers.push((SIDEBAR_DIV_COL, body_top, body_bot));

    // ── Right Content Pane ──────────────────────────────────────────────
    let cx = CONTENT_OFFSET_COL;
    let cr = cols.saturating_sub(2);
    let cw = cr.saturating_sub(cx);

    let mut footer_hint = "Esc to close";

    match req.section {
        SettingsSection::Appearance => {
            paint(&mut cells, width, body_top, cx, "Appearance", fg, bg, bold);

            // Font selector with rounded pill buttons
            let font_row = body_top + 1;
            paint(&mut cells, width, font_row, cx, "Font", muted, bg, 0);
            let prev_col = cr.saturating_sub(32).max(cx + 6);
            let next_col = cr.saturating_sub(3);
            push_modal_btn(&mut cells, &mut zones, &mut buttons, cols, cr, font_row, prev_col, " ‹ ", fg, bg, PanelButtonKind::Secondary, PanelHit::PrevFont);
            push_modal_btn(&mut cells, &mut zones, &mut buttons, cols, cr, font_row, next_col, " › ", fg, bg, PanelButtonKind::Secondary, PanelHit::NextFont);
            let name_room = usize::from(next_col.saturating_sub(prev_col + 5));
            let fitted = fit(req.font_name, name_room);
            paint(&mut cells, width, font_row, prev_col + 4, &fitted, fg, bg, 0);

            // Font size with rounded pill buttons
            let size_row = body_top + 2;
            paint(&mut cells, width, size_row, cx, "Size", muted, bg, 0);
            push_modal_btn(&mut cells, &mut zones, &mut buttons, cols, cr, size_row, prev_col, " − ", fg, bg, PanelButtonKind::Secondary, PanelHit::Smaller);
            push_modal_btn(&mut cells, &mut zones, &mut buttons, cols, cr, size_row, next_col, " + ", fg, bg, PanelButtonKind::Secondary, PanelHit::Larger);
            let size_label = format!("{:.0} px", req.size);
            let mid = prev_col + 4 + next_col.saturating_sub(prev_col + 4 + size_label.chars().count() as u16) / 2;
            paint(&mut cells, width, size_row, mid, &size_label, fg, bg, 0);

            dividers.push((cx, cr, body_top + 3));

            // Tab icons segmented pills
            let icons_row = body_top + 4;
            paint(&mut cells, width, icons_row, cx, "Tab icons", fg, bg, 0);
            let mut sx = cr.saturating_sub(17);
            for (mode, label) in [
                (TabIconsMode::Agents, " Agents "),
                (TabIconsMode::Robots, " Robots "),
            ] {
                let active = req.tab_icons == mode;
                let end = push_modal_btn(
                    &mut cells,
                    &mut zones,
                    &mut buttons,
                    cols,
                    cr,
                    icons_row,
                    sx,
                    label,
                    if active { fg } else { muted },
                    bg,
                    if active { PanelButtonKind::Primary } else { PanelButtonKind::Secondary },
                    PanelHit::SetTabIcons(mode),
                );
                sx = end + 1;
            }

            // Restore tabs segmented pills
            let res_row = body_top + 5;
            paint(&mut cells, width, res_row, cx, "Restore tabs", fg, bg, 0);
            let mut rx = cr.saturating_sub(22);
            for (mode, label) in [
                (RestoreMode::Off, " Off "),
                (RestoreMode::Crash, " Crash "),
                (RestoreMode::Always, " Always "),
            ] {
                let active = req.restore == mode;
                let end = push_modal_btn(
                    &mut cells,
                    &mut zones,
                    &mut buttons,
                    cols,
                    cr,
                    res_row,
                    rx,
                    label,
                    if active { fg } else { muted },
                    bg,
                    if active { PanelButtonKind::Primary } else { PanelButtonKind::Secondary },
                    PanelHit::SetRestore(mode),
                );
                rx = end + 1;
            }

            // Glass mode JetBrains toggle switch
            let gl_row = body_top + 6;
            paint(&mut cells, width, gl_row, cx, "Glass mode", fg, bg, 0);
            push_modal_toggle(&mut zones, &mut toggles, gl_row, cx, cr.saturating_sub(4), cr, req.glass, PanelHit::Glass);

            dividers.push((cx, cr, body_top + 7));

            // Theme 3-column × 2-row grid so all 6 themes fit even in short high-font windows.
            let theme_hdr = body_top + 8;
            if theme_hdr < body_bot {
                paint(&mut cells, width, theme_hdr, cx, "Theme", muted, bg, dim);
            }
            let col_w = cw / 3;
            let pill_w = usize::from(col_w.saturating_sub(1).max(8));
            for (index, item) in THEMES.iter().enumerate() {
                let row = body_top + 9 + (index as u16 / 3);
                if row >= body_bot {
                    break;
                }
                let col_idx = (index as u16) % 3;
                let tx = cx + col_idx * col_w;
                let selected = index == req.style;
                let raw = if selected {
                    format!(" ✓ {}", item.name)
                } else {
                    format!("   {}", item.name)
                };
                let label = format!("{:<width$}", fit(&raw, pill_w), width = pill_w);
                push_modal_btn(
                    &mut cells,
                    &mut zones,
                    &mut buttons,
                    cols,
                    cr,
                    row,
                    tx,
                    &label,
                    if selected { accent } else { fg },
                    bg,
                    if selected { PanelButtonKind::Primary } else { PanelButtonKind::Secondary },
                    PanelHit::Style(index),
                );
            }
        }
        SettingsSection::GlassLook => {
            footer_hint = "Scroll ↑↓ · Esc to close";
            paint(&mut cells, width, body_top, cx, "Glass & Look", fg, bg, bold);
            let rst_label = " Restore default ";
            let rst_col = cr.saturating_sub(rst_label.chars().count() as u16);
            push_modal_btn(&mut cells, &mut zones, &mut buttons, cols, cr, body_top, rst_col, rst_label, accent, bg, PanelButtonKind::Secondary, PanelHit::GlassReset);

            let gl_row = body_top + 1;
            paint(&mut cells, width, gl_row, cx, "Glass mode", fg, bg, 0);
            push_modal_toggle(&mut zones, &mut toggles, gl_row, cx, cr.saturating_sub(4), cr, req.glass, PanelHit::Glass);

            dividers.push((cx, cr, body_top + 2));

            let list_top = body_top + 3;
            let avail = body_bot.saturating_sub(list_top);
            let count = GlassControl::ALL.len() as u16;
            let (visible, has_pager) = if count <= avail {
                (count, false)
            } else {
                (avail.saturating_sub(1).max(1), true)
            };
            let max_scroll = count.saturating_sub(visible);
            let scroll = req.glass_page.scroll.min(max_scroll);

            for slot in 0..visible {
                let index = usize::from(scroll) + usize::from(slot);
                let Some(control) = GlassControl::ALL.get(index).copied() else { break };
                let row = list_top + slot;
                let value = num(req.glass_page.tune.get(control, req.glass_page.light));
                let minus_col = cr.saturating_sub(15);
                let val_col = cr.saturating_sub(10);
                let plus_col = cr.saturating_sub(3);
                paint(&mut cells, width, row, cx, &fit(control.label(), usize::from(minus_col.saturating_sub(cx + 1))), fg, bg, 0);
                push_modal_btn(&mut cells, &mut zones, &mut buttons, cols, cr, row, minus_col, " − ", fg, bg, PanelButtonKind::Secondary, PanelHit::GlassNudge(control, -1));
                paint(&mut cells, width, row, val_col, &value, fg, bg, 0);
                push_modal_btn(&mut cells, &mut zones, &mut buttons, cols, cr, row, plus_col, " + ", fg, bg, PanelButtonKind::Secondary, PanelHit::GlassNudge(control, 1));
            }

            if has_pager {
                let row = body_bot.saturating_sub(1);
                let up = scroll > 0;
                let down = scroll < max_scroll;
                if up {
                    push_modal_btn(&mut cells, &mut zones, &mut buttons, cols, cr, row, cx, " ↑ ", fg, bg, PanelButtonKind::Secondary, PanelHit::GlassScroll(-(visible as i16)));
                } else {
                    paint(&mut cells, width, row, cx, " ↑ ", muted, bg, dim);
                }
                if down {
                    push_modal_btn(&mut cells, &mut zones, &mut buttons, cols, cr, row, cr.saturating_sub(3), " ↓ ", fg, bg, PanelButtonKind::Secondary, PanelHit::GlassScroll(visible as i16));
                } else {
                    paint(&mut cells, width, row, cr.saturating_sub(3), " ↓ ", muted, bg, dim);
                }
                let place = format!("{}–{} / {}", scroll + 1, scroll + visible, count);
                let place_col = cx + cw.saturating_sub(place.chars().count() as u16) / 2;
                paint(&mut cells, width, row, place_col, &place, muted, bg, dim);
            }
        }
        SettingsSection::Keymap => {
            footer_hint = if req.keymap_capture.is_some() {
                "Press keys to bind · Backspace clear · Esc cancel"
            } else {
                "Click shortcut to edit · Scroll ↑↓ · Esc close"
            };
            paint(&mut cells, width, body_top, cx, "Keymap", fg, bg, bold);
            let has_ov = req.keymap.has_overrides();
            let rst_label = " Restore defaults ";
            let rst_col = cr.saturating_sub(rst_label.chars().count() as u16);
            push_modal_btn(
                &mut cells,
                &mut zones,
                &mut buttons,
                cols,
                cr,
                body_top,
                rst_col,
                rst_label,
                if has_ov { accent } else { muted },
                bg,
                if has_ov { PanelButtonKind::Secondary } else { PanelButtonKind::Subtle },
                PanelHit::KeymapResetAll,
            );

            let info_row = body_top + 1;
            let (info_txt, info_fg, info_flags) = if req.keymap_capture.is_some() {
                (
                    req.keymap_notice
                        .unwrap_or("Press shortcut · Backspace clear · Esc cancel"),
                    accent,
                    0,
                )
            } else if let Some(notice) = req.keymap_notice {
                (notice, accent, 0)
            } else {
                ("Click any shortcut below to edit", muted, dim)
            };
            paint(&mut cells, width, info_row, cx, &fit(info_txt, usize::from(cw)), info_fg, bg, info_flags);

            let list_top = body_top + 2;
            let avail = body_bot.saturating_sub(list_top);
            let count = keymap_row_count();
            let (visible, has_pager) = if count <= avail {
                (count, false)
            } else {
                (avail.saturating_sub(1).max(1), true)
            };
            let max_scroll = count.saturating_sub(visible);
            let scroll = req.keys_scroll.min(max_scroll);

            let title_width = KeyAction::ALL
                .iter()
                .map(|a| a.label().chars().count())
                .chain(BUILTIN_KEYS.iter().map(|(_, action)| action.chars().count()))
                .max()
                .unwrap_or(0) as u16;
            let shortcut_col = (cx + title_width + 2).min(cr.saturating_sub(18));
            let title_room = usize::from(shortcut_col.saturating_sub(cx + 1));

            for slot in 0..visible {
                let index = usize::from(scroll) + usize::from(slot);
                let row = list_top + slot;
                if index < KeyAction::ALL.len() {
                    let action = KeyAction::ALL[index];
                    let capturing = req.keymap_capture == Some(action);
                    let overridden = req.keymap.is_overridden(action);
                    let label_fg = if capturing { accent } else { fg };
                    let label_flags = if capturing { bold } else { 0 };
                    paint(&mut cells, width, row, cx, &fit(action.label(), title_room), label_fg, bg, label_flags);

                    let row_end = if overridden && !capturing {
                        cr.saturating_sub(4)
                    } else {
                        cr
                    };
                    if capturing {
                        push_modal_btn(
                            &mut cells,
                            &mut zones,
                            &mut buttons,
                            cols,
                            cr,
                            row,
                            shortcut_col,
                            " Press keys… ",
                            fg,
                            bg,
                            PanelButtonKind::Primary,
                            PanelHit::KeymapEdit(action),
                        );
                        zones.push(Zone { col: cx, end: cr, row, action: PanelHit::KeymapEdit(action) });
                    } else {
                        if let Some(label) = req.keymap.keycap_label(action) {
                            paint_shortcut(&mut cells, &mut keycaps, width, row_end.saturating_add(1), row, shortcut_col, &label, accent, bg);
                        } else {
                            paint(&mut cells, width, row, shortcut_col, "Unassigned", muted, bg, dim);
                        }
                        zones.push(Zone { col: cx, end: row_end, row, action: PanelHit::KeymapEdit(action) });
                        hover_rows.push((cx, row_end, row, PanelHit::KeymapEdit(action)));
                        if overridden {
                            push_modal_btn(
                                &mut cells,
                                &mut zones,
                                &mut buttons,
                                cols,
                                cr,
                                row,
                                cr.saturating_sub(3),
                                " ↺ ",
                                accent,
                                bg,
                                PanelButtonKind::Secondary,
                                PanelHit::KeymapReset(action),
                            );
                        }
                    }
                } else if index == KeyAction::ALL.len() {
                    paint(&mut cells, width, row, cx, "Built-in", muted, bg, dim);
                } else if let Some((shortcut, action)) = BUILTIN_KEYS.get(index - KeyAction::ALL.len() - 1) {
                    paint(&mut cells, width, row, cx, &fit(action, title_room), muted, bg, 0);
                    paint_shortcut(&mut cells, &mut keycaps, width, cr.saturating_add(1), row, shortcut_col, shortcut, muted, bg);
                }
            }

            if has_pager {
                let row = body_bot.saturating_sub(1);
                let up = scroll > 0;
                let down = scroll < max_scroll;
                if up {
                    push_modal_btn(&mut cells, &mut zones, &mut buttons, cols, cr, row, cx, " ↑ ", fg, bg, PanelButtonKind::Secondary, PanelHit::KeysScroll(-(visible as i16)));
                } else {
                    paint(&mut cells, width, row, cx, " ↑ ", muted, bg, dim);
                }
                if down {
                    push_modal_btn(&mut cells, &mut zones, &mut buttons, cols, cr, row, cr.saturating_sub(3), " ↓ ", fg, bg, PanelButtonKind::Secondary, PanelHit::KeysScroll(visible as i16));
                } else {
                    paint(&mut cells, width, row, cr.saturating_sub(3), " ↓ ", muted, bg, dim);
                }
                let place = format!("{}–{} / {}", scroll + 1, scroll + visible, count);
                let place_col = cx + cw.saturating_sub(place.chars().count() as u16) / 2;
                paint(&mut cells, width, row, place_col, &place, muted, bg, dim);
            }
        }
        SettingsSection::MobilePwa => {
            render_mobile_pane(
                &mut cells,
                &mut zones,
                &mut buttons,
                &mut dividers,
                &mut status_dot,
                &mut qr_rect,
                cols,
                cx,
                cr,
                body_top,
                body_bot,
                theme,
                req.mobile,
            );
        }
    }

    // ── Footer (divider row rows-2 + hint + OK button row rows-1) ───────
    let foot_div = rows.saturating_sub(2);
    let foot_row = rows.saturating_sub(1);
    dividers.push((0, cols, foot_div));
    paint(&mut cells, width, foot_row, 2, footer_hint, muted, bg, dim);
    let ok_label = "  OK  ";
    let ok_col = cols.saturating_sub(ok_label.chars().count() as u16 + 2);
    push_modal_btn(&mut cells, &mut zones, &mut buttons, cols, cols.saturating_sub(1), foot_row, ok_col, ok_label, fg, bg, PanelButtonKind::Primary, PanelHit::Close);

    Some(Panel {
        origin_col,
        origin_row,
        cols,
        rows,
        cells,
        keycaps,
        buttons,
        toggles,
        hover_rows,
        dividers,
        v_dividers,
        status_dot,
        qr_rect,
        zones,
    })
}

#[allow(clippy::too_many_arguments)]
fn render_mobile_pane(
    cells: &mut [Cell],
    zones: &mut Vec<Zone>,
    buttons: &mut Vec<PanelButton>,
    dividers: &mut Vec<(u16, u16, u16)>,
    status_dot: &mut Option<(u16, u16, color::Rgb)>,
    qr_rect: &mut Option<(u16, u16, u16, u16)>,
    cols: u16,
    cx: u16,
    cr: u16,
    body_top: u16,
    body_bot: u16,
    theme: Theme,
    mobile: Option<MobilePage<'_>>,
) {
    use crate::remote::{MobileQrMode, WizardStep};

    let width = usize::from(cols);
    let cw = cr.saturating_sub(cx);
    let room = usize::from(cw);
    let bg = theme.panel.pack();
    let fg = theme.fg.pack();
    let muted = theme.muted.pack();
    let accent = theme.accent.pack();
    let bold = crate::cell::BOLD;
    let ok_rgb = color::Rgb::new(0x34, 0xD3, 0x99);
    let warn_rgb = color::Rgb::new(0xF0, 0xA7, 0x7D);
    let ok = ok_rgb.pack();

    let Some(page) = mobile else {
        paint(cells, width, body_top + 1, cx, "Mobile Companion", fg, bg, bold);
        paint(cells, width, body_top + 3, cx, &fit("Access your CLIs from Android/iOS", room), fg, bg, 0);
        paint(cells, width, body_top + 4, cx, &fit("with Push alerts over Tailscale.", room), muted, bg, 0);
        if body_top + 7 < body_bot {
            dividers.push((cx, cr, body_top + 6));
            push_modal_btn(cells, zones, buttons, cols, cr, body_top + 7, cx, " Start Setup ", accent, bg, PanelButtonKind::Primary, PanelHit::RemoteStart);
        }
        return;
    };

    let paint_pane_title = |cells: &mut [Cell], title: &str, badge: Option<&str>| {
        paint(cells, width, body_top + 1, cx, title, fg, bg, bold);
        if let Some(b) = badge {
            let bx = cr.saturating_sub(b.chars().count() as u16);
            paint(cells, width, body_top + 1, bx, b, muted, bg, 0);
        }
    };

    if !matches!(page.step, WizardStep::Ready) {
        match page.step {
            WizardStep::Off => {
                paint_pane_title(cells, "Mobile Companion", None);
                paint(cells, width, body_top + 3, cx, &fit("Access your CLIs from Android/iOS", room), fg, bg, 0);
                paint(cells, width, body_top + 4, cx, &fit("with Push alerts over Tailscale.", room), muted, bg, 0);
                if body_top + 7 < body_bot {
                    dividers.push((cx, cr, body_top + 6));
                    push_modal_btn(cells, zones, buttons, cols, cr, body_top + 7, cx, " Start Setup ", accent, bg, PanelButtonKind::Primary, PanelHit::RemoteStart);
                }
            }
            WizardStep::Checking => {
                paint_pane_title(cells, "Mobile Setup", None);
                paint(cells, width, body_top + 3, cx, &fit("Checking Tailscale...", room), muted, bg, 0);
            }
            WizardStep::InstallTailscale => {
                paint_pane_title(cells, "Mobile Setup", Some("1/3"));
                paint(cells, width, body_top + 3, cx, &fit("Install Tailscale", room), fg, bg, 0);
                paint(cells, width, body_top + 4, cx, &fit("Private access without open ports.", room), muted, bg, 0);
                if body_top + 7 < body_bot {
                    dividers.push((cx, cr, body_top + 6));
                    let end = push_modal_btn(cells, zones, buttons, cols, cr, body_top + 7, cx, " Open tailscale.com ", accent, bg, PanelButtonKind::Primary, PanelHit::RemoteOpenInstall);
                    push_modal_btn(cells, zones, buttons, cols, cr, body_top + 7, end + 1, " Check ", fg, bg, PanelButtonKind::Secondary, PanelHit::RemoteRetryServe);
                }
            }
            WizardStep::ConnectTailscale => {
                paint_pane_title(cells, "Mobile Setup", Some("1/3"));
                paint(cells, width, body_top + 3, cx, &fit("Connect Tailscale", room), fg, bg, 0);
                paint(cells, width, body_top + 4, cx, &fit("Run: tailscale up", room), accent, bg, 0);
                paint(cells, width, body_top + 5, cx, &fit("Sign in on desktop and phone.", room), muted, bg, 0);
                if body_top + 8 < body_bot {
                    dividers.push((cx, cr, body_top + 7));
                    push_modal_btn(cells, zones, buttons, cols, cr, body_top + 8, cx, " Check again ", accent, bg, PanelButtonKind::Primary, PanelHit::RemoteRetryServe);
                }
            }
            WizardStep::NeedsOperator { command } => {
                paint_pane_title(cells, "Mobile Setup", Some("2/3"));
                paint(cells, width, body_top + 3, cx, &fit("Allow Tailscale HTTPS", room), fg, bg, 0);
                paint(cells, width, body_top + 4, cx, &fit(command, room), accent, bg, 0);
                if body_top + 9 < body_bot {
                    dividers.push((cx, cr, body_top + 6));
                    let mut ax = cx;
                    if crate::remote::tailscale::supports_pkexec() {
                        ax = push_modal_btn(cells, zones, buttons, cols, cr, body_top + 7, ax, " Authorize ", accent, bg, PanelButtonKind::Primary, PanelHit::RemoteAuthorizeOperator) + 1;
                    }
                    let copy = if page.copied { " Copied ✓ " } else { " Copy cmd " };
                    let copy_fg = if page.copied { ok } else { fg };
                    ax = push_modal_btn(cells, zones, buttons, cols, cr, body_top + 7, ax, copy, copy_fg, bg, PanelButtonKind::Secondary, PanelHit::RemoteCopyOperator) + 1;
                    push_modal_btn(cells, zones, buttons, cols, cr, body_top + 7, ax, " Check ", fg, bg, PanelButtonKind::Secondary, PanelHit::RemoteRetryServe);
                    push_modal_btn(cells, zones, buttons, cols, cr, body_top + 9, cx, " Skip (HTTP, no Push) ", muted, bg, PanelButtonKind::Subtle, PanelHit::RemoteSkipHttps);
                }
            }
            WizardStep::EnableServe { .. } => {
                paint_pane_title(cells, "Mobile Setup", Some("2/3"));
                paint(cells, width, body_top + 3, cx, &fit("Enable Tailscale HTTPS", room), fg, bg, 0);
                paint(cells, width, body_top + 4, cx, &fit("Required for PWA install & Push.", room), muted, bg, 0);
                let status_line = if page.polling_enable {
                    "Waiting for approval in browser..."
                } else {
                    "Approve once, then return here."
                };
                paint(cells, width, body_top + 5, cx, &fit(status_line, room), muted, bg, 0);
                if body_top + 10 < body_bot {
                    dividers.push((cx, cr, body_top + 7));
                    let end = push_modal_btn(cells, zones, buttons, cols, cr, body_top + 8, cx, " Open Tailscale ", accent, bg, PanelButtonKind::Primary, PanelHit::RemoteEnableServe);
                    push_modal_btn(cells, zones, buttons, cols, cr, body_top + 8, end + 1, " Check now ", fg, bg, PanelButtonKind::Secondary, PanelHit::RemoteRetryServe);
                    push_modal_btn(cells, zones, buttons, cols, cr, body_top + 10, cx, " Skip (HTTP, no Push) ", muted, bg, PanelButtonKind::Subtle, PanelHit::RemoteSkipHttps);
                }
            }
            WizardStep::ServeError { message } => {
                paint_pane_title(cells, "Mobile Setup", Some("2/3"));
                paint(cells, width, body_top + 3, cx, &fit("Tailscale HTTPS issue", room), fg, bg, 0);
                paint(cells, width, body_top + 4, cx, &fit(message, room), muted, bg, 0);
                if body_top + 7 < body_bot {
                    dividers.push((cx, cr, body_top + 6));
                    let end = push_modal_btn(cells, zones, buttons, cols, cr, body_top + 7, cx, " Retry ", accent, bg, PanelButtonKind::Primary, PanelHit::RemoteRetryServe);
                    push_modal_btn(cells, zones, buttons, cols, cr, body_top + 7, end + 1, " Skip (HTTP) ", muted, bg, PanelButtonKind::Secondary, PanelHit::RemoteSkipHttps);
                }
            }
            WizardStep::Ready => unreachable!(),
        }
        return;
    }

    // Step 3/3: Ready
    let qr_w = page.qr.map_or(0, |(w, _, _)| w);
    let qr_h = page.qr.map_or(0, |(_, h, _)| h);
    let slot_w = page.qr_slot.0.max(qr_w).max(35);
    let slot_h = page.qr_slot.1.max(qr_h).max(18);
    let is_https = page.mode_label == "Tailscale HTTPS";
    let display_addr = if is_https {
        page.base_url.strip_prefix("https://").unwrap_or(page.base_url)
    } else {
        page.base_url
    };
    let dot_rgb = if is_https && page.mobile_peers_online > 0 { ok_rgb } else { warn_rgb };
    let peer_suffix = if page.mobile_peers_online > 0 {
        "Phone online"
    } else if page.mobile_peers_total > 0 {
        "Turn on phone VPN"
    } else {
        "Install on phone"
    };
    let mut status_text = if is_https {
        format!("Tailscale HTTPS · {peer_suffix}")
    } else {
        "HTTP fallback · No Push".to_string()
    };
    if page.push_subscribers > 0 {
        status_text.push_str(&format!(" · {} push", page.push_subscribers));
    }
    let hint_text = match page.qr_mode {
        MobileQrMode::Pair => {
            if page.mobile_peers_online > 0 {
                "Scan on phone, tap ↓ to install"
            } else {
                "Turn on Tailscale VPN on phone"
            }
        }
        MobileQrMode::AndroidStore => "Google Play · Install Tailscale",
        MobileQrMode::IosStore => "App Store · Install Tailscale",
    };

    paint_pane_title(cells, "Mobile Companion", Some("3/3"));
    let avail_h = body_bot.saturating_sub(body_top);
    let fits_vert = slot_w + 2 <= cw && 10 + slot_h <= avail_h;
    let info_w = 27u16;
    let fits_horiz = !fits_vert && info_w + slot_w + 2 <= cw && slot_h + 2 <= avail_h;

    let qr_pos;
    if fits_vert {
        *status_dot = Some((cx, body_top + 2, dot_rgb));
        paint(cells, width, body_top + 2, cx + 2, &fit(&status_text, room.saturating_sub(2)), if is_https { fg } else { warn_rgb.pack() }, bg, 0);
        paint(cells, width, body_top + 3, cx + 2, &fit(display_addr, room.saturating_sub(2)), muted, bg, 0);

        let mut qx = cx;
        for (mode, label) in [
            (MobileQrMode::Pair, " Pair "),
            (MobileQrMode::AndroidStore, " Android "),
            (MobileQrMode::IosStore, " iOS "),
        ] {
            let active = page.qr_mode == mode;
            let end = push_modal_btn(cells, zones, buttons, cols, cr, body_top + 5, qx, label, if active { fg } else { muted }, bg, if active { PanelButtonKind::Primary } else { PanelButtonKind::Subtle }, PanelHit::RemoteQrMode(mode));
            qx = end + 1;
        }

        qr_pos = if qr_w > 0 && qr_h > 0 {
            let gx = cx + cw.saturating_sub(qr_w) / 2;
            let gy = body_top + 6 + slot_h.saturating_sub(qr_h) / 2;
            Some((gx, gy))
        } else {
            None
        };

        let hint_row = (body_top + 6 + slot_h).min(body_bot.saturating_sub(2));
        paint(cells, width, hint_row, cx, &fit(hint_text, room), muted, bg, 0);
        let foot_row = (hint_row + 1).min(body_bot.saturating_sub(1));
        let copy_fg = if page.copied { ok } else { fg };
        let copy_lbl = if page.copied { " Copied ✓ " } else { " Copy URL " };
        let end1 = push_modal_btn(cells, zones, buttons, cols, cr, foot_row, cx, copy_lbl, copy_fg, bg, PanelButtonKind::Secondary, PanelHit::RemoteCopyUrl);
        let end2 = push_modal_btn(cells, zones, buttons, cols, cr, foot_row, end1 + 1, " Rotate ", fg, bg, PanelButtonKind::Secondary, PanelHit::RemoteRotate);
        if page.push_subscribers > 0 {
            push_modal_btn(cells, zones, buttons, cols, cr, foot_row, end2 + 1, " Test ", fg, bg, PanelButtonKind::Secondary, PanelHit::RemoteTestPush);
        } else if !is_https {
            push_modal_btn(cells, zones, buttons, cols, cr, foot_row, end2 + 1, " HTTPS ", accent, bg, PanelButtonKind::Primary, PanelHit::RemoteRetryServe);
        }
        push_modal_btn(cells, zones, buttons, cols, cr, foot_row, cr.saturating_sub(6), " Off ", muted, bg, PanelButtonKind::Danger, PanelHit::RemoteStop);
    } else if fits_horiz {
        let info_end = cx + info_w;
        let info_room = usize::from(info_w.saturating_sub(2));
        *status_dot = Some((cx, body_top + 3, dot_rgb));
        paint(cells, width, body_top + 3, cx + 2, &fit(&status_text, info_room), if is_https { fg } else { warn_rgb.pack() }, bg, 0);
        paint(cells, width, body_top + 4, cx + 2, &fit(display_addr, info_room), muted, bg, 0);

        let mut qx = cx;
        for (mode, label) in [
            (MobileQrMode::Pair, " Pair "),
            (MobileQrMode::AndroidStore, " Android "),
            (MobileQrMode::IosStore, " iOS "),
        ] {
            let active = page.qr_mode == mode;
            let end = push_modal_btn(cells, zones, buttons, cols, info_end, body_top + 6, qx, label, if active { fg } else { muted }, bg, if active { PanelButtonKind::Primary } else { PanelButtonKind::Subtle }, PanelHit::RemoteQrMode(mode));
            qx = end + 1;
        }
        paint(cells, width, body_top + 8, cx, &fit(hint_text, usize::from(info_w)), muted, bg, 0);
        let foot_row = (body_top + 10).min(body_bot.saturating_sub(1));
        let copy_lbl = if page.copied { " Copied " } else { " Copy " };
        let mut ax = cx;
        ax = push_modal_btn(cells, zones, buttons, cols, info_end, foot_row, ax, copy_lbl, if page.copied { ok } else { fg }, bg, PanelButtonKind::Secondary, PanelHit::RemoteCopyUrl) + 1;
        ax = push_modal_btn(cells, zones, buttons, cols, info_end, foot_row, ax, " Rotate ", fg, bg, PanelButtonKind::Secondary, PanelHit::RemoteRotate) + 1;
        push_modal_btn(cells, zones, buttons, cols, info_end, foot_row, ax, " Off ", muted, bg, PanelButtonKind::Danger, PanelHit::RemoteStop);

        qr_pos = if qr_w > 0 && qr_h > 0 {
            let slot_x = info_end + 1;
            let gx = slot_x + cr.saturating_sub(slot_x).saturating_sub(qr_w) / 2;
            let gy = body_top + 1 + avail_h.saturating_sub(1).saturating_sub(qr_h) / 2;
            Some((gx, gy))
        } else {
            None
        };
    } else {
        *status_dot = Some((cx, body_top + 3, dot_rgb));
        paint(cells, width, body_top + 3, cx + 2, &fit(&status_text, room.saturating_sub(2)), if is_https { fg } else { warn_rgb.pack() }, bg, 0);
        paint(cells, width, body_top + 4, cx + 2, &fit(display_addr, room.saturating_sub(2)), muted, bg, 0);
        paint(cells, width, body_top + 6, cx, &fit("Enlarge window to display QR", room), muted, bg, 0);
        let foot_row = (body_top + 8).min(body_bot.saturating_sub(1));
        let end1 = push_modal_btn(cells, zones, buttons, cols, cr, foot_row, cx, if page.copied { " Copied " } else { " Copy " }, if page.copied { ok } else { fg }, bg, PanelButtonKind::Secondary, PanelHit::RemoteCopyUrl);
        push_modal_btn(cells, zones, buttons, cols, cr, foot_row, end1 + 1, " Rotate ", fg, bg, PanelButtonKind::Secondary, PanelHit::RemoteRotate);
        push_modal_btn(cells, zones, buttons, cols, cr, foot_row, cr.saturating_sub(6), " Off ", muted, bg, PanelButtonKind::Danger, PanelHit::RemoteStop);
        qr_pos = None;
    }

    if let (Some((qw, qh, chars)), Some((gx, gy))) = (page.qr, qr_pos) {
        let qr_fg = color::Rgb::new(0x00, 0x00, 0x00).pack();
        let qr_bg = color::Rgb::new(0xFF, 0xFF, 0xFF).pack();
        for r in 0..qh {
            for c in 0..qw {
                let ch = chars[usize::from(r) * usize::from(qw) + usize::from(c)];
                put(cells, width, gx + c, gy + r, ch, qr_fg, qr_bg, 0);
            }
        }
        *qr_rect = Some((gx, gy, qw, qh));
    }
}

fn render_narrow(
    grid_cols: u16,
    grid_rows: u16,
    theme: Theme,
    req: SettingsRequest<'_>,
) -> Option<Panel> {
    let cols = grid_cols.saturating_sub(2).min(52);
    let rows = grid_rows.saturating_sub(2).min(20);
    if cols < 22 || rows < 8 {
        return None;
    }
    let origin_col = grid_cols.saturating_sub(cols) / 2;
    let origin_row = grid_rows.saturating_sub(rows) / 2;
    let width = usize::from(cols);
    let bg = theme.panel.pack();
    let fg = theme.fg.pack();
    let muted = theme.muted.pack();
    let accent = theme.accent.pack();
    let bold = crate::cell::BOLD;
    let mut cells = vec![Cell::blank(fg, bg); width * usize::from(rows)];
    let mut zones = Vec::new();
    let mut buttons = Vec::new();
    let mut toggles = Vec::new();
    let mut dividers = Vec::new();

    paint(&mut cells, width, 0, 1, "Settings", fg, bg, bold);
    let close_col = cols.saturating_sub(2);
    put(&mut cells, width, close_col, 0, '×', muted, bg, 0);
    zones.push(Zone { col: close_col.saturating_sub(1), end: cols, row: 0, action: PanelHit::Close });

    // Compact section selector tabs on row 1
    let mut tx = 1u16;
    for sec in SettingsSection::ALL {
        let lbl = format!(" {} ", sec.short_label());
        let lw = lbl.chars().count() as u16;
        if tx + lw >= cols {
            break;
        }
        let active = sec == req.section;
        push_modal_btn(
            &mut cells,
            &mut zones,
            &mut buttons,
            cols,
            cols.saturating_sub(1),
            1,
            tx,
            &lbl,
            if active { fg } else { muted },
            bg,
            if active { PanelButtonKind::Primary } else { PanelButtonKind::Subtle },
            PanelHit::Section(sec),
        );
        tx += lw;
    }
    dividers.push((0, cols, 2));

    let row = 3u16;
    let max_r = cols.saturating_sub(1);
    match req.section {
        SettingsSection::Appearance => {
            paint(&mut cells, width, row, 1, "Font", muted, bg, 0);
            push_modal_btn(&mut cells, &mut zones, &mut buttons, cols, max_r, row, cols.saturating_sub(9), " ‹ ", fg, bg, PanelButtonKind::Secondary, PanelHit::PrevFont);
            push_modal_btn(&mut cells, &mut zones, &mut buttons, cols, max_r, row, cols.saturating_sub(5), " › ", fg, bg, PanelButtonKind::Secondary, PanelHit::NextFont);
            if row + 1 < rows {
                paint(&mut cells, width, row + 1, 1, &format!("Size {:.0}px", req.size), fg, bg, 0);
                push_modal_btn(&mut cells, &mut zones, &mut buttons, cols, max_r, row + 1, cols.saturating_sub(9), " − ", fg, bg, PanelButtonKind::Secondary, PanelHit::Smaller);
                push_modal_btn(&mut cells, &mut zones, &mut buttons, cols, max_r, row + 1, cols.saturating_sub(5), " + ", fg, bg, PanelButtonKind::Secondary, PanelHit::Larger);
            }
            if row + 2 < rows {
                paint(&mut cells, width, row + 2, 1, "Glass", fg, bg, 0);
                push_modal_toggle(&mut zones, &mut toggles, row + 2, 1, cols.saturating_sub(5), max_r, req.glass, PanelHit::Glass);
            }
            if row + 3 < rows {
                paint(&mut cells, width, row + 3, 1, "Theme", fg, bg, 0);
                let next_style = (req.style + 1) % THEMES.len();
                let theme_lbl = format!(" {} › ", color::theme(req.style).name);
                let tx = max_r.saturating_sub(theme_lbl.chars().count() as u16);
                push_modal_btn(&mut cells, &mut zones, &mut buttons, cols, max_r, row + 3, tx, &theme_lbl, accent, bg, PanelButtonKind::Secondary, PanelHit::Style(next_style));
            }
        }
        SettingsSection::GlassLook => {
            paint(&mut cells, width, row, 1, "Glass mode", fg, bg, 0);
            push_modal_toggle(&mut zones, &mut toggles, row, 1, cols.saturating_sub(5), max_r, req.glass, PanelHit::Glass);
            if row + 2 < rows {
                push_modal_btn(&mut cells, &mut zones, &mut buttons, cols, max_r, row + 2, 1, " Restore default ", accent, bg, PanelButtonKind::Secondary, PanelHit::GlassReset);
            }
        }
        SettingsSection::Keymap => {
            paint(&mut cells, width, row, 1, &fit("Enlarge window to edit keymap", usize::from(cols.saturating_sub(2))), muted, bg, 0);
            if req.keymap.has_overrides() && row + 2 < rows {
                push_modal_btn(&mut cells, &mut zones, &mut buttons, cols, max_r, row + 2, 1, " Restore defaults ", accent, bg, PanelButtonKind::Secondary, PanelHit::KeymapResetAll);
            }
        }
        SettingsSection::MobilePwa => {
            paint(&mut cells, width, row, 1, &fit("Enlarge window for QR pairing", usize::from(cols.saturating_sub(2))), muted, bg, 0);
        }
    }

    Some(Panel {
        origin_col,
        origin_row,
        cols,
        rows,
        cells,
        keycaps: Vec::new(),
        buttons,
        toggles,
        hover_rows: Vec::new(),
        dividers,
        v_dividers: Vec::new(),
        status_dot: None,
        qr_rect: None,
        zones,
    })
}

/// Draws each `+`-separated token as its own key, starting at `col`.
fn paint_shortcut(
    cells: &mut [Cell],
    keycaps: &mut Vec<(u16, u16, u16)>,
    width: usize,
    cols: u16,
    row: u16,
    mut col: u16,
    shortcut: &str,
    fg: u32,
    bg: u32,
) {
    for (index, token) in shortcut.split('+').enumerate() {
        if index > 0 {
            col = col.saturating_add(1);
        }
        let len = token.chars().count() as u16;
        let end = col.saturating_add(len).saturating_add(2);
        if end >= cols {
            break;
        }
        paint(cells, width, row, col + 1, token, fg, bg, 0);
        keycaps.push((col, end, row));
        col = end;
    }
}

pub fn config_dir() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .unwrap_or_else(|| PathBuf::from(".config"));
    base.join("rustty")
}

pub(crate) fn config_path() -> PathBuf {
    config_dir().join("ui.conf")
}

fn fit(text: &str, width: usize) -> String {
    let mut out = String::new();
    for ch in text.chars().take(width) {
        out.push(ch);
    }
    out
}

fn paint(cells: &mut [Cell], width: usize, row: u16, col: u16, text: &str, fg: u32, bg: u32, flags: u32) {
    let mut cursor = usize::from(col);
    for ch in text.chars() {
        if cursor >= width {
            break;
        }
        put_at(cells, width, cursor, row, ch, fg, bg, flags);
        cursor += 1;
    }
}

fn put(cells: &mut [Cell], width: usize, col: u16, row: u16, ch: char, fg: u32, bg: u32, flags: u32) {
    put_at(cells, width, usize::from(col), row, ch, fg, bg, flags);
}

fn put_at(cells: &mut [Cell], width: usize, col: usize, row: u16, ch: char, fg: u32, bg: u32, flags: u32) {
    if col >= width {
        return;
    }
    let index = usize::from(row) * width + col;
    if let Some(cell) = cells.get_mut(index) {
        *cell = Cell { cp: ch as u32, fg, bg, flags };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_req<'a>(section: SettingsSection) -> SettingsRequest<'a> {
        static DEFAULT_MAP: std::sync::OnceLock<Keymap> = std::sync::OnceLock::new();
        let keymap = DEFAULT_MAP.get_or_init(Keymap::default);
        SettingsRequest {
            section,
            font_name: "JetBrains Mono",
            size: 15.0,
            style: 0,
            glass: true,
            restore: RestoreMode::Crash,
            tab_icons: TabIconsMode::Agents,
            remote: false,
            glass_page: GlassPage {
                tune: GlassTune::default(),
                light: false,
                scroll: 0,
            },
            keys_scroll: 0,
            keymap,
            keymap_capture: None,
            keymap_notice: None,
            mobile: None,
        }
    }

    fn row_str(panel: &Panel, row: u16) -> String {
        let start = usize::from(row) * usize::from(panel.cols);
        panel.cells[start..start + usize::from(panel.cols)]
            .iter()
            .filter_map(|c| char::from_u32(c.cp))
            .collect()
    }

    #[test]
    fn settings_modal_is_centered_with_jetbrains_sidebar() {
        let theme = color::theme(0);
        let panel = render_panel(100, 32, theme, sample_req(SettingsSection::Appearance)).expect("panel");
        let expected_col = (100 - panel.cols) / 2;
        let expected_row = (32 - panel.rows) / 2;
        assert_eq!((panel.origin_col, panel.origin_row), (expected_col, expected_row));
        assert!(!panel.v_dividers.is_empty(), "sidebar vertical divider missing");
        assert!(panel.dividers.len() >= 2, "header/footer horizontal dividers missing");
        assert_eq!(SettingsSection::ALL.len(), 4);
        for (i, sec) in SettingsSection::ALL.iter().copied().enumerate() {
            assert_eq!(panel.hit(panel.origin_col + 2, panel.origin_row + 3 + i as u16), Some(PanelHit::Section(sec)));
        }
        assert_eq!(panel.hit(panel.origin_col + panel.cols - 3, panel.origin_row), Some(PanelHit::Close));
        assert_eq!(panel.hit(panel.origin_col + panel.cols - 4, panel.origin_row + panel.rows - 1), Some(PanelHit::Close));
        assert!(row_str(&panel, 0).contains("Settings"));
        assert!(row_str(&panel, panel.rows - 1).contains("OK"));
        assert!(row_str(&panel, 4).contains("15 px"));
        assert_eq!(panel.hit(panel.origin_col + panel.cols - 15, panel.origin_row + 6), Some(PanelHit::SetTabIcons(TabIconsMode::Agents)));
        assert_eq!(panel.hit(panel.origin_col + panel.cols - 7, panel.origin_row + 6), Some(PanelHit::SetTabIcons(TabIconsMode::Robots)));
        assert_eq!(panel.hit(panel.origin_col + panel.cols - 21, panel.origin_row + 7), Some(PanelHit::SetRestore(RestoreMode::Off)));
        assert_eq!(panel.hit(panel.origin_col + panel.cols - 15, panel.origin_row + 7), Some(PanelHit::SetRestore(RestoreMode::Crash)));
        assert_eq!(panel.hit(panel.origin_col + panel.cols - 7, panel.origin_row + 7), Some(PanelHit::SetRestore(RestoreMode::Always)));
        assert_eq!(panel.hit(panel.origin_col + 21, panel.origin_row + 8), Some(PanelHit::Glass));
        assert!(panel.toggles.iter().any(|t| t.action == PanelHit::Glass && t.on));
        assert_eq!(panel.hit(panel.origin_col + 21, panel.origin_row + 11), Some(PanelHit::Style(0)));
        assert_eq!(panel.hit(panel.origin_col + 21, panel.origin_row + 12), Some(PanelHit::Style(3)));
    }

    #[test]
    fn all_six_themes_visible_in_short_high_font_window() {
        let theme = color::theme(0);
        let panel = render_panel(64, 18, theme, sample_req(SettingsSection::Appearance)).expect("panel");
        let full_text: String = panel.cells.iter().filter_map(|c| char::from_u32(c.cp)).collect();
        for (idx, item) in THEMES.iter().enumerate() {
            assert!(full_text.contains(item.name), "theme '{}' missing from short settings modal", item.name);
            assert!(
                panel.buttons.iter().any(|b| b.action == PanelHit::Style(idx)),
                "theme '{}' button missing for index {idx}",
                item.name
            );
        }
        assert!(panel.toggles.iter().any(|t| t.action == PanelHit::Glass));
        assert!(!full_text.contains("[ on]") && !full_text.contains("[off]"));
    }

    #[test]
    fn tab_icons_key_roundtrips_in_ui_conf() {
        let mut ui = Ui {
            open: false,
            size: 15.0,
            style: 0,
            fonts: Vec::new(),
            font: 0,
            cwd: None,
            glass: false,
            restore: RestoreMode::default(),
            tab_icons: TabIconsMode::default(),
            remote: false,
            remote_port: crate::remote::DEFAULT_PORT,
            limits_cmd: None,
            keymap: Keymap::default(),
            glass_tune: GlassTune::default(),
        };
        assert_eq!(ui.tab_icons, TabIconsMode::Agents);
        ui.apply_text("tab_icons=robots\nlimits=off\n");
        assert_eq!(ui.tab_icons, TabIconsMode::Robots);
        assert_eq!(ui.tab_icons.next(), TabIconsMode::Agents);
        ui.apply_text("tab_icons=agents\n");
        assert_eq!(ui.tab_icons, TabIconsMode::Agents);
    }

    #[test]
    fn glass_keys_roundtrip_and_one_number_covers_both_themes() {
        let defaults = GlassTune::default();
        let parsed = GlassTune::from_text(&defaults.text());
        assert_eq!(parsed.text(), defaults.text());
        assert!((parsed.opacity - 0.78).abs() < 1e-4);
        assert!((parsed.body_top.dark - 0.035).abs() < 1e-4);
        assert!((parsed.body_top.light - 0.22).abs() < 1e-4);

        let custom = GlassTune::from_text(
            "glass_opacity=0.4\nglass_body_top=0.2\nglass_inset=9\nglass_shadow_y=-2\n# glass_gap=1\n",
        );
        assert!((custom.opacity - 0.4).abs() < 1e-4);
        assert!((custom.body_top.dark - 0.2).abs() < 1e-4 && (custom.body_top.light - 0.2).abs() < 1e-4);
        assert!((custom.inset - 9.0).abs() < 1e-4);
        assert!((custom.shadow_y + 2.0).abs() < 1e-4);
        assert!((custom.gap - defaults.gap).abs() < 1e-4);
        assert!((custom.radius - 14.0).abs() < 1e-4);

        let clamped = GlassTune::from_text("glass_opacity=4\nglass_shadow_blur=-3\nglass_bar=4\n");
        assert!((clamped.opacity - 1.0).abs() < 1e-4);
        assert_eq!(clamped.shadow_blur, 0.0);
        assert_eq!(clamped.bar, 16.0);
        assert!((clamped.sheet - defaults.sheet).abs() < 1e-4, "a bad line leaves the other keys");
    }

    #[test]
    fn glass_keymap_and_mobile_sections_render_inside_centered_modal() {
        let theme = color::theme(0);

        let glass = render_panel(90, 28, theme, sample_req(SettingsSection::GlassLook)).expect("glass");
        assert!(row_str(&glass, 2).contains("Glass & Look"));
        assert!(row_str(&glass, 5).contains("Tint") && row_str(&glass, 5).contains("0.78"));
        assert_eq!(glass.hit(glass.origin_col + glass.cols - 6, glass.origin_row + 2), Some(PanelHit::GlassReset));
        assert!(glass.toggles.iter().any(|t| t.action == PanelHit::Glass));
        assert!(glass_scroll_max(28) > 0);

        let keys = render_panel(90, 28, theme, sample_req(SettingsSection::Keymap)).expect("keys");
        assert!(row_str(&keys, 2).contains("Keymap"));
        assert!(!keys.keycaps.is_empty(), "keymap should draw GPU keycaps");
        assert!(keys_scroll_max(28) > 0);

        use crate::remote::{MobileQrMode, WizardStep};
        let qr = crate::remote::qr::render_qr_halfblocks("https://host.ts.net:8443/#t=abc1234567890123456789").unwrap();
        let slot = (qr.0.max(37), qr.1.max(20));
        let mut req_mob = sample_req(SettingsSection::MobilePwa);
        req_mob.remote = true;
        req_mob.mobile = Some(MobilePage {
            step: &WizardStep::Ready,
            show_back: false,
            polling_enable: false,
            qr_mode: MobileQrMode::Pair,
            mobile_peers_total: 1,
            mobile_peers_online: 1,
            mode_label: "Tailscale HTTPS",
            base_url: "https://host.ts.net:8443",
            push_subscribers: 1,
            copied: false,
            qr: Some((qr.0, qr.1, &qr.2)),
            qr_slot: slot,
        });
        let mob = render_panel(100, 40, theme, req_mob).expect("mobile");
        assert!(mob.qr_rect.is_some());
        assert!(mob.status_dot.is_some());
        assert_eq!((mob.origin_col, mob.origin_row), ((100 - mob.cols) / 2, (40 - mob.rows) / 2));

        // Narrow fallback stays centered and switches tabs
        let narrow = render_panel(44, 14, theme, sample_req(SettingsSection::Appearance)).expect("narrow");
        assert_eq!((narrow.origin_col, narrow.origin_row), ((44 - narrow.cols) / 2, (14 - narrow.rows) / 2));
        assert_eq!(narrow.hit(narrow.origin_col + 2, narrow.origin_row + 1), Some(PanelHit::Section(SettingsSection::Appearance)));
    }

    #[test]
    fn keymap_section_renders_editable_rows_capture_and_reset_controls() {
        let theme = color::theme(0);
        let mut map = Keymap::default();
        let mut req = sample_req(SettingsSection::Keymap);
        req.keymap = &map;

        let panel = render_panel(90, 28, theme, req).expect("keymap panel");
        assert!(row_str(&panel, 2).contains("Keymap"));
        assert!(row_str(&panel, 3).contains("Click any shortcut"));
        assert_eq!(panel.hit(panel.origin_col + 21, panel.origin_row + 4), Some(PanelHit::KeymapEdit(KeyAction::NewTab)));
        assert!(panel.hover_rows.iter().any(|&(_, _, _, hit)| hit == PanelHit::KeymapEdit(KeyAction::NewTab)));
        assert_eq!(panel.hit(panel.origin_col + panel.cols - 4, panel.origin_row + 2), Some(PanelHit::KeymapResetAll));

        // Capture mode displays prompt
        req.keymap_capture = Some(KeyAction::NewTab);
        let cap_panel = render_panel(90, 28, theme, req).expect("capture panel");
        assert!(row_str(&cap_panel, 4).contains("Press keys…"));

        // Overridden binding shows per-row reset button
        map.apply_config("new_tab", "Ctrl+Alt+N");
        let mut req_ov = sample_req(SettingsSection::Keymap);
        req_ov.keymap = &map;
        let ov_panel = render_panel(90, 28, theme, req_ov).expect("override panel");
        assert_eq!(ov_panel.hit(ov_panel.origin_col + ov_panel.cols - 4, ov_panel.origin_row + 4), Some(PanelHit::KeymapReset(KeyAction::NewTab)));

        // Ui::apply_text persists keymap_* overrides including unbound
        let mut ui = Ui {
            open: false,
            size: 15.0,
            style: 0,
            fonts: Vec::new(),
            font: 0,
            cwd: None,
            glass: false,
            restore: RestoreMode::default(),
            tab_icons: TabIconsMode::default(),
            remote: false,
            remote_port: crate::remote::DEFAULT_PORT,
            limits_cmd: None,
            keymap: Keymap::default(),
            glass_tune: GlassTune::default(),
        };
        ui.apply_text("keymap_new_tab=Ctrl+Alt+N\nkeymap_find=none\n");
        assert_eq!(ui.keymap.get(KeyAction::NewTab), crate::keymap::KeyChord::parse("Ctrl+Alt+N"));
        assert_eq!(ui.keymap.get(KeyAction::Find), None);
    }
}
