//! User settings and the config.json they persist to (same keys as the Python Prism).

use serde_json::{Map, Value};
use std::path::PathBuf;

use crate::hw::Hardware;
use crate::util::app_data_dir;

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub input_dir: String,
    pub output_dir: String,
    pub images: bool,
    pub videos: bool,
    /// original | webp | avif | jxl | jpeg
    pub img_format: String,
    pub img_quality: u32,
    /// Longest edge in px, 0 = keep.
    pub img_max_dim: u32,
    pub quality_guard: bool,
    /// auto | av1 | hevc | h264
    pub vid_codec: String,
    /// HEVC-equivalent CQ, lower = better.
    pub vid_quality: u32,
    /// 0 = keep, else 2160 / 1440 / 1080 / 720 (short edge).
    pub vid_max_height: u32,
    pub vid_fps_cap: bool,
    pub vid_jobs: u32,
    pub preserve_metadata: bool,
    pub scan_subfolders: bool,
    pub append_hash: bool,
    pub copy_on_skip: bool,
    pub move_processed: bool,
    pub move_failed: bool,
    /// Ignore history for this session only (never saved).
    pub overwrite: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            input_dir: String::new(),
            output_dir: String::new(),
            images: true,
            videos: true,
            img_format: "webp".into(),
            img_quality: 75,
            img_max_dim: 0,
            quality_guard: true,
            vid_codec: "auto".into(),
            vid_quality: 28,
            vid_max_height: 0,
            vid_fps_cap: false,
            vid_jobs: 2,
            preserve_metadata: true,
            scan_subfolders: true,
            append_hash: true,
            copy_on_skip: false,
            move_processed: false,
            move_failed: true,
            overwrite: false,
        }
    }
}

pub const IMAGE_FORMATS: [&str; 5] = ["webp", "avif", "jxl", "jpeg", "original"];

impl Settings {
    /// Settings that change an image's result; part of the "already optimal" verdict key.
    pub fn image_key(&self) -> String {
        format!(
            "img|{}|{}|{}|{}|{}",
            self.img_format, self.img_quality, self.img_max_dim, self.quality_guard as u8, self.preserve_metadata as u8
        )
    }

    pub fn video_key(&self, hw: &Hardware) -> String {
        let chain = hw.chain(&self.vid_codec);
        let enc = chain.first().map(|e| e.name.as_str()).unwrap_or("none");
        format!(
            "vid|{}|{}|{}|{}|{}",
            enc, self.vid_quality, self.vid_max_height, self.vid_fps_cap as u8, self.preserve_metadata as u8
        )
    }
}

pub fn config_path() -> PathBuf {
    app_data_dir().join("config.json")
}

pub fn load_config() -> Map<String, Value> {
    std::fs::read_to_string(config_path())
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| match v {
            Value::Object(m) => Some(m),
            _ => None,
        })
        .unwrap_or_default()
}

fn get_bool(c: &Map<String, Value>, key: &str, default: bool) -> bool {
    match c.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        _ => default,
    }
}

fn get_int(c: &Map<String, Value>, key: &str, default: i64) -> i64 {
    match c.get(key) {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f.round() as i64)).unwrap_or(default),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(default),
        _ => default,
    }
}

fn get_str(c: &Map<String, Value>, key: &str) -> String {
    c.get(key).and_then(|v| v.as_str()).unwrap_or("").to_string()
}

/// Read settings from config.json, migrating Prism 2.x keys.
pub fn settings_from_config(c: &Map<String, Value>) -> Settings {
    let d = Settings::default();
    let fmt = c
        .get("img_format")
        .and_then(|v| v.as_str())
        .unwrap_or("webp")
        .to_lowercase()
        .replace(' ', "");
    let fmt = if fmt.starts_with("original") {
        "original".to_string()
    } else if IMAGE_FORMATS.contains(&fmt.as_str()) {
        fmt
    } else {
        "webp".to_string()
    };
    let max_h_default = if get_bool(c, "downscale_1080p", false) { 1080 } else { 0 };
    let codec = c.get("vid_codec").and_then(|v| v.as_str()).unwrap_or("auto").to_string();
    Settings {
        input_dir: get_str(c, "last_input"),
        output_dir: get_str(c, "last_output"),
        images: get_bool(c, "process_images", true),
        videos: get_bool(c, "process_videos", true),
        img_format: fmt,
        img_quality: get_int(c, "img_quality", d.img_quality as i64).clamp(30, 95) as u32,
        img_max_dim: get_int(c, "img_max_dim", 0).max(0) as u32,
        quality_guard: get_bool(c, "quality_guard", true),
        vid_codec: if ["auto", "av1", "hevc", "h264"].contains(&codec.as_str()) {
            codec
        } else {
            "auto".into()
        },
        vid_quality: get_int(c, "vid_quality", d.vid_quality as i64).clamp(18, 40) as u32,
        vid_max_height: get_int(c, "vid_max_height", max_h_default).max(0) as u32,
        vid_fps_cap: get_bool(c, "vid_fps_cap", false),
        vid_jobs: get_int(c, "vid_jobs", d.vid_jobs as i64).clamp(1, 8) as u32,
        preserve_metadata: get_bool(c, "preserve_metadata", true),
        scan_subfolders: get_bool(c, "scan_subfolders", true),
        append_hash: get_bool(c, "append_hash", true),
        copy_on_skip: get_bool(c, "copy_on_skip", false),
        move_processed: get_bool(c, "move_to_processed", false),
        move_failed: get_bool(c, "move_to_failed", true),
        overwrite: false,
    }
}

/// Merge settings into the config map (unknown keys are kept) and write it atomically.
pub fn save_config(c: &mut Map<String, Value>, s: &Settings) -> std::io::Result<()> {
    let pairs: [(&str, Value); 20] = [
        ("last_input", s.input_dir.clone().into()),
        ("last_output", s.output_dir.clone().into()),
        ("process_images", s.images.into()),
        ("process_videos", s.videos.into()),
        ("img_format", s.img_format.clone().into()),
        ("img_quality", s.img_quality.into()),
        ("img_max_dim", s.img_max_dim.into()),
        ("quality_guard", s.quality_guard.into()),
        ("vid_codec", s.vid_codec.clone().into()),
        ("vid_quality", s.vid_quality.into()),
        ("vid_max_height", s.vid_max_height.into()),
        ("vid_fps_cap", s.vid_fps_cap.into()),
        ("vid_jobs", s.vid_jobs.into()),
        ("preserve_metadata", s.preserve_metadata.into()),
        ("scan_subfolders", s.scan_subfolders.into()),
        ("append_hash", s.append_hash.into()),
        ("copy_on_skip", s.copy_on_skip.into()),
        ("move_to_processed", s.move_processed.into()),
        ("move_to_failed", s.move_failed.into()),
        ("config_version", 4.into()),
    ];
    for (k, v) in pairs {
        c.insert(k.to_string(), v);
    }
    c.remove("downscale_1080p");
    c.remove("console_state");
    write_config(c)
}

pub fn write_config(c: &Map<String, Value>) -> std::io::Result<()> {
    let path = config_path();
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(&Value::Object(c.clone())).unwrap_or_default())?;
    std::fs::rename(&tmp, &path)
}
