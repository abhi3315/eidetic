//! Library roots and asset locations (ADR-0016): originals referenced in
//! place, and the one rule for whether such an original can be read now.
//!
//! A location is *present* when it is not marked missing, its root is
//! available now (probed live, see [`Snapshot`]) and its asset is in
//! reference mode. Where a file is about to be opened, [`RootsRepo::originals`]
//! also checks the file itself, so an edited or swapped file is never read
//! under the asset id of the bytes it used to hold.

use crate::assets::{id_text, parse_hash, parse_id};
use eidetic_core::roots::{Availability, Excludes, Pattern, availability, is_under, stamp};
use eidetic_core::{AssetId, RootId, Sha256};
use sqlx::SqlitePool;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// The `WHERE` terms that make location `l` of asset `a` present. One
/// placeholder: the JSON array of the available roots' ids
/// ([`Snapshot::available_json`]).
const PRESENT: &str = "a.storage_mode = 'reference' AND l.asset_id = a.id \
     AND l.missing_since IS NULL AND l.root_id IN (SELECT value FROM json_each(?))";

/// The current time as the database stores times.
const NOW: &str = "strftime('%Y-%m-%dT%H:%M:%fZ', 'now')";

/// How long one root probe may take. A hung network mount would otherwise
/// stall every command and page that needs to know whether it is there.
const PROBE_DEADLINE: Duration = Duration::from_secs(5);

/// `rel` ('/'-separated) under `root`.
pub fn join_rel(root: &Path, rel: &str) -> PathBuf {
    let mut p = root.to_path_buf();
    p.extend(rel.split('/'));
    p
}

fn root_id_text(id: RootId) -> String {
    id.as_uuid().to_string()
}

fn parse_root_id(raw: &str) -> RootId {
    RootId::from(uuid::Uuid::parse_str(raw).expect("root id column holds hyphenated UUID text"))
}

fn json_ids(ids: impl IntoIterator<Item = String>) -> String {
    serde_json::to_string(&ids.into_iter().collect::<Vec<_>>())
        .expect("a list of strings serializes")
}

/// A registered library root.
#[derive(Debug, Clone)]
pub struct Root {
    pub id: RootId,
    /// Canonical and absolute, as registered.
    pub path: PathBuf,
    pub excludes: Excludes,
}

/// How an import changes a root's stored excludes.
#[derive(Debug, Clone)]
pub enum ExcludeChange {
    Keep,
    /// Add these to the stored patterns (ones already there are kept once).
    Add(Vec<Pattern>),
    /// Replace the stored patterns with these (none clears them).
    Replace(Vec<Pattern>),
}

/// What [`RootsRepo::upsert_root`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RootChange {
    New,
    /// This many patterns were added.
    Added(usize),
    Replaced,
    Unchanged,
}

/// A file of an asset inside a root, as hashed.
#[derive(Debug, Clone)]
pub struct NewLocation {
    pub root: RootId,
    /// Relative to the root, '/'-separated.
    pub rel: String,
    pub size: u64,
    pub mtime_ns: i64,
}

/// A stored location of a root, keyed by its relative path in
/// [`RootsRepo::locations_in`].
#[derive(Debug, Clone)]
pub struct Location {
    pub asset: AssetId,
    pub size: u64,
    pub mtime_ns: i64,
    pub missing: bool,
}

/// One root as probed.
#[derive(Debug, Clone)]
pub struct RootState {
    pub id: RootId,
    pub path: PathBuf,
    pub availability: Availability,
    /// The root's canonical path when probed: equal to `path` unless the
    /// directory was moved and linked back.
    canonical: Option<PathBuf>,
}

impl RootState {
    /// What the canonical path of `rel` under this root must be for the
    /// file to have been reached without a symbolic link.
    pub fn canonical_file(&self, rel: &str) -> PathBuf {
        join_rel(self.canonical.as_deref().unwrap_or(&self.path), rel)
    }
}

/// Which roots are available, probed once for a command, a page or a plan.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    roots: Vec<RootState>,
}

impl Snapshot {
    pub fn roots(&self) -> &[RootState] {
        &self.roots
    }

    pub fn get(&self, id: RootId) -> Option<&RootState> {
        self.roots.iter().find(|r| r.id == id)
    }

    pub fn unavailable(&self) -> impl Iterator<Item = &RootState> {
        self.roots.iter().filter(|r| !r.availability.is_available())
    }

    fn available_json(&self) -> String {
        json_ids(
            self.roots
                .iter()
                .filter(|r| r.availability.is_available())
                .map(|r| root_id_text(r.id)),
        )
    }
}

/// Why a referenced original cannot be read now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// Its root's directory is missing or empty (an unplugged disk).
    RootUnavailable,
    /// The last rescan of its root did not find it, or found it but could
    /// not read it.
    NotInRoot,
    /// The file differs from what was hashed (size, mtime, or it is now a
    /// symbolic link or not a regular file): a rescan decides what it is.
    Changed,
    /// No file is known to hold the asset's bytes.
    NoLocation,
}

