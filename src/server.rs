//! Local GUI: a tiny HTTP server on 127.0.0.1 serving the embedded single-page
//! interface plus a small JSON API. Files arrive either as browser uploads
//! (drag & drop) or as server-side folder paths (bulk mode).

use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use serde::Serialize;
use tiny_http::{Header, Method, Request, Response, Server};

use crate::ffmpeg::{self, Tools};
use crate::plan::{MediaInfo, Settings};
use crate::scratch::Scratch;
use crate::{install, jobs, NoWindow};

const UI_HTML: &str = include_str!("ui.html");
/// Cap browser uploads (the site itself refuses anything over 200 MB anyway,
/// and sources are reasonably below 4 GB).
const MAX_UPLOAD: u64 = 4 * 1024 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Ready,
    Working,
    Done,
    Error,
}

#[derive(Serialize)]
struct Entry {
    id: u64,
    name: String,
    #[serde(skip)]
    path: PathBuf,
    /// True when `path` is a temp copy uploaded from the browser.
    uploaded: bool,
    size: u64,
    /// (width, height) as a player shows it. `info` has the stored size,
    /// which for a phone clip held upright is lying on its side.
    display: (u32, u32),
    info: MediaInfo,
    status: Status,
    progress: f64,
    out_path: Option<String>,
    out_size: Option<u64>,
    error: Option<String>,
}

impl Entry {
    fn new(id: u64, name: String, path: PathBuf, uploaded: bool, info: MediaInfo) -> Entry {
        Entry {
            id,
            name,
            size: std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0),
            path,
            uploaded,
            display: info.display_dims(),
            info,
            status: Status::Ready,
            progress: 0.0,
            out_path: None,
            out_size: None,
            error: None,
        }
    }
}

struct AppState {
    entries: Vec<Entry>,
    settings: Settings,
    out_dir: PathBuf,
    jobs: usize,
    converting: bool,
}

struct Ctx {
    /// None until ffmpeg is installed; the setup screen fills this in.
    tools: Mutex<Option<Tools>>,
    /// Progress log of an in-flight ffmpeg installation.
    setup: Mutex<SetupState>,
    state: Mutex<AppState>,
    scratch: Scratch,
    next_id: AtomicU64,
    /// Previews asked for so far, and the turn of the one being encoded.
    previews_asked: AtomicU64,
    preview_turn: Mutex<()>,
    /// Per-run secret embedded in the served page; state-changing requests
    /// must echo it back, which blocks blind cross-site POSTs from web pages.
    token: String,
}

/// Random-enough token from the process's SipHash keys (no rand dependency).
fn gen_token() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let mut h1 = RandomState::new().build_hasher();
    h1.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
    );
    let mut h2 = RandomState::new().build_hasher();
    h2.write_u64(std::process::id() as u64);
    format!("{:016x}{:016x}", h1.finish(), h2.finish())
}

/// State of the "install ffmpeg" flow shown when ffmpeg is missing.
#[derive(Default, Serialize)]
struct SetupState {
    installing: bool,
    /// Human-readable progress steps, newest last.
    steps: Vec<String>,
    error: Option<String>,
}

/// Ends a conversion batch when its thread exits, panic included. Without it
/// a panic would leave `converting` set and the entries in `Working`: no new
/// batch and no "clear" until the app restarts.
struct BatchEnd(Arc<Ctx>);

impl Drop for BatchEnd {
    fn drop(&mut self) {
        let mut st = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        for e in st
            .entries
            .iter_mut()
            .filter(|e| e.status == Status::Working)
        {
            e.status = Status::Error;
            e.error = Some("La conversión se interrumpió.".into());
        }
        st.converting = false;
    }
}

/// Same for the ffmpeg install thread: a panic must not leave `installing`
/// set, or every later attempt gets 409.
struct InstallEnd(Arc<Ctx>);

impl Drop for InstallEnd {
    fn drop(&mut self) {
        let mut setup = self.0.setup.lock().unwrap_or_else(|p| p.into_inner());
        if setup.installing {
            setup.installing = false;
            setup
                .error
                .get_or_insert_with(|| "La instalación se interrumpió. Prueba otra vez.".into());
        }
    }
}

fn json_response(status: u32, body: String) -> Response<std::io::Cursor<Vec<u8>>> {
    Response::from_string(body)
        .with_status_code(status as u16)
        .with_header(Header::from_bytes("Content-Type", "application/json").unwrap())
}

