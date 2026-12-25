//! Right-click "Open with…" context menu for clickable file paths, folders, and URLs.
//!
//! Discovers installed XDG applications for the target's MIME type (via `gio mime` with a
//! `.desktop` fallback), launches the chosen app natively (`gio launch` or `Exec=`), and
//! updates per-type defaults (`xdg-mime default` / `gio mime`).

use std::collections::HashSet;
#[cfg(target_os = "linux")]
use std::collections::HashMap;
#[cfg(target_os = "linux")]
use std::ffi::OsStr;
#[cfg(target_os = "linux")]
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use unicode_width::UnicodeWidthChar;

use crate::cell::{BOLD, Cell, DIM, SPACER, WIDE};
use crate::color::Theme;

const MAX_APPS: usize = 9;
const MIN_COLS: u16 = 30;
const MAX_COLS: u16 = 46;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppEntry {
    pub desktop_id: String,
    pub desktop_path: PathBuf,
    pub name: String,
    pub exec: String,
    pub is_default: bool,
    pub dbus_activatable: bool,
}

#[derive(Clone, Debug)]
pub struct OpenWithState {
    pub target: String,
    pub is_url: bool,
    pub mime: String,
    pub apps: Vec<AppEntry>,
    pub set_default: bool,
    /// Anchor position in physical window pixels where the user right-clicked.
    pub anchor_px: (f32, f32),
    /// Currently hovered or keyboard-highlighted item index across `items()`.
    pub selected: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuAction {
    /// Open with `apps[index]` (and persist as default if `set_default` is checked).
    OpenApp(usize),
    /// Open using the desktop's default handler (`xdg-open`) when no app list was found.
    OpenDefault,
    /// Toggle whether picking an app also updates the per-MIME default.
    ToggleDefault,
    /// Open the folder containing the target file (revealing the file when supported).
    OpenContainingFolder,
    /// Copy the resolved path or URL to the clipboard.
    CopyTarget,
}

#[derive(Clone, Debug)]
pub struct ContextMenu {
    pub cols: u16,
    pub rows: u16,
    pub cells: Vec<Cell>,
    /// Row indices (in local menu cell coordinates) for each interactive entry.
    pub row_actions: Vec<(u16, MenuAction)>,
    /// Local row index of the highlighted row, if any.
    pub highlight_row: Option<u16>,
}

impl OpenWithState {
    /// Resolves MIME type and installed handlers for a validated file path or HTTP(S) URL.
    pub fn discover(target: String, anchor_px: (f32, f32)) -> Self {
        let is_url = target.starts_with("https://") || target.starts_with("http://");
        let mime = detect_mime(&target);
        let apps = discover_apps(&mime);
        let selected = if !apps.is_empty() { Some(0) } else { Some(0) };
        Self {
            target,
            is_url,
            mime,
            apps,
            set_default: false,
            anchor_px,
            selected,
        }
    }

    /// Returns the parent directory when `target` is a local file (not a URL or directory).
    pub fn containing_folder(&self) -> Option<PathBuf> {
        if self.is_url || self.mime == "inode/directory" {
            return None;
        }
        let path = Path::new(&self.target);
        if path.is_dir() {
            return None;
        }
        path.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
    }

    pub fn action_count(&self) -> usize {
        let app_rows = self.apps.len().max(1);
        let default_toggle = usize::from(!self.apps.is_empty());
        let open_folder = usize::from(self.containing_folder().is_some());
        app_rows + default_toggle + open_folder + 1 // + CopyTarget
    }

    pub fn action_at(&self, index: usize) -> Option<MenuAction> {
        let has_folder = self.containing_folder().is_some();
        let app_rows = self.apps.len();
        if app_rows > 0 {
            if index < app_rows {
                return Some(MenuAction::OpenApp(index));
            }
            let mut cursor = app_rows;
            if index == cursor {
                return Some(MenuAction::ToggleDefault);
            }
            cursor += 1;
            if has_folder {
                if index == cursor {
                    return Some(MenuAction::OpenContainingFolder);
                }
                cursor += 1;
            }
            if index == cursor {
                return Some(MenuAction::CopyTarget);
            }
            None
        } else {
            let mut cursor = 0;
            if index == cursor {
                return Some(MenuAction::OpenDefault);
            }
            cursor += 1;
            if has_folder {
                if index == cursor {
                    return Some(MenuAction::OpenContainingFolder);
                }
                cursor += 1;
            }
            if index == cursor {
                return Some(MenuAction::CopyTarget);
            }
            None
        }
    }

    pub fn step_selection(&mut self, delta: isize) {
        let count = self.action_count();
        if count == 0 {
            self.selected = None;
            return;
        }
        let next = match self.selected {
            Some(cur) => (cur as isize + delta).rem_euclid(count as isize) as usize,
            None if delta >= 0 => 0,
            None => count - 1,
        };
        self.selected = Some(next);
    }

