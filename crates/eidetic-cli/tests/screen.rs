//! `eidetic screen` through the real binary against a fake Ollama server on
//! 127.0.0.1: verdicts are stored with the model and its digest, a re-run
//! sends nothing already screened, replies are read from `content` or
//! `thinking`, a missing server or model is a clear error, and nothing is
//! sent anywhere but the loopback endpoint (no redirect, no proxy).
//!
//! Hermetic: every Eidetic path and HOME point into a per-test temp dir, and
//! no test opens a socket to anything but its own listeners on 127.0.0.1.
//! Video steps need ffmpeg and are skipped without it.

use eidetic_core::screen::{Flag, Verdict};
use eidetic_db::AssetsRepo;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const MODEL: &str = "gemma4:12b";
const DIGEST: &str = "sha256:5e1f0c2bd7a4c8a3e0d9b1f2a3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d5e6";
const REASON: &str = "a till receipt on a cafe table";

fn scratch() -> tempfile::TempDir {
    let root = std::fs::canonicalize(std::env::temp_dir()).expect("the temp dir resolves");
    tempfile::tempdir_in(root).expect("create a test home")
}

/// Every path the binary could touch points into `home`, and no proxy is
/// inherited from the test's own environment.
fn command(home: &Path, args: &[&str]) -> Command {
    let tmp = home.join("tmp");
    std::fs::create_dir_all(&tmp).expect("create the child's TMPDIR");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_eidetic"));
    cmd.args(args)
        .env("HOME", home)
        .env("TMPDIR", tmp)
        .env("EIDETIC_CACHE_DIR", home.join("eidetic-cache"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("EIDETIC_DATABASE_PATH", home.join("eidetic.db"))
        .env("EIDETIC_LIBRARY_DIR", home.join("library"))
        .env("EIDETIC_MODELS_CACHE", home.join("models"))
        .env("EIDETIC_MODEL", "base")
        .env("EIDETIC_LOG", "error");
    for var in [
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
        "NO_PROXY",
        "no_proxy",
    ] {
        cmd.env_remove(var);
    }
    cmd
}

fn eidetic(home: &Path, args: &[&str]) -> Output {
    command(home, args).output().expect("run eidetic")
}

fn text(out: &[u8]) -> String {
    String::from_utf8_lossy(out).into_owned()
}

fn both(out: &Output) -> String {
    format!("{}\n{}", text(&out.stdout), text(&out.stderr))
}

fn ok(home: &Path, args: &[&str]) -> String {
    let out = eidetic(home, args);
    assert!(
        out.status.success(),
        "eidetic {args:?} failed:\n{}",
        both(&out)
    );
    both(&out)
}

fn jpeg(path: &Path, seed: u8) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    image::RgbImage::from_fn(64, 48, |x, y| {
        image::Rgb([
            (x as u8).wrapping_mul(seed),
            (y as u8).wrapping_add(seed),
            seed,
        ])
    })
    .save_with_format(path, image::ImageFormat::Jpeg)
    .unwrap();
}

fn ffmpeg_present() -> bool {
    Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn clip(path: &Path) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let out = Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg("testsrc=duration=2:size=320x240:rate=10")
        .args(["-c:v", "libx264", "-pix_fmt", "yuv420p"])
        .arg(path)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
}

/// A library of `n` small photos, imported as copies.
fn photos(home: &Path, n: u8) {
    let dir = home.join("in");
    for i in 0..n {
        jpeg(&dir.join(format!("p{i}.jpg")), 3 + i * 17);
    }
    ok(home, &["import", dir.to_str().unwrap()]);
}

/// One request the fake received.
#[derive(Debug, Clone)]
struct Req {
    method: String,
    path: String,
    body: String,
}

impl Req {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).expect("the request body is JSON")
    }
}

/// What the fake does with one request.
enum Resp {
    Json(u16, Value),
    Redirect(String),
    /// Read the request, then answer nothing for this long.
    Hang(Duration),
    /// Read the request, then close the connection without a word.
    Close,
}

