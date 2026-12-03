//! The `shape-split` effect: params, and the geometry of every opening.
//!
//! The first slot of the range fills the frame; each later slot opens at
//! its own reel start as a polygon (or, for the iris, a circle) over the
//! panels already showing. Consecutive slots of one shape form a group
//! whose final shapes tile the frame together, so when a group is complete
//! nothing of the earlier panels shows through. Geometry is in percent of
//! the frame (x right, y down, 0..100), as in the 1080x1920 prototype; the
//! module only interpolates what [`layout`] works out, so the shapes, the
//! face placement and the notes about it are all decided (and tested) here.

use super::{colour, named};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// A point in percent of the frame.
pub type Pt = [f64; 2];

/// One opening's clip and the stroke lines (x1, y1, x2, y2 in percent)
/// drawn along its new edges.
type Piece = (Clip, Vec<[f64; 4]>);

const CENTRE: Pt = [50.0, 50.0];
const CORNERS: [Pt; 4] = [[0.0, 0.0], [100.0, 0.0], [100.0, 100.0], [0.0, 100.0]];

/// How one slot after the first opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Shape {
    /// One slot: fans open from a diagonal to the full frame.
    Wedge,
    /// A run of up to 3 slots: slanted bands that together cover the frame,
    /// opening alternately downwards and upwards.
    Slice,
    /// A run of up to 4 slots: triangles growing out of the centre (top,
    /// right, bottom, left).
    Shatter,
    /// One slot: a circle opening from its centre to past the frame's
    /// corners, with a ring.
    Iris,
}

impl Shape {
    pub fn id(self) -> &'static str {
        match self {
            Shape::Wedge => "wedge",
            Shape::Slice => "slice",
            Shape::Shatter => "shatter",
            Shape::Iris => "iris",
        }
    }

    /// The most consecutive slots one group of this shape spans.
    fn run_max(self) -> usize {
        match self {
            Shape::Wedge | Shape::Iris => 1,
            Shape::Slice => 3,
            Shape::Shatter => 4,
        }
    }
}

/// The `shape-split` effect's params.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShapeSplitParams {
    /// One shape per slot after the first (so a range of 5 slots lists 4):
    /// wedge, slice, shatter or iris. Consecutive slices form a group of up
    /// to 3 bands and consecutive shatters one of up to 4 triangles. Leave
    /// it out to have the shapes picked from the seed: a wedge, then slices,
    /// then a shatter, and an iris last when the range has 4 slots or more.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "de_shapes"
    )]
    pub shapes: Option<Vec<Shape>>,
    /// Draw a stroke along each new split, and a ring around the iris
    /// (default true).
    #[serde(default = "default_stroke", deserialize_with = "de_stroke")]
    pub stroke: bool,
    /// The stroke's colour as #rrggbb (default #ffffff).
    #[serde(
        default = "default_stroke_colour",
        deserialize_with = "de_stroke_colour"
    )]
    pub stroke_colour: String,
}

fn default_stroke() -> bool {
    true
}

fn default_stroke_colour() -> String {
    "#ffffff".into()
}

fn de_shapes<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<Vec<Shape>>, D::Error> {
    named(d, "shapes")
}

fn de_stroke<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<bool, D::Error> {
    named(d, "stroke")
}

fn de_stroke_colour<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<String, D::Error> {
    named(d, "stroke_colour")
}

/// How many shapes a `shapes` list may hold: one per slot after the first
/// of a 3..=10 slot range.
const SHAPES: std::ops::RangeInclusive<usize> = 2..=9;

impl ShapeSplitParams {
    /// Check and normalise every field.
    pub(super) fn checked(mut self) -> Result<Self, String> {
        if let Some(s) = &self.shapes
            && !SHAPES.contains(&s.len())
        {
            return Err(format!(
                "shapes lists {} shape(s); a shape-split opens {} to {} (one per slot after \
                 the first)",
                s.len(),
                SHAPES.start(),
                SHAPES.end()
            ));
        }
        self.stroke_colour = colour("stroke_colour", &self.stroke_colour)?;
        Ok(self)
    }

    /// Refuse a `shapes` list that does not name one shape per slot after
    /// the first of `first..=last`.
    pub(super) fn check_range(&self, first: usize, last: usize) -> Result<(), String> {
        match &self.shapes {
            Some(s) if s.len() != last - first => Err(format!(
                "shapes lists {} shape(s); slots {first}-{last} open {} (one per slot after the \
                 first)",
                s.len(),
                last - first
            )),
            _ => Ok(()),
        }
    }

