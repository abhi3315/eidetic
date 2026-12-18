//! `eidetic embed --jobs`: the flag itself, results that do not depend on
//! the number of decode workers, and Ctrl-C with every worker busy.
//!
//! Hermetic: every Eidetic path and HOME point into a per-test temp dir. The
//! flag tests load no model. The others import a synthetic library made by
//! ffmpeg and embed it with SigLIP base read from an existing models cache;
//! they skip without ffmpeg or that cache (`EIDETIC_REQUIRE_PLAN=1` makes
//! skipping a failure).

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// SigLIP 2 base's model id, the variant these tests run (`EIDETIC_MODEL=base`).
const BASE: &str = "siglip2-base-patch16-256@d1114256522a37ffa257a0a58017348ab0058db2";

fn scratch() -> tempfile::TempDir {
    let root = std::fs::canonicalize(std::env::temp_dir()).expect("the temp dir resolves");
    tempfile::tempdir_in(root).expect("create a test home")
}

/// Point every path the binary could touch into `home`.
fn hermetic(cmd: &mut Command, home: &Path) {
    let tmp = home.join("tmp");
    std::fs::create_dir_all(&tmp).expect("create the child's TMPDIR");
    let scratch = home.join("eidetic-cache");
    std::fs::create_dir_all(&scratch).expect("create the child's EIDETIC_CACHE_DIR");
    cmd.env("HOME", home)
        .env("TMPDIR", tmp)
        .env("EIDETIC_CACHE_DIR", scratch)
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("EIDETIC_DATABASE_PATH", home.join("eidetic.db"))
        .env("EIDETIC_LIBRARY_DIR", home.join("library"))
        .env("EIDETIC_MODELS_CACHE", home.join("models"))
        .env("EIDETIC_MODEL", "base")
        .env("EIDETIC_LOG", "error");
}

