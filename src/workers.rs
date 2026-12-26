//! Image worker processes.
//!
//! Each worker is this same executable started with `--worker`. It reads one JSON
//! job per line on stdin and answers with one JSON result per line. Separate
//! processes mean a decoder crash only costs that one worker, and pausing can
//! freeze an encode mid-frame by suspending the process.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use crate::control::Control;
use crate::jobs::{Job, JobResult};

/// Entry point of `prism --worker`.
pub fn worker_main() {
    crate::util::lower_own_priority();
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout().lock();
    let mut line = String::new();
    loop {
        line.clear();
        match stdin.lock().read_line(&mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let Ok(job) = serde_json::from_str::<Job>(line.trim()) else {
            continue;
        };
        let result = std::panic::catch_unwind(|| crate::img::compress_image(&job)).unwrap_or_else(|p| {
            let msg = p
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_else(|| "unknown panic".into());
            JobResult::error(&job, format!("internal error: {msg}"))
        });
        let mut text = serde_json::to_string(&result).unwrap_or_default();
        text.push('\n');
        if stdout.write_all(text.as_bytes()).and_then(|_| stdout.flush()).is_err() {
            return;
        }
    }
}

struct WorkerProc {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl WorkerProc {
    fn spawn(ctl: &Control) -> std::io::Result<Self> {
        let exe = std::env::current_exe()?;
        let mut cmd = std::process::Command::new(exe);
        cmd.arg("--worker")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(d) = std::env::var_os("PRISM_DATA_DIR") {
            cmd.env("PRISM_DATA_DIR", d);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(crate::util::CREATE_NO_WINDOW | crate::util::BELOW_NORMAL_PRIORITY_CLASS);
        }
        let mut child = cmd.spawn()?;
        ctl.adopt(&child);
        let stdin = child.stdin.take().ok_or_else(|| std::io::Error::other("no stdin"))?;
        let stdout = BufReader::new(child.stdout.take().ok_or_else(|| std::io::Error::other("no stdout"))?);
        Ok(Self { child, stdin, stdout })
    }

    /// None if the worker died while working on the job.
    fn run(&mut self, job: &Job) -> Option<JobResult> {
        let mut line = serde_json::to_string(job).ok()?;
        line.push('\n');
        self.stdin.write_all(line.as_bytes()).ok()?;
        self.stdin.flush().ok()?;
        let mut out = String::new();
        match self.stdout.read_line(&mut out) {
            Ok(n) if n > 0 => serde_json::from_str(out.trim()).ok(),
            _ => None,
        }
    }

    fn close(mut self, ctl: &Control) {
        let pid = self.child.id();
        drop(self.stdin);
        // Give it a moment to exit on EOF, then make sure.
        for _ in 0..20 {
            if let Ok(Some(_)) = self.child.try_wait() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        ctl.unregister(pid);
    }

    fn kill(mut self, ctl: &Control) {
        let pid = self.child.id();
        let _ = self.child.kill();
        let _ = self.child.wait();
        ctl.unregister(pid);
    }
}

/// What a pool reports while it works.
pub enum PoolEvent {
    Started(usize, Job),
    Finished(usize, Job, JobResult),
    Log(String, String),
}

/// Run image jobs across `n` worker processes. Blocks until the queue is empty or cancelled.
/// `budget` is the number of CPU threads the pool may use in total. When fewer jobs than
/// workers remain (the tail of a batch), each job gets a bigger share so idle cores help.
pub fn run_pool(jobs: Vec<Job>, n: usize, budget: usize, ctl: Arc<Control>, events: Sender<PoolEvent>) {
    let queue = Arc::new(Mutex::new(VecDeque::from(jobs)));
    let attempts: Arc<Mutex<HashMap<PathBuf, u32>>> = Arc::default();
    let shared = Arc::new(SlotShared {
        n: n.max(1),
        budget: budget.max(1),
        active: AtomicUsize::new(0),
    });
    let handles: Vec<_> = (0..n.max(1))
        .map(|slot| {
            let (queue, attempts, ctl, events, shared) = (queue.clone(), attempts.clone(), ctl.clone(), events.clone(), shared.clone());
            std::thread::Builder::new()
                .name(format!("prism-img-{slot}"))
                .spawn(move || slot_loop(slot, &queue, &attempts, &ctl, &events, &shared))
                .expect("spawn image slot")
        })
        .collect();
    for h in handles {
        let _ = h.join();
    }
}

struct SlotShared {
    n: usize,
    budget: usize,
    active: AtomicUsize,
}

fn slot_loop(
    slot: usize,
    queue: &Mutex<VecDeque<Job>>,
    attempts: &Mutex<HashMap<PathBuf, u32>>,
    ctl: &Control,
    events: &Sender<PoolEvent>,
    shared: &SlotShared,
) {
    let mut worker: Option<WorkerProc> = None;
    loop {
        ctl.wait_running();
        if ctl.cancelled() {
            break;
        }
        let (job, left) = {
            let mut q = queue.lock().unwrap();
            let Some(job) = q.pop_front() else { break };
            (job, q.len())
        };
        let mut job = job;
        let active = shared.active.fetch_add(1, Ordering::SeqCst) + 1;
        let concurrent = (active + left).min(shared.n).max(1);
        job.threads = job.threads.max(shared.budget / concurrent).max(1);
        if worker.is_none() {
            match WorkerProc::spawn(ctl) {
                Ok(w) => worker = Some(w),
                Err(e) => {
                    shared.active.fetch_sub(1, Ordering::SeqCst);
                    let r = JobResult::error(&job, format!("could not start an image worker: {e}"));
                    let _ = events.send(PoolEvent::Finished(slot, job, r));
                    continue;
                }
            }
        }
        let _ = events.send(PoolEvent::Started(slot, job.clone()));
        let result = worker.as_mut().and_then(|w| w.run(&job));
        shared.active.fetch_sub(1, Ordering::SeqCst);
        match result {
            Some(r) => {
                let _ = events.send(PoolEvent::Finished(slot, job, r));
            }
            None => {
                if let Some(w) = worker.take() {
                    w.kill(ctl);
                }
                if ctl.cancelled() {
                    let _ = events.send(PoolEvent::Finished(slot, job.clone(), JobResult::cancelled(&job)));
                    break;
                }
                // The worker died (native crash / out of memory): retry, but not forever.
                let n = {
                    let mut a = attempts.lock().unwrap();
                    let n = a.entry(job.path.clone()).or_insert(0);
                    *n += 1;
                    *n
                };
                if n >= 3 {
                    let r = JobResult::error(&job, "repeatedly crashed the image decoder");
                    let _ = events.send(PoolEvent::Finished(slot, job, r));
                } else {
                    let _ = events.send(PoolEvent::Log(
                        "warn".into(),
                        format!("An image worker crashed on {}; restarting it and retrying.", job.name),
                    ));
                    queue.lock().unwrap().push_back(job);
                }
            }
        }
    }
    if let Some(w) = worker {
        if ctl.cancelled() { w.kill(ctl) } else { w.close(ctl) }
    }
}

/// Compress a single image in a fresh worker (watch-folder mode).
pub fn run_one(job: &Job, ctl: &Control) -> JobResult {
    match WorkerProc::spawn(ctl) {
        Ok(mut w) => {
            let r = w.run(job);
            w.close(ctl);
            r.unwrap_or_else(|| {
                if ctl.cancelled() {
                    JobResult::cancelled(job)
                } else {
                    JobResult::error(job, "the image worker crashed")
                }
            })
        }
        Err(e) => JobResult::error(job, format!("could not start an image worker: {e}")),
    }
}
