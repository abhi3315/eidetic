//! `eidetic embed`: a pool of decode workers reads photos and video frames
//! while one thread owns the embedding model and embeds what they hand it.
//!
//! ```text
//! dispatch (in order, one permit per worker) -> decode task per asset
//!     -> events (bounded in frames) -> model thread -> results -> writer
//! ```
//!
//! Ctrl-C: embed installs no SIGINT handler, on purpose. Every subprocess it
//! starts (ffprobe, scene detection, frame and companion extraction) is a
//! plain `eidetic_ingest::subprocess::run` child in eidetic's own process
//! group, so the terminal's Ctrl-C reaches eidetic and all of them at once,
//! and the default disposition ends them together. A handler (`watch_ctrl_c`,
//! `kill_groups_on_ctrl_c`) would turn Ctrl-C into a flag nothing here reads.
//! A video's rows are written in one transaction and a photo's vector in one
//! write, so an interrupted run leaves every asset either embedded or still
//! pending. A photo's orientation scores are a second write after its vector;
//! if that one is lost, `--backfill-sideways` scores the photo later.

use anyhow::Context;
use eidetic_core::AssetId;
use eidetic_db::{AssetsRepo, NewFrame};
use eidetic_ingest::video::VideoProbe;
use eidetic_ml::ModelInput;
use eidetic_ml::orientation::SidewaysScores;
use image::DynamicImage;
use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio::task::JoinSet;

/// Most events queued between the decode workers and the model thread. An
/// event carries at most one [`ModelInput`], whatever the source resolution:
/// 384x384 is 442 KB as 8-bit RGB, 1.2 MB as 16-bit RGBA (HDR frames tone-
/// mapped to 16-bit PNG) and 2.4 MB as 32-bit float RGBA (float TIFF or
/// EXR). So the queue holds about 28 MB typically and under 151 MB at worst.
const QUEUE_FRAMES: usize = 64;

/// Decode workers when `--jobs` is not given: half the threads, at most 8.
/// Scene detection is an ffmpeg decode that uses several cores itself.
fn default_jobs(threads: usize) -> usize {
    (threads / 2).clamp(1, 8)
}

/// Embed every pending photo and video under the active model, decoding on
/// `jobs` workers (at least 1; the default from [`default_jobs`] when `None`).
pub(crate) async fn run(
    repo: AssetsRepo,
    models_dir: PathBuf,
    jobs: Option<usize>,
) -> anyhow::Result<()> {
    let jobs = match jobs {
        Some(n) => {
            println!("Decoding with {n} worker(s) (--jobs {n})");
            n
        }
        None => {
            let threads = std::thread::available_parallelism().map_or(1, NonZeroUsize::get);
            let n = default_jobs(threads);
            println!(
                "Decoding with {n} worker(s) (default: half of {threads} threads, at most 8; \
                 set --jobs)"
            );
            n
        }
    };

    let motion_backlog = repo
        .fetch_motion_backlog()
        .await
        .context("failed to count unmeasured video moments")?
        .len();
    if motion_backlog > 0 {
        eprintln!(
            "{motion_backlog} embedded video(s) have moments without a motion score; \
             `eidetic embed --backfill-motion` measures them (reels treat them as \
             unknown until then)."
        );
    }

    // Resolved from EIDETIC_MODEL without loading the model: a row
    // produced by another model is pending work, not a finished
    // asset, and only the id — not the width — can say which is
    // which.
    let (model_id, _dim) =
        eidetic_ml::active_model().context("failed to resolve the active embedding model")?;
    // After a model change everything is "to embed" again. Say so
    // before the model loads, while stopping still keeps the old rows:
    // each asset embedded replaces its row from the other model.
    if let Err(eidetic_db::Error::ModelMismatch { active, stored }) =
        repo.check_model(model_id).await
    {
        println!(
            "The library is embedded by {stored}; this run re-embeds it under {active}, \
             replacing each asset's embedding as it goes. Press Ctrl-C now to keep the \
             old ones, and set EIDETIC_MODEL to the variant that produced them (an id \
             without @revision predates pinned revisions and needs re-embedding anyway)."
        );
    }
    let score_photos = eidetic_ml::orientation::photo_calibration(model_id).is_some();
    if eidetic_ml::orientation::calibrated(model_id) {
        let unscored = repo
            .fetch_sideways_backlog(model_id)
            .await
            .context("failed to count unscored video moments")?
            .len();
        let photos = if score_photos {
            repo.fetch_photo_sideways_backlog(model_id)
                .await
                .context("failed to count unscored photos")?
                .len()
        } else {
            0
        };
        if unscored + photos > 0 {
            eprintln!(
                "{unscored} embedded video(s) and {photos} photo(s) have not been checked \
                 for sideways or upside-down content; `eidetic embed --backfill-sideways` \
                 scores them (reels cannot turn them upright until then)."
            );
        }
    }

    let unembedded = repo
        .fetch_unembedded(model_id)
        .await
        .context("failed to fetch unembedded assets")?;
    let videos_unembedded = repo
        .fetch_videos_unembedded(model_id)
        .await
        .context("failed to fetch unembedded videos")?;
    let unembedded = crate::readable_originals(&repo, unembedded, |(id, path)| (*id, path)).await?;
    let videos_unembedded =
        crate::readable_originals(&repo, videos_unembedded, |(id, path, _)| (*id, path)).await?;

    // Videos need ffmpeg for frame extraction AND ffprobe for
    // durations (ADR-0011) — sampling without a duration would store
    // a lone t=0 frame and never revisit. Without either binary they
    // are skipped loudly, not failed.
    let ffmpeg_ok =
        eidetic_ingest::video::ffmpeg().is_some() && eidetic_ingest::video::ffprobe().is_some();
    if !videos_unembedded.is_empty() && !ffmpeg_ok {
        eprintln!(
            "Skipping {} video(s): ffmpeg/ffprobe not found. Install ffmpeg (or set \
             EIDETIC_FFMPEG_PATH / EIDETIC_FFPROBE_PATH) and re-run `eidetic embed`.",
            videos_unembedded.len()
        );
    }
    let videos_unembedded = if ffmpeg_ok {
        videos_unembedded
    } else {
        Vec::new()
    };

    if unembedded.is_empty() && videos_unembedded.is_empty() {
        println!("Nothing to do.");
        return Ok(());
    }

    println!("Loading model (downloads ~4.3 GiB on first run; 1.4 GiB with EIDETIC_MODEL=base)…");
    println!(
        "Found {} image(s) and {} video(s) to embed",
        unembedded.len(),
        videos_unembedded.len()
    );

    let assets = unembedded
        .into_iter()
        .map(|(id, path)| Asset {
            id,
            path,
            kind: Kind::Photo,
        })
        .chain(
            videos_unembedded
                .into_iter()
                .map(|(id, path, duration)| Asset {
                    id,
                    path,
                    kind: Kind::Video { duration },
                }),
        )
        .collect();
    let settings = Settings {
        jobs,
        queue: QUEUE_FRAMES,
        input_size: eidetic_ml::active_input_size()
            .context("failed to resolve the active embedding model")?,
        model_id,
        score_photos,
    };
    let summary = pipeline(
        Arc::new(repo),
        assets,
        settings,
        Arc::new(Ffmpeg),
        move || eidetic_ml::SiglipEmbedder::load(&models_dir),
    )
    .await?;

    let Summary {
        embedded,
        skipped,
        failed,
        ..
    } = summary;
    if failed > 0 {
        println!(
            "Done. Embedded {embedded}, skipped {skipped}, failed {failed}. \
             Re-run `eidetic embed` to retry the failed rows."
        );
        std::process::exit(1);
    } else {
        println!("Done. Embedded {embedded}, skipped {skipped}.");
    }
    Ok(())
}

