//! Built-in effects (ADR-0015 decisions 4 and 5).
//!
//! An effect is one variant of [`EffectKind`]: a Rust params type
//! (`deny_unknown_fields`, ranges checked here, a JSON Schema for agents)
//! plus one embedded JS module the composition writer mounts. Nothing is
//! loaded from disk. An [`EffectUse`] anchors an effect to a contiguous
//! range of base-track slots; [`check`] is the one rule set projects and
//! timelines share. An overlay leaves its slots' timing and joints alone
//! (it draws over them or inside their panels); a covering effect composes
//! them itself, so its inner joints must be cuts and every slot in its range
//! keeps playing until the effect covers it ([`holds`]). [`check_beats`]
//! holds the rule for effects that follow the music's beats. A freeze-title
//! ends the reel: [`check`] keeps it on the last slot, its hold inside the
//! slot and clear of the joint into it.

use crate::{Error, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::ops::RangeInclusive;

pub mod freeze_title;
pub mod punch_in;
pub mod shape_split;
pub mod subject_pop;
pub mod text_behind;
pub use freeze_title::FreezeTitleParams;
pub use punch_in::{PunchInParams, Style};
pub use shape_split::{Shape, ShapeSplitParams};
pub use subject_pop::{Background, SubjectPopParams};
pub use text_behind::TextBehindParams;

/// The built-in effects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EffectKind {
    /// Big type over a run of slots.
    Title,
    /// Each slot after the first opens as a geometric panel over the ones
    /// already showing.
    #[serde(rename = "shape-split")]
    ShapeSplit,
    /// Big type set behind the person in one shot.
    #[serde(rename = "text-behind-subject")]
    TextBehindSubject,
    /// The person as filmed over a blurred, grey or dimmed background in
    /// one shot.
    #[serde(rename = "subject-pop")]
    SubjectPop,
    /// The footage of a run of slots zooms in on the music's beats.
    #[serde(rename = "punch-in")]
    PunchIn,
    /// The reel's last shot freezes on one frame, a flash marks it, and a
    /// title rises in behind the person.
    #[serde(rename = "freeze-title")]
    FreezeTitle,
}

/// How an effect relates to the slots it covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// Leaves its slots' timing and joints alone: they play and join as
    /// they would without it, and it draws over them (a title) or inside
    /// their panels (text-behind-subject, subject-pop, punch-in's zoom).
    Overlay,
    /// Composes its slots itself: the joints inside its range are its own,
    /// so they must be cuts, and every slot plays until the effect covers it.
    Covering,
}

/// What an effect accepts, checked when it is added and on every edit.
#[derive(Debug, Clone, PartialEq)]
pub struct Limits {
    /// How many slots one use covers.
    pub slots: RangeInclusive<usize>,
    /// Seconds of each covered slot.
    pub slot_secs: RangeInclusive<f64>,
    /// Seconds of the whole range.
    pub total_secs: RangeInclusive<f64>,
}

impl EffectKind {
    pub const ALL: [EffectKind; 6] = [
        EffectKind::Title,
        EffectKind::ShapeSplit,
        EffectKind::TextBehindSubject,
        EffectKind::SubjectPop,
        EffectKind::PunchIn,
        EffectKind::FreezeTitle,
    ];
    pub const NAMES: &'static str =
        "title, shape-split, text-behind-subject, subject-pop, punch-in, freeze-title";

    /// The effect named `name`, or the valid names.
    pub fn parse(name: &str) -> Result<EffectKind> {
        serde_json::from_value(Value::String(name.to_string())).map_err(|_| Error::InvalidEffect {
            reason: format!("unknown effect {name:?}; valid: {}", Self::NAMES),
        })
    }

    pub fn id(self) -> &'static str {
        match self {
            EffectKind::Title => "title",
            EffectKind::ShapeSplit => "shape-split",
            EffectKind::TextBehindSubject => "text-behind-subject",
            EffectKind::SubjectPop => "subject-pop",
            EffectKind::PunchIn => "punch-in",
            EffectKind::FreezeTitle => "freeze-title",
        }
    }

    /// The newest params version this build draws.
    pub fn version(self) -> u32 {
        match self {
            EffectKind::Title
            | EffectKind::ShapeSplit
            | EffectKind::TextBehindSubject
            | EffectKind::SubjectPop
            | EffectKind::PunchIn
            | EffectKind::FreezeTitle => 1,
        }
    }

    /// How the effect relates to the slots it covers.
    pub fn role(self) -> Role {
        match self {
            EffectKind::Title
            | EffectKind::TextBehindSubject
            | EffectKind::SubjectPop
            | EffectKind::PunchIn
            | EffectKind::FreezeTitle => Role::Overlay,
            EffectKind::ShapeSplit => Role::Covering,
        }
    }

    /// Whether the composition needs to know where each covered slot's face
    /// sits ([`crate::compose::Segment::focus`]): a shape-split keeps faces
    /// inside their shapes, a punch-in zooms about them.
    pub fn places_faces(self) -> bool {
        match self {
            EffectKind::ShapeSplit | EffectKind::PunchIn => true,
            EffectKind::Title
            | EffectKind::TextBehindSubject
            | EffectKind::SubjectPop
            | EffectKind::FreezeTitle => false,
        }
    }

    /// Whether the effect draws its slot's person cutout: its slot must be
    /// cover-framed, its footage is matted, and its segment carries a
    /// foreground clip. A cutout effect covers exactly one slot
    /// ([`EffectKind::limits`]), which [`cutout_uses`] relies on.
    pub fn cutout(self) -> bool {
        match self {
            EffectKind::TextBehindSubject | EffectKind::SubjectPop | EffectKind::FreezeTitle => {
                true
            }
            EffectKind::Title | EffectKind::ShapeSplit | EffectKind::PunchIn => false,
        }
    }

    pub fn summary(self) -> &'static str {
        match self {
            EffectKind::Title => {
                "Bold title (and optional accent-coloured subtitle) over a run of slots: words \
                 rise in from a clipped line, staggered, then leave upward just before the \
                 range ends; a dark gradient scrim keeps it legible; drawn inside the safe zone."
            }
            EffectKind::ShapeSplit => {
                "Covering: composes its slots itself. The first slot fills the frame; each later \
                 slot opens at its own reel start (its beat) as a geometric panel over the ones \
                 already showing (a wedge, slanted slices, a shatter from the centre, an iris), \
                 its footage settling from a slight zoom while a stroke draws along the new \
                 split. Faces are kept inside their shapes where an arrangement allows. The \
                 joints inside the range must be cuts."
            }
            EffectKind::TextBehindSubject => {
                "One huge upper-case line (a place name) set behind the person in one \
                 cover-framed shot: the letters rise in, staggered, into the open band above \
                 the head, which covers their lower quarter, with an optional small kicker \
                 line above; they leave just before the slot ends. Needs a person, room above \
                 the head and a plain band there (open sky, a plain wall): adding it, changing its \
                 params, or a swap, retime or rotate of its slot checks a few frames; a recipe's \
                 plan and the render check every frame."
            }
            EffectKind::SubjectPop => {
                "The person stays as filmed while the background behind them blurs, turns grey \
                 or dims, fading in just after the slot opens, in one cover-framed shot. Needs \
                 one person who does not fill the frame: adding it, changing its params, or a \
                 swap, retime or rotate of its slot checks a few frames; the render checks \
                 every frame."
            }
            EffectKind::PunchIn => {
                "The footage of a run of slots zooms in on the music's beats between the cuts: \
                 a quick pulse in and back out on each hit, or a punch that snaps in and holds, \
                 then snaps back out. Hits land on every Nth beat after each slot's cut, never \
                 on the cut itself or in a slot's last 0.15 s, about the slot's face where it \
                 has face data, else the frame's centre. Needs the reel's beat grid (a reel \
                 planned with music); a range with no hit at all is refused with the reason. \
                 Retimes, swaps and reorders move the hits on the next render."
            }
            EffectKind::FreezeTitle => {
                "Ends the reel: over the last slot's last `hold` seconds (default 1.5, 1 to 3) \
                 the footage freezes on one frame, a white flash marks the freeze, and a big \
                 upper-case title rises in behind the person matted from that frame, with an \
                 optional subtitle fading in at the bottom of the safe zone, over the person. \
                 The title is sized from its length and the frame's width, so it never wraps \
                 or leaves the frame. Only on the reel's last slot (cover-framed), and the \
                 freeze must come after the transition into it. Needs a person and room above \
                 the head on the freeze frame, and a plain band behind the title there: adding \
                 it, changing its params, or a swap, retime or rotate of its slot checks that \
                 frame, and the render checks it again."
            }
        }
    }

    pub fn limits(self) -> Limits {
        match self {
            EffectKind::Title => Limits {
                slots: 1..=12,
                slot_secs: 0.0..=12.0,
                total_secs: 1.5..=12.0,
            },
            EffectKind::ShapeSplit => Limits {
                slots: 3..=10,
                slot_secs: 0.25..=3.0,
                total_secs: 0.75..=10.0,
            },
            EffectKind::TextBehindSubject => Limits {
                slots: 1..=1,
                slot_secs: 1.5..=6.0,
                total_secs: 1.5..=6.0,
            },
            EffectKind::SubjectPop => Limits {
                slots: 1..=1,
                slot_secs: 1.0..=8.0,
                total_secs: 1.0..=8.0,
            },
            EffectKind::PunchIn => Limits {
                slots: 1..=16,
                slot_secs: 0.0..=30.0,
                total_secs: 0.0..=30.0,
            },
            EffectKind::FreezeTitle => Limits {
                slots: 1..=1,
                slot_secs: 1.0..=12.0,
                total_secs: 1.0..=12.0,
            },
        }
    }

    /// The JSON Schema of this effect's params.
    pub fn params_schema(self) -> Value {
        let schema = match self {
            EffectKind::Title => schemars::schema_for!(TitleParams),
            EffectKind::ShapeSplit => schemars::schema_for!(ShapeSplitParams),
            EffectKind::TextBehindSubject => schemars::schema_for!(TextBehindParams),
            EffectKind::SubjectPop => schemars::schema_for!(SubjectPopParams),
            EffectKind::PunchIn => schemars::schema_for!(PunchInParams),
            EffectKind::FreezeTitle => schemars::schema_for!(FreezeTitleParams),
        };
        serde_json::to_value(schema).expect("a schema serializes")
    }

    /// The embedded module that registers this effect with the runtime.
    pub(crate) fn module(self) -> &'static str {
        match self {
            EffectKind::Title => include_str!("../effects/title.js"),
            EffectKind::ShapeSplit => include_str!("../effects/shape-split.js"),
            EffectKind::TextBehindSubject => include_str!("../effects/text-behind-subject.js"),
            EffectKind::SubjectPop => include_str!("../effects/subject-pop.js"),
            EffectKind::PunchIn => include_str!("../effects/punch-in.js"),
            EffectKind::FreezeTitle => include_str!("../effects/freeze-title.js"),
        }
    }
}

