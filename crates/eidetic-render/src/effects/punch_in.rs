//! The `punch-in` effect: params, the hits and the zoom's moves.
//!
//! Inside each covered slot the footage zooms in on the music's beats. The
//! hits are worked out here from the reel's beat grid ([`hits`]) and turned
//! into a list of moves ([`moves`]) that the composition writes as data; the
//! effect's module only interpolates between them. The zoom is a CSS scale
//! of 1 or more about a point inside the frame, so the picture always
//! covers its panel: no edge of it ever shows.

use super::{SlotSpan, named};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// How a hit moves the footage.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Style {
    /// On each hit the footage zooms in fast (0.06 s) and eases back out to
    /// its size before the next hit: a beat you can see.
    #[default]
    Pulse,
    /// Hits alternate: the first snaps in (0.08 s) and holds, the next snaps
    /// back out and holds, and so on: a cut-like jump between two framings.
    Punch,
}

/// The `punch-in` effect's params.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PunchInParams {
    /// pulse or punch (default pulse). pulse: each hit zooms in fast and
    /// eases back out before the next one. punch: hits alternate, snapping in
    /// and holding, then snapping back out and holding.
    #[serde(default, deserialize_with = "de_style")]
    pub style: Style,
    /// How far a hit zooms in, 1.04 to 1.30 (default 1.12). 1.04 is a nudge
    /// you feel more than see, 1.12 a clear punch, 1.30 a hard one that
    /// crops the frame's edges noticeably.
    #[serde(default = "default_scale", deserialize_with = "de_scale")]
    #[schemars(range(min = 1.04, max = 1.30))]
    pub scale: f64,
    /// A hit on every Nth beat after each slot's cut: 1, 2 or 4 (default 2).
    /// 1 hits every beat (busy), 2 every other beat, 4 once a bar on 4/4
    /// music. Counted from the cut, which is already the slot's accent, and
    /// never within 0.15 s of the slot's end: a slot of four beats gets 3, 1
    /// and 0 hits with 1, 2 and 4, so 4 needs slots longer than a bar.
    #[serde(default = "default_every", deserialize_with = "de_every")]
    #[schemars(extend("enum" = [1, 2, 4]))]
    pub every: u32,
}

fn default_scale() -> f64 {
    1.12
}

fn default_every() -> u32 {
    2
}

fn de_style<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Style, D::Error> {
    named(d, "style")
}

fn de_scale<'de, D: serde::Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
    named(d, "scale")
}

fn de_every<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u32, D::Error> {
    named(d, "every")
}

/// The scales a hit may zoom to.
const SCALES: std::ops::RangeInclusive<f64> = 1.04..=1.30;

impl PunchInParams {
    /// Check every field.
    pub(super) fn checked(self) -> Result<Self, String> {
        if !(self.scale.is_finite() && SCALES.contains(&self.scale)) {
            return Err(format!("scale {} is outside 1.04 to 1.30", self.scale));
        }
        if !matches!(self.every, 1 | 2 | 4) {
            return Err(format!("every {} is not 1, 2 or 4", self.every));
        }
        Ok(self)
    }

    pub(super) fn describe(&self) -> String {
        let style = match self.style {
            Style::Pulse => "pulse",
            Style::Punch => "punch",
        };
        format!(
            "{style}, {:.2}x on {} [zoom on the beats]",
            self.scale,
            nth(self.every)
        )
    }
}

/// `every beat`, `every 2nd beat`, `every 4th beat`: the counts
/// [`PunchInParams::checked`] accepts.
fn nth(every: u32) -> String {
    match every {
        1 => "every beat".into(),
        2 => "every 2nd beat".into(),
        n => format!("every {n}th beat"),
    }
}

/// A beat this close after a slot's cut is the cut's own (a retime can move
/// a cut a hair off its beat), so it is never a hit: the cut already is the
/// accent.
pub const ON_CUT: f64 = 0.05;
/// No hit lands this close to a slot's end: the zoom would be cut off by
/// the next slot before it reads.
pub const END_MARGIN: f64 = 0.15;
/// Pulse: the zoom in takes this long, expo-out.
pub const PULSE_IN_SECS: f64 = 0.06;
/// Pulse: the footage is back to its size by this share of the gap to the
/// next hit (or the slot's end), power3-out, so it rests before the next one.
pub const PULSE_BACK_SHARE: f64 = 0.6;
/// Punch: each snap in or out takes this long, expo-out.
pub const PUNCH_SECS: f64 = 0.08;

