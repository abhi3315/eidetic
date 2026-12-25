use crate::vector::{self, BruteForce, VectorIndex};
use chrono::{DateTime, Utc};
use eidetic_core::AssetId;
use sqlx::SqlitePool;
use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct NewAsset {
    pub hash: String,
    pub original_filename: String,
    pub storage_path: PathBuf,
    pub file_size: u64,
    pub mime_type: Option<String>,
    pub date_taken: Option<DateTime<Utc>>,
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,
    pub camera_make: Option<String>,
    pub camera_model: Option<String>,
    pub lens_make: Option<String>,
    pub lens_model: Option<String>,
    pub focal_length: Option<f32>,
    pub focal_length_35mm: Option<f32>,
    pub aperture: Option<f32>,
    pub shutter: Option<String>,
    pub iso: Option<i32>,
    pub orientation: Option<i16>,
    pub altitude: Option<f64>,
    pub gps_direction: Option<f64>,
    pub exif_raw: Option<serde_json::Value>,
    pub country_code: Option<String>,
    pub country_name: Option<String>,
    pub admin1: Option<String>,
    pub place: Option<String>,
    pub place_distance_m: Option<f32>,
    pub thumbnails_generated: bool,
    /// Video-only (ffprobe, ADR-0011); all None for images.
    pub duration_secs: Option<f64>,
    pub video_codec: Option<String>,
    pub pixel_width: Option<i64>,
    pub pixel_height: Option<i64>,
}

/// A video's probed metadata for [`AssetsRepo::update_video_probe`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VideoMeta {
    pub duration_secs: Option<f64>,
    pub video_codec: Option<String>,
    pub pixel_width: Option<i64>,
    pub pixel_height: Option<i64>,
    pub camera_make: Option<String>,
    pub camera_model: Option<String>,
    /// The container tags, stored in `exif_raw`.
    pub raw: Option<serde_json::Value>,
}

/// What [`AssetsRepo::fetch_origin_facts`] returns for one asset: the
/// stored facts that say whose footage it is.
#[derive(Clone, Debug, PartialEq)]
pub struct OriginRow {
    pub original_filename: String,
    pub mime_type: Option<String>,
    /// The file to read the original from: the stored `storage_path`, which
    /// a caller points at where a referenced original is now
    /// ([`crate::RootsRepo::originals`]), or None when it cannot be read
    /// (offline).
    pub storage_path: Option<PathBuf>,
    pub camera_make: Option<String>,
    pub exif_raw: Option<serde_json::Value>,
    /// Display size; stored for videos only.
    pub pixel_width: Option<i64>,
    pub pixel_height: Option<i64>,
}

#[derive(Debug)]
pub enum InsertOutcome {
    Inserted(AssetId),
    Existing(AssetId),
}

/// Asset CRUD + search over the embedded SQLite database.
///
/// Vector ranking is delegated to a [`VectorIndex`] so the strategy can change
/// without touching callers (ADR-0005).
pub struct AssetsRepo {
    pool: SqlitePool,
    index: Box<dyn VectorIndex>,
}

/// Library totals, with embedding readiness measured against the model id
/// passed to [`AssetsRepo::fetch_stats`].
pub struct LibraryStats {
    pub total: i64,
    pub images: i64,
    pub videos: i64,
    /// Assets with any stored embedding, whichever model produced it.
    pub embedded: i64,
    /// Images `eidetic embed` would process for the model: exactly
    /// [`AssetsRepo::fetch_unembedded`]'s backlog.
    pub pending_images: i64,
    /// Videos `eidetic embed` would process for the model: exactly
    /// [`AssetsRepo::fetch_videos_unembedded`]'s backlog. That includes
    /// videos whose frames were sampled by an older sampler
    /// ([`FRAME_SAMPLING`]); search still ranks those by their old frames.
    pub pending_videos: i64,
    pub thumbnails_pending: i64,
    pub total_bytes: i64,
    pub earliest: Option<DateTime<Utc>>,
    pub latest: Option<DateTime<Utc>>,
}

impl LibraryStats {
    /// Assets with nothing left for `eidetic embed` to do under the model the
    /// stats were fetched for. Search can rank these, and also the pending
    /// videos that are only waiting to be re-sampled.
    pub fn ready(&self) -> i64 {
        (self.images - self.pending_images) + (self.videos - self.pending_videos)
    }
}

/// The embed backlog for images, as a `FROM … WHERE …` tail over `assets a`.
/// `fetch_unembedded` selects rows from it and `fetch_stats` counts it, so the
/// two can never disagree. Exactly one placeholder: the model id.
///
/// `IS NOT` rather than `!=`: a row with a NULL `model_id` belongs to no
/// model, so it is pending work, not a finished asset.
const PENDING_IMAGES: &str = "FROM assets a \
     LEFT JOIN embeddings e ON e.asset_id = a.id \
     WHERE (e.asset_id IS NULL OR e.model_id IS NOT ?) AND a.mime_type LIKE 'image/%'";

/// The version of the embed pass's frame sampler
/// (`eidetic_ingest::video::embed_sample_timestamps`) that
/// [`AssetsRepo::store_frame_embeddings`] records on every frame. A video
/// whose frames carry an older version (NULL: written before migration 015,
/// version 1) is back in the embed backlog until it is re-sampled. Bump it
/// with any change to that sampler's output.
pub const FRAME_SAMPLING: i64 = 2;

/// Vector rows [`AssetsRepo::search_similar`] reads and scores at a time.
const SEARCH_PAGE_ROWS: usize = 4096;

/// A bound on one video's stored frames (the embed sampler keeps at most
/// 60), so a filtered search that looks up `page_rows / VIDEO_FRAMES_BOUND`
/// assets at a time reads at most a page of rows.
const VIDEO_FRAMES_BOUND: usize = 64;

/// One page of a model's photo rows after a rowid, in storage order.
/// `+model_id` keeps SQLite off the model index, which would have to sort
/// every page. Placeholders: model id, last rowid read, page size.
const PHOTO_PAGE: &str = "SELECT rowid, asset_id, vector FROM embeddings \
     WHERE +model_id = ? AND rowid > ? ORDER BY rowid LIMIT ?";

/// One page of a model's frame rows after an `(asset_id, ts_secs)` key, in
/// primary-key order; `+model_id` as in [`PHOTO_PAGE`]. Placeholders: model
/// id, last asset id and timestamp read, page size.
const FRAME_PAGE: &str = "SELECT asset_id, ts_secs, vector FROM frame_embeddings \
     WHERE +model_id = ? AND (asset_id, ts_secs) > (?, ?) \
     ORDER BY asset_id, ts_secs LIMIT ?";

/// The photo and frame rows of `n` given assets from one model, looked up by
/// primary key (`+model_id` keeps SQLite off the model indexes). A photo row
/// has a NULL timestamp. Placeholders: model id, the `n` ids, then both again.
fn allowed_rows_sql(n: usize) -> String {
    let marks = std::iter::repeat_n("?", n).collect::<Vec<_>>().join(", ");
    format!(
        "SELECT asset_id, NULL, vector FROM embeddings \
         WHERE +model_id = ? AND asset_id IN ({marks}) \
         UNION ALL \
         SELECT asset_id, ts_secs, vector FROM frame_embeddings \
         WHERE +model_id = ? AND asset_id IN ({marks})"
    )
}

/// The embed backlog for videos: no frame from the model sampled by the
/// current [`FRAME_SAMPLING`]. Read by `fetch_videos_unembedded` and
/// `fetch_stats`, like [`PENDING_IMAGES`]. Two placeholders: the model id,
/// then [`FRAME_SAMPLING`].
///
/// A version rather than a stored-count check: the count the sampler wants
/// depends on scene detection, and a video whose tail does not decode keeps
/// fewer frames than wanted, so a count rule would re-embed it every run.
const PENDING_VIDEOS: &str = "FROM assets a \
     LEFT JOIN (SELECT DISTINCT asset_id FROM frame_embeddings \
                WHERE model_id = ? AND sampling >= ?) fe \
            ON fe.asset_id = a.id \
     WHERE fe.asset_id IS NULL AND a.mime_type LIKE 'video/%'";

#[derive(Clone)]
pub struct SearchResult {
    pub id: AssetId,
    /// The content hash: what the asset's thumbnails are named by, whatever
    /// its storage path looks like.
    pub hash: eidetic_core::Sha256,
    pub storage_path: PathBuf,
    pub score: f32,
    /// For videos: the timestamp (seconds) of the best-matching sampled
    /// frame — the moment to jump to, and the reel generator's cut point.
    /// None for images.
    pub frame_ts: Option<f64>,
    /// Video duration in seconds (probe metadata); None for images.
    pub duration_secs: Option<f64>,
    /// The matching spoken snippet when this hit came from a transcript
    /// (goals-v0.5.md #4). Recall fuel, not display text — shown as
    /// context, never as subtitles.
    pub speech: Option<String>,
    pub mime_type: Option<String>,
    pub file_size: i64,
    pub thumbnails_generated: bool,
    pub date_taken: Option<DateTime<Utc>>,
    pub camera_make: Option<String>,
    pub camera_model: Option<String>,
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,
}

/// An asset as a hit nothing scored: score 0, no matched frame, no speech.
impl From<AssetDetail> for SearchResult {
    fn from(d: AssetDetail) -> Self {
        SearchResult {
            id: d.id,
            hash: d.hash,
            storage_path: d.storage_path,
            score: 0.0,
            frame_ts: None,
            duration_secs: d.duration_secs,
            speech: None,
            mime_type: d.mime_type,
            file_size: d.file_size,
            thumbnails_generated: d.thumbnails_generated,
            date_taken: d.date_taken,
            camera_make: d.camera_make,
            camera_model: d.camera_model,
            latitude: d.latitude,
            longitude: d.longitude,
        }
    }
}

/// Filesystem residue of one asset, for `eidetic rm`.
#[derive(Debug)]
pub struct RemovalManifest {
    pub id: AssetId,
    pub hash: eidetic_core::Sha256,
    pub original_filename: String,
    pub storage_path: PathBuf,
    pub playback_path: Option<PathBuf>,
    pub face_ids: Vec<eidetic_core::FaceId>,
    /// The original is referenced in place (ADR-0016), so `rm` must not
    /// delete `storage_path`.
    pub referenced: bool,
    /// Every file inside a library root known to hold the asset's bytes,
    /// as (root directory, file), whatever the asset's mode: `rm` leaves
    /// them all in place and says where they are.
    pub locations: Vec<(PathBuf, PathBuf)>,
}

/// Structured search filters combined with semantic ranking (v0.7.1).
#[derive(Debug, Default, Clone)]
pub struct SearchFilters {
    /// Person name substring (matches named persons whose faces are in the
    /// asset).
    pub person: Option<String>,
    /// RFC3339 lower bound on date_taken (falling back to import time).
    pub after: Option<DateTime<Utc>>,
    /// RFC3339 upper bound, exclusive.
    pub before: Option<DateTime<Utc>>,
    /// Substring over place / state / country.
    pub place: Option<String>,
    /// "image" or "video".
    pub kind: Option<String>,
    /// Assets never to return, however well they rank (the reel planner's
    /// offline originals). Not a SQL filter: ranking skips them, so a page
    /// still fills from the rest.
    pub exclude: std::collections::HashSet<AssetId>,
}

impl SearchFilters {
    /// No SQL filter is set; [`Self::exclude`] is not one.
    pub fn is_empty(&self) -> bool {
        self.person.is_none()
            && self.after.is_none()
            && self.before.is_none()
            && self.place.is_none()
            && self.kind.is_none()
    }
}

#[derive(Debug, Clone)]
pub struct DavAsset {
    pub id: AssetId,
    pub original_filename: String,
    pub storage_path: PathBuf,
    pub file_size: i64,
    pub mime_type: Option<String>,
    pub taken: DateTime<Utc>,
}

#[derive(Debug)]
pub struct PlaybackCandidate {
    pub id: AssetId,
    pub hash: eidetic_core::Sha256,
    pub storage_path: PathBuf,
    pub mime_type: String,
    pub video_codec: Option<String>,
    pub duration_secs: Option<f64>,
}

