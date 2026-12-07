//! Smart copy reflow and Level-A copyable block detection for LLM CLIs.
//!
//! Two complementary pieces solve hard-wrapped terminal output when pasting into chat apps
//! like Microsoft Teams:
//! 1. [`smart_unwrap`] joins terminal soft-wraps and TUI hard-wrapped prose paragraphs while
//!    preserving code blocks, bullet lists, headings, tables, and intentional line breaks.
//! 2. [`detect_blocks`] finds visually delimited blocks on the visible cell grid (boxed panels,
//!    fenced code blocks, shaded background cards, and Markdown blockquotes) so the renderer
//!    can wrap them in a rounded card with a one-click Copy button.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use unicode_width::UnicodeWidthChar;

use crate::agent::Agent;
use crate::cell::{Cell, DIM, SPACER, WIDE};

/// Maximum number of visible copy cards emitted per frame.
pub const MAX_COPY_BLOCKS: usize = 16;

/// Maximum lines scanned above or below the viewport to capture a partially scrolled block.
pub const BLOCK_SCAN_LIMIT: usize = 128;

const TRANSCRIPT_TAIL_BYTES: u64 = 192 * 1024;
const MAX_TRANSCRIPT_BLOCKS: usize = 24;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockKind {
    /// Exact fenced/quoted block matched against the active local AI session transcript.
    Transcript,
    /// Box-bordered container (`╭─╮` / `┌─┐` / `╔═╗` … `╰─╯` / `└─┘` / `╚═╝`).
    Boxed,
    /// Distinct non-default background card (code block or highlighted message card).
    Shaded,
    /// Markdown blockquote / callout (`│ `, `┃ `, `▎ `, `▏ `, `▍ `, `| `).
    Quoted,
    /// Literal fenced block (` ```lang ` … ` ``` `).
    Fenced,
    /// Code block bounded by matching top and bottom horizontal rules (`────────` … `────────`),
    /// as rendered by Antigravity CLI (`agy`) and similar Markdown TUIs.
    Ruled,
    /// Indented syntax-highlighted code block (distinct non-default syntax colors, bounded by
    /// blank lines or unindented prose), as rendered by `agy`, Claude Code, and Codex.
    Code,
    /// Indented uniform non-default-tone block (e.g. Claude Code plain fenced text block).
    Toned,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranscriptBlock {
    /// Original unwrapped text inside the Markdown fenced block or blockquote.
    pub content: String,
    /// True for code blocks; false for prose/text/message blocks.
    pub is_code: bool,
    /// Normalized leading signature of the first non-empty line (no whitespace, lowercase).
    pub first_sig: String,
    /// Normalized leading signature across the start of the block (handles short lines like `"Bom dia!"`).
    pub head_sig: String,
    /// Normalized trailing signature of the last non-empty line (no whitespace, lowercase).
    pub last_sig: String,
    /// Normalized trailing signature across the end of the block (handles short lines like `"Obrigado!"` / `"}"`).
    pub tail_sig: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CopyBlock {
    /// Visible grid rectangle `[left, top, right, bottom]` in cell coordinates (`right`/`bottom` exclusive).
    pub rect: [u16; 4],
    /// Full absolute line range `(start_line, end_line)` inclusive (may extend past the viewport).
    pub lines: (u64, u64),
    /// Interior column range `(inner_left, inner_right)` excluding outer borders/gutter.
    pub inner_cols: (u16, u16),
    pub kind: BlockKind,
    /// True for code blocks (preserve explicit line breaks; only join soft-wraps and strip chrome).
    /// False for prose/quote blocks (apply smart hard-wrap reflow for chat/Teams).
    pub is_code: bool,
    /// Index into `Term`'s cached `TranscriptBlock` list when matched via `BlockKind::Transcript`.
    pub transcript_index: Option<u16>,
}

/// One visual row prepared for [`smart_unwrap`].
#[derive(Clone, Debug)]
pub struct RawLine {
    /// Text extracted from this row (trailing spaces preserved when `soft_wrapped` is true).
    pub text: String,
    /// True when the terminal autowrapped from the end of this row onto the next row.
    pub soft_wrapped: bool,
    /// Visual leading-space indent of the full screen row inside its containing region.
    pub indent: usize,
    /// Visual end column (exclusive) of the full screen row inside its containing region.
    pub content_end: usize,
    /// Effective width of the containing region (box interior or terminal width).
    pub region_width: usize,
    /// True on the first line when the user started selecting past column 0.
    pub partial_start: bool,
}

/// A line view used by [`detect_blocks`] so detection does not depend on `Term` internals.
pub struct LineView<'a> {
    pub cells: &'a [Cell],
    pub wrapped: bool,
}

#[derive(Clone, Debug)]
struct LogicalLine {
    text: String,
    indent: usize,
    content_end: usize,
    region_width: usize,
    partial_start: bool,
}

/// Cleans and unwraps extracted terminal lines.
///
/// - Soft-wrapped rows (`RawLine::soft_wrapped`) are always joined directly without `\n`.
/// - Shared outer box borders (`│ ... │`), quote gutters (`│ ` / `┃ ` / `▎ `), and common
///   leading indentation are stripped.
/// - When `preserve_code_breaks` is `false`, TUI hard-wrapped prose paragraphs and wrapped
///   bullet items are reflowed into continuous lines using the inverse greedy word-wrap test,
///   while preserving blank lines, list boundaries, headings, tables, and code snippets.
pub fn smart_unwrap(lines: &[RawLine], preserve_code_breaks: bool) -> String {
    if lines.is_empty() {
        return String::new();
    }

    // 1. Merge terminal soft-wraps into logical lines.
    let mut logical: Vec<LogicalLine> = Vec::with_capacity(lines.len());
    let mut idx = 0;
    while idx < lines.len() {
        let first = &lines[idx];
        let mut combined = first.text.clone();
        let mut end_col = first.content_end;
        let region_width = first.region_width;
        let mut wrapped = first.soft_wrapped;
        let mut spanned = false;
        while wrapped && idx + 1 < lines.len() {
            idx += 1;
            spanned = true;
            let next = &lines[idx];
            combined.push_str(&next.text);
            end_col = next.content_end;
            wrapped = next.soft_wrapped;
        }
        while combined.ends_with(' ') {
            combined.pop();
        }
        logical.push(LogicalLine {
            text: combined,
            indent: first.indent,
            content_end: if spanned { region_width } else { end_col },
            region_width,
            partial_start: first.partial_start,
        });
        idx += 1;
    }

    // 2. Dedent common outer margin, strip shared box borders / quote gutters / lone AI turn marker, then dedent inner content.
    dedent_logical(&mut logical);
    strip_shared_box(&mut logical);
    strip_shared_quote(&mut logical);
    normalize_lone_turn_marker(&mut logical, preserve_code_breaks);
    dedent_logical(&mut logical);

    if preserve_code_breaks {
        return logical
            .into_iter()
            .map(|line| line.text)
            .collect::<Vec<_>>()
            .join("\n");
    }

    // 3. Reflow contiguous non-blank prose runs.
    let mut out_lines: Vec<String> = Vec::with_capacity(logical.len());
    let mut i = 0;
    while i < logical.len() {
        if logical[i].text.trim().is_empty() {
            out_lines.push(String::new());
            i += 1;
            continue;
        }
        let start = i;
        while i < logical.len() && !logical[i].text.trim().is_empty() {
            i += 1;
        }
        let run = &logical[start..i];
        reflow_run(run, &mut out_lines);
    }

    out_lines.join("\n")
}

fn strip_shared_box(lines: &mut Vec<LogicalLine>) {
    let non_empty: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, l)| !l.text.trim().is_empty())
        .map(|(i, _)| i)
        .collect();
    if non_empty.len() < 2 {
        return;
    }

    let first_idx = non_empty[0];
    let last_idx = *non_empty.last().unwrap();
    let drop_top = is_box_horizontal_rule(lines[first_idx].text.trim());
    let drop_bot = last_idx > first_idx && is_box_horizontal_rule(lines[last_idx].text.trim());

    let interior_indices: Vec<usize> = non_empty
        .iter()
        .copied()
        .filter(|&i| !(drop_top && i == first_idx) && !(drop_bot && i == last_idx))
        .collect();
    if interior_indices.is_empty() {
        return;
    }

    let all_boxed = interior_indices.iter().all(|&i| {
        let trimmed = lines[i].text.trim();
        let mut chars = trimmed.chars();
        let Some(first) = chars.next() else {
            return false;
        };
        let Some(last) = chars.next_back() else {
            return false;
        };
        is_box_vertical_char(first) && is_box_vertical_char(last)
    });
    if !all_boxed {
        return;
    }

    let mut next = Vec::with_capacity(lines.len());
    for (i, mut line) in lines.drain(..).enumerate() {
        if (drop_top && i == first_idx) || (drop_bot && i == last_idx) {
            continue;
        }
        if line.text.trim().is_empty() {
            next.push(line);
            continue;
        }
        let trimmed = line.text.trim();
        let mut chars = trimmed.chars();
        let left_ch = chars.next();
        let right_ch = chars.next_back();
        if left_ch.is_some_and(is_box_vertical_char) && right_ch.is_some_and(is_box_vertical_char) {
            let inner_raw = chars.as_str();
            let inner_width = display_width(inner_raw);
            let inner = inner_raw.trim_end();
            let indent = leading_spaces(inner);
            let content_end = display_width(inner);
            line.text = inner.to_string();
            line.indent = indent;
            line.content_end = content_end;
            line.region_width = inner_width.max(content_end);
        }
        next.push(line);
    }
    *lines = next;
}

fn is_quoted_logical_line(text: &str) -> Option<(usize, char)> {
    let lead = leading_spaces(text);
    let trimmed = &text[lead..];
    let mut chars = trimmed.chars();
    let first = chars.next()?;
    if !is_quote_bar_char(first) {
        return None;
    }
    let rest = chars.as_str();
    let ok_sep = rest.is_empty() || rest.starts_with(' ');
    // Do not strip table rows containing interior vertical separators.
    let has_other_bar = rest.chars().any(|c| is_box_vertical_char(c) || c == '|');
    (ok_sep && !has_other_bar).then_some((lead, first))
}

fn strip_quote_prefix(line: &mut LogicalLine, lead: usize) {
    let after_lead = &line.text[lead..];
    let mut chars = after_lead.chars();
    let Some(bar) = chars.next() else {
        return;
    };
    let mut rest = chars.as_str();
    let mut stripped_cols = lead + char_width(bar);
    if let Some(after_space) = rest.strip_prefix(' ') {
        rest = after_space;
        stripped_cols += 1;
    }
    let owned = rest.to_string();
    let indent = leading_spaces(&owned);
    let content_end = display_width(&owned);
    line.text = owned;
    line.indent = indent;
    line.content_end = content_end;
    line.region_width = line.region_width.saturating_sub(stripped_cols).max(content_end);
}

fn strip_shared_quote(lines: &mut [LogicalLine]) {
    let non_empty: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, l)| !l.text.trim().is_empty())
        .map(|(i, _)| i)
        .collect();
    if non_empty.is_empty() {
        return;
    }

    // Fast path: every non-empty line is quoted (handles 1-line blockquotes too).
    if non_empty
        .iter()
        .all(|&i| is_quoted_logical_line(&lines[i].text).is_some())
    {
        for &i in &non_empty {
            if let Some((lead, _)) = is_quoted_logical_line(&lines[i].text) {
                strip_quote_prefix(&mut lines[i], lead);
            }
        }
        return;
    }

    // Mixed selection (e.g. heading + blockquote): strip contiguous runs of 2+ matching quote lines.
    let mut idx = 0;
    while idx < lines.len() {
        let Some((lead, bar_ch)) = is_quoted_logical_line(&lines[idx].text) else {
            idx += 1;
            continue;
        };
        let start = idx;
        while idx < lines.len()
            && is_quoted_logical_line(&lines[idx].text) == Some((lead, bar_ch))
        {
            idx += 1;
        }
        if idx - start >= 2 {
            for line in &mut lines[start..idx] {
                strip_quote_prefix(line, lead);
            }
        }
    }
}

fn dedent_logical(lines: &mut [LogicalLine]) {
    let min_indent = lines
        .iter()
        .enumerate()
        .filter(|(i, l)| !l.text.trim().is_empty() && !(*i == 0 && l.partial_start))
        .map(|(_, l)| leading_spaces(&l.text))
        .min()
        .unwrap_or(0);
    if min_indent == 0 {
        return;
    }
    for (i, line) in lines.iter_mut().enumerate() {
        if line.text.trim().is_empty() {
            line.text.clear();
            line.indent = 0;
            line.content_end = 0;
            continue;
        }
        if i == 0 && line.partial_start {
            line.indent = line.indent.saturating_sub(min_indent);
            line.content_end = line.content_end.saturating_sub(min_indent);
            line.region_width = line.region_width.saturating_sub(min_indent).max(line.content_end);
            continue;
        }
        let drop = min_indent.min(leading_spaces(&line.text));
        line.text = line.text[drop..].to_string();
        line.indent = line.indent.saturating_sub(drop);
        line.content_end = line.content_end.saturating_sub(drop);
        line.region_width = line.region_width.saturating_sub(drop).max(line.content_end);
    }
}

