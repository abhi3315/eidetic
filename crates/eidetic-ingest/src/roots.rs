//! Library roots (ADR-0016): registering a directory whose files are
//! referenced in place, and rescanning it. Nothing here writes inside a
//! root; derived files go to the library directory as for copies.

use crate::import::{
    Identified, RefOutcome, identify_in_place, import_referenced, unchanged_since,
};
use crate::store::{cas_files, own_copy};
use crate::{Error, Result};
use eidetic_core::geocoder::Geocoder;
use eidetic_core::roots::Availability;
use eidetic_core::{AssetId, Config, Sha256};
use eidetic_db::roots::join_rel;
use eidetic_db::{
    AssetsRepo, ExcludeChange, FinishRescan, LinkedAsset, NewLocation, Root, RootChange, RootState,
    RootsRepo, Snapshot,
};
use std::ops::ControlFlow;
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

/// One entry of a root as [`walk`] sees it.
enum Walked {
    /// A regular file, with its size and mtime.
    File {
        abs: PathBuf,
        rel: String,
        stamp: (u64, i64),
    },
    /// A directory that could not be read: what is under it was not seen.
    Unreadable { rel: String, err: Error },
    /// A file that could not be stat'ed.
    StatFailed { rel: String, err: Error },
    /// A file whose path is not valid UTF-8.
    NonUtf8 { path: PathBuf },
}