#[derive(Debug)]
pub struct UnthumbnailedAsset {
    pub id: AssetId,
    pub hash: eidetic_core::Sha256,
    pub storage_path: PathBuf,
    pub mime_type: String,
    pub duration_secs: Option<f64>,
}

pub struct RecentAsset {
    pub id: AssetId,
    pub hash: eidetic_core::Sha256,
    pub original_filename: String,
    pub mime_type: String,
    pub thumbnails_generated: bool,
    pub file_size: i64,
    pub imported_at: chrono::DateTime<chrono::Utc>,
}

pub struct AssetDetail {
    pub id: AssetId,
    pub hash: eidetic_core::Sha256,
    pub original_filename: String,
    pub storage_path: PathBuf,
    pub file_size: i64,
    pub mime_type: Option<String>,
    pub imported_at: chrono::DateTime<chrono::Utc>,
    pub date_taken: Option<chrono::DateTime<chrono::Utc>>,
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,
    pub camera_make: Option<String>,
    pub camera_model: Option<String>,
    pub lens_make: Option<String>,
    pub lens_model: Option<String>,
    pub focal_length: Option<f32>,
    pub focal_length_35mm: Option<f32>,
    pub aperture: Option<f32>,
    pub shutter: Option<String>,
    pub iso: Option<i32>,
    pub orientation: Option<i16>,
    pub altitude: Option<f64>,
    pub gps_direction: Option<f64>,
    pub exif_raw: Option<serde_json::Value>,
    pub country_code: Option<String>,
    pub country_name: Option<String>,
    pub admin1: Option<String>,
    pub place: Option<String>,
    pub place_distance_m: Option<f32>,
    pub thumbnails_generated: bool,
    pub duration_secs: Option<f64>,
    pub video_codec: Option<String>,
    pub pixel_width: Option<i64>,
    pub pixel_height: Option<i64>,
    /// Browser-playable MP4 copy, when one has been generated
    /// (goals-v0.5.md #1). None = original is already playable, or the
    /// transcode backfill hasn't run.
    pub playback_path: Option<PathBuf>,
    /// The original is referenced in place inside a library root (ADR-0016)
    /// rather than copied into the library.
    pub referenced: bool,
}

/// One sampled video frame to persist: where it was sampled, its embedding,
/// and the motion measured there (`None` = not measured, stored as NULL).
#[derive(Debug, Clone)]
pub struct NewFrame {
    pub ts_secs: f64,
    pub vector: Vec<f32>,
    pub motion: Option<f32>,
    /// How sideways the frame looks as it is, turned 90° clockwise and
    /// turned 90° counter-clockwise, then how much more upside down it looks
    /// than turned 180° (eidetic-ml's `SidewaysScores`, in that order);
    /// None = not scored.
    pub sideways: Option<[f32; 4]>,
}

/// A video whose embedded moments lack a signal (see
/// [`AssetsRepo::fetch_motion_backlog`], [`AssetsRepo::fetch_sideways_backlog`]).
#[derive(Debug)]
pub struct FrameBacklog {
    pub id: AssetId,
    pub storage_path: PathBuf,
    pub duration_secs: Option<f64>,
    pub timestamps: Vec<f64>,
}

/// Which stored moment to read signals for: a photo (`at: None`) or the
/// video frame nearest `at` seconds.
#[derive(Debug, Clone, Copy)]
pub struct MomentKey {
    pub asset: AssetId,
    pub at: Option<f64>,
}

/// What the library knows about one moment (see
/// [`AssetsRepo::fetch_moment_signals`]). The default — everything `None` —
/// is "no stored row at all".
#[derive(Debug, Clone, Default)]
pub struct MomentSignals {
    /// The sampled frame the signals came from; None for photos.
    pub ts_secs: Option<f64>,
    /// The embedding, only when the active model produced it.
    pub embedding: Option<Vec<f32>>,
    /// Set when a row exists but another model produced it.
    pub other_model: Option<String>,
    /// Measured motion in 0..1; None for photos and unmeasured moments.
    pub motion: Option<f32>,
}

fn check_sideways(id: AssetId, sideways: Option<[f32; 4]>) -> crate::Result<()> {
    match sideways.and_then(|s| s.into_iter().find(|x| !x.is_finite())) {
        Some(bad) => Err(crate::Error::InvalidSignal {
            signal: "sideways",
            value: bad,
            asset: id_text(id),
        }),
        None => Ok(()),
    }
}

fn check_motion(id: AssetId, motion: Option<f32>) -> crate::Result<()> {
    match motion {
        Some(m) if !(m.is_finite() && (0.0..=1.0).contains(&m)) => {
            Err(crate::Error::InvalidSignal {
                signal: "motion",
                value: m,
                asset: id_text(id),
            })
        }
        _ => Ok(()),
    }
}

/// Backlog rows (asset, path, duration, ts) ordered by asset, grouped into
/// one entry per video.
fn group_backlog(rows: Vec<(String, String, Option<f64>, f64)>) -> Vec<FrameBacklog> {
    let mut out: Vec<FrameBacklog> = Vec::new();
    for (id, path, duration_secs, ts) in rows {
        let id = parse_id(&id);
        match out.last_mut() {
            Some(last) if last.id == id => last.timestamps.push(ts),
            _ => out.push(FrameBacklog {
                id,
                storage_path: PathBuf::from(path),
                duration_secs,
                timestamps: vec![ts],
            }),
        }
    }
    out
}

/// UUIDs are stored as lowercase hyphenated TEXT so the database stays
/// readable from the `sqlite3` CLI.
pub(crate) fn id_text(id: AssetId) -> String {
    id.as_uuid().to_string()
}

pub(crate) fn parse_id(raw: &str) -> AssetId {
    let uuid = uuid::Uuid::parse_str(raw)
        .expect("id column holds hyphenated UUID text written by id_text()");
    AssetId::from(uuid)
}

pub(crate) fn parse_hash(raw: &str) -> eidetic_core::Sha256 {
    eidetic_core::Sha256::from_hex(raw)
        .expect("hash column is 64 lowercase hex chars written by our own code")
}

impl AssetsRepo {
    /// Exact brute-force vector search (ADR-0005 default).
    pub fn new(pool: SqlitePool) -> Self {
        Self {
            pool,
            index: Box::new(BruteForce),
        }
    }

    /// Override how search scores each batch of rows it reads. An
    /// approximate index needs more than this: search reads every candidate
    /// row and keeps the best per asset itself (ADR-0005).
    pub fn with_index(pool: SqlitePool, index: Box<dyn VectorIndex>) -> Self {
        Self { pool, index }
    }

    /// Library totals plus readiness for `model_id`. All counts come from one
    /// read snapshot, so they add up even while `eidetic embed` is writing.
    /// [`crate::Error::ModelMismatch`] when nothing is embedded by `model_id`
    /// but something is by another model: the state an `EIDETIC_MODEL` change
    /// or a revision bump leaves behind. It needs re-embedding, not a
    /// different search term. Reads no vectors, so callers check it before
    /// loading (or downloading) the model; an empty library passes.
    pub async fn check_model(&self, model_id: &str) -> crate::Result<()> {
        let active: Option<(i64,)> = sqlx::query_as(
            "SELECT 1 FROM embeddings WHERE model_id = ? \
             UNION ALL SELECT 1 FROM frame_embeddings WHERE model_id = ? LIMIT 1",
        )
        .bind(model_id)
        .bind(model_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(crate::Error::Query)?;
        if active.is_some() {
            return Ok(());
        }
        let stored: Vec<(String,)> = sqlx::query_as(
            "SELECT COALESCE(model_id, 'unknown') FROM embeddings \
             UNION SELECT COALESCE(model_id, 'unknown') FROM frame_embeddings \
             ORDER BY 1",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(crate::Error::Query)?;
        if stored.is_empty() {
            return Ok(());
        }
        Err(crate::Error::ModelMismatch {
            active: model_id.to_string(),
            stored: stored
                .into_iter()
                .map(|(id,)| id)
                .collect::<Vec<_>>()
                .join(", "),
        })
    }

    pub async fn fetch_stats(&self, model_id: &str) -> crate::Result<LibraryStats> {
        #[derive(sqlx::FromRow)]
        struct StatsRow {
            total: i64,
            images: i64,
            videos: i64,
            embedded: i64,
            thumbnails_pending: i64,
            total_bytes: i64,
            earliest: Option<DateTime<Utc>>,
            latest: Option<DateTime<Utc>>,
        }

        let mut tx = self.pool.begin().await.map_err(crate::Error::Query)?;
        let row: StatsRow = sqlx::query_as(
            "SELECT \
               COUNT(*)                                                     AS total, \
               COUNT(*) FILTER (WHERE a.mime_type LIKE 'image/%')           AS images, \
               COUNT(*) FILTER (WHERE a.mime_type LIKE 'video/%')           AS videos, \
               COUNT(*) FILTER (WHERE e.asset_id IS NOT NULL \
                                   OR fe.asset_id IS NOT NULL)              AS embedded, \
               COUNT(*) FILTER (WHERE a.thumbnails_generated = 0 \
                                  AND (a.mime_type LIKE 'image/%' \
                                       OR a.mime_type LIKE 'video/%'))      AS thumbnails_pending, \
               COALESCE(SUM(a.file_size), 0)                                AS total_bytes, \
               MIN(a.date_taken)                                            AS earliest, \
               MAX(a.date_taken)                                            AS latest \
             FROM assets a \
             LEFT JOIN embeddings e ON e.asset_id = a.id \
             LEFT JOIN (SELECT DISTINCT asset_id FROM frame_embeddings) fe \
                    ON fe.asset_id = a.id",
        )
        .fetch_one(&mut *tx)
        .await
        .map_err(crate::Error::Query)?;
        let (pending_images,): (i64,) =
            // Only the PENDING_* constants are interpolated; the model id is bound.
            sqlx::query_as(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) {PENDING_IMAGES}")))
                .bind(model_id)
                .fetch_one(&mut *tx)
                .await
                .map_err(crate::Error::Query)?;
        let (pending_videos,): (i64,) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT COUNT(*) {PENDING_VIDEOS}"
        )))
        .bind(model_id)
        .bind(FRAME_SAMPLING)
        .fetch_one(&mut *tx)
        .await
        .map_err(crate::Error::Query)?;
        tx.commit().await.map_err(crate::Error::Query)?;

