//! Decode any supported input into 8-bit pixels plus metadata.

use std::io::Cursor;
use std::path::Path;

use image::{AnimationDecoder, DynamicImage, ImageDecoder, ImageFormat};

use super::color;
use super::meta::{Meta, exif_orientation, normalize_exif};
use super::pix::Pix;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SrcFormat {
    Jpeg,
    Png,
    Gif,
    Webp,
    Bmp,
    Tiff,
    Avif,
    Heif,
    Jxl,
}

impl SrcFormat {
    pub fn name(self) -> &'static str {
        match self {
            SrcFormat::Jpeg => "JPEG",
            SrcFormat::Png => "PNG",
            SrcFormat::Gif => "GIF",
            SrcFormat::Webp => "WEBP",
            SrcFormat::Bmp => "BMP",
            SrcFormat::Tiff => "TIFF",
            SrcFormat::Avif => "AVIF",
            SrcFormat::Heif => "HEIF",
            SrcFormat::Jxl => "JXL",
        }
    }

    pub fn is_lossless_source(self) -> bool {
        matches!(self, SrcFormat::Png | SrcFormat::Gif | SrcFormat::Bmp | SrcFormat::Tiff)
    }
}

pub fn sniff(data: &[u8]) -> Option<SrcFormat> {
    if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some(SrcFormat::Jpeg);
    }
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some(SrcFormat::Png);
    }
    if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        return Some(SrcFormat::Gif);
    }
    if data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        return Some(SrcFormat::Webp);
    }
    if data.starts_with(b"BM") {
        return Some(SrcFormat::Bmp);
    }
    if data.starts_with(b"II*\0") || data.starts_with(b"MM\0*") || data.starts_with(b"II+\0") || data.starts_with(b"MM\0+") {
        return Some(SrcFormat::Tiff);
    }
    if data.starts_with(&[0xFF, 0x0A]) || data.starts_with(b"\0\0\0\x0CJXL \r\n\x87\n") {
        return Some(SrcFormat::Jxl);
    }
    if data.len() >= 12 && &data[4..8] == b"ftyp" {
        let brands: Vec<&[u8]> = data[8..data.len().min(64)].chunks(4).collect();
        let size = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
        let brands = &brands[..brands.len().min(size.saturating_sub(8) / 4)];
        if brands.iter().any(|b| *b == b"avif" || *b == b"avis") {
            return Some(SrcFormat::Avif);
        }
        if brands
            .iter()
            .any(|b| matches!(*b, b"heic" | b"heix" | b"heim" | b"heis" | b"mif1" | b"msf1" | b"hevc" | b"hevx"))
        {
            return Some(SrcFormat::Heif);
        }
    }
    None
}

pub struct Still {
    pub pix: Pix,
    pub meta: Meta,
    /// EXIF orientation still to apply to the pixels (1 = none).
    pub orientation: u8,
    /// True when metadata orientation must be reset even if `orientation` is 1
    /// (the container's own rotation was applied while decoding).
    pub reset_orientation: bool,
    pub multipage: bool,
}

pub struct Frame {
    pub pix: Pix,
    pub delay_ms: u32,
}

pub struct Anim {
    pub frames: Vec<Frame>,
    pub w: u32,
    pub h: u32,
    pub loop_count: u32,
    pub meta: Meta,
}

pub enum Decoded {
    Still(Still),
    Anim(Anim),
}

pub struct Input<'a> {
    pub data: &'a [u8],
    pub path: &'a Path,
    pub ffmpeg: Option<&'a Path>,
    pub threads: usize,
    /// Refuse animations larger than this many pixels (w*h*frames) before decoding them.
    pub anim_pixel_limit: u64,
}

pub fn decode(inp: &Input, format: SrcFormat) -> Result<Decoded, String> {
    match format {
        SrcFormat::Avif => decode_avif(inp),
        SrcFormat::Heif => decode_heif(inp),
        SrcFormat::Jxl => decode_jxl(inp),
        SrcFormat::Gif => decode_animatable(inp, ImageFormat::Gif),
        SrcFormat::Webp => decode_animatable(inp, ImageFormat::WebP),
        SrcFormat::Png => decode_animatable(inp, ImageFormat::Png),
        SrcFormat::Jpeg => decode_jpeg(inp),
        SrcFormat::Bmp => decode_generic(inp, ImageFormat::Bmp, false),
        SrcFormat::Tiff => decode_generic(inp, ImageFormat::Tiff, true),
    }
}

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn reader<'a>(inp: &Input<'a>, fmt: ImageFormat) -> image::ImageReader<Cursor<&'a [u8]>> {
    let mut r = image::ImageReader::with_format(Cursor::new(inp.data), fmt);
    r.no_limits();
    r
}

