//! Encoders: WebP (libwebp), AVIF (rav1e), JPEG, PNG (oxipng), JPEG XL (cjxl) and GIF.
//! Every encoder writes the metadata it can carry.

use std::path::Path;

use super::meta::Meta;
use super::pix::Pix;

pub type EncResult = Result<Vec<u8>, String>;

// ---------------------------------------------------------------- WebP ----

pub struct WebpOpts {
    pub lossless: bool,
    pub quality: f32,
    pub method: i32,
}

pub fn webp(pix: &Pix, o: &WebpOpts, meta: &Meta) -> EncResult {
    let pix = pix.to_rgb_family();
    let layout = if pix.ch == 4 {
        webp::PixelLayout::Rgba
    } else {
        webp::PixelLayout::Rgb
    };
    let mut cfg = webp::WebPConfig::new().map_err(|_| "WebP config failed")?;
    cfg.lossless = o.lossless as i32;
    cfg.quality = o.quality;
    cfg.method = o.method;
    cfg.alpha_quality = 100;
    cfg.exact = 0;
    cfg.thread_level = 1;
    if !o.lossless {
        cfg.alpha_compression = 1;
    }
    let enc = webp::Encoder::new(&pix.data, layout, pix.w, pix.h);
    let mem = enc.encode_advanced(&cfg).map_err(|e| format!("WebP encode failed: {e:?}"))?;
    Ok(webp_with_meta(&mem, pix.w, pix.h, meta))
}

struct Chunk<'a> {
    id: [u8; 4],
    data: &'a [u8],
}

fn riff_chunks(d: &[u8]) -> Vec<Chunk<'_>> {
    let mut out = Vec::new();
    let mut p = 12;
    while p + 8 <= d.len() {
        let id = [d[p], d[p + 1], d[p + 2], d[p + 3]];
        let len = u32::from_le_bytes([d[p + 4], d[p + 5], d[p + 6], d[p + 7]]) as usize;
        let end = (p + 8 + len).min(d.len());
        out.push(Chunk { id, data: &d[p + 8..end] });
        p = p + 8 + len + (len & 1);
    }
    out
}

fn push_chunk(out: &mut Vec<u8>, id: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(id);
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(data);
    if data.len() & 1 == 1 {
        out.push(0);
    }
}

/// Rebuild a WebP file with an extended header carrying ICC, EXIF and XMP.
pub fn webp_with_meta(encoded: &[u8], w: u32, h: u32, meta: &Meta) -> Vec<u8> {
    if !meta.any() {
        return encoded.to_vec();
    }
    let chunks = riff_chunks(encoded);
    let mut flags = 0u8;
    let (mut cw, mut ch) = (w, h);
    for c in &chunks {
        match &c.id {
            b"VP8X" if c.data.len() >= 10 => {
                flags |= c.data[0] & 0x12; // keep alpha + animation
                cw = 1 + (c.data[4] as u32 | (c.data[5] as u32) << 8 | (c.data[6] as u32) << 16);
                ch = 1 + (c.data[7] as u32 | (c.data[8] as u32) << 8 | (c.data[9] as u32) << 16);
            }
            b"ALPH" => flags |= 0x10,
            b"VP8L" if c.data.len() >= 5 => {
                let bits = u32::from_le_bytes([c.data[1], c.data[2], c.data[3], c.data[4]]);
                if (bits >> 28) & 1 == 1 {
                    flags |= 0x10;
                }
            }
            _ => {}
        }
    }
    if meta.icc.is_some() {
        flags |= 0x20;
    }
    if meta.exif.is_some() {
        flags |= 0x08;
    }
    if meta.xmp.is_some() {
        flags |= 0x04;
    }
    let mut body = Vec::with_capacity(encoded.len() + 1024);
    let mut vp8x = vec![flags, 0, 0, 0];
    vp8x.extend_from_slice(&(cw - 1).to_le_bytes()[..3]);
    vp8x.extend_from_slice(&(ch - 1).to_le_bytes()[..3]);
    push_chunk(&mut body, b"VP8X", &vp8x);
    if let Some(icc) = &meta.icc {
        push_chunk(&mut body, b"ICCP", icc);
    }
    for c in &chunks {
        if !matches!(&c.id, b"VP8X" | b"ICCP" | b"EXIF" | b"XMP ") {
            push_chunk(&mut body, &c.id, c.data);
        }
    }
    if let Some(exif) = &meta.exif {
        push_chunk(&mut body, b"EXIF", exif);
    }
    if let Some(xmp) = &meta.xmp {
        push_chunk(&mut body, b"XMP ", xmp);
    }
    let mut out = Vec::with_capacity(body.len() + 12);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&((body.len() + 4) as u32).to_le_bytes());
    out.extend_from_slice(b"WEBP");
    out.extend_from_slice(&body);
    out
}

