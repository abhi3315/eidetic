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
//! `renderAt(t)`. A timeline without effects writes exactly what it did
//! before effects existed.

use crate::effects::{self, EffectKind, EffectUse};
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
    /// segment consumes.
    pub extra: f64,
    /// The joint into this segment. Its length is the previous segment's
    /// `extra`; with none (the first segment, or no overlap media) it is a
    /// cut, as in the ffmpeg engine.
    pub joint: Joint,
}

/// A joint between two segments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Joint {
    Cut,
    /// xfade `fade`.
    Crossfade,
    /// xfade `fadeblack`.
    DipToBlack,
    /// xfade `slideleft`.
    Slide,
    /// xfade `slideright`.
    Whip,
}

impl Joint {
    /// The xfade transition this joint reproduces (`None` for a cut). The
    /// ffmpeg engine's join uses the same name, and `renderAt` switches on it.
    pub fn xfade_name(self) -> Option<&'static str> {
        match self {
            Joint::Cut => None,
            Joint::Crossfade => Some("fade"),
            Joint::DipToBlack => Some("fadeblack"),
            Joint::Slide => Some("slideleft"),
            Joint::Whip => Some("slideright"),
        }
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
        asset_ext(&s.path).ok_or_else(|| Error::InvalidTimeline {
            reason: format!(
                "segment {n} ({}) has no plain file extension",
                s.path.display()
            ),
        })?;
    }
    for (i, _, d) in t.joints() {
        check_joint(i + 1, d, t.segments[i].visible)?;
    }
    let visible: Vec<f64> = t.segments.iter().map(|s| s.visible).collect();
    effects::check(&t.effects, &visible)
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
pub fn write(t: &Timeline, dir: &Path) -> Result<()> {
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
    let mut names = Vec::with_capacity(t.segments.len());
    for (i, s) in t.segments.iter().enumerate() {
        let ext = asset_ext(&s.path).expect("validated above");
        let name = format!("{i:03}.{ext}");
        let dest = assets.join(&name);
        std::fs::hard_link(&s.path, &dest)
            .or_else(|_| std::fs::copy(&s.path, &dest).map(drop))
            .map_err(io_at(&s.path))?;
        names.push(name);
    }
    let html = dir.join("index.html");
    std::fs::write(&html, index_html(t, &names)).map_err(io_at(&html))
}

/// Render `t` to `output` with the engine installed in `engine_dir`,
/// composing in a `comp-*` dir under `work_root`. The dir is removed when
/// the render succeeds or the composition cannot be written; when the
/// engine itself fails it is kept and named in [`Error::Render`].
pub fn render(
    t: &Timeline,
    engine_dir: &Path,
    work_root: &Path,
    output: &Path,
    deadline: Duration,
) -> Result<()> {
    validate(t)?;
    engine::require_installed(engine_dir)?;
    let work_root = std::path::absolute(work_root).map_err(io_at(work_root))?;
    std::fs::create_dir_all(&work_root).map_err(io_at(&work_root))?;
    let dir = tempfile::Builder::new()
        .prefix("comp-")
        .tempdir_in(&work_root)
        .map_err(io_at(&work_root))?;
    write(t, dir.path())?;
    engine::run_render(engine_dir, dir.path(), output, deadline).map_err(|e| Error::Render {
        composition: dir.keep(),
        source: Box::new(e),
    })
}

/// Where a composition with effects keeps the bundled font.
const FONT_PATH: &str = "fonts/InterVariable.woff2";

/// What a composition with effects adds to the page: the `@font-face`
/// rule, the effects layer (outside `#stage`, so the dip's filter never
/// reaches it) holding one host per use, the scripts to load before the
/// inline one, and the inline script's `FX` (the uses) and `FXS` (the
/// mounted effects). Without effects everything is empty but `FXS`.
struct EffectParts {
    style: String,
    layer: String,
    scripts: String,
    uses: String,
}

