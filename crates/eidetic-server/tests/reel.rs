//! The reel page over a real SQLite library, with the project hooks
//! replaced by a double that parses a tiny fixture file and records what
//! the page asked for. The real hooks (reel edit's swap, save and render)
//! are tested in eidetic-cli, which owns them.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use eidetic_core::screen::{Flag, Screen, Verdict};
use eidetic_core::{AssetId, Config, Paths};
use eidetic_db::{AssetsRepo, FacesRepo, NewAsset};
use eidetic_server::{
    ReelDeps, ReelError, ReelHooks, ReelView, RenderDone, SlotView, SwapDone, SwapRequest,
};
use http_body_util::BodyExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

const MODEL: &str = "test-model@1";

/// What the page asked the hooks for.
#[derive(Default)]
struct Calls {
    swaps: Mutex<Vec<SwapRequest>>,
    renders: Mutex<usize>,
    /// What the swap double answers next (Ok by default).
    reply: Mutex<Option<Result<SwapDone, ReelError>>>,
    /// When true, the swap double changes the project file as a save does.
    writes: Mutex<bool>,
    /// What the render double does next: fail with this text, or panic for
    /// "panic" (it renders by default).
    render_outcome: Mutex<Option<&'static str>>,
}

struct Fixture {
    router: axum::Router,
    calls: Arc<Calls>,
    project: PathBuf,
    /// Released by the test to let the render double finish.
    release: Arc<tokio::sync::Notify>,
    tmp: tempfile::TempDir,
    ids: Vec<AssetId>,
}

/// A slot of the fixture project, as the double's view reads it back.
fn slot_json(
    asset: AssetId,
    filename: Option<&str>,
    video: bool,
    start: f64,
    secs: f64,
    pinned: bool,
) -> serde_json::Value {
    serde_json::json!({
        "asset": asset.to_string(),
        "filename": filename,
        "video": video,
        "start": start,
        "duration": secs,
        "pinned": pinned,
    })
}

/// The double's view: the fixture's slots, in order.
fn parse_view(bytes: &[u8]) -> Result<ReelView, String> {
    let v: serde_json::Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    let mut at = 0.0;
    let slots = v["slots"]
        .as_array()
        .ok_or("no slots")?
        .iter()
        .map(|s| {
            let asset = AssetId::from(uuid::Uuid::parse_str(s["asset"].as_str().unwrap()).unwrap());
            let duration = s["duration"].as_f64().unwrap();
            let video = s["video"].as_bool().unwrap();
            let start = s["start"].as_f64().unwrap();
            let slot = SlotView {
                asset,
                filename: s["filename"].as_str().map(str::to_string),
                video,
                start,
                duration,
                rotate: 0,
                pinned: s["pinned"].as_bool().unwrap(),
                effect: s["effect"].as_str().map(str::to_string),
                reel_at: at,
                music_at: Some(30.0 + at),
                moment: video.then_some(start + duration / 2.0),
            };
            at += duration;
            slot
        })
        .collect();
    Ok(ReelView {
        prompt: v["prompt"].as_str().unwrap_or("").to_string(),
        scope: "in Goa".into(),
        filters: eidetic_db::SearchFilters {
            place: Some("Goa".into()),
            ..Default::default()
        },
        audio: Some("song.mp3".into()),
        slots,
    })
}

fn double(
    calls: Arc<Calls>,
    release: Arc<tokio::sync::Notify>,
    project: PathBuf,
    out: PathBuf,
) -> ReelHooks {
    let swap_calls = Arc::clone(&calls);
    ReelHooks {
        view: Arc::new(parse_view),
        swap: Arc::new(move |mut bytes, req| {
            let (calls, project) = (Arc::clone(&swap_calls), project.clone());
            Box::pin(async move {
                calls.swaps.lock().unwrap().push(req.clone());
                if *calls.writes.lock().unwrap() {
                    bytes.extend_from_slice(b"\n");
                    std::fs::write(&project, &bytes).unwrap();
                }
                calls.reply.lock().unwrap().take().unwrap_or_else(|| {
                    Ok(SwapDone {
                        notes: vec!["a note".into()],
                        line: format!("slot {}: the new clip", req.slot),
                        saved: bytes,
                    })
                })
            })
        }),
        render: Arc::new(move |_bytes| {
            let (calls, release, out) = (Arc::clone(&calls), Arc::clone(&release), out.clone());
            Box::pin(async move {
                let outcome = calls.render_outcome.lock().unwrap().take();
                match outcome {
                    Some("panic") => panic!("the render double was told to panic"),
                    Some(why) => return Err(why.to_string()),
                    None => {}
                }
                *calls.renders.lock().unwrap() += 1;
                release.notified().await;
                std::fs::write(&out, b"not really an mp4, but bytes to serve").unwrap();
                Ok(RenderDone {
                    path: out,
                    notes: vec!["rendered by the double".into()],
                })
            })
        }),
    }
}

fn asset(filename: &str, mime: &str, path: PathBuf, hash_byte: u8) -> NewAsset {
    NewAsset {
        hash: format!("{hash_byte:02x}").repeat(32),
        original_filename: filename.to_string(),
        storage_path: path,
        file_size: 1,
        mime_type: Some(mime.to_string()),
        date_taken: None,
        latitude: None,
        longitude: None,
        camera_make: None,
        camera_model: None,
        lens_make: None,
        lens_model: None,
        focal_length: None,
        focal_length_35mm: None,
        aperture: None,
        shutter: None,
        iso: None,
        orientation: None,
        altitude: None,
        gps_direction: None,
        exif_raw: None,
        country_code: None,
        country_name: None,
        admin1: None,
        place: None,
        place_distance_m: None,
        thumbnails_generated: false,
        duration_secs: None,
        video_codec: None,
        pixel_width: None,
        pixel_height: None,
    }
}

