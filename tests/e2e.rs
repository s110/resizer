//! End-to-end tests that drive the real binary against real ffmpeg.
//! They are skipped (with a notice) when ffmpeg is not installed, so local
//! `cargo test` still passes everywhere; in CI (`CI` set) a missing ffmpeg is
//! a failure, never a silent skip. The main batch scenario lives in
//! `tests/e2e_shoot_batch.rs`.

use std::path::{Path, PathBuf};
use std::process::Command;

fn ffmpeg_available() -> bool {
    Command::new("ffmpeg")
        .arg("-version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_resizer-cli")
}

fn tmp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("resizer-e2e-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Synthesize a test video with ffmpeg's built-in generators.
fn make_test_video(path: &Path, seconds: u32, w: u32, h: u32, with_audio: bool) {
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-y", "-f", "lavfi", "-i"]);
    cmd.arg(format!("testsrc2=size={w}x{h}:rate=30:duration={seconds}"));
    if with_audio {
        cmd.args(["-f", "lavfi", "-i"]);
        cmd.arg(format!("sine=frequency=440:duration={seconds}"));
        cmd.args(["-c:a", "aac", "-shortest"]);
    }
    cmd.args(["-c:v", "libx264", "-pix_fmt", "yuv420p"]);
    cmd.arg(path);
    let out = cmd.output().expect("run ffmpeg");
    assert!(
        out.status.success(),
        "test video generation failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// ffprobe helper: returns (width, height, has_audio).
fn probe_dims(path: &Path) -> (u32, u32, bool) {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-print_format", "json", "-show_streams"])
        .arg(path)
        .output()
        .expect("run ffprobe");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let streams = v["streams"].as_array().unwrap();
    let video = streams.iter().find(|s| s["codec_type"] == "video").unwrap();
    let audio = streams.iter().any(|s| s["codec_type"] == "audio");
    (
        video["width"].as_u64().unwrap() as u32,
        video["height"].as_u64().unwrap() as u32,
        audio,
    )
}

/// A HOME with no managed ffmpeg install, so lookup really does fail.
fn no_ffmpeg_home() -> PathBuf {
    let d = std::env::temp_dir().join(format!("resizer-nohome-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&d);
    d
}

macro_rules! require_ffmpeg {
    () => {
        if !ffmpeg_available() {
            assert!(
                std::env::var_os("CI").is_none(),
                "ffmpeg missing in CI: e2e tests must not silently skip"
            );
            eprintln!("SKIP: ffmpeg not installed");
            return;
        }
    };
}

#[test]
fn keep_audio_overrides_hover_mute_and_still_fits_the_budget() {
    require_ffmpeg!();
    let dir = tmp_dir("audio");
    let src = dir.join("clip.mp4");
    make_test_video(&src, 6, 640, 480, true);

    // A budget tight enough that the audio track must be paid for out of it:
    // if the planner forgot to reserve those bits, the file would overshoot.
    let out_dir = dir.join("out");
    let status = Command::new(bin())
        .arg("convert")
        .arg(&src)
        .args(["--preset", "hover", "--keep-audio", "--max-mb", "0.5"])
        .args(["--speed", "veryfast"])
        .arg("--out")
        .arg(&out_dir)
        .status()
        .unwrap();
    assert!(status.success());
    let out = out_dir.join("clip-web.mp4");
    let (w, h, has_audio) = probe_dims(&out);
    assert!(has_audio, "--keep-audio should preserve the track");
    assert_eq!((w, h), (384, 480), "hover crop still applies");
    let size = std::fs::metadata(&out).unwrap().len();
    assert!(
        size <= 512 * 1024,
        "video + audio overshot the 0.5 MB budget: {size} bytes"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_photo_no_quality_can_fit_shrinks_and_a_missing_input_is_an_error() {
    require_ffmpeg!();
    let dir = tmp_dir("tiny-budget");
    // Pure noise is the worst case for JPEG: at the hover size even the
    // lowest quality is several times over a 50 KB cap.
    let src = dir.join("noise.jpg");
    let made = Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg("nullsrc=size=1500x1200,geq=random(1)*255:128:128")
        .args(["-frames:v", "1", "-q:v", "2"])
        .arg(&src)
        .status()
        .unwrap();
    assert!(made.success());

    let out_dir = dir.join("out");
    let run = Command::new(bin())
        .arg("convert")
        .arg(&src)
        .arg(dir.join("typo.jpg"))
        .args(["--preset", "hover", "--max-mb", "0.05", "--out"])
        .arg(&out_dir)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&run.stderr);
    assert!(!run.status.success(), "a missing input must not exit 0");
    assert!(
        err.contains("typo.jpg"),
        "must name the missing file: {err}"
    );

    // The other input is still converted, within the cap and in shape.
    let out = out_dir.join("noise-web.jpg");
    let size = std::fs::metadata(&out).unwrap().len();
    assert!(size <= 52_428, "over the 0.05 MB cap: {size} bytes");
    let (w, h, _) = probe_dims(&out);
    assert!(
        (100..1200).contains(&h),
        "should shrink the frame, got {w}x{h}"
    );
    assert!(
        (w as f64 / h as f64 - 0.8).abs() <= 2.0 / h as f64,
        "hover ratio lost: {w}x{h}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_photo_over_the_cap_gives_up_quality_before_resolution() {
    require_ffmpeg!();
    // Grain at the hover size (960x1200): the cap falls in the lower half of
    // the qualities of both formats, well above what the last one needs.
    const CAP: (&str, u64) = ("0.29", 304_087);
    let dir = tmp_dir("quality");
    let src = dir.join("grain.jpg");
    let made = Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg("testsrc2=size=1500x1200,noise=alls=30:all_seed=7")
        .args(["-frames:v", "1", "-q:v", "2"])
        .arg(&src)
        .status()
        .unwrap();
    assert!(made.success());

    let encoders = Command::new("ffmpeg")
        .args(["-hide_banner", "-encoders"])
        .output()
        .unwrap();
    let mut formats = vec!["jpg"];
    if String::from_utf8_lossy(&encoders.stdout).contains(" libwebp ") {
        formats.push("webp");
    } else {
        // Homebrew's build has none; the one Linux CI installs must.
        assert!(
            std::env::var_os("CI").is_none() || !cfg!(target_os = "linux"),
            "this ffmpeg cannot write webp: its half of the test would never run"
        );
        eprintln!("SKIP webp: this ffmpeg has no libwebp");
    }
    for format in formats {
        let out_dir = dir.join(format);
        let run = Command::new(bin())
            .arg("convert")
            .arg(&src)
            .args(["--preset", "hover", "--max-mb", CAP.0])
            .args(["--image-format", format, "--out"])
            .arg(&out_dir)
            .output()
            .unwrap();
        assert!(
            run.status.success(),
            "{format}: {}",
            String::from_utf8_lossy(&run.stdout)
        );
        let out = out_dir.join(format!("grain-web.{format}"));
        let (w, h, _) = probe_dims(&out);
        assert_eq!((w, h), (960, 1200), "{format}: resolution lost for nothing");
        let size = std::fs::metadata(&out).unwrap().len();
        assert!(
            (CAP.1 / 2..=CAP.1).contains(&size),
            "{format}: {size} bytes for a cap of {}",
            CAP.1
        );
        let files = std::fs::read_dir(&out_dir).unwrap().count();
        assert_eq!(files, 1, "{format}: leftovers in the output folder");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Sends a signal to a whole process group, as Ctrl-C does in a terminal, and
/// never leaves one behind when an assertion fails.
#[cfg(unix)]
struct Group(std::process::Child);

#[cfg(unix)]
impl Group {
    fn signal(&self, name: &str) {
        let group = format!("-{}", self.0.id());
        let _ = Command::new("kill")
            .args(["-s", name, "--", &group])
            .status();
    }
}

#[cfg(unix)]
impl Drop for Group {
    fn drop(&mut self) {
        self.signal("KILL");
        let _ = self.0.wait();
    }
}

#[cfg(unix)]
#[test]
fn an_interrupted_run_gives_its_name_back_and_a_live_one_keeps_it() {
    use std::os::unix::process::CommandExt;
    use std::time::{Duration, Instant};
    require_ffmpeg!();
    let dir = tmp_dir("interrupted");
    let src = dir.join("clip.mp4");
    make_test_video(&src, 8, 1280, 720, true);
    let out_dir = dir.join("out");
    let convert = |speed: &str| {
        let mut cmd = Command::new(bin());
        cmd.arg("convert").arg(&src).args(["--speed", speed]);
        cmd.arg("--out").arg(&out_dir);
        cmd.stdout(std::process::Stdio::null());
        cmd
    };
    let files = || {
        let mut names: Vec<(String, bool)> = std::fs::read_dir(&out_dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| {
                let empty = e.metadata().map(|m| m.len() == 0).unwrap_or(true);
                (e.file_name().to_string_lossy().into_owned(), empty)
            })
            .collect();
        names.sort();
        names
    };
    let (claim, part) = ("clip-web.mp4", "clip-web.part.mp4");

    // Frozen in the middle of the encode, so that it is still alive while the
    // second run plans its names, however fast this machine is.
    let live = Group(convert("slow").process_group(0).spawn().unwrap());
    let started = Instant::now();
    while !files().iter().any(|(n, _)| n == part) {
        assert!(started.elapsed() < Duration::from_secs(60), "never started");
        std::thread::sleep(Duration::from_millis(20));
    }
    live.signal("STOP");
    std::thread::sleep(Duration::from_millis(1500));
    assert!(files().contains(&(claim.into(), true)), "{:?}", files());

    assert!(convert("veryfast").status().unwrap().success());
    let names: Vec<String> = files().into_iter().map(|(n, _)| n).collect();
    assert_eq!(
        names,
        ["clip-web-2.mp4", claim, part],
        "the live run lost its files"
    );
    let second = std::fs::read(out_dir.join("clip-web-2.mp4")).unwrap();

    // Killed without a chance to clean up: the next run does it.
    drop(live);
    assert!(convert("veryfast").status().unwrap().success());
    assert_eq!(
        files(),
        [("clip-web-2.mp4".into(), false), (claim.into(), false)],
        "remains of the interrupted run"
    );
    assert!(
        std::fs::read(out_dir.join("clip-web-2.mp4")).unwrap() == second,
        "a finished result was touched"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn probe_subcommand_reports_media_info() {
    require_ffmpeg!();
    let dir = tmp_dir("probe");
    let src = dir.join("p.mp4");
    make_test_video(&src, 2, 640, 480, true);

    let out = Command::new(bin()).arg("probe").arg(&src).output().unwrap();
    assert!(out.status.success());
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["width"], 640);
    assert_eq!(v["height"], 480);
    assert_eq!(v["has_audio"], true);
    assert_eq!(v["is_video"], true);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn missing_ffmpeg_gives_friendly_error() {
    // Point --ffmpeg at a non-existent binary: the error must point at the
    // installer, not panic. (Runs even without ffmpeg installed.)
    let out = Command::new(bin())
        .args(["--ffmpeg", "/definitely/not/here/ffmpeg", "probe", "x.mp4"])
        .env("FFMPEG_PATH", "/definitely/not/here/either")
        .env("PATH", "")
        .env("HOME", no_ffmpeg_home())
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("ffmpeg was not found"), "got: {err}");
    assert!(
        err.contains("install-ffmpeg"),
        "must point at the installer: {err}"
    );
}
