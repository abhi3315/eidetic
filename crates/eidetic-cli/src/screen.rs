//! `eidetic screen` (docs/screen.md): every photo and video not yet screened
//! by the model's digest goes to the local Ollama server, a few at a time,
//! and each verdict is stored as soon as it comes back, so a stopped run
//! resumes where it left off. `--flagged`, `--clear` and `--recheck` are
//! the owner's word on those verdicts and touch only the database.

use anyhow::{Context, Result};
use eidetic_core::AssetId;
use eidetic_core::screen::Verdict;
use eidetic_db::{AssetsRepo, ScreenItem};
use eidetic_ingest::Error as IngestError;
use eidetic_ingest::screen::{Endpoint, Ollama, Picture};
use eidetic_ingest::thumbnail::{ThumbSize, thumbnail_path};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Failed requests in a row (timeouts, error statuses, unreadable answers)
/// that stop a run: a server that cannot answer costs this many, not the
/// whole backlog.
const STOP_AFTER: usize = 3;

/// What `eidetic screen` was asked to do.
pub struct Options {
    pub model: String,
    pub endpoint: Endpoint,
    pub jobs: usize,
    pub timeout: Duration,
}

/// How one asset went.
enum Outcome {
    Screened(Verdict),
    /// The video gave no frame to show.
    Unreadable,
    Failed(IngestError),
}

/// Whether an error ends the run at once: nothing more can succeed.
fn fatal(e: &IngestError) -> bool {
    matches!(
        e,
        IngestError::OllamaUnreachable { .. }
            | IngestError::OllamaModelMissing { .. }
            | IngestError::ScreenRedirect { .. }
    )
}

/// Whether an error counts toward [`STOP_AFTER`]: the server's own failures.
fn counts_toward_stop(e: &IngestError) -> bool {
    matches!(
        e,
        IngestError::ScreenTimeout { .. }
            | IngestError::ScreenStatus { .. }
            | IngestError::ScreenReply(_)
    )
}

#[derive(Default)]
struct Counts {
    screened: usize,
    private: usize,
    deferred: usize,
    no_thumbnail: usize,
    need_ffmpeg: usize,
    unreadable: usize,
    failed: usize,
}