/// Animated WebP from full-canvas RGBA frames.
pub fn webp_anim(frames: &[(&[u8], u32)], w: u32, h: u32, quality: f32, loop_count: u32, meta: &Meta) -> EncResult {
    use libwebp_sys::*;
    unsafe {
        let mut opts = std::mem::MaybeUninit::<WebPAnimEncoderOptions>::uninit();
        let abi = WebPGetMuxABIVersion();
        if WebPAnimEncoderOptionsInitInternal(opts.as_mut_ptr(), abi) == 0 {
            return Err("WebP animation options failed".into());
        }
        let mut opts = opts.assume_init();
        opts.allow_mixed = 1;
        opts.anim_params.loop_count = loop_count as i32;
        let enc = WebPAnimEncoderNewInternal(w as i32, h as i32, &opts, abi);
        if enc.is_null() {
            return Err("WebP animation encoder failed to start".into());
        }
        let mut cfg = std::mem::MaybeUninit::<WebPConfig>::uninit();
        WebPConfigInitInternal(
            cfg.as_mut_ptr(),
            WebPPreset::WEBP_PRESET_DEFAULT,
            quality,
            WEBP_ENCODER_ABI_VERSION as i32,
        );
        let mut cfg = cfg.assume_init();
        cfg.quality = quality;
        cfg.method = 4;
        cfg.alpha_quality = 100;
        let mut t = 0i32;
        let result = (|| {
            for (data, delay) in frames {
                let mut pic = std::mem::MaybeUninit::<WebPPicture>::uninit();
                if WebPPictureInitInternal(pic.as_mut_ptr(), WEBP_ENCODER_ABI_VERSION as i32) == 0 {
                    return Err("WebP picture init failed".to_string());
                }
                let mut pic = pic.assume_init();
                pic.use_argb = 1;
                pic.width = w as i32;
                pic.height = h as i32;
                if WebPPictureImportRGBA(&mut pic, data.as_ptr(), (w * 4) as i32) == 0 {
                    WebPPictureFree(&mut pic);
                    return Err("WebP frame import failed".into());
                }
                let ok = WebPAnimEncoderAdd(enc, &mut pic, t, &cfg);
                WebPPictureFree(&mut pic);
                if ok == 0 {
                    return Err("WebP frame encode failed".into());
                }
                t += *delay as i32;
            }
            WebPAnimEncoderAdd(enc, std::ptr::null_mut(), t, std::ptr::null());
            let mut out: WebPData = std::mem::zeroed();
            WebPDataInit(&mut out);
            if WebPAnimEncoderAssemble(enc, &mut out) == 0 {
                return Err("WebP animation assembly failed".into());
            }
            let bytes = std::slice::from_raw_parts(out.bytes, out.size).to_vec();
            WebPDataClear(&mut out);
            Ok(bytes)
        })();
        WebPAnimEncoderDelete(enc);
        result.map(|b| webp_with_meta(&b, w, h, meta))
    }
}

// ---------------------------------------------------------------- JPEG ----

pub fn jpeg(pix: &Pix, quality: u8, meta: &Meta) -> EncResult {
    use mozjpeg::{ColorSpace, Compress, Marker, qtable};
    let (pix, cs) = match pix.ch {
        1 => (pix.clone(), ColorSpace::JCS_GRAYSCALE),
        2 => (pix.to_channels(1), ColorSpace::JCS_GRAYSCALE),
        4 => (pix.to_channels(3), ColorSpace::JCS_RGB),
        _ => (pix.clone(), ColorSpace::JCS_RGB),
    };
    if pix.w > 65535 || pix.h > 65535 {
        return Err("image too large for JPEG".into());
    }
    const XMP_NS: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
    let exif = meta.exif.as_ref().map(|e| [b"Exif\0\0".as_slice(), e].concat());
    let xmp = meta.xmp.as_ref().map(|x| [XMP_NS, x].concat());
    if exif.as_ref().map(|e| e.len() > 65533).unwrap_or(false) {
        return Err("EXIF block too large for a JPEG segment".into());
    }
    if xmp.as_ref().map(|x| x.len() > 65533).unwrap_or(false) {
        return Err("XMP block too large for a JPEG segment".into());
    }
    let q = quality.clamp(1, 100) as f32;
    // libjpeg reports errors by unwinding; keep that inside this function.
    std::panic::catch_unwind(|| -> EncResult {
        let mut c = Compress::new(cs);
        c.set_size(pix.w as usize, pix.h as usize);
        c.set_quality(q);
        // Standard (Annex K) tables scaled like libjpeg, so a quality number means what it
        // always meant; mozjpeg's trellis quantisation and scan optimisation do the rest.
        c.set_luma_qtable(&qtable::AnnexK_Luma.scaled(q, q));
        if cs == ColorSpace::JCS_RGB {
            c.set_chroma_qtable(&qtable::AnnexK_Chroma.scaled(q, q));
            let s = if quality >= 90 { (1, 1) } else { (2, 2) };
            c.set_chroma_sampling_pixel_sizes(s, s);
        }
        // Trellis on, scan search off: measured 7% smaller than libjpeg-turbo and 20% faster
        // than it; the scan search would add another 2% for 40% more time.
        c.set_progressive_mode();
        c.set_optimize_scans(false);
        c.set_optimize_coding(true);
        let mut started = c
            .start_compress(Vec::with_capacity(pix.data.len() / 6))
            .map_err(|e| e.to_string())?;
        if let Some(e) = &exif {
            started.write_marker(Marker::APP(1), e);
        }
        if let Some(x) = &xmp {
            started.write_marker(Marker::APP(1), x);
        }
        if let Some(icc) = &meta.icc {
            started.write_icc_profile(icc);
        }
        started.write_scanlines(&pix.data).map_err(|e| e.to_string())?;
        started.finish().map_err(|e| e.to_string())
    })
    .unwrap_or_else(|_| Err("JPEG encoder error".into()))
}

