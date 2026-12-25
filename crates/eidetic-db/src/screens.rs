//! The local screen's verdicts (migration 017, docs/screen.md): written only
//! by `eidetic screen`, read by the planners, the slot picker, search and
//! MCP. What a verdict means (private, deferred) is
//! [`eidetic_core::screen::Screen`]'s rule; nothing here restates it in SQL.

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

impl ScreensRepo {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// Store `asset`'s verdict from `model` (`digest`), replacing any
    /// earlier one.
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

    /// The verdicts of the listed assets; an unscreened asset is absent.
    pub async fn fetch(&self, ids: &[AssetId]) -> crate::Result<HashMap<AssetId, Verdict>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let rows: Vec<(String, i64, String, String)> = sqlx::query_as(
            "SELECT asset_id, score, flags, reason FROM screens \
             WHERE asset_id IN (SELECT value FROM json_each(?))",
        )
        .bind(ids_json(ids))
        .fetch_all(&self.pool)
        .await
        .map_err(crate::Error::Query)?;
        rows.into_iter()
            .map(|(id, score, flags, reason)| {
                Ok((
                    parse_id(&id),
                    Verdict {
                        screen: Screen {
                            // The table's CHECK keeps it within 1..=10.
                            score: score.clamp(1, 10) as u8,
                            flags: parse_flags(&flags)?,
                        },
                        reason,
                    },
                ))
            })
            .collect()
    }

    /// Every asset whose verdict is private ([`Screen::is_private`]), an
    /// unknown flag included.
    pub async fn private_ids(&self) -> crate::Result<HashSet<AssetId>> {
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT asset_id, flags FROM screens WHERE flags != '[]'")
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
    /// order so a stopped run resumes where it left off.
    pub async fn backlog(&self, digest: &str) -> crate::Result<Vec<ScreenItem>> {
        type Row = (String, String, String, String, Option<f64>, bool);
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT a.id, a.hash, a.mime_type, a.storage_path, a.duration_secs, \
                    a.thumbnails_generated \
             FROM assets a LEFT JOIN screens s ON s.asset_id = a.id \
             WHERE (s.asset_id IS NULL OR s.digest IS NOT ?) \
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

    /// Photos and videos already screened by the model with `digest`.
    pub async fn count_screened(&self, digest: &str) -> crate::Result<i64> {
        let (n,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM screens s JOIN assets a ON a.id = s.asset_id \
             WHERE s.digest = ? AND (a.mime_type LIKE 'image/%' OR a.mime_type LIKE 'video/%')",
        )
        .bind(digest)
        .fetch_one(&self.pool)
        .await
        .map_err(crate::Error::Query)?;
        Ok(n)
    }
}
