//! Hardware, FFmpeg and encoder discovery.
//!
//! Every candidate encoder is test-encoded once, so only working ones are offered.
//! Results are cached per FFmpeg build and GPU driver, which makes later launches instant.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::util::{app_data_dir, command, run_capture};

pub type LogFn = std::sync::Arc<dyn Fn(&str, String) + Send + Sync>;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Encoder {
    pub name: String,
    /// av1 | hevc | h264
    pub family: String,
    /// nvidia | amd | intel | apple | cpu
    pub vendor: String,
    pub label: String,
    /// Index into `encoder_tiers()` that passed the self-test.
    pub tier: usize,
    pub ten_bit: bool,
}

impl Encoder {
    pub fn is_gpu(&self) -> bool {
        self.vendor != "cpu"
    }

    pub fn pix_fmt(&self) -> &'static str {
        match (self.ten_bit, self.is_gpu()) {
            (true, true) => "p010le",
            (true, false) => "yuv420p10le",
            (false, true) => "nv12",
            (false, false) => "yuv420p",
        }
    }
}

pub const ENCODER_CANDIDATES: [(&str, &str, &str, &str); 14] = [
    ("av1_nvenc", "av1", "nvidia", "NVIDIA AV1 · NVENC"),
    ("hevc_nvenc", "hevc", "nvidia", "NVIDIA HEVC · NVENC"),
    ("h264_nvenc", "h264", "nvidia", "NVIDIA H.264 · NVENC"),
    ("av1_amf", "av1", "amd", "AMD AV1 · AMF"),
    ("hevc_amf", "hevc", "amd", "AMD HEVC · AMF"),
    ("h264_amf", "h264", "amd", "AMD H.264 · AMF"),
    ("av1_qsv", "av1", "intel", "Intel AV1 · Quick Sync"),
    ("hevc_qsv", "hevc", "intel", "Intel HEVC · Quick Sync"),
    ("h264_qsv", "h264", "intel", "Intel H.264 · Quick Sync"),
    ("hevc_videotoolbox", "hevc", "apple", "Apple HEVC · VideoToolbox"),
    ("h264_videotoolbox", "h264", "apple", "Apple H.264 · VideoToolbox"),
    ("libsvtav1", "av1", "cpu", "CPU AV1 · SVT-AV1"),
    ("libx265", "hevc", "cpu", "CPU HEVC · x265"),
    ("libx264", "h264", "cpu", "CPU H.264 · x264"),
];

/// Map the HEVC-equivalent quality slider onto each codec's native scale.
pub fn family_quality(family: &str, q: u32) -> u32 {
    match family {
        "av1" => ((q as f64 * 63.0 / 51.0).round() as u32).min(63),
        "h264" => q.saturating_sub(4),
        _ => q,
    }
}

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