fn ok_json<T: Serialize>(v: &T) -> Response<std::io::Cursor<Vec<u8>>> {
    json_response(
        200,
        serde_json::to_string(v).unwrap_or_else(|_| "{}".into()),
    )
}

fn err_json(status: u32, msg: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    json_response(status, serde_json::json!({ "error": msg }).to_string())
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Default output directory: `<home>/resizer-output`.
pub fn default_out_dir() -> PathBuf {
    home_dir().join("resizer-output")
}

/// Print a line, tolerating a closed or absent stdout (see `run`).
fn say(line: &str) {
    use std::io::Write;
    let mut out = std::io::stdout();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

/// Ask the OS to open a file, folder, or URL with its default handler.
pub fn open_path(path: &Path) {
    open_in_os(path)
}

fn open_in_os(path: &Path) {
    // On Windows use the shell's own opener without going through `cmd`,
    // which would allocate a console window — the very thing this program
    // must never do. `explorer` handles files, folders and URLs alike.
    let (cmd, args): (&str, Vec<String>) = if cfg!(target_os = "windows") {
        ("explorer", vec![path.display().to_string()])
    } else if cfg!(target_os = "macos") {
        ("open", vec![path.display().to_string()])
    } else {
        ("xdg-open", vec![path.display().to_string()])
    };
    let opener = std::process::Command::new(cmd)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .no_window()
        .spawn();
    // Wait for it on the side: an opener nobody waits for stays in the
    // process table until this program ends.
    if let Ok(mut child) = opener {
        std::thread::spawn(move || child.wait());
    }
}

pub fn open_browser(url: &str) {
    open_in_os(Path::new(url));
}

fn content_type_for(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .as_deref()
    {
        Some("mp4" | "m4v" | "mov") => "video/mp4",
        Some("webm") => "video/webm",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("png") => "image/png",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        _ => "application/octet-stream",
    }
}

/// Run the GUI server; blocks forever. Prints the URL and opens the browser.
/// `tools` may be None: the interface then shows the ffmpeg setup screen.
pub fn run(tools: Option<Tools>, port: u16, no_browser: bool) -> Result<(), String> {
    let scratch = Scratch::create("gui")?;

    let server = Server::http(("127.0.0.1", port))
        .map_err(|e| format!("could not bind 127.0.0.1:{port}: {e}"))?;
    let actual = match server.server_addr() {
        tiny_http::ListenAddr::IP(a) => a.port(),
        #[allow(unreachable_patterns)]
        _ => port,
    };
    let url = format!("http://127.0.0.1:{actual}");
    // Never `println!` here: when this runs as a double-clicked GUI (or under
    // a launcher that closes the pipe) writing to stdout can fail, and
    // `println!` panics on failure — the app would die for printing a banner.
    say(&format!("resizer GUI: {url}"));
    match &tools {
        Some(t) => say(&format!("({})", ffmpeg::version(t))),
        None => say("(ffmpeg no encontrado — la interfaz ofrecerá instalarlo)"),
    }
    if !no_browser {
        open_browser(&url);
    }

    let ctx = Arc::new(Ctx {
        tools: Mutex::new(tools),
        setup: Mutex::new(SetupState::default()),
        state: Mutex::new(AppState {
            entries: Vec::new(),
            settings: Settings::hover(),
            out_dir: default_out_dir(),
            jobs: jobs::default_jobs(),
            converting: false,
        }),
        scratch,
        next_id: AtomicU64::new(1),
        previews_asked: AtomicU64::new(0),
        preview_turn: Mutex::new(()),
        token: gen_token(),
    });

    // A handful of request threads: uploads can overlap.
    let server = Arc::new(server);
    let mut handles = Vec::new();
    for _ in 0..4 {
        let server = Arc::clone(&server);
        let ctx = Arc::clone(&ctx);
        handles.push(std::thread::spawn(move || {
            while let Ok(req) = server.recv() {
                handle(req, &ctx);
            }
        }));
    }
    for h in handles {
        let _ = h.join();
    }
    Ok(())
}

/// The Host header must be our own loopback address: this blocks DNS
/// rebinding, where a hostile page's domain resolves to 127.0.0.1.
fn host_is_local(req: &Request) -> bool {
    let host = req
        .headers()
        .iter()
        .find(|h| h.field.equiv("Host"))
        .map(|h| h.value.as_str().to_string())
        .unwrap_or_default();
    let name = host.split(':').next().unwrap_or("");
    name == "127.0.0.1" || name == "localhost" || name == "[::1]"
}

fn token_ok(req: &Request, ctx: &Ctx) -> bool {
    req.headers()
        .iter()
        .find(|h| h.field.equiv("X-Resizer-Token"))
        .map(|h| h.value.as_str() == ctx.token)
        .unwrap_or(false)
}

fn handle(mut req: Request, ctx: &Arc<Ctx>) {
    if !host_is_local(&req) {
        let _ = req.respond(err_json(403, "forbidden"));
        return;
    }
    let url = req.url().to_string();
    let path = url.split('?').next().unwrap_or("/").to_string();
    let method = req.method().clone();

    // State-changing requests must carry the page token (CSRF protection).
    if method == Method::Post && !token_ok(&req, ctx) {
        let _ = req.respond(err_json(403, "bad token"));
        return;
    }

    let response = match (&method, path.as_str()) {
        (Method::Get, "/") => {
            let page = UI_HTML.replace("__RESIZER_TOKEN__", &ctx.token);
            let _ = req.respond(Response::from_string(page).with_header(
                Header::from_bytes("Content-Type", "text/html; charset=utf-8").unwrap(),
            ));
            return;
        }
        (Method::Get, "/api/state") => api_state(ctx),
        (Method::Get, "/api/ffmpeg/options") => api_ffmpeg_options(ctx),
        (Method::Post, "/api/ffmpeg/install") => api_ffmpeg_install(&mut req, ctx),
        (Method::Post, "/api/upload") => api_upload(&mut req, ctx),
        (Method::Post, "/api/folder") => api_folder(&mut req, ctx),
        (Method::Post, "/api/settings") => api_settings(&mut req, ctx),
        (Method::Post, "/api/preview") => {
            // A preview of a heavy clip takes seconds. On one of the few
            // threads that answer everything else, a handful of them would
            // leave the page without answers.
            let ctx = Arc::clone(ctx);
            std::thread::spawn(move || {
                let response = api_preview(&mut req, &ctx);
                let _ = req.respond(response);
            });
            return;
        }
        (Method::Post, "/api/convert") => api_convert(ctx),
        (Method::Post, "/api/clear") => api_clear(ctx),
        (Method::Post, "/api/open-output") => api_open_output(ctx),
        (Method::Post, "/api/quit") => {
            // Read the body before leaving: a connection closed with unread
            // data is reset, and the page would miss the answer.
            let _ = read_json_body(&mut req);
            match leave(ctx) {
                Ok(_state) => {
                    let _ = req.respond(ok_json(&serde_json::json!({ "ok": true })));
                    std::process::exit(0);
                }
                Err(why) => err_json(409, why),
            }
        }
        (Method::Get, p) if p.starts_with("/file/") => {
            // A paused player leaves its response half read for as long as it
            // stays open. On a thread of its own, it does not take one of the
            // few that answer everything else.
            let (ctx, p) = (Arc::clone(ctx), p.to_string());
            std::thread::spawn(move || {
                let _ = serve_file(req, &ctx, &p);
            });
            return;
        }
        _ => err_json(404, "not found"),
    };
    let _ = req.respond(response);
}

fn read_json_body(req: &mut Request) -> Result<serde_json::Value, String> {
    let mut buf = Vec::new();
    req.as_reader()
        .take(1 << 20)
        .read_to_end(&mut buf)
        .map_err(|e| format!("read body: {e}"))?;
    serde_json::from_slice(&buf).map_err(|e| format!("bad json: {e}"))
}

/// A path as people type or paste it: Windows' "Copy as path" adds quotes,
/// and `~` is only expanded by a shell, which this never goes through.
fn typed_path(text: &str) -> PathBuf {
    let t = text.trim();
    let t = t
        .strip_prefix('"')
        .and_then(|t| t.strip_suffix('"'))
        .unwrap_or(t);
    match t.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with(['/', '\\']) => {
            home_dir().join(rest.trim_start_matches(['/', '\\']))
        }
        _ => PathBuf::from(t),
    }
}

/// Snapshot of the ffmpeg tools, or None when it still isn't installed.
fn tools_of(ctx: &Ctx) -> Option<Tools> {
    ctx.tools.lock().unwrap().clone()
}

const NEED_FFMPEG: &str = "ffmpeg todavía no está instalado.";

/// Why a file cannot join the list, for the page. ffprobe's own words are in
/// English and carry the path of the temp copy, which would also keep files
/// that fail for the same reason from being told together.
fn unreadable(error: &str) -> String {
    match error {
        ffmpeg::HEIC_TILES => {
            "resizer todavía no convierte HEIC en mosaico; hay que exportar a jpg o png antes."
                .into()
        }
        e if e.starts_with("failed to run") => e.into(),
        _ => "contenido dañado, o que no es imagen ni video.".into(),
    }
}

/// A conversion error for the page: the one that tells the user what to
/// choose goes in Spanish, the rest are technical.
fn conversion_error(error: &str) -> String {
    match error {
        ffmpeg::NO_WEBP_ENCODER => "Tu ffmpeg no puede escribir webp (no incluye libwebp): elige \
             jpg o png, o instala un ffmpeg que lo incluya."
            .into(),
        e => e.into(),
    }
}

fn api_state(ctx: &Arc<Ctx>) -> Response<std::io::Cursor<Vec<u8>>> {
    // Before taking the lock: the first time, this runs ffmpeg.
    let webp = tools_of(ctx).is_none_or(|t| ffmpeg::has_encoder(&t, "libwebp"));
    let st = ctx.state.lock().unwrap();
    let setup = ctx.setup.lock().unwrap();
    ok_json(&serde_json::json!({
        "entries": st.entries,
        "settings": st.settings,
        "out_dir": st.out_dir.display().to_string(),
        "jobs": st.jobs,
        "converting": st.converting,
        "ffmpeg_ready": ctx.tools.lock().unwrap().is_some(),
        "webp": webp,
        "setup": {
            "installing": setup.installing,
            "steps": setup.steps,
            "error": setup.error,
        },
    }))
}

/// The install options for this machine, so the user can choose before
/// anything is downloaded or a package manager is invoked.
fn api_ffmpeg_options(ctx: &Arc<Ctx>) -> Response<std::io::Cursor<Vec<u8>>> {
    ok_json(&serde_json::json!({
        "ready": ctx.tools.lock().unwrap().is_some(),
        "options": install::options(),
        "os": std::env::consts::OS,
    }))
}

/// Kick off an installation in the background; progress shows up in
/// /api/state so the page can poll it like everything else.
fn api_ffmpeg_install(req: &mut Request, ctx: &Arc<Ctx>) -> Response<std::io::Cursor<Vec<u8>>> {
    let body = match read_json_body(req) {
        Ok(b) => b,
        Err(e) => return err_json(400, &e),
    };
    let Some(method) = body["method"].as_str().and_then(install::Method::from_id) else {
        return err_json(400, "No reconozco esa forma de instalación.");
    };
    // Same rule as the CLI: only the methods this system offers.
    if !install::options().iter().any(|o| o.id == method.id()) {
        return err_json(
            400,
            "Esa forma de instalación no está disponible en este equipo.",
        );
    }
    // Copying over a working ffmpeg can fail while it runs ("Text file busy").
    if tools_of(ctx).is_some() {
        return err_json(409, "ffmpeg ya está instalado.");
    }
    {
        let mut setup = ctx.setup.lock().unwrap();
        if setup.installing {
            return err_json(409, "Ya hay una instalación en curso.");
        }
        setup.installing = true;
        setup.error = None;
        setup.steps = vec!["Preparando…".to_string()];
    }

    let ctx2 = Arc::clone(ctx);
    std::thread::spawn(move || {
        let _end = InstallEnd(Arc::clone(&ctx2));
        let result = install::install(method, |step| {
            ctx2.setup.lock().unwrap().steps.push(step.to_string());
        });
        let mut setup = ctx2.setup.lock().unwrap();
        match result.and_then(|_| {
            ffmpeg::find_tools(None).map_err(|_| match std::env::var_os("FFMPEG_PATH") {
                // FFMPEG_PATH wins over every other place, so no install
                // method can help until it changes.
                Some(p) => format!(
                    "La instalación terminó, pero FFMPEG_PATH apunta a {} y ese ffmpeg \
                     no responde. Corrige o quita esa variable y vuelve a abrir resizer.",
                    Path::new(&p).display()
                ),
                None => "La instalación terminó pero ffmpeg sigue sin responder. \
                         Prueba con otra forma de instalación."
                    .to_string(),
            })
        }) {
            Ok(tools) => {
                setup.steps.push("¡Listo! ffmpeg está funcionando.".into());
                *ctx2.tools.lock().unwrap() = Some(tools);
            }
            Err(e) => setup.error = Some(e),
        }
        setup.installing = false;
    });

    ok_json(&serde_json::json!({ "started": true }))
}

fn api_upload(req: &mut Request, ctx: &Arc<Ctx>) -> Response<std::io::Cursor<Vec<u8>>> {
    // Raw body upload; the (urlencoded) filename travels in X-Filename.
    let name = req
        .headers()
        .iter()
        .find(|h| h.field.equiv("X-Filename"))
        .map(|h| h.value.as_str().to_string())
        .unwrap_or_default();
    let name = urldecode(&name);
    let safe = Path::new(&name)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("upload.bin")
        .to_string();
    if !jobs::is_media_path(Path::new(&safe)) {
        return err_json(415, "Ese tipo de archivo no es imagen ni video.");
    }

    let id = ctx.next_id.fetch_add(1, Ordering::Relaxed);
    // Per-id directory so the temp copy keeps its original filename — output
    // names are derived from it ("clip.mp4" -> "clip-web.mp4").
    let tmp_dir = ctx.scratch.path().join(format!("in-{id}"));
    // Not while `leave` empties the temp folder.
    let st = ctx.state.lock().unwrap();
    if let Err(e) = std::fs::create_dir_all(&tmp_dir) {
        return err_json(500, &format!("temp dir: {e}"));
    }
    let tmp = tmp_dir.join(&safe);
    let mut file = match std::fs::File::create(&tmp) {
        Ok(f) => f,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&tmp_dir);
            return err_json(500, &format!("temp file: {e}"));
        }
    };
    drop(st);
    // The browser announces the size; fewer bytes means the upload was cut.
    let expected = req.body_length().map(|n| n as u64);
    // Read one byte past the cap so truncation is detected, not silent.
    let copied = std::io::copy(&mut req.as_reader().take(MAX_UPLOAD + 1), &mut file);
    // Close the copy first: Windows cannot delete an open file.
    drop(file);
    // Every rejection removes the whole per-id directory, not only the file.
    let reject = |status: u32, msg: &str| {
        let _ = std::fs::remove_dir_all(&tmp_dir);
        err_json(status, msg)
    };
    match copied {
        Ok(n) if n > MAX_UPLOAD => {
            return reject(413, "Ese archivo pasa de 4 GB; es demasiado grande.");
        }
        Ok(n) if expected.is_some_and(|len| n < len) => {
            return reject(
                400,
                "La subida se cortó antes de terminar. Vuelve a intentarlo.",
            );
        }
        Ok(n) if n > 0 => {}
        _ => return reject(400, "El archivo llegó vacío."),
    }

    let Some(tools) = tools_of(ctx) else {
        return reject(503, NEED_FFMPEG);
    };
    match ffmpeg::probe(&tools, &tmp) {
        Ok(info) => {
            let entry = Entry::new(id, safe, tmp, true, info);
            let mut st = ctx.state.lock().unwrap();
            st.entries.push(entry);
            ok_json(&serde_json::json!({ "id": id }))
        }
        Err(e) => reject(415, &unreadable(&e)),
    }
}

