//! Libraries that reference originals in place (ADR-0016), through the real
//! binary: `import --in-place`, `rescan`, the background passes, `rm` and
//! `verify` never create, change or remove anything inside a root, and
//! roots that overlap the library or each other are refused.
//!
//! Hermetic: every Eidetic path and HOME point into a per-test temp dir.
//! Video steps need ffmpeg and are skipped without it. Face detection runs
//! when the face models are already in the models cache (else only
//! clustering runs; `EIDETIC_REQUIRE_PLAN=1` makes a missing model a
//! failure).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime};

fn scratch() -> tempfile::TempDir {
    let root = std::fs::canonicalize(std::env::temp_dir()).expect("the temp dir resolves");
    tempfile::tempdir_in(root).expect("create a test home")
}

/// Every path the binary could touch points into `home`.
fn hermetic(cmd: &mut Command, home: &Path) {
    let tmp = home.join("tmp");
    std::fs::create_dir_all(&tmp).expect("create the child's TMPDIR");
    cmd.env("HOME", home)
        .env("TMPDIR", tmp)
        .env("EIDETIC_CACHE_DIR", home.join("eidetic-cache"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("EIDETIC_DATABASE_PATH", home.join("eidetic.db"))
        .env("EIDETIC_LIBRARY_DIR", home.join("library"))
        .env("EIDETIC_MODELS_CACHE", home.join("models"))
        .env("EIDETIC_MODEL", "base")
        .env("EIDETIC_LOG", "error");
}

fn eidetic(home: &Path, args: &[&str]) -> Output {
    eidetic_env(home, args, &[])
}

fn eidetic_env(home: &Path, args: &[&str], envs: &[(&str, &Path)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_eidetic"));
    cmd.args(args);
    hermetic(&mut cmd, home);
    cmd.envs(envs.iter().copied());
    cmd.output().expect("run eidetic")
}

fn text(out: &[u8]) -> String {
    String::from_utf8_lossy(out).into_owned()
}

/// Run and require success, returning stdout and stderr.
fn ok(home: &Path, args: &[&str]) -> (String, String) {
    let out = eidetic(home, args);
    assert!(
        out.status.success(),
        "eidetic {args:?} failed:\n{}\n{}",
        text(&out.stdout),
        text(&out.stderr)
    );
    (text(&out.stdout), text(&out.stderr))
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

/// A one-second MPEG-4 Part 2 clip: not browser-playable, so `transcode`
/// has work to do.
fn clip(path: &Path, source: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let out = Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg(format!("{source}=duration=1:size=160x120:rate=10"))
        .args(["-c:v", "mpeg4"])
        .arg(path)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
}

/// Every entry under `dir`, relative: its kind, length, mtime and bytes.
type Tree = BTreeMap<PathBuf, (bool, u64, SystemTime, Vec<u8>)>;

fn tree(dir: &Path) -> Tree {
    fn walk(base: &Path, dir: &Path, out: &mut Tree) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let md = std::fs::symlink_metadata(&path).unwrap();
            let bytes = if md.is_file() {
                std::fs::read(&path).unwrap()
            } else {
                Vec::new()
            };
            out.insert(
                path.strip_prefix(base).unwrap().to_path_buf(),
                (md.is_dir(), md.len(), md.modified().unwrap(), bytes),
            );
            if md.is_dir() {
                walk(base, &path, out);
            }
        }
    }
    let mut out = Tree::new();
    walk(dir, dir, &mut out);
    out
}

/// Run `f` against the test's database, on a runtime of its own.
fn with_db<T, F: std::future::Future<Output = T>>(
    home: &Path,
    f: impl FnOnce(eidetic_db::AssetsRepo, eidetic_db::FacesRepo) -> F,
) -> T {
    let config = eidetic_core::Config {
        paths: eidetic_core::config::Paths {
            library_dir: home.join("library"),
            models_cache: home.join("models"),
            cache_dir: home.join("eidetic-cache"),
        },
        database_path: home.join("eidetic.db"),
    };
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let pool = eidetic_db::connect(&config).await.unwrap();
        let out = f(
            eidetic_db::AssetsRepo::new(pool.clone()),
            eidetic_db::FacesRepo::new(pool.clone()),
        )
        .await;
        pool.close().await;
        out
    })
}

