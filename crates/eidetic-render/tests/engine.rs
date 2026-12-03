//! The real engine end to end: install into a temp dir, render a fixture
//! composition twice (silent, exact frame count, yuv420p, BT.709, identical
//! frames), then force a timeout and check that nothing it started
//! survives.
//!
//! It downloads about 400 MB, so it runs only when asked:
//!
//! - `EIDETIC_REQUIRE_ENGINE=1` installs into a temp dir under the target
//!   dir and fails, instead of skipping, when Node.js, npm or ffmpeg is
//!   missing.
//! - `EIDETIC_TEST_ENGINE_DIR=<dir>` reuses an engine dir that
//!   `eidetic engine install` (or an earlier run) filled. Use a scratch
//!   install, not the live cache: the timeout phase SIGKILLs any engine
//!   process it finds there.
//!
//! Network off, loopback only (`-r` maps the caller to root inside the
//! namespace; whether HyperFrames and Chrome accept that has not been
//! established):
//!
//! ```text
//! EIDETIC_TEST_ENGINE_DIR=<installed dir> unshare -rn sh -c 'ip link set lo up && \
//!   EIDETIC_REQUIRE_ENGINE=1 cargo test -p eidetic-render --test engine --locked --offline -- --nocapture'
//! ```

use eidetic_ingest::{subprocess, video};
use eidetic_render::Error;
use eidetic_render::engine::{self, EngineState};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const FPS: u32 = 30;
const SECS: u32 = 3;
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

#[test]
fn the_engine_renders_deterministically_and_dies_at_its_deadline() {
    let reuse = std::env::var_os("EIDETIC_TEST_ENGINE_DIR").map(PathBuf::from);
    if reuse.is_none() && !required() {
        eprintln!(
            "skipping: set EIDETIC_REQUIRE_ENGINE=1 to install HyperFrames (~400 MB) into a \
             temp dir and render, or EIDETIC_TEST_ENGINE_DIR to reuse a scratch install"
        );
        return;
    }
    if let Err(e) = engine::check_toolchain() {
        return skip(&e.to_string());
    }
    let (Some(ffmpeg), Some(ffprobe)) = (video::ffmpeg(), video::ffprobe()) else {
        return skip("ffmpeg or ffprobe not found (set EIDETIC_FFMPEG_PATH/EIDETIC_FFPROBE_PATH)");
    };

    // Not the system temp dir: HyperFrames refuses a cache dir below a
    // directory other accounts can write to.
    let scratch = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let engine_dir = match reuse {
        Some(dir) => dir,
        None => {
            let dir = scratch.path().join("engine");
            let installed = engine::install(&dir).unwrap_or_else(|e| panic!("install: {e}"));
            eprintln!(
                "installed hyperframes {} with {}",
                installed.version,
                installed.browser.display()
            );
            dir
        }
    };
    let status = engine::status(&engine_dir);
    assert_eq!(
        status.engine,
        EngineState::Installed {
            version: engine::HYPERFRAMES_VERSION.to_string()
        },
        "{status:?}"
    );
    assert!(matches!(status.browser, Ok(Some(_))), "{status:?}");

    // Determinism: two renders, frame-identical.
    let project = scratch.path().join("project");
    write_fixture(&project, ffmpeg, SECS);
    let renders: Vec<PathBuf> = (1..=2)
        .map(|n| {
            let out = scratch.path().join(format!("render-{n}.mp4"));
            engine::run_render(&engine_dir, &project, &out, RENDER_DEADLINE)
                .unwrap_or_else(|e| panic!("render {n}: {e}"));
            assert_silent_bt709(ffprobe, &out, SECS * FPS);
            out
        })
        .collect();
    assert_eq!(
        framemd5(ffmpeg, &renders[0]),
        framemd5(ffmpeg, &renders[1]),
        "two renders of the same composition differ"
    );

    forced_timeout(&engine_dir, scratch.path(), ffmpeg);
}

/// A long composition under a short deadline: the run must time out, and no
/// process from it (Chrome, ffmpeg, node) may outlive the error.
fn forced_timeout(engine_dir: &Path, scratch: &Path, ffmpeg: &Path) {
    let project = scratch.join("long");
    write_fixture(&project, ffmpeg, 120);
    let tmp_before = run_dirs(engine_dir);
    #[cfg(target_os = "linux")]
    let watch = procs::Watch::start(engine_dir, &project);

    let err = engine::run_render(
        engine_dir,
        &project,
        &project.join("out.mp4"),
        Duration::from_secs(10),
    )
    .unwrap_err();
    assert!(
        matches!(
            err,
            Error::Subprocess(eidetic_ingest::Error::SubprocessTimeout { .. })
        ),
        "expected a timeout, got {err}"
    );

    #[cfg(target_os = "linux")]
    watch.assert_all_gone();
    let left: Vec<_> = run_dirs(engine_dir)
        .into_iter()
        .filter(|d| !tmp_before.contains(d))
        .collect();
    assert!(left.is_empty(), "per-run temp dirs left behind: {left:?}");
}