fn api_folder(req: &mut Request, ctx: &Arc<Ctx>) -> Response<std::io::Cursor<Vec<u8>>> {
    let body = match read_json_body(req) {
        Ok(b) => b,
        Err(e) => return err_json(400, &e),
    };
    let Some(tools) = tools_of(ctx) else {
        return err_json(503, NEED_FFMPEG);
    };
    let dir = typed_path(body["path"].as_str().unwrap_or(""));
    let recursive = body["recursive"].as_bool().unwrap_or(false);
    if !dir.is_dir() {
        return err_json(
            400,
            "Esa carpeta no existe. Copia la ruta completa de la carpeta.",
        );
    }
    // Never re-ingest our own output directory.
    let out_dir = ctx.state.lock().unwrap().out_dir.clone();
    let found = jobs::collect_inputs(&[dir], recursive, Some(&out_dir));
    if found.is_empty() {
        return err_json(400, "No encontré imágenes ni videos en esa carpeta.");
    }
    let mut listed: HashSet<PathBuf> = {
        let st = ctx.state.lock().unwrap();
        st.entries.iter().map(|e| e.path.clone()).collect()
    };
    let new: Vec<PathBuf> = found.into_iter().filter(|f| !listed.contains(f)).collect();
    let mut added = 0;
    let mut rejected = Vec::new();
    // In batches, so a large folder shows up in the list as it is read.
    for batch in new.chunks(32) {
        let probed = jobs::probe_all(&tools, batch, jobs::default_jobs());
        let mut st = ctx.state.lock().unwrap();
        // The same folder may have been added twice at the same time.
        listed.extend(st.entries.iter().map(|e| e.path.clone()));
        for (f, info) in batch.iter().zip(probed) {
            let name = f
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("archivo")
                .to_string();
            match info {
                Err(e) => {
                    let why = match std::fs::File::open(f) {
                        Ok(_) => unreadable(&e),
                        Err(_) => "no se puede abrir; revisa sus permisos.".into(),
                    };
                    rejected.push(serde_json::json!({ "name": name, "why": why }));
                }
                Ok(info) if !listed.contains(f) => {
                    let id = ctx.next_id.fetch_add(1, Ordering::Relaxed);
                    st.entries
                        .push(Entry::new(id, name, f.clone(), false, info));
                    added += 1;
                }
                Ok(_) => {}
            }
        }
    }
    ok_json(&serde_json::json!({ "added": added, "unreadable": rejected }))
}

