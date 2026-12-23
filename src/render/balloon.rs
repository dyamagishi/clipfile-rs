//! Approximate a solid round balloon pen by distance to the closed centerline.
//! Evaluate coverage once per pixel, including overlaps at rectangular joins.
use tiny_skia::{Path, PathBuilder, PathSegment, PixmapMut, Point, Transform};

use crate::VectorColor;

pub(super) type Edge = (Point, Point, Point, f32);

pub(super) fn flatten(path: &Path, offset: Point) -> Vec<Edge> {
    flatten_with_step(path, offset, 5., false)
}

// The chord sets the rotation of the whole tip. A small angular error
// is visible far from the center of a large stamp. These measured
// subdivisions keep short turns smooth without changing solid pens.
pub(super) fn flatten_dabs(path: &Path) -> Vec<Edge> {
    flatten_with_step(path, Point::default(), 4.125, true)
}

fn flatten_with_step(path: &Path, offset: Point, cubic_step: f32, dabs: bool) -> Vec<Edge> {
    let mut edges = Vec::new();
    let mut start = Point::default();
    let mut from = start;
    for segment in path.segments() {
        let mut projection = None;
        let (end, steps) = match segment {
            PathSegment::MoveTo(p) => {
                start = p;
                from = p;
                continue;
            }
            PathSegment::LineTo(p) => (p, 1),
            PathSegment::Close => (start, 1),
            PathSegment::QuadTo(c, p) => {
                // Target a midpoint deviation of 1/128 pixel, with bounded subdivision.
                let bend = (from - c) + (p - c);
                (
                    p,
                    (32.0 * bend.x.hypot(bend.y))
                        .sqrt()
                        .ceil()
                        .clamp(1.0, 128.0) as usize,
                )
            }
            PathSegment::CubicTo(c, d, p) => {
                let chord = p - from;
                let length = chord.x.hypot(chord.y);
                // Bound the distance of the handles from the chord as well
                // as its length. Short, sharply curved stamps need more
                // samples than equally short straight runs.
                let turn = if dabs && length > 0. {
                    let height = cross(c - from, chord)
                        .abs()
                        .max(cross(d - from, chord).abs())
                        / length;
                    let samples = (16. * height.sqrt()).round();
                    let along = |v: Point| (v.x * chord.x + v.y * chord.y) / (length * length);
                    let a = along(c - from);
                    let b = along(p - d);
                    // For bowed arcs with both handles short, the heading
                    // changes fastest at the ends. Use the projected cubic
                    // as a monotone parameter map to sample those ends
                    // more densely without moving any point off the curve.
                    if samples > 16. && a > 0. && a < 1. / 3. && b > 0. && b < 1. / 3. {
                        projection = Some((a, b, 1.));
                        1. + samples
                    } else {
                        // On long, gently turning runs the chord spacing
                        // dominates. Partly invert the projected parameter
                        // to reduce bunching near short handles, keeping
                        // the mapping monotone and both endpoints fixed.
                        if length / cubic_step > 17.
                            && a > 0.
                            && a < 1. / 3.
                            && b > 0.
                            && b < 1. / 3.
                        {
                            // With unequal handles the shorter end needs
                            // denser samples to preserve the tip heading.
                            let weight = if a.min(b) < 0.875 * a.max(b) {
                                1.
                            } else {
                                -0.4
                            };
                            projection = Some((a, b, weight));
                        }
                        // The length subdivision already supplies the
                        // final interval when both counts agree.
                        let extra = length / cubic_step + 1. < samples;
                        (samples + if extra { 1. } else { 0. }).min(16.)
                    }
                } else {
                    0.
                };
                (
                    p,
                    (length / cubic_step).max(turn).ceil().clamp(6., 128.) as usize,
                )
            }
        };
        // Evaluate stamp chords relative to their first knot. Subtracting
        // two rounded canvas positions can flip the nearest-degree heading
        // on a translated copy of the very same stroke.
        let origin = if dabs { from } else { Point::default() };
        let mut previous = from - origin;
        let mut a = from + offset;
        for i in 1..=steps {
            let t = i as f32 / steps as f32;
            let t = if let Some((a, b, weight)) = projection {
                let s = 1. - t;
                let projected = t * (t * t + 3. * s * (s * a + t * (1. - b)));
                t + weight * (projected - t)
            } else {
                t
            };
            let lerp =
                |a: Point, b: Point| Point::from_xy(a.x + (b.x - a.x) * t, a.y + (b.y - a.y) * t);
            let local = match segment {
                PathSegment::QuadTo(c, _) => lerp(
                    lerp(from - origin, c - origin),
                    lerp(c - origin, end - origin),
                ),
                PathSegment::CubicTo(c, d, _) => {
                    let (c, d) = (c - origin, d - origin);
                    let middle = lerp(c, d);
                    lerp(
                        lerp(lerp(from - origin, c), middle),
                        lerp(middle, lerp(d, end - origin)),
                    )
                }
                _ => end - origin,
            };
            let b = if dabs && i == steps {
                end
            } else {
                local + origin
            } + offset;
            let v = if dabs { local - previous } else { b - a };
            previous = local;
            let length2 = v.x * v.x + v.y * v.y;
            if length2 > 0.0 {
                edges.push((a, b, v, length2));
            }
            a = b;
        }
        from = end;
    }

    edges
}

#[test]
fn dab_sampling_resolves_short_turns_and_bounds_long_runs() {
    for (end, height, expected) in [
        (18., 10., 16),
        (18., 0.25, 9),
        (56., 0.8, 14),
        (18., 0., 6),
        (165., 1., 40),
        (5000., 10., 128),
    ] {
        let mut path = PathBuilder::new();
        path.move_to(0., 0.);
        path.cubic_to(0., height, end, height, end, 0.);
        let path = path.finish().unwrap();
        let edges = flatten_dabs(&path);
        assert_eq!(edges.len(), expected);
        assert_eq!(edges.last().unwrap().1, Point::from_xy(end, 0.));
        if end == 18. {
            assert_eq!(flatten(&path, Point::default()).len(), 6);
        }
    }
}

#[test]
fn stamp_chords_preserve_direction_after_large_integer_translation() {
    let draw = |x: f32, y: f32| {
        let mut path = PathBuilder::new();
        path.move_to(x, y);
        path.cubic_to(x - 12., y + 5., x - 28., y + 9., x - 40., y + 12.);
        flatten_dabs(&path.finish().unwrap())
    };
    let local = draw(0., 0.);
    let shifted = draw(4096., 9216.);
    assert_eq!(local.len(), shifted.len());
    for (a, b) in local.iter().zip(&shifted) {
        assert_eq!(a.2, b.2);
        assert_eq!(a.3, b.3);
    }
    assert_eq!(shifted.last().unwrap().1, Point::from_xy(4056., 9228.));
}

