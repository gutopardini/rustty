use memchr::{memchr3, memmem};
use vte::Perform;

use crate::term::Term;

// Each APC carries at most 4096 bytes of image data. Leave room for the parameters.
const MAX_APC: usize = 4096 + 256;
const ESC: u8 = 0x1b;

pub(crate) struct Parser {
    vte: vte::Parser,
    state: State,
    /// True only when `self.vte` is guaranteed to be in `State::Ground`.
    vte_ground: bool,
    apc: Vec<u8>,
    overflow: bool,
}

impl Default for Parser {
    fn default() -> Self {
        Self {
            vte: vte::Parser::default(),
            state: State::Text,
            vte_ground: true,
            apc: Vec::new(),
            overflow: false,
        }
    }
}

#[derive(Default)]
enum State {
    #[default]
    Text,
    Escape,
    Apc,
    ApcEscape,
}

impl Parser {
    /// Feed `bytes`. A completed Kitty graphics command is returned so the image can be
    /// decoded without holding the terminal lock across the rest of the stream.
    pub(crate) fn advance<'a>(
        &mut self,
        term: &mut Term,
        mut bytes: &'a [u8],
    ) -> (&'a [u8], Option<Vec<u8>>) {
        while !bytes.is_empty() {
            match self.state {
                State::Text if self.vte_ground => {
                    while !bytes.is_empty() {
                        let b = bytes[0];
                        if (0x20..=0x7e).contains(&b) {
                            let n = ascii_run_len(bytes);
                            term.put_ascii_bytes(&bytes[..n]);
                            bytes = &bytes[n..];
                        } else if b == b'\r' {
                            term.carriage_return();
                            bytes = &bytes[1..];
                        } else if b == b'\n' {
                            term.linefeed_output();
                            bytes = &bytes[1..];
                        } else if b == ESC {
                            if bytes.len() >= 2 && bytes[1] == b'_' {
                                self.vte.advance(term, &bytes[..2]);
                                self.vte_ground = false;
                                bytes = &bytes[2..];
                                self.state = State::Apc;
                                break;
                            }
                            if bytes.len() >= 3 && bytes[1] == b'[' {
                                let mut j = 2;
                                let mut plain_num = true;
                                while j < bytes.len() && (0x20..=0x3f).contains(&bytes[j]) {
                                    let c = bytes[j];
                                    plain_num &= c.is_ascii_digit() || c == b';';
                                    j += 1;
                                }
                                if j < bytes.len() && (0x40..=0x7e).contains(&bytes[j]) {
                                    let action = bytes[j];
                                    let end = j + 1;
                                    if plain_num && (action == b'm' || action == b'H' || action == b'f')
                                        && fast_csi(term, &bytes[2..j], action)
                                    {
                                        bytes = &bytes[end..];
                                        continue;
                                    }
                                    self.vte.advance(term, &bytes[..end]);
                                    bytes = &bytes[end..];
                                    continue;
                                }
                            }
                            if bytes.len() == 1 {
                                self.vte.advance(term, bytes);
                                self.vte_ground = false;
                                self.state = State::Escape;
                                bytes = &[];
                                break;
                            }
                            self.vte_ground = false;
                            break;
                        } else if b >= 0x80 {
                            let mut n = 1;
                            while n < bytes.len() && bytes[n] >= 0x80 {
                                n += 1;
                            }
                            if let Ok(text) = std::str::from_utf8(&bytes[..n]) {
                                for ch in text.chars() {
                                    if ('\u{80}'..='\u{9f}').contains(&ch) {
                                        term.execute(ch as u8);
                                    } else {
                                        term.print(ch);
                                    }
                                }
                                bytes = &bytes[n..];
                            } else {
                                self.vte_ground = false;
                                break;
                            }
                        } else if b == b'\t' {
                            term.tab_step();
                            bytes = &bytes[1..];
                        } else if b == 0x08 {
                            term.backspace();
                            bytes = &bytes[1..];
                        } else if b == 0x07 {
                            term.ring_bell();
                            bytes = &bytes[1..];
                        } else if b == 0x7f {
                            term.print('\x7f');
                            bytes = &bytes[1..];
                        } else {
                            term.execute(b);
                            bytes = &bytes[1..];
                        }
                    }
                }
                State::Text => {
                    let apc_start = memmem::find(bytes, b"\x1b_");
                    let limit = apc_start.unwrap_or(bytes.len());
                    let mut i = 0;
                    while i < limit {
                        term.vte_ground_reached = false;
                        self.vte.advance(term, &bytes[i..i + 1]);
                        i += 1;
                        if term.vte_ground_reached {
                            self.vte_ground = true;
                            break;
                        }
                    }
                    if self.vte_ground {
                        bytes = &bytes[i..];
                        continue;
                    }
                    if let Some(start) = apc_start {
                        self.vte.advance(term, &bytes[start..start + 2]);
                        bytes = &bytes[start + 2..];
                        self.state = State::Apc;
                    } else {
                        if bytes.last() == Some(&ESC) {
                            self.state = State::Escape;
                        }
                        bytes = &[];
                        break;
                    }
                }
                State::Escape => {
                    self.state = State::Text;
                    if bytes[0] == b'_' {
                        self.vte.advance(term, &bytes[..1]);
                        self.vte_ground = false;
                        bytes = &bytes[1..];
                        self.state = State::Apc;
                    }
                }
                State::Apc => {
                    let end = memchr3(ESC, 0x18, 0x1a, bytes).unwrap_or(bytes.len());
                    if !self.overflow {
                        self.overflow = self.apc.len() + end > MAX_APC;
                        if !self.overflow {
                            self.apc.extend_from_slice(&bytes[..end]);
                        }
                    }
                    bytes = &bytes[end..];
                    if let Some(&byte) = bytes.first() {
                        self.vte.advance(term, &bytes[..1]);
                        bytes = &bytes[1..];
                        if byte == ESC {
                            self.state = State::ApcEscape;
                        } else {
                            self.clear_apc();
                            self.state = State::Text;
                        }
                    }
                }
                State::ApcEscape => {
                    self.state = State::Escape;
                    if bytes[0] == b'\\' {
                        term.vte_ground_reached = false;
                        self.vte.advance(term, &bytes[..1]);
                        self.vte_ground = term.vte_ground_reached;
                        bytes = &bytes[1..];
                        self.state = State::Text;
                        if !self.overflow
                            && let Some(command) = self.apc.strip_prefix(b"G")
                        {
                            let command = command.to_vec();
                            self.clear_apc();
                            return (bytes, Some(command));
                        }
                    }
                    self.clear_apc();
                }
            }
        }
        (bytes, None)
    }

    fn clear_apc(&mut self) {
        self.apc.clear();
        self.overflow = false;
    }
}

