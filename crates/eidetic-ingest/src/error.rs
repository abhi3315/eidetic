use std::path::PathBuf;
use std::process::ExitStatus;
use std::time::Duration;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("io error reading {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("image decode failed for {path}: {source}")]
    ImageDecode {
        path: PathBuf,
        #[source]
        source: image::ImageError,
    },
    #[error("jpeg encode failed for {path}: {source}")]
    JpegEncode {
        path: PathBuf,
        #[source]
        source: image::ImageError,
    },
    #[error("database error: {0}")]
    Db(#[from] eidetic_db::Error),
    /// A directory cannot be a library root where it is (ADR-0016): roots
    /// and Eidetic's own directories never contain one another, and roots
    /// do not nest.
    #[error("cannot use {} as a library root: {why} {}", .root.display(), .other.display())]
    RootRefused {
        root: PathBuf,
        other: PathBuf,
        why: &'static str,
    },
    #[error("{} is not a directory", .0.display())]
    NotADirectory(PathBuf),
    /// Relink refuses a directory its root's excludes leave out.
    #[error(
        "{} is excluded by the patterns of the library root {}",
        .dir.display(),
        .root.display()
    )]
    Excluded { dir: PathBuf, root: PathBuf },
    #[error("the library root {} is unavailable ({why}); nothing changed", .root.display())]
    RootUnavailable { root: PathBuf, why: &'static str },
    /// The path is no longer a regular file reached without a symbolic
    /// link, so it is not read.
    #[error("{} is not a regular file, or is reached through a symbolic link", .0.display())]
    NotRegularFile(PathBuf),
    /// The file's size or mtime changed while it was hashed and read, so
    /// what was read may not be what is there; running the command again
    /// later reads it again.
    #[error("{} changed while it was being read; run the command again later", .0.display())]
    ChangedWhileReading(PathBuf),
    /// Locations are stored as UTF-8 text.
    #[error("{} has a name that is not valid UTF-8; rename it to import it", .0.display())]
    NonUtf8Path(PathBuf),
    #[error("dng preview extraction failed: {0}")]
    Dng(#[source] eidetic_core::dng::Error),
    #[error("ffprobe failed for {path}: {detail}")]
    VideoProbe { path: PathBuf, detail: String },
    #[error("frame extraction failed for {path} at {ts_secs:.1}s: {detail}")]
    FrameExtract {
        path: PathBuf,
        ts_secs: f64,
        detail: String,
    },
    #[error(
        "{program} on {} was killed after {elapsed:.1?} (deadline {deadline:?}){}",
        .subject.display(),
        tail(.stderr_tail)
    )]
    SubprocessTimeout {
        program: String,
        subject: PathBuf,
        elapsed: Duration,
        deadline: Duration,
        stderr_tail: String,
    },
    #[error(
        "{program} failed on {} ({status}) after {elapsed:.1?}{}",
        .subject.display(),
        tail(.stderr_tail)
    )]
    SubprocessFailed {
        program: String,
        subject: PathBuf,
        status: ExitStatus,
        elapsed: Duration,
        stderr_tail: String,
    },
}

/// `": <stderr tail>"`, or nothing when the subprocess printed nothing.
fn tail(stderr_tail: &str) -> String {
    if stderr_tail.is_empty() {
        String::new()
    } else {
        format!(": {stderr_tail}")
    }
}

pub type Result<T> = std::result::Result<T, Error>;