impl Why {
    /// A stable name for JSON output.
    pub fn slug(self) -> &'static str {
        match self {
            Why::RootUnavailable => "root-unavailable",
            Why::NotInRoot => "not-in-root",
            Why::Changed => "changed",
            Why::NoLocation => "no-location",
        }
    }
}

/// A referenced asset whose original cannot be read now.
#[derive(Debug, Clone)]
pub struct Offline {
    pub asset: AssetId,
    /// The root it was last known in; None with [`Why::NoLocation`].
    pub root: Option<PathBuf>,
    /// The file it was last known at.
    pub path: PathBuf,
    pub why: Why,
}

impl std::fmt::Display for Offline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let root = self.root.as_deref().unwrap_or(Path::new("?")).display();
        match self.why {
            Why::RootUnavailable => write!(
                f,
                "offline: {root} is not available (not mounted?); mount it and run eidetic rescan"
            ),
            Why::NotInRoot => write!(
                f,
                "offline: {} was not found, or could not be read, by the last rescan or verify \
                 of {root}; run eidetic rescan",
                self.path.display()
            ),
            Why::Changed => write!(
                f,
                "offline: {} changed since the last rescan of {root}; run eidetic rescan",
                self.path.display()
            ),
            Why::NoLocation => write!(f, "offline: no known location for asset {}", self.asset),
        }
    }
}

/// Where to read an asset's original now.
#[derive(Debug, Clone)]
pub enum Original {
    Path(PathBuf),
    Offline(Offline),
}

/// What one rescan pass saw, for [`RootsRepo::finish_rescan`].
#[derive(Debug, Default)]
pub struct FinishRescan {
    /// Every relative path the pass kept a location for.
    pub handled: HashSet<String>,
    /// Paths found but not hashed (an error, or changed while read).
    pub failed: HashSet<String>,
    /// Directories that could not be read: what is under them was not seen.
    pub unreadable: Vec<String>,
    /// Assets that gained a path in this pass, with how many.
    pub linked: HashMap<AssetId, u32>,
    /// Assets whose locations the pass changed otherwise (an edit moved a
    /// path away from them).
    pub touched: HashSet<AssetId>,
}

/// What [`RootsRepo::finish_rescan`] decided about the paths a pass did
/// not see.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FinishCounts {
    /// Vanished paths whose asset turned up at a new path.
    pub moved: u32,
    /// Vanished paths whose asset is still elsewhere in the root.
    pub gone: u32,
    /// Paths now excluded.
    pub dropped: u32,
    /// Paths newly marked missing.
    pub missing: u32,
    /// Referenced assets with no present location now, among those with a
    /// location in the root or whose locations this pass changed (such as
    /// the old asset of a file edited in place).
    pub offline: u32,
}

/// A referenced asset with its locations, for `verify`.
#[derive(Debug)]
pub struct RefAsset {
    pub id: AssetId,
    pub hash: Sha256,
    pub storage_path: PathBuf,
    pub locations: Vec<RefLocation>,
}

#[derive(Debug)]
pub struct RefLocation {
    pub root: RootId,
    pub root_path: PathBuf,
    pub rel: String,
    pub size: u64,
    pub mtime_ns: i64,
    pub missing: bool,
}

/// Storage totals for `stats`.
#[derive(Debug, Default)]
pub struct StorageStats {
    pub roots: i64,
    pub roots_unavailable: i64,
    pub referenced: i64,
    /// Referenced assets with no present location
    /// ([`RootsRepo::offline_ids`]), including those with no location at all.
    pub offline: i64,
    /// Of the offline assets, those with no location at all.
    pub no_location: i64,
    /// Bytes of the copy assets' originals (in the library directory).
    pub copied_bytes: i64,
    /// Bytes of the referenced assets' originals (in roots).
    pub referenced_bytes: i64,
    /// Copy assets with a location seen by the last scan on a root that is
    /// available now: what `eidetic relink --drop-copies` could free.
    pub relinkable: i64,
    pub relinkable_bytes: i64,
}

/// An asset with locations under part of one root, for relink.
#[derive(Debug, Clone)]
pub struct LinkedAsset {
    pub id: AssetId,
    pub hash: Sha256,
    pub referenced: bool,
    pub storage_path: PathBuf,
    pub file_size: u64,
    /// Its locations there not marked missing: relative path, size and
    /// mtime as hashed, by path.
    pub locations: Vec<(String, u64, i64)>,
}

/// What `verify` found at a location, for [`RootsRepo::settle_location`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fate {
    /// The file holds other bytes: the location is forgotten.
    Changed,
    /// The file is not there or cannot be read: the location is marked
    /// missing until a rescan sees it again.
    Missing,
}

/// A present location of a referenced asset, checked before it is read.
struct Candidate {
    path: PathBuf,
    /// What `path` resolves to when no symbolic link is on the way.
    canonical: PathBuf,
    size: u64,
    mtime_ns: i64,
    root: PathBuf,
}

/// An asset as [`RootsRepo::originals`] and [`RootsRepo::offline`] see it.
enum Plan {
    Copy(PathBuf),
    Reference {
        /// Present locations, the one `storage_path` names first.
        candidates: Vec<Candidate>,
        /// Why it is offline when no candidate passes the file checks.
        fallback: Offline,
    },
}