    /// Drop a `shapes` list that no longer fits `first..=last`, so the
    /// shapes are picked from the seed again; the note says so.
    pub(super) fn fit_range(&mut self, first: usize, last: usize) -> Option<String> {
        let n = self.shapes.as_ref()?.len();
        if n == last - first {
            return None;
        }
        self.shapes = None;
        Some(format!(
            "its {n} shapes no longer fit slots {first}-{last}, so they are picked from its \
             seed again"
        ))
    }

    /// One line for a cut list, e.g. `wedge, slice×2, iris [stroke #ffffff]`.
    pub(super) fn describe(&self) -> String {
        let shapes = match &self.shapes {
            None => "shapes from the seed".to_string(),
            Some(s) => runs(s)
                .iter()
                .map(|r| match r.len {
                    1 => r.shape.id().to_string(),
                    k => format!("{}×{k}", r.shape.id()),
                })
                .collect::<Vec<_>>()
                .join(", "),
        };
        if self.stroke {
            format!("{shapes} [stroke {}]", self.stroke_colour)
        } else {
            format!("{shapes} [no stroke]")
        }
    }

    /// The shape each of `openings` slots after the first opens with: the
    /// `shapes` list, or the pick from `seed`.
    pub fn shapes_for(&self, openings: usize, seed: u32) -> Vec<Shape> {
        match &self.shapes {
            Some(s) if s.len() == openings => s.clone(),
            _ => default_shapes(openings, seed),
        }
    }

    /// For each of the `openings + 1` slots of a range, the slot (its place
    /// in the range) by whose end the next group has opened in full over
    /// it, so nothing of it shows from then on; `None` for the last group's
    /// slots, which show until the range ends. The first slot is covered by
    /// the first group, each group's slots by the group after it.
    pub fn covered_by(&self, openings: usize, seed: u32) -> Vec<Option<usize>> {
        let mut out = vec![None; openings + 1];
        let mut under = 0..1;
        for r in runs(&self.shapes_for(openings, seed)) {
            let last = r.at + r.len;
            for m in under {
                out[m] = Some(last);
            }
            under = r.at + 1..last + 1;
        }
        out
    }
}

/// The prototype's progression for `n` openings: a wedge, a run of slices,
/// a run of shatters, and an iris last when `n >= 3`. The seed picks how
/// the middle splits between slices (at most 3) and shatters (at most 4),
/// with at least two slices when the middle has room: a lone slice spans
/// the whole frame, so it plays as a plain wipe rather than a split.
pub fn default_shapes(n: usize, seed: u32) -> Vec<Shape> {
    if n <= 1 {
        return vec![Shape::Wedge; n];
    }
    let iris = n >= 3;
    let middle = n - 1 - usize::from(iris);
    let lo = middle.saturating_sub(4).max(middle.min(2));
    let hi = middle.min(3);
    let slices = lo + seed as usize % (hi - lo + 1);
    let mut shapes = vec![Shape::Wedge];
    shapes.extend(std::iter::repeat_n(Shape::Slice, slices));
    shapes.extend(std::iter::repeat_n(Shape::Shatter, middle - slices));
    if iris {
        shapes.push(Shape::Iris);
    }
    shapes
}

/// A group of consecutive openings of one shape.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Run {
    shape: Shape,
    /// The first opening's index in the shape list.
    at: usize,
    len: usize,
}

/// `shapes` as groups: runs of equal shapes, each split greedily into
/// groups of at most [`Shape::run_max`].
fn runs(shapes: &[Shape]) -> Vec<Run> {
    let mut out: Vec<Run> = Vec::new();
    for (i, &shape) in shapes.iter().enumerate() {
        match out.last_mut() {
            Some(r) if r.shape == shape && r.len < shape.run_max() => r.len += 1,
            _ => out.push(Run {
                shape,
                at: i,
                len: 1,
            }),
        }
    }
    out
}

/// What an opening's panel is clipped to.
#[derive(Debug, Clone, PartialEq)]
pub enum Clip {
    /// A polygon moving point by point from `from` to `to` (equal lengths),
    /// in percent of the frame.
    Polygon { from: Vec<Pt>, to: Vec<Pt> },
    /// A circle around `centre` (percent of the frame) growing from radius
    /// 0 to `radius` frame pixels.
    Circle { centre: Pt, radius: f64 },
}

impl Clip {
    /// Whether `p` (percent of a `width`x`height` frame) lies inside the
    /// shape once it has opened. Polygons use the even-odd rule; scaling the
    /// axes apart keeps what is inside a polygon inside it.
    pub fn contains(&self, p: Pt, (width, height): (u32, u32)) -> bool {
        match self {
            Clip::Polygon { to, .. } => inside(to, p),
            Clip::Circle { centre, radius } => {
                let (w, h) = (f64::from(width) / 100.0, f64::from(height) / 100.0);
                ((p[0] - centre[0]) * w).hypot((p[1] - centre[1]) * h) <= *radius
            }
        }
    }
}

