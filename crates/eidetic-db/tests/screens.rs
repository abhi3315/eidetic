//! The local screen's verdicts (migration 017) against a real temporary
//! SQLite database: storing and reading verdicts, the backlog by model
//! digest, the cascade on `rm`, and the private rule with unknown flags.

use eidetic_core::screen::{Flag, Screen, Verdict};
use eidetic_core::{AssetId, Config};
use eidetic_db::{AssetsRepo, InsertOutcome, NewAsset};
use std::path::PathBuf;

const DIGEST: &str = "sha256:aaaa";

async fn library() -> (tempfile::TempDir, AssetsRepo) {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = Config {
        database_path: dir.path().join("eidetic.db"),
        paths: eidetic_core::Paths {
            library_dir: dir.path().join("library"),
            models_cache: dir.path().join("models"),
            cache_dir: dir.path().join("cache"),
        },
    };
    let repo = AssetsRepo::new(eidetic_db::connect(&config).await.expect("connect"));
    (dir, repo)
}

async fn insert(repo: &AssetsRepo, n: u8, mime: &str) -> AssetId {
    let a = NewAsset {
        hash: format!("{n:02x}").repeat(32),
        original_filename: format!("f{n}"),
        storage_path: PathBuf::from(format!("/library/f{n}")),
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
        thumbnails_generated: true,
        duration_secs: mime.starts_with("video/").then_some(10.0),
        video_codec: None,
        pixel_width: None,
        pixel_height: None,
    };
    match repo.insert_asset(a).await.expect("insert") {
        InsertOutcome::Inserted(id) => id,
        InsertOutcome::Existing(_) => panic!("fresh database"),
    }
}

fn verdict(score: u8, flags: &[Flag], reason: &str) -> Verdict {
    Verdict {
        screen: Screen {
            score,
            flags: flags.to_vec(),
        },
        reason: reason.into(),
    }
}

#[tokio::test]
async fn a_stored_verdict_reads_back_and_a_new_one_replaces_it() {
    let (_dir, repo) = library().await;
    let a = insert(&repo, 1, "image/jpeg").await;
    let b = insert(&repo, 2, "video/mp4").await;
    let screens = repo.screens();
    let v = verdict(2, &[Flag::Receipt], "a till receipt on a table");
    screens.store(a, &v, "gemma4:12b", DIGEST).await.unwrap();

    let got = screens.fetch(&[a, b]).await.unwrap();
    assert_eq!(got.len(), 1, "b is unscreened");
    assert_eq!(got[&a], v);

    let again = verdict(8, &[], "a beach at dusk");
    screens
        .store(a, &again, "gemma4:12b", "sha256:bbbb")
        .await
        .unwrap();
    assert_eq!(screens.fetch(&[a]).await.unwrap()[&a], again);
}

#[tokio::test]
async fn the_backlog_skips_what_this_digest_screened() {
    let (_dir, repo) = library().await;
    let a = insert(&repo, 1, "image/jpeg").await;
    let b = insert(&repo, 2, "video/mp4").await;
    let c = insert(&repo, 3, "image/png").await;
    let _other = insert(&repo, 4, "application/pdf").await;
    let screens = repo.screens();
    screens
        .store(a, &verdict(7, &[], "fine"), "m", DIGEST)
        .await
        .unwrap();
    screens
        .store(b, &verdict(7, &[], "fine"), "m", "sha256:older")
        .await
        .unwrap();

    let backlog: Vec<AssetId> = screens
        .backlog(DIGEST)
        .await
        .unwrap()
        .into_iter()
        .map(|i| i.id)
        .collect();
    let mut want = vec![b, c];
    want.sort_by_key(|id| id.to_string());
    assert_eq!(backlog, want, "b was screened by another digest; c never");
    assert_eq!(screens.count_screened(DIGEST).await.unwrap(), 1);
    let item = screens
        .backlog(DIGEST)
        .await
        .unwrap()
        .into_iter()
        .find(|i| i.id == b)
        .unwrap();
    assert!(item.is_video());
    assert_eq!(item.duration_secs, Some(10.0));
}

#[tokio::test]
async fn removing_an_asset_removes_its_verdict() {
    let (_dir, repo) = library().await;
    let a = insert(&repo, 1, "image/jpeg").await;
    repo.screens()
        .store(a, &verdict(1, &[Flag::Nudity], "x"), "m", DIGEST)
        .await
        .unwrap();
    assert!(repo.delete_asset(a).await.unwrap());
    assert!(repo.screens().fetch(&[a]).await.unwrap().is_empty());
    assert!(repo.screens().private_ids().await.unwrap().is_empty());
}

#[tokio::test]
async fn private_ids_follow_the_core_rule_and_unknown_flags_count() {
    let (dir, repo) = library().await;
    let private = insert(&repo, 1, "image/jpeg").await;
    let junk = insert(&repo, 2, "image/jpeg").await;
    let clean = insert(&repo, 3, "image/jpeg").await;
    let unknown = insert(&repo, 4, "image/jpeg").await;
    let screens = repo.screens();
    screens
        .store(private, &verdict(6, &[Flag::Id], "an id card"), "m", DIGEST)
        .await
        .unwrap();
    screens
        .store(
            junk,
            &verdict(2, &[Flag::Screenshot], "a phone screen"),
            "m",
            DIGEST,
        )
        .await
        .unwrap();
    screens
        .store(clean, &verdict(9, &[], "a lake"), "m", DIGEST)
        .await
        .unwrap();
    // A slug written by a newer build, through the database directly.
    let pool = sqlx::SqlitePool::connect(&format!(
        "sqlite://{}",
        dir.path().join("eidetic.db").display()
    ))
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO screens (asset_id, score, flags, reason, model, digest) \
         VALUES (?, 8, '[\"selfie-with-id\"]', 'r', 'm', ?)",
    )
    .bind(unknown.to_string())
    .bind(DIGEST)
    .execute(&pool)
    .await
    .unwrap();

    let ids = screens.private_ids().await.unwrap();
    assert_eq!(ids, [private, unknown].into_iter().collect());
    let read = screens.fetch(&[unknown]).await.unwrap();
    assert_eq!(read[&unknown].screen.flags, [Flag::Unrecognised]);

    // Only a flags value that is not a list of strings is corrupt.
    sqlx::query("UPDATE screens SET flags = '{\"no\":1}' WHERE asset_id = ?")
        .bind(clean.to_string())
        .execute(&pool)
        .await
        .unwrap();
    assert!(matches!(
        screens.fetch(&[clean]).await,
        Err(eidetic_db::Error::CorruptRow {
            table: "screens",
            ..
        })
    ));
}