fn effect_parts(t: &Timeline) -> EffectParts {
    if t.effects.is_empty() {
        return EffectParts {
            style: String::new(),
            layer: String::new(),
            scripts: String::new(),
            uses: "const FXS=[];".into(),
        };
    }
    let starts = t.starts();
    let safe = effects::safe_zone(t.width, t.height);
    let uses: Vec<serde_json::Value> = t
        .effects
        .iter()
        .map(|u| {
            let last = &t.segments[u.last - 1];
            serde_json::json!({
                "id": u.effect.kind().id(),
                "start": starts[u.first - 1],
                "end": starts[u.last - 1] + last.visible,
                "panels": (u.first - 1..u.last).map(|i| format!("p{i}")).collect::<Vec<_>>(),
                "params": u.effect.params_json(),
                "seed": u.seed,
                "width": t.width,
                "height": t.height,
                "safe": safe,
            })
        })
        .collect();
    let hosts: String = (0..t.effects.len())
        .map(|k| format!(r#"<div id="fx{k}" class="fx"></div>"#))
        .collect();
    let scripts: String = kinds(t)
        .iter()
        .map(|k| format!("<script src=\"effects/{}.js\"></script>\n", k.id()))
        .collect();
    EffectParts {
        style: format!(
            r#"
@font-face{{font-family:"Eidetic Inter";src:url("{FONT_PATH}") format("woff2");font-weight:100 900;font-style:normal;font-display:block}}"#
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
    }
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
/// stacked in order, the effects layer and its scripts when there are
/// effects, and the script that places them. The effect hosts exist
/// before any script runs, and `FX`/`FXS` are defined before the first
/// `renderAt`, which draws the effects last.
fn index_html(t: &Timeline, names: &[String]) -> String {
    let (w, h, fps) = (t.width, t.height, t.fps);
    let starts = t.starts();
    let mut panels = String::new();
    let mut windows = Vec::with_capacity(t.segments.len());
    for (i, (s, name)) in t.segments.iter().zip(names).enumerate() {
        let (start, len) = (starts[i], s.visible + s.extra);
        windows.push(format!("[{},{}]", secs(start), secs(start + len)));
        writeln!(
            panels,
            r#"  <div id="p{i}" class="panel" style="z-index:{z};opacity:0"><video id="v{i}" class="clip" src="assets/{name}" muted playsinline data-start="{start}" data-duration="{len}" data-track-index="{track}"></video></div>"#,
            z = i + 1,
            start = secs(start),
            len = secs(len),
            track = i % 2,
        )
        .expect("writing to a String");
    }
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
    let fx = effect_parts(t);
    format!(
        r#"<!doctype html>
<html><head><meta charset="utf-8">
<style>html,body{{margin:0;background:#000}}#root{{width:{w}px;height:{h}px;position:relative;overflow:hidden;background:#000}}
#stage,.panel{{position:absolute;inset:0}}#stage{{background:#000}}.panel video{{position:absolute;inset:0;width:{w}px;height:{h}px;object-fit:fill}}{fx_style}</style></head>
<body>
<div id="root" data-composition-id="root" data-start="0" data-duration="{total}" data-width="{w}" data-height="{h}" data-fps="{fps}" data-no-timeline>
<svg width="0" height="0" style="position:absolute"><filter id="lift" color-interpolation-filters="sRGB"><feComponentTransfer><feFuncR type="linear" slope="1" intercept="0"/><feFuncG type="linear" slope="1" intercept="0"/><feFuncB type="linear" slope="1" intercept="0"/></feComponentTransfer></filter></svg>
<div id="stage">
{panels}</div>
{fx_layer}{fx_scripts}<script>
{script}
const S=[{windows}];
const J=[{joints}];
{fx_uses}
window.addEventListener('hf-seek', e => renderAt(e.detail.time));
renderAt(0);
</script>
</div></body></html>
"#,
        total = secs(t.total()),
        windows = windows.join(","),
        joints = joints.join(","),
        script = SCRIPT.replace("WIDTH", &w.to_string()),
        fx_style = fx.style,
        fx_layer = fx.layer,
        fx_scripts = fx.scripts,
        fx_uses = fx.uses,
    )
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
/// Last, every mounted effect draws itself at `t` (`FXS`).
const SCRIPT: &str = r#"const W=WIDTH, LIFT=16/219;
const panel=[...document.querySelectorAll('.panel')];
const funcs=[...document.querySelectorAll('#lift feComponentTransfer > *')];
const stage=document.getElementById('stage');
const f32=Math.fround, us=x=>Math.round(x*1e6);
const ss=(e0,e1,x)=>{const k=Math.min(1,Math.max(0,(x-e0)/(e1-e0)));return k*k*(3-2*k);};
function renderAt(t){
  let lift=0;
  S.forEach(([a,b],i)=>{panel[i].style.opacity=(a<=t&&t<b)?'1':'0';panel[i].style.transform='none';});
  for(const j of J){
    const dt=us(t)-us(j.at), du=us(j.d);
    if(dt<0||dt>=du)continue;
    const P=f32(1-f32(f32(dt)/f32(du))), a=panel[j.i-1], b=panel[j.i];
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
  stage.style.filter=lift>0?'url(#lift)':'none';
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
    /// (which sees `hPanels`, `hFuncs`, `hStage` and `hosts`, the effect
    /// hosts by id). `None` without Node.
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
globalThis.document={{querySelectorAll:s=>s==='.panel'?hPanels:hFuncs,getElementById:id=>id==='stage'?hStage:(hosts[id]??=mk('div')),createElement:mk}};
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
}
