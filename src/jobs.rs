//! The conversion pipeline for one file, plus a multi-threaded queue that
//! drives many files in parallel (each worker owns one ffmpeg process).

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::Duration;

use crate::ffmpeg::{self, Tools};
use crate::plan::{self, EncodePlan, ImageFormat, MediaInfo, RateControl, Settings};

/// File extensions we accept as inputs.
pub const VIDEO_EXTS: &[&str] = &[
    "mp4", "mov", "m4v", "mkv", "webm", "avi", "gif", "mts", "wmv",
];
pub const IMAGE_EXTS: &[&str] = &["jpg", "jpeg", "png", "webp", "bmp", "tif", "tiff", "heic"];

pub fn is_media_path(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .map(|e| {
            let e = e.to_ascii_lowercase();
            VIDEO_EXTS.contains(&e.as_str()) || IMAGE_EXTS.contains(&e.as_str())
        })
        .unwrap_or(false)
}

/// True for the extensions of `VIDEO_EXTS`.
pub fn is_video_path(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| VIDEO_EXTS.contains(&e.to_ascii_lowercase().as_str()))
}

/// Collect media files from a mix of files and directories.
/// Directories are walked recursively when `recursive` is set, otherwise only
/// their direct children are taken. Hidden files are skipped, and so is
/// `exclude` (the output directory), so re-running a conversion never
/// re-ingests its own results. Each folder is read once, so a link that
/// points back up the tree does not list the same files again.
pub fn collect_inputs(paths: &[PathBuf], recursive: bool, exclude: Option<&Path>) -> Vec<PathBuf> {
    let excluded = exclude.map(normalized);
    let mut out = Vec::new();
    let mut visited = HashSet::new();
    for p in paths {
        if p.is_dir() {
            walk_dir(p, recursive, excluded.as_deref(), &mut visited, &mut out);
        } else if p.is_file() && is_media_path(p) {
            out.push(p.clone());
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Best-effort canonical form for path comparison (the path may not exist yet).
fn normalized(p: &Path) -> PathBuf {
    p.canonicalize().unwrap_or_else(|_| p.to_path_buf())
}

fn walk_dir(
    dir: &Path,
    recursive: bool,
    exclude: Option<&Path>,
    visited: &mut HashSet<PathBuf>,
    out: &mut Vec<PathBuf>,
) {
    if !visited.insert(normalized(dir)) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let hidden = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.starts_with('.'))
            .unwrap_or(true);
        if hidden {
            continue;
        }
        if path.is_dir() {
            let skip = exclude.is_some_and(|ex| normalized(&path) == *ex);
            if recursive && !skip {
                walk_dir(&path, true, exclude, visited, out);
            }
        } else if is_media_path(&path) {
            out.push(path);
        }
    }
}

/// Decide the output extension for a source file under the given settings.
pub fn output_ext(input: &Path, info: &MediaInfo, s: &Settings) -> String {
    if info.is_video {
        return "mp4".into();
    }
    let src = input
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    match s.image_format {
        ImageFormat::Jpg => "jpg".into(),
        ImageFormat::Webp => "webp".into(),
        ImageFormat::Png => "png".into(),
        ImageFormat::Keep => match src.as_str() {
            "jpg" | "jpeg" => "jpg".into(),
            "png" => "png".into(),
            "webp" => "webp".into(),
            // Exotic sources (heic, tiff, bmp) become web-friendly jpg.
            _ => "jpg".into(),
        },
    }
}

/// Name every output of a batch before any conversion starts, in input
/// order: `<stem>-web`, then `<stem>-web-2`, `-3`, ... for later inputs with
/// the same stem. Planning up front keeps names independent of which worker
/// finishes first, so the same batch always maps inputs to the same names.
///
/// A name counts as taken if a file in `out_dir` already has it, whatever its
/// extension (the extension is only known after probing), so a re-run never
/// overwrites earlier results. What an interrupted run left under a name does
/// not count: it is deleted (see `clear_leftover`). Names are compared
/// case-insensitively because macOS and Windows file systems are:
/// `IMG_0001.MOV` and `img_0001.mov` would otherwise land on the same file
/// there. Returned as bare names without an extension; `convert_file` adds it
/// and claims the file.
pub fn plan_output_names(out_dir: &Path, inputs: &[PathBuf]) -> Vec<String> {
    let mut taken: HashMap<String, Vec<PathBuf>> = HashMap::new();
    for e in std::fs::read_dir(out_dir).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().to_lowercase();
        let base = match name.rsplit_once('.') {
            Some((base, _)) => base.to_string(),
            None => name,
        };
        taken.entry(base).or_default().push(e.path());
    }
    let mut take = |name: &str| match taken.entry(name.to_lowercase()) {
        Entry::Vacant(free) => {
            free.insert(Vec::new());
            true
        }
        // Without files, the name belongs to an earlier input of this batch.
        Entry::Occupied(mut used) => {
            let free = !used.get().is_empty() && used.get().iter().all(|f| clear_leftover(f));
            if free {
                used.insert(Vec::new());
            }
            free
        }
    };
    inputs
        .iter()
        .map(|input| {
            let stem = input
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("media");
            (1..)
                .map(|n| match n {
                    1 => format!("{stem}-web"),
                    n => format!("{stem}-web-{n}"),
                })
                .find(|name| take(name))
                .expect("some suffix is always free")
        })
        .collect()
}