fn api_settings(req: &mut Request, ctx: &Arc<Ctx>) -> Response<std::io::Cursor<Vec<u8>>> {
    let body = match read_json_body(req) {
        Ok(b) => b,
        Err(e) => return err_json(400, &e),
    };
    let mut st = ctx.state.lock().unwrap();
    if let Some(s) = body.get("settings") {
        match serde_json::from_value::<Settings>(s.clone()) {
            Ok(parsed) => match parsed.validate() {
                Ok(()) => st.settings = parsed,
                Err(e) => return err_json(400, &e),
            },
            Err(e) => return err_json(400, &format!("bad settings: {e}")),
        }
    }
    if let Some(dir) = body["out_dir"].as_str() {
        if !dir.trim().is_empty() {
            st.out_dir = typed_path(dir);
        }
    }
    if let Some(j) = body["jobs"].as_u64() {
        st.jobs = (j as usize).clamp(1, 16);
    }
    ok_json(&serde_json::json!({ "ok": true }))
}

fn api_preview(req: &mut Request, ctx: &Arc<Ctx>) -> Response<std::io::Cursor<Vec<u8>>> {
    let Some(tools) = tools_of(ctx) else {
        return err_json(503, NEED_FFMPEG);
    };
    let body = match read_json_body(req) {
        Ok(b) => b,
        Err(e) => return err_json(400, &e),
    };
    let id = body["id"].as_u64().unwrap_or(0);
    // One at a time, and only the last one asked for: the page shows no other.
    let asked = ctx.previews_asked.fetch_add(1, Ordering::Relaxed) + 1;
    let _turn = ctx.preview_turn.lock().unwrap_or_else(|p| p.into_inner());
    if ctx.previews_asked.load(Ordering::Relaxed) != asked {
        return err_json(409, "Se pidió otra vista previa.");
    }
    let (path, info, settings) = {
        let st = ctx.state.lock().unwrap();
        let Some(e) = st.entries.iter().find(|e| e.id == id) else {
            return err_json(404, "archivo no encontrado");
        };
        (e.path.clone(), e.info.clone(), st.settings.clone())
    };
    match jobs::make_preview(&tools, &path, &info, &settings, ctx.scratch.path(), id) {
        Ok(p) => ok_json(&serde_json::json!({
            "url": format!(
                "/file/{id}/preview/{}",
                p.path.file_name().unwrap_or_default().to_string_lossy()
            ),
            "est_bytes": p.est_bytes,
            "width": p.width,
            "height": p.height,
        })),
        Err(e) => err_json(500, &conversion_error(&e)),
    }
}

