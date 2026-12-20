//! A flash and a freeze-title through the real engine.
//!
//! - A flash into slot 2: near white on the cut, the incoming shot at its
//!   own brightness once the fade is over, and at the default strength 0.6
//!   of white over the shot.
//! - A freeze-title on the last slot of a frozen test pattern, under a
//!   synthetic cutout (a green ellipse with a known head top, blank before
//!   the freeze): the freeze flashes, the cutout appears at the freeze and
//!   not before, the title is drawn behind the ellipse and beside it, and
//!   the frames hold once the title has landed.
//!
//! Its own test binary: `tests/engine.rs` SIGKILLs every engine process
//! under the engine dir during its forced timeout, which would kill a
//! render here running beside it.
//!
//! It runs only when asked, like `tests/engine.rs`:
//!
//! - `EIDETIC_REQUIRE_ENGINE=1` installs HyperFrames (~400 MB) into a temp
//!   dir under the target dir and fails, instead of skipping, when Node.js,
//!   npm or ffmpeg is missing.
//! - `EIDETIC_TEST_ENGINE_DIR=<dir>` reuses an installed engine dir.

use eidetic_ingest::{subprocess, video};
use eidetic_render::compose::{self, Foreground, Joint, Segment, Timeline, Under};
use eidetic_render::effects::{Effect, EffectKind, EffectUse, freeze_title, text_behind};
use eidetic_render::engine;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const W: u32 = 360;
const H: u32 = 640;
const FPS: u32 = 30;
const TOOL_DEADLINE: Duration = Duration::from_secs(60);
const RENDER_DEADLINE: Duration = Duration::from_secs(5 * 60);

fn required() -> bool {
    std::env::var("EIDETIC_REQUIRE_ENGINE").is_ok_and(|v| v == "1")
}

/// Fail under `EIDETIC_REQUIRE_ENGINE=1`, otherwise say why nothing ran.
fn skip(reason: &str) {
    assert!(!required(), "EIDETIC_REQUIRE_ENGINE=1, but {reason}");
    eprintln!("skipping: {reason}");
}

/// The engine dir and ffmpeg, installing the engine into `scratch` when no
/// install is given; None (after saying why) when the test does not run.
fn setup(scratch: &Path) -> Option<(PathBuf, &'static Path)> {
    let reuse = std::env::var_os("EIDETIC_TEST_ENGINE_DIR").map(PathBuf::from);
    if reuse.is_none() && !required() {
        eprintln!(
            "skipping: set EIDETIC_REQUIRE_ENGINE=1 to install HyperFrames (~400 MB) into a \
             temp dir and render, or EIDETIC_TEST_ENGINE_DIR to reuse an install"
        );
        return None;
    }
    if let Err(e) = engine::check_toolchain() {
        skip(&e.to_string());
        return None;
    }
    let Some(ffmpeg) = video::ffmpeg() else {
        skip("ffmpeg not found (set EIDETIC_FFMPEG_PATH)");
        return None;
    };
    let engine_dir = match reuse {
        Some(dir) => dir,
        None => {
            let dir = scratch.join("engine");
            engine::install(&dir).unwrap_or_else(|e| panic!("install: {e}"));
            dir
        }
    };
    Some((engine_dir, ffmpeg))
}

