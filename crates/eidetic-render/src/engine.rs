//! The HyperFrames engine (ADR-0015): installed on demand from an embedded
//! lockfile into `<cache_dir>/engine/hyperframes-<version>/`, and run with
//! telemetry, update checks and on-demand installs off, its cache, config
//! and temp files inside the engine dir, Eidetic's ffmpeg, and every process
//! in its own process group under a deadline.

use crate::{Error, Result};
use eidetic_ingest::subprocess::{self, Finished};
use eidetic_ingest::video;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// The HyperFrames release the embedded lockfile pins.
pub const HYPERFRAMES_VERSION: &str = "0.10.9";

/// Oldest Node.js (major, minor) the pinned release supports (its
/// `engines.node`).
pub const MIN_NODE: (u32, u32) = (22, 19);

const PACKAGE_JSON: &str = include_str!("../engine/package.json");
const PACKAGE_LOCK: &str = include_str!("../engine/package-lock.json");

/// The lockfile's `bin.hyperframes`, run as `node <entry>`: the installed
/// CLI itself, never npx, and no shebang or `.cmd` shim in between.
const CLI_ENTRY: &str = "node_modules/hyperframes/bin/hyperframes.mjs";

/// Written last by [`install`]; an interrupted install never has it.
const INSTALLED_MARKER: &str = ".eidetic-installed";

const VERSION_DEADLINE: Duration = Duration::from_secs(30);
const NPM_CI_DEADLINE: Duration = Duration::from_secs(15 * 60);
const BROWSER_DEADLINE: Duration = Duration::from_secs(15 * 60);
const QUERY_DEADLINE: Duration = Duration::from_secs(60);

/// Where the engine lives for a cache dir: `<cache_dir>/engine`.
pub fn engine_dir(cache_dir: &Path) -> PathBuf {
    cache_dir.join("engine")
}

/// A finished [`install`].
#[derive(Debug, Clone)]
pub struct Installed {
    /// What the installed CLI's `--version` printed.
    pub version: String,
    /// The headless Chrome it renders with.
    pub browser: PathBuf,
    /// The package directory, inside the engine dir.
    pub dir: PathBuf,
}

/// What [`status`] found.
#[derive(Debug, Clone)]
pub struct Status {
    /// `node --version`, or `None` when it did not run.
    pub node: Option<String>,
    /// `npm --version`, or `None` when it did not run.
    pub npm: Option<String>,
    /// The package directory the pinned engine lives in, or would.
    pub dir: PathBuf,
    pub engine: EngineState,
    /// The browser `hyperframes browser path` names, if that file exists:
    /// `Ok(None)` also when the engine is not installed or broken, `Err`
    /// when the query itself failed.
    pub browser: std::result::Result<Option<PathBuf>, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineState {
    NotInstalled,
    Installed {
        version: String,
    },
    /// Installed, but it could not be run.
    Broken {
        error: String,
    },
}

/// Check Node.js and npm, then install the pinned engine and its headless
/// Chrome into `engine_dir`. Nothing is written before the toolchain check
/// passes. Re-running is safe: `npm ci` replaces `node_modules`.
pub fn install(engine_dir: &Path) -> Result<Installed> {
    let root = resolve_root(engine_dir)?;
    check_toolchain()?;
    refuse_shared_ancestors(&root)?;
    prepare_dirs(&root)?;

    let pkg = package_dir(&root);
    std::fs::create_dir_all(&pkg).map_err(io_at(&pkg))?;
    let marker = pkg.join(INSTALLED_MARKER);
    match std::fs::remove_file(&marker) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(io_at(&marker)(e)),
        _ => {}
    }
    for (name, contents) in [
        ("package.json", PACKAGE_JSON),
        ("package-lock.json", PACKAGE_LOCK),
    ] {
        let path = pkg.join(name);
        std::fs::write(&path, contents).map_err(io_at(&path))?;
    }

