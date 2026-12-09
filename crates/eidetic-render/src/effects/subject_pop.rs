//! The `subject-pop` effect: params, the background treatment's ffmpeg
//! filter, the person check and the fade timing.
//!
//! The person stays as filmed while the background behind them is blurred,
//! turned grey or dimmed. Inside the slot's panel sit the footage, then a
//! copy of the same segment that ffmpeg treated as a whole ([`filter`]),
//! faded in by opacity just after the slot opens, then the cutout of the
//! person (the foreground clip) on top. The treated copy is filtered with
//! the person still in it, so where the matte is soft (hair) a little of the
//! treated person can show around the cutout's edge.
//!
//! Whether a shot can take it is decided per frame from its matte
//! ([`person_fraction`], [`check_frame`]): there must be a person, and they
//! must leave some background to treat.

use super::named;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// What happens to the background behind the person.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Background {
    /// Soften it with a Gaussian blur.
    #[default]
    Blur,
    /// Take its colour out.
    Mono,
    /// Darken it.
    Dim,
}

/// The `subject-pop` effect's params.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubjectPopParams {
    /// blur, mono or dim (default blur): what happens to the background
    /// behind the person, who stays as filmed.
    #[serde(default, deserialize_with = "de_background")]
    pub background: Background,
    /// How strong the treatment is, 0 to 1 (default 0.6). 0 is the lightest
    /// treatment that still reads: blur a soft 4 px (at 1080 px on the
    /// frame's short side), mono half the colour left, dim 80% of the light
    /// kept. 1 is the strongest: blur 36 px, mono fully grey, dim 30% of the
    /// light kept.
    #[serde(default = "default_amount", deserialize_with = "de_amount")]
    #[schemars(range(min = 0.0, max = 1.0))]
    pub amount: f64,
}

fn default_amount() -> f64 {
    0.6
}

fn de_background<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Background, D::Error> {
    named(d, "background")
}

fn de_amount<'de, D: serde::Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
    named(d, "amount")
}

impl SubjectPopParams {
    /// Check every field.
    pub(super) fn checked(self) -> Result<Self, String> {
        if !(self.amount.is_finite() && (0.0..=1.0).contains(&self.amount)) {
            return Err(format!("amount {} is outside 0 to 1", self.amount));
        }
        Ok(self)
    }

    pub(super) fn describe(&self) -> String {
        let mode = match self.background {
            Background::Blur => "blur",
            Background::Mono => "mono",
            Background::Dim => "dim",
        };
        format!("{mode}, amount {:.2} [behind the person]", self.amount)
    }
}

// The amount maps linearly from the lightest treatment (0) to the
// strongest (1), per mode:
//
// - blur: Gaussian sigma BLUR_MIN..BLUR_MAX px at 1080 px on the frame's
//   short side, scaled with it ([`blur_sigma`]), so a preview at half size
//   and a landscape reel (1080 px tall) look as soft as a portrait one.
// - mono: saturation MONO_MIN..MONO_MAX, the share of the chroma kept
//   ([`saturation`]).
// - dim: brightness DIM_MIN..DIM_MAX, the share of the light above black
//   kept, chroma scaled with it so the colours darken rather than wash
//   out ([`brightness`]).
/// The blur's sigma at amount 0 and 1, px at 1080 px on the short side.
pub const BLUR_MIN: f64 = 4.0;
pub const BLUR_MAX: f64 = 36.0;
/// The saturation mono keeps at amount 0 and 1.
pub const MONO_MIN: f64 = 0.5;
pub const MONO_MAX: f64 = 0.0;
/// The brightness dim keeps at amount 0 and 1.
pub const DIM_MIN: f64 = 0.8;
pub const DIM_MAX: f64 = 0.3;

/// Black and the chroma midpoint in 10-bit limited range, the prepared
/// segments' `yuv422p10le`.
const Y_BLACK: u32 = 64;
const C_MID: u32 = 512;

/// From `a` at 0 to `b` at 1, each end exact.
fn lerp(a: f64, b: f64, p: f64) -> f64 {
    a * (1.0 - p) + b * p
}

/// The blur's Gaussian sigma for `amount` in a `width`x`height` frame, px.
pub fn blur_sigma(amount: f64, (width, height): (u32, u32)) -> f64 {
    lerp(BLUR_MIN, BLUR_MAX, amount) * f64::from(width.min(height)) / 1080.0
}

/// The share of the chroma mono keeps for `amount`.
pub fn saturation(amount: f64) -> f64 {
    lerp(MONO_MIN, MONO_MAX, amount)
}

/// The share of the light above black dim keeps for `amount`.
pub fn brightness(amount: f64) -> f64 {
    lerp(DIM_MIN, DIM_MAX, amount)
}

