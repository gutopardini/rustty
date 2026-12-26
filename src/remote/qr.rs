//! Crisp Unicode half-block QR code encoder for GPU cell rendering.
//!
//! Each terminal cell packs two vertical QR modules (`' '`, `'▀'`, `'▄'`, `'█'`),
//! rendered with opaque `#000000` foreground and `#FFFFFF` background so phone
//! cameras scan reliably even over dark glass mode.

use qrcode::{Color, EcLevel, QrCode};

/// Encodes `payload` into `(cols, rows, chars)` with a 1-module quiet zone on every edge.
pub fn render_qr_halfblocks(payload: &str) -> Option<(u16, u16, Vec<char>)> {
    if payload.is_empty() {
        return None;
    }
    let code = QrCode::with_error_correction_level(payload.as_bytes(), EcLevel::L).ok()?;
    let width = code.width();
    let colors = code.to_colors();
    let border = 1usize;
    let total_w = width + border * 2;
    let total_h = width + border * 2;
    let rows = total_h.div_ceil(2);
    let mut out = Vec::with_capacity(total_w * rows);

    let is_dark = |x: usize, y: usize| -> bool {
        if x < border || y < border || x >= width + border || y >= width + border {
            return false;
        }
        colors[(y - border) * width + (x - border)] == Color::Dark
    };

    for row in 0..rows {
        let y_top = row * 2;
        let y_bot = y_top + 1;
        for x in 0..total_w {
            let top = is_dark(x, y_top);
            let bot = y_bot < total_h && is_dark(x, y_bot);
            let ch = match (top, bot) {
                (false, false) => ' ',
                (true, false) => '▀',
                (false, true) => '▄',
                (true, true) => '█',
            };
            out.push(ch);
        }
    }

    Some((total_w as u16, rows as u16, out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_tailscale_pairing_url_with_quiet_zone() {
        let url = "https://fedora-1.tail2a7627.ts.net:8443/#token=AbCdEfGhIjKlMnOpQrStUvWxYz012345";
        let (cols, rows, chars) = render_qr_halfblocks(url).expect("qr should render");
        assert_eq!(chars.len(), usize::from(cols) * usize::from(rows));
        assert!(cols >= 27 && cols <= 60, "unexpected QR width {cols}");
        assert!(rows >= 14 && rows <= 32, "unexpected QR height {rows}");

        // Leftmost and rightmost quiet-zone columns must be all light (' ').
        for r in 0..usize::from(rows) {
            assert_eq!(chars[r * usize::from(cols)], ' ');
            assert_eq!(chars[r * usize::from(cols) + usize::from(cols) - 1], ' ');
        }
        // Must contain dark modules inside.
        assert!(chars.iter().any(|&c| c != ' '));
    }

    #[test]
    fn rejects_empty_payload() {
        assert!(render_qr_halfblocks("").is_none());
    }
}
