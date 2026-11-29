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

use anyhow::Result;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The one format version this build reads and writes.
pub const FORMAT: u32 = 1;
/// A recipe file is a few kilobytes; anything larger is not one.
pub const MAX_BYTES: u64 = 64 * 1024;
const MAX_SECTIONS: usize = 4;
const MAX_QUERIES: usize = 6;
const MAX_TEXT: usize = 200;
const MAX_PARAMS: usize = 8;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Recipe {
    /// Format version: 1.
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
    /// own: cut, crossfade, dip, slide or whip, optionally `:secs`. Default
    /// cut. Joints between sections are always a short crossfade.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transition: Option<String>,
    /// One colour grade over the whole reel: natural, vivid, warm, cool,
    /// film or mono (default natural). A look given when planning wins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub look: Option<crate::reel::Look>,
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

/// A section with its parameters filled in, ready to search.
#[derive(Debug, Clone, PartialEq)]
pub struct Planned {
    pub role: Role,
    pub queries: Vec<String>,
    pub kind: Kind,
    pub faces: Lean,
    pub motion: Lean,
    pub person: Option<String>,
    pub transition: crate::reel::Transition,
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
            Some(serde_json::Value::Number(n)) if n.as_u64() == Some(FORMAT as u64) => {}
            Some(other) => {
                return Err(vec![format!(
                    "recipe: format version {other} is not supported; this build reads version {FORMAT}"
                )]);
            }
            None => {
                return Err(vec![format!(
                    "recipe: missing; a recipe starts with \"recipe\": {FORMAT} (the format version)"
                )]);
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
    if r.recipe != FORMAT {
        errors.push(format!(
            "recipe: format version {} is not supported; this build reads version {FORMAT}",
            r.recipe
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
    }
    for name in r.params.keys() {
        if !used.contains(name) {
            errors.push(format!("params.{name}: declared but no template uses it"));
        }
    }
    errors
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
        Some(t) => crate::reel::Transition::parse(t)?,
        None => crate::reel::Transition::Cut,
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
                    Some(t) => crate::reel::Transition::parse(t)?,
                    None => default_joint,
                },
            })
        })
        .collect()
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
        v["recipe"] = json!(2);
        assert!(errors(v)[0].contains("version 2 is not supported"));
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

    #[test]
    fn params_from_the_command_line() {
        let p = parse_params(&["place=Rishikesh, Uttarakhand".into()]).unwrap();
        assert_eq!(p["place"], "Rishikesh, Uttarakhand");
        assert!(parse_params(&["place".into()]).is_err());
        assert!(parse_params(&["a=1".into(), "a=2".into()]).is_err());
    }
}
