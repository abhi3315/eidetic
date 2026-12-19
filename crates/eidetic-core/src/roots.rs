//! Library roots (ADR-0016): directories whose files are referenced in place.
//! The probe that says whether a root is mounted, the stamp a location is
//! trusted by, and the exclude globs a rescan skips. Std only.

use std::path::Path;
use std::time::UNIX_EPOCH;

/// Whether a root's directory can be read now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Availability {
    Available,
    /// The directory does not exist (an unplugged disk, a renamed folder).
    Missing,
    /// The directory exists and holds nothing: usually the mount point of a
    /// disk that is not mounted.
    Empty,
}

impl Availability {
    pub fn is_available(self) -> bool {
        self == Availability::Available
    }

    /// Why a root that is not available is not, for messages.
    pub fn describe(self) -> &'static str {
        match self {
            Availability::Available => "available",
            Availability::Missing => "directory missing",
            Availability::Empty => "directory empty; not mounted?",
        }
    }
}

/// Probe a root directory: a directory with at least one entry is
/// available. Reads one directory entry at most.
pub fn availability(path: &Path) -> Availability {
    if !path.is_dir() {
        return Availability::Missing;
    }
    match std::fs::read_dir(path) {
        Ok(mut entries) => match entries.next() {
            Some(_) => Availability::Available,
            None => Availability::Empty,
        },
        Err(_) => Availability::Missing,
    }
}

/// A file's size and modification time in nanoseconds since the Unix epoch:
/// what a location records when its file is hashed, and what a later rescan
/// or open compares against to trust the file without hashing it again.
pub fn stamp(md: &std::fs::Metadata) -> (u64, i64) {
    let mtime = md
        .modified()
        .ok()
        .and_then(|t| match t.duration_since(UNIX_EPOCH) {
            Ok(d) => i64::try_from(d.as_nanos()).ok(),
            Err(before) => i64::try_from(before.duration().as_nanos()).ok().map(|n| -n),
        })
        .unwrap_or(0);
    (md.len(), mtime)
}

/// Whether `rel` ('/'-separated, relative to a root) is `prefix` or lies
/// under it, compared whole component by whole component.
pub fn is_under(rel: &str, prefix: &str) -> bool {
    prefix.is_empty()
        || rel == prefix
        || rel
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Why an exclude pattern was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("exclude pattern {pattern:?}: {why}")]
pub struct PatternError {
    pub pattern: String,
    pub why: &'static str,
}

/// One exclude glob. `*` matches any run of characters within a path
/// component and `?` one character, ASCII case-insensitively. A pattern with
/// no `/` matches a file or directory name anywhere under the root; a
/// pattern with `/` is anchored at the root, one component per part. There
/// is no `**`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pattern {
    source: String,
    parts: Vec<Vec<u8>>,
}

impl Pattern {
    pub fn parse(s: &str) -> Result<Self, PatternError> {
        let refuse = |why| PatternError {
            pattern: s.to_string(),
            why,
        };
        if s.trim().is_empty() {
            return Err(refuse("is empty"));
        }
        if s.contains('\\') {
            return Err(refuse("uses '\\'; separate components with '/'"));
        }
        if s.starts_with('/') || s.ends_with('/') {
            return Err(refuse(
                "starts or ends with '/'; patterns are relative to the root and name files or directories alike",
            ));
        }
        let parts: Vec<&str> = s.split('/').collect();
        if parts.iter().any(|p| p.is_empty()) {
            return Err(refuse("has an empty component ('//')"));
        }
        if parts.iter().any(|p| *p == ".." || *p == ".") {
            return Err(refuse("uses '.' or '..'"));
        }
        if parts.iter().any(|p| p.contains("**")) {
            return Err(refuse("uses '**', which is not supported"));
        }
        Ok(Self {
            source: s.to_string(),
            parts: parts
                .iter()
                .map(|p| p.as_bytes().to_ascii_lowercase())
                .collect(),
        })
    }

    /// The pattern as it was given.
    pub fn as_str(&self) -> &str {
        &self.source
    }