fn tags(digest: &str) -> Resp {
    Resp::Json(
        200,
        json!({"models": [
            {"name": "llava:7b", "model": "llava:7b", "digest": "sha256:0000"},
            {"name": MODEL, "model": MODEL, "digest": digest, "size": 8_000_000_000u64},
        ]}),
    )
}

fn verdict(content: &str, thinking: &str) -> Resp {
    Resp::Json(
        200,
        json!({
            "model": MODEL,
            "message": {"role": "assistant", "content": content, "thinking": thinking},
            "done": true,
        }),
    )
}

fn receipt() -> Resp {
    verdict(
        &json!({"score": 2, "flags": ["receipt"], "reason": REASON}).to_string(),
        "",
    )
}

type Handler = dyn Fn(&Req) -> Resp + Send + Sync;

/// A fake HTTP server on 127.0.0.1 that records every request.
struct Fake {
    addr: SocketAddr,
    log: Arc<Mutex<Vec<Req>>>,
}

impl Fake {
    fn start(handler: impl Fn(&Req) -> Resp + Send + Sync + 'static) -> Fake {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the fake");
        let addr = listener.local_addr().unwrap();
        let log = Arc::new(Mutex::new(Vec::new()));
        let handler: Arc<Handler> = Arc::new(handler);
        let seen = Arc::clone(&log);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let (handler, seen) = (Arc::clone(&handler), Arc::clone(&seen));
                std::thread::spawn(move || serve(stream, &*handler, &seen));
            }
        });
        Fake { addr, log }
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn requests(&self) -> Vec<Req> {
        self.log.lock().unwrap().clone()
    }

    fn chats(&self) -> Vec<Req> {
        self.requests()
            .into_iter()
            .filter(|r| r.path == "/api/chat")
            .collect()
    }
}

/// Answer the requests on one connection until the client closes it.
fn serve(stream: TcpStream, handler: &Handler, log: &Mutex<Vec<Req>>) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone the stream"));
    let mut out = stream;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let mut parts = line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_string();
        let path = parts.next().unwrap_or_default().to_string();
        let mut length = 0usize;
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header).unwrap_or(0) == 0 {
                return;
            }
            let header = header.trim_end();
            if header.is_empty() {
                break;
            }
            if let Some((k, v)) = header.split_once(':')
                && k.eq_ignore_ascii_case("content-length")
            {
                length = v.trim().parse().unwrap_or(0);
            }
        }
        let mut body = vec![0u8; length];
        if reader.read_exact(&mut body).is_err() {
            return;
        }
        let req = Req {
            method,
            path,
            body: String::from_utf8_lossy(&body).into_owned(),
        };
        log.lock().unwrap().push(req.clone());
        let (status, extra, body) = match handler(&req) {
            Resp::Json(status, v) => (status, String::new(), v.to_string()),
            Resp::Redirect(to) => (302, format!("Location: {to}\r\n"), String::new()),
            Resp::Hang(d) => {
                std::thread::sleep(d);
                return;
            }
            Resp::Close => return,
        };
        let reply = format!(
            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
             {extra}\r\n{body}",
            body.len()
        );
        if out.write_all(reply.as_bytes()).is_err() {
            return;
        }
    }
}

/// The fake for a server holding [`MODEL`] that answers every chat with
/// `chat`.
fn ollama(chat: impl Fn(&Req) -> Resp + Send + Sync + 'static) -> Fake {
    Fake::start(move |r| match r.path.as_str() {
        "/api/tags" => tags(DIGEST),
        "/api/chat" => chat(r),
        _ => Resp::Json(404, json!({"error": "404 page not found"})),
    })
}

fn screen(home: &Path, fake: &Fake, extra: &[&str]) -> Output {
    let url = fake.url();
    let mut args = vec!["screen", "--endpoint", &url];
    args.extend_from_slice(extra);
    eidetic(home, &args)
}

