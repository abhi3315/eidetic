//! Library roots (ADR-0016): registering a directory whose files are
//! referenced in place, and rescanning it. Nothing here writes inside a
//! root; derived files go to the library directory as for copies.

use crate::import::{RefOutcome, import_referenced};
use crate::{Error, Result};
use eidetic_core::geocoder::Geocoder;
use eidetic_core::roots::Availability;
use eidetic_core::{AssetId, Config};
use eidetic_db::{AssetsRepo, ExcludeChange, FinishRescan, Root, RootChange, RootsRepo};
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

/// `path` made canonical as far as it exists: the canonical form of its
/// longest existing ancestor with the rest appended, so a library directory
/// not created yet is still compared where it will be.
fn canonical_prefix(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut tail = Vec::new();
    let mut at = absolute.as_path();
    loop {
        if let Ok(c) = std::fs::canonicalize(at) {
            let mut out = c;
            out.extend(tail.iter().rev());
            return out;
        }
        match (at.parent(), at.file_name()) {
            (Some(parent), Some(name)) => {
                tail.push(name.to_owned());
                at = parent;
            }
            _ => return absolute,
        }
    }
}

/// Register `dir` as a library root, or change the excludes of the root it
/// already is. Refused, naming both paths, when `dir` is inside the library
/// directory, contains the library, cache or models directory or the
/// database, or nests with another root either way; and when its path is
/// not valid UTF-8.
pub async fn register_root(
    dir: &Path,
    change: ExcludeChange,
    config: &Config,
    roots: &RootsRepo,
) -> Result<(Root, RootChange)> {
    if !dir.is_dir() {
        return Err(Error::NotADirectory(dir.to_path_buf()));
    }
    let root = std::fs::canonicalize(dir).map_err(|source| Error::Io {
        path: dir.to_path_buf(),
        source,
    })?;
    // Roots are stored as UTF-8 text, as locations are.
    if root.to_str().is_none() {
        return Err(Error::NonUtf8Path(root));
    }
    let refuse = |other: PathBuf, why| Error::RootRefused {
        root: root.clone(),
        other,
        why,
    };
    let library = canonical_prefix(&config.paths.library_dir);
    if root.starts_with(&library) {
        return Err(refuse(library, "it is inside the library directory"));
    }
    for (own, why) in [
        (
            &config.paths.library_dir,
            "it contains the library directory",
        ),
        (&config.paths.cache_dir, "it contains the cache directory"),
        (
            &config.paths.models_cache,
            "it contains the models directory",
        ),
        (&config.database_path, "it contains the database"),
    ] {
        let own = canonical_prefix(own);
        if own.starts_with(&root) {
            return Err(refuse(own, why));
        }
    }
    for existing in roots.list_roots().await? {
        if existing.path == root {
            continue;
        }
        if root.starts_with(&existing.path) {
            return Err(refuse(existing.path, "it is inside the library root"));
        }
        if existing.path.starts_with(&root) {
            return Err(refuse(existing.path, "it contains the library root"));
        }
    }
    Ok(roots.upsert_root(&root, change).await?)
}

/// What one rescan of a root did, file by file.
#[derive(Debug, Default)]
pub struct RescanSummary {
    /// Known paths whose size and mtime matched: not hashed.
    pub trusted: u32,
    /// Known paths that changed size or mtime but still hold their bytes.
    pub rehashed: u32,
    /// New files, now new assets.
    pub imported: u32,
    /// New paths whose bytes were already in the library (moves excluded).
    pub linked: u32,
    /// Vanished paths whose asset turned up at a new path.
    pub moved: u32,
    /// Known paths whose bytes changed: the new bytes are another asset.
    pub edited: u32,
    /// Vanished paths whose asset is still elsewhere in the root.
    pub gone: u32,
    /// Paths dropped because an exclude now matches them.
    pub dropped: u32,
    /// Paths newly marked missing.
    pub missing: u32,
    /// The root's referenced assets with no present location now.
    pub offline: u32,
    /// Files that are not photos or videos.
    pub skipped: u32,
    /// Files that could not be read, with why (relative paths).
    pub failed: Vec<(String, Error)>,
    /// Set when the root could not be scanned at all; nothing changed.
    pub unavailable: Option<Availability>,
}