// ----------------------------------------------------------------- PNG ----

fn png_meta_chunks(raw: &mut oxipng::RawImage, meta: &Meta) {
    if let Some(icc) = &meta.icc {
        raw.add_icc_profile(icc);
    }
    if let Some(exif) = &meta.exif {
        raw.add_png_chunk(*b"eXIf", exif.clone());
    }
    if let Some(xmp) = &meta.xmp {
        let mut itxt = b"XML:com.adobe.xmp\0\0\0\0\0".to_vec();
        itxt.extend_from_slice(xmp);
        raw.add_png_chunk(*b"iTXt", itxt);
    }
}

/// Lossless, optimised PNG (colour type and palette reduction included).
pub fn png(pix: &Pix, meta: &Meta, level: u8) -> EncResult {
    use oxipng::{BitDepth, ColorType, RawImage};
    let ct = match pix.ch {
        1 => ColorType::Grayscale { transparent_shade: None },
        2 => ColorType::GrayscaleAlpha,
        3 => ColorType::RGB { transparent_color: None },
        _ => ColorType::RGBA,
    };
    let mut raw = RawImage::new(pix.w, pix.h, ct, BitDepth::Eight, pix.data.clone()).map_err(|e| e.to_string())?;
    png_meta_chunks(&mut raw, meta);
    let mut opts = oxipng::Options::from_preset(level);
    opts.strip = oxipng::StripChunks::None;
    raw.create_optimized_png(&opts).map_err(|e| e.to_string())
}

// ---------------------------------------------------------------- AVIF ----

pub fn avif(pix: &Pix, quality: f32, speed: u8, threads: usize, meta: &Meta) -> EncResult {
    let pix = pix.to_rgb_family();
    let mut enc = ravif::Encoder::new()
        .with_quality(quality)
        .with_alpha_quality((quality + 15.0).min(94.0)) // 100 would mean a lossless (large) alpha plane
        .with_speed(speed)
        .with_num_threads(Some(threads.max(1)));
    if let Some(exif) = &meta.exif {
        enc = enc.with_exif(exif.clone());
    }
    let res = if pix.ch == 4 {
        let px: &[ravif::RGBA8] = cast_slice(&pix.data);
        enc.encode_rgba(ravif::Img::new(px, pix.w as usize, pix.h as usize))
    } else {
        let px: &[rgb::RGB8] = cast_slice(&pix.data);
        enc.encode_rgb(ravif::Img::new(px, pix.w as usize, pix.h as usize))
    };
    res.map(|r| r.avif_file).map_err(|e| format!("AVIF encode failed: {e}"))
}

fn cast_slice<T>(v: &[u8]) -> &[T] {
    let n = v.len() / std::mem::size_of::<T>();
    // SAFETY: RGB8 / RGBA8 are #[repr(C)] structs of u8 with alignment 1.
    unsafe { std::slice::from_raw_parts(v.as_ptr() as *const T, n) }
}

// ------------------------------------------------------------- JPEG XL ----