/// 8-bit L / LA / RGB / RGBA from whatever the decoder produced.
pub fn dynamic_to_pix(img: DynamicImage) -> Pix {
    let (w, h) = (img.width(), img.height());
    match img {
        DynamicImage::ImageLuma8(b) => Pix {
            w,
            h,
            ch: 1,
            data: b.into_raw(),
        },
        DynamicImage::ImageLumaA8(b) => Pix {
            w,
            h,
            ch: 2,
            data: b.into_raw(),
        },
        DynamicImage::ImageRgb8(b) => Pix {
            w,
            h,
            ch: 3,
            data: b.into_raw(),
        },
        DynamicImage::ImageRgba8(b) => Pix {
            w,
            h,
            ch: 4,
            data: b.into_raw(),
        },
        DynamicImage::ImageLuma16(b) => {
            // Data that never exceeds 255 is 8-bit stored in 16 (Pillow treats it so).
            let raw = b.into_raw();
            let hi = raw.iter().copied().max().unwrap_or(0);
            let data = raw
                .iter()
                .map(|&v| if hi > 255 { ((v as u32 + 128) / 257) as u8 } else { v as u8 })
                .collect();
            Pix { w, h, ch: 1, data }
        }
        DynamicImage::ImageLumaA16(_) => Pix {
            w,
            h,
            ch: 2,
            data: img_to(&img, 2),
        },
        DynamicImage::ImageRgb16(_) | DynamicImage::ImageRgb32F(_) => Pix {
            w,
            h,
            ch: 3,
            data: img_to(&img, 3),
        },
        _ => Pix {
            w,
            h,
            ch: 4,
            data: img_to(&img, 4),
        },
    }
}

fn img_to(img: &DynamicImage, ch: u8) -> Vec<u8> {
    match ch {
        2 => img.to_luma_alpha8().into_raw(),
        3 => img.to_rgb8().into_raw(),
        _ => img.to_rgba8().into_raw(),
    }
}

fn read_meta(dec: &mut impl ImageDecoder) -> (Meta, u8) {
    let icc = dec.icc_profile().ok().flatten().filter(|v| !v.is_empty());
    let exif = normalize_exif(dec.exif_metadata().ok().flatten());
    let xmp = dec.xmp_metadata().ok().flatten().filter(|v| !v.is_empty());
    let orientation = exif_orientation(exif.as_deref());
    (Meta { exif, xmp, icc }, orientation)
}

fn decode_generic(inp: &Input, fmt: ImageFormat, check_pages: bool) -> Result<Decoded, String> {
    let mut multipage = false;
    if check_pages {
        if let Ok(mut d) = tiff::decoder::Decoder::new(Cursor::new(inp.data)) {
            multipage = d.more_images() && d.next_image().is_ok();
        }
    }
    let mut dec = reader(inp, fmt).into_decoder().map_err(err)?;
    let (mut meta, mut orientation) = read_meta(&mut dec);
    if fmt == ImageFormat::Tiff {
        // TIFF keeps orientation in its own tag; the decoder reports it.
        if let Ok(o) = dec.orientation() {
            orientation = orientation_to_exif(o);
        }
        meta.exif = None; // the "EXIF" of a TIFF is its own structure, not portable
    }
    let img = DynamicImage::from_decoder(dec).map_err(err)?;
    Ok(Decoded::Still(Still {
        pix: dynamic_to_pix(img),
        meta,
        orientation,
        reset_orientation: false,
        multipage,
    }))
}

fn orientation_to_exif(o: image::metadata::Orientation) -> u8 {
    use image::metadata::Orientation::*;
    match o {
        NoTransforms => 1,
        FlipHorizontal => 2,
        Rotate180 => 3,
        FlipVertical => 4,
        Rotate90FlipH => 5,
        Rotate90 => 6,
        Rotate270FlipH => 7,
        Rotate270 => 8,
    }
}

/// A truncated JPEG must fail loudly, never be "compressed" with grey padding.
/// Entropy-coded data never contains FF D9, so the main image is complete only
/// if an end-of-image marker follows its last start-of-scan.
fn jpeg_complete(d: &[u8]) -> bool {
    let Some(sos) = d.windows(2).rposition(|w| w == [0xFF, 0xDA]) else {
        return false;
    };
    d[sos..].windows(2).any(|w| w == [0xFF, 0xD9])
}