fn api_convert(ctx: &Arc<Ctx>) -> Response<std::io::Cursor<Vec<u8>>> {
    let Some(tools) = tools_of(ctx) else {
        return err_json(503, NEED_FFMPEG);
    };
    {
        let mut st = ctx.state.lock().unwrap();
        if st.converting {
            return err_json(409, "Ya hay una conversión en curso.");
        }
        // A failed entry is pending again: most failures are about the
        // settings or the output folder, which the user has just corrected.
        let pending = |e: &Entry| matches!(e.status, Status::Ready | Status::Error);
        if !st.entries.iter().any(pending) {
            return err_json(400, "No hay archivos pendientes.");
        }
        st.converting = true;
        for e in st.entries.iter_mut().filter(|e| pending(e)) {
            e.status = Status::Working;
            e.progress = 0.0;
            e.error = None;
        }
    }

    let ctx2 = Arc::clone(ctx);
    std::thread::spawn(move || {
        let _end = BatchEnd(Arc::clone(&ctx2));
        let (ids_paths, out_dir, settings, njobs) = {
            let st = ctx2.state.lock().unwrap();
            (
                st.entries
                    .iter()
                    .filter(|e| e.status == Status::Working)
                    .map(|e| (e.id, e.path.clone()))
                    .collect::<Vec<_>>(),
                st.out_dir.clone(),
                st.settings.clone(),
                st.jobs,
            )
        };
        let inputs: Vec<PathBuf> = ids_paths.iter().map(|(_, p)| p.clone()).collect();
        let ids: Vec<u64> = ids_paths.iter().map(|(id, _)| *id).collect();

        jobs::run_bulk(
            &tools,
            inputs,
            &out_dir,
            &settings,
            ctx2.scratch.path(),
            njobs,
            |idx, frac, done| {
                let mut st = ctx2.state.lock().unwrap();
                let id = ids[idx];
                let mut upload = None;
                if let Some(e) = st.entries.iter_mut().find(|e| e.id == id) {
                    e.progress = frac;
                    if let Some(item) = done {
                        match &item.result {
                            Ok((out, _in_b, out_b)) => {
                                e.status = Status::Done;
                                e.out_path = Some(out.display().to_string());
                                e.out_size = Some(*out_b);
                                upload = e.uploaded.then(|| e.path.clone());
                            }
                            Err(msg) => {
                                e.status = Status::Error;
                                e.error = Some(conversion_error(msg));
                            }
                        }
                    }
                }
                drop(st);
                // A finished entry is not converted or previewed again, so the
                // copy of an upload would only take up disk until the list is
                // cleared. A failed one keeps it for the retry.
                if let Some(path) = upload {
                    remove_upload(&path);
                    remove_previews(ctx2.scratch.path(), &format!("preview-{id}."));
                }
            },
        );
    });

    ok_json(&serde_json::json!({ "started": true }))
}

