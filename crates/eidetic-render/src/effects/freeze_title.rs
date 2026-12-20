//! The `freeze-title` effect: params, the rules for its slot, the freeze
//! frame and the subtitle line.
//!
//! The reel's last shot freezes on one frame ([`freeze_frame`]) for the
//! slot's last `hold` seconds, a white flash marks the freeze, and the title
//! rises in behind the person matted from that frame. The title is a
//! text-behind-subject's line ([`FreezeTitleParams::text_behind`]): the same
//! layout (sized from the text's length and the safe zone's width, so it
//! never wraps), the same measures and refusals, judged on the one frozen
//! frame, and the same motion played from the freeze. The optional subtitle
//! is one small line at the bottom of the safe zone ([`subtitle_line`]),
//! drawn over the person, since under the title it would sit on the face.

use super::text_behind::{self, Line, TextBehindParams, check_drawable};
use super::{SlotSpan, colour, de_text, named, safe_zone};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::ops::RangeInclusive;

/// The longest title, in characters (after upper-casing too).
pub const MAX_TEXT: usize = 24;
/// The longest subtitle, in characters.
pub const MAX_SUBTITLE: usize = 30;
/// The seconds the freeze may hold.
pub const HOLDS: RangeInclusive<f64> = 1.0..=3.0;
/// The subtitle's largest size at 1080x1920, px.
pub const SUBTITLE_PX: f64 = 44.0;
/// The gap between the subtitle's baseline and the safe zone's bottom at
/// 1080x1920, px.
pub const SUBTITLE_MARGIN_PX: f64 = 24.0;

/// The `freeze-title` effect's params.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FreezeTitleParams {
    /// The title, 1-24 characters (trimmed), drawn upper-case on one line
    /// behind the person: usually the place name. Long titles are drawn
    /// smaller, never wrapped. Capitals of Latin (Vietnamese included),
    /// Greek and Cyrillic, digits, the space and . , ' ’ - – & · ! ? : / ( ) #.
    #[serde(deserialize_with = "de_text")]
    pub text: String,
    /// An optional small line (0-30 characters, upper-case; "" = none) that
    /// fades in at the bottom of the safe zone, over the person, e.g. the
    /// date or the region.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "de_subtitle"
    )]
    pub subtitle: Option<String>,
    /// The title's colour as #rrggbb (default #ffffff).
    #[serde(default = "default_colour", deserialize_with = "de_colour")]
    pub colour: String,
    /// The subtitle's colour as #rrggbb (default #ffd166).
    #[serde(default = "default_accent", deserialize_with = "de_accent")]
    pub accent: String,
    /// Seconds the freeze holds at the end of the slot, 1 to 3 (default
    /// 1.5). The slot must be at least this long after the transition into
    /// it.
    #[serde(default = "default_hold", deserialize_with = "de_hold")]
    #[schemars(range(min = 1.0, max = 3.0))]
    pub hold: f64,
}

fn default_colour() -> String {
    "#ffffff".into()
}

fn default_accent() -> String {
    "#ffd166".into()
}

fn default_hold() -> f64 {
    1.5
}

fn de_subtitle<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    named(d, "subtitle")
}

fn de_colour<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    named(d, "colour")
}

fn de_accent<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    named(d, "accent")
}

fn de_hold<'de, D: serde::Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
    named(d, "hold")
}

impl FreezeTitleParams {
    /// Trim, normalise and check every field.
    pub(super) fn checked(mut self) -> Result<Self, String> {
        self.text = self.text.trim().to_string();
        if self.text.is_empty() {
            return Err(format!(
                "text is empty; a freeze-title needs 1 to {MAX_TEXT} characters"
            ));
        }
        check_drawable("text", &self.text, MAX_TEXT)?;
        self.subtitle = self
            .subtitle
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if let Some(s) = &self.subtitle {
            check_drawable("subtitle", s, MAX_SUBTITLE)?;
        }
        self.colour = colour("colour", &self.colour)?;
        self.accent = colour("accent", &self.accent)?;
        if !(self.hold.is_finite() && HOLDS.contains(&self.hold)) {
            return Err(format!(
                "hold {} is outside {} to {} s",
                self.hold,
                HOLDS.start(),
                HOLDS.end()
            ));
        }
        Ok(self)
    }

