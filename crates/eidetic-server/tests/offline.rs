//! Originals referenced in place (ADR-0016): the routes that open an
//! original serve the file a present location names, and answer 503
//! `offline: …` when none can be read, never another file's bytes.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::TimeZone;
use eidetic_core::{AssetId, Config, Paths};
use eidetic_db::{AssetsRepo, ExcludeChange, InsertOutcome, NewAsset, NewLocation, Root};
use http_body_util::BodyExt;
use std::path::{Path, PathBuf};
use tower::ServiceExt;

struct Fixture {
    router: eidetic_server::TestRouter,
    repo: AssetsRepo,
    tmp: tempfile::TempDir,
}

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
    let router = eidetic_server::test_router(
        AssetsRepo::new(pool.clone()),
        eidetic_db::FacesRepo::new(pool.clone()),
        config.paths.library_dir.clone(),
    );
    Fixture {
        router,
        repo: AssetsRepo::new(pool),
        tmp,
    }
}

impl Fixture {
    /// A registered root at `<tmp>/<name>`, made with one placeholder file so
    /// it reads as mounted.
    async fn root(&self, name: &str) -> Root {
        let dir = self.tmp.path().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".keep"), b"").unwrap();
        let dir = std::fs::canonicalize(dir).unwrap();
        self.repo
            .roots()
            .upsert_root(&dir, ExcludeChange::Keep)
            .await
            .unwrap()
            .0
    }

    async fn get(&self, uri: &str) -> (StatusCode, Vec<u8>) {
        let response = self
            .router
            .clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, body.to_vec())
    }
}