/// Option sets from richest to most conservative; detection picks the first that works.
pub fn encoder_tiers(name: &str, family: &str, q: u32) -> Vec<Vec<String>> {
    let fq = family_quality(family, q);
    let fqs = fq.to_string();
    if name.ends_with("_nvenc") {
        let base = s(&["-rc", "vbr", "-cq", &fqs, "-b:v", "0"]);
        let mut t0 = s(&["-preset", "p7", "-tune", "hq"]);
        t0.extend(base.clone());
        t0.extend(s(&[
            "-multipass",
            "qres",
            "-spatial-aq",
            "1",
            "-temporal-aq",
            "1",
            "-aq-strength",
            "8",
            "-rc-lookahead",
            "32",
            "-b_ref_mode",
            "middle",
        ]));
        let mut t1 = s(&["-preset", "p6", "-tune", "hq"]);
        t1.extend(base.clone());
        t1.extend(s(&["-spatial-aq", "1", "-rc-lookahead", "20"]));
        return vec![t0, t1, base];
    }
    if name.ends_with("_amf") {
        let qp = if family == "av1" {
            (fq as f64 * 255.0 / 63.0).round() as u32
        } else {
            fq
        };
        let qps = qp.to_string();
        let cqp = s(&["-rc", "cqp", "-qp_i", &qps, "-qp_p", &qps]);
        let mut t0 = s(&["-quality", "quality"]);
        t0.extend(cqp.clone());
        if family != "av1" {
            t0.extend(s(&["-qp_b", &(qp + 2).min(51).to_string()]));
        }
        return vec![t0, cqp];
    }
    if name.ends_with("_qsv") {
        let qs = q.to_string();
        return vec![s(&["-preset", "veryslow", "-global_quality", &qs]), s(&["-global_quality", &qs])];
    }
    if name.ends_with("_videotoolbox") {
        let qv = (100.0 - fq as f64 * 1.6).round().clamp(1.0, 100.0) as u32;
        let qvs = qv.to_string();
        return vec![s(&["-q:v", &qvs, "-allow_sw", "0"]), s(&["-q:v", &qvs])];
    }
    match name {
        "libsvtav1" => vec![s(&["-preset", "6", "-crf", &fqs, "-svtav1-params", "tune=0"]), s(&["-crf", &fqs])],
        "libx265" => vec![
            s(&["-preset", "medium", "-crf", &fqs, "-x265-params", "log-level=error"]),
            s(&["-crf", &fqs]),
        ],
        _ => vec![s(&["-preset", "slow", "-crf", &fqs]), s(&["-crf", &fqs])],
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Hardware {
    pub ffmpeg: Option<PathBuf>,
    pub ffprobe: Option<PathBuf>,
    pub ffmpeg_version: String,
    pub encoders: Vec<Encoder>,
    pub cuda: bool,
    pub cuda_deint: bool,
    pub opus: bool,
    pub gpu_name: String,
    pub gpu_driver: String,
    pub vram_gb: f64,
    pub cpu_name: String,
    pub cpu_threads: usize,
    pub ram_total_gb: f64,
    pub ram_free_gb: f64,
    /// True when the encoder list came from the cache instead of a fresh self-test.
    #[serde(skip)]
    pub cached: bool,
}

impl Hardware {
    /// Encoders to try for a codec preference, best first.
    pub fn chain(&self, pref: &str) -> Vec<Encoder> {
        let order: [&str; 3] = match pref {
            "hevc" => ["hevc", "av1", "h264"],
            "h264" => ["h264", "hevc", "av1"],
            _ => ["av1", "hevc", "h264"],
        };
        let rank = |f: &str| order.iter().position(|x| *x == f).unwrap_or(3);
        let mut v = self.encoders.clone();
        if pref == "auto" || !["av1", "hevc", "h264"].contains(&pref) {
            v.sort_by_key(|e| (!e.is_gpu(), rank(&e.family)));
        } else {
            v.sort_by_key(|e| (e.family != pref, !e.is_gpu(), rank(&e.family)));
        }
        v
    }
}

fn exe(name: &str) -> String {
    if cfg!(windows) { format!("{name}.exe") } else { name.to_string() }
}

fn tool_works(path: &Path, arg: &str) -> bool {
    path.is_file()
        && run_capture(command(path).args(["-hide_banner", arg]), Duration::from_secs(6))
            .map(|o| o.status.success())
            .unwrap_or(false)
}

fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join(exe(name))).find(|p| p.is_file())
}

fn exe_dir() -> Option<PathBuf> {
    std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf))
}

pub fn tools_dir() -> PathBuf {
    app_data_dir().join("bin")
}