    run_engine(
        &root,
        NPM,
        &["ci", "--ignore-scripts", "--no-audit", "--no-fund"].map(OsString::from),
        &pkg,
        NPM_CI_DEADLINE,
    )?;
    run_cli(&root, &["browser", "ensure"], BROWSER_DEADLINE)?;
    let browser = browser_path(&root)?.ok_or_else(|| Error::Io {
        path: pkg.clone(),
        source: io::Error::new(
            io::ErrorKind::NotFound,
            "`hyperframes browser path` named no existing browser after `browser ensure`",
        ),
    })?;
    let version = cli_version(&root)?;

    std::fs::write(&marker, HYPERFRAMES_VERSION).map_err(io_at(&marker))?;
    Ok(Installed {
        version,
        browser,
        dir: pkg,
    })
}

/// Report the toolchain, the engine and its browser. Never installs
/// anything; unless the pinned engine is installed it runs only the
/// `node`/`npm` version probes and writes nothing.
pub fn status(engine_dir: &Path) -> Status {
    let (node, npm) = probe_toolchain();
    let root = match resolve_root(engine_dir) {
        Ok(root) => root,
        Err(e) => {
            return Status {
                node,
                npm,
                dir: package_dir(engine_dir),
                engine: EngineState::Broken {
                    error: e.to_string(),
                },
                browser: Ok(None),
            };
        }
    };
    let dir = package_dir(&root);
    if !is_installed(&root) {
        return Status {
            node,
            npm,
            dir,
            engine: EngineState::NotInstalled,
            browser: Ok(None),
        };
    }
    let checked = prepare_dirs(&root).and_then(|()| cli_version(&root));
    let (engine, browser) = match checked {
        Ok(version) => (
            EngineState::Installed { version },
            browser_path(&root).map_err(|e| e.to_string()),
        ),
        Err(e) => (
            EngineState::Broken {
                error: e.to_string(),
            },
            Ok(None),
        ),
    };
    Status {
        node,
        npm,
        dir,
        engine,
        browser,
    }
}

/// Render the composition in `project_dir` to `output` (replaced if it
/// exists) with the installed engine, killing it and everything it started
/// when `deadline` passes.
pub fn run_render(
    engine_dir: &Path,
    project_dir: &Path,
    output: &Path,
    deadline: Duration,
) -> Result<()> {
    require_installed(engine_dir)?;
    let root = resolve_root(engine_dir)?;
    prepare_dirs(&root)?;
    let project = std::path::absolute(project_dir).map_err(io_at(project_dir))?;
    let output = std::path::absolute(output).map_err(io_at(output))?;

    // Removed first, so the check below proves this run wrote it.
    match std::fs::remove_file(&output) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(io_at(&output)(e)),
        _ => {}
    }
    let mut args = vec![OsString::from(CLI_ENTRY)];
    args.extend(render_args(&project, &output));
    run_engine(&root, "node", &args, &output, deadline)?;
    if !output.is_file() {
        return Err(Error::Io {
            path: output,
            source: io::Error::new(
                io::ErrorKind::NotFound,
                "hyperframes render exited cleanly but wrote no output",
            ),
        });
    }
    Ok(())
}

/// Fail with [`Error::NotInstalled`] unless the pinned engine is installed
/// in `engine_dir`. Reads a few files; runs nothing and writes nothing.
pub fn require_installed(engine_dir: &Path) -> Result<()> {
    let root = resolve_root(engine_dir)?;
    if !is_installed(&root) {
        return Err(Error::NotInstalled { dir: root });
    }
    Ok(())
}

/// The `hyperframes` arguments for a quiet, deterministic render: software
/// GL (identical frames run to run), no shared extracted-frame cache, and
/// lossless PNG frames from the source footage.
fn render_args(project_dir: &Path, output: &Path) -> Vec<OsString> {
    let mut args = vec![OsString::from("render"), project_dir.into()];
    args.extend(
        [
            "--quality",
            "delivery",
            "--no-browser-gpu",
            "--frames-cache-dir",
            "off",
            "--video-frame-format",
            "png",
            "--quiet",
            "-o",
        ]
        .map(OsString::from),
    );
    args.push(output.into());
    args
}

/// Find Node.js >= [`MIN_NODE`] and npm. Their `--version` runs use the
/// caller's environment: they are probes, not engine runs.
pub fn check_toolchain() -> Result<()> {
    let (node, npm) = probe_toolchain();
    check_versions(node.as_deref(), npm.as_deref())
}