/// How one slot after the first opens.
#[derive(Debug, Clone, PartialEq)]
pub struct Opening {
    /// Its slot's place in the range: 1 for the slot after the first.
    pub member: usize,
    pub shape: Shape,
    /// The reel second it starts opening: its slot's reel start.
    pub at: f64,
    /// Seconds it takes to open.
    pub secs: f64,
    pub clip: Clip,
    /// Lines drawn along the new split, in frame pixels (x1, y1, x2, y2).
    pub strokes: Vec<[f64; 4]>,
    /// The reel second its strokes start fading, and over how many seconds:
    /// [`STROKE_HOLD`] after it opens over [`STROKE_FADE`], or over
    /// [`STROKE_CUT_FADE`] from the next group's start when that comes
    /// first, so a split's line is gone almost as soon as the shapes that
    /// cover it start opening.
    pub stroke_fade: (f64, f64),
}

/// Every opening of a range, and the slots whose point it could not place.
#[derive(Debug, Clone, PartialEq)]
pub struct Layout {
    pub openings: Vec<Opening>,
    /// Members (as [`Opening::member`]) whose point lies outside their
    /// slot's final shape in the arrangement chosen for its group.
    pub unplaced: Vec<usize>,
}

/// The height (percent of the frame, from the top) a slot's face is placed
/// at: a segment knows its face only by its horizontal place, so every face
/// is assumed at this height.
pub const FACE_Y: f64 = 40.0;
/// The stroke's width in pixels at 1080x1920, scaled with smaller frames.
pub const STROKE_PX: f64 = 7.0;

/// Seconds a split's stroke stays fully drawn after its opening starts.
pub const STROKE_HOLD: f64 = 0.9;
/// Seconds a stroke takes to fade after [`STROKE_HOLD`] (power2-in).
pub const STROKE_FADE: f64 = 0.35;
/// Seconds a stroke takes to fade when the next group cuts it short: that
/// group's first panel is about nine tenths open within 0.12 s.
pub const STROKE_CUT_FADE: f64 = 0.1;

/// Seconds a polygon takes to open (expo-out).
pub const POLYGON_SECS: f64 = 0.32;
/// Seconds the iris takes to open (expo-in-out).
pub const IRIS_SECS: f64 = 0.55;