/// Roots, locations and the offline rule (ADR-0016), over the same
/// database as [`crate::AssetsRepo`].
pub struct RootsRepo {
    pool: SqlitePool,
}

impl RootsRepo {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    pub async fn list_roots(&self) -> crate::Result<Vec<Root>> {
        let rows: Vec<(String, String, String)> =
            sqlx::query_as("SELECT id, path, excludes FROM roots ORDER BY path")
                .fetch_all(&self.pool)
                .await
                .map_err(crate::Error::Query)?;
        rows.into_iter()
            .map(|(id, path, excludes)| {
                Ok(Root {
                    id: parse_root_id(&id),
                    excludes: parse_excludes(&path, &excludes)?,
                    path: PathBuf::from(path),
                })
            })
            .collect()
    }

    /// Register `path` (canonical, absolute) as a root, or change the
    /// excludes of the root already at `path`.
    pub async fn upsert_root(
        &self,
        path: &Path,
        change: ExcludeChange,
    ) -> crate::Result<(Root, RootChange)> {
        let text = path.to_string_lossy().into_owned();
        let existing = self
            .list_roots()
            .await?
            .into_iter()
            .find(|r| r.path == path);
        let (root, outcome) = match existing {
            None => {
                let patterns = match change {
                    ExcludeChange::Keep => Vec::new(),
                    ExcludeChange::Add(p) | ExcludeChange::Replace(p) => dedup(p),
                };
                let root = Root {
                    id: RootId::new(),
                    path: path.to_path_buf(),
                    excludes: Excludes(patterns),
                };
                sqlx::query("INSERT INTO roots (id, path, excludes) VALUES (?, ?, ?)")
                    .bind(root_id_text(root.id))
                    .bind(&text)
                    .bind(excludes_json(&root.excludes))
                    .execute(&self.pool)
                    .await
                    .map_err(crate::Error::Query)?;
                return Ok((root, RootChange::New));
            }
            Some(mut root) => {
                let outcome = match change {
                    ExcludeChange::Keep => RootChange::Unchanged,
                    ExcludeChange::Add(p) => {
                        let before = root.excludes.0.len();
                        root.excludes.0.extend(p);
                        root.excludes.0 = dedup(std::mem::take(&mut root.excludes.0));
                        match root.excludes.0.len() - before {
                            0 => RootChange::Unchanged,
                            n => RootChange::Added(n),
                        }
                    }
                    ExcludeChange::Replace(p) => {
                        root.excludes = Excludes(dedup(p));
                        RootChange::Replaced
                    }
                };
                (root, outcome)
            }
        };
        sqlx::query("UPDATE roots SET excludes = ? WHERE id = ?")
            .bind(excludes_json(&root.excludes))
            .bind(root_id_text(root.id))
            .execute(&self.pool)
            .await
            .map_err(crate::Error::Query)?;
        Ok((root, outcome))
    }

    /// Probe every root.
    pub async fn snapshot(&self) -> crate::Result<Snapshot> {
        let rows: Vec<(String, String)> = sqlx::query_as("SELECT id, path FROM roots")
            .fetch_all(&self.pool)
            .await
            .map_err(crate::Error::Query)?;
        Ok(probe(rows).await)
    }