pub fn find_ffmpeg() -> Option<PathBuf> {
    let name = exe("ffmpeg");
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(d) = exe_dir() {
        candidates.push(d.join(&name));
    }
    if let Some(p) = which("ffmpeg") {
        candidates.push(p);
    }
    if cfg!(windows) {
        let local = std::env::var("LOCALAPPDATA").unwrap_or_default();
        let home = std::env::var("USERPROFILE").unwrap_or_default();
        let pf = std::env::var("ProgramFiles").unwrap_or_else(|_| r"C:\Program Files".into());
        candidates.push(Path::new(&local).join(r"Microsoft\WinGet\Links").join(&name));
        candidates.push(Path::new(&home).join(r"scoop\shims").join(&name));
        candidates.push(PathBuf::from(r"C:\ProgramData\chocolatey\bin\ffmpeg.exe"));
        candidates.push(PathBuf::from(r"C:\ffmpeg\bin\ffmpeg.exe"));
        candidates.push(Path::new(&pf).join(r"ffmpeg\bin").join(&name));
    } else {
        candidates.push(PathBuf::from("/opt/homebrew/bin/ffmpeg"));
        candidates.push(PathBuf::from("/usr/local/bin/ffmpeg"));
        candidates.push(PathBuf::from("/usr/bin/ffmpeg"));
    }
    candidates.push(tools_dir().join(&name));
    let mut seen = std::collections::HashSet::new();
    candidates
        .into_iter()
        .find(|c| seen.insert(crate::util::norm_key(c)) && tool_works(c, "-version"))
}

/// ffprobe next to ffmpeg (WinGet links, gyan builds), on PATH, or in Prism's own folder.
pub fn find_ffprobe(ffmpeg: Option<&Path>) -> Option<PathBuf> {
    let name = exe("ffprobe");
    let mut candidates = Vec::new();
    if let Some(dir) = ffmpeg.and_then(Path::parent) {
        candidates.push(dir.join(&name));
    }
    if let Some(p) = which("ffprobe") {
        candidates.push(p);
    }
    candidates.push(tools_dir().join(&name));
    candidates.into_iter().find(|c| tool_works(c, "-version"))
}

/// Download a zip and pull the named executables out of it (Windows: curl.exe + tar.exe ship with the OS).
fn fetch_zip(url: &str, wanted: &[&str], dest_dir: &Path, log: Option<&LogFn>) -> bool {
    if !cfg!(windows) {
        return false;
    }
    let _ = std::fs::create_dir_all(dest_dir);
    let work = dest_dir.join(format!("~prism_{}.dl", crate::util::random_hex()));
    let _ = std::fs::create_dir_all(&work);
    let zip = work.join("pkg.zip");
    let host = url.split('/').nth(2).unwrap_or(url);
    if let Some(l) = log {
        l("info", format!("Downloading from {host}…"));
    }
    let sys = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let curl = Path::new(&sys).join(r"System32\curl.exe");
    let ok = run_capture(
        command(&curl)
            .args(["-sSfL", "--retry", "2", "-A", "Prism", "-o"])
            .arg(&zip)
            .arg(url),
        Duration::from_secs(600),
    )
    .map(|o| o.status.success())
    .unwrap_or(false);
    let mut found = 0;
    if ok {
        // The zip crate handles Deflate64 (libjxl's archives), which Windows' tar.exe cannot.
        match extract_from_zip(&zip, wanted, dest_dir) {
            Ok(n) => found = n,
            Err(e) => {
                if let Some(l) = log {
                    l("warn", format!("Could not unpack the download from {host}: {e}"));
                }
            }
        }
    } else if let Some(l) = log {
        l("warn", format!("Download from {host} failed."));
    }
    let _ = std::fs::remove_dir_all(&work);
    found == wanted.len()
}

/// Copy the named files (matched by file name, anywhere in the archive) into `dest_dir`.
fn extract_from_zip(zip: &Path, wanted: &[&str], dest_dir: &Path) -> Result<usize, String> {
    let file = std::fs::File::open(zip).map_err(|e| e.to_string())?;
    let mut archive = zip::ZipArchive::new(std::io::BufReader::new(file)).map_err(|e| e.to_string())?;
    let mut found = 0;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| e.to_string())?;
        let full = entry.name().map(|n| n.to_string()).unwrap_or_default();
        let name = full.rsplit(['/', '\\']).next().unwrap_or("").to_string();
        let Some(w) = wanted.iter().find(|w| w.eq_ignore_ascii_case(&name)) else {
            continue;
        };
        let dst = dest_dir.join(w);
        let part = dest_dir.join(format!("{w}.part"));
        let mut out = std::fs::File::create(&part).map_err(|e| e.to_string())?;
        std::io::copy(&mut entry, &mut out).map_err(|e| e.to_string())?;
        drop(out);
        std::fs::rename(&part, &dst).map_err(|e| e.to_string())?;
        found += 1;
    }
    Ok(found)
}

