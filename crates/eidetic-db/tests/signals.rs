//! Quality signals (goals-v0.9.md phase 2) against a real temporary SQLite
//! database: per-moment motion persistence, the legacy/unknown distinction,
//! the migration over an existing library, and batched signal lookup with
//! embedding-identity checks. Vectors are hand-written; no model runs.

use eidetic_core::{AssetId, Config};
use eidetic_db::{AssetsRepo, InsertOutcome, MomentKey, NewAsset, NewFrame};
use std::path::PathBuf;

/// Pinned identity, as the embed pass stores it (ADR-0013).
const MODEL: &str = "siglip2-base-patch16-256@d1114256522a37ffa257a0a58017348ab0058db2";
/// The same variant before revisions were pinned: a different identity.
const LEGACY: &str = "siglip2-base-patch16-256";

fn temp_db() -> (tempfile::TempDir, Config) {
    let dir = tempfile::tempdir().expect("tempdir");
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

fn asset(n: u8, mime: &str) -> NewAsset {
    NewAsset {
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
        thumbnails_generated: false,
        duration_secs: mime.starts_with("video/").then_some(10.0),
        video_codec: None,
        pixel_width: None,
        pixel_height: None,
    }
}

async fn insert(repo: &AssetsRepo, n: u8, mime: &str) -> AssetId {
    match repo.insert_asset(asset(n, mime)).await.expect("insert") {
        InsertOutcome::Inserted(id) => id,
        InsertOutcome::Existing(_) => panic!("fresh database"),
    }
}

fn frame(ts: f64, v: [f32; 2], motion: Option<f32>) -> NewFrame {
    NewFrame {
        ts_secs: ts,
        vector: v.to_vec(),
        motion,
        sideways: None,
    }
}

#[tokio::test]
async fn measured_zero_unmeasured_and_photos_stay_distinct() {
    let (_tmp, config) = temp_db();
    let repo = AssetsRepo::new(eidetic_db::connect(&config).await.expect("connect"));
    let photo = insert(&repo, 1, "image/jpeg").await;
    let video = insert(&repo, 2, "video/mp4").await;
    repo.store_embedding(photo, &[1.0, 0.0], MODEL)
        .await
        .unwrap();
    repo.store_frame_embeddings(
        video,
        &[
            frame(1.0, [1.0, 0.0], Some(0.0)),
            frame(5.0, [0.0, 1.0], Some(0.4)),
            frame(9.0, [0.6, 0.8], None),
        ],
        MODEL,
    )
    .await
    .unwrap();

    let got = repo
        .fetch_moment_signals(
            MODEL,
            &[
                MomentKey {
                    asset: photo,
                    at: None,
                },
                MomentKey {
                    asset: video,
                    at: Some(1.2),
                },
                MomentKey {
                    asset: video,
                    at: Some(4.0),
                },
                MomentKey {
                    asset: video,
                    at: Some(8.5),
                },
                MomentKey {
                    asset: AssetId::new(),
                    at: None,
                },
            ],
        )
        .await
        .unwrap();

    assert_eq!(got[0].motion, None, "a photo is never a measured video");
    assert_eq!(got[0].ts_secs, None);
    assert_eq!(got[0].embedding.as_deref(), Some(&[1.0, 0.0][..]));
    assert_eq!(
        got[1].motion,
        Some(0.0),
        "measured still shot is 0, not unknown"
    );
    assert_eq!(got[1].ts_secs, Some(1.0), "nearest sampled frame");
    assert_eq!(got[2].motion, Some(0.4));
    assert_eq!(got[3].motion, None, "unmeasured stays unknown");
    assert_eq!(got[3].embedding.as_deref(), Some(&[0.6, 0.8][..]));
    assert!(got[4].embedding.is_none() && got[4].other_model.is_none());
}

#[tokio::test]
async fn other_models_are_never_compared_and_bad_signals_are_refused() {
    let (_tmp, config) = temp_db();
    let repo = AssetsRepo::new(eidetic_db::connect(&config).await.expect("connect"));
    let photo = insert(&repo, 1, "image/jpeg").await;
    let video = insert(&repo, 2, "video/mp4").await;
    repo.store_embedding(photo, &[1.0, 0.0], "siglip2-large-patch16-384")
        .await
        .unwrap();
    repo.store_embedding(video, &[f32::NAN, 0.0], MODEL)
        .await
        .unwrap();
    let legacy = insert(&repo, 3, "image/jpeg").await;
    repo.store_embedding(legacy, &[1.0, 0.0], LEGACY)
        .await
        .unwrap();

    let got = repo
        .fetch_moment_signals(
            MODEL,
            &[
                MomentKey {
                    asset: photo,
                    at: None,
                },
                MomentKey {
                    asset: video,
                    at: None,
                },
                MomentKey {
                    asset: legacy,
                    at: None,
                },
            ],
        )
        .await
        .unwrap();
    assert!(
        got[2].embedding.is_none(),
        "an unpinned legacy row is not the pinned model"
    );
    assert_eq!(got[2].other_model.as_deref(), Some(LEGACY));
    assert!(got[0].embedding.is_none());
    assert_eq!(
        got[0].other_model.as_deref(),
        Some("siglip2-large-patch16-384")
    );
    assert!(
        got[1].embedding.is_none(),
        "non-finite vectors are unusable"
    );

    for bad in [f32::NAN, f32::INFINITY, -0.1, 1.5] {
        let err = repo
            .store_frame_embeddings(video, &[frame(1.0, [1.0, 0.0], Some(bad))], MODEL)
            .await
            .unwrap_err();
        assert!(
            matches!(err, eidetic_db::Error::InvalidSignal { .. }),
            "{bad}: {err}"
        );
        let err = repo.store_frame_motion(video, &[(1.0, bad)]).await;
        assert!(err.is_err(), "{bad} accepted by the backfill path");
    }
    assert!(
        repo.fetch_motion_backlog().await.unwrap().is_empty(),
        "a refused store writes nothing"
    );
}

#[tokio::test]
async fn backfill_lists_only_unmeasured_moments_and_fills_them_in_place() {
    let (_tmp, config) = temp_db();
    let repo = AssetsRepo::new(eidetic_db::connect(&config).await.expect("connect"));
    let video = insert(&repo, 2, "video/mp4").await;
    repo.store_frame_embeddings(
        video,
        &[
            frame(1.0, [1.0, 0.0], Some(0.2)),
            frame(5.0, [0.0, 1.0], None),
        ],
        MODEL,
    )
    .await
    .unwrap();

    let backlog = repo.fetch_motion_backlog().await.unwrap();
    assert_eq!(backlog.len(), 1);
    assert_eq!(backlog[0].id, video);
    assert_eq!(backlog[0].timestamps, vec![5.0]);
    assert_eq!(backlog[0].duration_secs, Some(10.0));

    repo.store_frame_motion(video, &[(5.0, 0.0)]).await.unwrap();
    assert!(repo.fetch_motion_backlog().await.unwrap().is_empty());
    let got = repo
        .fetch_moment_signals(
            MODEL,
            &[MomentKey {
                asset: video,
                at: Some(5.0),
            }],
        )
        .await
        .unwrap();
    assert_eq!(got[0].motion, Some(0.0));
    assert_eq!(
        got[0].embedding.as_deref(),
        Some(&[0.0, 1.0][..]),
        "backfill leaves the embedding alone"
    );
}

/// A library created before migration 011 keeps every frame, and each one
/// reads back as "not measured" — never as a still shot.
#[tokio::test]
async fn migration_keeps_existing_frames_as_unmeasured() {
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
        .unwrap();
    let mut before = sqlx::migrate!("../../migrations");
    before.migrations = std::borrow::Cow::Owned(
        before
            .migrations
            .iter()
            .filter(|m| m.version <= 10)
            .cloned()
            .collect(),
    );
    before.run(&pool).await.expect("migrations 001-010");
    let id = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO assets (id, hash, original_filename, storage_path, file_size, mime_type) \
         VALUES (?, ?, 'old.mp4', '/library/old.mp4', 1, 'video/mp4')",
    )
    .bind(&id)
    .bind("ab".repeat(32))
    .execute(&pool)
    .await
    .unwrap();
    let blob: Vec<u8> = [1.0f32, 0.0].iter().flat_map(|x| x.to_le_bytes()).collect();
    sqlx::query(
        "INSERT INTO frame_embeddings (asset_id, ts_secs, dim, vector, model_id) \
         VALUES (?, 2.0, 2, ?, ?)",
    )
    .bind(&id)
    .bind(blob)
    .bind(MODEL)
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;

    let repo = AssetsRepo::new(eidetic_db::connect(&config).await.expect("migrate to 011"));
    let asset = AssetId::from(uuid::Uuid::parse_str(&id).unwrap());
    let backlog = repo.fetch_motion_backlog().await.unwrap();
    assert_eq!(backlog.len(), 1, "the legacy moment is listed for backfill");
    assert_eq!(backlog[0].timestamps, vec![2.0]);
    let got = repo
        .fetch_moment_signals(
            MODEL,
            &[MomentKey {
                asset,
                at: Some(2.0),
            }],
        )
        .await
        .unwrap();
    assert_eq!(got[0].motion, None);
    assert_eq!(got[0].embedding.as_deref(), Some(&[1.0, 0.0][..]));
}

