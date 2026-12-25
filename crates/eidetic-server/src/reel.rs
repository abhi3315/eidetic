//! The reel page (`eidetic serve --reel <project>`): one project's slots in
//! order, a picker that swaps a slot's clip or moves its in-point, and a
//! preview render played on the page.
//!
//! What a project file means (parsing it, editing it, saving it, rendering
//! it) lives behind [`ReelHooks`], which the CLI wires to its reel code.
//! This module owns the HTTP side and writes no file itself: the only writes
//! are the hooks' save of the one project named at startup and its render
//! output. No request carries a path.

use crate::views::layout;
use crate::{AppState, ServerError};
use axum::Router;
use axum::extract::{Path, Query, RawQuery, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use eidetic_core::screen::Verdict;
use eidetic_core::{AssetId, Sha256};
use maud::{Markup, html};
use serde::Deserialize;
use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Instant;

pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// Reads a project file's bytes into what the page shows.
pub type ViewHook = Arc<dyn Fn(&[u8]) -> Result<ReelView, String> + Send + Sync>;
/// Applies one swap to the project whose bytes it is handed and saves it,
/// refusing when the file on disk no longer holds those bytes.
pub type SwapHook =
    Arc<dyn Fn(Vec<u8>, SwapRequest) -> BoxFuture<Result<SwapDone, ReelError>> + Send + Sync>;
/// Renders the preview of the project whose bytes it is handed.
pub type RenderHook = Arc<dyn Fn(Vec<u8>) -> BoxFuture<Result<RenderDone, String>> + Send + Sync>;

/// What the reel page needs from the code that understands project files.
pub struct ReelHooks {
    pub view: ViewHook,
    pub swap: SwapHook,
    pub render: RenderHook,
}

/// The project the reel page edits, and the hooks that read, edit and
/// render it.
pub struct ReelDeps {
    pub project: PathBuf,
    pub hooks: ReelHooks,
}

/// A project as the page shows it.
pub struct ReelView {
    pub prompt: String,
    /// The project's scope in words; empty for the whole library.
    pub scope: String,
    /// The search filters of that scope: the picker searches within them.
    pub filters: eidetic_db::SearchFilters,
    /// The music track's file name, if the reel has one.
    pub audio: Option<String>,
    pub slots: Vec<SlotView>,
}

/// One slot of the cut list as the page shows it.
#[derive(Debug, Clone)]
pub struct SlotView {
    pub asset: AssetId,
    /// The original's filename; None when the project never recorded it.
    pub filename: Option<String>,
    pub video: bool,
    /// In-point in seconds (0 for photos).
    pub start: f64,
    pub duration: f64,
    /// Clockwise turn the render applies (0, 90, 180 or 270).
    pub rotate: u16,
    pub pinned: bool,
    /// The effect drawn over this slot, by name.
    pub effect: Option<String>,
    /// Where the slot starts on the reel, in seconds.
    pub reel_at: f64,
    /// Where the slot starts in the music track, when there is one.
    pub music_at: Option<f64>,
    /// The moment whose stored embedding finds similar shots: a video's
    /// time in seconds, None for a photo.
    pub moment: Option<f64>,
}

/// One swap the page asks for: slot `slot` (1-based) gets `asset` from
/// `start`, or (no asset) its own clip from `start`, a slip.
#[derive(Debug, Clone, PartialEq)]
pub struct SwapRequest {
    pub slot: usize,
    pub asset: Option<AssetId>,
    pub start: Option<f64>,
}

/// A saved swap: the edit's notes, a line describing the new slot and the
/// bytes the save wrote.
#[derive(Debug, Clone)]
pub struct SwapDone {
    pub notes: Vec<String>,
    pub line: String,
    /// The page's next version is these bytes' sha256, not a re-read of
    /// the file, which another writer may have replaced since.
    pub saved: Vec<u8>,
}

/// A finished preview render.
#[derive(Debug, Clone)]
pub struct RenderDone {
    pub path: PathBuf,
    pub notes: Vec<String>,
}

/// Why a swap saved nothing; the text is shown to the owner verbatim.
#[derive(Debug, Clone, thiserror::Error)]
pub enum ReelError {
    /// The project file changed on disk while the swap ran.
    #[error("{0}")]
    Stale(String),
    /// The edit itself was refused.
    #[error("{0}")]
    Refused(String),
}

pub(crate) struct ReelState {
    app: AppState,
    project: PathBuf,
    hooks: ReelHooks,
    /// One save at a time, so the version check and the write see one file.
    save: tokio::sync::Mutex<()>,
    render: std::sync::Mutex<Render>,
    /// Bounds the ffmpeg frame grabs one page load starts.
    frames: tokio::sync::Semaphore,
}

impl ReelState {
    pub(crate) fn new(app: AppState, deps: ReelDeps) -> Arc<Self> {
        Arc::new(ReelState {
            app,
            project: deps.project,
            hooks: deps.hooks,
            save: tokio::sync::Mutex::new(()),
            render: std::sync::Mutex::new(Render::Idle),
            frames: tokio::sync::Semaphore::new(4),
        })
    }

    fn render_state(&self) -> std::sync::MutexGuard<'_, Render> {
        // A panic while holding the lock leaves a state worth reading.
        self.render.lock().unwrap_or_else(|e| e.into_inner())
    }
}

enum Render {
    Idle,
    Running {
        since: Instant,
    },
    Done {
        path: PathBuf,
        notes: Vec<String>,
        /// Seconds the render took.
        took: f64,
        /// Changes with every finished render, so the page's player
        /// fetches the new file rather than a cached one.
        tag: u128,
    },
    Failed {
        error: String,
    },
}

/// Project files are a few KB to a few hundred; anything bigger is not one.
const MAX_PROJECT_BYTES: u64 = 8 << 20;

