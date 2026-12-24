//! `eidetic rescan` (ADR-0016 decision 4): what a pass over a root trusts,
//! re-hashes, imports, follows and marks offline.

mod common;

use common::{asset_of, dump, import_in_place, jpeg, library, locations, rescan, tree};
use eidetic_core::AssetId;
use eidetic_core::roots::Pattern;
use eidetic_db::{AssetsRepo, ExcludeChange, NewFace, Original, SearchFilters, Why};
use eidetic_ingest::RescanSummary;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Where `id`'s original would be read now.
async fn original(repo: &AssetsRepo, id: AssetId) -> Original {
    let roots = repo.roots();
    let snap = roots.snapshot().await.unwrap();
    roots
        .originals(&[id], &snap)
        .await
        .unwrap()
        .remove(&id)
        .expect("asset exists")
}

fn offline_why(o: &Original) -> Option<Why> {
    match o {
        Original::Path(_) => None,
        Original::Offline(off) => Some(off.why),
    }
}

async fn is_offline(repo: &AssetsRepo, id: AssetId) -> bool {
    let roots = repo.roots();
    let snap = roots.snapshot().await.unwrap();
    roots.offline_ids(&snap).await.unwrap().contains(&id)
}

/// No file was hashed: every path was trusted by its size and mtime.
fn hashed_nothing(s: &RescanSummary, n: u32) {
    assert_eq!(
        (s.trusted, s.rehashed, s.imported, s.linked, s.edited),
        (n, 0, 0, 0, 0),
        "{s:?}"
    );
}

/// Rewrite `path` with other pixels and a size and mtime of its own.
fn edit(path: &Path, seed: u8) {
    common::image_file(path, seed, 80, 60, image::ImageFormat::Jpeg);
    let f = std::fs::File::options().write(true).open(path).unwrap();
    f.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000))
        .unwrap();
}

#[tokio::test]
async fn an_unchanged_root_is_trusted_without_hashing() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("photos");
    for i in 0..20u8 {
        jpeg(&dir.join(format!("d{}/img_{i}.jpg", i % 3)), i);
    }
    let (config, repo, pool) = library(tmp.path()).await;
    let (root, first) = import_in_place(&config, &repo, &dir, ExcludeChange::Keep).await;
    assert_eq!(first.imported, 20);
    let rows = dump(&pool).await.0;

    let again = rescan(&config, &repo, &root).await;
    hashed_nothing(&again, 20);
    assert_eq!(
        (again.moved, again.gone, again.missing, again.offline),
        (0, 0, 0, 0)
    );
    assert_eq!(dump(&pool).await.0, rows);
}