/// The asset holding `file`'s bytes.
fn asset_of(home: &Path, file: &Path) -> eidetic_db::AssetDetail {
    let hash = eidetic_ingest::hash_file(file).unwrap().to_string();
    with_db(home, |repo, _| async move {
        let id = repo.find_by_hash(&hash).await.unwrap().expect("imported");
        repo.fetch_by_id(id).await.unwrap().unwrap()
    })
}

fn fetch(home: &Path, id: eidetic_core::AssetId) -> Option<eidetic_db::AssetDetail> {
    with_db(home, |repo, _| async move {
        repo.fetch_by_id(id).await.unwrap()
    })
}

fn stored_roots(home: &Path) -> Vec<eidetic_db::Root> {
    with_db(home, |repo, _| async move {
        repo.roots().list_roots().await.unwrap()
    })
}

/// A summary line of `import --in-place`, as it pads them.
fn line(label: &str, n: usize, what: &str) -> String {
    format!("{label:<10} {n:>6} {what}")
}

/// The models cache with the default face models (YuNet + AuraFace), or
/// None after saying why.
fn face_models() -> Option<PathBuf> {
    let required = std::env::var("EIDETIC_REQUIRE_PLAN").is_ok_and(|v| v == "1");
    let models = eidetic_core::Config::from_env()
        .ok()
        .map(|c| c.paths.models_cache);
    let cached = |repo: &str, file: &str, models: &Path| {
        std::fs::read_dir(models.join(repo).join("snapshots"))
            .into_iter()
            .flatten()
            .flatten()
            .any(|snap| snap.path().join(file).is_file())
    };
    match models {
        Some(m)
            if cached(
                "models--opencv--face_detection_yunet",
                "face_detection_yunet_2023mar.onnx",
                &m,
            ) && cached("models--fal--AuraFace-v1", "glintr100.onnx", &m) =>
        {
            Some(m)
        }
        _ => {
            assert!(
                !required,
                "EIDETIC_REQUIRE_PLAN=1, but the face models are not cached"
            );
            eprintln!("face models not cached; faces runs clustering only");
            None
        }
    }
}

/// Every command an in-place library runs leaves the root exactly as it
/// was: nothing is created, changed or removed in it, and the library holds
/// only derived files. `rm --force` removes the rows, thumbnails and face
/// crops of a referenced asset and says the original stayed.
#[test]
fn no_command_writes_inside_a_root() {
    let home = scratch();
    let h = home.path();
    let root = h.join("photos");
    jpeg(&root.join("a.jpg"), 3);
    jpeg(&root.join("trip/b.jpg"), 7);
    std::fs::copy(root.join("a.jpg"), root.join("trip/a-again.jpg")).unwrap();
    std::fs::write(root.join("notes.txt"), b"not media").unwrap();
    let video = ffmpeg_present();
    if video {
        clip(&root.join("clip.mp4"), "testsrc");
    }
    let before = tree(&root);
    let arg = root.to_str().unwrap();

    let (out, _) = ok(h, &["import", "--in-place", arg]);
    assert!(out.contains(&format!("Root       {arg} (new)")), "{out}");
    let imported = if video { 3 } else { 2 };
    assert!(out.contains(&line("Imported", imported, "files")), "{out}");
    assert!(out.contains(&line("Linked", 1, "files already")), "{out}");

    let (out, _) = ok(h, &["rescan"]);
    assert!(
        out.contains(&format!(
            "{arg}: {} trusted, 0 re-hashed, 0 imported",
            imported + 1
        )),
        "{out}"
    );
    ok(h, &["thumbnail"]);
    if video {
        let (out, _) = ok(h, &["transcode"]);
        assert!(out.contains("Transcoding 1 video(s)"), "{out}");
    }
    match face_models() {
        Some(models) => {
            let out = eidetic_env(h, &["faces"], &[("EIDETIC_MODELS_CACHE", &models)]);
            assert!(out.status.success(), "{}", text(&out.stderr));
        }
        None => {
            ok(h, &["faces", "--cluster-only"]);
        }
    }
    let (out, _) = ok(h, &["verify"]);
    assert!(out.contains("0 changed, 0 offline"), "{out}");

    // No copy: the library holds only derived trees.
    for entry in std::fs::read_dir(h.join("library")).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(name.starts_with('.'), "the library holds {name}");
    }

    // rm on a referenced asset with a face crop on disk.
    let b = asset_of(h, &root.join("trip/b.jpg"));
    assert!(b.referenced);
    assert_eq!(b.storage_path, root.join("trip/b.jpg"));
    let face = with_db(h, |_, faces| async move {
        let face = eidetic_db::NewFace {
            asset_id: b.id,
            bbox: (1.0, 1.0, 10.0, 10.0),
            landmarks: [(2.0, 2.0); 5],
            score: 0.9,
            embedding: vec![0.0; 512],
            ts_secs: None,
        };
        faces
            .record_detection(b.id, &[face], "test-detector", "test-embedder")
            .await
            .unwrap()[0]
    });
    let crop = h
        .join("library/.faces")
        .join(format!("{}.jpg", face.as_uuid()));
    std::fs::create_dir_all(crop.parent().unwrap()).unwrap();
    std::fs::write(&crop, b"crop").unwrap();
    let thumbs: Vec<PathBuf> = [
        eidetic_ingest::thumbnail::ThumbSize::Small,
        eidetic_ingest::thumbnail::ThumbSize::Medium,
    ]
    .into_iter()
    .map(|s| eidetic_ingest::thumbnail::thumbnail_path(&h.join("library"), &b.hash, s))
    .collect();
    assert!(thumbs.iter().all(|t| t.is_file()));

    let (out, _) = ok(h, &["rm", &b.id.to_string()]);
    assert!(
        out.contains("referenced in place, the original stays"),
        "{out}"
    );
    let (out, _) = ok(h, &["rm", "--force", &b.id.to_string()]);
    assert!(
        out.contains(&format!(
            "the original was left in place: {}",
            root.join("trip/b.jpg").display()
        )),
        "{out}"
    );
    assert!(out.contains(&format!("eidetic rescan {arg}")), "{out}");
    assert!(!crop.exists(), "the face crop is removed");
    assert!(
        thumbs.iter().all(|t| !t.exists()),
        "the thumbnails are removed"
    );
    assert!(fetch(h, b.id).is_none());

    ok(h, &["verify"]);
    assert_eq!(tree(&root), before, "the root changed");
}