const STALE: &str = "The project file changed on disk since this page loaded; nothing was \
     saved. Reload the page.";

const SCRIPT: &str = include_str!("picker.js");

/// Pages run only the script this server sends, are never framed by
/// another site, and load nothing from anywhere else.
const CSP: &str = "default-src 'self'; style-src 'self' 'unsafe-inline'; frame-ancestors 'none'";

const REEL_CSS: &str = r#"
/* The rules below set display on elements the script hides. */
[hidden] { display: none !important; }
.reel-meta { color: #555; margin: -0.5rem 0 1rem; }
.slots { list-style: none; padding: 0; margin: 0; display: grid; grid-template-columns: repeat(auto-fill, minmax(260px, 1fr)); gap: 0.6rem; }
.slot-card { display: flex; gap: 0.6rem; padding: 0.5rem; background: white; border: 1px solid #e5e5e5; border-radius: 4px; color: #111; text-decoration: none; }
.slot-card img { width: 112px; height: 112px; object-fit: cover; border-radius: 3px; background: #eee; flex: none; }
.slot-card .facts { display: flex; flex-direction: column; gap: 0.15rem; font-size: 0.8rem; min-width: 0; }
.slot-card .name { font-weight: 600; font-size: 0.9rem; overflow-wrap: anywhere; }
.slot-card .muted { color: #777; }
.badge { display: inline-block; padding: 0 0.35rem; border-radius: 3px; background: #111; color: white; font-size: 0.75rem; }
.badge.locked { background: #8a5a00; }
.preview-box { background: white; border: 1px solid #e5e5e5; border-radius: 4px; padding: 0.8rem; margin-bottom: 1rem; }
button.action { padding: 0.5rem 0.9rem; background: #111; color: white; border: 0; border-radius: 4px; cursor: pointer; font-size: 0.95rem; }
button.action:disabled { background: #999; cursor: not-allowed; }
button.plain { padding: 0.5rem 0.9rem; background: white; border: 1px solid #ccc; border-radius: 4px; cursor: pointer; font-size: 0.95rem; }
pre.result { white-space: pre-wrap; background: #f3f3f3; border-radius: 4px; padding: 0.6rem; margin: 0.6rem 0; }
pre.result:empty { display: none; }
video, img.picked { max-width: 100%; border-radius: 4px; background: #000; display: block; }
img.picked { background: #eee; max-height: 70vh; }
.current { display: flex; flex-wrap: wrap; gap: 1rem; align-items: flex-start; }
.current img { width: 320px; max-width: 100%; border-radius: 4px; background: #eee; }
.window-bar { position: relative; height: 10px; background: #ddd; border-radius: 5px; margin: 0.6rem 0; overflow: hidden; }
.window-bar .window { position: absolute; top: 0; bottom: 0; background: #2a6edb; }
.window-bar .window.over { background: #c0392b; }
.controls { display: flex; flex-wrap: wrap; gap: 0.6rem; align-items: center; margin: 0.4rem 0; }
.controls input[type=number] { width: 7rem; padding: 0.45rem; border: 1px solid #ccc; border-radius: 4px; font-size: 1rem; }
.warn { color: #a12; }
.slot-card .offline-notice { margin: 0; padding: 0.3rem; font-size: 0.7rem; overflow-wrap: anywhere; }
.slot-card > .offline-notice { flex: none; width: 112px; height: 112px; box-sizing: border-box; overflow: hidden; }
.tile .caption { position: absolute; left: 0; right: 0; bottom: 0; background: rgba(0,0,0,0.6); color: white; font-size: 0.7rem; padding: 0.15rem 0.3rem; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
.tile .used { position: absolute; top: 0.3rem; right: 0.3rem; background: #8a5a00; color: white; padding: 0.1rem 0.4rem; border-radius: 3px; font-size: 0.7rem; }
.tile .flag { position: absolute; top: 1.7rem; left: 0.3rem; background: #a12; color: white; padding: 0.1rem 0.4rem; border-radius: 3px; font-size: 0.7rem; z-index: 1; }
"#;

pub(crate) fn router(state: Arc<ReelState>) -> Router {
    // Every state-changing request must come from a page this server sent.
    let guarded = Router::new()
        .route("/reel/slots/{n}/swap", post(swap))
        .route("/reel/preview", post(start_preview))
        .route_layer(axum::middleware::from_fn(require_same_origin));
    Router::new()
        .route("/reel", get(reel_page))
        .route("/reel/picker.js", get(script))
        .route("/reel/slots/{n}", get(slot_page))
        .route("/reel/slots/{n}/pick/{asset}", get(pick_page))
        .route("/reel/slots/{n}/frame", get(frame))
        .route("/reel/preview/status", get(preview_status))
        .route("/reel/preview.mp4", get(preview_file))
        .merge(guarded)
        .with_state(state)
}

/// Refuse a POST whose `Origin` is not `http://<Host>` for a loopback
/// `Host`: a page on another site, or on another port of this machine,
/// cannot make the owner's browser edit the project. A request without an
/// Origin (or with `null`) is refused too: current browsers send one with
/// every POST, so only something unusual lacks it.
async fn require_same_origin(req: Request, next: axum::middleware::Next) -> Response {
    let headers = req.headers();
    let host = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("");
    let origin = headers.get(header::ORIGIN).and_then(|h| h.to_str().ok());
    let same = crate::local_name(host).is_some()
        && origin.is_some_and(|o| o.strip_prefix("http://") == Some(host));
    if same {
        next.run(req).await
    } else {
        text(
            StatusCode::FORBIDDEN,
            "Refused: this request did not come from the reel page of this server (its Origin \
             must be http:// and the Host it was sent to, which must be localhost, 127.0.0.1 \
             or [::1]); nothing was changed.",
        )
    }
}

/// A plain-text reply, never sniffed as anything else.
fn text(status: StatusCode, body: impl Into<String>) -> Response {
    (
        status,
        [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        body.into(),
    )
        .into_response()
}

fn html_page(title: &str, body: Markup) -> Response {
    let body = html! {
        style { (maud::PreEscaped(REEL_CSS)) }
        (body)
        script src="/reel/picker.js" defer {}
    };
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CONTENT_SECURITY_POLICY, CSP),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        layout(title, body).into_string(),
    )
        .into_response()
}

/// The project file's bytes: a regular file of at most
/// [`MAX_PROJECT_BYTES`], read off the async executor.
async fn read_project(path: &std::path::Path) -> Result<Vec<u8>, String> {
    let owned = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        use std::io::Read;
        let fail = |e: std::io::Error| format!("could not read {}: {e}", owned.display());
        let not_a_file = || format!("{} is not a regular file", owned.display());
        // Checked before opening: opening a FIFO for reading blocks until a
        // writer appears. Re-checked on the handle in case the path was
        // swapped in between.
        if !std::fs::metadata(&owned).map_err(fail)?.is_file() {
            return Err(not_a_file());
        }
        let file = std::fs::File::open(&owned).map_err(fail)?;
        if !file.metadata().map_err(fail)?.is_file() {
            return Err(not_a_file());
        }
        let mut bytes = Vec::new();
        file.take(MAX_PROJECT_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(fail)?;
        if bytes.len() as u64 > MAX_PROJECT_BYTES {
            return Err(format!(
                "{} is larger than {MAX_PROJECT_BYTES} bytes; that is not a reel project",
                owned.display()
            ));
        }
        Ok(bytes)
    })
    .await
    .map_err(|e| format!("project reader failed: {e}"))?
}

/// What a page embeds to name the file it was made from: its sha256.
fn version(bytes: &[u8]) -> String {
    use sha2::Digest;
    let mut digest = [0u8; 32];
    digest.copy_from_slice(&sha2::Sha256::digest(bytes));
    Sha256::from_bytes(digest).to_string()
}

/// The project as it is on disk now: its bytes, view and version.
async fn load(state: &ReelState) -> Result<(Vec<u8>, ReelView, String), Response> {
    let bytes = read_project(&state.project)
        .await
        .map_err(|e| text(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let view =
        (state.hooks.view)(&bytes).map_err(|e| text(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let v = version(&bytes);
    Ok((bytes, view, v))
}

/// [`load`] for a page that shows the slots' names: a slot saved without
/// its filename is named from the library, as the cut list names it.
async fn load_named(state: &ReelState) -> Result<(Vec<u8>, ReelView, String), Response> {
    let (bytes, mut view, v) = load(state).await?;
    let unnamed: Vec<AssetId> = view
        .slots
        .iter()
        .filter(|s| s.filename.is_none())
        .map(|s| s.asset)
        .collect();
    if !unnamed.is_empty() {
        let names = state
            .app
            .repo
            .fetch_original_filenames(&unnamed)
            .await
            .map_err(|e| ServerError::DbFailed(e).into_response())?;
        for slot in view.slots.iter_mut().filter(|s| s.filename.is_none()) {
            slot.filename = names.get(&slot.asset).cloned();
        }
    }
    Ok((bytes, view, v))
}

/// Slot `n` (1-based) of `view`, or the 404 that says there is none.
fn slot_of(view: &ReelView, n: usize) -> Result<SlotView, Box<Response>> {
    n.checked_sub(1)
        .and_then(|i| view.slots.get(i))
        .cloned()
        .ok_or_else(|| {
            Box::new(text(
                StatusCode::NOT_FOUND,
                format!(
                    "Not found: no slot {n}; the reel has {} slot(s)",
                    view.slots.len()
                ),
            ))
        })
}

/// `secs` as `m:ss.s`, as the cut list prints times.
fn clock(secs: f64) -> String {
    let tenths = (secs.max(0.0) * 10.0).round() as u64;
    format!("{}:{:02}.{}", tenths / 600, tenths % 600 / 10, tenths % 10)
}

fn slot_name(slot: &SlotView) -> &str {
    slot.filename.as_deref().unwrap_or("unnamed")
}

/// The query string of a slot's frame: it names what the frame shows, so
/// a cached frame is only reused while the slot still shows it.
fn frame_query(slot: &SlotView) -> String {
    format!("a={}&t={:.3}&r={}", slot.asset, slot.start, slot.rotate)
}

fn frame_url(n: usize, slot: &SlotView) -> String {
    format!("/reel/slots/{n}/frame?{}", frame_query(slot))
}

/// An in-point floored to a hundredth, as the page offers it.
fn hundredths(t: f64) -> f64 {
    (t.max(0.0) * 100.0 + 1e-6).floor() / 100.0
}

async fn script() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        SCRIPT,
    )
        .into_response()
}

async fn reel_page(State(state): State<Arc<ReelState>>) -> Response {
    let (_, view, version) = match load_named(&state).await {
        Ok(loaded) => loaded,
        Err(r) => return r,
    };
    let offline = match offline_frames(&state.app, &view.slots).await {
        Ok(o) => o,
        Err(e) => return e.into_response(),
    };
    let total: f64 = view.slots.iter().map(|s| s.duration).sum();
    let body = html! {
        div id="reel" data-version=(version) {
            h2 { "Reel: " (view.prompt) " (" (view.slots.len()) " slots, " (format!("{total:.1}")) " s)" }
            p class="reel-meta" {
                "Project " (state.project.display())
                @if !view.scope.is_empty() { " · scope: " (view.scope) }
                @if let Some(a) = &view.audio { " · music: " (a) }
            }
            section class="preview-box" id="preview-box"
                data-start="/reel/preview" data-status="/reel/preview/status" {
                div class="controls" {
                    button type="button" class="action" id="render" { "Render preview" }
                    span id="render-state" {}
                }
                pre class="result" id="render-result" role="alert" {}
                video id="preview" controls preload="metadata" hidden {}
            }
            ol class="slots" {
                @for (i, slot) in view.slots.iter().enumerate() {
                    li { (slot_card(i + 1, slot, offline.get(&slot.asset))) }
                }
            }
        }
    };
    html_page("Reel", body)
}

/// A slot whose original cannot be opened now.
struct OfflineFrame {
    offline: eidetic_db::Offline,
    /// Whether its frame still shows, from its medium thumbnail.
    thumbnail: bool,
}

/// The slots among `slots` whose original cannot be opened now, by asset,
/// resolved as [`frame`] resolves them (so a changed file is caught too).
async fn offline_frames(
    app: &AppState,
    slots: &[SlotView],
) -> Result<HashMap<AssetId, OfflineFrame>, ServerError> {
    let ids: Vec<AssetId> = slots
        .iter()
        .map(|s| s.asset)
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect();
    let mut out = HashMap::new();
    for (id, original) in crate::handlers::originals_of(app, &ids).await? {
        let eidetic_db::Original::Offline(offline) = original else {
            continue;
        };
        let photo = slots.iter().any(|s| s.asset == id && !s.video);
        let thumbnail = photo && thumbnail_file(app, id).await?.is_some();
        out.insert(id, OfflineFrame { offline, thumbnail });
    }
    Ok(out)
}

/// A photo's medium thumbnail, when it is on disk: what its slot frame
/// shows. It lives in the library directory, so it never goes offline.
async fn thumbnail_file(app: &AppState, id: AssetId) -> Result<Option<PathBuf>, ServerError> {
    let Some(detail) = app
        .repo
        .fetch_by_id(id)
        .await
        .map_err(ServerError::DbFailed)?
        .filter(|d| d.thumbnails_generated)
    else {
        return Ok(None);
    };
    let path = eidetic_ingest::thumbnail::thumbnail_path(
        &app.library_dir,
        &detail.hash,
        eidetic_ingest::thumbnail::ThumbSize::Medium,
    );
    let is_file = tokio::fs::metadata(&path).await.is_ok_and(|m| m.is_file());
    Ok(is_file.then_some(path))
}

fn slot_card(n: usize, slot: &SlotView, offline: Option<&OfflineFrame>) -> Markup {
    html! {
        a class="slot-card" href=(format!("/reel/slots/{n}")) {
            @match offline {
                Some(o) if !o.thumbnail => {
                    div class="offline-notice" title=(o.offline.to_string()) { (o.offline.to_string()) }
                }
                _ => { img src=(frame_url(n, slot)) loading="lazy" alt=(format!("slot {n}")); }
            }
            div class="facts" {
                @if let Some(o) = offline.filter(|o| o.thumbnail) {
                    span class="offline-notice" { (o.offline.to_string()) }
                }
                span class="name" { (n) ". " (slot_name(slot)) }
                span {
                    @if slot.video { "video from " (clock(slot.start)) " · " }
                    @else { "photo · " }
                    (format!("{:.1} s", slot.duration))
                }
                @if slot.pinned { span { span class="badge locked" { "🔒 locked" } } }
                @if let Some(e) = &slot.effect { span { span class="badge" { (e) } } }
                span class="muted" {
                    "starts at " (clock(slot.reel_at)) " in the reel"
                    @if let Some(m) = slot.music_at { ", " (clock(m)) " in the track" }
                }
            }
        }
    }
}

#[derive(Deserialize)]
struct SlotQuery {
    q: Option<String>,
}

/// One candidate on a slot's page.
struct Candidate {
    id: AssetId,
    hash: Sha256,
    thumbnails: bool,
    name: String,
    video: bool,
    duration: Option<f64>,
    /// Where the pick page starts the player.
    at: f64,
    score: Option<f32>,
    /// The local screen's verdict when it marks the shot (junk-flagged or
    /// low-scored); the page is served only on this machine, so its reason
    /// shows.
    screen: Option<Verdict>,
}

async fn slot_page(
    State(state): State<Arc<ReelState>>,
    Path(n): Path<usize>,
    Query(q): Query<SlotQuery>,
) -> Response {
    let (_, view, version) = match load_named(&state).await {
        Ok(loaded) => loaded,
        Err(r) => return r,
    };
    let slot = match slot_of(&view, n) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    let offline = match offline_frames(&state.app, std::slice::from_ref(&slot)).await {
        Ok(mut o) => o.remove(&slot.asset),
        Err(e) => return e.into_response(),
    };
    let query = q.q.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let (found, empty_note) = if slot.pinned {
        (Vec::new(), None)
    } else {
        match candidates(&state.app, &view, &slot, query).await {
            Ok(found) => found,
            Err(e) => return e.into_response(),
        }
    };
    // Where else each candidate already sits in the reel.
    let mut used: HashMap<AssetId, Vec<usize>> = HashMap::new();
    for (i, s) in view.slots.iter().enumerate() {
        used.entry(s.asset).or_default().push(i + 1);
    }
    let body = html! {
        div id="slot" data-version=(version) {
            p { a href="/reel" { "← the reel" } }
            h2 { "Slot " (n) " of " (view.slots.len()) ": " (slot_name(&slot)) }
            div class="current" {
                @match &offline {
                    Some(o) if !o.thumbnail => { (crate::handlers::offline_notice(&o.offline)) }
                    _ => { img src=(frame_url(n, &slot)) alt=(format!("slot {n}")); }
                }
                div {
                    @if let Some(o) = offline.as_ref().filter(|o| o.thumbnail) {
                        (crate::handlers::offline_notice(&o.offline))
                    }
                    p {
                        @if slot.video { "Video from " (clock(slot.start)) ", " }
                        @else { "Photo, " }
                        (format!("{:.1} s", slot.duration)) " long; starts at "
                        (clock(slot.reel_at)) " in the reel"
                        @if let Some(m) = slot.music_at { ", " (clock(m)) " in the track" }
                        "."
                    }
                    @if let Some(e) = &slot.effect { p { "Effect: " span class="badge" { (e) } } }
                    @if slot.pinned {
                        p {
                            span class="badge locked" { "🔒 locked" }
                            " This slot is pinned, so it cannot be swapped here. Unpin it with "
                            code { "eidetic reel edit <project> --unpin " (n) }
                            " first if it should change."
                        }
                    } @else if slot.video {
                        p {
                            a href=(format!("/reel/slots/{n}/pick/{}?t={}", slot.asset, slot.start)) {
                                "Move this clip's in-point"
                            }
                            " (keeps the clip, its turn and framing)"
                        }
                    }
                }
            }
            @if !slot.pinned {
                h2 { "Pick a replacement" }
                @if !view.scope.is_empty() { p class="reel-meta" { "Within the project's scope: " (view.scope) } }
                form class="search" action=(format!("/reel/slots/{n}")) method="get" {
                    input type="text" name="q" placeholder="Search for a shot…" value=(query.unwrap_or(""));
                    button type="submit" { "Search" }
                }
                @if query.is_some() {
                    h2 { "Results for " (query.unwrap_or("")) " (" (found.len()) ")" }
                } @else {
                    h2 { "Shots like this one" }
                }
                @if let Some(note) = &empty_note {
                    p class="empty" { (note) }
                } @else if found.is_empty() {
                    p class="empty" { "No results." }
                } @else {
                    div class="grid" {
                        @for c in &found {
                            (candidate_tile(n, c, used.get(&c.id).map(Vec::as_slice).unwrap_or(&[])))
                        }
                    }
                }
            }
        }
    };
    html_page(&format!("Slot {n}"), body)
}

fn candidate_tile(n: usize, c: &Candidate, used: &[usize]) -> Markup {
    let label = match (c.video, c.duration) {
        (true, Some(d)) => format!("video {d:.1} s"),
        (true, None) => "video".to_string(),
        (false, _) => "photo".to_string(),
    };
    let href = if c.video {
        format!("/reel/slots/{n}/pick/{}?t={}", c.id, c.at)
    } else {
        format!("/reel/slots/{n}/pick/{}", c.id)
    };
    let title = match &c.screen {
        Some(v) => format!("{}: {}: {}", c.name, v.screen.mark(), v.reason),
        None => c.name.clone(),
    };
    html! {
        a class="tile" href=(href) title=(title) {
            @if let Some(v) = &c.screen {
                span class="flag" { (v.screen.mark()) }
            }
            @if c.thumbnails {
                img src=(format!("/thumbs/m/{}", c.hash)) loading="lazy" alt=(c.name);
            } @else {
                div class="tile-placeholder" { span class="filename" { (c.name) } }
            }
            span class="play-badge" { (label) }
            @if !used.is_empty() {
                span class="used" {
                    "in slot" @if used.len() > 1 { "s" } " "
                    (used.iter().map(usize::to_string).collect::<Vec<_>>().join(", "))
                }
            }
            span class="caption" {
                (c.name)
                @if let Some(s) = c.score { " · " (format!("{:.0}%", s * 100.0)) }
            }
        }
    }
}

/// The candidates for `slot`: the semantic search for `query` within the
/// project's scope, or before any query the shots most like the slot's
/// current moment (the slot's own clip left out). With no query and no
/// stored embedding for that moment, no candidates and why.
async fn candidates(
    app: &AppState,
    view: &ReelView,
    slot: &SlotView,
    query: Option<&str>,
) -> Result<(Vec<Candidate>, Option<String>), ServerError> {
    const LIMIT: u32 = 24;
    // Never offered: what the local screen flagged private (docs/screen.md),
    // left out before the cut to LIMIT so a page stays full. Opening one by
    // its pick page still works, as an exact swap does.
    let private = app
        .repo
        .screens()
        .private_ids()
        .await
        .map_err(ServerError::DbFailed)?;
    let hits = match query {
        Some(q) => {
            let vec = crate::handlers::embed_query(app, q).await?;
            let mut filters = view.filters.clone();
            filters.exclude.extend(private.iter().copied());
            app.repo
                .search(q, &vec, app.model_id, LIMIT, &filters)
                .await
                .map_err(ServerError::DbFailed)?
        }
        None => {
            let key = eidetic_db::MomentKey {
                asset: slot.asset,
                at: slot.moment,
            };
            let signals = app
                .repo
                .fetch_moment_signals(app.model_id, &[key])
                .await
                .map_err(ServerError::DbFailed)?;
            let Some(embedding) = signals.into_iter().next().and_then(|s| s.embedding) else {
                let why = "This shot has no stored embedding from the loaded model, so there is \
                           nothing to compare it with; search for a shot above (or run `eidetic \
                           embed`).";
                return Ok((Vec::new(), Some(why.to_string())));
            };
            let allowed = app
                .repo
                .fetch_filtered_ids(&view.filters)
                .await
                .map_err(ServerError::DbFailed)?;
            let wanted =
                (LIMIT + 1).saturating_add(u32::try_from(private.len()).unwrap_or(u32::MAX));
            app.repo
                .search_similar(&embedding, app.model_id, wanted, allowed.as_ref())
                .await
                .map_err(ServerError::DbFailed)?
                .into_iter()
                .filter(|h| h.id != slot.asset && !private.contains(&h.id))
                .take(LIMIT as usize)
                .collect()
        }
    };
    // A swap never picks an offline original (ADR-0016), so neither does
    // the picker.
    let ids: Vec<AssetId> = hits.iter().map(|h| h.id).collect();
    let offline = crate::handlers::offline_among(app, &ids).await?;
    let names = app
        .repo
        .fetch_original_filenames(&ids)
        .await
        .map_err(ServerError::DbFailed)?;
    let mut screens = app
        .repo
        .screens()
        .fetch(&ids)
        .await
        .map_err(ServerError::DbFailed)?;
    let mut found: Vec<Candidate> = hits
        .into_iter()
        .filter(|h| !offline.contains_key(&h.id))
        .map(|h| {
            let video = h
                .mime_type
                .as_deref()
                .is_some_and(|m| m.starts_with("video/"));
            // Centre the slot's length on the matched moment, inside the clip.
            let at = match (h.frame_ts, h.duration_secs) {
                (Some(t), Some(d)) => (t - slot.duration / 2.0).min(d - slot.duration).max(0.0),
                (Some(t), None) => (t - slot.duration / 2.0).max(0.0),
                _ => 0.0,
            };
            Candidate {
                id: h.id,
                hash: h.hash,
                thumbnails: h.thumbnails_generated,
                name: names
                    .get(&h.id)
                    .cloned()
                    .unwrap_or_else(|| h.id.to_string()),
                video,
                duration: h.duration_secs,
                at: hundredths(at),
                score: query.map(|_| h.score),
                screen: screens.remove(&h.id).filter(|v| v.screen.is_marked()),
            }
        })
        .collect();
    // Junk-flagged and low-scored shots last, in their own order, as plans
    // place them.
    found.sort_by_key(|c| c.screen.is_some());
    Ok((found, None))
}

#[derive(Deserialize)]
struct PickQuery {
    t: Option<f64>,
}

async fn pick_page(
    State(state): State<Arc<ReelState>>,
    Path((n, asset)): Path<(usize, uuid::Uuid)>,
    Query(q): Query<PickQuery>,
) -> Response {
    let (_, view, version) = match load_named(&state).await {
        Ok(loaded) => loaded,
        Err(r) => return r,
    };
    let slot = match slot_of(&view, n) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    let asset = AssetId::from(asset);
    let detail = match state.app.repo.fetch_by_id(asset).await {
        Ok(Some(d)) => d,
        Ok(None) => return ServerError::NotFound(format!("asset {asset}")).into_response(),
        Err(e) => return ServerError::DbFailed(e).into_response(),
    };
    let mime = detail.mime_type.clone().unwrap_or_default();
    let video = mime.starts_with("video/");
    let photo = mime.starts_with("image/");
    let same = asset == slot.asset;
    let start = hundredths(
        q.t.filter(|t| t.is_finite() && *t >= 0.0)
            .unwrap_or(if same { slot.start } else { 0.0 }),
    );
    let len = slot.duration;
    let duration = detail.duration_secs;
    let over = duration.is_some_and(|d| start + len > d + 1e-6);
    let action = format!("/reel/slots/{n}/swap");
    // The slot's own clip: no asset, so the save moves the in-point and
    // keeps everything else.
    let asset_field = if same {
        String::new()
    } else {
        asset.to_string()
    };
    // A flagged shot can still be picked here, as an exact swap places it.
    let screen = match state.app.repo.screens().fetch(&[asset]).await {
        Ok(mut s) => s.remove(&asset).filter(|v| v.screen.is_marked()),
        Err(e) => return ServerError::DbFailed(e).into_response(),
    };
    let body = html! {
        div id="pick-page" data-version=(version) {
            p {
                a href="/reel" { "← the reel" } " · "
                a href=(format!("/reel/slots/{n}")) { "slot " (n) }
            }
            @if let Some(v) = &screen {
                p class="warn" {
                    "The screen flagged this shot " strong { (v.screen.mark()) } ": " (v.reason)
                    ". Plans leave it out or place it last; saving it here places it as asked."
                }
            }
            h2 {
                "Slot " (n) ": "
                @if same && video { "move the in-point of " } @else { "replace with " }
                (detail.original_filename)
            }
            p class="reel-meta" {
                "Now: " (slot_name(&slot))
                @if slot.video { " from " (clock(slot.start)) }
                ", " (format!("{len:.1} s")) "."
            }
            @if slot.pinned {
                p {
                    span class="badge locked" { "🔒 locked" }
                    " Slot " (n) " is pinned; unpin it with "
                    code { "eidetic reel edit <project> --unpin " (n) }
                    " before swapping it."
                }
            } @else if video {
                form id="pick" data-action=(action) data-version=(version)
                    data-asset=(asset_field) data-length=(len)
                    data-duration=(duration.map(|d| d.to_string()).unwrap_or_default()) {
                    @if let Some(src) = crate::handlers::video_src(&detail) {
                        video id="player" controls preload="metadata"
                            src=(format!("{src}#t={start}")) {}
                    } @else {
                        p class="empty" {
                            "This video's codec ("
                            (detail.video_codec.as_deref().unwrap_or("unknown"))
                            ") doesn't play in browsers, so it cannot be scrubbed here. Run "
                            code { "eidetic transcode" }
                            " to make a playable copy, or type the in-point below."
                        }
                    }
                    div class="window-bar" { div class="window" id="window" {} }
                    div class="controls" {
                        label for="start" { "In-point (s)" }
                        input type="number" id="start" name="start" min="0" step="0.01" value=(start);
                        button type="button" class="plain" id="play-window" { "Play window" }
                    }
                    p id="readout" {
                        "window " (clock(start)) " – " (clock(start + len))
                        " (slot length " (format!("{len:.1}")) " s"
                        @if let Some(d) = duration { "; clip " (format!("{d:.1}")) " s" }
                        ")"
                    }
                    p id="over" class="warn" hidden[!over] {
                        "The window runs past the end of the clip; move the in-point earlier."
                    }
                    div class="controls" {
                        button type="submit" class="action" id="save" disabled[over] {
                            @if same { "Save the new in-point" } @else { "Save this clip" }
                        }
                    }
                    pre class="result" id="result" role="alert" {}
                }
            } @else if photo && same {
                p { "This photo is already in slot " (n) "; pick another shot." }
            } @else if photo {
                form id="pick" data-action=(action) data-version=(version)
                    data-asset=(asset_field) data-length=(len) data-duration="" {
                    @if detail.thumbnails_generated {
                        img class="picked" src=(format!("/thumbs/m/{}", detail.hash)) alt=(detail.original_filename);
                    }
                    p { "A photo holds for the slot's " (format!("{len:.1}")) " s." }
                    div class="controls" {
                        button type="submit" class="action" id="save" { "Save this photo" }
                    }
                    pre class="result" id="result" role="alert" {}
                }
            } @else {
                p class="empty" { (detail.original_filename) " is neither a photo nor a video." }
            }
        }
    };
    html_page(&format!("Slot {n}"), body)
}

async fn swap(
    State(state): State<Arc<ReelState>>,
    Path(n): Path<usize>,
    axum::Form(form): axum::Form<Vec<(String, String)>>,
) -> Response {
    let field = |name: &str| {
        form.iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.trim())
            .filter(|v| !v.is_empty())
    };
    let Some(seen) = field("version") else {
        return text(
            StatusCode::BAD_REQUEST,
            "Bad request: no version; reload the page.",
        );
    };
    let asset = match field("asset").map(uuid::Uuid::parse_str) {
        None => None,
        Some(Ok(id)) => Some(AssetId::from(id)),
        Some(Err(_)) => {
            return text(
                StatusCode::BAD_REQUEST,
                "Bad request: asset must be an asset id.",
            );
        }
    };
    let start = match field("start").map(str::parse::<f64>) {
        None => None,
        Some(Ok(t)) if t.is_finite() => Some(t),
        Some(_) => {
            return text(
                StatusCode::BAD_REQUEST,
                "Bad request: start must be a number of seconds.",
            );
        }
    };

    let request = SwapRequest {
        slot: n,
        asset,
        start,
    };
    let seen = seen.to_string();
    // Its own task, so a request dropped mid-save (a closed tab) keeps the
    // lock until the save it started has finished.
    let saving = tokio::spawn(async move {
        let _one_at_a_time = state.save.lock().await;
        let bytes = match read_project(&state.project).await {
            Ok(b) => b,
            Err(e) => return text(StatusCode::INTERNAL_SERVER_ERROR, e),
        };
        if version(&bytes) != seen {
            return text(StatusCode::CONFLICT, STALE);
        }
        match (state.hooks.swap)(bytes, request).await {
            Ok(done) => {
                let mut body = format!("Saved. {}", done.line);
                for note in &done.notes {
                    body.push('\n');
                    body.push_str(note);
                }
                let mut reply = text(StatusCode::OK, body);
                // The page saves again against the file it just wrote.
                if let Ok(v) = HeaderValue::from_str(&version(&done.saved)) {
                    reply.headers_mut().insert("x-project-version", v);
                }
                reply
            }
            Err(ReelError::Stale(why)) => text(StatusCode::CONFLICT, why),
            Err(ReelError::Refused(why)) => text(StatusCode::UNPROCESSABLE_ENTITY, why),
        }
    });
    saving.await.unwrap_or_else(|e| {
        text(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("The save stopped unexpectedly: {e}"),
        )
    })
}

async fn start_preview(State(state): State<Arc<ReelState>>) -> Response {
    {
        let mut render = state.render_state();
        if let Render::Running { since } = *render {
            return text(
                StatusCode::CONFLICT,
                format!(
                    "A preview is already rendering (started {:.0} s ago); wait for it.",
                    since.elapsed().as_secs_f64()
                ),
            );
        }
        *render = Render::Running {
            since: Instant::now(),
        };
    }
    let task = Arc::clone(&state);
    tokio::spawn(async move {
        let since = Instant::now();
        let outcome = match read_project(&task.project).await {
            Err(e) => Err(e),
            // Its own task, so a panic in the render ends as a failure
            // rather than leaving the state Running forever.
            Ok(bytes) => match tokio::spawn((task.hooks.render)(bytes)).await {
                Ok(done) => done,
                Err(e) => Err(format!("the render stopped unexpectedly: {e}")),
            },
        };
        *task.render_state() = match outcome {
            Ok(done) => Render::Done {
                path: done.path,
                notes: done.notes,
                took: since.elapsed().as_secs_f64(),
                tag: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_millis()),
            },
            Err(error) => Render::Failed { error },
        };
    });
    text(StatusCode::ACCEPTED, "Rendering the preview…")
}

async fn preview_status(State(state): State<Arc<ReelState>>) -> Response {
    let status = match &*state.render_state() {
        Render::Idle => serde_json::json!({"state": "idle"}),
        Render::Running { since } => serde_json::json!({
            "state": "rendering",
            "elapsed_secs": since.elapsed().as_secs_f64(),
        }),
        Render::Done {
            notes, took, tag, ..
        } => serde_json::json!({
            "state": "done",
            "elapsed_secs": took,
            "notes": notes,
            "url": format!("/reel/preview.mp4?v={tag}"),
        }),
        Render::Failed { error } => serde_json::json!({"state": "failed", "error": error}),
    };
    ([(header::CACHE_CONTROL, "no-store")], axum::Json(status)).into_response()
}

async fn preview_file(State(state): State<Arc<ReelState>>, req: Request) -> Response {
    use tower::ServiceExt;
    let path = match &*state.render_state() {
        Render::Done { path, .. } => path.clone(),
        _ => {
            return text(
                StatusCode::NOT_FOUND,
                "Not found: no preview has finished yet.",
            );
        }
    };
    let mime: mime::Mime = "video/mp4".parse().expect("video/mp4 is a valid mime type");
    match tower_http::services::ServeFile::new_with_mime(path, &mime)
        .oneshot(req)
        .await
    {
        Ok(response) => {
            let mut response = response.map(axum::body::Body::new);
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
            response
        }
        Err(infallible) => match infallible {},
    }
}

/// A slot's picture as the reel shows it, small: a video's frame at its
/// in-point, a photo's medium thumbnail (its original when it has none),
/// turned as the render turns it. The original is the file the database
/// resolves now, as `/raw` serves it; an offline one answers 503
/// `offline: …`.
async fn frame(
    State(state): State<Arc<ReelState>>,
    Path(n): Path<usize>,
    RawQuery(query): RawQuery,
) -> Response {
    let (_, view, _) = match load(&state).await {
        Ok(loaded) => loaded,
        Err(r) => return r,
    };
    let slot = match slot_of(&view, n) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    if query.as_deref() != Some(frame_query(&slot).as_str()) {
        return text(
            StatusCode::NOT_FOUND,
            format!("Not found: slot {n} no longer shows that frame"),
        );
    }
    let thumb = if slot.video {
        None
    } else {
        match thumbnail_file(&state.app, slot.asset).await {
            Ok(t) => t,
            Err(e) => return e.into_response(),
        }
    };
    let picture = match thumb {
        Some(path) => Picture::Thumbnail(path),
        None => match crate::handlers::original(&state.app, slot.asset).await {
            Ok(path) => Picture::Original(path),
            Err(e) => return e.into_response(),
        },
    };
    let Ok(_permit) = state.frames.acquire().await else {
        return text(StatusCode::SERVICE_UNAVAILABLE, "shutting down");
    };
    let grabbed = tokio::task::spawn_blocking(move || slot_picture(&slot, &picture)).await;
    match grabbed {
        Ok(Ok(bytes)) => (
            [
                (header::CONTENT_TYPE, "image/jpeg"),
                (header::CACHE_CONTROL, "private, max-age=3600"),
            ],
            bytes,
        )
            .into_response(),
        Ok(Err(e)) => {
            tracing::warn!("slot {n} frame: {e}");
            text(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not grab the frame.",
            )
        }
        Err(e) => {
            tracing::warn!("slot {n} frame thread failed: {e}");
            text(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not grab the frame.",
            )
        }
    }
}

/// What a slot's frame is made from.
enum Picture {
    /// A photo's medium thumbnail, already upright.
    Thumbnail(PathBuf),
    /// The original, as resolved now.
    Original(PathBuf),
}

/// The JPEG [`frame`] serves. Runs on a blocking thread: ffmpeg and image
/// decoding block.
fn slot_picture(slot: &SlotView, picture: &Picture) -> Result<Vec<u8>, String> {
    let img = match picture {
        Picture::Thumbnail(p) => image::open(p).map_err(|e| e.to_string())?,
        Picture::Original(p) if slot.video => {
            let sdr = eidetic_ingest::video::sdr_filter(p);
            eidetic_ingest::video::extract_frame(p, slot.start, sdr)
                .map_err(|e| e.to_string())?
                .ok_or("ffmpeg is not installed")?
        }
        Picture::Original(p) => {
            eidetic_ml::image_io::load_oriented_image(p).map_err(|e| e.to_string())?
        }
    };
    let img = img.thumbnail(360, 360);
    let img = match slot.rotate {
        90 => img.rotate90(),
        180 => img.rotate180(),
        270 => img.rotate270(),
        _ => img,
    };
    let mut bytes = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut std::io::Cursor::new(&mut bytes), 80)
        .encode_image(&img.to_rgb8())
        .map_err(|e| e.to_string())?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_prints_like_the_cut_list() {
        assert_eq!(clock(2.5), "0:02.5");
        assert_eq!(clock(59.96), "1:00.0");
        assert_eq!(clock(62.0), "1:02.0");
    }

    #[test]
    fn in_points_floor_to_a_hundredth() {
        assert_eq!(hundredths(2.509), 2.5);
        assert_eq!(hundredths(2.5), 2.5);
        assert_eq!(hundredths(-1.0), 0.0);
    }

    /// A photo slot's frame is turned as the render turns it: a landscape
    /// photo in a slot turned 90° shows portrait.
    #[test]
    fn a_turned_slot_shows_its_frame_turned() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("wide.jpg");
        image::RgbImage::from_fn(96, 48, |x, _| image::Rgb([x as u8, 0, 0]))
            .save(&source)
            .unwrap();
        let slot = |rotate| SlotView {
            asset: AssetId::new(),
            filename: None,
            video: false,
            start: 0.0,
            duration: 2.0,
            rotate,
            pinned: false,
            effect: None,
            reel_at: 0.0,
            music_at: None,
            moment: None,
        };
        let portrait = |rotate| {
            let jpeg = slot_picture(&slot(rotate), &Picture::Original(source.clone())).unwrap();
            let img = image::load_from_memory(&jpeg).unwrap();
            img.height() > img.width()
        };
        assert!(!portrait(0));
        assert!(portrait(90));
        assert!(!portrait(180));
        assert!(portrait(270));
    }

    #[test]
    fn the_version_is_the_files_sha256() {
        assert_eq!(
            version(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
