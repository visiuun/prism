//! Image compression: decode → orient → normalise → resize → encode → verify → commit.

pub mod avif;
pub mod color;
pub mod decode;
pub mod encode;
pub mod guard;
pub mod heif;
pub mod meta;
pub mod pix;

use std::path::Path;
use std::time::Instant;

use crate::jobs::{Job, JobResult, not_smaller, skip_result};
use crate::util::{copy_times, file_name, fmt_bytes, remove_quietly};
use decode::{Anim, Decoded, Input, SrcFormat, Still};
use encode::WebpOpts;
use guard::{GUARD_FLOOR, Reference, guard_target};
use meta::{Meta, exif_reset_orientation, xmp_reset_orientation};
use pix::Pix;

pub const WEBP_MAX_DIM: u32 = 16383;
pub const JPEG_MAX_DIM: u32 = 65535;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutFmt {
    Jpeg,
    Webp,
    Avif,
    Jxl,
    Png,
    Gif,
}

impl OutFmt {
    pub fn ext(self) -> &'static str {
        match self {
            OutFmt::Jpeg => ".jpg",
            OutFmt::Webp => ".webp",
            OutFmt::Avif => ".avif",
            OutFmt::Jxl => ".jxl",
            OutFmt::Png => ".png",
            OutFmt::Gif => ".gif",
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            OutFmt::Jpeg => "JPEG",
            OutFmt::Webp => "WEBP",
            OutFmt::Avif => "AVIF",
            OutFmt::Jxl => "JXL",
            OutFmt::Png => "PNG",
            OutFmt::Gif => "GIF",
        }
    }
}

struct Out {
    data: Vec<u8>,
    fmt: OutFmt,
    detail: String,
    ssim: Option<f64>,
}

