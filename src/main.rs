#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod control;
mod history;
mod hw;
mod img;
mod jobs;
mod session;
mod settings;
mod ui;
mod util;
mod video;
mod watch;
mod workers;

use std::sync::Arc;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--worker") => workers::worker_main(),
        Some("--cli") => std::process::exit(cli(&args[1..])),
        _ => ui::run(),
    }
}

#[cfg(windows)]
fn attach_console() {
    use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_OUTPUT_HANDLE};
    unsafe {
        let h = GetStdHandle(STD_OUTPUT_HANDLE);
        if h.map(|h| h.is_invalid() || h.0.is_null()).unwrap_or(true) {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

/// Headless batch run: `prism --cli --in DIR --out DIR [--format webp|avif|jxl|jpeg|original]
/// [--quality N] [--max-dim N] [--no-guard] [--no-images] [--no-videos] [--overwrite] [--strip]`.
fn cli(args: &[String]) -> i32 {
    #[cfg(windows)]
    attach_console();
    let mut s = settings::settings_from_config(&Default::default());
    s.append_hash = true;
    let mut i = 0;
    let mut detect_only = false;
    let mut stop_after: Option<f64> = None;
    let mut pause_at: Option<(f64, f64)> = None;
    let mut watch_secs: Option<u64> = None;
    while i < args.len() {
        let next = || args.get(i + 1).cloned().unwrap_or_default();
        match args[i].as_str() {
            "--in" => {
                s.input_dir = next();
                i += 1;
            }
            "--out" => {
                s.output_dir = next();
                i += 1;
            }
            "--format" => {
                s.img_format = next();
                i += 1;
            }
            "--quality" => {
                s.img_quality = next().parse().unwrap_or(75);
                i += 1;
            }
            "--vquality" => {
                s.vid_quality = next().parse().unwrap_or(28);
                i += 1;
            }
            "--max-dim" => {
                s.img_max_dim = next().parse().unwrap_or(0);
                i += 1;
            }
            "--max-height" => {
                s.vid_max_height = next().parse().unwrap_or(0);
                i += 1;
            }
            "--codec" => {
                s.vid_codec = next();
                i += 1;
            }
            "--no-guard" => s.quality_guard = false,
            "--no-images" => s.images = false,
            "--no-videos" => s.videos = false,
            "--overwrite" => s.overwrite = true,
            "--strip" => s.preserve_metadata = false,
            "--no-hash" => s.append_hash = false,
            "--copy-on-skip" => s.copy_on_skip = true,
            "--no-move-failed" => s.move_failed = false,
            "--detect" => detect_only = true,
            // Test hooks: stop after N s; pause at A s for B s; watch --in for N s instead of a batch.
            "--stop-after" => {
                stop_after = next().parse().ok();
                i += 1;
            }
            "--pause" => {
                let v = next();
                pause_at = v.split_once(':').and_then(|(a, b)| Some((a.parse().ok()?, b.parse().ok()?)));
                i += 1;
            }
            "--watch" => {
                watch_secs = next().parse().ok();
                i += 1;
            }
            other => {
                eprintln!("unknown argument {other}");
                return 2;
            }
        }
        i += 1;
    }
    let log: hw::LogFn = Arc::new(|level: &str, msg: String| println!("{level:>5}  {msg}"));
    let t0 = std::time::Instant::now();
    let hw = hw::detect_hardware(Some(&log), true, true);
    println!(
        " head  {} ({} threads) · GPU {} · FFmpeg {} · encoders: {} · detect {:.2}s{}",
        hw.cpu_name,
        hw.cpu_threads,
        hw.gpu_name,
        hw.ffmpeg_version,
        hw.chain("auto").iter().map(|e| e.name.as_str()).collect::<Vec<_>>().join(", "),
        t0.elapsed().as_secs_f64(),
        if hw.cached { " (cached)" } else { "" }
    );
    if detect_only {
        return 0;
    }
    if s.input_dir.is_empty() || s.output_dir.is_empty() {
        eprintln!("--in and --out are required");
        return 2;
    }
    let _ = std::fs::create_dir_all(&s.output_dir);
    let history_path = util::app_data_dir().join("prism_log.db");
    if let Some(secs) = watch_secs {
        return cli_watch(s, hw, history_path, log, secs);
    }
    let sess = session::Session::new(s, hw, history_path, log.clone());
    let t = std::time::Instant::now();
    let ctl = sess.ctl.clone();
    if let Some(after) = stop_after {
        let (c, l) = (ctl.clone(), log.clone());
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs_f64(after));
            l("warn", "test hook: cancelling".into());
            c.cancel();
        });
    }
    if let Some((at, dur)) = pause_at {
        let (c, l) = (ctl.clone(), log.clone());
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs_f64(at));
            l("warn", "test hook: pausing".into());
            c.pause();
            std::thread::sleep(std::time::Duration::from_secs_f64(dur));
            l("warn", "test hook: resuming".into());
            c.resume();
        });
    }
    let outcome = sess.run();
    let snap = sess.snapshot();
    println!(
        " head  {outcome} · {} compressed · {} skipped · {} failed · {} → {} · {:.1}s",
        snap.compressed,
        snap.skipped,
        snap.failed,
        util::fmt_bytes(snap.bytes_in as f64),
        util::fmt_bytes(snap.bytes_out as f64),
        t.elapsed().as_secs_f64()
    );
    if snap.failed > 0 { 1 } else { 0 }
}

struct CliHost {
    s: settings::Settings,
    hw: hw::Hardware,
}

impl watch::WatchHost for CliHost {
    fn settings(&self) -> settings::Settings {
        self.s.clone()
    }
    fn hardware(&self) -> Option<hw::Hardware> {
        Some(self.hw.clone())
    }
    fn batch_running(&self) -> bool {
        false
    }
}

/// Watch `--in` for `secs` seconds, compressing into `--out` (test hook for the watch folder).
fn cli_watch(s: settings::Settings, hw: hw::Hardware, history: std::path::PathBuf, log: hw::LogFn, secs: u64) -> i32 {
    let (wd, od) = (std::path::PathBuf::from(&s.input_dir), std::path::PathBuf::from(&s.output_dir));
    let host = Arc::new(CliHost { s, hw });
    match watch::WatchService::start(&wd, &od, host, history, log.clone()) {
        Ok(w) => {
            log("info", format!("watching {} for {secs}s", wd.display()));
            std::thread::sleep(std::time::Duration::from_secs(secs));
            w.stop();
            0
        }
        Err(e) => {
            log("error", e);
            1
        }
    }
}
