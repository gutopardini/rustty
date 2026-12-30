use std::collections::VecDeque;
use std::sync::Arc;

use unicode_width::UnicodeWidthChar;
use vte::{Params, Perform};

use crate::cell::{Cell, BOLD, DIM, ITALIC, REVERSE, SEARCH_ACTIVE, SEARCH_MATCH, SPACER, UNDERLINE, WIDE};
use crate::color::{self, Rgb, DEFAULT_BG, DEFAULT_FG};
use crate::copy::{
    BlockKind, CopyBlock, LineView, RawLine, TranscriptBlock, detect_blocks, smart_unwrap,
};
use crate::graphics::{decode_job, DecodeJob, Graphics, Image, Parser, Placement, Prepared, Update};

const MAX_SCROLLBACK: usize = 10_000;
const MAX_SEARCH_MATCHES: usize = 10_000;
const MAX_LINK_WRAP_LINES: usize = 64;
const MAX_OSC8_URI_LEN: usize = 8192;
const MAX_OSC52_BYTES: usize = 2 * 1024 * 1024;

/// A single match returned by `Term::search` using inclusive cell coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SearchMatch {
    /// Inclusive `(col, abs_line)` of the first cell in the match.
    pub start: (u16, u64),
    /// Inclusive `(col, abs_line)` of the last cell in the match.
    pub end: (u16, u64),
}

#[derive(Clone, Copy)]
struct Pen {
    fg: Rgb,
    bg: Rgb,
    flags: u32,
}

impl Pen {
    fn reset(fg: Rgb, bg: Rgb) -> Self {
        Self { fg, bg, flags: 0 }
    }
}

#[derive(Clone, Copy)]
struct Cursor {
    row: u16,
    col: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct HyperlinkSpan {
    start: u16,
    end: u16,
    uri: Arc<str>,
}

struct Line {
    cells: Vec<Cell>,
    /// Upper bound of columns that hold live content (always `<= cells.len()`).
    used: u16,
    /// `cells[dirty_until..]` are `base_blank`. `cells[used..dirty_until]` may still
    /// hold a previous line until a reader materializes them or a write covers them.
    dirty_until: u16,
    /// Blank cell value stored in every index `used..cells.len()` once materialized.
    base_blank: Cell,
    /// True when output autowrapped from the end of this line onto the next line.
    wrapped: bool,
    /// Explicit OSC 8 hyperlink spans, sorted and non-overlapping. Empty on plain lines.
    links: Vec<HyperlinkSpan>,
}

impl Line {
    fn new(cols: usize, blank: Cell) -> Self {
        Self {
            cells: vec![blank; cols],
            used: 0,
            dirty_until: 0,
            base_blank: blank,
            wrapped: false,
            links: Vec::new(),
        }
    }

    fn fill(&mut self, blank: Cell) {
        if self.base_blank == blank {
            // The buffer is reused. Live readers treat `used..` as `base_blank`,
            // so a dump that overwrites the same width never rewrites the tail.
            self.dirty_until = self.dirty_until.max(self.used);
        } else {
            self.cells.fill(blank);
            self.base_blank = blank;
            self.dirty_until = 0;
        }
        self.used = 0;
        self.wrapped = false;
        self.links.clear();
    }

    /// Columns that participate in the scrollback hash.
    fn indexed_bound(&self) -> usize {
        if self.base_blank.cp == 0 && self.base_blank.flags == 0 {
            usize::from(self.used).min(self.cells.len())
        } else {
            self.cells.len()
        }
    }

    /// Makes `cells[used..]` physically equal to `base_blank`.
    fn materialize(&mut self) {
        let used = usize::from(self.used).min(self.cells.len());
        let dirty = usize::from(self.dirty_until).min(self.cells.len());
        if used < dirty {
            let blank = self.base_blank;
            self.cells[used..dirty].fill(blank);
        }
        self.dirty_until = self.used;
    }

    /// Blanks a hole in front of a write that starts past `used`.
    fn prepare_gap(&mut self, col: usize) {
        let used = usize::from(self.used);
        if col <= used {
            return;
        }
        let dirty = usize::from(self.dirty_until).min(self.cells.len());
        let clear_end = col.min(dirty);
        if used < clear_end {
            let blank = self.base_blank;
            self.cells[used..clear_end].fill(blank);
        }
    }

    fn commit_used(&mut self, end: u16) {
        if self.used < end {
            self.used = end;
        }
        if self.dirty_until < self.used {
            self.dirty_until = self.used;
        }
    }

    fn logical(&self, col: usize) -> Cell {
        if col < usize::from(self.used) && col < self.cells.len() {
            self.cells[col]
        } else {
            self.base_blank
        }
    }

    fn link_at(&self, col: u16) -> Option<&str> {
        self.links
            .iter()
            .find(|span| span.start <= col && col < span.end)
            .map(|span| span.uri.as_ref())
    }

    fn clear_links(&mut self, from: u16, to: u16) {
        if self.links.is_empty() || from >= to {
            return;
        }
        let mut index = 0;
        while index < self.links.len() {
            let span = &self.links[index];
            if span.end <= from || span.start >= to {
                index += 1;
                continue;
            }
            if span.start >= from && span.end <= to {
                self.links.remove(index);
            } else if span.start < from && span.end > to {
                let tail = HyperlinkSpan {
                    start: to,
                    end: span.end,
                    uri: Arc::clone(&span.uri),
                };
                self.links[index].end = from;
                self.links.insert(index + 1, tail);
                index += 2;
            } else if span.start < from {
                self.links[index].end = from;
                index += 1;
            } else {
                self.links[index].start = to;
                index += 1;
            }
        }
    }

    fn set_link(&mut self, from: u16, to: u16, uri: &Arc<str>) {
        if from >= to {
            return;
        }
        self.clear_links(from, to);
        if let Some(last) = self.links.last_mut()
            && last.end == from
            && last.uri == *uri
        {
            last.end = to;
            return;
        }
        let pos = self.links.partition_point(|span| span.start < from);
        self.links.insert(
            pos,
            HyperlinkSpan {
                start: from,
                end: to,
                uri: Arc::clone(uri),
            },
        );
        if pos + 1 < self.links.len()
            && self.links[pos].end == self.links[pos + 1].start
            && self.links[pos].uri == self.links[pos + 1].uri
        {
            self.links[pos].end = self.links[pos + 1].end;
            self.links.remove(pos + 1);
        }
        if pos > 0
            && self.links[pos - 1].end == self.links[pos].start
            && self.links[pos - 1].uri == self.links[pos].uri
        {
            self.links[pos - 1].end = self.links[pos].end;
            self.links.remove(pos);
        }
    }

    fn shift_links_left(&mut self, col: u16, n: u16) {
        if self.links.is_empty() || n == 0 {
            return;
        }
        self.clear_links(col, col.saturating_add(n));
        for span in &mut self.links {
            if span.start >= col.saturating_add(n) {
                span.start -= n;
                span.end -= n;
            }
        }
        self.merge_adjacent_links();
    }

    fn shift_links_right(&mut self, col: u16, n: u16, cols: u16) {
        if self.links.is_empty() || n == 0 {
            return;
        }
        let mut next = Vec::with_capacity(self.links.len() + 1);
        for span in self.links.drain(..) {
            if span.end <= col {
                next.push(span);
            } else if span.start < col {
                next.push(HyperlinkSpan {
                    start: span.start,
                    end: col,
                    uri: Arc::clone(&span.uri),
                });
                let start = col.saturating_add(n);
                let end = span.end.saturating_add(n).min(cols);
                if start < end {
                    next.push(HyperlinkSpan {
                        start,
                        end,
                        uri: span.uri,
                    });
                }
            } else {
                let start = span.start.saturating_add(n);
                let end = span.end.saturating_add(n).min(cols);
                if start < end {
                    next.push(HyperlinkSpan {
                        start,
                        end,
                        uri: span.uri,
                    });
                }
            }
        }
        self.links = next;
    }

    fn merge_adjacent_links(&mut self) {
        let mut index = 0;
        while index + 1 < self.links.len() {
            if self.links[index].end == self.links[index + 1].start
                && self.links[index].uri == self.links[index + 1].uri
            {
                self.links[index].end = self.links[index + 1].end;
                self.links.remove(index + 1);
            } else {
                index += 1;
            }
        }
    }
}

struct Screen {
    /// One owned row per visual line, in visual order. A full-screen linefeed
    /// pops the row that leaves. A smaller region rotates only that band.
    lines: VecDeque<Line>,
    graphics: Graphics,
    cols: u16,
    rows: u16,
}

impl Screen {
    fn new(cols: u16, rows: u16, blank: Cell) -> Self {
        let cols_n = usize::from(cols);
        let lines = (0..rows).map(|_| Line::new(cols_n, blank)).collect();
        Self {
            lines,
            graphics: Graphics::default(),
            cols,
            rows,
        }
    }
}

/// Snapshot of the visible area for rendering. Dirty rows avoid reuploading the whole grid.
#[derive(Default)]
pub struct Snapshot {
    pub cols: u16,
    pub rows: u16,
    pub full: bool,
    pub cells: Vec<Cell>,
    pub rows_dirty: Vec<(u16, Vec<Cell>)>,
    pub(crate) images: Vec<Placement>,
    pub cursor: Option<(u16, u16)>,
    pub(crate) composer: Option<[u16; 4]>,
    pub(crate) voice_composer: Option<[u16; 4]>,
    pub(crate) voice_composer_band: Option<[u16; 4]>,
    pub(crate) copy_blocks: Vec<CopyBlock>,
    pub title: String,
    pub title_changed: bool,
    pub suspended: bool,
    pub changed: bool,
    /// Cells changed. A history view or a pet frame does not set this.
    pub content_changed: bool,
    pub scroll_top: f32,
    pub scroll_h: f32,
    /// Absolute line shown in the first visible row. See [`Term::view_top`].
    pub view_top: u64,
    /// True when the viewport is scrolled up into scrollback history (`view_offset > 0`).
    pub scrolled_up: bool,
    /// Spare row buffers for the next partial upload.
    row_pool: Vec<Vec<Cell>>,
}

/// Desktop notification emitted by a program via OSC 9, OSC 99, or OSC 777.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TermNotification {
    pub title: Option<String>,
    pub body: String,
}

/// Task progress state emitted by a program via OSC `9;4;<state>[;<percent>]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TermProgress {
    Clear,
    Normal(u8),
    Error(u8),
    Indeterminate,
    Paused(u8),
}

/// Explicit tab status reported via `OSC 777;rustty-status;<state>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExplicitTabStatus {
    Idle,
    Working,
    NeedsAction,
    Done,
    Error,
}

/// Out-of-band terminal activity and notification signals drained by the PTY reader.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TermSignals {
    pub bell: bool,
    pub notifications: Vec<TermNotification>,
    pub progress: Option<TermProgress>,
    pub command_exit: Option<i32>,
    pub explicit_status: Option<ExplicitTabStatus>,
    pub title: Option<String>,
    pub clipboard: Option<String>,
    pub cwd: Option<std::path::PathBuf>,
    pub output: bool,
}

impl TermSignals {
    pub fn has_urgent(&self) -> bool {
        self.bell
            || !self.notifications.is_empty()
            || self.progress.is_some()
            || self.command_exit.is_some()
            || self.explicit_status.is_some()
            || self.title.is_some()
            || self.clipboard.is_some()
            || self.cwd.is_some()
    }
}

#[derive(Clone, Debug, Default)]
struct Osc99Draft {
    id: String,
    title: Option<String>,
    body: String,
}

pub struct Term {
    primary: Screen,
    alt: Screen,
    alt_on: bool,
    pen: Pen,
    cursor: Cursor,
    saved: Cursor,
    primary_cursor: Cursor,
    scroll_top: u16,
    scroll_bot: u16,
    scrollback: VecDeque<Line>,
    line_pool: Vec<Line>,
    /// Active OSC 8 hyperlink URI applied to printed cells until closed.
    hyperlink: Option<Arc<str>>,
    /// Packed scrollback records waiting for the NPU thread. Filled when a
    /// line leaves the top, so the reader never clones the row.
    pending: Vec<[u8; 64]>,
    view_offset: usize,
    /// Lines that left the front of the scrollback. Absolute line numbers stay
    /// valid while history is trimmed.
    dropped: u64,
    title: String,
    title_dirty: bool,
    dirty: Vec<bool>,
    graphics_dirty: bool,
    damage_all: bool,
    suspend: bool,
    autowrap: bool,
    cursor_visible: bool,
    last_snapshot_cursor: Option<(u16, u16)>,
    app_cursor: bool,
    origin_mode: bool,
    insert_mode: bool,
    pending_wrap: bool,
    last_char: Option<char>,
    tab_stops: Vec<bool>,
    bracketed_paste: bool,
    mouse_normal: bool,
    mouse_button: bool,
    mouse_any: bool,
    mouse_sgr: bool,
    mouse_pixels: bool,
    /// Wheel sends cursor keys while the alternate screen is up.
    alt_scroll: bool,
    /// DECSET 1004. Grok Build asks whether the window is focused before it copies.
    focus_tracking: bool,
    parser: Parser,
    pub(crate) vte_ground_reached: bool,
    replies: Vec<u8>,
    bell_pending: bool,
    notifications: Vec<TermNotification>,
    progress_pending: Option<TermProgress>,
    command_exit_pending: Option<i32>,
    explicit_status_pending: Option<ExplicitTabStatus>,
    signal_title: Option<String>,
    clipboard_pending: Option<String>,
    cwd_pending: Option<std::path::PathBuf>,
    transcript_blocks: Arc<Vec<TranscriptBlock>>,
    copy_blocks_enabled: bool,
    search_highlights: Vec<SearchMatch>,
    search_active: Option<usize>,
    output_seen: bool,
    osc99_draft: Option<Osc99Draft>,
    /// Bumps whenever visible cells change. Idle polls compare it and skip the screen read.
    content_stamp: u64,
    cols: u16,
    rows: u16,
    default_fg: Rgb,
    default_bg: Rgb,
}

impl Term {
    pub fn new(cols: u16, rows: u16) -> Self {
        let cols = cols.max(1);
        let rows = rows.max(1);
        let blank = Cell::blank(DEFAULT_FG.pack(), DEFAULT_BG.pack());
        Self {
            primary: Screen::new(cols, rows, blank),
            alt: Screen::new(cols, rows, blank),
            alt_on: false,
            pen: Pen::reset(DEFAULT_FG, DEFAULT_BG),
            cursor: Cursor { row: 0, col: 0 },
            saved: Cursor { row: 0, col: 0 },
            primary_cursor: Cursor { row: 0, col: 0 },
            scroll_top: 0,
            scroll_bot: rows - 1,
            scrollback: VecDeque::new(),
            line_pool: Vec::new(),
            hyperlink: None,
            pending: Vec::new(),
            view_offset: 0,
            dropped: 0,
            title: "Rustty".to_string(),
            title_dirty: true,
            dirty: vec![true; usize::from(rows)],
            graphics_dirty: false,
            damage_all: true,
            suspend: false,
            autowrap: true,
            cursor_visible: true,
            last_snapshot_cursor: None,
            app_cursor: false,
            origin_mode: false,
            insert_mode: false,
            pending_wrap: false,
            last_char: None,
            tab_stops: default_tab_stops(cols),
            bracketed_paste: false,
            mouse_normal: false,
            mouse_button: false,
            mouse_any: false,
            mouse_sgr: false,
            mouse_pixels: false,
            alt_scroll: false,
            focus_tracking: false,
            parser: Parser::default(),
            vte_ground_reached: true,
            replies: Vec::new(),
            bell_pending: false,
            notifications: Vec::new(),
            progress_pending: None,
            command_exit_pending: None,
            explicit_status_pending: None,
            signal_title: None,
            clipboard_pending: None,
            cwd_pending: None,
            transcript_blocks: Arc::new(Vec::new()),
            copy_blocks_enabled: true,
            search_highlights: Vec::new(),
            search_active: None,
            output_seen: false,
            osc99_draft: None,
            content_stamp: 0,
            cols,
            rows,
            default_fg: DEFAULT_FG,
            default_bg: DEFAULT_BG,
        }
    }

    pub fn restyle(&mut self, fg: Rgb, bg: Rgb) {
        let old_fg = self.default_fg.pack();
        let old_bg = self.default_bg.pack();
        let new_fg = fg.pack();
        let new_bg = bg.pack();
        let repaint = |cell: &mut Cell| {
            if cell.fg == old_fg {
                cell.fg = new_fg;
            }
            if cell.bg == old_bg {
                cell.bg = new_bg;
            }
        };
        for line in &mut self.primary.lines {
            for cell in &mut line.cells {
                repaint(cell);
            }
            repaint(&mut line.base_blank);
        }
        for line in &mut self.alt.lines {
            for cell in &mut line.cells {
                repaint(cell);
            }
            repaint(&mut line.base_blank);
        }
        for line in &mut self.scrollback {
            for cell in &mut line.cells {
                repaint(cell);
            }
            repaint(&mut line.base_blank);
        }
        self.line_pool.clear();
        if self.pen.fg == self.default_fg {
            self.pen.fg = fg;
        }
        if self.pen.bg == self.default_bg {
            self.pen.bg = bg;
        }
        self.default_fg = fg;
        self.default_bg = bg;
        self.damage_all();
    }

    pub fn cols(&self) -> u16 {
        self.cols
    }

    pub fn rows(&self) -> u16 {
        self.rows
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn app_cursor(&self) -> bool {
        self.app_cursor
    }

    pub fn focus_tracking(&self) -> bool {
        self.focus_tracking
    }

    pub fn bracketed_paste(&self) -> bool {
        self.bracketed_paste
    }

    pub fn view_offset(&self) -> usize {
        self.view_offset
    }

    /// Absolute number of the line in the first visible row. Line numbers count
    /// from the first line this tab ever kept, so they survive scrolling and trimming.
    pub fn view_top(&self) -> u64 {
        let history = self.scrollback.len();
        self.dropped + (history - self.view_offset.min(history)) as u64
    }

    /// Colored rectangle of the active Codex composer, in cells.
    fn codex_composer(&self) -> Option<[u16; 4]> {
        if !self.cursor_visible || self.suspend || self.view_offset != 0 {
            return None;
        }
        let row = self.cursor.row;
        let col = self.cursor.col;
        let bg = self.cell(row, col).bg;
        if bg == self.default_bg.pack() {
            return None;
        }

        let mut left = col;
        while left > 0 && self.cell(row, left - 1).bg == bg {
            left -= 1;
        }
        let mut right = col + 1;
        while right < self.cols && self.cell(row, right).bg == bg {
            right += 1;
        }
        if right - left < 8 {
            return None;
        }

        // Thumbnails and styled spans can use another color inside the box.
        let same_edges = |row| {
            self.cell(row, left).bg == bg
                && self.cell(row, right - 1).bg == bg
                && (left == 0 || self.cell(row, left - 1).bg != bg)
                && (right == self.cols || self.cell(row, right).bg != bg)
        };
        let mut top = row;
        while top > 0 && same_edges(top - 1) {
            top -= 1;
        }
        let mut bottom = row + 1;
        while bottom < self.rows && same_edges(bottom) {
            bottom += 1;
        }
        let prompt = (top..=row).any(|row| {
            (left..left + 3).any(|col| {
                let cell = self.cell(row, col);
                matches!(char::from_u32(cell.cp), Some('›' | '!')) && cell.flags & BOLD != 0
            })
        });
        prompt.then_some([left, top, right, bottom])
    }

    /// Cell bounds `(composer_band, mic_anchor)` of the active prompt composer for agents with
    /// horizontal-rule composers (Claude Code `❯ ` and Antigravity `> ` bounded by `────` rules).
    /// Works even when Ink/React TUIs hide the hardware cursor (`DECTCEM` off) and draw a software cursor.
    fn prompt_composer_bands(&self) -> Option<([u16; 4], [u16; 4])> {
        if self.suspend || self.view_offset != 0 || self.cols < 24 || self.rows < 5 {
            return None;
        }
        let is_space_cell = |cell: Cell| -> bool {
            is_blank_cell(cell)
                || (cell.flags & (WIDE | SPACER) == 0
                    && char::from_u32(cell.cp).is_some_and(char::is_whitespace))
        };
        let is_rule_row = |r: u16| -> bool {
            let line = &self.screen().lines[usize::from(r)];
            let mut rules = 0usize;
            for cell in &line.cells {
                if matches!(char::from_u32(cell.cp), Some('─' | '━' | '═' | '⎯' | '―' | '—')) {
                    rules += 1;
                }
            }
            rules * 2 >= usize::from(self.cols)
        };
        let has_prompt = |r: u16| -> bool {
            let line = &self.screen().lines[usize::from(r)];
            let limit = line.cells.len().min(4);
            for c in 0..limit {
                if matches!(char::from_u32(line.cells[c].cp), Some('❯' | '>' | '›' | '⟩' | '❱' | '»')) {
                    // Only whitespace cells may precede the prompt glyph on the input row.
                    if (0..c).all(|p| is_space_cell(line.cells[p]))
                        && (c + 1 >= line.cells.len()
                            || is_space_cell(line.cells[c + 1])
                            || line.cells[c + 1].flags & REVERSE != 0
                            || line.cells[c + 1].bg != self.default_bg.pack())
                    {
                        return true;
                    }
                }
            }
            false
        };

        let anchor_band = |band_bot: u16| -> [u16; 4] {
            let last_row = band_bot.saturating_sub(1);
            [0, last_row, self.cols, last_row + 1]
        };

        // 1. Prefer the live hardware cursor row when visible.
        if self.cursor_visible {
            let cur_row = self.cursor.row;
            let top_rule = (cur_row.saturating_sub(14)..cur_row).rev().find(|&r| is_rule_row(r));
            let bot_rule = ((cur_row + 1)..(cur_row + 10).min(self.rows)).find(|&r| is_rule_row(r));
            if top_rule.is_some() || bot_rule.is_some() {
                let band_top = top_rule.map_or(cur_row.saturating_sub(3), |r| r + 1);
                let band_bot = bot_rule.unwrap_or((cur_row + 1).min(self.rows));
                if band_top <= cur_row
                    && band_bot > cur_row
                    && band_bot - band_top <= 16
                    && (band_top..=cur_row).any(has_prompt)
                {
                    let band = [0, band_top, self.cols, band_bot];
                    return Some((band, anchor_band(band_bot)));
                }
            }
        }

        // 2. Ink/React TUIs (Claude Code, Antigravity `agy`) hide the hardware cursor and draw
        // a software cursor inside the bottom composer band bounded by horizontal rules.
        let scan_top = self.rows.saturating_sub(24);
        for prompt_row in (scan_top..self.rows).rev() {
            if !has_prompt(prompt_row) {
                continue;
            }
            let top_rule = (prompt_row.saturating_sub(3)..prompt_row).rev().find(|&r| is_rule_row(r));
            let bot_rule = ((prompt_row + 1)..(prompt_row + 15).min(self.rows)).find(|&r| is_rule_row(r));
            if top_rule.is_some() || bot_rule.is_some() {
                let band_top = top_rule.map_or(prompt_row, |r| r + 1);
                let band_bot = bot_rule.unwrap_or((prompt_row + 1).min(self.rows));
                if band_bot > band_top && band_bot - band_top <= 16 {
                    let band = [0, band_top, self.cols, band_bot];
                    return Some((band, anchor_band(band_bot)));
                }
            }
        }
        None
    }

    pub fn advance(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            let (used, job) = self.advance_until_image(bytes);
            if let Some(job) = job {
                let image = decode_job(&job);
                self.finish_image(job, image);
            }
            if used == 0 {
                break;
            }
            bytes = &bytes[used..];
        }
    }

    /// Parse until the next image payload. Deletes and text are applied immediately.
    pub(crate) fn advance_until_image(&mut self, mut bytes: &[u8]) -> (usize, Option<DecodeJob>) {
        let mut consumed = 0;
        while !bytes.is_empty() {
            let (used, command) = {
                let mut parser = std::mem::take(&mut self.parser);
                let (rest, command) = parser.advance(self, bytes);
                let used = bytes.len() - rest.len();
                self.parser = parser;
                (used, command)
            };
            if used == 0 {
                break;
            }
            consumed += used;
            if let Some(command) = command
                && let Some(job) = self.prepare_graphics(&command)
            {
                return (consumed, Some(job));
            }
            bytes = &bytes[used..];
        }
        (consumed, None)
    }

    pub(crate) fn decode_image(job: &DecodeJob) -> Option<Image> {
        decode_job(job)
    }

    fn prepare_graphics(&mut self, bytes: &[u8]) -> Option<DecodeJob> {
        let prepared = {
            let screen = if self.alt_on { &mut self.alt } else { &mut self.primary };
            screen
                .graphics
                .command(bytes, self.cursor.row, self.cursor.col, &mut self.replies)
        };
        match prepared {
            Prepared::Update(update) => {
                self.apply_graphics_update(update);
                None
            }
            Prepared::Decode(job) => Some(job),
        }
    }

    pub(crate) fn finish_image(&mut self, job: DecodeJob, image: Option<Image>) {
        let update = {
            let screen = if self.alt_on { &mut self.alt } else { &mut self.primary };
            screen.graphics.finish(job, image, &mut self.replies)
        };
        self.apply_graphics_update(update);
    }

