//! The `text-behind-subject` effect: params, the text band check, the
//! layout and the motion schedule.
//!
//! One line of heavy capitals sits behind the person in one shot: the slot's
//! panel, then the text, then a cutout of the person (the foreground clip)
//! on top. Placement comes from the head top, the highest row of person
//! pixels inside the safe zone's columns: the letters' baseline sits a
//! quarter of their cap height below it, so the head covers roughly their
//! lower quarter. Whether a shot can take the text is measured per frame on
//! a fixed analysis grid ([`analysis_size`]) from its matte and pixels
//! ([`measure`]), and decided over the shot ([`check_shot`]): every frame
//! needs a person, a plain band where the letters go, and room for them
//! below the safe zone's top.
//!
//! Units: [`FrameBand`] is in analysis-grid rows; [`layout`], [`need`],
//! [`Placement`] and every [`Refusal`] are in target-frame pixels. A grid
//! row `r` is target `y = r * height / grid_height`.

use super::{check_text, colour, de_text, named, safe_zone};
use crate::inter_metrics;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The longest text, in characters (after upper-casing too).
pub const MAX_TEXT: usize = 16;
/// The longest kicker, in characters.
pub const MAX_KICKER: usize = 30;

/// The `text-behind-subject` effect's params.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TextBehindParams {
    /// The text, 1-16 characters (trimmed), drawn upper-case on one line:
    /// usually the place name. Capitals of Latin (Vietnamese included),
    /// Greek and Cyrillic, digits, the space and . , ' ’ - – & · ! ? : / ( ) #.
    #[serde(deserialize_with = "de_text")]
    pub text: String,
    /// An optional small line above the text (0-30 characters, upper-case;
    /// "" = none), e.g. the region.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "de_kicker"
    )]
    pub kicker: Option<String>,
    /// The text's colour as #rrggbb (default #ffffff).
    #[serde(default = "default_colour", deserialize_with = "de_colour")]
    pub colour: String,
}

fn default_colour() -> String {
    "#ffffff".into()
}

fn de_kicker<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    named(d, "kicker")
}

fn de_colour<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    named(d, "colour")
}

impl TextBehindParams {
    /// Trim, normalise and check every field.
    pub(super) fn checked(mut self) -> Result<Self, String> {
        self.text = self.text.trim().to_string();
        if self.text.is_empty() {
            return Err(format!(
                "text is empty; text-behind-subject needs 1 to {MAX_TEXT} characters"
            ));
        }
        check_drawable("text", &self.text, MAX_TEXT)?;
        self.kicker = self
            .kicker
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if let Some(k) = &self.kicker {
            check_drawable("kicker", k, MAX_KICKER)?;
        }
        self.colour = colour("colour", &self.colour)?;
        Ok(self)
    }

    /// The text as drawn: upper-case.
    pub fn letters(&self) -> Vec<char> {
        self.text.to_uppercase().chars().collect()
    }

    /// The kicker as drawn: upper-case; empty without one.
    pub fn kicker_letters(&self) -> Vec<char> {
        self.kicker
            .as_deref()
            .map(|k| k.to_uppercase().chars().collect())
            .unwrap_or_default()
    }

    pub(super) fn describe(&self) -> String {
        let kicker = self
            .kicker
            .as_ref()
            .map(|k| format!(" / {k:?}"))
            .unwrap_or_default();
        format!(
            "{:?}{kicker} [behind the person, {}]",
            self.text, self.colour
        )
    }
}

/// [`check_text`] with `max`, then every upper-cased character in the
/// advance table (upper-casing can lengthen text: ß is SS): what the text
/// effects that lay their letters out in Rust can draw.
pub(super) fn check_drawable(field: &str, s: &str, max: usize) -> Result<(), String> {
    check_text(field, s, max)?;
    let upper = s.to_uppercase();
    let n = upper.chars().count();
    if n > max {
        return Err(format!(
            "{field} is {n} characters upper-cased ({upper:?}); at most {max}"
        ));
    }
    if let Some(c) = upper
        .chars()
        .find(|&c| inter_metrics::advances(c).is_none())
    {
        return Err(format!(
            "{field} holds {c:?} (U+{:04X}) upper-cased, which this effect cannot draw; \
             use capitals of Latin, Greek or Cyrillic letters, digits, the space and \
             . , ' ’ - – & · ! ? : / ( ) #",
            c as u32
        ));
    }
    Ok(())
}

