//! 8-bit interleaved pixel buffers (L, LA, RGB or RGBA) and the operations on them.

use fast_image_resize as fir;

#[derive(Clone)]
pub struct Pix {
    pub w: u32,
    pub h: u32,
    /// 1 = L, 2 = LA, 3 = RGB, 4 = RGBA
    pub ch: u8,
    pub data: Vec<u8>,
}

impl Pix {
    pub fn new(w: u32, h: u32, ch: u8) -> Self {
        Self {
            w,
            h,
            ch,
            data: vec![0; w as usize * h as usize * ch as usize],
        }
    }

    pub fn pixels(&self) -> usize {
        self.w as usize * self.h as usize
    }

    pub fn has_alpha(&self) -> bool {
        self.ch == 2 || self.ch == 4
    }

    pub fn is_gray(&self) -> bool {
        self.ch <= 2
    }

    /// Convert to the given channel count (1..=4). Alpha is filled with 255 when added.
    pub fn to_channels(&self, ch: u8) -> Pix {
        if ch == self.ch {
            return self.clone();
        }
        let n = self.pixels();
        let mut out = Vec::with_capacity(n * ch as usize);
        let src = &self.data;
        let sc = self.ch as usize;
        for i in 0..n {
            let p = &src[i * sc..i * sc + sc];
            let (r, g, b, a) = match sc {
                1 => (p[0], p[0], p[0], 255),
                2 => (p[0], p[0], p[0], p[1]),
                3 => (p[0], p[1], p[2], 255),
                _ => (p[0], p[1], p[2], p[3]),
            };
            match ch {
                1 => out.push(luma(r, g, b)),
                2 => {
                    out.push(luma(r, g, b));
                    out.push(a);
                }
                3 => out.extend_from_slice(&[r, g, b]),
                _ => out.extend_from_slice(&[r, g, b, a]),
            }
        }
        Pix {
            w: self.w,
            h: self.h,
            ch,
            data: out,
        }
    }

    pub fn to_rgb_family(&self) -> Pix {
        match self.ch {
            1 => self.to_channels(3),
            2 => self.to_channels(4),
            _ => self.clone(),
        }
    }

    /// Drop an alpha channel that is fully opaque (it only costs bytes).
    pub fn drop_opaque_alpha(self) -> Pix {
        if !self.has_alpha() {
            return self;
        }
        let c = self.ch as usize;
        if self.data.chunks_exact(c).all(|p| p[c - 1] == 255) {
            self.to_channels(self.ch - 1)
        } else {
            self
        }
    }

    pub fn alpha_mean(&self) -> f64 {
        if !self.has_alpha() {
            return 255.0;
        }
        let c = self.ch as usize;
        let sum: u64 = self.data.chunks_exact(c).map(|p| p[c - 1] as u64).sum();
        sum as f64 / self.pixels().max(1) as f64
    }

    /// Number of distinct colours if at most `max`, else None (Pillow's getcolors).
    pub fn count_colors(&self, max: usize) -> Option<usize> {
        let c = self.ch as usize;
        let mut set = std::collections::HashSet::with_capacity(max + 1);
        for p in self.data.chunks_exact(c) {
            let mut key = 0u32;
            for &v in p {
                key = (key << 8) | v as u32;
            }
            set.insert(key);
            if set.len() > max {
                return None;
            }
        }
        Some(set.len())
    }

    /// Nearest-neighbour half size (used only to speed up colour counting).
    pub fn half_nearest(&self) -> Pix {
        let (w, h) = ((self.w / 2).max(1), (self.h / 2).max(1));
        let c = self.ch as usize;
        let mut out = Pix::new(w, h, self.ch);
        for y in 0..h as usize {
            for x in 0..w as usize {
                let s = ((y * 2) * self.w as usize + x * 2) * c;
                let d = (y * w as usize + x) * c;
                out.data[d..d + c].copy_from_slice(&self.data[s..s + c]);
            }
        }
        out
    }

    /// Apply an EXIF orientation (1..=8) to the pixels.
    pub fn orient(self, o: u8) -> Pix {
        match o {
            2 => self.flip_h(),
            3 => self.rotate180(),
            4 => self.flip_v(),
            5 => self.transpose(),
            6 => self.rotate90cw(),
            7 => self.transpose().rotate180(),
            8 => self.rotate270cw(),
            _ => self,
        }
    }

