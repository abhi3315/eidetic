//! `import --in-place` (ADR-0016): files are referenced where they are,
//! and everything derived from them matches a copy import of the same files.

mod common;

use common::{asset_of, import_in_place, jpeg, library, locations, png, tree, video};
use eidetic_db::{AssetDetail, AssetsRepo, ExcludeChange};
use eidetic_ingest::import_dir;
use eidetic_ingest::thumbnail::{ThumbSize, thumbnail_path};
use std::collections::BTreeSet;
use std::path::Path;

/// What a copy import and an in-place import of the same file must agree
/// on: every column but the id, the path, the import time and the mode.
fn comparable(d: &AssetDetail) -> String {
    format!(
        "{:?}",
        (
            d.hash.to_string(),
            &d.original_filename,
            d.file_size,
            &d.mime_type,
            d.date_taken,
            (d.latitude, d.longitude, &d.camera_make, &d.camera_model),
            (&d.lens_make, &d.lens_model, d.focal_length, d.aperture),
            (&d.shutter, d.iso, d.orientation, &d.exif_raw),
            (&d.country_code, &d.place, d.thumbnails_generated),
            (
                d.duration_secs,
                &d.video_codec,
                d.pixel_width,
                d.pixel_height
            ),
            &d.playback_path,
        )
    )
}

/// The hashes of the assets waiting for an embedding by `model`.
async fn pending(repo: &AssetsRepo) -> BTreeSet<String> {
    let mut ids: Vec<_> = repo
        .fetch_unembedded("m")
        .await
        .unwrap()
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    ids.extend(
        repo.fetch_videos_unembedded("m")
            .await
            .unwrap()
            .into_iter()
            .map(|(id, ..)| id),
    );
    let mut out = BTreeSet::new();
    for id in ids {
        out.insert(
            repo.fetch_by_id(id)
                .await
                .unwrap()
                .unwrap()
                .hash
                .to_string(),
        );
    }
    out
}

/// Every file under `dir` outside its `.thumbs` tree.
fn outside_thumbs(dir: &Path) -> Vec<String> {
    walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| !e.file_type().is_dir())
        .map(|e| e.path().strip_prefix(dir).unwrap().display().to_string())
        .filter(|rel| !rel.starts_with(".thumbs/"))
        .collect()
}

#[tokio::test]
async fn in_place_import_stores_no_copy_and_matches_a_copy_import() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("photos");
    jpeg(&dir.join("a.jpg"), 1);
    jpeg(&dir.join("2024/trip/b.jpg"), 2);
    png(&dir.join("c.png"), 3);
    std::fs::write(dir.join("notes.txt"), b"not media").unwrap();
    let with_video = video(&dir.join("clip.mp4"));
    let media = 3 + usize::from(with_video);
    let before = tree(&dir);

    let (copy_config, copy_repo, _) = library(&tmp.path().join("copy")).await;
    let copied = import_dir(&dir, &copy_repo, &copy_config.paths, None)
        .await
        .unwrap();
    assert_eq!(copied.imported as usize, media);

    let (config, repo, pool) = library(&tmp.path().join("ref")).await;
    let (root, summary) = import_in_place(&config, &repo, &dir, ExcludeChange::Keep).await;
    assert_eq!(summary.imported as usize, media);
    assert_eq!(summary.skipped, 1);
    assert!(summary.failed.is_empty(), "{:?}", summary.failed);
    assert_eq!(root.path, std::fs::canonicalize(&dir).unwrap());

    // The root is untouched and the library holds only derived files.
    assert_eq!(tree(&dir), before);
    assert_eq!(
        outside_thumbs(&config.paths.library_dir),
        Vec::<String>::new()
    );

    let mut rels = vec!["a.jpg", "2024/trip/b.jpg", "c.png"];
    if with_video {
        rels.push("clip.mp4");
    }
    for rel in rels {
        let file = dir.join(rel);
        let id = asset_of(&repo, &file).await;
        let referenced = repo.fetch_by_id(id).await.unwrap().unwrap();
        assert!(referenced.referenced);
        assert_eq!(referenced.storage_path, root.path.join(rel));

        let copy = copy_repo
            .fetch_by_id(asset_of(&copy_repo, &file).await)
            .await
            .unwrap()
            .unwrap();
        assert!(!copy.referenced);
        assert!(
            copy.storage_path
                .starts_with(&copy_config.paths.library_dir)
        );
        assert_eq!(comparable(&referenced), comparable(&copy), "{rel}");
        assert!(referenced.thumbnails_generated, "{rel}");
        for size in [ThumbSize::Small, ThumbSize::Medium] {
            let ours = std::fs::read(thumbnail_path(
                &config.paths.library_dir,
                &referenced.hash,
                size,
            ))
            .unwrap();
            let theirs = std::fs::read(thumbnail_path(
                &copy_config.paths.library_dir,
                &copy.hash,
                size,
            ))
            .unwrap();
            assert!(ours == theirs, "{rel}: thumbnails differ");
        }
    }
    assert_eq!(pending(&repo).await, pending(&copy_repo).await);
    assert_eq!(pending(&repo).await.len(), media);
    assert_eq!(locations(&pool).await.len(), media);
}