/// `f` run on the test home's database.
fn with_repo<T>(home: &Path, f: impl AsyncFnOnce(&AssetsRepo) -> T) -> T {
    let config = eidetic_core::Config {
        database_path: home.join("eidetic.db"),
        paths: eidetic_core::Paths {
            library_dir: home.join("library"),
            models_cache: home.join("models"),
            cache_dir: home.join("eidetic-cache"),
        },
    };
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let pool = eidetic_db::connect(&config).await.unwrap();
        let out = f(&AssetsRepo::new(pool.clone())).await;
        pool.close().await;
        out
    })
}

/// Every stored verdict.
fn rows(home: &Path) -> Vec<Verdict> {
    with_repo(home, async |repo| {
        let ids: Vec<_> = repo
            .fetch_all_hashes()
            .await
            .unwrap()
            .into_iter()
            .map(|(id, ..)| id)
            .collect();
        repo.screens()
            .fetch(&ids)
            .await
            .unwrap()
            .into_values()
            .collect()
    })
}

/// How many photos and videos are screened by the model with `digest`.
fn screened_by(home: &Path, digest: &str) -> i64 {
    with_repo(home, async |repo| {
        repo.screens().count_screened(digest).await.unwrap()
    })
}

#[test]
fn verdicts_are_stored_and_a_rerun_sends_nothing_already_screened() {
    let home = scratch();
    let h = home.path();
    photos(h, 3);
    let fake = ollama(|_| receipt());

    let out = screen(h, &fake, &[]);
    assert!(out.status.success(), "{}", both(&out));
    let chats = fake.chats();
    assert_eq!(chats.len(), 3, "one request per photo");
    let body = chats[0].json();
    assert_eq!(body["model"], MODEL);
    assert_eq!(body["stream"], false);
    assert_eq!(body["think"], false);
    assert_eq!(body["options"]["temperature"], 0);
    assert!(body["format"]["properties"]["flags"].is_object());
    let image = body["messages"][0]["images"][0].as_str().unwrap();
    assert!(!image.is_empty(), "the thumbnail is sent");
    assert!(
        fake.requests()
            .iter()
            .all(|r| r.method == "POST" || r.path == "/api/tags"),
        "{:?}",
        fake.requests()
    );

    let rows = rows(h);
    assert_eq!(rows.len(), 3);
    for v in &rows {
        assert_eq!(v.screen.score, 2);
        assert_eq!(v.screen.flags, [Flag::Receipt]);
        assert_eq!(v.reason, REASON);
    }
    assert_eq!(screened_by(h, DIGEST), 3);
    let stdout = text(&out.stdout);
    assert!(
        stdout.contains("Screen: 3 screened (0 private, 3 junk or ≤3), 0 already screened"),
        "{stdout}"
    );

    // A second run sends no picture and says why.
    let out = screen(h, &fake, &[]);
    assert!(out.status.success(), "{}", both(&out));
    assert_eq!(fake.chats().len(), 3, "nothing re-sent");
    assert!(
        text(&out.stdout).contains(
            "Screen: 0 screened (0 private, 0 junk or ≤3), 3 already screened by gemma4:12b"
        ),
        "{}",
        both(&out)
    );

    // A new digest of the same model screens everything again.
    let fresh = Fake::start(|r| match r.path.as_str() {
        "/api/tags" => tags("sha256:ffff"),
        _ => verdict(
            r#"{"score": 8, "flags": [], "reason": "a sunny street"}"#,
            "",
        ),
    });
    let out = screen(h, &fresh, &[]);
    assert!(out.status.success(), "{}", both(&out));
    assert_eq!(fresh.chats().len(), 3, "a new digest re-sends");
    assert_eq!(screened_by(h, "sha256:ffff"), 3);
    let rows = self::rows(h);
    assert!(
        rows.iter()
            .all(|v| v.screen.score == 8 && v.screen.flags.is_empty()),
        "{rows:?}"
    );
}