fn reflow_run(run: &[LogicalLine], out: &mut Vec<String>) {
    if run.len() <= 1 || looks_like_code_run(run) {
        for line in run {
            out.push(line.text.clone());
        }
        return;
    }

    let region_w = run.iter().map(|l| l.region_width).max().unwrap_or(0);
    // Very narrow terminals (e.g. tiny test grids) skip hard-wrap reflow.
    if region_w < 20 {
        for line in run {
            out.push(line.text.clone());
        }
        return;
    }

    let max_end = run.iter().map(|l| l.content_end).max().unwrap_or(0);
    let min_wrap = if region_w < 58 {
        (region_w * 72 / 100).clamp(20, 42)
    } else {
        (region_w * 55 / 100).clamp(42, 68)
    }
    .min(region_w);
    let wrap_col = max_end.max(min_wrap);

    let mut current = run[0].text.clone();
    let mut prev_meta = &run[0];
    let mut active_body_indent = hanging_body_indent(prev_meta);

    for next in &run[1..] {
        if should_join_hard_wrap(prev_meta, next, active_body_indent, wrap_col) {
            let next_trimmed = next.text.trim_start();
            join_prose_fragments(&mut current, next_trimmed);
            // Preserve the paragraph/list body indent for further wrapped lines of the same item.
            prev_meta = next;
        } else {
            out.push(current);
            current = next.text.clone();
            prev_meta = next;
            active_body_indent = hanging_body_indent(prev_meta);
        }
    }
    out.push(current);
}

fn should_join_hard_wrap(
    cur: &LogicalLine,
    next: &LogicalLine,
    active_body_indent: usize,
    wrap_col: usize,
) -> bool {
    let cur_trimmed = cur.text.trim();
    let next_trimmed = next.text.trim_start();
    if cur_trimmed.is_empty() || next_trimmed.is_empty() {
        return false;
    }
    if is_standalone_line(cur_trimmed) || starts_structural_item(next_trimmed) {
        return false;
    }
    if ends_like_code(cur_trimmed) {
        return false;
    }

    // Continuation lines match the paragraph indent, active hanging-list indent, or drop back
    // to the outer block margin after an indented first line hits the wrap edge.
    let indent_ok = next.indent == cur.indent
        || next.indent == active_body_indent
        || next.indent < cur.indent
        || (cur.partial_start && next.indent <= cur.indent + 4);
    if !indent_ok {
        return false;
    }

    let first_word_w = first_token_width(next_trimmed);
    if first_word_w == 0 {
        return false;
    }

    // Inverse greedy word-wrap condition: the first word of `next` would not have fit on `cur`.
    let hyphen_wrap = is_hyphen_join(cur_trimmed, next_trimmed);
    let needed = if hyphen_wrap {
        cur.content_end + first_word_w
    } else {
        cur.content_end + 1 + first_word_w
    };
    needed > wrap_col
}

fn join_prose_fragments(dst: &mut String, next_trimmed: &str) {
    if is_hyphen_join(dst, next_trimmed) {
        dst.push_str(next_trimmed);
    } else {
        if !dst.ends_with(' ') {
            dst.push(' ');
        }
        dst.push_str(next_trimmed);
    }
}

fn is_hyphen_join(cur: &str, next: &str) -> bool {
    let mut chars = cur.chars().rev();
    if chars.next() != Some('-') {
        return false;
    }
    let prev_ok = chars.next().is_some_and(|ch| ch.is_alphanumeric());
    let next_ok = next.chars().next().is_some_and(|ch| ch.is_alphanumeric());
    prev_ok && next_ok
}

fn hanging_body_indent(line: &LogicalLine) -> usize {
    let trimmed = line.text.trim_start();
    if let Some(marker_w) = list_or_turn_marker_width(trimmed) {
        line.indent + marker_w
    } else {
        line.indent
    }
}

fn list_or_turn_marker_width(trimmed: &str) -> Option<usize> {
    for prefix in [
        "- ", "* ", "+ ", "• ", "◦ ", "▪ ", "▸ ", "▹ ", "● ", "⏺ ", "○ ", "→ ", "– ", "— ",
    ] {
        if trimmed.starts_with(prefix) {
            return Some(display_width(prefix));
        }
    }
    // Numbered list (`1. `, `12) `)
    let bytes = trimmed.as_bytes();
    let mut d = 0;
    while d < bytes.len() && bytes[d].is_ascii_digit() && d < 4 {
        d += 1;
    }
    if d > 0 && d + 1 < bytes.len() && matches!(bytes[d], b'.' | b')') && bytes[d + 1] == b' ' {
        return Some(d + 2);
    }
    None
}

fn starts_structural_item(trimmed: &str) -> bool {
    if list_or_turn_marker_width(trimmed).is_some() {
        return true;
    }
    // Single-letter list (`a) `, `b) `)
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b')' && bytes[2] == b' ' {
        return true;
    }
    // Markdown heading (`# `, `## `, ...)
    let hashes = bytes.iter().take_while(|&&b| b == b'#').count();
    if hashes > 0 && hashes <= 6 && bytes.get(hashes) == Some(&b' ') {
        return true;
    }
    // Prompt / fence / quote / rule / table
    if trimmed.starts_with("```")
        || trimmed.starts_with("~~~")
        || trimmed.starts_with("> ")
        || trimmed.starts_with("$ ")
        || trimmed.starts_with("❯ ")
        || trimmed.starts_with("› ")
        || trimmed.starts_with(">>> ")
    {
        return true;
    }
    matches!(
        trimmed.chars().next(),
        Some('│' | '┃' | '▎' | '▏' | '▍' | '╭' | '╰' | '┌' | '└' | '├' | '─' | '═' | '|')
    )
}

fn is_standalone_line(trimmed: &str) -> bool {
    if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
        return true;
    }
    // Heading
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if hashes > 0 && hashes <= 6 && trimmed.as_bytes().get(hashes) == Some(&b' ') {
        return true;
    }
    // Horizontal rule
    if trimmed.chars().count() >= 3
        && trimmed
            .chars()
            .all(|ch| matches!(ch, '-' | '─' | '═' | '=' | '_' | '*' | ' '))
        && trimmed.chars().any(|ch| ch != ' ')
    {
        return true;
    }
    // Table row with interior pipe/border
    if trimmed.starts_with('|') || trimmed.ends_with('|') || trimmed.contains(" │ ") {
        return true;
    }
    false
}

fn ends_like_code(trimmed: &str) -> bool {
    trimmed.ends_with('{')
        || trimmed.ends_with('}')
        || trimmed.ends_with(';')
        || trimmed.ends_with('\\')
        || trimmed.ends_with("=>")
        || trimmed.ends_with("->")
        || trimmed.ends_with("::")
}

fn looks_like_code_run(run: &[LogicalLine]) -> bool {
    let mut code_signals = 0usize;
    let mut indent_jumps = 0usize;
    let mut prev_indent = run[0].indent;
    let mut prev_was_list = list_or_turn_marker_width(run[0].text.trim_start()).is_some();

    for (idx, line) in run.iter().enumerate() {
        let trimmed = line.text.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            return true;
        }
        if ends_like_code(trimmed) || starts_with_code_keyword(trimmed) {
            code_signals += 1;
        }
        if idx > 0 && line.indent >= prev_indent + 2 && !prev_was_list {
            indent_jumps += 1;
        }
        prev_indent = line.indent;
        prev_was_list = list_or_turn_marker_width(trimmed).is_some();
    }
    code_signals >= 2 || (code_signals >= 1 && indent_jumps >= 1)
}

fn starts_with_code_keyword(trimmed: &str) -> bool {
    for kw in [
        "fn ", "pub fn ", "let ", "const ", "struct ", "enum ", "impl ", "use ", "def ", "class ",
        "import ", "from ", "return ", "function ", "export ", "async ", "SELECT ", "INSERT ",
        "UPDATE ", "DELETE ", "CREATE ", "printf ", "curl ", "docker ", "kubectl ", "git ",
        "cargo ", "npm ", "pnpm ", "yarn ", "python", "bash ",
    ] {
        if trimmed.starts_with(kw) {
            return true;
        }
    }
    false
}

fn normalize_lone_turn_marker(lines: &mut [LogicalLine], preserve_code_breaks: bool) {
    if preserve_code_breaks {
        return;
    }
    let Some(first_idx) = lines.iter().position(|l| !l.text.trim().is_empty()) else {
        return;
    };
    let lead = leading_spaces(&lines[first_idx].text);
    let rest = &lines[first_idx].text[lead..];
    let marker = if rest.starts_with("● ") {
        "● "
    } else if rest.starts_with("⏺ ") {
        "⏺ "
    } else {
        return;
    };
    if lines
        .iter()
        .skip(first_idx + 1)
        .any(|l| l.text.trim_start().starts_with(marker))
    {
        return;
    }
    let pad = " ".repeat(lead + display_width(marker));
    let body = rest[marker.len()..].to_string();
    lines[first_idx].text = format!("{pad}{body}");
    lines[first_idx].indent = lead + display_width(marker);
}

fn first_token_width(trimmed: &str) -> usize {
    trimmed
        .split_whitespace()
        .next()
        .map(display_width)
        .unwrap_or(0)
}

fn leading_spaces(s: &str) -> usize {
    s.bytes().take_while(|&b| b == b' ').count()
}

fn display_width(s: &str) -> usize {
    s.chars().map(char_width).sum()
}

fn char_width(ch: char) -> usize {
    UnicodeWidthChar::width(ch).unwrap_or(0)
}

fn is_box_vertical_char(ch: char) -> bool {
    matches!(ch, '│' | '┃' | '║')
}

fn is_quote_bar_char(ch: char) -> bool {
    matches!(ch, '│' | '┃' | '▎' | '▏' | '▍' | '|')
}

fn is_box_horizontal_rule(trimmed: &str) -> bool {
    let mut chars = trimmed.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    let Some(last) = chars.next_back() else {
        return false;
    };
    let corners = matches!(
        (first, last),
        ('╭', '╮') | ('╰', '╯') | ('┌', '┐') | ('└', '┘') | ('╔', '╗') | ('╚', '╝') | ('├', '┤')
    );
    if !corners {
        return false;
    }
    let mid = chars.as_str();
    let rule_count = mid.chars().filter(|c| matches!(c, '─' | '═' | '━')).count();
    rule_count >= 4
}

// ---------------------------------------------------------------------------
// Level-A copyable block detection
// ---------------------------------------------------------------------------

/// Detects Level-A visually delimited copyable blocks on the visible terminal viewport.
///
/// Priority order prevents overlapping cards: `Boxed > Fenced > Shaded > Quoted`.
/// `get_line` returns the line at absolute buffer index `idx` (where `vis_start` is row 0
/// of the viewport and `abs_base` is `Term::dropped`, so `abs_line = abs_base + idx as u64`).
#[allow(clippy::too_many_arguments)]
pub fn detect_blocks<'a, F, N>(
    vis_start: usize,
    total_lines: usize,
    abs_base: u64,
    cols: u16,
    rows: u16,
    default_fg: u32,
    default_bg: u32,
    composer: Option<[u16; 4]>,
    cursor: Option<(u16, u16)>,
    transcript_blocks: &[TranscriptBlock],
    get_line: F,
    get_norm: N,
) -> Vec<CopyBlock>
where
    F: Fn(usize) -> Option<LineView<'a>>,
    N: Fn(usize) -> Arc<str>,
{
    if cols < 16 || rows < 3 {
        return Vec::new();
    }
    let vis_end = (vis_start + usize::from(rows)).min(total_lines);
    let mut blocks: Vec<CopyBlock> = Vec::new();
    let flags = viewport_flags(vis_start, vis_end, default_fg, default_bg, &get_line);

    if !transcript_blocks.is_empty() {
        detect_transcript_blocks(
            vis_start,
            vis_end,
            total_lines,
            abs_base,
            cols,
            rows,
            composer,
            cursor,
            transcript_blocks,
            &get_line,
            &get_norm,
            &mut blocks,
        );
    }
    if flags & F_FENCE != 0 {
        detect_fenced_blocks(
            vis_start,
            vis_end,
            total_lines,
            abs_base,
            cols,
            rows,
            composer,
            cursor,
            &get_line,
            &mut blocks,
        );
    }
    if flags & F_RULE != 0 {
        detect_ruled_blocks(
            vis_start,
            vis_end,
            total_lines,
            abs_base,
            cols,
            rows,
            composer,
            cursor,
            &get_line,
            &mut blocks,
        );
    }
    if flags & F_BOX != 0 {
        detect_boxed_blocks(
            vis_start,
            vis_end,
            total_lines,
            abs_base,
            cols,
            rows,
            default_bg,
            composer,
            cursor,
            &get_line,
            &mut blocks,
        );
    }
    if flags & F_SHADE != 0 {
        detect_shaded_blocks(
            vis_start,
            vis_end,
            total_lines,
            abs_base,
            cols,
            rows,
            default_bg,
            composer,
            cursor,
            &get_line,
            &mut blocks,
        );
    }
    if flags & F_QUOTE != 0 {
        detect_quoted_blocks(
            vis_start,
            vis_end,
            total_lines,
            abs_base,
            cols,
            rows,
            composer,
            cursor,
            &get_line,
            &mut blocks,
        );
    }
    if flags & F_INDENT != 0 {
        detect_syntax_code_blocks(
            vis_start,
            vis_end,
            total_lines,
            abs_base,
            cols,
            rows,
            default_fg,
            default_bg,
            composer,
            cursor,
            &get_line,
            &mut blocks,
        );
    }
    if flags & F_TONE != 0 {
        detect_toned_blocks(
            vis_start,
            vis_end,
            total_lines,
            abs_base,
            cols,
            rows,
            default_fg,
            default_bg,
            composer,
            cursor,
            &get_line,
            &mut blocks,
        );
    }

    // Exclude blocks overlapping or sitting below the active prompt composer (running task trays,
    // bottom toolbars, status strips), as well as dismissible CLI announcement banners.
    blocks.retain(|b| {
        if composer.is_some_and(|c| b.rect[3] > c[1]) {
            return false;
        }
        if b.kind == BlockKind::Transcript {
            return true;
        }
        let start_idx = b.lines.0.saturating_sub(abs_base) as usize;
        let end_idx = (b.lines.1.saturating_sub(abs_base) as usize).min(total_lines.saturating_sub(1));
        for cur in (start_idx..=end_idx).rev() {
            let Some(v) = get_line(cur) else { continue };
            let lo = usize::from(b.inner_cols.0).min(v.cells.len());
            let hi = usize::from(b.inner_cols.1).min(v.cells.len());
            let Some((c_start, c_end)) = content_bounds(v.cells, lo, hi) else { continue };
            let text = line_slice_text(v.cells, c_start, c_end);
            let trimmed = text
                .trim()
                .trim_matches(|ch| matches!(ch, '│' | '┃' | '║' | '|' | '─' | '━' | '═' | '╭' | '╰' | '┌' | '└' | '╮' | '╯' | '┐' | '┘'))
                .trim();
            if trimmed.is_empty() {
                continue;
            }
            return !is_dismissible_banner_hint(trimmed);
        }
        true
    });

    blocks.sort_by_key(|b| (b.rect[1], b.rect[0]));
    blocks.truncate(MAX_COPY_BLOCKS);
    blocks
}