#[test]
fn a_flash_is_near_white_at_its_cut_and_gone_after_its_fade() {
    // Not the system temp dir: HyperFrames refuses a cache dir below a
    // directory other accounts can write to.
    let scratch = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let Some((engine_dir, ffmpeg)) = setup(scratch.path()) else {
        return;
    };
    let dark = segment(ffmpeg, scratch.path(), "dark", "color=c=0x202020", 1.0);
    let grey = segment(ffmpeg, scratch.path(), "grey", "color=c=0x808080", 1.0);
    let timeline = |joint| Timeline {
        width: W,
        height: H,
        fps: FPS,
        segments: vec![plain(&dark, 1.0, Joint::Cut), plain(&grey, 1.0, joint)],
        effects: vec![],
        fade_out: 0.0,
        beats: None,
    };
    let full = render(
        &timeline(Joint::Flash {
            strength: 1.0,
            fade: 0.3,
        }),
        &engine_dir,
        scratch.path(),
        "full",
    );
    let m: Vec<f64> = rgb_frames(ffmpeg, &full).iter().map(|f| mean(f)).collect();
    assert_eq!(m.len(), 2 * FPS as usize, "a flash takes no overlap");
    assert!(m[29] < 40.0, "the outgoing shot is not flashed: {}", m[29]);
    assert!(m[30] >= 240.0, "near white at the cut: {}", m[30]);
    assert!(m[34] < m[30] && m[34] > m[40], "fading: {:?}", &m[30..41]);
    assert!((m[40] - m[55]).abs() <= 3.0, "{} vs {}", m[40], m[55]);
    assert!((m[40] - 128.0).abs() <= 6.0, "the grey itself: {}", m[40]);

    let default = render(
        &timeline(Joint::Flash {
            strength: compose::FLASH_STRENGTH,
            fade: compose::FLASH_FADE,
        }),
        &engine_dir,
        scratch.path(),
        "default",
    );
    let m: Vec<f64> = rgb_frames(ffmpeg, &default)
        .iter()
        .map(|f| mean(f))
        .collect();
    let want = 0.6 * 255.0 + 0.4 * m[50];
    assert!((m[30] - want).abs() <= 8.0, "{} vs {want}", m[30]);
}