/// Orientation scores (migrations 012 and 013): stored with the frame or
/// backfilled onto it, read back per clip only from the asking model's rows,
/// and listed as a backlog until scored. A row from before the upside-down
/// score is backlog and unread. Non-finite scores are refused.
#[tokio::test]
async fn sideways_scores_round_trip_per_model_and_backfill_their_backlog() {
    let (_tmp, config) = temp_db();
    let pool = eidetic_db::connect(&config).await.expect("connect");
    let repo = AssetsRepo::new(pool.clone());
    let scored = insert(&repo, 1, "video/mp4").await;
    let unscored = insert(&repo, 2, "video/mp4").await;
    let legacy = insert(&repo, 3, "video/mp4").await;
    let with = |ts: f64, s: [f32; 4]| NewFrame {
        sideways: Some(s),
        ..frame(ts, [1.0, 0.0], None)
    };
    repo.store_frame_embeddings(
        scored,
        &[
            with(1.0, [0.01, 0.02, 0.0, -0.02]),
            with(4.0, [0.03, 0.04, 0.01, 0.015]),
        ],
        MODEL,
    )
    .await
    .unwrap();
    repo.store_frame_embeddings(
        unscored,
        &[frame(1.0, [1.0, 0.0], None), frame(4.0, [0.0, 1.0], None)],
        MODEL,
    )
    .await
    .unwrap();
    repo.store_frame_embeddings(legacy, &[with(2.0, [0.5, 0.5, 0.5, 0.5])], LEGACY)
        .await
        .unwrap();

    let got = repo
        .fetch_clip_sideways(MODEL, &[scored, unscored, legacy])
        .await
        .unwrap();
    assert_eq!(got.len(), 1, "unscored and other-model clips are absent");
    assert_eq!(
        got[&scored],
        vec![[0.01, 0.02, 0.0, -0.02], [0.03, 0.04, 0.01, 0.015]]
    );
    assert!(
        repo.fetch_clip_sideways(MODEL, &[])
            .await
            .unwrap()
            .is_empty()
    );

    // Only the active model's unscored moments are backlog.
    let backlog = repo.fetch_sideways_backlog(MODEL).await.unwrap();
    assert_eq!(backlog.len(), 1);
    assert_eq!(backlog[0].id, unscored);
    assert_eq!(backlog[0].timestamps, vec![1.0, 4.0]);

    // Backfill one moment: the other stays backlog, embeddings untouched.
    repo.store_frame_sideways(unscored, MODEL, &[(4.0, [0.2, 0.1, 0.3, 0.0])])
        .await
        .unwrap();
    assert_eq!(
        repo.fetch_sideways_backlog(MODEL).await.unwrap()[0].timestamps,
        vec![1.0]
    );
    assert_eq!(
        repo.fetch_clip_sideways(MODEL, &[unscored]).await.unwrap()[&unscored],
        vec![[0.2, 0.1, 0.3, 0.0]]
    );
    let sig = repo
        .fetch_moment_signals(
            MODEL,
            &[MomentKey {
                asset: unscored,
                at: Some(4.0),
            }],
        )
        .await
        .unwrap();
    assert_eq!(sig[0].embedding.as_deref(), Some(&[0.0, 1.0][..]));

    // A backfill written for another model's rows touches nothing.
    repo.store_frame_sideways(unscored, LEGACY, &[(1.0, [0.9, 0.9, 0.9, 0.9])])
        .await
        .unwrap();
    assert_eq!(
        repo.fetch_sideways_backlog(MODEL).await.unwrap()[0].timestamps,
        vec![1.0]
    );

    // Non-finite scores never reach the database.
    assert!(
        repo.store_frame_embeddings(scored, &[with(1.0, [0.0, 0.0, 0.0, f32::NAN])], MODEL)
            .await
            .is_err()
    );
    assert!(
        repo.store_frame_sideways(unscored, MODEL, &[(1.0, [0.0, f32::INFINITY, 0.0, 0.0])])
            .await
            .is_err()
    );
    assert_eq!(
        repo.fetch_clip_sideways(MODEL, &[scored]).await.unwrap()[&scored].len(),
        2,
        "the refused rewrite left the stored frames alone"
    );

    // A frame scored before migration 013 has the sideways scores but no
    // upside-down one: unread, and backlog until all four are scored again.
    sqlx::query("UPDATE frame_embeddings SET upside_down = NULL WHERE ts_secs = 4.0")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        repo.fetch_clip_sideways(MODEL, &[scored]).await.unwrap()[&scored].len(),
        1
    );
    let backlog = repo.fetch_sideways_backlog(MODEL).await.unwrap();
    assert!(
        backlog
            .iter()
            .any(|b| b.id == scored && b.timestamps == vec![4.0])
    );
}