impl std::fmt::Display for EffectKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.id())
    }
}

/// An effect with its checked params.
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    Title(TitleParams),
    ShapeSplit(ShapeSplitParams),
    TextBehindSubject(TextBehindParams),
    SubjectPop(SubjectPopParams),
    PunchIn(PunchInParams),
    FreezeTitle(FreezeTitleParams),
}

impl Effect {
    /// Parse and check `params` for `kind`. Errors name the effect and the
    /// field.
    pub fn new(kind: EffectKind, params: Value) -> Result<Effect> {
        let invalid = |reason: String| Error::InvalidEffect {
            reason: format!("{kind}: {reason}"),
        };
        match kind {
            EffectKind::Title => {
                let p: TitleParams =
                    serde_json::from_value(params).map_err(|e| invalid(format!("params: {e}")))?;
                Ok(Effect::Title(p.checked().map_err(invalid)?))
            }
            EffectKind::ShapeSplit => {
                let p: ShapeSplitParams =
                    serde_json::from_value(params).map_err(|e| invalid(format!("params: {e}")))?;
                Ok(Effect::ShapeSplit(p.checked().map_err(invalid)?))
            }
            EffectKind::TextBehindSubject => {
                let p: TextBehindParams =
                    serde_json::from_value(params).map_err(|e| invalid(format!("params: {e}")))?;
                Ok(Effect::TextBehindSubject(p.checked().map_err(invalid)?))
            }
            EffectKind::SubjectPop => {
                let p: SubjectPopParams =
                    serde_json::from_value(params).map_err(|e| invalid(format!("params: {e}")))?;
                Ok(Effect::SubjectPop(p.checked().map_err(invalid)?))
            }
            EffectKind::PunchIn => {
                let p: PunchInParams =
                    serde_json::from_value(params).map_err(|e| invalid(format!("params: {e}")))?;
                Ok(Effect::PunchIn(p.checked().map_err(invalid)?))
            }
            EffectKind::FreezeTitle => {
                let p: FreezeTitleParams =
                    serde_json::from_value(params).map_err(|e| invalid(format!("params: {e}")))?;
                Ok(Effect::FreezeTitle(p.checked().map_err(invalid)?))
            }
        }
    }

    pub fn kind(&self) -> EffectKind {
        match self {
            Effect::Title(_) => EffectKind::Title,
            Effect::ShapeSplit(_) => EffectKind::ShapeSplit,
            Effect::TextBehindSubject(_) => EffectKind::TextBehindSubject,
            Effect::SubjectPop(_) => EffectKind::SubjectPop,
            Effect::PunchIn(_) => EffectKind::PunchIn,
            Effect::FreezeTitle(_) => EffectKind::FreezeTitle,
        }
    }

    /// The params as stored and as the effect's module receives them.
    pub fn params_json(&self) -> Value {
        match self {
            Effect::Title(p) => serde_json::to_value(p).expect("params serialize"),
            Effect::ShapeSplit(p) => serde_json::to_value(p).expect("params serialize"),
            Effect::TextBehindSubject(p) => serde_json::to_value(p).expect("params serialize"),
            Effect::SubjectPop(p) => serde_json::to_value(p).expect("params serialize"),
            Effect::PunchIn(p) => serde_json::to_value(p).expect("params serialize"),
            Effect::FreezeTitle(p) => serde_json::to_value(p).expect("params serialize"),
        }
    }

    /// The line the effect sets behind the person, checked and laid out as
    /// a text-behind-subject's text, with the seconds the footage holds
    /// still under it at the slot's end (a freeze-title's `hold`; None when
    /// the shot keeps moving). None for an effect with no such line.
    pub fn behind_text(&self) -> Option<(TextBehindParams, Option<f64>)> {
        match self {
            Effect::TextBehindSubject(p) => Some((p.clone(), None)),
            Effect::FreezeTitle(p) => Some((p.text_behind(), Some(p.hold))),
            Effect::Title(_)
            | Effect::ShapeSplit(_)
            | Effect::SubjectPop(_)
            | Effect::PunchIn(_) => None,
        }
    }

    /// Refuse params that do not fit the range `first..=last` of the cut
    /// list `slots`: a shape-split `shapes` list of the wrong length, a
    /// freeze-title off the last slot or whose hold does not fit it.
    fn check_range(
        &self,
        first: usize,
        last: usize,
        slots: &[SlotSpan],
    ) -> std::result::Result<(), String> {
        match self {
            Effect::Title(_)
            | Effect::TextBehindSubject(_)
            | Effect::SubjectPop(_)
            | Effect::PunchIn(_) => Ok(()),
            Effect::ShapeSplit(p) => p.check_range(first, last),
            Effect::FreezeTitle(p) => p.check_slot(last, slots),
        }
    }