/// `path` relative to `root`, '/'-separated; None when a component is not
/// valid UTF-8.
fn rel_of(root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?;
    let parts: Option<Vec<&str>> = rel.components().map(|c| c.as_os_str().to_str()).collect();
    Some(parts?.join("/"))
}

/// Bring `root`'s locations up to date with its directory (ADR-0016): a
/// known path with its recorded size and mtime is trusted without hashing;
/// a changed one is hashed again (same bytes: re-hashed; new bytes: edited,
/// the path moves to the new bytes' asset); a new path is imported in place
/// or linked to the asset that has its bytes; what was not seen is settled
/// by [`RootsRepo::finish_rescan`]. Symbolic links and special files are
/// never followed or recorded, and excluded paths are not read. Each file
/// is committed as it is handled. A root whose directory is missing or
/// empty is reported unavailable and nothing changes.
pub async fn rescan_root(
    root: &Root,
    repo: &AssetsRepo,
    config: &eidetic_core::Paths,
    geocoder: Option<&Geocoder>,
) -> Result<RescanSummary> {
    let roots = repo.roots();
    let snapshot = roots.snapshot().await?;
    let mut summary = RescanSummary::default();
    let availability = snapshot
        .get(root.id)
        .map_or(Availability::Missing, |s| s.availability);
    if !availability.is_available() {
        summary.unavailable = Some(availability);
        return Ok(summary);
    }
    let known = roots.locations_in(root.id).await?;
    let mut pass = FinishRescan::default();

    let walk = WalkDir::new(&root.path)
        .follow_links(false)
        .min_depth(1)
        .into_iter()
        .filter_entry(|e| {
            rel_of(&root.path, e.path()).is_none_or(|rel| !root.excludes.matches(&rel))
        });
    for entry in walk {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                let path = e.path().unwrap_or(&root.path).to_path_buf();
                let rel = rel_of(&root.path, &path).unwrap_or_default();
                let source = e
                    .into_io_error()
                    .unwrap_or_else(|| std::io::Error::other("directory walk error"));
                pass.unreadable.push(rel.clone());
                summary.failed.push((rel, Error::Io { path, source }));
                continue;
            }
        };
        if !entry.file_type().is_file() {
            continue;
        }
        let Some(rel) = rel_of(&root.path, entry.path()) else {
            summary.failed.push((
                entry.path().to_string_lossy().into_owned(),
                Error::NonUtf8Path(entry.path().to_path_buf()),
            ));
            continue;
        };
        let stamp = match entry.metadata() {
            Ok(md) => eidetic_core::roots::stamp(&md),
            Err(e) => {
                let source = e
                    .into_io_error()
                    .unwrap_or_else(|| std::io::Error::other("cannot stat"));
                pass.failed.insert(rel.clone());
                summary.failed.push((
                    rel,
                    Error::Io {
                        path: entry.path().to_path_buf(),
                        source,
                    },
                ));
                continue;
            }
        };
        let previous = known.get(&rel);
        if let Some(k) = previous
            && (k.size, k.mtime_ns) == stamp
        {
            summary.trusted += 1;
            pass.handled.insert(rel);
            continue;
        }
        match import_referenced(entry.path(), root, &rel, repo, config, geocoder).await {
            Ok(RefOutcome::Skipped) => summary.skipped += 1,
            Ok(outcome) => {
                let id: AssetId = match outcome {
                    RefOutcome::Imported(id) | RefOutcome::Linked(id) => id,
                    RefOutcome::Skipped => unreachable!("handled above"),
                };
                match previous {
                    Some(k) if k.asset == id => summary.rehashed += 1,
                    Some(k) => {
                        summary.edited += 1;
                        pass.touched.insert(k.asset);
                    }
                    None => match outcome {
                        RefOutcome::Imported(_) => summary.imported += 1,
                        _ => {
                            summary.linked += 1;
                            *pass.linked.entry(id).or_default() += 1;
                        }
                    },
                }
                pass.handled.insert(rel);
            }
            Err(e) => {
                pass.failed.insert(rel.clone());
                summary.failed.push((rel, e));
            }
        }
    }

    let counts = roots.finish_rescan(root, pass, &snapshot).await?;
    summary.moved = counts.moved;
    summary.linked = summary.linked.saturating_sub(counts.moved);
    summary.gone = counts.gone;
    summary.dropped = counts.dropped;
    summary.missing = counts.missing;
    summary.offline = counts.offline;
    Ok(summary)
}
