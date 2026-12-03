//! Built-in effects (ADR-0015 decisions 4 and 5).
//!
//! An effect is one variant of [`EffectKind`]: a Rust params type
//! (`deny_unknown_fields`, ranges checked here, a JSON Schema for agents)
//! plus one embedded JS module the composition writer mounts. Nothing is
//! loaded from disk. An [`EffectUse`] anchors an effect to a contiguous
//! range of base-track slots; [`check`] is the one rule set projects and
//! timelines share.

use crate::{Error, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::ops::RangeInclusive;

/// The built-in effects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EffectKind {
    /// Big type over a run of slots.
    Title,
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
    pub const ALL: [EffectKind; 1] = [EffectKind::Title];
    pub const NAMES: &'static str = "title";

    /// The effect named `name`, or the valid names.
    pub fn parse(name: &str) -> Result<EffectKind> {
        serde_json::from_value(Value::String(name.to_string())).map_err(|_| Error::InvalidEffect {
            reason: format!("unknown effect {name:?}; valid: {}", Self::NAMES),
        })
    }

    pub fn id(self) -> &'static str {
        match self {
            EffectKind::Title => "title",
        }
    }

    /// The newest params version this build draws.
    pub fn version(self) -> u32 {
        match self {
            EffectKind::Title => 1,
        }
    }

    /// `overlay` draws over its slots; a covering effect would compose them.
    pub fn role(self) -> &'static str {
        match self {
            EffectKind::Title => "overlay",
        }
    }

    pub fn summary(self) -> &'static str {
        match self {
            EffectKind::Title => {
                "Bold title (and optional accent-coloured subtitle) over a run of slots: words \
                 rise in from a clipped line, staggered, then leave upward just before the \
                 range ends; a dark gradient scrim keeps it legible; drawn inside the safe zone."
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
        }
    }

    /// The JSON Schema of this effect's params.
    pub fn params_schema(self) -> Value {
        let schema = match self {
            EffectKind::Title => schemars::schema_for!(TitleParams),
        };
        serde_json::to_value(schema).expect("a schema serializes")
    }

    /// The embedded module that registers this effect with the runtime.
    pub(crate) fn module(self) -> &'static str {
        match self {
            EffectKind::Title => include_str!("../effects/title.js"),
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
        }
    }

    pub fn kind(&self) -> EffectKind {
        match self {
            Effect::Title(_) => EffectKind::Title,
        }
    }

    /// The params as stored and as the effect's module receives them.
    pub fn params_json(&self) -> Value {
        match self {
            Effect::Title(p) => serde_json::to_value(p).expect("params serialize"),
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
        check_text("text", &self.text)?;
        if self.text.is_empty() {
            return Err("text is empty; a title needs 1 to 40 characters".into());
        }
        self.subtitle = self
            .subtitle
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if let Some(s) = &self.subtitle {
            check_text("subtitle", s)?;
        }
        let hex = self.accent.strip_prefix('#').unwrap_or("");
        if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("accent {:?} is not a #rrggbb colour", self.accent));
        }
        self.accent = self.accent.to_ascii_lowercase();
        Ok(self)
    }
}

/// Refuse text that is too long, holds control, format or private-use
/// characters (newlines, zero-width and bidi controls, the font's own
/// private glyphs), or that the bundled font cannot draw.
fn check_text(field: &str, s: &str) -> std::result::Result<(), String> {
    let n = s.chars().count();
    if n > MAX_TEXT_CHARS {
        return Err(format!(
            "{field} is {n} characters; at most {MAX_TEXT_CHARS}"
        ));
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
pub fn check(effects: &[EffectUse], slot_secs: &[f64]) -> Result<()> {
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
            if !lim.slot_secs.contains(&secs) {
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
        let Effect::Title(p) = title(json!({"text": "  Kashmir ", "subtitle": ""})).unwrap();
        assert_eq!(p.text, "Kashmir");
        assert_eq!(p.subtitle, None);
        assert_eq!(p.position, Position::Centre);
        assert_eq!(p.accent, "#ffd166");
        let Effect::Title(p) = title(json!({
            "text": "Kashmir", "subtitle": "2026", "position": "center", "accent": "#FFAA00"
        }))
        .unwrap();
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

    #[test]
    fn check_refuses_bad_ranges_overlaps_and_limits_naming_the_effect() {
        let secs = [1.0; 13];
        check(&[use_of(2, 3), use_of(4, 5)], &secs[..5]).unwrap();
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
            let got = reason(check(&uses, &secs[..n]).unwrap_err());
            assert!(got.contains(want), "{got}");
        }
        let got = reason(check(&[use_of(1, 2)], &[7.0, 6.0]).unwrap_err());
        assert!(
            got.contains("slots 1-2 run 13.00 s; a title needs 1.5 to 12 s"),
            "{got}"
        );
        let got = reason(check(&[use_of(1, 1)], &[13.0]).unwrap_err());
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

    #[test]
    fn names_parse_and_list() {
        assert_eq!(EffectKind::parse("title").unwrap(), EffectKind::Title);
        let e = reason(EffectKind::parse("sparkle").unwrap_err());
        assert!(e.contains("valid: title"), "{e}");
        assert_eq!(
            EffectKind::ALL.map(EffectKind::id).join(", "),
            EffectKind::NAMES
        );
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