#[test]
fn a_verdict_in_thinking_is_read_when_content_is_empty() {
    let home = scratch();
    let h = home.path();
    photos(h, 1);
    let fake = ollama(|_| {
        verdict(
            "",
            r#"{"score": 7, "flags": ["screenshot", "id"], "reason": "a phone screen"}"#,
        )
    });
    let out = screen(h, &fake, &[]);
    assert!(out.status.success(), "{}", both(&out));
    let rows = rows(h);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].screen.score, 7);
    assert_eq!(rows[0].screen.flags, [Flag::Screenshot, Flag::Id]);
    assert!(
        text(&out.stdout).contains("1 screened (1 private, 0 junk or ≤3)"),
        "{}",
        both(&out)
    );
}

#[test]
fn a_missing_server_says_how_to_install_and_start_ollama() {
    let home = scratch();
    let h = home.path();
    photos(h, 1);
    // A port nothing listens on: bound, then released.
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let endpoint = format!("http://127.0.0.1:{port}");
    let out = eidetic(h, &["screen", "--endpoint", &endpoint]);
    assert!(!out.status.success());
    let err = text(&out.stderr);
    assert!(
        err.contains(&format!("cannot reach Ollama at {endpoint}")),
        "{err}"
    );
    assert!(err.contains("https://ollama.com/download"), "{err}");
    assert!(err.contains("ollama serve"), "{err}");
    assert!(err.contains("ollama pull gemma4:12b"), "{err}");
    assert!(rows(h).is_empty());
}

#[test]
fn a_missing_model_says_to_pull_it() {
    let home = scratch();
    let h = home.path();
    photos(h, 2);

    // Not in the list.
    let fake = Fake::start(|_| Resp::Json(200, json!({"models": [{"name": "llava:7b"}]})));
    let out = screen(h, &fake, &[]);
    assert!(!out.status.success());
    let err = text(&out.stderr);
    assert!(err.contains("does not have the model gemma4:12b"), "{err}");
    assert!(err.contains("ollama pull gemma4:12b"), "{err}");
    assert!(fake.chats().is_empty());

    // Listed, but gone by the time it is asked: the run stops at once.
    let fake = ollama(|_| Resp::Json(404, json!({"error": "model 'gemma4:12b' not found"})));
    let out = screen(h, &fake, &[]);
    assert!(!out.status.success());
    let err = text(&out.stderr);
    assert!(err.contains("ollama pull gemma4:12b"), "{err}");
    assert_eq!(fake.chats().len(), 1, "stopped at the first");
    assert!(rows(h).is_empty());
}

#[test]
fn a_cloud_model_is_refused() {
    let home = scratch();
    let h = home.path();
    photos(h, 1);
    let fake = Fake::start(|r| match r.path.as_str() {
        "/api/tags" => Resp::Json(
            200,
            json!({"models": [{
                "name": MODEL, "model": MODEL, "digest": DIGEST,
                "remote_model": "gemma4:12b", "remote_host": "https://ollama.com:443",
            }]}),
        ),
        _ => receipt(),
    });
    let out = screen(h, &fake, &[]);
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("cloud model"), "{}", both(&out));
    assert!(fake.chats().is_empty());

    let out = screen(h, &fake, &["--model", "gpt-oss:120b-cloud"]);
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("cloud model"), "{}", both(&out));
    assert!(
        fake.requests().len() == 1,
        "a cloud tag is refused before asking"
    );
}

