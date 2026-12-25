//! Thin wrapper around the ffmpeg / ffprobe executables: locate them, probe
//! sources, build argument lists, and run encodes while reporting progress.

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};

use crate::install;
use crate::plan::{EncodePlan, MediaInfo, RateControl};
use crate::{jobs, NoWindow};

#[derive(Debug, Clone)]
pub struct Tools {
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
}

/// Shown when ffmpeg is missing and the user asked for a terminal-only run.
/// The GUI never shows this: it offers to install ffmpeg instead.
pub const INSTALL_HELP: &str = "\
ffmpeg was not found. Let resizer install it for you:
  resizer-cli install-ffmpeg            (shows the options for your system)
  resizer-cli install-ffmpeg --method download
Or open the graphical interface (run `resizer`) and follow the setup screen.";

/// Locate ffmpeg + ffprobe, in order: explicit path, FFMPEG_PATH, the copy
/// this program installed for itself, the system PATH, and finally next to
/// our own executable (a portable folder still works, but is never required).
pub fn find_tools(explicit: Option<&Path>) -> Result<Tools, String> {
    for c in candidate_paths(explicit) {
        let probe = sibling_ffprobe(&c);
        if runs(&c) && runs(&probe) {
            return Ok(Tools {
                ffmpeg: c,
                ffprobe: probe,
            });
        }
    }
    Err(INSTALL_HELP.to_string())
}

/// Every place ffmpeg might live, in priority order.
pub fn candidate_paths(explicit: Option<&Path>) -> Vec<PathBuf> {
    // An explicit choice (--ffmpeg or FFMPEG_PATH) is authoritative: if the
    // user names a build, silently running a different one would be wrong.
    if let Some(p) = explicit {
        return vec![p.to_path_buf()];
    }
    if let Some(p) = std::env::var_os("FFMPEG_PATH") {
        return vec![PathBuf::from(p)];
    }

    let mut candidates: Vec<PathBuf> = Vec::new();
    // Our own managed copy (installed by the setup screen).
    candidates.push(install::bin_dir().join(install::exe_name("ffmpeg")));
    // Anything on PATH, including package-manager installs.
    candidates.push(PathBuf::from(install::exe_name("ffmpeg")));
    // Package managers drop ffmpeg in well-known places that a *running*
    // process cannot see yet: PATH is inherited at launch, so a fresh winget
    // or Homebrew install would otherwise look like a failed one.
    candidates.extend(
        install::package_manager_dirs()
            .into_iter()
            .map(|d| d.join(install::exe_name("ffmpeg"))),
    );
    // Portable layout: alongside the executable.
    if let Ok(me) = std::env::current_exe() {
        if let Some(dir) = me.parent() {
            candidates.push(dir.join(install::exe_name("ffmpeg")));
        }
    }
    candidates
}

/// True when ffmpeg is usable right now.
pub fn is_available() -> bool {
    find_tools(None).is_ok()
}

/// ffprobe living next to a given ffmpeg path (or bare name for PATH lookup).
fn sibling_ffprobe(ffmpeg: &Path) -> PathBuf {
    let name = if cfg!(windows) {
        "ffprobe.exe"
    } else {
        "ffprobe"
    };
    match ffmpeg.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join(name),
        _ => PathBuf::from(name),
    }
}

fn runs(bin: &Path) -> bool {
    Command::new(bin)
        .arg("-version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .no_window()
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

pub fn version(tools: &Tools) -> String {
    Command::new(&tools.ffmpeg)
        .arg("-version")
        .no_window()
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.lines().next().map(str::to_string))
        .unwrap_or_else(|| "unknown".into())
}

/// Shown instead of ffmpeg's "Unknown encoder 'libwebp'" when WebP output is
/// asked for but this ffmpeg build cannot write it (Homebrew's ffmpeg, for one).
pub const NO_WEBP_ENCODER: &str = "this ffmpeg build cannot write WebP (it has no libwebp \
encoder): choose jpg or png output, or install an ffmpeg build that includes libwebp";

/// True when this ffmpeg build has an encoder with exactly this name. Cached
/// per ffmpeg executable, since a batch asks once per file. If ffmpeg cannot
/// be asked, report true and let the encode itself surface the problem. That
/// guess is not cached, so the next file asks again.
pub fn has_encoder(tools: &Tools, name: &str) -> bool {
    static CACHE: OnceLock<Mutex<HashMap<(PathBuf, String), bool>>> = OnceLock::new();
    let key = (tools.ffmpeg.clone(), name.to_string());
    let cache = CACHE.get_or_init(Default::default);
    if let Some(&known) = cache.lock().expect("encoder cache").get(&key) {
        return known;
    }
    let found = Command::new(&tools.ffmpeg)
        .args(["-hide_banner", "-encoders"])
        .stdin(Stdio::null())
        .no_window()
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            // Lines look like " V....D libwebp   libwebp WebP image": match the
            // name column exactly so "libwebp_anim" does not count as "libwebp".
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .any(|l| l.split_whitespace().nth(1) == Some(name))
        });
    match found {
        Some(known) => {
            cache.lock().expect("encoder cache").insert(key, known);
            known
        }
        None => true,
    }
}

