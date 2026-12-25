use eidetic_core::Config;
use eidetic_db::{AssetsRepo, InsertOutcome, NewAsset};
use std::path::PathBuf;

/// A SigLIP id as migration 009 backfilled it, before revisions were pinned.
const LEGACY: &str = "siglip2-base-patch16-256";
/// The same variant under its pinned identity (ADR-0013).
const PINNED: &str = "siglip2-base-patch16-256@d1114256522a37ffa257a0a58017348ab0058db2";

/// A throwaway SQLite database in its own temp dir.
///
/// The returned `TempDir` guard must outlive the test body — dropping it
/// deletes the directory and the database file along with it.
fn temp_db() -> (tempfile::TempDir, Config) {
    let dir = tempfile::tempdir().expect("tempdir");
    // Every path lives under the tempdir: these tests must not depend on
    // the host having a home directory, and never touch a real library.
    let config = Config {
        database_path: dir.path().join("eidetic.db"),
        paths: eidetic_core::Paths {
            library_dir: dir.path().join("library"),
            models_cache: dir.path().join("models"),
            cache_dir: dir.path().join("cache"),
        },
    };
    (dir, config)
}

#[tokio::test]
async fn insert_asset_then_find_by_hash() {
    let (_tmp, config) = temp_db();

    let pool = eidetic_db::connect(&config).await.expect("connect");
    let repo = AssetsRepo::new(pool);

    let hash = "aaaa1111bbbb2222cccc3333dddd4444eeee5555ffff6666aaaa1111bbbb2222";
    let asset = NewAsset {
        hash: hash.to_string(),
        original_filename: "test.jpg".to_string(),
        storage_path: PathBuf::from("/library/aa/aa/aaaa1111.jpg"),
        file_size: 2048,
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
    };

    let outcome = repo.insert_asset(asset).await.expect("insert");
    let id = match outcome {
        InsertOutcome::Inserted(id) => id,
        InsertOutcome::Existing(_) => panic!("expected Inserted, got Existing"),
    };
    let found = repo.find_by_hash(hash).await.expect("find");
    assert_eq!(found, Some(id));
}

#[tokio::test]
async fn find_by_hash_returns_none_for_unknown() {
    let (_tmp, config) = temp_db();

    let pool = eidetic_db::connect(&config).await.expect("connect");
    let repo = AssetsRepo::new(pool);

    let found = repo
        .find_by_hash("0000000000000000000000000000000000000000000000000000000000000000")
        .await
        .expect("find");
    assert!(found.is_none());
}

#[tokio::test]
async fn insert_duplicate_returns_existing() {
    let (_tmp, config) = temp_db();
    let pool = eidetic_db::connect(&config).await.expect("connect");
    let repo = AssetsRepo::new(pool);

    let hash = "cccc3333dddd4444eeee5555ffff6666aaaa1111bbbb2222cccc3333dddd4444";
    let make_asset = || NewAsset {
        hash: hash.to_string(),
        original_filename: "dup.jpg".to_string(),
        storage_path: PathBuf::from("/library/cc/cc/cccc3333.jpg"),
        file_size: 1024,
        mime_type: Some("image/jpeg".to_string()),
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
    };

    let first = repo.insert_asset(make_asset()).await.expect("first insert");
    let first_id = match first {
        InsertOutcome::Inserted(id) => id,
        InsertOutcome::Existing(_) => panic!("expected Inserted"),
    };

    let second = repo
        .insert_asset(make_asset())
        .await
        .expect("second insert");
    match second {
        InsertOutcome::Existing(id) => assert_eq!(id, first_id),
        InsertOutcome::Inserted(_) => panic!("expected Existing on duplicate"),
    }
}

#[tokio::test]
async fn fetch_unembedded_returns_only_null_embedding_images() {
    let (_tmp, config) = temp_db();
    let pool = eidetic_db::connect(&config).await.expect("connect");
    let repo = AssetsRepo::new(pool.clone());

    // Insert two image assets
    let asset_a = NewAsset {
        hash: "aaaa0000aaaa0000aaaa0000aaaa0000aaaa0000aaaa0000aaaa0000aaaa0000".to_string(),
        original_filename: "a.jpg".to_string(),
        storage_path: PathBuf::from("/lib/aa/aa/a.jpg"),
        file_size: 1024,
        mime_type: Some("image/jpeg".to_string()),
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
    };
    let asset_b = NewAsset {
        hash: "bbbb0000bbbb0000bbbb0000bbbb0000bbbb0000bbbb0000bbbb0000bbbb0000".to_string(),
        original_filename: "b.jpg".to_string(),
        storage_path: PathBuf::from("/lib/bb/bb/b.jpg"),
        file_size: 2048,
        mime_type: Some("image/jpeg".to_string()),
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
    };
    let outcome_a = repo.insert_asset(asset_a).await.expect("insert a");
    repo.insert_asset(asset_b).await.expect("insert b");

    let id_a = match outcome_a {
        InsertOutcome::Inserted(id) => id,
        _ => panic!("expected Inserted"),
    };

    // Embed asset_a. Now only asset_b should be in the unembedded list.
    repo.store_embedding(id_a, &[0.1f32; 768], "siglip2-base-patch16-256")
        .await
        .expect("store embedding");

    let unembedded = repo
        .fetch_unembedded("siglip2-base-patch16-256")
        .await
        .expect("fetch unembedded");
    assert_eq!(unembedded.len(), 1);
    let (_, path) = &unembedded[0];
    assert!(path.to_str().unwrap().contains("b.jpg"));

    // Switching EIDETIC_MODEL changes the id the caller asks for, and
    // asset_a's row was produced by the old model — so it is work again.
    // Keying on row existence alone reported an empty queue here while
    // search skipped the whole library.
    let after_model_change = repo
        .fetch_unembedded("siglip2-so400m-patch14-384")
        .await
        .expect("fetch unembedded");
    assert_eq!(
        after_model_change.len(),
        2,
        "a row from another model is pending work, not a finished asset"
    );
}