/// One asset to embed.
pub(crate) struct Asset {
    pub id: AssetId,
    pub path: PathBuf,
    pub kind: Kind,
}

pub(crate) enum Kind {
    Photo,
    /// The stored duration; None when the import ran without ffprobe.
    Video {
        duration: Option<f64>,
    },
}

/// How a run is shaped.
pub(crate) struct Settings {
    /// Assets decoded at once.
    pub jobs: usize,
    /// Events queued for the model thread ([`QUEUE_FRAMES`]).
    pub queue: usize,
    /// The model's square input side ([`eidetic_ml::active_input_size`]).
    pub input_size: u32,
    pub model_id: &'static str,
    /// Whether the model has photo orientation thresholds.
    pub score_photos: bool,
}

/// The blocking media reads the decode workers make. [`Ffmpeg`] is the real
/// one; each method must stay safe to call from several threads at once.
pub(crate) trait Media: Send + Sync + 'static {
    fn photo(&self, path: &Path) -> eidetic_ml::Result<DynamicImage>;
    fn probe(&self, path: &Path) -> eidetic_ingest::Result<Option<VideoProbe>>;
    fn sdr(&self, path: &Path) -> Option<&'static str>;
    fn frame(
        &self,
        path: &Path,
        ts: f64,
        sdr: Option<&str>,
    ) -> eidetic_ingest::Result<Option<DynamicImage>>;
    fn motion(
        &self,
        path: &Path,
        frame: &DynamicImage,
        ts: f64,
        duration: Option<f64>,
        sdr: Option<&str>,
    ) -> eidetic_ingest::Result<Option<f32>>;
}

/// The library's decoders: the image crate (with libheif) for photos and
/// ffmpeg/ffprobe, under their deadlines (ADR-0011), for videos.
pub(crate) struct Ffmpeg;

impl Media for Ffmpeg {
    fn photo(&self, path: &Path) -> eidetic_ml::Result<DynamicImage> {
        eidetic_ml::image_io::load_oriented_image(path)
    }
    fn probe(&self, path: &Path) -> eidetic_ingest::Result<Option<VideoProbe>> {
        eidetic_ingest::video::probe(path)
    }
    fn sdr(&self, path: &Path) -> Option<&'static str> {
        eidetic_ingest::video::sdr_filter(path)
    }
    fn frame(
        &self,
        path: &Path,
        ts: f64,
        sdr: Option<&str>,
    ) -> eidetic_ingest::Result<Option<DynamicImage>> {
        eidetic_ingest::video::extract_frame(path, ts, sdr)
    }
    fn motion(
        &self,
        path: &Path,
        frame: &DynamicImage,
        ts: f64,
        duration: Option<f64>,
        sdr: Option<&str>,
    ) -> eidetic_ingest::Result<Option<f32>> {
        eidetic_ingest::motion::motion_at(path, frame, ts, duration, sdr)
    }
}

/// What the model thread runs. Loaded on that thread, which is its only
/// owner.
pub(crate) trait Model {
    fn embed(&mut self, input: &ModelInput) -> eidetic_ml::Result<Vec<f32>>;
    /// None when the model has no orientation thresholds.
    fn sideways(
        &mut self,
        input: &ModelInput,
        as_is: &[f32],
    ) -> eidetic_ml::Result<Option<SidewaysScores>>;
}

impl Model for eidetic_ml::SiglipEmbedder {
    fn embed(&mut self, input: &ModelInput) -> eidetic_ml::Result<Vec<f32>> {
        self.embed_input(input)
    }
    fn sideways(
        &mut self,
        input: &ModelInput,
        as_is: &[f32],
    ) -> eidetic_ml::Result<Option<SidewaysScores>> {
        self.sideways_scores_input(input, as_is)
    }
}