/// iPhones store HEIC photos as a grid of tiles. ffmpeg only joins them
/// outside a plain `-vf` chain, and ffprobe reports the size of one tile, so
/// a plan made from it would crop a corner of the photo.
pub const HEIC_TILES: &str = "this HEIC photo is stored as a grid of tiles, which resizer cannot \
convert: export it as jpg or png first";

/// A path as ffmpeg and ffprobe must receive it. They read a bare relative
/// name such as `take:2.mp4` as a URL with the protocol `take`; an absolute
/// path is never mistaken for one.
fn file_arg(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// True when ffmpeg would take this path for an image sequence: exactly one
/// `%d` (or `%05d`, or the `%20d` of a URL-escaped "foto%20dia.jpg") and no
/// other escape than `%%`.
fn is_sequence_pattern(path: &str) -> bool {
    let mut numbers = 0;
    let mut rest = path;
    while let Some(at) = rest.find('%') {
        let after = rest[at + 1..].trim_start_matches(|c: char| c.is_ascii_digit());
        match after.chars().next() {
            Some('d') => numbers += 1,
            Some('%') => {}
            _ => return false,
        }
        rest = &after[1..];
    }
    numbers == 1
}

/// Input options that make ffmpeg and ffprobe open `path` itself when its
/// name looks like a sequence. Versions before 8.1 only look for the numbered
/// files. Empty for every other name, so the content decides the format.
fn literal_input(path: &Path) -> &'static [&'static str] {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !is_sequence_pattern(&file_arg(path).to_string_lossy()) {
        return &[];
    }
    match ext.as_str() {
        "gif" => &["-f", "gif"],
        "jpg" | "jpeg" | "png" | "webp" | "bmp" | "tif" | "tiff" => {
            &["-f", "image2", "-pattern_type", "none"]
        }
        // Only image formats have sequences.
        _ => &[],
    }
}