#[tokio::test]
async fn search_similar_orders_by_cosine_similarity() {
    let (_tmp, config) = temp_db();
    let pool = eidetic_db::connect(&config).await.expect("connect");
    let repo = AssetsRepo::new(pool.clone());

    // Asset A: embedding aligned with e1 = [1, 0, 0, ..., 0]
    let mut emb_a = vec![0.0f32; 768];
    emb_a[0] = 1.0;

    // Asset B: embedding aligned with e2 = [0, 1, 0, ..., 0]
    let mut emb_b = vec![0.0f32; 768];
    emb_b[1] = 1.0;

    let asset_a = NewAsset {
        hash: "dddd0000dddd0000dddd0000dddd0000dddd0000dddd0000dddd0000dddd0000".to_string(),
        original_filename: "d.jpg".to_string(),
        storage_path: PathBuf::from("/lib/dd/dd/d.jpg"),
        file_size: 1,
        mime_type: Some("image/jpeg".to_string()),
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
    };
    let asset_b = NewAsset {
        hash: "eeee0000eeee0000eeee0000eeee0000eeee0000eeee0000eeee0000eeee0000".to_string(),
        original_filename: "e.jpg".to_string(),
        storage_path: PathBuf::from("/lib/ee/ee/e.jpg"),
        file_size: 1,
        mime_type: Some("image/jpeg".to_string()),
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
    };

    let id_a = match repo.insert_asset(asset_a).await.expect("insert a") {
        InsertOutcome::Inserted(id) => id,
        _ => panic!(),
    };
    let id_b = match repo.insert_asset(asset_b).await.expect("insert b") {
        InsertOutcome::Inserted(id) => id,
        _ => panic!(),
    };

    repo.store_embedding(id_a, &emb_a, "siglip2-base-patch16-256")
        .await
        .expect("embed a");
    repo.store_embedding(id_b, &emb_b, "siglip2-base-patch16-256")
        .await
        .expect("embed b");

    // Query with e1: asset A should come first (score ~1.0), B second (score ~0.0).
    let query = emb_a.clone();
    let results = repo
        .search_similar(
            &query,
            "siglip2-base-patch16-256",
            10,
            None,
            &Default::default(),
        )
        .await
        .expect("search");

    assert_eq!(results.len(), 2);
    assert!(
        results[0].score > 0.99,
        "first result score should be ~1.0, got {}",
        results[0].score
    );
    assert!(
        results[1].score < 0.01,
        "second result score should be ~0.0, got {}",
        results[1].score
    );
    assert!(results[0].storage_path.to_str().unwrap().contains("d.jpg"));
}

fn media(hash_byte: char, name: &str, mime: &str) -> NewAsset {
    NewAsset {
        hash: hash_byte.to_string().repeat(64),
        original_filename: name.to_string(),
        storage_path: PathBuf::from(format!("/lib/{name}")),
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
        duration_secs: Some(4.0),
        video_codec: None,
        pixel_width: None,
        pixel_height: None,
    }
}

#[tokio::test]
async fn legacy_rows_never_rank_under_a_pinned_model_id() {
    // Rows written before model ids carried a revision (migration 009's bare
    // names) have the same width as the pinned export's rows, so a width
    // check cannot tell them apart. Search, dupes input and the re-embed
    // queue must all go by exact id — and nothing is deleted to get there.
    let (_tmp, config) = temp_db();
    let pool = eidetic_db::connect(&config).await.expect("connect");
    let repo = AssetsRepo::new(pool);
    let insert = |a| async {
        match repo.insert_asset(a).await.expect("insert") {
            InsertOutcome::Inserted(id) => id,
            _ => panic!("expected Inserted"),
        }
    };
    let photo = insert(media('a', "a.jpg", "image/jpeg")).await;
    let video = insert(media('b', "b.mp4", "video/mp4")).await;

    let mut v = vec![0.0f32; 768];
    v[0] = 1.0;
    repo.store_embedding(photo, &v, LEGACY)
        .await
        .expect("legacy photo");
    let frame = eidetic_db::NewFrame {
        ts_secs: 1.0,
        vector: v.clone(),
        motion: None,
        sideways: None,
    };
    repo.store_frame_embeddings(video, &[frame], LEGACY)
        .await
        .expect("legacy frames");

    // Only legacy rows: a loud mismatch naming both ids, not an empty page
    // and not legacy hits.
    let Err(err) = repo
        .search_similar(&v, PINNED, 10, None, &Default::default())
        .await
    else {
        panic!("legacy rows must not answer a pinned query");
    };
    let msg = err.to_string();
    assert!(msg.contains(PINNED) && msg.contains(LEGACY), "{msg}");
    assert!(msg.contains("eidetic embed"), "{msg}");

    // Both assets are queued for explicit re-embedding under the pinned id,
    // and dupes sees nothing comparable yet.
    assert_eq!(repo.fetch_unembedded(PINNED).await.expect("queue").len(), 1);
    assert_eq!(
        repo.fetch_videos_unembedded(PINNED)
            .await
            .expect("queue")
            .len(),
        1
    );
    assert!(
        repo.fetch_all_image_embeddings(PINNED)
            .await
            .expect("dupes")
            .is_empty()
    );
    assert!(
        repo.fetch_all_frame_embedding_sets(PINNED)
            .await
            .expect("dupes")
            .is_empty()
    );
    // The legacy rows are still there for the legacy id.
    assert_eq!(
        repo.fetch_all_image_embeddings(LEGACY)
            .await
            .expect("legacy")
            .len(),
        1
    );

    // Mid re-embed: the photo moves to the pinned id, the video has not.
    // Search ranks only the pinned row; the legacy frame stays out.
    repo.store_embedding(photo, &v, PINNED)
        .await
        .expect("re-embed photo");
    let hits = repo
        .search_similar(&v, PINNED, 10, None, &Default::default())
        .await
        .expect("search");
    assert_eq!(hits.iter().map(|h| h.id).collect::<Vec<_>>(), vec![photo]);
    assert!(
        repo.fetch_unembedded(PINNED)
            .await
            .expect("queue")
            .is_empty()
    );
    assert_eq!(
        repo.fetch_all_frame_embedding_sets(LEGACY)
            .await
            .expect("legacy frames kept")
            .len(),
        1
    );
}