    fn apply_graphics_update(&mut self, update: Update) {
        match update {
            Update::Unchanged => {}
            Update::Changed => self.graphics_dirty = true,
            Update::MoveCursor { cols, rows } => {
                self.graphics_dirty = true;
                self.move_to(
                    self.cursor.row.saturating_add(rows - 1),
                    self.cursor.col.saturating_add(cols),
                );
            }
        }
    }

    pub fn take_replies(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.replies)
    }

    /// Drains out-of-band activity signals (BEL, OSC notifications, progress, title updates, output).
    pub fn take_signals(&mut self) -> TermSignals {
        TermSignals {
            bell: std::mem::replace(&mut self.bell_pending, false),
            notifications: std::mem::take(&mut self.notifications),
            progress: self.progress_pending.take(),
            command_exit: self.command_exit_pending.take(),
            explicit_status: self.explicit_status_pending.take(),
            title: self.signal_title.take(),
            clipboard: self.clipboard_pending.take(),
            cwd: self.cwd_pending.take(),
            output: std::mem::replace(&mut self.output_seen, false),
        }
    }

    /// Records for lines that left the top since the last take. Each record is
    /// the 64-byte NPU entry, already hashed.
    pub fn take_index_records(&mut self) -> Vec<[u8; 64]> {
        if self.pending.is_empty() {
            return Vec::new();
        }
        // Keep a bounded spare so the next burst does not grow the buffer from zero
        // while the terminal lock is held. A huge dump must not pin that spare forever.
        let cap = self.pending.capacity().clamp(128, 8192);
        std::mem::replace(&mut self.pending, Vec::with_capacity(cap))
    }

    pub fn damage_all(&mut self) {
        self.damage_all = true;
        self.dirty.fill(true);
        self.touch_content();
    }

    pub(crate) fn content_stamp(&self) -> u64 {
        self.content_stamp
    }

    fn touch_content(&mut self) {
        self.content_stamp = self.content_stamp.wrapping_add(1);
    }

    /// Keeps the rows from a complete frame the renderer has yet to consume.
    pub(crate) fn keep_pending_damage(&mut self, pending: &Snapshot) {
        if self.suspend {
            return;
        }
        if pending.full {
            self.damage_all();
        } else {
            for (row, _) in &pending.rows_dirty {
                self.mark(*row);
            }
        }
    }

    pub fn alt_screen(&self) -> bool {
        self.alt_on
    }

    fn mouse_enabled(&self) -> bool {
        self.mouse_normal || self.mouse_button || self.mouse_any
    }

    /// Bytes for the app that owns this screen. `None` means the wheel scrolls this tab's history.
    /// `steps` follows winit: positive reveals older lines. `col` and `row` are 1-based.
    pub fn wheel_bytes(&self, steps: isize, col: u16, row: u16, pixel: (u32, u32)) -> Option<Vec<u8>> {
        if steps == 0 || !self.mouse_enabled() {
            return None;
        }
        let up = steps > 0;
        let n = steps.unsigned_abs().min(40);
        let button: u16 = if up { 64 } else { 65 };
        let (x, y) = if self.mouse_pixels {
            (pixel.0.max(1), pixel.1.max(1))
        } else {
            (u32::from(col.max(1)), u32::from(row.max(1)))
        };
        let mut out = Vec::new();
        if self.mouse_sgr || self.mouse_pixels {
            let once = format!("\x1b[<{button};{x};{y}M\x1b[<{button};{x};{y}m");
            out.reserve(once.len() * n);
            for _ in 0..n {
                out.extend_from_slice(once.as_bytes());
            }
        } else {
            let b = (button as u8).saturating_add(32);
            let cx = (x.min(223) as u8).saturating_add(32);
            let cy = (y.min(223) as u8).saturating_add(32);
            let once = [0x1b, b'[', b'M', b, cx, cy];
            out.reserve(once.len() * n);
            for _ in 0..n {
                out.extend_from_slice(&once);
            }
        }
        Some(out)
    }

    /// Cursor keys for an app that asked to turn the wheel into arrows.
    fn arrow_bytes(&self, steps: isize) -> Vec<u8> {
        let up = steps > 0;
        let seq: &[u8] = if self.app_cursor {
            if up { b"\x1bOA" } else { b"\x1bOB" }
        } else if up {
            b"\x1b[A"
        } else {
            b"\x1b[B"
        };
        let n = steps.unsigned_abs().min(40) as usize;
        let mut out = Vec::with_capacity(seq.len() * n);
        for _ in 0..n {
            out.extend_from_slice(seq);
        }
        out
    }

    /// What this tab's wheel should do. `Some` goes to the pty. `None` scrolls this tab's history.
    pub fn wheel_write(&self, steps: isize, col: u16, row: u16, pixel: (u32, u32)) -> Option<Vec<u8>> {
        if let Some(bytes) = self.wheel_bytes(steps, col, row, pixel) {
            return Some(bytes);
        }
        if self.alt_on && self.alt_scroll {
            return Some(self.arrow_bytes(steps));
        }
        None
    }

    /// The live screen belongs to the program. A selection dragged past the grid has to
    /// scroll that program: Claude keeps the rest of the transcript and only redraws the
    /// viewport, so this tab's history does not contain the hidden lines.
    /// `None` means `scroll_view` is the right move, including while the user is already
    /// reading this tab's own history.
    pub fn selection_scroll(&self, steps: isize, col: u16, row: u16, pixel: (u32, u32)) -> Option<Vec<u8>> {
        if steps == 0 || self.view_offset != 0 {
            return None;
        }
        if !(self.mouse_enabled() || (self.alt_on && self.alt_scroll)) {
            return None;
        }
        self.wheel_write(steps, col, row, pixel)
    }

    pub fn scroll_view(&mut self, delta: isize) {
        self.set_view((self.view_offset as isize + delta).clamp(0, self.scrollback.len() as isize) as usize);
    }

    /// `from_top` 0 shows the oldest span. 1 returns to the end of the session.
    pub fn scroll_to(&mut self, from_top: f32) {
        let max = self.scrollback.len() as f32;
        let offset = ((1.0 - from_top.clamp(0.0, 1.0)) * max).round() as usize;
        self.set_view(offset.min(self.scrollback.len()));
    }

    /// Scrolls the viewport so `abs_line` is comfortably visible, centering it when off-screen.
    pub fn scroll_to_line(&mut self, abs_line: u64) {
        if self.alt_on {
            return;
        }
        let history = self.scrollback.len();
        let rows = usize::from(self.rows).max(1);
        let idx = abs_line.saturating_sub(self.dropped) as usize;
        let start = history.saturating_sub(self.view_offset);
        let margin = usize::from(rows > 4);
        if idx >= start + margin && idx < start + rows - margin {
            return;
        }
        let desired_start = idx.saturating_sub(rows / 2).min(history);
        self.set_view(history.saturating_sub(desired_start));
    }

    /// Updates visible search highlights; only marks the frame dirty when highlights actually change.
    pub fn set_search_highlights(&mut self, matches: Vec<SearchMatch>, active: Option<usize>) {
        if self.search_highlights == matches && self.search_active == active {
            return;
        }
        self.search_highlights = matches;
        self.search_active = active;
        self.damage_all = true;
    }

    pub fn clear_search_highlights(&mut self) {
        if !self.search_highlights.is_empty() || self.search_active.is_some() {
            self.search_highlights.clear();
            self.search_active = None;
            self.damage_all = true;
        }
    }

    /// Searches scrollback and visible screen for `query`, joining soft-wrapped logical lines.
    pub fn search(&mut self, query: &str, case_sensitive: bool) -> Vec<SearchMatch> {
        self.materialize_screen();
        if query.is_empty() || self.cols == 0 || self.rows == 0 {
            return Vec::new();
        }
        let needle = if case_sensitive {
            query.to_owned()
        } else {
            query.to_lowercase()
        };
        if needle.is_empty() {
            return Vec::new();
        }

        let history = self.scrollback.len();
        let mut results = Vec::new();
        let mut haystack = String::new();
        let mut byte_pos: Vec<((u16, u64), (u16, u64))> = Vec::new();
        let mut group: Vec<(u64, &[Cell], bool)> = Vec::new();

        let flush_group = |group: &mut Vec<(u64, &[Cell], bool)>,
                           haystack: &mut String,
                           byte_pos: &mut Vec<((u16, u64), (u16, u64))>,
                           results: &mut Vec<SearchMatch>| {
            if group.is_empty() || results.len() >= MAX_SEARCH_MATCHES {
                group.clear();
                return;
            }
            haystack.clear();
            byte_pos.clear();
            let last_idx = group.len() - 1;
            for (gi, &(abs_line, cells, _)) in group.iter().enumerate() {
                let mut end = cells.len();
                if gi == last_idx {
                    while end > 0 && is_blank_cell(cells[end - 1]) {
                        end -= 1;
                    }
                }
                for (col_idx, cell) in cells[..end].iter().enumerate() {
                    if cell.flags & SPACER != 0 {
                        continue;
                    }
                    let start_cell = (col_idx as u16, abs_line);
                    let end_col = if cell.flags & WIDE != 0 {
                        (col_idx + 1).min(cells.len().saturating_sub(1)) as u16
                    } else {
                        col_idx as u16
                    };
                    let end_cell = (end_col, abs_line);
                    let ch = if is_blank_cell(*cell) {
                        ' '
                    } else if let Some(c) = char::from_u32(cell.cp) {
                        c
                    } else {
                        continue;
                    };
                    let mut push_ch = |out_ch: char| {
                        let before = haystack.len();
                        haystack.push(out_ch);
                        let added = haystack.len() - before;
                        byte_pos.resize(byte_pos.len() + added, (start_cell, end_cell));
                    };
                    if case_sensitive {
                        push_ch(ch);
                    } else {
                        for lc in ch.to_lowercase() {
                            push_ch(lc);
                        }
                    }
                }
            }
            if !haystack.is_empty() {
                for (byte_start, matched) in haystack.match_indices(&needle) {
                    if results.len() >= MAX_SEARCH_MATCHES {
                        break;
                    }
                    let last_byte = byte_start + matched.len() - 1;
                    results.push(SearchMatch {
                        start: byte_pos[byte_start].0,
                        end: byte_pos[last_byte].1,
                    });
                }
            }
            group.clear();
        };

        if self.alt_on {
            let base = self.dropped + history as u64;
            for (row, line) in self.alt.lines.iter().enumerate() {
                let abs_line = base + row as u64;
                let wrapped = line.wrapped && row + 1 < self.alt.lines.len();
                group.push((abs_line, &line.cells, wrapped));
                if !wrapped {
                    flush_group(&mut group, &mut haystack, &mut byte_pos, &mut results);
                    if results.len() >= MAX_SEARCH_MATCHES {
                        return results;
                    }
                }
            }
        } else {
            for (idx, line) in self.scrollback.iter().enumerate() {
                let abs_line = self.dropped + idx as u64;
                group.push((abs_line, &line.cells, line.wrapped));
                if !line.wrapped {
                    flush_group(&mut group, &mut haystack, &mut byte_pos, &mut results);
                    if results.len() >= MAX_SEARCH_MATCHES {
                        return results;
                    }
                }
            }
            let base = self.dropped + history as u64;
            for (row, line) in self.primary.lines.iter().enumerate() {
                let abs_line = base + row as u64;
                let wrapped = line.wrapped && row + 1 < self.primary.lines.len();
                group.push((abs_line, &line.cells, wrapped));
                if !wrapped {
                    flush_group(&mut group, &mut haystack, &mut byte_pos, &mut results);
                    if results.len() >= MAX_SEARCH_MATCHES {
                        return results;
                    }
                }
            }
        }
        flush_group(&mut group, &mut haystack, &mut byte_pos, &mut results);
        results
    }

    /// Thumb top and height, as fractions of the track. With no history the thumb
    /// fills the track, so the bar stays on screen.
    pub fn scroll_metrics(&self) -> (f32, f32) {
        let history = self.scrollback.len();
        // With nothing to scroll, or while the program takes the wheel for its own
        // view, this history says nothing about what is left to read. No thumb is drawn.
        let app_scrolls = self.mouse_enabled() || (self.alt_on && self.alt_scroll);
        if history == 0 || (app_scrolls && self.view_offset == 0) {
            return (0.0, 0.0);
        }
        let rows = usize::from(self.rows).max(1);
        let total = history + rows;
        let height = (rows as f32 / total as f32).clamp(0.08, 1.0);
        let start = total - self.view_offset.min(history) - rows;
        let top = (start as f32 / total as f32).min(1.0 - height);
        (top, height)
    }

    fn set_view(&mut self, next: usize) {
        if next != self.view_offset {
            self.view_offset = next;
            self.damage_all = true;
        }
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        let cols = cols.max(1);
        let rows = rows.max(1);
        if cols == self.cols && rows == self.rows {
            return;
        }
        let blank = self.blank();
        resize_screen(&mut self.primary, cols, rows, blank);
        resize_screen(&mut self.alt, cols, rows, blank);
        self.cols = cols;
        self.rows = rows;
        self.scroll_top = 0;
        self.scroll_bot = rows - 1;
        self.cursor.row = self.cursor.row.min(rows - 1);
        self.cursor.col = self.cursor.col.min(cols - 1);
        self.saved.row = self.saved.row.min(rows - 1);
        self.saved.col = self.saved.col.min(cols - 1);
        self.primary_cursor.row = self.primary_cursor.row.min(rows - 1);
        self.primary_cursor.col = self.primary_cursor.col.min(cols - 1);
        self.pending_wrap = false;
        resize_tab_stops(&mut self.tab_stops, cols);
        self.dirty = vec![true; usize::from(rows)];
        self.damage_all = true;
        self.view_offset = 0;
    }

    pub fn snapshot(&mut self) -> Snapshot {
        let mut out = Snapshot::default();
        self.snapshot_into(&mut out);
        out
    }

    /// Populates `out` with the visible frame, reusing its existing `Vec` capacities.
    pub fn snapshot_into(&mut self, out: &mut Snapshot) {
        let title_changed = self.title_dirty;
        self.title_dirty = false;
        out.cells.clear();
        for (_, mut row) in out.rows_dirty.drain(..) {
            row.clear();
            if out.row_pool.len() < 256 {
                out.row_pool.push(row);
            }
        }
        out.images.clear();
        out.copy_blocks.clear();
        out.title.clear();
        if self.suspend {
            out.cols = self.cols;
            out.rows = self.rows;
            out.full = false;
            out.cursor = None;
            out.composer = None;
            out.voice_composer = None;
            out.voice_composer_band = None;
            if title_changed {
                out.title.push_str(&self.title);
            }
            out.title_changed = title_changed;
            out.suspended = true;
            out.changed = true;
            out.content_changed = false;
            out.scroll_top = 0.0;
            out.scroll_h = 0.0;
            out.view_top = self.view_top();
            out.scrolled_up = false;
            return;
        }

        let show_history = self.view_offset > 0;
        self.materialize_screen();
        let cursor = (self.cursor_visible && !show_history).then_some((self.cursor.col, self.cursor.row));
        let mut full = self.damage_all || show_history;
        let mut dirty_count = 0usize;
        if !full {
            for &dirty in &self.dirty {
                if dirty {
                    dirty_count += 1;
                }
            }
            if dirty_count * 2 >= usize::from(self.rows) {
                full = true;
            }
        }
        let content_changed = self.damage_all || if show_history {
            self.dirty.iter().any(|flag| *flag)
        } else {
            dirty_count > 0
        };
        let cols = usize::from(self.cols);
        if full {
            let needed = cols * usize::from(self.rows);
            if out.cells.capacity() < needed {
                out.cells.reserve(needed - out.cells.len());
            }
            for row in 0..self.rows {
                self.append_visible(row, &mut out.cells);
            }
        } else if dirty_count > 0 {
            out.rows_dirty.reserve(dirty_count.saturating_sub(out.rows_dirty.capacity()));
            for (row, &dirty) in self.dirty.iter().enumerate() {
                if dirty {
                    let mut line = out.row_pool.pop().unwrap_or_else(|| Vec::with_capacity(cols));
                    line.clear();
                    self.append_visible(row as u16, &mut line);
                    out.rows_dirty.push((row as u16, line));
                }
            }
        }
        if !show_history {
            out.images.extend(self.screen().graphics.placements.iter().cloned());
        }
        let changed = full
            || !out.rows_dirty.is_empty()
            || title_changed
            || self.graphics_dirty
            || cursor != self.last_snapshot_cursor;
        let (scroll_top, scroll_h) = self.scroll_metrics();
        self.last_snapshot_cursor = cursor;
        self.damage_all = false;
        self.graphics_dirty = false;
        self.dirty.fill(false);
        out.cols = self.cols;
        out.rows = self.rows;
        out.full = full;
        out.cursor = cursor;
        let composer = self.codex_composer();
        let prompt_bands = self.prompt_composer_bands();
        out.composer = composer;
        out.voice_composer = prompt_bands.map(|(_, anchor)| anchor);
        out.voice_composer_band = prompt_bands.map(|(band, _)| band);
        if self.copy_blocks_enabled {
            let copy_composer = composer.or(out.voice_composer_band);
            out.copy_blocks.extend(self.detect_visible_copy_blocks(copy_composer));
        }
        if title_changed {
            out.title.push_str(&self.title);
        }
        out.title_changed = title_changed;
        out.suspended = false;
        out.changed = changed;
        out.content_changed = content_changed;
        out.scroll_top = scroll_top;
        out.scroll_h = scroll_h;
        out.view_top = self.view_top();
        out.scrolled_up = show_history;
    }

    /// Address or file path covering this cell of the visible screen.
    /// A trailing `:line` or `:line:column` stays clickable, and the returned path omits it.
    /// Follows OSC 8 hyperlinks, soft-wrapped logical lines, and TUI-wrapped multi-line URLs.
    pub fn link_at(&mut self, row: u16, col: u16) -> Option<String> {
        if row >= self.rows || col >= self.cols {
            return None;
        }
        self.materialize_screen();
        let target = self.visible_index(row);
        let line = self.line_at(target)?;
        if let Some(uri) = line.link_at(col) {
            return classify_osc8(uri);
        }
        let (first, last) = self.soft_wrapped_span(target);
        if first < last {
            let mut combined = Vec::new();
            let mut target_col = None;
            for idx in first..=last {
                let Some(part) = self.line_at(idx) else {
                    return None;
                };
                let mut slice = part.cells.as_slice();
                if idx < last && slice.last().is_some_and(|cell| cell.is_empty()) {
                    slice = &slice[..slice.len() - 1];
                }
                if idx == target {
                    let col = usize::from(col);
                    if col >= slice.len() {
                        return None;
                    }
                    target_col = Some(combined.len() + col);
                }
                combined.extend_from_slice(slice);
            }
            return target_col.and_then(|offset| url_covering(&combined, offset));
        }
        if let Some(url) = self.hard_wrapped_url_at(target, usize::from(col)) {
            return Some(url);
        }
        url_covering(&line.cells, usize::from(col))
    }

    fn total_lines(&self) -> usize {
        self.scrollback.len() + usize::from(self.rows)
    }

    fn visible_index(&self, row: u16) -> usize {
        let history = self.scrollback.len();
        let start = history.saturating_sub(self.view_offset);
        start + usize::from(row)
    }

    fn line_at(&self, index: usize) -> Option<&Line> {
        let history = self.scrollback.len();
        if index < history {
            self.scrollback.get(index)
        } else {
            self.screen().lines.get(index - history)
        }
    }

    fn soft_wrapped_span(&self, target: usize) -> (usize, usize) {
        let mut first = target;
        let min_first = target.saturating_sub(MAX_LINK_WRAP_LINES);
        while first > min_first {
            if self.line_at(first - 1).is_some_and(|line| line.wrapped) {
                first -= 1;
            } else {
                break;
            }
        }
        let total = self.total_lines();
        let max_last = (target + MAX_LINK_WRAP_LINES).min(total.saturating_sub(1));
        let mut last = target;
        while last < max_last {
            if self.line_at(last).is_some_and(|line| line.wrapped) {
                last += 1;
            } else {
                break;
            }
        }
        (first, last)
    }

    /// Reconstructs a multi-line `http://` / `https://` URL wrapped explicitly by a TUI
    /// (with cursor moves or newlines rather than terminal autowrap), including indented
    /// or box-bordered layouts.
    fn hard_wrapped_url_at(&self, target: usize, col: usize) -> Option<String> {
        let target_line = self.line_at(target)?;
        let (_, hovered_ch) = cell_char_at(&target_line.cells, col)?;
        if is_link_delim(hovered_ch) || is_vertical_border(target_line.cells[col]) {
            return None;
        }
        let left_border = (0..col)
            .rev()
            .find(|&c| is_vertical_border(target_line.cells[c]))
            .map(|c| (c, target_line.cells[c].cp));
        let right_border = ((col + 1)..target_line.cells.len())
            .find(|&c| is_vertical_border(target_line.cells[c]))
            .map(|c| (c, target_line.cells[c].cp));
        let region_lo = left_border.map_or(0, |(c, _)| c + 1);
        let region_hi = right_border.map_or(target_line.cells.len(), |(c, _)| c);
        if region_hi <= region_lo + 8 {
            return None;
        }

        let target_frame = frame_slice(target_line, region_lo, region_hi, left_border, right_border)?;
        if col < target_frame.start_abs || col >= target_frame.end_abs {
            return None;
        }
        let (tok_start, tok_end) =
            token_covering_col(&target_line.cells, target_frame.start_abs, target_frame.end_abs, col)?;
        let tok_text = token_text(&target_line.cells, tok_start, tok_end);

        let (start_idx, url_start_abs) = if starts_with_scheme(&tok_text) && tok_end == target_frame.end_abs {
            (target, tok_start)
        } else if is_scheme_prefix(&tok_text) && tok_end == target_frame.end_abs {
            let next_line = self.line_at(target + 1)?;
            let next_frame = frame_slice(next_line, region_lo, region_hi, left_border, right_border)?;
            let next_tok_end = leading_token_end(&next_line.cells, next_frame.start_abs, next_frame.end_abs)?;
            let next_head = token_text(&next_line.cells, next_frame.start_abs, next_tok_end);
            if starts_with_scheme(&format!("{tok_text}{next_head}")) {
                (target, tok_start)
            } else {
                return None;
            }
        } else if tok_start == target_frame.start_abs && !starts_with_scheme(&tok_text) {
            let cont_indent = target_frame.indent;
            let mut cur = target;
            let mut cur_head = tok_text;
            let mut found = None;
            while cur > 0 && target - cur < MAX_LINK_WRAP_LINES {
                let prev_idx = cur - 1;
                let Some(prev_line) = self.line_at(prev_idx) else {
                    break;
                };
                if prev_line.wrapped {
                    break;
                }
                let Some(prev_frame) =
                    frame_slice(prev_line, region_lo, region_hi, left_border, right_border)
                else {
                    break;
                };
                let Some(prev_tok_start) =
                    trailing_token_start(&prev_line.cells, prev_frame.start_abs, prev_frame.end_abs)
                else {
                    break;
                };
                let prev_tail = token_text(&prev_line.cells, prev_tok_start, prev_frame.end_abs);
                let starts_here = starts_with_scheme(&prev_tail)
                    || (is_scheme_prefix(&prev_tail)
                        && starts_with_scheme(&format!("{prev_tail}{cur_head}")));
                if starts_here {
                    let indent_ok =
                        region_lo + cont_indent <= prev_tok_start || prev_frame.indent == cont_indent;
                    if indent_ok {
                        found = Some((prev_idx, prev_tok_start));
                    }
                    break;
                }
                if prev_frame.indent == cont_indent && prev_tok_start == prev_frame.start_abs {
                    cur_head = prev_tail;
                    cur = prev_idx;
                } else {
                    break;
                }
            }
            found?
        } else {
            return None;
        };

        let start_line = self.line_at(start_idx)?;
        if start_line.wrapped {
            return None;
        }
        let start_frame = frame_slice(start_line, region_lo, region_hi, left_border, right_border)?;
        let mut wrap_col = start_frame.content_end;

        let second_idx = start_idx + 1;
        let second_line = self.line_at(second_idx)?;
        let second_frame = frame_slice(second_line, region_lo, region_hi, left_border, right_border)?;
        let cont_indent = second_frame.indent;
        if !(region_lo + cont_indent <= url_start_abs || start_frame.indent == cont_indent) {
            return None;
        }
        let mut last_tok_end =
            leading_token_end(&second_line.cells, second_frame.start_abs, second_frame.end_abs)?;
        let second_head = token_text(&second_line.cells, second_frame.start_abs, last_tok_end);
        if starts_with_scheme(&second_head) {
            return None;
        }
        if last_tok_end == second_frame.end_abs && second_frame.content_end > wrap_col {
            wrap_col = second_frame.content_end;
        }

        let mut frames = vec![(start_idx, start_frame), (second_idx, second_frame)];
        while frames.len() <= MAX_LINK_WRAP_LINES {
            let (cur_idx, cur_frame) = *frames.last().expect("non-empty");
            let Some(cur_line) = self.line_at(cur_idx) else {
                break;
            };
            let next_idx = cur_idx + 1;
            let Some(next_line) = self.line_at(next_idx) else {
                break;
            };
            let Some(next_frame) =
                frame_slice(next_line, region_lo, region_hi, left_border, right_border)
            else {
                break;
            };
            if last_tok_end != cur_frame.end_abs
                || cur_line.wrapped
                || next_frame.indent != cont_indent
            {
                break;
            }
            let Some(next_tok_end) =
                leading_token_end(&next_line.cells, next_frame.start_abs, next_frame.end_abs)
            else {
                break;
            };
            let next_head = token_text(&next_line.cells, next_frame.start_abs, next_tok_end);
            if starts_with_scheme(&next_head) {
                break;
            }
            let reached_wrap = cur_frame.content_end.abs_diff(wrap_col) <= 2
                || broke_at_url_sep(cur_line, cur_frame, &next_head, wrap_col);
            if !reached_wrap {
                break;
            }
            if next_tok_end == next_frame.end_abs && next_frame.content_end > wrap_col {
                wrap_col = next_frame.content_end;
            }
            frames.push((next_idx, next_frame));
            last_tok_end = next_tok_end;
        }

        let end_idx = frames.last()?.0;
        if target < start_idx || target > end_idx {
            return None;
        }

        // Verify the hovered column lies inside the URL span on `target`.
        let hovered_in_url = if target == start_idx {
            col >= url_start_abs && col < start_frame.end_abs
        } else if target == end_idx {
            let end_frame = frames.last()?.1;
            col >= end_frame.start_abs && col < last_tok_end
        } else {
            let mid_frame = frames[target - start_idx].1;
            col >= mid_frame.start_abs && col < mid_frame.end_abs
        };
        if !hovered_in_url {
            return None;
        }

        // Anti-false-positive wrap margin check: all wrapped lines must reach the wrap margin
        // (or break at a URL separator where the next segment did not fit), and that margin must
        // either reach the region edge or repeat across 3+ lines.
        let wrapped_lines = &frames[..frames.len() - 1];
        for (pos, &(idx, frame)) in wrapped_lines.iter().enumerate() {
            if frame.content_end.abs_diff(wrap_col) <= 2 {
                continue;
            }
            let cur_line = self.line_at(idx)?;
            let (next_idx, next_frame) = frames[pos + 1];
            let next_line = self.line_at(next_idx)?;
            let next_end = if pos + 1 == frames.len() - 1 {
                last_tok_end
            } else {
                next_frame.end_abs
            };
            let next_head = token_text(&next_line.cells, next_frame.start_abs, next_end);
            if !broke_at_url_sep(cur_line, frame, &next_head, wrap_col) {
                return None;
            }
        }
        let tail_tok_end_rel = last_tok_end.saturating_sub(region_lo);
        if tail_tok_end_rel > wrap_col + 2 {
            return None;
        }
        let region_width = region_hi - region_lo;
        let hits_edge = if right_border.is_some() {
            wrap_col + cont_indent.min(4) + 2 >= region_width
        } else if cont_indent == 0 {
            wrap_col + 1 >= region_width
        } else {
            wrap_col + cont_indent + 2 >= region_width
        };
        let repeated_column = frames.len() >= 3
            && wrap_col.saturating_sub(cont_indent) >= 40
            && wrapped_lines
                .iter()
                .filter(|(_, frame)| frame.content_end.abs_diff(wrap_col) <= 1)
                .count()
                >= 2;
        if !hits_edge && !repeated_column {
            return None;
        }

        let mut joined = String::new();
        for (pos, &(idx, frame)) in frames.iter().enumerate() {
            let line = self.line_at(idx)?;
            let from = if pos == 0 { url_start_abs } else { frame.start_abs };
            let to = if pos + 1 == frames.len() { last_tok_end } else { frame.end_abs };
            joined.push_str(&token_text(&line.cells, from, to));
        }
        classify_link(&joined).filter(|url| starts_with_scheme(url))
    }

    /// Text between two absolute positions `(col, line)`, in reading order.
    /// Lines come from the history or the screen, wherever they are now. Trailing spaces are dropped.
    pub fn selected_text(&self, anchor: (u16, u64), focus: (u16, u64)) -> String {
        let last_col = self.cols.max(1) - 1;
        let (lo, hi) = if (anchor.1, anchor.0) <= (focus.1, focus.0) { (anchor, focus) } else { (focus, anchor) };
        let mut lines = Vec::new();
        let mut cells = Vec::with_capacity(usize::from(self.cols));
        for line in lo.1..=hi.1 {
            let from = if line == lo.1 { lo.0.min(last_col) } else { 0 };
            let to = if line == hi.1 { hi.0.min(last_col) } else { last_col };
            cells.clear();
            self.append_line(line, &mut cells);
            let mut text = String::new();
            for glyph in glyphs(&cells) {
                if glyph.end < from || glyph.start > to {
                    continue;
                }
                text.push(glyph.ch);
            }
            while text.ends_with(' ') {
                text.pop();
            }
            lines.push(text);
        }
        lines.join("\n")
    }

    /// Smart-unwrapped text between two absolute positions `(col, line)` for clipboard copying.
    /// Joins terminal soft-wraps, strips shared box/quote chrome, and reflows TUI hard-wrapped
    /// prose paragraphs while preserving code, lists, headings, and intentional line breaks.
    pub fn selected_text_smart(&self, anchor: (u16, u64), focus: (u16, u64)) -> String {
        let last_col = self.cols.max(1) - 1;
        let cols_usize = usize::from(self.cols.max(1));
        let (lo, hi) = if (anchor.1, anchor.0) <= (focus.1, focus.0) { (anchor, focus) } else { (focus, anchor) };
        let mut raw_lines = Vec::with_capacity((hi.1 - lo.1 + 1) as usize);
        let mut cells = Vec::with_capacity(cols_usize);
        for line in lo.1..=hi.1 {
            let from = if line == lo.1 { lo.0.min(last_col) } else { 0 };
            let to = if line == hi.1 { hi.0.min(last_col) } else { last_col };
            cells.clear();
            let wrapped = self.append_line_wrapped(line, &mut cells);
            let soft_wrapped = wrapped && line < hi.1 && to == last_col;
            let mut text = String::new();
            let mut slice_len = cells.len();
            // Drop the trailing padding cell inserted before a wide glyph that wrapped to the next line.
            if soft_wrapped && slice_len > 0 && cells[slice_len - 1].is_empty() {
                slice_len -= 1;
            }
            for glyph in glyphs(&cells[..slice_len]) {
                if glyph.end < from || glyph.start > to {
                    continue;
                }
                text.push(glyph.ch);
            }
            if !soft_wrapped {
                while text.ends_with(' ') {
                    text.pop();
                }
            }
            let (indent, content_end) = full_line_metrics(&cells);
            raw_lines.push(RawLine {
                text,
                soft_wrapped,
                indent,
                content_end,
                region_width: cols_usize,
                partial_start: line == lo.1 && from > 0,
            });
        }
        smart_unwrap(&raw_lines, false)
    }

    /// Enables or disables copyable block detection (only active while an AI CLI agent owns the tab).
    /// Returns `true` when the state changed.
    pub fn set_copy_blocks_enabled(&mut self, enabled: bool) -> bool {
        if self.copy_blocks_enabled == enabled {
            return false;
        }
        self.copy_blocks_enabled = enabled;
        true
    }

    /// Updates the cached transcript blocks for this tab's active AI agent.
    /// Returns `true` when the list changed.
    pub fn set_transcript_blocks(&mut self, blocks: Arc<Vec<TranscriptBlock>>) -> bool {
        if Arc::ptr_eq(&self.transcript_blocks, &blocks) {
            return false;
        }
        if *self.transcript_blocks == *blocks {
            self.transcript_blocks = blocks;
            return false;
        }
        self.transcript_blocks = blocks;
        true
    }

    /// Detects visually delimited and transcript-matched copyable blocks on the current viewport.
    pub fn visible_copy_blocks(&mut self) -> Vec<CopyBlock> {
        if !self.copy_blocks_enabled {
            return Vec::new();
        }
        self.materialize_screen();
        let copy_composer = self
            .codex_composer()
            .or_else(|| self.prompt_composer_bands().map(|(band, _)| band));
        self.detect_visible_copy_blocks(copy_composer)
    }

    fn detect_visible_copy_blocks(&self, composer: Option<[u16; 4]>) -> Vec<CopyBlock> {
        if self.suspend || !self.copy_blocks_enabled {
            return Vec::new();
        }
        let history = self.scrollback.len();
        let vis_start = history.saturating_sub(self.view_offset);
        let total = self.total_lines();
        let cursor = (self.cursor_visible && self.view_offset == 0).then_some((self.cursor.col, self.cursor.row));
        detect_blocks(
            vis_start,
            total,
            self.dropped,
            self.cols,
            self.rows,
            self.default_fg.pack(),
            self.default_bg.pack(),
            composer,
            cursor,
            &self.transcript_blocks,
            |idx| {
                self.line_at(idx).map(|line| LineView {
                    cells: &line.cells,
                    wrapped: line.wrapped,
                })
            },
            |idx| self.cached_norm(idx),
        )
    }

    fn cached_norm(&self, index: usize) -> Arc<str> {
        let Some(line) = self.line_at(index) else {
            return crate::copy::empty_signature();
        };
        crate::copy::line_signature(&line.cells)
    }

    /// Extracts clean, clipboard-ready text for a detected [`CopyBlock`].
    /// Transcript-matched blocks return the exact original unwrapped text; grid-detected blocks
    /// strip borders/fences/quote gutters and apply smart reflow for prose.
    pub fn copy_block_text(&mut self, block: &CopyBlock) -> String {
        self.materialize_screen();
        if let Some(idx) = block.transcript_index
            && let Some(tb) = self.transcript_blocks.get(usize::from(idx))
        {
            return tb.content.clone();
        }
        let (mut start_line, mut end_line) = block.lines;
        if matches!(block.kind, BlockKind::Boxed | BlockKind::Fenced | BlockKind::Ruled) {
            if end_line <= start_line + 1 {
                return String::new();
            }
            start_line += 1;
            end_line -= 1;
        }
        let from = block.inner_cols.0.min(self.cols.saturating_sub(1));
        let to_excl = block.inner_cols.1.min(self.cols);
        if to_excl <= from {
            return String::new();
        }
        let to = to_excl - 1;
        let region_width = usize::from(to_excl - from);
        let mut raw_lines = Vec::with_capacity((end_line - start_line + 1) as usize);
        let mut cells = Vec::with_capacity(usize::from(self.cols));

        for line in start_line..=end_line {
            cells.clear();
            let wrapped = self.append_line_wrapped(line, &mut cells);
            let soft_wrapped = wrapped && line < end_line && to == self.cols.saturating_sub(1);
            let mut slice_end = usize::from(to_excl).min(cells.len());
            if soft_wrapped && slice_end > usize::from(from) && cells[slice_end - 1].is_empty() {
                slice_end -= 1;
            }
            let slice = &cells[usize::from(from)..slice_end];
            let mut text = String::new();
            for glyph in glyphs(slice) {
                text.push(glyph.ch);
            }
            if !soft_wrapped {
                while text.ends_with(' ') {
                    text.pop();
                }
            }
            // Skip decorative horizontal divider lines inside boxed cards (`├───┤`).
            if block.kind == BlockKind::Boxed
                && !text.trim().is_empty()
                && text.trim().chars().all(|c| matches!(c, '─' | '═' | '━' | ' '))
            {
                continue;
            }
            let (indent, content_end) = full_line_metrics(slice);
            raw_lines.push(RawLine {
                text,
                soft_wrapped,
                indent,
                content_end,
                region_width,
                partial_start: false,
            });
        }

        // Trim empty padding rows at the top and bottom of the card.
        while raw_lines.first().is_some_and(|l| l.text.trim().is_empty()) {
            raw_lines.remove(0);
        }
        while raw_lines.last().is_some_and(|l| l.text.trim().is_empty()) {
            raw_lines.pop();
        }
        if raw_lines.is_empty() {
            return String::new();
        }
        smart_unwrap(&raw_lines, block.is_code)
    }

    /// Plain text of the recent viewport and scrollback tail (up to `max_lines` lines), used to
    /// capture on-screen quota summaries (e.g. `agy /usage`) even if they scroll up slightly.
    pub fn recent_text(&self, max_lines: usize) -> String {
        let bottom = self.dropped + (self.scrollback.len() + usize::from(self.rows)).saturating_sub(1) as u64;
        let span = (max_lines.max(usize::from(self.rows)) as u64).saturating_sub(1);
        let start = bottom.saturating_sub(span).max(self.dropped);
        let last_col = self.cols.saturating_sub(1);
        self.selected_text((0, start), (last_col, bottom))
    }

    /// Returns the trimmed text currently inside the active prompt composer band (with the leading
    /// prompt glyph stripped), or `Some("")` for an empty composer, or `None` when no composer is visible.
    pub fn composer_prompt_text(&self) -> Option<String> {
        let ([left, top, right, bottom], _) = self.prompt_composer_bands()?;
        let screen = self.screen();
        let mut out = String::new();
        let mut saw_content_row = false;
        for row in top..bottom {
            let line = &screen.lines[usize::from(row)];
            let end = usize::from(right).min(line.cells.len());
            let start = usize::from(left).min(end);
            let mut row_text = String::with_capacity(end.saturating_sub(start));
            for cell in &line.cells[start..end] {
                if cell.flags & SPACER != 0 {
                    continue;
                }
                if is_blank_cell(*cell) {
                    row_text.push(' ');
                } else if let Some(ch) = char::from_u32(cell.cp) {
                    row_text.push(ch);
                }
            }
            let mut trimmed = row_text.trim();
            if trimmed.is_empty() {
                continue;
            }
            if !saw_content_row {
                if let Some(first) = trimmed.chars().next()
                    && matches!(first, '❯' | '>' | '›' | '⟩' | '❱' | '»')
                {
                    trimmed = trimmed[first.len_utf8()..].trim_start();
                }
                saw_content_row = true;
            }
            if trimmed.is_empty() {
                continue;
            }
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(trimmed);
        }
        Some(out)
    }

    /// Returns true when the bottom 4 visible rows indicate that an AI CLI voice session is
    /// still actively recording or transcribing (so push-to-talk auto-submit waits cleanly).
    pub fn voice_ui_busy(&self) -> bool {
        if self.rows == 0 || self.cols == 0 {
            return false;
        }
        let bottom = self.dropped + (self.scrollback.len() + usize::from(self.rows)).saturating_sub(1) as u64;
        let start = bottom.saturating_sub(3).max(self.dropped);
        let last_col = self.cols.saturating_sub(1);
        let tail = self.selected_text((0, start), (last_col, bottom)).to_ascii_lowercase();
        [
            "recording",
            "listening",
            "transcribing",
            "processing",
            "finalizing",
            "gravando",
            "transcrevendo",
        ]
        .iter()
        .any(|needle| tail.contains(needle))
    }

    /// Monotonic-ish stamp covering cell content, cursor position/visibility, and alt-screen state.
    pub fn remote_stamp(&self) -> u64 {
        let mut h = self.content_stamp();
        h = h.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ u64::from(self.cursor.col);
        h = h.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ u64::from(self.cursor.row);
        h = h.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ u64::from(self.cursor_visible);
        h = h.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ u64::from(self.alt_on);
        h
    }

    /// Renders the real parsed `Term` grid as compact, XSS-safe HTML for the Mobile PWA.
    /// Never leaks raw APC/Kitty graphics, DCS, or OSC escape payloads.
    pub fn render_remote_html(&self, max_scrollback: usize) -> String {
        let default_fg = self.default_fg.pack();
        let default_bg = self.default_bg.pack();
        let mut out = String::with_capacity(usize::from(self.rows) * 64);

        let sb_start = if self.alt_on {
            self.scrollback.len()
        } else {
            self.scrollback.len().saturating_sub(max_scrollback)
        };
        let total_sb = self.scrollback.len() - sb_start;
        let total_rows = total_sb + usize::from(self.rows);
        let cur_row = self.cursor_visible.then_some(total_sb + usize::from(self.cursor.row));
        let cur_col = usize::from(self.cursor.col);

        let mut line_idx = 0usize;
        let write_row = |out: &mut String, cells: &[Cell], row_idx: usize, last_row: bool| {
            let is_cur_row = cur_row == Some(row_idx);
            let mut end = cells.len();
            while end > 0 {
                let c = cells[end - 1];
                let empty = c.is_empty() && c.bg == default_bg && (c.flags & (REVERSE | UNDERLINE)) == 0;
                if empty && !(is_cur_row && end - 1 == cur_col) {
                    end -= 1;
                } else {
                    break;
                }
            }

            #[derive(Clone, Copy, PartialEq, Eq)]
            struct RunStyle {
                fg: u32,
                bg: u32,
                bold: bool,
                dim: bool,
                italic: bool,
                underline: bool,
                cursor: bool,
            }

            let mut active: Option<RunStyle> = None;
            let flush_close = |out: &mut String, active: &mut Option<RunStyle>| {
                if active.take().is_some() {
                    out.push_str("</span>");
                }
            };

            for (col, cell) in cells.iter().take(end).enumerate() {
                if (cell.flags & SPACER) != 0 {
                    continue;
                }
                let is_cur = is_cur_row && col == cur_col;
                let (mut fg, mut bg) = if (cell.flags & REVERSE) != 0 {
                    (cell.bg, cell.fg)
                } else {
                    (cell.fg, cell.bg)
                };
                if is_cur {
                    fg = default_fg;
                    bg = default_bg;
                }
                let style = RunStyle {
                    fg,
                    bg,
                    bold: (cell.flags & BOLD) != 0,
                    dim: (cell.flags & DIM) != 0,
                    italic: (cell.flags & ITALIC) != 0,
                    underline: (cell.flags & UNDERLINE) != 0,
                    cursor: is_cur,
                };
                let has_style = style.cursor
                    || style.fg != default_fg
                    || style.bg != default_bg
                    || style.bold
                    || style.dim
                    || style.italic
                    || style.underline;
                let desired = has_style.then_some(style);
                if active != desired {
                    flush_close(out, &mut active);
                    if let Some(st) = desired {
                        if st.cursor {
                            out.push_str(r#"<span class="cur">"#);
                        } else {
                            out.push_str(r#"<span style=""#);
                            if st.fg != default_fg {
                                push_hex_prop(out, "color:", st.fg);
                            }
                            if st.bg != default_bg {
                                push_hex_prop(out, "background:", st.bg);
                            }
                            if st.bold {
                                out.push_str("font-weight:700;");
                            }
                            if st.dim {
                                out.push_str("opacity:0.7;");
                            }
                            if st.italic {
                                out.push_str("font-style:italic;");
                            }
                            if st.underline {
                                out.push_str("text-decoration:underline;");
                            }
                            out.push_str(r#"">"#);
                        }
                        active = Some(st);
                    }
                }
                let ch = if cell.cp == 0 {
                    ' '
                } else {
                    char::from_u32(cell.cp).unwrap_or(' ')
                };
                match ch {
                    '&' => out.push_str("&amp;"),
                    '<' => out.push_str("&lt;"),
                    '>' => out.push_str("&gt;"),
                    '"' => out.push_str("&quot;"),
                    _ => out.push(ch),
                }
            }
            flush_close(out, &mut active);
            if !last_row {
                out.push('\n');
            }
        };

        if !self.alt_on {
            for sb_line in self.scrollback.iter().skip(sb_start) {
                write_row(&mut out, &sb_line.cells, line_idx, line_idx + 1 == total_rows);
                line_idx += 1;
            }
        }
        for screen_line in &self.screen().lines {
            write_row(&mut out, &screen_line.cells, line_idx, line_idx + 1 == total_rows);
            line_idx += 1;
        }
        out
    }

    /// The word under this cell, or the cell itself when it is not part of a word.
    pub fn word_span(&self, col: u16, row: u16) -> ((u16, u16), (u16, u16)) {
        let glyphs = self.glyphs(row);
        let Some(index) = glyphs.iter().position(|glyph| glyph.start <= col && col <= glyph.end) else {
            return ((col, row), (col, row));
        };
        if !is_word(glyphs[index].ch) {
            let glyph = &glyphs[index];
            return ((glyph.start, row), (glyph.end, row));
        }
        let mut from = index;
        let mut to = index;
        while from > 0 && is_word(glyphs[from - 1].ch) {
            from -= 1;
        }
        while to + 1 < glyphs.len() && is_word(glyphs[to + 1].ch) {
            to += 1;
        }
        ((glyphs[from].start, row), (glyphs[to].end, row))
    }

    fn glyphs(&self, row: u16) -> Vec<Glyph> {
        let mut cells = Vec::new();
        self.append_visible(row, &mut cells);
        glyphs(&cells)
    }

    /// Cells of an absolute line. A line that was trimmed or lies past the screen reads blank.
    fn append_line(&self, line: u64, dst: &mut Vec<Cell>) {
        let _ = self.append_line_wrapped(line, dst);
    }

    fn append_line_wrapped(&self, line: u64, dst: &mut Vec<Cell>) -> bool {
        let cols = usize::from(self.cols);
        let blank = Cell::blank(self.default_fg.pack(), self.default_bg.pack());
        let history = self.scrollback.len();
        let index = line.checked_sub(self.dropped).and_then(|index| usize::try_from(index).ok());
        match index {
            Some(index) if index < history => {
                let row = &self.scrollback[index];
                let n = row.cells.len().min(cols);
                dst.extend_from_slice(&row.cells[..n]);
                dst.resize(dst.len() + (cols - n), blank);
                row.wrapped
            }
            Some(index) if index - history < usize::from(self.rows) => {
                let row = &self.screen().lines[index - history];
                dst.extend_from_slice(&row.cells);
                row.wrapped
            }
            _ => {
                dst.resize(dst.len() + cols, blank);
                false
            }
        }
    }

    fn append_visible(&self, row: u16, dst: &mut Vec<Cell>) {
        let cols = usize::from(self.cols);
        let row_start = dst.len();
        if self.view_offset == 0 {
            dst.extend_from_slice(&self.screen().lines[usize::from(row)].cells);
        } else {
            let blank = Cell::blank(self.default_fg.pack(), self.default_bg.pack());
            let history = self.scrollback.len();
            let total = history + usize::from(self.rows);
            let start = total - self.view_offset - usize::from(self.rows);
            let index = start + usize::from(row);
            if index < history {
                let src = &self.scrollback[index].cells;
                let n = src.len().min(cols);
                dst.extend_from_slice(&src[..n]);
                dst.resize(dst.len() + (cols - n), blank);
            } else {
                let live = (index - history) as u16;
                dst.extend_from_slice(&self.screen().lines[usize::from(live)].cells);
            }
        }
        if !self.search_highlights.is_empty() && cols > 0 {
            let abs_line = if self.alt_on {
                self.dropped + self.scrollback.len() as u64 + u64::from(row)
            } else {
                self.view_top() + u64::from(row)
            };
            let max_col = self.cols.saturating_sub(1);
            let first = self.search_highlights.partition_point(|m| m.end.1 < abs_line);
            for (idx, m) in self.search_highlights.iter().enumerate().skip(first) {
                if m.start.1 > abs_line {
                    break;
                }
                let c0 = if m.start.1 == abs_line { m.start.0 } else { 0 };
                let c1 = if m.end.1 == abs_line { m.end.0.min(max_col) } else { max_col };
                let flag = if self.search_active == Some(idx) {
                    SEARCH_ACTIVE
                } else {
                    SEARCH_MATCH
                };
                for c in c0..=c1 {
                    dst[row_start + usize::from(c)].flags |= flag;
                }
            }
        }
    }

    fn screen(&self) -> &Screen {
        if self.alt_on { &self.alt } else { &self.primary }
    }

    fn screen_mut(&mut self) -> &mut Screen {
        if self.alt_on {
            &mut self.alt
        } else {
            &mut self.primary
        }
    }

    fn blank(&self) -> Cell {
        Cell::blank(self.pen.fg.pack(), self.pen.bg.pack())
    }

    fn mark(&mut self, row: u16) {
        if let Some(flag) = self.dirty.get_mut(usize::from(row)) {
            *flag = true;
        }
        self.touch_content();
    }

    fn cell(&self, row: u16, col: u16) -> Cell {
        self.screen().lines[usize::from(row)].logical(usize::from(col))
    }

    fn write_cell(&mut self, row: u16, col: u16, cell: Cell) {
        let line = &mut self.screen_mut().lines[usize::from(row)];
        let col_i = usize::from(col);
        line.prepare_gap(col_i);
        line.cells[col_i] = cell;
        line.commit_used(col + 1);
        self.mark(row);
    }

    fn materialize_screen(&mut self) {
        for line in &mut self.screen_mut().lines {
            line.materialize();
        }
    }

    fn move_to(&mut self, row: u16, col: u16) {
        self.cursor.row = row.min(self.rows.saturating_sub(1));
        self.cursor.col = col.min(self.cols.saturating_sub(1));
        self.pending_wrap = false;
    }

    pub(crate) fn carriage_return(&mut self) {
        self.cursor.col = 0;
        self.pending_wrap = false;
    }

    pub(crate) fn linefeed(&mut self) {
        let row = usize::from(self.cursor.row);
        self.screen_mut().lines[row].wrapped = false;
        self.linefeed_inner();
    }

    pub(crate) fn linefeed_output(&mut self) {
        self.output_seen = true;
        self.linefeed();
    }

    pub(crate) fn backspace(&mut self) {
        if self.pending_wrap {
            self.pending_wrap = false;
        } else if self.cursor.col > 0 {
            self.cursor.col -= 1;
        }
    }

    pub(crate) fn ring_bell(&mut self) {
        self.bell_pending = true;
    }

    pub(crate) fn tab_step(&mut self) {
        self.tab_forward(1);
    }

    fn wrap_line(&mut self) {
        let row = usize::from(self.cursor.row);
        self.screen_mut().lines[row].wrapped = true;
        self.carriage_return();
        self.linefeed_inner();
    }

    fn linefeed_inner(&mut self) {
        self.pending_wrap = false;
        if self.cursor.row == self.scroll_bot {
            self.scroll_region(self.scroll_top, self.scroll_bot, 1);
        } else if self.cursor.row + 1 < self.rows {
            self.cursor.row += 1;
        }
    }

    fn scroll_region(&mut self, top: u16, bot: u16, lines: i16) {
        if bot < top || lines == 0 {
            return;
        }
        let rows = self.rows;
        self.screen_mut().graphics.scroll(top, bot, lines, rows);
        let height = usize::from(bot - top) + 1;
        let shift = (lines.unsigned_abs() as usize).min(height);
        if shift == 0 {
            return;
        }
        let blank = self.blank();
        let cols = usize::from(self.cols);
        let start = usize::from(top);
        let up = lines > 0;
        if start == 0 && height == usize::from(rows) {
            self.scroll_screen(up, shift, cols, blank);
            self.damage_all = true;
        } else {
            self.scroll_band(start, height, up, shift, cols, blank);
            for row in top..=bot {
                self.mark(row);
            }
        }
    }

    /// Full-screen scroll. The other rows stay where they are; only the row
    /// that leaves the deque is moved.
    fn scroll_screen(&mut self, up: bool, shift: usize, cols: usize, blank: Cell) {
        if up {
            for _ in 0..shift {
                let Some(leaving) = self.screen_mut().lines.pop_front() else {
                    return;
                };
                let fresh = self.alloc_line(cols, blank);
                self.screen_mut().lines.push_back(fresh);
                self.remember(leaving);
            }
        } else {
            for _ in 0..shift {
                let Some(mut line) = self.screen_mut().lines.pop_back() else {
                    return;
                };
                line.fill(blank);
                self.screen_mut().lines.push_front(line);
            }
        }
    }

    /// Scrolls a band that is not the whole screen, such as the region above a status line.
    fn scroll_band(&mut self, start: usize, height: usize, up: bool, shift: usize, cols: usize, blank: Cell) {
        let keep_history = up && start == 0;
        let mut fresh = Vec::new();
        if keep_history {
            fresh.reserve(shift);
            for _ in 0..shift {
                fresh.push(self.alloc_line(cols, blank));
            }
        }
        let mut leaving = Vec::new();
        {
            let lines = self.screen_mut().lines.make_contiguous();
            let band = &mut lines[start..start + height];
            if up {
                if keep_history {
                    for (slot, line) in band[..shift].iter_mut().zip(fresh) {
                        leaving.push(std::mem::replace(slot, line));
                    }
                }
                band.rotate_left(shift);
                if !keep_history {
                    for line in &mut band[height - shift..] {
                        line.fill(blank);
                    }
                }
            } else {
                band.rotate_right(shift);
                for line in &mut band[..shift] {
                    line.fill(blank);
                }
            }
        }
        for line in leaving {
            self.remember(line);
        }
    }

    #[inline(always)]
    fn alloc_line(&mut self, cols: usize, blank: Cell) -> Line {
        if let Some(mut line) = self.line_pool.pop() {
            if line.cells.len() == cols {
                line.fill(blank);
            } else {
                line.cells.clear();
                line.cells.resize(cols, blank);
                line.base_blank = blank;
                line.used = 0;
                line.dirty_until = 0;
                line.wrapped = false;
                line.links.clear();
            }
            line
        } else {
            Line::new(cols, blank)
        }
    }

    fn recycle(&mut self, mut line: Line) {
        if self.line_pool.len() < 128 {
            line.wrapped = false;
            line.links.clear();
            self.line_pool.push(line);
        }
    }

    fn remember(&mut self, mut line: Line) {
        // Scrollback is scanned as a raw grid. A shorter line must not keep the
        // previous row's glyphs in the tail. Equal-width reuse is already clean.
        let zero_blank = line.base_blank.cp == 0 && line.base_blank.flags == 0;
        if !zero_blank || line.used < line.dirty_until {
            line.materialize();
        }
        let used = line.indexed_bound();
        self.pending.push(crate::npu::pack_entry_bounded(&line.cells, used));
        self.scrollback.push_back(line);
        while self.scrollback.len() > MAX_SCROLLBACK {
            if let Some(old) = self.scrollback.pop_front() {
                self.dropped += 1;
                self.recycle(old);
            }
        }
        // A scrolled view is a distance from the live bottom. A new history line
        // would slide that view toward the output unless the distance grows with it.
        if self.view_offset > 0 {
            self.view_offset = (self.view_offset + 1).min(self.scrollback.len());
        }
    }

    fn forget_history(&mut self) {
        while let Some(line) = self.scrollback.pop_front() {
            self.dropped += 1;
            self.recycle(line);
        }
        self.pending.clear();
        self.view_offset = 0;
    }

    fn clear_span(&mut self, row: u16, from: u16, to: u16) {
        if from >= to || row >= self.rows {
            return;
        }
        let blank = self.blank();
        let end_col = to.min(self.cols);
        let cols = self.cols;
        let line = &mut self.screen_mut().lines[usize::from(row)];
        line.materialize();
        line.cells[usize::from(from)..usize::from(end_col)].fill(blank);
        if blank == line.base_blank {
            if end_col >= line.used {
                line.used = line.used.min(from);
            }
        } else {
            line.used = line.used.max(end_col);
        }
        line.clear_links(from, end_col);
        if end_col >= cols {
            line.wrapped = false;
        }
        line.dirty_until = line.used;
        self.mark(row);
    }

    fn clear_wide_at(&mut self, row: u16, col: u16) {
        let cell = self.cell(row, col);
        let blank = self.blank();
        if cell.flags & WIDE != 0 && col + 1 < self.cols {
            self.write_cell(row, col, blank);
            self.write_cell(row, col + 1, blank);
            self.screen_mut().lines[usize::from(row)].clear_links(col, col + 2);
        } else if cell.flags & SPACER != 0 && col > 0 {
            self.write_cell(row, col - 1, blank);
            self.write_cell(row, col, blank);
            self.screen_mut().lines[usize::from(row)].clear_links(col - 1, col + 1);
        }
    }

    fn put_char(&mut self, ch: char) {
        let width = columns(ch);
        if width == 0 {
            return;
        }
        self.output_seen = true;
        if self.pending_wrap && self.autowrap {
            self.wrap_line();
        }
        if self.cursor.col + width > self.cols {
            if self.autowrap {
                self.wrap_line();
            } else {
                return;
            }
        }
        if self.insert_mode {
            self.insert_cells(width);
        }
        self.clear_wide_at(self.cursor.row, self.cursor.col);
        if width == 2 && self.cursor.col + 1 < self.cols {
            self.clear_wide_at(self.cursor.row, self.cursor.col + 1);
        }
        let mut flags = self.pen.flags;
        if width == 2 {
            flags |= WIDE;
        }
        let row = self.cursor.row;
        let col = self.cursor.col;
        self.write_cell(
            row,
            col,
            Cell {
                cp: ch as u32,
                fg: self.pen.fg.pack(),
                bg: self.pen.bg.pack(),
                flags,
            },
        );
        if width == 2 && col + 1 < self.cols {
            self.write_cell(
                row,
                col + 1,
                Cell {
                    cp: 0,
                    fg: self.pen.fg.pack(),
                    bg: self.pen.bg.pack(),
                    flags: SPACER,
                },
            );
        }
        let link_end = col.saturating_add(width).min(self.cols);
        if let Some(uri) = self.hyperlink.clone() {
            self.screen_mut().lines[usize::from(row)].set_link(col, link_end, &uri);
        } else {
            self.screen_mut().lines[usize::from(row)].clear_links(col, link_end);
        }
        let next = col + width;
        if next >= self.cols {
            self.cursor.col = self.cols - width;
            self.pending_wrap = self.autowrap;
        } else {
            self.cursor.col = next;
            self.pending_wrap = false;
        }
    }

    fn reset_soft(&mut self) {
        let blank = Cell::blank(self.default_fg.pack(), self.default_bg.pack());
        self.pen = Pen::reset(self.default_fg, self.default_bg);
        self.hyperlink = None;
        self.primary = Screen::new(self.cols, self.rows, blank);
        self.alt = Screen::new(self.cols, self.rows, blank);
        self.alt_on = false;
        self.cursor = Cursor { row: 0, col: 0 };
        self.saved = self.cursor;
        self.primary_cursor = self.cursor;
        self.scroll_top = 0;
        self.scroll_bot = self.rows - 1;
        self.autowrap = true;
        self.cursor_visible = true;
        self.app_cursor = false;
        self.focus_tracking = false;
        self.origin_mode = false;
        self.insert_mode = false;
        self.pending_wrap = false;
        self.last_char = None;
        self.tab_stops = default_tab_stops(self.cols);
        self.bracketed_paste = false;
        self.mouse_normal = false;
        self.mouse_button = false;
        self.mouse_any = false;
        self.mouse_sgr = false;
        self.mouse_pixels = false;
        self.alt_scroll = false;
        self.suspend = false;
        self.damage_all();
    }

    fn set_alt(&mut self, enable: bool) {
        if enable == self.alt_on {
            return;
        }
        self.hyperlink = None;
        self.last_char = None;
        if enable {
            self.primary_cursor = self.cursor;
            let blank = self.blank();
            self.alt = Screen::new(self.cols, self.rows, blank);
            self.alt_on = true;
            self.cursor = Cursor { row: 0, col: 0 };
        } else {
            self.alt_on = false;
            self.alt.graphics = Graphics::default();
            self.cursor = self.primary_cursor;
        }
        self.pending_wrap = false;
        self.scroll_top = 0;
        self.scroll_bot = self.rows - 1;
        self.damage_all();
    }

    pub(crate) fn move_cup(&mut self, row_1: u16, col_1: u16) {
        let mut row = if row_1 == 0 { 0 } else { row_1 - 1 };
        let col = (if col_1 == 0 { 0 } else { col_1 - 1 }).min(self.cols - 1);
        if self.origin_mode {
            row = self.scroll_top.saturating_add(row).min(self.scroll_bot);
        } else {
            row = row.min(self.rows - 1);
        }
        self.move_to(row, col);
    }

    /// Fast-path SGR for plain `;`-separated numeric parameters (no `:` subparams).
    pub(crate) fn sgr_flat(&mut self, codes: &[u16]) {
        if codes.is_empty() {
            self.pen = Pen::reset(self.default_fg, self.default_bg);
            return;
        }
        let mut index = 0;
        while index < codes.len() {
            let code = codes[index];
            match code {
                0 => self.pen = Pen::reset(self.default_fg, self.default_bg),
                1 => self.pen.flags |= BOLD,
                2 => self.pen.flags |= DIM,
                3 => self.pen.flags |= ITALIC,
                4 => self.pen.flags |= UNDERLINE,
                7 => self.pen.flags |= REVERSE,
                22 => self.pen.flags &= !(BOLD | DIM),
                23 => self.pen.flags &= !ITALIC,
                24 => self.pen.flags &= !UNDERLINE,
                27 => self.pen.flags &= !REVERSE,
                30..=37 => self.pen.fg = color::ansi((code - 30) as u8),
                40..=47 => self.pen.bg = color::ansi((code - 40) as u8),
                90..=97 => self.pen.fg = color::ansi((code - 90 + 8) as u8),
                100..=107 => self.pen.bg = color::ansi((code - 100 + 8) as u8),
                39 => self.pen.fg = self.default_fg,
                49 => self.pen.bg = self.default_bg,
                38 | 48 => {
                    let foreground = code == 38;
                    let mode = codes.get(index + 1).copied().unwrap_or(0);
                    if mode == 5 {
                        let value = codes.get(index + 2).copied().unwrap_or(0);
                        let rgb = color::indexed(value as u8);
                        if foreground {
                            self.pen.fg = rgb;
                        } else {
                            self.pen.bg = rgb;
                        }
                        index += 3;
                        continue;
                    } else if mode == 2 {
                        let r = codes.get(index + 2).copied().unwrap_or(0);
                        let g = codes.get(index + 3).copied().unwrap_or(0);
                        let b = codes.get(index + 4).copied().unwrap_or(0);
                        let rgb = Rgb::new(r as u8, g as u8, b as u8);
                        if foreground {
                            self.pen.fg = rgb;
                        } else {
                            self.pen.bg = rgb;
                        }
                        index += 5;
                        continue;
                    }
                }
                _ => {}
            }
            index += 1;
        }
    }

    fn sgr(&mut self, params: &Params) {
        if params.is_empty() {
            self.pen = Pen::reset(self.default_fg, self.default_bg);
            return;
        }
        let mut stored = [&[][..]; 32];
        let mut count = 0;
        for group in params.iter() {
            if count == stored.len() {
                break;
            }
            stored[count] = group;
            count += 1;
        }
        let groups = &stored[..count];
        let mut index = 0;
        while index < groups.len() {
            let code = groups[index].first().copied().unwrap_or(0);
            match code {
                0 => self.pen = Pen::reset(self.default_fg, self.default_bg),
                1 => self.pen.flags |= BOLD,
                2 => self.pen.flags |= DIM,
                3 => self.pen.flags |= ITALIC,
                4 => self.pen.flags |= UNDERLINE,
                7 => self.pen.flags |= REVERSE,
                22 => self.pen.flags &= !(BOLD | DIM),
                23 => self.pen.flags &= !ITALIC,
                24 => self.pen.flags &= !UNDERLINE,
                27 => self.pen.flags &= !REVERSE,
                30..=37 => self.pen.fg = color::ansi((code - 30) as u8),
                40..=47 => self.pen.bg = color::ansi((code - 40) as u8),
                90..=97 => self.pen.fg = color::ansi((code - 90 + 8) as u8),
                100..=107 => self.pen.bg = color::ansi((code - 100 + 8) as u8),
                39 => self.pen.fg = self.default_fg,
                49 => self.pen.bg = self.default_bg,
                38 | 48 => {
                    let foreground = code == 38;
                    if groups[index].len() > 1 {
                        apply_color(&mut self.pen, foreground, &groups[index][1..]);
                        index += 1;
                        continue;
                    }
                    let mode = groups.get(index + 1).and_then(|g| g.first()).copied().unwrap_or(0);
                    if mode == 5 {
                        let value = groups.get(index + 2).and_then(|g| g.first()).copied().unwrap_or(0);
                        let rgb = color::indexed(value as u8);
                        if foreground {
                            self.pen.fg = rgb;
                        } else {
                            self.pen.bg = rgb;
                        }
                        index += 3;
                        continue;
                    } else if mode == 2 {
                        let r = groups.get(index + 2).and_then(|g| g.first()).copied().unwrap_or(0);
                        let g = groups.get(index + 3).and_then(|g| g.first()).copied().unwrap_or(0);
                        let b = groups.get(index + 4).and_then(|g| g.first()).copied().unwrap_or(0);
                        let rgb = Rgb::new(r as u8, g as u8, b as u8);
                        if foreground {
                            self.pen.fg = rgb;
                        } else {
                            self.pen.bg = rgb;
                        }
                        index += 5;
                        continue;
                    }
                }
                _ => {}
            }
            index += 1;
        }
    }

    fn dec_mode(&mut self, params: &Params, enable: bool) {
        if params.is_empty() {
            return;
        }
        for group in params.iter() {
            let mode = group.first().copied().unwrap_or(0);
            match mode {
                1 => self.app_cursor = enable,
                6 => self.origin_mode = enable,
                7 => self.autowrap = enable,
                25 => self.cursor_visible = enable,
                47 | 1047 | 1049 => self.set_alt(enable),
                1000 => self.mouse_normal = enable,
                1002 => self.mouse_button = enable,
                1003 => self.mouse_any = enable,
                1006 => self.mouse_sgr = enable,
                1007 => self.alt_scroll = enable,
                1016 => self.mouse_pixels = enable,
                1004 => {
                    let became = enable && !self.focus_tracking;
                    self.focus_tracking = enable;
                    // The window that just turned tracking on is the one on screen.
                    if became {
                        self.replies.extend_from_slice(b"\x1b[I");
                    }
                }
                2004 => self.bracketed_paste = enable,
                2026 => self.suspend = enable,
                _ => {}
            }
        }
    }
    fn decrqm(&mut self, params: &Params) {
        for group in params.iter() {
            let mode = group.first().copied().unwrap_or(0);
            let enabled = match mode {
                1 => Some(self.app_cursor),
                7 => Some(self.autowrap),
                25 => Some(self.cursor_visible),
                1000 => Some(self.mouse_normal),
                1004 => Some(self.focus_tracking),
                1006 => Some(self.mouse_sgr),
                1049 => Some(self.alt_on),
                2004 => Some(self.bracketed_paste),
                2026 => Some(self.suspend),
                _ => None,
            };
            // 1 = set, 2 = reset, 0 = not recognized.
            let pm = match enabled {
                Some(true) => 1,
                Some(false) => 2,
                None => 0,
            };
            let _ = std::io::Write::write_fmt(
                &mut self.replies,
                format_args!("\u{1b}[?{mode};{pm}$y"),
            );
        }
    }

    fn soft_reset_modes(&mut self) {
        self.pen = Pen::reset(self.default_fg, self.default_bg);
        self.hyperlink = None;
        self.last_char = None;
        self.scroll_top = 0;
        self.scroll_bot = self.rows - 1;
        self.autowrap = true;
        self.cursor_visible = true;
        self.app_cursor = false;
        self.focus_tracking = false;
        self.origin_mode = false;
        self.insert_mode = false;
        self.pending_wrap = false;
        self.tab_stops = default_tab_stops(self.cols);
    }

    fn tab_forward(&mut self, count: u16) {
        self.pending_wrap = false;
        let last_col = self.cols.saturating_sub(1);
        for _ in 0..count.max(1) {
            if self.cursor.col >= last_col {
                self.cursor.col = last_col;
                break;
            }
            let mut next = usize::from(self.cursor.col) + 1;
            let limit = usize::from(last_col);
            while next < limit && !self.tab_stops.get(next).copied().unwrap_or(false) {
                next += 1;
            }
            self.cursor.col = next as u16;
        }
    }

    fn tab_backward(&mut self, count: u16) {
        self.pending_wrap = false;
        for _ in 0..count.max(1) {
            if self.cursor.col == 0 {
                break;
            }
            let mut prev = usize::from(self.cursor.col) - 1;
            while prev > 0 && !self.tab_stops.get(prev).copied().unwrap_or(false) {
                prev -= 1;
            }
            self.cursor.col = prev as u16;
        }
    }
}

impl Perform for Term {
    fn print(&mut self, ch: char) {
        self.vte_ground_reached = true;
        self.last_char = Some(ch);
        if self.put_ascii(ch) {
            return;
        }
        self.put_char(ch);
    }

    fn execute(&mut self, byte: u8) {
        match byte {
            0x07 => self.bell_pending = true,
            b'\n' | 0x0b | 0x0c => {
                self.output_seen = true;
                self.linefeed();
            }
            b'\r' => self.carriage_return(),
            0x08 => self.backspace(),
            b'\t' => self.tab_forward(1),
            _ => {}
        }
    }

    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], ignore: bool, action: char) {
        self.vte_ground_reached = true;
        if ignore {
            return;
        }
        if intermediates == [b'?'] {
            match action {
                'h' => self.dec_mode(params, true),
                'l' => self.dec_mode(params, false),
                _ => {}
            }
            return;
        }
        if intermediates == [b'?', b'$'] && action == 'p' {
            self.decrqm(params);
            return;
        }
        if intermediates == [b'>'] && action == 'q' {
            // XTVERSION. Grok waits on this before it paints the first frame.
            self.replies.extend_from_slice(b"\x1bP>|rustty(1.0)\x1b\\");
            return;
        }
        if intermediates == [b'!'] && action == 'p' {
            self.soft_reset_modes();
            return;
        }
        if !intermediates.is_empty() {
            return;
        }
        let p = |index: usize, default: u16| -> u16 {
            params
                .iter()
                .nth(index)
                .and_then(|group| group.first().copied())
                .filter(|value| *value != 0)
                .unwrap_or(default)
        };
        let raw = |index: usize| -> u16 {
            params
                .iter()
                .nth(index)
                .and_then(|group| group.first().copied())
                .unwrap_or(0)
        };
        match action {
            'A' => {
                let n = p(0, 1);
                let floor = if self.origin_mode || self.cursor.row >= self.scroll_top {
                    self.scroll_top
                } else {
                    0
                };
                let row = self.cursor.row.saturating_sub(n).max(floor);
                self.move_to(row, self.cursor.col);
            }
            'B' | 'e' => {
                let n = p(0, 1);
                let ceil = if self.origin_mode || self.cursor.row <= self.scroll_bot {
                    self.scroll_bot
                } else {
                    self.rows - 1
                };
                let row = self.cursor.row.saturating_add(n).min(ceil);
                self.move_to(row, self.cursor.col);
            }
            'C' | 'a' => {
                let n = p(0, 1);
                let col = self.cursor.col.saturating_add(n).min(self.cols - 1);
                self.move_to(self.cursor.row, col);
            }
            'D' => {
                let n = p(0, 1);
                let col = self.cursor.col.saturating_sub(n);
                self.move_to(self.cursor.row, col);
            }
            'E' => {
                let n = p(0, 1);
                let row = self.cursor.row.saturating_add(n).min(self.rows - 1);
                self.move_to(row, 0);
            }
            'F' => {
                let n = p(0, 1);
                let row = self.cursor.row.saturating_sub(n);
                self.move_to(row, 0);
            }
            'G' | '`' => {
                let col = p(0, 1).saturating_sub(1).min(self.cols - 1);
                self.move_to(self.cursor.row, col);
            }
            'H' | 'f' => {
                let mut row = p(0, 1).saturating_sub(1);
                let col = p(1, 1).saturating_sub(1).min(self.cols - 1);
                if self.origin_mode {
                    row = self.scroll_top.saturating_add(row).min(self.scroll_bot);
                } else {
                    row = row.min(self.rows - 1);
                }
                self.move_to(row, col);
            }
            'I' => self.tab_forward(p(0, 1)),
            'Z' => self.tab_backward(p(0, 1)),
            'b' => {
                if let Some(ch) = self.last_char {
                    let max = usize::from(self.cols).saturating_mul(usize::from(self.rows));
                    let n = usize::from(p(0, 1)).min(max);
                    for _ in 0..n {
                        self.print(ch);
                    }
                }
            }
            'g' => match raw(0) {
                0 => {
                    if let Some(slot) = self.tab_stops.get_mut(usize::from(self.cursor.col)) {
                        *slot = false;
                    }
                }
                3 => self.tab_stops.fill(false),
                _ => {}
            },
            'h' | 'l' => {
                let enable = action == 'h';
                for group in params.iter() {
                    if group.first().copied() == Some(4) {
                        self.insert_mode = enable;
                    }
                }
            }
            'J' => {
                self.pending_wrap = false;
                let mode = raw(0);
                match mode {
                    0 => {
                        self.clear_span(self.cursor.row, self.cursor.col, self.cols);
                        for row in self.cursor.row + 1..self.rows {
                            self.clear_span(row, 0, self.cols);
                        }
                    }
                    1 => {
                        for row in 0..self.cursor.row {
                            self.clear_span(row, 0, self.cols);
                        }
                        self.clear_span(self.cursor.row, 0, self.cursor.col.saturating_add(1));
                    }
                    2 | 3 => {
                        if mode == 3 {
                            self.forget_history();
                        }
                        let blank = self.blank();
                        let screen = self.screen_mut();
                        for line in &mut screen.lines {
                            line.fill(blank);
                        }
                        screen.graphics = Graphics::default();
                        self.dirty.fill(true);
                    }
                    _ => {}
                }
            }
            'K' => {
                self.pending_wrap = false;
                let mode = raw(0);
                match mode {
                    0 => self.clear_span(self.cursor.row, self.cursor.col, self.cols),
                    1 => self.clear_span(self.cursor.row, 0, self.cursor.col.saturating_add(1)),
                    2 => self.clear_span(self.cursor.row, 0, self.cols),
                    _ => {}
                }
            }
            'L' => {
                self.pending_wrap = false;
                if (self.scroll_top..=self.scroll_bot).contains(&self.cursor.row) {
                    self.cursor.col = 0;
                    self.scroll_region(self.cursor.row, self.scroll_bot, -(p(0, 1) as i16));
                }
            }
            'M' => {
                self.pending_wrap = false;
                if (self.scroll_top..=self.scroll_bot).contains(&self.cursor.row) {
                    self.cursor.col = 0;
                    self.scroll_region(self.cursor.row, self.scroll_bot, p(0, 1) as i16);
                }
            }
            'P' => {
                self.pending_wrap = false;
                self.delete_cells(p(0, 1));
            }
            'S' => self.scroll_region(self.scroll_top, self.scroll_bot, p(0, 1) as i16),
            'T' => self.scroll_region(self.scroll_top, self.scroll_bot, -(p(0, 1) as i16)),
            'X' => {
                self.pending_wrap = false;
                let n = p(0, 1);
                let end = self.cursor.col.saturating_add(n).min(self.cols);
                self.clear_span(self.cursor.row, self.cursor.col, end);
            }
            '@' => {
                self.pending_wrap = false;
                self.insert_cells(p(0, 1));
            }
            'd' => {
                let row = p(0, 1).saturating_sub(1).min(self.rows - 1);
                self.move_to(row, self.cursor.col);
            }
            'm' => self.sgr(params),
            'r' => {
                let top = p(0, 1).saturating_sub(1);
                let bot = params
                    .iter()
                    .nth(1)
                    .and_then(|group| group.first().copied())
                    .filter(|value| *value != 0)
                    .unwrap_or(self.rows)
                    .saturating_sub(1)
                    .min(self.rows - 1);
                if top < bot {
                    self.scroll_top = top;
                    self.scroll_bot = bot;
                    self.move_to(if self.origin_mode { top } else { 0 }, 0);
                }
            }
            's' => self.saved = self.cursor,
            'u' => self.move_to(self.saved.row, self.saved.col),
            'n' => {
                if raw(0) == 6 {
                    let row = self.cursor.row + 1;
                    let col = self.cursor.col + 1;
                    let _ = std::io::Write::write_fmt(
                        &mut self.replies,
                        format_args!("\u{1b}[{row};{col}R"),
                    );
                }
            }
            'c' => self.replies.extend_from_slice(b"\x1b[?6c"),
            _ => {}
        }
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], ignore: bool, byte: u8) {
        self.vte_ground_reached = true;
        if ignore || !intermediates.is_empty() {
            return;
        }
        match byte {
            b'7' => self.saved = self.cursor,
            b'8' => self.move_to(self.saved.row, self.saved.col),
            b'c' => self.reset_soft(),
            b'D' => self.linefeed(),
            b'H' => {
                if let Some(slot) = self.tab_stops.get_mut(usize::from(self.cursor.col)) {
                    *slot = true;
                }
            }
            b'M' => {
                if self.cursor.row == self.scroll_top {
                    self.scroll_region(self.scroll_top, self.scroll_bot, -1);
                } else if self.cursor.row > 0 {
                    self.move_to(self.cursor.row - 1, self.cursor.col);
                }
            }
            b'E' => {
                self.carriage_return();
                self.linefeed();
            }
            _ => {}
        }
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], bell_terminated: bool) {
        if bell_terminated {
            self.vte_ground_reached = true;
        }
        if params.len() < 2 {
            return;
        }
        let color = match params[0] {
            b"10" if params[1] == b"?" => Some((10, self.default_fg)),
            b"11" if params[1] == b"?" => Some((11, self.default_bg)),
            _ => None,
        };
        if let Some((code, color)) = color {
            let [r, g, b] = [color.r, color.g, color.b].map(|value| u16::from(value) * 257);
            self.replies.extend_from_slice(
                format!("\x1b]{code};rgb:{r:04x}/{g:04x}/{b:04x}\x1b\\").as_bytes(),
            );
        }
        if params[0] == b"7" {
            if let Some(cwd) = parse_osc7_cwd(params[1]) {
                self.cwd_pending = Some(cwd);
            }
            return;
        }
        if params[0] == b"8" {
            self.hyperlink = parse_osc8_uri(params);
            return;
        }
        if params[0] == b"0" || params[0] == b"2" {
            let title = String::from_utf8_lossy(params[1]);
            let title = title.trim().to_string();
            if !title.is_empty() && title != self.title {
                self.title = title.clone();
                self.title_dirty = true;
                self.signal_title = Some(title);
            }
            return;
        }
        if params[0] == b"9" {
            self.handle_osc9(params);
            return;
        }
        if params[0] == b"99" {
            self.handle_osc99(params);
            return;
        }
        if params[0] == b"52" {
            self.handle_osc52(params);
            return;
        }
        if params[0] == b"133" {
            self.handle_osc133(params);
            return;
        }
        if params[0] == b"777" {
            self.handle_osc777(params);
        }
    }
}