/// The `run-*` dirs in `<engine>/tmp`.
fn run_dirs(engine_dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(engine_dir.join("tmp"))
        .map(|dir| {
            dir.filter_map(|e| Some(e.ok()?.path()))
                .filter(|p| {
                    p.file_name()
                        .is_some_and(|n| n.to_string_lossy().starts_with("run-"))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The seek-driven spike composition at 360x640: two ProRes clips (the
/// second from 1 s) and a polygon clip-path opening, every frame a pure
/// function of t. No GSAP timeline, no text, no audio.
fn write_fixture(project: &Path, ffmpeg: &Path, secs: u32) {
    let assets = project.join("assets");
    std::fs::create_dir_all(&assets).unwrap();
    for (name, source) in [
        (
            "a.mov",
            format!("testsrc2=size=360x640:rate={FPS}:duration=3"),
        ),
        (
            "b.mov",
            format!("smptehdbars=size=360x640:rate={FPS}:duration=2"),
        ),
    ] {
        let out = assets.join(name);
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
    }
    let html = r#"<!doctype html>
<html><head><meta charset="utf-8">
<style>html,body{margin:0;background:#000}#root{width:360px;height:640px;position:relative;overflow:hidden;background:#000}
.panel{position:absolute;inset:0}.panel video{position:absolute;inset:0;width:360px;height:640px;object-fit:cover}</style></head>
<body>
<div id="root" data-composition-id="root" data-start="0" data-duration="SECS" data-width="360" data-height="640" data-fps="30" data-no-timeline>
  <div id="p0" class="panel"><video id="v0" class="clip" src="assets/a.mov" muted playsinline data-start="0" data-duration="3" data-track-index="0"></video></div>
  <div id="p1" class="panel" style="z-index:2;clip-path:polygon(50% 50%,50% 50%,50% 50%,50% 50%)"><video id="v1" class="clip" src="assets/b.mov" muted playsinline data-start="1" data-duration="2" data-track-index="0"></video></div>
  <script>
    const expoOut = x => x >= 1 ? 1 : 1 - Math.pow(2, -10 * x);
    const prog = (t, at, d) => Math.min(1, Math.max(0, (t - at) / d));
    const lerp = (a, b, p) => a + (b - a) * p;
    const poly = (A, B, p) => 'polygon(' + A.map((q, i) => `${lerp(q[0], B[i][0], p)}% ${lerp(q[1], B[i][1], p)}%`).join(', ') + ')';
    const C = [50, 50], FROM = [C, C, C, C], TO = [[0, 0], [100, 0], C, C];
    const p1 = document.getElementById('p1');
    function renderAt(t) {
      p1.style.clipPath = poly(FROM, TO, expoOut(prog(t, 1.0, 0.32)));
    }
    window.addEventListener('hf-seek', e => renderAt(e.detail.time));
    renderAt(0);
  </script>
</div></body></html>
"#
    .replace("SECS", &secs.to_string());
    std::fs::write(project.join("index.html"), html).unwrap();
}

/// One video stream and nothing else, `frames` frames, yuv420p, BT.709.
fn assert_silent_bt709(ffprobe: &Path, out: &Path, frames: u32) {
    let mut cmd = Command::new(ffprobe);
    cmd.args(["-v", "error", "-count_frames", "-show_entries"])
        .arg("stream=codec_type,nb_read_frames,pix_fmt,color_primaries,color_transfer,color_space")
        .args(["-of", "json"])
        .arg(out);
    let probed = subprocess::run(&mut cmd, out, TOOL_DEADLINE).unwrap_or_else(|e| panic!("{e}"));
    let json: serde_json::Value = serde_json::from_slice(&probed.stdout).unwrap();
    let streams = json["streams"].as_array().unwrap();
    assert_eq!(streams.len(), 1, "exactly one (video) stream: {json}");
    let s = &streams[0];
    assert_eq!(s["codec_type"], "video", "{json}");
    assert_eq!(s["nb_read_frames"], frames.to_string(), "{json}");
    assert_eq!(s["pix_fmt"], "yuv420p", "{json}");
    for key in ["color_primaries", "color_transfer", "color_space"] {
        assert_eq!(s[key], "bt709", "{key}: {json}");
    }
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

/// Which engine processes ran during a run, and whether any outlived it.
#[cfg(target_os = "linux")]
mod procs {
    use std::collections::{BTreeMap, HashSet};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    #[derive(Debug, Clone)]
    pub struct Proc {
        exe: Option<PathBuf>,
        argv0: PathBuf,
        cmdline: String,
    }

    impl Proc {
        /// The downloaded browser: its executable (unreadable for a
        /// sandboxed child) or its argv[0] is a `chrome*` file under the
        /// engine dir.
        fn is_chrome(&self, engine_dir: &Path) -> bool {
            self.exe.iter().chain([&self.argv0]).any(|p| {
                p.starts_with(engine_dir)
                    && p.file_name()
                        .is_some_and(|n| n.to_string_lossy().contains("chrome"))
            })
        }
    }

    fn running(pid: u32) -> bool {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => !stat
                .rsplit_once(')')
                .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z')),
            Err(_) => false,
        }
    }

    /// Running processes other than this one that belong to the engine dir
    /// or the project: by executable or by any argument naming either.
    fn engine_procs(engine_dir: &Path, project: &Path) -> BTreeMap<u32, Proc> {
        let me = std::process::id();
        let (engine, project) = (engine_dir.to_string_lossy(), project.to_string_lossy());
        let Ok(dir) = std::fs::read_dir("/proc") else {
            return BTreeMap::new();
        };
        dir.filter_map(|e| e.ok()?.file_name().to_str()?.parse::<u32>().ok())
            .filter(|&pid| pid != me && running(pid))
            .filter_map(|pid| {
                let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok();
                let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
                let raw = String::from_utf8_lossy(&raw);
                let argv0 = PathBuf::from(raw.split('\0').next().unwrap_or_default());
                let cmdline = raw.replace('\0', " ");
                let ours = exe.as_ref().is_some_and(|e| e.starts_with(engine_dir))
                    || cmdline.contains(engine.as_ref())
                    || cmdline.contains(project.as_ref());
                ours.then_some((
                    pid,
                    Proc {
                        exe,
                        argv0,
                        cmdline,
                    },
                ))
            })
            .collect()
    }

    pub struct Watch {
        engine_dir: PathBuf,
        project: PathBuf,
        before: HashSet<u32>,
        stop: Arc<AtomicBool>,
        seen: JoinHandle<BTreeMap<u32, Proc>>,
    }

    impl Watch {
        /// Poll every 100 ms for engine processes, ignoring those already
        /// running (a reused engine dir may have its own).
        pub fn start(engine_dir: &Path, project: &Path) -> Self {
            let before: HashSet<u32> = engine_procs(engine_dir, project).into_keys().collect();
            let stop = Arc::new(AtomicBool::new(false));
            let seen = {
                let (engine_dir, project) = (engine_dir.to_path_buf(), project.to_path_buf());
                let (stop, before) = (stop.clone(), before.clone());
                thread::spawn(move || {
                    let mut seen = BTreeMap::new();
                    while !stop.load(Ordering::Relaxed) {
                        for (pid, p) in engine_procs(&engine_dir, &project) {
                            if !before.contains(&pid) {
                                seen.entry(pid).or_insert(p);
                            }
                        }
                        thread::sleep(Duration::from_millis(100));
                    }
                    seen
                })
            };
            Self {
                engine_dir: engine_dir.to_path_buf(),
                project: project.to_path_buf(),
                before,
                stop,
                seen,
            }
        }

        /// Chrome must have run (or the timeout proves nothing), and within
        /// 5 s nothing the run started may still be running.
        pub fn assert_all_gone(self) {
            self.stop.store(true, Ordering::Relaxed);
            let seen = self.seen.join().unwrap();
            let chrome = seen
                .values()
                .filter(|p| p.is_chrome(&self.engine_dir))
                .count();
            let others: Vec<_> = seen
                .values()
                .filter(|p| !p.is_chrome(&self.engine_dir))
                .map(|p| p.argv0.display().to_string())
                .collect();
            eprintln!("during the forced timeout: {chrome} Chrome process(es), others: {others:?}");
            assert!(
                chrome > 0,
                "Chrome never started; the timeout check proves nothing"
            );

            let start = Instant::now();
            let survivors = loop {
                let mut left = engine_procs(&self.engine_dir, &self.project);
                left.retain(|pid, _| !self.before.contains(pid));
                for &pid in seen.keys() {
                    if running(pid) && !left.contains_key(&pid) {
                        left.insert(pid, seen[&pid].clone());
                    }
                }
                if left.is_empty() || start.elapsed() > Duration::from_secs(5) {
                    break left;
                }
                thread::sleep(Duration::from_millis(100));
            };
            for &pid in survivors.keys() {
                // SAFETY: no pointers; ESRCH is ignored.
                unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
            }
            let listed: Vec<_> = survivors
                .iter()
                .map(|(pid, p)| format!("{pid} exe={:?} cmdline={}", p.exe, p.cmdline))
                .collect();
            assert!(
                survivors.is_empty(),
                "outlived the timeout:\n{}",
                listed.join("\n")
            );
        }
    }
}
