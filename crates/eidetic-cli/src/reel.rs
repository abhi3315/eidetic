//! Prompt-driven reel generation (the goals.md stretch goal; ADR-0011).
//!
//! A reel is a consumer of data the library already has: `search_similar`
//! ranks photos and video *moments* (frame timestamps), and ffmpeg cuts the
//! winners into one mp4. Nothing here talks to a model — the prompt was
//! embedded once by the caller.
//!
//! The cut list is a `Vec<Slot>`: a serializable slot per shot, persisted
//! as a reel project file (goals-v0.8.md phase 0) so follow-up edits and
//! agents mutate slots instead of regenerating from scratch.
//!
//! Rendering strategy is deliberately boring: every selected segment is
//! normalised to the same codec/size/fps in its own ffmpeg run, then joined
//! losslessly with the concat demuxer. One subprocess per segment beats one
//! giant filter graph on debuggability, and hard cuts beat xfade on
//! robustness (a failed segment names its source file).

use anyhow::{Context, Result, bail};
use eidetic_core::AssetId;
use eidetic_core::screen::Screen;
use eidetic_db::SearchResult;
use eidetic_ingest::beats::BeatGrid;
pub use eidetic_ingest::origin::{Origin, Verdict as OriginVerdict};
pub use eidetic_ingest::sharpness::Clipped;
use eidetic_ingest::sharpness::FrameQuality;
use eidetic_ingest::subprocess::{self, Budget};
use eidetic_ml::matte::PersonMatte;
use eidetic_render::effects::text_behind::{self, FrameBand};
use eidetic_render::effects::{
    Effect, EffectUse, SubjectPopParams, TextBehindParams, freeze_title, subject_pop,
};
use eidetic_render::{compose, engine};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// How much of a video is cut around the best-matching frame: 1.5s of lead-in
/// so the moment doesn't open the clip cold, 4s total.
const VIDEO_LEAD_SECS: f64 = 1.5;
const VIDEO_CLIP_SECS: f64 = 4.0;
/// Photos hold for 3s with a slow Ken Burns push-in.
const PHOTO_CLIP_SECS: f64 = 3.0;
/// The longest joint a transition may last; project validation uses it too.
pub const MAX_TRANSITION_SECS: f64 = 3.0;
/// A hit scoring below this fraction of the best hit is padding, not content.
const RELATIVE_SCORE_FLOOR: f64 = 0.35;
/// Default Laplacian-variance floor for the sharpness gate. Calibrated on
/// real media at 640px: heavy blur lands under ~10, soft-but-usable photos
/// (LFW crowd shots) around 20-70, sharp frames in the hundreds. 12 rejects
/// clear junk without punishing soft content.
pub const MIN_SHARPNESS: f64 = 12.0;

/// The quality of this hit's matched visual: the photo's thumbnail (the
/// gate is calibrated at that size), or the video frame at the matched
/// moment. None when it cannot be measured (no ffmpeg, undecodable).
fn measure_hit(r: &SearchResult, library_dir: &Path) -> Option<FrameQuality> {
    match r.frame_ts {
        Some(ts) => eidetic_ingest::sharpness::video_quality(&r.storage_path, ts)
            .ok()
            .flatten(),
        None => eidetic_ingest::sharpness::image_quality(&photo_thumbnail(r, library_dir)).ok(),
    }
}

/// Whether `q` clears the sharpness `floor`, saying so on stderr when it
/// does not. Unmeasurable counts as sharp — the gate exists to catch
/// definite junk, not to veto on doubt.
fn passes_floor(r: &SearchResult, q: Option<&FrameQuality>, floor: f64) -> bool {
    match q {
        Some(q) if q.sharpness < floor => {
            eprintln!(
                "sharpness gate: dropped {} ({:.1} < {floor:.1})",
                r.storage_path.display(),
                q.sharpness
            );
            false
        }
        _ => true,
    }
}

/// [`quality_pass`] for one hit: whether its matched visual clears the
/// sharpness `floor`, and how its frame is clipped, if it is.
pub fn screen_hit(r: &SearchResult, library_dir: &Path, floor: f64) -> (bool, Option<Clipped>) {
    let q = measure_hit(r, library_dir);
    (
        passes_floor(r, q.as_ref(), floor),
        q.and_then(|q| q.exposure.clipped()),
    )
}

/// The quality floor over a plan's candidates, one decode per hit: the hits
/// of `results` that clear the sharpness `floor`, in their order, and those
/// kept hits whose frame is clipped to black or white
/// ([`eidetic_ingest::sharpness::Exposure::clipped`]), which the planner
/// then defers. A frame that cannot be measured is kept and never clipped.
/// Each check decodes a frame (an ffmpeg run for video moments), and a plan
/// checks its whole [`candidate_pool`], so the checks run on all cores.
pub fn quality_pass(
    results: &[SearchResult],
    library_dir: &Path,
    floor: f64,
) -> (Vec<SearchResult>, Vec<(MomentRef, Clipped)>) {
    let workers = std::thread::available_parallelism().map_or(4, |n| n.get());
    let chunk = results.len().div_ceil(workers).max(1);
    let measured: Vec<Option<FrameQuality>> = std::thread::scope(|scope| {
        let handles: Vec<_> = results
            .chunks(chunk)
            .map(|part| {
                scope.spawn(move || {
                    part.iter()
                        .map(|r| measure_hit(r, library_dir))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().unwrap_or_else(|e| std::panic::resume_unwind(e)))
            .collect()
    });
    let mut kept = Vec::new();
    let mut clipped = Vec::new();
    for (r, q) in results.iter().zip(&measured) {
        if !passes_floor(r, q.as_ref(), floor) {
            continue;
        }
        if let Some(e) = q.as_ref().map(|q| q.exposure)
            && let Some(c) = e.clipped()
        {
            eprintln!(
                "exposure: deferred {} ({}: {:.0}% near black, {:.0}% near white, {:.2}% lit)",
                r.storage_path.display(),
                match c {
                    Clipped::Dark => "dark",
                    Clipped::Blown => "blown out",
                },
                e.black * 100.0,
                e.white * 100.0,
                e.lit * 100.0
            );
            clipped.push((MomentRef::of_hit(r), c));
        }
        kept.push(r.clone());
    }
    (kept, clipped)
}

/// One slot of the cut list — the unit `reel edit` (and later an agent)
/// inspects and mutates, so it carries identity (`asset`) and provenance
/// (`score`) alongside what ffmpeg needs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Slot {
    /// The library asset this slot cuts from.
    pub asset: AssetId,
    /// The original in the library. Videos are read from it as they are;
    /// photos are decoded by the render at the size it needs (see
    /// [`slot_input`]).
    pub source: PathBuf,
    pub kind: SlotKind,
    /// In-point in the source, seconds. Always 0 for photos.
    #[serde(default)]
    pub start: f64,
    /// Seconds this slot holds on the timeline.
    pub duration: f64,
    /// Horizontal face centre (0..1 of source width) steering the video
    /// cover-crop window. None = centred.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus_x: Option<f64>,
    /// Clockwise quarter turns (0, 90, 180 or 270 degrees) the render
    /// applies on top of what the source shows upright — for footage whose
    /// *content* is sideways although its metadata is not (a phone recording
    /// with orientation lock on). Set with `reel edit --rotate`; a swap to
    /// other footage resets it, a slip (moving only the in-point) keeps it.
    #[serde(default, skip_serializing_if = "is_unrotated")]
    pub rotate: u16,
    /// What sideways detection said about this video's content when it was
    /// planned or swapped in (see [`SidewaysNote`]); None = nothing, or
    /// never checked. Cleared once the slot is turned by hand.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sideways: Option<SidewaysNote>,
    /// The search score that put the asset here; 0 when placed by hand.
    #[serde(default)]
    pub score: f32,
    /// Pinned slots refuse `--swap` and `--drop`: this shot stays.
    #[serde(default)]
    pub pinned: bool,
    /// How this slot joins the previous one; the first slot's value is
    /// ignored.
    #[serde(default)]
    pub transition_in: Transition,
    /// Measured pixel motion (0..1) at the moment this video slot was cut
    /// around. Always None for photos; None for a video means "not
    /// measured" (embedded before motion scoring, or a project file from
    /// before it), never "still".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub motion: Option<f32>,
    /// Dimensions and metadata rotation of what the render reads. None =
    /// not probed (older project file, or unreadable source).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub geometry: Option<Geometry>,
    /// Other slots of the cut list that repeat this shot: the same footage
    /// (same photo, or the same sampled moment of the same video), or a
    /// stored embedding within the model's near-duplicate threshold ([`eidetic_ml::Similarity`]). `Some(vec![])` =
    /// checked, nothing repeats; None = never checked (older project file,
    /// or no embedding from the active model and no identical footage).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub near_duplicates: Option<Vec<SlotRef>>,
    /// The asset's original filename, naming the slot's clip to people (the
    /// cut list, edit messages, OTIO clip names); never used to read the
    /// file, whose source is named by its hash. None = not looked up yet (an
    /// older project file).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    /// Whose footage this is (the footage source, see
    /// `docs/footage-source.md`), as the rule judged it when the slot was
    /// planned or last annotated. None = never judged (an older project
    /// file). An annotation: the render ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<OriginNote>,
    /// The planned or query-swapped-in moment's frame was clipped to black
    /// or white when it was measured. None = not clipped, or not measured (a
    /// voiceover slot, an exact swap or slip, or a plan run with the quality
    /// gate off). An annotation: the render ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exposure: Option<Clipped>,
    /// The local screen's score and flags for the asset (`eidetic screen`,
    /// docs/screen.md), as stored when the slot was planned or last
    /// annotated; never the model's reason, so a project file, an OTIO
    /// export or an MCP reply carries none. None = not screened. An
    /// annotation: the render ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen: Option<Screen>,
}

/// A slot's footage source and the evidence it rests on, in words.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OriginNote {
    pub origin: Origin,
    pub evidence: String,
}

impl From<&OriginVerdict> for OriginNote {
    fn from(v: &OriginVerdict) -> Self {
        OriginNote {
            origin: v.origin,
            evidence: v.evidence.to_string(),
        }
    }
}

/// Orientation detection's finding for a video slot (eidetic-ml
/// orientation): its content looked like it lies on its side (`turn_cw` 90
/// or 270) or is upside down (180), and `turn_cw` stands it upright. `applied` = the evidence was strong enough that the planner set
/// [`Slot::rotate`] to it; otherwise it is only a hint to check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SidewaysNote {
    pub turn_cw: u16,
    pub applied: bool,
}

fn is_unrotated(deg: &u16) -> bool {
    *deg == 0
}

/// A clockwise rotation in degrees as a slot stores it: any multiple of 90
/// (negative = counter-clockwise), normalised to 0, 90, 180 or 270.
pub fn parse_rotation(degrees: i64) -> Result<u16> {
    anyhow::ensure!(
        degrees % 90 == 0,
        "rotation {degrees} is not a quarter turn; use 0, 90, 180, 270 or -90"
    );
    Ok(degrees.rem_euclid(360) as u16)
}

/// The ffmpeg filters that turn a frame `deg` degrees clockwise, with a
/// trailing comma so they prefix a chain; empty for no rotation.
fn rotation_prefix(deg: u16) -> &'static str {
    match deg {
        90 => "transpose=clock,",
        180 => "hflip,vflip,",
        270 => "transpose=cclock,",
        _ => "",
    }
}

/// One colour grade over every shot of a reel, so clips from different
/// phones and cameras read as one piece. Core ffmpeg filters only (eq,
/// colorbalance, curves, hue), applied after the framing; deliberately mild.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Look {
    /// No grade: the footage as shot.
    #[default]
    Natural,
    /// A little more contrast and colour.
    Vivid,
    /// Warmer whites, a touch more colour: sunsets, skin, golden hour.
    Warm,
    /// Cooler, bluer: water, snow, overcast hills.
    Cool,
    /// Lifted blacks, softened highlights, muted colour.
    Film,
    /// Black and white with a little extra contrast.
    Mono,
}

impl Look {
    pub const NAMES: &'static str = "natural, vivid, warm, cool, film, mono";

    pub fn parse(s: &str) -> Result<Look> {
        serde_json::from_value(serde_json::Value::String(s.to_string()))
            .map_err(|_| anyhow::anyhow!("unknown look {s:?}; valid: {}", Look::NAMES))
    }

    /// The ffmpeg filters for this look, or None for natural.
    pub fn filter(self) -> Option<&'static str> {
        match self {
            Look::Natural => None,
            Look::Vivid => Some("eq=contrast=1.06:saturation=1.25"),
            Look::Warm => Some("colorbalance=rs=0.06:bs=-0.06:rm=0.04:bm=-0.04,eq=saturation=1.08"),
            Look::Cool => Some("colorbalance=rs=-0.05:bs=0.06:rm=-0.03:bm=0.04"),
            Look::Film => Some("eq=contrast=1.08:saturation=0.82,curves=all='0/0.06 1/0.94'"),
            Look::Mono => Some("hue=s=0,eq=contrast=1.1"),
        }
    }

    pub fn is_natural(&self) -> bool {
        *self == Look::Natural
    }
}

/// Which renderer turns a project into its mp4. The project file does not
/// record it: every engine renders the same cut, and only the effects
/// engine draws effects.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Engine {
    /// The effects engine for a project with effects, else ffmpeg.
    #[default]
    Auto,
    /// ffmpeg's concat and xfade join.
    Ffmpeg,
    /// The optional HyperFrames effects engine (`eidetic engine install`).
    Hyperframes,
}

impl Engine {
    pub const NAMES: &'static str = "auto, ffmpeg, hyperframes";

    pub fn parse(s: &str) -> Result<Engine> {
        serde_json::from_value(serde_json::Value::String(s.to_string()))
            .map_err(|_| anyhow::anyhow!("unknown engine {s:?}; valid: {}", Engine::NAMES))
    }

    /// The engine that renders a project with `effects`: `auto` picks the
    /// effects engine when there are any, and `ffmpeg`, which cannot draw
    /// them, is refused naming them.
    pub fn resolve(self, effects: &[EffectUse]) -> Result<Engine> {
        match self {
            Engine::Auto if effects.is_empty() => Ok(Engine::Ffmpeg),
            Engine::Auto => Ok(Engine::Hyperframes),
            Engine::Ffmpeg if !effects.is_empty() => {
                let names: Vec<String> = effects
                    .iter()
                    .enumerate()
                    .map(|(k, u)| u.name(k + 1))
                    .collect();
                bail!(
                    "this project has effects only the effects engine draws ({}); render with \
                     --engine auto or hyperframes (engine: \"auto\" over MCP) once `eidetic \
                     engine install` has run, or remove the effects",
                    names.join(", ")
                )
            }
            engine => Ok(engine),
        }
    }

    /// Fail, naming `eidetic engine install`, when this engine needs the
    /// effects engine and it is not installed under `cache_dir`.
    pub fn check_installed(self, cache_dir: &Path) -> Result<()> {
        if self == Engine::Hyperframes {
            engine::require_installed(&engine::engine_dir(cache_dir))?;
        }
        Ok(())
    }
}

/// Names a slot independently of its position, so annotations survive
/// reorders and drops: the asset plus the in-point it is cut from.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SlotRef {
    pub asset: AssetId,
    pub start: f64,
}

impl SlotRef {
    fn of(slot: &Slot) -> SlotRef {
        SlotRef {
            asset: slot.asset,
            start: slot.start,
        }
    }

    fn names(&self, slot: &Slot) -> bool {
        self.asset == slot.asset && (self.start - slot.start).abs() < 1e-6
    }
}

/// What container metadata says about a slot's picture. Metadata only: it
/// can warn that a rotation will NOT be applied, but a zero rotation is no
/// proof the pixels are upright (a phone with orientation lock records
/// sideways content at rotation 0). Only looking at a frame settles that.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Geometry {
    /// Pixel size of the picture the render reads: display size for videos
    /// (i.e. after rotation), the upright picture the render decodes for
    /// photos.
    pub width: u32,
    pub height: u32,
    /// Clockwise rotation the source's metadata asks for (EXIF Orientation
    /// or the video displaymatrix): 0, 90, 180 or 270. None = none found.
    pub rotation_cw: Option<u16>,
    /// Whether the render applies that rotation: photos are decoded
    /// upright and ffmpeg autorotates video. False (recorded by older
    /// versions for a photo rendered from its original as ffmpeg read it)
    /// means the shot may come out sideways.
    pub rotation_applied: bool,
}

impl Geometry {
    /// Metadata asks for a rotation the render will not perform.
    pub fn may_render_sideways(&self) -> bool {
        !self.rotation_applied && self.rotation_cw.is_some_and(|r| r % 180 != 0)
    }
}

/// How much a hot-section span values motion relative to semantic score.
/// Scores are normalised to the pool's best hit (1.0) and motion to the
/// pool's measured range, so the most-moving measured clip gains up to
/// this much over a still of equal score.
pub const MOTION_WEIGHT: f64 = 0.3;

/// Which moment of the library a candidate or slot shows: the asset plus,
/// for videos, the time asked about (a hit's matched frame, a slot's
/// midpoint). Signals are keyed by this, never by asset alone — two slots
/// of one video can show different scenes with different motion.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MomentRef {
    pub asset: AssetId,
    pub at: Option<f64>,
}

impl MomentRef {
    pub fn of_hit(r: &SearchResult) -> MomentRef {
        MomentRef {
            asset: r.id,
            at: r.frame_ts,
        }
    }

    pub fn of_slot(s: &Slot) -> MomentRef {
        MomentRef {
            asset: s.asset,
            at: (s.kind == SlotKind::Video).then_some(s.start + s.duration / 2.0),
        }
    }

    pub fn key(self) -> (AssetId, Option<u64>) {
        (self.asset, self.at.map(f64::to_bits))
    }
}

/// One moment's stored signals, as the planner sees it.
#[derive(Debug, Clone, Default)]
pub struct Moment {
    /// The sampled frame the signals were read from (videos); None for
    /// photos, or a video with no stored frames.
    pub frame: Option<f64>,
    /// Embedding from the active model; None = nothing comparable.
    pub embedding: Option<Vec<f32>>,
    /// Measured motion; None for photos and unmeasured moments.
    pub motion: Option<f32>,
}

/// Plan-time quality signals per [`MomentRef`], plus each asset's
/// orientation and framing verdicts. Empty = no signals, and every planner then behaves
/// exactly as it did before signals existed.
#[derive(Debug)]
pub struct Signals {
    moments: HashMap<(AssetId, Option<u64>), Moment>,
    /// The model's thresholds; repeats read the near-duplicate ones.
    thresholds: eidetic_ml::Similarity,
    /// Orientation verdicts per asset (absent = upright or unscored); a
    /// hint, not confident enough to turn, puts the asset in doubt and
    /// choosers defer it. Only assets that could be judged but have no
    /// stored scores are in `unscored`.
    verdicts: HashMap<AssetId, eidetic_ml::orientation::Verdict>,
    unscored: std::collections::HashSet<AssetId>,
    /// Assets that would not fill the reel's frame (see
    /// [`Signals::judge_fill`]); absent = fills, or its size is unknown.
    misfits: std::collections::HashSet<AssetId>,
    /// Footage-source verdicts per asset; absent = not judged.
    origins: HashMap<AssetId, OriginVerdict>,
    /// Candidate moments whose frame the plan measured as clipped; absent =
    /// fine, or not measured.
    clipped: HashMap<(AssetId, Option<u64>), Clipped>,
    /// The local screen's verdicts (score and flags, `eidetic screen`) per
    /// asset; absent = never screened, planned as if the screen did not
    /// exist.
    screens: HashMap<AssetId, Screen>,
}

/// Tests only: production code always says which model it compares.
#[cfg(test)]
impl Default for Signals {
    fn default() -> Self {
        Signals::for_model("")
    }
}

impl Signals {
    /// No signals yet, compared at `model_id`'s near-duplicate threshold.
    pub fn for_model(model_id: &str) -> Self {
        Signals {
            moments: HashMap::new(),
            thresholds: eidetic_ml::similarity(model_id),
            verdicts: HashMap::new(),
            unscored: std::collections::HashSet::new(),
            misfits: std::collections::HashSet::new(),
            origins: HashMap::new(),
            clipped: HashMap::new(),
            screens: HashMap::new(),
        }
    }

    /// Record `asset`'s screen verdict.
    pub fn set_screen(&mut self, asset: AssetId, s: Screen) {
        self.screens.insert(asset, s);
    }

    pub fn screen(&self, asset: AssetId) -> Option<&Screen> {
        self.screens.get(&asset)
    }

    /// Flagged junk, scored low, or private by the screen
    /// ([`Screen::is_marked`]): choosers place it after every other unused
    /// shot (see [`pick`]). A private asset is kept out of search-driven
    /// pools altogether; one that reaches a pool anyway still comes last.
    pub fn is_screened_down(&self, asset: AssetId) -> bool {
        self.screen(asset).is_some_and(Screen::is_marked)
    }

    /// Record `asset`'s footage-source verdict.
    pub fn set_origin(&mut self, asset: AssetId, v: OriginVerdict) {
        self.origins.insert(asset, v);
    }

    pub fn origin(&self, asset: AssetId) -> Option<&OriginVerdict> {
        self.origins.get(&asset)
    }

    /// Someone else's footage (a messenger forward, a download, an app
    /// export), which choosers defer (see [`pick`]).
    pub fn is_received(&self, asset: AssetId) -> bool {
        self.origin(asset)
            .is_some_and(|v| v.origin == Origin::Received)
    }

    /// Record that the frame of candidate moment `at` was measured clipped.
    pub fn set_clipped(&mut self, at: MomentRef, c: Clipped) {
        self.clipped.insert(at.key(), c);
    }

    /// How the frame of candidate moment `at` was clipped, if it was;
    /// choosers defer such a moment (see [`pick`]).
    pub fn clipped(&self, at: MomentRef) -> Option<Clipped> {
        self.clipped.get(&at.key()).copied()
    }

    pub fn insert(&mut self, at: MomentRef, moment: Moment) {
        self.moments.insert(at.key(), moment);
    }

    /// Record `asset`'s orientation verdict.
    pub fn set_verdict(&mut self, asset: AssetId, v: eidetic_ml::orientation::Verdict) {
        self.verdicts.insert(asset, v);
    }

    /// Record that `asset` could be judged but has no stored scores.
    pub fn set_unscored(&mut self, asset: AssetId) {
        self.unscored.insert(asset);
    }

    pub fn verdict(&self, asset: AssetId) -> Option<eidetic_ml::orientation::Verdict> {
        self.verdicts.get(&asset).copied()
    }

    pub fn is_unscored(&self, asset: AssetId) -> bool {
        self.unscored.contains(&asset)
    }

    /// Flagged as maybe sideways or upside down, not confidently enough to
    /// turn: it may render on its side, so choosers defer it (see [`pick`]).
    /// Deferred, not excluded, and not always sideways: on the trip library under
    /// so400m, 22 photos are in doubt, about 16 of them sideways and 6
    /// upright pets or shots from above, which a "dog" reel would then pick
    /// after surer candidates; under base, 4 clips, 1 of them upright.
    pub fn is_doubtful(&self, asset: AssetId) -> bool {
        self.verdict(asset).is_some_and(|v| !v.confident)
    }

    /// Would render letterboxed or pillarboxed: its picture's orientation
    /// differs from the frame's and the slot it would become is fitted
    /// inside (blur or pad), not cover-cropped. Choosers defer it (see
    /// [`pick`]).
    pub fn is_misfit(&self, asset: AssetId) -> bool {
        self.misfits.contains(&asset)
    }

    /// Mark the `hits` that would not fill a `frame` reel under `fit`.
    /// `sizes` are the pictures the render reads (display size for videos,
    /// the upright thumbnail for photos), before the planner's turn: a
    /// confident orientation verdict already recorded here turns them as
    /// [`Slot::rotate`] will, a doubtful hint does not. `focus` is the face
    /// data the planner frames slots with, as [`fill_span`] does (sectioned
    /// and beat-synced plans), or None for [`plan`], which ignores it. An
    /// unknown size counts as filling: deferral needs evidence.
    pub fn judge_fill(
        &mut self,
        hits: &[SearchResult],
        sizes: &HashMap<AssetId, (u32, u32)>,
        fit: Fit,
        frame: (u32, u32),
        focus: Option<&HashMap<AssetId, f64>>,
    ) {
        for r in hits {
            let Some(&size) = sizes.get(&r.id) else {
                continue;
            };
            // Framing reads only the slot's kind and face data, never its
            // source or timing.
            let slot = match focus {
                Some(focus) => fill_span(r, 1.0, &HashMap::new(), focus),
                None => plain_slot(r, &HashMap::new()),
            };
            let turn = self
                .verdict(r.id)
                .filter(|v| v.confident)
                .map_or(0, |v| v.turn_cw);
            if !fills(slot_fit(&slot, fit), size, turn, frame) {
                self.misfits.insert(r.id);
            }
        }
    }

    pub fn get(&self, at: MomentRef) -> Option<&Moment> {
        self.moments.get(&at.key())
    }

    /// Cosine of two moments' stored embeddings, when both are known,
    /// same-width and finite (the loader already dropped other models).
    pub fn similarity(&self, a: MomentRef, b: MomentRef) -> Option<f32> {
        let va = self.get(a)?.embedding.as_ref()?;
        let vb = self.get(b)?.embedding.as_ref()?;
        if va.len() != vb.len() || va.is_empty() {
            return None;
        }
        let dot: f32 = va.iter().zip(vb).map(|(x, y)| x * y).sum();
        let norm = |v: &[f32]| v.iter().map(|x| x * x).sum::<f32>().sqrt();
        let cos = dot / (norm(va) * norm(vb));
        cos.is_finite().then_some(cos)
    }

    /// The same footage: one photo twice, or one video at the same sampled
    /// frame (the query time when no frames are stored). Needs no
    /// embedding, so it holds even for unembedded or other-model assets.
    pub fn same_footage(&self, a: MomentRef, b: MomentRef) -> bool {
        if a.asset != b.asset {
            return false;
        }
        match (a.at, b.at) {
            (Some(x), Some(y)) => {
                let frame = |r: MomentRef, t: f64| self.get(r).and_then(|m| m.frame).unwrap_or(t);
                (frame(a, x) - frame(b, y)).abs() < 1e-6
            }
            _ => true,
        }
    }

    /// Would `b` read as a repeat of `a` on screen?
    pub fn repeats(&self, a: MomentRef, b: MomentRef) -> bool {
        let floor = if a.at.is_none() && b.at.is_none() {
            self.thresholds.near_duplicate_photos
        } else {
            self.thresholds.near_duplicate_frames
        };
        self.same_footage(a, b) || self.similarity(a, b).is_some_and(|s| s >= floor)
    }

    pub fn repeats_any(&self, a: MomentRef, others: &[MomentRef]) -> bool {
        others.iter().any(|&b| self.repeats(a, b))
    }

    fn motion(&self, at: MomentRef) -> Option<f32> {
        self.get(at).and_then(|m| m.motion)
    }
}

/// Stamp stored signals onto a cut list: motion on video slots (from each
/// slot's own moment), every slot's footage source when it was judged, and
/// every slot's repeats among the others. A slot with no comparable
/// embedding and no identical footage elsewhere is marked unchecked (None)
/// rather than "no repeats".
pub fn annotate(slots: &mut [Slot], signals: &Signals) {
    let refs: Vec<MomentRef> = slots.iter().map(MomentRef::of_slot).collect();
    let names: Vec<SlotRef> = slots.iter().map(SlotRef::of).collect();
    for (i, slot) in slots.iter_mut().enumerate() {
        if slot.kind == SlotKind::Video {
            slot.motion = signals.motion(refs[i]);
        }
        if let Some(v) = signals.origin(slot.asset) {
            slot.origin = Some(v.into());
        }
        // Always assigned, so a slot whose asset was screened again under
        // another verdict shows the new one.
        slot.screen = signals.screen(slot.asset).cloned();
        let repeats: Vec<SlotRef> = (0..refs.len())
            .filter(|&j| j != i && signals.repeats(refs[i], refs[j]))
            .map(|j| names[j])
            .collect();
        let comparable = signals.get(refs[i]).is_some_and(|m| m.embedding.is_some());
        slot.near_duplicates = (comparable || !repeats.is_empty()).then_some(repeats);
    }
}

/// 1-based positions of `slots[i]`'s repeats in the current order; None
/// when the slot was never checked.
pub fn similar_to(slots: &[Slot], i: usize) -> Option<Vec<usize>> {
    let dups = slots[i].near_duplicates.as_ref()?;
    Some(
        slots
            .iter()
            .enumerate()
            .filter(|(j, s)| *j != i && dups.iter().any(|d| d.names(s)))
            .map(|(j, _)| j + 1)
            .collect(),
    )
}

/// Probe what the render will read for `slot`: video display size and
/// displaymatrix rotation via ffprobe; a photo's upright size from its
/// header and its rotation from its EXIF. Metadata only — see [`Geometry`].
pub fn probe_geometry(slot: &Slot) -> Option<Geometry> {
    match slot.kind {
        SlotKind::Video => {
            let p = eidetic_ingest::video::probe(&slot.source).ok().flatten()?;
            Some(Geometry {
                width: u32::try_from(p.width?).ok()?,
                height: u32::try_from(p.height?).ok()?,
                rotation_cw: p.rotation_cw,
                rotation_applied: true,
            })
        }
        SlotKind::Photo | SlotKind::PhotoScenic => {
            let (width, height) =
                eidetic_ingest::thumbnail::upright_dimensions(&slot.source).ok()?;
            let rotation_cw = eidetic_core::exif::read_orientation(&slot.source).map(|o| match o {
                3 | 4 => 180,
                5 | 6 => 90,
                7 | 8 => 270,
                _ => 0,
            });
            Some(Geometry {
                width,
                height,
                rotation_cw,
                // Every photo is decoded upright by the render.
                rotation_applied: true,
            })
        }
    }
}

/// The ffmpeg treatment for a slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlotKind {
    /// A clip cut from a video: cover-crop (focus-steered when faces are
    /// known) or pad/blur per the frame style.
    Video,
    /// A photo held with a slow Ken Burns push-in.
    Photo,
    /// A photo fitted intact over a blurred cover of itself — panoramas
    /// and faceless landscapes.
    PhotoScenic,
}

/// The joint between a slot and its predecessor — the curated transition
/// vocabulary (goals-v0.8.md phase 0.5). Overlap transitions (everything
/// but Cut and Flash) consume media the outgoing clip supplies by
/// extending past its out-point; render clamps to what actually exists
/// there and falls back to a cut when almost none does.
///
/// The auto rules stay austere: hard cut on beats, crossfade across
/// section changes, dip-to-black never mid-reel (the render fades the tail
/// out instead). Slide, whip and flash exist for explicit direction — a
/// human's `--transition`, a recipe, or an agent with an opinion.
///
/// A flash is a cut, not a cut with an option: a cut is stored as plain
/// `"cut"`, and every hard-cut rule asks [`Transition::is_cut`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Transition {
    #[default]
    Cut,
    /// A dissolve — the section-change softener.
    Crossfade { secs: f64 },
    /// Fade to black, then in from black. Heavy punctuation.
    DipToBlack { secs: f64 },
    /// The incoming shot slides in over the outgoing one.
    Slide { secs: f64 },
    /// A fast slide the eye reads as a whip pan.
    Whip { secs: f64 },
    /// A hard cut under a white flash that peaks at the cut at `strength`
    /// (0.1-1.0) and fades out over `fade` seconds (0.1-0.6). Needs no
    /// overlap.
    Flash { strength: f64, fade: f64 },
}

impl Transition {
    /// Overlap seconds this joint needs (0 for a hard cut or a flash).
    pub fn secs(self) -> f64 {
        match self {
            Transition::Cut | Transition::Flash { .. } => 0.0,
            Transition::Crossfade { secs }
            | Transition::DipToBlack { secs }
            | Transition::Slide { secs }
            | Transition::Whip { secs } => secs,
        }
    }

    /// Whether the joint is a hard cut: a cut, or a flash over one.
    pub fn is_cut(self) -> bool {
        matches!(self, Transition::Cut | Transition::Flash { .. })
    }

    /// Parse an edit-op style name, e.g. `crossfade` or `crossfade:0.8`
    /// (seconds suffix optional; each style has a tasteful default). A
    /// flash takes `flash`, `flash:FADE` or `flash:FADE:STRENGTH`: the fade
    /// in seconds like every other style's number, then the peak opacity.
    pub fn parse(spec: &str) -> Result<Transition> {
        if let Some(rest) = spec
            .strip_prefix("flash")
            .filter(|r| r.is_empty() || r.starts_with(':'))
        {
            let mut nums = rest.split(':').skip(1).map(|s| {
                s.parse::<f64>()
                    .map_err(|_| anyhow::anyhow!("bad flash number {s:?} in {spec:?}"))
            });
            let fade = nums.next().transpose()?.unwrap_or(compose::FLASH_FADE);
            let strength = nums.next().transpose()?.unwrap_or(compose::FLASH_STRENGTH);
            anyhow::ensure!(
                nums.next().is_none(),
                "bad flash {spec:?}: flash, flash:FADE or flash:FADE:STRENGTH"
            );
            if let Some(why) = compose::flash_refusal(strength, fade) {
                bail!("{why}");
            }
            return Ok(Transition::Flash { strength, fade });
        }
        let (name, secs) =
            match spec.split_once(':') {
                Some((n, s)) => (
                    n,
                    Some(s.parse::<f64>().map_err(|_| {
                        anyhow::anyhow!("bad transition duration {s:?} in {spec:?}")
                    })?),
                ),
                None => (spec, None),
            };
        let t = match name {
            "cut" => Transition::Cut,
            "crossfade" | "fade" => Transition::Crossfade {
                secs: secs.unwrap_or(0.5),
            },
            "dip" | "dip-to-black" => Transition::DipToBlack {
                secs: secs.unwrap_or(0.7),
            },
            "slide" => Transition::Slide {
                secs: secs.unwrap_or(0.4),
            },
            "whip" => Transition::Whip {
                secs: secs.unwrap_or(0.2),
            },
            other => bail!(
                "unknown transition {other:?}; valid: cut, crossfade, dip, slide, whip \
                 (optionally with :secs, e.g. crossfade:0.8), flash (optionally \
                 :FADE:STRENGTH, e.g. flash:0.3:0.6)"
            ),
        };
        if t.secs() < 0.0 || t.secs() > MAX_TRANSITION_SECS {
            bail!(
                "transition duration {:.2}s is outside 0..{MAX_TRANSITION_SECS}s",
                t.secs()
            );
        }
        Ok(t)
    }
}

impl From<Transition> for compose::Joint {
    fn from(t: Transition) -> Self {
        match t {
            Transition::Cut => compose::Joint::Cut,
            Transition::Flash { strength, fade } => compose::Joint::Flash { strength, fade },
            Transition::Crossfade { .. } => compose::Joint::Crossfade,
            Transition::DipToBlack { .. } => compose::Joint::DipToBlack,
            Transition::Slide { .. } => compose::Joint::Slide,
            Transition::Whip { .. } => compose::Joint::Whip,
        }
    }
}

/// Seconds given as `12.5` or `m:ss(.s)` (`0:12.5`, `1:02`): a finite,
/// non-negative number, the minutes a whole number and the seconds below 60.
pub fn parse_time(s: &str) -> Result<f64> {
    let bad = || {
        anyhow::anyhow!(
            "bad time {s:?}: give seconds (12.5) or minutes:seconds (0:12.5, 1:02), \
             not negative"
        )
    };
    let plain = |t: &str| -> Option<f64> {
        // Digits and at most one point: no sign, exponent, inf or nan.
        let ok = !t.is_empty()
            && t.bytes().all(|b| b.is_ascii_digit() || b == b'.')
            && t.bytes().filter(|&b| b == b'.').count() <= 1
            && t.bytes().any(|b| b.is_ascii_digit());
        ok.then(|| t.parse::<f64>().ok())
            .flatten()
            .filter(|v| v.is_finite())
    };
    let secs = match s.trim().split_once(':') {
        None => plain(s.trim()),
        Some((m, ss)) => {
            // `parse::<u32>` alone would take a leading `+`.
            let minutes = m
                .bytes()
                .all(|b| b.is_ascii_digit())
                .then(|| m.parse::<u32>().ok())
                .flatten();
            minutes
                .zip(plain(ss).filter(|v| *v < 60.0))
                .map(|(m, ss)| f64::from(m) * 60.0 + ss)
        }
    };
    secs.ok_or_else(bad)
}

/// `secs` as `m:ss.s`, rounded to a tenth first so 59.96 reads `1:00.0`;
/// what it prints parses back with [`parse_time`].
pub fn clock(secs: f64) -> String {
    let tenths = (secs.max(0.0) * 10.0).round() as u64;
    format!("{}:{:02}.{}", tenths / 600, tenths % 600 / 10, tenths % 10)
}

impl Slot {
    /// How the cut list names this slot's footage: the original filename
    /// and asset id, or the source path when the name is unknown.
    pub fn name(&self) -> String {
        match &self.filename {
            Some(name) => format!("{name} (asset {})", self.asset),
            None => self.source.display().to_string(),
        }
    }

    pub fn describe(&self) -> String {
        let mut s = match self.kind {
            SlotKind::Video => match self.focus_x {
                Some(fx) => format!(
                    "{} [from {}, {:.1}s, focus x={fx:.2}]",
                    self.name(),
                    clock(self.start),
                    self.duration
                ),
                None => format!(
                    "{} [from {}, {:.1}s]",
                    self.name(),
                    clock(self.start),
                    self.duration
                ),
            },
            SlotKind::Photo => format!("{} [photo, {:.1}s]", self.name(), self.duration),
            SlotKind::PhotoScenic => {
                format!("{} [photo scenic, {:.1}s]", self.name(), self.duration)
            }
        };
        // An overlap joint of no length renders as a cut, so it is not named.
        let overlap = |name: &str| {
            let secs = self.transition_in.secs();
            (secs > 0.0).then(|| format!("{name} {secs:.1}s"))
        };
        let joint = match self.transition_in {
            Transition::Cut => None,
            Transition::Flash { strength, fade } => {
                Some(format!("flash {strength:.2}, {fade:.1}s"))
            }
            Transition::Crossfade { .. } => overlap("xfade"),
            Transition::DipToBlack { .. } => overlap("dip-to-black"),
            Transition::Slide { .. } => overlap("slide"),
            Transition::Whip { .. } => overlap("whip"),
        };
        if let Some(joint) = joint {
            s.push_str(&format!(" [{joint} in]"));
        }
        if self.pinned {
            s.push_str(" [pinned]");
        }
        if self.rotate != 0 {
            s.push_str(&format!(" [turned {}° clockwise]", self.rotate));
        }
        if let Some(SidewaysNote { turn_cw, applied }) = self.sideways {
            let looked = if turn_cw == 180 {
                "be upside down"
            } else {
                "lie on its side"
            };
            s.push_str(&if applied {
                format!(" [auto-turned: content looked to {looked}]")
            } else {
                format!(" [content may {looked}: check it, a {turn_cw}° turn would stand it up]")
            });
        }
        if self.kind == SlotKind::Video {
            match self.motion {
                Some(m) => s.push_str(&format!(" [motion {m:.3}]")),
                None => s.push_str(" [motion unmeasured]"),
            }
        }
        // Geometry is metadata: it can warn, never certify upright pixels.
        match self.geometry {
            None => s.push_str(" [size unknown]"),
            Some(g) => {
                let rotation = match g.rotation_cw {
                    Some(r) => format!("metadata rotation {r}°"),
                    None => "no rotation metadata".to_string(),
                };
                s.push_str(&format!(" [{}x{}, {rotation}]", g.width, g.height));
                // A turned slot was fixed by hand; the warning is answered.
                if g.may_render_sideways() && self.rotate == 0 {
                    s.push_str(" [rotation not applied by the render: may come out sideways]");
                }
            }
        }
        // An older project's slot was never judged and gets no mark.
        if let Some(note) = &self.origin {
            s.push_str(&match note.origin {
                Origin::Unknown => " [source unknown]".to_string(),
                origin => format!(" [{origin}: {}]", note.evidence),
            });
        }
        match self.exposure {
            Some(Clipped::Dark) => s.push_str(" [frame mostly near black]"),
            Some(Clipped::Blown) => s.push_str(" [frame blown out]"),
            None => {}
        }
        if let Some(screen) = self.screen.as_ref().filter(|s| s.is_marked()) {
            s.push_str(&format!(" [{}]", screen.mark()));
        }
        s
    }
}

/// Total timeline length of a cut list.
pub fn total_secs(slots: &[Slot]) -> f64 {
    slots.iter().map(|s| s.duration).sum()
}

pub(crate) fn video_slot(
    r: &SearchResult,
    start: f64,
    duration: f64,
    focus_x: Option<f64>,
) -> Slot {
    Slot {
        asset: r.id,
        source: r.storage_path.clone(),
        kind: SlotKind::Video,
        start,
        duration,
        focus_x,
        rotate: 0,
        sideways: None,
        score: r.score,
        pinned: false,
        transition_in: Transition::Cut,
        motion: None,
        geometry: None,
        near_duplicates: None,
        filename: None,
        origin: None,
        exposure: None,
        screen: None,
    }
}

fn photo_slot(r: &SearchResult, duration: f64, scenic: bool) -> Slot {
    Slot {
        asset: r.id,
        source: r.storage_path.clone(),
        kind: if scenic {
            SlotKind::PhotoScenic
        } else {
            SlotKind::Photo
        },
        start: 0.0,
        duration,
        focus_x: None,
        rotate: 0,
        sideways: None,
        score: r.score,
        pinned: false,
        transition_in: Transition::Cut,
        motion: None,
        geometry: None,
        near_duplicates: None,
        filename: None,
        origin: None,
        exposure: None,
        screen: None,
    }
}

/// Turn ranked search results into a cut list no longer than `target_secs`.
///
/// Results are consumed in score order. Weak tails are dropped: anything
/// scoring below zero, or below [`RELATIVE_SCORE_FLOOR`] of the top hit,
/// never enters the reel even if there is room.
///
/// `scenes` holds per-video scene boundaries (empty entry or missing key =
/// single shot / undetected) so cuts snap to shots — see [`clip_bounds`].
///
/// With `signals`, flawed shots are deferred in [`pick`]'s order (see
/// [`diverse_order`]). A slot cut from a clipped moment says so in
/// [`Slot::exposure`]. A video shorter than [`MIN_CLIP_SECS`] is left out
/// and counted in [`Cut::short_clips`] when the plan reaches it.
pub fn plan(
    results: &[SearchResult],
    target_secs: f64,
    scenes: &HashMap<AssetId, Vec<f64>>,
    signals: &Signals,
) -> Cut {
    let strong = strong_prefix(results);
    let mut slots: Vec<Slot> = Vec::new();
    let mut short = std::collections::HashSet::new();
    let mut total = 0.0f64;
    for r in diverse_order(strong, signals)
        .into_iter()
        .map(|i| &strong[i])
    {
        if !long_enough(r, MIN_CLIP_SECS) {
            short.insert(r.id);
            continue;
        }
        let mut slot = plain_slot(r, scenes);
        if total + slot.duration > target_secs && !slots.is_empty() {
            break;
        }
        slot.exposure = signals.clipped(MomentRef::of_hit(r));
        total += slot.duration;
        slots.push(slot);
    }
    Cut {
        slots,
        first_span: Vec::new(),
        short_clips: short.len(),
        spans_end: None,
    }
}

/// A planned cut list, and what the planner left out of it.
#[derive(Debug)]
pub struct Cut {
    pub slots: Vec<Slot>,
    /// The span each slot starts on, for [`plan_sections`]: slot k covers
    /// its first span up to slot k+1's. Empty for [`plan`], which has no
    /// spans.
    pub first_span: Vec<usize>,
    /// Videos too short for the slot they would have filled, placed
    /// nowhere in the reel.
    pub short_clips: usize,
    /// Where the planned spans end: the reel's length when every one is
    /// filled. None for [`plan`], which stops at the shot that would pass
    /// its target.
    pub spans_end: Option<f64>,
}

/// Whether `r` has the footage to fill `secs` from its own in-point: a
/// photo holds for any length; a video needs `secs` of file (one of
/// unknown length counts as long enough). [`fill_span`] keeps the cut
/// inside the file whenever this holds.
pub fn long_enough(r: &SearchResult, secs: f64) -> bool {
    r.frame_ts.is_none() || r.duration_secs.is_none_or(|d| d + 1e-6 >= secs)
}

/// The rule [`short_clip_note`] names for the beat-synced, recipe and
/// voiceover plans.
pub const FILLS_ITS_SLOT: &str = "a video fills its slot from its own footage";

/// The rule [`short_clip_note`] names for the unsynced prompt plan.
pub const UNSYNCED_CUT: &str = "an unsynced cut runs at least 0.5 s";

/// What a plan says about the `n` clips it left out for being too short
/// under `rule`, or None when there were none.
pub fn short_clip_note(n: usize, rule: &str) -> Option<String> {
    (n > 0).then(|| format!("{n} clip(s) shorter than their slot were left out ({rule})"))
}

/// What a plan says when its slots run `got` seconds, more than a frame
/// short of the `target` its spans cover: the shots ran out.
pub fn short_reel_note(got: f64, target: f64, within: &str) -> Option<String> {
    (got < target - 1.0 / 30.0).then(|| {
        format!(
            "the reel runs {got:.1} s of {target:.1} s: the library has too few distinct \
             shots{within} long enough for the rest"
        )
    })
}

/// The slot [`plan`] makes of `r`: a video cut around its moment with no
/// face steering, a photo with Ken Burns.
fn plain_slot(r: &SearchResult, scenes: &HashMap<AssetId, Vec<f64>>) -> Slot {
    match r.frame_ts {
        Some(ts) => {
            let empty = Vec::new();
            let bounds = scenes.get(&r.id).unwrap_or(&empty);
            let (start, len) = clip_bounds(ts, r.duration_secs, bounds);
            video_slot(r, start, len, None)
        }
        None => photo_slot(r, PHOTO_CLIP_SECS, false),
    }
}

/// The next shot from the unused part of `pool`. The diversity penalty is
/// lexicographic: a near-duplicate of an already-chosen shot is taken only
/// when nothing else is left (scarcity), so no score can buy a repeat —
/// and when scarcity forces one, [`annotate`] surfaces it as `similar_to`.
/// Below the repeat tier, a shot the local screen flagged as junk or scored
/// low ([`Signals::is_screened_down`]) comes after every other unused shot,
/// clipped and received ones included: the screen says the picture is not a
/// shot at all (a receipt, a screenshot), which outranks every flaw below;
/// an unscreened shot is never screened down. Below that, a moment whose
/// frame is clipped to black or white
/// ([`Signals::clipped`]) comes after every other, then received footage
/// ([`Signals::is_received`]) after every camera or unknown shot, whatever
/// their orientation or fit: an unusable frame is worse than a usable
/// forward, and someone else's footage is a stand-in for the owner's own,
/// even a doubtful or letterboxed one. Below those, a shot whose orientation
/// is in doubt comes after every sure one, and among either, a shot that
/// would not fill the frame ([`Signals::is_misfit`]) after those that do.
/// Doubt ranks above fit: a doubtful shot is usually sideways and reads as
/// broken, while a shot letterboxed over its own blur is the render's
/// designed mismatch, weaker but whole. Within a tier the highest `value`
/// wins; ties go to the earlier hit in `pool` order, so the choice is
/// deterministic.
///
/// With a `spread`, two more tiers sit below every flaw and above `value`:
/// first another moment of a video already in `chosen` waits behind shots
/// of assets not used yet, then a shot from a day that has given more whole
/// shares ([`Spread::round`]) waits behind one from a day that has given
/// fewer. Both only order: a shot from a crowded day still beats a flawed
/// one from a fresh day, and a used clip is still taken when nothing else
/// is left. Without a spread both are off.
fn pick(
    pool: &[SearchResult],
    used: &[bool],
    chosen: &[MomentRef],
    signals: &Signals,
    spread: Option<&Spread>,
    value: impl Fn(usize) -> f64,
) -> Option<usize> {
    (0..pool.len()).filter(|&j| !used[j]).min_by(|&a, &b| {
        let dup = |j: usize| signals.repeats_any(MomentRef::of_hit(&pool[j]), chosen);
        let screened = |j: usize| signals.is_screened_down(pool[j].id);
        let clipped = |j: usize| signals.clipped(MomentRef::of_hit(&pool[j])).is_some();
        let received = |j: usize| signals.is_received(pool[j].id);
        let doubt = |j: usize| signals.is_doubtful(pool[j].id);
        let misfit = |j: usize| signals.is_misfit(pool[j].id);
        let again = |j: usize| spread.is_some() && chosen.iter().any(|m| m.asset == pool[j].id);
        let round = |j: usize| spread.map_or(0, |s| s.round(&pool[j]));
        dup(a)
            .cmp(&dup(b))
            .then(screened(a).cmp(&screened(b)))
            .then(clipped(a).cmp(&clipped(b)))
            .then(received(a).cmp(&received(b)))
            .then(doubt(a).cmp(&doubt(b)))
            .then(misfit(a).cmp(&misfit(b)))
            .then(again(a).cmp(&again(b)))
            .then(round(a).cmp(&round(b)))
            .then(value(b).total_cmp(&value(a)))
            .then(a.cmp(&b))
    })
}

/// The day a shot was taken: the UTC date of its stored capture time, None
/// when it has none (all undated shots form one group). Videos store real
/// UTC and photos EXIF local time (#99), so far from UTC one local day can
/// split over two.
fn capture_day(r: &SearchResult) -> Option<chrono::NaiveDate> {
    r.date_taken.map(|d| d.date_naive())
}

/// How a sectioned plan spreads its shots over the capture days its pools
/// cover ([`pick`]): each day's share is the spans over the days (undated
/// shots counting as one day), at least 2, and a day ranks by how many
/// whole shares it has given, so once every day has given its share the
/// next round starts evenly rather than on the busiest day.
struct Spread {
    share: usize,
    given: HashMap<Option<chrono::NaiveDate>, usize>,
}

impl Spread {
    fn new<'a>(hits: impl IntoIterator<Item = &'a SearchResult>, spans: usize) -> Spread {
        let days: std::collections::HashSet<_> = hits.into_iter().map(capture_day).collect();
        Spread {
            share: spans.div_ceil(days.len().max(1)).max(2),
            given: HashMap::new(),
        }
    }

    /// How many whole shares `r`'s day has given so far.
    fn round(&self, r: &SearchResult) -> usize {
        self.given.get(&capture_day(r)).copied().unwrap_or(0) / self.share
    }

    /// Count `r` against its day.
    fn take(&mut self, r: &SearchResult) {
        *self.given.entry(capture_day(r)).or_default() += 1;
    }
}

/// Indices of `pool` in the order [`plan`] consumes them: `pool` order
/// (score order from search, or a `--variations` rotation of it), with
/// flawed shots and repeats of earlier picks deferred as [`pick`] orders
/// them. It has no [`Spread`]: days and clips used before do not reorder it.
pub fn diverse_order(pool: &[SearchResult], signals: &Signals) -> Vec<usize> {
    let mut used = vec![false; pool.len()];
    let mut chosen = Vec::with_capacity(pool.len());
    let mut order = Vec::with_capacity(pool.len());
    while let Some(j) = pick(pool, &used, &chosen, signals, None, |j| -(j as f64)) {
        used[j] = true;
        chosen.push(MomentRef::of_hit(&pool[j]));
        order.push(j);
    }
    order
}

/// A semantic value per position that respects `pool` order: position j
/// is worth the j-th best score in the pool, over the best. For a
/// score-sorted pool that is each hit's own score; for a rotated
/// `--variations` pool it keeps the rotation's order while staying on the
/// score scale the motion bonus is weighed against.
fn rank_values(pool: &[SearchResult]) -> Vec<f64> {
    let mut scores: Vec<f64> = pool.iter().map(|r| r.score as f64).collect();
    scores.sort_by(|a, b| b.total_cmp(a));
    let top = scores.first().copied().unwrap_or(1.0).max(f64::EPSILON);
    scores.into_iter().map(|s| s / top).collect()
}

/// Each hit's measured motion scaled to the pool's measured range (0..1).
/// Photos and unmeasured videos get 0 — no bonus, and no penalty against
/// each other. With fewer than two distinct measurements there is nothing
/// to prefer, so everything is 0 and planning falls back to score order.
fn motion_norm(pool: &[SearchResult], signals: &Signals) -> Vec<f64> {
    let m: Vec<Option<f64>> = pool
        .iter()
        .map(|r| {
            r.frame_ts
                .and(signals.motion(MomentRef::of_hit(r)))
                .map(f64::from)
                .filter(|m| m.is_finite())
        })
        .collect();
    let lo = m.iter().flatten().copied().fold(f64::INFINITY, f64::min);
    let hi = m
        .iter()
        .flatten()
        .copied()
        .fold(f64::NEG_INFINITY, f64::max);
    m.into_iter()
        .map(|v| match v {
            Some(v) if hi > lo => (v - lo) / (hi - lo),
            _ => 0.0,
        })
        .collect()
}

/// How many search hits to plan a `target_secs` reel from. The plan trims
/// to the target duration and [`strong_prefix`] drops the weak tail, so
/// over-fetching never lowers the cut's floor; what it buys is alternates.
/// A beat-synced reel cuts about once a bar (2 s at 120 BPM in 4/4,
/// twice that often in high-energy sections), and the diversity penalty in [`pick`] can only skip a
/// near-duplicate when something else is left: with one hit per slot plus
/// a few spare (the old `secs / 2 + 10`), a 30 s trip reel on a real
/// 325-asset library repeated the same river scene in 9 of 20 slots; at
/// this size it repeated none and its weakest slot scored 0.141 against
/// 0.148.
pub fn candidate_pool(target_secs: f64) -> u32 {
    ((target_secs.max(0.0) * 1.5).ceil() as u32).saturating_add(10)
}

/// The prefix of (score-sorted) `results` that clears the weak-tail rules:
/// positive score, at least [`RELATIVE_SCORE_FLOOR`] of the top hit. This
/// is the pool every planner consumes — exposed so `--variations` can
/// rotate it without re-deriving the floor from a rotated (weaker) top.
pub fn strong_prefix(results: &[SearchResult]) -> &[SearchResult] {
    let top = results.first().map(|r| r.score as f64).unwrap_or(0.0);
    let floor = (top * RELATIVE_SCORE_FLOOR).max(0.0);
    let n = results
        .iter()
        .take_while(|r| r.score > 0.0 && (r.score as f64) >= floor)
        .count();
    &results[..n]
}

/// How far variation `v` (0-based, of `n`) rotates a pool of `len` strong
/// hits: none for the first, then evenly through the pool's first half, so
/// each variation leads with clearly different shots while staying among
/// the better half. A one-place rotation barely changed a real 27-shot
/// recipe cut (24 of 27 shots shared): the pick that variation promotes is
/// often the one the first already made.
pub fn variation_offset(len: usize, v: usize, n: usize) -> usize {
    if len == 0 || n == 0 {
        return 0;
    }
    ((v * len) / (2 * n)).max(v) % len
}

/// Re-style a variation's joints (goals-v0.8.md phase 0.5): style 0 keeps
/// the planned austere joints, 1 dissolves every joint (soft), 2 turns the
/// section crossfades into whips (punchy). Styles cycle for higher counts.
pub fn restyle(slots: &mut [Slot], style: usize) {
    match style % 3 {
        0 => {}
        1 => {
            for s in slots.iter_mut().skip(1) {
                s.transition_in = Transition::Crossfade { secs: 0.4 };
            }
        }
        _ => {
            for s in slots.iter_mut().skip(1) {
                if matches!(s.transition_in, Transition::Crossfade { .. }) {
                    s.transition_in = Transition::Whip { secs: 0.2 };
                }
            }
        }
    }
}

/// How segments are fitted to the frame.
#[derive(Clone, Copy, PartialEq)]
pub enum Fit {
    /// Fit inside, pad with black (the landscape default).
    Pad,
    /// Fill the frame, crop the overflow.
    Cover,
    /// Fit inside over a blurred, darkened cover of itself — the cinematic
    /// treatment for scenic footage in a mismatched frame: no black bars,
    /// no butchered panoramas.
    Blur,
    /// Per-clip: faces present → Cover (following them); no faces → Blur.
    Auto,
}

impl Fit {
    /// Parse a frame style (--frame, or a project file's `frame` field).
    /// `portrait` picks what auto means: portrait output follows faces,
    /// landscape keeps the classic pad.
    pub fn parse(frame: &str, portrait: bool) -> Result<Fit> {
        Ok(match frame {
            "auto" if portrait => Fit::Auto,
            // Landscape output fits landscape sources anyway; auto keeps
            // the classic pad there.
            "auto" => Fit::Pad,
            "cover" => Fit::Cover,
            "blur" => Fit::Blur,
            "pad" => Fit::Pad,
            other => {
                bail!("invalid frame style {other:?}; valid values: auto, cover, blur, pad")
            }
        })
    }

    /// Resolve Auto per segment: `focused` = this clip has face data.
    fn resolve(self, focused: bool) -> Fit {
        match self {
            Fit::Auto if focused => Fit::Cover,
            Fit::Auto => Fit::Blur,
            other => other,
        }
    }
}

// Deadlines for the render passes, scaled by the seconds of video each one
// produces. They exist to catch a wedged decoder, not as performance
// targets, so they sit far past plausible real speeds.
/// One segment: a large still under `-loop 1` is decoded for every frame.
const SEGMENT_BUDGET: Budget = Budget::new(Duration::from_secs(300), 60.0);
/// The join of all segments (a full re-encode when there are transitions).
const JOIN_BUDGET: Budget = Budget::new(Duration::from_secs(300), 30.0);
/// Laying the track under the joined video (video stream copied), and the
/// loudness measurement before it.
const MUX_BUDGET: Budget = Budget::new(Duration::from_secs(120), 5.0);
/// The effects engine's whole render: a headless browser draws every frame
/// and ffmpeg encodes them.
const ENGINE_BUDGET: Budget = Budget::new(Duration::from_secs(600), 60.0);
/// A subject-pop's treated copy: one segment decoded, filtered (a wide blur
/// at full size is the slow case) and encoded again as ProRes.
const TREAT_BUDGET: Budget = Budget::new(Duration::from_secs(300), 60.0);

/// Integrated loudness every reel's music is normalised to (LUFS): where
/// phone and streaming players normalise, so a reel plays as loud as what
/// sits next to it.
const LOUDNESS_I: f64 = -14.0;
/// True-peak ceiling (dBTP): room for AAC's overshoot under -1 dBTP.
const LOUDNESS_TP: f64 = -1.5;
/// Loudness range (LU) above which loudnorm will not apply one linear gain
/// and rides the gain instead. It changes no gain in linear mode; 20 keeps
/// linear for nearly all music and is the most every ffmpeg accepts.
const LOUDNESS_LRA: f64 = 20.0;
/// A span quieter than this (LUFS) is silence, room tone or hiss: bringing
/// it to [`LOUDNESS_I`] would only amplify noise, so it is left as is.
const QUIET_LUFS: f64 = -50.0;
/// What a render stamps into its output, and what must still hold before
/// the output is replaced.
#[derive(Default)]
pub struct Publish<'a> {
    /// Written as the mp4 `comment` tag.
    pub tag: Option<&'a str>,
    /// Run just before the finished render is renamed over `output`; an
    /// error leaves `output` untouched and removes the staged file.
    pub check: Option<&'a (dyn Fn() -> Result<()> + Send + Sync)>,
}

/// `slots` in order as the effect rules see them: each one's length,
/// whether it joins the one before with a hard cut, and the seconds of the
/// joint into it as asked (the render's overlap is never longer).
pub fn effect_spans<'a>(
    slots: impl IntoIterator<Item = &'a Slot>,
) -> Vec<eidetic_render::effects::SlotSpan> {
    slots
        .into_iter()
        .enumerate()
        .map(|(i, s)| eidetic_render::effects::SlotSpan {
            secs: s.duration,
            cut_in: s.transition_in.is_cut(),
            // The first slot's joint is never drawn.
            joint: if i == 0 { 0.0 } else { s.transition_in.secs() },
        })
        .collect()
}

/// Render the cut list to `output` at `width`x`height`, 30fps, H.264. With
/// `audio`, the track is laid under the cut, trimmed to the reel length
/// with a one-second fade-out and resampled to 48 kHz. Before any segment
/// is encoded, the span the reel carries is measured (fades included); a
/// span louder than -50 LUFS is then brought to -14 LUFS integrated with a
/// -1.5 dBTP true-peak ceiling by ffmpeg's EBU R128 `loudnorm`, and a
/// quieter one is left as is.
///
/// `output` is only replaced once every ffmpeg step and `publish.check`
/// have succeeded: the final encode lands in a staging directory beside it
/// and is renamed into place, so a failed render leaves any previous file
/// at `output` intact and, on ordinary errors, no partial file behind.
///
/// The segments and other intermediates live in a `reel-*` directory under
/// `<cache_dir>/render/`, removed when the render ends either way. Each
/// photo is decoded from its original into that directory just before its
/// segment, at the size the frame needs ([`slot_input`], `photos`); nothing
/// is written in the library.
///
/// `engine`, resolved against `fx` (see [`Engine::resolve`]), picks the
/// join: ffmpeg's concat/xfade, or the effects engine composing ProRes
/// segments and drawing `fx` over them, which is checked for, and for
/// joints it cannot draw, before any segment is encoded. A failed
/// effects-engine render keeps its `comp-*` composition under
/// `<cache_dir>/render/`, named in the error and safe to delete. There the
/// slots of a covering effect's range are prepared to play until the effect
/// covers them, the faces in the slots of an effect that places them
/// ([`panel_focus`]) are found, and the music's tail fade is drawn in the
/// composition. `audio`'s beat grid ([`Music::beats`]) is what a punch-in
/// zooms on: without one, a punch-in is refused before any segment is
/// encoded.
///
/// Returns notes on a photo rendered from its thumbnail because its
/// original did not decode, on what the effects could not do as asked (a
/// face a shape-split could not keep inside its shape, a punch-in's slot
/// with no hit) and, with `audio`, one giving the music's measured level and
/// whether, and in which loudnorm mode, it was normalised.
///
/// A text-behind-subject's or subject-pop's slot must be cover-framed
/// ([`require_cover`]); its segment is matted frame by frame with the
/// person-matte model from `models_dir` (fetched once if missing), every
/// frame is checked (a text-behind-subject's band, a subject-pop's person
/// share), and the cutout ([`cutout`]) is laid over the effect in the
/// composition: over the text, or over the segment's treated copy
/// ([`treat_segment`]).
#[allow(clippy::too_many_arguments)]
pub fn render(
    slots: &[Slot],
    fx: &[EffectUse],
    output: &Path,
    width: u32,
    height: u32,
    fit: Fit,
    look: Look,
    audio: Option<Music<'_>>,
    publish: &Publish<'_>,
    photos: Photos<'_>,
    cache_dir: &Path,
    models_dir: &Path,
    engine: Engine,
) -> Result<Vec<String>> {
    let engine = engine.resolve(fx)?;
    engine.check_installed(cache_dir)?;
    let Some(ffmpeg) = eidetic_ingest::video::ffmpeg() else {
        bail!("ffmpeg not found; install it (or set EIDETIC_FFMPEG_PATH) to render reels");
    };
    if slots.is_empty() {
        bail!("nothing matched confidently enough to cut a reel");
    }
    let effects = engine == Engine::Hyperframes;
    let secs: Vec<f64> = slots.iter().map(|s| s.duration).collect();
    let cutouts_over = eidetic_render::effects::cutout_uses(fx);
    // Once per video slot, for the holds, the face placement and the
    // segments alike: each probe is an ffprobe run.
    let probes: Vec<_> = slots.iter().map(probe_video).collect();
    let beats = audio.and_then(|m| m.beats);
    let holds = if effects {
        eidetic_render::effects::check(fx, &effect_spans(slots))?;
        eidetic_render::effects::check_beats(fx, beats, &effect_spans(slots))?;
        refuse_nested_joints(slots).map_err(|e| joint_refusal(e, fx))?;
        require_cover(slots, fx, fit)?;
        // Only a covering range's last slot is asked for its overlap out.
        eidetic_render::effects::holds(fx, &secs, |last| {
            overlap_out(slots, last, probes[last].as_ref())
        })
    } else {
        vec![0.0; slots.len()]
    };
    let total = total_secs(slots);
    // The music's fades and its level over the reel's span, measured before
    // any encode so a track ffmpeg cannot read fails the render at once.
    let music = audio
        .map(|Music { track, start, .. }| -> Result<_> {
            let fade_start = (total - 1.0).max(0.0);
            // Music cut in mid-track gets a 50 ms fade-in so it does not click.
            let fades = if start > 0.0 {
                format!("afade=t=in:st=0:d=0.05,afade=t=out:st={fade_start:.3}:d=1")
            } else {
                format!("afade=t=out:st={fade_start:.3}:d=1")
            };
            let measured = measure_loudness(ffmpeg, track, start, total, &fades)?;
            Ok((track, start, fades, measured))
        })
        .transpose()?;

    // Off /tmp, often a small tmpfs: a long reel's segments add up.
    // Absolute because concat.txt lists the segment paths, and ffmpeg
    // resolves relative entries against the list's own directory.
    let render_root = std::path::absolute(cache_dir.join("render"))
        .with_context(|| format!("resolve {}", cache_dir.display()))?;
    std::fs::create_dir_all(&render_root)
        .with_context(|| format!("create {}", render_root.display()))?;
    let workdir = tempfile::Builder::new()
        .prefix("reel-")
        .tempdir_in(&render_root)
        .with_context(|| format!("create a reel work dir in {}", render_root.display()))?;
    // Beside `output` so the publishing rename stays on one filesystem;
    // same file name so ffmpeg picks the same muxer. Removed on drop, i.e.
    // on every early return below.
    let file_name = output
        .file_name()
        .with_context(|| format!("{} is not a file path", output.display()))?;
    let staging = tempfile::Builder::new()
        .prefix(".eidetic-render-")
        .tempdir_in(crate::project::parent_dir(output))
        .with_context(|| format!("create a staging dir next to {}", output.display()))?;
    let staged = staging.path().join(file_name);
    let mut seg_paths = Vec::with_capacity(slots.len());
    let mut notes = Vec::new();
    // A freeze-title's slot (the last, by the effect rules) and its frame.
    let freezes: Vec<(usize, usize)> = fx
        .iter()
        .filter_map(|u| match &u.effect {
            Effect::FreezeTitle(p) if effects => {
                let i = u.first - 1;
                Some((i, freeze_title::freeze_frame(slots[i].duration, p.hold, 30)))
            }
            _ => None,
        })
        .collect();

    for (i, &hold) in holds.iter().enumerate() {
        // Each photo is decoded just before its segment, so only one
        // full-size picture is held at a time.
        let (input, note) = slot_input(&slots[i], i, (width, height), photos, workdir.path())?;
        notes.extend(note);
        seg_paths.push(prepare_segment(
            ffmpeg,
            slots,
            i,
            &input,
            probes[i].as_ref(),
            (width, height),
            fit,
            look,
            hold,
            freezes.iter().find(|&&(j, _)| j == i).map(|&(_, f)| f),
            // The effects engine draws the tail fade in the composition,
            // under any closing overlay.
            audio.is_some() && !effects,
            if effects {
                SegmentCodec::ProRes
            } else {
                SegmentCodec::H264
            },
            workdir.path(),
        )?);
    }

    // The cutouts, by slot, with what each sits over.
    let mut cutouts: Vec<Option<compose::Foreground>> = vec![None; slots.len()];
    if effects && !cutouts_over.is_empty() {
        let mut matte = PersonMatte::load(models_dir, eidetic_ml::Fetch::Download)
            .context("load the person-matte model")?;
        for &(k, i) in &cutouts_over {
            let (seg, extra) = &seg_paths[i];
            let secs = (slots[i].duration, slots[i].duration + extra);
            // Names the slot too: `effect K (subject-pop over slots N-N)`.
            let who = fx[k].name(k + 1);
            let size = (width, height);
            let (back, path, under) = match (&fx[k].effect, fx[k].effect.behind_text()) {
                (_, Some((p, hold))) => {
                    // A freeze-title's one frozen frame is the shot: matted,
                    // measured and judged alone.
                    let freeze = hold.map(|_| {
                        freezes
                            .iter()
                            .find(|&&(j, _)| j == i)
                            .map(|&(_, f)| f)
                            .expect("every freeze-title's frame is worked out above")
                    });
                    let (back, path, head_top) = cutout(
                        ffmpeg,
                        seg,
                        secs,
                        &who,
                        size,
                        matte,
                        freeze,
                        |_, frame, mask| ControlFlow::Continue(band_of(frame, mask)),
                        |bands| {
                            text_behind::check_shot(bands, &p, size)
                                .map(|pl| pl.head_top)
                                .map_err(|r| r.to_string())
                        },
                    )?;
                    (back, path, compose::Under::Text { head_top })
                }
                (Effect::SubjectPop(p), None) => {
                    // The shot is checked before anything is treated; each
                    // frame is judged alone, so the first refused one
                    // refuses the shot and the rest need no matte.
                    let (back, path, ()) = cutout(
                        ffmpeg,
                        seg,
                        secs,
                        &who,
                        size,
                        matte,
                        None,
                        |at, _, mask| {
                            let f = subject_pop::person_fraction(mask.as_raw());
                            match subject_pop::check_frame(at, f) {
                                Ok(()) => ControlFlow::Continue(f),
                                Err(_) => ControlFlow::Break(f),
                            }
                        },
                        |fractions| subject_pop::check_shot(fractions).map_err(|r| r.to_string()),
                    )?;
                    let treated = treat_segment(ffmpeg, seg, p, size, secs.1)
                        .with_context(|| format!("{who}: ffmpeg could not treat the background"))?;
                    (back, path, compose::Under::Treated(treated))
                }
                _ => unreachable!("cutout_uses holds only effects that draw a cutout"),
            };
            matte = back;
            cutouts[i] = Some(compose::Foreground { path, under });
        }
    }

    // The ffmpeg joins can write the tag themselves; the effects engine
    // cannot, so its output always passes through one more ffmpeg run.
    let silent = if audio.is_none() && !effects {
        staged.clone()
    } else {
        workdir.path().join("silent.mp4")
    };
    let join_deadline = JOIN_BUDGET.deadline(Some(total));
    // Every ffmpeg run that can write `staged` sets the tag; on the silent
    // intermediate it is harmless.
    let tag: Vec<String> = publish
        .tag
        .map(|t| vec!["-metadata".into(), format!("comment={t}")])
        .unwrap_or_default();
    if effects {
        let focus = panel_focus(slots, &probes, fx, fit, (width, height));
        let timeline = compose::Timeline {
            width,
            height,
            fps: 30,
            segments: seg_paths
                .iter()
                .zip(slots)
                .zip(focus)
                .zip(cutouts)
                .map(
                    |((((path, extra), slot), focus), foreground)| compose::Segment {
                        path: path.clone(),
                        visible: slot.duration,
                        extra: *extra,
                        joint: slot.transition_in.into(),
                        focus,
                        foreground,
                    },
                )
                .collect(),
            effects: fx.to_vec(),
            fade_out: match (&audio, slots.last()) {
                (Some(_), Some(last)) => tail_fade_secs(last),
                _ => 0.0,
            },
            beats: beats.map(<[f64]>::to_vec),
        };
        // The composition shares `render_root` with the segments, so they
        // are hard-linked into it, not copied.
        notes.extend(compose::render(
            &timeline,
            &engine::engine_dir(cache_dir),
            &render_root,
            &silent,
            ENGINE_BUDGET.deadline(Some(total)),
        )?);
    } else if seg_paths.iter().all(|(_, fade)| *fade == 0.0) {
        concat_copy(
            ffmpeg,
            &seg_paths,
            workdir.path(),
            &tag,
            &silent,
            join_deadline,
        )?;
    } else {
        xfade_chain(ffmpeg, &seg_paths, slots, &tag, &silent, join_deadline)?;
    }

    if let Some((track, start, fades, measured)) = music {
        let normalise = measured.i > QUIET_LUFS;
        // loudnorm's output rate is its own (192 kHz when it rides the
        // gain), so every reel's audio is resampled to 48 kHz. The fades
        // come after it so a riding gain cannot lift the fade-out; a linear
        // gain gives the same either side.
        let af = if normalise {
            format!("{},aresample=48000,{fades}", loudnorm(Some(&measured)))
        } else {
            format!("aresample=48000,{fades}")
        };
        let done = subprocess::run(
            Command::new(ffmpeg)
                // At info level so loudnorm reports the mode it ran in.
                .args(["-y", "-hide_banner", "-nostats", "-loglevel", "level+info"])
                .arg("-i")
                .arg(&silent)
                .args(["-ss", &format!("{start:.3}")])
                .arg("-i")
                .arg(track)
                // The one stream the measurement read.
                .args(["-map", "0:v", "-map", "1:a:0", "-c:v", "copy"])
                .args(["-c:a", "aac", "-b:a", "192k"])
                .args(["-af", &af, "-t", &format!("{total:.3}")])
                .args(&tag)
                .arg(&staged),
            // A bad track is the usual reason this pass fails.
            track,
            MUX_BUDGET.deadline(Some(total)),
        )
        .map_err(keep_error_lines)
        .context("ffmpeg audio mux failed")?;
        note_stderr("audio mux", errors_only(&done.stderr).as_bytes());
        let name = track.file_name().unwrap_or(track.as_os_str()).display();
        if normalise {
            let ran = parse_loudnorm(&done.stderr).with_context(|| {
                format!(
                    "ffmpeg did not report how it normalised the music {}: {}",
                    track.display(),
                    subprocess::stderr_tail(&done.stderr)
                )
            })?;
            notes.push(format!(
                "music {name}: {:.1} LUFS integrated, {:.1} dBTP true peak over the reel's span; \
                 normalised ({}) to {LOUDNESS_I} LUFS, true peak at most {LOUDNESS_TP} dBTP",
                measured.i, measured.tp, ran.mode
            ));
        } else if measured.i.is_finite() {
            notes.push(format!(
                "music {name}: {:.1} LUFS over the reel's span, quieter than {QUIET_LUFS} LUFS; \
                 left as is",
                measured.i
            ));
        } else {
            notes.push(format!(
                "music {name}: silent over the reel's span; left as is"
            ));
        }
    } else if effects {
        let done = subprocess::run(
            Command::new(ffmpeg)
                .args(["-y", "-v", "error"])
                .arg("-i")
                .arg(&silent)
                .args(["-map", "0:v", "-c", "copy"])
                .args(&tag)
                .arg(&staged),
            &silent,
            MUX_BUDGET.deadline(Some(total)),
        )
        .context("ffmpeg tag remux failed")?;
        note_stderr("tag remux", &done.stderr);
    }
    if let Some(check) = publish.check {
        check()?;
    }
    std::fs::rename(&staged, output)
        .with_context(|| format!("failed to publish the render to {}", output.display()))?;
    Ok(notes)
}

/// The encoding of a prepared segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentCodec {
    /// libx264 veryfast, limited-range 4:2:0: what the ffmpeg engine joins.
    H264,
    /// 10-bit ProRes 422 HQ, BT.709 limited range, for an engine that
    /// composes the segments itself.
    ProRes,
}

/// Encode slot `i` of `slots` at `size` into `dir`, reading `input` (see
/// [`slot_input`]), given its `probe` ([`probe_video`]): framed,
/// tone-mapped when HDR, graded, and, with `tail_fade` (music under an
/// ffmpeg-joined reel), faded out at the end of the reel.
///
/// Returns the segment's path and the extra seconds it runs past the
/// slot's out-point: the overlap a transition into the next slot consumes,
/// or `hold` (a covering effect's, see [`eidetic_render::effects::holds`])
/// when that is longer, a held video repeating its last frame where its
/// footage runs out. With `freeze` (a freeze-title's frame, see
/// [`freeze_title::freeze_frame`]), every frame from that one on is a copy
/// of it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare_segment(
    ffmpeg: &Path,
    slots: &[Slot],
    i: usize,
    input: &Input,
    probe: Option<&eidetic_ingest::video::VideoProbe>,
    size: (u32, u32),
    fit: Fit,
    look: Look,
    hold: f64,
    freeze: Option<usize>,
    tail_fade: bool,
    codec: SegmentCodec,
    dir: &Path,
) -> Result<(PathBuf, f64)> {
    let slot = slots
        .get(i)
        .with_context(|| format!("no slot {} in a cut list of {}", i + 1, slots.len()))?;
    let (mut cmd, seg_path, overlap) = segment_command(
        ffmpeg, slots, i, input, probe, size, fit, look, hold, freeze, tail_fade, codec, dir,
    );
    let done = subprocess::run(
        &mut cmd,
        &slot.source,
        SEGMENT_BUDGET.deadline(Some(slot.duration + overlap)),
    )
    .with_context(|| format!("ffmpeg failed on segment {}: {}", i + 1, slot.describe()))?;
    note_stderr("segment", &done.stderr);
    Ok((seg_path, overlap))
}

/// An SDR video whose file names no colour matrix, at HD size or above.
fn untagged_hd(p: &eidetic_ingest::video::VideoProbe) -> bool {
    let short_side = p.width.zip(p.height).map(|(w, h)| w.min(h));
    !p.hdr && p.color_space.is_none() && short_side.is_some_and(|s| s >= 720)
}

/// The ffmpeg run [`prepare_segment`] makes for slot `i`, given the slot's
/// `probe` (videos only), with the segment path and its extra seconds.
#[allow(clippy::too_many_arguments)]
fn segment_command(
    ffmpeg: &Path,
    slots: &[Slot],
    i: usize,
    input: &Input,
    probe: Option<&eidetic_ingest::video::VideoProbe>,
    size: (u32, u32),
    fit: Fit,
    look: Look,
    hold: f64,
    freeze: Option<usize>,
    tail_fade: bool,
    codec: SegmentCodec,
    dir: &Path,
) -> (Command, PathBuf, f64) {
    let (vf, extra) = segment_filter(
        slots, i, input, probe, size, fit, look, hold, freeze, tail_fade, codec,
    );
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-y", "-v", "error"]);
    segment_input(&mut cmd, &slots[i], &input.path, slots[i].duration + extra);
    cmd.args(["-vf", &vf]).arg("-an");
    // The mp4 muxer takes no ProRes; QuickTime is its native container.
    let seg_path = match codec {
        SegmentCodec::H264 => {
            cmd.args(["-c:v", "libx264", "-preset", "veryfast"])
                .args(DELIVERY_PIX_FMT);
            dir.join(format!("seg_{i:03}.mp4"))
        }
        SegmentCodec::ProRes => {
            cmd.args(PRORES_ARGS);
            dir.join(format!("seg_{i:03}.mov"))
        }
    };
    cmd.arg(&seg_path);
    (cmd, seg_path, extra)
}

/// The encoder of a ProRes segment and of its treated copy: ProRes 422 HQ,
/// 10-bit 4:2:2, tagged BT.709 limited range.
const PRORES_ARGS: [&str; 16] = [
    "-c:v",
    "prores_ks",
    "-profile:v",
    "3",
    "-vendor",
    "apl0",
    "-pix_fmt",
    "yuv422p10le",
    "-color_primaries",
    "bt709",
    "-color_trc",
    "bt709",
    "-colorspace",
    "bt709",
    "-color_range",
    "tv",
];

/// The tags a ProRes segment's frames end with: prores_ks writes the
/// frame's own colour properties, not the `-color_*` flags.
const PRORES_TAGS: &str =
    "setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709:range=tv";

/// Treat the prepared ProRes segment `seg` (`rendered` seconds, `size`
/// frames) as the subject-pop `p` asks, into `seg_NNN-bg.mov` beside it:
/// the same codec, size, frame count and colour tags, its picture blurred,
/// grey or dimmed ([`subject_pop::filter`]). It lives in the render's work
/// dir with the segments.
fn treat_segment(
    ffmpeg: &Path,
    seg: &Path,
    p: &SubjectPopParams,
    size: (u32, u32),
    rendered: f64,
) -> Result<PathBuf> {
    let treated = seg.with_file_name(format!(
        "{}-bg.mov",
        seg.file_stem().and_then(|s| s.to_str()).unwrap_or("seg")
    ));
    let done = subprocess::run(
        Command::new(ffmpeg)
            .args(["-y", "-v", "error", "-i"])
            .arg(seg)
            .args([
                "-vf",
                &format!("{},{PRORES_TAGS}", subject_pop::filter(p, size)),
            ])
            .arg("-an")
            .args(PRORES_ARGS)
            .arg(&treated),
        seg,
        TREAT_BUDGET.deadline(Some(rendered)),
    )?;
    note_stderr("treated copy", &done.stderr);
    Ok(treated)
}

/// The input of slot `slot`'s segment, read from `path`, `rendered`
/// seconds of it: from its in-point for a video, a still looped.
fn segment_input(cmd: &mut Command, slot: &Slot, path: &Path, rendered: f64) {
    match slot.kind {
        SlotKind::Video => {
            cmd.args(["-ss", &format!("{:.3}", slot.start)]);
        }
        SlotKind::Photo | SlotKind::PhotoScenic => {
            cmd.args(["-loop", "1"]);
        }
    }
    cmd.arg("-i")
        .arg(path)
        .args(["-t", &format!("{rendered:.3}")]);
}

/// The filter chain that frames, tone-maps, grades and converts slot `i`
/// into its segment (see [`prepare_segment`]), with the extra seconds the
/// segment runs past the slot's out-point. With `freeze`, the segment holds
/// that frame from there on.
#[allow(clippy::too_many_arguments)]
fn segment_filter(
    slots: &[Slot],
    i: usize,
    input: &Input,
    probe: Option<&eidetic_ingest::video::VideoProbe>,
    (width, height): (u32, u32),
    fit: Fit,
    look: Look,
    hold: f64,
    freeze: Option<usize>,
    tail_fade: bool,
    codec: SegmentCodec,
) -> (String, f64) {
    let slot = &slots[i];
    let fade = overlap_out(slots, i, probe);
    let extra = fade.max(hold);
    let rendered = slot.duration + extra;
    let mut vf = match slot.kind {
        SlotKind::Photo => format!(
            "{}{}",
            rotation_prefix(slot.rotate),
            // Paced by what plays as a plain slot (its overlap included),
            // so a covering effect's hold runs on at the zoom reached
            // instead of slowing the push-in where it is seen.
            ken_burns_filter(
                width,
                height,
                rendered,
                slot.duration + fade,
                zoom_room(input.picture, slot.rotate, (width, height))
            )
        ),
        SlotKind::Video | SlotKind::PhotoScenic => still_filter(slot, width, height, fit),
    };
    // A freeze-title's freeze: from frame `f` on (counted after the
    // framing's 30 fps), every frame is a copy of frame `f`, for as long as
    // the segment runs (its -t caps it). The frames before it are the ones
    // the slot shows without the freeze.
    if let Some(f) = freeze {
        vf.push_str(&format!(
            ",trim=end_frame={},tpad=stop_mode=clone:stop_duration={rendered:.3}",
            f + 1
        ));
    }
    // A held video can run out before its hold does: past its last frame it
    // repeats that frame (after the framing's fps=30, so the copies come
    // at the segment's rate) rather than ending early. Stills loop already.
    if slot.kind == SlotKind::Video && hold > fade {
        vf.push_str(&format!(
            ",tpad=stop_mode=clone:stop_duration={rendered:.3}"
        ));
    }
    // ProRes segments end converted to the BT.709 matrix (below), and every
    // conversion on the way reads an untagged frame as BT.601, swscale's
    // default. Untagged HD video is BT.709 by convention (what players
    // assume), so it is declared so first: read as BT.601, a red of
    // (192, 48, 32) came out (174, 30, 30). SD stays BT.601.
    if codec == SegmentCodec::ProRes
        && slot.kind == SlotKind::Video
        && probe.is_some_and(untagged_hd)
    {
        vf.insert_str(0, "setparams=colorspace=bt709,");
    }
    // After the framing, so the tone map runs at output size: on 4K60
    // iPhone footage, at full size it took a segment 2.5x as long, after
    // the scale 7% longer. Left as decoded, an HDR segment came out grey,
    // and tagged HLG, which the lossless join then gave the whole reel
    // when it opened it.
    if let Some(sdr) = probe.and_then(eidetic_ingest::video::hdr_to_sdr) {
        vf.push(',');
        vf.push_str(sdr);
    }
    // The grade works on the framed picture; RGB-only filters (curves,
    // colorbalance) are converted back to 4:2:0 (or ProRes's 4:2:2) just
    // below.
    if let Some(grade) = look.filter() {
        vf.push(',');
        vf.push_str(grade);
    }
    // Real phone footage carries non-square sample aspect ratios; the
    // concat/xfade filters refuse inputs whose SARs differ, so every
    // segment is squared here (found dogfooding on real trip media —
    // synthetic test sources are always 1:1 already).
    // Limited range out of every segment (see DELIVERY_PIX_FMT): JPEG
    // sources decode full-range, and the range must be converted, not
    // just retagged. ProRes segments are tagged BT.709 below, so their
    // data is converted to the BT.709 matrix here too: from BT.601 sources
    // (SD video, JPEG stills, read by their own tags) and from RGB frames
    // (RGB-only grades, PNG stills), which would otherwise be encoded with
    // swscale's BT.601 default.
    vf.push_str(match codec {
        SegmentCodec::H264 => ",scale=out_range=tv,format=yuv420p,setsar=1",
        SegmentCodec::ProRes => {
            ",scale=out_range=tv:out_color_matrix=bt709,format=yuv422p10le,setsar=1"
        }
    });
    // A flash into the slot, for the ffmpeg join: a white layer over the
    // segment's first frames at `strength * (1 - t/fade)`, on the
    // limited-range 4:2:0 picture (so white is Y 235 whatever the source),
    // ending with the slot's visible seconds so none of it reaches the joint
    // out. A ProRes segment is composed by the effects engine, which draws
    // the same flash itself.
    if let (SegmentCodec::H264, 1.., Transition::Flash { strength, fade }) =
        (codec, i, slot.transition_in)
    {
        vf.push_str(&format!(
            "[base];color=c=white@{strength:.3}:s={width}x{height}:r=30:d={d:.3},\
             format=yuva420p,fade=t=out:st=0:d={fade:.3}:alpha=1[white];\
             [base][white]overlay=eof_action=pass:format=yuv420",
            d = fade.min(slot.duration),
        ));
    }
    // Dip-to-black as an ENDING is the one place it always earns its
    // keep: with music, the video tail fades with the audio's fade.
    if i + 1 == slots.len() && tail_fade {
        let d = tail_fade_secs(slot);
        vf.push_str(&format!(
            ",fade=t=out:st={:.3}:d={d:.3}",
            (slot.duration - d).max(0.0)
        ));
    }
    // prores_ks writes the frame's own colour properties, not the
    // -color_* flags, so the frames are retagged BT.709 last: without it
    // an HLG source came out tagged HLG/BT.2020. This only tags: the tone
    // map converts HDR sources to BT.709, the scale above SDR ones.
    if codec == SegmentCodec::ProRes {
        vf.push(',');
        vf.push_str(PRORES_TAGS);
    }
    (vf, extra)
}

/// The music under a render: the track, where in it the reel starts, and
/// its beats on the reel's timeline (a project's stored grid, already
/// shifted by `start`), for effects that follow them.
#[derive(Debug, Clone, Copy)]
pub struct Music<'a> {
    pub track: &'a Path,
    pub start: f64,
    pub beats: Option<&'a [f64]>,
}

/// Every encode in a render ends in 4:2:0, limited-range H.264 (High
/// profile): what phones, Safari, QuickTime and upload pipelines accept.
/// Left to choose, libx264 kept full-range yuvj420p from JPEG photos and
/// went to 4:4:4 (High 4:4:4 Predictive) behind RGB-only filters, and the
/// lossless concat join carried either into the final file: every dogfood
/// reel since v0.8 came out 4:4:4.
const DELIVERY_PIX_FMT: [&str; 2] = ["-pix_fmt", "yuv420p"];

/// Lossless join for an all-cuts reel: the concat demuxer with `-c copy`.
fn concat_copy(
    ffmpeg: &Path,
    seg_paths: &[(PathBuf, f64)],
    workdir: &Path,
    extra: &[String],
    output: &Path,
    deadline: Duration,
) -> Result<()> {
    let mut list = String::new();
    for (p, _) in seg_paths {
        // concat-demuxer syntax; single quotes inside paths are escaped as '\''
        list.push_str(&format!(
            "file '{}'\n",
            p.display().to_string().replace('\'', "'\\''")
        ));
    }
    let list_path = workdir.join("concat.txt");
    std::fs::write(&list_path, list).context("write concat list")?;
    let done = subprocess::run(
        Command::new(ffmpeg)
            .args(["-y", "-v", "error", "-f", "concat", "-safe", "0"])
            .arg("-i")
            .arg(&list_path)
            .args(["-c", "copy"])
            .args(extra)
            .arg(output),
        output,
        deadline,
    )
    .context("ffmpeg concat failed")?;
    note_stderr("concat", &done.stderr);
    Ok(())
}

/// Join segments with per-joint transitions: hard cuts use the concat
/// filter, crossfades use xfade. One re-encode of the whole timeline.
///
/// Beat sync survives because each fading segment was rendered `fade` secs
/// LONGER than its slot: the dissolve consumes exactly that extension, so
/// every later cut still lands where the grid put it. xfade's offset is
/// therefore the sum of *nominal* durations so far, not of file lengths.
fn xfade_chain(
    ffmpeg: &Path,
    seg_paths: &[(PathBuf, f64)],
    slots: &[Slot],
    extra: &[String],
    output: &Path,
    deadline: Duration,
) -> Result<()> {
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-y", "-v", "error"]);
    for (p, _) in seg_paths {
        cmd.arg("-i").arg(p);
    }
    let mut graph = String::new();
    // xfade refuses inputs with mismatched timebases (mp4 segments carry
    // 1/15360 while filter outputs carry 1/1000000), so every input is
    // normalised to AVTB first.
    for i in 0..seg_paths.len() {
        graph.push_str(&format!("[{i}:v]settb=AVTB[s{i}];"));
    }
    let mut acc = "s0".to_string();
    let mut offset = slots[0].duration;
    for i in 1..seg_paths.len() {
        let out = format!("v{i}");
        let fade = seg_paths[i - 1].1;
        // The effects engine's composition draws the same xfade per joint.
        match compose::Joint::from(slots[i].transition_in).xfade_name() {
            Some(name) if fade > 0.0 => graph.push_str(&format!(
                "[{acc}][s{i}]xfade=transition={name}:duration={fade:.3}:offset={offset:.3}[{out}];"
            )),
            _ => graph.push_str(&format!("[{acc}][s{i}]concat=n=2:v=1:a=0[{out}];")),
        }
        offset += slots[i].duration;
        acc = out;
    }
    graph.pop(); // trailing ';'
    cmd.args(["-filter_complex", &graph])
        .args(["-map", &format!("[{acc}]")])
        .args(["-c:v", "libx264", "-preset", "veryfast"])
        .args(DELIVERY_PIX_FMT)
        .args(extra)
        .arg(output);
    let done =
        subprocess::run(&mut cmd, output, deadline).context("ffmpeg transition chain failed")?;
    note_stderr("transition chain", &done.stderr);
    Ok(())
}

/// Print what a successful pass reported at `-v error` (its last stretch,
/// once the pass ends), so problems ffmpeg recovered from stay visible.
fn note_stderr(pass: &str, stderr: &[u8]) {
    if !stderr.trim_ascii().is_empty() {
        eprintln!("ffmpeg {pass}: {}", subprocess::stderr_tail(stderr));
    }
}

/// The lines a `-loglevel level+…` run logged at error level or worse:
/// what the same run at `-v error` would have printed.
fn errors_only(stderr: &[u8]) -> String {
    let mut kept = String::new();
    for line in String::from_utf8_lossy(stderr).lines() {
        // `[aac @ 0x…] [error] …`: context tags, then the level's.
        let mut rest = line;
        let level = loop {
            let Some((tag, after)) = rest.strip_prefix('[').and_then(|r| r.split_once(']')) else {
                break None;
            };
            if !tag.contains(" @ ") {
                break Some(tag);
            }
            rest = after.trim_start();
        };
        if matches!(level, Some("error" | "fatal" | "panic")) {
            kept.push_str(line);
            kept.push('\n');
        }
    }
    kept
}

/// A failed `-loglevel level+…` run's error with its stderr tail cut to
/// the [`errors_only`] lines, so info output logged after the error (the
/// filters' reports, the output summary) does not bury it. A tail without
/// error lines is kept whole.
fn keep_error_lines(mut e: eidetic_ingest::Error) -> eidetic_ingest::Error {
    if let eidetic_ingest::Error::SubprocessFailed { stderr_tail, .. }
    | eidetic_ingest::Error::SubprocessTimeout { stderr_tail, .. } = &mut e
    {
        let errors = errors_only(stderr_tail.as_bytes());
        if !errors.is_empty() {
            *stderr_tail = errors.trim_end().to_string();
        }
    }
    e
}

/// What loudnorm reports when it finishes (`print_format=json`): its
/// input's integrated loudness (LUFS), true peak (dBTP), loudness range
/// (LU) and gating threshold (LUFS), and the mode it ran in.
#[derive(Debug, PartialEq)]
struct Loudnorm {
    i: f64,
    tp: f64,
    lra: f64,
    thresh: f64,
    mode: String,
}

/// loudnorm at the reel's targets, reporting as JSON; with `measured`, the
/// second pass applying the first pass's values.
fn loudnorm(measured: Option<&Loudnorm>) -> String {
    let mut filter =
        format!("loudnorm=I={LOUDNESS_I}:TP={LOUDNESS_TP}:LRA={LOUDNESS_LRA}:print_format=json");
    // loudnorm printed these with two decimals, so this gives its text back.
    if let Some(m) = measured {
        filter.push_str(&format!(
            ":measured_I={:.2}:measured_TP={:.2}:measured_LRA={:.2}:measured_thresh={:.2}\
             :linear=true",
            m.i, m.tp, m.lra, m.thresh
        ));
    }
    filter
}

/// The report loudnorm logged last in `stderr`. It comes after the
/// input's dump, whose tags may hold braces, so the last `{…}` is it.
/// Values are strings (`"-9.53"`, `"-inf"` for silence); NaN is refused.
fn parse_loudnorm(stderr: &[u8]) -> Option<Loudnorm> {
    #[derive(Deserialize)]
    struct Report {
        input_i: String,
        input_tp: String,
        input_lra: String,
        input_thresh: String,
        normalization_type: String,
    }
    let text = String::from_utf8_lossy(stderr);
    let open = text.rfind('{')?;
    let close = open + text[open..].find('}')?;
    let report: Report = serde_json::from_str(&text[open..=close]).ok()?;
    let num = |s: &str| s.trim().parse::<f64>().ok().filter(|v| !v.is_nan());
    Some(Loudnorm {
        i: num(&report.input_i)?,
        tp: num(&report.input_tp)?,
        lra: num(&report.input_lra)?,
        thresh: num(&report.input_thresh)?,
        mode: report.normalization_type,
    })
}

/// Measure the `total` seconds of `track` from `start` through `fades`,
/// read exactly as the audio mux reads them: the loudness the reel would
/// carry without normalisation. A failed run, or a report that cannot be
/// read, is an error naming the track.
fn measure_loudness(
    ffmpeg: &Path,
    track: &Path,
    start: f64,
    total: f64,
    fades: &str,
) -> Result<Loudnorm> {
    let done = subprocess::run(
        Command::new(ffmpeg)
            .args(["-hide_banner", "-nostats", "-v", "info"])
            .args(["-ss", &format!("{start:.3}")])
            .arg("-i")
            .arg(track)
            .args(["-map", "0:a:0"])
            .args(["-af", &format!("{fades},{}", loudnorm(None))])
            .args(["-t", &format!("{total:.3}"), "-f", "null", "-"]),
        track,
        MUX_BUDGET.deadline(Some(total)),
    )
    .with_context(|| {
        format!(
            "ffmpeg could not measure the loudness of the music {}",
            track.display()
        )
    })?;
    let unreadable = || {
        anyhow::anyhow!(
            "ffmpeg's loudness measurement of {} could not be read: {}",
            track.display(),
            subprocess::stderr_tail(&done.stderr)
        )
    };
    let measured = parse_loudnorm(&done.stderr).ok_or_else(unreadable)?;
    // Silence reads -inf throughout; a span loud enough to normalise must
    // have every value the second pass is given.
    if measured.i > QUIET_LUFS
        && ![measured.tp, measured.lra, measured.thresh]
            .iter()
            .all(|v| v.is_finite())
    {
        return Err(unreadable());
    }
    Ok(measured)
}

/// How many seconds past its out-point `slot` can actually extend, capped
/// at `want`. Photos loop forever; a video's length comes from its `probe`
/// (a project file may have been retimed by hand since planning). Under 0.15s a dissolve reads
/// as a glitch, so it degrades to a cut (0.0).
fn extendable_secs(
    slot: &Slot,
    want: f64,
    probe: Option<&eidetic_ingest::video::VideoProbe>,
) -> f64 {
    let avail = match slot.kind {
        SlotKind::Photo | SlotKind::PhotoScenic => want,
        SlotKind::Video => probe
            .and_then(|p| p.duration_secs)
            .map(|d| (d - slot.start - slot.duration).max(0.0))
            .unwrap_or(0.0)
            .min(want),
    };
    if avail < 0.15 { 0.0 } else { avail }
}

/// Seconds slot `i` must run past its out-point for an overlap transition
/// into the NEXT slot: the media the joint consumes, clamped to what
/// exists there (see [`extendable_secs`]); 0 for a cut or the last slot.
fn overlap_out(slots: &[Slot], i: usize, probe: Option<&eidetic_ingest::video::VideoProbe>) -> f64 {
    match slots.get(i + 1).map(|n| n.transition_in.secs()) {
        Some(secs) if secs > 0.0 => extendable_secs(&slots[i], secs, probe),
        _ => 0.0,
    }
}

/// A video slot's probe (its length bounds the overlap, its transfer
/// decides the tone map); None for photos or an unreadable file.
fn probe_video(slot: &Slot) -> Option<eidetic_ingest::video::VideoProbe> {
    match slot.kind {
        SlotKind::Video => eidetic_ingest::video::probe(&slot.source).ok().flatten(),
        SlotKind::Photo | SlotKind::PhotoScenic => None,
    }
}

/// The display size of what the render reads for `slot`: its recorded
/// geometry, else its `probe`'s.
fn picture_size(
    slot: &Slot,
    probe: Option<&eidetic_ingest::video::VideoProbe>,
) -> Option<(u32, u32)> {
    slot.geometry.map(|g| (g.width, g.height)).or_else(|| {
        let p = probe?;
        Some((
            u32::try_from(p.width?).ok()?,
            u32::try_from(p.height?).ok()?,
        ))
    })
}

/// Where each slot's face lands across a `size` frame (see
/// [`frame_focus`]), for the slots of an effect in `fx` that places faces
/// ([`EffectKind::places_faces`](eidetic_render::effects::EffectKind::places_faces));
/// None elsewhere. `probes` are the slots' probes, for a picture size no
/// recorded geometry gives.
fn panel_focus(
    slots: &[Slot],
    probes: &[Option<eidetic_ingest::video::VideoProbe>],
    fx: &[EffectUse],
    fit: Fit,
    size: (u32, u32),
) -> Vec<Option<f64>> {
    let mut focus = vec![None; slots.len()];
    for u in fx.iter().filter(|u| u.effect.kind().places_faces()) {
        for i in u.first - 1..u.last {
            let slot = &slots[i];
            if slot.kind == SlotKind::Video && slot.focus_x.is_some() {
                focus[i] = picture_size(slot, probes[i].as_ref())
                    .and_then(|d| frame_focus(slot, fit, size, d));
            }
        }
    }
    focus
}

/// How slot `slot` is framed under the reel's `fit`: exactly what
/// [`still_filter`] and the segment's Ken Burns do with it.
pub(crate) fn slot_fit(slot: &Slot, fit: Fit) -> Fit {
    match slot.kind {
        SlotKind::Video => fit.resolve(steered_focus(slot).is_some()),
        SlotKind::Photo => Fit::Cover,
        SlotKind::PhotoScenic => Fit::Blur,
    }
}

/// Whether a `w`x`h` picture, turned `turn_cw` degrees, fills a `fw`x`fh`
/// frame when framed as `framing`: a cover crop always does, a fitted one
/// (blur or pad) when its orientation matches the frame's. A square-ish
/// picture or frame (aspect 0.9..=1.1) has no orientation to miss. Only
/// orientation counts: a 4:3 shot in a 16:9 frame fills, with thin bars.
fn fills(framing: Fit, (w, h): (u32, u32), turn_cw: u16, (fw, fh): (u32, u32)) -> bool {
    if framing == Fit::Cover {
        return true;
    }
    let (w, h) = if turn_cw.is_multiple_of(180) {
        (w, h)
    } else {
        (h, w)
    };
    let squarish = |w: u32, h: u32| h > 0 && (0.9..=1.1).contains(&(f64::from(w) / f64::from(h)));
    squarish(w, h) || squarish(fw, fh) || (h > w) == (fh > fw)
}

/// Whether `slot` fills a `frame` reel under `fit` (see [`fills`]), from
/// its probed geometry and its turn. None when its size is unknown.
pub fn fills_frame(slot: &Slot, fit: Fit, frame: (u32, u32)) -> Option<bool> {
    let g = slot.geometry?;
    Some(fills(
        slot_fit(slot, fit),
        (g.width, g.height),
        slot.rotate,
        frame,
    ))
}

/// The cut-list mark of a slot that does not fill the frame: how it
/// renders instead. None when it fills or its size is unknown.
pub fn fill_mark(slot: &Slot, fit: Fit, frame: (u32, u32)) -> Option<String> {
    if fills_frame(slot, fit, frame)? {
        return None;
    }
    let shot = if frame.1 > frame.0 {
        "landscape shot letterboxed"
    } else {
        "portrait shot pillarboxed"
    };
    let fill = match slot_fit(slot, fit) {
        Fit::Pad => "between black bars",
        _ => "over a blurred fill",
    };
    Some(format!("{shot} {fill}"))
}

/// The plan note for the slots of a `frame` reel that do not fill it, or
/// None when every slot fills it (or its size is unknown).
pub fn fill_note(slots: &[Slot], fit: Fit, frame: (u32, u32)) -> Option<String> {
    let n = slots
        .iter()
        .filter(|s| fills_frame(s, fit, frame) == Some(false))
        .count();
    if n == 0 {
        return None;
    }
    let (shots, reel, boxed) = if frame.1 > frame.0 {
        ("landscape", "portrait", "letterboxed")
    } else {
        ("portrait", "landscape", "pillarboxed")
    };
    Some(format!(
        "{n} slot(s) are {shots} shots in a {reel} reel and render {boxed}: their queries \
         matched no other {reel} shot the reel could use, apart from any in doubt of being \
         sideways (marked in the cut list), received from someone else, badly exposed or \
         flagged by the screen"
    ))
}

/// The plan notes for slots that hold footage the planner defers: shots the
/// local screen flagged as junk or scored low, received footage, and
/// moments whose frame was clipped. Each slot is marked in the cut list. A
/// recipe fills each section from its own pool first, so a section can take
/// one while another section's pool still holds a camera shot.
pub fn deferral_note(slots: &[Slot]) -> Vec<String> {
    let screened = slots
        .iter()
        .filter(|s| s.screen.as_ref().is_some_and(Screen::is_marked))
        .count();
    let received = slots
        .iter()
        .filter(|s| {
            s.origin
                .as_ref()
                .is_some_and(|o| o.origin == Origin::Received)
        })
        .count();
    let clipped = slots.iter().filter(|s| s.exposure.is_some()).count();
    let mut notes = Vec::new();
    if screened > 0 {
        notes.push(format!(
            "{screened} slot(s) hold shots the screen flagged as junk or scored low (marked in \
             the cut list): their queries matched no other unused shot the reel could use, \
             apart from repeats"
        ));
    }
    if received > 0 {
        notes.push(format!(
            "{received} slot(s) are received footage (marked in the cut list): their queries \
             matched no other unused camera or unknown-source shot the reel could use, apart \
             from repeats, clipped frames and shots the screen flagged"
        ));
    }
    if clipped > 0 {
        notes.push(format!(
            "{clipped} slot(s) show a frame mostly near black or blown out (marked in the cut \
             list): their queries matched no other unused shot the reel could use, apart from \
             repeats and shots the screen flagged"
        ));
    }
    notes
}

/// Refuse an effect in `fx` that draws a cutout (a text-behind-subject, a
/// subject-pop) over a slot that is not cover-framed under `fit`: its
/// cutout needs the person at full frame, which pad and blur framing
/// shrink, and a blur or pad fill is already a treated background. Names
/// the cause and the fix.
pub(crate) fn require_cover(slots: &[Slot], fx: &[EffectUse], fit: Fit) -> Result<()> {
    for (k, i) in eidetic_render::effects::cutout_uses(fx) {
        if let Some(why) = cover_refusal(&slots[i], i + 1, fit) {
            bail!(
                "{}: it needs a cover-framed slot, and {why}",
                fx[k].name(k + 1)
            );
        }
    }
    Ok(())
}

/// Why slot number `n` is not cover-framed under `fit`, with the fix; None
/// when it is.
pub(crate) fn cover_refusal(slot: &Slot, n: usize, fit: Fit) -> Option<String> {
    if slot_fit(slot, fit) == Fit::Cover {
        return None;
    }
    Some(match (slot.kind, fit) {
        (SlotKind::PhotoScenic, _) => format!(
            "slot {n} is a scenic photo, which is blur-filled under any --frame; swap in a \
             video or a portrait photo"
        ),
        (_, Fit::Auto) => format!(
            "slot {n} is framed blur (frame auto and the clip has no face data); plan with \
             --frame cover, or swap in a shot with a face"
        ),
        (_, Fit::Blur) => {
            format!("slot {n} is framed blur (--frame blur); plan with --frame cover")
        }
        _ => format!(
            "slot {n} is framed pad (--frame pad, or auto on a landscape reel, which pads); \
             plan with --frame cover"
        ),
    })
}

/// How many frames an edit's check samples ([`Frames::Sample`]).
const SAMPLE_FRAMES: usize = 5;
/// Decoding and matting the frames of one slot, at about 3 frames a second
/// on a CPU: the render's pass over its segment, and the plan's and the
/// edit's checks, which decode every frame up to the last one they matte.
const MATTE_BUDGET: Budget = Budget::new(Duration::from_secs(300), 120.0);
/// Encoding one segment's cutout (VP9 with alpha, one thread).
const FG_BUDGET: Budget = Budget::new(Duration::from_secs(300), 120.0);

/// How many frames of a slot of `secs` show: the render's count at the
/// composition's 30 fps.
pub(crate) fn visible_frames(secs: f64) -> usize {
    ((secs * 30.0).round() as usize).max(1)
}

/// Which of a slot's visible frames a cutout effect's check mattes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Frames {
    /// Every visible frame: the frames the render checks, and the plan's
    /// check.
    Every,
    /// [`SAMPLE_FRAMES`] frames spread over the slot: an edit's quick
    /// check, which the render can still refuse on a frame between them.
    Sample,
    /// One frame: a freeze-title's frozen frame, the only one the render
    /// checks, so the plan and an edit check it alone.
    At(usize),
}

impl Frames {
    /// The frames a freeze-title holding its last `hold` seconds checks on
    /// a slot of `secs`.
    pub(crate) fn freeze(secs: f64, hold: f64) -> Frames {
        Frames::At(freeze_title::freeze_frame(secs, hold, 30))
    }

    /// The frame indices (0-based, at 30 fps) to check in a slot of
    /// `secs`, ascending and distinct.
    pub(crate) fn picks(self, secs: f64) -> Vec<usize> {
        let visible = visible_frames(secs);
        match self {
            Frames::At(f) => vec![f.min(visible - 1)],
            Frames::Every => (0..visible).collect(),
            Frames::Sample => {
                let mut picks: Vec<usize> = (0..SAMPLE_FRAMES)
                    .map(|j| (2 * j + 1) * visible / (2 * SAMPLE_FRAMES))
                    .collect();
                picks.dedup();
                picks
            }
        }
    }
}

/// One frame's measures for the text band from the frame and its
/// full-size matte `mask`: both measured on the analysis grid. The checks
/// and the render all go through here.
fn band_of(frame: &image::RgbImage, mask: &image::GrayImage) -> FrameBand {
    use image::imageops::{FilterType, resize};
    let (w, h) = frame.dimensions();
    let (aw, ah) = text_behind::analysis_size(w, h);
    let small = resize(frame, aw, ah, FilterType::Triangle);
    let small_mask = resize(mask, aw, ah, FilterType::Triangle);
    text_behind::measure(small.as_raw(), small_mask.as_raw(), aw, ah)
}

/// Fill `buf` from `r`; `Ok(false)` at a clean end of the stream.
fn read_frame(r: &mut impl std::io::Read, buf: &mut [u8]) -> std::io::Result<bool> {
    let mut got = 0;
    while got < buf.len() {
        match r.read(&mut buf[got..]) {
            Ok(0) if got == 0 => return Ok(false),
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    format!("a frame ended after {got} of {} bytes", buf.len()),
                ));
            }
            Ok(n) => got += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

/// Check, before anything is rendered, that a slot of `secs` can take the
/// text-behind-subject `p` at `size`: `bands` measures the slot's `frames`
/// picks (given ascending; it returns their bands in that order, fewer when
/// the footage ends early or when it stops at a frame
/// [`text_behind::frame_head_top`] refuses), and
/// [`text_behind::check_shot`] judges them, so
/// a refusal names the frame's time as the render's does. The one check the
/// plan ([`Frames::Every`]) and an edit ([`Frames::Sample`]) run; returns
/// the placement.
pub(crate) fn check_text_behind(
    secs: f64,
    frames: Frames,
    p: &TextBehindParams,
    size: (u32, u32),
    bands: impl FnOnce(&[usize]) -> Result<Vec<FrameBand>>,
) -> Result<text_behind::Placement> {
    let picks = frames.picks(secs);
    let bands = bands(&picks)?;
    anyhow::ensure!(!bands.is_empty(), "ffmpeg gave no frames to check");
    let frames: Vec<(f64, FrameBand)> = picks
        .iter()
        .zip(bands)
        .map(|(&n, band)| (n as f64 / 30.0, band))
        .collect();
    text_behind::check_shot(&frames, p, size).map_err(|r| anyhow::anyhow!("{r}"))
}

/// The bands of slot `i`'s frames `picks` (see [`slot_frames`]), each
/// matted with `matte` and measured, up to the first frame that cannot take
/// `p` on its own ([`text_behind::frame_head_top`]): the frame
/// [`text_behind::check_shot`] refuses whatever follows, so the rest are
/// not matted. Hands the model back with them, and with the person's share
/// of each of those frames ([`subject_pop::person_fraction`] of the same
/// matte).
#[allow(clippy::too_many_arguments)]
pub(crate) fn matte_bands(
    ffmpeg: &Path,
    slots: &[Slot],
    i: usize,
    input: &Input,
    fit: Fit,
    look: Look,
    size: (u32, u32),
    p: &TextBehindParams,
    picks: &[usize],
    matte: PersonMatte,
) -> Result<(PersonMatte, Vec<FrameBand>, Vec<f64>)> {
    let p = p.clone();
    let (matte, frames) = slot_frames(
        ffmpeg,
        slots,
        i,
        input,
        fit,
        look,
        size,
        picks,
        matte,
        move |m, n, frame| {
            let mask = m.matte(frame).map_err(|e| e.to_string())?;
            let share = subject_pop::person_fraction(mask.as_raw());
            let band = band_of(frame, &mask);
            Ok(
                match text_behind::frame_head_top(n as f64 / 30.0, &band, &p, size) {
                    Ok(_) => ControlFlow::Continue((band, share)),
                    Err(_) => ControlFlow::Break((band, share)),
                },
            )
        },
    )?;
    let (bands, shares) = frames.into_iter().unzip();
    Ok((matte, bands, shares))
}

/// Check, before anything is rendered, that a slot of `secs` can take a
/// subject-pop: `fractions` gives the person's share of the slot's `frames`
/// picks (given ascending; in that order, fewer when the footage ends early
/// or when it stops at a frame [`subject_pop::check_frame`] refuses), and
/// [`subject_pop::check_shot`] judges them, so a refusal names the frame's
/// time as the render's does.
pub(crate) fn check_subject_pop(
    secs: f64,
    frames: Frames,
    fractions: impl FnOnce(&[usize]) -> Result<Vec<f64>>,
) -> Result<()> {
    let picks = frames.picks(secs);
    let fractions = fractions(&picks)?;
    anyhow::ensure!(!fractions.is_empty(), "ffmpeg gave no frames to check");
    let frames: Vec<(f64, f64)> = picks
        .iter()
        .zip(fractions)
        .map(|(&n, f)| (n as f64 / 30.0, f))
        .collect();
    subject_pop::check_shot(&frames).map_err(|r| anyhow::anyhow!("{r}"))
}

/// The person's share of slot `i`'s frames `picks` (see [`slot_frames`]),
/// each matted with `matte`, up to the first frame
/// [`subject_pop::check_frame`] refuses: the rest are not matted. Hands
/// the model back with them.
#[allow(clippy::too_many_arguments)]
pub(crate) fn matte_fractions(
    ffmpeg: &Path,
    slots: &[Slot],
    i: usize,
    input: &Input,
    fit: Fit,
    look: Look,
    size: (u32, u32),
    picks: &[usize],
    matte: PersonMatte,
) -> Result<(PersonMatte, Vec<f64>)> {
    slot_frames(
        ffmpeg,
        slots,
        i,
        input,
        fit,
        look,
        size,
        picks,
        matte,
        |m, n, frame| {
            let mask = m.matte(frame).map_err(|e| e.to_string())?;
            let f = subject_pop::person_fraction(mask.as_raw());
            Ok(match subject_pop::check_frame(n as f64 / 30.0, f) {
                Ok(()) => ControlFlow::Continue(f),
                Err(_) => ControlFlow::Break(f),
            })
        },
    )
}

/// Slot `i`'s frames `picks` (ascending indices at 30 fps), read from
/// `input` ([`slot_input`]) and framed exactly as its effects-engine
/// segment would be (no encode) at `size`, each passed
/// to `f` with `state` and its index as it is decoded: one streamed ffmpeg
/// run that stops after the last pick, so only one frame is held at a time.
/// Returns the state and `f`'s results in pick order, up to and including
/// the one `f` breaks on (fewer when the footage ends early). The state is
/// lost with any error.
#[allow(clippy::too_many_arguments)]
fn slot_frames<S: Send + 'static, T: Send + 'static>(
    ffmpeg: &Path,
    slots: &[Slot],
    i: usize,
    input: &Input,
    fit: Fit,
    look: Look,
    size: (u32, u32),
    picks: &[usize],
    state: S,
    mut f: impl FnMut(&mut S, usize, &image::RgbImage) -> std::result::Result<ControlFlow<T, T>, String>
    + Send
    + 'static,
) -> Result<(S, Vec<T>)> {
    let slot = &slots[i];
    let probe = probe_video(slot);
    // As render prepares an overlay slot's segment: no hold, no tail fade.
    // A freeze-title's freeze changes no frame up to the frozen one.
    let (vf, extra) = segment_filter(
        slots,
        i,
        input,
        probe.as_ref(),
        size,
        fit,
        look,
        0.0,
        None,
        false,
        SegmentCodec::ProRes,
    );
    let vf = format!("{vf},scale=in_color_matrix=bt709:in_range=tv,format=rgb24");
    let last = picks.last().map_or(0, |&n| n + 1);
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-v", "error"]);
    segment_input(&mut cmd, slot, &input.path, slot.duration + extra);
    cmd.args(["-vf", &vf])
        .args(["-frames:v", &last.to_string()])
        .args(["-an", "-fps_mode", "passthrough", "-f", "rawvideo", "-"]);
    let (w, h) = size;
    let picks = picks.to_vec();
    let decoded = subprocess::run_with(
        &mut cmd,
        &slot.source,
        MATTE_BUDGET.deadline(Some(slot.duration + extra)),
        move |mut out| {
            let mut state = state;
            let mut buf = vec![0u8; (w * h * 3) as usize];
            let mut done = Vec::with_capacity(picks.len());
            // A break or a failure in `f` stops the work, not the read: the
            // decoder is drained so it ends cleanly and any error is ours.
            let mut failed: Option<(usize, String)> = None;
            let mut stopped = false;
            let mut n = 0;
            while read_frame(&mut out, &mut buf)? {
                if !stopped && picks.binary_search(&n).is_ok() {
                    let frame = image::RgbImage::from_raw(w, h, buf.clone())
                        .expect("a frame buffer holds w*h*3 bytes");
                    match f(&mut state, n, &frame) {
                        Ok(ControlFlow::Continue(t)) => done.push(t),
                        Ok(ControlFlow::Break(t)) => {
                            done.push(t);
                            stopped = true;
                        }
                        Err(e) => {
                            failed = Some((n, e));
                            stopped = true;
                        }
                    }
                }
                n += 1;
            }
            Ok((state, done, failed))
        },
    )
    .with_context(|| {
        format!(
            "ffmpeg could not decode slot {}: {}",
            i + 1,
            slot.describe()
        )
    })?;
    let (state, done, failed) = decoded.stdout;
    if let Some((n, e)) = failed {
        bail!("matting slot {} at {:.2} s: {e}", i + 1, n as f64 / 30.0);
    }
    Ok((state, done))
}

/// The cutout of the person over the prepared segment `seg` (`secs`: the
/// slot's visible seconds and the segment's rendered ones), for the use
/// `who`: decode every frame, matte it (into a mask dir beside the
/// segment) and `measure` the visible ones (seconds into the slot, frame,
/// matte); `judge` the shot over all of them (seconds and measure); then
/// encode the segment's own colour with the matte as alpha into
/// `seg_NNN-fg.webm` (VP9, yuva420p, BT.709) and remove the masks. A
/// measure that breaks stops the matting there: it marks a frame `judge`
/// must refuse. Hands the model back with the cutout's path and what
/// `judge` returned. Refusals name the slot, the use and the reason.
///
/// With `freeze` (a freeze-title's frame, from which on the segment holds
/// that one frame), only that frame is matted and measured: the frames
/// before it get a blank matte, so no person is cut out of the moving
/// shot, and the frames after it share its matte.
#[allow(clippy::too_many_arguments)]
fn cutout<M: Send + 'static, R>(
    ffmpeg: &Path,
    seg: &Path,
    (visible, rendered): (f64, f64),
    who: &str,
    size: (u32, u32),
    matte: PersonMatte,
    freeze: Option<usize>,
    mut measure: impl FnMut(f64, &image::RgbImage, &image::GrayImage) -> ControlFlow<M, M>
    + Send
    + 'static,
    judge: impl FnOnce(&[(f64, M)]) -> std::result::Result<R, String>,
) -> Result<(PersonMatte, PathBuf, R)> {
    let masks = seg.with_extension("mask");
    std::fs::create_dir_all(&masks).with_context(|| format!("create {}", masks.display()))?;
    let (w, h) = size;
    // Outside the `%05d.png` sequence the encoder reads.
    let blank = masks.join("blank.png");
    if freeze.is_some_and(|f| f > 0) {
        image::GrayImage::new(w, h)
            .save(&blank)
            .with_context(|| format!("write {}", blank.display()))?;
    }
    // The frames the plan's check judges, by the same count.
    let visible = visible_frames(visible);
    let dir = masks.clone();
    let decoded = subprocess::run_with(
        Command::new(ffmpeg)
            .args(["-v", "error", "-i"])
            .arg(seg)
            .args([
                "-vf",
                "scale=in_color_matrix=bt709:in_range=tv,format=rgb24",
            ])
            .args(["-an", "-f", "rawvideo", "-"]),
        seg,
        MATTE_BUDGET.deadline(Some(rendered)),
        move |mut out| {
            let mut matte = matte;
            let mut buf = vec![0u8; (w * h * 3) as usize];
            let mut measures = Vec::new();
            // A matting failure or a break stops the matting, not the read:
            // the decoder is drained so it ends cleanly and any error is ours.
            let mut failed: Option<(usize, String)> = None;
            let mut stopped = false;
            let mut n = 0;
            while read_frame(&mut out, &mut buf)? {
                if !stopped {
                    let path = dir.join(format!("{n:05}.png"));
                    let saved = match freeze {
                        Some(f) if n != f => {
                            let from = if n < f {
                                blank.clone()
                            } else {
                                dir.join(format!("{f:05}.png"))
                            };
                            std::fs::hard_link(&from, &path)
                                .or_else(|_| std::fs::copy(&from, &path).map(drop))
                                .map(|()| None)
                                .map_err(|e| e.to_string())
                        }
                        _ => {
                            let frame = image::RgbImage::from_raw(w, h, buf.clone())
                                .expect("a frame buffer holds w*h*3 bytes");
                            matte
                                .matte(&frame)
                                .map_err(|e| e.to_string())
                                .and_then(|mask| {
                                    mask.save(&path).map_err(|e| e.to_string())?;
                                    Ok(Some((frame, mask)))
                                })
                        }
                    };
                    match saved {
                        Ok(Some((frame, mask))) if n < visible => {
                            let at = n as f64 / 30.0;
                            match measure(at, &frame, &mask) {
                                ControlFlow::Continue(m) => measures.push((at, m)),
                                ControlFlow::Break(m) => {
                                    measures.push((at, m));
                                    stopped = true;
                                }
                            }
                        }
                        Ok(_) => {}
                        Err(e) => {
                            failed = Some((n, e));
                            stopped = true;
                        }
                    }
                }
                n += 1;
            }
            Ok((matte, measures, failed, stopped))
        },
    )
    .with_context(|| format!("{who}: ffmpeg could not decode {}", seg.display()))?;
    let (matte, measures, failed, stopped) = decoded.stdout;
    if let Some((n, e)) = failed {
        bail!("{who}: matting frame {n} of {}: {e}", seg.display());
    }
    anyhow::ensure!(
        !measures.is_empty(),
        "{who}: {} has no frames",
        seg.display()
    );
    let judged = judge(&measures).map_err(|r| anyhow::anyhow!("{who}: {r}"))?;
    // The masks after a break were never made.
    anyhow::ensure!(
        !stopped,
        "{who}: the matting stopped at a frame the shot check passed"
    );
    let cutout = encode_cutout(ffmpeg, seg, &masks, rendered)
        .with_context(|| format!("{who}: ffmpeg could not encode the cutout"))?;
    std::fs::remove_dir_all(&masks).with_context(|| format!("remove {}", masks.display()))?;
    Ok((matte, cutout, judged))
}

/// Encode the segment `seg` with the matte frames in `masks`
/// (`00000.png`, … one per frame) as its alpha into `seg_NNN-fg.webm`
/// beside it: VP9, yuva420p, tagged BT.709 limited range.
fn encode_cutout(ffmpeg: &Path, seg: &Path, masks: &Path, rendered: f64) -> Result<PathBuf> {
    let cutout = seg.with_file_name(format!(
        "{}-fg.webm",
        seg.file_stem().and_then(|s| s.to_str()).unwrap_or("seg")
    ));
    let done = subprocess::run(
        Command::new(ffmpeg)
            .args(["-y", "-v", "error", "-i"])
            .arg(seg)
            .args(["-framerate", "30", "-i"])
            .arg(masks.join("%05d.png"))
            // The frames are tagged too: the muxer takes its colour
            // description from them, not only from the options below.
            .args([
                "-filter_complex",
                "[1:v]format=gray[a];[0:v][a]alphamerge,format=yuva420p,\
                 setparams=range=tv:color_primaries=bt709:color_trc=bt709:colorspace=bt709",
            ])
            // One thread and no alt-ref frames: alpha survives, and two
            // renders of the same segment encode the same.
            .args([
                "-c:v",
                "libvpx-vp9",
                "-pix_fmt",
                "yuva420p",
                "-crf",
                "12",
                "-b:v",
                "0",
            ])
            .args(["-deadline", "good", "-cpu-used", "4"])
            .args(["-threads", "1", "-row-mt", "0", "-auto-alt-ref", "0"])
            .args(["-color_primaries", "bt709", "-color_trc", "bt709"])
            .args(["-colorspace", "bt709", "-color_range", "tv", "-an"])
            .arg(&cutout),
        seg,
        FG_BUDGET.deadline(Some(rendered)),
    )?;
    note_stderr("cutout", &done.stderr);
    Ok(cutout)
}

/// `e` from [`refuse_nested_joints`], with its advice fitted to `fx`: the
/// usual way out, the ffmpeg engine, cannot draw effects, so a project with
/// effects is told to shorten the transition or remove them instead.
fn joint_refusal(e: anyhow::Error, fx: &[EffectUse]) -> anyhow::Error {
    match e.downcast_ref() {
        Some(eidetic_render::Error::UnsupportedJoint { segment, reason }) if !fx.is_empty() => {
            anyhow::anyhow!(
                "the effects engine cannot render the joint into segment {segment}: \
                 {reason}; this project has effects, which only the effects engine \
                 draws, so shorten that transition (or make it a cut), or remove the \
                 effects and render with --engine ffmpeg"
            )
        }
        _ => e,
    }
}

/// Refuse, before anything is encoded, a joint the effects engine cannot
/// draw: one that outlasts the slot it enters, so it would overlap the next
/// joint (ffmpeg nests two xfades there). Probes only the video slots that
/// feed such a joint, since their real overlap may be shorter.
fn refuse_nested_joints(slots: &[Slot]) -> Result<()> {
    for i in 1..slots.len() {
        let want = slots[i].transition_in.secs();
        // The overlap never exceeds the transition asked for, so only these
        // joints can fail the check, and only their video slots need a probe.
        if compose::check_joint(i + 1, want, slots[i].duration).is_ok() {
            continue;
        }
        let prev = &slots[i - 1];
        let overlap = extendable_secs(prev, want, probe_video(prev).as_ref());
        compose::check_joint(i + 1, overlap, slots[i].duration)?;
    }
    Ok(())
}

/// Shortest span a cut may make; absorbs very fast tempi.
const MIN_SPAN: f64 = 0.6;

/// Shortest slot a plan or an edit may make: anything shorter reads as a
/// glitch. The beat planner never cuts a span under [`MIN_SPAN`] at any
/// tempo, so only edge cases (a reel shorter than a span, a narration's
/// tail, a retime by hand) come near it, and one beat at the fastest
/// tempo the Ellis tracker reports (180 BPM, 0.33 s) still clears it.
pub const MIN_SLOT_SECS: f64 = 0.3;

/// One music span the planner fills with one shot.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Span {
    pub start: f64,
    pub end: f64,
    /// The cut into this span lands on an *inferred* downbeat. Always false
    /// for Ellis grids: their bars are a guess, and nothing downstream may
    /// treat them as real.
    pub on_downbeat: bool,
}

/// Cut spans from a beat grid. With inferred downbeats (goals-v0.9.md
/// phase 2) they are bar-quantized: one span per bar, split at the middle
/// beat in high-energy sections, whatever the meter — a 3-beat bar is a
/// 3-beat span, and pickup beats before the first bar become their own
/// lead-in (or merge into the first bar when too short to hold a shot).
/// Without them (Ellis) each span starts on a beat and runs 4 beats in
/// normal sections, 2 in high-energy ones — the convention auto-editors
/// converge on. Either way a 0.6 s floor absorbs very fast tempi and spans
/// stop at `total_secs`.
pub fn beat_spans(grid: &BeatGrid, total_secs: f64) -> Vec<Span> {
    if grid.downbeats_inferred() && !grid.downbeats.is_empty() {
        return bar_spans(grid, total_secs);
    }
    pulse_spans(grid, total_secs)
        .into_iter()
        .map(|(start, end)| Span {
            start,
            end,
            on_downbeat: false,
        })
        .collect()
}

/// Bar-quantized spans over inferred downbeats; see [`beat_spans`].
fn bar_spans(grid: &BeatGrid, total_secs: f64) -> Vec<Span> {
    // A downbeat this close to t=0 means the reel opens on the bar line.
    const OPENS_ON_BAR: f64 = 0.1;
    let (beats, bars) = (&grid.beats, &grid.downbeats);
    let bar_time = |k: usize| {
        bars.get(k)
            .map_or(total_secs, |&i| beats[i].min(total_secs))
    };

    // Candidate cut points: each bar line, plus the middle beat of a
    // high-energy bar when both halves can hold a shot.
    let mut cuts: Vec<(f64, bool)> = Vec::new();
    for (k, &i) in bars.iter().enumerate() {
        let start = beats[i];
        if start >= total_secs {
            break;
        }
        cuts.push((start, true));
        if grid.is_high_energy(start) {
            let next = bars.get(k + 1).copied().unwrap_or(beats.len());
            let mid = i + (next - i).div_ceil(2);
            if mid < next {
                let t = beats[mid];
                if t - start >= MIN_SPAN && bar_time(k + 1) - t >= MIN_SPAN && t < total_secs {
                    cuts.push((t, false));
                }
            }
        }
    }

    // The pickup: beats before the first bar are a lead-in span of their
    // own, unless too short, in which case the first bar starts at 0.
    let mut bounds: Vec<(f64, bool)> = match cuts.first() {
        Some(&(t0, _)) if t0 < MIN_SPAN => {
            cuts.remove(0);
            vec![(0.0, t0 < OPENS_ON_BAR)]
        }
        _ => vec![(0.0, false)],
    };
    for (t, on_downbeat) in cuts {
        let last = bounds.last().map_or(0.0, |b| b.0);
        if t - last >= MIN_SPAN {
            bounds.push((t, on_downbeat));
        }
    }

    let mut spans: Vec<Span> = bounds
        .windows(2)
        .map(|w| Span {
            start: w[0].0,
            end: w[1].0,
            on_downbeat: w[0].1,
        })
        .collect();
    let (last, on_downbeat) = bounds[bounds.len() - 1];
    if total_secs - last >= MIN_SPAN || spans.is_empty() {
        spans.push(Span {
            start: last,
            end: total_secs,
            on_downbeat,
        });
    }
    spans
}

/// The every-N-beats spans for grids without inferred bars.
fn pulse_spans(grid: &BeatGrid, total_secs: f64) -> Vec<(f64, f64)> {
    let mut spans = Vec::new();
    let beats = &grid.beats;
    if beats.is_empty() {
        return spans;
    }
    let mut i = 0usize;
    while i < beats.len() {
        let start = beats[i];
        if start >= total_secs {
            break;
        }
        let step = if grid.is_high_energy(start) { 2 } else { 4 };
        let mut j = (i + step).min(beats.len());
        // Absorb beats until the span clears the floor (very fast tempi).
        while j < beats.len() && beats[j] - start < MIN_SPAN {
            j += 1;
        }
        let end = if j < beats.len() {
            beats[j]
        } else {
            total_secs
        };
        let end = end.min(total_secs);
        if end - start >= MIN_SPAN || spans.is_empty() {
            spans.push((start, end));
        }
        if j == i {
            break;
        }
        i = j;
    }
    // Lead-in before the first beat merges into the first span.
    if let Some(first) = spans.first_mut() {
        first.0 = 0.0;
    }
    spans
}

/// Fewer cuts when the footage is thin: while `spans` outnumber the
/// `clips` that could fill them, merge a split back into one shot. On bar
/// grids that is a high-energy bar's two halves; on beat grids, two
/// consecutive 2-beat hot spans. The merges are spread evenly through the
/// candidates, so the drops keep some fast cuts rather than going all-slow
/// at one end. Found on a real 27-clip iPhone library: a 30 s reel on a loud
/// track cut every 0.92 s for 22 of its 27 shots and showed 10 clips twice,
/// where a person editing would hold each clip for a bar.
pub fn fit_supply(spans: Vec<Span>, grid: &BeatGrid, clips: usize) -> Vec<Span> {
    let excess = spans.len().saturating_sub(clips.max(1));
    if excess == 0 {
        return spans;
    }
    let candidates: Vec<usize> = if grid.downbeats_inferred() && !grid.downbeats.is_empty() {
        // A span after the first that starts off the bar line is a bar's
        // second half (the first span is a pickup, or a bar that absorbed one).
        (0..spans.len().saturating_sub(1))
            .filter(|&i| !spans[i + 1].on_downbeat)
            .collect()
    } else {
        // 2-beat spans are the ones that START hot (pulse_spans' rule); a
        // 4-beat span whose midpoint falls in a drop is not one, and pairing
        // it would push every later cut off the 4-beat phrase.
        let starts_hot = |i: usize| grid.is_high_energy(spans[i].start);
        let mut pairs = Vec::new();
        let mut i = 0;
        while i + 1 < spans.len() {
            if starts_hot(i) && starts_hot(i + 1) {
                pairs.push(i);
                i += 2;
            } else {
                i += 1;
            }
        }
        pairs
    };
    let m = excess.min(candidates.len());
    if m == 0 {
        return spans;
    }
    // m of the candidates, evenly spaced (distinct, as candidates/m >= 1).
    let merge: Vec<usize> = (0..m)
        .map(|k| candidates[(2 * k + 1) * candidates.len() / (2 * m)])
        .collect();
    let mut out = Vec::with_capacity(spans.len() - m);
    let mut i = 0;
    while i < spans.len() {
        if merge.contains(&i) {
            out.push(Span {
                end: spans[i + 1].end,
                ..spans[i]
            });
            i += 2;
        } else {
            out.push(spans[i]);
            i += 1;
        }
    }
    out
}

/// How many different assets the `pools`' strong prefixes hold that are
/// [`long_enough`] for the `shortest` span: about the most shots a reel can
/// cut without showing a clip twice. [`plan_sections`] applies the same
/// rule to moments, over the spans left after [`fit_supply`].
pub fn distinct_clips<'a>(
    pools: impl IntoIterator<Item = &'a [SearchResult]>,
    shortest: f64,
) -> usize {
    let mut seen = std::collections::HashSet::new();
    for pool in pools {
        for r in strong_prefix(pool) {
            if long_enough(r, shortest) {
                seen.insert(r.id);
            }
        }
    }
    seen.len()
}

/// The length of the shortest of `spans` (infinite when there are none).
pub fn shortest_span(spans: &[Span]) -> f64 {
    spans
        .iter()
        .map(|s| s.end - s.start)
        .fold(f64::INFINITY, f64::min)
}

/// Seconds a crossfade takes at an energy-section boundary.
const SECTION_FADE_SECS: f64 = 0.5;

/// Beat-synced plan: each music span gets one shot, taken in score order
/// with the same weak-tail rules as [`plan`]. A video hit fills its span
/// exactly (sync beats scene purity: if the shot's scene is shorter than
/// the span, the clip crosses the boundary rather than breaking the grid),
/// and a clip with less footage than the span is passed over
/// ([`plan_sections`]); photos hold for the span. When the pool holds fewer
/// distinct clips than there are spans, [`fit_supply`] first merges split
/// bars back; the reel ends early only if strong shots still run out.
///
/// Joints where the music crosses an energy-section boundary are marked as
/// crossfades (the cut vocabulary's one softener): the eye reads the
/// dissolve as "the song changed here".
///
/// Music structure shapes the assignment (goals-v0.8.md phase 0.5): the
/// hero shots are saved for the drops. Each high-energy section's hero span
/// gets the best remaining hit; every other span takes the rest in score
/// order — so the reel still opens strong, but its strongest moment lands
/// where the song peaks. With inferred downbeats the hero span is the
/// first span that starts on a bar line inside the section (a pickup,
/// half-bar, or a bar that begins before the drop is passed over); with
/// Ellis grids it is simply the section's first span.
///
/// Quality signals (goals-v0.9.md phase 2) refine the choice without
/// widening the pool: every pick comes from the same strong prefix, so the
/// semantic floor (and whatever filters produced `results`) still binds.
/// High-energy spans value measured motion ([`MOTION_WEIGHT`]) alongside
/// score, and repeats and flawed shots are deferred as [`pick`] orders
/// them. With empty `signals`, every shot from one day (or none dated) and
/// no video twice in `results`, the plan is exactly the score-order plan;
/// otherwise it spreads over its days and clips as [`plan_sections`] does.
pub fn plan_synced(
    results: &[SearchResult],
    grid: &BeatGrid,
    total_secs: f64,
    scenes: &HashMap<AssetId, Vec<f64>>,
    focus: &HashMap<AssetId, f64>,
    signals: &Signals,
) -> Cut {
    let spans = beat_spans(grid, total_secs);
    let clips = distinct_clips([results], shortest_span(&spans));
    let spans = fit_supply(spans, grid, clips);
    let hot = hot_spans(&spans, grid);
    // One pool, two sections: calm spans and hot ones (motion-weighted).
    let calm = SectionPrefs {
        motion: Lean::Any,
        faces: Lean::Any,
        transition: Transition::Cut,
    };
    let section: Vec<usize> = hot.iter().map(|&h| usize::from(h)).collect();
    plan_sections(&SectionPlan {
        spans: &spans,
        section: &section,
        pools: &[results, results],
        prefs: &[
            calm,
            SectionPrefs {
                motion: Lean::Prefer,
                ..calm
            },
        ],
        priority: &hero_spans(&spans, &hot, grid),
        scenes,
        focus,
        signals,
        by_time: false,
    })
}

/// How far into a reel its first drop should land when the music start is
/// chosen automatically: a third of the way in leaves a build-up worth
/// having and most of the reel on the drop.
pub const DROP_AT: f64 = 0.3;

/// Track kept past the reel's end when the music start is chosen.
pub const MUSIC_SLACK: f64 = 4.0;

/// The shortest high-energy section [`music_start`] aims a reel at.
pub fn substantial_drop(reel_secs: f64) -> f64 {
    8.0f64.min(reel_secs * DROP_AT)
}

/// Where in the track a `reel_secs` reel should start its music: on the
/// bar line that puts the first substantial high-energy section (at least
/// 8 s, or 30% of the reel if that is shorter) about [`DROP_AT`] of the way
/// in. Most songs spend their first half minute on an intro, so a reel cut
/// from 0:00 often never reaches the drop (the dogfood track's first long
/// one starts at 26 s). 0 when the track has no such section or the drop
/// is already early enough. The start is never so late that less than the
/// reel plus [`MUSIC_SLACK`] of track remains, so an edit that lengthens
/// the reel keeps its music and its fade-out. With Ellis grids the "bar
/// line" is the every-4th-beat guess.
pub fn music_start(grid: &BeatGrid, reel_secs: f64, track_secs: f64) -> f64 {
    let substantial = substantial_drop(reel_secs);
    let Some(&(drop, _)) = grid.high_energy.iter().find(|(a, b)| b - a >= substantial) else {
        return 0.0;
    };
    let latest = (track_secs - reel_secs - MUSIC_SLACK).max(0.0);
    let want = (drop - reel_secs * DROP_AT).min(latest);
    if want <= MIN_SPAN {
        return 0.0;
    }
    // The bar line at or before the wanted start, so the cut grid and the
    // music both begin on a "one"; a beat when bars are unknown.
    let latest_at_or_before = |times: &mut dyn Iterator<Item = f64>| {
        times
            .filter(|&t| t <= want)
            .fold(None, |m: Option<f64>, t| Some(m.map_or(t, |m| m.max(t))))
    };
    let mut bars = grid
        .downbeats
        .iter()
        .filter_map(|&i| grid.beats.get(i).copied());
    latest_at_or_before(&mut bars)
        .or_else(|| latest_at_or_before(&mut grid.beats.iter().copied()))
        .unwrap_or(0.0)
}

/// Spans of `secs` each over `total_secs`, for a reel without a beat grid;
/// a remainder too short to hold a shot joins the last span.
pub fn fixed_spans(total_secs: f64, secs: f64) -> Vec<Span> {
    let mut spans = Vec::new();
    let mut t = 0.0;
    while t < total_secs - 1e-9 {
        let mut end = (t + secs).min(total_secs);
        if total_secs - end < MIN_SPAN {
            end = total_secs;
        }
        spans.push(Span {
            start: t,
            end,
            on_downbeat: false,
        });
        t = end;
    }
    spans
}

/// How long each shot holds in a reel without music.
pub const UNSYNCED_SHOT_SECS: f64 = PHOTO_CLIP_SECS;

/// Which spans lie in a high-energy section of the music (by midpoint).
pub fn hot_spans(spans: &[Span], grid: &BeatGrid) -> Vec<bool> {
    spans
        .iter()
        .map(|s| grid.is_high_energy((s.start + s.end) / 2.0))
        .collect()
}

/// The hero span of each run of hot spans: where a drop's best shot goes.
/// A run is "hot" by span midpoints, so its first span can start before the
/// section does (a bar straddling the drop). With real bars the hero goes
/// on the first bar line *inside* the section — possibly the span right
/// after the run, when the section ends before that bar's midpoint.
pub fn hero_spans(spans: &[Span], hot: &[bool], grid: &BeatGrid) -> Vec<usize> {
    let n = spans.len();
    let mut heroes = Vec::new();
    let mut i = 0;
    while i < n {
        if !hot[i] {
            i += 1;
            continue;
        }
        let run_end = (i..n).find(|&j| !hot[j]).unwrap_or(n);
        let hero = if grid.downbeats_inferred() {
            let starts_hot = |j: &usize| grid.is_high_energy(spans[*j].start);
            (i..(run_end + 1).min(n))
                .filter(starts_hot)
                .find(|&j| spans[j].on_downbeat)
                .or_else(|| (i..run_end).find(starts_hot))
                .unwrap_or(i)
        } else {
            i
        };
        heroes.push(hero);
        i = run_end;
    }
    heroes
}

/// Prefer, avoid, or not care (recipe sections lean on faces and motion).
pub use crate::recipe::Lean;

/// How much a section's face preference moves a candidate, on the same
/// scale as [`MOTION_WEIGHT`]: a shot with faces in a section that prefers
/// them gains this over an equal-scoring one without.
pub const FACE_WEIGHT: f64 = 0.2;

/// What a section asks of the shots that fill its spans.
#[derive(Debug, Clone, Copy)]
pub struct SectionPrefs {
    /// Lean towards moving footage or stills ([`MOTION_WEIGHT`]).
    pub motion: Lean,
    /// Lean towards or away from shots with faces ([`FACE_WEIGHT`]).
    pub faces: Lean,
    /// The joint between two shots of this section. Joints between
    /// sections are always a [`SECTION_FADE_SECS`] crossfade.
    pub transition: Transition,
}

/// Everything [`plan_sections`] plans from.
pub struct SectionPlan<'a> {
    /// The music spans, in timeline order.
    pub spans: &'a [Span],
    /// Which section fills each span.
    pub section: &'a [usize],
    /// Each section's search hits, best first. Sections may share a pool.
    pub pools: &'a [&'a [SearchResult]],
    pub prefs: &'a [SectionPrefs],
    /// Spans filled before all others, in this order (the drops' heroes,
    /// the hook): they get the first pick of their pools. The rest follow
    /// in timeline order.
    pub priority: &'a [usize],
    pub scenes: &'a HashMap<AssetId, Vec<f64>>,
    pub focus: &'a HashMap<AssetId, f64>,
    pub signals: &'a Signals,
    /// Story order (a recipe's `"order": "time"`): once chosen, the shots
    /// go in the order they were taken; see [`order_by_time`].
    pub by_time: bool,
}

/// Story order: the chosen hits go in the order they were taken, so a trip
/// reel runs from the first morning to the last night instead of by match
/// score. It reorders hits, not cut slots, so each moved clip is cut afresh
/// for its new span (on its scene boundary, inside its file). The hook, the
/// spans in `keep` (each drop's hero) and the last filled span keep their
/// hit, as does a hit with no capture time; two moments of one video sort by
/// capture time plus their offset into it. Hits trade only between spans
/// whose lengths chain within a frame (bars come out 0.92 or 0.94 s), which
/// keeps each clip's footage close to what it was chosen for; the beat sync
/// holds regardless, since every span keeps its own length. A hit moves
/// only when it is [`long_enough`] for every span of its chain, and a span
/// next to an empty one (which [`plan_sections`] joins to its neighbour)
/// keeps its hit. Shots of one
/// section can land in another's spans. Photo capture times are EXIF local
/// time stored as UTC while video times are real UTC (#99), so on a trip
/// away from UTC photos and videos interleave a few hours off. On the trip
/// library this took a 27-shot montage from 11 steps back in time to 3.
fn order_by_time(hits: &mut [Option<&SearchResult>], spans: &[Span], keep: &[usize]) {
    let Some(last) = hits.iter().rposition(Option::is_some) else {
        return;
    };
    let at = |h: &SearchResult| {
        h.date_taken
            .map(|d| d.timestamp_millis() as f64 / 1000.0 + h.frame_ts.unwrap_or(0.0))
    };
    let len = |i: usize| spans[i].end - spans[i].start;
    let next_to_gap = |i: usize| hits[i - 1].is_none() || hits[i + 1].is_none();
    let movable: Vec<usize> = (1..last)
        .filter(|&i| !keep.contains(&i) && !next_to_gap(i) && hits[i].and_then(at).is_some())
        .collect();
    for mut positions in length_chains(movable, spans) {
        let longest = positions.iter().map(|&i| len(i)).fold(0.0, f64::max);
        positions.retain(|&i| hits[i].is_some_and(|h| long_enough(h, longest)));
        positions.sort_unstable();
        let mut moved: Vec<&SearchResult> = positions
            .iter()
            .map(|&i| hits[i].expect("movable spans hold a hit"))
            .collect();
        moved.sort_by(|a, b| {
            at(a)
                .expect("movable hits are dated")
                .total_cmp(&at(b).expect("movable hits are dated"))
        });
        for (&i, h) in positions.iter().zip(moved) {
            hits[i] = Some(h);
        }
    }
}

/// One video frame, plus slack for float error: how close two span lengths
/// must be for their spans to trade shots.
const FRAME: f64 = 1.0 / 30.0 + 1e-6;

/// `positions` grouped into chains of span lengths, each within a [`FRAME`]
/// of the previous one when sorted by length (bars come out 0.92 or 0.94
/// s): the spans that may trade shots and keep each clip's footage close to
/// what it was chosen for.
fn length_chains(mut positions: Vec<usize>, spans: &[Span]) -> Vec<Vec<usize>> {
    let len = |i: usize| spans[i].end - spans[i].start;
    positions.sort_by(|&a, &b| len(a).total_cmp(&len(b)));
    let mut chains: Vec<Vec<usize>> = Vec::new();
    for i in positions {
        match chains.last_mut() {
            Some(g) if len(i) - len(*g.last().expect("chains are never empty")) <= FRAME => {
                g.push(i)
            }
            _ => chains.push(vec![i]),
        }
    }
    chains
}

/// Two neighbouring slots showing one video, which a plan with few clips
/// can still make, are parted by one swap: one of the pair trades shots
/// with the nearest span of its length chain ([`length_chains`]) whose shot
/// is [`long_enough`] for it (and it for that span) and where the swap
/// makes no new pair. The hook, the spans in `keep` (heroes), the last
/// filled span and any span next to an empty one (which [`plan_sections`]
/// joins to its neighbour) keep their shots, so a pair on either side of an
/// empty span stays. With `section`, a shot trades only within its own
/// section. A pair with no such swap stays. The beat sync holds, since
/// every span keeps its own length.
fn part_neighbours(
    hits: &mut [Option<&SearchResult>],
    spans: &[Span],
    keep: &[usize],
    section: Option<&[usize]>,
) {
    let Some(last) = hits.iter().rposition(Option::is_some) else {
        return;
    };
    let len = |i: usize| spans[i].end - spans[i].start;
    let movable: Vec<usize> = (1..last)
        .filter(|&i| !keep.contains(&i) && [i - 1, i, i + 1].iter().all(|&k| hits[k].is_some()))
        .collect();
    let chains = length_chains(movable.clone(), spans);
    let id = |hits: &[Option<&SearchResult>], i: usize| hits[i].map(|h| h.id);
    let filled: Vec<usize> = (0..hits.len()).filter(|&i| hits[i].is_some()).collect();
    for pair in filled.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        if id(hits, a) != id(hits, b) {
            continue;
        }
        for m in [b, a].into_iter().filter(|m| movable.contains(m)) {
            let chain = chains
                .iter()
                .find(|c| c.contains(&m))
                .expect("every movable span is in a chain");
            let hm = hits[m].expect("movable spans hold a hit");
            let fits = |hits: &[Option<&SearchResult>], j: usize| {
                let hj = hits[j].expect("movable spans hold a hit");
                j != m
                    && section.is_none_or(|s| s[j] == s[m])
                    && long_enough(hj, len(m))
                    && long_enough(hm, len(j))
            };
            // A movable span's neighbouring slots are the spans either side.
            let parted = |hits: &[Option<&SearchResult>], i: usize| {
                id(hits, i - 1) != id(hits, i) && id(hits, i) != id(hits, i + 1)
            };
            let partner = chain
                .iter()
                .copied()
                .filter(|&j| fits(hits, j))
                .filter(|&j| {
                    let mut after = hits.to_vec();
                    after.swap(m, j);
                    parted(&after, m) && parted(&after, j)
                })
                .min_by_key(|&j| (j.abs_diff(m), j));
            if let Some(j) = partner {
                hits.swap(m, j);
                break;
            }
        }
    }
}

/// The sectioned planner behind [`plan_synced`] and recipes: every span is
/// filled from its section's pool (after [`strong_prefix`]), valued by rank
/// plus the section's motion and face leanings, with one diversity rule
/// across the whole reel ([`pick`]: no moment twice, repeats only under
/// scarcity, flawed shots deferred). [`pick`]'s tiers apply within a
/// section's own pool: a section takes a received shot from it before a
/// camera shot of another section's pool. A section whose pool runs dry takes the best unused shot
/// of any pool. A video is used for a span only when it is
/// [`long_enough`] to fill it; one passed over for that and placed nowhere
/// is counted in [`Cut::short_clips`]. A span nothing left can fill joins
/// the slot before it when that shot is long enough for both (a photo
/// always is), so every cut stays on a span boundary; otherwise the reel
/// ends there, dropping the shots chosen for later spans. It also ends
/// early when the pools together hold fewer distinct moments long enough
/// for the shortest span than there are spans. A slot cut from a clipped
/// moment says so in [`Slot::exposure`].
///
/// The plan spreads over the days and clips its pools cover ([`Spread`]):
/// among shots equally free of flaws, another moment of a video already
/// placed waits behind unused assets, then a day that has given its share
/// waits behind days that have not. Once placed (and time-ordered), two
/// neighbouring slots of one video are parted when a swap allows
/// ([`part_neighbours`]).
pub fn plan_sections(p: &SectionPlan<'_>) -> Cut {
    let strong: Vec<&[SearchResult]> = p.pools.iter().map(|r| strong_prefix(r)).collect();
    let base: Vec<Vec<f64>> = strong.iter().map(|s| rank_values(s)).collect();
    let motion: Vec<Vec<f64>> = strong.iter().map(|s| motion_norm(s, p.signals)).collect();
    let shortest = shortest_span(p.spans);
    let usable = || {
        strong
            .iter()
            .flat_map(|s| s.iter())
            .filter(|r| long_enough(r, shortest))
    };
    let mut distinct: Vec<MomentRef> = Vec::new();
    for r in usable() {
        let m = MomentRef::of_hit(r);
        if !distinct.contains(&m) {
            distinct.push(m);
        }
    }
    let n = p.spans.len().min(distinct.len());
    let mut spread = Spread::new(usable(), n);
    let fill_order: Vec<usize> = p
        .priority
        .iter()
        .copied()
        .filter(|&i| i < n)
        .chain((0..n).filter(|i| !p.priority.contains(i)))
        .fold(Vec::new(), |mut order, i| {
            if !order.contains(&i) {
                order.push(i);
            }
            order
        });

    let mut chosen: Vec<MomentRef> = Vec::with_capacity(n);
    let mut passed_over: std::collections::HashSet<AssetId> = Default::default();
    let mut hit_for_span: Vec<Option<&SearchResult>> = vec![None; n];
    for i in fill_order {
        let k = p.section[i];
        let prefs = p.prefs[k];
        let secs = p.spans[i].end - p.spans[i].start;
        let value = |pool: usize, j: usize| {
            let r = &strong[pool][j];
            let mut v = base[pool][j];
            v += match prefs.motion {
                Lean::Prefer => MOTION_WEIGHT * motion[pool][j],
                Lean::Avoid => -MOTION_WEIGHT * motion[pool][j],
                Lean::Any => 0.0,
            };
            let has_faces = p.focus.contains_key(&r.id);
            v += match (prefs.faces, has_faces) {
                (Lean::Prefer, true) => FACE_WEIGHT,
                (Lean::Avoid, true) => -FACE_WEIGHT,
                _ => 0.0,
            };
            v
        };
        // The section's own pool first; then every pool, its own included.
        // The best unused shot that can fill the span, noting each video
        // passed over for being too short.
        let mut from = |pool: usize| {
            let mut used: Vec<bool> = strong[pool]
                .iter()
                .map(|r| chosen.contains(&MomentRef::of_hit(r)))
                .collect();
            loop {
                let j = pick(
                    strong[pool],
                    &used,
                    &chosen,
                    p.signals,
                    Some(&spread),
                    |j| value(pool, j),
                )?;
                let r = &strong[pool][j];
                if long_enough(r, secs) {
                    return Some(r);
                }
                used[j] = true;
                passed_over.insert(r.id);
            }
        };
        let hit = from(k).or_else(|| (0..strong.len()).find_map(&mut from));
        if let Some(hit) = hit {
            chosen.push(MomentRef::of_hit(hit));
            spread.take(hit);
            hit_for_span[i] = Some(hit);
        }
    }
    if p.by_time {
        order_by_time(&mut hit_for_span, p.spans, p.priority);
    }
    // Time order already trades shots across sections; otherwise a shot
    // stays in the section it was chosen for.
    let section = (!p.by_time).then_some(p.section);
    part_neighbours(&mut hit_for_span, p.spans, p.priority, section);

    let cut = |hit: &SearchResult, secs: f64| Slot {
        exposure: p.signals.clipped(MomentRef::of_hit(hit)),
        ..fill_span(hit, secs, p.scenes, p.focus)
    };
    let mut slots: Vec<Slot> = Vec::with_capacity(n);
    let mut hits: Vec<&SearchResult> = Vec::with_capacity(n);
    let mut first_span = Vec::with_capacity(n);
    let mut total = 0.0;
    for (i, s) in p.spans.iter().enumerate().take(n) {
        match hit_for_span[i] {
            Some(hit) => {
                slots.push(cut(hit, s.end - total));
                hits.push(hit);
                first_span.push(i);
            }
            // An empty span: the slot before it holds on through it.
            None => {
                let (Some(last), Some(&hit)) = (slots.last_mut(), hits.last()) else {
                    break;
                };
                let secs = s.end - (total - last.duration);
                if !long_enough(hit, secs) {
                    break;
                }
                *last = cut(hit, secs);
            }
        }
        total = s.end;
    }
    for (k, slot) in slots.iter_mut().enumerate().skip(1) {
        // The joint lies between the span before slot k's first one and it.
        let i = first_span[k];
        let (a, b) = (p.section[i - 1], p.section[i]);
        slot.transition_in = if a != b {
            Transition::Crossfade {
                secs: SECTION_FADE_SECS,
            }
        } else {
            p.prefs[b].transition
        };
    }
    let short_clips = passed_over
        .iter()
        .filter(|&&id| !slots.iter().any(|s| s.asset == id))
        .count();
    Cut {
        slots,
        first_span,
        short_clips,
        spans_end: Some(p.spans.last().map_or(0.0, |s| s.end)),
    }
}

/// One shot filling one span exactly: videos cut around their matched
/// moment (shot-boundary aligned when possible; sync beats scene purity),
/// photos hold — Ken Burns when faces are present, scenic blur-fill when
/// not. Callers hand it only clips [`long_enough`] for the span; a shorter
/// clip would give a shorter slot.
pub fn fill_span(
    r: &SearchResult,
    span: f64,
    scenes: &HashMap<AssetId, Vec<f64>>,
    focus: &HashMap<AssetId, f64>,
) -> Slot {
    match r.frame_ts {
        Some(ts) => {
            let duration = r.duration_secs.unwrap_or(f64::MAX);
            let span = span.min(duration);
            let empty = Vec::new();
            let bounds = scenes.get(&r.id).unwrap_or(&empty);
            let shot_start = bounds
                .iter()
                .copied()
                .filter(|s| *s <= ts)
                .fold(0.0, f64::max);
            // Start at the shot boundary when the span fits after it;
            // otherwise center on the moment and clamp to the file.
            let start = if duration - shot_start >= span && ts - shot_start <= span {
                shot_start
            } else {
                (ts - span / 2.0).clamp(0.0, (duration - span).max(0.0))
            };
            video_slot(r, start, span, focus.get(&r.id).copied())
        }
        None => photo_slot(r, span, !focus.contains_key(&r.id)),
    }
}

/// Voiceover plan: each pair is (span seconds, the shot chosen for what is
/// being said during that span) — see `speech_spans` and the reel command.
pub fn plan_assigned(
    pairs: &[(f64, SearchResult)],
    scenes: &HashMap<AssetId, Vec<f64>>,
    focus: &HashMap<AssetId, f64>,
) -> Vec<Slot> {
    pairs
        .iter()
        .map(|(span, r)| fill_span(r, *span, scenes, focus))
        .collect()
}

/// Merge raw speech segments into presentation spans covering the narration
/// contiguously from t=0: each span at least `min` seconds (visuals must
/// not flash mid-sentence), split into equal slices when longer than `max`.
/// Returns (start, end, spoken text) per span; the last span stretches to
/// `total` so the tail of the narration keeps a picture.
pub fn speech_spans(
    segments: &[(f64, f64, String)],
    min: f64,
    max: f64,
    total: f64,
) -> Vec<(f64, f64, String)> {
    let mut spans: Vec<(f64, f64, String)> = Vec::new();
    let mut i = 0;
    while i < segments.len() {
        let start = spans.last().map(|s| s.1).unwrap_or(0.0);
        if start >= total {
            break;
        }
        let mut end = segments[i].1;
        let mut text = segments[i].2.clone();
        let mut j = i + 1;
        while end - start < min && j < segments.len() {
            end = segments[j].1;
            text.push(' ');
            text.push_str(&segments[j].2);
            j += 1;
        }
        let end = end.min(total).max(start + min.min(total - start));
        let len = end - start;
        let slices = (len / max).ceil().max(1.0) as usize;
        let slice = len / slices as f64;
        for k in 0..slices {
            spans.push((
                start + k as f64 * slice,
                start + (k + 1) as f64 * slice,
                text.clone(),
            ));
        }
        i = j;
    }
    if let Some(last) = spans.last_mut()
        && last.1 < total
    {
        last.1 = total;
    }
    // A tail too short to hold a shot joins the span before it.
    if spans.len() > 1
        && let Some(tail) = spans.pop_if(|s| s.1 - s.0 < MIN_SLOT_SECS)
        && let Some(prev) = spans.last_mut()
    {
        prev.1 = tail.1;
        if prev.2 != tail.2 {
            prev.2.push(' ');
            prev.2.push_str(&tail.2);
        }
    }
    spans
}

/// Give a narration span `need` seconds of picture (its own length plus
/// whatever the spans before it carried): `hit` when its search found a
/// shot long enough; else the shot before holds on, when it is long enough
/// for both; else the seconds carry into the next span, so that span's
/// shot starts early and every later shot stays on its words. Returns the
/// seconds carried.
pub fn place_span(
    pairs: &mut Vec<(f64, SearchResult)>,
    need: f64,
    hit: Option<&SearchResult>,
) -> f64 {
    if let Some(hit) = hit {
        pairs.push((need, hit.clone()));
        return 0.0;
    }
    match pairs.last_mut() {
        Some((secs, prev)) if long_enough(prev, *secs + need) => {
            *secs += need;
            0.0
        }
        _ => need,
    }
}

/// Where to cut a video segment around the matched moment `ts`.
///
/// The clip stays inside the shot containing `ts` (goals-v0.5.md #3): a cut
/// mid-shot looks like an editing accident, and crossing a boundary splices
/// in unrelated footage. Within the shot the usual window applies — up to
/// [`VIDEO_LEAD_SECS`] of lead-in, [`VIDEO_CLIP_SECS`] total — and a shot
/// shorter than the window is used whole. No cut is shorter than
/// [`MIN_CLIP_SECS`], and every cut ends inside the file: a shorter final
/// shot starts the cut early, in the shot before it. A file shorter than
/// [`MIN_CLIP_SECS`] is never cut ([`plan`] leaves it out).
fn clip_bounds(ts: f64, duration_secs: Option<f64>, scenes: &[f64]) -> (f64, f64) {
    let duration = duration_secs.unwrap_or(f64::MAX);
    let shot_start = scenes
        .iter()
        .copied()
        .filter(|s| *s <= ts)
        .fold(0.0, f64::max);
    let shot_end = scenes
        .iter()
        .copied()
        .filter(|s| *s > ts)
        .fold(duration, f64::min);

    let start = (ts - VIDEO_LEAD_SECS).max(shot_start);
    let len = (shot_end - start).clamp(MIN_CLIP_SECS, VIDEO_CLIP_SECS);
    (start.min((duration - len).max(0.0)), len)
}

/// The shortest cut [`plan`] makes of a video.
pub const MIN_CLIP_SECS: f64 = 0.5;

/// What the planner judges a photo hit by (its sharpness and its size):
/// the upright 1024px medium thumbnail when one was made, else the
/// original. Renders read the original ([`slot_input`]).
pub fn photo_thumbnail(r: &SearchResult, library_dir: &Path) -> PathBuf {
    if !r.thumbnails_generated {
        return r.storage_path.clone();
    }
    medium_path(
        library_dir,
        &stem_hash(&r.storage_path).unwrap_or_else(|| r.hash.clone()),
    )
}

/// The content hash a library file is named by (its stem).
pub(crate) fn stem_hash(path: &Path) -> Option<eidetic_core::Sha256> {
    path.file_stem()
        .and_then(|s| s.to_str())
        .and_then(eidetic_core::Sha256::from_hex)
}

fn medium_path(library_dir: &Path, hash: &eidetic_core::Sha256) -> PathBuf {
    eidetic_ingest::thumbnail::thumbnail_path(
        library_dir,
        hash,
        eidetic_ingest::thumbnail::ThumbSize::Medium,
    )
}

/// The medium thumbnail of the photo at `source` (an original, or a medium
/// thumbnail, which maps to itself), when it exists.
pub(crate) fn medium_thumbnail(source: &Path, library_dir: &Path) -> Option<PathBuf> {
    let thumb = medium_path(library_dir, &stem_hash(source)?);
    thumb.is_file().then_some(thumb)
}

/// The hash of the photo whose medium thumbnail `source` is, when `source`
/// is laid out as one (`…/.thumbs/m/aa/bb/<hash>.jpg`): what projects
/// saved before renders read originals name as a photo's source.
pub(crate) fn legacy_thumbnail(source: &Path) -> Option<eidetic_core::Sha256> {
    let hash = stem_hash(source)?;
    let library_dir = source.ancestors().nth(5)?;
    (medium_path(library_dir, &hash) == source).then_some(hash)
}

/// How `slot`'s picture sits in a `w`x`h` frame, as one still: exactly the
/// render's framing for videos and scenic photos, and for photos the
/// cover-crop the Ken Burns push-in starts from. Shared with the preview
/// sheet so a tile shows what the reel will.
pub(crate) fn still_filter(slot: &Slot, w: u32, h: u32, fit: Fit) -> String {
    let framed = match slot.kind {
        SlotKind::Video => match steered_focus(slot) {
            Some(fx) => focus_filter(w, h, fit.resolve(true), fx),
            None => normalize_filter(w, h, fit.resolve(false)),
        },
        SlotKind::Photo => normalize_filter(w, h, Fit::Cover),
        SlotKind::PhotoScenic => blur_fill_filter(w, h),
    };
    format!("{}{framed}", rotation_prefix(slot.rotate))
}

/// The face focus the crop window steers to, across the picture as turned
/// by `slot.rotate`. The focus is a fraction of the source's width: a half
/// turn mirrors it, a quarter turn moves it onto the other axis, where the
/// horizontal crop window cannot follow it, so it centres, still framed as
/// a face shot (Auto covers faces, blur-fills scenery).
fn steered_focus(slot: &Slot) -> Option<f64> {
    match slot.rotate {
        0 => slot.focus_x,
        180 => slot.focus_x.map(|fx| 1.0 - fx),
        _ => slot.focus_x.map(|_| 0.5),
    }
}

/// Where a video slot's face lands across a `w`x`h` frame (0..1 of its
/// width), given the `(iw, ih)` picture the render reads (display size,
/// before `slot.rotate`): through [`cover_filter`]'s steered crop window
/// when the slot is covered, else through the centred fit pad and blur
/// leave it in. None for photos, slots without a face, and quarter turns,
/// where the face's place across the turned picture is not known.
pub(crate) fn frame_focus(
    slot: &Slot,
    fit: Fit,
    (w, h): (u32, u32),
    (iw, ih): (u32, u32),
) -> Option<f64> {
    if slot.kind != SlotKind::Video || !matches!(slot.rotate, 0 | 180) || iw == 0 || ih == 0 {
        return None;
    }
    let fx = steered_focus(slot)?;
    let (w, h, iw, ih) = (f64::from(w), f64::from(h), f64::from(iw), f64::from(ih));
    let x = match fit.resolve(true) {
        Fit::Cover => {
            let cw = iw.min(ih * w / h);
            let x0 = (iw * fx - cw / 2.0).clamp(0.0, iw - cw);
            (iw * fx - x0) / cw
        }
        Fit::Pad | Fit::Blur | Fit::Auto => {
            let s = (w / iw).min(h / ih);
            ((w - iw * s) / 2.0 + fx * iw * s) / w
        }
    };
    Some(x.clamp(0.0, 1.0))
}

/// Seconds of the picture's fade to black at the end of a reel with music:
/// half the last slot, at most half a second. Short final slots (drop
/// sections end on 2-beat cuts) shrink it rather than skip it, since an
/// abrupt final frame reads as a glitch.
fn tail_fade_secs(last: &Slot) -> f64 {
    (last.duration / 2.0).min(0.5)
}

/// Cover-crop centred on a horizontal focus point (0..1 of source width) —
/// the crop window slides to keep faces in frame, clamped to the image.
/// Pad mode has no crop to steer, so focus degrades to the plain filter.
fn focus_filter(w: u32, h: u32, fit: Fit, fx: f64) -> String {
    match fit {
        Fit::Pad | Fit::Blur | Fit::Auto => normalize_filter(w, h, fit),
        Fit::Cover => format!("{},fps=30", cover_filter(w, h, Some(fx))),
    }
}

/// Cover-fit to `w`x`h`: crop the source to the frame's aspect (the window
/// steered to horizontal focus `fx`, else centred), then scale. The same
/// picture as scaling to cover and cropping after, but ffmpeg never holds an
/// enlarged intermediate — scale-first turns a 32000x16 panorama covering a
/// 180x320 frame into a 640000x320 one. Here nothing is ever larger than the
/// source or the frame.
fn cover_filter(w: u32, h: u32, fx: Option<f64>) -> String {
    format!("{},scale={w}:{h}", cover_crop(w, h, fx))
}

/// The crop of [`cover_filter`]: the largest window of the frame's aspect.
fn cover_crop(w: u32, h: u32, fx: Option<f64>) -> String {
    let x = match fx {
        Some(fx) => format!("clip(iw*{fx:.4}-ow/2,0,iw-ow)"),
        None => "(iw-ow)/2".to_string(),
    };
    format!("crop='min(iw,ih*{w}/{h})':'min(ih,iw*{h}/{w})':'{x}':'(ih-oh)/2'")
}

/// Fit the input to the frame per `fit` and normalise fps so concat's
/// `-c copy` join is legal across segments. The pixel format is left to the
/// caller's last step, so a 10-bit HDR source reaches the tone map
/// ([`eidetic_ingest::video::hdr_to_sdr`]) as 10-bit. Blur fill's darkened
/// background (`eq`) is 8-bit only, which takes its overlay to 8-bit; no
/// difference was measurable in the 8-bit reel either way.
fn normalize_filter(w: u32, h: u32, fit: Fit) -> String {
    match fit {
        Fit::Pad => format!(
            "{},pad={w}:{h}:(ow-iw)/2:(oh-ih)/2,fps=30",
            fit_inside(w, h)
        ),
        Fit::Cover => format!("{},fps=30", cover_filter(w, h, None)),
        Fit::Blur | Fit::Auto => blur_fill_filter(w, h),
    }
}

/// The cinematic mismatched-aspect treatment: the frame is a blurred,
/// darkened cover of the clip, with the clip itself fitted inside intact.
///
/// The blur radius is 20 wherever the frame allows it (every render size),
/// and shrinks for frames boxblur would otherwise refuse: a radius must stay
/// under half of each plane, so a 320x32 preview tile of a 10:1 reel caps
/// luma at 15 and 4:2:0 chroma at 7.
fn blur_fill_filter(w: u32, h: u32) -> String {
    format!(
        "split[bg][fg];\
         [bg]{},\
         boxblur=luma_radius='min(20,min(w,h)/2-1)':luma_power=2:\
         chroma_radius='min(20,min(cw,ch)/2-1)':chroma_power=2,\
         eq=brightness=-0.15[b];\
         [fg]{}[f];\
         [b][f]overlay=(W-w)/2:(H-h)/2:format=auto,fps=30",
        cover_filter(w, h, None),
        fit_inside(w, h)
    )
}

/// Scale the input to fit inside `w`x`h` with its aspect kept: the sizes
/// `force_original_aspect_ratio=decrease` gives (each side rounded to the
/// nearest pixel), but never under 1 px, so a sliver (64000x16 into
/// 180x320) scales to 180x1 where ffmpeg 8 refuses its 180x0.
fn fit_inside(w: u32, h: u32) -> String {
    format!("scale='min({w},max(1,round({h}*iw/ih)))':'min({h},max(1,round({w}*ih/iw)))'")
}

/// Ken Burns for stills: cover-crop to the frame's aspect, scaled to
/// `room` (the frame, or up to [`PUSH_IN`] times it when the picture has
/// the pixels; see [`zoom_room`]), then a slow centred push-in over `secs`
/// of output that reaches [`PUSH_IN`] after `push_secs` (at most `secs`)
/// and holds there.
/// The zoom and its window are fractions of the picture, so `room` changes
/// only how many pixels the window holds, never the framing or the motion.
fn ken_burns_filter(w: u32, h: u32, secs: f64, push_secs: f64, room: (u32, u32)) -> String {
    let frames = (secs * 30.0).round().max(1.0) as u32;
    // Zoom rate scales so the push-in always lands at ~PUSH_IN regardless
    // of how long the beat span shows the photo.
    let rate = (PUSH_IN - 1.0) / (push_secs.min(secs) * 30.0).round().max(1.0);
    format!(
        "{},scale={}:{},zoompan=z='min(zoom+{rate:.6},{PUSH_IN})':\
         x='iw/2-(iw/zoom/2)':y='ih/2-(ih/zoom/2)':\
         d={frames}:s={w}x{h}:fps=30",
        cover_crop(w, h, None),
        room.0,
        room.1
    )
}

/// How far a photo's push-in zooms.
const PUSH_IN: f64 = 1.15;

/// The size a photo `decoded` at (before `rotate`) is resized to for a
/// `frame` reel: the smallest that still frames `kind` without upsampling.
/// A push-in's cover crop needs [`PUSH_IN`] times the frame, a scenic
/// photo's fit the frame itself (its blurred backdrop needs no detail).
/// Never larger than `decoded`: a small original renders as it is.
pub(crate) fn picture_target(
    kind: SlotKind,
    rotate: u16,
    decoded: (u32, u32),
    frame: (u32, u32),
) -> (u32, u32) {
    let (w, h) = (f64::from(decoded.0), f64::from(decoded.1));
    let (tw, th) = if rotate.is_multiple_of(180) {
        (w, h)
    } else {
        (h, w)
    };
    let (fw, fh) = (f64::from(frame.0), f64::from(frame.1));
    let s = match kind {
        SlotKind::Photo => PUSH_IN * (fw / tw).max(fh / th),
        SlotKind::PhotoScenic => (fw / tw).min(fh / th),
        SlotKind::Video => 1.0,
    };
    if s >= 1.0 || !s.is_finite() {
        return decoded;
    }
    // Up to the pixel, past float noise (1.15 x 0.64 x 4000 is 2944).
    let side = |v: f64| ((v * s - 1e-6).ceil() as u32).max(1);
    (side(w), side(h))
}

/// What a push-in's cover crop is scaled to before it zooms: `frame`
/// enlarged by as much of [`PUSH_IN`] as the crop of `picture` (its size
/// before `rotate`) holds pixels for, each side rounded down to even.
/// `frame` itself when the picture is no larger or its size is unknown
/// (None), which is the push-in exactly as it was framed before.
pub(crate) fn zoom_room(picture: Option<(u32, u32)>, rotate: u16, frame: (u32, u32)) -> (u32, u32) {
    let Some((w, h)) = picture else {
        return frame;
    };
    let (tw, th) = if rotate.is_multiple_of(180) {
        (w, h)
    } else {
        (h, w)
    };
    let (fw, fh) = (f64::from(frame.0), f64::from(frame.1));
    let crop_w = f64::from(tw).min(f64::from(th) * fw / fh);
    let k = (crop_w / fw).clamp(1.0, PUSH_IN);
    let even = |v: f64, at_least: u32| (((v / 2.0 + 1e-6).floor() as u32) * 2).max(at_least);
    (even(fw * k, frame.0), even(fh * k, frame.1))
}

/// Where a render finds its photos' pictures.
#[derive(Debug, Clone, Copy)]
pub struct Photos<'a> {
    /// The library, whose medium thumbnails a photo falls back to.
    pub library_dir: &'a Path,
    /// Decode the originals (every full render), or read the medium
    /// thumbnail when one exists (half-resolution previews).
    pub originals: bool,
    /// Content hashes by asset, for photos whose source is not named by
    /// its hash (originals referenced in place inside a library root).
    pub hashes: &'a HashMap<AssetId, eidetic_core::Sha256>,
}

/// What a segment's ffmpeg run reads for its slot.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Input {
    pub path: PathBuf,
    /// The picture's size in `path` (before [`Slot::rotate`]) when it was
    /// decoded for this render; None when not known, where the slot is
    /// framed from its file as it always was.
    pub picture: Option<(u32, u32)>,
}

impl Input {
    /// The slot's source, read as it is.
    fn source(slot: &Slot) -> Input {
        Input {
            path: slot.source.clone(),
            picture: None,
        }
    }
}

/// JPEG quality of a render's photo pictures: visually lossless after the
/// downscale, and decoded quickly by ffmpeg, which decodes a looped still
/// again for every frame it reads.
const PICTURE_QUALITY: u8 = 95;

/// What slot `i`'s segment reads at `frame`, with a note when the slot
/// could not be read as asked. A video is its source. A photo is decoded
/// from its original ([`eidetic_ingest::thumbnail::load_image_with_limits`]:
/// upright, HEIC and DNG included), cut to the centred window of the
/// frame's aspect for a push-in (all [`ken_burns_filter`] keeps),
/// downscaled to [`picture_target`] and written as a JPEG at
/// [`PICTURE_QUALITY`] to `photo_NNN.jpg` in `dir`, the render's work dir;
/// a preview (`photos.originals` false) reads its medium thumbnail instead,
/// when there is one. A project from before renders read originals, which
/// names the medium thumbnail, reads it as it is, with a note on a full
/// render. An original that is not a regular file or does not decode falls
/// back to its medium thumbnail, or failing that to the source as it is,
/// with a note naming the slot. Only a failed write is an error.
pub(crate) fn slot_input(
    slot: &Slot,
    i: usize,
    frame: (u32, u32),
    photos: Photos<'_>,
    dir: &Path,
) -> Result<(Input, Option<String>)> {
    if slot.kind == SlotKind::Video {
        return Ok((Input::source(slot), None));
    }
    if legacy_thumbnail(&slot.source).is_some() {
        let note = photos.originals.then(|| {
            format!(
                "slot {}: the project names its medium thumbnail {} as the source, so it renders \
                 at thumbnail resolution; `reel edit` (or edit_reel) with no ops points it at \
                 its original",
                i + 1,
                slot.source.display()
            )
        });
        return Ok((Input::source(slot), note));
    }
    let thumbnail = medium_thumbnail(&slot.source, photos.library_dir).or_else(|| {
        let thumb = medium_path(photos.library_dir, photos.hashes.get(&slot.asset)?);
        thumb.is_file().then_some(thumb)
    });
    if !photos.originals
        && let Some(path) = thumbnail.clone()
    {
        return Ok((
            Input {
                path,
                picture: None,
            },
            None,
        ));
    }
    let started = std::time::Instant::now();
    let decoded = std::fs::metadata(&slot.source)
        .map_err(|e| e.to_string())
        .and_then(|m| {
            m.is_file()
                .then_some(())
                .ok_or_else(|| "not a regular file".to_string())
        })
        .and_then(|()| {
            eidetic_ingest::thumbnail::load_image_with_limits(&slot.source)
                .map_err(|e| format!("{e:#}"))
        });
    let img = match decoded {
        Ok(img) => img,
        Err(why) => {
            let n = i + 1;
            let source = slot.source.display();
            return Ok(match thumbnail {
                Some(path) => {
                    let note = format!(
                        "slot {n}: its original {source} could not be decoded ({why}); rendered \
                         from its medium thumbnail {}",
                        path.display()
                    );
                    (
                        Input {
                            path,
                            picture: None,
                        },
                        Some(note),
                    )
                }
                None => (
                    Input::source(slot),
                    Some(format!(
                        "slot {n}: its original {source} could not be decoded ({why}) and it \
                         has no medium thumbnail; handed to ffmpeg as it is"
                    )),
                ),
            });
        }
    };
    let decoded_ms = started.elapsed().as_millis();
    let mut rgb = img.into_rgb8();
    if slot.kind == SlotKind::Photo {
        // The push-in's cover crop keeps only the centred window of the
        // frame's aspect, taken across the picture as `rotate` turns it.
        let (w, h) = rgb.dimensions();
        let (fw, fh) = if slot.rotate.is_multiple_of(180) {
            (u64::from(frame.0), u64::from(frame.1))
        } else {
            (u64::from(frame.1), u64::from(frame.0))
        };
        let cw = u64::from(w).min(u64::from(h) * fw / fh).max(1) as u32;
        let ch = u64::from(h).min(u64::from(w) * fh / fw).max(1) as u32;
        if (cw, ch) != (w, h) {
            rgb = image::imageops::crop_imm(&rgb, (w - cw) / 2, (h - ch) / 2, cw, ch).to_image();
        }
    }
    let (tw, th) = picture_target(slot.kind, slot.rotate, rgb.dimensions(), frame);
    let rgb = if (tw, th) == rgb.dimensions() {
        rgb
    } else {
        image::imageops::resize(&rgb, tw, th, image::imageops::FilterType::Lanczos3)
    };
    let resized_ms = started.elapsed().as_millis();
    let path = dir.join(format!("photo_{i:03}.jpg"));
    let mut bytes = Vec::new();
    rgb.write_with_encoder(image::codecs::jpeg::JpegEncoder::new_with_quality(
        &mut bytes,
        PICTURE_QUALITY,
    ))
    .with_context(|| format!("encode slot {}'s picture", i + 1))?;
    std::fs::write(&path, &bytes).with_context(|| format!("write {}", path.display()))?;
    tracing::debug!(
        slot = i + 1,
        decode_ms = decoded_ms,
        resize_ms = resized_ms - decoded_ms,
        total_ms = started.elapsed().as_millis(),
        size = ?(tw, th),
        "decoded a photo for the render"
    );
    Ok((
        Input {
            path,
            picture: Some((tw, th)),
        },
        None,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use eidetic_core::AssetId;

    fn lib() -> PathBuf {
        PathBuf::from("/lib")
    }

    fn hit(score: f32, frame_ts: Option<f64>, duration: Option<f64>) -> SearchResult {
        SearchResult {
            id: AssetId::new(),
            hash: eidetic_core::Sha256::from_hex(&"00".repeat(32)).unwrap(),
            storage_path: PathBuf::from("/x"),
            score,
            frame_ts,
            duration_secs: duration,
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

    /// A textured picture that is all near black (luma ≤ 16): sharp enough
    /// to clear the floor, and clipped dark.
    pub(crate) fn dark_texture(path: &Path) {
        image::GrayImage::from_fn(64, 64, |x, y| image::Luma([((x * 7 + y * 13) % 17) as u8]))
            .save(path)
            .unwrap();
    }

    /// The parallel gate drops exactly the soft hits and keeps the rest in
    /// search order, however the hits fall across workers, and lists the
    /// kept hits whose frame is clipped.
    #[test]
    fn quality_pass_keeps_sharp_hits_in_order_and_lists_clipped_ones() {
        let dir = tempfile::tempdir().unwrap();
        let sharp = dir.path().join("sharp.png");
        let flat = dir.path().join("flat.png");
        let dark = dir.path().join("dark.png");
        image::RgbImage::from_fn(64, 64, |x, y| {
            if (x / 4 + y / 4) % 2 == 0 {
                image::Rgb([255, 255, 255])
            } else {
                image::Rgb([0, 0, 0])
            }
        })
        .save(&sharp)
        .unwrap();
        image::RgbImage::from_pixel(64, 64, image::Rgb([128, 128, 128]))
            .save(&flat)
            .unwrap();
        dark_texture(&dark);
        let hits: Vec<SearchResult> = (0..23)
            .map(|i| SearchResult {
                storage_path: match i % 3 {
                    0 => flat.clone(),
                    1 => dark.clone(),
                    _ => sharp.clone(),
                },
                ..hit(1.0 - i as f32 / 100.0, None, None)
            })
            .collect();
        let (kept, clipped) = quality_pass(&hits, dir.path(), MIN_SHARPNESS);
        let ids = |keep: fn(usize) -> bool| -> Vec<AssetId> {
            hits.iter()
                .enumerate()
                .filter(|(i, _)| keep(*i))
                .map(|(_, h)| h.id)
                .collect()
        };
        assert_eq!(
            kept.iter().map(|h| h.id).collect::<Vec<_>>(),
            ids(|i| i % 3 != 0)
        );
        assert_eq!(
            clipped.iter().map(|(m, _)| m.asset).collect::<Vec<_>>(),
            ids(|i| i % 3 == 1)
        );
        assert!(clipped.iter().all(|(_, c)| *c == Clipped::Dark));
        let (none, no_clips) = quality_pass(&[], dir.path(), MIN_SHARPNESS);
        assert!(none.is_empty() && no_clips.is_empty());
        // A frame that cannot be read is kept and never clipped.
        let missing = hit(0.5, None, None);
        let (kept, clipped) =
            quality_pass(std::slice::from_ref(&missing), dir.path(), MIN_SHARPNESS);
        assert_eq!((kept.len(), clipped.len()), (1, 0));
    }

    #[test]
    fn candidate_pool_grows_with_the_reel_and_never_overflows() {
        assert_eq!(candidate_pool(30.0), 55);
        assert_eq!(candidate_pool(0.0), 10);
        assert_eq!(candidate_pool(-5.0), 10);
        assert_eq!(candidate_pool(1e12), u32::MAX);
    }

    #[test]
    fn plan_respects_target_duration() {
        // Ten strong photo hits at 3s each against a 10s target: 3 fit.
        let results: Vec<_> = (0..10).map(|_| hit(0.5, None, None)).collect();
        let slots = plan(&results, 10.0, &HashMap::new(), &Signals::default()).slots;
        assert_eq!(slots.len(), 3);
        assert!((total_secs(&slots) - 9.0).abs() < 1e-9);
    }

    #[test]
    fn plan_drops_weak_tail_even_with_room() {
        let results = vec![hit(0.5, None, None), hit(0.1, None, None)];
        let slots = plan(&results, 60.0, &HashMap::new(), &Signals::default()).slots;
        assert_eq!(slots.len(), 1, "0.1 < 35% of 0.5 is padding");
    }

    #[test]
    fn plan_drops_non_positive_scores() {
        let results = vec![hit(0.0, None, None), hit(-0.2, None, None)];
        assert!(
            plan(&results, 30.0, &HashMap::new(), &Signals::default())
                .slots
                .is_empty()
        );
    }

    #[test]
    fn video_clip_leads_into_the_moment_and_respects_bounds() {
        // Moment at 9s of a 10s video: start = 7.5, len clamped to 2.5.
        let results = vec![hit(0.5, Some(9.0), Some(10.0))];
        let slots = plan(&results, 30.0, &HashMap::new(), &Signals::default()).slots;
        assert_eq!(slots[0].kind, SlotKind::Video);
        assert!((slots[0].start - 7.5).abs() < 1e-9);
        assert!((slots[0].duration - 2.5).abs() < 1e-9);

        // Moment at 0.5s: lead-in clamps to the file start.
        let results = vec![hit(0.5, Some(0.5), Some(10.0))];
        let slots = plan(&results, 30.0, &HashMap::new(), &Signals::default()).slots;
        assert_eq!(slots[0].start, 0.0);
        assert!((slots[0].duration - 4.0).abs() < 1e-9);
    }

    #[test]
    fn slots_carry_identity_and_score() {
        let r = hit(0.7, Some(2.0), Some(30.0));
        let slots = plan(
            std::slice::from_ref(&r),
            30.0,
            &HashMap::new(),
            &Signals::default(),
        )
        .slots;
        assert_eq!(slots[0].asset, r.id);
        assert!((slots[0].score - 0.7).abs() < 1e-6);
        assert!(!slots[0].pinned);
        assert_eq!(slots[0].transition_in, Transition::Cut);
    }

    #[test]
    fn photo_slots_name_their_original_and_the_planner_judges_the_thumbnail() {
        let hash = "ab".repeat(32);
        let mut thumbed = hit(0.5, None, None);
        thumbed.storage_path = PathBuf::from(format!("/lib/ab/ab/{hash}.heic"));
        thumbed.thumbnails_generated = true;
        let slots = plan(
            std::slice::from_ref(&thumbed),
            30.0,
            &HashMap::new(),
            &Signals::default(),
        )
        .slots;
        assert_eq!(slots[0].kind, SlotKind::Photo);
        assert_eq!(slots[0].source, thumbed.storage_path);
        // The sharpness gate and the fill judgement still read the thumbnail.
        let judged = photo_thumbnail(&thumbed, &lib());
        assert_eq!(
            judged,
            PathBuf::from(format!("/lib/.thumbs/m/ab/ab/{hash}.jpg"))
        );
        assert_eq!(
            legacy_thumbnail(&judged).map(|h| h.to_string()),
            Some(hash.clone())
        );
        assert_eq!(legacy_thumbnail(&thumbed.storage_path), None);

        // A photo referenced in place is not named by its hash: its asset's
        // hash names the thumbnail.
        let mut in_place = hit(0.5, None, None);
        in_place.storage_path = PathBuf::from("/photos/2024/IMG_0001.jpg");
        in_place.hash = eidetic_core::Sha256::from_hex(&hash).unwrap();
        in_place.thumbnails_generated = true;
        assert_eq!(photo_thumbnail(&in_place, &lib()), judged);

        // No thumbnail -> the original is judged too.
        let raw = hit(0.5, None, None);
        assert_eq!(photo_thumbnail(&raw, &lib()), PathBuf::from("/x"));
        let slots = plan(&[raw], 30.0, &HashMap::new(), &Signals::default()).slots;
        assert_eq!(slots[0].source, PathBuf::from("/x"));
    }

    #[test]
    fn clip_stays_inside_its_shot() {
        // Moment at 10s, shot spans [8, 11) of a 60s video: the clip may not
        // reach back past 8 nor forward past 11.
        let (start, len) = clip_bounds(10.0, Some(60.0), &[8.0, 11.0, 20.0]);
        assert_eq!(start, 8.5, "lead-in clamped to the shot start");
        assert!((start + len - 11.0).abs() < 1e-9, "ends at the boundary");

        // No scenes: the plain window applies.
        let (start, len) = clip_bounds(10.0, Some(60.0), &[]);
        assert_eq!((start, len), (8.5, 4.0));

        // Tiny shot [9.8, 10.4): used whole, floored at half a second.
        let (start, len) = clip_bounds(10.0, Some(60.0), &[9.8, 10.4]);
        assert!((start - 9.8).abs() < 1e-9);
        assert!((len - 0.6).abs() < 1e-9);

        // Final shot [9.8, 10.0) of a 10 s file: the half-second floor
        // starts the cut early, in the shot before, so it ends at the end.
        let (start, len) = clip_bounds(9.9, Some(10.0), &[9.8]);
        assert!((start - 9.5).abs() < 1e-9, "{start}");
        assert!((len - 0.5).abs() < 1e-9, "{len}");
    }

    // -- plan_sections (recipes) --------------------------------------------

    fn spans(n: usize, secs: f64) -> Vec<Span> {
        (0..n)
            .map(|i| Span {
                start: i as f64 * secs,
                end: (i + 1) as f64 * secs,
                on_downbeat: false,
            })
            .collect()
    }

    fn prefs(faces: Lean, transition: Transition) -> SectionPrefs {
        SectionPrefs {
            motion: Lean::Any,
            faces,
            transition,
        }
    }

    /// Each span draws from its own section's pool, joints inside a section
    /// use its transition and joints between sections are a crossfade, and
    /// the priority span gets the first pick of its pool.
    #[test]
    fn plan_sections_fills_each_span_from_its_sections_pool() {
        let a: Vec<SearchResult> = (0..3)
            .map(|i| hit(0.5 - i as f32 * 0.01, None, None))
            .collect();
        let b: Vec<SearchResult> = (0..3)
            .map(|i| hit(0.4 - i as f32 * 0.01, None, None))
            .collect();
        let sp = spans(4, 2.0);
        let section = [0, 0, 1, 1];
        let slots = plan_sections(&SectionPlan {
            spans: &sp,
            section: &section,
            pools: &[&a, &b],
            prefs: &[
                prefs(Lean::Any, Transition::Cut),
                prefs(Lean::Any, Transition::Whip { secs: 0.2 }),
            ],
            priority: &[1],
            scenes: &HashMap::new(),
            focus: &HashMap::new(),
            signals: &Signals::default(),
            by_time: false,
        })
        .slots;
        let ids: Vec<AssetId> = slots.iter().map(|s| s.asset).collect();
        // Span 1 picked first, so it holds pool A's best hit.
        assert_eq!(ids, vec![a[1].id, a[0].id, b[0].id, b[1].id]);
        assert_eq!(slots[1].transition_in, Transition::Cut);
        assert!(matches!(
            slots[2].transition_in,
            Transition::Crossfade { .. }
        ));
        assert!(matches!(slots[3].transition_in, Transition::Whip { .. }));
        assert!((total_secs(&slots) - 8.0).abs() < 1e-9);
    }

    /// A section leaning towards faces takes the shot with faces over a
    /// slightly better scoring one without; one avoiding faces does the
    /// opposite.
    #[test]
    fn plan_sections_leans_on_faces() {
        let pool = vec![hit(0.50, None, None), hit(0.48, None, None)];
        let focus = HashMap::from([(pool[1].id, 0.5)]);
        let sp = spans(1, 2.0);
        let pick = |faces| {
            plan_sections(&SectionPlan {
                spans: &sp,
                section: &[0],
                pools: &[&pool],
                prefs: &[prefs(faces, Transition::Cut)],
                priority: &[],
                scenes: &HashMap::new(),
                focus: &focus,
                signals: &Signals::default(),
                by_time: false,
            })
            .slots[0]
                .asset
        };
        assert_eq!(pick(Lean::Prefer), pool[1].id);
        assert_eq!(pick(Lean::Any), pool[0].id);
        assert_eq!(pick(Lean::Avoid), pool[0].id);
    }

    /// A section whose pool runs dry borrows the best unused shot of any
    /// pool; nothing is used twice, and the reel only stops early when the
    /// pools together run out.
    #[test]
    fn plan_sections_borrows_when_a_pool_runs_dry_and_never_repeats() {
        let a = vec![hit(0.5, None, None), hit(0.45, None, None)];
        let shared = a[0].clone();
        let b = vec![shared];
        let sp = spans(4, 2.0);
        let slots = plan_sections(&SectionPlan {
            spans: &sp,
            section: &[1, 1, 1, 1],
            pools: &[&a, &b],
            prefs: &[prefs(Lean::Any, Transition::Cut); 2],
            priority: &[],
            scenes: &HashMap::new(),
            focus: &HashMap::new(),
            signals: &Signals::default(),
            by_time: false,
        })
        .slots;
        // Two distinct moments across both pools: two slots.
        let ids: Vec<AssetId> = slots.iter().map(|s| s.asset).collect();
        assert_eq!(ids, vec![a[0].id, a[1].id]);
    }

    /// The auto music start puts the first substantial drop about a third
    /// of the way in, on a bar line, and leaves tracks alone when that is
    /// not possible or not needed.
    #[test]
    fn music_start_lands_the_first_real_drop_a_third_of_the_way_in() {
        // 0.5 s beats over 120 s, bars every 4 beats (every 2 s).
        let mut g = grid_120bpm(120.0);
        // A 4 s burst at 12 s is too short to count; the long drop is at 26 s.
        g.high_energy = vec![(12.0, 16.0), (26.0, 60.0)];
        let start = music_start(&g, 30.0, 120.0);
        // Wanted 26 - 9 = 17 s; the bar line at or before it is 16 s.
        assert_eq!(start, 16.0);
        assert!(g.downbeats.iter().any(|&i| g.beats[i] == start));
        let shifted = g.starting_at(start);
        assert!(shifted.is_high_energy(30.0 * DROP_AT + 1.0));

        // No substantial drop, an early one, or no room: from the top.
        g.high_energy = vec![(12.0, 16.0)];
        assert_eq!(music_start(&g, 30.0, 120.0), 0.0);
        g.high_energy = vec![(8.0, 40.0)];
        assert_eq!(music_start(&g, 30.0, 120.0), 0.0, "already lands in time");
        g.high_energy = vec![(26.0, 60.0)];
        assert_eq!(music_start(&g, 30.0, 30.0), 0.0, "no track left to skip");
        // Never so late that less than the reel plus the slack remains.
        let s = music_start(&g, 30.0, 40.0);
        assert!(s + 30.0 + MUSIC_SLACK <= 40.0, "{s}");
    }

    #[test]
    fn variations_rotate_evenly_through_the_better_half() {
        // 50 strong hits, 3 variations: from the top, rank 9, rank 17.
        let offsets: Vec<usize> = (0..3).map(|v| variation_offset(50, v, 3)).collect();
        assert_eq!(offsets, vec![0, 8, 16]);
        // Small pools still move, and never past their end.
        assert_eq!(variation_offset(2, 1, 3), 1);
        assert_eq!(variation_offset(2, 2, 3), 0, "wraps");
        assert_eq!(variation_offset(0, 1, 3), 0);
    }

    #[test]
    fn fixed_spans_cover_the_reel_without_a_sliver() {
        let bounds = |total| {
            fixed_spans(total, 3.0)
                .iter()
                .map(|s| (s.start, s.end))
                .collect::<Vec<_>>()
        };
        // A 0.5 s remainder joins the last shot; a 1 s one is its own.
        assert_eq!(bounds(9.5), vec![(0.0, 3.0), (3.0, 6.0), (6.0, 9.5)]);
        assert_eq!(bounds(10.0).last(), Some(&(9.0, 10.0)));
        assert_eq!(fixed_spans(2.0, 3.0).len(), 1);
        assert!(fixed_spans(0.0, 3.0).is_empty());
    }

    fn grid_120bpm(secs: f64) -> BeatGrid {
        let beats: Vec<f64> = (0..)
            .map(|i| i as f64 * 0.5)
            .take_while(|b| *b < secs)
            .collect();
        BeatGrid {
            bpm: 120.0,
            downbeats: (0..beats.len()).step_by(4).collect(),
            beats,
            high_energy: vec![],
            tracker: eidetic_ingest::beats::Tracker::Ellis,
            model: None,
            fallback: None,
        }
    }

    /// A Beat This grid: 0.5 s beats for `secs`, bars starting at the given
    /// beat indices (which is what makes meter and pickups expressible).
    fn inferred_grid(secs: f64, bars: Vec<usize>) -> BeatGrid {
        let mut g = grid_120bpm(secs);
        g.downbeats = bars;
        g.tracker = eidetic_ingest::beats::Tracker::BeatThis;
        g.model = Some(eidetic_ingest::beats::ModelProvenance {
            name: "beat_this_small".into(),
            revision: "test".into(),
            sha256: "test".into(),
        });
        g
    }

    fn starts(spans: &[Span]) -> Vec<f64> {
        spans.iter().map(|s| s.start).collect()
    }

    /// Story order on chosen hits: spans whose lengths chain within a frame
    /// trade hits into capture order (capture time plus offset into a
    /// video); the hook, kept spans, the last filled span and undated hits
    /// stay put.
    #[test]
    fn order_by_time_sorts_hits_of_chained_lengths() {
        use chrono::TimeZone;
        let day = |d: u32| chrono::Utc.with_ymd_and_hms(2023, 6, d, 12, 0, 0).unwrap();
        let dated = |d: Option<u32>, at: Option<f64>| SearchResult {
            date_taken: d.map(day),
            ..hit(0.5, at, Some(60.0))
        };
        // Spans: 0.90 0.92 0.94 0.96 0.92 | 0.90 (a hero) | 2.0 | last.
        let spans = spans_of(&[0.9, 0.92, 0.94, 0.96, 0.92, 0.9, 2.0, 1.0]);
        let hits = [
            dated(Some(9), None),       // 0: hook, kept
            dated(Some(8), None),       // 1
            dated(Some(5), Some(40.0)), // 2: one video, later moment
            dated(None, None),          // 3: undated, stays
            dated(Some(5), Some(5.0)),  // 4: same video, earlier moment
            dated(Some(7), None),       // 5: kept as a hero
            dated(Some(1), None),       // 6: other length, alone
            dated(Some(2), None),       // 7: last, kept
        ];
        let mut placed: Vec<Option<&SearchResult>> = hits.iter().map(Some).collect();
        order_by_time(&mut placed, &spans, &[5]);
        let order: Vec<usize> = placed
            .iter()
            .map(|h| {
                hits.iter()
                    .position(|x| std::ptr::eq(x, h.unwrap()))
                    .unwrap()
            })
            .collect();
        // 0.90..0.96 chain into one group although 0.90 and 0.96 are two
        // frames apart; its dated hits (1, 2, 4) go day 5 @5s, day 5 @40s,
        // day 8.
        assert_eq!(order, vec![0, 4, 2, 3, 1, 5, 6, 7]);
    }

    /// Story order across a gap: the spans on either side of an empty one
    /// keep their hits (the one before it holds on through it); others
    /// still sort. A hit too short for its chain's longest span stays put.
    #[test]
    fn order_by_time_leaves_spans_next_to_a_gap_and_short_hits_alone() {
        use chrono::TimeZone;
        let day = |d: u32| chrono::Utc.with_ymd_and_hms(2023, 6, d, 12, 0, 0).unwrap();
        let dated = |d: u32| SearchResult {
            date_taken: Some(day(d)),
            ..hit(0.5, None, None)
        };
        let hits = [dated(5), dated(9), dated(8), dated(1), dated(2), dated(3)];
        let spans = spans_of(&[1.0; 7]);
        let mut placed: Vec<Option<&SearchResult>> = vec![
            Some(&hits[0]),
            Some(&hits[1]),
            Some(&hits[2]),
            None,
            Some(&hits[3]),
            Some(&hits[4]),
            Some(&hits[5]),
        ];
        order_by_time(&mut placed, &spans, &[]);
        let at =
            |i: usize| placed[i].map(|h| hits.iter().position(|x| std::ptr::eq(x, h)).unwrap());
        // Spans 2 and 4 border the gap; 1 and 5 trade into date order.
        let order: Vec<Option<usize>> = (0..7).map(at).collect();
        assert_eq!(
            order,
            vec![Some(0), Some(4), Some(2), None, Some(3), Some(1), Some(5)]
        );

        // A 1 s clip in a chain whose longest span is 1.02 s keeps its span.
        let clip = SearchResult {
            date_taken: Some(day(9)),
            ..hit(0.5, Some(0.5), Some(1.0))
        };
        let photo = dated(1);
        let (first, last) = (dated(5), dated(6));
        let spans = spans_of(&[1.0, 1.0, 1.02, 1.0]);
        let mut placed = vec![Some(&first), Some(&clip), Some(&photo), Some(&last)];
        order_by_time(&mut placed, &spans, &[]);
        assert!(std::ptr::eq(placed[1].unwrap(), &clip));
        assert!(std::ptr::eq(placed[2].unwrap(), &photo));
    }

    fn section_plan<'a>(
        spans: &'a [Span],
        section: &'a [usize],
        pools: &'a [&'a [SearchResult]],
        priority: &'a [usize],
        empty: &'a HashMap<AssetId, Vec<f64>>,
        focus: &'a HashMap<AssetId, f64>,
        signals: &'a Signals,
    ) -> SectionPlan<'a> {
        SectionPlan {
            spans,
            section,
            pools,
            prefs: &[SectionPrefs {
                motion: Lean::Any,
                faces: Lean::Any,
                transition: Transition::Cut,
            }],
            priority,
            scenes: empty,
            focus,
            signals,
            by_time: false,
        }
    }

    /// A 2 s span no clip left can fill joins the photo before it, which
    /// holds on through it: every slot still ends on a span's end, the
    /// priority shot keeps the last span, and the passed-over clip is
    /// counted.
    #[test]
    fn plan_sections_joins_an_unfillable_span_to_its_neighbour() {
        let pool = vec![
            hit(0.9, None, None),
            hit(0.85, Some(0.6), Some(1.2)),
            hit(0.8, None, None),
            hit(0.75, Some(0.6), Some(1.2)),
        ];
        let spans = spans_of(&[1.0, 1.0, 2.0, 1.0]);
        let (scenes, focus, sig) = (HashMap::new(), HashMap::new(), Signals::default());
        let cut = plan_sections(&section_plan(
            &spans,
            &[0; 4],
            &[&pool],
            &[3],
            &scenes,
            &focus,
            &sig,
        ));
        let ids: Vec<AssetId> = cut.slots.iter().map(|s| s.asset).collect();
        assert_eq!(ids, vec![pool[1].id, pool[2].id, pool[0].id]);
        let lens: Vec<f64> = cut.slots.iter().map(|s| s.duration).collect();
        assert_eq!(lens, vec![1.0, 3.0, 1.0]);
        assert_eq!(cut.first_span, vec![0, 1, 3]);
        assert_eq!((cut.short_clips, cut.spans_end), (1, Some(5.0)));
        assert!(cut.slots[0].start + 1.0 <= 1.2 + 1e-9);
    }

    /// A slot that holds on through an empty span keeps the section of the
    /// span it starts on, and the next joint compares the two spans it
    /// separates: a section change at that joint crossfades, one inside the
    /// held slot leaves no joint to soften.
    #[test]
    fn plan_sections_joins_across_a_section_boundary() {
        let pool = vec![
            hit(0.9, None, None),
            hit(0.85, Some(0.6), Some(1.2)),
            hit(0.8, None, None),
            hit(0.75, Some(0.6), Some(1.2)),
        ];
        let spans = spans_of(&[1.0, 1.0, 2.0, 1.0]);
        let (scenes, focus, sig) = (HashMap::new(), HashMap::new(), Signals::default());
        let calm = prefs(Lean::Any, Transition::Cut);
        // The empty 2 s span ends section 0, then starts section 1.
        for (section, fade_at_slot_2) in [([0, 0, 0, 1], true), ([0, 0, 1, 1], false)] {
            let cut = plan_sections(&SectionPlan {
                spans: &spans,
                section: &section,
                pools: &[&pool, &pool],
                prefs: &[calm, calm],
                priority: &[3],
                scenes: &scenes,
                focus: &focus,
                signals: &sig,
                by_time: false,
            });
            assert_eq!(cut.first_span, vec![0, 1, 3], "{section:?}");
            let slot_sections: Vec<usize> = cut.first_span.iter().map(|&i| section[i]).collect();
            assert_eq!(slot_sections, vec![0, 0, 1], "{section:?}");
            assert_eq!(cut.slots[1].transition_in, Transition::Cut, "{section:?}");
            assert_eq!(
                matches!(cut.slots[2].transition_in, Transition::Crossfade { .. }),
                fade_at_slot_2,
                "{section:?}"
            );
        }
    }

    /// When the shot before an unfillable span is a clip too short to hold
    /// on through it, the reel ends there, the priority shot chosen for a
    /// later span included; an unfillable first span leaves no reel. Each
    /// clip passed over and placed nowhere counts.
    #[test]
    fn plan_sections_ends_the_reel_at_a_span_nothing_can_fill() {
        let pool: Vec<SearchResult> = (0..3)
            .map(|i| hit(0.9 - i as f32 * 0.05, Some(0.6), Some(1.2)))
            .collect();
        let (scenes, focus, sig) = (HashMap::new(), HashMap::new(), Signals::default());
        let spans = spans_of(&[1.0, 2.0, 1.0]);
        let cut = plan_sections(&section_plan(
            &spans,
            &[0; 3],
            &[&pool],
            &[2],
            &scenes,
            &focus,
            &sig,
        ));
        let ids: Vec<AssetId> = cut.slots.iter().map(|s| s.asset).collect();
        assert_eq!(ids, vec![pool[1].id], "the hero for span 2 is dropped");
        assert_eq!(cut.short_clips, 1);
        assert!(
            cut.spans_end
                .and_then(|end| short_reel_note(total_secs(&cut.slots), end, ""))
                .is_some_and(|n| n.starts_with("the reel runs 1.0 s of 4.0 s"))
        );

        let spans = spans_of(&[2.0, 1.0, 1.0]);
        let cut = plan_sections(&section_plan(
            &spans,
            &[0; 3],
            &[&pool[..2]],
            &[],
            &scenes,
            &focus,
            &sig,
        ));
        assert!(cut.slots.is_empty());
        assert_eq!(cut.short_clips, 2, "both clips were passed over");
    }

    /// A narration span takes its hit; with none, the shot before holds on
    /// when it is long enough, and otherwise the seconds carry forward.
    #[test]
    fn place_span_takes_a_hit_extends_the_last_shot_or_carries() {
        let photo = hit(0.5, None, None);
        let clip = hit(0.5, Some(1.0), Some(4.0));
        let mut pairs = Vec::new();
        assert_eq!(place_span(&mut pairs, 2.5, None), 2.5, "nothing to extend");
        assert_eq!(place_span(&mut pairs, 3.0, Some(&clip)), 0.0);
        assert_eq!(place_span(&mut pairs, 1.0, None), 0.0, "4 s of clip");
        assert_eq!(pairs[0].0, 4.0);
        assert_eq!(place_span(&mut pairs, 2.0, None), 2.0, "past its end");
        assert_eq!(place_span(&mut pairs, 4.5, Some(&photo)), 0.0);
        assert_eq!(place_span(&mut pairs, 9.0, None), 0.0, "a photo holds");
        let secs: Vec<f64> = pairs.iter().map(|p| p.0).collect();
        assert_eq!(secs, vec![4.0, 13.5]);
    }

    #[test]
    fn speech_spans_join_a_tail_too_short_to_hold_a_shot() {
        // The last segment starts 0.15 s before the narration ends.
        let segments = vec![
            (0.0, 3.0, "one".to_string()),
            (3.0, 9.85, "two".to_string()),
            (9.85, 10.0, "three".to_string()),
        ];
        let spans = speech_spans(&segments, 2.5, 8.0, 10.0);
        assert_eq!(
            spans,
            vec![
                (0.0, 3.0, "one".to_string()),
                (3.0, 10.0, "two three".to_string())
            ]
        );
    }

    fn spans_of(lens: &[f64]) -> Vec<Span> {
        let mut t = 0.0;
        lens.iter()
            .map(|l| {
                let s = Span {
                    start: t,
                    end: t + l,
                    on_downbeat: true,
                };
                t += l;
                s
            })
            .collect()
    }

    /// The planner cuts a moved clip for its new span: a clip whose scene
    /// starts at 10s still starts there in a longer span, not a frame before
    /// it (no flash of the previous shot).
    #[test]
    fn time_ordered_clips_are_cut_for_their_new_span() {
        use chrono::TimeZone;
        let day = |d: u32| chrono::Utc.with_ymd_and_hms(2023, 6, d, 12, 0, 0).unwrap();
        let clip = |d: u32, score: f32| SearchResult {
            date_taken: Some(day(d)),
            ..hit(score, Some(10.5), Some(30.0))
        };
        let pool = vec![clip(9, 0.5), clip(3, 0.49), clip(2, 0.48), clip(1, 0.47)];
        let scenes: HashMap<AssetId, Vec<f64>> =
            pool.iter().map(|h| (h.id, vec![10.0, 20.0])).collect();
        let spans = spans_of(&[1.0, 0.92, 0.94, 1.0]);
        let slots = plan_sections(&SectionPlan {
            spans: &spans,
            section: &[0, 0, 0, 0],
            pools: &[&pool],
            prefs: &[prefs(Lean::Any, Transition::Cut)],
            priority: &[],
            scenes: &scenes,
            focus: &HashMap::new(),
            signals: &Signals::default(),
            by_time: true,
        })
        .slots;
        // Spans 1 and 2 swap into date order; each clip starts on its cut.
        assert_eq!(slots[1].asset, pool[2].id);
        assert_eq!(slots[2].asset, pool[1].id);
        for s in &slots[1..3] {
            assert!(
                (s.start - 10.0).abs() < 1e-9,
                "starts on the scene cut: {}",
                s.start
            );
        }
    }

    /// A shot whose orientation is only in doubt is picked after sure ones,
    /// even when it matches better, but still before a repeat of a placed
    /// shot.
    #[test]
    fn picks_defer_doubtful_orientation_but_not_below_repeats() {
        let pool = vec![
            hit(0.5, None, None),
            hit(0.4, None, None),
            hit(0.3, None, None),
        ];
        let mut signals = Signals::default();
        assert_eq!(diverse_order(&pool, &signals), vec![0, 1, 2]);
        signals.set_verdict(
            pool[0].id,
            eidetic_ml::orientation::Verdict {
                turn_cw: 270,
                confident: false,
            },
        );
        assert_eq!(diverse_order(&pool, &signals), vec![1, 2, 0]);

        // A repeat of shot 1 (same embedding) now sorts after the doubtful
        // shot: a repeated scene is a sure flaw, a doubtful one a maybe.
        let same = vec![1.0, 0.0];
        for (j, v) in [(1, same.clone()), (2, same), (0, vec![0.0, 1.0])] {
            let r = MomentRef::of_hit(&pool[j]);
            signals.insert(
                r,
                Moment {
                    frame: None,
                    embedding: Some(v),
                    motion: None,
                },
            );
        }
        assert_eq!(diverse_order(&pool, &signals), vec![1, 0, 2]);
    }

    const PORTRAIT: (u32, u32) = (1080, 1920);
    const LANDSCAPE: (u32, u32) = (1920, 1080);
    const WIDE: Option<(u32, u32)> = Some((1920, 1080));
    const TALL: Option<(u32, u32)> = Some((1080, 1920));

    fn clip(score: f32) -> SearchResult {
        hit(score, Some(2.0), Some(10.0))
    }

    /// `signals` with `pool` judged for a `frame` reel under `fit`, each hit
    /// at `sizes[i]` (None = unknown) and the `faced` hits with face data,
    /// framed as the sectioned planner frames them.
    fn judged(
        mut signals: Signals,
        pool: &[SearchResult],
        sizes: &[Option<(u32, u32)>],
        faced: &[usize],
        fit: Fit,
        frame: (u32, u32),
    ) -> Signals {
        let sizes: HashMap<AssetId, (u32, u32)> = pool
            .iter()
            .zip(sizes)
            .filter_map(|(r, s)| s.map(|s| (r.id, s)))
            .collect();
        let focus: HashMap<AssetId, f64> = faced.iter().map(|&i| (pool[i].id, 0.5)).collect();
        signals.judge_fill(pool, &sizes, fit, frame, Some(&focus));
        signals
    }

    /// In a portrait reel with auto framing, a better-matching landscape
    /// clip with no face data (a strip over its own blur) is picked after a
    /// portrait one; with face data it is cover-cropped on the face and
    /// keeps its place. The unsynced plan never follows faces, so there
    /// the faced clip is deferred too.
    #[test]
    fn a_portrait_reel_defers_landscape_shots_it_would_letterbox() {
        let pool = vec![clip(0.5), clip(0.4)];
        let sizes = [WIDE, TALL];
        assert_eq!(diverse_order(&pool, &Signals::default()), vec![0, 1]);
        let s = judged(Signals::default(), &pool, &sizes, &[], Fit::Auto, PORTRAIT);
        assert!(s.is_misfit(pool[0].id) && !s.is_misfit(pool[1].id));
        assert_eq!(diverse_order(&pool, &s), vec![1, 0]);

        let s = judged(Signals::default(), &pool, &sizes, &[0], Fit::Auto, PORTRAIT);
        assert!(!s.is_misfit(pool[0].id), "cover-cropped on the face");
        assert_eq!(diverse_order(&pool, &s), vec![0, 1]);

        let mut s = Signals::default();
        let sized = HashMap::from([(pool[0].id, (1920, 1080)), (pool[1].id, (1080, 1920))]);
        s.judge_fill(&pool, &sized, Fit::Auto, PORTRAIT, None);
        assert!(s.is_misfit(pool[0].id), "plan frames no clip on faces");
    }

    /// A portrait-encoded clip the planner turns a quarter (a confident
    /// verdict) shows landscape content, so it is deferred; a doubtful hint
    /// is not applied, so it does not change the clip's aspect (doubt alone
    /// defers it).
    #[test]
    fn an_auto_turned_portrait_clip_is_judged_as_it_will_render() {
        let pool = vec![clip(0.5), clip(0.4)];
        let turned = |confident| {
            let mut s = Signals::default();
            s.set_verdict(
                pool[0].id,
                eidetic_ml::orientation::Verdict {
                    turn_cw: 270,
                    confident,
                },
            );
            judged(s, &pool, &[TALL, TALL], &[], Fit::Auto, PORTRAIT)
        };
        let s = turned(true);
        assert!(s.is_misfit(pool[0].id) && !s.is_misfit(pool[1].id));
        assert_eq!(diverse_order(&pool, &s), vec![1, 0]);
        let s = turned(false);
        assert!(!s.is_misfit(pool[0].id), "a hint is not applied");
        assert!(s.is_doubtful(pool[0].id));
        assert_eq!(diverse_order(&pool, &s), vec![1, 0]);
    }

    /// A repeat of a placed shot still comes after every other shot, one
    /// that would not fill the frame included; a shot in doubt of its
    /// orientation comes after a sure one that would not fill it.
    #[test]
    fn misfits_rank_below_doubt_and_above_repeats() {
        // 0 portrait, 1 a portrait repeat of 0, 2 a landscape misfit.
        let pool = vec![clip(0.5), clip(0.45), clip(0.4)];
        let mut s = Signals::default();
        for (j, v) in [
            (0, vec![1.0, 0.0]),
            (1, vec![1.0, 0.0]),
            (2, vec![0.0, 1.0]),
        ] {
            s.insert(
                MomentRef::of_hit(&pool[j]),
                Moment {
                    frame: None,
                    embedding: Some(v),
                    motion: None,
                },
            );
        }
        let s = judged(s, &pool, &[TALL, TALL, WIDE], &[], Fit::Auto, PORTRAIT);
        assert_eq!(diverse_order(&pool, &s), vec![0, 2, 1]);

        // 0 portrait but in doubt, 1 a sure landscape misfit.
        let pool = vec![clip(0.5), clip(0.4)];
        let mut s = Signals::default();
        s.set_verdict(
            pool[0].id,
            eidetic_ml::orientation::Verdict {
                turn_cw: 90,
                confident: false,
            },
        );
        let s = judged(s, &pool, &[TALL, WIDE], &[], Fit::Auto, PORTRAIT);
        assert_eq!(diverse_order(&pool, &s), vec![1, 0]);
    }

    /// Deferred, never excluded: a pool of only misfits still yields every
    /// shot in score order. Square-ish pictures, square-ish frames and
    /// unknown sizes are never deferred.
    #[test]
    fn misfits_are_deferred_not_dropped_and_square_or_unknown_fill() {
        let pool = vec![clip(0.5), clip(0.4), clip(0.3)];
        let s = judged(
            Signals::default(),
            &pool,
            &[WIDE, WIDE, WIDE],
            &[],
            Fit::Auto,
            PORTRAIT,
        );
        assert!(pool.iter().all(|r| s.is_misfit(r.id)));
        assert_eq!(diverse_order(&pool, &s), vec![0, 1, 2]);

        let s = judged(
            Signals::default(),
            &pool,
            &[Some((1000, 1050)), None, TALL],
            &[],
            Fit::Auto,
            PORTRAIT,
        );
        assert!(pool.iter().all(|r| !s.is_misfit(r.id)));
        let s = judged(
            Signals::default(),
            &pool,
            &[WIDE, TALL, WIDE],
            &[],
            Fit::Auto,
            (1080, 1080),
        );
        assert!(pool.iter().all(|r| !s.is_misfit(r.id)), "a square frame");
    }

    /// The mirror case and explicit styles: a landscape reel (auto = pad)
    /// defers portrait clips, faced or not, and faceless portrait photos,
    /// but not a faced photo (Ken Burns, a cover). Under cover only a
    /// faceless photo, always blur-filled, is still deferred; under blur a
    /// faced landscape clip is too.
    #[test]
    fn landscape_reels_and_explicit_styles_defer_what_they_box() {
        let land = Fit::parse("auto", false).unwrap();
        let pool = vec![clip(0.5), clip(0.45), clip(0.4)];
        let s = judged(
            Signals::default(),
            &pool,
            &[TALL, TALL, WIDE],
            &[1],
            land,
            LANDSCAPE,
        );
        assert!(s.is_misfit(pool[0].id) && s.is_misfit(pool[1].id));
        assert_eq!(diverse_order(&pool, &s), vec![2, 0, 1]);
        let photos = vec![hit(0.5, None, None), hit(0.4, None, None)];
        let s = judged(
            Signals::default(),
            &photos,
            &[TALL, TALL],
            &[1],
            land,
            LANDSCAPE,
        );
        assert!(s.is_misfit(photos[0].id), "faceless: blur-filled");
        assert!(!s.is_misfit(photos[1].id), "faced: Ken Burns covers");

        // Cover on a portrait reel: clips faced or not, and a faced photo.
        let mixed = vec![
            clip(0.5),
            clip(0.45),
            hit(0.4, None, None),
            hit(0.3, None, None),
        ];
        let s = judged(
            Signals::default(),
            &mixed,
            &[WIDE, WIDE, WIDE, WIDE],
            &[1, 2],
            Fit::Cover,
            PORTRAIT,
        );
        let deferred: Vec<bool> = mixed.iter().map(|r| s.is_misfit(r.id)).collect();
        assert_eq!(deferred, vec![false, false, false, true]);
        assert_eq!(diverse_order(&mixed, &s), vec![0, 1, 2, 3]);

        let s = judged(
            Signals::default(),
            &mixed,
            &[WIDE, WIDE, WIDE, WIDE],
            &[1, 2],
            Fit::Blur,
            PORTRAIT,
        );
        assert!(s.is_misfit(mixed[1].id), "blur fits a faced clip inside");
    }

    /// A section whose pool holds a misfit takes it only once its own
    /// portrait shots are used, before borrowing from another pool: no
    /// span is left empty and nothing is borrowed.
    #[test]
    fn plan_sections_keeps_a_section_on_its_own_pool_of_misfits() {
        let a = vec![
            hit(0.5, None, None),
            hit(0.45, None, None),
            hit(0.4, None, None),
        ];
        let b = vec![hit(0.4, None, None), hit(0.39, None, None)];
        let all: Vec<SearchResult> = a.iter().chain(&b).cloned().collect();
        let s = judged(
            Signals::default(),
            &all,
            &[WIDE, TALL, WIDE, TALL, TALL],
            &[],
            Fit::Auto,
            PORTRAIT,
        );
        let sp = spans(4, 2.0);
        let slots = plan_sections(&SectionPlan {
            spans: &sp,
            section: &[0, 0, 1, 1],
            pools: &[&a, &b],
            prefs: &[
                prefs(Lean::Any, Transition::Cut),
                prefs(Lean::Any, Transition::Cut),
            ],
            priority: &[],
            scenes: &HashMap::new(),
            focus: &HashMap::new(),
            signals: &s,
            by_time: false,
        })
        .slots;
        let ids: Vec<AssetId> = slots.iter().map(|s| s.asset).collect();
        assert_eq!(ids, vec![a[1].id, a[0].id, b[0].id, b[1].id]);
    }

    fn verdict(origin: Origin) -> OriginVerdict {
        use eidetic_ingest::origin::Evidence;
        OriginVerdict {
            origin,
            evidence: match origin {
                Origin::Camera => Evidence::CameraMake("Apple".into()),
                Origin::Received => Evidence::MessengerFilename("WhatsApp"),
                Origin::Unknown => Evidence::Nothing,
            },
        }
    }

    /// The deferral tiers, most-deferred last: a repeat, then a clipped
    /// frame, then received footage, then a doubtful orientation, then a
    /// misfit, whatever their scores. A received shot waits even behind a
    /// doubtful and a letterboxed camera shot; unknown-source shots rank
    /// with camera ones.
    #[test]
    fn picks_defer_clipped_then_received_behind_doubt_and_misfit_but_ahead_of_repeats() {
        // 0 received, 1 clipped, 2 doubtful, 3 misfit, 4 plain camera, 5
        // unknown, 6 a repeat of 4: best score first.
        let pool: Vec<SearchResult> = (0..7).map(|i| clip(0.9 - i as f32 * 0.05)).collect();
        let mut sizes = vec![TALL; 7];
        sizes[3] = WIDE;
        let mut s = judged(Signals::default(), &pool, &sizes, &[], Fit::Auto, PORTRAIT);
        s.set_origin(pool[0].id, verdict(Origin::Received));
        s.set_clipped(MomentRef::of_hit(&pool[1]), Clipped::Dark);
        s.set_verdict(
            pool[2].id,
            eidetic_ml::orientation::Verdict {
                turn_cw: 90,
                confident: false,
            },
        );
        for j in [1, 2, 3, 4] {
            s.set_origin(pool[j].id, verdict(Origin::Camera));
        }
        s.set_origin(pool[5].id, verdict(Origin::Unknown));
        for (j, v) in [(4, vec![1.0, 0.0]), (6, vec![1.0, 0.0])] {
            s.insert(
                MomentRef::of_hit(&pool[j]),
                Moment {
                    frame: None,
                    embedding: Some(v),
                    motion: None,
                },
            );
        }
        assert!(s.is_received(pool[0].id) && !s.is_received(pool[5].id));
        assert_eq!(diverse_order(&pool, &s), vec![4, 5, 3, 2, 0, 1, 6]);

        // plan() cuts in that order and marks the clipped slot.
        let slots = plan(&pool, 100.0, &HashMap::new(), &s).slots;
        let ids: Vec<AssetId> = slots.iter().map(|x| x.asset).collect();
        let want: Vec<AssetId> = [4, 5, 3, 2, 0, 1, 6].iter().map(|&j| pool[j].id).collect();
        assert_eq!(ids, want);
        let exposure: Vec<Option<Clipped>> = slots.iter().map(|x| x.exposure).collect();
        assert_eq!(exposure[5], Some(Clipped::Dark));
        assert_eq!(exposure.iter().flatten().count(), 1);
    }

    /// A shot the screen flagged as junk or scored 3 or less waits behind a
    /// clipped frame and a received shot, but ahead of a repeat; a private
    /// one that reaches a pool waits there too. An unscreened shot and a
    /// clean verdict rank as if nothing were screened.
    #[test]
    fn screened_down_shots_wait_behind_clipped_and_received_but_ahead_of_repeats() {
        use eidetic_core::screen::Flag;
        let screen = |score, flags: &[Flag]| Screen {
            score,
            flags: flags.to_vec(),
        };
        // 0 junk, 1 scored 2, 2 private, 3 clipped, 4 received, 5 a clean
        // verdict, 6 unscreened, 7 a repeat of 6: best score first.
        let pool: Vec<SearchResult> = (0..8)
            .map(|i| hit(0.9 - i as f32 * 0.05, None, None))
            .collect();
        let mut s = Signals::default();
        s.set_screen(pool[0].id, screen(9, &[Flag::Screenshot]));
        s.set_screen(pool[1].id, screen(2, &[]));
        s.set_screen(pool[2].id, screen(8, &[Flag::Nudity]));
        s.set_clipped(MomentRef::of_hit(&pool[3]), Clipped::Dark);
        s.set_origin(pool[4].id, verdict(Origin::Received));
        s.set_screen(pool[5].id, screen(4, &[]));
        for j in [6, 7] {
            s.insert(
                MomentRef::of_hit(&pool[j]),
                Moment {
                    frame: None,
                    embedding: Some(vec![1.0, 0.0]),
                    motion: None,
                },
            );
        }
        assert!(!s.is_screened_down(pool[5].id) && !s.is_screened_down(pool[6].id));
        assert_eq!(diverse_order(&pool, &s), vec![5, 6, 4, 3, 0, 1, 2, 7]);
    }

    /// A blown frame defers like a dark one, and below received footage.
    #[test]
    fn a_clipped_frame_waits_behind_a_received_shot() {
        let pool = vec![hit(0.9, None, None), hit(0.5, None, None)];
        let mut s = Signals::default();
        s.set_clipped(MomentRef::of_hit(&pool[0]), Clipped::Blown);
        s.set_origin(pool[1].id, verdict(Origin::Received));
        assert_eq!(diverse_order(&pool, &s), vec![1, 0]);
    }

    /// A section takes a received shot only once its own pool has no other
    /// unused shot, and before it borrows a camera shot from another pool;
    /// the clipped moment of a video is keyed by its moment, so another
    /// moment of the same clip is not deferred.
    #[test]
    fn plan_sections_defers_received_and_clipped_within_a_sections_pool() {
        let a = vec![
            hit(0.9, None, None),
            hit(0.5, None, None),
            hit(0.45, None, None),
        ];
        let b = vec![hit(0.8, None, None)];
        let mut s = Signals::default();
        s.set_origin(a[0].id, verdict(Origin::Received));
        s.set_clipped(MomentRef::of_hit(&a[1]), Clipped::Dark);
        let sp = spans(4, 2.0);
        let slots = plan_sections(&SectionPlan {
            spans: &sp,
            section: &[0, 0, 0, 1],
            pools: &[&a, &b],
            prefs: &[
                prefs(Lean::Any, Transition::Cut),
                prefs(Lean::Any, Transition::Cut),
            ],
            priority: &[],
            scenes: &HashMap::new(),
            focus: &HashMap::new(),
            signals: &s,
            by_time: false,
        })
        .slots;
        let ids: Vec<AssetId> = slots.iter().map(|x| x.asset).collect();
        assert_eq!(ids, vec![a[2].id, a[0].id, a[1].id, b[0].id]);
        assert_eq!(slots[2].exposure, Some(Clipped::Dark));
        assert_eq!(slots[0].exposure, None);

        let video = clip(0.9);
        let other_moment = SearchResult {
            frame_ts: Some(6.0),
            ..video.clone()
        };
        let mut s = Signals::default();
        s.set_clipped(MomentRef::of_hit(&video), Clipped::Dark);
        assert_eq!(s.clipped(MomentRef::of_hit(&other_moment)), None);
    }

    // -- spreading a sectioned plan over days and clips ----------------------

    /// A hit taken at noon UTC on December `day` (None: undated).
    fn on_day(
        day: Option<u32>,
        score: f32,
        frame_ts: Option<f64>,
        dur: Option<f64>,
    ) -> SearchResult {
        use chrono::TimeZone;
        SearchResult {
            date_taken: day.map(|d| chrono::Utc.with_ymd_and_hms(2025, 12, d, 12, 0, 0).unwrap()),
            ..hit(score, frame_ts, dur)
        }
    }

    /// Photos on `day`, scoring `top`, `top - 0.01`, ...
    fn photos_on(day: u32, top: f32, n: usize) -> Vec<SearchResult> {
        (0..n)
            .map(|i| on_day(Some(day), top - i as f32 * 0.01, None, None))
            .collect()
    }

    /// Another moment of the video `v`, at `ts` and scoring `score`.
    fn moment(v: &SearchResult, ts: f64, score: f32) -> SearchResult {
        SearchResult {
            frame_ts: Some(ts),
            score,
            ..v.clone()
        }
    }

    /// A plan of 2 s spans, one per entry of `section`, every section
    /// planned alike, in score order.
    fn spread_plan(
        section: &[usize],
        pools: &[&[SearchResult]],
        priority: &[usize],
        signals: &Signals,
    ) -> Cut {
        spread_plan_ordered(section, pools, priority, signals, false)
    }

    /// [`spread_plan`], in story order when `by_time`.
    fn spread_plan_ordered(
        section: &[usize],
        pools: &[&[SearchResult]],
        priority: &[usize],
        signals: &Signals,
        by_time: bool,
    ) -> Cut {
        let sp = spans(section.len(), 2.0);
        let prefs = vec![prefs(Lean::Any, Transition::Cut); pools.len()];
        plan_sections(&SectionPlan {
            spans: &sp,
            section,
            pools,
            prefs: &prefs,
            priority,
            scenes: &HashMap::new(),
            focus: &HashMap::new(),
            signals,
            by_time,
        })
    }

    fn ids(cut: &Cut) -> Vec<AssetId> {
        cut.slots.iter().map(|s| s.asset).collect()
    }

    /// Slots per capture day of the hits in `pool`.
    fn per_day(cut: &Cut, pool: &[SearchResult]) -> HashMap<Option<u32>, usize> {
        use chrono::Datelike;
        let mut days = HashMap::new();
        for s in &cut.slots {
            let r = pool.iter().find(|r| r.id == s.asset).unwrap();
            *days.entry(r.date_taken.map(|d| d.day())).or_default() += 1;
        }
        days
    }

    /// One day holds the best shots, three others two each: each of the
    /// four days gives its share (8 spans over 4 days) before any gives
    /// more, and the best-scoring shot, doubtful, waits behind them all.
    #[test]
    fn plan_sections_spreads_shots_over_days() {
        let mut pool = vec![on_day(Some(2), 0.95, None, None)];
        pool.extend(photos_on(1, 0.90, 6));
        pool.extend(photos_on(2, 0.60, 2));
        pool.extend(photos_on(3, 0.58, 2));
        pool.extend(photos_on(4, 0.56, 2));
        let mut s = Signals::default();
        let doubtful = eidetic_ml::orientation::Verdict {
            turn_cw: 90,
            confident: false,
        };
        s.set_verdict(pool[0].id, doubtful);
        let cut = spread_plan(&[0; 8], &[&pool], &[], &s);
        let want: Vec<AssetId> = [1, 2, 7, 8, 9, 10, 11, 12]
            .iter()
            .map(|&j| pool[j].id)
            .collect();
        assert_eq!(ids(&cut), want);
        let days = per_day(&cut, &pool);
        assert!((1..=4).all(|d| days[&Some(d)] == 2), "{days:?}");
    }

    /// A day below its share whose only shot left is another moment of a
    /// clip already placed waits behind a day past its share: an unused
    /// clip ranks before the day.
    #[test]
    fn plan_sections_prefers_an_unused_clip_to_a_fresh_day() {
        let v = on_day(Some(2), 0.95, Some(2.0), Some(30.0));
        let a = vec![
            v.clone(),
            on_day(Some(1), 0.90, None, None),
            on_day(Some(1), 0.89, None, None),
        ];
        let b = vec![
            moment(&v, 20.0, 0.95),
            on_day(Some(3), 0.6, None, None),
            on_day(Some(1), 0.5, None, None),
        ];
        // 6 spans over 3 days: a share of 2.
        let cut = spread_plan(&[0, 0, 0, 1, 1, 1], &[&a, &b], &[], &Signals::default());
        assert_eq!(
            ids(&cut),
            vec![v.id, a[1].id, a[2].id, b[1].id, b[2].id, v.id],
            "day 1 gives a third shot before the clip of day 2 is used again"
        );
    }

    /// Once every day has given its share the next round starts evenly:
    /// the best day gives one more share, not every remaining span.
    #[test]
    fn plan_sections_starts_the_next_round_evenly() {
        let mut pool = photos_on(1, 0.9, 6);
        pool.extend(photos_on(2, 0.7, 5));
        pool.extend(photos_on(3, 0.5, 1));
        pool.extend(photos_on(4, 0.49, 1));
        pool.extend(photos_on(5, 0.48, 1));
        // 10 spans over 5 days: a share of 2.
        let cut = spread_plan(&[0; 10], &[&pool], &[], &Signals::default());
        let days = per_day(&cut, &pool);
        let want = HashMap::from([
            (Some(1), 4),
            (Some(2), 3),
            (Some(3), 1),
            (Some(4), 1),
            (Some(5), 1),
        ]);
        assert_eq!(days, want);
    }

    /// A day's share is the spans over the days rounded up: 7 spans over 3
    /// days give 3 each, so the best day gives 3 before the next round.
    #[test]
    fn plan_sections_rounds_the_day_share_up() {
        let mut pool = photos_on(1, 0.9, 6);
        pool.extend(photos_on(2, 0.7, 4));
        pool.extend(photos_on(3, 0.5, 4));
        let cut = spread_plan(&[0; 7], &[&pool], &[], &Signals::default());
        let want = HashMap::from([(Some(1), 3), (Some(2), 3), (Some(3), 1)]);
        assert_eq!(per_day(&cut, &pool), want);
    }

    /// With more days than spans a day may still give two shots.
    #[test]
    fn plan_sections_lets_a_day_give_at_least_two() {
        let mut pool = photos_on(1, 0.9, 3);
        pool.extend(photos_on(2, 0.7, 1));
        pool.extend(photos_on(3, 0.6, 1));
        pool.extend(photos_on(4, 0.5, 1));
        let cut = spread_plan(&[0; 3], &[&pool], &[], &Signals::default());
        let want = HashMap::from([(Some(1), 2), (Some(2), 1)]);
        assert_eq!(per_day(&cut, &pool), want);
    }

    /// Undated shots are one day among the dated ones: better-scoring as
    /// they are, they give only their share.
    #[test]
    fn plan_sections_counts_undated_shots_as_one_day() {
        let mut pool: Vec<SearchResult> = (0..4)
            .map(|i| on_day(None, 0.9 - i as f32 * 0.01, None, None))
            .collect();
        pool.extend(photos_on(1, 0.5, 2));
        let cut = spread_plan(&[0; 4], &[&pool], &[], &Signals::default());
        let want = HashMap::from([(None, 2), (Some(1), 2)]);
        assert_eq!(per_day(&cut, &pool), want);
    }

    /// Without a spread another moment of a placed clip keeps its place in
    /// score order.
    #[test]
    fn diverse_order_keeps_a_second_moment_of_a_clip_in_score_order() {
        let v = hit(0.9, Some(2.0), Some(30.0));
        let pool = vec![v.clone(), moment(&v, 20.0, 0.8), hit(0.7, None, None)];
        assert_eq!(diverse_order(&pool, &Signals::default()), vec![0, 1, 2]);
    }

    /// With every shot from one day, or none dated, and no video twice,
    /// the plan is the score-order plan: priority span first, each section
    /// from its own pool.
    #[test]
    fn plan_sections_on_one_day_or_undated_keeps_the_score_order() {
        for day in [Some(7), None] {
            let a = vec![
                on_day(day, 0.9, None, None),
                on_day(day, 0.85, Some(2.0), Some(10.0)),
                on_day(day, 0.8, None, None),
            ];
            let b = vec![
                on_day(day, 0.7, Some(3.0), Some(10.0)),
                on_day(day, 0.65, None, None),
                on_day(day, 0.6, Some(4.0), Some(10.0)),
                on_day(day, 0.55, None, None),
            ];
            let cut = spread_plan(&[0, 0, 1, 1, 1], &[&a, &b], &[3], &Signals::default());
            assert_eq!(
                ids(&cut),
                vec![a[0].id, a[1].id, b[1].id, b[0].id, b[2].id],
                "{day:?}"
            );
        }
    }

    /// Two moments of one video in two sections' pools: the second section
    /// takes its other shots instead of the same clip again.
    #[test]
    fn plan_sections_uses_a_video_once_across_sections() {
        let v = hit(0.9, Some(2.0), Some(30.0));
        let a = vec![v.clone(), hit(0.8, None, None), hit(0.7, None, None)];
        let b = vec![
            moment(&v, 20.0, 0.9),
            hit(0.6, None, None),
            hit(0.5, None, None),
        ];
        let cut = spread_plan(&[0, 0, 1, 1], &[&a, &b], &[], &Signals::default());
        assert_eq!(ids(&cut), vec![v.id, a[1].id, b[1].id, b[2].id]);
    }

    /// With too few clips a video fills three of five spans; the two that
    /// would follow each other are parted by a swap with the photo before
    /// them, and every span is still filled.
    #[test]
    fn plan_sections_parts_neighbouring_moments_of_one_video() {
        let v = hit(0.9, Some(5.0), Some(60.0));
        let (p, q) = (hit(0.85, None, None), hit(0.8, None, None));
        let pool = vec![
            v.clone(),
            p.clone(),
            q.clone(),
            moment(&v, 25.0, 0.75),
            moment(&v, 45.0, 0.7),
        ];
        let cut = spread_plan(&[0; 5], &[&pool], &[], &Signals::default());
        // Picked as V P Q V V; the fourth span trades with the third.
        assert_eq!(ids(&cut), vec![v.id, p.id, v.id, q.id, v.id]);
        assert!((total_secs(&cut.slots) - 10.0).abs() < 1e-9);
        assert_eq!(
            cut.slots[2].start + 1.0,
            25.0,
            "the moment moved with its shot"
        );
    }

    /// A pair with no legal swap stays: the only other shot sits where
    /// trading it would make a new pair.
    #[test]
    fn plan_sections_leaves_neighbours_with_no_legal_swap() {
        let v = hit(0.9, Some(5.0), Some(60.0));
        let p = hit(0.85, None, None);
        let pool = vec![
            v.clone(),
            p.clone(),
            moment(&v, 25.0, 0.75),
            moment(&v, 45.0, 0.7),
        ];
        let cut = spread_plan(&[0; 4], &[&pool], &[], &Signals::default());
        assert_eq!(ids(&cut), vec![v.id, p.id, v.id, v.id]);
    }

    /// Outside time order a pair is parted only within its own section, so
    /// every slot still shows a shot of its section's pool.
    #[test]
    fn plan_sections_parts_neighbours_only_within_their_section() {
        let v = hit(0.9, Some(5.0), Some(60.0));
        let a = vec![v.clone(), moment(&v, 25.0, 0.8)];
        let b = vec![
            hit(0.7, None, None),
            hit(0.6, None, None),
            hit(0.5, None, None),
        ];
        let section = [0, 0, 1, 1, 1];
        let cut = spread_plan(&section, &[&a, &b], &[], &Signals::default());
        assert_eq!(ids(&cut), vec![v.id, v.id, b[0].id, b[1].id, b[2].id]);
        let pools = [&a, &b];
        for (slot, &i) in cut.slots.iter().zip(&cut.first_span) {
            assert!(pools[section[i]].iter().any(|r| r.id == slot.asset));
        }
    }

    /// In story order the pair time order leaves is parted after it, here
    /// by the only partner there is: the next section's shot.
    #[test]
    fn plan_sections_parts_neighbours_across_sections_in_time_order() {
        let v = on_day(Some(1), 0.9, Some(5.0), Some(60.0));
        let a = vec![v.clone(), moment(&v, 25.0, 0.8)];
        let b: Vec<SearchResult> = (2..5)
            .map(|d| on_day(Some(d), 0.7 - d as f32 * 0.01, None, None))
            .collect();
        let section = [0, 0, 1, 1, 1];
        let cut = spread_plan_ordered(&section, &[&a, &b], &[], &Signals::default(), true);
        assert_eq!(ids(&cut), vec![v.id, b[0].id, v.id, b[1].id, b[2].id]);
    }

    /// The pass itself: the hook, kept spans and the last span hold their
    /// shots; partners come from the same length chain, must be long
    /// enough both ways and stay within a section when one is given.
    #[test]
    fn part_neighbours_keeps_the_hook_kept_and_last_spans_and_their_chain() {
        let v = hit(0.9, Some(1.0), Some(10.0));
        let (p, q, r) = (
            hit(0.5, None, None),
            hit(0.5, None, None),
            hit(0.5, None, None),
        );
        let order = |placed: &[Option<&SearchResult>]| -> Vec<AssetId> {
            placed.iter().map(|h| h.unwrap().id).collect()
        };
        let even = spans_of(&[2.0; 5]);
        let parted = |hits: [&SearchResult; 5], keep: &[usize], section: Option<&[usize]>| {
            let mut placed: Vec<Option<&SearchResult>> = hits.into_iter().map(Some).collect();
            part_neighbours(&mut placed, &even, keep, section);
            order(&placed)
        };

        // V V P Q R: the second V trades with P; the hook never moves.
        assert_eq!(
            parted([&v, &v, &p, &q, &r], &[], None),
            vec![v.id, p.id, v.id, q.id, r.id]
        );
        assert_eq!(
            parted([&v, &v, &p, &q, &r], &[1], None),
            vec![v.id, v.id, p.id, q.id, r.id]
        );
        // P Q R V V: the last span holds, so the fourth trades with R.
        assert_eq!(
            parted([&p, &q, &r, &v, &v], &[], None),
            vec![p.id, q.id, v.id, r.id, v.id]
        );
        assert_eq!(
            parted([&p, &q, &r, &v, &v], &[3], None),
            vec![p.id, q.id, r.id, v.id, v.id]
        );
        // Sections: the pair's section has no other movable span.
        let section = [0, 0, 1, 1, 1];
        assert_eq!(
            parted([&v, &v, &p, &q, &r], &[], Some(&section)),
            vec![v.id, v.id, p.id, q.id, r.id]
        );
        // A span next to an empty one keeps its shot.
        let mut placed = vec![Some(&v), Some(&v), None, Some(&p), Some(&q)];
        part_neighbours(&mut placed, &even, &[], None);
        assert!(std::ptr::eq(placed[1].unwrap(), &v));

        // P V V Q R, where the only partner that parts them is Q.
        let short = hit(0.9, Some(1.0), Some(2.0));
        let run = |lens: &[f64], v: &SearchResult| {
            let spans = spans_of(lens);
            let mut placed = vec![Some(&p), Some(v), Some(v), Some(&q), Some(&r)];
            part_neighbours(&mut placed, &spans, &[], None);
            order(&placed)
        };
        let swapped = |v: &SearchResult| vec![p.id, v.id, q.id, v.id, r.id];
        let kept = |v: &SearchResult| vec![p.id, v.id, v.id, q.id, r.id];
        assert_eq!(run(&[2.0; 5], &v), swapped(&v));
        // Q's span chains with theirs but is longer than the clip.
        assert_eq!(run(&[2.0, 2.0, 2.0, 2.02, 2.0], &short), kept(&short));
        assert_eq!(run(&[2.0, 2.0, 2.0, 2.02, 2.0], &v), swapped(&v));
        // Q's span is a different length: outside their chain.
        assert_eq!(run(&[2.0, 2.0, 2.0, 3.0, 2.0], &v), kept(&v));
        // Q is a 2 s clip, too short for the pair's 2.02 s spans.
        let short_q = hit(0.5, Some(0.0), Some(2.0));
        let spans = spans_of(&[2.0, 2.02, 2.02, 2.0, 2.0]);
        let mut placed = vec![Some(&p), Some(&v), Some(&v), Some(&short_q), Some(&r)];
        part_neighbours(&mut placed, &spans, &[], None);
        assert_eq!(order(&placed), vec![p.id, v.id, v.id, short_q.id, r.id]);
    }

    /// Every flaw [`pick`] ranks ahead of the spread's tiers.
    const FLAWS: [&str; 5] = ["screened", "clipped", "received", "doubtful", "misfit"];

    /// Signals giving `pool[j]` one of [`FLAWS`]; for "misfit" it is the
    /// only landscape shot of a portrait reel.
    fn with_flaw(flaw: &str, pool: &[SearchResult], j: usize) -> Signals {
        use eidetic_ml::orientation::Verdict;
        let id = pool[j].id;
        let mut s = Signals::default();
        match flaw {
            "screened" => s.set_screen(
                id,
                Screen {
                    score: 2,
                    flags: vec![],
                },
            ),
            "clipped" => s.set_clipped(MomentRef::of_hit(&pool[j]), Clipped::Dark),
            "received" => s.set_origin(id, verdict(Origin::Received)),
            "doubtful" => s.set_verdict(
                id,
                Verdict {
                    turn_cw: 90,
                    confident: false,
                },
            ),
            _ => {
                let mut sizes = vec![TALL; pool.len()];
                sizes[j] = WIDE;
                s = judged(s, pool, &sizes, &[], Fit::Auto, PORTRAIT);
            }
        }
        assert!(s.is_misfit(id) == (flaw == "misfit"), "{flaw}");
        s
    }

    /// A day past its share still beats a fresh day's flawed shot, for
    /// every flaw [`pick`] defers; a fresh day's unflawed shot goes first.
    #[test]
    fn a_crowded_day_beats_a_flawed_shot_from_a_fresh_day() {
        let mut pool: Vec<SearchResult> = vec![on_day(Some(2), 0.9, Some(2.0), Some(10.0))];
        pool.extend((0..4).map(|i| on_day(Some(1), 0.5 - i as f32 * 0.01, Some(2.0), Some(10.0))));
        let fresh = pool[0].id;
        // 4 spans over 2 days: a share of 2, so day 1's third and fourth
        // shots come from a crowded day.
        let cut = spread_plan(&[0; 4], &[&pool], &[], &Signals::default());
        assert_eq!(ids(&cut), vec![fresh, pool[1].id, pool[2].id, pool[3].id]);

        for flaw in FLAWS {
            let cut = spread_plan(&[0; 4], &[&pool], &[], &with_flaw(flaw, &pool, 0));
            let want: Vec<AssetId> = pool[1..].iter().map(|r| r.id).collect();
            assert_eq!(ids(&cut), want, "{flaw}");
        }
    }

    /// Another moment of a placed clip still beats an unused shot with any
    /// flaw [`pick`] defers; an unflawed unused shot goes first.
    #[test]
    fn a_used_clip_beats_a_flawed_unused_shot() {
        let v = on_day(Some(1), 0.9, Some(2.0), Some(30.0));
        let pool = vec![
            v.clone(),
            on_day(Some(1), 0.8, Some(2.0), Some(10.0)),
            moment(&v, 20.0, 0.7),
        ];
        let cut = spread_plan(&[0; 2], &[&pool], &[], &Signals::default());
        assert_eq!(ids(&cut), vec![v.id, pool[1].id]);
        for flaw in FLAWS {
            let cut = spread_plan(&[0; 2], &[&pool], &[], &with_flaw(flaw, &pool, 1));
            assert_eq!(ids(&cut), vec![v.id, v.id], "{flaw}");
        }
    }

    #[test]
    fn describe_and_notes_name_received_and_clipped_slots() {
        let mut slot = video_slot(&clip(0.5), 0.0, 3.0, None);
        assert!(!slot.describe().contains("source"), "never judged: no mark");
        slot.origin = Some((&verdict(Origin::Unknown)).into());
        assert!(
            slot.describe().ends_with(" [source unknown]"),
            "{}",
            slot.describe()
        );
        slot.origin = Some((&verdict(Origin::Camera)).into());
        assert!(slot.describe().ends_with(" [camera: make Apple]"));
        slot.origin = Some((&verdict(Origin::Received)).into());
        slot.exposure = Some(Clipped::Blown);
        assert!(
            slot.describe()
                .ends_with(" [received: WhatsApp filename] [frame blown out]"),
            "{}",
            slot.describe()
        );
        slot.exposure = Some(Clipped::Dark);
        assert!(slot.describe().ends_with(" [frame mostly near black]"));

        let plain = video_slot(&clip(0.4), 0.0, 3.0, None);
        assert!(deferral_note(std::slice::from_ref(&plain)).is_empty());
        let notes = deferral_note(&[slot, plain]);
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert!(
            notes[0].starts_with("1 slot(s) are received footage"),
            "{notes:?}"
        );
        assert!(notes[1].starts_with("1 slot(s) show a frame mostly near black or blown out"));

        // Older project files have neither field, and round-trip without them.
        let json = serde_json::to_value(video_slot(&clip(0.3), 0.0, 3.0, None)).unwrap();
        assert!(json.get("origin").is_none() && json.get("exposure").is_none());
    }

    /// The verdict a chooser reads is what the planned slot renders: for
    /// clips and photos, faced or not, under every style, the slot each
    /// planner builds fills the frame exactly when the hit was not judged
    /// a misfit.
    #[test]
    fn the_fill_verdict_matches_the_slot_the_planner_builds() {
        let geometry = |(width, height)| Geometry {
            width,
            height,
            rotation_cw: None,
            rotation_applied: true,
        };
        for fit in [Fit::Auto, Fit::Cover, Fit::Blur, Fit::Pad] {
            for r in [clip(0.5), hit(0.5, None, None)] {
                for faced in [false, true] {
                    let focus: HashMap<AssetId, f64> =
                        faced.then_some((r.id, 0.5)).into_iter().collect();
                    let sizes = HashMap::from([(r.id, (1920, 1080))]);
                    let pool = std::slice::from_ref(&r);
                    let mut sectioned = Signals::default();
                    sectioned.judge_fill(pool, &sizes, fit, PORTRAIT, Some(&focus));
                    let mut slot = plan_sections(&SectionPlan {
                        spans: &spans(1, 2.0),
                        section: &[0],
                        pools: &[pool],
                        prefs: &[prefs(Lean::Any, Transition::Cut)],
                        priority: &[],
                        scenes: &HashMap::new(),
                        focus: &focus,
                        signals: &Signals::default(),
                        by_time: false,
                    })
                    .slots
                    .remove(0);
                    slot.geometry = Some(geometry((1920, 1080)));
                    assert_eq!(
                        fills_frame(&slot, fit, PORTRAIT),
                        Some(!sectioned.is_misfit(r.id)),
                        "sectioned {:?} faced={faced}",
                        slot.kind
                    );

                    let mut plain = Signals::default();
                    plain.judge_fill(pool, &sizes, fit, PORTRAIT, None);
                    let mut slot = plan(pool, 30.0, &HashMap::new(), &Signals::default())
                        .slots
                        .remove(0);
                    slot.geometry = Some(geometry((1920, 1080)));
                    assert_eq!(
                        fills_frame(&slot, fit, PORTRAIT),
                        Some(!plain.is_misfit(r.id)),
                        "plain {:?} faced={faced}",
                        slot.kind
                    );
                }
            }
        }
    }

    fn sized_slot(size: (u32, u32), rotate: u16, focus_x: Option<f64>) -> Slot {
        let mut slot = video_slot(&clip(0.3), 0.0, 2.0, focus_x);
        slot.rotate = rotate;
        slot.geometry = Some(Geometry {
            width: size.0,
            height: size.1,
            rotation_cw: None,
            rotation_applied: true,
        });
        slot
    }

    /// A portrait reel's plan note counts the slots that render letterboxed
    /// (a landscape clip, and a portrait-encoded clip turned a quarter) and
    /// each is marked; a faced landscape clip under auto, a portrait clip
    /// and a slot of unknown size are not. A landscape reel under pad says
    /// pillarboxed, between black bars.
    #[test]
    fn the_fill_note_and_marks_name_the_slots_that_do_not_fill() {
        let mut unknown = sized_slot((1920, 1080), 0, None);
        unknown.geometry = None;
        let slots = vec![
            sized_slot((1920, 1080), 0, None),
            sized_slot((1080, 1920), 270, None),
            sized_slot((1080, 1920), 0, None),
            sized_slot((1920, 1080), 0, Some(0.4)),
            unknown,
        ];
        assert_eq!(
            fill_note(&slots, Fit::Auto, PORTRAIT).as_deref(),
            Some(
                "2 slot(s) are landscape shots in a portrait reel and render letterboxed: their \
                 queries matched no other portrait shot the reel could use, apart from any in \
                 doubt of being sideways (marked in the cut list), received from someone else, \
                 badly exposed or flagged by the screen"
            )
        );
        let marks: Vec<Option<String>> = slots
            .iter()
            .map(|s| fill_mark(s, Fit::Auto, PORTRAIT))
            .collect();
        let strip = Some("landscape shot letterboxed over a blurred fill".to_string());
        assert_eq!(marks, vec![strip.clone(), strip, None, None, None]);
        assert_eq!(fills_frame(&slots[4], Fit::Auto, PORTRAIT), None);

        assert_eq!(fill_note(&slots[2..], Fit::Auto, PORTRAIT), None);
        assert_eq!(fill_note(&slots, Fit::Cover, PORTRAIT), None);

        let tall = [sized_slot((1080, 1920), 0, None)];
        let note = fill_note(&tall, Fit::Pad, LANDSCAPE).unwrap();
        assert!(
            note.starts_with(
                "1 slot(s) are portrait shots in a landscape reel and render pillarboxed"
            ),
            "{note}"
        );
        assert_eq!(
            fill_mark(&tall[0], Fit::Pad, LANDSCAPE).as_deref(),
            Some("portrait shot pillarboxed between black bars")
        );
    }

    /// Repeats compare at the model's thresholds: under so400m two photos
    /// need 0.946, a pair with a video frame only 0.91 (it scores frames
    /// lower than base and photos higher); base uses 0.92 for both.
    #[test]
    fn repeats_use_the_models_photo_and_frame_thresholds() {
        let so400m = "siglip2-so400m-patch14-384@8ecf3f2bbb135bec33f4bb721c11479bf6a8a254";
        // Two unit vectors whose cosine is `cos`.
        let pair = |cos: f32| (vec![1.0, 0.0], vec![cos, (1.0 - cos * cos).sqrt()]);
        let repeats = |model: &str, cos: f32, video: bool| {
            let mut s = Signals::for_model(model);
            let (va, vb) = pair(cos);
            let (a, b) = (
                MomentRef {
                    asset: AssetId::new(),
                    at: video.then_some(1.0),
                },
                MomentRef {
                    asset: AssetId::new(),
                    at: None,
                },
            );
            for (r, v) in [(a, va), (b, vb)] {
                s.insert(
                    r,
                    Moment {
                        frame: r.at,
                        embedding: Some(v),
                        motion: None,
                    },
                );
            }
            s.repeats(a, b)
        };
        // Photos at 0.93: a repeat for base, not for so400m.
        assert!(repeats("", 0.93, false));
        assert!(!repeats(so400m, 0.93, false));
        // A frame and a photo at 0.915: a repeat for so400m, not for base.
        assert!(repeats(so400m, 0.915, true));
        assert!(!repeats("", 0.915, true));
    }

    /// Thin footage merges split bars back, evenly through the drop; enough
    /// footage changes nothing.
    #[test]
    fn fit_supply_merges_split_bars_only_while_clips_run_short() {
        let mut grid = inferred_grid(20.0, (0..40).step_by(4).collect());
        grid.high_energy = vec![(0.0, 20.0)];
        let spans = beat_spans(&grid, 16.0);
        // Eight 2 s bars, each split at its middle beat: 16 one-second spans.
        assert_eq!(spans.len(), 16);
        assert_eq!(fit_supply(spans.clone(), &grid, 16), spans);
        assert_eq!(fit_supply(spans.clone(), &grid, 40), spans);

        let fitted = fit_supply(spans.clone(), &grid, 12);
        assert_eq!(fitted.len(), 12);
        // Four whole bars, spread evenly (bars 1, 3, 5 and 7 of 8)...
        let whole: Vec<f64> = fitted
            .iter()
            .filter(|s| s.end - s.start > 1.5)
            .map(|s| s.start)
            .collect();
        assert_eq!(whole, vec![2.0, 6.0, 10.0, 14.0]);
        // ...and the reel still covers the same time, on the same bar lines.
        assert_eq!(fitted.last().unwrap().end, 16.0);
        assert!(fitted.windows(2).all(|w| w[0].end == w[1].start));

        // Never below one span per bar: there is nothing left to merge.
        assert_eq!(fit_supply(spans, &grid, 3).len(), 8);
    }

    /// A short pickup absorbed into the first bar leaves that bar off the
    /// bar-line flag; it is still a bar whose halves can merge.
    #[test]
    fn fit_supply_merges_a_first_bar_that_absorbed_its_pickup() {
        let mut grid = inferred_grid(20.0, (0..40).step_by(4).collect());
        grid.beats.iter_mut().for_each(|b| *b += 0.3);
        grid.high_energy = vec![(0.0, 20.0)];
        let spans = beat_spans(&grid, 8.3);
        assert!(!spans[0].on_downbeat && !spans[1].on_downbeat);
        let fitted = fit_supply(spans, &grid, 1);
        assert_eq!(starts(&fitted)[..2], [0.0, 2.3]);
    }

    /// A calm 4-beat span that straddles the start of a drop is hot by its
    /// midpoint but is not a 2-beat span: pairing it would shift every later
    /// cut by two beats.
    #[test]
    fn fit_supply_keeps_the_phrase_when_a_span_straddles_a_drop() {
        let mut grid = grid_120bpm(30.0);
        grid.high_energy = vec![(2.5, 10.0)];
        let spans = beat_spans(&grid, 12.0);
        assert_eq!(
            starts(&spans),
            vec![0.0, 2.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0]
        );
        let fitted = fit_supply(spans.clone(), &grid, spans.len() - 3);
        assert_eq!(starts(&fitted), vec![0.0, 2.0, 4.0, 6.0, 8.0, 10.0]);
    }

    #[test]
    fn fit_supply_pairs_hot_beat_spans_without_bars() {
        let grid = hot_grid();
        // [0,2) [2,4) | hot [4,5) [5,6) [6,7) [7,8) | [8,10) [10,12)
        let spans = beat_spans(&grid, 12.0);
        assert_eq!(spans.len(), 8);
        let fitted = fit_supply(spans, &grid, 6);
        assert_eq!(starts(&fitted), vec![0.0, 2.0, 4.0, 6.0, 8.0, 10.0]);
    }

    #[test]
    fn beat_spans_cut_every_four_beats_normally() {
        let spans = beat_spans(&grid_120bpm(20.0), 10.0);
        // 4 beats at 120 BPM = 2 s per span, 5 spans in 10 s.
        assert_eq!(spans.len(), 5, "{spans:?}");
        assert!((spans[0].end - spans[0].start - 2.0).abs() < 1e-9);
        assert_eq!(spans[0].start, 0.0, "lead-in merges into the first span");
        assert!(
            spans.iter().all(|s| !s.on_downbeat),
            "Ellis bars are never real"
        );
    }

    /// Ellis's downbeats are a guess: even when they say "bar every 3",
    /// the planner keeps its 4-beat pulse and never marks a downbeat.
    #[test]
    fn heuristic_downbeats_do_not_drive_bar_spans() {
        let mut grid = grid_120bpm(20.0);
        grid.downbeats = (0..grid.beats.len()).step_by(3).collect();
        let spans = beat_spans(&grid, 10.0);
        assert_eq!(starts(&spans), vec![0.0, 2.0, 4.0, 6.0, 8.0]);
        assert!(spans.iter().all(|s| !s.on_downbeat));
    }

    #[test]
    fn inferred_three_four_bars_cut_every_three_beats() {
        let bars: Vec<usize> = (0..40).step_by(3).collect();
        let spans = beat_spans(&inferred_grid(20.0, bars), 9.0);
        // 3 beats x 0.5 s = 1.5 s bars, not the 2 s a 4-beat guess makes.
        assert_eq!(starts(&spans), vec![0.0, 1.5, 3.0, 4.5, 6.0, 7.5]);
        assert!(spans.iter().all(|s| s.on_downbeat), "{spans:?}");
        assert!((spans[5].end - 9.0).abs() < 1e-9);
    }

    /// Mixed meter (7/8-style 3+4 bars): each span is exactly one bar.
    #[test]
    fn inferred_irregular_bars_follow_the_model() {
        let spans = beat_spans(&inferred_grid(20.0, vec![0, 3, 7, 10, 14]), 8.5);
        assert_eq!(starts(&spans), vec![0.0, 1.5, 3.5, 5.0, 7.0]);
        let lens: Vec<f64> = spans.iter().map(|s| s.end - s.start).collect();
        assert_eq!(lens, vec![1.5, 2.0, 1.5, 2.0, 1.5]);
    }

    #[test]
    fn a_long_pickup_becomes_its_own_lead_in() {
        // Two pickup beats (1.0 s) before the first bar at beat 2.
        let bars: Vec<usize> = (2..40).step_by(4).collect();
        let spans = beat_spans(&inferred_grid(20.0, bars), 9.0);
        assert_eq!(starts(&spans), vec![0.0, 1.0, 3.0, 5.0, 7.0]);
        assert!(!spans[0].on_downbeat, "the pickup is not a bar");
        assert!(spans[1..].iter().all(|s| s.on_downbeat));
    }

    #[test]
    fn a_short_pickup_merges_into_the_first_bar() {
        // One pickup beat (0.5 s < the 0.6 s floor): no flash-cut lead-in.
        let bars: Vec<usize> = (1..40).step_by(4).collect();
        let spans = beat_spans(&inferred_grid(20.0, bars), 8.5);
        assert_eq!(starts(&spans), vec![0.0, 2.5, 4.5, 6.5]);
        assert!(!spans[0].on_downbeat, "the cut at 0.5 s was absorbed");
        assert!((spans[0].end - 2.5).abs() < 1e-9);
    }

    #[test]
    fn inferred_hot_bars_split_at_the_middle_beat() {
        let bars: Vec<usize> = (0..40).step_by(4).collect();
        let mut grid = inferred_grid(20.0, bars);
        grid.high_energy = vec![(4.0, 8.0)];
        let spans = beat_spans(&grid, 10.0);
        assert_eq!(starts(&spans), vec![0.0, 2.0, 4.0, 5.0, 6.0, 7.0, 8.0]);
        let on: Vec<bool> = spans.iter().map(|s| s.on_downbeat).collect();
        assert_eq!(on, vec![true, true, true, false, true, false, true]);
    }

    #[test]
    fn beat_spans_densify_in_high_energy_sections() {
        let mut grid = grid_120bpm(20.0);
        grid.high_energy = vec![(4.0, 8.0)];
        let spans = beat_spans(&grid, 12.0);
        let in_hot: Vec<f64> = spans
            .iter()
            .filter(|s| s.start >= 4.0 && s.start < 8.0)
            .map(|s| s.end - s.start)
            .collect();
        assert!(!in_hot.is_empty());
        assert!(
            in_hot.iter().all(|d| (*d - 1.0).abs() < 1e-9),
            "2-beat cuts in the hot section: {in_hot:?}"
        );
    }

    #[test]
    fn plan_synced_fills_spans_and_ends_when_shots_run_out() {
        let grid = grid_120bpm(30.0);
        // Two strong hits for many spans: reel ends after two spans.
        let results = vec![hit(0.5, Some(5.0), Some(60.0)), hit(0.5, None, None)];
        let slots = plan_synced(
            &results,
            &grid,
            20.0,
            &HashMap::new(),
            &HashMap::new(),
            &Signals::default(),
        )
        .slots;
        assert_eq!(slots.len(), 2);
        assert!((slots[0].duration - 2.0).abs() < 1e-9, "span-sized clip");
        assert!((total_secs(&slots) - 4.0).abs() < 1e-9);
        // No face data in the test fixtures, so the photo renders
        // scenic (blur-fill) — the auto-framing default.
        assert_eq!(slots[1].kind, SlotKind::PhotoScenic);
        assert!((slots[1].duration - 2.0).abs() < 1e-9);
    }

    /// The best match is a 0.15 s clip, far shorter than any 2 s span: it is
    /// left out (and counted), every slot fills its span from its own
    /// footage, and every cut stays on the beat grid.
    #[test]
    fn plan_synced_leaves_out_a_clip_shorter_than_its_span() {
        let grid = grid_120bpm(30.0);
        let short = hit(0.9, Some(0.05), Some(0.15));
        let mut results = vec![short.clone()];
        results.extend((0..3).map(|i| hit(0.8 - i as f32 * 0.01, Some(5.0), Some(30.0))));
        results.extend((0..3).map(|i| hit(0.7 - i as f32 * 0.01, None, None)));
        let cut = plan_synced(
            &results,
            &grid,
            8.0,
            &HashMap::new(),
            &HashMap::new(),
            &Signals::default(),
        );
        let slots = &cut.slots;
        assert!(slots.iter().all(|s| s.asset != short.id), "{slots:?}");
        assert!(
            slots.iter().all(|s| s.duration >= MIN_SLOT_SECS),
            "{slots:?}"
        );
        let spans = beat_spans(&grid, 8.0);
        assert_eq!(slots.len(), spans.len());
        let mut end = 0.0;
        for (slot, span) in slots.iter().zip(&spans) {
            end += slot.duration;
            assert!((end - span.end).abs() < 1e-9, "{end} vs {span:?}");
            if slot.kind == SlotKind::Video {
                assert!(slot.start + slot.duration <= 30.0 + 1e-9);
            }
        }
        assert_eq!(cut.short_clips, 1);
    }

    /// Clips too short for any span are no supply: with four of them at the
    /// top of the ranking and twelve long clips for sixteen split hot bars,
    /// four bars merge back so the twelve fill the whole track.
    #[test]
    fn plan_synced_merges_bars_when_short_clips_lead_the_ranking() {
        let mut grid = inferred_grid(20.0, (0..40).step_by(4).collect());
        grid.high_energy = vec![(0.0, 20.0)];
        assert_eq!(beat_spans(&grid, 16.0).len(), 16);
        let mut results: Vec<SearchResult> = (0..4)
            .map(|i| hit(0.9 - i as f32 * 0.001, Some(0.05), Some(0.15)))
            .collect();
        results.extend((0..12).map(|i| hit(0.85 - i as f32 * 0.001, Some(5.0), Some(30.0))));
        let cut = plan_synced(
            &results,
            &grid,
            16.0,
            &HashMap::new(),
            &HashMap::new(),
            &Signals::default(),
        );
        assert_eq!(cut.slots.len(), 12, "{:?}", cut.slots);
        assert_eq!(cut.spans_end, Some(16.0));
        assert_eq!(short_reel_note(total_secs(&cut.slots), 16.0, ""), None);
        assert_eq!(cut.short_clips, 4);
    }

    /// The silent plan cuts at least half a second, so a 0.15 s clip is
    /// left out rather than cut past its end; a long clip matched near its
    /// end still finishes inside the file.
    #[test]
    fn plan_leaves_out_a_clip_too_short_for_its_cut() {
        let short = hit(0.9, Some(0.05), Some(0.15));
        let tail = hit(0.8, Some(9.9), Some(10.0));
        let results = vec![short.clone(), tail.clone(), hit(0.7, None, None)];
        let cut = plan(&results, 30.0, &HashMap::new(), &Signals::default());
        let slots = &cut.slots;
        assert!(slots.iter().all(|s| s.asset != short.id), "{slots:?}");
        assert_eq!(slots.len(), 2);
        assert!(
            slots[0].start + slots[0].duration <= 10.0 + 1e-9,
            "{slots:?}"
        );
        assert!(slots.iter().all(|s| s.duration >= MIN_SLOT_SECS));
        assert_eq!(cut.short_clips, 1);
    }

    #[test]
    fn plan_synced_marks_crossfades_at_section_boundaries() {
        let mut grid = grid_120bpm(30.0);
        // Sections: calm [0,4), hot [4,8), calm [8,...). At 120 BPM the
        // spans are [0,2) [2,4) [4,5) [5,6) [6,7) [7,8) [8,10) ...
        grid.high_energy = vec![(4.0, 8.0)];
        let results: Vec<_> = (0..12).map(|_| hit(0.5, None, None)).collect();
        let slots = plan_synced(
            &results,
            &grid,
            12.0,
            &HashMap::new(),
            &HashMap::new(),
            &Signals::default(),
        )
        .slots;
        let spans = beat_spans(&grid, 12.0);
        let fades: Vec<usize> = slots
            .iter()
            .enumerate()
            .filter(|(_, s)| matches!(s.transition_in, Transition::Crossfade { .. }))
            .map(|(i, _)| i)
            .collect();
        // Exactly the two joints where the energy state flips.
        let expected: Vec<usize> = (1..spans.len())
            .filter(|&i| {
                grid.is_high_energy((spans[i - 1].start + spans[i - 1].end) / 2.0)
                    != grid.is_high_energy((spans[i].start + spans[i].end) / 2.0)
            })
            .collect();
        assert_eq!(fades, expected);
        assert_eq!(fades.len(), 2, "into the hot section and out of it");
    }

    #[test]
    fn plan_synced_saves_the_hero_shot_for_the_drop() {
        let mut grid = grid_120bpm(30.0);
        grid.high_energy = vec![(4.0, 8.0)];
        // Distinct descending scores so slots are traceable to hits.
        let results: Vec<_> = (0..12)
            .map(|i| hit(0.5 - i as f32 * 0.01, None, None))
            .collect();
        let slots = plan_synced(
            &results,
            &grid,
            12.0,
            &HashMap::new(),
            &HashMap::new(),
            &Signals::default(),
        )
        .slots;
        // Spans: [0,2) [2,4) | hot [4,5) [5,6) [6,7) [7,8) | [8,10) [10,12).
        // The first hot span (index 2) is the drop: it gets the best hit.
        assert!((slots[2].score - 0.5).abs() < 1e-6, "hero on the drop");
        // The reel still opens with the best remaining hit.
        assert!((slots[0].score - 0.49).abs() < 1e-6);
        // Everything else keeps score order down the timeline.
        assert!(slots[3].score > slots[4].score);
    }

    /// The pickup-boundary case: the drop starts at t=0 with a 1 s pickup
    /// before the first real bar at 1.0 s. The hero belongs on that bar
    /// line, not on the pickup — while an Ellis grid, which has no real
    /// bars, keeps the old first-span rule.
    #[test]
    fn inferred_hero_lands_on_the_first_bar_line_of_the_drop() {
        let bars: Vec<usize> = (2..60).step_by(4).collect();
        let mut grid = inferred_grid(30.0, bars);
        grid.high_energy = vec![(0.0, 6.0)];
        let results: Vec<_> = (0..16)
            .map(|i| hit(0.5 - i as f32 * 0.01, None, None))
            .collect();
        let plan = |g: &BeatGrid| {
            plan_synced(
                &results,
                g,
                10.0,
                &HashMap::new(),
                &HashMap::new(),
                &Signals::default(),
            )
            .slots
        };

        let spans = beat_spans(&grid, 10.0);
        assert_eq!(spans[0].start, 0.0);
        assert!(!spans[0].on_downbeat && spans[1].on_downbeat);
        assert_eq!(spans[1].start, 1.0);
        let slots = plan(&grid);
        assert!((slots[1].score - 0.5).abs() < 1e-6, "hero on the bar line");
        assert!(
            (slots[0].score - 0.49).abs() < 1e-6,
            "pickup gets the next best"
        );
        assert!((slots[0].duration - 1.0).abs() < 1e-9, "pickup span is 1 s");

        let mut heuristic = grid.clone();
        heuristic.tracker = eidetic_ingest::beats::Tracker::Ellis;
        heuristic.model = None;
        let slots = plan(&heuristic);
        assert!((slots[0].score - 0.5).abs() < 1e-6, "Ellis: first span");
    }

    /// The drop starts between bar lines (t=1, bars at 0/2/4/6). The bar
    /// [0,2) straddles it and its midpoint is hot, but it starts before the
    /// drop: the hero belongs on the first bar line inside it, t=2.
    #[test]
    fn inferred_hero_skips_a_bar_that_starts_before_the_drop() {
        let bars: Vec<usize> = (0..60).step_by(4).collect();
        let mut grid = inferred_grid(30.0, bars);
        grid.high_energy = vec![(1.0, 7.0)];
        let results: Vec<_> = (0..16)
            .map(|i| hit(0.5 - i as f32 * 0.01, None, None))
            .collect();
        let plan = |g: &BeatGrid| {
            plan_synced(
                &results,
                g,
                10.0,
                &HashMap::new(),
                &HashMap::new(),
                &Signals::default(),
            )
            .slots
        };

        let spans = beat_spans(&grid, 10.0);
        assert_eq!(starts(&spans)[..2], [0.0, 2.0]);
        assert!(grid.is_high_energy((spans[0].start + spans[0].end) / 2.0));
        let slots = plan(&grid);
        assert!((slots[1].score - 0.5).abs() < 1e-6, "hero on the t=2 bar");
        assert!((slots[0].score - 0.49).abs() < 1e-6, "not before the drop");

        // Ellis keeps its first-hot-span rule unchanged.
        let mut heuristic = grid.clone();
        heuristic.tracker = eidetic_ingest::beats::Tracker::Ellis;
        heuristic.model = None;
        let slots = plan(&heuristic);
        assert!((slots[0].score - 0.5).abs() < 1e-6);
    }

    #[test]
    fn plan_synced_cuts_three_four_on_every_bar() {
        let bars: Vec<usize> = (0..60).step_by(3).collect();
        let grid = inferred_grid(30.0, bars);
        let results: Vec<_> = (0..8).map(|_| hit(0.5, None, None)).collect();
        let slots = plan_synced(
            &results,
            &grid,
            6.0,
            &HashMap::new(),
            &HashMap::new(),
            &Signals::default(),
        )
        .slots;
        let lens: Vec<f64> = slots.iter().map(|s| s.duration).collect();
        assert_eq!(lens, vec![1.5, 1.5, 1.5, 1.5]);
    }

    #[test]
    fn plan_always_takes_at_least_one_strong_hit() {
        // Target shorter than the first segment still yields that segment.
        let results = vec![hit(0.5, Some(5.0), Some(60.0))];
        assert_eq!(
            plan(&results, 1.0, &HashMap::new(), &Signals::default())
                .slots
                .len(),
            1
        );
    }

    #[test]
    fn transition_parse_names_and_durations() {
        assert_eq!(Transition::parse("cut").unwrap(), Transition::Cut);
        assert_eq!(
            Transition::parse("crossfade").unwrap(),
            Transition::Crossfade { secs: 0.5 }
        );
        assert_eq!(
            Transition::parse("crossfade:0.8").unwrap(),
            Transition::Crossfade { secs: 0.8 }
        );
        assert_eq!(
            Transition::parse("dip").unwrap(),
            Transition::DipToBlack { secs: 0.7 }
        );
        assert_eq!(
            Transition::parse("whip").unwrap(),
            Transition::Whip { secs: 0.2 }
        );
        assert!(Transition::parse("zoom").is_err());
        assert!(Transition::parse("slide:9").is_err(), "outside 0..3s");
        assert!(Transition::parse("slide:x").is_err());
    }

    #[test]
    fn a_flash_parses_its_fade_then_its_strength_and_is_a_cut() {
        let flash = |strength, fade| Transition::Flash { strength, fade };
        assert_eq!(Transition::parse("flash").unwrap(), flash(0.6, 0.3));
        assert_eq!(Transition::parse("flash:0.2").unwrap(), flash(0.6, 0.2));
        assert_eq!(Transition::parse("flash:0.5:1").unwrap(), flash(1.0, 0.5));
        for (spec, want) in [
            ("flash:0.7", "a flash's fade is 0.7; it must be 0.1 to 0.6"),
            (
                "flash:0.3:0",
                "a flash's strength is 0; it must be 0.1 to 1",
            ),
            ("flash:x", "bad flash number \"x\""),
            (
                "flash:0.3:0.6:1",
                "flash, flash:FADE or flash:FADE:STRENGTH",
            ),
        ] {
            let err = Transition::parse(spec).unwrap_err().to_string();
            assert!(err.contains(want), "{spec}: {err}");
        }
        let err = Transition::parse("flashy").unwrap_err().to_string();
        assert!(err.contains("flash (optionally :FADE:STRENGTH"), "{err}");

        let t = flash(0.8, 0.25);
        assert_eq!(t.secs(), 0.0, "no overlap");
        assert!(t.is_cut() && Transition::Cut.is_cut());
        assert!(!Transition::Crossfade { secs: 0.5 }.is_cut());
        assert_eq!(
            compose::Joint::from(t),
            compose::Joint::Flash {
                strength: 0.8,
                fade: 0.25
            }
        );
        // Stored with its numbers, beside plain cuts.
        assert_eq!(
            serde_json::to_value(t).unwrap(),
            serde_json::json!({"flash": {"strength": 0.8, "fade": 0.25}})
        );
        let slots = [
            video_at(AssetId::new(), 0.0),
            Slot {
                transition_in: t,
                ..video_at(AssetId::new(), 0.0)
            },
        ];
        assert!(slots[1].describe().contains("[flash 0.80, 0.2s in]"));
        // The effect rules see a hard cut with no joint to wait out.
        let spans = effect_spans(&slots);
        assert!(spans[1].cut_in && spans[1].joint == 0.0, "{spans:?}");
    }

    #[test]
    fn a_freeze_title_is_checked_on_its_frozen_frame_alone_naming_its_time() {
        let p = match Effect::new(
            eidetic_render::effects::EffectKind::FreezeTitle,
            serde_json::json!({"text": "Goa", "hold": 1.5}),
        )
        .unwrap()
        {
            Effect::FreezeTitle(p) => p,
            other => panic!("{other:?}"),
        };
        let frames = Frames::freeze(2.0, p.hold);
        assert_eq!(frames, Frames::At(15));
        let size = (1080, 1920);
        let band = |head_top| FrameBand {
            head_top,
            rows: vec![(0.0, 540); 960],
        };
        let mut seen = Vec::new();
        let err = check_text_behind(2.0, frames, &p.text_behind(), size, |picks| {
            seen = picks.to_vec();
            Ok(vec![band(None)])
        })
        .unwrap_err();
        assert_eq!(seen, [15], "only the frozen frame");
        assert!(err.to_string().starts_with("no person at 0.50 s"), "{err}");
        let err = check_text_behind(2.0, frames, &p.text_behind(), size, |_| {
            Ok(vec![band(Some(100))])
        })
        .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("head too close to the top at 0.50 s: the head top is at y 200"),
            "{err}"
        );
        let pl = check_text_behind(2.0, frames, &p.text_behind(), size, |_| {
            Ok(vec![band(Some(450))])
        })
        .unwrap();
        assert_eq!(pl.head_top, 900.0);
    }

    /// A 1 s `w`x`h` clip of a flat colour `c` (e.g. `0x808080`).
    fn flat_clip(ffmpeg: &Path, dir: &Path, name: &str, c: &str, (w, h): (u32, u32)) -> PathBuf {
        let path = dir.join(name);
        let mut cmd = Command::new(ffmpeg);
        cmd.args(["-y", "-v", "error", "-f", "lavfi"])
            .args(["-i", &format!("color=c={c}:s={w}x{h}:r=30:d=1")])
            .args(["-pix_fmt", "yuv420p"])
            .arg(&path);
        subprocess::run(&mut cmd, &path, Duration::from_secs(60)).expect("ffmpeg makes a clip");
        path
    }

    /// The mean of every channel of each decoded frame of `video`.
    fn frame_means(ffmpeg: &Path, video: &Path, (w, h): (u32, u32)) -> Vec<f64> {
        let rgb = Command::new(ffmpeg)
            .args(["-v", "error", "-i"])
            .arg(video)
            .args(["-vf", "format=rgb24", "-f", "rawvideo", "-"])
            .output()
            .unwrap();
        let frame = (w * h * 3) as usize;
        rgb.stdout
            .chunks_exact(frame)
            .map(|f| f.iter().map(|&b| f64::from(b)).sum::<f64>() / frame as f64)
            .collect()
    }

    /// A flash into slot 2, drawn by the ffmpeg engine's segment overlay:
    /// near white on the cut, the incoming shot at its own brightness once
    /// the fade is over, nothing leaking into the outgoing shot; at the
    /// default strength, 0.6 of white over the shot, graded or not; and
    /// the same into a photo.
    #[test]
    fn a_flash_cut_is_near_white_at_the_cut_and_normal_after_its_fade() {
        let media = tempfile::tempdir().unwrap();
        let Some(photo) = synthetic_photo(media.path()) else {
            eprintln!("skipping: ffmpeg not installed");
            return;
        };
        let ffmpeg = eidetic_ingest::video::ffmpeg().unwrap();
        let size = (90, 160);
        let dark = flat_clip(ffmpeg, media.path(), "dark.mp4", "0x202020", size);
        let grey = flat_clip(ffmpeg, media.path(), "grey.mp4", "0x808080", size);
        let cache = tempfile::tempdir().unwrap();
        let clip = |source: &Path, transition_in| Slot {
            source: source.to_path_buf(),
            duration: 1.0,
            transition_in,
            ..video_at(AssetId::new(), 0.0)
        };
        let run = |slots: &[Slot], look, name: &str| {
            let output = media.path().join(name);
            render(
                slots,
                &[],
                &output,
                size.0,
                size.1,
                Fit::Cover,
                look,
                None,
                &Publish::default(),
                originals(cache.path()),
                cache.path(),
                cache.path(),
                Engine::Ffmpeg,
            )
            .unwrap_or_else(|e| panic!("{name}: {e:#}"));
            frame_means(ffmpeg, &output, size)
        };
        let full = Transition::parse("flash:0.3:1").unwrap();
        let m = run(
            &[clip(&dark, Transition::Cut), clip(&grey, full)],
            Look::Natural,
            "full.mp4",
        );
        assert_eq!(m.len(), 60, "a flash takes no overlap");
        let (before, cut, after) = (m[29], m[30], m[40]);
        assert!(before < 40.0, "the outgoing shot is not flashed: {before}");
        assert!(cut >= 240.0, "near white at the cut: {cut}");
        assert!(m[34] < cut && m[34] > after, "fading: {:?}", &m[30..40]);
        assert!((after - m[55]).abs() <= 3.0, "{after} vs {}", m[55]);
        assert!((after - 128.0).abs() <= 6.0, "the grey itself: {after}");

        let default = Transition::parse("flash").unwrap();
        for look in [Look::Natural, Look::Film] {
            let m = run(
                &[clip(&dark, Transition::Cut), clip(&grey, default)],
                look,
                &format!("{look:?}.mp4"),
            );
            let shot = m[50];
            let want = 0.6 * 255.0 + 0.4 * shot;
            assert!((m[30] - want).abs() <= 8.0, "{look:?}: {} vs {want}", m[30]);
            assert!((m[45] - shot).abs() <= 3.0, "{look:?}: {} vs {shot}", m[45]);
        }

        let mut still = photo_slot(photo);
        still.duration = 1.0;
        still.transition_in = full;
        let m = run(
            &[clip(&dark, Transition::Cut), still],
            Look::Natural,
            "photo.mp4",
        );
        assert!(m[30] >= 240.0, "into a photo: {}", m[30]);
        assert!(m[45] < 200.0, "the photo after the fade: {}", m[45]);

        // A fade longer than its 0.3 s slot ends with the slot: the
        // crossfade out of it (reel frames 39-44) matches a reel cut plainly
        // into that slot.
        let short = |transition_in| {
            [
                clip(&dark, Transition::Cut),
                Slot {
                    duration: 0.3,
                    ..clip(&grey, transition_in)
                },
                clip(&dark, Transition::Crossfade { secs: 0.2 }),
            ]
        };
        let long = Transition::parse("flash:0.6:1").unwrap();
        let flashed = run(&short(long), Look::Natural, "short-flash.mp4");
        let plain = run(&short(Transition::Cut), Look::Natural, "short-cut.mp4");
        assert_eq!(flashed.len(), plain.len());
        assert!(
            flashed[30] >= 240.0,
            "near white at the cut: {}",
            flashed[30]
        );
        for n in 39..45 {
            assert!(
                (flashed[n] - plain[n]).abs() <= 3.0,
                "frame {n} in the crossfade out: {} vs {}",
                flashed[n],
                plain[n]
            );
        }
    }

    /// A freeze-title's segment (always ProRes: only the effects engine
    /// draws the effect) holds its freeze frame from there on, for a moving
    /// video and a photo's push-in alike, and keeps its length; the frames
    /// before it move as without the freeze.
    #[test]
    fn a_frozen_segment_repeats_its_freeze_frame_to_its_end() {
        let media = tempfile::tempdir().unwrap();
        let Some(photo) = synthetic_photo(media.path()) else {
            eprintln!("skipping: ffmpeg not installed");
            return;
        };
        let ffmpeg = eidetic_ingest::video::ffmpeg().unwrap();
        let moving = media.path().join("moving.mp4");
        let mut cmd = Command::new(ffmpeg);
        cmd.args(["-y", "-v", "error", "-f", "lavfi"])
            .args(["-i", "testsrc2=s=90x160:r=30:d=3"])
            .args(["-pix_fmt", "yuv420p"])
            .arg(&moving);
        subprocess::run(&mut cmd, &moving, Duration::from_secs(60)).unwrap();
        let video = Slot {
            source: moving,
            duration: 2.0,
            ..video_at(AssetId::new(), 0.0)
        };
        // Texture, so the push-in changes every frame.
        let textured = photo.with_file_name("noise.png");
        lavfi_still(ffmpeg, &tinted_noise(360, 640, 4), &textured);
        let mut still = photo_slot(textured);
        still.duration = 2.0;
        let f = freeze_title::freeze_frame(2.0, 1.5, 30);
        assert_eq!(f, 15);
        for (name, slot) in [("video", video), ("photo", still)] {
            let dir = media.path().join(name);
            std::fs::create_dir(&dir).unwrap();
            let slots = [slot];
            let input = slot_input(&slots[0], 0, (90, 160), originals(media.path()), &dir)
                .unwrap()
                .0;
            let (seg, _) = prepare_segment(
                ffmpeg,
                &slots,
                0,
                &input,
                probe_video(&slots[0]).as_ref(),
                (90, 160),
                Fit::Cover,
                Look::Natural,
                0.0,
                Some(f),
                false,
                SegmentCodec::ProRes,
                &dir,
            )
            .unwrap_or_else(|e| panic!("{name}: {e:#}"));
            let md5 = Command::new(ffmpeg)
                .args(["-v", "error", "-i"])
                .arg(&seg)
                .args(["-map", "0:v", "-f", "framemd5", "-"])
                .output()
                .unwrap();
            let hashes: Vec<String> = String::from_utf8_lossy(&md5.stdout)
                .lines()
                .filter(|l| !l.starts_with('#'))
                .map(|l| l.rsplit(',').next().unwrap().trim().to_string())
                .collect();
            assert_eq!(hashes.len(), 60, "{name}: the slot's length");
            assert!(
                hashes[f..].iter().all(|h| h == &hashes[f]),
                "{name}: frozen from frame {f}: {hashes:?}"
            );
            assert_ne!(hashes[f - 1], hashes[f], "{name}: moving up to the freeze");
        }
    }

    #[test]
    fn slot_serde_round_trips() {
        let r = hit(0.42, Some(3.0), Some(20.0));
        let mut slots = plan(
            std::slice::from_ref(&r),
            30.0,
            &HashMap::new(),
            &Signals::default(),
        )
        .slots;
        slots[0].pinned = true;
        slots[0].transition_in = Transition::Crossfade { secs: 0.5 };
        let json = serde_json::to_string(&slots).unwrap();
        let back: Vec<Slot> = serde_json::from_str(&json).unwrap();
        assert_eq!(back[0].asset, slots[0].asset);
        assert_eq!(back[0].kind, SlotKind::Video);
        assert!(back[0].pinned);
        assert_eq!(back[0].transition_in, Transition::Crossfade { secs: 0.5 });
    }

    // -- quality signals (deterministic vectors, no database) ---------------

    /// Signals for `hits`: (embedding, motion) per hit, same order, keyed
    /// by each hit's matched moment.
    fn signals(hits: &[SearchResult], per: &[(Option<[f32; 3]>, Option<f32>)]) -> Signals {
        let mut s = Signals::default();
        for (h, (e, m)) in hits.iter().zip(per) {
            s.insert(
                MomentRef::of_hit(h),
                Moment {
                    frame: h.frame_ts,
                    embedding: e.map(|v| v.to_vec()),
                    motion: *m,
                },
            );
        }
        s
    }

    /// Signals keyed by each slot's own moment (what [`annotate`] reads):
    /// (resolved frame, embedding, motion) per slot.
    type SlotMoment = (Option<f64>, Option<[f32; 3]>, Option<f32>);

    fn slot_signals(slots: &[Slot], per: &[SlotMoment]) -> Signals {
        let mut s = Signals::default();
        for (slot, (frame, e, m)) in slots.iter().zip(per) {
            s.insert(
                MomentRef::of_slot(slot),
                Moment {
                    frame: *frame,
                    embedding: e.map(|v| v.to_vec()),
                    motion: *m,
                },
            );
        }
        s
    }

    fn video_at(asset: AssetId, start: f64) -> Slot {
        Slot {
            asset,
            source: PathBuf::from("/v.mp4"),
            kind: SlotKind::Video,
            start,
            duration: 2.0,
            focus_x: None,
            rotate: 0,
            sideways: None,
            score: 0.3,
            pinned: false,
            transition_in: Transition::Cut,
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
    fn two_moments_of_one_video_keep_their_own_signals() {
        // Video A at 2s is a beach, at 20s a forest; photo-like slot B is
        // the beach again. Orthogonal embeddings, different motion.
        let a = AssetId::new();
        let mut slots = vec![
            video_at(a, 1.0),
            video_at(a, 19.0),
            video_at(AssetId::new(), 4.0),
        ];
        let sig = slot_signals(
            &slots,
            &[
                (Some(2.0), Some(BEACH), Some(0.1)),
                (Some(20.0), Some(FOREST), Some(0.7)),
                (Some(5.0), Some(BEACH_AGAIN), None),
            ],
        );
        annotate(&mut slots, &sig);
        assert_eq!(slots[0].motion, Some(0.1));
        assert_eq!(slots[1].motion, Some(0.7), "not the first moment's motion");
        assert_eq!(
            similar_to(&slots, 0),
            Some(vec![3]),
            "beach repeats beach only"
        );
        assert_eq!(
            similar_to(&slots, 1),
            Some(vec![]),
            "the forest moment is distinct"
        );
        assert_eq!(similar_to(&slots, 2), Some(vec![1]));
    }

    #[test]
    fn the_same_footage_twice_is_a_repeat_even_without_embeddings() {
        let a = AssetId::new();
        // Same video, same in-point: identical footage.
        let mut slots = vec![video_at(a, 1.0), video_at(a, 1.0), video_at(a, 30.0)];
        annotate(&mut slots, &Signals::default());
        assert_eq!(similar_to(&slots, 0), Some(vec![2]));
        assert_eq!(similar_to(&slots, 1), Some(vec![1]));
        assert_eq!(
            similar_to(&slots, 2),
            None,
            "another moment, nothing to compare"
        );
    }

    #[test]
    fn variation_rotations_still_change_the_plan() {
        let hits = vec![
            hit(0.50, None, None),
            hit(0.49, None, None),
            hit(0.40, None, None),
        ];
        let ids = |s: &[Slot]| s.iter().map(|s| s.asset).collect::<Vec<_>>();
        let mut seen = Vec::new();
        for k in 0..3 {
            let mut pool = hits.clone();
            pool.rotate_left(k);
            let want: Vec<_> = pool.iter().map(|h| h.id).collect();
            let unsynced = plan(&pool, 30.0, &HashMap::new(), &Signals::default()).slots;
            assert_eq!(ids(&unsynced), want, "rotation {k} keeps its order");
            let synced = plan_synced(
                &pool,
                &grid_120bpm(30.0),
                6.0,
                &HashMap::new(),
                &HashMap::new(),
                &Signals::default(),
            )
            .slots;
            assert_eq!(ids(&synced), want, "rotation {k} opens differently");
            seen.push(ids(&synced)[0]);
        }
        seen.dedup();
        assert_eq!(seen.len(), 3, "every variation opens on a different shot");

        // Diversity still applies inside a rotated pool: the repeat of the
        // opener is deferred.
        let mut pool = hits.clone();
        pool.rotate_left(1); // 0.49, 0.40, 0.50
        let sig = signals(
            &pool,
            &[
                (Some(BEACH), None),
                (Some(FOREST), None),
                (Some(BEACH_AGAIN), None),
            ],
        );
        let slots = plan(&pool, 6.0, &HashMap::new(), &sig).slots;
        assert_eq!(ids(&slots), vec![pool[0].id, pool[1].id]);
    }

    /// The turn runs first, so the framing (crop, blur fill, Ken Burns)
    /// works on the upright picture; a quarter turn drops the face focus,
    /// which is a fraction of the unturned width, and a half turn mirrors it.
    #[test]
    fn rotation_prefixes_the_framing_and_moves_the_focus() {
        let mut s = video_at(AssetId::new(), 0.0);
        s.focus_x = Some(0.2);
        let plain = still_filter(&s, 1080, 1920, Fit::Cover);
        assert!(!plain.contains("transpose"), "{plain}");

        s.rotate = 90;
        let turned = still_filter(&s, 1080, 1920, Fit::Cover);
        assert!(turned.starts_with("transpose=clock,"), "{turned}");
        let centred = Slot {
            rotate: 0,
            sideways: None,
            focus_x: Some(0.5),
            ..s.clone()
        };
        assert_eq!(
            turned,
            format!(
                "transpose=clock,{}",
                still_filter(&centred, 1080, 1920, Fit::Cover)
            ),
            "a quarter turn centres the face crop instead of steering it"
        );
        // Auto still frames a face shot as one (cover), not as scenery.
        assert_eq!(
            still_filter(&s, 1080, 1920, Fit::Auto),
            format!(
                "transpose=clock,{}",
                still_filter(&centred, 1080, 1920, Fit::Auto)
            )
        );

        s.rotate = 270;
        assert!(still_filter(&s, 1080, 1920, Fit::Cover).starts_with("transpose=cclock,"));

        s.rotate = 180;
        let half = still_filter(&s, 1080, 1920, Fit::Cover);
        let mirrored = Slot {
            rotate: 0,
            sideways: None,
            focus_x: Some(0.8),
            ..s.clone()
        };
        assert_eq!(
            half,
            format!(
                "hflip,vflip,{}",
                still_filter(&mirrored, 1080, 1920, Fit::Cover)
            )
        );
        assert!(
            s.describe().contains("[turned 180° clockwise]"),
            "{}",
            s.describe()
        );
    }

    /// Turning a slot answers the metadata warning: the cut list stops
    /// telling an agent to fix what it already fixed.
    #[test]
    fn a_turned_slot_no_longer_warns_it_may_render_sideways() {
        let mut s = video_at(AssetId::new(), 0.0);
        s.geometry = Some(Geometry {
            width: 4000,
            height: 3000,
            rotation_cw: Some(90),
            rotation_applied: false,
        });
        assert!(s.describe().contains("may come out sideways"));
        s.rotate = 90;
        assert!(
            !s.describe().contains("may come out sideways"),
            "{}",
            s.describe()
        );
    }

    #[test]
    fn looks_parse_by_name_and_only_natural_has_no_filter() {
        for name in Look::NAMES.split(", ") {
            let look = Look::parse(name).unwrap();
            assert_eq!(serde_json::to_value(look).unwrap(), name);
            assert_eq!(look.filter().is_none(), look == Look::Natural, "{name}");
        }
        assert!(
            Look::parse("sepia")
                .unwrap_err()
                .to_string()
                .contains("valid:")
        );
    }

    #[test]
    fn parse_rotation_normalises_quarter_turns() {
        assert_eq!(parse_rotation(0).unwrap(), 0);
        assert_eq!(parse_rotation(-90).unwrap(), 270);
        assert_eq!(parse_rotation(-270).unwrap(), 90);
        assert_eq!(parse_rotation(720).unwrap(), 0);
        assert!(parse_rotation(30).is_err());
    }

    #[test]
    fn describe_shows_geometry_or_says_it_is_unknown() {
        let mut s = video_at(AssetId::new(), 0.0);
        assert!(s.describe().contains("[size unknown]"), "{}", s.describe());
        s.geometry = Some(Geometry {
            width: 1080,
            height: 1920,
            rotation_cw: Some(90),
            rotation_applied: true,
        });
        let d = s.describe();
        assert!(d.contains("[1080x1920, metadata rotation 90°]"), "{d}");
        assert!(!d.contains("sideways"), "{d}");
        s.geometry = Some(Geometry {
            width: 4000,
            height: 3000,
            rotation_cw: None,
            rotation_applied: false,
        });
        assert!(s.describe().contains("[4000x3000, no rotation metadata]"));
        s.geometry = Some(Geometry {
            width: 4000,
            height: 3000,
            rotation_cw: Some(270),
            rotation_applied: false,
        });
        assert!(s.describe().contains("may come out sideways"));
    }

    #[test]
    fn times_parse_as_seconds_or_minutes_and_seconds() {
        assert_eq!(parse_time("12.5").unwrap(), parse_time("0:12.5").unwrap());
        assert_eq!(parse_time("12.5").unwrap(), 12.5);
        assert_eq!(parse_time("1:02.25").unwrap(), 62.25);
        assert_eq!(parse_time("1:02").unwrap(), 62.0);
        assert_eq!(parse_time(" 3 ").unwrap(), 3.0);
        assert_eq!(parse_time("0").unwrap(), 0.0);
        for bad in [
            "", "0:60", "abc", "-1", "inf", "nan", "1:2:3", "1:-5", "-0:30", "0:1e1", "+1:05",
            "+5", "1e1", ".", ":5", "5:",
        ] {
            let err = parse_time(bad).unwrap_err().to_string();
            assert!(
                err.contains("give seconds (12.5) or minutes:seconds"),
                "{bad:?}: {err}"
            );
        }
    }

    #[test]
    fn clock_rounds_first_so_it_reads_back() {
        assert_eq!(clock(62.04), "1:02.0");
        assert_eq!(clock(12.5), "0:12.5");
        assert_eq!(clock(0.0), "0:00.0");
        assert_eq!(clock(59.96), "1:00.0");
        assert_eq!(clock(599.99), "10:00.0");
        for secs in [0.0, 2.5, 59.96, 62.04, 3599.95] {
            let back = parse_time(&clock(secs)).unwrap();
            assert!(
                (back - secs).abs() <= 0.05 + 1e-9,
                "{secs} -> {}",
                clock(secs)
            );
        }
    }

    #[test]
    fn describe_names_the_original_and_the_in_point() {
        let asset = AssetId::new();
        let mut s = video_at(asset, 12.5);
        assert!(
            s.describe().starts_with("/v.mp4 [from 0:12.5, 2.0s]"),
            "{}",
            s.describe()
        );
        s.filename = Some("IMG_2201.MOV".into());
        assert!(
            s.describe()
                .starts_with(&format!("IMG_2201.MOV (asset {asset}) [from 0:12.5, 2.0s]")),
            "{}",
            s.describe()
        );
        s.kind = SlotKind::Photo;
        assert!(
            s.describe()
                .starts_with(&format!("IMG_2201.MOV (asset {asset}) [photo, 2.0s]")),
            "{}",
            s.describe()
        );
    }

    const BEACH: [f32; 3] = [1.0, 0.0, 0.0];
    const BEACH_AGAIN: [f32; 3] = [0.99, 0.1, 0.0]; // cos ≈ 0.995
    const FOREST: [f32; 3] = [0.0, 1.0, 0.0];
    const CITY: [f32; 3] = [0.0, 0.0, 1.0];

    #[test]
    fn near_identical_shots_are_deferred_behind_different_ones() {
        // Two files of one scene rank 1 and 2; a different scene ranks 3.
        let hits = vec![
            hit(0.50, None, None),
            hit(0.49, None, None),
            hit(0.40, None, None),
        ];
        let sig = signals(
            &hits,
            &[
                (Some(BEACH), None),
                (Some(BEACH_AGAIN), None),
                (Some(FOREST), None),
            ],
        );
        let slots = plan(&hits, 6.0, &HashMap::new(), &sig).slots;
        let ids: Vec<_> = slots.iter().map(|s| s.asset).collect();
        assert_eq!(
            ids,
            vec![hits[0].id, hits[2].id],
            "the repeat lost its slot"
        );

        // Semantically different candidates are left in score order.
        let sig = signals(
            &hits,
            &[
                (Some(BEACH), None),
                (Some(CITY), None),
                (Some(FOREST), None),
            ],
        );
        let slots = plan(&hits, 6.0, &HashMap::new(), &sig).slots;
        assert_eq!(slots[1].asset, hits[1].id);
    }

    #[test]
    fn scarcity_uses_the_repeat_and_says_so() {
        let hits = vec![hit(0.50, None, None), hit(0.49, None, None)];
        let sig = signals(&hits, &[(Some(BEACH), None), (Some(BEACH_AGAIN), None)]);
        let mut slots = plan(&hits, 6.0, &HashMap::new(), &sig).slots;
        assert_eq!(slots.len(), 2, "a repeat beats a shorter reel");
        annotate(&mut slots, &sig);
        assert_eq!(similar_to(&slots, 1), Some(vec![1]));
        assert_eq!(similar_to(&slots, 0), Some(vec![2]));

        // Without comparable embeddings the check is reported as not run.
        let sig = signals(&hits, &[(None, None), (Some(BEACH), None)]);
        annotate(&mut slots, &sig);
        assert_eq!(similar_to(&slots, 0), None, "unchecked, not 'no repeats'");
        assert_eq!(similar_to(&slots, 1), Some(vec![]));
    }

    fn hot_grid() -> BeatGrid {
        let mut grid = grid_120bpm(30.0);
        // Spans: [0,2) [2,4) | hot [4,5) [5,6) [6,7) [7,8) | [8,10) [10,12).
        grid.high_energy = vec![(4.0, 8.0)];
        grid
    }

    #[test]
    fn hot_spans_prefer_measured_motion_within_the_strong_pool() {
        // A still photo scores best; a moving clip scores a little lower;
        // a very-high-motion clip is below the weak-tail floor.
        let mut hits = vec![
            hit(0.50, None, None),
            hit(0.45, Some(5.0), Some(60.0)),
            hit(0.44, None, None),
            hit(0.43, None, None),
            hit(0.42, None, None),
            hit(0.41, None, None),
            hit(0.40, None, None),
            hit(0.39, Some(5.0), Some(60.0)),
            hit(0.10, Some(5.0), Some(60.0)),
        ];
        let motion = [
            None,
            Some(0.08),
            None,
            None,
            None,
            None,
            None,
            Some(0.01),
            Some(0.5),
        ];
        let per: Vec<_> = motion.iter().map(|m| (None, *m)).collect();
        let sig = signals(&hits, &per);
        let slots = plan_synced(
            &hits,
            &hot_grid(),
            12.0,
            &HashMap::new(),
            &HashMap::new(),
            &sig,
        )
        .slots;
        // The drop (span 2) takes the moving clip over the better-scoring
        // still; the calm opener still gets the best remaining hit.
        assert_eq!(slots[2].asset, hits[1].id, "motion on the drop");
        assert_eq!(slots[0].asset, hits[0].id);
        assert!(
            slots.iter().all(|s| s.asset != hits[8].id),
            "high motion never buys a way past the semantic floor"
        );

        // No measured motion anywhere: exactly the score-order plan.
        hits.truncate(8);
        let sig = signals(&hits, &[(None, None); 8]);
        let with = plan_synced(
            &hits,
            &hot_grid(),
            12.0,
            &HashMap::new(),
            &HashMap::new(),
            &sig,
        )
        .slots;
        let without = plan_synced(
            &hits,
            &hot_grid(),
            12.0,
            &HashMap::new(),
            &HashMap::new(),
            &Signals::default(),
        )
        .slots;
        let ids = |s: &[Slot]| s.iter().map(|s| s.asset).collect::<Vec<_>>();
        assert_eq!(ids(&with), ids(&without));
        assert_eq!(with[2].asset, hits[0].id, "hero on the drop, as before");
    }

    #[test]
    fn calm_spans_ignore_motion() {
        let hits = vec![hit(0.50, None, None), hit(0.45, Some(5.0), Some(60.0))];
        let sig = signals(&hits, &[(None, None), (None, Some(0.9))]);
        let slots = plan_synced(
            &hits,
            &grid_120bpm(30.0),
            12.0,
            &HashMap::new(),
            &HashMap::new(),
            &sig,
        )
        .slots;
        assert_eq!(slots[0].asset, hits[0].id);
    }

    #[test]
    fn annotations_mark_video_motion_and_leave_photos_without_one() {
        let hits = vec![
            hit(0.5, None, None),
            hit(0.5, Some(5.0), Some(60.0)),
            hit(0.5, Some(9.0), Some(60.0)),
        ];
        let mut slots = plan(&hits, 30.0, &HashMap::new(), &Signals::default()).slots;
        let motion = |id| {
            if id == hits[1].id { Some(0.0) } else { None }
        };
        let per: Vec<_> = slots
            .iter()
            .map(|s| (None, None, motion(s.asset)))
            .collect();
        let sig = slot_signals(&slots, &per);
        annotate(&mut slots, &sig);
        let by = |id| slots.iter().find(|s| s.asset == id).unwrap();
        assert_eq!(by(hits[0].id).motion, None);
        assert_eq!(
            by(hits[1].id).motion,
            Some(0.0),
            "measured still, not unknown"
        );
        assert_eq!(by(hits[2].id).motion, None);
        assert!(by(hits[2].id).describe().contains("motion unmeasured"));
        assert!(!by(hits[0].id).describe().contains("motion"));
    }

    #[test]
    fn geometry_flags_only_a_rotation_the_render_skips() {
        let g = |rotation_cw, rotation_applied| Geometry {
            width: 4000,
            height: 3000,
            rotation_cw,
            rotation_applied,
        };
        assert!(g(Some(90), false).may_render_sideways());
        assert!(
            !g(Some(90), true).may_render_sideways(),
            "thumbnail is upright"
        );
        assert!(!g(Some(180), false).may_render_sideways());
        assert!(
            !g(Some(0), false).may_render_sideways(),
            "metadata cannot prove sideways"
        );
        assert!(!g(None, false).may_render_sideways());
    }

    #[test]
    fn projects_from_before_signals_still_load() {
        let old = serde_json::json!({
            "asset": AssetId::new(), "source": "/x.mp4", "kind": "video",
            "start": 1.0, "duration": 2.0, "score": 0.3,
        });
        let slot: Slot = serde_json::from_value(old).unwrap();
        assert_eq!(slot.motion, None);
        assert_eq!(slot.geometry, None);
        assert_eq!(slot.near_duplicates, None);
        let back = serde_json::to_value(&slot).unwrap();
        assert!(
            back.get("motion").is_none(),
            "unknown fields are not invented"
        );
    }

    // -- render publication (synthetic media; skipped without ffmpeg) -------

    /// A one-frame solid-colour PNG, or None when ffmpeg is not installed.
    fn synthetic_photo(dir: &Path) -> Option<PathBuf> {
        let ffmpeg = eidetic_ingest::video::ffmpeg()?;
        let path = dir.join("red.png");
        subprocess::run(
            Command::new(ffmpeg)
                .args([
                    "-y",
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "color=c=red:s=64x36",
                ])
                .args(["-frames:v", "1"])
                .arg(&path),
            &path,
            Duration::from_secs(60),
        )
        .expect("ffmpeg makes a synthetic photo");
        Some(path)
    }

    /// `jpeg` with an APP1 Exif segment carrying EXIF Orientation `o`,
    /// spliced in after its SOI marker.
    fn with_orientation(jpeg: &[u8], o: u16) -> Vec<u8> {
        let mut tiff = b"II*\0".to_vec();
        tiff.extend_from_slice(&8u32.to_le_bytes());
        tiff.extend_from_slice(&1u16.to_le_bytes());
        tiff.extend_from_slice(&0x0112u16.to_le_bytes());
        tiff.extend_from_slice(&3u16.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&u32::from(o).to_le_bytes());
        tiff.extend_from_slice(&0u32.to_le_bytes());
        let mut app1 = vec![0xFF, 0xE1];
        app1.extend_from_slice(&((2 + 6 + tiff.len()) as u16).to_be_bytes());
        app1.extend_from_slice(b"Exif\0\0");
        app1.extend_from_slice(&tiff);
        let mut out = jpeg[..2].to_vec();
        out.extend_from_slice(&app1);
        out.extend_from_slice(&jpeg[2..]);
        out
    }

    // -- photos at full resolution -------------------------------------------

    /// ffmpeg's lavfi source `src`, one frame, written to `path` (a JPEG at
    /// its best quality).
    fn lavfi_still(ffmpeg: &Path, src: &str, path: &Path) {
        subprocess::run(
            Command::new(ffmpeg)
                .args(["-y", "-v", "error", "-f", "lavfi", "-i", src])
                .args(["-frames:v", "1", "-q:v", "1"])
                .arg(path),
            path,
            Duration::from_secs(120),
        )
        .unwrap_or_else(|e| panic!("ffmpeg makes {}: {e:#}", path.display()));
    }

    /// A `w`x`h` picture of `cell`-pixel value noise, its top half tinted
    /// red and its bottom half blue.
    fn tinted_noise(w: u32, h: u32, cell: u32) -> String {
        format!(
            "nullsrc=s={}x{},format=gbrp,\
             geq=r='if(lt(Y,H/2),150,30)+random(1)*75':g='random(2)*255':\
             b='if(lt(Y,H/2),30,150)+random(3)*75',scale={w}:{h}:flags=neighbor",
            w / cell,
            h / cell
        )
    }

    /// Store the JPEG at `jpeg` in `lib` as an original is stored
    /// (`aa/bb/<hash>.jpg`), with EXIF Orientation `orientation`, and make
    /// its thumbnails as import does. Returns the original's path.
    fn store_photo(lib: &Path, jpeg: &Path, byte: u8, orientation: u16) -> PathBuf {
        let hash = eidetic_core::Sha256::from_hex(&format!("{byte:02x}").repeat(32)).unwrap();
        let hex = hash.to_string();
        let original = lib
            .join(&hex[..2])
            .join(&hex[2..4])
            .join(format!("{hex}.jpg"));
        std::fs::create_dir_all(original.parent().unwrap()).unwrap();
        let bytes = std::fs::read(jpeg).unwrap();
        std::fs::write(&original, with_orientation(&bytes, orientation)).unwrap();
        eidetic_ingest::thumbnail::generate_thumbnails(&original, &hash, lib).unwrap();
        original
    }

    /// Frame `at` seconds into `video`, as RGB at `size`.
    fn grab(ffmpeg: &Path, video: &Path, at: f64, (w, h): (u32, u32)) -> image::RgbImage {
        let out = Command::new(ffmpeg)
            .args(["-v", "error", "-ss", &format!("{at:.3}"), "-i"])
            .arg(video)
            .args(["-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "rgb24", "-"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        image::RgbImage::from_raw(w, h, out.stdout).expect("one frame of the asked size")
    }

    /// Laplacian variance of the luma of `frame`'s rows `rows`.
    fn detail(frame: &image::RgbImage, rows: std::ops::Range<u32>) -> f64 {
        let band =
            image::imageops::crop_imm(frame, 0, rows.start, frame.width(), rows.len() as u32)
                .to_image();
        eidetic_ingest::sharpness::laplacian_variance(&image::imageops::grayscale(&band))
    }

    /// Mean red and blue of `frame`'s columns `cols`.
    fn red_blue(frame: &image::RgbImage, cols: std::ops::Range<u32>) -> (f64, f64) {
        let (mut r, mut b, mut n) = (0.0, 0.0, 0.0);
        for y in 0..frame.height() {
            for x in cols.clone() {
                let p = frame.get_pixel(x, y);
                r += f64::from(p[0]);
                b += f64::from(p[2]);
                n += 1.0;
            }
        }
        (r / n, b / n)
    }

    /// Every file and directory under `dir` with its length and mtime.
    fn snapshot(dir: &Path) -> Vec<(PathBuf, u64, std::time::SystemTime)> {
        let mut all = Vec::new();
        let mut todo = vec![dir.to_path_buf()];
        while let Some(d) = todo.pop() {
            for e in std::fs::read_dir(&d).unwrap() {
                let e = e.unwrap();
                let m = e.metadata().unwrap();
                if m.is_dir() {
                    todo.push(e.path());
                }
                all.push((e.path(), m.len(), m.modified().unwrap()));
            }
        }
        all.sort();
        all
    }

    /// A Ken Burns photo and a scenic one, `secs` each, cut from `source`.
    fn photo_pair(source: &Path, secs: f64) -> Vec<Slot> {
        let photo = Slot {
            duration: secs,
            ..photo_slot(source.to_path_buf())
        };
        let scenic = Slot {
            kind: SlotKind::PhotoScenic,
            ..photo.clone()
        };
        vec![photo, scenic]
    }

    /// A 4000x3000 photo stored sideways (EXIF Orientation 6) renders into
    /// a 1080x1920 reel from its original: both its push-in and its scenic
    /// fit carry far more detail than the same cut rendered from its 1024 px
    /// medium thumbnail, and it stands upright. The library is not touched.
    ///
    /// The thumbnail render scales a 576 px wide crop up 1.875x for the
    /// push-in (and the scenic fit 1.4x), which leaves nothing above about
    /// half of the output's Nyquist frequency; the 4 px noise of the
    /// original lives mostly up there, and the Laplacian measures exactly
    /// that band. Twice the thumbnail's variance leaves room for x264's
    /// smoothing of fine noise; the ratios measured are printed.
    #[test]
    fn photos_render_from_their_original_at_full_detail_and_upright() {
        let Some(ffmpeg) = eidetic_ingest::video::ffmpeg() else {
            eprintln!("skipping: ffmpeg not installed");
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("library");
        let fixture = tmp.path().join("noise.jpg");
        lavfi_still(ffmpeg, &tinted_noise(4000, 3000, 4), &fixture);
        let original = store_photo(&lib, &fixture, 0x5a, 6);
        let thumbnail = medium_thumbnail(&original, &lib).expect("import made one");
        let before = snapshot(&lib);
        let cache = tempfile::tempdir().unwrap();
        let size = (1080, 1920);
        let render_from = |source: &Path, name: &str, noted: usize| {
            let out = tmp.path().join(name);
            let notes = render(
                &photo_pair(source, 1.0),
                &[],
                &out,
                size.0,
                size.1,
                Fit::Blur,
                Look::Natural,
                None,
                &Publish::default(),
                originals(&lib),
                cache.path(),
                cache.path(),
                Engine::Ffmpeg,
            )
            .unwrap();
            assert_eq!(notes.len(), noted, "{notes:?}");
            out
        };
        let full = render_from(&original, "full.mp4", 0);
        // Both slots name the thumbnail, and each says so.
        let thumbed = render_from(&thumbnail, "thumbnail.mp4", 2);
        assert_eq!(snapshot(&lib), before, "the render wrote in the library");

        // Frame 0 of each slot. The scenic fit of the upright 3:4 picture
        // is 1080x1440 from row 240; its band is measured inside that.
        let (push, band) = (0..size.1, 300..1620);
        for (at, rows, what) in [(0.0, push, "push-in"), (1.02, band, "scenic")] {
            let sharp = detail(&grab(ffmpeg, &full, at, size), rows.clone());
            let soft = detail(&grab(ffmpeg, &thumbed, at, size), rows);
            eprintln!(
                "{what}: original {sharp:.1}, thumbnail {soft:.1}, ratio {:.2}",
                sharp / soft
            );
            assert!(sharp >= 2.0 * soft, "{what}: {sharp:.1} vs {soft:.1}");
        }
        // Upright: EXIF 6 turns the stored top (red) to the right. On its
        // side the frame would split top and bottom instead.
        for at in [0.0, 1.02] {
            let frame = grab(ffmpeg, &full, at, size);
            let (lr, lb) = red_blue(&frame, 0..360);
            let (rr, rb) = red_blue(&frame, 720..1080);
            assert!(
                rr > rb + 40.0 && lb > lr + 40.0,
                "{at} s: left {lr:.0}/{lb:.0}, right {rr:.0}/{rb:.0}"
            );
        }
    }

    /// The decoded picture is a downscaled, upright JPEG with no EXIF (so
    /// ffmpeg, which turns JPEG stills by their EXIF, cannot turn it again),
    /// in the work dir, sized for its framing: a push-in's cover crop alone,
    /// 1.15x the frame, a scenic fit the frame. Each decode is printed.
    #[test]
    fn a_photo_is_decoded_once_at_the_size_its_framing_needs() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("library");
        std::fs::create_dir_all(&lib).unwrap();
        let src = tmp.path().join("big.jpg");
        image::RgbImage::from_fn(2400, 1800, |x, y| {
            image::Rgb([(x % 256) as u8, (y % 256) as u8, 0])
        })
        .save(&src)
        .unwrap();
        let tagged = tmp.path().join("tagged.jpg");
        std::fs::write(&tagged, with_orientation(&std::fs::read(&src).unwrap(), 6)).unwrap();
        let work = tempfile::tempdir().unwrap();
        let slots = photo_pair(&tagged, 1.0);
        let frame = (1080, 1920);
        let started = std::time::Instant::now();
        let (push, note) = slot_input(&slots[0], 0, frame, originals(&lib), work.path()).unwrap();
        eprintln!("decode, resize and encode: {:?}", started.elapsed());
        assert_eq!(note, None);
        assert_eq!(push.path, work.path().join("photo_000.jpg"));
        // Upright 1800x2400, cut to its 9:16 window (1350x2400), then
        // 1.15 x 1920/2400 = 0.92.
        assert_eq!(push.picture, Some((1242, 2208)));
        assert_eq!(image::image_dimensions(&push.path).unwrap(), (1242, 2208));
        assert_eq!(eidetic_core::exif::read_orientation(&push.path), None);
        assert_eq!(zoom_room(push.picture, 0, frame), (1242, 2208));
        let (scenic, _) = slot_input(&slots[1], 1, frame, originals(&lib), work.path()).unwrap();
        // Fitted inside: 1080/1800 = 0.6.
        assert_eq!(scenic.picture, Some((1080, 1440)));
        assert_eq!(scenic.path, work.path().join("photo_001.jpg"));
        assert!(snapshot(&lib).is_empty());
        if let Some(ffprobe) = eidetic_ingest::video::ffprobe() {
            let out = Command::new(ffprobe)
                .args([
                    "-v",
                    "error",
                    "-show_entries",
                    "stream=pix_fmt,width,height",
                ])
                .args(["-of", "csv=p=0"])
                .arg(&push.path)
                .output()
                .unwrap();
            eprintln!("picture: {}", String::from_utf8_lossy(&out.stdout).trim());
        }
    }

    #[test]
    fn pictures_are_only_ever_downscaled_to_what_the_framing_needs() {
        let portrait = (1080, 1920);
        // A small original is left as it is, and frames as it always did.
        for kind in [SlotKind::Photo, SlotKind::PhotoScenic] {
            assert_eq!(picture_target(kind, 0, (400, 300), portrait), (400, 300));
        }
        assert_eq!(zoom_room(Some((400, 300)), 0, portrait), portrait);
        assert_eq!(zoom_room(None, 0, portrait), portrait);
        // 4000x3000 landscape into a portrait frame: its crop is 9:16 of the
        // height, so the height sets the scale.
        assert_eq!(
            picture_target(SlotKind::Photo, 0, (4000, 3000), portrait),
            (2944, 2208)
        );
        assert_eq!(zoom_room(Some((2944, 2208)), 0, portrait), (1242, 2208));
        assert_eq!(
            picture_target(SlotKind::PhotoScenic, 0, (4000, 3000), portrait),
            (1080, 810)
        );
        // A quarter turn sizes the picture as it will stand.
        assert_eq!(
            picture_target(SlotKind::Photo, 90, (4000, 3000), portrait),
            (2208, 1656)
        );
        assert_eq!(zoom_room(Some((2208, 1656)), 90, portrait), (1242, 2208));
        // Room only for part of the push-in: what the crop holds.
        assert_eq!(zoom_room(Some((1200, 2000)), 0, portrait), (1124, 2000));
    }

    /// The zoom room changes only the size the crop is scaled to: the
    /// curve, its timing and its windows are today's filter, and with no
    /// room it is today's filter exactly.
    #[test]
    fn the_push_in_keeps_its_motion_with_or_without_room() {
        let today = "crop='min(iw,ih*360/640)':'min(ih,iw*640/360)':'(iw-ow)/2':'(ih-oh)/2',\
                     scale=360:640,zoompan=z='min(zoom+0.003333,1.15)':\
                     x='iw/2-(iw/zoom/2)':y='ih/2-(ih/zoom/2)':d=90:s=360x640:fps=30";
        assert_eq!(ken_burns_filter(360, 640, 3.0, 1.5, (360, 640)), today);
        assert_eq!(
            ken_burns_filter(360, 640, 3.0, 1.5, (414, 736)),
            today.replace("scale=360:640", "scale=414:736")
        );
    }

    /// The frames of slot `slots[0]`'s ProRes segment at `size`, read from
    /// `input`, as luma.
    fn segment_luma(
        ffmpeg: &Path,
        slots: &[Slot],
        input: &Input,
        size: (u32, u32),
        dir: &Path,
    ) -> Vec<image::GrayImage> {
        let (seg, _) = prepare_segment(
            ffmpeg,
            slots,
            0,
            input,
            None,
            size,
            Fit::Cover,
            Look::Natural,
            0.0,
            None,
            false,
            SegmentCodec::ProRes,
            dir,
        )
        .unwrap();
        let out = Command::new(ffmpeg)
            .args(["-v", "error", "-i"])
            .arg(&seg)
            .args([
                "-vf",
                "scale=in_range=tv:out_range=pc,format=gray",
                "-f",
                "rawvideo",
                "-",
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
            .chunks_exact((size.0 * size.1) as usize)
            .map(|f| image::GrayImage::from_raw(size.0, size.1, f.to_vec()).unwrap())
            .collect()
    }

    /// With the room, the push-in's last frame keeps the detail of its
    /// first; without it (today's filter on the same picture) the last
    /// frame is the crop's centre upsampled 1.15x, which takes about
    /// 1 - 1/1.15^2 of the Laplacian's variance off noise. 0.85 sits
    /// between the two. And on a smooth picture, where a one-pixel shift
    /// moves luma by about 6 levels, the first, middle and last frames of
    /// both filters agree to under 2 levels: the framing is today's.
    #[test]
    fn the_push_in_never_upsamples_and_frames_as_before() {
        let Some(ffmpeg) = eidetic_ingest::video::ffmpeg() else {
            eprintln!("skipping: ffmpeg not installed");
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let size = (540, 960);
        let decode = |name: &str, src: &str| {
            let file = tmp.path().join(name);
            lavfi_still(ffmpeg, src, &file);
            let slots = vec![Slot {
                duration: 2.0,
                ..photo_slot(file)
            }];
            let (input, _) =
                slot_input(&slots[0], 0, size, originals(tmp.path()), tmp.path()).unwrap();
            assert!(input.picture.is_some(), "{input:?}");
            let today = Input {
                picture: None,
                ..input.clone()
            };
            (slots, input, today)
        };
        let (slots, input, today) = decode("noise.jpg", &tinted_noise(1600, 1200, 2));
        let sharpness = |input: &Input| {
            let frames = segment_luma(ffmpeg, &slots, input, size, tmp.path());
            let l = |f: &image::GrayImage| eidetic_ingest::sharpness::laplacian_variance(f);
            l(frames.last().unwrap()) / l(&frames[0])
        };
        let (kept, upsampled) = (sharpness(&input), sharpness(&today));
        eprintln!("last/first frame detail: with room {kept:.3}, today {upsampled:.3}");
        assert!(kept >= 0.85, "{kept:.3}");
        assert!(upsampled < kept, "{upsampled:.3} vs {kept:.3}");

        // Period 64 px, amplitude 100: about 10 levels a pixel at most.
        let smooth = "nullsrc=s=1600x1200,format=gray,\
                      geq=lum='128+50*sin(2*PI*X/64)+50*sin(2*PI*Y/64)'";
        let (slots, input, today) = decode("smooth.jpg", smooth);
        let new = segment_luma(ffmpeg, &slots, &input, size, tmp.path());
        let old = segment_luma(ffmpeg, &slots, &today, size, tmp.path());
        assert_eq!(new.len(), old.len());
        for n in [0, new.len() / 2, new.len() - 1] {
            let d = new[n]
                .as_raw()
                .iter()
                .zip(old[n].as_raw())
                .map(|(&a, &b)| f64::from(a.abs_diff(b)))
                .sum::<f64>()
                / new[n].as_raw().len() as f64;
            eprintln!("frame {n}: mean |new - today| {d:.2} levels");
            assert!(d < 2.0, "frame {n}: {d:.2}");
        }
    }

    /// An original that is missing, or does not decode, renders from its
    /// medium thumbnail with one note naming the slot; with no thumbnail
    /// either, ffmpeg is handed the source and fails on the segment as
    /// before.
    #[test]
    fn a_broken_original_falls_back_to_its_thumbnail_with_a_note() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("library");
        let good = tmp.path().join("good.jpg");
        image::RgbImage::from_pixel(64, 36, image::Rgb([200, 30, 30]))
            .save(&good)
            .unwrap();
        let original = store_photo(&lib, &good, 0x77, 1);
        let thumbnail = medium_thumbnail(&original, &lib).unwrap();
        let work = tempfile::tempdir().unwrap();
        let slot = photo_slot(original.clone());

        std::fs::write(&original, b"not a jpeg").unwrap();
        let (input, note) = slot_input(&slot, 0, (64, 36), originals(&lib), work.path()).unwrap();
        assert_eq!(
            input,
            Input {
                path: thumbnail.clone(),
                picture: None
            }
        );
        let note = note.expect("a note");
        assert!(note.starts_with("slot 1: its original"), "{note}");
        assert!(note.contains(&thumbnail.display().to_string()), "{note}");

        std::fs::remove_file(&original).unwrap();
        let (input, note) = slot_input(&slot, 0, (64, 36), originals(&lib), work.path()).unwrap();
        assert_eq!(input.path, thumbnail);
        assert!(note.unwrap().starts_with("slot 1: its original"));

        // A directory where the original was is not decoded either.
        std::fs::create_dir(&original).unwrap();
        let (input, note) = slot_input(&slot, 0, (64, 36), originals(&lib), work.path()).unwrap();
        assert_eq!(input.path, thumbnail);
        assert!(note.unwrap().contains("not a regular file"));
        std::fs::remove_dir(&original).unwrap();

        // A preview reads the thumbnail without trying the original.
        let preview = Photos {
            library_dir: &lib,
            originals: false,
            hashes: &HashMap::new(),
        };
        assert_eq!(
            slot_input(&slot, 0, (64, 36), preview, work.path()).unwrap(),
            (
                Input {
                    path: thumbnail.clone(),
                    picture: None
                },
                None
            )
        );
        // A photo referenced in place is not named by its hash: a preview
        // finds its thumbnail by its asset's hash.
        let in_place = photo_slot(tmp.path().join("photos/IMG_0001.jpg"));
        let hashes = HashMap::from([(
            in_place.asset,
            eidetic_core::Sha256::from_hex(&"77".repeat(32)).unwrap(),
        )]);
        let by_hash = Photos {
            library_dir: &lib,
            originals: false,
            hashes: &hashes,
        };
        assert_eq!(
            slot_input(&in_place, 0, (64, 36), by_hash, work.path())
                .unwrap()
                .0
                .path,
            thumbnail
        );
        // A project naming the thumbnail reads it as it is, and a full
        // render says how to move it to its original.
        let legacy = photo_slot(thumbnail.clone());
        let (input, note) = slot_input(&legacy, 0, (64, 36), originals(&lib), work.path()).unwrap();
        assert_eq!(
            input,
            Input {
                path: thumbnail.clone(),
                picture: None
            }
        );
        let note = note.expect("a note");
        assert!(
            note.starts_with("slot 1: the project names its medium thumbnail"),
            "{note}"
        );
        assert!(note.contains("with no ops"), "{note}");
        assert_eq!(
            slot_input(&legacy, 0, (64, 36), preview, work.path()).unwrap(),
            (
                Input {
                    path: thumbnail.clone(),
                    picture: None
                },
                None
            )
        );

        // Undecodable, with no thumbnail: the source as it is, noted.
        let bare = tmp.path().join("bare.jpg");
        std::fs::write(&bare, b"not a jpeg").unwrap();
        let orphan = photo_slot(bare);
        let (input, note) = slot_input(&orphan, 0, (64, 36), originals(&lib), work.path()).unwrap();
        assert_eq!(input, Input::source(&orphan));
        let note = note.expect("a note");
        assert!(note.starts_with("slot 1: its original"), "{note}");
        assert!(note.contains("has no medium thumbnail"), "{note}");

        let Some(_) = eidetic_ingest::video::ffmpeg() else {
            eprintln!("skipping the render: ffmpeg not installed");
            return;
        };
        let out = tmp.path().join("reel.mp4");
        let cache = tempfile::tempdir().unwrap();
        let notes = render(
            &[slot],
            &[],
            &out,
            64,
            36,
            Fit::Blur,
            Look::Natural,
            None,
            &Publish::default(),
            originals(&lib),
            cache.path(),
            cache.path(),
            Engine::Ffmpeg,
        )
        .unwrap();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].starts_with("slot 1: its original"), "{notes:?}");
        assert!(out.is_file());
    }

    /// A DNG renders from its full embedded preview, upright, not from the
    /// 1024 px thumbnail.
    #[test]
    fn a_dng_original_renders_from_its_full_preview() {
        let tmp = tempfile::tempdir().unwrap();
        let jpeg = tmp.path().join("preview.jpg");
        image::RgbImage::from_fn(1600, 1200, |x, y| {
            image::Rgb([(x % 256) as u8, (y % 256) as u8, 9])
        })
        .save(&jpeg)
        .unwrap();
        let jpeg = std::fs::read(&jpeg).unwrap();
        // One IFD: the preview as JPEG (Compression 7), Orientation 6.
        let mut dng = b"II*\0".to_vec();
        dng.extend_from_slice(&8u32.to_le_bytes());
        let entries: [(u16, u16, u32); 6] = [
            (256, 4, 1600),
            (257, 4, 1200),
            (259, 3, 7),
            (274, 3, 6),
            (513, 4, 8 + 2 + 6 * 12 + 4),
            (514, 4, jpeg.len() as u32),
        ];
        dng.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        for (tag, typ, value) in entries {
            dng.extend_from_slice(&tag.to_le_bytes());
            dng.extend_from_slice(&typ.to_le_bytes());
            dng.extend_from_slice(&1u32.to_le_bytes());
            dng.extend_from_slice(&value.to_le_bytes());
        }
        dng.extend_from_slice(&0u32.to_le_bytes());
        dng.extend_from_slice(&jpeg);
        let src = tmp.path().join("raw.dng");
        std::fs::write(&src, dng).unwrap();

        let slot = photo_slot(src);
        let g = probe_geometry(&slot).unwrap();
        assert_eq!(
            (g.width, g.height, g.rotation_cw, g.rotation_applied),
            (1200, 1600, Some(90), true)
        );
        // Upright 1200x1600, cut to its 9:16 window: already under the
        // 1.15x the push-in could use, so not scaled.
        let (input, note) =
            slot_input(&slot, 0, (1080, 1920), originals(tmp.path()), tmp.path()).unwrap();
        assert_eq!(note, None);
        assert_eq!(input.picture, Some((900, 1600)));
        assert_eq!(image::image_dimensions(&input.path).unwrap(), (900, 1600));
    }

    fn photo_slot(source: PathBuf) -> Slot {
        Slot {
            asset: AssetId::new(),
            source,
            kind: SlotKind::Photo,
            start: 0.0,
            duration: 0.5,
            focus_x: None,
            rotate: 0,
            sideways: None,
            score: 0.0,
            pinned: false,
            transition_in: Transition::Cut,
            motion: None,
            geometry: None,
            near_duplicates: None,
            filename: None,
            origin: None,
            exposure: None,
            screen: None,
        }
    }

    /// Photos decoded from their originals, thumbnails looked up in `lib`.
    fn originals(lib: &Path) -> Photos<'_> {
        static NO_HASHES: std::sync::LazyLock<HashMap<AssetId, eidetic_core::Sha256>> =
            std::sync::LazyLock::new(HashMap::new);
        Photos {
            library_dir: lib,
            originals: true,
            hashes: &NO_HASHES,
        }
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn render_replaces_the_output_only_when_ffmpeg_succeeds() {
        let media = tempfile::tempdir().unwrap();
        let Some(photo) = synthetic_photo(media.path()) else {
            eprintln!("skipping: ffmpeg not installed");
            return;
        };
        let out_dir = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let output = out_dir.path().join("reel.mp4");
        std::fs::write(&output, b"previous reel").unwrap();

        // Failure mid-pipeline (the second segment's source is gone): the
        // previous file survives byte for byte and nothing is left beside it.
        let untagged = Publish::default();
        let slots = vec![
            photo_slot(photo.clone()),
            photo_slot(media.path().join("missing.png")),
        ];
        let err = render(
            &slots,
            &[],
            &output,
            64,
            36,
            Fit::Blur,
            Look::Natural,
            None,
            &untagged,
            originals(cache.path()),
            cache.path(),
            cache.path(),
            Engine::Ffmpeg,
        )
        .unwrap_err();
        assert!(err.to_string().contains("segment 2"), "{err:#}");
        assert_eq!(std::fs::read(&output).unwrap(), b"previous reel");
        assert_eq!(names(out_dir.path()), vec!["reel.mp4"]);

        // Failure in the final ffmpeg run AFTER it has opened its output:
        // AAC cannot encode 16 channels, which ffmpeg only discovers once
        // the output file exists. Writing straight to `output` with -y
        // truncated the previous reel here.
        let track = media.path().join("sixteen.wav");
        subprocess::run(
            Command::new(eidetic_ingest::video::ffmpeg().unwrap())
                .args(["-y", "-v", "error", "-f", "lavfi"])
                .args([
                    "-i",
                    "anullsrc=channel_layout=hexadecagonal:sample_rate=48000",
                ])
                .args(["-t", "1"])
                .arg(&track),
            &track,
            Duration::from_secs(60),
        )
        .expect("ffmpeg makes a synthetic 16-channel track");
        let slots = vec![photo_slot(photo.clone()), photo_slot(photo.clone())];
        let err = render(
            &slots,
            &[],
            &output,
            64,
            36,
            Fit::Blur,
            Look::Natural,
            Some(Music {
                track: &track,
                start: 0.0,
                beats: None,
            }),
            &untagged,
            originals(cache.path()),
            cache.path(),
            cache.path(),
            Engine::Ffmpeg,
        )
        .unwrap_err();
        assert!(err.to_string().contains("audio mux"), "{err:#}");
        assert_eq!(std::fs::read(&output).unwrap(), b"previous reel");
        assert_eq!(names(out_dir.path()), vec!["reel.mp4"]);

        // The same failure on a track loud enough to normalise: the error
        // carries ffmpeg's error lines, not the info it logged after them.
        let tone = media.path().join("sixteen-tone.wav");
        subprocess::run(
            Command::new(eidetic_ingest::video::ffmpeg().unwrap())
                .args(["-y", "-v", "error", "-f", "lavfi"])
                .args([
                    "-i",
                    "aevalsrc=0.1*sin(2*PI*440*t):c=hexadecagonal:s=48000:d=4",
                ])
                .arg(&tone),
            &tone,
            Duration::from_secs(60),
        )
        .expect("ffmpeg makes a synthetic 16-channel tone");
        let err = render(
            &slots,
            &[],
            &output,
            64,
            36,
            Fit::Blur,
            Look::Natural,
            Some(Music {
                track: &tone,
                start: 0.0,
                beats: None,
            }),
            &untagged,
            originals(cache.path()),
            cache.path(),
            cache.path(),
            Engine::Ffmpeg,
        )
        .unwrap_err();
        let chain = format!("{err:#}");
        assert!(chain.contains("audio mux"), "{chain}");
        assert!(chain.contains("[error]"), "{chain}");
        assert!(
            !chain.contains("[info]") && !chain.contains("input_i"),
            "{chain}"
        );
        assert_eq!(std::fs::read(&output).unwrap(), b"previous reel");
        assert_eq!(names(out_dir.path()), vec!["reel.mp4"]);

        // A refusing publish check, after every ffmpeg step succeeded: the
        // finished render is dropped with its staging dir.
        let refuse = || -> Result<()> { bail!("not yours") };
        let vetoed = Publish {
            tag: None,
            check: Some(&refuse),
        };
        let err = render(
            &slots,
            &[],
            &output,
            64,
            36,
            Fit::Blur,
            Look::Natural,
            None,
            &vetoed,
            originals(cache.path()),
            cache.path(),
            cache.path(),
            Engine::Ffmpeg,
        )
        .unwrap_err();
        assert!(err.to_string().contains("not yours"), "{err:#}");
        assert_eq!(std::fs::read(&output).unwrap(), b"previous reel");
        assert_eq!(names(out_dir.path()), vec!["reel.mp4"]);

        // Success publishes a real video over it, again without litter.
        render(
            &slots,
            &[],
            &output,
            64,
            36,
            Fit::Blur,
            Look::Natural,
            None,
            &untagged,
            originals(cache.path()),
            cache.path(),
            cache.path(),
            Engine::Ffmpeg,
        )
        .unwrap();
        let probe = eidetic_ingest::video::probe(&output)
            .unwrap()
            .expect("ffprobe ships with ffmpeg");
        assert!(probe.duration_secs.unwrap_or(0.0) > 0.5, "{probe:?}");
        assert_eq!(names(out_dir.path()), vec!["reel.mp4"]);
    }

    /// The comment tag ffprobe reads back from `video`.
    fn comment(video: &Path) -> String {
        let out = Command::new(eidetic_ingest::video::ffprobe().expect("ships with ffmpeg"))
            .args(["-v", "error", "-show_entries", "format_tags=comment"])
            .args(["-of", "default=noprint_wrappers=1:nokey=1"])
            .arg(video)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn every_final_encode_carries_the_tag() {
        let media = tempfile::tempdir().unwrap();
        let Some(photo) = synthetic_photo(media.path()) else {
            eprintln!("skipping: ffmpeg not installed");
            return;
        };
        let track = media.path().join("tone.wav");
        let ok = Command::new(eidetic_ingest::video::ffmpeg().unwrap())
            .args(["-y", "-v", "error", "-f", "lavfi"])
            .args(["-i", "sine=frequency=440:duration=2"])
            .arg(&track)
            .status()
            .unwrap()
            .success();
        assert!(ok, "ffmpeg could not make a synthetic track");
        let tagged = Publish {
            tag: Some("eidetic-project:test"),
            check: None,
        };
        let cut = vec![photo_slot(photo.clone()), photo_slot(photo.clone())];
        let mut fade = cut.clone();
        fade[1].transition_in = Transition::Crossfade { secs: 0.2 };
        let out = media.path().join("reel.mp4");
        let cache = tempfile::tempdir().unwrap();
        // Concat copy, the transition chain, and the audio mux over each.
        for (slots, audio) in [
            (&cut, None),
            (&fade, None),
            (&cut, Some(&track)),
            (&fade, Some(&track)),
        ] {
            std::fs::remove_file(&out).ok();
            render(
                slots,
                &[],
                &out,
                64,
                36,
                Fit::Blur,
                Look::Natural,
                audio.map(|track| Music {
                    track: track.as_path(),
                    start: 0.0,
                    beats: None,
                }),
                &tagged,
                originals(cache.path()),
                cache.path(),
                cache.path(),
                Engine::Ffmpeg,
            )
            .unwrap();
            assert_eq!(comment(&out), "eidetic-project:test", "audio {audio:?}");
        }
    }

    // -- loudness -------------------------------------------------------------

    /// What a loudnorm run logs at info level, `report` last; a tag in the
    /// input's dump holds braces.
    fn loudnorm_log(report: &str) -> Vec<u8> {
        format!(
            "Input #0, wav, from 'track.wav':\n  Metadata:\n    title           : {{live}} \
             {{2019}}\n  Duration: 00:00:12.00, bitrate: 1411 kb/s\n  Stream #0:0: Audio: \
             pcm_s16le, 44100 Hz, stereo, s16, 1411 kb/s\nStream mapping:\n  Stream #0:0 -> \
             #0:0 (pcm_s16le (native) -> pcm_s16le (native))\n[Parsed_loudnorm_1 @ \
             0x5581c0] \n{report}\n[out#0/null @ 0x5581c4] video:0KiB audio:8100KiB\n"
        )
        .into_bytes()
    }

    fn report(i: &str, tp: &str, lra: &str, thresh: &str, mode: &str) -> String {
        format!(
            "{{\n\t\"input_i\" : \"{i}\",\n\t\"input_tp\" : \"{tp}\",\n\t\"input_lra\" : \
             \"{lra}\",\n\t\"input_thresh\" : \"{thresh}\",\n\t\"output_i\" : \"-14.02\",\n\t\
             \"output_tp\" : \"-4.57\",\n\t\"output_lra\" : \"1.10\",\n\t\"output_thresh\" : \
             \"-24.15\",\n\t\"normalization_type\" : \"{mode}\",\n\t\"target_offset\" : \
             \"0.02\"\n}}"
        )
    }

    #[test]
    fn parse_loudnorm_reads_the_report_after_the_input_dump() {
        let log = loudnorm_log(&report("-9.53", "0.61", "1.20", "-19.67", "linear"));
        let m = parse_loudnorm(&log).expect("a report");
        assert_eq!(
            m,
            Loudnorm {
                i: -9.53,
                tp: 0.61,
                lra: 1.2,
                thresh: -19.67,
                mode: "linear".into(),
            }
        );
        // The second pass is handed back the text loudnorm printed.
        assert_eq!(
            loudnorm(Some(&m)),
            "loudnorm=I=-14:TP=-1.5:LRA=20:print_format=json:measured_I=-9.53:\
             measured_TP=0.61:measured_LRA=1.20:measured_thresh=-19.67:linear=true"
        );
        assert_eq!(
            loudnorm(None),
            "loudnorm=I=-14:TP=-1.5:LRA=20:print_format=json"
        );
    }

    #[test]
    fn parse_loudnorm_reads_silence_and_refuses_garbage() {
        let silent = parse_loudnorm(&loudnorm_log(&report(
            "-inf", "-inf", "0.00", "-inf", "dynamic",
        )))
        .expect("silence is a report");
        assert_eq!(silent.i, f64::NEG_INFINITY);
        assert!(silent.i <= QUIET_LUFS);
        for bad in [
            report("nan", "-1.00", "1.00", "-20.00", "linear"),
            report("loud", "-1.00", "1.00", "-20.00", "linear"),
            "{\"input_i\" : \"-9.00\"}".to_string(),
            "{ not json }".to_string(),
            String::new(),
        ] {
            assert_eq!(parse_loudnorm(&loudnorm_log(&bad)), None, "{bad}");
        }
        assert_eq!(parse_loudnorm(b"no braces at all"), None);
    }

    #[test]
    fn errors_only_keeps_what_minus_v_error_would_print() {
        let log = b"[info] Input #0, wav, from 'a [error] b.wav':\n\
            [info]   Duration: 00:00:12.00\n\
            [aac @ 0x55] [warning] too many bits\n\
            [aac @ 0x55] [error] Unsupported channel layout\n\
            [out#0/mp4 @ 0x56] [info] video:1KiB\n\
            [error] Conversion failed!\n\
            \t\"input_i\" : \"-9.53\",\n\
            [in#1/wav @ 0x57] [fatal] gave up\n";
        assert_eq!(
            errors_only(log),
            "[aac @ 0x55] [error] Unsupported channel layout\n\
             [error] Conversion failed!\n\
             [in#1/wav @ 0x57] [fatal] gave up\n"
        );
        assert_eq!(errors_only(b"[info] all good\n"), "");
    }

    // -- segment preparation ------------------------------------------------

    /// Three slots: a video crossfading into a photo, then a last photo.
    fn three_slot_cut(clip: &Path, photo: &Path) -> Vec<Slot> {
        vec![
            Slot {
                source: clip.to_path_buf(),
                duration: 1.5,
                focus_x: Some(0.4),
                ..video_at(AssetId::new(), 1.0)
            },
            Slot {
                transition_in: Transition::Crossfade { secs: 0.5 },
                ..photo_slot(photo.to_path_buf())
            },
            photo_slot(photo.to_path_buf()),
        ]
    }

    fn argv(cmd: &Command) -> Vec<std::ffi::OsString> {
        cmd.get_args().map(|a| a.to_os_string()).collect()
    }

    /// The `-vf` chain of a segment command.
    fn vf(cmd: &Command) -> String {
        let args = argv(cmd);
        let at = args.iter().position(|a| a == "-vf").expect("has -vf");
        args[at + 1].to_string_lossy().into_owned()
    }

    #[test]
    fn h264_segment_command_is_unchanged() {
        // Pins the H.264 segment command line for this cut list: a
        // reordered filter or a changed flag shows up here.
        let (clip, photo, dir) = (
            Path::new("/media/clip.mp4"),
            Path::new("/media/red.png"),
            Path::new("/work"),
        );
        let slots = three_slot_cut(clip, photo);
        let probe = eidetic_ingest::video::VideoProbe {
            duration_secs: Some(10.0),
            hdr: false,
            ..Default::default()
        };
        let expected = |head: &[&str], source: &Path, tail: &[&str], out: &Path| {
            let mut v: Vec<std::ffi::OsString> = head.iter().map(Into::into).collect();
            v.push(source.into());
            v.extend(tail.iter().map(Into::into));
            v.push(out.into());
            v
        };
        let encode = [
            "-an", "-c:v", "libx264", "-preset", "veryfast", "-pix_fmt", "yuv420p",
        ];
        let cases = [
            (
                Some(&probe),
                expected(
                    &["-y", "-v", "error", "-ss", "1.000", "-i"],
                    clip,
                    &[
                        &["-t", "2.000", "-vf",
                          "crop='min(iw,ih*360/640)':'min(ih,iw*640/360)':'clip(iw*0.4000-ow/2,0,iw-ow)':'(ih-oh)/2',scale=360:640,fps=30,eq=contrast=1.08:saturation=0.82,curves=all='0/0.06 1/0.94',scale=out_range=tv,format=yuv420p,setsar=1"][..],
                        &encode[..],
                    ]
                    .concat(),
                    &dir.join("seg_000.mp4"),
                ),
                0.5,
            ),
            (
                None,
                expected(
                    &["-y", "-v", "error", "-loop", "1", "-i"],
                    photo,
                    &[
                        &["-t", "0.500", "-vf",
                          "crop='min(iw,ih*360/640)':'min(ih,iw*640/360)':'(iw-ow)/2':'(ih-oh)/2',scale=360:640,zoompan=z='min(zoom+0.010000,1.15)':x='iw/2-(iw/zoom/2)':y='ih/2-(ih/zoom/2)':d=15:s=360x640:fps=30,eq=contrast=1.08:saturation=0.82,curves=all='0/0.06 1/0.94',scale=out_range=tv,format=yuv420p,setsar=1"][..],
                        &encode[..],
                    ]
                    .concat(),
                    &dir.join("seg_001.mp4"),
                ),
                0.0,
            ),
            (
                None,
                expected(
                    &["-y", "-v", "error", "-loop", "1", "-i"],
                    photo,
                    &[
                        &["-t", "0.500", "-vf",
                          "crop='min(iw,ih*360/640)':'min(ih,iw*640/360)':'(iw-ow)/2':'(ih-oh)/2',scale=360:640,zoompan=z='min(zoom+0.010000,1.15)':x='iw/2-(iw/zoom/2)':y='ih/2-(ih/zoom/2)':d=15:s=360x640:fps=30,eq=contrast=1.08:saturation=0.82,curves=all='0/0.06 1/0.94',scale=out_range=tv,format=yuv420p,setsar=1,fade=t=out:st=0.250:d=0.250"][..],
                        &encode[..],
                    ]
                    .concat(),
                    &dir.join("seg_002.mp4"),
                ),
                0.0,
            ),
        ];
        for (i, (probe, want, want_overlap)) in cases.into_iter().enumerate() {
            let (cmd, path, overlap) = segment_command(
                Path::new("ffmpeg"),
                &slots,
                i,
                &Input::source(&slots[i]),
                probe,
                (360, 640),
                Fit::Cover,
                Look::Film,
                0.0,
                None,
                true,
                SegmentCodec::H264,
                dir,
            );
            assert_eq!(cmd.get_program(), "ffmpeg", "slot {i}");
            assert_eq!(argv(&cmd), want, "slot {i}");
            assert_eq!(path, dir.join(format!("seg_{i:03}.mp4")), "slot {i}");
            assert_eq!(overlap, want_overlap, "slot {i}");
        }
    }

    #[test]
    fn prores_segment_command_ends_in_bt709_tags() {
        let dir = Path::new("/work");
        let slots = three_slot_cut(Path::new("/media/clip.mp4"), Path::new("/media/red.png"));
        let probe = eidetic_ingest::video::VideoProbe {
            duration_secs: Some(10.0),
            ..Default::default()
        };
        let (cmd, path, overlap) = segment_command(
            Path::new("ffmpeg"),
            &slots,
            2,
            &Input::source(&slots[2]),
            Some(&probe),
            (360, 640),
            Fit::Cover,
            Look::Film,
            0.0,
            None,
            true,
            SegmentCodec::ProRes,
            dir,
        );
        assert_eq!(path, dir.join("seg_002.mov"));
        assert_eq!(overlap, 0.0);
        // The retag comes after the fade, the last step that writes frames.
        assert!(
            vf(&cmd).ends_with(
                ",scale=out_range=tv:out_color_matrix=bt709,format=yuv422p10le,setsar=1,\
                 fade=t=out:st=0.250:d=0.250,\
                 setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709:range=tv"
            ),
            "{}",
            vf(&cmd)
        );
        let args = argv(&cmd);
        let at = args.iter().position(|a| a == "-an").expect("has -an");
        let tail: Vec<_> = args[at..args.len() - 1]
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            tail.join(" "),
            "-an -c:v prores_ks -profile:v 3 -vendor apl0 -pix_fmt yuv422p10le \
             -color_primaries bt709 -color_trc bt709 -colorspace bt709 -color_range tv"
        );
    }

    #[test]
    fn sdr_segment_never_tone_maps() {
        let slots = three_slot_cut(Path::new("/media/clip.mp4"), Path::new("/media/red.png"));
        let sdr = eidetic_ingest::video::VideoProbe {
            duration_secs: Some(10.0),
            hdr: false,
            ..Default::default()
        };
        for codec in [SegmentCodec::H264, SegmentCodec::ProRes] {
            let (cmd, ..) = segment_command(
                Path::new("ffmpeg"),
                &slots,
                0,
                &Input::source(&slots[0]),
                Some(&sdr),
                (360, 640),
                Fit::Cover,
                Look::Natural,
                0.0,
                None,
                false,
                codec,
                Path::new("/work"),
            );
            let chain = vf(&cmd);
            assert!(
                !chain.contains("zscale") && !chain.contains("tonemap"),
                "{codec:?}: {chain}"
            );
        }
    }

    /// A 3 s 30 fps test-pattern clip, HLG/BT.2020-tagged with `hlg`, or
    /// None when ffmpeg is not installed.
    fn synthetic_clip(dir: &Path, hlg: bool) -> Option<PathBuf> {
        let (ffmpeg, Some(_)) = (
            eidetic_ingest::video::ffmpeg()?,
            eidetic_ingest::video::ffprobe(),
        ) else {
            return None;
        };
        let path = dir.join(if hlg { "hlg.mp4" } else { "sdr.mp4" });
        let mut cmd = Command::new(ffmpeg);
        cmd.args(["-y", "-v", "error", "-f", "lavfi"])
            .args(["-i", "testsrc2=s=320x240:r=30:d=3"]);
        if hlg {
            cmd.args([
                "-vf",
                "setparams=color_trc=arib-std-b67:color_primaries=bt2020:colorspace=bt2020nc",
            ])
            .args(["-pix_fmt", "yuv420p10le"]);
        } else {
            cmd.args(["-pix_fmt", "yuv420p"]);
        }
        subprocess::run(cmd.arg(&path), &path, Duration::from_secs(60))
            .expect("ffmpeg makes a synthetic clip");
        Some(path)
    }

    /// What ffprobe reports for a segment's video stream.
    struct SegmentInfo {
        codec: String,
        pix_fmt: String,
        primaries: String,
        transfer: String,
        space: String,
        range: String,
        size: (u64, u64),
        fps: f64,
        duration: f64,
    }

    fn segment_info(path: &Path) -> SegmentInfo {
        let out = Command::new(eidetic_ingest::video::ffprobe().expect("ships with ffmpeg"))
            .args(["-v", "error", "-select_streams", "v:0", "-show_entries"])
            .arg(
                "stream=codec_name,pix_fmt,color_primaries,color_transfer,color_space,\
                 color_range,width,height,avg_frame_rate:format=duration",
            )
            .args(["-of", "json"])
            .arg(path)
            .output()
            .unwrap();
        assert!(out.status.success(), "ffprobe {}", path.display());
        let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let s = &json["streams"][0];
        let text = |k: &str| s[k].as_str().unwrap_or_default().to_string();
        let rate = text("avg_frame_rate");
        let (num, den) = rate.split_once('/').expect("a frame rate fraction");
        SegmentInfo {
            codec: text("codec_name"),
            pix_fmt: text("pix_fmt"),
            primaries: text("color_primaries"),
            transfer: text("color_transfer"),
            space: text("color_space"),
            range: text("color_range"),
            size: (s["width"].as_u64().unwrap(), s["height"].as_u64().unwrap()),
            fps: num.parse::<f64>().unwrap() / den.parse::<f64>().unwrap(),
            duration: json["format"]["duration"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap(),
        }
    }

    /// Prepare the first of [a 1 s cut of `clip` from 0.5 s, a photo that
    /// crossfades in over 0.5 s] at `size`, and check what ffprobe sees.
    fn prepare_first_of_crossfade(
        clip: &Path,
        photo: &Path,
        size: (u32, u32),
        codec: SegmentCodec,
        dir: &Path,
    ) -> SegmentInfo {
        let slots = vec![
            Slot {
                source: clip.to_path_buf(),
                duration: 1.0,
                ..video_at(AssetId::new(), 0.5)
            },
            Slot {
                transition_in: Transition::Crossfade { secs: 0.5 },
                ..photo_slot(photo.to_path_buf())
            },
        ];
        let ffmpeg = eidetic_ingest::video::ffmpeg().unwrap();
        let (path, overlap) = prepare_segment(
            ffmpeg,
            &slots,
            0,
            &Input::source(&slots[0]),
            probe_video(&slots[0]).as_ref(),
            size,
            Fit::Cover,
            Look::Natural,
            0.0,
            None,
            false,
            codec,
            dir,
        )
        .unwrap_or_else(|e| panic!("{codec:?}: {e:#}"));
        assert_eq!(overlap, 0.5, "{codec:?}");
        let info = segment_info(&path);
        assert_eq!(
            info.size,
            (u64::from(size.0), u64::from(size.1)),
            "{codec:?}"
        );
        assert!(
            (info.duration - 1.5).abs() <= 1.0 / info.fps + 1e-6,
            "{codec:?}: {} s at {} fps",
            info.duration,
            info.fps
        );
        info
    }

    fn assert_bt709_prores(info: &SegmentInfo, what: &str) {
        assert_eq!(info.codec, "prores", "{what}");
        assert_eq!(info.pix_fmt, "yuv422p10le", "{what}");
        assert_eq!(
            (
                info.primaries.as_str(),
                info.transfer.as_str(),
                info.space.as_str()
            ),
            ("bt709", "bt709", "bt709"),
            "{what}"
        );
        // ProRes is limited range by definition. ffmpeg 8 writes and reads
        // it back as `tv`; the older ffmpeg on CI's Ubuntu writes a
        // QuickTime colour atom with no range field, so ffprobe reports
        // none. A full-range tag would be wrong either way.
        assert!(
            matches!(info.range.as_str(), "tv" | ""),
            "{what}: range {:?}",
            info.range
        );
    }

    #[test]
    fn a_prores_last_slot_with_the_tail_fade_encodes_bt709() {
        let media = tempfile::tempdir().unwrap();
        let (Some(sdr), Some(photo)) = (
            synthetic_clip(media.path(), false),
            synthetic_photo(media.path()),
        ) else {
            eprintln!("skipping: ffmpeg/ffprobe not installed");
            return;
        };
        let slots = vec![
            photo_slot(photo),
            Slot {
                source: sdr,
                duration: 1.0,
                ..video_at(AssetId::new(), 0.5)
            },
        ];
        let dir = tempfile::tempdir().unwrap();
        let ffmpeg = eidetic_ingest::video::ffmpeg().unwrap();
        // The music reel's ending: the last slot fades out with the audio.
        let (path, _) = prepare_segment(
            ffmpeg,
            &slots,
            1,
            &Input::source(&slots[1]),
            probe_video(&slots[1]).as_ref(),
            (180, 320),
            Fit::Cover,
            Look::Natural,
            0.0,
            None,
            true,
            SegmentCodec::ProRes,
            dir.path(),
        )
        .unwrap();
        assert_bt709_prores(&segment_info(&path), "faded last slot");
        // Past the end of the list is an error, not a panic.
        let err = prepare_segment(
            ffmpeg,
            &slots,
            2,
            &Input::source(&slots[1]),
            None,
            (180, 320),
            Fit::Cover,
            Look::Natural,
            0.0,
            None,
            false,
            SegmentCodec::ProRes,
            dir.path(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("no slot 3"), "{err}");
    }

    #[test]
    fn untagged_hd_video_keeps_its_colour_in_a_prores_segment() {
        let Some(ffmpeg) = eidetic_ingest::video::ffmpeg() else {
            eprintln!("skipping: ffmpeg not installed");
            return;
        };
        let media = tempfile::tempdir().unwrap();
        // BT.709-encoded red with every colour tag set to "unspecified", as
        // many non-Apple phones and screen recorders write it.
        let clip = media.path().join("untagged.mp4");
        subprocess::run(
            Command::new(ffmpeg)
                .args(["-y", "-v", "error", "-f", "lavfi"])
                .args(["-i", "color=c=0xC03020:s=1280x720:r=30:d=2"])
                .args(["-vf", "scale=out_color_matrix=bt709,format=yuv420p"])
                .args(["-c:v", "libx264", "-bsf:v"])
                .arg("h264_metadata=colour_primaries=2:transfer_characteristics=2:matrix_coefficients=2")
                .arg(&clip),
            &clip,
            Duration::from_secs(60),
        )
        .expect("ffmpeg makes an untagged clip");
        let probe = eidetic_ingest::video::probe(&clip).unwrap().unwrap();
        assert_eq!(probe.color_space, None, "the fixture is untagged");
        assert!(untagged_hd(&probe));

        let photo = synthetic_photo(media.path()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let info =
            prepare_first_of_crossfade(&clip, &photo, (180, 320), SegmentCodec::ProRes, dir.path());
        assert_bt709_prores(&info, "untagged");
        let seg = dir.path().join("seg_000.mov");
        let out = subprocess::run(
            Command::new(ffmpeg)
                .args(["-v", "error", "-i"])
                .arg(&seg)
                .args(["-frames:v", "1", "-vf"])
                .arg("scale=in_color_matrix=bt709:in_range=tv,format=rgb24")
                .args(["-f", "rawvideo", "-"]),
            &seg,
            Duration::from_secs(60),
        )
        .unwrap();
        let at = (160 * 180 + 90) * 3;
        let rgb = &out.stdout[at..at + 3];
        for (got, want) in rgb.iter().zip([192u8, 48, 32]) {
            assert!(
                got.abs_diff(want) <= 6,
                "decoded {rgb:?}, want about (192, 48, 32)"
            );
        }
    }

    #[test]
    fn prores_segments_come_out_bt709_from_sdr_and_hlg() {
        let media = tempfile::tempdir().unwrap();
        let (Some(sdr), Some(hlg), Some(photo)) = (
            synthetic_clip(media.path(), false),
            synthetic_clip(media.path(), true),
            synthetic_photo(media.path()),
        ) else {
            eprintln!("skipping: ffmpeg/ffprobe not installed");
            return;
        };
        let probe = |p: &Path| eidetic_ingest::video::probe(p).unwrap().unwrap();

        let sdr_probe = probe(&sdr);
        assert!(!sdr_probe.hdr);
        assert!(eidetic_ingest::video::hdr_to_sdr(&sdr_probe).is_none());

        let hlg_probe = probe(&hlg);
        assert!(hlg_probe.hdr, "the fixture is tagged HLG");
        assert!(
            eidetic_ingest::video::hdr_to_sdr(&hlg_probe).is_some(),
            "this ffmpeg has no zscale (libzimg); the HLG tone map cannot be tested"
        );

        let out = tempfile::tempdir().unwrap();
        for (clip, probe, name) in [(&sdr, &sdr_probe, "SDR"), (&hlg, &hlg_probe, "HLG")] {
            let dir = out.path().join(name);
            std::fs::create_dir(&dir).unwrap();
            let info =
                prepare_first_of_crossfade(clip, &photo, (180, 320), SegmentCodec::ProRes, &dir);
            assert_bt709_prores(&info, name);
            // The chain that produced it: tone-mapped exactly when HDR.
            let slots = vec![
                Slot {
                    source: clip.clone(),
                    duration: 1.0,
                    ..video_at(AssetId::new(), 0.5)
                },
                photo_slot(photo.clone()),
            ];
            let (cmd, ..) = segment_command(
                Path::new("ffmpeg"),
                &slots,
                0,
                &Input::source(&slots[0]),
                Some(probe),
                (180, 320),
                Fit::Cover,
                Look::Natural,
                0.0,
                None,
                false,
                SegmentCodec::ProRes,
                &dir,
            );
            assert_eq!(vf(&cmd).contains("tonemap=hable"), probe.hdr, "{name}");
            assert_eq!(vf(&cmd).contains("zscale"), probe.hdr, "{name}");
        }
    }

    #[test]
    fn prores_photo_segments_hold_bt709_colour_not_only_its_tags() {
        let media = tempfile::tempdir().unwrap();
        let Some(photo) = synthetic_photo(media.path()) else {
            eprintln!("skipping: ffmpeg not installed");
            return;
        };
        let ffmpeg = eidetic_ingest::video::ffmpeg().unwrap();
        let slots = [photo_slot(photo)];
        // The PNG as ffmpeg reads it, and the JPEG picture a render decodes.
        let decoded = slot_input(
            &slots[0],
            0,
            (64, 36),
            originals(media.path()),
            media.path(),
        )
        .unwrap()
        .0;
        assert!(decoded.picture.is_some(), "{decoded:?}");
        for input in [Input::source(&slots[0]), decoded] {
            let (seg, _) = prepare_segment(
                ffmpeg,
                &slots,
                0,
                &input,
                None,
                (64, 36),
                Fit::Cover,
                Look::Natural,
                0.0,
                None,
                false,
                SegmentCodec::ProRes,
                media.path(),
            )
            .unwrap();
            // Decoded with the BT.709 matrix named, not taken from the tags:
            // pixels converted with BT.601 come back with green near 25.
            let out = Command::new(ffmpeg)
                .args(["-v", "error", "-i"])
                .arg(&seg)
                .args(["-frames:v", "1", "-vf"])
                .arg("scale=in_color_matrix=bt709:in_range=tv,format=rgb24")
                .args(["-f", "rawvideo", "-"])
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let at = (18 * 64 + 32) * 3;
            let px = &out.stdout[at..at + 3];
            assert!(
                px[0] >= 240 && px[1] <= 12 && px[2] <= 12,
                "red from {} came out {px:?}",
                input.path.display()
            );
        }
    }

    #[test]
    fn a_long_joint_is_refused_only_past_the_overlap_its_shot_has() {
        let media = tempfile::tempdir().unwrap();
        let (Some(clip), Some(photo)) = (
            synthetic_clip(media.path(), false),
            synthetic_photo(media.path()),
        ) else {
            eprintln!("skipping: ffmpeg/ffprobe not installed");
            return;
        };
        let entered = Slot {
            duration: 0.6,
            transition_in: Transition::Crossfade { secs: 0.8 },
            ..photo_slot(photo.clone())
        };
        // The 3 s clip cut from 0.5 s for 2.2 s has 0.3 s left past its
        // out-point, so the 0.8 s crossfade overlaps only that much.
        let clip_slot = Slot {
            source: clip,
            duration: 2.2,
            ..video_at(AssetId::new(), 0.5)
        };
        refuse_nested_joints(&[clip_slot, entered.clone()]).unwrap();
        // A photo extends as far as asked: the whole 0.8 s, past the 0.6 s.
        let err = refuse_nested_joints(&[photo_slot(photo), entered]).unwrap_err();
        assert!(err.to_string().contains("joint into segment 2"), "{err:#}");
    }

    /// A project without effects keeps the ffmpeg way out; one with effects,
    /// which ffmpeg refuses, is told to shorten the joint instead.
    #[test]
    fn a_long_joint_refusal_advises_by_whether_the_project_has_effects() {
        use eidetic_render::effects::{Effect, EffectKind};
        let long = || anyhow::Error::new(compose::check_joint(2, 0.8, 0.6).unwrap_err());
        let plain = joint_refusal(long(), &[]).to_string();
        assert!(plain.contains("--engine ffmpeg"), "{plain}");
        assert!(!plain.contains("shorten"), "{plain}");

        let title = EffectUse {
            effect: Effect::new(EffectKind::Title, serde_json::json!({"text": "Kashmir"})).unwrap(),
            first: 1,
            last: 2,
            seed: 0,
        };
        let titled = joint_refusal(long(), &[title]).to_string();
        assert!(titled.contains("joint into segment 2"), "{titled}");
        assert!(titled.contains("shorten that transition"), "{titled}");
        assert!(
            titled.contains("remove the effects and render with --engine ffmpeg"),
            "{titled}"
        );
        assert!(!titled.contains("engine: \"ffmpeg\""), "{titled}");
    }

    #[test]
    fn preview_size_reaches_both_codecs() {
        let media = tempfile::tempdir().unwrap();
        let (Some(clip), Some(photo)) = (
            synthetic_clip(media.path(), false),
            synthetic_photo(media.path()),
        ) else {
            eprintln!("skipping: ffmpeg/ffprobe not installed");
            return;
        };
        let proj = crate::project::ReelProject::new(
            "preview".into(),
            (360, 640),
            "auto".into(),
            None,
            None,
            &media.path().join("reel.mp4"),
            Vec::new(),
        );
        let target = proj.render_target(true);
        let size = (target.width, target.height);
        assert_eq!(size, (180, 320));
        for codec in [SegmentCodec::H264, SegmentCodec::ProRes] {
            let dir = media.path().join(format!("{codec:?}"));
            std::fs::create_dir(&dir).unwrap();
            let info = prepare_first_of_crossfade(&clip, &photo, size, codec, &dir);
            let want = match codec {
                SegmentCodec::H264 => "h264",
                SegmentCodec::ProRes => "prores",
            };
            assert_eq!(info.codec, want);
        }
    }

    #[test]
    fn render_works_under_the_cache_dir_and_cleans_up() {
        let media = tempfile::tempdir().unwrap();
        let Some(photo) = synthetic_photo(media.path()) else {
            eprintln!("skipping: ffmpeg not installed");
            return;
        };
        let cache = tempfile::tempdir().unwrap();
        let root = cache.path().join("render");
        let output = media.path().join("reel.mp4");
        let slots = vec![photo_slot(photo.clone()), photo_slot(photo.clone())];

        // While the render runs, its work dir is one `reel-*` entry under
        // <cache>/render holding the segments.
        let seen = std::sync::Mutex::new(Vec::new());
        let look = || -> Result<()> {
            let work = names(&root);
            assert_eq!(work.len(), 1, "{work:?}");
            assert!(work[0].starts_with("reel-"), "{work:?}");
            assert!(names(&root.join(&work[0])).contains(&"seg_000.mp4".to_string()));
            seen.lock().unwrap().push(work[0].clone());
            Ok(())
        };
        let watched = Publish {
            tag: None,
            check: Some(&look),
        };
        let run = |slots: &[Slot], publish: &Publish<'_>| {
            render(
                slots,
                &[],
                &output,
                64,
                36,
                Fit::Blur,
                Look::Natural,
                None,
                publish,
                originals(cache.path()),
                cache.path(),
                cache.path(),
                Engine::Ffmpeg,
            )
        };
        run(&slots, &watched).unwrap();
        assert_eq!(seen.lock().unwrap().len(), 1, "the check saw the work dir");
        assert!(names(&root).is_empty(), "removed after success");

        // A failing segment.
        let broken = vec![
            photo_slot(photo.clone()),
            photo_slot(media.path().join("missing.png")),
        ];
        let err = run(&broken, &Publish::default()).unwrap_err();
        assert!(err.to_string().contains("segment 2"), "{err:#}");
        assert!(names(&root).is_empty(), "removed after a failed segment");

        // A vetoing check, after it saw the work dir.
        let veto = || -> Result<()> {
            look()?;
            bail!("not yours")
        };
        let vetoed = Publish {
            tag: None,
            check: Some(&veto),
        };
        let err = run(&slots, &vetoed).unwrap_err();
        assert!(err.to_string().contains("not yours"), "{err:#}");
        assert_eq!(seen.lock().unwrap().len(), 2);
        assert!(names(&root).is_empty(), "removed after a veto");
    }

    /// A 1 s solid #3366cc 90x160 clip, or None without ffmpeg.
    fn solid_clip(dir: &Path) -> Option<PathBuf> {
        let ffmpeg = eidetic_ingest::video::ffmpeg()?;
        eidetic_ingest::video::ffprobe()?;
        let path = dir.join("solid.mp4");
        let mut cmd = Command::new(ffmpeg);
        cmd.args(["-y", "-v", "error", "-f", "lavfi"])
            .args(["-i", "color=c=0x3366cc:s=90x160:r=30:d=1"])
            .args(["-pix_fmt", "yuv420p"])
            .arg(&path);
        subprocess::run(&mut cmd, &path, Duration::from_secs(60)).expect("ffmpeg makes a clip");
        Some(path)
    }

    /// A slot inside a covering range plays on past its end: held 2 s past
    /// its 0.5 s, from a clip with only 0.5 s more footage, it repeats its
    /// last frame (the colour, not black) to the end, in both segment
    /// codecs.
    #[test]
    fn a_held_segment_repeats_its_last_frame_past_its_footage() {
        let media = tempfile::tempdir().unwrap();
        let Some(clip) = solid_clip(media.path()) else {
            eprintln!("skipping: ffmpeg/ffprobe not installed");
            return;
        };
        let ffmpeg = eidetic_ingest::video::ffmpeg().unwrap();
        let slots = [Slot {
            source: clip,
            duration: 0.5,
            ..video_at(AssetId::new(), 0.0)
        }];
        for codec in [SegmentCodec::H264, SegmentCodec::ProRes] {
            let dir = media.path().join(format!("{codec:?}"));
            std::fs::create_dir(&dir).unwrap();
            let (seg, extra) = prepare_segment(
                ffmpeg,
                &slots,
                0,
                &Input::source(&slots[0]),
                probe_video(&slots[0]).as_ref(),
                (90, 160),
                Fit::Cover,
                Look::Natural,
                2.0,
                None,
                false,
                codec,
                &dir,
            )
            .unwrap_or_else(|e| panic!("{codec:?}: {e:#}"));
            assert_eq!(extra, 2.0, "{codec:?}");
            let info = segment_info(&seg);
            assert!(
                (info.duration - 2.5).abs() <= 1.0 / info.fps + 1e-6,
                "{codec:?}: {} s",
                info.duration
            );
            let md5 = Command::new(ffmpeg)
                .args(["-v", "error", "-i"])
                .arg(&seg)
                .args(["-map", "0:v", "-f", "framemd5", "-"])
                .output()
                .unwrap();
            let hashes: Vec<String> = String::from_utf8_lossy(&md5.stdout)
                .lines()
                .filter(|l| !l.starts_with('#'))
                .map(|l| l.rsplit(',').next().unwrap().trim().to_string())
                .collect();
            assert!(hashes.len() >= 74, "{codec:?}: {} frames", hashes.len());
            let last = &hashes[hashes.len() - 10..];
            assert!(last.iter().all(|h| h == &last[0]), "{codec:?}: {last:?}");
            let rgb = Command::new(ffmpeg)
                .args(["-v", "error", "-i"])
                .arg(&seg)
                .args(["-vf", "format=rgb24", "-f", "rawvideo", "-"])
                .output()
                .unwrap();
            let frame = 90 * 160 * 3;
            let tail = &rgb.stdout[rgb.stdout.len() - frame..];
            let at = (80 * 90 + 45) * 3;
            let px = [tail[at], tail[at + 1], tail[at + 2]];
            let want = [0x33u8, 0x66, 0xcc];
            assert!(
                px.iter().zip(want).all(|(a, b)| a.abs_diff(b) <= 12),
                "{codec:?}: the last frame's centre is {px:?}, not {want:?}"
            );
        }
    }

    /// A segment with a hold no longer than its overlap gets no padding:
    /// the joint's media already covers it.
    #[test]
    fn only_a_hold_past_the_overlap_pads_a_video() {
        let slots = three_slot_cut(Path::new("/media/clip.mp4"), Path::new("/media/red.png"));
        let probe = eidetic_ingest::video::VideoProbe {
            duration_secs: Some(10.0),
            ..Default::default()
        };
        let cmd = |hold: f64| {
            segment_command(
                Path::new("ffmpeg"),
                &slots,
                0,
                &Input::source(&slots[0]),
                Some(&probe),
                (360, 640),
                Fit::Cover,
                Look::Natural,
                hold,
                None,
                false,
                SegmentCodec::ProRes,
                Path::new("/work"),
            )
        };
        let (plain, ..) = cmd(0.0);
        assert!(!vf(&plain).contains("tpad"), "{}", vf(&plain));
        let (held, _, extra) = cmd(1.5);
        assert_eq!(extra, 1.5);
        // Straight after the framing's fps=30.
        assert!(
            vf(&held).contains(",fps=30,tpad=stop_mode=clone:stop_duration="),
            "{}",
            vf(&held)
        );
    }

    fn faced(focus_x: f64, rotate: u16) -> Slot {
        Slot {
            focus_x: Some(focus_x),
            rotate,
            ..video_at(AssetId::new(), 0.0)
        }
    }

    #[test]
    fn a_face_maps_to_the_frame_through_the_crop_the_render_makes() {
        let (frame, wide) = ((1080, 1920), (1920, 1080));
        let close = |a: Option<f64>, b: f64| a.is_some_and(|a| (a - b).abs() < 1e-3);
        // The window clamps at the right edge: the face sits right of centre.
        let right = frame_focus(&faced(0.85, 0), Fit::Cover, frame, wide);
        assert!(close(right, 0.526), "{right:?}");
        // Auto covers a face shot.
        assert_eq!(frame_focus(&faced(0.85, 0), Fit::Auto, frame, wide), right);
        // A half turn mirrors the face, and so its place in the frame.
        let turned = frame_focus(&faced(0.85, 180), Fit::Cover, frame, wide);
        assert!(close(turned, 1.0 - right.unwrap()), "{turned:?}");
        // Unclamped, it lands in the middle of the window.
        assert!(close(
            frame_focus(&faced(0.5, 0), Fit::Cover, frame, wide),
            0.5
        ));
        // A quarter turn moves the face onto the other axis: unknown.
        assert_eq!(frame_focus(&faced(0.85, 90), Fit::Cover, frame, wide), None);
        // Pad keeps the picture whole and centred: a portrait clip in a
        // landscape frame is 607.5 px wide from x = 656.25.
        let pad = frame_focus(&faced(0.85, 0), Fit::Pad, wide, frame);
        assert!(close(pad, (656.25 + 0.85 * 607.5) / 1920.0), "{pad:?}");
        assert_eq!(frame_focus(&faced(0.85, 0), Fit::Blur, wide, frame), pad);
        // Photos and faceless slots have none.
        let photo = Slot {
            kind: SlotKind::Photo,
            ..faced(0.85, 0)
        };
        assert_eq!(frame_focus(&photo, Fit::Cover, frame, wide), None);
        let faceless = video_at(AssetId::new(), 0.0);
        assert_eq!(frame_focus(&faceless, Fit::Cover, frame, wide), None);
    }

    /// A photo held under a covering effect pushes in at the pace of its
    /// plain slot, then holds the zoom reached, rather than spreading the
    /// push over a hold that later shapes mostly hide.
    #[test]
    fn a_held_photo_pushes_in_at_its_plain_pace() {
        let held = ken_burns_filter(360, 640, 2.5, 0.5, (360, 640));
        assert!(held.contains("zoom+0.010000,1.15"), "{held}");
        assert!(held.contains("d=75:"), "{held}");
        // A push longer than the output is cut to it.
        assert_eq!(
            ken_burns_filter(360, 640, 0.5, 2.0, (360, 640)),
            ken_burns_filter(360, 640, 0.5, 0.5, (360, 640))
        );
    }

    #[test]
    fn faces_are_placed_only_for_effects_that_place_them_from_the_recorded_geometry() {
        use eidetic_render::effects::{Effect, EffectKind};
        let geometry = Geometry {
            width: 1920,
            height: 1080,
            rotation_cw: None,
            rotation_applied: true,
        };
        let slots: Vec<Slot> = (0..6)
            .map(|i| Slot {
                geometry: (i != 3).then_some(geometry),
                ..faced(0.85, 0)
            })
            .collect();
        let fx = [
            EffectUse {
                effect: Effect::new(EffectKind::Title, serde_json::json!({"text": "x"})).unwrap(),
                first: 1,
                last: 1,
                seed: 0,
            },
            EffectUse {
                effect: Effect::new(EffectKind::ShapeSplit, serde_json::json!({})).unwrap(),
                first: 3,
                last: 5,
                seed: 0,
            },
            EffectUse {
                effect: Effect::new(EffectKind::PunchIn, serde_json::json!({})).unwrap(),
                first: 6,
                last: 6,
                seed: 0,
            },
        ];
        // Recorded geometry only: slot 4's picture size is unknown. The
        // title's slot gets none; the shape-split's and the punch-in's do.
        let focus = panel_focus(&slots, &vec![None; 6], &fx, Fit::Cover, (1080, 1920));
        let placed: Vec<bool> = focus.iter().map(Option::is_some).collect();
        assert_eq!(placed, [false, false, true, false, true, true]);
        assert!((focus[2].unwrap() - 0.526).abs() < 1e-3);
        assert_eq!(focus[5], focus[2]);
        // The recorded geometry comes before a probe.
        let probe = eidetic_ingest::video::VideoProbe {
            width: Some(640),
            height: Some(360),
            ..Default::default()
        };
        assert_eq!(picture_size(&slots[2], Some(&probe)), Some((1920, 1080)));
        assert_eq!(picture_size(&slots[3], Some(&probe)), Some((640, 360)));
    }

    /// Decoded RGBA frames of a VP9 WebM, alpha read by libvpx.
    fn rgba_frames(ffmpeg: &Path, webm: &Path) -> Vec<u8> {
        subprocess::run(
            Command::new(ffmpeg)
                .args(["-v", "error", "-c:v", "libvpx-vp9", "-i"])
                .arg(webm)
                .args(["-vf", "format=rgba", "-f", "rawvideo", "-"]),
            webm,
            Duration::from_secs(60),
        )
        .unwrap()
        .stdout
    }

    /// The cutout carries the matte as alpha (transparent where the matte
    /// is 0, opaque where it is 255) over every frame of the segment,
    /// tagged BT.709, and decodes the same from two encodes.
    #[test]
    fn a_cutout_is_the_segment_with_its_matte_as_alpha() {
        let Some(ffmpeg) = eidetic_ingest::video::ffmpeg() else {
            eprintln!("skipping: ffmpeg not installed");
            return;
        };
        let encoders = Command::new(ffmpeg)
            .args(["-hide_banner", "-encoders"])
            .output()
            .unwrap();
        if !String::from_utf8_lossy(&encoders.stdout).contains("libvpx-vp9") {
            eprintln!("skipping: this ffmpeg has no libvpx-vp9");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let seg = dir.path().join("seg_001.mov");
        let (w, h) = (96u32, 160u32);
        subprocess::run(
            Command::new(ffmpeg)
                .args(["-y", "-v", "error", "-f", "lavfi", "-i"])
                .arg(format!("color=c=0x2060a0:s={w}x{h}:r=30:d=1"))
                .args(["-c:v", "prores_ks", "-profile:v", "3"])
                .args(["-pix_fmt", "yuv422p10le"])
                .arg(&seg),
            &seg,
            Duration::from_secs(60),
        )
        .unwrap();
        // The person on the right half.
        let masks = seg.with_extension("mask");
        std::fs::create_dir_all(&masks).unwrap();
        let mask =
            image::GrayImage::from_fn(w, h, |x, _| image::Luma([if x < w / 2 { 0 } else { 255 }]));
        for n in 0..30 {
            mask.save(masks.join(format!("{n:05}.png"))).unwrap();
        }
        let cutout = encode_cutout(ffmpeg, &seg, &masks, 1.0).unwrap();
        assert_eq!(cutout, dir.path().join("seg_001-fg.webm"));
        let tags = Command::new(eidetic_ingest::video::ffprobe().unwrap())
            .args(["-v", "error", "-select_streams", "v:0", "-show_entries"])
            .args([
                "stream=color_range,color_space,color_transfer,color_primaries",
                "-of",
                "default=nw=1",
            ])
            .arg(&cutout)
            .output()
            .unwrap();
        let tags = String::from_utf8_lossy(&tags.stdout);
        for tag in [
            "color_range=tv",
            "color_space=bt709",
            "color_transfer=bt709",
            "color_primaries=bt709",
        ] {
            assert!(tags.lines().any(|l| l == tag), "{tag}: {tags}");
        }
        let rgba = rgba_frames(ffmpeg, &cutout);
        let frame = (w * h * 4) as usize;
        assert_eq!(rgba.len(), 30 * frame, "every frame of the segment");
        for f in [0, 29] {
            let px = |x: u32, y: u32| {
                let i = f * frame + ((y * w + x) * 4) as usize;
                [rgba[i], rgba[i + 1], rgba[i + 2], rgba[i + 3]]
            };
            assert!(
                px(8, 80)[3] < 8,
                "frame {f}: {:?} left of the matte",
                px(8, 80)
            );
            let right = px(w - 8, 80);
            assert!(right[3] > 247, "frame {f}: {right:?} on the matte");
            // The segment's own colour (0x2060a0) under the matte.
            assert!(
                right[0].abs_diff(0x20) < 10 && right[2].abs_diff(0xa0) < 10,
                "frame {f}: {right:?}"
            );
        }
        // The container gets a random segment UID; the frames are the same.
        encode_cutout(ffmpeg, &seg, &masks, 1.0).unwrap();
        assert!(rgba_frames(ffmpeg, &cutout) == rgba, "two encodes differ");
    }

    /// Every frame of `video` as 8-bit planar YUV 4:4:4.
    fn yuv444_frames(ffmpeg: &Path, video: &Path) -> Vec<u8> {
        subprocess::run(
            Command::new(ffmpeg)
                .args(["-v", "error", "-i"])
                .arg(video)
                .args(["-f", "rawvideo", "-pix_fmt", "yuv444p", "-"]),
            video,
            Duration::from_secs(60),
        )
        .unwrap()
        .stdout
    }

    /// A treated copy is its segment again (ProRes, the same size, frame
    /// count and BT.709 tags) with the picture treated as its mode says:
    /// mono flattens the chroma, dim lowers the luma, blur softens a sharp
    /// edge; and two runs treat the same.
    #[test]
    fn a_treated_copy_matches_its_segment_and_treats_each_mode() {
        let (Some(ffmpeg), Some(_)) = (
            eidetic_ingest::video::ffmpeg(),
            eidetic_ingest::video::ffprobe(),
        ) else {
            eprintln!("skipping: ffmpeg/ffprobe not installed");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let seg = dir.path().join("seg_001.mov");
        let (w, h) = (96usize, 160usize);
        // The left half black, the right half a strong red, prepared as
        // the render prepares a ProRes segment.
        subprocess::run(
            Command::new(ffmpeg)
                .args(["-y", "-v", "error", "-filter_complex"])
                .arg(format!(
                    "color=c=black:s={}x{h}:r=30:d=1[a];color=c=0xc04020:s={}x{h}:r=30:d=1[b];\
                     [a][b]hstack,scale=out_range=tv:out_color_matrix=bt709,format=yuv422p10le,\
                     {PRORES_TAGS}",
                    w / 2,
                    w / 2
                ))
                .args(PRORES_ARGS)
                .arg(&seg),
            &seg,
            Duration::from_secs(60),
        )
        .unwrap();
        let source = segment_info(&seg);
        assert_bt709_prores(&source, "the segment");
        let src = yuv444_frames(ffmpeg, &seg);
        let plane = w * h;
        let frame = 3 * plane;
        assert_eq!(src.len(), 30 * frame);
        let mean_y = |f: &[u8]| {
            f.chunks(frame)
                .map(|fr| fr[..plane].iter().map(|&v| f64::from(v)).sum::<f64>())
                .sum::<f64>()
                / (f.len() / 3) as f64
        };
        // The largest luma step between neighbouring columns of the middle
        // row, over every frame.
        let edge = |f: &[u8]| {
            f.chunks(frame)
                .flat_map(|fr| {
                    let row = &fr[(h / 2) * w..(h / 2 + 1) * w];
                    row.windows(2)
                        .map(|p| p[0].abs_diff(p[1]))
                        .collect::<Vec<_>>()
                })
                .max()
                .unwrap()
        };
        for (bg, amount) in [("mono", 1.0), ("dim", 0.6), ("blur", 0.6)] {
            let p: SubjectPopParams =
                serde_json::from_value(serde_json::json!({"background": bg, "amount": amount}))
                    .unwrap();
            let copy = treat_segment(ffmpeg, &seg, &p, (w as u32, h as u32), 1.0).unwrap();
            assert_eq!(copy, dir.path().join("seg_001-bg.mov"));
            let info = segment_info(&copy);
            assert_bt709_prores(&info, bg);
            assert_eq!(info.size, source.size, "{bg}");
            let out = yuv444_frames(ffmpeg, &copy);
            assert_eq!(out.len(), src.len(), "{bg}: the segment's frame count");
            match bg {
                "mono" => {
                    let off = out
                        .chunks(frame)
                        .flat_map(|fr| fr[plane..].iter())
                        .map(|&c| c.abs_diff(128))
                        .max()
                        .unwrap();
                    assert!(off <= 2, "mono: chroma {off} off flat");
                }
                "dim" => {
                    let (was, now) = (mean_y(&src), mean_y(&out));
                    assert!(now < was - 5.0, "dim: mean luma {was:.1} -> {now:.1}");
                }
                _ => {
                    let (was, now) = (edge(&src), edge(&out));
                    assert!(2 * now < was, "blur: the edge steps {was} -> {now}");
                }
            }
            // Nothing in the treatment is random.
            let first = out;
            treat_segment(ffmpeg, &seg, &p, (w as u32, h as u32), 1.0).unwrap();
            assert!(
                yuv444_frames(ffmpeg, &copy) == first,
                "{bg}: two runs differ"
            );
        }
    }

    /// The edit's subject-pop check judges the frames it is given at their
    /// own times: a refusal names the picked frame's time, the measured
    /// share and the limit.
    #[test]
    fn the_subject_pop_check_names_the_frame_it_refuses() {
        // A 1 s slot's five samples are frames 3, 9, 15, 21 and 27.
        check_subject_pop(1.0, Frames::Sample, |picks| {
            assert_eq!(picks, [3, 9, 15, 21, 27]);
            Ok(vec![0.3; picks.len()])
        })
        .unwrap();
        for (fractions, want) in [
            (
                vec![0.3, 0.3, 0.001],
                "no person at 0.50 s: person pixels cover 0.1% of the frame; subject-pop needs at \
                 least 2.0%",
            ),
            (
                vec![0.3, 0.93],
                "the person fills the frame at 0.30 s: person pixels cover 93.0% of the frame; at \
                 most 85.0% leaves background to treat",
            ),
            (vec![], "ffmpeg gave no frames to check"),
        ] {
            let err = check_subject_pop(1.0, Frames::Sample, |_| Ok(fractions.clone()))
                .unwrap_err()
                .to_string();
            assert_eq!(err, want, "{fractions:?}");
        }
    }

    /// The plan checks the frames the render checks (`n <
    /// visible_frames(secs)` in `cutout`), every one of them; an edit
    /// checks 5 spread over the slot.
    #[test]
    fn the_planner_checks_every_frame_the_render_checks() {
        assert_eq!(visible_frames(1.86), 56);
        assert_eq!(Frames::Every.picks(1.86), (0..56).collect::<Vec<_>>());
        assert_eq!(Frames::Sample.picks(1.86), [5, 16, 28, 39, 50]);
        for (secs, n) in [(0.5, 15), (1.0, 30), (3.0, 90)] {
            assert_eq!(visible_frames(secs), n, "{secs} s");
            assert_eq!(
                Frames::Every.picks(secs),
                (0..n).collect::<Vec<_>>(),
                "{secs} s"
            );
        }
    }

    /// A check's frames are the render's: `slot_frames` hands `f` only the
    /// picked indices, in order, each the frame of that index in the
    /// segment the render prepares for an overlay slot (up to ProRes's
    /// loss), and stops handing frames on a break.
    #[test]
    fn slot_frames_are_the_frames_of_the_rendered_segment() {
        let (Some(ffmpeg), Some(_)) = (
            eidetic_ingest::video::ffmpeg(),
            eidetic_ingest::video::ffprobe(),
        ) else {
            eprintln!("skipping: ffmpeg/ffprobe not installed");
            return;
        };
        let media = tempfile::tempdir().unwrap();
        // Flat frames whose brightness steps by 4 a frame, so each frame
        // is told from its neighbours.
        let clip = media.path().join("ramp.mp4");
        subprocess::run(
            Command::new(ffmpeg)
                .args(["-y", "-v", "error", "-f", "lavfi", "-i"])
                .arg("color=c=black:s=320x240:r=30:d=2,geq=lum=N*4:cb=128:cr=128")
                .args(["-pix_fmt", "yuv420p"])
                .arg(&clip),
            &clip,
            Duration::from_secs(60),
        )
        .expect("ffmpeg makes a ramp clip");
        let video = vec![Slot {
            source: clip,
            duration: 1.0,
            ..video_at(AssetId::new(), 0.5)
        }];
        let size = (90, 160);
        let picks = [0, 7, 8, 29];
        let diff = |a: &[u8], b: &[u8]| {
            a.iter()
                .zip(b)
                .map(|(&x, &y)| f64::from(x.abs_diff(y)))
                .sum::<f64>()
                / a.len() as f64
        };
        // A photo pushing in, read from the picture a render decodes: its
        // frames change too little to tell neighbours apart, so only their
        // match with the segment's frames is checked.
        let photo_file = media.path().join("photo.jpg");
        image::RgbImage::from_fn(600, 400, |x, y| {
            image::Rgb([(x % 256) as u8, (y % 256) as u8, ((x * y) % 251) as u8])
        })
        .save(&photo_file)
        .unwrap();
        let photo = vec![Slot {
            duration: 1.0,
            ..photo_slot(photo_file)
        }];
        let decoded = slot_input(&photo[0], 0, size, originals(media.path()), media.path())
            .unwrap()
            .0;
        assert!(decoded.picture.is_some(), "{decoded:?}");
        for (slots, input, distinct) in [
            (&video, Input::source(&video[0]), true),
            (&photo, decoded, false),
        ] {
            let (seen, got) = slot_frames(
                ffmpeg,
                slots,
                0,
                &input,
                Fit::Cover,
                Look::Natural,
                size,
                &picks,
                Vec::new(),
                |seen: &mut Vec<usize>, n, frame: &image::RgbImage| {
                    seen.push(n);
                    Ok(ControlFlow::Continue(frame.clone().into_raw()))
                },
            )
            .unwrap();
            assert_eq!(seen, picks);

            let (seg, _) = prepare_segment(
                ffmpeg,
                slots,
                0,
                &input,
                probe_video(&slots[0]).as_ref(),
                size,
                Fit::Cover,
                Look::Natural,
                0.0,
                None,
                false,
                SegmentCodec::ProRes,
                media.path(),
            )
            .unwrap();
            let out = Command::new(ffmpeg)
                .args(["-v", "error", "-i"])
                .arg(&seg)
                .args([
                    "-vf",
                    "scale=in_color_matrix=bt709:in_range=tv,format=rgb24",
                ])
                .args(["-an", "-f", "rawvideo", "-"])
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let bytes = (size.0 * size.1 * 3) as usize;
            let rendered: Vec<&[u8]> = out.stdout.chunks_exact(bytes).collect();
            assert!(rendered.len() >= 30, "{} frames", rendered.len());
            for (&n, frame) in picks.iter().zip(&got) {
                let frame = frame.as_slice();
                if distinct {
                    let nearest = (0..rendered.len())
                        .min_by(|&a, &b| {
                            diff(frame, rendered[a]).total_cmp(&diff(frame, rendered[b]))
                        })
                        .unwrap();
                    assert_eq!(nearest, n, "frame {n} is the segment's frame {nearest}");
                }
                assert!(
                    diff(frame, rendered[n]) < 2.0,
                    "{}: frame {n}",
                    input.path.display()
                );
            }
        }

        // A break keeps that frame's result and hands no later frame.
        let slots = video;
        let (seen, got) = slot_frames(
            ffmpeg,
            &slots,
            0,
            &Input::source(&slots[0]),
            Fit::Cover,
            Look::Natural,
            size,
            &picks,
            Vec::new(),
            |seen: &mut Vec<usize>, n, _: &image::RgbImage| {
                seen.push(n);
                Ok(if n == 7 {
                    ControlFlow::Break(n)
                } else {
                    ControlFlow::Continue(n)
                })
            },
        )
        .unwrap();
        assert_eq!((seen, got), (vec![0, 7], vec![0, 7]));
    }

    // -- text-behind-subject on real footage (needs the person-matte model) --

    /// Say why a model test is skipped and skip, or fail under
    /// `EIDETIC_REQUIRE_MATTE=1`.
    fn skip_matte<T>(why: &str) -> Option<T> {
        assert!(
            std::env::var("EIDETIC_REQUIRE_MATTE").as_deref() != Ok("1"),
            "EIDETIC_REQUIRE_MATTE=1, but {why}"
        );
        eprintln!("skipping: {why}");
        None
    }

    /// The models cache holding the person-matte model, or None after
    /// saying why.
    fn matte_models() -> Option<PathBuf> {
        let models = match eidetic_core::Config::from_env() {
            Ok(c) => c.paths.models_cache,
            Err(e) => return skip_matte(&format!("no models cache: {e}")),
        };
        let model = eidetic_ml::matte::model_path(&models);
        if !model.is_file() {
            return skip_matte(&format!(
                "no person-matte model at {} (adding a text-behind-subject or subject-pop \
                 fetches it)",
                model.display()
            ));
        }
        Some(models)
    }

    /// The models cache, `EIDETIC_MATTE_FIXTURES/<name>` and ffmpeg, or
    /// None after saying why.
    fn matte_fixture(name: &str) -> Option<(PathBuf, PathBuf, &'static Path)> {
        let models = matte_models()?;
        let Some(dir) = std::env::var_os("EIDETIC_MATTE_FIXTURES").map(PathBuf::from) else {
            return skip_matte(
                "set EIDETIC_MATTE_FIXTURES to the dir holding selfie-sky.mp4 and club-busy.mp4",
            );
        };
        let clip = dir.join(name);
        if !clip.is_file() {
            return skip_matte(&format!("no fixture {}", clip.display()));
        }
        let Some(ffmpeg) = eidetic_ingest::video::ffmpeg() else {
            return skip_matte("ffmpeg not installed");
        };
        Some((models, clip, ffmpeg))
    }

    /// A 3 s portrait cover slot of `clip` from its start.
    fn fixture_slot(clip: &Path) -> Vec<Slot> {
        vec![Slot {
            source: clip.to_path_buf(),
            duration: 3.0,
            focus_x: Some(0.5),
            ..video_at(AssetId::new(), 0.0)
        }]
    }

    fn sky_text() -> TextBehindParams {
        serde_json::from_value(serde_json::json!({"text": "SKY", "kicker": "July 2026"})).unwrap()
    }

    /// [`check_text_behind`] on slot 0 of `slots`, cover-framed, natural
    /// look, its `frames` matted with `matte`.
    fn matte_check(
        ffmpeg: &Path,
        slots: &[Slot],
        frames: Frames,
        size: (u32, u32),
        matte: PersonMatte,
    ) -> Result<text_behind::Placement> {
        let p = sky_text();
        check_text_behind(slots[0].duration, frames, &p, size, |picks| {
            matte_bands(
                ffmpeg,
                slots,
                0,
                &Input::source(&slots[0]),
                Fit::Cover,
                Look::Natural,
                size,
                &p,
                picks,
                matte,
            )
            .map(|(_, bands, _)| bands)
        })
    }

    /// Run this one test again in a child process with `accelerator`, for a
    /// test that must not take the accelerator this process was given.
    fn rerun_with(test: &str, accelerator: &str) {
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture"])
            .env("EIDETIC_ACCELERATOR", accelerator)
            .output()
            .unwrap();
        eprintln!("{}", String::from_utf8_lossy(&out.stderr));
        assert!(
            out.status.success(),
            "{test} under EIDETIC_ACCELERATOR={accelerator}:\n{}",
            String::from_utf8_lossy(&out.stdout)
        );
    }

    /// The cached model passes its digest check, loads on the CPU and
    /// mattes a frame at the frame's own size.
    #[test]
    fn the_person_matte_loads_with_its_digest_checked_on_cpu() {
        let test = "reel::tests::the_person_matte_loads_with_its_digest_checked_on_cpu";
        match std::env::var("EIDETIC_ACCELERATOR") {
            Ok(a) if a != "cpu" => return rerun_with(test, "cpu"),
            _ => {}
        }
        let Some(models) = matte_models() else { return };
        let mut matte = PersonMatte::load(&models, eidetic_ml::Fetch::CachedOnly).unwrap();
        let mask = matte.matte(&image::RgbImage::new(90, 160)).unwrap();
        assert_eq!(mask.dimensions(), (90, 160));
    }

    /// Under `EIDETIC_ACCELERATOR=cuda` on a build and machine where CUDA
    /// works, the model runs there and mattes like it does on the CPU.
    #[test]
    fn the_person_matte_runs_on_cuda_when_asked() {
        if std::env::var("EIDETIC_ACCELERATOR").as_deref() != Ok("cuda") {
            eprintln!("skipping: run with EIDETIC_ACCELERATOR=cuda to load the matte on CUDA");
            return;
        }
        let Some(models) = matte_models() else { return };
        match PersonMatte::load(&models, eidetic_ml::Fetch::CachedOnly) {
            Ok(mut matte) => {
                let mask = matte.matte(&image::RgbImage::new(90, 160)).unwrap();
                assert_eq!(mask.dimensions(), (90, 160));
            }
            Err(e) if !cfg!(feature = "cuda") => {
                eprintln!("skipping: this build has no CUDA ({e})");
            }
            Err(e) => panic!("EIDETIC_ACCELERATOR=cuda: {e}"),
        }
    }

    /// A cached model with one byte changed is refused by its digest.
    #[test]
    fn a_tampered_cached_model_fails_its_digest_check() {
        let Some(models) = matte_models() else { return };
        let dir = tempfile::tempdir().unwrap();
        let copy = eidetic_ml::matte::model_path(dir.path());
        std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
        let mut bytes = std::fs::read(eidetic_ml::matte::model_path(&models)).unwrap();
        let mid = bytes.len() / 2;
        bytes[mid] ^= 0xff;
        std::fs::write(&copy, bytes).unwrap();
        let err = match PersonMatte::load(dir.path(), eidetic_ml::Fetch::CachedOnly) {
            Ok(_) => panic!("a tampered model loaded"),
            Err(e) => e.to_string(),
        };
        assert!(err.contains("fails its digest check"), "{err}");
    }

    /// On a selfie against the sky the matte covers the face the
    /// workspace's face detector finds, and the band check accepts the shot
    /// from the same frames the edit samples.
    #[test]
    fn a_selfie_against_the_sky_is_matted_over_its_face_and_accepted() {
        let Some((models, clip, ffmpeg)) = matte_fixture("selfie-sky.mp4") else {
            return;
        };
        let slots = fixture_slot(&clip);
        let size = (1080, 1920);
        let matte = PersonMatte::load(&models, eidetic_ml::Fetch::CachedOnly).unwrap();
        let mut faces = eidetic_ml::face::FaceAnalyzer::load(&models).unwrap();
        let picks = Frames::Sample.picks(slots[0].duration);
        let (matte, frames) = slot_frames(
            ffmpeg,
            &slots,
            0,
            &Input::source(&slots[0]),
            Fit::Cover,
            Look::Natural,
            size,
            &picks,
            matte,
            |m, _, frame| {
                m.matte(frame)
                    .map(|mask| ControlFlow::Continue((band_of(frame, &mask), mask, frame.clone())))
                    .map_err(|e| e.to_string())
            },
        )
        .unwrap();
        let mut checked = 0;
        for (&n, (band, mask, frame)) in picks.iter().zip(&frames) {
            let at = n as f64 / 30.0;
            let found = faces
                .analyze(&image::DynamicImage::ImageRgb8(frame.clone()))
                .unwrap();
            let Some(face) = found.iter().max_by(|a, b| {
                let area = |f: &eidetic_ml::face::AnalyzedFace| {
                    f.detection.bbox.width * f.detection.bbox.height
                };
                area(a).total_cmp(&area(b))
            }) else {
                eprintln!("{at:.2} s: no face found");
                continue;
            };
            let b = &face.detection.bbox;
            let (x0, y0) = (b.x.max(0.0) as u32, b.y.max(0.0) as u32);
            let x1 = ((b.x + b.width) as u32).min(size.0);
            let y1 = ((b.y + b.height) as u32).min(size.1);
            let (mut person, mut all) = (0u32, 0u32);
            for y in y0..y1 {
                for x in x0..x1 {
                    all += 1;
                    person += u32::from(mask.get_pixel(x, y)[0] >= text_behind::PERSON);
                }
            }
            let cover = f64::from(person) / f64::from(all.max(1));
            eprintln!(
                "{at:.2} s: face box {x0},{y0}-{x1},{y1}, matte covers {:.1}%, head top (grid) {:?}",
                100.0 * cover,
                band.head_top
            );
            assert!(
                cover >= 0.9,
                "{at:.2} s: the matte covers {cover:.3} of the face box"
            );
            checked += 1;
        }
        assert!(checked > 0, "no face found in any sampled frame");
        let placed = matte_check(ffmpeg, &slots, Frames::Sample, size, matte).unwrap();
        eprintln!(
            "placed: size {:.0} px, baseline y {:.0}, head top y {:.0}, box {:?}",
            placed.size, placed.baseline, placed.head_top, placed.bbox
        );
    }

    /// The plan's check, every visible frame, accepts the selfie from 0.4 s
    /// (its first frames have a tree across the band, which reads busy).
    /// Prints what the check cost, the planning time a candidate adds.
    #[test]
    fn the_planner_accepts_the_selfie_on_every_frame() {
        let Some((models, clip, ffmpeg)) = matte_fixture("selfie-sky.mp4") else {
            return;
        };
        let slots = vec![Slot {
            source: clip.clone(),
            duration: 1.6,
            focus_x: Some(0.5),
            ..video_at(AssetId::new(), 0.4)
        }];
        let size = (1080, 1920);
        let matte = PersonMatte::load(&models, eidetic_ml::Fetch::CachedOnly).unwrap();
        let started = std::time::Instant::now();
        let placed = matte_check(ffmpeg, &slots, Frames::Every, size, matte).unwrap();
        let took = started.elapsed().as_secs_f64();
        let n = visible_frames(slots[0].duration);
        eprintln!(
            "every frame: {n} frames in {took:.1} s ({:.2} s a frame); head top y {:.0}",
            took / n as f64,
            placed.head_top
        );
    }

    /// A busy club shot is refused before its band is judged: under its
    /// magenta stage light the matte finds almost no one (0.06% of the
    /// frame, as rembg's own u2net pipeline gives on the same frame), so
    /// there is no head to put the text behind. Refused all the same,
    /// rather than placed over a crowd.
    #[test]
    fn a_busy_club_shot_is_refused_as_holding_no_person() {
        let Some((models, clip, ffmpeg)) = matte_fixture("club-busy.mp4") else {
            return;
        };
        let slots = fixture_slot(&clip);
        let matte = PersonMatte::load(&models, eidetic_ml::Fetch::CachedOnly).unwrap();
        let err = matte_check(ffmpeg, &slots, Frames::Sample, (1080, 1920), matte)
            .unwrap_err()
            .to_string();
        eprintln!("club-busy: {err}");
        assert!(err.contains("no person at"), "{err}");
    }

    /// The busy path with the real matte: the selfie with a 16 px
    /// checkerboard over its sky, above the head (which starts near y 804),
    /// keeps its matte and is refused as busy, the measure and the limit
    /// named.
    #[test]
    fn a_selfie_under_a_busy_backdrop_is_refused_as_busy() {
        let Some((models, selfie, ffmpeg)) = matte_fixture("selfie-sky.mp4") else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let busy = dir.path().join("selfie-busy.mp4");
        let out = Command::new(ffmpeg)
            .args(["-v", "error", "-i"])
            .arg(&selfie)
            .args([
                "-filter_complex",
                "color=c=black:s=1080x790:r=30:d=2,format=yuv420p,\
                 geq=lum='if(mod(floor(X/16)+floor(Y/16),2),235,16)':cb=128:cr=128[b];\
                 [0:v][b]overlay=0:0,format=yuv420p",
                "-t",
                "2",
                "-an",
                "-c:v",
                "libx264",
                "-crf",
                "12",
            ])
            .arg(&busy)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let slots = fixture_slot(&busy);
        let matte = PersonMatte::load(&models, eidetic_ml::Fetch::CachedOnly).unwrap();
        let err = matte_check(ffmpeg, &slots, Frames::Sample, (1080, 1920), matte)
            .unwrap_err()
            .to_string();
        eprintln!("selfie-busy: {err}");
        assert!(err.contains("the band above the head is busy"), "{err}");
        assert!(
            err.contains(&format!("the limit is {:.1}", text_behind::BUSY_LIMIT)),
            "{err}"
        );
    }

    /// The subject-pop check accepts the selfie on every visible frame of
    /// its 3 s, and prints the person's share of each frame: the measures
    /// [`subject_pop::MIN_PERSON`] and [`subject_pop::MAX_PERSON`] are set
    /// against.
    #[test]
    fn the_subject_pop_check_accepts_the_selfie_on_every_frame() {
        let Some((models, clip, ffmpeg)) = matte_fixture("selfie-sky.mp4") else {
            return;
        };
        let slots = fixture_slot(&clip);
        let matte = PersonMatte::load(&models, eidetic_ml::Fetch::CachedOnly).unwrap();
        let picks = Frames::Every.picks(slots[0].duration);
        // Every frame measured, whatever it reads, so the print is whole.
        let (_, fractions) = slot_frames(
            ffmpeg,
            &slots,
            0,
            &Input::source(&slots[0]),
            Fit::Cover,
            Look::Natural,
            (1080, 1920),
            &picks,
            matte,
            |m, _, frame| {
                m.matte(frame)
                    .map(|mask| ControlFlow::Continue(subject_pop::person_fraction(mask.as_raw())))
                    .map_err(|e| e.to_string())
            },
        )
        .unwrap();
        let low = fractions.iter().copied().fold(f64::INFINITY, f64::min);
        let high = fractions.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        eprintln!(
            "selfie-sky: person {:.1}% to {:.1}% of the frame over {} frames",
            100.0 * low,
            100.0 * high,
            fractions.len()
        );
        check_subject_pop(slots[0].duration, Frames::Every, |_| Ok(fractions)).unwrap();
    }

    /// A freeze-title's cutout over 1 s of the selfie: only the freeze frame
    /// is measured, the frames before it hold no person, and every frame
    /// from it on carries its matte.
    #[test]
    fn a_freeze_cutout_is_empty_before_its_frame_and_holds_its_matte_after() {
        let Some((models, clip, ffmpeg)) = matte_fixture("selfie-sky.mp4") else {
            return;
        };
        let (w, h) = (540, 960);
        let dir = tempfile::tempdir().unwrap();
        let seg = dir.path().join("seg_001.mp4");
        let mut cmd = Command::new(ffmpeg);
        cmd.args(["-y", "-v", "error", "-ss", "0.4", "-t", "1", "-i"])
            .arg(&clip)
            .args([
                "-vf",
                &format!(
                    "scale={w}:{h}:force_original_aspect_ratio=increase,crop={w}:{h},\
                     setsar=1,fps=30,format=yuv420p"
                ),
            ])
            .args(["-an", "-c:v", "libx264", "-crf", "12"])
            .arg(&seg);
        subprocess::run(&mut cmd, &seg, Duration::from_secs(60)).expect("ffmpeg cuts a segment");
        let matte = PersonMatte::load(&models, eidetic_ml::Fetch::CachedOnly).unwrap();
        let f = 15;
        let (_, fg, measured) = cutout(
            ffmpeg,
            &seg,
            (1.0, 1.0),
            "the freeze test",
            (w, h),
            matte,
            Some(f),
            |_, _, mask| {
                ControlFlow::Continue(
                    mask.pixels()
                        .filter(|p| p[0] >= text_behind::PERSON)
                        .count(),
                )
            },
            |m| Ok::<_, String>(m.to_vec()),
        )
        .unwrap();
        assert_eq!(measured.len(), 1, "the freeze frame alone: {measured:?}");
        assert!((measured[0].0 - 0.5).abs() < 1e-9, "{measured:?}");
        assert!(measured[0].1 > 0, "a person on the freeze frame");
        // The native VP9 decoder drops alpha; libvpx keeps it.
        let out = Command::new(ffmpeg)
            .args(["-v", "error", "-c:v", "libvpx-vp9", "-i"])
            .arg(&fg)
            .args(["-vf", "alphaextract,format=gray", "-f", "rawvideo", "-"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let px = (w * h) as usize;
        let alpha: Vec<&[u8]> = out.stdout.chunks_exact(px).collect();
        assert!(alpha.len() > f + 1, "{} frames", alpha.len());
        for (n, a) in alpha[..f].iter().enumerate() {
            let max = a.iter().copied().max().unwrap_or(0);
            assert!(
                max <= 8,
                "frame {n}, before the freeze, has alpha up to {max}"
            );
        }
        let held = alpha[f];
        let person = held.iter().filter(|&&v| v >= 128).count();
        assert!(
            person * 100 >= px,
            "the freeze frame's cutout holds {person} px"
        );
        for (n, a) in alpha.iter().enumerate().skip(f + 1) {
            let off = a
                .iter()
                .zip(held)
                .map(|(x, y)| f64::from(x.abs_diff(*y)))
                .sum::<f64>()
                / px as f64;
            assert!(
                off <= 1.0,
                "frame {n}'s alpha is {off:.2} levels off the freeze frame's"
            );
        }
    }

    /// The club shot under its magenta stage light holds almost no person
    /// pixels, so a subject-pop has no one to pop and is refused.
    #[test]
    fn the_club_shot_is_refused_by_subject_pop_as_no_person() {
        let Some((models, clip, ffmpeg)) = matte_fixture("club-busy.mp4") else {
            return;
        };
        let slots = fixture_slot(&clip);
        let matte = PersonMatte::load(&models, eidetic_ml::Fetch::CachedOnly).unwrap();
        let size = (1080, 1920);
        let err = check_subject_pop(slots[0].duration, Frames::Sample, |picks| {
            matte_fractions(
                ffmpeg,
                &slots,
                0,
                &Input::source(&slots[0]),
                Fit::Cover,
                Look::Natural,
                size,
                picks,
                matte,
            )
            .map(|(_, f)| f)
        })
        .unwrap_err()
        .to_string();
        eprintln!("club-busy: {err}");
        assert!(err.contains("no person at"), "{err}");
    }
}