// Type, at 1080x1920 (scaled by min(w/1080, h/1920) for other frames).
/// The largest text size, px.
pub const MAX_PX: f64 = 360.0;
/// The size the room check assumes the text needs at least, px.
pub const MIN_PX: f64 = 120.0;
/// The kicker's size, px.
pub const KICKER_PX: f64 = 34.0;
/// The gap between the kicker's baseline and the text's cap top, px.
pub const GAP_PX: f64 = 18.0;
/// The share of the safe zone's width the text may fill: the margin for
/// heavy glyphs whose ink overhangs their advance.
pub const FIT: f64 = 0.98;
/// Letter spacing, em: the text a touch tight, the kicker tracked out.
pub const TEXT_SPACING: f64 = -0.01;
pub const KICKER_SPACING: f64 = 0.12;
/// How much of the letters' cap height sits below the head top.
pub const TUCK: f64 = 0.25;

/// Where the text goes for one shot, in target-frame pixels.
#[derive(Debug, Clone, PartialEq)]
pub struct Placement {
    /// The text's font size.
    pub size: f64,
    /// The text's baseline (y).
    pub baseline: f64,
    /// Each letter and its left edge (x).
    pub letters: Vec<(char, f64)>,
    /// The kicker's font size, baseline and letters; None without one.
    pub kicker: Option<Line>,
    /// The head top the text was placed from (y).
    pub head_top: f64,
    /// The text's box (x0, y0, x1, y1): its advances by its cap height.
    pub bbox: [f64; 4],
}

/// One line of letters.
#[derive(Debug, Clone, PartialEq)]
pub struct Line {
    pub size: f64,
    pub baseline: f64,
    pub letters: Vec<(char, f64)>,
}

/// `min(w/1080, h/1920)`: how type scales with the frame.
pub(super) fn scale((w, h): (u32, u32)) -> f64 {
    (f64::from(w) / 1080.0).min(f64::from(h) / 1920.0)
}

/// The size of a small regular line of `letters` (tracked out by
/// [`KICKER_SPACING`]) in a `size` frame: `px` at 1080x1920, scaled, or
/// smaller when that would not fit [`FIT`] of the safe zone's width. Long
/// lines shrink; they never wrap.
fn small_size(letters: &[char], px: f64, size: (u32, u32)) -> f64 {
    let [x0, _, x1, _] = safe_zone(size.0, size.1);
    (px * scale(size)).min(FIT * (x1 - x0) / em_width(letters, true, KICKER_SPACING))
}

/// A small regular line of `letters` (see [`small_size`]) on `baseline`,
/// centred on the safe zone: the kicker, a freeze-title's subtitle.
pub(super) fn small_line(letters: &[char], px: f64, baseline: f64, size: (u32, u32)) -> Line {
    let [x0, _, x1, _] = safe_zone(size.0, size.1);
    let s = small_size(letters, px, size);
    Line {
        size: s,
        baseline,
        letters: place(letters, true, KICKER_SPACING, s, [x0, x1]),
    }
}

/// Seconds-free em widths of a line: the sum of advances plus spacing
/// between letters.
fn em_width(letters: &[char], regular: bool, spacing: f64) -> f64 {
    let adv: f64 = letters
        .iter()
        .map(|&c| {
            let (h, r) = inter_metrics::advances(c).unwrap_or((0.6, 0.6));
            if regular { r } else { h }
        })
        .sum();
    adv + spacing * letters.len().saturating_sub(1) as f64
}

/// The left edges of `letters` at `size`, centred on `[x0, x1]`.
fn place(
    letters: &[char],
    regular: bool,
    spacing: f64,
    size: f64,
    [x0, x1]: [f64; 2],
) -> Vec<(char, f64)> {
    let width = em_width(letters, regular, spacing) * size;
    let mut x = x0 + (x1 - x0 - width) / 2.0;
    letters
        .iter()
        .map(|&c| {
            let at = x;
            let (h, r) = inter_metrics::advances(c).unwrap_or((0.6, 0.6));
            x += ((if regular { r } else { h }) + spacing) * size;
            (c, at)
        })
        .collect()
}

/// The text's widest size, and the kicker's size and block (its cap height
/// plus the gap), for a `size` frame.
fn sizes(p: &TextBehindParams, size: (u32, u32)) -> (f64, Option<f64>, f64) {
    let s = scale(size);
    let [x0, _, x1, _] = safe_zone(size.0, size.1);
    let room = FIT * (x1 - x0);
    let wide = room / em_width(&p.letters(), false, TEXT_SPACING);
    let kicker = p.kicker_letters();
    if kicker.is_empty() {
        return (wide, None, 0.0);
    }
    let k = small_size(&kicker, KICKER_PX, size);
    (wide, Some(k), inter_metrics::cap_height() * k + GAP_PX * s)
}

/// The room, in target px, the text needs between the safe zone's top and
/// the head top: three quarters of its cap height at the smaller of
/// [`MIN_PX`] and its widest size, plus the kicker's block.
pub fn need(p: &TextBehindParams, size: (u32, u32)) -> f64 {
    let (wide, _, block) = sizes(p, size);
    (1.0 - TUCK) * inter_metrics::cap_height() * (MIN_PX * scale(size)).min(wide) + block
}