    /// The title as a text-behind-subject draws it: the layout, the
    /// measures and the refusals are that effect's.
    pub fn text_behind(&self) -> TextBehindParams {
        TextBehindParams {
            text: self.text.clone(),
            kicker: None,
            colour: self.colour.clone(),
        }
    }

    /// The subtitle as drawn: upper-case; empty without one.
    pub fn subtitle_letters(&self) -> Vec<char> {
        self.subtitle
            .as_deref()
            .map(|s| s.to_uppercase().chars().collect())
            .unwrap_or_default()
    }

    pub(super) fn describe(&self) -> String {
        let sub = self
            .subtitle
            .as_ref()
            .map(|s| format!(" / {s:?}"))
            .unwrap_or_default();
        format!(
            "{:?}{sub} [freeze {:.2} s, behind the person, {}]",
            self.text, self.hold, self.colour
        )
    }

    /// Refuse a use ending on slot `last` (1-based) of the cut list `slots`
    /// that is not the reel's last, or whose hold does not fit the slot
    /// after the joint into it: the freeze holds the picture to the end, and
    /// a freeze inside a transition would hold a frame half faded in.
    pub fn check_slot(&self, last: usize, slots: &[SlotSpan]) -> Result<(), String> {
        let n = slots.len();
        if last != n {
            return Err(format!(
                "slot {last} is not the reel's last ({n} slots); a freeze-title ends the reel: \
                 put it on slot {n} or drop the slots after it"
            ));
        }
        let s = slots[last - 1];
        let room = s.secs - s.joint;
        // The same hair of slack as the limits: slot lengths are sums of
        // beat times.
        if self.hold > room + 1e-6 {
            let after = if s.joint > 0.0 {
                format!(" after the {:.2} s transition into it", s.joint)
            } else {
                String::new()
            };
            return Err(format!(
                "a hold of {:.2} s does not fit slot {last}, which shows {:.2} s{after}; make \
                 hold at most {:.2}, or lengthen the slot{}",
                self.hold,
                room,
                room.max(0.0),
                if s.joint > 0.0 {
                    " or make its transition a cut"
                } else {
                    ""
                }
            ));
        }
        Ok(())
    }
}

/// The frame (0-based, at `fps`) a slot shown for `visible` seconds freezes
/// on for a hold of `hold` seconds: `hold` before the slot's end, rounded to
/// a frame, and always one of its visible frames. The render's freeze, its
/// matte, the checks, and the composition's flash and title all use this
/// one frame.
pub fn freeze_frame(visible: f64, hold: f64, fps: u32) -> usize {
    let fps = f64::from(fps);
    let frames = ((visible * fps).round() as usize).max(1);
    let at = ((visible - hold) * fps).round().max(0.0) as usize;
    at.min(frames - 1)
}

/// The subtitle's line in a `size` frame, or None without one: upper-case
/// regular, [`SUBTITLE_PX`] scaled, or smaller so it fits the safe zone's
/// width, its baseline [`SUBTITLE_MARGIN_PX`] above the safe zone's bottom.
pub fn subtitle_line(p: &FreezeTitleParams, size: (u32, u32)) -> Option<Line> {
    let letters = p.subtitle_letters();
    if letters.is_empty() {
        return None;
    }
    let [_, _, _, y1] = safe_zone(size.0, size.1);
    let baseline = y1 - SUBTITLE_MARGIN_PX * text_behind::scale(size);
    Some(text_behind::small_line(
        &letters,
        SUBTITLE_PX,
        baseline,
        size,
    ))
}

