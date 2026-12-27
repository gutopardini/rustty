//! Floating in-tab terminal search bar state and cell layout.

use std::ops::Range;

use unicode_width::UnicodeWidthChar;

use crate::cell::{BOLD, Cell, DIM, REVERSE};
use crate::color::Theme;
use crate::tabs::{LabelDraft, field_view};
use crate::term::SearchMatch;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchHit {
    Field(usize),
    CaseToggle,
    Prev,
    Next,
    Close,
}

pub struct SearchState {
    pub tab_id: u64,
    pub(crate) draft: LabelDraft,
    pub case_sensitive: bool,
    pub matches: Vec<SearchMatch>,
    pub active: Option<usize>,
    pub hover: Option<SearchHit>,
}

pub struct RenderedSearch {
    pub cols: u16,
    pub rows: u16,
    pub cells: Vec<Cell>,
    pub field_cols: Range<u16>,
    pub case_cols: Range<u16>,
    pub prev_cols: Range<u16>,
    pub next_cols: Range<u16>,
    pub close_cols: Range<u16>,
}

impl RenderedSearch {
    pub fn hit(&self, col: u16, row: u16) -> Option<SearchHit> {
        if row != 0 || col >= self.cols {
            return None;
        }
        if self.field_cols.contains(&col) {
            Some(SearchHit::Field(usize::from(col - self.field_cols.start)))
        } else if self.case_cols.contains(&col) {
            Some(SearchHit::CaseToggle)
        } else if self.prev_cols.contains(&col) {
            Some(SearchHit::Prev)
        } else if self.next_cols.contains(&col) {
            Some(SearchHit::Next)
        } else if self.close_cols.contains(&col) {
            Some(SearchHit::Close)
        } else {
            None
        }
    }
}

impl SearchState {
    pub fn new(tab_id: u64, initial_query: String) -> Self {
        Self {
            tab_id,
            draft: LabelDraft::new(initial_query),
            case_sensitive: false,
            matches: Vec::new(),
            active: None,
            hover: None,
        }
    }

    pub fn active_match(&self) -> Option<SearchMatch> {
        self.active.and_then(|idx| self.matches.get(idx).copied())
    }

    /// Stores updated matches and selects either the preserved active match (when passive)
    /// or the most recent match at or above `view_bottom_line`.
    pub fn apply_matches(
        &mut self,
        matches: Vec<SearchMatch>,
        view_bottom_line: u64,
        preserve_active: bool,
    ) -> Option<SearchMatch> {
        let prev = self.active_match();
        self.matches = matches;
        if self.matches.is_empty() {
            self.active = None;
            return None;
        }
        let next_idx = if preserve_active
            && let Some(prev_match) = prev
            && let Some(found) = self
                .matches
                .iter()
                .position(|m| m.start == prev_match.start && m.end == prev_match.end)
        {
            found
        } else {
            self.matches
                .iter()
                .rposition(|m| m.start.1 <= view_bottom_line)
                .unwrap_or(self.matches.len() - 1)
        };
        self.active = Some(next_idx);
        self.matches.get(next_idx).copied()
    }

    /// Moves UP to the previous (older) match, wrapping around to the bottom.
    pub fn step_prev(&mut self) -> Option<SearchMatch> {
        if self.matches.is_empty() {
            self.active = None;
            return None;
        }
        let len = self.matches.len();
        let next = self.active.and_then(|i| i.checked_sub(1)).unwrap_or(len - 1);
        self.active = Some(next);
        self.matches.get(next).copied()
    }

    /// Moves DOWN to the next (newer) match, wrapping around to the top.
    pub fn step_next(&mut self) -> Option<SearchMatch> {
        if self.matches.is_empty() {
            self.active = None;
            return None;
        }
        let len = self.matches.len();
        let next = self.active.map_or(0, |i| (i + 1) % len);
        self.active = Some(next);
        self.matches.get(next).copied()
    }