fn decode_jpeg(inp: &Input) -> Result<Decoded, String> {
    if !jpeg_complete(inp.data) {
        return Err("file is truncated (no end-of-image marker)".into());
    }
    let mut dec = reader(inp, ImageFormat::Jpeg).into_decoder().map_err(err)?;
    let (meta, orientation) = read_meta(&mut dec);
    // CMYK JPEGs: convert through their own profile instead of the naive formula.
    if let Some(icc) = meta.icc.as_deref() {
        if color::icc_space(icc) == Some(*b"CMYK") {
            if let Some(pix) = decode_cmyk_jpeg(inp.data, icc) {
                let meta = Meta { icc: None, ..meta };
                return Ok(Decoded::Still(Still {
                    pix,
                    meta,
                    orientation,
                    reset_orientation: false,
                    multipage: false,
                }));
            }
        }
    }
    let img = DynamicImage::from_decoder(dec).map_err(err)?;
    Ok(Decoded::Still(Still {
        pix: dynamic_to_pix(img),
        meta,
        orientation,
        reset_orientation: false,
        multipage: false,
    }))
}

fn decode_cmyk_jpeg(data: &[u8], icc: &[u8]) -> Option<Pix> {
    use zune_jpeg::zune_core::{bytestream::ZCursor, colorspace::ColorSpace, options::DecoderOptions};
    let opts = DecoderOptions::default()
        .jpeg_set_out_colorspace(ColorSpace::CMYK)
        .set_max_width(1 << 16)
        .set_max_height(1 << 16);
    let mut d = zune_jpeg::JpegDecoder::new_with_options(ZCursor::new(data), opts);
    let raw = d.decode().ok()?;
    let info = d.info()?;
    if raw.len() != info.width as usize * info.height as usize * 4 {
        return None;
    }
    // Adobe stores CMYK inverted; zune hands back the stored values.
    let adobe = data.windows(5).take(4096).any(|w| w == b"Adobe");
    let raw: Vec<u8> = if adobe { raw.iter().map(|v| 255 - v).collect() } else { raw };
    color::cmyk_to_srgb(&raw, info.width as u32, info.height as u32, icc)
}

fn decode_animatable(inp: &Input, fmt: ImageFormat) -> Result<Decoded, String> {
    let cur = || Cursor::new(inp.data);
    let animated = match fmt {
        ImageFormat::Gif => {
            let mut d = gif::DecodeOptions::new();
            d.set_color_output(gif::ColorOutput::Indexed);
            match d.read_info(cur()) {
                Ok(mut r) => {
                    let mut n = 0;
                    while let Ok(Some(_)) = r.next_frame_info() {
                        n += 1;
                        if n > 1 {
                            break;
                        }
                    }
                    n > 1
                }
                Err(e) => return Err(err(e)),
            }
        }
        ImageFormat::WebP => image::codecs::webp::WebPDecoder::new(cur())
            .map(|d| d.has_animation())
            .unwrap_or(false),
        ImageFormat::Png => image::codecs::png::PngDecoder::new(cur())
            .and_then(|d| d.is_apng())
            .unwrap_or(false),
        _ => false,
    };
    if !animated {
        return decode_generic(inp, fmt, false);
    }

    // Metadata of animations (WebP keeps EXIF/XMP/ICC).
    let meta = if fmt == ImageFormat::WebP {
        image::codecs::webp::WebPDecoder::new(cur())
            .map(|mut d| read_meta(&mut d).0)
            .unwrap_or_default()
    } else {
        Meta::default()
    };
    let (w, h, loop_count) = match fmt {
        ImageFormat::Gif => {
            let mut d = gif::DecodeOptions::new();
            d.set_color_output(gif::ColorOutput::Indexed);
            let r = d.read_info(cur()).map_err(err)?;
            let lc = match r.repeat() {
                gif::Repeat::Infinite => 0,
                gif::Repeat::Finite(n) => n as u32,
            };
            (r.width() as u32, r.height() as u32, lc)
        }
        ImageFormat::WebP => {
            let d = image::codecs::webp::WebPDecoder::new(cur()).map_err(err)?;
            let (w, h) = d.dimensions();
            (w, h, 0)
        }
        _ => {
            let d = image::codecs::png::PngDecoder::new(cur()).map_err(err)?;
            let (w, h) = d.dimensions();
            (w, h, 0)
        }
    };
    let frames_iter: image::Frames = match fmt {
        ImageFormat::Gif => image::codecs::gif::GifDecoder::new(cur()).map_err(err)?.into_frames(),
        ImageFormat::WebP => image::codecs::webp::WebPDecoder::new(cur()).map_err(err)?.into_frames(),
        _ => image::codecs::png::PngDecoder::new(cur())
            .map_err(err)?
            .apng()
            .map_err(err)?
            .into_frames(),
    };
    let mut frames = Vec::new();
    for f in frames_iter {
        let f = f.map_err(err)?;
        let (num, den) = f.delay().numer_denom_ms();
        let delay = if den == 0 { 100 } else { (num as f64 / den as f64).round() as u32 };
        let buf = f.into_buffer();
        let (fw, fh) = buf.dimensions();
        frames.push(Frame {
            pix: Pix {
                w: fw,
                h: fh,
                ch: 4,
                data: buf.into_raw(),
            },
            delay_ms: if delay == 0 { 100 } else { delay },
        });
        if w as u64 * h as u64 * frames.len() as u64 > inp.anim_pixel_limit {
            return Err(format!("too_large:{}", frames.len()));
        }
    }
    Ok(Decoded::Anim(Anim {
        frames,
        w,
        h,
        loop_count,
        meta,
    }))
}

