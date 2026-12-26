//! One batch run: scan → fingerprint → plan → compress. GUI-agnostic; the UI polls `snapshot()`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::control::Control;
use crate::history::{History, file_fingerprint};
use crate::hw::{Hardware, LogFn};
use crate::jobs::{Job, JobResult, TEMP_PREFIX, skip_result};
use crate::settings::Settings;
use crate::util::{absolute, ext_lower, file_name, fmt_bytes, norm_key, stem};
use crate::video::{VideoProgress, compress_video};
use crate::workers::{PoolEvent, run_pool};

pub const IMAGE_EXTS: [&str; 14] = [
    ".jpg", ".jpeg", ".jpe", ".jfif", ".png", ".bmp", ".gif", ".tif", ".tiff", ".webp", ".heic", ".heif", ".avif", ".jxl",
];
pub const VIDEO_EXTS: [&str; 14] = [
    ".mp4", ".mkv", ".mov", ".avi", ".flv", ".webm", ".mts", ".m2ts", ".ts", ".m4v", ".wmv", ".3gp", ".mpg", ".mpeg",
];
pub const MIN_IMAGE_BYTES: u64 = 5 * 1024;
pub const MIN_VIDEO_BYTES: u64 = 50 * 1024;
pub const SKIP_DIRS: [&str; 2] = ["PROCESSED", "FAILED"];
/// Skip reasons that will not change on a rerun with identical settings.
pub const STABLE_SKIPS: [&str; 5] = ["not_smaller", "multipage", "too_large", "no_video", "quality"];

pub fn is_temp_name(name: &str) -> bool {
    // ~prism_<32 hex>.tmp[.ext]
    let Some(rest) = name.strip_prefix(TEMP_PREFIX) else { return false };
    rest.len() >= 36 && rest[..32].chars().all(|c| c.is_ascii_hexdigit()) && rest[32..].starts_with(".tmp")
}

pub fn kind_of(path: &Path) -> Option<&'static str> {
    let ext = ext_lower(path);
    if IMAGE_EXTS.contains(&ext.as_str()) {
        Some("image")
    } else if VIDEO_EXTS.contains(&ext.as_str()) {
        Some("video")
    } else {
        None
    }
}