/// Encode with libjxl's reference encoder. `quality` None = lossless.
pub fn jxl(pix: &Pix, quality: Option<u32>, threads: usize, meta: &Meta, cjxl: &Path, tmp_dir: &Path) -> EncResult {
    // Raw PAM in (no PNG compression round trip); metadata boxes are added afterwards.
    let (tupl, depth) = match pix.ch {
        1 => ("GRAYSCALE", 1),
        2 => ("GRAYSCALE_ALPHA", 2),
        3 => ("RGB", 3),
        _ => ("RGB_ALPHA", 4),
    };
    let mut pam = format!(
        "P7\nWIDTH {}\nHEIGHT {}\nDEPTH {depth}\nMAXVAL 255\nTUPLTYPE {tupl}\nENDHDR\n",
        pix.w, pix.h
    )
    .into_bytes();
    pam.extend_from_slice(&pix.data);
    let id = crate::util::random_hex();
    let src = tmp_dir.join(format!("~prism_{id}.tmp.pam"));
    let dst = tmp_dir.join(format!("~prism_{id}.tmp.jxl"));
    std::fs::write(&src, &pam).map_err(|e| format!("temp file: {e}"))?;
    drop(pam);
    let mut cmd = crate::util::command(cjxl);
    cmd.arg(&src)
        .arg(&dst)
        .arg("--quiet")
        .arg("-e")
        .arg("7")
        .arg(format!("--num_threads={}", threads.max(1)));
    match quality {
        Some(q) => cmd.arg("-q").arg(q.to_string()),
        None => cmd.arg("-d").arg("0"),
    };
    cmd.arg("--lossless_jpeg=0");
    let out = crate::util::run_capture(&mut cmd, std::time::Duration::from_secs(900));
    crate::util::remove_quietly(&src);
    let result = match out {
        Some(o) if o.status.success() => std::fs::read(&dst).map_err(|e| e.to_string()),
        Some(o) => Err(format!(
            "cjxl failed: {}",
            String::from_utf8_lossy(&o.stderr)
                .lines()
                .rfind(|l| !l.trim().is_empty())
                .unwrap_or("unknown error")
        )),
        None => Err("cjxl could not run or timed out".into()),
    };
    crate::util::remove_quietly(&dst);
    result.map(|cs| jxl_with_meta(cs, meta))
}

fn push_box(out: &mut Vec<u8>, kind: &[u8; 4], body: &[u8]) {
    out.extend_from_slice(&((body.len() + 8) as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(body);
}

/// Put EXIF / XMP into the JPEG XL container as plain (uncompressed) boxes, which far
/// more viewers read than Brotli-compressed ones.
fn jxl_with_meta(data: Vec<u8>, meta: &Meta) -> Vec<u8> {
    if meta.exif.is_none() && meta.xmp.is_none() {
        return data;
    }
    let mut meta_boxes = Vec::new();
    if let Some(e) = &meta.exif {
        let mut body = vec![0, 0, 0, 0]; // offset to the TIFF header
        body.extend_from_slice(e);
        push_box(&mut meta_boxes, b"Exif", &body);
    }
    if let Some(x) = &meta.xmp {
        push_box(&mut meta_boxes, b"xml ", x);
    }
    let mut out = Vec::with_capacity(data.len() + meta_boxes.len() + 64);
    if data.starts_with(&[0xFF, 0x0A]) {
        // Bare codestream: wrap it.
        out.extend_from_slice(b"\0\0\0\x0cJXL \r\n\x87\n");
        push_box(&mut out, b"ftyp", b"jxl \0\0\0\0jxl ");
        out.extend_from_slice(&meta_boxes);
        push_box(&mut out, b"jxlc", &data);
        return out;
    }
    // Already a container: insert before the first codestream box.
    let boxes = super::heif::top_boxes(&data);
    let mut inserted = false;
    let mut p = 0usize;
    for (kind, body) in boxes {
        let start = body.as_ptr() as usize - data.as_ptr() as usize;
        let header = start - p;
        if !inserted && (&kind == b"jxlc" || &kind == b"jxlp") {
            out.extend_from_slice(&meta_boxes);
            inserted = true;
        }
        if &kind != b"Exif" && &kind != b"xml " {
            out.extend_from_slice(&data[p..start + body.len()]);
        }
        let _ = header;
        p = start + body.len();
    }
    out
}

// ----------------------------------------------------------------- GIF ----

/// Re-encode a GIF frame by frame with its own palettes (no quantisation, nothing lost).
pub fn gif_passthrough(data: &[u8]) -> EncResult {
    let mut opts = gif::DecodeOptions::new();
    opts.set_color_output(gif::ColorOutput::Indexed);
    let mut dec = opts.read_info(std::io::Cursor::new(data)).map_err(|e| e.to_string())?;
    let global = dec.global_palette().map(<[u8]>::to_vec).unwrap_or_default();
    let (w, h) = (dec.width(), dec.height());
    let repeat = dec.repeat();
    let mut out = Vec::with_capacity(data.len());
    {
        let mut enc = gif::Encoder::new(&mut out, w, h, &global).map_err(|e| e.to_string())?;
        enc.set_repeat(repeat).map_err(|e| e.to_string())?;
        while let Some(frame) = dec.read_next_frame().map_err(|e| e.to_string())? {
            enc.write_frame(frame).map_err(|e| e.to_string())?;
        }
    }
    Ok(out)
}