impl Term {
    fn handle_osc9(&mut self, params: &[&[u8]]) {
        if params.len() < 2 {
            return;
        }
        // ConEmu / Ghostty / Windows Terminal progress protocol: OSC 9;4;<state>[;<pct>]
        if params[1] == b"4" {
            let state = params.get(2).and_then(|b| std::str::from_utf8(b).ok()).unwrap_or("");
            let pct = params
                .get(3)
                .and_then(|b| std::str::from_utf8(b).ok())
                .and_then(|s| s.trim().parse::<u8>().ok())
                .map(|p| p.min(100))
                .unwrap_or(0);
            let progress = match state.trim() {
                "0" => Some(TermProgress::Clear),
                "1" => Some(TermProgress::Normal(pct)),
                "2" => Some(TermProgress::Error(pct)),
                "3" => Some(TermProgress::Indeterminate),
                "4" => Some(TermProgress::Paused(pct)),
                _ => None,
            };
            if let Some(progress) = progress {
                self.progress_pending = Some(progress);
            }
            return;
        }
        // iTerm2 / Claude Code / Codex notification: OSC 9;<message>
        let body = join_osc_text(&params[1..]);
        if !body.is_empty() {
            self.notifications.push(TermNotification { title: None, body });
        }
    }

    fn handle_osc52(&mut self, params: &[&[u8]]) {
        if params.len() < 3 {
            return;
        }
        let target = params[1];
        if !target.is_empty() && !target.iter().any(|&b| matches!(b, b'c' | b'p' | b's')) {
            return;
        }
        let raw = join_osc_bytes(&params[2..]);
        if raw.is_empty() || raw == b"?" || raw.len() > MAX_OSC52_BYTES * 2 {
            return;
        }
        let clean: Vec<u8> = raw.into_iter().filter(|b| !b.is_ascii_whitespace()).collect();
        use base64::Engine;
        let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(&clean) else {
            return;
        };
        if decoded.len() > MAX_OSC52_BYTES {
            return;
        }
        if let Ok(text) = String::from_utf8(decoded) {
            self.clipboard_pending = Some(text);
        }
    }