#[tokio::test]
async fn fetch_unthumbnailed_returns_images_with_flag_false() {
    let (_tmp, config) = temp_db();
    let pool = eidetic_db::connect(&config).await.expect("connect");
    let repo = AssetsRepo::new(pool);

    let image_pending = NewAsset {
        hash: "11110000111100001111000011110000111100001111000011110000ffffffff".to_string(),
        original_filename: "pending.jpg".to_string(),
        storage_path: PathBuf::from("/lib/11/11/pending.jpg"),
        file_size: 1,
        mime_type: Some("image/jpeg".to_string()),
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
    };
    let image_done = NewAsset {
        hash: "22220000222200002222000022220000222200002222000022220000ffffffff".to_string(),
        original_filename: "done.jpg".to_string(),
        storage_path: PathBuf::from("/lib/22/22/done.jpg"),
        file_size: 1,
        mime_type: Some("image/jpeg".to_string()),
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
        duration_secs: None,
        video_codec: None,
        pixel_width: None,
        pixel_height: None,
    };
    let video_pending = NewAsset {
        hash: "33330000333300003333000033330000333300003333000033330000ffffffff".to_string(),
        original_filename: "video.mp4".to_string(),
        storage_path: PathBuf::from("/lib/33/33/video.mp4"),
        file_size: 1,
        mime_type: Some("video/mp4".to_string()),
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
    };

    repo.insert_asset(image_pending)
        .await
        .expect("insert pending image");
    repo.insert_asset(image_done)
        .await
        .expect("insert done image");
    repo.insert_asset(video_pending)
        .await
        .expect("insert video");

    let pending = repo.fetch_unthumbnailed().await.expect("fetch");
    assert_eq!(
        pending.len(),
        2,
        "the unthumbnailed image AND the video should come back (ADR-0011); got {pending:?}"
    );
    let paths: Vec<&str> = pending
        .iter()
        .map(|a| a.storage_path.to_str().unwrap())
        .collect();
    assert!(paths.iter().any(|p| p.contains("pending.jpg")));
    assert!(paths.iter().any(|p| p.contains("video.mp4")));
    let video = pending
        .iter()
        .find(|a| a.mime_type.starts_with("video/"))
        .unwrap();
    assert_eq!(
        video.duration_secs, None,
        "stub row carries its NULL duration"
    );
}

#[tokio::test]
async fn mark_thumbnailed_flips_flag_to_true() {
    let (_tmp, config) = temp_db();
    let pool = eidetic_db::connect(&config).await.expect("connect");
    let repo = AssetsRepo::new(pool);

    let asset = NewAsset {
        hash: "44440000444400004444000044440000444400004444000044440000ffffffff".to_string(),
        original_filename: "mark_me.jpg".to_string(),
        storage_path: PathBuf::from("/lib/44/44/mark.jpg"),
        file_size: 1,
        mime_type: Some("image/jpeg".to_string()),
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
    };
    let outcome = repo.insert_asset(asset).await.expect("insert");
    let id = match outcome {
        InsertOutcome::Inserted(id) => id,
        InsertOutcome::Existing(_) => panic!("expected Inserted"),
    };

    let before = repo.fetch_unthumbnailed().await.expect("fetch before");
    assert_eq!(before.len(), 1);

    repo.mark_thumbnailed(id).await.expect("mark");

    let after = repo.fetch_unthumbnailed().await.expect("fetch after");
    assert_eq!(after.len(), 0, "row should no longer be pending after mark");
}