fn eidetic(home: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_eidetic"));
    cmd.args(args);
    hermetic(&mut cmd, home);
    cmd.output().expect("run eidetic")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

// -- the flag (no model) -----------------------------------------------------

#[test]
fn embed_prints_its_worker_count_once() {
    let home = scratch();
    let out = eidetic(home.path(), &["embed"]);
    let stdout = text(&out.stdout);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let lines: Vec<&str> = stdout
        .lines()
        .filter(|l| l.starts_with("Decoding with "))
        .collect();
    assert_eq!(lines.len(), 1, "{stdout}");
    assert!(
        lines[0].contains("(default: half of ") && lines[0].ends_with("at most 8; set --jobs)"),
        "{stdout}"
    );
    assert!(stdout.contains("Nothing to do."), "{stdout}");

    let out = eidetic(home.path(), &["embed", "--jobs", "3"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(
        text(&out.stdout)
            .lines()
            .any(|l| l == "Decoding with 3 worker(s) (--jobs 3)"),
        "{}",
        text(&out.stdout)
    );
}

#[test]
fn out_of_range_jobs_are_refused_naming_the_flag() {
    let home = scratch();
    for jobs in ["0", "513", "18446744073709551615"] {
        let out = eidetic(home.path(), &["embed", "--jobs", jobs]);
        assert!(!out.status.success(), "--jobs {jobs} was taken");
        let stderr = text(&out.stderr);
        assert!(stderr.contains("--jobs"), "{stderr}");
        assert!(!text(&out.stdout).contains("Decoding with"));
    }
}

#[test]
fn the_backfills_take_no_jobs() {
    let home = scratch();
    for backfill in ["--backfill-motion", "--backfill-sideways"] {
        let out = eidetic(home.path(), &["embed", "--jobs", "2", backfill]);
        assert!(!out.status.success(), "{backfill} took --jobs");
        let stderr = text(&out.stderr);
        assert!(
            stderr.contains("cannot be used with") && stderr.contains("--jobs"),
            "{stderr}"
        );
    }
}

// -- embedding (ffmpeg and a cached SigLIP base) ------------------------------

/// The models cache holding SigLIP 2 base, or `None` after saying why. Under
/// `EIDETIC_REQUIRE_PLAN=1` skipping fails instead.
fn model_setup() -> Option<PathBuf> {
    let required = std::env::var("EIDETIC_REQUIRE_PLAN").is_ok_and(|v| v == "1");
    let skip = |why: String| {
        assert!(!required, "EIDETIC_REQUIRE_PLAN=1, but {why}");
        eprintln!("skipping: {why}");
        None
    };
    if eidetic_ingest::video::ffmpeg().is_none() {
        return skip("ffmpeg is not installed".into());
    }
    let models = match eidetic_core::Config::from_env() {
        Ok(c) => c.paths.models_cache,
        Err(e) => return skip(format!("no models cache: {e}")),
    };
    let snapshot = models
        .join("models--onnx-community--siglip2-base-patch16-256-ONNX/snapshots")
        .join("d1114256522a37ffa257a0a58017348ab0058db2");
    for file in [
        "onnx/vision_model.onnx",
        "onnx/text_model.onnx",
        "tokenizer.json",
    ] {
        if !snapshot.join(file).is_file() {
            return skip(format!(
                "SigLIP 2 base is not cached in {} (EIDETIC_MODEL=base cargo run -p eidetic-cli \
                 -- embed fetches it)",
                models.display()
            ));
        }
    }
    Some(models)
}

fn ffmpeg(args: &[&str]) {
    let ffmpeg = eidetic_ingest::video::ffmpeg().expect("caller checked for ffmpeg");
    let output = Path::new(args.last().expect("ffmpeg args end with the output"));
    eidetic_ingest::subprocess::run(
        Command::new(ffmpeg).args(["-y", "-v", "error"]).args(args),
        output,
        std::time::Duration::from_secs(60),
    )
    .unwrap_or_else(|e| panic!("ffmpeg {args:?} failed: {e}"));
}

/// Empty GeoNames files, so import geocodes nothing and downloads nothing.
fn no_geonames(home: &Path) {
    let geonames = home.join(".cache/eidetic/geonames");
    std::fs::create_dir_all(&geonames).unwrap();
    for f in ["cities500.txt", "admin1CodesASCII.txt", "countryInfo.txt"] {
        std::fs::write(geonames.join(f), "").unwrap();
    }
}

/// Synthetic media in `dir`: PNG and JPEG photos, and clips with motion, a
/// cut and a very short one.
fn media(dir: &Path, photos: bool) {
    std::fs::create_dir_all(dir).unwrap();
    let clip = |name: &str, args: &[&str]| {
        let out = dir.join(name);
        let mut all: Vec<&str> = args.to_vec();
        all.extend(["-pix_fmt", "yuv420p", out.to_str().unwrap()]);
        ffmpeg(&all);
    };
    clip(
        "moving.mp4",
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x240:rate=30",
            "-t",
            "2",
        ],
    );
    clip(
        "cut.mp4",
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=320x240:rate=30:duration=1.5",
            "-f",
            "lavfi",
            "-i",
            "mandelbrot=size=320x240:rate=30",
            "-filter_complex",
            "[1]trim=duration=1.5,setpts=PTS-STARTPTS[b];[0][b]concat=n=2:v=1",
        ],
    );
    clip(
        "short.mp4",
        &[
            "-f",
            "lavfi",
            "-i",
            "smptebars=size=320x240:rate=30",
            "-t",
            "0.3",
        ],
    );
    clip(
        "life.mp4",
        &[
            "-f",
            "lavfi",
            "-i",
            "life=size=320x240:rate=30:mold=10",
            "-t",
            "4",
        ],
    );
    if !photos {
        return;
    }
    for (i, (colour, ext)) in [
        ("red", "png"),
        ("blue", "jpg"),
        ("green", "png"),
        ("orange", "jpg"),
        ("purple", "png"),
        ("yellow", "jpg"),
    ]
    .iter()
    .enumerate()
    {
        let size = if i % 2 == 0 { "640x480" } else { "480x720" };
        ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            &format!(
                "testsrc=size={size},drawbox=c={colour}:t=40:x={}:y=20:w=120:h=90",
                i * 30
            ),
            "-frames:v",
            "1",
            dir.join(format!("photo{i}.{ext}")).to_str().unwrap(),
        ]);
    }
}

async fn repo(home: &Path) -> eidetic_db::AssetsRepo {
    let config = eidetic_core::Config {
        database_path: home.join("eidetic.db"),
        paths: eidetic_core::Paths {
            library_dir: home.join("library"),
            models_cache: home.join("models"),
            cache_dir: home.join("eidetic-cache"),
        },
    };
    eidetic_db::AssetsRepo::new(
        eidetic_db::connect(&config)
            .await
            .expect("open the database"),
    )
}

/// Pending assets' paths in the order embed takes them: photos by id, then
/// videos by id.
async fn pending(home: &Path) -> Vec<PathBuf> {
    let repo = repo(home).await;
    let photos = repo.fetch_unembedded(BASE).await.unwrap();
    let videos = repo.fetch_videos_unembedded(BASE).await.unwrap();
    photos
        .into_iter()
        .map(|(_, p)| p)
        .chain(videos.into_iter().map(|(_, p, _)| p))
        .collect()
}

