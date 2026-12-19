//! Video camera metadata: read from the container tags at import, and
//! backfilled onto videos imported before the tags were read. Each test
//! skips (with a note) where ffmpeg isn't installed.

use eidetic_core::{AssetId, Config, Paths};
use eidetic_db::{AssetsRepo, InsertOutcome, NewAsset};
use eidetic_ingest::origin::{self, Evidence, Origin};
use eidetic_ingest::{CameraBackfill, ImportOutcome, import_file, subprocess, video};
use std::path::{Path, PathBuf};
use std::process::Command;

mod common;
use std::time::Duration;

async fn fixture() -> (AssetsRepo, Paths, tempfile::TempDir) {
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
    (AssetsRepo::new(pool), config.paths, tmp)
}

/// A half-second grey clip of `size` at `path`, with `metadata` written as
/// container tags (QuickTime keys need `use_metadata_tags` on a .mov).
/// `None` without ffmpeg.
fn clip(path: &Path, size: &str, metadata: &[&str]) -> Option<PathBuf> {
    let (Some(ffmpeg), Some(_)) = (video::ffmpeg(), video::ffprobe()) else {
        eprintln!("skipping: ffmpeg/ffprobe not installed");
        return None;
    };
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg(format!("color=c=gray:s={size}:r=10:d=0.5"))
        .args(["-pix_fmt", "yuv420p"]);
    if !metadata.is_empty() {
        cmd.args(["-movflags", "use_metadata_tags"]);
    }
    for m in metadata {
        cmd.args(["-metadata", m]);
    }
    subprocess::run(cmd.arg(path), path, Duration::from_secs(60)).expect("ffmpeg makes the clip");
    Some(path.to_path_buf())
}

const IPHONE: [&str; 2] = [
    "com.apple.quicktime.make=Apple",
    "com.apple.quicktime.model=iPhone 15 Pro",
];

fn imported(outcome: ImportOutcome) -> AssetId {
    match outcome {
        ImportOutcome::Imported(id) => id,
        other => panic!("not imported: {other:?}"),
    }
}

#[tokio::test]
async fn a_tagged_mov_imports_with_its_make_and_model() {
    let (repo, paths, tmp) = fixture().await;
    let Some(src) = clip(&tmp.path().join("IMG_0001.MOV"), "320x240", &IPHONE) else {
        return;
    };
    let id = imported(import_file(&src, &repo, &paths, None).await);
    let detail = repo.fetch_by_id(id).await.unwrap().expect("row");
    assert_eq!(detail.camera_make.as_deref(), Some("Apple"));
    assert_eq!(detail.camera_model.as_deref(), Some("iPhone 15 Pro"));
    let raw = detail.exif_raw.expect("container tags kept");
    assert_eq!(raw["com.apple.quicktime.make"], "Apple", "{raw}");
    assert_eq!(raw["com.apple.quicktime.model"], "iPhone 15 Pro", "{raw}");
}

#[tokio::test]
async fn an_untagged_720p_clip_with_a_uuid_name_is_received() {
    let (repo, paths, tmp) = fixture().await;
    let name = "3f2504e0-4f89-11d3-9a0c-0305e82c3301.mp4";
    let Some(src) = clip(&tmp.path().join(name), "1280x720", &[]) else {
        return;
    };
    let id = imported(import_file(&src, &repo, &paths, None).await);
    let facts = repo.fetch_origin_facts(&[id]).await.unwrap();
    let row = &facts[&id];
    assert_eq!(row.camera_make, None);
    assert_eq!((row.pixel_width, row.pixel_height), (Some(1280), Some(720)));
    let verdict = origin::judge(row);
    assert_eq!(verdict.origin, Origin::Received);
    assert_eq!(verdict.evidence, Evidence::UuidFilename);
}

/// A video row as an import before container tags were read left it: no
/// make, no model, and an empty `exif_raw`.
fn old_asset(n: u8, path: &Path, duration: Option<f64>) -> NewAsset {
    NewAsset {
        hash: format!("{n:02x}").repeat(32),
        original_filename: path.file_name().unwrap().to_string_lossy().into_owned(),
        storage_path: path.to_path_buf(),
        file_size: 1,
        mime_type: Some("video/quicktime".into()),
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
        duration_secs: duration,
        video_codec: None,
        pixel_width: None,
        pixel_height: None,
    }
}

async fn insert(repo: &AssetsRepo, asset: NewAsset) -> AssetId {
    match repo.insert_asset(asset).await.expect("insert") {
        InsertOutcome::Inserted(id) => id,
        InsertOutcome::Existing(_) => panic!("fresh database"),
    }
}