/// Probe a media file with ffprobe (JSON output).
pub fn probe(tools: &Tools, path: &Path) -> Result<MediaInfo, String> {
    let out = Command::new(&tools.ffprobe)
        .args([
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_streams",
            "-show_format",
        ])
        .args(literal_input(path))
        .arg(file_arg(path))
        .no_window()
        .output()
        .map_err(|e| format!("failed to run ffprobe: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "ffprobe could not read {}: {}",
            path.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let v: serde_json::Value =
        serde_json::from_slice(&out.stdout).map_err(|e| format!("bad ffprobe output: {e}"))?;
    let mut info = parse_probe(&v, std::fs::metadata(path).map(|m| m.len()).unwrap_or(0))?;
    // Streamed recordings (a browser's MediaRecorder, a capture that was cut)
    // carry no duration. They are still videos: measure them instead of
    // taking their first frame for a photo.
    if !info.is_video && info.duration_s <= 0.0 && jobs::is_video_path(path) {
        if let Some((duration_s, fps)) = measure_duration(tools, path) {
            info.is_video = true;
            info.orientation = 1;
            info.duration_s = duration_s;
            info.fps = fps;
        }
    }
    // ffprobe does not report EXIF orientation at stream level, and ffmpeg
    // versions disagree on which formats they rotate by themselves (6.1 turns
    // JPEG but not PNG, 8.x turns both). Read it from the file so the plan and
    // the pixels always agree; images are then encoded with -noautorotate.
    if !info.is_video {
        if let Some(o) = read_head(path, EXIF_SCAN_BYTES).and_then(|d| exif_orientation(&d)) {
            info.orientation = o;
        }
    }
    Ok(info)
}

/// Duration and average frame rate of a video whose container declares
/// neither, from its packet timestamps. This reads the whole file but decodes
/// nothing. None when there is a single frame, or no usable timestamps.
fn measure_duration(tools: &Tools, path: &Path) -> Option<(f64, f64)> {
    let out = Command::new(&tools.ffprobe)
        .args(["-v", "error", "-select_streams", "v:0"])
        .args(["-show_entries", "packet=pts_time", "-of", "csv=p=0"])
        .arg(file_arg(path))
        .stdin(Stdio::null())
        .no_window()
        .output()
        .ok()?;
    let (mut frames, mut first, mut last) = (0u64, f64::INFINITY, f64::NEG_INFINITY);
    for t in String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.trim_matches([',', ' ', '\r']).parse::<f64>().ok())
    {
        frames += 1;
        first = first.min(t);
        last = last.max(t);
    }
    let span = last - first;
    if frames < 2 || span <= 0.0 {
        return None;
    }
    // The last frame stays on screen for one more interval.
    let interval = span / (frames - 1) as f64;
    Some((span + interval, 1.0 / interval))
}

/// How much of an image to scan for EXIF. JPEG and PNG keep it before the
/// pixel data; this bound only matters for huge TIFF or WebP files that
/// store it at the end, which then stay as stored instead of costing
/// gigabytes of memory across parallel jobs.
const EXIF_SCAN_BYTES: u64 = 64 * 1024 * 1024;

fn read_head(path: &Path, limit: u64) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut data = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(limit)
        .read_to_end(&mut data)
        .ok()?;
    Some(data)
}

/// EXIF Orientation (1..=8) of a JPEG, PNG, WebP or TIFF file, or None when
/// there is none or it cannot be read. Never panics on malformed input.
pub fn exif_orientation(data: &[u8]) -> Option<u8> {
    if data.starts_with(&[0xFF, 0xD8]) {
        return jpeg_exif(data).and_then(tiff_orientation);
    }
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        return png_exif(data).and_then(tiff_orientation);
    }
    if data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        return webp_exif(data).and_then(tiff_orientation);
    }
    tiff_orientation(data)
}

/// The TIFF block of the first APP1 "Exif" segment before the image data.
fn jpeg_exif(data: &[u8]) -> Option<&[u8]> {
    let mut i = 2;
    loop {
        if *data.get(i)? != 0xFF {
            return None;
        }
        let marker = *data.get(i + 1)?;
        match marker {
            0xFF => i += 1,               // fill byte
            0x01 | 0xD0..=0xD8 => i += 2, // no length field
            0xD9 | 0xDA => return None,   // EOI / start of scan
            _ => {
                let len = u16::from_be_bytes([*data.get(i + 2)?, *data.get(i + 3)?]) as usize;
                let seg = data.get(i + 4..(i + 2).checked_add(len)?)?;
                if marker == 0xE1 {
                    if let Some(tiff) = seg.strip_prefix(b"Exif\0\0") {
                        return Some(tiff);
                    }
                }
                i += 2 + len.max(2);
            }
        }
    }
}

/// The payload of the PNG eXIf chunk.
fn png_exif(data: &[u8]) -> Option<&[u8]> {
    let mut i = 8;
    loop {
        let len = u32::from_be_bytes(data.get(i..i + 4)?.try_into().ok()?) as usize;
        let kind = data.get(i + 4..i + 8)?;
        let body = data.get(i + 8..(i + 8).checked_add(len)?)?;
        match kind {
            b"eXIf" => return Some(body),
            b"IEND" => return None,
            _ => i = i + 12 + len,
        }
    }
}

/// The payload of the WebP EXIF chunk (some writers keep the JPEG prefix).
fn webp_exif(data: &[u8]) -> Option<&[u8]> {
    let mut i = 12;
    loop {
        let kind = data.get(i..i + 4)?;
        let len = u32::from_le_bytes(data.get(i + 4..i + 8)?.try_into().ok()?) as usize;
        let body = data.get(i + 8..(i + 8).checked_add(len)?)?;
        if kind == b"EXIF" {
            return Some(body.strip_prefix(b"Exif\0\0").unwrap_or(body));
        }
        i = i + 8 + len + (len & 1);
    }
}

