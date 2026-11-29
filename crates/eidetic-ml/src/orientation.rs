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
//! `base`'s `turn_at` none of the 84 clips the eye called upright (one of them later
//! found upside down, below) was flagged, about 70% of the
//! synthetic positives were caught, and 2 of 92 picked the wrong direction.
//! Through the real embed pipeline (every sampled frame, 3-5 per clip) the
//! 8 real sideways clips were the top 8 by margin, all in the right
//! direction: 6 above `turn_at`, the other 2 above `hint_at` along with
//! 2 upright clips. With base, single photos are not scored: one frame gave 10-20%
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
//! at or below -`flip_at` say their flipped copies would be caught, not
//! anything more. One real positive is thin; the thresholds should be
//! revisited as upside-down clips turn up.
//!
//! The thresholds are per model ([`calibration`]), and the numbers above are
//! `base`'s. Scores from a model never measured mean nothing on these
//! scales, so [`calibrated`] gates them by model id.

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

/// How one model's scores are read: margins at or above `turn_at` turn a
/// clip a quarter automatically, above `hint_at` only flag it; mean
/// upside-down scores at or above `flip_at` turn it 180°, above
/// `flip_hint_at` only flag it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Calibration {
    pub turn_at: f32,
    pub hint_at: f32,
    pub flip_at: f32,
    pub flip_hint_at: f32,
}

/// `base`, the small model (`EIDETIC_MODEL=base`, the CPU option).
pub const BASE_MODEL: &str = "siglip2-base-patch16-256@d1114256522a37ffa257a0a58017348ab0058db2";

/// `so400m`, the default (ADR-0007).
pub const SO400M_MODEL: &str =
    "siglip2-so400m-patch14-384@8ecf3f2bbb135bec33f4bb721c11479bf6a8a254";

/// The models whose scores have been measured, with their thresholds. Both
/// were measured on the same 119 real clips (the 92-video trip library and
/// 27 iPhone 4K clips: 10 sideways, 1 upside down, 108 upright).
///
/// - `base`: the 10 sideways clips scored +0.0008 to +0.0121 and the upright
///   ones up to +0.0049, so they overlap: 4 upright clips sit above the
///   weakest sideways one, which only a person spotted. [`BASE_MODEL`]'s
///   `turn_at` stays above every upright clip; its `hint_at` (0) flags more
///   than it should. Upside down: +0.022 against at most +0.0031.
/// - `so400m` separates both: sideways +0.0041 to +0.0247 against at most
///   +0.0034 upright (a thin gap, so `hint_at` sits between them), upside
///   down +0.043 against at most -0.0085 upright and +0.0035 sideways (a
///   sideways clip reads a little upside down too), so `flip_hint_at` sits
///   above the sideways clips.
///
/// Each entry holds the video thresholds, then the photo thresholds when one
/// frame is reliable enough to judge. Photos (so400m only): the 233-photo trip library ranked by quarter-turn
/// margin and checked by eye. The 12 photos at or above +0.0163 were all
/// sideways; the strongest upright ones, a cat and a dog, scored +0.0151.
/// `turn_at` sits at 0.018, a little clear of them (11 of the 12 turn, the
/// 12th is hinted): one library, no held-out check, so expect the odd false
/// turn elsewhere; it shows in the cut list and `reel edit --rotate` undoes it. Between 0.006
/// and 0.016 most were sideways, mixed with pets and flat-lays shot from
/// above, which have no upright, so they only get hints. No photo was upside
/// down, and flat-lays reach +0.007 upside down, so photos turn 180° only
/// at `flip_at` and get no half-turn hints. base's single-frame scores gave
/// 10-20% false positives, so its photos are not checked.
const CALIBRATIONS: [(&str, Calibration, Option<Calibration>); 2] = [
    (
        BASE_MODEL,
        Calibration {
            turn_at: 0.006,
            hint_at: 0.0,
            flip_at: 0.01,
            flip_hint_at: 0.005,
        },
        None,
    ),
    (
        SO400M_MODEL,
        Calibration {
            turn_at: 0.006,
            hint_at: 0.0035,
            flip_at: 0.02,
            flip_hint_at: 0.005,
        },
        Some(Calibration {
            turn_at: 0.018,
            hint_at: 0.006,
            flip_at: 0.02,
            flip_hint_at: 0.02,
        }),
    ),
];

/// The thresholds for `model_id`'s video scores; None for a model never
/// measured, whose scores mean nothing on these scales.
pub fn calibration(model_id: &str) -> Option<Calibration> {
    CALIBRATIONS
        .iter()
        .find(|(id, ..)| *id == model_id)
        .map(|&(_, c, _)| c)
}

/// The thresholds for one photo's scores under `model_id`; None when the
/// model's single-frame scores were too noisy to use (base) or unmeasured.
pub fn photo_calibration(model_id: &str) -> Option<Calibration> {
    CALIBRATIONS
        .iter()
        .find(|(id, ..)| *id == model_id)
        .and_then(|&(.., p)| p)
}