#[test]
fn shallow_stamp_arcs_reduce_spacing_variation_symmetrically() {
    let mut path = PathBuilder::new();
    path.move_to(0., 0.);
    path.cubic_to(24., 0.5, 58.5, 0.5, 82.5, 0.);
    let edges = flatten_dabs(&path.finish().unwrap());
    assert_eq!(edges.len(), 20);
    let uniform =
        3. * 0.95 * 0.95 * 0.05 * 24. + 3. * 0.95 * 0.05 * 0.05 * 58.5 + 0.05 * 0.05 * 0.05 * 82.5;
    assert!(edges[0].1.x > uniform && edges[0].1.x < 4.125);
    for (a, b) in edges.iter().zip(edges.iter().rev()) {
        assert!((a.0.x + b.1.x - 82.5).abs() < 0.0001);
        assert!(a.0.x < a.1.x);
    }
}

#[test]
fn unequal_stamp_handles_concentrate_samples_at_the_shorter_end() {
    let draw = |start, end, a, b| {
        let mut path = PathBuilder::new();
        path.move_to(start, 0.);
        path.cubic_to(a, 0.5, b, 0.5, end, 0.);
        flatten_dabs(&path.finish().unwrap())
    };
    let forward = draw(0., 80., 20., 55.);
    let reverse = draw(80., 0., 55., 20.);
    assert_eq!(forward.len(), 20);
    assert_eq!(forward.len(), reverse.len());
    assert!(forward[0].1.x < 3.);
    for (a, b) in forward.iter().zip(reverse.iter().rev()) {
        assert!(a.0.x < a.1.x);
        assert!((a.0 - b.1).length() < 0.0001);
    }
}

#[test]
fn bowed_stamp_arcs_concentrate_samples_at_short_handles() {
    let mut path = PathBuilder::new();
    path.move_to(0., 0.);
    path.cubic_to(10., 1.25, 30., 1.25, 40., 0.);
    let edges = flatten_dabs(&path.finish().unwrap());
    assert_eq!(edges.len(), 19);
    // Uniform parameter steps put the first sample beyond x = 1.5.
    assert!(edges[0].1.x < 1.5);
    assert!(edges[0].3 < edges[9].3);
    assert!(
        edges
            .windows(2)
            .all(|w| w[0].1 == w[1].0 && w[0].0.x < w[0].1.x)
    );
    assert_eq!(edges.last().unwrap().1, Point::from_xy(40., 0.));
}

fn cross(a: Point, b: Point) -> f32 {
    a.x * b.y - a.y * b.x
}

// Return the edge index and intersection where a side of the tail
// leaves the balloon. Count shared vertices on only one incident edge.
fn exit(edges: &[Edge], base: Point, tip: Point) -> Option<(usize, Point)> {
    let ray = tip - base;
    let mut hit = None;
    for (i, &(a, _, edge, _)) in edges.iter().enumerate() {
        let det = cross(ray, edge);
        if det == 0.0 {
            continue;
        }
        let t = cross(a - base, edge) / det;
        let u = cross(a - base, ray) / det;
        if (0.0..1.0).contains(&u) && (0.0..1.0).contains(&t) {
            if hit.is_some() {
                return None;
            }
            hit = Some((i, Point::from_xy(a.x + u * edge.x, a.y + u * edge.y)));
        }
    }
    hit
}

pub(super) fn curved_tail(knots: &[Point], tip: usize) -> Vec<Point> {
    // Each flank passes through its middle knot. Keep the two tangents
    // independent at the tip so the join stays pointed.
    let mut result = vec![knots[0]];
    for flank in [&knots[..=tip], &knots[tip..]] {
        if flank.len() == 2 {
            result.push(flank[1]);
            continue;
        }
        // Use the centered tangent at every interior knot, including
        // asymmetric tails with more than one shoulder on a flank.
        let tangent = |i: usize| {
            if i == 0 || i + 1 == flank.len() {
                return Point::default();
            }
            let delta = flank[i + 1] - flank[i - 1];
            Point::from_xy(delta.x / 6., delta.y / 6.)
        };
        for (i, pair) in flank.windows(2).enumerate() {
            let (start, end) = (pair[0], pair[1]);
            let (c, d) = (start + tangent(i), end - tangent(i + 1));
            let mut path = PathBuilder::new();
            path.move_to(start.x, start.y);
            path.cubic_to(c.x, c.y, d.x, d.y, end.x, end.y);
            if let Some(path) = path.finish() {
                result.extend(flatten(&path, Point::default()).iter().map(|e| e.1));
            }
        }
    }
    result
}

// Splice the exposed tail between its two intersections with the frame.
pub(super) struct Splice {
    body: Vec<Edge>,
    bases: [(usize, Point); 2],
}

pub(super) fn with_tail(path: &Path, mut points: Vec<Point>) -> Option<(Path, Splice)> {
    let edges = flatten(path, Point::default());
    let a = *points.first()?;
    let area: f32 = edges.iter().map(|&(p, q, _, _)| cross(p - a, q - a)).sum();
    let tail: f32 = points.windows(2).map(|p| cross(p[0] - a, p[1] - a)).sum();
    if area == 0. || tail == 0. {
        return None;
    }
    if area.signum() != tail.signum() {
        points.reverse();
    }
    let mut hits = points
        .windows(2)
        .enumerate()
        .filter_map(|(i, p)| exit(&edges, p[0], p[1]).map(|(edge, q)| (i, edge, q)));
    let (left, end, first) = hits.next()?;
    let (right, start, last) = hits.next()?;
    if hits.next().is_some() {
        return None;
    }
    let mut result = PathBuilder::new();
    result.move_to(first.x, first.y);
    for p in &points[left + 1..=right] {
        result.line_to(p.x, p.y);
    }
    result.line_to(last.x, last.y);
    let mut i = start;
    loop {
        let p = edges[i].1;
        result.line_to(p.x, p.y);
        i = (i + 1) % edges.len();
        if i == end {
            break;
        }
    }
    result.close();
    Some((
        result.finish()?,
        Splice {
            body: edges,
            bases: [(end, first), (start, last)],
        },
    ))
}

#[derive(Clone, Copy)]
pub(super) struct Pen {
    pub aa: u8,
    pub flat: bool,
    /// Clockwise rotation of the flat nib in canvas radians.
    pub angle: f32,
    pub pressure_tip: bool,
    pub dynamics: Option<SizeCurve>,
}

