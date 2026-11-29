//! Zero-shot "does this frame's content lie on its side, or upside down?"
//! from SigLIP.
//!
//! Phones filming with orientation lock on record clips whose container
//! metadata says upright while the picture lies on its side (sky at the left
//! or right edge). Metadata cannot reveal it; the pixels can. Each sampled
//! frame is embedded as it is and turned a quarter either way, and each of
//! the three is scored against fixed text prompts: how much more it looks
//! like "a photo turned on its side" than like "a normal photo". A frame
//! whose content is sideways scores high as it is and low once turned the
//! right way, so the turn that lowers the score most is the fix, and the
//! drop is the evidence.
//!
//! Measured on the real 325-asset trip library (92 videos, 8 of them
//! sideways) plus every upright clip turned a quarter as a synthetic
//! positive. Calibrating on three frames per clip, at a margin of
//! [`TURN_AT`] none of the 84 clips the eye called upright (one of them later
//! found upside down, below) was flagged, about 70% of the
//! synthetic positives were caught, and 2 of 92 picked the wrong direction.
//! Through the real embed pipeline (every sampled frame, 3-5 per clip) the
//! 8 real sideways clips were the top 8 by margin, all in the right
//! direction: 6 above [`TURN_AT`], the other 2 above [`HINT_AT`] along with
//! 2 upright clips. Single photos are not scored: one frame gave 10-20%
//! false positives.
//!
//! A clip whose content is upside down (a phone held the wrong way up, its
//! metadata upright) looks like neither: turning it a quarter leaves it on
//! its side. So each frame is also embedded turned 180° and scored against
//! "upside-down" prompts; the score it loses when turned is
//! [`SidewaysScores::upside_down`]. On the same trip library the clip means
//! of its 81 upright clips (92 less the 10 with a quarter-turn verdict and
//! the upside-down one) ranged from -0.040 to +0.0032, mean -0.023; its one
//! upside-down clip scored +0.022, and the sideways clips +0.002 to +0.0048.
//! That is all the evidence: a clip turned 180° scores exactly the negative
//! of its upright score (the two terms swap), so the 75 of 81 upright clips
//! at or below -[`FLIP_AT`] say their flipped copies would be caught, not
//! anything more. One real positive is thin; the thresholds should be
//! revisited as upside-down clips turn up.
//!
//! The prompts and thresholds are calibrated for one model only; scores
//! from another model mean nothing on this scale, so [`calibrated`] gates
//! them by model id.

/// Text the "sideways" direction is the mean of.
pub const SIDEWAYS_PROMPTS: [&str; 5] = [
    "a sideways rotated photo",
    "a photo rotated 90 degrees",
    "a photo turned on its side",
    "a rotated image",
    "an image rotated sideways",
];

/// Text the "upright" direction is the mean of.
pub const UPRIGHT_PROMPTS: [&str; 2] = ["an upright photo", "a normal photo"];

/// Text the "upside-down" direction is the mean of (against
/// [`UPRIGHT_PROMPTS`]).
pub const UPSIDE_DOWN_PROMPTS: [&str; 4] = [
    "an upside-down photo",
    "a photo turned upside down",
    "an image rotated 180 degrees",
    "an upside-down picture with the sky at the bottom",
];

/// The one model the thresholds below were measured with.
pub const CALIBRATED_MODEL: &str =
    "siglip2-base-patch16-256@d1114256522a37ffa257a0a58017348ab0058db2";

/// Margin at or above which a clip is turned automatically.
pub const TURN_AT: f32 = 0.006;

/// Margin above which a clip is flagged as possibly sideways.
pub const HINT_AT: f32 = 0.0;

/// Mean [`SidewaysScores::upside_down`] at or above which a clip is turned
/// 180° automatically.
pub const FLIP_AT: f32 = 0.01;

/// Mean upside-down score above which a clip is flagged as possibly upside
/// down: above every upright clip and every sideways clip measured (+0.0032
/// and +0.0048; sideways clips get the quarter-turn verdict first anyway).
pub const FLIP_HINT_AT: f32 = 0.005;

/// Whether `model_id`'s scores can be read with [`TURN_AT`] / [`HINT_AT`].
pub fn calibrated(model_id: &str) -> bool {
    model_id == CALIBRATED_MODEL
}