const F_FENCE: u8 = 1 << 0;
const F_BOX: u8 = 1 << 1;
const F_RULE: u8 = 1 << 2;
const F_QUOTE: u8 = 1 << 3;
const F_SHADE: u8 = 1 << 4;
const F_INDENT: u8 = 1 << 5;
const F_TONE: u8 = 1 << 6;

/// One pass over the scan window. Detectors that cannot match are not started.
fn viewport_flags<'a, F>(
    vis_start: usize,
    vis_end: usize,
    default_fg: u32,
    default_bg: u32,
    get_line: &F,
) -> u8
where
    F: Fn(usize) -> Option<LineView<'a>>,
{
    let scan_lo = vis_start.saturating_sub(BLOCK_SCAN_LIMIT);
    let mut flags = 0u8;
    for idx in scan_lo..vis_end {
        let Some(view) = get_line(idx) else { continue };
        let visible = idx >= vis_start;
        flags |= line_flags(view.cells, default_fg, default_bg, visible);
        if flags == F_FENCE | F_BOX | F_RULE | F_QUOTE | F_SHADE | F_INDENT | F_TONE {
            break;
        }
    }
    flags
}

fn line_flags(cells: &[Cell], default_fg: u32, default_bg: u32, visible: bool) -> u8 {
    let mut flags = 0u8;
    let mut first_ink: Option<(usize, char)> = None;
    let mut fancy = false;
    for (col, cell) in cells.iter().copied().enumerate() {
        if cell.flags & SPACER != 0 {
            continue;
        }
        if visible && cell.bg != default_bg {
            flags |= F_SHADE;
        }
        if is_blank_cell(cell) {
            continue;
        }
        if cell.fg != default_fg || cell.flags & DIM != 0 {
            fancy = true;
        }
        let Some(ch) = cell_char(cell) else { continue };
        if first_ink.is_none() {
            first_ink = Some((col, ch));
        }
        if ch == '`' {
            flags |= F_FENCE;
        } else if matches!(
            ch,
            '╭' | '╮' | '╰' | '╯' | '┌' | '┐' | '└' | '┘' | '╔' | '╗' | '╚' | '╝' | '├' | '┤'
        ) {
            flags |= F_BOX;
        } else if matches!(ch, '─' | '━' | '═') {
            flags |= F_RULE;
        }
    }
    if visible
        && let Some((start, ch)) = first_ink
    {
        if (2..=16).contains(&start) {
            flags |= F_INDENT;
        }
        if (2..=12).contains(&start) && fancy {
            flags |= F_TONE;
        }
        if start < 9 && is_quote_bar_char(ch) {
            flags |= F_QUOTE;
        }
    }
    flags
}

fn overlaps_any(rect: [u16; 4], existing: &[CopyBlock]) -> bool {
    existing.iter().any(|b| rects_overlap(rect, b.rect))
}

fn rects_overlap(a: [u16; 4], b: [u16; 4]) -> bool {
    a[0] < b[2] && b[0] < a[2] && a[1] < b[3] && b[1] < a[3]
}

fn rect_contains_cursor(rect: [u16; 4], cursor: Option<(u16, u16)>) -> bool {
    cursor.is_some_and(|(col, row)| col >= rect[0] && col < rect[2] && row >= rect[1] && row < rect[3])
}

fn is_too_tall_for_card(vis_top: u16, vis_bottom: u16, rows: u16) -> bool {
    let h = vis_bottom.saturating_sub(vis_top);
    rows >= 12 && usize::from(h) * 100 >= usize::from(rows) * 85
}

thread_local! {
    static LINE_TEXT_POOL: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

struct LineBuf(String);

impl LineBuf {
    fn take() -> Self {
        let buf = LINE_TEXT_POOL.with(|pool| {
            pool.borrow_mut()
                .pop()
                .unwrap_or_else(|| String::with_capacity(128))
        });
        Self(buf)
    }

    fn blank() -> Self {
        Self(String::new())
    }
}

impl Drop for LineBuf {
    fn drop(&mut self) {
        self.0.clear();
        LINE_TEXT_POOL.with(|pool| {
            let mut pool = pool.borrow_mut();
            if pool.len() < 8 {
                pool.push(std::mem::take(&mut self.0));
            }
        });
    }
}

impl std::ops::Deref for LineBuf {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for LineBuf {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

fn line_slice_text(cells: &[Cell], from: usize, to: usize) -> LineBuf {
    let mut out = LineBuf::take();
    let end = to.min(cells.len());
    let mut col = from.min(end);
    while col < end {
        let cell = cells[col];
        if cell.flags & SPACER != 0 {
            col += 1;
            continue;
        }
        let ch = if cell.cp == 0 {
            ' '
        } else {
            char::from_u32(cell.cp).unwrap_or(' ')
        };
        out.0.push(ch);
        col += if cell.flags & WIDE != 0 { 2 } else { 1 };
    }
    while out.0.ends_with(' ') {
        out.0.pop();
    }
    out
}

fn cell_char(cell: Cell) -> Option<char> {
    if cell.cp == 0 || cell.flags & SPACER != 0 {
        return None;
    }
    char::from_u32(cell.cp)
}

fn is_blank_cell(cell: Cell) -> bool {
    (cell.cp == 0 || cell.cp == u32::from(b' ')) && cell.flags & (WIDE | SPACER) == 0
}

fn content_bounds(cells: &[Cell], from: usize, to: usize) -> Option<(usize, usize)> {
    let end = to.min(cells.len());
    let start = from.min(end);
    let first = (start..end).find(|&c| !is_blank_cell(cells[c]))?;
    let last = (first..end).rfind(|&c| !is_blank_cell(cells[c]))?;
    let span_end = if cells[last].flags & WIDE != 0 {
        (last + 2).min(end)
    } else {
        last + 1
    };
    Some((first, span_end))
}

fn extract_box_border_label(cells: &[Cell], left: usize, right: usize) -> Option<String> {
    let inner = line_slice_text(cells, left + 1, right.saturating_sub(1));
    let label: String = inner
        .chars()
        .filter(|c| !matches!(c, '─' | '═' | '━'))
        .collect::<String>()
        .trim()
        .to_ascii_lowercase();
    (!label.is_empty()).then_some(label)
}

fn classify_lang_tag(tag: &str) -> Option<bool> {
    let first = tag.split_whitespace().next()?.trim_matches(|c: char| !c.is_alphanumeric() && c != '+' && c != '#');
    match first {
        "text" | "txt" | "plain" | "plaintext" | "md" | "markdown" | "message" | "teams" | "email" => Some(false),
        "bash" | "sh" | "zsh" | "fish" | "shell" | "console" | "rust" | "rs" | "python" | "py"
        | "js" | "javascript" | "ts" | "typescript" | "tsx" | "jsx" | "json" | "jsonc" | "yaml"
        | "yml" | "toml" | "sql" | "go" | "c" | "cpp" | "c++" | "h" | "hpp" | "java" | "kt"
        | "kotlin" | "swift" | "rb" | "ruby" | "php" | "html" | "css" | "scss" | "xml" | "diff"
        | "patch" | "dockerfile" | "docker" | "makefile" | "make" | "nix" | "lua" | "wgsl"
        | "glsl" | "hcl" | "tf" | "terraform" | "ini" | "conf" | "env" | "graphql" | "proto" => Some(true),
        _ => None,
    }
}

fn looks_like_code_cells<'a, F>(
    start_idx: usize,
    end_idx: usize,
    inner_left: usize,
    inner_right: usize,
    get_line: &F,
) -> bool
where
    F: Fn(usize) -> Option<LineView<'a>>,
{
    let mut fg_colors: Vec<u32> = Vec::new();
    let mut code_lines = 0usize;
    let mut non_empty = 0usize;
    let mut indents: Vec<usize> = Vec::new();

    for idx in start_idx..=end_idx {
        let Some(view) = get_line(idx) else { continue };
        let text = line_slice_text(view.cells, inner_left, inner_right);
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        non_empty += 1;
        indents.push(leading_spaces(&text));
        if ends_like_code(trimmed) || starts_with_code_keyword(trimmed) {
            code_lines += 1;
        }
        for cell in view.cells.iter().take(inner_right.min(view.cells.len())).skip(inner_left) {
            if !is_blank_cell(*cell) && !fg_colors.contains(&cell.fg) && fg_colors.len() < 8 {
                fg_colors.push(cell.fg);
            }
        }
    }
    if non_empty == 0 {
        return false;
    }
    // Syntax highlighting typically uses 3+ distinct foreground colors inside code blocks.
    if fg_colors.len() >= 3 && code_lines >= 1 {
        return true;
    }
    if code_lines * 2 >= non_empty && code_lines >= 2 {
        return true;
    }
    let min_i = indents.iter().copied().min().unwrap_or(0);
    let max_i = indents.iter().copied().max().unwrap_or(0);
    if max_i >= min_i + 4 && code_lines >= 1 {
        return true;
    }
    false
}

#[derive(Clone, Copy)]
struct BoxStyle {
    tl: char,
    tr: char,
    bl: char,
    br: char,
    v: char,
    h: char,
    dl: char,
    dr: char,
}

const BOX_STYLES: [BoxStyle; 3] = [
    BoxStyle { tl: '╭', tr: '╮', bl: '╰', br: '╯', v: '│', h: '─', dl: '├', dr: '┤' },
    BoxStyle { tl: '┌', tr: '┐', bl: '└', br: '┘', v: '│', h: '─', dl: '├', dr: '┤' },
    BoxStyle { tl: '╔', tr: '╗', bl: '╚', br: '╝', v: '║', h: '═', dl: '╠', dr: '╣' },
];

fn find_box_top(cells: &[Cell]) -> Option<(usize, usize, BoxStyle)> {
    let len = cells.len();
    // Require only blank cells before the top-left corner so code strings like `printf '╭──╮'` don't match.
    let left = (0..len).find(|&c| !is_blank_cell(cells[c]))?;
    let ch = cell_char(cells[left])?;
    let &style = BOX_STYLES.iter().find(|s| s.tl == ch)?;
    let right_corner = ((left + 9)..len).find(|&c| cell_char(cells[c]) == Some(style.tr))?;
    if cells[(right_corner + 1)..].iter().any(|c| !is_blank_cell(*c)) {
        return None;
    }
    let mut rule_cells = 0usize;
    let mut has_table_tee = false;
    for cell in &cells[(left + 1)..right_corner] {
        match cell_char(*cell) {
            Some(c) if c == style.h => rule_cells += 1,
            Some('┬' | '╦' | '┼' | '╬') => {
                has_table_tee = true;
                break;
            }
            _ => {}
        }
    }
    if !has_table_tee && rule_cells >= 4 {
        Some((left, right_corner + 1, style))
    } else {
        None
    }
}

fn is_box_bottom(cells: &[Cell], left: usize, right: usize, style: BoxStyle) -> bool {
    if right > cells.len() || right <= left + 2 {
        return false;
    }
    if cell_char(cells[left]) != Some(style.bl) || cell_char(cells[right - 1]) != Some(style.br) {
        return false;
    }
    let mut rule_cells = 0usize;
    for cell in &cells[(left + 1)..(right - 1)] {
        match cell_char(*cell) {
            Some(c) if c == style.h => rule_cells += 1,
            Some('┴' | '╩') => return false,
            _ => {}
        }
    }
    rule_cells >= 4
}

/// Grok Build's home mark is a braille bitmap, and its composer is a rounded box whose
/// only interior text is `❯`. Neither is a message to copy.
fn is_agent_chrome_box<'a, F>(top: usize, bot: usize, left: usize, right: usize, get_line: &F) -> bool
where
    F: Fn(usize) -> Option<LineView<'a>>,
{
    let mut braille = 0usize;
    let mut prompt = false;
    for cur in (top + 1)..bot {
        let Some(view) = get_line(cur) else {
            continue;
        };
        let inner = line_slice_text(view.cells, left + 1, right.saturating_sub(1));
        let trimmed = inner.trim();
        if trimmed.is_empty() {
            continue;
        }
        braille += trimmed
            .chars()
            .filter(|ch| ('\u{2800}'..='\u{28FF}').contains(ch))
            .count();
        if !prompt {
            let core: String = trimmed
                .chars()
                .filter(|ch| !ch.is_whitespace() && *ch != '\u{00a0}')
                .collect();
            prompt = matches!(core.as_str(), "❯" | ">" | "›" | "❯█" | "█")
                || (core.starts_with('❯') && core.chars().count() <= 2);
        }
    }
    braille >= 6 || prompt
}

/// Grok's pinned session header (`~/path`, `22k / 256k`, `[Dashboard]`) is chrome.
fn is_session_header(vis_top: u16, left: usize, right: usize, cols: u16, text: &str) -> bool {
    if vis_top > 3 {
        return false;
    }
    let width = right.saturating_sub(left);
    if width + 6 < usize::from(cols) && width * 4 < usize::from(cols) * 3 {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    lower.contains("[dashboard]")
        || lower.contains("context used")
        || lower.contains("% context")
        || looks_like_token_meter(&lower)
}

fn looks_like_token_meter(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                i += 1;
            }
            let suffix = i < bytes.len() && matches!(bytes[i], b'k' | b'm');
            if suffix {
                i += 1;
            }
            let mut j = i;
            while j < bytes.len() && bytes[j] == b' ' {
                j += 1;
            }
            if suffix && j < bytes.len() && bytes[j] == b'/' {
                j += 1;
                while j < bytes.len() && bytes[j] == b' ' {
                    j += 1;
                }
                if j < bytes.len() && bytes[j].is_ascii_digit() {
                    return true;
                }
            }
            i = start + 1;
        } else {
            i += 1;
        }
    }
    false
}

