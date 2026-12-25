//! Search cost at library scale: time and peak Rust heap per query over a
//! synthetic library of videos with many frames each (ADR-0011).
//!
//! Run by hand, in release:
//!
//! ```text
//! cargo test -p eidetic-db --release --test search_scale -- --ignored --nocapture
//! ```
//!
//! For each frame count in `EIDETIC_BENCH_FRAMES` (comma-separated, default
//! `5,60`): `EIDETIC_BENCH_VIDEOS` (default 10000) videos of that many
//! frames, plus 1000 photos, all 1152-dim. At 10k x 60 the database is about
//! 3 GB; it goes under `EIDETIC_BENCH_DIR`, by default Cargo's
//! `CARGO_TARGET_TMPDIR` inside `target/` (a real disk, unlike a tmpfs
//! `/tmp`), and is deleted afterwards. Only the public API is used, so the
//! same file runs against any revision of the repo.
//!
//! The heap figure counts Rust allocations only; SQLite's page cache is
//! allocated in C and not included.

use eidetic_db::{AssetsRepo, InsertOutcome, NewAsset, NewFrame};
use std::alloc::{GlobalAlloc, Layout, System};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

// SAFETY: forwards to the system allocator; only adds bookkeeping.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: same contract as the caller's.
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            let now = LIVE.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            PEAK.fetch_max(now, Ordering::Relaxed);
        }
        p
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: same contract as the caller's.
        unsafe { System.dealloc(ptr, layout) };
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

const DIM: usize = 1152;
const PHOTOS: usize = 1000;
const MODEL: &str = "bench-model";

/// Linear congruential generator (Numerical Recipes constants), so runs are
/// reproducible without a rand dependency.
struct Lcg(u64);

impl Lcg {
    fn uniform(&mut self) -> f32 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((self.0 >> 40) as f32 + 0.5) / (1u64 << 24) as f32
    }

    /// A standard normal sample (Box-Muller).
    fn normal(&mut self) -> f32 {
        let (u, v) = (self.uniform(), self.uniform());
        (-2.0 * u.ln()).sqrt() * (std::f32::consts::TAU * v).cos()
    }

    fn unit(&mut self) -> Vec<f32> {
        normalise((0..DIM).map(|_| self.normal()).collect())
    }
}

fn normalise(mut v: Vec<f32>) -> Vec<f32> {
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    v.iter_mut().for_each(|x| *x /= n);
    v
}

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn asset(n: usize, mime: &str) -> NewAsset {
    NewAsset {
        hash: format!("{n:064x}"),
        original_filename: format!("{n}"),
        storage_path: PathBuf::from(format!("/lib/{n}")),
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
        duration_secs: Some(240.0),
        video_codec: None,
        pixel_width: None,
        pixel_height: None,
    }
}

async fn insert(repo: &AssetsRepo, a: NewAsset) -> eidetic_core::AssetId {
    match repo.insert_asset(a).await.expect("insert") {
        InsertOutcome::Inserted(id) | InsertOutcome::Existing(id) => id,
    }
}

/// Median wall time and the largest peak heap over `runs` calls of `f`.
async fn measure<F, Fut>(runs: usize, mut f: F) -> (Duration, usize)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    f().await; // warm-up: page cache, prepared statements
    let mut times = Vec::with_capacity(runs);
    let mut peak = 0;
    for _ in 0..runs {
        let base = LIVE.load(Ordering::Relaxed);
        PEAK.store(base, Ordering::Relaxed);
        let t = Instant::now();
        f().await;
        times.push(t.elapsed());
        peak = peak.max(PEAK.load(Ordering::Relaxed).saturating_sub(base));
    }
    times.sort();
    (times[runs / 2], peak)
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "builds multi-GB libraries; run by hand in release"]
async fn search_cost_at_library_scale() {
    let videos = env_usize("EIDETIC_BENCH_VIDEOS", 10_000);
    let counts = std::env::var("EIDETIC_BENCH_FRAMES").unwrap_or_else(|_| "5,60".into());
    for frames in counts.split(',') {
        let frames = frames.trim().parse().expect("EIDETIC_BENCH_FRAMES: counts");
        bench(videos, frames).await;
    }
}

async fn bench(videos: usize, frames: usize) {
    let parent = std::env::var_os("EIDETIC_BENCH_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_TARGET_TMPDIR")));
    let dir = tempfile::tempdir_in(parent).expect("bench dir");
    let config = eidetic_core::Config {
        database_path: dir.path().join("eidetic.db"),
        paths: eidetic_core::Paths {
            library_dir: dir.path().join("library"),
            models_cache: dir.path().join("models"),
            cache_dir: dir.path().join("cache"),
        },
    };
    let repo = AssetsRepo::new(eidetic_db::connect(&config).await.expect("connect"));

    let mut rng = Lcg(0x5eed);
    let t = Instant::now();
    let mut photo_ids = std::collections::HashSet::new();
    for p in 0..PHOTOS {
        let id = insert(&repo, asset(p, "image/jpeg")).await;
        repo.store_embedding(id, &rng.unit(), MODEL)
            .await
            .expect("photo");
        photo_ids.insert(id);
    }
    // A video's frames share its look: a base vector plus per-frame noise,
    // so a query's top rows bunch up in a few videos as they do for real.
    for v in 0..videos {
        let id = insert(&repo, asset(PHOTOS + v, "video/mp4")).await;
        let base = rng.unit();
        let rows: Vec<NewFrame> = (0..frames)
            .map(|k| {
                let noise = rng.unit();
                NewFrame {
                    ts_secs: 24.0 + 3.0 * k as f64,
                    vector: normalise(base.iter().zip(&noise).map(|(b, n)| b + 0.5 * n).collect()),
                    motion: None,
                    sideways: None,
                }
            })
            .collect();
        repo.store_frame_embeddings(id, &rows, MODEL)
            .await
            .expect("frames");
    }
    let db_bytes: u64 = std::fs::read_dir(dir.path())
        .expect("dir")
        .filter_map(|e| e.ok()?.metadata().ok())
        .map(|m| m.len())
        .sum();
    println!(
        "library: {PHOTOS} photos + {videos} videos x {frames} frames, {:.2} GB on disk, \
         built in {:.0} s",
        db_bytes as f64 / 1e9,
        t.elapsed().as_secs_f64()
    );

    let query = rng.unit();
    let (time, heap) = measure(5, || async {
        let hits = repo
            .search_similar(&query, MODEL, 20, None, &Default::default())
            .await
            .expect("search");
        assert_eq!(hits.len(), 20);
    })
    .await;
    println!(
        "search limit 20:            median {:>8.1} ms, peak heap {:>8.1} MiB",
        time.as_secs_f64() * 1e3,
        heap as f64 / (1 << 20) as f64
    );

    let (time, heap) = measure(5, || async {
        let hits = repo
            .search_similar(&query, MODEL, 20, Some(&photo_ids), &Default::default())
            .await
            .expect("search");
        assert_eq!(hits.len(), 20);
    })
    .await;
    println!(
        "search limit 20, photos:    median {:>8.1} ms, peak heap {:>8.1} MiB",
        time.as_secs_f64() * 1e3,
        heap as f64 / (1 << 20) as f64
    );

    let (time, heap) = measure(5, || async {
        repo.fetch_stats(MODEL).await.expect("stats");
    })
    .await;
    println!(
        "fetch_stats:                median {:>8.1} ms, peak heap {:>8.1} MiB",
        time.as_secs_f64() * 1e3,
        heap as f64 / (1 << 20) as f64
    );
}