#[test]
fn three_failed_requests_in_a_row_stop_the_run() {
    let home = scratch();
    let h = home.path();
    photos(h, 5);

    // A model that rejects the request costs three requests, not five.
    let fake = ollama(|_| {
        Resp::Json(
            500,
            json!({"error": "\"gemma4:12b\" does not support thinking"}),
        )
    });
    let out = screen(h, &fake, &[]);
    assert!(!out.status.success());
    let err = text(&out.stderr);
    assert!(err.contains("failed 3 requests in a row"), "{err}");
    assert!(err.contains("does not support thinking"), "{err}");
    assert!(err.contains("re-run `eidetic screen` to resume"), "{err}");
    assert_eq!(fake.chats().len(), 3);

    // A server that never answers: each request ends at --timeout.
    let fake = ollama(|_| Resp::Hang(Duration::from_secs(4)));
    let out = screen(h, &fake, &["--timeout", "1"]);
    assert!(!out.status.success());
    let err = text(&out.stderr);
    assert!(err.contains("failed 3 requests in a row"), "{err}");
    assert!(err.contains("did not answer"), "{err}");
    assert_eq!(fake.chats().len(), 3);

    // A success in between resets the count; the stored ones are kept and a
    // re-run sends only the rest.
    let n = Arc::new(Mutex::new(0usize));
    let fake = ollama(move |_| {
        let mut n = n.lock().unwrap();
        *n += 1;
        if n.is_multiple_of(2) {
            receipt()
        } else {
            verdict("not json", "")
        }
    });
    let out = screen(h, &fake, &[]);
    assert!(!out.status.success(), "failures exit non-zero");
    assert!(
        text(&out.stdout).contains("2 screened") && text(&out.stdout).contains("3 failed"),
        "{}",
        both(&out)
    );
    let fake = ollama(|_| receipt());
    let out = screen(h, &fake, &[]);
    assert!(out.status.success(), "{}", both(&out));
    assert_eq!(fake.chats().len(), 3, "only the unscreened are sent");
    assert_eq!(rows(h).len(), 5);
}

#[test]
fn a_connection_dropped_mid_request_stops_the_run() {
    let home = scratch();
    let h = home.path();
    photos(h, 3);
    let fake = ollama(|_| Resp::Close);
    let out = screen(h, &fake, &[]);
    assert!(!out.status.success());
    assert!(
        text(&out.stderr).contains("cannot reach Ollama"),
        "{}",
        both(&out)
    );
    assert_eq!(fake.chats().len(), 1, "stopped at once");
}

#[test]
fn an_endpoint_off_this_machine_is_refused_before_anything_is_sent() {
    let home = scratch();
    let h = home.path();
    photos(h, 1);
    let fake = ollama(|_| receipt());
    for endpoint in ["http://192.0.2.1:11434", "0.0.0.0", "[::ffff:127.0.0.1]"] {
        let out = eidetic(h, &["screen", "--endpoint", endpoint]);
        assert!(!out.status.success(), "{endpoint}");
        let err = text(&out.stderr);
        assert!(err.contains("is not on this machine"), "{endpoint}: {err}");
        assert!(err.contains("there is no flag to change that"), "{err}");
    }
    for endpoint in [
        "example.com",
        "localhost.example.com:11434",
        "https://127.0.0.1",
        "http://user@127.0.0.1",
    ] {
        let out = eidetic(h, &["screen", "--endpoint", endpoint]);
        assert!(!out.status.success(), "{endpoint}");
        assert!(
            text(&out.stderr).contains("is not an address the screen can use"),
            "{endpoint}: {}",
            both(&out)
        );
    }
    assert!(fake.requests().is_empty());
    assert!(rows(h).is_empty());
}

#[test]
fn a_redirect_is_never_followed() {
    let home = scratch();
    let h = home.path();
    photos(h, 1);
    let elsewhere = ollama(|_| receipt());
    let to = format!("{}/api/tags", elsewhere.url());
    let fake = Fake::start(move |_| Resp::Redirect(to.clone()));
    let out = screen(h, &fake, &[]);
    assert!(!out.status.success());
    let err = text(&out.stderr);
    assert!(err.contains("with a redirect (302"), "{err}");
    assert!(err.contains("never follows one"), "{err}");
    assert_eq!(fake.requests().len(), 1);
    assert!(elsewhere.requests().is_empty(), "the redirect was followed");

    // A redirect from chat stops the run too.
    let to = format!("{}/api/chat", elsewhere.url());
    let fake = ollama(move |_| Resp::Redirect(to.clone()));
    let out = screen(h, &fake, &[]);
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("redirect"), "{}", both(&out));
    assert!(elsewhere.requests().is_empty(), "the redirect was followed");
}