fn probe_toolchain() -> (Option<String>, Option<String>) {
    (probe_version("node"), probe_version(NPM))
}

/// npm's launcher: a batch script on Windows, which `Command` only finds on
/// PATH by its full name (it appends `.exe` to a bare one).
const NPM: &str = if cfg!(windows) { "npm.cmd" } else { "npm" };

/// `<program> --version`, trimmed; `None` when it is absent, fails, times
/// out or prints nothing.
fn probe_version(program: &str) -> Option<String> {
    let mut cmd = Command::new(program);
    cmd.arg("--version")
        .env("npm_config_update_notifier", "false");
    match subprocess::run(&mut cmd, Path::new(program), VERSION_DEADLINE) {
        Ok(out) => {
            let version = String::from_utf8_lossy(&out.stdout).trim().to_string();
            (!version.is_empty()).then_some(version)
        }
        Err(e @ eidetic_ingest::Error::SubprocessTimeout { .. }) => {
            tracing::warn!("treating {program} as absent: {e}");
            None
        }
        Err(_) => None,
    }
}

/// Whether `node --version` output names a Node older than [`MIN_NODE`]
/// (or nothing readable).
pub fn node_too_old(version: &str) -> bool {
    parse_node_version(version).is_none_or(|(major, minor, _)| (major, minor) < MIN_NODE)
}

/// Node is checked first: without it, npm cannot run either.
fn check_versions(node: Option<&str>, npm: Option<&str>) -> Result<()> {
    let node = node.ok_or(Error::NodeMissing)?;
    let (major, minor, _) = parse_node_version(node).ok_or(Error::NodeMissing)?;
    if (major, minor) < MIN_NODE {
        return Err(Error::NodeTooOld {
            found: node.trim().trim_start_matches('v').to_string(),
        });
    }
    if npm.is_none() {
        return Err(Error::NpmMissing);
    }
    Ok(())
}

/// `v22.19.0` → `(22, 19, 0)`. A pre-release or build suffix on the patch
/// number is ignored.
fn parse_node_version(s: &str) -> Option<(u32, u32, u32)> {
    let s = s.trim();
    let mut parts = s.strip_prefix('v').unwrap_or(s).splitn(3, '.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?;
    let digits = patch
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(patch.len());
    Some((major, minor, patch[..digits].parse().ok()?))
}

/// The engine dir made absolute: engine processes run with the package dir
/// as their working directory, so a relative path would point elsewhere.
fn resolve_root(engine_dir: &Path) -> Result<PathBuf> {
    std::path::absolute(engine_dir).map_err(io_at(engine_dir))
}

fn package_dir(root: &Path) -> PathBuf {
    root.join(format!("hyperframes-{HYPERFRAMES_VERSION}"))
}

/// Installed means: [`install`] finished, for this very lockfile.
fn is_installed(root: &Path) -> bool {
    let pkg = package_dir(root);
    pkg.join(INSTALLED_MARKER).is_file()
        && pkg.join(CLI_ENTRY).is_file()
        && std::fs::read_to_string(pkg.join("package-lock.json"))
            .is_ok_and(|lock| lock == PACKAGE_LOCK)
}

/// The engine dir and its cache, config and temp dirs, owner-only on Unix:
/// HyperFrames refuses a cache dir another account could change. An
/// existing looser dir is tightened.
fn prepare_dirs(root: &Path) -> Result<()> {
    for dir in [
        root.to_path_buf(),
        root.join("cache"),
        root.join("config"),
        root.join("tmp"),
    ] {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
            builder.mode(0o700);
            builder.create(&dir).map_err(io_at(&dir))?;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
                .map_err(io_at(&dir))?;
        }
        #[cfg(not(unix))]
        builder.create(&dir).map_err(io_at(&dir))?;
    }
    Ok(())
}