/// Fetch a static FFmpeg + ffprobe into Prism's own folder (Windows only).
pub fn download_ffmpeg(log: Option<&LogFn>) -> Option<PathBuf> {
    let dir = tools_dir();
    for url in [
        "https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.zip",
        "https://github.com/BtbN/FFmpeg-Builds/releases/download/latest/ffmpeg-master-latest-win64-gpl.zip",
    ] {
        if fetch_zip(url, &["ffmpeg.exe", "ffprobe.exe"], &dir, log) && tool_works(&dir.join("ffmpeg.exe"), "-version") {
            return Some(dir.join("ffmpeg.exe"));
        }
    }
    None
}

/// The reference JPEG XL encoder (libjxl's cjxl), found or fetched on first use.
pub fn find_cjxl(allow_download: bool, log: Option<&LogFn>) -> Option<PathBuf> {
    let name = exe("cjxl");
    let mut candidates = Vec::new();
    if let Some(d) = exe_dir() {
        candidates.push(d.join(&name));
    }
    candidates.push(tools_dir().join(&name));
    if let Some(p) = which("cjxl") {
        candidates.push(p);
    }
    if let Some(p) = candidates.into_iter().find(|c| tool_works_plain(c)) {
        return Some(p);
    }
    if allow_download
        && fetch_zip(
            "https://github.com/libjxl/libjxl/releases/latest/download/jxl-x64-windows-static.zip",
            &["cjxl.exe"],
            &tools_dir(),
            log,
        )
    {
        let p = tools_dir().join(&name);
        if tool_works_plain(&p) {
            return Some(p);
        }
    }
    None
}

fn tool_works_plain(path: &Path) -> bool {
    path.is_file()
        && run_capture(command(path).arg("--version"), Duration::from_secs(6))
            .map(|o| o.status.success())
            .unwrap_or(false)
}

fn test_encoder(ffmpeg: &Path, cand: (&str, &str, &str, &str)) -> Option<Encoder> {
    let (name, family, vendor, label) = cand;
    let tiers = encoder_tiers(name, family, 28);
    let depths: &[bool] = if family != "h264" { &[true, false] } else { &[false] };
    for &ten_bit in depths {
        let mut enc = Encoder {
            name: name.into(),
            family: family.into(),
            vendor: vendor.into(),
            label: label.into(),
            tier: 0,
            ten_bit,
        };
        for (tier, args) in tiers.iter().enumerate() {
            let mut cmd = command(ffmpeg);
            cmd.args([
                "-hide_banner",
                "-nostdin",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=640x360:r=30:d=0.5",
                "-vf",
            ])
            .arg(format!("format={}", enc.pix_fmt()))
            .args(["-c:v", name])
            .args(args)
            .args(["-f", "null", "-"]);
            if run_capture(&mut cmd, Duration::from_secs(30))
                .map(|o| o.status.success())
                .unwrap_or(false)
            {
                enc.tier = tier;
                return Some(enc);
            }
        }
    }
    None
}

#[cfg(windows)]
fn cpu_name() -> String {
    let out = run_capture(
        command("reg").args([
            "query",
            r"HKLM\HARDWARE\DESCRIPTION\System\CentralProcessor\0",
            "/v",
            "ProcessorNameString",
        ]),
        Duration::from_secs(3),
    );
    out.and_then(|o| {
        String::from_utf8_lossy(&o.stdout)
            .lines()
            .find(|l| l.contains("ProcessorNameString"))
            .and_then(|l| l.split("REG_SZ").nth(1))
            .map(|s| s.trim().to_string())
    })
    .unwrap_or_else(|| "CPU".into())
}

