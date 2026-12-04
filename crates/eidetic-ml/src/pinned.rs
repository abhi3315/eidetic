//! Model files pinned to a URL, a byte length and a SHA-256.
//!
//! A cached file is re-hashed on every load. A download is streamed to a
//! temp file beside the destination, checked for length and digest, synced,
//! then renamed into place, so an interrupted or tampered fetch never leaves
//! a file that a later load would accept.

use crate::{Error, Result};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// One pinned model file.
pub(crate) struct Artifact {
    /// File name in the cache directory.
    pub(crate) name: &'static str,
    /// Where it is fetched from: an immutable location (a commit, a release).
    pub(crate) url: &'static str,
    /// Lowercase hex SHA-256 of the file.
    pub(crate) sha256: &'static str,
    /// Exact length in bytes.
    pub(crate) bytes: u64,
}

/// Whether a load may go to the network.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fetch {
    /// Use verified cached files or fail. Never downloads.
    CachedOnly,
    /// Download missing or corrupt files from the pinned URLs.
    Download,
}

/// How long a download may wait to connect, and between two reads. There is
/// no overall limit: a slow link is still a working one.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const READ_TIMEOUT: Duration = Duration::from_secs(60);

/// Return the path of a digest-verified copy of `a` in `dir`. `what` names
/// the model in messages ("Beat This model"); `refetch` says how to fetch it
/// when [`Fetch::CachedOnly`] finds it missing or corrupt.
pub(crate) fn ensure(
    dir: &Path,
    a: &Artifact,
    fetch: Fetch,
    what: &str,
    refetch: &str,
) -> Result<PathBuf> {
    let path = dir.join(a.name);
    match std::fs::File::open(&path) {
        Ok(file) => {
            let digest = sha256_hex(file)?;
            if digest == a.sha256 {
                return Ok(path);
            }
            if fetch == Fetch::CachedOnly {
                return Err(Error::ModelLoad(format!(
                    "cached {} fails its digest check (sha256 {digest}, expected {}); \
                     delete it, or {refetch} to re-fetch",
                    path.display(),
                    a.sha256
                )));
            }
            tracing::warn!(path = %path.display(), "cached {what} is corrupt; re-fetching");
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if fetch == Fetch::CachedOnly {
                return Err(Error::ModelLoad(format!(
                    "{what} {} is not cached; {refetch} once to download it (this file \
                     is ~{} MB)",
                    path.display(),
                    a.bytes.div_ceil(1_000_000)
                )));
            }
        }
        Err(e) => return Err(e.into()),
    }

    std::fs::create_dir_all(dir)?;
    tracing::info!(url = %a.url, "downloading {what}");
    eprintln!("Downloading {} ({} bytes) from {}", a.name, a.bytes, a.url);
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(CONNECT_TIMEOUT)
        .timeout_read(READ_TIMEOUT)
        .build();
    let resp = agent
        .get(a.url)
        .call()
        .map_err(|e| Error::ModelDownload(format!("{}: {e}", a.url)))?;
    publish(resp.into_reader(), dir, a)?;
    Ok(path)
}

/// Stream `reader` into `dir/<a.name>`, publishing it only if it is exactly
/// the pinned length and digest. The temp file removes itself on any early
/// return, so failures leave nothing behind.
pub(crate) fn publish(reader: impl Read, dir: &Path, a: &Artifact) -> Result<()> {
    use sha2::Digest;
    let mut tmp = tempfile::Builder::new()
        .prefix(".eidetic-model-")
        .suffix(".partial")
        .tempfile_in(dir)?;
    let mut hasher = sha2::Sha256::new();
    // One byte of slack so an oversized body is detected, not truncated
    // into a false match.
    let mut body = reader.take(a.bytes + 1);
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = body
            .read(&mut buf)
            .map_err(|e| Error::ModelDownload(format!("{}: {e}", a.name)))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        tmp.write_all(&buf[..n])?;
        total += n as u64;
    }
    if total != a.bytes {
        return Err(Error::ModelDownload(format!(
            "{}: got {total} bytes, expected {}",
            a.name, a.bytes
        )));
    }
    let digest = hex(&hasher.finalize());
    if digest != a.sha256 {
        return Err(Error::ModelDownload(format!(
            "{}: sha256 {digest} does not match the pinned {}",
            a.name, a.sha256
        )));
    }
    tmp.as_file().sync_all()?;
    tmp.persist(dir.join(a.name)).map_err(|e| e.error)?;
    Ok(())
}

fn sha256_hex(mut reader: impl Read) -> Result<String> {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex(&hasher.finalize()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const TINY: Artifact = Artifact {
        name: "tiny.onnx",
        url: "https://example.invalid/tiny.onnx",
        // sha256("hello")
        sha256: "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824",
        bytes: 5,
    };

    /// The checks every pinned artifact's constants must pass.
    pub(crate) fn assert_pinned(a: &Artifact) {
        assert!(a.url.starts_with("https://"), "{}", a.url);
        assert!(a.url.ends_with(a.name), "{}", a.url);
        assert_eq!(a.sha256.len(), 64, "{}", a.sha256);
        assert!(
            a.sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "{}",
            a.sha256
        );
        assert!(a.bytes > 0);
    }

    #[test]
    fn publish_accepts_exact_bytes_and_rejects_everything_else() {
        let dir = tempfile::tempdir().unwrap();
        publish(&b"hello"[..], dir.path(), &TINY).expect("exact match publishes");
        assert_eq!(
            std::fs::read(dir.path().join("tiny.onnx")).unwrap(),
            b"hello"
        );

        let bad = tempfile::tempdir().unwrap();
        for body in [&b"hellO"[..], b"hell", b"hello!"] {
            let err = publish(body, bad.path(), &TINY).unwrap_err().to_string();
            assert!(err.contains("tiny.onnx"), "{err}");
        }
        // Nothing published, no partial files left behind.
        assert_eq!(std::fs::read_dir(bad.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_verified_cached_file_is_used_without_the_network() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(TINY.name), b"hello").unwrap();
        let path = ensure(
            dir.path(),
            &TINY,
            Fetch::CachedOnly,
            "tiny model",
            "fetch it",
        )
        .unwrap();
        assert_eq!(path, dir.path().join(TINY.name));
    }

    #[test]
    fn cached_only_never_downloads_a_missing_model() {
        let dir = tempfile::tempdir().unwrap();
        let err = ensure(
            dir.path(),
            &TINY,
            Fetch::CachedOnly,
            "tiny model",
            "fetch it",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("tiny model"), "{err}");
        assert!(err.contains("not cached"), "{err}");
        assert!(err.contains("fetch it once"), "{err}");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn cached_only_refuses_a_corrupt_model() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(TINY.name), b"hellO").unwrap();
        let err = ensure(
            dir.path(),
            &TINY,
            Fetch::CachedOnly,
            "tiny model",
            "fetch it",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("digest check"), "{err}");
        assert!(err.contains(TINY.sha256), "{err}");
    }
}