/// Move a source file into <its folder>/<folder>, never overwriting anything.
pub fn move_original(path: &Path, folder: &str, log: &LogFn) -> bool {
    if !path.exists() {
        return false;
    }
    let dir = path.parent().unwrap_or(Path::new(".")).join(folder);
    let _ = std::fs::create_dir_all(&dir);
    let (base, ext) = (
        stem(path),
        path.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default(),
    );
    let mut dest = dir.join(format!("{base}{ext}"));
    let mut n = 1;
    while dest.exists() {
        dest = dir.join(format!("{base} ({n}){ext}"));
        n += 1;
    }
    for _ in 0..8 {
        if std::fs::rename(path, &dest).is_ok() {
            return true;
        }
        if std::fs::copy(path, &dest).is_ok() && std::fs::remove_file(path).is_ok() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    log("warn", format!("Could not move {} to {folder} (file in use?)", file_name(path)));
    false
}

#[derive(Clone, Debug, Default)]
pub struct ActiveItem {
    pub key: u64,
    pub name: String,
    pub kind: &'static str,
    pub size: u64,
    pub pct: f64,
    pub fps: String,
    pub speed: String,
    pub encoder: String,
    pub mode: String,
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub phase: String,
    pub detail: String,
    pub fraction: f64,
    pub eta: Option<f64>,
    pub total: usize,
    pub done: usize,
    pub compressed: usize,
    pub skipped: usize,
    pub failed: usize,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub elapsed: f64,
    pub active: Vec<ActiveItem>,
    pub paused: bool,
    pub finished: bool,
}

#[derive(Default)]
struct State {
    phase: String,
    detail: String,
    total_files: usize,
    total_bytes: u64,
    done_files: usize,
    done_bytes: u64,
    compressed: usize,
    skipped: usize,
    failed: usize,
    bytes_in: u64,
    bytes_out: u64,
    active_videos: HashMap<u64, ActiveItem>,
    active_images: HashMap<usize, ActiveItem>,
    compress_started: Option<Instant>,
    outcome: String,
}

pub struct Session {
    pub s: Settings,
    pub hw: Hardware,
    history_path: PathBuf,
    log: LogFn,
    pub ctl: Arc<Control>,
    state: Mutex<State>,
    started: Instant,
    finished: AtomicBool,
}

struct Scanned {
    path: PathBuf,
    name: String,
    rel: PathBuf,
    kind: &'static str,
    size: u64,
    mtime_ns: i64,
    fp: Option<String>,
    error: String,
}

impl Session {
    pub fn new(s: Settings, hw: Hardware, history_path: PathBuf, log: LogFn) -> Arc<Self> {
        Arc::new(Self {
            s,
            hw,
            history_path,
            log,
            ctl: Arc::new(Control::new()),
            state: Mutex::new(State {
                phase: "starting".into(),
                ..Default::default()
            }),
            started: Instant::now(),
            finished: AtomicBool::new(false),
        })
    }

    pub fn finished(&self) -> bool {
        self.finished.load(Ordering::SeqCst)
    }

    pub fn outcome(&self) -> String {
        self.state.lock().unwrap().outcome.clone()
    }

    fn set_phase(&self, p: &str) {
        self.state.lock().unwrap().phase = p.into();
    }

    fn set_detail(&self, d: String) {
        self.state.lock().unwrap().detail = d;
    }

    pub fn snapshot(&self) -> Snapshot {
        let st = self.state.lock().unwrap();
        let mut active: Vec<ActiveItem> = st.active_videos.values().cloned().collect();
        active.sort_by_key(|a| a.key);
        let mut imgs: Vec<ActiveItem> = st.active_images.values().cloned().collect();
        imgs.sort_by_key(|a| a.key);
        active.extend(imgs.into_iter().take(12));
        let partial: f64 = st.active_videos.values().map(|v| v.size as f64 * v.pct).sum();
        let frac = if st.total_bytes > 0 {
            (st.done_bytes as f64 + partial) / st.total_bytes as f64
        } else {
            0.0
        };
        let paused = self.ctl.paused();
        let eta = match st.compress_started {
            Some(t) if frac > 0.01 && !paused => Some(t.elapsed().as_secs_f64() * (1.0 - frac) / frac),
            _ => None,
        };
        Snapshot {
            phase: st.phase.clone(),
            detail: st.detail.clone(),
            fraction: frac.min(1.0),
            eta,
            total: st.total_files,
            done: st.done_files,
            compressed: st.compressed,
            skipped: st.skipped,
            failed: st.failed,
            bytes_in: st.bytes_in,
            bytes_out: st.bytes_out,
            elapsed: self.started.elapsed().as_secs_f64(),
            active,
            paused,
            finished: self.finished(),
        }
    }

    pub fn run(self: &Arc<Self>) -> String {
        let result = match History::open(&self.history_path) {
            Ok(h) => {
                let h = Arc::new(h);
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.run_inner(&h)));
                if let Err(p) = r {
                    let msg = p
                        .downcast_ref::<String>()
                        .cloned()
                        .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()));
                    (self.log)(
                        "error",
                        format!("Session stopped by an unexpected error: {}", msg.unwrap_or_default()),
                    );
                    self.state.lock().unwrap().outcome = "error".into();
                }
                Ok(())
            }
            Err(e) => {
                (self.log)("error", format!("Could not open the history database: {e}"));
                self.state.lock().unwrap().outcome = "error".into();
                Err(())
            }
        };
        let _ = result;
        {
            let mut st = self.state.lock().unwrap();
            st.phase = "done".into();
            st.active_images.clear();
            st.active_videos.clear();
            if st.outcome.is_empty() {
                st.outcome = if self.ctl.cancelled() {
                    "cancelled".into()
                } else {
                    "completed".into()
                };
            }
        }
        if self.ctl.cancelled() {
            // Workers were killed mid-write: tidy their temp files now rather than next run.
            sweep_temp(&absolute(Path::new(&self.s.output_dir)), &self.log, true);
        }
        self.finished.store(true, Ordering::SeqCst);
        self.outcome()
    }

    fn run_inner(self: &Arc<Self>, history: &Arc<History>) {
        let in_root = absolute(Path::new(&self.s.input_dir));
        let out_root = absolute(Path::new(&self.s.output_dir));
        sweep_temp(&out_root, &self.log, false);

        self.set_phase("scanning");
        let mut files = self.scan(&in_root, &out_root);
        if self.ctl.cancelled() {
            return;
        }
        let n_img = files.iter().filter(|f| f.kind == "image").count();
        let total: u64 = files.iter().map(|f| f.size).sum();
        (self.log)(
            "info",
            format!(
                "Found {n_img} images and {} videos ({}).",
                files.len() - n_img,
                fmt_bytes(total as f64)
            ),
        );
        if files.is_empty() {
            self.state.lock().unwrap().outcome = "empty".into();
            return;
        }

        self.set_phase("indexing");
        self.fingerprint(&mut files, history);
        if self.ctl.cancelled() {
            return;
        }

        self.set_phase("planning");
        let (images, videos) = self.plan(files, &out_root, history);
        if self.ctl.cancelled() {
            return;
        }

        self.set_phase("compressing");
        self.execute(images, videos, history);
    }

    fn scan(&self, in_root: &Path, out_root: &Path) -> Vec<Scanned> {
        let out_norm = norm_key(out_root);
        let sep = if cfg!(windows) { "\\" } else { "/" };
        let mut found = Vec::new();
        let mut stack = vec![in_root.to_path_buf()];
        while let Some(d) = stack.pop() {
            if self.ctl.cancelled() {
                return Vec::new();
            }
            let rd = match std::fs::read_dir(&d) {
                Ok(r) => r,
                Err(e) => {
                    (self.log)("warn", format!("Cannot read folder {}: {e}", d.display()));
                    continue;
                }
            };
            for entry in rd.flatten() {
                let Ok(ft) = entry.file_type() else { continue };
                let name = entry.file_name().to_string_lossy().into_owned();
                let path = entry.path();
                if ft.is_dir() {
                    let norm = norm_key(&path);
                    if self.s.scan_subfolders
                        && !SKIP_DIRS.contains(&name.as_str())
                        && norm != out_norm
                        && !norm.starts_with(&format!("{out_norm}{sep}"))
                    {
                        stack.push(path);
                    }
                    continue;
                }
                if !ft.is_file() || name.starts_with(TEMP_PREFIX) {
                    continue;
                }
                let kind = match kind_of(&path) {
                    Some("image") if self.s.images => "image",
                    Some("video") if self.s.videos => "video",
                    _ => continue,
                };
                let Ok(meta) = entry.metadata() else { continue };
                let mtime_ns = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos() as i64)
                    .unwrap_or(0);
                let rel = d.strip_prefix(in_root).map(Path::to_path_buf).unwrap_or_default();
                found.push(Scanned {
                    path,
                    name,
                    rel,
                    kind,
                    size: meta.len(),
                    mtime_ns,
                    fp: None,
                    error: String::new(),
                });
            }
            self.set_detail(format!("{} files", found.len()));
        }
        found.sort_by_key(|f| f.path.to_string_lossy().to_lowercase());
        found
    }

    fn fingerprint(&self, files: &mut [Scanned], history: &History) {
        let cache = history.load_fingerprint_cache();
        let mut todo = Vec::new();
        for (i, f) in files.iter_mut().enumerate() {
            match cache.get(&norm_key(&f.path)) {
                Some((size, mtime, fp)) if *size == f.size && *mtime == f.mtime_ns => f.fp = Some(fp.clone()),
                _ => todo.push(i),
            }
        }
        if todo.is_empty() {
            return;
        }
        (self.log)("muted", format!("Fingerprinting {} new or changed file(s)…", todo.len()));
        let paths: Vec<(usize, PathBuf)> = todo.iter().map(|&i| (i, files[i].path.clone())).collect();
        let total = paths.len();
        let queue = Arc::new(Mutex::new(paths.into_iter()));
        let (tx, rx) = mpsc::channel();
        let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(8);
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                let (q, tx, ctl) = (queue.clone(), tx.clone(), self.ctl.clone());
                std::thread::spawn(move || {
                    loop {
                        if ctl.cancelled() {
                            break;
                        }
                        let Some((i, p)) = q.lock().unwrap().next() else { break };
                        let _ = tx.send((i, file_fingerprint(&p)));
                    }
                })
            })
            .collect();
        drop(tx);
        let mut rows = Vec::new();
        for (n, (i, r)) in rx.into_iter().enumerate() {
            let f = &mut files[i];
            match r {
                Ok(fp) => {
                    rows.push((norm_key(&f.path), f.size, f.mtime_ns, fp.clone()));
                    f.fp = Some(fp);
                }
                Err(e) => f.error = e.to_string(),
            }
            if (n + 1) % 20 == 0 {
                self.set_detail(format!("{}/{total}", n + 1));
            }
        }
        for h in handles {
            let _ = h.join();
        }
        history.store_fingerprints(&rows);
    }

    fn plan(&self, files: Vec<Scanned>, out_root: &Path, history: &History) -> (Vec<Job>, Vec<Job>) {
        let s = &self.s;
        let img_key = s.image_key();
        let vid_key = s.video_key(&self.hw);
        let mut seen: HashMap<String, String> = HashMap::new();
        let mut jobs: Vec<Job> = Vec::new();
        let mut counts: Vec<(&str, usize)> = vec![("history", 0), ("optimal", 0), ("duplicate", 0), ("small", 0)];
        for f in files {
            let Some(fp) = f.fp.clone() else {
                let mut job = Job::new(&f.path, &f.name, f.size, f.kind, "", &out_root.join(&f.rel), &f.name, s, 1);
                job.fp.clear();
                let mut r = JobResult::new(&job);
                r.message = format!("cannot read file: {}", f.error);
                r.log("error", format!("{}: cannot read file ({})", f.name, f.error));
                self.finish(&job, r, false, history);
                continue;
            };
            let dest_dir = out_root.join(&f.rel);
            let mut st = stem(&f.path);
            if s.append_hash {
                st = format!("{st}_{}", &fp[..8.min(fp.len())]);
            }
            let job = Job::new(&f.path, &f.name, f.size, f.kind, &fp, &dest_dir, &st, s, 1);
            let minimum = if f.kind == "image" { MIN_IMAGE_BYTES } else { MIN_VIDEO_BYTES };
            let mut reason: Option<(&str, String)> = None;
            if f.size < minimum {
                reason = Some(("small", format!("below {}", fmt_bytes(minimum as f64))));
            } else if !s.overwrite {
                if history.processed_output(&fp).map(|p| Path::new(&p).exists()).unwrap_or(false) {
                    reason = Some(("history", "already compressed in an earlier run".into()));
                } else if history.has_verdict(&fp, if f.kind == "image" { &img_key } else { &vid_key }) {
                    reason = Some(("optimal", "already optimal at these settings".into()));
                }
            }
            if reason.is_none() {
                if let Some(other) = seen.get(&fp) {
                    reason = Some(("duplicate", format!("identical to {other}")));
                }
            }
            if let Some((r, msg)) = reason {
                if let Some(c) = counts.iter_mut().find(|c| c.0 == r) {
                    c.1 += 1;
                }
                let res = skip_result(JobResult::new(&job), &job, r, &msg);
                self.finish(&job, res, true, history);
                continue;
            }
            seen.insert(fp, f.name.clone());
            jobs.push(job);
        }

        // Two sources that would land on the same output name (photo.jpg + photo.png) get the
        // source extension appended instead of silently overwriting each other.
        let mut groups: HashMap<(String, String, String), Vec<usize>> = HashMap::new();
        for (i, j) in jobs.iter().enumerate() {
            groups
                .entry((norm_key(&j.dest_dir), j.stem.to_lowercase(), j.kind.clone()))
                .or_default()
                .push(i);
        }
        for idx in groups.values().filter(|g| g.len() > 1) {
            for &i in idx {
                let ext = ext_lower(&jobs[i].path).trim_start_matches('.').to_string();
                jobs[i].stem.push_str(&format!("_{ext}"));
            }
        }

        let skipped: Vec<String> = counts
            .iter()
            .filter(|c| c.1 > 0)
            .map(|(k, v)| {
                let label = match *k {
                    "history" => "already compressed",
                    "optimal" => "already optimal",
                    "duplicate" => "duplicates",
                    _ => "too small",
                };
                format!("{v} {label}")
            })
            .collect();
        if !skipped.is_empty() {
            (self.log)("skip", format!("Skipped {}.", skipped.join(", ")));
        }
        let (images, videos): (Vec<Job>, Vec<Job>) = jobs.into_iter().partition(|j| j.kind == "image");
        (images, videos)
    }

    fn finish(&self, job: &Job, res: JobResult, quiet: bool, history: &History) {
        let s = &self.s;
        if !quiet {
            for (level, msg) in &res.log {
                (self.log)(level, msg.clone());
            }
        }
        let (status, reason) = (res.status.as_str(), res.reason.as_str());
        if status == "success" {
            if let Some(p) = &res.out_path {
                history.mark_processed(&job.fp, &p.to_string_lossy());
            }
        } else if status == "skipped" && STABLE_SKIPS.contains(&reason) && !job.fp.is_empty() {
            let key = if job.kind == "image" {
                s.image_key()
            } else {
                s.video_key(&self.hw)
            };
            history.mark_verdict(&job.fp, &key);
        }
        if status != "cancelled" && reason != "exists" {
            if (status == "success" || status == "skipped") && s.move_processed {
                move_original(&job.path, "PROCESSED", &self.log);
            } else if status == "error" && s.move_failed {
                move_original(&job.path, "FAILED", &self.log);
            }
        }
        if status == "skipped" && !quiet && reason != "cancelled" {
            (self.log)("skip", format!("{}: {}", job.name, res.message));
        }
        let mut st = self.state.lock().unwrap();
        match status {
            "success" => {
                st.compressed += 1;
                st.bytes_in += res.in_size;
                st.bytes_out += res.out_size;
            }
            "error" => st.failed += 1,
            "cancelled" => {}
            _ => st.skipped += 1,
        }
        if !quiet && status != "cancelled" {
            st.done_files += 1;
            st.done_bytes += job.size;
        }
    }

    fn execute(self: &Arc<Self>, mut images: Vec<Job>, videos: Vec<Job>, history: &Arc<History>) {
        let total = images.len() + videos.len();
        {
            let mut st = self.state.lock().unwrap();
            st.total_files = total;
            st.total_bytes = images.iter().chain(videos.iter()).map(|j| j.size).sum();
        }
        if total == 0 {
            (self.log)("info", "Nothing new to compress.".into());
            return;
        }
        self.state.lock().unwrap().compress_started = Some(Instant::now());
        let cpu = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
        let chain = self.hw.chain(&self.s.vid_codec);
        let primary = chain.first();
        let mut n_vid = 0;
        if !videos.is_empty() {
            let cap = if primary.map(|p| p.is_gpu()).unwrap_or(false) { 8 } else { 2 };
            n_vid = (self.s.vid_jobs as usize).min(cap).min(videos.len()).max(1);
            let where_ = primary.map(|p| p.label.clone()).unwrap_or_else(|| "no encoder".into());
            (self.log)("info", format!("Videos: {} file(s) on {where_}, {n_vid} at a time.", videos.len()));
        }
        let mut n_img = 0;
        let budget = if videos.is_empty() { cpu } else { (cpu.saturating_sub(2)).max(2) };
        if !images.is_empty() {
            n_img = budget.min(images.len()).max(1);
            // Spare cores go to each encode when there are fewer files than cores.
            let threads = (budget / n_img).max(1);
            let need_jxl = images
                .iter()
                .any(|j| j.fmt == "jxl" || (j.fmt == "original" && ext_lower(&j.path) == ".jxl"));
            let cjxl = if need_jxl {
                let c = crate::hw::find_cjxl(true, Some(&self.log));
                if c.is_none() {
                    (self.log)(
                        "warn",
                        "Could not get the JPEG XL encoder (cjxl); JPEG XL output falls back to WebP.".into(),
                    );
                }
                c
            } else {
                None
            };
            for j in images.iter_mut() {
                j.threads = threads;
                j.ffmpeg = self.hw.ffmpeg.clone();
                j.cjxl = cjxl.clone();
            }
            (self.log)(
                "info",
                format!("Images: {} file(s) across {n_img} worker process(es).", images.len()),
            );
        }

        let (tx, rx) = mpsc::channel::<Event>();
        let mut threads = Vec::new();
        if !images.is_empty() {
            let (ptx, prx) = mpsc::channel::<PoolEvent>();
            let ctl = self.ctl.clone();
            threads.push(std::thread::spawn(move || run_pool(images, n_img, budget, ctl, ptx)));
            let tx2 = tx.clone();
            threads.push(std::thread::spawn(move || {
                for e in prx {
                    if tx2.send(Event::Pool(e)).is_err() {
                        break;
                    }
                }
            }));
        }
        if !videos.is_empty() {
            let queue = Arc::new(Mutex::new(std::collections::VecDeque::from(videos)));
            for slot in 0..n_vid {
                let (q, me, tx) = (queue.clone(), self.clone(), tx.clone());
                threads.push(std::thread::spawn(move || {
                    loop {
                        if me.ctl.cancelled() {
                            break;
                        }
                        let Some(job) = q.lock().unwrap().pop_front() else { break };
                        let key = (slot as u64) << 32 | me.next_video_key();
                        me.state.lock().unwrap().active_videos.insert(
                            key,
                            ActiveItem {
                                key,
                                name: job.name.clone(),
                                kind: "video",
                                size: job.size,
                                ..Default::default()
                            },
                        );
                        let me2 = me.clone();
                        let report = move |p: VideoProgress| {
                            if let Some(a) = me2.state.lock().unwrap().active_videos.get_mut(&key) {
                                a.pct = p.pct;
                                a.fps = p.fps;
                                a.speed = p.speed;
                                a.encoder = p.encoder;
                                a.mode = p.mode;
                            }
                        };
                        let r = compress_video(&job, &me.hw, &me.ctl, Some(&report));
                        me.state.lock().unwrap().active_videos.remove(&key);
                        if tx.send(Event::Video(job, r)).is_err() {
                            break;
                        }
                    }
                }));
            }
        }
        drop(tx);
        for ev in rx {
            match ev {
                Event::Pool(PoolEvent::Started(slot, job)) => {
                    let mut st = self.state.lock().unwrap();
                    st.active_images.insert(
                        slot,
                        ActiveItem {
                            key: 1 << 40 | slot as u64,
                            name: job.name,
                            kind: "image",
                            size: job.size,
                            ..Default::default()
                        },
                    );
                }
                Event::Pool(PoolEvent::Finished(slot, job, r)) => {
                    self.state.lock().unwrap().active_images.remove(&slot);
                    self.finish(&job, r, false, history);
                }
                Event::Pool(PoolEvent::Log(level, msg)) => (self.log)(&level, msg),
                Event::Video(job, r) => self.finish(&job, r, false, history),
            }
        }
        for t in threads {
            let _ = t.join();
        }
    }

    fn next_video_key(&self) -> u64 {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        N.fetch_add(1, Ordering::Relaxed)
    }
}