/// A clip edited in place is a new asset; the asset of its old bytes has no
/// known original any more, so `transcode` holds it back (not a failure)
/// and transcodes the new one.
#[test]
fn transcode_holds_back_an_asset_whose_original_was_edited_away() {
    if !ffmpeg_present() {
        eprintln!("skipping: ffmpeg is not installed");
        return;
    }
    let home = scratch();
    let h = home.path();
    let root = h.join("videos");
    clip(&root.join("one.mp4"), "testsrc");
    clip(&root.join("two.mp4"), "smptebars");
    let arg = root.to_str().unwrap();
    ok(h, &["import", "--in-place", arg]);
    let old = asset_of(h, &root.join("one.mp4"));

    clip(&root.join("one.mp4"), "rgbtestsrc");
    let later = SystemTime::now() + Duration::from_secs(5);
    std::fs::File::options()
        .write(true)
        .open(root.join("one.mp4"))
        .unwrap()
        .set_modified(later)
        .unwrap();
    let (out, _) = ok(h, &["rescan", arg]);
    assert!(out.contains("1 edited"), "{out}");
    let new = asset_of(h, &root.join("one.mp4"));
    assert_ne!(new.id, old.id);

    let before = tree(&root);
    let (out, err) = ok(h, &["transcode"]);
    assert!(
        err.contains("Skipping 1 asset(s) with no known original"),
        "{out}\n{err}"
    );
    assert!(out.contains("Transcoding 2 video(s)"), "{out}");
    assert!(fetch(h, old.id).unwrap().playback_path.is_none());
    let played = fetch(h, new.id).unwrap().playback_path;
    assert!(played.is_some_and(|p| p.starts_with(h.join("library"))));
    assert_eq!(tree(&root), before, "the root changed");
}