    /// Probe only the roots holding locations of the referenced assets
    /// among `ids`; nothing for copy assets.
    pub async fn snapshot_for(&self, ids: &[AssetId]) -> crate::Result<Snapshot> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT DISTINCT r.id, r.path FROM asset_locations l \
             JOIN assets a ON a.id = l.asset_id JOIN roots r ON r.id = l.root_id \
             WHERE a.storage_mode = 'reference' \
               AND a.id IN (SELECT value FROM json_each(?))",
        )
        .bind(json_ids(ids.iter().map(|id| id_text(*id))))
        .fetch_all(&self.pool)
        .await
        .map_err(crate::Error::Query)?;
        Ok(probe(rows).await)
    }

    /// The ids of every referenced asset.
    pub async fn reference_ids(&self) -> crate::Result<HashSet<AssetId>> {
        let rows: Vec<(String,)> =
            sqlx::query_as("SELECT id FROM assets WHERE storage_mode = 'reference'")
                .fetch_all(&self.pool)
                .await
                .map_err(crate::Error::Query)?;
        Ok(rows.into_iter().map(|(id,)| parse_id(&id)).collect())
    }

    /// Every location of `root`, by relative path.
    pub async fn locations_in(&self, root: RootId) -> crate::Result<HashMap<String, Location>> {
        let rows: Vec<(String, String, i64, i64, bool)> = sqlx::query_as(
            "SELECT rel_path, asset_id, size, mtime_ns, missing_since IS NOT NULL \
             FROM asset_locations WHERE root_id = ?",
        )
        .bind(root_id_text(root))
        .fetch_all(&self.pool)
        .await
        .map_err(crate::Error::Query)?;
        Ok(rows
            .into_iter()
            .map(|(rel, asset, size, mtime_ns, missing)| {
                (
                    rel,
                    Location {
                        asset: parse_id(&asset),
                        size: size as u64,
                        mtime_ns,
                        missing,
                    },
                )
            })
            .collect())
    }

    /// Record `loc` as a file of `asset`, seen now: a new location, or the
    /// path's row moved to `asset` with its new size and mtime.
    pub async fn add_location(&self, asset: AssetId, loc: &NewLocation) -> crate::Result<()> {
        let mut conn = self.pool.acquire().await.map_err(crate::Error::Query)?;
        upsert_location(&mut conn, asset, loc).await
    }

    /// Record what `verify` found at one location: forget it
    /// ([`Fate::Changed`]) or mark it missing ([`Fate::Missing`]), then
    /// point the asset's `storage_path` at another present location if it
    /// named this one.
    pub async fn settle_location(
        &self,
        root: RootId,
        rel: &str,
        fate: Fate,
        snapshot: &Snapshot,
    ) -> crate::Result<()> {
        let sql = match fate {
            Fate::Changed => "DELETE FROM asset_locations WHERE root_id = ? AND rel_path = ? \
                              RETURNING asset_id"
                .to_string(),
            Fate::Missing => format!(
                "UPDATE asset_locations SET missing_since = COALESCE(missing_since, {NOW}) \
                 WHERE root_id = ? AND rel_path = ? RETURNING asset_id"
            ),
        };
        let mut tx = self.pool.begin().await.map_err(crate::Error::Query)?;
        let asset: Option<(String,)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(root_id_text(root))
            .bind(rel)
            .fetch_optional(&mut *tx)
            .await
            .map_err(crate::Error::Query)?;
        if let Some((asset,)) = asset {
            repoint(&mut tx, parse_id(&asset), &snapshot.available_json()).await?;
        }
        tx.commit().await.map_err(crate::Error::Query)
    }

    /// Where to read each of `ids` now. A copy asset reads its
    /// `storage_path`. A referenced asset reads the first of its present
    /// locations whose file passes the checks (the one `storage_path`
    /// names first): a regular file, reached without a symbolic link, with
    /// the size and mtime it was hashed at. Ids that do not exist are left
    /// out. The file checks run off the async workers.
    pub async fn originals(
        &self,
        ids: &[AssetId],
        snapshot: &Snapshot,
    ) -> crate::Result<HashMap<AssetId, Original>> {
        let plans = self.plans(ids, snapshot).await?;
        let checked = tokio::task::spawn_blocking(move || {
            plans
                .into_iter()
                .map(|(id, plan)| {
                    let original = match plan {
                        Plan::Copy(path) => Original::Path(path),
                        Plan::Reference {
                            mut candidates,
                            fallback,
                        } => match candidates.iter().position(|c| {
                            file_matches(&c.path, &c.canonical, Some((c.size, c.mtime_ns)))
                        }) {
                            Some(i) => Original::Path(candidates.swap_remove(i).path),
                            None => match candidates.into_iter().next() {
                                Some(first) => Original::Offline(Offline {
                                    asset: id,
                                    root: Some(first.root),
                                    path: first.path,
                                    why: Why::Changed,
                                }),
                                None => Original::Offline(fallback),
                            },
                        },
                    };
                    (id, original)
                })
                .collect()
        })
        .await;
        checked.map_err(|e| crate::Error::CorruptRow {
            table: "asset_locations",
            column: "rel_path",
            detail: format!("file check thread failed: {e}"),
        })
    }

    /// The referenced assets among `ids` with no present location, from the
    /// database alone (no file is opened): for marking search results.
    pub async fn offline(
        &self,
        ids: &[AssetId],
        snapshot: &Snapshot,
    ) -> crate::Result<HashMap<AssetId, Offline>> {
        Ok(self
            .plans(ids, snapshot)
            .await?
            .into_iter()
            .filter_map(|(id, plan)| match plan {
                Plan::Reference {
                    candidates,
                    fallback,
                } if candidates.is_empty() => Some((id, fallback)),
                _ => None,
            })
            .collect())
    }

    /// Every referenced asset with no present location, including one with
    /// no location at all: the one definition of offline (ADR-0016) that
    /// `stats`, `verify` and the reel planner's exclusion share.
    pub async fn offline_ids(&self, snapshot: &Snapshot) -> crate::Result<HashSet<AssetId>> {
        let sql = format!(
            "SELECT a.id FROM assets a WHERE a.storage_mode = 'reference' \
             AND NOT EXISTS (SELECT 1 FROM asset_locations l WHERE {PRESENT})"
        );
        let rows: Vec<(String,)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(snapshot.available_json())
            .fetch_all(&self.pool)
            .await
            .map_err(crate::Error::Query)?;
        Ok(rows.into_iter().map(|(id,)| parse_id(&id)).collect())
    }

    /// Settle what a rescan pass of `root` did not see, in one transaction.
    /// Paths it kept are seen now (a missing one is back). Of the paths it
    /// did not see, outside the directories it could not read: an excluded
    /// one is dropped; one whose asset gained a path in this pass moved
    /// (one move per new path; any more of that asset's vanished paths are
    /// gone); one whose asset still has a path the pass kept is gone; any
    /// other is marked missing, as is every path that failed. Only what
    /// this pass saw decides; other roots are never read. Each asset whose
    /// locations changed then has its `storage_path` pointed at a present
    /// location if it named none.
    pub async fn finish_rescan(
        &self,
        root: &Root,
        pass: FinishRescan,
        snapshot: &Snapshot,
    ) -> crate::Result<FinishCounts> {
        let rid = root_id_text(root.id);
        let mut tx = self.pool.begin().await.map_err(crate::Error::Query)?;
        let rows: Vec<(String, String, bool)> = sqlx::query_as(
            "SELECT rel_path, asset_id, missing_since IS NOT NULL \
             FROM asset_locations WHERE root_id = ?",
        )
        .bind(&rid)
        .fetch_all(&mut *tx)
        .await
        .map_err(crate::Error::Query)?;

        // Assets this pass moved a path away from count toward the root's
        // offline total even when it left them no location in the root.
        let moved_away = json_ids(pass.touched.iter().map(|id| id_text(*id)));
        let mut touched = pass.touched;
        touched.extend(pass.linked.keys().copied());
        let mut kept: HashMap<AssetId, u32> = HashMap::new();
        for (rel, asset, missing) in &rows {
            if pass.handled.contains(rel) {
                *kept.entry(parse_id(asset)).or_default() += 1;
                if *missing {
                    touched.insert(parse_id(asset));
                }
            }
        }
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE asset_locations SET last_seen = {NOW}, missing_since = NULL \
             WHERE root_id = ? AND rel_path IN (SELECT value FROM json_each(?))"
        )))
        .bind(&rid)
        .bind(json_ids(pass.handled.iter().cloned()))
        .execute(&mut *tx)
        .await
        .map_err(crate::Error::Query)?;

        let mut counts = FinishCounts::default();
        let mut moves = pass.linked.clone();
        let mut delete: Vec<&str> = Vec::new();
        let mut mark: Vec<&str> = Vec::new();
        for (rel, asset, missing) in &rows {
            if pass.handled.contains(rel) {
                continue;
            }
            let asset_id = parse_id(asset);
            let newly = u32::from(!missing);
            if pass.failed.contains(rel) {
                mark.push(rel);
                counts.missing += newly;
                touched.insert(asset_id);
                continue;
            }
            if pass.unreadable.iter().any(|p| is_under(rel, p)) {
                continue;
            }
            touched.insert(asset_id);
            if root.excludes.matches(rel) {
                delete.push(rel);
                counts.dropped += 1;
            } else if let Some(n) = moves.get_mut(&asset_id) {
                delete.push(rel);
                if *n > 0 {
                    *n -= 1;
                    counts.moved += 1;
                } else {
                    counts.gone += 1;
                }
            } else if kept.contains_key(&asset_id) {
                delete.push(rel);
                counts.gone += 1;
            } else {
                mark.push(rel);
                counts.missing += newly;
            }
        }
        sqlx::query(
            "DELETE FROM asset_locations \
             WHERE root_id = ? AND rel_path IN (SELECT value FROM json_each(?))",
        )
        .bind(&rid)
        .bind(json_ids(delete.iter().map(|s| s.to_string())))
        .execute(&mut *tx)
        .await
        .map_err(crate::Error::Query)?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE asset_locations SET missing_since = COALESCE(missing_since, {NOW}) \
             WHERE root_id = ? AND rel_path IN (SELECT value FROM json_each(?))"
        )))
        .bind(&rid)
        .bind(json_ids(mark.iter().map(|s| s.to_string())))
        .execute(&mut *tx)
        .await
        .map_err(crate::Error::Query)?;

        let available = snapshot.available_json();
        for asset in touched {
            repoint(&mut tx, asset, &available).await?;
        }
        let (offline,): (i64,) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT COUNT(*) FROM assets a WHERE a.storage_mode = 'reference' \
               AND (EXISTS (SELECT 1 FROM asset_locations r \
                              WHERE r.asset_id = a.id AND r.root_id = ?) \
                    OR a.id IN (SELECT value FROM json_each(?))) \
               AND NOT EXISTS (SELECT 1 FROM asset_locations l WHERE {PRESENT})"
        )))
        .bind(&rid)
        .bind(&moved_away)
        .bind(&available)
        .fetch_one(&mut *tx)
        .await
        .map_err(crate::Error::Query)?;
        counts.offline = offline as u32;
        tx.commit().await.map_err(crate::Error::Query)?;
        Ok(counts)
    }

    /// Every referenced asset with its locations, for `verify`.
    pub async fn reference_assets(&self) -> crate::Result<Vec<RefAsset>> {
        Ok(self
            .with_locations(None)
            .await?
            .into_iter()
            .map(|(_, asset)| asset)
            .collect())
    }

    pub async fn storage_stats(&self, snapshot: &Snapshot) -> crate::Result<StorageStats> {
        let (roots, referenced, no_location, copied_bytes, referenced_bytes): (
            i64,
            i64,
            i64,
            i64,
            i64,
        ) = sqlx::query_as(
            "SELECT \
               (SELECT COUNT(*) FROM roots), \
               (SELECT COUNT(*) FROM assets WHERE storage_mode = 'reference'), \
               (SELECT COUNT(*) FROM assets a WHERE a.storage_mode = 'reference' \
                  AND NOT EXISTS (SELECT 1 FROM asset_locations x WHERE x.asset_id = a.id)), \
               (SELECT COALESCE(SUM(file_size), 0) FROM assets WHERE storage_mode = 'copy'), \
               (SELECT COALESCE(SUM(file_size), 0) FROM assets WHERE storage_mode = 'reference')",
        )
        .fetch_one(&self.pool)
        .await
        .map_err(crate::Error::Query)?;
        let (relinkable, relinkable_bytes): (i64, i64) = sqlx::query_as(
            "SELECT COUNT(*), COALESCE(SUM(a.file_size), 0) FROM assets a \
             WHERE a.storage_mode = 'copy' AND EXISTS (SELECT 1 FROM asset_locations l \
               WHERE l.asset_id = a.id AND l.missing_since IS NULL \
                 AND l.root_id IN (SELECT value FROM json_each(?)))",
        )
        .bind(snapshot.available_json())
        .fetch_one(&self.pool)
        .await
        .map_err(crate::Error::Query)?;
        Ok(StorageStats {
            roots,
            roots_unavailable: snapshot.unavailable().count() as i64,
            referenced,
            offline: self.offline_ids(snapshot).await?.len() as i64,
            no_location,
            copied_bytes,
            referenced_bytes,
            relinkable,
            relinkable_bytes,
        })
    }

    /// Every asset, copy or referenced, with a location in `root` under
    /// `under` (relative, '/'-separated; "" for the whole root) that is not
    /// marked missing, with those locations; ordered by their first path.
    pub async fn linked_under(&self, root: RootId, under: &str) -> crate::Result<Vec<LinkedAsset>> {
        type Row = (String, String, String, String, i64, String, i64, i64);
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT a.id, a.hash, a.storage_mode, a.storage_path, a.file_size, \
                    l.rel_path, l.size, l.mtime_ns \
             FROM asset_locations l JOIN assets a ON a.id = l.asset_id \
             WHERE l.root_id = ? AND l.missing_since IS NULL \
             ORDER BY a.id, l.rel_path",
        )
        .bind(root_id_text(root))
        .fetch_all(&self.pool)
        .await
        .map_err(crate::Error::Query)?;
        let mut out: Vec<LinkedAsset> = Vec::new();
        // Filtered here, not with LIKE: '%' and '_' occur in file names.
        for (id, hash, mode, storage_path, file_size, rel, size, mtime_ns) in rows {
            if !is_under(&rel, under) {
                continue;
            }
            let id = parse_id(&id);
            if out.last().is_none_or(|a| a.id != id) {
                out.push(LinkedAsset {
                    id,
                    hash: parse_hash(&hash),
                    referenced: mode == "reference",
                    storage_path: PathBuf::from(storage_path),
                    file_size: file_size as u64,
                    locations: Vec::new(),
                });
            }
            out.last_mut()
                .expect("pushed above")
                .locations
                .push((rel, size as u64, mtime_ns));
        }
        out.sort_by(|a, b| a.locations[0].0.cmp(&b.locations[0].0));
        Ok(out)
    }

    /// Switch copy asset `asset` to reference mode reading `path`, the file
    /// at `loc`, which the caller has just hashed: in one transaction the
    /// location is recorded as seen now with its size and mtime, and the
    /// asset's mode and `storage_path` change. False when the asset was not
    /// in copy mode (nothing but the location changes then).
    pub async fn switch_to_reference(
        &self,
        asset: AssetId,
        loc: &NewLocation,
        path: &Path,
    ) -> crate::Result<bool> {
        let mut tx = self.pool.begin().await.map_err(crate::Error::Query)?;
        upsert_location(&mut tx, asset, loc).await?;
        let switched = sqlx::query(
            "UPDATE assets SET storage_mode = 'reference', storage_path = ? \
             WHERE id = ? AND storage_mode = 'copy'",
        )
        .bind(path.to_string_lossy().as_ref())
        .bind(id_text(asset))
        .execute(&mut *tx)
        .await
        .map_err(crate::Error::Query)?
        .rows_affected()
            == 1;
        tx.commit().await.map_err(crate::Error::Query)?;
        Ok(switched)
    }

    /// Each of `ids` as the resolver sees it before any file is opened.
    async fn plans(
        &self,
        ids: &[AssetId],
        snapshot: &Snapshot,
    ) -> crate::Result<Vec<(AssetId, Plan)>> {
        Ok(self
            .with_locations(Some(ids))
            .await?
            .into_iter()
            .map(|(referenced, asset)| {
                if !referenced {
                    return (asset.id, Plan::Copy(asset.storage_path));
                }
                let id = asset.id;
                (
                    id,
                    plan_reference(id, asset.storage_path, asset.locations, snapshot),
                )
            })
            .collect())
    }

    /// Each of `ids` (every referenced asset when None), whether it is in
    /// reference mode, with its locations (none for a copy asset).
    async fn with_locations(
        &self,
        ids: Option<&[AssetId]>,
    ) -> crate::Result<Vec<(bool, RefAsset)>> {
        type Row = (
            String,
            String,
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<i64>,
            Option<i64>,
            Option<bool>,
        );
        let filter = match ids {
            Some(_) => "a.id IN (SELECT value FROM json_each(?))",
            None => "a.storage_mode = 'reference'",
        };
        let sql = format!(
            "SELECT a.id, a.hash, a.storage_mode, a.storage_path, l.root_id, r.path, \
                    l.rel_path, l.size, l.mtime_ns, l.missing_since IS NOT NULL \
             FROM assets a \
             LEFT JOIN asset_locations l ON l.asset_id = a.id AND a.storage_mode = 'reference' \
             LEFT JOIN roots r ON r.id = l.root_id \
             WHERE {filter} ORDER BY a.id, r.path, l.rel_path"
        );
        let mut query = sqlx::query_as::<_, Row>(sqlx::AssertSqlSafe(sql));
        if let Some(ids) = ids {
            query = query.bind(json_ids(ids.iter().map(|id| id_text(*id))));
        }
        let rows = query
            .fetch_all(&self.pool)
            .await
            .map_err(crate::Error::Query)?;

        let mut out: Vec<(bool, RefAsset)> = Vec::new();
        for (id, hash, mode, storage_path, root, root_path, rel, size, mtime, missing) in rows {
            let id = parse_id(&id);
            if out.last().is_none_or(|(_, a)| a.id != id) {
                out.push((
                    mode == "reference",
                    RefAsset {
                        id,
                        hash: parse_hash(&hash),
                        storage_path: PathBuf::from(storage_path),
                        locations: Vec::new(),
                    },
                ));
            }
            if let (Some(root), Some(root_path), Some(rel)) = (root, root_path, rel) {
                out.last_mut()
                    .expect("pushed above")
                    .1
                    .locations
                    .push(RefLocation {
                        root: parse_root_id(&root),
                        root_path: PathBuf::from(root_path),
                        rel,
                        size: size.unwrap_or(0) as u64,
                        mtime_ns: mtime.unwrap_or(0),
                        missing: missing.unwrap_or(false),
                    });
            }
        }
        Ok(out)
    }
}