/// The placement for a shot whose highest head top is `head_top` (target
/// px) in a `size` frame, or None when that leaves less than [`need`].
pub fn layout(p: &TextBehindParams, head_top: f64, size: (u32, u32)) -> Option<Placement> {
    let s = scale(size);
    let [x0, y0, x1, _] = safe_zone(size.0, size.1);
    let cap = inter_metrics::cap_height();
    if !head_top.is_finite() || head_top - y0 < need(p, size) {
        return None;
    }
    let (wide, kicker_size, block) = sizes(p, size);
    let tall = (head_top - y0 - block) / ((1.0 - TUCK) * cap);
    let text = (MAX_PX * s).min(wide).min(tall);
    let baseline = head_top + TUCK * cap * text;
    let letters = place(&p.letters(), false, TEXT_SPACING, text, [x0, x1]);
    let width = em_width(&p.letters(), false, TEXT_SPACING) * text;
    let left = x0 + (x1 - x0 - width) / 2.0;
    let kicker = kicker_size.map(|_| {
        small_line(
            &p.kicker_letters(),
            KICKER_PX,
            baseline - cap * text - GAP_PX * s,
            size,
        )
    });
    Some(Placement {
        size: text,
        baseline,
        letters,
        kicker,
        head_top,
        bbox: [left, baseline - cap * text, left + width, baseline],
    })
}

/// When things happen, in seconds from the slot's reel start.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Motion {
    /// When the first letter starts to rise.
    pub start: f64,
    /// Between one letter's start and the next one's.
    pub stagger: f64,
    /// How long one letter takes to rise and fade in.
    pub rise: f64,
    /// When the kicker starts to fade in, and for how long.
    pub kicker_at: f64,
    pub kicker_secs: f64,
    /// When everything starts to leave, and for how long; it is gone at
    /// the slot's visible end.
    pub exit_at: f64,
    pub exit_secs: f64,
}

// The nominal timing (seconds).
const START: f64 = 0.3;
const STAGGER: f64 = 0.06;
const RISE: f64 = 0.75;
const KICKER_DELAY: f64 = 0.35;
const KICKER_SECS: f64 = 0.5;
const EXIT: f64 = 0.25;
/// How long everything stays landed before the exit.
pub const HOLD: f64 = 0.25;

impl Motion {
    /// When the last letter has landed.
    pub fn text_landed(&self, letters: usize) -> f64 {
        self.start + self.stagger * letters.saturating_sub(1) as f64 + self.rise
    }

    /// When the kicker has landed.
    pub fn kicker_landed(&self) -> f64 {
        self.kicker_at + self.kicker_secs
    }
}

/// The motion of `letters` letters (and a kicker, if `kicker`) over a slot
/// shown for `visible` seconds: the nominal timing, all of it but the exit
/// sped up by the same factor when it would not land [`HOLD`] before the
/// exit.
pub fn motion(visible: f64, letters: usize, kicker: bool) -> Motion {
    let text = START + STAGGER * letters.saturating_sub(1) as f64 + RISE;
    let land = if kicker {
        text.max(START + KICKER_DELAY + KICKER_SECS)
    } else {
        text
    };
    let f = ((visible - EXIT - HOLD) / land).clamp(0.0, 1.0);
    Motion {
        start: START * f,
        stagger: STAGGER * f,
        rise: RISE * f,
        kicker_at: (START + KICKER_DELAY) * f,
        kicker_secs: KICKER_SECS * f,
        exit_at: visible - EXIT,
        exit_secs: EXIT,
    }
}

/// The analysis grid for a `width`x`height` frame: 960 rows, and the width
/// that keeps the aspect, rounded to even. The busy limit means the same at
/// every render size on it.
pub fn analysis_size(width: u32, height: u32) -> (u32, u32) {
    let w = (f64::from(width) * 960.0 / f64::from(height.max(1)) / 2.0).round() as u32 * 2;
    (w.max(2), 960)
}

/// Matte values at or above this are the person.
pub const PERSON: u8 = 128;

/// One frame's measures on the analysis grid.
#[derive(Debug, Clone, PartialEq)]
pub struct FrameBand {
    /// The topmost grid row holding person pixels inside the safe zone's
    /// columns; None when there is no person there.
    pub head_top: Option<u32>,
    /// Per grid row, over the safe zone's columns: the sum of the
    /// background's luma gradient (|∂x L| + |∂y L|, BT.709, 0..255) and how
    /// many background pixels it sums. A pixel is background when it and
    /// both its forward neighbours are not the person.
    pub rows: Vec<(f64, u32)>,
}