#[tokio::test]
async fn fetch_recent_orders_by_imported_at_desc() {
    let (_tmp, config) = temp_db();
    let pool = eidetic_db::connect(&config).await.expect("connect");
    let repo = AssetsRepo::new(pool);

    // Insert 3 image assets. The `imported_at` DEFAULT is millisecond-
    // precision strftime('now'), so they get ascending timestamps and the
    // most-recent comes last by insertion order. fetch_recent reverses that.
    for (i, hash) in [
        "aaaa000000000000000000000000000000000000000000000000000000000001",
        "aaaa000000000000000000000000000000000000000000000000000000000002",
        "aaaa000000000000000000000000000000000000000000000000000000000003",
    ]
    .iter()
    .enumerate()
    {
        repo.insert_asset(NewAsset {
            hash: hash.to_string(),
            original_filename: format!("img{i}.jpg"),
            storage_path: PathBuf::from(format!("/lib/{}.jpg", hash)),
            file_size: 1,
            mime_type: Some("image/jpeg".to_string()),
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
        })
        .await
        .expect("insert");
        // Tiny sleep so imported_at differs row-to-row.
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    let recent = repo.fetch_recent(10, 0).await.expect("fetch_recent");
    assert_eq!(recent.len(), 3);
    assert_eq!(recent[0].original_filename, "img2.jpg");
    assert_eq!(recent[1].original_filename, "img1.jpg");
    assert_eq!(recent[2].original_filename, "img0.jpg");
}

#[tokio::test]
async fn fetch_by_id_returns_full_row_or_none() {
    let (_tmp, config) = temp_db();
    let pool = eidetic_db::connect(&config).await.expect("connect");
    let repo = AssetsRepo::new(pool);

    let asset = NewAsset {
        hash: "bbbb000000000000000000000000000000000000000000000000000000000001".to_string(),
        original_filename: "detail.jpg".to_string(),
        storage_path: PathBuf::from("/lib/detail.jpg"),
        file_size: 4096,
        mime_type: Some("image/jpeg".to_string()),
        date_taken: chrono::DateTime::parse_from_rfc3339("2024-06-15T10:30:00Z")
            .ok()
            .map(|d| d.with_timezone(&chrono::Utc)),
        latitude: Some(37.7749),
        longitude: Some(-122.4194),
        camera_make: Some("Canon".to_string()),
        camera_model: Some("EOS R5".to_string()),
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
        duration_secs: None,
        video_codec: None,
        pixel_width: None,
        pixel_height: None,
    };
    let id = match repo.insert_asset(asset).await.expect("insert") {
        InsertOutcome::Inserted(id) => id,
        _ => panic!("expected Inserted"),
    };

    let detail = repo.fetch_by_id(id).await.expect("fetch").expect("present");
    assert_eq!(detail.original_filename, "detail.jpg");
    assert_eq!(detail.file_size, 4096);
    assert_eq!(detail.mime_type.as_deref(), Some("image/jpeg"));
    assert_eq!(detail.camera_make.as_deref(), Some("Canon"));
    assert_eq!(detail.camera_model.as_deref(), Some("EOS R5"));
    assert!((detail.latitude.unwrap() - 37.7749).abs() < 1e-6);
    assert!(detail.thumbnails_generated);

    let missing = repo
        .fetch_by_id(eidetic_core::AssetId::new())
        .await
        .expect("fetch");
    assert!(missing.is_none());
}

#[tokio::test]
async fn transcript_round_trips_in_order() {
    let (_tmp, config) = temp_db();
    let pool = eidetic_db::connect(&config).await.expect("connect");
    let repo = AssetsRepo::new(pool);

    let asset = NewAsset {
        hash: "1111aaaa2222bbbb3333cccc4444dddd5555eeee6666ffff7777aaaa8888bbbb".to_string(),
        original_filename: "talk.mp4".to_string(),
        storage_path: PathBuf::from("/library/11/11/1111aaaa.mp4"),
        file_size: 1,
        mime_type: Some("video/mp4".to_string()),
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
        duration_secs: Some(12.0),
        video_codec: Some("h264".to_string()),
        pixel_width: None,
        pixel_height: None,
    };
    let id = match repo.insert_asset(asset).await.expect("insert") {
        InsertOutcome::Inserted(id) => id,
        _ => panic!("expected Inserted"),
    };

    assert!(repo.fetch_transcript(id).await.expect("empty").is_empty());

    // Stored out of order; fetch returns playback order.
    let segments = vec![
        (5.0, 8.0, "second thing said".to_string()),
        (0.5, 4.0, "first thing said".to_string()),
    ];
    repo.store_transcript(id, &segments, "whisper-small")
        .await
        .expect("store");
    let back = repo.fetch_transcript(id).await.expect("fetch");
    assert_eq!(back.len(), 2);
    assert_eq!(back[0].2, "first thing said");
    assert!((back[0].0 - 0.5).abs() < 1e-9);
    assert_eq!(back[1].2, "second thing said");
}

// ---------------------------------------------------------------------------
// Stats readiness: the pending counts are the embed backlog, per model.
// ---------------------------------------------------------------------------

/// Fetch stats for `model` and check them against the backlog `eidetic embed`
/// would process for it, then return them for fixture-specific checks.
async fn assert_stats_match_backlog(repo: &AssetsRepo, model: &str) -> eidetic_db::LibraryStats {
    let stats = repo.fetch_stats(model).await.expect("stats");
    let images = repo.fetch_unembedded(model).await.expect("image backlog");
    let videos = repo
        .fetch_videos_unembedded(model)
        .await
        .expect("video backlog");
    assert_eq!(stats.pending_images, images.len() as i64, "{model}");
    assert_eq!(stats.pending_videos, videos.len() as i64, "{model}");
    assert_eq!(
        stats.ready(),
        stats.images + stats.videos - stats.pending_images - stats.pending_videos,
        "{model}"
    );
    stats
}

async fn insert(repo: &AssetsRepo, asset: NewAsset) -> eidetic_core::AssetId {
    match repo.insert_asset(asset).await.expect("insert") {
        InsertOutcome::Inserted(id) => id,
        _ => panic!("expected Inserted"),
    }
}

fn unit_vector() -> Vec<f32> {
    let mut v = vec![0.0f32; 768];
    v[0] = 1.0;
    v
}

fn frame(ts_secs: f64) -> eidetic_db::NewFrame {
    eidetic_db::NewFrame {
        ts_secs,
        vector: unit_vector(),
        motion: None,
        sideways: None,
    }
}

fn blob() -> Vec<u8> {
    unit_vector().iter().flat_map(|x| x.to_le_bytes()).collect()
}

/// A library embedded before model ids existed: migration 009 backfills the
/// bare legacy id, so none of it is ready for the pinned model.
#[tokio::test]
async fn stats_pending_follow_the_backlog_after_the_model_id_backfill() {
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

    let (_tmp, config) = temp_db();
    let pool = SqlitePoolOptions::new()
        .connect_with(
            SqliteConnectOptions::new()
                .filename(&config.database_path)
                .create_if_missing(true)
                .foreign_keys(true),
        )
        .await
        .expect("open");
    let mut before = sqlx::migrate!("../../migrations");
    before.migrations = std::borrow::Cow::Owned(
        before
            .migrations
            .iter()
            .filter(|m| m.version <= 8)
            .cloned()
            .collect(),
    );
    before.run(&pool).await.expect("migrations 001-008");
    let legacy_rows = [
        (
            'a',
            "old.jpg",
            "image/jpeg",
            "INSERT INTO embeddings (asset_id, dim, vector) VALUES (?, 768, ?)",
        ),
        (
            'b',
            "old.mp4",
            "video/mp4",
            "INSERT INTO frame_embeddings (asset_id, ts_secs, dim, vector) VALUES (?, 1.0, 768, ?)",
        ),
    ];
    for (byte, name, mime, vector_row) in legacy_rows {
        let id = uuid::Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO assets (id, hash, original_filename, storage_path, file_size, mime_type) \
             VALUES (?, ?, ?, ?, 1, ?)",
        )
        .bind(&id)
        .bind(byte.to_string().repeat(64))
        .bind(name)
        .bind(format!("/lib/{name}"))
        .bind(mime)
        .execute(&pool)
        .await
        .expect("legacy asset");
        sqlx::query(vector_row)
            .bind(&id)
            .bind(blob())
            .execute(&pool)
            .await
            .expect("legacy vector");
    }
    pool.close().await;

    let repo = AssetsRepo::new(eidetic_db::connect(&config).await.expect("migrate"));

    let pinned = assert_stats_match_backlog(&repo, PINNED).await;
    assert_eq!(pinned.embedded, 2, "stored vectors are still counted");
    assert_eq!((pinned.pending_images, pinned.pending_videos), (1, 1));
    assert_eq!(pinned.ready(), 0, "nothing ranks under the pinned id");

    // The legacy video's frame predates frame-sampling versions, so even
    // under its own model it waits to be re-sampled.
    let legacy = assert_stats_match_backlog(&repo, LEGACY).await;
    assert_eq!((legacy.pending_images, legacy.pending_videos), (0, 1));
    assert_eq!(legacy.ready(), 1);
}