/// Refuse an engine dir below a group- or world-writable directory (the
/// system temp dir, for one) before downloading anything: HyperFrames would
/// refuse to run from it only after the download.
fn refuse_shared_ancestors(root: &Path) -> Result<()> {
    // The real path: a symlinked ~/.cache into /tmp must not look private.
    // Taken from the deepest part of `root` that exists; `root` itself is
    // the engine's own dir and not checked.
    #[cfg(unix)]
    {
        let real: Vec<PathBuf> = match root
            .ancestors()
            .find_map(|a| std::fs::canonicalize(a).ok().map(|real| (a == root, real)))
        {
            Some((is_root, real)) => real
                .ancestors()
                .skip(usize::from(is_root))
                .map(Path::to_path_buf)
                .collect(),
            None => root.ancestors().skip(1).map(Path::to_path_buf).collect(),
        };
        for dir in &real {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(meta) = std::fs::metadata(dir)
                && meta.permissions().mode() & 0o022 != 0
            {
                return Err(Error::SharedEngineDir { dir: dir.clone() });
            }
        }
    }
    #[cfg(not(unix))]
    let _ = root;
    Ok(())
}

/// The variables every engine process gets: telemetry, update checks and
/// on-demand installs off, software GL, page network restricted, and the
/// cache, config and temp dirs inside the engine dir. npm keeps its cache
/// there too, so deleting the engine dir removes everything. The
/// ffmpeg/ffprobe variables are set only for a binary given.
fn engine_env(
    root: &Path,
    tmp: &Path,
    ffmpeg: Option<&Path>,
    ffprobe: Option<&Path>,
) -> Vec<(&'static str, OsString)> {
    let mut env: Vec<(&'static str, OsString)> = [
        ("HYPERFRAMES_NO_TELEMETRY", "1"),
        ("DO_NOT_TRACK", "1"),
        ("HYPERFRAMES_NO_UPDATE_CHECK", "1"),
        ("HYPERFRAMES_NO_AUTO_INSTALL", "1"),
        ("HYPERFRAMES_NO_OPTIONAL_INSTALL", "1"),
        ("HYPERFRAMES_SKIP_SKILLS", "1"),
        ("PRODUCER_BROWSER_GPU_MODE", "software"),
        ("PRODUCER_RESTRICT_PAGE_NETWORK", "1"),
        ("npm_config_update_notifier", "false"),
    ]
    .map(|(k, v)| (k, OsString::from(v)))
    .into();
    env.push(("HYPERFRAMES_CACHE_DIR", root.join("cache").into()));
    env.push(("HYPERFRAMES_CONFIG_DIR", root.join("config").into()));
    env.push(("npm_config_cache", root.join("npm-cache").into()));
    // TMPDIR on Unix; Node and Chrome read TEMP and TMP on Windows.
    for key in ["TMPDIR", "TEMP", "TMP"] {
        env.push((key, tmp.into()));
    }
    if let Some(p) = ffmpeg {
        env.push(("HYPERFRAMES_FFMPEG_PATH", p.into()));
    }
    if let Some(p) = ffprobe {
        env.push(("HYPERFRAMES_FFPROBE_PATH", p.into()));
    }
    env
}

/// The path to hand HyperFrames for a binary Eidetic resolved: `None` for
/// the bare default name found on PATH (HyperFrames looks it up on the same
/// PATH), otherwise the path made absolute, since engine processes run in
/// the package dir.
fn tool_path(resolved: &Path, default_name: &str) -> Option<PathBuf> {
    if resolved == Path::new(default_name) {
        return None;
    }
    std::path::absolute(resolved).ok()
}

/// `program` set up as an engine process: package dir as working dir, the
/// [`engine_env`] variables, and no inherited browser override or injected
/// Node options.
fn engine_command(program: &str, root: &Path, tmp: &Path) -> Result<Command> {
    // A path Eidetic was given but cannot find would leave HyperFrames on
    // whatever ffmpeg is on PATH, silently.
    let (ffmpeg, ffprobe) = (video::ffmpeg(), video::ffprobe());
    for (var, found) in [
        ("EIDETIC_FFMPEG_PATH", ffmpeg.is_some()),
        ("EIDETIC_FFPROBE_PATH", ffprobe.is_some()),
    ] {
        if let (Some(path), false) = (std::env::var_os(var), found) {
            return Err(Error::Io {
                path: PathBuf::from(path),
                source: io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("{var} names no file; the engine would use the one on PATH instead"),
                ),
            });
        }
    }
    let ffmpeg = ffmpeg.and_then(|p| tool_path(p, "ffmpeg"));
    let ffprobe = ffprobe.and_then(|p| tool_path(p, "ffprobe"));
    let mut cmd = Command::new(program);
    cmd.current_dir(package_dir(root))
        .envs(engine_env(root, tmp, ffmpeg.as_deref(), ffprobe.as_deref()))
        .env_remove("HYPERFRAMES_BROWSER_PATH")
        .env_remove("NODE_OPTIONS");
    Ok(cmd)
}