fn new_asset(name: &str, storage_path: PathBuf, size: u64, hash_byte: u8) -> NewAsset {
    NewAsset {
        hash: format!("{hash_byte:02x}").repeat(32),
        original_filename: name.to_string(),
        storage_path,
        file_size: size,
        mime_type: Some("image/jpeg".to_string()),
        date_taken: Some(chrono::Utc.with_ymd_and_hms(2024, 3, 15, 12, 0, 0).unwrap()),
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

fn location(root: &Root, rel: &str) -> NewLocation {
    let md = std::fs::symlink_metadata(root.path.join(rel)).unwrap();
    let (size, mtime_ns) = eidetic_core::roots::stamp(&md);
    NewLocation {
        root: root.id,
        rel: rel.to_string(),
        size,
        mtime_ns,
    }
}

/// Write `bytes` at `rel` in `root` and record them as a referenced asset
/// (or as another location of the asset that already has `hash_byte`).
async fn reference(
    repo: &AssetsRepo,
    root: &Root,
    rel: &str,
    bytes: &[u8],
    hash_byte: u8,
) -> AssetId {
    let file = root.path.join(rel);
    std::fs::write(&file, bytes).unwrap();
    let asset = new_asset(rel, file, bytes.len() as u64, hash_byte);
    match repo
        .insert_referenced(asset, &location(root, rel))
        .await
        .unwrap()
    {
        InsertOutcome::Inserted(id) | InsertOutcome::Existing(id) => id,
    }
}

fn text(body: &[u8]) -> String {
    String::from_utf8_lossy(body).into_owned()
}

fn unmount(root: &Root) -> PathBuf {
    let away = root.path.with_extension("away");
    std::fs::rename(&root.path, &away).unwrap();
    away
}

#[tokio::test]
async fn an_unmounted_root_makes_raw_and_webdav_answer_offline_naming_it() {
    let f = fixture().await;
    let root = f.root("photos").await;
    let id = reference(&f.repo, &root, "a.jpg", b"jpeg bytes", 0x01).await;

    let (status, body) = f.get(&format!("/assets/{id}/raw")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"jpeg bytes");

    unmount(&root);
    let root_name = root.path.display().to_string();
    for uri in [
        format!("/assets/{id}/raw"),
        "/dav/2024/03/a.jpg".to_string(),
    ] {
        let (status, body) = f.get(&uri).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{uri}");
        let body = text(&body);
        assert!(body.starts_with("offline:"), "{uri}: {body}");
        assert!(body.contains(&root_name), "{uri}: {body}");
    }
}

#[tokio::test]
async fn an_edited_file_is_not_served_under_the_old_id() {
    let f = fixture().await;
    let root = f.root("photos").await;
    let old = reference(&f.repo, &root, "a.jpg", b"old bytes", 0x02).await;

    // Edited, no rescan yet: the file no longer matches what was hashed.
    std::fs::write(root.path.join("a.jpg"), b"new, longer bytes").unwrap();
    let (status, body) = f.get(&format!("/assets/{old}/raw")).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(text(&body).contains("changed"), "{}", text(&body));

    // What a rescan records: the path now holds the new bytes' asset.
    let new = match f
        .repo
        .insert_referenced(
            new_asset("a.jpg", root.path.join("a.jpg"), 17, 0x03),
            &location(&root, "a.jpg"),
        )
        .await
        .unwrap()
    {
        InsertOutcome::Inserted(id) => id,
        InsertOutcome::Existing(_) => panic!("new bytes are a new asset"),
    };
    let (status, body) = f.get(&format!("/assets/{old}/raw")).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(text(&body).contains("no known location"), "{}", text(&body));
    let (status, body) = f.get(&format!("/assets/{new}/raw")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"new, longer bytes");
}

#[cfg(unix)]
#[tokio::test]
async fn a_location_swapped_for_a_symlink_is_never_followed() {
    let f = fixture().await;
    let root = f.root("photos").await;
    let id = reference(&f.repo, &root, "a.jpg", b"original", 0x04).await;

    let outside = f.tmp.path().join("secret.txt");
    std::fs::write(&outside, b"not yours").unwrap();
    let file = root.path.join("a.jpg");
    std::fs::remove_file(&file).unwrap();
    std::os::unix::fs::symlink(&outside, &file).unwrap();

    let (status, body) = f.get(&format!("/assets/{id}/raw")).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(text(&body).starts_with("offline:"));
    assert!(!text(&body).contains("not yours"));
}

#[tokio::test]
async fn the_same_bytes_in_another_mounted_root_are_served() {
    let f = fixture().await;
    let a = f.root("a").await;
    let b = f.root("b").await;
    let id = reference(&f.repo, &a, "x.jpg", b"shared", 0x05).await;
    assert_eq!(reference(&f.repo, &b, "y.jpg", b"shared", 0x05).await, id);

    unmount(&a);
    let (status, body) = f.get(&format!("/assets/{id}/raw")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"shared");
}

#[tokio::test]
async fn the_grid_and_detail_page_mark_offline_assets() {
    let f = fixture().await;
    let root = f.root("photos").await;
    let id = reference(&f.repo, &root, "a.jpg", b"jpeg", 0x06).await;

    let (_, home) = f.get("/").await;
    assert!(!text(&home).contains("class=\"offline-badge\""));

    unmount(&root);
    let (status, home) = f.get("/").await;
    assert_eq!(status, StatusCode::OK);
    assert!(text(&home).contains("class=\"offline-badge\""));
    let (status, detail) = f.get(&format!("/assets/{id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(text(&detail).contains("class=\"offline-notice\""));
}

#[tokio::test]
async fn a_copy_asset_is_served_whatever_the_roots_do() {
    let f = fixture().await;
    let root = f.root("photos").await;
    reference(&f.repo, &root, "a.jpg", b"referenced", 0x07).await;
    unmount(&root);

    let library = f.tmp.path().join("library");
    std::fs::create_dir_all(&library).unwrap();
    let stored: &Path = &library.join("copy.jpg");
    std::fs::write(stored, b"copied").unwrap();
    let id = match f
        .repo
        .insert_asset(new_asset("copy.jpg", stored.to_path_buf(), 6, 0x08))
        .await
        .unwrap()
    {
        InsertOutcome::Inserted(id) | InsertOutcome::Existing(id) => id,
    };
    let (status, body) = f.get(&format!("/assets/{id}/raw")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"copied");
}