    /// Marks `desktop_id` as the current default inside the open menu state.
    pub fn mark_default(&mut self, desktop_id: &str) {
        for app in &mut self.apps {
            app.is_default = app.desktop_id == desktop_id;
        }
    }
}

impl ContextMenu {
    pub fn render(state: &OpenWithState, theme: Theme, max_cols: u16) -> Self {
        let header_name = display_target(&state.target, state.is_url);
        let header_line = format!("Open with…  {header_name}");
        let mime_line = state.mime.clone();
        let default_line = if state.set_default {
            format!("[✓] Always use for {}", state.mime)
        } else {
            format!("[ ] Always use for {}", state.mime)
        };
        let has_folder = state.containing_folder().is_some();
        let folder_line = "Open containing folder";
        let copy_line = if state.is_url { "Copy link" } else { "Copy path" };

        let mut longest = text_width(&header_line)
            .max(text_width(&mime_line))
            .max(text_width(&default_line))
            .max(if has_folder { text_width(folder_line) } else { 0 })
            .max(text_width(copy_line))
            + 4;
        for app in &state.apps {
            let suffix = if app.is_default { "  default" } else { "" };
            longest = longest.max(text_width(&app.name) + text_width(suffix) + 5);
        }
        let cols = (longest as u16).clamp(MIN_COLS, max_cols.clamp(MIN_COLS, MAX_COLS));
        let inner = usize::from(cols.saturating_sub(2));

        let mut rows_spec: Vec<RowKind> = Vec::new();
        rows_spec.push(RowKind::Header(header_line));
        rows_spec.push(RowKind::Caption(mime_line));
        rows_spec.push(RowKind::Divider);

        let mut row_actions = Vec::new();
        if state.apps.is_empty() {
            let row = rows_spec.len() as u16;
            row_actions.push((row, MenuAction::OpenDefault));
            rows_spec.push(RowKind::Action {
                index: 0,
                prefix: "▸ ",
                label: "Open with system default".to_string(),
                tag: None,
                accent_prefix: true,
            });
        } else {
            for (idx, app) in state.apps.iter().enumerate() {
                let row = rows_spec.len() as u16;
                row_actions.push((row, MenuAction::OpenApp(idx)));
                rows_spec.push(RowKind::Action {
                    index: idx,
                    prefix: if app.is_default { "★ " } else { "  " },
                    label: app.name.clone(),
                    tag: app.is_default.then_some("default"),
                    accent_prefix: app.is_default,
                });
            }
        }

        rows_spec.push(RowKind::Divider);

        let mut next_idx = state.apps.len().max(1);
        if !state.apps.is_empty() {
            let row = rows_spec.len() as u16;
            row_actions.push((row, MenuAction::ToggleDefault));
            rows_spec.push(RowKind::Toggle {
                index: next_idx,
                checked: state.set_default,
                label: format!("Always use for {}", state.mime),
            });
            next_idx += 1;
        }
        if has_folder {
            let row = rows_spec.len() as u16;
            row_actions.push((row, MenuAction::OpenContainingFolder));
            rows_spec.push(RowKind::Action {
                index: next_idx,
                prefix: "  ",
                label: folder_line.to_string(),
                tag: None,
                accent_prefix: false,
            });
            next_idx += 1;
        }
        let copy_row = rows_spec.len() as u16;
        row_actions.push((copy_row, MenuAction::CopyTarget));
        rows_spec.push(RowKind::Action {
            index: next_idx,
            prefix: "  ",
            label: copy_line.to_string(),
            tag: None,
            accent_prefix: false,
        });

        let rows = rows_spec.len() as u16;
        let bg = theme.bg.pack();
        let fg = theme.fg.pack();
        let muted = theme.muted.pack();
        let accent = theme.accent.pack();
        let mut cells = vec![Cell::blank(fg, bg); usize::from(cols) * usize::from(rows)];
        let mut highlight_row = None;

        for (r, spec) in rows_spec.into_iter().enumerate() {
            let row_slice = &mut cells[r * usize::from(cols)..(r + 1) * usize::from(cols)];
            match spec {
                RowKind::Header(text) => {
                    let text = fit_ellipsis(&text, inner);
                    paint_at(row_slice, 1, &text, fg, bg, BOLD);
                }
                RowKind::Caption(text) => {
                    let text = fit_ellipsis(&text, inner);
                    paint_at(row_slice, 1, &text, muted, bg, DIM);
                }
                RowKind::Divider => {
                    for cell in &mut row_slice[1..usize::from(cols).saturating_sub(1)] {
                        *cell = Cell { cp: u32::from('─'), fg: muted, bg, flags: DIM };
                    }
                }
                RowKind::Action { index, prefix, label, tag, accent_prefix } => {
                    let is_sel = state.selected == Some(index);
                    if is_sel {
                        highlight_row = Some(r as u16);
                    }
                    let prefix_col = if accent_prefix { accent } else { muted };
                    paint_at(row_slice, 1, prefix, prefix_col, bg, if accent_prefix { BOLD } else { 0 });
                    let prefix_w = text_width(prefix);
                    let tag_w = tag.map(|t| text_width(t) + 2).unwrap_or(0);
                    let label_room = inner.saturating_sub(prefix_w + tag_w);
                    let fitted = fit_ellipsis(&label, label_room);
                    paint_at(
                        row_slice,
                        1 + prefix_w,
                        &fitted,
                        fg,
                        bg,
                        if is_sel { BOLD } else { 0 },
                    );
                    if let Some(tag) = tag {
                        let tag_col = usize::from(cols).saturating_sub(1 + text_width(tag));
                        paint_at(row_slice, tag_col, tag, accent, bg, DIM);
                    }
                }
                RowKind::Toggle { index, checked, label } => {
                    let is_sel = state.selected == Some(index);
                    if is_sel {
                        highlight_row = Some(r as u16);
                    }
                    let box_str = if checked { "[✓] " } else { "[ ] " };
                    let box_fg = if checked { accent } else { muted };
                    paint_at(row_slice, 1, box_str, box_fg, bg, if checked { BOLD } else { 0 });
                    let room = inner.saturating_sub(4);
                    let fitted = fit_ellipsis(&label, room);
                    paint_at(
                        row_slice,
                        5,
                        &fitted,
                        if checked || is_sel { fg } else { muted },
                        bg,
                        if is_sel { BOLD } else { 0 },
                    );
                }
            }
        }

        Self { cols, rows, cells, row_actions, highlight_row }
    }