    /// Fit the params to `first..=last`, the range a drop left: what no
    /// longer fits is reset, and the note says what was.
    pub fn fit_range(&mut self, first: usize, last: usize) -> Option<String> {
        match self {
            Effect::Title(_)
            | Effect::TextBehindSubject(_)
            | Effect::SubjectPop(_)
            | Effect::PunchIn(_)
            | Effect::FreezeTitle(_) => None,
            Effect::ShapeSplit(p) => p.fit_range(first, last),
        }
    }

    /// For each of a covering range's `slots`, the slot (its place in the
    /// range) by whose end the effect has covered it for good, or `None`
    /// when it shows until the range ends.
    fn covered_by(&self, slots: usize, seed: u32) -> Vec<Option<usize>> {
        match self {
            Effect::Title(_)
            | Effect::TextBehindSubject(_)
            | Effect::SubjectPop(_)
            | Effect::PunchIn(_)
            | Effect::FreezeTitle(_) => vec![None; slots],
            Effect::ShapeSplit(p) => p.covered_by(slots - 1, seed),
        }
    }

    /// One line for a cut list, e.g. `"Kashmir" / "2026" [top, #ffd166]`.
    pub fn describe(&self) -> String {
        match self {
            Effect::Title(p) => {
                let sub = p
                    .subtitle
                    .as_ref()
                    .map(|s| format!(" / {s:?}"))
                    .unwrap_or_default();
                let at = match p.position {
                    Position::Top => "top",
                    Position::Centre => "centre",
                };
                format!("{:?}{sub} [{at}, {}]", p.text, p.accent)
            }
            Effect::ShapeSplit(p) => p.describe(),
            Effect::TextBehindSubject(p) => p.describe(),
            Effect::SubjectPop(p) => p.describe(),
            Effect::PunchIn(p) => p.describe(),
            Effect::FreezeTitle(p) => p.describe(),
        }
    }
}

/// Where the title sits in the safe zone.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Position {
    /// Against the top of the safe zone.
    Top,
    /// Centred vertically in the safe zone (also accepted as "center").
    #[default]
    #[serde(alias = "center")]
    Centre,
}

/// The `title` effect's params.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TitleParams {
    /// The title, 1-40 characters (trimmed). Latin, Greek and Cyrillic
    /// letters, digits and common punctuation: the characters the bundled
    /// Inter font draws. Words wrap onto more lines as needed.
    #[serde(deserialize_with = "de_text")]
    pub text: String,
    /// An optional subtitle under the title in the accent colour, 0-40
    /// characters ("" = none).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "de_subtitle"
    )]
    pub subtitle: Option<String>,
    /// top or centre (default centre).
    #[serde(default, deserialize_with = "de_position")]
    pub position: Position,
    /// The subtitle's colour as #rrggbb (default #ffd166).
    #[serde(default = "default_accent", deserialize_with = "de_accent")]
    pub accent: String,
}

fn default_accent() -> String {
    "#ffd166".into()
}

/// Deserialize one field, naming it in the error: serde names unknown and
/// missing fields itself, but not a field whose value is of the wrong kind.
fn named<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
    field: &str,
) -> std::result::Result<T, D::Error> {
    T::deserialize(d).map_err(|e| serde::de::Error::custom(format_args!("{field}: {e}")))
}

fn de_text<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<String, D::Error> {
    named(d, "text")
}

fn de_subtitle<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<String>, D::Error> {
    named(d, "subtitle")
}

fn de_position<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Position, D::Error> {
    named(d, "position")
}

fn de_accent<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<String, D::Error> {
    named(d, "accent")
}

const MAX_TEXT_CHARS: usize = 40;

impl TitleParams {
    /// Trim, normalise and check every field.
    fn checked(mut self) -> std::result::Result<Self, String> {
        self.text = self.text.trim().to_string();
        check_text("text", &self.text, MAX_TEXT_CHARS)?;
        if self.text.is_empty() {
            return Err("text is empty; a title needs 1 to 40 characters".into());
        }
        self.subtitle = self
            .subtitle
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if let Some(s) = &self.subtitle {
            check_text("subtitle", s, MAX_TEXT_CHARS)?;
        }
        self.accent = colour("accent", &self.accent)?;
        Ok(self)
    }
}

/// `value` as a lowercase `#rrggbb` colour, or why it is not one.
fn colour(field: &str, value: &str) -> std::result::Result<String, String> {
    let hex = value.strip_prefix('#').unwrap_or("");
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("{field} {value:?} is not a #rrggbb colour"));
    }
    Ok(value.to_ascii_lowercase())
}

/// Refuse text longer than `max` characters, or that holds control, format
/// or private-use characters (newlines, zero-width and bidi controls, the
/// font's own private glyphs), or that the bundled font cannot draw.
fn check_text(field: &str, s: &str, max: usize) -> std::result::Result<(), String> {
    let n = s.chars().count();
    if n > max {
        return Err(format!("{field} is {n} characters; at most {max}"));
    }
    for c in s.chars() {
        if c.is_control() || is_format(c) || ('\u{E000}'..='\u{F8FF}').contains(&c) {
            return Err(format!(
                "{field} holds U+{:04X}, an invisible or private-use character",
                c as u32
            ));
        }
        if !crate::inter_coverage::covers(c) {
            return Err(format!(
                "{field} holds {c:?} (U+{:04X}), which the bundled Inter font cannot draw; \
                 use Latin, Greek or Cyrillic letters, digits and common punctuation",
                c as u32
            ));
        }
    }
    Ok(())
}

/// Unicode's format characters (general category Cf) in the planes the
/// font could cover: invisible, and the bidi ones reorder what follows.
fn is_format(c: char) -> bool {
    matches!(c as u32,
        0x00AD | 0x0600..=0x0605 | 0x061C | 0x06DD | 0x070F | 0x0890..=0x0891 | 0x08E2
        | 0x180E | 0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x2064 | 0x2066..=0x206F
        | 0xFEFF | 0xFFF9..=0xFFFB)
}

/// One effect anchored to the slots `first..=last` (1-based, as in the cut
/// list).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "StoredEffect", into = "StoredEffect")]
pub struct EffectUse {
    pub effect: Effect,
    pub first: usize,
    pub last: usize,
    /// Seeds the runtime's PRNG for effects that draw anything random.
    pub seed: u32,
}

impl EffectUse {
    /// `effect N (title over slots 2-3)`: how messages name a use, `n`
    /// being its 1-based place in the effect list.
    pub fn name(&self, n: usize) -> String {
        format!(
            "effect {n} ({} over slots {}-{})",
            self.effect.kind(),
            self.first,
            self.last
        )
    }
}

/// An effect use as a project file stores it.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredEffect {
    effect: EffectKind,
    version: u32,
    first: usize,
    last: usize,
    params: Value,
    #[serde(default)]
    seed: u32,
}

impl TryFrom<StoredEffect> for EffectUse {
    type Error = Error;
    fn try_from(s: StoredEffect) -> Result<Self> {
        let kind = s.effect;
        if !(1..=kind.version()).contains(&s.version) {
            return Err(Error::InvalidEffect {
                reason: format!(
                    "effect {kind} is version {}; this build draws versions 1 to {}",
                    s.version,
                    kind.version()
                ),
            });
        }
        Ok(EffectUse {
            effect: Effect::new(kind, s.params)?,
            first: s.first,
            last: s.last,
            seed: s.seed,
        })
    }
}

impl From<EffectUse> for StoredEffect {
    fn from(u: EffectUse) -> Self {
        let kind = u.effect.kind();
        StoredEffect {
            effect: kind,
            version: kind.version(),
            first: u.first,
            last: u.last,
            params: u.effect.params_json(),
            seed: u.seed,
        }
    }
}

/// The uses in `fx` whose effect draws its slot's person cutout
/// ([`EffectKind::cutout`]): `(use index, 0-based slot)`.
pub fn cutout_uses(fx: &[EffectUse]) -> Vec<(usize, usize)> {
    fx.iter()
        .enumerate()
        .filter(|(_, u)| u.effect.kind().cutout())
        .map(|(k, u)| (k, u.first - 1))
        .collect()
}