#[tokio::test]
async fn a_renamed_or_moved_file_keeps_its_asset_and_what_hangs_off_it() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("photos");
    jpeg(&dir.join("a.jpg"), 1);
    jpeg(&dir.join("b.jpg"), 2);
    let (config, repo, pool) = library(tmp.path()).await;
    let (root, _) = import_in_place(&config, &repo, &dir, ExcludeChange::Keep).await;
    let a = asset_of(&repo, &dir.join("a.jpg")).await;
    repo.store_embedding(a, &[1.0, 0.0], "m").await.unwrap();
    let faces = eidetic_db::FacesRepo::new(pool.clone());
    faces
        .record_detection(
            a,
            &[NewFace {
                asset_id: a,
                bbox: (1.0, 1.0, 10.0, 10.0),
                landmarks: [(2.0, 2.0); 5],
                score: 0.9,
                embedding: vec![0.5; 4],
                ts_secs: None,
            }],
            "det",
            "emb",
        )
        .await
        .unwrap();

    std::fs::create_dir_all(dir.join("sorted")).unwrap();
    std::fs::rename(dir.join("a.jpg"), dir.join("sorted/renamed.jpg")).unwrap();
    let s = rescan(&config, &repo, &root).await;
    assert_eq!(
        (s.moved, s.linked, s.imported, s.gone, s.missing),
        (1, 0, 0, 0, 0),
        "{s:?}"
    );
    assert_eq!(asset_of(&repo, &dir.join("sorted/renamed.jpg")).await, a);
    let detail = repo.fetch_by_id(a).await.unwrap().unwrap();
    assert_eq!(detail.storage_path, root.path.join("sorted/renamed.jpg"));
    let rels: Vec<String> = locations(&pool)
        .await
        .into_iter()
        .filter(|l| l.1 == a.to_string())
        .map(|l| l.0)
        .collect();
    assert_eq!(rels, vec!["sorted/renamed.jpg".to_string()]);
    let (emb,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM embeddings WHERE asset_id = ?")
        .bind(a.to_string())
        .fetch_one(&pool)
        .await
        .unwrap();
    let (face,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM faces WHERE asset_id = ?")
        .bind(a.to_string())
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!((emb, face), (1, 1));
    assert!(matches!(original(&repo, a).await, Original::Path(p) if p == detail.storage_path));
}

#[tokio::test]
async fn one_copy_of_a_duplicate_deleted_is_gone_and_the_asset_stays_present() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("photos");
    jpeg(&dir.join("a.jpg"), 3);
    std::fs::create_dir_all(dir.join("z")).unwrap();
    std::fs::copy(dir.join("a.jpg"), dir.join("z/a.jpg")).unwrap();
    let (config, repo, pool) = library(tmp.path()).await;
    let (root, _) = import_in_place(&config, &repo, &dir, ExcludeChange::Keep).await;
    let a = asset_of(&repo, &dir.join("a.jpg")).await;

    std::fs::remove_file(dir.join("a.jpg")).unwrap();
    let s = rescan(&config, &repo, &root).await;
    assert_eq!(
        (s.gone, s.moved, s.missing, s.offline),
        (1, 0, 0, 0),
        "{s:?}"
    );
    assert_eq!(locations(&pool).await.len(), 1);
    assert!(!is_offline(&repo, a).await);
    assert!(
        matches!(original(&repo, a).await, Original::Path(p) if p == root.path.join("z/a.jpg"))
    );
    assert_eq!(
        repo.fetch_by_id(a).await.unwrap().unwrap().storage_path,
        root.path.join("z/a.jpg")
    );
}

#[tokio::test]
async fn one_new_path_moves_one_vanished_path_and_the_others_are_gone() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("photos");
    jpeg(&dir.join("a.jpg"), 3);
    std::fs::copy(dir.join("a.jpg"), dir.join("b.jpg")).unwrap();
    let (config, repo, pool) = library(tmp.path()).await;
    let (root, _) = import_in_place(&config, &repo, &dir, ExcludeChange::Keep).await;
    let a = asset_of(&repo, &dir.join("a.jpg")).await;

    std::fs::rename(dir.join("a.jpg"), dir.join("c.jpg")).unwrap();
    std::fs::remove_file(dir.join("b.jpg")).unwrap();
    let s = rescan(&config, &repo, &root).await;
    assert_eq!(
        (s.moved, s.gone, s.linked, s.missing, s.offline),
        (1, 1, 0, 0, 0),
        "{s:?}"
    );
    assert_eq!(
        locations(&pool).await,
        vec![("c.jpg".to_string(), a.to_string(), false)]
    );
}

#[tokio::test]
async fn a_file_deleted_from_one_root_is_missing_there_while_another_root_holds_it() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("photos");
    let other = tmp.path().join("backup");
    jpeg(&dir.join("x.jpg"), 3);
    jpeg(&dir.join("keep.jpg"), 4);
    std::fs::create_dir_all(&other).unwrap();
    std::fs::copy(dir.join("x.jpg"), other.join("x.jpg")).unwrap();
    let (config, repo, pool) = library(tmp.path()).await;
    let (root, _) = import_in_place(&config, &repo, &dir, ExcludeChange::Keep).await;
    let (_, s) = import_in_place(&config, &repo, &other, ExcludeChange::Keep).await;
    assert_eq!(s.linked, 1, "{s:?}");
    let x = asset_of(&repo, &dir.join("x.jpg")).await;

    std::fs::remove_file(dir.join("x.jpg")).unwrap();
    let s = rescan(&config, &repo, &root).await;
    assert_eq!(
        (s.missing, s.gone, s.moved, s.offline),
        (1, 0, 0, 0),
        "{s:?}"
    );
    let xs: Vec<bool> = locations(&pool)
        .await
        .into_iter()
        .filter(|l| l.0 == "x.jpg")
        .map(|l| l.2)
        .collect();
    assert_eq!(xs.len(), 2, "both locations are kept");
    assert_eq!(xs.iter().filter(|missing| **missing).count(), 1);
    assert!(!is_offline(&repo, x).await);
    assert!(
        matches!(original(&repo, x).await, Original::Path(p) if p == std::fs::canonicalize(&other).unwrap().join("x.jpg"))
    );
}