/// Orientation tag (0x0112) of IFD0 in a TIFF structure, either byte order.
fn tiff_orientation(t: &[u8]) -> Option<u8> {
    let le = match t.get(0..4)? {
        b"II*\0" => true,
        b"MM\0*" => false,
        _ => return None,
    };
    let u16_at = |o: usize| -> Option<u16> {
        let b: [u8; 2] = t.get(o..o.checked_add(2)?)?.try_into().ok()?;
        Some(if le {
            u16::from_le_bytes(b)
        } else {
            u16::from_be_bytes(b)
        })
    };
    let u32_at = |o: usize| -> Option<u32> {
        let b: [u8; 4] = t.get(o..o.checked_add(4)?)?.try_into().ok()?;
        Some(if le {
            u32::from_le_bytes(b)
        } else {
            u32::from_be_bytes(b)
        })
    };
    let ifd = u32_at(4)? as usize;
    for k in 0..u16_at(ifd)? as usize {
        let entry = ifd.checked_add(2 + k * 12)?;
        if u16_at(entry)? != 0x0112 {
            continue;
        }
        let value = match u16_at(entry + 2)? {
            3 => u16_at(entry + 8)? as u32, // SHORT, the type the spec uses
            4 => u32_at(entry + 8)?,        // LONG, written by some tools
            _ => return None,
        };
        return (1..=8).contains(&value).then_some(value as u8);
    }
    None
}

/// Parse ffprobe's JSON into MediaInfo (pure, unit-testable).
pub fn parse_probe(v: &serde_json::Value, size_bytes: u64) -> Result<MediaInfo, String> {
    let empty = Vec::new();
    let streams = v["streams"].as_array().unwrap_or(&empty);
    let mut pictures = streams.iter().filter(|s| s["codec_type"] == "video");
    let video = pictures.next().ok_or("no video/image stream found")?;
    let has_audio = streams.iter().any(|s| s["codec_type"] == "audio");

    let width = video["width"].as_u64().unwrap_or(0) as u32;
    let height = video["height"].as_u64().unwrap_or(0) as u32;
    if width == 0 || height == 0 {
        return Err("stream has no dimensions".into());
    }

    let rotation = video["side_data_list"]
        .as_array()
        .and_then(|sd| {
            sd.iter().find_map(|d| {
                d["rotation"]
                    .as_i64()
                    .or_else(|| d["rotation"].as_f64().map(|f| f as i64))
            })
        })
        .unwrap_or(0) as i32;

    let duration_s = video["duration"]
        .as_str()
        .and_then(|s| s.parse::<f64>().ok())
        .or_else(|| {
            v["format"]["duration"]
                .as_str()
                .and_then(|s| s.parse::<f64>().ok())
        })
        .unwrap_or(0.0);

    let fps = parse_rate(video["avg_frame_rate"].as_str().unwrap_or(""))
        .or_else(|| parse_rate(video["r_frame_rate"].as_str().unwrap_or("")))
        .unwrap_or(0.0);

    // Single-frame streams (or streams with no meaningful duration) are images.
    let nb_frames = video["nb_frames"]
        .as_str()
        .and_then(|s| s.parse::<u64>().ok());
    let is_video = duration_s > 0.05 && nb_frames != Some(1);
    // The first tile is `video`; any other one gives the grid away.
    if !is_video && pictures.any(|s| s["disposition"]["dependent"] == 1) {
        return Err(HEIC_TILES.into());
    }

    // Camcorder footage (AVCHD, HDV, DV) stores pixels that are not square.
    // Photos do not: a JPEG's density tags are print settings that viewers
    // ignore. Ratios within 1% of square are encoder rounding.
    let pixel_aspect = video["sample_aspect_ratio"]
        .as_str()
        .and_then(|s| s.split_once(':'))
        .and_then(|(n, d)| Some((n.parse::<u32>().ok()?, d.parse::<u32>().ok()?)))
        .filter(|&(n, d)| is_video && n > 0 && d > 0)
        .filter(|&(n, d)| (n as f64 / d as f64 - 1.0).abs() > 0.01);

    // Images are encoded with -noautorotate, so a stream-level rotation (HEIC)
    // becomes an orientation we apply ourselves. EXIF, when present, wins
    // (see `probe`).
    let orientation = if is_video {
        1
    } else {
        match rotation.rem_euclid(360) {
            90 => 8,
            180 => 3,
            270 => 6,
            _ => 1,
        }
    };

    Ok(MediaInfo {
        width,
        height,
        rotation,
        orientation,
        pixel_aspect,
        duration_s,
        fps,
        has_audio,
        is_video,
        size_bytes,
    })
}