/// The candidates and the offline reason of one referenced asset.
fn plan_reference(
    id: AssetId,
    storage_path: PathBuf,
    locs: Vec<RefLocation>,
    snapshot: &Snapshot,
) -> Plan {
    let mut candidates = Vec::new();
    let mut unavailable: Option<PathBuf> = None;
    let mut not_in_root: Option<(PathBuf, PathBuf)> = None;
    for loc in locs {
        let state = snapshot.get(loc.root);
        let path = join_rel(&loc.root_path, &loc.rel);
        if loc.missing {
            not_in_root.get_or_insert((loc.root_path, path));
            continue;
        }
        match state {
            Some(s) if s.availability.is_available() => {
                candidates.push(Candidate {
                    path,
                    canonical: s.canonical_file(&loc.rel),
                    size: loc.size,
                    mtime_ns: loc.mtime_ns,
                    root: loc.root_path,
                });
            }
            _ => {
                unavailable.get_or_insert(loc.root_path);
            }
        }
    }
    candidates.sort_by_key(|c| c.path != storage_path);
    let fallback = match (unavailable, not_in_root) {
        (Some(root), _) => Offline {
            asset: id,
            root: Some(root),
            path: storage_path,
            why: Why::RootUnavailable,
        },
        (None, Some((root, path))) => Offline {
            asset: id,
            root: Some(root),
            path,
            why: Why::NotInRoot,
        },
        (None, None) => Offline {
            asset: id,
            root: None,
            path: storage_path,
            why: Why::NoLocation,
        },
    };
    Plan::Reference {
        candidates,
        fallback,
    }
}