/// One frame's sideways score as it is, turned 90° clockwise and turned 90°
/// counter-clockwise: mean similarity to [`SIDEWAYS_PROMPTS`] minus mean
/// similarity to [`UPRIGHT_PROMPTS`]. Higher = looks more sideways.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SidewaysScores {
    pub as_is: f32,
    pub cw: f32,
    pub ccw: f32,
    /// How much more upside down the frame looks as it is than turned 180°
    /// ([`UPSIDE_DOWN_PROMPTS`] against [`UPRIGHT_PROMPTS`]). Higher = more
    /// likely upside down; upright frames score below zero.
    pub upside_down: f32,
}

/// What a clip's averaged scores say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Verdict {
    /// The clockwise turn that stands it upright: 90, 180 or 270.
    pub turn_cw: u16,
    /// At or above [`TURN_AT`] (a quarter turn) or [`FLIP_AT`] (a half
    /// turn): safe to apply without a human looking.
    pub confident: bool,
}

impl SidewaysScores {
    /// The mean of several frames' scores (one clip); None for no frames or
    /// any non-finite score.
    pub fn mean(frames: &[SidewaysScores]) -> Option<SidewaysScores> {
        if frames.is_empty() {
            return None;
        }
        let n = frames.len() as f32;
        let m = SidewaysScores {
            as_is: frames.iter().map(|f| f.as_is).sum::<f32>() / n,
            cw: frames.iter().map(|f| f.cw).sum::<f32>() / n,
            ccw: frames.iter().map(|f| f.ccw).sum::<f32>() / n,
            upside_down: frames.iter().map(|f| f.upside_down).sum::<f32>() / n,
        };
        m.row().map(|_| m)
    }

    /// The scores as a database row stores them (as is, cw, ccw, upside
    /// down); None when any is not finite, which is stored as "not scored"
    /// rather than refused, so a bad score never fails the frame it belongs to.
    pub fn row(&self) -> Option<[f32; 4]> {
        let r = [self.as_is, self.cw, self.ccw, self.upside_down];
        r.iter().all(|x| x.is_finite()).then_some(r)
    }

    /// The scores of a stored row (see [`SidewaysScores::row`]).
    pub fn from_row([as_is, cw, ccw, upside_down]: [f32; 4]) -> SidewaysScores {
        SidewaysScores {
            as_is,
            cw,
            ccw,
            upside_down,
        }
    }

    /// The turn these scores call for. A confident quarter turn wins, then
    /// a confident half turn, then a quarter-turn hint (drop above
    /// [`HINT_AT`]), then a half-turn hint (above [`FLIP_HINT_AT`]). Ties
    /// between the quarter turns are no evidence for either.
    pub fn verdict(&self) -> Option<Verdict> {
        // A tie, or a NaN, is evidence for neither quarter turn.
        let quarter = match self.cw.partial_cmp(&self.ccw) {
            Some(std::cmp::Ordering::Less) => Some((90, self.as_is - self.cw)),
            Some(std::cmp::Ordering::Greater) => Some((270, self.as_is - self.ccw)),
            _ => None,
        }
        .filter(|&(_, margin)| margin > HINT_AT)
        .map(|(turn_cw, margin)| Verdict {
            turn_cw,
            confident: margin >= TURN_AT,
        });
        let half = (self.upside_down > FLIP_HINT_AT).then_some(Verdict {
            turn_cw: 180,
            confident: self.upside_down >= FLIP_AT,
        });
        match (quarter, half) {
            (Some(q), _) if q.confident => Some(q),
            (_, Some(h)) if h.confident => Some(h),
            (q, h) => q.or(h),
        }
    }
}

/// A prompt direction in embedding space: the mean of the `toward` prompts'
/// embeddings ([`SIDEWAYS_PROMPTS`] or [`UPSIDE_DOWN_PROMPTS`]) minus the
/// mean of the [`UPRIGHT_PROMPTS`] ones. A frame's score is its dot product
/// with this.
pub(crate) fn direction(toward: &[Vec<f32>], upright: &[Vec<f32>]) -> Vec<f32> {
    let mean = |vs: &[Vec<f32>]| -> Vec<f32> {
        let mut m = vec![0f32; vs[0].len()];
        for v in vs {
            for (a, b) in m.iter_mut().zip(v) {
                *a += b / vs.len() as f32;
            }
        }
        m
    };
    let (s, u) = (mean(toward), mean(upright));
    s.iter().zip(&u).map(|(a, b)| a - b).collect()
}