#[test]
fn a_freeze_title_holds_its_frame_and_sets_its_title_behind_the_person() {
    let scratch = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let Some((engine_dir, ffmpeg)) = setup(scratch.path()) else {
        return;
    };
    let p = match Effect::new(
        EffectKind::FreezeTitle,
        serde_json::json!({"text": "Goa", "colour": "#ff0000", "hold": 1.5}),
    )
    .unwrap()
    {
        Effect::FreezeTitle(p) => p,
        other => panic!("{other:?}"),
    };
    // Slot 2 runs 1-3 s and freezes on its frame 15 (reel frame 45).
    let f = freeze_title::freeze_frame(2.0, p.hold, FPS);
    assert_eq!(f, 15);
    let freeze = FPS as usize + f;
    let head_top = 0.55 * f64::from(H);
    let pl = text_behind::layout(&p.text_behind(), head_top, (W, H))
        .expect("the title has room above the head");
    let ellipse = Ellipse {
        cx: f64::from(W) / 2.0,
        cy: head_top + 200.0,
        rx: 70.0,
        ry: 200.0,
    };
    // The footage moves until frame f and holds it to the end, as the CLI
    // prepares a freeze-title's segment.
    let moving = segment(
        ffmpeg,
        scratch.path(),
        "frozen",
        &format!(
            "testsrc2=s={W}x{H}:r={FPS}:d=2,trim=end_frame={},tpad=stop_mode=clone:stop_duration=2",
            f + 1
        ),
        2.0,
    );
    let first = segment(ffmpeg, scratch.path(), "first", "color=c=0x303030", 1.0);
    let cutout = person(
        ffmpeg,
        scratch.path(),
        &ellipse,
        f64::from(f as u32) / f64::from(FPS),
    );
    let t = Timeline {
        width: W,
        height: H,
        fps: FPS,
        segments: vec![
            plain(&first, 1.0, Joint::Cut),
            Segment {
                foreground: Some(Foreground {
                    path: cutout,
                    under: Under::Text { head_top },
                }),
                ..plain(&moving, 2.0, Joint::Cut)
            },
        ],
        effects: vec![EffectUse {
            effect: Effect::FreezeTitle(p.clone()),
            first: 2,
            last: 2,
            seed: 0,
        }],
        fade_out: 0.0,
        beats: None,
    };
    let out = render(&t, &engine_dir, scratch.path(), "freeze");
    let frames = rgb_frames(ffmpeg, &out);
    assert_eq!(frames.len(), 3 * FPS as usize);

    // The freeze flashes.
    let flash_end = freeze + (compose::FLASH_FADE * f64::from(FPS)).ceil() as usize + 1;
    assert!(
        mean(&frames[freeze]) > mean(&frames[flash_end]) + 60.0,
        "{} vs {}",
        mean(&frames[freeze]),
        mean(&frames[flash_end])
    );
    // The cutout appears at the freeze and not before.
    let centre = (ellipse.cx as u32, (head_top + 120.0) as u32);
    assert!(
        !green(px(&frames[freeze - 1], centre)),
        "a cutout before the freeze"
    );
    assert!(
        green(px(&frames[flash_end], centre)),
        "no cutout after the freeze"
    );

    // Once the title has landed every frame is the same picture (x264
    // codes a held picture with a few levels of drift; a moving title is
    // tens of levels off); below
    // the rising letters the footage holds from the flash's end on.
    let m = text_behind::motion(1.5, 3, false);
    let landed = freeze + (m.text_landed(3) * f64::from(FPS)).ceil() as usize + 1;
    assert!(landed < frames.len(), "lands before the end");
    for n in landed..frames.len() {
        let off = max_diff(&frames[landed], &frames[n], 0..H);
        assert!(off <= 8, "frame {n} is {off} levels off frame {landed}");
    }
    let below = (pl.baseline + 260.0 * f64::from(W) / 1080.0 + 4.0).ceil() as u32;
    for n in flash_end..frames.len() {
        let off = max_diff(&frames[flash_end], &frames[n], below..H);
        assert!(off <= 8, "frame {n} rows {below}.. are {off} levels off");
    }

    // Inside the title's box the ellipse is in front (green, never red)
    // and the title's red shows beside it.
    let [x0, y0, x1, y1] = pl.bbox;
    let frame = &frames[landed];
    let (mut red_beside, mut red_in_front) = (0, 0);
    for y in (y0.ceil() as u32)..(y1.floor() as u32) {
        for x in (x0.ceil() as u32)..(x1.floor() as u32) {
            let c = px(frame, (x, y));
            let inside = ellipse.holds(f64::from(x) + 0.5, f64::from(y) + 0.5, 0.9);
            let outside = !ellipse.holds(f64::from(x) + 0.5, f64::from(y) + 0.5, 1.1);
            if red(c) && inside {
                red_in_front += 1;
            }
            if red(c) && outside {
                red_beside += 1;
            }
            if inside {
                assert!(green(c), "({x}, {y}) inside the person is {c:?}");
            }
        }
    }
    assert_eq!(red_in_front, 0, "the title is drawn over the person");
    assert!(
        red_beside > 50,
        "only {red_beside} red pixels beside the person"
    );
    // Above the head, the letters' upper part is not covered.
    let above = (head_top - 4.0) as u32;
    let row_red = ((x0.ceil() as u32)..(x1.floor() as u32))
        .filter(|&x| red(px(frame, (x, above))))
        .count();
    assert!(row_red > 0, "no title above the head at row {above}");
}

struct Ellipse {
    cx: f64,
    cy: f64,
    rx: f64,
    ry: f64,
}

impl Ellipse {
    /// Whether (x, y) lies inside the ellipse grown by `k`.
    fn holds(&self, x: f64, y: f64, k: f64) -> bool {
        ((x - self.cx) / (k * self.rx)).powi(2) + ((y - self.cy) / (k * self.ry)).powi(2) <= 1.0
    }
}

fn plain(path: &Path, visible: f64, joint: Joint) -> Segment {
    Segment {
        path: path.to_path_buf(),
        visible,
        extra: 0.0,
        joint,
        focus: None,
        foreground: None,
    }
}

fn render(t: &Timeline, engine_dir: &Path, work: &Path, name: &str) -> PathBuf {
    let out = work.join(format!("{name}.mp4"));
    compose::render(t, engine_dir, work, &out, RENDER_DEADLINE)
        .unwrap_or_else(|e| panic!("render {name}: {e}"));
    out
}