#[tokio::test]
async fn stats_pending_follow_the_backlog_on_a_mixed_model_library() {
    let (_tmp, config) = temp_db();
    let pool = eidetic_db::connect(&config).await.expect("connect");
    let repo = AssetsRepo::new(pool.clone());

    let a = insert(&repo, media('a', "a.jpg", "image/jpeg")).await;
    let b = insert(&repo, media('b', "b.jpg", "image/jpeg")).await;
    insert(&repo, media('c', "c.jpg", "image/jpeg")).await;
    let v1 = insert(&repo, media('d', "v1.mp4", "video/mp4")).await;
    let v2 = insert(&repo, media('e', "v2.mp4", "video/mp4")).await;
    // Neither an image nor a video: never pending, never ready.
    insert(
        &repo,
        NewAsset {
            mime_type: None,
            ..media('f', "f.bin", "unused")
        },
    )
    .await;

    repo.store_embedding(a, &unit_vector(), PINNED)
        .await
        .expect("a");
    repo.store_embedding(b, &unit_vector(), LEGACY)
        .await
        .expect("b");
    repo.store_frame_embeddings(v1, &[frame(1.0)], PINNED)
        .await
        .expect("v1");
    repo.store_frame_embeddings(v2, &[frame(1.0)], PINNED)
        .await
        .expect("v2");
    // A leftover legacy frame beside the pinned ones; storing frames
    // replaces all of a video's rows, so it goes in directly.
    sqlx::query(
        "INSERT INTO frame_embeddings (asset_id, ts_secs, dim, vector, model_id) \
         VALUES (?, 2.0, 768, ?, ?)",
    )
    .bind(v2.as_uuid().to_string())
    .bind(blob())
    .bind(LEGACY)
    .execute(&pool)
    .await
    .expect("legacy frame");

    let pinned = assert_stats_match_backlog(&repo, PINNED).await;
    assert_eq!(pinned.total, 6);
    assert_eq!(pinned.embedded, 4);
    assert_eq!((pinned.pending_images, pinned.pending_videos), (2, 0));
    assert_eq!(pinned.ready(), 3);

    // v2's legacy frame was written without a sampling version, so v2 is
    // pending under LEGACY too, beside v1 which has no legacy frame at all.
    let legacy = assert_stats_match_backlog(&repo, LEGACY).await;
    assert_eq!(legacy.embedded, 4);
    assert_eq!((legacy.pending_images, legacy.pending_videos), (2, 2));
    assert_eq!(legacy.ready(), 1);
}

#[tokio::test]
async fn stats_pending_shrink_as_a_library_is_re_embedded() {
    let (_tmp, config) = temp_db();
    let pool = eidetic_db::connect(&config).await.expect("connect");
    let repo = AssetsRepo::new(pool);

    let photo = insert(&repo, media('a', "a.jpg", "image/jpeg")).await;
    let video = insert(&repo, media('b', "b.mp4", "video/mp4")).await;
    repo.store_embedding(photo, &unit_vector(), LEGACY)
        .await
        .expect("legacy photo");
    repo.store_frame_embeddings(video, &[frame(1.0)], LEGACY)
        .await
        .expect("legacy video");

    let s = assert_stats_match_backlog(&repo, PINNED).await;
    assert_eq!(s.pending_images + s.pending_videos, 2);
    assert_eq!(s.embedded, 2);
    assert_stats_match_backlog(&repo, LEGACY).await;

    repo.store_embedding(photo, &unit_vector(), PINNED)
        .await
        .expect("re-embed photo");
    let s = assert_stats_match_backlog(&repo, PINNED).await;
    assert_eq!((s.pending_images, s.pending_videos), (0, 1));
    assert_eq!(s.embedded, 2, "re-embedding replaces, it does not add");
    assert_stats_match_backlog(&repo, LEGACY).await;

    repo.store_frame_embeddings(video, &[frame(1.0)], PINNED)
        .await
        .expect("re-embed video");
    let s = assert_stats_match_backlog(&repo, PINNED).await;
    assert_eq!((s.pending_images, s.pending_videos), (0, 0));
    assert_eq!(s.ready(), 2);
    let legacy = assert_stats_match_backlog(&repo, LEGACY).await;
    assert_eq!(legacy.ready(), 0);
}

/// A row no model produced is pending under every model, in the backlog and
/// in stats alike: search never ranks it.
#[tokio::test]
async fn embedding_without_a_model_id_is_pending_for_every_model() {
    let (_tmp, config) = temp_db();
    let pool = eidetic_db::connect(&config).await.expect("connect");
    let repo = AssetsRepo::new(pool.clone());

    let photo = insert(&repo, media('a', "a.jpg", "image/jpeg")).await;
    repo.store_embedding(photo, &unit_vector(), PINNED)
        .await
        .expect("photo");
    sqlx::query("UPDATE embeddings SET model_id = NULL")
        .execute(&pool)
        .await
        .expect("clear model id");

    for model in [PINNED, LEGACY] {
        let backlog = repo.fetch_unembedded(model).await.expect("backlog");
        assert_eq!(
            backlog.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            vec![photo],
            "{model}"
        );
        let s = assert_stats_match_backlog(&repo, model).await;
        assert_eq!((s.embedded, s.pending_images, s.ready()), (1, 1, 0));
    }
}

// ---------------------------------------------------------------------------
// Frame sampling: videos sampled at the old density catch up once.
// ---------------------------------------------------------------------------

