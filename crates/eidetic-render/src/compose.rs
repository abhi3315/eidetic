//! The composition writer: prepared segments laid out on a reel timeline as
//! a seek-driven HyperFrames composition (`index.html` + `assets/`).
//!
//! Every joint reproduces ffmpeg's xfade, the join the ffmpeg engine uses,
//! so both engines cut the same reel. The outgoing segment runs `extra`
//! seconds past its visible end and the incoming one starts at its reel
//! start, so the joint into segment `i` spans
//! `[start_i, start_i + segments[i-1].extra)`. One inline script with a
//! pure `renderAt(t)` draws every frame: no GSAP, no timeline, no network.
//!
//! A timeline with effect uses also gets the effect runtime (`runtime.js`),
//! each used effect's module (`effects/<id>.js`) and the bundled font
//! (`fonts/InterVariable.woff2`), all loaded by relative path. Effects draw
//! in their own layer above the stage, after the joints, from the same
//! `renderAt(t)`.
//!
//! A covering effect owns its range's panels: they sit in one group inside
//! the stage (`g<k>`), each video on its own track from its reel start
//! until the effect covers it (the last ones through the range's end and
//! the joint out of it), and the effect sets
//! their clip-path, z order and scale. The joints into and out of the range
//! act on the group as one layer. A timeline with a tail fade (`fade_out`)
//! gets a black layer between the stage and the effects layer that fades
//! in over the reel's last seconds, so the picture fades as ffmpeg's
//! `fade=t=out` fades it and overlays such as a closing title do not.
//!
//! A text-behind-subject draws inside its slot's own panel: the panel holds
//! the footage, then the effect's host (its text), then the segment's
//! cutout of the person ([`Segment::foreground`], `assets/NNN-fg.webm`) on
//! its own track with the footage's window. Joints act on the panel, so they
//! move picture, text and cutout together.
//!
//! A subject-pop draws inside its slot's panel the same way: the footage,
//! then the effect's host holding the segment's treated copy
//! ([`Under::Treated`], `assets/NNN-bg.<ext>`, blurred, grey or dimmed by
//! ffmpeg), which the effect fades in by opacity, then the cutout, both
//! clips on their own tracks with the footage's window.
//!
//! A freeze-title ends the reel inside its slot's panel the same way: its
//! segment already holds one frame from the freeze on, and its cutout is
//! blank before it and that frame's person after. Between them it draws the
//! title as a text-behind-subject draws its text, from the freeze on; above
//! the cutout a second host draws its subtitle.
//!
//! A flash joint is a cut: no overlap media. Every flash, and the one
//! marking a freeze-title's freeze, is drawn by one white layer above the
//! stage and under the tail fade, at `strength * (1 - dt/fade)` from its
//! cut until the fade ends or the shot it enters does, the formula the
//! ffmpeg engine's segment overlay uses.
//!
//! A punch-in draws nothing of its own: from the same `renderAt(t)` it
//! scales each covered slot's footage (`v<i>`) inside its panel about the
//! slot's face or the frame's centre, on the hits worked out from the
//! timeline's beats ([`Timeline::beats`], [`effects::punch_in`]). Panels,
//! their markup and the joints are untouched.
//!
//! A timeline without effects, flashes and a tail fade writes exactly what
//! it did before effects existed.

use crate::effects::{self, EffectKind, EffectUse, Role, SlotSpan};
use crate::{Error, Result, engine};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A reel as the engine composes it.
#[derive(Debug, Clone)]
pub struct Timeline {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub segments: Vec<Segment>,
    /// Effects over the segments, their ranges in 1-based segment numbers
    /// (one segment per slot).
    pub effects: Vec<EffectUse>,
    /// Seconds over which the picture fades to black at the end of the
    /// reel (0 = no fade): linearly, as ffmpeg's `fade=t=out`.
    pub fade_out: f64,
    /// The music's beat times on the reel's timeline (seconds, ascending),
    /// for effects that follow them (a punch-in); None when the reel has no
    /// beat grid.
    pub beats: Option<Vec<f64>>,
}

/// One prepared segment on a [`Timeline`]. Its reel start is the sum of the
/// `visible` seconds before it.
#[derive(Debug, Clone)]
pub struct Segment {
    /// The prepared file.
    pub path: PathBuf,
    /// Seconds on screen: alone, plus the joint into it.
    pub visible: f64,
    /// Seconds rendered past `visible`: the media the joint into the next
    /// segment consumes, or, inside a covering effect's range, the hold
    /// until the effect covers it (see [`effects::holds`]) when that is
    /// longer.
    pub extra: f64,
    /// The joint into this segment. Its length is the previous segment's
    /// `extra`; with none (the first segment, or no overlap media) it is a
    /// cut, as in the ffmpeg engine.
    pub joint: Joint,
    /// Where the subject sits across the prepared frame (0..1 of its
    /// width), for effects that place faces ([`EffectKind::places_faces`]);
    /// None = unknown.
    pub focus: Option<f64>,
    /// The cutout of the person over this segment, for an effect over it
    /// that draws one ([`EffectKind::cutout`]), and only then.
    pub foreground: Option<Foreground>,
}

/// A segment's person cutout: the segment's own frames with the matte as
/// alpha (for a freeze-title, no person before the freeze and the freeze
/// frame's matte from it on), drawn inside the segment's panel above what
/// its effect puts between it and the footage.
#[derive(Debug, Clone)]
pub struct Foreground {
    /// A VP9 WebM with alpha, as long as the segment.
    pub path: PathBuf,
    /// What the cutout sits over: a text effect's line or a treated copy.
    pub under: Under,
}

/// What a cutout sits over.
#[derive(Debug, Clone)]
pub enum Under {
    /// A text effect's line (a text-behind-subject's text, a freeze-title's
    /// title), placed from the highest head top over the frames it was
    /// measured on, for a freeze-title its freeze frame alone (y, frame
    /// pixels).
    Text { head_top: f64 },
    /// A subject-pop's treated copy of the segment: the same codec, size,
    /// frame count and colour tags, its background treated.
    Treated(PathBuf),
}

/// A joint between two segments.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Joint {
    Cut,
    /// A hard cut under a white layer that peaks at the cut, at opacity
    /// `strength`, and fades out linearly over `fade` seconds (clipped at
    /// the end of the shot it enters). No overlap media.
    Flash {
        strength: f64,
        fade: f64,
    },
    /// xfade `fade`.
    Crossfade,
    /// xfade `fadeblack`.
    DipToBlack,
    /// xfade `slideleft`.
    Slide,
    /// xfade `slideright`.
    Whip,
}

/// A flash's default peak opacity and fade (seconds), and the ranges a
/// flash may take: both engines and every caller use these.
pub const FLASH_STRENGTH: f64 = 0.6;
pub const FLASH_FADE: f64 = 0.3;
pub const FLASH_STRENGTHS: std::ops::RangeInclusive<f64> = 0.1..=1.0;
pub const FLASH_FADES: std::ops::RangeInclusive<f64> = 0.1..=0.6;

/// Why a flash of `strength` and `fade` is refused, or None when both are
/// in range.
pub fn flash_refusal(strength: f64, fade: f64) -> Option<String> {
    let out = |name: &str, v: f64, r: &std::ops::RangeInclusive<f64>| {
        (!r.contains(&v)).then(|| {
            format!(
                "a flash's {name} is {v}; it must be {} to {}",
                r.start(),
                r.end()
            )
        })
    };
    out("strength", strength, &FLASH_STRENGTHS).or_else(|| out("fade", fade, &FLASH_FADES))
}

impl Joint {
    /// The xfade transition this joint reproduces (`None` for a cut or a
    /// flash). The ffmpeg engine's join uses the same name, and `renderAt`
    /// switches on it.
    pub fn xfade_name(self) -> Option<&'static str> {
        match self {
            Joint::Cut | Joint::Flash { .. } => None,
            Joint::Crossfade => Some("fade"),
            Joint::DipToBlack => Some("fadeblack"),
            Joint::Slide => Some("slideleft"),
            Joint::Whip => Some("slideright"),
        }
    }

    /// Whether the joint is a hard cut: a cut or a flash.
    pub fn is_cut(self) -> bool {
        matches!(self, Joint::Cut | Joint::Flash { .. })
    }
}

impl Timeline {
    /// Each segment's reel start.
    fn starts(&self) -> Vec<f64> {
        self.segments
            .iter()
            .scan(0.0, |at, s| {
                let start = *at;
                *at += s.visible;
                Some(start)
            })
            .collect()
    }

    /// The reel's length.
    fn total(&self) -> f64 {
        self.segments.iter().map(|s| s.visible).sum()
    }

    /// The joints `renderAt` draws: `(segment index, xfade name, seconds)`
    /// for every non-cut joint whose outgoing segment has overlap media.
    fn joints(&self) -> Vec<(usize, &'static str, f64)> {
        (1..self.segments.len())
            .filter_map(|i| {
                let d = self.segments[i - 1].extra;
                let name = self.segments[i].joint.xfade_name()?;
                (d > 0.0).then_some((i, name, d))
            })
            .collect()
    }

    /// The flashes `renderAt` draws, as `(at, fade, strength, until)` in
    /// reel seconds: one per flash joint, at its cut and clipped at the end
    /// of the shot it enters, and one per freeze-title, at its freeze frame
    /// with the default strength and fade, lasting to the reel's end.
    fn flashes(&self) -> Vec<(f64, f64, f64, f64)> {
        let starts = self.starts();
        let mut out: Vec<(f64, f64, f64, f64)> = (1..self.segments.len())
            .filter_map(|i| match self.segments[i].joint {
                Joint::Flash { strength, fade } => Some((
                    starts[i],
                    fade,
                    strength,
                    starts[i] + self.segments[i].visible,
                )),
                _ => None,
            })
            .collect();
        for u in &self.effects {
            if let effects::Effect::FreezeTitle(p) = &u.effect {
                let i = u.first - 1;
                out.push((
                    starts[i] + self.freeze_secs(i, p),
                    FLASH_FADE,
                    FLASH_STRENGTH,
                    self.total(),
                ));
            }
        }
        out
    }

    /// Seconds into segment `i` of a freeze-title `p`'s freeze frame.
    fn freeze_secs(&self, i: usize, p: &effects::FreezeTitleParams) -> f64 {
        let f = effects::freeze_title::freeze_frame(self.segments[i].visible, p.hold, self.fps);
        f as f64 / f64::from(self.fps)
    }
}

/// Refuse what the writer cannot lay out faithfully, before anything is
/// written.
fn validate(t: &Timeline) -> Result<()> {
    let invalid = |reason: String| Err(Error::InvalidTimeline { reason });
    if t.segments.is_empty() {
        return invalid("no segments".into());
    }
    if t.width == 0 || t.height == 0 || t.fps == 0 {
        return invalid(format!(
            "{}x{} at {} fps has a zero dimension",
            t.width, t.height, t.fps
        ));
    }
    for (i, s) in t.segments.iter().enumerate() {
        let n = i + 1;
        if !(s.visible.is_finite() && s.visible > 0.0) {
            return invalid(format!("segment {n} is visible for {} s", s.visible));
        }
        if !(s.extra.is_finite() && s.extra >= 0.0) {
            return invalid(format!("segment {n} runs {} s past its end", s.extra));
        }
        if let Some(x) = s.focus
            && !(0.0..=1.0).contains(&x)
        {
            return invalid(format!("segment {n}'s focus {x} is outside 0..1"));
        }
        asset_ext(&s.path).ok_or_else(|| Error::InvalidTimeline {
            reason: format!(
                "segment {n} ({}) has no plain file extension",
                s.path.display()
            ),
        })?;
        if let Joint::Flash { strength, fade } = s.joint
            && let Some(why) = flash_refusal(strength, fade)
        {
            return invalid(format!("segment {n}'s joint: {why}"));
        }
    }
    let total = t.total();
    if !(t.fade_out.is_finite() && (0.0..=total).contains(&t.fade_out)) {
        return invalid(format!(
            "the tail fade lasts {} s; it must be 0 to the reel's {total} s",
            t.fade_out
        ));
    }
    if let Some(beats) = &t.beats
        && let Some(n) =
            (0..beats.len()).find(|&n| !beats[n].is_finite() || (n > 0 && beats[n] < beats[n - 1]))
    {
        return invalid(format!(
            "beat {} at {} s is not a finite time after the beat before it",
            n + 1,
            beats[n]
        ));
    }
    // The effects first: inside a covering range a segment's extra is its
    // hold, which only the cut rule keeps from reading as a joint's length.
    let spans: Vec<SlotSpan> = t
        .segments
        .iter()
        .enumerate()
        .map(|(i, s)| SlotSpan {
            secs: s.visible,
            cut_in: s.joint.is_cut(),
            joint: match (i, s.joint.xfade_name()) {
                (1.., Some(_)) => t.segments[i - 1].extra,
                _ => 0.0,
            },
        })
        .collect();
    effects::check(&t.effects, &spans)?;
    effects::check_beats(&t.effects, t.beats.as_deref(), &spans)?;
    for (i, _, d) in t.joints() {
        check_joint(i + 1, d, t.segments[i].visible)?;
    }
    let visible: Vec<f64> = spans.iter().map(|s| s.secs).collect();
    let holds = effects::holds(&t.effects, &visible, |last| t.segments[last].extra);
    for (k, u) in t.effects.iter().enumerate() {
        let range = u.first - 1..u.last;
        for (i, (s, &hold)) in t.segments[range.clone()]
            .iter()
            .zip(&holds[range])
            .enumerate()
        {
            // A hair of slack: holds are sums of slot lengths.
            if s.extra < hold - 1e-9 {
                return invalid(format!(
                    "segment {} runs {:.3} s past its end, but inside {} it plays until \
                     the effect covers it, {hold:.3} s on",
                    u.first + i,
                    s.extra,
                    u.name(k + 1),
                ));
            }
        }
    }
    // An effect that draws a cutout needs its segment's cutout, made for
    // it; a cutout needs such an effect over it.
    let cutouts = effects::cutout_uses(&t.effects);
    for (i, s) in t.segments.iter().enumerate() {
        let n = i + 1;
        let over = cutouts.iter().find(|&&(_, j)| j == i).map(|&(k, _)| k);
        let (fg, k) = match (&s.foreground, over) {
            (None, None) => continue,
            (Some(_), None) => {
                return invalid(format!(
                    "segment {n} has a foreground clip, but no effect that draws a cutout \
                     (text-behind-subject, subject-pop, freeze-title) is over it"
                ));
            }
            (None, Some(k)) => {
                return invalid(format!(
                    "segment {n} is under {} but has no foreground clip",
                    t.effects[k].name(k + 1)
                ));
            }
            (Some(fg), Some(k)) => (fg, k),
        };
        let name = t.effects[k].name(k + 1);
        if asset_ext(&fg.path) != Some("webm") {
            return invalid(format!(
                "segment {n}'s foreground clip ({}) is not a .webm",
                fg.path.display()
            ));
        }
        match (
            t.effects[k].effect.behind_text(),
            &t.effects[k].effect,
            &fg.under,
        ) {
            (Some((p, _)), _, &Under::Text { head_top }) => {
                if !(head_top.is_finite() && (0.0..f64::from(t.height)).contains(&head_top)) {
                    return invalid(format!(
                        "segment {n}'s head top {head_top} is outside the frame's 0..{}",
                        t.height
                    ));
                }
                if effects::text_behind::layout(&p, head_top, (t.width, t.height)).is_none() {
                    return Err(Error::InvalidEffect {
                        reason: format!(
                            "{name}: the head top at y {head_top:.0} leaves less than the {:.0} \
                             px the text needs below the safe zone's top",
                            effects::text_behind::need(&p, (t.width, t.height))
                        ),
                    });
                }
            }
            (None, effects::Effect::SubjectPop(_), Under::Treated(treated)) => {
                let ext = asset_ext(&s.path).expect("checked above");
                if asset_ext(treated) != Some(ext) {
                    return invalid(format!(
                        "segment {n}'s treated copy ({}) is not a .{ext} like its segment",
                        treated.display()
                    ));
                }
            }
            _ => {
                return invalid(format!(
                    "segment {n} is under {name}, but its foreground clip was made for another \
                     effect"
                ));
            }
        }
    }
    Ok(())
}

/// The covering uses of `t`, as `(use index, first, last)` with 0-based
/// segment indices.
fn covering(t: &Timeline) -> Vec<(usize, usize, usize)> {
    t.effects
        .iter()
        .enumerate()
        .filter(|(_, u)| u.effect.kind().role() == Role::Covering)
        .map(|(k, u)| (k, u.first - 1, u.last - 1))
        .collect()
}

/// The effect kinds `t` uses, each once, in order of first use.
fn kinds(t: &Timeline) -> Vec<EffectKind> {
    let mut kinds: Vec<EffectKind> = Vec::new();
    for u in &t.effects {
        if !kinds.contains(&u.effect.kind()) {
            kinds.push(u.effect.kind());
        }
    }
    kinds
}

/// Refuse a joint of `secs` into segment `segment` (1-based) that lasts
/// longer than the segment's `visible` seconds: it would overlap the next
/// joint, where ffmpeg nests two xfades and the panels here do not.
/// Callers can run it before any segment exists.
pub fn check_joint(segment: usize, secs: f64, visible: f64) -> Result<()> {
    if secs > visible + 1e-9 {
        return Err(Error::UnsupportedJoint {
            segment,
            reason: format!("its {secs:.3} s transition outlasts the {visible:.3} s it enters"),
        });
    }
    Ok(())
}