/// A background pass reads an original from another location of its asset
/// when the path it last knew is gone, and holds back, without failing, an
/// asset whose root is unplugged.
#[test]
fn transcode_follows_a_present_location_and_holds_back_an_unplugged_root() {
    if !ffmpeg_present() {
        eprintln!("skipping: ffmpeg is not installed");
        return;
    }
    let home = scratch();
    let h = home.path();
    let root = h.join("videos");
    let disk = h.join("disk");
    clip(&root.join("one.mp4"), "testsrc");
    std::fs::create_dir_all(root.join("backup")).unwrap();
    std::fs::copy(root.join("one.mp4"), root.join("backup/one.mp4")).unwrap();
    clip(&disk.join("two.mp4"), "smptebars");
    ok(h, &["import", "--in-place", root.to_str().unwrap()]);
    ok(h, &["import", "--in-place", disk.to_str().unwrap()]);
    let one = asset_of(h, &root.join("one.mp4"));
    let two = asset_of(h, &disk.join("two.mp4"));

    // The path the database names is deleted, without a rescan; the other
    // copy is still there.
    std::fs::remove_file(&one.storage_path).unwrap();
    std::fs::rename(&disk, h.join("unplugged")).unwrap();
    let before = tree(&root);
    let (out, err) = ok(h, &["transcode"]);
    assert!(
        err.contains("Skipping 1 asset(s) whose original is offline"),
        "{out}\n{err}"
    );
    assert!(out.contains("Transcoding 1 video(s)"), "{out}");
    assert!(fetch(h, one.id).unwrap().playback_path.is_some());
    assert!(fetch(h, two.id).unwrap().playback_path.is_none());
    assert_eq!(tree(&root), before, "the root changed");
}