/// Create `path` only if nothing is there yet. The batch plan already steers
/// clear of known names; this catches what it cannot see (another resizer
/// writing to the same folder, names a file system folds together beyond
/// letter case) and fails loudly instead of overwriting. The claim stays
/// locked while the returned file is open: the system releases it however the
/// process ends, and that tells a live conversion from an interrupted one.
fn claim_output(path: &Path) -> Result<File, String> {
    let claim = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::AlreadyExists => format!(
                "{} already exists; refusing to overwrite it",
                path.display()
            ),
            _ => format!("cannot create {}: {e}", path.display()),
        })?;
    // Some network drives have no locks. The conversion works there too, but
    // what an interrupted one leaves behind is never cleaned.
    let _ = claim.try_lock();
    Ok(claim)
}

/// The side file ffmpeg writes to while `output` is only a claim. It keeps
/// the real extension last, because ffmpeg picks the format from it.
fn partial_path(output: &Path) -> PathBuf {
    let ext = output.extension().unwrap_or_default().to_string_lossy();
    output.with_extension(format!("part.{ext}"))
}

/// Delete `file` and its side file if they are the remains of an interrupted
/// run: an empty claim that no process holds. False when the name stays taken.
fn clear_leftover(file: &Path) -> bool {
    let ours = ["mp4", "jpg", "webp", "png"];
    if !file
        .extension()
        .is_some_and(|e| ours.iter().any(|o| e == *o))
    {
        return false;
    }
    let abandoned = File::open(file).is_ok_and(|claim| {
        claim.metadata().is_ok_and(|m| {
            // Another resizer creates its claim an instant before locking it.
            let settled = m
                .modified()
                .is_ok_and(|t| t.elapsed().is_ok_and(|age| age > Duration::from_secs(1)));
            m.is_file() && m.len() == 0 && settled
        }) && claim.try_lock().is_ok()
    });
    let gone = |p: &Path| match std::fs::remove_file(p) {
        Ok(()) => true,
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    };
    // The side file first: on Windows it cannot go while an ffmpeg that
    // outlived its resizer still writes to it, and then the name is in use.
    abandoned && gone(&partial_path(file)) && gone(file)
}

static WORK_SEQ: AtomicU64 = AtomicU64::new(0);

/// Unique prefix for one job's working files (x264 pass logs, photos at
/// several qualities), so parallel jobs never collide.
fn work_prefix(scratch: &Path) -> PathBuf {
    let n = WORK_SEQ.fetch_add(1, Ordering::Relaxed);
    scratch.join(format!("work-{}-{n}", std::process::id()))
}

