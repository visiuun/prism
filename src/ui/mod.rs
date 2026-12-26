//! Prism desktop UI (egui). Worker threads talk to the UI through channels; only
//! this thread touches UI state.

mod platform;
mod theme;
mod widgets;

use eframe::egui::{self, Align, Color32, Id, Layout, Margin, Rect, Sense, Stroke, Ui, pos2, vec2};
use serde_json::{Map, Value};
use std::collections::VecDeque;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::history::History;
use crate::hw::{Hardware, LogFn};
use crate::session::{Session, Snapshot};
use crate::settings::{Settings, load_config, save_config, settings_from_config, write_config};
use crate::util::{absolute, app_data_dir, fmt_bytes, fmt_count, fmt_duration, local_time, norm_key, open_path, short_version};
use crate::watch::{WatchHost, WatchService};
use platform::{Taskbar, TaskbarState};
use theme::*;
use widgets::*;

const LOGO_PNG: &[u8] = include_bytes!("../../assets/prism.png");

pub fn run() {
    platform::set_app_id();
    let icon = image::load_from_memory(LOGO_PNG).ok().map(|i| {
        let i = i.resize(64, 64, image::imageops::FilterType::Lanczos3).to_rgba8();
        egui::IconData {
            width: i.width(),
            height: i.height(),
            rgba: i.into_raw(),
        }
    });
    let mut vp = egui::ViewportBuilder::default()
        .with_title("Prism")
        .with_inner_size([1260.0, 860.0])
        .with_min_inner_size([1080.0, 700.0])
        .with_app_id("visiuun.prism");
    if let Some(icon) = icon {
        vp = vp.with_icon(icon);
    }
    // Testing aid: PRISM_SHOT=<file.png> renders off-screen, never takes focus, saves a
    // screenshot after PRISM_SHOT_SECS and exits. PRISM_SHOT_START=1 starts a batch first.
    let shot = std::env::var_os("PRISM_SHOT").is_some();
    if shot {
        vp = vp.with_position([-4000.0, -4000.0]).with_active(false).with_taskbar(false);
    }
    let opts = eframe::NativeOptions {
        viewport: vp,
        centered: !shot,
        ..Default::default()
    };
    let _ = eframe::run_native("Prism", opts, Box::new(|cc| Ok(Box::new(App::new(cc)))));
}

/// State the watch-folder thread reads.
struct Shared {
    settings: Mutex<Settings>,
    hw: Mutex<Option<Hardware>>,
    batch_running: AtomicBool,
}

impl WatchHost for Shared {
    fn settings(&self) -> Settings {
        self.settings.lock().unwrap().clone()
    }
    fn hardware(&self) -> Option<Hardware> {
        self.hw.lock().unwrap().clone()
    }
    fn batch_running(&self) -> bool {
        self.batch_running.load(Ordering::SeqCst)
    }
}

struct LogLine {
    time: String,
    level: String,
    msg: String,
    galley: Option<(f32, Arc<egui::Galley>)>,
}

enum Modal {
    Message(String, String),
    ConfirmStop,
    ConfirmReset,
    ConfirmQuit,
    ConfirmImagesOnly(Box<Settings>),
    Watch,
    Shutdown(Instant),
}

pub struct App {
    s: Settings,
    config: Map<String, Value>,
    save_at: Option<Instant>,
    shared: Arc<Shared>,
    hw: Option<Hardware>,
    hw_rx: Receiver<Hardware>,
    log: LogFn,
    log_rx: Receiver<(String, String, String)>,
    logs: VecDeque<LogLine>,
    log_file: Option<(String, std::fs::File)>,
    history_path: PathBuf,
    session: Option<Arc<Session>>,
    finish_handled: bool,
    stopping: bool,
    status: (String, String),
    last_snap: Snapshot,
    watch: Option<WatchService>,
    watch_dir: String,
    watch_out: String,
    watch_auto: bool,
    modal: Option<Modal>,
    shutdown_after: bool,
    hwnd: isize,
    taskbar: Taskbar,
    logo: Option<egui::TextureHandle>,
    allow_close: bool,
    shot: Option<(PathBuf, Instant, bool)>,
    shot_start: bool,
}

fn level_style(level: &str) -> (&'static str, Color32) {
    match level {
        "done" => ("DONE", GREEN),
        "skip" => ("SKIP", TEXT_3),
        "error" => ("FAIL", RED),
        "warn" => ("WARN", AMBER),
        "start" => ("VID ", ACCENT),
        "muted" => ("    ", TEXT_3),
        "head" => ("    ", TEXT),
        _ => ("INFO", BLUE),
    }
}

fn describe_image_quality(q: u32) -> String {
    match q {
        90.. => "Near-lossless",
        80.. => "High",
        65.. => "Balanced",
        50.. => "Compact",
        _ => "Tiny",
    }
    .into()
}

fn describe_video_quality(q: u32) -> String {
    match q {
        ..=22 => "Archival",
        ..=26 => "High",
        ..=30 => "Balanced",
        ..=34 => "Compact",
        _ => "Tiny",
    }
    .into()
}