fn parse_rate(s: &str) -> Option<f64> {
    let (num, den) = s.split_once('/')?;
    let (num, den) = (num.parse::<f64>().ok()?, den.parse::<f64>().ok()?);
    if den == 0.0 || num == 0.0 {
        None
    } else {
        Some(num / den)
    }
}

/// What every encode starts with. Only errors are logged, so the first line of
/// a failure is its cause: at the default level the cause sits between the
/// description of the streams and a "Conversion failed!" that says nothing.
/// Progress does not depend on the log, it comes through `-progress`.
fn global_args() -> Vec<String> {
    ["-hide_banner", "-loglevel", "error", "-y"]
        .map(String::from)
        .to_vec()
}

/// Common video-encode arguments (input through codecs), shared by both passes.
fn base_video_args(
    input: &Path,
    plan: &EncodePlan,
    x264_preset: &str,
    trim_s: Option<f64>,
) -> Vec<String> {
    let mut a = global_args();
    a.extend(literal_input(input).iter().map(|o| o.to_string()));
    a.extend(["-i".into(), file_arg(input).display().to_string()]);
    if let Some(t) = trim_s {
        a.extend(["-t".into(), format!("{t}")]);
    }
    a.extend(["-vf".into(), crate::plan::filter_chain(plan)]);
    if let Some(fps) = plan.fps {
        a.extend(["-r".into(), format!("{fps}")]);
    }
    a.extend([
        "-c:v".into(),
        "libx264".into(),
        "-preset".into(),
        x264_preset.into(),
        "-pix_fmt".into(),
        "yuv420p".into(),
    ]);
    a
}

fn audio_args(plan: &EncodePlan) -> Vec<String> {
    match plan.audio_kbps {
        Some(kbps) => vec![
            "-c:a".into(),
            "aac".into(),
            "-b:a".into(),
            format!("{kbps}k"),
        ],
        None => vec!["-an".into()],
    }
}

/// Single-pass encode used for previews: same filters and rate control as the
/// real plan (one ABR pass approximates the two-pass result), always the
/// veryfast preset. Sharing base_video_args keeps previews honest when encode
/// flags change.
pub fn preview_command(
    input: &Path,
    output: &Path,
    plan: &EncodePlan,
    trim_s: Option<f64>,
) -> Vec<String> {
    let mut a = base_video_args(input, plan, "veryfast", trim_s);
    match &plan.rate {
        RateControl::Crf(crf) => a.extend(["-crf".into(), format!("{crf}")]),
        RateControl::TwoPass { video_kbps } => a.extend(["-b:v".into(), format!("{video_kbps}k")]),
    }
    a.extend(audio_args(plan));
    a.extend(["-movflags".into(), "+faststart".into()]);
    a.push(file_arg(output).display().to_string());
    a
}