/// Run the screen over the library behind `repo`; `library_dir` holds the
/// thumbnails.
pub async fn run(repo: AssetsRepo, library_dir: PathBuf, opts: Options) -> Result<()> {
    let (endpoint, model) = (opts.endpoint, opts.model.clone());
    let client = tokio::task::spawn_blocking(move || Ollama::connect(endpoint, &model))
        .await
        .context("screen thread panicked")??;
    let client = Arc::new(client);
    let digest = client.digest().to_string();
    let screens = repo.screens();
    let already = screens.count_screened(&digest).await?;
    let cleared = screens.count_cleared().await?;
    let backlog = screens.backlog(&digest).await?;
    let backlog =
        crate::readable_originals(&repo, backlog, |i| (i.id, &mut i.storage_path)).await?;

    let mut counts = Counts::default();
    let videos_ok =
        eidetic_ingest::video::ffmpeg().is_some() && eidetic_ingest::video::ffprobe().is_some();
    let mut work = Vec::with_capacity(backlog.len());
    for item in backlog {
        if item.is_video() {
            if videos_ok {
                work.push(item);
            } else {
                counts.need_ffmpeg += 1;
            }
        } else if has_thumbnail(&item, &library_dir) {
            work.push(item);
        } else {
            counts.no_thumbnail += 1;
        }
    }

    let total = work.len();
    if total > 0 {
        println!(
            "Screening {total} asset(s) with {} at {} (one request at most {} s)…",
            client.model(),
            client.endpoint(),
            opts.timeout.as_secs()
        );
    }
    let mut queue = work.into_iter().enumerate();
    let mut running = tokio::task::JoinSet::new();
    let mut in_a_row = 0usize;
    let mut stop: Option<String> = None;
    loop {
        while stop.is_none() && running.len() < opts.jobs {
            let Some((i, item)) = queue.next() else { break };
            let client = Arc::clone(&client);
            let lib = library_dir.clone();
            let timeout = opts.timeout;
            running.spawn_blocking(move || {
                let outcome = screen_one(&client, &item, &lib, timeout);
                (i, item, outcome)
            });
        }
        let Some(joined) = running.join_next().await else {
            break;
        };
        let (i, item, outcome) = joined.context("screen thread panicked")?;
        let at = format!("[{}/{total}] {}", i + 1, item.storage_path.display());
        match outcome {
            Outcome::Screened(v) => {
                in_a_row = 0;
                match screens.store(item.id, &v, client.model(), &digest).await {
                    Ok(()) => {
                        counts.screened += 1;
                        counts.private += usize::from(v.screen.is_private());
                        counts.deferred +=
                            usize::from(!v.screen.is_private() && v.screen.is_deferred());
                        println!("{at}: {}", describe(&v));
                    }
                    Err(e) => {
                        // Kept going: the asset stays in the backlog for the
                        // next run.
                        counts.failed += 1;
                        eprintln!("  {at}: could not store its verdict: {e}");
                    }
                }
            }
            Outcome::Unreadable => {
                counts.unreadable += 1;
                eprintln!("  {at}: no frame could be decoded");
            }
            Outcome::Failed(e) => {
                counts.failed += 1;
                eprintln!("  {at}: {e}");
                if stop.is_some() {
                    continue;
                }
                if fatal(&e) {
                    stop = Some(e.to_string());
                } else if counts_toward_stop(&e) {
                    in_a_row += 1;
                    if in_a_row >= STOP_AFTER {
                        stop = Some(format!(
                            "Ollama failed {STOP_AFTER} requests in a row (last: {e})"
                        ));
                    }
                }
            }
        }
    }

    let short: String = digest.chars().take(12).collect();
    println!(
        "Screen: {} screened ({} private, {} junk or ≤{}), {already} already screened by {} \
         ({short}…), {cleared} cleared by you, {} no thumbnail (run `eidetic thumbnail`), {} need ffmpeg/ffprobe, {} \
         unreadable, {} failed",
        counts.screened,
        counts.private,
        counts.deferred,
        eidetic_core::screen::DEFER_SCORE_AT_MOST,
        client.model(),
        counts.no_thumbnail,
        counts.need_ffmpeg,
        counts.unreadable,
        counts.failed,
    );
    if let Some(why) = stop {
        anyhow::bail!(
            "{why}; the {} screened so far are kept; re-run `eidetic screen` to resume",
            counts.screened
        );
    }
    if counts.failed > 0 {
        std::process::exit(1);
    }
    Ok(())
}

/// `eidetic screen --clear` (`cleared`) or `--recheck`: the owner's word on
/// the verdicts of the assets `refs` name. Every ref is resolved and every
/// asset must have a verdict before anything is written; otherwise each bad
/// ref is named and nothing changes.
pub async fn set_cleared(repo: &AssetsRepo, refs: &[String], cleared: bool) -> Result<()> {
    let mut ids = Vec::with_capacity(refs.len());
    let mut bad = Vec::new();
    for r in refs {
        match repo.resolve_asset(r).await {
            Ok(Some(id)) => ids.push((r, id)),
            Ok(None) => bad.push(format!("no asset matches {r:?}")),
            Err(e) => bad.push(e.to_string()),
        }
    }
    if !bad.is_empty() {
        anyhow::bail!("{}; nothing was changed", bad.join("; "));
    }
    let only: Vec<AssetId> = ids.iter().map(|(_, id)| *id).collect();
    let unscreened = repo.screens().set_cleared(&only, cleared).await?;
    if !unscreened.is_empty() {
        let what = if cleared { "clear" } else { "recheck" };
        let named: Vec<String> = ids
            .iter()
            .filter(|(_, id)| unscreened.contains(id))
            .map(|(r, _)| format!("{r:?} has never been screened; nothing to {what}"))
            .collect();
        anyhow::bail!("{}; nothing was changed", named.join("; "));
    }
    let names = repo.fetch_original_filenames(&only).await?;
    let mut shown = std::collections::HashSet::new();
    for id in only.iter().filter(|id| shown.insert(**id)) {
        let name = names.get(id).map(String::as_str).unwrap_or("");
        let word = if cleared { "cleared" } else { "recheck" };
        println!("{word}  {id}  {name}");
    }
    if cleared {
        println!(
            "Plans, swaps, the slot picker, search and preview sheets treat them as unscreened; \
             `eidetic screen` leaves them alone (undo with `eidetic screen --recheck`)."
        );
    } else {
        println!(
            "The screen's earlier mark applies again; the next `eidetic screen` screens them \
             again."
        );
    }
    Ok(())
}