fn box_plain_text<'a, F>(top: usize, bot: usize, left: usize, right: usize, get_line: &F) -> String
where
    F: Fn(usize) -> Option<LineView<'a>>,
{
    let mut text = String::new();
    for cur in (top + 1)..bot {
        let Some(view) = get_line(cur) else { continue };
        let inner = line_slice_text(view.cells, left + 1, right.saturating_sub(1));
        if !inner.trim().is_empty() {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(inner.trim());
        }
    }
    text
}

fn is_box_interior(cells: &[Cell], left: usize, right: usize, style: BoxStyle) -> bool {
    if right > cells.len() || right <= left + 2 {
        return false;
    }
    let l = cell_char(cells[left]);
    let r = cell_char(cells[right - 1]);
    (l == Some(style.v) && r == Some(style.v)) || (l == Some(style.dl) && r == Some(style.dr))
}

#[allow(clippy::too_many_arguments)]
fn detect_boxed_blocks<'a, F>(
    vis_start: usize,
    vis_end: usize,
    total_lines: usize,
    abs_base: u64,
    cols: u16,
    rows: u16,
    _default_bg: u32,
    composer: Option<[u16; 4]>,
    cursor: Option<(u16, u16)>,
    get_line: &F,
    out: &mut Vec<CopyBlock>,
) where
    F: Fn(usize) -> Option<LineView<'a>>,
{
    let scan_lo = vis_start.saturating_sub(BLOCK_SCAN_LIMIT);
    let mut idx = scan_lo;
    while idx < vis_end {
        let Some(view) = get_line(idx) else {
            idx += 1;
            continue;
        };
        let Some((left, right, style)) = find_box_top(view.cells) else {
            idx += 1;
            continue;
        };
        let top_label = extract_box_border_label(view.cells, left, right);
        let max_bot = (idx + BLOCK_SCAN_LIMIT).min(total_lines.saturating_sub(1));
        let mut bot = None;
        let mut interior_rows = 0usize;
        let mut non_empty_rows = 0usize;
        let mut table_rows = 0usize;
        let mut cur = idx + 1;
        while cur <= max_bot {
            let Some(v) = get_line(cur) else { break };
            if is_box_bottom(v.cells, left, right, style) {
                bot = Some(cur);
                break;
            }
            if !is_box_interior(v.cells, left, right, style) {
                break;
            }
            interior_rows += 1;
            let inner = line_slice_text(v.cells, left + 1, right - 1);
            if !inner.trim().is_empty() && !inner.trim().chars().all(|c| c == style.h || c == ' ') {
                non_empty_rows += 1;
                if inner.contains(style.v) {
                    table_rows += 1;
                }
            }
            cur += 1;
        }
        let Some(bot_idx) = bot else {
            idx += 1;
            continue;
        };
        if bot_idx < vis_start {
            idx = bot_idx + 1;
            continue;
        }
        let vis_top = idx.saturating_sub(vis_start) as u16;
        let vis_bottom = ((bot_idx + 1).min(vis_end).saturating_sub(vis_start)) as u16;
        let rect = [left as u16, vis_top, (right as u16).min(cols), vis_bottom];

        let looks_like_table = non_empty_rows > 0 && table_rows * 2 >= non_empty_rows;
        let valid = interior_rows >= 1
            && non_empty_rows >= 1
            && !looks_like_table
            && vis_bottom.saturating_sub(vis_top) >= 2
            && !is_too_tall_for_card(vis_top, vis_bottom, rows)
            && !rect_contains_cursor(rect, cursor)
            && composer.is_none_or(|c| !rects_overlap(rect, c))
            && !overlaps_any(rect, out);

        if valid && is_agent_chrome_box(idx, bot_idx, left, right, get_line) {
            idx = bot_idx + 1;
            continue;
        }
        if valid
            && is_session_header(
                vis_top,
                left,
                right,
                cols,
                &box_plain_text(idx, bot_idx, left, right, get_line),
            )
        {
            idx = bot_idx + 1;
            continue;
        }
        if valid {
            let is_code = top_label
                .as_deref()
                .and_then(classify_lang_tag)
                .unwrap_or_else(|| {
                    looks_like_code_cells(idx + 1, bot_idx - 1, left + 1, right - 1, get_line)
                });
            out.push(CopyBlock {
                rect,
                lines: (abs_base + idx as u64, abs_base + bot_idx as u64),
                inner_cols: ((left + 1) as u16, (right - 1) as u16),
                kind: BlockKind::Boxed,
                is_code,
                transcript_index: None,
            });
        }
        idx = bot_idx + 1;
    }
}

fn parse_fence_open(cells: &[Cell]) -> Option<(usize, String)> {
    let (mut col, indent) = leading_blank_chars(cells, 0)?;
    let mut ticks = 0usize;
    while let Some((next, ch, _)) = extracted_char(cells, col) {
        if ch != '`' {
            break;
        }
        ticks += 1;
        col = next;
    }
    if ticks < 3 {
        return None;
    }
    let mut lang = String::new();
    while let Some((next, ch, _)) = extracted_char(cells, col) {
        if ch == '`' {
            return None;
        }
        lang.push(ch);
        col = next;
    }
    Some((indent, lang.trim().to_ascii_lowercase()))
}

fn is_fence_close(cells: &[Cell], expected_indent: usize) -> bool {
    let Some((mut col, indent)) = leading_blank_chars(cells, 0) else {
        return false;
    };
    if indent.abs_diff(expected_indent) > 2 {
        return false;
    }
    let mut ticks = 0usize;
    while let Some((next, ch, _)) = extracted_char(cells, col) {
        if ch != '`' {
            break;
        }
        ticks += 1;
        col = next;
    }
    if ticks < 3 {
        return false;
    }
    while let Some((next, ch, _)) = extracted_char(cells, col) {
        if ch != ' ' {
            return false;
        }
        col = next;
    }
    true
}

/// Column after the leading spaces of the extracted text, and how many spaces that was.
/// `None` when the line has no non-space character.
fn leading_blank_chars(cells: &[Cell], mut col: usize) -> Option<(usize, usize)> {
    let mut indent = 0usize;
    while let Some((next, ch, _)) = extracted_char(cells, col) {
        if ch != ' ' {
            return Some((col, indent));
        }
        indent += 1;
        col = next;
    }
    None
}

fn extracted_char(cells: &[Cell], mut col: usize) -> Option<(usize, char, u16)> {
    while col < cells.len() {
        let cell = cells[col];
        if cell.flags & SPACER != 0 {
            col += 1;
            continue;
        }
        let ch = if cell.cp == 0 {
            ' '
        } else {
            char::from_u32(cell.cp).unwrap_or(' ')
        };
        let width: u16 = if cell.flags & WIDE != 0 { 2 } else { 1 };
        return Some((col + usize::from(width), ch, width));
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn detect_fenced_blocks<'a, F>(
    vis_start: usize,
    vis_end: usize,
    total_lines: usize,
    abs_base: u64,
    cols: u16,
    rows: u16,
    composer: Option<[u16; 4]>,
    cursor: Option<(u16, u16)>,
    get_line: &F,
    out: &mut Vec<CopyBlock>,
) where
    F: Fn(usize) -> Option<LineView<'a>>,
{
    let scan_lo = vis_start.saturating_sub(BLOCK_SCAN_LIMIT);
    let mut idx = scan_lo;
    while idx < vis_end {
        let Some(view) = get_line(idx) else {
            idx += 1;
            continue;
        };
        let Some((indent, lang)) = parse_fence_open(view.cells) else {
            idx += 1;
            continue;
        };
        let max_bot = (idx + BLOCK_SCAN_LIMIT).min(total_lines.saturating_sub(1));
        let mut close_idx = None;
        let mut non_empty = 0usize;
        let mut max_end = indent + 16;
        for cur in (idx + 1)..=max_bot {
            let Some(v) = get_line(cur) else { break };
            if is_fence_close(v.cells, indent) {
                close_idx = Some(cur);
                break;
            }
            if let Some((_, end)) = content_bounds(v.cells, 0, v.cells.len()) {
                non_empty += 1;
                max_end = max_end.max(end);
            }
        }
        let Some(bot_idx) = close_idx else {
            idx += 1;
            continue;
        };
        if bot_idx < vis_start {
            idx = bot_idx + 1;
            continue;
        }
        let vis_top = idx.saturating_sub(vis_start) as u16;
        let vis_bottom = ((bot_idx + 1).min(vis_end).saturating_sub(vis_start)) as u16;
        let left = indent as u16;
        let right = ((max_end + 4).max(indent + 24) as u16).min(cols);
        let rect = [left, vis_top, right, vis_bottom];

        let valid = non_empty >= 1
            && vis_bottom.saturating_sub(vis_top) >= 2
            && !is_too_tall_for_card(vis_top, vis_bottom, rows)
            && !rect_contains_cursor(rect, cursor)
            && composer.is_none_or(|c| !rects_overlap(rect, c))
            && !overlaps_any(rect, out);

        if valid {
            let is_code = classify_lang_tag(&lang).unwrap_or_else(|| {
                !lang.is_empty()
                    || looks_like_code_cells(idx + 1, bot_idx - 1, 0, usize::from(cols), get_line)
            });
            out.push(CopyBlock {
                rect,
                lines: (abs_base + idx as u64, abs_base + bot_idx as u64),
                inner_cols: (0, cols),
                kind: BlockKind::Fenced,
                is_code,
                transcript_index: None,
            });
        }
        idx = bot_idx + 1;
    }
}

fn parse_horizontal_rule(cells: &[Cell]) -> Option<(usize, usize, char)> {
    let (start, end) = content_bounds(cells, 0, cells.len())?;
    if start > 6 || end <= start + 5 {
        return None;
    }
    let rule_ch = cell_char(cells[start])?;
    if !matches!(rule_ch, '─' | '━' | '═') {
        return None;
    }
    for cell in &cells[start..end] {
        if cell_char(*cell) != Some(rule_ch) {
            return None;
        }
    }
    Some((start, end - start, rule_ch))
}

#[allow(clippy::too_many_arguments)]
fn detect_ruled_blocks<'a, F>(
    vis_start: usize,
    vis_end: usize,
    total_lines: usize,
    abs_base: u64,
    cols: u16,
    rows: u16,
    composer: Option<[u16; 4]>,
    cursor: Option<(u16, u16)>,
    get_line: &F,
    out: &mut Vec<CopyBlock>,
) where
    F: Fn(usize) -> Option<LineView<'a>>,
{
    let scan_lo = vis_start.saturating_sub(BLOCK_SCAN_LIMIT);
    let mut idx = scan_lo;
    while idx < vis_end {
        let Some(view) = get_line(idx) else {
            idx += 1;
            continue;
        };
        let Some((rule_col, rule_len, rule_ch)) = parse_horizontal_rule(view.cells) else {
            idx += 1;
            continue;
        };
        // Short/medium rules (`6..=40` cols, like `agy`'s 8-col `────────` code fence) or
        // matched pair around indented code without blank-line-separated prose sections.
        let max_bot = (idx + BLOCK_SCAN_LIMIT).min(total_lines.saturating_sub(1));
        let mut close_idx = None;
        let mut non_empty = 0usize;
        let mut max_end = rule_col + rule_len;
        let mut min_interior_indent = usize::MAX;
        for cur in (idx + 1)..=max_bot {
            let Some(v) = get_line(cur) else { break };
            if let Some((c_col, c_len, c_ch)) = parse_horizontal_rule(v.cells) {
                if c_col == rule_col && c_ch == rule_ch && c_len.abs_diff(rule_len) <= 2 {
                    close_idx = Some(cur);
                }
                break;
            }
            if let Some((start, end)) = content_bounds(v.cells, 0, v.cells.len()) {
                non_empty += 1;
                max_end = max_end.max(end);
                min_interior_indent = min_interior_indent.min(start);
            }
        }
        let Some(bot_idx) = close_idx else {
            idx += 1;
            continue;
        };
        if bot_idx < vis_start {
            idx = bot_idx + 1;
            continue;
        }
        // Full-width horizontal dividers (composer borders, status strips, Markdown `<hr>`)
        // are UI layout separators, never copyable code fences.
        let full_width_divider = rule_len + 4 >= usize::from(cols);
        let compact_rule = rule_len <= 32 && rule_len * 2 < usize::from(cols);
        let indented_interior = min_interior_indent > rule_col && min_interior_indent != usize::MAX;
        if full_width_divider || (!compact_rule && !indented_interior) {
            idx += 1;
            continue;
        }

        let vis_top = idx.saturating_sub(vis_start) as u16;
        let vis_bottom = ((bot_idx + 1).min(vis_end).saturating_sub(vis_start)) as u16;
        let left = rule_col as u16;
        let right = ((max_end + 4).max(rule_col + 24) as u16).min(cols);
        let rect = [left, vis_top, right, vis_bottom];

        let below_live_cursor_footer =
            cursor.is_some_and(|(_, crow)| vis_top > crow && vis_bottom >= rows.saturating_sub(2));
        let valid = non_empty >= 1
            && !below_live_cursor_footer
            && vis_bottom.saturating_sub(vis_top) >= 2
            && !is_too_tall_for_card(vis_top, vis_bottom, rows)
            && !rect_contains_cursor(rect, cursor)
            && composer.is_none_or(|c| !rects_overlap(rect, c))
            && !overlaps_any(rect, out);

        if valid {
            let is_code = compact_rule
                || looks_like_code_cells(idx + 1, bot_idx - 1, 0, usize::from(cols), get_line);
            out.push(CopyBlock {
                rect,
                lines: (abs_base + idx as u64, abs_base + bot_idx as u64),
                inner_cols: (0, cols),
                kind: BlockKind::Ruled,
                is_code,
                transcript_index: None,
            });
            idx = bot_idx + 1;
        } else {
            idx += 1;
        }
    }
}

