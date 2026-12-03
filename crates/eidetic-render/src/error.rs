use std::path::PathBuf;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error(
        "Node.js not found, or `node --version` printed no version; the effects engine needs \
         Node >= {major}.{minor}",
        major = crate::engine::MIN_NODE.0,
        minor = crate::engine::MIN_NODE.1
    )]
    NodeMissing,
    #[error(
        "Node {found} is too old; the effects engine needs Node >= {major}.{minor}",
        major = crate::engine::MIN_NODE.0,
        minor = crate::engine::MIN_NODE.1
    )]
    NodeTooOld { found: String },
    #[error(
        "npm not found; it ships with Node.js (needs Node >= {major}.{minor})",
        major = crate::engine::MIN_NODE.0,
        minor = crate::engine::MIN_NODE.1
    )]
    NpmMissing,
    #[error(
        "{dir} is group- or world-writable, so another account could change the engine \
         installed below it (HyperFrames refuses to run from there); set EIDETIC_CACHE_DIR \
         to a private directory"
    )]
    SharedEngineDir { dir: PathBuf },
    #[error(
        "the effects engine (hyperframes {version}) is not installed in {dir}; run \
         `eidetic engine install`",
        version = crate::engine::HYPERFRAMES_VERSION
    )]
    NotInstalled { dir: PathBuf },
    #[error("invalid composition timeline: {reason}")]
    InvalidTimeline { reason: String },
    /// An effect use whose params, range or limits are out of bounds; the
    /// reason names the effect and the field.
    #[error("{reason}")]
    InvalidEffect { reason: String },
    #[error(
        "the effects engine cannot render the joint into segment {segment}: {reason}; render \
         this reel with the ffmpeg engine (--engine ffmpeg, or engine: \"ffmpeg\" over MCP)"
    )]
    UnsupportedJoint { segment: usize, reason: String },
    /// The engine failed on a composition that is kept for inspection; the
    /// engine's own error is the source.
    #[error(
        "the effects engine failed; its composition is kept at {} (safe to delete once you \
         are done with it)",
        composition.display()
    )]
    Render {
        composition: PathBuf,
        #[source]
        source: Box<Error>,
    },
    #[error("io error on {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// An engine process failed or ran out of time; carries its stderr tail.
    #[error(transparent)]
    Subprocess(#[from] eidetic_ingest::Error),
}

pub type Result<T> = std::result::Result<T, Error>;