fn api_clear(ctx: &Arc<Ctx>) -> Response<std::io::Cursor<Vec<u8>>> {
    let mut st = ctx.state.lock().unwrap();
    if st.converting {
        return err_json(409, "Espera a que termine la conversión.");
    }
    remove_previews(ctx.scratch.path(), "preview-");
    for e in st.entries.drain(..) {
        if e.uploaded {
            remove_upload(&e.path);
        }
    }
    ok_json(&serde_json::json!({ "ok": true }))
}

fn api_open_output(ctx: &Arc<Ctx>) -> Response<std::io::Cursor<Vec<u8>>> {
    let dir = ctx.state.lock().unwrap().out_dir.clone();
    if let Err(e) = std::fs::create_dir_all(&dir) {
        return err_json(
            400,
            &format!("No pude crear la carpeta {}: {e}", dir.display()),
        );
    }
    open_in_os(&dir);
    ok_json(&serde_json::json!({ "ok": true }))
}

/// Get ready to exit on request: closing the browser tab does not end this
/// program, and without a window there is nothing else to close. Refused
/// while something that must not be cut short is running. Keep the state
/// locked until the exit: an upload that starts meanwhile would write its copy
/// to a temp folder without a lock file, and those are never swept.
fn leave(ctx: &Ctx) -> Result<MutexGuard<'_, AppState>, &'static str> {
    let st = ctx.state.lock().unwrap();
    if st.converting {
        return Err("Espera a que termine la conversión.");
    }
    if ctx.setup.lock().unwrap().installing {
        return Err("Espera a que termine la instalación.");
    }
    // The next run sweeps whatever cannot be deleted now.
    let _ = std::fs::remove_dir_all(ctx.scratch.path());
    Ok(st)
}