fn cleanup_work(prefix: &Path) {
    // x264 writes "<prefix>-0.log" and "<prefix>-0.log.mbtree". Match up to
    // the dash: prefix "work-<pid>-1" alone would also match the live files
    // of jobs 10 to 19 and 100 onward.
    if let (Some(dir), Some(name)) = (prefix.parent(), prefix.file_name().and_then(|n| n.to_str()))
    {
        let own = format!("{name}-");
        if let Ok(entries) = std::fs::read_dir(dir) {
            for e in entries.flatten() {
                if e.file_name().to_string_lossy().starts_with(&own) {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
    }
}

pub struct ConvertOutcome {
    pub output: PathBuf,
    pub out_bytes: u64,
}

/// Convert one file to `<out_dir>/<out_name>.<ext>` (`out_name` comes from
/// `plan_output_names`). `on_progress` receives 0.0..=1.0 across all passes.
pub fn convert_file(
    tools: &Tools,
    input: &Path,
    out_dir: &Path,
    out_name: &str,
    settings: &Settings,
    scratch: &Path,
    mut on_progress: impl FnMut(f64),
) -> Result<ConvertOutcome, String> {
    let info = ffmpeg::probe(tools, input)?;
    std::fs::create_dir_all(out_dir).map_err(|e| format!("cannot create output dir: {e}"))?;
    let ext = output_ext(input, &info, settings);
    let output = out_dir.join(format!("{out_name}.{ext}"));
    let claim = claim_output(&output)?;
    // ffmpeg writes to a side file that is renamed over the claim only once
    // it is complete. If the process dies mid-encode, the final name holds an
    // empty claim and never a truncated file that looks finished, and the
    // next run that wants the name clears both.
    let partial = partial_path(&output);

    let result = if info.is_video {
        convert_video(
            tools,
            input,
            &partial,
            &info,
            settings,
            scratch,
            &mut on_progress,
        )
    } else {
        convert_image(tools, input, &partial, &info, settings, scratch).map(|_| on_progress(1.0))
    };
    let out_bytes = std::fs::metadata(&partial).map(|m| m.len()).unwrap_or(0);
    // Neither Windows nor a file server lets go of a name that is still open,
    // so the claim ends an instant before the result takes its place.
    drop(claim);
    let result = result
        .and_then(|()| match out_bytes {
            0 => Err("output file is empty".to_string()),
            _ => Ok(()),
        })
        .and_then(|()| {
            std::fs::rename(&partial, &output)
                .map_err(|e| format!("cannot move the result to {}: {e}", output.display()))
        });
    if let Err(e) = result {
        // Never leave the claimed (possibly empty or partial) files behind.
        let _ = std::fs::remove_file(&partial);
        let _ = std::fs::remove_file(&output);
        return Err(e);
    }
    Ok(ConvertOutcome { output, out_bytes })
}

fn convert_video(
    tools: &Tools,
    input: &Path,
    output: &Path,
    info: &MediaInfo,
    settings: &Settings,
    scratch: &Path,
    on_progress: &mut impl FnMut(f64),
) -> Result<(), String> {
    let plan = plan::plan_video(info, settings);
    let passlog = work_prefix(scratch);
    let cmds = ffmpeg::video_commands(input, output, &plan, &settings.x264_preset, &passlog, None);
    let passes = cmds.len() as f64;
    let result = (|| {
        for (i, args) in cmds.iter().enumerate() {
            let base = i as f64 / passes;
            ffmpeg::run_with_progress(tools, args, info.duration_s, |f| {
                on_progress(base + f / passes)
            })?;
        }
        Ok(())
    })();
    cleanup_work(&passlog);
    result
}

/// zlib levels for PNG. They only trade time for bytes, the pixels are the
/// same. Level 9 takes up to ten times longer than 6 and saves 0 to 6 % on
/// photos and up to a fifth on smooth gradients, so it is kept for the picture
/// that would otherwise miss the size cap.
const PNG_LEVEL: u32 = 6;
const PNG_SLOWEST_LEVEL: u32 = 9;

/// Encode one image and return the plan it was made with: under a size cap
/// the final dimensions may be smaller than the settings ask for.
fn convert_image(
    tools: &Tools,
    input: &Path,
    output: &Path,
    info: &MediaInfo,
    settings: &Settings,
    scratch: &Path,
) -> Result<EncodePlan, String> {
    let mut plan = plan::plan_video(info, settings);
    let is_webp = output
        .extension()
        .map(|e| e.eq_ignore_ascii_case("webp"))
        .unwrap_or(false);
    if is_webp && !ffmpeg::has_encoder(tools, "libwebp") {
        return Err(ffmpeg::NO_WEBP_ENCODER.into());
    }

    let is_png = output
        .extension()
        .map(|e| e.eq_ignore_ascii_case("png"))
        .unwrap_or(false);

    let encode = |plan: &EncodePlan, q: u32| -> Result<u64, String> {
        let args = ffmpeg::image_command(input, &[(q, output)], plan, is_webp);
        ffmpeg::run_quiet(tools, &args)?;
        // A missing file is reported as such by the caller (size 0).
        Ok(std::fs::metadata(output).map(|m| m.len()).unwrap_or(0))
    };

    match settings.max_mb {
        // PNG is lossless: there is no quality ladder to walk, only zlib's
        // slowest level to try. Be honest if the result cannot meet the budget.
        Some(mb) if is_png => {
            let budget = (mb * 1024.0 * 1024.0) as u64;
            let mut size = encode(&plan, PNG_LEVEL)?;
            if size > budget {
                size = encode(&plan, PNG_SLOWEST_LEVEL)?;
            }
            if size > budget {
                let _ = std::fs::remove_file(output);
                return Err(format!(
                    "PNG cannot be compressed below the size cap ({:.1} MB > {:.1} MB). \
                     Use webp or jpg output for this one.",
                    size as f64 / 1048576.0,
                    mb
                ));
            }
        }
        // Auto-tune: walk the quality ladder until the file fits the budget.
        Some(mb) => {
            let budget = (mb * 1024.0 * 1024.0) as u64;
            let format = if is_webp {
                ImageFormat::Webp
            } else {
                ImageFormat::Jpg
            };
            let ladder = plan::image_quality_ladder(format);
            if encode(&plan, ladder[0])? <= budget {
                return Ok(plan);
            }
            let work = work_prefix(scratch);
            let sizes = lower_quality(
                tools,
                input,
                output,
                &plan,
                &ladder[1..],
                is_webp,
                budget,
                &work,
            );
            cleanup_work(&work);
            let sizes = sizes?;
            if sizes.last().is_some_and(|size| *size <= budget) {
                return Ok(plan);
            }
            // No quality is low enough at this resolution. As with videos,
            // lower the resolution instead of going over the cap, back at a
            // middling quality so the picture does not turn to blocks.
            let middle = ladder.len() / 2;
            let mut size = sizes[middle - 1];
            while size > budget {
                let Some(smaller) = plan::shrink_to_budget(&plan, size, budget) else {
                    let _ = std::fs::remove_file(output);
                    return Err(format!(
                        "this image does not fit in {mb} MB at any resolution: raise the size cap"
                    ));
                };
                plan = smaller;
                size = encode(&plan, ladder[middle])?;
            }
        }
        None => {
            let q = if is_webp {
                settings.image_quality.clamp(1, 100) as u32
            } else if is_png {
                PNG_LEVEL
            } else {
                plan::jpeg_q_from_percent(settings.image_quality)
            };
            encode(&plan, q)?;
        }
    }
    Ok(plan)
}

/// Walk down `qualities`, best first, until one fits the budget, and leave
/// that one in `output`. Returns the sizes seen, so the last one tells whether
/// anything fitted. Each ffmpeg call decodes the photo once for all the
/// qualities it writes; the first call only covers two, which is where most
/// photos stop.
#[allow(clippy::too_many_arguments)]
fn lower_quality(
    tools: &Tools,
    input: &Path,
    output: &Path,
    plan: &EncodePlan,
    qualities: &[u32],
    is_webp: bool,
    budget: u64,
    work: &Path,
) -> Result<Vec<u64>, String> {
    let ext = if is_webp { "webp" } else { "jpg" };
    let (first, rest) = qualities.split_at(qualities.len().min(2));
    let mut sizes = Vec::with_capacity(qualities.len());
    for batch in [first, rest] {
        let files: Vec<PathBuf> = batch
            .iter()
            .map(|q| PathBuf::from(format!("{}-{q}.{ext}", work.display())))
            .collect();
        let outputs: Vec<(u32, &Path)> = batch
            .iter()
            .zip(&files)
            .map(|(q, f)| (*q, f.as_path()))
            .collect();
        ffmpeg::run_quiet(
            tools,
            &ffmpeg::image_command(input, &outputs, plan, is_webp),
        )?;
        for file in &files {
            let size = std::fs::metadata(file).map(|m| m.len()).unwrap_or(0);
            sizes.push(size);
            if size <= budget {
                std::fs::copy(file, output)
                    .map_err(|e| format!("cannot write {}: {e}", output.display()))?;
                return Ok(sizes);
            }
        }
    }
    Ok(sizes)
}

/// What the interface needs to show a preview.
pub struct Preview {
    pub path: PathBuf,
    /// Estimated size of the full conversion.
    pub est_bytes: u64,
    pub width: u32,
    pub height: u32,
}

/// Encode a short, fast preview of a video (or a scaled image) reflecting the
/// current settings. Every call writes its own file, so two previews of the
/// same entry never overwrite each other while the browser reads them.
pub fn make_preview(
    tools: &Tools,
    input: &Path,
    info: &MediaInfo,
    settings: &Settings,
    scratch: &Path,
    id: u64,
) -> Result<Preview, String> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    std::fs::create_dir_all(scratch).map_err(|e| format!("scratch dir: {e}"))?;
    if info.is_video {
        let clip = info.duration_s.min(2.5);
        let plan = plan::plan_video(info, settings);
        let out = scratch.join(format!("preview-{id}.{seq}.mp4"));
        let args = ffmpeg::preview_command(input, &out, &plan, Some(clip));
        ffmpeg::run_quiet(tools, &args)?;
        let bytes = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
        let est = match &plan.rate {
            // The planned bitrate is known exactly; add ~4% mux overhead.
            RateControl::TwoPass { video_kbps } => {
                let kbps = (video_kbps + plan.audio_kbps.unwrap_or(0)) as f64;
                (kbps * 1000.0 * info.duration_s / 8.0 * 1.04) as u64
            }
            // CRF: extrapolate the preview bytes to the full duration.
            RateControl::Crf(_) if clip > 0.0 => (bytes as f64 * (info.duration_s / clip)) as u64,
            _ => bytes,
        };
        Ok(Preview {
            path: out,
            est_bytes: est,
            width: plan.out_w,
            height: plan.out_h,
        })
    } else {
        let ext = output_ext(input, info, settings);
        let out = scratch.join(format!("preview-{id}.{seq}.{ext}"));
        let plan = convert_image(tools, input, &out, info, settings, scratch)?;
        let bytes = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
        Ok(Preview {
            path: out,
            est_bytes: bytes,
            width: plan.out_w,
            height: plan.out_h,
        })
    }
}

/// Probe many files with up to `workers` ffprobe processes at a time. The
/// results come back in the order of `files`.
pub fn probe_all(
    tools: &Tools,
    files: &[PathBuf],
    workers: usize,
) -> Vec<Result<MediaInfo, String>> {
    let next = AtomicUsize::new(0);
    let results: Vec<OnceLock<Result<MediaInfo, String>>> =
        files.iter().map(|_| OnceLock::new()).collect();
    std::thread::scope(|scope| {
        for _ in 0..workers.min(files.len()) {
            scope.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(file) = files.get(i) else { break };
                let _ = results[i].set(ffmpeg::probe(tools, file));
            });
        }
    });
    results
        .into_iter()
        .map(|r| r.into_inner().expect("every file is probed"))
        .collect()
}

