//! Reel recipes (goals-v0.9.md phase 3): one shareable JSON file that says
//! what a reel should feel like, never which clips it uses. A recipe maps
//! the parts of a reel — its opening, its calm stretches, the music's drops
//! and its closing — to search queries and preferences; the planner turns it
//! into an ordinary cut list against whatever library and track it is given.
//! The cut list stays the render's ground truth, and the recipe it came from
//! is recorded beside it.
//!
//! Recipes are data: every field is declared here, unknown fields are
//! refused, and nothing in one is evaluated. Query templates take named
//! parameters (`{place}`) supplied when planning. The format is versioned by
//! its `recipe` field; see docs/recipes/README.md for what may change within
//! a version.
//!
//! A section may also ask for an effect, or list alternatives tried in
//! order (format 2). The planner places it after the cut list is planned,
//! only where the footage fits it; the rules are the pure functions under
//! "Placing a section's effect" below, and every section asking for effects
//! gets one note saying where its effect went or why not.

use crate::reel::{self, Slot, Transition};
use anyhow::Result;
use eidetic_render::effects::text_behind::FrameBand;
use eidetic_render::effects::{
    Effect, EffectKind, EffectUse, FreezeTitleParams, PunchInParams, ShapeSplitParams,
    SubjectPopParams, TextBehindParams, punch_in,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

/// The newest format version this build reads: 1, or 2 for a recipe whose
/// sections ask for effects. Every version from 1 up to it is read.
pub const FORMAT: u32 = 2;
/// A recipe file is a few kilobytes; anything larger is not one.
pub const MAX_BYTES: u64 = 64 * 1024;
const MAX_SECTIONS: usize = 4;
const MAX_QUERIES: usize = 6;
const MAX_TEXT: usize = 200;
const MAX_PARAMS: usize = 8;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Recipe {
    /// Format version: 1, or 2 when a section has an `effect`.
    pub recipe: u32,
    /// Short name, e.g. "Trip montage".
    pub name: String,
    /// What the recipe is for and what it looks like.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Named values the query templates use as `{name}`, supplied when
    /// planning (or taken from `default`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, Param>,
    /// The joint between shots inside a section unless the section sets its
    /// own: cut, crossfade, dip, slide or whip, optionally `:secs`, or
    /// flash (a cut under a white flash), optionally `:FADE` or
    /// `:FADE:STRENGTH`. Default cut. Joints between sections are always a
    /// short crossfade.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transition: Option<String>,
    /// One colour grade over the whole reel: natural, vivid, warm, cool,
    /// film or mono (default natural). A look given when planning wins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub look: Option<crate::reel::Look>,
    /// Which way up the reel is: portrait (1080x1920) or landscape
    /// (1920x1080). A size given when planning (--portrait or --size, MCP
    /// portrait) wins, with a note. Absent: 1920x1080 unless the planner is
    /// given a size. Any format version.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "de_orientation"
    )]
    pub orientation: Option<Orientation>,
    /// How shots are ordered once chosen: `score` (default) leaves them
    /// where the planner put them; `time` puts the reel in the order the
    /// shots were taken, a story from first to last, keeping the opening
    /// shot, each drop's hero and the last shot in place.
    #[serde(default, skip_serializing_if = "is_default")]
    pub order: Order,
    /// One to four sections, each a different role.
    pub sections: Vec<Section>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Order {
    #[default]
    Score,
    Time,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Orientation {
    Portrait,
    Landscape,
}

impl Orientation {
    /// The frame a reel of this orientation is planned at.
    pub fn size(self) -> (u32, u32) {
        match self {
            Orientation::Portrait => (1080, 1920),
            Orientation::Landscape => (1920, 1080),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Orientation::Portrait => "portrait",
            Orientation::Landscape => "landscape",
        }
    }

    /// Whether a `w`x`h` frame is this way up; a square frame is neither.
    fn fits(self, (w, h): (u32, u32)) -> bool {
        match self {
            Orientation::Portrait => h > w,
            Orientation::Landscape => w > h,
        }
    }
}

/// serde names an unknown field itself, but not a field whose value is
/// not one it allows.
fn de_orientation<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<Orientation>, D::Error> {
    Option::<Orientation>::deserialize(d)
        .map_err(|e| serde::de::Error::custom(format_args!("orientation: {e}")))
}

/// The frame a reel is planned at: the size the caller `given` (CLI
/// --portrait/--size, MCP portrait), else the recipe's orientation, else
/// 1920x1080; and, when `given` is not the recipe's orientation, the one
/// note saying so.
pub fn frame_size(r: Option<&Recipe>, given: Option<(u32, u32)>) -> ((u32, u32), Option<String>) {
    let ours = r.and_then(|r| r.orientation.map(|o| (r, o)));
    match (given, ours) {
        (Some(size), Some((r, o))) if !o.fits(size) => {
            let (w, h) = o.size();
            let note = format!(
                "orientation: the recipe {:?} is {} ({w}x{h}); the {}x{} asked for when planning \
                 wins (leave out --portrait and --size, or MCP portrait, to follow the recipe)",
                r.name,
                o.name(),
                size.0,
                size.1
            );
            (size, Some(note))
        }
        (Some(size), _) => (size, None),
        (None, Some((_, o))) => (o.size(), None),
        (None, None) => (Orientation::Landscape.size(), None),
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Param {
    /// What the value means, e.g. "where the trip went".
    pub description: String,
    /// Used when planning supplies no value. Without one the value is
    /// required.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Section {
    /// Which part of the reel this section fills.
    pub role: Role,
    /// Search query templates; the section's shots are the best hits of
    /// all of them together.
    pub queries: Vec<String>,
    /// Photos only, videos only, or either (default).
    #[serde(default, skip_serializing_if = "is_default")]
    pub kind: Kind,
    /// Prefer or avoid shots with faces in them (default: either).
    #[serde(default, skip_serializing_if = "is_default")]
    pub faces: Lean,
    /// Prefer moving footage (default for the drop role) or not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub motion: Option<Lean>,
    /// Only shots containing this named person (a template; see
    /// `eidetic persons`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub person: Option<String>,
    /// The joint between shots inside this section; see the recipe-wide
    /// `transition`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transition: Option<String>,
    /// An effect to place in this section where its footage fits it
    /// (format 2): shape-split, text-behind-subject, punch-in, subject-pop
    /// or freeze-title (only ever on the reel's last slot, so in practice
    /// the closing section's), with that effect's params beside `use`. Or an array of
    /// 1 to 3 of them: alternatives tried in order, the first that places
    /// wins and the rest are not tried.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect: Option<SectionEffects>,
}

/// The effect a section asks for: `use` names it and the other fields are
/// its params, checked by the effect itself (see [`check`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SectionEffect {
    #[serde(rename = "use")]
    pub kind: String,
    #[serde(flatten)]
    pub params: Map<String, Value>,
}

/// A section's `effect` as written: one effect, or alternatives in the
/// order they are tried. Written back in the same shape.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged, try_from = "Value")]
pub enum SectionEffects {
    One(SectionEffect),
    Alternatives(Vec<SectionEffect>),
}

/// The most alternatives a section lists.
const MAX_ALTERNATIVES: usize = 3;

impl SectionEffects {
    /// The effects asked for, in the order they are tried.
    pub fn alternatives(&self) -> &[SectionEffect] {
        match self {
            SectionEffects::One(e) => std::slice::from_ref(e),
            SectionEffects::Alternatives(v) => v,
        }
    }
}

/// Through a `Value`, so an error inside an alternative names which one.
impl TryFrom<Value> for SectionEffects {
    type Error = String;

    fn try_from(v: Value) -> std::result::Result<Self, String> {
        match v {
            Value::Object(_) => serde_json::from_value(v)
                .map(SectionEffects::One)
                .map_err(|e| e.to_string()),
            Value::Array(items) => items
                .into_iter()
                .enumerate()
                .map(|(j, v)| serde_json::from_value(v).map_err(|e| format!("effect[{j}]: {e}")))
                .collect::<std::result::Result<_, _>>()
                .map(SectionEffects::Alternatives),
            _ => Err(format!(
                "effect: an effect object, or an array of 1 to {MAX_ALTERNATIVES} of them"
            )),
        }
    }
}

impl JsonSchema for SectionEffects {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "SectionEffects".into()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let one = generator.subschema_for::<SectionEffect>();
        schemars::json_schema!({
            "anyOf": [
                one,
                {
                    "type": "array",
                    "items": one,
                    "minItems": 1,
                    "maxItems": MAX_ALTERNATIVES,
                    "description": "Alternatives tried in order: the first that places wins \
                        and the rest are not tried. Two of the same effect need different params."
                }
            ]
        })
    }
}

/// The effects a recipe section may ask for.
const PLACEABLE: [EffectKind; 5] = [
    EffectKind::ShapeSplit,
    EffectKind::TextBehindSubject,
    EffectKind::PunchIn,
    EffectKind::SubjectPop,
    EffectKind::FreezeTitle,
];

/// The fields of the text effects (text-behind-subject, freeze-title) that
/// are templates in a recipe; each effect has some of them.
const TEXT_FIELDS: [&str; 3] = ["text", "kicker", "subtitle"];

/// Whether `kind` is a text effect whose [`TEXT_FIELDS`] are templates.
fn is_text(kind: EffectKind) -> bool {
    matches!(
        kind,
        EffectKind::TextBehindSubject | EffectKind::FreezeTitle
    )
}

/// The placeholder a text template may use without declaring it: the place
/// name of the shot the text lands on.
const PLACE: &str = "place";

impl JsonSchema for SectionEffect {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "SectionEffect".into()
    }

    /// One branch per effect: its params' own schema plus `use`, with the
    /// text fields described as templates.
    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let mut branches = Vec::new();
        for kind in PLACEABLE {
            let mut schema = match kind {
                EffectKind::ShapeSplit => ShapeSplitParams::json_schema(generator),
                EffectKind::TextBehindSubject => TextBehindParams::json_schema(generator),
                EffectKind::PunchIn => PunchInParams::json_schema(generator),
                EffectKind::SubjectPop => SubjectPopParams::json_schema(generator),
                EffectKind::FreezeTitle => FreezeTitleParams::json_schema(generator),
                EffectKind::Title => unreachable!("{kind} is not in PLACEABLE"),
            };
            let obj = schema
                .as_object_mut()
                .expect("an effect's params schema is an object");
            obj.remove("title");
            obj.insert(
                "description".into(),
                Value::String(format!("{kind}: {}", kind.summary())),
            );
            let props = obj
                .entry("properties")
                .or_insert_with(|| Value::Object(Map::new()))
                .as_object_mut()
                .expect("properties is an object");
            for field in TEXT_FIELDS {
                if let Some(Value::Object(p)) = props.get_mut(field) {
                    let filled = p
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    p.insert(
                        "description".into(),
                        Value::String(format!(
                            "A template over the recipe's params plus {{{PLACE}}}, the chosen \
                             shot's place name. Filled in: {filled}"
                        )),
                    );
                }
            }
            props.insert(
                "use".into(),
                serde_json::json!({ "const": kind.id(), "description": "The effect." }),
            );
            obj.entry("required")
                .or_insert_with(|| Value::Array(Vec::new()))
                .as_array_mut()
                .expect("required is an array")
                .insert(0, Value::String("use".into()));
            obj.insert("additionalProperties".into(), Value::Bool(false));
            branches.push(schema.to_value());
        }
        schemars::json_schema!({ "oneOf": branches })
    }
}

/// The part of a reel a section fills. Opening is about the first 15% of
/// the reel, closing about the last 15%; drop is the music's high-energy
/// sections in between (none without music); calm is everything else. A
/// role the recipe leaves out is filled by its calm section, or the first
/// section it has.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Opening,
    Calm,
    Drop,
    Closing,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    #[default]
    Any,
    Photo,
    Video,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Lean {
    #[default]
    Any,
    Prefer,
    Avoid,
}

fn is_default<T: Default + PartialEq>(v: &T) -> bool {
    *v == T::default()
}

impl Role {
    /// The role as recipes and notes write it.
    pub fn name(self) -> &'static str {
        match self {
            Role::Opening => "opening",
            Role::Calm => "calm",
            Role::Drop => "drop",
            Role::Closing => "closing",
        }
    }
}

/// A section with its parameters filled in, ready to search.
#[derive(Debug, Clone, PartialEq)]
pub struct Planned {
    pub role: Role,
    pub queries: Vec<String>,
    pub kind: Kind,
    pub faces: Lean,
    pub motion: Lean,
    pub person: Option<String>,
    pub transition: Transition,
    /// The effects the section asks for, its alternatives in the order they
    /// are tried, their params checked; empty when it asks for none.
    pub effects: Vec<EffectAsk>,
}

/// A section's effect, ready to place.
#[derive(Debug, Clone, PartialEq)]
pub enum EffectAsk {
    ShapeSplit(ShapeSplitParams),
    /// A text-behind-subject or a freeze-title, its text still templates.
    Text(TextAsk),
    PunchIn(PunchInParams),
    SubjectPop(SubjectPopParams),
}

impl EffectAsk {
    pub fn kind(&self) -> EffectKind {
        match self {
            EffectAsk::ShapeSplit(_) => EffectKind::ShapeSplit,
            EffectAsk::Text(t) => t.kind,
            EffectAsk::PunchIn(_) => EffectKind::PunchIn,
            EffectAsk::SubjectPop(_) => EffectKind::SubjectPop,
        }
    }

    /// The effect as notes name it: its id, and a subject-pop's background
    /// (see [`pop_name`]).
    pub fn name(&self) -> String {
        match self {
            EffectAsk::SubjectPop(p) => pop_name(p),
            other => other.kind().id().to_string(),
        }
    }

    /// When [`place_effects`] places it: shape-splits change joints, so
    /// they go first; the frame checks of the person-matte effects go last.
    fn phase(&self) -> usize {
        match self {
            EffectAsk::ShapeSplit(_) => 0,
            EffectAsk::PunchIn(_) => 1,
            EffectAsk::Text(_) | EffectAsk::SubjectPop(_) => 2,
        }
    }
}

/// `subject-pop (blur)`, with `, amount 0.80` when the amount is not the
/// effect's default.
fn pop_name(p: &SubjectPopParams) -> String {
    let background = serde_json::to_value(p.background).expect("a background serializes");
    let background = background.as_str().expect("a background is a string");
    match Effect::new(EffectKind::SubjectPop, Value::Object(Map::new())) {
        Ok(Effect::SubjectPop(d)) if d.amount == p.amount => {
            format!("subject-pop ({background})")
        }
        _ => format!("subject-pop ({background}, amount {:.2})", p.amount),
    }
}

/// A text effect (text-behind-subject, freeze-title) whose text fields are
/// still templates: they are filled once the shot, and so its place name,
/// is known.
#[derive(Debug, Clone, PartialEq)]
pub struct TextAsk {
    kind: EffectKind,
    params: Map<String, Value>,
    /// The recipe's param values.
    values: BTreeMap<String, String>,
}

impl TextAsk {
    /// Whether any text field shows the shot's place name.
    pub fn needs_place(&self) -> bool {
        TEXT_FIELDS.iter().any(|f| {
            self.params
                .get(*f)
                .and_then(Value::as_str)
                .and_then(|t| placeholders(t).ok())
                .is_some_and(|names| names.iter().any(|n| n == PLACE))
        })
    }

    /// The effect with its templates filled from the recipe's values and
    /// `place`, checked as add_effect checks it; or why it is refused (a
    /// place name too long, say).
    pub fn text_for(&self, place: Option<&str>) -> std::result::Result<Effect, String> {
        let mut values = self.values.clone();
        match place {
            Some(p) => {
                values.insert(PLACE.into(), p.to_string());
            }
            None if self.needs_place() => return Err("the shot has no place name".into()),
            None => {}
        }
        let mut params = self.params.clone();
        for f in TEXT_FIELDS {
            if let Some(Value::String(t)) = params.get_mut(f) {
                *t = fill(t, &values);
            }
        }
        Effect::new(self.kind, Value::Object(params)).map_err(|e| e.to_string())
    }
}