/// Whether the file at `path` is a regular file whose canonical path is
/// `canonical` (so no symbolic link was followed to reach it) and, when
/// `recorded` is given, still has that size and mtime. Blocking.
pub fn file_matches(path: &Path, canonical: &Path, recorded: Option<(u64, i64)>) -> bool {
    let Ok(md) = std::fs::symlink_metadata(path) else {
        return false;
    };
    md.file_type().is_file()
        && recorded.is_none_or(|r| stamp(&md) == r)
        && std::fs::canonicalize(path).is_ok_and(|c| c == canonical)
}

/// Roots whose probe outlived [`PROBE_DEADLINE`] and has not returned yet
/// (a hung mount). They count as missing without being probed again, so a
/// hung root holds one blocking thread rather than one per request.
static HUNG: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

fn hung() -> MutexGuard<'static, Vec<PathBuf>> {
    HUNG.lock().unwrap_or_else(PoisonError::into_inner)
}

type Probed = (Availability, Option<PathBuf>);

/// A probe of `path` started off the async workers, with the flag it sets
/// (under [`HUNG`]'s lock) once it has returned; None while an earlier
/// probe of `path` is still hung.
fn start_probe(path: &Path) -> Option<(tokio::task::JoinHandle<Probed>, Arc<AtomicBool>)> {
    if hung().iter().any(|p| p == path) {
        return None;
    }
    let done = Arc::new(AtomicBool::new(false));
    let (path, flag) = (path.to_path_buf(), done.clone());
    let task = tokio::task::spawn_blocking(move || {
        let found = (availability(&path), std::fs::canonicalize(&path).ok());
        let mut stuck = hung();
        stuck.retain(|p| p != &path);
        flag.store(true, Ordering::SeqCst);
        found
    });
    Some((task, done))
}