    fn handle_osc133(&mut self, params: &[&[u8]]) {
        // FinalTerm / iTerm2 / Ghostty shell integration: OSC 133;D[;<exit_code>]
        if params.get(1) != Some(&b"D".as_slice()) {
            return;
        }
        let code = params
            .get(2)
            .and_then(|b| std::str::from_utf8(b).ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|s| s.parse::<i32>().ok())
            .unwrap_or(0);
        self.command_exit_pending = Some(code);
    }

    fn handle_osc777(&mut self, params: &[&[u8]]) {
        // Explicit Rustty tab status: OSC 777;rustty-status;<state>
        if params.len() >= 3 && params[1] == b"rustty-status" {
            let state = String::from_utf8_lossy(params[2]).trim().to_ascii_lowercase();
            let parsed = match state.as_str() {
                "working" => Some(ExplicitTabStatus::Working),
                "needs-action" | "action" | "attention" => Some(ExplicitTabStatus::NeedsAction),
                "done" => Some(ExplicitTabStatus::Done),
                "error" => Some(ExplicitTabStatus::Error),
                "idle" | "clear" => Some(ExplicitTabStatus::Idle),
                _ => None,
            };
            if let Some(status) = parsed {
                self.explicit_status_pending = Some(status);
            }
            return;
        }
        // rxvt / VTE / Ghostty notification: OSC 777;notify;<title>;<body>
        if params.len() < 3 || params[1] != b"notify" {
            return;
        }
        let title = String::from_utf8_lossy(params[2]).trim().to_string();
        let body = if params.len() >= 4 { join_osc_text(&params[3..]) } else { String::new() };
        match (title.is_empty(), body.is_empty()) {
            (true, true) => {}
            (false, true) => self.notifications.push(TermNotification { title: None, body: title }),
            (true, false) => self.notifications.push(TermNotification { title: None, body }),
            (false, false) => self.notifications.push(TermNotification { title: Some(title), body }),
        }
    }