/// The hits in a slot that starts at `start` (reel seconds) and is on screen
/// for `secs`: of the `beats` (reel seconds, ascending) after its cut, every
/// `every`th, counted from the cut, that lands at least [`END_MARGIN`]
/// before its end.
pub fn hits(beats: &[f64], start: f64, secs: f64, every: u32) -> Vec<f64> {
    let last = start + secs - END_MARGIN;
    beats
        .iter()
        .copied()
        .filter(|&b| b > start + ON_CUT)
        .enumerate()
        .take_while(|&(_, b)| b <= last + 1e-9)
        .filter(|&(k, _)| (k as u32 + 1).is_multiple_of(every))
        .map(|(_, b)| b)
        .collect()
}

/// How a move eases.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Ease {
    ExpoOut,
    Power3Out,
}

/// One change of the footage's scale: from `from` at `at` (reel seconds) to
/// `to` over `secs`. Neither ease overshoots, so the scale stays between the
/// two.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Move {
    pub at: f64,
    pub secs: f64,
    pub from: f64,
    pub to: f64,
    pub ease: Ease,
}

/// The moves a slot's `hits` (from [`hits`]) make under `p`, `end` being the
/// slot's visible end (reel seconds). Each move ends by the next hit (or
/// `end`), and every scale lies between 1 and `p.scale`.
pub fn moves(p: &PunchInParams, hits: &[f64], end: f64) -> Vec<Move> {
    let next = |n: usize| hits.get(n + 1).copied().unwrap_or(end);
    let mut out = Vec::new();
    match p.style {
        Style::Pulse => {
            for (n, &h) in hits.iter().enumerate() {
                let back = h + PULSE_BACK_SHARE * (next(n) - h);
                let rise = PULSE_IN_SECS.min((back - h) / 2.0);
                out.push(Move {
                    at: h,
                    secs: rise,
                    from: 1.0,
                    to: p.scale,
                    ease: Ease::ExpoOut,
                });
                out.push(Move {
                    at: h + rise,
                    secs: back - h - rise,
                    from: p.scale,
                    to: 1.0,
                    ease: Ease::Power3Out,
                });
            }
        }
        Style::Punch => {
            let mut at = 1.0;
            for (n, &h) in hits.iter().enumerate() {
                let to = if at == 1.0 { p.scale } else { 1.0 };
                out.push(Move {
                    at: h,
                    secs: PUNCH_SECS.min(next(n) - h),
                    from: at,
                    to,
                    ease: Ease::ExpoOut,
                });
                at = to;
            }
        }
    }
    out
}

/// Why a punch-in has nothing to zoom on: the reel has no beat grid.
pub const NO_GRID: &str = "punch-in zooms on the music's beats, and this reel has no beat grid \
    (it has no music, or its track has no steady beat): plan the reel with music, or remove the \
    effect";

/// Why a punch-in over slots `first..=last` gets no hit: `every` and each
/// slot's count of beats that could be hits (`beats_in`, those after its cut
/// and before its end margin), with what to change.
pub fn no_hits(first: usize, last: usize, every: u32, beats_in: &[usize]) -> String {
    let counts = beats_in
        .iter()
        .map(usize::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "no slot gets a hit: a hit lands on {} after a slot's cut and at least {END_MARGIN} s \
         before its end, and slots {first}-{last} hold {counts} such beat(s); use every 1 or 2, \
         or longer slots",
        nth(every)
    )
}