impl Pen {
    pub(super) fn tip_scale(self, record: &[u8]) -> Option<f32> {
        self.dynamics
            .filter(|curve| {
                self.pressure_tip && matches!(curve, SizeCurve::Pressure { flat: true, .. })
            })
            .map(|curve| curve.knot_scale(record))
    }
}

// Fill connected balloons before drawing the shared silhouette. Clipping
// pixels after stroking would leave two tapered spikes at acute crossings.
#[derive(Default)]
pub(super) struct Interiors(Vec<Contour>);

struct Contour {
    edges: Vec<Edge>,
    profile: Vec<[f32; 2]>,
    bounds: tiny_skia::Rect,
    offset: Point,
    radius: f32,
    pen: Pen,
    color: VectorColor,
    opacity: f64,
}

pub(super) fn inside(edges: &[Edge], p: Point) -> bool {
    let mut winding = 0;
    for &(a, b, v, _) in edges {
        if (a.y > p.y) != (b.y > p.y) && a.x + (p.y - a.y) * v.x / v.y > p.x {
            winding += if v.y > 0. { 1 } else { -1 };
        }
    }
    winding != 0
}

impl Interiors {
    pub(super) fn contains(&self, p: Point) -> bool {
        self.0.iter().any(|c| inside(&c.edges, p))
    }
    pub(super) fn flush(&mut self, pixmap: &mut PixmapMut<'_>) {
        self.flush_against(pixmap, &[]);
    }

    pub(super) fn flush_against(&mut self, pixmap: &mut PixmapMut<'_>, additional: &[&[Edge]]) {
        for (index, contour) in self.0.iter().enumerate() {
            let others = self
                .0
                .iter()
                .enumerate()
                .filter(|(i, other)| {
                    index != *i && contour.bounds.intersect(&other.bounds).is_some()
                })
                .map(|(_, c)| c.edges.as_slice())
                .chain(additional.iter().copied())
                .collect::<Vec<_>>();
            paint_contour(pixmap, contour, &others);
        }
        self.0.clear();
    }
}

pub(super) fn winding_sign(edges: &[Edge]) -> f32 {
    edges.first().map_or(1., |&(origin, _, _, _)| {
        edges
            .iter()
            .map(|&(a, b, _, _)| cross(a - origin, b - origin))
            .sum::<f32>()
            .signum()
    })
}

// A segment can enter and leave another balloon several times. Split at
// every crossing, then test the winding at each interval's midpoint.
pub(super) fn exposed(
    edge: Edge,
    winding: f32,
    others: &[&[Edge]],
    cuts: &mut Vec<f32>,
    mut emit: impl FnMut(f32, f32),
) {
    if others.is_empty() {
        emit(0., 1.);
        return;
    }
    let (a, b, v, _) = edge;
    cuts.clear();
    cuts.extend([0., 1.]);
    for &other in others {
        for &(q, r, w, _) in other {
            if a.x.max(b.x) < q.x.min(r.x)
                || a.x.min(b.x) > q.x.max(r.x)
                || a.y.max(b.y) < q.y.min(r.y)
                || a.y.min(b.y) > q.y.max(r.y)
            {
                continue;
            }
            let det = cross(v, w);
            if det == 0. {
                continue;
            }
            let t = cross(q - a, w) / det;
            let u = cross(q - a, v) / det;
            if t > 0. && t < 1. && (0.0..=1.).contains(&u) {
                cuts.push(t);
            }
        }
    }
    cuts.sort_unstable_by(f32::total_cmp);
    for pair in cuts.windows(2) {
        let (lo, hi) = (pair[0], pair[1]);
        if hi <= lo {
            continue;
        }
        let t = (lo + hi) * 0.5;
        // Probe just outside the stroke centerline so coincident outlines
        // retain their outer border in either traversal direction.
        let bias = winding * (1. / 128.) / v.length();
        let p = Point::from_xy(a.x + t * v.x + bias * v.y, a.y + t * v.y - bias * v.x);
        if !others.iter().any(|c| inside(c, p)) {
            emit(lo, hi);
        }
    }
}

// A flat pen can store a descending speed graph alongside its
// pressure graph. Only accept monotone cubic curves with level ends.
#[derive(Clone, Copy)]
pub(super) struct SpeedLimit {
    floor: f32,
    x1: f32,
    x2: f32,
}

impl SpeedLimit {
    pub(super) fn read(floor: f32, bytes: &[u8]) -> Option<Self> {
        let ([a, b, x1, y1, x2, y2, c, d], []) = bytes.as_chunks::<8>() else {
            return None;
        };
        let [a, b, x1, y1, x2, y2, c, d] =
            [*a, *b, *x1, *y1, *x2, *y2, *c, *d].map(f64::from_be_bytes);
        ((a, b, y1, y2, c, d) == (0., 1., 1., 0., 1., 0.)
            && (0.0..=1.).contains(&floor)
            && (0.0..=1.).contains(&x2)
            && (0.0..=x2).contains(&x1))
        .then_some(Self {
            floor,
            x1: x1 as f32,
            x2: x2 as f32,
        })
    }

    fn at(self, speed: f32) -> f32 {
        if !(0.0..=1.).contains(&speed) || speed == 0. {
            return 1.;
        }
        if speed == 1. {
            return self.floor;
        }
        let (mut lo, mut hi) = (0., 1.);
        for _ in 0..16 {
            let t = (lo + hi) * 0.5;
            let x = t * (3. * (1. - t) * ((1. - t) * self.x1 + t * self.x2) + t * t);
            if x < speed {
                lo = t;
            } else {
                hi = t;
            }
        }
        let t = (lo + hi) * 0.5;
        1. - (1. - self.floor) * t * t * (3. - 2. * t)
    }
}

#[test]
fn flat_speed_curves_keep_slow_strokes_and_limit_fast_ones() {
    let bytes = [0_f64, 1., 0.25, 1., 0.75, 0., 1., 0.]
        .map(f64::to_be_bytes)
        .concat();
    let limit = SpeedLimit::read(0.3, &bytes).unwrap();
    assert_eq!(limit.at(0.), 1.);
    assert_eq!(limit.at(1.), 0.3);
    assert!((limit.at(0.5) - 0.65).abs() < 0.0001);
    assert!(limit.at(0.25) > limit.at(0.5));
    assert_eq!(limit.at(f32::NAN), 1.);
    assert!(SpeedLimit::read(0.3, &bytes[..48]).is_none());
    let curve = SizeCurve::Pressure {
        floor: 0.,
        control: [0.5, 0.5],
        flat: true,
        speed_taper: false,
        speed_limit: Some(limit),
    };
    let mut point = [0u8; 48];
    point[36..40].copy_from_slice(&1f32.to_be_bytes());
    point[44..48].copy_from_slice(&0.5f32.to_be_bytes());
    assert!((curve.knot_scale(&point) - 1.38).abs() < 0.001);
    point[36..40].copy_from_slice(&0.25f32.to_be_bytes());
    assert_eq!(curve.knot_scale(&point), 0.5);
    point[34] = 16;
    assert_eq!(curve.knot_scale(&point), 1.);
}

