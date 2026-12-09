//! A punch-in through the real engine: a three-slot reel of a high-contrast
//! test pattern, rendered without the effect and twice with a punch-in over
//! slot 2. The frames before its hit match the render without it to the
//! bit, slot 3 matches it within the encoder's noise, a frame just after the hit is the pattern zoomed
//! about the slot's face, and the two renders are frame-identical.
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
use eidetic_render::compose::{self, Joint, Segment, Timeline};
use eidetic_render::effects::{Effect, EffectKind, EffectUse, shape_split::FACE_Y};
use eidetic_render::engine;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const W: u32 = 360;
const H: u32 = 640;
const FPS: u32 = 30;
const TOOL_DEADLINE: Duration = Duration::from_secs(60);
const RENDER_DEADLINE: Duration = Duration::from_secs(5 * 60);
/// The punch-in's scale and slot 2's face, across its width.
const SCALE: f64 = 1.2;
const FOCUS: f64 = 0.25;
/// The marks' centres (px): white 16 px squares on black, each inside the
/// part of the frame that stays on screen at 1.2x about the origin
/// (x 15-315, y 43-576), one at the origin itself.
const MARKS: [(f64, f64); 6] = [
    (50.0, 100.0),
    (250.0, 100.0),
    (90.0, 256.0),
    (160.0, 380.0),
    (50.0, 500.0),
    (250.0, 500.0),
];
const MARK: f64 = 16.0;

fn required() -> bool {
    std::env::var("EIDETIC_REQUIRE_ENGINE").is_ok_and(|v| v == "1")
}

/// Fail under `EIDETIC_REQUIRE_ENGINE=1`, otherwise say why nothing ran.
fn skip(reason: &str) {
    assert!(!required(), "EIDETIC_REQUIRE_ENGINE=1, but {reason}");
    eprintln!("skipping: {reason}");
}

#[test]
fn a_punch_in_zooms_slot_two_about_its_face_and_leaves_every_other_frame_alone() {
    let reuse = std::env::var_os("EIDETIC_TEST_ENGINE_DIR").map(PathBuf::from);
    if reuse.is_none() && !required() {
        eprintln!(
            "skipping: set EIDETIC_REQUIRE_ENGINE=1 to install HyperFrames (~400 MB) into a \
             temp dir and render, or EIDETIC_TEST_ENGINE_DIR to reuse an install"
        );
        return;
    }
    if let Err(e) = engine::check_toolchain() {
        return skip(&e.to_string());
    }
    let Some(ffmpeg) = video::ffmpeg() else {
        return skip("ffmpeg not found (set EIDETIC_FFMPEG_PATH)");
    };
    // Not the system temp dir: HyperFrames refuses a cache dir below a
    // directory other accounts can write to.
    let scratch = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let engine_dir = match reuse {
        Some(dir) => dir,
        None => {
            let dir = scratch.path().join("engine");
            engine::install(&dir).unwrap_or_else(|e| panic!("install: {e}"));
            dir
        }
    };

    // Slots of 1, 2 and 1 s joined by cuts, a beat every 0.5 s. A punch on
    // every 2nd beat over slot 2 (reel 1-3 s) has one hit, at 2 s: it snaps
    // in over 0.08 s and holds to the slot's end.
    let segments: Vec<Segment> = [1.0, 2.0, 1.0]
        .iter()
        .enumerate()
        .map(|(i, &secs)| Segment {
            path: pattern(ffmpeg, scratch.path(), i, secs),
            visible: secs,
            extra: 0.0,
            joint: Joint::Cut,
            focus: (i == 1).then_some(FOCUS),
            foreground: None,
        })
        .collect();
    let plain = Timeline {
        width: W,
        height: H,
        fps: FPS,
        segments,
        effects: vec![],
        fade_out: 0.0,
        beats: Some((0..=8).map(|i| f64::from(i) * 0.5).collect()),
    };
    let punched = Timeline {
        effects: vec![EffectUse {
            effect: Effect::new(
                EffectKind::PunchIn,
                serde_json::json!({"style": "punch", "scale": SCALE, "every": 2}),
            )
            .unwrap(),
            first: 2,
            last: 2,
            seed: 0,
        }],
        ..plain.clone()
    };
    let render = |t: &Timeline, name: &str| -> PathBuf {
        let out = scratch.path().join(format!("{name}.mp4"));
        compose::render(t, &engine_dir, scratch.path(), &out, RENDER_DEADLINE)
            .unwrap_or_else(|e| panic!("render {name}: {e}"));
        out
    };
    let plain_out = render(&plain, "plain");
    let without = framemd5(ffmpeg, &plain_out);
    let first = render(&punched, "punched-1");
    let with = framemd5(ffmpeg, &first);
    assert_eq!(with.len(), 4 * FPS as usize, "{with:?}");
    assert_eq!(
        with,
        framemd5(ffmpeg, &render(&punched, "punched-2")),
        "two renders of the same punch-in differ"
    );
    // Slot 1 and slot 2 before its hit (frame 60 is the hit's instant, still
    // 1x): the footage as it plays without the effect, to the bit.
    for n in 0..60 {
        assert_eq!(
            md5(&with[n]),
            md5(&without[n]),
            "frame {n} differs from the render without the effect"
        );
    }
    // Slot 3 is the same picture too, but not the same bits: the encoder
    // codes it after a different slot 2, so it may land a level or two off.
    let (plain_gray, punched_gray) = (gray_frames(ffmpeg, &plain_out), gray_frames(ffmpeg, &first));
    for n in 90..with.len() {
        let off = plain_gray[n]
            .iter()
            .zip(&punched_gray[n])
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap_or(0);
        assert!(
            off <= 4,
            "frame {n} is {off} levels off the render without the effect"
        );
    }
    // 0.1 s after the hit, past its 0.08 s snap: every mark has moved
    // outward from the origin by the scale.
    let (ox, oy) = (FOCUS * f64::from(W), FACE_Y / 100.0 * f64::from(H));
    let frame = &punched_gray[63];
    for (x, y) in MARKS {
        let want = (ox + SCALE * (x - ox), oy + SCALE * (y - oy));
        let got = centroid(frame, want, MARK)
            .unwrap_or_else(|| panic!("no mark near {want:?} (was at {x}, {y})"));
        assert!(
            (got.0 - want.0).abs() <= 2.0 && (got.1 - want.1).abs() <= 2.0,
            "the mark at ({x}, {y}) is at {got:?}; zoomed {SCALE}x about ({ox}, {oy}) it \
             belongs at {want:?}"
        );
    }
}