/// What happened to one asset.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Outcome {
    Embedded,
    /// Nothing usable came out of it; it stays pending.
    Skipped(String),
    /// Its rows could not be stored; it stays pending.
    Failed(String),
}

#[derive(Debug, Default)]
pub(crate) struct Summary {
    /// (asset index, outcome), in the order the assets finished.
    pub outcomes: Vec<(usize, Outcome)>,
    pub embedded: u32,
    pub skipped: u32,
    pub failed: u32,
}

/// A decode worker's message to the model thread about asset `index`. One
/// sender per asset keeps each asset's events in their order.
struct Event {
    index: usize,
    what: What,
}

enum What {
    /// A photo, or why it would not decode.
    Photo(Result<ModelInput, String>),
    Frame {
        ts: f64,
        input: ModelInput,
        motion: Option<f32>,
    },
    FrameFailed(String),
    /// The video's last event.
    End,
}

/// The model thread's result for asset `index`.
struct Done {
    index: usize,
    result: Result<Embedded, String>,
}

enum Embedded {
    Photo {
        vector: Vec<f32>,
        sideways: Option<[f32; 4]>,
    },
    Video(Vec<NewFrame>),
}

/// Embed `assets`, decoded on `settings.jobs` workers through `media`, on the
/// one model `load` gives, storing each asset as soon as it is done. Returns
/// once every asset is done, or the error that stopped the run (the model
/// failed to load or died, or a database error before an asset decoded).
/// Assets stored before the error stay stored; those still in flight are
/// left pending, whole, for the next run.
pub(crate) async fn pipeline<D: Media, M: Model>(
    repo: Arc<AssetsRepo>,
    assets: Vec<Asset>,
    settings: Settings,
    media: Arc<D>,
    load: impl FnOnce() -> eidetic_ml::Result<M> + Send + 'static,
) -> anyhow::Result<Summary> {
    let assets: Arc<[Asset]> = assets.into();
    let total = assets.len();
    let (events_tx, events_rx) = mpsc::channel(settings.queue.max(1));
    let (done_tx, mut done_rx) = mpsc::channel(settings.jobs.max(1));
    let model = tokio::task::spawn_blocking({
        let assets = assets.clone();
        let score_photos = settings.score_photos;
        move || infer(load, events_rx, done_tx, &assets, score_photos)
    });

    let permits = Arc::new(Semaphore::new(settings.jobs.max(1)));
    // The dispatcher's sender, dropped after the last asset is dispatched so
    // the model thread sees the end once every decode task has finished.
    let mut dispatch = (total > 0).then_some(events_tx);
    let mut next = 0;
    let mut started = vec![None; total];
    let mut decodes = JoinSet::new();
    let mut summary = Summary::default();
    let fatal = loop {
        tokio::select! {
            biased;
            Some(done) = done_rx.recv() => {
                let asset = &assets[done.index];
                let since = started[done.index].unwrap_or_else(Instant::now);
                let finished = summary.outcomes.len() + 1;
                let outcome = store(&repo, settings.model_id, asset, done.result, since, finished, total).await;
                match outcome {
                    Outcome::Embedded => summary.embedded += 1,
                    Outcome::Skipped(_) => summary.skipped += 1,
                    Outcome::Failed(_) => summary.failed += 1,
                }
                summary.outcomes.push((done.index, outcome));
            }
            Some(joined) = decodes.join_next() => match joined {
                Ok(Ok(())) => {}
                Ok(Err(e)) => break Some(e),
                Err(e) => break Some(anyhow::Error::new(e).context("decode task panicked")),
            },
            permit = next_permit(permits.clone(), dispatch.as_ref()), if dispatch.is_some() => {
                match (permit, dispatch.as_ref()) {
                    (Some(permit), Some(tx)) => {
                        started[next] = Some(Instant::now());
                        decodes.spawn(decode(
                            next,
                            assets.clone(),
                            repo.clone(),
                            media.clone(),
                            settings.input_size,
                            tx.clone(),
                            permit,
                        ));
                        next += 1;
                        if next == total {
                            dispatch = None;
                        }
                    }
                    // The model thread is gone: decode nothing more.
                    _ => dispatch = None,
                }
            }
            else => break None,
        }
    };

    if let Some(e) = fatal {
        // Stop the model thread at its next event (it checks whether the
        // results are still wanted), which ends every decode at its next send.
        drop(done_rx);
        drop(dispatch);
        decodes.abort_all();
        return Err(e);
    }
    match model.await {
        Err(e) => Err(anyhow::Error::new(e))
            .context("embed worker panicked or died mid-job; check for OOM or ONNX error above"),
        Ok(Err(e)) => Err(e).context(
            "failed to load SigLIP 2 model; check your internet connection and that \
             ~/.cache/eidetic/models is intact",
        ),
        Ok(Ok(())) => Ok(summary),
    }
}

/// A decode permit, or None once the model thread has stopped taking events
/// (or there is nothing left to dispatch).
async fn next_permit(
    permits: Arc<Semaphore>,
    tx: Option<&mpsc::Sender<Event>>,
) -> Option<OwnedSemaphorePermit> {
    let tx = tx?;
    tokio::select! {
        biased;
        _ = tx.closed() => None,
        permit = permits.acquire_owned() => permit.ok(),
    }
}

