//! Appearance panel and the file that stores the choice.

use std::path::PathBuf;

use crate::cell::Cell;
use crate::color::{self, Theme, THEMES};
use crate::font::{self, FontChoice};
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
            Self::Agents => "[agents]",
            Self::Robots => "[robots]",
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
    /// Shows the AI Limits addon button in the top bar and enables its popover.
    pub limits: bool,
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
            limits: true,
            restore: RestoreMode::default(),
            tab_icons: TabIconsMode::default(),
            remote: false,
            remote_port: crate::remote::DEFAULT_PORT,
            limits_cmd: None,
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
                "limits" => self.limits = matches!(value, "on" | "true" | "1" | "yes"),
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
        let limits = if self.limits { "on" } else { "off" };
        let restore = self.restore.as_str();
        let tab_icons = self.tab_icons.as_str();
        let remote = if self.remote { "on" } else { "off" };
        let remote_port = self.remote_port;
        let text = format!(
            "size={}\nstyle={}\nfont={}\nglass={glass}\nlimits={limits}\nrestore={restore}\ntab_icons={tab_icons}\nremote={remote}\nremote_port={remote_port}\n{}{limits_cmd}{cwd}",
            self.size,
            color::theme(self.style).id,
            font,
            self.glass_tune.text()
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanelHit {
    Close,
    Smaller,
    Larger,
    PrevFont,
    NextFont,
    Glass,
    Limits,
    Restore,
    TabIcons,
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
}

/// Shortcuts Rustty handles itself. Anything else goes to the shell.
const KEYS: &[(&str, &str)] = &[
    ("Ctrl+Shift+T", "new tab"),
    ("Alt+Shift+T", "reopen tab"),
    ("Ctrl+Shift+W", "close tab"),
    ("Ctrl+Shift+Q", "close tab"),
    ("Ctrl+Tab", "next tab"),
    ("Ctrl+Shift+Tab", "previous tab"),
    ("Ctrl+Shift+←", "previous tab"),
    ("Ctrl+Shift+→", "next tab"),
    ("Ctrl+PageUp", "previous tab"),
    ("Ctrl+PageDown", "next tab"),
    ("Ctrl+Shift+1–9", "jump to a tab"),
    ("Shift+PageUp", "scroll up"),
    ("Shift+PageDown", "scroll down"),
    ("Ctrl+Shift+C", "copy"),
    ("Ctrl+Shift+V", "paste"),
    ("Ctrl+F", "find in tab"),
    ("middle-click", "paste selection"),
    ("drag", "select text"),
    ("Shift+click", "extend selection"),
    ("double-click", "select a word"),
    ("triple-click", "select the line"),
    ("drag a tab", "move the tab"),
    ("click a link", "open it"),
    ("Ctrl+,", "appearance"),
    ("Ctrl+Shift+L", "AI limits"),
    ("Ctrl+Shift+M", "mobile companion"),
    ("Copilot / RCtrl", "voice (hold/tap)"),
    ("Ctrl+Enter", "insert a newline"),
    ("Shift+Enter", "insert a newline"),
    ("Esc", "back or close"),
];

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
    /// Panel-local rows where a horizontal GPU hairline divider should be drawn.
    pub dividers: Vec<u16>,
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

/// Row of the glass switch, AI limits switch, tab restore switch, mobile PWA switch, and the first row of the style list.
const GLASS_ROW: u16 = 6;
const LIMITS_ROW: u16 = 8;
const RESTORE_ROW: u16 = 9;
const TAB_ICONS_ROW: u16 = 10;
const REMOTE_ROW: u16 = 11;
const STYLE_LIST: u16 = 15;

#[allow(clippy::too_many_arguments)]
pub fn render_panel(
    grid_cols: u16,
    grid_rows: u16,
    theme: Theme,
    font_name: &str,
    size: f32,
    style: usize,
    glass: bool,
    limits: bool,
    restore: RestoreMode,
    tab_icons: TabIconsMode,
    remote: bool,
    page: Option<GlassPage>,
    keys: Option<u16>,
    mobile: Option<MobilePage<'_>>,
) -> Option<Panel> {
    if let Some(mobile) = mobile {
        return render_mobile(grid_cols, grid_rows, theme, mobile);
    }
    if let Some(scroll) = keys {
        return render_keys(grid_cols, grid_rows, theme, scroll);
    }
    if let Some(page) = page {
        return render_glass(grid_cols, grid_rows, theme, page);
    }
    let cols = 34u16.min(grid_cols.saturating_sub(1)).max(0);
    let rows = (STYLE_LIST + THEMES.len() as u16).min(grid_rows.saturating_sub(1));
    if cols < 20 || rows < STYLE_LIST + 1 || grid_cols < 21 || grid_rows < STYLE_LIST + 2 {
        return None;
    }
    let origin_col = grid_cols.saturating_sub(cols);
    let origin_row = grid_rows.saturating_sub(rows);
    let mut cells = vec![Cell::blank(theme.fg.pack(), theme.panel.pack()); usize::from(cols) * usize::from(rows)];
    let mut zones = Vec::new();
    let width = usize::from(cols);

    paint(&mut cells, width, 0, 1, "Appearance", theme.fg.pack(), theme.panel.pack(), 0);
    paint_info(&mut cells, &mut zones, width, cols, 0, theme);
    let close_col = cols - 2;
    put(&mut cells, width, close_col, 0, '×', theme.muted.pack(), theme.panel.pack(), 0);
    zones.push(Zone { col: close_col, end: cols, row: 0, action: PanelHit::Close });

    paint(&mut cells, width, 2, 1, "Font", theme.muted.pack(), theme.panel.pack(), 0);
    paint(&mut cells, width, 3, 1, "[<]", theme.accent.pack(), theme.panel.pack(), 0);
    paint(&mut cells, width, 3, cols - 4, "[>]", theme.accent.pack(), theme.panel.pack(), 0);
    let fitted = fit(font_name, usize::from(cols).saturating_sub(10));
    paint(&mut cells, width, 3, 5, &fitted, theme.fg.pack(), theme.panel.pack(), 0);
    zones.push(Zone { col: 0, end: 5, row: 3, action: PanelHit::PrevFont });
    zones.push(Zone { col: cols - 5, end: cols, row: 3, action: PanelHit::NextFont });

    paint(&mut cells, width, 4, 1, "[-]", theme.accent.pack(), theme.panel.pack(), 0);
    paint(&mut cells, width, 4, cols - 4, "[+]", theme.accent.pack(), theme.panel.pack(), 0);
    let size_label = if cols >= 24 { format!("Size: {size:.0} px") } else { format!("{size:.0} px") };
    let size_col = cols.saturating_sub(size_label.chars().count() as u16) / 2;
    paint(&mut cells, width, 4, size_col, &size_label, theme.fg.pack(), theme.panel.pack(), 0);
    zones.push(Zone { col: 0, end: 5, row: 4, action: PanelHit::Smaller });
    zones.push(Zone { col: cols - 5, end: cols, row: 4, action: PanelHit::Larger });

    paint(&mut cells, width, GLASS_ROW, 1, "Glass mode", theme.fg.pack(), theme.panel.pack(), 0);
    let switch = if glass { "[ on]" } else { "[off]" };
    let switch_fg = if glass { theme.accent.pack() } else { theme.muted.pack() };
    paint(&mut cells, width, GLASS_ROW, cols - 6, switch, switch_fg, theme.panel.pack(), 0);
    zones.push(Zone { col: 0, end: cols, row: GLASS_ROW, action: PanelHit::Glass });

    if glass {
        paint(&mut cells, width, GLASS_ROW + 1, 1, "Look", theme.fg.pack(), theme.panel.pack(), 0);
        paint(&mut cells, width, GLASS_ROW + 1, cols - 4, "[>]", theme.accent.pack(), theme.panel.pack(), 0);
        zones.push(Zone { col: 0, end: cols, row: GLASS_ROW + 1, action: PanelHit::GlassLook });
    }

    paint(&mut cells, width, LIMITS_ROW, 1, "AI Limits", theme.fg.pack(), theme.panel.pack(), 0);
    let lim_switch = if limits { "[ on]" } else { "[off]" };
    let lim_fg = if limits { theme.accent.pack() } else { theme.muted.pack() };
    paint(&mut cells, width, LIMITS_ROW, cols - 6, lim_switch, lim_fg, theme.panel.pack(), 0);
    zones.push(Zone { col: 0, end: cols, row: LIMITS_ROW, action: PanelHit::Limits });

    paint(&mut cells, width, RESTORE_ROW, 1, "Restore tabs", theme.fg.pack(), theme.panel.pack(), 0);
    let res_badge = restore.panel_badge();
    let res_fg = if restore == RestoreMode::Off { theme.muted.pack() } else { theme.accent.pack() };
    let res_col = cols.saturating_sub(res_badge.chars().count() as u16 + 1);
    paint(&mut cells, width, RESTORE_ROW, res_col, res_badge, res_fg, theme.panel.pack(), 0);
    zones.push(Zone { col: 0, end: cols, row: RESTORE_ROW, action: PanelHit::Restore });

    paint(&mut cells, width, TAB_ICONS_ROW, 1, "Tab icons", theme.fg.pack(), theme.panel.pack(), 0);
    let icon_badge = tab_icons.panel_badge();
    let icon_fg = if tab_icons == TabIconsMode::Robots { theme.accent.pack() } else { theme.muted.pack() };
    let icon_col = cols.saturating_sub(icon_badge.chars().count() as u16 + 1);
    paint(&mut cells, width, TAB_ICONS_ROW, icon_col, icon_badge, icon_fg, theme.panel.pack(), 0);
    zones.push(Zone { col: 0, end: cols, row: TAB_ICONS_ROW, action: PanelHit::TabIcons });

    paint(&mut cells, width, REMOTE_ROW, 1, "Mobile PWA", theme.fg.pack(), theme.panel.pack(), 0);
    let rem_switch = if remote { "[ on]" } else { "[off]" };
    let rem_fg = if remote { theme.accent.pack() } else { theme.muted.pack() };
    paint(&mut cells, width, REMOTE_ROW, cols - 6, rem_switch, rem_fg, theme.panel.pack(), 0);
    zones.push(Zone { col: 0, end: cols, row: REMOTE_ROW, action: PanelHit::Remote });

    if remote {
        paint(&mut cells, width, REMOTE_ROW + 1, 1, "Pair / QR", theme.fg.pack(), theme.panel.pack(), 0);
        paint(&mut cells, width, REMOTE_ROW + 1, cols - 4, "[>]", theme.accent.pack(), theme.panel.pack(), 0);
        zones.push(Zone { col: 0, end: cols, row: REMOTE_ROW + 1, action: PanelHit::RemotePage });
    }

    paint(&mut cells, width, STYLE_LIST - 1, 1, "Style", theme.muted.pack(), theme.panel.pack(), 0);
    for (index, item) in THEMES.iter().enumerate() {
        let row = STYLE_LIST + index as u16;
        if row >= rows {
            break;
        }
        let selected = index == style;
        let mark = if selected { "●" } else { "○" };
        let fg = if selected { theme.accent.pack() } else { theme.fg.pack() };
        paint(
            &mut cells,
            width,
            row,
            1,
            &format!("{mark} {}", item.name),
            fg,
            theme.panel.pack(),
            0,
        );
        zones.push(Zone { col: 0, end: cols, row, action: PanelHit::Style(index) });
    }

    Some(Panel {
        origin_col,
        origin_row,
        cols,
        rows,
        cells,
        keycaps: Vec::new(),
        buttons: Vec::new(),
        dividers: Vec::new(),
        status_dot: None,
        qr_rect: None,
        zones,
    })
}

/// How far the glass list can scroll for a grid of `grid_rows`.
pub fn glass_scroll_max(grid_rows: u16) -> u16 {
    let (_, visible, _) = glass_body(grid_rows.saturating_sub(1));
    (GlassControl::ALL.len() as u16).saturating_sub(visible)
}

/// `(first control row, visible controls, footer row present)`.
fn glass_body(rows: u16) -> (u16, u16, bool) {
    let room = rows.saturating_sub(3);
    let count = GlassControl::ALL.len() as u16;
    if room == 0 {
        return (3, 0, false);
    }
    if count <= room {
        (3, count, false)
    } else {
        (3, room.saturating_sub(1).max(1), true)
    }
}

fn render_glass(grid_cols: u16, grid_rows: u16, theme: Theme, page: GlassPage) -> Option<Panel> {
    let cols = 34u16.min(grid_cols.saturating_sub(1)).max(0);
    let rows = grid_rows.saturating_sub(1);
    if cols < 20 || rows < 5 || grid_cols < 21 {
        return None;
    }
    let (list_row, visible, footer) = glass_body(rows);
    let max_scroll = (GlassControl::ALL.len() as u16).saturating_sub(visible);
    let scroll = page.scroll.min(max_scroll);
    let origin_col = grid_cols.saturating_sub(cols);
    let origin_row = grid_rows.saturating_sub(rows);
    let mut cells = vec![Cell::blank(theme.fg.pack(), theme.panel.pack()); usize::from(cols) * usize::from(rows)];
    let mut zones = Vec::new();
    let width = usize::from(cols);
    let bg = theme.panel.pack();

    paint(&mut cells, width, 0, 1, "[<]", theme.accent.pack(), bg, 0);
    paint(&mut cells, width, 0, 5, "Glass", theme.fg.pack(), bg, 0);
    zones.push(Zone { col: 0, end: 8, row: 0, action: PanelHit::GlassBack });
    paint_info(&mut cells, &mut zones, width, cols, 0, theme);
    let close_col = cols - 2;
    put(&mut cells, width, close_col, 0, '×', theme.muted.pack(), bg, 0);
    zones.push(Zone { col: close_col, end: cols, row: 0, action: PanelHit::Close });
    paint(&mut cells, width, 1, 1, "For this style", theme.muted.pack(), bg, 0);
    paint(&mut cells, width, 2, 1, "Restore default", theme.accent.pack(), bg, 0);
    zones.push(Zone { col: 0, end: cols, row: 2, action: PanelHit::GlassReset });

    for slot in 0..visible {
        let index = usize::from(scroll) + usize::from(slot);
        let Some(control) = GlassControl::ALL.get(index).copied() else { break };
        let row = list_row + slot;
        let value = num(page.tune.get(control, page.light));
        paint_knob(
            &mut cells,
            &mut zones,
            width,
            cols,
            row,
            control.label(),
            &value,
            PanelHit::GlassNudge(control, -1),
            PanelHit::GlassNudge(control, 1),
            theme,
        );
    }

    if footer {
        let row = rows - 1;
        let up = scroll > 0;
        let down = scroll < max_scroll;
        let up_fg = if up { theme.accent.pack() } else { theme.muted.pack() };
        let down_fg = if down { theme.accent.pack() } else { theme.muted.pack() };
        paint(&mut cells, width, row, 1, "[↑]", up_fg, bg, 0);
        paint(&mut cells, width, row, cols - 4, "[↓]", down_fg, bg, 0);
        let place = format!("{}–{}", scroll + 1, scroll + visible);
        let place_col = cols.saturating_sub(place.chars().count() as u16) / 2;
        paint(&mut cells, width, row, place_col, &place, theme.muted.pack(), bg, 0);
        if up {
            zones.push(Zone { col: 0, end: 5, row, action: PanelHit::GlassScroll(-(visible as i16)) });
        }
        if down {
            zones.push(Zone { col: cols - 5, end: cols, row, action: PanelHit::GlassScroll(visible as i16) });
        }
    }

    Some(Panel {
        origin_col,
        origin_row,
        cols,
        rows,
        cells,
        keycaps: Vec::new(),
        buttons: Vec::new(),
        dividers: Vec::new(),
        status_dot: None,
        qr_rect: None,
        zones,
    })
}

fn render_mobile(grid_cols: u16, grid_rows: u16, theme: Theme, page: MobilePage<'_>) -> Option<Panel> {
    use crate::remote::{MobileQrMode, WizardStep};

    let max_cols = grid_cols.saturating_sub(1);
    let max_rows = grid_rows.saturating_sub(1);
    if max_cols < 28 || max_rows < 6 {
        return None;
    }
    let bg = theme.panel.pack();
    let fg = theme.fg.pack();
    let muted = theme.muted.pack();
    let accent = theme.accent.pack();
    let ok_rgb = color::Rgb::new(0x34, 0xD3, 0x99);
    let warn_rgb = color::Rgb::new(0xF0, 0xA7, 0x7D);
    let ok = ok_rgb.pack();

    let push_btn = |cells: &mut [Cell],
                    zones: &mut Vec<Zone>,
                    buttons: &mut Vec<PanelButton>,
                    stride: u16,
                    max_col: u16,
                    row: u16,
                    col: u16,
                    label: &str,
                    text_fg: u32,
                    kind: PanelButtonKind,
                    action: PanelHit|
     -> u16 {
        let len = label.chars().count() as u16;
        if col + len > max_col {
            return col;
        }
        paint(cells, usize::from(stride), row, col, label, text_fg, bg, 0);
        let end = col + len;
        zones.push(Zone { col, end, row, action });
        buttons.push(PanelButton { col, end, row, kind, action });
        end
    };

    let paint_header = |cells: &mut [Cell],
                        zones: &mut Vec<Zone>,
                        buttons: &mut Vec<PanelButton>,
                        cols: u16,
                        title: &str,
                        badge: Option<&str>| {
        let width = usize::from(cols);
        let title_col = if page.show_back {
            let end = push_btn(
                cells,
                zones,
                buttons,
                cols,
                cols.saturating_sub(1),
                0,
                1,
                " < ",
                accent,
                PanelButtonKind::Subtle,
                PanelHit::RemoteBack,
            );
            end + 1
        } else {
            2
        };
        paint(cells, width, 0, title_col, title, fg, bg, 0);
        let close_col = cols.saturating_sub(3);
        if let Some(b) = badge {
            let bx = close_col.saturating_sub(b.chars().count() as u16 + 2);
            paint(cells, width, 0, bx, b, muted, bg, 0);
        }
        put(cells, width, close_col, 0, '×', muted, bg, 0);
        zones.push(Zone { col: close_col.saturating_sub(1), end: cols, row: 0, action: PanelHit::Close });
    };

    // Non-QR wizard steps (Off, Checking, 1/3 Tailscale, 2/3 HTTPS / Serve).
    if !matches!(page.step, WizardStep::Ready) {
        let cols = 44u16.min(max_cols);
        let width = usize::from(cols);
        let room = width.saturating_sub(4);
        let rows = match page.step {
            WizardStep::Off => 8u16,
            WizardStep::Checking => 5u16,
            WizardStep::InstallTailscale => 8u16,
            WizardStep::ConnectTailscale => 9u16,
            WizardStep::NeedsOperator { .. } => 10u16,
            WizardStep::EnableServe { .. } => 11u16,
            WizardStep::ServeError { .. } => 8u16,
            WizardStep::Ready => unreachable!(),
        }
        .min(max_rows);
        let origin_col = grid_cols.saturating_sub(cols);
        let origin_row = 0;
        let mut cells = vec![Cell::blank(fg, bg); usize::from(cols) * usize::from(rows)];
        let mut zones = Vec::new();
        let mut buttons = Vec::new();
        let mut dividers = Vec::new();

        match page.step {
            WizardStep::Off => {
                paint_header(&mut cells, &mut zones, &mut buttons, cols, "Mobile Companion", None);
                paint(&mut cells, width, 2, 2, &fit("Access your CLIs from Android/iOS", room), fg, bg, 0);
                paint(&mut cells, width, 3, 2, &fit("with Push alerts over Tailscale.", room), muted, bg, 0);
                if rows > 6 {
                    let lim = cols.saturating_sub(1);
                    dividers.push(4);
                    push_btn(&mut cells, &mut zones, &mut buttons, cols, lim, 6, 2, " Start Setup ", accent, PanelButtonKind::Primary, PanelHit::RemoteStart);
                }
            }
            WizardStep::Checking => {
                paint_header(&mut cells, &mut zones, &mut buttons, cols, "Mobile Setup", None);
                paint(&mut cells, width, 2, 2, &fit("Checking Tailscale...", room), muted, bg, 0);
            }
            WizardStep::InstallTailscale => {
                paint_header(&mut cells, &mut zones, &mut buttons, cols, "Mobile Setup", Some("1/3"));
                paint(&mut cells, width, 2, 2, &fit("Install Tailscale", room), fg, bg, 0);
                paint(&mut cells, width, 3, 2, &fit("Private access without open ports.", room), muted, bg, 0);
                if rows > 6 {
                    let lim = cols.saturating_sub(1);
                    dividers.push(4);
                    let end = push_btn(&mut cells, &mut zones, &mut buttons, cols, lim, 6, 2, " Open tailscale.com ", accent, PanelButtonKind::Primary, PanelHit::RemoteOpenInstall);
                    push_btn(&mut cells, &mut zones, &mut buttons, cols, lim, 6, end + 1, " Check ", fg, PanelButtonKind::Secondary, PanelHit::RemoteRetryServe);
                }
            }
            WizardStep::ConnectTailscale => {
                paint_header(&mut cells, &mut zones, &mut buttons, cols, "Mobile Setup", Some("1/3"));
                paint(&mut cells, width, 2, 2, &fit("Connect Tailscale", room), fg, bg, 0);
                paint(&mut cells, width, 3, 2, &fit("Run: tailscale up", room), accent, bg, 0);
                paint(&mut cells, width, 4, 2, &fit("Sign in on desktop and phone.", room), muted, bg, 0);
                if rows > 7 {
                    let lim = cols.saturating_sub(1);
                    dividers.push(5);
                    push_btn(&mut cells, &mut zones, &mut buttons, cols, lim, 7, 2, " Check again ", accent, PanelButtonKind::Primary, PanelHit::RemoteRetryServe);
                }
            }
            WizardStep::NeedsOperator { command } => {
                paint_header(&mut cells, &mut zones, &mut buttons, cols, "Mobile Setup", Some("2/3"));
                paint(&mut cells, width, 2, 2, &fit("Allow Tailscale HTTPS", room), fg, bg, 0);
                paint(&mut cells, width, 3, 2, &fit(command, room), accent, bg, 0);
                if rows > 8 {
                    let lim = cols.saturating_sub(1);
                    dividers.push(4);
                    let mut ax = 2u16;
                    if crate::remote::tailscale::supports_pkexec() {
                        ax = push_btn(&mut cells, &mut zones, &mut buttons, cols, lim, 6, ax, " Authorize ", accent, PanelButtonKind::Primary, PanelHit::RemoteAuthorizeOperator) + 1;
                    }
                    let copy = if page.copied { " Copied ✓ " } else { " Copy cmd " };
                    let copy_fg = if page.copied { ok } else { fg };
                    ax = push_btn(&mut cells, &mut zones, &mut buttons, cols, lim, 6, ax, copy, copy_fg, PanelButtonKind::Secondary, PanelHit::RemoteCopyOperator) + 1;
                    push_btn(&mut cells, &mut zones, &mut buttons, cols, lim, 6, ax, " Check ", fg, PanelButtonKind::Secondary, PanelHit::RemoteRetryServe);
                    push_btn(&mut cells, &mut zones, &mut buttons, cols, lim, 8, 2, " Skip (HTTP, no Push) ", muted, PanelButtonKind::Subtle, PanelHit::RemoteSkipHttps);
                }
            }
            WizardStep::EnableServe { .. } => {
                paint_header(&mut cells, &mut zones, &mut buttons, cols, "Mobile Setup", Some("2/3"));
                paint(&mut cells, width, 2, 2, &fit("Enable Tailscale HTTPS", room), fg, bg, 0);
                paint(&mut cells, width, 3, 2, &fit("Required for PWA install & Push.", room), muted, bg, 0);
                let status_line = if page.polling_enable {
                    "Waiting for approval in browser..."
                } else {
                    "Approve once, then return here."
                };
                paint(&mut cells, width, 4, 2, &fit(status_line, room), muted, bg, 0);
                if rows > 9 {
                    let lim = cols.saturating_sub(1);
                    dividers.push(5);
                    let end = push_btn(&mut cells, &mut zones, &mut buttons, cols, lim, 7, 2, " Open Tailscale ", accent, PanelButtonKind::Primary, PanelHit::RemoteEnableServe);
                    push_btn(&mut cells, &mut zones, &mut buttons, cols, lim, 7, end + 1, " Check now ", fg, PanelButtonKind::Secondary, PanelHit::RemoteRetryServe);
                    push_btn(&mut cells, &mut zones, &mut buttons, cols, lim, 9, 2, " Skip (HTTP, no Push) ", muted, PanelButtonKind::Subtle, PanelHit::RemoteSkipHttps);
                }
            }
            WizardStep::ServeError { message } => {
                paint_header(&mut cells, &mut zones, &mut buttons, cols, "Mobile Setup", Some("2/3"));
                paint(&mut cells, width, 2, 2, &fit("Tailscale HTTPS issue", room), fg, bg, 0);
                paint(&mut cells, width, 3, 2, &fit(message, room), muted, bg, 0);
                if rows > 6 {
                    let lim = cols.saturating_sub(1);
                    dividers.push(4);
                    let end = push_btn(&mut cells, &mut zones, &mut buttons, cols, lim, 6, 2, " Retry ", accent, PanelButtonKind::Primary, PanelHit::RemoteRetryServe);
                    push_btn(&mut cells, &mut zones, &mut buttons, cols, lim, 6, end + 1, " Skip (HTTP) ", muted, PanelButtonKind::Secondary, PanelHit::RemoteSkipHttps);
                }
            }
            WizardStep::Ready => unreachable!(),
        }

        return Some(Panel {
            origin_col,
            origin_row,
            cols,
            rows,
            cells,
            keycaps: Vec::new(),
            buttons,
            dividers,
            status_dot: None,
            qr_rect: None,
            zones,
        });
    }

    // Step 3/3: Ready — fixed QR slot across Pair / Android / iOS so switching never resizes the popover.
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

    let dot_rgb = if is_https && page.mobile_peers_online > 0 {
        ok_rgb
    } else {
        warn_rgb
    };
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

    let vertical_rows = 11 + slot_h;
    let fits_vertical = slot_w + 6 <= max_cols && vertical_rows <= max_rows;
    let info_cols = 38u16;
    let fits_horizontal = !fits_vertical && info_cols + slot_w + 6 <= max_cols && slot_h + 2 <= max_rows;

    let mut buttons = Vec::new();
    let mut dividers = Vec::new();
    let mut zones = Vec::new();
    let status_dot;
    let qr_pos;
    let cols;
    let rows;
    let mut cells;

    if fits_vertical {
        cols = (slot_w + 8).max(46).min(max_cols);
        rows = vertical_rows;
        let width = usize::from(cols);
        let room = width.saturating_sub(6);
        cells = vec![Cell::blank(fg, bg); width * usize::from(rows)];

        paint_header(&mut cells, &mut zones, &mut buttons, cols, "Mobile Companion", Some("3/3"));
        status_dot = Some((2, 1, dot_rgb));
        paint(&mut cells, width, 1, 4, &fit(&status_text, room), if is_https { fg } else { warn_rgb.pack() }, bg, 0);
        paint(&mut cells, width, 2, 4, &fit(display_addr, room), muted, bg, 0);
        dividers.push(3);

        // Segmented QR mode tabs.
        let lim = cols.saturating_sub(1);
        let mut qx = 2u16;
        for (mode, label) in [
            (MobileQrMode::Pair, "  Pair  "),
            (MobileQrMode::AndroidStore, " Android "),
            (MobileQrMode::IosStore, "  iOS  "),
        ] {
            let active = page.qr_mode == mode;
            let end = push_btn(
                &mut cells,
                &mut zones,
                &mut buttons,
                cols,
                lim,
                4,
                qx,
                label,
                if active { fg } else { muted },
                if active { PanelButtonKind::Primary } else { PanelButtonKind::Subtle },
                PanelHit::RemoteQrMode(mode),
            );
            qx = end + 1;
        }

        // Centered QR inside fixed slot.
        qr_pos = if qr_w > 0 && qr_h > 0 {
            let qx = (cols.saturating_sub(qr_w)) / 2;
            let qy = 6 + (slot_h.saturating_sub(qr_h)) / 2;
            Some((qx, qy))
        } else {
            None
        };

        let hint_row = 7 + slot_h;
        let div_row = 8 + slot_h;
        let foot_row = 9 + slot_h;
        paint(&mut cells, width, hint_row, 2, &fit(hint_text, width.saturating_sub(4)), muted, bg, 0);
        dividers.push(div_row);

        let copy_fg = if page.copied { ok } else { fg };
        if !is_https {
            let copy_lbl = if page.copied { " Copied ✓ " } else { " Copy " };
            let end1 = push_btn(&mut cells, &mut zones, &mut buttons, cols, lim, foot_row, 2, copy_lbl, copy_fg, PanelButtonKind::Secondary, PanelHit::RemoteCopyUrl);
            let end2 = push_btn(&mut cells, &mut zones, &mut buttons, cols, lim, foot_row, end1 + 1, " Rotate ", fg, PanelButtonKind::Secondary, PanelHit::RemoteRotate);
            push_btn(&mut cells, &mut zones, &mut buttons, cols, lim, foot_row, end2 + 1, " Enable HTTPS ", accent, PanelButtonKind::Primary, PanelHit::RemoteRetryServe);
            push_btn(&mut cells, &mut zones, &mut buttons, cols, lim, foot_row, cols.saturating_sub(7), " Off ", muted, PanelButtonKind::Danger, PanelHit::RemoteStop);
        } else {
            let copy_lbl = if page.copied { " Copied ✓ " } else { " Copy URL " };
            let end1 = push_btn(&mut cells, &mut zones, &mut buttons, cols, lim, foot_row, 2, copy_lbl, copy_fg, PanelButtonKind::Secondary, PanelHit::RemoteCopyUrl);
            let end2 = push_btn(&mut cells, &mut zones, &mut buttons, cols, lim, foot_row, end1 + 1, " Rotate ", fg, PanelButtonKind::Secondary, PanelHit::RemoteRotate);
            if page.push_subscribers > 0 {
                push_btn(&mut cells, &mut zones, &mut buttons, cols, lim, foot_row, end2 + 1, " Test ", fg, PanelButtonKind::Secondary, PanelHit::RemoteTestPush);
            }
            push_btn(&mut cells, &mut zones, &mut buttons, cols, lim, foot_row, cols.saturating_sub(12), " Turn off ", muted, PanelButtonKind::Danger, PanelHit::RemoteStop);
        }
    } else if fits_horizontal {
        cols = (info_cols + slot_w + 6).min(max_cols);
        rows = (slot_h + 2).max(12).min(max_rows);
        let width = usize::from(cols);
        let room = usize::from(info_cols).saturating_sub(4);
        let info_lim = info_cols.saturating_sub(1);
        cells = vec![Cell::blank(fg, bg); width * usize::from(rows)];

        paint_header(&mut cells, &mut zones, &mut buttons, cols, "Mobile Companion", Some("3/3"));
        status_dot = Some((2, 2, dot_rgb));
        paint(&mut cells, width, 2, 4, &fit(&status_text, room.saturating_sub(2)), if is_https { fg } else { warn_rgb.pack() }, bg, 0);
        paint(&mut cells, width, 3, 4, &fit(display_addr, room.saturating_sub(2)), muted, bg, 0);

        // Segmented QR mode tabs inside the left column (stride = full panel `cols`).
        let mut qx = 2u16;
        for (mode, label) in [
            (MobileQrMode::Pair, " Pair "),
            (MobileQrMode::AndroidStore, " Android "),
            (MobileQrMode::IosStore, " iOS "),
        ] {
            let active = page.qr_mode == mode;
            let end = push_btn(
                &mut cells,
                &mut zones,
                &mut buttons,
                cols,
                info_lim,
                5,
                qx,
                label,
                if active { fg } else { muted },
                if active { PanelButtonKind::Primary } else { PanelButtonKind::Subtle },
                PanelHit::RemoteQrMode(mode),
            );
            qx = end + 1;
        }

        paint(&mut cells, width, 7, 2, &fit(hint_text, room), muted, bg, 0);

        let foot_row = rows.saturating_sub(2).max(9);
        let copy_lbl = if page.copied { " Copied " } else { " Copy " };
        let copy_fg = if page.copied { ok } else { fg };
        let mut ax = 2u16;
        ax = push_btn(&mut cells, &mut zones, &mut buttons, cols, info_lim, foot_row, ax, copy_lbl, copy_fg, PanelButtonKind::Secondary, PanelHit::RemoteCopyUrl) + 1;
        ax = push_btn(&mut cells, &mut zones, &mut buttons, cols, info_lim, foot_row, ax, " Rotate ", fg, PanelButtonKind::Secondary, PanelHit::RemoteRotate) + 1;
        if page.push_subscribers > 0 {
            ax = push_btn(&mut cells, &mut zones, &mut buttons, cols, info_lim, foot_row, ax, " Test ", fg, PanelButtonKind::Secondary, PanelHit::RemoteTestPush) + 1;
        } else if !is_https {
            ax = push_btn(&mut cells, &mut zones, &mut buttons, cols, info_lim, foot_row, ax, " HTTPS ", accent, PanelButtonKind::Primary, PanelHit::RemoteRetryServe) + 1;
        }
        push_btn(&mut cells, &mut zones, &mut buttons, cols, info_lim, foot_row, ax, " Off ", muted, PanelButtonKind::Danger, PanelHit::RemoteStop);

        qr_pos = if qr_w > 0 && qr_h > 0 {
            let slot_x = info_cols + 2;
            let qx = slot_x + (slot_w.saturating_sub(qr_w)) / 2;
            let qy = 1 + (rows.saturating_sub(2).saturating_sub(qr_h)) / 2;
            Some((qx, qy))
        } else {
            None
        };
    } else {
        cols = 40u16.min(max_cols);
        let lim = cols.saturating_sub(1);
        let too_big = qr_w > 0;
        rows = (10 + u16::from(too_big)).min(max_rows);
        let width = usize::from(cols);
        let room = width.saturating_sub(4);
        cells = vec![Cell::blank(fg, bg); width * usize::from(rows)];

        paint_header(&mut cells, &mut zones, &mut buttons, cols, "Mobile Companion", Some("3/3"));
        status_dot = Some((2, 1, dot_rgb));
        paint(&mut cells, width, 1, 4, &fit(&status_text, room.saturating_sub(2)), if is_https { fg } else { warn_rgb.pack() }, bg, 0);
        paint(&mut cells, width, 2, 4, &fit(display_addr, room.saturating_sub(2)), muted, bg, 0);
        dividers.push(3);
        paint(&mut cells, width, 5, 2, &fit(hint_text, room), muted, bg, 0);
        if too_big && rows > 6 {
            paint(&mut cells, width, 6, 2, &fit("Enlarge window to display QR", room), muted, bg, 0);
        }
        if rows > 8 {
            dividers.push(rows - 3);
            let copy_lbl = if page.copied { " Copied " } else { " Copy " };
            let end1 = push_btn(&mut cells, &mut zones, &mut buttons, cols, lim, rows - 2, 2, copy_lbl, if page.copied { ok } else { fg }, PanelButtonKind::Secondary, PanelHit::RemoteCopyUrl);
            push_btn(&mut cells, &mut zones, &mut buttons, cols, lim, rows - 2, end1 + 1, " Rotate ", fg, PanelButtonKind::Secondary, PanelHit::RemoteRotate);
            push_btn(&mut cells, &mut zones, &mut buttons, cols, lim, rows - 2, cols.saturating_sub(7), " Off ", muted, PanelButtonKind::Danger, PanelHit::RemoteStop);
        }
        qr_pos = None;
    }

    let origin_col = grid_cols.saturating_sub(cols);
    let origin_row = 0;
    let width = usize::from(cols);
    let mut qr_rect = None;
    if let (Some((qw, qh, chars)), Some((qr_col, qr_row))) = (page.qr, qr_pos) {
        let qr_fg = color::Rgb::new(0x00, 0x00, 0x00).pack();
        let qr_bg = color::Rgb::new(0xFF, 0xFF, 0xFF).pack();
        for r in 0..qh {
            for c in 0..qw {
                let ch = chars[usize::from(r) * usize::from(qw) + usize::from(c)];
                put(&mut cells, width, qr_col + c, qr_row + r, ch, qr_fg, qr_bg, 0);
            }
        }
        qr_rect = Some((qr_col, qr_row, qw, qh));
    }

    Some(Panel {
        origin_col,
        origin_row,
        cols,
        rows,
        cells,
        keycaps: Vec::new(),
        buttons,
        dividers,
        status_dot,
        qr_rect,
        zones,
    })
}

/// How far the shortcut list can scroll for a grid of `grid_rows`.
pub fn keys_scroll_max(grid_rows: u16) -> u16 {
    let (_, visible, _) = keys_body(grid_rows.saturating_sub(1));
    (KEYS.len() as u16).saturating_sub(visible)
}

fn keys_body(rows: u16) -> (u16, u16, bool) {
    let count = KEYS.len() as u16;
    let room = rows.saturating_sub(1);
    if room == 0 {
        return (1, 0, false);
    }
    if count <= room {
        (1, count, false)
    } else {
        (1, room.saturating_sub(1).max(1), true)
    }
}

fn render_keys(grid_cols: u16, grid_rows: u16, theme: Theme, scroll: u16) -> Option<Panel> {
    let title_width = KEYS.iter().map(|(_, action)| action.chars().count()).max().unwrap_or(0) as u16;
    let chord_width = KEYS.iter().map(|(shortcut, _)| chord_span(shortcut)).max().unwrap_or(0);
    // Title on the left, every shortcut starting on the same column.
    let shortcut_col = 1 + title_width + 2;
    let need = shortcut_col + chord_width + 1;
    let cols = need.min(grid_cols.saturating_sub(1)).max(0);
    let rows = grid_rows.saturating_sub(1);
    if cols < 20 || rows < 4 || grid_cols < 21 {
        return None;
    }
    let (list_row, visible, footer) = keys_body(rows);
    let max_scroll = (KEYS.len() as u16).saturating_sub(visible);
    let scroll = scroll.min(max_scroll);
    let origin_col = grid_cols.saturating_sub(cols);
    let origin_row = grid_rows.saturating_sub(rows);
    let mut cells = vec![Cell::blank(theme.fg.pack(), theme.panel.pack()); usize::from(cols) * usize::from(rows)];
    let mut zones = Vec::new();
    let mut keycaps = Vec::new();
    let width = usize::from(cols);
    let bg = theme.panel.pack();

    paint(&mut cells, width, 0, 1, "[<]", theme.accent.pack(), bg, 0);
    paint(&mut cells, width, 0, 5, "Keys", theme.fg.pack(), bg, 0);
    zones.push(Zone { col: 0, end: 8, row: 0, action: PanelHit::KeysBack });
    let close_col = cols - 2;
    put(&mut cells, width, close_col, 0, '×', theme.muted.pack(), bg, 0);
    zones.push(Zone { col: close_col, end: cols, row: 0, action: PanelHit::Close });

    for slot in 0..visible {
        let index = usize::from(scroll) + usize::from(slot);
        let Some((shortcut, action)) = KEYS.get(index) else { break };
        let row = list_row + slot;
        let title_room = usize::from(shortcut_col.saturating_sub(2));
        paint(&mut cells, width, row, 1, &fit(action, title_room), theme.fg.pack(), bg, 0);
        paint_shortcut(&mut cells, &mut keycaps, width, cols, row, shortcut_col, shortcut, theme.accent.pack(), bg);
    }

    if footer {
        let row = rows - 1;
        let up = scroll > 0;
        let down = scroll < max_scroll;
        let up_fg = if up { theme.accent.pack() } else { theme.muted.pack() };
        let down_fg = if down { theme.accent.pack() } else { theme.muted.pack() };
        paint(&mut cells, width, row, 1, "[↑]", up_fg, bg, 0);
        paint(&mut cells, width, row, cols - 4, "[↓]", down_fg, bg, 0);
        if up {
            zones.push(Zone { col: 0, end: 5, row, action: PanelHit::KeysScroll(-(visible as i16)) });
        }
        if down {
            zones.push(Zone { col: cols - 5, end: cols, row, action: PanelHit::KeysScroll(visible as i16) });
        }
    }

    Some(Panel {
        origin_col,
        origin_row,
        cols,
        rows,
        cells,
        keycaps,
        buttons: Vec::new(),
        dividers: Vec::new(),
        status_dot: None,
        qr_rect: None,
        zones,
    })
}

/// Columns a chord occupies, including a blank cell of padding on either side of each key.
fn chord_span(shortcut: &str) -> u16 {
    let mut width = 0u16;
    for (index, token) in shortcut.split('+').enumerate() {
        if index > 0 {
            width = width.saturating_add(1);
        }
        width = width.saturating_add(token.chars().count() as u16 + 2);
    }
    width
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

fn paint_info(cells: &mut [Cell], zones: &mut Vec<Zone>, width: usize, cols: u16, row: u16, theme: Theme) {
    let col = cols.saturating_sub(4);
    put(cells, width, col, row, 'i', theme.accent.pack(), theme.panel.pack(), 0);
    zones.push(Zone { col: col.saturating_sub(1), end: col + 1, row, action: PanelHit::Keys });
}

fn paint_knob(
    cells: &mut [Cell],
    zones: &mut Vec<Zone>,
    width: usize,
    cols: u16,
    row: u16,
    label: &str,
    value: &str,
    down: PanelHit,
    up: PanelHit,
    theme: Theme,
) {
    let bg = theme.panel.pack();
    paint(cells, width, row, 1, "[-]", theme.accent.pack(), bg, 0);
    paint(cells, width, row, cols - 4, "[+]", theme.accent.pack(), bg, 0);
    let value_col = cols.saturating_sub(5 + value.chars().count() as u16);
    paint(cells, width, row, value_col, value, theme.fg.pack(), bg, 0);
    let room = usize::from(value_col.saturating_sub(6));
    paint(cells, width, row, 5, &fit(label, room), theme.fg.pack(), bg, 0);
    zones.push(Zone { col: 0, end: 5, row, action: down });
    zones.push(Zone { col: cols.saturating_sub(5), end: cols, row, action: up });
}

pub fn config_dir() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .unwrap_or_else(|| PathBuf::from(".config"));
    base.join("rustty")
}

fn config_path() -> PathBuf {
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

    #[test]
    fn style_row_and_size_buttons_are_hits() {
        let theme = color::theme(0);
        let panel = render_panel(
            80,
            24,
            theme,
            "JetBrains Mono",
            15.0,
            0,
            false,
            true,
            RestoreMode::Crash,
            TabIconsMode::Agents,
            false,
            None,
            None,
            None,
        )
        .expect("panel");
        assert_eq!(panel.hit(panel.origin_col + 1, panel.origin_row + 4), Some(PanelHit::Smaller));
        assert_eq!(panel.hit(panel.origin_col + panel.cols - 2, panel.origin_row + 4), Some(PanelHit::Larger));
        assert_eq!(panel.hit(panel.origin_col + 4, panel.origin_row + 4), Some(PanelHit::Smaller));
        assert_eq!(panel.hit(panel.origin_col + panel.cols - 5, panel.origin_row + 4), Some(PanelHit::Larger));
        let size_row = &panel.cells[usize::from(panel.cols) * 4..usize::from(panel.cols) * 5];
        let size_text: String = size_row.iter().filter_map(|cell| char::from_u32(cell.cp)).collect();
        assert!(size_text.contains("Size: 15 px"), "{size_text}");
        assert_eq!(panel.hit(panel.origin_col + 2, panel.origin_row + STYLE_LIST), Some(PanelHit::Style(0)));
        assert_eq!(panel.hit(panel.origin_col + 2, panel.origin_row + GLASS_ROW), Some(PanelHit::Glass));
        assert_eq!(panel.hit(panel.origin_col + 2, panel.origin_row + LIMITS_ROW), Some(PanelHit::Limits));
        assert_eq!(panel.hit(panel.origin_col + 2, panel.origin_row + RESTORE_ROW), Some(PanelHit::Restore));
        assert_eq!(panel.hit(panel.origin_col + 2, panel.origin_row + TAB_ICONS_ROW), Some(PanelHit::TabIcons));
        assert_eq!(panel.hit(panel.origin_col + 2, panel.origin_row + REMOTE_ROW), Some(PanelHit::Remote));
        let glass_row = &panel.cells[usize::from(panel.cols) * 6..usize::from(panel.cols) * 7];
        let glass_text: String = glass_row.iter().filter_map(|cell| char::from_u32(cell.cp)).collect();
        assert!(glass_text.contains("Glass mode") && glass_text.contains("[off]"), "{glass_text}");
        assert_eq!(panel.hit(panel.origin_col + panel.cols - 1, panel.origin_row), Some(PanelHit::Close));
        assert_eq!(panel.hit(panel.origin_col + panel.cols - 4, panel.origin_row), Some(PanelHit::Keys));
        assert!(panel.contains(panel.origin_col, panel.origin_row));
        assert!(!panel.contains(0, panel.origin_row) || panel.origin_col == 0);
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
            limits: true,
            restore: RestoreMode::default(),
            tab_icons: TabIconsMode::default(),
            remote: false,
            remote_port: crate::remote::DEFAULT_PORT,
            limits_cmd: None,
            glass_tune: GlassTune::default(),
        };
        assert_eq!(ui.tab_icons, TabIconsMode::Agents);
        ui.apply_text("tab_icons=robots\n");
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
    fn look_row_opens_the_glass_controls_for_the_style_on_screen() {
        let theme = color::theme(0);
        let off = render_panel(80, 24, theme, "JetBrains Mono", 15.0, 0, false, true, RestoreMode::Crash, TabIconsMode::Agents, false, None, None, None).expect("panel");
        assert_eq!(off.hit(off.origin_col + 2, off.origin_row + GLASS_ROW + 1), None);
        let on = render_panel(80, 24, theme, "JetBrains Mono", 15.0, 0, true, true, RestoreMode::Crash, TabIconsMode::Robots, true, None, None, None).expect("panel");
        assert_eq!(on.hit(on.origin_col + 2, on.origin_row + GLASS_ROW + 1), Some(PanelHit::GlassLook));
        assert_eq!(on.hit(on.origin_col + 2, on.origin_row + REMOTE_ROW + 1), Some(PanelHit::RemotePage));

        let page = GlassPage { tune: GlassTune::default(), light: false, scroll: 0 };
        let glass = render_panel(80, 24, theme, "JetBrains Mono", 15.0, 0, true, true, RestoreMode::Crash, TabIconsMode::Agents, false, Some(page), None, None).expect("glass");
        assert_eq!(glass.hit(glass.origin_col + 1, glass.origin_row), Some(PanelHit::GlassBack));
        assert_eq!(
            glass.hit(glass.origin_col + 1, glass.origin_row + 2),
            Some(PanelHit::GlassReset)
        );
        let restore = &glass.cells[usize::from(glass.cols) * 2..usize::from(glass.cols) * 3];
        let restore_text: String = restore.iter().filter_map(|cell| char::from_u32(cell.cp)).collect();
        assert!(restore_text.contains("Restore default"), "{restore_text}");
        assert_eq!(
            glass.hit(glass.origin_col + 1, glass.origin_row + 3),
            Some(PanelHit::GlassNudge(GlassControl::Opacity, -1))
        );
        assert_eq!(
            glass.hit(glass.origin_col + glass.cols - 2, glass.origin_row + 3),
            Some(PanelHit::GlassNudge(GlassControl::Opacity, 1))
        );
        let row = &glass.cells[usize::from(glass.cols) * 3..usize::from(glass.cols) * 4];
        let text: String = row.iter().filter_map(|cell| char::from_u32(cell.cp)).collect();
        assert!(text.contains("Tint") && text.contains("0.78"), "{text}");
        assert_eq!(
            glass.hit(glass.origin_col + glass.cols - 2, glass.origin_row + glass.rows - 1),
            Some(PanelHit::GlassScroll(i16::try_from(glass_body(glass.rows).1).unwrap()))
        );

        let mut tune = GlassTune::default();
        tune.nudge(GlassControl::Opacity, 1, false);
        tune.nudge(GlassControl::BodyTop, 1, false);
        tune.nudge(GlassControl::BodyTop, -1, true);
        let keys = render_panel(80, 24, theme, "JetBrains Mono", 15.0, 0, false, true, RestoreMode::Crash, TabIconsMode::Agents, false, None, Some(0), None).expect("keys");
        assert_eq!(keys.hit(keys.origin_col + 1, keys.origin_row), Some(PanelHit::KeysBack));
        use crate::remote::{MobileQrMode, WizardStep};
        let qr = crate::remote::qr::render_qr_halfblocks("https://host.ts.net:8443/#t=abc1234567890123456789").unwrap();

        // Step 0: Off
        let step0 = render_panel(
            80, 24, theme, "JetBrains Mono", 15.0, 0, false, true, RestoreMode::Crash, TabIconsMode::Agents, false, None, None,
            Some(MobilePage {
                step: &WizardStep::Off,
                show_back: false,
                polling_enable: false,
                qr_mode: MobileQrMode::Pair,
                mobile_peers_total: 0,
                mobile_peers_online: 0,
                mode_label: "Local only",
                base_url: "http://127.0.0.1:7681",
                push_subscribers: 0,
                copied: false,
                qr: None,
                qr_slot: (0, 0),
            }),
        )
        .expect("step0");
        assert_eq!(step0.origin_row, 0, "anchors directly under the top bar");
        assert_eq!(step0.hit(step0.origin_col + 3, step0.origin_row + 6), Some(PanelHit::RemoteStart));

        // Step 1/3: ConnectTailscale
        let step1 = render_panel(
            80, 24, theme, "JetBrains Mono", 15.0, 0, false, true, RestoreMode::Crash, TabIconsMode::Agents, true, None, None,
            Some(MobilePage {
                step: &WizardStep::ConnectTailscale,
                show_back: true,
                polling_enable: false,
                qr_mode: MobileQrMode::Pair,
                mobile_peers_total: 0,
                mobile_peers_online: 0,
                mode_label: "Local only",
                base_url: "http://127.0.0.1:7681",
                push_subscribers: 0,
                copied: false,
                qr: None,
                qr_slot: (0, 0),
            }),
        )
        .expect("step1");
        assert_eq!(step1.hit(step1.origin_col + 3, step1.origin_row + 7), Some(PanelHit::RemoteRetryServe));
        assert!(step1.qr_rect.is_none());

        // Step 2/3: NeedsOperator
        let step_op = render_panel(
            80, 24, theme, "JetBrains Mono", 15.0, 0, false, true, RestoreMode::Crash, TabIconsMode::Agents, true, None, None,
            Some(MobilePage {
                step: &WizardStep::NeedsOperator { command: "sudo tailscale set --operator=$USER".into() },
                show_back: false,
                polling_enable: false,
                qr_mode: MobileQrMode::Pair,
                mobile_peers_total: 1,
                mobile_peers_online: 1,
                mode_label: "HTTP fallback (no Push)",
                base_url: "http://100.116.138.93:7681",
                push_subscribers: 0,
                copied: false,
                qr: None,
                qr_slot: (0, 0),
            }),
        )
        .expect("step_op");
        if crate::remote::tailscale::supports_pkexec() {
            assert_eq!(step_op.hit(step_op.origin_col + 3, step_op.origin_row + 6), Some(PanelHit::RemoteAuthorizeOperator));
            assert_eq!(step_op.hit(step_op.origin_col + 15, step_op.origin_row + 6), Some(PanelHit::RemoteCopyOperator));
        } else {
            assert_eq!(step_op.hit(step_op.origin_col + 3, step_op.origin_row + 6), Some(PanelHit::RemoteCopyOperator));
        }
        assert_eq!(step_op.hit(step_op.origin_col + 3, step_op.origin_row + 8), Some(PanelHit::RemoteSkipHttps));

        // Step 2/3: EnableServe
        let step2 = render_panel(
            80, 24, theme, "JetBrains Mono", 15.0, 0, false, true, RestoreMode::Crash, TabIconsMode::Agents, true, None, None,
            Some(MobilePage {
                step: &WizardStep::EnableServe { url: "https://login.tailscale.com/f/serve?node=abc".into() },
                show_back: true,
                polling_enable: true,
                qr_mode: MobileQrMode::Pair,
                mobile_peers_total: 1,
                mobile_peers_online: 0,
                mode_label: "HTTP fallback (no Push)",
                base_url: "http://100.116.138.93:7681",
                push_subscribers: 0,
                copied: false,
                qr: None,
                qr_slot: (0, 0),
            }),
        )
        .expect("step2");
        assert_eq!(step2.hit(step2.origin_col + 3, step2.origin_row + 7), Some(PanelHit::RemoteEnableServe));
        assert_eq!(step2.hit(step2.origin_col + 3, step2.origin_row + 9), Some(PanelHit::RemoteSkipHttps));
        assert!(step2.qr_rect.is_none());

        // Step 3/3: Ready (vertical layout on tall window) with fixed QR slot across Pair/Android/iOS.
        let slot = (qr.0.max(37), qr.1.max(20));
        let mobile = render_panel(
            80,
            40,
            theme,
            "JetBrains Mono",
            15.0,
            0,
            false,
            true,
            RestoreMode::Crash,
            TabIconsMode::Agents,
            true,
            None,
            None,
            Some(MobilePage {
                step: &WizardStep::Ready,
                show_back: true,
                polling_enable: false,
                qr_mode: MobileQrMode::Pair,
                mobile_peers_total: 1,
                mobile_peers_online: 0,
                mode_label: "Tailscale HTTPS",
                base_url: "https://host.ts.net:8443",
                push_subscribers: 1,
                copied: false,
                qr: Some((qr.0, qr.1, &qr.2)),
                qr_slot: slot,
            }),
        )
        .expect("mobile");
        assert_eq!(mobile.origin_row, 0);
        assert_eq!(mobile.hit(mobile.origin_col + 2, mobile.origin_row), Some(PanelHit::RemoteBack));
        assert_eq!(mobile.hit(mobile.origin_col + 3, mobile.origin_row + 4), Some(PanelHit::RemoteQrMode(MobileQrMode::Pair)));
        assert_eq!(mobile.hit(mobile.origin_col + 12, mobile.origin_row + 4), Some(PanelHit::RemoteQrMode(MobileQrMode::AndroidStore)));
        assert_eq!(mobile.hit(mobile.origin_col + 22, mobile.origin_row + 4), Some(PanelHit::RemoteQrMode(MobileQrMode::IosStore)));
        let foot = 9 + slot.1;
        assert_eq!(mobile.hit(mobile.origin_col + 3, mobile.origin_row + foot), Some(PanelHit::RemoteCopyUrl));
        assert!(mobile.qr_rect.is_some());
        assert!(!mobile.buttons.is_empty());
        assert!(!mobile.dividers.is_empty());
        assert!(mobile.status_dot.is_some());

        // Switching to iOS with a slightly smaller QR keeps the exact same outer panel size.
        let mobile_ios = render_panel(
            80,
            40,
            theme,
            "JetBrains Mono",
            15.0,
            0,
            false,
            true,
            RestoreMode::Crash,
            TabIconsMode::Agents,
            true,
            None,
            None,
            Some(MobilePage {
                step: &WizardStep::Ready,
                show_back: true,
                polling_enable: false,
                qr_mode: MobileQrMode::IosStore,
                mobile_peers_total: 1,
                mobile_peers_online: 1,
                mode_label: "Tailscale HTTPS",
                base_url: "https://host.ts.net:8443",
                push_subscribers: 1,
                copied: false,
                qr: Some((qr.0.saturating_sub(4), qr.1.saturating_sub(2), &qr.2)),
                qr_slot: slot,
            }),
        )
        .expect("mobile_ios");
        assert_eq!((mobile.cols, mobile.rows), (mobile_ios.cols, mobile_ios.rows), "fixed QR slot prevents resize flicker");

        // Step 3/3: Short window (24 rows) switches to horizontal side-by-side layout and still renders QR.
        let mobile_short = render_panel(
            90,
            24,
            theme,
            "JetBrains Mono",
            15.0,
            0,
            false,
            true,
            RestoreMode::Crash,
            TabIconsMode::Agents,
            true,
            None,
            None,
            Some(MobilePage {
                step: &WizardStep::Ready,
                show_back: false,
                polling_enable: false,
                qr_mode: MobileQrMode::AndroidStore,
                mobile_peers_total: 1,
                mobile_peers_online: 0,
                mode_label: "HTTP fallback (no Push)",
                base_url: "http://100.116.138.93:7681",
                push_subscribers: 0,
                copied: false,
                qr: Some((qr.0, qr.1, &qr.2)),
                qr_slot: (qr.0, qr.1),
            }),
        )
        .expect("mobile_short");
        assert!(mobile_short.qr_rect.is_some(), "QR should fit side-by-side on 90x24");
        let row_str = |panel: &Panel, row: u16| -> String {
            let start = usize::from(row) * usize::from(panel.cols);
            panel.cells[start..start + usize::from(panel.cols)]
                .iter()
                .filter_map(|c| char::from_u32(c.cp))
                .collect()
        };
        let short_tabs = row_str(&mobile_short, 5);
        assert!(short_tabs.contains("Pair") && short_tabs.contains("Android") && short_tabs.contains("iOS"), "row 5 tabs missing: {short_tabs:?}");
        assert!(!row_str(&mobile_short, 2).contains("Pair"), "button label leaked onto row 2");
        let short_foot = row_str(&mobile_short, mobile_short.rows.saturating_sub(2).max(9));
        assert!(short_foot.contains("Copy"), "footer row missing Copy: {short_foot:?}");
        let key_row = &keys.cells[usize::from(keys.cols)..usize::from(keys.cols) * 2];
        let key_text: String = key_row.iter().filter_map(|cell| char::from_u32(cell.cp)).collect();
        let title_at = key_text.find("new tab").expect("title");
        let chord_at = key_text.find("Ctrl").expect("chord");
        assert!(title_at < chord_at, "{key_text}");
        assert!(!key_text.contains("Ctrl+Shift"), "{key_text}");
        let caps: Vec<_> = keys.keycaps.iter().copied().filter(|(_, _, row)| *row == 1).collect();
        assert_eq!(caps, vec![(19, 25, 1), (26, 33, 1), (34, 37, 1)], "{caps:?}");
        let copy = keys.keycaps.iter().find(|(_, _, row)| *row == 14).expect("copy");
        assert_eq!(copy.0, 19, "every shortcut starts on the same column");
        assert!((tune.opacity - 0.79).abs() < 1e-4);
        assert!((tune.body_top.dark - 0.045).abs() < 1e-4);
        assert!((tune.body_top.light - 0.21).abs() < 1e-4);
    }
}
