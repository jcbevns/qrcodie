//! Synthetic "camera frames": QR codes rendered into greyscale luma buffers.
//! Test-only (qrcodegen is a dev-dependency); used by the decoder tests and
//! the screenshot generator.

use qrcodegen::{QrCode, QrCodeEcc};

/// Render text into a greyscale frame containing a QR code.
/// Returns (buffer, side length in pixels).
pub fn render_qr_frame(text: &str, module: usize, quiet: usize, invert: bool) -> (Vec<u8>, u32) {
    let qr = QrCode::encode_text(text, QrCodeEcc::Medium).expect("qr encode");
    let n = qr.size() as usize;
    let dim = (n + 2 * quiet) * module;

    let bg: u8 = if invert { 0 } else { 255 };
    let fg: u8 = if invert { 255 } else { 0 };
    let mut buf = vec![bg; dim * dim];
    for y in 0..n {
        for x in 0..n {
            if qr.get_module(x as i32, y as i32) {
                for dy in 0..module {
                    for dx in 0..module {
                        let px = (quiet + x) * module + dx;
                        let py = (quiet + y) * module + dy;
                        buf[py * dim + px] = fg;
                    }
                }
            }
        }
    }
    (buf, dim as u32)
}

/// Scan a greyscale frame with the same zedbar config as live decoding.
/// Returns the decoded payloads.
pub fn scan_frame(frame: &[u8], w: u32, h: u32) -> Vec<String> {
    let config = zedbar::DecoderConfig::new()
        .enable(zedbar::config::QrCode)
        .test_inverted(true)
        .retry_undecoded_regions(true)
        .scan_density(2, 2);
    let mut scanner = zedbar::Scanner::with_config(config);
    let mut img = zedbar::Image::from_gray(frame, w, h).expect("synthetic frame");
    scanner
        .scan(&mut img)
        .iter()
        .filter_map(|s| s.data_string().map(|d| d.trim_end().to_string()))
        .collect()
}