fn image_format_hint(f: &str) -> &'static str {
    match f {
        "avif" => "Smallest photos at the same quality, slower to encode. Opens in browsers and Windows 11.",
        "jxl" => "Excellent at high quality. Newer format; check your viewers support it.",
        "jpeg" => "Maximum compatibility. Transparent images fall back to WebP.",
        "original" => "Keep each file's own format (PNG stays lossless).",
        _ => "Best all-rounder: small files that open everywhere, fast to encode.",
    }
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let ctx = cc.egui_ctx.clone();
        theme::install(&ctx);
        theme::style(&ctx);
        let mut hwnd = 0isize;
        {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            if let Ok(h) = cc.window_handle() {
                if let RawWindowHandle::Win32(w) = h.as_raw() {
                    hwnd = w.hwnd.get();
                    platform::style_window(hwnd);
                }
            }
        }
        let data = app_data_dir();
        let _ = std::fs::create_dir_all(data.join("logs"));
        let history_path = data.join("prism_log.db");
        let _ = History::open(&history_path); // create / migrate schema up front
        let config = load_config();
        let s = settings_from_config(&config);

        let (ltx, log_rx) = channel::<(String, String, String)>();
        let ltx = Mutex::new(ltx);
        let lctx = ctx.clone();
        let log: LogFn = Arc::new(move |level: &str, msg: String| {
            let (_, _, _, h, m, sec) = local_time();
            let _ = ltx
                .lock()
                .unwrap()
                .send((format!("{h:02}:{m:02}:{sec:02}"), level.to_string(), msg));
            lctx.request_repaint();
        });

        let (hw_tx, hw_rx) = channel();
        let (l2, c2) = (log.clone(), ctx.clone());
        std::thread::Builder::new()
            .name("prism-detect".into())
            .spawn(move || {
                let hw = crate::hw::detect_hardware(Some(&l2), true, true);
                let _ = hw_tx.send(hw);
                c2.request_repaint();
            })
            .ok();

        let logo = image::load_from_memory(LOGO_PNG).ok().map(|i| {
            let i = i.resize(96, 96, image::imageops::FilterType::Lanczos3).to_rgba8();
            let img = egui::ColorImage::from_rgba_unmultiplied([i.width() as usize, i.height() as usize], i.as_raw());
            ctx.load_texture("prism-logo", img, egui::TextureOptions::LINEAR)
        });

        prune_logs(&data.join("logs"));
        let watch_dir = config.get("watch_path").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let watch_out = config.get("output_path").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let watch_auto = config.get("autostart").and_then(|v| v.as_bool()).unwrap_or(false);
        Self {
            shared: Arc::new(Shared {
                settings: Mutex::new(s.clone()),
                hw: Mutex::new(None),
                batch_running: AtomicBool::new(false),
            }),
            s,
            config,
            save_at: None,
            hw: None,
            hw_rx,
            log,
            log_rx,
            logs: VecDeque::new(),
            log_file: None,
            history_path,
            session: None,
            finish_handled: false,
            stopping: false,
            status: ("Starting up".into(), "Detecting GPU, encoders and FFmpeg…".into()),
            last_snap: Snapshot::default(),
            watch: None,
            watch_dir,
            watch_out,
            watch_auto,
            modal: None,
            shutdown_after: false,
            hwnd,
            taskbar: Taskbar::new(hwnd),
            logo,
            allow_close: false,
            shot: std::env::var_os("PRISM_SHOT").map(|p| (PathBuf::from(p), Instant::now(), false)),
            shot_start: std::env::var_os("PRISM_SHOT_START").is_some(),
        }
    }

    fn screenshot(&mut self, ctx: &egui::Context) {
        if self.shot_start && self.hw.is_some() && self.session.is_none() {
            self.shot_start = false;
            self.start();
        }
        if let Some(m) = std::env::var("PRISM_SHOT_MODAL")
            .ok()
            .filter(|_| self.modal.is_none() && self.hw.is_some())
        {
            if self.shot.as_ref().map(|s| !s.2).unwrap_or(false) {
                self.modal = match m.as_str() {
                    "watch" => Some(Modal::Watch),
                    "stop" => Some(Modal::ConfirmStop),
                    _ => None,
                };
            }
        }
        let Some((path, t0, sent)) = &mut self.shot else { return };
        let wait = std::env::var("PRISM_SHOT_SECS")
            .ok()
            .and_then(|v| v.parse::<f32>().ok())
            .unwrap_or(2.0);
        if !*sent && t0.elapsed().as_secs_f32() > wait {
            *sent = true;
            let path = path.clone();
            let c = ctx.clone();
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::ScreenshotCallback::new(move |img| {
                let [w, h] = img.size;
                let raw: Vec<u8> = img.pixels.iter().flat_map(|p| p.to_array()).collect();
                if let Some(buf) = image::RgbaImage::from_raw(w as u32, h as u32, raw) {
                    let _ = buf.save(&path);
                }
                c.send_viewport_cmd(egui::ViewportCommand::Close);
                c.request_repaint();
            })));
        }
        ctx.request_repaint();
    }

    fn running(&self) -> bool {
        self.session.as_ref().map(|s| !s.finished()).unwrap_or(false)
    }

    fn logf(&self, level: &str, msg: impl Into<String>) {
        (self.log)(level, msg.into());
    }

    // ------------------------------------------------------------ plumbing --

    fn drain_logs(&mut self) {
        let mut file_lines = String::new();
        let (y, mo, d, ..) = local_time();
        let day = format!("{y:04}-{mo:02}-{d:02}");
        while let Ok((time, level, msg)) = self.log_rx.try_recv() {
            let (badge, _) = level_style(&level);
            let badge_s = if badge.trim().is_empty() { "-" } else { badge.trim() };
            file_lines.push_str(&format!("{day} {time} {badge_s:5} {msg}\n"));
            self.logs.push_back(LogLine {
                time,
                level,
                msg,
                galley: None,
            });
        }
        if self.logs.len() > 5000 {
            self.logs.drain(..1000);
        }
        if !file_lines.is_empty() {
            if self.log_file.as_ref().map(|(dd, _)| dd != &day).unwrap_or(true) {
                let path = app_data_dir().join("logs").join(format!("prism-{day}.log"));
                self.log_file = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                    .ok()
                    .map(|f| (day.clone(), f));
            }
            if let Some((_, f)) = &mut self.log_file {
                let _ = f.write_all(file_lines.as_bytes());
            }
        }
    }

    fn poll_hardware(&mut self) {
        let Ok(hw) = self.hw_rx.try_recv() else { return };
        *self.shared.hw.lock().unwrap() = Some(hw.clone());
        let ram = format!("{:.0} GB RAM ({:.0} GB free)", hw.ram_total_gb, hw.ram_free_gb);
        self.logf(
            "head",
            format!(
                "Prism {}  ·  {} ({} threads)  ·  {ram}",
                short_version(),
                hw.cpu_name,
                hw.cpu_threads
            ),
        );
        if !hw.gpu_name.is_empty() {
            let vram = if hw.vram_gb > 0.0 {
                format!("  ·  {:.0} GB VRAM", hw.vram_gb)
            } else {
                String::new()
            };
            let drv = if hw.gpu_driver.is_empty() {
                String::new()
            } else {
                format!("  ·  driver {}", hw.gpu_driver)
            };
            self.logf("head", format!("GPU  {}{drv}{vram}", hw.gpu_name));
        }
        let chain = hw.chain("auto");
        if let Some(p) = chain.first() {
            let pipe = if hw.cuda && p.vendor == "nvidia" {
                "  ·  zero-copy CUDA pipeline (NVDEC → NVENC)"
            } else {
                ""
            };
            self.logf(
                "head",
                format!("Video  {} ({}){pipe}", p.label, if p.ten_bit { "10-bit" } else { "8-bit" }),
            );
            let others: Vec<&str> = chain.iter().skip(1).take(3).map(|e| e.name.as_str()).collect();
            if !others.is_empty() {
                self.logf("muted", format!("Fallbacks: {}", others.join(", ")));
            }
        } else if hw.ffmpeg.is_some() {
            self.logf("warn", "FFmpeg found but no working video encoder; videos will fail.");
        }
        match &hw.ffmpeg {
            Some(p) => {
                let cache = if hw.cached { "  ·  encoder test cached" } else { "" };
                self.logf("muted", format!("FFmpeg {}  ·  {}{cache}", hw.ffmpeg_version, p.display()));
            }
            None => self.logf(
                "error",
                "FFmpeg not found and download failed. Images still work; install FFmpeg for videos.",
            ),
        }
        let heic = if hw.ffmpeg.is_some() { " · HEIC in" } else { "" };
        self.logf(
            "muted",
            format!("Images  WebP · AVIF · JPEG · JPEG XL{heic}  ·  {} parallel workers", hw.cpu_threads),
        );
        self.hw = Some(hw);
        if self.session.is_none() {
            self.status = ("Ready".into(), "Pick a source and destination, then press Start.".into());
        }
        if self.watch_auto && Path::new(&self.watch_dir).is_dir() && !self.watch_out.is_empty() {
            let (w, o) = (self.watch_dir.clone(), self.watch_out.clone());
            self.start_watch(&w, &o);
        }
    }

    fn settings_changed(&mut self) {
        *self.shared.settings.lock().unwrap() = self.s.clone();
        self.save_at = Some(Instant::now() + Duration::from_millis(600));
    }

    fn save_now(&mut self) {
        self.save_at = None;
        if self.shot.is_some() {
            return; // screenshot test runs never touch settings
        }
        self.config.insert("watch_path".into(), self.watch_dir.clone().into());
        self.config.insert("output_path".into(), self.watch_out.clone().into());
        self.config.insert("autostart".into(), self.watch_auto.into());
        if let Err(e) = save_config(&mut self.config, &self.s) {
            self.logf("warn", format!("Could not save settings: {e}"));
        }
    }

    // ------------------------------------------------------------- session --

    fn validate(&self, s: &Settings) -> Option<&'static str> {
        if !s.images && !s.videos {
            return Some("Turn on Images and/or Videos first.");
        }
        if s.input_dir.is_empty() || !Path::new(&s.input_dir).is_dir() {
            return Some("The source folder doesn't exist.");
        }
        if s.output_dir.is_empty() {
            return Some("Choose a destination folder.");
        }
        let src = norm_key(&absolute(Path::new(&s.input_dir)));
        let dst = norm_key(&absolute(Path::new(&s.output_dir)));
        let sep = if cfg!(windows) { "\\" } else { "/" };
        if src == dst {
            return Some("Source and destination must be different folders.");
        }
        if src.starts_with(&format!("{dst}{sep}")) {
            return Some("The source folder can't be inside the destination folder.");
        }
        None
    }

    fn start(&mut self) {
        if self.running() || self.hw.is_none() {
            return;
        }
        let mut s = self.s.clone();
        s.input_dir = s.input_dir.trim().to_string();
        s.output_dir = s.output_dir.trim().to_string();
        if let Some(problem) = self.validate(&s) {
            self.modal = Some(Modal::Message("Can't start yet".into(), problem.into()));
            return;
        }
        if let Err(e) = std::fs::create_dir_all(&s.output_dir) {
            self.modal = Some(Modal::Message(
                "Can't start".into(),
                format!("Cannot create the destination folder:\n{e}"),
            ));
            return;
        }
        if s.videos && self.hw.as_ref().map(|h| h.encoders.is_empty()).unwrap_or(true) {
            self.modal = Some(Modal::ConfirmImagesOnly(Box::new(s)));
            return;
        }
        self.launch(s);
    }

    fn launch(&mut self, s: Settings) {
        let Some(hw) = self.hw.clone() else { return };
        self.finish_handled = false;
        self.stopping = false;
        self.logf("head", format!("Session started  ·  {}  →  {}", s.input_dir, s.output_dir));
        let sess = Session::new(s, hw, self.history_path.clone(), self.log.clone());
        let runner = sess.clone();
        std::thread::Builder::new()
            .name("prism-session".into())
            .spawn(move || {
                runner.run();
            })
            .ok();
        self.session = Some(sess);
        self.shared.batch_running.store(true, Ordering::SeqCst);
        platform::keep_awake(true);
        self.taskbar.set(TaskbarState::Indeterminate, 0);
        self.status = ("Starting".into(), String::new());
    }

    fn toggle_pause(&mut self) {
        let Some(sess) = self.session.clone() else { return };
        if sess.finished() {
            return;
        }
        if sess.ctl.paused() {
            sess.ctl.resume();
            self.logf("info", "Resumed.");
        } else {
            sess.ctl.pause();
            self.logf("info", "Paused. Every encoder process is suspended until you resume.");
        }
    }

    fn stop(&mut self) {
        let Some(sess) = self.session.clone() else { return };
        if sess.finished() {
            return;
        }
        sess.ctl.cancel();
        self.stopping = true;
        self.taskbar.set(TaskbarState::Error, (self.last_snap.fraction * 1000.0) as u64);
        self.logf("warn", "Stopping: killing encoders and discarding partial files…");
    }

    fn tick_session(&mut self) {
        let Some(sess) = self.session.clone() else { return };
        let snap = sess.snapshot();
        let phase = snap.phase.as_str();
        let (title, sub) = if snap.paused {
            ("Paused".to_string(), "Encoders suspended. Press Resume to continue.".to_string())
        } else {
            match phase {
                "scanning" => ("Scanning".into(), snap.detail.clone()),
                "indexing" => ("Fingerprinting".into(), snap.detail.clone()),
                "planning" => ("Planning".into(), String::new()),
                "compressing" => (
                    "Compressing".into(),
                    format!("{} of {} files", fmt_count(snap.done), fmt_count(snap.total)),
                ),
                "done" => ("Finishing".into(), String::new()),
                _ => ("Starting".into(), String::new()),
            }
        };
        if !snap.finished {
            self.status = (if self.stopping { "Stopping…".into() } else { title }, sub);
            if phase == "compressing" && snap.total > 0 && !self.stopping {
                let st = if snap.paused { TaskbarState::Paused } else { TaskbarState::Normal };
                self.taskbar.set(st, (snap.fraction * 1000.0) as u64);
            }
        }
        let finished = snap.finished;
        self.last_snap = snap;
        if finished && !self.finish_handled {
            self.finish_session();
        }
    }

    fn finish_session(&mut self) {
        self.finish_handled = true;
        let Some(sess) = self.session.clone() else { return };
        self.shared.batch_running.store(false, Ordering::SeqCst);
        platform::keep_awake(false);
        self.taskbar.set(TaskbarState::None, 0);
        let snap = &self.last_snap;
        let outcome = sess.outcome();
        let saved = snap.bytes_in.saturating_sub(snap.bytes_out);
        let summary = format!(
            "{} compressed  ·  {} skipped  ·  {} failed  ·  {} saved  ·  {}",
            fmt_count(snap.compressed),
            fmt_count(snap.skipped),
            fmt_count(snap.failed),
            fmt_bytes(saved as f64),
            fmt_duration(snap.elapsed)
        );
        let title = match outcome.as_str() {
            "completed" => "Complete",
            "cancelled" => "Stopped",
            "empty" => "Nothing to do",
            "error" => "Stopped by an error",
            _ => "Finished",
        };
        let sub = if outcome == "empty" {
            "No matching images or videos in the source folder.".to_string()
        } else {
            summary.clone()
        };
        self.status = (title.into(), sub);
        self.logf(
            if outcome == "completed" { "head" } else { "warn" },
            format!("Session {}  ·  {summary}", title.to_lowercase()),
        );
        platform::flash(self.hwnd);
        if self.shutdown_after && outcome == "completed" {
            self.shutdown_after = false;
            if platform::schedule_shutdown(60) {
                self.logf("warn", "Shutting down in 60 s (cancel in the dialog).");
                self.modal = Some(Modal::Shutdown(Instant::now() + Duration::from_secs(60)));
            } else {
                self.logf("error", "Could not schedule a shutdown.");
            }
        }
        self.stopping = false;
    }

    // --------------------------------------------------------------- watch --

    fn start_watch(&mut self, w: &str, o: &str) {
        self.stop_watch(false);
        match WatchService::start(
            Path::new(w),
            Path::new(o),
            self.shared.clone(),
            self.history_path.clone(),
            self.log.clone(),
        ) {
            Ok(svc) => {
                self.logf("info", format!("Watching {w}  →  {o}"));
                self.watch = Some(svc);
            }
            Err(e) => self.logf("error", format!("Could not watch {w}: {e}")),
        }
    }

    fn stop_watch(&mut self, announce: bool) {
        if let Some(w) = self.watch.take() {
            w.stop();
            if announce {
                self.logf("info", "Watch folder stopped.");
            }
        }
    }

    // -------------------------------------------------------------- layout --

    fn header(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.set_height(44.0);
            if let Some(logo) = &self.logo {
                ui.add(egui::Image::new((logo.id(), vec2(30.0, 30.0))));
                ui.add_space(4.0);
            }
            text(ui, "Prism", fb(22.0), TEXT);
            ui.add_space(6.0);
            ui.vertical(|ui| {
                ui.add_space(14.0);
                text(ui, format!("v{}", short_version()), f(11.5), TEXT_3);
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                match &self.hw {
                    None => {
                        chip(ui, "FFmpeg", "detecting…", BLUE);
                        chip(ui, "Encoder", "detecting…", BLUE);
                        chip(ui, "GPU", "detecting…", BLUE);
                    }
                    Some(hw) => {
                        let ff = hw.ffmpeg_version.split('-').next().unwrap_or("").to_string();
                        if hw.ffmpeg.is_some() {
                            chip(ui, "FFmpeg", &ff, GREEN);
                        } else {
                            chip(ui, "FFmpeg", "missing", RED);
                        }
                        match hw.chain("auto").first() {
                            Some(p) => chip(ui, "Encoder", &p.label.replace(" · ", " "), if p.is_gpu() { GREEN } else { AMBER }),
                            None => chip(ui, "Encoder", "unavailable", RED),
                        }
                        let gpu = hw.gpu_name.replace("NVIDIA GeForce ", "").replace("NVIDIA ", "");
                        if gpu.is_empty() {
                            chip(ui, "GPU", "none", TEXT_3);
                        } else {
                            chip(ui, "GPU", &gpu, GREEN);
                        }
                    }
                }
            });
        });
    }

    fn section_header(ui: &mut Ui, title: &str, subtitle: Option<&str>, switch_on: Option<&mut bool>) -> bool {
        let mut changed = false;
        let w = ui.available_width();
        ui.horizontal(|ui| {
            ui.set_width(w);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                text(ui, title, fb(15.0), TEXT);
                if let Some(s) = subtitle {
                    text(ui, s, f(12.5), TEXT_3);
                }
            });
            if let Some(on) = switch_on {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    changed = switch(ui, on).changed();
                });
            }
        });
        changed
    }

    fn path_row(ui: &mut Ui, label: &str, value: &mut String, dialog_title: &str) -> bool {
        let mut changed = false;
        field_label(ui, label);
        ui.add_space(5.0);
        let w = ui.available_width();
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            let edit = egui::TextEdit::singleline(value)
                .hint_text(egui::RichText::new("Choose a folder…").color(TEXT_3))
                .font(f(12.5))
                .text_color(TEXT)
                .background_color(FIELD)
                .margin(Margin::symmetric(10, 9))
                .desired_width(w - 92.0);
            if ui.add(edit).changed() {
                changed = true;
            }
            if button(ui, "Browse", Btn::Field, 84.0, 36.0, ui.is_enabled()).clicked() {
                let mut dlg = rfd::FileDialog::new().set_title(dialog_title);
                if Path::new(value.as_str()).is_dir() {
                    dlg = dlg.set_directory(value.as_str());
                }
                if let Some(p) = dlg.pick_folder() {
                    *value = p.display().to_string();
                    changed = true;
                }
            }
        });
        changed
    }

    fn settings_panel(&mut self, ui: &mut Ui) {
        let running = self.running();
        let mut changed = false;
        ui.spacing_mut().item_spacing.y = 0.0;

        // Folders
        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.add_enabled_ui(!running, |ui| {
                Self::section_header(ui, "Folders", Some("Originals are never modified or deleted."), None);
                ui.add_space(14.0);
                changed |= Self::path_row(ui, "Source", &mut self.s.input_dir, "Choose the folder to compress");
                ui.add_space(12.0);
                changed |= Self::path_row(ui, "Destination", &mut self.s.output_dir, "Choose where compressed files go");
            });
        });
        ui.add_space(14.0);

        // Images
        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.add_enabled_ui(!running, |ui| {
                changed |= Self::section_header(ui, "Images", None, Some(&mut self.s.images));
                ui.add_space(10.0);
                field_label(ui, "Format");
                ui.add_space(6.0);
                changed |= segmented(
                    ui,
                    &mut self.s.img_format,
                    &[
                        ("WebP", "webp".to_string()),
                        ("AVIF", "avif".to_string()),
                        ("JPEG XL", "jxl".to_string()),
                        ("JPEG", "jpeg".to_string()),
                        ("Original", "original".to_string()),
                    ],
                );
                ui.add_space(5.0);
                hint(ui, image_format_hint(&self.s.img_format));
                ui.add_space(14.0);
                changed |= slider_row(
                    ui,
                    "Quality",
                    &mut self.s.img_quality,
                    30,
                    95,
                    &describe_image_quality,
                    Some("Applied exactly as set. 75–85 is visually lossless for most photos."),
                );
                ui.add_space(14.0);
                field_label(ui, "Max resolution");
                ui.add_space(6.0);
                changed |= segmented(ui, &mut self.s.img_max_dim, &[("Original", 0), ("4K", 3840), ("1440p", 2560), ("1080p", 1920)]);
                ui.add_space(14.0);
                changed |= toggle_row(
                    ui,
                    "Quality guard",
                    Some("Scores every result against the original (SSIM on its most detailed areas) and re-encodes higher if fine detail was lost."),
                    &mut self.s.quality_guard,
                );
            });
        });
        ui.add_space(14.0);

        // Videos
        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.add_enabled_ui(!running, |ui| {
                changed |= Self::section_header(ui, "Videos", None, Some(&mut self.s.videos));
                ui.add_space(10.0);
                field_label(ui, "Codec");
                ui.add_space(6.0);
                changed |= segmented(
                    ui,
                    &mut self.s.vid_codec,
                    &[
                        ("Auto", "auto".to_string()),
                        ("AV1", "av1".to_string()),
                        ("HEVC", "hevc".to_string()),
                        ("H.264", "h264".to_string()),
                    ],
                );
                ui.add_space(5.0);
                let (hint_text, color) = self.codec_hint();
                ui.add(
                    egui::Label::new(egui::RichText::new(hint_text).font(f(11.5)).color(color))
                        .wrap()
                        .selectable(false),
                );
                ui.add_space(14.0);
                changed |= slider_row(
                    ui,
                    "Quality (CQ)",
                    &mut self.s.vid_quality,
                    18,
                    40,
                    &describe_video_quality,
                    Some("Lower = better. Constant quality: bitrate follows the content, no caps. Default 28."),
                );
                ui.add_space(14.0);
                field_label(ui, "Max resolution");
                ui.add_space(6.0);
                changed |= segmented(
                    ui,
                    &mut self.s.vid_max_height,
                    &[("Original", 0), ("4K", 2160), ("1440p", 1440), ("1080p", 1080), ("720p", 720)],
                );
                ui.add_space(14.0);
                changed |= toggle_row(
                    ui,
                    "Limit to 30 fps",
                    Some("Drops whole frames only (60→30, 50→25) so motion stays smooth."),
                    &mut self.s.vid_fps_cap,
                );
                ui.add_space(14.0);
                changed |= slider_row(
                    ui,
                    "Parallel videos",
                    &mut self.s.vid_jobs,
                    1,
                    8,
                    &|n| if n > 1 { "GPU sessions".into() } else { "one at a time".into() },
                    None,
                );
            });
        });
        ui.add_space(14.0);

        // Behaviour
        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            Self::section_header(ui, "Behaviour", None, None);
            ui.add_space(4.0);
            ui.add_enabled_ui(!running, |ui| {
                let rows: [(&str, Option<&str>, &mut bool); 7] = [
                    (
                        "Preserve metadata",
                        Some("EXIF, GPS, XMP, chapters and file dates. Colour profiles are always kept."),
                        &mut self.s.preserve_metadata,
                    ),
                    ("Scan subfolders", None, &mut self.s.scan_subfolders),
                    (
                        "Add content hash to names",
                        Some("photo_1a2b3c4d.webp: unique names, safe re-runs."),
                        &mut self.s.append_hash,
                    ),
                    (
                        "Copy originals that can't shrink",
                        Some("So the destination always holds a complete set."),
                        &mut self.s.copy_on_skip,
                    ),
                    ("Move originals to PROCESSED", None, &mut self.s.move_processed),
                    ("Move failures to FAILED", None, &mut self.s.move_failed),
                    (
                        "Re-compress everything",
                        Some("Ignore history for this session only."),
                        &mut self.s.overwrite,
                    ),
                ];
                for (title, h, v) in rows {
                    ui.add_space(12.0);
                    changed |= toggle_row(ui, title, h, v);
                }
            });
            ui.add_space(12.0);
            toggle_row(ui, "Shut down when finished", None, &mut self.shutdown_after);
            ui.add_space(18.0);
            let w = ui.available_width();
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                if button(ui, "Reset history", Btn::GhostDanger, (w - 8.0) / 2.0, 30.0, !running).clicked() && !running {
                    self.modal = Some(Modal::ConfirmReset);
                }
                if button(ui, "Watch folder", Btn::Ghost, (w - 8.0) / 2.0, 30.0, true).clicked() {
                    self.modal = Some(Modal::Watch);
                }
            });
        });
        ui.add_space(4.0);
        if changed {
            self.settings_changed();
        }
    }

    fn codec_hint(&self) -> (String, Color32) {
        let Some(hw) = &self.hw else {
            return ("Detecting encoders…".into(), TEXT_3);
        };
        let chain = hw.chain(&self.s.vid_codec);
        let Some(enc) = chain.first() else {
            return ("No working encoder: install FFmpeg to compress videos.".into(), AMBER);
        };
        let pref = self.s.vid_codec.as_str();
        let note = if pref == "auto" || pref == enc.family {
            String::new()
        } else {
            format!(" ({} unavailable)", pref.to_uppercase())
        };
        let depth = if enc.ten_bit { " · 10-bit" } else { "" };
        (
            format!("Uses {}{depth}{note}", enc.label),
            if enc.is_gpu() { TEXT_3 } else { AMBER },
        )
    }

    fn hero(&mut self, ui: &mut Ui) {
        let running = self.running();
        let ready = self.hw.is_some();
        let snap = self.last_snap.clone();
        card_frame()
            .inner_margin(Margin {
                left: 22,
                right: 22,
                top: 20,
                bottom: 22,
            })
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                let w = ui.available_width();
                ui.horizontal(|ui| {
                    ui.set_width(w);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 4.0;
                        text(ui, &self.status.0, fb(19.0), TEXT);
                        text(ui, if self.status.1.is_empty() { " " } else { &self.status.1 }, f(13.0), TEXT_2);
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        let can_stop = running && !self.stopping;
                        if button(ui, "Stop", Btn::Danger, 84.0, 42.0, can_stop).clicked() && can_stop {
                            self.modal = Some(Modal::ConfirmStop);
                        }
                        let paused = self.session.as_ref().map(|s| s.ctl.paused()).unwrap_or(false);
                        if button(ui, if paused { "Resume" } else { "Pause" }, Btn::Secondary, 96.0, 42.0, can_stop).clicked() && can_stop {
                            self.toggle_pause();
                        }
                        let label = if running {
                            "Running"
                        } else if ready {
                            "Start"
                        } else {
                            "Detecting…"
                        };
                        if button(ui, label, Btn::Primary, 128.0, 42.0, ready && !running).clicked() && ready && !running {
                            self.start();
                        }
                    });
                });
                ui.add_space(12.0);
                let compressing = snap.phase == "compressing" || (snap.finished && self.session.is_some());
                let outcome = self
                    .session
                    .as_ref()
                    .filter(|s| s.finished())
                    .map(|s| s.outcome())
                    .unwrap_or_default();
                let frac = if snap.finished && outcome == "completed" && snap.total > 0 {
                    1.0
                } else if compressing {
                    snap.fraction
                } else {
                    0.0
                };
                let pct_text = if self.session.is_none() {
                    "0%".to_string()
                } else if compressing && (snap.total > 0 || !snap.finished) {
                    format!("{:.0}%", frac * 100.0)
                } else {
                    "—".into()
                };
                // Big percentage on the left, elapsed / ETA bottom-right on the same row.
                let (row, _) = ui.allocate_exact_size(vec2(w, 58.0), Sense::hover());
                let p = ui.painter();
                p.text(
                    pos2(row.left() - 2.0, row.bottom()),
                    egui::Align2::LEFT_BOTTOM,
                    pct_text,
                    fb(46.0),
                    TEXT,
                );
                if self.session.is_some() {
                    let mut meta = vec![format!("Elapsed {}", fmt_duration(snap.elapsed))];
                    if let (Some(eta), false) = (snap.eta, snap.finished) {
                        if snap.phase == "compressing" {
                            meta.push(format!("ETA {}", fmt_duration(eta)));
                        }
                    }
                    p.text(
                        pos2(row.right(), row.bottom() - 10.0),
                        egui::Align2::RIGHT_BOTTOM,
                        meta.join("  ·  "),
                        f(12.0),
                        TEXT_3,
                    );
                }
                ui.add_space(8.0);
                progress_bar(ui, frac as f32, 8.0, ACCENT, false);
            });
    }

    fn stats(&mut self, ui: &mut Ui) {
        let snap = &self.last_snap;
        let saved = snap.bytes_in.saturating_sub(snap.bytes_out);
        let ratio = if snap.bytes_in > 0 {
            format!("−{:.0}% on compressed files", saved as f64 / snap.bytes_in as f64 * 100.0)
        } else {
            String::new()
        };
        let tiles: [(&str, String, String, Color32); 4] = [
            (
                "Compressed",
                if self.session.is_some() {
                    fmt_count(snap.compressed)
                } else {
                    "—".into()
                },
                if snap.total > 0 {
                    format!("of {} queued", fmt_count(snap.total))
                } else {
                    String::new()
                },
                TEXT,
            ),
            (
                "Space saved",
                if self.session.is_none() {
                    "—".into()
                } else if saved > 0 {
                    fmt_bytes(saved as f64)
                } else {
                    "0 B".into()
                },
                ratio,
                if saved > 0 { GREEN } else { TEXT },
            ),
            (
                "Skipped",
                if self.session.is_some() {
                    fmt_count(snap.skipped)
                } else {
                    "—".into()
                },
                if self.session.is_some() {
                    "already optimal / done before".into()
                } else {
                    String::new()
                },
                TEXT,
            ),
            (
                "Failed",
                if self.session.is_some() {
                    fmt_count(snap.failed)
                } else {
                    "—".into()
                },
                if snap.failed > 0 {
                    "see Activity for details".into()
                } else {
                    String::new()
                },
                if snap.failed > 0 { RED } else { TEXT },
            ),
        ];
        let w = ui.available_width();
        let gap = 14.0;
        let tw = (w - gap * 3.0) / 4.0;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            for (label, value, sub, color) in tiles {
                ui.allocate_ui_with_layout(vec2(tw, 100.0), Layout::top_down(Align::Min), |ui| {
                    ui.set_width(tw);
                    stat_tile(ui, label, &value, &sub, color);
                });
            }
        });
    }

    fn now_processing(&mut self, ui: &mut Ui) {
        let active = if self.running() {
            self.last_snap.active.clone()
        } else {
            Vec::new()
        };
        card_frame()
            .inner_margin(Margin {
                left: 18,
                right: 12,
                top: 14,
                bottom: 12,
            })
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                let w = ui.available_width();
                ui.horizontal(|ui| {
                    ui.set_width(w - 6.0);
                    text(ui, "Now processing", fb(15.0), TEXT);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if !active.is_empty() {
                            text(ui, format!("{} active", active.len()), f(12.5), TEXT_3);
                        }
                    });
                });
                ui.add_space(8.0);
                let h = 168.0;
                if active.is_empty() {
                    let (r, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
                    ui.painter().text(
                        r.center(),
                        egui::Align2::CENTER_CENTER,
                        "Active files show up here while compressing.",
                        f(12.5),
                        TEXT_3,
                    );
                    return;
                }
                egui::ScrollArea::vertical()
                    .id_salt("jobs")
                    .max_height(h)
                    .min_scrolled_height(h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 6.0;
                        for a in &active {
                            job_row(ui, a);
                        }
                    });
            });
    }

    fn activity(&mut self, ui: &mut Ui) {
        card_frame()
            .inner_margin(Margin {
                left: 18,
                right: 12,
                top: 14,
                bottom: 12,
            })
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.set_height(ui.available_height());
                let w = ui.available_width();
                ui.horizontal(|ui| {
                    ui.set_width(w - 6.0);
                    text(ui, "Activity", fb(15.0), TEXT);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        if button(ui, "Clear", Btn::Ghost, 64.0, 30.0, true).clicked() {
                            self.logs.clear();
                        }
                        if button(ui, "Open logs", Btn::Ghost, 90.0, 30.0, true).clicked() {
                            open_path(&app_data_dir().join("logs"));
                        }
                    });
                });
                ui.add_space(8.0);
                self.log_view(ui);
            });
    }

    fn log_view(&mut self, ui: &mut Ui) {
        let width = (ui.available_width() - 8.0).max(100.0);
        let font = mono(12.5);
        for line in self.logs.iter_mut() {
            if line.galley.as_ref().map(|(w, _)| (*w - width).abs() > 0.5).unwrap_or(true) {
                let (badge, color) = level_style(&line.level);
                let msg_color = match line.level.as_str() {
                    "error" => RED,
                    "head" => TEXT,
                    _ => TEXT_2,
                };
                let mut job = egui::text::LayoutJob::default();
                job.wrap.max_width = width;
                let fmt = |c: Color32| egui::TextFormat {
                    font_id: font.clone(),
                    color: c,
                    ..Default::default()
                };
                job.append(&format!("{}  ", line.time), 0.0, fmt(TEXT_3));
                job.append(&format!("{badge}  "), 0.0, fmt(color));
                job.append(&line.msg, 0.0, fmt(msg_color));
                let g = ui.painter().layout_job(job);
                line.galley = Some((width, g));
            }
        }
        let gap = 3.0;
        let total: f32 = self
            .logs
            .iter()
            .map(|l| l.galley.as_ref().map(|(_, g)| g.size().y).unwrap_or(0.0) + gap)
            .sum();
        egui::ScrollArea::vertical()
            .id_salt("log")
            .stick_to_bottom(true)
            .auto_shrink([false, false])
            .show_viewport(ui, |ui, viewport| {
                let (rect, _) = ui.allocate_exact_size(vec2(width, total.max(viewport.height())), Sense::hover());
                let mut y = 0.0;
                for l in &self.logs {
                    let Some((_, g)) = &l.galley else { continue };
                    let h = g.size().y;
                    if y + h >= viewport.top() && y <= viewport.bottom() {
                        ui.painter().galley(pos2(rect.left(), rect.top() + y), g.clone(), TEXT_2);
                    }
                    y += h + gap;
                }
            });
    }

    // -------------------------------------------------------------- modals --

    fn modal_frame() -> egui::Frame {
        egui::Frame::new()
            .fill(SURFACE)
            .stroke(Stroke::new(1.0, BORDER_HI))
            .corner_radius(R_CARD)
            .inner_margin(Margin::same(22))
    }

    fn modals(&mut self, ctx: &egui::Context) {
        let Some(modal) = self.modal.take() else { return };
        let mut keep = true;
        let mut action: Option<&'static str> = None;
        let resp = egui::Modal::new(Id::unique("prism-modal"))
            .frame(Self::modal_frame())
            .backdrop_color(Color32::from_black_alpha(190))
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                let confirm = |ui: &mut Ui, title: &str, body: &str, yes: &str, yes_kind: Btn, no: &str| -> Option<bool> {
                    ui.set_width(400.0);
                    text(ui, title, fb(17.0), TEXT);
                    ui.add_space(8.0);
                    ui.add(egui::Label::new(egui::RichText::new(body).font(f(13.0)).color(TEXT_2)).wrap());
                    ui.add_space(20.0);
                    let mut r = None;
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        if button(ui, yes, yes_kind, 0.0, 38.0, true).clicked() {
                            r = Some(true);
                        }
                        if !no.is_empty() && button(ui, no, Btn::Secondary, 0.0, 38.0, true).clicked() {
                            r = Some(false);
                        }
                    });
                    r
                };
                match &modal {
                    Modal::Message(t, b) => {
                        if confirm(ui, t, b, "OK", Btn::Primary, "").is_some() {
                            keep = false;
                        }
                    }
                    Modal::ConfirmStop => match confirm(
                        ui,
                        "Stop compression?",
                        "Finished files are kept; anything in progress is discarded.",
                        "Stop",
                        Btn::Danger,
                        "Keep going",
                    ) {
                        Some(true) => {
                            keep = false;
                            action = Some("stop");
                        }
                        Some(false) => keep = false,
                        None => {}
                    },
                    Modal::ConfirmReset => match confirm(
                        ui,
                        "Reset history?",
                        "Prism will forget which files it has already compressed, so the next run processes everything again.",
                        "Reset history",
                        Btn::Danger,
                        "Cancel",
                    ) {
                        Some(true) => {
                            keep = false;
                            action = Some("reset");
                        }
                        Some(false) => keep = false,
                        None => {}
                    },
                    Modal::ConfirmQuit => match confirm(
                        ui,
                        "Quit Prism?",
                        "Compression is running. Stop it and quit?",
                        "Stop and quit",
                        Btn::Danger,
                        "Cancel",
                    ) {
                        Some(true) => {
                            keep = false;
                            action = Some("quit");
                        }
                        Some(false) => keep = false,
                        None => {}
                    },
                    Modal::ConfirmImagesOnly(_) => match confirm(
                        ui,
                        "No video encoder",
                        "No working video encoder was found, so videos will fail.\n\nContinue with images only?",
                        "Images only",
                        Btn::Primary,
                        "Cancel",
                    ) {
                        Some(true) => {
                            keep = false;
                            action = Some("images-only");
                        }
                        Some(false) => keep = false,
                        None => {}
                    },
                    Modal::Watch => {
                        if self.watch_dialog(ui) {
                            keep = false;
                        }
                    }
                    Modal::Shutdown(deadline) => {
                        ui.set_width(380.0);
                        ui.vertical_centered(|ui| {
                            text(ui, "Compression finished", fb(18.0), TEXT);
                            ui.add_space(6.0);
                            let left = deadline.saturating_duration_since(Instant::now()).as_secs();
                            text(ui, format!("This computer shuts down in {left} s."), f(13.5), TEXT_2);
                            ui.add_space(18.0);
                            if button(ui, "Cancel shutdown", Btn::Primary, 180.0, 40.0, true).clicked() {
                                keep = false;
                                action = Some("abort-shutdown");
                            }
                        });
                        ctx.request_repaint_after(Duration::from_millis(500));
                    }
                }
            });
        if resp.should_close() {
            match modal {
                Modal::Shutdown(_) => action = Some("abort-shutdown"),
                Modal::Watch => self.save_now(),
                _ => {}
            }
            keep = false;
        }
        match action {
            Some("stop") => self.stop(),
            Some("reset") => match History::open(&self.history_path).map(|h| h.clear()) {
                Ok(true) => self.logf("info", "History reset."),
                _ => self.logf("error", "Could not reset history (database locked?)."),
            },
            Some("quit") => {
                if let Some(s) = &self.session {
                    s.ctl.cancel();
                    let t = Instant::now();
                    while !s.finished() && t.elapsed() < Duration::from_secs(8) {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
                self.allow_close = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            Some("images-only") => {
                if let Modal::ConfirmImagesOnly(s) = &modal {
                    let mut s = (**s).clone();
                    s.videos = false;
                    self.launch(s);
                }
            }
            Some("abort-shutdown") => {
                platform::abort_shutdown();
                self.logf("info", "Shutdown cancelled.");
            }
            _ => {}
        }
        if keep && self.modal.is_none() {
            self.modal = Some(modal);
        }
    }

    /// Returns true when the dialog should close.
    fn watch_dialog(&mut self, ui: &mut Ui) -> bool {
        ui.set_width(500.0);
        let mut close = false;
        ui.horizontal(|ui| {
            ui.set_width(500.0);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                text(ui, "Watch folder", fb(17.0), TEXT);
                text(
                    ui,
                    "New files are compressed automatically once they finish copying.",
                    f(12.5),
                    TEXT_3,
                );
            });
            ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                if button(ui, "✕", Btn::Ghost, 30.0, 30.0, true).clicked() {
                    close = true;
                }
            });
        });
        ui.add_space(16.0);
        let mut changed = Self::path_row(ui, "Watch", &mut self.watch_dir, "Choose the folder to watch");
        ui.add_space(12.0);
        changed |= Self::path_row(ui, "Destination", &mut self.watch_out, "Choose where compressed files go");
        ui.add_space(14.0);
        changed |= toggle_row(
            ui,
            "Start automatically with Prism",
            Some("Uses the current image and video settings."),
            &mut self.watch_auto,
        );
        ui.add_space(18.0);
        let on = self.watch.as_ref().map(|w| w.alive()).unwrap_or(false);
        ui.horizontal(|ui| {
            ui.set_width(500.0);
            if on {
                text(ui, "● Watching", f(13.0), GREEN);
            } else {
                text(ui, "Not running", f(13.0), TEXT_3);
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let label = if on { "Stop" } else { "Start" };
                if button(ui, label, if on { Btn::Secondary } else { Btn::Primary }, 120.0, 38.0, true).clicked() {
                    if on {
                        self.stop_watch(true);
                    } else {
                        let (w, o) = (self.watch_dir.trim().to_string(), self.watch_out.trim().to_string());
                        let err = if !Path::new(&w).is_dir() {
                            Some("Choose an existing folder to watch.")
                        } else if o.is_empty() {
                            Some("Choose a destination folder.")
                        } else if norm_key(&absolute(Path::new(&w))) == norm_key(&absolute(Path::new(&o))) {
                            Some("Watch and destination folders must differ.")
                        } else {
                            None
                        };
                        match err {
                            Some(e) => self.logf("error", format!("Watch folder: {e}")),
                            None => {
                                let _ = std::fs::create_dir_all(&o);
                                self.save_now();
                                self.start_watch(&w, &o);
                            }
                        }
                    }
                }
            });
        });
        if changed {
            self.save_at = Some(Instant::now() + Duration::from_millis(600));
        }
        if close {
            self.save_now();
        }
        close
    }
}