fn decode_avif(inp: &Input) -> Result<Decoded, String> {
    match super::avif::decode(inp.data, inp.threads) {
        Ok((heif, pix)) => {
            let (rot, mir) = heif.transform();
            let pix = apply_heif_transform(pix, rot, mir);
            let meta = Meta {
                exif: normalize_exif(heif.exif(inp.data)),
                xmp: heif.xmp(inp.data),
                icc: heif.icc(),
            };
            Ok(Decoded::Still(Still {
                pix,
                meta,
                orientation: 1,
                reset_orientation: rot != 0 || mir.is_some(),
                multipage: false,
            }))
        }
        Err(e) => {
            // Animated AVIF sequences and exotic layouts: let FFmpeg try.
            if inp.ffmpeg.is_some() {
                decode_heif(inp).map_err(|e2| format!("{e}; {e2}"))
            } else {
                Err(e)
            }
        }
    }
}

/// HEIF transforms: irot is anticlockwise in 90° steps, imir axis 0 = vertical axis (left-right flip).
fn apply_heif_transform(pix: Pix, rot: u8, mir: Option<u8>) -> Pix {
    let pix = match rot {
        1 => pix.rotate270cw(),
        2 => pix.rotate180(),
        3 => pix.rotate90cw(),
        _ => pix,
    };
    match mir {
        Some(0) => pix.flip_h(),
        Some(_) => pix.flip_v(),
        None => pix,
    }
}

/// HEIC (and AVIF that rav1d can't take) through FFmpeg; rotation comes from our own container parse.
fn decode_heif(inp: &Input) -> Result<Decoded, String> {
    let ffmpeg = inp.ffmpeg.ok_or("HEIC needs FFmpeg, which was not found")?;
    let heif = super::heif::parse(inp.data);
    let out = crate::util::run_capture(
        crate::util::command(ffmpeg)
            .args(["-hide_banner", "-v", "error", "-noautorotate", "-i"])
            .arg(inp.path)
            .args(["-frames:v", "1", "-f", "image2pipe", "-c:v", "pam", "-pix_fmt", "rgba", "-"]),
        std::time::Duration::from_secs(120),
    )
    .ok_or("FFmpeg timed out decoding the image")?;
    if !out.status.success() || out.stdout.is_empty() {
        let msg = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "FFmpeg could not decode it: {}",
            msg.lines().last().unwrap_or("unknown error")
        ));
    }
    let pix = parse_pam(&out.stdout).ok_or("FFmpeg returned an unreadable frame")?;
    let (rot, mir, meta) = match &heif {
        Some(h) => {
            let (r, m) = h.transform();
            (
                r,
                m,
                Meta {
                    exif: normalize_exif(h.exif(inp.data)),
                    xmp: h.xmp(inp.data),
                    icc: h.icc(),
                },
            )
        }
        None => (0, None, Meta::default()),
    };
    // A grid's declared size can be smaller than its tiles; FFmpeg already crops it.
    let pix = apply_heif_transform(pix, rot, mir);
    Ok(Decoded::Still(Still {
        pix,
        meta,
        orientation: 1,
        reset_orientation: true,
        multipage: false,
    }))
}

