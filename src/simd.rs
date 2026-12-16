use crate::cell::Cell;

const MIX: u64 = 0x100000001b3;
pub(crate) const SEED: u64 = 0x517cc1b727220a95;

#[inline(always)]
fn mix(hash: u64, word: u64) -> u64 {
    hash.wrapping_mul(MIX) ^ word
}

/// One cell, in the same order as [`hash_cells`].
#[inline(always)]
pub(crate) fn mix_cell(hash: u64, cell: Cell) -> u64 {
    let low = u64::from(cell.cp) | (u64::from(cell.fg) << 32);
    let high = u64::from(cell.bg) | (u64::from(cell.flags) << 32);
    mix(mix(hash, low), high)
}

fn hash_words(mut hash: u64, bytes: &[u8]) -> u64 {
    let mut offset = 0;
    while offset + 8 <= bytes.len() {
        let word = u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap());
        hash = mix(hash, word);
        offset += 8;
    }
    if offset < bytes.len() {
        let mut tail = [0u8; 8];
        tail[..bytes.len() - offset].copy_from_slice(&bytes[offset..]);
        hash = mix(hash, u64::from_le_bytes(tail));
    }
    hash
}

/// Stable hash of one line. The mix matches on every CPU.
pub fn hash_cells(cells: &[Cell]) -> u64 {
    hash_words(SEED, bytemuck::cast_slice(cells))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cell::Cell;

    #[test]
    fn hash_matches_the_word_mix_and_changes_with_length() {
        let cells: Vec<Cell> = (0..40)
            .map(|i| Cell {
                cp: i,
                fg: i.wrapping_mul(3),
                bg: 0x11,
                flags: i & 7,
            })
            .collect();
        let bytes: &[u8] = bytemuck::cast_slice(&cells);
        assert_eq!(hash_cells(&cells), hash_words(SEED, bytes));
        assert_ne!(hash_cells(&cells[..10]), hash_cells(&cells));
        assert_eq!(hash_cells(&[]), SEED);
    }
}