/// `eidetic screen --flagged`: the marked verdicts and the cleared ones, on
/// this machine's terminal only.
pub async fn flagged(repo: &AssetsRepo) -> Result<()> {
    let marks = repo.screens().marks().await?;
    if marks.is_empty() {
        println!("Nothing is marked.");
        return Ok(());
    }
    for m in &marks {
        let group = if m.cleared {
            "cleared"
        } else if m.verdict.screen.is_private() {
            "private"
        } else {
            "deferred"
        };
        println!(
            "{group:<8}  {}  {}  {}",
            m.id,
            m.original_filename,
            describe(&m.verdict)
        );
    }
    let cleared = marks.iter().filter(|m| m.cleared).count();
    println!(
        "{} marked by the screen, {cleared} cleared by you; clear a wrong mark with \
         `eidetic screen --clear <id>`",
        marks.len() - cleared
    );
    Ok(())
}

fn has_thumbnail(item: &ScreenItem, library_dir: &Path) -> bool {
    item.thumbnails_generated && medium(item, library_dir).is_file()
}

fn medium(item: &ScreenItem, library_dir: &Path) -> PathBuf {
    thumbnail_path(library_dir, &item.hash, ThumbSize::Medium)
}

/// Build `item`'s picture and screen it. Runs on a blocking thread: frame
/// decoding and the request both block.
fn screen_one(
    client: &Ollama,
    item: &ScreenItem,
    library_dir: &Path,
    timeout: Duration,
) -> Outcome {
    let picture = if item.is_video() {
        match eidetic_ingest::screen::video_picture(&item.storage_path, item.duration_secs) {
            Ok(Some(p)) => p,
            Ok(None) => return Outcome::Unreadable,
            Err(e) => return Outcome::Failed(e),
        }
    } else {
        match eidetic_ingest::screen::photo_picture(&medium(item, library_dir)) {
            Ok(p) => p,
            Err(e) => return Outcome::Failed(e),
        }
    };
    if let Picture::Video { frames, .. } = &picture
        && *frames < eidetic_ingest::screen::GRID_FRAMES
    {
        tracing::debug!(
            "{}: {frames} of {} frames decoded",
            item.storage_path.display(),
            eidetic_ingest::screen::GRID_FRAMES
        );
    }
    match client.screen(&picture, timeout) {
        Ok(v) => Outcome::Screened(v),
        Err(e) => Outcome::Failed(e),
    }
}

/// A verdict as this machine's own terminal shows it: score, every flag by
/// name, and the reason.
fn describe(v: &Verdict) -> String {
    let flags: Vec<&str> = v.screen.flags.iter().map(|f| f.slug()).collect();
    let flags = if flags.is_empty() {
        String::new()
    } else {
        format!(" [{}]", flags.join(", "))
    };
    format!("{}/10{flags}: {}", v.screen.score, v.reason)
}
