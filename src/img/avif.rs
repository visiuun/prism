//! AVIF decoding with rav1d (the Rust port of dav1d): single images, tiled grids and alpha.

use std::ptr::NonNull;

use rav1d::include::dav1d::data::Dav1dData;
use rav1d::include::dav1d::dav1d::{Dav1dContext, Dav1dSettings};
use rav1d::include::dav1d::headers::{
    DAV1D_MC_BT709, DAV1D_MC_BT2020_CL, DAV1D_MC_BT2020_NCL, DAV1D_MC_IDENTITY, DAV1D_PIXEL_LAYOUT_I400, DAV1D_PIXEL_LAYOUT_I420,
    DAV1D_PIXEL_LAYOUT_I422,
};
use rav1d::include::dav1d::picture::Dav1dPicture;
use rav1d::src::lib::{
    dav1d_close, dav1d_data_create, dav1d_data_unref, dav1d_default_settings, dav1d_get_picture, dav1d_open, dav1d_picture_unref,
    dav1d_send_data,
};

use super::heif::{Heif, parse_grid};
use super::pix::Pix;

const EAGAIN: i32 = -11;

/// One decoded plane set, converted to 8-bit.
struct Planes {
    w: u32,
    h: u32,
    mono: bool,
    /// Full-resolution 8-bit planes: Y, then U and V upsampled (empty if mono).
    y: Vec<f32>,
    u: Vec<f32>,
    v: Vec<f32>,
    matrix: u32,
    full_range: bool,
}

fn decode_av1(obu: &[u8], threads: usize) -> Result<Planes, String> {
    unsafe {
        let mut settings = std::mem::MaybeUninit::<Dav1dSettings>::uninit();
        dav1d_default_settings(NonNull::new(settings.as_mut_ptr()).unwrap());
        let mut settings = settings.assume_init();
        settings.n_threads = threads.clamp(1, 8) as i32;
        settings.max_frame_delay = 1;
        settings.all_layers = 0;
        let mut ctx: Option<Dav1dContext> = None;
        if dav1d_open(NonNull::new(&mut ctx), NonNull::new(&mut settings)).0 != 0 || ctx.is_none() {
            return Err("AV1 decoder failed to start".into());
        }
        let result = (|| {
            let mut data = Dav1dData::default();
            let buf = dav1d_data_create(NonNull::new(&mut data), obu.len());
            if buf.is_null() {
                return Err("out of memory".to_string());
            }
            std::ptr::copy_nonoverlapping(obu.as_ptr(), buf, obu.len());
            let mut pic = Dav1dPicture::default();
            let mut got = false;
            for _ in 0..10_000 {
                if data.sz > 0 {
                    let r = dav1d_send_data(ctx.clone(), NonNull::new(&mut data)).0;
                    if r != 0 && r != EAGAIN {
                        dav1d_data_unref(NonNull::new(&mut data));
                        return Err(format!("AV1 data rejected ({r})"));
                    }
                }
                let r = dav1d_get_picture(ctx.clone(), NonNull::new(&mut pic)).0;
                if r == 0 {
                    got = true;
                    break;
                }
                if r != EAGAIN {
                    break;
                }
                if data.sz == 0 {
                    // Everything sent: keep draining until the frame comes out.
                    std::thread::yield_now();
                }
            }
            if data.sz > 0 {
                dav1d_data_unref(NonNull::new(&mut data));
            }
            if !got {
                return Err("AV1 stream produced no picture".into());
            }
            let planes = picture_planes(&pic);
            dav1d_picture_unref(NonNull::new(&mut pic));
            planes
        })();
        dav1d_close(NonNull::new(&mut ctx));
        result
    }
}