#[test]
fn proxy_settings_are_ignored() {
    let home = scratch();
    let h = home.path();
    photos(h, 2);
    let proxy = ollama(|_| receipt());
    let fake = ollama(|_| receipt());
    let url = fake.url();
    let out = command(h, &["screen", "--endpoint", &url])
        .env("HTTP_PROXY", proxy.url())
        .env("http_proxy", proxy.url())
        .env("ALL_PROXY", proxy.url())
        .env("all_proxy", proxy.url())
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", both(&out));
    assert_eq!(fake.chats().len(), 2, "sent straight to the endpoint");
    assert!(proxy.requests().is_empty(), "a proxy was used");
}

#[test]
fn offline_assets_are_skipped_and_counted() {
    let home = scratch();
    let h = home.path();
    let root = h.join("disk");
    jpeg(&root.join("a.jpg"), 5);
    jpeg(&root.join("b.jpg"), 9);
    ok(h, &["import", "--in-place", root.to_str().unwrap()]);
    photos(h, 1);
    std::fs::rename(&root, h.join("unplugged")).unwrap();

    let fake = ollama(|_| receipt());
    let out = screen(h, &fake, &[]);
    assert!(out.status.success(), "{}", both(&out));
    assert!(
        text(&out.stderr).contains("Skipping 2 asset(s) whose original is offline"),
        "{}",
        both(&out)
    );
    assert_eq!(fake.chats().len(), 1);
    assert!(
        text(&out.stdout).contains("Screen: 1 screened"),
        "{}",
        both(&out)
    );
}

#[test]
fn videos_are_sent_as_a_numbered_grid_and_need_ffmpeg() {
    if !ffmpeg_present() {
        eprintln!("skipping: ffmpeg is not installed");
        return;
    }
    let home = scratch();
    let h = home.path();
    clip(&h.join("in/clip.mp4"));
    photos(h, 1);

    // Without ffmpeg the video waits and the photo is still screened.
    let fake = ollama(|_| receipt());
    let out = command(h, &["screen", "--endpoint", &fake.url()])
        .env("EIDETIC_FFMPEG_PATH", h.join("no-such-ffmpeg"))
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", both(&out));
    assert!(
        text(&out.stdout).contains("1 screened")
            && text(&out.stdout).contains("1 need ffmpeg/ffprobe"),
        "{}",
        both(&out)
    );
    assert_eq!(fake.chats().len(), 1);

    let out = screen(h, &fake, &[]);
    assert!(out.status.success(), "{}", both(&out));
    let chats = fake.chats();
    assert_eq!(chats.len(), 2);
    let body = chats[1].json();
    let prompt = body["messages"][0]["content"].as_str().unwrap();
    assert!(
        prompt.contains("8 frames of one video, numbered 1-8"),
        "{prompt}"
    );
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(body["messages"][0]["images"][0].as_str().unwrap())
        .unwrap();
    let grid = image::load_from_memory(&bytes).unwrap();
    assert_eq!((grid.width(), grid.height()), (1920, 960));
    assert_eq!(rows(h).len(), 2);
}

/// The fake for a server holding [`MODEL`] under `digest` that finds
/// every picture a clean street.
fn street(digest: &'static str) -> Fake {
    Fake::start(move |r| match r.path.as_str() {
        "/api/tags" => tags(digest),
        _ => verdict(
            r#"{"score": 8, "flags": [], "reason": "a sunny street"}"#,
            "",
        ),
    })
}

/// The id `name` resolves to.
fn id_of(home: &Path, name: &str) -> eidetic_core::AssetId {
    let name = name.to_string();
    with_repo(home, async move |repo| {
        repo.resolve_asset(&name).await.unwrap().expect("imported")
    })
}