/// Parse and check a recipe. Errors name where in the file they are and
/// what is allowed there; every problem is listed, not only the first.
pub fn parse(bytes: &[u8]) -> std::result::Result<Recipe, Vec<String>> {
    if bytes.len() as u64 > MAX_BYTES {
        return Err(vec![format!(
            "the recipe is {} bytes; a recipe is at most {MAX_BYTES}",
            bytes.len()
        )]);
    }
    // Version first, so a future format gets "unsupported version" rather
    // than a field-by-field complaint about things it legitimately has.
    if let Ok(v) = serde_json::from_slice::<serde_json::Value>(bytes) {
        match v.get("recipe") {
            Some(serde_json::Value::Number(n))
                if n.as_u64()
                    .is_some_and(|n| (1..=u64::from(FORMAT)).contains(&n)) => {}
            Some(other) => return Err(vec![unsupported(other)]),
            None => {
                return Err(vec![
                    "recipe: missing; a recipe starts with \"recipe\": 1 (the format version; 2 \
                     when a section has an effect)"
                        .into(),
                ]);
            }
        }
    }
    let recipe: Recipe = serde_json::from_slice(bytes).map_err(|e| vec![e.to_string()])?;
    let errors = check(&recipe);
    if errors.is_empty() {
        Ok(recipe)
    } else {
        Err(errors)
    }
}

fn unsupported(version: impl std::fmt::Display) -> String {
    format!(
        "recipe: format version {version} is not supported; this build reads versions 1 to {FORMAT}"
    )
}

/// Everything wrong with a structurally valid recipe.
pub fn check(r: &Recipe) -> Vec<String> {
    let mut errors = Vec::new();
    let text = |path: String, s: &str, errors: &mut Vec<String>| {
        if s.trim().is_empty() {
            errors.push(format!("{path}: empty"));
        } else if s.chars().count() > MAX_TEXT {
            errors.push(format!("{path}: longer than {MAX_TEXT} characters"));
        }
    };
    if !(1..=FORMAT).contains(&r.recipe) {
        errors.push(unsupported(r.recipe));
    }
    if r.sections.iter().any(|s| s.effect.is_some()) && r.params.contains_key(PLACE) {
        errors.push(format!(
            "params.{PLACE}: \"{PLACE}\" is reserved in a recipe with effects ({{{PLACE}}} is \
             the shot's place name)"
        ));
    }
    text("name".into(), &r.name, &mut errors);
    if r.description.chars().count() > 4 * MAX_TEXT {
        errors.push(format!(
            "description: longer than {} characters",
            4 * MAX_TEXT
        ));
    }
    if r.params.len() > MAX_PARAMS {
        errors.push(format!("params: at most {MAX_PARAMS}"));
    }
    for (name, p) in &r.params {
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        {
            errors.push(format!(
                "params.{name}: a parameter name is lowercase letters, digits and _"
            ));
        }
        text(
            format!("params.{name}.description"),
            &p.description,
            &mut errors,
        );
        if let Some(d) = &p.default {
            text(format!("params.{name}.default"), d, &mut errors);
        }
    }
    if let Some(t) = &r.transition
        && let Err(e) = crate::reel::Transition::parse(t)
    {
        errors.push(format!("transition: {e}"));
    }
    if r.sections.is_empty() || r.sections.len() > MAX_SECTIONS {
        errors.push(format!(
            "sections: one to {MAX_SECTIONS} sections, one per role (opening, calm, drop, closing)"
        ));
    }
    let mut used = std::collections::BTreeSet::new();
    let mut seen_roles = std::collections::BTreeSet::new();
    for (i, s) in r.sections.iter().enumerate() {
        let at = |field: &str| format!("sections[{i}].{field}");
        if !seen_roles.insert(s.role) {
            errors.push(format!(
                "{}: a second {:?} section; each role appears once",
                at("role"),
                s.role
            ));
        }
        if s.queries.is_empty() || s.queries.len() > MAX_QUERIES {
            errors.push(format!("{}: one to {MAX_QUERIES} queries", at("queries")));
        }
        let mut templates: Vec<(String, &str)> = s
            .queries
            .iter()
            .enumerate()
            .map(|(k, q)| (at(&format!("queries[{k}]")), q.as_str()))
            .collect();
        if let Some(p) = &s.person {
            templates.push((at("person"), p.as_str()));
        }
        for (path, t) in templates {
            text(path.clone(), t, &mut errors);
            match placeholders(t) {
                Ok(names) => {
                    for n in names {
                        if !r.params.contains_key(&n) {
                            errors.push(format!(
                                "{path}: uses {{{n}}}, which is not declared under params"
                            ));
                        }
                        used.insert(n);
                    }
                }
                Err(e) => errors.push(format!("{path}: {e}")),
            }
        }
        if s.kind == Kind::Photo && s.motion == Some(Lean::Prefer) {
            errors.push(format!(
                "{}: prefers motion but takes photos only; photos have no motion",
                at("motion")
            ));
        }
        if let Some(t) = &s.transition
            && let Err(e) = crate::reel::Transition::parse(t)
        {
            errors.push(format!("{}: {e}", at("transition")));
        }
        if let Some(effects) = &s.effect {
            check_effects(r, effects, &at("effect"), &mut used, &mut errors);
        }
    }
    for name in r.params.keys() {
        if !used.contains(name) {
            errors.push(format!("params.{name}: declared but no template uses it"));
        }
    }
    errors
}

/// Check one section's `effect` at `path`: allowed by the recipe's
/// version, 1 to [`MAX_ALTERNATIVES`] of them, each one as
/// [`check_effect`] checks it (at `path[j]` in an array), and no
/// alternative repeating an earlier one: the same effect with the same
/// params once its defaults are filled in, and for a text-behind-subject
/// the same templates.
fn check_effects(
    r: &Recipe,
    effects: &SectionEffects,
    path: &str,
    used: &mut std::collections::BTreeSet<String>,
    errors: &mut Vec<String>,
) {
    if r.recipe < 2 {
        errors.push(format!(
            "{path}: effects need \"recipe\": 2 (this recipe says {})",
            r.recipe
        ));
        return;
    }
    let alts = effects.alternatives();
    if alts.is_empty() || alts.len() > MAX_ALTERNATIVES {
        errors.push(format!(
            "{path}: {} alternatives; a section lists 1 to {MAX_ALTERNATIVES}",
            alts.len()
        ));
        return;
    }
    let at = |j: usize| match effects {
        SectionEffects::One(_) => path.to_string(),
        SectionEffects::Alternatives(_) => format!("{path}[{j}]"),
    };
    let mut checked: Vec<Option<Effect>> = Vec::new();
    for (j, e) in alts.iter().enumerate() {
        let effect = check_effect(r, e, &at(j), used, errors);
        let same = |&i: &usize| {
            effect.is_some()
                && checked[i] == effect
                && TEXT_FIELDS
                    .iter()
                    .all(|f| e.params.get(*f) == alts[i].params.get(*f))
        };
        if let Some(i) = (0..j).find(same) {
            errors.push(format!(
                "{}: the same {} as {}; alternatives of one effect need different params",
                at(j),
                e.kind,
                at(i)
            ));
        }
        checked.push(effect);
    }
}

/// Check one effect at `path`: an effect a recipe can place, its templates
/// over declared params (or `{place}`), and params the effect itself
/// accepts once filled. Params the templates use are added to `used`.
/// Returns the checked effect, a text-behind-subject's templates filled
/// with stand-ins.
fn check_effect(
    r: &Recipe,
    e: &SectionEffect,
    path: &str,
    used: &mut std::collections::BTreeSet<String>,
    errors: &mut Vec<String>,
) -> Option<Effect> {
    let Some(kind) = PLACEABLE.into_iter().find(|k| k.id() == e.kind) else {
        errors.push(format!(
            "{path}.use: unknown effect {:?}; a recipe places {}",
            e.kind,
            list(&PLACEABLE.map(EffectKind::id), "or")
        ));
        return None;
    };
    let mut params = e.params.clone();
    if is_text(kind) {
        for field in TEXT_FIELDS {
            let Some(Value::String(t)) = params.get_mut(field) else {
                continue;
            };
            let names = match placeholders(t) {
                Ok(names) => names,
                Err(why) => {
                    errors.push(format!("{path}.{field}: {why}"));
                    return None;
                }
            };
            let mut values = BTreeMap::new();
            for n in names {
                if n != PLACE && !r.params.contains_key(&n) {
                    errors.push(format!(
                        "{path}.{field}: uses {{{n}}}, which is not declared under params \
                         ({{{PLACE}}} is the shot's place name)"
                    ));
                    return None;
                }
                // A stand-in: the filled text is checked again when placed.
                values.insert(n.clone(), "X".to_string());
                used.insert(n);
            }
            *t = fill(t, &values);
        }
    }
    Effect::new(kind, Value::Object(params))
        .map_err(|why| errors.push(format!("{path}: {why}")))
        .ok()
}

/// The `{name}` placeholders in a template, in order; `{{` and `}}` are
/// literal braces.
fn placeholders(t: &str) -> std::result::Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut chars = t.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' if chars.peek() == Some(&'{') => {
                chars.next();
            }
            '}' if chars.peek() == Some(&'}') => {
                chars.next();
            }
            '{' => {
                let mut name = String::new();
                let mut closed = false;
                for c in chars.by_ref() {
                    if c == '}' {
                        closed = true;
                        break;
                    }
                    name.push(c);
                }
                if !closed || name.is_empty() || name.contains('{') {
                    return Err("an unclosed or empty {placeholder}".into());
                }
                out.push(name);
            }
            '}' => return Err("a } without its {; write }} for a literal brace".into()),
            _ => {}
        }
    }
    Ok(out)
}

fn fill(t: &str, values: &BTreeMap<String, String>) -> String {
    let mut out = String::with_capacity(t.len());
    let mut chars = t.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' if chars.peek() == Some(&'{') => {
                chars.next();
                out.push('{');
            }
            '}' if chars.peek() == Some(&'}') => {
                chars.next();
                out.push('}');
            }
            '{' => {
                let name: String = chars.by_ref().take_while(|&c| c != '}').collect();
                out.push_str(&values[&name]);
            }
            c => out.push(c),
        }
    }
    out
}

/// The recipe's sections with `given` parameters (falling back to their
/// defaults) filled in. Refuses undeclared or missing values, naming them.
pub fn plan(r: &Recipe, given: &BTreeMap<String, String>) -> Result<Vec<Planned>> {
    for name in given.keys() {
        anyhow::ensure!(
            r.params.contains_key(name),
            "the recipe {:?} has no parameter {name:?}; it takes: {}",
            r.name,
            param_list(r)
        );
    }
    let mut values = BTreeMap::new();
    for (name, p) in &r.params {
        let v = given
            .get(name)
            .or(p.default.as_ref())
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "the recipe {:?} needs a value for {name:?} ({}); pass it as --param {name}=…",
                    r.name,
                    p.description
                )
            })?;
        values.insert(name.clone(), v.clone());
    }
    let default_joint = match &r.transition {
        Some(t) => Transition::parse(t)?,
        None => Transition::Cut,
    };
    r.sections
        .iter()
        .map(|s| {
            Ok(Planned {
                role: s.role,
                queries: s.queries.iter().map(|q| fill(q, &values)).collect(),
                kind: s.kind,
                faces: s.faces,
                motion: s.motion.unwrap_or(if s.role == Role::Drop {
                    Lean::Prefer
                } else {
                    Lean::Any
                }),
                person: s.person.as_ref().map(|p| fill(p, &values)),
                transition: match &s.transition {
                    Some(t) => Transition::parse(t)?,
                    None => default_joint,
                },
                effects: s
                    .effect
                    .iter()
                    .flat_map(SectionEffects::alternatives)
                    .map(|e| effect_ask(e, &values))
                    .collect::<Result<_>>()?,
            })
        })
        .collect()
}

/// The typed form of an effect [`check`] accepted.
fn effect_ask(e: &SectionEffect, values: &BTreeMap<String, String>) -> Result<EffectAsk> {
    let kind = EffectKind::parse(&e.kind)?;
    if is_text(kind) {
        return Ok(EffectAsk::Text(TextAsk {
            kind,
            params: e.params.clone(),
            values: values.clone(),
        }));
    }
    match Effect::new(kind, Value::Object(e.params.clone()))? {
        Effect::ShapeSplit(p) => Ok(EffectAsk::ShapeSplit(p)),
        Effect::PunchIn(p) => Ok(EffectAsk::PunchIn(p)),
        Effect::SubjectPop(p) => Ok(EffectAsk::SubjectPop(p)),
        other => anyhow::bail!("a recipe cannot place the effect {}", other.kind()),
    }
}

fn param_list(r: &Recipe) -> String {
    if r.params.is_empty() {
        "no parameters".into()
    } else {
        r.params.keys().cloned().collect::<Vec<_>>().join(", ")
    }
}

/// `name=value` pairs from the command line.
pub fn parse_params(pairs: &[String]) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for p in pairs {
        let (k, v) = p
            .split_once('=')
            .ok_or_else(|| anyhow::anyhow!("--param expects name=value, got {p:?}"))?;
        anyhow::ensure!(
            out.insert(k.trim().to_string(), v.to_string()).is_none(),
            "--param {k} given twice"
        );
    }
    Ok(out)
}