/// Build the ffmpeg invocation(s) for a video encode. Returns one arg list
/// per pass (CRF = 1, two-pass ABR = 2). `passlog` is the x264 stats prefix.
pub fn video_commands(
    input: &Path,
    output: &Path,
    plan: &EncodePlan,
    x264_preset: &str,
    passlog: &Path,
    trim_s: Option<f64>,
) -> Vec<Vec<String>> {
    let audio = audio_args(plan);
    let progress: Vec<String> = vec!["-nostats".into(), "-progress".into(), "pipe:1".into()];

    match &plan.rate {
        RateControl::Crf(crf) => {
            let mut a = base_video_args(input, plan, x264_preset, trim_s);
            a.extend(["-crf".into(), format!("{crf}")]);
            a.extend(audio);
            a.extend(["-movflags".into(), "+faststart".into()]);
            a.extend(progress);
            a.push(file_arg(output).display().to_string());
            vec![a]
        }
        RateControl::TwoPass { video_kbps } => {
            let rate: Vec<String> = vec![
                "-b:v".into(),
                format!("{video_kbps}k"),
                "-maxrate".into(),
                format!("{}k", video_kbps * 3 / 2),
                "-bufsize".into(),
                format!("{}k", video_kbps * 3),
            ];
            let mut p1 = base_video_args(input, plan, x264_preset, trim_s);
            p1.extend(rate.clone());
            p1.extend([
                "-pass".into(),
                "1".into(),
                "-passlogfile".into(),
                passlog.display().to_string(),
                "-an".into(),
                "-f".into(),
                "null".into(),
            ]);
            p1.extend(progress.clone());
            p1.push(if cfg!(windows) {
                "NUL".into()
            } else {
                "/dev/null".into()
            });

            let mut p2 = base_video_args(input, plan, x264_preset, trim_s);
            p2.extend(rate);
            p2.extend([
                "-pass".into(),
                "2".into(),
                "-passlogfile".into(),
                passlog.display().to_string(),
            ]);
            p2.extend(audio);
            p2.extend(["-movflags".into(), "+faststart".into()]);
            p2.extend(progress);
            p2.push(file_arg(output).display().to_string());
            vec![p1, p2]
        }
    }
}

/// Build the ffmpeg invocation that encodes one image to each of `outputs`,
/// as (quality, file). Decoding a photo costs far more than writing it at web
/// size, so several qualities in one call cost little more than one.
/// Quality is in the target encoder's own scale (see plan::image_quality_ladder);
/// for PNG it is the zlib level.
pub fn image_command(
    input: &Path,
    outputs: &[(u32, &Path)],
    plan: &EncodePlan,
    is_webp: bool,
) -> Vec<String> {
    // The plan already turns the picture upright (plan.orient), so ffmpeg must
    // not rotate it again, and the output must not carry the orientation
    // forward or viewers would rotate it a second time (ffmpeg 8 writes it
    // into PNG eXIf). Only the display matrix is dropped: ICC profiles stay.
    let mut a = global_args();
    a.push("-noautorotate".into());
    a.extend(literal_input(input).iter().map(|o| o.to_string()));
    a.extend(["-i".into(), file_arg(input).display().to_string()]);
    for (quality, output) in outputs {
        a.extend(image_output_args(output, plan, *quality, is_webp));
    }
    a
}

fn image_output_args(output: &Path, plan: &EncodePlan, quality: u32, is_webp: bool) -> Vec<String> {
    let mut a: Vec<String> = vec![
        "-vf".into(),
        format!(
            "{},sidedata=mode=delete:type=DISPLAYMATRIX",
            crate::plan::filter_chain(plan)
        ),
        "-frames:v".into(),
        "1".into(),
        "-an".into(),
    ];
    if is_webp {
        a.extend([
            "-c:v".into(),
            "libwebp".into(),
            "-q:v".into(),
            format!("{quality}"),
            "-f".into(),
            "webp".into(),
        ]);
    } else if output
        .extension()
        .map(|e| e.eq_ignore_ascii_case("png"))
        .unwrap_or(false)
    {
        a.extend(["-compression_level".into(), format!("{quality}")]);
    } else {
        a.extend(["-q:v".into(), format!("{quality}")]);
    }
    if !is_webp {
        // Without -update, a name such as "foto%20dia" is a pattern for an
        // image sequence and ffmpeg writes to some other file.
        a.extend(["-update".into(), "1".into()]);
    }
    a.push(file_arg(output).display().to_string());
    a
}