/// `check_model`: an empty library passes, a library embedded only by
/// another model is refused with the "run `eidetic embed`" error (naming
/// both ids), and one frame from the active model is enough to pass.
#[tokio::test]
async fn check_model_refuses_a_library_embedded_by_another_model() {
    let (_tmp, config) = temp_db();
    let repo = AssetsRepo::new(eidetic_db::connect(&config).await.expect("connect"));
    const SO400M: &str = "siglip2-so400m-patch14-384@8ecf3f2bbb135bec33f4bb721c11479bf6a8a254";
    repo.check_model(SO400M)
        .await
        .expect("an empty library passes");

    let photo = insert(&repo, 1, "image/jpeg").await;
    repo.store_embedding(photo, &[1.0, 0.0], MODEL)
        .await
        .unwrap();
    match repo.check_model(SO400M).await {
        Err(eidetic_db::Error::ModelMismatch { active, stored }) => {
            assert_eq!(active, SO400M);
            assert_eq!(stored, MODEL);
        }
        other => panic!("expected a model mismatch, got {other:?}"),
    }
    repo.check_model(MODEL)
        .await
        .expect("the stored model passes");

    let video = insert(&repo, 2, "video/mp4").await;
    repo.store_frame_embeddings(
        video,
        &[NewFrame {
            ts_secs: 1.0,
            vector: vec![0.0, 1.0],
            motion: None,
            sideways: None,
        }],
        SO400M,
    )
    .await
    .unwrap();
    repo.check_model(SO400M)
        .await
        .expect("one video frame from the active model is enough");
}

