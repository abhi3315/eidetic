//! The local screen's verdicts (`eidetic screen`, docs/screen.md): a 1-10
//! score and flags a vision model on this machine gave an asset. A signal
//! the owner overrides, never a picker: plans leave private-flagged assets
//! out and place junk-flagged or low-scored ones after every other unused
//! shot; an exact pick of one is placed as asked.
//!
//! Flag slugs are stored (the `screens` table, project files) and are never
//! renamed; a new meaning gets a new slug. A slug this build does not know
//! reads as [`Flag::Unrecognised`], which counts as private, so a newer or
//! renamed private flag fails closed.

use serde::{Deserialize, Serialize};

/// A score at or below this defers an asset like a junk flag does.
pub const DEFER_SCORE_AT_MOST: u8 = 3;

/// What the screen saw in an asset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Flag {
    // Junk: not a shot anyone films for a reel.
    Screenshot,
    Document,
    Receipt,
    /// A chat or app screen photographed or captured.
    AppScreen,
    QrCode,
    // Private: never placed by a plan.
    Bathroom,
    Medical,
    Nudity,
    /// An identity document.
    Id,
    /// A slug this build does not know. Never offered to the model.
    #[serde(other)]
    Unrecognised,
}

impl Flag {
    /// The flags the model may answer with, in the order its prompt lists
    /// them.
    pub const MODEL: &'static [Flag] = &[
        Flag::Screenshot,
        Flag::Document,
        Flag::Receipt,
        Flag::AppScreen,
        Flag::QrCode,
        Flag::Bathroom,
        Flag::Medical,
        Flag::Nudity,
        Flag::Id,
    ];

    /// Kept out of every plan; an unknown flag is private.
    pub fn is_private(self) -> bool {
        matches!(
            self,
            Flag::Bathroom | Flag::Medical | Flag::Nudity | Flag::Id | Flag::Unrecognised
        )
    }

    /// The stored slug, as serde writes it.
    pub fn slug(self) -> &'static str {
        match self {
            Flag::Screenshot => "screenshot",
            Flag::Document => "document",
            Flag::Receipt => "receipt",
            Flag::AppScreen => "app-screen",
            Flag::QrCode => "qr-code",
            Flag::Bathroom => "bathroom",
            Flag::Medical => "medical",
            Flag::Nudity => "nudity",
            Flag::Id => "id",
            Flag::Unrecognised => "unrecognised",
        }
    }
}

/// The part of a verdict that may leave this machine: score and flags,
/// never the model's words.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Screen {
    /// 1 (worthless) to 10 (a shot worth placing).
    pub score: u8,
    #[serde(default)]
    pub flags: Vec<Flag>,
}

impl Screen {
    /// Any private flag: plans never place it.
    pub fn is_private(&self) -> bool {
        self.flags.iter().any(|f| f.is_private())
    }

    /// Any junk flag, or a score of [`DEFER_SCORE_AT_MOST`] or less: plans
    /// place it only after every other unused shot.
    pub fn is_deferred(&self) -> bool {
        self.flags.iter().any(|f| !f.is_private()) || self.score <= DEFER_SCORE_AT_MOST
    }

    /// Private or deferred: worth marking wherever the asset is shown.
    pub fn is_marked(&self) -> bool {
        self.is_private() || self.is_deferred()
    }

    /// The flags as they may be shown off this machine: the junk slugs,
    /// then `private` once for any private flag, so which private thing the
    /// model saw is never named.
    pub fn shared_flags(&self) -> Vec<&'static str> {
        let mut out: Vec<&'static str> = Vec::new();
        for f in self.flags.iter().filter(|f| !f.is_private()) {
            if !out.contains(&f.slug()) {
                out.push(f.slug());
            }
        }
        if self.is_private() {
            out.push("private");
        }
        out
    }

    /// The mark in words: `private`, `junk: screenshot` or `screen 2/10`.
    /// Like [`Self::shared_flags`], it never names a private flag.
    pub fn mark(&self) -> String {
        if self.is_private() {
            return "private".into();
        }
        let junk = self.shared_flags();
        if junk.is_empty() {
            format!("screen {}/10", self.score)
        } else {
            format!("junk: {}", junk.join(", "))
        }
    }
}

/// A full verdict as stored on this machine: the screen and the model's
/// one-line reason, which only this machine's own surfaces show.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verdict {
    #[serde(flatten)]
    pub screen: Screen,
    pub reason: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(score: u8, flags: &[Flag]) -> Screen {
        Screen {
            score,
            flags: flags.to_vec(),
        }
    }

    #[test]
    fn private_and_deferred_follow_the_flags_and_the_score() {
        assert!(!screen(8, &[]).is_private());
        assert!(!screen(8, &[]).is_deferred());
        assert!(!screen(4, &[]).is_deferred());
        assert!(screen(3, &[]).is_deferred());
        assert!(screen(1, &[]).is_deferred());
        assert!(screen(9, &[Flag::Screenshot]).is_deferred());
        assert!(!screen(9, &[Flag::Screenshot]).is_private());
        for f in [Flag::Bathroom, Flag::Medical, Flag::Nudity, Flag::Id] {
            assert!(screen(9, &[f]).is_private(), "{f:?}");
            assert!(!screen(9, &[f]).is_deferred(), "{f:?} alone defers nothing");
        }
        assert!(screen(9, &[Flag::QrCode, Flag::Id]).is_private());
    }

    #[test]
    fn marks_never_name_a_private_flag() {
        assert_eq!(screen(9, &[Flag::Nudity]).mark(), "private");
        assert_eq!(
            screen(9, &[Flag::Receipt, Flag::Medical]).shared_flags(),
            ["receipt", "private"]
        );
        assert_eq!(
            screen(5, &[Flag::Screenshot, Flag::AppScreen]).mark(),
            "junk: screenshot, app-screen"
        );
        assert_eq!(screen(2, &[]).mark(), "screen 2/10");
        assert!(!screen(7, &[]).is_marked());
    }

    #[test]
    fn slugs_round_trip_through_serde() {
        for &f in Flag::MODEL {
            let json = serde_json::to_value(f).unwrap();
            assert_eq!(json, serde_json::Value::String(f.slug().into()));
            assert_eq!(serde_json::from_value::<Flag>(json).unwrap(), f);
        }
    }

    #[test]
    fn an_unknown_slug_reads_as_unrecognised_and_private() {
        let s: Screen =
            serde_json::from_str(r#"{"score":9,"flags":["selfie-with-id","screenshot"]}"#).unwrap();
        assert_eq!(s.flags, [Flag::Unrecognised, Flag::Screenshot]);
        assert!(s.is_private());
        assert!(!Flag::MODEL.contains(&Flag::Unrecognised));
    }

    #[test]
    fn a_verdict_flattens_its_screen() {
        let v = Verdict {
            screen: screen(2, &[Flag::Receipt]),
            reason: "a till receipt".into(),
        };
        let json = serde_json::to_value(&v).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"score": 2, "flags": ["receipt"], "reason": "a till receipt"})
        );
        assert_eq!(serde_json::from_value::<Verdict>(json).unwrap(), v);
    }
}