/// `rm --force` deletes a copy asset's original from the library directory,
/// and leaves alone a stored original outside it.
#[test]
fn rm_deletes_only_copies_inside_the_library_directory() {
    let home = scratch();
    let h = home.path();
    let incoming = h.join("incoming");
    jpeg(&incoming.join("a.jpg"), 4);
    jpeg(&incoming.join("b.jpg"), 5);
    ok(h, &["import", incoming.to_str().unwrap()]);
    let a = asset_of(h, &incoming.join("a.jpg"));
    let b = asset_of(h, &incoming.join("b.jpg"));
    assert!(!a.referenced);
    assert!(a.storage_path.starts_with(h.join("library")) && a.storage_path.is_file());

    ok(h, &["rm", "--force", &a.id.to_string()]);
    assert!(!a.storage_path.exists(), "the copy is deleted");
    assert!(fetch(h, a.id).is_none());

    // With the library directory configured elsewhere, the stored copy is
    // outside it.
    let elsewhere = h.join("elsewhere");
    let out = eidetic_env(
        h,
        &["rm", "--force", &b.id.to_string()],
        &[("EIDETIC_LIBRARY_DIR", &elsewhere)],
    );
    let err = text(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(
        err.contains(&format!(
            "{} is outside the library directory; left in place",
            b.storage_path.display()
        )),
        "{err}"
    );
    assert!(b.storage_path.is_file(), "the file outside is kept");
    assert!(fetch(h, b.id).is_none());
}

/// `verify` re-hashes referenced files: rewritten bytes are CHANGED (exit
/// 1, and that location is dropped), a deleted file is OFFLINE, and a root
/// that is not there is UNAVAILABLE once, which alone is not a failure.
#[test]
fn verify_reports_changed_offline_and_unavailable_files() {
    let home = scratch();
    let h = home.path();
    let root = h.join("photos");
    for (name, seed) in [("a.jpg", 1), ("b.jpg", 2), ("c.jpg", 3)] {
        jpeg(&root.join(name), seed);
    }
    let arg = root.to_str().unwrap();
    ok(h, &["import", "--in-place", arg]);
    let a = asset_of(h, &root.join("a.jpg"));
    let b = asset_of(h, &root.join("b.jpg"));

    jpeg(&root.join("a.jpg"), 9);
    std::fs::remove_file(root.join("b.jpg")).unwrap();
    let before = tree(&root);
    let out = eidetic(h, &["verify"]);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.contains(&format!(
            "CHANGED  {}  {}",
            a.id,
            root.join("a.jpg").display()
        )),
        "{err}"
    );
    assert!(
        err.contains(&format!(
            "OFFLINE  {}  {}",
            b.id,
            root.join("b.jpg").display()
        )),
        "{err}"
    );
    // Per asset: `a` lost its only location, `b`'s is now marked missing.
    let stdout = text(&out.stdout);
    assert!(
        stdout.contains("1 ok, 0 corrupt, 0 missing, 1 changed, 2 offline"),
        "{stdout}"
    );
    assert_eq!(offline_count(h), (2, 2));
    assert_eq!(tree(&root), before, "verify wrote inside the root");
    let manifest = with_db(h, |repo, _| async move {
        repo.fetch_removal_manifest(a.id).await.unwrap().unwrap()
    });
    assert!(
        manifest.locations.is_empty(),
        "the changed location is dropped"
    );

    std::fs::rename(&root, h.join("unplugged")).unwrap();
    let out = eidetic(h, &["verify"]);
    let err = text(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(
        err.contains(&format!("UNAVAILABLE  {arg} (2 file(s) not checked)")),
        "{err}"
    );
    assert!(
        err.contains(&format!("OFFLINE  {}  (no known location", a.id)),
        "{err}"
    );
    assert_eq!(offline_count(h), (3, 3));

    // Back, with `b` restored: verify says so but never clears the mark;
    // a rescan does.
    std::fs::rename(h.join("unplugged"), &root).unwrap();
    jpeg(&root.join("b.jpg"), 2);
    let out = eidetic(h, &["verify"]);
    let err = text(&out.stderr);
    assert!(
        err.contains(&format!(
            "OFFLINE  {}  {} (marked missing, though the file is back",
            b.id,
            root.join("b.jpg").display()
        )),
        "{err}"
    );
    assert_eq!(offline_count(h), (2, 2), "the old `a` and the marked `b`");
    ok(h, &["rescan", arg]);
    assert_eq!(offline_count(h), (1, 1), "only the old `a`");
}

/// What `stats` and `verify` say means offline.
const OFFLINE_MEANING: &str = "referenced assets with no present location";

/// The offline counts `stats` and `verify` print, each checked to carry
/// [`OFFLINE_MEANING`].
fn offline_count(home: &Path) -> (u64, u64) {
    let (stats, _) = ok(home, &["stats"]);
    let line = stats
        .lines()
        .find(|l| l.trim_start().starts_with("offline "))
        .unwrap_or_else(|| panic!("no offline line: {stats}"));
    assert!(line.contains(OFFLINE_MEANING), "{line}");
    let from_stats = line.split_whitespace().nth(1).unwrap().parse().unwrap();
    let out = eidetic(home, &["verify"]);
    let verify = text(&out.stdout);
    let label = format!(" offline ({OFFLINE_MEANING})");
    let before = verify
        .split(&label)
        .next()
        .filter(|b| b.len() < verify.len())
        .unwrap_or_else(|| panic!("no offline count: {verify}"));
    let from_verify = before
        .rsplit(' ')
        .next()
        .unwrap()
        .parse()
        .unwrap_or_else(|e| panic!("{e}: {verify}"));
    (from_stats, from_verify)
}

/// A file edited in place is a new asset, and the old one has no known file:
/// the rescan, `stats` and `verify` all count it offline, by the one rule.
#[test]
fn stats_and_verify_count_an_edited_away_asset_offline_alike() {
    let home = scratch();
    let h = home.path();
    let root = h.join("photos");
    jpeg(&root.join("a.jpg"), 1);
    jpeg(&root.join("b.jpg"), 2);
    let arg = root.to_str().unwrap();
    ok(h, &["import", "--in-place", arg]);
    assert_eq!(offline_count(h), (0, 0));

    jpeg(&root.join("a.jpg"), 9);
    let later = SystemTime::now() + Duration::from_secs(5);
    std::fs::File::options()
        .write(true)
        .open(root.join("a.jpg"))
        .unwrap()
        .set_modified(later)
        .unwrap();
    let (out, _) = ok(h, &["rescan", arg]);
    assert!(out.contains("1 edited"), "{out}");
    assert!(out.contains("1 offline"), "{out}");

    let (from_stats, from_verify) = offline_count(h);
    assert_eq!((from_stats, from_verify), (1, 1));
    let (stats, _) = ok(h, &["stats"]);
    assert!(stats.contains("no location     1"), "{stats}");
}

/// `--exclude` adds to a root's stored patterns; `--replace-excludes`
/// replaces them, and with no pattern clears them.
#[test]
fn excludes_add_up_and_can_be_replaced() {
    let home = scratch();
    let h = home.path();
    let root = h.join("photos");
    jpeg(&root.join("a.jpg"), 1);
    jpeg(&root.join("Hidden/b.jpg"), 2);
    let arg = root.to_str().unwrap();
    let stored = || -> Vec<String> {
        let roots = stored_roots(h);
        roots[0]
            .excludes
            .0
            .iter()
            .map(|p| p.as_str().to_string())
            .collect()
    };

    let (out, _) = ok(h, &["import", "--in-place", arg, "--exclude", "*.aae"]);
    assert!(out.contains(&line("Imported", 2, "files")), "{out}");
    let (out, _) = ok(h, &["import", "--in-place", arg, "--exclude", "Hidden/*"]);
    assert!(out.contains("(1 exclude(s) added)"), "{out}");
    assert!(
        out.contains(&line("Dropped", 1, "paths (excluded)")),
        "{out}"
    );
    assert_eq!(stored(), ["*.aae", "Hidden/*"]);

    let (out, _) = ok(h, &["import", "--in-place", arg, "--replace-excludes"]);
    assert!(out.contains("(excludes replaced)"), "{out}");
    assert!(out.contains(&line("Linked", 1, "files already")), "{out}");
    assert!(stored().is_empty());

    let out = eidetic(h, &["import", "--in-place", arg, "--exclude", "/abs"]);
    assert!(!out.status.success());
    assert!(
        text(&out.stderr).contains("\"/abs\""),
        "{}",
        text(&out.stderr)
    );
}

/// A root inside the library, a root holding the library, and roots nested
/// either way are refused, naming both paths, and nothing is registered.
#[test]
fn overlapping_roots_are_refused_naming_both_paths() {
    let home = scratch();
    let h = home.path();
    let library = h.join("library");
    jpeg(&library.join("inside/a.jpg"), 1);
    jpeg(&h.join("outer/inner/a.jpg"), 2);
    jpeg(&h.join("solo/sub/a.jpg"), 3);
    let refused = |dir: &Path, other: &Path| {
        let out = eidetic(h, &["import", "--in-place", dir.to_str().unwrap()]);
        let err = text(&out.stderr);
        assert!(!out.status.success(), "{} was accepted", dir.display());
        assert!(err.contains(&dir.display().to_string()), "{err}");
        assert!(err.contains(&other.display().to_string()), "{err}");
    };

    refused(&library.join("inside"), &library);
    refused(h, &library);
    ok(
        h,
        &[
            "import",
            "--in-place",
            h.join("outer/inner").to_str().unwrap(),
        ],
    );
    refused(&h.join("outer"), &h.join("outer/inner"));
    ok(
        h,
        &["import", "--in-place", h.join("solo").to_str().unwrap()],
    );
    refused(&h.join("solo/sub"), &h.join("solo"));
    let roots = stored_roots(h);
    assert_eq!(roots.len(), 2, "{roots:?}");
}

/// A summary line of `relink`, as it pads them.
fn relink_line(label: &str, n: usize) -> String {
    format!("{label:<14} {n:>6} files")
}

/// A reel project by hand, as `reel` saves one: a photo slot per asset,
/// each naming the file the asset was read from when it was planned.
fn write_project(dir: &Path, slots: &[(eidetic_core::AssetId, &Path)]) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let slots: Vec<serde_json::Value> = slots
        .iter()
        .map(|(asset, source)| {
            serde_json::json!({
                "asset": asset.to_string(),
                "source": source,
                "kind": "photo",
                "start": 0.0,
                "duration": 1.0,
                "score": 0.3,
                "pinned": false,
                "transition_in": "cut",
            })
        })
        .collect();
    let now = chrono::Utc::now();
    let project = serde_json::json!({
        "version": 1,
        "id": uuid::Uuid::new_v4().to_string(),
        "created": now,
        "modified": now,
        "prompt": "synthetic",
        "width": 320,
        "height": 180,
        "frame": "auto",
        "output": dir.join("reel.mp4"),
        "slots": slots,
    });
    let path = dir.join("reel.eidetic.json");
    std::fs::write(&path, serde_json::to_vec_pretty(&project).unwrap()).unwrap();
    path
}