/// A segment's extension, if it is 1–8 ASCII letters or digits: asset
/// names are generated from it, so nothing in the HTML needs escaping.
fn asset_ext(path: &Path) -> Option<&str> {
    let ext = path.extension()?.to_str()?;
    (1..=8)
        .contains(&ext.len())
        .then_some(ext)
        .filter(|e| e.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// Seconds as ffmpeg's joins get them: three decimals, trailing zeros
/// dropped.
fn secs(x: f64) -> String {
    let s = format!("{x:.3}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s == "-0" { "0".into() } else { s.into() }
}

/// Write the composition for `t` into `dir`: the segments as
/// `assets/NNN.<ext>` (hard-linked, or copied across filesystems),
/// `index.html`, and, when `t` has effects, `runtime.js`, one
/// `effects/<id>.js` per effect used and `fonts/InterVariable.woff2`.
/// Returns notes on what the effects could not do as asked (a face a
/// shape-split could not keep inside its shape).
pub fn write(t: &Timeline, dir: &Path) -> Result<Vec<String>> {
    validate(t)?;
    let assets = dir.join("assets");
    std::fs::create_dir_all(&assets).map_err(io_at(&assets))?;
    if !t.effects.is_empty() {
        let put = |rel: &str, bytes: &[u8]| -> Result<()> {
            let path = dir.join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(io_at(parent))?;
            }
            std::fs::write(&path, bytes).map_err(io_at(&path))
        };
        put("runtime.js", effects::RUNTIME.as_bytes())?;
        put(FONT_PATH, effects::FONT)?;
        for kind in kinds(t) {
            put(
                &format!("effects/{}.js", kind.id()),
                kind.module().as_bytes(),
            )?;
        }
    }
    let link = |from: &Path, name: &str| -> Result<()> {
        let dest = assets.join(name);
        std::fs::hard_link(from, &dest)
            .or_else(|_| std::fs::copy(from, &dest).map(drop))
            .map_err(io_at(from))
    };
    let mut names = Vec::with_capacity(t.segments.len());
    for (i, s) in t.segments.iter().enumerate() {
        let ext = asset_ext(&s.path).expect("validated above");
        let name = format!("{i:03}.{ext}");
        link(&s.path, &name)?;
        if let Some(fg) = &s.foreground {
            link(&fg.path, &foreground_name(i))?;
            if let Under::Treated(treated) = &fg.under {
                link(treated, &treated_name(i, ext))?;
            }
        }
        names.push(name);
    }
    let html = dir.join("index.html");
    let (page, notes) = index_html(t, &names);
    std::fs::write(&html, page).map_err(io_at(&html))?;
    Ok(notes)
}

/// Render `t` to `output` with the engine installed in `engine_dir`,
/// composing in a `comp-*` dir under `work_root`. The dir is removed when
/// the render succeeds or the composition cannot be written; when the
/// engine itself fails it is kept and named in [`Error::Render`]. Returns
/// [`write`]'s notes.
pub fn render(
    t: &Timeline,
    engine_dir: &Path,
    work_root: &Path,
    output: &Path,
    deadline: Duration,
) -> Result<Vec<String>> {
    validate(t)?;
    engine::require_installed(engine_dir)?;
    let work_root = std::path::absolute(work_root).map_err(io_at(work_root))?;
    std::fs::create_dir_all(&work_root).map_err(io_at(&work_root))?;
    let dir = tempfile::Builder::new()
        .prefix("comp-")
        .tempdir_in(&work_root)
        .map_err(io_at(&work_root))?;
    let notes = write(t, dir.path())?;
    engine::run_render(engine_dir, dir.path(), output, deadline).map_err(|e| Error::Render {
        composition: dir.keep(),
        source: Box::new(e),
    })?;
    Ok(notes)
}

/// Where a composition with effects keeps the bundled font.
const FONT_PATH: &str = "fonts/InterVariable.woff2";

/// The asset name of segment `i`'s foreground clip.
fn foreground_name(i: usize) -> String {
    format!("{i:03}-fg.webm")
}

/// The asset name of segment `i`'s treated copy, `ext` being the segment's.
fn treated_name(i: usize, ext: &str) -> String {
    format!("{i:03}-bg.{ext}")
}

// Tracks: videos that overlap in time sit on different tracks. Plain panels
// alternate on 0 and 1, a covering range's panels take 2..22 (one each),
// and the clips inside a cutout effect's panel alternate on their own pair,
// so two neighbouring panels' clips never share a track either.
/// The first of the cutouts' two tracks.
const CUTOUT_TRACK: usize = 22;
/// The first of the treated copies' two tracks.
const TREATED_TRACK: usize = 24;

/// What a composition with effects adds to the page: the `@font-face`
/// rule, the effects layer (outside `#stage`, so the dip's filter never
/// reaches it) holding one host per use, the scripts to load before the
/// inline one, and the inline script's `FX` (the uses) and `FXS` (the
/// mounted effects). Without effects everything is empty but `FXS`.
/// `groups` holds, per covering use, what its group draws above its panels
/// (a shape-split's strokes); `inside`, per segment under a cutout effect,
/// what sits inside the segment's panel between the footage and the cutout
/// (the effect's host: a text-behind-subject's or a freeze-title's text, a
/// subject-pop's treated copy) and what sits above the cutout (a
/// freeze-title's subtitle); `notes` what the effects could not do.
struct EffectParts {
    style: String,
    layer: String,
    scripts: String,
    uses: String,
    groups: Vec<(usize, String)>,
    inside: Vec<(usize, String, String)>,
    notes: Vec<String>,
}

fn effect_parts(t: &Timeline) -> EffectParts {
    if t.effects.is_empty() {
        return EffectParts {
            style: String::new(),
            layer: String::new(),
            scripts: String::new(),
            uses: "const FXS=[];".into(),
            groups: Vec::new(),
            inside: Vec::new(),
            notes: Vec::new(),
        };
    }
    let starts = t.starts();
    let safe = effects::safe_zone(t.width, t.height);
    let mut groups = Vec::new();
    let mut inside = Vec::new();
    let mut notes = Vec::new();
    let uses: Vec<serde_json::Value> = t
        .effects
        .iter()
        .enumerate()
        .map(|(k, u)| {
            let last = &t.segments[u.last - 1];
            let mut v = serde_json::json!({
                "id": u.effect.kind().id(),
                "start": starts[u.first - 1],
                "end": starts[u.last - 1] + last.visible,
                "panels": (u.first - 1..u.last).map(|i| format!("p{i}")).collect::<Vec<_>>(),
                "params": u.effect.params_json(),
                "seed": u.seed,
                "width": t.width,
                "height": t.height,
                "safe": safe,
            });
            match &u.effect {
                effects::Effect::Title(_) => {}
                effects::Effect::ShapeSplit(p) => {
                    let (extra, markup) = shape_split_parts(t, &starts, k, u, p, &mut notes);
                    for (key, value) in extra {
                        v[key] = value;
                    }
                    groups.push((k, markup));
                }
                effects::Effect::TextBehindSubject(p) => {
                    let i = u.first - 1;
                    let s = &t.segments[i];
                    let m = effects::text_behind::motion(
                        s.visible,
                        p.letters().len(),
                        p.kicker.is_some(),
                    );
                    let (extra, markup) = text_behind_parts(t, k, p, s, m);
                    for (key, value) in extra {
                        v[key] = value;
                    }
                    inside.push((i, markup, String::new()));
                }
                effects::Effect::SubjectPop(_) => {
                    let i = u.first - 1;
                    v["fade_at"] = serde_json::json!(effects::subject_pop::FADE_AT);
                    v["fade_secs"] = serde_json::json!(effects::subject_pop::FADE_SECS);
                    let host = subject_pop_host(k, i, starts[i], &t.segments[i]);
                    inside.push((i, host, String::new()));
                }
                effects::Effect::FreezeTitle(p) => {
                    let i = u.first - 1;
                    let (extra, under, over) = freeze_title_parts(t, &starts, k, i, p);
                    for (key, value) in extra {
                        v[key] = value;
                    }
                    inside.push((i, under, over));
                }
                effects::Effect::PunchIn(p) => {
                    v["slots"] = punch_in_slots(t, &starts, k, u, p, &mut notes);
                }
            }
            v
        })
        .collect();
    // A cutout effect's host is inside its slot's panel instead.
    let hosts: String = (0..t.effects.len())
        .filter(|&k| !t.effects[k].effect.kind().cutout())
        .map(|k| format!(r#"<div id="fx{k}" class="fx"></div>"#))
        .collect();
    let behind_style = if t.effects.iter().any(|u| u.effect.behind_text().is_some()) {
        r#"
.tbs text{font-family:"Eidetic Inter";font-synthesis:none;font-kerning:none;font-feature-settings:"kern" 0}.tbs .t{font-weight:900;font-variation-settings:"wght" 900,"opsz" 32}.tbs .k{font-weight:400;font-variation-settings:"wght" 400,"opsz" 14}"#
    } else {
        ""
    };
    let scripts: String = kinds(t)
        .iter()
        .map(|k| format!("<script src=\"effects/{}.js\"></script>\n", k.id()))
        .collect();
    EffectParts {
        style: format!(
            r#"
@font-face{{font-family:"Eidetic Inter";src:url("{FONT_PATH}") format("woff2");font-weight:100 900;font-style:normal;font-display:block}}{behind_style}"#
        ),
        layer: format!(
            "<div id=\"effects\" style=\"position:absolute;inset:0;z-index:{};pointer-events:none\">{hosts}</div>\n",
            t.segments.len() + 1
        ),
        scripts: format!("<script src=\"runtime.js\"></script>\n{scripts}"),
        uses: format!(
            "const FX={};\nconst FXS=FX.map((u,k)=>EideticFX.mount(u,document.getElementById('fx'+k)));",
            script_safe(&serde_json::Value::Array(uses).to_string())
        ),
        groups,
        inside,
        notes,
    }
}

/// What a punch-in use `k` adds to its `FX` entry: per covered segment its
/// panel and footage ids, the zoom's origin (percent of the frame: the face
/// at shape-split's face height, else the centre), its hits and their moves
/// ([`effects::punch_in`]), and the window its footage plays in. Slots
/// without a hit become a note.
fn punch_in_slots(
    t: &Timeline,
    starts: &[f64],
    k: usize,
    u: &EffectUse,
    p: &effects::PunchInParams,
    notes: &mut Vec<String>,
) -> serde_json::Value {
    use effects::{punch_in, shape_split::FACE_Y};
    let beats = t.beats.as_deref().expect("validated: a punch-in has beats");
    let mut silent = Vec::new();
    let slots: Vec<serde_json::Value> = (u.first - 1..u.last)
        .map(|i| {
            let s = &t.segments[i];
            let hits = punch_in::hits(beats, starts[i], s.visible, p.every);
            if hits.is_empty() {
                silent.push((i + 1).to_string());
            }
            let moves = punch_in::moves(p, &hits, starts[i] + s.visible);
            let origin = s.focus.map_or([50.0, 50.0], |x| [x * 100.0, FACE_Y]);
            serde_json::json!({
                "panel": format!("p{i}"),
                "video": format!("v{i}"),
                "origin": origin,
                "hits": hits,
                "moves": moves,
                "start": starts[i],
                "until": starts[i] + s.visible + s.extra,
            })
        })
        .collect();
    if !silent.is_empty() {
        notes.push(format!(
            "{}: slot(s) {} get no hit (no beat for it after the cut and before the slot's last \
             {} s), so they play without a zoom",
            u.name(k + 1),
            silent.join(", "),
            punch_in::END_MARGIN
        ));
    }
    serde_json::Value::Array(slots)
}

/// The host of a subject-pop use `k` over segment `i`, which starts at
/// `start`: a layer the effect fades in by opacity, holding the segment's
/// treated copy on its own track with the footage's window. The opacity is
/// the host's, not the clip's, so it never meets the engine's own handling
/// of clip elements.
fn subject_pop_host(k: usize, i: usize, start: f64, segment: &Segment) -> String {
    let ext = asset_ext(&segment.path).expect("validated: a plain extension");
    format!(
        r#"<div id="fx{k}" class="fx sp" style="position:absolute;inset:0;opacity:0"><video id="b{i}" class="clip" src="assets/{bg}" muted playsinline data-start="{start}" data-duration="{len}" data-track-index="{track}"></video></div>"#,
        bg = treated_name(i, ext),
        start = secs(start),
        len = secs(segment.visible + segment.extra),
        track = TREATED_TRACK + i % 2,
    )
}

/// What a text-behind-subject use `k` over `segment` adds to its `FX`
/// entry (the letter and kicker ids and characters, the scrim, the rise,
/// the motion `m` and the placement) and its host's markup: a scrim and one
/// empty SVG `<text>` per letter at the place [`effects::text_behind::layout`]
/// gives it. The letters' characters reach the page only through the entry.
/// A freeze-title draws its title with the same parts.
fn text_behind_parts(
    t: &Timeline,
    k: usize,
    p: &effects::TextBehindParams,
    segment: &Segment,
    m: effects::text_behind::Motion,
) -> (Vec<(&'static str, serde_json::Value)>, String) {
    use effects::text_behind;
    let (w, h) = (t.width, t.height);
    let Some(Foreground {
        under: Under::Text { head_top },
        ..
    }) = segment.foreground
    else {
        unreachable!("validated: a text-behind segment has a cutout over its text")
    };
    let pl = text_behind::layout(p, head_top, (w, h)).expect("validated: the text has room");
    let s = (f64::from(w) / 1080.0).min(f64::from(h) / 1920.0);
    let colour = &p.colour;
    let mut svg = String::new();
    let mut ids = Vec::new();
    for (n, (_, x)) in pl.letters.iter().enumerate() {
        let id = format!("fx{k}l{n}");
        write!(
            svg,
            r#"<text id="{id}" class="t" x="{x:.2}" y="{y:.2}" font-size="{size:.2}" fill="{colour}" opacity="0"></text>"#,
            y = pl.baseline,
            size = pl.size,
        )
        .expect("writing to a String");
        ids.push(id);
    }
    let mut kids = Vec::new();
    if let Some(line) = &pl.kicker {
        for (n, (_, x)) in line.letters.iter().enumerate() {
            let id = format!("fx{k}k{n}");
            write!(
                svg,
                r#"<text id="{id}" class="k" x="{x:.2}" y="{y:.2}" font-size="{size:.2}" fill="{colour}" opacity="0"></text>"#,
                y = line.baseline,
                size = line.size,
            )
            .expect("writing to a String");
            kids.push(id);
        }
    }
    // A light scrim from the frame's top to the baseline, for contrast on
    // bright sky; the cutout above it keeps the person undarkened.
    let markup = format!(
        r#"<div id="fx{k}" class="fx tbs" style="position:absolute;inset:0;visibility:hidden"><div id="fx{k}s" style="position:absolute;left:0;top:0;width:{w}px;height:{scrim:.0}px;opacity:0;background:linear-gradient(180deg,rgba(0,0,0,0.28) 0%,rgba(0,0,0,0) 100%)"></div><svg viewBox="0 0 {w} {h}" width="{w}" height="{h}" style="position:absolute;left:0;top:0;overflow:visible">{svg}</svg></div>"#,
        scrim = pl.baseline.ceil(),
    );
    let chars =
        |line: &[(char, f64)]| -> Vec<String> { line.iter().map(|(c, _)| c.to_string()).collect() };
    let extra = vec![
        ("letters", serde_json::json!(ids)),
        ("chars", serde_json::json!(chars(&pl.letters))),
        ("kletters", serde_json::json!(kids)),
        (
            "kchars",
            serde_json::json!(
                pl.kicker
                    .as_ref()
                    .map(|l| chars(&l.letters))
                    .unwrap_or_default()
            ),
        ),
        ("scrim", serde_json::json!(format!("fx{k}s"))),
        ("rise", serde_json::json!(260.0 * s)),
        ("motion", serde_json::json!(m)),
        ("size", serde_json::json!(pl.size)),
        ("baseline", serde_json::json!(pl.baseline)),
        ("box", serde_json::json!(pl.bbox)),
    ];
    (extra, markup)
}

/// What a freeze-title use `k` over segment `i` adds to its `FX` entry and
/// the markup either side of the segment's cutout. Under it, the title as a
/// text-behind-subject draws its text ([`text_behind_parts`]), its motion
/// played from the freeze frame over the seconds left in the slot; over it,
/// the subtitle host `fx<k>o`: a soft bottom scrim (`fx<k>b`) and one empty
/// SVG `<text>` per subtitle letter on the line
/// [`effects::freeze_title::subtitle_line`] gives. The entry adds the
/// freeze's reel time, the subtitle host, its scrim, and the subtitle's
/// letter ids and characters.
fn freeze_title_parts(
    t: &Timeline,
    starts: &[f64],
    k: usize,
    i: usize,
    p: &effects::FreezeTitleParams,
) -> (Vec<(&'static str, serde_json::Value)>, String, String) {
    use effects::{freeze_title, text_behind};
    let (w, h) = (t.width, t.height);
    let segment = &t.segments[i];
    let behind = p.text_behind();
    let held = t.freeze_secs(i, p);
    let line = freeze_title::subtitle_line(p, (w, h));
    let m = text_behind::motion(
        segment.visible - held,
        behind.letters().len(),
        line.is_some(),
    );
    let (mut extra, under) = text_behind_parts(t, k, &behind, segment, m);
    let mut svg = String::new();
    let mut ids = Vec::new();
    let mut chars = Vec::new();
    // A soft dark band behind the subtitle, a line's height either side of
    // it, for legibility on bright ground.
    let mut band = (0.0, 0.0);
    if let Some(line) = &line {
        band = (
            line.baseline - (1.0 + crate::inter_metrics::cap_height()) * line.size,
            line.baseline + line.size,
        );
        for (n, (c, x)) in line.letters.iter().enumerate() {
            let id = format!("fx{k}u{n}");
            write!(
                svg,
                r#"<text id="{id}" class="k" x="{x:.2}" y="{y:.2}" font-size="{size:.2}" fill="{accent}" opacity="0"></text>"#,
                y = line.baseline,
                size = line.size,
                accent = p.accent,
            )
            .expect("writing to a String");
            ids.push(id);
            chars.push(c.to_string());
        }
    }
    let over = format!(
        r#"<div id="fx{k}o" class="fx tbs" style="position:absolute;inset:0;visibility:hidden"><div id="fx{k}b" style="position:absolute;left:0;top:{y:.0}px;width:{w}px;height:{tall:.0}px;opacity:0;background:linear-gradient(180deg,rgba(0,0,0,0) 0%,rgba(0,0,0,0.35) 50%,rgba(0,0,0,0) 100%)"></div><svg viewBox="0 0 {w} {h}" width="{w}" height="{h}" style="position:absolute;left:0;top:0;overflow:visible">{svg}</svg></div>"#,
        y = band.0.floor(),
        tall = (band.1 - band.0.floor()).ceil(),
    );
    extra.extend([
        ("freeze", serde_json::json!(starts[i] + held)),
        ("over", serde_json::json!(format!("fx{k}o"))),
        (
            "shade",
            if line.is_some() {
                serde_json::json!(format!("fx{k}b"))
            } else {
                serde_json::Value::Null
            },
        ),
        ("sletters", serde_json::json!(ids)),
        ("schars", serde_json::json!(chars)),
    ]);
    (extra, under, over)
}

/// What a shape-split use `k` adds to its `FX` entry (the base panel, its
/// openings, the stroke layer and when the group's last panel ends) and
/// the stroke layer's markup for its group. Faces it cannot keep inside
/// their shapes become `notes`.
fn shape_split_parts(
    t: &Timeline,
    starts: &[f64],
    k: usize,
    u: &EffectUse,
    p: &effects::ShapeSplitParams,
    notes: &mut Vec<String>,
) -> (Vec<(&'static str, serde_json::Value)>, String) {
    use effects::shape_split::{self, Clip, Shape};
    let range = u.first - 1..u.last;
    let segs = &t.segments[range.clone()];
    let points: Vec<Option<shape_split::Pt>> = segs
        .iter()
        .map(|s| s.focus.map(|x| [x * 100.0, shape_split::FACE_Y]))
        .collect();
    let visible: Vec<f64> = segs.iter().map(|s| s.visible).collect();
    let layout = shape_split::layout(
        p,
        u.seed,
        &starts[range.clone()],
        &visible,
        &points,
        (t.width, t.height),
    );
    for &m in &layout.unplaced {
        let o = layout
            .openings
            .iter()
            .find(|o| o.member == m)
            .expect("unplaced members open");
        notes.push(format!(
            "{}: slot {}'s face (frame x {:.2}) is not inside its {}: no arrangement of its \
             group keeps every face in, so it may be covered by a later shape",
            u.name(k + 1),
            u.first + m,
            points[m].map_or(0.0, |q| q[0] / 100.0),
            o.shape.id()
        ));
    }
    let (w, h) = (t.width, t.height);
    let width = shape_split::STROKE_PX * (f64::from(w) / 1080.0).min(f64::from(h) / 1920.0);
    let colour = &p.stroke_colour;
    let mut svg = String::new();
    let mut line = 0;
    let openings: Vec<serde_json::Value> = layout
        .openings
        .iter()
        .map(|o| {
            let i = u.first - 1 + o.member;
            let mut strokes = Vec::new();
            if p.stroke {
                for &[x1, y1, x2, y2] in &o.strokes {
                    let id = format!("g{k}s{line}");
                    line += 1;
                    let len = (x2 - x1).hypot(y2 - y1);
                    write!(
                        svg,
                        r#"<line id="{id}" x1="{x1:.2}" y1="{y1:.2}" x2="{x2:.2}" y2="{y2:.2}" stroke="{colour}" stroke-width="{width:.2}" stroke-linecap="round" stroke-dasharray="{len:.2}" stroke-dashoffset="{len:.2}" opacity="0"/>"#
                    )
                    .expect("writing to a String");
                    strokes.push(serde_json::json!({"id": id, "len": (len * 100.0).round() / 100.0}));
                }
            }
            let mut v = serde_json::json!({
                "panel": format!("p{i}"),
                "video": format!("v{i}"),
                "z": o.member + 1,
                "shape": o.shape.id(),
                "at": o.at,
                "secs": o.secs,
                "ease": if o.shape == Shape::Iris { "expoInOut" } else { "expoOut" },
                "strokes": strokes,
                "stroke_fade": [o.stroke_fade.0, o.stroke_fade.1],
                "ring": null,
            });
            match &o.clip {
                Clip::Polygon { from, to } => {
                    v["from"] = serde_json::json!(from);
                    v["to"] = serde_json::json!(to);
                }
                Clip::Circle { centre, radius } => {
                    v["circle"] = serde_json::json!({"x": centre[0], "y": centre[1], "r": radius});
                    if p.stroke {
                        let id = format!("g{k}r{}", o.member);
                        let (cx, cy) = (centre[0] * f64::from(w) / 100.0, centre[1] * f64::from(h) / 100.0);
                        write!(
                            svg,
                            r#"<circle id="{id}" cx="{cx:.2}" cy="{cy:.2}" r="0" fill="none" stroke="{colour}" stroke-width="{width:.2}" opacity="0"/>"#
                        )
                        .expect("writing to a String");
                        v["ring"] = serde_json::json!(id);
                    }
                }
            }
            v
        })
        .collect();
    let until = range
        .clone()
        .map(|i| starts[i] + t.segments[i].visible + t.segments[i].extra)
        .fold(0.0, f64::max);
    let markup = if p.stroke {
        format!(
            r#"<svg id="g{k}s" viewBox="0 0 {w} {h}" width="{w}" height="{h}" style="position:absolute;left:0;top:0;z-index:20;overflow:visible;visibility:hidden">{svg}</svg>"#
        )
    } else {
        String::new()
    };
    let extra = vec![
        ("base", serde_json::json!(format!("p{}", u.first - 1))),
        ("until", serde_json::json!(until)),
        (
            "svg",
            if p.stroke {
                serde_json::json!(format!("g{k}s"))
            } else {
                serde_json::Value::Null
            },
        ),
        ("openings", serde_json::Value::Array(openings)),
    ];
    (extra, markup)
}

/// JSON that cannot end the `<script>` it sits in or open markup there:
/// `<`, `>` and `&` as `\u` escapes, and the two line separators JavaScript
/// once refused in string literals. The value is unchanged.
fn script_safe(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    for c in json.chars() {
        match c {
            '<' | '>' | '&' | '\u{2028}' | '\u{2029}' => {
                write!(out, "\\u{:04x}", c as u32).expect("writing to a String")
            }
            c => out.push(c),
        }
    }
    out
}

/// The page: a black root the size of the reel, one panel per segment
/// stacked in order (a covering use's panels inside its group), the tail
/// fade's layer when there is one, the effects layer and its scripts when
/// there are effects, and the script that places them. The effect hosts
/// exist before any script runs, and `FX`/`FXS` are defined before the
/// first `renderAt`, which draws the effects last. Returns the effects'
/// notes with the page.
fn index_html(t: &Timeline, names: &[String]) -> (String, Vec<String>) {
    let (w, h, fps) = (t.width, t.height, t.fps);
    let n = t.segments.len();
    let starts = t.starts();
    let fx = effect_parts(t);
    let cover = covering(t);
    let mut panels = String::new();
    let mut windows = Vec::with_capacity(n);
    for (i, (s, name)) in t.segments.iter().zip(names).enumerate() {
        let (start, len) = (starts[i], s.visible + s.extra);
        windows.push(format!("[{},{}]", secs(start), secs(start + len)));
        let group = cover.iter().find(|&&(_, a, b)| (a..=b).contains(&i));
        if let Some(&(k, a, _)) = group
            && i == a
        {
            writeln!(
                panels,
                r#"  <div id="g{k}" class="group" style="position:absolute;inset:0;z-index:{z}">"#,
                z = i + 1
            )
            .expect("writing to a String");
        }
        // A covering range's panels all overlap until it ends, so each gets
        // its own track (see CUTOUT_TRACK for the layout).
        let track = match group {
            Some(_) => 2 + i % 20,
            None => i % 2,
        };
        // Under a cutout effect the panel stacks, in paint order, the
        // footage, the effect's host (a text-behind-subject's or a
        // freeze-title's text, a subject-pop's treated copy), the cutout of
        // the person, which plays on its own track exactly as long as the
        // footage, and what the effect draws over the person (a
        // freeze-title's subtitle).
        let behind = match fx.inside.iter().find(|(j, ..)| *j == i) {
            Some((_, host, over)) => format!(
                r#"{host}<video id="f{i}" class="clip" src="assets/{fg}" muted playsinline data-start="{start}" data-duration="{len}" data-track-index="{track}"></video>{over}"#,
                fg = foreground_name(i),
                start = secs(start),
                len = secs(len),
                track = CUTOUT_TRACK + i % 2,
            ),
            None => String::new(),
        };
        writeln!(
            panels,
            r#"  <div id="p{i}" class="panel" style="z-index:{z};opacity:0"><video id="v{i}" class="clip" src="assets/{name}" muted playsinline data-start="{start}" data-duration="{len}" data-track-index="{track}"></video>{behind}</div>"#,
            z = i + 1,
            start = secs(start),
            len = secs(len),
        )
        .expect("writing to a String");
        if let Some(&(k, _, b)) = group
            && i == b
        {
            let above = fx
                .groups
                .iter()
                .find(|(g, _)| *g == k)
                .map_or("", |(_, m)| m.as_str());
            if !above.is_empty() {
                writeln!(panels, "  {above}").expect("writing to a String");
            }
            panels.push_str("  </div>\n");
        }
    }
    // The script's layer per segment: its group for a covering range's
    // panels, so the joints into and out of the range move the range as
    // one picture. Without covering uses the script is unchanged.
    let (mut defs, reset, layer) = if cover.is_empty() {
        (String::new(), String::new(), "panel")
    } else {
        let ids: Vec<String> = cover.iter().map(|(k, ..)| format!("'g{k}'")).collect();
        let layers: Vec<String> = (0..n)
            .map(|i| {
                cover
                    .iter()
                    .position(|&(_, a, b)| (a..=b).contains(&i))
                    .map_or(format!("panel[{i}]"), |g| format!("G[{g}]"))
            })
            .collect();
        (
            format!(
                "\nconst G=[{}].map(id=>document.getElementById(id)), L=[{}];",
                ids.join(","),
                layers.join(",")
            ),
            "\n  G.forEach(g=>{g.style.opacity='1';g.style.transform='none';});".to_string(),
            "L",
        )
    };
    let tail = if t.fade_out > 0.0 {
        defs.push_str("\nconst tail=document.getElementById('tail');");
        // ffmpeg's `fade=t=out` over the reel's last `fade_out` seconds.
        let (from, d) = (secs(t.total() - t.fade_out), secs(t.fade_out));
        format!("\n  tail.style.opacity=String(Math.min(1,Math.max(0,(t-{from})/{d})));")
    } else {
        String::new()
    };
    // Flashes: one white layer above every panel, below the tail fade (as
    // ffmpeg's segment flash sits under its tail fade), its opacity the
    // strongest flash in progress: `strength * (1 - dt/fade)`, in
    // microseconds like the joints, until the shot it enters ends. Times
    // are written in full, so a flash on a frame's time lands on it.
    let flashes = t.flashes();
    let (flash_layer, flash_list) = if flashes.is_empty() {
        (String::new(), String::new())
    } else {
        defs.push_str("\nconst flash=document.getElementById('flash');");
        let list: Vec<String> = flashes
            .iter()
            .map(|&(at, d, s, until)| format!("{{at:{at},d:{d},s:{s},u:{until}}}"))
            .collect();
        (
            format!(
                "<div id=\"flash\" style=\"position:absolute;inset:0;z-index:{};background:#fff;opacity:0;pointer-events:none\"></div>\n",
                n + 1
            ),
            format!("\nconst F=[{}];", list.join(",")),
        )
    };
    let flash = if flashes.is_empty() {
        String::new()
    } else {
        "\n  let white=0;\n  for(const f of F){\n    const dt=us(t)-us(f.at), du=us(f.d);\n    if(dt<0||dt>=du||us(t)>=us(f.u))continue;\n    white=Math.max(white,f.s*(1-dt/du));\n  }\n  flash.style.opacity=String(white);".to_string()
    };
    let tail_layer = if t.fade_out > 0.0 {
        // Above every panel and below the effects layer (same z, earlier
        // in the page), so overlays keep their strength through the fade.
        format!(
            "<div id=\"tail\" style=\"position:absolute;inset:0;z-index:{};background:#000;opacity:0;pointer-events:none\"></div>\n",
            n + 1
        )
    } else {
        String::new()
    };
    let joints: Vec<String> = t
        .joints()
        .into_iter()
        .map(|(i, name, d)| {
            format!(
                r#"{{i:{i},k:"{name}",at:{},d:{}}}"#,
                secs(starts[i]),
                secs(d)
            )
        })
        .collect();
    let script = SCRIPT
        .replace("WIDTH", &w.to_string())
        .replace("@DEFS@", &defs)
        .replace("@RESET@", &reset)
        .replace("@LAYER@", layer)
        .replace("@FLASH@", &flash)
        .replace("@TAIL@", &tail);
    let page = format!(
        r#"<!doctype html>
<html><head><meta charset="utf-8">
<style>html,body{{margin:0;background:#000}}#root{{width:{w}px;height:{h}px;position:relative;overflow:hidden;background:#000}}
#stage,.panel{{position:absolute;inset:0}}#stage{{background:#000}}.panel video{{position:absolute;inset:0;width:{w}px;height:{h}px;object-fit:fill}}{fx_style}</style></head>
<body>
<div id="root" data-composition-id="root" data-start="0" data-duration="{total}" data-width="{w}" data-height="{h}" data-fps="{fps}" data-no-timeline>
<svg width="0" height="0" style="position:absolute"><filter id="lift" color-interpolation-filters="sRGB"><feComponentTransfer><feFuncR type="linear" slope="1" intercept="0"/><feFuncG type="linear" slope="1" intercept="0"/><feFuncB type="linear" slope="1" intercept="0"/></feComponentTransfer></filter></svg>
<div id="stage">
{panels}</div>
{flash_layer}{tail_layer}{fx_layer}{fx_scripts}<script>
{script}
const S=[{windows}];
const J=[{joints}];{flash_list}
{fx_uses}
window.addEventListener('hf-seek', e => renderAt(e.detail.time));
renderAt(0);
</script>
</div></body></html>
"#,
        total = secs(t.total()),
        windows = windows.join(","),
        joints = joints.join(","),
        fx_style = fx.style,
        fx_layer = fx.layer,
        fx_scripts = fx.scripts,
        fx_uses = fx.uses,
    );
    (page, fx.notes)
}

/// `renderAt(t)`: every panel is shown only inside its window
/// `S[i] = [start, start + visible + extra)`, then each joint in progress
/// applies libavfilter/vf_xfade.c's own per-pixel rule. There `progress`
/// runs 1 → 0 across the joint (`P` here), `a` is the outgoing frame and
/// `b` the incoming one, and `mix(a, b, m) = a*m + b*(1-m)`:
///
/// - `fade`: `mix(a, b, P)`: the incoming panel at opacity `1-P`.
/// - `fadeblack` (phase 0.2): `mix(mix(a, black, ss(0.8, 1, P)),
///   mix(black, b, ss(0.2, 1, P)), P)`, i.e. weight `wa` on `a`, `wb` on
///   `b`, the rest black. Its black is luma 0, not limited range's 16, so
///   the black share also pulls every RGB channel down by
///   `16/219 * (1 - wa - wb)`, clipped at 0: the `lift` filter's intercept.
///   The stage it filters is opaque black, so the filter sees the panels
///   already composited over black at alpha 1; over a transparent stage it
///   would act on un-premultiplied colour and subtract only `(wa+wb)` of
///   the lift.
/// - `slideleft`: `z = (int)(-P * W)`; pixel `x` is `b[x+z]` while that is
///   on screen, else `a[x+z+W]`.
/// - `slideright`: `z = (int)(P * W)`; pixel `x` is `b[x+z]` while
///   `x+z < W`, else `a[x+z-W]`.
///
/// `P` is computed as xfade computes it, from the joint's own offset (not
/// the first frame at or after it), in float32 from microsecond timestamps
/// (its AV_TIME_BASE pts), so for a frame at the same time `z` lands on the
/// same pixel even where a double would round the other way.
///
/// A covering range's joints act on its group (`G`, through the layer per
/// segment `L`), reset like the panels on every frame. The flash layer
/// takes the strongest flash in progress (`F`), and the tail fade's black
/// layer goes from transparent to opaque over the reel's last seconds.
/// Last, every mounted effect draws itself at `t` (`FXS`).
///
/// `@DEFS@`, `@RESET@`, `@LAYER@`, `@FLASH@` and `@TAIL@` are filled in
/// per page: `panel` and nothing else for a timeline without covering
/// uses, flashes or a tail fade.
const SCRIPT: &str = r#"const W=WIDTH, LIFT=16/219;
const panel=[...document.querySelectorAll('.panel')];
const funcs=[...document.querySelectorAll('#lift feComponentTransfer > *')];
const stage=document.getElementById('stage');@DEFS@
const f32=Math.fround, us=x=>Math.round(x*1e6);
const ss=(e0,e1,x)=>{const k=Math.min(1,Math.max(0,(x-e0)/(e1-e0)));return k*k*(3-2*k);};
function renderAt(t){
  let lift=0;
  S.forEach(([a,b],i)=>{panel[i].style.opacity=(a<=t&&t<b)?'1':'0';panel[i].style.transform='none';});@RESET@
  for(const j of J){
    const dt=us(t)-us(j.at), du=us(j.d);
    if(dt<0||dt>=du)continue;
    const P=f32(1-f32(f32(dt)/f32(du))), a=@LAYER@[j.i-1], b=@LAYER@[j.i];
    if(j.k==='fade'){
      b.style.opacity=String(1-P);
    }else if(j.k==='fadeblack'){
      const wa=ss(0.8,1,P)*P, wb=(1-ss(0.2,1,P))*(1-P);
      b.style.opacity=String(wb);
      a.style.opacity=String(wb<1?wa/(1-wb):0);
      lift=Math.max(lift,(1-wa-wb)*LIFT);
    }else if(j.k==='slideleft'){
      const z=Math.trunc(f32(P*W));
      b.style.transform=`translateX(${z}px)`;
      a.style.transform=`translateX(${z-W}px)`;
    }else if(j.k==='slideright'){
      const z=Math.trunc(f32(P*W));
      b.style.transform=`translateX(${-z}px)`;
      a.style.transform=`translateX(${W-z}px)`;
    }
  }
  funcs.forEach(f=>f.setAttribute('intercept',String(-lift)));
  stage.style.filter=lift>0?'url(#lift)':'none';@FLASH@@TAIL@
  for(const e of FXS)e.renderAt(t);
}"#;

fn io_at(path: &Path) -> impl FnOnce(std::io::Error) -> Error + '_ {
    move |source| Error::Io {
        path: path.to_path_buf(),
        source,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn segment(path: &Path, visible: f64, extra: f64, joint: Joint) -> Segment {
        Segment {
            path: path.to_path_buf(),
            visible,
            extra,
            joint,
            focus: None,
            foreground: None,
        }
    }

    /// Three segments in `dir`: 1.0 s, a cut, 1.5 s with 0.5 s of overlap
    /// media, a 0.5 s crossfade, 2.0 s.
    fn three(dir: &Path) -> Timeline {
        let paths: Vec<PathBuf> = (0..3)
            .map(|i| dir.join(format!("seg_{i:03}.mov")))
            .collect();
        for p in &paths {
            std::fs::write(p, b"segment").unwrap();
        }
        Timeline {
            width: 320,
            height: 180,
            fps: 30,
            segments: vec![
                segment(&paths[0], 1.0, 0.0, Joint::Cut),
                segment(&paths[1], 1.5, 0.5, Joint::Cut),
                segment(&paths[2], 2.0, 0.0, Joint::Crossfade),
            ],
            effects: vec![],
            fade_out: 0.0,
            beats: None,
        }
    }

    fn attr<'a>(tag: &'a str, name: &str) -> &'a str {
        let at = tag
            .find(&format!(" {name}=\""))
            .unwrap_or_else(|| panic!("no {name} in {tag}"))
            + name.len()
            + 3;
        &tag[at..at + tag[at..].find('"').unwrap()]
    }

    fn videos(html: &str) -> Vec<&str> {
        html.match_indices("<video ")
            .map(|(at, _)| &html[at..at + html[at..].find('>').unwrap()])
            .collect()
    }

    #[test]
    fn a_cut_and_a_crossfade_lay_out_like_the_ffmpeg_join() {
        let src = tempfile::tempdir().unwrap();
        let comp = tempfile::tempdir().unwrap();
        let t = three(src.path());
        write(&t, comp.path()).unwrap();
        let html = std::fs::read_to_string(comp.path().join("index.html")).unwrap();

        let root = &html[html.find("<div id=\"root\"").unwrap()..];
        let root = &root[..root.find('>').unwrap()];
        assert_eq!(attr(root, "data-start"), "0");
        assert_eq!(attr(root, "data-duration"), "4.5");
        assert_eq!(attr(root, "data-width"), "320");
        assert_eq!(attr(root, "data-height"), "180");
        assert_eq!(attr(root, "data-fps"), "30");
        assert!(root.ends_with(" data-no-timeline"), "{root}");

        let v = videos(&html);
        assert_eq!(v.len(), 3);
        let field = |name: &str| v.iter().map(|tag| attr(tag, name)).collect::<Vec<_>>();
        assert_eq!(field("data-start"), ["0", "1", "2.5"]);
        assert_eq!(field("data-duration"), ["1", "2", "2"]);
        assert_eq!(field("data-track-index"), ["0", "1", "0"]);
        assert_eq!(
            field("src"),
            ["assets/000.mov", "assets/001.mov", "assets/002.mov"]
        );
        for tag in &v {
            assert!(tag.contains(" muted playsinline "), "{tag}");
            assert!(tag.contains(r#"class="clip""#), "{tag}");
        }

        assert!(!html.contains("<audio"), "no audio element");
        assert!(!html.contains("http://") && !html.contains("https://"));
        assert!(!html.contains(&src.path().display().to_string()));
        assert!(html.contains("const S=[[0,1],[1,3],[2.5,4.5]];"), "{html}");
        assert!(
            html.contains(r#"const J=[{i:2,k:"fade",at:2.5,d:0.5}];"#),
            "{html}"
        );
        assert!(html.contains("window.addEventListener('hf-seek'"));
        // The dip's lift filter needs an opaque layer under the panels.
        assert!(html.contains("#stage{background:#000}"), "{html}");
        assert!(!html.to_lowercase().contains("gsap"));
        let mut assets: Vec<_> = std::fs::read_dir(comp.path().join("assets"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assets.sort();
        assert_eq!(assets, ["000.mov", "001.mov", "002.mov"]);
    }

    #[test]
    fn every_overlap_joint_gets_its_xfade_rule_and_cuts_get_none() {
        let src = tempfile::tempdir().unwrap();
        let comp = tempfile::tempdir().unwrap();
        let p = src.path().join("seg.mov");
        std::fs::write(&p, b"x").unwrap();
        let t = Timeline {
            width: 160,
            height: 90,
            fps: 30,
            segments: vec![
                // A transition into the first segment, or one whose outgoing
                // segment has no overlap media, is a cut: xfade_chain's rule.
                segment(&p, 1.0, 0.6, Joint::Whip),
                segment(&p, 1.0, 0.4, Joint::DipToBlack),
                segment(&p, 1.0, 0.4, Joint::Slide),
                segment(&p, 1.0, 0.0, Joint::Whip),
                segment(&p, 1.0, 0.0, Joint::Crossfade),
            ],
            effects: vec![],
            fade_out: 0.0,
            beats: None,
        };
        write(&t, comp.path()).unwrap();
        let html = std::fs::read_to_string(comp.path().join("index.html")).unwrap();
        assert!(
            html.contains(
                r#"const J=[{i:1,k:"fadeblack",at:1,d:0.6},{i:2,k:"slideleft",at:2,d:0.4},{i:3,k:"slideright",at:3,d:0.4}];"#
            ),
            "{html}"
        );
        assert!(html.contains("const W=160,"), "{html}");
    }

    #[cfg(unix)]
    #[test]
    fn assets_are_hard_links_on_the_same_filesystem() {
        use std::os::unix::fs::MetadataExt;
        let root = tempfile::tempdir().unwrap();
        let t = three(root.path());
        let comp = root.path().join("comp");
        write(&t, &comp).unwrap();
        for (i, s) in t.segments.iter().enumerate() {
            let (a, b) = (
                std::fs::metadata(&s.path).unwrap(),
                std::fs::metadata(comp.join(format!("assets/{i:03}.mov"))).unwrap(),
            );
            assert_eq!((a.dev(), a.ino()), (b.dev(), b.ino()), "segment {i}");
        }
    }

    #[test]
    fn refusals_are_typed_and_write_nothing() {
        let src = tempfile::tempdir().unwrap();
        let good = three(src.path());
        let with = |f: &dyn Fn(&mut Timeline)| {
            let mut t = good.clone();
            f(&mut t);
            t
        };
        let cases = [
            with(&|t| t.segments.clear()),
            with(&|t| t.width = 0),
            with(&|t| t.fps = 0),
            with(&|t| t.segments[1].visible = 0.0),
            with(&|t| t.segments[1].visible = f64::NAN),
            with(&|t| t.segments[1].extra = -0.1),
            with(&|t| t.segments[1].extra = f64::INFINITY),
            with(&|t| t.segments[1].path = src.path().join("seg")),
            with(&|t| t.segments[1].path = src.path().join("seg.m\"v")),
            with(&|t| t.segments[1].path = src.path().join("seg.toolongext")),
        ];
        for (n, t) in cases.iter().enumerate() {
            let comp = src.path().join(format!("comp-{n}"));
            let err = write(t, &comp).unwrap_err();
            assert!(matches!(err, Error::InvalidTimeline { .. }), "{n}: {err}");
            assert!(!comp.exists(), "{n}: wrote {comp:?}");
        }

        // A crossfade longer than the segment it enters.
        let nested = with(&|t| {
            t.segments[1].extra = 2.5;
        });
        let comp = src.path().join("nested");
        let err = write(&nested, &comp).unwrap_err();
        let Error::UnsupportedJoint { segment, .. } = &err else {
            panic!("expected an unsupported joint, got {err}");
        };
        assert_eq!(*segment, 3);
        assert!(err.to_string().contains("--engine ffmpeg"), "{err}");
        assert!(err.to_string().contains(r#"engine: "ffmpeg""#), "{err}");
        assert!(!comp.exists());
        // Exactly as long as the segment is fine.
        write(&with(&|t| t.segments[1].extra = 2.0), &comp).unwrap();
    }

    #[test]
    fn render_without_an_engine_creates_nothing() {
        let src = tempfile::tempdir().unwrap();
        let t = three(src.path());
        let work = src.path().join("render");
        let err = render(
            &t,
            &src.path().join("engine"),
            &work,
            &src.path().join("out.mp4"),
            Duration::from_secs(5),
        )
        .unwrap_err();
        assert!(matches!(err, Error::NotInstalled { .. }), "{err}");
        assert!(err.to_string().contains("eidetic engine install"), "{err}");
        assert!(!work.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_engine_keeps_and_names_its_composition() {
        let src = tempfile::tempdir().unwrap();
        let t = three(src.path());
        let engine_dir = src.path().join("engine");
        engine::stub_install(&engine_dir, "process.exit(3)\n");
        let work = src.path().join("render");
        let err = render(
            &t,
            &engine_dir,
            &work,
            &src.path().join("out.mp4"),
            Duration::from_secs(30),
        )
        .unwrap_err();
        let Error::Render { composition, .. } = &err else {
            panic!("expected a kept composition, got {err}");
        };
        assert!(composition.starts_with(std::path::absolute(&work).unwrap()));
        assert!(
            composition
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("comp-")
        );
        assert!(composition.join("index.html").is_file());
        assert!(composition.join("assets/002.mov").is_file());
        let msg = err.to_string();
        assert!(msg.contains(&composition.display().to_string()), "{msg}");
        assert!(msg.contains("safe to delete"), "{msg}");
        assert!(!src.path().join("out.mp4").exists());
    }

    #[test]
    fn a_composition_that_cannot_be_written_is_not_kept() {
        let src = tempfile::tempdir().unwrap();
        let mut t = three(src.path());
        t.segments[2].path = src.path().join("vanished.mov");
        let engine_dir = src.path().join("engine");
        engine::stub_install(&engine_dir, "");
        let work = src.path().join("render");
        let err = render(
            &t,
            &engine_dir,
            &work,
            &src.path().join("out.mp4"),
            Duration::from_secs(5),
        )
        .unwrap_err();
        assert!(matches!(err, Error::Io { .. }), "{err}");
        assert_eq!(std::fs::read_dir(&work).unwrap().count(), 0);
    }

    #[test]
    fn seconds_are_written_like_the_ffmpeg_join_writes_them() {
        assert_eq!(secs(0.0), "0");
        assert_eq!(secs(2.5), "2.5");
        assert_eq!(secs(1.0 / 3.0), "0.333");
        assert_eq!(secs(4.0), "4");
        assert_eq!(secs(10.0), "10");
        assert_eq!(secs(1e-5), "0");
    }

    fn smoothstep(e0: f64, e1: f64, x: f64) -> f64 {
        let k = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
        k * k * (3.0 - 2.0 * k)
    }

    /// What [`run_page`] records per time for the joints: every panel's
    /// opacity and transform, the lift and the stage filter.
    const PANELS: &str = "({o:hPanels.map(p=>Number(p.style.opacity)),x:hPanels.map(p=>p.style.transform),lift:hFuncs.map(f=>-Number(f.attrs.intercept)),filter:hStage.style.filter})";

    /// The composition in `comp` run by Node over a stub DOM: the scripts
    /// `index.html` loads by path, in order, then its inline script; then
    /// `renderAt` at each of `times`, recording the JS expression `observe`
    /// (which sees `hPanels`, also found by id, `hFuncs`, `hStage` and
    /// `hosts`, every other element by id). `None` without Node.
    fn run_page(
        comp: &Path,
        panels: usize,
        times: &[f64],
        observe: &str,
    ) -> Option<serde_json::Value> {
        let html = std::fs::read_to_string(comp.join("index.html")).unwrap();
        let mut scripts = String::new();
        for (at, _) in html.match_indices("<script src=\"") {
            let rel = &html[at + 13..];
            let rel = &rel[..rel.find('"').unwrap()];
            scripts.push_str(&std::fs::read_to_string(comp.join(rel)).unwrap());
            scripts.push('\n');
        }
        let inline = html.find("<script>\n").unwrap() + 9;
        let script = &html[inline..inline + html[inline..].find("</script>").unwrap()];
        let harness = format!(
            r#"const mk=(tag)=>({{tag,style:{{}},attrs:{{}},children:[],textContent:'',setAttribute(k,v){{this.attrs[k]=v;}},appendChild(c){{this.children.push(c);return c;}}}});
const hPanels=Array.from({{length:{panels}}},()=>mk('div')), hFuncs=[mk(),mk(),mk()], hStage=mk('div'), hosts={{}};
globalThis.window=globalThis;
globalThis.addEventListener=()=>{{}};
globalThis.document={{querySelectorAll:s=>s==='.panel'?hPanels:hFuncs,getElementById:id=>id==='stage'?hStage:/^p\d+$/.test(id)?hPanels[Number(id.slice(1))]:(hosts[id]??=mk('div')),createElement:mk}};
{scripts}
{script}
const out=[];
for(const t of {times:?}){{renderAt(t);out.push({observe});}}
console.log(JSON.stringify(out));
"#
        );
        let dir = tempfile::tempdir().unwrap();
        let js = dir.path().join("harness.js");
        std::fs::write(&js, harness).unwrap();
        let mut cmd = std::process::Command::new("node");
        cmd.arg(&js);
        match eidetic_ingest::subprocess::run(&mut cmd, &js, Duration::from_secs(30)) {
            Ok(out) => Some(serde_json::from_slice(&out.stdout).unwrap()),
            Err(eidetic_ingest::Error::SubprocessFailed { stderr_tail, .. }) => {
                panic!("renderAt failed under Node: {stderr_tail}")
            }
            Err(e) => {
                eprintln!("skipping: node did not run: {e}");
                None
            }
        }
    }

    #[test]
    fn render_at_draws_each_joint_with_xfades_formula() {
        let src = tempfile::tempdir().unwrap();
        let comp = tempfile::tempdir().unwrap();
        let p = src.path().join("seg.mov");
        std::fs::write(&p, b"x").unwrap();
        // Joints at 1 s (dip, 0.8 s), 2 s (slide, 0.4 s), 3 s (whip, 0.4 s),
        // 4 s (crossfade, 0.5 s).
        let t = Timeline {
            width: 320,
            height: 180,
            fps: 30,
            segments: vec![
                segment(&p, 1.0, 0.8, Joint::Cut),
                segment(&p, 1.0, 0.4, Joint::DipToBlack),
                segment(&p, 1.0, 0.4, Joint::Slide),
                segment(&p, 1.0, 0.5, Joint::Whip),
                segment(&p, 1.0, 0.0, Joint::Crossfade),
            ],
            effects: vec![],
            fade_out: 0.0,
            beats: None,
        };
        write(&t, comp.path()).unwrap();
        let times = [0.5, 1.2, 1.5, 2.2, 3.1, 3.9, 4.1, 4.7];
        let Some(out) = run_page(comp.path(), 5, &times, PANELS) else {
            return;
        };
        let at = |i: usize| &out[i];
        let opacity = |i: usize| -> Vec<f64> {
            at(i)["o"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_f64().unwrap())
                .collect()
        };
        let lift = |i: usize| at(i)["lift"][0].as_f64().unwrap();
        // renderAt's progress is float32, like xfade's.
        let close = |a: f64, b: f64| (a - b).abs() < 1e-6;

        // Alone: only the first panel, untouched.
        assert_eq!(opacity(0), [1.0, 0.0, 0.0, 0.0, 0.0]);
        assert!(close(lift(0), 0.0) && at(0)["filter"] == "none", "{out}");

        // Dip, progress 0.75 and 0.375: the panels composite to wa * a +
        // wb * b over black, and the lift is the luma-0 black's share.
        for (i, pr) in [(1, 0.75), (2, 0.375)] {
            let wa = smoothstep(0.8, 1.0, pr) * pr;
            let wb = (1.0 - smoothstep(0.2, 1.0, pr)) * (1.0 - pr);
            let o = opacity(i);
            assert!(close(o[1], wb), "{i}: {o:?}");
            assert!(close((1.0 - o[1]) * o[0], wa), "{i}: {o:?}");
            assert_eq!((o[2], o[3], o[4]), (0.0, 0.0, 0.0));
            assert!(close(lift(i), (1.0 - wa - wb) * 16.0 / 219.0), "{out}");
            assert_eq!(at(i)["lift"][0], at(i)["lift"][2]);
            assert_eq!(at(i)["filter"], "url(#lift)");
        }

        // Slide at progress 0.5: z = 160; the incoming frame from the right.
        assert_eq!(opacity(3), [0.0, 1.0, 1.0, 0.0, 0.0]);
        assert_eq!(at(3)["x"][1], "translateX(-160px)");
        assert_eq!(at(3)["x"][2], "translateX(160px)");
        assert!(close(lift(3), 0.0) && at(3)["filter"] == "none");

        // Whip at progress 0.75: z = 240; the incoming frame from the left.
        assert_eq!(opacity(4), [0.0, 0.0, 1.0, 1.0, 0.0]);
        assert_eq!(at(4)["x"][2], "translateX(80px)");
        assert_eq!(at(4)["x"][3], "translateX(-240px)");

        // Between joints: one panel alone, transforms reset.
        assert_eq!(opacity(5), [0.0, 0.0, 0.0, 1.0, 0.0]);
        assert_eq!(at(5)["x"][3], "none");

        // Crossfade at progress 0.8: the incoming panel at 1 - P over the
        // outgoing one at full opacity, nothing moved, no lift.
        let o = opacity(6);
        assert_eq!(&o[..4], [0.0, 0.0, 0.0, 1.0]);
        assert!(close(o[4], 0.2), "{o:?}");
        assert_eq!(at(6)["x"][3], "none");
        assert_eq!(at(6)["x"][4], "none");
        assert!(close(lift(6), 0.0) && at(6)["filter"] == "none", "{out}");

        // After the last joint: the last panel alone.
        assert_eq!(opacity(7), [0.0, 0.0, 0.0, 0.0, 1.0]);
    }

    fn title_over(first: usize, last: usize, params: serde_json::Value) -> EffectUse {
        EffectUse {
            effect: crate::effects::Effect::new(EffectKind::Title, params).unwrap(),
            first,
            last,
            seed: 0,
        }
    }

    /// The `FX` array the page's script mounts its effects from.
    fn fx(html: &str) -> serde_json::Value {
        let at = html.find("const FX=").expect("no FX in the page") + 9;
        let end = at + html[at..].find(";\nconst FXS=").unwrap();
        serde_json::from_str(&html[at..end]).unwrap()
    }

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
    }

    #[test]
    fn a_title_loads_its_runtime_module_and_font_by_relative_path() {
        let src = tempfile::tempdir().unwrap();
        let comp = tempfile::tempdir().unwrap();
        let mut t = three(src.path());
        t.effects = vec![title_over(
            1,
            2,
            serde_json::json!({"text": "Kashmir", "subtitle": "2026"}),
        )];
        write(&t, comp.path()).unwrap();
        let html = read(&comp.path().join("index.html"));
        let runtime = read(&comp.path().join("runtime.js"));
        let module = read(&comp.path().join("effects/title.js"));
        assert_eq!(runtime, crate::effects::RUNTIME);
        assert_eq!(module, EffectKind::Title.module());
        assert!(html.contains("<script src=\"runtime.js\"></script>\n<script src=\"effects/title.js\"></script>\n<script>\n"), "{html}");
        assert_eq!(
            std::fs::read(comp.path().join("fonts/InterVariable.woff2")).unwrap(),
            crate::effects::FONT
        );
        assert!(
            html.contains(r#"@font-face{font-family:"Eidetic Inter";src:url("fonts/InterVariable.woff2") format("woff2")"#),
            "{html}"
        );
        for (name, text) in [
            ("index.html", &html),
            ("runtime.js", &runtime),
            ("title.js", &module),
        ] {
            assert!(
                !text.contains("http://") && !text.contains("https://"),
                "{name} names a URL"
            );
        }
        // Blurred shadows and CSS filters change frames between renders.
        for (name, text) in [("runtime.js", &runtime), ("title.js", &module)] {
            for banned in ["text-shadow", "textShadow", "filter"] {
                assert!(!text.contains(banned), "{name} uses {banned}");
            }
        }

        let fx = fx(&html);
        assert_eq!(fx.as_array().unwrap().len(), 1);
        let u = &fx[0];
        assert_eq!(u["id"], "title");
        // Slots 1-2 of three(): reel 0 to 1.0 + 1.5.
        assert_eq!(u["start"], 0.0);
        assert_eq!(u["end"], 2.5);
        assert_eq!(u["panels"], serde_json::json!(["p0", "p1"]));
        assert_eq!(u["params"]["text"], "Kashmir");
        assert_eq!(u["params"]["subtitle"], "2026");
        assert_eq!(u["seed"], 0);
        assert_eq!(
            (u["width"].clone(), u["height"].clone()),
            (320.into(), 180.into())
        );
        let safe: Vec<f64> = serde_json::from_value(u["safe"].clone()).unwrap();
        assert_eq!(safe, crate::effects::safe_zone(320, 180));

        // The layer sits outside #stage (the dip's filter), above every
        // panel, and its hosts exist before any script runs; FX and FXS
        // exist before the first renderAt.
        let stage_end = html
            .find("</div>\n<div id=\"effects\"")
            .expect("effects after #stage");
        assert!(html.find("<div id=\"stage\">").unwrap() < stage_end);
        assert!(html.contains(r#"<div id="effects" style="position:absolute;inset:0;z-index:4;pointer-events:none"><div id="fx0" class="fx"></div></div>"#), "{html}");
        assert!(html.find("id=\"fx0\"").unwrap() < html.find("<script").unwrap());
        assert!(html.find("const FXS=").unwrap() < html.find("renderAt(0);").unwrap());
        assert!(html.contains("for(const e of FXS)e.renderAt(t);"));
    }

    #[test]
    fn effect_text_cannot_break_out_of_the_script() {
        let src = tempfile::tempdir().unwrap();
        let comp = tempfile::tempdir().unwrap();
        let mut t = three(src.path());
        let text = "</script><b>&amp;";
        t.effects = vec![title_over(2, 3, serde_json::json!({"text": text}))];
        write(&t, comp.path()).unwrap();
        let html = read(&comp.path().join("index.html"));
        assert!(!html.contains("</script><b>"), "{html}");
        assert!(!html.contains("&amp;"), "{html}");
        let fx = fx(&html);
        assert_eq!(fx[0]["params"]["text"], text);
        assert_eq!(
            (fx[0]["start"].clone(), fx[0]["end"].clone()),
            (1.0.into(), 4.5.into())
        );
        assert_eq!(fx[0]["panels"], serde_json::json!(["p1", "p2"]));
    }

    #[test]
    fn a_landscape_frame_scales_the_safe_zone_per_axis() {
        let src = tempfile::tempdir().unwrap();
        let comp = tempfile::tempdir().unwrap();
        let mut t = three(src.path());
        (t.width, t.height) = (1920, 1080);
        t.effects = vec![title_over(1, 3, serde_json::json!({"text": "Wide"}))];
        write(&t, comp.path()).unwrap();
        let fx = fx(&read(&comp.path().join("index.html")));
        let safe: Vec<f64> = serde_json::from_value(fx[0]["safe"].clone()).unwrap();
        let want = crate::effects::safe_zone(1920, 1080);
        assert!(
            safe.iter().zip(want).all(|(a, b)| (a - b).abs() < 1e-9),
            "{safe:?}"
        );
        assert_eq!(safe[1], 162.0);
        assert_eq!(safe[3], 702.0);
    }

    #[test]
    fn a_timeline_without_effects_writes_no_effect_files_or_markup() {
        let src = tempfile::tempdir().unwrap();
        let comp = tempfile::tempdir().unwrap();
        write(&three(src.path()), comp.path()).unwrap();
        let mut entries: Vec<_> = std::fs::read_dir(comp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        entries.sort();
        assert_eq!(entries, ["assets", "index.html"]);
        let html = read(&comp.path().join("index.html"));
        for absent in [
            "@font-face",
            "<script src",
            "id=\"effects\"",
            "const FX=",
            "EideticFX",
        ] {
            assert!(!html.contains(absent), "{absent} in {html}");
        }
        assert!(html.contains("const FXS=[];"), "{html}");
    }

    #[test]
    fn bad_effect_uses_are_refused_before_anything_is_written() {
        let src = tempfile::tempdir().unwrap();
        let good = three(src.path());
        for (n, uses) in [
            vec![title_over(3, 4, serde_json::json!({"text": "x"}))],
            vec![
                title_over(1, 2, serde_json::json!({"text": "x"})),
                title_over(2, 3, serde_json::json!({"text": "y"})),
            ],
            // 1.0 s: under a title's 1.5 s.
            vec![title_over(1, 1, serde_json::json!({"text": "x"}))],
        ]
        .into_iter()
        .enumerate()
        {
            let mut t = good.clone();
            t.effects = uses;
            let comp = src.path().join(format!("comp-{n}"));
            let err = write(&t, &comp).unwrap_err();
            assert!(matches!(err, Error::InvalidEffect { .. }), "{n}: {err}");
            assert!(err.to_string().contains("(title)"), "{n}: {err}");
            assert!(!comp.exists(), "{n}: wrote {comp:?}");
        }
    }

    fn split_over(first: usize, last: usize, params: serde_json::Value, seed: u32) -> EffectUse {
        EffectUse {
            effect: crate::effects::Effect::new(EffectKind::ShapeSplit, params).unwrap(),
            first,
            last,
            seed,
        }
    }

    /// Seven 1 s segments joined by cuts, a shape-split with `params` over
    /// slots 2-6 (segments 1-5) holding each of them to the range's end.
    fn seven(dir: &Path, params: serde_json::Value, seed: u32) -> Timeline {
        let p = dir.join("seg.mov");
        std::fs::write(&p, b"x").unwrap();
        let extra = [0.0, 4.0, 3.0, 2.0, 1.0, 0.0, 0.0];
        Timeline {
            width: 1080,
            height: 1920,
            fps: 30,
            segments: extra
                .iter()
                .map(|&e| segment(&p, 1.0, e, Joint::Cut))
                .collect(),
            effects: vec![split_over(2, 6, params, seed)],
            fade_out: 0.0,
            beats: None,
        }
    }

    fn shapes_of(fx: &serde_json::Value) -> Vec<String> {
        fx[0]["openings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["shape"].as_str().unwrap().to_string())
            .collect()
    }

    /// Whether the `[[x, y], ...]` JSON polygon holds `point`.
    fn holds_point(poly: &serde_json::Value, point: [f64; 2]) -> bool {
        let p: Vec<[f64; 2]> = serde_json::from_value(poly.clone()).unwrap();
        crate::effects::shape_split::inside(&p, point)
    }

    #[test]
    fn a_shape_split_owns_its_panels_each_on_its_own_track_to_the_range_end() {
        let src = tempfile::tempdir().unwrap();
        let comp = tempfile::tempdir().unwrap();
        let t = seven(src.path(), serde_json::json!({}), 0);
        let notes = write(&t, comp.path()).unwrap();
        assert!(notes.is_empty(), "{notes:?}");
        let html = read(&comp.path().join("index.html"));
        let v = videos(&html);
        let field = |name: &str| v.iter().map(|tag| attr(tag, name)).collect::<Vec<_>>();
        assert_eq!(field("data-start"), ["0", "1", "2", "3", "4", "5", "6"]);
        assert_eq!(field("data-duration"), ["1", "5", "4", "3", "2", "1", "1"]);
        let tracks = field("data-track-index");
        assert_eq!(tracks[0], "0");
        assert_eq!(tracks[6], "0");
        let inner: std::collections::HashSet<_> = tracks[1..6].iter().collect();
        assert_eq!(inner.len(), 5, "{tracks:?}");
        assert!(
            tracks[1..6].iter().all(|t| !["0", "1"].contains(t)),
            "{tracks:?}"
        );
        // Inside the group, in order, the group stacked where its first
        // panel would be.
        let g = html
            .find(r#"<div id="g0" class="group" style="position:absolute;inset:0;z-index:2">"#)
            .expect("no group");
        let end = g + html[g..].find("  </div>\n").unwrap();
        for i in 1..=5 {
            let at = html.find(&format!("<div id=\"p{i}\"")).unwrap();
            assert!(g < at && at < end, "p{i} outside the group");
        }
        for i in [0, 6] {
            let at = html.find(&format!("<div id=\"p{i}\"")).unwrap();
            assert!(!(g < at && at < end), "p{i} inside the group");
        }
        // The strokes draw in the group, above its panels.
        assert!(
            html[g..end].contains(r#"<svg id="g0s" viewBox="0 0 1080 1920""#),
            "{html}"
        );
        assert!(
            html.contains("L=[panel[0],G[0],G[0],G[0],G[0],G[0],panel[6]];"),
            "{html}"
        );

        assert!(html.contains("<script src=\"runtime.js\"></script>\n<script src=\"effects/shape-split.js\"></script>\n"), "{html}");
        let runtime = read(&comp.path().join("runtime.js"));
        let module = read(&comp.path().join("effects/shape-split.js"));
        assert_eq!(module, EffectKind::ShapeSplit.module());
        for (name, text) in [
            ("index.html", &html),
            ("runtime.js", &runtime),
            ("shape-split.js", &module),
        ] {
            assert!(
                !text.contains("http://") && !text.contains("https://"),
                "{name} names a URL"
            );
        }
        for (name, text) in [("runtime.js", &runtime), ("shape-split.js", &module)] {
            for banned in ["text-shadow", "textShadow", "filter", "blur"] {
                assert!(!text.contains(banned), "{name} uses {banned}");
            }
        }
        let fx = fx(&html);
        assert_eq!(fx[0]["base"], "p1");
        assert_eq!(fx[0]["until"], 6.0);
        let at: Vec<f64> = fx[0]["openings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["at"].as_f64().unwrap())
            .collect();
        assert_eq!(at, [2.0, 3.0, 4.0, 5.0]);
        let panels: Vec<&str> = fx[0]["openings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["panel"].as_str().unwrap())
            .collect();
        assert_eq!(panels, ["p2", "p3", "p4", "p5"]);
    }

    #[test]
    fn a_fixed_seed_picks_the_same_shapes_every_time() {
        let src = tempfile::tempdir().unwrap();
        let picked = |seed: u32| {
            let comp = tempfile::tempdir().unwrap();
            write(&seven(src.path(), serde_json::json!({}), seed), comp.path()).unwrap();
            shapes_of(&fx(&read(&comp.path().join("index.html"))))
        };
        assert_eq!(picked(7), ["wedge", "slice", "slice", "iris"]);
        assert_eq!(picked(7), picked(7));
        // Four openings leave room for two slices only, whatever the seed.
        assert_eq!(picked(0), picked(7));
        // An explicit list wins over the seed.
        let comp = tempfile::tempdir().unwrap();
        let t = seven(
            src.path(),
            serde_json::json!({"shapes": ["shatter", "shatter", "wedge", "iris"]}),
            7,
        );
        write(&t, comp.path()).unwrap();
        assert_eq!(
            shapes_of(&fx(&read(&comp.path().join("index.html")))),
            ["shatter", "shatter", "wedge", "iris"]
        );
    }

    #[test]
    fn a_face_picks_the_arrangement_whose_slice_holds_it() {
        let src = tempfile::tempdir().unwrap();
        let params = serde_json::json!({"shapes": ["wedge", "slice", "slice", "slice"]});
        let first_slice = |x: f64| {
            let comp = tempfile::tempdir().unwrap();
            let mut t = seven(src.path(), params.clone(), 0);
            // Segment 4 (slot 4) opens the first slice.
            t.segments[3].focus = Some(x);
            let notes = write(&t, comp.path()).unwrap();
            assert!(notes.is_empty(), "{notes:?}");
            fx(&read(&comp.path().join("index.html")))[0]["openings"][1]["to"].clone()
        };
        let (right, left) = (first_slice(0.85), first_slice(0.15));
        let y = crate::effects::shape_split::FACE_Y;
        assert!(holds_point(&right, [85.0, y]), "{right}");
        assert!(holds_point(&left, [15.0, y]), "{left}");
        let mirror: Vec<[f64; 2]> = serde_json::from_value::<Vec<[f64; 2]>>(left)
            .unwrap()
            .into_iter()
            .map(|[x, y]| [100.0 - x, y])
            .collect();
        assert_eq!(right, serde_json::json!(mirror));
    }

    #[test]
    fn faces_no_arrangement_can_hold_together_are_named_in_a_note() {
        let src = tempfile::tempdir().unwrap();
        let comp = tempfile::tempdir().unwrap();
        let mut t = seven(
            src.path(),
            serde_json::json!({"shapes": ["wedge", "slice", "slice", "iris"]}),
            0,
        );
        t.segments[3].focus = Some(0.85);
        t.segments[4].focus = Some(0.9);
        let notes = write(&t, comp.path()).unwrap();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(
            notes[0].starts_with("effect 1 (shape-split over slots 2-6): slot 4's face (frame x 0.85) is not inside its slice"),
            "{notes:?}"
        );
    }

    #[test]
    fn short_holds_inner_joints_and_bad_fades_are_refused_before_writing() {
        let src = tempfile::tempdir().unwrap();
        let good = seven(src.path(), serde_json::json!({}), 0);
        let with = |f: &dyn Fn(&mut Timeline)| {
            let mut t = good.clone();
            f(&mut t);
            t
        };
        for (n, (t, want)) in [
            // The wedge's slot 3 plays until the slice's slot 4 ends.
            (
                with(&|t| t.segments[2].extra = 0.5),
                "segment 3 runs 0.500 s past its end",
            ),
            (with(&|t| t.fade_out = 7.5), "the tail fade lasts 7.5 s"),
            (
                with(&|t| t.fade_out = f64::NAN),
                "the tail fade lasts NaN s",
            ),
            (
                with(&|t| t.segments[2].focus = Some(1.5)),
                "segment 3's focus 1.5",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let comp = src.path().join(format!("comp-{n}"));
            let err = write(&t, &comp).unwrap_err();
            assert!(matches!(err, Error::InvalidTimeline { .. }), "{n}: {err}");
            assert!(err.to_string().contains(want), "{n}: {err}");
            assert!(!comp.exists());
        }
        let comp = src.path().join("inner");
        let t = with(&|t| t.segments[3].joint = Joint::Crossfade);
        let err = write(&t, &comp).unwrap_err();
        assert!(matches!(err, Error::InvalidEffect { .. }), "{err}");
        assert!(err.to_string().contains("slot 4 joins slot 3"), "{err}");
        assert!(!comp.exists());
    }

    /// Per time: every panel's clip-path, z-index and opacity, the group's
    /// opacity and transform, the second panel's video transform, the
    /// stroke layer's visibility, the wedge's stroke (dash offset, opacity),
    /// the iris ring (radius, opacity) and the tail's opacity.
    const SPLIT: &str = "({clip:hPanels.map(p=>p.style.clipPath??null),z:hPanels.map(p=>p.style.zIndex??null),\
        o:hPanels.map(p=>Number(p.style.opacity)),g:hosts.g0.style.opacity,gx:hosts.g0.style.transform,\
        v:hosts.v2.style.transform??null,svg:hosts.g0s.style.visibility,\
        line:[Number(hosts.g0s0.attrs['stroke-dashoffset']),Number(hosts.g0s0.attrs.opacity)],\
        ring:[Number(hosts.g0r4.attrs.r),Number(hosts.g0r4.attrs.opacity)],\
        tail:hosts.tail?Number(hosts.tail.style.opacity):null})";

    #[test]
    fn render_at_opens_each_shape_and_moves_the_range_as_one_layer() {
        let src = tempfile::tempdir().unwrap();
        let comp = tempfile::tempdir().unwrap();
        let mut t = seven(
            src.path(),
            serde_json::json!({"shapes": ["wedge", "slice", "slice", "iris"]}),
            0,
        );
        // A crossfade into the range and a dip out of it, and a tail fade.
        // Each slot of the range holds until the next group has opened over
        // it (the base to the wedge's end, the wedge to the slices', the
        // slices to the iris'), the iris through the dip.
        t.segments[0].extra = 0.5;
        t.segments[1].joint = Joint::Crossfade;
        t.segments[6].joint = Joint::DipToBlack;
        for (i, e) in [(1, 1.0), (2, 2.0), (3, 2.0), (4, 1.0), (5, 0.4)] {
            t.segments[i].extra = e;
        }
        t.fade_out = 0.5;
        write(&t, comp.path()).unwrap();
        let html = read(&comp.path().join("index.html"));
        let fx = fx(&html);
        let times = [1.25, 2.0, 2.4, 2.45, 5.0, 5.6, 6.2, 6.75];
        let Some(out) = run_page(comp.path(), 7, &times, SPLIT) else {
            return;
        };
        let at = |i: usize| &out[i];
        // Into the range at 1.25 s: the group fades in as one layer.
        assert_eq!(at(0)["g"], "0.5", "{out}");
        assert_eq!(at(0)["o"][1], 1.0);
        // The wedge at its start: degenerate on the anti-diagonal, its
        // footage zoomed; open once its 0.32 s are up, footage settling.
        assert_eq!(
            at(1)["clip"][2],
            "polygon(100% 0%, 50% 50%, 0% 100%, 50% 50%)",
            "{out}"
        );
        assert_eq!(
            at(2)["clip"][2],
            "polygon(100% 0%, 0% 0%, 0% 100%, 100% 100%)",
            "{out}"
        );
        let scale = |i: usize| -> f64 {
            at(i)["v"]
                .as_str()
                .unwrap()
                .trim_start_matches("scale(")
                .trim_end_matches(')')
                .parse()
                .unwrap()
        };
        assert!((scale(1) - 1.14).abs() < 1e-9, "{out}");
        assert!(scale(3) > 1.0 && scale(3) < 1.01, "{out}");
        // Each opening stacks over the ones before it.
        assert_eq!(
            at(4)["z"],
            serde_json::json!([null, "1", "2", "3", "4", "5", null])
        );
        // Once the slices have opened, the base and the wedge under them
        // have stopped.
        assert_eq!(
            at(4)["o"],
            serde_json::json!([0, 0, 0, 1, 1, 1, 0]),
            "{out}"
        );
        // The wedge's stroke: hidden before its start, drawn on within
        // 0.28 s, gone 1.25 s after it.
        let pair = |i: usize, key: &str| -> [f64; 2] {
            [0usize, 1].map(|n| at(i)[key][n].as_f64().expect("a number"))
        };
        let len = fx[0]["openings"][0]["strokes"][0]["len"].as_f64().unwrap();
        assert!(len > 0.0, "{fx}");
        assert_eq!(pair(0, "line"), [len, 0.0], "{out}");
        assert_eq!(pair(1, "line"), [len, 1.0], "{out}");
        assert_eq!(pair(2, "line"), [0.0, 1.0], "{out}");
        assert_eq!(pair(4, "line")[1], 0.0, "{out}");
        // The iris: closed at its start, open past the corners at the end,
        // its ring following the circle and fading from 0.45 s in.
        let r = fx[0]["openings"][3]["circle"]["r"].as_f64().unwrap();
        assert_eq!(at(4)["clip"][5], "circle(0px at 50% 50%)", "{out}");
        assert_eq!(
            at(5)["clip"][5],
            format!("circle({r}px at 50% 50%)"),
            "{out}"
        );
        assert!(r > 1.05 * 540f64.hypot(960.0) - 1e-6);
        assert_eq!(pair(3, "ring"), [0.0, 0.0], "{out}");
        assert_eq!(pair(4, "ring"), [0.0, 1.0], "{out}");
        let [radius, fading] = pair(5, "ring");
        assert_eq!(radius, r, "{out}");
        assert!((fading - 0.25).abs() < 1e-9, "{out}");
        // Out of the range through the dip: the group fades as one, the
        // stroke layer with it, under the incoming panel; the slices have
        // stopped under the iris.
        let g: f64 = at(6)["g"].as_str().unwrap().parse().unwrap();
        assert!(g < 1.0, "{out}");
        assert!(at(6)["o"][6].as_f64().unwrap() > 0.0, "{out}");
        assert_eq!(at(6)["o"][3], 0, "{out}");
        assert_eq!(at(6)["o"][4], 0, "{out}");
        assert_eq!(at(6)["o"][5], 1, "{out}");
        assert_eq!(at(6)["svg"], "visible");
        // Past the range's end and the dip the stroke layer is hidden.
        assert_eq!(at(7)["svg"], "hidden", "{out}");
        // The tail: halfway through its 0.5 s at 6.75 s, and nothing before.
        assert_eq!(at(7)["tail"], 0.5, "{out}");
        assert_eq!(at(4)["tail"], 0.0, "{out}");
    }

    #[test]
    fn a_shape_split_without_strokes_writes_no_lines_or_ring() {
        let src = tempfile::tempdir().unwrap();
        let comp = tempfile::tempdir().unwrap();
        // Seed 0 ends on an iris, which would get a ring.
        let t = seven(src.path(), serde_json::json!({"stroke": false}), 0);
        write(&t, comp.path()).unwrap();
        let html = read(&comp.path().join("index.html"));
        for absent in [r#"<svg id="g0s""#, "<line", "<circle"] {
            assert!(!html.contains(absent), "{absent} in {html}");
        }
        let fx = fx(&html);
        assert_eq!(fx[0]["svg"], serde_json::Value::Null);
        let openings = fx[0]["openings"].as_array().unwrap();
        assert_eq!(openings.last().unwrap()["shape"], "iris");
        for o in openings {
            assert_eq!(o["strokes"], serde_json::json!([]), "{o}");
            assert_eq!(o["ring"], serde_json::Value::Null, "{o}");
        }
    }

    #[test]
    fn the_tail_fades_the_panels_and_groups_but_not_the_effects_layer() {
        let src = tempfile::tempdir().unwrap();
        let comp = tempfile::tempdir().unwrap();
        let mut t = seven(src.path(), serde_json::json!({}), 0);
        // A closing title over the last slot, after the shape-split's range.
        t.segments[6].visible = 1.5;
        t.effects
            .push(title_over(7, 7, serde_json::json!({"text": "Fin"})));
        t.fade_out = 0.5;
        write(&t, comp.path()).unwrap();
        let html = read(&comp.path().join("index.html"));
        // Right after #stage, which holds every panel (z 1-7) and the group,
        // and right before the effects layer at the same z-index, which
        // draws over it by coming later in the page.
        let tail = html
            .find(concat!(
                "</div>\n",
                r#"<div id="tail" style="position:absolute;inset:0;z-index:8;background:#000;opacity:0;pointer-events:none"></div>"#,
                "\n",
                r#"<div id="effects" style="position:absolute;inset:0;z-index:8;pointer-events:none">"#,
            ))
            .unwrap_or_else(|| panic!("the tail is not between #stage and #effects: {html}"));
        assert!(html.find("<div id=\"stage\">").unwrap() < tail);
        for i in 0..7 {
            let at = html.find(&format!("<div id=\"p{i}\"")).unwrap();
            assert!(at < tail, "p{i} after the tail");
        }
        let group = html
            .find(r#"<div id="g0" class="group" style="position:absolute;inset:0;z-index:2">"#)
            .expect("the group");
        assert!(group < tail);
    }

    /// `n` 1080x1920 segments in `dir` joined by cuts, segment `slot`
    /// (1-based) 2 s long under a text-behind-subject with `params`, its
    /// cutout's head top at y 900; the others 1 s.
    fn behind(dir: &Path, n: usize, slot: usize, params: serde_json::Value) -> Timeline {
        let p = dir.join("seg.mov");
        std::fs::write(&p, b"x").unwrap();
        let fg = dir.join(format!("seg_{:03}-fg.webm", slot - 1));
        std::fs::write(&fg, b"cutout").unwrap();
        let mut segments: Vec<Segment> =
            (0..n).map(|_| segment(&p, 1.0, 0.0, Joint::Cut)).collect();
        segments[slot - 1].visible = 2.0;
        segments[slot - 1].foreground = Some(Foreground {
            path: fg,
            under: Under::Text { head_top: 900.0 },
        });
        Timeline {
            width: 1080,
            height: 1920,
            fps: 30,
            segments,
            effects: vec![EffectUse {
                effect: crate::effects::Effect::new(EffectKind::TextBehindSubject, params).unwrap(),
                first: slot,
                last: slot,
                seed: 0,
            }],
            fade_out: 0.0,
            beats: None,
        }
    }

    /// The markup of the panel `p<i>`, up to its closing tag.
    fn panel_markup(html: &str, i: usize) -> &str {
        let at = html
            .find(&format!("<div id=\"p{i}\" class=\"panel\""))
            .unwrap_or_else(|| panic!("no p{i}"));
        &html[at..at + html[at..].find("</div>\n").unwrap()]
    }

    /// Check that the text and the cutout of segment `slot` (1-based) sit
    /// inside its panel, in paint order after its footage, the cutout on a
    /// track of its own for exactly the footage's window; returns the page.
    fn check_nesting(comp: &Path, slot: usize) -> String {
        let html = read(&comp.join("index.html"));
        let i = slot - 1;
        let p = panel_markup(&html, i);
        let (v, host, f) = (
            p.find(&format!("<video id=\"v{i}\"")).expect("footage"),
            p.find("<div id=\"fx0\" class=\"fx tbs\"")
                .expect("text host in the panel"),
            p.find(&format!("<video id=\"f{i}\"")).expect("cutout"),
        );
        assert!(v < host && host < f, "{p}");
        let tags = videos(&html);
        let tag = |id: &str| {
            *tags
                .iter()
                .find(|t| t.contains(&format!("id=\"{id}\"")))
                .unwrap_or_else(|| panic!("no {id}"))
        };
        let (footage, cutout) = (tag(&format!("v{i}")), tag(&format!("f{i}")));
        for a in ["data-start", "data-duration"] {
            assert_eq!(attr(footage, a), attr(cutout, a), "{a}");
        }
        assert_eq!(attr(cutout, "src"), format!("assets/{i:03}-fg.webm"));
        assert!(cutout.contains(" muted playsinline "), "{cutout}");
        let track = attr(cutout, "data-track-index");
        assert_eq!(
            tags.iter()
                .filter(|t| attr(t, "data-track-index") == track)
                .count(),
            1,
            "{tags:?}"
        );
        // Not in the effects layer.
        let layer = &html[html.find("<div id=\"effects\"").unwrap()..];
        let layer = &layer[..layer.find("</div>\n").unwrap()];
        assert!(!layer.contains("fx0"), "{layer}");
        // The text host's own CSS draws nothing that changes between renders.
        let host = &p[host..f];
        for banned in ["filter", "blur", "text-shadow", "http://", "https://"] {
            assert!(!host.contains(banned), "the host uses {banned}: {host}");
        }
        // No text reaches the markup: letters are empty until the module runs.
        assert!(host.contains("opacity=\"0\"></text>"), "{host}");
        html
    }

    #[test]
    fn text_behind_stacks_panel_text_and_cutout_inside_its_slot() {
        let src = tempfile::tempdir().unwrap();
        let comp = tempfile::tempdir().unwrap();
        let t = behind(
            src.path(),
            3,
            2,
            serde_json::json!({"text": "Sa Pa", "kicker": "Lào Cai"}),
        );
        write(&t, comp.path()).unwrap();
        let html = check_nesting(comp.path(), 2);
        assert_eq!(
            read(&comp.path().join("assets/001-fg.webm")),
            "cutout",
            "the cutout is linked beside the segments"
        );
        assert!(
            html.contains("<script src=\"runtime.js\"></script>\n<script src=\"effects/text-behind-subject.js\"></script>\n"),
            "{html}"
        );
        let runtime = read(&comp.path().join("runtime.js"));
        let module = read(&comp.path().join("effects/text-behind-subject.js"));
        assert_eq!(module, EffectKind::TextBehindSubject.module());
        for (name, text) in [
            ("index.html", &html),
            ("runtime.js", &runtime),
            ("module", &module),
        ] {
            assert!(
                !text.contains("http://") && !text.contains("https://"),
                "{name} names a URL"
            );
        }
        for banned in [
            "filter",
            "blur",
            "text-shadow",
            "textShadow",
            "createElementNS",
        ] {
            assert!(!module.contains(banned), "the module uses {banned}");
        }
        let fx = fx(&html);
        let u = &fx[0];
        assert_eq!(u["id"], "text-behind-subject");
        assert_eq!(
            (u["start"].clone(), u["end"].clone()),
            (1.0.into(), 3.0.into())
        );
        assert_eq!(u["chars"], serde_json::json!(["S", "A", " ", "P", "A"]));
        assert_eq!(u["letters"].as_array().unwrap().len(), 5);
        assert_eq!(u["kchars"].as_array().unwrap().len(), 7);
        assert_eq!(u["rise"], 260.0);
        let b: [f64; 4] = serde_json::from_value(u["box"].clone()).unwrap();
        assert!(b[0] >= 120.0 && b[2] <= 888.0, "{b:?}");
        // The head (y 900) covers the lower quarter of the letters.
        let (size, baseline) = (u["size"].as_f64().unwrap(), u["baseline"].as_f64().unwrap());
        let cap = crate::inter_metrics::cap_height() * size;
        assert!(((baseline - 900.0) / cap - 0.25).abs() < 0.01, "{u}");
        assert!((b[3] - b[1] - cap).abs() < 1e-9, "{b:?}");
        // Each letter's x is the one the layout gave, in the markup.
        let pl = crate::effects::text_behind::layout(
            &crate::effects::TextBehindParams {
                text: "Sa Pa".into(),
                kicker: Some("Lào Cai".into()),
                colour: "#ffffff".into(),
            },
            900.0,
            (1080, 1920),
        )
        .unwrap();
        assert!(
            html.contains(&format!(
                r#"<text id="fx0l3" class="t" x="{:.2}" y="{:.2}""#,
                pl.letters[3].1, pl.baseline
            )),
            "{html}"
        );
        assert!(
            html.contains(
                ".tbs .t{font-weight:900;font-variation-settings:\"wght\" 900,\"opsz\" 32}"
            ),
            "{html}"
        );
    }

    #[test]
    fn text_behind_without_its_cutout_or_a_stray_cutout_is_refused_before_writing() {
        let src = tempfile::tempdir().unwrap();
        let good = behind(src.path(), 3, 2, serde_json::json!({"text": "SKY"}));
        let with = |f: &dyn Fn(&mut Timeline)| {
            let mut t = good.clone();
            f(&mut t);
            t
        };
        let stray = Foreground {
            path: src.path().join("seg_001-fg.webm"),
            under: Under::Text { head_top: 900.0 },
        };
        let head_top = |y: f64| {
            move |t: &mut Timeline| {
                t.segments[1].foreground.as_mut().unwrap().under = Under::Text { head_top: y }
            }
        };
        for (n, (t, want)) in [
            (
                with(&|t| t.segments[1].foreground = None),
                "segment 2 is under effect 1 (text-behind-subject over slots 2-2) but has no foreground clip",
            ),
            (
                with(&|t| t.segments[0].foreground = Some(stray.clone())),
                "segment 1 has a foreground clip, but no effect that draws a cutout \
                 (text-behind-subject, subject-pop, freeze-title) is over it",
            ),
            (with(&head_top(f64::NAN)), "segment 2's head top NaN"),
            (
                with(&|t| t.segments[1].foreground.as_mut().unwrap().path = src.path().join("fg.mov")),
                "is not a .webm",
            ),
            (
                with(&head_top(300.0)),
                "the head top at y 300 leaves less than",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let comp = src.path().join(format!("comp-{n}"));
            let err = write(&t, &comp).unwrap_err();
            assert!(err.to_string().contains(want), "{n}: {err}");
            assert!(!comp.exists(), "{n}: wrote {comp:?}");
        }
    }

    /// Per time: the text host's visibility and background, the scrim's
    /// opacity, each letter's [translate y, opacity] and the kicker's first
    /// letter's.
    const BEHIND: &str = "(()=>{const h=hosts.fx0, n=FX[0].letters.length;\
        const st=e=>[Number((e.attrs.transform??'translate(0 NaN)').split(' ')[1].slice(0,-1)),Number(e.attrs.opacity)];\
        return {vis:h.style.visibility,bg:h.style.background??null,scrim:Number(hosts.fx0s.style.opacity),\
        text:FX[0].letters.map(id=>hosts[id].textContent).join(''),\
        l:FX[0].letters.map(id=>st(hosts[id])),k:FX[0].kletters.length?st(hosts[FX[0].kletters[0]]):null};})()";

    #[test]
    fn text_behind_on_a_later_slot_nests_the_same_and_plays_its_motion() {
        let src = tempfile::tempdir().unwrap();
        let comp = tempfile::tempdir().unwrap();
        // Slot 4 of 5: reel 3 to 5 s, a crossfade into it.
        let mut t = behind(
            src.path(),
            5,
            4,
            serde_json::json!({"text": "SKY", "kicker": "Ha Giang"}),
        );
        t.segments[2].extra = 0.5;
        t.segments[3].joint = Joint::Crossfade;
        write(&t, comp.path()).unwrap();
        let html = check_nesting(comp.path(), 4);
        // The host is a descendant of p3, so the crossfade into slot 4 fades
        // the text with the picture.
        assert!(panel_markup(&html, 3).contains("id=\"fx0\""), "{html}");
        let m = crate::effects::text_behind::motion(2.0, 3, true);
        let landed = 3.0 + m.text_landed(3).max(m.kicker_landed()) + 0.01;
        let times = [
            2.9,
            3.0,
            3.0 + m.start + 0.1,
            landed,
            3.0 + m.exit_at + 0.1,
            4.999,
            5.0,
        ];
        let Some(out) = run_page(comp.path(), 5, &times, BEHIND) else {
            return;
        };
        let at = |i: usize| &out[i];
        let l = |i: usize, n: usize, k: usize| at(i)["l"][n][k].as_f64().unwrap();
        // Hidden before the slot, and from its visible end on.
        for i in [0, 6] {
            assert_eq!(at(i)["vis"], "hidden", "{i}: {out}");
        }
        assert_eq!(at(1)["vis"], "visible", "{out}");
        assert_eq!(at(1)["bg"], "transparent", "the font guard fired: {out}");
        assert_eq!(at(1)["text"], "SKY");
        // At the slot's start: every letter 260 px down and transparent.
        for n in 0..3 {
            assert_eq!((l(1, n, 0), l(1, n, 1)), (260.0, 0.0), "{out}");
        }
        assert_eq!(at(1)["scrim"], 0.0);
        // Rising left to right.
        assert!(l(2, 0, 0) < l(2, 1, 0) && l(2, 1, 0) < 260.0, "{out}");
        assert!(l(2, 0, 1) > 0.0 && l(2, 2, 1) < l(2, 0, 1), "{out}");
        // The kicker lags the letters.
        assert!(at(2)["k"][1].as_f64().unwrap() < l(2, 0, 1), "{out}");
        // Landed: in place and opaque, the kicker too.
        for n in 0..3 {
            assert!(l(3, n, 0).abs() < 0.5 && l(3, n, 1) > 0.99, "{out}");
        }
        assert!(at(3)["k"][1].as_f64().unwrap() > 0.99, "{out}");
        assert!(at(3)["scrim"].as_f64().unwrap() > 0.99, "{out}");
        // Leaving: sinking and fading; gone by the visible end.
        assert!(l(4, 0, 0) > 0.0 && l(4, 0, 1) < 1.0, "{out}");
        assert!(l(5, 0, 1) < 0.02, "{out}");
    }

    /// Per time: the title host's visibility and background, the scrim's
    /// opacity, and each line's words (text and transform).
    const TITLE: &str = "(()=>{const h=hosts.fx0, block=h.children[0].children[0];\
        return {vis:h.style.visibility,bg:h.style.background??null,scrim:Number(block.children[0].style.opacity),\
        lines:block.children.slice(1).map(r=>r.children.map(c=>[c.children[0].textContent,c.children[0].style.transform??null]))};})()";

    #[test]
    fn the_title_rises_in_holds_and_leaves_before_its_range_ends() {
        let src = tempfile::tempdir().unwrap();
        let comp = tempfile::tempdir().unwrap();
        let mut t = three(src.path());
        // Slots 2-3: reel 1.0 to 4.5 s.
        t.effects = vec![title_over(
            2,
            3,
            serde_json::json!({"text": "Kashmir in winter", "subtitle": "2026", "position": "top"}),
        )];
        write(&t, comp.path()).unwrap();
        let times = [0.5, 1.0, 1.1, 1.6, 2.5, 4.3, 4.49, 4.5, 5.0];
        let Some(out) = run_page(comp.path(), 3, &times, TITLE) else {
            return;
        };
        let at = |i: usize| &out[i];
        let y = |i: usize, line: usize, word: usize| -> f64 {
            let tr = at(i)["lines"][line][word][1]
                .as_str()
                .unwrap_or_else(|| panic!("{out}"));
            tr.trim_start_matches("translateY(")
                .trim_end_matches("%)")
                .parse()
                .unwrap()
        };
        let words: Vec<_> = at(4)["lines"][0]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| w[0].as_str().unwrap().to_string())
            .collect();
        assert_eq!(words, ["Kashmir", "in", "winter"]);
        assert_eq!(at(4)["lines"][1][0][0], "2026");

        // Hidden before the range, and from its end on.
        for i in [0, 7, 8] {
            assert_eq!(at(i)["vis"], "hidden", "{i}: {out}");
        }
        // At the start: shown, every word still below its clip.
        assert_eq!(at(1)["vis"], "visible");
        assert_eq!(at(1)["bg"], "transparent", "the font guard fired: {out}");
        assert_eq!(y(1, 0, 0), 110.0);
        assert_eq!(at(1)["scrim"], 0.0);
        // 0.1 s in: the first word well on its way, later ones behind it,
        // the subtitle not started.
        assert!(y(2, 0, 0) < y(2, 0, 1) && y(2, 0, 1) < y(2, 0, 2), "{out}");
        assert!(y(2, 0, 0) < 40.0, "{out}");
        assert_eq!(y(2, 1, 0), 110.0);
        // 0.6 s in: the title has landed; the subtitle is rising.
        assert!(y(3, 0, 0).abs() < 0.5 && y(3, 0, 2).abs() < 2.0, "{out}");
        assert!(y(3, 1, 0) > 0.5 && y(3, 1, 0) < 50.0, "{out}");
        // Mid-range: everything at rest, the scrim fully up.
        for (line, word) in [(0, 0), (0, 1), (0, 2), (1, 0)] {
            assert!(y(4, line, word).abs() < 1e-9, "{out}");
        }
        assert_eq!(at(4)["scrim"], 1.0);
        // Leaving upward over the last 0.25 s.
        assert!(y(5, 0, 0) < 0.0 && y(5, 0, 0) > -110.0, "{out}");
        assert!(y(6, 0, 0) < y(5, 0, 0), "{out}");
        assert!(at(5)["scrim"].as_f64().unwrap() < 1.0);
    }

    /// `n` 1080x1920 `.mov` segments in `dir` joined by cuts, segment `slot`
    /// (1-based) 2 s long under a subject-pop with `params`, with its cutout
    /// and its treated copy; the others 1 s.
    fn pop(dir: &Path, n: usize, slot: usize, params: serde_json::Value) -> Timeline {
        let p = dir.join("seg.mov");
        std::fs::write(&p, b"x").unwrap();
        let fg = dir.join(format!("seg_{:03}-fg.webm", slot - 1));
        std::fs::write(&fg, b"cutout").unwrap();
        let bg = dir.join(format!("seg_{:03}-bg.mov", slot - 1));
        std::fs::write(&bg, b"treated").unwrap();
        let mut segments: Vec<Segment> =
            (0..n).map(|_| segment(&p, 1.0, 0.0, Joint::Cut)).collect();
        segments[slot - 1].visible = 2.0;
        segments[slot - 1].foreground = Some(Foreground {
            path: fg,
            under: Under::Treated(bg),
        });
        Timeline {
            width: 1080,
            height: 1920,
            fps: 30,
            segments,
            effects: vec![EffectUse {
                effect: crate::effects::Effect::new(EffectKind::SubjectPop, params).unwrap(),
                first: slot,
                last: slot,
                seed: 0,
            }],
            fade_out: 0.0,
            beats: None,
        }
    }

    #[test]
    fn subject_pop_stacks_panel_treated_copy_and_cutout_inside_its_slot() {
        let src = tempfile::tempdir().unwrap();
        let comp = tempfile::tempdir().unwrap();
        let t = pop(src.path(), 3, 2, serde_json::json!({"background": "blur"}));
        write(&t, comp.path()).unwrap();
        let html = read(&comp.path().join("index.html"));
        let p = panel_markup(&html, 1);
        let (v, host, b, f) = (
            p.find("<video id=\"v1\"").expect("footage"),
            p.find("<div id=\"fx0\" class=\"fx sp\"")
                .expect("the host in the panel"),
            p.find("<video id=\"b1\"").expect("treated copy"),
            p.find("<video id=\"f1\"").expect("cutout"),
        );
        assert!(v < host && host < b && b < f, "{p}");
        let tags = videos(&html);
        let tag = |id: &str| {
            *tags
                .iter()
                .find(|t| t.contains(&format!("id=\"{id}\"")))
                .unwrap_or_else(|| panic!("no {id}"))
        };
        let (footage, treated, cutout) = (tag("v1"), tag("b1"), tag("f1"));
        for a in ["data-start", "data-duration"] {
            assert_eq!(attr(footage, a), attr(treated, a), "{a}");
            assert_eq!(attr(footage, a), attr(cutout, a), "{a}");
        }
        assert_eq!(
            (attr(footage, "data-start"), attr(footage, "data-duration")),
            ("1", "2")
        );
        assert_eq!(attr(treated, "src"), "assets/001-bg.mov");
        assert_eq!(attr(cutout, "src"), "assets/001-fg.webm");
        for clip in [treated, cutout] {
            assert!(clip.contains(" muted playsinline "), "{clip}");
            let track = attr(clip, "data-track-index");
            assert_eq!(
                tags.iter()
                    .filter(|t| attr(t, "data-track-index") == track)
                    .count(),
                1,
                "{tags:?}"
            );
        }
        // Both clips are linked beside the segments.
        assert_eq!(read(&comp.path().join("assets/001-bg.mov")), "treated");
        assert_eq!(read(&comp.path().join("assets/001-fg.webm")), "cutout");
        // Every asset by relative path, and no URL anywhere.
        for (at, _) in html.match_indices(" src=\"") {
            let rel = &html[at + 6..];
            assert!(
                ["assets/", "effects/", "runtime.js", "fonts/"]
                    .iter()
                    .any(|p| rel.starts_with(p)),
                "{}",
                &rel[..rel.find('"').unwrap()]
            );
        }
        let runtime = read(&comp.path().join("runtime.js"));
        let module = read(&comp.path().join("effects/subject-pop.js"));
        assert_eq!(module, EffectKind::SubjectPop.module());
        for (name, text) in [
            ("index.html", &html),
            ("runtime.js", &runtime),
            ("module", &module),
        ] {
            assert!(
                !text.contains("http://") && !text.contains("https://"),
                "{name} names a URL"
            );
        }
        // Not in the effects layer.
        let layer = &html[html.find("<div id=\"effects\"").unwrap()..];
        let layer = &layer[..layer.find("</div>\n").unwrap()];
        assert!(!layer.contains("fx0"), "{layer}");
        // The effect's CSS (its host, the page's style, its module) blurs
        // and filters nothing: ffmpeg made the treated copy.
        let style = &html[html.find("<style>").unwrap()..html.find("</style>").unwrap()];
        for (name, text) in [("host", &p[host..f]), ("style", style), ("module", &module)] {
            for banned in ["filter", "blur", "text-shadow", "textShadow"] {
                assert!(!text.contains(banned), "the {name} uses {banned}: {text}");
            }
        }
        assert!(!style.contains(".tbs"), "{style}");
        let u = &fx(&html)[0];
        assert_eq!(u["id"], "subject-pop");
        assert_eq!(
            (u["start"].clone(), u["end"].clone()),
            (1.0.into(), 3.0.into())
        );
        assert_eq!(
            (u["fade_at"].clone(), u["fade_secs"].clone()),
            (0.2.into(), 0.4.into())
        );
        assert_eq!(
            u["params"],
            serde_json::json!({"background": "blur", "amount": 0.6})
        );
    }

    #[test]
    fn a_foreground_clip_goes_with_either_cutout_effect() {
        let src = tempfile::tempdir().unwrap();
        let behind = behind(src.path(), 3, 2, serde_json::json!({"text": "SKY"}));
        let popped = pop(src.path(), 3, 2, serde_json::json!({"background": "dim"}));
        for (n, t) in [&behind, &popped].into_iter().enumerate() {
            write(t, &src.path().join(format!("ok-{n}"))).unwrap();
        }
        let with = |good: &Timeline, f: &dyn Fn(&mut Timeline)| {
            let mut t = good.clone();
            f(&mut t);
            t
        };
        let treated = |t: &Timeline| t.segments[1].foreground.clone().unwrap();
        let under = |u: Under| {
            move |t: &mut Timeline| t.segments[1].foreground.as_mut().unwrap().under = u.clone()
        };
        for (n, (t, want)) in [
            (
                with(&popped, &|t| t.segments[0].foreground = Some(treated(t))),
                "segment 1 has a foreground clip, but no effect that draws a cutout \
                 (text-behind-subject, subject-pop, freeze-title) is over it",
            ),
            (
                with(&popped, &|t| t.segments[1].foreground = None),
                "segment 2 is under effect 1 (subject-pop over slots 2-2) but has no foreground clip",
            ),
            (
                with(&popped, &under(Under::Text { head_top: 900.0 })),
                "segment 2 is under effect 1 (subject-pop over slots 2-2), but its foreground clip \
                 was made for another effect",
            ),
            (
                with(&behind, &under(Under::Treated(src.path().join("seg_001-bg.mov")))),
                "segment 2 is under effect 1 (text-behind-subject over slots 2-2), but its \
                 foreground clip was made for another effect",
            ),
            (
                with(&popped, &under(Under::Treated(src.path().join("seg_001-bg.mp4")))),
                "seg_001-bg.mp4) is not a .mov like its segment",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let comp = src.path().join(format!("comp-{n}"));
            let err = write(&t, &comp).unwrap_err();
            assert!(err.to_string().contains(want), "{n}: {err}");
            assert!(!comp.exists(), "{n}: wrote {comp:?}");
        }
    }

    #[test]
    fn subject_pop_fades_its_treated_copy_in_just_after_the_slot_opens() {
        let src = tempfile::tempdir().unwrap();
        let comp = tempfile::tempdir().unwrap();
        // Slot 2 of 3: reel 1 to 3 s.
        let t = pop(src.path(), 3, 2, serde_json::json!({"background": "mono"}));
        write(&t, comp.path()).unwrap();
        let times = [
            0.5,
            1.0,
            1.15,
            1.25,
            1.4,
            1.5,
            1.6,
            2.0,
            3.0 - 1.0 / 30.0,
            3.5,
        ];
        let Some(out) = run_page(comp.path(), 3, &times, "Number(hosts.fx0.style.opacity)") else {
            return;
        };
        let o: Vec<f64> = out
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_f64().unwrap())
            .collect();
        // As filmed before the slot, at its start and 0.15 s in.
        assert_eq!(&o[..3], [0.0, 0.0, 0.0], "{o:?}");
        // Fading in from 0.2 s, by 0.6 s fully in, and staying in.
        assert!(o[3] > 0.0 && o[3] < 1.0, "{o:?}");
        assert!(o[4] > 0.0 && o[4] < 1.0, "{o:?}");
        assert_eq!(&o[6..], [1.0, 1.0, 1.0, 1.0], "{o:?}");
        assert!(o.windows(2).all(|w| w[0] <= w[1]), "{o:?}");
    }

    /// Five 1080x1920 segments in `dir` of 1, 2, 2, 2 and 1 s (reel starts
    /// 0, 1, 3, 5 and 7 s), a crossfade into slot 2 and a slide out of slot
    /// 4, segment 3 with a face at x 0.3, a beat every 0.5 s, and a punch-in
    /// with `params` over slots 2-4.
    fn punched(dir: &Path, params: serde_json::Value) -> Timeline {
        let p = dir.join("seg.mov");
        std::fs::write(&p, b"x").unwrap();
        let mut segments: Vec<Segment> = [1.0, 2.0, 2.0, 2.0, 1.0]
            .iter()
            .map(|&v| segment(&p, v, 0.0, Joint::Cut))
            .collect();
        segments[0].extra = 0.5;
        segments[1].joint = Joint::Crossfade;
        segments[3].extra = 0.4;
        segments[4].joint = Joint::Slide;
        segments[2].focus = Some(0.3);
        Timeline {
            width: 1080,
            height: 1920,
            fps: 30,
            segments,
            effects: vec![EffectUse {
                effect: crate::effects::Effect::new(EffectKind::PunchIn, params).unwrap(),
                first: 2,
                last: 4,
                seed: 0,
            }],
            fade_out: 0.0,
            beats: Some((0..=16).map(|i| f64::from(i) * 0.5).collect()),
        }
    }

    /// The line of `html` that starts with `prefix`.
    fn line<'a>(html: &'a str, prefix: &str) -> &'a str {
        html.lines()
            .find(|l| l.starts_with(prefix))
            .unwrap_or_else(|| panic!("no {prefix} line"))
    }

    #[test]
    fn a_punch_in_writes_its_hits_and_origins_as_data_and_leaves_the_markup_alone() {
        let src = tempfile::tempdir().unwrap();
        let comp = tempfile::tempdir().unwrap();
        let t = punched(src.path(), serde_json::json!({}));
        let notes = write(&t, comp.path()).unwrap();
        assert!(notes.is_empty(), "{notes:?}");
        let html = read(&comp.path().join("index.html"));
        let plain_dir = tempfile::tempdir().unwrap();
        let plain = Timeline {
            effects: vec![],
            ..t.clone()
        };
        write(&plain, plain_dir.path()).unwrap();
        let without = read(&plain_dir.path().join("index.html"));
        // Every panel, the windows and the joints as without the effect.
        for i in 0..5 {
            assert_eq!(panel_markup(&html, i), panel_markup(&without, i), "p{i}");
        }
        for prefix in ["const S=", "const J="] {
            assert_eq!(line(&html, prefix), line(&without, prefix));
        }
        assert!(line(&html, "const J=").contains(r#"k:"fade""#), "{html}");
        assert!(
            line(&html, "const J=").contains(r#"k:"slideleft""#),
            "{html}"
        );

        let u = &fx(&html)[0];
        assert_eq!(u["id"], "punch-in");
        assert_eq!(
            (u["start"].clone(), u["end"].clone()),
            (1.0.into(), 7.0.into())
        );
        let slots = u["slots"].as_array().unwrap();
        let field = |key: &str| -> Vec<serde_json::Value> {
            slots.iter().map(|s| s[key].clone()).collect()
        };
        // The zoom applies to the covered slots' own footage only.
        assert_eq!(field("panel"), ["p1", "p2", "p3"]);
        assert_eq!(field("video"), ["v1", "v2", "v3"]);
        // Every other beat after each cut, never the cut's own.
        assert_eq!(
            field("hits"),
            [
                serde_json::json!([2.0]),
                serde_json::json!([4.0]),
                serde_json::json!([6.0])
            ]
        );
        // About the face (its x, shape-split's face height) or the centre.
        let y = crate::effects::shape_split::FACE_Y;
        assert_eq!(
            field("origin"),
            [
                serde_json::json!([50.0, 50.0]),
                serde_json::json!([30.0, y]),
                serde_json::json!([50.0, 50.0])
            ]
        );
        // Each slot's footage window, the slide's overlap included.
        assert_eq!(field("start"), [1.0, 3.0, 5.0]);
        assert_eq!(field("until"), [3.0, 5.0, 7.4]);
        // Pulse: each hit zooms in to 1.12 and back.
        for s in slots {
            let m = s["moves"].as_array().unwrap();
            assert_eq!(m.len(), 2, "{s}");
            assert_eq!(m[0]["at"], s["hits"][0], "{s}");
            assert_eq!(
                (m[0]["to"].clone(), m[0]["ease"].clone()),
                (1.12.into(), "expoOut".into())
            );
            assert_eq!(
                (m[1]["to"].clone(), m[1]["ease"].clone()),
                (1.0.into(), "power3Out".into())
            );
        }

        assert!(
            html.contains("<script src=\"runtime.js\"></script>\n<script src=\"effects/punch-in.js\"></script>\n"),
            "{html}"
        );
        let runtime = read(&comp.path().join("runtime.js"));
        let module = read(&comp.path().join("effects/punch-in.js"));
        assert_eq!(module, EffectKind::PunchIn.module());
        for (name, text) in [
            ("index.html", &html),
            ("runtime.js", &runtime),
            ("module", &module),
        ] {
            assert!(
                !text.contains("http://") && !text.contains("https://"),
                "{name} names a URL"
            );
        }
        // A transform, not a CSS filter: nothing that changes between renders.
        let style = &html[html.find("<style>").unwrap()..html.find("</style>").unwrap()];
        for (name, text) in [("style", style), ("module", &module)] {
            for banned in ["filter", "blur", "text-shadow", "textShadow"] {
                assert!(!text.contains(banned), "the {name} uses {banned}");
            }
        }
        // Its host sits in the effects layer and draws nothing.
        assert!(
            html.contains(r#"<div id="effects" style="position:absolute;inset:0;z-index:6;pointer-events:none"><div id="fx0" class="fx"></div></div>"#),
            "{html}"
        );
    }

    #[test]
    fn a_punch_in_without_beats_or_hits_is_refused_and_a_hitless_slot_is_noted() {
        let src = tempfile::tempdir().unwrap();
        let good = punched(src.path(), serde_json::json!({}));
        let with = |f: &dyn Fn(&mut Timeline)| {
            let mut t = good.clone();
            f(&mut t);
            t
        };
        for (n, (t, want)) in [
            (with(&|t| t.beats = None), "this reel has no beat grid"),
            (
                with(&|t| {
                    t.effects[0] = EffectUse {
                        effect: crate::effects::Effect::new(
                            EffectKind::PunchIn,
                            serde_json::json!({"every": 4}),
                        )
                        .unwrap(),
                        ..t.effects[0].clone()
                    }
                }),
                "effect 1 (punch-in over slots 2-4): no slot gets a hit",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let comp = src.path().join(format!("comp-{n}"));
            let err = write(&t, &comp).unwrap_err();
            assert!(matches!(err, Error::InvalidEffect { .. }), "{n}: {err}");
            assert!(err.to_string().contains(want), "{n}: {err}");
            assert!(!comp.exists(), "{n}: wrote {comp:?}");
        }
        let comp = src.path().join("unsorted");
        let err = write(&with(&|t| t.beats = Some(vec![0.5, f64::NAN])), &comp).unwrap_err();
        assert!(matches!(err, Error::InvalidTimeline { .. }), "{err}");
        assert!(err.to_string().contains("beat 2 at NaN s"), "{err}");
        let err = write(&with(&|t| t.beats = Some(vec![1.0, 0.5])), &comp).unwrap_err();
        assert!(err.to_string().contains("beat 2 at 0.5 s"), "{err}");
        assert!(!comp.exists());
        // Slot 3 cut to 1 s holds one beat after its cut: no hit with every
        // 2, which is fine, and said.
        let comp = src.path().join("short");
        let notes = write(&with(&|t| t.segments[2].visible = 1.0), &comp).unwrap();
        assert_eq!(
            notes,
            [
                "effect 1 (punch-in over slots 2-4): slot(s) 3 get no hit (no beat for it after the \
              cut and before the slot's last 0.15 s), so they play without a zoom"
            ]
        );
        let u = &fx(&read(&comp.join("index.html")))[0];
        assert_eq!(u["slots"][1]["hits"], serde_json::json!([]));
        assert_eq!(u["slots"][1]["moves"], serde_json::json!([]));
    }

    /// Per time: each footage's transform (null where the effect never
    /// touched it), each panel's overflow and slot 3's transform origin.
    const PUNCH: &str = "({v:[0,1,2,3,4].map(i=>hosts['v'+i]?.style.transform??null),\
        o:hPanels.map(p=>p.style.overflow??null),org:hosts.v2.style.transformOrigin})";

    fn scale_of(v: &serde_json::Value) -> f64 {
        v.as_str()
            .and_then(|s| s.strip_prefix("scale("))
            .and_then(|s| s.strip_suffix(')'))
            .unwrap_or_else(|| panic!("not a scale: {v}"))
            .parse()
            .unwrap()
    }

    #[test]
    fn render_at_pulses_on_each_hit_and_leaves_the_footage_alone_between_them() {
        let src = tempfile::tempdir().unwrap();
        let comp = tempfile::tempdir().unwrap();
        let t = punched(src.path(), serde_json::json!({"scale": 1.2}));
        write(&t, comp.path()).unwrap();
        // Slot 2's hit at 2 s: up by 2.06, back to 1 by 2.6 (60% of the gap
        // to its end at 3 s). Slot 3's at 4 s, back by 4.6.
        let times = [0.5, 1.2, 1.99, 2.03, 2.06, 2.3, 2.61, 2.65, 4.7, 8.0];
        let Some(out) = run_page(comp.path(), 5, &times, PUNCH) else {
            return;
        };
        let v = |i: usize, slot: usize| out[i]["v"][slot].clone();
        let o = |i: usize, panel: usize| out[i]["o"][panel].clone();
        assert_eq!(out[0]["org"], "30% 40%", "{out}");
        // The slots outside the range are never touched.
        for i in 0..times.len() {
            assert_eq!(v(i, 0), serde_json::Value::Null, "{out}");
            assert_eq!(v(i, 4), serde_json::Value::Null, "{out}");
            assert_eq!(o(i, 0), serde_json::Value::Null, "{out}");
        }
        // Before the slot, and inside it before its first hit: as filmed.
        for i in [0, 1, 2] {
            assert_eq!(v(i, 1), "none", "{i}: {out}");
            assert_eq!(o(i, 1), "", "{i}: {out}");
        }
        // Rising, at its peak, on the way back: zoomed and clipped.
        let (rising, peak, back) = (scale_of(&v(3, 1)), scale_of(&v(4, 1)), scale_of(&v(5, 1)));
        assert!(rising > 1.0 && rising < peak, "{out}");
        assert!((peak - 1.2).abs() < 1e-9, "{out}");
        assert!(back > 1.0 && back < peak, "{out}");
        for i in [3, 4, 5] {
            assert_eq!(o(i, 1), "hidden", "{i}: {out}");
        }
        // Back to its size by 60% of the gap, and left alone after.
        for i in [6, 7] {
            assert_eq!(v(i, 1), "none", "{i}: {out}");
            assert_eq!(o(i, 1), "", "{i}: {out}");
        }
        // Between slot 3's hits and past the range.
        assert_eq!(v(8, 2), "none", "{out}");
        assert_eq!(v(9, 3), "none", "{out}");
    }

    #[test]
    fn render_at_punches_in_holds_and_punches_back_out() {
        let src = tempfile::tempdir().unwrap();
        let comp = tempfile::tempdir().unwrap();
        // Every beat: slot 2's hits at 1.5, 2 and 2.5 s; slot 4's at 5.5, 6
        // and 6.5 s, the last one held through the slide out to 7.4 s.
        let t = punched(
            src.path(),
            serde_json::json!({"style": "punch", "scale": 1.2, "every": 1}),
        );
        write(&t, comp.path()).unwrap();
        let times = [1.45, 1.6, 1.9, 2.1, 2.45, 2.6, 2.99, 3.0, 7.2, 7.4];
        let Some(out) = run_page(comp.path(), 5, &times, PUNCH) else {
            return;
        };
        let v = |i: usize, slot: usize| out[i]["v"][slot].clone();
        assert_eq!(v(0, 1), "none", "before the first hit: {out}");
        assert_eq!(v(1, 1), "scale(1.2)", "snapped in: {out}");
        assert_eq!(v(2, 1), "scale(1.2)", "held: {out}");
        assert_eq!(v(3, 1), "none", "snapped back out: {out}");
        assert_eq!(v(4, 1), "none", "held out: {out}");
        assert_eq!(v(5, 1), "scale(1.2)", "in again: {out}");
        assert_eq!(v(6, 1), "scale(1.2)", "to the slot's end: {out}");
        assert_eq!(v(7, 1), "none", "its footage has stopped: {out}");
        assert_eq!(out[5]["o"][1], "hidden", "{out}");
        assert_eq!(v(8, 3), "scale(1.2)", "held through the slide: {out}");
        assert_eq!(v(9, 3), "none", "past its window: {out}");
    }

    /// Per time: the flash layer's opacity.
    const FLASH: &str = "Number(hosts.flash.style.opacity)";

    #[test]
    fn a_flash_peaks_at_its_cut_fades_out_and_ends_with_its_shot() {
        let src = tempfile::tempdir().unwrap();
        let comp = tempfile::tempdir().unwrap();
        let p = src.path().join("seg.mov");
        std::fs::write(&p, b"x").unwrap();
        // Flashes into slot 2 (at 1 s, full strength over 0.3 s) and slot 3
        // (at 2 s, 0.6 over 0.6 s, but slot 3 lasts only 0.25 s).
        let t = Timeline {
            width: 320,
            height: 180,
            fps: 30,
            segments: vec![
                segment(&p, 1.0, 0.0, Joint::Cut),
                segment(
                    &p,
                    1.0,
                    0.0,
                    Joint::Flash {
                        strength: 1.0,
                        fade: 0.3,
                    },
                ),
                segment(
                    &p,
                    0.25,
                    0.0,
                    Joint::Flash {
                        strength: 0.6,
                        fade: 0.6,
                    },
                ),
                segment(&p, 1.0, 0.0, Joint::Cut),
            ],
            effects: vec![],
            fade_out: 0.0,
            beats: None,
        };
        write(&t, comp.path()).unwrap();
        let html = read(&comp.path().join("index.html"));
        // A cut: no xfade joint, no overlap.
        assert!(html.contains("const J=[];"), "{html}");
        assert!(
            html.contains("const F=[{at:1,d:0.3,s:1,u:2},{at:2,d:0.6,s:0.6,u:2.25}];"),
            "{html}"
        );
        let layer = html.find("<div id=\"flash\"").expect("a flash layer");
        assert!(
            layer > html.find("<div id=\"stage\">").unwrap(),
            "above the stage"
        );
        let times = [0.99, 1.0, 1.15, 1.3, 2.0, 2.2, 2.25, 2.3];
        let Some(out) = run_page(comp.path(), 4, &times, FLASH) else {
            return;
        };
        let o = |i: usize| out[i].as_f64().unwrap();
        assert_eq!(o(0), 0.0, "before the cut: {out}");
        assert_eq!(o(1), 1.0, "the peak, on the cut: {out}");
        assert!((o(2) - 0.5).abs() < 1e-6, "halfway: {out}");
        assert_eq!(o(3), 0.0, "faded out: {out}");
        assert!((o(4) - 0.6).abs() < 1e-9, "{out}");
        assert!((o(5) - 0.4).abs() < 1e-6, "{out}");
        assert_eq!(o(6), 0.0, "clipped where its shot ends: {out}");
        assert_eq!(o(7), 0.0, "{out}");

        // Without a flash the page has neither the layer nor the list.
        let plain = tempfile::tempdir().unwrap();
        write(&three(src.path()), plain.path()).unwrap();
        let html = read(&plain.path().join("index.html"));
        assert!(
            !html.contains("flash") && !html.contains("const F="),
            "{html}"
        );
    }

    /// A flash is a cut, so a covering effect accepts one inside its range,
    /// and the flash layer still draws it.
    #[test]
    fn a_shape_split_over_a_flash_joint_writes_and_draws_the_flash() {
        let src = tempfile::tempdir().unwrap();
        let comp = tempfile::tempdir().unwrap();
        let mut t = seven(src.path(), serde_json::json!({}), 0);
        t.segments[2].joint = Joint::Flash {
            strength: 0.6,
            fade: 0.3,
        };
        write(&t, comp.path()).unwrap();
        let html = read(&comp.path().join("index.html"));
        assert!(html.contains("const F=[{at:2,d:0.3,s:0.6,u:3}];"), "{html}");
    }

    #[test]
    fn a_flash_out_of_range_is_refused_naming_the_segment() {
        let src = tempfile::tempdir().unwrap();
        for (strength, fade, want) in [
            (
                1.5,
                0.3,
                "segment 2's joint: a flash's strength is 1.5; it must be 0.1 to 1",
            ),
            (
                0.6,
                0.05,
                "segment 2's joint: a flash's fade is 0.05; it must be 0.1 to 0.6",
            ),
            (f64::NAN, 0.3, "a flash's strength is NaN"),
        ] {
            let mut t = three(src.path());
            t.segments[1].joint = Joint::Flash { strength, fade };
            let comp = src.path().join("comp");
            let err = write(&t, &comp).unwrap_err();
            assert!(matches!(err, Error::InvalidTimeline { .. }), "{err}");
            assert!(err.to_string().contains(want), "{err}");
            assert!(!comp.exists());
        }
    }

    /// `n` segments of 1 s joined by cuts, the last `last` s long under a
    /// freeze-title with `params`, its cutout's head top at y 900.
    fn frozen(dir: &Path, n: usize, last: f64, params: serde_json::Value) -> Timeline {
        let mut t = behind(dir, n, n, serde_json::json!({"text": "x"}));
        t.segments[n - 1].visible = last;
        t.effects[0].effect = crate::effects::Effect::new(EffectKind::FreezeTitle, params).unwrap();
        t
    }

    /// Per time: the title host's and the subtitle host's visibility, the
    /// first letter's [translate y, opacity], the first subtitle letter's
    /// opacity, and the flash layer's opacity.
    const FROZEN: &str = "(()=>{const u=FX[0];\
        const st=e=>[Number((e.attrs.transform??'translate(0 NaN)').split(' ')[1].slice(0,-1)),Number(e.attrs.opacity)];\
        return {vis:hosts.fx0.style.visibility,over:hosts.fx0o.style.visibility,\
        bg:hosts.fx0.style.background??null,\
        text:u.letters.map(id=>hosts[id].textContent).join(''),\
        sub:u.sletters.map(id=>hosts[id].textContent).join(''),\
        l:st(hosts[u.letters[0]]),s:Number(hosts[u.sletters[0]].attrs.opacity),\
        flash:Number(hosts.flash.style.opacity)};})()";

    #[test]
    fn a_freeze_title_draws_its_title_under_the_cutout_and_its_subtitle_over_it() {
        let src = tempfile::tempdir().unwrap();
        let comp = tempfile::tempdir().unwrap();
        // Slot 3 of 3: reel 2 to 5 s, frozen from 3.5 s (frame 45).
        let t = frozen(
            src.path(),
            3,
            3.0,
            serde_json::json!({"text": "Goa", "subtitle": "March 2026"}),
        );
        write(&t, comp.path()).unwrap();
        let html = check_nesting(comp.path(), 3);
        // The subtitle's host sits after the cutout, inside the panel.
        let p = panel_markup(&html, 2);
        let (cutout, over) = (
            p.find("<video id=\"f2\"").unwrap(),
            p.find("<div id=\"fx0o\" class=\"fx tbs\"")
                .expect("subtitle host in the panel"),
        );
        assert!(cutout < over, "{p}");
        assert!(
            html.contains("<script src=\"effects/freeze-title.js\"></script>"),
            "{html}"
        );
        assert_eq!(
            read(&comp.path().join("effects/freeze-title.js")),
            EffectKind::FreezeTitle.module()
        );
        let u = &fx(&html)[0];
        assert_eq!(u["id"], "freeze-title");
        assert_eq!(u["freeze"], 3.5);
        assert_eq!(u["chars"], serde_json::json!(["G", "O", "A"]));
        assert_eq!(u["schars"].as_array().unwrap().len(), 10);
        assert_eq!(u["over"], "fx0o");
        // The freeze's flash, at the default strength and fade, to the end.
        assert!(
            html.contains("const F=[{at:3.5,d:0.3,s:0.6,u:5}];"),
            "{html}"
        );
        let m = crate::effects::text_behind::motion(1.5, 3, true);
        let landed = 3.5 + m.text_landed(3).max(m.kicker_landed());
        assert!(
            landed <= 5.0 - 0.5 + 1e-9,
            "lands before the tail: {landed}"
        );
        let times = [3.49, 3.5, landed + 0.01, 4.999];
        let Some(out) = run_page(comp.path(), 3, &times, FROZEN) else {
            return;
        };
        let at = |i: usize| &out[i];
        assert_eq!(at(0)["vis"], "hidden", "{out}");
        assert_eq!(at(0)["over"], "hidden", "{out}");
        assert_eq!(at(0)["flash"], 0.0, "{out}");
        assert_eq!(at(1)["vis"], "visible", "{out}");
        assert_eq!(at(1)["over"], "visible", "{out}");
        assert_eq!(at(1)["bg"], "transparent", "the font guard fired: {out}");
        assert_eq!(at(1)["text"], "GOA");
        assert_eq!(at(1)["sub"], "MARCH 2026");
        assert_eq!(at(1)["l"], serde_json::json!([260, 0]), "{out}");
        assert_eq!(at(1)["flash"], 0.6, "the freeze flashes: {out}");
        for i in [2, 3] {
            let l = &at(i)["l"];
            assert!(l[0].as_f64().unwrap().abs() < 0.5, "{i}: {out}");
            assert!(l[1].as_f64().unwrap() > 0.99, "{i}: {out}");
            assert!(at(i)["s"].as_f64().unwrap() > 0.99, "{i}: {out}");
        }
        assert_eq!(at(3)["flash"], 0.0, "{out}");
    }

    #[test]
    fn a_freeze_title_off_the_last_slot_or_inside_its_joint_is_refused() {
        let src = tempfile::tempdir().unwrap();
        let p = serde_json::json!({"text": "Goa"});
        // On slot 2 of 3.
        let mut t = frozen(src.path(), 3, 2.0, p.clone());
        t.effects[0].first = 2;
        t.effects[0].last = 2;
        let fg = t.segments[2].foreground.take();
        t.segments[1].foreground = fg;
        let err = write(&t, &src.path().join("a")).unwrap_err();
        assert!(
            err.to_string().contains(
                "effect 1 (freeze-title): slot 2 is not the reel's last (3 slots); a \
                 freeze-title ends the reel: put it on slot 3 or drop the slots after it"
            ),
            "{err}"
        );
        // A 1.5 s hold in a 2 s slot entered by a 0.8 s crossfade.
        let mut t = frozen(src.path(), 3, 2.0, p.clone());
        t.segments[1].extra = 0.8;
        t.segments[2].joint = Joint::Crossfade;
        let err = write(&t, &src.path().join("b")).unwrap_err();
        assert!(
            err.to_string().contains(
                "a hold of 1.50 s does not fit slot 3, which shows 1.20 s after the 0.80 s \
                 transition into it"
            ),
            "{err}"
        );
        // A treated copy under it.
        let mut t = frozen(src.path(), 3, 2.0, p);
        t.segments[2].foreground.as_mut().unwrap().under =
            Under::Treated(src.path().join("seg_002-bg.mov"));
        let err = write(&t, &src.path().join("c")).unwrap_err();
        assert!(
            err.to_string()
                .contains("its foreground clip was made for another effect"),
            "{err}"
        );
        for d in ["a", "b", "c"] {
            assert!(!src.path().join(d).exists());
        }
    }
}