/// One slot of a cut list as [`check`] sees it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SlotSpan {
    /// Seconds on screen.
    pub secs: f64,
    /// Whether the joint into this slot is a hard cut (a cut or a flash).
    pub cut_in: bool,
    /// Seconds of the joint into this slot (0 for a hard cut).
    pub joint: f64,
}

/// Check `effects` against a cut list: [`check_limits`], then the rules
/// that depend on the joints and on the range itself. A covering effect's
/// slots after its first must join with cuts (its shapes are those
/// joints); the joint into its first slot and out of its last are free. A
/// freeze-title sits on the last slot, its hold within the slot after the
/// joint into it ([`FreezeTitleParams::check_slot`]). Messages name the
/// effect by its 1-based place.
pub fn check(effects: &[EffectUse], slots: &[SlotSpan]) -> Result<()> {
    let secs: Vec<f64> = slots.iter().map(|s| s.secs).collect();
    check_limits(effects, &secs)?;
    for (k, u) in effects.iter().enumerate() {
        let kind = u.effect.kind();
        let who = format!("effect {} ({kind})", k + 1);
        let (first, last) = (u.first, u.last);
        if kind.role() == Role::Covering
            && let Some(s) = (first + 1..=last).find(|&s| !slots[s - 1].cut_in)
        {
            return Err(Error::InvalidEffect {
                reason: format!(
                    "{who}: slot {s} joins slot {} with a transition that is not a cut; inside \
                     a {kind} (slots {first}-{last}) slots {}-{last} must be cuts (the shapes \
                     are the joints): make slot {s}'s transition a cut, or move the effect",
                    s - 1,
                    first + 1
                ),
            });
        }
        u.effect
            .check_range(first, last, slots)
            .map_err(|reason| Error::InvalidEffect {
                reason: format!("{who}: {reason}"),
            })?;
    }
    Ok(())
}

/// Check the effects that follow the music against its `beats` (reel
/// seconds, ascending; None when the reel has no beat grid) and a cut list
/// of `slots`: a punch-in needs a grid, and at least one hit somewhere in
/// its range ([`punch_in::range_hits`]); a slot of it without one is fine.
/// Messages name the effect by its 1-based place. `effects` must have
/// passed [`check`] against `slots`.
pub fn check_beats(effects: &[EffectUse], beats: Option<&[f64]>, slots: &[SlotSpan]) -> Result<()> {
    for (k, u) in effects.iter().enumerate() {
        let Effect::PunchIn(p) = &u.effect else {
            continue;
        };
        let invalid = |why: String| Error::InvalidEffect {
            reason: format!("{}: {why}", u.name(k + 1)),
        };
        let beats = beats.ok_or_else(|| invalid(punch_in::NO_GRID.into()))?;
        punch_in::range_hits(beats, slots, u.first, u.last, p.every).map_err(invalid)?;
    }
    Ok(())
}

/// The seconds each slot must play past its visible end so that every slot
/// of a covering range stays on screen until the effect covers it for good
/// with later slots, and the slots still showing at the range's end last
/// through the joint out of it. A slot covered by the end of slot `c` holds
/// the seconds of the slots after it up to `c`; one still showing holds
/// those up to the range's last slot `last` (0-based) plus `out(last)`, the
/// last slot's overlap into the slot after the range (0 for a cut, or when
/// the range ends the reel); so the last slot's hold is exactly
/// `out(last)`. 0 outside covering ranges. `effects` must have passed
/// [`check`] against a cut list of `secs`.
pub fn holds(effects: &[EffectUse], secs: &[f64], out: impl Fn(usize) -> f64) -> Vec<f64> {
    let mut hold = vec![0.0; secs.len()];
    for u in effects
        .iter()
        .filter(|u| u.effect.kind().role() == Role::Covering)
    {
        let range = u.first - 1..u.last;
        // Seconds from the range's start to the end of each of its slots.
        let ends: Vec<f64> = secs[range.clone()]
            .iter()
            .scan(0.0, |t, &s| {
                *t += s;
                Some(*t)
            })
            .collect();
        let end = *ends.last().expect("a covering range has slots");
        let overlap = out(u.last - 1);
        for (m, c) in u
            .effect
            .covered_by(range.len(), u.seed)
            .into_iter()
            .enumerate()
        {
            hold[range.start + m] = match c {
                Some(c) => ends[c] - ends[m],
                None => end - ends[m] + overlap,
            };
        }
    }
    hold
}

/// Every range of `effects` is a real range inside a cut list of `n`
/// slots. This is all an edit needs before carrying the ranges through its
/// drops; lengths and limits are checked on the result by [`check`].
pub fn check_ranges(effects: &[EffectUse], n: usize) -> Result<()> {
    let invalid = |reason: String| Err(Error::InvalidEffect { reason });
    for (k, u) in effects.iter().enumerate() {
        let who = format!("effect {} ({})", k + 1, u.effect.kind());
        if u.first < 1 {
            return invalid(format!("{who}: first is {}; slots count from 1", u.first));
        }
        if u.first > u.last {
            return invalid(format!(
                "{who}: first ({}) is after last ({})",
                u.first, u.last
            ));
        }
        if u.last > n {
            return invalid(format!(
                "{who}: last is {}, past the cut list's {n} slot(s)",
                u.last
            ));
        }
    }
    Ok(())
}

/// Check `effects` against a cut list whose slots last `slot_secs`: every
/// range inside the list ([`check_ranges`]), at most one effect per slot,
/// and each effect's own [`Limits`]. Messages name the effect by its
/// 1-based place.
pub fn check_limits(effects: &[EffectUse], slot_secs: &[f64]) -> Result<()> {
    let invalid = |reason: String| Err(Error::InvalidEffect { reason });
    let n = slot_secs.len();
    check_ranges(effects, n)?;
    let mut owner: Vec<Option<usize>> = vec![None; n];
    for (k, u) in effects.iter().enumerate() {
        let kind = u.effect.kind();
        let who = format!("effect {} ({kind})", k + 1);
        let lim = kind.limits();
        let count = u.last - u.first + 1;
        if !lim.slots.contains(&count) {
            return invalid(format!(
                "{who}: covers {count} slots ({}-{}); a {kind} covers {} to {}",
                u.first,
                u.last,
                lim.slots.start(),
                lim.slots.end()
            ));
        }
        for s in u.first..=u.last {
            if let Some(j) = owner[s - 1] {
                return invalid(format!(
                    "effects {} ({}) and {} ({kind}) both cover slot {s}; at most one effect \
                     per slot",
                    j + 1,
                    effects[j].effect.kind(),
                    k + 1
                ));
            }
            owner[s - 1] = Some(k);
            let secs = slot_secs[s - 1];
            // The same hair of slack as the total below.
            if !(secs >= lim.slot_secs.start() - 1e-6 && secs <= lim.slot_secs.end() + 1e-6) {
                return invalid(format!(
                    "{who}: slot {s} runs {secs:.2} s; a {kind}'s slots run {} to {} s",
                    lim.slot_secs.start(),
                    lim.slot_secs.end()
                ));
            }
        }
        let total: f64 = slot_secs[u.first - 1..u.last].iter().sum();
        // A hair of slack: slot lengths are sums of beat times.
        if total < lim.total_secs.start() - 1e-6 || total > lim.total_secs.end() + 1e-6 {
            return invalid(format!(
                "{who}: slots {}-{} run {total:.2} s; a {kind} needs {} to {} s",
                u.first,
                u.last,
                lim.total_secs.start(),
                lim.total_secs.end()
            ));
        }
    }
    Ok(())
}

/// The safe zone at 1080x1920 (x0, y0, x1, y1): clear of the platform
/// chrome that covers the edges of a vertical reel.
pub const SAFE_ZONE: [f64; 4] = [120.0, 288.0, 888.0, 1248.0];

