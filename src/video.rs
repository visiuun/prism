//! Video transcoding with FFmpeg: probe, plan, encode with fallbacks, verify.

use serde_json::Value;
use std::collections::VecDeque;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::control::Control;
use crate::hw::{Encoder, Hardware, encoder_tiers, family_quality};
use crate::jobs::{Job, JobResult, not_smaller, skip_result};
use crate::util::{command, copy_times, ext_lower, file_name, fmt_bytes, fmt_duration, remove_quietly, run_capture};

#[derive(Clone, Debug, Default)]
pub struct Audio {
    pub index: i64,
    pub codec: String,
    pub channels: u32,
    pub bit_rate: u64,
}

#[derive(Clone, Debug, Default)]
pub struct Probe {
    pub ok: bool,
    pub duration: f64,
    pub video_index: i64,
    pub width: u32,
    pub height: u32,
    /// (numerator, denominator)
    pub fps: Option<(i64, i64)>,
    pub vcodec: String,
    pub pix_fmt: String,
    pub rotation: i32,
    pub interlaced: bool,
    pub decodable: bool,
    pub audio: Vec<Audio>,
    pub subtitles: Vec<(i64, String)>,
    pub attachments: Vec<i64>,
}

fn parse_rate(s: &str) -> Option<(i64, i64)> {
    let (n, d) = s.split_once('/')?;
    let (n, d) = (n.trim().parse::<i64>().ok()?, d.trim().parse::<i64>().ok()?);
    if n > 0 && d > 0 { Some((n, d)) } else { None }
}