/// Lay out a range of `starts.len()` slots: `starts` and `secs` are each
/// slot's reel start and seconds on screen, `points` an optional point per
/// slot (percent of the frame, e.g. a face) to keep inside its slot's final
/// shape. For each group of slices or shatters the first arrangement that
/// holds the most of its points wins (the default when none holds any):
/// slices may lean either way and open in any order, a shatter may start
/// from any side. A wedge fans from the diagonal farther from its point;
/// an iris opens around its point. Openings never outlast their slot.
/// Points are held in the settled footage (1x), not in the 1.14x it
/// starts from: the polygon is still growing while the zoom settles, and
/// by the time it is 90% open (0.11 s in) the zoom is down to 1.07x, so a
/// face just inside a split may cross it for that moment only.
/// Pure: the same inputs give the same layout.
pub fn layout(
    p: &ShapeSplitParams,
    seed: u32,
    starts: &[f64],
    secs: &[f64],
    points: &[Option<Pt>],
    (width, height): (u32, u32),
) -> Layout {
    let n = starts.len().saturating_sub(1);
    let shapes = p.shapes_for(n, seed);
    let point = |m: usize| points.get(m).copied().flatten();
    let (sx, sy) = (f64::from(width) / 100.0, f64::from(height) / 100.0);
    let px = |[x1, y1, x2, y2]: [f64; 4]| [x1 * sx, y1 * sy, x2 * sx, y2 * sy];
    let mut openings = Vec::with_capacity(n);
    let mut unplaced = Vec::new();
    let groups = runs(&shapes);
    // When each group starts opening (its first member's slot start).
    let group_at: Vec<f64> = groups.iter().map(|r| starts[r.at + 1]).collect();
    for (g, run) in groups.into_iter().enumerate() {
        let next_group = group_at.get(g + 1).copied();
        let members: Vec<usize> = (run.at + 1..=run.at + run.len).collect();
        let shapes: Vec<Piece> = match run.shape {
            Shape::Wedge => vec![wedge(point(members[0]).is_some_and(main_diagonal))],
            Shape::Iris => {
                let centre = point(members[0]).unwrap_or(CENTRE);
                let (cx, cy) = (centre[0] * sx, centre[1] * sy);
                let radius = 1.05
                    * CORNERS
                        .iter()
                        .map(|c| (c[0] * sx - cx).hypot(c[1] * sy - cy))
                        .fold(0.0, f64::max);
                vec![(Clip::Circle { centre, radius }, vec![])]
            }
            Shape::Slice | Shape::Shatter => {
                let variants: Vec<Vec<Piece>> = if run.shape == Shape::Slice {
                    slice_variants(run.len)
                } else {
                    (0..4).map(|r| shatter(run.len, r)).collect()
                };
                let held = |v: &[(Clip, Vec<[f64; 4]>)]| {
                    members
                        .iter()
                        .zip(v)
                        .filter(|(m, (clip, _))| {
                            point(**m).is_some_and(|q| clip.contains(q, (width, height)))
                        })
                        .count()
                };
                // max_by_key keeps the last maximum; the earliest must win.
                let best = variants
                    .iter()
                    .enumerate()
                    .max_by_key(|(i, v)| (held(v), std::cmp::Reverse(*i)))
                    .map(|(i, _)| i)
                    .expect("every group has variants");
                let chosen = variants.into_iter().nth(best).expect("best is an index");
                for (m, (clip, _)) in members.iter().zip(&chosen) {
                    if point(*m).is_some_and(|q| !clip.contains(q, (width, height))) {
                        unplaced.push(*m);
                    }
                }
                chosen
            }
        };
        for (m, (clip, strokes)) in members.into_iter().zip(shapes) {
            let full = match run.shape {
                Shape::Iris => IRIS_SECS,
                _ => POLYGON_SECS,
            };
            let held = starts[m] + STROKE_HOLD;
            let stroke_fade = match next_group {
                Some(next) if next < held + STROKE_FADE => (next.min(held), STROKE_CUT_FADE),
                _ => (held, STROKE_FADE),
            };
            openings.push(Opening {
                member: m,
                shape: run.shape,
                at: starts[m],
                secs: full.min(secs[m]),
                clip,
                strokes: strokes.into_iter().map(px).collect(),
                stroke_fade,
            });
        }
    }
    Layout { openings, unplaced }
}

/// Whether a wedge should fan from the main diagonal (top-left to
/// bottom-right) to keep its stroke away from `p`: when `p` lies farther
/// from it than from the other one. Distances to both diagonals scale by
/// the same factor out of percent space, so they compare there.
fn main_diagonal(p: Pt) -> bool {
    (p[0] - p[1]).abs() > (p[0] + p[1] - 100.0).abs()
}

/// The wedge: both halves of the frame fan out from a diagonal.
fn wedge(main: bool) -> Piece {
    let [tl, tr, br, bl] = CORNERS;
    let (from, to, line) = if main {
        (
            vec![tl, CENTRE, br, CENTRE],
            vec![tl, tr, br, bl],
            [0.0, 0.0, 100.0, 100.0],
        )
    } else {
        (
            vec![tr, CENTRE, bl, CENTRE],
            vec![tr, tl, bl, br],
            [100.0, 0.0, 0.0, 100.0],
        )
    };
    (Clip::Polygon { from, to }, vec![line])
}

/// Every arrangement of a run of `k` slices: leaning right (as in the
/// prototype) or left, opening in any order. The default comes first, its
/// mirror image second, then the other orders.
fn slice_variants(k: usize) -> Vec<Vec<Piece>> {
    let orders = permutations(k);
    let mut out = vec![slices(k, false, &orders[0]), slices(k, true, &orders[0])];
    for mirror in [false, true] {
        for order in &orders[1..] {
            out.push(slices(k, mirror, order));
        }
    }
    out
}

/// `0..k` in every order, lexicographically.
fn permutations(k: usize) -> Vec<Vec<usize>> {
    fn grow(left: &[usize], at: &mut Vec<usize>, out: &mut Vec<Vec<usize>>) {
        if left.is_empty() {
            out.push(at.clone());
        }
        for (i, &x) in left.iter().enumerate() {
            let rest: Vec<usize> = left[..i].iter().chain(&left[i + 1..]).copied().collect();
            at.push(x);
            grow(&rest, at, out);
            at.pop();
        }
    }
    let mut out = Vec::new();
    grow(&(0..k).collect::<Vec<_>>(), &mut Vec::new(), &mut out);
    out
}

