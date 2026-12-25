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
    /// `--endpoint` is not an `[http://]host[:port]` address.
    #[error(
        "--endpoint {input:?} is not an address the screen can use ({why}); give \
         [http://]HOST[:PORT] with HOST localhost, 127.0.0.1 or [::1]"
    )]
    ScreenEndpointInvalid { input: String, why: &'static str },
    /// `--endpoint` names a server that is not on this machine.
    #[error(
        "--endpoint {endpoint} is not on this machine; the screen sends your photos only to a \
         server on this machine (localhost, 127.0.0.1 or [::1]), and there is no flag to \
         change that"
    )]
    ScreenEndpointRemote { endpoint: String },
    /// Nothing answered at the endpoint, or the connection broke.
    #[error(
        "cannot reach Ollama at {endpoint} ({detail}). Install it from \
         https://ollama.com/download, start it (the desktop app, or `ollama serve`), then pull \
         the model: `ollama pull {model}`"
    )]
    OllamaUnreachable {
        endpoint: String,
        model: String,
        detail: String,
    },
    /// The server answered but does not have the model.
    #[error(
        "the Ollama server at {endpoint} does not have the model {model}{detail}; pull it \
         with `ollama pull {model}` (or name another with --model)"
    )]
    OllamaModelMissing {
        endpoint: String,
        model: String,
        detail: String,
    },
    /// The model runs on someone else's machine, so it would get the media.
    #[error(
        "{model} is an Ollama cloud model, which would send your photos off this machine; \
         the screen refuses it. Pull a local model (e.g. `ollama pull gemma4:12b`)"
    )]
    ScreenCloudModel { model: String },
    /// The server answered with a redirect, which the screen never follows.
    #[error(
        "the server at {endpoint} answered {subject} with a redirect ({status}{location}); \
         the screen never follows one, so nothing was sent on"
    )]
    ScreenRedirect {
        endpoint: String,
        subject: &'static str,
        status: u16,
        location: String,
    },
    /// No answer before the request's deadline.
    #[error("Ollama did not answer {subject} within {secs} s")]
    ScreenTimeout { subject: &'static str, secs: u64 },
    /// An error status from the server.
    #[error("Ollama answered {subject} with {status}{}", tail(.detail))]
    ScreenStatus {
        subject: &'static str,
        status: u16,
        detail: String,
    },
    /// The answer held no verdict the screen can read.
    #[error("Ollama's answer held no usable verdict: {0}")]
    ScreenReply(String),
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