/// The files of `root` under `start` (the root itself or a directory in
/// it): symbolic links are never followed and only regular files are
/// listed; a path the root's excludes match (relative to the root) is not
/// entered.
fn walk<'a>(root: &'a Root, start: &Path) -> impl Iterator<Item = Walked> + 'a {
    WalkDir::new(start)
        .follow_links(false)
        .min_depth(1)
        .into_iter()
        .filter_entry(|e| {
            rel_of(&root.path, e.path()).is_none_or(|rel| !root.excludes.matches(&rel))
        })
        .filter_map(|entry| {
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    let path = e.path().unwrap_or(&root.path).to_path_buf();
                    let rel = rel_of(&root.path, &path).unwrap_or_default();
                    let source = e
                        .into_io_error()
                        .unwrap_or_else(|| std::io::Error::other("directory walk error"));
                    let err = Error::Io { path, source };
                    return Some(Walked::Unreadable { rel, err });
                }
            };
            if !entry.file_type().is_file() {
                return None;
            }
            let Some(rel) = rel_of(&root.path, entry.path()) else {
                return Some(Walked::NonUtf8 {
                    path: entry.path().to_path_buf(),
                });
            };
            Some(match entry.metadata() {
                Ok(md) => Walked::File {
                    abs: entry.path().to_path_buf(),
                    rel,
                    stamp: eidetic_core::roots::stamp(&md),
                },
                Err(e) => {
                    let source = e
                        .into_io_error()
                        .unwrap_or_else(|| std::io::Error::other("cannot stat"));
                    let err = Error::Io {
                        path: entry.path().to_path_buf(),
                        source,
                    };
                    Walked::StatFailed { rel, err }
                }
            })
        })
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

    for walked in walk(root, &root.path) {
        let (abs, rel, stamp) = match walked {
            Walked::File { abs, rel, stamp } => (abs, rel, stamp),
            Walked::Unreadable { rel, err } => {
                pass.unreadable.push(rel.clone());
                summary.failed.push((rel, err));
                continue;
            }
            Walked::StatFailed { rel, err } => {
                pass.failed.insert(rel.clone());
                summary.failed.push((rel, err));
                continue;
            }
            Walked::NonUtf8 { path } => {
                summary.failed.push((
                    path.to_string_lossy().into_owned(),
                    Error::NonUtf8Path(path),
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
        match import_referenced(&abs, root, &rel, repo, config, geocoder).await {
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

/// How [`relink_target`] found the root of a directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootHow {
    /// The directory is now a registered root.
    New,
    /// The directory is a registered root.
    Existing,
    /// The directory is inside a registered root.
    Inside,
}

/// Where a relink works: a root, the part of it under `under`, and the
/// roots as probed when it began.
#[derive(Debug, Clone)]
pub struct RelinkTarget {
    pub root: Root,
    pub how: RootHow,
    /// The directory relative to the root, '/'-separated; "" for the root
    /// itself.
    pub under: String,
    snapshot: Snapshot,
}

impl RelinkTarget {
    /// The directory relinked.
    pub fn dir(&self) -> PathBuf {
        if self.under.is_empty() {
            self.root.path.clone()
        } else {
            join_rel(&self.root.path, &self.under)
        }
    }

    fn state(&self) -> &RootState {
        self.snapshot
            .get(self.root.id)
            .expect("relink_target probed the target's root")
    }
}

/// The root `eidetic relink <dir>` works in: the registered root `dir` is
/// or is inside, else `dir` registered as a new root by [`register_root`]
/// (so the overlap rules are `import --in-place`'s). Refused when `dir` is
/// not a directory, when the root's excludes leave it out, and when the
/// root is unavailable.
pub async fn relink_target(dir: &Path, config: &Config, roots: &RootsRepo) -> Result<RelinkTarget> {
    if !dir.is_dir() {
        return Err(Error::NotADirectory(dir.to_path_buf()));
    }
    let canonical = std::fs::canonicalize(dir).map_err(|source| Error::Io {
        path: dir.to_path_buf(),
        source,
    })?;
    let existing = roots.list_roots().await?;
    let (root, how, under) = match existing.iter().find(|r| canonical.starts_with(&r.path)) {
        Some(r) => {
            let under =
                rel_of(&r.path, &canonical).ok_or_else(|| Error::NonUtf8Path(canonical.clone()))?;
            let how = if under.is_empty() {
                RootHow::Existing
            } else {
                RootHow::Inside
            };
            (r.clone(), how, under)
        }
        None => {
            let (root, change) = register_root(dir, ExcludeChange::Keep, config, roots).await?;
            let how = if change == RootChange::New {
                RootHow::New
            } else {
                RootHow::Existing
            };
            (root, how, String::new())
        }
    };
    if !under.is_empty() && root.excludes.matches(&under) {
        return Err(Error::Excluded {
            dir: canonical,
            root: root.path,
        });
    }
    let snapshot = roots.snapshot().await?;
    let availability = snapshot
        .get(root.id)
        .map_or(Availability::Missing, |s| s.availability);
    if !availability.is_available() {
        return Err(Error::RootUnavailable {
            root: root.path,
            why: availability.describe(),
        });
    }
    Ok(RelinkTarget {
        root,
        how,
        under,
        snapshot,
    })
}

/// What one relink of a directory did, file by file.
#[derive(Debug, Default)]
pub struct RelinkSummary {
    /// Files now a location of the asset that has their bytes.
    pub linked: u32,
    /// Files that already were (an unchanged one is not hashed again).
    pub already: u32,
    /// Photos and videos whose bytes are not in the library (relative
    /// paths); nothing was imported.
    pub no_match: Vec<String>,
    /// Files that are not photos or videos, and the `changed` paths.
    pub skipped: u32,
    /// Known paths whose bytes are no longer their asset's: left for
    /// `eidetic rescan`, which follows edits.
    pub changed: Vec<String>,
    /// Files that could not be read, with why (relative paths).
    pub failed: Vec<(String, Error)>,
}

fn location(root: &Root, rel: &str, stamp: (u64, i64)) -> NewLocation {
    NewLocation {
        root: root.id,
        rel: rel.to_string(),
        size: stamp.0,
        mtime_ns: stamp.1,
    }
}

/// Link the files under `target` to the assets already in the library
/// that hold their bytes (ADR-0016 §8), walked with rescan's rules. A known
/// path with its recorded size and mtime is not hashed again; any other
/// file is hashed in place and, when an asset has its bytes, recorded as
/// one of that asset's locations. Nothing is imported, no asset changes
/// mode and nothing under the directory is written; each file is committed
/// as it is handled, so a stopped run resumes where it was and a second run
/// changes nothing. What was not seen is left alone: the walk may cover
/// only part of the root.
pub async fn relink(target: &RelinkTarget, repo: &AssetsRepo) -> Result<RelinkSummary> {
    let roots = repo.roots();
    let root = &target.root;
    let known = roots.locations_in(root.id).await?;
    let mut s = RelinkSummary::default();
    for walked in walk(root, &target.dir()) {
        let (abs, rel, stamp) = match walked {
            Walked::File { abs, rel, stamp } => (abs, rel, stamp),
            Walked::Unreadable { rel, err } | Walked::StatFailed { rel, err } => {
                s.failed.push((rel, err));
                continue;
            }
            Walked::NonUtf8 { path } => {
                s.failed.push((
                    path.to_string_lossy().into_owned(),
                    Error::NonUtf8Path(path),
                ));
                continue;
            }
        };
        let previous = known.get(&rel);
        if let Some(k) = previous
            && (k.size, k.mtime_ns) == stamp
        {
            // Seen again: a path marked missing is back.
            if k.missing {
                roots
                    .add_location(k.asset, &location(root, &rel, stamp))
                    .await?;
            }
            s.already += 1;
            continue;
        }
        match identify_in_place(&abs, repo).await {
            Ok(Identified::Skipped) => s.skipped += 1,
            Ok(Identified::Known { id, stamp }) => match previous {
                Some(k) if k.asset != id => {
                    s.skipped += 1;
                    s.changed.push(rel);
                }
                Some(_) => {
                    roots.add_location(id, &location(root, &rel, stamp)).await?;
                    s.already += 1;
                }
                None => {
                    roots.add_location(id, &location(root, &rel, stamp)).await?;
                    s.linked += 1;
                }
            },
            Ok(Identified::Unknown) if previous.is_some() => {
                s.skipped += 1;
                s.changed.push(rel);
            }
            Ok(Identified::Unknown) => s.no_match.push(rel),
            Err(e) => s.failed.push((rel, e)),
        }
    }
    Ok(s)
}

/// What [`drop_copies`] did with one asset.
#[derive(Debug)]
pub enum DropStep {
    /// The asset reads `reference` now, re-hashed just before, and its
    /// copies in the library were deleted, freeing `freed` bytes.
    Dropped {
        asset: AssetId,
        reference: PathBuf,
        freed: u64,
    },
    /// A dry run: `reference` still has the size and mtime it was linked
    /// at, so `copies` (`bytes` in all) would go once it is re-hashed.
    WouldDrop {
        asset: AssetId,
        reference: PathBuf,
        copies: Vec<PathBuf>,
        bytes: u64,
    },
    /// No location under the directory was confirmed to hold the asset's
    /// bytes, so `copies` stay. `got` is what `reference` holds now (that
    /// location was dropped).
    Kept {
        asset: AssetId,
        reference: PathBuf,
        copies: Vec<PathBuf>,
        got: Sha256,
    },
    /// A dry run: no location has the size and mtime it was linked at
    /// (`reference` is the first), so a real run re-hashes them and may
    /// keep `copies`.
    WouldKeep {
        asset: AssetId,
        reference: PathBuf,
        copies: Vec<PathBuf>,
    },
    /// A location could not be checked (the copy stays), or a copy could
    /// not be deleted after the switch (the asset is whole in reference
    /// mode; a re-run deletes it).
    Failed { asset: AssetId, error: Error },
    /// The asset's stored copy is outside the library directory: it and
    /// the asset are left as they are.
    Outside { asset: AssetId, copy: PathBuf },
}

/// What [`drop_copies`] did in all.
#[derive(Debug, Default)]
pub struct DropSummary {
    /// Assets switched to reference mode with their copies deleted (in a
    /// dry run: that would be).
    pub dropped: u32,
    /// Bytes deleted (in a dry run: that would be).
    pub freed: u64,
    /// Assets whose copies stay (in a dry run: that might, by size and
    /// mtime).
    pub kept: u32,
    pub failed: u32,
    pub outside: u32,
    /// Stopped between two assets by the step callback.
    pub interrupted: bool,
}

/// What re-hashing an asset's locations found.
#[derive(Default)]
struct Checked {
    /// The first location holding the asset's bytes: its relative path,
    /// path, and size and mtime.
    verified: Option<(String, PathBuf, (u64, i64))>,
    /// Locations before it holding other bytes, with what they hold.
    mismatched: Vec<(String, PathBuf, Sha256)>,
    /// The first location that could not be checked.
    failed: Option<Error>,
}

/// Re-hash each of `locations` (relative path, path, the canonical path it
/// must have) until one holds `hash` with the same size and mtime before
/// and after the read. A path that is not a regular file reached without a
/// symbolic link is not read. Blocking.
fn check_locations(locations: Vec<(String, PathBuf, PathBuf)>, hash: &Sha256) -> Checked {
    let mut out = Checked::default();
    for (rel, path, canonical) in locations {
        if !eidetic_db::roots::file_matches(&path, &canonical, None) {
            out.failed.get_or_insert(Error::NotRegularFile(path));
            continue;
        }
        let read = std::fs::symlink_metadata(&path)
            .map_err(|source| Error::Io {
                path: path.clone(),
                source,
            })
            .and_then(|md| {
                let before = eidetic_core::roots::stamp(&md);
                let got = crate::hash_file(&path)?;
                unchanged_since(&path, before)?;
                Ok((got, before))
            });
        match read {
            Ok((got, stamp)) if got == *hash => {
                out.verified = Some((rel, path, stamp));
                break;
            }
            Ok((got, _)) => out.mismatched.push((rel, path, got)),
            Err(e) => {
                out.failed.get_or_insert(e);
            }
        }
    }
    out
}

/// Switch each copy asset linked under `target` to reference mode and
/// delete its copy in the library (ADR-0016 §8). For each asset in turn:
/// its locations under the directory are re-hashed until one holds its
/// bytes; the switch to that location is committed; only then are its
/// copies deleted. A location holding other bytes is dropped as it is
/// found (as `verify` drops a CHANGED one), and with no location confirmed
/// the copy stays and is reported. So an interrupted run leaves each asset
/// either a whole copy or a reference with a confirmed location; a copy
/// such an interruption left beside a referenced asset is deleted by the
/// next run, after the same re-hash. A copy outside `library_dir` is never
/// deleted, and a copy already gone is no obstacle. With `dry_run` nothing
/// is hashed, switched or deleted: each asset is reported by whether a
/// location still has the size and mtime it was linked at. `on_step` sees
/// each asset handled and can stop the run before the next one.
pub async fn drop_copies(
    target: &RelinkTarget,
    repo: &AssetsRepo,
    library_dir: &Path,
    dry_run: bool,
    mut on_step: impl FnMut(&DropStep) -> ControlFlow<()>,
) -> Result<DropSummary> {
    let roots = repo.roots();
    let mut summary = DropSummary::default();
    for asset in roots.linked_under(target.root.id, &target.under).await? {
        let Some(step) = drop_one(target, &roots, &asset, library_dir, dry_run).await? else {
            continue;
        };
        match &step {
            DropStep::Dropped { freed, .. } => {
                summary.dropped += 1;
                summary.freed += freed;
            }
            DropStep::WouldDrop { bytes, .. } => {
                summary.dropped += 1;
                summary.freed += bytes;
            }
            DropStep::Kept { .. } | DropStep::WouldKeep { .. } => summary.kept += 1,
            DropStep::Failed { .. } => summary.failed += 1,
            DropStep::Outside { .. } => summary.outside += 1,
        }
        if on_step(&step).is_break() {
            summary.interrupted = true;
            break;
        }
    }
    Ok(summary)
}

/// [`drop_copies`] for one asset; None when there is nothing to do (a
/// referenced asset with no copy left).
async fn drop_one(
    target: &RelinkTarget,
    roots: &RootsRepo,
    asset: &LinkedAsset,
    library_dir: &Path,
    dry_run: bool,
) -> Result<Option<DropStep>> {
    let mut copies: Vec<PathBuf> = cas_files(library_dir, &asset.hash)
        .into_iter()
        .filter(|p| own_copy(p, library_dir) == Some(true))
        .collect();
    if asset.referenced {
        if copies.is_empty() {
            return Ok(None);
        }
    } else {
        match own_copy(&asset.storage_path, library_dir) {
            Some(false) => {
                return Ok(Some(DropStep::Outside {
                    asset: asset.id,
                    copy: asset.storage_path.clone(),
                }));
            }
            Some(true) if !copies.contains(&asset.storage_path) => {
                copies.push(asset.storage_path.clone());
            }
            // Already listed among the shard's files; or gone, when the
            // switch only repairs the asset and frees nothing.
            _ => {}
        }
    }

    let state = target.state();
    let root = &target.root;
    if dry_run {
        let locations: Vec<_> = asset
            .locations
            .iter()
            .map(|(rel, size, mtime)| {
                let path = join_rel(&root.path, rel);
                (path, state.canonical_file(rel), (*size, *mtime))
            })
            .collect();
        let first = locations[0].0.clone();
        let listed = copies.clone();
        let (found, bytes) = tokio::task::spawn_blocking(move || {
            let found = locations
                .into_iter()
                .find(|(p, c, stamp)| eidetic_db::roots::file_matches(p, c, Some(*stamp)))
                .map(|(p, ..)| p);
            let bytes: u64 = listed
                .iter()
                .filter_map(|p| std::fs::symlink_metadata(p).ok())
                .map(|md| md.len())
                .sum();
            (found, bytes)
        })
        .await
        .map_err(join_error)?;
        return Ok(Some(match found {
            Some(reference) => DropStep::WouldDrop {
                asset: asset.id,
                reference,
                copies,
                bytes,
            },
            None => DropStep::WouldKeep {
                asset: asset.id,
                reference: first,
                copies,
            },
        }));
    }

    let locations: Vec<_> = asset
        .locations
        .iter()
        .map(|(rel, ..)| {
            (
                rel.clone(),
                join_rel(&root.path, rel),
                state.canonical_file(rel),
            )
        })
        .collect();
    let hash = asset.hash.clone();
    let checked = tokio::task::spawn_blocking(move || check_locations(locations, &hash))
        .await
        .map_err(join_error)?;
    for (rel, ..) in &checked.mismatched {
        roots
            .settle_location(root.id, rel, eidetic_db::Fate::Changed, &target.snapshot)
            .await?;
    }
    let Some((rel, reference, stamp)) = checked.verified else {
        return Ok(
            match (checked.mismatched.into_iter().next(), checked.failed) {
                (Some((_, reference, got)), _) => Some(DropStep::Kept {
                    asset: asset.id,
                    reference,
                    copies,
                    got,
                }),
                (None, Some(error)) => Some(DropStep::Failed {
                    asset: asset.id,
                    error,
                }),
                (None, None) => None,
            },
        );
    };
    if !asset.referenced {
        // False only when the asset is in reference mode already (another
        // run switched it); its copies go all the same.
        roots
            .switch_to_reference(asset.id, &location(root, &rel, stamp), &reference)
            .await?;
    }
    // The switch is committed: from here the asset is whole whatever
    // happens to its copies.
    let library = library_dir.to_path_buf();
    let original = reference.clone();
    let removed = tokio::task::spawn_blocking(move || {
        let original = file_id(&original).map_err(|source| Error::Io {
            path: original.clone(),
            source,
        })?;
        let mut freed = 0u64;
        for copy in copies {
            if own_copy(&copy, &library) != Some(true) {
                continue;
            }
            // The original itself reached through another path (a hard
            // link, a bind mount, a case variant on a case-insensitive
            // disk): deleting it would delete the bytes just switched to.
            if file_id(&copy).is_ok_and(|id| id == original) {
                continue;
            }
            let len = std::fs::symlink_metadata(&copy).map_or(0, |md| md.len());
            match std::fs::remove_file(&copy) {
                Ok(()) => freed += len,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(source) => return Err(Error::Io { path: copy, source }),
            }
        }
        Ok(freed)
    })
    .await
    .map_err(join_error)?;
    Ok(Some(match removed {
        Ok(freed) => DropStep::Dropped {
            asset: asset.id,
            reference,
            freed,
        },
        Err(error) => DropStep::Failed {
            asset: asset.id,
            error,
        },
    }))
}

/// What names the file at `path` whatever path reaches it: its device and
/// inode.
#[cfg(unix)]
fn file_id(path: &Path) -> std::io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).map(|md| (md.dev(), md.ino()))
}

/// What names the file at `path` whatever path reaches it: its canonical
/// path.
#[cfg(not(unix))]
fn file_id(path: &Path) -> std::io::Result<PathBuf> {
    std::fs::canonicalize(path)
}

fn join_error(e: tokio::task::JoinError) -> Error {
    Error::Io {
        path: PathBuf::new(),
        source: std::io::Error::other(format!("relink worker thread failed: {e}")),
    }
}