/// A copy library relinked against a folder of its originals: matching
/// files are linked (one matching nothing is listed, not imported), a
/// second run changes nothing, a dry run deletes nothing, and
/// `--drop-copies` deletes the copies; `stats` and `verify` tell copied
/// from referenced. A reel project saved with the copies' paths then
/// edits (and, with ffmpeg, renders) from the originals, and once their
/// root is unplugged the relinked assets count offline.
#[test]
fn relink_switches_a_copy_library_and_projects_follow() {
    let home = scratch();
    let h = home.path();
    let incoming = h.join("incoming");
    for (name, seed) in [("a.jpg", 1), ("b.jpg", 2), ("c.jpg", 3)] {
        jpeg(&incoming.join(name), seed);
    }
    ok(h, &["import", incoming.to_str().unwrap()]);
    let copied: Vec<_> = ["a.jpg", "b.jpg", "c.jpg"]
        .iter()
        .map(|n| asset_of(h, &incoming.join(n)))
        .collect();
    let project = write_project(
        &h.join("proj"),
        &[
            (copied[0].id, copied[0].storage_path.as_path()),
            (copied[1].id, copied[1].storage_path.as_path()),
        ],
    );

    let originals = h.join("originals");
    std::fs::create_dir_all(originals.join("trip")).unwrap();
    for (name, to) in [
        ("a.jpg", "a.jpg"),
        ("b.jpg", "trip/b.jpg"),
        ("c.jpg", "c.jpg"),
    ] {
        std::fs::copy(incoming.join(name), originals.join(to)).unwrap();
    }
    jpeg(&originals.join("new.jpg"), 9);
    let arg = originals.to_str().unwrap();
    let before = tree(&originals);

    let out = eidetic(h, &["relink", arg, "--dry-run"]);
    assert!(!out.status.success(), "--dry-run needs --drop-copies");

    let (out, err) = ok(h, &["relink", arg]);
    assert!(out.contains(&format!("Root       {arg} (new)")), "{out}");
    assert!(out.contains(&relink_line("Linked", 3)), "{out}");
    assert!(out.contains(&relink_line("No match", 1)), "{out}");
    assert!(err.contains("NO MATCH  new.jpg"), "{err}");
    assert!(
        out.contains(&format!("eidetic import --in-place {arg}")),
        "{out}"
    );
    let (out, _) = ok(h, &["relink", arg]);
    assert!(out.contains(&relink_line("Linked", 0)), "{out}");
    assert!(out.contains(&relink_line("Already linked", 3)), "{out}");
    let (out, _) = ok(h, &["stats"]);
    assert!(out.contains("  relinkable      3"), "{out}");

    let (out, _) = ok(h, &["relink", arg, "--drop-copies", "--dry-run"]);
    assert!(out.contains("Would drop 3 copies"), "{out}");
    assert!(out.contains("nothing was deleted"), "{out}");
    assert!(copied.iter().all(|a| a.storage_path.is_file()));

    let (out, _) = ok(h, &["relink", arg, "--drop-copies"]);
    assert!(out.contains("Dropped 3 copies"), "{out}");
    for a in &copied {
        assert!(
            !a.storage_path.exists(),
            "{} kept",
            a.storage_path.display()
        );
        let now = fetch(h, a.id).unwrap();
        assert!(now.referenced);
        assert!(now.storage_path.starts_with(&originals));
    }
    assert_eq!(tree(&originals), before, "relink wrote inside the root");
    let (out, _) = ok(h, &["stats"]);
    assert!(out.contains("  copied          0\n"), "{out}");
    assert!(out.contains("  referenced      3\n"), "{out}");
    assert!(!out.contains("relinkable"), "{out}");
    let (out, _) = ok(h, &["verify"]);
    assert!(
        out.contains("Verifying 3 asset(s) (0 copied, 3 referenced)"),
        "{out}"
    );
    assert!(out.contains("  referenced 3 ok, 0 changed"), "{out}");
    assert!(
        out.contains("3 ok, 0 corrupt, 0 missing, 0 changed"),
        "{out}"
    );

    // The project still names the deleted copies; an edit points its slots
    // at the originals and saves them.
    let (_, err) = ok(h, &["reel", "edit", project.to_str().unwrap(), "--dry-run"]);
    assert!(err.contains("its original is now at"), "{err}");
    let saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&project).unwrap()).unwrap();
    let sources: Vec<PathBuf> = saved["slots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| PathBuf::from(s["source"].as_str().unwrap()))
        .collect();
    assert_eq!(
        sources,
        [originals.join("a.jpg"), originals.join("trip/b.jpg")]
    );

    if ffmpeg_present() {
        // A project still naming a dropped copy renders from the original.
        let project = write_project(
            &h.join("proj2"),
            &[
                (copied[0].id, copied[0].storage_path.as_path()),
                (copied[2].id, copied[2].storage_path.as_path()),
            ],
        );
        ok(
            h,
            &[
                "reel",
                "edit",
                project.to_str().unwrap(),
                "--engine",
                "ffmpeg",
            ],
        );
        assert!(h.join("proj2/reel.mp4").is_file());
    } else {
        eprintln!("skipping the render: ffmpeg is not installed");
    }
    assert_eq!(tree(&originals), before, "a render wrote inside the root");

    // Relinked assets are referenced like any other: with their root
    // unplugged, `stats` and `verify` count them offline by the one rule.
    assert_eq!(offline_count(h), (0, 0));
    std::fs::rename(&originals, h.join("unplugged")).unwrap();
    assert_eq!(offline_count(h), (3, 3));
}

