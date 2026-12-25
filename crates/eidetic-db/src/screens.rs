//! The local screen's verdicts (migration 017, docs/screen.md): written only
//! by `eidetic screen`, read by the planners, the slot picker, search and
//! MCP. What a verdict means (private, deferred) is
//! [`eidetic_core::screen::Screen`]'s rule; nothing here restates it in SQL.
//!
//! The owner's word sits beside each verdict (migration 018): a verdict the
//! owner cleared reads as no verdict through [`ScreensRepo::fetch`] and
//! [`ScreensRepo::private_ids`], the two reads every reader goes through,
//! and is never screened again. Only [`ScreensRepo::set_cleared`] writes it.

use crate::assets::{id_text, parse_hash, parse_id};
use eidetic_core::AssetId;
use eidetic_core::screen::{Flag, Screen, Verdict};
use sqlx::SqlitePool;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

/// One asset `eidetic screen` still has to look at.
#[derive(Debug, Clone)]
pub struct ScreenItem {
    pub id: AssetId,
    pub hash: eidetic_core::Sha256,
    pub mime_type: String,
    /// The stored path; a caller points a referenced original at where it
    /// is now.
    pub storage_path: PathBuf,
    pub duration_secs: Option<f64>,
    pub thumbnails_generated: bool,
}

/// One verdict `eidetic screen --flagged` lists: a marked one
/// ([`Screen::is_marked`]) or one the owner cleared.
#[derive(Debug, Clone)]
pub struct Marked {
    pub id: AssetId,
    pub original_filename: String,
    pub verdict: Verdict,
    pub cleared: bool,
}

/// Where a [`Marked`] verdict sits in `eidetic screen --flagged`, in
/// listing order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MarkGroup {
    Private,
    Deferred,
    Cleared,
}

impl MarkGroup {
    pub fn label(self) -> &'static str {
        match self {
            Self::Private => "private",
            Self::Deferred => "deferred",
            Self::Cleared => "cleared",
        }
    }
}

impl Marked {
    /// The owner's clearing wins over what the screen said.
    pub fn group(&self) -> MarkGroup {
        if self.cleared {
            MarkGroup::Cleared
        } else if self.verdict.screen.is_private() {
            MarkGroup::Private
        } else {
            MarkGroup::Deferred
        }
    }
}

impl ScreenItem {
    pub fn is_video(&self) -> bool {
        self.mime_type.starts_with("video/")
    }
}

/// Screen verdicts per asset, over the same database as
/// [`crate::AssetsRepo`].
pub struct ScreensRepo {
    pool: SqlitePool,
}

/// The stored flags: a JSON array of slugs. A slug this build does not know
/// reads as [`Flag::Unrecognised`]; anything but an array of strings is a
/// corrupt row.
fn parse_flags(raw: &str) -> crate::Result<Vec<Flag>> {
    serde_json::from_str(raw).map_err(|e| crate::Error::CorruptRow {
        table: "screens",
        column: "flags",
        detail: format!("{raw:?}: {e}"),
    })
}

fn ids_json(ids: &[AssetId]) -> String {
    serde_json::Value::from(ids.iter().map(|id| id_text(*id)).collect::<Vec<_>>()).to_string()
}

fn read_verdict(score: i64, flags: &str, reason: String) -> crate::Result<Verdict> {
    Ok(Verdict {
        screen: Screen {
            // The table's CHECK keeps it within 1..=10.
            score: score.clamp(1, 10) as u8,
            flags: parse_flags(flags)?,
        },
        reason,
    })
}

impl ScreensRepo {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// Store `asset`'s verdict from `model` (`digest`), replacing any
    /// earlier one. The owner's clearing stays: a run that raced it cannot
    /// undo it.
    pub async fn store(
        &self,
        asset: AssetId,
        verdict: &Verdict,
        model: &str,
        digest: &str,
    ) -> crate::Result<()> {
        let flags = serde_json::to_string(&verdict.screen.flags)
            .expect("a list of unit enum variants always serialises");
        sqlx::query(
            "INSERT INTO screens (asset_id, score, flags, reason, model, digest) \
             VALUES (?, ?, ?, ?, ?, ?) \
             ON CONFLICT (asset_id) DO UPDATE SET \
               score = excluded.score, flags = excluded.flags, reason = excluded.reason, \
               model = excluded.model, digest = excluded.digest, \
               screened_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')",
        )
        .bind(id_text(asset))
        .bind(i64::from(verdict.screen.score))
        .bind(flags)
        .bind(&verdict.reason)
        .bind(model)
        .bind(digest)
        .execute(&self.pool)
        .await
        .map_err(crate::Error::Query)?;
        Ok(())
    }