/// The hits a punch-in with `every` gets over the 1-based slots
/// `first..=last` of a cut list of `slots`, each slot starting where the
/// slots before it end, as the render counts them; or, when none of them
/// gets one, why ([`no_hits`]). The range must lie inside `slots`.
pub fn range_hits(
    beats: &[f64],
    slots: &[SlotSpan],
    first: usize,
    last: usize,
    every: u32,
) -> Result<usize, String> {
    let mut start: f64 = slots[..first - 1].iter().map(|s| s.secs).sum();
    let mut got = 0;
    let mut beats_in = Vec::new();
    for s in &slots[first - 1..last] {
        got += hits(beats, start, s.secs, every).len();
        beats_in.push(hits(beats, start, s.secs, 1).len());
        start += s.secs;
    }
    if got == 0 {
        return Err(no_hits(first, last, every, &beats_in));
    }
    Ok(got)
}

#[cfg(test)]
mod tests {
    use super::*;
    use eidetic_ingest::beats::{BeatGrid, Tracker};

    /// A beat every 0.5 s from 0 to `until`.
    fn grid(until: f64) -> Vec<f64> {
        (0..)
            .map(|i| f64::from(i) * 0.5)
            .take_while(|&b| b <= until + 1e-9)
            .collect()
    }

    fn params(style: Style, every: u32) -> PunchInParams {
        PunchInParams {
            style,
            scale: 1.2,
            every,
        }
    }