/// `relink --drop-copies` exits 1 when an original holds other bytes and
/// its copy is kept; the dry run before it only warns that the original's
/// size or mtime changed.
#[test]
fn relink_exits_1_when_it_keeps_a_copy() {
    let home = scratch();
    let h = home.path();
    let incoming = h.join("incoming");
    jpeg(&incoming.join("a.jpg"), 5);
    ok(h, &["import", incoming.to_str().unwrap()]);
    let a = asset_of(h, &incoming.join("a.jpg"));
    let originals = h.join("originals");
    std::fs::create_dir_all(&originals).unwrap();
    let file = originals.join("a.jpg");
    std::fs::copy(incoming.join("a.jpg"), &file).unwrap();
    let arg = originals.to_str().unwrap();
    ok(h, &["relink", arg]);

    let mut bytes = std::fs::read(&file).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0xff;
    std::fs::write(&file, &bytes).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000))
        .unwrap();

    let (out, err) = ok(h, &["relink", arg, "--drop-copies", "--dry-run"]);
    assert!(err.contains(&format!("WOULD KEEP  {}", a.id)), "{err}");
    assert!(
        out.contains("Would keep 1 (original changed since linked)"),
        "{out}"
    );

    let out = eidetic(h, &["relink", arg, "--drop-copies"]);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(err.contains(&format!("KEPT    {}", a.id)), "{err}");
    assert!(text(&out.stdout).contains("Kept 1 (original differs)"));
    assert!(a.storage_path.is_file());
    assert!(!fetch(h, a.id).unwrap().referenced);
}