/// Segment `i`: `secs` of the marks on black, as the CLI prepares segments
/// for the engine (ProRes 4:2:2 10-bit, BT.709).
fn pattern(ffmpeg: &Path, dir: &Path, i: usize, secs: f64) -> PathBuf {
    let boxes: String = MARKS
        .iter()
        .map(|&(x, y)| {
            format!(
                ",drawbox=x={}:y={}:w={MARK}:h={MARK}:color=white:t=fill",
                x - MARK / 2.0,
                y - MARK / 2.0
            )
        })
        .collect();
    let source = format!("color=c=black:s={W}x{H}:r={FPS}:d={secs}{boxes}");
    let out = dir.join(format!("seg_{i:03}.mov"));
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-v", "error", "-y", "-f", "lavfi", "-i", &source])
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

/// Per-frame hashes of the decoded video, without the header comments.
fn framemd5(ffmpeg: &Path, video: &Path) -> Vec<String> {
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-v", "error", "-i"])
        .arg(video)
        .args(["-map", "0:v", "-f", "framemd5", "-"]);
    let out = subprocess::run(&mut cmd, video, TOOL_DEADLINE).unwrap_or_else(|e| panic!("{e}"));
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| !l.starts_with('#'))
        .map(str::to_string)
        .collect()
}

/// The hash at the end of a framemd5 line.
fn md5(line: &str) -> &str {
    line.rsplit(',').next().unwrap_or(line).trim()
}

/// Every frame of `video` as 8-bit gray, `W`x`H`.
fn gray_frames(ffmpeg: &Path, video: &Path) -> Vec<Vec<u8>> {
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-v", "error", "-i"])
        .arg(video)
        .args(["-f", "rawvideo", "-pix_fmt", "gray", "-"]);
    let out = subprocess::run(&mut cmd, video, TOOL_DEADLINE).unwrap_or_else(|e| panic!("{e}"));
    let size = (W * H) as usize;
    assert_eq!(
        out.stdout.len() % size,
        0,
        "{} bytes of gray",
        out.stdout.len()
    );
    out.stdout.chunks(size).map(<[u8]>::to_vec).collect()
}

/// The centroid of the bright pixels within `reach` px of `near`, if any.
fn centroid(frame: &[u8], near: (f64, f64), reach: f64) -> Option<(f64, f64)> {
    let (mut sx, mut sy, mut n) = (0.0, 0.0, 0.0);
    let x0 = (near.0 - reach).max(0.0) as u32;
    let y0 = (near.1 - reach).max(0.0) as u32;
    let x1 = ((near.0 + reach) as u32).min(W - 1);
    let y1 = ((near.1 + reach) as u32).min(H - 1);
    for y in y0..=y1 {
        for x in x0..=x1 {
            if frame[(y * W + x) as usize] > 128 {
                sx += f64::from(x) + 0.5;
                sy += f64::from(y) + 0.5;
                n += 1.0;
            }
        }
    }
    (n > 0.0).then(|| (sx / n, sy / n))
}