async fn insert(repo: &AssetsRepo, a: NewAsset) -> AssetId {
    match repo.insert_asset(a).await.expect("insert") {
        eidetic_db::InsertOutcome::Inserted(id) | eidetic_db::InsertOutcome::Existing(id) => id,
    }
}

fn tiny_jpeg() -> Vec<u8> {
    let img = image::RgbImage::from_fn(64, 48, |x, y| image::Rgb([x as u8 * 4, y as u8 * 5, 90]));
    let mut bytes = Vec::new();
    image::codecs::jpeg::JpegEncoder::new(&mut std::io::Cursor::new(&mut bytes))
        .encode_image(&img)
        .expect("encode");
    bytes
}

/// A library of four assets taken in Goa (two videos, two photos with
/// thumbnails) and a fifth photo from elsewhere, each embedded under
/// [`MODEL`], and a project scoped to Goa of four slots, one per Goa asset:
/// a video from 2.5 s, a pinned photo, a photo saved without its filename,
/// and the 10 s video IMG_2201.MOV from 1.0 s for 5 s.
async fn fixture() -> Fixture {
    let tmp = tempfile::tempdir().expect("tmpdir");
    let config = Config {
        database_path: tmp.path().join("eidetic.db"),
        paths: Paths {
            library_dir: tmp.path().join("library"),
            models_cache: tmp.path().join("models"),
            cache_dir: tmp.path().join("cache"),
        },
    };
    let pool = eidetic_db::connect(&config).await.expect("connect");
    let repo = AssetsRepo::new(pool.clone());
    let lib = config.paths.library_dir.clone();

    let video = |name: &str, hash: u8, secs: f64| NewAsset {
        duration_secs: Some(secs),
        video_codec: Some("h264".into()),
        place: Some("Goa".into()),
        ..asset(name, "video/mp4", lib.join(name), hash)
    };
    let photo = |name: &str, hash: u8| NewAsset {
        thumbnails_generated: true,
        place: Some("Goa".into()),
        ..asset(name, "image/jpeg", lib.join(name), hash)
    };
    let ids = vec![
        insert(&repo, video("BEACH.MOV", 0x11, 20.0)).await,
        insert(&repo, photo("pier.jpg", 0x22)).await,
        insert(&repo, photo("sunset.jpg", 0x33)).await,
        insert(&repo, video("IMG_2201.MOV", 0x44, 10.0)).await,
        insert(
            &repo,
            NewAsset {
                place: Some("Mumbai".into()),
                ..photo("away.jpg", 0x55)
            },
        )
        .await,
    ];
    // Medium thumbnails for the photos.
    for byte in [0x22u8, 0x33] {
        let hash = format!("{byte:02x}").repeat(32);
        let p = lib
            .join(".thumbs/m")
            .join(&hash[..2])
            .join(&hash[2..4])
            .join(format!("{hash}.jpg"));
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, tiny_jpeg()).unwrap();
    }
    // Embeddings: the beach video's frame near its slot's moment, the pier
    // close to it, IMG_2201.MOV closest near its end, the sunset far, and
    // the photo from outside the scope closest of all.
    let frame = |ts_secs: f64, v: Vec<f32>| eidetic_db::NewFrame {
        ts_secs,
        vector: v,
        motion: None,
        sideways: None,
    };
    repo.store_frame_embeddings(ids[0], &[frame(4.5, vec![1.0, 0.0])], MODEL)
        .await
        .unwrap();
    repo.store_embedding(ids[1], &[0.9, 0.436], MODEL)
        .await
        .unwrap();
    repo.store_embedding(ids[2], &[-1.0, 0.0], MODEL)
        .await
        .unwrap();
    repo.store_frame_embeddings(
        ids[3],
        &[frame(4.5, vec![0.8, 0.6]), frame(9.5, vec![0.85, 0.527])],
        MODEL,
    )
    .await
    .unwrap();
    repo.store_embedding(ids[4], &[0.99, 0.141], MODEL)
        .await
        .unwrap();

    let project = tmp.path().join("trip.eidetic.json");
    let json = serde_json::json!({
        "prompt": "a beach day",
        "slots": [
            slot_json(ids[0], Some("BEACH.MOV"), true, 2.5, 4.0, false),
            slot_json(ids[1], Some("pier.jpg"), false, 0.0, 3.0, true),
            slot_json(ids[2], None, false, 0.0, 2.0, false),
            slot_json(ids[3], Some("IMG_2201.MOV"), true, 1.0, 5.0, false),
        ],
    });
    std::fs::write(&project, serde_json::to_vec_pretty(&json).unwrap()).unwrap();

    let calls = Arc::new(Calls::default());
    let release = Arc::new(tokio::sync::Notify::new());
    let hooks = double(
        Arc::clone(&calls),
        Arc::clone(&release),
        project.clone(),
        tmp.path().join("trip.preview.mp4"),
    );
    let router = eidetic_server::test_router_with_reel(
        AssetsRepo::new(pool.clone()),
        FacesRepo::new(pool),
        lib,
        MODEL,
        ReelDeps {
            project: project.clone(),
            hooks,
        },
    );
    Fixture {
        router,
        calls,
        project,
        release,
        tmp,
        ids,
    }
}

async fn get(router: &axum::Router, uri: &str) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    send(router, Request::get(uri).body(Body::empty()).unwrap()).await
}