/// Probe each root (id, path) off the async workers, concurrently, each
/// within [`PROBE_DEADLINE`]; a probe that does not answer in time counts
/// as a missing root, and so does a root whose last probe is still hung.
async fn probe(rows: Vec<(String, String)>) -> Snapshot {
    let tasks: Vec<_> = rows
        .into_iter()
        .map(|(id, path)| {
            let path = PathBuf::from(path);
            let task = start_probe(&path);
            (parse_root_id(&id), path, task)
        })
        .collect();
    let mut roots = Vec::with_capacity(tasks.len());
    for (id, path, task) in tasks {
        let (availability, canonical) = match task {
            None => (Availability::Missing, None),
            Some((task, done)) => match tokio::time::timeout(PROBE_DEADLINE, task).await {
                Ok(Ok(found)) => found,
                Ok(Err(_)) => (Availability::Missing, None),
                Err(_) => {
                    let mut stuck = hung();
                    if !done.load(Ordering::SeqCst) && !stuck.contains(&path) {
                        stuck.push(path.clone());
                    }
                    (Availability::Missing, None)
                }
            },
        };
        roots.push(RootState {
            id,
            path,
            availability,
            canonical,
        });
    }
    Snapshot { roots }
}

/// Point `asset`'s `storage_path` at its first present location when it
/// names none of them. A copy asset, or one with no present location, is
/// left as it is (its last known path).
async fn repoint(
    conn: &mut sqlx::SqliteConnection,
    asset: AssetId,
    available: &str,
) -> crate::Result<()> {
    let sql = format!(
        "SELECT a.storage_path, r.path, l.rel_path \
         FROM assets a JOIN asset_locations l ON l.asset_id = a.id \
         JOIN roots r ON r.id = l.root_id \
         WHERE a.id = ? AND {PRESENT} ORDER BY r.path, l.rel_path"
    );
    let rows: Vec<(String, String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id_text(asset))
        .bind(available)
        .fetch_all(&mut *conn)
        .await
        .map_err(crate::Error::Query)?;
    let Some((current, ..)) = rows.first() else {
        return Ok(());
    };
    let present: Vec<PathBuf> = rows
        .iter()
        .map(|(_, root, rel)| join_rel(Path::new(root), rel))
        .collect();
    if present.iter().any(|p| p == Path::new(current)) {
        return Ok(());
    }
    sqlx::query("UPDATE assets SET storage_path = ? WHERE id = ?")
        .bind(present[0].to_string_lossy().as_ref())
        .bind(id_text(asset))
        .execute(&mut *conn)
        .await
        .map_err(crate::Error::Query)?;
    Ok(())
}