/// A frame as the embed pass stores it, motion and orientation measured.
fn measured_frame(ts_secs: f64) -> eidetic_db::NewFrame {
    eidetic_db::NewFrame {
        motion: Some(0.25),
        sideways: Some([0.1, 0.2, 0.3, 0.4]),
        ..frame(ts_secs)
    }
}

/// A library whose 240 s video was embedded by the previous release: its
/// frames are the old sampler's 5, written before migration 015.
async fn library_with_an_old_density_video() -> (
    tempfile::TempDir,
    sqlx::SqlitePool,
    AssetsRepo,
    eidetic_core::AssetId,
) {
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

    let (tmp, config) = temp_db();
    let pool = SqlitePoolOptions::new()
        .connect_with(
            SqliteConnectOptions::new()
                .filename(&config.database_path)
                .create_if_missing(true)
                .foreign_keys(true),
        )
        .await
        .expect("open");
    let mut before = sqlx::migrate!("../../migrations");
    before.migrations = std::borrow::Cow::Owned(
        before
            .migrations
            .iter()
            .filter(|m| m.version <= 14)
            .cloned()
            .collect(),
    );
    before.run(&pool).await.expect("migrations 001-014");
    let id = uuid::Uuid::new_v4();
    sqlx::query(
        "INSERT INTO assets (id, hash, original_filename, storage_path, file_size, mime_type, \
         duration_secs) VALUES (?, ?, 'long.mp4', '/lib/long.mp4', 1, 'video/mp4', 240.0)",
    )
    .bind(id.to_string())
    .bind("a".repeat(64))
    .execute(&pool)
    .await
    .expect("video");
    let old = eidetic_ingest::video::face_sample_timestamps(Some(240.0), &[]);
    assert_eq!(old.len(), 5, "the previous release's sampling");
    for ts in old {
        sqlx::query(
            "INSERT INTO frame_embeddings (asset_id, ts_secs, dim, vector, model_id, motion, \
             sideways_as_is, sideways_cw, sideways_ccw, upside_down) \
             VALUES (?, ?, 768, ?, ?, 0.5, 0.1, 0.2, 0.3, 0.4)",
        )
        .bind(id.to_string())
        .bind(ts)
        .bind(blob())
        .bind(PINNED)
        .execute(&pool)
        .await
        .expect("old frame");
    }
    pool.close().await;
    let pool = eidetic_db::connect(&config).await.expect("migrate");
    (
        tmp,
        pool.clone(),
        AssetsRepo::new(pool),
        eidetic_core::AssetId::from(id),
    )
}

#[tokio::test]
async fn an_old_density_video_is_pending_until_it_is_re_sampled_once() {
    let (_tmp, pool, repo, video) = library_with_an_old_density_video().await;

    let s = assert_stats_match_backlog(&repo, PINNED).await;
    assert_eq!((s.videos, s.pending_videos, s.ready()), (1, 1, 0));
    let backlog = repo.fetch_videos_unembedded(PINNED).await.expect("backlog");
    assert_eq!(backlog.len(), 1);
    assert_eq!((backlog[0].0, backlog[0].2), (video, Some(240.0)));

    // Until it is re-sampled it still ranks, by its old frames.
    let hits = repo
        .search_similar(&unit_vector(), PINNED, 10, None, &Default::default())
        .await
        .expect("search");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, video);

    // `eidetic embed` re-samples it at the current density, measuring
    // motion and orientation on every new frame.
    let ts = eidetic_ingest::video::embed_sample_timestamps(Some(240.0), &[]);
    assert_eq!(ts.len(), 60);
    let frames: Vec<_> = ts.iter().map(|t| measured_frame(*t)).collect();
    repo.store_frame_embeddings(video, &frames, PINNED)
        .await
        .expect("re-embed");

    let s = assert_stats_match_backlog(&repo, PINNED).await;
    assert_eq!((s.pending_videos, s.ready()), (0, 1));
    for run in ["first", "second"] {
        let backlog = repo.fetch_videos_unembedded(PINNED).await.expect("backlog");
        assert!(
            backlog.is_empty(),
            "{run} run after catching up: {backlog:?}"
        );
    }

    let (rows, measured): (i64, i64) = sqlx::query_as(
        "SELECT COUNT(*), COUNT(*) FILTER (WHERE motion IS NOT NULL \
           AND sideways_as_is IS NOT NULL AND sideways_cw IS NOT NULL \
           AND sideways_ccw IS NOT NULL AND upside_down IS NOT NULL AND sampling = ?) \
         FROM frame_embeddings WHERE asset_id = ?",
    )
    .bind(eidetic_db::FRAME_SAMPLING)
    .bind(video.as_uuid().to_string())
    .fetch_one(&pool)
    .await
    .expect("count");
    assert_eq!(rows, 60, "the old 5 frames were replaced");
    assert_eq!(
        measured, 60,
        "motion, orientation and sampling on every frame"
    );
    let unscored = repo.fetch_sideways_backlog(PINNED).await.expect("sideways");
    assert!(
        unscored.is_empty(),
        "nothing left for the sideways backfill"
    );
    assert!(
        repo.fetch_motion_backlog()
            .await
            .expect("motion")
            .is_empty()
    );
}

#[tokio::test]
async fn a_video_sampled_at_the_current_density_is_never_pending() {
    let (_tmp, config) = temp_db();
    let repo = AssetsRepo::new(eidetic_db::connect(&config).await.expect("connect"));
    let short = insert(&repo, media('a', "short.mp4", "video/mp4")).await;
    let long = insert(
        &repo,
        NewAsset {
            duration_secs: Some(240.0),
            ..media('b', "long.mp4", "video/mp4")
        },
    )
    .await;
    for (id, d) in [(short, 4.0), (long, 240.0)] {
        let frames: Vec<_> = eidetic_ingest::video::embed_sample_timestamps(Some(d), &[])
            .into_iter()
            .map(measured_frame)
            .collect();
        repo.store_frame_embeddings(id, &frames, PINNED)
            .await
            .expect("embed");
    }
    let s = assert_stats_match_backlog(&repo, PINNED).await;
    assert_eq!((s.pending_videos, s.ready()), (0, 2));
}