async fn send(
    router: &axum::Router,
    req: Request<Body>,
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let res = router.clone().oneshot(req).await.unwrap();
    let (parts, body) = res.into_parts();
    let bytes = body.collect().await.unwrap().to_bytes().to_vec();
    (parts.status, parts.headers, bytes)
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// A POST as the reel page's own script sends it from http://127.0.0.1:8080.
fn post(uri: &str, form: &str) -> Request<Body> {
    post_from(
        uri,
        form,
        Some("127.0.0.1:8080"),
        Some("http://127.0.0.1:8080"),
    )
}

fn post_from(uri: &str, form: &str, host: Option<&str>, origin: Option<&str>) -> Request<Body> {
    let mut req =
        Request::post(uri).header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    if let Some(h) = host {
        req = req.header(header::HOST, h);
    }
    if let Some(o) = origin {
        req = req.header(header::ORIGIN, o);
    }
    req.body(Body::from(form.to_string())).unwrap()
}

fn version_of(path: &Path) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(std::fs::read(path).unwrap())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The version token embedded in a page.
fn page_version(html: &str) -> String {
    let at = html
        .find("data-version=\"")
        .expect("the page carries its version")
        + 14;
    html[at..at + 64].to_string()
}

#[tokio::test]
async fn the_reel_page_lists_every_slot_in_order() {
    let f = fixture().await;
    let (status, headers, body) = get(&f.router, "/reel").await;
    assert_eq!(status, StatusCode::OK);
    let html = text(&body);
    // In order, each with its name, in-point (videos) and length; slot 3,
    // saved without its filename, named from the library.
    let order: Vec<usize> = [
        "1. BEACH.MOV",
        "2. pier.jpg",
        "3. sunset.jpg",
        "4. IMG_2201.MOV",
    ]
    .iter()
    .map(|s| {
        html.find(s)
            .unwrap_or_else(|| panic!("{s} missing: {html}"))
    })
    .collect();
    assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}");
    assert!(html.contains("video from 0:02.5 · 4.0 s"), "{html}");
    assert!(html.contains("photo · 3.0 s"), "{html}");
    assert!(html.contains("video from 0:01.0 · 5.0 s"), "{html}");
    assert_eq!(
        html.matches("🔒 locked").count(),
        1,
        "only slot 2 is pinned"
    );
    // Where each starts, in the reel and in the track.
    assert!(
        html.contains("starts at 0:09.0 in the reel, 0:39.0 in the track"),
        "{html}"
    );
    // Each slot links to its page and shows its frame.
    for n in 1..=4 {
        assert!(html.contains(&format!("href=\"/reel/slots/{n}\"")), "{n}");
    }
    assert!(
        html.contains(&format!(
            "/reel/slots/1/frame?a={}&amp;t=2.500&amp;r=0",
            f.ids[0]
        )),
        "{html}"
    );
    assert_eq!(page_version(&html), version_of(&f.project));
    // Only this server's script runs, from its own route.
    let csp = headers[header::CONTENT_SECURITY_POLICY].to_str().unwrap();
    assert!(csp.contains("default-src 'self'"), "{csp}");
    assert!(html.contains("<script src=\"/reel/picker.js\""), "{html}");
    // The preview player stays hidden until a render finishes: no page rule
    // that sets display may override the hidden attribute.
    assert!(html.contains("video id=\"preview\""), "{html}");
    assert!(
        html.contains("[hidden] { display: none !important; }"),
        "{html}"
    );
    let (status, headers, js) = get(&f.router, "/reel/picker.js").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        headers[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/javascript")
    );
    assert!(text(&js).contains("x-project-version"));
}