    /// Whether `rel` or one of its ancestors matches.
    pub fn matches(&self, rel: &str) -> bool {
        let comps: Vec<Vec<u8>> = rel
            .split('/')
            .filter(|c| !c.is_empty())
            .map(|c| c.as_bytes().to_ascii_lowercase())
            .collect();
        if self.parts.len() == 1 {
            comps.iter().any(|c| glob(&self.parts[0], c))
        } else {
            comps.len() >= self.parts.len()
                && self.parts.iter().zip(&comps).all(|(p, c)| glob(p, c))
        }
    }
}

/// A root's exclude patterns; a path is excluded when any matches.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Excludes(pub Vec<Pattern>);

impl Excludes {
    pub fn matches(&self, rel: &str) -> bool {
        self.0.iter().any(|p| p.matches(rel))
    }
}

/// `*`/`?` glob over one already-lowercased component.
fn glob(pattern: &[u8], text: &[u8]) -> bool {
    let (mut p, mut t) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == b'?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == b'*' {
            star = Some((p, t));
            p += 1;
        } else if let Some((sp, st)) = star {
            p = sp + 1;
            t = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|&c| c == b'*')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pat(s: &str) -> Pattern {
        Pattern::parse(s).unwrap()
    }

    #[test]
    fn a_name_pattern_matches_any_component_anywhere() {
        let p = pat("*.aae");
        assert!(p.matches("IMG_1.AAE"));
        assert!(p.matches("2024/trip/img_1.aae"));
        assert!(!p.matches("2024/trip/img_1.jpg"));
        let dir = pat("@eaDir");
        assert!(dir.matches("a/@eadir/thumb.jpg"));
        assert!(dir.matches("@eaDir"));
        assert!(!dir.matches("a/x@eadir/thumb.jpg"));
    }

    #[test]
    fn a_pattern_with_a_slash_is_anchored_at_the_root() {
        let p = pat("Hidden/*");
        assert!(p.matches("hidden/a.jpg"));
        assert!(p.matches("Hidden/sub/a.jpg"));
        assert!(!p.matches("x/Hidden/a.jpg"));
        assert!(!p.matches("Hidden"));
        let deep = pat("a/b");
        assert!(deep.matches("a/b"));
        assert!(deep.matches("a/b/c.jpg"));
        assert!(!deep.matches("a/bc"));
    }

    #[test]
    fn question_mark_and_star_stay_inside_a_component() {
        assert!(pat("img_?.jpg").matches("IMG_1.jpg"));
        assert!(!pat("img_?.jpg").matches("img_12.jpg"));
        assert!(pat("a*z").matches("abcz"));
        assert!(pat("a*z").matches("az"));
        assert!(!pat("a*z").matches("a/z"));
        assert!(pat("*").matches("anything/at/all"));
    }

    #[test]
    fn bad_patterns_are_refused() {
        for bad in [
            "", "  ", "/abs", "dir/", "a//b", "../x", "a/./b", "a\\b", "**/x",
        ] {
            assert!(Pattern::parse(bad).is_err(), "{bad:?}");
        }
        assert_eq!(pat("Hidden/*").as_str(), "Hidden/*");
    }

    #[test]
    fn excludes_match_when_any_pattern_does() {
        let e = Excludes(vec![pat("*.aae"), pat("Trash/*")]);
        assert!(e.matches("x/y.aae"));
        assert!(e.matches("Trash/a.jpg"));
        assert!(!e.matches("a.jpg"));
        assert!(!Excludes::default().matches("a.jpg"));
    }

    #[test]
    fn under_compares_whole_components() {
        assert!(is_under("a/b/c", "a/b"));
        assert!(is_under("a/b", "a/b"));
        assert!(!is_under("a/bc", "a/b"));
        assert!(is_under("anything", ""));
    }

    #[test]
    fn availability_tells_missing_empty_and_available_apart() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            availability(&dir.path().join("nope")),
            Availability::Missing
        );
        assert_eq!(availability(dir.path()), Availability::Empty);
        std::fs::write(dir.path().join("f"), b"x").unwrap();
        assert_eq!(availability(dir.path()), Availability::Available);
        // A file is not a root.
        assert_eq!(availability(&dir.path().join("f")), Availability::Missing);
    }
}