        Ok(LibraryStats {
            total: row.total,
            images: row.images,
            videos: row.videos,
            embedded: row.embedded,
            pending_images,
            pending_videos,
            thumbnails_pending: row.thumbnails_pending,
            total_bytes: row.total_bytes,
            earliest: row.earliest,
            latest: row.latest,
        })
    }

    /// Images the *active model* has not embedded.
    ///
    /// Keyed on `model_id` (migration 009), not row existence: keying purely
    /// on existence is what let an `EIDETIC_MODEL` change look like an empty
    /// queue while search silently skipped the whole library.
    pub async fn fetch_unembedded(&self, model_id: &str) -> crate::Result<Vec<(AssetId, PathBuf)>> {
        let sql = format!("SELECT a.id, a.storage_path {PENDING_IMAGES} ORDER BY a.id");
        let rows: Vec<(String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(model_id)
            .fetch_all(&self.pool)
            .await
            .map_err(crate::Error::Query)?;

        Ok(rows
            .into_iter()
            .map(|(id, path)| (parse_id(&id), PathBuf::from(path)))
            .collect())
    }

    /// Videos the *active model* has no sampled-frame embeddings for, or
    /// only frames chosen by an older sampler than [`FRAME_SAMPLING`]
    /// (ADR-0011). Duration rides along so the caller can pick sample
    /// timestamps without re-probing; None means the import ran without
    /// ffprobe.
    ///
    /// See [`Self::fetch_unembedded`] for why `model_id` is part of the
    /// question.
    pub async fn fetch_videos_unembedded(
        &self,
        model_id: &str,
    ) -> crate::Result<Vec<(AssetId, PathBuf, Option<f64>)>> {
        let sql =
            format!("SELECT a.id, a.storage_path, a.duration_secs {PENDING_VIDEOS} ORDER BY a.id");
        let rows: Vec<(String, String, Option<f64>)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(model_id)
            .bind(FRAME_SAMPLING)
            .fetch_all(&self.pool)
            .await
            .map_err(crate::Error::Query)?;

        Ok(rows
            .into_iter()
            .map(|(id, path, dur)| (parse_id(&id), PathBuf::from(path), dur))
            .collect())
    }

    /// Ordered by `id` for stable resumption across runs.
    pub async fn fetch_unthumbnailed(&self) -> crate::Result<Vec<UnthumbnailedAsset>> {
        let rows: Vec<(String, String, String, String, Option<f64>)> = sqlx::query_as(
            "SELECT id, hash, storage_path, mime_type, duration_secs FROM assets \
             WHERE thumbnails_generated = 0 \
               AND (mime_type LIKE 'image/%' OR mime_type LIKE 'video/%') \
             ORDER BY id",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(crate::Error::Query)?;

        Ok(rows
            .into_iter()
            .map(
                |(id, hash_hex, path, mime_type, duration_secs)| UnthumbnailedAsset {
                    id: parse_id(&id),
                    hash: parse_hash(&hash_hex),
                    storage_path: PathBuf::from(path),
                    mime_type,
                    duration_secs,
                },
            )
            .collect())
    }

    pub async fn update_place_columns(
        &self,
        id: AssetId,
        place: &eidetic_core::geocoder::Place,
    ) -> crate::Result<()> {
        sqlx::query(
            "UPDATE assets SET \
               country_code = ?, country_name = ?, admin1 = ?, \
               place = ?, place_distance_m = ? \
             WHERE id = ?",
        )
        .bind(&place.country_code)
        .bind(&place.country_name)
        .bind(&place.admin1)
        .bind(&place.place)
        .bind(place.distance_m)
        .bind(id_text(id))
        .execute(&self.pool)
        .await
        .map_err(crate::Error::Query)?;
        Ok(())
    }

    pub async fn mark_thumbnailed(&self, id: AssetId) -> crate::Result<()> {
        sqlx::query("UPDATE assets SET thumbnails_generated = 1 WHERE id = ?")
            .bind(id_text(id))
            .execute(&self.pool)
            .await
            .map_err(crate::Error::Query)?;
        Ok(())
    }

    /// Total browsable assets — drives grid pagination.
    pub async fn count_assets(&self) -> crate::Result<i64> {
        let (n,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM assets WHERE mime_type IS NOT NULL")
                .fetch_one(&self.pool)
                .await
                .map_err(crate::Error::Query)?;
        Ok(n)
    }

    pub async fn fetch_recent(&self, limit: u32, offset: u32) -> crate::Result<Vec<RecentAsset>> {
        type Row = (
            String,
            String,
            String,
            String,
            bool,
            i64,
            chrono::DateTime<chrono::Utc>,
        );
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT id, hash, original_filename, mime_type, thumbnails_generated, file_size, imported_at \
             FROM assets \
             WHERE mime_type IS NOT NULL \
             ORDER BY imported_at DESC \
             LIMIT ? OFFSET ?",
        )
        .bind(limit as i64)
        .bind(offset as i64)
        .fetch_all(&self.pool)
        .await
        .map_err(crate::Error::Query)?;

        Ok(rows
            .into_iter()
            .map(
                |(
                    id,
                    hash_hex,
                    original_filename,
                    mime_type,
                    thumbnails_generated,
                    file_size,
                    imported_at,
                )| RecentAsset {
                    id: parse_id(&id),
                    hash: parse_hash(&hash_hex),
                    original_filename,
                    mime_type,
                    thumbnails_generated,
                    file_size,
                    imported_at,
                },
            )
            .collect())
    }

    pub async fn fetch_by_id(&self, id: AssetId) -> crate::Result<Option<AssetDetail>> {
        let row: Option<DetailRow> = sqlx::query_as(DETAIL_SELECT)
            .bind(id_text(id))
            .fetch_optional(&self.pool)
            .await
            .map_err(crate::Error::Query)?;

        Ok(row.map(DetailRow::into_detail))
    }

    pub async fn store_embedding(
        &self,
        id: AssetId,
        embedding: &[f32],
        model_id: &str,
    ) -> crate::Result<()> {
        sqlx::query(
            "INSERT INTO embeddings (asset_id, dim, vector, model_id) VALUES (?, ?, ?, ?) \
             ON CONFLICT(asset_id) DO UPDATE SET dim = excluded.dim, \
               vector = excluded.vector, model_id = excluded.model_id, \
               sideways_as_is = NULL, sideways_cw = NULL, sideways_ccw = NULL, \
               upside_down = NULL",
        )
        .bind(id_text(id))
        .bind(embedding.len() as i64)
        .bind(vector::encode(embedding))
        .bind(model_id)
        .execute(&self.pool)
        .await
        .map_err(crate::Error::Query)?;
        Ok(())
    }

    /// Replace a video's sampled-frame embeddings in one transaction
    /// (delete + insert), so re-embedding is idempotent like
    /// [`Self::store_embedding`]. Each frame's motion is stored as given:
    /// `None` stays NULL ("not measured"), and a non-finite or out-of-range
    /// value is refused before anything is written, and so is an empty
    /// `frames` ([`crate::Error::NoFrames`]), which would erase the video's
    /// old frames. The frames are recorded as chosen by the current sampler,
    /// [`FRAME_SAMPLING`].
    pub async fn store_frame_embeddings(
        &self,
        id: AssetId,
        frames: &[NewFrame],
        model_id: &str,
    ) -> crate::Result<()> {
        if frames.is_empty() {
            return Err(crate::Error::NoFrames { asset: id_text(id) });
        }
        for f in frames {
            check_motion(id, f.motion)?;
            check_sideways(id, f.sideways)?;
        }
        let mut tx = self.pool.begin().await.map_err(crate::Error::Query)?;
        sqlx::query("DELETE FROM frame_embeddings WHERE asset_id = ?")
            .bind(id_text(id))
            .execute(&mut *tx)
            .await
            .map_err(crate::Error::Query)?;
        for f in frames {
            sqlx::query(
                "INSERT INTO frame_embeddings (asset_id, ts_secs, dim, vector, model_id, motion, \
                 sideways_as_is, sideways_cw, sideways_ccw, upside_down, sampling) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(id_text(id))
            .bind(f.ts_secs)
            .bind(f.vector.len() as i64)
            .bind(vector::encode(&f.vector))
            .bind(model_id)
            .bind(f.motion)
            .bind(f.sideways.map(|s| s[0]))
            .bind(f.sideways.map(|s| s[1]))
            .bind(f.sideways.map(|s| s[2]))
            .bind(f.sideways.map(|s| s[3]))
            .bind(FRAME_SAMPLING)
            .execute(&mut *tx)
            .await
            .map_err(crate::Error::Query)?;
        }
        tx.commit().await.map_err(crate::Error::Query)?;
        Ok(())
    }

    /// Every video with at least one embedded moment whose motion was never
    /// measured (rows from before migration 011, or a companion frame that
    /// failed to decode): the input to `eidetic embed --backfill-motion`.
    /// Only the unmeasured timestamps are listed, ascending.
    pub async fn fetch_motion_backlog(&self) -> crate::Result<Vec<FrameBacklog>> {
        let rows: Vec<(String, String, Option<f64>, f64)> = sqlx::query_as(
            "SELECT f.asset_id, a.storage_path, a.duration_secs, f.ts_secs \
             FROM frame_embeddings f JOIN assets a ON a.id = f.asset_id \
             WHERE f.motion IS NULL \
             ORDER BY f.asset_id, f.ts_secs",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(crate::Error::Query)?;
        Ok(group_backlog(rows))
    }

    /// Every video with at least one moment embedded by `model_id` that has
    /// no orientation scores, or no upside-down one (rows from before
    /// migrations 012 and 013): the input to `eidetic embed
    /// --backfill-sideways`. Only those timestamps, ascending.
    pub async fn fetch_sideways_backlog(&self, model_id: &str) -> crate::Result<Vec<FrameBacklog>> {
        let rows: Vec<(String, String, Option<f64>, f64)> = sqlx::query_as(
            "SELECT f.asset_id, a.storage_path, a.duration_secs, f.ts_secs \
             FROM frame_embeddings f JOIN assets a ON a.id = f.asset_id \
             WHERE f.model_id = ? AND f.upside_down IS NULL \
             ORDER BY f.asset_id, f.ts_secs",
        )
        .bind(model_id)
        .fetch_all(&self.pool)
        .await
        .map_err(crate::Error::Query)?;
        Ok(group_backlog(rows))
    }

    /// Set sideways scores on existing moments embedded by `model_id`,
    /// leaving their embeddings (and moments not listed) as they are.
    pub async fn store_frame_sideways(
        &self,
        id: AssetId,
        model_id: &str,
        scored: &[(f64, [f32; 4])],
    ) -> crate::Result<()> {
        for (_, s) in scored {
            check_sideways(id, Some(*s))?;
        }
        let mut tx = self.pool.begin().await.map_err(crate::Error::Query)?;
        for (ts, s) in scored {
            sqlx::query(
                "UPDATE frame_embeddings SET sideways_as_is = ?, sideways_cw = ?, sideways_ccw = ?, \
                 upside_down = ? WHERE asset_id = ? AND ts_secs = ? AND model_id = ?",
            )
            .bind(s[0])
            .bind(s[1])
            .bind(s[2])
            .bind(s[3])
            .bind(id_text(id))
            .bind(ts)
            .bind(model_id)
            .execute(&mut *tx)
            .await
            .map_err(crate::Error::Query)?;
        }
        tx.commit().await.map_err(crate::Error::Query)?;
        Ok(())
    }

    /// Set a photo's orientation scores (as is, cw, ccw, upside down) on
    /// its embedding from `model_id`, leaving the vector as it is. A photo
    /// whose row is from another model is left alone.
    pub async fn store_photo_sideways(
        &self,
        id: AssetId,
        model_id: &str,
        s: [f32; 4],
    ) -> crate::Result<()> {
        check_sideways(id, Some(s))?;
        sqlx::query(
            "UPDATE embeddings SET sideways_as_is = ?, sideways_cw = ?, sideways_ccw = ?, \
             upside_down = ? WHERE asset_id = ? AND model_id = ?",
        )
        .bind(s[0])
        .bind(s[1])
        .bind(s[2])
        .bind(s[3])
        .bind(id_text(id))
        .bind(model_id)
        .execute(&self.pool)
        .await
        .map_err(crate::Error::Query)?;
        Ok(())
    }

    /// Photos embedded by `model_id` with no orientation scores: the photo
    /// half of `eidetic embed --backfill-sideways`.
    pub async fn fetch_photo_sideways_backlog(
        &self,
        model_id: &str,
    ) -> crate::Result<Vec<(AssetId, PathBuf)>> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT a.id, a.storage_path FROM embeddings e JOIN assets a ON a.id = e.asset_id \
             WHERE e.model_id = ? AND e.upside_down IS NULL AND a.mime_type LIKE 'image/%' \
             ORDER BY a.id",
        )
        .bind(model_id)
        .fetch_all(&self.pool)
        .await
        .map_err(crate::Error::Query)?;
        Ok(rows
            .into_iter()
            .map(|(id, path)| (parse_id(&id), PathBuf::from(path)))
            .collect())
    }

    /// The listed photos' orientation scores from `model_id`'s rows; a photo
    /// unscored, or embedded by another model, is absent from the map.
    pub async fn fetch_photo_sideways(
        &self,
        model_id: &str,
        ids: &[AssetId],
    ) -> crate::Result<std::collections::HashMap<AssetId, [f32; 4]>> {
        let mut out = std::collections::HashMap::new();
        if ids.is_empty() {
            return Ok(out);
        }
        let placeholders = std::iter::repeat_n("?", ids.len())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT asset_id, sideways_as_is, sideways_cw, sideways_ccw, upside_down \
             FROM embeddings WHERE model_id = ? AND upside_down IS NOT NULL \
             AND asset_id IN ({placeholders})"
        );
        // Safe: constant text plus `?` placeholders; every value goes through `.bind`.
        let mut q = sqlx::query_as::<_, (String, f64, f64, f64, f64)>(sqlx::AssertSqlSafe(sql))
            .bind(model_id);
        for id in ids {
            q = q.bind(id_text(*id));
        }
        for (id, a, b, c, d) in q.fetch_all(&self.pool).await.map_err(crate::Error::Query)? {
            out.insert(parse_id(&id), [a as f32, b as f32, c as f32, d as f32]);
        }
        Ok(out)
    }

    /// The listed assets' stored pixel sizes as (width, height). For videos
    /// these are display sizes, after the container's rotation (the probe
    /// swaps a quarter-turned stream's dimensions). Images, never-probed
    /// videos and sizes that do not fit a `u32` are absent from the map.
    pub async fn fetch_pixel_sizes(
        &self,
        ids: &[AssetId],
    ) -> crate::Result<std::collections::HashMap<AssetId, (u32, u32)>> {
        let mut out = std::collections::HashMap::new();
        if ids.is_empty() {
            return Ok(out);
        }
        let placeholders = std::iter::repeat_n("?", ids.len())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT id, pixel_width, pixel_height FROM assets \
             WHERE pixel_width > 0 AND pixel_height > 0 AND id IN ({placeholders})"
        );
        // Safe: constant text plus `?` placeholders; every value goes through `.bind`.
        let mut q = sqlx::query_as::<_, (String, i64, i64)>(sqlx::AssertSqlSafe(sql));
        for id in ids {
            q = q.bind(id_text(*id));
        }
        for (id, w, h) in q.fetch_all(&self.pool).await.map_err(crate::Error::Query)? {
            if let (Ok(w), Ok(h)) = (u32::try_from(w), u32::try_from(h)) {
                out.insert(parse_id(&id), (w, h));
            }
        }
        Ok(out)
    }

    /// Each listed video's per-frame orientation scores from `model_id`'s
    /// rows (frames scored by another model, not at all, or before the
    /// upside-down score existed are left out); a video with none is absent
    /// from the map.
    pub async fn fetch_clip_sideways(
        &self,
        model_id: &str,
        ids: &[AssetId],
    ) -> crate::Result<std::collections::HashMap<AssetId, Vec<[f32; 4]>>> {
        let mut out: std::collections::HashMap<AssetId, Vec<[f32; 4]>> =
            std::collections::HashMap::new();
        if ids.is_empty() {
            return Ok(out);
        }
        let placeholders = std::iter::repeat_n("?", ids.len())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT asset_id, sideways_as_is, sideways_cw, sideways_ccw, upside_down \
             FROM frame_embeddings WHERE model_id = ? AND upside_down IS NOT NULL \
             AND asset_id IN ({placeholders}) \
             ORDER BY asset_id, ts_secs"
        );
        // Safe: constant text plus `?` placeholders; every value goes through `.bind`.
        let mut q = sqlx::query_as::<_, (String, f64, f64, f64, f64)>(sqlx::AssertSqlSafe(sql))
            .bind(model_id);
        for id in ids {
            q = q.bind(id_text(*id));
        }
        for (id, a, b, c, d) in q.fetch_all(&self.pool).await.map_err(crate::Error::Query)? {
            out.entry(parse_id(&id))
                .or_default()
                .push([a as f32, b as f32, c as f32, d as f32]);
        }
        Ok(out)
    }

    /// Set measured motion on existing moments without touching their
    /// embeddings. Moments not listed keep what they had.
    pub async fn store_frame_motion(
        &self,
        id: AssetId,
        measured: &[(f64, f32)],
    ) -> crate::Result<()> {
        for (_, m) in measured {
            check_motion(id, Some(*m))?;
        }
        let mut tx = self.pool.begin().await.map_err(crate::Error::Query)?;
        for (ts, m) in measured {
            sqlx::query(
                "UPDATE frame_embeddings SET motion = ? WHERE asset_id = ? AND ts_secs = ?",
            )
            .bind(m)
            .bind(id_text(id))
            .bind(ts)
            .execute(&mut *tx)
            .await
            .map_err(crate::Error::Query)?;
        }
        tx.commit().await.map_err(crate::Error::Query)?;
        Ok(())
    }

    /// Stored signals for a batch of moments — one query per table for the
    /// whole batch, however many moments are asked about.
    ///
    /// A key with `at: None` is a photo (its row in `embeddings`); with
    /// `at: Some(t)` it is the video moment nearest `t` among the asset's
    /// sampled frames. Results are aligned with `keys`.
    ///
    /// Embeddings are returned only when produced by `model_id`: a vector
    /// from another model lives in a different similarity space, so it comes
    /// back as `embedding: None` with its model named in `other_model`,
    /// never silently compared. Vectors holding non-finite values are
    /// treated the same as absent.
    pub async fn fetch_moment_signals(
        &self,
        model_id: &str,
        keys: &[MomentKey],
    ) -> crate::Result<Vec<MomentSignals>> {
        let mut ids: Vec<AssetId> = keys.iter().map(|k| k.asset).collect();
        ids.sort_unstable_by_key(|id| id.as_uuid());
        ids.dedup();
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = std::iter::repeat_n("?", ids.len())
            .collect::<Vec<_>>()
            .join(",");

        let sql = format!(
            "SELECT asset_id, vector, model_id FROM embeddings WHERE asset_id IN ({placeholders})"
        );
        // Safe: constant text plus `?` placeholders; every id goes through `.bind`.
        let mut q =
            sqlx::query_as::<_, (String, Vec<u8>, Option<String>)>(sqlx::AssertSqlSafe(sql));
        for id in &ids {
            q = q.bind(id_text(*id));
        }
        let images: std::collections::HashMap<AssetId, (Vec<u8>, Option<String>)> = q
            .fetch_all(&self.pool)
            .await
            .map_err(crate::Error::Query)?
            .into_iter()
            .map(|(id, blob, model)| (parse_id(&id), (blob, model)))
            .collect();

        let sql = format!(
            "SELECT asset_id, ts_secs, vector, model_id, motion FROM frame_embeddings \
             WHERE asset_id IN ({placeholders}) ORDER BY asset_id, ts_secs"
        );
        type FrameRow = (String, f64, Vec<u8>, Option<String>, Option<f64>);
        // Safe: constant text plus `?` placeholders; every id goes through `.bind`.
        let mut q = sqlx::query_as::<_, FrameRow>(sqlx::AssertSqlSafe(sql));
        for id in &ids {
            q = q.bind(id_text(*id));
        }
        let mut frames: std::collections::HashMap<AssetId, Vec<FrameRow>> =
            std::collections::HashMap::new();
        for row in q.fetch_all(&self.pool).await.map_err(crate::Error::Query)? {
            frames.entry(parse_id(&row.0)).or_default().push(row);
        }

        let embedding = |table: &'static str,
                         id: AssetId,
                         blob: &[u8],
                         model: Option<&str>|
         -> crate::Result<(Option<Vec<f32>>, Option<String>)> {
            if model != Some(model_id) {
                return Ok((None, Some(model.unwrap_or("unknown").to_string())));
            }
            let v = vector::decode(blob).ok_or_else(|| crate::Error::CorruptRow {
                table,
                column: "vector",
                detail: format!("asset {}: ragged blob", id_text(id)),
            })?;
            Ok((v.iter().all(|x| x.is_finite()).then_some(v), None))
        };

        let mut out = Vec::with_capacity(keys.len());
        for key in keys {
            let signals = match key.at {
                None => match images.get(&key.asset) {
                    Some((blob, model)) => {
                        let (embedding, other_model) =
                            embedding("embeddings", key.asset, blob, model.as_deref())?;
                        MomentSignals {
                            ts_secs: None,
                            embedding,
                            other_model,
                            motion: None,
                        }
                    }
                    None => MomentSignals::default(),
                },
                Some(at) => match frames.get(&key.asset).and_then(|rows| {
                    rows.iter()
                        .min_by(|a, b| (a.1 - at).abs().total_cmp(&(b.1 - at).abs()))
                }) {
                    Some((_, ts, blob, model, motion)) => {
                        let (embedding, other_model) =
                            embedding("frame_embeddings", key.asset, blob, model.as_deref())?;
                        MomentSignals {
                            ts_secs: Some(*ts),
                            embedding,
                            other_model,
                            // The CHECK constraint bounds stored values;
                            // this guards a hand-edited database.
                            motion: motion
                                .map(|m| m as f32)
                                .filter(|m| m.is_finite() && (0.0..=1.0).contains(m)),
                        }
                    }
                    None => MomentSignals::default(),
                },
            };
            out.push(signals);
        }
        Ok(out)
    }

    /// Backfill probe metadata onto a video imported while ffprobe was
    /// absent, or before camera tags were read (the thumbnail, transcode and
    /// embed passes re-probe and call this, and so does the camera backfill).
    /// It fills and never clobbers: a column that already holds a value keeps
    /// it, and the tags replace only a missing or empty `exif_raw`.
    pub async fn update_video_probe(&self, id: AssetId, meta: &VideoMeta) -> crate::Result<()> {
        sqlx::query(
            "UPDATE assets SET duration_secs = COALESCE(duration_secs, ?), \
             video_codec = COALESCE(video_codec, ?), \
             pixel_width = COALESCE(pixel_width, ?), pixel_height = COALESCE(pixel_height, ?), \
             camera_make = COALESCE(camera_make, ?), camera_model = COALESCE(camera_model, ?), \
             exif_raw = CASE WHEN exif_raw IS NULL OR exif_raw = '{}' \
                        THEN COALESCE(?, exif_raw) ELSE exif_raw END \
             WHERE id = ?",
        )
        .bind(meta.duration_secs)
        .bind(meta.video_codec.as_deref())
        .bind(meta.pixel_width)
        .bind(meta.pixel_height)
        .bind(meta.camera_make.as_deref())
        .bind(meta.camera_model.as_deref())
        .bind(meta.raw.as_ref())
        .bind(id_text(id))
        .execute(&self.pool)
        .await
        .map_err(crate::Error::Query)?;
        Ok(())
    }

    /// Videos with no camera make whose container tags were never stored:
    /// imported before tags were read, or while ffprobe was absent. A video
    /// already probed with tags but no make is left out, so the camera
    /// backfill does not read it again; one whose container has no tags at
    /// all keeps an empty `exif_raw` and stays listed.
    pub async fn fetch_video_camera_backlog(&self) -> crate::Result<Vec<(AssetId, PathBuf)>> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT id, storage_path FROM assets \
             WHERE mime_type LIKE 'video/%' AND camera_make IS NULL \
               AND (exif_raw IS NULL OR exif_raw = '{}') \
             ORDER BY id",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(crate::Error::Query)?;
        Ok(rows
            .into_iter()
            .map(|(id, path)| (parse_id(&id), PathBuf::from(path)))
            .collect())
    }

    /// The stored facts the footage-source rule reads, for each listed asset
    /// that exists.
    pub async fn fetch_origin_facts(
        &self,
        ids: &[AssetId],
    ) -> crate::Result<std::collections::HashMap<AssetId, OriginRow>> {
        type Row = (
            String,
            String,
            Option<String>,
            String,
            Option<String>,
            Option<serde_json::Value>,
            Option<i64>,
            Option<i64>,
        );
        let mut out = std::collections::HashMap::new();
        if ids.is_empty() {
            return Ok(out);
        }
        let placeholders = std::iter::repeat_n("?", ids.len())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT id, original_filename, mime_type, storage_path, camera_make, exif_raw, \
                    pixel_width, pixel_height FROM assets WHERE id IN ({placeholders})"
        );
        // Safe: constant text plus `?` placeholders; every value goes through `.bind`.
        let mut q = sqlx::query_as::<_, Row>(sqlx::AssertSqlSafe(sql));
        for id in ids {
            q = q.bind(id_text(*id));
        }
        for (id, filename, mime, path, make, raw, w, h) in
            q.fetch_all(&self.pool).await.map_err(crate::Error::Query)?
        {
            out.insert(
                parse_id(&id),
                OriginRow {
                    original_filename: filename,
                    mime_type: mime,
                    storage_path: Some(PathBuf::from(path)),
                    camera_make: make,
                    exif_raw: raw,
                    pixel_width: w,
                    pixel_height: h,
                },
            );
        }
        Ok(out)
    }

    /// Every video with no playback copy yet, with the fields the codec
    /// policy (eidetic-core::playback) needs to decide whether one is
    /// required. Policy stays in Rust so the allowlist lives in one place.
    pub async fn fetch_videos_no_playback(&self) -> crate::Result<Vec<PlaybackCandidate>> {
        type Row = (String, String, String, String, Option<String>, Option<f64>);
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT id, hash, storage_path, mime_type, video_codec, duration_secs \
                 FROM assets \
                 WHERE mime_type LIKE 'video/%' AND playback_path IS NULL \
                 ORDER BY id",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(crate::Error::Query)?;

        Ok(rows
            .into_iter()
            .map(
                |(id, hash_hex, path, mime_type, video_codec, duration_secs)| PlaybackCandidate {
                    id: parse_id(&id),
                    hash: parse_hash(&hash_hex),
                    storage_path: PathBuf::from(path),
                    mime_type,
                    video_codec,
                    duration_secs,
                },
            )
            .collect())
    }

    pub async fn set_playback_path(
        &self,
        id: AssetId,
        path: &std::path::Path,
    ) -> crate::Result<()> {
        sqlx::query("UPDATE assets SET playback_path = ? WHERE id = ?")
            .bind(path.to_string_lossy().as_ref())
            .bind(id_text(id))
            .execute(&self.pool)
            .await
            .map_err(crate::Error::Query)?;
        Ok(())
    }

    /// Replace a video's persisted scene boundaries (goals-v0.5.md #3).
    ///
    /// A sentinel row at ts = -1 always lands, so "detection ran and found a
    /// single-shot video" (sentinel only) is distinguishable from "never
    /// ran" (no rows) — without it, every pass over a single-shot video
    /// would pay the full-decode detection again.
    pub async fn store_video_scenes(&self, id: AssetId, scenes: &[f64]) -> crate::Result<()> {
        let mut tx = self.pool.begin().await.map_err(crate::Error::Query)?;
        sqlx::query("DELETE FROM video_scenes WHERE asset_id = ?")
            .bind(id_text(id))
            .execute(&mut *tx)
            .await
            .map_err(crate::Error::Query)?;
        for ts in scenes.iter().filter(|ts| **ts >= 0.0).chain([&-1.0]) {
            sqlx::query("INSERT INTO video_scenes (asset_id, ts_secs) VALUES (?, ?)")
                .bind(id_text(id))
                .bind(ts)
                .execute(&mut *tx)
                .await
                .map_err(crate::Error::Query)?;
        }
        tx.commit().await.map_err(crate::Error::Query)?;
        Ok(())
    }

    /// Scene boundaries for one video, ascending (the ts=-1 sentinel is
    /// filtered out). `None` when detection has never run; `Some(vec![])`
    /// for a detected single-shot video.
    pub async fn fetch_video_scenes(&self, id: AssetId) -> crate::Result<Option<Vec<f64>>> {
        let rows: Vec<(f64,)> =
            sqlx::query_as("SELECT ts_secs FROM video_scenes WHERE asset_id = ? ORDER BY ts_secs")
                .bind(id_text(id))
                .fetch_all(&self.pool)
                .await
                .map_err(crate::Error::Query)?;
        if rows.is_empty() {
            return Ok(None);
        }
        Ok(Some(
            rows.into_iter()
                .map(|(ts,)| ts)
                .filter(|ts| *ts >= 0.0)
                .collect(),
        ))
    }

    /// Videos the *active speech model* has never transcribed (anti-join on
    /// `transcript_runs`, keyed on `model_id` like the embedding queues).
    pub async fn fetch_videos_untranscribed(
        &self,
        model_id: &str,
    ) -> crate::Result<Vec<(AssetId, PathBuf)>> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT a.id, a.storage_path FROM assets a \
             LEFT JOIN transcript_runs r ON r.asset_id = a.id \
             WHERE (r.asset_id IS NULL OR r.model_id != ?) AND a.mime_type LIKE 'video/%' \
             ORDER BY a.id",
        )
        .bind(model_id)
        .fetch_all(&self.pool)
        .await
        .map_err(crate::Error::Query)?;
        Ok(rows
            .into_iter()
            .map(|(id, path)| (parse_id(&id), PathBuf::from(path)))
            .collect())
    }

    /// Store a video's transcript segments and mark the run, replacing any
    /// previous transcript (FTS shadow rows follow via triggers).
    pub async fn store_transcript(
        &self,
        id: AssetId,
        segments: &[(f64, f64, String)],
        model_id: &str,
    ) -> crate::Result<()> {
        let mut tx = self.pool.begin().await.map_err(crate::Error::Query)?;
        sqlx::query("DELETE FROM transcripts WHERE asset_id = ?")
            .bind(id_text(id))
            .execute(&mut *tx)
            .await
            .map_err(crate::Error::Query)?;
        for (start, end, text) in segments {
            sqlx::query(
                "INSERT INTO transcripts (asset_id, ts_secs, end_secs, text) \
                 VALUES (?, ?, ?, ?)",
            )
            .bind(id_text(id))
            .bind(start)
            .bind(end)
            .bind(text)
            .execute(&mut *tx)
            .await
            .map_err(crate::Error::Query)?;
        }
        sqlx::query(
            "INSERT INTO transcript_runs (asset_id, segment_count, model_id) VALUES (?, ?, ?) \
             ON CONFLICT(asset_id) DO UPDATE SET \
               segment_count = excluded.segment_count, model_id = excluded.model_id",
        )
        .bind(id_text(id))
        .bind(segments.len() as i64)
        .bind(model_id)
        .execute(&mut *tx)
        .await
        .map_err(crate::Error::Query)?;
        tx.commit().await.map_err(crate::Error::Query)?;
        Ok(())
    }

    /// The full stored transcript of one asset, in playback order:
    /// (start secs, end secs, text) per segment. Empty when the asset was
    /// never transcribed (or has no speech).
    pub async fn fetch_transcript(&self, id: AssetId) -> crate::Result<Vec<(f64, f64, String)>> {
        let rows: Vec<(f64, f64, String)> = sqlx::query_as(
            "SELECT ts_secs, end_secs, text FROM transcripts \
             WHERE asset_id = ? ORDER BY ts_secs",
        )
        .bind(id_text(id))
        .fetch_all(&self.pool)
        .await
        .map_err(crate::Error::Query)?;
        Ok(rows)
    }

    /// Full-text search over spoken words. Query tokens are OR-combined and
    /// bm25-ranked, so hits matching more of the query float up. Returns the
    /// best segment per asset: (asset, segment start, snippet).
    pub async fn search_transcripts(
        &self,
        query_text: &str,
        limit: u32,
        allowed: Option<&std::collections::HashSet<AssetId>>,
    ) -> crate::Result<Vec<(AssetId, f64, String)>> {
        self.rank_transcripts(query_text, limit, allowed, &Default::default())
            .await
    }

    /// [`Self::search_transcripts`], never returning an asset in `exclude`.
    async fn rank_transcripts(
        &self,
        query_text: &str,
        limit: u32,
        allowed: Option<&std::collections::HashSet<AssetId>>,
        exclude: &std::collections::HashSet<AssetId>,
    ) -> crate::Result<Vec<(AssetId, f64, String)>> {
        // FTS5 has its own query syntax; quoting each token neutralises it.
        let fts_query = query_text
            .split_whitespace()
            .map(|tok| format!("\"{}\"", tok.replace('"', "")))
            .collect::<Vec<_>>()
            .join(" OR ");
        if fts_query.is_empty() {
            return Ok(Vec::new());
        }

        // One asset can own many matching segments, and a person/date/place
        // filter is applied to the *rows this query returns* — so a fixed
        // prefix silently hides matches that exist. Over-fetch and escalate
        // until the page fills or FTS runs out, the same way `search_similar`
        // handles its own filtered ranking.
        let mut over_fetch = (limit as usize).saturating_mul(5);
        loop {
            let rows: Vec<(String, f64, String)> = sqlx::query_as(
                "SELECT t.asset_id, t.ts_secs, t.text \
                 FROM transcripts_fts f \
                 JOIN transcripts t ON t.rowid = f.rowid \
                 WHERE transcripts_fts MATCH ? \
                 ORDER BY bm25(transcripts_fts) \
                 LIMIT ?",
            )
            .bind(&fts_query)
            .bind(over_fetch as i64)
            .fetch_all(&self.pool)
            .await
            .map_err(crate::Error::Query)?;
            let exhausted = rows.len() < over_fetch;

            let mut seen = std::collections::HashSet::new();
            let mut out = Vec::new();
            for (id, ts, text) in rows {
                let asset = parse_id(&id);
                if let Some(allowed) = allowed
                    && !allowed.contains(&asset)
                {
                    continue;
                }
                if exclude.contains(&asset) {
                    continue;
                }
                if seen.insert(asset) {
                    out.push((asset, ts, text));
                    if out.len() == limit as usize {
                        break;
                    }
                }
            }

            if out.len() == limit as usize || exhausted {
                return Ok(out);
            }
            over_fetch = over_fetch.saturating_mul(2);
        }
    }

    /// Semantic + spoken-word search in one ranking (goals-v0.5.md #4).
    ///
    /// Transcript hits carry a fixed score of 0.35 — deliberately above the
    /// SigLIP range (~0.1–0.2): someone literally saying the words is
    /// stronger evidence than visual similarity. An asset found both ways
    /// keeps the transcript's timestamp and snippet. `model_id` is the
    /// embedder that produced `query_vec` (see [`Self::search_similar`]).
    pub async fn search(
        &self,
        query_text: &str,
        query_vec: &[f32],
        model_id: &str,
        limit: u32,
        filters: &SearchFilters,
    ) -> crate::Result<Vec<SearchResult>> {
        const SPEECH_SCORE: f32 = 0.35;

        let allowed = self.fetch_filtered_ids(filters).await?;
        let semantic = self
            .rank_similar(
                query_vec,
                model_id,
                limit,
                allowed.as_ref(),
                &filters.exclude,
            )
            .await?;
        let spoken = self
            .rank_transcripts(query_text, limit, allowed.as_ref(), &filters.exclude)
            .await?;
        if spoken.is_empty() {
            return Ok(semantic);
        }

        let mut by_id: std::collections::HashMap<AssetId, SearchResult> =
            semantic.into_iter().map(|r| (r.id, r)).collect();

        let mut merged: Vec<SearchResult> = Vec::new();
        for (asset, ts, text) in spoken {
            let hit = match by_id.remove(&asset) {
                Some(hit) => Some(hit),
                None => self.hydrate_one(asset).await?,
            };
            if let Some(mut hit) = hit {
                hit.score = SPEECH_SCORE;
                hit.frame_ts = Some(ts);
                hit.speech = Some(text);
                merged.push(hit);
            }
        }
        let mut rest: Vec<SearchResult> = by_id.into_values().collect();
        rest.sort_by(|a, b| b.score.total_cmp(&a.score));
        merged.extend(rest);
        merged.truncate(limit as usize);
        Ok(merged)
    }

    /// Metadata for a single asset in SearchResult shape (transcript hits
    /// that the semantic pass didn't already surface).
    async fn hydrate_one(&self, id: AssetId) -> crate::Result<Option<SearchResult>> {
        Ok(self.fetch_by_id(id).await?.map(SearchResult::from))
    }

    /// Every image embedding `model_id` produced, with its path — input to
    /// near-duplicate detection (`eidetic dupes`). Cosine across two models
    /// is meaningless, so rows from any other model are left out.
    pub async fn fetch_all_image_embeddings(
        &self,
        model_id: &str,
    ) -> crate::Result<Vec<(AssetId, PathBuf, Vec<f32>)>> {
        let rows: Vec<(String, String, Vec<u8>)> = sqlx::query_as(
            "SELECT e.asset_id, a.storage_path, e.vector \
             FROM embeddings e JOIN assets a ON a.id = e.asset_id \
             WHERE e.model_id = ?",
        )
        .bind(model_id)
        .fetch_all(&self.pool)
        .await
        .map_err(crate::Error::Query)?;
        rows.into_iter()
            .map(|(id, path, blob)| {
                let v = vector::decode(&blob).ok_or_else(|| crate::Error::CorruptRow {
                    table: "embeddings",
                    column: "vector",
                    detail: format!("asset {id}: ragged blob"),
                })?;
                Ok((parse_id(&id), PathBuf::from(path), v))
            })
            .collect()
    }

    /// Every video's frame embeddings from `model_id`, grouped per asset —
    /// input to near-duplicate detection.
    pub async fn fetch_all_frame_embedding_sets(
        &self,
        model_id: &str,
    ) -> crate::Result<Vec<(AssetId, PathBuf, Vec<Vec<f32>>)>> {
        let rows: Vec<(String, String, Vec<u8>)> = sqlx::query_as(
            "SELECT f.asset_id, a.storage_path, f.vector \
             FROM frame_embeddings f JOIN assets a ON a.id = f.asset_id \
             WHERE f.model_id = ? \
             ORDER BY f.asset_id, f.ts_secs",
        )
        .bind(model_id)
        .fetch_all(&self.pool)
        .await
        .map_err(crate::Error::Query)?;
        let mut out: Vec<(AssetId, PathBuf, Vec<Vec<f32>>)> = Vec::new();
        for (id, path, blob) in rows {
            let v = vector::decode(&blob).ok_or_else(|| crate::Error::CorruptRow {
                table: "frame_embeddings",
                column: "vector",
                detail: format!("asset {id}: ragged blob"),
            })?;
            let asset = parse_id(&id);
            match out.last_mut() {
                Some((last, _, vecs)) if *last == asset => vecs.push(v),
                _ => out.push((asset, PathBuf::from(path), vec![v])),
            }
        }
        Ok(out)
    }

    /// Everything the WebDAV tree needs, one row per asset. `taken` falls
    /// back to import time so undated files still land somewhere sensible.
    pub async fn fetch_dav_listing(&self) -> crate::Result<Vec<DavAsset>> {
        type Row = (String, String, String, i64, Option<String>, DateTime<Utc>);
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT id, original_filename, storage_path, file_size, mime_type, \
                    COALESCE(date_taken, imported_at) AS taken \
             FROM assets WHERE mime_type IS NOT NULL \
             ORDER BY taken, id",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(crate::Error::Query)?;
        Ok(rows
            .into_iter()
            .map(
                |(id, original_filename, storage_path, file_size, mime_type, taken)| DavAsset {
                    id: parse_id(&id),
                    original_filename,
                    storage_path: PathBuf::from(storage_path),
                    file_size,
                    mime_type,
                    taken,
                },
            )
            .collect())
    }

    /// Resolve a user-supplied asset reference: a hyphenated UUID, a 64-hex
    /// content hash, a storage path, or an original filename (which must be
    /// unambiguous).
    pub async fn resolve_asset(&self, needle: &str) -> crate::Result<Option<AssetId>> {
        if let Ok(uuid) = uuid::Uuid::parse_str(needle) {
            let id = AssetId::from(uuid);
            return Ok(self.fetch_by_id(id).await?.map(|d| d.id));
        }
        if needle.len() == 64 && needle.bytes().all(|b| b.is_ascii_hexdigit()) {
            return self.find_by_hash(&needle.to_lowercase()).await;
        }
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT id FROM assets WHERE storage_path = ?1 OR original_filename = ?1",
        )
        .bind(needle)
        .fetch_all(&self.pool)
        .await
        .map_err(crate::Error::Query)?;
        match rows.as_slice() {
            [] => Ok(None),
            [(id,)] => Ok(Some(parse_id(id))),
            many => Err(crate::Error::CorruptRow {
                table: "assets",
                column: "original_filename",
                detail: format!(
                    "{needle:?} matches {} assets; use the id or content hash",
                    many.len()
                ),
            }),
        }
    }

    /// Every asset `needle` may name, oldest first: its id (a hyphenated
    /// UUID), a content-hash prefix of 8 to 64 hex digits, its storage path,
    /// or its original filename ignoring ASCII case, with or without its
    /// last extension (`img_2201` names `IMG_2201.MOV`, not
    /// `IMG_2201.edited.jpg`). Several can match; the caller picks.
    pub async fn find_assets(&self, needle: &str) -> crate::Result<Vec<AssetDetail>> {
        // A hyphenated id that names an asset is a primary-key read, not the
        // scan the other forms need. (Unhyphenated, it may be a hash prefix;
        // naming nothing, it may still be a file's name.)
        if needle.contains('-')
            && let Ok(id) = uuid::Uuid::parse_str(needle)
            && let Some(d) = self.fetch_by_id(AssetId::from(id)).await?
        {
            return Ok(vec![d]);
        }
        let id = uuid::Uuid::parse_str(needle).ok().map(|u| u.to_string());
        let prefix = ((8..=64).contains(&needle.len())
            && needle.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| needle.to_ascii_lowercase());
        let name = needle.to_ascii_lowercase();
        let rows: Vec<DetailRow> = sqlx::query_as(FIND_SELECT)
            .bind(&id)
            .bind(&prefix)
            .bind(needle)
            .bind(&name)
            .fetch_all(&self.pool)
            .await
            .map_err(crate::Error::Query)?;
        Ok(rows
            .into_iter()
            .filter(|r| {
                // The SQL lets a name through with any extension after it;
                // only the last one may be left out.
                let file = r.original_filename.to_ascii_lowercase();
                id.as_deref() == Some(r.id.as_str())
                    || prefix.as_deref().is_some_and(|p| r.hash.starts_with(p))
                    || r.storage_path == needle
                    || file == name
                    || file.rsplit_once('.').is_some_and(|(stem, _)| stem == name)
            })
            .map(DetailRow::into_detail)
            .collect())
    }

    /// The listed assets' original filenames; ids not in the library are
    /// absent from the map.
    pub async fn fetch_original_filenames(
        &self,
        ids: &[AssetId],
    ) -> crate::Result<std::collections::HashMap<AssetId, String>> {
        if ids.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let placeholders = std::iter::repeat_n("?", ids.len())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!("SELECT id, original_filename FROM assets WHERE id IN ({placeholders})");
        // Safe: constant text plus `?` placeholders; every value goes through `.bind`.
        let mut q = sqlx::query_as::<_, (String, String)>(sqlx::AssertSqlSafe(sql));
        for id in ids {
            q = q.bind(id_text(*id));
        }
        Ok(q.fetch_all(&self.pool)
            .await
            .map_err(crate::Error::Query)?
            .into_iter()
            .map(|(id, name)| (parse_id(&id), name))
            .collect())
    }

    /// Everything `eidetic rm` must clean off the filesystem for one asset,
    /// gathered BEFORE the row (and its cascading children) is deleted.
    pub async fn fetch_removal_manifest(
        &self,
        id: AssetId,
    ) -> crate::Result<Option<RemovalManifest>> {
        let Some(detail) = self.fetch_by_id(id).await? else {
            return Ok(None);
        };
        let face_ids: Vec<(String,)> = sqlx::query_as("SELECT id FROM faces WHERE asset_id = ?")
            .bind(id_text(id))
            .fetch_all(&self.pool)
            .await
            .map_err(crate::Error::Query)?;
        let locations: Vec<(String, String)> = sqlx::query_as(
            "SELECT r.path, l.rel_path FROM asset_locations l JOIN roots r ON r.id = l.root_id \
             WHERE l.asset_id = ? ORDER BY r.path, l.rel_path",
        )
        .bind(id_text(id))
        .fetch_all(&self.pool)
        .await
        .map_err(crate::Error::Query)?;
        Ok(Some(RemovalManifest {
            referenced: detail.referenced,
            locations: locations
                .into_iter()
                .map(|(root, rel)| {
                    let root = PathBuf::from(root);
                    let file = crate::roots::join_rel(&root, &rel);
                    (root, file)
                })
                .collect(),
            id,
            hash: detail.hash,
            original_filename: detail.original_filename,
            storage_path: detail.storage_path,
            playback_path: detail.playback_path,
            face_ids: face_ids
                .into_iter()
                .map(|(f,)| {
                    eidetic_core::FaceId::from(
                        uuid::Uuid::parse_str(&f)
                            .expect("face id column holds hyphenated UUID text"),
                    )
                })
                .collect(),
        }))
    }

    /// Delete the asset row; every dependent table (embeddings, frames,
    /// faces, transcripts, scenes, run markers) follows via ON DELETE
    /// CASCADE, which `connect` enforces with foreign_keys=ON.
    pub async fn delete_asset(&self, id: AssetId) -> crate::Result<bool> {
        let result = sqlx::query("DELETE FROM assets WHERE id = ?")
            .bind(id_text(id))
            .execute(&self.pool)
            .await
            .map_err(crate::Error::Query)?;
        Ok(result.rows_affected() > 0)
    }

    /// (id, hash, storage_path) for every asset — the `verify` input.
    pub async fn fetch_all_hashes(&self) -> crate::Result<Vec<(AssetId, String, PathBuf)>> {
        let rows: Vec<(String, String, String)> =
            sqlx::query_as("SELECT id, hash, storage_path FROM assets ORDER BY id")
                .fetch_all(&self.pool)
                .await
                .map_err(crate::Error::Query)?;
        Ok(rows
            .into_iter()
            .map(|(id, hash, path)| (parse_id(&id), hash, PathBuf::from(path)))
            .collect())
    }

    /// Asset ids passing the structured filters, or `None` when no filter is
    /// set (meaning: don't restrict). Combines with semantic ranking in
    /// `search`.
    pub async fn fetch_filtered_ids(
        &self,
        filters: &SearchFilters,
    ) -> crate::Result<Option<std::collections::HashSet<AssetId>>> {
        if filters.is_empty() {
            return Ok(None);
        }
        let mut sql = String::from("SELECT DISTINCT a.id FROM assets a");
        if filters.person.is_some() {
            sql.push_str(
                " JOIN faces f ON f.asset_id = a.id \
                  JOIN persons p ON p.id = f.person_id",
            );
        }
        sql.push_str(" WHERE 1=1");
        if filters.person.is_some() {
            sql.push_str(" AND p.name LIKE ?");
        }
        if filters.after.is_some() {
            sql.push_str(" AND COALESCE(a.date_taken, a.imported_at) >= ?");
        }
        if filters.before.is_some() {
            sql.push_str(" AND COALESCE(a.date_taken, a.imported_at) < ?");
        }
        if filters.place.is_some() {
            sql.push_str(" AND (a.place LIKE ? OR a.admin1 LIKE ? OR a.country_name LIKE ?)");
        }
        if let Some(kind) = &filters.kind {
            match kind.as_str() {
                "image" => sql.push_str(" AND a.mime_type LIKE 'image/%'"),
                "video" => sql.push_str(" AND a.mime_type LIKE 'video/%'"),
                _ => {}
            }
        }
        // Safe: only constant fragments and `?` placeholders; every filter
        // value goes through `.bind`.
        let mut q = sqlx::query_as::<_, (String,)>(sqlx::AssertSqlSafe(sql));
        if let Some(p) = &filters.person {
            q = q.bind(format!("%{p}%"));
        }
        if let Some(a) = &filters.after {
            q = q.bind(a);
        }
        if let Some(b) = &filters.before {
            q = q.bind(b);
        }
        if let Some(pl) = &filters.place {
            let like = format!("%{pl}%");
            q = q.bind(like.clone()).bind(like.clone()).bind(like);
        }
        let rows = q.fetch_all(&self.pool).await.map_err(crate::Error::Query)?;
        Ok(Some(rows.into_iter().map(|(id,)| parse_id(&id)).collect()))
    }

    /// Rank every stored embedding against `query_vec` and hydrate the top hits.
    ///
    /// An asset scores its best row: a photo its one embedding, a video its
    /// best-matching sampled frame, whose timestamp rides along. Ranking is
    /// exact and happens in-process (ADR-0005), one page of rows at a time,
    /// so memory holds a page plus one entry per asset rather than the
    /// library's vectors.
    ///
    /// Only rows produced by `model_id`, the model that embedded
    /// `query_vec`, take part. Width alone cannot say that: two exports of
    /// the same variant share a width, and so do rows written before model
    /// ids named a pinned revision. With `allowed` set, only those assets'
    /// rows are read, so a filtered search costs what its candidates hold
    /// and a corrupt vector only fails a search it could have ranked in.
    pub async fn search_similar(
        &self,
        query_vec: &[f32],
        model_id: &str,
        limit: u32,
        allowed: Option<&std::collections::HashSet<AssetId>>,
    ) -> crate::Result<Vec<SearchResult>> {
        self.rank_similar(query_vec, model_id, limit, allowed, &Default::default())
            .await
    }

    /// [`Self::search_similar`], never returning an asset in `exclude`: the
    /// excluded assets are dropped before the cut to `limit`, so the page
    /// fills from the rest.
    async fn rank_similar(
        &self,
        query_vec: &[f32],
        model_id: &str,
        limit: u32,
        allowed: Option<&std::collections::HashSet<AssetId>>,
        exclude: &std::collections::HashSet<AssetId>,
    ) -> crate::Result<Vec<SearchResult>> {
        // One read snapshot across pages, so a video being re-embedded
        // meanwhile is scored on either its old frames or its new ones.
        let mut tx = self.pool.begin().await.map_err(crate::Error::Query)?;
        let (read, mut best) = self
            .best_per_asset(&mut tx, query_vec, model_id, allowed, SEARCH_PAGE_ROWS)
            .await?;
        best.retain(|id, _| !exclude.contains(id));
        tx.commit().await.map_err(crate::Error::Query)?;
        if read == 0 {
            self.check_model(model_id).await?;
            return Ok(Vec::new());
        }

        let mut ranked: Vec<(AssetId, f32, Option<f64>)> = best
            .into_iter()
            .map(|(id, (score, ts))| (id, score, ts))
            .collect();
        ranked.sort_by(|a, b| {
            b.1.total_cmp(&a.1)
                .then_with(|| a.0.as_uuid().cmp(&b.0.as_uuid()))
        });
        ranked.truncate(limit as usize);
        if ranked.is_empty() {
            return Ok(Vec::new());
        }

        // Hydrate metadata for the winners in one query, then restore the
        // ranked order (SQL makes no ordering promise for an IN filter).
        let placeholders = std::iter::repeat_n("?", ranked.len())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT id, hash, storage_path, mime_type, file_size, thumbnails_generated, date_taken, \
                    camera_make, camera_model, latitude, longitude, duration_secs \
             FROM assets WHERE id IN ({placeholders})"
        );

        #[derive(sqlx::FromRow)]
        struct MetaRow {
            id: String,
            hash: String,
            storage_path: String,
            mime_type: Option<String>,
            file_size: i64,
            thumbnails_generated: bool,
            date_taken: Option<DateTime<Utc>>,
            camera_make: Option<String>,
            camera_model: Option<String>,
            latitude: Option<f64>,
            longitude: Option<f64>,
            duration_secs: Option<f64>,
        }

        // Safe: constant text plus `?` placeholders; every id goes through `.bind`.
        let mut q = sqlx::query_as::<_, MetaRow>(sqlx::AssertSqlSafe(sql));
        for (id, _, _) in &ranked {
            q = q.bind(id_text(*id));
        }
        let metas = q.fetch_all(&self.pool).await.map_err(crate::Error::Query)?;

        let mut by_id: std::collections::HashMap<AssetId, MetaRow> =
            metas.into_iter().map(|m| (parse_id(&m.id), m)).collect();

        Ok(ranked
            .into_iter()
            .filter_map(|(id, score, frame_ts)| {
                let m = by_id.remove(&id)?;
                Some(SearchResult {
                    id,
                    hash: parse_hash(&m.hash),
                    storage_path: PathBuf::from(m.storage_path),
                    score,
                    frame_ts,
                    mime_type: m.mime_type,
                    file_size: m.file_size,
                    thumbnails_generated: m.thumbnails_generated,
                    date_taken: m.date_taken,
                    camera_make: m.camera_make,
                    camera_model: m.camera_model,
                    latitude: m.latitude,
                    longitude: m.longitude,
                    duration_secs: m.duration_secs,
                    speech: None,
                })
            })
            .collect())
    }

    /// Score `model_id`'s photo and frame rows against `query`, keeping each
    /// asset's best score (and, for a video, the timestamp it came from).
    /// Returns how many rows were read, with the best scores.
    ///
    /// Without `allowed`, both tables are read `page_rows` at a time by
    /// keyset seeks in storage order ([`PHOTO_PAGE`], [`FRAME_PAGE`]). With
    /// it, only the allowed assets' rows are looked up by key
    /// ([`allowed_rows_sql`]), so a photos-only or person filter never reads
    /// frames it could not rank.
    ///
    /// Ranking and the collapse to one row per asset happen here, and
    /// [`VectorIndex::top_k`] only scores one batch of rows at a time.
    async fn best_per_asset(
        &self,
        conn: &mut sqlx::SqliteConnection,
        query: &[f32],
        model_id: &str,
        allowed: Option<&std::collections::HashSet<AssetId>>,
        page_rows: usize,
    ) -> crate::Result<(
        usize,
        std::collections::HashMap<AssetId, (f32, Option<f64>)>,
    )> {
        let mut best: std::collections::HashMap<AssetId, (f32, Option<f64>)> =
            std::collections::HashMap::new();
        let mut read = 0usize;
        // A photo row carries no timestamp, a frame row always does.
        let mut score_page = |rows: Vec<(String, Option<f64>, Vec<u8>)>| -> crate::Result<()> {
            read += rows.len();
            let mut keys = Vec::with_capacity(rows.len());
            let mut vectors = Vec::with_capacity(rows.len());
            for (id, ts, blob) in rows {
                let v = vector::decode(&blob).ok_or_else(|| crate::Error::CorruptRow {
                    table: if ts.is_some() {
                        "frame_embeddings"
                    } else {
                        "embeddings"
                    },
                    column: "vector",
                    detail: format!("asset {id}: blob of {} bytes is not whole f32s", blob.len()),
                })?;
                keys.push((parse_id(&id), ts));
                vectors.push(v);
            }
            for (i, score) in self.index.top_k(query, &vectors, vectors.len()) {
                let (asset, ts) = keys[i];
                let entry = best.entry(asset).or_insert((score, ts));
                if score > entry.0 {
                    *entry = (score, ts);
                }
            }
            Ok(())
        };

        if let Some(allowed) = allowed {
            let ids: Vec<String> = allowed.iter().map(|id| id_text(*id)).collect();
            for chunk in ids.chunks((page_rows / VIDEO_FRAMES_BOUND).max(1)) {
                // Safe: constant text plus `?` placeholders; every value goes
                // through `.bind`.
                let mut q = sqlx::query_as::<_, (String, Option<f64>, Vec<u8>)>(
                    sqlx::AssertSqlSafe(allowed_rows_sql(chunk.len())),
                )
                .bind(model_id);
                for id in chunk {
                    q = q.bind(id.as_str());
                }
                q = q.bind(model_id);
                for id in chunk {
                    q = q.bind(id.as_str());
                }
                score_page(q.fetch_all(&mut *conn).await.map_err(crate::Error::Query)?)?;
            }
        } else {
            let mut after_rowid = 0i64;
            loop {
                let rows: Vec<(i64, String, Vec<u8>)> = sqlx::query_as(PHOTO_PAGE)
                    .bind(model_id)
                    .bind(after_rowid)
                    .bind(page_rows as i64)
                    .fetch_all(&mut *conn)
                    .await
                    .map_err(crate::Error::Query)?;
                let Some(last) = rows.last().map(|r| r.0) else {
                    break;
                };
                after_rowid = last;
                let last_page = rows.len() < page_rows;
                score_page(
                    rows.into_iter()
                        .map(|(_, id, blob)| (id, None, blob))
                        .collect(),
                )?;
                if last_page {
                    break;
                }
            }

            let mut after: (String, f64) = (String::new(), 0.0);
            loop {
                let rows: Vec<(String, f64, Vec<u8>)> = sqlx::query_as(FRAME_PAGE)
                    .bind(model_id)
                    .bind(&after.0)
                    .bind(after.1)
                    .bind(page_rows as i64)
                    .fetch_all(&mut *conn)
                    .await
                    .map_err(crate::Error::Query)?;
                let Some((id, ts, _)) = rows.last() else {
                    break;
                };
                after = (id.clone(), *ts);
                let last_page = rows.len() < page_rows;
                score_page(
                    rows.into_iter()
                        .map(|(id, ts, blob)| (id, Some(ts), blob))
                        .collect(),
                )?;
                if last_page {
                    break;
                }
            }
        }
        Ok((read, best))
    }

    pub async fn find_by_hash(&self, hash: &str) -> crate::Result<Option<AssetId>> {
        let row: Option<(String,)> = sqlx::query_as("SELECT id FROM assets WHERE hash = ?")
            .bind(hash)
            .fetch_optional(&self.pool)
            .await
            .map_err(crate::Error::Query)?;

        Ok(row.map(|(id,)| parse_id(&id)))
    }

    pub async fn insert_asset(&self, asset: NewAsset) -> crate::Result<InsertOutcome> {
        let mut conn = self.pool.acquire().await.map_err(crate::Error::Query)?;
        insert_row(&mut conn, &asset, "copy").await
    }

    /// Insert an asset whose original stays where it is (ADR-0016), with
    /// `location` as one of its files, in one transaction. When the hash is
    /// already in the library (in either mode), no asset is inserted and
    /// the location is recorded for the asset that has it.
    pub async fn insert_referenced(
        &self,
        asset: NewAsset,
        location: &crate::roots::NewLocation,
    ) -> crate::Result<InsertOutcome> {
        let mut tx = self.pool.begin().await.map_err(crate::Error::Query)?;
        let outcome = insert_row(&mut tx, &asset, "reference").await?;
        let (InsertOutcome::Inserted(id) | InsertOutcome::Existing(id)) = outcome;
        crate::roots::upsert_location(&mut tx, id, location).await?;
        tx.commit().await.map_err(crate::Error::Query)?;
        Ok(outcome)
    }

    /// Roots and locations, over the same database (ADR-0016).
    pub fn roots(&self) -> crate::RootsRepo {
        crate::RootsRepo::new(self.pool.clone())
    }

    /// The local screen's verdicts, over the same database.
    pub fn screens(&self) -> crate::ScreensRepo {
        crate::ScreensRepo::new(self.pool.clone())
    }
}