enum Fail {
    Skip(&'static str, String),
    Error(String),
}

type Log = Vec<(String, String)>;

fn info(log: &mut Log, level: &str, msg: String) {
    log.push((level.to_string(), msg));
}

/// Compress one image. Runs inside a worker process.
pub fn compress_image(job: &Job) -> JobResult {
    let mut res = JobResult::new(job);
    let t0 = Instant::now();
    let data = match std::fs::read(&job.path) {
        Ok(d) => d,
        Err(e) => return JobResult::error(job, format!("cannot read file: {e}")),
    };
    let Some(format) = decode::sniff(&data) else {
        return JobResult::error(job, "unsupported or corrupt image");
    };
    let mut log: Log = Vec::new();
    let out = (|| -> Result<Out, Fail> {
        let input = Input {
            data: &data,
            path: &job.path,
            ffmpeg: job.ffmpeg.as_deref(),
            threads: job.threads.max(1),
            anim_pixel_limit: 600_000_000,
        };
        let td = Instant::now();
        let decoded = decode::decode(&input, format).map_err(|e| {
            if let Some(n) = e.strip_prefix("too_large:") {
                Fail::Skip(
                    "too_large",
                    format!("animation too large to re-encode safely ({n}+ frames); kept as-is"),
                )
            } else if let Some(m) = e.strip_prefix("multipage:") {
                Fail::Skip("multipage", m.to_string())
            } else {
                Fail::Error(format!("corrupt or unsupported {} image: {e}", format.name()))
            }
        })?;
        if std::env::var_os("PRISM_TRACE").is_some() {
            info(
                &mut log,
                "muted",
                format!(
                    "{}: decoded {} in {:.0} ms",
                    job.name,
                    format.name(),
                    td.elapsed().as_secs_f64() * 1000.0
                ),
            );
        }
        match decoded {
            Decoded::Still(s) => encode_still(s, format, job, &mut log),
            Decoded::Anim(a) => encode_animation(a, &data, format, job, &mut log),
        }
    })();
    res.log = log;

    let out = match out {
        Ok(o) => o,
        Err(Fail::Skip(reason, msg)) => return skip_result(res, job, reason, &msg),
        Err(Fail::Error(msg)) => {
            res.message = msg.clone();
            res.log("error", format!("{}: {msg}", job.name));
            return res;
        }
    };

    let new_size = out.data.len() as u64;
    if new_size >= job.size {
        return not_smaller(res, job, new_size);
    }
    let final_path = job.dest_dir.join(format!("{}{}", job.stem, out.fmt.ext()));
    if final_path.exists() && !job.overwrite {
        let msg = format!("output already exists: {}", file_name(&final_path));
        return skip_result(res, job, "exists", &msg);
    }
    if let Err(e) = commit(job, &final_path, &out.data, out.fmt.ext()) {
        res.message = format!("could not write output: {e}");
        res.log("error", format!("{}: {}", job.name, res.message));
        return res;
    }
    let saved = 1.0 - new_size as f64 / job.size as f64;
    let ssim = out.ssim.map(|s| format!(" · SSIM {s:.3}")).unwrap_or_default();
    res.status = "success".into();
    res.out_size = new_size;
    res.message = format!("{} → {}", fmt_bytes(job.size as f64), fmt_bytes(new_size as f64));
    res.log(
        "done",
        format!(
            "{} → {} · {} → {} (−{:.0}%) · {} {}{} · {:.1}s",
            job.name,
            file_name(&final_path),
            fmt_bytes(job.size as f64),
            fmt_bytes(new_size as f64),
            saved * 100.0,
            out.fmt.name(),
            out.detail,
            ssim,
            t0.elapsed().as_secs_f64()
        ),
    );
    res.out_path = Some(final_path);
    res
}

/// Write to a temp file in the destination, then rename into place.
fn commit(job: &Job, final_path: &Path, data: &[u8], ext: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(&job.dest_dir)?;
    let tmp = job.temp_path(ext);
    let r = std::fs::write(&tmp, data).and_then(|_| std::fs::rename(&tmp, final_path));
    if r.is_err() {
        remove_quietly(&tmp);
    }
    r?;
    if job.preserve {
        copy_times(&job.path, final_path);
    }
    Ok(())
}

fn pick_target(src: SrcFormat, choice: &str, has_alpha: bool, have_cjxl: bool, log: &mut Log, name: &str) -> OutFmt {
    let jxl_or_webp = |log: &mut Log| {
        if have_cjxl {
            OutFmt::Jxl
        } else {
            info(log, "warn", "JPEG XL encoder (cjxl) is unavailable, so using WebP.".into());
            OutFmt::Webp
        }
    };
    if choice == "original" {
        return match src {
            SrcFormat::Jpeg => {
                if has_alpha {
                    OutFmt::Webp
                } else {
                    OutFmt::Jpeg
                }
            }
            SrcFormat::Png => OutFmt::Png,
            SrcFormat::Webp => OutFmt::Webp,
            SrcFormat::Avif => OutFmt::Avif,
            SrcFormat::Jxl => jxl_or_webp(log),
            SrcFormat::Gif => OutFmt::Png,
            _ => {
                if has_alpha {
                    OutFmt::Webp
                } else {
                    OutFmt::Jpeg
                }
            }
        };
    }
    match choice {
        "jpeg" if has_alpha => {
            info(
                log,
                "info",
                format!("{name}: has transparency, which JPEG cannot store, so saving as WebP instead."),
            );
            OutFmt::Webp
        }
        "jpeg" => OutFmt::Jpeg,
        "jxl" => jxl_or_webp(log),
        "avif" => OutFmt::Avif,
        _ => OutFmt::Webp,
    }
}

fn is_graphic(p: &Pix) -> bool {
    if p.pixels() <= 4_000_000 {
        p.count_colors(4096).is_some()
    } else {
        p.half_nearest().count_colors(4096).is_some()
    }
}

/// rav1e speed by size: measured on photos, speed 9 costs ~6% size for 2.6x the speed of 6.
fn avif_speed(pixels: usize) -> u8 {
    if pixels <= 1_000_000 {
        6
    } else if pixels <= 4_000_000 {
        7
    } else if pixels <= 12_500_000 {
        9
    } else {
        10
    }
}

/// WebP effort by size. With transparency, method 6 runs libwebp's slowest lossless
/// search on the alpha plane (8-30x slower for ~4% smaller), so it stops at 5.
fn webp_method(pixels: usize, alpha: bool) -> i32 {
    let m = if pixels <= 2_000_000 {
        6
    } else if pixels <= 8_000_000 {
        5
    } else {
        4
    };
    if alpha { m.min(5) } else { m }
}

/// Encode with full metadata; if the container rejects it, retry slimmer (Python `_encode`).
fn with_meta_fallback(fmt: OutFmt, meta: &Meta, log: &mut Log, mut enc: impl FnMut(&Meta) -> encode::EncResult) -> Result<Vec<u8>, Fail> {
    let mut sets = Vec::new();
    if meta.any() {
        sets.push(meta.clone());
        if meta.exif.is_some() {
            sets.push(Meta {
                exif: None,
                ..meta.clone()
            });
        }
    }
    sets.push(Meta::default());
    let mut last = String::new();
    for (i, m) in sets.iter().enumerate() {
        match enc(m) {
            Ok(d) => {
                if i > 0 {
                    info(
                        log,
                        "warn",
                        format!("{} rejected part of the metadata ({last}); saved without it.", fmt.name()),
                    );
                }
                return Ok(d);
            }
            Err(e) => last = e,
        }
    }
    Err(Fail::Error(last))
}

fn lossy(fmt: OutFmt, pix: &Pix, q: u32, threads: usize, meta: &Meta, job: &Job, log: &mut Log) -> Result<Vec<u8>, Fail> {
    let pixels = pix.pixels();
    match fmt {
        OutFmt::Jpeg => with_meta_fallback(fmt, meta, log, |m| encode::jpeg(pix, q as u8, m)),
        OutFmt::Webp => with_meta_fallback(fmt, meta, log, |m| {
            encode::webp(
                pix,
                &WebpOpts {
                    lossless: false,
                    quality: q as f32,
                    method: webp_method(pixels, pix.has_alpha()),
                },
                m,
            )
        }),
        OutFmt::Avif => with_meta_fallback(fmt, meta, log, |m| encode::avif(pix, q as f32, avif_speed(pixels), threads, m)),
        OutFmt::Jxl => {
            let cjxl = job.cjxl.as_deref().ok_or_else(|| Fail::Error("cjxl missing".into()))?;
            with_meta_fallback(fmt, meta, log, |m| {
                encode::jxl(pix, Some(q), threads, m, cjxl, &std::env::temp_dir())
            })
        }
        OutFmt::Png => with_meta_fallback(fmt, meta, log, |m| encode::png(pix, m, 2)),
        OutFmt::Gif => Err(Fail::Error("GIF is not a still target".into())),
    }
}

fn lossless(fmt: OutFmt, pix: &Pix, threads: usize, meta: &Meta, job: &Job, log: &mut Log) -> Result<Out, Fail> {
    let data = match fmt {
        OutFmt::Webp => with_meta_fallback(fmt, meta, log, |m| {
            encode::webp(
                pix,
                &WebpOpts {
                    lossless: true,
                    quality: 80.0,
                    method: 4,
                },
                m,
            )
        })?,
        OutFmt::Jxl => {
            let cjxl = job.cjxl.as_deref().ok_or_else(|| Fail::Error("cjxl missing".into()))?;
            with_meta_fallback(fmt, meta, log, |m| encode::jxl(pix, None, threads, m, cjxl, &std::env::temp_dir()))?
        }
        _ => return Err(Fail::Error("no lossless mode".into())),
    };
    Ok(Out {
        data,
        fmt,
        detail: "lossless".into(),
        ssim: None,
    })
}

fn encode_still(s: Still, src: SrcFormat, job: &Job, log: &mut Log) -> Result<Out, Fail> {
    let name = job.name.as_str();
    let q = job.quality;
    if s.multipage {
        return Err(Fail::Skip("multipage", "multi-page TIFF; kept as-is so no pages are lost".into()));
    }
    let mut icc = s.meta.icc.clone();
    let mut meta = if job.preserve {
        Meta { icc: None, ..s.meta }
    } else {
        Meta::default()
    };
    let mut pix = s.pix.orient(s.orientation);
    if s.orientation != 1 || s.reset_orientation {
        meta.exif = exif_reset_orientation(meta.exif);
        meta.xmp = xmp_reset_orientation(meta.xmp);
    }

    // A profile only applies to pixels of its own kind.
    if let Some(space) = icc.as_deref().and_then(color::icc_space) {
        match (&space, pix.is_gray()) {
            (b"RGB ", true) => pix = pix.to_rgb_family(),
            (b"RGB ", false) | (b"GRAY", true) => {}
            (b"GRAY", false) => icc = None,
            _ => icc = None,
        }
    }
    let mut pix = pix.drop_opaque_alpha();
    let has_alpha = pix.has_alpha();
    let target = pick_target(src, &job.fmt, has_alpha, job.cjxl.is_some(), log, name);

    let mut max_dim = job.max_dim;
    let limit = match target {
        OutFmt::Webp => WEBP_MAX_DIM,
        OutFmt::Jpeg => JPEG_MAX_DIM,
        _ => u32::MAX,
    };
    if pix.w.max(pix.h) > limit {
        max_dim = if max_dim == 0 { limit } else { max_dim.min(limit) };
        info(
            log,
            "warn",
            format!(
                "{name}: {}x{} exceeds {}'s {limit} px limit, so downscaling to fit.",
                pix.w,
                pix.h,
                target.name()
            ),
        );
    }
    pix = pix.resize_to(max_dim);

    if matches!(target, OutFmt::Avif | OutFmt::Jxl) {
        // AVIF here carries EXIF but not ICC or XMP, and JPEG XL's XYB encoding decodes
        // back to sRGB, so both get the profile baked into the pixels.
        let (p, leftover) = color::to_srgb(pix, icc.take());
        pix = p;
        if leftover.is_some() {
            info(
                log,
                "warn",
                format!("{name}: colour profile could not be converted for {}.", target.name()),
            );
        }
        if target == OutFmt::Avif {
            meta.xmp = None;
        }
    }
    if target == OutFmt::Webp && pix.is_gray() {
        pix = pix.to_rgb_family();
    }
    if icc.as_deref().map(color::icc_space) == Some(Some(*b"GRAY")) && !pix.is_gray() {
        icc = None;
    }
    meta.icc = icc; // colour data, not private metadata: always kept
    let threads = job.threads.max(1);

    if target == OutFmt::Png {
        let data = lossy(OutFmt::Png, &pix, q, threads, &meta, job, log)?;
        return Ok(Out {
            data,
            fmt: OutFmt::Png,
            detail: "lossless".into(),
            ssim: None,
        });
    }

    let mut candidates: Vec<Out> = Vec::new();
    if matches!(target, OutFmt::Webp | OutFmt::Jxl | OutFmt::Avif) && src.is_lossless_source() && is_graphic(&pix) {
        // Screenshots, logos, pixel art: exact encoding usually wins. AVIF has no good
        // lossless mode, so graphics headed for AVIF are tried as lossless WebP.
        let lossless_fmt = if target == OutFmt::Avif { OutFmt::Webp } else { target };
        candidates.push(lossless(lossless_fmt, &pix, threads, &meta, job, log)?);
    }

    let reference = if job.guard { Some(Reference::new(&pix)) } else { None };
    let mut best: Option<Out> = None;
    let mut quality = q;
    let mut problem: Option<String> = None;
    for _attempt in 0..3 {
        let data = lossy(target, &pix, quality, threads, &meta, job, log)?;
        let mut result = Out {
            data,
            fmt: target,
            detail: format!("q{quality}"),
            ssim: None,
        };
        let Some(reference) = &reference else {
            best = Some(result);
            break;
        };
        let decoded = decode::decode_output(&result.data, threads).map_err(|e| Fail::Error(format!("output check failed: {e}")))?;
        let (score, prob) = reference.score(&decoded);
        problem = prob;
        result.ssim = Some(score);
        let better = problem.is_none() && best.as_ref().map(|b| score > b.ssim.unwrap_or(0.0)).unwrap_or(true);
        let done = problem.is_none() && (score >= guard_target(q) || quality >= 97);
        if done {
            best = Some(result);
            break;
        }
        if better {
            best = Some(result);
        }
        // A colour shift usually comes from chroma subsampling on saturated colours; JPEG keeps full chroma from q90.
        let new_quality = if problem.is_some() { (quality + 8).max(90) } else { quality + 8 }.min(97);
        if new_quality == quality {
            break;
        }
        let what = problem.clone().unwrap_or_else(|| format!("detail check scored {score:.3}"));
        info(log, "info", format!("{name}: {what} at q{quality}, so retrying at q{new_quality}."));
        quality = new_quality;
    }

    let below_floor = best
        .as_ref()
        .map(|b| b.ssim.map(|s| s < GUARD_FLOOR).unwrap_or(false))
        .unwrap_or(true);
    if below_floor {
        // Lossy can't reach the quality bar (WebP is always 4:2:0); exact encoding still can.
        let have_lossless = candidates.first().map(|c| c.detail == "lossless").unwrap_or(false);
        if matches!(target, OutFmt::Webp | OutFmt::Jxl) && !have_lossless {
            info(
                log,
                "info",
                format!("{name}: lossy {} failed the quality check, so trying lossless.", target.name()),
            );
            candidates.insert(0, lossless(target, &pix, threads, &meta, job, log)?);
        }
        if !candidates.is_empty() {
            return Ok(candidates.swap_remove(0));
        }
        let why = problem.unwrap_or_else(|| format!("SSIM {:.3}", best.as_ref().and_then(|b| b.ssim).unwrap_or(0.0)));
        return Err(Fail::Skip(
            "quality",
            format!("could not compress without visible loss ({why}); original kept"),
        ));
    }
    let best = best.expect("checked above");
    // Prefer the exact (lossless) encode unless lossy is clearly smaller.
    if let Some(first) = candidates.first() {
        if first.data.len() as f64 <= best.data.len() as f64 * 1.15 {
            return Ok(candidates.swap_remove(0));
        }
    }
    Ok(best)
}

/// (frames, total duration in ms) of an animated WebP. libwebp merges identical
/// consecutive frames, so the duration is what proves nothing was lost.
fn webp_anim_stats(d: &[u8]) -> (usize, u64) {
    let mut n = 0;
    let mut total = 0u64;
    let mut p = 12;
    while p + 8 <= d.len() {
        let id = &d[p..p + 4];
        let len = u32::from_le_bytes([d[p + 4], d[p + 5], d[p + 6], d[p + 7]]) as usize;
        if id == b"ANMF" && p + 8 + 15 <= d.len() {
            n += 1;
            let q = p + 8 + 12;
            total += d[q] as u64 | (d[q + 1] as u64) << 8 | (d[q + 2] as u64) << 16;
        }
        p += 8 + len + (len & 1);
    }
    (n, total)
}

fn count_gif_frames(d: &[u8]) -> usize {
    let mut opts = gif::DecodeOptions::new();
    opts.set_color_output(gif::ColorOutput::Indexed);
    let Ok(mut r) = opts.read_info(std::io::Cursor::new(d)) else {
        return 0;
    };
    let mut n = 0;
    while let Ok(Some(_)) = r.next_frame_info() {
        n += 1;
    }
    n
}

fn encode_animation(a: Anim, data: &[u8], src: SrcFormat, job: &Job, log: &mut Log) -> Result<Out, Fail> {
    let n = a.frames.len();
    let max_dim = job.max_dim;
    let needs_resize = max_dim > 0 && a.w.max(a.h) > max_dim;
    let mut target = if job.fmt == "original" && src == SrcFormat::Gif {
        OutFmt::Gif
    } else {
        OutFmt::Webp
    };
    if target == OutFmt::Gif && needs_resize {
        info(
            log,
            "info",
            format!("{}: resizing an animated GIF needs re-quantising, so saving as WebP.", job.name),
        );
        target = OutFmt::Webp;
    }
    let (out, detail) = if target == OutFmt::Gif {
        let d = encode::gif_passthrough(data).map_err(Fail::Error)?;
        if count_gif_frames(&d) != n {
            return Err(Fail::Error(format!(
                "animation check failed: {} of {n} frames written",
                count_gif_frames(&d)
            )));
        }
        (d, "optimised".to_string())
    } else {
        let frames: Vec<(Pix, u32)> = a.frames.into_iter().map(|f| (f.pix.resize_to(max_dim), f.delay_ms)).collect();
        let (w, h) = frames.first().map(|(p, _)| (p.w, p.h)).unwrap_or((a.w, a.h));
        let refs: Vec<(&[u8], u32)> = frames.iter().map(|(p, d)| (p.data.as_slice(), *d)).collect();
        let meta = if job.preserve { a.meta.clone() } else { Meta::default() };
        let d = with_meta_fallback(OutFmt::Webp, &meta, log, |m| {
            encode::webp_anim(&refs, w, h, job.quality as f32, a.loop_count, m)
        })?;
        let expected: u64 = refs.iter().map(|(_, d)| *d as u64).sum();
        let (got, total) = webp_anim_stats(&d);
        if got == 0 || got > n || total != expected {
            return Err(Fail::Error(format!(
                "animation check failed: {got} of {n} frames, {total} of {expected} ms written"
            )));
        }
        (d, format!("q{} · {n} frames", job.quality))
    };
    Ok(Out {
        data: out,
        fmt: target,
        detail,
        ssim: None,
    })
}