    fn handle_osc99(&mut self, params: &[&[u8]]) {
        // Kitty desktop notifications: OSC 99;<k=v:k=v>;<payload>
        if params.len() < 3 {
            return;
        }
        let meta = std::str::from_utf8(params[1]).unwrap_or("");
        let mut id = "";
        let mut part = "title";
        let mut done = true;
        let mut encoded = false;
        let mut close_cmd = false;
        for pair in meta.split(':').filter(|s| !s.is_empty()) {
            let Some((k, v)) = pair.split_once('=') else {
                continue;
            };
            match k {
                "i" => id = v,
                "p" => {
                    if v == "close" {
                        close_cmd = true;
                    } else {
                        part = v;
                    }
                }
                "d" => done = v != "0",
                "e" => encoded = v == "1",
                _ => {}
            }
        }
        if close_cmd {
            self.osc99_draft = None;
            return;
        }
        let raw_payload = join_osc_bytes(&params[2..]);
        let text = if encoded {
            use base64::Engine;
            base64::engine::general_purpose::STANDARD
                .decode(&raw_payload)
                .ok()
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                .unwrap_or_else(|| String::from_utf8_lossy(&raw_payload).into_owned())
        } else {
            String::from_utf8_lossy(&raw_payload).into_owned()
        };
        let text = text.trim().to_string();

        let same_id = self.osc99_draft.as_ref().is_some_and(|draft| draft.id == id);
        let mut draft = if same_id {
            self.osc99_draft.take().unwrap_or_default()
        } else {
            Osc99Draft { id: id.to_string(), title: None, body: String::new() }
        };
        if !text.is_empty() {
            match part {
                "body" => {
                    if !draft.body.is_empty() {
                        draft.body.push(' ');
                    }
                    draft.body.push_str(&text);
                }
                _ => {
                    if let Some(existing) = &mut draft.title {
                        existing.push(' ');
                        existing.push_str(&text);
                    } else {
                        draft.title = Some(text);
                    }
                }
            }
        }
        if done {
            match (draft.title, draft.body.is_empty()) {
                (Some(title), true) => {
                    self.notifications.push(TermNotification { title: None, body: title });
                }
                (title, false) => {
                    self.notifications.push(TermNotification { title, body: draft.body });
                }
                (None, true) => {}
            }
        } else {
            self.osc99_draft = Some(draft);
        }
    }
}

fn parse_osc7_cwd(raw: &[u8]) -> Option<std::path::PathBuf> {
    let uri = std::str::from_utf8(raw).ok()?.trim();
    if uri.len() > MAX_OSC8_URI_LEN {
        return None;
    }
    let rest = uri.strip_prefix("file://").or_else(|| uri.strip_prefix("FILE://"))?;
    let slash = rest.find('/')?;
    let host = &rest[..slash];
    if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") && !is_local_hostname(host) {
        return None;
    }
    let encoded_path = &rest[slash..];
    let decoded = percent_decode_strict(encoded_path)?;
    if decoded.is_empty() || decoded.contains(&0) {
        return None;
    }
    use std::os::unix::ffi::OsStrExt;
    Some(std::path::PathBuf::from(std::ffi::OsStr::from_bytes(&decoded)))
}

fn is_local_hostname(host: &str) -> bool {
    static LOCAL_HOST: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    let local = LOCAL_HOST.get_or_init(|| {
        let mut buf = [0u8; 256];
        let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
        if rc != 0 {
            return None;
        }
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        std::str::from_utf8(&buf[..end]).ok().map(str::to_owned)
    });
    local
        .as_deref()
        .is_some_and(|local| local.eq_ignore_ascii_case(host))
}

fn percent_decode_strict(input: &str) -> Option<Vec<u8>> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Some(out)
}

fn join_osc_text(parts: &[&[u8]]) -> String {
    let mut out = String::new();
    for (idx, part) in parts.iter().enumerate() {
        if idx > 0 {
            out.push(';');
        }
        out.push_str(&String::from_utf8_lossy(part));
    }
    out.trim().to_string()
}

fn join_osc_bytes(parts: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for (idx, part) in parts.iter().enumerate() {
        if idx > 0 {
            out.push(b';');
        }
        out.extend_from_slice(part);
    }
    out
}

impl Term {
    fn delete_cells(&mut self, n: u16) {
        let row = self.cursor.row;
        let col_u16 = self.cursor.col;
        let col = usize::from(col_u16);
        let cols = usize::from(self.cols);
        let n = usize::from(n).min(cols.saturating_sub(col));
        if n == 0 {
            return;
        }
        let blank = self.blank();
        let line = &mut self.screen_mut().lines[usize::from(row)];
        line.materialize();
        line.cells.copy_within(col + n..cols, col);
        line.cells[cols - n..].fill(blank);
        line.used = cols as u16;
        line.dirty_until = line.used;
        line.shift_links_left(col_u16, n as u16);
        line.wrapped = false;
        self.mark(row);
    }

    fn insert_cells(&mut self, n: u16) {
        let row = self.cursor.row;
        let col_u16 = self.cursor.col;
        let col = usize::from(col_u16);
        let cols_u16 = self.cols;
        let cols = usize::from(cols_u16);
        let n = usize::from(n).min(cols.saturating_sub(col));
        if n == 0 {
            return;
        }
        let blank = self.blank();
        let line = &mut self.screen_mut().lines[usize::from(row)];
        line.materialize();
        line.cells.copy_within(col..cols - n, col + n);
        line.cells[col..col + n].fill(blank);
        line.used = cols_u16;
        line.dirty_until = line.used;
        line.shift_links_right(col_u16, n as u16, cols_u16);
        line.wrapped = false;
        self.mark(row);
    }

    /// Bulk fast-path for contiguous printable ASCII (`0x20..=0x7E`) in ground state.
    #[inline]
    pub(crate) fn put_ascii_bytes(&mut self, mut run: &[u8]) {
        if run.is_empty() {
            return;
        }
        if !self.pending_wrap && !self.insert_mode && self.hyperlink.is_none() {
            let row = self.cursor.row;
            let col = self.cursor.col;
            let avail = usize::from(self.cols.saturating_sub(1)).saturating_sub(usize::from(col));
            if avail > 0 {
                let fg = self.pen.fg.pack();
                let bg = self.pen.bg.pack();
                let flags = self.pen.flags;
                let row_i = usize::from(row);
                let col_i = usize::from(col);
                let line = &mut self.screen_mut().lines[row_i];
                if line.links.is_empty() {
                    let count = run.len().min(avail);
                    let mut written = 0usize;
                    if col_i >= usize::from(line.used) {
                        // The run sits past live cells. Leftover glyphs there are not real,
                        // so the wide-glyph check would only reload a stale flag.
                        line.prepare_gap(col_i);
                        let cells = &mut line.cells[col_i..col_i + count];
                        for (dst, &b) in cells.iter_mut().zip(&run[..count]) {
                            *dst = Cell { cp: u32::from(b), fg, bg, flags };
                        }
                        written = count;
                    } else {
                        let cells = &mut line.cells[col_i..col_i + count];
                        for (dst, &b) in cells.iter_mut().zip(&run[..count]) {
                            if dst.flags & (WIDE | SPACER) != 0 {
                                break;
                            }
                            *dst = Cell { cp: u32::from(b), fg, bg, flags };
                            written += 1;
                        }
                    }
                    if written > 0 {
                        line.commit_used(col + written as u16);
                        self.cursor.col = col + written as u16;
                        self.last_char = Some(run[written - 1] as char);
                        self.mark(row);
                        run = &run[written..];
                    }
                }
            }
        }
        for &b in run {
            self.print(b as char);
        }
    }

    /// One-column glyphs, with no wrap and no wide glyph underneath.
    /// Printable ASCII skips the width table. Other one-column scalars use it too.
    #[inline(always)]
    fn put_ascii(&mut self, ch: char) -> bool {
        let cp = ch as u32;
        if cp < 0x20 || self.pending_wrap || self.insert_mode || self.hyperlink.is_some() {
            return false;
        }
        // Printable ASCII is one column. Other one-column scalars take the same store
        // and leave double-width glyphs on the slow path.
        if cp >= 0x7f && (cp < 0x80 || columns(ch) != 1) {
            return false;
        }
        let row = self.cursor.row;
        let col = self.cursor.col;
        if col + 1 >= self.cols {
            return false;
        }
        let row_i = usize::from(row);
        let col_i = usize::from(col);
        let fg = self.pen.fg.pack();
        let bg = self.pen.bg.pack();
        let flags = self.pen.flags;
        if cp >= 0x80 {
            self.output_seen = true;
        }
        let line = &mut self.screen_mut().lines[row_i];
        let live = col_i < usize::from(line.used);
        if (live && line.cells[col_i].flags & (WIDE | SPACER) != 0) || !line.links.is_empty() {
            return false;
        }
        if !live {
            line.prepare_gap(col_i);
        }
        line.cells[col_i] = Cell { cp, fg, bg, flags };
        let new_col = col + 1;
        line.commit_used(new_col);
        self.cursor.col = new_col;
        self.mark(row);
        true
    }
}

struct Glyph {
    start: u16,
    end: u16,
    ch: char,
}

fn glyphs(cells: &[Cell]) -> Vec<Glyph> {
    let mut glyphs = Vec::with_capacity(cells.len());
    let mut col = 0u16;
    for cell in cells {
        if cell.flags & SPACER != 0 {
            continue;
        }
        let width: u16 = if cell.flags & WIDE != 0 { 2 } else { 1 };
        let ch = char::from_u32(cell.cp)
            .filter(|ch| cell.cp != 0 && !ch.is_control())
            .unwrap_or(' ');
        let end = col.saturating_add(width.saturating_sub(1));
        glyphs.push(Glyph { start: col, end, ch });
        col = col.saturating_add(width);
    }
    glyphs
}

fn is_word(ch: char) -> bool {
    ch.is_alphanumeric()
        || matches!(ch, '_' | '-' | '.' | '/' | ':' | '@' | '+' | '%' | '~' | '?' | '=' | '&' | '#')
}

/// Columns the glyph occupies. Private-use glyphs (Nerd Font / Oh My Posh) are
/// always 1: unicode-width marks that range as ambiguous, and the prompt counts
/// each diamond as one column.
fn columns(ch: char) -> u16 {
    if is_private_use(ch) {
        return 1;
    }
    UnicodeWidthChar::width(ch).unwrap_or(0) as u16
}

fn url_covering(cells: &[Cell], col: usize) -> Option<String> {
    let mut text = String::new();
    let mut columns = Vec::new();
    for (index, cell) in cells.iter().enumerate() {
        if cell.flags & SPACER != 0 {
            continue;
        }
        let ch = char::from_u32(cell.cp).filter(|ch| !ch.is_control()).unwrap_or(' ');
        let width = if cell.flags & WIDE != 0 { 2 } else { 1 };
        columns.push((text.len(), index, index + width));
        text.push(ch);
    }
    let mut index = 0;
    while index < text.len() {
        let Some(ch) = text[index..].chars().next() else {
            break;
        };
        if matches!(ch, '"' | '\'' | '`') {
            let start = index + ch.len_utf8();
            if let Some(rel) = text[start..].find(ch) {
                let end = start + rel;
                if let Some(target) = classify_link(&text[start..end]) {
                    if covers(&columns, start, end, col) {
                        return Some(target);
                    }
                }
                index = end + ch.len_utf8();
                continue;
            }
        }
        if is_link_delim(ch) {
            index += ch.len_utf8();
            continue;
        }
        let start = index;
        let mut end = start;
        for ch in text[start..].chars() {
            if is_link_delim(ch) {
                break;
            }
            end += ch.len_utf8();
        }
        if let Some(target) = classify_link(&text[start..end]) {
            if covers(&columns, start, end, col) {
                return Some(target);
            }
        }
        index = end.max(start + 1);
    }
    None
}

