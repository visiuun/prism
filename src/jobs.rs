//! A unit of work and its outcome. Jobs cross the worker-process boundary as JSON.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::settings::Settings;
use crate::util::{fmt_bytes, random_hex};

pub const TEMP_PREFIX: &str = "~prism_";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Job {
    pub path: PathBuf,
    pub name: String,
    pub size: u64,
    /// "image" | "video"
    pub kind: String,
    pub fp: String,
    pub dest_dir: PathBuf,
    pub stem: String,
    pub preserve: bool,
    pub overwrite: bool,
    pub copy_on_skip: bool,
    // images
    pub fmt: String,
    pub quality: u32,
    pub max_dim: u32,
    pub guard: bool,
    pub threads: usize,
    pub ffmpeg: Option<PathBuf>,
    pub cjxl: Option<PathBuf>,
    // videos
    pub codec: String,
    pub max_height: u32,
    pub fps_cap: bool,
}

impl Job {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        path: &Path,
        name: &str,
        size: u64,
        kind: &str,
        fp: &str,
        dest_dir: &Path,
        stem: &str,
        s: &Settings,
        threads: usize,
    ) -> Self {
        let image = kind == "image";
        Job {
            path: path.to_path_buf(),
            name: name.to_string(),
            size,
            kind: kind.to_string(),
            fp: fp.to_string(),
            dest_dir: dest_dir.to_path_buf(),
            stem: stem.to_string(),
            preserve: s.preserve_metadata,
            overwrite: s.overwrite,
            copy_on_skip: s.copy_on_skip,
            fmt: s.img_format.clone(),
            quality: if image { s.img_quality } else { s.vid_quality },
            max_dim: s.img_max_dim,
            guard: s.quality_guard,
            threads,
            ffmpeg: None,
            cjxl: None,
            codec: s.vid_codec.clone(),
            max_height: s.vid_max_height,
            fps_cap: s.vid_fps_cap,
        }
    }

    pub fn temp_path(&self, ext: &str) -> PathBuf {
        self.dest_dir.join(format!("{TEMP_PREFIX}{}.tmp{ext}", random_hex()))
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct JobResult {
    /// success | skipped | error | cancelled
    pub status: String,
    pub reason: String,
    pub message: String,
    pub out_path: Option<PathBuf>,
    pub in_size: u64,
    pub out_size: u64,
    pub log: Vec<(String, String)>,
    pub encoder: String,
}

impl JobResult {
    pub fn new(job: &Job) -> Self {
        JobResult {
            status: "error".into(),
            in_size: job.size,
            ..Default::default()
        }
    }

    pub fn log(&mut self, level: &str, msg: impl Into<String>) {
        self.log.push((level.to_string(), msg.into()));
    }

    pub fn cancelled(job: &Job) -> Self {
        JobResult {
            status: "cancelled".into(),
            reason: "cancelled".into(),
            message: "cancelled".into(),
            ..Self::new(job)
        }
    }

    pub fn error(job: &Job, msg: impl Into<String>) -> Self {
        let msg = msg.into();
        let mut r = Self::new(job);
        r.message = msg.clone();
        r.log("error", format!("{}: {msg}", job.name));
        r
    }
}

/// Copy the original into the destination (for "copy originals that can't shrink").
pub fn copy_original(job: &Job) -> std::io::Result<PathBuf> {
    let dest = job.dest_dir.join(&job.name);
    if std::fs::metadata(&dest).map(|m| m.len() == job.size).unwrap_or(false) {
        return Ok(dest);
    }
    std::fs::create_dir_all(&job.dest_dir)?;
    let tmp = job.temp_path("");
    std::fs::copy(&job.path, &tmp)?;
    crate::util::copy_times(&job.path, &tmp);
    std::fs::rename(&tmp, &dest).inspect_err(|_| crate::util::remove_quietly(&tmp))?;
    Ok(dest)
}

pub fn skip_result(mut res: JobResult, job: &Job, reason: &str, message: &str) -> JobResult {
    res.status = "skipped".into();
    res.reason = reason.into();
    res.message = message.into();
    if job.copy_on_skip && ["not_smaller", "multipage", "too_large", "small", "quality"].contains(&reason) {
        match copy_original(job) {
            Ok(_) => res.message.push_str(", original copied to output"),
            Err(e) => res.log("warn", format!("{}: could not copy original ({e})", job.name)),
        }
    }
    res
}

pub fn not_smaller(res: JobResult, job: &Job, new_size: u64) -> JobResult {
    let msg = format!(
        "already optimal ({} would not beat {})",
        fmt_bytes(new_size as f64),
        fmt_bytes(job.size as f64)
    );
    skip_result(res, job, "not_smaller", &msg)
}