#[tokio::test]
async fn the_backfill_fills_make_on_an_existing_database_and_reports_counts() {
    let (repo, _paths, tmp) = fixture().await;
    let Some(tagged) = clip(&tmp.path().join("IMG_0002.MOV"), "320x240", &IPHONE) else {
        return;
    };
    let plain = clip(&tmp.path().join("clip.mp4"), "320x240", &[]).expect("ffmpeg");
    let corrupt = tmp.path().join("broken.mov");
    std::fs::write(&corrupt, b"not a video at all").unwrap();
    let gone = tmp.path().join("offline").join("VID.mov");

    // The stored duration must survive: the backfill fills, never clobbers.
    let tagged_id = insert(&repo, old_asset(1, &tagged, Some(99.0))).await;
    let plain_id = insert(&repo, old_asset(2, &plain, None)).await;
    insert(&repo, old_asset(3, &corrupt, None)).await;
    insert(&repo, old_asset(4, &gone, None)).await;
    // Neither a photo without EXIF (stored as `{}`) nor a video that
    // already has a make is in the backlog.
    let screenshot = NewAsset {
        mime_type: Some("image/png".into()),
        ..old_asset(5, &tmp.path().join("shot.png"), None)
    };
    insert(&repo, screenshot).await;
    let made = NewAsset {
        camera_make: Some("Apple".into()),
        ..old_asset(6, &tmp.path().join("IMG_0003.MOV"), None)
    };
    insert(&repo, made).await;
    assert_eq!(repo.fetch_video_camera_backlog().await.unwrap().len(), 4);

    let first = eidetic_ingest::backfill_video_camera(&repo)
        .await
        .expect("backfill")
        .expect("ffprobe present");
    assert_eq!(
        first,
        CameraBackfill {
            filled: 1,
            no_make: 1,
            missing: 1,
            offline: 0,
            unreadable: 1,
        }
    );
    let detail = repo.fetch_by_id(tagged_id).await.unwrap().unwrap();
    assert_eq!(detail.camera_make.as_deref(), Some("Apple"));
    assert_eq!(detail.camera_model.as_deref(), Some("iPhone 15 Pro"));
    assert_eq!(detail.duration_secs, Some(99.0), "a stored value is kept");
    assert_eq!(
        (detail.pixel_width, detail.pixel_height),
        (Some(320), Some(240))
    );
    assert!(detail.exif_raw.unwrap()["com.apple.quicktime.make"] == "Apple");
    let plain_row = repo.fetch_by_id(plain_id).await.unwrap().unwrap();
    assert_eq!(plain_row.camera_make, None);
    assert!(
        plain_row.duration_secs.is_some(),
        "a missing value is filled"
    );

    // Resumable and idempotent: the probed rows leave the backlog; the
    // missing and the unreadable file stay listed for the next run.
    let second = eidetic_ingest::backfill_video_camera(&repo)
        .await
        .expect("backfill")
        .expect("ffprobe present");
    assert_eq!(
        second,
        CameraBackfill {
            filled: 0,
            no_make: 0,
            missing: 1,
            offline: 0,
            unreadable: 1,
        }
    );
    let left: Vec<PathBuf> = repo
        .fetch_video_camera_backlog()
        .await
        .unwrap()
        .into_iter()
        .map(|(_, p)| p)
        .collect();
    assert_eq!(left.len(), 2, "{left:?}");
    assert!(left.contains(&corrupt) && left.contains(&gone), "{left:?}");
}

/// A video referenced in place is probed where its original is, and one
/// whose root is not available is counted offline and stays listed.
#[tokio::test]
async fn the_backfill_reads_referenced_videos_and_skips_offline_ones() {
    let tmp = tempfile::tempdir().unwrap();
    let (config, repo, pool) = common::library(tmp.path()).await;
    let (here, gone) = (tmp.path().join("here"), tmp.path().join("gone"));
    if !common::video(&here.join("a.mov")) {
        return;
    }
    assert!(common::video(&gone.join("b.mp4")));
    for root in [&here, &gone] {
        common::import_in_place(&config, &repo, root, eidetic_db::ExcludeChange::Keep).await;
    }
    // As an import before container tags were read left them.
    sqlx::query("UPDATE assets SET camera_make = NULL, exif_raw = NULL")
        .execute(&pool)
        .await
        .unwrap();
    std::fs::remove_dir_all(&gone).unwrap();
    assert_eq!(repo.fetch_video_camera_backlog().await.unwrap().len(), 2);

    let counts = eidetic_ingest::backfill_video_camera(&repo)
        .await
        .expect("backfill")
        .expect("ffprobe present");
    assert_eq!(
        counts,
        CameraBackfill {
            filled: 0,
            no_make: 1,
            missing: 0,
            offline: 1,
            unreadable: 0,
        }
    );
    let left = repo.fetch_video_camera_backlog().await.unwrap();
    assert_eq!(left.len(), 1, "{left:?}");
    assert!(left[0].1.ends_with("b.mp4"), "{left:?}");
}