/// Insert one asset row in `mode` ('copy' or 'reference'), or find the
/// asset that already has its hash.
async fn insert_row(
    conn: &mut sqlx::SqliteConnection,
    asset: &NewAsset,
    mode: &str,
) -> crate::Result<InsertOutcome> {
    let new_id = AssetId::new();
    // Backfill semantic: an asset that parsed-but-had-no-EXIF still gets
    // an empty-object sentinel so `WHERE exif_raw IS NULL` distinguishes
    // "never processed" from "processed, nothing there."
    let exif_raw = asset
        .exif_raw
        .clone()
        .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new()));
    let row: Option<(String,)> = sqlx::query_as(
        "INSERT INTO assets \
             (id, hash, original_filename, storage_path, file_size, mime_type, \
              date_taken, latitude, longitude, camera_make, camera_model, \
              lens_make, lens_model, focal_length, focal_length_35mm, aperture, \
              shutter, iso, orientation, altitude, gps_direction, exif_raw, \
              country_code, country_name, admin1, place, place_distance_m, \
              thumbnails_generated, duration_secs, video_codec, \
              pixel_width, pixel_height, storage_mode) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, \
                     ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, \
                     ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT (hash) DO NOTHING \
             RETURNING id",
    )
    .bind(id_text(new_id))
    .bind(&asset.hash)
    .bind(&asset.original_filename)
    .bind(asset.storage_path.to_string_lossy().as_ref())
    .bind(asset.file_size as i64)
    .bind(asset.mime_type.as_deref())
    .bind(asset.date_taken)
    .bind(asset.latitude)
    .bind(asset.longitude)
    .bind(asset.camera_make.as_deref())
    .bind(asset.camera_model.as_deref())
    .bind(asset.lens_make.as_deref())
    .bind(asset.lens_model.as_deref())
    .bind(asset.focal_length)
    .bind(asset.focal_length_35mm)
    .bind(asset.aperture)
    .bind(asset.shutter.as_deref())
    .bind(asset.iso)
    .bind(asset.orientation)
    .bind(asset.altitude)
    .bind(asset.gps_direction)
    .bind(exif_raw)
    .bind(asset.country_code.as_deref())
    .bind(asset.country_name.as_deref())
    .bind(asset.admin1.as_deref())
    .bind(asset.place.as_deref())
    .bind(asset.place_distance_m)
    .bind(asset.thumbnails_generated)
    .bind(asset.duration_secs)
    .bind(asset.video_codec.as_deref())
    .bind(asset.pixel_width)
    .bind(asset.pixel_height)
    .bind(mode)
    .fetch_optional(&mut *conn)
    .await
    .map_err(crate::Error::Query)?;

    match row {
        Some((id,)) => Ok(InsertOutcome::Inserted(parse_id(&id))),
        None => {
            let (id,): (String,) = sqlx::query_as("SELECT id FROM assets WHERE hash = ?")
                .bind(&asset.hash)
                .fetch_one(&mut *conn)
                .await
                .map_err(crate::Error::Query)?;
            Ok(InsertOutcome::Existing(parse_id(&id)))
        }
    }
}