    pub fn render(&self, theme: Theme, max_cols: u16, cursor_on: bool) -> RenderedSearch {
        // Layout: [field][ ][counter(7)][ ][Aa(4)][ ][↑(3)][ ][↓(3)][ ][×(3)]
        // Fixed tail width = 1 + 7 + 1 + 4 + 1 + 3 + 1 + 3 + 1 + 3 = 25 cols.
        const COUNTER_W: u16 = 7;
        const CASE_W: u16 = 4;
        const BTN_W: u16 = 3;
        const TAIL_W: u16 = 1 + COUNTER_W + 1 + CASE_W + 1 + BTN_W + 1 + BTN_W + 1 + BTN_W;

        let target_cols = max_cols.clamp(TAIL_W + 3, 48);
        let field_w = target_cols.saturating_sub(TAIL_W).clamp(3, 22);
        let cols = field_w + TAIL_W;
        let bg = theme.bg.pack();
        let fg = theme.fg.pack();
        let muted = theme.muted.pack();
        let accent = theme.accent.pack();
        let danger = theme.danger.pack();

        let mut cells = vec![Cell::blank(fg, bg); usize::from(cols)];

        let field_cols = 0..field_w;
        if self.draft.text.is_empty() {
            let placeholder = "Find…";
            paint_at(&mut cells, 0, field_w as usize, placeholder, muted, bg, DIM);
            if cursor_on {
                cells[0].flags |= REVERSE;
            }
        } else {
            let (visible, cursor_col) = field_view(&self.draft.text, usize::from(field_w), self.draft.cursor);
            paint_at(&mut cells, 0, field_w as usize, &visible, fg, bg, 0);
            if cursor_on && cursor_col < usize::from(field_w) {
                cells[cursor_col].flags |= REVERSE;
            }
        }

        let counter_start = field_w + 1;
        if !self.draft.text.is_empty() {
            let (label, color) = if self.matches.is_empty() {
                ("0/0".to_owned(), danger)
            } else {
                let current = self.active.map_or(1, |i| i + 1);
                let total = if self.matches.len() > 999 {
                    "999+".to_owned()
                } else {
                    self.matches.len().to_string()
                };
                (format!("{current}/{total}"), muted)
            };
            let len = label.chars().count().min(usize::from(COUNTER_W));
            let offset = usize::from(COUNTER_W).saturating_sub(len);
            paint_at(&mut cells, usize::from(counter_start) + offset, len, &label, color, bg, 0);
        }

        let case_start = counter_start + COUNTER_W + 1;
        let case_cols = case_start..case_start + CASE_W;
        let (case_fg, case_flags) = if self.case_sensitive {
            (accent, BOLD)
        } else if self.hover == Some(SearchHit::CaseToggle) {
            (fg, 0)
        } else {
            (muted, 0)
        };
        paint_at(&mut cells, usize::from(case_start), usize::from(CASE_W), " Aa ", case_fg, bg, case_flags);

        let prev_start = case_cols.end + 1;
        let prev_cols = prev_start..prev_start + BTN_W;
        let prev_fg = if self.matches.is_empty() {
            muted
        } else if self.hover == Some(SearchHit::Prev) {
            fg
        } else {
            theme.tab_fg.pack()
        };
        paint_at(&mut cells, usize::from(prev_start), usize::from(BTN_W), " ↑ ", prev_fg, bg, 0);

        let next_start = prev_cols.end + 1;
        let next_cols = next_start..next_start + BTN_W;
        let next_fg = if self.matches.is_empty() {
            muted
        } else if self.hover == Some(SearchHit::Next) {
            fg
        } else {
            theme.tab_fg.pack()
        };
        paint_at(&mut cells, usize::from(next_start), usize::from(BTN_W), " ↓ ", next_fg, bg, 0);

        let close_start = next_cols.end + 1;
        let close_cols = close_start..close_start + BTN_W;
        let close_fg = if self.hover == Some(SearchHit::Close) {
            fg
        } else {
            muted
        };
        paint_at(&mut cells, usize::from(close_start), usize::from(BTN_W), " × ", close_fg, bg, 0);

        RenderedSearch {
            cols,
            rows: 1,
            cells,
            field_cols,
            case_cols,
            prev_cols,
            next_cols,
            close_cols,
        }
    }
}

fn paint_at(cells: &mut [Cell], start: usize, max_cols: usize, text: &str, fg: u32, bg: u32, flags: u32) {
    let mut col = start;
    let end = (start + max_cols).min(cells.len());
    for ch in text.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if w == 0 {
            continue;
        }
        if col + w > end {
            break;
        }
        cells[col] = Cell {
            cp: ch as u32,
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

    fn mk(line: u64) -> SearchMatch {
        SearchMatch {
            start: (0, line),
            end: (3, line),
        }
    }

    #[test]
    fn apply_matches_selects_latest_above_view_and_steps_wrap() {
        let mut s = SearchState::new(1, "foo".into());
        let matches = vec![mk(2), mk(10), mk(25)];
        assert_eq!(s.apply_matches(matches.clone(), 15, false), Some(mk(10)));
        assert_eq!(s.active, Some(1));

        // Passive preserve keeps exact active match even when earlier lines arrive.
        let shifted = vec![mk(0), mk(2), mk(10), mk(25)];
        assert_eq!(s.apply_matches(shifted, 30, true), Some(mk(10)));
        assert_eq!(s.active, Some(2));

        // step_prev walks upward and wraps from 0 to end.
        assert_eq!(s.step_prev(), Some(mk(2)));
        assert_eq!(s.step_prev(), Some(mk(0)));
        assert_eq!(s.step_prev(), Some(mk(25)));

        // step_next walks downward and wraps from end to 0.
        assert_eq!(s.step_next(), Some(mk(0)));
    }

    #[test]
    fn render_produces_non_overlapping_hit_zones_and_respects_max_cols() {
        let theme = crate::color::theme(0);
        let mut s = SearchState::new(1, "hello".into());
        s.apply_matches(vec![mk(1), mk(2)], 5, false);

        let view = s.render(theme, 46, true);
        assert!(view.cols <= 46);
        assert_eq!(view.rows, 1);
        assert_eq!(view.hit(view.field_cols.start, 0), Some(SearchHit::Field(0)));
        assert_eq!(view.hit(view.case_cols.start, 0), Some(SearchHit::CaseToggle));
        assert_eq!(view.hit(view.prev_cols.start, 0), Some(SearchHit::Prev));
        assert_eq!(view.hit(view.next_cols.start, 0), Some(SearchHit::Next));
        assert_eq!(view.hit(view.close_cols.start, 0), Some(SearchHit::Close));
        assert_eq!(view.hit(0, 1), None);

        assert!(view.field_cols.end < view.case_cols.start);
        assert!(view.case_cols.end < view.prev_cols.start);
        assert!(view.prev_cols.end < view.next_cols.start);
        assert!(view.next_cols.end < view.close_cols.start);
        assert_eq!(view.close_cols.end, view.cols);

        let narrow = s.render(theme, 28, false);
        assert!(narrow.cols <= 28);
        assert!(!narrow.field_cols.is_empty());
    }
}