#[cfg(not(windows))]
fn cpu_name() -> String {
    if let Ok(s) = std::fs::read_to_string("/proc/cpuinfo") {
        if let Some(l) = s.lines().find(|l| l.starts_with("model name")) {
            return l.split(':').nth(1).unwrap_or("CPU").trim().to_string();
        }
    }
    run_capture(command("sysctl").args(["-n", "machdep.cpu.brand_string"]), Duration::from_secs(3))
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "CPU".into())
}

#[cfg(windows)]
fn ram_gb() -> (f64, f64) {
    use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut st = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    unsafe {
        if GlobalMemoryStatusEx(&mut st).is_ok() {
            return (st.ullTotalPhys as f64 / 1073741824.0, st.ullAvailPhys as f64 / 1073741824.0);
        }
    }
    (0.0, 0.0)
}

#[cfg(not(windows))]
fn ram_gb() -> (f64, f64) {
    let mut total = 0.0;
    let mut avail = 0.0;
    if let Ok(s) = std::fs::read_to_string("/proc/meminfo") {
        for l in s.lines() {
            let kb = |l: &str| l.split_whitespace().nth(1).and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0) / 1048576.0;
            if l.starts_with("MemTotal:") {
                total = kb(l);
            } else if l.starts_with("MemAvailable:") {
                avail = kb(l);
            }
        }
    }
    (total, avail)
}

fn gpu_info(hw: &mut Hardware) {
    if let Some(o) = run_capture(
        command("nvidia-smi").args(["--query-gpu=name,driver_version,memory.total", "--format=csv,noheader,nounits"]),
        Duration::from_secs(5),
    ) {
        let text = String::from_utf8_lossy(&o.stdout);
        if o.status.success() {
            if let Some(line) = text.lines().next() {
                let parts: Vec<&str> = line.split(',').map(str::trim).collect();
                if parts.len() >= 3 {
                    hw.gpu_name = parts[0].to_string();
                    hw.gpu_driver = parts[1].to_string();
                    hw.vram_gb = parts[2].parse::<f64>().unwrap_or(0.0) / 1024.0;
                    return;
                }
            }
        }
    }
    #[cfg(windows)]
    {
        if let Some(o) = run_capture(
            command("powershell").args([
                "-NoProfile",
                "-Command",
                "(Get-CimInstance Win32_VideoController | Select-Object -First 1).Name",
            ]),
            Duration::from_secs(8),
        ) {
            hw.gpu_name = String::from_utf8_lossy(&o.stdout).trim().to_string();
        }
    }
}

fn file_stamp(p: &Path) -> String {
    std::fs::metadata(p)
        .map(|m| {
            let t = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            format!("{}|{}|{}", p.display(), m.len(), t)
        })
        .unwrap_or_default()
}

#[derive(Serialize, Deserialize)]
struct Cache {
    key: String,
    hw: Hardware,
}

fn cache_path() -> PathBuf {
    app_data_dir().join("hardware.json")
}