#[derive(Clone, Copy)]
pub(super) enum SizeCurve {
    Velocity {
        floor: f32,
        strength: f32,
        gamma: f32,
        full_start: bool,
    },
    Pressure {
        floor: f32,
        control: [f64; 2],
        flat: bool,
        speed_taper: bool,
        speed_limit: Option<SpeedLimit>,
    },
}

impl SizeCurve {
    pub fn read(bytes: &[u8]) -> Option<Self> {
        if bytes.get(..4)? != 241u32.to_be_bytes() {
            return None;
        }
        // Extended records append a selector after the speed curve.
        // The preceding graph index can differ between documents.
        let graph = u32::from_be_bytes(bytes.get(16..20)?.try_into().ok()?);
        let pressure = u32::from_be_bytes(bytes.get(8..12)?.try_into().ok()?);
        match (bytes.len(), graph) {
            // The compact form can also reference consecutive pressure
            // and speed graphs after other styles have been inserted.
            (32, id) if pressure > 0 && pressure.checked_add(1) == Some(id) => {}
            (32, 2 | 6) => {}
            (36, id)
                if id > 0
                    && id.checked_add(1)
                        == Some(u32::from_be_bytes(bytes[32..].try_into().ok()?)) => {}
            _ => return None,
        }
        let param = |i: usize| f32::from_be_bytes(bytes[i..i + 4].try_into().unwrap());
        let (floor, strength, gamma) = (param(20), param(24), param(28));
        ((0.0..=1.).contains(&floor)
            && (0.0..=1.).contains(&strength)
            && (0.1..=10.).contains(&gamma))
        .then_some(Self::Velocity {
            floor,
            strength,
            gamma,
            full_start: bytes.len() == 32 && pressure > 0 && param(12) == 1.,
        })
    }

    pub fn pressure_source(bytes: &[u8]) -> Option<(f32, u32)> {
        // Bit 6 appends a speed response. The extended round pen
        // stores an additional modifier after the two graph parameters.
        let (words, []) = bytes.as_chunks::<4>() else {
            return None;
        };
        let (lo, id) = match words {
            [[0, 0, 0, 17], lo, id] | [[0, 0, 0, 81], lo, id, [0, 0, 0, 0]] => (lo, id),
            [[0, 0, 0, 209], lo, id, speed, modifier]
                if (f32::from_be_bytes(*speed) - 0.2).abs() < 1e-6
                    && f32::from_be_bytes(*modifier) == 0.75 =>
            {
                (lo, id)
            }
            _ => return None,
        };
        let floor = f32::from_be_bytes(*lo);
        let graph = u32::from_be_bytes(*id);
        ((0.0..=1.).contains(&floor) && graph > 0).then_some((floor, graph))
    }

    pub fn pressure_graph(
        floor: f32,
        controls: &[u8],
        flat: bool,
        speed_taper: bool,
    ) -> Option<Self> {
        // A two-point diagonal is the identity response. Use its
        // midpoint as a quadratic control to share the pressure path.
        if !flat
            && speed_taper
            && controls.len() == 32
            && (0.0..=1.).contains(&floor)
            && controls
                .as_chunks::<8>()
                .0
                .iter()
                .copied()
                .map(f64::from_be_bytes)
                .eq([0., 0., 1., 1.])
        {
            return Some(Self::Pressure {
                floor,
                control: [0.5, 0.5],
                flat,
                speed_taper,
                speed_limit: None,
            });
        }
        let ([x0, y0, x, y, x1, y1], []) = controls.as_chunks::<8>() else {
            return None;
        };
        let [x0, y0, x, y, x1, y1] = [*x0, *y0, *x, *y, *x1, *y1].map(f64::from_be_bytes);
        ((0.0..=1.).contains(&floor)
            && (x0, y0, x1, y1) == (0., 0., 1., 1.)
            && (0.0..=1.).contains(&x)
            && (0.0..=1.).contains(&y))
        .then_some(Self::Pressure {
            floor,
            control: [x, y],
            flat,
            speed_taper,
            speed_limit: None,
        })
    }

    // Use the same radius at a pointed join as on its adjacent edges.
    // Edited widths already include the pressure response.
    pub(super) fn knot_scale(self, record: &[u8]) -> f32 {
        let (offset, scale) = match self {
            Self::Velocity { .. } => (44, 2.),
            Self::Pressure { .. } if record[34] & 0x10 != 0 => return 1.,
            Self::Pressure { flat, .. } => (36, if flat { 2. } else { 1. }),
        };
        let value = f32::from_be_bytes(record[offset..offset + 4].try_into().unwrap());
        if (0.0..=1.).contains(&value) {
            let radius = scale * self.diameter_factor(value);
            if let Self::Pressure {
                speed_limit: Some(limit),
                flat: true,
                ..
            } = self
            {
                let speed = f32::from_be_bytes(record[44..48].try_into().unwrap());
                // Allow for the inward AA shoulder of a flat nib.
                return radius.min(scale * (limit.at(speed) + 0.04).min(1.));
            }
            if let Self::Pressure {
                speed_taper: true, ..
            } = self
            {
                let speed = f32::from_be_bytes(record[44..48].try_into().unwrap());
                if (0.0..=1.).contains(&speed) {
                    return radius * (1. - speed);
                }
            }
            radius
        } else {
            1.
        }
    }

    fn diameter_factor(self, value: f32) -> f32 {
        match self {
            Self::Velocity {
                floor,
                strength,
                gamma,
                full_start,
            } => {
                let response = (1. - value).powf(gamma);
                if full_start {
                    // Compact dual-input pens retain the nominal diameter
                    // at rest. Strength attenuates the loss from motion.
                    1. - (1. - floor) * strength * (1. - response)
                } else {
                    floor + (1. - floor) * strength * response
                }
            }
            Self::Pressure {
                floor,
                control: [x, y],
                ..
            } => {
                // Invert the horizontal component of the quadratic,
                // using the root that stays finite for a linear axis.
                let u = f64::from(value);
                let t = if u == 0. {
                    0.
                } else {
                    u / (x + (x * x + (1. - 2. * x) * u).max(0.).sqrt())
                };
                floor + (1. - floor) * (t * (2. * y + (1. - 2. * y) * t)) as f32
            }
        }
    }
}