fn shaded_span(cells: &[Cell], default_bg: u32) -> Option<(usize, usize, u32)> {
    let mut best: Option<(usize, usize, u32)> = None;
    let mut col = 0;
    while col < cells.len() {
        let bg = cells[col].bg;
        if bg == default_bg {
            col += 1;
            continue;
        }
        let start = col;
        let mut end = col + 1;
        let mut matching = 1usize;
        while end < cells.len() {
            if cells[end].bg == bg {
                matching += 1;
                end += 1;
            } else if end + 1 < cells.len() && cells[end].bg != default_bg && cells[end + 1].bg == bg {
                // Allow a single inline highlight cell inside a shaded card.
                end += 1;
            } else {
                break;
            }
        }
        let width = end - start;
        // Require only blank cells outside the shaded span so inline `code` chips inside prose
        // sentences never falsely form a shaded block card.
        let clean_outside = cells[..start].iter().all(|c| is_blank_cell(*c))
            && cells[end..].iter().all(|c| is_blank_cell(*c));
        if clean_outside && width >= 12 && matching * 5 >= width * 4 {
            if best.is_none_or(|(bs, be, _)| width > be - bs) {
                best = Some((start, end, bg));
            }
        }
        col = end;
    }
    best
}

fn shaded_matches(cells: &[Cell], left: usize, right: usize, bg: u32) -> bool {
    if right > cells.len() || right <= left + 11 {
        return false;
    }
    if cells[left].bg != bg || cells[right - 1].bg != bg {
        return false;
    }
    if !cells[..left].iter().all(|c| is_blank_cell(*c))
        || !cells[right..].iter().all(|c| is_blank_cell(*c))
    {
        return false;
    }
    let width = right - left;
    let matching = cells[left..right].iter().filter(|c| c.bg == bg).count();
    matching * 5 >= width * 4
}

fn looks_like_prompt_echo(first_non_empty: &str) -> bool {
    let trimmed = first_non_empty.trim_start();
    trimmed.starts_with("❯ ")
        || trimmed.starts_with("› ")
        || trimmed == "❯"
        || trimmed == "›"
}

#[allow(clippy::too_many_arguments)]
fn detect_shaded_blocks<'a, F>(
    vis_start: usize,
    vis_end: usize,
    total_lines: usize,
    abs_base: u64,
    cols: u16,
    rows: u16,
    default_bg: u32,
    composer: Option<[u16; 4]>,
    cursor: Option<(u16, u16)>,
    get_line: &F,
    out: &mut Vec<CopyBlock>,
) where
    F: Fn(usize) -> Option<LineView<'a>>,
{
    let mut row = 0usize;
    let vis_rows = vis_end.saturating_sub(vis_start);
    while row < vis_rows {
        let idx = vis_start + row;
        let Some(view) = get_line(idx) else {
            row += 1;
            continue;
        };
        let Some((left, right, bg)) = shaded_span(view.cells, default_bg) else {
            row += 1;
            continue;
        };

        // Expand upward (into scrollback) and downward to capture the full shaded block.
        let mut abs_top = idx;
        let min_top = idx.saturating_sub(BLOCK_SCAN_LIMIT);
        while abs_top > min_top {
            let Some(prev) = get_line(abs_top - 1) else { break };
            if shaded_matches(prev.cells, left, right, bg) {
                abs_top -= 1;
            } else {
                break;
            }
        }
        let mut abs_bot = idx;
        let max_bot = (idx + BLOCK_SCAN_LIMIT).min(total_lines.saturating_sub(1));
        while abs_bot < max_bot {
            let Some(next) = get_line(abs_bot + 1) else { break };
            if shaded_matches(next.cells, left, right, bg) {
                abs_bot += 1;
            } else {
                break;
            }
        }

        let vis_top = abs_top.saturating_sub(vis_start) as u16;
        let vis_bottom = ((abs_bot + 1).min(vis_end).saturating_sub(vis_start)) as u16;
        let next_row = usize::from(vis_bottom).max(row + 1);
        let rect = [left as u16, vis_top, (right as u16).min(cols), vis_bottom];

        // Require at least 2 visible rows (avoids 1-row status bars, headings, and menu highlights).
        if vis_bottom.saturating_sub(vis_top) < 2
            || is_too_tall_for_card(vis_top, vis_bottom, rows)
            || rect_contains_cursor(rect, cursor)
            || composer.is_some_and(|c| rects_overlap(rect, c))
            || overlaps_any(rect, out)
        {
            row = next_row;
            continue;
        }

        // Check interior content and skip user prompt echoes or empty decorative strips.
        let mut first_non_empty: Option<LineBuf> = None;
        let mut non_empty_count = 0usize;
        for cur in abs_top..=abs_bot {
            if let Some(v) = get_line(cur) {
                let txt = line_slice_text(v.cells, left, right);
                if !txt.trim().is_empty() {
                    if first_non_empty.is_none() {
                        first_non_empty = Some(txt);
                    }
                    non_empty_count += 1;
                }
            }
        }
        let Some(first_text) = first_non_empty else {
            row = next_row;
            continue;
        };
        if looks_like_prompt_echo(&first_text) {
            row = next_row;
            continue;
        }
        if is_session_header(vis_top, left, right, cols, &first_text) {
            row = next_row;
            continue;
        }
        // Skip full-width bottom status/task panels near the bottom edge with at most 2 content lines.
        if vis_bottom + 2 >= rows
            && vis_bottom - vis_top <= 3
            && left <= 2
            && right + 2 >= usize::from(cols)
            && non_empty_count <= 2
        {
            row = next_row;
            continue;
        }

        let header_lang = (non_empty_count >= 2)
            .then(|| first_text.trim().to_ascii_lowercase())
            .and_then(|s| classify_lang_tag(&s));
        let is_code = header_lang
            .unwrap_or_else(|| looks_like_code_cells(abs_top, abs_bot, left, right, get_line));

        out.push(CopyBlock {
            rect,
            lines: (abs_base + abs_top as u64, abs_base + abs_bot as u64),
            inner_cols: (left as u16, (right as u16).min(cols)),
            kind: BlockKind::Shaded,
            is_code,
            transcript_index: None,
        });
        row = next_row;
    }
}

fn quote_bar_col(cells: &[Cell]) -> Option<(usize, char)> {
    let limit = cells.len().min(9);
    let col = (0..limit).find(|&c| !is_blank_cell(cells[c]))?;
    let ch = cell_char(cells[col])?;
    if !is_quote_bar_char(ch) {
        return None;
    }
    // Must be followed by a space or blank (not `├─`, `│─`, etc.).
    if let Some(&next) = cells.get(col + 1) {
        if !is_blank_cell(next) {
            return None;
        }
    }
    // Reject table rows or directory trees with extra bars / tree connectors.
    for cell in &cells[(col + 1)..] {
        if matches!(cell_char(*cell), Some('│' | '┃' | '║' | '|' | '├' | '└')) {
            return None;
        }
    }
    Some((col, ch))
}

fn is_dismissible_banner_hint(text: &str) -> bool {
    let lower = text.trim().to_ascii_lowercase();
    lower == "esc to dismiss"
        || lower == "press esc to dismiss"
        || lower.ends_with("to dismiss")
        || lower.ends_with("esc to close")
        || lower.starts_with("press enter to continue")
}
fn is_tree_connector_at(cells: &[Cell], col: usize) -> bool {
    cells
        .get(col)
        .and_then(|c| cell_char(*c))
        .is_some_and(|ch| matches!(ch, '├' | '└' | '╭' | '╰' | '┌'))
}

#[allow(clippy::too_many_arguments)]
fn detect_quoted_blocks<'a, F>(
    vis_start: usize,
    vis_end: usize,
    total_lines: usize,
    abs_base: u64,
    cols: u16,
    rows: u16,
    composer: Option<[u16; 4]>,
    cursor: Option<(u16, u16)>,
    get_line: &F,
    out: &mut Vec<CopyBlock>,
) where
    F: Fn(usize) -> Option<LineView<'a>>,
{
    let mut row = 0usize;
    let vis_rows = vis_end.saturating_sub(vis_start);
    while row < vis_rows {
        let idx = vis_start + row;
        let Some(view) = get_line(idx) else {
            row += 1;
            continue;
        };
        let Some((bar_col, bar_ch)) = quote_bar_col(view.cells) else {
            row += 1;
            continue;
        };

        let mut abs_top = idx;
        let min_top = idx.saturating_sub(BLOCK_SCAN_LIMIT);
        while abs_top > min_top {
            let Some(prev) = get_line(abs_top - 1) else { break };
            if quote_bar_col(prev.cells) == Some((bar_col, bar_ch)) {
                abs_top -= 1;
            } else if prev.wrapped {
                // Soft-wrapped continuation line belonging to an earlier quoted line above.
                let mut probe = abs_top - 1;
                while probe > min_top && get_line(probe - 1).is_some_and(|l| l.wrapped) {
                    probe -= 1;
                }
                if get_line(probe).is_some_and(|l| quote_bar_col(l.cells) == Some((bar_col, bar_ch))) {
                    abs_top = probe;
                } else {
                    break;
                }
            } else {
                break;
            }
        }
        let mut abs_bot = idx;
        let max_bot = (idx + BLOCK_SCAN_LIMIT).min(total_lines.saturating_sub(1));
        while abs_bot < max_bot {
            let cur_wrapped = get_line(abs_bot).is_some_and(|l| l.wrapped);
            let Some(next) = get_line(abs_bot + 1) else { break };
            if cur_wrapped || quote_bar_col(next.cells) == Some((bar_col, bar_ch)) {
                abs_bot += 1;
            } else {
                break;
            }
        }

        let vis_top = abs_top.saturating_sub(vis_start) as u16;
        let vis_bottom = ((abs_bot + 1).min(vis_end).saturating_sub(vis_start)) as u16;
        let next_row = usize::from(vis_bottom).max(row + 1);

        // Skip directory trees (`│` adjacent to `├`/`└` at the same column).
        let tree_above = abs_top > 0
            && get_line(abs_top - 1).is_some_and(|v| is_tree_connector_at(v.cells, bar_col));
        let tree_below = abs_bot + 1 < total_lines
            && get_line(abs_bot + 1).is_some_and(|v| is_tree_connector_at(v.cells, bar_col));
        if tree_above || tree_below {
            row = next_row;
            continue;
        }

        let mut non_empty = 0usize;
        let mut max_end = bar_col + 20;
        let mut content_chars = 0usize;
        let mut last_line_text = LineBuf::blank();
        for cur in abs_top..=abs_bot {
            if let Some(v) = get_line(cur) {
                let start_col = if cur > abs_top && get_line(cur - 1).is_some_and(|p| p.wrapped) {
                    0
                } else {
                    bar_col + 1
                };
                if let Some((c_start, end)) = content_bounds(v.cells, start_col, v.cells.len()) {
                    non_empty += 1;
                    max_end = max_end.max(end);
                    content_chars += end.saturating_sub(c_start);
                    last_line_text = line_slice_text(v.cells, c_start, end);
                }
            }
        }
        if is_dismissible_banner_hint(&last_line_text) {
            row = next_row;
            continue;
        }
        let right = ((max_end + 6).max(bar_col + 28) as u16).min(cols);
        let rect = [bar_col as u16, vis_top, right, vis_bottom];

        let vis_h = vis_bottom.saturating_sub(vis_top);
        let valid = non_empty >= 1
            && (vis_h >= 2 || (vis_h == 1 && content_chars >= 16))
            && !is_too_tall_for_card(vis_top, vis_bottom, rows)
            && !rect_contains_cursor(rect, cursor)
            && composer.is_none_or(|c| !rects_overlap(rect, c))
            && !overlaps_any(rect, out);

        if valid {
            out.push(CopyBlock {
                rect,
                lines: (abs_base + abs_top as u64, abs_base + abs_bot as u64),
                inner_cols: (0, cols),
                kind: BlockKind::Quoted,
                is_code: false,
                transcript_index: None,
            });
        }
        row = next_row;
    }
}