/// Measure one frame on the analysis grid: `rgb` (3 bytes per pixel) and
/// `matte` (1 byte per pixel), both `w`x`h` (see [`analysis_size`]).
pub fn measure(rgb: &[u8], matte: &[u8], w: u32, h: u32) -> FrameBand {
    let (w, h) = (w as usize, h as usize);
    assert_eq!(rgb.len(), w * h * 3, "rgb is {w}x{h}");
    assert_eq!(matte.len(), w * h, "matte is {w}x{h}");
    let [x0, _, x1, _] = safe_zone(w as u32, h as u32);
    let (c0, c1) = (x0.round() as usize, (x1.round() as usize).min(w));
    let luma = |i: usize| {
        0.2126 * f64::from(rgb[3 * i])
            + 0.7152 * f64::from(rgb[3 * i + 1])
            + 0.0722 * f64::from(rgb[3 * i + 2])
    };
    let person = |i: usize| matte[i] >= PERSON;
    // A row is the head's when it holds a run of person pixels, not a
    // stray one, and the person is more than a speck of the frame.
    let min_row = 2.max((c1 - c0) / 100);
    let mut head_top = None;
    let mut total = 0usize;
    let mut rows = vec![(0.0, 0u32); h];
    for (y, row) in rows.iter_mut().enumerate() {
        let in_row = (c0..c1).filter(|&x| person(y * w + x)).count();
        total += in_row;
        if head_top.is_none() && in_row >= min_row {
            head_top = Some(y as u32);
        }
        if y + 1 >= h {
            continue;
        }
        let (mut sum, mut n) = (0.0, 0u32);
        for x in c0..c1.min(w - 1) {
            let i = y * w + x;
            if person(i) || person(i + 1) || person(i + w) {
                continue;
            }
            let l = luma(i);
            sum += (luma(i + 1) - l).abs() + (luma(i + w) - l).abs();
            n += 1;
        }
        *row = (sum, n);
    }
    if total * 200 < w * h {
        head_top = None;
    }
    FrameBand { head_top, rows }
}

/// The edge measure above which the band is busy: mean |∂x L| + |∂y L| over
/// its background pixels on the analysis grid. Synthetic 540x960 frames read
/// 0 for a flat sky, 0.27 for a 0→255 vertical gradient and 32.1 for a
/// 16 px black and white checkerboard; 8 sits between plain skies and walls
/// and anything a viewer would read the letters against with effort. On
/// real footage (selfie-sky.mp4, every 0.2 s) open sky with clouds read
/// 1.5-3.9 and its first frame, with a tree across the band, 9.4. The same
/// shot with a club's dark stage panel, lights and flags over the sky read
/// only 3.4, so busy scenes that are mostly dark pass; the limit is not
/// calibrated beyond these. (club-busy.mp4 itself is refused earlier: the
/// matte finds no one in its light.)
pub const BUSY_LIMIT: f64 = 8.0;
/// The share of the band that must be background for it to be judged; a
/// band that is nearly all person has nothing behind the letters to judge.
const MIN_BACKGROUND: f64 = 0.05;

/// Why a shot cannot take the text.
#[derive(Debug, Clone, PartialEq)]
pub enum Refusal {
    /// No person inside the safe zone's columns at `at` seconds.
    NoPerson { at: f64, x0: f64, x1: f64 },
    /// The head top (y) leaves less than `need` px below the safe top.
    TooClose {
        at: f64,
        head_top: f64,
        safe_top: f64,
        need: f64,
    },
    /// The band behind the letters reads `measure`, over `limit`.
    Busy { at: f64, measure: f64, limit: f64 },
    /// The head top moves from `from` to `to` (y) over the shot, more than
    /// the letters' height `limit`.
    Moving { from: f64, to: f64, limit: f64 },
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Refusal::NoPerson { at, x0, x1 } => write!(
                f,
                "no person at {at:.2} s: no person pixels inside x {x0:.0}-{x1:.0}"
            ),
            Refusal::TooClose {
                at,
                head_top,
                safe_top,
                need,
            } => {
                let room = head_top - safe_top;
                let place = if room >= 0.0 {
                    format!("{room:.0} px below the safe zone's top (y {safe_top:.0})")
                } else {
                    format!(
                        "{:.0} px above the safe zone's top (y {safe_top:.0})",
                        -room
                    )
                };
                write!(
                    f,
                    "head too close to the top at {at:.2} s: the head top is at y {head_top:.0}, \
                     {place}; the text needs at least {need:.0} px"
                )
            }
            Refusal::Busy { at, measure, limit } => write!(
                f,
                "the band above the head is busy at {at:.2} s: edge measure {measure:.1}, the \
                 limit is {limit:.1} (open sky or a plain wall reads under it)"
            ),
            Refusal::Moving { from, to, limit } => write!(
                f,
                "the head moves too much: its top drops from y {from:.0} to y {to:.0} ({:.0} px) \
                 over the shot; the limit is the letters' height, {limit:.0} px",
                to - from
            ),
        }
    }
}