#[tokio::test]
async fn a_swap_reaches_the_hook_only_from_the_page_itself() {
    let f = fixture().await;
    let before = std::fs::read(&f.project).unwrap();
    let form = format!(
        "version={}&asset={}&start=2.5",
        version_of(&f.project),
        f.ids[3]
    );
    let uri = "/reel/slots/4/swap";
    for (host, origin) in [
        (Some("127.0.0.1:8080"), None),
        (Some("127.0.0.1:8080"), Some("http://evil.example")),
        (Some("127.0.0.1:8080"), Some("null")),
        (Some("attacker.example"), Some("http://attacker.example")),
        (Some("127.0.0.1:8080"), Some("http://127.0.0.1:3000")),
        (Some("127.0.0.1:8080"), Some("https://127.0.0.1:8080")),
        (None, Some("http://127.0.0.1:8080")),
    ] {
        let (status, _, body) = send(&f.router, post_from(uri, &form, host, origin)).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "{host:?} {origin:?}: {}",
            text(&body)
        );
        assert!(
            text(&body).contains("nothing was changed"),
            "{}",
            text(&body)
        );
    }
    // The preview is guarded the same way.
    let (status, _, _) = send(
        &f.router,
        post_from(
            "/reel/preview",
            "",
            Some("localhost:8080"),
            Some("http://evil.example"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(f.calls.swaps.lock().unwrap().is_empty(), "no hook ran");
    assert_eq!(*f.calls.renders.lock().unwrap(), 0, "no render ran");
    assert_eq!(std::fs::read(&f.project).unwrap(), before);

    // From the page: the swap the owner asked for, and its notes back.
    for (host, origin) in [
        ("127.0.0.1:8080", "http://127.0.0.1:8080"),
        ("localhost:9000", "http://localhost:9000"),
        ("[::1]:8080", "http://[::1]:8080"),
    ] {
        let (status, headers, body) =
            send(&f.router, post_from(uri, &form, Some(host), Some(origin))).await;
        assert_eq!(status, StatusCode::OK, "{host}: {}", text(&body));
        assert_eq!(text(&body), "Saved. slot 4: the new clip\na note");
        assert_eq!(
            headers["x-project-version"].to_str().unwrap(),
            version_of(&f.project)
        );
    }
    let swaps = f.calls.swaps.lock().unwrap().clone();
    assert_eq!(swaps.len(), 3);
    assert_eq!(
        swaps[0],
        SwapRequest {
            slot: 4,
            asset: Some(f.ids[3]),
            start: Some(2.5)
        }
    );

    // No asset is a slip: the slot's own clip from a new in-point.
    let form = format!("version={}&asset=&start=1.25", version_of(&f.project));
    let (status, _, _) = send(&f.router, post("/reel/slots/1/swap", &form)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        f.calls.swaps.lock().unwrap().last(),
        Some(&SwapRequest {
            slot: 1,
            asset: None,
            start: Some(1.25)
        })
    );
}

#[tokio::test]
async fn a_project_changed_on_disk_since_the_page_loaded_is_not_overwritten() {
    let f = fixture().await;
    let (_, _, page) = get(&f.router, &format!("/reel/slots/4/pick/{}?t=2.5", f.ids[3])).await;
    let seen = page_version(&text(&page));
    // Someone else edits the project meanwhile.
    let mut changed = std::fs::read(&f.project).unwrap();
    changed.extend_from_slice(b"\n");
    std::fs::write(&f.project, &changed).unwrap();

    let form = format!("version={seen}&asset={}&start=2.5", f.ids[3]);
    let (status, _, body) = send(&f.router, post("/reel/slots/4/swap", &form)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        text(&body),
        "The project file changed on disk since this page loaded; nothing was saved. Reload \
         the page."
    );
    assert!(
        f.calls.swaps.lock().unwrap().is_empty(),
        "the hook never ran"
    );
    assert_eq!(std::fs::read(&f.project).unwrap(), changed);

    // A stale answer from the hook itself is passed on as it is.
    *f.calls.reply.lock().unwrap() = Some(Err(ReelError::Stale("changed while saving".into())));
    let form = format!("version={}&start=2", version_of(&f.project));
    let (status, _, body) = send(&f.router, post("/reel/slots/1/swap", &form)).await;
    assert_eq!(
        (status, text(&body).as_str()),
        (StatusCode::CONFLICT, "changed while saving")
    );
}

#[tokio::test]
async fn refusals_come_back_verbatim_and_bad_fields_reach_no_hook() {
    let f = fixture().await;
    let before = std::fs::read(&f.project).unwrap();
    let refusal = "slot 2 is pinned; unpin it first if you really want to swap it";
    *f.calls.reply.lock().unwrap() = Some(Err(ReelError::Refused(refusal.into())));
    let v = version_of(&f.project);
    let form = format!("version={v}&asset={}", f.ids[2]);
    let (status, headers, body) = send(&f.router, post("/reel/slots/2/swap", &form)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(text(&body), refusal);
    assert_eq!(headers[header::CONTENT_TYPE], "text/plain; charset=utf-8");
    assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert_eq!(f.calls.swaps.lock().unwrap().len(), 1);

    // Fields that are not an asset id or seconds, and a missing version,
    // are refused before any hook runs. A path is never one of them.
    for form in [
        format!("version={v}&asset=%2Fetc%2Fpasswd&start=1"),
        format!("version={v}&asset=../../trip.eidetic.json"),
        format!("version={v}&start=abc"),
        format!("version={v}&start=inf"),
        format!("asset={}&start=1", f.ids[3]),
    ] {
        let (status, _, body) = send(&f.router, post("/reel/slots/4/swap", &form)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{form}: {}", text(&body));
    }
    assert_eq!(
        f.calls.swaps.lock().unwrap().len(),
        1,
        "no further hook call"
    );
    assert_eq!(std::fs::read(&f.project).unwrap(), before);
}

#[tokio::test]
async fn one_preview_renders_at_a_time_and_its_output_is_served() {
    let f = fixture().await;
    let status_of = |router: axum::Router| async move {
        let (_, _, body) = get(&router, "/reel/preview/status").await;
        serde_json::from_slice::<serde_json::Value>(&body).unwrap()
    };
    assert_eq!(status_of(f.router.clone()).await["state"], "idle");
    let (status, _, _) = get(&f.router, "/reel/preview.mp4").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "nothing rendered yet");

    let (status, _, _) = send(&f.router, post("/reel/preview", "")).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let (status, _, body) = send(&f.router, post("/reel/preview", "")).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        text(&body).starts_with("A preview is already rendering"),
        "{}",
        text(&body)
    );
    assert_eq!(status_of(f.router.clone()).await["state"], "rendering");
    // Wait for the double to start, then let it finish.
    for _ in 0..100 {
        if *f.calls.renders.lock().unwrap() == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(*f.calls.renders.lock().unwrap(), 1, "one render ran");
    f.release.notify_one();
    let mut done = serde_json::Value::Null;
    for _ in 0..200 {
        done = status_of(f.router.clone()).await;
        if done["state"] == "done" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(done["state"], "done", "{done}");
    assert_eq!(done["notes"][0], "rendered by the double");
    let url = done["url"].as_str().unwrap();
    assert!(url.starts_with("/reel/preview.mp4?v="), "{url}");

    let written = std::fs::read(f.tmp.path().join("trip.preview.mp4")).unwrap();
    let (status, headers, body) = get(&f.router, url).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "video/mp4");
    assert_eq!(body, written);
    let (status, _, body) = send(
        &f.router,
        Request::get("/reel/preview.mp4")
            .header(header::RANGE, "bytes=0-3")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body, &written[..4]);

    // Done, so another render may start.
    let (status, _, _) = send(&f.router, post("/reel/preview", "")).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    f.release.notify_one();
}

/// A render that fails, or panics, ends as a failure the page shows with
/// why, and another render may start after it.
#[tokio::test]
async fn a_failed_preview_says_why_and_another_may_start() {
    let f = fixture().await;
    for (outcome, want) in [("boom", "boom"), ("panic", "stopped unexpectedly")] {
        *f.calls.render_outcome.lock().unwrap() = Some(outcome);
        let (status, _, body) = send(&f.router, post("/reel/preview", "")).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{outcome}: {}", text(&body));
        let mut state = serde_json::Value::Null;
        for _ in 0..200 {
            let (_, _, body) = get(&f.router, "/reel/preview/status").await;
            state = serde_json::from_slice(&body).unwrap();
            if state["state"] != "rendering" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(state["state"], "failed", "{outcome}: {state}");
        let error = state["error"].as_str().unwrap();
        assert!(error.contains(want), "{outcome}: {error}");
    }
    let (status, _, _) = send(&f.router, post("/reel/preview", "")).await;
    assert_eq!(status, StatusCode::ACCEPTED, "a render after a panic");
    f.release.notify_one();
}

/// Saves run one at a time: of two saves sent at once against the same
/// version, the second finds the file the first wrote and saves nothing.
#[tokio::test]
async fn two_saves_against_one_version_save_once() {
    let f = fixture().await;
    *f.calls.writes.lock().unwrap() = true;
    let form = format!("version={}&start=2", version_of(&f.project));
    let both = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(
            send(&f.router, post("/reel/slots/1/swap", &form)),
            send(&f.router, post("/reel/slots/1/swap", &form)),
        )
    })
    .await
    .expect("both saves answered");
    let mut statuses = [both.0.0, both.1.0];
    statuses.sort();
    assert_eq!(statuses, [StatusCode::OK, StatusCode::CONFLICT]);
    let stale = if both.0.0 == StatusCode::CONFLICT {
        &both.0.2
    } else {
        &both.1.2
    };
    assert!(text(stale).contains("nothing was saved"), "{}", text(stale));
    assert_eq!(f.calls.swaps.lock().unwrap().len(), 1, "one save ran");
}

#[tokio::test]
async fn a_slot_page_offers_similar_shots_and_a_pinned_one_is_locked() {
    let f = fixture().await;
    let (status, _, body) = get(&f.router, "/reel/slots/1").await;
    assert_eq!(status, StatusCode::OK);
    let html = text(&body);
    assert!(html.contains("Shots like this one"), "{html}");
    // Nearest first, the slot's own clip left out, each labelled and
    // marked where it already sits.
    let pier = html
        .find(&format!("/reel/slots/1/pick/{}\"", f.ids[1]))
        .expect("the pier photo");
    // Matched at 9.5 s of 10 s: the slot's 4 s are centred there, then
    // pulled back inside the clip.
    let clip = html
        .find(&format!("/reel/slots/1/pick/{}?t=6\"", f.ids[3]))
        .unwrap_or_else(|| panic!("the other video, from 6 s: {html}"));
    assert!(pier < clip, "most similar first");
    // Only shots within the project's scope are offered, however close.
    assert!(
        html.contains("Within the project's scope: in Goa"),
        "{html}"
    );
    assert!(
        !html.contains(&format!("/pick/{}", f.ids[4])),
        "not the shot from outside the scope: {html}"
    );
    assert!(
        !html.contains(&format!(
            "class=\"tile\" href=\"/reel/slots/1/pick/{}",
            f.ids[0]
        )),
        "not its own clip: {html}"
    );
    assert!(html.contains("video 10.0 s"), "{html}");
    assert!(html.contains(">photo<"), "{html}");
    assert!(html.contains("in slot 2"), "{html}");
    // A slip of the slot's own clip is offered.
    assert!(
        html.contains(&format!("/reel/slots/1/pick/{}?t=2.5", f.ids[0])),
        "{html}"
    );

    let (status, _, body) = get(&f.router, "/reel/slots/2").await;
    assert_eq!(status, StatusCode::OK);
    let html = text(&body);
    assert!(html.contains("🔒 locked"), "{html}");
    assert!(
        !html.contains("name=\"q\""),
        "no search on a pinned slot: {html}"
    );
    assert!(!html.contains("/pick/"), "nothing to pick: {html}");

    let (status, _, _) = get(&f.router, "/reel/slots/9").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// Store the local screen's verdict on `id`, as `eidetic screen` does.
async fn screened(f: &Fixture, id: AssetId, score: u8, flags: &[Flag], reason: &str) {
    let verdict = Verdict {
        screen: Screen {
            score,
            flags: flags.to_vec(),
        },
        reason: reason.into(),
    };
    repo_of(f)
        .await
        .screens()
        .store(id, &verdict, "gemma4:12b", "sha256:test")
        .await
        .unwrap();
}

/// The slot page never offers a shot the local screen flagged private,
/// however close, and lists a junk-flagged one after every other, its mark
/// on the tile and its reason on hover. Opened directly, a flagged shot's
/// pick page says so and still offers the save.
#[tokio::test]
async fn a_slot_page_hides_private_shots_and_lists_junk_last() {
    let f = fixture().await;
    let ward = insert(
        &repo_of(&f).await,
        NewAsset {
            thumbnails_generated: true,
            place: Some("Goa".into()),
            ..asset(
                "ward.jpg",
                "image/jpeg",
                f.tmp.path().join("library/ward.jpg"),
                0x77,
            )
        },
    )
    .await;
    repo_of(&f)
        .await
        .store_embedding(ward, &[1.0, 0.0], MODEL)
        .await
        .unwrap();
    let ward_pick = format!("/reel/slots/1/pick/{ward}");
    let (_, _, body) = get(&f.router, "/reel/slots/1").await;
    assert!(
        text(&body).contains(&ward_pick),
        "unscreened, it is offered"
    );

    screened(&f, ward, 9, &[Flag::Medical], "a hospital bed").await;
    screened(&f, f.ids[1], 7, &[Flag::Receipt], "a receipt on the pier").await;
    screened(&f, f.ids[2], 8, &[], "a calm sunset").await;
    let (status, _, body) = get(&f.router, "/reel/slots/1").await;
    assert_eq!(status, StatusCode::OK);
    let html = text(&body);
    assert!(!html.contains(&ward_pick), "the private shot: {html}");
    assert!(!html.contains("a hospital bed"), "{html}");
    let at = |id: AssetId| {
        html.find(&format!("/reel/slots/1/pick/{id}"))
            .unwrap_or_else(|| panic!("{id} is offered: {html}"))
    };
    let (pier, sunset, clip) = (at(f.ids[1]), at(f.ids[2]), at(f.ids[3]));
    assert!(
        clip < pier && sunset < pier,
        "the junk shot comes last: {html}"
    );
    assert!(
        html.contains("title=\"pier.jpg: junk: receipt: a receipt on the pier\""),
        "{html}"
    );
    assert!(
        html.contains("<span class=\"flag\">junk: receipt</span>"),
        "{html}"
    );
    assert!(
        !html.contains("a calm sunset"),
        "a clean verdict is not marked"
    );

    let (status, _, body) = get(&f.router, &ward_pick).await;
    assert_eq!(status, StatusCode::OK);
    let html = text(&body);
    assert!(html.contains("The screen flagged this shot"), "{html}");
    assert!(html.contains("Save this photo"), "{html}");

    // Marks the owner cleared read as no verdict: the private shot is
    // offered again and the junk one is no longer marked.
    let missing = repo_of(&f)
        .await
        .screens()
        .set_cleared(&[ward, f.ids[1]], true)
        .await
        .unwrap();
    assert!(missing.is_empty());
    let (status, _, body) = get(&f.router, "/reel/slots/1").await;
    assert_eq!(status, StatusCode::OK);
    let html = text(&body);
    assert!(html.contains(&ward_pick), "{html}");
    assert!(!html.contains("<span class=\"flag\">"), "{html}");
    assert!(!html.contains("a receipt on the pier"), "{html}");
    let (status, _, body) = get(&f.router, &ward_pick).await;
    assert_eq!(status, StatusCode::OK);
    let html = text(&body);
    assert!(html.contains("Save this photo"), "{html}");
    assert!(!html.contains("The screen flagged this shot"), "{html}");
    assert!(!html.contains("a hospital bed"), "{html}");
}

/// A shot whose original is offline (ADR-0016) is never offered: a swap
/// would refuse it. Mounted, it is.
#[tokio::test]
async fn a_slot_page_never_offers_an_offline_shot() {
    let f = fixture().await;
    let ghat = NewAsset {
        place: Some("Goa".into()),
        ..asset("ghat.jpg", "image/jpeg", PathBuf::new(), 0x66)
    };
    let (dir, ghat) = referenced(&f, "photos", "ghat.jpg", b"ghat bytes", ghat).await;
    repo_of(&f)
        .await
        .store_embedding(ghat, &[1.0, 0.0], MODEL)
        .await
        .unwrap();
    let pick = format!("/reel/slots/1/pick/{ghat}");

    let (_, _, body) = get(&f.router, "/reel/slots/1").await;
    assert!(text(&body).contains(&pick), "mounted, it is offered");

    std::fs::rename(&dir, dir.with_extension("away")).unwrap();
    let (status, _, body) = get(&f.router, "/reel/slots/1").await;
    assert_eq!(status, StatusCode::OK);
    let html = text(&body);
    assert!(!html.contains(&pick), "not the offline shot: {html}");
    assert!(
        html.contains(&format!("/reel/slots/1/pick/{}\"", f.ids[1])),
        "the others still are: {html}"
    );
}

#[tokio::test]
async fn the_pick_page_shows_the_window_and_refuses_one_past_the_end() {
    let f = fixture().await;
    // Another clip: its player, the slot's length as a window from the
    // in-point, and a save that names the clip.
    let (status, _, body) = get(&f.router, &format!("/reel/slots/1/pick/{}?t=3", f.ids[3])).await;
    assert_eq!(status, StatusCode::OK);
    let html = text(&body);
    assert!(
        html.contains(&format!("src=\"/assets/{}/raw#t=3\"", f.ids[3])),
        "{html}"
    );
    assert!(
        html.contains(&format!("data-asset=\"{}\"", f.ids[3])),
        "{html}"
    );
    assert!(html.contains("data-length=\"4\""), "{html}");
    assert!(html.contains("data-duration=\"10\""), "{html}");
    assert!(
        html.contains("window 0:03.0 – 0:07.0 (slot length 4.0 s; clip 10.0 s)"),
        "{html}"
    );
    assert!(
        html.contains("id=\"save\">"),
        "the save starts enabled: {html}"
    );

    // 7 + 4 runs past 10 s: the save starts disabled, with why.
    let (_, _, body) = get(&f.router, &format!("/reel/slots/1/pick/{}?t=7", f.ids[3])).await;
    let html = text(&body);
    assert!(html.contains("id=\"save\" disabled"), "{html}");
    assert!(html.contains("runs past the end of the clip"), "{html}");

    // The slot's own clip: no asset, so the save is a slip.
    let (_, _, body) = get(&f.router, &format!("/reel/slots/1/pick/{}", f.ids[0])).await;
    let html = text(&body);
    assert!(html.contains("data-asset=\"\""), "{html}");
    assert!(
        html.contains("value=\"2.5\""),
        "starts at the slot's in-point: {html}"
    );
    assert!(html.contains("Save the new in-point"), "{html}");

    // A photo takes no in-point.
    let (_, _, body) = get(&f.router, &format!("/reel/slots/4/pick/{}", f.ids[2])).await;
    let html = text(&body);
    assert!(html.contains("Save this photo"), "{html}");
    assert!(!html.contains("id=\"start\""), "{html}");

    // A pinned slot is locked here too.
    let (_, _, body) = get(&f.router, &format!("/reel/slots/2/pick/{}", f.ids[2])).await;
    let html = text(&body);
    assert!(html.contains("🔒 locked"), "{html}");
    assert!(!html.contains("id=\"pick\""), "{html}");
}

#[tokio::test]
async fn slot_frames_are_served_only_for_what_the_slot_shows() {
    let f = fixture().await;
    let ok = format!("/reel/slots/3/frame?a={}&t=0.000&r=0", f.ids[2]);
    let (status, headers, body) = get(&f.router, &ok).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "image/jpeg");
    assert!(
        headers[header::CACHE_CONTROL]
            .to_str()
            .unwrap()
            .starts_with("private")
    );
    assert!(image::load_from_memory(&body).is_ok());
    for stale in [
        format!("/reel/slots/3/frame?a={}&t=0.000&r=0", f.ids[1]),
        format!("/reel/slots/3/frame?a={}&t=1.000&r=0", f.ids[2]),
        "/reel/slots/3/frame".to_string(),
        format!("/reel/slots/7/frame?a={}&t=0.000&r=0", f.ids[2]),
    ] {
        let (status, _, _) = get(&f.router, &stale).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{stale}");
    }
}

/// A second handle on the fixture's database, for what the tests add.
async fn repo_of(f: &Fixture) -> AssetsRepo {
    let config = Config {
        database_path: f.tmp.path().join("eidetic.db"),
        paths: Paths {
            library_dir: f.tmp.path().join("library"),
            models_cache: f.tmp.path().join("models"),
            cache_dir: f.tmp.path().join("cache"),
        },
    };
    AssetsRepo::new(eidetic_db::connect(&config).await.expect("connect"))
}

/// A registered library root at `<tmp>/<name>` holding `bytes` at `rel`,
/// recorded as one referenced asset (ADR-0016): the root and the asset.
async fn referenced(
    f: &Fixture,
    name: &str,
    rel: &str,
    bytes: &[u8],
    a: NewAsset,
) -> (PathBuf, AssetId) {
    let repo = repo_of(f).await;
    let dir = f.tmp.path().join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(rel), bytes).unwrap();
    let dir = std::fs::canonicalize(dir).unwrap();
    let (root, _) = repo
        .roots()
        .upsert_root(&dir, eidetic_db::ExcludeChange::Keep)
        .await
        .unwrap();
    let (size, mtime_ns) = eidetic_core::roots::stamp(&std::fs::metadata(dir.join(rel)).unwrap());
    let location = eidetic_db::NewLocation {
        root: root.id,
        rel: rel.into(),
        size,
        mtime_ns,
    };
    let a = NewAsset {
        storage_path: dir.join(rel),
        file_size: size,
        ..a
    };
    match repo.insert_referenced(a, &location).await.unwrap() {
        eidetic_db::InsertOutcome::Inserted(id) | eidetic_db::InsertOutcome::Existing(id) => {
            (dir, id)
        }
    }
}

/// Make the fixture's project a reel of one slot showing `asset`.
fn one_slot(f: &Fixture, asset: AssetId, video: bool) {
    let json = serde_json::json!({
        "prompt": "one shot",
        "slots": [slot_json(asset, Some("shot"), video, 0.0, 1.0, false)],
    });
    std::fs::write(&f.project, serde_json::to_vec_pretty(&json).unwrap()).unwrap();
}

/// What the slot frame route and both pages answer for a one-slot reel
/// whose original is on `root`, with the root unplugged: the frame is 503
/// `offline: …` naming the root and the remedy, and neither page asks for
/// the frame but shows why instead.
async fn assert_offline_everywhere(f: &Fixture, root: &Path, frame: &str) {
    let (status, headers, body) = get(&f.router, frame).await;
    let why = text(&body);
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{why}");
    assert!(
        headers[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/plain"),
        "{headers:?}"
    );
    assert!(why.starts_with("offline:"), "{why}");
    assert!(why.contains(&root.display().to_string()), "{why}");
    assert!(why.contains("eidetic rescan"), "{why}");
    for page in ["/reel", "/reel/slots/1"] {
        let (status, _, body) = get(&f.router, page).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        let html = text(&body);
        assert!(html.contains("class=\"offline-notice\""), "{page}: {html}");
        assert!(
            html.contains(&root.display().to_string()) && html.contains("eidetic rescan"),
            "{page} says what the frame says: {html}"
        );
        assert!(
            !html.contains("<img src=\"/reel/slots/1/frame"),
            "{page} asks for no frame: {html}"
        );
    }
}

/// A slot's video on an unplugged root (ADR-0016): the frame route answers
/// as `/raw` does (503, `offline: …`), never a 500, and the pages show that
/// message where the frame would be. With the root back, the frame is
/// served from the file the database names.
#[tokio::test]
async fn an_offline_slot_video_answers_offline_and_its_frame_returns_with_the_root() {
    let f = fixture().await;
    let clip = f.tmp.path().join("clip.mp4");
    let ffmpeg = eidetic_ingest::video::ffmpeg();
    let bytes = match ffmpeg {
        Some(ffmpeg) => {
            let out = std::process::Command::new(ffmpeg)
                .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
                .arg("testsrc=duration=1:size=160x120:rate=10")
                .args(["-pix_fmt", "yuv420p"])
                .arg(&clip)
                .output()
                .unwrap();
            assert!(out.status.success(), "{}", text(&out.stderr));
            std::fs::read(&clip).unwrap()
        }
        None => b"not really a video".to_vec(),
    };
    let a = NewAsset {
        duration_secs: Some(1.0),
        video_codec: Some("h264".into()),
        ..asset("clip.mp4", "video/mp4", PathBuf::new(), 0x77)
    };
    let (root, id) = referenced(&f, "videos", "clip.mp4", &bytes, a).await;
    one_slot(&f, id, true);
    let frame = format!("/reel/slots/1/frame?a={id}&t=0.000&r=0");

    let away = root.with_extension("away");
    std::fs::rename(&root, &away).unwrap();
    assert_offline_everywhere(&f, &root, &frame).await;

    std::fs::rename(&away, &root).unwrap();
    let (_, _, body) = get(&f.router, "/reel/slots/1").await;
    assert!(
        text(&body).contains("<img src=\"/reel/slots/1/frame"),
        "{}",
        text(&body)
    );
    if ffmpeg.is_none() {
        eprintln!("skipping the frame grab with the root back: ffmpeg is not installed");
        return;
    }
    let (status, headers, body) = get(&f.router, &frame).await;
    assert_eq!(status, StatusCode::OK, "{}", text(&body));
    assert_eq!(headers[header::CONTENT_TYPE], "image/jpeg");
    assert!(image::load_from_memory(&body).is_ok());
}

/// A photo slot with no thumbnail reads its original, so it goes offline
/// and comes back with its root, as a video does (no ffmpeg needed).
#[tokio::test]
async fn an_offline_slot_photo_without_a_thumbnail_answers_offline_until_its_root_is_back() {
    let f = fixture().await;
    let a = asset("shot.jpg", "image/jpeg", PathBuf::new(), 0x78);
    let (root, id) = referenced(&f, "photos", "shot.jpg", &tiny_jpeg(), a).await;
    one_slot(&f, id, false);
    let frame = format!("/reel/slots/1/frame?a={id}&t=0.000&r=0");
    let (status, _, _) = get(&f.router, &frame).await;
    assert_eq!(status, StatusCode::OK);

    let away = root.with_extension("away");
    std::fs::rename(&root, &away).unwrap();
    assert_offline_everywhere(&f, &root, &frame).await;

    // Edited in place, no rescan yet: the file no longer holds the asset's
    // bytes, so it is not shown as that asset.
    std::fs::rename(&away, &root).unwrap();
    let mut edited = tiny_jpeg();
    edited.extend_from_slice(b"trailing bytes");
    std::fs::write(root.join("shot.jpg"), &edited).unwrap();
    let (status, _, body) = get(&f.router, &frame).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(text(&body).contains("changed"), "{}", text(&body));
    let (_, _, body) = get(&f.router, "/reel/slots/1").await;
    assert!(text(&body).contains("class=\"offline-notice\""));

    std::fs::write(root.join("shot.jpg"), tiny_jpeg()).unwrap();
    let (size, mtime_ns) =
        eidetic_core::roots::stamp(&std::fs::metadata(root.join("shot.jpg")).unwrap());
    let roots = repo_of(&f).await;
    let root_id = roots.roots().list_roots().await.unwrap()[0].id;
    roots
        .roots()
        .add_location(
            id,
            &eidetic_db::NewLocation {
                root: root_id,
                rel: "shot.jpg".into(),
                size,
                mtime_ns,
            },
        )
        .await
        .unwrap();
    let (status, headers, body) = get(&f.router, &frame).await;
    assert_eq!(status, StatusCode::OK, "{}", text(&body));
    assert_eq!(headers[header::CONTENT_TYPE], "image/jpeg");
    assert!(image::load_from_memory(&body).is_ok());
}

/// An offline photo that has a medium thumbnail keeps showing it: the
/// thumbnail lives in the library, and the pages add why the original
/// cannot be opened.
#[tokio::test]
async fn an_offline_slot_photo_with_a_thumbnail_still_shows_it() {
    let f = fixture().await;
    let a = NewAsset {
        thumbnails_generated: true,
        ..asset("shot.jpg", "image/jpeg", PathBuf::new(), 0x79)
    };
    let (root, id) = referenced(&f, "photos", "shot.jpg", &tiny_jpeg(), a).await;
    let hash = "79".repeat(32);
    let thumb = f
        .tmp
        .path()
        .join("library/.thumbs/m")
        .join(&hash[..2])
        .join(&hash[2..4])
        .join(format!("{hash}.jpg"));
    std::fs::create_dir_all(thumb.parent().unwrap()).unwrap();
    std::fs::write(&thumb, tiny_jpeg()).unwrap();
    one_slot(&f, id, false);
    std::fs::rename(&root, root.with_extension("away")).unwrap();

    let frame = format!("/reel/slots/1/frame?a={id}&t=0.000&r=0");
    let (status, _, body) = get(&f.router, &frame).await;
    assert_eq!(status, StatusCode::OK, "{}", text(&body));
    assert!(image::load_from_memory(&body).is_ok());
    for page in ["/reel", "/reel/slots/1"] {
        let (_, _, body) = get(&f.router, page).await;
        let html = text(&body);
        assert!(html.contains("class=\"offline-notice\""), "{page}: {html}");
        assert!(
            html.contains("<img src=\"/reel/slots/1/frame"),
            "{page}: {html}"
        );
    }
}

#[tokio::test]
async fn without_a_reel_there_is_no_reel_page() {
    let tmp = tempfile::tempdir().unwrap();
    let config = Config {
        database_path: tmp.path().join("eidetic.db"),
        paths: Paths {
            library_dir: tmp.path().join("library"),
            models_cache: tmp.path().join("models"),
            cache_dir: tmp.path().join("cache"),
        },
    };
    let pool = eidetic_db::connect(&config).await.unwrap();
    let router = eidetic_server::test_router(
        AssetsRepo::new(pool.clone()),
        FacesRepo::new(pool),
        config.paths.library_dir.clone(),
    );
    for uri in [
        "/reel",
        "/reel/picker.js",
        "/reel/slots/1",
        "/reel/preview/status",
    ] {
        let (status, _, _) = get(&router, uri).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
    }
    for uri in ["/reel/slots/1/swap", "/reel/preview"] {
        let (status, _, _) = send(&router, post(uri, "version=x&start=1")).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
    }
    let (status, _, _) = get(&router, "/").await;
    assert_eq!(status, StatusCode::OK);
}