/// Result of one queue item.
#[derive(Debug)]
pub struct BulkItemResult {
    /// Ok((output_path, input_bytes, output_bytes)) or the failure message.
    pub result: Result<(PathBuf, u64, u64), String>,
}

/// Run many conversions on a fixed-size worker pool. `on_event` is called on
/// progress ticks and completion — from worker threads, so it must be Sync.
pub fn run_bulk<F>(
    tools: &Tools,
    inputs: Vec<PathBuf>,
    out_dir: &Path,
    settings: &Settings,
    scratch: &Path,
    jobs: usize,
    on_event: F,
) -> Vec<BulkItemResult>
where
    F: Fn(usize, f64, Option<&BulkItemResult>) + Send + Sync,
{
    let jobs = jobs.max(1);
    let names = plan_output_names(out_dir, &inputs);
    let (tx, rx) = mpsc::channel::<usize>();
    for i in 0..inputs.len() {
        tx.send(i).expect("queue send");
    }
    drop(tx);

    let rx = Arc::new(Mutex::new(rx));
    let results: Arc<Mutex<Vec<Option<BulkItemResult>>>> =
        Arc::new(Mutex::new((0..inputs.len()).map(|_| None).collect()));
    let inputs = Arc::new(inputs);
    let on_event = Arc::new(on_event);

    std::thread::scope(|scope| {
        for _ in 0..jobs.min(inputs.len().max(1)) {
            let rx = Arc::clone(&rx);
            let results = Arc::clone(&results);
            let inputs = Arc::clone(&inputs);
            let on_event = Arc::clone(&on_event);
            let names = &names;
            scope.spawn(move || loop {
                let idx = {
                    let guard = rx.lock().expect("queue lock");
                    guard.try_recv()
                };
                let Ok(idx) = idx else { break };
                let input = &inputs[idx];
                let in_bytes = std::fs::metadata(input).map(|m| m.len()).unwrap_or(0);
                let res =
                    convert_file(tools, input, out_dir, &names[idx], settings, scratch, |f| {
                        on_event(idx, f, None);
                    });
                let item = BulkItemResult {
                    result: res.map(|o| (o.output, in_bytes, o.out_bytes)),
                };
                on_event(idx, 1.0, Some(&item));
                results.lock().expect("results lock")[idx] = Some(item);
            });
        }
    });

    Arc::try_unwrap(results)
        .expect("workers done")
        .into_inner()
        .expect("results lock")
        .into_iter()
        .flatten()
        .collect()
}