/// Decode asset `index` and send its events, holding `_permit` throughout so
/// at most `jobs` assets are decoded at once. A video's probe backfill and
/// scene detection (a full decode) count against the permit too. Errors are
/// fatal to the run: database errors, and a decode thread's panic.
async fn decode<D: Media>(
    index: usize,
    assets: Arc<[Asset]>,
    repo: Arc<AssetsRepo>,
    media: Arc<D>,
    input_size: u32,
    tx: mpsc::Sender<Event>,
    _permit: OwnedSemaphorePermit,
) -> anyhow::Result<()> {
    let asset = &assets[index];
    let path = asset.path.clone();
    let duration = match asset.kind {
        Kind::Photo => {
            return tokio::task::spawn_blocking(move || {
                // The full-size picture is dropped here; only the model's
                // square copy travels.
                let input = media
                    .photo(&path)
                    .map(|img| ModelInput::new(&img, input_size))
                    .map_err(|e| e.to_string());
                let _ = tx.blocking_send(Event {
                    index,
                    what: What::Photo(input),
                });
            })
            .await
            .context("decode thread panicked");
        }
        Kind::Video {
            duration: Some(d), ..
        } => Some(d),
        // A video imported without ffprobe has no stored duration;
        // re-probe now and backfill the metadata while we are here.
        Kind::Video { duration: None } => {
            let probed = tokio::task::spawn_blocking({
                let media = media.clone();
                let path = path.clone();
                move || media.probe(&path)
            })
            .await
            .context("probe thread panicked")?;
            match probed {
                Ok(Some(p)) => {
                    repo.update_video_probe(
                        asset.id,
                        p.duration_secs,
                        p.video_codec.as_deref(),
                        p.width,
                        p.height,
                    )
                    .await
                    .context("failed to store probe metadata")?;
                    p.duration_secs
                }
                Ok(None) => None,
                Err(e) => {
                    // Reported as skipped, like a video with no usable frame.
                    for what in [What::FrameFailed(e.to_string()), What::End] {
                        if tx.send(Event { index, what }).await.is_err() {
                            break;
                        }
                    }
                    return Ok(());
                }
            }
        }
    };
    let scenes = crate::video_scenes(&repo, asset.id, &path).await?;
    let timestamps = eidetic_ingest::video::embed_sample_timestamps(duration, &scenes);
    tokio::task::spawn_blocking(move || {
        decode_frames(&*media, index, &path, timestamps, duration, input_size, &tx)
    })
    .await
    .context("decode thread panicked")
}

/// Extract and measure each sampled frame of one video, sending each as it
/// is ready, then [`What::End`]. Returns early once the model thread is gone.
fn decode_frames<D: Media>(
    media: &D,
    index: usize,
    path: &Path,
    timestamps: Vec<f64>,
    duration: Option<f64>,
    input_size: u32,
    tx: &mpsc::Sender<Event>,
) {
    let send = |what| tx.blocking_send(Event { index, what }).is_ok();
    let sdr = media.sdr(path);
    for ts in timestamps {
        let what = match media.frame(path, ts, sdr) {
            // The file wedges the decoder: every remaining timestamp would
            // wait out the same deadline.
            Err(e @ eidetic_ingest::Error::SubprocessTimeout { .. }) => {
                if !send(What::FrameFailed(e.to_string())) {
                    return;
                }
                break;
            }
            Err(e) => What::FrameFailed(e.to_string()),
            Ok(None) => What::FrameFailed("ffmpeg disappeared mid-run".to_string()),
            Ok(Some(frame)) => {
                // An unmeasurable companion leaves motion NULL; it never
                // fails the frame or reads as a still shot.
                let motion = media.motion(path, &frame, ts, duration, sdr).ok().flatten();
                What::Frame {
                    ts,
                    input: ModelInput::new(&frame, input_size),
                    motion,
                }
            }
        };
        if !send(what) {
            return;
        }
    }
    send(What::End);
}

/// A video's frames embedded so far, and the first reason one failed.
#[derive(Default)]
struct Open {
    frames: Vec<NewFrame>,
    first_err: Option<String>,
}

/// The model thread: load the model, then embed every event until the decode
/// workers are done or the results are no longer wanted. Returns only the
/// load error; a frame that fails to embed is that frame's error.
fn infer<M: Model>(
    load: impl FnOnce() -> eidetic_ml::Result<M>,
    mut events: mpsc::Receiver<Event>,
    done: mpsc::Sender<Done>,
    assets: &[Asset],
    score_photos: bool,
) -> eidetic_ml::Result<()> {
    let mut model = load()?;
    let mut open: HashMap<usize, Open> = HashMap::new();
    while let Some(Event { index, what }) = events.blocking_recv() {
        if done.is_closed() {
            break;
        }
        let result = match what {
            What::Photo(input) => Some(input.and_then(|input| {
                let vector = model.embed(&input).map_err(|e| e.to_string())?;
                // A score that fails or is not finite leaves the
                // photo unscored, never unembedded.
                let sideways = if score_photos {
                    model
                        .sideways(&input, &vector)
                        .ok()
                        .flatten()
                        .and_then(|s| s.row())
                } else {
                    None
                };
                Ok(Embedded::Photo { vector, sideways })
            })),
            What::Frame { ts, input, motion } => {
                let video = open.entry(index).or_default();
                match model.embed(&input) {
                    Ok(vector) => {
                        // Same rule: an unscored frame is NULL, never a
                        // failed frame.
                        let sideways = match model.sideways(&input, &vector) {
                            Ok(s) => s.and_then(|s| s.row()),
                            Err(e) => {
                                tracing::warn!(
                                    "sideways scoring failed at {ts:.1}s of {}: {e}",
                                    assets[index].path.display()
                                );
                                None
                            }
                        };
                        video.frames.push(NewFrame {
                            ts_secs: ts,
                            vector,
                            motion,
                            sideways,
                        });
                    }
                    Err(e) => {
                        video.first_err.get_or_insert(e.to_string());
                    }
                }
                None
            }
            What::FrameFailed(e) => {
                open.entry(index).or_default().first_err.get_or_insert(e);
                None
            }
            // Frames that embedded stay embedded: a container whose tail is
            // unreadable (truncated file, audio outlasting video) still
            // contributes its good frames. Only a video with NO usable frame
            // is reported as an error, and retried next run.
            What::End => {
                let Open { frames, first_err } = open.remove(&index).unwrap_or_default();
                Some(match (frames.is_empty(), first_err) {
                    (true, Some(e)) => Err(e),
                    _ => Ok(Embedded::Video(frames)),
                })
            }
        };
        if let Some(result) = result
            && done.blocking_send(Done { index, result }).is_err()
        {
            break;
        }
    }
    Ok(())
}