/// Linux only: macOS file systems refuse names that are not UTF-8.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_file_name_that_is_not_utf8_is_reported_failed_and_not_recorded() {
    use std::os::unix::ffi::OsStrExt;
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("photos");
    jpeg(&dir.join("a.jpg"), 1);
    jpeg(&dir.join(std::ffi::OsStr::from_bytes(b"bad\xff.jpg")), 2);
    let (config, repo, pool) = library(tmp.path()).await;
    let (_, s) = import_in_place(&config, &repo, &dir, ExcludeChange::Keep).await;
    assert_eq!(s.imported, 1, "{s:?}");
    assert_eq!(s.failed.len(), 1, "{s:?}");
    assert!(
        matches!(s.failed[0].1, eidetic_ingest::Error::NonUtf8Path(_)),
        "{s:?}"
    );
    assert_eq!(
        locations(&pool).await,
        vec![(
            "a.jpg".to_string(),
            asset_of(&repo, &dir.join("a.jpg")).await.to_string(),
            false
        )]
    );
}

#[tokio::test]
async fn both_copies_of_a_duplicate_deleted_are_missing_and_the_asset_offline() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("photos");
    jpeg(&dir.join("a.jpg"), 3);
    jpeg(&dir.join("keep.jpg"), 4);
    std::fs::copy(dir.join("a.jpg"), dir.join("b.jpg")).unwrap();
    let (config, repo, pool) = library(tmp.path()).await;
    let (root, _) = import_in_place(&config, &repo, &dir, ExcludeChange::Keep).await;
    let a = asset_of(&repo, &dir.join("a.jpg")).await;

    std::fs::remove_file(dir.join("a.jpg")).unwrap();
    std::fs::remove_file(dir.join("b.jpg")).unwrap();
    let s = rescan(&config, &repo, &root).await;
    assert_eq!((s.missing, s.gone, s.offline), (2, 0, 1), "{s:?}");
    let missing: Vec<_> = locations(&pool).await.into_iter().filter(|l| l.2).collect();
    assert_eq!(missing.len(), 2);
    assert!(is_offline(&repo, a).await);
    assert_eq!(offline_why(&original(&repo, a).await), Some(Why::NotInRoot));
    // A second pass counts nothing new.
    let s = rescan(&config, &repo, &root).await;
    assert_eq!((s.missing, s.offline), (0, 1), "{s:?}");
}

#[tokio::test]
async fn an_edit_in_place_is_a_new_asset_and_the_old_one_loses_the_location() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("photos");
    jpeg(&dir.join("a.jpg"), 5);
    let (config, repo, pool) = library(tmp.path()).await;
    let (root, _) = import_in_place(&config, &repo, &dir, ExcludeChange::Keep).await;
    let old = asset_of(&repo, &dir.join("a.jpg")).await;

    edit(&dir.join("a.jpg"), 6);
    // Before a rescan, the edited file is never read as the old asset.
    assert_eq!(offline_why(&original(&repo, old).await), Some(Why::Changed));

    let s = rescan(&config, &repo, &root).await;
    assert_eq!((s.edited, s.imported, s.rehashed), (1, 0, 0), "{s:?}");
    let new = asset_of(&repo, &dir.join("a.jpg")).await;
    assert_ne!(new, old);
    assert!(repo.fetch_by_id(old).await.unwrap().is_some());
    let locs = locations(&pool).await;
    assert_eq!(locs, vec![("a.jpg".to_string(), new.to_string(), false)]);
    assert_eq!(
        offline_why(&original(&repo, old).await),
        Some(Why::NoLocation)
    );
    assert!(is_offline(&repo, old).await);
    assert!(
        matches!(original(&repo, new).await, Original::Path(p) if p == root.path.join("a.jpg"))
    );
    // The old asset is offline by the one rule, for the rescan's count and
    // stats alike.
    assert_eq!(s.offline, 1, "{s:?}");
    let roots = repo.roots();
    let snapshot = roots.snapshot().await.unwrap();
    let stats = roots.storage_stats(&snapshot).await.unwrap();
    let offline = roots.offline_ids(&snapshot).await.unwrap();
    assert_eq!((stats.referenced, stats.no_location), (2, 1));
    assert_eq!((stats.offline, offline.len()), (1, 1));
    assert!(offline.contains(&old));
}