/// Every stored row keyed by content hash, floats as bit patterns: a photo's
/// vector and scores, a video's frame count, vectors, per-frame scores and
/// each sampled moment's timestamp, vector and motion.
async fn rows(home: &Path) -> std::collections::BTreeMap<String, String> {
    let repo = repo(home).await;
    let assets = repo.fetch_all_hashes().await.unwrap();
    let ids: Vec<_> = assets.iter().map(|(id, _, _)| *id).collect();
    let bits = |v: &[f32]| v.iter().map(|x| x.to_bits()).collect::<Vec<_>>();
    let photos: std::collections::HashMap<_, _> = repo
        .fetch_all_image_embeddings(BASE)
        .await
        .unwrap()
        .into_iter()
        .map(|(id, _, v)| (id, v))
        .collect();
    let frames: std::collections::HashMap<_, _> = repo
        .fetch_all_frame_embedding_sets(BASE)
        .await
        .unwrap()
        .into_iter()
        .map(|(id, _, v)| (id, v))
        .collect();
    let photo_scores = repo.fetch_photo_sideways(BASE, &ids).await.unwrap();
    let clip_scores = repo.fetch_clip_sideways(BASE, &ids).await.unwrap();
    let mut out = std::collections::BTreeMap::new();
    for (id, hash, _) in &assets {
        let row = if let Some(v) = photos.get(id) {
            format!(
                "photo {:?} {:?}",
                bits(v),
                photo_scores.get(id).map(|s| bits(s))
            )
        } else {
            let detail = repo.fetch_by_id(*id).await.unwrap().expect("the asset");
            let scenes = repo
                .fetch_video_scenes(*id)
                .await
                .unwrap()
                .unwrap_or_default();
            let keys: Vec<_> =
                eidetic_ingest::video::embed_sample_timestamps(detail.duration_secs, &scenes)
                    .into_iter()
                    .map(|at| eidetic_db::MomentKey {
                        asset: *id,
                        at: Some(at),
                    })
                    .collect();
            let moments: Vec<_> = repo
                .fetch_moment_signals(BASE, &keys)
                .await
                .unwrap()
                .into_iter()
                .map(|m| {
                    (
                        m.ts_secs.map(f64::to_bits),
                        m.embedding.as_deref().map(bits),
                        m.motion.map(f32::to_bits),
                    )
                })
                .collect();
            let set = frames
                .get(id)
                .map(|f| f.iter().map(|v| bits(v)).collect::<Vec<_>>());
            let scores = clip_scores
                .get(id)
                .map(|s| s.iter().map(|s| bits(s)).collect::<Vec<_>>());
            format!(
                "video {} {set:?} {scores:?} {moments:?}",
                set.as_ref().map_or(0, Vec::len)
            )
        };
        out.insert(hash.clone(), row);
    }
    out
}

/// Embedding is exact on the CPU, so a library embedded by four workers is
/// bit for bit the one a single worker embeds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn four_jobs_embed_exactly_what_one_job_does() {
    let Some(models) = model_setup() else { return };
    let src = scratch();
    media(src.path(), true);
    let mut homes = Vec::new();
    for jobs in ["1", "4"] {
        let home = scratch();
        no_geonames(home.path());
        let run = |args: &[&str]| {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_eidetic"));
            cmd.args(args);
            hermetic(&mut cmd, home.path());
            cmd.env("EIDETIC_MODELS_CACHE", &models)
                .env("EIDETIC_ACCELERATOR", "cpu");
            let out = cmd.output().expect("run eidetic");
            assert!(
                out.status.success(),
                "eidetic {args:?}: {}",
                text(&out.stderr)
            );
            out
        };
        run(&["import", src.path().to_str().unwrap()]);
        let order = pending(home.path()).await;
        assert_eq!(order.len(), 10);
        let out = run(&["embed", "--jobs", jobs]);
        let stdout = text(&out.stdout);
        // One line per asset, `[i/total] path`, counting completions.
        let printed: Vec<(String, PathBuf)> = stdout
            .lines()
            .filter_map(|l| l.strip_prefix('['))
            .filter_map(|l| l.split_once("] "))
            .map(|(count, rest)| {
                let path = rest.split(" (").next().unwrap();
                (count.to_string(), PathBuf::from(path))
            })
            .collect();
        let counts: Vec<String> = (1..=10).map(|i| format!("{i}/10")).collect();
        assert_eq!(
            printed.iter().map(|(c, _)| c.clone()).collect::<Vec<_>>(),
            counts,
            "{stdout}"
        );
        if jobs == "1" {
            let paths: Vec<PathBuf> = printed.into_iter().map(|(_, p)| p).collect();
            assert_eq!(paths, order, "--jobs 1 left the sequential order");
        }
        assert!(pending(home.path()).await.is_empty(), "{stdout}");
        homes.push(home);
    }
    let one = rows(homes[0].path()).await;
    let four = rows(homes[1].path()).await;
    assert_eq!(one.len(), 10);
    for (hash, row) in &one {
        assert_eq!(Some(row), four.get(hash), "asset {hash} differs");
    }
    assert_eq!(one, four);
}

