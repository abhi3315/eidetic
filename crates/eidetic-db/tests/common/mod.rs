//! Shared fixtures for the in-place import and rescan tests: a library in
//! one directory, a root in another, and real media files written into it.

#![allow(dead_code)]

use eidetic_core::{Config, Paths};
use eidetic_db::{AssetsRepo, ExcludeChange, Root};
use eidetic_ingest::{RescanSummary, register_root, rescan_root};
use image::{ImageBuffer, ImageFormat, Rgb};
use sqlx::SqlitePool;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// A library under `base/eidetic` (library, cache, models and database
/// all there), so any root elsewhere under `base` is allowed.
pub async fn library(base: &Path) -> (Config, AssetsRepo, SqlitePool) {
    let home = base.join("eidetic");
    let config = Config {
        database_path: home.join("eidetic.db"),
        paths: Paths {
            library_dir: home.join("library"),
            models_cache: home.join("models"),
            cache_dir: home.join("cache"),
        },
    };
    std::fs::create_dir_all(&home).unwrap();
    let pool = eidetic_db::connect(&config).await.expect("connect");
    (config, AssetsRepo::new(pool.clone()), pool)
}

/// A real JPEG whose pixels (and so hash) depend on `seed`.
pub fn jpeg(path: &Path, seed: u8) {
    image_file(path, seed, 64, 48, ImageFormat::Jpeg);
}

pub fn png(path: &Path, seed: u8) {
    image_file(path, seed, 40, 30, ImageFormat::Png);
}

pub fn image_file(path: &Path, seed: u8, w: u32, h: u32, format: ImageFormat) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let img: ImageBuffer<Rgb<u8>, Vec<u8>> = ImageBuffer::from_fn(w, h, |x, y| {
        Rgb([
            (x as u8).wrapping_mul(3).wrapping_add(seed),
            (y as u8).wrapping_mul(5).wrapping_add(seed.wrapping_mul(7)),
            seed,
        ])
    });
    img.save_with_format(path, format).unwrap();
}

/// A short lavfi test clip, when ffmpeg is installed.
pub fn video(path: &Path) -> bool {
    let Some(ffmpeg) = eidetic_ingest::video::ffmpeg() else {
        return false;
    };
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let ok = std::process::Command::new(ffmpeg)
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=160x90:rate=15",
            "-t",
            "1",
            "-pix_fmt",
            "yuv420p",
        ])
        .arg(path)
        .status()
        .expect("run ffmpeg")
        .success();
    assert!(ok, "ffmpeg failed to write {}", path.display());
    true
}

/// Register `dir` as a root (with `change` to its excludes) and scan it,
/// as `eidetic import --in-place` does.
pub async fn import_in_place(
    config: &Config,
    repo: &AssetsRepo,
    dir: &Path,
    change: ExcludeChange,
) -> (Root, RescanSummary) {
    let (root, _) = register_root(dir, change, config, &repo.roots())
        .await
        .expect("register root");
    let summary = rescan_root(&root, repo, &config.paths, None)
        .await
        .expect("rescan");
    (root, summary)
}

/// Rescan the registered root `root` (looked up again, so its excludes are
/// the stored ones).
pub async fn rescan(config: &Config, repo: &AssetsRepo, root: &Root) -> RescanSummary {
    let root = repo
        .roots()
        .list_roots()
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.id == root.id)
        .expect("root still registered");
    rescan_root(&root, repo, &config.paths, None)
        .await
        .expect("rescan")
}

/// Every file under `dir`: its length, mtime and bytes, by relative path.
pub fn tree(dir: &Path) -> BTreeMap<PathBuf, (u64, std::time::SystemTime, Vec<u8>)> {
    walkdir::WalkDir::new(dir)
        .follow_links(false)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| !e.file_type().is_dir())
        .map(|e| {
            let md = std::fs::symlink_metadata(e.path()).unwrap();
            let bytes = if e.file_type().is_file() {
                std::fs::read(e.path()).unwrap()
            } else {
                Vec::new()
            };
            (
                e.path().strip_prefix(dir).unwrap().to_path_buf(),
                (md.len(), md.modified().unwrap(), bytes),
            )
        })
        .collect()
}

/// `(rel_path, asset_id, missing)` for every location, sorted.
pub async fn locations(pool: &SqlitePool) -> Vec<(String, String, bool)> {
    sqlx::query_as(
        "SELECT rel_path, asset_id, missing_since IS NOT NULL FROM asset_locations \
         ORDER BY rel_path",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

/// Every row of `assets` and `asset_locations`, as text, for "nothing
/// changed" checks.
pub async fn dump(pool: &SqlitePool) -> (Vec<String>, Vec<String>) {
    let rows = |sql: &'static str| async move {
        sqlx::query_as::<_, (String,)>(sql)
            .fetch_all(pool)
            .await
            .unwrap()
            .into_iter()
            .map(|(r,)| r)
            .collect::<Vec<_>>()
    };
    (
        rows(
            "SELECT quote(id) || quote(hash) || quote(storage_path) || quote(storage_mode) \
             FROM assets ORDER BY id",
        )
        .await,
        rows(
            "SELECT quote(root_id) || quote(rel_path) || quote(asset_id) || quote(size) \
               || quote(mtime_ns) || quote(last_seen) || quote(missing_since) \
             FROM asset_locations ORDER BY root_id, rel_path",
        )
        .await,
    )
}

/// The asset holding `path`'s bytes.
pub async fn asset_of(repo: &AssetsRepo, path: &Path) -> eidetic_core::AssetId {
    let hash = eidetic_ingest::hash_file(path).unwrap().to_string();
    repo.find_by_hash(&hash)
        .await
        .unwrap()
        .unwrap_or_else(|| panic!("no asset for {}", path.display()))
}