#[tokio::test]
async fn a_touched_file_with_the_same_bytes_is_rehashed_and_kept() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("photos");
    jpeg(&dir.join("a.jpg"), 5);
    let (config, repo, _) = library(tmp.path()).await;
    let (root, _) = import_in_place(&config, &repo, &dir, ExcludeChange::Keep).await;
    let a = asset_of(&repo, &dir.join("a.jpg")).await;
    std::fs::File::options()
        .write(true)
        .open(dir.join("a.jpg"))
        .unwrap()
        .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_500_000_000))
        .unwrap();
    assert_eq!(offline_why(&original(&repo, a).await), Some(Why::Changed));
    let s = rescan(&config, &repo, &root).await;
    assert_eq!((s.rehashed, s.edited, s.trusted), (1, 0, 0), "{s:?}");
    assert!(matches!(original(&repo, a).await, Original::Path(_)));
    hashed_nothing(&rescan(&config, &repo, &root).await, 1);
}

#[tokio::test]
async fn a_deleted_file_is_offline_not_deleted_and_returns_when_restored() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("photos");
    jpeg(&dir.join("a.jpg"), 7);
    jpeg(&dir.join("b.jpg"), 8);
    let (config, repo, pool) = library(tmp.path()).await;
    let (root, _) = import_in_place(&config, &repo, &dir, ExcludeChange::Keep).await;
    let a = asset_of(&repo, &dir.join("a.jpg")).await;

    let aside = tmp.path().join("aside.jpg");
    std::fs::rename(dir.join("a.jpg"), &aside).unwrap();
    let s = rescan(&config, &repo, &root).await;
    assert_eq!((s.missing, s.offline), (1, 1), "{s:?}");
    assert!(is_offline(&repo, a).await);
    assert!(repo.fetch_by_id(a).await.unwrap().is_some());

    // The file comes back as it was: trusted, and present again.
    std::fs::rename(&aside, dir.join("a.jpg")).unwrap();
    let s = rescan(&config, &repo, &root).await;
    hashed_nothing(&s, 2);
    assert_eq!((s.missing, s.offline), (0, 0), "{s:?}");
    assert!(!is_offline(&repo, a).await);
    assert!(locations(&pool).await.iter().all(|l| !l.2));
    assert!(matches!(original(&repo, a).await, Original::Path(_)));
}