/// Detect everything. Encoder self-tests are cached per FFmpeg build + GPU driver.
pub fn detect_hardware(log: Option<&LogFn>, allow_download: bool, use_cache: bool) -> Hardware {
    let (gpu_tx, gpu_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut g = Hardware::default();
        gpu_info(&mut g);
        let _ = gpu_tx.send(g);
    });
    let mut hw = Hardware {
        cpu_name: cpu_name(),
        cpu_threads: std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4),
        ..Default::default()
    };
    (hw.ram_total_gb, hw.ram_free_gb) = ram_gb();

    hw.ffmpeg = find_ffmpeg();
    if hw.ffmpeg.is_none() && allow_download {
        hw.ffmpeg = download_ffmpeg(log);
    }
    hw.ffprobe = find_ffprobe(hw.ffmpeg.as_deref());
    if hw.ffmpeg.is_some() && hw.ffprobe.is_none() && allow_download {
        // Older Prism builds fetched ffmpeg.exe alone; get the matching ffprobe too.
        if download_ffmpeg(log).is_some() {
            hw.ffprobe = find_ffprobe(Some(&tools_dir().join(exe("ffmpeg"))));
        }
    }
    let gpu = gpu_rx.recv_timeout(Duration::from_secs(10)).unwrap_or_default();
    hw.gpu_name = gpu.gpu_name;
    hw.gpu_driver = gpu.gpu_driver;
    hw.vram_gb = gpu.vram_gb;

    let Some(ffmpeg) = hw.ffmpeg.clone() else { return hw };
    let key = format!(
        "{}|{}|{}|{}",
        crate::util::APP_VERSION,
        file_stamp(&ffmpeg),
        hw.gpu_name,
        hw.gpu_driver
    );
    if use_cache {
        if let Some(c) = std::fs::read_to_string(cache_path())
            .ok()
            .and_then(|s| serde_json::from_str::<Cache>(&s).ok())
        {
            if c.key == key {
                hw.ffmpeg_version = c.hw.ffmpeg_version;
                hw.encoders = c.hw.encoders;
                hw.cuda = c.hw.cuda;
                hw.cuda_deint = c.hw.cuda_deint;
                hw.opus = c.hw.opus;
                hw.cached = true;
                return hw;
            }
        }
    }

    let text = |args: &[&str]| {
        run_capture(command(&ffmpeg).args(args), Duration::from_secs(10))
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default()
    };
    let first = text(&["-hide_banner", "-version"]).lines().next().unwrap_or("").to_string();
    hw.ffmpeg_version = match first.split(" version ").nth(1) {
        Some(rest) => rest.split(' ').next().unwrap_or("").to_string(),
        None => first,
    };
    let listed = text(&["-hide_banner", "-encoders"]);
    let filters = text(&["-hide_banner", "-filters"]);
    let has = |list: &str, name: &str| list.split_whitespace().any(|w| w == name);
    hw.opus = has(&listed, "libopus");
    let present: Vec<_> = ENCODER_CANDIDATES.iter().copied().filter(|c| has(&listed, c.0)).collect();

    // Self-test four at a time.
    let mut results: Vec<Option<Encoder>> = vec![None; present.len()];
    for (chunk_i, chunk) in present.chunks(4).enumerate() {
        let handles: Vec<_> = chunk
            .iter()
            .map(|&c| {
                let f = ffmpeg.clone();
                std::thread::spawn(move || test_encoder(&f, c))
            })
            .collect();
        for (i, h) in handles.into_iter().enumerate() {
            results[chunk_i * 4 + i] = h.join().ok().flatten();
        }
    }
    hw.encoders = results.into_iter().flatten().collect();

    if let Some(nv) = hw.encoders.iter().find(|e| e.vendor == "nvidia").cloned() {
        if has(&filters, "scale_cuda") {
            let mut cmd = command(&ffmpeg);
            cmd.args([
                "-hide_banner",
                "-nostdin",
                "-loglevel",
                "error",
                "-init_hw_device",
                "cuda=cu",
                "-filter_hw_device",
                "cu",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=640x360:r=30:d=0.3",
                "-vf",
            ])
            .arg(format!("hwupload_cuda,scale_cuda=format={}", nv.pix_fmt()))
            .args(["-c:v", &nv.name, "-f", "null", "-"]);
            hw.cuda = run_capture(&mut cmd, Duration::from_secs(30))
                .map(|o| o.status.success())
                .unwrap_or(false);
            hw.cuda_deint = hw.cuda && has(&filters, "bwdif_cuda");
        }
    }
    if let Ok(s) = serde_json::to_string(&Cache { key, hw: hw.clone() }) {
        let _ = std::fs::write(cache_path(), s);
    }
    hw
}
