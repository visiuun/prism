//! Quality guard: SSIM on the most detailed tiles, plus colour and transparency checks.

use super::pix::{Pix, luma};

/// Worst-tile SSIM a normal photo reaches at quality q (calibrated on real photos and screenshots).
pub fn guard_target(q: u32) -> f64 {
    0.72 + 0.0024 * q as f64
}

pub const GUARD_FLOOR: f64 = 0.70;
const TILE: usize = 384;

pub struct Reference {
    w: u32,
    h: u32,
    has_alpha: bool,
    luma: Vec<f64>,
    means: [f64; 3],
    alpha_mean: f64,
    tiles: Vec<(usize, usize, usize, usize)>,
}

fn rgb_luma_means(flat: &Pix) -> (Vec<f64>, [f64; 3]) {
    let n = flat.pixels().max(1) as f64;
    let mut sums = [0u64; 3];
    let mut l = Vec::with_capacity(flat.pixels());
    for p in flat.data.chunks_exact(3) {
        sums[0] += p[0] as u64;
        sums[1] += p[1] as u64;
        sums[2] += p[2] as u64;
        l.push(luma(p[0], p[1], p[2]) as f64);
    }
    (l, [sums[0] as f64 / n, sums[1] as f64 / n, sums[2] as f64 / n])
}

impl Reference {
    pub fn new(img: &Pix) -> Self {
        let flat = img.flatten_rgb();
        let (luma, means) = rgb_luma_means(&flat);
        let mut r = Self {
            w: img.w,
            h: img.h,
            has_alpha: img.has_alpha(),
            luma,
            means,
            alpha_mean: img.alpha_mean(),
            tiles: Vec::new(),
        };
        r.tiles = r.detail_tiles();
        r
    }

    fn detail_tiles(&self) -> Vec<(usize, usize, usize, usize)> {
        let (w, h) = (self.w as usize, self.h as usize);
        if h <= TILE || w <= TILE {
            return vec![(0, 0, h, w)];
        }
        let lin = |n: usize| -> Vec<usize> { (0..4).map(|i| ((n - TILE) as f64 * i as f64 / 3.0) as usize).collect() };
        let mut spots = Vec::new();
        for &y in &lin(h) {
            for &x in &lin(w) {
                let mut s = 0.0;
                let mut s2 = 0.0;
                for yy in y..y + TILE {
                    let row = &self.luma[yy * w + x..yy * w + x + TILE];
                    for &v in row {
                        s += v;
                        s2 += v * v;
                    }
                }
                let n = (TILE * TILE) as f64;
                let var = s2 / n - (s / n) * (s / n);
                spots.push((var, y, x));
            }
        }
        spots.sort_by(|a, b| b.partial_cmp(a).unwrap_or(std::cmp::Ordering::Equal));
        spots.into_iter().take(4).map(|(_, y, x)| (y, x, y + TILE, x + TILE)).collect()
    }

    /// (worst detail-tile SSIM, problem or None).
    pub fn score(&self, decoded: &Pix) -> (f64, Option<String>) {
        if decoded.w != self.w || decoded.h != self.h {
            return (0.0, Some(format!("size changed to {}x{}", decoded.w, decoded.h)));
        }
        let flat = decoded.flatten_rgb();
        let (luma, means) = rgb_luma_means(&flat);
        let drift = (0..3).map(|i| (self.means[i] - means[i]).abs()).fold(0.0, f64::max);
        if drift > 4.0 {
            return (0.0, Some(format!("colour shift of {drift:.1} levels")));
        }
        if self.has_alpha {
            if !decoded.has_alpha() {
                return (0.0, Some("transparency lost".into()));
            }
            if (self.alpha_mean - decoded.alpha_mean()).abs() > 2.0 {
                return (0.0, Some("transparency changed".into()));
            }
        }
        let w = self.w as usize;
        let worst = self
            .tiles
            .iter()
            .map(|&(y0, x0, y1, x1)| ssim(&self.luma, &luma, w, y0, x0, y1, x1))
            .fold(f64::INFINITY, f64::min);
        (worst, None)
    }
}

/// Mean SSIM over a region with a k×k box window (summed-area tables).
fn ssim(a: &[f64], b: &[f64], stride: usize, y0: usize, x0: usize, y1: usize, x1: usize) -> f64 {
    const K: usize = 7;
    let (h, w) = (y1 - y0, x1 - x0);
    if h < K || w < K {
        return 1.0;
    }
    let c1 = (0.01f64 * 255.0).powi(2);
    let c2 = (0.03f64 * 255.0).powi(2);
    let (iw, ih) = (w + 1, h + 1);
    let mut sa = vec![0f64; iw * ih];
    let mut sb = vec![0f64; iw * ih];
    let mut saa = vec![0f64; iw * ih];
    let mut sbb = vec![0f64; iw * ih];
    let mut sab = vec![0f64; iw * ih];
    for y in 0..h {
        let (mut ra, mut rb, mut raa, mut rbb, mut rab) = (0.0, 0.0, 0.0, 0.0, 0.0);
        for x in 0..w {
            let va = a[(y0 + y) * stride + x0 + x];
            let vb = b[(y0 + y) * stride + x0 + x];
            ra += va;
            rb += vb;
            raa += va * va;
            rbb += vb * vb;
            rab += va * vb;
            let i = (y + 1) * iw + x + 1;
            let up = y * iw + x + 1;
            sa[i] = sa[up] + ra;
            sb[i] = sb[up] + rb;
            saa[i] = saa[up] + raa;
            sbb[i] = sbb[up] + rbb;
            sab[i] = sab[up] + rab;
        }
    }
    let n = (K * K) as f64;
    let boxsum = |s: &[f64], y: usize, x: usize| s[(y + K) * iw + x + K] - s[y * iw + x + K] - s[(y + K) * iw + x] + s[y * iw + x];
    let mut total = 0.0;
    let mut count = 0usize;
    for y in 0..=h - K {
        for x in 0..=w - K {
            let ma = boxsum(&sa, y, x) / n;
            let mb = boxsum(&sb, y, x) / n;
            let va = boxsum(&saa, y, x) / n - ma * ma;
            let vb = boxsum(&sbb, y, x) / n - mb * mb;
            let cov = boxsum(&sab, y, x) / n - ma * mb;
            total += ((2.0 * ma * mb + c1) * (2.0 * cov + c2)) / ((ma * ma + mb * mb + c1) * (va + vb + c2));
            count += 1;
        }
    }
    total / count.max(1) as f64
}
