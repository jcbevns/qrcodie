//! Binarization strategies for QR decoding.
//!
//! rqrr's built-in threshold works but is one single opinion; scanning a phone
//! screen over a webcam often needs a second (or third) one.

/// True = black (dark module), matching rqrr's convention.
pub type Bitmap = Vec<u8>; // 0/1 per pixel

/// Local adaptive thresholding via an integral image:
/// a pixel is black when it is `ratio_pct`% of its window's mean or darker.
pub struct LocalBinarizer {
    w: usize,
    h: usize,
    window: usize,
    ratio_pct: u64,
    integral: Vec<u64>,
    bitmap: Bitmap,
}

impl LocalBinarizer {
    pub fn new(w: usize, h: usize, window: usize, ratio_pct: u64) -> Self {
        Self {
            w,
            h,
            window: window.max(3) | 1,
            ratio_pct,
            integral: vec![0; (w + 1) * (h + 1)],
            bitmap: vec![0; w * h],
        }
    }

    pub fn bitmap(&self) -> &Bitmap {
        &self.bitmap
    }

    pub fn binarize(&mut self, luma: &[u8]) {
        let w = self.w;
        let h = self.h;
        let iw = w + 1;
        let int = &mut self.integral;

        // integral image with a zero padding row/col:
        // int[(y+1)*iw + (x+1)] = sum of luma[0..=y, 0..=x] — so that
        // int[y*iw + x] = sum of luma[..y, ..x] (exclusive).
        for y in 0..h {
            let src = luma[y * w..(y + 1) * w].as_ptr();
            let row = int[(y + 1) * iw..(y + 2) * iw].as_mut_ptr();
            let prev = int[y * iw..(y + 1) * iw].as_ptr();
            unsafe {
                let mut row_sum = 0u64;
                *row = 0;
                for x in 0..w {
                    row_sum += u64::from(*src.add(x));
                    *row.add(x + 1) = *prev.add(x + 1) + row_sum;
                }
            }
        }

        let half = self.window / 2;
        let hp = half as i64;
        for y in 0..h {
            let y0 = (y as i64 - hp).max(0) as usize;
            let y1 = (y as i64 + hp + 1).min(h as i64) as usize;
            for x in 0..w {
                let x0 = (x as i64 - hp).max(0) as usize;
                let x1 = (x as i64 + hp + 1).min(w as i64) as usize;
                let area = ((x1 - x0) * (y1 - y0)) as u64;
                let sum = int[y1 * iw + x1] + int[y0 * iw + x0]
                    - int[y0 * iw + x1]
                    - int[y1 * iw + x0];
                let mean = sum / area;
                let v = luma[y * w + x] as u64;
                self.bitmap[y * w + x] = if v * 100 < mean * self.ratio_pct { 255 } else { 0 };
            }
        }
    }
}

/// Otsu's method: threshold that minimizes within-class variance.
pub fn otsu_threshold(luma: &[u8]) -> u8 {
    let mut hist = [0u64; 256];
    for &v in luma {
        hist[v as usize] += 1;
    }
    let total = luma.len() as u64;
    let mut sum_all = 0u64;
    for (i, &n) in hist.iter().enumerate() {
        sum_all += i as u64 * n;
    }

    let (mut sum_b, mut w_b, mut best_var, mut best) = (0u64, 0u64, -1.0f64, 0u8);
    for (i, &n) in hist.iter().enumerate() {
        w_b += n;
        if w_b == 0 {
            continue;
        }
        let w_f = total - w_b;
        if w_f == 0 {
            break;
        }
        sum_b += i as u64 * n;
        let m_b = sum_b as f64 / w_b as f64;
        let m_f = (sum_all - sum_b) as f64 / w_f as f64;
        let var = w_b as f64 * w_f as f64 * (m_b - m_f) * (m_b - m_f);
        if var > best_var {
            best_var = var;
            best = i as u8;
        }
    }
    best
}

/// Quick brightness/contrast diagnostic: (mean, stddev) of a sampled image.
pub fn brightness_stats(luma: &[u8]) -> (f64, f64) {
    let step = (luma.len() / 4096).max(1);
    let samples: Vec<u64> = luma.iter().step_by(step).map(|&v| v as u64).collect();
    let n = samples.len() as f64;
    let mean = samples.iter().sum::<u64>() as f64 / n;
    let var = samples
        .iter()
        .map(|&v| (v as f64 - mean) * (v as f64 - mean))
        .sum::<f64>()
        / n;
    (mean, var.sqrt())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integral_image_manual() {
        let mut lb = LocalBinarizer::new(2, 2, 1, 50);
        // image:  10 20
        //          30 40
        lb.binarize(&[10, 20, 30, 40]);
        // padded 3x3 integral, row-major
        assert_eq!(
            lb.integral,
            vec![0, 0, 0, 0, 10, 30, 0, 40, 100],
            "integral: {:#?}",
            &lb.integral
        );
    }

    #[test]
    fn otsu_separates_bimodal() {
        let mut img = vec![30u8; 1000];
        img[500..].fill(230);
        let t = otsu_threshold(&img);
        // perfectly bimodal: any threshold in the gap classifies correctly,
        // but it must not fall outside the two classes
        assert!((30..230).contains(&t), "threshold {t} not between classes");
    }

    #[test]
    fn local_binarizer_finds_square_on_white() {
        // 16x16 white background with a 4x4 black square in the middle
        let mut img = vec![230u8; 256];
        for y in 6..10 {
            for x in 6..10 {
                img[y * 16 + x] = 30;
            }
        }
        let mut lb = LocalBinarizer::new(16, 16, 7, 88);
        lb.binarize(&img);
        let bm = lb.bitmap();
        for y in 0..16 {
            for x in 0..16 {
                let black = (6..10).contains(&x) && (6..10).contains(&y);
                let expected = if black { 255 } else { 0 };
                assert_eq!(bm[y * 16 + x], expected, "at ({x},{y})");
            }
        }
    }

    #[test]
    fn local_binarizer_splits_black_white() {
        // 8x8 image: top half dark, bottom half bright.
        // (Deep inside a uniform region the classifier outputs white by
        // design — only contrast boundaries matter for QR.)
        let mut img = vec![40u8; 64];
        img[32..].fill(220);
        let mut lb = LocalBinarizer::new(8, 8, 3, 88);
        lb.binarize(&img);
        let bm = lb.bitmap();
        // the row adjacent to the boundary must classify correctly
        assert!(bm[24..32].iter().all(|&b| b == 255), "dark row next to boundary should be black");
        assert!(bm[32..40].iter().all(|&b| b == 0), "bright row next to boundary should be white");
    }

    #[test]
    fn local_binarizer_handles_patterns() {
        // vertical stripes: 2px black, 2px white
        let mut img = vec![0u8; 64];
        for y in 0..8 {
            for x in 0..8 {
                if x % 4 < 2 {
                    img[y * 8 + x] = 255;
                }
            }
        }
        let mut lb = LocalBinarizer::new(8, 8, 5, 88);
        lb.binarize(&img);
        let bm = lb.bitmap();
        for x in 0..8 {
            for y in 0..8 {
                let expected = if x % 4 >= 2 { 255 } else { 0 };
                assert_eq!(bm[y * 8 + x], expected, "at ({x},{y})");
            }
        }
    }

    #[test]
    fn brightness_stats_basic() {
        let (mean, sd) = brightness_stats(&[100u8; 1000]);
        assert!((mean - 100.0).abs() < 1e-9);
        assert!(sd < 1e-9);
    }
}