#[tokio::test]
async fn a_missing_or_empty_root_is_unavailable_and_changes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("photos");
    jpeg(&dir.join("a.jpg"), 1);
    jpeg(&dir.join("sub/b.jpg"), 2);
    let (config, repo, pool) = library(tmp.path()).await;
    let (root, _) = import_in_place(&config, &repo, &dir, ExcludeChange::Keep).await;
    let ids = vec![
        asset_of(&repo, &dir.join("a.jpg")).await,
        asset_of(&repo, &dir.join("sub/b.jpg")).await,
    ];
    let before = dump(&pool).await;

    // Unplugged: the directory is gone.
    let away = tmp.path().join("away");
    std::fs::rename(&dir, &away).unwrap();
    let s = rescan(&config, &repo, &root).await;
    assert_eq!(
        s.unavailable,
        Some(eidetic_core::roots::Availability::Missing)
    );
    assert_eq!(dump(&pool).await, before);
    for &id in &ids {
        assert!(is_offline(&repo, id).await);
        assert_eq!(
            offline_why(&original(&repo, id).await),
            Some(Why::RootUnavailable)
        );
    }
    let roots = repo.roots();
    let stats = roots
        .storage_stats(&roots.snapshot().await.unwrap())
        .await
        .unwrap();
    assert_eq!(
        (stats.roots, stats.roots_unavailable, stats.offline),
        (1, 1, 2)
    );

    // Not mounted: the directory is there and empty.
    std::fs::create_dir(&dir).unwrap();
    let s = rescan(&config, &repo, &root).await;
    assert_eq!(
        s.unavailable,
        Some(eidetic_core::roots::Availability::Empty)
    );
    assert_eq!(dump(&pool).await, before);
    for &id in &ids {
        assert!(is_offline(&repo, id).await);
    }

    // Plugged back in: everything is as it was.
    std::fs::remove_dir(&dir).unwrap();
    std::fs::rename(&away, &dir).unwrap();
    hashed_nothing(&rescan(&config, &repo, &root).await, 2);
    for &id in &ids {
        assert!(!is_offline(&repo, id).await);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn symbolic_links_are_never_locations_or_read_through() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("photos");
    let outside = tmp.path().join("outside");
    jpeg(&dir.join("a.jpg"), 1);
    jpeg(&outside.join("o.jpg"), 2);
    std::os::unix::fs::symlink(dir.join("a.jpg"), dir.join("inside_link.jpg")).unwrap();
    std::os::unix::fs::symlink(outside.join("o.jpg"), dir.join("outside_link.jpg")).unwrap();
    std::os::unix::fs::symlink(&outside, dir.join("dir_link")).unwrap();
    let (config, repo, pool) = library(tmp.path()).await;
    let (root, s) = import_in_place(&config, &repo, &dir, ExcludeChange::Keep).await;
    assert_eq!((s.imported, s.linked), (1, 0), "{s:?}");
    let rels: Vec<String> = locations(&pool).await.into_iter().map(|l| l.0).collect();
    assert_eq!(rels, vec!["a.jpg".to_string()]);
    let o = eidetic_ingest::hash_file(&outside.join("o.jpg"))
        .unwrap()
        .to_string();
    assert!(repo.find_by_hash(&o).await.unwrap().is_none());

    // The file swapped for a link to the same bytes elsewhere is not read.
    let a = asset_of(&repo, &dir.join("a.jpg")).await;
    let twin = outside.join("a_twin.jpg");
    std::fs::copy(dir.join("a.jpg"), &twin).unwrap();
    let mtime = std::fs::metadata(dir.join("a.jpg"))
        .unwrap()
        .modified()
        .unwrap();
    std::fs::File::options()
        .write(true)
        .open(&twin)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    std::fs::remove_file(dir.join("a.jpg")).unwrap();
    std::os::unix::fs::symlink(&twin, dir.join("a.jpg")).unwrap();
    assert_eq!(offline_why(&original(&repo, a).await), Some(Why::Changed));
    let s = rescan(&config, &repo, &root).await;
    assert_eq!((s.missing, s.offline), (1, 1), "{s:?}");
}

#[tokio::test]
async fn an_added_exclude_drops_the_locations_it_matches() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("photos");
    jpeg(&dir.join("a.jpg"), 1);
    jpeg(&dir.join("Hidden/x.jpg"), 2);
    jpeg(&dir.join("deep/Hidden/y.jpg"), 3);
    let (config, repo, pool) = library(tmp.path()).await;
    let (_, s) = import_in_place(&config, &repo, &dir, ExcludeChange::Keep).await;
    assert_eq!(s.imported, 3);

    let (_, s) = import_in_place(
        &config,
        &repo,
        &dir,
        ExcludeChange::Add(vec![Pattern::parse("hidden/*").unwrap()]),
    )
    .await;
    assert_eq!((s.dropped, s.missing, s.trusted), (1, 0, 2), "{s:?}");
    let rels: Vec<String> = locations(&pool).await.into_iter().map(|l| l.0).collect();
    assert_eq!(
        rels,
        vec!["a.jpg".to_string(), "deep/Hidden/y.jpg".to_string()]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_directory_that_cannot_be_read_leaves_its_locations_alone() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("photos");
    jpeg(&dir.join("a.jpg"), 1);
    jpeg(&dir.join("locked/x.jpg"), 2);
    let (config, repo, pool) = library(tmp.path()).await;
    let (root, _) = import_in_place(&config, &repo, &dir, ExcludeChange::Keep).await;
    let before = locations(&pool).await;

    let locked = dir.join("locked");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read_dir(&locked).is_ok() {
        // Running as root: permissions do not stop reading.
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        return;
    }
    let s = rescan(&config, &repo, &root).await;
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(s.failed.len(), 1, "{s:?}");
    assert_eq!((s.missing, s.gone, s.offline), (0, 0, 0), "{s:?}");
    assert_eq!(locations(&pool).await, before);
}

