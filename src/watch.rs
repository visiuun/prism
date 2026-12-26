//! Watch folder: compress files as they land, once they stop growing.

use notify::{EventKind, RecursiveMode, Watcher};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::control::Control;
use crate::history::History;
use crate::hw::{Hardware, LogFn};
use crate::session::{SKIP_DIRS, is_temp_name, kind_of, process_single};
use crate::settings::Settings;
use crate::util::{absolute, file_name, norm_key};

const SETTLE: Duration = Duration::from_secs(3);

/// Live settings and hardware, read each time a file is ready.
pub trait WatchHost: Send + Sync {
    fn settings(&self) -> Settings;
    fn hardware(&self) -> Option<Hardware>;
    fn batch_running(&self) -> bool;
}

pub struct WatchService {
    stop: Arc<AtomicBool>,
    ctl: Arc<Control>,
    _watcher: notify::RecommendedWatcher,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl WatchService {
    pub fn start(watch_dir: &Path, out_dir: &Path, host: Arc<dyn WatchHost>, history_path: PathBuf, log: LogFn) -> Result<Self, String> {
        let watch_dir = absolute(watch_dir);
        let out_dir = absolute(out_dir);
        let pending: Arc<Mutex<HashMap<PathBuf, (Instant, i64)>>> = Arc::default();
        let (wd, od, p2) = (watch_dir.clone(), norm_key(&out_dir), pending.clone());
        let sep = if cfg!(windows) { "\\" } else { "/" };
        let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            let Ok(ev) = res else { return };
            if std::env::var_os("PRISM_TRACE").is_some() {
                eprintln!("watch event {:?} {:?}", ev.kind, ev.paths);
            }
            if !matches!(ev.kind, EventKind::Create(_) | EventKind::Modify(_)) {
                return;
            }
            for path in ev.paths {
                let name = file_name(&path);
                if is_temp_name(&name) || name.starts_with(crate::jobs::TEMP_PREFIX) || kind_of(&path).is_none() {
                    continue;
                }
                let norm = norm_key(&path);
                if norm == od || norm.starts_with(&format!("{od}{sep}")) {
                    continue;
                }
                if let Ok(rel) = path.strip_prefix(&wd) {
                    let parts: Vec<_> = rel.components().collect();
                    if parts.len() > 1
                        && parts[..parts.len() - 1]
                            .iter()
                            .any(|c| SKIP_DIRS.contains(&c.as_os_str().to_string_lossy().as_ref()))
                    {
                        continue;
                    }
                }
                if path.is_dir() {
                    continue;
                }
                p2.lock().unwrap().insert(path, (Instant::now(), -1));
            }
        })
        .map_err(|e| e.to_string())?;
        watcher.watch(&watch_dir, RecursiveMode::Recursive).map_err(|e| e.to_string())?;

        let stop = Arc::new(AtomicBool::new(false));
        let ctl = Arc::new(Control::new());
        let (stop2, ctl2, wd2, od2) = (stop.clone(), ctl.clone(), watch_dir.clone(), out_dir.clone());
        let thread = std::thread::Builder::new()
            .name("prism-watch".into())
            .spawn(move || {
                let history = match History::open(&history_path) {
                    Ok(h) => h,
                    Err(e) => {
                        log("error", format!("Watch: cannot open history ({e})"));
                        return;
                    }
                };
                while !stop2.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_secs(1));
                    let now = Instant::now();
                    let mut ready = Vec::new();
                    {
                        let mut p = pending.lock().unwrap();
                        let keys: Vec<PathBuf> = p.keys().cloned().collect();
                        for path in keys {
                            let (stamp, last) = p[&path];
                            if now - stamp < SETTLE {
                                continue;
                            }
                            let Ok(meta) = std::fs::metadata(&path) else {
                                p.remove(&path);
                                continue;
                            };
                            let size = meta.len() as i64;
                            if size != last {
                                p.insert(path, (now, size)); // still being written
                                continue;
                            }
                            p.remove(&path);
                            ready.push(path);
                        }
                    }
                    for path in ready {
                        if stop2.load(Ordering::SeqCst) {
                            break;
                        }
                        let hw = host.hardware();
                        if hw.is_none() || host.batch_running() || std::fs::File::open(&path).is_err() {
                            pending.lock().unwrap().insert(path, (Instant::now(), -1));
                            continue;
                        }
                        let mut s = host.settings();
                        let on = if kind_of(&path) == Some("image") { s.images } else { s.videos };
                        if !on {
                            continue;
                        }
                        s.input_dir = wd2.to_string_lossy().into_owned();
                        s.output_dir = od2.to_string_lossy().into_owned();
                        log("info", format!("Watch: {}", file_name(&path)));
                        process_single(&path, &wd2, &s, hw.as_ref().unwrap(), &history, &ctl2, &log);
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            stop,
            ctl,
            _watcher: watcher,
            thread: Some(thread),
        })
    }

    pub fn alive(&self) -> bool {
        self.thread.as_ref().map(|t| !t.is_finished()).unwrap_or(false)
    }

    pub fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.ctl.cancel();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