/// Store one asset's result and print its line: `finished` counts the assets
/// done so far, this one included.
async fn store(
    repo: &AssetsRepo,
    model_id: &str,
    asset: &Asset,
    result: Result<Embedded, String>,
    started: Instant,
    finished: usize,
    total: usize,
) -> Outcome {
    let path = asset.path.display();
    // Keep going. Rows with NULL embedding are retried on the next run.
    let failed = |e: eidetic_db::Error| {
        eprintln!("  failed to store {path}: {e}");
        Outcome::Failed(e.to_string())
    };
    match result {
        Err(e) => {
            eprintln!("  skipped {path}: {e}");
            Outcome::Skipped(e)
        }
        Ok(Embedded::Photo { vector, sideways }) => {
            match repo.store_embedding(asset.id, &vector, model_id).await {
                Ok(()) => {
                    // Unstored scores stay in the backfill's backlog.
                    if let Some(s) = sideways
                        && let Err(e) = repo.store_photo_sideways(asset.id, model_id, s).await
                    {
                        eprintln!("  failed to store orientation scores: {e}");
                    }
                    println!("[{finished}/{total}] {path}");
                    Outcome::Embedded
                }
                Err(e) => failed(e),
            }
        }
        Ok(Embedded::Video(frames)) => {
            match repo
                .store_frame_embeddings(asset.id, &frames, model_id)
                .await
            {
                Ok(()) => {
                    println!(
                        "[{finished}/{total}] {path} ({} frame(s), {:.1} s)",
                        frames.len(),
                        started.elapsed().as_secs_f64()
                    );
                    Outcome::Embedded
                }
                Err(e) => failed(e),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    const MODEL: &str = "stub-model";
    const SIZE: u32 = 8;

    #[test]
    fn default_jobs_is_half_the_threads_at_most_eight() {
        assert_eq!(default_jobs(1), 1);
        assert_eq!(default_jobs(2), 1);
        assert_eq!(default_jobs(6), 3);
        assert_eq!(default_jobs(16), 8);
        assert_eq!(default_jobs(64), 8);
    }

    /// A migrated database in its own temp dir; keep the guard alive.
    async fn temp_repo() -> (tempfile::TempDir, Arc<AssetsRepo>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = eidetic_core::Config {
            database_path: dir.path().join("eidetic.db"),
            paths: eidetic_core::Paths {
                library_dir: dir.path().join("library"),
                models_cache: dir.path().join("models"),
                cache_dir: dir.path().join("cache"),
            },
        };
        let pool = eidetic_db::connect(&config).await.expect("connect");
        (dir, Arc::new(AssetsRepo::new(pool)))
    }

    /// Insert photos `p0.jpg..` and videos `v0.mp4..` of the given durations
    /// (None: imported without ffprobe), each video with its scene detection
    /// already stored as single-shot, so no ffmpeg runs.
    async fn library(repo: &AssetsRepo, photos: usize, videos: &[Option<f64>]) {
        let names = (0..photos)
            .map(|i| (format!("p{i}.jpg"), "image/jpeg", None))
            .chain(
                videos
                    .iter()
                    .enumerate()
                    .map(|(i, d)| (format!("v{i}.mp4"), "video/mp4", *d)),
            );
        for (n, (name, mime, duration)) in names.enumerate() {
            let asset = eidetic_db::NewAsset {
                hash: format!("{n:064x}"),
                original_filename: name.clone(),
                storage_path: PathBuf::from(format!("/library/{name}")),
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
                duration_secs: duration,
                video_codec: None,
                pixel_width: None,
                pixel_height: None,
            };
            let eidetic_db::InsertOutcome::Inserted(id) =
                repo.insert_asset(asset).await.expect("insert")
            else {
                panic!("{name} was already there");
            };
            if mime.starts_with("video/") {
                repo.store_video_scenes(id, &[]).await.expect("scenes");
            }
        }
    }

    /// What `run` embeds: pending photos by id, then pending videos by id.
    async fn pending(repo: &AssetsRepo) -> Vec<Asset> {
        let photos = repo.fetch_unembedded(MODEL).await.expect("photos");
        let videos = repo.fetch_videos_unembedded(MODEL).await.expect("videos");
        photos
            .into_iter()
            .map(|(id, path)| Asset {
                id,
                path,
                kind: Kind::Photo,
            })
            .chain(videos.into_iter().map(|(id, path, duration)| Asset {
                id,
                path,
                kind: Kind::Video { duration },
            }))
            .collect()
    }

    fn name(path: &Path) -> String {
        path.file_name()
            .expect("a file name")
            .to_string_lossy()
            .into_owned()
    }

    /// The red value that tells an asset's pictures apart: its number, plus
    /// 100 for a video.
    fn tag(name: &str) -> u8 {
        let n: u8 = name[1..name.find('.').expect("an extension")]
            .parse()
            .expect("a number");
        if name.starts_with('v') { 100 + n } else { n }
    }

    /// A small solid picture: red = the asset's tag, green = the moment.
    fn picture(name: &str, green: u8) -> DynamicImage {
        DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            12,
            10,
            image::Rgb([tag(name), green, 7]),
        ))
    }

    /// Stub decoders and model sharing their counters.
    #[derive(Default)]
    struct Stub {
        /// How long each photo or frame decode takes.
        decode_pause: Duration,
        /// How long each embed takes.
        model_pause: Duration,
        /// The model panics on this embed (1-based).
        panic_at: Option<usize>,
        /// File name, and the 1-based `frame` call of it that times out.
        timeout: Option<(&'static str, usize)>,
        /// Files whose photo decode, probe and every frame fail.
        broken: Vec<&'static str>,
        active: AtomicUsize,
        peak: AtomicUsize,
        /// Pictures decoded but not yet taken by the model, and the most seen.
        in_flight: AtomicUsize,
        in_flight_peak: AtomicUsize,
        embeds: AtomicUsize,
        /// File names in the order their decode started.
        starts: Mutex<Vec<String>>,
        frame_calls: Mutex<HashMap<String, usize>>,
        /// Tags in the order the model embedded them.
        receipts: Mutex<Vec<u8>>,
    }

    impl Stub {
        /// Count one decode in flight for its duration.
        fn decoding(&self) {
            let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(now, Ordering::SeqCst);
            std::thread::sleep(self.decode_pause);
            self.active.fetch_sub(1, Ordering::SeqCst);
        }

        fn decoded(&self) {
            let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.in_flight_peak.fetch_max(now, Ordering::SeqCst);
        }

        fn broken(&self, path: &Path) -> bool {
            self.broken.contains(&name(path).as_str())
        }
    }

    impl Media for Stub {
        fn photo(&self, path: &Path) -> eidetic_ml::Result<DynamicImage> {
            self.starts.lock().unwrap().push(name(path));
            self.decoding();
            if self.broken(path) {
                return Err(eidetic_ml::Error::Inference(format!(
                    "{} is not a picture",
                    name(path)
                )));
            }
            self.decoded();
            Ok(picture(&name(path), 0))
        }

        fn probe(&self, path: &Path) -> eidetic_ingest::Result<Option<VideoProbe>> {
            if self.broken(path) {
                return Err(eidetic_ingest::Error::VideoProbe {
                    path: path.to_path_buf(),
                    detail: "moov atom not found".into(),
                });
            }
            Ok(Some(VideoProbe {
                duration_secs: Some(12.0),
                ..VideoProbe::default()
            }))
        }

        fn sdr(&self, path: &Path) -> Option<&'static str> {
            self.starts.lock().unwrap().push(name(path));
            None
        }

        fn frame(
            &self,
            path: &Path,
            ts: f64,
            _sdr: Option<&str>,
        ) -> eidetic_ingest::Result<Option<DynamicImage>> {
            let call = {
                let mut calls = self.frame_calls.lock().unwrap();
                let n = calls.entry(name(path)).or_default();
                *n += 1;
                *n
            };
            self.decoding();
            if self
                .timeout
                .is_some_and(|(n, at)| n == name(path) && at == call)
            {
                return Err(eidetic_ingest::Error::SubprocessTimeout {
                    program: "ffmpeg".into(),
                    subject: path.to_path_buf(),
                    elapsed: Duration::from_secs(30),
                    deadline: Duration::from_secs(30),
                    stderr_tail: String::new(),
                });
            }
            if self.broken(path) {
                return Err(eidetic_ingest::Error::FrameExtract {
                    path: path.to_path_buf(),
                    ts_secs: ts,
                    detail: "Invalid data found when processing input".into(),
                });
            }
            self.decoded();
            Ok(Some(picture(&name(path), (ts * 10.0) as u8)))
        }

        fn motion(
            &self,
            _path: &Path,
            _frame: &DynamicImage,
            ts: f64,
            _duration: Option<f64>,
            _sdr: Option<&str>,
        ) -> eidetic_ingest::Result<Option<f32>> {
            Ok(Some((ts / 100.0) as f32))
        }
    }

    struct StubModel(Arc<Stub>);

    impl Model for StubModel {
        fn embed(&mut self, input: &ModelInput) -> eidetic_ml::Result<Vec<f32>> {
            let stub = &self.0;
            let n = stub.embeds.fetch_add(1, Ordering::SeqCst) + 1;
            if stub.panic_at == Some(n) {
                panic!("the model died at embed {n}");
            }
            stub.in_flight.fetch_sub(1, Ordering::SeqCst);
            std::thread::sleep(stub.model_pause);
            let [r, g, b] = input.image().to_rgb8().get_pixel(0, 0).0;
            stub.receipts.lock().unwrap().push(r);
            Ok(vec![f32::from(r), f32::from(g), f32::from(b)])
        }

        fn sideways(
            &mut self,
            _input: &ModelInput,
            as_is: &[f32],
        ) -> eidetic_ml::Result<Option<SidewaysScores>> {
            Ok(Some(SidewaysScores {
                as_is: as_is[0] / 255.0,
                cw: as_is[1] / 255.0,
                ccw: 0.25,
                upside_down: -0.5,
            }))
        }
    }

    async fn embed_with(
        repo: &Arc<AssetsRepo>,
        stub: &Arc<Stub>,
        jobs: usize,
        queue: usize,
    ) -> anyhow::Result<(Vec<Asset>, Summary)> {
        let assets = pending(repo).await;
        let listed = pending(repo).await;
        let settings = Settings {
            jobs,
            queue,
            input_size: SIZE,
            model_id: MODEL,
            score_photos: true,
        };
        let model = stub.clone();
        let summary = pipeline(repo.clone(), assets, settings, stub.clone(), move || {
            Ok(StubModel(model))
        })
        .await?;
        Ok((listed, summary))
    }

    /// Every stored row, keyed by file name: a photo's vector and scores, a
    /// video's frames (timestamp, vector, motion) and per-frame scores.
    async fn rows(repo: &AssetsRepo) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        let all = repo.fetch_all_hashes().await.expect("assets");
        let ids: Vec<AssetId> = all.iter().map(|(id, _, _)| *id).collect();
        let photo_scores = repo
            .fetch_photo_sideways(MODEL, &ids)
            .await
            .expect("scores");
        let clip_scores = repo.fetch_clip_sideways(MODEL, &ids).await.expect("scores");
        for (id, path, vector) in repo.fetch_all_image_embeddings(MODEL).await.expect("rows") {
            out.insert(
                name(&path),
                format!("{vector:?} {:?}", photo_scores.get(&id)),
            );
        }
        for (id, path, vectors) in repo
            .fetch_all_frame_embedding_sets(MODEL)
            .await
            .expect("rows")
        {
            let keys: Vec<eidetic_db::MomentKey> = embedded_timestamps(&vectors)
                .map(|at| eidetic_db::MomentKey {
                    asset: id,
                    at: Some(at),
                })
                .collect();
            let moments = repo
                .fetch_moment_signals(MODEL, &keys)
                .await
                .expect("moments");
            let moments: Vec<_> = moments
                .iter()
                .map(|m| (m.ts_secs, m.embedding.clone(), m.motion))
                .collect();
            out.insert(
                name(&path),
                format!("{moments:?} {:?}", clip_scores.get(&id)),
            );
        }
        out
    }

    /// The timestamps the stub's frames were sampled at, read back from
    /// their green value (tenths of a second).
    fn embedded_timestamps(vectors: &[Vec<f32>]) -> impl Iterator<Item = f64> + '_ {
        vectors.iter().map(|v| f64::from(v[1]) / 10.0)
    }

    fn outcome_of<'a>(summary: &'a Summary, assets: &[Asset], file: &str) -> &'a Outcome {
        summary
            .outcomes
            .iter()
            .find(|(i, _)| name(&assets[*i].path) == file)
            .map(|(_, o)| o)
            .unwrap_or_else(|| panic!("{file} has no outcome"))
    }

    /// Frame counts per video file name.
    async fn frame_counts(repo: &AssetsRepo) -> HashMap<String, usize> {
        repo.fetch_all_frame_embedding_sets(MODEL)
            .await
            .expect("rows")
            .into_iter()
            .map(|(_, path, v)| (name(&path), v.len()))
            .collect()
    }

    fn sampled(secs: f64) -> usize {
        eidetic_ingest::video::embed_sample_timestamps(Some(secs), &[]).len()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_pool_never_decodes_more_than_jobs_at_once() {
        let (_tmp, repo) = temp_repo().await;
        library(&repo, 6, &[Some(12.0); 6]).await;
        let stub = Arc::new(Stub {
            decode_pause: Duration::from_millis(30),
            ..Stub::default()
        });
        let (_, summary) = embed_with(&repo, &stub, 3, QUEUE_FRAMES).await.unwrap();
        assert_eq!(summary.embedded, 12);
        let peak = stub.peak.load(Ordering::SeqCst);
        assert!(peak <= 3, "{peak} decodes ran at once");
        assert!(peak > 1, "the decodes never overlapped");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_slow_model_does_not_let_decoded_frames_pile_up() {
        let (_tmp, repo) = temp_repo().await;
        library(&repo, 0, &[Some(33.0); 4]).await;
        assert_eq!(sampled(33.0), 10);
        let stub = Arc::new(Stub {
            model_pause: Duration::from_millis(30),
            ..Stub::default()
        });
        let (queue, jobs) = (4, 3);
        let (_, summary) = embed_with(&repo, &stub, jobs, queue).await.unwrap();
        assert_eq!(summary.embedded, 4);
        let peak = stub.in_flight_peak.load(Ordering::SeqCst);
        // Queued events, plus one decoded frame per worker waiting to send.
        assert!(
            peak <= queue + jobs + 1,
            "{peak} frames waited for the model"
        );
        assert!(peak >= queue, "the queue never filled ({peak})");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_wedged_video_stops_only_its_own_timestamps() {
        let (_tmp, repo) = temp_repo().await;
        library(&repo, 2, &[Some(12.0); 3]).await;
        let stub = Arc::new(Stub {
            decode_pause: Duration::from_millis(5),
            timeout: Some(("v1.mp4", 2)),
            ..Stub::default()
        });
        let (assets, summary) = embed_with(&repo, &stub, 3, QUEUE_FRAMES).await.unwrap();
        assert_eq!(stub.frame_calls.lock().unwrap()["v1.mp4"], 2);
        // Its good frame is kept, as for any partly readable video.
        assert_eq!(outcome_of(&summary, &assets, "v1.mp4"), &Outcome::Embedded);
        let counts = frame_counts(&repo).await;
        assert_eq!(counts["v1.mp4"], 1);
        assert_eq!(counts["v0.mp4"], sampled(12.0));
        assert_eq!(counts["v2.mp4"], sampled(12.0));
        assert_eq!(summary.embedded, 5);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_video_wedged_at_its_first_timestamp_is_skipped() {
        let (_tmp, repo) = temp_repo().await;
        library(&repo, 1, &[Some(12.0); 2]).await;
        let stub = Arc::new(Stub {
            timeout: Some(("v0.mp4", 1)),
            ..Stub::default()
        });
        let (assets, summary) = embed_with(&repo, &stub, 2, QUEUE_FRAMES).await.unwrap();
        assert_eq!(stub.frame_calls.lock().unwrap()["v0.mp4"], 1);
        let Outcome::Skipped(why) = outcome_of(&summary, &assets, "v0.mp4") else {
            panic!("v0 was not skipped");
        };
        assert!(why.contains("was killed after"), "{why}");
        assert_eq!((summary.embedded, summary.skipped), (2, 1));
        let still: Vec<_> = pending(&repo).await.iter().map(|a| name(&a.path)).collect();
        assert_eq!(still, ["v0.mp4"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_asset_with_nothing_usable_is_skipped_and_stays_pending() {
        let (_tmp, repo) = temp_repo().await;
        // v0's frames fail; v1 has no duration and fails to probe.
        library(&repo, 2, &[Some(12.0), None, Some(12.0)]).await;
        let stub = Arc::new(Stub {
            broken: vec!["p0.jpg", "v0.mp4", "v1.mp4"],
            ..Stub::default()
        });
        let (assets, summary) = embed_with(&repo, &stub, 2, QUEUE_FRAMES).await.unwrap();
        assert_eq!(
            outcome_of(&summary, &assets, "p0.jpg"),
            &Outcome::Skipped("inference failed: p0.jpg is not a picture".into())
        );
        let first = eidetic_ingest::video::embed_sample_timestamps(Some(12.0), &[])[0];
        assert_eq!(
            outcome_of(&summary, &assets, "v0.mp4"),
            &Outcome::Skipped(format!(
                "frame extraction failed for /library/v0.mp4 at {first:.1}s: Invalid data \
                 found when processing input"
            ))
        );
        assert_eq!(
            outcome_of(&summary, &assets, "v1.mp4"),
            &Outcome::Skipped("ffprobe failed for /library/v1.mp4: moov atom not found".into())
        );
        assert_eq!(
            (summary.embedded, summary.skipped, summary.failed),
            (2, 3, 0)
        );
        let mut still: Vec<_> = pending(&repo).await.iter().map(|a| name(&a.path)).collect();
        still.sort();
        assert_eq!(still, ["p0.jpg", "v0.mp4", "v1.mp4"]);
        let stored = rows(&repo).await;
        assert_eq!(stored.keys().collect::<Vec<_>>(), ["p1.jpg", "v2.mp4"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_interrupted_run_leaves_every_asset_whole_or_pending() {
        let (_tmp, repo) = temp_repo().await;
        library(&repo, 3, &[Some(12.0); 4]).await;
        let stub = Arc::new(Stub {
            decode_pause: Duration::from_millis(2),
            panic_at: Some(12),
            ..Stub::default()
        });
        let Err(err) = embed_with(&repo, &stub, 2, QUEUE_FRAMES).await else {
            panic!("the run outlived its model");
        };
        assert!(
            format!("{err:#}").contains("embed worker panicked or died mid-job"),
            "{err:#}"
        );
        let counts = frame_counts(&repo).await;
        for (video, n) in &counts {
            assert_eq!(*n, sampled(12.0), "{video} was half-written");
        }
        let photos = repo.fetch_all_image_embeddings(MODEL).await.unwrap().len();
        let still = pending(&repo).await;
        assert_eq!(photos + counts.len() + still.len(), 7);
        assert!(!still.is_empty(), "everything was embedded");
        assert!(
            photos + counts.len() > 0,
            "nothing finished before the model died"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_model_that_fails_to_load_stops_the_run_and_stores_nothing() {
        let (_tmp, repo) = temp_repo().await;
        library(&repo, 3, &[Some(12.0); 3]).await;
        let stub = Arc::new(Stub {
            decode_pause: Duration::from_millis(5),
            ..Stub::default()
        });
        let settings = Settings {
            jobs: 2,
            queue: 2,
            input_size: SIZE,
            model_id: MODEL,
            score_photos: true,
        };
        let run = pipeline(
            repo.clone(),
            pending(&repo).await,
            settings,
            stub.clone(),
            || -> eidetic_ml::Result<StubModel> {
                Err(eidetic_ml::Error::ModelLoad(
                    "vision_model.onnx is truncated".into(),
                ))
            },
        );
        let Err(err) = tokio::time::timeout(Duration::from_secs(10), run)
            .await
            .expect("the run hung after the model failed to load")
        else {
            panic!("the run succeeded without a model");
        };
        assert!(
            format!("{err:#}").contains("failed to load SigLIP 2 model"),
            "{err:#}"
        );
        assert_eq!(pending(&repo).await.len(), 6);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn one_job_keeps_the_sequential_order() {
        let (_tmp, repo) = temp_repo().await;
        library(&repo, 4, &[Some(12.0); 3]).await;
        let stub = Arc::new(Stub {
            decode_pause: Duration::from_millis(2),
            ..Stub::default()
        });
        let (assets, summary) = embed_with(&repo, &stub, 1, QUEUE_FRAMES).await.unwrap();
        let order: Vec<String> = assets.iter().map(|a| name(&a.path)).collect();
        assert_eq!(*stub.starts.lock().unwrap(), order);
        let mut receipts = stub.receipts.lock().unwrap().clone();
        receipts.dedup();
        assert_eq!(receipts, order.iter().map(|n| tag(n)).collect::<Vec<_>>());
        let written: Vec<usize> = summary.outcomes.iter().map(|(i, _)| *i).collect();
        assert_eq!(written, (0..assets.len()).collect::<Vec<_>>());
        assert_eq!(stub.peak.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn results_do_not_depend_on_jobs() {
        let mut runs = Vec::new();
        for jobs in [1, 4] {
            let (tmp, repo) = temp_repo().await;
            library(&repo, 5, &[Some(12.0), Some(33.0), Some(2.0), None]).await;
            let stub = Arc::new(Stub {
                decode_pause: Duration::from_millis(3),
                timeout: Some(("v1.mp4", 6)),
                broken: vec!["p3.jpg"],
                ..Stub::default()
            });
            let (assets, summary) = embed_with(&repo, &stub, jobs, 4).await.unwrap();
            let mut outcomes: Vec<(String, Outcome)> = summary
                .outcomes
                .iter()
                .map(|(i, o)| (name(&assets[*i].path), o.clone()))
                .collect();
            outcomes.sort_by(|a, b| a.0.cmp(&b.0));
            runs.push((outcomes, rows(&repo).await));
            drop(tmp);
        }
        assert_eq!(runs[0].1.len(), 8, "{:?}", runs[0].1.keys());
        assert_eq!(runs[0], runs[1]);
    }
}