/// A re-sample with no frame to store (every frame failed to decode) is
/// refused and leaves the old frames in place: the video stays pending and
/// searchable.
#[tokio::test]
async fn a_failed_re_sample_keeps_the_old_frames() {
    let (_tmp, pool, repo, video) = library_with_an_old_density_video().await;
    let err = repo
        .store_frame_embeddings(video, &[], PINNED)
        .await
        .expect_err("an empty frame list is refused");
    assert!(matches!(err, eidetic_db::Error::NoFrames { .. }), "{err}");
    let (old,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM frame_embeddings WHERE sampling IS NULL")
            .fetch_one(&pool)
            .await
            .expect("count");
    assert_eq!(old, 5, "the old frames survive");
    for _ in 0..2 {
        let backlog = repo.fetch_videos_unembedded(PINNED).await.expect("backlog");
        assert_eq!(backlog.iter().map(|v| v.0).collect::<Vec<_>>(), vec![video]);
    }
    let hits = repo
        .search_similar(&unit_vector(), PINNED, 10, None, &Default::default())
        .await
        .expect("search");
    assert_eq!(hits.iter().map(|h| h.id).collect::<Vec<_>>(), vec![video]);
}

// ---------------------------------------------------------------------------
// Search over dense frames: an asset scores its best row, fairly and fully.
// ---------------------------------------------------------------------------

/// A unit vector scoring `s` against [`QUERY`].
fn scoring(s: f32) -> Vec<f32> {
    vec![s, (1.0 - s * s).sqrt()]
}

const QUERY: [f32; 2] = [1.0, 0.0];

fn scored_frame(ts_secs: f64, s: f32) -> eidetic_db::NewFrame {
    eidetic_db::NewFrame {
        vector: scoring(s),
        ..frame(ts_secs)
    }
}

/// Frames at `ts` scoring a little under `ceiling`, except the one at index
/// `best`, which scores `ceiling`.
fn frames_under(ts: &[f64], ceiling: f32, best: usize) -> Vec<eidetic_db::NewFrame> {
    ts.iter()
        .enumerate()
        .map(|(i, t)| {
            let s = if i == best {
                ceiling
            } else {
                ceiling - 0.01 - 0.002 * (i % 7) as f32
            };
            scored_frame(*t, s)
        })
        .collect()
}

#[tokio::test]
async fn a_better_matching_photo_outranks_a_dense_video() {
    let (_tmp, config) = temp_db();
    let repo = AssetsRepo::new(eidetic_db::connect(&config).await.expect("connect"));
    let good = insert(&repo, media('a', "good.jpg", "image/jpeg")).await;
    let weak = insert(&repo, media('b', "weak.jpg", "image/jpeg")).await;
    let video = insert(
        &repo,
        NewAsset {
            duration_secs: Some(240.0),
            ..media('c', "long.mp4", "video/mp4")
        },
    )
    .await;
    repo.store_embedding(good, &scoring(0.30), PINNED)
        .await
        .expect("good");
    repo.store_embedding(weak, &scoring(0.10), PINNED)
        .await
        .expect("weak");

    let dense = eidetic_ingest::video::embed_sample_timestamps(Some(240.0), &[]);
    let old = eidetic_ingest::video::face_sample_timestamps(Some(240.0), &[]);
    for (ts, best) in [(&dense, 37), (&old, 3)] {
        repo.store_frame_embeddings(video, &frames_under(ts, 0.28, best), PINNED)
            .await
            .expect("frames");
        let hits = repo
            .search_similar(&QUERY, PINNED, 10, None, &Default::default())
            .await
            .expect("search");
        assert_eq!(
            hits.iter().map(|h| h.id).collect::<Vec<_>>(),
            vec![good, video, weak],
            "{} frames",
            ts.len()
        );
        assert_eq!(hits[1].frame_ts, Some(ts[best]), "the best frame's moment");
        assert!((hits[1].score - 0.28).abs() < 1e-5);
        assert_eq!(hits[0].frame_ts, None);
    }
}

#[tokio::test]
async fn dense_videos_filling_the_top_still_yield_distinct_assets() {
    let (_tmp, config) = temp_db();
    let repo = AssetsRepo::new(eidetic_db::connect(&config).await.expect("connect"));
    let ts = eidetic_ingest::video::embed_sample_timestamps(Some(240.0), &[]);
    let mut videos = Vec::new();
    for v in 0..20u8 {
        let id = insert(
            &repo,
            NewAsset {
                hash: format!("{:064x}", 0x1000 + v as u32),
                ..media('a', &format!("v{v}.mp4"), "video/mp4")
            },
        )
        .await;
        // Every frame of every video beats every photo.
        let top = 0.9 - 0.004 * v as f32;
        repo.store_frame_embeddings(id, &frames_under(&ts, top, v as usize), PINNED)
            .await
            .expect("frames");
        videos.push(id);
    }
    let mut photos = Vec::new();
    for p in 0..5u8 {
        let id = insert(
            &repo,
            NewAsset {
                hash: format!("{:064x}", 0x2000 + p as u32),
                ..media('a', &format!("p{p}.jpg"), "image/jpeg")
            },
        )
        .await;
        repo.store_embedding(id, &scoring(0.5 - 0.05 * p as f32), PINNED)
            .await
            .expect("photo");
        photos.push(id);
    }

    let hits = repo
        .search_similar(&QUERY, PINNED, 10, None, &Default::default())
        .await
        .expect("search");
    assert_eq!(hits.iter().map(|h| h.id).collect::<Vec<_>>(), videos[..10]);
    assert!(hits.windows(2).all(|w| w[0].score >= w[1].score));

    let all = repo
        .search_similar(&QUERY, PINNED, 100, None, &Default::default())
        .await
        .expect("search");
    let want: Vec<_> = videos.iter().chain(&photos).copied().collect();
    assert_eq!(all.iter().map(|h| h.id).collect::<Vec<_>>(), want);

    // A photos-only filter still finds the photos under all those frames.
    let allowed: std::collections::HashSet<_> = photos.iter().copied().collect();
    let only = repo
        .search_similar(&QUERY, PINNED, 3, Some(&allowed), &Default::default())
        .await
        .expect("search");
    assert_eq!(only.iter().map(|h| h.id).collect::<Vec<_>>(), photos[..3]);
}

#[tokio::test]
async fn search_skips_other_widths_and_fails_on_a_corrupt_vector_it_would_rank() {
    let (_tmp, config) = temp_db();
    let pool = eidetic_db::connect(&config).await.expect("connect");
    let repo = AssetsRepo::new(pool.clone());
    let photo = insert(&repo, media('a', "a.jpg", "image/jpeg")).await;
    let wide = insert(&repo, media('b', "b.jpg", "image/jpeg")).await;
    let video = insert(&repo, media('c', "c.mp4", "video/mp4")).await;
    repo.store_embedding(photo, &scoring(0.5), PINNED)
        .await
        .expect("photo");
    repo.store_embedding(wide, &[1.0, 0.0, 0.0], PINNED)
        .await
        .expect("wide");
    repo.store_frame_embeddings(
        video,
        &[scored_frame(1.0, 0.4), scored_frame(2.0, 0.6)],
        PINNED,
    )
    .await
    .expect("video");

    let hits = repo
        .search_similar(&QUERY, PINNED, 10, None, &Default::default())
        .await
        .expect("search");
    assert_eq!(
        hits.iter().map(|h| h.id).collect::<Vec<_>>(),
        vec![video, photo],
        "the 3-wide row is skipped, not ranked"
    );

    sqlx::query("UPDATE frame_embeddings SET vector = x'000102' WHERE ts_secs = 1.0")
        .execute(&pool)
        .await
        .expect("corrupt");
    let err = repo
        .search_similar(&QUERY, PINNED, 10, None, &Default::default())
        .await;
    assert!(
        matches!(
            err,
            Err(eidetic_db::Error::CorruptRow {
                table: "frame_embeddings",
                ..
            })
        ),
        "a corrupt frame fails the search"
    );
    let photos_only: std::collections::HashSet<_> = [photo].into_iter().collect();
    let hits = repo
        .search_similar(&QUERY, PINNED, 10, Some(&photos_only), &Default::default())
        .await
        .expect("a filtered-out corrupt row is never decoded");
    assert_eq!(hits.iter().map(|h| h.id).collect::<Vec<_>>(), vec![photo]);
}

/// `media` with its own hash and storage path, so assets can share a name.
fn named(hash: &str, dir: &str, name: &str, mime: &str) -> NewAsset {
    NewAsset {
        hash: hash.to_string(),
        storage_path: PathBuf::from(format!("/lib/{dir}/{name}")),
        ..media('0', name, mime)
    }
}

/// A 64-hex hash that starts with `prefix`, padded with `pad`.
fn hash_from(prefix: &str, pad: char) -> String {
    format!("{prefix}{}", pad.to_string().repeat(64 - prefix.len()))
}

#[tokio::test]
async fn find_assets_matches_an_id_a_hash_prefix_a_path_and_a_name() {
    let (_tmp, config) = temp_db();
    let repo = AssetsRepo::new(eidetic_db::connect(&config).await.expect("connect"));
    let mov = insert(
        &repo,
        named(
            &hash_from("a1b2c3d4", '1'),
            "a",
            "IMG_2201.MOV",
            "video/quicktime",
        ),
    )
    .await;
    let other = insert(
        &repo,
        named(
            &hash_from("a1b2c3d4ff", '2'),
            "b",
            "IMG_2201.MOV",
            "video/quicktime",
        ),
    )
    .await;
    let heic = insert(
        &repo,
        named(
            &hash_from("bbbbbbbb", '3'),
            "c",
            "IMG_2201.HEIC",
            "image/heic",
        ),
    )
    .await;
    let edited = insert(
        &repo,
        named(
            &hash_from("cccccccc", '4'),
            "d",
            "IMG_2201.edited.jpg",
            "image/jpeg",
        ),
    )
    .await;
    let lookalike = insert(
        &repo,
        named(
            &hash_from("dddddddd", '5'),
            "e",
            "IMGx2201.jpg",
            "image/jpeg",
        ),
    )
    .await;
    // Sorted, so the assertions do not depend on the insertion clock.
    let find = async |needle: &str| -> Vec<eidetic_core::AssetId> {
        let mut ids: Vec<_> = repo
            .find_assets(needle)
            .await
            .expect("find")
            .into_iter()
            .map(|d| d.id)
            .collect();
        ids.sort_by_key(|id| id.to_string());
        ids
    };
    let sorted = |mut ids: Vec<eidetic_core::AssetId>| {
        ids.sort_by_key(|id| id.to_string());
        ids
    };

    assert_eq!(find(&mov.to_string()).await, vec![mov]);
    // A shared prefix names both, in any case; a longer one names one.
    assert_eq!(find("A1B2C3D4").await, sorted(vec![mov, other]));
    assert_eq!(find("a1b2c3d4ff").await, vec![other]);
    // Seven hex digits are too short to be a prefix.
    assert!(find("a1b2c3d").await.is_empty());
    assert_eq!(find("/lib/c/IMG_2201.HEIC").await, vec![heic]);
    // Any case, with or without the extension; only the last one drops,
    // and `_` is a plain character, not a wildcard.
    assert_eq!(find("img_2201").await, sorted(vec![mov, other, heic]));
    assert_eq!(find("img_2201.mov").await, sorted(vec![mov, other]));
    assert_eq!(find("IMG_2201.edited").await, vec![edited]);
    assert_eq!(find("imgx2201").await, vec![lookalike]);
    assert!(find("IMG_9999").await.is_empty());

    let names = repo
        .fetch_original_filenames(&[heic, lookalike, eidetic_core::AssetId::new()])
        .await
        .expect("names");
    assert_eq!(names.len(), 2);
    assert_eq!(names[&heic], "IMG_2201.HEIC");
    assert_eq!(names[&lookalike], "IMGx2201.jpg");
}