/// Which section fills each span. `hot[i]` = span i lies in a high-energy
/// section of the music. Opening takes the spans that start in the first
/// 15% of the reel and closing those that end in its last 15% (each at
/// least one span, closing winning a span both claim); drop takes the hot
/// spans in between; calm the rest. A role the recipe lacks falls back to
/// calm, then to the first section listed.
pub fn assign(sections: &[Planned], starts: &[f64], hot: &[bool], total: f64) -> Vec<usize> {
    const EDGE: f64 = 0.15;
    let n = starts.len();
    let index = |role: Role| sections.iter().position(|s| s.role == role);
    let fallback = index(Role::Calm).unwrap_or(0);
    let pick = |role: Role| index(role).unwrap_or(fallback);
    (0..n)
        .map(|i| {
            let end = starts.get(i + 1).copied().unwrap_or(total);
            let opening = i == 0 || starts[i] < total * EDGE;
            let closing = i + 1 == n || end > total * (1.0 - EDGE);
            if closing && n > 1 {
                pick(Role::Closing)
            } else if opening {
                pick(Role::Opening)
            } else if hot[i] {
                pick(Role::Drop)
            } else {
                pick(Role::Calm)
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Placing a section's effect
//
// Pure rules over a planned cut list: `section_of[i]` is slot i's section,
// the section of the span the slot starts on (a list that runs past the
// slots is accepted; the entries past them are ignored).
// Each rule returns the use it placed, if any, and its one note, which
// `place_effects` puts after the section's label.
// ---------------------------------------------------------------------------

/// The most shots one text-behind-subject or one subject-pop alternative
/// is checked on while planning: each check mattes every visible frame (up
/// to 180 for a text-behind-subject's 6 s, 240 for a subject-pop's 8 s, at
/// about 3 frames a second on a CPU).
pub const MAX_CUTOUT_TRIES: usize = 3;

/// The plan's check of slot `i` for the text `p` at `size` on `frames`
/// (see [`Cutout::text`]: every visible frame the render checks for a
/// text-behind-subject, the frozen frame for a freeze-title), its bands
/// from `bands`, judged by the same [`reel::check_text_behind`]. So a
/// placed use is one the full-size render's check accepts on the slot as
/// planned.
pub fn check_candidate(
    slots: &[Slot],
    i: usize,
    p: &TextBehindParams,
    frames: reel::Frames,
    size: (u32, u32),
    bands: impl FnOnce(&[usize]) -> Result<Vec<FrameBand>>,
) -> std::result::Result<(), Refusal> {
    reel::check_text_behind(slots[i].duration, frames, p, size, bands)
        .map(|_| ())
        .map_err(|e| Refusal::Shot(format!("{e:#}")))
}

/// The plan's check of slot `i` for a subject-pop: every visible frame the
/// render checks ([`reel::Frames::Every`]), the person's share of each
/// from `fractions`, judged by the same [`reel::check_subject_pop`]. The
/// check does not depend on the background or the amount.
pub fn check_pop_candidate(
    slots: &[Slot],
    i: usize,
    fractions: impl FnOnce(&[usize]) -> Result<Vec<f64>>,
) -> std::result::Result<(), Refusal> {
    reel::check_subject_pop(slots[i].duration, reel::Frames::Every, fractions)
        .map_err(|e| Refusal::Shot(format!("{e:#}")))
}

/// Which person-matte effect a frame check is for.
#[derive(Debug, Clone, Copy)]
pub enum Cutout<'a> {
    Text(&'a TextBehindParams),
    Pop,
    /// A freeze-title: its title judged as a text-behind-subject's text on
    /// its one frozen frame ([`reel::Frames::freeze`]).
    Freeze(&'a FreezeTitleParams),
}

impl Cutout<'_> {
    /// The text a text effect's check judges on a slot of `secs`, and on
    /// which frames: a text-behind-subject's on every visible frame, a
    /// freeze-title's title on its frozen frame. None for a subject-pop.
    pub fn text(self, secs: f64) -> Option<(TextBehindParams, reel::Frames)> {
        match self {
            Cutout::Text(p) => Some((p.clone(), reel::Frames::Every)),
            Cutout::Freeze(p) => Some((p.text_behind(), reel::Frames::freeze(secs, p.hold))),
            Cutout::Pop => None,
        }
    }
}

/// Why the frame check refused a person-matte effect.
#[derive(Debug, Clone, PartialEq)]
pub enum Refusal {
    /// This shot does not take the effect; the next one may.
    Shot(String),
    /// No shot can be checked (no matte model, no ffmpeg): stop trying.
    Unavailable(String),
}

/// Slot indices of section `k`, among the first `n`.
fn slots_of(section_of: &[usize], n: usize, k: usize) -> impl Iterator<Item = usize> + '_ {
    (0..n.min(section_of.len())).filter(move |&i| section_of[i] == k)
}

/// Why slot `i` cannot take the one-slot person-matte effect `kind`
/// without a check: its length is out of the effect's limits, or it is not
/// cover-framed under `fit`.
fn unfit(kind: EffectKind, slots: &[Slot], i: usize, fit: reel::Fit) -> Option<String> {
    let lim = kind.limits();
    let secs = slots[i].duration;
    if !(secs >= lim.slot_secs.start() - 1e-6 && secs <= lim.slot_secs.end() + 1e-6) {
        return Some(format!(
            "it runs {secs:.2} s; a {kind}'s slot runs {} to {} s",
            lim.slot_secs.start(),
            lim.slot_secs.end()
        ));
    }
    reel::cover_refusal(&slots[i], i + 1, fit)
}

/// `a-b`, 1-based, for a range of slot indices.
fn slot_range(first: usize, last: usize) -> String {
    format!("{}-{}", first + 1, last + 1)
}

/// Whether slots `i` and `j` repeat each other (see `near_duplicates`).
fn repeats(slots: &[Slot], i: usize, j: usize) -> bool {
    let names =
        |a: usize, b: usize| reel::similar_to(slots, a).is_some_and(|v| v.contains(&(b + 1)));
    names(i, j) || names(j, i)
}

/// Put section `k`'s shape-split on the first run of consecutive slots in
/// its first stretch that meets the effect's limits (every slot short
/// enough, the run's total within bounds, exactly `shapes.len() + 1` slots
/// when `shapes` is given) and in which no slot repeats another. The joints
/// inside the run become cuts; the joint into it is left as planned.
pub fn place_shape_split(
    slots: &mut [Slot],
    section_of: &[usize],
    k: usize,
    label: &str,
    p: &ShapeSplitParams,
) -> (Option<EffectUse>, String) {
    let kind = EffectKind::ShapeSplit;
    let not = |why: String| (None, format!("{kind} not placed: {why}"));
    let n = slots.len().min(section_of.len());
    let Some(start) = slots_of(section_of, n, k).next() else {
        return not("no slot of the reel is in this section".into());
    };
    let end = (start..n).find(|&i| section_of[i] != k).unwrap_or(n);
    let run = shape_split_run(slots, start..end, label, p);
    let run = match run {
        Ok(run) => run,
        Err(why) => return not(why),
    };
    let (first, last) = (run[0], run[run.len() - 1]);
    let mut changed = 0;
    // A flash is already a hard cut, so it stays.
    for &i in &run[1..] {
        if !slots[i].transition_in.is_cut() {
            slots[i].transition_in = Transition::Cut;
            changed += 1;
        }
    }
    let total: f64 = run.iter().map(|&i| slots[i].duration).sum();
    let joints = if changed > 0 {
        format!("; {changed} joint(s) inside it became cuts")
    } else {
        String::new()
    };
    (
        Some(EffectUse {
            effect: Effect::ShapeSplit(p.clone()),
            first: first + 1,
            last: last + 1,
            seed: 0,
        }),
        format!(
            "{kind} placed on slots {} ({total:.1} s){joints}",
            slot_range(first, last)
        ),
    )
}

/// The slots [`place_shape_split`] puts a shape-split on within the
/// stretch `range`, or why there are none.
fn shape_split_run(
    slots: &[Slot],
    range: std::ops::Range<usize>,
    label: &str,
    p: &ShapeSplitParams,
) -> std::result::Result<Vec<usize>, String> {
    let lim = EffectKind::ShapeSplit.limits();
    let (start, end) = (range.start, range.end);
    let stretch = format!("slots {}", slot_range(start, end - 1));
    let (min, max) = match &p.shapes {
        Some(s) => (s.len() + 1, s.len() + 1),
        None => (*lim.slots.start(), *lim.slots.end()),
    };
    let need = match &p.shapes {
        Some(s) => format!(
            "{min} slots in a row (one more than its {} shapes)",
            s.len()
        ),
        None => format!("{min} slots in a row"),
    };
    if end - start < min {
        return Err(format!(
            "the {label}'s first stretch ({stretch}) has only {} slot(s); it needs {need}",
            end - start
        ));
    }
    let secs = |i: usize| slots[i].duration;
    let short = |i: usize| {
        let s = secs(i);
        s >= lim.slot_secs.start() - 1e-6 && s <= lim.slot_secs.end() + 1e-6
    };
    // The longest run from `from` within the limits, stopping before a
    // slot that repeats one already in it when `distinct`.
    let run_from = |from: usize, distinct: bool| -> Vec<usize> {
        let mut run: Vec<usize> = Vec::new();
        let mut total = 0.0;
        for i in from..end {
            if run.len() == max
                || !short(i)
                || total + secs(i) > lim.total_secs.end() + 1e-6
                || (distinct && run.iter().any(|&j| repeats(slots, i, j)))
            {
                break;
            }
            run.push(i);
            total += secs(i);
        }
        run
    };
    let fits = |run: &Vec<usize>| {
        run.len() >= min
            && run.iter().map(|&i| secs(i)).sum::<f64>() >= lim.total_secs.start() - 1e-6
    };
    if let Some(run) = (start..end).map(|s| run_from(s, true)).find(fits) {
        return Ok(run);
    }
    if let Some(run) = (start..end).map(|s| run_from(s, false)).find(fits) {
        let (i, j) = run
            .iter()
            .enumerate()
            .find_map(|(m, &i)| {
                run[..m]
                    .iter()
                    .find(|&&j| repeats(slots, i, j))
                    .map(|&j| (i, j))
            })
            .expect("a run that fits only without the repeat rule holds a repeat");
        return Err(format!(
            "every run of {need} in the {label}'s first stretch ({stretch}) repeats a shot \
             (slot {} repeats slot {})",
            i + 1,
            j + 1
        ));
    }
    let (lo, hi) = (start..end)
        .map(secs)
        .fold((f64::MAX, 0.0f64), |(lo, hi), s| (lo.min(s), hi.max(s)));
    Err(format!(
        "the {label}'s first stretch ({stretch}) has no {need} of {}-{} s each within {} s in \
         all (its slots run {lo:.1}-{hi:.1} s)",
        lim.slot_secs.start(),
        lim.slot_secs.end(),
        lim.total_secs.end()
    ))
}

/// `a`, `a <word> b`, `a, b <word> c`.
fn list<S: AsRef<str>>(items: &[S], word: &str) -> String {
    match items {
        [] => String::new(),
        [one] => one.as_ref().to_string(),
        [rest @ .., last] => {
            let rest: Vec<&str> = rest.iter().map(AsRef::as_ref).collect();
            format!("{} {word} {}", rest.join(", "), last.as_ref())
        }
    }
}

/// Put one punch-in on each run of section `k`'s consecutive slots: over
/// the run's longest prefix within the effect's limits, when at least one
/// of its slots gets a hit. Hits are [`punch_in::range_hits`] over `beats`,
/// the reel's grid on the reel's timeline, as the render and
/// [`eidetic_render::effects::check_beats`] count them; a slot without a hit
/// plays as filmed. Joints are left as planned.
pub fn place_punch_in(
    slots: &[Slot],
    section_of: &[usize],
    beats: Option<&[f64]>,
    k: usize,
    p: &PunchInParams,
) -> (Vec<EffectUse>, String) {
    let kind = EffectKind::PunchIn;
    let lim = kind.limits();
    let not = |why: String| (Vec::new(), format!("{kind} not placed: {why}"));
    let Some(beats) = beats else {
        return not(punch_in::NO_GRID.into());
    };
    let n = slots.len().min(section_of.len());
    let mut runs: Vec<Vec<usize>> = Vec::new();
    for i in slots_of(section_of, n, k) {
        match runs.last_mut() {
            Some(run) if run.last().is_some_and(|&j| j + 1 == i) => run.push(i),
            _ => runs.push(vec![i]),
        }
    }
    if runs.is_empty() {
        return not("no slot of the reel is in this section".into());
    }
    let spans = reel::effect_spans(slots);
    let mut uses = Vec::new();
    let mut parts = Vec::new();
    let mut reasons = Vec::new();
    for run in runs {
        // The longest prefix within the limits: every slot is shorter than
        // the effect's total, so the total alone bounds each slot too.
        let mut total = 0.0;
        let mut take = 0;
        for &i in &run {
            if take == *lim.slots.end() || total + slots[i].duration > lim.total_secs.end() + 1e-6 {
                break;
            }
            total += slots[i].duration;
            take += 1;
        }
        if take < run.len() {
            reasons.push(format!(
                "slots {} not covered: one {kind} covers at most {} slots and {} s",
                slot_range(run[take], run[run.len() - 1]),
                lim.slots.end(),
                lim.total_secs.end()
            ));
        }
        let Some((&first, &last)) = run[..take].first().zip(run[..take].last()) else {
            continue;
        };
        let got = match punch_in::range_hits(beats, &spans, first + 1, last + 1, p.every) {
            Ok(got) => got,
            Err(why) => {
                reasons.push(why);
                continue;
            }
        };
        uses.push(EffectUse {
            effect: Effect::PunchIn(p.clone()),
            first: first + 1,
            last: last + 1,
            seed: 0,
        });
        let plural = if got == 1 { "" } else { "s" };
        parts.push(format!(
            "{} ({total:.1} s, {got} hit{plural})",
            slot_range(first, last)
        ));
    }
    if uses.is_empty() {
        return not(reasons.join("; "));
    }
    let mut note = format!("{kind} placed on slots {}", list(&parts, "and"));
    if !reasons.is_empty() {
        note = format!("{note}; {}", reasons.join("; "));
    }
    (uses, note)
}

/// Put section `k`'s text effect `ask` on the first of its slots, in
/// order, that passes `check` (the frames the render checks; see
/// [`check_candidate`]). A text-behind-subject may land on any of the
/// section's slots; a freeze-title ends the reel, so its one candidate is
/// the reel's last slot, when that is in this section. When the text shows
/// `{place}`, a slot is a candidate only if `places[i]` names its place;
/// slots whose filled text the effect refuses, whose length is out of the
/// effect's limits, that are not cover-framed under `fit`, or (a
/// freeze-title) too short for its hold after the joint into them are
/// skipped without a check. At most [`MAX_CUTOUT_TRIES`] slots are checked,
/// and a [`Refusal::Unavailable`] stops at once.
pub fn place_text(
    slots: &[Slot],
    section_of: &[usize],
    k: usize,
    fit: reel::Fit,
    places: &[Option<String>],
    ask: &TextAsk,
    mut check: impl FnMut(usize, Cutout<'_>) -> std::result::Result<(), Refusal>,
) -> (Option<EffectUse>, String) {
    let kind = ask.kind;
    let not = |why: String| (None, format!("{kind} not placed: {why}"));
    let mut candidates: Vec<usize> = slots_of(section_of, slots.len(), k).collect();
    if candidates.is_empty() {
        return not("no slot of the reel is in this section".into());
    }
    if kind == EffectKind::FreezeTitle {
        let last = slots.len() - 1;
        if !candidates.contains(&last) {
            return not(format!(
                "a freeze-title ends the reel, and the last slot (slot {}) is not in this \
                 section",
                last + 1
            ));
        }
        candidates = vec![last];
    }
    let spans = reel::effect_spans(slots);
    let mut placeless = 0;
    let mut reasons: Vec<String> = Vec::new();
    let mut tries = 0;
    let mut capped = false;
    for i in candidates {
        let n = i + 1;
        let place = places
            .get(i)
            .and_then(|p| p.as_deref())
            .map(str::trim)
            .filter(|p| !p.is_empty());
        if ask.needs_place() && place.is_none() {
            placeless += 1;
            continue;
        }
        let shot = match place {
            Some(p) => format!("slot {n} ({p})"),
            None => format!("slot {n}"),
        };
        let effect = match ask.text_for(place) {
            Ok(e) => e,
            Err(why) => {
                reasons.push(format!("{shot} not tried: {why}"));
                continue;
            }
        };
        if let Some(why) = unfit(kind, slots, i, fit) {
            reasons.push(format!("{shot} not tried: {why}"));
            continue;
        }
        let (cutout, text) = match &effect {
            Effect::TextBehindSubject(p) => (Cutout::Text(p), p.text.clone()),
            Effect::FreezeTitle(p) => {
                if let Err(why) = p.check_slot(n, &spans) {
                    reasons.push(format!("{shot} not tried: {why}"));
                    continue;
                }
                (Cutout::Freeze(p), p.text.clone())
            }
            other => unreachable!("a text ask fills a text effect, not {}", other.kind()),
        };
        if tries == MAX_CUTOUT_TRIES {
            capped = true;
            break;
        }
        tries += 1;
        match check(i, cutout) {
            Ok(()) => {
                return (
                    Some(EffectUse {
                        effect,
                        first: n,
                        last: n,
                        seed: 0,
                    }),
                    format!("{kind} {text:?} placed on {shot}"),
                );
            }
            Err(Refusal::Shot(why)) => reasons.push(format!("{shot}: {why}")),
            Err(Refusal::Unavailable(why)) => return not(why),
        }
    }
    if reasons.is_empty() {
        let none = if kind == EffectKind::FreezeTitle {
            "the reel's last shot has no place name (assets.place)"
        } else {
            "no shot in this section has a place name (assets.place)"
        };
        return not(none.into());
    }
    if placeless > 0 {
        reasons.push(format!(
            "{placeless} slot(s) without a place name (assets.place) skipped"
        ));
    }
    if capped {
        reasons.push(capped_note());
    }
    not(reasons.join("; "))
}

fn capped_note() -> String {
    format!("stopped after {MAX_CUTOUT_TRIES} checked shots, the most a plan checks")
}

/// Put section `k`'s subject-pop `p` on the first of its slots, in order,
/// that passes `check` (every visible frame, as the render checks; see
/// [`check_pop_candidate`]). Slots whose length is out of the effect's
/// limits or that are not cover-framed under `fit` are skipped without a
/// check. At most [`MAX_CUTOUT_TRIES`] slots are checked, and a
/// [`Refusal::Unavailable`] stops at once.
pub fn place_subject_pop(
    slots: &[Slot],
    section_of: &[usize],
    k: usize,
    fit: reel::Fit,
    p: &SubjectPopParams,
    mut check: impl FnMut(usize) -> std::result::Result<(), Refusal>,
) -> (Option<EffectUse>, String) {
    let name = pop_name(p);
    let not = |why: String| (None, format!("{name} not placed: {why}"));
    let mut any = false;
    let mut reasons: Vec<String> = Vec::new();
    let mut tries = 0;
    for i in slots_of(section_of, slots.len(), k) {
        any = true;
        let n = i + 1;
        if let Some(why) = unfit(EffectKind::SubjectPop, slots, i, fit) {
            reasons.push(format!("slot {n} not tried: {why}"));
            continue;
        }
        if tries == MAX_CUTOUT_TRIES {
            reasons.push(capped_note());
            break;
        }
        tries += 1;
        match check(i) {
            Ok(()) => {
                return (
                    Some(EffectUse {
                        effect: Effect::SubjectPop(p.clone()),
                        first: n,
                        last: n,
                        seed: 0,
                    }),
                    format!("{name} placed on slot {n}"),
                );
            }
            Err(Refusal::Shot(why)) => reasons.push(format!("slot {n}: {why}")),
            Err(Refusal::Unavailable(why)) => return not(why),
        }
    }
    if !any {
        return not("no slot of the reel is in this section".into());
    }
    not(reasons.join("; "))
}

/// Why the effects engine could not draw `slots`' joints as planned: the
/// first joint that outlasts the slot it enters, or None. A placed effect
/// sends the reel to that engine, so a cut list it refuses gets none.
pub fn undrawable_joint(slots: &[Slot]) -> Option<String> {
    (1..slots.len()).find_map(|i| {
        let (t, d) = (slots[i].transition_in.secs(), slots[i].duration);
        eidetic_render::compose::check_joint(i + 1, t, d)
            .is_err()
            .then(|| {
                format!(
                    "the {t:.2} s joint into slot {} outlasts its {d:.2} s, which the effects \
                     engine cannot draw",
                    i + 1
                )
            })
    })
}

/// Place every effect `sections` ask for over a planned cut list, in three
/// phases: shape-splits first (they turn the joints inside them into cuts),
/// then punch-ins (their hits come from `beats`, the reel's grid on the
/// reel's timeline), then text-behind-subjects and subject-pops (whose
/// `check`, every visible frame as the render checks, sees the final
/// joints). A section's alternatives are tried in its own order, each no
/// earlier than its own phase and only once every earlier one has failed;
/// the first that places wins and the rest are not tried. A shape-split tried late still leaves every check sound: it
/// changes only the joints inside its own section's run, and a check of a
/// slot reads only that slot and the joint out of it. With `off` (why
/// effects cannot be placed at all) or a joint the effects engine cannot
/// draw, nothing is placed and nothing is touched. Returns the uses in slot
/// order and one note per section that asks for effects: what was placed,
/// after why each earlier alternative was not.
#[allow(clippy::too_many_arguments)]
pub fn place_effects(
    slots: &mut [Slot],
    section_of: &[usize],
    sections: &[Planned],
    places: &[Option<String>],
    fit: reel::Fit,
    off: Option<&str>,
    beats: Option<&[f64]>,
    mut check: impl FnMut(&[Slot], usize, Cutout<'_>) -> std::result::Result<(), Refusal>,
) -> (Vec<EffectUse>, Vec<String>) {
    let asks: Vec<(usize, &[EffectAsk])> = sections
        .iter()
        .enumerate()
        .filter(|(_, s)| !s.effects.is_empty())
        .map(|(k, s)| (k, s.effects.as_slice()))
        .collect();
    let label = |k: usize| sections[k].role.name();
    let off = off.map(str::to_string).or_else(|| {
        if asks.is_empty() {
            None
        } else {
            undrawable_joint(slots)
        }
    });
    if let Some(why) = off {
        let notes = asks
            .iter()
            .map(|(k, alts)| {
                let names: Vec<String> = alts.iter().map(EffectAsk::name).collect();
                format!("{}: {} not placed: {why}", label(*k), list(&names, "or"))
            })
            .collect();
        return (Vec::new(), notes);
    }
    let mut placed: Vec<EffectUse> = Vec::new();
    // Per ask, in section order: the next alternative to try, whether one
    // placed, and each tried one's note.
    let mut next = vec![0; asks.len()];
    let mut done = vec![false; asks.len()];
    let mut parts: Vec<Vec<String>> = vec![Vec::new(); asks.len()];
    for phase in 0..=2 {
        for (m, &(k, alts)) in asks.iter().enumerate() {
            while !done[m] && next[m] < alts.len() && alts[next[m]].phase() <= phase {
                let (uses, note) = match &alts[next[m]] {
                    EffectAsk::ShapeSplit(p) => {
                        let (u, note) = place_shape_split(slots, section_of, k, label(k), p);
                        (u.into_iter().collect(), note)
                    }
                    EffectAsk::PunchIn(p) => place_punch_in(slots, section_of, beats, k, p),
                    EffectAsk::Text(t) => {
                        let slots = &*slots;
                        let (u, note) = place_text(slots, section_of, k, fit, places, t, |i, c| {
                            check(slots, i, c)
                        });
                        (u.into_iter().collect(), note)
                    }
                    EffectAsk::SubjectPop(p) => {
                        let slots = &*slots;
                        let (u, note) = place_subject_pop(slots, section_of, k, fit, p, |i| {
                            check(slots, i, Cutout::Pop)
                        });
                        (u.into_iter().collect::<Vec<_>>(), note)
                    }
                };
                next[m] += 1;
                done[m] = !uses.is_empty();
                placed.extend(uses);
                parts[m].push(note);
            }
        }
    }
    let notes = asks
        .iter()
        .zip(parts)
        .map(|(&(k, _), parts)| format!("{}: {}", label(k), parts.join("; ")))
        .collect();
    placed.sort_by_key(|u: &EffectUse| u.first);
    (placed, notes)
}

/// The JSON Schema of the format, as checked into docs/recipes/.
#[cfg(test)]
pub fn schema() -> serde_json::Value {
    serde_json::to_value(schemars::schema_for!(Recipe)).expect("a schema serializes")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn minimal() -> serde_json::Value {
        json!({
            "recipe": 1,
            "name": "Trip",
            "params": {"place": {"description": "where", "default": "the hills"}},
            "sections": [
                {"role": "opening", "queries": ["wide view of {place}"]},
                {"role": "drop", "queries": ["people jumping"], "kind": "video"},
                {"role": "closing", "queries": ["friends smiling"], "faces": "prefer"}
            ]
        })
    }

    fn errors(v: serde_json::Value) -> Vec<String> {
        parse(&serde_json::to_vec(&v).unwrap()).unwrap_err()
    }

    #[test]
    fn a_valid_recipe_round_trips_unchanged() {
        let v = minimal();
        let r = parse(&serde_json::to_vec(&v).unwrap()).unwrap();
        assert_eq!(serde_json::to_value(&r).unwrap(), v);
    }

    #[test]
    fn versions_unknown_fields_and_logic_are_refused() {
        let mut v = minimal();
        v["recipe"] = json!(3);
        assert!(errors(v)[0].contains("version 3 is not supported"));
        let mut v = minimal();
        v.as_object_mut().unwrap().remove("recipe");
        assert!(errors(v)[0].contains("missing"));
        let mut v = minimal();
        v["sections"][0]["script"] = json!("if motion > 0.3 then …");
        assert!(
            errors(v)[0].contains("unknown field `script`"),
            "unknown fields"
        );
        let mut v = minimal();
        v["sections"][1]["kind"] = json!("gif");
        assert!(errors(v)[0].contains("unknown variant `gif`"));
    }

    #[test]
    fn every_problem_is_named_by_its_path() {
        let v = json!({
            "recipe": 1,
            "name": " ",
            "params": {"place": {"description": "where"}, "Bad Name": {"description": "x"}},
            "transition": "wipe",
            "sections": [
                {"role": "drop", "queries": ["{mood} jumps"], "kind": "photo", "motion": "prefer"},
                {"role": "drop", "queries": []},
                {"role": "calm", "queries": ["a } brace"], "transition": "spin"}
            ]
        });
        let e = errors(v).join("\n");
        for want in [
            "name: empty",
            "params.Bad Name: a parameter name",
            "transition: ",
            "sections[0].queries[0]: uses {mood}, which is not declared",
            "sections[0].motion: prefers motion but takes photos only",
            "sections[1].role: a second Drop section",
            "sections[1].queries: one to 6 queries",
            "sections[2].queries[0]: a } without its {",
            "sections[2].transition: ",
            "params.place: declared but no template uses it",
        ] {
            assert!(e.contains(want), "missing {want:?} in:\n{e}");
        }
    }

    #[test]
    fn oversize_input_is_refused_before_parsing() {
        let big = vec![b' '; MAX_BYTES as usize + 1];
        assert!(parse(&big).unwrap_err()[0].contains("at most"));
    }

    #[test]
    fn plan_fills_parameters_and_role_defaults() {
        let r = parse(&serde_json::to_vec(&minimal()).unwrap()).unwrap();
        let p = plan(&r, &BTreeMap::new()).unwrap();
        assert_eq!(p[0].queries, vec!["wide view of the hills"]);
        assert_eq!(p[1].motion, Lean::Prefer, "drops prefer motion by default");
        assert_eq!(p[2].motion, Lean::Any);
        let given = BTreeMap::from([("place".to_string(), "Rishikesh".to_string())]);
        assert_eq!(
            plan(&r, &given).unwrap()[0].queries,
            vec!["wide view of Rishikesh"]
        );
        let bad = BTreeMap::from([("mood".to_string(), "x".to_string())]);
        assert!(
            plan(&r, &bad)
                .unwrap_err()
                .to_string()
                .contains("no parameter \"mood\"")
        );

        let mut v = minimal();
        v["params"]["place"]
            .as_object_mut()
            .unwrap()
            .remove("default");
        let r = parse(&serde_json::to_vec(&v).unwrap()).unwrap();
        let e = plan(&r, &BTreeMap::new()).unwrap_err().to_string();
        assert!(e.contains("--param place="), "{e}");
    }

    #[test]
    fn literal_braces_survive_and_placeholders_fill() {
        let values = BTreeMap::from([("a".to_string(), "X".to_string())]);
        assert_eq!(fill("{{a}} {a}", &values), "{a} X");
        assert_eq!(placeholders("{{a}} {a}").unwrap(), vec!["a"]);
        assert!(placeholders("{a").is_err());
        assert!(placeholders("{}").is_err());
    }

    #[test]
    fn spans_map_to_roles_with_fallbacks() {
        let r = parse(&serde_json::to_vec(&minimal()).unwrap()).unwrap();
        let p = plan(&r, &BTreeMap::new()).unwrap();
        // 10 spans of 3 s over 30 s; spans 4..6 are hot.
        let starts: Vec<f64> = (0..10).map(|i| i as f64 * 3.0).collect();
        let hot: Vec<bool> = (0..10).map(|i| (4..7).contains(&i)).collect();
        let roles: Vec<Role> = assign(&p, &starts, &hot, 30.0)
            .into_iter()
            .map(|k| p[k].role)
            .collect();
        use Role::*;
        // No calm section: calm spans fall back to the first section listed.
        assert_eq!(
            roles,
            vec![
                Opening, Opening, Opening, Opening, Drop, Drop, Drop, Opening, Closing, Closing
            ]
        );
        // A single span is the opening, not the closing.
        assert_eq!(assign(&p, &[0.0], &[false], 3.0), vec![0]);
    }

    fn repo_root() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
    }

    /// The checked-in schema is generated from these types; regenerate it
    /// with EIDETIC_WRITE_RECIPE_SCHEMA=1 cargo test -p eidetic-cli schema.
    #[test]
    fn the_documented_schema_matches_the_types() {
        let path = repo_root().join("docs/recipes/schema.json");
        let want = serde_json::to_string_pretty(&schema()).unwrap() + "\n";
        if std::env::var_os("EIDETIC_WRITE_RECIPE_SCHEMA").is_some() {
            std::fs::write(&path, &want).unwrap();
        }
        let have = std::fs::read_to_string(&path).unwrap_or_default();
        assert!(
            have == want,
            "{} is stale; regenerate it with EIDETIC_WRITE_RECIPE_SCHEMA=1 cargo test -p eidetic-cli schema",
            path.display()
        );
    }

    /// Every shipped recipe validates and plans with its defaults, names no
    /// file, and gives every role a section or a fallback.
    #[test]
    fn the_starter_recipes_are_valid() {
        let mut n = 0;
        for entry in std::fs::read_dir(repo_root().join("recipes")).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            n += 1;
            let bytes = std::fs::read(&path).unwrap();
            let r = parse(&bytes).unwrap_or_else(|e| panic!("{}: {e:?}", path.display()));
            assert!(!r.description.is_empty(), "{}: describe it", path.display());
            let portrait = path.file_name().is_some_and(|f| f == "postcard.json");
            assert_eq!(
                r.orientation,
                portrait.then_some(Orientation::Portrait),
                "{}: only the postcard says its orientation",
                path.display()
            );
            let planned = plan(&r, &BTreeMap::new()).unwrap();
            for q in planned.iter().flat_map(|s| &s.queries) {
                assert!(
                    !q.contains('/') && !q.contains(".mp4") && !q.contains(".jpg"),
                    "{}: a query names a file: {q}",
                    path.display()
                );
            }
        }
        assert!(n >= 8, "the starter pack has {n} recipes");
    }

    /// An optional field of any version: format 1 and 2 recipes take it.
    #[test]
    fn orientation_parses_names_the_field_and_needs_no_new_version() {
        for base in [minimal(), with_effects()] {
            for (name, want) in [
                ("portrait", Orientation::Portrait),
                ("landscape", Orientation::Landscape),
            ] {
                let mut v = base.clone();
                v["orientation"] = json!(name);
                let r = parse(&serde_json::to_vec(&v).unwrap())
                    .unwrap_or_else(|e| panic!("version {}: {e:?}", v["recipe"]));
                assert_eq!(r.orientation, Some(want));
                assert_eq!(serde_json::to_value(&r).unwrap(), v);
            }
        }
        for bad in [json!("square"), json!(3)] {
            let mut v = minimal();
            v["orientation"] = bad.clone();
            let e = errors(v).join("\n");
            assert!(e.contains("orientation: "), "{bad}: {e}");
        }
        let mut v = minimal();
        v["orientation"] = json!("square");
        let e = errors(v).join("\n");
        assert!(e.contains("`portrait`") && e.contains("`landscape`"), "{e}");
    }

    #[test]
    fn frame_size_follows_the_caller_then_the_recipe_then_the_default() {
        let recipe = |o: Option<&str>| {
            let mut v = minimal();
            v["name"] = json!("Postcard");
            if let Some(o) = o {
                v["orientation"] = json!(o);
            }
            parse(&serde_json::to_vec(&v).unwrap()).unwrap()
        };
        let (portrait, landscape, none) = (
            recipe(Some("portrait")),
            recipe(Some("landscape")),
            recipe(None),
        );
        let auto = |(w, h): (u32, u32)| reel::Fit::parse("auto", h > w).unwrap();

        let (size, note) = frame_size(Some(&portrait), None);
        assert_eq!((size, note), ((1080, 1920), None));
        assert!(
            matches!(auto(size), reel::Fit::Auto),
            "auto follows faces as --portrait does"
        );

        let (size, note) = frame_size(Some(&portrait), Some((1920, 1080)));
        assert_eq!(size, (1920, 1080));
        let note = note.expect("the caller's size overrode the recipe's orientation");
        for want in ["orientation:", "\"Postcard\"", "portrait", "1920x1080"] {
            assert!(note.contains(want), "{want:?} in {note}");
        }
        for given in [(1080, 1920), (1080, 1350)] {
            assert_eq!(frame_size(Some(&portrait), Some(given)), (given, None));
        }

        assert_eq!(frame_size(Some(&landscape), None), ((1920, 1080), None));
        assert_eq!(
            frame_size(Some(&landscape), Some((1280, 720))),
            ((1280, 720), None)
        );
        let (size, note) = frame_size(Some(&landscape), Some((1080, 1080)));
        assert_eq!(size, (1080, 1080));
        assert!(note.is_some_and(|n| n.contains("landscape")));

        for r in [Some(&none), None] {
            let (size, note) = frame_size(r, None);
            assert_eq!((size, note), ((1920, 1080), None));
            assert!(matches!(auto(size), reel::Fit::Pad));
            for given in [(1080, 1920), (1280, 720)] {
                assert_eq!(frame_size(r, Some(given)), (given, None));
            }
        }
    }

    #[test]
    fn the_schema_describes_orientation() {
        let s = schema();
        let field = &s["properties"]["orientation"];
        assert!(field.to_string().contains("#/$defs/Orientation"), "{field}");
        let def = s["$defs"]["Orientation"].to_string();
        assert!(
            def.contains("\"portrait\"") && def.contains("\"landscape\""),
            "{def}"
        );
    }

    #[test]
    fn params_from_the_command_line() {
        let p = parse_params(&["place=Rishikesh, Uttarakhand".into()]).unwrap();
        assert_eq!(p["place"], "Rishikesh, Uttarakhand");
        assert!(parse_params(&["place".into()]).is_err());
        assert!(parse_params(&["a=1".into(), "a=2".into()]).is_err());
    }

    // ---- Effects in recipes ----

    fn with_effects() -> serde_json::Value {
        json!({
            "recipe": 2,
            "name": "Postcard",
            "params": {"region": {"description": "the region", "default": "Uttarakhand"}},
            "sections": [
                {"role": "opening", "queries": ["a person under open sky"],
                 "effect": {"use": "text-behind-subject", "text": "{place}", "kicker": "{region} trip"}},
                {"role": "drop", "queries": ["people jumping"], "kind": "video",
                 "effect": {"use": "shape-split", "stroke_colour": "#ffd166"}},
                {"role": "closing", "queries": ["friends smiling"],
                 "effect": {"use": "punch-in"}}
            ]
        })
    }

    #[test]
    fn a_version_2_recipe_with_effects_parses_round_trips_and_plans() {
        let v = with_effects();
        let r = parse(&serde_json::to_vec(&v).unwrap()).unwrap();
        assert_eq!(serde_json::to_value(&r).unwrap(), v);
        let p = plan(&r, &BTreeMap::new()).unwrap();
        let [EffectAsk::Text(t)] = p[0].effects.as_slice() else {
            panic!(
                "the opening asks for a text-behind-subject: {:?}",
                p[0].effects
            )
        };
        assert!(t.needs_place());
        match p[1].effects.as_slice() {
            [EffectAsk::ShapeSplit(s)] => assert_eq!(s.stroke_colour, "#ffd166"),
            other => panic!("the drop asks for a shape-split: {other:?}"),
        }
        // A bare punch-in takes the effect's defaults.
        match p[2].effects.as_slice() {
            [EffectAsk::PunchIn(p)] => assert_eq!(
                (p.style, p.scale, p.every),
                (eidetic_render::effects::Style::Pulse, 1.12, 2)
            ),
            other => panic!("the closing asks for a punch-in: {other:?}"),
        }
        let closing = &serde_json::to_value(&r).unwrap()["sections"][2]["effect"];
        assert_eq!(closing, &json!({"use": "punch-in"}), "stored as written");

        // A version 2 recipe without an effect is read as well.
        let mut v = minimal();
        v["recipe"] = json!(2);
        assert!(parse(&serde_json::to_vec(&v).unwrap()).is_ok());
    }

    #[test]
    fn effects_are_refused_naming_the_section_and_field() {
        let refused = |edit: &dyn Fn(&mut serde_json::Value), want: &str| {
            let mut v = with_effects();
            edit(&mut v);
            let e = errors(v).join("\n");
            assert!(e.contains(want), "missing {want:?} in:\n{e}");
        };
        refused(
            &|v| v["recipe"] = json!(1),
            "sections[0].effect: effects need \"recipe\": 2 (this recipe says 1)",
        );
        refused(
            &|v| v["sections"][1]["effect"]["use"] = json!("sparkle"),
            "sections[1].effect.use: unknown effect \"sparkle\"; a recipe places shape-split, \
             text-behind-subject, punch-in, subject-pop or freeze-title",
        );
        // A subject-pop's params are checked as add_effect checks them.
        let pop = |field: &'static str, value: Value| {
            move |v: &mut Value| {
                v["sections"][2]["effect"] = json!({"use": "subject-pop"});
                v["sections"][2]["effect"][field] = value.clone();
            }
        };
        refused(
            &pop("background", json!("sepia")),
            "sections[2].effect: subject-pop: params: background: unknown variant `sepia`",
        );
        refused(
            &pop("amount", json!(1.5)),
            "sections[2].effect: subject-pop: amount 1.5 is outside 0 to 1",
        );
        refused(
            &pop("radius", json!(4)),
            "sections[2].effect: subject-pop: params: unknown field `radius`",
        );
        // In an array, the alternative is named by its index.
        refused(
            &|v| {
                v["sections"][2]["effect"] =
                    json!([{"use": "punch-in"}, {"use": "subject-pop", "radius": 4}]);
            },
            "sections[2].effect[1]: subject-pop: params: unknown field `radius`",
        );
        refused(
            &|v| v["sections"][2]["effect"] = json!([{"use": "punch-in"}, {"use": "sparkle"}]),
            "sections[2].effect[1].use: unknown effect \"sparkle\"",
        );
        // A punch-in's params are checked as add_effect checks them.
        refused(
            &|v| v["sections"][2]["effect"]["scale"] = json!(1.5),
            "sections[2].effect: punch-in: scale 1.5 is outside 1.04 to 1.30",
        );
        refused(
            &|v| v["sections"][2]["effect"]["style"] = json!("bounce"),
            "sections[2].effect: punch-in: params: style: unknown variant `bounce`",
        );
        refused(
            &|v| v["sections"][2]["effect"]["every"] = json!(3),
            "sections[2].effect: punch-in: every 3 is not 1, 2 or 4",
        );
        refused(
            &|v| v["sections"][2]["effect"]["zoom"] = json!(1.2),
            "sections[2].effect: punch-in: params: unknown field `zoom`",
        );
        refused(
            &|v| v["sections"][1]["effect"]["use"] = json!("title"),
            "sections[1].effect.use: unknown effect \"title\"",
        );
        refused(
            &|v| v["sections"][1]["effect"]["shapes"] = json!(["wedge", "star"]),
            "sections[1].effect: shape-split: params: shapes: unknown variant `star`",
        );
        refused(
            &|v| v["sections"][1]["effect"]["stroke_colour"] = json!("white"),
            "sections[1].effect: shape-split: stroke_colour \"white\" is not a #rrggbb colour",
        );
        refused(
            &|v| v["sections"][0]["effect"]["size"] = json!(3),
            "sections[0].effect: text-behind-subject: params: unknown field `size`",
        );
        refused(
            &|v| v["sections"][0]["effect"]["text"] = json!("{mood}"),
            "sections[0].effect.text: uses {mood}, which is not declared under params",
        );
        refused(
            &|v| v["sections"][0]["effect"]["kicker"] = json!("{region"),
            "sections[0].effect.kicker: an unclosed or empty {placeholder}",
        );
        refused(
            &|v| v["sections"][0]["effect"]["text"] = json!("a far too long literal title"),
            "sections[0].effect: text-behind-subject: text is",
        );
        refused(
            &|v| {
                v["sections"][0]["effect"]
                    .as_object_mut()
                    .unwrap()
                    .remove("text");
            },
            "sections[0].effect: text-behind-subject: params: missing field `text`",
        );
        refused(
            &|v| {
                v["params"]["place"] = json!({"description": "where", "default": "Goa"});
                v["sections"][0]["queries"] = json!(["{place} from above"]);
            },
            "params.place: \"place\" is reserved in a recipe with effects",
        );
        // The kicker is the only template using {region}; dropping it leaves
        // the param unused.
        refused(
            &|v| {
                v["sections"][0]["effect"]
                    .as_object_mut()
                    .unwrap()
                    .remove("kicker");
            },
            "params.region: declared but no template uses it",
        );
    }

    #[test]
    fn text_templates_fill_from_the_shot_and_the_params() {
        let r = parse(&serde_json::to_vec(&with_effects()).unwrap()).unwrap();
        let given = BTreeMap::from([("region".to_string(), "Ladakh".to_string())]);
        let Some(EffectAsk::Text(t)) = plan(&r, &given).unwrap().remove(0).effects.pop() else {
            panic!("the opening asks for a text-behind-subject")
        };
        let p = behind(t.text_for(Some("Leh")).unwrap());
        assert_eq!(p.text, "Leh");
        assert_eq!(p.kicker.as_deref(), Some("Ladakh trip"));
        assert!(t.text_for(None).unwrap_err().contains("no place name"));
        let long = t.text_for(Some("Thiruvananthapuram")).unwrap_err();
        assert!(long.contains("at most 16"), "{long}");
    }

    /// `with_effects` with section 0's effect replaced (its query keeps the
    /// `region` param in use).
    fn opening_effect(effect: Value) -> Value {
        let mut v = with_effects();
        v["sections"][0]["queries"] = json!(["a person in {region}"]);
        v["sections"][0]["effect"] = effect;
        v
    }

    fn opening_asks(effect: Value) -> Vec<EffectAsk> {
        let r = parse(&serde_json::to_vec(&opening_effect(effect)).unwrap())
            .unwrap_or_else(|e| panic!("{e:?}"));
        plan(&r, &BTreeMap::new()).unwrap().remove(0).effects
    }

    fn pop_params(v: Value) -> SubjectPopParams {
        match Effect::new(EffectKind::SubjectPop, v).unwrap() {
            Effect::SubjectPop(p) => p,
            _ => unreachable!(),
        }
    }

    #[test]
    fn a_bare_subject_pop_takes_the_effects_defaults() {
        let asks = opening_asks(json!({"use": "subject-pop"}));
        let [EffectAsk::SubjectPop(p)] = asks.as_slice() else {
            panic!("{asks:?}")
        };
        assert_eq!(
            (p.background, p.amount),
            (eidetic_render::effects::Background::Blur, 0.6)
        );
        assert_eq!(asks[0].name(), "subject-pop (blur)");
        let asks = opening_asks(json!({"use": "subject-pop", "background": "dim", "amount": 0.8}));
        assert_eq!(asks[0].name(), "subject-pop (dim, amount 0.80)");
    }

    #[test]
    fn alternatives_parse_round_trip_and_keep_their_order() {
        let text =
            json!({"use": "text-behind-subject", "text": "{place}", "kicker": "{region} trip"});
        let blur = json!({"use": "subject-pop", "background": "blur"});
        let dim = json!({"use": "subject-pop", "background": "dim"});
        for alts in [
            json!([text.clone()]),
            json!([text.clone(), blur.clone()]),
            json!([text.clone(), blur.clone(), dim.clone()]),
        ] {
            let v = opening_effect(alts.clone());
            let r = parse(&serde_json::to_vec(&v).unwrap()).unwrap_or_else(|e| panic!("{e:?}"));
            assert_eq!(serde_json::to_value(&r).unwrap(), v, "stored as written");
            let names: Vec<String> = opening_asks(alts.clone())
                .iter()
                .map(EffectAsk::name)
                .collect();
            let want = [
                "text-behind-subject",
                "subject-pop (blur)",
                "subject-pop (dim)",
            ];
            assert_eq!(names, want[..alts.as_array().unwrap().len()]);
        }
        // A single object stays an object.
        let v = opening_effect(text.clone());
        let r = parse(&serde_json::to_vec(&v).unwrap()).unwrap();
        assert!(matches!(r.sections[0].effect, Some(SectionEffects::One(_))));
        assert_eq!(serde_json::to_value(&r).unwrap(), v);
    }

    #[test]
    fn alternatives_are_refused_naming_the_field() {
        let refused = |effect: Value, want: &str| {
            let e = errors(opening_effect(effect.clone())).join("\n");
            assert!(e.contains(want), "{effect}: missing {want:?} in:\n{e}");
        };
        let text =
            json!({"use": "text-behind-subject", "text": "{place}", "kicker": "{region} trip"});
        let blur = json!({"use": "subject-pop", "background": "blur"});
        refused(
            json!([]),
            "sections[0].effect: 0 alternatives; a section lists 1 to 3",
        );
        refused(
            json!([text.clone(), blur.clone(), {"use": "subject-pop", "background": "dim"},
                   {"use": "subject-pop", "background": "mono"}]),
            "sections[0].effect: 4 alternatives; a section lists 1 to 3",
        );
        refused(
            json!([text.clone(), blur.clone(), blur.clone()]),
            "sections[0].effect[2]: the same subject-pop as sections[0].effect[1]; alternatives \
             of one effect need different params",
        );
        // Defaults count as written.
        refused(
            json!([{"use": "subject-pop"}, {"use": "subject-pop", "background": "blur", "amount": 0.6}]),
            "sections[0].effect[1]: the same subject-pop as sections[0].effect[0]",
        );
        refused(
            json!([text.clone(), text.clone()]),
            "sections[0].effect[1]: the same text-behind-subject as sections[0].effect[0]",
        );
        refused(
            json!("subject-pop"),
            "effect: an effect object, or an array of 1 to 3 of them",
        );
        refused(
            json!([text.clone(), "subject-pop"]),
            "effect[1]: invalid type: string",
        );
        refused(
            json!([text.clone(), {"background": "dim"}]),
            "effect[1]: missing field `use`",
        );
        // Texts that differ only in their templates are two alternatives.
        let other =
            json!({"use": "text-behind-subject", "text": "{region}", "kicker": "{region} trip"});
        assert!(parse(&serde_json::to_vec(&opening_effect(json!([text, other]))).unwrap()).is_ok());
        let v = opening_effect(
            json!([{"use": "subject-pop"}, {"use": "subject-pop", "background": "dim"}]),
        );
        assert!(parse(&serde_json::to_vec(&v).unwrap()).is_ok());
        // Alternatives are effects, so they need format 2 too: said once.
        let mut v =
            opening_effect(json!([blur.clone(), {"use": "subject-pop", "background": "dim"}]));
        v["recipe"] = json!(1);
        let e = errors(v);
        let once: Vec<_> = e
            .iter()
            .filter(|e| e.starts_with("sections[0].effect"))
            .collect();
        assert_eq!(
            once,
            ["sections[0].effect: effects need \"recipe\": 2 (this recipe says 1)"]
        );
    }

    /// A build that reads one effect object per section refuses the array
    /// form rather than misreading it, which is why it needs no new format
    /// version.
    #[test]
    fn an_older_build_refuses_the_array_form() {
        #[derive(Debug, Deserialize)]
        #[allow(dead_code)]
        struct OldSection {
            effect: Option<SectionEffect>,
        }
        let old = serde_json::from_str::<OldSection>(
            r#"{"effect": [{"use": "text-behind-subject", "text": "{place}"}]}"#,
        )
        .unwrap_err()
        .to_string();
        assert!(
            old.starts_with("invalid type: sequence, expected struct SectionEffect"),
            "{old}"
        );
        assert!(serde_json::from_str::<OldSection>(r#"{"effect": {"use": "punch-in"}}"#).is_ok());
    }

    /// The same recipe without its effects plans the same sections.
    #[test]
    fn the_postcard_plans_as_itself_without_effects() {
        let bytes = std::fs::read(repo_root().join("recipes/postcard.json")).unwrap();
        let with = parse(&bytes).unwrap();
        let mut v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        v["recipe"] = json!(1);
        for s in v["sections"].as_array_mut().unwrap() {
            s.as_object_mut().unwrap().remove("effect");
        }
        let without = parse(&serde_json::to_vec(&v).unwrap()).unwrap();
        let mut a = plan(&with, &BTreeMap::new()).unwrap();
        let b = plan(&without, &BTreeMap::new()).unwrap();
        let names: Vec<Vec<String>> = a
            .iter()
            .map(|s| s.effects.iter().map(EffectAsk::name).collect())
            .collect();
        assert_eq!(
            names,
            [
                vec!["text-behind-subject", "subject-pop (blur)"],
                vec!["punch-in"],
                vec!["shape-split"],
                vec!["punch-in"]
            ]
        );
        // The closing's two-beat slots need a hit on every beat.
        match a[3].effects.as_slice() {
            [EffectAsk::PunchIn(p)] => assert_eq!(p.every, 1),
            other => panic!("the closing asks for a punch-in: {other:?}"),
        }
        for s in &mut a {
            s.effects.clear();
        }
        assert_eq!(a, b);
    }

    /// Every `$ref` in `v` names a key under the root's `$defs`.
    fn refs_resolve(v: &serde_json::Value, defs: &serde_json::Map<String, Value>) {
        match v {
            Value::Object(m) => {
                if let Some(Value::String(r)) = m.get("$ref") {
                    let name = r.strip_prefix("#/$defs/").unwrap_or_else(|| panic!("{r}"));
                    assert!(defs.contains_key(name), "{r} does not resolve");
                }
                m.values().for_each(|v| refs_resolve(v, defs));
            }
            Value::Array(a) => a.iter().for_each(|v| refs_resolve(v, defs)),
            _ => {}
        }
    }

    #[test]
    fn the_schema_describes_section_effects() {
        let s = schema();
        let defs = s["$defs"].as_object().unwrap();
        refs_resolve(&s, defs);
        let effect = &defs["Section"]["properties"]["effect"];
        assert!(
            effect.to_string().contains("\"#/$defs/SectionEffects\""),
            "{effect}"
        );
        // One effect, or an array of 1 to 3 of them.
        let shapes = defs["SectionEffects"]["anyOf"].as_array().unwrap();
        assert_eq!(shapes[0], json!({"$ref": "#/$defs/SectionEffect"}));
        assert_eq!(shapes[1]["type"], "array");
        assert_eq!(shapes[1]["items"], json!({"$ref": "#/$defs/SectionEffect"}));
        assert_eq!(
            (&shapes[1]["minItems"], &shapes[1]["maxItems"]),
            (&json!(1), &json!(3))
        );
        let branches = defs["SectionEffect"]["oneOf"].as_array().unwrap();
        let uses: Vec<&str> = branches
            .iter()
            .map(|b| b["properties"]["use"]["const"].as_str().unwrap())
            .collect();
        assert_eq!(
            uses,
            [
                "shape-split",
                "text-behind-subject",
                "punch-in",
                "subject-pop",
                "freeze-title"
            ]
        );
        let freeze = &branches[4]["properties"];
        for field in ["text", "subtitle", "colour", "accent", "hold"] {
            assert!(freeze.get(field).is_some(), "{field} in {freeze}");
        }
        let pop = &branches[3]["properties"];
        for field in ["background", "amount"] {
            assert!(pop.get(field).is_some(), "{field} in {pop}");
        }
        for b in branches {
            assert_eq!(b["additionalProperties"], json!(false));
            assert_eq!(b["required"][0], json!("use"));
        }
        let punch = &branches[2]["properties"];
        for field in ["style", "scale", "every"] {
            assert!(punch.get(field).is_some(), "{field} in {punch}");
        }
        assert_eq!(punch["every"]["enum"], json!([1, 2, 4]));
        let text = branches[1]["properties"]["text"]["description"]
            .as_str()
            .unwrap();
        assert!(text.contains("{place}"), "{text}");
    }

    // ---- Placement ----

    use crate::reel::{SlotKind, SlotRef};

    /// Photo slots (cover-framed under any frame) of `secs`, each from its
    /// own asset, joined by short crossfades; none repeats another.
    fn slots(secs: &[f64]) -> Vec<Slot> {
        secs.iter()
            .map(|&d| Slot {
                asset: eidetic_core::AssetId::new(),
                source: "/lib/a.jpg".into(),
                kind: SlotKind::Photo,
                start: 0.0,
                duration: d,
                focus_x: None,
                rotate: 0,
                sideways: None,
                score: 0.3,
                pinned: false,
                transition_in: Transition::Crossfade { secs: 0.2 },
                motion: None,
                geometry: None,
                near_duplicates: Some(Vec::new()),
                filename: None,
                origin: None,
                exposure: None,
                screen: None,
            })
            .collect()
    }

    /// Mark slot `i` as repeating slot `j`.
    fn repeat(s: &mut [Slot], i: usize, j: usize) {
        let r = SlotRef {
            asset: s[j].asset,
            start: s[j].start,
        };
        s[i].near_duplicates = Some(vec![r]);
    }

    fn split() -> ShapeSplitParams {
        match Effect::new(EffectKind::ShapeSplit, json!({})).unwrap() {
            Effect::ShapeSplit(p) => p,
            _ => unreachable!(),
        }
    }

    fn joints(s: &[Slot]) -> Vec<bool> {
        s.iter()
            .map(|s| s.transition_in == Transition::Cut)
            .collect()
    }

    #[test]
    fn a_shape_split_lands_on_the_first_run_that_fits_its_section() {
        // Section 1 (the drop) is slots 3-7; slot 3 runs 4 s.
        let section_of = [0, 0, 1, 1, 1, 1, 1, 2, 2];
        let mut s = slots(&[2.0, 2.0, 4.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0]);
        let (u, note) = place_shape_split(&mut s, &section_of, 1, "drop", &split());
        let u = u.unwrap_or_else(|| panic!("{note}"));
        assert_eq!((u.first, u.last), (4, 7), "never into the next section");
        assert_eq!(
            note,
            "shape-split placed on slots 4-7 (4.0 s); 3 joint(s) inside it became cuts"
        );
        // The joint into the run is left as planned; those inside are cuts.
        assert_eq!(
            joints(&s),
            [false, false, false, false, true, true, true, false, false]
        );
    }

    #[test]
    fn a_shape_split_skips_long_slots_and_stays_in_the_first_stretch() {
        let mut s = slots(&[1.0, 1.0, 3.2, 1.0, 1.0, 1.0]);
        let (u, _) = place_shape_split(&mut s, &[0; 6], 0, "drop", &split());
        let u = u.unwrap();
        assert_eq!((u.first, u.last), (4, 6), "the run after the 3.2 s slot");

        // Only the first stretch counts, even when a later one would fit.
        let mut s = slots(&[1.0; 7]);
        let before = joints(&s);
        let (u, note) = place_shape_split(&mut s, &[0, 0, 1, 0, 0, 0, 0], 0, "drop", &split());
        assert!(u.is_none());
        assert_eq!(
            note,
            "shape-split not placed: the drop's first stretch (slots 1-2) has only 2 \
             slot(s); it needs 3 slots in a row"
        );
        assert_eq!(joints(&s), before, "nothing changes when nothing is placed");

        // At most 10 s in all: 1.2 s slots give a run of 8.
        let mut s = slots(&[1.2; 12]);
        let (u, _) = place_shape_split(&mut s, &[0; 12], 0, "drop", &split());
        let u = u.unwrap();
        assert_eq!((u.first, u.last), (1, 8));
    }

    #[test]
    fn a_shape_split_run_never_repeats_a_shot() {
        let mut s = slots(&[1.0; 6]);
        repeat(&mut s, 1, 0);
        let (u, _) = place_shape_split(&mut s, &[0; 6], 0, "drop", &split());
        assert_eq!(u.map(|u| (u.first, u.last)), Some((2, 6)));

        let mut s = slots(&[1.0; 4]);
        repeat(&mut s, 1, 0);
        repeat(&mut s, 3, 2);
        let (u, note) = place_shape_split(&mut s, &[0; 4], 0, "drop", &split());
        assert!(u.is_none());
        assert_eq!(
            note,
            "shape-split not placed: every run of 3 slots in a row in the drop's first \
             stretch (slots 1-4) repeats a shot (slot 2 repeats slot 1)"
        );
    }

    #[test]
    fn a_shape_split_says_why_it_was_not_placed() {
        let mut s = slots(&[4.0, 4.1, 4.0, 4.0]);
        let (u, note) = place_shape_split(&mut s, &[0; 4], 0, "drop", &split());
        assert!(u.is_none());
        assert_eq!(
            note,
            "shape-split not placed: the drop's first stretch (slots 1-4) has no 3 slots \
             in a row of 0.25-3 s each within 10 s in all (its slots run 4.0-4.1 s)"
        );
        // A section_of longer than the slots is tolerated: its extra
        // entries are ignored.
        let mut s = slots(&[1.0; 2]);
        let (u, note) = place_shape_split(&mut s, &[0, 0, 1, 1, 1], 1, "drop", &split());
        assert!(u.is_none());
        assert_eq!(
            note,
            "shape-split not placed: no slot of the reel is in this section"
        );
    }

    #[test]
    fn a_shapes_list_fixes_the_run_length() {
        let p = match Effect::new(EffectKind::ShapeSplit, json!({"shapes": ["wedge", "iris"]})) {
            Ok(Effect::ShapeSplit(p)) => p,
            other => panic!("{other:?}"),
        };
        let mut s = slots(&[1.0; 6]);
        let (u, _) = place_shape_split(&mut s, &[0; 6], 0, "drop", &p);
        let u = u.unwrap();
        assert_eq!((u.first, u.last), (1, 3));
        let mut s = slots(&[1.0; 2]);
        let (_, note) = place_shape_split(&mut s, &[0; 2], 0, "drop", &p);
        assert!(
            note.contains("it needs 3 slots in a row (one more than its 2 shapes)"),
            "{note}"
        );
    }

    /// A filled text-behind-subject's params.
    fn behind(e: Effect) -> TextBehindParams {
        match e {
            Effect::TextBehindSubject(p) => p,
            other => panic!("{other:?}"),
        }
    }

    /// The text-behind-subject params a text check is for.
    fn text_of(c: Cutout<'_>) -> TextBehindParams {
        match c {
            Cutout::Text(p) => p.clone(),
            other => panic!("{other:?}"),
        }
    }

    fn text_ask(effect: serde_json::Value) -> TextAsk {
        let mut v = with_effects();
        v["sections"][0]["effect"] = effect;
        let r = parse(&serde_json::to_vec(&v).unwrap()).unwrap();
        match plan(&r, &BTreeMap::new()).unwrap().remove(0).effects.pop() {
            Some(EffectAsk::Text(t)) => t,
            other => panic!("{other:?}"),
        }
    }

    fn place_ask() -> TextAsk {
        text_ask(
            json!({"use": "text-behind-subject", "text": "{place}", "kicker": "{region} trip"}),
        )
    }

    fn places(names: &[Option<&str>]) -> Vec<Option<String>> {
        names.iter().map(|p| p.map(str::to_string)).collect()
    }

    #[test]
    fn text_behind_lands_on_the_first_placed_shot_that_passes() {
        let s = slots(&[2.0; 5]);
        let at = places(&[None, Some("Rishikesh"), Some("Goa"), None, Some("Leh")]);
        let mut tried = Vec::new();
        let (u, note) = place_text(
            &s,
            &[0; 5],
            0,
            reel::Fit::Auto,
            &at,
            &place_ask(),
            |i, c| {
                tried.push((i, text_of(c).text));
                if i == 1 {
                    Err(Refusal::Shot("the background is busy".into()))
                } else {
                    Ok(())
                }
            },
        );
        assert_eq!(
            tried,
            [(1, "Rishikesh".to_string()), (2, "Goa".to_string())],
            "slot 1 has no place"
        );
        let u = u.unwrap();
        assert_eq!((u.first, u.last), (3, 3));
        match &u.effect {
            Effect::TextBehindSubject(p) => {
                assert_eq!(p.text, "Goa");
                assert_eq!(p.kicker.as_deref(), Some("Uttarakhand trip"));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(note, "text-behind-subject \"Goa\" placed on slot 3 (Goa)");
    }

    /// A band on the 540x960 grid of a 1080x1920 frame (2 px a row): the
    /// head top at grid row `head_top`, a flat background.
    fn band(head_top: u32) -> FrameBand {
        FrameBand {
            head_top: Some(head_top),
            rows: vec![(0.0, 540); 960],
        }
    }

    #[test]
    fn the_planner_refuses_a_shot_failing_between_two_samples() {
        use eidetic_render::effects::text_behind::check_shot;
        let size = (1080, 1920);
        let ask = text_ask(
            json!({"use": "text-behind-subject", "text": "Son Tra", "kicker": "{region} trip"}),
        );
        let p = behind(ask.text_for(None).unwrap());
        assert!(check_shot(&[(0.0, band(400))], &p, size).is_ok());
        // Frame 9 (0.30 s), between the samples 5 and 16, has the head at
        // y 152, above the safe zone's top (y 288).
        let rising = |n: usize| band(if n == 9 { 76 } else { 400 });
        let s = slots(&[1.86]);
        let mut seen = Vec::new();
        let (u, note) = place_text(
            &s,
            &[0],
            0,
            reel::Fit::Cover,
            &places(&[None]),
            &ask,
            |i, c| {
                check_candidate(&s, i, &text_of(c), reel::Frames::Every, size, |picks| {
                    seen = picks.to_vec();
                    Ok(picks.iter().map(|&n| rising(n)).collect())
                })
            },
        );
        assert_eq!(seen, (0..56).collect::<Vec<_>>(), "every visible frame");
        assert!(u.is_none(), "{note}");
        assert!(
            note.contains("slot 1: head too close to the top at 0.30 s"),
            "{note}"
        );
        // The edit's sample misses that frame.
        let sampled = reel::check_text_behind(1.86, reel::Frames::Sample, &p, size, |picks| {
            Ok(picks.iter().map(|&n| rising(n)).collect())
        });
        assert!(sampled.is_ok(), "{sampled:?}");

        // A shot that passes every frame is placed.
        let (u, note) = place_text(
            &s,
            &[0],
            0,
            reel::Fit::Cover,
            &places(&[None]),
            &ask,
            |i, c| {
                check_candidate(&s, i, &text_of(c), reel::Frames::Every, size, |picks| {
                    Ok(picks.iter().map(|_| band(400)).collect())
                })
            },
        );
        let u = u.unwrap_or_else(|| panic!("{note}"));
        assert_eq!((u.first, u.last), (1, 1));
        assert!(note.contains("placed on slot 1"), "{note}");
    }

    #[test]
    fn text_behind_checks_at_most_three_shots_and_lists_every_refusal() {
        let s = slots(&[2.0; 6]);
        let at = places(&[Some("A"), Some("B"), None, Some("C"), Some("D"), Some("E")]);
        let mut calls = 0;
        let (u, note) = place_text(
            &s,
            &[0; 6],
            0,
            reel::Fit::Auto,
            &at,
            &place_ask(),
            |i, _| {
                calls += 1;
                Err(Refusal::Shot(format!("no person in slot {}", i + 1)))
            },
        );
        assert!(u.is_none());
        assert_eq!(calls, MAX_CUTOUT_TRIES);
        assert_eq!(
            note,
            "text-behind-subject not placed: slot 1 (A): no person in slot 1; slot 2 \
             (B): no person in slot 2; slot 4 (C): no person in slot 4; 1 slot(s) without a \
             place name (assets.place) skipped; stopped after 3 checked shots, the most a plan \
             checks"
        );
    }

    #[test]
    fn text_behind_skips_unfit_shots_without_a_check() {
        let mut s = slots(&[2.0, 1.0, 2.0, 2.0, 2.0]);
        s[2].kind = SlotKind::PhotoScenic;
        let at = places(&[
            Some("Thiruvananthapuram"),
            Some("Goa"),
            Some("Leh"),
            Some("Ooty"),
            None,
        ]);
        let mut tried = Vec::new();
        let (u, note) = place_text(
            &s,
            &[0; 5],
            0,
            reel::Fit::Auto,
            &at,
            &place_ask(),
            |i, _| {
                tried.push(i);
                Ok(())
            },
        );
        assert_eq!(tried, [3], "only the slot that fits is checked");
        assert_eq!(u.map(|u| u.first), Some(4));
        assert!(note.ends_with("placed on slot 4 (Ooty)"), "{note}");

        // None fits: each one's reason, and nothing was checked.
        let at = places(&[
            Some("Thiruvananthapuram"),
            Some("Goa"),
            Some("Leh"),
            None,
            None,
        ]);
        let (u, note) = place_text(
            &s,
            &[0; 5],
            0,
            reel::Fit::Auto,
            &at,
            &place_ask(),
            |_, _| panic!("no shot fits, so none is checked"),
        );
        assert!(u.is_none());
        for want in [
            "slot 1 (Thiruvananthapuram) not tried: text-behind-subject: text is 18 characters; at most 16",
            "slot 2 (Goa) not tried: it runs 1.00 s; a text-behind-subject's slot runs 1.5 to 6 s",
            "slot 3 (Leh) not tried: slot 3 is a scenic photo",
            "2 slot(s) without a place name (assets.place) skipped",
        ] {
            assert!(note.contains(want), "missing {want:?} in {note}");
        }
    }

    #[test]
    fn text_behind_without_places_or_a_matte_is_not_placed() {
        let s = slots(&[2.0; 3]);
        let (u, note) = place_text(
            &s,
            &[0; 3],
            0,
            reel::Fit::Auto,
            &[],
            &place_ask(),
            |_, _| panic!("no candidate"),
        );
        assert!(u.is_none());
        assert_eq!(
            note,
            "text-behind-subject not placed: no shot in this section has a place name \
             (assets.place)"
        );

        let at = places(&[Some("A"), Some("B"), Some("C")]);
        let mut calls = 0;
        let (u, note) = place_text(
            &s,
            &[0; 3],
            0,
            reel::Fit::Auto,
            &at,
            &place_ask(),
            |_, _| {
                calls += 1;
                Err(Refusal::Unavailable(
                    "the person-matte model could not be loaded: offline".into(),
                ))
            },
        );
        assert!(u.is_none());
        assert_eq!(calls, 1, "a missing model stops at once");
        assert_eq!(
            note,
            "text-behind-subject not placed: the person-matte model could not be \
             loaded: offline"
        );

        // A text that shows no place name takes shots without one.
        let fixed =
            text_ask(json!({"use": "text-behind-subject", "text": "Summer", "kicker": "{region}"}));
        let (u, note) = place_text(&s, &[0; 3], 0, reel::Fit::Auto, &[], &fixed, |_, _| Ok(()));
        assert_eq!(u.map(|u| u.first), Some(1));
        assert_eq!(note, "text-behind-subject \"Summer\" placed on slot 1");
    }

    // ---- Subject-pop placement ----

    fn blur() -> SubjectPopParams {
        pop_params(json!({"background": "blur"}))
    }

    /// Place section 0's blur subject-pop over `s` under `fit`.
    fn pop_on(
        s: &[Slot],
        fit: reel::Fit,
        check: impl FnMut(usize) -> std::result::Result<(), Refusal>,
    ) -> (Option<EffectUse>, String) {
        place_subject_pop(s, &vec![0; s.len()], 0, fit, &blur(), check)
    }

    #[test]
    fn a_subject_pop_lands_on_the_first_slot_that_passes() {
        let s = slots(&[2.0; 4]);
        let mut tried = Vec::new();
        let (u, note) = pop_on(&s, reel::Fit::Auto, |i| {
            tried.push(i);
            if i == 0 {
                Err(Refusal::Shot("no person at 0.00 s".into()))
            } else {
                Ok(())
            }
        });
        assert_eq!(tried, [0, 1]);
        let u = u.unwrap();
        assert_eq!((u.first, u.last, u.seed), (2, 2, 0));
        assert_eq!(u.effect, Effect::SubjectPop(blur()));
        assert_eq!(note, "subject-pop (blur) placed on slot 2");
        // Only the section's own slots are candidates.
        let (u, _) = place_subject_pop(&s, &[1, 0, 0, 1], 0, reel::Fit::Auto, &blur(), |i| {
            assert!((1..3).contains(&i), "slot {} is not in the section", i + 1);
            Ok(())
        });
        assert_eq!(u.map(|u| u.first), Some(2));
    }

    #[test]
    fn a_subject_pop_skips_unfit_slots_without_a_check() {
        // 0.5 s and 9 s are out of 1-8 s; slot 3 is a scenic photo; slot 4
        // a video without face data, blur-framed under auto.
        let mut s = slots(&[0.5, 9.0, 2.0, 2.0, 2.0]);
        s[2].kind = SlotKind::PhotoScenic;
        s[3].kind = SlotKind::Video;
        let mut tried = Vec::new();
        let (u, note) = pop_on(&s, reel::Fit::Auto, |i| {
            tried.push(i);
            Ok(())
        });
        assert_eq!(tried, [4], "only the slot that fits is checked");
        assert_eq!(u.map(|u| u.first), Some(5));
        assert_eq!(note, "subject-pop (blur) placed on slot 5");

        let (u, note) = pop_on(&s[..4], reel::Fit::Auto, |_| {
            panic!("no slot fits, so none is checked")
        });
        assert!(u.is_none());
        let want = [
            "subject-pop (blur) not placed: slot 1 not tried: it runs 0.50 s; a \
             subject-pop's slot runs 1 to 8 s",
            "slot 2 not tried: it runs 9.00 s; a subject-pop's slot runs 1 to 8 s",
            "slot 3 not tried: slot 3 is a scenic photo",
            "slot 4 not tried: slot 4 is framed blur (frame auto and the clip has no face data)",
        ];
        for w in want {
            assert!(note.contains(w), "missing {w:?} in {note}");
        }
        // Under cover the video is a candidate.
        let (u, _) = pop_on(&s[..4], reel::Fit::Cover, |i| {
            assert_eq!(i, 3);
            Ok(())
        });
        assert_eq!(u.map(|u| u.first), Some(4));
    }

    #[test]
    fn a_subject_pop_checks_at_most_three_shots() {
        let refuse = |calls: &mut usize, i: usize| {
            *calls += 1;
            Err(Refusal::Shot(format!(
                "the person fills the frame in slot {}",
                i + 1
            )))
        };
        let s = slots(&[2.0; 5]);
        let mut calls = 0;
        let (u, note) = pop_on(&s, reel::Fit::Auto, |i| refuse(&mut calls, i));
        assert!(u.is_none());
        assert_eq!(calls, MAX_CUTOUT_TRIES);
        assert_eq!(
            note,
            "subject-pop (blur) not placed: slot 1: the person fills the frame in slot \
             1; slot 2: the person fills the frame in slot 2; slot 3: the person fills the frame \
             in slot 3; stopped after 3 checked shots, the most a plan checks"
        );
        // Three refused with none left unchecked: no cap to report.
        let mut calls = 0;
        let (_, note) = pop_on(&s[..3], reel::Fit::Auto, |i| refuse(&mut calls, i));
        assert_eq!(calls, 3);
        assert!(!note.contains("stopped after"), "{note}");
    }

    #[test]
    fn a_subject_pop_stops_at_once_when_no_shot_can_be_checked() {
        let s = slots(&[2.0; 3]);
        let mut calls = 0;
        let (u, note) = pop_on(&s, reel::Fit::Auto, |_| {
            calls += 1;
            Err(Refusal::Unavailable(
                "the person-matte model could not be loaded: offline".into(),
            ))
        });
        assert!(u.is_none());
        assert_eq!(calls, 1);
        assert_eq!(
            note,
            "subject-pop (blur) not placed: the person-matte model could not be \
             loaded: offline"
        );
        let (u, note) = place_subject_pop(&s, &[1; 3], 0, reel::Fit::Auto, &blur(), |_| {
            panic!("no candidate")
        });
        assert!(u.is_none());
        assert_eq!(
            note,
            "subject-pop (blur) not placed: no slot of the reel is in this section"
        );
    }

    /// The plan checks every visible frame, so a shot whose person leaves
    /// the frame between two of an edit's samples is refused at plan time.
    #[test]
    fn the_planner_refuses_a_subject_pop_failing_between_two_samples() {
        // 1.86 s: frames 0-55; the samples are 5, 16, 27, 38 and 50.
        let share = |n: usize| if n == 9 { 0.001 } else { 0.3 };
        let s = slots(&[1.86]);
        let mut seen = Vec::new();
        let (u, note) = pop_on(&s, reel::Fit::Cover, |i| {
            check_pop_candidate(&s, i, |picks| {
                seen = picks.to_vec();
                Ok(picks.iter().map(|&n| share(n)).collect())
            })
        });
        assert_eq!(seen, (0..56).collect::<Vec<_>>(), "every visible frame");
        assert!(u.is_none(), "{note}");
        assert!(note.contains("slot 1: no person at 0.30 s"), "{note}");
        let sampled = reel::check_subject_pop(1.86, reel::Frames::Sample, |picks| {
            Ok(picks.iter().map(|&n| share(n)).collect())
        });
        assert!(sampled.is_ok(), "{sampled:?}");

        let (u, note) = pop_on(&s, reel::Fit::Cover, |i| {
            check_pop_candidate(&s, i, |picks| Ok(vec![0.3; picks.len()]))
        });
        assert_eq!(u.map(|u| u.first), Some(1), "{note}");
    }

    // ---- Alternatives ----

    /// `with_effects`' sections with the opening asking for `alts` in turn.
    fn with_alternatives(alts: Value) -> Vec<Planned> {
        let r = parse(&serde_json::to_vec(&opening_effect(alts)).unwrap()).unwrap();
        plan(&r, &BTreeMap::new()).unwrap()
    }

    fn text_then_pop() -> Vec<Planned> {
        with_alternatives(json!([
            {"use": "text-behind-subject", "text": "{place}"},
            {"use": "subject-pop", "background": "blur"}
        ]))
    }

    /// Place `sections` over seven 2 s photo slots: opening 1-2, drop 3-6
    /// (1 s each), closing 7; every slot in Goa.
    fn place_over(
        sections: &[Planned],
        check: impl FnMut(&[Slot], usize, Cutout<'_>) -> std::result::Result<(), Refusal>,
    ) -> (Vec<EffectUse>, Vec<String>) {
        let mut s = slots(&[2.0, 2.0, 1.0, 1.0, 1.0, 1.0, 2.0]);
        let grid = beat_grid(0.5, 20.0);
        let (placed, notes) = place_effects(
            &mut s,
            &[0, 0, 1, 1, 1, 1, 2],
            sections,
            &places(&[Some("Goa"); 7]),
            reel::Fit::Auto,
            None,
            Some(&grid),
            check,
        );
        // What add_effect checks accepts them, and no slot carries two.
        let spans = reel::effect_spans(&s);
        eidetic_render::effects::check(&placed, &spans).unwrap();
        for i in 1..=s.len() {
            let n = placed
                .iter()
                .filter(|u| (u.first..=u.last).contains(&i))
                .count();
            assert!(n <= 1, "slot {i} carries {n} effects");
        }
        (placed, notes)
    }

    /// A recipe that cuts on flashes and ends on a freeze-title of the
    /// shot's place.
    fn closing_freeze() -> serde_json::Value {
        json!({
            "recipe": 2,
            "name": "Postcard",
            "transition": "flash:0.25",
            "params": {"region": {"description": "the region", "default": "Goa"}},
            "sections": [
                {"role": "opening", "queries": ["a wide beach"]},
                {"role": "drop", "queries": ["people jumping"], "transition": "flash:0.3:1"},
                {"role": "closing", "queries": ["friends smiling"],
                 "effect": {"use": "freeze-title", "text": "{place}", "subtitle": "{region} trip"}}
            ]
        })
    }

    #[test]
    fn a_recipe_plans_flash_joints_and_a_closing_freeze_title() {
        let v = closing_freeze();
        let r = parse(&serde_json::to_vec(&v).unwrap()).unwrap();
        assert_eq!(serde_json::to_value(&r).unwrap(), v);
        let p = plan(&r, &BTreeMap::new()).unwrap();
        let flash = |strength, fade| Transition::Flash { strength, fade };
        assert_eq!(p[0].transition, flash(0.6, 0.25), "the recipe's own");
        assert_eq!(p[1].transition, flash(1.0, 0.3), "the section's");
        let [EffectAsk::Text(t)] = p[2].effects.as_slice() else {
            panic!("{:?}", p[2].effects)
        };
        assert_eq!(t.kind, EffectKind::FreezeTitle);
        assert!(t.needs_place());
        match t.text_for(Some("Panaji")).unwrap() {
            Effect::FreezeTitle(f) => {
                assert_eq!(f.text, "Panaji");
                assert_eq!(f.subtitle.as_deref(), Some("Goa trip"));
            }
            other => panic!("{other:?}"),
        }
        // Its params are checked as add_effect checks them.
        let mut bad = closing_freeze();
        bad["sections"][2]["effect"]["hold"] = json!(5);
        let e = errors(bad).join("\n");
        assert!(
            e.contains("sections[2].effect: freeze-title: hold 5 is outside 1 to 3 s"),
            "{e}"
        );
        let mut bad = closing_freeze();
        bad["sections"][2]["effect"]["kicker"] = json!("x");
        let e = errors(bad).join("\n");
        assert!(e.contains("unknown field `kicker`"), "{e}");
        // A flash's numbers are checked too.
        let mut bad = closing_freeze();
        bad["transition"] = json!("flash:0.9");
        let e = errors(bad).join("\n");
        assert!(e.contains("transition: a flash's fade is 0.9"), "{e}");
    }

    /// Place the closing freeze-title over `secs` photo slots, the last
    /// `closing` of them in the closing section, every slot in Goa.
    fn place_freeze(
        secs: &[f64],
        closing: usize,
        check: impl FnMut(&[Slot], usize, Cutout<'_>) -> std::result::Result<(), Refusal>,
    ) -> (Vec<Slot>, Vec<EffectUse>, Vec<String>) {
        let r = parse(&serde_json::to_vec(&closing_freeze()).unwrap()).unwrap();
        let sections = plan(&r, &BTreeMap::new()).unwrap();
        let mut s = slots(secs);
        let n = s.len();
        let section_of: Vec<usize> = (0..n)
            .map(|i| if i + closing >= n { 2 } else { 1 })
            .collect();
        let (placed, notes) = place_effects(
            &mut s,
            &section_of,
            &sections,
            &places(&vec![Some("Goa"); n]),
            reel::Fit::Auto,
            None,
            None,
            check,
        );
        (s, placed, notes)
    }

    #[test]
    fn a_freeze_title_is_placed_only_on_the_reels_last_slot() {
        let mut checked = Vec::new();
        let (s, placed, notes) = place_freeze(&[2.0, 2.0, 3.0, 3.0], 2, |_, i, c| {
            let Cutout::Freeze(p) = c else {
                panic!("{c:?}")
            };
            checked.push((i, p.text.clone()));
            Ok(())
        });
        assert_eq!(checked, [(3, "Goa".to_string())], "only the last slot");
        assert_eq!(kinds_at(&placed), [(EffectKind::FreezeTitle, 4, 4)]);
        assert_eq!(
            notes,
            ["closing: freeze-title \"Goa\" placed on slot 4 (Goa)"]
        );
        // What add_effect checks accepts it.
        eidetic_render::effects::check(&placed, &reel::effect_spans(&s)).unwrap();

        // Refused on its frozen frame: the reason, and no other slot tried.
        let mut tried = 0;
        let (_, placed, notes) = place_freeze(&[2.0, 2.0, 3.0, 3.0], 2, |_, _, _| {
            tried += 1;
            Err(Refusal::Shot("no person at 1.50 s".into()))
        });
        assert!(placed.is_empty());
        assert_eq!(tried, 1);
        assert_eq!(
            notes,
            ["closing: freeze-title not placed: slot 4 (Goa): no person at 1.50 s"]
        );
    }

    #[test]
    fn a_freeze_title_that_cannot_end_the_reel_is_noted_without_a_check() {
        let never = |_: &[Slot], _, _: Cutout<'_>| -> std::result::Result<(), Refusal> {
            panic!("nothing fits, so nothing is checked")
        };
        // The closing section has no slot (the library ran short).
        let (_, placed, notes) = place_freeze(&[2.0, 2.0, 3.0], 0, never);
        assert!(placed.is_empty());
        assert_eq!(
            notes,
            ["closing: freeze-title not placed: no slot of the reel is in this section"]
        );
        // A 1.6 s last slot entered by a 0.2 s crossfade leaves 1.4 s for
        // the 1.5 s hold.
        let (_, placed, notes) = place_freeze(&[2.0, 2.0, 1.6], 1, never);
        assert!(placed.is_empty());
        assert!(
            notes[0].starts_with(
                "closing: freeze-title not placed: slot 3 (Goa) not tried: a hold of 1.50 s \
                 does not fit slot 3, which shows 1.40 s after the 0.20 s transition into it"
            ),
            "{notes:?}"
        );
        // Too long for the effect's limits.
        let (_, placed, notes) = place_freeze(&[2.0, 2.0, 13.0], 1, never);
        assert!(placed.is_empty());
        assert!(
            notes[0].contains(
                "slot 3 (Goa) not tried: it runs 13.00 s; a freeze-title's slot runs 1 to 12 s"
            ),
            "{notes:?}"
        );
    }

    #[test]
    fn a_freeze_title_outside_the_last_section_says_why_it_cannot_place() {
        // The closing section's slot is not the reel's last.
        let r = parse(&serde_json::to_vec(&closing_freeze()).unwrap()).unwrap();
        let sections = plan(&r, &BTreeMap::new()).unwrap();
        let mut s = slots(&[2.0, 2.0, 3.0]);
        let (placed, notes) = place_effects(
            &mut s,
            &[1, 2, 1],
            &sections,
            &places(&[Some("Goa"); 3]),
            reel::Fit::Auto,
            None,
            None,
            |_, _, _| panic!("no candidate"),
        );
        assert!(placed.is_empty());
        assert_eq!(
            notes,
            [
                "closing: freeze-title not placed: a freeze-title ends the reel, and the last \
                 slot (slot 3) is not in this section"
            ]
        );
    }

    fn kinds_at(placed: &[EffectUse]) -> Vec<(EffectKind, usize, usize)> {
        placed
            .iter()
            .map(|u| (u.effect.kind(), u.first, u.last))
            .collect()
    }

    #[test]
    fn a_refused_text_falls_back_to_the_subject_pop() {
        let mut checked = Vec::new();
        let (placed, notes) = place_over(&text_then_pop(), |_, i, c| match c {
            Cutout::Text(_) | Cutout::Freeze(_) => {
                checked.push(("text", i));
                Err(Refusal::Shot("the band above the head is busy".into()))
            }
            Cutout::Pop => {
                checked.push(("pop", i));
                if i == 0 {
                    Err(Refusal::Shot("no person at 0.00 s".into()))
                } else {
                    Ok(())
                }
            }
        });
        assert_eq!(checked, [("text", 0), ("text", 1), ("pop", 0), ("pop", 1)]);
        assert_eq!(
            kinds_at(&placed),
            [
                (EffectKind::SubjectPop, 2, 2),
                (EffectKind::ShapeSplit, 3, 6),
                (EffectKind::PunchIn, 7, 7)
            ]
        );
        assert_eq!(
            notes[0],
            "opening: text-behind-subject not placed: slot 1 (Goa): the band above the head is \
             busy; slot 2 (Goa): the band above the head is busy; subject-pop (blur) placed on \
             slot 2"
        );
        assert_eq!(notes.len(), 3);
    }

    #[test]
    fn a_placed_text_means_the_subject_pop_is_never_checked() {
        let (placed, notes) = place_over(&text_then_pop(), |_, _, c| match c {
            Cutout::Text(_) | Cutout::Freeze(_) => Ok(()),
            Cutout::Pop => panic!("the text placed, so the subject-pop is not tried"),
        });
        assert_eq!(placed[0].effect.kind(), EffectKind::TextBehindSubject);
        assert_eq!(
            notes[0],
            "opening: text-behind-subject \"Goa\" placed on slot 1 (Goa)"
        );
    }

    #[test]
    fn when_every_alternative_fails_one_note_gives_each_ones_reasons() {
        let sections = with_alternatives(json!([
            {"use": "text-behind-subject", "text": "{place}"},
            {"use": "subject-pop", "background": "blur"},
            {"use": "subject-pop", "background": "dim"}
        ]));
        let (placed, notes) = place_over(&sections, |_, i, c| {
            Err(Refusal::Shot(match c {
                Cutout::Text(_) | Cutout::Freeze(_) => format!("head too close in slot {}", i + 1),
                Cutout::Pop => format!("the person fills slot {}", i + 1),
            }))
        });
        assert!(placed.iter().all(|u| u.first > 2), "nothing in the opening");
        assert_eq!(
            notes[0],
            "opening: text-behind-subject not placed: slot 1 (Goa): head too close in slot 1; \
             slot 2 (Goa): head too close in slot 2; subject-pop (blur) not placed: slot 1: the \
             person fills slot 1; slot 2: the person fills slot 2; subject-pop (dim) not placed: \
             slot 1: the person fills slot 1; slot 2: the person fills slot 2"
        );
        assert_eq!(notes.len(), 3, "one note per section ask");
    }

    /// Alternatives of every phase, tried in the section's order: a punch-in
    /// listed first places, so the split after it is not tried; a split
    /// that fails falls back to a punch-in, and so does a subject-pop.
    #[test]
    fn alternatives_of_any_effect_are_tried_in_the_sections_order() {
        let mut v = opening_effect(json!([{"use": "punch-in"}, {"use": "shape-split"}]));
        // Five shapes need six slots; the drop has four.
        let five = json!(["wedge", "iris", "wedge", "iris", "wedge"]);
        v["sections"][1]["effect"] =
            json!([{"use": "shape-split", "shapes": five}, {"use": "punch-in", "every": 1}]);
        v["sections"][2]["effect"] = json!([{"use": "subject-pop"}, {"use": "punch-in"}]);
        let r = parse(&serde_json::to_vec(&v).unwrap()).unwrap_or_else(|e| panic!("{e:?}"));
        let sections = plan(&r, &BTreeMap::new()).unwrap();
        let (placed, notes) = place_over(&sections, |_, _, _| {
            Err(Refusal::Shot("no person at 0.00 s".into()))
        });
        assert_eq!(
            kinds_at(&placed),
            [
                (EffectKind::PunchIn, 1, 2),
                (EffectKind::PunchIn, 3, 6),
                (EffectKind::PunchIn, 7, 7)
            ]
        );
        assert!(
            notes[0].starts_with("opening: punch-in placed on slots 1-2")
                && !notes[0].contains(';'),
            "{notes:?}"
        );
        assert!(
            notes[1].starts_with("drop: shape-split not placed: ")
                && notes[1].contains("; punch-in placed on slots 3-6"),
            "{notes:?}"
        );
        assert!(
            notes[2].starts_with("closing: subject-pop (blur) not placed: slot 7: no person")
                && notes[2].contains("; punch-in placed on slots 7-7"),
            "{notes:?}"
        );
    }

    fn sections_with_effects() -> Vec<Planned> {
        let r = parse(&serde_json::to_vec(&with_effects()).unwrap()).unwrap();
        plan(&r, &BTreeMap::new()).unwrap()
    }

    #[test]
    fn effects_off_or_an_undrawable_joint_places_nothing() {
        let sections = sections_with_effects();
        let section_of = [0, 0, 1, 1, 1, 1, 2];
        let fresh = slots(&[2.0, 2.0, 1.0, 1.0, 1.0, 1.0, 2.0]);
        let at = places(&[Some("Goa"); 7]);
        let grid = beat_grid(0.5, 20.0);
        let mut s = fresh.clone();
        let (placed, notes) = place_effects(
            &mut s,
            &section_of,
            &sections,
            &at,
            reel::Fit::Auto,
            Some("no engine"),
            Some(&grid),
            |_, _, _| panic!("nothing is checked when effects are off"),
        );
        assert!(placed.is_empty());
        assert_eq!(
            notes,
            [
                "opening: text-behind-subject not placed: no engine",
                "drop: shape-split not placed: no engine",
                "closing: punch-in not placed: no engine"
            ]
        );
        assert_eq!(joints(&s), joints(&fresh));

        // A 0.7 s dip into a 0.6 s slot is a joint the effects engine refuses.
        let mut s = fresh.clone();
        s[6].duration = 0.6;
        s[6].transition_in = Transition::DipToBlack { secs: 0.7 };
        let (placed, notes) = place_effects(
            &mut s,
            &section_of,
            &sections,
            &at,
            reel::Fit::Auto,
            None,
            Some(&grid),
            |_, _, _| panic!("nothing is checked"),
        );
        assert!(placed.is_empty());
        for note in &notes {
            assert!(
                note.ends_with("the 0.70 s joint into slot 7 outlasts its 0.60 s, which the effects engine cannot draw"),
                "{notes:?}"
            );
        }
        assert_eq!(notes.len(), 3);

        // All placed, in slot order, the text checked on the final joints.
        let mut s = fresh.clone();
        let (placed, notes) = place_effects(
            &mut s,
            &section_of,
            &sections,
            &at,
            reel::Fit::Auto,
            None,
            Some(&grid),
            |slots, i, _| {
                assert!(
                    slots[3].transition_in == Transition::Cut,
                    "the split is placed first"
                );
                assert_eq!(i, 0);
                Ok(())
            },
        );
        let ranges: Vec<_> = placed
            .iter()
            .map(|u| (u.effect.kind(), u.first, u.last))
            .collect();
        assert_eq!(
            ranges,
            [
                (EffectKind::TextBehindSubject, 1, 1),
                (EffectKind::ShapeSplit, 3, 6),
                (EffectKind::PunchIn, 7, 7)
            ]
        );
        assert_eq!(notes.len(), 3);
    }

    // ---- Punch-in placement ----

    fn punch(every: u32) -> PunchInParams {
        match Effect::new(EffectKind::PunchIn, json!({ "every": every })).unwrap() {
            Effect::PunchIn(p) => p,
            _ => unreachable!(),
        }
    }

    /// A beat every `step` s from 0 to `until`, on the reel's timeline.
    fn beat_grid(step: f64, until: f64) -> Vec<f64> {
        (0..)
            .map(|i| f64::from(i) * step)
            .take_while(|&b| b <= until + 1e-9)
            .collect()
    }

    fn ranges(uses: &[EffectUse]) -> Vec<(usize, usize)> {
        uses.iter().map(|u| (u.first, u.last)).collect()
    }

    /// Place section 0's punch-in, checking that no joint moved.
    fn punch_calm(secs: &[f64], section_of: &[usize], every: u32) -> (Vec<(usize, usize)>, String) {
        let s = slots(secs);
        let grid = beat_grid(0.5, 60.0);
        let before = joints(&s);
        let (uses, note) = place_punch_in(&s, section_of, Some(&grid), 0, &punch(every));
        assert_eq!(joints(&s), before);
        assert!(
            uses.iter()
                .all(|u| u.effect == Effect::PunchIn(punch(every)))
        );
        (ranges(&uses), note)
    }

    #[test]
    fn a_punch_in_goes_on_every_stretch_of_its_section() {
        // Calm, then a drop slot, then calm again: 2 s slots, a beat every
        // 0.5 s, so each slot gets one hit with every 2.
        let (r, note) = punch_calm(&[2.0; 5], &[0, 0, 1, 0, 0], 2);
        assert_eq!(r, [(1, 2), (4, 5)]);
        assert_eq!(
            note,
            "punch-in placed on slots 1-2 (4.0 s, 2 hits) and 4-5 (4.0 s, 2 hits)"
        );
    }

    #[test]
    fn a_long_stretch_gets_its_longest_prefix_within_the_limits() {
        // Twenty 1 s slots: sixteen is the most one punch-in covers.
        let (r, note) = punch_calm(&[1.0; 20], &[0; 20], 1);
        assert_eq!(r, [(1, 16)]);
        assert_eq!(
            note,
            "punch-in placed on slots 1-16 (16.0 s, 16 hits); slots 17-20 not covered: \
             one punch-in covers at most 16 slots and 30 s"
        );
        // Twelve 3 s slots: ten make the 30 s it covers at most.
        let (r, note) = punch_calm(&[3.0; 12], &[0; 12], 2);
        assert_eq!(r, [(1, 10)]);
        assert_eq!(
            note,
            "punch-in placed on slots 1-10 (30.0 s, 20 hits); slots 11-12 not covered: \
             one punch-in covers at most 16 slots and 30 s"
        );
    }

    #[test]
    fn a_stretch_without_a_hit_is_skipped_and_one_with_some_is_placed() {
        // Stretch 1-2 is two 0.4 s slots: no beat lands every 2nd from their
        // cuts. Stretch 4-5 gets two hits a slot.
        let (r, note) = punch_calm(&[0.4, 0.4, 2.0, 2.0, 2.0], &[0, 0, 1, 0, 0], 2);
        assert_eq!(r, [(4, 5)]);
        assert_eq!(
            note,
            format!(
                "punch-in placed on slots 4-5 (4.0 s, 4 hits); {}",
                punch_in::no_hits(1, 2, 2, &[0, 1])
            )
        );
        // Alone, that stretch places nothing, and the note says why.
        let (r, note) = punch_calm(&[0.4, 0.4], &[0, 0], 2);
        assert!(r.is_empty());
        assert_eq!(
            note,
            format!(
                "punch-in not placed: {}",
                punch_in::no_hits(1, 2, 2, &[0, 1])
            )
        );
        // A stretch where only its first slot gets a hit is placed whole;
        // the render plays the other as filmed.
        let (r, note) = punch_calm(&[2.0, 0.4], &[0, 0], 2);
        assert_eq!(r, [(1, 2)]);
        assert_eq!(note, "punch-in placed on slots 1-2 (2.4 s, 1 hit)");
    }

    #[test]
    fn without_music_a_punch_in_is_not_placed() {
        let s = slots(&[2.0; 4]);
        let (uses, note) = place_punch_in(&s, &[0; 4], None, 0, &punch(2));
        assert!(uses.is_empty());
        assert_eq!(note, format!("punch-in not placed: {}", punch_in::NO_GRID));
        assert!(note.contains("music"), "{note}");
        let (uses, note) = place_punch_in(&s, &[1; 4], Some(&[1.0]), 0, &punch(2));
        assert!(uses.is_empty());
        assert_eq!(
            note,
            "punch-in not placed: no slot of the reel is in this section"
        );
    }

    /// The postcard starter's sections, as planning fills them.
    fn postcard() -> Vec<Planned> {
        let bytes = std::fs::read(repo_root().join("recipes/postcard.json")).unwrap();
        plan(&parse(&bytes).unwrap(), &BTreeMap::new()).unwrap()
    }

    #[test]
    fn the_postcard_places_its_split_punch_ins_and_text_in_slot_order() {
        let sections = postcard();
        // Opening, calm, the drop's short shots, calm again, a closing of
        // two-beat slots; a beat every 0.5 s.
        let section_of = [0, 1, 1, 2, 2, 2, 2, 1, 1, 3, 3];
        let fresh = slots(&[2.0, 2.0, 2.0, 0.8, 0.8, 0.8, 0.8, 2.0, 2.0, 1.0, 1.0]);
        let at = places(&[Some("Goa"); 11]);
        let grid = beat_grid(0.5, 30.0);
        let mut s = fresh.clone();
        let (placed, notes) = place_effects(
            &mut s,
            &section_of,
            &sections,
            &at,
            reel::Fit::Auto,
            None,
            Some(&grid),
            |_, _, _| Ok(()),
        );
        let got: Vec<_> = placed
            .iter()
            .map(|u| (u.effect.kind(), u.first, u.last))
            .collect();
        assert_eq!(
            got,
            [
                (EffectKind::TextBehindSubject, 1, 1),
                (EffectKind::PunchIn, 2, 3),
                (EffectKind::ShapeSplit, 4, 7),
                (EffectKind::PunchIn, 8, 9),
                (EffectKind::PunchIn, 10, 11),
            ]
        );
        assert_eq!(
            notes,
            [
                "opening: text-behind-subject \"Goa\" placed on slot 1 (Goa)",
                "calm: punch-in placed on slots 2-3 (4.0 s, 2 hits) and 8-9 (4.0 s, 4 hits)",
                "drop: shape-split placed on slots 4-7 (3.2 s); 3 joint(s) inside it became cuts",
                "closing: punch-in placed on slots 10-11 (2.0 s, 4 hits)",
            ]
        );
        // What add_effect checks accepts them, and no slot carries two.
        let spans = reel::effect_spans(&s);
        eidetic_render::effects::check(&placed, &spans).unwrap();
        eidetic_render::effects::check_beats(&placed, Some(&grid), &spans).unwrap();
        for i in 1..=s.len() {
            let n = placed
                .iter()
                .filter(|u| (u.first..=u.last).contains(&i))
                .count();
            assert_eq!(n, 1, "slot {i} carries {n} effects");
        }
        // Only the split's inner joints changed.
        let (was, now) = (joints(&fresh), joints(&s));
        for i in 0..s.len() {
            assert_eq!(
                now[i],
                was[i] || (4..=6).contains(&i),
                "joint into slot {}",
                i + 1
            );
        }

        // When no opening shot takes the text, the subject-pop does, checked
        // on the final joints like the text.
        let mut s = fresh.clone();
        let mut checks = Vec::new();
        let (placed, notes) = place_effects(
            &mut s,
            &section_of,
            &sections,
            &at,
            reel::Fit::Auto,
            None,
            Some(&grid),
            |slots, i, c| {
                assert!(
                    slots[4].transition_in == Transition::Cut,
                    "the split is placed first"
                );
                match c {
                    Cutout::Text(_) | Cutout::Freeze(_) => {
                        checks.push(("text", i));
                        Err(Refusal::Shot("head too close to the top at 0.30 s".into()))
                    }
                    Cutout::Pop => {
                        checks.push(("pop", i));
                        Ok(())
                    }
                }
            },
        );
        assert_eq!(checks, [("text", 0), ("pop", 0)]);
        assert_eq!(
            kinds_at(&placed),
            [
                (EffectKind::SubjectPop, 1, 1),
                (EffectKind::PunchIn, 2, 3),
                (EffectKind::ShapeSplit, 4, 7),
                (EffectKind::PunchIn, 8, 9),
                (EffectKind::PunchIn, 10, 11),
            ]
        );
        assert_eq!(
            notes,
            [
                "opening: text-behind-subject not placed: slot 1 (Goa): head too close to the \
                 top at 0.30 s; subject-pop (blur) placed on slot 1",
                "calm: punch-in placed on slots 2-3 (4.0 s, 2 hits) and 8-9 (4.0 s, 4 hits)",
                "drop: shape-split placed on slots 4-7 (3.2 s); 3 joint(s) inside it became cuts",
                "closing: punch-in placed on slots 10-11 (2.0 s, 4 hits)",
            ]
        );
        let spans = reel::effect_spans(&s);
        eidetic_render::effects::check(&placed, &spans).unwrap();
        eidetic_render::effects::check_beats(&placed, Some(&grid), &spans).unwrap();

        // With effects off, nothing is placed, and each ask says why once.
        let mut s = fresh.clone();
        let (placed, notes) = place_effects(
            &mut s,
            &section_of,
            &sections,
            &at,
            reel::Fit::Auto,
            Some("no engine"),
            Some(&grid),
            |_, _, _| panic!("nothing is checked when effects are off"),
        );
        assert!(placed.is_empty());
        assert_eq!(
            notes,
            [
                "opening: text-behind-subject or subject-pop (blur) not placed: no engine",
                "calm: punch-in not placed: no engine",
                "drop: shape-split not placed: no engine",
                "closing: punch-in not placed: no engine",
            ]
        );
        assert_eq!(joints(&s), joints(&fresh));
    }
}