    /// The verdicts of the listed assets; an unscreened asset, or one whose
    /// verdict the owner cleared, is absent.
    pub async fn fetch(&self, ids: &[AssetId]) -> crate::Result<HashMap<AssetId, Verdict>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let rows: Vec<(String, i64, String, String)> = sqlx::query_as(
            "SELECT asset_id, score, flags, reason FROM screens \
             WHERE asset_id IN (SELECT value FROM json_each(?)) AND NOT cleared",
        )
        .bind(ids_json(ids))
        .fetch_all(&self.pool)
        .await
        .map_err(crate::Error::Query)?;
        rows.into_iter()
            .map(|(id, score, flags, reason)| {
                Ok((parse_id(&id), read_verdict(score, &flags, reason)?))
            })
            .collect()
    }

    /// Every asset whose verdict is private ([`Screen::is_private`]), an
    /// unknown flag included, unless the owner cleared it.
    pub async fn private_ids(&self) -> crate::Result<HashSet<AssetId>> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT asset_id, flags FROM screens WHERE flags != '[]' AND NOT cleared",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(crate::Error::Query)?;
        let mut out = HashSet::new();
        for (id, flags) in rows {
            if parse_flags(&flags)?.iter().any(|f| f.is_private()) {
                out.insert(parse_id(&id));
            }
        }
        Ok(out)
    }

    /// Photos and videos with no verdict from the model with `digest`, in id
    /// order so a stopped run resumes where it left off. A verdict the owner
    /// cleared keeps its asset out under any digest.
    pub async fn backlog(&self, digest: &str) -> crate::Result<Vec<ScreenItem>> {
        type Row = (String, String, String, String, Option<f64>, bool);
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT a.id, a.hash, a.mime_type, a.storage_path, a.duration_secs, \
                    a.thumbnails_generated \
             FROM assets a LEFT JOIN screens s ON s.asset_id = a.id \
             WHERE (s.asset_id IS NULL OR (NOT s.cleared AND s.digest IS NOT ?)) \
               AND (a.mime_type LIKE 'image/%' OR a.mime_type LIKE 'video/%') \
             ORDER BY a.id",
        )
        .bind(digest)
        .fetch_all(&self.pool)
        .await
        .map_err(crate::Error::Query)?;
        Ok(rows
            .into_iter()
            .map(
                |(id, hash, mime_type, path, duration_secs, thumbs)| ScreenItem {
                    id: parse_id(&id),
                    hash: parse_hash(&hash),
                    mime_type,
                    storage_path: PathBuf::from(path),
                    duration_secs,
                    thumbnails_generated: thumbs,
                },
            )
            .collect())
    }

    /// Photos and videos already screened by the model with `digest`, the
    /// ones the owner cleared left out.
    pub async fn count_screened(&self, digest: &str) -> crate::Result<i64> {
        let (n,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM screens s JOIN assets a ON a.id = s.asset_id \
             WHERE s.digest = ? AND NOT s.cleared \
               AND (a.mime_type LIKE 'image/%' OR a.mime_type LIKE 'video/%')",
        )
        .bind(digest)
        .fetch_one(&self.pool)
        .await
        .map_err(crate::Error::Query)?;
        Ok(n)
    }

    /// Photos and videos whose verdict the owner cleared.
    pub async fn count_cleared(&self) -> crate::Result<i64> {
        let (n,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM screens s JOIN assets a ON a.id = s.asset_id \
             WHERE s.cleared AND (a.mime_type LIKE 'image/%' OR a.mime_type LIKE 'video/%')",
        )
        .fetch_one(&self.pool)
        .await
        .map_err(crate::Error::Query)?;
        Ok(n)
    }

    /// Record the owner's word on the listed assets' verdicts. `cleared`:
    /// the mark is wrong, so the verdict reads as none and the asset is
    /// never screened again. Not `cleared`: that is taken back, so the
    /// verdict applies again and the next run screens the asset again (its
    /// digest is blanked, which no model has). All or nothing: when some
    /// asset has no verdict, nothing is written and those assets are
    /// returned.
    pub async fn set_cleared(&self, ids: &[AssetId], cleared: bool) -> crate::Result<Vec<AssetId>> {
        let sql = if cleared {
            "UPDATE screens SET cleared = 1 \
             WHERE asset_id IN (SELECT value FROM json_each(?)) RETURNING asset_id"
        } else {
            "UPDATE screens SET cleared = 0, digest = '' \
             WHERE asset_id IN (SELECT value FROM json_each(?)) RETURNING asset_id"
        };
        // Written first, then checked: a transaction that opens with a write
        // takes the write lock at once, so a run storing verdicts meanwhile
        // makes it wait rather than fail.
        let mut tx = self.pool.begin().await.map_err(crate::Error::Query)?;
        let hit: Vec<(String,)> = sqlx::query_as(sql)
            .bind(ids_json(ids))
            .fetch_all(&mut *tx)
            .await
            .map_err(crate::Error::Query)?;
        let hit: HashSet<AssetId> = hit.iter().map(|(id,)| parse_id(id)).collect();
        let mut missing: Vec<AssetId> = Vec::new();
        for id in ids {
            if !hit.contains(id) && !missing.contains(id) {
                missing.push(*id);
            }
        }
        if missing.is_empty() {
            tx.commit().await.map_err(crate::Error::Query)?;
        } else {
            tx.rollback().await.map_err(crate::Error::Query)?;
        }
        Ok(missing)
    }

    /// Every marked verdict and every cleared one, in [`MarkGroup`] order
    /// (private, deferred, cleared) and by filename within each.
    pub async fn marks(&self) -> crate::Result<Vec<Marked>> {
        let rows: Vec<(String, String, i64, String, String, bool)> = sqlx::query_as(
            "SELECT s.asset_id, a.original_filename, s.score, s.flags, s.reason, s.cleared \
             FROM screens s JOIN assets a ON a.id = s.asset_id",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(crate::Error::Query)?;
        let mut out = Vec::new();
        for (id, original_filename, score, flags, reason, cleared) in rows {
            let verdict = read_verdict(score, &flags, reason)?;
            if cleared || verdict.screen.is_marked() {
                out.push(Marked {
                    id: parse_id(&id),
                    original_filename,
                    verdict,
                    cleared,
                });
            }
        }
        out.sort_by_cached_key(|m| (m.group(), m.original_filename.clone(), m.id.to_string()));
        Ok(out)
    }
}