fn is_syntax_code_candidate(cells: &[Cell], default_bg: u32) -> Option<(usize, usize)> {
    let (start, end) = content_bounds(cells, 0, cells.len())?;
    if start < 2 || start > 16 {
        return None;
    }
    // Skip lines that use shaded inline/pill backgrounds (usually prose with `code` chips or UI banners).
    if cells[start..end].iter().any(|c| c.bg != default_bg) {
        return None;
    }
    let text = line_slice_text(cells, start, end);
    let trimmed = text.trim();
    if trimmed.is_empty() || starts_structural_item(trimmed) || is_standalone_line(trimmed) {
        return None;
    }
    // Skip agent status / warning lines (`⚠`, `△`, `ℹ`, `✓`, `✗`, `•`, `◦`, `▸`).
    if matches!(
        trimmed.chars().next(),
        Some('⚠' | '△' | '▲' | 'ℹ' | '✓' | '✔' | '✗' | '✘' | '•' | '◦' | '●' | '⏺' | '▸' | '▹' | '⎿')
    ) {
        return None;
    }
    Some((start, end))
}

fn has_code_syntax_cue(trimmed: &str) -> bool {
    ends_like_code(trimmed)
        || starts_with_code_keyword(trimmed)
        || trimmed.contains("=\"")
        || trimmed.contains("='")
        || trimmed.contains(" = ")
        || trimmed.contains("()")
        || trimmed.contains("->")
        || trimmed.contains("=>")
        || trimmed.contains("::")
        || trimmed.contains(" | ")
        || trimmed.contains("$(")
        || trimmed.contains("--")
}

#[allow(clippy::too_many_arguments)]
fn detect_syntax_code_blocks<'a, F>(
    vis_start: usize,
    vis_end: usize,
    total_lines: usize,
    abs_base: u64,
    cols: u16,
    rows: u16,
    default_fg: u32,
    default_bg: u32,
    composer: Option<[u16; 4]>,
    cursor: Option<(u16, u16)>,
    get_line: &F,
    out: &mut Vec<CopyBlock>,
) where
    F: Fn(usize) -> Option<LineView<'a>>,
{
    let mut row = 0usize;
    let vis_rows = vis_end.saturating_sub(vis_start);
    while row < vis_rows {
        let idx = vis_start + row;
        let Some(view) = get_line(idx) else {
            row += 1;
            continue;
        };
        let Some((seed_indent, _)) = is_syntax_code_candidate(view.cells, default_bg) else {
            row += 1;
            continue;
        };

        let line_has_syntax_color = |cells: &[Cell], start: usize, end: usize| -> bool {
            cells[start..end]
                .iter()
                .any(|c| !is_blank_cell(*c) && c.fg != default_fg)
        };
        let line_looks_code = |cells: &[Cell], min_indent: usize| -> bool {
            let Some((start, end)) = is_syntax_code_candidate(cells, default_bg) else {
                return false;
            };
            if start < min_indent {
                return false;
            }
            let txt = line_slice_text(cells, start, end);
            line_has_syntax_color(cells, start, end) || has_code_syntax_cue(txt.trim())
        };

        // Expand upward and downward across contiguous indented code lines. Crossing an empty
        // line requires the next block to stay at least as indented as the code block AND carry
        // syntax highlighting or code cues, so prose after a blank line is never swallowed.
        let mut abs_top = idx;
        let min_top = idx.saturating_sub(BLOCK_SCAN_LIMIT);
        while abs_top > min_top {
            let Some(prev) = get_line(abs_top - 1) else { break };
            if is_syntax_code_candidate(prev.cells, default_bg)
                .is_some_and(|(s, _)| s >= seed_indent)
                || (abs_top >= 2
                    && get_line(abs_top - 2).is_some_and(|p2| p2.wrapped)
                    && content_bounds(prev.cells, 0, prev.cells.len()).is_some())
            {
                abs_top -= 1;
            } else {
                break;
            }
        }
        let mut abs_bot = idx;
        let max_bot = (idx + BLOCK_SCAN_LIMIT).min(total_lines.saturating_sub(1));
        while abs_bot < max_bot {
            let cur_wrapped = get_line(abs_bot).is_some_and(|l| l.wrapped);
            let Some(next) = get_line(abs_bot + 1) else { break };
            if cur_wrapped
                || is_syntax_code_candidate(next.cells, default_bg)
                    .is_some_and(|(s, _)| s >= seed_indent)
            {
                abs_bot += 1;
            } else if content_bounds(next.cells, 0, next.cells.len()).is_none()
                && abs_bot + 2 <= max_bot
                && get_line(abs_bot + 2).is_some_and(|n2| line_looks_code(n2.cells, seed_indent))
            {
                abs_bot += 2;
            } else {
                break;
            }
        }

        let vis_top = abs_top.saturating_sub(vis_start) as u16;
        let vis_bottom = ((abs_bot + 1).min(vis_end).saturating_sub(vis_start)) as u16;
        let next_row = usize::from(vis_bottom).max(row + 1);

        // Must be cleanly separated from surrounding unindented prose (blank row above & below,
        // or edge of screen/history).
        let blank_above = abs_top == 0
            || get_line(abs_top - 1)
                .is_none_or(|v| content_bounds(v.cells, 0, v.cells.len()).is_none());
        let blank_below = abs_bot + 1 >= total_lines
            || get_line(abs_bot + 1)
                .is_none_or(|v| content_bounds(v.cells, 0, v.cells.len()).is_none());
        if !blank_above || !blank_below {
            row = next_row;
            continue;
        }

        // Verify distinct syntax-highlighted foreground colors + code syntax cues.
        let mut non_default_fgs: Vec<u32> = Vec::new();
        let mut syntax_cue_lines = 0usize;
        let mut non_empty = 0usize;
        let mut min_left = usize::MAX;
        let mut max_end = 0usize;
        for cur in abs_top..=abs_bot {
            let Some(v) = get_line(cur) else { continue };
            let Some((start, end)) = content_bounds(v.cells, 0, v.cells.len()) else {
                continue;
            };
            non_empty += 1;
            min_left = min_left.min(start);
            max_end = max_end.max(end);
            let txt = line_slice_text(v.cells, start, end);
            if has_code_syntax_cue(txt.trim()) {
                syntax_cue_lines += 1;
            }
            for cell in &v.cells[start..end] {
                if !is_blank_cell(*cell)
                    && cell.fg != default_fg
                    && !non_default_fgs.contains(&cell.fg)
                    && non_default_fgs.len() < 8
                {
                    non_default_fgs.push(cell.fg);
                }
            }
        }

        let left = min_left.saturating_sub(1) as u16;
        let right = ((max_end + 6).max(usize::from(left) + 28) as u16).min(cols);
        let rect = [left, vis_top, right, vis_bottom];

        let strong_syntax = non_default_fgs.len() >= 2 && syntax_cue_lines >= 1;
        let multi_line_code = non_empty >= 2 && syntax_cue_lines >= 2 && !non_default_fgs.is_empty();
        let valid = non_empty >= 1
            && (strong_syntax || multi_line_code)
            && !is_too_tall_for_card(vis_top, vis_bottom, rows)
            && !rect_contains_cursor(rect, cursor)
            && composer.is_none_or(|c| !rects_overlap(rect, c))
            && !overlaps_any(rect, out);

        if valid {
            out.push(CopyBlock {
                rect,
                lines: (abs_base + abs_top as u64, abs_base + abs_bot as u64),
                inner_cols: (0, cols),
                kind: BlockKind::Code,
                is_code: true,
                transcript_index: None,
            });
        }
        row = next_row;
    }
}

/// Visual fallback for plain untagged code/message blocks (e.g. Claude Code / Codex fenced
/// text blocks rendered without borders or background, using a uniform muted/distinct tone).
fn uniform_non_default_tone(
    cells: &[Cell],
    default_fg: u32,
    default_bg: u32,
) -> Option<(usize, usize, (u32, bool))> {
    let (start, end) = content_bounds(cells, 0, cells.len())?;
    if start < 2 || start > 12 {
        return None;
    }
    if cells[start..end].iter().any(|c| c.bg != default_bg) {
        return None;
    }
    let text = line_slice_text(cells, start, end);
    let trimmed = text.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("❯ ")
        || trimmed.starts_with("› ")
        || matches!(trimmed.chars().next(), Some('⚠' | '△' | '▲' | '◦' | '●' | '⏺' | '▸' | '⎿'))
    {
        return None;
    }
    let mut tone_counts: Vec<((u32, bool), usize)> = Vec::new();
    let mut total = 0usize;
    for cell in &cells[start..end] {
        if is_blank_cell(*cell) {
            continue;
        }
        total += 1;
        let tone = (cell.fg, (cell.flags & DIM) != 0);
        if let Some(entry) = tone_counts.iter_mut().find(|(t, _)| *t == tone) {
            entry.1 += 1;
        } else if tone_counts.len() < 4 {
            tone_counts.push((tone, 1));
        }
    }
    if total == 0 {
        return None;
    }
    let &(dominant_tone, count) = tone_counts.iter().max_by_key(|(_, c)| *c)?;
    // Require a uniform tone distinct from plain `(default_fg, false)`.
    if dominant_tone == (default_fg, false) || count * 10 < total * 9 {
        return None;
    }
    Some((start, end, dominant_tone))
}

#[allow(clippy::too_many_arguments)]
fn detect_toned_blocks<'a, F>(
    vis_start: usize,
    vis_end: usize,
    total_lines: usize,
    abs_base: u64,
    cols: u16,
    rows: u16,
    default_fg: u32,
    default_bg: u32,
    composer: Option<[u16; 4]>,
    cursor: Option<(u16, u16)>,
    get_line: &F,
    out: &mut Vec<CopyBlock>,
) where
    F: Fn(usize) -> Option<LineView<'a>>,
{
    let mut row = 0usize;
    let vis_rows = vis_end.saturating_sub(vis_start);
    while row < vis_rows {
        let idx = vis_start + row;
        let Some(view) = get_line(idx) else {
            row += 1;
            continue;
        };
        let Some((_, _, tone)) = uniform_non_default_tone(view.cells, default_fg, default_bg) else {
            row += 1;
            continue;
        };

        let matches_tone = |cells: &[Cell]| -> bool {
            uniform_non_default_tone(cells, default_fg, default_bg)
                .is_some_and(|(_, _, t)| t == tone)
        };

        let mut abs_top = idx;
        let min_top = idx.saturating_sub(BLOCK_SCAN_LIMIT);
        while abs_top > min_top {
            let Some(prev) = get_line(abs_top - 1) else { break };
            if matches_tone(prev.cells) {
                abs_top -= 1;
            } else if content_bounds(prev.cells, 0, prev.cells.len()).is_none()
                && abs_top >= min_top + 2
                && get_line(abs_top - 2).is_some_and(|p2| matches_tone(p2.cells))
            {
                abs_top -= 2;
            } else {
                break;
            }
        }
        let mut abs_bot = idx;
        let max_bot = (idx + BLOCK_SCAN_LIMIT).min(total_lines.saturating_sub(1));
        while abs_bot < max_bot {
            let Some(next) = get_line(abs_bot + 1) else { break };
            if matches_tone(next.cells) {
                abs_bot += 1;
            } else if content_bounds(next.cells, 0, next.cells.len()).is_none()
                && abs_bot + 2 <= max_bot
                && get_line(abs_bot + 2).is_some_and(|n2| matches_tone(n2.cells))
            {
                abs_bot += 2;
            } else {
                break;
            }
        }

        let vis_top = abs_top.saturating_sub(vis_start) as u16;
        let vis_bottom = ((abs_bot + 1).min(vis_end).saturating_sub(vis_start)) as u16;
        let next_row = usize::from(vis_bottom).max(row + 1);

        let blank_above = abs_top == 0
            || get_line(abs_top - 1)
                .is_none_or(|v| content_bounds(v.cells, 0, v.cells.len()).is_none());
        let blank_below = abs_bot + 1 >= total_lines
            || get_line(abs_bot + 1)
                .is_none_or(|v| content_bounds(v.cells, 0, v.cells.len()).is_none());
        if !blank_above || !blank_below {
            row = next_row;
            continue;
        }

        let mut non_empty = 0usize;
        let mut min_left = usize::MAX;
        let mut max_end = 0usize;
        for cur in abs_top..=abs_bot {
            if let Some(v) = get_line(cur) {
                if let Some((start, end)) = content_bounds(v.cells, 0, v.cells.len()) {
                    non_empty += 1;
                    min_left = min_left.min(start);
                    max_end = max_end.max(end);
                }
            }
        }
        if non_empty < 2 || min_left == usize::MAX {
            row = next_row;
            continue;
        }
        let left = min_left.saturating_sub(1) as u16;
        let right = ((max_end + 6).max(usize::from(left) + 28) as u16).min(cols);
        let rect = [left, vis_top, right, vis_bottom];

        let valid = vis_bottom.saturating_sub(vis_top) >= 2
            && !is_too_tall_for_card(vis_top, vis_bottom, rows)
            && !rect_contains_cursor(rect, cursor)
            && composer.is_none_or(|c| !rects_overlap(rect, c))
            && !overlaps_any(rect, out);

        if valid {
            let is_code = looks_like_code_cells(abs_top, abs_bot, 0, usize::from(cols), get_line);
            out.push(CopyBlock {
                rect,
                lines: (abs_base + abs_top as u64, abs_base + abs_bot as u64),
                inner_cols: (0, cols),
                kind: BlockKind::Toned,
                is_code,
                transcript_index: None,
            });
        }
        row = next_row;
    }
}