enum Event {
    Pool(PoolEvent),
    Video(Job, JobResult),
}

/// Delete leftover temp files from an interrupted run.
pub fn sweep_temp(root: &Path, log: &LogFn, quiet: bool) {
    let mut removed = 0;
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                stack.push(e.path());
            } else if is_temp_name(&e.file_name().to_string_lossy()) && std::fs::remove_file(e.path()).is_ok() {
                removed += 1;
            }
        }
    }
    if removed > 0 && !quiet {
        log("muted", format!("Removed {removed} leftover temp file(s) from an interrupted run."));
    }
}

/// Compress one file outside a batch (watch-folder mode) with full history bookkeeping.
pub fn process_single(
    path: &Path,
    in_root: &Path,
    s: &Settings,
    hw: &Hardware,
    history: &History,
    ctl: &Control,
    log: &LogFn,
) -> JobResult {
    let name = file_name(path);
    let kind = kind_of(path).unwrap_or("video");
    let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let fp = match file_fingerprint(path) {
        Ok(f) => f,
        Err(e) => {
            log("error", format!("{name}: cannot read file ({e})"));
            return JobResult {
                status: "error".into(),
                ..Default::default()
            };
        }
    };
    let key = if kind == "image" { s.image_key() } else { s.video_key(hw) };
    if !s.overwrite {
        if history.processed_output(&fp).map(|p| Path::new(&p).exists()).unwrap_or(false) {
            log("skip", format!("{name}: already compressed in an earlier run"));
            return JobResult {
                status: "skipped".into(),
                reason: "history".into(),
                ..Default::default()
            };
        }
        if history.has_verdict(&fp, &key) {
            log("skip", format!("{name}: already optimal at these settings"));
            return JobResult {
                status: "skipped".into(),
                reason: "optimal".into(),
                ..Default::default()
            };
        }
    }
    let rel = path
        .parent()
        .and_then(|p| p.strip_prefix(in_root).ok())
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let st = stem(path) + &if s.append_hash { format!("_{}", &fp[..8]) } else { String::new() };
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    let mut job = Job::new(
        path,
        &name,
        size,
        kind,
        &fp,
        &absolute(Path::new(&s.output_dir)).join(rel),
        &st,
        s,
        threads,
    );
    job.ffmpeg = hw.ffmpeg.clone();
    if kind == "image" && (s.img_format == "jxl" || ext_lower(path) == ".jxl") {
        job.cjxl = crate::hw::find_cjxl(true, Some(log));
    }
    let res = if size < if kind == "image" { MIN_IMAGE_BYTES } else { MIN_VIDEO_BYTES } {
        skip_result(JobResult::new(&job), &job, "small", "file too small to bother")
    } else if kind == "image" {
        crate::workers::run_one(&job, ctl)
    } else {
        compress_video(&job, hw, ctl, None)
    };
    for (level, msg) in &res.log {
        log(level, msg.clone());
    }
    let (status, reason) = (res.status.as_str(), res.reason.as_str());
    if status == "skipped" && reason != "cancelled" {
        log("skip", format!("{name}: {}", res.message));
    }
    if status == "success" {
        if let Some(p) = &res.out_path {
            history.mark_processed(&fp, &p.to_string_lossy());
        }
    } else if status == "skipped" && STABLE_SKIPS.contains(&reason) {
        history.mark_verdict(&fp, &key);
    }
    if (status == "success" || status == "skipped") && reason != "cancelled" && reason != "exists" && s.move_processed {
        move_original(path, "PROCESSED", log);
    } else if status == "error" && s.move_failed {
        move_original(path, "FAILED", log);
    }
    res
}