/// Photo orientation scores (migration 014): stored on the photo's
/// embedding from the asking model, read back per photo, listed as backlog
/// until scored, and cleared when the embedding is replaced (they belong to
/// the vector).
#[tokio::test]
async fn photo_orientation_scores_round_trip_and_clear_on_re_embed() {
    let (_tmp, config) = temp_db();
    let repo = AssetsRepo::new(eidetic_db::connect(&config).await.expect("connect"));
    let photo = insert(&repo, 1, "image/jpeg").await;
    let video = insert(&repo, 2, "video/mp4").await;
    repo.store_embedding(photo, &[1.0, 0.0], MODEL)
        .await
        .unwrap();
    repo.store_embedding(video, &[1.0, 0.0], MODEL)
        .await
        .unwrap();

    let backlog = repo.fetch_photo_sideways_backlog(MODEL).await.unwrap();
    assert_eq!(
        backlog.iter().map(|b| b.0).collect::<Vec<_>>(),
        vec![photo],
        "photos only"
    );
    assert!(
        repo.fetch_photo_sideways_backlog(LEGACY)
            .await
            .unwrap()
            .is_empty()
    );

    let s = [0.02, 0.03, 0.004, -0.01];
    repo.store_photo_sideways(photo, MODEL, s).await.unwrap();
    assert!(
        repo.fetch_photo_sideways_backlog(MODEL)
            .await
            .unwrap()
            .is_empty()
    );
    let got = repo
        .fetch_photo_sideways(MODEL, &[photo, video])
        .await
        .unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[&photo], s);
    assert!(
        repo.fetch_photo_sideways(LEGACY, &[photo])
            .await
            .unwrap()
            .is_empty()
    );

    // Scores for another model's row are not written; non-finite ones refused.
    repo.store_photo_sideways(photo, LEGACY, [0.9; 4])
        .await
        .unwrap();
    assert_eq!(
        repo.fetch_photo_sideways(MODEL, &[photo]).await.unwrap()[&photo],
        s
    );
    assert!(
        repo.store_photo_sideways(photo, MODEL, [f32::NAN, 0.0, 0.0, 0.0])
            .await
            .is_err()
    );

    // Re-embedding replaces the vector, so the scores go back to backlog.
    repo.store_embedding(photo, &[0.0, 1.0], MODEL)
        .await
        .unwrap();
    assert!(
        repo.fetch_photo_sideways(MODEL, &[photo])
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        repo.fetch_photo_sideways_backlog(MODEL)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn pixel_sizes_come_back_for_probed_videos_only() {
    let (_tmp, config) = temp_db();
    let repo = AssetsRepo::new(eidetic_db::connect(&config).await.expect("connect"));
    let wide = insert(&repo, 1, "video/mp4").await;
    let tall = insert(&repo, 2, "video/quicktime").await;
    let unprobed = insert(&repo, 3, "video/mp4").await;
    let photo = insert(&repo, 4, "image/jpeg").await;
    for (id, codec, w, h) in [(wide, "h264", 3840, 2160), (tall, "hevc", 1080, 1920)] {
        let meta = eidetic_db::VideoMeta {
            duration_secs: Some(10.0),
            video_codec: Some(codec.into()),
            pixel_width: Some(w),
            pixel_height: Some(h),
            ..Default::default()
        };
        repo.update_video_probe(id, &meta).await.unwrap();
    }

    let got = repo
        .fetch_pixel_sizes(&[wide, tall, unprobed, photo, AssetId::new()])
        .await
        .unwrap();
    assert_eq!(got.len(), 2, "{got:?}");
    assert_eq!(got[&wide], (3840, 2160));
    assert_eq!(got[&tall], (1080, 1920));
    assert!(repo.fetch_pixel_sizes(&[]).await.unwrap().is_empty());
}