pub(crate) fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(as_is: f32, cw: f32, ccw: f32) -> SidewaysScores {
        SidewaysScores {
            as_is,
            cw,
            ccw,
            upside_down: -0.02,
        }
    }

    fn flipped(upside_down: f32, sideways: SidewaysScores) -> SidewaysScores {
        SidewaysScores {
            upside_down,
            ..sideways
        }
    }

    #[test]
    fn an_upside_down_clip_turns_half_way() {
        let upright = s(0.002, 0.010, 0.009);
        let v = |turn_cw, confident| Some(Verdict { turn_cw, confident });
        assert_eq!(flipped(0.022, upright).verdict(), v(180, true));
        assert_eq!(flipped(0.007, upright).verdict(), v(180, false), "a hint");
        assert_eq!(
            flipped(0.003, upright).verdict(),
            None,
            "upright clips reach +0.003"
        );
        // A confident quarter turn beats a half-turn hint, and a quarter-turn
        // hint loses to a confident half turn.
        let sideways = s(0.010, 0.012, 0.002);
        assert_eq!(flipped(0.007, sideways).verdict(), v(270, true));
        let leaning = s(0.004, 0.006, 0.001);
        assert_eq!(flipped(0.022, leaning).verdict(), v(180, true));
        assert_eq!(
            flipped(0.007, leaning).verdict(),
            v(270, false),
            "hints: quarter first"
        );
    }

    #[test]
    fn verdict_picks_the_turn_that_lowers_the_score_most() {
        assert_eq!(
            s(0.010, 0.012, 0.002).verdict(),
            Some(Verdict {
                turn_cw: 270,
                confident: true
            })
        );
        assert_eq!(
            s(0.010, 0.002, 0.012).verdict(),
            Some(Verdict {
                turn_cw: 90,
                confident: true
            })
        );
        // Below TURN_AT but above HINT_AT: a hint, not a turn.
        assert_eq!(
            s(0.004, 0.006, 0.001).verdict(),
            Some(Verdict {
                turn_cw: 270,
                confident: false
            })
        );
    }

    #[test]
    fn upright_frames_and_ties_get_no_verdict() {
        // Turning makes it look MORE sideways: upright.
        assert_eq!(s(0.002, 0.010, 0.009).verdict(), None);
        assert_eq!(s(0.005, 0.003, 0.003).verdict(), None);
        assert_eq!(s(0.005, 0.005, 0.009).verdict(), None, "no drop");
    }

    #[test]
    fn mean_averages_frames_and_refuses_nothing_or_nan() {
        let m = SidewaysScores::mean(&[s(0.0, 1.0, 2.0), s(1.0, 2.0, 3.0)]).unwrap();
        assert_eq!(m, s(0.5, 1.5, 2.5));
        assert!(SidewaysScores::mean(&[]).is_none());
        assert!(SidewaysScores::mean(&[s(f32::NAN, 0.0, 0.0)]).is_none());
    }

    #[test]
    fn a_non_finite_score_is_no_row() {
        assert_eq!(s(0.1, 0.2, 0.3).row(), Some([0.1, 0.2, 0.3, -0.02]));
        assert_eq!(
            SidewaysScores::from_row([0.1, 0.2, 0.3, -0.02]),
            s(0.1, 0.2, 0.3)
        );
        assert_eq!(flipped(f32::NAN, s(0.1, 0.2, 0.3)).row(), None);
        assert_eq!(s(0.1, f32::NAN, 0.3).row(), None);
        assert_eq!(s(f32::INFINITY, 0.2, 0.3).row(), None);
    }

    #[test]
    fn only_the_measured_model_is_calibrated() {
        assert!(calibrated(CALIBRATED_MODEL));
        assert!(!calibrated(
            "siglip2-so400m-patch14-384@8ecf3f2bbb135bec33f4bb721c11479bf6a8a254"
        ));
    }

    #[test]
    fn direction_is_mean_sideways_minus_mean_upright() {
        let d = direction(&[vec![1.0, 0.0], vec![0.0, 1.0]], &[vec![1.0, 1.0]]);
        assert_eq!(d, vec![-0.5, -0.5]);
        assert_eq!(dot(&d, &[2.0, 0.0]), -1.0);
    }
}