/// Whether `model_id`'s scores can be read at all (see [`calibration`]).
pub fn calibrated(model_id: &str) -> bool {
    calibration(model_id).is_some()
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
    /// At or above the model's `turn_at` (a quarter turn) or `flip_at` (a
    /// half turn): safe to apply without a human looking.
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

    /// The turn these scores call for, read with model calibration `c`: of
    /// the quarter turn (margin above `hint_at`) and the half turn (score
    /// above `flip_hint_at`), the one whose score is the larger multiple of
    /// its turning threshold, confident at 1x or more. Ties between the
    /// quarter turns are no evidence for either.
    pub fn verdict(&self, c: &Calibration) -> Option<Verdict> {
        // A tie, or a NaN, is evidence for neither quarter turn.
        let quarter = match self.cw.partial_cmp(&self.ccw) {
            Some(std::cmp::Ordering::Less) => Some((90, self.as_is - self.cw)),
            Some(std::cmp::Ordering::Greater) => Some((270, self.as_is - self.ccw)),
            _ => None,
        }
        .filter(|&(_, margin)| margin > c.hint_at)
        .map(|(turn, margin)| (turn, margin / c.turn_at));
        let half = (self.upside_down > c.flip_hint_at).then(|| (180, self.upside_down / c.flip_at));
        // Each candidate as a multiple of its own threshold: the larger wins
        // (so400m reads an upside-down clip as somewhat sideways too, but
        // far more upside down), and it is confident from 1x up. An exact
        // tie goes to the half turn.
        [quarter, half]
            .into_iter()
            .flatten()
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(turn_cw, times)| Verdict {
                turn_cw,
                confident: times >= 1.0,
            })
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

    const BASE: Calibration = CALIBRATIONS[0].1;

    #[test]
    fn only_so400m_checks_photos() {
        assert!(photo_calibration(BASE_MODEL).is_none());
        let p = photo_calibration(SO400M_MODEL).expect("so400m photos are calibrated");
        // The upright cat at +0.0151 is a hint, a clearly sideways photo a turn.
        let dog = SidewaysScores {
            as_is: 0.02,
            cw: 0.03,
            ccw: 0.0049,
            upside_down: -0.011,
        };
        assert_eq!(
            dog.verdict(&p),
            Some(Verdict {
                turn_cw: 270,
                confident: false
            })
        );
        let sure = SidewaysScores {
            as_is: 0.025,
            cw: 0.03,
            ccw: 0.0037,
            upside_down: 0.0,
        };
        assert_eq!(
            sure.verdict(&p),
            Some(Verdict {
                turn_cw: 270,
                confident: true
            })
        );
        // A flat-lay reading a little upside down gets nothing.
        let flat = SidewaysScores {
            as_is: 0.0,
            cw: 0.01,
            ccw: 0.01,
            upside_down: 0.007,
        };
        assert_eq!(flat.verdict(&p), None);
    }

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
        assert_eq!(flipped(0.022, upright).verdict(&BASE), v(180, true));
        assert_eq!(
            flipped(0.007, upright).verdict(&BASE),
            v(180, false),
            "a hint"
        );
        assert_eq!(
            flipped(0.003, upright).verdict(&BASE),
            None,
            "upright clips reach +0.003"
        );
        // A confident quarter turn beats a half-turn hint, a confident half
        // turn beats a quarter-turn hint.
        let sideways = s(0.010, 0.012, 0.002);
        assert_eq!(flipped(0.007, sideways).verdict(&BASE), v(270, true));
        let leaning = s(0.004, 0.006, 0.001);
        assert_eq!(flipped(0.022, leaning).verdict(&BASE), v(180, true));
        assert_eq!(
            flipped(0.007, leaning).verdict(&BASE),
            v(180, false),
            "between hints, the stronger multiple: 0.7x against 0.5x"
        );
    }

    #[test]
    fn verdict_picks_the_turn_that_lowers_the_score_most() {
        assert_eq!(
            s(0.010, 0.012, 0.002).verdict(&BASE),
            Some(Verdict {
                turn_cw: 270,
                confident: true
            })
        );
        assert_eq!(
            s(0.010, 0.002, 0.012).verdict(&BASE),
            Some(Verdict {
                turn_cw: 90,
                confident: true
            })
        );
        // Below turn_at but above hint_at: a hint, not a turn.
        assert_eq!(
            s(0.004, 0.006, 0.001).verdict(&BASE),
            Some(Verdict {
                turn_cw: 270,
                confident: false
            })
        );
    }

    #[test]
    fn upright_frames_and_ties_get_no_verdict() {
        // Turning makes it look MORE sideways: upright.
        assert_eq!(s(0.002, 0.010, 0.009).verdict(&BASE), None);
        assert_eq!(s(0.005, 0.003, 0.003).verdict(&BASE), None);
        assert_eq!(s(0.005, 0.005, 0.009).verdict(&BASE), None, "no drop");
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
    fn only_measured_models_are_calibrated() {
        assert!(calibrated(BASE_MODEL));
        assert!(calibrated(SO400M_MODEL));
        assert!(!calibrated(
            "siglip2-large-patch16-384@257daa8df5100fdd0add12f4c2187aebf0beb409"
        ));
        assert!(!calibrated("siglip2-base-patch16-256@some-other-revision"));
    }

    /// so400m reads the real upside-down clip as somewhat sideways too
    /// (+0.0106, past turn_at) but far more upside down (+0.043, past
    /// flip_at): the half turn, which clears its bar by more, wins.
    #[test]
    fn the_turn_that_clears_its_bar_by_more_wins() {
        let c = calibration(SO400M_MODEL).unwrap();
        let v = |turn_cw| {
            Some(Verdict {
                turn_cw,
                confident: true,
            })
        };
        let upside_down = flipped(0.043, s(0.010, 0.012, -0.0006));
        assert_eq!(upside_down.verdict(&c), v(180));
        let sideways = flipped(0.021, s(0.030, 0.031, 0.0));
        assert_eq!(sideways.verdict(&c), v(270));
    }

    #[test]
    fn direction_is_mean_sideways_minus_mean_upright() {
        let d = direction(&[vec![1.0, 0.0], vec![0.0, 1.0]], &[vec![1.0, 1.0]]);
        assert_eq!(d, vec![-0.5, -0.5]);
        assert_eq!(dot(&d, &[2.0, 0.0]), -1.0);
    }
}