#[cfg(test)]
mod tests {
    use super::super::text_behind::{FrameBand, Refusal, analysis_size, layout, measure};
    use super::*;
    use crate::inter_metrics;

    fn params(text: &str, subtitle: Option<&str>) -> FreezeTitleParams {
        FreezeTitleParams {
            text: text.into(),
            subtitle: subtitle.map(Into::into),
            colour: default_colour(),
            accent: default_accent(),
            hold: default_hold(),
        }
        .checked()
        .unwrap()
    }

    fn span(secs: f64, joint: f64) -> SlotSpan {
        SlotSpan {
            secs,
            cut_in: joint == 0.0,
            joint,
        }
    }

    #[test]
    fn the_freeze_frame_is_hold_before_the_end_and_always_visible() {
        assert_eq!(freeze_frame(3.0, 1.5, 30), 45);
        assert_eq!(freeze_frame(2.0, 1.5, 30), 15);
        // Rounded to a frame.
        assert_eq!(freeze_frame(2.01, 1.5, 30), 15);
        assert_eq!(freeze_frame(2.02, 1.5, 30), 16);
        // A hold as long as the slot freezes its first frame.
        assert_eq!(freeze_frame(1.5, 1.5, 30), 0);
        assert_eq!(freeze_frame(1.0, 3.0, 30), 0);
        // Never past the last visible frame.
        assert_eq!(freeze_frame(0.01, 0.0, 30), 0);
    }

    #[test]
    fn a_freeze_title_sits_on_the_last_slot_with_its_hold_after_the_joint() {
        let p = params("Goa", None);
        p.check_slot(3, &[span(1.0, 0.0), span(1.0, 0.0), span(2.0, 0.5)])
            .unwrap();
        p.check_slot(1, &[span(1.5, 0.0)]).unwrap();
        let err = p
            .check_slot(2, &[span(1.0, 0.0), span(2.0, 0.0), span(2.0, 0.0)])
            .unwrap_err();
        assert_eq!(
            err,
            "slot 2 is not the reel's last (3 slots); a freeze-title ends the reel: put it on \
             slot 3 or drop the slots after it"
        );
        let err = p
            .check_slot(2, &[span(1.0, 0.0), span(1.8, 0.5)])
            .unwrap_err();
        assert!(
            err.starts_with(
                "a hold of 1.50 s does not fit slot 2, which shows 1.30 s after the 0.50 s \
                 transition into it; make hold at most 1.30"
            ),
            "{err}"
        );
        assert!(err.ends_with("or make its transition a cut"), "{err}");
        let err = p.check_slot(1, &[span(1.2, 0.0)]).unwrap_err();
        assert!(
            err.starts_with("a hold of 1.50 s does not fit slot 1, which shows 1.20 s; make"),
            "{err}"
        );
    }

    #[test]
    fn titles_and_subtitles_stay_on_one_line_inside_the_safe_zone_and_shrink_with_length() {
        let cap = inter_metrics::cap_height();
        let letters = "ABCDEFGHIJKLMNOPQRSTUVWX";
        for (w, h) in [(1080, 1920), (540, 960), (1920, 1080)] {
            let [x0, y0, x1, y1] = safe_zone(w, h);
            // A head low enough to leave every title its widest size.
            let head = y0 + 0.6 * (y1 - y0);
            let mut last = (f64::INFINITY, f64::INFINITY);
            for n in 1..=MAX_TEXT {
                let sub: String = letters.chars().cycle().take(n + 6).collect();
                let p = params(&letters[..n], Some(&sub));
                let why = format!("{n} letters at {w}x{h}");
                let pl = layout(&p.text_behind(), head, (w, h)).expect(&why);
                // One baseline, every letter inside the safe zone's width.
                let [bx0, by0, bx1, by1] = pl.bbox;
                assert!(bx0 >= x0 - 1e-9 && bx1 <= x1 + 1e-9, "{why}: {pl:?}");
                assert!(
                    by0 >= y0 - 1e-9 && (by1 - pl.baseline).abs() < 1e-9,
                    "{why}"
                );
                assert_eq!(pl.letters.len(), n, "{why}");
                let line = subtitle_line(&p, (w, h)).unwrap();
                let (first, end) = (line.letters[0].1, line.letters.last().unwrap().1);
                assert!(first >= x0 - 1e-9 && end < x1, "{why}: {line:?}");
                assert!(line.baseline <= y1, "{why}");
                assert!(line.baseline - cap * line.size > pl.baseline, "{why}");
                // Longer never draws larger.
                assert!(
                    pl.size <= last.0 + 1e-9 && line.size <= last.1 + 1e-9,
                    "{why}"
                );
                last = (pl.size, line.size);
            }
            assert!(last.0 < text_behind::MAX_PX * text_behind::scale((w, h)));
        }
        assert!(subtitle_line(&params("Goa", None), (1080, 1920)).is_none());
    }