/// Run one engine process in its own process group with a private TMPDIR
/// under `<root>/tmp`, removed when the run ends however it ends.
fn run_engine(
    root: &Path,
    program: &str,
    args: &[OsString],
    subject: &Path,
    deadline: Duration,
) -> Result<Finished<Vec<u8>>> {
    let tmp_root = root.join("tmp");
    let tmp = tempfile::Builder::new()
        .prefix("run-")
        .tempdir_in(&tmp_root)
        .map_err(io_at(&tmp_root))?;
    let mut cmd = engine_command(program, root, tmp.path())?;
    cmd.args(args);
    Ok(subprocess::run_group(&mut cmd, subject, deadline)?)
}

/// Run the installed CLI with `args`.
fn run_cli(root: &Path, args: &[&str], deadline: Duration) -> Result<Finished<Vec<u8>>> {
    let args: Vec<OsString> = std::iter::once(CLI_ENTRY)
        .chain(args.iter().copied())
        .map(OsString::from)
        .collect();
    run_engine(root, "node", &args, &package_dir(root), deadline)
}

/// The last non-empty stdout line of the CLI run with `args`.
fn cli_line(root: &Path, args: &[&str]) -> Result<Option<String>> {
    let out = run_cli(root, args, QUERY_DEADLINE)?;
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .map(str::to_string))
}

fn cli_version(root: &Path) -> Result<String> {
    cli_line(root, &["--version"])?.ok_or_else(|| Error::Io {
        path: package_dir(root),
        source: io::Error::other("`hyperframes --version` printed nothing"),
    })
}

/// The browser `hyperframes browser path` names, if that file exists.
fn browser_path(root: &Path) -> Result<Option<PathBuf>> {
    Ok(cli_line(root, &["browser", "path"])?
        .map(PathBuf::from)
        .filter(|p| p.is_file()))
}

fn io_at(path: &Path) -> impl FnOnce(io::Error) -> Error + '_ {
    move |source| Error::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// Lay out what [`is_installed`] checks in `root`, with `entry_js` as the