/// `eidetic screen` with `args` and no server anywhere: the owner's
/// commands never open a connection.
fn owner(home: &Path, args: &[&str]) -> Output {
    let mut all = vec!["screen"];
    all.extend_from_slice(args);
    eidetic(home, &all)
}

#[test]
fn a_cleared_asset_is_never_sent_again_and_a_rechecked_one_is() {
    let home = scratch();
    let h = home.path();
    photos(h, 3);
    let fake = ollama(|_| receipt());
    let out = screen(h, &fake, &[]);
    assert!(out.status.success(), "{}", both(&out));
    assert_eq!(fake.chats().len(), 3);

    let out = owner(h, &["--clear", "p0.jpg"]);
    assert!(out.status.success(), "{}", both(&out));
    let p0 = id_of(h, "p0.jpg");
    assert!(
        text(&out.stdout).contains(&format!("cleared  {p0}  p0.jpg")),
        "{}",
        both(&out)
    );
    assert_eq!(rows(h).len(), 2, "p0 reads as unscreened");

    // A new digest screens everything but what the owner cleared.
    let fresh = street("sha256:ffff");
    let out = screen(h, &fresh, &[]);
    assert!(out.status.success(), "{}", both(&out));
    assert_eq!(fresh.chats().len(), 2, "p0 is not sent");
    assert!(
        text(&out.stdout).contains("(sha256:ffff…), 1 cleared by you"),
        "{}",
        both(&out)
    );
    let now = rows(h);
    assert_eq!(now.len(), 2);
    assert!(now.iter().all(|v| v.screen.score == 8), "{now:?}");

    // Rechecked: p0's earlier mark is back until a run screens it again,
    // and both are screened again although ffff already looked at p1.
    let out = owner(h, &["--recheck", "p0.jpg", "p1.jpg"]);
    assert!(out.status.success(), "{}", both(&out));
    let now = rows(h);
    assert_eq!(now.len(), 3);
    assert_eq!(
        now.iter()
            .filter(|v| v.screen.flags == [Flag::Receipt])
            .count(),
        1,
        "{now:?}"
    );
    let out = screen(h, &fresh, &[]);
    assert!(out.status.success(), "{}", both(&out));
    assert_eq!(fresh.chats().len(), 4, "p0 and p1 are sent again");
    assert!(
        text(&out.stdout).contains("1 already screened by gemma4:12b (sha256:ffff…), 0 cleared"),
        "{}",
        both(&out)
    );
    assert!(rows(h).iter().all(|v| v.screen.score == 8));
}

#[test]
fn flagged_lists_marks_with_the_reason_and_needs_no_server() {
    let home = scratch();
    let h = home.path();
    photos(h, 2);
    let out = owner(h, &["--flagged"]);
    assert!(out.status.success(), "{}", both(&out));
    assert!(
        text(&out.stdout).contains("Nothing is marked."),
        "{}",
        both(&out)
    );

    let fake = ollama(|_| receipt());
    assert!(screen(h, &fake, &[]).status.success());
    // A private one whose filename sorts after the deferred ones.
    jpeg(&h.join("more/p9.jpg"), 200);
    ok(h, &["import", h.join("more").to_str().unwrap()]);
    let fake = ollama(|_| {
        verdict(
            &json!({"score": 6, "flags": ["id"], "reason": "a passport"}).to_string(),
            "",
        )
    });
    assert!(screen(h, &fake, &[]).status.success());
    let sent = fake.requests().len();
    let (p0, p1) = (id_of(h, "p0.jpg"), id_of(h, "p1.jpg"));

    let out = owner(h, &["--flagged"]);
    assert!(out.status.success(), "{}", both(&out));
    let stdout = text(&out.stdout);
    let first = stdout.lines().next().unwrap_or_default();
    assert!(first.starts_with("private"), "{stdout}");
    assert!(first.contains("p9.jpg"), "{stdout}");
    for (id, name) in [(p0, "p0.jpg"), (p1, "p1.jpg")] {
        let line = stdout
            .lines()
            .find(|l| l.contains(name))
            .unwrap_or_else(|| panic!("{name} listed:\n{stdout}"));
        assert!(line.starts_with("deferred"), "{line}");
        assert!(line.contains(&id.to_string()), "{line}");
        assert!(
            line.contains(&format!("2/10 [receipt]: {REASON}")),
            "{line}"
        );
    }
    assert!(
        stdout.contains("3 marked by the screen, 0 cleared by you"),
        "{stdout}"
    );

    assert!(owner(h, &["--clear", "p0.jpg"]).status.success());
    let out = owner(h, &["--flagged"]);
    let stdout = text(&out.stdout);
    let line = stdout.lines().find(|l| l.contains("p0.jpg")).unwrap();
    assert!(line.starts_with("cleared"), "{line}");
    assert!(
        stdout.contains("2 marked by the screen, 1 cleared by you"),
        "{stdout}"
    );
    assert_eq!(fake.requests().len(), sent, "nothing more was sent");
}