/// `k` slanted bands leaning right going down: boundary `j` runs from
/// `100j/k - 5` at the top to `100j/k + 5` at the bottom (the prototype's
/// 28/38 and 62/72 for 3), the outer edges sit off-frame at -30 and 130.
/// Band `order[m]` opens `m`-th, down from its top edge when `m` is even
/// and up from its bottom edge when odd; each draws the boundaries of its
/// band not drawn yet. `mirror` flips everything left to right.
fn slices(k: usize, mirror: bool, order: &[usize]) -> Vec<Piece> {
    let edge = |j: usize| -> (f64, f64) {
        match j {
            0 => (-30.0, -30.0),
            j if j == k => (130.0, 130.0),
            j => {
                let x = 100.0 * j as f64 / k as f64;
                (x - 5.0, x + 5.0)
            }
        }
    };
    let x = |v: f64| if mirror { 100.0 - v } else { v };
    let mut drawn = vec![false; k + 1];
    order
        .iter()
        .enumerate()
        .map(|(m, &b)| {
            let ((lt, lb), (rt, rb)) = (edge(b), edge(b + 1));
            let to = vec![[x(lt), 0.0], [x(rt), 0.0], [x(rb), 100.0], [x(lb), 100.0]];
            let from = if m % 2 == 0 {
                vec![[x(lt), 0.0], [x(rt), 0.0], [x(rt), 0.0], [x(lt), 0.0]]
            } else {
                vec![
                    [x(lb), 100.0],
                    [x(rb), 100.0],
                    [x(rb), 100.0],
                    [x(lb), 100.0],
                ]
            };
            let strokes = [b, b + 1]
                .into_iter()
                .filter(|&j| 0 < j && j < k && !std::mem::replace(&mut drawn[j], true))
                .map(|j| {
                    let (t, bot) = edge(j);
                    [x(t), 0.0, x(bot), 100.0]
                })
                .collect();
            (Clip::Polygon { from, to }, strokes)
        })
        .collect()
}

/// `k` triangles (or wider wedges) growing out of the centre, splitting
/// the frame's sides top, right, bottom, left into `k` contiguous pieces
/// starting at side `rotation`: one each for 4, the last two together for
/// 3, two each for 2, all four for 1. A piece is its corners in order and
/// the centre; a piece of all four sides starts and ends on the same
/// corner, so it covers the whole frame. The first opening strokes every
/// split, from the centre out to the corner each piece starts at; a lone
/// piece splits nothing, so it has no stroke.
fn shatter(k: usize, rotation: usize) -> Vec<Piece> {
    let sizes: &[usize] = match k {
        4 => &[1, 1, 1, 1],
        3 => &[1, 1, 2],
        2 => &[2, 2],
        _ => &[4],
    };
    let mut side = rotation;
    let mut splits = Vec::with_capacity(sizes.len());
    let mut pieces: Vec<Vec<Pt>> = Vec::with_capacity(sizes.len());
    for &size in sizes {
        let mut to: Vec<Pt> = (side..=side + size).map(|c| CORNERS[c % 4]).collect();
        to.push(CENTRE);
        let start = CORNERS[side % 4];
        splits.push([CENTRE[0], CENTRE[1], start[0], start[1]]);
        pieces.push(to);
        side += size;
    }
    pieces
        .into_iter()
        .enumerate()
        .map(|(i, to)| {
            let from = vec![CENTRE; to.len()];
            let strokes = if i == 0 && k > 1 {
                splits.clone()
            } else {
                vec![]
            };
            (Clip::Polygon { from, to }, strokes)
        })
        .collect()
}

