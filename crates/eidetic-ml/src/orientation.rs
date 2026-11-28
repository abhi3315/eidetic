//! Zero-shot "does this frame's content lie on its side?" from SigLIP.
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
//! [`TURN_AT`] no upright clip of the 84 was flagged, about 70% of the
//! synthetic positives were caught, and 2 of 92 picked the wrong direction.
//! Through the real embed pipeline (every sampled frame, 3-5 per clip) the
//! 8 real sideways clips were the top 8 by margin, all in the right
//! direction: 6 above [`TURN_AT`], the other 2 above [`HINT_AT`] along with
//! 2 upright clips. Single photos are not scored: one frame gave 10-20%
//! false positives.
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

/// The one model the thresholds below were measured with.
pub const CALIBRATED_MODEL: &str =
    "siglip2-base-patch16-256@d1114256522a37ffa257a0a58017348ab0058db2";

/// Margin at or above which a clip is turned automatically.
pub const TURN_AT: f32 = 0.006;

/// Margin above which a clip is flagged as possibly sideways.
pub const HINT_AT: f32 = 0.0;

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
}

/// What a clip's averaged scores say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Verdict {
    /// The clockwise turn that stands it upright: 90 or 270.
    pub turn_cw: u16,
    /// At or above [`TURN_AT`]: safe to apply without a human looking.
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
        };
        [m.as_is, m.cw, m.ccw]
            .iter()
            .all(|x| x.is_finite())
            .then_some(m)
    }

    /// The scores as a database row stores them (as is, cw, ccw); None when
    /// any is not finite, which is stored as "not scored" rather than
    /// refused, so a bad score never fails the frame it belongs to.
    pub fn row(&self) -> Option<[f32; 3]> {
        let r = [self.as_is, self.cw, self.ccw];
        r.iter().all(|x| x.is_finite()).then_some(r)
    }

    /// The turn these scores call for, if the drop is above [`HINT_AT`].
    /// Ties go to no verdict: an equal score either way is no evidence.
    pub fn verdict(&self) -> Option<Verdict> {
        let (turn_cw, turned) = if self.cw < self.ccw {
            (90, self.cw)
        } else if self.ccw < self.cw {
            (270, self.ccw)
        } else {
            return None;
        };
        let margin = self.as_is - turned;
        (margin > HINT_AT).then_some(Verdict {
            turn_cw,
            confident: margin >= TURN_AT,
        })
    }
}

/// The sideways-minus-upright direction in embedding space: mean of the
/// [`SIDEWAYS_PROMPTS`] embeddings minus mean of the [`UPRIGHT_PROMPTS`]
/// ones. A frame's score is its dot product with this.
pub(crate) fn direction(sideways: &[Vec<f32>], upright: &[Vec<f32>]) -> Vec<f32> {
    let mean = |vs: &[Vec<f32>]| -> Vec<f32> {
        let mut m = vec![0f32; vs[0].len()];
        for v in vs {
            for (a, b) in m.iter_mut().zip(v) {
                *a += b / vs.len() as f32;
            }
        }
        m
    };
    let (s, u) = (mean(sideways), mean(upright));
    s.iter().zip(&u).map(|(a, b)| a - b).collect()
}

pub(crate) fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(as_is: f32, cw: f32, ccw: f32) -> SidewaysScores {
        SidewaysScores { as_is, cw, ccw }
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
        assert_eq!(s(0.1, 0.2, 0.3).row(), Some([0.1, 0.2, 0.3]));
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