#[tokio::test]
async fn search_never_returns_excluded_assets_and_still_fills_the_page() {
    let tmp = tempfile::tempdir().unwrap();
    let (_, repo, _) = library(tmp.path()).await;
    let mut ids = Vec::new();
    for i in 0..6u8 {
        let outcome = repo
            .insert_asset(eidetic_db::NewAsset {
                hash: format!("{i:02x}").repeat(32),
                original_filename: format!("{i}.jpg"),
                storage_path: PathBuf::from(format!("/lib/{i}.jpg")),
                file_size: 1,
                mime_type: Some("image/jpeg".into()),
                ..empty_asset()
            })
            .await
            .unwrap();
        let eidetic_db::InsertOutcome::Inserted(id) = outcome else {
            panic!("fresh hash");
        };
        // Closer to the query the lower `i` is.
        let x = 1.0 - f32::from(i) * 0.1;
        let y = (1.0 - x * x).sqrt();
        repo.store_embedding(id, &[x, y], "m").await.unwrap();
        ids.push(id);
    }
    let filters = SearchFilters {
        exclude: [ids[0], ids[2]].into_iter().collect(),
        ..Default::default()
    };
    let hits = repo
        .search("", &[1.0, 0.0], "m", 3, &filters)
        .await
        .unwrap();
    let got: Vec<AssetId> = hits.iter().map(|h| h.id).collect();
    assert_eq!(got, vec![ids[1], ids[3], ids[4]]);
    let all = repo
        .search("", &[1.0, 0.0], "m", 3, &SearchFilters::default())
        .await
        .unwrap();
    assert_eq!(all[0].id, ids[0]);
}

fn empty_asset() -> eidetic_db::NewAsset {
    eidetic_db::NewAsset {
        hash: String::new(),
        original_filename: String::new(),
        storage_path: PathBuf::new(),
        file_size: 0,
        mime_type: None,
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

/// Timing for a large unchanged root: run with `--ignored --nocapture`.
#[tokio::test]
#[ignore = "timing run over 3,000 files"]
async fn a_large_unchanged_root_rescans_without_hashing() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("photos");
    const N: u32 = 3_000;
    for i in 0..N {
        common::image_file(
            &dir.join(format!("{:02}/img_{i}.jpg", i % 50)),
            (i % 251) as u8,
            320 + (i / 251) % 16,
            240,
            image::ImageFormat::Jpeg,
        );
    }
    let before = tree(&dir);
    let (config, repo, _) = library(tmp.path()).await;
    let started = std::time::Instant::now();
    let (root, first) = import_in_place(&config, &repo, &dir, ExcludeChange::Keep).await;
    let import = started.elapsed();
    assert_eq!(first.imported + first.linked, N, "{first:?}");
    let started = std::time::Instant::now();
    let again = rescan(&config, &repo, &root).await;
    let rescanned = started.elapsed();
    hashed_nothing(&again, N);
    assert_eq!(tree(&dir), before);
    let bytes: u64 = before.values().map(|f| f.0).sum();
    println!(
        "{N} files ({} MB, {} imported, {} linked): first import {:.2}s, unchanged rescan \
         {:.3}s, {} re-hashed",
        bytes / 1_000_000,
        first.imported,
        first.linked,
        import.as_secs_f64(),
        rescanned.as_secs_f64(),
        again.rehashed
    );
}