unsafe fn picture_planes(pic: &Dav1dPicture) -> Result<Planes, String> {
    let (w, h) = (pic.p.w as usize, pic.p.h as usize);
    if w == 0 || h == 0 {
        return Err("empty AV1 picture".into());
    }
    let bpc = pic.p.bpc as u32;
    let layout = pic.p.layout;
    let (matrix, full_range) = match pic.seq_hdr {
        Some(s) => {
            let s = unsafe { s.as_ref() };
            (s.mtrx, s.color_range != 0)
        }
        None => (2, true),
    };
    let hbd = bpc > 8;
    let maxv = ((1u32 << bpc) - 1) as f32;
    let read = |plane: usize, stride: isize, pw: usize, ph: usize| -> Vec<f32> {
        let Some(base) = pic.data[plane] else { return Vec::new() };
        let mut out = Vec::with_capacity(pw * ph);
        for y in 0..ph {
            let row = unsafe { (base.as_ptr() as *const u8).offset(y as isize * stride) };
            for x in 0..pw {
                let v = if hbd {
                    (unsafe { *(row as *const u16).add(x) }) as f32
                } else {
                    (unsafe { *row.add(x) }) as f32
                };
                out.push(v / maxv);
            }
        }
        out
    };
    let y = read(0, pic.stride[0], w, h);
    let mono = layout == DAV1D_PIXEL_LAYOUT_I400;
    let (mut u, mut v) = (Vec::new(), Vec::new());
    if !mono {
        let (sx, sy) = if layout == DAV1D_PIXEL_LAYOUT_I420 {
            (1, 1)
        } else if layout == DAV1D_PIXEL_LAYOUT_I422 {
            (1, 0)
        } else {
            (0, 0)
        };
        let (cw, ch) = ((w + sx) >> sx, (h + sy) >> sy);
        let cu = read(1, pic.stride[1], cw, ch);
        let cv = read(2, pic.stride[1], cw, ch);
        u = upsample(&cu, cw, ch, w, h, sx, sy);
        v = upsample(&cv, cw, ch, w, h, sx, sy);
    }
    Ok(Planes {
        w: w as u32,
        h: h as u32,
        mono,
        y,
        u,
        v,
        matrix,
        full_range: full_range || bpc == 0,
    })
}

/// Bilinear chroma upsampling (centre-sited, like libjpeg's "fancy" upsampling).
fn upsample(c: &[f32], cw: usize, ch: usize, w: usize, h: usize, sx: usize, sy: usize) -> Vec<f32> {
    if sx == 0 && sy == 0 {
        return c.to_vec();
    }
    let mut out = vec![0f32; w * h];
    let fx = 1.0 / (1 << sx) as f32;
    let fy = 1.0 / (1 << sy) as f32;
    for y in 0..h {
        let cy = ((y as f32 + 0.5) * fy - 0.5).max(0.0);
        let y0 = (cy as usize).min(ch - 1);
        let y1 = (y0 + 1).min(ch - 1);
        let ty = cy - y0 as f32;
        for x in 0..w {
            let cx = ((x as f32 + 0.5) * fx - 0.5).max(0.0);
            let x0 = (cx as usize).min(cw - 1);
            let x1 = (x0 + 1).min(cw - 1);
            let tx = cx - x0 as f32;
            let a = c[y0 * cw + x0] * (1.0 - tx) + c[y0 * cw + x1] * tx;
            let b = c[y1 * cw + x0] * (1.0 - tx) + c[y1 * cw + x1] * tx;
            out[y * w + x] = a * (1.0 - ty) + b * ty;
        }
    }
    out
}

fn to_rgb(p: &Planes, nclx: Option<(u16, bool)>) -> Pix {
    let n = p.w as usize * p.h as usize;
    let mut matrix = p.matrix;
    let mut full = p.full_range;
    if matrix == 2 {
        if let Some((m, f)) = nclx {
            matrix = m as u32;
            full = f;
        }
    }
    if p.mono {
        let mut out = Pix::new(p.w, p.h, 1);
        for i in 0..n {
            let y = if full { p.y[i] } else { (p.y[i] - 16.0 / 255.0) * 255.0 / 219.0 };
            out.data[i] = (y * 255.0).round().clamp(0.0, 255.0) as u8;
        }
        return out;
    }
    let (kr, kb) = if matrix == DAV1D_MC_BT709 {
        (0.2126, 0.0722)
    } else if matrix == DAV1D_MC_BT2020_NCL || matrix == DAV1D_MC_BT2020_CL {
        (0.2627, 0.0593)
    } else {
        (0.299, 0.114)
    };
    let kg = 1.0 - kr - kb;
    let mut out = Pix::new(p.w, p.h, 3);
    for i in 0..n {
        let (mut y, mut cb, mut cr) = (p.y[i], p.u[i], p.v[i]);
        if !full {
            y = (y - 16.0 / 255.0) * 255.0 / 219.0;
            cb = (cb - 128.0 / 255.0) * 255.0 / 224.0;
            cr = (cr - 128.0 / 255.0) * 255.0 / 224.0;
        } else {
            cb -= 0.5;
            cr -= 0.5;
        }
        let (r, g, b) = if matrix == DAV1D_MC_IDENTITY {
            // GBR: Y carries green, U blue and V red.
            let (cb, cr) = if full { (cb + 0.5, cr + 0.5) } else { (cb + 0.5, cr + 0.5) };
            (cr, y, cb)
        } else {
            let r = y + 2.0 * (1.0 - kr) * cr;
            let b = y + 2.0 * (1.0 - kb) * cb;
            let g = (y - kr * r - kb * b) / kg;
            (r, g, b)
        };
        out.data[i * 3] = (r * 255.0).round().clamp(0.0, 255.0) as u8;
        out.data[i * 3 + 1] = (g * 255.0).round().clamp(0.0, 255.0) as u8;
        out.data[i * 3 + 2] = (b * 255.0).round().clamp(0.0, 255.0) as u8;
    }
    out
}