fn job_row(ui: &mut Ui, a: &crate::session::ActiveItem) {
    let video = a.kind == "video";
    let w = ui.available_width() - 6.0;
    let (rect, _) = ui.allocate_exact_size(vec2(w, 64.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, 12.0, RAISED);
    let badge = Rect::from_min_size(pos2(rect.left() + 12.0, rect.center().y - 11.0), vec2(38.0, 22.0));
    p.rect_filled(badge, 6.0, if video { ACCENT_SOFT } else { BLUE_SOFT });
    p.text(
        badge.center(),
        egui::Align2::CENTER_CENTER,
        if video { "VID" } else { "IMG" },
        fb(10.5),
        if video { ACCENT } else { BLUE },
    );
    let x = badge.right() + 12.0;
    let right = rect.right() - 14.0;
    p.text(
        pos2(x, rect.top() + 11.0),
        egui::Align2::LEFT_TOP,
        ellipsize(&a.name, 64),
        f(12.5),
        TEXT,
    );
    let detail = if video {
        let pct = format!("{:.0}%", a.pct * 100.0);
        p.text(pos2(right, rect.top() + 11.0), egui::Align2::RIGHT_TOP, pct, f(12.5), TEXT_2);
        let mut bits: Vec<String> = vec![a.encoder.clone(), a.mode.clone()];
        if let Ok(fps) = a.fps.trim().parse::<f64>() {
            if fps > 0.0 {
                bits.push(format!("{fps:.0} fps"));
            }
        }
        if let Ok(sp) = a.speed.trim().trim_end_matches('x').parse::<f64>() {
            if sp >= 0.1 {
                bits.push(format!("{sp:.1}× realtime"));
            }
        }
        let s: Vec<String> = bits.into_iter().filter(|b| !b.is_empty()).collect();
        if s.is_empty() {
            "Starting…".to_string()
        } else {
            s.join("  ·  ")
        }
    } else {
        format!("Encoding · {}", fmt_bytes(a.size as f64))
    };
    p.text(pos2(x, rect.top() + 30.0), egui::Align2::LEFT_TOP, detail, f(11.5), TEXT_3);
    let bar = Rect::from_min_max(pos2(x, rect.bottom() - 12.0), pos2(right, rect.bottom() - 8.0));
    p.rect_filled(bar, 2.0, BORDER);
    if video {
        if a.pct > 0.0 {
            p.rect_filled(
                Rect::from_min_max(bar.min, pos2(bar.left() + bar.width() * a.pct as f32, bar.bottom())),
                2.0,
                ACCENT,
            );
        }
    } else {
        let t = (ui.input(|i| i.time) * 0.8 + a.key as f64 * 0.37).fract() as f32;
        let seg = bar.width() * 0.3;
        let x0 = bar.left() - seg + (bar.width() + seg) * t;
        let r2 = Rect::from_min_max(pos2(x0.max(bar.left()), bar.top()), pos2((x0 + seg).min(bar.right()), bar.bottom()));
        if r2.width() > 0.0 {
            p.rect_filled(r2, 2.0, BLUE);
        }
    }
}

fn prune_logs(dir: &Path) {
    let cutoff = std::time::SystemTime::now() - Duration::from_secs(14 * 86400);
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with("prism-") && e.metadata().and_then(|m| m.modified()).map(|t| t < cutoff).unwrap_or(false) {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll_hardware();
        self.drain_logs();
        self.tick_session();
        if self.save_at.map(|t| Instant::now() >= t).unwrap_or(false) {
            self.save_now();
        }
        if ctx.input(|i| i.viewport().close_requested()) && !self.allow_close && self.running() && self.shot.is_none() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.modal = Some(Modal::ConfirmQuit);
        }

        egui::CentralPanel::no_frame().show(ui, |ui| {
            egui::Frame::new()
                .fill(BG)
                .inner_margin(Margin {
                    left: 20,
                    right: 20,
                    top: 12,
                    bottom: 20,
                })
                .show(ui, |ui| {
                    ui.set_min_size(ui.available_size());
                    ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
                    egui::Frame::new()
                        .inner_margin(Margin {
                            left: 4,
                            right: 4,
                            top: 0,
                            bottom: 0,
                        })
                        .show(ui, |ui| self.header(ui));
                    ui.add_space(12.0);
                    let avail = ui.available_size();
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing = vec2(16.0, 0.0);
                        ui.allocate_ui_with_layout(vec2(416.0, avail.y), Layout::top_down(Align::Min), |ui| {
                            ui.set_min_height(avail.y);
                            egui::ScrollArea::vertical()
                                .id_salt("settings")
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    egui::Frame::new()
                                        .inner_margin(Margin {
                                            left: 0,
                                            right: 10,
                                            top: 0,
                                            bottom: 0,
                                        })
                                        .show(ui, |ui| {
                                            ui.set_width(406.0);
                                            self.settings_panel(ui);
                                        });
                                });
                        });
                        let dash_w = ui.available_width();
                        ui.allocate_ui_with_layout(vec2(dash_w, avail.y), Layout::top_down(Align::Min), |ui| {
                            ui.set_width(dash_w);
                            ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
                            self.hero(ui);
                            ui.add_space(14.0);
                            self.stats(ui);
                            ui.add_space(14.0);
                            self.now_processing(ui);
                            ui.add_space(14.0);
                            self.activity(ui);
                        });
                    });
                });
        });
        self.modals(&ctx);
        self.screenshot(&ctx);

        if self.running() {
            let fast = self.last_snap.active.iter().any(|a| a.kind == "image");
            ctx.request_repaint_after(Duration::from_millis(if fast { 50 } else { 250 }));
        }
        if !self.running() && self.session.is_some() && !self.finish_handled {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if let Some(s) = &self.session {
            s.ctl.cancel();
        }
        self.stop_watch(false);
        self.save_now();
        platform::keep_awake(false);
        self.drain_logs();
        let _ = write_config;
    }
}