    fn near(a: &[f64], b: &[f64]) -> bool {
        a.len() == b.len() && a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-9)
    }

    #[test]
    fn hits_are_the_beats_inside_a_slot_every_nth_from_its_cut() {
        let beats = grid(20.0);
        // A 4 s slot from 2 s: beats 2.5..=5.5 after the cut; 6.0 is its end.
        let every = |n| hits(&beats, 2.0, 4.0, n);
        assert!(near(&every(1), &[2.5, 3.0, 3.5, 4.0, 4.5, 5.0, 5.5]));
        assert!(near(&every(2), &[3.0, 4.0, 5.0]));
        assert!(near(&every(4), &[4.0]));
        assert_eq!((every(1).len(), every(2).len(), every(4).len()), (7, 3, 1));
        // Every hit is inside the slot, in reel time.
        assert!(every(1).iter().all(|&h| h > 2.0 && h < 6.0));
    }

    #[test]
    fn a_slot_shaped_like_the_planners_bar_gets_three_one_and_no_hits() {
        // Four beats at 120 bpm: 2 s, cut on a beat, the next slot's cut on
        // the fifth.
        let beats = grid(20.0);
        let n = |every| hits(&beats, 4.0, 2.0, every).len();
        assert_eq!((n(1), n(2), n(4)), (3, 1, 0));
    }

    #[test]
    fn no_hit_lands_on_the_cut_or_within_the_end_margin() {
        // A beat exactly at the cut, and one a hair after a retimed cut.
        assert_eq!(hits(&[1.0, 1.5], 1.0, 2.0, 1), [1.5]);
        assert_eq!(hits(&[1.03, 1.5], 1.0, 2.0, 1), [1.5]);
        // The cut's own beat is not counted, so every 2 picks the second
        // beat after it.
        assert_eq!(hits(&[1.03, 1.5, 2.0, 2.5], 1.0, 2.0, 2), [2.0]);
        // A slot from 1 s to 3 s: 2.9 is within 0.15 s of its end, 2.85 is
        // just outside it.
        assert_eq!(hits(&[2.9], 1.0, 2.0, 1), Vec::<f64>::new());
        assert_eq!(hits(&[2.85], 1.0, 2.0, 1), [2.85]);
        // Beats before the slot do not count.
        assert_eq!(hits(&[0.2, 0.7, 1.5], 1.0, 2.0, 1), [1.5]);
    }

    #[test]
    fn hits_on_a_mid_track_start_are_the_track_beats_minus_the_start() {
        // A grid on the track's timeline shifted the way the planner shifts
        // it when the music starts 1.25 s in: the stored grid is in reel
        // time, and hits are read off it as is.
        let track = BeatGrid {
            bpm: 120.0,
            beats: grid(20.0),
            downbeats: vec![],
            high_energy: vec![],
            tracker: Tracker::Ellis,
            model: None,
            fallback: None,
        };
        let reel = track.starting_at(1.25);
        // Slot 2 of a reel of 2 s slots: reel 2 to 4 s, track 3.25 to 5.25 s.
        let got = hits(&reel.beats, 2.0, 2.0, 1);
        let want: Vec<f64> = [3.5, 4.0, 4.5, 5.0].iter().map(|b| b - 1.25).collect();
        assert!(near(&got, &want), "{got:?}");
    }

    #[test]
    fn a_pulse_peaks_fast_and_is_back_by_sixty_percent_of_the_gap() {
        let hits = [3.0, 4.0];
        let m = moves(&params(Style::Pulse, 2), &hits, 6.0);
        assert_eq!(m.len(), 4);
        // In over 0.06 s, expo-out.
        assert_eq!(
            (m[0].at, m[0].secs, m[0].from, m[0].to, m[0].ease),
            (3.0, PULSE_IN_SECS, 1.0, 1.2, Ease::ExpoOut)
        );
        // Back to 1 by 3.6 s (60% of the 1 s gap), power3-out.
        assert_eq!((m[1].from, m[1].to, m[1].ease), (1.2, 1.0, Ease::Power3Out));
        assert!((m[1].at - 3.06).abs() < 1e-9);
        assert!((m[1].at + m[1].secs - 3.6).abs() < 1e-9);
        // The last hit's gap runs to the slot's end: back by 4 + 0.6 * 2.
        assert!((m[3].at + m[3].secs - 5.2).abs() < 1e-9);
        // A short gap halves the rise rather than squeezing the way back.
        let m = moves(&params(Style::Pulse, 1), &[5.0], 5.15);
        assert!((m[0].secs - 0.045).abs() < 1e-9, "{m:?}");
        assert!((m[1].at + m[1].secs - 5.09).abs() < 1e-9, "{m:?}");
    }

    #[test]
    fn a_punch_alternates_and_holds() {
        let hits = [3.0, 4.0, 5.0];
        let m = moves(&params(Style::Punch, 2), &hits, 6.0);
        let steps: Vec<(f64, f64)> = m.iter().map(|m| (m.from, m.to)).collect();
        assert_eq!(steps, [(1.0, 1.2), (1.2, 1.0), (1.0, 1.2)]);
        assert!(
            m.iter()
                .all(|m| m.secs == PUNCH_SECS && m.ease == Ease::ExpoOut)
        );
        // A hit closer than a snap to the slot's end snaps in what is left.
        let m = moves(&params(Style::Punch, 1), &[5.9], 5.95);
        assert!((m[0].secs - 0.05).abs() < 1e-9, "{m:?}");
    }

    #[test]
    fn every_move_ends_by_the_next_hit_and_stays_between_one_and_the_scale() {
        let beats = grid(30.0);
        for style in [Style::Pulse, Style::Punch] {
            for every in [1, 2, 4] {
                let p = params(style, every);
                let (start, secs) = (1.0, 7.3);
                let h = hits(&beats, start, secs, every);
                let m = moves(&p, &h, start + secs);
                let mut bounds = h.clone();
                bounds.push(start + secs);
                for mv in &m {
                    let next = bounds.iter().find(|&&b| b > mv.at + 1e-9).unwrap();
                    assert!(mv.at + mv.secs <= next + 1e-9, "{style:?} {every}: {mv:?}");
                    assert!(mv.secs > 0.0, "{mv:?}");
                    for s in [mv.from, mv.to] {
                        assert!((1.0..=p.scale).contains(&s), "{mv:?}");
                    }
                }
                // Moves are in order and do not overlap.
                for w in m.windows(2) {
                    assert!(w[0].at + w[0].secs <= w[1].at + 1e-9, "{w:?}");
                }
            }
        }
    }

    #[test]
    fn the_no_hit_reason_names_the_slots_the_rule_and_the_counts() {
        let r = no_hits(3, 4, 4, &[3, 1]);
        assert_eq!(
            r,
            "no slot gets a hit: a hit lands on every 4th beat after a slot's cut and at least \
             0.15 s before its end, and slots 3-4 hold 3, 1 such beat(s); use every 1 or 2, or \
             longer slots"
        );
        assert!(NO_GRID.contains("no beat grid"), "{NO_GRID}");
    }
}