fn decode_item(heif: &Heif, file: &[u8], id: u32, threads: usize, alpha: bool) -> Result<Pix, String> {
    if heif.is_grid(id) {
        let desc = heif.item_data(file, id).ok_or("grid descriptor missing")?;
        let (rows, cols, ow, oh) = parse_grid(&desc).ok_or("bad grid descriptor")?;
        let tiles = heif.referenced_by(b"dimg", id);
        if tiles.len() != (rows * cols) as usize {
            return Err(format!("grid expects {} tiles, found {}", rows * cols, tiles.len()));
        }
        let mut canvas: Option<Pix> = None;
        let (mut tw, mut th) = (0u32, 0u32);
        for (i, &t) in tiles.iter().enumerate() {
            let tile = decode_item(heif, file, t, threads, alpha)?;
            let c = canvas.get_or_insert_with(|| {
                tw = tile.w;
                th = tile.h;
                Pix::new(ow, oh, tile.ch)
            });
            let (r, col) = (i as u32 / cols, i as u32 % cols);
            let (x0, y0) = (col * tw, r * th);
            let ch = c.ch as usize;
            for y in 0..tile.h.min(oh.saturating_sub(y0)) {
                let n = tile.w.min(ow.saturating_sub(x0)) as usize * ch;
                let s = (y * tile.w) as usize * ch;
                let d = ((y0 + y) * ow + x0) as usize * ch;
                c.data[d..d + n].copy_from_slice(&tile.data[s..s + n]);
            }
        }
        return canvas.ok_or_else(|| "empty grid".into());
    }
    if heif.kind(id).map(|k| &k != b"av01").unwrap_or(true) {
        return Err("not an AV1 image item".into());
    }
    let obu = heif.item_data(file, id).ok_or("image data missing")?;
    let planes = decode_av1(&obu, threads)?;
    if alpha {
        // Alpha planes are monochrome; take luma as-is, honouring the range.
        let mut out = Pix::new(planes.w, planes.h, 1);
        for (i, &y) in planes.y.iter().enumerate() {
            let y = if planes.full_range { y } else { (y - 16.0 / 255.0) * 255.0 / 219.0 };
            out.data[i] = (y * 255.0).round().clamp(0.0, 255.0) as u8;
        }
        return Ok(out);
    }
    Ok(to_rgb(&planes, heif.nclx(id)))
}

/// Decode the primary image (with alpha) of an AVIF file. Rotation is NOT applied here.
pub fn decode(file: &[u8], threads: usize) -> Result<(Heif, Pix), String> {
    let heif = super::heif::parse(file).ok_or("not a valid AVIF container")?;
    let mut pix = decode_item(&heif, file, heif.primary, threads, false)?;
    if let Some(aid) = heif.alpha_item() {
        if let Ok(a) = decode_item(&heif, file, heif.alpha_item().unwrap_or(aid), threads, true) {
            if a.w == pix.w && a.h == pix.h {
                let mut out = Pix::new(pix.w, pix.h, if pix.ch == 1 { 2 } else { 4 });
                let c = pix.ch as usize;
                let oc = out.ch as usize;
                for i in 0..pix.pixels() {
                    out.data[i * oc..i * oc + c].copy_from_slice(&pix.data[i * c..i * c + c]);
                    out.data[i * oc + oc - 1] = a.data[i];
                }
                pix = out;
            }
        }
    }
    Ok((heif, pix))
}