/// Whether `pid` is a live (not zombie) process.
#[cfg(unix)]
fn running(pid: &str) -> bool {
    let alive = Command::new("kill")
        .args(["-0", pid])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !alive {
        return false;
    }
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => !stat
            .rsplit_once(')')
            .is_some_and(|(_, rest)| rest.trim_start().starts_with(['Z', 'X'])),
        // No /proc (macOS): kill -0 is all there is.
        Err(_) => !Path::new("/proc/self").exists(),
    }
}

/// The terminal's Ctrl-C (SIGINT to the foreground process group) ends
/// embed and every ffmpeg its decode workers started, at once. embed starts
/// no process groups of its own: each ffmpeg/ffprobe is a plain child in
/// eidetic's group, which is what this test proves dies with it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_ends_every_decode_worker_subprocess() {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::CommandExt;
    use std::time::{Duration, Instant};

    let Some(models) = model_setup() else { return };
    let home = scratch();
    let dir = home.path();
    no_geonames(dir);
    let src = dir.join("media");
    media(&src, false);
    let mut import = Command::new(env!("CARGO_BIN_EXE_eidetic"));
    import.args(["import", src.to_str().unwrap()]);
    hermetic(&mut import, dir);
    let out = import.output().expect("run eidetic import");
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(pending(dir).await.len(), 4);

    // Stands in for ffmpeg and ffprobe: records its pid, then hangs.
    let pids = dir.join("pids");
    std::fs::create_dir_all(&pids).unwrap();
    let stub = dir.join("hang.sh");
    std::fs::write(
        &stub,
        format!(
            "#!/bin/sh\necho $$ > '{p}/'$$.tmp && mv '{p}/'$$.tmp '{p}/'$$.pid\nexec sleep 600\n",
            p = pids.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_eidetic"));
    cmd.args(["embed", "--jobs", "2"]);
    hermetic(&mut cmd, dir);
    // Its own process group, led by eidetic, as a terminal's job is.
    cmd.env("EIDETIC_MODELS_CACHE", &models)
        .env("EIDETIC_FFMPEG_PATH", &stub)
        .env("EIDETIC_FFPROBE_PATH", &stub)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0);
    let mut child = cmd.spawn().expect("spawn eidetic embed");
    let pgid = child.id().to_string();

    let recorded = || -> Vec<String> {
        std::fs::read_dir(&pids)
            .unwrap()
            .filter_map(|e| {
                let name = e.unwrap().file_name().to_string_lossy().into_owned();
                name.strip_suffix(".pid").map(str::to_string)
            })
            .collect()
    };
    // Two workers each start a (hanging) scene detection, and the other two
    // videos wait for a worker: scene detection counts against --jobs.
    let start = Instant::now();
    while recorded().len() < 2 {
        if start.elapsed() > Duration::from_secs(60) || child.try_wait().unwrap().is_some() {
            let _ = Command::new("kill")
                .args(["-s", "KILL", "--", &format!("-{pgid}")])
                .status();
            panic!("only {:?} decode subprocesses started", recorded());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_secs(1));
    let started = recorded();
    assert_eq!(started.len(), 2, "{started:?} ran at once under --jobs 2");

    let sent = Command::new("kill")
        .args(["-s", "INT", "--", &format!("-{pgid}")])
        .status()
        .expect("run kill");
    assert!(sent.success());
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if start.elapsed() > Duration::from_secs(10) {
            let _ = child.kill();
            panic!("eidetic embed outlived Ctrl-C by 10 s");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(!status.success(), "embed finished as if nothing happened");

    let start = Instant::now();
    while started.iter().any(|p| running(p)) && start.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(20));
    }
    let survivors: Vec<&String> = started.iter().filter(|p| running(p)).collect();
    for pid in &survivors {
        let _ = Command::new("kill").args(["-s", "KILL", pid]).status();
    }
    assert!(survivors.is_empty(), "{survivors:?} outlived Ctrl-C");
    assert_eq!(pending(dir).await.len(), 4, "a video was written");
}