    pub fn flip_h(mut self) -> Pix {
        let c = self.ch as usize;
        let row = self.w as usize * c;
        for r in self.data.chunks_exact_mut(row) {
            let w = self.w as usize;
            for x in 0..w / 2 {
                for k in 0..c {
                    r.swap(x * c + k, (w - 1 - x) * c + k);
                }
            }
        }
        self
    }

    pub fn flip_v(mut self) -> Pix {
        let row = self.w as usize * self.ch as usize;
        let h = self.h as usize;
        for y in 0..h / 2 {
            let (a, b) = self.data.split_at_mut((h - 1 - y) * row);
            a[y * row..y * row + row].swap_with_slice(&mut b[..row]);
        }
        self
    }

    pub fn rotate180(self) -> Pix {
        self.flip_h().flip_v()
    }

    pub fn transpose(&self) -> Pix {
        let c = self.ch as usize;
        let (w, h) = (self.w as usize, self.h as usize);
        let mut out = Pix::new(self.h, self.w, self.ch);
        for y in 0..h {
            for x in 0..w {
                let s = (y * w + x) * c;
                let d = (x * h + y) * c;
                out.data[d..d + c].copy_from_slice(&self.data[s..s + c]);
            }
        }
        out
    }

    pub fn rotate90cw(self) -> Pix {
        self.transpose().flip_h()
    }

    pub fn rotate270cw(self) -> Pix {
        self.transpose().flip_v()
    }

    /// Lanczos3 downscale so the long edge fits `max_dim`. Never upscales.
    pub fn resize_to(self, max_dim: u32) -> Pix {
        if max_dim == 0 || self.w.max(self.h) <= max_dim {
            return self;
        }
        let scale = max_dim as f64 / self.w.max(self.h) as f64;
        let nw = ((self.w as f64 * scale).round() as u32).max(1);
        let nh = ((self.h as f64 * scale).round() as u32).max(1);
        self.resize_exact(nw, nh)
    }

    pub fn resize_exact(self, nw: u32, nh: u32) -> Pix {
        let pt = match self.ch {
            1 => fir::PixelType::U8,
            2 => fir::PixelType::U8x2,
            3 => fir::PixelType::U8x3,
            _ => fir::PixelType::U8x4,
        };
        let (w, h, ch) = (self.w, self.h, self.ch);
        let Ok(src) = fir::images::Image::from_vec_u8(w, h, self.data, pt) else {
            return Pix::new(nw, nh, ch);
        };
        let mut dst = fir::images::Image::new(nw, nh, pt);
        let mut resizer = fir::Resizer::new();
        let opts = fir::ResizeOptions::new().resize_alg(fir::ResizeAlg::Convolution(fir::FilterType::Lanczos3));
        if resizer.resize(&src, &mut dst, &opts).is_err() {
            return Pix {
                w,
                h,
                ch,
                data: src.into_vec(),
            };
        }
        Pix {
            w: nw,
            h: nh,
            ch,
            data: dst.into_vec(),
        }
    }

    /// Composite over mid-grey and return RGB (what the quality guard compares).
    pub fn flatten_rgb(&self) -> Pix {
        match self.ch {
            3 => self.clone(),
            1 => self.to_channels(3),
            _ => {
                let rgba = self.to_channels(4);
                let mut out = Vec::with_capacity(self.pixels() * 3);
                for p in rgba.data.chunks_exact(4) {
                    let a = p[3] as u32;
                    for k in 0..3 {
                        out.push(((p[k] as u32 * a + 128 * (255 - a) + 127) / 255) as u8);
                    }
                }
                Pix {
                    w: self.w,
                    h: self.h,
                    ch: 3,
                    data: out,
                }
            }
        }
    }
}

/// ITU-R 601-2 luma, as Pillow's convert("L").
#[inline]
pub fn luma(r: u8, g: u8, b: u8) -> u8 {
    ((r as u32 * 19595 + g as u32 * 38470 + b as u32 * 7471 + 0x8000) >> 16) as u8
}