// ---------------------------------------------------------------------------
// Local AI session transcript matching (Claude, Codex, Antigravity, Cursor)
// ---------------------------------------------------------------------------

pub(crate) fn empty_signature() -> Arc<str> {
    static EMPTY: OnceLock<Arc<str>> = OnceLock::new();
    Arc::clone(EMPTY.get_or_init(|| Arc::from("")))
}

pub(crate) fn line_signature(cells: &[Cell]) -> Arc<str> {
    let text = line_slice_text(cells, 0, cells.len());
    let norm = normalize_sig(&text);
    if norm.is_empty() {
        empty_signature()
    } else {
        Arc::from(norm)
    }
}

fn normalize_sig(text: &str) -> String {
    let mut s = text.trim();
    for prefix in [
        "│ ", "| ", "┃ ", "▎ ", "▏ ", "▍ ", "> ", "• ", "● ", "⏺ ", "- ", "* ",
    ] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim_start();
            break;
        }
    }
    if let Some(inner) = s.strip_prefix('│').and_then(|rest| rest.strip_suffix('│')) {
        s = inner;
    }
    s.chars()
        .filter(|ch| {
            ch.is_alphanumeric()
                || matches!(
                    ch,
                    '.' | ',' | ':' | ';' | '!' | '?' | '-' | '_' | '/' | '(' | ')' | '[' | ']'
                )
        })
        .flat_map(char::to_lowercase)
        .collect()
}

fn head_sig(line: &str) -> String {
    normalize_sig(line).chars().take(32).collect()
}

fn tail_sig(line: &str) -> String {
    let norm = normalize_sig(line);
    let chars: Vec<char> = norm.chars().collect();
    let start = chars.len().saturating_sub(32);
    chars[start..].iter().collect()
}

fn concat_norms_forward(norms: &[Arc<str>], start: usize, min_chars: usize) -> String {
    let mut out = String::new();
    let mut chars = 0usize;
    for s in norms.iter().skip(start).take(8) {
        if s.is_empty() {
            continue;
        }
        out.push_str(s);
        chars += s.chars().count();
        if chars >= min_chars {
            break;
        }
    }
    out
}

fn concat_norms_backward(norms: &[Arc<str>], start: usize, end: usize, min_chars: usize) -> String {
    let mut parts: Vec<&str> = Vec::new();
    let mut chars = 0usize;
    let lo = end.saturating_sub(7).max(start);
    for s in norms[lo..=end].iter().rev() {
        if s.is_empty() {
            continue;
        }
        parts.push(s);
        chars += s.chars().count();
        if chars >= min_chars {
            break;
        }
    }
    let mut out = String::new();
    for part in parts.into_iter().rev() {
        out.push_str(part);
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn detect_transcript_blocks<'a, F, N>(
    vis_start: usize,
    vis_end: usize,
    total_lines: usize,
    abs_base: u64,
    cols: u16,
    rows: u16,
    composer: Option<[u16; 4]>,
    cursor: Option<(u16, u16)>,
    transcript_blocks: &[TranscriptBlock],
    get_line: &F,
    get_norm: &N,
    out: &mut Vec<CopyBlock>,
) where
    F: Fn(usize) -> Option<LineView<'a>>,
    N: Fn(usize) -> Arc<str>,
{
    let scan_lo = vis_start.saturating_sub(BLOCK_SCAN_LIMIT);
    let scan_hi = (vis_end + BLOCK_SCAN_LIMIT).min(total_lines);
    if scan_hi <= scan_lo {
        return;
    }
    let count = scan_hi - scan_lo;
    let mut norms: Vec<Arc<str>> = Vec::with_capacity(count);
    for idx in scan_lo..scan_hi {
        norms.push(get_norm(idx));
    }

    for (tb_idx, tb) in transcript_blocks.iter().enumerate() {
        let head_len = tb.head_sig.chars().count();
        let tail_len = tb.tail_sig.chars().count();
        if tb.first_sig.is_empty() || tb.last_sig.is_empty() || head_len < 10 || tail_len < 10 {
            continue;
        }
        let mut matched: Option<(usize, usize)> = None;
        // Prefer the most recent matching occurrence on screen.
        for start_rel in (0..count).rev() {
            let abs_start = scan_lo + start_rel;
            if abs_start >= vis_end || norms[start_rel].is_empty() {
                continue;
            }
            let first_ok = norms[start_rel].starts_with(&tb.first_sig)
                || tb.first_sig.starts_with(&*norms[start_rel]);
            if !first_ok {
                continue;
            }
            let combined_head = concat_norms_forward(&norms, start_rel, head_len);
            if !combined_head.starts_with(&tb.head_sig) {
                continue;
            }
            let max_end_rel = (start_rel + BLOCK_SCAN_LIMIT).min(count - 1);
            for end_rel in start_rel..=max_end_rel {
                if norms[end_rel].is_empty() {
                    continue;
                }
                let last_ok = norms[end_rel].ends_with(&tb.last_sig)
                    || tb.last_sig.ends_with(&*norms[end_rel]);
                if !last_ok {
                    continue;
                }
                let combined_tail = concat_norms_backward(&norms, start_rel, end_rel, tail_len);
                if combined_tail.ends_with(&tb.tail_sig) {
                    let abs_end = scan_lo + end_rel;
                    if abs_end >= vis_start {
                        matched = Some((abs_start, abs_end));
                    }
                    break;
                }
            }
            if matched.is_some() {
                break;
            }
        }
        let Some((abs_top, abs_bot)) = matched else {
            continue;
        };
        let vis_top = abs_top.saturating_sub(vis_start) as u16;
        let vis_bottom = ((abs_bot + 1).min(vis_end).saturating_sub(vis_start)) as u16;
        if vis_bottom <= vis_top {
            continue;
        }
        // Compute tight horizontal bounds across visible rows of the matched block.
        let mut min_left = usize::MAX;
        let mut max_end = 0usize;
        let v_lo = abs_top.max(vis_start);
        let v_hi = abs_bot.min(vis_end.saturating_sub(1));
        for cur in v_lo..=v_hi {
            if let Some(v) = get_line(cur) {
                if let Some((start, end)) = content_bounds(v.cells, 0, v.cells.len()) {
                    min_left = min_left.min(start);
                    max_end = max_end.max(end);
                }
            }
        }
        if min_left == usize::MAX {
            continue;
        }
        let left = min_left.saturating_sub(1) as u16;
        let right = ((max_end + 6).max(usize::from(left) + 28) as u16).min(cols);
        let rect = [left, vis_top, right, vis_bottom];

        // Allow tall messages up to 92% of viewport height for exact transcript matches.
        let too_tall = rows >= 12
            && usize::from(vis_bottom.saturating_sub(vis_top)) * 100 >= usize::from(rows) * 92;
        if too_tall
            || rect_contains_cursor(rect, cursor)
            || composer.is_some_and(|c| rects_overlap(rect, c))
            || overlaps_any(rect, out)
        {
            continue;
        }
        out.push(CopyBlock {
            rect,
            lines: (abs_base + abs_top as u64, abs_base + abs_bot as u64),
            inner_cols: (0, cols),
            kind: BlockKind::Transcript,
            is_code: tb.is_code,
            transcript_index: Some(tb_idx as u16),
        });
    }
}

/// Extracts fenced blocks (```` ```lang ... ``` ````) and blockquotes (`> ...`) from a Markdown
/// reply. When a reply contains neither and is a clean multi-line message (e.g. a drafted Teams
/// message from Codex or Claude without backticks), the reply itself is emitted as a copy block.
pub fn extract_markdown_blocks(markdown: &str, out: &mut Vec<TranscriptBlock>) {
    let before = out.len();
    let lines: Vec<&str> = markdown.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let trimmed = lines[i].trim_start();
        if trimmed.starts_with("```") {
            let lang = trimmed.trim_start_matches('`').trim().to_ascii_lowercase();
            if !lang.contains('`') {
                let start = i + 1;
                let mut end = None;
                let mut j = start;
                while j < lines.len() {
                    let t = lines[j].trim();
                    if t.len() >= 3 && t.bytes().all(|b| b == b'`') {
                        end = Some(j);
                        break;
                    }
                    j += 1;
                }
                if let Some(close) = end {
                    let body = lines[start..close].join("\n");
                    let body = body.trim_matches('\n').to_string();
                    let is_code = classify_lang_tag(&lang).unwrap_or(!lang.is_empty());
                    push_transcript_block(body, is_code, out);
                    i = close + 1;
                    continue;
                }
            }
        }
        if trimmed.starts_with("> ") || trimmed == ">" {
            let start = i;
            while i < lines.len() {
                let t = lines[i].trim_start();
                if t.starts_with("> ") || t == ">" {
                    i += 1;
                } else {
                    break;
                }
            }
            let body = lines[start..i]
                .iter()
                .map(|l| {
                    let t = l.trim_start();
                    t.strip_prefix("> ").unwrap_or_else(|| t.strip_prefix('>').unwrap_or(t))
                })
                .collect::<Vec<_>>()
                .join("\n")
                .trim_matches('\n')
                .to_string();
            push_transcript_block(body, false, out);
            continue;
        }
        i += 1;
    }

    // Whole-message fallback: if the assistant drafted a multi-line message directly without
    // fences or blockquotes (common in Codex and Claude), emit the full reply cleanly.
    if out.len() == before {
        let non_empty_count = lines.iter().filter(|l| !l.trim().is_empty()).count();
        if non_empty_count >= 2 && lines.len() <= 45 {
            let cleaned = lines
                .iter()
                .map(|l| l.trim_end())
                .collect::<Vec<_>>()
                .join("\n")
                .trim_matches('\n')
                .to_string();
            if cleaned.chars().count() >= 40 {
                push_transcript_block(cleaned, false, out);
            }
        }
    }
}

fn push_transcript_block(content: String, is_code: bool, out: &mut Vec<TranscriptBlock>) {
    let non_empty: Vec<&str> = content.lines().filter(|l| !l.trim().is_empty()).collect();
    let (Some(&first_line), Some(&last_line)) = (non_empty.first(), non_empty.last()) else {
        return;
    };
    let first_sig = head_sig(first_line);
    let last_sig = tail_sig(last_line);
    let mut head_combined = String::new();
    for line in &non_empty {
        head_combined.push_str(&normalize_sig(line));
        if head_combined.chars().count() >= 32 {
            break;
        }
    }
    let head_sig: String = head_combined.chars().take(32).collect();
    let mut tail_parts: Vec<String> = Vec::new();
    let mut tail_chars = 0usize;
    for line in non_empty.iter().rev() {
        let norm = normalize_sig(line);
        tail_chars += norm.chars().count();
        tail_parts.push(norm);
        if tail_chars >= 32 {
            break;
        }
    }
    let mut tail_combined = String::new();
    for part in tail_parts.into_iter().rev() {
        tail_combined.push_str(&part);
    }
    let tail_vec: Vec<char> = tail_combined.chars().collect();
    let tail_start = tail_vec.len().saturating_sub(32);
    let tail_sig: String = tail_vec[tail_start..].iter().collect();

    if first_sig.is_empty() || last_sig.is_empty() || head_sig.chars().count() < 10 || tail_sig.chars().count() < 10 {
        return;
    }
    if out.iter().any(|b| b.head_sig == head_sig && b.tail_sig == tail_sig) {
        return;
    }
    out.push(TranscriptBlock {
        content,
        is_code,
        first_sig,
        head_sig,
        last_sig,
        tail_sig,
    });
}

/// Extracts recent Markdown fenced, quoted, or plain multi-line blocks from assistant entries
/// in a JSONL transcript tail.
pub fn parse_transcript_jsonl_blocks(text: &str) -> Vec<TranscriptBlock> {
    let mut blocks = Vec::new();
    let mut assistant_lines_seen = 0usize;
    for line in text.lines().rev() {
        if blocks.len() >= MAX_TRANSCRIPT_BLOCKS || assistant_lines_seen >= 24 {
            break;
        }
        let is_assistant = line.contains("\"last_agent_message\"")
            || line.contains("\"type\":\"assistant\"")
            || line.contains("\"role\":\"model\"")
            || (line.contains("\"role\":\"assistant\"")
                && !line.contains("\"type\":\"user\"")
                && !line.contains("\"type\":\"attachment\""));
        if !is_assistant {
            continue;
        }
        if !line.contains("```") && !line.contains("\\n") {
            continue;
        }
        assistant_lines_seen += 1;
        for field in extract_json_text_fields(line) {
            extract_markdown_blocks(&field, &mut blocks);
            if blocks.len() >= MAX_TRANSCRIPT_BLOCKS {
                break;
            }
        }
    }
    blocks
}