fn num(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

pub fn probe_media(ffprobe: &Path, path: &Path, decode_first: bool) -> Result<Probe, String> {
    let out = run_capture(
        command(ffprobe)
            .args(["-v", "error", "-print_format", "json", "-show_format", "-show_streams"])
            .arg(path),
        Duration::from_secs(60),
    )
    .ok_or("ffprobe timed out")?;
    if !out.status.success() {
        let e = String::from_utf8_lossy(&out.stderr);
        return Err(e.lines().last().unwrap_or("ffprobe failed").to_string());
    }
    let v: Value = serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())?;
    let mut p = Probe {
        video_index: -1,
        ..Default::default()
    };
    p.duration = v["format"]["duration"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0.0);
    let mut video: Option<&Value> = None;
    let streams = v["streams"].as_array().cloned().unwrap_or_default();
    for st in &streams {
        let idx = st["index"].as_i64().unwrap_or(-1);
        let codec = st["codec_name"].as_str().unwrap_or("").to_string();
        match st["codec_type"].as_str().unwrap_or("") {
            "video" => {
                let attached = st["disposition"]["attached_pic"].as_i64().unwrap_or(0) == 1;
                if video.is_none() && !attached {
                    video = Some(st);
                }
            }
            "audio" => {
                let channels = st["channels"].as_u64().unwrap_or(2).max(1) as u32;
                let bit_rate = num(&st["bit_rate"]).unwrap_or(0.0) as u64;
                p.audio.push(Audio {
                    index: idx,
                    codec,
                    channels,
                    bit_rate,
                });
            }
            "subtitle" => p.subtitles.push((idx, codec)),
            "attachment" => p.attachments.push(idx),
            _ => {}
        }
    }
    if let Some(st) = video {
        p.video_index = st["index"].as_i64().unwrap_or(-1);
        p.width = st["width"].as_u64().unwrap_or(0) as u32;
        p.height = st["height"].as_u64().unwrap_or(0) as u32;
        p.vcodec = st["codec_name"].as_str().unwrap_or("").to_string();
        p.pix_fmt = st["pix_fmt"].as_str().unwrap_or("").to_string();
        p.fps = st["avg_frame_rate"]
            .as_str()
            .and_then(parse_rate)
            .or_else(|| st["r_frame_rate"].as_str().and_then(parse_rate));
        if p.duration <= 0.0 {
            p.duration = num(&st["duration"]).unwrap_or(0.0);
        }
        if let Some(sd) = st["side_data_list"].as_array() {
            for d in sd {
                if let Some(r) = num(&d["rotation"]) {
                    p.rotation = (r.round() as i32).rem_euclid(360);
                }
            }
        }
        if decode_first {
            let o = run_capture(
                command(ffprobe)
                    .args([
                        "-v",
                        "error",
                        "-select_streams",
                        &p.video_index.to_string(),
                        "-read_intervals",
                        "%+#1",
                        "-show_frames",
                    ])
                    .args(["-show_entries", "frame=interlaced_frame,side_data_list", "-of", "json"])
                    .arg(path),
                Duration::from_secs(60),
            );
            if let Some(o) = o {
                if let Ok(fv) = serde_json::from_slice::<Value>(&o.stdout) {
                    if let Some(f) = fv["frames"].as_array().and_then(|a| a.first()) {
                        p.decodable = true;
                        p.interlaced = f["interlaced_frame"].as_i64().unwrap_or(0) == 1;
                        if let Some(sd) = f["side_data_list"].as_array() {
                            for d in sd {
                                if let Some(r) = num(&d["rotation"]) {
                                    p.rotation = (r.round() as i32).rem_euclid(360);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    p.ok = true;
    Ok(p)
}

/// A problem description, or None if the output is complete and decodable.
fn verify_video(ffprobe: &Path, path: &Path, src: &Probe, expect_audio: usize) -> Option<String> {
    let out = match probe_media(ffprobe, path, true) {
        Ok(o) => o,
        Err(e) => return Some(format!("output unreadable ({e})")),
    };
    if out.video_index < 0 || !out.decodable {
        return Some("output has no decodable video".into());
    }
    if src.duration > 1.0 && out.duration > 0.0 {
        let tol = (src.duration * 0.02).max(1.0);
        if (out.duration - src.duration).abs() > tol {
            return Some(format!("duration mismatch ({:.1}s vs source {:.1}s)", out.duration, src.duration));
        }
    }
    if out.audio.len() < expect_audio {
        return Some(format!("{} audio track(s) missing", expect_audio - out.audio.len()));
    }
    if out.duration > 3.0 {
        let o = run_capture(
            command(ffprobe)
                .args(["-v", "error", "-select_streams", "v:0", "-read_intervals"])
                .arg(format!("{:.3}%+#1", out.duration - 2.0))
                .args(["-show_entries", "frame=pts_time", "-of", "csv=p=0"])
                .arg(path),
            Duration::from_secs(60),
        );
        match o {
            Some(o) if !String::from_utf8_lossy(&o.stdout).trim().is_empty() => {}
            Some(o) => {
                let e = String::from_utf8_lossy(&o.stderr);
                let e = e.lines().last().unwrap_or("").trim().to_string();
                return Some(if e.is_empty() {
                    "end of file not decodable".into()
                } else {
                    format!("end of file not decodable ({e})")
                });
            }
            None => return Some("end of file check timed out".into()),
        }
    }
    None
}

const TEXT_SUBS: [&str; 5] = ["subrip", "ass", "ssa", "webvtt", "text"];
const IMAGE_SUBS: [&str; 3] = ["hdmv_pgs_subtitle", "dvd_subtitle", "dvb_subtitle"];
const COPY_AUDIO: [&str; 6] = ["aac", "opus", "vorbis", "mp3", "ac3", "eac3"];
const NVDEC_CODECS: [&str; 9] = ["h264", "hevc", "av1", "vp9", "vp8", "mpeg2video", "mpeg1video", "mpeg4", "vc1"];
const NVDEC_PIXFMTS: [&str; 5] = ["yuv420p", "yuvj420p", "nv12", "yuv420p10le", "p010le"];

pub fn mode_label(mode: &str) -> &'static str {
    match mode {
        "cuda" => "GPU zero-copy",
        "nvdec" => "GPU decode",
        "hw" => "HW decode",
        _ => "CPU decode",
    }
}

struct ScalePlan {
    needs: bool,
    out_w: u32,
    out_h: u32,
    wexpr: String,
    hexpr: String,
}

/// Orientation-agnostic bound so portrait phone footage is limited like landscape.
fn scale_plan(w: u32, h: u32, max_height: u32) -> ScalePlan {
    let long_edge = if max_height > 0 {
        (max_height as f64 * 16.0 / 9.0).round() as u32
    } else {
        0
    };
    let f = format!("min(1\\,min({long_edge}/max(iw\\,ih)\\,{max_height}/min(iw\\,ih)))");
    if max_height > 0 && (w == 0 || h == 0) {
        return ScalePlan {
            needs: true,
            out_w: 0,
            out_h: 0,
            wexpr: format!("trunc(iw*{f}/2)*2"),
            hexpr: format!("trunc(ih*{f}/2)*2"),
        };
    }
    let mut factor = 1.0f64;
    if max_height > 0 && w > 0 && h > 0 {
        factor = 1.0f64
            .min(long_edge as f64 / w.max(h) as f64)
            .min(max_height as f64 / w.min(h) as f64);
    }
    let out_w = (w as f64 * factor / 2.0) as u32 * 2;
    let out_h = (h as f64 * factor / 2.0) as u32 * 2;
    let odd = w % 2 == 1 || h % 2 == 1;
    if factor >= 1.0 && !odd {
        return ScalePlan {
            needs: false,
            out_w: w,
            out_h: h,
            wexpr: String::new(),
            hexpr: String::new(),
        };
    }
    if factor >= 1.0 {
        return ScalePlan {
            needs: true,
            out_w,
            out_h,
            wexpr: "trunc(iw/2)*2".into(),
            hexpr: "trunc(ih/2)*2".into(),
        };
    }
    ScalePlan {
        needs: true,
        out_w,
        out_h,
        wexpr: format!("trunc(iw*{f}/2)*2"),
        hexpr: format!("trunc(ih*{f}/2)*2"),
    }
}

/// Cap at ~30 fps by dropping whole frames (60→30, 50→25, 120→30), never uneven ratios.
fn fps_plan(fps: Option<(i64, i64)>, cap: bool) -> Option<(i64, i64)> {
    let (n, d) = fps?;
    let f = n as f64 / d as f64;
    if !cap || f <= 32.0 {
        return None;
    }
    let div = ((f / 30.0).round() as i64).max(2);
    let (n, d) = (n, d * div);
    let g = gcd(n, d);
    let (mut n, mut d) = (n / g, d / g);
    if d > 1001 {
        // limit_denominator(1001)
        let approx = n as f64 / d as f64;
        let mut best = (approx.round() as i64, 1i64);
        let mut err = (approx - best.0 as f64).abs();
        for den in 1..=1001 {
            let num = (approx * den as f64).round() as i64;
            let e = (approx - num as f64 / den as f64).abs();
            if e < err - 1e-12 {
                best = (num, den);
                err = e;
            }
        }
        (n, d) = best;
    }
    Some((n, d))
}

fn gcd(a: i64, b: i64) -> i64 {
    if b == 0 { a.abs().max(1) } else { gcd(b, a % b) }
}

fn decode_modes(hw: &Hardware, enc: &Encoder, p: &Probe) -> Vec<&'static str> {
    match enc.vendor.as_str() {
        "nvidia" => {
            let mut m = Vec::new();
            if hw.cuda
                && p.ok
                && p.rotation == 0
                && NVDEC_CODECS.contains(&p.vcodec.as_str())
                && NVDEC_PIXFMTS.contains(&p.pix_fmt.as_str())
                && (!p.interlaced || hw.cuda_deint)
            {
                m.push("cuda");
            }
            m.extend(["nvdec", "sw"]);
            m
        }
        "amd" | "intel" | "apple" => vec!["hw", "sw"],
        _ => vec!["sw"],
    }
}

fn audio_args(p: &Probe, hw: &Hardware, force_aac: bool) -> Vec<String> {
    if !p.ok {
        return vec!["-c:a".into(), "aac".into(), "-b:a".into(), "160k".into()];
    }
    let mut args = Vec::new();
    for (i, a) in p.audio.iter().enumerate() {
        let ch = a.channels.max(1) as u64;
        let br = a.bit_rate;
        if COPY_AUDIO.contains(&a.codec.as_str()) && (br == 0 || br <= 64_000 * ch + 32_000) {
            args.extend([format!("-c:a:{i}"), "copy".into()]);
        } else if ch <= 2 && hw.opus && !force_aac {
            args.extend([
                format!("-c:a:{i}"),
                "libopus".into(),
                format!("-b:a:{i}"),
                if ch == 1 { "64k" } else { "96k" }.into(),
            ]);
        } else {
            args.extend([
                format!("-c:a:{i}"),
                "aac".into(),
                format!("-b:a:{i}"),
                format!("{}k", (64 * ch).min(512)),
            ]);
        }
    }
    args
}

fn video_cq(q: u32, short: u32) -> u32 {
    if short > 0 && short <= 720 {
        return q.saturating_sub(2).max(10); // small frames show artefacts sooner
    }
    if short >= 2000 {
        return q + 2; // 4K hides more
    }
    q
}

#[derive(Clone, Debug, Default)]
pub struct VideoProgress {
    pub pct: f64,
    pub fps: String,
    pub speed: String,
    pub encoder: String,
    pub mode: String,
}

pub type ReportFn<'a> = &'a (dyn Fn(VideoProgress) + Send + Sync);

fn run_ffmpeg(cmd: &mut std::process::Command, ctl: &Control, duration: f64, on: &dyn Fn(f64, String, String)) -> (i32, Vec<String>) {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Normal priority: on the GPU path FFmpeg needs little CPU, but if it is starved by
        // the (below-normal) image workers the GPU sits idle and videos crawl.
        cmd.creation_flags(crate::util::CREATE_NO_WINDOW);
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return (-1, vec![format!("could not start FFmpeg: {e}")]),
    };
    let pid = child.id();
    ctl.adopt(&child); // in the job object: dies with Prism, pauses with the batch
    let tail = Arc::new(Mutex::new(VecDeque::with_capacity(60)));
    let stderr = child.stderr.take();
    let t2 = tail.clone();
    let drain = std::thread::spawn(move || {
        if let Some(s) = stderr {
            for line in BufReader::new(s).lines().map_while(Result::ok) {
                let mut t = t2.lock().unwrap();
                if t.len() >= 60 {
                    t.pop_front();
                }
                t.push_back(line.trim_end().to_string());
            }
        }
    });
    if let Some(out) = child.stdout.take() {
        let mut stats: std::collections::HashMap<String, String> = Default::default();
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            if let Some((k, v)) = line.trim().split_once('=') {
                stats.insert(k.to_string(), v.trim().to_string());
                if k == "progress" {
                    let t = stats.get("out_time_us").and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0) / 1e6;
                    let pct = if duration > 0.0 { (t / duration).clamp(0.0, 0.999) } else { 0.0 };
                    on(
                        pct,
                        stats.get("fps").cloned().unwrap_or_default(),
                        stats.get("speed").cloned().unwrap_or_default(),
                    );
                }
            }
            if ctl.cancelled() {
                let _ = child.kill();
                break;
            }
        }
    }
    let rc = child.wait().map(|s| s.code().unwrap_or(-1)).unwrap_or(-1);
    ctl.unregister(pid);
    let _ = drain.join();
    let t = tail.lock().unwrap().iter().cloned().collect();
    (rc, t)
}

fn ffmpeg_error(tail: &[String]) -> String {
    tail.iter()
        .rev()
        .find(|l| !l.trim().is_empty())
        .map(|l| l.chars().take(240).collect())
        .unwrap_or_else(|| "FFmpeg exited with an error".into())
}

/// Transcode one video. Runs in a thread; the heavy lifting happens in FFmpeg.
pub fn compress_video(job: &Job, hw: &Hardware, ctl: &Control, report: Option<ReportFn>) -> JobResult {
    let mut res = JobResult::new(job);
    let name = job.name.clone();
    ctl.wait_running();
    if ctl.cancelled() {
        return JobResult::cancelled(job);
    }
    let Some(ffmpeg) = hw.ffmpeg.clone() else {
        return JobResult::error(job, "FFmpeg not available");
    };
    let t0 = Instant::now();
    let probe = match &hw.ffprobe {
        Some(fp) => match probe_media(fp, &job.path, true) {
            Ok(p) => p,
            Err(e) => {
                res.log("warn", format!("{name}: could not inspect streams ({e}); using generic mapping."));
                Probe {
                    video_index: -1,
                    ..Default::default()
                }
            }
        },
        None => {
            res.log("warn", format!("{name}: ffprobe not found; using generic mapping."));
            Probe {
                video_index: -1,
                ..Default::default()
            }
        }
    };
    if probe.ok && probe.video_index < 0 {
        return skip_result(res, job, "no_video", "no video stream (audio-only file)");
    }
    let chain: Vec<Encoder> = hw.chain(&job.codec).into_iter().take(3).collect();
    if chain.is_empty() {
        return JobResult::error(job, "no working video encoder found");
    }
    let (w, h) = if probe.rotation == 90 || probe.rotation == 270 {
        (probe.height, probe.width)
    } else {
        (probe.width, probe.height)
    };
    let sp = scale_plan(w, h, job.max_height);
    let fps = fps_plan(probe.fps, job.fps_cap);
    let short = if sp.out_w > 0 && sp.out_h > 0 {
        sp.out_w.min(sp.out_h)
    } else {
        1080
    };
    let cq = video_cq(job.quality, short);
    let final_path = job.dest_dir.join(format!("{}.mkv", job.stem));
    if final_path.exists() && !job.overwrite {
        let msg = format!("output already exists: {}", file_name(&final_path));
        return skip_result(res, job, "exists", &msg);
    }
    if let Err(e) = std::fs::create_dir_all(&job.dest_dir) {
        return JobResult::error(job, format!("cannot create destination folder: {e}"));
    }
    let tmp = job.temp_path(".mkv");

    let subs: Vec<(i64, String)> = probe
        .subtitles
        .iter()
        .filter(|(_, c)| TEXT_SUBS.contains(&c.as_str()) || IMAGE_SUBS.contains(&c.as_str()) || c == "mov_text")
        .cloned()
        .collect();
    let expect_audio = if probe.ok { probe.audio.len() } else { 0 };
    if probe.ok {
        let dims = format!("{w}x{h}")
            + &if sp.needs {
                format!(" → {}x{}", sp.out_w, sp.out_h)
            } else {
                String::new()
            };
        let mut rate = probe
            .fps
            .map(|(n, d)| format!("{:.2} fps", n as f64 / d as f64))
            .unwrap_or_else(|| "VFR".into());
        if let Some((n, d)) = fps {
            rate.push_str(&format!(" → {:.2}", n as f64 / d as f64));
        }
        let mut extras = Vec::new();
        if probe.rotation != 0 {
            extras.push(format!("rotated {}°", probe.rotation));
        }
        if probe.interlaced {
            extras.push("interlaced → deinterlace".to_string());
        }
        let extra = if extras.is_empty() {
            String::new()
        } else {
            format!(" · {}", extras.join(", "))
        };
        res.log(
            "start",
            format!(
                "{name} · {} · {} {dims} · {rate} · {} · {} audio, {} subs{extra}",
                fmt_bytes(job.size as f64),
                probe.vcodec,
                fmt_duration(probe.duration),
                probe.audio.len(),
                subs.len()
            ),
        );
    }

    let mut include_subs = true;
    let mut force_aac = false;
    let mut used: Option<(Encoder, &'static str)> = None;
    let mut last_error = String::new();
    let src = job.path.clone();
    let regen = [".avi", ".flv", ".wmv", ".mpg", ".mpeg"].contains(&ext_lower(&src).as_str());

    let build = |enc: &Encoder, mode: &str, include_subs: bool, force_aac: bool| -> std::process::Command {
        let mut cmd = command(&ffmpeg);
        cmd.args([
            "-hide_banner",
            "-nostdin",
            "-y",
            "-loglevel",
            "error",
            "-progress",
            "pipe:1",
            "-nostats",
            "-stats_period",
            "0.5",
        ]);
        match mode {
            "cuda" => {
                cmd.args(["-hwaccel", "cuda", "-hwaccel_output_format", "cuda", "-extra_hw_frames", "8"]);
            }
            "nvdec" => {
                cmd.args(["-hwaccel", "cuda"]);
            }
            "hw" => {
                cmd.args(["-hwaccel", "auto"]);
            }
            _ => {}
        }
        if regen {
            cmd.args(["-fflags", "+genpts"]);
        }
        cmd.arg("-i").arg(&src);
        let active: &[(i64, String)] = if include_subs { &subs } else { &[] };
        if probe.ok {
            cmd.args(["-map", &format!("0:{}", probe.video_index)]);
            for a in &probe.audio {
                cmd.args(["-map", &format!("0:{}", a.index)]);
            }
            for (i, _) in active {
                cmd.args(["-map", &format!("0:{i}")]);
            }
            if !active.is_empty() {
                for t in &probe.attachments {
                    cmd.args(["-map", &format!("0:{t}")]);
                }
            }
        } else {
            cmd.args(["-map", "0:V:0", "-map", "0:a?"]);
        }
        let mut chain_f: Vec<String> = Vec::new();
        if let Some((n, d)) = fps {
            chain_f.push(format!("fps={n}/{d}"));
        }
        if mode == "cuda" {
            if probe.interlaced {
                chain_f.push("bwdif_cuda=deint=interlaced".into());
            }
            let mut opts: Vec<String> = if sp.needs {
                vec![format!("w={}", sp.wexpr), format!("h={}", sp.hexpr), "interp_algo=lanczos".into()]
            } else {
                vec![]
            };
            opts.push(format!("format={}", enc.pix_fmt()));
            chain_f.push(format!("scale_cuda={}", opts.join(":")));
        } else {
            if probe.interlaced {
                chain_f.push("bwdif=mode=send_frame:deint=interlaced".into());
            }
            if sp.needs {
                chain_f.push(format!("scale=w={}:h={}:flags=lanczos", sp.wexpr, sp.hexpr));
            }
            chain_f.push(format!("format={}", enc.pix_fmt()));
        }
        cmd.arg("-vf").arg(chain_f.join(","));
        cmd.args(["-c:v", &enc.name]);
        let tiers = encoder_tiers(&enc.name, &enc.family, cq);
        cmd.args(&tiers[enc.tier.min(tiers.len() - 1)]);
        cmd.args(audio_args(&probe, hw, force_aac));
        for (i, (_, codec)) in active.iter().enumerate() {
            cmd.args([format!("-c:s:{i}"), if codec == "mov_text" { "srt".into() } else { "copy".into() }]);
        }
        if !active.is_empty() && !probe.attachments.is_empty() {
            cmd.args(["-c:t", "copy"]);
        }
        if job.preserve {
            cmd.args(["-map_metadata", "0", "-map_chapters", "0"]);
        } else {
            cmd.args(["-map_metadata", "-1", "-map_chapters", "-1"]);
        }
        cmd.args(["-max_muxing_queue_size", "4096"]).arg(&tmp);
        cmd
    };

    'outer: for enc in &chain {
        for mode in decode_modes(hw, enc, &probe) {
            for _ in 0..3 {
                ctl.wait_running();
                if ctl.cancelled() {
                    remove_quietly(&tmp);
                    return JobResult::cancelled(job);
                }
                let label = enc.label.clone();
                let on = |pct: f64, fps: String, speed: String| {
                    if let Some(r) = report {
                        r(VideoProgress {
                            pct,
                            fps,
                            speed,
                            encoder: label.clone(),
                            mode: mode_label(mode).into(),
                        });
                    }
                };
                let (rc, tail) = run_ffmpeg(&mut build(enc, mode, include_subs, force_aac), ctl, probe.duration, &on);
                if ctl.cancelled() {
                    remove_quietly(&tmp);
                    return JobResult::cancelled(job);
                }
                if rc == 0 {
                    let problem = match &hw.ffprobe {
                        Some(fp) => verify_video(fp, &tmp, &probe, expect_audio),
                        None => None,
                    };
                    match problem {
                        None => {
                            used = Some((enc.clone(), mode));
                            break 'outer;
                        }
                        Some(p) => {
                            res.log("warn", format!("{name}: {} ({}) output rejected: {p}", enc.label, mode_label(mode)));
                            last_error = p;
                        }
                    }
                    break;
                }
                let text = tail.join("\n");
                last_error = ffmpeg_error(&tail);
                if include_subs && !subs.is_empty() && text.contains("ubtitle") {
                    include_subs = false;
                    res.log(
                        "warn",
                        format!("{name}: subtitle track could not be carried over, so retrying without subtitles."),
                    );
                    continue;
                }
                if !force_aac && text.to_lowercase().contains("opus") {
                    force_aac = true;
                    continue;
                }
                res.log("warn", format!("{name}: {} ({}) failed: {last_error}", enc.label, mode_label(mode)));
                break;
            }
            remove_quietly(&tmp);
        }
    }

    let Some((enc, mode)) = used else {
        remove_quietly(&tmp);
        res.message = format!("all encoders failed: {last_error}");
        res.log("error", format!("{name}: {}", res.message));
        return res;
    };
    let new_size = std::fs::metadata(&tmp).map(|m| m.len()).unwrap_or(u64::MAX);
    let elapsed = t0.elapsed().as_secs_f64();
    let speed = if probe.duration > 0.0 && elapsed > 0.0 {
        format!(" · {:.1}x realtime", probe.duration / elapsed)
    } else {
        String::new()
    };
    if new_size >= job.size {
        remove_quietly(&tmp);
        return not_smaller(res, job, new_size);
    }
    if let Err(e) = std::fs::rename(&tmp, &final_path) {
        remove_quietly(&tmp);
        return JobResult::error(job, format!("could not write output: {e}"));
    }
    if job.preserve {
        copy_times(&src, &final_path);
    }
    res.status = "success".into();
    res.out_size = new_size;
    res.message = format!("{} → {}", fmt_bytes(job.size as f64), fmt_bytes(new_size as f64));
    res.log(
        "done",
        format!(
            "{name} → {} · {} → {} (−{:.0}%) · {} · {} · CQ {} · {}{speed}",
            file_name(&final_path),
            fmt_bytes(job.size as f64),
            fmt_bytes(new_size as f64),
            (1.0 - new_size as f64 / job.size as f64) * 100.0,
            enc.label,
            mode_label(mode),
            family_quality(&enc.family, cq),
            fmt_duration(elapsed)
        ),
    );
    res.encoder = enc.label.clone();
    res.out_path = Some(final_path);
    res
}