/// [`SAFE_ZONE`] scaled to a `width`x`height` frame, each axis by its own
/// ratio.
pub fn safe_zone(width: u32, height: u32) -> [f64; 4] {
    let (sx, sy) = (f64::from(width) / 1080.0, f64::from(height) / 1920.0);
    let [x0, y0, x1, y1] = SAFE_ZONE;
    [x0 * sx, y0 * sy, x1 * sx, y1 * sy]
}

/// The runtime every effect module registers with (`window.EideticFX`).
pub(crate) const RUNTIME: &str = include_str!("../effects/runtime.js");

/// Inter 4.1 (SIL OFL 1.1, `fonts/Inter-LICENSE.txt`): the one font
/// effects draw with.
pub(crate) const FONT: &[u8] = include_bytes!("../fonts/InterVariable.woff2");

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn title(params: Value) -> Result<Effect> {
        Effect::new(EffectKind::Title, params)
    }

    fn reason(e: Error) -> String {
        match e {
            Error::InvalidEffect { reason } => reason,
            other => panic!("expected an invalid effect, got {other}"),
        }
    }

    fn use_of(first: usize, last: usize) -> EffectUse {
        EffectUse {
            effect: title(json!({"text": "Kashmir"})).unwrap(),
            first,
            last,
            seed: 0,
        }
    }

    #[test]
    fn title_params_take_defaults_and_normalise() {
        let Effect::Title(p) = title(json!({"text": "  Kashmir ", "subtitle": ""})).unwrap() else {
            panic!("not a title")
        };
        assert_eq!(p.text, "Kashmir");
        assert_eq!(p.subtitle, None);
        assert_eq!(p.position, Position::Centre);
        assert_eq!(p.accent, "#ffd166");
        let Effect::Title(p) = title(json!({
            "text": "Kashmir", "subtitle": "2026", "position": "center", "accent": "#FFAA00"
        }))
        .unwrap() else {
            panic!("not a title")
        };
        assert_eq!(p.position, Position::Centre);
        assert_eq!(p.accent, "#ffaa00");
        assert_eq!(p.subtitle.as_deref(), Some("2026"));
    }

    #[test]
    fn bad_title_params_name_the_effect_and_the_field() {
        let long = "x".repeat(41);
        for (params, want) in [
            (
                json!({"text": "a", "colour": "#fff"}),
                "unknown field `colour`",
            ),
            (json!({"text": long}), "text is 41 characters; at most 40"),
            (json!({"text": "  "}), "text is empty"),
            (
                json!({"text": "a", "subtitle": long}),
                "subtitle is 41 characters",
            ),
            (
                json!({"text": "a", "accent": "#ffd16"}),
                "accent \"#ffd16\"",
            ),
            (json!({"text": "a", "accent": "red"}), "accent \"red\""),
            (
                json!({"text": "a", "position": "bottom"}),
                "position: unknown variant `bottom`",
            ),
            (json!({"subtitle": "a"}), "missing field `text`"),
            (json!({"text": 3}), "text: invalid type"),
            (json!({"text": "a", "accent": 7}), "accent: invalid type"),
            (json!("Kashmir"), "params: invalid type"),
        ] {
            let got = reason(title(params.clone()).unwrap_err());
            assert!(got.starts_with("title: "), "{params}: {got}");
            assert!(got.contains(want), "{params}: {got}");
        }
    }

    #[test]
    fn title_text_is_refused_outside_the_bundled_fonts_glyphs() {
        // One per kind of refusal: a script Inter lacks, CJK, emoji, a
        // zero-width space, a bidi override, a newline.
        for c in [
            'क', '中', '😀', '\u{200B}', '\u{202E}', '\n', '\u{00AD}', '\u{FEFF}', '\u{E000}',
        ] {
            let got = reason(title(json!({"text": format!("a{c}b")})).unwrap_err());
            assert!(got.contains("text holds"), "{c:?}: {got}");
            assert!(got.contains(&format!("U+{:04X}", c as u32)), "{c:?}: {got}");
        }
        for ok in [
            "Kashmir 2026",
            "Ölüdeniz",
            "Αθήνα",
            "Москва",
            "café — 5€ & co.",
        ] {
            title(json!({"text": ok})).unwrap();
        }
    }

    #[test]
    fn uses_store_kind_version_range_params_and_seed() {
        let u = EffectUse {
            seed: 7,
            ..use_of(2, 3)
        };
        let v = serde_json::to_value(&u).unwrap();
        assert_eq!(
            v,
            json!({"effect": "title", "version": 1, "first": 2, "last": 3, "seed": 7,
                   "params": {"text": "Kashmir", "position": "centre", "accent": "#ffd166"}})
        );
        assert_eq!(serde_json::from_value::<EffectUse>(v).unwrap(), u);
        // The seed may be left out.
        let v = json!({"effect": "title", "version": 1, "first": 1, "last": 1,
                       "params": {"text": "x"}});
        assert_eq!(serde_json::from_value::<EffectUse>(v).unwrap().seed, 0);
    }

    #[test]
    fn stored_uses_from_a_newer_build_or_with_bad_params_are_refused() {
        let base = json!({"effect": "title", "version": 1, "first": 1, "last": 1,
                          "params": {"text": "x"}});
        let with = |k: &str, v: Value| {
            let mut b = base.clone();
            b[k] = v;
            serde_json::from_value::<EffectUse>(b)
                .unwrap_err()
                .to_string()
        };
        assert!(with("version", json!(2)).contains("effect title is version 2"));
        assert!(with("params", json!({"text": "x", "size": 3})).contains("unknown field `size`"));
        assert!(with("effect", json!("sparkle")).contains("sparkle"));
        assert!(with("extra", json!(1)).contains("unknown field `extra`"));
    }

    /// A cut list of `secs` joined by cuts.
    fn cuts(secs: &[f64]) -> Vec<SlotSpan> {
        secs.iter()
            .map(|&secs| SlotSpan {
                secs,
                cut_in: true,
                joint: 0.0,
            })
            .collect()
    }

    #[test]
    fn check_refuses_bad_ranges_overlaps_and_limits_naming_the_effect() {
        let secs = [1.0; 13];
        check(&[use_of(2, 3), use_of(4, 5)], &cuts(&secs[..5])).unwrap();
        for (uses, n, want) in [
            (vec![use_of(0, 1)], 4, "effect 1 (title): first is 0"),
            (
                vec![use_of(3, 2)],
                4,
                "effect 1 (title): first (3) is after last (2)",
            ),
            (
                vec![use_of(3, 5)],
                4,
                "effect 1 (title): last is 5, past the cut list's 4",
            ),
            (
                vec![use_of(1, 2), use_of(2, 3)],
                4,
                "effects 1 (title) and 2 (title) both cover slot 2",
            ),
            (vec![use_of(1, 13)], 13, "effect 1 (title): covers 13 slots"),
            (
                vec![use_of(1, 1)],
                4,
                "effect 1 (title): slots 1-1 run 1.00 s",
            ),
        ] {
            let got = reason(check(&uses, &cuts(&secs[..n])).unwrap_err());
            assert!(got.contains(want), "{got}");
        }
        let got = reason(check(&[use_of(1, 2)], &cuts(&[7.0, 6.0])).unwrap_err());
        assert!(
            got.contains("slots 1-2 run 13.00 s; a title needs 1.5 to 12 s"),
            "{got}"
        );
        let got = reason(check(&[use_of(1, 1)], &cuts(&[13.0])).unwrap_err());
        assert!(
            got.contains("effect 1 (title): slot 1 runs 13.00 s"),
            "{got}"
        );
    }

    #[test]
    fn the_schema_lists_the_params_and_refuses_others() {
        let s = EffectKind::Title.params_schema();
        assert!(s["properties"]["text"].is_object(), "{s}");
        assert!(s["properties"]["accent"].is_object(), "{s}");
        assert_eq!(s["additionalProperties"], json!(false), "{s}");
        assert_eq!(s["required"], json!(["text"]), "{s}");
    }

    fn split(params: Value) -> Result<Effect> {
        Effect::new(EffectKind::ShapeSplit, params)
    }

    fn split_over(first: usize, last: usize, params: Value) -> EffectUse {
        EffectUse {
            effect: split(params).unwrap(),
            first,
            last,
            seed: 0,
        }
    }

    #[test]
    fn shape_split_params_take_defaults_and_normalise() {
        let Effect::ShapeSplit(p) = split(json!({})).unwrap() else {
            panic!("not a shape-split")
        };
        assert_eq!(
            (p.shapes, p.stroke, p.stroke_colour.as_str()),
            (None, true, "#ffffff")
        );
        let Effect::ShapeSplit(p) = split(json!({
            "shapes": ["wedge", "slice", "shatter", "iris"], "stroke": false,
            "stroke_colour": "#FFD166"
        }))
        .unwrap() else {
            panic!("not a shape-split")
        };
        assert_eq!(
            p.shapes,
            Some(vec![
                Shape::Wedge,
                Shape::Slice,
                Shape::Shatter,
                Shape::Iris
            ])
        );
        assert!(!p.stroke);
        assert_eq!(p.stroke_colour, "#ffd166");
        // Stored as given, and read back the same.
        let u = split_over(2, 6, json!({"shapes": ["wedge", "slice", "slice", "iris"]}));
        let v = serde_json::to_value(&u).unwrap();
        assert_eq!(v["effect"], "shape-split");
        assert_eq!(
            v["params"],
            json!({"shapes": ["wedge", "slice", "slice", "iris"], "stroke": true,
                   "stroke_colour": "#ffffff"})
        );
        assert_eq!(serde_json::from_value::<EffectUse>(v).unwrap(), u);
    }

    #[test]
    fn bad_shape_split_params_name_the_effect_and_the_field() {
        for (params, want) in [
            (
                json!({"shapes": ["star"]}),
                "shapes: unknown variant `star`",
            ),
            (json!({"shapes": "wedge"}), "shapes: invalid type"),
            (json!({"shapes": ["wedge"]}), "shapes lists 1 shape(s)"),
            (
                json!({"shapes": vec!["slice"; 10]}),
                "shapes lists 10 shape(s)",
            ),
            (
                json!({"stroke_colour": "white"}),
                "stroke_colour \"white\" is not a #rrggbb colour",
            ),
            (json!({"stroke": "yes"}), "stroke: invalid type"),
            (json!({"colour": "#fff"}), "unknown field `colour`"),
        ] {
            let got = reason(split(params.clone()).unwrap_err());
            assert!(got.starts_with("shape-split: "), "{params}: {got}");
            assert!(got.contains(want), "{params}: {got}");
        }
    }

    #[test]
    fn a_covering_range_needs_cuts_inside_but_not_into_it() {
        let mut slots = cuts(&[1.0; 7]);
        let fx = [split_over(2, 6, json!({}))];
        check(&fx, &slots).unwrap();
        // Into the range (slot 2) and out of it (slot 7): free.
        slots[1].cut_in = false;
        slots[6].cut_in = false;
        check(&fx, &slots).unwrap();
        slots[3].cut_in = false;
        let got = reason(check(&fx, &slots).unwrap_err());
        assert!(
            got.contains(
                "effect 1 (shape-split): slot 4 joins slot 3 with a transition that is not a cut"
            ),
            "{got}"
        );
        assert!(got.contains("slots 3-6 must be cuts"), "{got}");
        // An overlay does not mind.
        check(&[use_of(2, 6)], &slots).unwrap();
    }

    #[test]
    fn shape_split_limits_and_shapes_list_are_checked_against_the_range() {
        let ok = |secs: &[f64], first: usize, last: usize, params: Value| {
            check(&[split_over(first, last, params)], &cuts(secs))
        };
        ok(&[1.0; 5], 1, 3, json!({})).unwrap();
        ok(&[0.25, 0.25, 0.25], 1, 3, json!({})).unwrap();
        ok(&[3.0, 3.0, 3.0, 1.0], 1, 4, json!({})).unwrap();
        for (secs, first, last, params, want) in [
            (
                vec![1.0; 5],
                2,
                3,
                json!({}),
                "covers 2 slots (2-3); a shape-split covers 3 to 10",
            ),
            (vec![1.0; 12], 1, 11, json!({}), "covers 11 slots"),
            (
                vec![1.0, 0.2, 1.0],
                1,
                3,
                json!({}),
                "slot 2 runs 0.20 s; a shape-split's slots run 0.25 to 3 s",
            ),
            (vec![1.0, 3.5, 1.0], 1, 3, json!({}), "slot 2 runs 3.50 s"),
            (
                vec![3.0, 3.0, 3.0, 2.0],
                1,
                4,
                json!({}),
                "slots 1-4 run 11.00 s; a shape-split needs 0.75 to 10 s",
            ),
            (
                vec![1.0; 6],
                2,
                6,
                json!({"shapes": ["wedge", "slice", "iris"]}),
                "effect 1 (shape-split): shapes lists 3 shape(s); slots 2-6 open 4 (one per slot after the first)",
            ),
        ] {
            let got = reason(ok(&secs, first, last, params).unwrap_err());
            assert!(got.contains(want), "{got}");
        }
    }

    #[test]
    fn holds_run_each_covering_slot_until_covered_and_the_last_group_through_its_joint_out() {
        let secs = [1.0, 0.5, 0.75, 1.25, 2.0];
        let out = |last: usize| {
            assert_eq!(last, 3, "only the range's last slot is asked");
            0.4
        };
        let near = |got: &[f64], want: [f64; 5]| {
            assert!(
                got.iter().zip(want).all(|(a, b)| (a - b).abs() < 1e-12),
                "{got:?}, want {want:?}"
            );
        };
        // A wedge then a slice: the base plays until the wedge's slot ends,
        // the wedge until the slice's, and the slice through the joint out.
        let fx = [use_of(1, 1), split_over(2, 4, json!({}))];
        let got = holds(&fx, &secs, out);
        near(&got, [0.0, 0.75, 1.25, 0.4, 0.0]);
        // The last slot's hold is its overlap out, exactly.
        assert_eq!(got[3], 0.4);
        // Without an overlap out, the last slot holds nothing.
        assert_eq!(holds(&fx, &secs, |_| 0.0)[3], 0.0);
        // Two slices are one group: the base plays to the range's end, and
        // both slices through the joint out.
        let fx = [split_over(2, 4, json!({"shapes": ["slice", "slice"]}))];
        near(&holds(&fx, &secs, out), [0.0, 2.0, 1.65, 0.4, 0.0]);
    }

    #[test]
    fn names_parse_and_list() {
        assert_eq!(EffectKind::parse("title").unwrap(), EffectKind::Title);
        assert_eq!(
            EffectKind::parse("shape-split").unwrap(),
            EffectKind::ShapeSplit
        );
        assert_eq!(EffectKind::ShapeSplit.role(), Role::Covering);
        assert_eq!(EffectKind::Title.role(), Role::Overlay);
        let s = EffectKind::ShapeSplit.params_schema();
        assert!(s["properties"]["shapes"].is_object(), "{s}");
        assert!(s["properties"]["stroke_colour"].is_object(), "{s}");
        assert_eq!(s["additionalProperties"], json!(false), "{s}");
        let e = reason(EffectKind::parse("sparkle").unwrap_err());
        assert!(e.contains("valid: title, shape-split"), "{e}");
        assert_eq!(
            EffectKind::ALL.map(EffectKind::id).join(", "),
            EffectKind::NAMES
        );
    }

    fn behind(params: Value) -> Result<Effect> {
        Effect::new(EffectKind::TextBehindSubject, params)
    }

    fn behind_over(first: usize, last: usize) -> EffectUse {
        EffectUse {
            effect: behind(json!({"text": "Sa Pa"})).unwrap(),
            first,
            last,
            seed: 0,
        }
    }

    #[test]
    fn text_behind_params_take_defaults_and_normalise() {
        let Effect::TextBehindSubject(p) =
            behind(json!({"text": " Sa Pa ", "kicker": ""})).unwrap()
        else {
            panic!("not a text-behind-subject")
        };
        assert_eq!(
            (p.text.as_str(), p.kicker.as_deref(), p.colour.as_str()),
            ("Sa Pa", None, "#ffffff")
        );
        assert_eq!(p.letters().iter().collect::<String>(), "SA PA");
        let u = EffectUse {
            effect: behind(json!({"text": "Sa Pa", "kicker": "Lào Cai", "colour": "#FFD166"}))
                .unwrap(),
            first: 2,
            last: 2,
            seed: 0,
        };
        let v = serde_json::to_value(&u).unwrap();
        assert_eq!(v["effect"], "text-behind-subject");
        assert_eq!(
            v["params"],
            json!({"text": "Sa Pa", "kicker": "Lào Cai", "colour": "#ffd166"})
        );
        assert_eq!(serde_json::from_value::<EffectUse>(v).unwrap(), u);
        assert_eq!(
            u.effect.describe(),
            r#""Sa Pa" / "Lào Cai" [behind the person, #ffd166]"#
        );
    }

    #[test]
    fn bad_text_behind_params_name_the_effect_and_the_field() {
        for (params, want) in [
            (json!({"text": ""}), "text is empty"),
            (
                json!({"text": "x".repeat(17)}),
                "text is 17 characters; at most 16",
            ),
            (json!({"text": "x", "size": 3}), "unknown field `size`"),
            (
                json!({"text": "x", "colour": "#fff"}),
                "colour \"#fff\" is not a #rrggbb colour",
            ),
            (
                json!({"text": "x", "kicker": "k".repeat(31)}),
                "kicker is 31 characters",
            ),
            (json!({"text": "a~b"}), "text holds '~'"),
            (json!({"kicker": "x"}), "missing field `text`"),
        ] {
            let got = reason(behind(params.clone()).unwrap_err());
            assert!(got.starts_with("text-behind-subject: "), "{params}: {got}");
            assert!(got.contains(want), "{params}: {got}");
        }
    }

    #[test]
    fn text_behind_covers_one_slot_of_one_and_a_half_to_six_seconds() {
        let ok = |secs: &[f64], first: usize, last: usize| {
            check(&[behind_over(first, last)], &cuts(secs))
        };
        ok(&[1.0, 1.5, 1.0], 2, 2).unwrap();
        ok(&[1.0, 6.0], 2, 2).unwrap();
        // Slot lengths are sums of beat times: a hair under the limit passes.
        ok(&[1.5 - 1e-7], 1, 1).unwrap();
        for (secs, first, last, want) in [
            (
                vec![2.0, 2.0],
                1,
                2,
                "covers 2 slots (1-2); a text-behind-subject covers 1 to 1",
            ),
            (
                vec![1.0, 1.2],
                2,
                2,
                "slot 2 runs 1.20 s; a text-behind-subject's slots run 1.5 to 6 s",
            ),
            (vec![6.5], 1, 1, "slot 1 runs 6.50 s"),
        ] {
            let got = reason(ok(&secs, first, last).unwrap_err());
            assert!(got.contains(want), "{got}");
        }
        assert_eq!(EffectKind::TextBehindSubject.role(), Role::Overlay);
        let s = EffectKind::TextBehindSubject.params_schema();
        for field in ["text", "kicker", "colour"] {
            assert!(s["properties"][field].is_object(), "{s}");
        }
        assert_eq!(s["additionalProperties"], json!(false), "{s}");
        assert_eq!(s["required"], json!(["text"]), "{s}");
        assert_eq!(
            EffectKind::parse("text-behind-subject").unwrap(),
            EffectKind::TextBehindSubject
        );
    }

    fn pop(params: Value) -> Result<Effect> {
        Effect::new(EffectKind::SubjectPop, params)
    }

    fn pop_over(first: usize, last: usize) -> EffectUse {
        EffectUse {
            effect: pop(json!({})).unwrap(),
            first,
            last,
            seed: 0,
        }
    }

    #[test]
    fn subject_pop_params_take_defaults_and_round_trip() {
        let Effect::SubjectPop(p) = pop(json!({})).unwrap() else {
            panic!("not a subject-pop")
        };
        assert_eq!((p.background, p.amount), (Background::Blur, 0.6));
        let u = EffectUse {
            effect: pop(json!({"background": "mono", "amount": 1})).unwrap(),
            first: 2,
            last: 2,
            seed: 0,
        };
        let v = serde_json::to_value(&u).unwrap();
        assert_eq!(v["effect"], "subject-pop");
        assert_eq!(v["params"], json!({"background": "mono", "amount": 1.0}));
        assert_eq!(serde_json::from_value::<EffectUse>(v).unwrap(), u);
        assert_eq!(u.effect.describe(), "mono, amount 1.00 [behind the person]");
        pop(json!({"background": "dim", "amount": 0})).unwrap();
    }

    #[test]
    fn bad_subject_pop_params_name_the_effect_and_the_field() {
        for (params, want) in [
            (json!({"sepia": 1}), "unknown field `sepia`"),
            (
                json!({"background": "sepia"}),
                "background: unknown variant `sepia`",
            ),
            (json!({"amount": -0.1}), "amount -0.1 is outside 0 to 1"),
            (json!({"amount": 1.1}), "amount 1.1 is outside 0 to 1"),
            (json!({"amount": "x"}), "amount: invalid type"),
            (json!({"background": 3}), "background: invalid type"),
        ] {
            let got = reason(pop(params.clone()).unwrap_err());
            assert!(got.starts_with("subject-pop: "), "{params}: {got}");
            assert!(got.contains(want), "{params}: {got}");
        }
    }

    #[test]
    fn subject_pop_covers_one_slot_of_one_to_eight_seconds() {
        let ok =
            |secs: &[f64], first: usize, last: usize| check(&[pop_over(first, last)], &cuts(secs));
        ok(&[1.0, 1.0], 2, 2).unwrap();
        ok(&[8.0], 1, 1).unwrap();
        for (secs, first, last, want) in [
            (
                vec![2.0, 2.0],
                1,
                2,
                "covers 2 slots (1-2); a subject-pop covers 1 to 1",
            ),
            (
                vec![1.0, 0.9],
                2,
                2,
                "slot 2 runs 0.90 s; a subject-pop's slots run 1 to 8 s",
            ),
            (vec![8.5], 1, 1, "slot 1 runs 8.50 s"),
        ] {
            let got = reason(ok(&secs, first, last).unwrap_err());
            assert!(got.contains(want), "{got}");
        }
        // One effect per slot: not with a text-behind-subject on it too.
        let got = reason(check(&[behind_over(1, 1), pop_over(1, 1)], &cuts(&[2.0])).unwrap_err());
        assert!(got.contains("both cover slot 1"), "{got}");
        assert_eq!(EffectKind::SubjectPop.role(), Role::Overlay);
        let s = EffectKind::SubjectPop.params_schema();
        for field in ["background", "amount"] {
            assert!(s["properties"][field].is_object(), "{s}");
        }
        assert_eq!(s["additionalProperties"], json!(false), "{s}");
        assert!(s.get("required").is_none(), "{s}");
        assert_eq!(
            EffectKind::parse("subject-pop").unwrap(),
            EffectKind::SubjectPop
        );
    }

    #[test]
    fn the_cutout_effects_are_text_behind_subject_pop_and_freeze_title() {
        let cutout: Vec<EffectKind> = EffectKind::ALL.into_iter().filter(|k| k.cutout()).collect();
        assert_eq!(
            cutout,
            [
                EffectKind::TextBehindSubject,
                EffectKind::SubjectPop,
                EffectKind::FreezeTitle
            ]
        );
        let fx = [use_of(1, 1), behind_over(2, 2), pop_over(4, 4)];
        assert_eq!(cutout_uses(&fx), [(1, 1), (2, 3)]);
    }

    fn punch(params: Value) -> Result<Effect> {
        Effect::new(EffectKind::PunchIn, params)
    }

    fn punch_over(first: usize, last: usize, params: Value) -> EffectUse {
        EffectUse {
            effect: punch(params).unwrap(),
            first,
            last,
            seed: 0,
        }
    }

    #[test]
    fn punch_in_params_take_defaults_and_round_trip() {
        let Effect::PunchIn(p) = punch(json!({})).unwrap() else {
            panic!("not a punch-in")
        };
        assert_eq!((p.style, p.scale, p.every), (Style::Pulse, 1.12, 2));
        let u = punch_over(2, 4, json!({"style": "punch", "scale": 1.3, "every": 4}));
        let v = serde_json::to_value(&u).unwrap();
        assert_eq!(v["effect"], "punch-in");
        assert_eq!(v["version"], 1);
        assert_eq!(
            v["params"],
            json!({"style": "punch", "scale": 1.3, "every": 4})
        );
        assert_eq!(serde_json::from_value::<EffectUse>(v).unwrap(), u);
        assert_eq!(
            u.effect.describe(),
            "punch, 1.30x on every 4th beat [zoom on the beats]"
        );
        assert_eq!(
            punch(json!({"every": 1})).unwrap().describe(),
            "pulse, 1.12x on every beat [zoom on the beats]"
        );
        punch(json!({"scale": 1.04, "every": 1})).unwrap();
    }

    #[test]
    fn bad_punch_in_params_name_the_effect_and_the_field() {
        for (params, want) in [
            (json!({"speed": 2}), "unknown field `speed`"),
            (
                json!({"style": "bounce"}),
                "style: unknown variant `bounce`",
            ),
            (json!({"scale": 1.03}), "scale 1.03 is outside 1.04 to 1.30"),
            (json!({"scale": 1.31}), "scale 1.31 is outside 1.04 to 1.30"),
            (json!({"scale": "big"}), "scale: invalid type"),
            (json!({"every": 3}), "every 3 is not 1, 2 or 4"),
            (json!({"every": 0}), "every 0 is not 1, 2 or 4"),
            (json!({"every": 8}), "every 8 is not 1, 2 or 4"),
            (json!({"every": 1.5}), "every: invalid type"),
            (json!({"every": -2}), "every: invalid value"),
        ] {
            let got = reason(punch(params.clone()).unwrap_err());
            assert!(got.starts_with("punch-in: "), "{params}: {got}");
            assert!(got.contains(want), "{params}: {got}");
        }
    }

    #[test]
    fn punch_in_covers_one_to_sixteen_slots_and_at_most_thirty_seconds() {
        let ok = |secs: &[f64], first: usize, last: usize| {
            check(&[punch_over(first, last, json!({}))], &cuts(secs))
        };
        ok(&[1.0; 16], 1, 16).unwrap();
        ok(&[0.5], 1, 1).unwrap();
        ok(&[30.0], 1, 1).unwrap();
        // Inner joints are free: it composes nothing.
        let mut slots = cuts(&[2.0; 4]);
        slots[2].cut_in = false;
        check(&[punch_over(1, 4, json!({}))], &slots).unwrap();
        for (secs, first, last, want) in [
            (
                vec![1.0; 17],
                1,
                17,
                "effect 1 (punch-in): covers 17 slots (1-17); a punch-in covers 1 to 16",
            ),
            (
                vec![10.0, 10.0, 11.0],
                1,
                3,
                "effect 1 (punch-in): slots 1-3 run 31.00 s; a punch-in needs 0 to 30 s",
            ),
            (vec![31.0], 1, 1, "slot 1 runs 31.00 s"),
        ] {
            let got = reason(ok(&secs, first, last).unwrap_err());
            assert!(got.contains(want), "{got}");
        }
        // One effect per slot: not with a title on one of its slots.
        let got = reason(
            check(
                &[use_of(2, 3), punch_over(3, 4, json!({}))],
                &cuts(&[2.0; 4]),
            )
            .unwrap_err(),
        );
        assert!(
            got.contains("effects 1 (title) and 2 (punch-in) both cover slot 3"),
            "{got}"
        );
        assert_eq!(EffectKind::PunchIn.role(), Role::Overlay);
        assert!(!EffectKind::PunchIn.cutout());
        let s = EffectKind::PunchIn.params_schema();
        for field in ["style", "scale", "every"] {
            assert!(s["properties"][field].is_object(), "{s}");
        }
        assert_eq!(s["properties"]["every"]["enum"], json!([1, 2, 4]), "{s}");
        assert_eq!(s["properties"]["scale"]["minimum"], json!(1.04), "{s}");
        assert_eq!(s["properties"]["scale"]["maximum"], json!(1.3), "{s}");
        assert_eq!(s["additionalProperties"], json!(false), "{s}");
        assert!(s.get("required").is_none(), "{s}");
        assert_eq!(EffectKind::parse("punch-in").unwrap(), EffectKind::PunchIn);
    }

    #[test]
    fn the_effects_that_place_faces_are_shape_split_and_punch_in() {
        let faces: Vec<EffectKind> = EffectKind::ALL
            .into_iter()
            .filter(|k| k.places_faces())
            .collect();
        assert_eq!(faces, [EffectKind::ShapeSplit, EffectKind::PunchIn]);
    }

    #[test]
    fn punch_in_needs_the_beat_grid_and_a_hit_somewhere_in_its_range() {
        // A beat every 0.5 s; four 2 s slots.
        let beats: Vec<f64> = (0..=16).map(|i| f64::from(i) * 0.5).collect();
        let slots = cuts(&[2.0; 4]);
        let fx = [use_of(1, 1), punch_over(2, 3, json!({"every": 2}))];
        check_beats(&fx, Some(&beats), &slots).unwrap();
        // Titles and other effects do not need a grid.
        check_beats(&fx[..1], None, &slots).unwrap();
        let got = reason(check_beats(&fx, None, &slots).unwrap_err());
        assert!(
            got.starts_with("effect 2 (punch-in over slots 2-3): punch-in zooms on the music's beats, and this reel has no beat grid"),
            "{got}"
        );
        // Every 4th beat on 4-beat slots: none, with each slot's count.
        let fx = [punch_over(2, 3, json!({"every": 4}))];
        let got = reason(check_beats(&fx, Some(&beats), &slots).unwrap_err());
        assert!(
            got.starts_with("effect 1 (punch-in over slots 2-3): no slot gets a hit"),
            "{got}"
        );
        assert!(got.contains("every 4th beat"), "{got}");
        assert!(got.contains("slots 2-3 hold 3, 3 such beat(s)"), "{got}");
        assert!(got.contains("use every 1 or 2, or longer slots"), "{got}");
        // One longer slot in the range is enough; the short one gets none.
        let slots = cuts(&[2.0, 2.0, 3.0, 1.0]);
        check_beats(&fx, Some(&beats), &slots).unwrap();
        // Beats count from each slot's own cut: off the grid by a quarter
        // second, slot 2 (0.25-2.25 s) holds four beats after its cut, and
        // the fourth is a hit.
        let slots = cuts(&[0.25, 2.0, 2.0, 1.75]);
        check_beats(&fx, Some(&beats), &slots).unwrap();
    }

    #[test]
    fn the_safe_zone_scales_per_axis() {
        assert_eq!(safe_zone(1080, 1920), SAFE_ZONE);
        assert_eq!(safe_zone(540, 960), [60.0, 144.0, 444.0, 624.0]);
        let [x0, y0, x1, y1] = safe_zone(1920, 1080);
        assert!((x0 - 213.333).abs() < 1e-3 && (x1 - 1578.667).abs() < 1e-3);
        assert!((y0 - 162.0).abs() < 1e-9 && (y1 - 702.0).abs() < 1e-9);
    }
}