/// The columns a [`DetailRow`] reads, for every query that returns one.
macro_rules! detail_columns {
    () => {
        "SELECT id, hash, original_filename, storage_path, file_size, mime_type, \
            imported_at, date_taken, latitude, longitude, camera_make, camera_model, \
            lens_make, lens_model, focal_length, focal_length_35mm, aperture, \
            shutter, iso, orientation, altitude, gps_direction, exif_raw, \
            country_code, country_name, admin1, place, place_distance_m, \
            thumbnails_generated, duration_secs, video_codec, \
            pixel_width, pixel_height, playback_path, storage_mode \
     FROM assets"
    };
}

const DETAIL_SELECT: &str = concat!(detail_columns!(), " WHERE id = ?");

/// The assets a clip name may mean (see [`AssetsRepo::find_assets`]): the
/// id, a hash prefix, the storage path, or an original filename ignoring
/// ASCII case, exactly or followed by any extension (narrowed in Rust).
const FIND_SELECT: &str = concat!(
    detail_columns!(),
    " WHERE id = ?1 \
       OR (?2 IS NOT NULL AND substr(hash, 1, length(?2)) = ?2) \
       OR storage_path = ?3 \
       OR lower(original_filename) = ?4 \
       OR substr(lower(original_filename), 1, length(?4) + 1) = ?4 || '.' \
     ORDER BY COALESCE(date_taken, imported_at), id"
);