/// Uploads live in their own per-id scratch directory.
fn remove_upload(path: &Path) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::remove_dir_all(dir);
    }
}

fn remove_previews(scratch: &Path, prefix: &str) {
    for f in std::fs::read_dir(scratch).into_iter().flatten().flatten() {
        if f.file_name().to_string_lossy().starts_with(prefix) {
            let _ = std::fs::remove_file(f.path());
        }
    }
}

/// The byte range a player asks for, as (first, last) inclusive. `None` means
/// "send the whole file", which is also the right answer to a malformed or
/// multi-part header; `Some(None)` is a range outside the file.
fn requested_range(req: &Request, len: u64) -> Option<Option<(u64, u64)>> {
    let header = req.headers().iter().find(|h| h.field.equiv("Range"))?;
    let (first, last) = header
        .value
        .as_str()
        .strip_prefix("bytes=")?
        .split_once('-')?;
    let range = if first.is_empty() {
        let n: u64 = last.parse().ok()?;
        (len.saturating_sub(n), len.checked_sub(1).filter(|_| n > 0))
    } else {
        let last = match last {
            "" => u64::MAX,
            n => n.parse().ok()?,
        };
        let first: u64 = first.parse().ok()?;
        if last < first {
            return None;
        }
        (first, len.checked_sub(1).map(|end| end.min(last)))
    };
    Some(
        range
            .1
            .filter(|end| range.0 <= *end)
            .map(|end| (range.0, end)),
    )
}