pub(crate) async fn upsert_location(
    conn: &mut sqlx::SqliteConnection,
    asset: AssetId,
    loc: &NewLocation,
) -> crate::Result<()> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO asset_locations \
         (root_id, rel_path, asset_id, size, mtime_ns, last_seen, missing_since) \
         VALUES (?, ?, ?, ?, ?, {NOW}, NULL) \
         ON CONFLICT (root_id, rel_path) DO UPDATE SET \
           asset_id = excluded.asset_id, size = excluded.size, \
           mtime_ns = excluded.mtime_ns, last_seen = excluded.last_seen, \
           missing_since = NULL"
    )))
    .bind(root_id_text(loc.root))
    .bind(&loc.rel)
    .bind(id_text(asset))
    .bind(loc.size as i64)
    .bind(loc.mtime_ns)
    .execute(&mut *conn)
    .await
    .map_err(crate::Error::Query)?;
    Ok(())
}

fn dedup(patterns: Vec<Pattern>) -> Vec<Pattern> {
    let mut out: Vec<Pattern> = Vec::new();
    for p in patterns {
        if !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

fn excludes_json(excludes: &Excludes) -> String {
    serde_json::to_string(&excludes.0.iter().map(Pattern::as_str).collect::<Vec<_>>())
        .expect("a list of strings serializes")
}

fn parse_excludes(root: &str, raw: &str) -> crate::Result<Excludes> {
    let corrupt = |detail: String| crate::Error::CorruptRow {
        table: "roots",
        column: "excludes",
        detail: format!("root {root}: {detail}"),
    };
    let strings: Vec<String> = serde_json::from_str(raw).map_err(|e| corrupt(e.to_string()))?;
    strings
        .iter()
        .map(|s| Pattern::parse(s).map_err(|e| corrupt(e.to_string())))
        .collect::<crate::Result<Vec<_>>>()
        .map(Excludes)
}