    const W: u32 = 540;
    const H: u32 = 960;

    /// A matte whose person is a solid block from row `top` down.
    fn person(top: u32) -> Vec<u8> {
        let mut m = vec![0u8; (W * H) as usize];
        for y in top..H {
            for x in 170..370 {
                m[(y * W + x) as usize] = 255;
            }
        }
        m
    }

    fn band(matte: &[u8]) -> FrameBand {
        let rgb = vec![180u8; (W * H * 3) as usize];
        measure(&rgb, matte, W, H)
    }

    #[test]
    fn the_freeze_frame_is_judged_like_a_text_behind_frame_naming_its_time() {
        assert_eq!(analysis_size(W, H), (W, H));
        let p = params("Goa", Some("March 2026"));
        let check = |b: FrameBand| text_behind::check_shot(&[(1.5, b)], &p.text_behind(), (W, H));
        assert_eq!(check(band(&person(470))).unwrap().head_top, 470.0);
        let err = check(band(&vec![0u8; (W * H) as usize])).unwrap_err();
        assert!(matches!(err, Refusal::NoPerson { .. }), "{err}");
        assert_eq!(
            err.to_string(),
            "no person at 1.50 s: no person pixels inside x 60-444"
        );
        let err = check(band(&person(150))).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.starts_with("head too close to the top at 1.50 s: the head top is at y 150"),
            "{msg}"
        );
        let need = text_behind::need(&p.text_behind(), (W, H));
        assert!(
            msg.ends_with(&format!("the text needs at least {need:.0} px")),
            "{msg}"
        );
    }

    #[test]
    fn bad_params_name_the_field_and_the_limit() {
        let check = |v: serde_json::Value| {
            serde_json::from_value::<FreezeTitleParams>(v)
                .map_err(|e| e.to_string())
                .and_then(FreezeTitleParams::checked)
                .unwrap_err()
        };
        for (v, want) in [
            (serde_json::json!({"text": " "}), "text is empty"),
            (
                serde_json::json!({"text": "x".repeat(25)}),
                "text is 25 characters; at most 24",
            ),
            (
                serde_json::json!({"text": "x", "subtitle": "s".repeat(31)}),
                "subtitle is 31 characters; at most 30",
            ),
            (
                serde_json::json!({"text": "x", "hold": 0.5}),
                "hold 0.5 is outside 1 to 3 s",
            ),
            (
                serde_json::json!({"text": "x", "hold": 3.5}),
                "hold 3.5 is outside 1 to 3 s",
            ),
            (
                serde_json::json!({"text": "x", "hold": "long"}),
                "hold: invalid type",
            ),
            (
                serde_json::json!({"text": "x", "accent": "gold"}),
                "accent \"gold\" is not a #rrggbb colour",
            ),
            (serde_json::json!({"text": "a+b"}), "text holds '+'"),
            (
                serde_json::json!({"text": "x", "kicker": "k"}),
                "unknown field `kicker`",
            ),
        ] {
            let got = check(v.clone());
            assert!(got.contains(want), "{v}: {got}");
        }
    }
}