#[tokio::test]
async fn a_file_duplicated_inside_the_root_is_one_asset_with_two_locations() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("photos");
    jpeg(&dir.join("a.jpg"), 9);
    std::fs::create_dir_all(dir.join("backup")).unwrap();
    std::fs::copy(dir.join("a.jpg"), dir.join("backup/a.jpg")).unwrap();

    let (config, repo, pool) = library(tmp.path()).await;
    let (_, summary) = import_in_place(&config, &repo, &dir, ExcludeChange::Keep).await;
    assert_eq!((summary.imported, summary.linked), (1, 1));

    let id = asset_of(&repo, &dir.join("a.jpg")).await.to_string();
    let locs = locations(&pool).await;
    assert_eq!(
        locs,
        vec![
            ("a.jpg".to_string(), id.clone(), false),
            ("backup/a.jpg".to_string(), id, false),
        ]
    );
    let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM assets")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 1);
}

#[tokio::test]
async fn a_file_already_copied_into_the_library_gains_a_location_and_stays_a_copy() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("photos");
    jpeg(&dir.join("a.jpg"), 4);
    let (config, repo, pool) = library(tmp.path()).await;
    import_dir(&dir, &repo, &config.paths, None).await.unwrap();

    let (_, summary) = import_in_place(&config, &repo, &dir, ExcludeChange::Keep).await;
    assert_eq!((summary.imported, summary.linked), (0, 1));
    let detail = repo
        .fetch_by_id(asset_of(&repo, &dir.join("a.jpg")).await)
        .await
        .unwrap()
        .unwrap();
    assert!(!detail.referenced);
    assert!(detail.storage_path.starts_with(&config.paths.library_dir));
    assert_eq!(locations(&pool).await.len(), 1);
}

#[tokio::test]
async fn roots_that_overlap_the_library_or_each_other_are_refused_naming_both() {
    let tmp = tempfile::tempdir().unwrap();
    let (config, repo, _) = library(tmp.path()).await;
    let roots = repo.roots();
    let refused = |e: eidetic_ingest::Error| e.to_string();

    let inside = config.paths.library_dir.join("sub");
    std::fs::create_dir_all(&inside).unwrap();
    let msg = refused(
        eidetic_ingest::register_root(&inside, ExcludeChange::Keep, &config, &roots)
            .await
            .unwrap_err(),
    );
    assert!(msg.contains("sub") && msg.contains("library"), "{msg}");

    let msg = refused(
        eidetic_ingest::register_root(tmp.path(), ExcludeChange::Keep, &config, &roots)
            .await
            .unwrap_err(),
    );
    let canonical_lib = std::fs::canonicalize(&config.paths.library_dir).unwrap();
    assert!(msg.contains(&canonical_lib.display().to_string()), "{msg}");

    let outer = tmp.path().join("photos");
    let inner = outer.join("2024");
    std::fs::create_dir_all(&inner).unwrap();
    eidetic_ingest::register_root(&outer, ExcludeChange::Keep, &config, &roots)
        .await
        .unwrap();
    // The same root again is an update, not a nesting.
    eidetic_ingest::register_root(&outer, ExcludeChange::Keep, &config, &roots)
        .await
        .unwrap();
    let msg = refused(
        eidetic_ingest::register_root(&inner, ExcludeChange::Keep, &config, &roots)
            .await
            .unwrap_err(),
    );
    let (o, i) = (
        std::fs::canonicalize(&outer).unwrap(),
        std::fs::canonicalize(&inner).unwrap(),
    );
    assert!(
        msg.contains(&o.display().to_string()) && msg.contains(&i.display().to_string()),
        "{msg}"
    );

    // A file is not a root.
    let file = tmp.path().join("photos/a.jpg");
    jpeg(&file, 1);
    assert!(matches!(
        eidetic_ingest::register_root(&file, ExcludeChange::Keep, &config, &roots)
            .await
            .unwrap_err(),
        eidetic_ingest::Error::NotADirectory(_)
    ));

    // And the other way round, in a fresh library.
    let (config2, repo2, _) = library(&tmp.path().join("other")).await;
    let roots2 = repo2.roots();
    eidetic_ingest::register_root(&inner, ExcludeChange::Keep, &config2, &roots2)
        .await
        .unwrap();
    let msg = refused(
        eidetic_ingest::register_root(&outer, ExcludeChange::Keep, &config2, &roots2)
            .await
            .unwrap_err(),
    );
    assert!(
        msg.contains(&o.display().to_string()) && msg.contains(&i.display().to_string()),
        "{msg}"
    );
}

/// With the library on one disk and the cache, models and database in a
/// home directory, a root holding the home directory is refused naming
/// what it would contain.
#[tokio::test]
async fn a_root_holding_the_cache_models_or_database_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let config = eidetic_core::Config {
        database_path: home.join("db/eidetic.db"),
        paths: eidetic_core::Paths {
            library_dir: tmp.path().join("disk/library"),
            models_cache: home.join("models"),
            cache_dir: home.join("cache"),
        },
    };
    std::fs::create_dir_all(home.join("db")).unwrap();
    let repo = AssetsRepo::new(eidetic_db::connect(&config).await.unwrap());
    let roots = repo.roots();
    let (roots, config) = (&roots, &config);
    let refused = move |dir: std::path::PathBuf| async move {
        eidetic_ingest::register_root(&dir, ExcludeChange::Keep, config, roots)
            .await
            .unwrap_err()
            .to_string()
    };

    let msg = refused(home.clone()).await;
    assert!(msg.contains("the cache directory"), "{msg}");
    std::fs::create_dir_all(home.join("cache")).unwrap();
    let msg = refused(home.join("cache")).await;
    assert!(msg.contains("the cache directory"), "{msg}");
    std::fs::create_dir_all(home.join("models")).unwrap();
    let msg = refused(home.join("models")).await;
    assert!(msg.contains("the models directory"), "{msg}");
    let msg = refused(home.join("db")).await;
    assert!(msg.contains("the database"), "{msg}");
    assert!(roots.list_roots().await.unwrap().is_empty());
}