// Locate knots in the flattened contour, which may start partway around
// the body after a tail splice. Interpolate the radii by arc length.
fn pressure(
    edges: &[Edge],
    stroke: crate::VectorStroke<'_>,
    tail: Option<(crate::VectorStroke<'_>, Splice)>,
    curve: Option<SizeCurve>,
    offset: Point,
    radius: f32,
) -> Vec<f32> {
    let mut knots = vec![];
    for p in stroke.points() {
        let (Some(pos), Some(f)) = (p.position(), p.factors()) else {
            return vec![];
        };
        let pt = Point::from_xy(pos.x() as f32, pos.y() as f32) + offset;
        let w = f.width_factor();
        if !w.is_finite() || w < 0. {
            return vec![];
        }
        knots.push((pt, w));
    }
    let scale = radius * knots.len() as f32 / knots.iter().map(|p| p.1).sum::<f32>();
    if let Some(curve) = curve {
        for (k, record) in knots.iter_mut().zip(
            stroke
                .raw_points()
                .chunks_exact(stroke.layout().point_size() as usize),
        ) {
            k.1 *= curve.knot_scale(record);
        }
    }
    if let Some((tail, splice)) = tail {
        // A tail can hide a pressure knot. Sample the intact body at
        // both intersections before interpolating the exposed contour.
        let widths = pressure(&splice.body, stroke, None, curve, Point::default(), radius);
        for (index, point) in splice.bases {
            if widths.is_empty() {
                knots.push((point + offset, radius / scale));
            } else {
                let (a, _, v, norm) = splice.body[index];
                let d = point - a;
                let t = ((d.x * v.x + d.y * v.y) / norm).clamp(0., 1.);
                let r = widths[index] + t * (widths[(index + 1) % widths.len()] - widths[index]);
                knots.push((point + offset, r / scale));
            }
        }
        for p in tail.points() {
            if let (Some(pos), Some(f)) = (p.position(), p.factors())
                && f.width_factor().is_finite()
                && f.width_factor() > 0.
            {
                knots.push((
                    Point::from_xy(pos.x() as f32, pos.y() as f32) + offset,
                    f.width_factor(),
                ));
            }
        }
    }
    if curve.is_none() && knots.windows(2).all(|k| k[0].1 == k[1].1) {
        return vec![];
    }
    let anchors = edges
        .iter()
        .enumerate()
        .filter_map(|(i, e)| {
            knots
                .iter()
                .find(|k| k.0 == e.0)
                .map(|k| (i, (k.1 * scale).min(64.)))
        })
        .collect::<Vec<_>>();
    if anchors.len() < 2 {
        return vec![];
    }
    let mut widths = vec![radius; edges.len()];
    for (&(start, a), &(end, b)) in anchors.iter().zip(anchors.iter().cycle().skip(1)) {
        let end = if end > start { end } else { end + edges.len() };
        let length = (start..end)
            .map(|j| edges[j % edges.len()].3.sqrt())
            .sum::<f32>();
        let mut distance = 0.;
        for j in start..end {
            let i = j % edges.len();
            widths[i] = a + (b - a) * (distance / length);
            distance += edges[i].3.sqrt();
        }
    }
    widths
}

pub(super) fn outline(
    pixmap: &mut PixmapMut<'_>,
    path: &Path,
    transform: Transform,
    (radius, stroke, tail): (
        f32,
        crate::VectorStroke<'_>,
        Option<(crate::VectorStroke<'_>, Splice)>,
    ),
    pen: Pen,
    (color, opacity): (VectorColor, f64),
    union: &mut Interiors,
) {
    let radius = if pen.flat { radius * 0.5 } else { radius };
    let offset = Point::from_xy(transform.tx, transform.ty);
    let edges = flatten(path, offset);
    // Body and tail meet at a position, but need not share a radius.
    // A constant tail retains its own pen on both flanks even
    // when a wider pressure knot is hidden behind its base.
    let tail_width = tail.as_ref().and_then(|(tail, splice)| {
        let width = tail.point(0)?.factors()?.width_factor();
        if width <= 0.
            || !width.is_finite()
            || !tail
                .points()
                .all(|p| p.factors().is_some_and(|f| f.width_factor() == width))
        {
            return None;
        }
        let end = edges
            .iter()
            .position(|e| e.0 == splice.bases[1].1 + offset)?;
        let r = stroke.style()?.brush_radius()? as f32 * width;
        let r = if pen.flat {
            let index = if matches!(pen.dynamics?, SizeCurve::Pressure { .. }) {
                36
            } else {
                44
            };
            let input =
                |record: &[u8]| f32::from_be_bytes(record[index..index + 4].try_into().unwrap());
            let mut records = tail
                .raw_points()
                .chunks_exact(tail.layout().point_size() as usize);
            let value = input(records.next()?);
            if !(0.0..=1.).contains(&value) || !records.all(|p| input(p) == value) {
                return None;
            }
            r * pen.dynamics?.diameter_factor(value)
        } else {
            r
        };
        Some((end, r.min(64.)))
    });
    let widths = pressure(&edges, stroke, tail, pen.dynamics, offset, radius);
    let mut profile = widths
        .iter()
        .zip(widths.iter().cycle().skip(1))
        .map(|(&a, &b)| [a, b])
        .collect::<Vec<_>>();
    if let Some((end, r)) = tail_width
        && !profile.is_empty()
    {
        profile[..end].fill([r, r]);
    }
    if union.0.len() == 64 {
        union.flush(pixmap);
    }
    union.0.push(Contour {
        edges,
        profile,
        bounds: path.bounds(),
        offset,
        radius,
        pen,
        color,
        opacity,
    });
}

// Rotate into the nib frame before measuring the short axis at twice
// its canvas scale. Apply this map to both the segment and the sample.
fn flat_coordinates(x: f32, y: f32, (sin, cos): (f32, f32)) -> (f32, f32) {
    (x * cos + y * sin, 2. * (y * cos - x * sin))
}

#[test]
fn flat_nib_distances_follow_the_rotated_axes() {
    let axes = std::f32::consts::FRAC_PI_4.sin_cos();
    let (x, y) = flat_coordinates(3., 3., axes);
    let (u, v) = flat_coordinates(-3., 3., axes);
    assert!(x > 0. && y.abs() < 1e-5);
    assert!(u.abs() < 1e-5 && (v - 2. * x).abs() < 1e-5);
    assert_eq!(flat_coordinates(2., 1., (0., 1.)), (2., 2.));
}

fn paint_contour(pixmap: &mut PixmapMut<'_>, contour: &Contour, others: &[&[Edge]]) {
    let Contour {
        ref edges,
        ref profile,
        bounds,
        offset,
        radius,
        pen,
        color,
        opacity,
    } = *contour;
    let aa = pen.aa;
    let axes = pen.angle.sin_cos();
    let soft_taper =
        aa == 1 && !pen.pressure_tip && light_flat_stroke(pen.dynamics, radius, profile);
    let reach = profile
        .iter()
        .flatten()
        .copied()
        .fold(radius.max(1.2), f32::max);
    let rectangle = aa != 0
        && edges.len() == 4
        && edges.iter().all(|&(a, b, _, _)| {
            (a.x == b.x && (a.x == bounds.left() + offset.x || a.x == bounds.right() + offset.x))
                || (a.y == b.y
                    && (a.y == bounds.top() + offset.y || a.y == bounds.bottom() + offset.y))
        });
    let left = (bounds.left() + offset.x - reach).floor() as usize;
    let right = pixmap
        .width()
        .min((bounds.right() + offset.x + reach).ceil() as u32) as usize;
    let top = (bounds.top() + offset.y - reach).floor() as usize;
    let bottom = pixmap
        .height()
        .min((bounds.bottom() + offset.y + reach).ceil() as u32) as usize;
    let stride = pixmap.width() as usize;
    let [r, g, b] = color.rgb_8bit();
    let pixels = pixmap.data_mut();
    // Bound scratch space independently of the canvas size.
    const BLOCK: usize = 256;
    let mut cuts = Vec::new();
    let winding = winding_sign(edges);
    let mut visible = Vec::with_capacity(edges.len());
    for (index, &edge) in edges.iter().enumerate() {
        exposed(edge, winding, others, &mut cuts, |lo, hi| {
            visible.push((index, lo, hi))
        });
    }
    for y in top..bottom {
        let py = y as f32 + 0.5;

        for x in (left..right).step_by(BLOCK) {
            let limit = (right - x).min(BLOCK);
            let mut distances = [f32::INFINITY; BLOCK];
            let mut tapered = [0.0_f32; BLOCK];
            for &(index, start, end) in &visible {
                let (a, b, v, length2) = edges[index];
                if py < a.y.min(b.y) - reach || py > a.y.max(b.y) + reach {
                    continue;
                }
                let lo = x.max((a.x.min(b.x) - reach).floor() as usize);
                let hi = (x + limit).min((a.x.max(b.x) + reach).ceil() as usize);
                let (vx, vy, norm) = if pen.flat {
                    let (vx, vy) = flat_coordinates(v.x, v.y, axes);
                    (vx, vy, vx * vx + vy * vy)
                } else {
                    (v.x, v.y, length2)
                };
                for col in lo..hi {
                    let dx = col as f32 + 0.5 - a.x;
                    let dy = py - a.y;
                    let (dx, dy) = if pen.flat {
                        flat_coordinates(dx, dy, axes)
                    } else {
                        (dx, dy)
                    };
                    let t = ((dx * vx + dy * vy) / norm).clamp(start, end);
                    let u = dx - t * vx;
                    let w = dy - t * vy;
                    let mut squared = u * u + w * w;
                    if !profile.is_empty() {
                        let [r0, r1] = profile[index];
                        let r = r0 + t * (r1 - r0);
                        if soft_taper && r < 5. {
                            tapered[col - x] = tapered[col - x].max(flat_taper(r, squared));
                            continue;
                        }
                        squared *= radius * radius / (r * r).max(0.0001);
                    } else if aa == 0 {
                        // At an axis extremum exactly on a pixel boundary CSP
                        // assigns the tie to the left/top side of the pen.
                        let end = if t < 0.5 { a } else { b };
                        let ex = col as f32 + 0.5 - end.x;
                        let ey = py - end.y;
                        if (ex == 0.0 && ey.abs() == radius) || (ey == 0.0 && ex.abs() == radius) {
                            squared = if ex + ey < 0.0 { 0.0 } else { radius * radius };
                        }
                    }
                    distances[col - x] = distances[col - x].min(squared);
                }
            }
            for (i, &d) in distances[..limit].iter().enumerate() {
                if d > reach * reach && tapered[i] == 0. {
                    continue;
                }

                let mut ink = coverage(aa, radius, d.sqrt()).max(tapered[i]);
                if rectangle {
                    let px = (x + i) as f32 + 0.5 - offset.x;
                    let dx = (px - bounds.left()).min(bounds.right() - px);
                    let dy = (py - offset.y - bounds.top()).min(bounds.bottom() + offset.y - py);
                    if dx.abs() < reach && dy.abs() < reach {
                        ink = corner_coverage(aa, radius, dx, dy, ink);
                    }
                }
                let alpha = (ink * opacity.clamp(0.0, 1.0) as f32 * 255.0).round() as u32;
                let index = (y * stride + x + i) * 4;
                for (dst, src) in pixels[index..index + 4].iter_mut().zip([r, g, b, 255]) {
                    *dst = ((u32::from(src) * alpha + u32::from(*dst) * (255 - alpha) + 127) / 255)
                        as u8;
                }
            }
        }
    }
}

// Only apply the soft shoulder to light strokes throughout. A heavy
// stroke can pass through the same narrow widths at a pointed join.
// Compare in nib space, after the nonlinear pressure response.
fn light_flat_stroke(curve: Option<SizeCurve>, radius: f32, profile: &[[f32; 2]]) -> bool {
    let Some(curve @ SizeCurve::Pressure { flat: true, .. }) = curve else {
        return false;
    };
    let limit = 2. * radius * curve.diameter_factor(0.25);
    !profile.is_empty() && profile.iter().flatten().all(|&r| r <= limit)
}

#[test]
fn a_short_narrow_join_does_not_make_a_heavy_stroke_light() {
    let curve = Some(SizeCurve::Pressure {
        floor: 0.3,
        control: [0.5, 0.5],
        flat: true,
        speed_taper: false,
        speed_limit: None,
    });
    assert!(light_flat_stroke(curve, 5., &[[3., 4.], [4., 3.]]));
    assert!(!light_flat_stroke(curve, 5., &[[3., 4.], [4., 8.]]));
    assert!(!light_flat_stroke(None, 5., &[[3., 4.]]));
}

// In the narrow end of a pressure taper the weak AA ramp spans most
// of the flat tip. Measure it in local nib coordinates before taking
// the union with adjacent, wider impressions.
fn flat_taper(radius: f32, squared: f32) -> f32 {
    if radius <= 0. || squared >= radius * radius {
        return 0.;
    }
    ((0.84 * radius - squared.sqrt()) / (radius * 0.65).min(3.)).clamp(0., 1.)
}

#[test]
fn narrow_flat_taper_keeps_a_solid_center_and_soft_shoulders() {
    assert_eq!(flat_taper(0., 0.), 0.);
    for radius in [2., 4., 4.75] {
        let ink = |fraction: f32| flat_taper(radius, (fraction * radius).powi(2));
        assert_eq!(ink(0.), 1.);
        assert!(ink(0.25) > ink(0.5) && ink(0.5) > ink(0.75));
        assert!(ink(0.75) > 0.);
        assert_eq!(ink(1.), 0.);
    }
}

// Measured solid-pen opacity at quarter-pixel steps inwards. Interpolate
// between measured diameters and saturate beyond the opaque core.
fn coverage(aa: u8, radius: f32, distance: f32) -> f32 {
    if aa == 0 {
        return if distance < radius { 1.0 } else { 0.0 };
    }
    let sample = |profile: &[u8], depth: f32| {
        let t = (depth * 4.0).clamp(0.0, (profile.len() - 1) as f32);
        let i = (t as usize).min(profile.len() - 2);
        let a = f32::from(profile[i]);
        (a + (f32::from(profile[i + 1]) - a) * (t - i as f32)) / 255.0
    };
    if radius < 1.0 {
        return sample(&[0, 25, 69, 101, 115], 1.0 - distance);
    }
    const TWO: &[u8] = &[0, 55, 128, 188, 214];
    const THREE: &[u8] = &[0, 44, 109, 166, 204, 228, 240];
    const FIVE: &[u8] = &[0, 33, 87, 139, 182, 210, 229, 241, 247, 251, 253];
    const SIX: &[u8] = &[0, 37, 96, 153, 193, 221, 239, 248, 252, 254, 255];
    const EIGHT: &[u8] = &[0, 42, 111, 167, 208, 232, 246, 252, 254, 255];
    let profiles: &[(f32, &[u8])] = match aa {
        1 => &[
            (2., TWO),
            (3., THREE),
            (5., &[0, 54, 136, 198, 234, 251, 255]),
            (6., &[0, 61, 147, 208, 241, 253, 255]),
            (12., &[0, 84, 179, 237, 252, 255]),
        ],
        2 => &[
            (2., TWO),
            (3., THREE),
            (5., FIVE),
            (6., SIX),
            (8., EIGHT),
            (10., &[0, 47, 120, 179, 218, 239, 249, 254, 255]),
            (12., &[0, 51, 126, 189, 225, 244, 252, 255]),
            (22., &[0, 42, 110, 168, 209, 234, 247, 253, 255]),
        ],
        _ => &[
            (2., TWO),
            (3., THREE),
            (5., FIVE),
            (
                6.,
                &[0, 32, 82, 130, 172, 202, 223, 237, 245, 250, 253, 254, 255],
            ),
            (12., SIX),
        ],
    };
    let diameter = 2.0 * radius;
    let depth = radius - distance;
    for pair in profiles.windows(2) {
        let (lo, a) = pair[0];
        let (hi, b) = pair[1];
        if diameter <= hi {
            let t = (diameter - lo) / (hi - lo);
            return sample(a, depth) * (1.0 - t) + sample(b, depth) * t;
        }
    }
    sample(profiles[profiles.len() - 1].1, depth)
}

// Two perpendicular pen passes overlap inside the join. Outside, each
// pass terminates at the corner and deposits only part of its usual ink.
fn corner_coverage(aa: u8, radius: f32, x: f32, y: f32, ink: f32) -> f32 {
    if x > 0.0 && y > 0.0 {
        let other = coverage(aa, radius, x.max(y));
        return ink + (1.0 - ink) * other * (radius * 0.6).clamp(0.55, 1.0);
    }
    if x < 0.0 && y < 0.0 && radius > 1.0 {
        let fraction = (0.5 + 0.2 / radius - 0.07 * (-x).min(-y)).clamp(0.3, 1.0);
        return 1.0 - (1.0 - ink).powf(fraction);
    }
    ink
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn speed_scales_the_pressure_result_including_its_floor() {
        let curve = SizeCurve::Pressure {
            floor: 0.5,
            control: [0.5, 0.5],
            flat: false,
            speed_taper: true,
            speed_limit: None,
        };
        let mut point = [0_u8; 88];
        point[36..40].copy_from_slice(&0.5_f32.to_be_bytes());
        assert_eq!(curve.knot_scale(&point), 0.75);
        point[44..48].copy_from_slice(&0.25_f32.to_be_bytes());
        assert_eq!(curve.knot_scale(&point), 0.5625);
        point[34] = 0x10;
        assert_eq!(curve.knot_scale(&point), 1.);
    }

    #[test]
    fn tail_keeps_exposed_knots_in_both_directions() {
        let body = PathBuilder::from_rect(tiny_skia::Rect::from_xywh(0., 0., 20., 20.).unwrap());
        let mut tail = vec![
            Point::from_xy(12., 16.),
            Point::from_xy(14., 22.),
            Point::from_xy(16., 28.),
            Point::from_xy(10., 23.),
            Point::from_xy(8., 16.),
        ];
        for _ in 0..2 {
            let (result, _) = with_tail(&body, tail.clone()).unwrap();
            assert_eq!(result.bounds().bottom(), 28.);
            assert!(result.points().contains(&Point::from_xy(10., 23.)));
            tail.reverse();
        }
    }

    #[test]
    fn linear_round_pen_combines_speed_and_pressure_before_manual_edits() {
        let data = [
            209,
            0.25f32.to_bits(),
            7,
            0.2f32.to_bits(),
            0.75f32.to_bits(),
        ]
        .map(u32::to_be_bytes)
        .concat();
        let (floor, id) = SizeCurve::pressure_source(&data).unwrap();
        assert_eq!(id, 7);
        assert!(SizeCurve::pressure_source(&data[..16]).is_none());
        let graph = [0f64, 0., 1., 1.].map(f64::to_be_bytes).concat();
        let curve = SizeCurve::pressure_graph(floor, &graph, false, true).unwrap();
        let mut record = [0u8; 88];
        record[36..40].copy_from_slice(&0.5f32.to_be_bytes());
        record[44..48].copy_from_slice(&0.25f32.to_be_bytes());
        assert_eq!(curve.knot_scale(&record), 0.46875);
        record[34] = 0x10;
        assert_eq!(curve.knot_scale(&record), 1.);
        assert!(SizeCurve::pressure_graph(floor, &[0; 32], false, true).is_none());
    }

    #[test]
    fn pressure_curve_inverts_the_input_axis_and_respects_minimum_width() {
        let controls = [0f64, 0., 0.75, 0.25, 1., 1.]
            .map(f64::to_be_bytes)
            .concat();
        let mut bytes = [17u32, 0.5f32.to_bits(), 42, 0]
            .map(u32::to_be_bytes)
            .concat();
        assert_eq!(SizeCurve::pressure_source(&bytes[..12]), Some((0.5, 42)));
        assert!(SizeCurve::pressure_source(&bytes).is_none());
        bytes[3] = 81;
        assert_eq!(SizeCurve::pressure_source(&bytes), Some((0.5, 42)));
        bytes[15] = 1;
        assert!(SizeCurve::pressure_source(&bytes).is_none());
        let curve = SizeCurve::pressure_graph(0.5, &controls, false, false).unwrap();
        assert_eq!(curve.diameter_factor(0.), 0.5);
        assert_eq!(curve.diameter_factor(0.625), 0.6875);
        assert_eq!(curve.diameter_factor(1.), 1.);
        assert!(SizeCurve::pressure_graph(0.5, &controls[..32], false, false).is_none());
    }

    #[test]
    fn compact_dual_input_pen_retains_full_diameter_at_rest() {
        let data = [
            241,
            0.25f32.to_bits(),
            7,
            1f32.to_bits(),
            8,
            0.5f32.to_bits(),
            0.75f32.to_bits(),
            2f32.to_bits(),
        ]
        .map(u32::to_be_bytes)
        .concat();
        let curve = SizeCurve::read(&data).unwrap();
        assert_eq!(curve.diameter_factor(0.), 1.);
        assert_eq!(curve.diameter_factor(0.5), 0.71875);
        assert_eq!(curve.diameter_factor(1.), 0.625);
    }

    #[test]
    fn velocity_curve_preserves_floor_and_rejects_invalid_exponents() {
        let mut data = [0; 32];
        data[..4].copy_from_slice(&241u32.to_be_bytes());
        data[16..20].copy_from_slice(&2u32.to_be_bytes());
        for (offset, value) in [(20, 0.25f32), (24, 0.75), (28, 2.)] {
            data[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
        }
        let curve = SizeCurve::read(&data).unwrap();
        assert_eq!(curve.diameter_factor(0.), 0.8125);
        assert_eq!(curve.diameter_factor(1.), 0.25);
        assert!(curve.diameter_factor(0.25) > curve.diameter_factor(0.75));
        data[16..20].copy_from_slice(&6u32.to_be_bytes());
        assert_eq!(
            SizeCurve::read(&data).unwrap().diameter_factor(0.5),
            curve.diameter_factor(0.5)
        );
        let mut extended = data.to_vec();
        extended[16..20].copy_from_slice(&3u32.to_be_bytes());
        assert!(SizeCurve::read(&extended).is_none());
        extended.extend(4u32.to_be_bytes());
        assert_eq!(
            SizeCurve::read(&extended).unwrap().diameter_factor(0.25),
            curve.diameter_factor(0.25)
        );
        // Inserting a style renumbers the graph and its following selector.
        extended[16..20].copy_from_slice(&2u32.to_be_bytes());
        extended[32..].copy_from_slice(&3u32.to_be_bytes());
        assert_eq!(
            SizeCurve::read(&extended).unwrap().diameter_factor(0.25),
            curve.diameter_factor(0.25)
        );
        extended[35] = 0;
        assert!(SizeCurve::read(&extended).is_none());
        data[16..20].copy_from_slice(&4u32.to_be_bytes());
        assert!(SizeCurve::read(&data).is_none());
        data[8..12].copy_from_slice(&3u32.to_be_bytes());
        assert_eq!(
            SizeCurve::read(&data).unwrap().diameter_factor(0.5),
            curve.diameter_factor(0.5)
        );
        data[16..20].copy_from_slice(&2u32.to_be_bytes());
        data[28..].copy_from_slice(&f32::NAN.to_be_bytes());
        assert!(SizeCurve::read(&data).is_none());
        assert!(SizeCurve::read(&data[..29]).is_none());
    }

    #[test]
    fn crossings_preserve_only_the_exposed_intervals() {
        let path = PathBuilder::from_rect(tiny_skia::Rect::from_xywh(2., 1., 4., 6.).unwrap());
        let edges = flatten(&path, Point::default());
        let test = |a: Point, b: Point, winding| {
            let v = b - a;
            let mut result = vec![];
            exposed(
                (a, b, v, v.x * v.x + v.y * v.y),
                winding,
                &[&edges],
                &mut vec![],
                |lo, hi| result.push((lo, hi)),
            );
            result
        };
        assert_eq!(
            test(Point::from_xy(0., 3.), Point::from_xy(8., 3.), 1.),
            [(0., 0.25), (0.75, 1.)]
        );
        let a = Point::from_xy(2., 1.);
        let b = Point::from_xy(6., 1.);
        assert_eq!(test(a, b, 1.), [(0., 1.)]);
        assert_eq!(test(b, a, -1.), [(0., 1.)]);
        assert!(test(a, b, -1.).is_empty());
    }

    #[test]
    fn asymmetric_tail_only_curves_the_side_with_an_extra_knot() {
        let knots = [(0., 0.), (10., 12.), (5., 10.), (0., 4.)].map(|(x, y)| Point::from_xy(x, y));
        let curve = curved_tail(&knots, 1);
        assert_eq!(&curve[..2], &knots[..2]);
        assert!(curve.contains(&knots[2]));
        assert!(curve.len() > 4);
        let mut reverse = knots;
        reverse.reverse();
        let curve = curved_tail(&reverse, 2);
        assert_eq!(&curve[curve.len() - 2..], &reverse[2..]);
    }

    #[test]
    fn curved_tail_preserves_extra_knots_on_either_flank() {
        let mut knots = [
            (0., 0.),
            (6., 2.),
            (20., 10.),
            (12., 8.),
            (4., 7.),
            (0., 4.),
        ]
        .map(|(x, y)| Point::from_xy(x, y));
        for tip in [2, 3] {
            let path = curved_tail(&knots, tip);
            let mut points = path.iter();
            for knot in knots {
                assert!(points.any(|p| *p == knot));
            }
            assert_eq!(path.last(), knots.last());
            knots.reverse();
        }
    }

    #[test]
    fn curved_tail_keeps_its_tip_and_both_shoulders() {
        let knots =
            [(0., 0.), (4., 2.), (20., 18.), (2., 6.), (0., 4.)].map(|(x, y)| Point::from_xy(x, y));
        let curve = curved_tail(&knots, 2);
        assert!(curve.len() > knots.len());
        for k in knots {
            assert!(curve.contains(&k));
        }
    }
}
