//! Side panel: header + scrolling log, rasterized into an RGBA texture that
//! is only re-uploaded when its content changes.

use crate::font;
use sdl2::pixels::PixelFormatEnum;
use sdl2::render::{Texture, TextureCreator};

pub type Color = (u8, u8, u8, u8);

pub const DIM: Color = (130, 130, 140, 255);
pub const OK: Color = (95, 220, 120, 255);
pub const WARN: Color = (240, 190, 70, 255);
pub const ERR: Color = (240, 95, 95, 255);
pub const DATA: Color = (120, 200, 255, 255);
pub const ACCENT: Color = (150, 120, 255, 255);

const BG: Color = (16, 17, 22, 255);
const HEADER_BG: Color = (30, 32, 44, 255);
const DIVIDER: Color = (55, 58, 72, 255);
pub const LINE_H: usize = 10;

pub struct Panel<'a> {
    width: usize,
    height: usize,
    buf: Vec<u8>, // RGBA
    texture: Texture<'a>,
    lines: Vec<(String, Color)>,
    dirty: bool,
}

impl<'a> Panel<'a> {
    pub fn new<V>(
        creator: &'a TextureCreator<V>,
        width: usize,
        height: usize,
    ) -> Self {
        let texture = creator
            .create_texture_streaming(PixelFormatEnum::ABGR8888, width as u32, height as u32)
            .unwrap();
        let mut panel = Panel {
            width,
            height,
            buf: vec![0; width * height * 4],
            texture,
            lines: Vec::new(),
            dirty: true,
        };
        panel.rasterize();
        panel.dirty = false;
        panel
    }

    pub fn texture(&self) -> &Texture<'a> {
        &self.texture
    }

    /// Add a log line (wrapped at panel width). Re-rasterizes on next sync.
    pub fn log(&mut self, msg: &str, color: Color) {
        let cols = self.width / (font::GLYPH_W + 1);
        for chunk in wrap(msg, cols) {
            self.lines.push((chunk, color));
        }
        if self.lines.len() > 4000 {
            self.lines.drain(..500);
        }
        self.dirty = true;
    }

    /// Upload the texture if content changed since the last sync.
    pub fn sync(&mut self) {
        if self.dirty {
            self.rasterize();
            self.texture
                .update(None, &self.buf, self.width * 4)
                .unwrap();
            self.dirty = false;
        }
    }

    /// Drop the most recent log line (screenshot generator composes states).
    #[cfg(test)]
    pub fn lines_last_removed(&mut self) {
        self.lines.pop();
        self.dirty = true;
    }

    fn rasterize(&mut self) {
        let (w, h) = (self.width, self.height);
        let buf = &mut self.buf;

        // background
        for p in buf.as_chunks_mut::<4>().0 {
            p[0] = BG.0;
            p[1] = BG.1;
            p[2] = BG.2;
            p[3] = BG.3;
        }

        // header block
        let header_h = 3 * LINE_H + 8;
        for y in 0..header_h {
            for x in 0..w {
                put(buf, w, h, x, y, HEADER_BG);
            }
        }

        font_draw(buf, w, h, 8, 7, "qrcodie", ACCENT);
        font_draw(buf, w, h, 8, 7 + LINE_H, "wifi qr scanner", DIM);
        font_draw(buf, w, h, 8, 7 + 2 * LINE_H, "q/Esc: quit", DIM);

        // divider
        for x in 0..w {
            put(buf, w, h, x, header_h - 2, DIVIDER);
        }

        // log lines, bottom-anchored
        let log_top = header_h + 4;
        let show = (h - log_top) / LINE_H;
        let skip = self.lines.len().saturating_sub(show);
        for (i, (line, color)) in self.lines[skip..].iter().enumerate() {
            font_draw(buf, w, h, 4, log_top + i * LINE_H, line, *color);
        }
    }
}

fn put(buf: &mut [u8], w: usize, h: usize, x: usize, y: usize, c: Color) {
    if x < w && y < h {
        let i = (y * w + x) * 4;
        buf[i..i + 4].copy_from_slice(&[c.0, c.1, c.2, c.3]);
    }
}

fn font_draw(buf: &mut [u8], w: usize, h: usize, x0: usize, y0: usize, s: &str, c: Color) {
    let mut x = x0;
    for ch in s.chars() {
        for (ry, row) in font::glyph(ch).iter().enumerate() {
            for (rx, bit) in row.chars().enumerate() {
                if bit == '1' {
                    put(buf, w, h, x + rx, y0 + ry, c);
                }
            }
        }
        x += font::GLYPH_W + 1;
    }
}

/// Split into display chunks of at most `cols` chars (breaking at spaces).
pub fn wrap(s: &str, cols: usize) -> Vec<String> {
    if cols == 0 {
        return vec![s.to_string()];
    }
    let mut out = Vec::new();
    let mut rest = s;
    loop {
        if rest.chars().count() <= cols {
            out.push(rest.to_string());
            return out;
        }
        let mut cut = cols;
        for (i, c) in rest.char_indices() {
            if i > cols {
                break;
            }
            if c == ' ' && i > 0 {
                cut = i;
            }
        }
        let end = rest
            .char_indices()
            .nth(cut)
            .map(|(i, _)| i)
            .unwrap_or(rest.len());
        out.push(rest[..end].to_string());
        rest = rest[end..].trim_start();
        if rest.is_empty() {
            return out;
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn wraps_long_lines() {
        let w = super::wrap(&"a ".repeat(60), 53);
        assert!(w.iter().all(|l| l.chars().count() <= 53));
        assert!(w.len() >= 2);
    }

    #[test]
    fn keeps_short_lines() {
        assert_eq!(super::wrap("hello", 53).len(), 1);
    }
}
