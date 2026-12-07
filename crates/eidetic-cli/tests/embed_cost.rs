//! What the embed pass costs per video at the sparse sampling the faces pass
//! keeps (the embed pass's sampling before ADR-0011's 2026-12 update) and at
//! the embed pass's dense sampling, and what the denser frames do to search
//! scores and orientation verdicts. Run by hand, in release:
//!
//! ```text
//! cargo test -p eidetic-cli --release --test embed_cost -- --ignored --nocapture
//! ```
//!
//! It generates synthetic clips and photos with ffmpeg under Cargo's
//! `CARGO_TARGET_TMPDIR`, and does for each sampled frame what `eidetic
//! embed`'s worker does: decode the frame, decode its motion companion,
//! embed it and score its orientation (three more vision passes). It uses
//! SigLIP 2 base on the CPU and skips, without downloading anything, when
//! that model is not cached.

use eidetic_ingest::video;
use eidetic_ml::SiglipEmbedder;
use eidetic_ml::orientation::SidewaysScores;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// Run ffmpeg with `args`, whose last one is the output path. It writes to a
/// temporary name beside it and renames on success, so an interrupted run
/// never leaves a truncated file that a later run would reuse.
fn ffmpeg(bin: &Path, args: &[&str]) {
    let (out_path, inputs) = args.split_last().expect("an output path");
    let out_path = Path::new(out_path);
    let ext = out_path
        .extension()
        .expect("an extension")
        .to_string_lossy();
    let part = out_path.with_extension(format!("part.{ext}"));
    let out = Command::new(bin)
        .args(["-y", "-v", "error"])
        .args(inputs)
        .arg(&part)
        .output()
        .expect("run ffmpeg");
    assert!(
        out.status.success(),
        "ffmpeg {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    std::fs::rename(&part, out_path).expect("publish");
}

/// The cached SigLIP 2 base model directory, or None (with the reason).
fn base_model() -> Result<PathBuf, String> {
    let models = eidetic_core::Config::from_env()
        .map_err(|e| format!("no models cache: {e}"))?
        .paths
        .models_cache;
    let snapshot = models
        .join("models--onnx-community--siglip2-base-patch16-256-ONNX/snapshots")
        .join("d1114256522a37ffa257a0a58017348ab0058db2");
    for file in [
        "onnx/vision_model.onnx",
        "onnx/text_model.onnx",
        "tokenizer.json",
    ] {
        if !snapshot.join(file).is_file() {
            return Err(format!(
                "SigLIP 2 base is not cached in {}",
                models.display()
            ));
        }
    }
    Ok(models)
}

/// The clips: two four-minute single shots (one with a fractal fading in and
/// out around 150 s), a minute of what phones record (4K60 10-bit HEVC
/// tagged HLG, a keyframe a second, which every frame read tone-maps to
/// SDR) and the short lengths phone libraries are full of.
fn make_clips(bin: &Path, dir: &Path) -> Vec<PathBuf> {
    let clip = |name: &str| dir.join(name);
    let plain = clip("plain240.mp4");
    if !plain.is_file() {
        ffmpeg(
            bin,
            &[
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=1920x1080:rate=30",
                "-t",
                "240",
                "-pix_fmt",
                "yuv420p",
                "-c:v",
                "libx264",
                "-preset",
                "veryfast",
                plain.to_str().unwrap(),
            ],
        );
    }
    let inset = clip("inset.png");
    if !inset.is_file() {
        ffmpeg(
            bin,
            &[
                "-f",
                "lavfi",
                "-i",
                "mandelbrot=size=960x540:start_x=-0.743:start_y=0.131:start_scale=0.4",
                "-frames:v",
                "1",
                inset.to_str().unwrap(),
            ],
        );
    }
    let needle = clip("needle-still240.mp4");
    if !needle.is_file() {
        // A still fractal inset fades in and out over 1.5 s around 150 s, so
        // no scene cut is detected: the clip stays one continuous shot, like
        // a phone video.
        ffmpeg(
            bin,
            &[
                "-f",
                "lavfi",
                "-i",
                "cellauto=size=1280x720:rate=30:rule=110",
                "-loop",
                "1",
                "-framerate",
                "30",
                "-i",
                inset.to_str().unwrap(),
                "-filter_complex",
                "[1:v]format=yuva420p,fade=in:st=146:d=1.5:alpha=1,\
                 fade=out:st=152.5:d=1.5:alpha=1[f];[0:v][f]overlay=160:90",
                "-t",
                "240",
                "-pix_fmt",
                "yuv420p",
                "-c:v",
                "libx264",
                "-preset",
                "veryfast",
                needle.to_str().unwrap(),
            ],
        );
    }
    let hlg = clip("hlg4k60.mp4");
    if !hlg.is_file() {
        ffmpeg(
            bin,
            &[
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=3840x2160:rate=60",
                "-t",
                "60",
                "-pix_fmt",
                "yuv420p10le",
                "-c:v",
                "libx265",
                "-preset",
                "ultrafast",
                "-x265-params",
                "keyint=60:log-level=error",
                "-color_primaries",
                "bt2020",
                "-color_trc",
                "arib-std-b67",
                "-colorspace",
                "bt2020nc",
                "-tag:v",
                "hvc1",
                hlg.to_str().unwrap(),
            ],
        );
    }
    let mut clips = vec![plain, needle, hlg];
    for (secs, src) in [
        (4, "testsrc2=size=1280x720:rate=30"),
        (10, "life=size=1280x720:rate=30:mold=10"),
        (30, "testsrc2=size=1280x720:rate=30"),
        (60, "cellauto=size=1280x720:rate=30"),
    ] {
        let path = clip(&format!("short{secs}.mp4"));
        if !path.is_file() {
            ffmpeg(
                bin,
                &[
                    "-f",
                    "lavfi",
                    "-i",
                    src,
                    "-t",
                    &secs.to_string(),
                    "-pix_fmt",
                    "yuv420p",
                    "-c:v",
                    "libx264",
                    "-preset",
                    "veryfast",
                    path.to_str().unwrap(),
                ],
            );
        }
        clips.push(path);
    }
    clips
}

/// Photos each query below is aimed at.
fn make_photos(bin: &Path, dir: &Path) -> Vec<(String, PathBuf)> {
    [
        ("fractal", "mandelbrot=size=1280x720"),
        ("bars", "smptehdbars=size=1280x720"),
        ("pattern", "testsrc2=size=1280x720"),
        ("red", "color=c=red:size=1280x720"),
        ("cells", "cellauto=size=1280x720:rule=110"),
    ]
    .into_iter()
    .map(|(name, src)| {
        let path = dir.join(format!("{name}.jpg"));
        if !path.is_file() {
            ffmpeg(
                bin,
                &[
                    "-f",
                    "lavfi",
                    "-i",
                    src,
                    "-frames:v",
                    "1",
                    path.to_str().unwrap(),
                ],
            );
        }
        (name.to_string(), path)
    })
    .collect()
}

/// One sampled frame as `eidetic embed` stores it.
struct Frame {
    ts: f64,
    vector: Vec<f32>,
    sideways: Option<SidewaysScores>,
}

/// The embed worker's per-frame work over `timestamps`, timing decoding
/// (frame plus motion companion) apart from inference.
fn embed_frames(
    e: &mut SiglipEmbedder,
    path: &Path,
    timestamps: &[f64],
    duration: Option<f64>,
) -> (Vec<Frame>, Duration, Duration) {
    let sdr = video::sdr_filter(path);
    let (mut decode, mut model) = (Duration::ZERO, Duration::ZERO);
    let mut frames = Vec::new();
    for &ts in timestamps {
        let t = Instant::now();
        let Ok(Some(img)) = video::extract_frame(path, ts, sdr) else {
            continue;
        };
        let _motion = eidetic_ingest::motion::motion_at(path, &img, ts, duration, sdr);
        decode += t.elapsed();
        let t = Instant::now();
        let vector = e.embed_image(&img).expect("embed");
        let sideways = e.sideways_scores(&img, &vector).expect("sideways");
        model += t.elapsed();
        frames.push(Frame {
            ts,
            vector,
            sideways,
        });
    }
    (frames, decode, model)
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// The best frame's score and timestamp against `q`.
fn best(frames: &[Frame], q: &[f32]) -> (f32, f64) {
    frames
        .iter()
        .map(|f| (dot(&f.vector, q), f.ts))
        .max_by(|a, b| a.0.total_cmp(&b.0))
        .expect("frames")
}

/// The standard deviation of score differences between neighbouring frames:
/// how much a frame's score moves by chance from one sample to the next.
fn neighbour_noise(frames: &[Frame], q: &[f32]) -> f32 {
    let d: Vec<f32> = frames
        .windows(2)
        .map(|w| dot(&w[1].vector, q) - dot(&w[0].vector, q))
        .collect();
    if d.is_empty() {
        return 0.0;
    }
    let mean = d.iter().sum::<f32>() / d.len() as f32;
    (d.iter().map(|x| (x - mean).powi(2)).sum::<f32>() / d.len() as f32).sqrt()
}

#[test]
#[ignore = "generates minutes of video and runs the model; run by hand in release"]
fn embed_cost_and_score_effects_of_dense_sampling() {
    let Some(bin) = video::ffmpeg() else {
        eprintln!("skipping: ffmpeg is not installed");
        return;
    };
    let models = match base_model() {
        Ok(m) => m,
        Err(why) => {
            eprintln!("skipping: {why}");
            return;
        }
    };
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("embed-cost");
    std::fs::create_dir_all(&dir).expect("bench dir");
    let clips = make_clips(bin, &dir);
    let photos = make_photos(bin, &dir);

    // SAFETY: set before anything reads the environment on another thread.
    unsafe { std::env::set_var("EIDETIC_MODEL", "base") };
    let mut e = SiglipEmbedder::load(&models).expect("load SigLIP 2 base");
    // Warm-up: the first pass pays session start-up, and the first
    // orientation score embeds its prompts.
    let warm = eidetic_ml::image_io::load_oriented_image(&photos[0].1).expect("photo");
    let v = e.embed_image(&warm).expect("embed");
    e.sideways_scores(&warm, &v).expect("sideways");

    println!("model {}, CPU", e.model_id());
    println!(
        "{:<15} {:>6} {:>7} | {:>6} {:>8} {:>8} {:>8} | {:>6} {:>8} {:>8} {:>8}",
        "clip",
        "dur s",
        "scenes",
        "old n",
        "decode",
        "model",
        "total",
        "new n",
        "decode",
        "model",
        "total"
    );
    let mut sets = Vec::new();
    for path in &clips {
        let duration = video::probe(path)
            .expect("probe")
            .and_then(|p| p.duration_secs);
        let t = Instant::now();
        let scenes = video::detect_scenes(path)
            .expect("scenes")
            .unwrap_or_default();
        let scene_secs = t.elapsed().as_secs_f64();
        let old_ts = video::face_sample_timestamps(duration, &scenes);
        let new_ts = video::embed_sample_timestamps(duration, &scenes);
        let (old, od, om) = embed_frames(&mut e, path, &old_ts, duration);
        let (new, nd, nm) = embed_frames(&mut e, path, &new_ts, duration);
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        println!(
            "{:<15} {:>6.1} {:>7} | {:>6} {:>7.1}s {:>7.1}s {:>7.1}s | {:>6} {:>7.1}s {:>7.1}s {:>7.1}s",
            name,
            duration.unwrap_or(0.0),
            format!("{} {scene_secs:.0}s", scenes.len()),
            old.len(),
            od.as_secs_f64(),
            om.as_secs_f64(),
            (od + om).as_secs_f64() + scene_secs,
            new.len(),
            nd.as_secs_f64(),
            nm.as_secs_f64(),
            (nd + nm).as_secs_f64() + scene_secs,
        );
        sets.push((name, old, new));
    }

    // Orientation: the clip verdict averages its frames' scores.
    let calibration = eidetic_ml::orientation::calibration(e.model_id());
    for (name, old, new) in &sets {
        let mean = |f: &[Frame]| {
            let s: Vec<SidewaysScores> = f.iter().filter_map(|f| f.sideways).collect();
            SidewaysScores::mean(&s)
        };
        let (mo, mn) = (mean(old), mean(new));
        let verdict = |m: Option<SidewaysScores>| {
            m.zip(calibration.as_ref())
                .and_then(|(m, c)| m.verdict(c))
                .map_or("upright".to_string(), |v| format!("{v:?}"))
        };
        println!(
            "orientation {name:<15} old {:?} -> {} | new {:?} -> {}",
            mo.map(|m| m.row()),
            verdict(mo),
            mn.map(|m| m.row()),
            verdict(mn)
        );
    }

    // Fairness: does a dense video now outrank the photo a query is aimed at?
    let photo_vecs: Vec<(String, Vec<f32>)> = photos
        .iter()
        .map(|(name, p)| {
            let img = eidetic_ml::image_io::load_oriented_image(p).expect("photo");
            (name.clone(), e.embed_image(&img).expect("embed"))
        })
        .collect();
    for (query, target) in [
        ("a colourful fractal", "fractal"),
        ("television colour bars", "bars"),
        ("a test pattern", "pattern"),
        ("a solid red image", "red"),
        ("a red sports car", "-"),
    ] {
        let q = e.embed_text(query).expect("text");
        println!("query {query:?} (aimed at the {target} photo)");
        let mut ranked_old: Vec<(String, f32)> = Vec::new();
        let mut ranked_new: Vec<(String, f32)> = Vec::new();
        for (name, v) in &photo_vecs {
            let s = dot(v, &q);
            ranked_old.push((format!("photo:{name}"), s));
            ranked_new.push((format!("photo:{name}"), s));
        }
        for (name, old, new) in &sets {
            let (so, to) = best(old, &q);
            let (sn, tn) = best(new, &q);
            println!(
                "  {name:<15} old best {so:+.4} @{to:6.1}s  new best {sn:+.4} @{tn:6.1}s  \
                 change {:+.4}  neighbour noise {:.4}",
                sn - so,
                neighbour_noise(new, &q)
            );
            ranked_old.push((format!("video:{name}"), so));
            ranked_new.push((format!("video:{name}"), sn));
        }
        for ranked in [&mut ranked_old, &mut ranked_new] {
            ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
        }
        let names = |r: &[(String, f32)]| {
            r.iter()
                .take(4)
                .map(|(n, s)| format!("{n} {s:+.4}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        println!("  top old: {}", names(&ranked_old));
        println!("  top new: {}", names(&ranked_new));
        // Every video the dense frames lifted above the photo the query
        // is aimed at, with the margin.
        let target_name = format!("photo:{target}");
        if let Some((_, t)) = ranked_new.iter().find(|(n, _)| *n == target_name) {
            let rank = |r: &[(String, f32)]| r.iter().position(|(n, _)| *n == target_name);
            println!(
                "  target {target_name} {t:+.4}: rank {:?} -> {:?}",
                rank(&ranked_old).map(|i| i + 1),
                rank(&ranked_new).map(|i| i + 1)
            );
            for (name, sn) in ranked_new
                .iter()
                .filter(|(n, s)| n.starts_with("video:") && s > t)
            {
                let so = ranked_old
                    .iter()
                    .find(|(n, _)| n == name)
                    .map_or(f32::MIN, |r| r.1);
                if so <= *t {
                    println!("  overtook the target: {name} {so:+.4} -> {sn:+.4}");
                }
            }
        }
    }
}

/// Per-frame seeking against the least any one-pass extraction could cost:
/// decoding every frame of the clip once, with no frame selected or written.
#[test]
#[ignore = "generates minutes of video; run by hand in release"]
fn one_pass_decode_against_per_frame_seeking() {
    let Some(bin) = video::ffmpeg() else {
        eprintln!("skipping: ffmpeg is not installed");
        return;
    };
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("embed-cost");
    std::fs::create_dir_all(&dir).expect("bench dir");
    let clips = make_clips(bin, &dir).into_iter().filter(|p| {
        !p.file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("short")
    });
    for path in clips {
        let path = &path;
        let duration = video::probe(path)
            .expect("probe")
            .and_then(|p| p.duration_secs);
        let scenes = video::detect_scenes(path)
            .expect("scenes")
            .unwrap_or_default();
        let ts = video::embed_sample_timestamps(duration, &scenes);
        let sdr = video::sdr_filter(path);
        let t = Instant::now();
        for &at in &ts {
            let img = video::extract_frame(path, at, sdr)
                .expect("frame")
                .expect("ffmpeg");
            let _ = eidetic_ingest::motion::motion_at(path, &img, at, duration, sdr);
        }
        let seeking = t.elapsed().as_secs_f64();
        let t = Instant::now();
        let out = Command::new(bin)
            .args(["-v", "error", "-i"])
            .arg(path)
            .args(["-map", "0:v:0", "-f", "null", "-"])
            .output()
            .expect("run ffmpeg");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let one_pass = t.elapsed().as_secs_f64();

        // A one-pass extraction: the frame at or after each sample and its
        // motion companion, chosen by a select over one decode and piped out
        // as PNG, as extract_frame pipes one.
        let fps = 30.0;
        let mut targets: Vec<f64> = ts.iter().flat_map(|t| [*t, t + 0.2]).collect();
        targets.sort_by(f64::total_cmp);
        // A balanced sum: ffmpeg's expression parser limits nesting depth,
        // which a flat chain of 120 terms exceeds.
        fn balanced(terms: &[String]) -> String {
            match terms {
                [one] => one.clone(),
                _ => {
                    let (a, b) = terms.split_at(terms.len() / 2);
                    format!("({}+{})", balanced(a), balanced(b))
                }
            }
        }
        let terms: Vec<String> = targets
            .iter()
            .map(|t| format!("between(t,{t:.4},{:.4})", t + 1.0 / fps - 1e-4))
            .collect();
        let select = balanced(&terms);
        // Only the selected frames are tone-mapped, as extract_frame does.
        let filter = match sdr {
            Some(sdr) => format!("select='{select}',{sdr}"),
            None => format!("select='{select}'"),
        };
        let t = Instant::now();
        let out = Command::new(bin)
            .args(["-v", "error", "-i"])
            .arg(path)
            .args(["-map", "0:v:0", "-vf", &filter])
            .args([
                "-fps_mode",
                "passthrough",
                "-f",
                "image2pipe",
                "-c:v",
                "png",
                "-",
            ])
            .output()
            .expect("run ffmpeg");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let selected = out
            .stdout
            .windows(8)
            .filter(|w| *w == b"IEND\xaeB`\x82")
            .count();
        let prototype = t.elapsed().as_secs_f64();
        println!(
            "{}: {} frames + companions by seeking {seeking:.1}s; one pass selecting them \
             {prototype:.1}s ({} PNGs, {:.1}x faster); bare full decode {one_pass:.1}s",
            path.file_name().unwrap().to_string_lossy(),
            ts.len(),
            selected,
            seeking / prototype
        );
    }
}