/// CLI entry: an "engine" that runs whatever the test needs.
#[cfg(test)]
pub(crate) fn stub_install(root: &Path, entry_js: &str) {
    let pkg = package_dir(root);
    let entry = pkg.join(CLI_ENTRY);
    std::fs::create_dir_all(entry.parent().expect("the entry is in a dir")).unwrap();
    std::fs::write(&entry, entry_js).unwrap();
    std::fs::write(pkg.join("package-lock.json"), PACKAGE_LOCK).unwrap();
    std::fs::write(pkg.join(INSTALLED_MARKER), HYPERFRAMES_VERSION).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value<'a>(env: &'a [(&str, OsString)], key: &str) -> Option<&'a OsString> {
        env.iter().find(|(k, _)| *k == key).map(|(_, v)| v)
    }

    #[test]
    fn env_sets_every_switch_inside_the_engine_dir() {
        let root = resolve_root(Path::new("/srv/eidetic/engine")).unwrap();
        let tmp = root.join("tmp/run-x");
        let ffmpeg = Path::new("/opt/ff/ffmpeg");
        let ffprobe = Path::new("/opt/ff/ffprobe");
        let env = engine_env(&root, &tmp, Some(ffmpeg), Some(ffprobe));

        for (key, want) in [
            ("HYPERFRAMES_NO_TELEMETRY", "1"),
            ("DO_NOT_TRACK", "1"),
            ("HYPERFRAMES_NO_UPDATE_CHECK", "1"),
            ("HYPERFRAMES_NO_AUTO_INSTALL", "1"),
            ("HYPERFRAMES_NO_OPTIONAL_INSTALL", "1"),
            ("HYPERFRAMES_SKIP_SKILLS", "1"),
            ("PRODUCER_BROWSER_GPU_MODE", "software"),
            ("PRODUCER_RESTRICT_PAGE_NETWORK", "1"),
        ] {
            assert_eq!(value(&env, key), Some(&OsString::from(want)), "{key}");
        }
        let dirs: Vec<PathBuf> = ["HYPERFRAMES_CACHE_DIR", "HYPERFRAMES_CONFIG_DIR", "TMPDIR"]
            .iter()
            .map(|k| PathBuf::from(value(&env, k).unwrap_or_else(|| panic!("{k} unset"))))
            .collect();
        for dir in &dirs {
            assert!(dir.is_absolute() && dir.starts_with(&root), "{dir:?}");
            assert_ne!(dir, &root);
        }
        assert!(dirs[0] != dirs[1] && dirs[1] != dirs[2] && dirs[0] != dirs[2]);
        assert_eq!(dirs[2], tmp);
        let npm_cache = PathBuf::from(value(&env, "npm_config_cache").unwrap());
        assert!(npm_cache.starts_with(&root), "{npm_cache:?}");
        assert_eq!(
            value(&env, "HYPERFRAMES_FFMPEG_PATH"),
            Some(&OsString::from(ffmpeg))
        );
        assert_eq!(
            value(&env, "HYPERFRAMES_FFPROBE_PATH"),
            Some(&OsString::from(ffprobe))
        );

        let bare = engine_env(&root, &tmp, None, None);
        assert_eq!(value(&bare, "HYPERFRAMES_FFMPEG_PATH"), None);
        assert_eq!(value(&bare, "HYPERFRAMES_FFPROBE_PATH"), None);
    }

    #[test]
    fn node_too_old_reads_what_node_prints() {
        assert!(!node_too_old("v22.19.0"));
        assert!(!node_too_old("v24.1.0\n"));
        assert!(node_too_old("v22.18.1"));
        assert!(node_too_old("v20.11.1"));
        assert!(node_too_old("not a version"));
    }

    #[test]
    fn every_temp_variable_points_at_the_run_dir() {
        let root = resolve_root(Path::new("/x/engine")).unwrap();
        let tmp = root.join("tmp/run-1");
        let env = engine_env(&root, &tmp, None, None);
        for key in ["TMPDIR", "TEMP", "TMP"] {
            assert_eq!(value(&env, key), Some(&OsString::from(&tmp)), "{key}");
        }
    }

    #[test]
    fn a_relative_engine_dir_becomes_absolute_everywhere() {
        let root = resolve_root(Path::new("rel/engine")).unwrap();
        assert!(
            root.is_absolute() && root.ends_with("rel/engine"),
            "{root:?}"
        );
        let env = engine_env(&root, &root.join("tmp/run-x"), None, None);
        for key in [
            "HYPERFRAMES_CACHE_DIR",
            "HYPERFRAMES_CONFIG_DIR",
            "TMPDIR",
            "npm_config_cache",
        ] {
            let path = PathBuf::from(value(&env, key).unwrap());
            assert!(
                path.is_absolute() && path.starts_with(&root),
                "{key}: {path:?}"
            );
        }
        assert!(package_dir(&root).is_absolute());
    }

    #[test]
    fn render_args_are_exactly_the_pinned_list() {
        let args = render_args(Path::new("/p/comp"), Path::new("/p/out.mp4"));
        let want = [
            "render",
            "/p/comp",
            "--quality",
            "delivery",
            "--no-browser-gpu",
            "--frames-cache-dir",
            "off",
            "--video-frame-format",
            "png",
            "--quiet",
            "-o",
            "/p/out.mp4",
        ]
        .map(OsString::from);
        assert_eq!(args, want);
    }

    #[test]
    fn embedded_lockfile_pins_the_version() {
        let lock: serde_json::Value = serde_json::from_str(PACKAGE_LOCK).unwrap();
        let hf = &lock["packages"]["node_modules/hyperframes"];
        assert_eq!(hf["version"], HYPERFRAMES_VERSION);
        assert_eq!(
            format!(
                "node_modules/hyperframes/{}",
                hf["bin"]["hyperframes"].as_str().unwrap()
            ),
            CLI_ENTRY
        );
        let (major, minor) = MIN_NODE;
        assert_eq!(hf["engines"]["node"], format!(">={major}.{minor}.0"));
        assert_eq!(
            lock["packages"][""]["dependencies"]["hyperframes"],
            HYPERFRAMES_VERSION
        );

        let package: serde_json::Value = serde_json::from_str(PACKAGE_JSON).unwrap();
        assert_eq!(package["dependencies"]["hyperframes"], HYPERFRAMES_VERSION);
    }

    #[test]
    fn old_node_or_missing_npm_is_named() {
        let err = check_versions(Some("v22.18.0\n"), Some("10.9.0")).unwrap_err();
        assert!(matches!(err, Error::NodeTooOld { .. }), "{err}");
        let msg = err.to_string();
        let min = format!(">= {}.{}", MIN_NODE.0, MIN_NODE.1);
        assert!(msg.contains("22.18.0") && msg.contains(&min), "{msg}");

        let err = check_versions(Some("v20.11.1"), None).unwrap_err();
        assert!(matches!(err, Error::NodeTooOld { .. }), "node first: {err}");

        for node in [None, Some(""), Some("command not found"), Some("v22")] {
            let err = check_versions(node, Some("10.9.0")).unwrap_err();
            assert!(matches!(err, Error::NodeMissing), "{node:?}: {err}");
            assert!(err.to_string().contains("Node"), "{err}");
        }

        let err = check_versions(Some("v24.18.0"), None).unwrap_err();
        assert!(matches!(err, Error::NpmMissing), "{err}");
        assert!(err.to_string().contains("npm"), "{err}");

        for node in ["v22.19.0", "v23.0.0", "v24.18.0", "v22.19.1-nightly2026"] {
            check_versions(Some(node), Some("11.0.0\n")).unwrap();
        }
    }

    #[test]
    fn engine_command_runs_in_the_package_dir_without_overrides() {
        let root = resolve_root(Path::new("/srv/eidetic/engine")).unwrap();
        let tmp = root.join("tmp/run-x");
        let cmd = engine_command("sh", &root, &tmp).unwrap();
        assert_eq!(cmd.get_current_dir(), Some(package_dir(&root).as_path()));
        let envs: Vec<_> = cmd.get_envs().collect();
        let get = |key: &str| {
            envs.iter()
                .find(|(k, _)| *k == std::ffi::OsStr::new(key))
                .map(|(_, v)| *v)
        };
        assert_eq!(get("NODE_OPTIONS"), Some(None), "NODE_OPTIONS removed");
        assert_eq!(
            get("HYPERFRAMES_BROWSER_PATH"),
            Some(None),
            "override removed"
        );
        assert_eq!(get("TMPDIR"), Some(Some(tmp.as_os_str())));
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_engine_run_keeps_its_stderr_and_its_temp_dir_goes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("engine");
        prepare_dirs(&root).unwrap();
        std::fs::create_dir_all(package_dir(&root)).unwrap();
        let args = ["-c", "echo boom >&2; exit 3"].map(OsString::from);
        let err = run_engine(&root, "sh", &args, &root, Duration::from_secs(10)).unwrap_err();
        assert!(
            matches!(
                &err,
                Error::Subprocess(eidetic_ingest::Error::SubprocessFailed { stderr_tail, .. })
                    if stderr_tail.contains("boom")
            ),
            "{err}"
        );
        let left: Vec<_> = std::fs::read_dir(root.join("tmp")).unwrap().collect();
        assert!(left.is_empty(), "run left {left:?}");
    }

    #[test]
    fn status_on_an_empty_dir_is_not_installed() {
        let dir = tempfile::tempdir().unwrap();
        let s = status(dir.path());
        assert_eq!(s.engine, EngineState::NotInstalled);
        assert_eq!(s.browser, Ok(None));
        assert_eq!(s.dir, package_dir(dir.path()));
        let left: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert!(left.is_empty(), "status wrote {left:?}");
    }

    #[test]
    fn a_marker_with_a_foreign_lockfile_is_not_installed() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = package_dir(dir.path());
        stub_install(dir.path(), "");
        std::fs::write(pkg.join("package-lock.json"), "{}").unwrap();
        assert!(!is_installed(dir.path()));
        assert!(matches!(
            require_installed(dir.path()),
            Err(Error::NotInstalled { .. })
        ));
        assert_eq!(status(dir.path()).engine, EngineState::NotInstalled);
        let err = run_render(
            dir.path(),
            dir.path(),
            &dir.path().join("out.mp4"),
            Duration::from_secs(1),
        )
        .unwrap_err();
        assert!(matches!(err, Error::NotInstalled { .. }), "{err}");

        std::fs::write(pkg.join("package-lock.json"), PACKAGE_LOCK).unwrap();
        assert!(is_installed(dir.path()), "the pinned lockfile counts");
        require_installed(dir.path()).unwrap();

        // The CLI entry is empty: node prints no version and writes no
        // output, and without node nothing spawns. Neither may pass.
        let s = status(dir.path());
        assert!(matches!(s.engine, EngineState::Broken { .. }), "{s:?}");
        let rendered = run_render(
            dir.path(),
            dir.path(),
            &dir.path().join("out.mp4"),
            Duration::from_secs(30),
        );
        assert!(rendered.is_err(), "{rendered:?}");
    }

    #[cfg(unix)]
    #[test]
    fn prepare_dirs_makes_private_dirs() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("engine");
        std::fs::create_dir_all(root.join("cache")).unwrap();
        std::fs::set_permissions(root.join("cache"), std::fs::Permissions::from_mode(0o777))
            .unwrap();
        prepare_dirs(&root).unwrap();
        for sub in ["", "cache", "config", "tmp"] {
            let mode = std::fs::metadata(root.join(sub))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700, "{sub:?}: {mode:o}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_engine_dir_under_a_shared_dir_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let shared = dir.path().join("shared");
        std::fs::create_dir(&shared).unwrap();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o777)).unwrap();
        let err = refuse_shared_ancestors(&shared.join("eidetic/engine")).unwrap_err();
        let Error::SharedEngineDir { dir: named } = &err else {
            panic!("expected a refusal, got {err}");
        };
        let real = std::fs::canonicalize(&shared).unwrap();
        assert_eq!(named, &real);
        assert!(err.to_string().contains("EIDETIC_CACHE_DIR"), "{err}");

        // Reached through a symlink to a private dir inside it (a ~/.cache
        // linked to /tmp/me), the real path's parents decide.
        let private = shared.join("me");
        std::fs::create_dir(&private).unwrap();
        std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o700)).unwrap();
        let link = dir.path().join("cache-link");
        std::os::unix::fs::symlink(&private, &link).unwrap();
        match refuse_shared_ancestors(&link.join("eidetic/engine")) {
            Err(Error::SharedEngineDir { dir: named }) => assert_eq!(named, real),
            other => panic!("expected a refusal through the link, got {other:?}"),
        }

        // Tightened, it no longer counts (the system temp dir above it may).
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o700)).unwrap();
        match refuse_shared_ancestors(&shared.join("eidetic/engine")) {
            Err(Error::SharedEngineDir { dir: named }) => assert_ne!(named, shared),
            Err(e) => panic!("{e}"),
            Ok(()) => {}
        }
    }

    #[test]
    fn tool_path_hands_over_overrides_and_leaves_path_lookups_alone() {
        assert_eq!(tool_path(Path::new("ffmpeg"), "ffmpeg"), None);
        let abs = std::path::absolute("/opt/ff/ffmpeg").unwrap();
        assert_eq!(tool_path(&abs, "ffmpeg"), Some(abs.clone()));
        let rel = tool_path(Path::new("bin/ffmpeg"), "ffmpeg").unwrap();
        assert!(rel.is_absolute() && rel.ends_with("bin/ffmpeg"), "{rel:?}");
        let other = tool_path(Path::new("my-ffmpeg"), "ffmpeg").unwrap();
        assert!(
            other.is_absolute() && other.ends_with("my-ffmpeg"),
            "{other:?}"
        );
    }
}