/// The per-frame part of [`check_shot`] for the frame at `at` seconds: a
/// person, and room below the safe top for its head top, which it returns
/// in target px. The first frame refused here is the one `check_shot`
/// refuses, whatever the frames after it hold.
pub fn frame_head_top(
    at: f64,
    band: &FrameBand,
    p: &TextBehindParams,
    size: (u32, u32),
) -> Result<f64, Refusal> {
    let (w, h) = size;
    let [x0, safe_top, x1, _] = safe_zone(w, h);
    let (_, rows) = analysis_size(w, h);
    assert_eq!(
        band.rows.len(),
        rows as usize,
        "bands are on the analysis grid"
    );
    let Some(top) = band.head_top else {
        return Err(Refusal::NoPerson { at, x0, x1 });
    };
    let head_top = f64::from(top) * f64::from(h) / f64::from(rows);
    let need = need(p, size);
    if head_top - safe_top < need {
        return Err(Refusal::TooClose {
            at,
            head_top,
            safe_top,
            need,
        });
    }
    Ok(head_top)
}

/// Decide whether a shot can take `p` in a `size` frame from its frames'
/// measures (`(seconds into the slot, band)`, on the grid for `size`). Per
/// frame ([`frame_head_top`]): a person, and room below the safe top for
/// its head top. The text
/// is placed once, at the highest head top, so it stays put for the whole
/// shot; then, per frame, the band where those letters sit (from the
/// kicker's top, or the text's, to the baseline) must be plain, and the
/// head top must stay within the letters' height over the shot.
pub fn check_shot(
    frames: &[(f64, FrameBand)],
    p: &TextBehindParams,
    size: (u32, u32),
) -> Result<Placement, Refusal> {
    let (w, h) = size;
    let [x0, safe_top, x1, _] = safe_zone(w, h);
    let (cols, rows) = analysis_size(w, h);
    let to_px = f64::from(h) / f64::from(rows);
    let need = need(p, size);
    let tops = frames
        .iter()
        .map(|(at, band)| frame_head_top(*at, band, p, size))
        .collect::<Result<Vec<f64>, Refusal>>()?;
    let high = tops.iter().copied().fold(f64::INFINITY, f64::min);
    let low = tops.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let placement = layout(p, high, size).ok_or(Refusal::TooClose {
        at: 0.0,
        head_top: high,
        safe_top,
        need,
    })?;
    // The rows behind the placed letters, judged in every frame: a frame
    // whose head sits lower still has the letters where they were placed.
    let from = placement.kicker.as_ref().map_or(placement.bbox[1], |k| {
        k.baseline - inter_metrics::cap_height() * k.size
    });
    let (r0, r1) = (
        (from.max(safe_top) / to_px).floor() as usize,
        (placement.baseline / to_px).ceil() as usize,
    );
    let cols = f64::from(cols) * (x1 - x0) / f64::from(w);
    for (at, band) in frames {
        let (sum, n, all) = band.rows[r0.min(band.rows.len())..r1.min(band.rows.len())]
            .iter()
            .fold((0.0, 0u64, 0u64), |(s, n, all), &(rs, rn)| {
                (s + rs, n + u64::from(rn), all + 1)
            });
        if n as f64 >= MIN_BACKGROUND * all as f64 * cols && n > 0 {
            let measure = sum / n as f64;
            if measure > BUSY_LIMIT {
                return Err(Refusal::Busy {
                    at: *at,
                    measure,
                    limit: BUSY_LIMIT,
                });
            }
        }
    }
    // Past a spread of the letters' height, at the head's lowest the
    // letters float a full letter above it and no longer read as behind.
    let limit = inter_metrics::cap_height() * placement.size;
    if low - high > limit {
        return Err(Refusal::Moving {
            from: high,
            to: low,
            limit,
        });
    }
    Ok(placement)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(text: &str, kicker: Option<&str>) -> TextBehindParams {
        TextBehindParams {
            text: text.into(),
            kicker: kicker.map(Into::into),
            colour: "#ffffff".into(),
        }
        .checked()
        .unwrap()
    }

    const W: u32 = 540;
    const H: u32 = 960;

    /// A person-shaped matte on the 540x960 grid: an elliptical head whose
    /// top is at `top`, and shoulders from 1.5 head heights below it to the
    /// bottom.
    fn person(top: u32) -> Vec<u8> {
        let (cx, rx, ry) = (270.0, 60.0, 80.0);
        let cy = f64::from(top) + ry;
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

    /// A frame of `w`x`h` whose pixel at (x, y) is grey `f(x, y)`.
    fn frame(w: u32, h: u32, f: impl Fn(u32, u32) -> u8) -> Vec<u8> {
        (0..h)
            .flat_map(|y| (0..w).map(move |x| (x, y)))
            .flat_map(|(x, y)| {
                let v = f(x, y);
                [v, v, v]
            })
            .collect()
    }

    fn flat() -> Vec<u8> {
        frame(W, H, |_, _| 180)
    }

    fn gradient() -> Vec<u8> {
        frame(W, H, |_, y| (u32::from(u8::MAX) * y / (H - 1)) as u8)
    }

    /// A 16 px black and white checkerboard over rows 0-600, flat below.
    fn checkerboard() -> Vec<u8> {
        frame(W, H, |x, y| {
            if y < 600 && (x / 16 + y / 16) % 2 == 0 {
                255
            } else if y < 600 {
                0
            } else {
                180
            }
        })
    }

    fn shot(rgb: &[u8], matte: &[u8], frames: usize) -> Vec<(f64, FrameBand)> {
        let band = measure(rgb, matte, W, H);
        (0..frames)
            .map(|i| (i as f64 * 0.4, band.clone()))
            .collect()
    }

    /// The mean edge measure over every background pixel of rows 150-450.
    fn mean(rgb: &[u8], matte: &[u8]) -> f64 {
        let b = measure(rgb, matte, W, H);
        let (s, n) = b.rows[150..450]
            .iter()
            .fold((0.0, 0u32), |(s, n), &(a, c)| (s + a, n + c));
        s / f64::from(n)
    }

    #[test]
    fn the_measures_of_the_synthetic_skies_are_the_ones_the_limit_is_set_between() {
        let m = person(470);
        let (f, g, c) = (
            mean(&flat(), &m),
            mean(&gradient(), &m),
            mean(&checkerboard(), &m),
        );
        eprintln!("flat {f:.2}, gradient {g:.2}, checkerboard {c:.2}");
        assert_eq!(f, 0.0);
        assert!((g - 0.27).abs() < 0.01, "{g}");
        assert!((c - 32.1).abs() < 0.05, "{c}");
        assert!(g < BUSY_LIMIT && c > BUSY_LIMIT);
    }

    #[test]
    fn the_head_top_is_the_first_row_of_person_inside_the_safe_columns() {
        let band = measure(&flat(), &person(470), W, H);
        assert_eq!(band.head_top, Some(470));
        // Person pixels outside x 60-444 (the safe columns at 540) do not count.
        let mut m = person(470);
        for y in 100..200 {
            for x in 0..50 {
                m[(y * W + x) as usize] = 255;
            }
        }
        assert_eq!(measure(&flat(), &m, W, H).head_top, Some(470));
        // A speck is not a person.
        let mut speck = vec![0u8; (W * H) as usize];
        for y in 300..310 {
            for x in 200..210 {
                speck[(y * W + x) as usize] = 255;
            }
        }
        assert_eq!(measure(&flat(), &speck, W, H).head_top, None);
    }

    #[test]
    fn a_person_under_a_flat_or_gradient_sky_is_accepted() {
        let p = params("SKY", None);
        for rgb in [flat(), gradient()] {
            let pl = check_shot(&shot(&rgb, &person(470), 5), &p, (W, H)).unwrap();
            assert_eq!(pl.head_top, 470.0);
        }
    }

    #[test]
    fn a_checkerboard_band_is_refused_as_busy_with_the_value_and_the_limit() {
        let p = params("SKY", None);
        let err = check_shot(&shot(&checkerboard(), &person(470), 5), &p, (W, H)).unwrap_err();
        let Refusal::Busy { at, measure, limit } = err else {
            panic!("{err}")
        };
        assert_eq!((at, limit), (0.0, BUSY_LIMIT));
        assert!(measure > 25.0, "{measure}");
        let msg = err.to_string();
        assert!(
            msg.starts_with("the band above the head is busy at 0.00 s"),
            "{msg}"
        );
        assert!(msg.contains(&format!("edge measure {measure:.1}")), "{msg}");
        assert!(msg.contains("the limit is 8.0"), "{msg}");
    }

    /// The letters are placed once, at the highest head; a frame whose head
    /// sits lower is judged where those letters are, not where its own
    /// head would put them, so clutter behind their upper part is caught.
    #[test]
    fn every_frame_is_judged_behind_the_letters_as_placed() {
        let p = params("SKY", None);
        let high = check_shot(&shot(&flat(), &person(400), 1), &p, (W, H)).unwrap();
        let top = high.bbox[1].floor() as u32;
        // 40 rows lower: inside the letters' height, so not too much movement.
        let low = person(440);
        let busy = frame(W, H, |x, y| {
            if (top..top + 40).contains(&y) && (x / 16 + y / 16) % 2 == 0 {
                255
            } else if (top..top + 40).contains(&y) {
                0
            } else {
                180
            }
        });
        let frames = vec![
            (0.0, measure(&flat(), &person(400), W, H)),
            (0.4, measure(&busy, &low, W, H)),
        ];
        let err = check_shot(&frames, &p, (W, H)).unwrap_err();
        let Refusal::Busy { at, .. } = err else {
            panic!("{err}")
        };
        assert_eq!(at, 0.4);
    }

    #[test]
    fn a_head_at_the_safe_top_is_refused_as_too_close_with_the_numbers() {
        let p = params("SKY", None);
        let err = check_shot(&shot(&flat(), &person(150), 3), &p, (W, H)).unwrap_err();
        let Refusal::TooClose {
            head_top,
            safe_top,
            need,
            ..
        } = err
        else {
            panic!("{err}")
        };
        assert_eq!((head_top, safe_top), (150.0, 144.0));
        let want = 0.75 * inter_metrics::cap_height() * 60.0;
        assert!((need - want).abs() < 1e-9, "{need} {want}");
        let msg = err.to_string();
        assert!(
            msg.starts_with("head too close to the top at 0.00 s"),
            "{msg}"
        );
        assert!(
            msg.contains("the head top is at y 150, 6 px below the safe zone's top (y 144)"),
            "{msg}"
        );
        assert!(
            msg.contains(&format!("the text needs at least {need:.0} px")),
            "{msg}"
        );
        // Above the safe top.
        let err = check_shot(&shot(&flat(), &person(120), 1), &p, (W, H)).unwrap_err();
        assert!(
            err.to_string().contains("24 px above the safe zone's top"),
            "{err}"
        );
    }

    #[test]
    fn an_empty_matte_is_no_person() {
        let p = params("SKY", None);
        let none = vec![0u8; (W * H) as usize];
        let err = check_shot(&shot(&flat(), &none, 2), &p, (W, H)).unwrap_err();
        assert!(matches!(err, Refusal::NoPerson { .. }), "{err}");
        assert_eq!(
            err.to_string(),
            "no person at 0.00 s: no person pixels inside x 60-444"
        );
    }

    #[test]
    fn a_head_that_moves_more_than_the_letters_height_is_refused() {
        let p = params("SKY", None);
        let rgb = flat();
        let frames = vec![
            (0.0, measure(&rgb, &person(300), W, H)),
            (1.0, measure(&rgb, &person(600), W, H)),
        ];
        let err = check_shot(&frames, &p, (W, H)).unwrap_err();
        let Refusal::Moving { from, to, limit } = err else {
            panic!("{err}")
        };
        assert_eq!((from, to), (300.0, 600.0));
        assert!(limit < 300.0, "{limit}");
        assert!(
            err.to_string()
                .contains("drops from y 300 to y 600 (300 px)"),
            "{err}"
        );
        // A small sway is fine, and the text is placed at the highest head.
        let frames = vec![
            (0.0, measure(&rgb, &person(470), W, H)),
            (1.0, measure(&rgb, &person(490), W, H)),
        ];
        assert_eq!(check_shot(&frames, &p, (W, H)).unwrap().head_top, 470.0);
    }

    #[test]
    fn grid_rows_scale_to_the_target_frame() {
        // A 1080x1920 target measured on its 540x960 grid: grid row 470 is
        // target y 940, and the refusals speak target pixels.
        assert_eq!(analysis_size(1080, 1920), (540, 960));
        let p = params("SKY", None);
        let pl = check_shot(&shot(&flat(), &person(470), 2), &p, (1080, 1920)).unwrap();
        assert_eq!(pl.head_top, 940.0);
        let err = check_shot(&shot(&flat(), &person(150), 1), &p, (1080, 1920)).unwrap_err();
        assert!(
            err.to_string()
                .contains("the head top is at y 300, 12 px below the safe zone's top (y 288)"),
            "{err}"
        );
        assert_eq!(analysis_size(1920, 1080), (1706, 960));
    }

    #[test]
    fn the_layout_fits_the_safe_zone_and_tucks_a_quarter_under_the_head() {
        let cap = inter_metrics::cap_height();
        for (w, h) in [(1080, 1920), (540, 960)] {
            let s = (f64::from(w) / 1080.0).min(f64::from(h) / 1920.0);
            let [x0, y0, x1, _] = safe_zone(w, h);
            for text in ["SAPA", "ABCDEFGHIJKLMNOP", "W", "Đà Lạt"] {
                for kicker in [None, Some("Lào Cai, Vietnam")] {
                    let p = params(text, kicker);
                    for head in [0.45, 0.6] {
                        let ht = head * f64::from(h);
                        let pl = layout(&p, ht, (w, h)).unwrap();
                        let [bx0, by0, bx1, by1] = pl.bbox;
                        let why = format!("{text:?} {kicker:?} at {w}x{h}, head {ht}: {pl:?}");
                        assert!(bx0 >= x0 - 1e-9 && bx1 <= x1 + 1e-9, "{why}");
                        assert!(pl.size <= MAX_PX * s + 1e-9, "{why}");
                        let tuck = (pl.baseline - ht) / (cap * pl.size);
                        assert!((tuck - 0.25).abs() < 0.01, "{why}");
                        assert!((by1 - by0 - cap * pl.size).abs() < 1e-9, "{why}");
                        assert!(by0 >= y0 - 1e-9, "{why}");
                        if let Some(k) = &pl.kicker {
                            assert!(k.baseline - cap * k.size >= y0 - 1e-9, "{why}");
                            assert!(k.baseline < by0, "{why}");
                            let last = k.letters.last().unwrap();
                            assert!(k.letters[0].1 >= x0 && last.1 < x1, "{why}");
                        }
                        // Letters left to right, inside the box.
                        assert!(pl.letters.windows(2).all(|l| l[0].1 < l[1].1), "{why}");
                        assert!((pl.letters[0].1 - bx0).abs() < 1e-9, "{why}");
                    }
                }
            }
        }
        // A short word with room takes the largest size.
        let pl = layout(&params("I", None), 1100.0, (1080, 1920)).unwrap();
        assert_eq!(pl.size, MAX_PX);
        // Centred on the safe zone (x 120-888), not the frame.
        assert_eq!(pl.letters, [('I', 504.0 - 0.5 * 576.0 / 2048.0 * 360.0)]);
        // Lower-case and ß are drawn upper-case.
        assert_eq!(
            params("straße", None).letters().iter().collect::<String>(),
            "STRASSE"
        );
    }

    #[test]
    fn the_motion_lands_before_the_exit_and_keeps_its_timing_when_there_is_room() {
        for n in 1..=16 {
            for kicker in [false, true] {
                for visible in [1.5, 2.25, 6.0] {
                    let m = motion(visible, n, kicker);
                    let why = format!("{n} letters, kicker {kicker}, {visible} s: {m:?}");
                    assert!(m.text_landed(n) <= m.exit_at - HOLD + 1e-9, "{why}");
                    if kicker {
                        assert!(m.kicker_landed() <= m.exit_at - HOLD + 1e-9, "{why}");
                        assert!(m.kicker_at > m.start, "{why}");
                    }
                    assert!((m.exit_at + m.exit_secs - visible).abs() < 1e-12, "{why}");
                    assert_eq!(m.exit_secs, 0.25, "{why}");
                }
            }
        }
        let m = motion(6.0, 4, true);
        assert_eq!((m.start, m.stagger, m.rise), (START, STAGGER, RISE));
        assert!(
            (m.kicker_at - 0.65).abs() < 1e-12 && m.kicker_secs == 0.5,
            "{m:?}"
        );
        let m = motion(1.5, 16, false);
        assert!((m.rise - 0.75 * 1.0 / 1.95).abs() < 1e-9, "{m:?}");
        assert!((m.text_landed(16) - 1.0).abs() < 1e-9, "{m:?}");
    }

    #[test]
    fn bad_params_name_the_field_and_the_limit() {
        let check = |v: serde_json::Value| {
            serde_json::from_value::<TextBehindParams>(v)
                .map_err(|e| e.to_string())
                .and_then(TextBehindParams::checked)
                .unwrap_err()
        };
        for (v, want) in [
            (serde_json::json!({"text": ""}), "text is empty"),
            (
                serde_json::json!({"text": "x".repeat(17)}),
                "text is 17 characters; at most 16",
            ),
            (
                serde_json::json!({"text": "ßßßßßßßßß"}),
                "text is 18 characters upper-cased",
            ),
            (
                serde_json::json!({"text": "x", "kicker": "k".repeat(31)}),
                "kicker is 31 characters; at most 30",
            ),
            (
                serde_json::json!({"text": "x", "size": 3}),
                "unknown field `size`",
            ),
            (
                serde_json::json!({"text": "x", "colour": "red"}),
                "colour \"red\" is not a #rrggbb colour",
            ),
            (
                serde_json::json!({"text": "a+b"}),
                "text holds '+' (U+002B) upper-cased",
            ),
            (serde_json::json!({"text": "中"}), "text holds '中'"),
            (serde_json::json!({"text": 3}), "text: invalid type"),
        ] {
            let got = check(v.clone());
            assert!(got.contains(want), "{v}: {got}");
        }
    }
}