#[derive(sqlx::FromRow)]
struct DetailRow {
    id: String,
    hash: String,
    original_filename: String,
    storage_path: String,
    file_size: i64,
    mime_type: Option<String>,
    imported_at: chrono::DateTime<chrono::Utc>,
    date_taken: Option<chrono::DateTime<chrono::Utc>>,
    latitude: Option<f64>,
    longitude: Option<f64>,
    camera_make: Option<String>,
    camera_model: Option<String>,
    lens_make: Option<String>,
    lens_model: Option<String>,
    focal_length: Option<f32>,
    focal_length_35mm: Option<f32>,
    aperture: Option<f32>,
    shutter: Option<String>,
    iso: Option<i32>,
    orientation: Option<i16>,
    altitude: Option<f64>,
    gps_direction: Option<f64>,
    exif_raw: Option<serde_json::Value>,
    country_code: Option<String>,
    country_name: Option<String>,
    admin1: Option<String>,
    place: Option<String>,
    place_distance_m: Option<f32>,
    thumbnails_generated: bool,
    duration_secs: Option<f64>,
    video_codec: Option<String>,
    pixel_width: Option<i64>,
    pixel_height: Option<i64>,
    playback_path: Option<String>,
    storage_mode: String,
}

impl DetailRow {
    fn into_detail(self) -> AssetDetail {
        AssetDetail {
            id: parse_id(&self.id),
            hash: parse_hash(&self.hash),
            original_filename: self.original_filename,
            storage_path: PathBuf::from(self.storage_path),
            file_size: self.file_size,
            mime_type: self.mime_type,
            imported_at: self.imported_at,
            date_taken: self.date_taken,
            latitude: self.latitude,
            longitude: self.longitude,
            camera_make: self.camera_make,
            camera_model: self.camera_model,
            lens_make: self.lens_make,
            lens_model: self.lens_model,
            focal_length: self.focal_length,
            focal_length_35mm: self.focal_length_35mm,
            aperture: self.aperture,
            shutter: self.shutter,
            iso: self.iso,
            orientation: self.orientation,
            altitude: self.altitude,
            gps_direction: self.gps_direction,
            exif_raw: self.exif_raw,
            country_code: self.country_code,
            country_name: self.country_name,
            admin1: self.admin1,
            place: self.place,
            place_distance_m: self.place_distance_m,
            thumbnails_generated: self.thumbnails_generated,
            duration_secs: self.duration_secs,
            video_codec: self.video_codec,
            pixel_width: self.pixel_width,
            pixel_height: self.pixel_height,
            playback_path: self.playback_path.map(PathBuf::from),
            referenced: self.storage_mode == "reference",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn repo() -> (tempfile::TempDir, AssetsRepo) {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = eidetic_core::Config {
            database_path: dir.path().join("eidetic.db"),
            paths: eidetic_core::Paths {
                library_dir: dir.path().join("library"),
                models_cache: dir.path().join("models"),
                cache_dir: dir.path().join("cache"),
            },
        };
        let pool = crate::connect(&config).await.expect("connect");
        (dir, AssetsRepo::new(pool))
    }

    async fn asset(repo: &AssetsRepo, n: usize, mime: &str) -> AssetId {
        let id = AssetId::new();
        sqlx::query(
            "INSERT INTO assets (id, hash, original_filename, storage_path, file_size, mime_type) \
             VALUES (?, ?, 'f', '/lib/f', 1, ?)",
        )
        .bind(id_text(id))
        .bind(format!("{n:064x}"))
        .bind(mime)
        .execute(&repo.pool)
        .await
        .expect("asset");
        id
    }

    fn unit(score: f32) -> Vec<f32> {
        vec![score, (1.0 - score * score).sqrt()]
    }

    /// Small pages give the same per-asset best as one big page, with a
    /// video's frames split across page boundaries.
    #[tokio::test]
    async fn paging_keeps_each_assets_best_row_across_page_boundaries() {
        let (_dir, repo) = repo().await;
        let model = "m";
        let photos = [0.2f32, 0.7, 0.4, 0.1];
        let mut want = std::collections::HashMap::new();
        for (n, s) in photos.iter().enumerate() {
            let id = asset(&repo, n, "image/jpeg").await;
            repo.store_embedding(id, &unit(*s), model)
                .await
                .expect("photo");
            want.insert(id, (*s, None));
        }
        for v in 0..3usize {
            let id = asset(&repo, 100 + v, "video/mp4").await;
            // Seven frames each; the best sits at a different index per video.
            let best = 0.5 + v as f32 * 0.1;
            let frames: Vec<NewFrame> = (0..7)
                .map(|k| NewFrame {
                    ts_secs: k as f64,
                    vector: unit(if k == 2 * v + 1 { best } else { 0.05 }),
                    motion: None,
                    sideways: None,
                })
                .collect();
            repo.store_frame_embeddings(id, &frames, model)
                .await
                .expect("frames");
            want.insert(id, (best, Some((2 * v + 1) as f64)));
        }
        // Another model's rows are neither scored nor counted.
        let other = asset(&repo, 200, "image/jpeg").await;
        repo.store_embedding(other, &unit(0.99), "other")
            .await
            .expect("other");

        let query = [1.0f32, 0.0];
        let mut photo_and_video: Vec<AssetId> = want.keys().copied().collect();
        photo_and_video.sort_by_key(|id| want[id].1.is_some());
        let some: std::collections::HashSet<AssetId> =
            [photo_and_video[0], photo_and_video[6]].into();
        let everything: std::collections::HashSet<AssetId> = want.keys().copied().collect();
        // Page sizes under one video's frame bound look up one asset at a
        // time; 4096 looks them all up at once.
        for page in [1, 3, 4096] {
            let mut conn = repo.pool.acquire().await.expect("conn");
            let (read, best) = repo
                .best_per_asset(&mut conn, &query, model, None, page)
                .await
                .expect("score");
            assert_eq!(read, 4 + 21, "page {page}");
            assert_eq!(best.len(), want.len(), "page {page}");
            for (id, (score, ts)) in &want {
                let (got, got_ts) = best[id];
                assert!((got - score).abs() < 1e-6, "page {page}: {got} vs {score}");
                assert_eq!(got_ts, *ts, "page {page}");
            }

            for (allowed, rows) in [(&everything, 4 + 21), (&some, 1 + 7)] {
                let (read, filtered) = repo
                    .best_per_asset(&mut conn, &query, model, Some(allowed), page)
                    .await
                    .expect("filtered");
                assert_eq!(read, rows, "page {page}: only the allowed rows are read");
                assert_eq!(filtered.len(), allowed.len(), "page {page}");
                for id in allowed {
                    assert_eq!(filtered[id], best[id], "page {page}");
                }
            }
        }
    }

    /// The `EXPLAIN QUERY PLAN` detail lines of `sql`, with every
    /// placeholder bound to NULL.
    async fn plan(repo: &AssetsRepo, sql: &str) -> Vec<String> {
        let rows: Vec<(i64, i64, i64, String)> =
            sqlx::query_as(sqlx::AssertSqlSafe(format!("EXPLAIN QUERY PLAN {sql}")))
                .fetch_all(&repo.pool)
                .await
                .expect("plan");
        rows.into_iter().map(|r| r.3).collect()
    }

    /// The page queries seek in storage order; neither sorts, since a sort
    /// per page would make a search quadratic in the library size.
    #[tokio::test]
    async fn page_queries_seek_without_sorting() {
        let (_dir, repo) = repo().await;
        for sql in [PHOTO_PAGE, FRAME_PAGE] {
            let plan = plan(&repo, sql).await;
            assert!(
                plan.iter().all(|step| !step.contains("TEMP B-TREE")),
                "{sql}: {plan:?}"
            );
            assert!(
                plan.iter().any(|step| step.starts_with("SEARCH")),
                "a keyset seek, not a scan from the start: {plan:?}"
            );
        }
    }

    /// A filtered search looks its assets up by primary key in both tables,
    /// never by scanning one.
    #[tokio::test]
    async fn allowed_rows_are_looked_up_by_key() {
        let (_dir, repo) = repo().await;
        let plan = plan(&repo, &allowed_rows_sql(3)).await;
        let reads: Vec<&String> = plan.iter().filter(|s| s.contains("embeddings")).collect();
        assert_eq!(reads.len(), 2, "{plan:?}");
        for step in reads {
            assert!(
                step.starts_with("SEARCH")
                    && step.contains("(asset_id=?)")
                    && !step.contains("model_idx"),
                "{plan:?}"
            );
        }
    }

    /// The video backlog answers "has this video a current frame?" from the
    /// `(model_id, sampling)` index alone, never touching the frame rows and
    /// their vector overflow pages.
    #[tokio::test]
    async fn the_video_backlog_reads_only_the_sampling_index() {
        let (_dir, repo) = repo().await;
        let plan = plan(&repo, &format!("SELECT COUNT(*) {PENDING_VIDEOS}")).await;
        let frames: Vec<&String> = plan
            .iter()
            .filter(|s| s.contains("frame_embeddings"))
            .collect();
        assert!(!frames.is_empty(), "{plan:?}");
        for step in frames {
            assert!(
                step.contains("USING COVERING INDEX frame_embeddings_model_idx"),
                "{plan:?}"
            );
        }
    }
}