/// Counts leading printable ASCII bytes (`0x20..=0x7E`).
///
/// Eight bytes are classified with one subtract pair. A byte is outside the
/// range when either `b - 0x20` or `0x7E - b` sets the high bit.
#[inline(always)]
fn ascii_run_len(bytes: &[u8]) -> usize {
    let mut i = 0;
    while i + 16 <= bytes.len() {
        let first = u64::from_le_bytes(bytes[i..i + 8].try_into().unwrap());
        let second = u64::from_le_bytes(bytes[i + 8..i + 16].try_into().unwrap());
        let first_miss = ascii_miss_mask(first);
        let second_miss = ascii_miss_mask(second);
        if first_miss | second_miss != 0 {
            if first_miss != 0 {
                return i + (first_miss.trailing_zeros() / 8) as usize;
            }
            return i + 8 + (second_miss.trailing_zeros() / 8) as usize;
        }
        i += 16;
    }
    if i + 8 <= bytes.len() {
        let word = u64::from_le_bytes(bytes[i..i + 8].try_into().unwrap());
        let miss = ascii_miss_mask(word);
        if miss != 0 {
            return i + (miss.trailing_zeros() / 8) as usize;
        }
        i += 8;
    }
    while i < bytes.len() && bytes[i].wrapping_sub(0x20) <= 0x5e {
        i += 1;
    }
    i
}

#[inline(always)]
fn ascii_miss_mask(word: u64) -> u64 {
    let below = word.wrapping_sub(0x2020_2020_2020_2020);
    let above = 0x7e7e_7e7e_7e7e_7e7eu64.wrapping_sub(word);
    (below | above) & 0x8080_8080_8080_8080
}

/// Fast-path for plain `;`-separated numeric `m` (SGR) and `H`/`f` (CUP) sequences.
/// Returns `false` if the parameter count exceeds the stack buffer so `vte` handles it.
#[inline]
fn fast_csi(term: &mut Term, params: &[u8], action: u8) -> bool {
    if params.is_empty() {
        match action {
            b'm' => term.sgr_flat(&[]),
            b'H' | b'f' => term.move_cup(1, 1),
            _ => return false,
        }
        return true;
    }
    let mut values = [0u16; 16];
    let mut count = 0usize;
    let mut cur = 0u16;
    for &b in params {
        if b == b';' {
            if count >= values.len() {
                return false;
            }
            values[count] = cur;
            count += 1;
            cur = 0;
        } else {
            cur = cur.saturating_mul(10).saturating_add(u16::from(b - b'0'));
        }
    }
    if count >= values.len() {
        return false;
    }
    values[count] = cur;
    count += 1;
    match action {
        b'm' => term.sgr_flat(&values[..count]),
        b'H' | b'f' => {
            let row = values[0];
            let col = if count >= 2 { values[1] } else { 1 };
            term.move_cup(row, col);
        }
        _ => return false,
    }
    true
}

#[cfg(test)]
mod tests {
    use super::ascii_run_len;

    #[test]
    fn ascii_run_stops_on_the_first_non_printable() {
        assert_eq!(ascii_run_len(b""), 0);
        assert_eq!(ascii_run_len(b"abc"), 3);
        assert_eq!(ascii_run_len(b" "), 1);
        assert_eq!(ascii_run_len(&[0x7e, 0x20, b'\n']), 2);
        assert_eq!(ascii_run_len(&[0x1f]), 0);
        assert_eq!(ascii_run_len(&[0x7f]), 0);
        let mut long = vec![b'a'; 40];
        long.push(0);
        assert_eq!(ascii_run_len(&long), 40);
        long[15] = b'\r';
        assert_eq!(ascii_run_len(&long), 15);
        long[15] = b'a';
        long[8] = 0x7f;
        assert_eq!(ascii_run_len(&long), 8);
    }
}