/// Default parallel jobs: half the cores, between 1 and 8.
pub fn default_jobs() -> usize {
    std::thread::available_parallelism()
        .map(|n| (n.get() / 2).clamp(1, 8))
        .unwrap_or(2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_ext_maps_video_and_images() {
        let vid = MediaInfo {
            is_video: true,
            ..Default::default()
        };
        let img = MediaInfo {
            is_video: false,
            ..Default::default()
        };
        let s = Settings::default();
        assert_eq!(output_ext(Path::new("a.mov"), &vid, &s), "mp4");
        assert_eq!(output_ext(Path::new("a.gif"), &vid, &s), "mp4");
        assert_eq!(output_ext(Path::new("a.PNG"), &img, &s), "png");
        assert_eq!(output_ext(Path::new("a.heic"), &img, &s), "jpg");
        let webp = Settings {
            image_format: ImageFormat::Webp,
            ..Settings::default()
        };
        assert_eq!(output_ext(Path::new("a.png"), &img, &webp), "webp");
    }

    #[test]
    fn collect_inputs_walks_folders() {
        let dir = std::env::temp_dir().join(format!("resizer-walk-{}", std::process::id()));
        let sub = dir.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(dir.join("a.mp4"), b"x").unwrap();
        std::fs::write(dir.join("b.txt"), b"x").unwrap();
        std::fs::write(dir.join(".hidden.mp4"), b"x").unwrap();
        std::fs::write(sub.join("c.jpg"), b"x").unwrap();

        let flat = collect_inputs(std::slice::from_ref(&dir), false, None);
        assert_eq!(flat.len(), 1, "{flat:?}");
        let deep = collect_inputs(std::slice::from_ref(&dir), true, None);
        assert_eq!(deep.len(), 2, "{deep:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