fn is_link_delim(ch: char) -> bool {
    ch.is_whitespace()
        || ch.is_control()
        || matches!(ch, '<' | '>' | '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | ',' | ';')
}

fn covers(columns: &[(usize, usize, usize)], start: usize, end: usize, col: usize) -> bool {
    let mut from = None;
    let mut to = 0usize;
    for &(byte, col_from, col_to) in columns {
        if byte >= start && byte < end {
            if from.is_none() {
                from = Some(col_from);
            }
            to = col_to;
        }
    }
    from.is_some_and(|from| (from..to).contains(&col))
}

/// URL, or a file path with a trailing `:line` or `:line:column` removed.
fn classify_link(raw: &str) -> Option<String> {
    let token = raw.trim_end_matches(['.', ',', '!', '?', ';']);
    if token.starts_with("https://") || token.starts_with("http://") {
        let scheme = if token.starts_with("https://") { "https://".len() } else { "http://".len() };
        return (token.len() > scheme).then(|| token.to_string());
    }
    if let Some(path) = file_url_path(token) {
        return is_file_token(&path).then_some(path);
    }
    let located = strip_location(token);
    let path = located.trim_end_matches(['.', ',', '!', '?', ';', ':']);
    is_file_token(path).then(|| path.to_string())
}

fn strip_location(token: &str) -> &str {
    let once = strip_number(token);
    let twice = once.and_then(strip_number);
    if let Some(path) = twice {
        if is_file_token(path) {
            return path;
        }
    }
    if let Some(path) = once {
        if is_file_token(path) {
            return path;
        }
    }
    token
}

fn strip_number(token: &str) -> Option<&str> {
    let (head, tail) = token.rsplit_once(':')?;
    (!tail.is_empty() && tail.bytes().all(|byte| byte.is_ascii_digit())).then_some(head)
}

fn file_url_path(token: &str) -> Option<String> {
    let rest = token.strip_prefix("file://")?;
    let path = if let Some(stripped) = rest.strip_prefix("//") {
        stripped
    } else if rest.starts_with('/') {
        rest
    } else if let Some((host, path)) = rest.split_once('/') {
        if host.is_empty() || host.eq_ignore_ascii_case("localhost") {
            path
        } else {
            return None;
        }
    } else {
        return None;
    };
    let path = if path.starts_with('/') { path.to_string() } else { format!("/{path}") };
    Some(percent_decode(&path))
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let Ok(byte) = u8::from_str_radix(&input[index + 1..index + 3], 16) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn is_file_token(path: &str) -> bool {
    if path.is_empty() || path.contains("://") || path.starts_with("//") || path.contains('\0') {
        return false;
    }
    if matches!(path, "." | ".." | "~" | "/") {
        return false;
    }
    if path.starts_with("~/") || path.starts_with('/') || path.contains('/') {
        return true;
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    if let Some((stem, ext)) = name.rsplit_once('.') {
        if !stem.is_empty()
            && !ext.is_empty()
            && ext.len() <= 10
            && ext.bytes().all(|byte| byte.is_ascii_alphanumeric())
        {
            return true;
        }
    }
    name.starts_with('.') && name.len() > 1 && !name.contains(['/', ' '])
}

fn is_private_use(ch: char) -> bool {
    matches!(
        ch,
        '\u{E000}'..='\u{F8FF}' | '\u{F0000}'..='\u{FFFFD}' | '\u{100000}'..='\u{10FFFD}'
    )
}

fn apply_color(pen: &mut Pen, foreground: bool, spec: &[u16]) {
    let Some(mode) = spec.first().copied() else {
        return;
    };
    let rgb = if mode == 5 {
        color::indexed(spec.get(1).copied().unwrap_or(0) as u8)
    } else if mode == 2 {
        Rgb::new(
            spec.get(1).copied().unwrap_or(0) as u8,
            spec.get(2).copied().unwrap_or(0) as u8,
            spec.get(3).copied().unwrap_or(0) as u8,
        )
    } else {
        return;
    };
    if foreground {
        pen.fg = rgb;
    } else {
        pen.bg = rgb;
    }
}

#[derive(Clone, Copy)]
struct FrameLine {
    indent: usize,
    content_end: usize,
    start_abs: usize,
    end_abs: usize,
}

fn is_blank_cell(cell: Cell) -> bool {
    (cell.cp == 0 || cell.cp == u32::from(b' ')) && (cell.flags & (WIDE | SPACER) == 0)
}

fn full_line_metrics(cells: &[Cell]) -> (usize, usize) {
    let Some(first) = cells.iter().position(|c| !is_blank_cell(*c)) else {
        return (0, 0);
    };
    let last = cells.iter().rposition(|c| !is_blank_cell(*c)).unwrap_or(first);
    let end = if cells[last].flags & WIDE != 0 {
        (last + 2).min(cells.len())
    } else {
        last + 1
    };
    (first, end)
}

fn is_vertical_border(cell: Cell) -> bool {
    matches!(char::from_u32(cell.cp), Some('│' | '┃' | '║'))
}

fn cell_char_at(cells: &[Cell], col: usize) -> Option<(usize, char)> {
    let cell = *cells.get(col)?;
    let pos = if cell.flags & SPACER != 0 {
        col.checked_sub(1)?
    } else {
        col
    };
    let cell = *cells.get(pos)?;
    if cell.cp == 0 {
        return None;
    }
    let ch = char::from_u32(cell.cp).filter(|ch| !ch.is_control())?;
    Some((pos, ch))
}

fn frame_slice(
    line: &Line,
    region_lo: usize,
    region_hi: usize,
    left_border: Option<(usize, u32)>,
    right_border: Option<(usize, u32)>,
) -> Option<FrameLine> {
    if let Some((col, cp)) = left_border
        && !line.cells.get(col).is_some_and(|cell| cell.cp == cp)
    {
        return None;
    }
    if let Some((col, cp)) = right_border
        && !line.cells.get(col).is_some_and(|cell| cell.cp == cp)
    {
        return None;
    }
    let hi = region_hi.min(line.cells.len());
    if region_lo >= hi {
        return None;
    }
    let mut start_abs = region_lo;
    while start_abs < hi && is_blank_cell(line.cells[start_abs]) {
        start_abs += 1;
    }
    let mut end_abs = hi;
    while end_abs > start_abs && is_blank_cell(line.cells[end_abs - 1]) {
        end_abs -= 1;
    }
    if start_abs >= end_abs {
        return None;
    }
    Some(FrameLine {
        indent: start_abs - region_lo,
        content_end: end_abs - region_lo,
        start_abs,
        end_abs,
    })
}

fn is_non_delim_at(cells: &[Cell], col: usize) -> bool {
    cell_char_at(cells, col).is_some_and(|(_, ch)| !is_link_delim(ch) && !is_vertical_border(cells[col]))
}

fn token_covering_col(cells: &[Cell], start_abs: usize, end_abs: usize, col: usize) -> Option<(usize, usize)> {
    let (pos, ch) = cell_char_at(cells, col)?;
    if pos < start_abs || pos >= end_abs || is_link_delim(ch) {
        return None;
    }
    let mut tok_start = pos;
    while tok_start > start_abs {
        let prev = tok_start - 1;
        let check = if cells[prev].flags & SPACER != 0 && prev > start_abs {
            prev - 1
        } else {
            prev
        };
        if !is_non_delim_at(cells, check) {
            break;
        }
        tok_start = check;
    }
    let mut tok_end = pos + if cells[pos].flags & WIDE != 0 { 2 } else { 1 };
    tok_end = tok_end.min(end_abs);
    while tok_end < end_abs {
        if !is_non_delim_at(cells, tok_end) {
            break;
        }
        let step = if cells[tok_end].flags & WIDE != 0 { 2 } else { 1 };
        tok_end = (tok_end + step).min(end_abs);
    }
    Some((tok_start, tok_end))
}

fn trailing_token_start(cells: &[Cell], start_abs: usize, end_abs: usize) -> Option<usize> {
    if start_abs >= end_abs {
        return None;
    }
    let last = end_abs - 1;
    let check = if cells[last].flags & SPACER != 0 && last > start_abs {
        last - 1
    } else {
        last
    };
    if !is_non_delim_at(cells, check) {
        return None;
    }
    let (tok_start, _) = token_covering_col(cells, start_abs, end_abs, check)?;
    Some(tok_start)
}

fn leading_token_end(cells: &[Cell], start_abs: usize, end_abs: usize) -> Option<usize> {
    if start_abs >= end_abs || !is_non_delim_at(cells, start_abs) {
        return None;
    }
    let (_, tok_end) = token_covering_col(cells, start_abs, end_abs, start_abs)?;
    Some(tok_end)
}

fn token_text(cells: &[Cell], from: usize, to: usize) -> String {
    let mut out = String::new();
    for cell in &cells[from..to.min(cells.len())] {
        if cell.flags & SPACER != 0 {
            continue;
        }
        if let Some(ch) = char::from_u32(cell.cp).filter(|ch| cell.cp != 0 && !ch.is_control()) {
            out.push(ch);
        }
    }
    out
}

fn starts_with_scheme(text: &str) -> bool {
    text.starts_with("https://") || text.starts_with("http://")
}

fn is_scheme_prefix(text: &str) -> bool {
    !text.is_empty()
        && text.len() < "https://".len()
        && ("https://".starts_with(text) || "http://".starts_with(text))
}

/// True when `line` ended early at a URL break character (`-`, `/`, `&`, `?`, `=`)
/// because the next unbreakable segment of the URL did not fit before `wrap_col`.
fn broke_at_url_sep(line: &Line, frame: FrameLine, next_head: &str, wrap_col: usize) -> bool {
    let Some((_, last_ch)) = cell_char_at(&line.cells, frame.end_abs.saturating_sub(1)) else {
        return false;
    };
    if !matches!(last_ch, '-' | '/' | '&' | '?' | '=') {
        return false;
    }
    let next_chunk_len = next_head
        .find(['-', '/', '&', '?', '='])
        .map_or(next_head.chars().count(), |byte| next_head[..byte].chars().count() + 1);
    next_chunk_len > 0 && frame.content_end + next_chunk_len > wrap_col
}

fn parse_osc8_uri(params: &[&[u8]]) -> Option<Arc<str>> {
    if params.len() < 3 {
        return None;
    }
    let mut uri = String::new();
    for (index, part) in params[2..].iter().enumerate() {
        if index > 0 {
            uri.push(';');
        }
        uri.push_str(&String::from_utf8_lossy(part));
        if uri.len() > MAX_OSC8_URI_LEN {
            return None;
        }
    }
    if uri.is_empty() || uri.chars().any(|ch| ch.is_control()) {
        return None;
    }
    Some(Arc::from(uri))
}

fn classify_osc8(uri: &str) -> Option<String> {
    if starts_with_scheme(uri) {
        let scheme = if uri.starts_with("https://") { "https://".len() } else { "http://".len() };
        return (uri.len() > scheme).then(|| uri.to_string());
    }
    if let Some(path) = file_url_path(uri) {
        return is_file_token(&path).then_some(path);
    }
    None
}

fn default_tab_stops(cols: u16) -> Vec<bool> {
    (0..usize::from(cols)).map(|col| col > 0 && col % 8 == 0).collect()
}

fn resize_tab_stops(stops: &mut Vec<bool>, cols: u16) {
    let target = usize::from(cols);
    let old = stops.len();
    stops.resize(target, false);
    for col in old..target {
        stops[col] = col > 0 && col % 8 == 0;
    }
}

fn resize_screen(screen: &mut Screen, cols: u16, rows: u16, blank: Cell) {
    let mut next = Screen::new(cols, rows, blank);
    let copy_rows = usize::from(screen.rows.min(rows));
    let copy_cols = usize::from(screen.cols.min(cols));
    let same_width = cols == screen.cols;
    for row in 0..copy_rows {
        screen.lines[row].materialize();
        next.lines[row].cells[..copy_cols].copy_from_slice(&screen.lines[row].cells[..copy_cols]);
        next.lines[row].used = copy_cols as u16;
        next.lines[row].dirty_until = copy_cols as u16;
        next.lines[row].wrapped = same_width && screen.lines[row].wrapped;
        let limit = copy_cols as u16;
        for span in &screen.lines[row].links {
            if span.start < limit {
                next.lines[row].links.push(HyperlinkSpan {
                    start: span.start,
                    end: span.end.min(limit),
                    uri: Arc::clone(&span.uri),
                });
            }
        }
    }
    next.graphics = std::mem::take(&mut screen.graphics);
    *screen = next;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_default_colors_for_terminal_applications() {
        let mut term = Term::new(8, 4);
        term.restyle(Rgb::new(237, 234, 228), Rgb::new(19, 22, 25));
        term.advance(b"\x1b]10;?\x1b\\\x1b]11;?\x07");
        assert_eq!(term.take_replies(), b"\x1b]10;rgb:eded/eaea/e4e4\x1b\\\x1b]11;rgb:1313/1616/1919\x1b\\");
    }

    #[test]
    fn codex_composer_tracks_the_field_with_a_preview_and_hides_with_the_cursor() {
        let mut term = Term::new(12, 5);
        term.advance(concat!(
            "\x1b[2;2H\x1b[48;2;45;47;51m         ",
            "\x1b[3;2H\x1b[1m›\x1b[22m        ",
            "\x1b[4;2H         ",
            "\x1b[2;4H\x1b[48;2;70;72;76m#\x1b[0m\x1b[4;7H",
        ).as_bytes());
        let visible = term.snapshot();
        assert_eq!(visible.composer, Some([1, 1, 10, 4]));
        term.advance(b"\x1b[?25l");
        let hidden = term.snapshot();
        assert_eq!(hidden.composer, None);
        assert_eq!(hidden.cursor, None);
        assert!(hidden.changed && !hidden.content_changed);
        term.advance(b"\x1b[?25h\x1b[5;1H");
        let moved = term.snapshot();
        assert_eq!(moved.composer, None);
        assert_eq!(moved.cursor, Some((0, 4)));
        assert!(moved.changed && !moved.content_changed);
    }

    fn record_first(entry: &[u8; 64]) -> u32 {
        u32::from_le_bytes(entry[12..16].try_into().unwrap())
    }

    fn cell_char(cell: &Cell) -> char {
        char::from_u32(cell.cp).filter(|_| cell.cp != 0).unwrap_or(' ')
    }

    fn text(term: &Term) -> String {
        let mut out = String::new();
        for row in 0..term.rows {
            for col in 0..term.cols {
                let cell = term.cell(row, col);
                if cell.flags & SPACER != 0 {
                    continue;
                }
                if let Some(ch) = char::from_u32(cell.cp) {
                    if cell.cp != 0 {
                        out.push(ch);
                    }
                }
            }
            if row + 1 != term.rows {
                out.push('\n');
            }
        }
        out.trim_end_matches('\n').to_string()
    }

    #[test]
    fn prints_and_wraps() {
        let mut term = Term::new(4, 3);
        term.advance(b"abcdef");
        assert_eq!(text(&term), "abcd\nef");
        assert_eq!(term.cursor.row, 1);
    }

    #[test]
    fn crlf_goes_to_next_line() {
        let mut term = Term::new(8, 3);
        term.advance(b"ab\r\ncd");
        assert_eq!(text(&term), "ab\ncd");
    }

    #[test]
    fn cup_and_sgr() {
        let mut term = Term::new(10, 4);
        term.advance(b"\x1b[2;3H\x1b[31mZ");
        assert_eq!(term.cell(1, 2).cp, u32::from(b'Z'));
        assert_eq!(term.cell(1, 2).fg, color::ansi(1).pack());
    }

    #[test]
    fn sgr_reset_returns_to_the_selected_theme() {
        let mut term = Term::new(10, 2);
        let theme = color::theme(0);
        term.restyle(theme.fg, theme.bg);
        term.advance(b"\x1b[31;44mA\x1b[0mB");
        assert_eq!(term.cell(0, 0).fg, color::ansi(1).pack());
        assert_eq!(term.cell(0, 1).fg, theme.fg.pack());
        assert_eq!(term.cell(0, 1).bg, theme.bg.pack());
    }

    #[test]
    fn truecolor_and_erase() {
        let mut term = Term::new(6, 2);
        term.advance(b"\x1b[38;2;1;2;3mABC\x1b[0K");
        assert_eq!(term.cell(0, 0).fg, Rgb::new(1, 2, 3).pack());
        assert_eq!(term.cell(0, 3).cp, 0);
    }

    #[test]
    fn alt_screen_scrolls_its_own_history() {
        let mut term = Term::new(4, 2);
        term.advance(b"\x1b[?1049haaaa\r\nbbbb\r\ncccc");
        assert!(term.alt_screen());
        assert_eq!(text(&term), "bbbb\ncccc");
        assert!(term.wheel_write(1, 1, 1, (1, 1)).is_none());
        term.scroll_view(1);
        let snap = term.snapshot();
        let row0: String = snap.cells.iter().take(4).map(cell_char).collect();
        assert_eq!(row0, "aaaa");
        assert!(snap.scroll_h > 0.0);
    }

    #[test]
    fn selection_drag_past_the_live_screen_scrolls_the_program() {
        let mut term = Term::new(8, 4);
        term.advance(b"\x1b[?1049h\x1b[?1000h\x1b[?1006h");
        let up = term.selection_scroll(1, 2, 1, (4, 2)).expect("older lines");
        assert_eq!(up, b"\x1b[<64;2;1M\x1b[<64;2;1m");
        let down = term.selection_scroll(-2, 2, 4, (4, 40)).expect("newer lines");
        assert_eq!(down, b"\x1b[<65;2;4M\x1b[<65;2;4m\x1b[<65;2;4M\x1b[<65;2;4m");
        assert_eq!(term.view_offset(), 0);

        let mut arrows = Term::new(8, 4);
        arrows.advance(b"\x1b[?1049h\x1b[?1007h");
        assert_eq!(arrows.selection_scroll(1, 1, 1, (1, 1)).as_deref(), Some(&b"\x1b[A"[..]));

        let mut shell = Term::new(4, 2);
        shell.advance(b"aaaa\r\nbbbb\r\ncccc");
        assert!(shell.selection_scroll(1, 1, 1, (1, 1)).is_none());
        shell.scroll_view(1);
        shell.advance(b"\x1b[?1000h\x1b[?1006h");
        assert!(shell.selection_scroll(1, 1, 1, (1, 1)).is_none());
    }

    #[test]
    fn mouse_wheel_is_reported_for_the_program_that_asked() {
        let mut term = Term::new(8, 4);
        term.advance(b"\x1b[?1000h\x1b[?1006h");
        let up = term.wheel_write(1, 3, 2, (9, 8)).expect("sgr");
        assert_eq!(up, b"\x1b[<64;3;2M\x1b[<64;3;2m");
        term.advance(b"\x1b[?1006l");
        let legacy = term.wheel_write(-1, 1, 1, (1, 1)).expect("x10");
        assert_eq!(legacy, b"\x1b[Ma!!");
        term.advance(b"\x1b[?1000l\x1b[?1007h\x1b[?1049h");
        assert_eq!(term.wheel_write(2, 1, 1, (1, 1)).as_deref(), Some(&b"\x1b[A\x1b[A"[..]));
    }

    #[test]
    fn thumb_appears_with_history_and_shrinks_as_it_grows() {
        let mut term = Term::new(10, 4);
        assert_eq!(term.scroll_metrics(), (0.0, 0.0));
        assert_eq!(term.snapshot().scroll_h, 0.0);

        term.advance(b"1\r\n2\r\n3\r\n4\r\n5\r\n6\r\n7\r\n8");
        let (top, short) = term.scroll_metrics();
        assert!((short - 0.5).abs() < 1e-6, "{short}");
        assert!((top - 0.5).abs() < 1e-6, "{top}");
        for _ in 0..40 {
            term.advance(b"\r\nline");
        }
        let (top, long) = term.scroll_metrics();
        assert!(long < short / 4.0, "{long}");
        assert!((top + long - 1.0).abs() < 1e-6, "{top} {long}");
    }

    #[test]
    fn no_thumb_while_the_program_scrolls_its_own_view() {
        let mut term = Term::new(4, 2);
        term.advance(b"aaaa\r\nbbbb\r\ncccc");
        assert!(term.scroll_metrics().1 > 0.0);
        term.advance(b"\x1b[?1049h\x1b[?1007h");
        assert_eq!(term.scroll_metrics(), (0.0, 0.0));
        term.scroll_view(1);
        assert!(term.scroll_metrics().1 > 0.0);
        term.scroll_view(-1);
        term.advance(b"\x1b[?1007l\x1b[?1049l\x1b[?1000h");
        assert_eq!(term.scroll_metrics(), (0.0, 0.0));
    }

    #[test]
    fn spinner_and_streamed_output_leave_the_selected_text_alone() {
        let mut term = Term::new(12, 3);
        term.advance("answer one\r\nanswer two\r\n⠋ Thinking".as_bytes());
        let selection = ((0, 0), (9, 1));
        assert_eq!(term.selected_text(selection.0, selection.1), "answer one\nanswer two");
        for frame in ["⠙", "⠹", "⠸"] {
            term.advance(format!("\r{frame} Thinking").as_bytes());
            assert_eq!(term.selected_text(selection.0, selection.1), "answer one\nanswer two");
        }
        term.advance(b"\r\x1b[Kmore\r\nlines\r\nhere");
        assert_eq!(term.view_top(), 2);
        assert_eq!(term.selected_text(selection.0, selection.1), "answer one\nanswer two");
    }

    #[test]
    fn selection_keeps_its_lines_while_the_view_scrolls_and_history_is_trimmed() {
        let mut term = Term::new(4, 2);
        term.advance(b"aaaa\r\nbbbb\r\ncccc");
        assert_eq!(term.view_top(), 1);
        term.scroll_view(1);
        assert_eq!(term.view_top(), 0);
        assert_eq!(term.selected_text((2, 0), (1, 2)), "aa\nbbbb\ncc");
        term.scroll_view(-1);
        term.advance(b"\x1b[3J\x1b[Hdddd");
        assert_eq!(term.view_top(), 1);
        assert_eq!(term.selected_text((0, 0), (3, 1)), "\ndddd");
    }

    #[test]
    fn streaming_output_leaves_a_scrolled_view_where_it_is() {
        let mut term = Term::new(4, 2);
        term.advance(b"aaaa\r\nbbbb\r\ncc");
        term.scroll_view(1);
        term.advance(b"\x1b[2;3H");
        assert_eq!(term.view_offset(), 1);
        term.advance(b"X");
        assert_eq!(term.view_offset(), 1);
        let snap = term.snapshot();
        let row0: String = snap.cells.iter().take(4).map(cell_char).collect();
        assert_eq!(row0, "aaaa");

        term.advance(b"\r\ndddd");
        assert_eq!(term.view_offset(), 2);
        let snap = term.snapshot();
        let row0: String = snap.cells.iter().take(4).map(cell_char).collect();
        assert_eq!(row0, "aaaa");

        term.scroll_to(1.0);
        assert_eq!(term.view_offset(), 0);
        assert_eq!(text(&term), "ccX\ndddd");
    }

    #[test]
    fn scroll_view_reveals_the_line_that_left() {
        let mut term = Term::new(4, 2);
        term.advance(b"aaaa\r\nbbbb\r\ncccc");
        assert_eq!(text(&term), "bbbb\ncccc");
        term.scroll_view(1);
        let snap = term.snapshot();
        let row0: String = snap.cells.iter().take(4).map(cell_char).collect();
        assert_eq!(row0, "aaaa");
        assert!(snap.scroll_h > 0.0);
        term.scroll_to(1.0);
        let snap = term.snapshot();
        let row0: String = snap.cells.iter().take(4).map(cell_char).collect();
        assert_eq!(row0, "bbbb");
        assert!(snap.scroll_top > 0.0);
    }

    #[test]
    fn scroll_pushes_history() {
        let mut term = Term::new(3, 2);
        term.advance(b"aaa\r\nbbb\r\nccc");
        assert_eq!(text(&term), "bbb\nccc");
        let indexed = term.take_index_records();
        assert_eq!(indexed.len(), 1);
        assert_eq!(record_first(&indexed[0]), u32::from(b'a'));
    }

    #[test]
    fn region_scroll_below_the_top_keeps_the_row_above() {
        let mut term = Term::new(3, 3);
        term.advance(b"aaa\r\nbbb\r\nccc\r\nddd");
        assert_eq!(text(&term), "bbb\nccc\nddd");
        term.advance(b"\x1b[2;3r\x1b[3;1H\x1b[S");
        assert_eq!(text(&term), "bbb\nddd");
        let indexed = term.take_index_records();
        assert_eq!(indexed.len(), 1);
        assert_eq!(record_first(&indexed[0]), u32::from(b'a'));
    }

    #[test]
    fn region_scroll_from_the_top_indexes_every_line_and_keeps_the_status() {
        let mut term = Term::new(6, 4);
        term.advance(b"\x1b[1;3r\x1b[4;1H######\x1b[1;1H");
        for _ in 0..300 {
            term.advance(b"ab\r\n");
        }
        assert_eq!(term.cell(3, 0).cp, u32::from(b'#'));
        assert_eq!(term.cell(3, 5).cp, u32::from(b'#'));
        let indexed = term.take_index_records();
        assert_eq!(indexed.len(), 298);
        assert_eq!(record_first(&indexed[0]), u32::from(b'a'));
    }

    #[test]
    fn insert_line_opens_a_blank_row_without_indexing_it() {
        let mut term = Term::new(4, 3);
        term.advance(b"aaaa\r\nbbbb\r\ncccc\x1b[1;1H\x1b[L");
        assert_eq!(text(&term), "\naaaa\nbbbb");
        assert!(term.take_index_records().is_empty());
    }

    #[test]
    fn selection_reads_across_lines_and_wide_characters() {
        let mut term = Term::new(6, 2);
        term.advance(b"ab cd\r\nxy");
        assert_eq!(term.selected_text((1, 0), (0, 1)), "b cd\nx");
        assert_eq!(term.word_span(3, 0), ((3, 0), (4, 0)));
        let mut wide = Term::new(4, 1);
        wide.advance("你a".as_bytes());
        assert_eq!(wide.selected_text((1, 0), (2, 0)), "你a");
        assert_eq!(wide.word_span(1, 0), ((0, 0), (2, 0)));
    }

    #[test]
    fn selection_reads_the_scrolled_line() {
        let mut term = Term::new(4, 1);
        term.advance(b"abcd\r\nefgh");
        term.scroll_view(1);
        assert_eq!(term.selected_text((0, 0), (3, 0)), "abcd");
    }

    #[test]
    fn bracketed_paste_follows_the_mode() {
        let mut term = Term::new(8, 2);
        assert!(!term.bracketed_paste());
        term.advance(b"\x1b[?2004h");
        assert!(term.bracketed_paste());
        term.advance(b"\x1b[?2004l");
        assert!(!term.bracketed_paste());
    }

    #[test]
    fn wide_char_uses_spacer() {
        let mut term = Term::new(4, 1);
        term.advance("你".as_bytes());
        assert!(term.cell(0, 0).flags & WIDE != 0);
        assert!(term.cell(0, 1).flags & SPACER != 0);
        assert_eq!(term.cursor.col, 2);
    }

    #[test]
    fn alt_screen_and_cursor_report() {
        let mut term = Term::new(8, 4);
        term.advance(b"hi\x1b[?1049h\x1b[6n");
        assert!(term.alt_on);
        assert_eq!(term.cell(0, 0).cp, 0);
        assert_eq!(term.take_replies(), b"\x1b[1;1R");
        term.advance(b"\x1b[?1049l");
        assert!(!term.alt_on);
        assert_eq!(term.cell(0, 0).cp, u32::from(b'h'));
    }

    #[test]
    fn click_on_a_url_returns_that_address() {
        let mut term = Term::new(80, 2);
        term.advance(b"veja https://github.com/gutopardini/rustty. e http://exemplo.test/a)\n");
        assert_eq!(term.link_at(0, 4), None);
        assert_eq!(
            term.link_at(0, 6).as_deref(),
            Some("https://github.com/gutopardini/rustty")
        );
        let second = term.link_at(0, 46).expect("second address");
        assert_eq!(second, "http://exemplo.test/a");
        assert_eq!(term.link_at(0, 70), None);
    }

    #[test]
    fn soft_wrapped_multiline_url_is_clickable_on_every_line() {
        let url = concat!(
            "https://accounts.google.com/o/oauth2/v2/auth?",
            "access_type=offline&client_id=1234567890-abcdef.apps.googleusercontent.com",
            "&redirect_uri=http%3A%2F%2Flocalhost%3A8080%2Fcallback",
            "&response_type=code&scope=openid%20email%20profile&state=xyz987654321"
        );
        let mut term = Term::new(40, 8);
        term.advance(format!("Abra {url}. Depois volte.").as_bytes());
        assert_eq!(term.link_at(0, 0), None);
        // Every wrapped row of the URL (0..=6) returns the complete address.
        assert_eq!(term.link_at(0, 6).as_deref(), Some(url));
        assert_eq!(term.link_at(1, 0).as_deref(), Some(url));
        assert_eq!(term.link_at(2, 20).as_deref(), Some(url));
        assert_eq!(term.link_at(3, 39).as_deref(), Some(url));
        assert_eq!(term.link_at(5, 10).as_deref(), Some(url));
        // Tail row: inside the URL returns the full URL; prose after it returns None.
        let tail_row = ((5 + url.len()) / 40) as u16;
        let tail_end_col = ((5 + url.len()) % 40) as u16;
        assert_eq!(term.link_at(tail_row, 0).as_deref(), Some(url));
        assert_eq!(term.link_at(tail_row, tail_end_col.saturating_sub(1)).as_deref(), Some(url));
        assert_eq!(term.link_at(tail_row, (tail_end_col + 3).min(39)), None);
    }

    #[test]
    fn soft_wrapped_url_stays_clickable_across_scrollback_boundary() {
        let url = concat!(
            "https://example.com/very/long/path/with/segments/",
            "alpha/beta/gamma/delta/epsilon/zeta/eta/theta/iota"
        );
        let mut term = Term::new(30, 3);
        term.advance(format!("{url}\r\nfinal").as_bytes());
        // Top line(s) of the URL are now in scrollback; visible rows still resolve the full URL.
        assert_eq!(term.link_at(0, 5).as_deref(), Some(url));
        assert_eq!(term.link_at(1, 0).as_deref(), Some(url));
        assert_eq!(term.link_at(2, 0), None);
        // Scroll up so the tail of the URL is below the visible screen.
        term.scroll_view(2);
        assert_eq!(term.link_at(0, 10).as_deref(), Some(url));
    }

    #[test]
    fn soft_wrapped_long_path_is_clickable_on_wrapped_lines() {
        let path = "/home/gutopardini/Git/personal/rustty/src/graphics/very_long_module_name.rs";
        let mut term = Term::new(30, 4);
        term.advance(format!("erro em {path}:128:9").as_bytes());
        assert_eq!(term.link_at(0, 10).as_deref(), Some(path));
        assert_eq!(term.link_at(1, 5).as_deref(), Some(path));
        assert_eq!(term.link_at(2, 15).as_deref(), Some(path));
    }

    #[test]
    fn osc8_hyperlink_works_across_lines_and_sgr_reset() {
        let uri = "https://example.com/auth;v=1?token=abcdef1234567890";
        let mut term = Term::new(20, 4);
        term.advance(
            format!("\x1b]8;id=1;{uri}\x1b\\\x1b[36mClick this very\x1b[0m long link\x1b]8;;\x1b\\ plain")
                .as_bytes(),
        );
        assert_eq!(term.link_at(0, 0).as_deref(), Some(uri));
        assert_eq!(term.link_at(0, 19).as_deref(), Some(uri));
        assert_eq!(term.link_at(1, 0).as_deref(), Some(uri));
        assert_eq!(term.link_at(1, 4).as_deref(), Some(uri));
        assert_eq!(term.link_at(1, 7), None);

        // Overwriting a cell clears its OSC 8 link span.
        term.advance(b"\x1b[1;1HXXXXX");
        assert_eq!(term.link_at(0, 0), None);
        assert_eq!(term.link_at(0, 6).as_deref(), Some(uri));
    }

    #[test]
    fn tui_hard_wrapped_urls_are_clickable_on_all_lines() {
        let url = concat!(
            "https://accounts.google.com/o/oauth2/v2/auth?access_type=offline",
            "&client_id=681255809395-oo8ft2oprdrnp9e3aqf6av3hmdib135j.apps.googleusercontent.com",
            "&redirect_uri=https://localhost:43215/oauth2/callback&response_type=code&scope=openid"
        );
        // 1. Full-width CUP wrap (no terminal autowrap).
        let mut cup = Term::new(60, 6);
        for (row, chunk) in url.as_bytes().chunks(60).enumerate() {
            cup.advance(format!("\x1b[{};1H", row + 1).as_bytes());
            cup.advance(chunk);
        }
        for row in 0..4u16 {
            assert_eq!(cup.link_at(row, 5).as_deref(), Some(url), "cup row {row}");
        }

        // 2. Fixed-column indented wrap (width 76 inside a 160-col terminal) with trailing text line.
        let mut indented = Term::new(160, 8);
        let mut row = 1;
        for chunk in url.as_bytes().chunks(74) {
            indented.advance(format!("\x1b[{row};1H  ").as_bytes());
            indented.advance(chunk);
            row += 1;
        }
        indented.advance(format!("\x1b[{row};1H  Press Enter to continue").as_bytes());
        for r in 0..4u16 {
            assert_eq!(indented.link_at(r, 4).as_deref(), Some(url), "indented row {r}");
        }
        // Unrelated indented line below must NOT be part of the URL.
        assert_eq!(indented.link_at(4, 4), None);

        // 3. Box-bordered wrap (`│  ...  │`).
        let mut boxed = Term::new(80, 8);
        boxed.advance("  ╭──────────────────────────────────────────────────────────────╮\r\n".as_bytes());
        let inner = 60usize;
        for chunk in url.as_bytes().chunks(inner) {
            let text = std::str::from_utf8(chunk).unwrap();
            boxed.advance(format!("  │ {text:<inner$} │\r\n").as_bytes());
        }
        boxed.advance("  ╰──────────────────────────────────────────────────────────────╯".as_bytes());
        for r in 1..=4u16 {
            assert_eq!(boxed.link_at(r, 5).as_deref(), Some(url), "boxed row {r}");
        }
        // Borders and space outside the URL are not clickable.
        assert_eq!(boxed.link_at(1, 2), None);
        assert_eq!(boxed.link_at(5, 10), None);

        // 4. Hyphen-broken TUI wrap (e.g. `textwrap` breaking at `-` before the right edge).
        let mut hyphen = Term::new(80, 6);
        let part0 = "https://accounts.google.com/o/oauth2/v2/auth?client_id=681255809395-";
        let part1 = "oo8ft2oprdrnp9e3aqf6av3hmdib135j.apps.googleusercontent.com&redirect_uri=htt";
        let part2 = "p%3A%2F%2Flocalhost%3A43215%2Fcallback";
        let expected = format!("{part0}{part1}{part2}");
        hyphen.advance(format!("  {part0}\r\n  {part1}\r\n  {part2}").as_bytes());
        for r in 0..3u16 {
            assert_eq!(hyphen.link_at(r, 5).as_deref(), Some(expected.as_str()), "hyphen row {r}");
        }
    }

    #[test]
    fn separate_lines_do_not_merge_into_false_multiline_links() {
        let mut term = Term::new(80, 6);
        term.advance(
            concat!(
                "https://github.com/gutopardini/rustty\r\n",
                "https://github.com/gutopardini/wayshot\r\n",
                "  https://example.com/short\r\n",
                "  Next step: run cargo test\r\n",
            )
            .as_bytes(),
        );
        assert_eq!(term.link_at(0, 10).as_deref(), Some("https://github.com/gutopardini/rustty"));
        assert_eq!(term.link_at(1, 10).as_deref(), Some("https://github.com/gutopardini/wayshot"));
        assert_eq!(term.link_at(2, 10).as_deref(), Some("https://example.com/short"));
        assert_eq!(term.link_at(3, 5), None);
    }

    #[test]
    fn wide_emoji_before_url_keeps_click_columns_aligned() {
        let mut term = Term::new(80, 2);
        term.advance("🔗 https://example.com/docs".as_bytes());
        // Emoji occupies cols 0..2, space at col 2, URL starts at col 3.
        assert_eq!(term.link_at(0, 0), None);
        assert_eq!(term.link_at(0, 2), None);
        assert_eq!(term.link_at(0, 3).as_deref(), Some("https://example.com/docs"));
        assert_eq!(term.link_at(0, 26).as_deref(), Some("https://example.com/docs"));
        assert_eq!(term.link_at(0, 27), None);
    }

    #[test]
    fn rep_repeats_characters_and_spaces_used_by_tui_diff_renderers() {
        let mut term = Term::new(40, 2);
        term.advance(b"w\x1b[15b");
        assert_eq!(text(&term), "wwwwwwwwwwwwwwww");
        assert_eq!(term.cursor.col, 16);

        // Overwrite with spaces via REP so no stray characters remain behind.
        term.advance(b"\x1b[1;5H \x1b[11b");
        assert_eq!(text(&term), "wwww            ");
        assert_eq!(term.cursor.col, 16);
    }

    #[test]
    fn tab_stops_and_cbt_cht_never_trigger_spurious_line_wrap() {
        let mut term = Term::new(16, 2);
        // Tabbing to the right margin stops at col 15 without setting pending_wrap.
        term.advance(b"ab\t\tZ");
        assert_eq!(term.cursor.row, 0);
        assert_eq!(term.cell(0, 15).cp, u32::from(b'Z'));

        // CHT (CSI I) and CBT (CSI Z) move cleanly between 8-column stops.
        term.advance(b"\x1b[1;1H\x1b[2IX");
        assert_eq!(term.cell(0, 15).cp, u32::from(b'X'));
        term.advance(b"\x1b[ZY");
        assert_eq!(term.cell(0, 8).cp, u32::from(b'Y'));

        // Insert mode (CSI 4 h / l) shifts characters right when printing.
        term.advance(b"\x1b[2;1Habcd\x1b[2;2H\x1b[4hX\x1b[4l");
        assert_eq!(term.cell(1, 0).cp, u32::from(b'a'));
        assert_eq!(term.cell(1, 1).cp, u32::from(b'X'));
        assert_eq!(term.cell(1, 2).cp, u32::from(b'b'));
    }

    #[test]
    fn click_on_a_path_returns_the_file_without_the_line() {
        let mut term = Term::new(80, 2);
        term.advance(b"veja src/app.rs:120:4 e /tmp/notas.md.\n");
        assert_eq!(term.link_at(0, 5).as_deref(), Some("src/app.rs"));
        assert_eq!(term.link_at(0, 16).as_deref(), Some("src/app.rs"));
        assert_eq!(term.link_at(0, 24).as_deref(), Some("/tmp/notas.md"));
        term.advance(b"\r\n`README.md` \"~/proj/a b.rs\" file:///tmp/a%20b.txt");
        assert_eq!(term.link_at(1, 1).as_deref(), Some("README.md"));
        assert_eq!(term.link_at(1, 14).as_deref(), Some("~/proj/a b.rs"));
        assert_eq!(term.link_at(1, 32).as_deref(), Some("/tmp/a b.txt"));
    }

    #[test]
    fn osc_title() {
        let mut term = Term::new(8, 2);
        term.advance(b"\x1b]2;Rustty\x07");
        assert_eq!(term.title, "Rustty");
    }

    #[test]
    fn parses_bell_osc_notifications_and_progress() {
        let mut term = Term::new(40, 4);
        // Standalone BEL sets bell, OSC-terminated BEL does not.
        term.advance(b"\x1b]2;\xe2\xa0\x8b Claude Code\x07");
        let sig = term.take_signals();
        assert!(!sig.bell);
        assert_eq!(sig.title.as_deref(), Some("⠋ Claude Code"));

        term.advance(b"\x07");
        let sig = term.take_signals();
        assert!(sig.bell);

        // OSC 9 text notification vs OSC 9;4 progress
        term.advance(b"\x1b]9;Build finished\x1b\\");
        term.advance(b"\x1b]9;4;1;65\x1b\\");
        let sig = term.take_signals();
        assert_eq!(sig.notifications, vec![TermNotification { title: None, body: "Build finished".into() }]);
        assert_eq!(sig.progress, Some(TermProgress::Normal(65)));

        term.advance(b"\x1b]9;4;3\x07");
        assert_eq!(term.take_signals().progress, Some(TermProgress::Indeterminate));
        term.advance(b"\x1b]9;4;0\x07");
        assert_eq!(term.take_signals().progress, Some(TermProgress::Clear));

        // OSC 777
        term.advance(b"\x1b]777;notify;Codex;Tests passed\x1b\\");
        let sig = term.take_signals();
        assert_eq!(
            sig.notifications,
            vec![TermNotification { title: Some("Codex".into()), body: "Tests passed".into() }]
        );

        // OSC 99 multi-part with base64 body
        term.advance(b"\x1b]99;i=job1:d=0:p=title;Claude\x1b\\");
        assert!(term.take_signals().notifications.is_empty());
        term.advance(b"\x1b]99;i=job1:d=1:p=body:e=1;RG9uZQ==\x1b\\");
        let sig = term.take_signals();
        assert_eq!(
            sig.notifications,
            vec![TermNotification { title: Some("Claude".into()), body: "Done".into() }]
        );

        // OSC 133;D shell command completion
        term.advance(b"\x1b]133;D;0\x07");
        assert_eq!(term.take_signals().command_exit, Some(0));
        term.advance(b"\x1b]133;D;1\x1b\\");
        assert_eq!(term.take_signals().command_exit, Some(1));
        term.advance(b"\x1b]133;D\x07");
        assert_eq!(term.take_signals().command_exit, Some(0));

        // OSC 777;rustty-status explicit state
        for (seq, expected) in [
            (b"\x1b]777;rustty-status;working\x07".as_slice(), ExplicitTabStatus::Working),
            (b"\x1b]777;rustty-status;needs-action\x07".as_slice(), ExplicitTabStatus::NeedsAction),
            (b"\x1b]777;rustty-status;done\x07".as_slice(), ExplicitTabStatus::Done),
            (b"\x1b]777;rustty-status;error\x07".as_slice(), ExplicitTabStatus::Error),
            (b"\x1b]777;rustty-status;idle\x07".as_slice(), ExplicitTabStatus::Idle),
        ] {
            term.advance(seq);
            assert_eq!(term.take_signals().explicit_status, Some(expected));
        }
    }

    #[test]
    fn oh_my_posh_diamonds_keep_truecolor() {
        let mut term = Term::new(80, 4);
        // Bash consumes \[ \] before writing to the PTY. What arrives is SGR + PUA.
        term.advance(
            b"\x1b[32m\xee\x83\x87\x1b[0m\x1b[42m\x1b[38;2;255;255;255m rustty \x1b[0m\x1b[32m\xee\x83\x86\x1b[0m ",
        );
        assert_eq!(columns('\u{e0b6}'), 1);
        assert_eq!(columns('\u{e0c6}'), 1);
        assert_eq!(columns('\u{e0c7}'), 1);
        assert_eq!(term.cell(0, 0).cp, u32::from('\u{e0c7}'));
        assert_eq!(term.cell(0, 0).fg, color::ansi(2).pack());
        assert_eq!(term.cell(0, 0).bg, DEFAULT_BG.pack());
        assert_eq!(term.cell(0, 2).cp, u32::from(b'r'));
        assert_eq!(term.cell(0, 2).fg, Rgb::new(255, 255, 255).pack());
        assert_eq!(term.cell(0, 2).bg, color::ansi(2).pack());
        assert_eq!(term.cell(0, 9).cp, u32::from('\u{e0c6}'));
        assert_eq!(term.cell(0, 9).fg, color::ansi(2).pack());
        assert_eq!(term.cursor.col, 11);
    }

    #[test]
    fn fast_path_matches_byte_by_byte_across_mixed_streams() {
        let stream: &[u8] = concat!(
            "hello world\r\n",
            "\x1b[38;2;120;180;90m\x1b[1mbold green\x1b[0m normal\r\n",
            "\x1b[48;5;17mbg256\x1b[38:2::200:100:50m subparam\x1b[m\r\n",
            "wide: 你好世界 and overwrite\x1b[4;7HXY\r\n",
            "\x1b]0;Title BEL\x07\x1b]2;Title ST\x1b\\",
            "\x1b]8;;https://example.com\x07link\x1b]8;;\x07 tail\r\n",
            "\x1b[1;1H\x1b[4hINS\x1b[4l\x1b[2;3f\x1b[0K",
            "wrapping line 0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ\r\n",
            "café — naïve — 日本語 — \x08\t\x07end\r\n",
            "\x1b_Ga=q,t=d,i=7,s=1,v=1,f=24;AAAA\x1b\\after-apc\r\n",
        )
        .as_bytes();

        let run_chunked = |chunk_size: usize| {
            let mut term = Term::new(24, 6);
            for chunk in stream.chunks(chunk_size) {
                term.advance(chunk);
            }
            let snap = term.snapshot();
            let replies = term.take_replies();
            let records = term.take_index_records();
            (snap.cells, snap.cursor, snap.title, replies, records)
        };

        let full = run_chunked(stream.len());
        for chunk in [1, 2, 3, 5, 7, 13] {
            let sliced = run_chunked(chunk);
            assert_eq!(sliced.0, full.0, "cells diverged at chunk size {chunk}");
            assert_eq!(sliced.1, full.1, "cursor diverged at chunk size {chunk}");
            assert_eq!(sliced.2, full.2, "title diverged at chunk size {chunk}");
            assert_eq!(sliced.3, full.3, "replies diverged at chunk size {chunk}");
            assert_eq!(sliced.4, full.4, "NPU records diverged at chunk size {chunk}");
        }
    }

    #[test]
    fn snapshot_into_reuses_buffer_and_matches_snapshot() {
        let mut a = Term::new(40, 10);
        let mut b = Term::new(40, 10);
        let mut reused = Snapshot::default();
        for i in 0..25 {
            let line = format!("line {i:02} hello rustty\r\n");
            a.advance(line.as_bytes());
            b.advance(line.as_bytes());
            let fresh = a.snapshot();
            b.snapshot_into(&mut reused);
            assert_eq!(reused.full, fresh.full);
            assert_eq!(reused.cells, fresh.cells);
            assert_eq!(reused.rows_dirty, fresh.rows_dirty);
            assert_eq!(reused.cursor, fresh.cursor);
            assert_eq!(reused.changed, fresh.changed);
            assert_eq!(reused.content_changed, fresh.content_changed);
        }
        let ptr_before = reused.cells.as_ptr();
        let cap_before = reused.cells.capacity();
        b.advance(b"another full scroll\r\n");
        b.snapshot_into(&mut reused);
        assert_eq!(reused.cells.as_ptr(), ptr_before, "snapshot_into reallocated cells buffer");
        assert_eq!(reused.cells.capacity(), cap_before);
    }

    #[test]
    fn osc7_decodes_local_cwd_and_rejects_remote_hosts() {
        let mut term = Term::new(40, 4);
        term.advance(b"\x1b]7;file:///home/guto/my%20repo/rustty\x07");
        let sig = term.take_signals();
        assert!(sig.has_urgent());
        assert_eq!(sig.cwd, Some(std::path::PathBuf::from("/home/guto/my repo/rustty")));

        term.advance(b"\x1b]7;file://localhost/tmp/work\x1b\\");
        assert_eq!(term.take_signals().cwd, Some(std::path::PathBuf::from("/tmp/work")));

        // Remote host must be ignored.
        term.advance(b"\x1b]7;file://remote.example.invalid/var/log\x07");
        assert_eq!(term.take_signals().cwd, None);

        // Malformed percent encoding must be ignored.
        term.advance(b"\x1b]7;file:///tmp/bad%ZZ\x07");
        assert_eq!(term.take_signals().cwd, None);
    }

    #[test]
    fn osc52_decodes_clipboard_and_ignores_queries() {
        let mut term = Term::new(40, 4);
        // Query must be ignored (write-only OSC 52).
        term.advance(b"\x1b]52;c;?\x07");
        assert_eq!(term.take_signals().clipboard, None);
        // Valid UTF-8 payload ("texto").
        term.advance(b"\x1b]52;c;dGV4dG8=\x07");
        let signals = term.take_signals();
        assert!(signals.has_urgent());
        assert_eq!(signals.clipboard.as_deref(), Some("texto"));
        // Invalid base64 is safely ignored.
        term.advance(b"\x1b]52;c;!!!not-base64!!!\x1b\\");
        assert_eq!(term.take_signals().clipboard, None);
    }

    #[test]
    fn selected_text_smart_joins_soft_wraps_and_tui_prose() {
        // 1. Terminal autowrap (soft wrap) joins seamlessly with no newline.
        let mut soft = Term::new(20, 4);
        soft.advance(b"https://example.com/long-path/page");
        assert_eq!(
            soft.selected_text_smart((0, 0), (19, 1)),
            "https://example.com/long-path/page"
        );

        // 2. TUI hard-wrapped prose inside a wider terminal reflows for Teams.
        let mut tui = Term::new(90, 6);
        tui.advance(
            concat!(
                "  ● Pessoal, terminamos o deploy da API v2 em produção agora pouco e todos\r\n",
                "    os testes de smoke passaram sem nenhum erro.\r\n",
            )
            .as_bytes(),
        );
        assert_eq!(
            tui.selected_text_smart((0, 0), (89, 1)),
            "Pessoal, terminamos o deploy da API v2 em produção agora pouco e todos os testes de smoke passaram sem nenhum erro."
        );
    }

    #[test]
    fn detects_level_a_copy_blocks_and_extracts_clean_text() {
        let mut term = Term::new(80, 20);
        // 1. Boxed code block (rows 0..4)
        term.advance(
            concat!(
                "  ╭─ bash ───────────────────────────────────────────────╮\r\n",
                "  │ printf \"\\033]52;c;%s\\007\" \"dGV4dG8=\"                 │\r\n",
                "  │ echo \"ok\"                                            │\r\n",
                "  ╰──────────────────────────────────────────────────────╯\r\n",
                "\r\n",
            )
            .as_bytes(),
        );
        // 2. Shaded code card (rows 5..8)
        term.advance(
            concat!(
                "  \x1b[48;2;36;40;50m cargo build --release                  \x1b[0m\r\n",
                "  \x1b[48;2;36;40;50m cargo test                             \x1b[0m\r\n",
                "\r\n",
            )
            .as_bytes(),
        );
        // 3. Markdown blockquote (rows 8..10)
        term.advance(
            concat!(
                "  │ Pessoal, finalizamos a migração do banco de dados de staging e o\r\n",
                "  │ ambiente já está liberado para os testes do time.\r\n",
                "\r\n",
            )
            .as_bytes(),
        );
        // 4. Literal fenced text block (rows 11..15)
        term.advance(
            concat!(
                "  ```text\r\n",
                "  Bom dia time! Segue o resumo da entrega de hoje com todos os itens\r\n",
                "  validados em homologação.\r\n",
                "  ```\r\n",
                "\r\n",
            )
            .as_bytes(),
        );

        let blocks = term.visible_copy_blocks();
        assert_eq!(blocks.len(), 4, "blocks: {blocks:?}");
        assert_eq!(blocks[0].kind, BlockKind::Boxed);
        assert!(blocks[0].is_code);
        assert_eq!(
            term.copy_block_text(&blocks[0]),
            "printf \"\\033]52;c;%s\\007\" \"dGV4dG8=\"\necho \"ok\""
        );

        assert_eq!(blocks[1].kind, BlockKind::Shaded);
        assert!(blocks[1].is_code);
        assert_eq!(
            term.copy_block_text(&blocks[1]),
            "cargo build --release\ncargo test"
        );

        assert_eq!(blocks[2].kind, BlockKind::Quoted);
        assert!(!blocks[2].is_code);
        assert_eq!(
            term.copy_block_text(&blocks[2]),
            "Pessoal, finalizamos a migração do banco de dados de staging e o ambiente já está liberado para os testes do time."
        );

        assert_eq!(blocks[3].kind, BlockKind::Fenced);
        assert!(!blocks[3].is_code);
        assert_eq!(
            term.copy_block_text(&blocks[3]),
            "Bom dia time! Segue o resumo da entrega de hoje com todos os itens validados em homologação."
        );
    }

    #[test]
    fn grok_home_and_composer_do_not_get_copy_cards() {
        let mut term = Term::new(40, 16);
        term.advance(
            concat!(
                "╭──────────────────────────────────────╮\r\n",
                "│ ⣿⣿⣿⣿ Grok Build                  │\r\n",
                "│ ⣿⣿⣿⣿ Welcome                     │\r\n",
                "╰──────────────────────────────────────╯\r\n",
                "\r\n",
                "╭──────────────────────────────────────╮\r\n",
                "│ let answer = 1;                      │\r\n",
                "╰──────────────────────────────────────╯\r\n",
                "\r\n",
                "╭──────────────────────────────────────╮\r\n",
                "│ ❯                                    │\r\n",
                "╰──────────────────────────────────────╯\r\n",
            )
            .as_bytes(),
        );
        let blocks = term.visible_copy_blocks();
        assert_eq!(blocks.len(), 1, "expected only the code box, got {blocks:?}");
        assert!(term.copy_block_text(&blocks[0]).contains("let answer = 1;"));
    }

    #[test]
    fn grok_session_header_is_not_a_copy_card() {
        let mut term = Term::new(72, 16);
        let rule = "─".repeat(70);
        let body = format!(
            "│ {:<68}│",
            "~/Git/personal                 22k / 256k | [Dashboard]"
        );
        term.advance(format!("╭{rule}╮\r\n{body}\r\n╰{rule}╯\r\n").as_bytes());
        term.advance(
            concat!(
                "\r\n",
                "╭──────────────────────────────────────╮\r\n",
                "│ let answer = 1;                      │\r\n",
                "╰──────────────────────────────────────╯\r\n",
            )
            .as_bytes(),
        );
        let blocks = term.visible_copy_blocks();
        assert_eq!(blocks.len(), 1, "expected only the code box, got {blocks:?}");
        assert!(term.copy_block_text(&blocks[0]).contains("let answer = 1;"));

        let mut shaded = Term::new(80, 10);
        let row = format!(
            "\x1b[48;2;40;44;52m{:<80}\x1b[0m\r\n",
            "~/Git/personal            22k / 256k | [Dashboard]"
        );
        shaded.advance(format!("{row}{row}").as_bytes());
        assert!(
            shaded.visible_copy_blocks().is_empty(),
            "shaded header got {:?}",
            shaded.visible_copy_blocks()
        );
    }

    #[test]
    fn grok_startup_probes_answer_version_and_focus() {
        let mut term = Term::new(20, 6);
        term.advance(b"\x1b[>0q");
        assert_eq!(term.take_replies(), b"\x1bP>|rustty(1.0)\x1b\\");
        term.advance(b"\x1b[?1004$p");
        assert_eq!(term.take_replies(), b"\x1b[?1004;2$y");
        term.advance(b"\x1b[?1004h");
        assert!(term.focus_tracking());
        assert_eq!(term.take_replies(), b"\x1b[I");
        term.advance(b"\x1b[?1004$p");
        assert_eq!(term.take_replies(), b"\x1b[?1004;1$y");
    }

    #[test]
    fn excludes_composer_cursor_boxes_prompt_echoes_and_trees() {
        let mut term = Term::new(80, 14);
        // Directory tree must not be detected as a blockquote.
        term.advance(
            concat!(
                "  │   foo.rs\r\n",
                "  │   bar.rs\r\n",
                "  └── baz.rs\r\n",
                "\r\n",
            )
            .as_bytes(),
        );
        // Shaded user prompt echo (`❯ ...`) must not get a copy card.
        term.advance(
            concat!(
                "  \x1b[48;2;40;44;56m ❯ escreve uma mensagem pro teams       \x1b[0m\r\n",
                "  \x1b[48;2;40;44;56m   avisando do deploy                   \x1b[0m\r\n",
                "\r\n",
            )
            .as_bytes(),
        );
        // Active input box containing the cursor must not get a copy card.
        term.advance(
            concat!(
                "  ╭────────────────────────────────────────╮\r\n",
                "  │ digitando aqui                         │\r\n",
                "  ╰────────────────────────────────────────╯",
            )
            .as_bytes(),
        );
        // Move cursor inside the box (row 8, col 6 -> 1-based row 9, col 7).
        term.advance(b"\x1b[9;7H");

        let blocks = term.visible_copy_blocks();
        assert!(blocks.is_empty(), "expected no blocks, got: {blocks:?}");

        // Full-width horizontal dividers around a TUI task/status bar must NOT become a copy card.
        let mut tui = Term::new(80, 10);
        let hr = "─".repeat(80);
        tui.advance(
            format!(
                "\r\n\r\n> \r\n{hr}\r\n  • [15:32:30] dnf search intel-npu running\r\n{hr}\r\n? for shortcuts"
            )
            .as_bytes(),
        );
        tui.advance(b"\x1b[3;3H");
        let tui_blocks = tui.visible_copy_blocks();
        assert!(tui_blocks.is_empty(), "expected no footer task card, got: {tui_blocks:?}");

        // Dismissible TUI announcement banners (`┃ ... \n┃ esc to dismiss`) must NOT become copy cards.
        let mut banner = Term::new(80, 10);
        banner.advance(
            concat!(
                "┃ Gemini 4 Carbon now available!\r\n",
                "┃ Both Carbon and Argon are now included for much longer.\r\n",
                "┃ esc to dismiss\r\n",
            )
            .as_bytes(),
        );
        assert!(banner.visible_copy_blocks().is_empty());

        // Shaded running-task tray below an active `agy` composer (hidden cursor) must NOT become a copy card.
        let mut task_tray = Term::new(100, 12);
        let hr100 = "─".repeat(100);
        let bg = "\x1b[48;2;24;28;38m";
        let rst = "\x1b[0m";
        task_tray.advance(
            format!(
                "\x1b[?25l\r\n\r\n\r\n\r\n\r\n\r\n{hr100}\r\n> \x1b[7m \x1b[0m\r\n{hr100}\r\n{bg}{:<100}{rst}\r\n{bg}{:<100}{rst}\r\n? for shortcuts   1 task(s) · /tasks",
                "",
                " • [18:41:55] cargo build --release --bin rustty ... running",
            )
            .as_bytes(),
        );
        assert!(
            task_tray.visible_copy_blocks().is_empty(),
            "expected no card on running-task tray below composer, got: {:?}",
            task_tray.visible_copy_blocks()
        );
    }

    #[test]
    fn detects_agy_ruled_code_blocks_and_soft_wrapped_pipe_blockquotes() {
        let mut term = Term::new(72, 16);
        // 1. Soft-wrapped ASCII-pipe blockquote (exact `agy` pattern: line 0 wraps onto line 1
        // without a leading `|`, followed by line 2 starting with `| `).
        term.advance(
            concat!(
                "| Pessoal, finalizamos o deploy da versão nova em produção agora pouco e todos\r\n",
                "| os testes passaram sem erro.\r\n",
                "\r\n",
            )
            .as_bytes(),
        );
        // 2. Compact horizontal-rule code block (exact `agy` pattern: `────────` top/bottom).
        term.advance(
            concat!(
                "────────\r\n",
                "  printf '  ╭─ teams ──────────╮\\n'\r\n",
                "  printf '  │ ok               │\\n'\r\n",
                "  printf '  ╰──────────────────╯\\n'\r\n",
                "────────\r\n",
            )
            .as_bytes(),
        );

        let blocks = term.visible_copy_blocks();
        assert_eq!(blocks.len(), 2, "blocks: {blocks:?}");
        assert_eq!(blocks[0].kind, BlockKind::Quoted);
        assert!(!blocks[0].is_code);
        assert_eq!(
            term.copy_block_text(&blocks[0]),
            "Pessoal, finalizamos o deploy da versão nova em produção agora pouco e todos os testes passaram sem erro."
        );

        assert_eq!(blocks[1].kind, BlockKind::Ruled);
        assert!(blocks[1].is_code);
        assert_eq!(
            term.copy_block_text(&blocks[1]),
            concat!(
                "printf '  ╭─ teams ──────────╮\\n'\n",
                "printf '  │ ok               │\\n'\n",
                "printf '  ╰──────────────────╯\\n'"
            )
        );
    }

    #[test]
    fn skips_inline_code_chips_and_detects_single_row_quote_and_syntax_code() {
        let mut term = Term::new(140, 14);
        // Inline shaded code chips aligned across two prose rows must NOT form a Shaded card.
        term.advance(
            concat!(
                "  • Blocos usam \x1b[48;2;40;44;56m BlockKind::Ruled \x1b[0m em copy.rs\r\n",
                "  • Quotes usam \x1b[48;2;40;44;56m detect_quoted_bl \x1b[0m em term.rs\r\n",
                "\r\n",
            )
            .as_bytes(),
        );
        // Single-row blockquote on a wide terminal.
        term.advance(
            "| Pessoal, deploy concluído em produção e monitoramento estável!\r\n\r\n".as_bytes(),
        );
        // Indented syntax-highlighted code block (indent 4) followed by a blank line and
        // plain `agy` prose (indent 2) — the prose below must NOT be swallowed into the code card.
        term.advance(
            concat!(
                "    \x1b[38;2;230;180;80mecho\x1b[0m \x1b[38;2;120;210;130m\"testando card\"\x1b[0m\r\n",
                "    \x1b[38;2;230;180;80mprintf\x1b[0m \x1b[38;2;120;210;130m\"ok\"\x1b[0m\r\n",
                "\r\n",
                "  Bora ver! Apareceram os dois cards limpos?\r\n",
            )
            .as_bytes(),
        );

        let blocks = term.visible_copy_blocks();
        assert_eq!(blocks.len(), 2, "blocks: {blocks:?}");
        assert_eq!(blocks[0].kind, BlockKind::Quoted);
        assert_eq!(
            term.copy_block_text(&blocks[0]),
            "Pessoal, deploy concluído em produção e monitoramento estável!"
        );
        assert_eq!(blocks[1].kind, BlockKind::Code);
        assert!(blocks[1].is_code);
        assert_eq!(
            term.copy_block_text(&blocks[1]),
            "echo \"testando card\"\nprintf \"ok\""
        );
    }

    #[test]
    fn matches_claude_plain_fenced_block_via_transcript_and_visual_tone_fallback() {
        // Exact Claude Code pattern: intro line in default fg, then an unbordered plain fenced
        // message rendered in a uniform softer fg with indented wrapped lines.
        let mut term = Term::new(110, 16);
        term.advance(
            concat!(
                "• Segue a mensagem para mandar no Teams.\r\n",
                "\r\n",
                "  \x1b[38;2;166;176;192mTurco, atualização da fila de conciliação (VSUS-2174).\x1b[0m\r\n",
                "\r\n",
                "  \x1b[38;2;166;176;192m1. Juliana: cobrança duplicada.\x1b[0m\r\n",
                "     \x1b[38;2;166;176;192mNesses três casos, a Pagar.me tentou cancelar a cobrança e falhou. Só o suporte da\x1b[0m\r\n",
                "  \x1b[38;2;166;176;192mPagar.me consegue estornar.\x1b[0m\r\n",
                "\r\n",
                "  \x1b[38;2;166;176;192mVocê consegue abrir o chamado? Se não for com você, me diz quem faz.\x1b[0m\r\n",
                "\r\n",
                "\x1b[2mCooked for 18s · done 10:56 AM\x1b[0m\r\n",
            )
            .as_bytes(),
        );

        // 1. Even WITHOUT any transcript JSONL, visual toned-block detection wraps the exact
        // message (excluding intro and footer) and smart-unwraps the wrapped indented line.
        let toned = term.visible_copy_blocks();
        assert_eq!(toned.len(), 1, "toned blocks: {toned:?}");
        assert_eq!(toned[0].kind, BlockKind::Toned);
        assert_eq!(toned[0].rect[1], 2);
        assert_eq!(toned[0].rect[3], 9);
        assert!(
            term.copy_block_text(&toned[0])
                .contains("Só o suporte da Pagar.me consegue estornar."),
            "got: {}",
            term.copy_block_text(&toned[0])
        );

        // 2. WITH a Claude JSONL transcript entry, BlockKind::Transcript matches with highest
        // priority and returns the exact original unwrapped Markdown block.
        let jsonl = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Segue a mensagem.\n\n```\nTurco, atualização da fila de conciliação (VSUS-2174).\n\n1. Juliana: cobrança duplicada.\n   Nesses três casos, a Pagar.me tentou cancelar a cobrança e falhou. Só o suporte da Pagar.me consegue estornar.\n\nVocê consegue abrir o chamado? Se não for com você, me diz quem faz.\n```"}]}}"#;
        let parsed = crate::copy::parse_transcript_jsonl_blocks(jsonl);
        assert_eq!(parsed.len(), 1);
        assert!(term.set_transcript_blocks(Arc::new(parsed)));

        let matched = term.visible_copy_blocks();
        assert_eq!(matched.len(), 1, "matched blocks: {matched:?}");
        assert_eq!(matched[0].kind, BlockKind::Transcript);
        assert_eq!(matched[0].rect[1], 2);
        assert_eq!(matched[0].rect[3], 9);
        assert_eq!(
            term.copy_block_text(&matched[0]),
            concat!(
                "Turco, atualização da fila de conciliação (VSUS-2174).\n\n",
                "1. Juliana: cobrança duplicada.\n",
                "   Nesses três casos, a Pagar.me tentou cancelar a cobrança e falhou. Só o suporte da Pagar.me consegue estornar.\n\n",
                "Você consegue abrir o chamado? Se não for com você, me diz quem faz."
            )
        );
    }

    #[test]
    fn matches_codex_untagged_fenced_block_with_short_greeting_and_closing() {
        let mut term = Term::new(60, 14);
        // Simulate Codex rendering a plain untagged fenced block wrapped onto narrower terminal rows
        // with zero borders, zero background, and default fg color.
        term.advance(
            concat!(
                "• Segue a mensagem pronta:\r\n",
                "\r\n",
                "  Pessoal, bom dia!\r\n",
                "\r\n",
                "  Concluí a análise do problema reportado e identifiquei a\r\n",
                "  causa da divergência.\r\n",
                "\r\n",
                "  A correção já foi implementada e validada em ambiente de\r\n",
                "  desenvolvimento.\r\n",
                "\r\n",
                "  Obrigado!\r\n",
            )
            .as_bytes(),
        );
        let codex_jsonl = r#"{"type":"event_msg","payload":{"type":"task_complete","last_agent_message":"Segue a mensagem pronta:\n\n```\nPessoal, bom dia!\n\nConcluí a análise do problema reportado e identifiquei a causa da divergência.\n\nA correção já foi implementada e validada em ambiente de desenvolvimento.\n\nObrigado!\n```"}}"#;
        let parsed = crate::copy::parse_transcript_jsonl_blocks(codex_jsonl);
        assert_eq!(parsed.len(), 1);
        assert!(!parsed[0].is_code);
        assert!(term.set_transcript_blocks(Arc::new(parsed)));

        let blocks = term.visible_copy_blocks();
        assert_eq!(blocks.len(), 1, "blocks: {blocks:?}");
        assert_eq!(blocks[0].kind, BlockKind::Transcript);
        assert_eq!(blocks[0].rect[1], 2);
        assert_eq!(blocks[0].rect[3], 11);
        assert_eq!(
            term.copy_block_text(&blocks[0]),
            concat!(
                "Pessoal, bom dia!\n\n",
                "Concluí a análise do problema reportado e identifiquei a causa da divergência.\n\n",
                "A correção já foi implementada e validada em ambiente de desenvolvimento.\n\n",
                "Obrigado!"
            )
        );
    }

    #[test]
    fn matches_codex_plain_multiline_reply_without_fences_or_quotes() {
        let mut term = Term::new(110, 16);
        // Exact Codex screen output from a plain reply (no backticks, no quotes, emojis absent
        // in font, `• ` prefix on line 0).
        term.advance(
            concat!(
                "• Olá, pessoal. Todos\r\n",
                "\r\n",
                "  PR aguardando review — ajusta [funcionalidade] para corrigir [problema] e permitir [resultado esperado].\r\n",
                "\r\n",
                "    [Chave da task] · [Título da task]\r\n",
                "    [Componente]: [repositório] — PR [número]\r\n",
                "    Task: [chave da task]\r\n",
                "\r\n",
                "  Links:\r\n",
                "\r\n",
                "  • PR: [link completo da PR]\r\n",
                "  • Task: [link completo da task]\r\n",
            )
            .as_bytes(),
        );
        let codex_jsonl = r#"{"type":"event_msg","payload":{"type":"task_complete","last_agent_message":"Olá, pessoal. Todos\n\nPR aguardando review — ajusta [funcionalidade] para corrigir [problema] e permitir [resultado esperado].\n\n🔍 [Chave da task] · [Título da task]  \n🔗 [Componente]: [repositório] — PR [número]  \n📋 Task: [chave da task]\n\nLinks:\n\n• PR: [link completo da PR]  \n• Task: [link completo da task]"}}"#;
        let parsed = crate::copy::parse_transcript_jsonl_blocks(codex_jsonl);
        assert_eq!(parsed.len(), 1);
        assert!(term.set_transcript_blocks(Arc::new(parsed)));

        let blocks = term.visible_copy_blocks();
        assert_eq!(blocks.len(), 1, "blocks: {blocks:?}");
        assert_eq!(blocks[0].kind, BlockKind::Transcript);
        assert_eq!(blocks[0].rect[1], 0);
        assert_eq!(blocks[0].rect[3], 12);
        let copied = term.copy_block_text(&blocks[0]);
        assert!(copied.starts_with("Olá, pessoal. Todos\n\nPR aguardando review"));
        assert!(copied.contains("🔍 [Chave da task]"));
        assert!(copied.ends_with("• Task: [link completo da task]"));
    }

    #[test]
    fn detects_claude_and_agy_prompt_composer_band_for_voice_button() {
        let mut term = Term::new(80, 10);
        let hr = "─".repeat(80);
        term.advance(format!("\r\n\r\n{hr}\r\n❯ \r\n{hr}\r\n? for shortcuts").as_bytes());
        // Cursor sits on row 3 (1-based row 4), col 2 (1-based col 3), inside the prompt band.
        term.advance(b"\x1b[4;3H");
        let snap = term.snapshot();
        assert_eq!(snap.voice_composer, Some([0, 3, 80, 4]));

        // Ink/React TUIs hide the hardware cursor (`DECTCEM` off) and Claude Code puts NBSP
        // (`\u{00a0}`) after `❯` before the reverse-video software cursor.
        let mut hidden = Term::new(80, 10);
        hidden.advance(
            format!("\x1b[?25l\r\n\r\n\r\n{hr}\r\n❯\u{00a0}\x1b[7mT\x1b[0mry \"write a test\"\r\n{hr}\r\n? for shortcuts").as_bytes(),
        );
        assert_eq!(hidden.snapshot().voice_composer, Some([0, 4, 80, 5]));

        // Multi-line dictated text reaching the right edge of row 0 anchors the mic cleanly on
        // the bottom line (where the right edge is free) so text never slides behind the button.
        let mut wrapped = Term::new(40, 10);
        let hr40 = "─".repeat(40);
        wrapped.advance(
            format!(
                "\x1b[?25l\r\n{hr40}\r\n> Texto bem longo que encosta na bordaa\r\n  continua aqui\r\n{hr40}\r\n◦ Recording 00:05"
            )
            .as_bytes(),
        );
        assert_eq!(wrapped.snapshot().voice_composer, Some([0, 3, 40, 4]));

        // Even when a long placeholder fills up to the right edge of a narrow window, the mic
        // stays fixed inside the composer row instead of jumping above/below the horizontal rules.
        let mut narrow = Term::new(72, 10);
        let hr72 = "─".repeat(72);
        narrow.advance(
            format!(
                "\x1b[?25l\r\n┃ esc to dismiss\r\n{hr72}\r\n> \x1b[7mA\x1b[0muto mode: edits & safe commands auto-approved (shift+tab to cycle)\r\n{hr72}\r\n? for shortcuts                       auto · Gemini 4 Neon · high"
            )
            .as_bytes(),
        );
        assert_eq!(narrow.snapshot().voice_composer, Some([0, 3, 72, 4]));

        // Plain screen without prompt rules returns None.
        let mut plain = Term::new(80, 10);
        plain.advance(b"hello world");
        assert_eq!(plain.snapshot().voice_composer, None);
    }

    #[test]
    fn voice_ui_busy_detects_recording_and_transcribing_footer() {
        let mut rec = Term::new(60, 8);
        rec.advance(b"\r\n\r\n\r\n\r\n\r\n\xe2\x97\xa6 Recording 00:05");
        assert!(rec.voice_ui_busy());

        let mut tr = Term::new(60, 8);
        tr.advance(b"\r\n\r\n\r\n\r\n\r\nTranscribing...");
        assert!(tr.voice_ui_busy());

        let mut idle = Term::new(60, 8);
        idle.advance(b"\r\n\r\n\r\n\r\n\r\n? for shortcuts");
        assert!(!idle.voice_ui_busy());
    }

    #[test]
    fn composer_prompt_text_extracts_single_multiline_and_empty_prompts() {
        let hr = "─".repeat(40);

        // Single-line prompt with leading `❯`.
        let mut single = Term::new(40, 8);
        single.advance(format!("\x1b[?25l\r\n{hr}\r\n❯ oi mundo\r\n{hr}\r\n").as_bytes());
        assert_eq!(single.composer_prompt_text().as_deref(), Some("oi mundo"));

        // Empty prompt with software cursor returns Some("").
        let mut empty = Term::new(40, 8);
        empty.advance(format!("\x1b[?25l\r\n{hr}\r\n> \x1b[7m \x1b[0m\r\n{hr}\r\n").as_bytes());
        assert_eq!(empty.composer_prompt_text().as_deref(), Some(""));

        // Multi-line wrapped dictation (>8 rows) is captured in full with leading `>` stripped.
        let mut multi = Term::new(40, 16);
        let mut body = String::from("> line1");
        for i in 2..=10 {
            body.push_str(&format!("\r\nline{i}"));
        }
        multi.advance(format!("\x1b[?25l\r\n{hr}\r\n{body}\r\n{hr}\r\n").as_bytes());
        assert_eq!(
            multi.composer_prompt_text().as_deref(),
            Some("line1 line2 line3 line4 line5 line6 line7 line8 line9 line10")
        );

        // Plain screen without composer rules returns None.
        let mut plain = Term::new(40, 8);
        plain.advance(b"just normal output");
        assert_eq!(plain.composer_prompt_text(), None);
    }

    #[test]
    fn search_finds_scrollback_accents_and_soft_wraps_and_stamps_highlights() {
        let mut term = Term::new(16, 4);
        // Push lines into scrollback including accented Portuguese text and a soft-wrapped match.
        term.advance(b"primeira acao\r\n");
        term.advance(b"segunda A\xc3\x87\xc3\x83O\r\n");
        term.advance(b"zzzzzzzzzzzzWORD_SPLIT_HERE\r\n");
        term.advance(b"quarta linha\r\n");
        term.advance(b"quinta linha\r\n");
        term.advance(b"sexta acao");

        // Case-insensitive matches across scrollback and live screen.
        let ci = term.search("acao", false);
        assert_eq!(ci.len(), 2);
        assert_eq!(ci[0].start.1, 0);
        assert_eq!(ci[1].start.1, term.dropped + term.scrollback.len() as u64 + 3);

        // Case-sensitive distinguishes uppercase accented match.
        let cs = term.search("AÇÃO", true);
        assert_eq!(cs.len(), 1);
        assert_eq!(cs[0].start.1, 1);

        // Soft-wrapped match spanning two rows.
        let wrapped = term.search("WORD_SPLIT_HERE", false);
        assert_eq!(wrapped.len(), 1);
        assert!(wrapped[0].end.1 > wrapped[0].start.1);

        // scroll_to_line centers an off-screen scrollback line.
        term.scroll_to_line(0);
        assert_eq!(term.view_top(), 0);
        // Calling again for an already-visible line keeps viewport unchanged.
        term.scroll_to_line(1);
        assert_eq!(term.view_top(), 0);

        // Highlights stamp SEARCH_ACTIVE and SEARCH_MATCH onto snapshot cells and clear cleanly.
        term.set_search_highlights(ci.clone(), Some(0));
        let snap = term.snapshot();
        let row0 = &snap.cells[..16];
        assert!(row0[9].flags & SEARCH_ACTIVE != 0);
        assert!(row0[12].flags & SEARCH_ACTIVE != 0);
        assert!(row0[0].flags & (SEARCH_ACTIVE | SEARCH_MATCH) == 0);

        // Highlighting the second match while scrolled up leaves inactive bit on row 0.
        term.set_search_highlights(ci, Some(1));
        let snap2 = term.snapshot();
        assert!(snap2.cells[9].flags & SEARCH_MATCH != 0);
        assert!(snap2.cells[9].flags & SEARCH_ACTIVE == 0);

        term.clear_search_highlights();
        let snap3 = term.snapshot();
        assert!(snap3.cells[9].flags & (SEARCH_MATCH | SEARCH_ACTIVE) == 0);
    }

    #[test]
    fn disabling_copy_blocks_suppresses_detection_and_snapshot_blocks() {
        let mut term = Term::new(80, 12);
        term.advance(
            concat!(
                "warning: method `combines_text_and_card` is never used\r\n",
                "4498 | impl Document {\r\n",
                "     | -------------- method in this implementation\r\n",
                "4737 |     pub fn combines_text_and_card(&self) -> bool {\r\n",
                "     |            ^^^^^^^^^^^^^^^^^^^^^^\r\n",
            )
            .as_bytes(),
        );
        assert!(
            !term.visible_copy_blocks().is_empty(),
            "expected quoted lines to be detected when copy blocks are enabled"
        );

        assert!(term.set_copy_blocks_enabled(false));
        assert!(!term.set_copy_blocks_enabled(false));
        assert!(term.visible_copy_blocks().is_empty());
        assert!(term.snapshot().copy_blocks.is_empty());

        assert!(term.set_copy_blocks_enabled(true));
        assert!(!term.visible_copy_blocks().is_empty());
        assert!(!term.snapshot().copy_blocks.is_empty());
    }

    #[test]
    fn render_remote_html_strips_apc_dcs_osc_and_preserves_colors_and_cursor() {
        let mut term = Term::new(40, 6);
        let before = term.remote_stamp();
        // Kitty graphics APC, DCS payload, OSC title, and colored text with XSS chars.
        term.advance(
            b"\x1b]0;Claude Code\x07\x1b_Gf=100,a=T;iVBORw0KGgoAAAANSUhEUg==\x1b\\\x1bP+q544e\x1b\\\x1b[38;2;240;167;125mhello <world>\x1b[0m",
        );
        let html = term.render_remote_html(20);
        assert_ne!(term.remote_stamp(), before);
        assert!(!html.contains("iVBOR"), "Kitty graphics payload must not leak: {html}");
        assert!(!html.contains("+q544e"), "DCS payload must not leak: {html}");
        assert!(!html.contains("Claude Code"), "OSC title must not leak: {html}");
        assert!(html.contains("#f0a77d"), "truecolor fg should render: {html}");
        assert!(html.contains("hello &lt;world&gt;"), "text should be HTML-escaped: {html}");
        assert!(html.contains(r#"class="cur""#), "cursor should be marked: {html}");

        // Alt screen must not mix primary scrollback lines into remote HTML.
        term.advance(b"\x1b[?1049hALT_ONLY");
        let alt_html = term.render_remote_html(20);
        assert!(alt_html.contains("ALT_ONLY"));
        assert!(!alt_html.contains("hello"));
    }
}

fn push_hex_prop(out: &mut String, prop: &str, packed: u32) {
    use std::fmt::Write;
    let r = packed & 0xFF;
    let g = (packed >> 8) & 0xFF;
    let b = (packed >> 16) & 0xFF;
    let _ = write!(out, "{prop}#{r:02x}{g:02x}{b:02x};");
}