/// Run one ffmpeg pass, streaming `-progress pipe:1` key=value output to the
/// callback as a fraction of `duration_s`.
pub fn run_with_progress(
    tools: &Tools,
    args: &[String],
    duration_s: f64,
    mut on_progress: impl FnMut(f64),
) -> Result<(), String> {
    let mut child = Command::new(&tools.ffmpeg)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .no_window()
        .spawn()
        .map_err(|e| format!("failed to start ffmpeg: {e}"))?;

    // Drain stderr on a side thread so ffmpeg never blocks on a full pipe;
    // keep the tail for error reporting.
    let stderr = child.stderr.take().unwrap();
    let err_tail = std::thread::spawn(move || {
        let mut tail: Vec<String> = Vec::new();
        // ffmpeg echoes the file's own tags, which may not be UTF-8: read
        // bytes, or the first bad tag would end the log before the error.
        for line in BufReader::new(stderr).split(b'\n').map_while(Result::ok) {
            tail.push(String::from_utf8_lossy(&line).trim_end().to_string());
            if tail.len() > 30 {
                tail.remove(0);
            }
        }
        tail.join("\n")
    });

    if let Some(stdout) = child.stdout.take() {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Some(us) = line.strip_prefix("out_time_us=") {
                if let Ok(us) = us.trim().parse::<f64>() {
                    if duration_s > 0.0 {
                        on_progress((us / 1_000_000.0 / duration_s).clamp(0.0, 1.0));
                    }
                }
            } else if line.trim() == "progress=end" {
                on_progress(1.0);
            }
        }
    }

    let status = child.wait().map_err(|e| format!("ffmpeg died: {e}"))?;
    let tail = err_tail.join().unwrap_or_default();
    if status.success() {
        Ok(())
    } else {
        Err(format!("ffmpeg failed:\n{tail}"))
    }
}

/// Run ffmpeg without progress reporting (images, thumbnails).
pub fn run_quiet(tools: &Tools, args: &[String]) -> Result<(), String> {
    let out = Command::new(&tools.ffmpeg)
        .args(args)
        .stdin(Stdio::null())
        .no_window()
        .output()
        .map_err(|e| format!("failed to start ffmpeg: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        let tail: Vec<&str> = err.lines().rev().take(10).collect();
        Err(format!(
            "ffmpeg failed:\n{}",
            tail.into_iter().rev().collect::<Vec<_>>().join("\n")
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::{EncodePlan, RateControl};
    use serde_json::json;

    fn plan_crf() -> EncodePlan {
        EncodePlan {
            crop: Some((864, 1080)),
            out_w: 864,
            out_h: 1080,
            fps: Some(30.0),
            rate: RateControl::Crf(23),
            audio_kbps: None,
            unsqueeze: None,
            orient: None,
        }
    }

    #[test]
    fn parse_probe_reads_video() {
        let v = json!({
            "streams": [
                {"codec_type": "video", "width": 1920, "height": 1080,
                 "avg_frame_rate": "30000/1001", "duration": "12.5",
                 "nb_frames": "374"},
                {"codec_type": "audio"}
            ],
            "format": {"duration": "12.5"}
        });
        let i = parse_probe(&v, 1000).unwrap();
        assert_eq!((i.width, i.height), (1920, 1080));
        assert!(i.has_audio && i.is_video);
        assert!((i.fps - 29.97).abs() < 0.01);
        assert!((i.duration_s - 12.5).abs() < 1e-9);
    }

    #[test]
    fn parse_probe_reads_rotation_and_images() {
        let v = json!({
            "streams": [{
                "codec_type": "video", "width": 1080, "height": 1920,
                "side_data_list": [{"side_data_type": "Display Matrix", "rotation": -90}],
                "avg_frame_rate": "0/0", "nb_frames": "1"
            }],
            "format": {}
        });
        let i = parse_probe(&v, 5).unwrap();
        assert_eq!(i.rotation, -90);
        assert!(!i.is_video);
        assert!(!i.has_audio);
        assert_eq!(i.display_dims(), (1920, 1080));
    }

    #[test]
    fn parse_probe_rejects_audio_only() {
        let v = json!({"streams": [{"codec_type": "audio"}], "format": {}});
        assert!(parse_probe(&v, 0).is_err());
    }

    #[test]
    fn image_command_picks_the_right_encoder() {
        let webp = image_command(
            Path::new("a.png"),
            &[(80, Path::new("a.webp"))],
            &plan_crf(),
            true,
        )
        .join(" ");
        assert!(
            webp.contains("libwebp") && webp.contains("-q:v 80"),
            "{webp}"
        );

        let jpg = image_command(
            Path::new("a.png"),
            &[(4, Path::new("a.jpg"))],
            &plan_crf(),
            false,
        )
        .join(" ");
        assert!(jpg.contains("-q:v 4") && !jpg.contains("libwebp"), "{jpg}");
        assert!(jpg.contains("-frames:v 1"), "{jpg}");
    }
}