/// Even-odd point in polygon.
pub(crate) fn inside(poly: &[Pt], [x, y]: Pt) -> bool {
    let mut odd = false;
    for (i, &[xi, yi]) in poly.iter().enumerate() {
        let [xj, yj] = poly[(i + poly.len() - 1) % poly.len()];
        if (yi > y) != (yj > y) && x < (xj - xi) * (y - yi) / (yj - yi) + xi {
            odd = !odd;
        }
    }
    odd
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(shapes: Option<Vec<Shape>>) -> ShapeSplitParams {
        ShapeSplitParams {
            shapes,
            stroke: true,
            stroke_colour: "#ffffff".into(),
        }
    }

    /// A grid of points well inside the frame, off every boundary.
    fn grid() -> Vec<Pt> {
        let mut pts = Vec::new();
        for i in 0..23 {
            for j in 0..23 {
                pts.push([1.3 + 4.3 * i as f64, 1.7 + 4.3 * j as f64]);
            }
        }
        pts
    }

    fn polygons(group: &[(Clip, Vec<[f64; 4]>)]) -> Vec<Vec<Pt>> {
        group
            .iter()
            .map(|(c, _)| match c {
                Clip::Polygon { from, to } => {
                    assert_eq!(from.len(), to.len(), "{c:?}");
                    to.clone()
                }
                Clip::Circle { .. } => panic!("a circle in a polygon group"),
            })
            .collect()
    }

    #[test]
    fn every_completed_group_tiles_the_frame() {
        let mut groups: Vec<(String, Vec<Piece>)> = vec![
            ("wedge".into(), vec![wedge(false)]),
            ("wedge main".into(), vec![wedge(true)]),
        ];
        for k in 1..=3 {
            for (i, v) in slice_variants(k).into_iter().enumerate() {
                groups.push((format!("slices {k} variant {i}"), v));
            }
        }
        for k in 1..=4 {
            for r in 0..4 {
                groups.push((format!("shatter {k} rotation {r}"), shatter(k, r)));
            }
        }
        for (what, group) in groups {
            let polys = polygons(&group);
            for p in grid() {
                assert!(
                    polys.iter().any(|poly| inside(poly, p)),
                    "{what}: {p:?} is uncovered"
                );
            }
        }
    }

    #[test]
    fn openings_start_degenerate() {
        // Every `from` has no area: its points lie on one line or one point.
        let area = |p: &[Pt]| -> f64 {
            (0..p.len())
                .map(|i| {
                    let (a, b) = (p[i], p[(i + 1) % p.len()]);
                    a[0] * b[1] - b[0] * a[1]
                })
                .sum::<f64>()
                .abs()
        };
        let mut all = vec![wedge(false), wedge(true)];
        all.extend(slice_variants(3).concat());
        all.extend(shatter(3, 1));
        all.extend(shatter(1, 0));
        for (clip, _) in all {
            let Clip::Polygon { from, .. } = &clip else {
                unreachable!()
            };
            assert!(area(from) < 1e-9, "{clip:?}");
        }
    }

    #[test]
    fn three_slices_reproduce_the_prototype() {
        let s = slices(3, false, &[0, 1, 2]);
        let to = |i: usize| match &s[i].0 {
            Clip::Polygon { to, .. } => to.clone(),
            Clip::Circle { .. } => unreachable!(),
        };
        let close = |a: &[Pt], b: &[Pt]| {
            a.iter()
                .zip(b)
                .all(|(p, q)| (p[0] - q[0]).abs() < 0.34 && p[1] == q[1])
        };
        assert!(close(
            &to(0),
            &[[-30.0, 0.0], [28.0, 0.0], [38.0, 100.0], [-30.0, 100.0]]
        ));
        assert!(close(
            &to(1),
            &[[28.0, 0.0], [62.0, 0.0], [72.0, 100.0], [38.0, 100.0]]
        ));
        assert!(close(
            &to(2),
            &[[62.0, 0.0], [130.0, 0.0], [130.0, 100.0], [72.0, 100.0]]
        ));
        // Down, up, down; the two inner boundaries drawn once each.
        let Clip::Polygon { from, .. } = &s[1].0 else {
            unreachable!()
        };
        assert!(from.iter().all(|p| p[1] == 100.0));
        assert_eq!(s.iter().map(|x| x.1.len()).collect::<Vec<_>>(), [1, 1, 0]);
    }

    #[test]
    fn default_shapes_follow_the_prototype_and_the_seed() {
        use Shape::*;
        assert_eq!(default_shapes(2, 0), [Wedge, Slice]);
        assert_eq!(default_shapes(3, 5), [Wedge, Slice, Iris]);
        assert_eq!(default_shapes(4, 0), [Wedge, Slice, Slice, Iris]);
        assert_eq!(default_shapes(5, 0), [Wedge, Slice, Slice, Shatter, Iris]);
        assert_eq!(default_shapes(5, 1), [Wedge, Slice, Slice, Slice, Iris]);
        assert_eq!(
            default_shapes(9, 3),
            [
                Wedge, Slice, Slice, Slice, Shatter, Shatter, Shatter, Shatter, Iris
            ]
        );
        for n in 2..=9 {
            for seed in 0..6 {
                let s = default_shapes(n, seed);
                assert_eq!(s.len(), n);
                assert_eq!(s[0], Wedge);
                assert_eq!(s.last() == Some(&Iris), n >= 3);
                // A lone slice is a full-frame wipe: only when nothing else fits.
                let slices = s.iter().filter(|&&x| x == Slice).count();
                assert!(slices >= 2 || n <= 3, "{s:?}");
                // Every run fits one group.
                let r = runs(&s);
                assert!(r.iter().all(|r| r.len <= r.shape.run_max()), "{s:?}");
            }
        }
    }

    #[test]
    fn each_slot_is_covered_by_the_end_of_the_group_after_it() {
        use serde_json::json;
        let params =
            |v: serde_json::Value| -> ShapeSplitParams { serde_json::from_value(v).unwrap() };
        // The base under the wedge, the wedge under the slices, the slices
        // under the iris; the iris shows to the end.
        let p = params(json!({"shapes": ["wedge", "slice", "slice", "iris"]}));
        assert_eq!(
            p.covered_by(4, 0),
            [Some(1), Some(3), Some(4), Some(4), None]
        );
        // One group: the base is covered as it completes, the group never.
        let p = params(json!({"shapes": ["slice", "slice", "slice"]}));
        assert_eq!(p.covered_by(3, 0), [Some(3), None, None, None]);
        // Four slices are two groups.
        let p = params(json!({"shapes": ["slice", "slice", "slice", "slice"]}));
        assert_eq!(
            p.covered_by(4, 0),
            [Some(3), Some(4), Some(4), Some(4), None]
        );
        // Without a list, the seed's shapes (a wedge, then a slice).
        let p = params(json!({}));
        assert_eq!(p.covered_by(2, 0), [Some(1), Some(2), None]);
    }

    #[test]
    fn runs_split_greedily_at_each_shapes_limit() {
        use Shape::*;
        let r = runs(&[Slice, Slice, Slice, Slice, Wedge, Wedge, Shatter, Shatter]);
        let got: Vec<(Shape, usize, usize)> = r.iter().map(|r| (r.shape, r.at, r.len)).collect();
        assert_eq!(
            got,
            [
                (Slice, 0, 3),
                (Slice, 3, 1),
                (Wedge, 4, 1),
                (Wedge, 5, 1),
                (Shatter, 6, 2)
            ]
        );
    }

    fn five_starts() -> (Vec<f64>, Vec<f64>) {
        (vec![1.0, 2.0, 3.0, 4.0, 5.0], vec![1.0; 5])
    }

    #[test]
    fn a_point_picks_the_arrangement_that_holds_it() {
        use Shape::*;
        let p = params(Some(vec![Wedge, Slice, Slice, Slice]));
        let (starts, secs) = five_starts();
        let at = |x: f64| {
            let mut points = vec![None; 5];
            points[2] = Some([x, 40.0]);
            layout(&p, 0, &starts, &secs, &points, (1080, 1920))
        };
        let right = at(85.0);
        let left = at(15.0);
        assert!(right.unplaced.is_empty() && left.unplaced.is_empty());
        let clip = |l: &Layout| l.openings[1].clip.clone();
        assert!(clip(&right).contains([85.0, 40.0], (1080, 1920)));
        assert!(clip(&left).contains([15.0, 40.0], (1080, 1920)));
        // The left one is the default; the right one its mirror image.
        assert_eq!(
            left.openings,
            layout(&p, 0, &starts, &secs, &[], (1080, 1920)).openings
        );
        let (Clip::Polygon { to: r, .. }, Clip::Polygon { to: l, .. }) =
            (clip(&right), clip(&left))
        else {
            unreachable!()
        };
        let mirrored: Vec<Pt> = l.iter().map(|q| [100.0 - q[0], q[1]]).collect();
        assert_eq!(r, mirrored);
    }

    #[test]
    fn points_no_arrangement_can_hold_together_are_reported() {
        use Shape::*;
        let p = params(Some(vec![Wedge, Slice, Slice, Iris]));
        let (starts, secs) = five_starts();
        let mut points = vec![None; 5];
        // Both slices' faces on the right: two bands cannot both hold them.
        points[2] = Some([85.0, 40.0]);
        points[3] = Some([88.0, 40.0]);
        let l = layout(&p, 0, &starts, &secs, &points, (1080, 1920));
        assert_eq!(l.unplaced.len(), 1, "{l:?}");
        // An iris always holds its point: it opens around it.
        points[4] = Some([20.0, 70.0]);
        let l = layout(&p, 0, &starts, &secs, &points, (1080, 1920));
        assert_eq!(l.unplaced.len(), 1);
        let Clip::Circle { centre, radius } = l.openings[3].clip else {
            panic!("{l:?}")
        };
        assert_eq!(centre, [20.0, 70.0]);
        // 1.05 x the distance to the farthest corner, the top right.
        let far = (0.8f64 * 1080.0).hypot(0.7 * 1920.0);
        assert!((radius - 1.05 * far).abs() < 1e-9);
    }

    #[test]
    fn a_shatter_turns_to_hold_its_point_and_a_wedge_keeps_its_stroke_off_it() {
        use Shape::*;
        let p = params(Some(vec![Wedge, Shatter]));
        let starts = [0.0, 1.0, 2.0];
        let secs = [1.0, 1.0, 0.25];
        // A face low in the frame: the single shatter piece covers all of
        // it in any rotation, so the default stays.
        let l = layout(
            &p,
            0,
            &starts,
            &secs,
            &[None, Some([85.0, 40.0]), Some([50.0, 90.0])],
            (1080, 1920),
        );
        assert!(l.unplaced.is_empty());
        assert_eq!(l.openings[0].strokes, [[0.0, 0.0, 1080.0, 1920.0]]);
        // The whole-frame piece splits nothing, so it draws no stroke.
        assert!(l.openings[1].strokes.is_empty());
        // Openings never outlast their slot.
        assert_eq!(l.openings[1].secs, 0.25);
        assert_eq!(l.openings[0].secs, POLYGON_SECS);

        let p = params(Some(vec![Shatter, Shatter, Shatter, Shatter]));
        let starts = [0.0, 1.0, 2.0, 3.0, 4.0];
        let mut points = vec![None; 5];
        // The first piece opens over the face at the bottom: rotation 2.
        points[1] = Some([50.0, 90.0]);
        let l = layout(&p, 0, &starts, &[1.0; 5], &points, (1080, 1920));
        assert!(l.unplaced.is_empty());
        let Clip::Polygon { to, .. } = &l.openings[0].clip else {
            unreachable!()
        };
        assert_eq!(to, &[[100.0, 100.0], [0.0, 100.0], CENTRE]);
        // Both diagonals, from the centre out.
        assert_eq!(l.openings[0].strokes.len(), 4);
        assert!(l.openings[1..].iter().all(|o| o.strokes.is_empty()));
    }

    #[test]
    fn strokes_fade_before_the_next_group_covers_them() {
        // Half-second beats: wedge, two slices, iris. The wedge's diagonal
        // would stay drawn 0.9 s, across both slices, without the cut.
        let p = params(Some(vec![
            Shape::Wedge,
            Shape::Slice,
            Shape::Slice,
            Shape::Iris,
        ]));
        let starts = [0.0, 0.5, 1.0, 1.5, 2.0];
        let secs = [0.5; 5];
        let l = layout(&p, 0, &starts, &secs, &[None; 5], (1080, 1920));
        let fade: Vec<(f64, f64)> = l.openings.iter().map(|o| o.stroke_fade).collect();
        // The wedge (group 1) and both slices (group 2, which keeps its own
        // splits until the iris) are gone by the next group's start, or a
        // tenth of a second after it.
        assert_eq!(
            fade,
            [
                (1.0, STROKE_CUT_FADE),
                (1.0 + STROKE_HOLD, STROKE_CUT_FADE),
                (2.0, STROKE_CUT_FADE),
                (2.0 + STROKE_HOLD, STROKE_FADE)
            ]
        );
        // Slow beats keep the prototype's 0.9 s hold and 0.35 s fade.
        let starts = [0.0, 1.5, 3.0, 4.5, 6.0];
        let l = layout(&p, 0, &starts, &[1.5; 5], &[None; 5], (1080, 1920));
        assert!(
            l.openings
                .iter()
                .all(|o| o.stroke_fade == (o.at + STROKE_HOLD, STROKE_FADE))
        );
    }

    #[test]
    fn layouts_are_deterministic() {
        let p = params(None);
        let (starts, secs) = five_starts();
        let points = [None, Some([30.0, 40.0]), None, Some([70.0, 40.0]), None];
        let a = layout(&p, 11, &starts, &secs, &points, (540, 960));
        assert_eq!(a, layout(&p, 11, &starts, &secs, &points, (540, 960)));
        let shapes: Vec<Shape> = a.openings.iter().map(|o| o.shape).collect();
        assert_eq!(shapes, default_shapes(4, 11));
    }

    #[test]
    fn params_describe_their_shapes_and_stroke() {
        use Shape::*;
        let mut p = params(Some(vec![Wedge, Slice, Slice, Shatter, Iris]));
        assert_eq!(
            p.describe(),
            "wedge, slice×2, shatter, iris [stroke #ffffff]"
        );
        p.stroke = false;
        p.shapes = None;
        assert_eq!(p.describe(), "shapes from the seed [no stroke]");
    }

    #[test]
    fn a_shapes_list_that_no_longer_fits_is_dropped_with_a_note() {
        use Shape::*;
        let mut p = params(Some(vec![Wedge, Slice, Slice]));
        assert_eq!(p.fit_range(2, 5), None);
        let note = p.fit_range(2, 4).unwrap();
        assert!(
            note.contains("its 3 shapes no longer fit slots 2-4"),
            "{note}"
        );
        assert_eq!(p.shapes, None);
        assert_eq!(p.fit_range(2, 4), None);
    }
}