#[test]
fn a_bad_ref_fails_by_name_and_changes_nothing() {
    let home = scratch();
    let h = home.path();
    photos(h, 1);
    // Two different pictures with one filename, and one never screened.
    jpeg(&h.join("dup/a/dup.jpg"), 101);
    jpeg(&h.join("dup/b/dup.jpg"), 151);
    ok(h, &["import", h.join("dup").to_str().unwrap()]);
    let fake = ollama(|_| receipt());
    assert!(screen(h, &fake, &[]).status.success());
    assert_eq!(rows(h).len(), 3);
    jpeg(&h.join("later/fresh.jpg"), 201);
    ok(h, &["import", h.join("later").to_str().unwrap()]);

    let out = owner(h, &["--clear", "p0.jpg", "nosuch.jpg"]);
    assert!(!out.status.success());
    assert!(
        text(&out.stderr).contains("no asset matches \"nosuch.jpg\""),
        "{}",
        both(&out)
    );
    assert_eq!(rows(h).len(), 3, "p0 is not cleared");

    let out = owner(h, &["--clear", "p0.jpg", "dup.jpg"]);
    assert!(!out.status.success());
    let stderr = text(&out.stderr);
    assert!(stderr.contains("\"dup.jpg\" matches 2 assets"), "{stderr}");
    assert!(!stderr.contains("corrupt row"), "{stderr}");
    assert_eq!(rows(h).len(), 3);

    for flag in ["--clear", "--recheck"] {
        let out = owner(h, &[flag, "p0.jpg", "fresh.jpg"]);
        assert!(!out.status.success());
        assert!(
            text(&out.stderr).contains("\"fresh.jpg\" has never been screened"),
            "{}",
            both(&out)
        );
        assert!(!text(&out.stderr).contains("p0.jpg"), "{}", both(&out));
    }
    assert_eq!(rows(h).len(), 3);
    let sent = fake.chats().len();
    assert!(screen(h, &fake, &[]).status.success());
    assert_eq!(
        fake.chats().len(),
        sent + 1,
        "only fresh.jpg: the refused recheck did not re-queue p0"
    );
}

#[test]
fn the_owner_commands_refuse_server_options() {
    let home = scratch();
    let h = home.path();
    for args in [
        &["--clear", "x", "--endpoint", "http://127.0.0.1:1"][..],
        &["--flagged", "--model", "llava:7b"],
        &["--recheck", "x", "--jobs", "2"],
        &["--clear", "x", "--recheck", "y"],
    ] {
        let out = owner(h, args);
        assert!(!out.status.success(), "{args:?}");
        assert!(
            text(&out.stderr).contains("cannot be used with"),
            "{args:?}: {}",
            both(&out)
        );
    }
}