    /// Maps a local menu row (0..rows) to `(action_index, MenuAction)` if interactive.
    pub fn action_for_row(&self, local_row: u16) -> Option<(usize, MenuAction)> {
        self.row_actions
            .iter()
            .enumerate()
            .find(|(_, (r, _))| *r == local_row)
            .map(|(idx, (_, action))| (idx, *action))
    }
}

enum RowKind {
    Header(String),
    Caption(String),
    Divider,
    Action {
        index: usize,
        prefix: &'static str,
        label: String,
        tag: Option<&'static str>,
        accent_prefix: bool,
    },
    Toggle {
        index: usize,
        checked: bool,
        label: String,
    },
}

/// Detects the XDG MIME type for a URL, directory, or file path.
pub fn detect_mime(target: &str) -> String {
    if target.starts_with("https://") {
        return "x-scheme-handler/https".to_string();
    }
    if target.starts_with("http://") {
        return "x-scheme-handler/http".to_string();
    }
    let path = Path::new(target);
    if path.is_dir() {
        return "inode/directory".to_string();
    }
    if let Some(out) = run_stdout("gio", &["info", "-a", "standard::content-type", "--", target]) {
        for line in out.lines() {
            if let Some(rest) = line.trim().strip_prefix("standard::content-type:") {
                let mime = rest.trim();
                if !mime.is_empty() {
                    return mime.to_string();
                }
            }
        }
    }
    if let Some(out) = run_stdout("xdg-mime", &["query", "filetype", target]) {
        let mime = out.trim();
        if !mime.is_empty() {
            return mime.to_string();
        }
    }
    guess_mime_from_ext(path).to_string()
}

/// Discovers installed desktop applications registered for `mime`, with the default first.
pub fn discover_apps(mime: &str) -> Vec<AppEntry> {
    let mut default_id: Option<String> = None;
    let mut ordered_ids: Vec<String> = Vec::new();

    if let Some(out) = run_stdout("gio", &["mime", mime]) {
        let (def, ids) = parse_gio_mime(&out);
        default_id = def;
        ordered_ids = ids;
    }
    if default_id.is_none()
        && let Some(out) = run_stdout("xdg-mime", &["query", "default", mime])
    {
        let id = out.trim();
        if !id.is_empty() {
            default_id = Some(id.to_string());
        }
    }

    // For text/* subtypes (e.g. text/rust, text/x-python), also include text/plain handlers
    // when few specific apps are registered.
    if mime.starts_with("text/") && mime != "text/plain" && ordered_ids.len() < 3 {
        if let Some(out) = run_stdout("gio", &["mime", "text/plain"]) {
            let (_, extra) = parse_gio_mime(&out);
            for id in extra {
                if !ordered_ids.contains(&id) {
                    ordered_ids.push(id);
                }
            }
        }
    }

    let app_dirs = desktop_app_dirs();
    let mut results = Vec::new();
    let mut seen_ids = HashSet::new();
    let mut seen_names = HashSet::new();

    // Put the default desktop ID at the front of the candidate list.
    let mut candidates = Vec::new();
    if let Some(def) = &default_id {
        candidates.push(def.clone());
    }
    for id in ordered_ids {
        if !candidates.contains(&id) {
            candidates.push(id);
        }
    }

    for id in candidates {
        if results.len() >= MAX_APPS || !seen_ids.insert(id.clone()) {
            continue;
        }
        let Some((path, parsed)) = find_and_parse_desktop(&app_dirs, &id) else {
            continue;
        };
        if parsed.hidden {
            continue;
        }
        let is_default = default_id.as_deref() == Some(id.as_str());
        let name_key = parsed.name.to_lowercase();
        if !seen_names.insert(name_key) {
            continue;
        }
        results.push(AppEntry {
            desktop_id: id,
            desktop_path: path,
            name: parsed.name,
            exec: parsed.exec,
            is_default,
            dbus_activatable: parsed.dbus_activatable,
        });
    }

    // Fallback: scan .desktop files directly if `gio mime` was unavailable or empty.
    if results.is_empty() {
        for dir in &app_dirs {
            let Ok(entries) = std::fs::read_dir(dir) else {
                continue;
            };
            for entry in entries.flatten() {
                if results.len() >= MAX_APPS {
                    break;
                }
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("desktop") {
                    continue;
                }
                let Some(id) = path.file_name().and_then(|n| n.to_str()).map(String::from) else {
                    continue;
                };
                if seen_ids.contains(&id) {
                    continue;
                }
                let Ok(content) = std::fs::read_to_string(&path) else {
                    continue;
                };
                let Some(parsed) = parse_desktop_entry(&content) else {
                    continue;
                };
                if parsed.hidden || parsed.no_display {
                    continue;
                }
                let matches = parsed
                    .mime_types
                    .iter()
                    .any(|m| m == mime || (mime.starts_with("text/") && m == "text/plain"));
                if !matches {
                    continue;
                }
                let name_key = parsed.name.to_lowercase();
                if !seen_names.insert(name_key) {
                    continue;
                }
                seen_ids.insert(id.clone());
                let is_default = default_id.as_deref() == Some(id.as_str());
                results.push(AppEntry {
                    desktop_id: id,
                    desktop_path: path,
                    name: parsed.name,
                    exec: parsed.exec,
                    is_default,
                    dbus_activatable: parsed.dbus_activatable,
                });
            }
        }
        results.sort_by(|a, b| b.is_default.cmp(&a.is_default).then_with(|| a.name.cmp(&b.name)));
    }

    results
}

/// Resolves the default `.desktop` ID registered for `target` (e.g. `google-chrome.desktop`).
#[cfg(target_os = "linux")]
pub fn default_desktop_id(target: &str) -> Option<String> {
    let mime = detect_mime(target);
    if let Some(out) = run_stdout("gio", &["mime", &mime]) {
        let (def, _) = parse_gio_mime(&out);
        if def.is_some() {
            return def;
        }
    }
    run_stdout("xdg-mime", &["query", "default", &mime])
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Returns `true` when `desktop_id`'s `.desktop` entry declares `DBusActivatable=true`.
#[cfg(target_os = "linux")]
pub fn is_dbus_activatable(desktop_id: &str) -> bool {
    find_and_parse_desktop(&desktop_app_dirs(), desktop_id)
        .is_some_and(|(_, parsed)| parsed.dbus_activatable)
}

/// Activates a `DBusActivatable=true` app directly over `org.freedesktop.Application.Open`
/// so Wayland's `activation-token` reaches the target in `platform_data` (which `gio` CLI
/// drops because it uses a bare `GAppLaunchContext`).
#[cfg(target_os = "linux")]
pub fn launch_dbus_activatable(desktop_id: &str, target: &str, activation_token: Option<&str>) -> bool {
    let Some((bus_name, object_path)) = dbus_app_coords(desktop_id) else {
        return false;
    };
    let uri = target_to_uri(target);
    let Ok(conn) = zbus::blocking::Connection::session() else {
        return false;
    };
    let mut platform_data: HashMap<&str, zbus::zvariant::Value<'_>> = HashMap::new();
    if let Some(tok) = activation_token.filter(|t| !t.is_empty()) {
        platform_data.insert("activation-token", zbus::zvariant::Value::from(tok));
        platform_data.insert("desktop-startup-id", zbus::zvariant::Value::from(tok));
    }
    match conn.call_method(
        Some(bus_name.as_str()),
        object_path.as_str(),
        Some("org.freedesktop.Application"),
        "Open",
        &(&[uri.as_str()][..], platform_data),
    ) {
        Ok(_) => true,
        Err(err) => {
            tracing::debug!(%err, app = %desktop_id, "D-Bus Open failed; falling back to launcher");
            false
        }
    }
}

/// Launches `target` with `app`, preferring D-Bus activation (for `DBusActivatable=true` apps),
/// then `gio launch`, and falling back to `Exec=`. Runs inside a dedicated systemd app scope
/// when available so the launched app and its descendants do not inherit Rustty's cgroup.
#[cfg(target_os = "linux")]
pub fn launch_app(app: &AppEntry, target: &str, activation_token: Option<&str>) {
    if target.contains(['\n', '\r', '\0']) {
        return;
    }
    if app.dbus_activatable && launch_dbus_activatable(&app.desktop_id, target, activation_token) {
        return;
    }
    let gio_args = [OsStr::new("launch"), app.desktop_path.as_os_str(), OsStr::new(target)];
    if crate::scope::launch_app(
        Some(&app.desktop_id),
        OsStr::new("gio"),
        &gio_args,
        activation_token,
    )
    .is_ok_and(|s| s.success())
    {
        return;
    }
    let argv = expand_exec(&app.exec, target);
    let Some((prog, args)) = argv.split_first() else {
        return;
    };
    let arg_refs: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
    if let Err(err) = crate::scope::launch_app(
        Some(&app.desktop_id),
        OsStr::new(prog),
        &arg_refs,
        activation_token,
    ) {
        tracing::warn!(%err, app = %app.desktop_id, "failed to launch app");
    }
}

#[cfg(target_os = "macos")]
pub fn launch_app(app: &AppEntry, target: &str, _activation_token: Option<&str>) {
    if target.contains(['\n', '\r', '\0']) {
        return;
    }
    if Command::new("gio")
        .arg("launch")
        .arg(&app.desktop_path)
        .arg(target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_ok()
    {
        return;
    }
    let argv = expand_exec(&app.exec, target);
    let Some((prog, args)) = argv.split_first() else {
        return;
    };
    if let Err(err) = Command::new(prog)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        tracing::warn!(%err, app = %app.desktop_id, "failed to launch app");
    }
}

/// Reveals `target` inside its containing folder using `org.freedesktop.FileManager1.ShowItems`
/// when available, falling back to opening `folder` with the desktop's default directory handler.
#[cfg(target_os = "linux")]
pub fn open_containing_folder(target: &str, folder: &Path, activation_token: Option<&str>) {
    if target.contains(['\n', '\r', '\0']) {
        return;
    }
    if show_in_file_manager(target, activation_token) {
        return;
    }
    let folder_str = folder.to_string_lossy();
    if folder_str.contains(['\n', '\r', '\0']) {
        return;
    }
    let desktop_id = default_desktop_id(&folder_str);
    if let Some(id) = desktop_id.as_deref()
        && is_dbus_activatable(id)
        && launch_dbus_activatable(id, &folder_str, activation_token)
    {
        return;
    }
    match crate::scope::launch_app(
        desktop_id.as_deref(),
        OsStr::new("xdg-open"),
        &[folder.as_os_str()],
        activation_token,
    ) {
        Ok(status) if status.success() => {}
        Ok(status) => tracing::warn!(%status, "containing folder did not open"),
        Err(err) => tracing::warn!(%err, "containing folder did not open"),
    }
}

/// Asks the desktop file manager (`org.freedesktop.FileManager1`) to open the folder
/// containing `target` and select the file.
#[cfg(target_os = "linux")]
pub fn show_in_file_manager(target: &str, activation_token: Option<&str>) -> bool {
    let uri = target_to_uri(target);
    let Ok(conn) = zbus::blocking::Connection::session() else {
        return false;
    };
    let startup_id = activation_token.unwrap_or("");
    match conn.call_method(
        Some("org.freedesktop.FileManager1"),
        "/org/freedesktop/FileManager1",
        Some("org.freedesktop.FileManager1"),
        "ShowItems",
        &(&[uri.as_str()][..], startup_id),
    ) {
        Ok(_) => true,
        Err(err) => {
            tracing::debug!(%err, "FileManager1.ShowItems failed; falling back to folder open");
            false
        }
    }
}

/// Reveals `target` in Finder (`open -R`), falling back to opening `folder`.
#[cfg(target_os = "macos")]
pub fn open_containing_folder(target: &str, folder: &Path, _activation_token: Option<&str>) {
    if target.contains(['\n', '\r', '\0']) {
        return;
    }
    if Command::new("/usr/bin/open")
        .arg("-R")
        .arg(target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
    {
        return;
    }
    if let Err(err) = Command::new("/usr/bin/open")
        .arg(folder)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        tracing::warn!(%err, "failed to open containing folder");
    }
}

/// Persists `desktop_id` as the default XDG handler for `mime`.
pub fn set_default_app(mime: &str, desktop_id: &str) -> bool {
    if mime.is_empty() || desktop_id.is_empty() {
        return false;
    }
    if Command::new("xdg-mime")
        .args(["default", desktop_id, mime])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
    {
        return true;
    }
    Command::new("gio")
        .args(["mime", mime, desktop_id])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn run_stdout(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    output.status.success().then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

fn parse_gio_mime(output: &str) -> (Option<String>, Vec<String>) {
    let mut default_id = None;
    let mut ids = Vec::new();
    for line in output.lines() {
        if let Some((_, rest)) = line.split_once(':')
            && line.starts_with("Default application")
        {
            let id = rest.trim();
            if id.ends_with(".desktop") {
                default_id = Some(id.to_string());
            }
            continue;
        }
        let trimmed = line.trim();
        if trimmed.ends_with(".desktop") && !trimmed.contains(char::is_whitespace) {
            if !ids.contains(&trimmed.to_string()) {
                ids.push(trimmed.to_string());
            }
        }
    }
    (default_id, ids)
}

fn desktop_app_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(data_home) = std::env::var_os("XDG_DATA_HOME") {
        dirs.push(PathBuf::from(data_home).join("applications"));
    } else if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(home);
        dirs.push(home.join(".local/share/applications"));
        dirs.push(home.join(".local/share/flatpak/exports/share/applications"));
    }
    if let Some(data_dirs) = std::env::var_os("XDG_DATA_DIRS") {
        for part in std::env::split_paths(&data_dirs) {
            let candidate = part.join("applications");
            if !dirs.contains(&candidate) {
                dirs.push(candidate);
            }
        }
    } else {
        dirs.push(PathBuf::from("/usr/local/share/applications"));
        dirs.push(PathBuf::from("/usr/share/applications"));
        dirs.push(PathBuf::from("/var/lib/flatpak/exports/share/applications"));
    }
    dirs
}

struct ParsedDesktop {
    name: String,
    exec: String,
    mime_types: Vec<String>,
    hidden: bool,
    no_display: bool,
    dbus_activatable: bool,
}

fn find_and_parse_desktop(dirs: &[PathBuf], desktop_id: &str) -> Option<(PathBuf, ParsedDesktop)> {
    for dir in dirs {
        let path = dir.join(desktop_id);
        if let Ok(content) = std::fs::read_to_string(&path)
            && let Some(parsed) = parse_desktop_entry(&content)
        {
            return Some((path, parsed));
        }
    }
    None
}

fn parse_desktop_entry(content: &str) -> Option<ParsedDesktop> {
    let mut in_entry = false;
    let mut name = None;
    let mut exec = None;
    let mut mime_types = Vec::new();
    let mut hidden = false;
    let mut no_display = false;
    let mut dbus_activatable = false;

    for raw in content.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        let Some((key, val)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let val = val.trim();
        match key {
            "Name" if name.is_none() => name = Some(val.to_string()),
            "Exec" if exec.is_none() => exec = Some(val.to_string()),
            "Hidden" => hidden = val.eq_ignore_ascii_case("true"),
            "NoDisplay" => no_display = val.eq_ignore_ascii_case("true"),
            "DBusActivatable" => dbus_activatable = val.eq_ignore_ascii_case("true"),
            "MimeType" => {
                for m in val.split(';').map(str::trim).filter(|s| !s.is_empty()) {
                    mime_types.push(m.to_string());
                }
            }
            _ => {}
        }
    }

    Some(ParsedDesktop {
        name: name?,
        exec: exec?,
        mime_types,
        hidden,
        no_display,
        dbus_activatable,
    })
}

#[cfg(target_os = "linux")]
fn dbus_app_coords(desktop_id: &str) -> Option<(String, String)> {
    let bus_name = desktop_id.strip_suffix(".desktop")?.trim();
    if bus_name.is_empty() || !bus_name.contains('.') {
        return None;
    }
    let valid_bus = bus_name
        .split('.')
        .all(|seg| !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')));
    if !valid_bus {
        return None;
    }
    let object_path = format!("/{}", bus_name.replace('.', "/").replace('-', "_"));
    Some((bus_name.to_string(), object_path))
}

#[cfg(target_os = "linux")]
fn target_to_uri(target: &str) -> String {
    if target.starts_with("http://") || target.starts_with("https://") || target.starts_with("file://") {
        return target.to_string();
    }
    let mut uri = String::with_capacity("file://".len() + target.len());
    uri.push_str("file://");
    for &b in target.as_bytes() {
        let safe = b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'.' | b'_' | b'~');
        if safe {
            uri.push(char::from(b));
        } else {
            let _ = write!(uri, "%{b:02X}");
        }
    }
    uri
}

/// Expands a Desktop Entry `Exec=` command line for a single target path or URL.
fn expand_exec(exec: &str, target: &str) -> Vec<String> {
    let tokens = split_exec(exec);
    let mut out = Vec::with_capacity(tokens.len() + 1);
    let mut inserted = false;
    for tok in tokens {
        match tok.as_str() {
            "%f" | "%F" | "%u" | "%U" => {
                out.push(target.to_string());
                inserted = true;
            }
            "%i" | "%c" | "%k" | "%d" | "%D" | "%n" | "%N" | "%v" | "%m" => {}
            other if other.contains("%f") || other.contains("%u") => {
                let replaced = other.replace("%f", target).replace("%u", target);
                out.push(replaced);
                inserted = true;
            }
            other => out.push(other.to_string()),
        }
    }
    if !inserted && !out.is_empty() {
        out.push(target.to_string());
    }
    out
}

fn split_exec(exec: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for ch in exec.chars() {
        if escaped {
            cur.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' && quote != Some('\'') {
            escaped = true;
            continue;
        }
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else {
                cur.push(ch);
            }
            continue;
        }
        match ch {
            '"' | '\'' => quote = Some(ch),
            c if c.is_whitespace() => {
                if !cur.is_empty() {
                    args.push(std::mem::take(&mut cur));
                }
            }
            other => cur.push(other),
        }
    }
    if !cur.is_empty() {
        args.push(cur);
    }
    args
}

fn guess_mime_from_ext(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    match ext.as_deref() {
        Some("md" | "markdown") => "text/markdown",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("svg") => "image/svg+xml",
        Some("pdf") => "application/pdf",
        Some("json") => "application/json",
        Some("html" | "htm") => "text/html",
        Some("mp4") => "video/mp4",
        Some("mp3") => "audio/mpeg",
        _ => "text/plain",
    }
}

fn display_target(target: &str, is_url: bool) -> String {
    if is_url {
        target
            .strip_prefix("https://")
            .or_else(|| target.strip_prefix("http://"))
            .unwrap_or(target)
            .to_string()
    } else {
        Path::new(target)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(target)
            .to_string()
    }
}

fn text_width(text: &str) -> usize {
    text.chars().filter_map(UnicodeWidthChar::width).sum()
}

fn fit_ellipsis(text: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if text_width(text) <= max_width {
        return text.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w >= max_width {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}

fn paint_at(row: &mut [Cell], start_col: usize, text: &str, fg: u32, bg: u32, flags: u32) {
    let mut col = start_col;
    for ch in text.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if w == 0 {
            continue;
        }
        if col + w > row.len() {
            break;
        }
        let cell_flags = if w == 2 { flags | WIDE } else { flags };
        row[col] = Cell { cp: u32::from(ch), fg, bg, flags: cell_flags };
        if w == 2 {
            row[col + 1] = Cell { cp: 0, fg, bg, flags: SPACER };
        }
        col += w;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_gio_mime_default_and_registered_apps() {
        let sample = "\
Default application for “text/markdown”: com.github.fabiocolacio.marker.desktop
Registered applications:
\tcom.github.fabiocolacio.marker.desktop
\tsublime_text.desktop
\torg.gnome.TextEditor.desktop
Recommended applications:
\tcom.github.fabiocolacio.marker.desktop
";
        let (def, ids) = parse_gio_mime(sample);
        assert_eq!(def.as_deref(), Some("com.github.fabiocolacio.marker.desktop"));
        assert_eq!(
            ids,
            vec![
                "com.github.fabiocolacio.marker.desktop",
                "sublime_text.desktop",
                "org.gnome.TextEditor.desktop",
            ]
        );
    }

    #[test]
    fn parses_desktop_entry_and_expands_exec_codes() {
        let desktop = "\
[Desktop Entry]
Type=Application
Name=Visual Studio Code
Exec=/usr/share/code/code --new-window %F
MimeType=text/plain;text/markdown;
";
        let parsed = parse_desktop_entry(desktop).expect("parsed");
        assert_eq!(parsed.name, "Visual Studio Code");
        assert!(!parsed.hidden);
        assert!(parsed.mime_types.contains(&"text/markdown".to_string()));
        assert_eq!(
            expand_exec(&parsed.exec, "/tmp/a b.md"),
            vec!["/usr/share/code/code", "--new-window", "/tmp/a b.md"]
        );
    }

    #[test]
    fn renders_context_menu_with_apps_default_toggle_and_copy() {
        let state = OpenWithState {
            target: "/home/user/README.md".into(),
            is_url: false,
            mime: "text/markdown".into(),
            apps: vec![
                AppEntry {
                    desktop_id: "marker.desktop".into(),
                    desktop_path: PathBuf::from("/usr/share/applications/marker.desktop"),
                    name: "Marker".into(),
                    exec: "marker %f".into(),
                    is_default: true,
                    dbus_activatable: false,
                },
                AppEntry {
                    desktop_id: "code.desktop".into(),
                    desktop_path: PathBuf::from("/usr/share/applications/code.desktop"),
                    name: "VS Code".into(),
                    exec: "code %F".into(),
                    is_default: false,
                    dbus_activatable: false,
                },
            ],
            set_default: false,
            anchor_px: (100.0, 100.0),
            selected: Some(1),
        };
        let menu = ContextMenu::render(&state, crate::color::theme(0), 60);
        assert_eq!(state.containing_folder(), Some(PathBuf::from("/home/user")));
        assert_eq!(state.action_count(), 5);
        assert_eq!(menu.row_actions.len(), 5); // 2 apps + toggle + containing folder + copy
        assert_eq!(menu.row_actions[0].1, MenuAction::OpenApp(0));
        assert_eq!(menu.row_actions[1].1, MenuAction::OpenApp(1));
        assert_eq!(menu.row_actions[2].1, MenuAction::ToggleDefault);
        assert_eq!(menu.row_actions[3].1, MenuAction::OpenContainingFolder);
        assert_eq!(menu.row_actions[4].1, MenuAction::CopyTarget);
        for (idx, (_, action)) in menu.row_actions.iter().enumerate() {
            assert_eq!(state.action_at(idx), Some(*action));
        }
        assert_eq!(menu.highlight_row, Some(menu.row_actions[1].0));
    }

    #[test]
    fn offers_open_containing_folder_for_files_without_apps_but_not_urls_or_dirs() {
        let file_no_apps = OpenWithState {
            target: "/home/user/mystery.bin".into(),
            is_url: false,
            mime: "application/octet-stream".into(),
            apps: Vec::new(),
            set_default: false,
            anchor_px: (0.0, 0.0),
            selected: Some(1),
        };
        let menu = ContextMenu::render(&file_no_apps, crate::color::theme(0), 60);
        assert_eq!(file_no_apps.action_count(), 3);
        assert_eq!(
            menu.row_actions.iter().map(|(_, a)| *a).collect::<Vec<_>>(),
            vec![
                MenuAction::OpenDefault,
                MenuAction::OpenContainingFolder,
                MenuAction::CopyTarget,
            ]
        );
        for (idx, (_, action)) in menu.row_actions.iter().enumerate() {
            assert_eq!(file_no_apps.action_at(idx), Some(*action));
        }
        assert_eq!(menu.highlight_row, Some(menu.row_actions[1].0));

        let url_state = OpenWithState {
            target: "https://example.com/docs/page.html".into(),
            is_url: true,
            mime: "x-scheme-handler/https".into(),
            apps: Vec::new(),
            set_default: false,
            anchor_px: (0.0, 0.0),
            selected: Some(0),
        };
        assert_eq!(url_state.containing_folder(), None);
        assert_eq!(url_state.action_count(), 2);
        let url_menu = ContextMenu::render(&url_state, crate::color::theme(0), 60);
        assert_eq!(
            url_menu.row_actions.iter().map(|(_, a)| *a).collect::<Vec<_>>(),
            vec![MenuAction::OpenDefault, MenuAction::CopyTarget]
        );

        let dir_state = OpenWithState {
            target: "/home/user/projects".into(),
            is_url: false,
            mime: "inode/directory".into(),
            apps: Vec::new(),
            set_default: false,
            anchor_px: (0.0, 0.0),
            selected: Some(0),
        };
        assert_eq!(dir_state.containing_folder(), None);
        assert_eq!(dir_state.action_count(), 2);
        let dir_menu = ContextMenu::render(&dir_state, crate::color::theme(0), 60);
        assert_eq!(
            dir_menu.row_actions.iter().map(|(_, a)| *a).collect::<Vec<_>>(),
            vec![MenuAction::OpenDefault, MenuAction::CopyTarget]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn builds_dbus_coords_and_encoded_file_uris() {
        assert_eq!(
            dbus_app_coords("org.gnome.Nautilus.desktop"),
            Some(("org.gnome.Nautilus".into(), "/org/gnome/Nautilus".into()))
        );
        assert_eq!(
            dbus_app_coords("com.example.my-app.desktop"),
            Some(("com.example.my-app".into(), "/com/example/my_app".into()))
        );
        assert_eq!(dbus_app_coords("sublime_text.desktop"), None);
        assert_eq!(
            target_to_uri("https://example.com/a?b=1#c"),
            "https://example.com/a?b=1#c"
        );
        assert_eq!(
            target_to_uri("/home/user/my file#1.txt"),
            "file:///home/user/my%20file%231.txt"
        );
    }
}