/// `verify` names a copy left beside a referenced asset (a relink stopped
/// between switching the asset and deleting its copy) as LEFTOVER, not an
/// orphan, and the next `relink --drop-copies` removes it.
#[test]
fn verify_reports_a_leftover_copy_and_relink_sweeps_it() {
    let home = scratch();
    let h = home.path();
    let incoming = h.join("incoming");
    jpeg(&incoming.join("a.jpg"), 4);
    ok(h, &["import", incoming.to_str().unwrap()]);
    let a = asset_of(h, &incoming.join("a.jpg"));
    let originals = h.join("originals");
    std::fs::create_dir_all(&originals).unwrap();
    std::fs::copy(incoming.join("a.jpg"), originals.join("a.jpg")).unwrap();
    let arg = originals.to_str().unwrap();
    ok(h, &["relink", arg]);

    // Switched as an interrupted drop leaves it, the copy still there.
    let file = originals.join("a.jpg");
    let stamp = eidetic_core::roots::stamp(&std::fs::metadata(&file).unwrap());
    let root = stored_roots(h)[0].id;
    let switched = with_db(h, |repo, _| async move {
        repo.roots()
            .switch_to_reference(
                a.id,
                &eidetic_db::NewLocation {
                    root,
                    rel: "a.jpg".into(),
                    size: stamp.0,
                    mtime_ns: stamp.1,
                },
                &file,
            )
            .await
            .unwrap()
    });
    assert!(switched);
    let out = eidetic(h, &["verify"]);
    let err = text(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(
        err.contains(&format!(
            "LEFTOVER {} (copy of referenced asset {}; `eidetic relink {arg} --drop-copies`",
            a.storage_path.display(),
            a.id
        )),
        "{err}"
    );
    assert!(!err.contains("ORPHAN"), "{err}");
    let out = text(&out.stdout);
    assert!(out.contains("1 leftover copy file(s)"), "{out}");
    assert!(out.contains("0 orphan file(s)"), "{out}");

    let (out, _) = ok(h, &["relink", arg, "--drop-copies"]);
    assert!(out.contains("Dropped 1 copies"), "{out}");
    assert!(!a.storage_path.exists());
    let (_, err) = ok(h, &["verify"]);
    assert!(!err.contains("LEFTOVER"), "{err}");
}