/// The ffmpeg filter chain that treats a prepared segment (`yuv422p10le`,
/// BT.709 limited range) of `size` as `p` asks. Nothing in it is random, so
/// the same segment treats the same on every run.
pub fn filter(p: &SubjectPopParams, size: (u32, u32)) -> String {
    let chain = match p.background {
        Background::Blur => format!("gblur=sigma={:.3}:steps=3", blur_sigma(p.amount, size)),
        Background::Mono => {
            let s = saturation(p.amount);
            format!("lutyuv=u='{C_MID}+(val-{C_MID})*{s:.4}':v='{C_MID}+(val-{C_MID})*{s:.4}'")
        }
        Background::Dim => {
            let f = brightness(p.amount);
            format!(
                "lutyuv=y='{Y_BLACK}+(val-{Y_BLACK})*{f:.4}':u='{C_MID}+(val-{C_MID})*{f:.4}':\
                 v='{C_MID}+(val-{C_MID})*{f:.4}'"
            )
        }
    };
    format!("format=yuv422p10le,{chain}")
}

/// When the treated background starts to fade in, seconds into the slot:
/// the shot opens as filmed.
pub const FADE_AT: f64 = 0.2;
/// How long the fade in takes, seconds.
pub const FADE_SECS: f64 = 0.4;

/// The share of a frame's matte that is the person: values at or above
/// [`super::text_behind::PERSON`].
pub fn person_fraction(matte: &[u8]) -> f64 {
    if matte.is_empty() {
        return 0.0;
    }
    let person = matte
        .iter()
        .filter(|&&v| v >= super::text_behind::PERSON)
        .count();
    person as f64 / matte.len() as f64
}

/// The least share of the frame the person must cover. club-busy.mp4 reads
/// about 0.06% under its stage light (the matte finds almost no one), a
/// speck that would pop nothing; 2% is a small figure in a wide shot.
/// selfie-sky.mp4's share is to be measured with the gated
/// `the_subject_pop_check_accepts_the_selfie_on_every_frame` test, which
/// prints it.
pub const MIN_PERSON: f64 = 0.02;
/// The most share of the frame the person may cover: past it too little
/// background is left for the treatment to show. A synthetic 540x960
/// person (head and shoulders to the frame's bottom) covers about 25%;
/// selfie-sky.mp4's close selfie is to be measured with the same gated test.
pub const MAX_PERSON: f64 = 0.85;

/// Why a shot cannot take a subject-pop.
#[derive(Debug, Clone, PartialEq)]
pub enum Refusal {
    /// The person covers `fraction` of the frame at `at` seconds, under
    /// `min`.
    NoPerson { at: f64, fraction: f64, min: f64 },
    /// The person covers `fraction` of the frame at `at` seconds, over
    /// `max`.
    FillsFrame { at: f64, fraction: f64, max: f64 },
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Refusal::NoPerson { at, fraction, min } => write!(
                f,
                "no person at {at:.2} s: person pixels cover {:.1}% of the frame; subject-pop \
                 needs at least {:.1}%",
                100.0 * fraction,
                100.0 * min
            ),
            Refusal::FillsFrame { at, fraction, max } => write!(
                f,
                "the person fills the frame at {at:.2} s: person pixels cover {:.1}% of the \
                 frame; at most {:.1}% leaves background to treat",
                100.0 * fraction,
                100.0 * max
            ),
        }
    }
}

/// Judge the frame at `at` seconds whose person covers `fraction` of it.
pub fn check_frame(at: f64, fraction: f64) -> Result<(), Refusal> {
    if fraction.is_nan() || fraction < MIN_PERSON {
        return Err(Refusal::NoPerson {
            at,
            fraction,
            min: MIN_PERSON,
        });
    }
    if fraction > MAX_PERSON {
        return Err(Refusal::FillsFrame {
            at,
            fraction,
            max: MAX_PERSON,
        });
    }
    Ok(())
}

