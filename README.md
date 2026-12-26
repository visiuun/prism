<div align="center">

<img src="assets/prism.png" width="96" alt="Prism logo">

# Prism

**Bulk image and video compressor that uses your GPU and checks its own work.**

Point it at a folder of photos and videos and get the same folder back at a fraction of the size, with original
colours, rotation, metadata, audio tracks and subtitles intact. Every result is verified before it is kept.

[![Download](https://img.shields.io/github/v/release/visiuun/prism?label=download&color=ff3b30)](https://github.com/visiuun/prism/releases/latest)
[![License: CC BY-NC 4.0](https://img.shields.io/badge/license-CC%20BY--NC%204.0-lightgrey)](LICENSE)
![Platform](https://img.shields.io/badge/platform-Windows%2010%20%7C%2011-111113)
![Rust](https://img.shields.io/badge/rust-stable-dea584)

<img src="docs/screenshot-running.png" alt="Prism compressing a folder: photos to AVIF on the CPU while 1080p60 videos encode to AV1 on NVENC" width="100%">

</div>

## Contents

- [Why Prism 4](#why-prism-4)
- [Quick start](#quick-start)
- [How to use](#how-to-use)
- [Examples](#examples)
- [Features](#features)
- [AVIF, WebP or JPEG XL?](#avif-webp-or-jpeg-xl)
- [Screenshots](#screenshots)
- [Settings reference](#settings-reference)
- [How it works](#how-it-works)
- [Hardware and format support](#hardware-and-format-support)
- [Troubleshooting](#troubleshooting)
- [Building from source](#building-from-source)
- [License](#license)

## Why Prism 4

Prism 4 is a rewrite of Prism 3 (Python) in Rust, with the same interface and the same results, plus AVIF.

**Prism has moved from Python to Rust.** The Python app had to ship an interpreter and all of its libraries, which made
the Windows download 112 MB. The Rust version is a single exe of about 25 MB that starts faster and compresses faster.
This repository now holds the Rust code. The Python source is still available under the
[`v3.0` tag](https://github.com/visiuun/prism/tree/v3.0).

Prism 4 is Windows only for now. On macOS or Linux, keep using [Prism 3.0](https://github.com/visiuun/prism/releases/tag/v3.0).

- **One small exe.** No Python, no first-run package installs, no 100 MB bundle. It starts instantly, and the
  encoder self-test is cached, so later launches skip it.
- **Faster.** Measured on the same 36 photos (12 MP JPEGs and 6 MP PNGs), same settings, quality guard on:

  | Format | Prism 3 (Python) | Prism 4 (Rust) | Output |
  |---|---|---|---|
  | WebP | 12.2 s | **4.8 s** | same size (87.1 → 18.1 MB) |
  | JPEG | 5.2 s | **3.2 s** | **7% smaller** (33.5 → 31.2 MB, mozjpeg) |
  | JPEG XL | 29.6 s | **26.8 s** | same size (17.6 MB) |
  | AVIF | – | 27.8 s | **12.3 MB, 32% smaller than WebP** |

- **AVIF output**, including transparency, EXIF and colour profiles.
- **Drop-in.** It reads Prism 3's settings and history database, so nothing you already compressed is redone.

## Quick start

1. Download **`Prism.exe`** from the [latest release](https://github.com/visiuun/prism/releases/latest).
2. Double-click it. Nothing to install.

If FFmpeg isn't already on your PC, Prism downloads it by itself on first launch (once). The JPEG XL encoder
(`cjxl`, from the official libjxl release) is fetched the first time you pick JPEG XL.
Windows SmartScreen may warn because the exe isn't code-signed. Click **More info → Run anyway**.

## How to use

1. **Source:** the folder with your originals. Subfolders are included (toggle in *Behaviour*).
2. **Destination:** an empty or existing folder for the results. The folder structure is mirrored.
3. Choose image and video settings, or keep the defaults.
4. Press **Start**.

Your originals are never modified or deleted. Prism only writes to the destination, and only moves
originals if you turn on *Move originals to PROCESSED*.

While it runs you can **Pause**, which freezes every encoder process instantly, even mid-frame, and
**Resume** later. **Stop** discards anything half-written and keeps everything already finished.
Progress also shows on the taskbar icon.

**Re-runs are instant.** Prism remembers every file it has compressed (by content, not by name), so
running the same folder again only processes new or changed files. Files that couldn't get smaller
are remembered too, so they aren't retried at the same settings.

### Watch folder

**Behaviour → Watch folder** compresses new files automatically as they arrive in a folder, for
example a camera import, screenshot or download folder. Prism waits until each file has finished
copying before it touches it. Turn on *Start automatically with Prism* to resume watching on every launch.

## Examples

Starting points for common jobs. Everything not listed stays at its default.

| Goal | Images | Videos | Behaviour |
|---|---|---|---|
| **Shrink a phone camera roll** (default) | WebP · Quality 75 | Auto (AV1 on modern GPUs) · CQ 28 | Preserve metadata **on** |
| **Smallest files, still sharp** | AVIF · Quality 75 | AV1 · CQ 30 | |
| **Archive with no visible loss** | JPEG XL · Quality 90 | HEVC · CQ 22 | Quality guard **on**, Copy originals that can't shrink **on** |
| **Share or upload** (small, opens anywhere) | JPEG · Quality 80 · Max 1440p | H.264 · CQ 28 · Max 1080p | Preserve metadata **off** (strips GPS) |
| **Free up as much space as possible** | AVIF · Quality 60 · Max 4K | AV1 · CQ 34 · Max 1080p · Limit to 30 fps | |
| **Screenshots and graphics** | Original (PNG stays lossless) or WebP | – | Prism switches to lossless automatically when it's smaller |
| **Old camcorder footage** (interlaced, AVI, MPEG) | – | HEVC · CQ 26 | Deinterlacing and timestamp repair happen automatically |

A few concrete cases:

- `IMG_2041.jpg`, a rotated portrait with GPS, becomes `IMG_2041_1a2b3c4d.avif`. It shows upright everywhere
  and keeps the GPS and camera EXIF. The original is untouched.
- `IMG_7731.HEIC` from an iPhone becomes a WebP or AVIF that opens everywhere, upright, with its EXIF.
- `VID_20260914.mp4` (1080p60 H.264 from a phone) becomes `VID_20260914_9f8e7d6c.mkv` in AV1 10-bit.
  Its audio is copied untouched if it's already efficient, and its chapters and subtitles are kept. The
  file is decoded end to end before it replaces anything.
- With content hashes turned off, `photo.jpg` and `photo.png` in the same folder still don't overwrite each other.
  They become `photo_jpg.webp` and `photo_png.webp`.

## Features

**Speed**
- **NVIDIA zero-copy pipeline.** Video is decoded on NVDEC, scaled and deinterlaced in VRAM (`scale_cuda`,
  `bwdif_cuda`) and encoded on NVENC without frames ever touching system RAM.
- **Every hardware encoder.** NVENC, AMD AMF and Intel Quick Sync, with CPU fallback (SVT-AV1, x265, x264).
  Each is self-tested and only working ones are offered. The test is cached per FFmpeg build and GPU driver.
- **Parallel everything.** Several videos at once on the GPU while every CPU core compresses images in separate
  worker processes. At the end of a batch, idle cores are handed to the last images still encoding.
- **Native codecs.** libwebp, mozjpeg, rav1e (AVIF), libjxl, oxipng and SIMD Lanczos resizing, all from one exe.

**Accuracy**
- **Quality guard.** Each image is decoded and scored against the original with SSIM on its *most detailed*
  areas, where compression damage shows first. If fine detail was lost it re-encodes at higher quality,
  and it never keeps a result that fails the check.
- **Correct colours.** ICC profiles are kept, or converted to sRGB where a format can't carry them. CMYK JPEGs
  are converted through their own profile. 16-bit, greyscale and palette images are all handled properly.
- **Correct rotation.** EXIF orientation (and HEIF/AVIF rotation) is applied to the pixels and reset in place,
  so the result displays upright everywhere without breaking the camera's maker notes.
- **Transparency and animation.** Alpha is preserved (JPEG falls back to WebP), and animated GIF/WebP/APNG
  keep every frame and its timing.
- **Lossless where it wins.** Screenshots and graphics are tried losslessly and kept that way when it's smaller.

**Reliability**
- **Nothing is ever lost.** Outputs are written to a temp file and only renamed into place after they pass
  verification. A result that isn't smaller than the original is discarded. Truncated files are refused,
  never "compressed" with grey padding.
- **Videos are verified.** Duration, audio track count and a decode of the final seconds are checked before a
  video is accepted. A failing encoder automatically falls back to the next decode mode or encoder.
- **Everything survives.** All audio tracks, subtitles (text and image), attachments, chapters and metadata are carried over.
- **Crash-proof batches.** Every image is decoded in a separate worker process. A file that crashes a decoder only
  restarts that worker and is retried; if it keeps crashing it's moved to `FAILED` and the batch continues.
- **No orphans.** Workers and FFmpeg run inside a Windows job object, so they stop with Prism even if it is killed.

**Comfort**
- Pure-black OLED interface with live per-file progress, FPS and speed, plus a colour-coded activity log.
- Pause, resume and stop at any moment. It can shut down when finished, and it keeps the PC awake while working.
- Daily log files, kept for 14 days (**Open logs**).

## AVIF, WebP or JPEG XL?

All three beat JPEG easily. In Prism's quality guard tests on photos, at the same quality setting:

| | WebP | AVIF | JPEG XL |
|---|---|---|---|
| Size (36-photo set) | 18.1 MB | **12.3 MB** | 17.6 MB |
| Encode speed | **fastest** | ~6× slower | ~6× slower |
| Opens in | everything | browsers, Windows 11, Android, iOS 16+ | Safari, some viewers |
| Transparency | yes | yes | yes |
| Best for | everyday use, sharing | the smallest photo library | archives at very high quality |

So AVIF isn't just *as good as* WebP: for photos it's usually noticeably smaller at the same visual quality,
at the cost of slower encoding. For screenshots and flat graphics Prism keeps them lossless (as WebP), because
that is where AVIF is weakest.

## Screenshots

| Ready | Finished |
|---|---|
| ![Prism ready to start](docs/screenshot-idle.png) | ![Prism after a completed session](docs/screenshot-done.png) |

<p align="center"><img src="docs/screenshot-watch.png" width="520" alt="Watch folder dialog"></p>

## Settings reference

### Images

| Setting | What it does |
|---|---|
| **Format** | **WebP** is the best all-rounder. **AVIF** gives the smallest photos but encodes slower. **JPEG XL** is excellent at high quality, but check your viewers support it. **JPEG** has maximum compatibility. **Original** keeps each file's format (PNG stays lossless). |
| **Quality** (30–95) | Applied exactly as set. 75–85 is visually lossless for most photos. |
| **Max resolution** | Downscales the long edge to 4K / 1440p / 1080p. Smaller images are never upscaled. |
| **Quality guard** | SSIM check on the most detailed tiles, with an automatic re-encode if detail was lost. |

### Videos

| Setting | What it does |
|---|---|
| **Codec** | **Auto** picks the best your hardware can do (AV1 → HEVC → H.264, GPU before CPU). Output is always `.mkv`. |
| **Quality (CQ)** (18–40) | Constant quality: lower is better. 28 is the default, 22 is archival. Bitrate follows the content, with no caps. |
| **Max resolution** | 4K / 1440p / 1080p / 720p bound on the short edge, so portrait phone video is limited the same way as landscape. |
| **Limit to 30 fps** | Drops whole frames only (60→30, 50→25), so motion stays smooth. |
| **Parallel videos** | How many videos encode at once. Modern NVIDIA cards handle 2–4 comfortably. |

### Behaviour

| Setting | Default | What it does |
|---|---|---|
| Preserve metadata | on | EXIF, GPS, XMP, chapters and file dates. Colour profiles are always kept. |
| Scan subfolders | on | Recurse into subfolders and mirror them in the destination. |
| Add content hash to names | on | `photo_1a2b3c4d.webp`: unique names and safe re-runs. |
| Copy originals that can't shrink | off | So the destination always holds a complete set. |
| Move originals to PROCESSED | off | Moves each finished original into a `PROCESSED` subfolder next to it. |
| Move failures to FAILED | on | Moves files that couldn't be processed into `FAILED` for a look later. |
| Re-compress everything | off | Ignores history for this session only. |
| Shut down when finished | off | 60-second countdown you can cancel. |

## How it works

```
scan ──► fingerprint ──► plan ──► compress ──► verify ──► commit
         (cached)        skip:    images: worker   SSIM /    temp file
                         history, processes        decode    renamed
                         dupes,   videos: FFmpeg   check     into place
                         tiny     on the GPU
```

- **Fingerprint.** SHA-1 of the file content (sampled for files over 50 MB), cached by path, size and mtime.
  Renaming or moving a file doesn't make Prism forget it. The format is identical to Prism 3's.
- **Images.** Each worker process decodes (zune-jpeg, png, libwebp, rav1d for AVIF, jxl-oxide for JPEG XL,
  FFmpeg for HEIC), applies orientation, normalises colour, resizes, then encodes in memory. The quality guard
  scores the result and re-encodes up to two more times if needed. The smaller of lossless and lossy wins.
  The result is written only if it beats the original.
- **Videos.** Probe the streams with ffprobe, plan scaling, frame rate and deinterlacing, and pick the decode mode
  (CUDA zero-copy, then NVDEC, then hardware auto, then software). Then run FFmpeg with a constant-quality encode,
  carry every stream over, and verify the output. On failure it retries without problem subtitles, with AAC
  instead of Opus, or with the next encoder.

Settings, history and logs live in `%APPDATA%\Prism`, shared with Prism 3. **Reset history** forgets which files
were already compressed.

## Hardware and format support

| Encoder | Codecs | Notes |
|---|---|---|
| NVIDIA NVENC | AV1 (RTX 40/50), HEVC, H.264 | 10-bit, full zero-copy CUDA pipeline |
| AMD AMF | AV1 (RX 7000+), HEVC, H.264 | |
| Intel Quick Sync | AV1 (Arc / Core Ultra), HEVC, H.264 | |
| CPU | SVT-AV1, x265, x264 | Fallback, when your FFmpeg build includes them |

Encoders are detected and test-encoded, so you only ever see ones that work on your machine.

**Image input:** JPEG, PNG, WebP, GIF, BMP, TIFF, HEIC/HEIF, AVIF (including tiled grids), JPEG XL.
**Image output:** AVIF, WebP, JPEG XL, JPEG, PNG, and animated WebP/GIF.
**Video input:** MP4, MKV, MOV, AVI, WebM, FLV, MTS/M2TS/TS, M4V, WMV, 3GP, MPEG.
**Video output:** MKV (AV1 / HEVC / H.264 with Opus, AAC or the original audio).

RAW camera files are skipped on purpose. Multi-page TIFFs and animated JPEG XL files are kept as-is so nothing is lost.

## Troubleshooting

| Problem | Fix |
|---|---|
| **FFmpeg chip says "missing"** | Check your internet connection and restart Prism, or install FFmpeg (`winget install Gyan.FFmpeg`). |
| **Encoder chip shows a CPU encoder on an NVIDIA PC** | Update your GPU driver. NVENC needs a driver at least as new as your FFmpeg build. |
| **JPEG XL falls back to WebP** | Prism couldn't download `cjxl`. Put `cjxl.exe` next to `Prism.exe` or in `%APPDATA%\Prism\bin`. |
| **HEIC files fail** | HEIC is decoded through FFmpeg; make sure the FFmpeg chip is green. |
| **A file was skipped as "already optimal"** | The compressed version wasn't smaller. Turn on *Copy originals that can't shrink* if you want it in the destination anyway. |
| **Want to redo everything** | Turn on *Re-compress everything* for one run, or press **Reset history**. |

The full details of every run are in the log files (**Activity → Open logs**).

## Building from source

You need Rust (stable, MSVC toolchain) and NASM for the AV1 assembly. NASM doesn't need installing:

```powershell
git clone https://github.com/visiuun/prism.git
cd prism
./scripts/get-nasm.ps1        # portable NASM into .tools/ (used via .cargo/config.toml)
cargo build --release         # target/release/prism.exe
```

For a release exe that needs no Visual C++ runtime, build with
`$env:CARGO_ENCODED_RUSTFLAGS = "-Ctarget-feature=+crt-static"`. Publishing a GitHub release runs
[`.github/workflows/build.yml`](.github/workflows/build.yml), which builds and attaches `Prism.exe`.

`prism --cli --in <folder> --out <folder> [--format avif|webp|jxl|jpeg|original] [--quality 75]` runs a batch
without the window, which is handy for scripts.

**Project layout**

| Path | Purpose |
|---|---|
| `src/main.rs` | Entry point: window, `--cli` batch mode, `--worker` image worker |
| `src/session.rs` | Batch run: scan, fingerprint, plan, schedule, bookkeeping |
| `src/img/` | Image pipeline: decoders, encoders, colour, metadata, quality guard |
| `src/video.rs` | FFmpeg probe, encode with fallbacks, verify |
| `src/workers.rs` | Image worker processes and the crash-tolerant pool |
| `src/control.rs` | Pause / resume / cancel through process suspension and a job object |
| `src/hw.rs` | FFmpeg / encoder / GPU detection and tool downloads |
| `src/history.rs` | Fingerprints and the SQLite history (Prism 3 compatible) |
| `src/watch.rs` | Watch folder |
| `src/ui/` | The egui interface |

## License

Prism is © 2026 [visiuun](https://github.com/visiuun) and licensed under
[**CC BY-NC 4.0**](LICENSE).

- ✅ Use, modify, fork and share it freely for any **non-commercial** purpose.
- ✅ **Credit is mandatory.** Name *"Prism by visiuun"*, link this repository and the license, and say if you changed it.
- ❌ **No commercial use.** No selling it, bundling it into paid products or services, or using it for monetary gain.

For commercial licensing, open an issue to get in touch.

Prism bundles open-source codecs under their own licenses (libwebp, mozjpeg, rav1e, rav1d, Little CMS, SQLite,
jxl-oxide, oxipng and others; see `Cargo.lock`). FFmpeg and cjxl are downloaded separately from their official builds.

Created by Visiuun.