/// `secs` of the lavfi `source` at the frame's size, as the CLI prepares
/// segments for the engine (ProRes 4:2:2 10-bit, BT.709).
fn segment(ffmpeg: &Path, dir: &Path, name: &str, source: &str, secs: f64) -> PathBuf {
    let source = if source.starts_with("color=") {
        format!("{source}:s={W}x{H}:r={FPS}:d={secs}")
    } else {
        source.to_string()
    };
    let out = dir.join(format!("{name}.mov"));
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-v", "error", "-y", "-f", "lavfi", "-i", &source])
        .args(["-t", &secs.to_string()])
        .args([
            "-c:v",
            "prores_ks",
            "-profile:v",
            "3",
            "-pix_fmt",
            "yuv422p10le",
        ])
        .args([
            "-color_primaries",
            "bt709",
            "-color_trc",
            "bt709",
            "-colorspace",
            "bt709",
        ])
        .arg("-an")
        .arg(&out);
    subprocess::run(&mut cmd, &out, TOOL_DEADLINE).unwrap_or_else(|e| panic!("{e}"));
    out
}

/// A 2 s cutout as the CLI encodes one (VP9 with alpha, BT.709): a solid
/// green `e`, opaque from `from` seconds on and transparent before, as a
/// freeze-title's cutout is blank before its freeze.
fn person(ffmpeg: &Path, dir: &Path, e: &Ellipse, from: f64) -> PathBuf {
    let out = dir.join("seg_001-fg.webm");
    let alpha = format!(
        "if(gte(T,{from})*lte(pow((X+0.5-{cx})/{rx},2)+pow((Y+0.5-{cy})/{ry},2),1),255,0)",
        cx = e.cx,
        cy = e.cy,
        rx = e.rx,
        ry = e.ry
    );
    let source = format!(
        "color=c=0x00ff00:s={W}x{H}:r={FPS}:d=2,format=yuva420p,\
         geq=lum='lum(X,Y)':cb='cb(X,Y)':cr='cr(X,Y)':a='{alpha}'"
    );
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-v", "error", "-y", "-f", "lavfi", "-i", &source])
        .args(["-c:v", "libvpx-vp9", "-pix_fmt", "yuva420p"])
        .args(["-crf", "12", "-b:v", "0", "-auto-alt-ref", "0"])
        .args(["-color_primaries", "bt709", "-color_trc", "bt709"])
        .args(["-colorspace", "bt709", "-color_range", "tv", "-an"])
        .arg(&out);
    subprocess::run(&mut cmd, &out, TOOL_DEADLINE).unwrap_or_else(|e| panic!("{e}"));
    out
}

/// Every frame of `video` as RGB, `W`x`H`.
fn rgb_frames(ffmpeg: &Path, video: &Path) -> Vec<Vec<u8>> {
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-v", "error", "-i"])
        .arg(video)
        .args(["-f", "rawvideo", "-pix_fmt", "rgb24", "-"]);
    let out = subprocess::run(&mut cmd, video, TOOL_DEADLINE).unwrap_or_else(|e| panic!("{e}"));
    let size = (W * H * 3) as usize;
    assert_eq!(
        out.stdout.len() % size,
        0,
        "{} bytes of RGB",
        out.stdout.len()
    );
    out.stdout.chunks(size).map(<[u8]>::to_vec).collect()
}

fn mean(frame: &[u8]) -> f64 {
    frame.iter().map(|&b| f64::from(b)).sum::<f64>() / frame.len() as f64
}

fn px(frame: &[u8], (x, y): (u32, u32)) -> [u8; 3] {
    let at = ((y * W + x) * 3) as usize;
    [frame[at], frame[at + 1], frame[at + 2]]
}

fn green([r, g, b]: [u8; 3]) -> bool {
    g > 150 && r < 110 && b < 110
}

fn red([r, g, b]: [u8; 3]) -> bool {
    r > 150 && g < 110 && b < 110
}

/// The largest channel difference between `a` and `b` over `rows`.
fn max_diff(a: &[u8], b: &[u8], rows: std::ops::Range<u32>) -> u8 {
    let (from, to) = ((rows.start * W * 3) as usize, (rows.end * W * 3) as usize);
    a[from..to]
        .iter()
        .zip(&b[from..to])
        .map(|(x, y)| x.abs_diff(*y))
        .max()
        .unwrap_or(0)
}