fn parse_pam(d: &[u8]) -> Option<Pix> {
    let end = d.windows(7).position(|w| w == b"ENDHDR\n")? + 7;
    let head = std::str::from_utf8(&d[..end]).ok()?;
    let mut w = 0;
    let mut h = 0;
    let mut depth = 0;
    for l in head.lines() {
        let mut it = l.split_whitespace();
        match (it.next(), it.next()) {
            (Some("WIDTH"), Some(v)) => w = v.parse().ok()?,
            (Some("HEIGHT"), Some(v)) => h = v.parse().ok()?,
            (Some("DEPTH"), Some(v)) => depth = v.parse().ok()?,
            _ => {}
        }
    }
    let n = w as usize * h as usize * depth as usize;
    let data = d.get(end..end + n)?.to_vec();
    Some(Pix {
        w,
        h,
        ch: depth as u8,
        data,
    })
}

fn decode_jxl(inp: &Input) -> Result<Decoded, String> {
    let image = jxl_oxide::JxlImage::builder().read(Cursor::new(inp.data)).map_err(err)?;
    if image.num_loaded_keyframes() > 1 {
        return Err("multipage:animated JPEG XL; kept as-is".into());
    }
    let render = image.render_frame(0).map_err(err)?;
    let mut stream = render.stream();
    let (w, h, ch) = (stream.width(), stream.height(), stream.channels());
    if !(1..=4).contains(&ch) {
        return Err(format!("unsupported JPEG XL layout ({ch} channels)"));
    }
    let mut buf = vec![0f32; w as usize * h as usize * ch as usize];
    stream.write_to_buffer(&mut buf);
    let data = buf.iter().map(|v| (v * 255.0).round().clamp(0.0, 255.0) as u8).collect();
    let pix = Pix { w, h, ch: ch as u8, data };
    let icc = Some(image.rendered_icc()).filter(|v| !v.is_empty() && !color::is_srgb(Some(v)));
    let (mut exif, mut xmp) = (None, None);
    for (kind, body) in super::heif::top_boxes(inp.data) {
        // 'brob' wraps another box Brotli-compressed: 4-byte inner type, then the stream.
        let (kind, body): ([u8; 4], std::borrow::Cow<[u8]>) = if &kind == b"brob" && body.len() > 4 {
            let mut out = Vec::new();
            let mut src = &body[4..];
            if brotli_decompressor::BrotliDecompress(&mut src, &mut out).is_err() {
                continue;
            }
            ([body[0], body[1], body[2], body[3]], out.into())
        } else {
            (kind, body.into())
        };
        match &kind {
            b"Exif" if body.len() > 4 => {
                let off = u32::from_be_bytes([body[0], body[1], body[2], body[3]]) as usize;
                exif = normalize_exif(body.get(4 + off..).map(<[u8]>::to_vec));
            }
            b"xml " => xmp = Some(body.to_vec()),
            _ => {}
        }
    }
    let had_orientation = exif_orientation(exif.as_deref()) != 1;
    Ok(Decoded::Still(Still {
        pix,
        meta: Meta { exif, xmp, icc },
        orientation: 1, // jxl-oxide applies the codestream orientation
        reset_orientation: had_orientation,
        multipage: false,
    }))
}

/// Decode an image we just encoded (for the quality guard). Returns 8-bit pixels.
pub fn decode_output(data: &[u8], threads: usize) -> Result<Pix, String> {
    match sniff(data) {
        Some(SrcFormat::Avif) => super::avif::decode(data, threads).map(|(_, p)| p),
        Some(SrcFormat::Jxl) => {
            let image = jxl_oxide::JxlImage::builder().read(Cursor::new(data)).map_err(err)?;
            let render = image.render_frame(0).map_err(err)?;
            let mut stream = render.stream();
            let (w, h, ch) = (stream.width(), stream.height(), stream.channels());
            let mut buf = vec![0f32; w as usize * h as usize * ch as usize];
            stream.write_to_buffer(&mut buf);
            Ok(Pix {
                w,
                h,
                ch: ch as u8,
                data: buf.iter().map(|v| (v * 255.0).round().clamp(0.0, 255.0) as u8).collect(),
            })
        }
        Some(SrcFormat::Webp) => {
            let d = webp::Decoder::new(data).decode().ok_or("WebP output could not be decoded")?;
            let ch = if d.is_alpha() { 4 } else { 3 };
            Ok(Pix {
                w: d.width(),
                h: d.height(),
                ch,
                data: d.to_vec(),
            })
        }
        Some(fmt @ (SrcFormat::Jpeg | SrcFormat::Png)) => {
            let f = if fmt == SrcFormat::Jpeg {
                ImageFormat::Jpeg
            } else {
                ImageFormat::Png
            };
            let mut r = image::ImageReader::with_format(Cursor::new(data), f);
            r.no_limits();
            Ok(dynamic_to_pix(r.decode().map_err(err)?))
        }
        _ => Err("unknown output format".into()),
    }
}