/// GET /file/{id}/original  |  /file/{id}/preview/{name}
fn serve_file(req: Request, ctx: &Arc<Ctx>, path: &str) -> Result<(), std::io::Error> {
    let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    let id: u64 = parts.get(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    let kind = parts.get(2).copied().unwrap_or("");

    let file_path = match kind {
        "original" => {
            let st = ctx.state.lock().unwrap();
            st.entries
                .iter()
                .find(|e| e.id == id)
                .map(|e| e.path.clone())
        }
        "preview" => {
            // Only serve preview files we generated for this id, never
            // arbitrary paths.
            let name = parts.get(3).copied().unwrap_or("");
            let expected_prefix = format!("preview-{id}.");
            if name.starts_with(&expected_prefix) && !name.contains("..") {
                Some(ctx.scratch.path().join(name))
            } else {
                None
            }
        }
        _ => None,
    };

    match file_path.filter(|p| p.is_file()) {
        Some(p) => {
            let mut f = std::fs::File::open(&p)?;
            let len = f.metadata()?.len();
            let header = |k: &str, v: String| Header::from_bytes(k, v).unwrap();
            let mut headers = vec![
                header("Content-Type", content_type_for(&p).into()),
                header("Accept-Ranges", "bytes".into()),
            ];
            // Safari plays no video from a server that ignores ranges, and no
            // browser can seek in one.
            let (status, first, count) = match requested_range(&req, len) {
                None => (200, 0, len),
                Some(Some((first, last))) => {
                    headers.push(header(
                        "Content-Range",
                        format!("bytes {first}-{last}/{len}"),
                    ));
                    (206, first, last - first + 1)
                }
                Some(None) => {
                    headers.push(header("Content-Range", format!("bytes */{len}")));
                    (416, 0, 0)
                }
            };
            f.seek(SeekFrom::Start(first))?;
            let body = f.take(count);
            req.respond(
                // Chunked transfer would hide the length from the player.
                Response::new(status.into(), headers, body, Some(count as usize), None)
                    .with_chunked_threshold(usize::MAX),
            )
        }
        None => req.respond(Response::from_string("not found").with_status_code(404)),
    }
}

fn urldecode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                if let Ok(b) = u8::from_str_radix(hex, 16) {
                    out.push(b);
                    i += 3;
                    continue;
                }
                out.push(bytes[i]);
                i += 1;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urldecode_handles_utf8_and_spaces() {
        assert_eq!(urldecode("hola%20mundo.mp4"), "hola mundo.mp4");
        assert_eq!(urldecode("ni%C3%B1a.jpg"), "niña.jpg");
        assert_eq!(urldecode("a+b.png"), "a b.png");
        assert_eq!(urldecode("plain.mp4"), "plain.mp4");
        // Truncated escape stays as-is instead of panicking.
        assert_eq!(urldecode("bad%2"), "bad%2");
    }

    #[test]
    fn content_types_cover_outputs() {
        assert_eq!(content_type_for(Path::new("a.mp4")), "video/mp4");
        assert_eq!(content_type_for(Path::new("a.webp")), "image/webp");
        assert_eq!(
            content_type_for(Path::new("a.bin")),
            "application/octet-stream"
        );
    }
}