fn extract_json_text_fields(line: &str) -> Vec<String> {
    let mut results = Vec::new();
    let bytes = line.as_bytes();
    let mut pos = 0;
    while pos < bytes.len() {
        let rest = &line[pos..];
        let candidates = [
            (rest.find("\"text\""), 6),
            (rest.find("\"message\""), 9),
            (rest.find("\"last_agent_message\""), 20),
        ];
        let Some((rel, key_len)) = candidates
            .into_iter()
            .filter_map(|(pos_opt, len)| pos_opt.map(|p| (p, len)))
            .min_by_key(|(p, _)| *p)
        else {
            break;
        };
        let mut cursor = pos + rel + key_len;
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if cursor >= bytes.len() || bytes[cursor] != b':' {
            pos = pos + rel + key_len;
            continue;
        }
        cursor += 1;
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if cursor >= bytes.len() || bytes[cursor] != b'"' {
            pos = cursor;
            continue;
        }
        if let Some((unescaped, end)) = parse_json_string(line, cursor) {
            if unescaped.contains("```") || unescaped.contains('\n') {
                results.push(unescaped);
            }
            pos = end;
        } else {
            pos = cursor + 1;
        }
    }
    results
}

fn parse_json_string(src: &str, quote_pos: usize) -> Option<(String, usize)> {
    let bytes = src.as_bytes();
    if bytes.get(quote_pos) != Some(&b'"') {
        return None;
    }
    let mut out = String::new();
    let mut i = quote_pos + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => return Some((out, i + 1)),
            b'\\' => {
                i += 1;
                let esc = *bytes.get(i)?;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000c}'),
                    b'u' => {
                        let hex = src.get(i + 1..i + 5)?;
                        let code = u16::from_str_radix(hex, 16).ok()?;
                        i += 4;
                        if (0xD800..=0xDBFF).contains(&code) {
                            if bytes.get(i + 1) == Some(&b'\\') && bytes.get(i + 2) == Some(&b'u') {
                                if let Some(low_hex) = src.get(i + 3..i + 7)
                                    && let Ok(low) = u16::from_str_radix(low_hex, 16)
                                    && (0xDC00..=0xDFFF).contains(&low)
                                {
                                    let combined = 0x10000
                                        + (((u32::from(code) - 0xD800) << 10)
                                            | (u32::from(low) - 0xDC00));
                                    if let Some(ch) = char::from_u32(combined) {
                                        out.push(ch);
                                    }
                                    i += 6;
                                }
                            }
                        } else if let Some(ch) = char::from_u32(u32::from(code)) {
                            out.push(ch);
                        }
                    }
                    other => out.push(other as char),
                }
                i += 1;
            }
            _ => {
                let ch = src[i..].chars().next()?;
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    None
}

const PATH_REFRESH: Duration = Duration::from_secs(5);

struct AgentTranscripts {
    paths_at: Instant,
    paths: Vec<PathBuf>,
    key: Vec<(SystemTime, u64)>,
    blocks: Arc<Vec<TranscriptBlock>>,
}

/// Caches parsed transcript blocks by `(path, mtime, len)`. Directory listings refresh every
/// few seconds; unchanged files are not read again, and an unchanged agent returns the same `Arc`.
#[derive(Default)]
pub struct TranscriptCache {
    files: HashMap<PathBuf, ((SystemTime, u64), Arc<Vec<TranscriptBlock>>)>,
    agents: HashMap<Agent, AgentTranscripts>,
}

fn empty_blocks() -> Arc<Vec<TranscriptBlock>> {
    static EMPTY: OnceLock<Arc<Vec<TranscriptBlock>>> = OnceLock::new();
    Arc::clone(EMPTY.get_or_init(|| Arc::new(Vec::new())))
}

impl TranscriptCache {
    pub fn blocks_for_agent(&mut self, agent: Agent) -> Arc<Vec<TranscriptBlock>> {
        let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
            return empty_blocks();
        };
        let now = Instant::now();
        let stale = self
            .agents
            .get(&agent)
            .is_none_or(|entry| now.saturating_duration_since(entry.paths_at) >= PATH_REFRESH);
        if stale {
            let paths = recent_agent_files(&home, agent, 3);
            let entry = self.agents.entry(agent).or_insert_with(|| AgentTranscripts {
                paths_at: now,
                paths: Vec::new(),
                key: Vec::new(),
                blocks: empty_blocks(),
            });
            entry.paths = paths;
            entry.paths_at = now;
        }
        let paths = self
            .agents
            .get(&agent)
            .map(|entry| entry.paths.clone())
            .unwrap_or_default();
        let mut key = Vec::with_capacity(paths.len());
        let mut parts = Vec::with_capacity(paths.len());
        for path in &paths {
            let Ok(meta) = std::fs::metadata(path) else { continue };
            let stamp = (meta.modified().unwrap_or(UNIX_EPOCH), meta.len());
            let blocks = match self.files.get(path) {
                Some((prev, blocks)) if *prev == stamp => Arc::clone(blocks),
                _ => {
                    let parsed = Arc::new(
                        read_tail(path)
                            .map(|tail| parse_transcript_jsonl_blocks(&tail))
                            .unwrap_or_default(),
                    );
                    self.files.insert(path.clone(), (stamp, Arc::clone(&parsed)));
                    parsed
                }
            };
            key.push(stamp);
            parts.push(blocks);
        }
        if let Some(blocks) = self
            .agents
            .get(&agent)
            .filter(|entry| entry.key == key)
            .map(|entry| Arc::clone(&entry.blocks))
        {
            return blocks;
        }
        let mut combined = Vec::new();
        for blocks in &parts {
            for block in blocks.iter() {
                if combined.len() >= MAX_TRANSCRIPT_BLOCKS {
                    break;
                }
                if !combined
                    .iter()
                    .any(|b: &TranscriptBlock| b.head_sig == block.head_sig && b.tail_sig == block.tail_sig)
                {
                    combined.push(block.clone());
                }
            }
        }
        let blocks = Arc::new(combined);
        if let Some(entry) = self.agents.get_mut(&agent) {
            entry.key = key;
            entry.blocks = Arc::clone(&blocks);
        }
        blocks
    }
}

fn read_tail(path: &Path) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(TRANSCRIPT_TAIL_BYTES);
    if start > 0 {
        file.seek(SeekFrom::Start(start)).ok()?;
    }
    let mut buf = Vec::with_capacity((len - start) as usize);
    file.read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn recent_agent_files(home: &Path, agent: Agent, limit: usize) -> Vec<PathBuf> {
    let mut candidates: Vec<(SystemTime, PathBuf)> = Vec::new();
    match agent {
        Agent::Claude => {
            let projects = home.join(".claude").join("projects");
            if let Ok(dirs) = std::fs::read_dir(projects) {
                for dir in dirs.flatten() {
                    if !dir.path().is_dir() {
                        continue;
                    }
                    collect_jsonl_in_dir(&dir.path(), &mut candidates);
                }
            }
        }
        Agent::Codex => {
            let sessions = home.join(".codex").join("sessions");
            if let Some(year) = max_numeric_subdir(&sessions)
                && let Some(month) = max_numeric_subdir(&year)
                && let Some(day) = max_numeric_subdir(&month)
            {
                collect_jsonl_in_dir(&day, &mut candidates);
            }
        }
        Agent::Antigravity => {
            let brain = home.join(".gemini").join("antigravity-cli").join("brain");
            if let Ok(dirs) = std::fs::read_dir(brain) {
                for dir in dirs.flatten() {
                    let log = dir.path().join(".system_generated").join("logs").join("transcript.jsonl");
                    if let Ok(meta) = std::fs::metadata(&log)
                        && meta.is_file()
                    {
                        candidates.push((meta.modified().unwrap_or(UNIX_EPOCH), log));
                    }
                }
            }
        }
        Agent::Cursor => {
            let projects = home.join(".cursor").join("projects");
            if let Ok(dirs) = std::fs::read_dir(projects) {
                for dir in dirs.flatten() {
                    let transcripts = dir.path().join("agent-transcripts");
                    if let Ok(sessions) = std::fs::read_dir(transcripts) {
                        for session in sessions.flatten() {
                            if session.path().is_dir() {
                                collect_jsonl_in_dir(&session.path(), &mut candidates);
                            }
                        }
                    }
                }
            }
        }
        Agent::Kiro => {}
        Agent::Grok => {
            collect_grok_sessions(&home.join(".grok").join("sessions"), &mut candidates);
        }
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0));
    candidates.into_iter().take(limit).map(|(_, p)| p).collect()
}

fn collect_grok_sessions(root: &Path, out: &mut Vec<(SystemTime, PathBuf)>) {
    let Ok(groups) = std::fs::read_dir(root) else {
        return;
    };
    for group in groups.flatten() {
        if !group.path().is_dir() {
            continue;
        }
        let Ok(sessions) = std::fs::read_dir(group.path()) else {
            continue;
        };
        for session in sessions.flatten() {
            let log = session.path().join("updates.jsonl");
            if let Ok(meta) = std::fs::metadata(&log)
                && meta.is_file()
            {
                out.push((meta.modified().unwrap_or(UNIX_EPOCH), log));
            }
        }
    }
}

fn collect_jsonl_in_dir(dir: &Path, out: &mut Vec<(SystemTime, PathBuf)>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        if let Ok(meta) = entry.metadata()
            && meta.is_file()
        {
            out.push((meta.modified().unwrap_or(UNIX_EPOCH), path));
        }
    }
}

fn max_numeric_subdir(dir: &Path) -> Option<PathBuf> {
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(|e| {
            let meta = e.metadata().ok()?;
            let num: u32 = e.file_name().to_str()?.parse().ok()?;
            meta.is_dir().then(|| (num, e.path()))
        })
        .max_by_key(|(n, _)| *n)
        .map(|(_, p)| p)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(text: &str, region_width: usize, soft_wrapped: bool) -> RawLine {
        RawLine {
            text: text.to_string(),
            soft_wrapped,
            indent: leading_spaces(text),
            content_end: display_width(text.trim_end()),
            region_width,
            partial_start: false,
        }
    }

    #[test]
    fn joins_soft_wrapped_lines_without_newlines() {
        let lines = vec![
            raw("https://example.com/very/long/path/", 35, true),
            raw("segment?query=1", 35, false),
        ];
        assert_eq!(
            smart_unwrap(&lines, false),
            "https://example.com/very/long/path/segment?query=1"
        );
        assert_eq!(
            smart_unwrap(&lines, true),
            "https://example.com/very/long/path/segment?query=1"
        );
    }

    #[test]
    fn unwraps_tui_hard_wrapped_prose_and_lists_for_teams() {
        let lines = vec![
            raw("● Pessoal, finalizamos o deploy da versão 2.4 em produção agora pouco e", 100, false),
            raw("  todos os testes de smoke passaram sem erros.", 100, false),
            raw("", 100, false),
            raw("  Principais pontos:", 100, false),
            raw("  - Latência p99 caiu de 240ms para 95ms no endpoint principal de", 100, false),
            raw("    pagamentos.", 100, false),
            raw("  - Monitoramento está 100% estável.", 100, false),
        ];
        assert_eq!(
            smart_unwrap(&lines, false),
            concat!(
                "Pessoal, finalizamos o deploy da versão 2.4 em produção agora pouco e todos os testes de smoke passaram sem erros.\n",
                "\n",
                "Principais pontos:\n",
                "- Latência p99 caiu de 240ms para 95ms no endpoint principal de pagamentos.\n",
                "- Monitoramento está 100% estável."
            )
        );
    }

    #[test]
    fn keeps_short_intentional_lines_and_code_separate() {
        let short = vec![
            raw("Nome: Gustavo", 100, false),
            raw("Cargo: Engenheiro", 100, false),
            raw("Time: Plataforma", 100, false),
        ];
        assert_eq!(
            smart_unwrap(&short, false),
            "Nome: Gustavo\nCargo: Engenheiro\nTime: Plataforma"
        );

        let code = vec![
            raw("  fn main() {", 100, false),
            raw("      let x = compute_value(1, 2);", 100, false),
            raw("      println!(\"{x}\");", 100, false),
            raw("  }", 100, false),
        ];
        assert_eq!(
            smart_unwrap(&code, false),
            "fn main() {\n    let x = compute_value(1, 2);\n    println!(\"{x}\");\n}"
        );
    }

    #[test]
    fn strips_box_borders_and_quote_bars_and_reflows() {
        let quoted = vec![
            raw("  │ Olá pessoal, o ambiente de homologação já está atualizado com a nova", 90, false),
            raw("  │ versão do serviço de autenticação.", 90, false),
        ];
        assert_eq!(
            smart_unwrap(&quoted, false),
            "Olá pessoal, o ambiente de homologação já está atualizado com a nova versão do serviço de autenticação."
        );

        let boxed = vec![
            raw("  ╭────────────────────────────────────────────╮", 80, false),
            raw("  │ printf \"hello\"                             │", 80, false),
            raw("  │ echo \"world\"                               │", 80, false),
            raw("  ╰────────────────────────────────────────────╯", 80, false),
        ];
        assert_eq!(smart_unwrap(&boxed, true), "printf \"hello\"\necho \"world\"");

        // Mixed selection (heading + multi-paragraph `|` blockquote) strips all quote bars cleanly.
        let mixed = vec![
            raw("  Teste 1 — Resumo", 90, false),
            raw("", 90, false),
            raw("  | Bom dia pessoal! Passando para avisar que o deploy em produção já foi", 90, false),
            raw("  | concluído com sucesso.", 90, false),
            raw("  |", 90, false),
            raw("  | Qualquer dúvida podem chamar por aqui!", 90, false),
        ];
        assert_eq!(
            smart_unwrap(&mixed, false),
            "Teste 1 — Resumo\n\nBom dia pessoal! Passando para avisar que o deploy em produção já foi concluído com sucesso.\n\nQualquer dúvida podem chamar por aqui!"
        );
    }
}
