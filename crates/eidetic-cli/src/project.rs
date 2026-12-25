//! Reel project files (goals-v0.8.md phase 0).
//!
//! A project file is the persisted cut list plus everything needed to
//! re-render it: JSON, written next to every rendered reel. It is the
//! object follow-up edits (`eidetic reel edit`) and, later, MCP agents
//! inspect and mutate turn by turn — without one, every instruction is a
//! full regeneration.

use crate::reel::{self, Slot};
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use eidetic_ingest::beats::BeatGrid;
use eidetic_render::effects::{self, Effect, EffectKind, EffectUse};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// The newest project format this build reads; loaders refuse newer files.
/// Version 2 adds `audio_start`, version 3 `effects` (the title), version 4
/// the shape-split effect, version 5 the text-behind-subject, version 6 the
/// subject-pop, version 7 the punch-in, version 8 the freeze-title and the
/// flash transition. A project is written as the oldest version that holds
/// what it uses (the newest [`format_for`] its effects, 8 with a flash,
/// else 2 with a mid-track start, else 1), so older builds keep reading
/// every project that means the same to them and refuse the ones they would
/// mis-render. A new effect kind bumps it, so a build that does not know
/// the kind says the project is newer rather than unreadable. `scope` needs no
/// bump: it changes what swaps search, not what renders.
const VERSION: u32 = 8;

/// The oldest project format that holds a flash transition.
const FLASH_FORMAT: u32 = 8;

/// The oldest project format that holds an effect of `kind`. The match is
/// exhaustive so a new kind has to name its format here (a new one, with
/// `VERSION` raised to it).
fn format_for(kind: EffectKind) -> u32 {
    match kind {
        EffectKind::Title => 3,
        EffectKind::ShapeSplit => 4,
        EffectKind::TextBehindSubject => 5,
        EffectKind::SubjectPop => 6,
        EffectKind::PunchIn => 7,
        EffectKind::FreezeTitle => 8,
    }
}

/// Refuse a render output that is not an `.mp4` path, so a render an agent
/// asks for can never replace a file that is not a video.
pub fn ensure_mp4(output: &Path) -> Result<()> {
    anyhow::ensure!(
        output
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("mp4")),
        "output must be an .mp4 path, got {}",
        output.display()
    );
    Ok(())
}

/// Project files are a few KB to a few hundred; anything bigger is not one.
pub(crate) const MAX_PROJECT_BYTES: u64 = 8 << 20;
/// Reading a small local file; this only catches a hung network mount.
const LOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Headroom over create_reel's densest cut: its 600 s cap at the planner's
/// 0.6 s span floor is 1000 slots, and edits never add slots. CLI reels have
/// no 600 s cap, so a long dense one can pass this and is refused here.
const MAX_SLOTS: usize = 2000;
/// A preview halves each side and rounds down to even, so a side under 4
/// would render 0 px; 16 leaves a usable preview. 8192 covers 8K.
const MIN_SIDE: u32 = 16;
const MAX_SIDE: u32 = 8192;
/// An hour is far past any reel; past it the numbers are not a reel's.
const MAX_REEL_SECS: f64 = 3600.0;
/// How to repair a project every MCP tool refuses to load, so outside MCP.
const REPAIR_HINT: &str = "fix the project file by hand (`eidetic reel edit` can retime, \
    drop or re-transition its slots, and --remove-effect or --set-effect-params its effects), \
    or plan the reel again with create_reel";

/// Identifies one reel project in everything the pipeline writes for it: the
/// project file, the mp4 `comment` tag of its renders and the metadata of
/// its OTIO export. MCP tools replace an existing file only when it carries
/// the id of the project they were handed (see [`check_destination`]).
///
/// An identity, not a secret: anyone who can read a render can copy it.
/// Lives here rather than beside the entity ids in `eidetic-core` because
/// nothing outside the reel pipeline names a project.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProjectId(uuid::Uuid);

/// What precedes the id in a render's `comment` tag.
const RENDER_TAG_PREFIX: &str = "eidetic-project:";

impl ProjectId {
    pub fn generate() -> Self {
        Self(uuid::Uuid::new_v4())
    }

    /// The mp4 `comment` tag a render of this project carries.
    pub fn render_tag(self) -> String {
        format!("{RENDER_TAG_PREFIX}{self}")
    }
}

impl std::fmt::Display for ProjectId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ReelProject {
    pub version: u32,
    /// Missing from projects planned before outputs were tagged. The CLI
    /// fills it in on load; MCP tools ask for an adoption first (see
    /// [`require_id`](Self::require_id)).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<ProjectId>,
    pub created: DateTime<Utc>,
    pub modified: DateTime<Utc>,
    /// The prompt the reel was generated from (context for follow-ups; a
    /// swap query searches fresh, it does not re-embed this).
    pub prompt: String,
    pub width: u32,
    pub height: u32,
    /// Framing style as given on the CLI: auto / cover / blur / pad.
    pub frame: String,
    /// The music (or narration) track laid under the cut.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<PathBuf>,
    /// Seconds into `audio` where the reel's music starts (0 = the top).
    /// The stored grid is already on the reel's timeline.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub audio_start: f64,
    /// One colour grade over every shot (natural = none).
    #[serde(default, skip_serializing_if = "reel::Look::is_natural")]
    pub look: reel::Look,
    /// The beat grid the cuts were synced to, kept so edits can reason
    /// about the music without re-decoding it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grid: Option<BeatGrid>,
    /// Where the last render was written.
    pub output: PathBuf,
    pub slots: Vec<Slot>,
    /// Effects over runs of slots (a title, …), drawn by the effects
    /// engine. Ranges are 1-based slot numbers and follow edits.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub effects: Vec<EffectUse>,
    /// The recipe the cut was planned from, with the parameters it was
    /// given (a [`RecipeUse`] as JSON): provenance, never re-read to render
    /// (the slots are the cut). Kept as plain JSON so a project planned from
    /// a recipe with fields this build does not know still loads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipe: Option<serde_json::Value>,
    /// The date window and place every search of the plan was limited to;
    /// query swaps search within it too (an exact swap may name a clip
    /// outside it). Empty = the whole library.
    #[serde(default, skip_serializing_if = "Scope::is_empty")]
    pub scope: Scope,
}

/// The part of the library a reel is cut from: assets taken on or after
/// `after` and before `before` (midnight UTC; an undated asset counts by its
/// import time), whose place, state or country contains `place`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scope {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<chrono::NaiveDate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<chrono::NaiveDate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub place: Option<String>,
}

impl Scope {
    /// Parse the scope a search or reel was given. `prefix` spells the
    /// names in errors the way the caller's surface does: `"--"` for the
    /// CLI's flags, `""` for MCP's parameters.
    pub fn parse(
        after: Option<&str>,
        before: Option<&str>,
        place: Option<String>,
        prefix: &str,
    ) -> Result<Scope> {
        let day = |s: &str, name: &str| {
            chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d")
                .with_context(|| format!("invalid {prefix}{name} {s:?}, expected YYYY-MM-DD"))
        };
        let scope = Scope {
            after: after.map(|s| day(s, "after")).transpose()?,
            before: before.map(|s| day(s, "before")).transpose()?,
            // A trailing space would pass the check and then match nothing.
            place: place.map(|p| p.trim().to_string()),
        };
        scope.check(prefix)?;
        Ok(scope)
    }

    /// Refuse an empty date window or an empty place, named as in
    /// [`parse`](Self::parse).
    pub fn check(&self, prefix: &str) -> Result<()> {
        if let (Some(a), Some(b)) = (self.after, self.before) {
            anyhow::ensure!(
                b > a,
                "{prefix}before {b} must be later than {prefix}after {a}; the date window is empty"
            );
        }
        if let Some(p) = &self.place {
            anyhow::ensure!(
                !p.trim().is_empty(),
                "{prefix}place is empty; give part of a place, state or country name"
            );
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.after.is_none() && self.before.is_none() && self.place.is_none()
    }

    /// The search filters for this scope combined with a search's own
    /// person and kind.
    pub fn filters(
        &self,
        person: Option<String>,
        kind: Option<String>,
    ) -> eidetic_db::SearchFilters {
        let midnight = |d: chrono::NaiveDate| {
            DateTime::from_naive_utc_and_offset(
                d.and_hms_opt(0, 0, 0).expect("midnight exists"),
                Utc,
            )
        };
        eidetic_db::SearchFilters {
            person,
            after: self.after.map(midnight),
            before: self.before.map(midnight),
            place: self.place.clone(),
            kind,
            exclude: Default::default(),
        }
    }

    /// `" within the scope (…)"`, or nothing for the whole library: the
    /// suffix every "nothing matched" message carries.
    pub fn within(&self) -> String {
        if self.is_empty() {
            String::new()
        } else {
            format!(" within the scope ({self})")
        }
    }
}

impl std::fmt::Display for Scope {
    /// `taken on or after 2025-03-01 and before 2025-04-01, place matching "Goa"`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let dates = match (self.after, self.before) {
            (Some(a), Some(b)) => Some(format!("taken on or after {a} and before {b}")),
            (Some(a), None) => Some(format!("taken on or after {a}")),
            (None, Some(b)) => Some(format!("taken before {b}")),
            (None, None) => None,
        };
        let place = self.place.as_ref().map(|p| format!("place matching {p:?}"));
        let parts: Vec<String> = dates.into_iter().chain(place).collect();
        f.write_str(&parts.join(", "))
    }
}

/// A search's asset kind, `image` or `video`; `name` spells the parameter
/// in the refusal (`--kind` on the CLI, `kind` over MCP).
pub fn parse_kind(kind: Option<String>, name: &str) -> Result<Option<String>> {
    if let Some(k) = &kind
        && k != "image"
        && k != "video"
    {
        anyhow::bail!("invalid {name} {k:?}; valid values: image, video");
    }
    Ok(kind)
}

/// When a scope is set and no asset in the library falls inside it, refuse
/// with `then` (what the refusal left undone), so the caller loads no model
/// for a search that cannot find anything.
async fn require_in_scope(repo: &AssetsRepo, scope: &Scope, then: &str) -> Result<()> {
    if scope.is_empty() {
        return Ok(());
    }
    let ids = repo
        .fetch_filtered_ids(&scope.filters(None, None))
        .await
        .context("failed to look up the scope")?;
    anyhow::ensure!(
        ids.is_some_and(|ids| !ids.is_empty()),
        "nothing in the library is within the scope ({scope}); {then}"
    );
    Ok(())
}

/// Embeds text queries, returning the model's id with one vector per text.
/// The planner and swaps take one so tests can stand in for SigLIP.
pub type TextEmbedder = std::sync::Arc<
    dyn Fn(Vec<String>) -> eidetic_ml::Result<(&'static str, Vec<Vec<f32>>)> + Send + Sync,
>;

/// SigLIP from `models_dir`, loaded afresh for each batch of texts.
pub fn siglip(models_dir: PathBuf) -> TextEmbedder {
    std::sync::Arc::new(move |texts: Vec<String>| {
        let mut e = eidetic_ml::SiglipEmbedder::load(&models_dir)?;
        let embs = texts
            .iter()
            .map(|t| e.embed_text(t))
            .collect::<eidetic_ml::Result<_>>()?;
        Ok((e.model_id(), embs))
    })
}

/// Run `embed` over `texts` off the async executor.
pub(crate) async fn embed_texts(
    embed: &TextEmbedder,
    texts: Vec<String>,
) -> Result<eidetic_ml::Result<(&'static str, Vec<Vec<f32>>)>> {
    let embed = std::sync::Arc::clone(embed);
    tokio::task::spawn_blocking(move || embed(texts))
        .await
        .context("embedder thread panicked")
}

fn is_zero(x: &f64) -> bool {
    *x == 0.0
}

/// A recipe and the parameter values a plan filled it with.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecipeUse {
    pub recipe: crate::recipe::Recipe,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub params: std::collections::BTreeMap<String, String>,
}

impl ReelProject {
    /// Where the project file for a render at `output` lives:
    /// `reel.mp4` → `reel.eidetic.json`, always side by side.
    pub fn path_for(output: &Path) -> PathBuf {
        output.with_extension("eidetic.json")
    }

    pub fn total_secs(&self) -> f64 {
        reel::total_secs(&self.slots)
    }

    /// Load a project from a path the operator chose (the CLI). A project
    /// without an id gets a fresh one, which the next save records and the
    /// next render or export carries.
    pub fn load(path: &Path) -> Result<Self> {
        let bytes = std::fs::read(path)
            .with_context(|| format!("failed to read project file {}", path.display()))?;
        Self::parse_adopted(path, &bytes)
    }

    /// [`parse`](Self::parse) as [`load`](Self::load) reads a file: a
    /// project without an id gets a fresh one.
    pub(crate) fn parse_adopted(path: &Path, bytes: &[u8]) -> Result<Self> {
        let mut project = Self::parse(path, bytes)?;
        project.id.get_or_insert_with(ProjectId::generate);
        Ok(project)
    }

    /// The project's id, or how to adopt a project that has none. `tool`
    /// is the MCP tool that needs it, named in the refusal.
    pub fn require_id(&self, project_path: &Path, tool: &str) -> Result<ProjectId> {
        self.id.ok_or_else(|| {
            let p = project_path.display();
            let adopt = serde_json::json!({ "project": project_path, "ops": [] });
            anyhow::anyhow!(
                "{p} has no project id (it was planned before Eidetic tracked which files \
                 it wrote); nothing was written. Adopt it by calling edit_reel with {adopt}, \
                 then call {tool} again. Files an earlier version already rendered or \
                 exported for it cannot be proved to be its own and stay protected: ask the \
                 user to move them aside, or to re-render the full reel with \
                 `eidetic reel edit {p}` (add `--export otio` for the .otio), which marks \
                 them as this project's"
            )
        })
    }

    /// Load a project from a path nobody vetted (an MCP agent's): a regular
    /// file of at most [`MAX_PROJECT_BYTES`], read off the async executor
    /// within [`LOAD_TIMEOUT`], whose numbers then pass
    /// [`validate`](Self::validate). A read stuck in the kernel (a dead
    /// network mount) cannot be cancelled, but it no longer holds the
    /// server: the call fails and the blocked thread is abandoned.
    pub async fn load_untrusted(path: &Path) -> Result<Self> {
        let owned = path.to_path_buf();
        let load = tokio::task::spawn_blocking(move || Self::load_bounded(&owned));
        let proj = tokio::time::timeout(LOAD_TIMEOUT, load)
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "reading {} took longer than {}s; is it on a reachable disk?",
                    path.display(),
                    LOAD_TIMEOUT.as_secs()
                )
            })?
            .context("project reader panicked")??;
        proj.validate().map_err(|e| {
            anyhow::anyhow!("{} is out of range: {e:#}; {REPAIR_HINT}", path.display())
        })?;
        // render replaces the output, so a project nobody vetted may only
        // name the kind of file create_reel would have written.
        ensure_mp4(&proj.output)
            .with_context(|| format!("{} cannot be rendered through MCP", path.display()))?;
        Ok(proj)
    }

    /// Refuses anything but a regular file (a FIFO would block the read
    /// forever, a device would never end) and reads at most
    /// [`MAX_PROJECT_BYTES`], so a hostile or mistaken path costs a bounded
    /// allocation.
    fn load_bounded(path: &Path) -> Result<Self> {
        let bytes = read_bounded(path, MAX_PROJECT_BYTES, "reel project file")?;
        Self::parse(path, &bytes)
    }

    /// Refuse a project whose numbers no render could use: slot count,
    /// frame size and style, every slot's span and joint, and the total
    /// length. Pure arithmetic, so it runs before any ffmpeg or write.
    /// Sources, audio and the output path are not checked here; the
    /// preview sheet checks sources against the library itself.
    pub fn validate(&self) -> Result<()> {
        use anyhow::ensure;
        let count = self.slots.len();
        ensure!(count > 0, "the project has no slots");
        ensure!(
            count <= MAX_SLOTS,
            "the project has {count} slots; at most {MAX_SLOTS}"
        );
        let sides = MIN_SIDE..=MAX_SIDE;
        ensure!(
            sides.contains(&self.width) && sides.contains(&self.height),
            "project frame {}x{} is outside {MIN_SIDE}..{MAX_SIDE} px per side",
            self.width,
            self.height
        );
        reel::Fit::parse(&self.frame, self.height > self.width)?;
        ensure!(
            self.audio_start.is_finite() && self.audio_start >= 0.0,
            "the project's music starts at {}s; it must be 0 or later",
            self.audio_start
        );
        for (i, s) in self.slots.iter().enumerate() {
            let n = i + 1;
            ensure!(
                s.duration.is_finite() && s.duration > 0.0,
                "slot {n} has an unusable duration ({})",
                s.duration
            );
            ensure!(
                s.start.is_finite() && s.start >= 0.0,
                "slot {n} has an unusable start ({})",
                s.start
            );
            ensure!(
                matches!(s.rotate, 0 | 90 | 180 | 270),
                "slot {n} turns {}°; rotations are 0, 90, 180 or 270",
                s.rotate
            );
            if let Some(note) = s.sideways {
                ensure!(
                    matches!(note.turn_cw, 90 | 180 | 270)
                        && (!note.applied || s.rotate == note.turn_cw),
                    "slot {n}'s sideways note (turn {}°, applied {}) does not match its rotation {}°",
                    note.turn_cw,
                    note.applied,
                    s.rotate
                );
            }
            let t = s.transition_in.secs();
            ensure!(
                (0.0..=reel::MAX_TRANSITION_SECS).contains(&t),
                "slot {n}'s transition lasts {t}s; transitions are 0..{}s",
                reel::MAX_TRANSITION_SECS
            );
            if let reel::Transition::Flash { strength, fade } = s.transition_in
                && let Some(why) = eidetic_render::compose::flash_refusal(strength, fade)
            {
                anyhow::bail!("slot {n}'s transition: {why}");
            }
        }
        // Also catches a sum that overflowed to infinity.
        let total = self.total_secs();
        ensure!(
            total <= MAX_REEL_SECS,
            "the reel runs {total}s; at most {MAX_REEL_SECS}s"
        );
        effects::check(&self.effects, &reel::effect_spans(&self.slots))?;
        Ok(())
    }

    /// Read a project from its file's `bytes`; `path` names it in errors.
    pub(crate) fn parse(path: &Path, bytes: &[u8]) -> Result<Self> {
        // The version first, so a newer file is called newer even when its
        // schema (a new effect kind, say) would not parse here.
        #[derive(Deserialize)]
        struct Header {
            version: u32,
        }
        if let Ok(Header { version }) = serde_json::from_slice(bytes) {
            anyhow::ensure!(
                version <= VERSION,
                "{} is a version {version} project; this build reads up to {VERSION}",
                path.display(),
            );
        }
        let project: Self = serde_json::from_slice(bytes).map_err(|e| match bad_effect(bytes) {
            Some((n, why)) => anyhow::anyhow!(
                "{} holds an effect this build refuses (effect {n}: {why}); fix or delete \
                     it in the file by hand",
                path.display()
            ),
            None => anyhow::Error::new(e)
                .context(format!("{} is not a reel project file", path.display())),
        })?;
        // A hand-edited scope is refused here, so no edit re-saves it.
        project
            .scope
            .check("scope.")
            .with_context(|| format!("{} holds an unusable scope", path.display()))?;
        Ok(project)
    }

    /// Atomically replace the project using a complete, synced sibling file.
    /// Editing decisions cannot be regenerated, so failures before replacement
    /// must leave the previous project intact. Existing handles and hard links
    /// keep reading the old file rather than observing an in-place truncation.
    ///
    /// The parent directory is not synced: this protects against interrupted
    /// writes, but does not guarantee persistence of the rename after power loss.
    ///
    /// Returns the bytes written.
    pub fn save(&self, path: &Path) -> Result<Vec<u8>> {
        let mut value = serde_json::to_value(self).context("serialize project")?;
        let flash = self
            .slots
            .iter()
            .any(|s| matches!(s.transition_in, reel::Transition::Flash { .. }));
        let version = self
            .effects
            .iter()
            .map(|u| format_for(u.effect.kind()))
            .chain(flash.then_some(FLASH_FORMAT))
            .max()
            .unwrap_or(if self.audio_start != 0.0 { 2 } else { 1 });
        value["version"] = serde_json::json!(version);
        let json = serde_json::to_vec_pretty(&value).context("serialize project")?;
        write_atomically(path, &json, ".eidetic-project-", "project file", false)?;
        Ok(json)
    }

    /// A fresh project for a just-planned reel. Relative paths are made
    /// absolute so the file re-renders from any working directory.
    pub fn new(
        prompt: String,
        (width, height): (u32, u32),
        frame: String,
        audio: Option<PathBuf>,
        grid: Option<BeatGrid>,
        output: &Path,
        slots: Vec<Slot>,
    ) -> Self {
        let now = Utc::now();
        ReelProject {
            version: 1,
            id: Some(ProjectId::generate()),
            created: now,
            modified: now,
            prompt,
            width,
            height,
            frame,
            audio: audio.map(|a| absolute(&a)),
            audio_start: 0.0,
            look: reel::Look::Natural,
            grid,
            output: absolute(output),
            slots,
            effects: Vec::new(),
            recipe: None,
            scope: Scope::default(),
        }
    }

    /// Print the cut list the way the reel command does — the shared
    /// vocabulary between renders, edits and (later) agent output.
    pub fn print_cut_list(&self) {
        println!(
            "Cut list for {:?} ({:.1}s from {} segment(s)):",
            self.prompt,
            self.total_secs(),
            self.slots.len()
        );
        if !self.scope.is_empty() {
            println!("Scope: {}", self.scope);
        }
        // An invalid frame style marks nothing; rendering names the error.
        let fit = reel::Fit::parse(&self.frame, self.height > self.width).ok();
        for (i, slot) in self.slots.iter().enumerate() {
            let mut marks = match reel::similar_to(&self.slots, i) {
                Some(v) if !v.is_empty() => {
                    let v: Vec<String> = v.iter().map(usize::to_string).collect();
                    format!(" [similar to {}]", v.join(", "))
                }
                _ => String::new(),
            };
            if let Some(mark) =
                fit.and_then(|f| reel::fill_mark(slot, f, (self.width, self.height)))
            {
                marks.push_str(&format!(" [{mark}]"));
            }
            println!("  {:>2}. {}{marks}", i + 1, slot.describe());
        }
        if self.effects.is_empty() {
            return;
        }
        println!("Effects:");
        for (k, u) in self.effects.iter().enumerate() {
            let (start, end) = self.effect_span(u);
            println!(
                "  {:>2}. {} over slots {}-{} ({start:.1}–{end:.1}s): {}",
                k + 1,
                u.effect.kind(),
                u.first,
                u.last,
                u.effect.describe()
            );
        }
    }

    /// Where an effect use starts and ends on the reel, in seconds (a range
    /// past the cut list is cut short rather than trusted).
    pub fn effect_span(&self, u: &EffectUse) -> (f64, f64) {
        let n = self.slots.len();
        let first = u.first.saturating_sub(1).min(n);
        let last = u.last.clamp(first, n);
        let start = reel::total_secs(&self.slots[..first]);
        (start, start + reel::total_secs(&self.slots[first..last]))
    }
}

/// The first effect in a project file's JSON that does not parse, with why:
/// what makes a project unreadable once its other fields are fine.
fn bad_effect(bytes: &[u8]) -> Option<(usize, String)> {
    let v: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    v.get("effects")?
        .as_array()?
        .iter()
        .enumerate()
        .find_map(|(k, e)| {
            serde_json::from_value::<EffectUse>(e.clone())
                .err()
                .map(|why| (k + 1, why.to_string()))
        })
}

fn absolute(p: &Path) -> PathBuf {
    std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf())
}

/// The directory `path` lives in, for staging a temp file beside it — the
/// rename has to stay on one filesystem. A bare filename like
/// `reel.eidetic.json` has an empty parent, which means the current
/// directory.
pub(crate) fn parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    }
}

/// Replace `path` with `bytes` through a complete, synced sibling temp file
/// named `<prefix>…`, renamed into place: a failure before the rename leaves
/// the old file intact and no temp file behind, and a link at `path` is
/// replaced rather than written through. `what` names the file in errors.
///
/// The temp file is created owner-only; `shared` creates it with the
/// permissions a plain write would give it (0666 less the umask) instead,
/// for files other programs open.
pub(crate) fn write_atomically(
    path: &Path,
    bytes: &[u8],
    prefix: &str,
    what: &str,
    shared: bool,
) -> Result<()> {
    use std::io::Write;

    let mut builder = tempfile::Builder::new();
    builder.prefix(prefix).suffix(".tmp");
    #[cfg(unix)]
    if shared {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o666));
    }
    #[cfg(not(unix))]
    let _ = shared;
    let mut tmp = builder
        .tempfile_in(parent_dir(path))
        .with_context(|| format!("failed to create a temp file next to {}", path.display()))?;
    // NamedTempFile removes itself on drop, so every early return below
    // leaves the destination alone and no litter in the directory.
    tmp.write_all(bytes)
        .and_then(|()| tmp.flush())
        .and_then(|()| tmp.as_file().sync_all())
        .with_context(|| format!("failed to write {what} {}", path.display()))?;
    tmp.persist(path)
        .map_err(|e| e.error)
        .with_context(|| format!("failed to replace {what} {}", path.display()))?;
    Ok(())
}

/// Read a regular file of at most `max` bytes. Anything else is refused
/// before it is opened (a FIFO would block the read forever, a device would
/// never end), so a hostile or mistaken path costs a bounded allocation.
/// `what` names the expected file in errors.
pub(crate) fn read_bounded(path: &Path, max: u64, what: &str) -> Result<Vec<u8>> {
    use std::io::Read;
    let not_a_file = || anyhow::anyhow!("{} is not a regular file; pass a {what}", path.display());
    // Checked before opening: opening a FIFO for reading blocks until a
    // writer appears. Re-checked on the handle in case the path was swapped
    // in between.
    let meta = std::fs::metadata(path)
        .with_context(|| format!("failed to read {what} {}", path.display()))?;
    anyhow::ensure!(meta.is_file(), not_a_file());
    let file = std::fs::File::open(path)
        .with_context(|| format!("failed to read {what} {}", path.display()))?;
    anyhow::ensure!(file.metadata()?.is_file(), not_a_file());
    let mut bytes = Vec::new();
    file.take(max + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("failed to read {what} {}", path.display()))?;
    anyhow::ensure!(
        bytes.len() as u64 <= max,
        "{} is larger than {max} bytes; that is not a {what}",
        path.display()
    );
    Ok(bytes)
}

// ---------------------------------------------------------------------------
// Output ownership at MCP write boundaries (ADR-0012, output ownership).
// ---------------------------------------------------------------------------

/// What a write may find at its destination and still go ahead.
#[derive(Clone, Copy)]
pub(crate) enum Claim<'a> {
    /// create_reel's claims: nothing may exist there yet. `remedy` finishes
    /// the refusal when something does.
    New { remedy: &'a str },
    /// A full render (`preview: false`) or preview of the project file at
    /// `project`: an existing mp4 must carry `id` as its comment tag.
    Render {
        id: ProjectId,
        project: &'a Path,
        preview: bool,
    },
    /// The OTIO export of the project at `project`: an existing timeline
    /// must carry `id` in its metadata.
    Otio { id: ProjectId, project: &'a Path },
    /// The project file, saved back where it was loaded: it must still hold
    /// `loaded` (the project as the call read it, as a JSON value), so an
    /// edit never saves over another project or over someone else's save.
    ProjectFile { loaded: &'a serde_json::Value },
}

/// Whether an MCP tool may write `dest`. Refused, without following or
/// touching anything:
///
/// - a path with a `..` component;
/// - a destination that is a symbolic link, or under a directory that is
///   one, or whose directory does not exist;
/// - anything whose directory resolves inside `library_dir`: MCP tools
///   never write into the library, even over a file they could prove;
/// - an existing non-regular file, and an existing regular file `claim`
///   does not prove is this project's.
///
/// Blocking (filesystem calls, and ffprobe for an existing render), so
/// async callers run it on a blocking thread. Every refusal names the path
/// and what the agent can do. This keeps a project's write manifest off
/// unrelated files; it does not confine the server.
pub(crate) fn check_destination(dest: &Path, library_dir: &Path, claim: Claim<'_>) -> Result<()> {
    use std::io::ErrorKind::NotFound;
    let dest = std::path::absolute(dest)
        .with_context(|| format!("cannot resolve {}; nothing was written", dest.display()))?;
    let shown = dest.display();
    anyhow::ensure!(
        !dest
            .components()
            .any(|c| c == std::path::Component::ParentDir),
        "{shown} contains `..`; MCP tools write only to paths without it; nothing was \
         written. Pass the path without `..`"
    );
    let parent = dest
        .parent()
        .with_context(|| format!("{shown} is not a file path; nothing was written"))?;

    // The destination and every directory above it, nearest first, each
    // inspected without following it.
    let mut existing = None;
    for (depth, at) in dest.ancestors().enumerate() {
        match std::fs::symlink_metadata(at) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let real = std::fs::canonicalize(&dest)
                    .or_else(|_| std::fs::canonicalize(parent))
                    .map(|p| format!(" (it resolves to {})", p.display()))
                    .unwrap_or_default();
                anyhow::bail!(
                    "{shown}: {} is a symbolic link{real}; MCP tools never write through \
                     links, nothing was written. Use a path in a real directory, or ask the \
                     user",
                    at.display()
                );
            }
            Ok(meta) if depth == 0 => existing = Some(meta),
            Ok(_) => {}
            Err(e) if e.kind() == NotFound && depth == 0 => {}
            Err(e) if e.kind() == NotFound && depth == 1 => anyhow::bail!(
                "{shown}: the directory {} does not exist; nothing was written. Use an \
                 output in an existing directory",
                at.display()
            ),
            Err(e) => {
                return Err(e).with_context(|| {
                    format!(
                        "cannot inspect {}; nothing was written to {shown}",
                        at.display()
                    )
                });
            }
        }
    }

    // A library that does not exist yet cannot contain an existing parent.
    match std::fs::canonicalize(library_dir) {
        Ok(lib) => {
            let real_parent = std::fs::canonicalize(parent).with_context(|| {
                format!("cannot resolve {}; nothing was written", parent.display())
            })?;
            anyhow::ensure!(
                !real_parent.starts_with(&lib),
                "{shown} is inside the library directory {}; MCP tools never write into \
                 the library, nothing was written. Plan the reel with create_reel and an \
                 output outside the library, or ask the user to render it with `eidetic \
                 reel`",
                lib.display()
            );
        }
        Err(e) if e.kind() == NotFound => {}
        Err(e) => {
            return Err(e).with_context(|| {
                format!(
                    "cannot resolve the library directory {}; nothing was written to {shown}",
                    library_dir.display()
                )
            });
        }
    }

    let Some(meta) = existing else {
        return Ok(());
    };
    anyhow::ensure!(
        meta.is_file(),
        "{shown} exists and is not a regular file; nothing was written. Use another output, \
         or ask the user"
    );
    let not_ours = |id: ProjectId, hint: String| {
        anyhow::anyhow!(
            "{shown} already exists and was not written by Eidetic for this project ({id}); \
             nothing was written. Ask the user to move or delete it, or plan a new reel with \
             create_reel and a different output.{hint}"
        )
    };
    match claim {
        Claim::New { remedy } => anyhow::bail!("{shown} already exists; {remedy}"),
        Claim::Render {
            id,
            project,
            preview,
        } => {
            if !render_carries(&dest, id)? {
                let hint = if preview {
                    " If it is an older preview of this project, it is safe to delete.".into()
                } else {
                    format!(
                        " If it is this project's render from before Eidetic marked its \
                         renders, the user can re-render it with `eidetic reel edit {}`.",
                        project.display()
                    )
                };
                return Err(not_ours(id, hint));
            }
        }
        Claim::Otio { id, project } => {
            if !crate::otio::carries(&dest, id) {
                return Err(not_ours(
                    id,
                    format!(
                        " If it is this project's export from before Eidetic marked its \
                         exports, the user can re-export it with `eidetic reel edit {} \
                         --export otio --dry-run`.",
                        project.display()
                    ),
                ));
            }
        }
        Claim::ProjectFile { loaded } => {
            let same = read_bounded(&dest, MAX_PROJECT_BYTES, "reel project file")
                .and_then(|bytes| ReelProject::parse(&dest, &bytes))
                .and_then(|p| serde_json::to_value(p).context("serialize the project"))
                .is_ok_and(|p| p == *loaded);
            anyhow::ensure!(
                same,
                "{shown} is no longer the project this call loaded; nothing was saved. Call \
                 edit_reel again on the file as it is now"
            );
        }
    }
    Ok(())
}

/// Whether the mp4 at `path` carries `id` as its comment tag. The mov
/// demuxer is forced so that a playlist or concat list disguised as an mp4
/// cannot make ffprobe open other files or URLs.
fn render_carries(path: &Path, id: ProjectId) -> Result<bool> {
    let ffprobe = eidetic_ingest::video::ffprobe().with_context(|| {
        format!(
            "{} already exists, and proving it is this project's render needs ffprobe; \
             nothing was written. Install ffprobe (it ships with ffmpeg) or set \
             EIDETIC_FFPROBE_PATH, or ask the user to move the file aside",
            path.display()
        )
    })?;
    let probe = eidetic_ingest::subprocess::run(
        std::process::Command::new(ffprobe)
            .args(["-v", "error", "-f", "mov"])
            .args(["-show_entries", "format_tags=comment"])
            .args(["-of", "default=noprint_wrappers=1:nokey=1"])
            .arg(path),
        path,
        OWNERSHIP_PROBE_DEADLINE,
    );
    match probe {
        Ok(out) => Ok(String::from_utf8_lossy(&out.stdout).trim() == id.render_tag()),
        // Not an mp4 ffprobe can read: not one of this project's renders.
        Err(eidetic_ingest::Error::SubprocessFailed { .. }) => Ok(false),
        // A probe that hangs or cannot run proves nothing; refuse the write.
        Err(e) => Err(e).with_context(|| {
            format!(
                "{} already exists and could not be checked as this project's render; \
                 nothing was written",
                path.display()
            )
        }),
    }
}

/// Reading one tag from a local file; far past any real probe.
const OWNERSHIP_PROBE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);

// ---------------------------------------------------------------------------
// Beat tracking backend selection (docs/beat-tracking.md).
// ---------------------------------------------------------------------------

/// Which tracker `EIDETIC_BEAT_TRACKER` asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackerChoice {
    /// Ellis only; no model is ever touched.
    Ellis,
    /// The default: Beat This when this build has it *and* its model is
    /// already cached and verifies; otherwise Ellis, with the reason kept
    /// on the grid. Never downloads.
    Auto,
    /// Beat This, downloading the pinned model on first use. Any failure is
    /// an error — the user asked for inferred bars, so heuristic ones are
    /// not substituted.
    BeatThis,
}

impl TrackerChoice {
    pub fn from_env() -> Result<Self> {
        Self::parse(std::env::var("EIDETIC_BEAT_TRACKER").ok().as_deref())
    }

    /// Unknown values fail loudly (the `EIDETIC_ACCELERATOR` rule): a typo
    /// must not silently mean "Ellis".
    fn parse(v: Option<&str>) -> Result<Self> {
        match v.map(str::trim) {
            None | Some("") | Some("auto") => Ok(Self::Auto),
            Some("ellis") => Ok(Self::Ellis),
            Some("beat-this") => Ok(Self::BeatThis),
            Some(other) => anyhow::bail!(
                "EIDETIC_BEAT_TRACKER={other:?} is not one of: auto, ellis, beat-this"
            ),
        }
    }
}

/// Beat grid for `track` (whose 16 kHz decode is `pcm`) from the chosen
/// backend. `None` means no stable tempo. Blocking; run off the runtime.
pub fn detect_beats(
    choice: TrackerChoice,
    track: &Path,
    pcm: &[f32],
    models_dir: &Path,
) -> Result<Option<BeatGrid>> {
    use eidetic_ingest::beats::track_beats;
    match choice {
        TrackerChoice::Ellis => Ok(track_beats(pcm)),
        // Without the feature there is nothing to try: plain Ellis, and no
        // "fallback" note on every grid for a backend that was never built.
        TrackerChoice::Auto if !cfg!(feature = "downbeats") => Ok(track_beats(pcm)),
        TrackerChoice::Auto => match infer_beats(track, pcm, models_dir, false) {
            Ok(grid) => Ok(grid),
            Err(e) => {
                let reason = format!("{e:#}");
                eprintln!("Beat This unavailable ({reason}); using the Ellis tracker");
                Ok(track_beats(pcm).map(|mut g| {
                    g.fallback = Some(reason);
                    g
                }))
            }
        },
        TrackerChoice::BeatThis => infer_beats(track, pcm, models_dir, true).context(
            "EIDETIC_BEAT_TRACKER=beat-this failed (set it to auto or ellis to fall back)",
        ),
    }
}

#[cfg(feature = "downbeats")]
fn infer_beats(
    track: &Path,
    pcm: &[f32],
    models_dir: &Path,
    download: bool,
) -> Result<Option<BeatGrid>> {
    use eidetic_ml::downbeats::{self, BeatThisTracker, Fetch};
    let fetch = if download {
        Fetch::Download
    } else {
        Fetch::CachedOnly
    };
    let mut tracker = BeatThisTracker::load(models_dir, fetch)?;
    let pcm22 = eidetic_ingest::video::extract_audio_pcm_at(track, downbeats::SAMPLE_RATE)
        .context("failed to decode the audio track for Beat This")?
        .context("ffmpeg is required to decode audio")?;
    let out = tracker.analyze(&pcm22)?;
    Ok(BeatGrid::from_inferred(
        &out.beats,
        &out.downbeats,
        pcm,
        eidetic_ingest::beats::ModelProvenance {
            name: downbeats::MODEL_NAME.into(),
            revision: downbeats::REVISION.into(),
            sha256: downbeats::BEAT_MODEL_SHA256.into(),
        },
    ))
}

#[cfg(not(feature = "downbeats"))]
fn infer_beats(_: &Path, _: &[f32], _: &Path, _: bool) -> Result<Option<BeatGrid>> {
    anyhow::bail!("this build has no Beat This support; rebuild with --features downbeats")
}

// ---------------------------------------------------------------------------
// Generation: prompt → planned project(s). Shared by the CLI arm and the MCP
// create_reel tool, so NOTHING here may write to stdout — under `eidetic mcp`
// stdout is the protocol channel. Progress goes to stderr.
// ---------------------------------------------------------------------------

use eidetic_core::Config;
use eidetic_db::{AssetsRepo, SearchResult};

/// Everything `eidetic reel` (or an agent) specifies about a reel.
pub struct ReelSpec {
    /// The search prompt; a recipe's name when `recipe` is set.
    pub prompt: String,
    /// Plan from a recipe's sections instead of the one prompt.
    pub recipe: Option<RecipeUse>,
    /// Where the music starts in `audio`; None = choose automatically
    /// ([`reel::music_start`]).
    pub audio_start: Option<f64>,
    /// The grade; None = the recipe's look, else natural.
    pub look: Option<reel::Look>,
    pub duration: f64,
    pub output: PathBuf,
    /// The frame size the caller asked for; None = the recipe's
    /// orientation, else 1920x1080 ([`crate::recipe::frame_size`]).
    pub size: Option<(u32, u32)>,
    pub frame: String,
    pub audio: Option<PathBuf>,
    pub min_sharpness: f64,
    pub variations: u32,
    /// The engine the reel will render with: a recipe's effects are placed
    /// only when it can draw them.
    pub engine: reel::Engine,
    /// Limits every search the plan makes; saved in the project.
    pub scope: Scope,
}

impl ReelSpec {
    /// The render output of every project [`plan_projects`] makes for this
    /// spec: the output itself, or `<output>.vN.mp4` per variation.
    pub fn outputs(&self) -> Vec<PathBuf> {
        if self.variations <= 1 {
            return vec![self.output.clone()];
        }
        (1..=self.variations)
            .map(|v| self.output.with_extension(format!("v{v}.mp4")))
            .collect()
    }
}

/// A music (or narration) track decoded and beat-tracked: its beat grid
/// (None = no stable tempo), the reel length it allows (the wanted duration,
/// capped at the track's), and the samples, shared for transcription.
struct TrackAnalysis {
    grid: Option<eidetic_ingest::beats::BeatGrid>,
    total: f64,
    pcm: std::sync::Arc<Vec<f32>>,
    /// Where in the track the reel starts; the grid and `pcm` start there.
    start: f64,
}

/// `start`: where the reel's music starts in the track; None = choose with
/// [`reel::music_start`] (0 for a track without a stable tempo).
async fn analyze_track(
    track: &Path,
    duration: f64,
    start: Option<f64>,
    config: &Config,
) -> Result<TrackAnalysis> {
    anyhow::ensure!(track.exists(), "audio file not found: {}", track.display());
    let track_clone = track.to_path_buf();
    let pcm =
        tokio::task::spawn_blocking(move || eidetic_ingest::video::extract_audio_pcm(&track_clone))
            .await
            .context("audio thread panicked")?
            .context("failed to decode the audio track")?
            .ok_or_else(|| anyhow::anyhow!("ffmpeg is required for audio-driven reels"))?;
    let audio_len = pcm.len() as f64 / eidetic_ingest::beats::SAMPLE_RATE;
    // Beat tracking and transcription read the same samples; share them.
    let pcm = std::sync::Arc::new(pcm);
    let pcm_for_beats = std::sync::Arc::clone(&pcm);
    let (track_for_beats, models_dir) = (track.to_path_buf(), config.paths.models_cache.clone());
    let grid = tokio::task::spawn_blocking(move || {
        detect_beats(
            TrackerChoice::from_env()?,
            &track_for_beats,
            &pcm_for_beats,
            &models_dir,
        )
    })
    .await
    .context("beat thread panicked")??;
    if let Some(g) = &grid {
        eprintln!(
            "Beat grid: {:.1} BPM, {} beats, {} {} bar(s), {} high-energy section(s)",
            g.bpm,
            g.beats.len(),
            g.downbeats.len(),
            if g.downbeats_inferred() {
                "inferred"
            } else {
                "heuristic"
            },
            g.high_energy.len()
        );
    }
    let start = match start {
        Some(s) => {
            anyhow::ensure!(
                s.is_finite() && s >= 0.0 && s < audio_len - 1.0,
                "the music start {s}s is outside the {audio_len:.1}s track"
            );
            s
        }
        None => match &grid {
            Some(g) => {
                let s = reel::music_start(g, duration.min(audio_len), audio_len);
                if s > 0.0 {
                    let substantial = reel::substantial_drop(duration.min(audio_len));
                    let drop = g
                        .starting_at(s)
                        .high_energy
                        .iter()
                        .find(|(a, b)| b - a >= substantial)
                        .map_or(0.0, |(a, _)| *a);
                    eprintln!(
                        "Music starts {s:.1}s into the track, so its drop lands {drop:.1}s into \
                         the reel (--audio-start 0 starts at the top)."
                    );
                }
                s
            }
            None => 0.0,
        },
    };
    let pcm = if start > 0.0 {
        let from = ((start * eidetic_ingest::beats::SAMPLE_RATE) as usize).min(pcm.len());
        std::sync::Arc::new(pcm[from..].to_vec())
    } else {
        pcm
    };
    Ok(TrackAnalysis {
        grid: grid.map(|g| if start > 0.0 { g.starting_at(start) } else { g }),
        total: duration.min(audio_len - start),
        pcm,
        start,
    })
}

/// Plan project(s) for a spec — search, gate, beat/voiceover analysis, shot
/// assignment — without rendering anything. One project normally; several
/// with variations (rotated shot pools, cycled joint styles), named
/// `<output>.vN.mp4`. Each comes with its plan notes: that a size given
/// overrode the recipe's orientation, how many slots still do not fill the
/// frame (see [`reel::fill_note`]), and where each effect a recipe asked
/// for went or why it was not placed. Every search runs within
/// `spec.scope`, and the queries are embedded by `embed`. Assets whose
/// original is offline, and assets the local screen flagged private, are
/// never planned ([`OfflineGate`]); how many offline ones were left out is
/// a note, and both counts are part of the error when a plan comes up
/// short. Junk-flagged and low-scored shots are placed last
/// ([`reel::pick`]).
pub async fn plan_projects(
    spec: &ReelSpec,
    config: &Config,
    embed: &TextEmbedder,
) -> Result<Vec<(ReelProject, Vec<String>)>> {
    let repo = AssetsRepo::new(
        eidetic_db::connect(config)
            .await
            .context("failed to connect to database")?,
    );
    // Before the model loads: a library embedded by another model would
    // otherwise download it just to be told to re-embed.
    repo.check_model(eidetic_ml::active_model()?.0).await?;
    require_in_scope(&repo, &spec.scope, "nothing was planned").await?;
    let mut gate = OfflineGate::new(&repo).await?;
    let mut planned = match &spec.recipe {
        Some(recipe) => plan_recipe(spec, recipe, config, repo, embed, &mut gate).await?,
        None => plan_prompt(spec, config, repo, embed, &mut gate).await?,
    };
    if let Some(note) = gate.note() {
        for (_, notes) in &mut planned {
            notes.push(note.clone());
        }
    }
    Ok(planned)
}

/// [`plan_projects`] for a prompt (no recipe).
async fn plan_prompt(
    spec: &ReelSpec,
    config: &Config,
    repo: AssetsRepo,
    embed: &TextEmbedder,
    gate: &mut OfflineGate,
) -> Result<Vec<(ReelProject, Vec<String>)>> {
    let (size, _) = crate::recipe::frame_size(None, spec.size);
    let within = spec.scope.within();
    let (model_id, embs) = embed_texts(embed, vec![spec.prompt.clone()])
        .await?
        .context("text embedding failed")?;
    // One text, so one vector.
    let query_emb = embs.concat();

    let filters = gate.filters(spec.scope.filters(None, None));
    let results = gate
        .search(
            &repo,
            &spec.prompt,
            query_emb.as_slice(),
            model_id,
            reel::candidate_pool(spec.duration),
            &filters,
        )
        .await
        .context("search failed")?;

    // The quality floor (goals-v0.8.md phase 0) for shots picked blind:
    // soft frames are dropped and clipped ones deferred. If the gate would
    // empty the pool entirely, a soft reel beats no reel — keep the ungated
    // list.
    let (results, clipped) = if spec.min_sharpness > 0.0 {
        let library_dir = config.paths.library_dir.clone();
        let floor = spec.min_sharpness;
        tokio::task::spawn_blocking(move || {
            let (gated, clipped) = reel::quality_pass(&results, &library_dir, floor);
            if gated.is_empty() && !results.is_empty() {
                eprintln!("sharpness gate would drop every candidate; keeping them all");
                (results, clipped)
            } else {
                (gated, clipped)
            }
        })
        .await
        .context("sharpness thread panicked")?
    } else {
        (results, Vec::new())
    };

    let mut scenes = fetch_scenes(&repo, &results).await?;
    let mut signals = load_signals(&repo, model_id, &result_keys(&results)).await?;
    for (at, c) in clipped {
        signals.set_clipped(at, c);
    }
    load_origins(&repo, &mut signals, results.iter().map(|r| r.id)).await?;

    // With audio: detect beats and sync cuts to them; the reel runs at most
    // as long as the track. A track with no stable tempo falls back to
    // voiceover mode (speech builds) or fixed windows.
    let mut grid = None;
    #[allow(unused_mut)]
    let mut voiceover_segments: Option<Vec<(f64, f64, String)>> = None;
    let mut total = spec.duration;
    let mut audio_start = 0.0;
    if let Some(track) = &spec.audio {
        let analysis = analyze_track(track, spec.duration, spec.audio_start, config).await?;
        total = analysis.total;
        grid = analysis.grid;
        audio_start = analysis.start;
        #[allow(unused_variables)]
        let pcm = analysis.pcm;
        match &grid {
            Some(_) => {}
            None => {
                // Not music — maybe narration. With a speech build, Whisper
                // decides: spoken words drive the shot list (voiceover
                // mode); otherwise fixed-length cuts.
                #[cfg(feature = "speech")]
                {
                    let models_dir = config.paths.models_cache.clone();
                    let segments = tokio::task::spawn_blocking(move || -> eidetic_ml::Result<_> {
                        let t = eidetic_ml::speech::SpeechTranscriber::load(&models_dir)?;
                        t.transcribe(&pcm)
                    })
                    .await
                    .context("transcription thread panicked")?
                    .context("failed to transcribe the audio track")?;
                    if segments.is_empty() {
                        eprintln!(
                            "No stable tempo and no speech in {}; using fixed-length cuts.",
                            track.display()
                        );
                    } else {
                        eprintln!(
                            "Voiceover mode: {} spoken segment(s) drive the shot list",
                            segments.len()
                        );
                        voiceover_segments = Some(
                            segments
                                .into_iter()
                                .map(|s| (s.start_secs, s.end_secs, s.text))
                                .collect::<Vec<_>>(),
                        );
                    }
                }
                #[cfg(not(feature = "speech"))]
                {
                    let _unused = pcm;
                    eprintln!(
                        "No stable tempo found in {} (voiceover mode needs a \
                         --features speech build); using fixed-length cuts.",
                        track.display()
                    );
                }
            }
        }
    }
    anyhow::ensure!(
        total >= reel::MIN_SLOT_SECS,
        "a {total:.1}s reel has no room for a shot"
    );

    let mut focus = framing_focus(config, &repo, &results).await?;
    // Beat-synced plans frame slots by their faces; the unsynced plan does
    // not. Voiceover chooses without these signals.
    let fit = reel::Fit::parse(&spec.frame, size.1 > size.0)?;
    let sizes = picture_sizes(&repo, &results, &config.paths.library_dir).await?;
    signals.judge_fill(
        &results,
        &sizes,
        fit,
        size,
        grid.is_some().then_some(&focus),
    );

    // Voiceover: each spoken span becomes a search, and its best
    // un-recently-used hit long enough for it becomes the span's shot. A
    // span with none is held by the shot before or carried into the next
    // (reel::place_span), so one shot may cover several spans.
    let mut voiceover_pairs: Option<Vec<(f64, SearchResult)>> = None;
    let mut voiceover_short = 0;
    if let Some(segments) = &voiceover_segments {
        let spans = reel::speech_spans(segments, 2.5, 8.0, total);
        let texts: Vec<String> = spans.iter().map(|s| s.2.clone()).collect();
        let (model_id, embs) = embed_texts(embed, texts)
            .await?
            .context("failed to embed narration")?;
        let filters = gate.filters(spec.scope.filters(None, None));

        let mut pairs = Vec::with_capacity(spans.len());
        let mut prev: Option<eidetic_core::AssetId> = None;
        let mut span_signals = reel::Signals::for_model(model_id);
        let mut placed: Vec<reel::MomentRef> = Vec::new();
        let mut passed_over = std::collections::HashSet::new();
        // Seconds of narration no shot has covered yet (see reel::place_span).
        let mut carry = 0.0;
        for ((start, end, text), emb) in spans.iter().zip(&embs) {
            let hits = gate
                .search(&repo, text, emb, model_id, 5, &filters)
                .await
                .context("voiceover search failed")?;
            // Only this span's hits are new; placed moments are loaded.
            extend_signals(&repo, model_id, &mut span_signals, &result_keys(&hits)).await?;
            let need = carry + (end - start);
            let hit = choose_voiceover(&hits, prev, &placed, &span_signals, need);
            // The shot length aside, this one would have been chosen.
            if let Some(h) = choose_voiceover(&hits, prev, &placed, &span_signals, 0.0)
                && !reel::long_enough(h, need)
            {
                passed_over.insert(h.id);
            }
            if let Some(hit) = hit {
                prev = Some(hit.id);
                placed.push(reel::MomentRef::of_hit(hit));
            }
            carry = reel::place_span(&mut pairs, need, hit);
        }
        voiceover_short = passed_over
            .iter()
            .filter(|&&id| !pairs.iter().any(|(_, r)| r.id == id))
            .count();
        voiceover_pairs = Some(pairs);
    }

    // What a clip too short to use was too short for.
    let rule = if grid.is_some() || voiceover_pairs.is_some() {
        reel::FILLS_ITS_SLOT
    } else {
        reel::UNSYNCED_CUT
    };

    // --variations: N candidate cut lists — the shot pool rotated so each
    // opens differently, the joint style cycled. The human (or agent) picks;
    // the winner's project re-renders full-res.
    if spec.variations > 1 {
        anyhow::ensure!(
            voiceover_pairs.is_none(),
            "variations need music or silence; a voiceover shot list is \
             determined by the narration"
        );
        let strong = reel::strong_prefix(&results).to_vec();
        let mut projects = Vec::new();
        for (v, output) in (1..).zip(spec.outputs()) {
            let mut pool = strong.clone();
            if !pool.is_empty() {
                let k = reel::variation_offset(pool.len(), v - 1, spec.variations as usize);
                pool.rotate_left(k);
            }
            let cut = match &grid {
                Some(g) => reel::plan_synced(&pool, g, total, &scenes, &focus, &signals),
                None => reel::plan(&pool, total, &scenes, &signals),
            };
            let mut slots = cut.slots;
            reel::restyle(&mut slots, v - 1);
            finish_slots(&repo, model_id, &mut slots, &within).await?;
            if slots.is_empty() {
                return Err(empty_plan(
                    gate,
                    format!(
                        "nothing in the library matches {:?}{within} confidently enough for a reel",
                        spec.prompt
                    ),
                    cut.short_clips,
                    rule,
                ));
            }
            let mut project = ReelProject::new(
                spec.prompt.clone(),
                size,
                spec.frame.clone(),
                spec.audio.clone(),
                grid.clone(),
                &output,
                slots,
            );
            project.audio_start = audio_start;
            project.look = spec.look.unwrap_or_default();
            project.scope = spec.scope.clone();
            let mut notes: Vec<String> = reel::fill_note(&project.slots, fit, size)
                .into_iter()
                .collect();
            notes.extend(reel::deferral_note(&project.slots));
            notes.extend(cut_notes(
                &project.slots,
                cut.short_clips,
                rule,
                cut.spans_end,
                &within,
            ));
            projects.push((project, notes));
        }
        return Ok(projects);
    }

    // Voiceover and beat-synced reels are cut to spans; the silent plan
    // runs until the next shot would pass its target.
    let (mut slots, short_clips, spans_end) = match (&voiceover_pairs, &grid) {
        (Some(pairs), _) => {
            // Framing and scene data for the chosen shots (they may not
            // overlap the prompt's search results).
            let chosen: Vec<SearchResult> = pairs.iter().map(|(_, r)| r.clone()).collect();
            focus.extend(framing_focus(config, &repo, &chosen).await?);
            scenes.extend(fetch_scenes(&repo, &chosen).await?);
            let mut slots = reel::plan_assigned(pairs, &scenes, &focus);
            finish_slots(&repo, model_id, &mut slots, &within).await?;
            (slots, voiceover_short, Some(total))
        }
        (None, _) => {
            let cut = match &grid {
                Some(g) => reel::plan_synced(&results, g, total, &scenes, &focus, &signals),
                None => reel::plan(&results, total, &scenes, &signals),
            };
            (cut.slots, cut.short_clips, cut.spans_end)
        }
    };
    if voiceover_pairs.is_none() {
        finish_slots(&repo, model_id, &mut slots, &within).await?;
    }
    if slots.is_empty() {
        return Err(empty_plan(
            gate,
            format!(
                "nothing in the library matches {:?}{within} confidently enough for a reel",
                spec.prompt
            ),
            short_clips,
            rule,
        ));
    }

    let mut project = ReelProject::new(
        spec.prompt.clone(),
        size,
        spec.frame.clone(),
        spec.audio.clone(),
        grid,
        &spec.output,
        slots,
    );
    project.audio_start = audio_start;
    project.look = spec.look.unwrap_or_default();
    project.scope = spec.scope.clone();
    // Only the choosers that defer misfits, received footage and clipped
    // frames can say none was left to use.
    let mut notes = match voiceover_pairs {
        Some(_) => Vec::new(),
        None => reel::fill_note(&project.slots, fit, size)
            .into_iter()
            .chain(reel::deferral_note(&project.slots))
            .collect(),
    };
    notes.extend(cut_notes(
        &project.slots,
        short_clips,
        rule,
        spans_end,
        &within,
    ));
    Ok(vec![(project, notes)])
}

/// The notes a planned cut list adds: the clips left out for being too
/// short under `rule` ([`reel::short_clip_note`]), and for a reel cut to
/// spans ending at `spans_end`, how far short of them it ends.
fn cut_notes(
    slots: &[Slot],
    short_clips: usize,
    rule: &str,
    spans_end: Option<f64>,
    within: &str,
) -> Vec<String> {
    reel::short_clip_note(short_clips, rule)
        .into_iter()
        .chain(spans_end.and_then(|t| reel::short_reel_note(reel::total_secs(slots), t, within)))
        .collect()
}

/// The error for a plan that came up empty: `message`, with the clips left
/// out for being too short and the offline assets the gate held back.
fn empty_plan(
    gate: &OfflineGate,
    message: String,
    short_clips: usize,
    rule: &str,
) -> anyhow::Error {
    gate.short(match reel::short_clip_note(short_clips, rule) {
        Some(note) => format!("{message}; {note}"),
        None => message,
    })
}

/// Why a plan for `engine` places no effects, or None when it may: the
/// ffmpeg engine draws none, and the others need the effects engine
/// installed under `cache_dir` (a filesystem check, nothing loads).
pub fn effects_off(engine: reel::Engine, cache_dir: &Path) -> Option<String> {
    if engine == reel::Engine::Ffmpeg {
        return Some(
            "the ffmpeg engine was asked for, which draws no effects (use --engine auto or \
             hyperframes)"
                .into(),
        );
    }
    reel::Engine::Hyperframes
        .check_installed(cache_dir)
        .err()
        .map(|e| format!("{e:#}"))
}

/// The person-matte model as planning holds it across variations: not
/// loaded yet, loaded, or why it could not be.
type Matte = Option<std::result::Result<eidetic_ml::matte::PersonMatte, String>>;

/// The plan's frame check of a text-behind-subject, subject-pop or
/// freeze-title candidate for [`crate::recipe::place_effects`]: every
/// visible frame ([`crate::recipe::check_candidate`],
/// [`crate::recipe::check_pop_candidate`]), or a freeze-title's frozen
/// frame, of the slot framed under `fit` at `size` and `look`. The matte model is
/// loaded (fetched, pinned and digest-checked, if missing) only for the
/// first check that mattes, and a failure to load it skips the use rather
/// than the reel. The person's share of every frame a check matted is kept
/// per slot, so a subject-pop checked on a slot a text-behind-subject was
/// checked on mattes only the frames that check did not reach, and none
/// when those already decide it.
fn matte_check<'a>(
    matte: &'a mut Matte,
    paths: &'a eidetic_core::Paths,
    fit: reel::Fit,
    size: (u32, u32),
    look: reel::Look,
) -> impl FnMut(&[Slot], usize, crate::recipe::Cutout<'_>) -> Result<(), crate::recipe::Refusal> + 'a
{
    use crate::recipe::Refusal;
    let mut shares = Shares::new();
    let mut inputs = CheckInputs::default();
    // The model comes back with the frames; with any error it is lost and
    // `matte` stays empty, so the next check loads it again (from the
    // cache, digest-checked).
    move |slots, i, cutout| match cutout.text(slots[i].duration) {
        Some((p, frames)) => {
            let (ffmpeg, m) = matte_ready(matte, &paths.models_cache)?;
            let input = check_input(slots, i, size, paths, &mut inputs)
                .map_err(|e| Refusal::Unavailable(format!("{e:#}")))?;
            crate::recipe::check_candidate(slots, i, &p, frames, size, |picks| {
                let (back, bands, fractions) =
                    reel::matte_bands(ffmpeg, slots, i, &input, fit, look, size, &p, picks, m)?;
                *matte = Some(Ok(back));
                // A subject-pop reads the shares as the slot's first frames,
                // so only a check that mattes from frame 0 keeps them (a
                // freeze-title mattes its frozen frame alone).
                if frames == reel::Frames::Every {
                    shares.insert(i, (joint_out(slots, i), fractions));
                }
                Ok(bands)
            })
        }
        None => pop_check(&mut shares, slots, i, |rest| {
            let (ffmpeg, m) = matte_ready(matte, &paths.models_cache)?;
            let input = check_input(slots, i, size, paths, &mut inputs)
                .map_err(|e| Refusal::Unavailable(format!("{e:#}")))?;
            let (back, more) =
                reel::matte_fractions(ffmpeg, slots, i, &input, fit, look, size, rest, m)
                    .map_err(|e| Refusal::Shot(format!("{e:#}")))?;
            *matte = Some(Ok(back));
            Ok(more)
        }),
    }
}

/// What checks read: the `check-*` work dir under `<cache_dir>/render/`
/// that photo pictures go to (made on first use, removed when dropped),
/// and each slot's last input with the source, kind and turn it was read
/// for.
#[derive(Default)]
struct CheckInputs {
    work: Option<tempfile::TempDir>,
    held: std::collections::HashMap<usize, (PathBuf, reel::SlotKind, u16, reel::Input)>,
    /// Content hashes by asset, for photos not named by theirs
    /// ([`reel::Photos::hashes`]).
    hashes: std::collections::HashMap<eidetic_core::AssetId, eidetic_core::Sha256>,
}

/// What a check of slot `i` reads at `size`: what a full render reads
/// ([`reel::slot_input`]), so the check judges the render's frames. A slot
/// checked again with the same source, kind and turn reuses its input, so
/// a photo is decoded once however many checks it gets.
fn check_input(
    slots: &[Slot],
    i: usize,
    size: (u32, u32),
    paths: &eidetic_core::Paths,
    inputs: &mut CheckInputs,
) -> Result<reel::Input> {
    let slot = &slots[i];
    if let Some((source, kind, rotate, input)) = inputs.held.get(&i)
        && (source, *kind, *rotate) == (&slot.source, slot.kind, slot.rotate)
    {
        return Ok(input.clone());
    }
    let work = &mut inputs.work;
    let dir = match work {
        Some(dir) => dir,
        None => {
            let root = paths.cache_dir.join("render");
            std::fs::create_dir_all(&root).with_context(|| format!("create {}", root.display()))?;
            work.insert(
                tempfile::Builder::new()
                    .prefix("check-")
                    .tempdir_in(&root)
                    .with_context(|| format!("create a check work dir in {}", root.display()))?,
            )
        }
    };
    let photos = reel::Photos {
        library_dir: &paths.library_dir,
        originals: true,
        hashes: &inputs.hashes,
    };
    let input = reel::slot_input(slot, i, size, photos, dir.path())?.0;
    inputs.held.insert(
        i,
        (slot.source.clone(), slot.kind, slot.rotate, input.clone()),
    );
    Ok(input)
}

/// ffmpeg and the person-matte model, taken out of `matte` or loaded (and
/// fetched, if missing) into it, or why no shot can be matted.
fn matte_ready(
    matte: &mut Matte,
    models_dir: &Path,
) -> Result<(&'static Path, eidetic_ml::matte::PersonMatte), crate::recipe::Refusal> {
    use crate::recipe::Refusal;
    let ffmpeg = eidetic_ingest::video::ffmpeg().ok_or_else(|| {
        Refusal::Unavailable(
            "ffmpeg was not found (install it, or set EIDETIC_FFMPEG_PATH), so no shot could be \
             checked"
                .into(),
        )
    })?;
    let loaded = matte.take().unwrap_or_else(|| {
        eidetic_ml::matte::PersonMatte::load(models_dir, eidetic_ml::Fetch::Download)
            .map_err(|e| format!("{e:#}"))
    });
    match loaded {
        Ok(m) => Ok((ffmpeg, m)),
        Err(e) => {
            let why = format!("the person-matte model could not be loaded: {e}");
            *matte = Some(Err(e));
            Err(Refusal::Unavailable(why))
        }
    }
}

/// Slot -> (the joint out of it its frames were framed with, the person's
/// share of its first frames), as [`matte_check`] keeps them.
type Shares = std::collections::HashMap<usize, (f64, Vec<f64>)>;

/// The seconds of the joint out of slot `i`, which frames its last frames.
fn joint_out(slots: &[Slot], i: usize) -> f64 {
    slots.get(i + 1).map_or(0.0, |n| n.transition_in.secs())
}

/// A subject-pop's plan check of slot `i` ([`crate::recipe::check_pop_candidate`])
/// on the person shares `shares` holds for it while the joint out of it is
/// the one they were framed with. When those decide the check
/// ([`pop_decided`]) nothing is matted; otherwise `matte` gives the share
/// of the frames after them, and every share is kept for the slot.
fn pop_check(
    shares: &mut Shares,
    slots: &[Slot],
    i: usize,
    matte: impl FnOnce(&[usize]) -> Result<Vec<f64>, crate::recipe::Refusal>,
) -> Result<(), crate::recipe::Refusal> {
    let joint = joint_out(slots, i);
    let known = match shares.get(&i) {
        Some((j, f)) if *j == joint => f.clone(),
        _ => Vec::new(),
    };
    let picks = reel::Frames::Every.picks(slots[i].duration);
    let all = if pop_decided(&known, picks.len()) {
        known
    } else {
        // Every frame known passed, so only the rest are matted.
        let more = matte(&picks[known.len().min(picks.len())..])?;
        let mut all = known;
        all.extend(more);
        shares.insert(i, (joint, all.clone()));
        all
    };
    crate::recipe::check_pop_candidate(slots, i, |picks| {
        Ok(all.into_iter().take(picks.len()).collect())
    })
}

/// Whether the person's share of a slot's first frames, `known`, already
/// decides a subject-pop's every-frame check of its `visible` frames: one
/// of them is refused (the check stops at the first refused frame, so the
/// frames after it do not matter), or they are every frame.
fn pop_decided(known: &[f64], visible: usize) -> bool {
    known.len() >= visible
        || known
            .iter()
            .enumerate()
            .any(|(n, &f)| effects::subject_pop::check_frame(n as f64 / 30.0, f).is_err())
}

/// Place the effects `sections` ask for on `project`'s planned slots (see
/// [`crate::recipe::place_effects`]), each person-matte candidate judged by
/// `check` (the plan's is [`matte_check`]), and return one note per
/// section that asks for effects. Punch-ins take their hits from the
/// project's stored grid. The placed uses then pass the checks add_effect's
/// would (beats included), so a planned project is one an edit could have
/// made.
fn place_recipe_effects(
    project: &mut ReelProject,
    section_of: &[usize],
    sections: &[crate::recipe::Planned],
    places: &[Option<String>],
    off: Option<&str>,
    check: impl FnMut(&[Slot], usize, crate::recipe::Cutout<'_>) -> Result<(), crate::recipe::Refusal>,
) -> Result<Vec<String>> {
    let fit = reel::Fit::parse(&project.frame, project.height > project.width)?;
    let beats = project.grid.as_ref().map(|g| g.beats.as_slice());
    let (placed, notes) = crate::recipe::place_effects(
        &mut project.slots,
        section_of,
        sections,
        places,
        fit,
        off,
        beats,
        check,
    );
    if placed.is_empty() {
        return Ok(notes);
    }
    project.effects = placed;
    let beats = project.grid.as_ref().map(|g| g.beats.as_slice());
    project
        .validate()
        .and_then(|()| reel::require_cover(&project.slots, &project.effects, fit))
        .and_then(|()| {
            Ok(effects::check_beats(
                &project.effects,
                beats,
                &reel::effect_spans(&project.slots),
            )?)
        })
        .context("the planner placed an effect add_effect would refuse")?;
    Ok(notes)
}

/// Plan one project from a recipe (see [`crate::recipe`]): the reel's spans
/// (beats with music, fixed-length cuts without) are divided among the
/// recipe's sections, each section searches its own queries into its own
/// pool, and [`reel::plan_sections`] fills the spans — the drops' heroes,
/// then the opening and closing shots, then the rest — with one diversity
/// rule across the whole reel. A narration track (no stable tempo) gets the
/// fixed-length cut: recipes are planned against music or silence. Each
/// section searches within `spec.scope` as well as its own kind and person.
async fn plan_recipe(
    spec: &ReelSpec,
    use_: &RecipeUse,
    config: &Config,
    repo: AssetsRepo,
    embed: &TextEmbedder,
    gate: &mut OfflineGate,
) -> Result<Vec<(ReelProject, Vec<String>)>> {
    use crate::recipe::{EffectAsk, Kind};
    let within = spec.scope.within();
    let sections = crate::recipe::plan(&use_.recipe, &use_.params)?;
    let (size, size_note) = crate::recipe::frame_size(Some(&use_.recipe), spec.size);
    let fit = reel::Fit::parse(&spec.frame, size.1 > size.0)?;
    // Whether effects can be placed at all, decided once for every variation.
    let asks_effects = sections.iter().any(|s| !s.effects.is_empty());
    let off = if asks_effects {
        effects_off(spec.engine, &config.paths.cache_dir)
    } else {
        None
    };
    // The sections where a text alternative shows the shot's place name.
    let wants_place: Vec<bool> = sections
        .iter()
        .map(|s| {
            s.effects
                .iter()
                .any(|e| matches!(e, EffectAsk::Text(t) if t.needs_place()))
        })
        .collect();
    let mut matte: Matte = None;
    let mut place_of: std::collections::HashMap<eidetic_core::AssetId, Option<String>> =
        std::collections::HashMap::new();

    let (grid, total, audio_start) = match &spec.audio {
        Some(track) => {
            let a = analyze_track(track, spec.duration, spec.audio_start, config).await?;
            if a.grid.is_none() {
                eprintln!(
                    "No stable tempo in {}; the recipe is cut in fixed-length shots.",
                    track.display()
                );
            }
            (a.grid, a.total, a.start)
        }
        None => (None, spec.duration, 0.0),
    };
    let spans = match &grid {
        Some(g) => reel::beat_spans(g, total),
        None => reel::fixed_spans(total, reel::UNSYNCED_SHOT_SECS),
    };
    anyhow::ensure!(
        !spans.is_empty() && total >= reel::MIN_SLOT_SECS,
        "a {total:.1}s reel has no room for a shot"
    );
    // Which spans are hot, and which section fills each one.
    let place = |spans: &[reel::Span]| {
        let hot = match &grid {
            Some(g) => reel::hot_spans(spans, g),
            None => vec![false; spans.len()],
        };
        let starts: Vec<f64> = spans.iter().map(|s| s.start).collect();
        let section_of = crate::recipe::assign(&sections, &starts, &hot, total);
        (hot, section_of)
    };
    let (hot, section_of) = place(&spans);

    // Every query of every section that fills a span, embedded in one load.
    let wanted: Vec<usize> = (0..sections.len())
        .filter(|k| section_of.contains(k))
        .collect();
    let queries: Vec<String> = wanted
        .iter()
        .flat_map(|&k| sections[k].queries.iter().cloned())
        .collect();
    let (model_id, embeddings) = embed_texts(embed, queries)
        .await?
        .context("failed to embed the recipe's queries")?;

    // One pool per section: its queries' hits merged (an asset found by
    // several keeps its best score and moment), best first.
    let mut pools: Vec<Vec<SearchResult>> = vec![Vec::new(); sections.len()];
    let mut next = embeddings.iter();
    for &k in &wanted {
        let s = &sections[k];
        let secs: f64 = spans
            .iter()
            .zip(&section_of)
            .filter(|(_, sk)| **sk == k)
            .map(|(sp, _)| sp.end - sp.start)
            .sum();
        let per_query = reel::candidate_pool(secs).div_ceil(s.queries.len() as u32) + 5;
        let filters = gate.filters(spec.scope.filters(
            s.person.clone(),
            match s.kind {
                Kind::Any => None,
                Kind::Photo => Some("image".into()),
                Kind::Video => Some("video".into()),
            },
        ));
        let mut merged: Vec<SearchResult> = Vec::new();
        for q in &s.queries {
            let emb = next.next().expect("one embedding per query");
            for hit in gate
                .search(&repo, q, emb, model_id, per_query, &filters)
                .await
                .with_context(|| format!("search failed for {q:?}"))?
            {
                match merged.iter_mut().find(|m| m.id == hit.id) {
                    Some(m) if m.score >= hit.score => {}
                    Some(m) => *m = hit,
                    None => merged.push(hit),
                }
            }
        }
        merged.sort_by(|a, b| b.score.total_cmp(&a.score));
        if merged.is_empty() {
            eprintln!(
                "Recipe section {:?} found nothing for {:?}{within}; other sections' shots fill it.",
                s.role, s.queries
            );
        }
        pools[k] = merged;
    }

    // The quality floor, one pass over the distinct moments of every pool
    // (sections share hits): each section keeps its sharp shots unless that
    // would leave it nothing, and the clipped moments go to the planner to
    // defer.
    let clipped = if spec.min_sharpness > 0.0 {
        let mut seen = std::collections::HashSet::new();
        let distinct: Vec<SearchResult> = pools
            .iter()
            .flatten()
            .filter(|r| seen.insert(reel::MomentRef::of_hit(r).key()))
            .cloned()
            .collect();
        let (lib, floor) = (config.paths.library_dir.clone(), spec.min_sharpness);
        let (passed, clipped) =
            tokio::task::spawn_blocking(move || reel::quality_pass(&distinct, &lib, floor))
                .await
                .context("sharpness thread panicked")?;
        let sharp: std::collections::HashSet<_> = passed
            .iter()
            .map(|r| reel::MomentRef::of_hit(r).key())
            .collect();
        for &k in &wanted {
            let kept: Vec<SearchResult> = pools[k]
                .iter()
                .filter(|r| sharp.contains(&reel::MomentRef::of_hit(r).key()))
                .cloned()
                .collect();
            if !kept.is_empty() {
                pools[k] = kept;
            } else if !pools[k].is_empty() {
                eprintln!(
                    "sharpness gate would drop every candidate of section {:?}; keeping them all",
                    sections[k].role
                );
            }
        }
        clipped
    } else {
        Vec::new()
    };

    let union: Vec<SearchResult> = pools.iter().flatten().cloned().collect();
    if union.is_empty() {
        return Err(gate.short(format!(
            "nothing in the library matches the recipe {:?}{within}",
            use_.recipe.name
        )));
    }
    // Fewer cuts when the footage is thin (reel::fit_supply). Merging moves
    // span boundaries, so the sections are assigned again.
    let (spans, hot, section_of) = match &grid {
        Some(g) => {
            let clips =
                reel::distinct_clips(pools.iter().map(Vec::as_slice), reel::shortest_span(&spans));
            let spans = reel::fit_supply(spans, g, clips);
            let (hot, section_of) = place(&spans);
            (spans, hot, section_of)
        }
        None => (spans, hot, section_of),
    };
    let scenes = fetch_scenes(&repo, &union).await?;
    let mut signals = load_signals(&repo, model_id, &result_keys(&union)).await?;
    for (at, c) in clipped {
        signals.set_clipped(at, c);
    }
    load_origins(&repo, &mut signals, union.iter().map(|r| r.id)).await?;

    let focus = framing_focus(config, &repo, &union).await?;
    let sizes = picture_sizes(&repo, &union, &config.paths.library_dir).await?;
    signals.judge_fill(&union, &sizes, fit, size, Some(&focus));

    // First picks: each drop's hero, then the hook, then the last shot.
    let mut priority = match &grid {
        Some(g) => reel::hero_spans(&spans, &hot, g),
        None => Vec::new(),
    };
    priority.extend([0, spans.len() - 1]);
    let prefs: Vec<reel::SectionPrefs> = sections
        .iter()
        .map(|s| reel::SectionPrefs {
            motion: s.motion,
            faces: s.faces,
            transition: s.transition,
        })
        .collect();
    // --variations: variation 1 is the recipe's own cut; each later one
    // rotates every section's strong pool so it opens and peaks on different
    // shots, and cycles the joint style (see reel::restyle), exactly as
    // prompt variations do with their one pool.
    let mut projects = Vec::new();
    for (v, output) in spec.outputs().into_iter().enumerate() {
        let rotated: Vec<Vec<SearchResult>> = pools
            .iter()
            .map(|pool| {
                let mut strong = reel::strong_prefix(pool).to_vec();
                if !strong.is_empty() {
                    let k = reel::variation_offset(strong.len(), v, spec.variations as usize);
                    strong.rotate_left(k);
                }
                strong
            })
            .collect();
        let pool_refs: Vec<&[SearchResult]> = if v == 0 {
            pools.iter().map(Vec::as_slice).collect()
        } else {
            rotated.iter().map(Vec::as_slice).collect()
        };
        let cut = reel::plan_sections(&reel::SectionPlan {
            spans: &spans,
            section: &section_of,
            pools: &pool_refs,
            prefs: &prefs,
            priority: &priority,
            scenes: &scenes,
            focus: &focus,
            signals: &signals,
            by_time: use_.recipe.order == crate::recipe::Order::Time,
        });
        let mut slots = cut.slots;
        // Each slot's section: the section of the span it starts on (a slot
        // that holds on through an empty span covers more than one).
        let section_of: Vec<usize> = cut.first_span.iter().map(|&i| section_of[i]).collect();
        if v > 0 {
            reel::restyle(&mut slots, v);
        }
        // Time order trades shots across sections on purpose; the count
        // would report those as borrowed.
        let borrowed = slots
            .iter()
            .zip(&section_of)
            .filter(|(slot, k)| !pools[**k].iter().any(|r| r.id == slot.asset))
            .count();
        if borrowed > 0 && use_.recipe.order != crate::recipe::Order::Time {
            eprintln!(
                "{borrowed} shot(s) came from another section's pool: their own section ran \
                 out of distinct matches{within}."
            );
        }
        finish_slots(&repo, model_id, &mut slots, &within).await?;
        if slots.is_empty() {
            return Err(empty_plan(
                gate,
                format!(
                    "nothing in the library matches the recipe {:?}{within} confidently enough \
                     for a reel",
                    use_.recipe.name
                ),
                cut.short_clips,
                reel::FILLS_ITS_SLOT,
            ));
        }
        let mut t = 0.0;
        let mut summary: Vec<String> = Vec::new();
        for (i, slot) in slots.iter().enumerate() {
            let role = sections[section_of[i]].role;
            let label = format!("{role:?}").to_lowercase();
            match summary.last_mut() {
                Some(last) if last.starts_with(&label) => {}
                _ => summary.push(format!("{label} from {t:.1}s")),
            }
            t += slot.duration;
        }
        let which = if spec.variations > 1 {
            format!(" (variation {})", v + 1)
        } else {
            String::new()
        };
        eprintln!(
            "Recipe {:?}{which}: {}",
            use_.recipe.name,
            summary.join(", ")
        );

        let mut project = ReelProject::new(
            spec.prompt.clone(),
            size,
            spec.frame.clone(),
            spec.audio.clone(),
            grid.clone(),
            &output,
            slots,
        );
        project.recipe = Some(serde_json::to_value(use_).context("record the recipe")?);
        project.audio_start = audio_start;
        project.look = spec.look.or(use_.recipe.look).unwrap_or_default();
        project.scope = spec.scope.clone();

        // The orientation note first: it may explain an effect's note.
        let mut notes: Vec<String> = size_note.iter().cloned().collect();
        notes.extend(reel::fill_note(&project.slots, fit, size));
        notes.extend(reel::deferral_note(&project.slots));
        notes.extend(cut_notes(
            &project.slots,
            cut.short_clips,
            reel::FILLS_ITS_SLOT,
            cut.spans_end,
            &within,
        ));
        if asks_effects {
            // Place names only for the slots whose text shows one, and only
            // when effects can be placed.
            let mut places = vec![None; project.slots.len()];
            if off.is_none() {
                for (i, slot) in project.slots.iter().enumerate() {
                    if !wants_place[section_of[i]] {
                        continue;
                    }
                    if let std::collections::hash_map::Entry::Vacant(e) = place_of.entry(slot.asset)
                    {
                        // An asset that has gone since planning has no place.
                        e.insert(
                            repo.fetch_by_id(slot.asset)
                                .await
                                .context("look up a shot's place name")?
                                .and_then(|d| d.place),
                        );
                    }
                    places[i] = place_of[&slot.asset].clone();
                }
            }
            let (section_of, sections) = (section_of.clone(), sections.clone());
            let (off, paths) = (off.clone(), config.paths.clone());
            let (size, look) = ((project.width, project.height), project.look);
            let (back, held, placed) = tokio::task::spawn_blocking(move || {
                let mut project = project;
                let mut matte = matte;
                let placed = place_recipe_effects(
                    &mut project,
                    &section_of,
                    &sections,
                    &places,
                    off.as_deref(),
                    matte_check(&mut matte, &paths, fit, size, look),
                );
                (project, matte, placed)
            })
            .await
            .context("effect placement thread panicked")?;
            project = back;
            matte = held;
            notes.extend(placed?);
        }
        projects.push((project, notes));
    }
    Ok(projects)
}

/// Re-checks a render's destination; an error stops the render from
/// replacing it.
pub type PublishCheck = std::sync::Arc<dyn Fn() -> Result<()> + Send + Sync>;

/// Where a render lands and at what size.
pub struct RenderTarget {
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    /// Run just before the finished render replaces `path` (see
    /// [`reel::Publish`]). Unset for the operator's own CLI renders.
    pub before_publish: Option<PublishCheck>,
    /// A half-resolution preview, whose photos are read from their medium
    /// thumbnails (see [`reel::Photos`]).
    pub preview: bool,
}

impl ReelProject {
    /// The full-resolution render at the project's output, or a
    /// half-resolution preview beside it: `reel.mp4` → `reel.preview.mp4`.
    /// A preview never lands on the output, so reviewing a cut cannot
    /// replace the full-res reel, and the project's own geometry and output
    /// stay what the next full render uses.
    pub fn render_target(&self, preview: bool) -> RenderTarget {
        if !preview {
            return RenderTarget {
                path: self.output.clone(),
                width: self.width,
                height: self.height,
                before_publish: None,
                preview,
            };
        }
        RenderTarget {
            path: preview_path(&self.output),
            width: (self.width / 2) & !1,
            height: (self.height / 2) & !1,
            before_publish: None,
            preview,
        }
    }
}

/// Where the preview of a render at `output` goes: `reel.mp4` →
/// `reel.preview.mp4`.
pub fn preview_path(output: &Path) -> PathBuf {
    let ext = output
        .extension()
        .map_or_else(|| "mp4".into(), |e| e.to_string_lossy().into_owned());
    output.with_extension(format!("preview.{ext}"))
}

/// Render a project's cut list to `target` (see
/// [`ReelProject::render_target`]), tagged with the project's id, working
/// in `paths.cache_dir`, with models from `paths.models_cache`, photos from
/// their originals (from their medium thumbnails in `paths.library_dir`
/// for a preview) and `engine` (see [`reel::render`], whose notes it
/// returns). Slots of referenced originals read the files `repo` finds for
/// them now ([`resolve_originals`]); an offline one refuses the render.
pub async fn render_project(
    proj: &ReelProject,
    target: &RenderTarget,
    paths: &eidetic_core::Paths,
    repo: &AssetsRepo,
    engine: reel::Engine,
) -> Result<Vec<String>> {
    let mut slots = proj.slots.clone();
    let resolved = resolve_originals(&mut slots, repo).await?;
    if let Some((i, offline)) = resolved.offline.first() {
        anyhow::bail!("{}", offline_slot(*i, offline));
    }
    let (w, h) = (target.width, target.height);
    let fit = reel::Fit::parse(&proj.frame, proj.height > proj.width)?;
    if let Some(track) = &proj.audio {
        anyhow::ensure!(
            track.exists(),
            "the project's audio track has moved: {}",
            track.display()
        );
        // ffmpeg seeking past the end writes a reel with no audio at all
        // and exits 0; check against the track's real length instead.
        let probe_path = track.clone();
        let length = tokio::task::spawn_blocking(move || eidetic_ingest::video::probe(&probe_path))
            .await
            .context("probe thread panicked")?
            .ok()
            .flatten()
            .and_then(|p| p.duration_secs);
        if let Some(length) = length {
            anyhow::ensure!(
                proj.audio_start < length - 0.5,
                "the project's music starts {:.1}s into {}, which is only {length:.1}s long",
                proj.audio_start,
                track.display()
            );
            let left = length - proj.audio_start;
            if left < proj.total_secs() {
                eprintln!(
                    "The music runs out {:.1}s before the reel ends (starting {:.1}s in leaves \
                     {left:.1}s of track); the end is silent.",
                    proj.total_secs() - left,
                    proj.audio_start
                );
            }
        }
    }
    let (mut notes, hashes) = (resolved.notes, resolved.hashes);
    let fx = proj.effects.clone();
    let output = target.path.clone();
    let (audio, audio_start, look) = (proj.audio.clone(), proj.audio_start, proj.look);
    // Already on the reel's timeline (see `ReelProject::audio_start`).
    let beats = proj.grid.as_ref().map(|g| g.beats.clone());
    let tag = proj.id.map(ProjectId::render_tag);
    let check = target.before_publish.clone();
    let paths = paths.clone();
    let originals = !target.preview;
    let rendered = tokio::task::spawn_blocking(move || {
        let publish = reel::Publish {
            tag: tag.as_deref(),
            check: check.as_deref(),
        };
        let music = audio.as_deref().map(|track| reel::Music {
            track,
            start: audio_start,
            beats: beats.as_deref(),
        });
        reel::render(
            &slots,
            &fx,
            &output,
            w,
            h,
            fit,
            look,
            music,
            &publish,
            reel::Photos {
                library_dir: &paths.library_dir,
                originals,
                hashes: &hashes,
            },
            &paths.cache_dir,
            &paths.models_cache,
            engine,
        )
    })
    .await
    .context("render thread panicked")??;
    notes.extend(rendered);
    Ok(notes)
}

/// Why slot `i` cannot be rendered or checked: its original is offline.
fn offline_slot(i: usize, offline: &eidetic_db::Offline) -> String {
    format!(
        "slot {}: {offline}; or swap the slot (asset {})",
        i + 1,
        offline.asset
    )
}

/// The slots' originals as they can be read now (ADR-0016), from
/// [`resolve_originals`].
#[derive(Debug, Default)]
pub struct Resolved {
    /// A slot whose original was found at a new path.
    pub notes: Vec<String>,
    /// Slots (0-based) whose original cannot be read now; they keep their
    /// source.
    pub offline: Vec<(usize, eidetic_db::Offline)>,
    /// The content hash of every slot's asset still in the library, which
    /// names its thumbnails.
    pub hashes: std::collections::HashMap<eidetic_core::AssetId, eidetic_core::Sha256>,
}

/// Point each slot of a referenced asset at the file that holds its bytes
/// now ([`eidetic_db::RootsRepo::originals`]: a present location whose file
/// still has the size and mtime it was hashed at), noting a slot whose file
/// moved. A slot with no such file is listed offline and keeps its source.
/// Copy slots, and slots whose asset has gone, are left as they are; only
/// the roots of referenced slots are probed.
pub async fn resolve_originals(slots: &mut [Slot], repo: &AssetsRepo) -> Result<Resolved> {
    let mut out = Resolved::default();
    let mut referenced = Vec::new();
    for slot in slots.iter() {
        if out.hashes.contains_key(&slot.asset) {
            continue;
        }
        if let Some(asset) = repo
            .fetch_by_id(slot.asset)
            .await
            .context("look up a slot's asset")?
        {
            if asset.referenced {
                referenced.push(slot.asset);
            }
            out.hashes.insert(slot.asset, asset.hash);
        }
    }
    if referenced.is_empty() {
        return Ok(out);
    }
    let roots = repo.roots();
    let snapshot = roots.snapshot_for(&referenced).await?;
    let found = roots.originals(&referenced, &snapshot).await?;
    for (i, slot) in slots.iter_mut().enumerate() {
        match found.get(&slot.asset) {
            Some(eidetic_db::Original::Path(path)) if *path != slot.source => {
                out.notes.push(format!(
                    "slot {}: its original is now at {} (was {})",
                    i + 1,
                    path.display(),
                    slot.source.display()
                ));
                slot.source = path.clone();
            }
            Some(eidetic_db::Original::Offline(offline)) => {
                out.offline.push((i, offline.clone()));
            }
            _ => {}
        }
    }
    Ok(out)
}

/// What a plan or a swap leaves out of its search: assets whose original
/// cannot be read now (ADR-0016), that is referenced assets with no present
/// location, kept out of every search, and hits whose file changed since
/// the last rescan, dropped once found; and assets the local screen flagged
/// private (`eidetic screen`, docs/screen.md), kept out of every search.
/// Every kept hit's `storage_path` names the file it is read from. A copy
/// library has nothing offline to leave out and probes nothing.
pub(crate) struct OfflineGate {
    roots: eidetic_db::RootsRepo,
    snapshot: eidetic_db::Snapshot,
    excluded: std::collections::HashSet<eidetic_core::AssetId>,
    dropped: std::collections::HashSet<eidetic_core::AssetId>,
    private: std::collections::HashSet<eidetic_core::AssetId>,
}

impl OfflineGate {
    pub(crate) async fn new(repo: &AssetsRepo) -> Result<Self> {
        let roots = repo.roots();
        let snapshot = roots.snapshot().await?;
        let excluded = roots.offline_ids(&snapshot).await?;
        let private = repo
            .screens()
            .private_ids()
            .await
            .context("failed to load the screen's private flags")?;
        Ok(Self {
            roots,
            snapshot,
            excluded,
            dropped: Default::default(),
            private,
        })
    }

    /// `filters` that also keep the offline and private-flagged assets out.
    pub(crate) fn filters(
        &self,
        mut filters: eidetic_db::SearchFilters,
    ) -> eidetic_db::SearchFilters {
        filters.exclude = self.excluded.union(&self.private).copied().collect();
        filters
    }

    /// `repo.search` under `filters` (from [`Self::filters`]), each hit read
    /// from where its original is now; a hit whose file cannot be read is
    /// dropped and counted.
    pub(crate) async fn search(
        &mut self,
        repo: &AssetsRepo,
        text: &str,
        emb: &[f32],
        model_id: &str,
        limit: u32,
        filters: &eidetic_db::SearchFilters,
    ) -> Result<Vec<SearchResult>> {
        let hits = repo.search(text, emb, model_id, limit, filters).await?;
        if self.snapshot.roots().is_empty() {
            return Ok(hits);
        }
        let ids: Vec<_> = hits.iter().map(|h| h.id).collect();
        let found = self.roots.originals(&ids, &self.snapshot).await?;
        Ok(hits
            .into_iter()
            .filter_map(|mut hit| match found.get(&hit.id) {
                Some(eidetic_db::Original::Path(path)) => {
                    hit.storage_path = path.clone();
                    Some(hit)
                }
                Some(eidetic_db::Original::Offline(_)) => {
                    self.dropped.insert(hit.id);
                    None
                }
                None => Some(hit),
            })
            .collect())
    }

    /// `N offline asset(s) left out (…)`, or None when none were.
    pub(crate) fn note(&self) -> Option<String> {
        let n = self.excluded.len() + self.dropped.len();
        if n == 0 {
            return None;
        }
        let roots: Vec<String> = self
            .snapshot
            .unavailable()
            .map(|r| r.path.display().to_string())
            .collect();
        let changed = self.dropped.len();
        let mut why = Vec::new();
        if !roots.is_empty() {
            why.push(format!("roots not available: {}", roots.join(", ")));
        }
        if changed > 0 {
            why.push(format!("{changed} changed since the last rescan"));
        }
        if why.is_empty() {
            why.push("not found by the last rescan".into());
        }
        Some(format!(
            "{n} offline asset(s) left out ({}); mount the roots and run `eidetic rescan` to use them",
            why.join("; ")
        ))
    }

    /// `message` as an error, with what was left out: for the plans and
    /// swaps that came up short of footage.
    pub(crate) fn short(&self, message: String) -> anyhow::Error {
        let mut message = message;
        if let Some(note) = self.note() {
            message.push_str(&format!("; {note}"));
        }
        if !self.private.is_empty() {
            message.push_str(&format!(
                "; {} private-flagged asset(s) are left out of every search-driven pick (see \
                 `eidetic screen`)",
                self.private.len()
            ));
        }
        anyhow::anyhow!("{message}")
    }
}

/// Scene boundaries per video hit, so cuts snap to shots. Missing detection
/// (imported pre-v0.5, or ffmpeg-less embed) just means plain windows.
async fn fetch_scenes(
    repo: &AssetsRepo,
    results: &[SearchResult],
) -> Result<std::collections::HashMap<eidetic_core::AssetId, Vec<f64>>> {
    let mut scenes = std::collections::HashMap::new();
    for r in results {
        if r.frame_ts.is_some()
            && let Some(s) = repo
                .fetch_video_scenes(r.id)
                .await
                .context("failed to load scene boundaries")?
        {
            scenes.insert(r.id, s);
        }
    }
    Ok(scenes)
}

/// Signal lookups for search hits: the matched frame of a video hit, the
/// photo itself otherwise.
fn result_keys(results: &[SearchResult]) -> Vec<reel::MomentRef> {
    results.iter().map(reel::MomentRef::of_hit).collect()
}

/// Signal lookups for slots already on the timeline: a video slot's moment
/// is the sampled frame nearest the middle of its span — which works for
/// project files that never recorded the matched timestamp.
fn slot_keys(slots: &[Slot]) -> Vec<reel::MomentRef> {
    slots.iter().map(reel::MomentRef::of_slot).collect()
}

/// Stored quality signals for `refs` in one batched lookup, each kept under
/// its own asset + moment (two moments of one video never share signals).
/// Only embeddings whose stored identity is exactly `model_id` (the pinned
/// id the query was embedded with) are compared; any other — another
/// variant, or a legacy unpinned row — is a different similarity space, so
/// it is dropped and counted on stderr, and a half-migrated library
/// explains why near-duplicate checks went quiet.
async fn load_signals(
    repo: &AssetsRepo,
    model_id: &str,
    refs: &[reel::MomentRef],
) -> Result<reel::Signals> {
    let mut signals = reel::Signals::for_model(model_id);
    extend_signals(repo, model_id, &mut signals, refs).await?;
    Ok(signals)
}

/// [`load_signals`] into an existing set (voiceover grows one per span).
async fn extend_signals(
    repo: &AssetsRepo,
    model_id: &str,
    signals: &mut reel::Signals,
    refs: &[reel::MomentRef],
) -> Result<()> {
    let keys: Vec<eidetic_db::MomentKey> = refs
        .iter()
        .map(|r| eidetic_db::MomentKey {
            asset: r.asset,
            at: r.at,
        })
        .collect();
    let fetched = repo
        .fetch_moment_signals(model_id, &keys)
        .await
        .context("failed to load quality signals")?;
    let mut other_model = 0usize;
    for (r, s) in refs.iter().zip(fetched) {
        other_model += usize::from(s.other_model.is_some());
        signals.insert(
            *r,
            reel::Moment {
                frame: s.ts_secs,
                embedding: s.embedding,
                motion: s.motion,
            },
        );
    }
    if other_model > 0 {
        eprintln!(
            "{other_model} candidate(s) were embedded by a different model than {model_id}; \
             near-duplicate checks skip them until `eidetic embed` re-embeds them."
        );
    }
    // Orientation verdicts: stand_upright applies them, and every chooser
    // takes a doubtful one (a hint, which may render on its side) last.
    let (videos, photos): (Vec<_>, Vec<_>) = refs.iter().partition(|r| r.at.is_some());
    let ids = |rs: Vec<&reel::MomentRef>| rs.into_iter().map(|r| r.asset).collect::<Vec<_>>();
    if let Some(o) = orientation_verdicts(repo, model_id, &ids(videos), &ids(photos)).await? {
        for (id, v) in o.verdicts {
            signals.set_verdict(id, v);
        }
        for id in o.unscored {
            signals.set_unscored(id);
        }
    }
    Ok(())
}

/// Footage-source verdicts ([`eidetic_ingest::origin::judge`]) for `ids`
/// (repeats looked up once) into `signals`, from their stored facts in one
/// batched lookup. Photos without a camera make have their original's
/// header read, off the async runtime: a referenced original where it is
/// now ([`eidetic_db::RootsRepo::originals`]), an offline one not at all.
/// Also loads the local screen's verdicts (score and flags) for `ids`, the
/// other per-asset signal [`reel::pick`] and [`reel::annotate`] read.
/// Loaded for plan pools and cut lists only: swaps and voiceover choose
/// without them.
async fn load_origins(
    repo: &AssetsRepo,
    signals: &mut reel::Signals,
    ids: impl IntoIterator<Item = eidetic_core::AssetId>,
) -> Result<()> {
    let ids: Vec<eidetic_core::AssetId> = ids
        .into_iter()
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect();
    let mut rows = repo
        .fetch_origin_facts(&ids)
        .await
        .context("failed to load footage-source facts")?;
    let roots = repo.roots();
    let snapshot = roots.snapshot_for(&ids).await?;
    for (id, original) in roots.originals(&ids, &snapshot).await? {
        if let Some(row) = rows.get_mut(&id) {
            row.storage_path = match original {
                eidetic_db::Original::Path(p) => Some(p),
                eidetic_db::Original::Offline(_) => None,
            };
        }
    }
    let verdicts = tokio::task::spawn_blocking(move || {
        rows.into_iter()
            .map(|(id, row)| (id, eidetic_ingest::origin::judge(&row)))
            .collect::<Vec<_>>()
    })
    .await
    .context("footage-source thread panicked")?;
    for (id, v) in verdicts {
        signals.set_origin(id, v);
    }
    let screens = repo
        .screens()
        .fetch(&ids)
        .await
        .context("failed to load the screen's verdicts")?;
    for (id, v) in screens {
        signals.set_screen(id, v.screen);
    }
    Ok(())
}

/// Everything a planned cut list carries besides its shots: motion and
/// repeat annotations read at each slot's own moment (one batched lookup),
/// each slot's footage source, probed geometry and each original's
/// filename. Scarcity that forced a repeat in is reported, not hidden, with
/// `within` naming the plan's scope ([`Scope::within`]).
async fn finish_slots(
    repo: &AssetsRepo,
    model_id: &str,
    slots: &mut [Slot],
    within: &str,
) -> Result<()> {
    let mut signals = load_signals(repo, model_id, &slot_keys(slots)).await?;
    load_origins(repo, &mut signals, slots.iter().map(|s| s.asset)).await?;
    reel::annotate(slots, &signals);
    stand_upright(slots, &signals);
    probe_geometry(slots).await?;
    name_slots(repo, slots).await?;
    let repeats = slots
        .iter()
        .filter(|s| s.near_duplicates.as_ref().is_some_and(|d| !d.is_empty()))
        .count();
    if repeats > 0 {
        eprintln!(
            "{repeats} slot(s) are near-duplicates of another shot (not enough distinct \
             candidates{within}); see similar_to in the cut list."
        );
    }
    Ok(())
}

/// Fill in the original filename of every slot that has none, in one lookup.
async fn name_slots(repo: &AssetsRepo, slots: &mut [Slot]) -> Result<()> {
    let ids: Vec<eidetic_core::AssetId> = slots
        .iter()
        .filter(|s| s.filename.is_none())
        .map(|s| s.asset)
        .collect();
    let names = repo
        .fetch_original_filenames(&ids)
        .await
        .context("failed to look up the slots' filenames")?;
    for slot in slots.iter_mut().filter(|s| s.filename.is_none()) {
        slot.filename = names.get(&slot.asset).cloned();
    }
    Ok(())
}

/// Sideways detection for freshly placed video slots: the stored per-frame
/// scores of the whole clip are averaged ([`eidetic_ml::orientation`]), not
/// just the frames inside the slot's span. Single frames are too noisy to
/// judge alone: on the dogfood library upright clips had single frames
/// scoring from -0.017 to +0.013 (twice `base`'s `turn_at`)
/// while every whole-clip mean separated cleanly, and judging spans alone
/// produced false hints and lost a turn in real reels. The cost: a clip
/// whose phone was turned mid-recording is judged as a whole, so a cut from
/// its other half needs `reel edit --rotate`. A confident
/// verdict turns the slot, a weaker one leaves a hint in the cut list.
/// Slots already turned by hand are left alone, and nothing happens for a
/// model the thresholds are not calibrated for or for unscored clips.
///
/// Photo slots are judged on their one stored score with the model's photo
/// thresholds ([`eidetic_ml::orientation::photo_calibration`]): so400m only,
/// whose single-photo scores separated (base's did not).
fn stand_upright(slots: &mut [Slot], signals: &reel::Signals) {
    let unscored: std::collections::HashSet<_> = slots
        .iter()
        .filter(|s| s.rotate == 0 && signals.is_unscored(s.asset))
        .map(|s| s.asset)
        .collect();
    if !unscored.is_empty() {
        eprintln!(
            "{} planned shot(s) have not been checked for sideways or upside-down content, so \
             none of them can be turned upright; `eidetic embed --backfill-sideways` checks them.",
            unscored.len()
        );
    }
    let mut turned = 0usize;
    for slot in slots.iter_mut().filter(|s| s.rotate == 0) {
        slot.sideways = signals.verdict(slot.asset).map(|v| reel::SidewaysNote {
            turn_cw: v.turn_cw,
            applied: v.confident,
        });
        if let Some(reel::SidewaysNote {
            turn_cw,
            applied: true,
        }) = slot.sideways
        {
            slot.rotate = turn_cw;
            turned += 1;
        }
    }
    if turned > 0 {
        eprintln!(
            "Turned {turned} shot(s) whose content looked sideways or upside down; \
             `reel edit --rotate N 0` undoes one."
        );
    }
}

/// Orientation verdicts under `model_id`, and the assets that could have one
/// but have no stored scores (embedded before the checks existed).
struct Orientation {
    verdicts: std::collections::HashMap<eidetic_core::AssetId, eidetic_ml::orientation::Verdict>,
    unscored: std::collections::HashSet<eidetic_core::AssetId>,
}

/// Judge `videos` on their clip's averaged frame scores and `photos` on their
/// one stored score with the model's photo thresholds (so400m only: base's
/// single-photo scores did not separate, so its photos are not judged). An
/// asset with no verdict is upright or unscored. None for a model with no
/// orientation thresholds.
async fn orientation_verdicts(
    repo: &AssetsRepo,
    model_id: &str,
    videos: &[eidetic_core::AssetId],
    photos: &[eidetic_core::AssetId],
) -> Result<Option<Orientation>> {
    use eidetic_ml::orientation::{SidewaysScores, calibration, photo_calibration};
    let Some(cal) = calibration(model_id) else {
        return Ok(None);
    };
    let photo_cal = photo_calibration(model_id);
    let photos: &[eidetic_core::AssetId] = if photo_cal.is_some() { photos } else { &[] };
    let clip_scores = repo
        .fetch_clip_sideways(model_id, videos)
        .await
        .context("failed to load sideways scores")?;
    let photo_scores = repo
        .fetch_photo_sideways(model_id, photos)
        .await
        .context("failed to load photo orientation scores")?;
    let mut o = Orientation {
        verdicts: std::collections::HashMap::new(),
        unscored: std::collections::HashSet::new(),
    };
    for &id in videos {
        match clip_scores.get(&id) {
            Some(rows) => {
                let frames: Vec<SidewaysScores> = rows
                    .iter()
                    .map(|&row| SidewaysScores::from_row(row))
                    .collect();
                if let Some(v) = SidewaysScores::mean(&frames).and_then(|m| m.verdict(&cal)) {
                    o.verdicts.insert(id, v);
                }
            }
            None => {
                o.unscored.insert(id);
            }
        }
    }
    if let Some(pc) = photo_cal {
        for &id in photos {
            match photo_scores.get(&id) {
                Some(&row) => {
                    if let Some(v) = SidewaysScores::from_row(row).verdict(&pc) {
                        o.verdicts.insert(id, v);
                    }
                }
                None => {
                    o.unscored.insert(id);
                }
            }
        }
    }
    Ok(Some(o))
}

/// Fill each slot's [`reel::Geometry`] from its source (ffprobe for
/// videos, the image header and EXIF for photos). Per slot, never per
/// library; runs off the async runtime.
async fn probe_geometry(slots: &mut [Slot]) -> Result<()> {
    let work: Vec<Slot> = slots.to_vec();
    let geometry = tokio::task::spawn_blocking(move || {
        work.iter().map(reel::probe_geometry).collect::<Vec<_>>()
    })
    .await
    .context("geometry probe thread panicked")?;
    for (slot, g) in slots.iter_mut().zip(geometry) {
        slot.geometry = g;
    }
    Ok(())
}

/// The picture size each hit renders in, for
/// [`reel::Signals::judge_fill`]: a video's stored display size, a photo's
/// upright size from the header of the file [`reel::photo_thumbnail`]
/// names (the same shape as the original the render decodes). Absent =
/// unknown: a never-probed video, or a photo whose file cannot be read.
async fn picture_sizes(
    repo: &AssetsRepo,
    hits: &[SearchResult],
    library_dir: &Path,
) -> Result<std::collections::HashMap<eidetic_core::AssetId, (u32, u32)>> {
    let (videos, photos): (Vec<&SearchResult>, Vec<&SearchResult>) =
        hits.iter().partition(|r| r.frame_ts.is_some());
    let ids: Vec<eidetic_core::AssetId> = videos.iter().map(|r| r.id).collect();
    let mut sizes = repo
        .fetch_pixel_sizes(&ids)
        .await
        .context("failed to load video sizes")?;
    let files: Vec<(eidetic_core::AssetId, PathBuf)> = photos
        .iter()
        .map(|r| (r.id, reel::photo_thumbnail(r, library_dir)))
        .collect();
    let read = tokio::task::spawn_blocking(move || {
        files
            .into_iter()
            .filter_map(|(id, f)| {
                eidetic_ingest::thumbnail::upright_dimensions(&f)
                    .ok()
                    .map(|d| (id, d))
            })
            .collect::<Vec<_>>()
    })
    .await
    .context("picture size thread panicked")?;
    sizes.extend(read);
    Ok(sizes)
}

/// Face-aware framing data (goals-v0.7.md phase 1b): which assets have
/// faces (auto framing: faces → follow them with a cover-crop; none →
/// scenic blur-fill), and the weighted horizontal face centre for videos.
pub(crate) async fn framing_focus(
    config: &Config,
    repo: &AssetsRepo,
    results: &[SearchResult],
) -> Result<std::collections::HashMap<eidetic_core::AssetId, f64>> {
    let mut focus = std::collections::HashMap::new();
    let faces_repo = eidetic_db::FacesRepo::new(
        eidetic_db::connect(config)
            .await
            .context("failed to connect to database")?,
    );
    for r in results {
        if focus.contains_key(&r.id) {
            continue;
        }
        let faces = faces_repo
            .fetch_face_boxes_for_asset(r.id)
            .await
            .context("failed to load faces for framing")?;
        if faces.is_empty() {
            continue;
        }
        // Photos only need presence (Ken Burns centres itself); videos get
        // a weighted horizontal centre when the pixel width is known.
        let mut fx = 0.5;
        if r.frame_ts.is_some()
            && let Some(width) = repo
                .fetch_by_id(r.id)
                .await
                .context("failed to load asset for framing")?
                .and_then(|d| d.pixel_width)
                .filter(|w| *w > 0)
        {
            let mut weight = 0.0f64;
            let mut cx = 0.0f64;
            for ((x, _, w, _), score) in &faces {
                cx += (x + w / 2.0) as f64 * *score as f64;
                weight += *score as f64;
            }
            if weight > 0.0 {
                fx = (cx / weight / width as f64).clamp(0.0, 1.0);
            }
        }
        focus.insert(r.id, fx);
    }
    Ok(focus)
}

// ---------------------------------------------------------------------------
// Edit ops: the structured mutations `reel edit` flags and the MCP edit_reel
// tool both compile down to.
// ---------------------------------------------------------------------------

/// One structured mutation of a cut list. `slot` numbers are 1-based
/// against the cut list as last printed; a batch resolves every number
/// against that same numbering before anything is applied, whatever order
/// the ops are listed in. A drop does not renumber later ops in the batch.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum EditOp {
    /// Protect a slot from swap/drop.
    Pin {
        slot: usize,
    },
    Unpin {
        slot: usize,
    },
    /// Set a slot's length in seconds, at least 0.3. A video slot must hold
    /// the new length from its in-point; a retime past the end of its clip
    /// is refused, naming the clip's length and the longest retime that
    /// fits. A slot any swap in the same edit replaces is checked by that
    /// swap against its new clip instead.
    Retime {
        slot: usize,
        secs: f64,
    },
    /// Set the transition INTO a slot's shot: cut, crossfade, dip, slide,
    /// whip — optionally with :secs (e.g. "crossfade:0.8") — or flash, a
    /// cut under a white flash ("flash", "flash:FADE" or
    /// "flash:FADE:STRENGTH", e.g. "flash:0.3:0.6"). The transition
    /// moves with the shot on reorder; the shot that ends up first has no
    /// joint, so its transition is ignored.
    Transition {
        slot: usize,
        style: String,
    },
    /// Turn a slot's picture clockwise by `degrees` (0, 90, 180, 270, or
    /// -90 for counter-clockwise), replacing any earlier turn; 0 undoes it.
    /// For footage whose content is sideways although its metadata is
    /// upright. Applies after swaps, so it turns the shot a swap in the
    /// same batch brings in.
    Rotate {
        slot: usize,
        degrees: i64,
    },
    /// Replace a slot's footage, keeping its length so beat sync survives:
    /// with the best library hit for a fresh `query`, or with the exact
    /// clip `asset` names from `start`, or (`start` alone) with the slot's
    /// own clip from a new in-point (a slip). Give a query, or an asset
    /// and/or a start, not both. Score 0 marks a clip placed by hand.
    Swap {
        slot: usize,
        /// A fresh search within the project's scope. It takes only a clip
        /// long enough to fill the slot, prefers shots that repeat nothing
        /// already in the reel and falls back to a repeat, which the cut
        /// list's similar_to then shows; when every match is shorter than
        /// the slot, the swap is refused.
        query: Option<String>,
        /// An exact clip: its asset id, a hash prefix of 8+ hex digits, its
        /// storage path, or its original filename (any case, extension
        /// optional, e.g. "IMG_2201"). Placed as asked, even outside the
        /// project's scope (the notes say so). A name several assets share
        /// is refused, listing them, unless exactly one is in the scope.
        asset: Option<String>,
        /// The in-point in seconds; a video without one starts at 0, and
        /// photos take none. The in-point plus the slot's length must fit
        /// in the clip. Given alone, it moves the slot's own in-point and
        /// keeps everything else (turn, score, framing).
        start: Option<f64>,
    },
    /// Remove a slot (later cuts move earlier).
    Drop {
        slot: usize,
    },
    /// Grade the whole reel: natural (none), vivid, warm, cool, film or
    /// mono. Project-wide, so it takes no slot. At most one per batch.
    Look {
        look: reel::Look,
    },
    /// The new order, as original slot numbers: must list every slot not
    /// dropped in this batch exactly once (e.g. drop 2 of 4, then order
    /// [4, 1, 3]). At most one per batch.
    Reorder {
        order: Vec<usize>,
    },
    /// Put a built-in effect (see list_effects) over the slots
    /// `first..=last`, with its params (an object; see its params_schema).
    /// At most one effect per slot. `seed` (default 0) seeds effects that
    /// draw anything random.
    AddEffect {
        effect: EffectKind,
        first: usize,
        last: usize,
        params: serde_json::Value,
        seed: Option<u32>,
    },
    /// Remove effect N (1-based, as the cut list numbers effects).
    RemoveEffect {
        effect: usize,
    },
    /// Replace effect N's params with new ones (the whole object; fields
    /// left out take their defaults).
    SetEffectParams {
        effect: usize,
        params: serde_json::Value,
    },
}

/// Carry `effects` through a batch's drops and reorder. `order` is the new
/// cut list as original 0-based indices (dropped ones absent) over `n`
/// slots. Each effect's surviving slots define its new range; one that
/// lost every slot is removed, and a range that lost some is reported,
/// with params that no longer fit it reset (see [`Effect::fit_range`])
/// unless `asked[k]` says effect `k`'s params come from this same edit:
/// those were written for the edited cut list, so they are checked
/// against it instead.
/// Refuses, naming the effect, a reorder that would split a range or move
/// another slot into it. Returns the effects and a note per change.
pub(crate) fn anchor_effects(
    effects: Vec<EffectUse>,
    asked: &[bool],
    n: usize,
    order: &[usize],
) -> Result<(Vec<EffectUse>, Vec<String>)> {
    let mut pos: Vec<Option<usize>> = vec![None; n];
    for (new, &old) in order.iter().enumerate() {
        pos[old] = Some(new);
    }
    let mut kept = Vec::with_capacity(effects.len());
    let mut notes = Vec::new();
    for (k, u) in effects.into_iter().enumerate() {
        let name = u.name(k + 1);
        let members: Vec<usize> = (u.first - 1..u.last).filter_map(|i| pos[i]).collect();
        let (Some(&lo), Some(&hi)) = (members.iter().min(), members.iter().max()) else {
            notes.push(format!("{name} covered only dropped slots and was removed"));
            continue;
        };
        anyhow::ensure!(
            hi - lo + 1 == members.len(),
            "the reorder would split {name} or move another slot into it: keep its slots \
             together, or remove the effect first"
        );
        let span = u.last - u.first + 1;
        let (first, last) = (lo + 1, hi + 1);
        let mut u = EffectUse { first, last, ..u };
        if members.len() < span {
            notes.push(format!(
                "{name} lost {} dropped slot(s) and now covers slots {first}-{last}",
                span - members.len()
            ));
            if !asked[k]
                && let Some(note) = u.effect.fit_range(first, last)
            {
                notes.push(format!("{name}: {note}"));
            }
        }
        kept.push(u);
    }
    Ok((kept, notes))
}

/// The swap winner among `hits` (search order), taken from the first
/// non-empty tier, sharp before soft within each:
///
/// 1. an unused asset, distinct from every other slot;
/// 2. a distinct moment of an asset already in the reel (another scene of
///    a used video) — still no repeat on screen, and never the footage
///    `replaced` is showing now;
/// 3. an unused asset that repeats a scene already placed;
/// 4. any positive hit long enough for the slot.
///
/// "Distinct" = not the same footage and not a near-duplicate by stored
/// embedding; a hit with no comparable embedding counts as distinct
/// (unknown is not a repeat). A swap that hands back a shot already on
/// screen — or a new file of the same scene — helps nobody, but a repeat
/// beats giving up, and the refreshed similar_to annotation shows it.
/// `sharp` is called lazily: it decodes pixels. Footage source and
/// exposure are left out on purpose: a swap is a request for this query's
/// best shot, and a received or dark one is what the editor may want.
/// Every tier takes only a hit [`reel::long_enough`] to fill the slot's
/// `secs`, since a swap keeps the slot's length.
pub(crate) fn choose_swap<'a>(
    hits: &'a [SearchResult],
    used: &std::collections::HashSet<eidetic_core::AssetId>,
    others: &[reel::MomentRef],
    replaced: reel::MomentRef,
    secs: f64,
    signals: &reel::Signals,
    sharp: impl Fn(&SearchResult) -> bool,
) -> Option<&'a SearchResult> {
    let positive = |h: &SearchResult| h.score > 0.0 && reel::long_enough(h, secs);
    let fresh = |h: &SearchResult| positive(h) && !used.contains(&h.id);
    // Moment-aware: the same footage as another slot is a repeat even when
    // nothing about it is embedded.
    let distinct = |h: &SearchResult| !signals.repeats_any(reel::MomentRef::of_hit(h), others);
    let new_moment = |h: &SearchResult| {
        positive(h) && distinct(h) && !signals.same_footage(reel::MomentRef::of_hit(h), replaced)
    };
    let tier = |ok: &dyn Fn(&SearchResult) -> bool| {
        hits.iter()
            .find(|h| ok(h) && sharp(h))
            .or_else(|| hits.iter().find(|h| ok(h)))
    };
    // Sure orientation first: a doubtful shot may render on its side.
    tier(&|h| fresh(h) && distinct(h) && !signals.is_doubtful(h.id))
        .or_else(|| tier(&|h| fresh(h) && distinct(h)))
        .or_else(|| tier(&new_moment))
        .or_else(|| tier(&fresh))
        .or_else(|| tier(&positive))
}

/// The shot for one narration span, from that span's hits (search order).
/// Diversity only ever chooses among the semantically eligible hits — the
/// same weak-tail rules as every planner ([`reel::strong_prefix`]) — so a
/// relevant repeat always beats an unrelated alternative: eligible,
/// distinct from every shot already placed and not the previous asset →
/// eligible and not the previous asset → the best hit. Distinct = not the
/// same footage and not within the model's near-duplicate threshold by stored
/// embedding; unknown embeddings count as distinct. Scarcity falls through
/// to a repeat, which the finished cut list's similar_to then shows. Like
/// swaps, it does not look at footage source or exposure: each span's few
/// hits are chosen for what is being said. Every tier, the best-hit
/// fallback included, takes only a hit [`reel::long_enough`] to fill the
/// span's `secs`.
pub(crate) fn choose_voiceover<'a>(
    hits: &'a [SearchResult],
    prev: Option<eidetic_core::AssetId>,
    placed: &[reel::MomentRef],
    signals: &reel::Signals,
    secs: f64,
) -> Option<&'a SearchResult> {
    let eligible = reel::strong_prefix(hits);
    let fits = |h: &SearchResult| reel::long_enough(h, secs);
    let not_prev = |h: &SearchResult| fits(h) && Some(h.id) != prev;
    let distinct = |h: &SearchResult| !signals.repeats_any(reel::MomentRef::of_hit(h), placed);
    // Sure orientation first: a doubtful shot may render on its side.
    eligible
        .iter()
        .find(|h| not_prev(h) && distinct(h) && !signals.is_doubtful(h.id))
        .or_else(|| eligible.iter().find(|h| not_prev(h) && distinct(h)))
        .or_else(|| eligible.iter().find(|h| not_prev(h)))
        .or_else(|| hits.iter().find(|h| fits(h)))
}

/// The swap `reel edit --swap SLOT VALUE` asks for, by the first rule that
/// fits VALUE:
///
/// 1. `@TIME`: a slip, the slot's own clip from TIME;
/// 2. `CLIP@TIME`, with CLIP free of whitespace and TIME valid: that clip
///    from TIME (never a search, so a CLIP that names nothing is refused);
/// 3. a value free of whitespace that names a clip in the library
///    ([`AssetsRepo::find_assets`]): that clip, from 0 for a video;
/// 4. anything else: a search, as `query`.
///
/// TIME is seconds (12.5) or minutes:seconds (0:12.5). Which clip a name
/// means, and every refusal, is settled by [`apply_ops`]. The library is
/// read only for rule 3, and only when its database exists.
pub async fn cli_swap(slot: usize, value: &str, config: &Config) -> Result<EditOp> {
    let value = value.trim();
    let swap = |query: Option<String>, asset: Option<String>, start: Option<f64>| EditOp::Swap {
        slot,
        query,
        asset,
        start,
    };
    if let Some(time) = value.strip_prefix('@') {
        let start = reel::parse_time(time).with_context(|| format!("--swap {slot} {value}"))?;
        return Ok(swap(None, None, Some(start)));
    }
    let bare = !value.is_empty() && !value.contains(char::is_whitespace);
    if bare
        && let Some((clip, time)) = value.rsplit_once('@')
        && !clip.is_empty()
        && let Ok(start) = reel::parse_time(time)
    {
        return Ok(swap(None, Some(clip.to_string()), Some(start)));
    }
    if bare && config.database_path.exists() {
        let repo = AssetsRepo::new(
            eidetic_db::connect(config)
                .await
                .context("failed to connect to database")?,
        );
        if !repo
            .find_assets(value)
            .await
            .context("failed to look up the clip")?
            .is_empty()
        {
            return Ok(swap(None, Some(value.to_string()), None));
        }
    }
    Ok(swap(Some(value.to_string()), None, None))
}

/// What a swap op asks for, read from its fields (see [`EditOp::Swap`]).
enum SwapTo {
    /// A fresh search within the scope, avoiding repeats and the assets
    /// the local screen flagged private.
    Query(String),
    /// The clip `needle` names, from `start` (a video without one starts
    /// at 0; photos take none).
    Clip { needle: String, start: Option<f64> },
    /// The slot's own clip from a new in-point.
    Slip(f64),
}

/// What an edit's messages call a slot's clip: its original filename, or
/// its source path when the name is unknown.
fn clip_name(slot: &Slot) -> String {
    slot.filename
        .clone()
        .unwrap_or_else(|| slot.source.display().to_string())
}

/// The `media` seconds of the clip `name`, refusing an unknown length and
/// an in-point `start` from which slot `n`'s `span` seconds do not fit
/// (naming the latest in-point that does).
fn check_fit(n: usize, name: &str, media: Option<f64>, span: f64, start: f64) -> Result<f64> {
    let media = media.with_context(|| {
        format!(
            "swap {n}: the length of {name} is unknown (none stored, and its file could not be \
             probed), so the in-point cannot be checked"
        )
    })?;
    anyhow::ensure!(
        media + 1e-6 >= span,
        "swap {n}: {name} is {media:.1} s long, shorter than slot {n}'s {span:.1} s; a swap \
         keeps the slot's length (beat sync), so pick a longer clip or retime the slot"
    );
    // Floored to a tenth, so the value printed is itself a valid in-point.
    let latest = ((media - span) * 10.0 + 1e-6).floor() / 10.0;
    anyhow::ensure!(
        start + span <= media + 1e-6,
        "swap {n}: in-point {start} s plus slot {n}'s {span:.1} s runs past the end of {name} \
         ({media:.1} s); the latest in-point is {latest:.1} s"
    );
    Ok(media)
}

/// Refuse a retime of video slot `n` to `secs` that runs past the end of
/// its clip `name` (`media` seconds long, the slot starting `start` into
/// it), naming both lengths and the longest retime the clip holds.
fn check_retime(n: usize, name: &str, media: f64, start: f64, secs: f64) -> Result<()> {
    if start + secs <= media + 1e-6 {
        return Ok(());
    }
    // Floored to a tenth, so the value printed is itself a valid length.
    let room = ((media - start) * 10.0 + 1e-6).floor() / 10.0;
    let fix = if room >= reel::MIN_SLOT_SECS {
        format!("retime it to {room:.1} s or less")
    } else {
        format!("move its in-point earlier (--swap {n} @TIME)")
    };
    anyhow::bail!(
        "retime {n} to {secs} s: {name} is {media:.1} s long and slot {n} starts {start:.1} s \
         in, so it holds at most {:.1} s; {fix}, or swap in a longer clip; nothing was changed",
        room.max(0.0)
    )
}

/// A video's length in seconds: the library's stored value, else probed
/// from `path` off the async executor (ffprobe blocks); None when neither
/// knows it.
async fn media_length(stored: Option<f64>, path: &Path) -> Result<Option<f64>> {
    if stored.is_some() {
        return Ok(stored);
    }
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        eidetic_ingest::video::probe(&path)
            .ok()
            .flatten()
            .and_then(|p| p.duration_secs)
    })
    .await
    .context("probe thread panicked")
}

/// `taken 2023-07-14`, or `imported …` for an undated asset.
fn dated(d: &eidetic_db::AssetDetail) -> String {
    match d.date_taken {
        Some(t) => format!("taken {}", t.format("%Y-%m-%d")),
        None => format!("imported {}", d.imported_at.format("%Y-%m-%d")),
    }
}

/// One candidate of an ambiguous clip name: id, filename, date, place and
/// what it is.
fn candidate_line(d: &eidetic_db::AssetDetail) -> String {
    let mut parts: Vec<&str> = [&d.place, &d.admin1, &d.country_name]
        .into_iter()
        .flatten()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    parts.dedup();
    let place = if parts.is_empty() {
        "no place".to_string()
    } else {
        parts.join(", ")
    };
    let kind = match d.mime_type.as_deref() {
        Some(m) if m.starts_with("video/") => match d.duration_secs {
            Some(s) => format!("video {s:.1} s"),
            None => "video, length unknown".to_string(),
        },
        Some(m) if m.starts_with("image/") => "photo".to_string(),
        Some(m) => m.to_string(),
        None => "no type recorded".to_string(),
    };
    format!(
        "  {}  {}  {}  {place}  {kind}",
        d.id,
        d.original_filename,
        dated(d)
    )
}

/// The asset an exact swap of slot `n` names (see [`EditOp::Swap`]'s
/// `asset`), with a note when it lies outside the project's scope. With an
/// in-point (`timed`) photos are set aside, so a Live Photo's still and
/// movie resolve to the movie. One candidate is taken; among several, the
/// one inside the scope; otherwise the refusal lists them by id.
async fn resolve_clip(
    repo: &AssetsRepo,
    scope: &Scope,
    n: usize,
    needle: &str,
    timed: bool,
) -> Result<(eidetic_db::AssetDetail, Option<String>)> {
    let found = repo
        .find_assets(needle)
        .await
        .context("failed to look up the clip")?;
    anyhow::ensure!(
        !found.is_empty(),
        "swap {n}: no clip matches {needle:?} (looked for an asset id, a hash prefix of 8+ hex \
         digits, a storage path and an original filename, any case, extension optional)"
    );
    let photo = |d: &eidetic_db::AssetDetail| {
        d.mime_type
            .as_deref()
            .is_some_and(|m| m.starts_with("image/"))
    };
    let mut candidates = found;
    if timed {
        if let [only] = candidates.as_slice()
            && photo(only)
        {
            anyhow::bail!(
                "swap {n}: {} is a photo; photos take no in-point",
                only.original_filename
            );
        }
        candidates.retain(|d| !photo(d));
        anyhow::ensure!(
            !candidates.is_empty(),
            "swap {n}: {needle:?} names only photos; photos take no in-point"
        );
    }
    let inside = repo
        .fetch_filtered_ids(&scope.filters(None, None))
        .await
        .context("failed to look up the scope")?;
    let in_scope =
        |d: &eidetic_db::AssetDetail| inside.as_ref().is_none_or(|ids| ids.contains(&d.id));
    let pick = if candidates.len() == 1 {
        candidates.remove(0)
    } else {
        let (mut within, outside): (Vec<_>, Vec<_>) =
            candidates.into_iter().partition(|d| in_scope(d));
        let list = |ds: &[eidetic_db::AssetDetail]| {
            ds.iter().map(candidate_line).collect::<Vec<_>>().join("\n")
        };
        match within.len() {
            1 => within.remove(0),
            0 => anyhow::bail!(
                "swap {n}: {needle:?} matches {} clips, none of them{}; name one by its asset \
                 id:\n{}",
                outside.len(),
                scope.within(),
                list(&outside)
            ),
            k => anyhow::bail!(
                "swap {n}: {needle:?} matches {k} clips{}; name one by its asset id:\n{}",
                scope.within(),
                list(&within)
            ),
        }
    };
    let note = (!in_scope(&pick)).then(|| {
        format!(
            "swap {n}: {} ({}) is outside the project's scope ({scope}); placed as asked",
            pick.original_filename,
            dated(&pick)
        )
    });
    Ok((pick, note))
}

/// The slot an exact swap puts in place of slot `i`: the clip `needle`
/// names ([`resolve_clip`]) from `start`, keeping the slot's length and
/// joint, framed and stood upright as a planned shot is, with score 0
/// (placed by hand). Refused, with the numbers, when the slot's length does
/// not fit in the clip from `start`, and when the clip is a referenced
/// original that cannot be read now (ADR-0016); one that can is read where
/// its file is now. Returns the slot, the scope note and the clip's hash.
async fn exact_slot(
    proj: &ReelProject,
    i: usize,
    needle: &str,
    start: Option<f64>,
    config: &Config,
    repo: &AssetsRepo,
    model_id: &str,
) -> Result<(Slot, Option<String>, eidetic_core::Sha256)> {
    let n = i + 1;
    let old = &proj.slots[i];
    let (mut d, note) = resolve_clip(repo, &proj.scope, n, needle, start.is_some()).await?;
    if d.referenced {
        let roots = repo.roots();
        let snapshot = roots.snapshot_for(&[d.id]).await?;
        match roots.originals(&[d.id], &snapshot).await?.remove(&d.id) {
            Some(eidetic_db::Original::Path(path)) => d.storage_path = path,
            Some(eidetic_db::Original::Offline(offline)) => anyhow::bail!(
                "swap {n}: {} {offline}; or name another clip; nothing was changed",
                d.original_filename
            ),
            None => {}
        }
    }
    let hash = d.hash.clone();
    let name = d.original_filename.clone();
    let mime = d.mime_type.clone().unwrap_or_default();
    let span = old.duration;
    let mut slot = if mime.starts_with("video/") {
        let t = start.unwrap_or(0.0);
        let stored = media_length(d.duration_secs, &d.storage_path).await?;
        let media = check_fit(n, &name, stored, span, t)?;
        // Framing reads a video's faces only for a hit with a moment.
        let r = SearchResult {
            frame_ts: Some(t),
            duration_secs: Some(media),
            ..SearchResult::from(d)
        };
        let focus = framing_focus(config, repo, std::slice::from_ref(&r)).await?;
        reel::video_slot(&r, t, span, focus.get(&r.id).copied())
    } else if mime.starts_with("image/") {
        let r = SearchResult::from(d);
        let focus = framing_focus(config, repo, std::slice::from_ref(&r)).await?;
        reel::fill_span(&r, span, &std::collections::HashMap::new(), &focus)
    } else {
        anyhow::bail!(
            "swap {n}: {name} is neither a photo nor a video ({})",
            if mime.is_empty() {
                "no type recorded"
            } else {
                &mime
            }
        )
    };
    // The footage changes, not the edit decision: the joint stays.
    slot.transition_in = old.transition_in;
    slot.filename = Some(name);
    probe_geometry(std::slice::from_mut(&mut slot)).await?;
    let signals = load_signals(repo, model_id, &[reel::MomentRef::of_slot(&slot)]).await?;
    stand_upright(std::slice::from_mut(&mut slot), &signals);
    Ok((slot, note, hash))
}

/// Move video slot `i`'s in-point to `start`, changing nothing else: the
/// clip, its turn, sideways note, score and framing stay. The exposure mark
/// goes, since the frame it measured may no longer be on screen. Refused,
/// with the numbers, when the slot's length does not fit in the clip from
/// `start`.
async fn slip(slot: &mut Slot, i: usize, start: f64, repo: &AssetsRepo) -> Result<()> {
    let n = i + 1;
    anyhow::ensure!(
        slot.kind == reel::SlotKind::Video,
        "swap {n}: slot {n} is a photo; it has no in-point to move"
    );
    let stored = repo
        .fetch_by_id(slot.asset)
        .await
        .context("failed to look up the slot's clip")?
        .and_then(|d| d.duration_secs);
    let name = clip_name(slot);
    let media = media_length(stored, &slot.source).await?;
    check_fit(n, &name, media, slot.duration, start)?;
    eprintln!(
        "slot {n}: {name} from {} -> from {}",
        reel::clock(slot.start),
        reel::clock(start)
    );
    slot.start = start;
    slot.exposure = None;
    Ok(())
}

/// The edit `reel edit` saves: `ops` applied to `proj` ([`apply_ops`]),
/// then its output made absolute so the saved file renders from any
/// working directory. The reel page's swap saves through here too, so both
/// save the same file for the same swap.
pub(crate) async fn edit_for_save(
    proj: &mut ReelProject,
    ops: &[EditOp],
    config: &Config,
    embed: &TextEmbedder,
) -> Result<Vec<String>> {
    let notes = apply_ops(proj, ops, config, embed).await?;
    proj.output = std::path::absolute(&proj.output).unwrap_or_else(|_| proj.output.clone());
    Ok(notes)
}

/// Apply a batch of ops to a project, in the documented fixed order:
/// pin/unpin → retime → transition → swap → rotate → drop → reorder, every slot
/// number meaning the ORIGINAL position. Pins apply first, so a batch that
/// pins a slot also refuses to swap or drop it, and one that unpins it
/// allows both. Effect ops (numbered against the effect list before the
/// call) apply as remove, set params, add, their ranges in original slot
/// numbers too, and every range then follows the drops and the reorder
/// (see [`anchor_effects`]); the effects are checked against the edited
/// cut list before any swap searches, and a text-behind-subject or
/// subject-pop that was set or added, or whose slot's footage an op
/// changed, is checked on its footage last (see [`check_cutouts`]). Any
/// error leaves `proj` partly
/// mutated in memory; callers save only on success. Progress and swap
/// decisions go to stderr; what the caller should report about the edit
/// (an effect removed or shrunk, an ignored transition) is returned as
/// notes, and the caller prints (or returns) the new cut list. A retime of
/// a video past the end of its clip (its stored length, else probed) is
/// refused ([`check_retime`]). Query swaps search within the project's
/// scope, their queries embedded by `embed`, take only clips long enough
/// for the slot, avoid repeats ([`choose_swap`]) and never take an asset
/// the local screen flagged private ([`OfflineGate`]). An
/// exact swap places the clip it names ([`resolve_clip`]) and a slip moves
/// a slot's in-point; neither loads a model nor passes the sharpness gate
/// or the private-flag gate, and each is refused when the slot's length
/// does not fit in its clip. An exact swap of an asset the local screen
/// flagged is placed as asked, with a note naming its mark (never the
/// model's reason). A retime of a
/// slot any swap replaces is checked by that swap, against its new clip.
/// Every swap, in listed order, sees the
/// swaps before it. Every edit, even one with no ops, also points a photo slot
/// that names its medium thumbnail (a project saved before renders read
/// originals) back at its original, looked up by its asset, with a note;
/// an effect that draws a cutout on such a slot is checked again, and names
/// every slot saved without its original filename. Slots of
/// referenced originals are pointed at where their files are now
/// ([`resolve_originals`]); an offline slot is a note, unless an op has to
/// read its footage (a video retime, a cutout check), which is refused.
/// Swaps never pick an offline asset ([`OfflineGate`]), and an exact swap
/// refuses an offline clip.
pub async fn apply_ops(
    proj: &mut ReelProject,
    ops: &[EditOp],
    config: &Config,
    embed: &TextEmbedder,
) -> Result<Vec<String>> {
    use std::collections::{HashMap, HashSet};

    let n = proj.slots.len();
    let fx_count = proj.effects.len();
    let fx_idx = |op: &str, effect: usize| -> Result<usize> {
        anyhow::ensure!(
            (1..=fx_count).contains(&effect),
            "{op}: no effect {effect}; the project has {fx_count} effect(s)"
        );
        Ok(effect - 1)
    };
    let mut notes = Vec::new();
    let idx = |slot: usize| -> Result<usize> {
        anyhow::ensure!(
            (1..=n).contains(&slot),
            "no slot {slot}; the cut list has {n} slot(s)"
        );
        Ok(slot - 1)
    };

    // Resolve and validate everything up front so a bad op fails before
    // any mutation.
    let mut pins = Vec::new();
    let mut unpins = Vec::new();
    let mut retimes = Vec::new();
    let mut transitions = Vec::new();
    let mut rotations = Vec::new();
    let mut swaps: Vec<(usize, SwapTo)> = Vec::new();
    let mut drops: HashSet<usize> = HashSet::new();
    let mut reorder: Option<Vec<usize>> = None;
    let mut look: Option<reel::Look> = None;
    let mut removed: HashSet<usize> = HashSet::new();
    let mut set_params: Vec<(usize, Effect)> = Vec::new();
    let mut added: Vec<EffectUse> = Vec::new();
    for op in ops {
        match op {
            EditOp::AddEffect {
                effect,
                first,
                last,
                params,
                seed,
            } => {
                anyhow::ensure!(
                    params.is_object(),
                    "add_effect {effect}: params must be a JSON object, got {params}"
                );
                added.push(EffectUse {
                    effect: Effect::new(*effect, params.clone())
                        .map_err(|e| anyhow::anyhow!("add_effect: {e}"))?,
                    first: *first,
                    last: *last,
                    seed: seed.unwrap_or(0),
                });
            }
            EditOp::RemoveEffect { effect } => {
                let i = fx_idx("remove_effect", *effect)?;
                anyhow::ensure!(
                    removed.insert(i),
                    "remove_effect: effect {effect} is removed twice"
                );
            }
            EditOp::SetEffectParams { effect, params } => {
                let i = fx_idx("set_effect_params", *effect)?;
                anyhow::ensure!(
                    !set_params.iter().any(|(j, _)| *j == i),
                    "set_effect_params: effect {effect} is set twice"
                );
                anyhow::ensure!(
                    params.is_object(),
                    "set_effect_params {effect}: params must be a JSON object, got {params}"
                );
                let kind = proj.effects[i].effect.kind();
                let e = Effect::new(kind, params.clone())
                    .map_err(|e| anyhow::anyhow!("set_effect_params {effect}: {e}"))?;
                set_params.push((i, e));
            }
            EditOp::Pin { slot } => pins.push(idx(*slot)?),
            EditOp::Unpin { slot } => unpins.push(idx(*slot)?),
            EditOp::Retime { slot, secs } => {
                anyhow::ensure!(
                    *secs >= reel::MIN_SLOT_SECS,
                    "retime {slot} to {secs}s: slots shorter than {}s read as glitches",
                    reel::MIN_SLOT_SECS
                );
                retimes.push((idx(*slot)?, *secs));
            }
            EditOp::Transition { slot, style } => {
                transitions.push((idx(*slot)?, reel::Transition::parse(style)?));
            }
            EditOp::Rotate { slot, degrees } => {
                rotations.push((idx(*slot)?, reel::parse_rotation(*degrees)?));
            }
            EditOp::Swap {
                slot,
                query,
                asset,
                start,
            } => {
                let i = idx(*slot)?;
                if let Some(t) = start {
                    anyhow::ensure!(
                        t.is_finite() && *t >= 0.0,
                        "swap {slot}: start {t} is not an in-point; give seconds, 0 or more"
                    );
                }
                let to = match (query, asset, *start) {
                    (Some(_), Some(_), _) | (Some(_), None, Some(_)) => anyhow::bail!(
                        "swap {slot}: give a query, or an asset with an optional start, not both"
                    ),
                    (Some(q), None, None) => SwapTo::Query(q.clone()),
                    (None, Some(a), start) => {
                        anyhow::ensure!(
                            !a.trim().is_empty(),
                            "swap {slot}: the asset is empty; give an asset id, a hash prefix, \
                             a storage path or an original filename"
                        );
                        SwapTo::Clip {
                            needle: a.trim().to_string(),
                            start,
                        }
                    }
                    (None, None, Some(t)) => SwapTo::Slip(t),
                    (None, None, None) => {
                        anyhow::bail!("swap {slot}: needs a query, an asset or a start")
                    }
                };
                anyhow::ensure!(
                    !swaps.iter().any(|(j, _)| *j == i),
                    "slot {slot} is swapped twice; give one swap per slot"
                );
                swaps.push((i, to));
            }
            EditOp::Drop { slot } => {
                drops.insert(idx(*slot)?);
            }
            EditOp::Look { look: l } => {
                anyhow::ensure!(look.is_none(), "at most one look per edit");
                look = Some(*l);
            }
            EditOp::Reorder { order } => {
                anyhow::ensure!(reorder.is_none(), "at most one reorder per edit");
                reorder = Some(
                    order
                        .iter()
                        .map(|&s| idx(s))
                        .collect::<Result<Vec<usize>>>()?,
                );
            }
        }
    }
    if let Some((i, _)) = set_params.iter().find(|(i, _)| removed.contains(i)) {
        anyhow::bail!(
            "effect {} is both removed and given new params; do one",
            i + 1
        );
    }

    // Drops and the reorder both work over ORIGINAL indices: the reorder
    // must name each surviving slot exactly once. Pure, so it is settled
    // before anything changes.
    let survivors: Vec<usize> = (0..n).filter(|i| !drops.contains(i)).collect();
    let order = match reorder {
        None => survivors,
        Some(idxs) => {
            let mut sorted = idxs.clone();
            sorted.sort_unstable();
            anyhow::ensure!(
                sorted == survivors,
                "the reorder must list each remaining slot exactly once ({} slot(s): {})",
                survivors.len(),
                survivors
                    .iter()
                    .map(|i| (i + 1).to_string())
                    .collect::<Vec<_>>()
                    .join(",")
            );
            idxs
        }
    };
    anyhow::ensure!(
        !order.is_empty(),
        "every slot was dropped; nothing left to render"
    );

    for i in pins {
        proj.slots[i].pinned = true;
    }
    for i in unpins {
        proj.slots[i].pinned = false;
    }
    for &i in &drops {
        anyhow::ensure!(
            !proj.slots[i].pinned,
            "slot {} is pinned; unpin it first if you really want to drop it",
            i + 1
        );
    }
    for (i, _) in &swaps {
        anyhow::ensure!(
            !proj.slots[*i].pinned,
            "slot {} is pinned; unpin it first if you really want to swap it",
            i + 1
        );
    }

    // Slots of referenced originals read their files where they are now; a
    // slot whose original is offline keeps its footage and is noted, and an
    // op that has to read that footage is refused below.
    let repo = AssetsRepo::new(
        eidetic_db::connect(config)
            .await
            .context("failed to connect to database")?,
    );
    let resolved = resolve_originals(&mut proj.slots, &repo).await?;
    notes.extend(resolved.notes);
    let offline: HashMap<usize, eidetic_db::Offline> = resolved.offline.into_iter().collect();
    let mut hashes = resolved.hashes;
    // A slip keeps the slot's own (offline) clip; only a swap to other
    // footage takes an offline slot out of the edit's way.
    let swapped: HashSet<usize> = swaps
        .iter()
        .filter(|(_, to)| !matches!(to, SwapTo::Slip(_)))
        .map(|(i, _)| *i)
        .collect();
    for (i, o) in &offline {
        if !swapped.contains(i) && !drops.contains(i) {
            notes.push(format!(
                "slot {}: {o}; it renders once its original is back (or swap the slot)",
                i + 1
            ));
        }
    }

    // Photo slots of a project saved before renders read originals, which
    // name the photo's medium thumbnail: each is pointed back at its
    // original below, which changes the footage its effects are checked on.
    // An offline one keeps its thumbnail: its stored path cannot be read.
    let mut legacy: Vec<usize> = (0..n)
        .filter(|&i| {
            proj.slots[i].kind != reel::SlotKind::Video
                && !offline.contains_key(&i)
                && reel::legacy_thumbnail(&proj.slots[i].source).is_some()
        })
        .collect();

    // The ops that change what a slot shows: an effect that draws a cutout
    // on one of those slots is sampled again, as if just added.
    let reframed: HashMap<usize, String> = legacy
        .iter()
        .map(|i| (*i, format!("slot {}'s original", i + 1)))
        .chain(
            retimes
                .iter()
                .map(|(i, _)| (*i, format!("retime {}", i + 1))),
        )
        .chain(
            rotations
                .iter()
                .map(|(i, _)| (*i, format!("rotate {}", i + 1))),
        )
        .chain(swaps.iter().map(|(i, _)| (*i, format!("swap {}", i + 1))))
        .collect();

    // Before the retimes and swaps, so every message about a slot's clip
    // names it by its filename rather than its storage path.
    name_slots(&repo, &mut proj.slots).await?;

    // A retimed video must hold its new length from its in-point. A swapped
    // slot is left out: its swap checks the new length against the clip it
    // ends on. An offline video cannot be measured.
    let reswapped: HashSet<usize> = swaps.iter().map(|(i, _)| *i).collect();
    let measured: Vec<(usize, f64)> = retimes
        .iter()
        .copied()
        .filter(|(i, _)| proj.slots[*i].kind == reel::SlotKind::Video && !reswapped.contains(i))
        .collect();
    for (i, _) in &measured {
        if let Some(o) = offline.get(i) {
            anyhow::bail!(
                "retime {}: {}; nothing was changed",
                i + 1,
                offline_slot(*i, o)
            );
        }
    }
    for (i, secs) in measured {
        let slot = &proj.slots[i];
        let stored = repo
            .fetch_by_id(slot.asset)
            .await
            .context("failed to look up the slot's clip")?
            .and_then(|d| d.duration_secs);
        // An unknown length cannot be checked, and is taken as long enough.
        if let Some(media) = media_length(stored, &slot.source).await? {
            check_retime(i + 1, &clip_name(slot), media, slot.start, secs)?;
        }
    }

    let mut retimed_video = false;
    for (i, secs) in retimes {
        let slot = &mut proj.slots[i];
        retimed_video |= slot.kind == reel::SlotKind::Video;
        slot.duration = secs;
    }

    // A transition belongs to its shot and travels with it through the
    // reorder below; only the shot that ends up first has no joint.
    let transitioned: HashSet<usize> = transitions.iter().map(|(i, _)| *i).collect();
    for (i, t) in transitions {
        proj.slots[i].transition_in = t;
    }

    // Effects, in original slot numbers, then carried through the drops and
    // the reorder. They are checked against the edited cut list before a
    // swap loads anything: the ranges first, which is all the carrying
    // needs, then the limits on the result, so a drop in the same batch can
    // bring a range back inside them. A swap keeps its slot's length; the
    // final cut list is checked again below, beats included.
    // Each effect with the op that set or added it in this edit: those
    // uses keep their params where anchoring would fit them, and their
    // footage is sampled below.
    let mut fx: Vec<(EffectUse, Option<String>)> =
        proj.effects.iter().cloned().map(|u| (u, None)).collect();
    for (i, e) in set_params {
        fx[i] = (
            EffectUse {
                effect: e,
                ..fx[i].0.clone()
            },
            Some(format!("set_effect_params {}", i + 1)),
        );
    }
    let (fx, fresh): (Vec<EffectUse>, Vec<Option<String>>) = fx
        .into_iter()
        .enumerate()
        .filter(|(k, _)| !removed.contains(k))
        .map(|(_, p)| p)
        .chain(
            added
                .into_iter()
                .map(|u| (u, Some("add_effect".to_string()))),
        )
        .unzip();
    let asked: Vec<bool> = fresh.iter().map(Option::is_some).collect();
    let refused = |e: eidetic_render::Error| {
        anyhow::anyhow!(
            "{e}; nothing was changed (retime or drop slots, move the effect with \
             remove_effect and add_effect, or remove it)"
        )
    };
    // Only the ranges before the drops and the reorder (anchoring needs
    // them inside the list), so a drop in the same batch can bring a range
    // back inside its limits; slot counts, seconds, joints and the shapes
    // list are checked once the edit is applied.
    effects::check_ranges(&fx, n).map_err(refused)?;
    // Inside the list, now that the ranges passed.
    let sampled = rechecked(&fx, fresh, &reframed);
    let (fx, fx_notes) = anchor_effects(fx, &asked, n, &order)?;
    effects::check(
        &fx,
        &reel::effect_spans(order.iter().map(|&i| &proj.slots[i])),
    )
    .map_err(refused)?;
    proj.effects = fx;
    notes.extend(fx_notes);

    // A retime moves a video slot's midpoint — the moment its motion and
    // similar_to are read at — and a swap changes which shots repeat, so
    // either one re-annotates the whole list once, after the swaps. Finding
    // a photo's original needs the library too, as does naming a slot saved
    // without its filename, when there is a library to ask.
    let reannotate = retimed_video || !swaps.is_empty();

    if !swaps.is_empty() {
        let repo = &repo;
        let queries: Vec<String> = swaps
            .iter()
            .filter_map(|(_, to)| match to {
                SwapTo::Query(q) => Some(q.clone()),
                SwapTo::Clip { .. } | SwapTo::Slip(_) => None,
            })
            .collect();
        let searches = !queries.is_empty();
        // Only a search needs the model and a scope that holds something;
        // an exact pick or a slip loads neither.
        let (model_id, mut embs) = if !searches {
            let (model_id, _) = eidetic_ml::active_model()
                .context("failed to resolve the active embedding model")?;
            (model_id, Vec::new().into_iter())
        } else {
            repo.check_model(eidetic_ml::active_model()?.0).await?;
            require_in_scope(repo, &proj.scope, "nothing was changed").await?;
            let (model_id, embs) = embed_texts(embed, queries)
                .await?
                .context("failed to embed swap queries")?;
            (model_id, embs.into_iter())
        };

        let mut used: std::collections::HashSet<eidetic_core::AssetId> =
            proj.slots.iter().map(|s| s.asset).collect();
        // Only a search is gated: an exact pick or a slip places what it
        // names, so neither probes the roots nor reads the private flags.
        let mut gate = match searches {
            true => Some(OfflineGate::new(repo).await?),
            false => None,
        };
        let filters = gate
            .as_ref()
            .map(|g| g.filters(proj.scope.filters(None, None)));
        let within = proj.scope.within();

        for (i, to) in &swaps {
            let query = match to {
                SwapTo::Query(q) => q,
                SwapTo::Clip { needle, start } => {
                    let (slot, note, hash) =
                        exact_slot(proj, *i, needle, *start, config, repo, model_id).await?;
                    notes.extend(note);
                    hashes.insert(slot.asset, hash);
                    let old = &proj.slots[*i];
                    eprintln!("slot {}: {} -> {}", i + 1, old.describe(), slot.describe());
                    used.insert(slot.asset);
                    proj.slots[*i] = slot;
                    continue;
                }
                SwapTo::Slip(start) => {
                    slip(&mut proj.slots[*i], *i, *start, repo).await?;
                    continue;
                }
            };
            let emb = embs
                .next()
                .expect("one embedding per query swap, in the same order");
            let (gate, filters) = (
                gate.as_mut().expect("a query swap builds the gate"),
                filters.as_ref().expect("a query swap builds the gate"),
            );
            let hits = gate
                .search(repo, query, &emb, model_id, 20, filters)
                .await
                .context("swap search failed")?;
            // Near-duplicate screening compares each hit's matched moment
            // with every OTHER slot as it stands now (earlier swaps in this
            // batch included; the slot being replaced excluded).
            // Keys carry asset + moment, so a hit from video A at 20s and a
            // slot of A at 2s keep their own signals.
            let other_moments: Vec<reel::MomentRef> = proj
                .slots
                .iter()
                .enumerate()
                .filter(|(j, _)| j != i)
                .map(|(_, s)| reel::MomentRef::of_slot(s))
                .collect();
            let replaced = reel::MomentRef::of_slot(&proj.slots[*i]);
            let mut keys = result_keys(&hits);
            keys.extend(other_moments.iter().copied());
            keys.push(replaced);
            let signals = load_signals(repo, model_id, &keys).await?;
            let lib = config.paths.library_dir.clone();
            // Each candidate's frame is decoded once; the chosen hit's
            // exposure marks its slot.
            let screened = std::cell::RefCell::new(std::collections::HashMap::new());
            let secs = proj.slots[*i].duration;
            let hit = choose_swap(
                &hits,
                &used,
                &other_moments,
                replaced,
                secs,
                &signals,
                |h| {
                    screened
                        .borrow_mut()
                        .entry(reel::MomentRef::of_hit(h).key())
                        .or_insert_with(|| reel::screen_hit(h, &lib, reel::MIN_SHARPNESS))
                        .0
                },
            )
            .ok_or_else(|| {
                let positive = hits.iter().filter(|h| h.score > 0.0).count();
                gate.short(if positive == 0 {
                    format!("nothing in the library matches {query:?}{within}")
                } else {
                    format!(
                        "swap {n}: every match for {query:?}{within} ({positive} clip(s)) is \
                         shorter than slot {n}'s {secs:.1} s, and a swap keeps the slot's \
                         length; retime the slot or search for something else; nothing was \
                         changed",
                        n = i + 1
                    )
                })
            })?;
            hashes.insert(hit.id, hit.hash.clone());
            let scenes = fetch_scenes(repo, std::slice::from_ref(hit)).await?;
            let focus = framing_focus(config, repo, std::slice::from_ref(hit)).await?;
            let old = &proj.slots[*i];
            let mut slot = reel::fill_span(hit, old.duration, &scenes, &focus);
            slot.exposure = screened
                .borrow()
                .get(&reel::MomentRef::of_hit(hit).key())
                .and_then(|&(_, clipped)| clipped);
            // A swap replaces the footage, not the edit decision: the
            // slot keeps its joint, and its length (the hit is long enough).
            slot.transition_in = old.transition_in;
            probe_geometry(std::slice::from_mut(&mut slot)).await?;
            stand_upright(std::slice::from_mut(&mut slot), &signals);
            name_slots(repo, std::slice::from_mut(&mut slot)).await?;
            used.insert(slot.asset);
            eprintln!("slot {}: {} -> {}", i + 1, old.describe(), slot.describe());
            proj.slots[*i] = slot;
        }
    }

    // After the swaps, so a batch can bring a shot in and turn it upright.
    for (i, deg) in rotations {
        proj.slots[i].rotate = deg;
        // A turn by hand settles what detection suggested.
        proj.slots[i].sideways = None;
    }

    // A swapped slot already names its original. The thumbnail was made
    // upright from the original, so a turn by hand still applies to it. An
    // asset that has gone, or whose hash is not the thumbnail's, keeps the
    // thumbnail.
    legacy.retain(|&i| reel::legacy_thumbnail(&proj.slots[i].source).is_some());
    for i in legacy {
        let slot = &mut proj.slots[i];
        let Some(asset) = repo
            .fetch_by_id(slot.asset)
            .await
            .context("look up a photo's original")?
        else {
            continue;
        };
        if reel::legacy_thumbnail(&slot.source) != Some(asset.hash) {
            continue;
        }
        notes.push(format!(
            "slot {}: renders from its original {} (the project named its medium thumbnail)",
            i + 1,
            asset.storage_path.display()
        ));
        slot.source = asset.storage_path;
        probe_geometry(std::slice::from_mut(slot)).await?;
    }

    // Every slot is re-annotated, pinned ones included: their footage is
    // untouched, but what repeats them (and, after a retime, the moment
    // their motion describes) may have changed.
    if reannotate {
        let (model_id, _dim) =
            eidetic_ml::active_model().context("failed to resolve the active embedding model")?;
        let mut signals = load_signals(&repo, model_id, &slot_keys(&proj.slots)).await?;
        load_origins(&repo, &mut signals, proj.slots.iter().map(|s| s.asset)).await?;
        reel::annotate(&mut proj.slots, &signals);
    }
    // No gate steers an exact pick or a slip, so say when one repeats a
    // shot the edited reel keeps, and when an exact pick is footage the
    // local screen flagged (by its mark only: the model's reason stays on
    // this machine, and these notes reach MCP clients).
    for (i, to) in &swaps {
        if matches!(to, SwapTo::Query(_)) || drops.contains(i) {
            continue;
        }
        if matches!(to, SwapTo::Clip { .. })
            && let Some(screen) = proj.slots[*i].screen.as_ref().filter(|s| s.is_marked())
        {
            notes.push(format!(
                "swap {}: {} is flagged {} by the screen; placed as asked",
                i + 1,
                clip_name(&proj.slots[*i]),
                screen.mark()
            ));
        }
        let repeats: Vec<String> = reel::similar_to(&proj.slots, *i)
            .unwrap_or_default()
            .into_iter()
            .filter(|p| !drops.contains(&(p - 1)))
            .map(|p| p.to_string())
            .collect();
        if repeats.is_empty() {
            continue;
        }
        let slot = &proj.slots[*i];
        let at = match slot.kind {
            reel::SlotKind::Video => format!(" at {} s", slot.start),
            reel::SlotKind::Photo | reel::SlotKind::PhotoScenic => String::new(),
        };
        notes.push(format!(
            "swap {}: {}{at} repeats a moment already in the reel (slot{} {})",
            i + 1,
            clip_name(slot),
            if repeats.len() > 1 { "s" } else { "" },
            repeats.join(", ")
        ));
    }

    if transitioned.contains(&order[0]) {
        notes.push(format!(
            "slot {} opens the reel and has no joint; its transition is ignored",
            order[0] + 1
        ));
    }
    let mut old: Vec<Option<Slot>> = proj.slots.drain(..).map(Some).collect();
    proj.slots = order
        .iter()
        .map(|&i| {
            old[i]
                .take()
                .expect("order is a permutation, so each index is taken exactly once")
        })
        .collect();
    if let Some(look) = look {
        proj.look = look;
    }
    // On the final cut list, every edit: a retime anywhere moves the later
    // slots against the beats.
    let spans = reel::effect_spans(&proj.slots);
    effects::check(&proj.effects, &spans).map_err(refused)?;
    effects::check_beats(
        &proj.effects,
        proj.grid.as_ref().map(|g| g.beats.as_slice()),
        &spans,
    )
    .map_err(|e| anyhow::anyhow!("{e}; nothing was changed"))?;
    // A cutout check reads the slot's footage, which an offline slot that
    // was not swapped away does not have.
    for (old, op) in &sampled {
        if !swapped.contains(old)
            && !drops.contains(old)
            && let Some(o) = offline.get(old)
        {
            anyhow::bail!("{op}: {}; nothing was changed", offline_slot(*old, o));
        }
    }
    check_cutouts(proj, config, &order, sampled, hashes).await?;
    proj.modified = Utc::now();
    Ok(notes)
}

/// The uses of `fx` (before anchoring, in original slot numbers) whose
/// footage an edit must check again: each effect that draws a cutout and
/// was set or added by the op in `fresh`, or whose slot an op in
/// `reframed` (0-based slot to op) changed, as its original 0-based slot
/// and that op.
fn rechecked(
    fx: &[EffectUse],
    fresh: Vec<Option<String>>,
    reframed: &std::collections::HashMap<usize, String>,
) -> Vec<(usize, String)> {
    fx.iter()
        .zip(fresh)
        .filter(|(u, _)| u.effect.kind().cutout())
        .filter_map(|(u, op)| {
            let slot = u.first - 1;
            Some((slot, op.or_else(|| reframed.get(&slot).cloned())?))
        })
        .collect()
}

/// The checks an edit runs on the edited cut list for the effects that
/// draw a cutout (text-behind-subject, subject-pop, freeze-title): every
/// use must sit on a cover-framed slot, and each one in `sampled` (original
/// 0-based slot, the op that set or added it or changed its footage;
/// `order` maps those to the new positions, and a dropped slot took its use
/// with it) must pass its check ([`reel::check_text_behind`],
/// [`reel::check_subject_pop`]) on a sample of its slot's frames
/// ([`reel::Frames::Sample`]), matted with the person-matte model (fetched
/// once if missing). A sample: the render checks every frame, as a plan's
/// check does, and can still refuse a frame between the samples. A
/// freeze-title's check is its one frozen frame ([`reel::Frames::freeze`]),
/// the frame the render checks. The cover rule goes first, so a refusal
/// there touches no model.
async fn check_cutouts(
    proj: &ReelProject,
    config: &Config,
    order: &[usize],
    sampled: Vec<(usize, String)>,
    hashes: std::collections::HashMap<eidetic_core::AssetId, eidetic_core::Sha256>,
) -> Result<()> {
    let fit = reel::Fit::parse(&proj.frame, proj.height > proj.width)?;
    reel::require_cover(&proj.slots, &proj.effects, fit)
        .map_err(|e| anyhow::anyhow!("{e:#}; nothing was changed"))?;
    let ops: std::collections::HashMap<usize, String> = sampled
        .into_iter()
        .filter_map(|(old, op)| Some((order.iter().position(|&o| o == old)?, op)))
        .collect();
    if ops.is_empty() {
        return Ok(());
    }
    let slots = proj.slots.clone();
    let fx = proj.effects.clone();
    let paths = config.paths.clone();
    let (size, look) = ((proj.width, proj.height), proj.look);
    tokio::task::spawn_blocking(move || -> Result<()> {
        let ffmpeg = eidetic_ingest::video::ffmpeg().context(
            "ffmpeg not found; install it (or set EIDETIC_FFMPEG_PATH) to check a \
             text-behind-subject, subject-pop or freeze-title",
        )?;
        let mut held = Some(
            eidetic_ml::matte::PersonMatte::load(&paths.models_cache, eidetic_ml::Fetch::Download)
                .context("load the person-matte model")?,
        );
        let mut inputs = CheckInputs {
            hashes,
            ..Default::default()
        };
        for (k, i) in effects::cutout_uses(&fx) {
            let Some(op) = ops.get(&i) else { continue };
            let m = held
                .take()
                .expect("the model comes back from every check that passes");
            let secs = slots[i].duration;
            let input = check_input(&slots, i, size, &paths, &mut inputs)?;
            let checked = match (fx[k].effect.behind_text(), &fx[k].effect) {
                // The text effects share one check; a freeze-title's title
                // is judged on its frozen frame alone.
                (Some((p, hold)), _) => {
                    let frames =
                        hold.map_or(reel::Frames::Sample, |h| reel::Frames::freeze(secs, h));
                    reel::check_text_behind(secs, frames, &p, size, |picks| {
                        let (back, bands, _) = reel::matte_bands(
                            ffmpeg, &slots, i, &input, fit, look, size, &p, picks, m,
                        )?;
                        held = Some(back);
                        Ok(bands)
                    })
                    .map(drop)
                }
                (None, Effect::SubjectPop(_)) => {
                    reel::check_subject_pop(secs, reel::Frames::Sample, |picks| {
                        let (back, fractions) = reel::matte_fractions(
                            ffmpeg, &slots, i, &input, fit, look, size, picks, m,
                        )?;
                        held = Some(back);
                        Ok(fractions)
                    })
                }
                (None, _) => unreachable!("cutout_uses holds only effects that draw a cutout"),
            };
            checked.map_err(|e| {
                anyhow::anyhow!("{op}: {}: {e:#}; nothing was changed", fx[k].name(k + 1))
            })?;
        }
        Ok(())
    })
    .await
    .context("cutout check thread panicked")?
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// What planning does: load the slots' signals, then stand them upright.
    async fn upright(repo: &AssetsRepo, model_id: &str, slots: &mut [Slot]) -> Result<()> {
        let signals = load_signals(repo, model_id, &slot_keys(slots)).await?;
        stand_upright(slots, &signals);
        Ok(())
    }
    use crate::reel::{SlotKind, Transition};
    use eidetic_core::AssetId;

    fn slot() -> Slot {
        Slot {
            asset: AssetId::new(),
            source: PathBuf::from("/lib/ab/cd/abcd.mp4"),
            kind: SlotKind::Video,
            start: 3.2,
            duration: 2.0,
            focus_x: Some(0.4),
            rotate: 0,
            sideways: None,
            score: 0.31,
            pinned: true,
            transition_in: Transition::Crossfade { secs: 0.5 },
            motion: None,
            geometry: None,
            near_duplicates: None,
            filename: None,
            origin: None,
            exposure: None,
            screen: None,
        }
    }

    #[test]
    fn round_trips_through_disk() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("reel.mp4");
        let p = ReelProject::new(
            "sunset".into(),
            (1080, 1920),
            "auto".into(),
            Some(PathBuf::from("/music/track.m4a")),
            None,
            &out,
            vec![slot()],
        );
        let path = ReelProject::path_for(&out);
        assert!(path.ends_with("reel.eidetic.json"));
        p.save(&path).unwrap();
        let back = ReelProject::load(&path).unwrap();
        assert_eq!(back.version, 1, "nothing here needs format 2");
        assert_eq!(back.prompt, "sunset");
        assert_eq!(back.slots.len(), 1);
        assert_eq!(back.slots[0].asset, p.slots[0].asset);
        assert!(back.slots[0].pinned);
        assert_eq!(
            back.slots[0].transition_in,
            Transition::Crossfade { secs: 0.5 }
        );
        assert!(back.output.is_absolute());
    }

    #[test]
    fn tracker_choice_defaults_to_auto_and_refuses_typos() {
        assert_eq!(TrackerChoice::parse(None).unwrap(), TrackerChoice::Auto);
        assert_eq!(TrackerChoice::parse(Some("")).unwrap(), TrackerChoice::Auto);
        assert_eq!(
            TrackerChoice::parse(Some("ellis")).unwrap(),
            TrackerChoice::Ellis
        );
        assert_eq!(
            TrackerChoice::parse(Some("beat-this")).unwrap(),
            TrackerChoice::BeatThis
        );
        let err = TrackerChoice::parse(Some("beatthis"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("auto, ellis, beat-this"), "{err}");
    }

    /// A v0.8 project file: its grid has no tracker/model/fallback. It must
    /// load, and must not claim its every-4th-beat bars were inferred.
    #[test]
    fn pre_v09_projects_load_with_heuristic_bars() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.eidetic.json");
        let json = r#"{
            "version": 1,
            "created": "2026-08-01T10:00:00Z",
            "modified": "2026-08-01T10:00:00Z",
            "prompt": "rafting",
            "width": 1080, "height": 1920, "frame": "auto",
            "audio": "/music/track.m4a",
            "grid": {"bpm": 120.0, "beats": [0.0, 0.5, 1.0, 1.5, 2.0],
                     "downbeats": [0, 4], "high_energy": [[1.0, 2.0]]},
            "output": "/out/reel.mp4",
            "slots": []
        }"#;
        std::fs::write(&path, json).unwrap();
        let p = ReelProject::load(&path).unwrap();
        let g = p.grid.expect("grid kept");
        assert_eq!(g.tracker, eidetic_ingest::beats::Tracker::Ellis);
        assert!(!g.downbeats_inferred());
        assert_eq!(g.downbeats, vec![0, 4]);
    }

    #[test]
    fn inferred_grid_provenance_round_trips() {
        use eidetic_ingest::beats::{BeatGrid, ModelProvenance};
        let beats: Vec<f64> = (0..12).map(|i| i as f64 * 0.5).collect();
        let grid = BeatGrid::from_inferred(
            &beats,
            &[0.0, 1.5, 3.0],
            &[],
            ModelProvenance {
                name: "beat_this_small".into(),
                revision: "rev".into(),
                sha256: "digest".into(),
            },
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("reel.mp4");
        let p = ReelProject::new(
            "x".into(),
            (1080, 1920),
            "auto".into(),
            None,
            Some(grid),
            &out,
            vec![],
        );
        let path = ReelProject::path_for(&out);
        p.save(&path).unwrap();
        let g = ReelProject::load(&path).unwrap().grid.unwrap();
        assert!(g.downbeats_inferred());
        assert_eq!(g.downbeats, vec![0, 3, 6]);
        assert_eq!(g.model.unwrap().sha256, "digest");
    }

    /// 120 BPM clicks at 16 kHz — enough for Ellis to lock on.
    fn clicks_16k(secs: f64) -> Vec<f32> {
        let n = (secs * 16_000.0) as usize;
        let mut seed = 0x2545F4914F6CDD1Du64;
        (0..n)
            .map(|i| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                let r = (seed as f64 / u64::MAX as f64) as f32 - 0.5;
                let since = i % 8000;
                r * 0.01
                    + if since < 800 {
                        r * (1.0 - since as f32 / 800.0)
                    } else {
                        0.0
                    }
            })
            .collect()
    }

    #[test]
    fn ellis_choice_never_touches_models() {
        let models = tempfile::tempdir().unwrap();
        let g = detect_beats(
            TrackerChoice::Ellis,
            Path::new("/nonexistent.wav"),
            &clicks_16k(15.0),
            models.path(),
        )
        .unwrap()
        .expect("tempo");
        assert_eq!(g.tracker, eidetic_ingest::beats::Tracker::Ellis);
        assert!(!g.downbeats_inferred() && g.fallback.is_none());
        assert_eq!(std::fs::read_dir(models.path()).unwrap().count(), 0);
    }

    #[cfg(not(feature = "downbeats"))]
    #[test]
    fn default_build_auto_is_plain_ellis_and_explicit_beat_this_errors() {
        let models = tempfile::tempdir().unwrap();
        let pcm = clicks_16k(15.0);
        let track = Path::new("/nonexistent.wav");
        let g = detect_beats(TrackerChoice::Auto, track, &pcm, models.path())
            .unwrap()
            .expect("tempo");
        assert_eq!(g.tracker, eidetic_ingest::beats::Tracker::Ellis);
        assert!(g.fallback.is_none());
        let err = detect_beats(TrackerChoice::BeatThis, track, &pcm, models.path()).unwrap_err();
        assert!(
            format!("{err:#}").contains("--features downbeats"),
            "{err:#}"
        );
    }

    /// Auto with nothing cached: Ellis, the reason recorded, and nothing
    /// downloaded or written into the models dir.
    #[cfg(feature = "downbeats")]
    #[test]
    fn auto_without_a_cached_model_falls_back_and_says_why() {
        let models = tempfile::tempdir().unwrap();
        let g = detect_beats(
            TrackerChoice::Auto,
            Path::new("/nonexistent.wav"),
            &clicks_16k(15.0),
            models.path(),
        )
        .unwrap()
        .expect("tempo");
        assert_eq!(g.tracker, eidetic_ingest::beats::Tracker::Ellis);
        assert!(!g.downbeats_inferred());
        let why = g.fallback.expect("fallback reason");
        assert!(why.contains("not cached"), "{why}");
        assert_eq!(std::fs::read_dir(models.path()).unwrap().count(), 0);
    }

    #[cfg(feature = "downbeats")]
    #[test]
    fn auto_with_a_corrupt_cached_model_falls_back_and_says_why() {
        let models = tempfile::tempdir().unwrap();
        let cache = eidetic_ml::downbeats::cache_dir(models.path());
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(cache.join("mel_spectrogram.onnx"), b"truncated").unwrap();
        let g = detect_beats(
            TrackerChoice::Auto,
            Path::new("/nonexistent.wav"),
            &clicks_16k(15.0),
            models.path(),
        )
        .unwrap()
        .expect("tempo");
        assert!(!g.downbeats_inferred());
        let why = g.fallback.expect("fallback reason");
        assert!(why.contains("digest"), "{why}");
    }

    /// The whole production path — ffmpeg decode at 22.05 kHz, digest
    /// check, ort inference, grid construction — on a synthetic WAV with
    /// the supplied (never downloaded) model files. Skips, saying so, when
    /// the files or ffmpeg are absent.
    #[cfg(feature = "downbeats")]
    #[test]
    fn auto_with_cached_models_infers_downbeats_end_to_end() {
        let src = std::env::var_os("EIDETIC_BEAT_THIS_MODELS")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tmp/beat-this-support")
            });
        if !src.join("beat_this_small.onnx").is_file() || eidetic_ingest::video::ffmpeg().is_none()
        {
            eprintln!("SKIPPED: needs supplied Beat This models and ffmpeg");
            return;
        }
        let models = tempfile::tempdir().unwrap();
        let cache = eidetic_ml::downbeats::cache_dir(models.path());
        std::fs::create_dir_all(&cache).unwrap();
        for name in ["mel_spectrogram.onnx", "beat_this_small.onnx"] {
            std::fs::copy(src.join(name), cache.join(name)).unwrap();
        }
        let pcm = clicks_16k(20.0);
        let wav = models.path().join("clicks.wav");
        write_wav_16k(&wav, &pcm);

        let g = detect_beats(TrackerChoice::Auto, &wav, &pcm, models.path())
            .unwrap()
            .expect("tempo");
        assert_eq!(g.tracker, eidetic_ingest::beats::Tracker::BeatThis);
        assert!(g.downbeats_inferred(), "{g:?}");
        assert!(g.fallback.is_none());
        assert!((g.bpm - 120.0).abs() < 6.0, "bpm {}", g.bpm);
        assert!(!g.downbeats.is_empty());
        assert_eq!(
            g.model.as_ref().unwrap().sha256,
            eidetic_ml::downbeats::BEAT_MODEL_SHA256
        );
    }

    #[cfg(feature = "downbeats")]
    fn write_wav_16k(path: &Path, pcm: &[f32]) {
        let data: Vec<u8> = pcm
            .iter()
            .flat_map(|s| ((s.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes())
            .collect();
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes()); // PCM
        out.extend_from_slice(&1u16.to_le_bytes()); // mono
        out.extend_from_slice(&16_000u32.to_le_bytes());
        out.extend_from_slice(&32_000u32.to_le_bytes()); // byte rate
        out.extend_from_slice(&2u16.to_le_bytes()); // block align
        out.extend_from_slice(&16u16.to_le_bytes()); // bits
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&data);
        std::fs::write(path, out).unwrap();
    }

    #[test]
    fn refuses_a_hand_edited_scope_on_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.eidetic.json");
        let p = project("x", Path::new("/tmp/x.mp4"));
        for (scope, want) in [
            (
                serde_json::json!({"after": "2025-03-01", "before": "2025-01-01"}),
                "scope.before 2025-01-01 must be later than scope.after 2025-03-01",
            ),
            (serde_json::json!({"place": "  "}), "scope.place is empty"),
        ] {
            let mut v = serde_json::to_value(&p).unwrap();
            v["scope"] = scope;
            std::fs::write(&path, serde_json::to_vec(&v).unwrap()).unwrap();
            let err = format!("{:#}", ReelProject::load(&path).unwrap_err());
            assert!(err.contains("holds an unusable scope"), "{err}");
            assert!(err.contains(want), "want {want:?}: {err}");
        }
    }

    #[test]
    fn refuses_files_from_the_future() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.eidetic.json");
        let p = ReelProject::new(
            "x".into(),
            (1920, 1080),
            "pad".into(),
            None,
            None,
            Path::new("/tmp/x.mp4"),
            vec![],
        );
        let mut v = serde_json::to_value(&p).unwrap();
        v["version"] = serde_json::json!(VERSION + 1);
        std::fs::write(&path, serde_json::to_vec(&v).unwrap()).unwrap();
        let err = ReelProject::load(&path).unwrap_err().to_string();
        assert!(err.contains("version"), "{err}");
    }

    fn project(prompt: &str, out: &Path) -> ReelProject {
        ReelProject::new(
            prompt.into(),
            (1080, 1920),
            "auto".into(),
            None,
            None,
            out,
            vec![slot()],
        )
    }

    #[test]
    fn save_replaces_an_existing_project_and_leaves_no_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reel.eidetic.json");

        project("first", &path).save(&path).unwrap();
        project("second", &path).save(&path).unwrap();

        assert_eq!(ReelProject::load(&path).unwrap().prompt, "second");
        let left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, vec![std::ffi::OsString::from("reel.eidetic.json")]);
    }

    /// Replacement, not overwrite-in-place. The hard link is a second name
    /// for the saved file's inode; a `save` that truncates and rewrites that
    /// inode — as `fs::write` did — changes what the link resolves to, and
    /// a save that fails halfway leaves the link on a half-written project.
    /// After a rename the link still names the old inode, complete.
    ///
    /// This is the property the previous implementation did not have, and the
    /// closest a test can get to "a reader mid-save sees a whole project"
    /// without racing a second thread.
    #[test]
    fn save_replaces_the_file_rather_than_writing_through_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reel.eidetic.json");
        project("first", &path).save(&path).unwrap();

        let link = dir.path().join("first.hardlink.json");
        std::fs::hard_link(&path, &link).unwrap();

        project("second", &path).save(&path).unwrap();

        let old = ReelProject::load(&link).expect("old inode is still a whole project");
        assert_eq!(old.prompt, "first");
        assert_eq!(old.slots.len(), 1);
        assert_eq!(ReelProject::load(&path).unwrap().prompt, "second");

        // And the two names are now different files, not one shared inode.
        assert_ne!(
            std::fs::read(&link).unwrap(),
            std::fs::read(&path).unwrap(),
            "save wrote through the existing inode"
        );
    }

    /// What this covers: a save that fails at the rename removes its temp
    /// file, does not disturb the destination, and does not touch unrelated
    /// projects in the same directory. It does *not* cover an overwrite of
    /// an existing project failing partway — see
    /// `save_replaces_the_file_rather_than_writing_through_it` for that.
    ///
    /// A directory at the destination is the portable way to make `persist`
    /// fail after the temp file has been fully written and synced.
    #[test]
    fn failed_save_removes_its_temp_file_and_leaves_other_files_alone() {
        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("reel.eidetic.json");
        project("keep me", &good).save(&good).unwrap();

        let blocked = dir.path().join("blocked.eidetic.json");
        std::fs::create_dir(&blocked).unwrap();
        let err = project("never lands", &blocked)
            .save(&blocked)
            .unwrap_err()
            .to_string();
        assert!(err.contains("blocked.eidetic.json"), "{err}");

        assert_eq!(ReelProject::load(&good).unwrap().prompt, "keep me");
        assert!(blocked.is_dir());
        let mut left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        left.sort();
        assert_eq!(
            left,
            vec![
                std::ffi::OsString::from("blocked.eidetic.json"),
                std::ffi::OsString::from("reel.eidetic.json"),
            ],
            "a temp file was left behind"
        );
    }

    #[test]
    fn bare_filenames_stage_in_the_current_directory() {
        assert_eq!(parent_dir(Path::new("reel.eidetic.json")), Path::new("."));
        assert_eq!(
            parent_dir(Path::new("out/reel.eidetic.json")),
            Path::new("out")
        );
        assert_eq!(
            parent_dir(Path::new("/tmp/reel.eidetic.json")),
            Path::new("/tmp")
        );
    }

    #[test]
    fn previews_render_beside_the_output_at_half_size() {
        let p = ReelProject::new(
            "x".into(),
            (1080, 1920),
            "auto".into(),
            None,
            None,
            Path::new("/out/reel.v2.mp4"),
            vec![],
        );
        let full = p.render_target(false);
        assert_eq!(full.path, PathBuf::from("/out/reel.v2.mp4"));
        assert_eq!((full.width, full.height), (1080, 1920));
        let preview = p.render_target(true);
        assert_eq!(preview.path, PathBuf::from("/out/reel.v2.preview.mp4"));
        assert_eq!((preview.width, preview.height), (540, 960));
    }

    // -- apply_ops -----------------------------------------------------------
    //
    // None of these swap successfully, so no model is touched: the config
    // points into an empty temp dir (the edit opens an empty database
    // there), and a swap that got as far as loading SigLIP would fail loudly
    // rather than download anything.

    pub(crate) fn config(dir: &Path) -> Config {
        Config {
            paths: eidetic_core::config::Paths {
                library_dir: dir.join("library"),
                models_cache: dir.join("models"),
                cache_dir: dir.join("cache"),
            },
            database_path: dir.join("eidetic.db"),
        }
    }

    /// Four unpinned photo slots with hard cuts (photos: retime never
    /// probes).
    fn four() -> ReelProject {
        let slots = (0..4)
            .map(|i| Slot {
                kind: SlotKind::Photo,
                start: 0.0,
                duration: 2.0 + i as f64,
                focus_x: None,
                rotate: 0,
                sideways: None,
                pinned: false,
                transition_in: Transition::Cut,
                ..slot()
            })
            .collect();
        ReelProject::new(
            "x".into(),
            (320, 180),
            "auto".into(),
            None,
            None,
            Path::new("/tmp/x.mp4"),
            slots,
        )
    }

    fn assets(p: &ReelProject) -> Vec<AssetId> {
        p.slots.iter().map(|s| s.asset).collect()
    }

    /// An asset row with only its hash, path (named after the path's file
    /// name) and MIME type known; set the rest with struct-update syntax.
    fn new_asset(hash: String, path: PathBuf, mime: &str) -> eidetic_db::NewAsset {
        eidetic_db::NewAsset {
            hash,
            original_filename: path
                .file_name()
                .expect("fixture paths name a file")
                .to_string_lossy()
                .into_owned(),
            storage_path: path,
            file_size: 1,
            mime_type: Some(mime.into()),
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
            duration_secs: None,
            video_codec: None,
            pixel_width: None,
            pixel_height: None,
        }
    }

    /// Insert `asset`, which the library must not hold yet, and return its id.
    async fn insert_new(repo: &AssetsRepo, asset: eidetic_db::NewAsset) -> AssetId {
        match repo.insert_asset(asset).await.unwrap() {
            eidetic_db::InsertOutcome::Inserted(id) => id,
            eidetic_db::InsertOutcome::Existing(_) => panic!("fixture hashes are unique"),
        }
    }

    /// An embedder for edits that must never embed: reaching it fails the
    /// test.
    fn no_model() -> TextEmbedder {
        std::sync::Arc::new(|texts: Vec<String>| panic!("embedded {texts:?}"))
    }

    async fn apply(p: &mut ReelProject, ops: serde_json::Value) -> Result<Vec<String>> {
        let dir = tempfile::tempdir().unwrap();
        let ops: Vec<EditOp> = serde_json::from_value(ops).unwrap();
        apply_ops(p, &ops, &config(dir.path()), &no_model()).await
    }

    #[tokio::test]
    async fn a_mixed_batch_resolves_every_number_against_the_original_list() {
        let mut p = four();
        let a = assets(&p);
        // Listed in the reverse of the application order on purpose: the
        // listing order must not matter.
        apply(
            &mut p,
            serde_json::json!([
                {"op": "reorder", "order": [4, 1, 3]},
                {"op": "drop", "slot": 2},
                {"op": "transition", "slot": 1, "style": "crossfade:0.4"},
                {"op": "retime", "slot": 4, "secs": 1.5},
                {"op": "pin", "slot": 3},
            ]),
        )
        .await
        .unwrap();

        assert_eq!(assets(&p), vec![a[3], a[0], a[2]]);
        assert_eq!(p.slots[0].duration, 1.5, "retime followed original slot 4");
        assert_eq!(
            p.slots[1].transition_in,
            Transition::Crossfade { secs: 0.4 },
            "the transition travels with original slot 1's shot"
        );
        assert!(p.slots[2].pinned, "the pin followed original slot 3");
        assert!(!p.slots[0].pinned && !p.slots[1].pinned);
    }

    /// The two-call recipe the edit_reel description gives for putting a
    /// joint into a position the reorder creates.
    #[tokio::test]
    async fn transition_after_a_reorder_uses_the_new_numbering() {
        let mut p = four();
        let a = assets(&p);
        apply(
            &mut p,
            serde_json::json!([{"op": "reorder", "order": [3, 1, 2, 4]}]),
        )
        .await
        .unwrap();
        apply(
            &mut p,
            serde_json::json!([{"op": "transition", "slot": 2, "style": "dip"}]),
        )
        .await
        .unwrap();
        assert_eq!(assets(&p), vec![a[2], a[0], a[1], a[3]]);
        assert_eq!(p.slots[1].asset, a[0]);
        assert!(matches!(
            p.slots[1].transition_in,
            Transition::DipToBlack { .. }
        ));
        assert!(
            p.slots
                .iter()
                .enumerate()
                .all(|(i, s)| i == 1 || s.transition_in == Transition::Cut)
        );
    }

    /// Transition and reorder in ONE call: the transition names the shot,
    /// so moving slot 1 later still gives it its joint (it used to be
    /// dropped as "slot 1 has no joint"), and the shot moved to the front
    /// carries its transition inertly.
    #[tokio::test]
    async fn transition_and_reorder_in_one_call_follow_the_shot() {
        let mut p = four();
        let a = assets(&p);
        apply(
            &mut p,
            serde_json::json!([
                {"op": "transition", "slot": 1, "style": "whip"},
                {"op": "transition", "slot": 3, "style": "crossfade"},
                {"op": "reorder", "order": [3, 1, 2, 4]},
            ]),
        )
        .await
        .unwrap();
        assert_eq!(assets(&p), vec![a[2], a[0], a[1], a[3]]);
        assert!(matches!(p.slots[1].transition_in, Transition::Whip { .. }));
        // First on the timeline: stored, but render never reads slot 0's
        // joint.
        assert!(matches!(
            p.slots[0].transition_in,
            Transition::Crossfade { .. }
        ));
    }

    /// A rotation names the shot like every op, travels with it through a
    /// reorder, and 0 undoes it; pinned slots may be turned (a pin guards
    /// the footage, and turning keeps it).
    #[tokio::test]
    async fn rotate_turns_the_named_shot_and_zero_undoes_it() {
        let mut p = four();
        let a = assets(&p);
        p.slots[2].pinned = true;
        apply(
            &mut p,
            serde_json::json!([
                {"op": "rotate", "slot": 2, "degrees": -90},
                {"op": "rotate", "slot": 3, "degrees": 450},
                {"op": "reorder", "order": [2, 1, 3, 4]},
            ]),
        )
        .await
        .unwrap();
        assert_eq!(assets(&p), vec![a[1], a[0], a[2], a[3]]);
        assert_eq!(p.slots[0].rotate, 270, "-90 is a counter-clockwise turn");
        assert_eq!(p.slots[2].rotate, 90, "a full extra turn is dropped");
        assert_eq!(p.slots[1].rotate, 0);
        p.validate().unwrap();
        // The field survives a save and load, and is absent when unturned.
        let json = serde_json::to_value(&p).unwrap();
        assert_eq!(json["slots"][0]["rotate"], 270);
        assert!(json["slots"][1].get("rotate").is_none(), "{json}");
        let back: ReelProject = serde_json::from_value(json).unwrap();
        assert_eq!(back.slots[0].rotate, 270);

        apply(
            &mut p,
            serde_json::json!([{"op": "rotate", "slot": 1, "degrees": 0}]),
        )
        .await
        .unwrap();
        assert_eq!(p.slots[0].rotate, 0);
    }

    #[tokio::test]
    async fn rotate_refuses_anything_but_quarter_turns_and_changes_nothing() {
        let mut p = four();
        let err = apply(
            &mut p,
            serde_json::json!([
                {"op": "rotate", "slot": 1, "degrees": 90},
                {"op": "rotate", "slot": 2, "degrees": 45},
            ]),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("not a quarter turn"), "{err}");
        assert!(p.slots.iter().all(|s| s.rotate == 0), "nothing applied");
    }

    /// A hand-edited project with an impossible turn is refused before any
    /// render reads it.
    #[test]
    fn validate_refuses_a_rotation_that_is_not_a_quarter_turn() {
        let mut p = four();
        p.slots[1].rotate = 45;
        let err = p.validate().unwrap_err();
        assert!(err.to_string().contains("slot 2 turns 45°"), "{err}");
    }

    #[tokio::test]
    async fn pins_guard_drop_and_swap_within_the_same_batch() {
        let mut p = four();
        p.slots[1].pinned = true;

        for ops in [
            serde_json::json!([{"op": "drop", "slot": 2}]),
            serde_json::json!([{"op": "swap", "slot": 2, "query": "beach"}]),
            serde_json::json!([{"op": "pin", "slot": 3}, {"op": "drop", "slot": 3}]),
            serde_json::json!([{"op": "swap", "slot": 3, "query": "beach"}, {"op": "pin", "slot": 3}]),
            serde_json::json!([{"op": "swap", "slot": 2, "asset": "IMG_2201", "start": 1}]),
            serde_json::json!([{"op": "swap", "slot": 2, "start": 1}]),
            serde_json::json!([{"op": "swap", "slot": 3, "asset": "IMG_2201"}, {"op": "pin", "slot": 3}]),
        ] {
            let mut q = four();
            q.slots[1].pinned = true;
            let err = apply(&mut q, ops.clone()).await.unwrap_err().to_string();
            assert!(err.contains("is pinned"), "{ops}: {err}");
        }

        // Unpinning in the same batch releases the slot.
        let a = assets(&p);
        apply(
            &mut p,
            serde_json::json!([{"op": "drop", "slot": 2}, {"op": "unpin", "slot": 2}]),
        )
        .await
        .unwrap();
        assert_eq!(assets(&p), vec![a[0], a[2], a[3]]);
    }

    #[tokio::test]
    async fn invalid_numbers_and_orders_are_refused() {
        for (ops, want) in [
            (serde_json::json!([{"op": "pin", "slot": 0}]), "no slot 0"),
            (serde_json::json!([{"op": "drop", "slot": 5}]), "no slot 5"),
            (
                serde_json::json!([{"op": "transition", "slot": 9, "style": "cut"}]),
                "no slot 9",
            ),
            (
                serde_json::json!([{"op": "reorder", "order": [1, 2, 3, 5]}]),
                "no slot 5",
            ),
            (
                serde_json::json!([{"op": "reorder", "order": [1, 1, 2, 3]}]),
                "exactly once",
            ),
            (
                serde_json::json!([{"op": "reorder", "order": [3, 1, 2]}]),
                "exactly once",
            ),
            // A reorder beside a drop still uses the ORIGINAL numbers:
            // meaning "4,1,3" in post-drop numbering as [3,1,2] names the
            // dropped slot 2 and misses slot 4...
            (
                serde_json::json!([{"op": "drop", "slot": 2}, {"op": "reorder", "order": [3, 1, 2]}]),
                "exactly once",
            ),
            (
                serde_json::json!([
                    {"op": "reorder", "order": [1, 2, 3, 4]},
                    {"op": "reorder", "order": [4, 3, 2, 1]},
                ]),
                "at most one reorder",
            ),
            (
                serde_json::json!([{"op": "retime", "slot": 1, "secs": 0.1}]),
                "0.3s",
            ),
            (
                serde_json::json!([{"op": "transition", "slot": 2, "style": "wipe"}]),
                "wipe",
            ),
            (
                serde_json::json!(
                    [1, 2, 3, 4].map(|s| serde_json::json!({"op": "drop", "slot": s}))
                ),
                "every slot was dropped",
            ),
        ] {
            let mut p = four();
            let err = apply(&mut p, ops.clone()).await.unwrap_err().to_string();
            assert!(err.contains(want), "{ops}: {err}");
        }

        // ...while naming the survivors by their original numbers works.
        let mut p = four();
        let a = assets(&p);
        apply(
            &mut p,
            serde_json::json!([{"op": "drop", "slot": 2}, {"op": "reorder", "order": [4, 1, 3]}]),
        )
        .await
        .unwrap();
        assert_eq!(assets(&p), vec![a[3], a[0], a[2]]);
    }

    /// Photo slots under so400m: a photo whose one score clears the photo
    /// turn threshold is turned, a borderline one (like the upright cat at
    /// +0.0151) only hinted; under base, photos are not checked.
    #[tokio::test]
    async fn stand_upright_checks_photos_only_with_photo_thresholds() {
        use eidetic_ml::orientation::{BASE_MODEL, SO400M_MODEL};
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let repo = AssetsRepo::new(eidetic_db::connect(&config).await.unwrap());
        let mut ids = Vec::new();
        for n in 0..2u8 {
            let path = dir.path().join(format!("p{n}.jpg"));
            let asset = new_asset(format!("{n:02x}").repeat(32), path, "image/jpeg");
            ids.push(insert_new(&repo, asset).await);
        }
        // [as_is, cw, ccw, upside_down]: margins +0.0263 (sure) and +0.0151 (the cat).
        for (id, row) in ids
            .iter()
            .zip([[0.03, 0.04, 0.0037, 0.0], [0.02, 0.03, 0.0049, -0.011]])
        {
            repo.store_embedding(*id, &[1.0, 0.0], SO400M_MODEL)
                .await
                .unwrap();
            repo.store_photo_sideways(*id, SO400M_MODEL, row)
                .await
                .unwrap();
        }
        let photos = |kind| -> Vec<Slot> {
            ids.iter()
                .map(|&asset| Slot {
                    asset,
                    kind,
                    ..slot()
                })
                .collect()
        };
        let note = |turn_cw, applied| Some(reel::SidewaysNote { turn_cw, applied });
        for kind in [SlotKind::Photo, SlotKind::PhotoScenic] {
            let mut slots = photos(kind);
            upright(&repo, SO400M_MODEL, &mut slots).await.unwrap();
            assert_eq!(
                (slots[0].rotate, slots[0].sideways),
                (270, note(270, true)),
                "{kind:?}"
            );
            assert_eq!(
                (slots[1].rotate, slots[1].sideways),
                (0, note(270, false)),
                "{kind:?}"
            );
            let mut slots = photos(kind);
            // base has no photo thresholds: its photos are never judged.
            upright(&repo, BASE_MODEL, &mut slots).await.unwrap();
            assert!(
                slots.iter().all(|s| s.rotate == 0 && s.sideways.is_none()),
                "base: unchecked"
            );
        }
        // Planning defers the hinted photo, not the one it can turn.
        let refs: Vec<reel::MomentRef> = ids
            .iter()
            .map(|&asset| reel::MomentRef { asset, at: None })
            .collect();
        let signals = load_signals(&repo, SO400M_MODEL, &refs).await.unwrap();
        assert!(
            !signals.is_doubtful(ids[0]),
            "a confident turn is not in doubt"
        );
        assert!(signals.is_doubtful(ids[1]));
        let signals = load_signals(&repo, BASE_MODEL, &refs).await.unwrap();
        assert!(!signals.is_doubtful(ids[1]), "base does not judge photos");
    }

    /// Sideways detection at plan time, against a real temporary library:
    /// a clip whose averaged scores drop clearly when turned is turned, a
    /// weak drop only leaves a hint, an upright clip and an unscored one get
    /// nothing, and photos and slots already turned by hand are left alone.
    #[tokio::test]
    async fn stand_upright_turns_confident_clips_and_hints_doubtful_ones() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let repo = AssetsRepo::new(eidetic_db::connect(&config).await.unwrap());
        // base (one of the calibrated models), whatever EIDETIC_MODEL the test runs under.
        let model_id = eidetic_ml::orientation::BASE_MODEL;
        let mut ids = Vec::new();
        for n in 0..7u8 {
            let path = dir.path().join(format!("v{n}"));
            let asset = eidetic_db::NewAsset {
                duration_secs: Some(10.0),
                ..new_asset(format!("{n:02x}").repeat(32), path, "video/mp4")
            };
            ids.push(insert_new(&repo, asset).await);
        }
        // [as_is, cw, ccw] per frame; each clip averages its two frames.
        let scores: [Option<[[f32; 3]; 2]>; 7] = [
            // Clearly sideways, upright once turned counter-clockwise.
            Some([[0.012, 0.014, 0.004], [0.010, 0.012, 0.002]]),
            // A small drop: a hint, not a turn.
            Some([[0.004, 0.006, 0.002], [0.004, 0.006, 0.003]]),
            // Upright: turning makes it look more sideways.
            Some([[0.001, 0.009, 0.008], [0.002, 0.010, 0.009]]),
            // Never scored.
            None,
            // Clearly sideways, but already turned by hand below.
            Some([[0.012, 0.004, 0.014], [0.010, 0.002, 0.012]]),
            // One noisy frame (as upright clips have) in a sideways clip:
            // the clip as a whole decides, wherever the slot is cut.
            Some([[0.016, 0.018, 0.002], [0.002, 0.004, 0.0]]),
            // Upright to the quarter-turn test, but upside down: its
            // upside-down score is set below.
            Some([[0.001, 0.009, 0.008], [0.002, 0.010, 0.009]]),
        ];
        // The upside-down score per clip: upright clips score below zero.
        let upside_down = [-0.02, -0.02, -0.02, 0.0, -0.02, -0.02, 0.022];
        for ((id, s), down) in ids.iter().zip(scores).zip(upside_down) {
            let frames: Vec<eidetic_db::NewFrame> = [1.0, 5.0]
                .iter()
                .enumerate()
                .map(|(k, &ts)| eidetic_db::NewFrame {
                    ts_secs: ts,
                    vector: vec![1.0, 0.0],
                    motion: None,
                    sideways: s.map(|f| [f[k][0], f[k][1], f[k][2], down]),
                })
                .collect();
            repo.store_frame_embeddings(*id, &frames, model_id)
                .await
                .unwrap();
        }
        let mut slots: Vec<Slot> = ids
            .iter()
            .map(|&asset| Slot {
                asset,
                kind: SlotKind::Video,
                ..slot()
            })
            .collect();
        slots[4].rotate = 180;
        slots[5].start = 4.5;
        slots[5].duration = 1.0;
        let mut later = Slot {
            start: 0.5,
            ..slots[5].clone()
        };
        let mut between = Slot {
            start: 2.5,
            ..slots[5].clone()
        };
        let mut photo = Slot {
            asset: ids[0],
            kind: SlotKind::Photo,
            ..slot()
        };

        upright(&repo, model_id, &mut slots).await.unwrap();
        for s in [&mut later, &mut between] {
            upright(&repo, model_id, std::slice::from_mut(s))
                .await
                .unwrap();
        }
        upright(&repo, model_id, std::slice::from_mut(&mut photo))
            .await
            .unwrap();

        let note = |turn_cw, applied| Some(reel::SidewaysNote { turn_cw, applied });
        assert_eq!((slots[0].rotate, slots[0].sideways), (270, note(270, true)));
        assert_eq!((slots[1].rotate, slots[1].sideways), (0, note(270, false)));
        assert_eq!((slots[2].rotate, slots[2].sideways), (0, None));
        assert_eq!((slots[3].rotate, slots[3].sideways), (0, None));
        assert_eq!(
            (slots[4].rotate, slots[4].sideways),
            (180, None),
            "hand turn kept"
        );
        assert_eq!(
            (photo.rotate, photo.sideways),
            (0, None),
            "photos are not checked"
        );
        assert_eq!((slots[5].rotate, slots[5].sideways), (270, note(270, true)));
        assert_eq!((slots[6].rotate, slots[6].sideways), (180, note(180, true)));
        assert!(
            slots[6].describe().contains("looked to be upside down"),
            "{}",
            slots[6].describe()
        );
        for s in [&later, &between] {
            assert_eq!(
                (s.rotate, s.sideways),
                (270, note(270, true)),
                "same clip, same verdict"
            );
        }
        assert!(
            slots[0].describe().contains("auto-turned"),
            "{}",
            slots[0].describe()
        );
        assert!(slots[1].describe().contains("may lie on its side"));
        // Choosers defer the hinted clip, not the one stand_upright can turn.
        let refs: Vec<reel::MomentRef> = ids
            .iter()
            .map(|&asset| reel::MomentRef {
                asset,
                at: Some(1.0),
            })
            .collect();
        let signals = load_signals(&repo, model_id, &refs).await.unwrap();
        assert!(
            !signals.is_doubtful(ids[0]),
            "a confident turn is not in doubt"
        );
        assert!(signals.is_doubtful(ids[1]));
        assert!(!signals.is_doubtful(ids[2]), "upright");
    }

    /// The recipe a project records is provenance: a project planned from a
    /// recipe with fields this build does not know (a newer build's optional
    /// ones) still loads and renders.
    #[test]
    fn a_recipe_with_unknown_fields_does_not_stop_a_project_loading() {
        let mut v = serde_json::to_value(four()).unwrap();
        v["recipe"] = serde_json::json!({
            "recipe": {"recipe": 1, "name": "Future", "sections": [], "tempo_curve": "ease"},
            "params": {"place": "x"}
        });
        let p = ReelProject::parse(Path::new("p.json"), &serde_json::to_vec(&v).unwrap()).unwrap();
        assert_eq!(p.recipe.unwrap()["recipe"]["name"], "Future");
    }

    /// A project is written as version 2 only when it starts its music
    /// mid-track, so an older build refuses exactly the projects it would
    /// play out of sync and keeps reading the rest.
    #[test]
    fn only_a_mid_track_start_writes_format_version_2() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.eidetic.json");
        let read = |path: &Path| -> serde_json::Value {
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
        };
        let mut p = four();
        p.save(&path).unwrap();
        assert_eq!(read(&path)["version"], 1);
        assert!(read(&path).get("audio_start").is_none());
        p.audio_start = 16.7;
        p.save(&path).unwrap();
        assert_eq!(read(&path)["version"], 2);
        assert_eq!(ReelProject::load(&path).unwrap().audio_start, 16.7);
    }

    fn title(text: &str, first: usize, last: usize) -> EffectUse {
        EffectUse {
            effect: Effect::new(EffectKind::Title, serde_json::json!({"text": text})).unwrap(),
            first,
            last,
            seed: 0,
        }
    }

    /// The newest format this build reads is the one its newest effect kind
    /// needs, so adding a kind without raising `VERSION` fails here.
    #[test]
    fn version_is_the_format_the_newest_effect_kind_needs() {
        assert_eq!(
            EffectKind::ALL.iter().map(|&k| format_for(k)).max(),
            Some(VERSION)
        );
    }

    /// Effects write version 3; a project without them saves with exactly
    /// the version it had before effects existed, and v1/v2 files load.
    #[test]
    fn only_effects_write_format_version_3() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.eidetic.json");
        let read = |path: &Path| -> serde_json::Value {
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
        };
        let mut p = four();
        p.save(&path).unwrap();
        assert_eq!(read(&path)["version"], 1);
        assert!(read(&path).get("effects").is_none());
        let v1 = ReelProject::load(&path).unwrap();
        v1.save(&path).unwrap();
        assert_eq!(read(&path)["version"], 1);

        p.audio_start = 2.0;
        p.save(&path).unwrap();
        assert_eq!(read(&path)["version"], 2);
        let v2 = ReelProject::load(&path).unwrap();
        assert!(v2.effects.is_empty());
        v2.save(&path).unwrap();
        assert_eq!(read(&path)["version"], 2);

        p.effects = vec![EffectUse {
            effect: Effect::new(
                EffectKind::Title,
                serde_json::json!({"text": "Kashmir", "subtitle": "2026", "position": "top"}),
            )
            .unwrap(),
            first: 2,
            last: 3,
            seed: 9,
        }];
        p.save(&path).unwrap();
        assert_eq!(read(&path)["version"], 3);
        assert_eq!(read(&path)["effects"][0]["effect"], "title");
        let back = ReelProject::load(&path).unwrap();
        assert_eq!(back.effects, p.effects);
        back.validate().unwrap();

        // A version 3 file without effects (a hand edit) loads too.
        let mut v = read(&path);
        v.as_object_mut().unwrap().remove("effects");
        let bare = ReelProject::parse(&path, &serde_json::to_vec(&v).unwrap()).unwrap();
        assert!(bare.effects.is_empty());
    }

    /// A newer build's file is called newer even when an effect kind this
    /// build does not know would stop it parsing.
    #[test]
    fn a_newer_project_is_refused_as_newer_before_its_effects_parse() {
        let mut v = serde_json::to_value(four()).unwrap();
        v["version"] = serde_json::json!(VERSION + 1);
        v["effects"] = serde_json::json!([{"effect": "sparkle", "version": 1, "first": 1,
                                            "last": 1, "params": {}}]);
        let err = ReelProject::parse(Path::new("p.json"), &serde_json::to_vec(&v).unwrap())
            .unwrap_err()
            .to_string();
        let newer = format!(
            "version {} project; this build reads up to {VERSION}",
            VERSION + 1
        );
        assert!(err.contains(&newer), "{err}");
    }

    /// A project naming an effect this build refuses says which one and
    /// why, rather than only that the file is not a project.
    #[test]
    fn effect_params_out_of_range_are_refused_naming_the_effect_and_field() {
        let long = "x".repeat(41);
        for (params, want) in [
            (
                serde_json::json!({"text": "x", "colour": "#fff"}),
                "unknown field `colour`",
            ),
            (
                serde_json::json!({"text": long}),
                "text is 41 characters; at most 40",
            ),
            (
                serde_json::json!({"text": "x", "accent": "gold"}),
                "accent \"gold\"",
            ),
        ] {
            let mut v = serde_json::to_value(four()).unwrap();
            v["version"] = serde_json::json!(3);
            v["effects"] = serde_json::json!([{"effect": "title", "version": 1, "first": 1,
                                                "last": 1, "params": params}]);
            let err = ReelProject::parse(Path::new("p.json"), &serde_json::to_vec(&v).unwrap())
                .unwrap_err()
                .to_string();
            assert!(err.contains("effect 1: title: "), "{err}");
            assert!(err.contains(want), "{err}");
        }
    }

    #[test]
    fn validate_refuses_effect_ranges_overlaps_and_limits_naming_the_effect() {
        // four(): slots of 2, 3, 4 and 5 s.
        let refused = |effects: Vec<EffectUse>, slots: Option<usize>| -> String {
            let mut p = four();
            if let Some(n) = slots {
                p.slots = (0..n)
                    .map(|_| Slot {
                        duration: 0.5,
                        ..p.slots[0].clone()
                    })
                    .collect();
            }
            p.effects = effects;
            format!("{:#}", p.validate().unwrap_err())
        };
        let cases = [
            (
                refused(vec![title("x", 3, 5)], None),
                "effect 1 (title): last is 5, past the cut list's 4",
            ),
            (
                refused(vec![title("x", 3, 2)], None),
                "effect 1 (title): first (3) is after last (2)",
            ),
            (
                refused(vec![title("x", 1, 2), title("y", 2, 3)], None),
                "effects 1 (title) and 2 (title) both cover slot 2",
            ),
            (
                refused(vec![title("x", 1, 13)], Some(13)),
                "effect 1 (title): covers 13 slots",
            ),
            (
                refused(vec![title("x", 1, 4)], None),
                "slots 1-4 run 14.00 s; a title needs 1.5 to 12 s",
            ),
            (
                refused(vec![title("x", 1, 2)], Some(4)),
                "slots 1-2 run 1.00 s",
            ),
        ];
        for (got, want) in cases {
            assert!(got.contains(want), "{got}");
        }
        let mut p = four();
        p.effects = vec![title("x", 1, 2), title("y", 3, 3)];
        p.validate().unwrap();
    }

    fn effect_ranges(p: &ReelProject) -> Vec<(usize, usize)> {
        p.effects.iter().map(|u| (u.first, u.last)).collect()
    }

    #[tokio::test]
    async fn a_drop_shrinks_an_effect_and_dropping_all_its_slots_removes_it() {
        let mut p = four();
        p.effects = vec![title("x", 2, 3)];
        let notes = apply(&mut p, serde_json::json!([{"op": "drop", "slot": 2}]))
            .await
            .unwrap();
        assert_eq!(effect_ranges(&p), [(2, 2)]);
        assert!(
            notes.iter().any(|n| n.contains("now covers slots 2-2")),
            "{notes:?}"
        );

        let mut p = four();
        p.effects = vec![title("x", 2, 3), title("y", 4, 4)];
        let notes = apply(
            &mut p,
            serde_json::json!([{"op": "drop", "slot": 2}, {"op": "drop", "slot": 3}]),
        )
        .await
        .unwrap();
        assert_eq!(effect_ranges(&p), [(2, 2)], "the second title moved up");
        assert_eq!(
            notes,
            ["effect 1 (title over slots 2-3) covered only dropped slots and was removed"]
        );
    }

    #[tokio::test]
    async fn a_drop_in_the_same_batch_can_bring_a_range_back_inside_its_limits() {
        // Slots 2-3 run 3 + 4 s. Retimed to 9 + 4 = 13 s the title would be
        // past its 12 s; dropping slot 3 in the same call leaves it at 9 s.
        let mut p = four();
        p.effects = vec![title("x", 2, 3)];
        apply(
            &mut p,
            serde_json::json!([
                {"op": "retime", "slot": 2, "secs": 9.0},
                {"op": "drop", "slot": 3}
            ]),
        )
        .await
        .unwrap();
        assert_eq!(effect_ranges(&p), [(2, 2)]);

        // Without the drop the batch is still refused.
        let mut p = four();
        p.effects = vec![title("x", 2, 3)];
        let err = apply(
            &mut p,
            serde_json::json!([{"op": "retime", "slot": 2, "secs": 9.0}]),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("run 13.00 s"), "{err}");
    }

    #[tokio::test]
    async fn a_reorder_may_move_a_range_whole_but_never_split_it() {
        let mut p = four();
        p.effects = vec![title("x", 2, 3)];
        let a = assets(&p);
        let err = apply(
            &mut p,
            serde_json::json!([{"op": "reorder", "order": [2, 1, 3, 4]}]),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("would split effect 1 (title over slots 2-3)"),
            "{err}"
        );
        assert_eq!(assets(&p), a, "a refused reorder moved slots");

        // Moving into the range is a split too.
        let mut p = four();
        p.effects = vec![title("x", 2, 3)];
        let err = apply(
            &mut p,
            serde_json::json!([{"op": "reorder", "order": [2, 4, 3, 1]}]),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("effect 1 (title"), "{err}");

        // The whole block moves, and shuffling inside it is fine.
        let mut p = four();
        p.effects = vec![title("x", 2, 3)];
        let a = assets(&p);
        apply(
            &mut p,
            serde_json::json!([{"op": "reorder", "order": [3, 2, 1, 4]}]),
        )
        .await
        .unwrap();
        assert_eq!(effect_ranges(&p), [(1, 2)]);
        apply(
            &mut p,
            serde_json::json!([{"op": "reorder", "order": [1, 2, 4, 3]}]),
        )
        .await
        .unwrap();
        assert_eq!(effect_ranges(&p), [(1, 2)]);
        assert_eq!(assets(&p), [a[2], a[1], a[3], a[0]]);
    }

    #[tokio::test]
    async fn retime_transition_pin_and_rotate_keep_effects_on_their_slots() {
        let mut p = four();
        p.effects = vec![title("x", 2, 3)];
        apply(
            &mut p,
            serde_json::json!([
                {"op": "retime", "slot": 2, "secs": 1.0},
                {"op": "transition", "slot": 3, "style": "crossfade:0.4"},
                {"op": "pin", "slot": 2},
                {"op": "rotate", "slot": 3, "degrees": 90},
            ]),
        )
        .await
        .unwrap();
        assert_eq!(effect_ranges(&p), [(2, 3)]);
        assert_eq!(p.slots[1].duration, 1.0);
    }

    /// Swap keeps the slot's length and place, so the anchoring it goes
    /// through (no drop, no reorder) leaves every range alone.
    #[test]
    fn an_identity_order_anchors_every_effect_in_place() {
        let fx = vec![
            title("x", 1, 2),
            title("y", 4, 4),
            split(5, 7, serde_json::json!({"shapes": ["wedge", "iris"]})),
            punched(8, 9, serde_json::json!({"style": "punch"})),
        ];
        let (kept, notes) =
            anchor_effects(fx.clone(), &[false; 4], 9, &[0, 1, 2, 3, 4, 5, 6, 7, 8]).unwrap();
        assert_eq!(kept, fx);
        assert!(notes.is_empty());
    }

    fn split(first: usize, last: usize, params: serde_json::Value) -> EffectUse {
        EffectUse {
            effect: Effect::new(EffectKind::ShapeSplit, params).unwrap(),
            first,
            last,
            seed: 0,
        }
    }

    /// `n` one-second photo slots joined by cuts.
    fn photos(n: usize) -> ReelProject {
        let mut p = four();
        p.slots = (0..n)
            .map(|_| Slot {
                duration: 1.0,
                asset: AssetId::new(),
                ..p.slots[0].clone()
            })
            .collect();
        p
    }

    #[test]
    fn validate_refuses_a_shape_split_out_of_its_rules_naming_what_breaks() {
        let refused = |n: usize, f: &dyn Fn(&mut ReelProject)| -> String {
            let mut p = photos(n);
            f(&mut p);
            format!("{:#}", p.validate().unwrap_err())
        };
        let cases = [
            (
                refused(6, &|p| {
                    p.slots[3].transition_in = Transition::Crossfade { secs: 0.4 };
                    p.effects = vec![split(2, 6, serde_json::json!({}))];
                }),
                "effect 1 (shape-split): slot 4 joins slot 3 with a transition that is not a cut",
            ),
            (
                refused(6, &|p| p.effects = vec![split(2, 3, serde_json::json!({}))]),
                "covers 2 slots (2-3); a shape-split covers 3 to 10",
            ),
            (
                refused(12, &|p| {
                    p.effects = vec![split(1, 11, serde_json::json!({}))]
                }),
                "covers 11 slots",
            ),
            (
                refused(6, &|p| {
                    p.slots[2].duration = 0.2;
                    p.effects = vec![split(2, 6, serde_json::json!({}))];
                }),
                "slot 3 runs 0.20 s; a shape-split's slots run 0.25 to 3 s",
            ),
            (
                refused(6, &|p| {
                    p.slots[2].duration = 3.5;
                    p.effects = vec![split(2, 6, serde_json::json!({}))];
                }),
                "slot 3 runs 3.50 s",
            ),
            (
                refused(6, &|p| {
                    for s in &mut p.slots[1..5] {
                        s.duration = 3.0;
                    }
                    p.effects = vec![split(2, 5, serde_json::json!({}))];
                }),
                "slots 2-5 run 12.00 s; a shape-split needs 0.75 to 10 s",
            ),
            (
                refused(6, &|p| {
                    p.effects = vec![split(
                        2,
                        6,
                        serde_json::json!({"shapes": ["wedge", "iris"]}),
                    )]
                }),
                "effect 1 (shape-split): shapes lists 2 shape(s); slots 2-6 open 4",
            ),
        ];
        for (got, want) in cases {
            assert!(got.contains(want), "{got}");
        }
        // The joints into and out of the range are free.
        let mut p = photos(7);
        p.slots[1].transition_in = Transition::Crossfade { secs: 0.4 };
        p.slots[6].transition_in = Transition::DipToBlack { secs: 0.4 };
        p.effects = vec![split(2, 6, serde_json::json!({}))];
        p.validate().unwrap();
    }

    #[tokio::test]
    async fn edits_keep_a_shape_splits_inner_joints_cuts() {
        // Added over a crossfade inside: refused, naming the slot.
        let mut p = photos(6);
        p.slots[3].transition_in = Transition::Crossfade { secs: 0.4 };
        let err = apply(
            &mut p,
            serde_json::json!([{"op": "add_effect", "effect": "shape-split", "first": 2,
                                "last": 6, "params": {}}]),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("slot 4 joins slot 3"), "{err}");
        assert!(p.effects.is_empty());

        // A transition inside the range: refused; into it: fine. (A refused
        // edit leaves the project in memory part-changed, so each case
        // starts again from a fresh one.)
        let fresh = || {
            let mut p = photos(6);
            p.effects = vec![split(2, 6, serde_json::json!({}))];
            p
        };
        let mut p = fresh();
        let err = apply(
            &mut p,
            serde_json::json!([{"op": "transition", "slot": 4, "style": "crossfade:0.4"}]),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("effect 1 (shape-split): slot 4 joins slot 3"),
            "{err}"
        );
        assert!(err.contains("make slot 4's transition a cut"), "{err}");
        let mut p = fresh();
        apply(
            &mut p,
            serde_json::json!([{"op": "transition", "slot": 2, "style": "crossfade:0.4"}]),
        )
        .await
        .unwrap();

        // Shuffling the range moves that crossfade inside: refused by the
        // cut rule, not as a split.
        let a = assets(&p);
        let err = apply(
            &mut p,
            serde_json::json!([{"op": "reorder", "order": [1, 3, 2, 4, 5, 6]}]),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("slot 3 joins slot 2 with a transition that is not a cut"),
            "{err}"
        );
        assert!(!err.contains("would split"), "{err}");
        assert_eq!(assets(&p), a);

        // A retime inside keeps the effect on its slots and the rule holds;
        // past a slot's 3 s it is refused.
        apply(
            &mut p,
            serde_json::json!([{"op": "retime", "slot": 4, "secs": 2.5}]),
        )
        .await
        .unwrap();
        assert_eq!(effect_ranges(&p), [(2, 6)]);
        assert_eq!(p.slots[3].duration, 2.5);
        p.validate().unwrap();
        let err = apply(
            &mut p,
            serde_json::json!([{"op": "retime", "slot": 4, "secs": 3.5}]),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("slot 4 runs 3.50 s"), "{err}");

        // The rule is checked before a swap searches anything (this config
        // has no library or model to search with).
        let mut p = fresh();
        let err = apply(
            &mut p,
            serde_json::json!([
                {"op": "transition", "slot": 5, "style": "dip"},
                {"op": "swap", "slot": 3, "query": "a beach"},
            ]),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("slot 5 joins slot 4"), "{err}");
    }

    #[tokio::test]
    async fn a_drop_inside_a_shape_split_fits_its_shapes_list_or_resets_it() {
        let shapes = serde_json::json!({"shapes": ["wedge", "slice", "slice", "iris"]});
        let mut p = photos(7);
        p.effects = vec![split(2, 6, shapes.clone())];
        let notes = apply(&mut p, serde_json::json!([{"op": "drop", "slot": 4}]))
            .await
            .unwrap();
        assert_eq!(effect_ranges(&p), [(2, 5)]);
        let Effect::ShapeSplit(params) = &p.effects[0].effect else {
            panic!("not a shape-split")
        };
        assert_eq!(params.shapes, None);
        assert!(
            notes
                .iter()
                .any(|n| n.contains("its 4 shapes no longer fit slots 2-5")),
            "{notes:?}"
        );
        p.validate().unwrap();

        // A shorter list in the same call is kept: only the final range is
        // checked against it.
        let mut p = photos(7);
        p.effects = vec![split(2, 6, shapes)];
        apply(
            &mut p,
            serde_json::json!([
                {"op": "drop", "slot": 4},
                {"op": "set_effect_params", "effect": 1,
                 "params": {"shapes": ["wedge", "slice", "iris"]}},
            ]),
        )
        .await
        .unwrap();
        let Effect::ShapeSplit(params) = &p.effects[0].effect else {
            panic!("not a shape-split")
        };
        assert_eq!(params.shapes.as_ref().map(Vec::len), Some(3));

        // A list sized for the range before the drop, set in that same
        // call (or added with it), is refused rather than silently reset.
        for set in [
            serde_json::json!({"op": "set_effect_params", "effect": 1,
                               "params": {"shapes": ["wedge", "slice", "slice", "iris"]}}),
            serde_json::json!({"op": "add_effect", "effect": "shape-split",
                               "first": 2, "last": 6,
                               "params": {"shapes": ["wedge", "slice", "slice", "iris"]}}),
        ] {
            let mut q = photos(7);
            q.effects = vec![split(2, 6, serde_json::json!({}))];
            let before = q.effects.clone();
            let mut ops = vec![serde_json::json!({"op": "drop", "slot": 4}), set];
            if ops[1]["op"] == "add_effect" {
                ops.insert(0, serde_json::json!({"op": "remove_effect", "effect": 1}));
            }
            let err = apply(&mut q, serde_json::Value::Array(ops))
                .await
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("shapes lists 4 shape(s); slots 2-5 open 3"),
                "{err}"
            );
            assert_eq!(q.effects, before);
        }

        // A project with a shape-split saves as format 4.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.eidetic.json");
        p.save(&path).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(v["version"], 4);
        assert_eq!(v["effects"][0]["effect"], "shape-split");
        assert_eq!(ReelProject::load(&path).unwrap().effects, p.effects);
    }

    /// An edit that would take an effect out of its limits is refused, the
    /// way out named, and nothing changes.
    #[tokio::test]
    async fn edits_that_break_an_effects_limits_are_refused_with_the_way_out() {
        let mut p = four();
        p.effects = vec![title("x", 2, 3)];
        let err = apply(
            &mut p,
            serde_json::json!([
                {"op": "retime", "slot": 2, "secs": 0.5},
                {"op": "retime", "slot": 3, "secs": 0.5},
            ]),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("effect 1 (title): slots 2-3 run 1.00 s"),
            "{err}"
        );
        assert!(err.contains("remove_effect"), "{err}");

        let mut p = four();
        p.slots[0].duration = 1.0;
        p.effects = vec![title("x", 1, 2)];
        let err = apply(&mut p, serde_json::json!([{"op": "drop", "slot": 2}]))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("effect 1 (title): slots 1-1 run 1.00 s"),
            "{err}"
        );
        // Removing it in the same call lets the drop through.
        apply(
            &mut p,
            serde_json::json!([{"op": "drop", "slot": 2}, {"op": "remove_effect", "effect": 1}]),
        )
        .await
        .unwrap();
        assert!(p.effects.is_empty());
    }

    /// Four video slots of 2-5 s with a face, framed `frame` at `size`.
    fn videos(size: (u32, u32), frame: &str) -> ReelProject {
        let mut p = four();
        for s in &mut p.slots {
            s.kind = SlotKind::Video;
            s.focus_x = Some(0.5);
        }
        p.width = size.0;
        p.height = size.1;
        p.frame = frame.into();
        p
    }

    fn behind(text: &str, slot: usize) -> EffectUse {
        EffectUse {
            effect: Effect::new(
                EffectKind::TextBehindSubject,
                serde_json::json!({"text": text}),
            )
            .unwrap(),
            first: slot,
            last: slot,
            seed: 0,
        }
    }

    /// `apply` with the config's models dir kept, to show nothing reached it.
    async fn apply_without_models(p: &mut ReelProject, ops: serde_json::Value) -> String {
        let dir = tempfile::tempdir().unwrap();
        let ops: Vec<EditOp> = serde_json::from_value(ops).unwrap();
        let err = apply_ops(p, &ops, &config(dir.path()), &no_model())
            .await
            .unwrap_err();
        assert!(
            !dir.path().join("models").exists(),
            "a refused edit touched the models dir: {err:#}"
        );
        format!("{err:#}")
    }

    /// Ranges, lengths, params and framing a text-behind-subject cannot
    /// take are refused naming the field or the limit, before any model is
    /// loaded, and the effect list stays as it was.
    #[tokio::test]
    async fn text_behind_edits_refuse_bad_ranges_params_and_framing() {
        let add = |first: usize, last: usize, params: serde_json::Value| {
            serde_json::json!([{"op": "add_effect", "effect": "text-behind-subject",
                                "first": first, "last": last, "params": params}])
        };
        let portrait = (1080, 1920);
        let text = serde_json::json!({"text": "Ladakh"});
        for (ops, want) in [
            (
                add(1, 2, text.clone()),
                "covers 2 slots (1-2); a text-behind-subject covers 1 to 1",
            ),
            (
                add(4, 4, serde_json::json!({"text": ""})),
                "text is empty; text-behind-subject needs 1 to 16 characters",
            ),
            (
                add(4, 4, serde_json::json!({"text": "x".repeat(17)})),
                "text is 17 characters; at most 16",
            ),
            (
                add(4, 4, serde_json::json!({"text": "x", "size": 3})),
                "unknown field `size`",
            ),
        ] {
            let mut p = videos(portrait, "cover");
            let err = apply_without_models(&mut p, ops.clone()).await;
            assert!(err.contains(want), "{ops}: {err}");
            assert!(p.effects.is_empty(), "{ops}");
        }

        // A slot under 1.5 s (slot 1 runs 2 s, retimed to 1.2 s).
        let mut p = videos(portrait, "cover");
        let err = apply_without_models(
            &mut p,
            serde_json::json!([
                {"op": "retime", "slot": 1, "secs": 1.2},
                {"op": "add_effect", "effect": "text-behind-subject", "first": 1, "last": 1,
                 "params": {"text": "x"}},
            ]),
        )
        .await;
        assert!(
            err.contains("slot 1 runs 1.20 s; a text-behind-subject's slots run 1.5 to 6 s"),
            "{err}"
        );

        // Framing that is not cover: each cause named, with the way out.
        let scenic = {
            let mut p = videos(portrait, "cover");
            p.slots[1].kind = SlotKind::PhotoScenic;
            p
        };
        let faceless = {
            let mut p = videos(portrait, "auto");
            p.slots[1].focus_x = None;
            p
        };
        for (mut p, want) in [
            (videos(portrait, "pad"), "slot 2 is framed pad"),
            (
                videos(portrait, "blur"),
                "slot 2 is framed blur (--frame blur)",
            ),
            (videos((1920, 1080), "auto"), "slot 2 is framed pad"),
            (scenic, "slot 2 is a scenic photo"),
            (faceless, "frame auto and the clip has no face data"),
        ] {
            let err = apply_without_models(&mut p, add(2, 2, text.clone())).await;
            assert!(
                err.contains(
                    "effect 1 (text-behind-subject over slots 2-2): it needs a cover-framed slot"
                ),
                "{err}"
            );
            assert!(err.contains(want), "{want}: {err}");
            assert!(err.contains("nothing was changed"), "{err}");
        }
    }

    /// Edits that leave its footage alone keep a text-behind-subject on its
    /// slot without sampling it (no model is loaded): a transition into it
    /// and a reorder that carries it along. A retime or rotate of its slot
    /// mattes it again.
    #[tokio::test]
    async fn text_behind_stays_on_its_slot_through_edits_that_keep_it() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let mut p = videos((1080, 1920), "cover");
        p.effects = vec![behind("Ladakh", 3)];
        let ops: Vec<EditOp> = serde_json::from_value(serde_json::json!([
            {"op": "transition", "slot": 3, "style": "crossfade:0.4"},
            {"op": "reorder", "order": [3, 1, 2, 4]},
        ]))
        .unwrap();
        apply_ops(&mut p, &ops, &config, &no_model()).await.unwrap();
        assert_eq!(effect_ranges(&p), [(1, 1)]);
        assert_eq!(p.effects[0].effect.kind(), EffectKind::TextBehindSubject);
        assert!(!dir.path().join("models").exists());
        p.validate().unwrap();

        // A retime or rotate changes the frames its slot shows, so the shot
        // is matted again: here the models dir is a plain file, so the
        // model load fails at once (no download) and the edit is refused.
        std::fs::write(dir.path().join("models"), b"").unwrap();
        for op in [
            serde_json::json!({"op": "retime", "slot": 3, "secs": 5.5}),
            serde_json::json!({"op": "rotate", "slot": 3, "degrees": 90}),
        ] {
            let mut q = videos((1080, 1920), "cover");
            q.effects = vec![behind("Ladakh", 3)];
            let ops: Vec<EditOp> = serde_json::from_value(serde_json::json!([op])).unwrap();
            let err = format!(
                "{:#}",
                apply_ops(&mut q, &ops, &config, &no_model())
                    .await
                    .unwrap_err()
            );
            // Without ffmpeg (a build without native deps) the check stops
            // one step earlier; either way the shot is checked again.
            assert!(
                err.contains("load the person-matte model")
                    || err.contains("to check a text-behind-subject"),
                "{op}: {err}"
            );
        }
        std::fs::remove_file(dir.path().join("models")).unwrap();

        // A retime out of its limits is refused like any effect's.
        let err = apply_without_models(
            &mut p,
            serde_json::json!([{"op": "retime", "slot": 1, "secs": 6.5}]),
        )
        .await;
        assert!(err.contains("slot 1 runs 6.50 s"), "{err}");

        // Dropping its slot removes it, and nothing is sampled.
        let mut p = videos((1080, 1920), "cover");
        p.effects = vec![behind("Ladakh", 3)];
        let notes = apply(&mut p, serde_json::json!([{"op": "drop", "slot": 3}]))
            .await
            .unwrap();
        assert!(p.effects.is_empty());
        assert!(notes[0].contains("covered only dropped slots"), "{notes:?}");
    }

    /// The text-behind-subject needs format 5.
    #[test]
    fn a_text_behind_project_saves_as_version_5() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.json");
        let mut p = videos((1080, 1920), "cover");
        p.effects = vec![behind("Ladakh", 2)];
        p.save(&path).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(v["version"], 5);
        assert_eq!(v["effects"][0]["effect"], "text-behind-subject");
        assert_eq!(ReelProject::load(&path).unwrap().effects, p.effects);
    }

    fn popped(slot: usize) -> EffectUse {
        EffectUse {
            effect: Effect::new(EffectKind::SubjectPop, serde_json::json!({})).unwrap(),
            first: slot,
            last: slot,
            seed: 0,
        }
    }

    /// Ranges, lengths, params and framing a subject-pop cannot take are
    /// refused naming the field or the limit, before any model is loaded,
    /// and the effect list stays as it was.
    #[tokio::test]
    async fn subject_pop_edits_refuse_bad_ranges_params_and_framing() {
        let add = |first: usize, last: usize, params: serde_json::Value| {
            serde_json::json!({"op": "add_effect", "effect": "subject-pop",
                               "first": first, "last": last, "params": params})
        };
        let portrait = (1080, 1920);
        let none = serde_json::json!({});
        for (ops, want) in [
            (
                serde_json::json!([add(1, 2, none.clone())]),
                "covers 2 slots (1-2); a subject-pop covers 1 to 1",
            ),
            (
                serde_json::json!([{"op": "retime", "slot": 1, "secs": 0.8}, add(1, 1, none.clone())]),
                "slot 1 runs 0.80 s; a subject-pop's slots run 1 to 8 s",
            ),
            (
                serde_json::json!([{"op": "retime", "slot": 1, "secs": 8.5}, add(1, 1, none.clone())]),
                "slot 1 runs 8.50 s",
            ),
            (
                serde_json::json!([add(2, 2, serde_json::json!({"halo": 1}))]),
                "subject-pop: params: unknown field `halo`",
            ),
            (
                serde_json::json!([add(2, 2, serde_json::json!({"amount": 2}))]),
                "amount 2 is outside 0 to 1",
            ),
            (
                serde_json::json!([add(2, 2, serde_json::json!({"background": "sepia"}))]),
                "background: unknown variant `sepia`",
            ),
        ] {
            let mut p = videos(portrait, "cover");
            let err = apply_without_models(&mut p, ops.clone()).await;
            assert!(err.contains(want), "{ops}: {err}");
            assert!(p.effects.is_empty(), "{ops}");
        }

        // One effect per slot: not on a text-behind-subject's slot.
        let mut p = videos(portrait, "cover");
        p.effects = vec![behind("Ladakh", 2)];
        let err = apply_without_models(&mut p, serde_json::json!([add(2, 2, none.clone())])).await;
        assert!(
            err.contains("effects 1 (text-behind-subject) and 2 (subject-pop) both cover slot 2"),
            "{err}"
        );
        assert_eq!(p.effects, [behind("Ladakh", 2)]);

        // Framing that is not cover: each cause named, with the way out.
        let scenic = {
            let mut p = videos(portrait, "cover");
            p.slots[1].kind = SlotKind::PhotoScenic;
            p
        };
        for (mut p, want) in [
            (videos(portrait, "pad"), "slot 2 is framed pad"),
            (
                videos(portrait, "blur"),
                "slot 2 is framed blur (--frame blur)",
            ),
            (videos((1920, 1080), "auto"), "slot 2 is framed pad"),
            (scenic, "slot 2 is a scenic photo"),
        ] {
            let err =
                apply_without_models(&mut p, serde_json::json!([add(2, 2, none.clone())])).await;
            assert!(
                err.contains("effect 1 (subject-pop over slots 2-2): it needs a cover-framed slot"),
                "{err}"
            );
            assert!(err.contains(want), "{want}: {err}");
            assert!(err.contains("nothing was changed"), "{err}");
        }
    }

    /// Edits that leave its footage alone keep a subject-pop on its slot
    /// without sampling it (no model is loaded); a retime or rotate of its
    /// slot mattes it again.
    #[tokio::test]
    async fn subject_pop_stays_on_its_slot_through_edits_that_keep_it() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let mut p = videos((1080, 1920), "cover");
        p.effects = vec![popped(3)];
        let ops: Vec<EditOp> = serde_json::from_value(serde_json::json!([
            {"op": "transition", "slot": 3, "style": "crossfade:0.4"},
            {"op": "reorder", "order": [3, 1, 2, 4]},
        ]))
        .unwrap();
        apply_ops(&mut p, &ops, &config, &no_model()).await.unwrap();
        assert_eq!(effect_ranges(&p), [(1, 1)]);
        assert_eq!(p.effects[0].effect.kind(), EffectKind::SubjectPop);
        assert!(!dir.path().join("models").exists());
        p.validate().unwrap();

        // Here the models dir is a plain file, so the model load fails at
        // once (no download) and the edit is refused.
        std::fs::write(dir.path().join("models"), b"").unwrap();
        for op in [
            serde_json::json!({"op": "retime", "slot": 3, "secs": 5.5}),
            serde_json::json!({"op": "rotate", "slot": 3, "degrees": 90}),
            serde_json::json!({"op": "add_effect", "effect": "subject-pop", "first": 2, "last": 2,
                               "params": {"background": "dim"}}),
        ] {
            let mut q = videos((1080, 1920), "cover");
            q.effects = vec![popped(3)];
            let ops: Vec<EditOp> = serde_json::from_value(serde_json::json!([op])).unwrap();
            let err = format!(
                "{:#}",
                apply_ops(&mut q, &ops, &config, &no_model())
                    .await
                    .unwrap_err()
            );
            // Without ffmpeg the check stops one step earlier; either way
            // the shot is checked again.
            assert!(
                err.contains("load the person-matte model")
                    || err.contains("to check a text-behind-subject"),
                "{op}: {err}"
            );
        }
    }

    /// The uses an edit checks again: a cutout effect that was set or
    /// added, or whose slot a swap, retime or rotate changed; not a title,
    /// and not one whose slot nothing touched. A swap keeps the use on its
    /// slot through anchoring.
    #[test]
    fn an_edit_rechecks_a_cutout_effect_whose_footage_it_changed() {
        let fx = [title("x", 1, 2), behind("Ladakh", 3), popped(4)];
        let ops = |pairs: &[(usize, &str)]| -> std::collections::HashMap<usize, String> {
            pairs.iter().map(|&(i, op)| (i, op.to_string())).collect()
        };
        for op in ["swap 4", "retime 4", "rotate 4"] {
            assert_eq!(
                rechecked(&fx, vec![None; 3], &ops(&[(3, op)])),
                [(3, op.to_string())]
            );
        }
        // A swap of another slot, or of the title's, checks nothing.
        assert!(rechecked(&fx, vec![None; 3], &ops(&[(1, "swap 2"), (0, "swap 1")])).is_empty());
        // Set or added: the op that did it.
        let fresh = vec![
            None,
            Some("set_effect_params 2".into()),
            Some("add_effect".into()),
        ];
        assert_eq!(
            rechecked(&fx, fresh, &ops(&[(3, "swap 4")])),
            [(2, "set_effect_params 2".into()), (3, "add_effect".into())]
        );
        // The swap's slot keeps its place, so the effect stays on it.
        let (kept, notes) = anchor_effects(fx.to_vec(), &[false; 3], 4, &[0, 1, 2, 3]).unwrap();
        assert_eq!(kept, fx);
        assert!(notes.is_empty(), "{notes:?}");
    }

    /// The subject-pop needs format 6.
    #[test]
    fn a_subject_pop_project_saves_as_version_6() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.json");
        let mut p = videos((1080, 1920), "cover");
        p.effects = vec![behind("Ladakh", 1), popped(2)];
        p.save(&path).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(v["version"], 6);
        assert_eq!(v["effects"][1]["effect"], "subject-pop");
        assert_eq!(
            v["effects"][1]["params"],
            serde_json::json!({"background": "blur", "amount": 0.6})
        );
        assert_eq!(ReelProject::load(&path).unwrap().effects, p.effects);
    }

    fn punched(first: usize, last: usize, params: serde_json::Value) -> EffectUse {
        EffectUse {
            effect: Effect::new(EffectKind::PunchIn, params).unwrap(),
            first,
            last,
            seed: 0,
        }
    }

    /// A grid with `beats` (seconds) at 120 bpm.
    fn beat_grid(beats: Vec<f64>) -> BeatGrid {
        BeatGrid {
            bpm: 120.0,
            beats,
            downbeats: vec![],
            high_energy: vec![],
            tracker: eidetic_ingest::beats::Tracker::Ellis,
            model: None,
            fallback: None,
        }
    }

    /// [`four`] (slots of 2, 3, 4 and 5 s from reel 0, 2, 5 and 9 s) with a
    /// beat every 0.5 s.
    fn four_on_beats() -> ReelProject {
        let mut p = four();
        p.grid = Some(beat_grid((0..=40).map(|i| f64::from(i) * 0.5).collect()));
        p
    }

    fn add_punch(first: usize, last: usize, params: serde_json::Value) -> serde_json::Value {
        serde_json::json!([{"op": "add_effect", "effect": "punch-in", "first": first,
                            "last": last, "params": params}])
    }

    /// A punch-in edit is refused, before any model is loaded, when its slot
    /// already has an effect, when the reel has no beat grid, or when its
    /// range gets no hit; one that fits is added.
    #[tokio::test]
    async fn punch_in_edits_need_a_slot_of_its_own_the_beat_grid_and_a_hit() {
        for (setup, ops, want) in [
            (
                four_on_beats as fn() -> ReelProject,
                add_punch(2, 3, serde_json::json!({})),
                "effects 1 (title) and 2 (punch-in) both cover slot 2; at most one effect per slot",
            ),
            (
                four,
                add_punch(3, 4, serde_json::json!({})),
                "effect 2 (punch-in over slots 3-4): punch-in zooms on the music's beats, and \
                 this reel has no beat grid",
            ),
            (
                four_on_beats,
                add_punch(1, 1, serde_json::json!({"every": 4})),
                "effect 2 (punch-in over slots 1-1): no slot gets a hit: a hit lands on every \
                 4th beat after a slot's cut and at least 0.15 s before its end, and slots 1-1 \
                 hold 3 such beat(s)",
            ),
            (
                four_on_beats,
                add_punch(3, 3, serde_json::json!({"every": 3})),
                "every 3 is not 1, 2 or 4",
            ),
        ] {
            let mut p = setup();
            p.effects = vec![title("x", 2, 2)];
            let err = apply_without_models(&mut p, ops.clone()).await;
            assert!(err.contains(want), "{ops}: {err}");
        }
        let mut p = four_on_beats();
        p.effects = vec![title("x", 2, 2)];
        apply(
            &mut p,
            add_punch(3, 4, serde_json::json!({"style": "punch"})),
        )
        .await
        .unwrap();
        assert_eq!(effect_ranges(&p), [(2, 2), (3, 4)]);
        assert_eq!(p.effects[1].effect.kind(), EffectKind::PunchIn);
        p.validate().unwrap();
    }

    /// The hits are not stored: a retime keeps the effect on its slots and
    /// moves them on the next render, and one that leaves the range without
    /// a hit is refused.
    #[tokio::test]
    async fn a_retime_keeps_a_punch_in_on_its_slots_and_moves_its_hits() {
        let hits = |p: &ReelProject| -> Vec<f64> {
            let beats = &p.grid.as_ref().unwrap().beats;
            let start: f64 = p.slots[..2].iter().map(|s| s.duration).sum();
            effects::punch_in::hits(beats, start, p.slots[2].duration, 2)
        };
        let mut p = four_on_beats();
        p.effects = vec![punched(3, 4, serde_json::json!({}))];
        let before = hits(&p);
        assert_eq!(before, [6.0, 7.0, 8.0]);
        apply(
            &mut p,
            serde_json::json!([{"op": "retime", "slot": 1, "secs": 2.5}]),
        )
        .await
        .unwrap();
        assert_eq!(effect_ranges(&p), [(3, 4)]);
        let stored = serde_json::to_value(&p.effects[0]).unwrap();
        assert_eq!(
            stored["params"],
            serde_json::json!({"style": "pulse", "scale": 1.12, "every": 2})
        );
        assert_eq!(hits(&p), [6.5, 7.5, 8.5]);

        // Slot 1 (2 s, four beats) has one hit with every 2; cut to 0.9 s it
        // has none, and neither has the range.
        let mut p = four_on_beats();
        p.effects = vec![punched(1, 1, serde_json::json!({}))];
        let err = apply_without_models(
            &mut p,
            serde_json::json!([{"op": "retime", "slot": 1, "secs": 0.9}]),
        )
        .await;
        assert!(
            err.contains("effect 1 (punch-in over slots 1-1): no slot gets a hit"),
            "{err}"
        );
        assert!(err.ends_with("; nothing was changed"), "{err}");
    }

    /// The stored grid is already on the reel's timeline: a reel whose
    /// music starts 2 s into a track whose only beats are at 2.5-3.5 s has
    /// hits at 0.5-1.5 s of its first slot, and the edit takes them as is.
    #[tokio::test]
    async fn a_mid_track_start_reads_the_stored_grid_on_the_reels_timeline() {
        let mut p = four();
        p.audio_start = 2.0;
        p.grid = Some(beat_grid(vec![2.5, 3.0, 3.5]).starting_at(2.0));
        apply(&mut p, add_punch(1, 1, serde_json::json!({"every": 1})))
            .await
            .unwrap();
        let beats = &p.grid.as_ref().unwrap().beats;
        assert_eq!(
            effects::punch_in::hits(beats, 0.0, p.slots[0].duration, 1),
            [0.5, 1.0, 1.5]
        );
    }

    /// The punch-in needs format 7.
    #[test]
    fn a_punch_in_project_saves_as_version_7() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.json");
        let mut p = four_on_beats();
        p.effects = vec![
            title("x", 1, 1),
            punched(2, 4, serde_json::json!({"every": 1})),
        ];
        p.save(&path).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(v["version"], 7);
        assert_eq!(v["effects"][1]["effect"], "punch-in");
        assert_eq!(
            v["effects"][1]["params"],
            serde_json::json!({"style": "pulse", "scale": 1.12, "every": 1})
        );
        let back = ReelProject::load(&path).unwrap();
        assert_eq!(back.effects, p.effects);
        back.validate().unwrap();
    }

    /// A flash needs format 8 even without effects, and one out of its
    /// ranges in a loaded file is refused naming the slot.
    #[test]
    fn a_flash_saves_as_version_8_and_is_range_checked_on_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.json");
        let read = |path: &Path| -> serde_json::Value {
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
        };
        let mut p = four();
        p.slots[2].transition_in = reel::Transition::parse("flash:0.25:0.8").unwrap();
        p.save(&path).unwrap();
        let v = read(&path);
        assert_eq!(v["version"], 8);
        assert_eq!(
            v["slots"][2]["transition_in"],
            serde_json::json!({"flash": {"strength": 0.8, "fade": 0.25}})
        );
        let back = ReelProject::load(&path).unwrap();
        assert_eq!(back.slots[2].transition_in, p.slots[2].transition_in);
        // A mid-track start does not lower it.
        p.audio_start = 3.0;
        p.save(&path).unwrap();
        assert_eq!(read(&path)["version"], 8);

        let mut v = read(&path);
        v["slots"][2]["transition_in"]["flash"]["strength"] = serde_json::json!(2.0);
        let err = ReelProject::parse(&path, &serde_json::to_vec(&v).unwrap())
            .unwrap()
            .validate()
            .unwrap_err();
        assert!(
            format!("{err:#}")
                .contains("slot 3's transition: a flash's strength is 2; it must be 0.1 to 1"),
            "{err:#}"
        );
    }

    /// A freeze-title needs format 8 and round-trips on the last slot.
    #[test]
    fn a_freeze_title_project_saves_as_version_8() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.json");
        let mut p = four();
        let n = p.slots.len();
        p.slots[n - 1].duration = 2.0;
        p.effects = vec![EffectUse {
            effect: Effect::new(
                EffectKind::FreezeTitle,
                serde_json::json!({"text": "Goa", "subtitle": "March 2026"}),
            )
            .unwrap(),
            first: n,
            last: n,
            seed: 0,
        }];
        p.save(&path).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(v["version"], 8);
        assert_eq!(v["effects"][0]["effect"], "freeze-title");
        let back = ReelProject::load(&path).unwrap();
        assert_eq!(back.effects, p.effects);
        back.validate().unwrap();
    }

    /// A recipe that cuts on flashes and closes on a freeze-title, planned
    /// over three slots of selfie-sky.mp4 (one per section) with the real
    /// frame check, renders through the effects engine: the title is placed
    /// on the last slot, the reel runs its planned length, and it ends on
    /// held frames once the title has landed.
    ///
    /// Needs the person-matte model (`EIDETIC_MODELS_CACHE`), the fixtures
    /// (`EIDETIC_MATTE_FIXTURES`) and an installed engine
    /// (`EIDETIC_TEST_ENGINE_DIR`, a `<cache dir>/engine`); skips without
    /// them unless `EIDETIC_REQUIRE_MATTE=1` or `EIDETIC_REQUIRE_ENGINE=1`.
    #[test]
    fn a_recipe_closing_on_a_freeze_title_with_flash_cuts_plans_and_renders() {
        let skip = |var: &str, why: String| {
            let required = std::env::var(var).is_ok_and(|v| v == "1");
            assert!(!required, "{var}=1, but {why}");
            eprintln!("skipping: {why}");
        };
        let models = match Config::from_env() {
            Ok(c) => c.paths.models_cache,
            Err(e) => return skip("EIDETIC_REQUIRE_MATTE", format!("no models cache: {e}")),
        };
        if !eidetic_ml::matte::model_path(&models).is_file() {
            return skip("EIDETIC_REQUIRE_MATTE", "no person-matte model".into());
        }
        let Some(selfie) = std::env::var_os("EIDETIC_MATTE_FIXTURES")
            .map(|d| PathBuf::from(d).join("selfie-sky.mp4"))
            .filter(|p| p.is_file())
        else {
            return skip(
                "EIDETIC_REQUIRE_MATTE",
                "set EIDETIC_MATTE_FIXTURES to the dir holding selfie-sky.mp4".into(),
            );
        };
        let Some(engine_dir) = std::env::var_os("EIDETIC_TEST_ENGINE_DIR").map(PathBuf::from)
        else {
            return skip(
                "EIDETIC_REQUIRE_ENGINE",
                "set EIDETIC_TEST_ENGINE_DIR to an installed <cache dir>/engine".into(),
            );
        };
        let Some(ffmpeg) = eidetic_ingest::video::ffmpeg() else {
            return skip("EIDETIC_REQUIRE_ENGINE", "ffmpeg not installed".into());
        };
        let recipe = serde_json::json!({
            "recipe": 2,
            "name": "Ending",
            "transition": "flash:0.25",
            "sections": [
                {"role": "opening", "queries": ["sky"]},
                {"role": "drop", "queries": ["sky"]},
                {"role": "closing", "queries": ["sky"],
                 "effect": {"use": "freeze-title", "text": "{place}", "subtitle": "July 2026"}}
            ]
        });
        let r = crate::recipe::parse(&serde_json::to_vec(&recipe).unwrap()).unwrap();
        let sections = crate::recipe::plan(&r, &Default::default()).unwrap();
        // The last slot plays from 0.4 s, once the tree in the clip's first
        // frames has left the band; it freezes 1.5 s before its end.
        let slots: Vec<Slot> = [(0.0, 0.5), (0.5, 0.5), (0.4, 1.6)]
            .iter()
            .enumerate()
            .map(|(i, &(start, duration))| Slot {
                source: selfie.clone(),
                kind: SlotKind::Video,
                start,
                duration,
                focus_x: Some(0.5),
                transition_in: if i == 0 {
                    Transition::Cut
                } else {
                    sections[i].transition
                },
                ..slot()
            })
            .collect();
        let work = tempfile::tempdir().unwrap();
        let out = work.path().join("ending.mp4");
        let size = (540, 960);
        let mut p = ReelProject::new(
            "ending".into(),
            size,
            "cover".into(),
            None,
            None,
            &out,
            slots,
        );
        let mut paths = config(work.path()).paths;
        paths.models_cache = models.clone();
        paths.cache_dir = engine_dir.parent().unwrap().to_path_buf();
        let mut matte = None;
        let notes = place_recipe_effects(
            &mut p,
            &[0, 1, 2],
            &sections,
            &[Some("Goa".into()), Some("Goa".into()), Some("Goa".into())],
            None,
            matte_check(
                &mut matte,
                &paths,
                reel::Fit::Cover,
                size,
                reel::Look::Natural,
            ),
        )
        .unwrap();
        assert_eq!(
            notes,
            ["closing: freeze-title \"Goa\" placed on slot 3 (Goa)"],
            "{notes:?}"
        );
        let flash = Transition::Flash {
            strength: 0.6,
            fade: 0.25,
        };
        assert_eq!(p.slots[1].transition_in, flash);
        assert_eq!(p.slots[2].transition_in, flash);
        reel::render(
            &p.slots,
            &p.effects,
            &out,
            size.0,
            size.1,
            reel::Fit::Cover,
            reel::Look::Natural,
            None,
            &reel::Publish::default(),
            reel::Photos {
                library_dir: &paths.library_dir,
                originals: true,
                hashes: &std::collections::HashMap::new(),
            },
            &paths.cache_dir,
            &paths.models_cache,
            reel::Engine::Hyperframes,
        )
        .unwrap_or_else(|e| panic!("{e:#}"));
        let rgb = std::process::Command::new(ffmpeg)
            .args(["-v", "error", "-i"])
            .arg(&out)
            .args(["-f", "rawvideo", "-pix_fmt", "rgb24", "-"])
            .output()
            .unwrap();
        let frame = (size.0 * size.1 * 3) as usize;
        let frames: Vec<&[u8]> = rgb.stdout.chunks_exact(frame).collect();
        assert_eq!(frames.len(), 78, "2.6 s at 30 fps");
        // The flash into slot 2 lands on reel frame 15.
        let mean = |f: &[u8]| f.iter().map(|&b| f64::from(b)).sum::<f64>() / f.len() as f64;
        let (before, cut) = (mean(frames[14]), mean(frames[15]));
        assert!(cut > before + 10.0, "frame 15 {cut} vs frame 14 {before}");
        // The freeze is at reel frame 30 + 3; the title lands by 0.5 s
        // before the end.
        let landed = frames.len() - 14;
        for (n, f) in frames.iter().enumerate().skip(landed) {
            let off = f
                .iter()
                .zip(frames[landed])
                .map(|(a, b)| a.abs_diff(*b))
                .max()
                .unwrap_or(0);
            // x264 codes a held picture with a few levels of drift (measured:
            // max 6, mean 0.02); a moving title is tens of levels off.
            assert!(off <= 8, "frame {n} is {off} levels off frame {landed}");
        }
    }

    /// The postcard starter's sections, as planning fills them.
    fn postcard() -> Vec<crate::recipe::Planned> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../recipes/postcard.json");
        let r = crate::recipe::parse(&std::fs::read(path).unwrap()).unwrap();
        crate::recipe::plan(&r, &Default::default()).unwrap()
    }

    /// Without the effects engine (or with the ffmpeg engine asked for) a
    /// recipe's effects are not placed: the cut list stays as planned, no
    /// model is loaded, and each use's note says why.
    #[test]
    fn without_the_effects_engine_a_recipe_places_no_effects() {
        let cache = tempfile::tempdir().unwrap();
        let paths = config(cache.path()).paths;
        let models = paths.models_cache.clone();
        let sections = postcard();
        // Opening, calm, a drop of short shots, closing, joined by
        // crossfades: a shape-split would fit the drop.
        let mut p = photos(9);
        for (i, s) in p.slots.iter_mut().enumerate() {
            s.duration = if (3..7).contains(&i) { 0.8 } else { 2.0 };
            s.transition_in = Transition::Crossfade { secs: 0.3 };
        }
        p.width = 1080;
        p.height = 1920;
        let section_of = [0, 0, 1, 2, 2, 2, 2, 1, 3];
        let places = vec![Some("Rishikesh".to_string()); 9];
        let planned = serde_json::to_value(&p.slots).unwrap();
        let (fit, size, look) = framing(&p);
        for (engine, why) in [
            (reel::Engine::Auto, "`eidetic engine install`"),
            (reel::Engine::Hyperframes, "`eidetic engine install`"),
            (
                reel::Engine::Ffmpeg,
                "the ffmpeg engine was asked for, which draws no effects",
            ),
        ] {
            let off = effects_off(engine, cache.path());
            let off = off.unwrap_or_else(|| panic!("{engine:?}: effects are off"));
            assert!(off.contains(why), "{engine:?}: {off}");
            let mut matte: Matte = None;
            let notes = place_recipe_effects(
                &mut p,
                &section_of,
                &sections,
                &places,
                Some(&off),
                matte_check(&mut matte, &paths, fit, size, look),
            )
            .unwrap();
            assert_eq!(
                notes,
                [
                    format!("opening: text-behind-subject or subject-pop (blur) not placed: {off}"),
                    format!("calm: punch-in not placed: {off}"),
                    format!("drop: shape-split not placed: {off}"),
                    format!("closing: punch-in not placed: {off}"),
                ]
            );
            assert!(p.effects.is_empty());
            assert_eq!(
                serde_json::to_value(&p.slots).unwrap(),
                planned,
                "{engine:?}"
            );
            assert!(matte.is_none(), "no model was loaded");
            assert!(!models.exists(), "nothing was fetched");
        }

        // With effects on, the same plan places the split; the text needs
        // the frame check, and a missing model (or ffmpeg) only skips it;
        // without music the punch-ins have no beats to zoom on.
        assert!(p.grid.is_none());
        let notes = place_recipe_effects(
            &mut p,
            &section_of,
            &sections,
            &places,
            None,
            matte_check(&mut Some(Err("offline".into())), &paths, fit, size, look),
        )
        .unwrap();
        // Both opening alternatives are skipped, each saying why.
        let skipped = &notes[0];
        for alt in ["text-behind-subject", "subject-pop (blur)"] {
            let offline =
                format!("{alt} not placed: the person-matte model could not be loaded: offline");
            let no_ffmpeg = format!("{alt} not placed: ffmpeg was not found");
            assert!(
                skipped.contains(&offline) || skipped.contains(&no_ffmpeg),
                "{alt} in {skipped}"
            );
        }
        let no_music = |role: &str| {
            format!(
                "{role}: punch-in not placed: {}",
                effects::punch_in::NO_GRID
            )
        };
        assert_eq!(notes[1], no_music("calm"));
        assert_eq!(
            notes[2],
            "drop: shape-split placed on slots 4-7 (3.2 s); 3 joint(s) inside it became cuts"
        );
        assert_eq!(notes[3], no_music("closing"));
        assert_eq!(effect_ranges(&p), [(4, 7)]);
        p.validate().unwrap();
    }

    /// With music, the postcard's calm and closing get punch-ins on the
    /// stored grid, and the saved project is one later edits accept.
    #[tokio::test]
    async fn a_recipe_places_punch_ins_the_edit_checks_accept() {
        let cache = tempfile::tempdir().unwrap();
        let paths = config(cache.path()).paths;
        let sections = postcard();
        let mut p = photos(9);
        for (i, s) in p.slots.iter_mut().enumerate() {
            s.duration = if (3..7).contains(&i) { 0.8 } else { 2.0 };
            s.transition_in = Transition::Crossfade { secs: 0.3 };
        }
        p.width = 1080;
        p.height = 1920;
        p.grid = Some(beat_grid((0..=40).map(|i| f64::from(i) * 0.5).collect()));
        let section_of = [0, 0, 1, 2, 2, 2, 2, 1, 3];
        let places = vec![Some("Rishikesh".to_string()); 9];
        let (fit, size, look) = framing(&p);
        let notes = place_recipe_effects(
            &mut p,
            &section_of,
            &sections,
            &places,
            None,
            matte_check(&mut Some(Err("offline".into())), &paths, fit, size, look),
        )
        .unwrap();
        assert_eq!(effect_ranges(&p), [(3, 3), (4, 7), (8, 8), (9, 9)]);
        assert_eq!(
            notes[1],
            "calm: punch-in placed on slots 3-3 (2.0 s, 1 hit) and 8-8 (2.0 s, 2 hits)"
        );
        // Every beat: a closing slot of four beats gets four hits.
        assert_eq!(
            notes[3],
            "closing: punch-in placed on slots 9-9 (2.0 s, 4 hits)"
        );
        let kinds: Vec<EffectKind> = p.effects.iter().map(|u| u.effect.kind()).collect();
        assert_eq!(
            kinds,
            [
                EffectKind::PunchIn,
                EffectKind::ShapeSplit,
                EffectKind::PunchIn,
                EffectKind::PunchIn
            ]
        );

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.json");
        p.save(&path).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(v["version"], 7);
        assert_eq!(v["effects"][3]["params"]["every"], 1);
        let mut back = ReelProject::load(&path).unwrap();
        assert_eq!(back.effects, p.effects);
        back.validate().unwrap();
        // An edit rechecks every effect, beats included, on the final cut.
        apply(&mut back, serde_json::json!([{"op": "pin", "slot": 1}]))
            .await
            .unwrap();
        assert_eq!(back.effects, p.effects);
    }

    /// The framing a project's checks use: its fit, size and look.
    fn framing(p: &ReelProject) -> (reel::Fit, (u32, u32), reel::Look) {
        let fit = reel::Fit::parse(&p.frame, p.height > p.width).unwrap();
        (fit, (p.width, p.height), p.look)
    }

    /// When the postcard's text is refused on every opening shot, its
    /// subject-pop takes the first one that passes, and the saved project
    /// is one later edits accept.
    #[tokio::test]
    async fn a_recipe_falls_back_to_a_subject_pop_the_edit_checks_accept() {
        use crate::recipe::{Cutout, Refusal};
        let sections = postcard();
        let mut p = photos(9);
        for (i, s) in p.slots.iter_mut().enumerate() {
            s.duration = if (3..7).contains(&i) { 0.8 } else { 2.0 };
            s.transition_in = Transition::Crossfade { secs: 0.3 };
        }
        p.width = 1080;
        p.height = 1920;
        p.grid = Some(beat_grid((0..=40).map(|i| f64::from(i) * 0.5).collect()));
        let section_of = [0, 0, 1, 2, 2, 2, 2, 1, 3];
        let places = vec![Some("Rishikesh".to_string()); 9];
        let mut checked = Vec::new();
        let notes = place_recipe_effects(
            &mut p,
            &section_of,
            &sections,
            &places,
            None,
            |slots: &[Slot], i, cutout: Cutout<'_>| {
                assert!(
                    slots[4].transition_in == Transition::Cut,
                    "the split is placed before any frame check"
                );
                match cutout {
                    Cutout::Text(_) | Cutout::Freeze(_) => {
                        checked.push(("text", i));
                        Err(Refusal::Shot("the band above the head is busy".into()))
                    }
                    Cutout::Pop => {
                        checked.push(("pop", i));
                        Ok(())
                    }
                }
            },
        )
        .unwrap();
        assert_eq!(checked, [("text", 0), ("text", 1), ("pop", 0)]);
        assert_eq!(
            notes[0],
            "opening: text-behind-subject not placed: slot 1 (Rishikesh): the band above the \
             head is busy; slot 2 (Rishikesh): the band above the head is busy; subject-pop \
             (blur) placed on slot 1"
        );
        assert_eq!(notes.len(), 4);
        assert_eq!(effect_ranges(&p), [(1, 1), (3, 3), (4, 7), (8, 8), (9, 9)]);
        let Effect::SubjectPop(pop) = &p.effects[0].effect else {
            panic!("{:?}", p.effects[0]);
        };
        assert_eq!(
            (pop.background, pop.amount),
            (effects::Background::Blur, 0.6)
        );

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.json");
        p.save(&path).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(v["version"], 7);
        assert_eq!(v["effects"][0]["effect"], "subject-pop");
        let mut back = ReelProject::load(&path).unwrap();
        assert_eq!(back.effects, p.effects);
        back.validate().unwrap();
        let fit = framing(&back).0;
        reel::require_cover(&back.slots, &back.effects, fit).unwrap();
        let beats = back.grid.as_ref().map(|g| g.beats.as_slice());
        effects::check_beats(&back.effects, beats, &reel::effect_spans(&back.slots)).unwrap();
        // An edit rechecks every effect on the final cut; a pin changes no
        // footage, so the subject-pop's frames need no model.
        apply(&mut back, serde_json::json!([{"op": "pin", "slot": 1}]))
            .await
            .unwrap();
        assert_eq!(back.effects, p.effects);
    }

    /// The shares a text-behind-subject's check matted decide a
    /// subject-pop's check only when they reach a refused frame or cover
    /// every frame.
    #[test]
    fn known_person_shares_decide_a_subject_pop_only_when_they_suffice() {
        let ok = 0.3;
        assert!(!pop_decided(&[], 60));
        assert!(!pop_decided(&[ok; 59], 60), "one frame is still unknown");
        assert!(pop_decided(&[ok; 60], 60));
        assert!(pop_decided(&[ok, ok, 0.001], 60), "no person at frame 2");
        assert!(pop_decided(&[ok, 0.9], 60), "the person fills frame 1");
    }

    /// A subject-pop's check of a slot a text-behind-subject's check
    /// matted mattes only the frames that check did not reach, in order,
    /// while the joint out of the slot is the one they were framed with.
    #[test]
    fn a_subject_pop_check_reuses_the_shares_a_text_check_matted() {
        use crate::recipe::Refusal;
        let mut slots = photos(2).slots;
        slots[0].duration = 2.0; // frames 0-59
        slots[1].transition_in = Transition::Crossfade { secs: 0.3 };
        let joint = joint_out(&slots, 0);
        // The text check stopped at frame 19, which passes a subject-pop.
        let mut shares = Shares::from([(0, (joint, vec![0.3; 20]))]);
        let mut asked = Vec::new();
        pop_check(&mut shares, &slots, 0, |rest| {
            asked = rest.to_vec();
            Ok(vec![0.4; rest.len()])
        })
        .unwrap();
        assert_eq!(asked, (20..60).collect::<Vec<_>>());
        let mut all = vec![0.3; 20];
        all.extend([0.4; 40]);
        assert_eq!(shares[&0], (joint, all));
        pop_check(&mut shares, &slots, 0, |_| panic!("every frame is known")).unwrap();

        // A refusal in the matted rest names its frame's time.
        let mut shares = Shares::from([(0, (joint, vec![0.3; 20]))]);
        let r = pop_check(&mut shares, &slots, 0, |_| Ok(vec![0.001]));
        assert!(
            matches!(&r, Err(Refusal::Shot(why)) if why.contains("no person at 0.67 s")),
            "{r:?}"
        );

        // A refused known frame decides without matting.
        let mut shares = Shares::from([(0, (joint, vec![0.3, 0.001]))]);
        let r = pop_check(&mut shares, &slots, 0, |_| panic!("frame 1 decides"));
        assert!(
            matches!(&r, Err(Refusal::Shot(why)) if why.contains("no person at 0.03 s")),
            "{r:?}"
        );

        // A changed joint frames the slot's last frames anew: every frame
        // is matted again.
        let mut shares = Shares::from([(0, (joint, vec![0.001; 60]))]);
        slots[1].transition_in = Transition::Cut;
        let mut asked = Vec::new();
        pop_check(&mut shares, &slots, 0, |rest| {
            asked = rest.to_vec();
            Ok(vec![0.3; rest.len()])
        })
        .unwrap();
        assert_eq!(asked, (0..60).collect::<Vec<_>>());
        assert_eq!(shares[&0], (0.0, vec![0.3; 60]));
    }

    #[tokio::test]
    async fn effects_are_added_reparamed_and_removed_by_number() {
        let mut p = four();
        apply(
            &mut p,
            serde_json::json!([{"op": "add_effect", "effect": "title", "first": 2, "last": 3,
                                "params": {"text": "Kashmir"}, "seed": 4}]),
        )
        .await
        .unwrap();
        assert_eq!(effect_ranges(&p), [(2, 3)]);
        assert_eq!(p.effects[0].seed, 4);
        // Added ranges are original numbers, carried through a drop.
        apply(
            &mut p,
            serde_json::json!([
                {"op": "add_effect", "effect": "title", "first": 4, "last": 4,
                 "params": {"text": "End"}},
                {"op": "drop", "slot": 1},
            ]),
        )
        .await
        .unwrap();
        assert_eq!(effect_ranges(&p), [(1, 2), (3, 3)]);
        apply(
            &mut p,
            serde_json::json!([{"op": "set_effect_params", "effect": 2,
                                "params": {"text": "Fin", "position": "top"}}]),
        )
        .await
        .unwrap();
        let Effect::Title(t) = &p.effects[1].effect else {
            panic!("not a title")
        };
        assert_eq!(
            (t.text.as_str(), t.position),
            ("Fin", effects::Position::Top)
        );
        apply(
            &mut p,
            serde_json::json!([{"op": "remove_effect", "effect": 1}]),
        )
        .await
        .unwrap();
        assert_eq!(effect_ranges(&p), [(3, 3)]);

        for (ops, want) in [
            (
                serde_json::json!([{"op": "remove_effect", "effect": 2}]),
                "no effect 2; the project has 1",
            ),
            (
                serde_json::json!([{"op": "set_effect_params", "effect": 0, "params": {"text": "x"}}]),
                "no effect 0",
            ),
            (
                serde_json::json!([{"op": "remove_effect", "effect": 1},
                                   {"op": "remove_effect", "effect": 1}]),
                "removed twice",
            ),
            (
                serde_json::json!([{"op": "remove_effect", "effect": 1},
                                   {"op": "set_effect_params", "effect": 1, "params": {"text": "x"}}]),
                "both removed and given new params",
            ),
            (
                serde_json::json!([{"op": "set_effect_params", "effect": 1, "params": {"txt": "x"}}]),
                "set_effect_params 1: title: params: unknown field `txt`",
            ),
            (
                serde_json::json!([{"op": "add_effect", "effect": "title", "first": 2, "last": 3,
                                    "params": {"text": "x"}}]),
                "both cover slot 3",
            ),
            (
                serde_json::json!([{"op": "add_effect", "effect": "title", "first": 1, "last": 9,
                                    "params": {"text": "x"}}]),
                "past the cut list's 3 slot(s)",
            ),
            (
                serde_json::json!([{"op": "add_effect", "effect": "title", "first": 1, "last": 1,
                                    "params": "x"}]),
                "params must be a JSON object",
            ),
        ] {
            let before = effect_ranges(&p);
            let err = apply(&mut p, ops.clone()).await.unwrap_err().to_string();
            assert!(err.contains(want), "{ops}: {err}");
            assert_eq!(effect_ranges(&p), before, "{ops}");
        }
    }

    /// A hand-edited note that does not match the slot is refused: an
    /// "auto-turned" claim on an unturned slot would mislead the agent.
    #[test]
    fn validate_refuses_a_sideways_note_that_contradicts_the_slot() {
        let mut p = four();
        p.slots[0].sideways = Some(reel::SidewaysNote {
            turn_cw: 270,
            applied: true,
        });
        assert!(
            p.validate()
                .unwrap_err()
                .to_string()
                .contains("sideways note")
        );
        p.slots[0].rotate = 270;
        p.validate().unwrap();
        p.slots[0].sideways = Some(reel::SidewaysNote {
            turn_cw: 45,
            applied: false,
        });
        assert!(p.validate().is_err());
    }

    /// The look op grades the whole project, once per batch, and a natural
    /// look is left out of the saved file.
    #[tokio::test]
    async fn the_look_op_grades_the_project_once_per_batch() {
        let mut p = four();
        apply(&mut p, serde_json::json!([{"op": "look", "look": "warm"}]))
            .await
            .unwrap();
        assert_eq!(p.look, reel::Look::Warm);
        assert_eq!(serde_json::to_value(&p).unwrap()["look"], "warm");
        let err = apply(
            &mut p,
            serde_json::json!([{"op": "look", "look": "mono"}, {"op": "look", "look": "film"}]),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("at most one look"), "{err}");
        assert_eq!(p.look, reel::Look::Warm, "a refused batch changes nothing");
        apply(
            &mut p,
            serde_json::json!([{"op": "look", "look": "natural"}]),
        )
        .await
        .unwrap();
        assert!(serde_json::to_value(&p).unwrap().get("look").is_none());
        assert!(
            serde_json::from_value::<Vec<EditOp>>(
                serde_json::json!([{"op": "look", "look": "sepia"}])
            )
            .is_err()
        );
    }

    /// Turning a slot by hand settles detection's note, auto or hint.
    #[tokio::test]
    async fn rotating_by_hand_clears_the_sideways_note() {
        let mut p = four();
        p.slots[0].rotate = 270;
        p.slots[0].sideways = Some(reel::SidewaysNote {
            turn_cw: 270,
            applied: true,
        });
        p.slots[1].sideways = Some(reel::SidewaysNote {
            turn_cw: 90,
            applied: false,
        });
        apply(
            &mut p,
            serde_json::json!([
                {"op": "rotate", "slot": 1, "degrees": 0},
                {"op": "rotate", "slot": 2, "degrees": 90},
            ]),
        )
        .await
        .unwrap();
        assert_eq!((p.slots[0].rotate, p.slots[0].sideways), (0, None));
        assert_eq!((p.slots[1].rotate, p.slots[1].sideways), (90, None));
    }

    /// Retiming a video slot moves its midpoint — the moment its motion
    /// and similar_to are read at. Against a real temporary SQLite library
    /// (video V: beach at 2s, forest at 20s; photo P: the beach again), a
    /// retime alone, with no swap in the batch, must re-read both.
    #[tokio::test]
    async fn retime_refreshes_moment_annotations_without_a_swap() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let repo = AssetsRepo::new(eidetic_db::connect(&config).await.unwrap());
        let (model_id, _) = eidetic_ml::active_model().unwrap();
        let insert = |n: u8, mime: &str| {
            let asset = eidetic_db::NewAsset {
                duration_secs: mime.starts_with("video/").then_some(60.0),
                ..new_asset(
                    format!("{n:02x}").repeat(32),
                    dir.path().join(format!("f{n}")),
                    mime,
                )
            };
            insert_new(&repo, asset)
        };
        let video = insert(1, "video/mp4").await;
        let photo = insert(2, "image/jpeg").await;
        let frame = |ts: f64, vector: Vec<f32>, motion: f32| eidetic_db::NewFrame {
            ts_secs: ts,
            vector,
            motion: Some(motion),
            sideways: None,
        };
        repo.store_frame_embeddings(
            video,
            &[
                frame(2.0, vec![1.0, 0.0], 0.1),
                frame(20.0, vec![0.0, 1.0], 0.7),
            ],
            model_id,
        )
        .await
        .unwrap();
        repo.store_embedding(photo, &[0.99, 0.05], model_id)
            .await
            .unwrap();

        let mut p = four();
        p.slots.truncate(2);
        // Slot 1: V from 1s for 2s (midpoint 2s, the beach); the 60 s
        // stored length holds every retime below.
        p.slots[0] = Slot {
            asset: video,
            source: dir.path().join("missing.mp4"),
            kind: SlotKind::Video,
            start: 1.0,
            duration: 2.0,
            ..p.slots[0].clone()
        };
        p.slots[1].asset = photo;
        let ops = |v| serde_json::from_value::<Vec<EditOp>>(v).unwrap();

        // Retime to 38s: midpoint 1 + 19 = 20s, the forest.
        apply_ops(
            &mut p,
            &ops(serde_json::json!([{"op": "retime", "slot": 1, "secs": 38.0}])),
            &config,
            &no_model(),
        )
        .await
        .unwrap();
        assert_eq!(p.slots[0].motion, Some(0.7), "motion of the new midpoint");
        assert_eq!(reel::similar_to(&p.slots, 0), Some(vec![]));
        assert_eq!(
            reel::similar_to(&p.slots, 1),
            Some(vec![]),
            "the photo no longer repeats the video"
        );

        // And back to 2s: the beach again, which the photo repeats.
        apply_ops(
            &mut p,
            &ops(serde_json::json!([{"op": "retime", "slot": 1, "secs": 2.0}])),
            &config,
            &no_model(),
        )
        .await
        .unwrap();
        assert_eq!(p.slots[0].motion, Some(0.1));
        assert_eq!(reel::similar_to(&p.slots, 0), Some(vec![2]));
        assert_eq!(reel::similar_to(&p.slots, 1), Some(vec![1]));
    }

    // -- swap candidate selection (deterministic vectors) --------------------

    fn result(score: f32) -> SearchResult {
        SearchResult {
            id: AssetId::new(),
            hash: eidetic_core::Sha256::from_hex(&"00".repeat(32)).unwrap(),
            storage_path: PathBuf::from("/x"),
            score,
            frame_ts: None,
            duration_secs: None,
            speech: None,
            mime_type: None,
            file_size: 0,
            thumbnails_generated: false,
            date_taken: None,
            camera_make: None,
            camera_model: None,
            latitude: None,
            longitude: None,
        }
    }

    fn photo_ref(id: AssetId) -> reel::MomentRef {
        reel::MomentRef {
            asset: id,
            at: None,
        }
    }

    /// (moment, resolved frame, embedding) for one stored moment.
    type StoredMoment = (reel::MomentRef, Option<f64>, Option<[f32; 2]>);

    fn with_embeddings(pairs: &[StoredMoment]) -> reel::Signals {
        let mut s = reel::Signals::default();
        for (at, frame, e) in pairs {
            s.insert(
                *at,
                reel::Moment {
                    frame: *frame,
                    embedding: e.map(|v| v.to_vec()),
                    motion: None,
                },
            );
        }
        s
    }

    #[test]
    fn swap_skips_new_files_of_a_scene_already_in_the_reel() {
        let on_screen = photo_ref(AssetId::new());
        let hits = vec![result(0.5), result(0.4), result(0.3)];
        let sig = with_embeddings(&[
            (on_screen, None, Some([1.0, 0.0])),
            (photo_ref(hits[0].id), None, Some([0.99, 0.05])), // same scene
            (photo_ref(hits[1].id), None, Some([0.0, 1.0])),
            (photo_ref(hits[2].id), None, None), // unknown: not a repeat
        ]);
        // The slot being swapped out is some other photo.
        let replaced = photo_ref(AssetId::new());
        let used = std::collections::HashSet::from([on_screen.asset, replaced.asset]);
        let others = [on_screen];
        let pick = choose_swap(&hits, &used, &others, replaced, 2.0, &sig, |_| true).unwrap();
        assert_eq!(pick.id, hits[1].id);

        // Sharpness still ranks within the distinct tier.
        let pick = choose_swap(&hits, &used, &others, replaced, 2.0, &sig, |h| {
            h.id != hits[1].id
        })
        .unwrap();
        assert_eq!(pick.id, hits[2].id);

        // Scarcity: only the repeat is left, so it is used rather than
        // failing the swap.
        let pick = choose_swap(&hits[..1], &used, &others, replaced, 2.0, &sig, |_| true).unwrap();
        assert_eq!(pick.id, hits[0].id);
        assert!(choose_swap(&[result(0.0)], &used, &[], replaced, 2.0, &sig, |_| true).is_none());
    }

    /// Swaps and narration take a shot of doubtful orientation last, like
    /// the planners: the edit_reel case where a swap handed back the hinted
    /// sideways selfie the planner had just deferred.
    #[test]
    fn swap_and_voiceover_take_doubtful_orientation_last() {
        let hits = vec![result(0.5), result(0.4)];
        let mut sig = reel::Signals::default();
        sig.set_verdict(
            hits[0].id,
            eidetic_ml::orientation::Verdict {
                turn_cw: 270,
                confident: false,
            },
        );
        let replaced = photo_ref(AssetId::new());
        let used = std::collections::HashSet::from([replaced.asset]);
        let pick = choose_swap(&hits, &used, &[], replaced, 2.0, &sig, |_| true).unwrap();
        assert_eq!(pick.id, hits[1].id);
        assert_eq!(
            choose_voiceover(&hits, None, &[], &sig, 2.0).unwrap().id,
            hits[1].id
        );
        // Only the doubtful one left: it is still used.
        let pick = choose_swap(&hits[..1], &used, &[], replaced, 2.0, &sig, |_| true).unwrap();
        assert_eq!(pick.id, hits[0].id);
    }

    /// A hit from video A at 20s must not overwrite the signals of the
    /// slot showing A at 2s: the beach-again candidate is compared with the
    /// beach slot, not with A's forest moment.
    #[test]
    fn swap_compares_candidates_with_each_slots_own_moment() {
        let a = AssetId::new();
        let mut a_hit = result(0.6);
        a_hit.id = a;
        a_hit.frame_ts = Some(20.0);
        let beach_again = result(0.5);
        let city = result(0.4);
        let hits = vec![a_hit.clone(), beach_again.clone(), city.clone()];
        let a_slot = reel::MomentRef {
            asset: a,
            at: Some(2.0),
        };
        // Hits first, then the slot — the load order swaps use.
        let sig = with_embeddings(&[
            (
                reel::MomentRef::of_hit(&a_hit),
                Some(20.0),
                Some([0.0, 1.0]),
            ),
            (photo_ref(beach_again.id), None, Some([0.99, 0.05])),
            (photo_ref(city.id), None, Some([0.6, -0.8])),
            (a_slot, Some(2.0), Some([1.0, 0.0])),
        ]);
        assert!(sig.repeats(photo_ref(beach_again.id), a_slot));
        let replaced = photo_ref(AssetId::new());
        let used = std::collections::HashSet::from([a, replaced.asset]);
        let pick = choose_swap(&hits, &used, &[a_slot], replaced, 2.0, &sig, |_| true).unwrap();
        assert_eq!(pick.id, city.id);
    }

    /// With no fresh distinct candidate, another scene of a video already in
    /// the reel (A at 20s, a forest) beats a fresh file repeating the beach
    /// A shows at 2s; sharpness still orders that tier; the footage being
    /// swapped out is never handed back as "distinct".
    #[test]
    fn swap_prefers_a_distinct_moment_of_a_used_video_over_a_repeat() {
        let a = AssetId::new();
        let moment = |ts: f64, score: f32| {
            let mut h = result(score);
            h.id = a;
            h.frame_ts = Some(ts);
            h
        };
        let (a20, a30) = (moment(20.0, 0.6), moment(30.0, 0.55));
        let beach_again = result(0.5);
        let a_slot = reel::MomentRef {
            asset: a,
            at: Some(2.0),
        };
        let sig = with_embeddings(&[
            (reel::MomentRef::of_hit(&a20), Some(20.0), Some([0.0, 1.0])),
            (reel::MomentRef::of_hit(&a30), Some(30.0), Some([0.6, -0.8])),
            (photo_ref(beach_again.id), None, Some([0.99, 0.05])),
            (a_slot, Some(2.0), Some([1.0, 0.0])),
        ]);
        let replaced = photo_ref(AssetId::new());
        let used = std::collections::HashSet::from([a, replaced.asset]);
        let hits = vec![beach_again.clone(), a20.clone(), a30.clone()];
        let pick = choose_swap(&hits, &used, &[a_slot], replaced, 2.0, &sig, |_| true).unwrap();
        assert_eq!(
            (pick.id, pick.frame_ts),
            (a, Some(20.0)),
            "the forest, not beach again"
        );

        // Sharp before soft inside the distinct-moment tier, and still
        // ahead of the sharp fresh repeat.
        let pick = choose_swap(&hits, &used, &[a_slot], replaced, 2.0, &sig, |h| {
            h.frame_ts != Some(20.0)
        })
        .unwrap();
        assert_eq!(pick.frame_ts, Some(30.0));

        // Swapping out A@20s itself: that footage is not a new moment, so
        // the fresh repeat wins over handing the same shot back.
        let replaced = reel::MomentRef {
            asset: a,
            at: Some(20.0),
        };
        let pick =
            choose_swap(&hits[..2], &used, &[a_slot], replaced, 2.0, &sig, |_| true).unwrap();
        assert_eq!(pick.id, beach_again.id);
    }

    /// Swapping B in [A, B] when A is the only positive hit yields A twice,
    /// and the refreshed annotation says so instead of reporting nothing.
    #[test]
    fn same_asset_scarcity_is_annotated_not_silent() {
        let mut p = four();
        p.slots.truncate(2);
        let a = p.slots[0].clone();
        let mut hit_a = result(0.5);
        hit_a.id = a.asset;
        let used: std::collections::HashSet<_> = p.slots.iter().map(|s| s.asset).collect();
        let others = [reel::MomentRef::of_slot(&a)];
        let replaced = reel::MomentRef::of_slot(&p.slots[1]);
        let sig = reel::Signals::default();
        let pick = choose_swap(
            std::slice::from_ref(&hit_a),
            &used,
            &others,
            replaced,
            2.0,
            &sig,
            |_| true,
        )
        .expect("a repeat beats giving up");
        assert_eq!(pick.id, a.asset);

        p.slots[1] = Slot {
            transition_in: p.slots[1].transition_in,
            ..a.clone()
        };
        reel::annotate(&mut p.slots, &sig);
        assert_eq!(reel::similar_to(&p.slots, 0), Some(vec![2]));
        assert_eq!(reel::similar_to(&p.slots, 1), Some(vec![1]));
    }

    #[test]
    fn voiceover_prefers_a_distinct_scene_and_repeats_only_when_it_must() {
        let placed_beach = result(0.5);
        let beach_again = result(0.45);
        let forest = result(0.3);
        let sig = with_embeddings(&[
            (photo_ref(placed_beach.id), None, Some([1.0, 0.0])),
            (photo_ref(beach_again.id), None, Some([0.99, 0.05])),
            (photo_ref(forest.id), None, Some([0.0, 1.0])),
        ]);
        let placed = [photo_ref(placed_beach.id)];
        let hits = vec![beach_again.clone(), forest.clone()];
        let pick = choose_voiceover(&hits, Some(placed_beach.id), &placed, &sig, 2.0).unwrap();
        assert_eq!(pick.id, forest.id, "another file of the beach loses");

        // Scarcity: only the repeat matches this span, so it is used.
        let hits = vec![beach_again.clone()];
        let pick = choose_voiceover(&hits, Some(placed_beach.id), &placed, &sig, 2.0).unwrap();
        assert_eq!(pick.id, beach_again.id);
        // Never the previous shot while anything else exists.
        let hits = vec![placed_beach.clone(), beach_again.clone()];
        let pick = choose_voiceover(&hits, Some(placed_beach.id), &placed, &sig, 2.0).unwrap();
        assert_eq!(pick.id, beach_again.id);
    }

    /// Diversity never abandons the narration query: a relevant repeat of
    /// the beach beats a distinct but unrelated shot that scores zero,
    /// negative, or below the weak-tail floor (35% of the span's best).
    #[test]
    fn voiceover_keeps_a_relevant_repeat_over_unrelated_alternatives() {
        let placed_beach = result(0.5);
        let placed = [photo_ref(placed_beach.id)];
        for unrelated_score in [0.0, -0.1, 0.1] {
            let beach_again = result(0.45);
            let unrelated = result(unrelated_score);
            let sig = with_embeddings(&[
                (photo_ref(placed_beach.id), None, Some([1.0, 0.0])),
                (photo_ref(beach_again.id), None, Some([0.99, 0.05])),
                (photo_ref(unrelated.id), None, Some([0.0, 1.0])),
            ]);
            let hits = vec![beach_again.clone(), unrelated.clone()];
            let pick = choose_voiceover(&hits, Some(placed_beach.id), &placed, &sig, 2.0).unwrap();
            assert_eq!(
                pick.id, beach_again.id,
                "a {unrelated_score} alternative must not beat the relevant repeat"
            );

            // Even the previous shot itself beats an ineligible alternative.
            let hits = vec![placed_beach.clone(), unrelated.clone()];
            let pick = choose_voiceover(&hits, Some(placed_beach.id), &placed, &sig, 2.0).unwrap();
            assert_eq!(pick.id, placed_beach.id, "{unrelated_score}");
        }

        // A distinct shot inside the floor still wins over the repeat.
        let beach_again = result(0.45);
        let forest = result(0.2);
        let sig = with_embeddings(&[
            (photo_ref(placed_beach.id), None, Some([1.0, 0.0])),
            (photo_ref(beach_again.id), None, Some([0.99, 0.05])),
            (photo_ref(forest.id), None, Some([0.0, 1.0])),
        ]);
        let hits = vec![beach_again, forest.clone()];
        let pick = choose_voiceover(&hits, Some(placed_beach.id), &placed, &sig, 2.0).unwrap();
        assert_eq!(pick.id, forest.id);
    }

    /// Every voiceover tier takes only a hit long enough for the span, the
    /// best-hit fallback included: a 0.15 s clip loses to a photo for a 2 s
    /// span, below the weak-tail floor too, and alone it leaves the span
    /// empty; for a span it fills, it is chosen.
    #[test]
    fn voiceover_takes_only_a_hit_long_enough_for_its_span() {
        let short = SearchResult {
            frame_ts: Some(0.05),
            duration_secs: Some(0.15),
            ..result(0.5)
        };
        let weak_photo = result(0.1);
        let sig = reel::Signals::default();
        let hits = vec![short.clone(), weak_photo.clone()];
        let pick = choose_voiceover(&hits, None, &[], &sig, 2.0).unwrap();
        assert_eq!(pick.id, weak_photo.id, "the fallback skips the short clip");
        assert!(choose_voiceover(&hits[..1], None, &[], &sig, 2.0).is_none());
        let pick = choose_voiceover(&hits, None, &[], &sig, 0.1).unwrap();
        assert_eq!(pick.id, short.id);
    }

    #[test]
    fn rejects_non_project_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("junk.json");
        std::fs::write(&path, b"{\"hello\": 1}").unwrap();
        let err = ReelProject::load(&path).unwrap_err().to_string();
        assert!(err.contains("not a reel project"), "{err}");
    }

    #[test]
    fn validate_accepts_planned_and_legacy_projects() {
        project("ok", Path::new("/tmp/x.mp4")).validate().unwrap();
        // The v0.8 shape: no optional field present at all.
        let legacy: ReelProject = serde_json::from_value(serde_json::json!({
            "version": 1,
            "created": "2026-01-01T00:00:00Z",
            "modified": "2026-01-01T00:00:00Z",
            "prompt": "old",
            "width": 1920,
            "height": 1080,
            "frame": "auto",
            "output": "/tmp/old.mp4",
            "slots": [{
                "asset": AssetId::new().to_string(),
                "source": "/lib/a.jpg",
                "kind": "photo",
                "duration": 2.0,
            }],
        }))
        .unwrap();
        legacy.validate().unwrap();
    }

    #[test]
    fn validate_names_every_out_of_range_number() {
        let base = || project("x", Path::new("/tmp/x.mp4"));
        type Breaker = Box<dyn Fn(&mut ReelProject)>;
        let cases: Vec<(&str, Breaker)> = vec![
            ("has no slots", Box::new(|p| p.slots.clear())),
            (
                "2001 slots; at most 2000",
                Box::new(|p| p.slots = (0..2001).map(|_| slot()).collect()),
            ),
            ("0x1920 is outside", Box::new(|p| p.width = 0)),
            ("1080x9000 is outside", Box::new(|p| p.height = 9000)),
            (
                "2x2 is outside",
                Box::new(|p| {
                    p.width = 2;
                    p.height = 2;
                }),
            ),
            ("invalid frame style", Box::new(|p| p.frame = "zoom".into())),
            (
                "slot 1 has an unusable duration (0)",
                Box::new(|p| p.slots[0].duration = 0.0),
            ),
            (
                "slot 1 has an unusable duration (-1)",
                Box::new(|p| p.slots[0].duration = -1.0),
            ),
            (
                "slot 1 has an unusable duration (NaN)",
                Box::new(|p| p.slots[0].duration = f64::NAN),
            ),
            // Finite and positive, so only the total refuses it.
            ("the reel runs", Box::new(|p| p.slots[0].duration = 1e308)),
            (
                "the reel runs inf",
                Box::new(|p| {
                    p.slots[0].duration = 1e308;
                    p.slots.push(Slot {
                        duration: 1e308,
                        ..slot()
                    });
                }),
            ),
            (
                "the reel runs 3601s",
                Box::new(|p| p.slots[0].duration = 3601.0),
            ),
            (
                "slot 1 has an unusable start (-1)",
                Box::new(|p| p.slots[0].start = -1.0),
            ),
            (
                "slot 1's transition lasts 99s",
                Box::new(|p| p.slots[0].transition_in = Transition::Whip { secs: 99.0 }),
            ),
            (
                "slot 1's transition lasts NaNs",
                Box::new(|p| p.slots[0].transition_in = Transition::Crossfade { secs: f64::NAN }),
            ),
        ];
        for (want, break_it) in cases {
            let mut p = base();
            break_it(&mut p);
            let err = format!("{:#}", p.validate().unwrap_err());
            assert!(err.contains(want), "want {want:?}: {err}");
        }
    }

    #[test]
    fn validate_accepts_the_longest_joint_an_edit_can_set() {
        let mut p = project("x", Path::new("/tmp/x.mp4"));
        let longest = format!("crossfade:{}", reel::MAX_TRANSITION_SECS);
        p.slots[0].transition_in = Transition::parse(&longest).unwrap();
        p.validate().unwrap();
        p.slots[0].transition_in = Transition::Crossfade {
            secs: reel::MAX_TRANSITION_SECS + 0.01,
        };
        let err = format!("{:#}", p.validate().unwrap_err());
        assert!(err.contains("slot 1's transition lasts"), "{err}");
    }

    #[tokio::test]
    async fn load_untrusted_refuses_what_it_cannot_read_boundedly() {
        let dir = tempfile::tempdir().unwrap();
        let err_of = |r: Result<ReelProject>| format!("{:#}", r.unwrap_err());

        let err = err_of(ReelProject::load_untrusted(dir.path()).await);
        assert!(err.contains("not a regular file"), "{err}");

        let huge = dir.path().join("huge.eidetic.json");
        std::fs::write(&huge, vec![b' '; 9 << 20]).unwrap();
        let err = err_of(ReelProject::load_untrusted(&huge).await);
        assert!(err.contains("larger than"), "{err}");

        let junk = dir.path().join("junk.eidetic.json");
        std::fs::write(&junk, b"{\"hello\": 1}").unwrap();
        let err = err_of(ReelProject::load_untrusted(&junk).await);
        assert!(err.contains("not a reel project file"), "{err}");

        let good = dir.path().join("good.eidetic.json");
        project("keep me", Path::new("/tmp/x.mp4"))
            .save(&good)
            .unwrap();
        let p = ReelProject::load_untrusted(&good).await.unwrap();
        assert_eq!(p.prompt, "keep me");

        let mut bad = project("bad", Path::new("/tmp/x.mp4"));
        bad.width = 0;
        bad.save(&good).unwrap();
        let err = err_of(ReelProject::load_untrusted(&good).await);
        assert!(
            err.contains("is out of range: project frame 0x1920"),
            "{err}"
        );
        assert!(err.ends_with(REPAIR_HINT), "{err}");

        // render replaces the output, so only an .mp4 one is accepted.
        project("not a video", Path::new("/tmp/notes.txt"))
            .save(&good)
            .unwrap();
        let err = err_of(ReelProject::load_untrusted(&good).await);
        assert!(
            err.contains("cannot be rendered through MCP: output must be an .mp4 path"),
            "{err}"
        );
    }

    // -- output ownership ----------------------------------------------------

    #[tokio::test]
    async fn new_projects_carry_an_id_and_only_the_cli_fills_a_missing_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reel.eidetic.json");
        let p = project("x", &dir.path().join("reel.mp4"));
        let id = p.id.expect("a planned project has an id");
        p.save(&path).unwrap();
        assert_eq!(ReelProject::load(&path).unwrap().id, Some(id));
        assert_eq!(
            ReelProject::load_untrusted(&path).await.unwrap().id,
            Some(id)
        );
        assert_eq!(p.require_id(&path, "render").unwrap(), id);

        ReelProject {
            id: None,
            ..project("legacy", &dir.path().join("reel.mp4"))
        }
        .save(&path)
        .unwrap();
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(
            raw.get("id").is_none(),
            "an absent id is not written as null"
        );
        assert!(ReelProject::load(&path).unwrap().id.is_some());
        let legacy = ReelProject::load_untrusted(&path).await.unwrap();
        assert_eq!(legacy.id, None);
        let err = format!("{:#}", legacy.require_id(&path, "render").unwrap_err());
        assert!(err.contains("nothing was written"), "{err}");
        assert!(err.contains("edit_reel"), "{err}");
        assert!(err.contains(r#""ops":[]"#), "{err}");
        assert!(err.contains("call render again"), "{err}");
    }

    /// A real (symlink-free) scratch root: a temp dir under a symlinked
    /// `/tmp` would be refused as a link, as it should.
    pub(crate) fn real_tempdir() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        (dir, root)
    }

    fn refusal(dest: &Path, lib: &Path, claim: Claim<'_>) -> String {
        format!("{:#}", check_destination(dest, lib, claim).unwrap_err())
    }

    const NEW: Claim<'static> = Claim::New {
        remedy: "pick another",
    };

    #[test]
    fn free_paths_outside_the_library_are_writable() {
        let (_guard, root) = real_tempdir();
        let lib = root.join("library");
        // A library that does not exist yet contains nothing.
        check_destination(&root.join("reel.mp4"), &lib, NEW).unwrap();
        std::fs::create_dir(&lib).unwrap();
        check_destination(&root.join("reel.mp4"), &lib, NEW).unwrap();
        // A sibling whose name merely starts like the library is outside it.
        std::fs::create_dir(root.join("library2")).unwrap();
        check_destination(&root.join("library2").join("reel.mp4"), &lib, NEW).unwrap();
    }

    #[test]
    fn dotdot_missing_parents_and_non_files_are_refused() {
        let (_guard, root) = real_tempdir();
        let lib = root.join("library");
        std::fs::create_dir(root.join("a")).unwrap();
        let err = refusal(&root.join("a").join("..").join("reel.mp4"), &lib, NEW);
        assert!(err.contains("contains `..`"), "{err}");
        let err = refusal(&root.join("missing").join("reel.mp4"), &lib, NEW);
        assert!(err.contains("does not exist"), "{err}");

        let id = ProjectId::generate();
        let render = Claim::Render {
            id,
            project: Path::new("/p.eidetic.json"),
            preview: false,
        };
        let err = refusal(&root.join("a"), &lib, render);
        assert!(err.contains("is not a regular file"), "{err}");
        #[cfg(unix)]
        {
            let fifo = root.join("fifo.mp4");
            if std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .is_ok_and(|s| s.success())
            {
                let err = refusal(&fifo, &lib, render);
                assert!(err.contains("is not a regular file"), "{err}");
            }
        }

        std::fs::write(root.join("taken.mp4"), b"x").unwrap();
        let err = refusal(&root.join("taken.mp4"), &lib, NEW);
        assert!(err.ends_with("already exists; pick another"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_at_or_above_the_destination_are_refused() {
        use std::os::unix::fs::symlink;
        let (_guard, root) = real_tempdir();
        let lib = root.join("library");
        let real = root.join("real");
        std::fs::create_dir(&real).unwrap();
        symlink(&real, root.join("via")).unwrap();
        symlink(root.join("gone"), root.join("dangling.mp4")).unwrap();
        let err = refusal(&root.join("via").join("reel.mp4"), &lib, NEW);
        assert!(
            err.contains(&format!(
                "{} is a symbolic link",
                root.join("via").display()
            )),
            "{err}"
        );
        assert!(
            err.contains(&format!("resolves to {}", real.display())),
            "{err}"
        );
        let err = refusal(&root.join("dangling.mp4"), &lib, NEW);
        assert!(err.contains("is a symbolic link"), "{err}");
        assert!(!root.join("gone").exists());
    }

    #[test]
    fn nothing_new_goes_into_the_library_even_through_a_link_to_it() {
        let (_guard, root) = real_tempdir();
        let lib = root.join("library");
        std::fs::create_dir_all(lib.join("ab")).unwrap();
        for dest in [lib.join("reel.mp4"), lib.join("ab").join("reel.otio")] {
            let err = refusal(&dest, &lib, NEW);
            assert!(err.contains("inside the library directory"), "{err}");
        }
        #[cfg(unix)]
        {
            let link = root.join("library-link");
            std::os::unix::fs::symlink(&lib, &link).unwrap();
            let err = refusal(&lib.join("reel.mp4"), &link, NEW);
            assert!(err.contains("inside the library directory"), "{err}");
        }
    }

    #[test]
    fn an_existing_otio_is_replaceable_only_with_this_projects_id() {
        let (_guard, root) = real_tempdir();
        let lib = root.join("library");
        let path = root.join("reel.otio");
        let p = project("x", &root.join("reel.mp4"));
        let id = p.id.unwrap();
        let claim = Claim::Otio { id, project: &root };
        std::fs::write(&path, crate::otio::timeline(&p).unwrap()).unwrap();
        check_destination(&path, &lib, claim).unwrap();

        let other = project("y", &root.join("reel.mp4"));
        std::fs::write(&path, crate::otio::timeline(&other).unwrap()).unwrap();
        let err = refusal(&path, &lib, claim);
        assert!(
            err.contains("was not written by Eidetic for this project"),
            "{err}"
        );
        assert!(err.contains("--export otio"), "{err}");
        std::fs::write(&path, b"not json").unwrap();
        refusal(&path, &lib, claim);
    }

    #[test]
    fn a_project_file_is_saved_back_only_while_it_is_the_one_loaded() {
        let (_guard, root) = real_tempdir();
        let lib = root.join("library");
        let path = root.join("reel.eidetic.json");
        let save = |p: &ReelProject| p.save(&path).unwrap();
        let load = || serde_json::to_value(ReelProject::load_bounded(&path).unwrap()).unwrap();
        let output = root.join("reel.mp4");

        let mut p = project("x", &output);
        let mut legacy = project("old", &output);
        legacy.id = None;
        let mut other_legacy = project("someone else's", &output);
        other_legacy.id = None;
        for (loaded, replacement) in [(&p, &project("y", &output)), (&legacy, &other_legacy)] {
            save(loaded);
            let as_loaded = load();
            let claim = Claim::ProjectFile { loaded: &as_loaded };
            check_destination(&path, &lib, claim).unwrap();
            save(replacement);
            let err = refusal(&path, &lib, claim);
            assert!(
                err.contains("no longer the project this call loaded"),
                "{err}"
            );
        }

        // The same project, saved meanwhile by someone else.
        save(&p);
        let as_loaded = load();
        p.prompt = "edited elsewhere".into();
        save(&p);
        let err = refusal(&path, &lib, Claim::ProjectFile { loaded: &as_loaded });
        assert!(err.contains("no longer the project"), "{err}");
    }

    // -- scope -----------------------------------------------------------------

    fn day(s: &str) -> chrono::NaiveDate {
        chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    /// March 2025 in Goa.
    fn goa_march() -> Scope {
        Scope {
            after: Some(day("2025-03-01")),
            before: Some(day("2025-04-01")),
            place: Some("Goa".into()),
        }
    }

    #[test]
    fn scope_parses_dates_and_names_the_flag_it_refuses() {
        assert_eq!(
            Scope::parse(
                Some("2025-03-01"),
                Some("2025-04-01"),
                Some(" Goa ".into()),
                "--"
            )
            .unwrap(),
            goa_march(),
            "the place is stored trimmed"
        );
        assert_eq!(
            Scope::parse(None, None, None, "--").unwrap(),
            Scope::default()
        );
        assert!(Scope::default().is_empty());
        for (prefix, after, before, place, want) in [
            (
                "--",
                Some("2025-13-01"),
                None,
                None,
                "invalid --after \"2025-13-01\", expected YYYY-MM-DD",
            ),
            (
                "--",
                None,
                Some("March"),
                None,
                "invalid --before \"March\", expected YYYY-MM-DD",
            ),
            (
                "",
                Some("2025-13-01"),
                None,
                None,
                "invalid after \"2025-13-01\", expected YYYY-MM-DD",
            ),
            (
                "--",
                Some("2025-03-01"),
                Some("2025-01-01"),
                None,
                "--before 2025-01-01 must be later than --after 2025-03-01; the date window is empty",
            ),
            (
                "",
                Some("2025-03-01"),
                Some("2025-03-01"),
                None,
                "before 2025-03-01 must be later than after 2025-03-01",
            ),
            (
                "--",
                None,
                None,
                Some("  "),
                "--place is empty; give part of a place, state or country name",
            ),
        ] {
            let err = Scope::parse(after, before, place.map(String::from), prefix).unwrap_err();
            assert!(format!("{err:#}").contains(want), "{err:#}");
        }
    }

    #[test]
    fn scope_reads_as_one_phrase_and_filters_with_the_searchs_own() {
        assert_eq!(
            goa_march().to_string(),
            "taken on or after 2025-03-01 and before 2025-04-01, place matching \"Goa\""
        );
        let after = Scope {
            after: Some(day("2025-03-01")),
            ..Scope::default()
        };
        assert_eq!(after.to_string(), "taken on or after 2025-03-01");
        let place = Scope {
            place: Some("Goa".into()),
            ..Scope::default()
        };
        assert_eq!(place.within(), " within the scope (place matching \"Goa\")");
        assert_eq!(Scope::default().within(), "");

        let f = goa_march().filters(Some("Maa".into()), Some("image".into()));
        assert_eq!(f.person.as_deref(), Some("Maa"));
        assert_eq!(f.kind.as_deref(), Some("image"));
        assert_eq!(f.place.as_deref(), Some("Goa"));
        assert_eq!(f.after.unwrap().to_rfc3339(), "2025-03-01T00:00:00+00:00");
        assert_eq!(f.before.unwrap().to_rfc3339(), "2025-04-01T00:00:00+00:00");
        assert!(Scope::default().filters(None, None).is_empty());
    }

    #[test]
    fn a_scope_round_trips_and_an_old_project_stays_unscoped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reel.eidetic.json");
        let mut p = four();
        p.scope = goa_march();
        p.save(&path).unwrap();
        let json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            json["scope"],
            serde_json::json!({"after": "2025-03-01", "before": "2025-04-01", "place": "Goa"})
        );
        // A scope renders nothing, so older builds may keep reading it.
        assert_eq!(json["version"], 1, "{json}");
        assert_eq!(ReelProject::load(&path).unwrap().scope, goa_march());

        // A project saved before scopes existed: no key at all.
        let mut old = json.clone();
        old.as_object_mut().unwrap().remove("scope");
        std::fs::write(&path, serde_json::to_vec(&old).unwrap()).unwrap();
        let loaded = ReelProject::load(&path).unwrap();
        assert_eq!(loaded.scope, Scope::default());
        loaded.save(&path).unwrap();
        let json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(
            json.get("scope").is_none(),
            "re-saving invents no scope: {json}"
        );
    }

    /// An embedder that gives every text the same vector, under the active
    /// model's id (the one the library below is stored under).
    fn fixed_embedder(vector: [f32; 2]) -> TextEmbedder {
        let (model_id, _) = eidetic_ml::active_model().unwrap();
        std::sync::Arc::new(move |texts: Vec<String>| {
            Ok((model_id, texts.iter().map(|_| vector.to_vec()).collect()))
        })
    }

    /// One synthetic asset: what search and planning read of it. No file
    /// exists, so the sharpness gate (off in these plans) and geometry
    /// probes see nothing.
    struct Fixture<'a> {
        name: &'a str,
        /// A video's stored length; None for a photo.
        video: Option<f64>,
        taken: &'a str,
        place: &'a str,
        vector: [f32; 2],
    }

    /// Insert the fixtures, each embedded under the active model, into the
    /// database `config` names, and return their ids in order.
    async fn library(config: &Config, items: &[Fixture<'_>]) -> Vec<AssetId> {
        let repo = AssetsRepo::new(eidetic_db::connect(config).await.unwrap());
        let (model_id, _) = eidetic_ml::active_model().unwrap();
        let mut ids = Vec::new();
        for (n, f) in items.iter().enumerate() {
            let taken = day(f.taken).and_hms_opt(12, 0, 0).unwrap().and_utc();
            let mime = if f.video.is_some() {
                "video/mp4"
            } else {
                "image/jpeg"
            };
            let asset = eidetic_db::NewAsset {
                date_taken: Some(taken),
                place: Some(f.place.into()),
                duration_secs: f.video,
                ..new_asset(
                    format!("{n:064x}"),
                    config.paths.library_dir.join(f.name),
                    mime,
                )
            };
            let id = insert_new(&repo, asset).await;
            if let Some(secs) = f.video {
                let frame = eidetic_db::NewFrame {
                    ts_secs: (secs / 2.0).min(5.0),
                    vector: f.vector.to_vec(),
                    motion: None,
                    sideways: None,
                };
                repo.store_frame_embeddings(id, &[frame], model_id)
                    .await
                    .unwrap();
            } else {
                repo.store_embedding(id, &f.vector, model_id).await.unwrap();
            }
            ids.push(id);
        }
        ids
    }

    fn photo_at<'a>(
        name: &'a str,
        taken: &'a str,
        place: &'a str,
        vector: [f32; 2],
    ) -> Fixture<'a> {
        Fixture {
            name,
            video: None,
            taken,
            place,
            vector,
        }
    }

    /// A spec for a silent, ungated, effect-free plan of `secs` seconds.
    fn spec(dir: &Path, scope: Scope, recipe: Option<RecipeUse>, secs: f64) -> ReelSpec {
        ReelSpec {
            prompt: "beach".into(),
            recipe,
            audio_start: None,
            look: None,
            duration: secs,
            output: dir.join("reel.mp4"),
            size: None,
            frame: "auto".into(),
            audio: None,
            min_sharpness: 0.0,
            variations: 1,
            engine: reel::Engine::Ffmpeg,
            scope,
        }
    }

    fn planned_assets(projects: &[(ReelProject, Vec<String>)]) -> Vec<Vec<AssetId>> {
        projects.iter().map(|(p, _)| assets(p)).collect()
    }

    /// The query's best match was taken in 2024; inside March 2025 a shot
    /// from Manali outranks the Goa ones. A plan scoped to Goa in March 2025
    /// uses only the Goa shots, in every variation, and records the scope.
    #[tokio::test]
    async fn a_scoped_prompt_reel_plans_only_inside_the_scope() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let ids = library(
            &config,
            &[
                photo_at("out.jpg", "2024-03-10", "Goa", [1.0, 0.0]),
                photo_at("manali.jpg", "2025-03-10", "Manali", [0.99, 0.141]),
                photo_at("in1.jpg", "2025-03-02", "Goa", [0.9, 0.436]),
                photo_at("in2.jpg", "2025-03-15", "North Goa", [0.8, 0.6]),
                photo_at("in3.jpg", "2025-03-31", "Goa", [0.6, 0.8]),
            ],
        )
        .await;
        let (out, manali, inside) = (ids[0], ids[1], &ids[2..]);
        let embed = fixed_embedder([1.0, 0.0]);

        let unscoped = plan_projects(
            &spec(dir.path(), Scope::default(), None, 9.0),
            &config,
            &embed,
        )
        .await
        .unwrap();
        assert_eq!(
            unscoped[0].0.slots[0].asset, out,
            "out ranks first unscoped"
        );
        assert!(unscoped[0].0.scope.is_empty());

        for variations in [1, 2] {
            let mut s = spec(dir.path(), goa_march(), None, 9.0);
            s.variations = variations;
            let projects = plan_projects(&s, &config, &embed).await.unwrap();
            assert_eq!(projects.len(), variations as usize);
            for (p, slots) in projects
                .iter()
                .map(|(p, _)| p)
                .zip(planned_assets(&projects))
            {
                assert!(!slots.is_empty());
                assert!(
                    slots.iter().all(|a| inside.contains(a)),
                    "variations {variations}: {slots:?} (out {out}, manali {manali})"
                );
                assert_eq!(p.scope, goa_march());
                // Each planned slot names its original.
                let names = ["in1.jpg", "in2.jpg", "in3.jpg"];
                for s in &p.slots {
                    let k = inside.iter().position(|&a| a == s.asset).unwrap();
                    assert_eq!(s.filename.as_deref(), Some(names[k]));
                }
            }
        }
    }

    /// Each recipe section searches within the scope and with its own
    /// filters: the calm section takes photos, the closing one shots of
    /// Maa. An in-scope video without Maa and an out-of-scope photo of Maa
    /// both top every query, and neither is ever picked.
    #[tokio::test]
    async fn a_scoped_recipe_plans_each_section_inside_the_scope_with_its_filters() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let ids = library(
            &config,
            &[
                Fixture {
                    name: "clip.mp4",
                    video: Some(20.0),
                    taken: "2025-03-05",
                    place: "Goa",
                    vector: [1.0, 0.0],
                },
                photo_at("maa-2024.jpg", "2024-12-25", "Goa", [1.0, 0.0]),
                // Below the calm section's score floor, so only the closing
                // section takes it.
                photo_at("maa.jpg", "2025-03-20", "Goa", [0.3, 0.954]),
                photo_at("in1.jpg", "2025-03-02", "Goa", [0.9, 0.436]),
                photo_at("in2.jpg", "2025-03-15", "Goa", [0.8, 0.6]),
                photo_at("in3.jpg", "2025-03-28", "Goa", [0.6, 0.8]),
            ],
        )
        .await;
        let (clip, maa_2024, maa) = (ids[0], ids[1], ids[2]);
        let faces = eidetic_db::FacesRepo::new(eidetic_db::connect(&config).await.unwrap());
        let person = faces.create_person().await.unwrap();
        faces.name_person(person, "Maa").await.unwrap();
        for asset_id in [maa_2024, maa] {
            let face = eidetic_db::NewFace {
                asset_id,
                bbox: (10.0, 10.0, 50.0, 50.0),
                landmarks: [(20.0, 20.0); 5],
                score: 0.9,
                embedding: vec![0.0; 512],
                ts_secs: None,
            };
            let found = faces
                .record_detection(asset_id, &[face], "test-detector", "test-embedder")
                .await
                .unwrap();
            faces.assign_face(found[0], person, true).await.unwrap();
        }
        let recipe = crate::recipe::parse(
            serde_json::json!({
                "recipe": 1,
                "name": "Goa",
                "sections": [
                    {"role": "calm", "queries": ["the beach"], "kind": "photo"},
                    {"role": "closing", "queries": ["Maa smiling"], "person": "Maa"},
                ],
            })
            .to_string()
            .as_bytes(),
        )
        .unwrap();
        let use_ = RecipeUse {
            recipe,
            params: Default::default(),
        };
        let embed = fixed_embedder([1.0, 0.0]);
        let plan = |scope| {
            let s = spec(dir.path(), scope, Some(use_.clone()), 12.0);
            let (config, embed) = (&config, &embed);
            async move { plan_projects(&s, config, embed).await.unwrap() }
        };

        let unscoped = planned_assets(&plan(Scope::default()).await).concat();
        assert!(unscoped.contains(&maa_2024), "unscoped, 2024's Maa wins");

        let projects = plan(goa_march()).await;
        let slots = planned_assets(&projects).concat();
        assert!(slots.len() >= 2, "{slots:?}");
        assert!(
            slots.iter().all(|a| ids[2..].contains(a)),
            "{slots:?} (clip {clip}, maa 2024 {maa_2024})"
        );
        assert_eq!(slots.last(), Some(&maa), "the closing section's Maa");
        assert_eq!(projects[0].0.scope, goa_march());
    }

    /// The query's best match is a 0.15 s clip, shorter than any slot a
    /// plan makes; a 20 s clip and three photos follow it. Returns the
    /// short clip's id.
    async fn short_clip_library(config: &Config) -> AssetId {
        let ids = library(
            config,
            &[
                Fixture {
                    video: Some(0.15),
                    ..clip_named("blink.mp4", [1.0, 0.0])
                },
                clip_named("long.mp4", [0.95, 0.312]),
                photo_at("in1.jpg", "2025-03-02", "Goa", [0.9, 0.436]),
                photo_at("in2.jpg", "2025-03-15", "Goa", [0.8, 0.6]),
                photo_at("in3.jpg", "2025-03-28", "Goa", [0.6, 0.8]),
            ],
        )
        .await;
        ids[0]
    }

    /// Every planned project leaves `short` out, keeps every slot at or
    /// above the floor, and says one clip was too short.
    fn assert_short_clip_left_out(projects: &[(ReelProject, Vec<String>)], short: AssetId) {
        assert!(!projects.is_empty());
        for (p, notes) in projects {
            let slots = &p.slots;
            assert!(!slots.is_empty());
            assert!(slots.iter().all(|s| s.asset != short), "{slots:?}");
            assert!(
                slots.iter().all(|s| s.duration >= reel::MIN_SLOT_SECS),
                "{slots:?}"
            );
            assert!(
                notes
                    .iter()
                    .any(|n| n.contains("1 clip(s) shorter than their slot")),
                "{notes:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_prompt_plan_leaves_out_a_clip_shorter_than_its_slot() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let short = short_clip_library(&config).await;
        let embed = fixed_embedder([1.0, 0.0]);
        // Long enough that every variation reaches the short clip.
        for variations in [1, 2] {
            let mut s = spec(dir.path(), Scope::default(), None, 30.0);
            s.variations = variations;
            let projects = plan_projects(&s, &config, &embed).await.unwrap();
            assert_short_clip_left_out(&projects, short);
        }
    }

    #[tokio::test]
    async fn a_recipe_plan_leaves_out_a_clip_shorter_than_its_slot() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let short = short_clip_library(&config).await;
        let recipe = crate::recipe::parse(
            serde_json::json!({
                "recipe": 1,
                "name": "Beach",
                "sections": [{"role": "calm", "queries": ["the beach"]}],
            })
            .to_string()
            .as_bytes(),
        )
        .unwrap();
        let use_ = RecipeUse {
            recipe,
            params: Default::default(),
        };
        let s = spec(dir.path(), Scope::default(), Some(use_), 9.0);
        let projects = plan_projects(&s, &config, &fixed_embedder([1.0, 0.0]))
            .await
            .unwrap();
        assert_short_clip_left_out(&projects, short);
    }

    fn clip_named(name: &str, vector: [f32; 2]) -> Fixture<'_> {
        Fixture {
            name,
            video: Some(20.0),
            taken: "2025-03-05",
            place: "Goa",
            vector,
        }
    }

    /// Store what a probe of the clip found, as import and the camera
    /// backfill do.
    async fn probed(config: &Config, id: AssetId, make: Option<&str>, size: (i64, i64)) {
        let repo = AssetsRepo::new(eidetic_db::connect(config).await.unwrap());
        let meta = eidetic_db::VideoMeta {
            camera_make: make.map(Into::into),
            pixel_width: Some(size.0),
            pixel_height: Some(size.1),
            ..Default::default()
        };
        repo.update_video_probe(id, &meta).await.unwrap();
    }

    /// Two WhatsApp forwards (848x480, no make) outrank three iPhone clips
    /// (make Apple, 1080p) for the query. Each camera clip's embedding sits
    /// at least 26° (cosine ≤ 0.90) from every other clip's, so no camera
    /// clip repeats another or a forward; the two forwards, about 4° apart,
    /// repeat each other.
    async fn camera_and_received(config: &Config) -> (Vec<AssetId>, Vec<AssetId>) {
        let ids = library(
            config,
            &[
                clip_named("VID-20240101-WA0001.mp4", [1.0, 0.0]),
                clip_named("VID-20240101-WA0002.mp4", [0.9976, -0.0698]),
                clip_named("IMG_0001.MOV", [0.8480, -0.5299]),
                clip_named("IMG_0002.MOV", [0.8290, 0.5592]),
                clip_named("IMG_0003.MOV", [0.4067, -0.9135]),
            ],
        )
        .await;
        for &id in &ids[..2] {
            probed(config, id, None, (848, 480)).await;
        }
        for &id in &ids[2..] {
            probed(config, id, Some("Apple"), (1920, 1080)).await;
        }
        (ids[..2].to_vec(), ids[2..].to_vec())
    }

    /// While unused camera clips remain, a prompt reel takes none of the
    /// better-matching received clips; once they run out, a received clip
    /// fills the last slot, and the cut list and the notes say so.
    #[tokio::test]
    async fn a_prompt_reel_uses_received_clips_only_after_every_camera_clip() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let (received, camera) = camera_and_received(&config).await;
        let embed = fixed_embedder([1.0, 0.0]);
        let plan = |secs| {
            let s = spec(dir.path(), Scope::default(), None, secs);
            let (config, embed) = (&config, &embed);
            async move { plan_projects(&s, config, embed).await.unwrap().remove(0) }
        };

        let (short, notes) = plan(12.0).await;
        assert_eq!(assets(&short), camera, "three 4 s camera clips");
        assert!(
            short
                .slots
                .iter()
                .all(|s| s.origin.as_ref().map(|o| o.origin) == Some(reel::Origin::Camera))
        );
        assert!(short.slots[0].describe().contains("[camera: make Apple]"));
        assert!(notes.iter().all(|n| !n.contains("received")), "{notes:?}");

        let (long, notes) = plan(16.0).await;
        let mut want = camera.clone();
        want.push(received[0]);
        assert_eq!(assets(&long), want, "the better forward, last");
        let last = long.slots.last().unwrap();
        assert_eq!(
            last.origin,
            Some(reel::OriginNote {
                origin: reel::Origin::Received,
                evidence: "WhatsApp filename".into()
            })
        );
        assert!(
            last.describe().contains("[received: WhatsApp filename]"),
            "{}",
            last.describe()
        );
        assert!(
            notes
                .iter()
                .any(|n| n.starts_with("1 slot(s) are received footage")),
            "{notes:?}"
        );
    }

    /// A recipe with one section, so every span searches its one query.
    fn one_section_recipe() -> RecipeUse {
        let recipe = crate::recipe::parse(
            serde_json::json!({
                "recipe": 1,
                "name": "One",
                "sections": [{"role": "calm", "queries": ["the beach"]}],
            })
            .to_string()
            .as_bytes(),
        )
        .unwrap();
        RecipeUse {
            recipe,
            params: Default::default(),
        }
    }

    /// A recipe section defers received clips within its pool as a prompt
    /// reel does: three 3 s spans take the three camera clips, and a
    /// fourth takes the better forward, which the notes count.
    #[tokio::test]
    async fn a_recipe_uses_received_clips_only_after_every_camera_clip() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let (received, camera) = camera_and_received(&config).await;
        let embed = fixed_embedder([1.0, 0.0]);
        let plan = |secs| {
            let s = spec(
                dir.path(),
                Scope::default(),
                Some(one_section_recipe()),
                secs,
            );
            let (config, embed) = (&config, &embed);
            async move { plan_projects(&s, config, embed).await.unwrap().remove(0) }
        };
        let set = |ids: Vec<AssetId>| ids.into_iter().collect::<std::collections::HashSet<_>>();
        let counted = |notes: &[String]| {
            notes
                .iter()
                .any(|n| n.starts_with("1 slot(s) are received footage"))
        };

        let (short, notes) = plan(9.0).await;
        assert_eq!(set(assets(&short)), set(camera.clone()), "{notes:?}");
        assert!(!counted(notes.as_slice()), "{notes:?}");

        let (long, notes) = plan(12.0).await;
        let mut want = camera.clone();
        want.push(received[0]);
        assert_eq!(long.slots.len(), 4);
        assert_eq!(set(assets(&long)), set(want), "the better forward");
        assert!(counted(notes.as_slice()), "{notes:?}");
    }

    const PRIVATE_REASON: &str = "a person in a hospital bed";

    /// Store `screen` as the local screen's verdict on `id`, as `eidetic
    /// screen` does.
    async fn screened(config: &Config, id: AssetId, score: u8, flags: &[Flag]) {
        let repo = AssetsRepo::new(eidetic_db::connect(config).await.unwrap());
        let verdict = eidetic_core::screen::Verdict {
            screen: eidetic_core::screen::Screen {
                score,
                flags: flags.to_vec(),
            },
            reason: PRIVATE_REASON.into(),
        };
        repo.screens()
            .store(id, &verdict, "gemma4:12b", "sha256:test")
            .await
            .unwrap();
    }

    use eidetic_core::screen::Flag;

    /// Five photos in query order: a private-flagged one matches best, a
    /// junk-flagged one next, then three unflagged ones. No two of the
    /// last four repeat each other (each pair at least 27° apart). Returns
    /// (private, junk, unflagged).
    async fn screened_library(config: &Config) -> (AssetId, AssetId, Vec<AssetId>) {
        let ids = library(
            config,
            &[
                photo_at("ward.jpg", "2025-03-01", "Goa", [1.0, 0.0]),
                photo_at("receipt.jpg", "2025-03-02", "Goa", [0.9397, 0.3420]),
                photo_at("beach1.jpg", "2025-03-03", "Goa", [0.8910, -0.4540]),
                photo_at("beach2.jpg", "2025-03-04", "Goa", [0.6820, 0.7314]),
                photo_at("beach3.jpg", "2025-03-05", "Goa", [0.5878, -0.8090]),
            ],
        )
        .await;
        screened(config, ids[0], 8, &[Flag::Medical]).await;
        screened(config, ids[1], 6, &[Flag::Receipt]).await;
        screened(config, ids[2], 7, &[]).await;
        (ids[0], ids[1], ids[2..].to_vec())
    }

    /// Plans never place a private-flagged photo and place a junk-flagged
    /// one only once every unflagged photo is in: three 3 s photos take the
    /// three unflagged ones, a fourth the junk one, marked and counted; the
    /// private one never, though it matches best. Prompt and recipe plans
    /// alike.
    #[tokio::test]
    async fn plans_leave_private_shots_out_and_place_junk_last() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let (private, junk, clean) = screened_library(&config).await;
        let embed = fixed_embedder([1.0, 0.0]);
        let set = |ids: Vec<AssetId>| ids.into_iter().collect::<std::collections::HashSet<_>>();
        for recipe in [None, Some(one_section_recipe())] {
            let plan = |secs| {
                let s = spec(dir.path(), Scope::default(), recipe.clone(), secs);
                let (config, embed) = (&config, &embed);
                async move { plan_projects(&s, config, embed).await.unwrap().remove(0) }
            };
            let (short, notes) = plan(9.0).await;
            assert_eq!(set(assets(&short)), set(clean.clone()), "{notes:?}");
            assert!(notes.iter().all(|n| !n.contains("screen")), "{notes:?}");

            let (long, notes) = plan(12.0).await;
            let placed = assets(&long);
            assert_eq!(placed.len(), 4, "{placed:?}");
            assert!(!placed.contains(&private), "{placed:?}");
            assert_eq!(placed.iter().filter(|&&a| a == junk).count(), 1);
            if recipe.is_none() {
                assert_eq!(placed.last(), Some(&junk), "after every unflagged photo");
            }
            let slot = long.slots.iter().find(|s| s.asset == junk).unwrap();
            assert!(
                slot.describe().contains("[junk: receipt]"),
                "{}",
                slot.describe()
            );
            assert!(
                notes
                    .iter()
                    .any(|n| n.starts_with("1 slot(s) hold shots the screen flagged")),
                "{notes:?}"
            );
            // A clean verdict is carried too, unmarked.
            let first = long.slots.iter().find(|s| s.asset == clean[0]).unwrap();
            assert_eq!(first.screen.as_ref().map(|s| s.score), Some(7));
            assert!(!first.describe().contains("screen"), "{}", first.describe());
        }
    }

    /// A mark the owner cleared plans as no mark at all: the junk photo takes
    /// its place by match, unmarked, and the private one is placed and
    /// searchable again. A recheck brings both marks back. Prompt and recipe
    /// plans alike.
    #[tokio::test]
    async fn a_cleared_mark_is_planned_as_unscreened_until_rechecked() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let (private, junk, clean) = screened_library(&config).await;
        let repo = AssetsRepo::new(eidetic_db::connect(&config).await.unwrap());
        let embed = fixed_embedder([1.0, 0.0]);
        let set = |ids: Vec<AssetId>| ids.into_iter().collect::<std::collections::HashSet<_>>();
        let unmarked = |p: &ReelProject, id: AssetId| {
            let slot = p.slots.iter().find(|s| s.asset == id).unwrap();
            assert!(slot.screen.is_none(), "{}", slot.describe());
            assert!(!slot.describe().contains("screen"), "{}", slot.describe());
            for mark in ["[junk", "[private]"] {
                assert!(!slot.describe().contains(mark), "{}", slot.describe());
            }
        };
        for recipe in [None, Some(one_section_recipe())] {
            let plan = |secs| {
                let s = spec(dir.path(), Scope::default(), recipe.clone(), secs);
                let (config, embed) = (&config, &embed);
                async move { plan_projects(&s, config, embed).await.unwrap().remove(0) }
            };
            let (short, _) = plan(9.0).await;
            assert_eq!(set(assets(&short)), set(clean.clone()));

            // The junk photo matches better than two of the clean ones.
            assert!(
                repo.screens()
                    .set_cleared(&[junk], true)
                    .await
                    .unwrap()
                    .is_empty()
            );
            let (short, notes) = plan(9.0).await;
            assert_eq!(
                set(assets(&short)),
                set(vec![junk, clean[0], clean[1]]),
                "{notes:?}"
            );
            unmarked(&short, junk);
            assert!(notes.iter().all(|n| !n.contains("screen")), "{notes:?}");

            // The private photo is searched and placed again.
            assert!(
                repo.screens()
                    .set_cleared(&[private], true)
                    .await
                    .unwrap()
                    .is_empty()
            );
            let gate = OfflineGate::new(&repo).await.unwrap();
            assert!(gate.filters(Default::default()).exclude.is_empty());
            let (short, notes) = plan(9.0).await;
            assert!(assets(&short).contains(&private), "{notes:?}");
            unmarked(&short, private);

            assert!(
                repo.screens()
                    .set_cleared(&[private, junk], false)
                    .await
                    .unwrap()
                    .is_empty()
            );
            let (short, notes) = plan(9.0).await;
            assert_eq!(set(assets(&short)), set(clean.clone()), "{notes:?}");
            let gate = OfflineGate::new(&repo).await.unwrap();
            assert_eq!(
                gate.filters(Default::default()).exclude,
                [private].into_iter().collect()
            );
        }
    }

    /// A query swap never brings a private-flagged photo in; an exact swap
    /// places it as asked, marks its slot and says so in a note that
    /// carries no reason.
    #[tokio::test]
    async fn an_exact_swap_places_a_flagged_shot_and_marks_it() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let (private, _, _) = screened_library(&config).await;
        let embed = fixed_embedder([1.0, 0.0]);
        let mut p = plan_projects(
            &spec(dir.path(), Scope::default(), None, 6.0),
            &config,
            &embed,
        )
        .await
        .unwrap()
        .remove(0)
        .0;
        assert!(!assets(&p).contains(&private));

        // A query swap does not bring the private photo in, though it is the
        // query's best match and in no slot.
        let query: Vec<EditOp> =
            serde_json::from_value(serde_json::json!([{"op": "swap", "slot": 2, "query": "x"}]))
                .unwrap();
        apply_ops(&mut p, &query, &config, &embed).await.unwrap();
        assert!(!assets(&p).contains(&private), "{:?}", assets(&p));

        let ops: Vec<EditOp> = serde_json::from_value(serde_json::json!([
            {"op": "swap", "slot": 1, "asset": private.to_string()}
        ]))
        .unwrap();
        let notes = apply_ops(&mut p, &ops, &config, &embed).await.unwrap();
        assert_eq!(p.slots[0].asset, private);
        let screen = p.slots[0]
            .screen
            .as_ref()
            .expect("the slot carries its screen");
        assert!(screen.is_private());
        assert!(p.slots[0].describe().contains("[private]"));
        let note = notes
            .iter()
            .find(|n| n.contains("by the screen"))
            .unwrap_or_else(|| panic!("{notes:?}"));
        assert_eq!(
            note,
            "swap 1: ward.jpg is flagged private by the screen; placed as asked"
        );
        // The project file keeps score and flags, never the reason.
        let saved = serde_json::to_string(&p).unwrap();
        assert!(!saved.contains(PRIVATE_REASON), "{saved}");
        assert!(note.find(PRIVATE_REASON).is_none());

        // A later query swap of the other slot leaves the exact pick alone.
        apply_ops(&mut p, &query, &config, &embed).await.unwrap();
        assert_ne!(p.slots[1].asset, private);
        assert_eq!(p.slots[0].asset, private, "the exact pick stays");
    }

    /// A slip keeps the slot's footage, so it brings in nothing flagged and
    /// says nothing about the screen.
    #[tokio::test]
    async fn a_slip_of_a_flagged_slot_says_nothing_about_the_screen() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let ids = library(&config, &[clip_named("IMG_0001.MOV", [1.0, 0.0])]).await;
        screened(&config, ids[0], 2, &[Flag::AppScreen]).await;
        let embed = fixed_embedder([1.0, 0.0]);
        let mut p = plan_projects(
            &spec(dir.path(), Scope::default(), None, 4.0),
            &config,
            &embed,
        )
        .await
        .unwrap()
        .remove(0)
        .0;
        assert_eq!(assets(&p), ids, "the only shot, flagged or not");
        assert!(p.slots[0].describe().contains("[junk: app-screen]"));
        let ops: Vec<EditOp> =
            serde_json::from_value(serde_json::json!([{"op": "swap", "slot": 1, "start": 2}]))
                .unwrap();
        let notes = apply_ops(&mut p, &ops, &config, &embed).await.unwrap();
        assert!(notes.iter().all(|n| !n.contains("screen")), "{notes:?}");
        assert!(p.slots[0].screen.is_some(), "the mark stays");
    }

    /// A plan left with no footage because the screen flagged it private
    /// says so.
    #[tokio::test]
    async fn an_empty_plan_counts_the_private_flagged_assets() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let ids = library(
            &config,
            &[photo_at("ward.jpg", "2025-03-01", "Goa", [1.0, 0.0])],
        )
        .await;
        screened(&config, ids[0], 8, &[Flag::Medical]).await;
        let err = plan_projects(
            &spec(dir.path(), Scope::default(), None, 6.0),
            &config,
            &fixed_embedder([1.0, 0.0]),
        )
        .await
        .unwrap_err();
        assert!(
            format!("{err:#}")
                .contains("1 private-flagged asset(s) are left out of every search-driven pick"),
            "{err:#}"
        );
    }

    /// Source and exposure never block a swap or a narration span's pick:
    /// with the best hit received and clipped, both still take it.
    #[test]
    fn swaps_and_voiceover_ignore_source_and_exposure() {
        let hits = vec![result(0.9), result(0.5)];
        let mut sig = reel::Signals::default();
        sig.set_origin(
            hits[0].id,
            eidetic_ingest::origin::Verdict {
                origin: reel::Origin::Received,
                evidence: eidetic_ingest::origin::Evidence::UuidFilename,
            },
        );
        sig.set_clipped(reel::MomentRef::of_hit(&hits[0]), reel::Clipped::Dark);
        let replaced = photo_ref(AssetId::new());
        let used = std::collections::HashSet::from([replaced.asset]);
        let pick = choose_swap(&hits, &used, &[], replaced, 2.0, &sig, |_| true).unwrap();
        assert_eq!(pick.id, hits[0].id);
        let pick = choose_voiceover(&hits, None, &[], &sig, 2.0).unwrap();
        assert_eq!(pick.id, hits[0].id);
    }

    /// A swap may bring a received clip in: the edit takes the query's best
    /// hit, a forward, and the cut list then names its source.
    #[tokio::test]
    async fn a_swap_brings_in_a_received_clip_and_names_its_source() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let (received, camera) = camera_and_received(&config).await;
        let embed = fixed_embedder([1.0, 0.0]);
        let mut p = plan_projects(
            &spec(dir.path(), Scope::default(), None, 8.0),
            &config,
            &embed,
        )
        .await
        .unwrap()
        .remove(0)
        .0;
        assert_eq!(assets(&p), camera[..2].to_vec());
        let ops: Vec<EditOp> =
            serde_json::from_value(serde_json::json!([{"op": "swap", "slot": 2, "query": "x"}]))
                .unwrap();
        apply_ops(&mut p, &ops, &config, &embed).await.unwrap();
        assert_eq!(p.slots[1].asset, received[0]);
        assert_eq!(
            p.slots[1].origin.as_ref().map(|o| o.origin),
            Some(reel::Origin::Received)
        );
        assert_eq!(
            p.slots[0].origin.as_ref().map(|o| o.origin),
            Some(reel::Origin::Camera)
        );
    }

    /// A photo that is all near black (but sharp) and matches the query
    /// best, and a daylight one that matches less; returns (dark, day).
    async fn dark_and_day(config: &Config) -> (AssetId, AssetId) {
        let ids = library(
            config,
            &[
                photo_at("dark.png", "2025-03-02", "Goa", [1.0, 0.0]),
                photo_at("day.png", "2025-03-03", "Goa", [0.6, 0.8]),
            ],
        )
        .await;
        let lib = &config.paths.library_dir;
        std::fs::create_dir_all(lib).unwrap();
        // 800 px a side: neither small enough to read as received nor a
        // camera filename, so both are of unknown source.
        image::GrayImage::from_fn(800, 800, |x, y| {
            image::Luma([((x * 7 + y * 13) % 17) as u8])
        })
        .save(lib.join("dark.png"))
        .unwrap();
        image::GrayImage::from_fn(800, 800, |x, y| {
            image::Luma([if (x / 8 + y / 8) % 2 == 0 { 200 } else { 60 }])
        })
        .save(lib.join("day.png"))
        .unwrap();
        (ids[0], ids[1])
    }

    /// Plans of `secs` over `dark_and_day` with the quality gate on, from
    /// the prompt or `recipe`.
    async fn gated_plan(
        dir: &Path,
        config: &Config,
        recipe: Option<RecipeUse>,
        secs: f64,
    ) -> (ReelProject, Vec<String>) {
        let mut s = spec(dir, Scope::default(), recipe, secs);
        s.min_sharpness = reel::MIN_SHARPNESS;
        plan_projects(&s, config, &fixed_embedder([1.0, 0.0]))
            .await
            .unwrap()
            .remove(0)
    }

    /// With the quality gate on, the dark photo is kept and placed after
    /// the daylight one: a 3 s plan takes only the daylight photo, a 6 s
    /// plan both, the dark one marked in the cut list and counted in the
    /// notes.
    #[tokio::test]
    async fn the_quality_gate_defers_a_dark_frame_and_marks_it() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let (dark, day) = dark_and_day(&config).await;

        let (one, notes) = gated_plan(dir.path(), &config, None, 3.0).await;
        assert_eq!(assets(&one), vec![day]);
        assert!(notes.is_empty(), "{notes:?}");

        let (both, notes) = gated_plan(dir.path(), &config, None, 6.0).await;
        assert_eq!(assets(&both), vec![day, dark]);
        assert_eq!(both.slots[0].exposure, None);
        assert_eq!(both.slots[1].exposure, Some(reel::Clipped::Dark));
        assert!(
            both.slots[1]
                .describe()
                .contains("[frame mostly near black]"),
            "{}",
            both.slots[1].describe()
        );
        assert!(both.slots[1].describe().contains("[source unknown]"));
        assert_eq!(
            notes,
            vec![
                "1 slot(s) show a frame mostly near black or blown out (marked in the cut list): \
                 their queries matched no other unused shot the reel could use, apart from repeats \
                 and shots the screen flagged"
                    .to_string()
            ]
        );
    }

    /// A recipe's pools go through the same gate: one 3 s span takes the
    /// daylight photo, two take both, the dark one last, marked and
    /// counted.
    #[tokio::test]
    async fn a_recipe_defers_a_dark_frame_and_marks_it() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let (dark, day) = dark_and_day(&config).await;
        let recipe = || Some(one_section_recipe());

        let (one, _) = gated_plan(dir.path(), &config, recipe(), 3.0).await;
        assert_eq!(assets(&one), vec![day]);

        let (both, notes) = gated_plan(dir.path(), &config, recipe(), 6.0).await;
        assert_eq!(assets(&both), vec![day, dark]);
        assert_eq!(both.slots[1].exposure, Some(reel::Clipped::Dark));
        assert!(
            notes
                .iter()
                .any(|n| n.starts_with("1 slot(s) show a frame mostly near black")),
            "{notes:?}"
        );
    }

    /// A swap measures the frame it brings in: the dark photo, the query's
    /// best unused hit, replaces the daylight one and carries the mark.
    #[tokio::test]
    async fn a_swap_marks_a_dark_frame_it_brings_in() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let (dark, day) = dark_and_day(&config).await;
        let mut p = gated_plan(dir.path(), &config, None, 3.0).await.0;
        assert_eq!(assets(&p), vec![day]);
        let ops: Vec<EditOp> =
            serde_json::from_value(serde_json::json!([{"op": "swap", "slot": 1, "query": "x"}]))
                .unwrap();
        apply_ops(&mut p, &ops, &config, &fixed_embedder([1.0, 0.0]))
            .await
            .unwrap();
        assert_eq!(assets(&p), vec![dark]);
        assert_eq!(p.slots[0].exposure, Some(reel::Clipped::Dark));
        assert!(
            p.slots[0].describe().contains("[frame mostly near black]"),
            "{}",
            p.slots[0].describe()
        );
    }

    /// A scope nothing in the library falls inside fails naming it, before
    /// any text is embedded.
    #[tokio::test]
    async fn a_scope_that_matches_nothing_is_refused_naming_it() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        library(
            &config,
            &[photo_at("in1.jpg", "2025-03-02", "Goa", [1.0, 0.0])],
        )
        .await;
        let empty = Scope {
            after: Some(day("2000-01-01")),
            before: Some(day("2000-02-01")),
            place: Some("Goa".into()),
        };
        let err = plan_projects(
            &spec(dir.path(), empty.clone(), None, 9.0),
            &config,
            &no_model(),
        )
        .await
        .unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "nothing in the library is within the scope (taken on or after 2000-01-01 and before \
             2000-02-01, place matching \"Goa\"); nothing was planned"
        );

        let mut p = four();
        p.scope = empty;
        let ops: Vec<EditOp> =
            serde_json::from_value(serde_json::json!([{"op": "swap", "slot": 1, "query": "x"}]))
                .unwrap();
        let err = apply_ops(&mut p, &ops, &config, &no_model())
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains(&format!(
                "within the scope ({}); nothing was changed",
                p.scope
            )),
            "{err:#}"
        );
    }

    /// A swap on a scoped project takes its shot from inside the scope; the
    /// same swap unscoped takes the 2024 shot that matches best.
    #[tokio::test]
    async fn a_swap_searches_within_the_projects_scope() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let ids = library(
            &config,
            &[
                photo_at("out.jpg", "2024-03-10", "Goa", [1.0, 0.0]),
                photo_at("manali.jpg", "2025-03-10", "Manali", [0.99, 0.141]),
                photo_at("in1.jpg", "2025-03-02", "Goa", [0.9, 0.436]),
                photo_at("in2.jpg", "2025-03-15", "Goa", [0.8, 0.6]),
                photo_at("in3.jpg", "2025-03-31", "Goa", [0.6, 0.8]),
            ],
        )
        .await;
        let project = |scope: Scope| {
            let mut p = four();
            p.slots.truncate(2);
            p.slots[0].asset = ids[3];
            p.slots[1].asset = ids[4];
            p.scope = scope;
            p
        };
        let ops: Vec<EditOp> = serde_json::from_value(
            serde_json::json!([{"op": "swap", "slot": 1, "query": "the beach"}]),
        )
        .unwrap();
        let embed = fixed_embedder([1.0, 0.0]);

        let mut unscoped = project(Scope::default());
        apply_ops(&mut unscoped, &ops, &config, &embed)
            .await
            .unwrap();
        assert_eq!(
            unscoped.slots[0].asset, ids[0],
            "unscoped, the 2024 shot wins"
        );

        let mut scoped = project(goa_march());
        apply_ops(&mut scoped, &ops, &config, &embed).await.unwrap();
        assert_eq!(
            scoped.slots[0].asset, ids[2],
            "the best shot inside the scope"
        );
        // Named as the cut list names it, by filename and asset id.
        assert!(
            scoped.slots[0]
                .describe()
                .starts_with(&format!("in1.jpg (asset {})", ids[2])),
            "{}",
            scoped.slots[0].describe()
        );
        assert_eq!(scoped.scope, goa_march(), "a swap keeps the scope");

        // The scope holds shots, but none scores above zero: the refusal
        // names the scope, and nothing changes.
        let mut refused = project(goa_march());
        let err = apply_ops(&mut refused, &ops, &config, &fixed_embedder([-1.0, 0.0]))
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains(
                "nothing in the library matches \"the beach\" within the scope (taken on or \
                 after 2025-03-01 and before 2025-04-01, place matching \"Goa\")"
            ),
            "{err:#}"
        );
        assert_eq!(
            assets(&refused),
            vec![ids[3], ids[4]],
            "a failed swap changes no slot"
        );
    }

    // -- exact swaps and slips -------------------------------------------------

    /// One asset for the exact-swap tests. Its hash starts with `hash`, its
    /// file sits under its own directory (so names can repeat), and its one
    /// embedding is `vector` (a video's, on its frame at 5 s). No file
    /// exists.
    pub(crate) struct Clip<'a> {
        pub(crate) hash: &'a str,
        pub(crate) path: &'a str,
        pub(crate) video: bool,
        pub(crate) secs: f64,
        pub(crate) taken: &'a str,
        pub(crate) place: &'a str,
        pub(crate) vector: [f32; 2],
    }

    pub(crate) fn clip<'a>(hash: &'a str, path: &'a str, secs: f64) -> Clip<'a> {
        Clip {
            hash,
            path,
            video: true,
            secs,
            taken: "2023-07-14",
            place: "Goa",
            vector: [1.0, 0.0],
        }
    }

    pub(crate) async fn clips(config: &Config, items: &[Clip<'_>]) -> Vec<AssetId> {
        let repo = AssetsRepo::new(eidetic_db::connect(config).await.unwrap());
        let (model_id, _) = eidetic_ml::active_model().unwrap();
        let mut ids = Vec::new();
        for (n, c) in items.iter().enumerate() {
            let mime = if c.video {
                "video/quicktime"
            } else {
                "image/heic"
            };
            let asset = eidetic_db::NewAsset {
                date_taken: Some(day(c.taken).and_hms_opt(12, 0, 0).unwrap().and_utc()),
                place: Some(c.place.into()),
                duration_secs: c.video.then_some(c.secs),
                ..new_asset(
                    format!("{}{n:0>w$x}", c.hash, w = 64 - c.hash.len()),
                    config.paths.library_dir.join(c.path),
                    mime,
                )
            };
            let id = insert_new(&repo, asset).await;
            if c.video {
                let frame = eidetic_db::NewFrame {
                    ts_secs: 5.0,
                    vector: c.vector.to_vec(),
                    motion: None,
                    sideways: None,
                };
                repo.store_frame_embeddings(id, &[frame], model_id)
                    .await
                    .unwrap();
            } else {
                repo.store_embedding(id, &c.vector, model_id).await.unwrap();
            }
            ids.push(id);
        }
        ids
    }

    /// A video slot of `asset` from 1 s for `secs`, turned 90° with a
    /// sideways note, framed at x 0.3, joined by a crossfade, unpinned.
    pub(crate) fn turned_video(asset: AssetId, secs: f64) -> Slot {
        Slot {
            asset,
            source: PathBuf::from("/missing/old.mov"),
            kind: SlotKind::Video,
            start: 1.0,
            duration: secs,
            focus_x: Some(0.3),
            rotate: 90,
            sideways: Some(reel::SidewaysNote {
                turn_cw: 90,
                applied: true,
            }),
            score: 0.4,
            pinned: false,
            transition_in: Transition::Crossfade { secs: 0.5 },
            ..slot()
        }
    }

    pub(crate) fn cut(slots: Vec<Slot>) -> ReelProject {
        ReelProject::new(
            "x".into(),
            (320, 180),
            "auto".into(),
            None,
            None,
            Path::new("/tmp/x.mp4"),
            slots,
        )
    }

    pub(crate) fn photo_of(asset: AssetId) -> Slot {
        Slot {
            asset,
            kind: SlotKind::Photo,
            start: 0.0,
            focus_x: None,
            pinned: false,
            transition_in: Transition::Cut,
            ..slot()
        }
    }

    async fn edit(
        p: &mut ReelProject,
        config: &Config,
        ops: serde_json::Value,
    ) -> Result<Vec<String>> {
        let ops: Vec<EditOp> = serde_json::from_value(ops).unwrap();
        apply_ops(p, &ops, config, &no_model()).await
    }

    #[test]
    fn swap_ops_read_the_query_form_and_the_exact_form() {
        let ops: Vec<EditOp> = serde_json::from_value(serde_json::json!([
            {"op": "swap", "slot": 3, "query": "beach"},
            {"op": "swap", "slot": 4, "asset": "IMG_2201", "start": 12.5},
            {"op": "swap", "slot": 5, "start": 2},
        ]))
        .unwrap();
        assert!(
            matches!(&ops[0], EditOp::Swap { slot: 3, query: Some(q), asset: None, start: None } if q == "beach")
        );
        assert!(
            matches!(&ops[1], EditOp::Swap { slot: 4, query: None, asset: Some(a), start: Some(s) } if a == "IMG_2201" && *s == 12.5)
        );
        assert!(matches!(
            &ops[2],
            EditOp::Swap {
                slot: 5,
                query: None,
                asset: None,
                start: Some(2.0)
            }
        ));
    }

    /// By id, by hash prefix and by name in any case without its
    /// extension, an exact swap puts that clip at that in-point: the slot's
    /// length and joint stay, the score is 0, the turn and sideways note go
    /// with the old footage, and the list is re-annotated. No model loads.
    #[tokio::test]
    async fn an_exact_swap_places_the_named_clip_from_its_in_point() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let ids = clips(
            &config,
            &[
                clip("0dd", "a/OLD.MOV", 20.0),
                Clip {
                    vector: [0.0, 1.0],
                    ..clip("a1b2c3d4", "b/IMG_2201.MOV", 20.0)
                },
                Clip {
                    video: false,
                    vector: [0.6, 0.8],
                    ..clip("beac", "c/beach.heic", 0.0)
                },
            ],
        )
        .await;
        let (old, target, photo) = (ids[0], ids[1], ids[2]);
        for asset in [target.to_string(), "A1B2C3D4".into(), "img_2201".into()] {
            let mut p = cut(vec![turned_video(old, 4.0), photo_of(photo)]);
            let notes = edit(
                &mut p,
                &config,
                serde_json::json!([{"op": "swap", "slot": 1, "asset": asset, "start": 12.5}]),
            )
            .await
            .unwrap();
            let s = &p.slots[0];
            assert_eq!(s.asset, target, "{asset}");
            assert_eq!((s.kind, s.start, s.duration), (SlotKind::Video, 12.5, 4.0));
            assert_eq!(s.score, 0.0, "placed by hand");
            assert_eq!(s.transition_in, Transition::Crossfade { secs: 0.5 });
            assert_eq!(s.filename.as_deref(), Some("IMG_2201.MOV"));
            assert_eq!(s.source, config.paths.library_dir.join("b/IMG_2201.MOV"));
            assert_eq!(
                s.focus_x, None,
                "framed for the new clip, which has no faces"
            );
            assert!(
                p.slots.iter().all(|s| s.near_duplicates.is_some()),
                "the whole list is re-annotated"
            );
            assert!(notes.is_empty(), "{notes:?}");

            // The turn and its note went with the old footage, on disk too.
            let path = dir.path().join("reel.eidetic.json");
            p.save(&path).unwrap();
            let saved = ReelProject::load(&path).unwrap();
            assert_eq!((saved.slots[0].rotate, saved.slots[0].sideways), (0, None));
            assert_eq!(saved.slots[0].filename.as_deref(), Some("IMG_2201.MOV"));
            assert!(
                saved.slots[0].describe().starts_with(&format!(
                    "IMG_2201.MOV (asset {target}) [from 0:12.5, 4.0s]"
                )),
                "{}",
                saved.slots[0].describe()
            );
            // The edit names the slot it did not swap too.
            assert_eq!(saved.slots[1].filename.as_deref(), Some("beach.heic"));
        }

        // A video without a start starts at 0; a photo takes the slot's
        // length and no in-point, framed as a planned photo is.
        let mut p = cut(vec![turned_video(old, 4.0), photo_of(photo)]);
        edit(
            &mut p,
            &config,
            serde_json::json!([
                {"op": "swap", "slot": 1, "asset": "IMG_2201"},
                {"op": "swap", "slot": 2, "asset": "OLD.MOV"},
            ]),
        )
        .await
        .unwrap();
        assert_eq!((p.slots[0].asset, p.slots[0].start), (target, 0.0));
        assert_eq!((p.slots[1].asset, p.slots[1].kind), (old, SlotKind::Video));
        let mut p = cut(vec![turned_video(old, 4.0)]);
        edit(
            &mut p,
            &config,
            serde_json::json!([{"op": "swap", "slot": 1, "asset": "beach"}]),
        )
        .await
        .unwrap();
        let s = &p.slots[0];
        assert_eq!(
            (s.asset, s.kind, s.start, s.duration),
            (photo, SlotKind::PhotoScenic, 0.0, 4.0)
        );
    }

    /// An exact pick is read as a planned shot is: a clip detection calls
    /// sideways is turned with its note, a video's framing follows its
    /// faces at the in-point, and a photo with a face is framed on it.
    #[tokio::test]
    async fn an_exact_swap_stands_its_clip_upright_and_frames_its_faces() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let repo = AssetsRepo::new(eidetic_db::connect(&config).await.unwrap());
        let (model_id, _) = eidetic_ml::active_model().unwrap();
        let old = clips(&config, &[clip("0dd", "a/OLD.MOV", 20.0)]).await[0];
        let video = insert_new(
            &repo,
            eidetic_db::NewAsset {
                duration_secs: Some(20.0),
                pixel_width: Some(1000),
                ..new_asset(
                    "ab".repeat(32),
                    config.paths.library_dir.join("b/SIDE.MOV"),
                    "video/quicktime",
                )
            },
        )
        .await;
        // Clearly sideways, upright once turned counter-clockwise (the
        // video thresholds base and so400m share).
        let frames: Vec<eidetic_db::NewFrame> = [1.0, 5.0]
            .into_iter()
            .map(|ts_secs| eidetic_db::NewFrame {
                ts_secs,
                vector: vec![1.0, 0.0],
                motion: None,
                sideways: Some([0.012, 0.014, 0.004, -0.02]),
            })
            .collect();
        repo.store_frame_embeddings(video, &frames, model_id)
            .await
            .unwrap();
        let photo = insert_new(
            &repo,
            new_asset(
                "cd".repeat(32),
                config.paths.library_dir.join("c/face.heic"),
                "image/heic",
            ),
        )
        .await;
        let faces = eidetic_db::FacesRepo::new(eidetic_db::connect(&config).await.unwrap());
        for asset_id in [video, photo] {
            let face = eidetic_db::NewFace {
                asset_id,
                bbox: (700.0, 100.0, 100.0, 100.0),
                landmarks: [(750.0, 150.0); 5],
                score: 0.9,
                embedding: vec![0.0; 512],
                ts_secs: (asset_id == video).then_some(2.0),
            };
            faces
                .record_detection(asset_id, &[face], "test-detector", "test-embedder")
                .await
                .unwrap();
        }

        let mut p = cut(vec![turned_video(old, 4.0), photo_of(old)]);
        edit(
            &mut p,
            &config,
            serde_json::json!([
                {"op": "swap", "slot": 1, "asset": "SIDE", "start": 2},
                {"op": "swap", "slot": 2, "asset": "face"},
            ]),
        )
        .await
        .unwrap();
        let s = &p.slots[0];
        assert_eq!(
            (s.rotate, s.sideways),
            (
                270,
                Some(reel::SidewaysNote {
                    turn_cw: 270,
                    applied: true
                })
            )
        );
        assert!(
            s.focus_x.is_some_and(|x| (x - 0.75).abs() < 1e-6),
            "the face's centre, 750 of 1000 px: {:?}",
            s.focus_x
        );
        assert_eq!(p.slots[1].kind, SlotKind::Photo, "framed on its face");
    }

    /// The CLI's rule: `@TIME` is a slip, `CLIP@TIME` an exact clip, a
    /// word that names a clip an exact clip from 0, anything else a search.
    #[tokio::test]
    async fn cli_swap_tells_a_clip_from_a_query() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let swap = |value: &'static str| {
            let config = &config;
            async move {
                match cli_swap(4, value, config).await.unwrap() {
                    EditOp::Swap {
                        slot: 4,
                        query,
                        asset,
                        start,
                    } => (query, asset, start),
                    other => panic!("{other:?}"),
                }
            }
        };
        let query = |q: &str| (Some(q.to_string()), None, None);
        // No library yet: a bare word is a search, and nothing is created.
        assert_eq!(swap("IMG_2201").await, query("IMG_2201"));
        assert!(!config.database_path.exists());

        clips(
            &config,
            &[
                clip("aa", "a/IMG_2201.MOV", 20.0),
                clip("bb", "a/IMG_2202.MOV", 20.0),
                clip("cc", "b/IMG_2202.MOV", 20.0),
            ],
        )
        .await;
        let exact = |a: &str, s: Option<f64>| (None, Some(a.to_string()), s);
        assert_eq!(swap("IMG_2201@0:12.5").await, exact("IMG_2201", Some(12.5)));
        assert_eq!(swap("IMG_2201@12.5").await, exact("IMG_2201", Some(12.5)));
        assert_eq!(swap("IMG_2201@5").await, exact("IMG_2201", Some(5.0)));
        // Never a search: what CLIP names is settled by the edit.
        assert_eq!(swap("IMG_9999@1").await, exact("IMG_9999", Some(1.0)));
        assert_eq!(swap("img_2201").await, exact("img_2201", None));
        assert_eq!(
            swap("IMG_2202").await,
            exact("IMG_2202", None),
            "ambiguous: refused later"
        );
        assert_eq!(swap("@0:05").await, (None, None, Some(5.0)));
        assert_eq!(swap("@1.5").await, (None, None, Some(1.5)));
        assert_eq!(swap("waterfall").await, query("waterfall"));
        assert_eq!(swap("the waterfall").await, query("the waterfall"));
        assert_eq!(
            swap("lunch with mom@12:30").await,
            query("lunch with mom@12:30")
        );
        assert_eq!(swap("me@home").await, query("me@home"));
        let err = cli_swap(4, "@soon", &config).await.unwrap_err();
        assert!(format!("{err:#}").contains("bad time \"soon\""), "{err:#}");
    }

    /// Each refusal names its numbers or its candidates, and leaves the
    /// cut list as it was.
    #[tokio::test]
    async fn exact_swaps_that_do_not_fit_are_refused_with_the_numbers() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let ids = clips(
            &config,
            &[
                clip("0dd", "a/OLD.MOV", 20.0),
                clip("10", "b/TEN.MOV", 10.0),
                clip("30", "c/SHORT.MOV", 3.0),
                Clip {
                    video: false,
                    ..clip("0a", "d/beach.heic", 0.0)
                },
                clip("d1", "e/IMG_2201.MOV", 20.0),
                Clip {
                    taken: "2024-12-25",
                    place: "Manali",
                    ..clip("d2", "f/IMG_2201.MOV", 12.0)
                },
                Clip {
                    video: false,
                    ..clip("0b", "g/pier.heic", 0.0)
                },
                Clip {
                    video: false,
                    ..clip("0c", "h/pier.heic", 0.0)
                },
            ],
        )
        .await;
        let old = ids[0];
        for (op, want) in [
            (
                serde_json::json!({"asset": "TEN", "start": 7}),
                "swap 1: in-point 7 s plus slot 1's 4.0 s runs past the end of TEN.MOV \
                 (10.0 s); the latest in-point is 6.0 s",
            ),
            (
                serde_json::json!({"asset": "SHORT"}),
                "swap 1: SHORT.MOV is 3.0 s long, shorter than slot 1's 4.0 s",
            ),
            (
                serde_json::json!({"asset": "beach", "start": 1}),
                "swap 1: beach.heic is a photo; photos take no in-point",
            ),
            (
                serde_json::json!({"asset": "pier", "start": 1}),
                "swap 1: \"pier\" names only photos; photos take no in-point",
            ),
            (
                serde_json::json!({"asset": "IMG_9999"}),
                "swap 1: no clip matches \"IMG_9999\" (looked for an asset id",
            ),
            (
                serde_json::json!({"asset": "IMG_2201", "start": 1}),
                "swap 1: \"IMG_2201\" matches 2 clips; name one by its asset id:",
            ),
            (
                serde_json::json!({"query": "beach", "asset": "TEN"}),
                "swap 1: give a query, or an asset with an optional start, not both",
            ),
            (
                serde_json::json!({"query": "beach", "start": 1}),
                "not both",
            ),
            (
                serde_json::json!({}),
                "swap 1: needs a query, an asset or a start",
            ),
            (
                serde_json::json!({"asset": "TEN", "start": -1}),
                "swap 1: start -1 is not an in-point",
            ),
            (
                serde_json::json!({"start": 16.5}),
                "the latest in-point is 16.0 s",
            ),
        ] {
            let mut op = op.clone();
            op["op"] = "swap".into();
            op["slot"] = 1.into();
            // Named already: an edit names an unnamed slot before it checks
            // anything, which is no change to the cut.
            let mut p = cut(vec![Slot {
                filename: Some("OLD.MOV".into()),
                ..turned_video(old, 4.0)
            }]);
            let before = serde_json::to_value(&p.slots).unwrap();
            let err = edit(&mut p, &config, serde_json::json!([op.clone()]))
                .await
                .unwrap_err();
            assert!(format!("{err:#}").contains(want), "{op}: {err:#}");
            assert_eq!(serde_json::to_value(&p.slots).unwrap(), before, "{op}");
        }

        // The ambiguity lists every candidate with its id, date, place and
        // length.
        let mut p = cut(vec![turned_video(old, 4.0)]);
        let err = edit(
            &mut p,
            &config,
            serde_json::json!([{"op": "swap", "slot": 1, "asset": "img_2201.mov"}]),
        )
        .await
        .unwrap_err();
        let err = format!("{err:#}");
        assert!(
            err.contains(&format!(
                "{}  IMG_2201.MOV  taken 2023-07-14  Goa  video 20.0 s",
                ids[4]
            )),
            "{err}"
        );
        assert!(
            err.contains(&format!(
                "{}  IMG_2201.MOV  taken 2024-12-25  Manali  video 12.0 s",
                ids[5]
            )),
            "{err}"
        );

        // A pinned slot refuses an exact swap and a slip alike.
        for op in [
            serde_json::json!({"op": "swap", "slot": 1, "asset": "TEN"}),
            serde_json::json!({"op": "swap", "slot": 1, "start": 2}),
        ] {
            let mut p = cut(vec![Slot {
                pinned: true,
                ..turned_video(old, 4.0)
            }]);
            let err = edit(&mut p, &config, serde_json::json!([op.clone()]))
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("slot 1 is pinned"),
                "{op}: {err:#}"
            );
        }
        // One swap per slot.
        let mut p = cut(vec![turned_video(old, 4.0)]);
        let err = edit(
            &mut p,
            &config,
            serde_json::json!([
                {"op": "swap", "slot": 1, "asset": "TEN"},
                {"op": "swap", "slot": 1, "start": 2},
            ]),
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("slot 1 is swapped twice"),
            "{err:#}"
        );
    }

    /// A slip moves only the in-point: the clip, its turn, sideways note,
    /// score and framing stay; the exposure mark of the old moment goes. A
    /// photo has no in-point to move.
    #[tokio::test]
    async fn a_slip_moves_only_the_in_point() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let ids = clips(
            &config,
            &[
                clip("0dd", "a/OLD.MOV", 20.0),
                Clip {
                    video: false,
                    ..clip("0a", "d/beach.heic", 0.0)
                },
            ],
        )
        .await;
        let mut p = cut(vec![turned_video(ids[0], 4.0), photo_of(ids[1])]);
        p.slots[0].exposure = Some(reel::Clipped::Dark);
        let before = p.slots[0].clone();
        edit(
            &mut p,
            &config,
            serde_json::json!([{"op": "swap", "slot": 1, "start": 3.5}]),
        )
        .await
        .unwrap();
        let s = &p.slots[0];
        assert_eq!(s.start, 3.5);
        assert_eq!(
            (
                s.asset, &s.source, s.kind, s.duration, s.rotate, s.sideways, s.score, s.focus_x
            ),
            (
                before.asset,
                &before.source,
                before.kind,
                before.duration,
                before.rotate,
                before.sideways,
                before.score,
                before.focus_x
            )
        );
        assert_eq!(s.transition_in, before.transition_in);
        assert_eq!(s.exposure, None, "measured at the old moment");
        assert!(
            s.near_duplicates.is_some(),
            "re-annotated at the new midpoint"
        );

        let err = edit(
            &mut p,
            &config,
            serde_json::json!([{"op": "swap", "slot": 2, "start": 1}]),
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("swap 2: slot 2 is a photo; it has no in-point to move"),
            "{err:#}"
        );
    }

    /// A slot saved without its filename is named before the edit says
    /// anything about it: a refused slip names the clip, not where the
    /// library stores it.
    #[tokio::test]
    async fn edit_messages_name_a_slot_saved_without_its_filename() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let ids = clips(&config, &[clip("0dd", "a/OLD.MOV", 20.0)]).await;
        let mut p = cut(vec![turned_video(ids[0], 4.0)]);
        assert_eq!(p.slots[0].filename, None, "saved before slots were named");
        let err = edit(
            &mut p,
            &config,
            serde_json::json!([{"op": "swap", "slot": 1, "start": 17}]),
        )
        .await
        .unwrap_err();
        let err = format!("{err:#}");
        assert!(
            err.contains("runs past the end of OLD.MOV (20.0 s)"),
            "{err}"
        );
        assert!(!err.contains("/missing/old.mov"), "{err}");
    }

    /// A name with exactly one match in the project's scope takes it; two
    /// in the scope are refused, listing only those; an explicit clip from
    /// outside the scope is placed, and the notes say so.
    #[tokio::test]
    async fn an_exact_swap_prefers_the_scope_and_may_leave_it() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let ids = clips(
            &config,
            &[
                clip("0dd", "a/OLD.MOV", 20.0),
                Clip {
                    taken: "2024-03-10",
                    ..clip("e1", "b/IMG_3300.MOV", 20.0)
                },
                Clip {
                    taken: "2025-03-12",
                    ..clip("e2", "c/IMG_3300.MOV", 20.0)
                },
                Clip {
                    taken: "2025-03-12",
                    place: "Manali",
                    ..clip("e3", "d/IMG_3300.MOV", 20.0)
                },
                Clip {
                    taken: "2025-03-20",
                    ..clip("f1", "e/IMG_4400.MOV", 20.0)
                },
                Clip {
                    taken: "2025-03-21",
                    ..clip("f2", "f/IMG_4400.MOV", 20.0)
                },
                Clip {
                    taken: "2024-01-21",
                    ..clip("f3", "g/IMG_4400.MOV", 20.0)
                },
                Clip {
                    taken: "2024-03-10",
                    ..clip("f4", "h/IMG_5500.MOV", 20.0)
                },
                Clip {
                    taken: "2025-03-12",
                    place: "Manali",
                    ..clip("f5", "i/IMG_5500.MOV", 20.0)
                },
            ],
        )
        .await;
        let scoped = || {
            let mut p = cut(vec![turned_video(ids[0], 4.0)]);
            p.scope = goa_march();
            p
        };

        let mut p = scoped();
        let notes = edit(
            &mut p,
            &config,
            serde_json::json!([{"op": "swap", "slot": 1, "asset": "IMG_3300", "start": 2}]),
        )
        .await
        .unwrap();
        assert_eq!(p.slots[0].asset, ids[2], "the one inside the scope");
        assert!(notes.iter().all(|n| !n.contains("outside")), "{notes:?}");

        let err = edit(
            &mut scoped(),
            &config,
            serde_json::json!([{"op": "swap", "slot": 1, "asset": "IMG_4400"}]),
        )
        .await
        .unwrap_err();
        let err = format!("{err:#}");
        assert!(
            err.contains(&format!(
                "\"IMG_4400\" matches 2 clips within the scope ({})",
                goa_march()
            )),
            "{err}"
        );
        assert!(err.contains(&ids[4].to_string()) && err.contains(&ids[5].to_string()));
        assert!(!err.contains(&ids[6].to_string()), "{err}");

        // Several matches, none in the scope: every one is listed.
        let err = edit(
            &mut scoped(),
            &config,
            serde_json::json!([{"op": "swap", "slot": 1, "asset": "IMG_5500"}]),
        )
        .await
        .unwrap_err();
        let err = format!("{err:#}");
        assert!(
            err.contains(&format!(
                "\"IMG_5500\" matches 2 clips, none of them within the scope ({})",
                goa_march()
            )),
            "{err}"
        );
        assert!(
            err.contains(&ids[7].to_string()) && err.contains(&ids[8].to_string()),
            "{err}"
        );

        let mut p = scoped();
        let notes = edit(
            &mut p,
            &config,
            serde_json::json!([{"op": "swap", "slot": 1, "asset": ids[3].to_string()}]),
        )
        .await
        .unwrap();
        assert_eq!(p.slots[0].asset, ids[3]);
        assert_eq!(
            notes,
            vec![format!(
                "swap 1: IMG_3300.MOV (taken 2025-03-12) is outside the project's scope ({}); \
                 placed as asked",
                goa_march()
            )]
        );
        assert_eq!(p.scope, goa_march(), "the scope stays");
    }

    /// A Live Photo's still and movie share a name: with an in-point the
    /// movie is meant; without one the name is ambiguous.
    #[tokio::test]
    async fn a_live_photo_name_with_an_in_point_means_its_movie() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let ids = clips(
            &config,
            &[
                clip("0dd", "a/OLD.MOV", 20.0),
                Clip {
                    video: false,
                    ..clip("1a", "b/IMG_2201.HEIC", 0.0)
                },
                clip("1b", "b/IMG_2201.MOV", 3.0),
            ],
        )
        .await;
        let mut p = cut(vec![turned_video(ids[0], 2.0)]);
        edit(
            &mut p,
            &config,
            serde_json::json!([{"op": "swap", "slot": 1, "asset": "IMG_2201", "start": 1}]),
        )
        .await
        .unwrap();
        assert_eq!((p.slots[0].asset, p.slots[0].start), (ids[2], 1.0));
        let err = edit(
            &mut cut(vec![turned_video(ids[0], 2.0)]),
            &config,
            serde_json::json!([{"op": "swap", "slot": 1, "asset": "IMG_2201"}]),
        )
        .await
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("\"IMG_2201\" matches 2 clips"),
            "{err:#}"
        );
    }

    /// A retime of the slot an exact swap moves is checked against the new
    /// clip, not refused for the old one.
    #[tokio::test]
    async fn a_retime_and_an_exact_swap_check_the_new_length_on_the_new_clip() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let ids = clips(
            &config,
            &[
                clip("0dd", "a/OLD.MOV", 5.0),
                clip("10", "b/TEN.MOV", 10.0),
                clip("05", "c/FIVE.MOV", 5.0),
            ],
        )
        .await;
        let mut p = cut(vec![turned_video(ids[0], 4.0)]);
        let notes = edit(
            &mut p,
            &config,
            serde_json::json!([
                {"op": "retime", "slot": 1, "secs": 6.0},
                {"op": "swap", "slot": 1, "asset": "TEN", "start": 3},
            ]),
        )
        .await
        .unwrap();
        assert_eq!(
            (p.slots[0].asset, p.slots[0].start, p.slots[0].duration),
            (ids[1], 3.0, 6.0)
        );
        assert!(notes.is_empty(), "{notes:?}");

        let mut p = cut(vec![turned_video(ids[0], 4.0)]);
        let err = edit(
            &mut p,
            &config,
            serde_json::json!([
                {"op": "retime", "slot": 1, "secs": 6.0},
                {"op": "swap", "slot": 1, "asset": "FIVE"},
            ]),
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("FIVE.MOV is 5.0 s long, shorter than slot 1's 6.0 s"),
            "{err:#}"
        );
    }

    /// A retime is checked against the clip's stored length (no probe):
    /// one past its end is refused with both lengths and the longest that
    /// fits, and changes nothing; one that fits is taken as asked.
    #[tokio::test]
    async fn a_retime_past_the_end_of_its_clip_is_refused_with_both_lengths() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let ids = clips(&config, &[clip("0dd", "a/OLD.MOV", 5.0)]).await;
        // The slot starts 1 s into the 5 s clip, so it holds at most 4 s.
        let mut p = cut(vec![turned_video(ids[0], 2.0)]);
        let err = edit(
            &mut p,
            &config,
            serde_json::json!([{"op": "retime", "slot": 1, "secs": 6.0}]),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            err.contains(
                "retime 1 to 6 s: OLD.MOV is 5.0 s long and slot 1 starts 1.0 s in, so it holds \
                 at most 4.0 s; retime it to 4.0 s or less"
            ),
            "{err}"
        );
        assert_eq!(p.slots[0].duration, 2.0, "a refused retime changes nothing");

        let notes = edit(
            &mut p,
            &config,
            serde_json::json!([{"op": "retime", "slot": 1, "secs": 4.0}]),
        )
        .await
        .unwrap();
        assert_eq!(p.slots[0].duration, 4.0);
        assert!(notes.is_empty(), "{notes:?}");

        // Less than the floor left past the in-point: the advice is to move
        // the in-point, not a retime the floor would refuse.
        p.slots[0].start = 4.8;
        p.slots[0].duration = 0.2;
        let err = edit(
            &mut p,
            &config,
            serde_json::json!([{"op": "retime", "slot": 1, "secs": 1.0}]),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("holds at most 0.2 s; move its in-point earlier (--swap 1 @TIME)"),
            "{err}"
        );
    }

    /// A query swap takes only a clip long enough for its slot. BLINK, a
    /// 0.15 s clip, tops the search: it is passed over for a slot retimed
    /// to 6 s in the same edit (checked on the new clip, though OLD could
    /// not hold 6 s from the slot's in-point), and taken for a slot it
    /// fills. With nothing long enough the swap is refused, naming the
    /// slot's length.
    #[tokio::test]
    async fn a_query_swap_brings_in_only_a_clip_long_enough_for_its_slot() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let ids = clips(
            &config,
            &[
                Clip {
                    vector: [0.0, 1.0],
                    ..clip("0dd", "a/OLD.MOV", 5.0)
                },
                clip("b1", "b/BLINK.MOV", 0.15),
                Clip {
                    vector: [0.9, 0.436],
                    ..clip("10", "c/TEN.MOV", 10.0)
                },
            ],
        )
        .await;
        let (old, blink, ten) = (ids[0], ids[1], ids[2]);
        let embed = fixed_embedder([1.0, 0.0]);
        let swap = |secs: f64, ops: serde_json::Value| {
            let ops: Vec<EditOp> = serde_json::from_value(ops).unwrap();
            let (config, embed) = (&config, &embed);
            async move {
                let mut p = cut(vec![turned_video(old, secs)]);
                apply_ops(&mut p, &ops, config, embed).await.map(|_| p)
            }
        };
        let query = serde_json::json!({"op": "swap", "slot": 1, "query": "x"});

        let p = swap(
            2.0,
            serde_json::json!([{"op": "retime", "slot": 1, "secs": 6.0}, query]),
        )
        .await
        .unwrap();
        assert_eq!((p.slots[0].asset, p.slots[0].duration), (ten, 6.0));
        assert!(p.slots[0].start + 6.0 <= 10.0 + 1e-9);

        let p = swap(0.1, serde_json::json!([query])).await.unwrap();
        assert_eq!((p.slots[0].asset, p.slots[0].duration), (blink, 0.1));

        let err = swap(
            2.0,
            serde_json::json!([{"op": "retime", "slot": 1, "secs": 12.0}, query]),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            err.contains(
                "swap 1: every match for \"x\" (2 clip(s)) is shorter than slot 1's 12.0 s"
            ),
            "{err}"
        );
    }

    /// In one batch a query swap takes its own search's hit and an exact
    /// swap its named clip; a rotate in the batch turns the exact pick; an
    /// effect stays on its slot; and a pick that repeats a slot the reel
    /// keeps is reported, one the same edit drops is not.
    #[tokio::test]
    async fn exact_and_query_swaps_share_a_batch_with_rotate_and_effects() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let ids = clips(
            &config,
            &[
                Clip {
                    vector: [0.0, 1.0],
                    ..clip("0dd", "a/OLD.MOV", 20.0)
                },
                Clip {
                    video: false,
                    vector: [1.0, 0.0],
                    ..clip("be", "b/best.heic", 0.0)
                },
                Clip {
                    video: false,
                    vector: [0.6, 0.8],
                    ..clip("0e", "c/repeat.heic", 0.0)
                },
                Clip {
                    vector: [0.6, 0.8],
                    ..clip("a1b2c3d4", "d/IMG_2201.MOV", 20.0)
                },
                Clip {
                    video: false,
                    vector: [0.0, -1.0],
                    ..clip("0f", "e/other.heic", 0.0)
                },
            ],
        )
        .await;
        let (old, best, repeat, target, other) = (ids[0], ids[1], ids[2], ids[3], ids[4]);
        let project = || {
            let mut p = cut(vec![
                photo_of(other),
                turned_video(old, 4.0),
                photo_of(repeat),
            ]);
            p.effects = vec![title("Goa", 2, 2)];
            p
        };
        let ops: Vec<EditOp> = serde_json::from_value(serde_json::json!([
            {"op": "swap", "slot": 1, "query": "the beach"},
            {"op": "swap", "slot": 2, "asset": "a1b2c3d4", "start": 2.5},
            {"op": "rotate", "slot": 2, "degrees": 180},
        ]))
        .unwrap();
        let mut p = project();
        let notes = apply_ops(&mut p, &ops, &config, &fixed_embedder([1.0, 0.0]))
            .await
            .unwrap();
        assert_eq!(assets(&p), vec![best, target, repeat]);
        assert_eq!((p.slots[1].start, p.slots[1].rotate), (2.5, 180));
        assert_eq!(p.effects.len(), 1);
        assert_eq!((p.effects[0].first, p.effects[0].last), (2, 2));
        assert_eq!(
            p.effects[0].effect.params_json(),
            title("Goa", 2, 2).effect.params_json()
        );
        assert_eq!(reel::similar_to(&p.slots, 1), Some(vec![3]));
        assert_eq!(
            notes,
            vec![
                "swap 2: IMG_2201.MOV at 2.5 s repeats a moment already in the reel (slot 3)"
                    .to_string()
            ]
        );

        // Dropping the slot it repeats in the same edit: nothing to report.
        let mut p = project();
        let notes = edit(
            &mut p,
            &config,
            serde_json::json!([
                {"op": "swap", "slot": 2, "asset": "a1b2c3d4", "start": 2.5},
                {"op": "drop", "slot": 3},
            ]),
        )
        .await
        .unwrap();
        assert_eq!(assets(&p), vec![other, target]);
        assert!(notes.is_empty(), "{notes:?}");
    }

    /// Insert a referenced asset for `file` (`rel` inside `root`), embedded
    /// as `vector` under the active model.
    async fn referenced(
        repo: &AssetsRepo,
        root: &eidetic_db::Root,
        rel: &str,
        mime: &str,
        place: &str,
        vector: [f32; 2],
    ) -> AssetId {
        let file = root.path.join(rel);
        let (size, mtime_ns) =
            eidetic_core::roots::stamp(&std::fs::metadata(&file).expect("the fixture file exists"));
        let hash = eidetic_ingest::hash_file(&file).unwrap().to_string();
        let asset = eidetic_db::NewAsset {
            date_taken: Some(day("2025-03-20").and_hms_opt(12, 0, 0).unwrap().and_utc()),
            place: Some(place.into()),
            duration_secs: mime.starts_with("video/").then_some(20.0),
            ..new_asset(hash, file, mime)
        };
        let location = eidetic_db::NewLocation {
            root: root.id,
            rel: rel.into(),
            size,
            mtime_ns,
        };
        let id = match repo.insert_referenced(asset, &location).await.unwrap() {
            eidetic_db::InsertOutcome::Inserted(id) => id,
            eidetic_db::InsertOutcome::Existing(_) => panic!("fixture bytes are unique"),
        };
        let (model_id, _) = eidetic_ml::active_model().unwrap();
        if mime.starts_with("video/") {
            let frame = eidetic_db::NewFrame {
                ts_secs: 5.0,
                vector: vector.to_vec(),
                motion: None,
                sideways: None,
            };
            repo.store_frame_embeddings(id, &[frame], model_id)
                .await
                .unwrap();
        } else {
            repo.store_embedding(id, &vector, model_id).await.unwrap();
        }
        id
    }

    /// With its root mounted, a hit whose file changed since the last rescan
    /// is dropped and counted as changed, a kept hit names the file it is
    /// read from, and a slot whose original is gone from the path it names
    /// is pointed at another present copy, with a note.
    #[tokio::test]
    async fn changed_hits_are_dropped_and_slots_follow_a_present_copy() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let mounted = dir.path().join("photos");
        std::fs::create_dir_all(&mounted).unwrap();
        std::fs::write(mounted.join("edited.jpg"), b"edited photo bytes").unwrap();
        std::fs::write(mounted.join("a.jpg"), b"twin photo bytes").unwrap();
        std::fs::write(mounted.join("b.jpg"), b"twin photo bytes").unwrap();
        let repo = AssetsRepo::new(eidetic_db::connect(&config).await.unwrap());
        let roots = repo.roots();
        let (root, _) = roots
            .upsert_root(
                &std::fs::canonicalize(&mounted).unwrap(),
                eidetic_db::ExcludeChange::Keep,
            )
            .await
            .unwrap();
        let edited = referenced(&repo, &root, "edited.jpg", "image/jpeg", "Goa", [1.0, 0.0]).await;
        let twin = referenced(&repo, &root, "a.jpg", "image/jpeg", "Goa", [0.9, 0.436]).await;
        let (size, mtime_ns) =
            eidetic_core::roots::stamp(&std::fs::metadata(mounted.join("b.jpg")).unwrap());
        roots
            .add_location(
                twin,
                &eidetic_db::NewLocation {
                    root: root.id,
                    rel: "b.jpg".into(),
                    size,
                    mtime_ns,
                },
            )
            .await
            .unwrap();

        // Edited to another length, and one copy deleted, with no rescan.
        std::fs::write(mounted.join("edited.jpg"), b"the photo after an edit").unwrap();
        std::fs::remove_file(mounted.join("a.jpg")).unwrap();

        let (model_id, _) = eidetic_ml::active_model().unwrap();
        let mut gate = OfflineGate::new(&repo).await.unwrap();
        let filters = gate.filters(eidetic_db::SearchFilters::default());
        let hits = gate
            .search(&repo, "", &[1.0, 0.0], model_id, 10, &filters)
            .await
            .unwrap();
        let got: Vec<_> = hits
            .iter()
            .map(|h| (h.id, h.storage_path.clone()))
            .collect();
        assert_eq!(
            got,
            vec![(twin, root.path.join("b.jpg"))],
            "{edited} is dropped"
        );
        let note = gate.note().expect("a note");
        assert!(
            note.contains("1 offline asset(s) left out")
                && note.contains("1 changed since the last rescan"),
            "{note}"
        );

        let mut slots = four().slots;
        slots.truncate(1);
        slots[0].asset = twin;
        slots[0].source = root.path.join("a.jpg");
        let resolved = resolve_originals(&mut slots, &repo).await.unwrap();
        assert_eq!(slots[0].source, root.path.join("b.jpg"));
        assert!(resolved.offline.is_empty(), "{:?}", resolved.offline);
        assert!(
            resolved
                .notes
                .iter()
                .any(|n| n.starts_with("slot 1: its original is now at")),
            "{:?}",
            resolved.notes
        );
    }

    /// A referenced photo without a make has its size read from where its
    /// original is now: from a present copy when the path it was stored at
    /// is gone, and not at all when its file changed since the last rescan.
    #[tokio::test]
    async fn footage_source_reads_referenced_photos_where_they_are_now() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let mounted = dir.path().join("photos");
        std::fs::create_dir_all(&mounted).unwrap();
        let small = image::RgbImage::new(640, 480);
        for f in ["a.png", "b.png"] {
            small.save(mounted.join(f)).unwrap();
        }
        image::RgbImage::new(1600, 1200)
            .save(mounted.join("edited.png"))
            .unwrap();
        let repo = AssetsRepo::new(eidetic_db::connect(&config).await.unwrap());
        let roots = repo.roots();
        let (root, _) = roots
            .upsert_root(
                &std::fs::canonicalize(&mounted).unwrap(),
                eidetic_db::ExcludeChange::Keep,
            )
            .await
            .unwrap();
        let moved = referenced(&repo, &root, "a.png", "image/png", "Goa", [1.0, 0.0]).await;
        let (size, mtime_ns) =
            eidetic_core::roots::stamp(&std::fs::metadata(mounted.join("b.png")).unwrap());
        roots
            .add_location(
                moved,
                &eidetic_db::NewLocation {
                    root: root.id,
                    rel: "b.png".into(),
                    size,
                    mtime_ns,
                },
            )
            .await
            .unwrap();
        let edited = referenced(&repo, &root, "edited.png", "image/png", "Goa", [0.0, 1.0]).await;
        std::fs::remove_file(mounted.join("a.png")).unwrap();
        small.save(mounted.join("edited.png")).unwrap();

        let mut signals = reel::Signals::default();
        load_origins(&repo, &mut signals, [moved, edited])
            .await
            .unwrap();
        let origin = |id| signals.origin(id).map(|v| (v.origin, v.evidence.clone()));
        assert_eq!(
            origin(moved),
            Some((
                reel::Origin::Received,
                eidetic_ingest::origin::Evidence::SmallPicture(480)
            ))
        );
        assert_eq!(
            origin(edited),
            Some((
                reel::Origin::Unknown,
                eidetic_ingest::origin::Evidence::Nothing
            ))
        );
    }

    /// A referenced asset that scores best is planned while its root is
    /// mounted. With the root gone it is never planned or swapped in, the
    /// plan notes how many assets were left out (and so does the error of a
    /// plan left with no footage), and an edit that has to read its footage,
    /// or a render, is refused as offline. A copy asset that also has a
    /// location on the gone root is not offline and is still planned.
    #[tokio::test]
    async fn offline_originals_are_left_out_of_plans_swaps_and_renders() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let ids = library(
            &config,
            &[
                photo_at("c1.jpg", "2025-03-02", "Goa", [0.9, 0.436]),
                photo_at("c2.jpg", "2025-03-15", "Goa", [0.8, 0.6]),
                photo_at("c3.jpg", "2025-03-31", "Goa", [0.6, 0.8]),
            ],
        )
        .await;
        let mounted = dir.path().join("photos");
        std::fs::create_dir_all(&mounted).unwrap();
        std::fs::write(mounted.join("best.jpg"), b"best photo bytes").unwrap();
        std::fs::write(mounted.join("clip.mp4"), b"clip bytes").unwrap();
        std::fs::write(mounted.join("twin.jpg"), b"twin bytes").unwrap();
        let repo = AssetsRepo::new(eidetic_db::connect(&config).await.unwrap());
        let roots = repo.roots();
        let (root, _) = roots
            .upsert_root(
                &std::fs::canonicalize(&mounted).unwrap(),
                eidetic_db::ExcludeChange::Keep,
            )
            .await
            .unwrap();
        let best = referenced(&repo, &root, "best.jpg", "image/jpeg", "Hampi", [1.0, 0.0]).await;
        let clip = referenced(&repo, &root, "clip.mp4", "video/mp4", "Hampi", [0.0, 1.0]).await;
        // The copy asset c1 also has its bytes on the root.
        let (size, mtime_ns) =
            eidetic_core::roots::stamp(&std::fs::metadata(mounted.join("twin.jpg")).unwrap());
        roots
            .add_location(
                ids[0],
                &eidetic_db::NewLocation {
                    root: root.id,
                    rel: "twin.jpg".into(),
                    size,
                    mtime_ns,
                },
            )
            .await
            .unwrap();
        let embed = fixed_embedder([1.0, 0.0]);
        let plan = |scope: Scope| {
            let (s, config, embed) = (spec(dir.path(), scope, None, 9.0), &config, &embed);
            async move { plan_projects(&s, config, embed).await }
        };

        let planned = plan(Scope::default()).await.unwrap();
        assert_eq!(planned[0].0.slots[0].asset, best, "mounted, it ranks first");
        assert!(
            planned[0].1.iter().all(|n| !n.contains("offline")),
            "{:?}",
            planned[0].1
        );

        std::fs::rename(&mounted, dir.path().join("unplugged")).unwrap();
        let offline_ids = roots
            .offline_ids(&roots.snapshot().await.unwrap())
            .await
            .unwrap();
        assert_eq!(offline_ids, [best, clip].into_iter().collect());

        let planned = plan(Scope::default()).await.unwrap();
        let (p, notes) = &planned[0];
        assert!(!assets(p).contains(&best), "{:?}", assets(p));
        assert!(
            assets(p).contains(&ids[0]),
            "the copy asset is still planned"
        );
        assert!(
            notes
                .iter()
                .any(|n| n.contains("2 offline asset(s) left out")
                    && n.contains(&root.path.display().to_string())),
            "{notes:?}"
        );

        // Only offline assets are in this scope: the plan has no footage,
        // and its error says why.
        let hampi = Scope {
            place: Some("Hampi".into()),
            ..Scope::default()
        };
        let err = plan(hampi).await.unwrap_err();
        let err = format!("{err:#}");
        assert!(err.contains("nothing in the library matches"), "{err}");
        assert!(err.contains("2 offline asset(s) left out"), "{err}");

        // A swap never brings an offline asset in.
        let mut swapped = four();
        swapped.slots.truncate(2);
        swapped.slots[0].asset = ids[1];
        swapped.slots[1].asset = ids[2];
        let ops: Vec<EditOp> =
            serde_json::from_value(serde_json::json!([{"op": "swap", "slot": 1, "query": "x"}]))
                .unwrap();
        apply_ops(&mut swapped, &ops, &config, &embed)
            .await
            .unwrap();
        assert_eq!(swapped.slots[0].asset, ids[0], "{:?}", assets(&swapped));

        // Retiming an offline video has to measure it: refused, unchanged.
        let mut cut = four();
        cut.slots.truncate(2);
        cut.slots[0].asset = clip;
        cut.slots[0].kind = SlotKind::Video;
        cut.slots[0].source = root.path.join("clip.mp4");
        cut.slots[1].asset = ids[1];
        let ops: Vec<EditOp> =
            serde_json::from_value(serde_json::json!([{"op": "retime", "slot": 1, "secs": 1.5}]))
                .unwrap();
        let err = apply_ops(&mut cut, &ops, &config, &no_model())
            .await
            .unwrap_err();
        assert_eq!(cut.slots[0].duration, 2.0, "a refused edit changes nothing");
        let err = format!("{err:#}");
        assert!(err.contains("offline:"), "{err}");
        assert!(err.contains(&root.path.display().to_string()), "{err}");

        // An edit that does not read it keeps the slot, with a note.
        let ops: Vec<EditOp> =
            serde_json::from_value(serde_json::json!([{"op": "pin", "slot": 1}])).unwrap();
        let notes = apply_ops(&mut cut, &ops, &config, &no_model())
            .await
            .unwrap();
        assert!(
            notes.iter().any(|n| n.contains("slot 1: offline:")),
            "{notes:?}"
        );
        assert_eq!(cut.slots[0].asset, clip);

        // An offline photo slot that still names its medium thumbnail keeps
        // it: its stored path cannot be read.
        let hash =
            eidetic_ingest::hash_file(&dir.path().join("unplugged").join("best.jpg")).unwrap();
        let thumb = eidetic_ingest::thumbnail::thumbnail_path(
            &config.paths.library_dir,
            &hash,
            eidetic_ingest::thumbnail::ThumbSize::Medium,
        );
        let mut old = four();
        old.slots.truncate(2);
        old.slots[0].asset = best;
        old.slots[0].source = thumb.clone();
        old.slots[1].asset = ids[1];
        let notes = apply_ops(&mut old, &ops, &config, &no_model())
            .await
            .unwrap();
        assert_eq!(old.slots[0].source, thumb, "{notes:?}");
        assert!(
            notes.iter().any(|n| n.contains("slot 1: offline:")),
            "{notes:?}"
        );
        assert!(
            notes
                .iter()
                .all(|n| !n.contains("renders from its original")),
            "{notes:?}"
        );

        // An exact swap that names an offline clip is refused, unchanged.
        let ops: Vec<EditOp> = serde_json::from_value(serde_json::json!([
            {"op": "swap", "slot": 2, "asset": best.to_string()}
        ]))
        .unwrap();
        let err = apply_ops(&mut cut, &ops, &config, &no_model())
            .await
            .unwrap_err();
        let err = format!("{err:#}");
        assert!(err.contains("swap 2:") && err.contains("offline:"), "{err}");
        assert_eq!(cut.slots[1].asset, ids[1], "a refused swap changes nothing");

        // A render is refused before anything is read.
        let err = render_project(
            &cut,
            &cut.render_target(false),
            &config.paths,
            &repo,
            reel::Engine::Ffmpeg,
        )
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("slot 1: offline:"), "{err:#}");
    }
}