/// Judge a shot from its frames' `(seconds into the slot, person
/// fraction)`: the first frame [`check_frame`] refuses refuses the shot.
pub fn check_shot(frames: &[(f64, f64)]) -> Result<(), Refusal> {
    frames
        .iter()
        .try_for_each(|&(at, fraction)| check_frame(at, fraction))
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: u32 = 540;
    const H: u32 = 960;

    /// The text-behind tests' person on the 540x960 grid: an elliptical
    /// head whose top is at y 470 and shoulders from 1.5 head heights below
    /// it to the bottom.
    fn person() -> Vec<u8> {
        let (cx, rx, ry) = (270.0, 60.0, 80.0);
        let cy = 470.0 + ry;
        let mut m = vec![0u8; (W * H) as usize];
        for y in 0..H {
            for x in 0..W {
                let (fx, fy) = (f64::from(x) + 0.5, f64::from(y) + 0.5);
                let head = ((fx - cx) / rx).powi(2) + ((fy - cy) / ry).powi(2) <= 1.0;
                let shoulders = fy >= cy + 1.5 * ry && (fx - cx).abs() <= 180.0;
                if head || shoulders {
                    m[(y * W + x) as usize] = 255;
                }
            }
        }
        m
    }

    /// A matte with the person over the first `share` of its rows.
    fn rows(share: f64) -> Vec<u8> {
        let n = (W * H) as usize;
        let on = (share * n as f64) as usize;
        (0..n).map(|i| if i < on { 255 } else { 0 }).collect()
    }

    fn at(frames: usize, matte: &[u8], bad: Option<(usize, &[u8])>) -> Vec<(f64, f64)> {
        (0..frames)
            .map(|i| {
                let m = match bad {
                    Some((j, b)) if j == i => b,
                    _ => matte,
                };
                (i as f64 * 0.4, person_fraction(m))
            })
            .collect()
    }

    #[test]
    fn a_person_shaped_matte_is_accepted() {
        let f = person_fraction(&person());
        assert!((0.2..0.3).contains(&f), "{f}");
        check_shot(&at(5, &person(), None)).unwrap();
        // Values just under the person threshold are background.
        let soft: Vec<u8> = person().iter().map(|&v| v / 2).collect();
        assert_eq!(person_fraction(&soft), 0.0);
    }

    #[test]
    fn an_empty_matte_is_no_person_with_the_time_the_value_and_the_limit() {
        let empty = vec![0u8; (W * H) as usize];
        let err = check_shot(&at(5, &person(), Some((2, &empty)))).unwrap_err();
        assert_eq!(
            err,
            Refusal::NoPerson {
                at: 0.8,
                fraction: 0.0,
                min: MIN_PERSON
            }
        );
        assert_eq!(
            err.to_string(),
            "no person at 0.80 s: person pixels cover 0.0% of the frame; subject-pop needs at \
             least 2.0%"
        );
        // A speck is not enough either.
        let err = check_frame(0.0, person_fraction(&rows(0.01))).unwrap_err();
        assert!(err.to_string().contains("cover 1.0% of the frame"), "{err}");
    }

    #[test]
    fn a_matte_over_almost_the_whole_frame_fills_it() {
        let err = check_shot(&at(5, &person(), Some((2, &rows(0.95))))).unwrap_err();
        let Refusal::FillsFrame { at, fraction, max } = err else {
            panic!("{err}")
        };
        assert_eq!((at, max), (0.8, MAX_PERSON));
        assert!((fraction - 0.95).abs() < 1e-3, "{fraction}");
        assert_eq!(
            err.to_string(),
            "the person fills the frame at 0.80 s: person pixels cover 95.0% of the frame; at \
             most 85.0% leaves background to treat"
        );
        // The first refused frame is named, whatever follows.
        let frames = [(0.0, 0.3), (0.4, 0.9), (0.8, 0.0)];
        assert!(matches!(
            check_shot(&frames),
            Err(Refusal::FillsFrame { at, .. }) if at == 0.4
        ));
    }

    #[test]
    fn the_amount_mapping_is_monotonic_in_each_mode_and_reaches_the_filter() {
        let amounts: Vec<f64> = (0..=10).map(|i| f64::from(i) / 10.0).collect();
        for w in amounts.windows(2) {
            let (a, b) = (w[0], w[1]);
            assert!(
                blur_sigma(b, (1080, 1920)) > blur_sigma(a, (1080, 1920)),
                "{a} {b}"
            );
            assert!(saturation(b) < saturation(a), "{a} {b}");
            assert!(brightness(b) < brightness(a), "{a} {b}");
        }
        assert_eq!(blur_sigma(0.0, (1080, 1920)), BLUR_MIN);
        assert_eq!(blur_sigma(1.0, (1080, 1920)), BLUR_MAX);
        // By the short side: a half-size preview and a landscape reel.
        assert_eq!(blur_sigma(1.0, (540, 960)), BLUR_MAX / 2.0);
        assert_eq!(blur_sigma(1.0, (1920, 1080)), BLUR_MAX);
        assert_eq!((saturation(1.0), brightness(1.0)), (MONO_MAX, DIM_MAX));
        for (bg, want) in [
            (
                Background::Blur,
                format!("gblur=sigma={:.3}", blur_sigma(0.6, (1080, 1920))),
            ),
            (Background::Mono, format!("*{:.4}", saturation(0.6))),
            (
                Background::Dim,
                format!("y='64+(val-64)*{:.4}'", brightness(0.6)),
            ),
        ] {
            let p = SubjectPopParams {
                background: bg,
                amount: 0.6,
            };
            let f = filter(&p, (1080, 1920));
            assert!(f.starts_with("format=yuv422p10le,"), "{f}");
            assert!(f.contains(&want), "{bg:?}: {f}");
        }
    }
}
