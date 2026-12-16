//! Approximate a solid round balloon pen by distance to the closed centerline.
//! Evaluate coverage once per pixel, including overlaps at rectangular joins.
use tiny_skia::{Path, PathBuilder, PathSegment, PixmapMut, Point, Transform};

use crate::VectorColor;

type Edge = (Point, Point, Point, f32);

fn flatten(path: &Path, offset: Point) -> Vec<Edge> {
    let mut edges = Vec::new();
    let mut start = Point::default();
    let mut from = start;
    for segment in path.segments() {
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
            PathSegment::CubicTo(_, _, p) => (
                p,
                ((p.x - from.x).hypot(p.y - from.y) / 5.0)
                    .ceil()
                    .clamp(6.0, 128.0) as usize,
            ),
        };
        let mut a = from + offset;
        for i in 1..=steps {
            let t = i as f32 / steps as f32;
            let lerp =
                |a: Point, b: Point| Point::from_xy(a.x + (b.x - a.x) * t, a.y + (b.y - a.y) * t);
            let b = match segment {
                PathSegment::QuadTo(c, _) => lerp(lerp(from, c), lerp(c, end)),
                PathSegment::CubicTo(c, d, _) => {
                    let middle = lerp(c, d);
                    lerp(lerp(lerp(from, c), middle), lerp(middle, lerp(d, end)))
                }
                _ => end,
            } + offset;
            let v = b - a;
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
        let (a, m, b) = (flank[0], flank[1], flank[2]);
        let tangent = b - a;
        let t = Point::from_xy(tangent.x / 6., tangent.y / 6.);
        for (start, c, d, end) in [(a, a, m - t, m), (m, m + t, b, b)] {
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
    pub dynamics: Option<SizeCurve>,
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

fn inside(edges: &[Edge], p: Point) -> bool {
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
        for (index, contour) in self.0.iter().enumerate() {
            let others = self
                .0
                .iter()
                .enumerate()
                .filter(|(i, other)| {
                    index != *i && contour.bounds.intersect(&other.bounds).is_some()
                })
                .map(|(_, c)| c.edges.as_slice())
                .collect::<Vec<_>>();
            paint_contour(pixmap, contour, &others);
        }
        self.0.clear();
    }
}

// A segment can enter and leave another balloon several times. Split at
// every crossing, then test the winding at each interval's midpoint.
fn exposed(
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

#[derive(Clone, Copy)]
pub(super) struct SizeCurve {
    floor: f32,
    strength: f32,
    gamma: f32,
}

impl SizeCurve {
    pub fn read(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != 32
            || bytes[..4] != 241u32.to_be_bytes()
            // Both records use the same velocity parameters. The extra
            // flag on mode 6 does not suppress the speed response.
            || !matches!(u32::from_be_bytes(bytes[16..20].try_into().ok()?),2|6)
        {
            return None;
        }
        let param = |i: usize| f32::from_be_bytes(bytes[i..i + 4].try_into().unwrap());
        let (floor, strength, gamma) = (param(20), param(24), param(28));
        ((0.0..=1.).contains(&floor)
            && (0.0..=1.).contains(&strength)
            && (0.1..=10.).contains(&gamma))
        .then_some(Self {
            floor,
            strength,
            gamma,
        })
    }
    fn diameter_factor(self, speed: f32) -> f32 {
        self.floor + (1. - self.floor) * self.strength * (1. - speed).powf(self.gamma)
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
            let speed = f32::from_be_bytes(record[44..48].try_into().unwrap());
            if (0.0..=1.).contains(&speed) {
                k.1 *= 2. * curve.diameter_factor(speed);
            }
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
            let velocity = |record: &[u8]| f32::from_be_bytes(record[44..48].try_into().unwrap());
            let mut records = tail
                .raw_points()
                .chunks_exact(tail.layout().point_size() as usize);
            let speed = velocity(records.next()?);
            if !(0.0..=1.).contains(&speed) || !records.all(|p| velocity(p) == speed) {
                return None;
            }
            r * pen.dynamics?.diameter_factor(speed)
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
    let stretch = if pen.flat { 2. } else { 1. };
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
    let winding = edges.first().map_or(1., |&(origin, _, _, _)| {
        edges
            .iter()
            .map(|&(a, b, _, _)| cross(a - origin, b - origin))
            .sum::<f32>()
            .signum()
    });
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
            for &(index, start, end) in &visible {
                let (a, b, v, length2) = edges[index];
                if py < a.y.min(b.y) - reach || py > a.y.max(b.y) + reach {
                    continue;
                }
                let lo = x.max((a.x.min(b.x) - reach).floor() as usize);
                let hi = (x + limit).min((a.x.max(b.x) + reach).ceil() as usize);
                for col in lo..hi {
                    let dx = col as f32 + 0.5 - a.x;
                    let dy = (py - a.y) * stretch;
                    let vy = v.y * stretch;
                    let norm = if pen.flat {
                        v.x * v.x + vy * vy
                    } else {
                        length2
                    };
                    let t = ((dx * v.x + dy * vy) / norm).clamp(start, end);
                    let u = dx - t * v.x;
                    let w = dy - t * vy;
                    let mut squared = u * u + w * w;
                    if !profile.is_empty() {
                        let [r0, r1] = profile[index];
                        let r = r0 + t * (r1 - r0);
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
                if d > reach * reach {
                    continue;
                }

                let mut ink = coverage(aa, radius, d.sqrt());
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
        data[16..20].copy_from_slice(&4u32.to_be_bytes());
        assert!(SizeCurve::read(&data).is_none());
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
