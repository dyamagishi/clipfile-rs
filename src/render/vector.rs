use tiny_skia::{
    FillRule, LineCap, LineJoin, Paint, Path, PathBuilder, PixmapMut, Point, Stroke, Transform,
};

use crate::{
    VectorColor, VectorCurveKind, VectorData, VectorPoint, VectorPosition, VectorStroke,
    VectorStrokeKind,
};

// Keep the coordinates and stroke extent comfortably within signed pixel arithmetic.
const MAX_PATH_COORDINATE: f32 = (i32::MAX / 4) as f32;

#[derive(Default)]
pub(super) struct VectorRenderStats {
    pub(super) drawn: usize,
    pub(super) skipped: usize,
}

// The tail reuses the preceding balloon's pen and fill. A straight tail
// joins its outline, while a thought tail has independent four-knot loops.
pub(super) fn is_tail(stroke: VectorStroke<'_>) -> bool {
    let Some(style) = stroke.style() else {
        return false;
    };
    style.brush_id() == 0
        && style.brush_radius() == Some(0.0)
        && matches!(
            (
                stroke.flags().map(|f| f.raw()),
                stroke.point_count(),
                style.frame_paint_flags()
            ),
            (Some(0x1118), 3, Some(0x111))
                | (Some(0x1188), 4 | 5, Some(0x111))
                | (Some(0x188), 4, Some(0x11 | 0x13))
        )
}

// A curved tail may store a shoulder on only one side of the tip.
// In that case its single interior corner disambiguates the two layouts.
fn tail_tip(tail: VectorStroke<'_>) -> Option<usize> {
    match tail.point_count() {
        3 => Some(1),
        4 => match (
            tail.point(1)?.flags()?.is_corner(),
            tail.point(2)?.flags()?.is_corner(),
        ) {
            (true, false) => Some(1),
            (false, true) => Some(2),
            _ => None,
        },
        5 => Some(2),
        _ => None,
    }
}

pub(super) fn draw_vector(
    pixmap: &mut PixmapMut<'_>,
    vector: &VectorData,
    transform: Transform,
    taper: Option<f32>,
    mut brush_aa: impl FnMut(u32, u32) -> crate::Result<Option<super::balloon::Pen>>,
) -> crate::Result<VectorRenderStats> {
    let mut stats = VectorRenderStats::default();
    if !transform.is_valid() {
        stats.skipped = vector.stroke_count();
        return Ok(stats);
    }
    let mut union = super::balloon::Interiors::default();
    let mut strokes = vector.strokes().peekable();
    while let Some(stroke) = strokes.next() {
        if taper.is_some() {
            union.flush(pixmap);
        }
        if let Some(ratio) = taper
            && draw_tapered_ray(pixmap, stroke, transform, ratio).is_some()
        {
            stats.drawn += 1;
            continue;
        }
        let aa = match stroke.style() {
            Some(style)
                if style.kind() == VectorStrokeKind::Frame
                    && stroke.is_closed()
                    && style.frame_fill_color().is_some() =>
            {
                brush_aa(style.brush_id(), style.fill_style_id().unwrap_or_default())?
            }
            _ => None,
        };
        let tail = if aa.is_some()
            && stroke.point_count() <= 32
            && strokes
                .peek()
                .is_some_and(|s| is_tail(*s) && s.flags().is_some_and(|f| f.raw() != 0x188))
        {
            strokes.next()
        } else {
            None
        };
        if draw_stroke(
            pixmap,
            stroke,
            transform,
            aa,
            tail,
            stroke.style(),
            &mut union,
        )
        .is_some()
        {
            stats.drawn += 1 + usize::from(tail.is_some());
            if aa.is_some() && tail.is_none() {
                while let Some(dot) =
                    strokes.next_if(|s| is_tail(*s) && s.flags().is_some_and(|f| f.raw() == 0x188))
                {
                    if draw_stroke(pixmap, dot, transform, aa, None, stroke.style(), &mut union)
                        .is_some()
                    {
                        stats.drawn += 1;
                    } else {
                        stats.skipped += 1;
                    }
                }
            }
        } else {
            stats.skipped += 1;
        }
    }
    union.flush(pixmap);
    Ok(stats)
}

// Generated focus lines carry the taper in StreamLine rather than in
// individual width factors. Only collapse collinear, constant-width runs.
fn draw_tapered_ray(
    pixmap: &mut PixmapMut<'_>,
    stroke: VectorStroke<'_>,
    transform: Transform,
    ratio: f32,
) -> Option<()> {
    let style = stroke.style()?;
    if style.kind() != VectorStrokeKind::Normal
        || stroke.curve_kind()? != VectorCurveKind::Straight
        || stroke.is_closed()
    {
        return None;
    }
    let mut points = stroke.points();
    let a = raster_point(points.next()?.position()?)?;
    let b = raster_point(points.next_back()?.position()?)?;
    let v = b - a;
    let length = v.x.hypot(v.y);
    let radius = style.brush_radius()? as f32;
    if length < 1. || !(0.0..=64.).contains(&radius) || !(0. < ratio && ratio <= 1.) {
        return None;
    }
    let normal = Point::from_xy(-v.y / length, v.x / length);
    for point in stroke.points() {
        let f = point.factors()?;
        let p = raster_point(point.position()?)? - a;
        if f.width_factor() != 1.
            || f.opacity_factor() != 1.
            || (p.x * normal.x + p.y * normal.y).abs() > 0.01
        {
            return None;
        }
    }
    let mut path = PathBuilder::new();
    path.move_to(a.x + normal.x * radius, a.y + normal.y * radius);
    let mut side = |sign: f32, i: i32| {
        let u = i as f32 / 24.;
        let t = 1. - ratio * (1. - u);
        // Approximate the observed eased falloff from full width to zero.
        let r = sign * radius * (1. - u * u * (2. - u));
        path.line_to(a.x + t * v.x + normal.x * r, a.y + t * v.y + normal.y * r);
    };
    for i in 0..=24 {
        side(1., i);
    }
    for i in (0..=24).rev() {
        side(-1., i);
    }
    path.line_to(a.x - normal.x * radius, a.y - normal.y * radius);
    path.line_to(a.x + normal.x * radius, a.y + normal.y * radius);
    path.close();
    let path = path.finish()?;
    checked_extent(&path, 0., transform)?;
    let mut brush = paint(style.main_color(), style.opacity());
    brush.anti_alias = false;
    pixmap.fill_path(&path, &brush, FillRule::Winding, transform, None);
    Some(())
}

fn draw_stroke(
    pixmap: &mut PixmapMut<'_>,
    stroke: VectorStroke<'_>,
    transform: Transform,
    pen: Option<super::balloon::Pen>,
    tail: Option<VectorStroke<'_>>,
    style: Option<crate::VectorStrokeStyle>,
    union: &mut super::balloon::Interiors,
) -> Option<()> {
    let aa = pen.map(|p| p.aa);
    let style = style?;
    if !matches!(
        style.kind(),
        VectorStrokeKind::Normal | VectorStrokeKind::Frame
    ) {
        return None;
    }
    let curve = stroke.curve_kind()?;
    let mut points = stroke.points();
    let first = points.next()?;
    let origin = raster_point(first.position()?)?;
    let dot = points.len() == 0;
    let mut path = PathBuilder::new();
    path.move_to(origin.x, origin.y);
    let mut width_sum = 0.0;
    let mut opacity_sum = 0.0;
    let mut factor_count = 0;
    let spline = style.kind() == VectorStrokeKind::Frame
        && stroke.is_closed()
        && curve == VectorCurveKind::Spline
        && stroke.point_count() >= 3;
    let mut previous = None;
    for point in std::iter::once(first).chain(points) {
        if !spline && let Some(source) = previous {
            append_segment(&mut path, curve, source, raster_point(point.position()?)?)?;
        }
        previous = Some(point);
        if let Some(factors) = point.factors() {
            width_sum += f64::from(factors.width_factor());
            opacity_sum += f64::from(factors.opacity_factor());
            factor_count += 1;
        }
    }
    let (width_factor, opacity_factor) = if factor_count == 0 {
        (1.0, 1.0)
    } else {
        let count = f64::from(factor_count);
        (width_sum / count, opacity_sum / count)
    };
    let nominal_width = style.brush_radius().map_or(1.0, |radius| radius * 2.0);
    let width = (nominal_width * width_factor) as f32;
    if !(0.0..=MAX_PATH_COORDINATE).contains(&width) {
        return None;
    }
    let mut outline = paint(style.main_color(), style.opacity() * opacity_factor);
    outline.anti_alias = aa != Some(0);
    if dot {
        if width == 0.0 {
            return None;
        }
        let dot = PathBuilder::from_circle(origin.x, origin.y, width / 2.0)?;
        checked_extent(&dot, 0.0, transform)?;
        union.flush(pixmap);
        pixmap.fill_path(&dot, &outline, FillRule::Winding, transform, None);
        return Some(());
    }

    let fill = if stroke.is_closed() {
        // The final record supplies the controls for the segment back to the first point.
        if matches!(curve, VectorCurveKind::Quadratic | VectorCurveKind::Cubic) {
            append_segment(&mut path, curve, previous?, origin)?;
        }
        if spline {
            closed_spline(&mut path, stroke)?;
        }
        path.close();
        style.frame_fill_color()
    } else {
        None
    };
    if fill.is_none() && width == 0.0 {
        return None;
    }
    let mut path = path.finish()?;
    let mut splice = None;
    if let Some(tail) = tail {
        let points = tail
            .points()
            .map(|p| raster_point(p.position()?))
            .collect::<Option<Vec<_>>>()?;
        let points = if tail.curve_kind() == Some(VectorCurveKind::Spline)
            && let Some(tip) = tail_tip(tail)
        {
            super::balloon::curved_tail(&points, tip)
        } else {
            points
        };
        let (contour, base) = super::balloon::with_tail(&path, points)?;
        path = contour;
        splice = Some((tail, base));
    }
    checked_extent(&path, width / 2.0, transform)?;
    let solid = pen.filter(|_| {
        (1.0..=64.0).contains(&width)
            && stroke.point_count() <= 32
            && (transform.is_identity() || transform.is_translate())
    });
    if solid.is_none() {
        union.flush(pixmap);
    }
    if let Some(color) = fill {
        let mut interior = paint(color, style.opacity());
        if aa.is_some() {
            interior.anti_alias = false;
        }
        pixmap.fill_path(&path, &interior, FillRule::Winding, transform, None);
    }
    if let Some(pen) = solid {
        let level = pen.aa;
        let mut radius = width / 2.0;
        // Pixel-centered, odd-width straight pens use an integer disk at
        // joins. Allow for the small coordinate bias in saved grid points.
        if level == 0
            && curve == VectorCurveKind::Straight
            && radius.fract() == 0.5
            && path.points().iter().all(|p| {
                [p.x, p.y]
                    .iter()
                    .all(|v| (v.fract().abs() - 0.5).abs() < 0.005)
            })
        {
            radius = radius.floor() + 0.01;
        } else if level == 0
            && curve == VectorCurveKind::Straight
            && radius.fract() == 0.0
            && path
                .points()
                .iter()
                .all(|p| [p.x, p.y].iter().all(|v| (v.round() - v).abs() < 0.005))
        {
            // The outermost quarter pixel at a round join is absent on
            // the measured even-width, grid-aligned rectangles.
            radius -= 0.25;
        }
        // A pointed cubic balloon joins the two endpoint tangents
        // at the local pen width. Ignore knots removed by a tail or
        // hidden inside an earlier balloon in the same frame group.
        let spline_tip = curve == VectorCurveKind::Spline && pen.flat;
        if (curve == VectorCurveKind::Cubic && !pen.flat || spline_tip) && style.opacity() == 1. {
            let n = stroke.point_count() as usize;
            for i in 0..n {
                let point = stroke.point(i)?;
                let p = raster_point(point.position()?)?;
                if !path.points().contains(&p)
                    || union.contains(p + Point::from_xy(transform.tx, transform.ty))
                {
                    continue;
                }
                let previous = stroke.point((i + n - 1) % n)?;
                let r = (nominal_width as f32 * 0.5 * point.factors()?.width_factor()).min(64.);
                let join = if spline_tip {
                    if !point.flags()?.is_corner() {
                        continue;
                    }
                    let a = raster_point(previous.position()?)?;
                    let b = raster_point(stroke.point((i + 1) % n)?.position()?)?;
                    spline_nib_join(a, p, b, r)
                } else {
                    let a = raster_point(previous.control_points().nth(1)?)?;
                    let b = raster_point(point.control_points().next()?)?;
                    pointed_join(a, p, b, r, false)
                };
                if let Some(join) = join {
                    checked_extent(&join, 0., transform)?;
                    pixmap.fill_path(&join, &outline, FillRule::Winding, transform, None);
                }
            }
        }
        super::balloon::outline(
            pixmap,
            &path,
            transform,
            (radius, stroke, splice),
            pen,
            (style.main_color(), style.opacity() * opacity_factor),
            union,
        );
        if let Some(tail) = tail
            && let Some(middle) = tail_tip(tail)
        {
            let tip = tail.point(middle)?;
            let p = raster_point(tip.position()?)?;
            let a = raster_point(tail.point(middle - 1)?.position()?)?;
            let b = raster_point(tail.point(middle + 1)?.position()?)?;
            let r = (nominal_width as f32 * 0.5 * tip.factors()?.width_factor()).min(64.);
            if let Some(join) = pointed_join(a, p, b, r, pen.flat) {
                checked_extent(&join, 0., transform)?;
                pixmap.fill_path(&join, &outline, FillRule::Winding, transform, None);
            }
        }
    } else if width > 0.0 {
        pixmap.stroke_path(
            &path,
            &outline,
            &Stroke {
                width,
                line_cap: LineCap::Round,
                line_join: LineJoin::Round,
                ..Stroke::default()
            },
            transform,
            None,
        );
    }
    Some(())
}

// A freehand frame can include a pointed tip in the spline itself.
// Short corrections within the nib do not establish a reliable tangent.
fn spline_nib_join(a: Point, p: Point, b: Point, r: f32) -> Option<Path> {
    let (u, v) = ((p - a).length(), (p - b).length());
    if u.min(v) < 0.25 * r || u.max(v) < r || (p - a).dot(p - b) > 0.96 * u * v {
        return None;
    }
    // The observed freehand nib spans about 80% of the nominal diameter.
    // pointed_join takes twice its horizontal radius for flat pens.
    pointed_join(a, p, b, 1.6 * r, true)
}

// A curved tail can end in a pointed join. Limit the extension at
// acute angles so nearly parallel sides cannot create an unbounded spike.
fn pointed_join(a: Point, p: Point, b: Point, r: f32, flat: bool) -> Option<Path> {
    let unit = |v: Point| {
        let d = v.x.hypot(v.y);
        (d > 0.).then(|| Point::from_xy(v.x / d, v.y / d))
    };
    let left = unit(p - a)?;
    let right = unit(p - b)?;
    let axis = unit(left + right)?;
    let sine = (left.x * axis.y - left.y * axis.x).abs();
    if !(0.001..1.).contains(&sine) || (flat && sine >= 0.5) {
        return None;
    }
    // The support of the elliptical nib in the normal direction is
    // smaller on a horizontal tail. Keep the bisector in canvas space.
    let r = if flat {
        r * 0.5 * axis.y.hypot(axis.x * 0.5)
    } else {
        r
    };
    let length = r * (1. / sine).min(if flat { 5. } else { 4. });
    let mut join = PathBuilder::new();
    if flat || sine < 0.25 {
        join.move_to(p.x - axis.y * r, p.y + axis.x * r);
        join.line_to(p.x + axis.x * length, p.y + axis.y * length);
        join.line_to(p.x + axis.y * r, p.y - axis.x * r);
    } else {
        // Include the center and both tangent contact points. A triangle
        // across the diameter would leave a rounded shoulder at a right angle.
        let normal = |v: Point| {
            let side = (v.x * axis.y - v.y * axis.x).signum();
            p + Point::from_xy(-side * v.y * r, side * v.x * r)
        };
        let (a, b) = (normal(left), normal(right));
        join.move_to(p.x, p.y);
        join.line_to(a.x, a.y);
        join.line_to(p.x + axis.x * length, p.y + axis.y * length);
        join.line_to(b.x, b.y);
    }
    join.close();
    join.finish()
}

// Approximate the smooth six-knot interpolant by two cubic spans.
// These weights estimate the position and slope at half advance from
// both sides symmetrically. Use local differences to avoid cancellation
// on translated paths. A handle here covers half a knot interval.
fn smooth_span([p, q, a, b, c, d]: [Point; 6]) -> [Point; 5] {
    let scale = |p: Point, k: f32| Point::from_xy(p.x * k, p.y * k);
    let slope = |near, far| scale(near, 0.625 / 6.) - scale(far, 0.095 / 6.);
    let m =
        a + scale(b - a, 0.5) - scale((q - a) + (c - b), 0.102) + scale((p - a) + (d - b), 0.0155);
    let h = scale(b - a, 1.67 / 6.) - scale(c - q, 0.297 / 6.) + scale(d - p, 0.036 / 6.);
    [
        a + slope(b - q, c - p),
        m - h,
        m,
        m + h,
        b - slope(c - a, d - q),
    ]
}

#[test]
fn smooth_span_preserves_symmetry_and_midpoint_tangent() {
    let mut knots = [40., 16., 4., 4., 16., 40.].map(|y| Point::from_xy(0., y));
    for (i, p) in knots.iter_mut().enumerate() {
        p.x = i as f32 * 10.;
    }
    let controls = smooth_span(knots);
    let [_, left, mid, right, _] = controls;
    assert_eq!(mid.x, 25.);
    assert!(mid.y < 4. && mid.y > 0.);
    assert_eq!(left.y, right.y);
    assert_eq!(mid - left, right - mid);
    knots.reverse();
    let mut reversed = smooth_span(knots);
    reversed.reverse();
    assert_eq!(controls, reversed);
}

// On a short bend between a corner and a much longer side, the
// long-side tangent can be nearly parallel to the chord. Shortening
// both handles equally shifts the turn away from the corner.
fn shoulder_handles(span: Point, near: Point, far: Point) -> Option<(Point, Point)> {
    let d = span.length();
    let (a, b) = (near.length(), far.length());
    if d <= 0.
        || a <= 0.
        || a > 0.5 * d
        || b <= 0.5 * d
        || span.dot(near) < 0.75 * a * d
        || span.dot(far) < 0.98 * b * d
    {
        return None;
    }
    let k = (0.8 * d / b).min(1.);
    Some((near, Point::from_xy(far.x * k, far.y * k)))
}

#[test]
fn aligned_shoulder_retains_the_longer_tangent_without_folding_back() {
    let span = Point::from_xy(0., 10.);
    let near = Point::from_xy(-2., 3.);
    let far = Point::from_xy(0., 20.);
    assert_eq!(
        shoulder_handles(span, near, far),
        Some((near, Point::from_xy(0., 8.)))
    );
    assert!(shoulder_handles(span, near, Point::from_xy(10., 10.)).is_none());
    assert!(shoulder_handles(span, near, Point::from_xy(0., -20.)).is_none());
}

// A short inflection between nearly parallel sides needs both endpoint
// directions. Clamping the longer handle alone flattens one of the bends.
// Balance them around half the chord, retaining the tangent directions.
fn inflection_handles(span: Point, a: Point, b: Point) -> Option<(Point, Point)> {
    let chord = span.length();
    let (l, r) = (a.length(), b.length());
    if chord == 0. || l.min(r) <= 0. || l.max(r) < chord || l.min(r) >= chord * 0.5 {
        return None;
    }
    let unit = |p: Point, length: f32| Point::from_xy(p.x / length, p.y / length);
    let (u, v, d) = (unit(a, l), unit(b, r), unit(span, chord));
    let dot = |p: Point, q: Point| p.x * q.x + p.y * q.y;
    let cross = |p: Point| d.x * p.y - d.y * p.x;
    if dot(u, v) < 0.98 || dot(u, d) < 0.75 || dot(v, d) < 0.75 || cross(u) * cross(v) <= 0. {
        return None;
    }
    let scale = |p: Point, length: f32| {
        let k = chord * (0.5 + (0.5 - length / chord).max(0.) * 0.25);
        Point::from_xy(p.x * k, p.y * k)
    };
    Some((scale(u, l), scale(v, r)))
}

#[test]
fn parallel_handles_preserve_an_inflection_in_both_directions() {
    let span = Point::from_xy(4., -10.);
    let a = Point::from_xy(0., -2.);
    let b = Point::from_xy(0., -14.);
    let (l, r) = inflection_handles(span, a, b).unwrap();
    assert!(l.length() > r.length() && r.length() > 5.);
    assert_eq!(l.x, 0.);
    let neg = |p: Point| Point::from_xy(-p.x, -p.y);
    assert_eq!(
        inflection_handles(neg(span), neg(b), neg(a)),
        Some((neg(r), neg(l)))
    );
    assert!(inflection_handles(span, Point::default(), b).is_none());
    assert!(inflection_handles(span, neg(a), b).is_none());
    assert!(inflection_handles(span, Point::from_xy(2., 0.), b).is_none());
}

// Interpolate stored knots, including the last-to-first segment. Use a centered
// tangent on smooth knots and keep the incident edges independent at corners.
fn closed_spline(path: &mut PathBuilder, stroke: VectorStroke<'_>) -> Option<()> {
    let n = stroke.point_count() as usize;
    // Measured four-knot thought loops have fuller corners than the
    // many-knot body but are slightly tighter than a mathematical ellipse.
    let tangent_scale = if is_tail(stroke) { 0.24 } else { 0.16 };
    let knot = |i: usize| -> Option<_> {
        let point = stroke.point(i % n)?;
        let p = raster_point(point.position()?)?;
        let tangent = if point.flags()?.is_corner() {
            Point::from_xy(0.0, 0.0)
        } else {
            let before = raster_point(stroke.point((i + n - 1) % n)?.position()?)?;
            let after = raster_point(stroke.point((i + 1) % n)?.position()?)?;
            let delta = after - before;
            // On longer smooth contours the next two neighbors also
            // contribute. Correct the centered tangent for local curvature
            // without coupling the entire loop across a sharp corner.
            if n >= 6 {
                let starts = stroke.point((i + n - 1) % n)?.flags()?.is_corner();
                let ends = stroke.point((i + 1) % n)?.flags()?.is_corner();
                // At an endpoint a distant knot has no matching point
                // across the corner. Bound its pull by the adjacent chord.
                let outer = |near: Point, far: Point, at_end: bool| {
                    let chord = near - p;
                    let delta = far - near;
                    let limit = 1.5 * chord.x.hypot(chord.y);
                    let length = delta.x.hypot(delta.y);
                    if at_end && length > limit {
                        near + Point::from_xy(delta.x * limit / length, delta.y * limit / length)
                    } else {
                        far
                    }
                };
                let prev2 = if starts {
                    before
                } else {
                    outer(
                        before,
                        raster_point(stroke.point((i + n - 2) % n)?.position()?)?,
                        ends,
                    )
                };
                let next2 = if ends {
                    after
                } else {
                    outer(
                        after,
                        raster_point(stroke.point((i + 2) % n)?.position()?)?,
                        starts,
                    )
                };
                let far = next2 - prev2;
                Point::from_xy((6. * delta.x - far.x) / 27., (6. * delta.y - far.y) / 27.)
            } else {
                Point::from_xy(delta.x * tangent_scale, delta.y * tangent_scale)
            }
        };
        Some((p, tangent))
    };
    let mut last = knot(0)?;
    for i in 1..=n {
        let next = knot(i)?;
        // A short span next to a much longer one must not fold back
        // on itself. Limit each handle relative to this span's chord.
        let span = next.0 - last.0;
        let limit = span.x.hypot(span.y) * 0.48;
        if n >= 6 {
            let mut points = [Point::default(); 6];
            let mut corners = [false; 6];
            for (j, pos) in points.iter_mut().enumerate() {
                let knot = stroke.point((i + n + j - 3) % n)?;
                corners[j] = knot.flags()?.is_corner();
                *pos = raster_point(knot.position()?)?;
            }
            // An isolated, distant outer sample can reverse the bend
            // beside a corner. Use the chord-limited tangent below then.
            let distant = |a: Point, b: Point, c: Point| (c - b).length() > 1.5 * (b - a).length();
            let asymmetric =
                (corners[2] && !corners[4] && distant(points[3], points[4], points[5]))
                    || (corners[3] && !corners[1] && distant(points[2], points[1], points[0]));
            if !(asymmetric || corners[2] && corners[3]) {
                // At a marked corner the smooth run ends. Repeat the
                // end knot for samples beyond it so the incoming and
                // outgoing curves do not pull on each other.
                for j in [1, 2] {
                    if corners[j] {
                        let endpoint = points[j];
                        points[..j].fill(endpoint);
                    }
                    if corners[5 - j] {
                        let endpoint = points[5 - j];
                        points[6 - j..].fill(endpoint);
                    }
                }
                let [a, b, m, c, d] = smooth_span(points);
                let within = |p: Point| p.x.hypot(p.y) <= limit * 0.75;
                if within(a - last.0)
                    && within(d - next.0)
                    && within(m - b)
                    && ((m - last.0) - (next.0 - m)).length() <= limit
                    && [a, b, m, c, d].into_iter().all(bounded)
                {
                    path.cubic_to(a.x, a.y, b.x, b.y, m.x, m.y);
                    path.cubic_to(c.x, c.y, d.x, d.y, next.0.x, next.0.y);
                    last = next;
                    continue;
                }
            }
        }
        // Very short spans bordering a long straight side need a
        // tighter turn than the surrounding contour.
        // A marked corner terminates the smooth contour, so a long
        // edge on its far side must not affect this span.
        let long_side = |k: usize, neighbor: usize, p: Point| -> Option<bool> {
            if stroke.point(k % n)?.flags()?.is_corner() {
                return Some(false);
            }
            let q = raster_point(stroke.point(neighbor % n)?.position()?)?;
            Some((q - p).length() > 3.5 * span.length())
        };
        let long_before = n >= 6 && long_side(i - 1, i + n - 2, last.0)?;
        let long_after = n >= 6 && long_side(i, i + 1, next.0)?;
        let shoulder = if long_after && stroke.point((i + n - 2) % n)?.flags()?.is_corner() {
            shoulder_handles(span, last.1, next.1)
        } else if long_before && stroke.point((i + 1) % n)?.flags()?.is_corner() {
            shoulder_handles(span, next.1, last.1).map(|(a, b)| (b, a))
        } else {
            None
        };
        let limit = if long_before || long_after {
            limit * (2. / 3.)
        } else {
            limit
        };
        let handle = |t: Point| {
            let length = t.length();
            if length > limit {
                Point::from_xy(t.x * limit / length, t.y * limit / length)
            } else {
                t
            }
        };
        let (outgoing, incoming) = shoulder
            .or_else(|| inflection_handles(span, last.1, next.1))
            .unwrap_or_else(|| (handle(last.1), handle(next.1)));
        let a = last.0 + outgoing;
        let b = next.0 - incoming;
        if !bounded(a) || !bounded(b) {
            return None;
        }
        path.cubic_to(a.x, a.y, b.x, b.y, next.0.x, next.0.y);
        last = next;
    }
    Some(())
}

fn append_segment(
    path: &mut PathBuilder,
    curve: VectorCurveKind,
    source: VectorPoint<'_>,
    target: Point,
) -> Option<()> {
    let mut controls = source.control_points();
    match curve {
        VectorCurveKind::Straight | VectorCurveKind::Spline => path.line_to(target.x, target.y),
        VectorCurveKind::Quadratic => {
            let control = raster_point(controls.next()?)?;
            path.quad_to(control.x, control.y, target.x, target.y);
        }
        VectorCurveKind::Cubic => {
            let first = raster_point(controls.next()?)?;
            let second = raster_point(controls.next()?)?;
            path.cubic_to(first.x, first.y, second.x, second.y, target.x, target.y);
        }
    }
    Some(())
}

fn raster_point(position: VectorPosition) -> Option<Point> {
    let point = Point::from_xy(position.x() as f32, position.y() as f32);
    bounded(point).then_some(point)
}

fn checked_extent(path: &Path, radius: f32, transform: Transform) -> Option<()> {
    let bounds = path.bounds();
    for x in [bounds.left() - radius, bounds.right() + radius] {
        for y in [bounds.top() - radius, bounds.bottom() + radius] {
            let mut point = Point::from_xy(x, y);
            if !bounded(point) {
                return None;
            }
            transform.map_point(&mut point);
            if !bounded(point) {
                return None;
            }
        }
    }
    Some(())
}

fn bounded(point: Point) -> bool {
    point.x.abs() <= MAX_PATH_COORDINATE && point.y.abs() <= MAX_PATH_COORDINATE
}

fn paint(color: VectorColor, opacity: f64) -> Paint<'static> {
    let [r, g, b] = color.rgb_8bit();
    let mut paint = Paint::default();
    paint.set_color_rgba8(r, g, b, (opacity * 255.0).round() as u8);
    paint
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use rusqlite::Connection;
    use tiny_skia::Pixmap;

    use super::*;
    use crate::{ClipFile, Database, Limits};

    fn balloon_on_white(body: &[u8], aa: u8) -> Pixmap {
        let mut canvas = Pixmap::new(64, 64).unwrap();
        canvas.data_mut().fill(255);
        let stats = draw_vector(
            &mut canvas.as_mut(),
            &vector_data(body),
            Transform::identity(),
            None,
            |_, _| {
                Ok(Some(super::super::balloon::Pen {
                    aa,
                    flat: false,
                    dynamics: None,
                }))
            },
        )
        .unwrap();
        assert_eq!((stats.drawn, stats.skipped), (1, 0));
        canvas
    }

    fn rectangle(diameter: u32) -> Vec<u8> {
        // Odd pens are centered on a pixel. Even pens straddle two pixels.
        let delta = f64::from(diameter % 2) * 0.5;
        let (lo, hi) = (16. + delta, 48. + delta);
        stroke(
            0x118,
            f64::from(diameter) / 2.,
            0,
            &[point(lo, lo), point(hi, lo), point(hi, hi), point(lo, hi)],
        )
    }

    #[test]
    fn aliased_balloon_preserves_the_pen_width_and_rounds_grid_joins() {
        for diameter in [1, 2, 3, 5, 6, 8, 9, 12, 22] {
            let canvas = balloon_on_white(&rectangle(diameter), 0);
            let start = 16 - diameter / 2;
            for i in 0..32 {
                let expected = if (start..start + diameter).contains(&i) {
                    [0, 0, 0, 255]
                } else {
                    [255; 4]
                };
                assert_eq!(rgba(&canvas, i, 32), expected, "diameter {diameter}, x {i}");
                assert_eq!(rgba(&canvas, 32, i), expected);
            }
        }
        // A 5px pen covers a radius-two lattice disk at the vertex.
        let odd = balloon_on_white(&rectangle(5), 0);
        assert_eq!(rgba(&odd, 14, 16)[0], 0);
        assert_eq!(rgba(&odd, 14, 15)[0], 255);
        // The even-width join omits the outer quarter pixel.
        let even = balloon_on_white(&rectangle(8), 0);
        assert_eq!(rgba(&even, 12, 15)[0], 0);
        assert_eq!(rgba(&even, 12, 14)[0], 255);
    }

    #[test]
    fn balloon_smoothing_keeps_the_pen_center_and_softens_both_edges() {
        for diameter in [1, 2, 3, 5, 6, 8, 9, 12, 22] {
            let body = rectangle(diameter);
            for level in 1..=3 {
                let canvas = balloon_on_white(&body, level);
                let edge: Vec<_> = (0..=16).map(|x| rgba(&canvas, x, 32)[0]).collect();
                assert_eq!(edge[0], 255);
                assert!(edge.windows(2).all(|pair| pair[0] >= pair[1]));
                assert!(edge.iter().any(|&v| (1..255).contains(&v)));
                for x in 1..=16 {
                    assert_eq!(
                        edge[x as usize],
                        rgba(&canvas, 31 + diameter % 2 - x, 32)[0]
                    );
                }
            }
        }
        let body = rectangle(12);
        let ramp = [1, 2, 3].map(|level| rgba(&balloon_on_white(&body, level), 11, 32)[0]);
        assert!(ramp[0] < ramp[1] && ramp[1] < ramp[2]);
    }

    #[test]
    fn rounded_balloon_keeps_straight_sides_and_cuts_away_the_square_corners() {
        let body = stroke(
            0x128,
            2.,
            0,
            &[
                point(28., 12.).with_controls(&[(32., 12.)]),
                point(36., 12.).with_controls(&[(52., 12.)]),
                point(52., 28.).with_controls(&[(52., 32.)]),
                point(52., 36.).with_controls(&[(52., 52.)]),
                point(36., 52.).with_controls(&[(32., 52.)]),
                point(28., 52.).with_controls(&[(12., 52.)]),
                point(12., 36.).with_controls(&[(12., 32.)]),
                point(12., 28.).with_controls(&[(12., 12.)]),
            ],
        );
        for aa in 0..=3 {
            let canvas = balloon_on_white(&body, aa);
            // A quadratic corner passes through (16,16) at half advance.
            for x in [16, 47] {
                for y in [16, 47] {
                    assert!(rgba(&canvas, x, y)[0] < 128);
                }
            }
            assert_eq!(rgba(&canvas, 12, 12), [255; 4]);
            assert!(rgba(&canvas, 32, 12)[0] < 32);
            assert!(rgba(&canvas, 12, 32)[0] < 32);
        }
    }

    #[test]
    fn distant_edge_across_a_corner_cannot_shorten_the_next_handle() {
        let first_span = |height| {
            let mut bytes = stroke(
                0x188,
                2.,
                0,
                &[
                    point(0., 0.),
                    point(10., 0.),
                    point(20., 25.),
                    point(20., 50.),
                    point(-10., 50.),
                    point(0., height),
                ],
            );
            bytes[132..136].copy_from_slice(&1_u32.to_be_bytes());
            let vector = vector_data(&bytes);
            let mut path = PathBuilder::new();
            path.move_to(0., 0.);
            closed_spline(&mut path, vector.strokes().next().unwrap()).unwrap();
            let path = path.finish().unwrap();
            let end = path
                .points()
                .iter()
                .position(|&p| p == Point::from_xy(10., 0.))
                .unwrap();
            path.points()[..=end].to_vec()
        };
        let short = first_span(15.);
        assert_eq!(short, first_span(100.));
        assert!(short.iter().any(|p| p.y < 0.));
        assert!(short.iter().all(|p| p.x >= 0. && p.x <= 10.));
    }

    #[test]
    fn closed_balloon_spline_has_no_special_first_knot() {
        for (rx, ry) in [(20., 20.), (24., 10.), (10., 24.)] {
            let mut knots = [
                point(32. - rx, 32.),
                point(32., 32. - ry),
                point(32. + rx, 32.),
                point(32., 32. + ry),
            ];
            for aa in 0..=3 {
                let draw =
                    |points: &[TestPoint]| balloon_on_white(&stroke(0x188, 2.5, 0, points), aa);
                let original = draw(&knots);
                assert_eq!(rgba(&original, 32, 32), [255; 4]);
                // The smooth arc bows outward from the chord between knots.
                if rx == ry {
                    assert!(rgba(&original, 44, 44)[0] < 64);
                    assert_eq!(rgba(&original, 42, 42), [255; 4]);
                }
                for (x, y) in [
                    (32. - rx, 32.),
                    (32., 32. - ry),
                    (32. + rx, 32.),
                    (32., 32. + ry),
                ] {
                    assert!(rgba(&original, x as u32, y as u32)[0] < 64);
                }
                for _ in 0..3 {
                    knots.rotate_left(1);
                    assert_eq!(
                        draw(&knots)
                            .data()
                            .iter()
                            .zip(original.data())
                            .filter(|(a, b)| a != b)
                            .count(),
                        0
                    );
                }
            }
        }
    }

    #[test]
    fn focus_line_out_ratio_preserves_start_and_tapers_only_the_end() {
        let body = stroke(
            0x11,
            4.,
            0,
            &[point(4., 16.), point(32., 16.), point(60., 16.)],
        );
        let vector = vector_data(&body);
        let mut pixmap = Pixmap::new(64, 32).unwrap();
        draw_tapered_ray(
            &mut pixmap.as_mut(),
            vector.strokes().next().unwrap(),
            Transform::identity(),
            0.5,
        )
        .unwrap();
        let width = |x| (0..32).filter(|&y| rgba(&pixmap, x, y)[3] != 0).count();
        assert_eq!(width(6), 8);
        assert_eq!(width(30), 8);
        assert!(width(32) > width(48) && width(48) > width(56));
    }

    #[test]
    fn balloon_width_interpolates_between_stored_pen_factors() {
        let mut corners = [
            point(12., 12.),
            point(52., 12.),
            point(52., 52.),
            point(12., 52.),
        ];
        corners[1].width = 3.;
        corners[2].width = 3.;
        let canvas = balloon_on_white(&stroke(0x118, 2., 0, &corners), 0);
        let width = |x| {
            (1..24)
                .filter(|&y| rgba(&canvas, x, y) == [0, 0, 0, 255])
                .count()
        };
        assert!(width(16) < width(32) && width(32) < width(48));
    }

    #[test]
    fn flat_balloon_pen_preserves_outer_width_and_hides_both_inner_seams() {
        let mut body = rectangle(8);
        body.extend(stroke(
            0x118,
            4.,
            0,
            &[
                point(32., 24.),
                point(60., 24.),
                point(60., 40.),
                point(32., 40.),
            ],
        ));
        let mut canvas = Pixmap::new(64, 64).unwrap();
        let stats = draw_vector(
            &mut canvas.as_mut(),
            &vector_data(&body),
            Transform::identity(),
            None,
            |_, _| {
                Ok(Some(super::super::balloon::Pen {
                    aa: 0,
                    flat: true,
                    dynamics: None,
                }))
            },
        )
        .unwrap();
        assert_eq!((stats.drawn, stats.skipped), (2, 0));
        let black = [0, 0, 0, 255];
        assert_eq!(
            (10..22).filter(|&x| rgba(&canvas, x, 32) == black).count(),
            4
        );
        assert_eq!(
            (10..22).filter(|&y| rgba(&canvas, 24, y) == black).count(),
            2
        );
        for x in 28..54 {
            assert_eq!(rgba(&canvas, x, 32), [255; 4]);
        }
        assert_eq!(rgba(&canvas, 60, 32), black);
    }

    #[test]
    fn acute_cubic_join_meets_the_endpoint_tangents() {
        let shape = stroke(
            0x148,
            2.,
            0,
            &[
                point(32., 16.).with_controls(&[(36., 32.), (38., 40.)]),
                point(40., 48.).with_controls(&[(36., 48.), (28., 48.)]),
                point(24., 48.).with_controls(&[(26., 40.), (28., 32.)]),
            ],
        );
        let canvas = balloon_on_white(&shape, 0);
        assert_eq!(rgba(&canvas, 32, 12), [0, 0, 0, 255]);
        assert_eq!(rgba(&canvas, 32, 6), [255; 4]);
        assert_eq!(rgba(&canvas, 27, 12), [255; 4]);
    }

    #[test]
    fn spline_nib_distinguishes_an_exposed_tip_from_a_short_correction() {
        let a = Point::from_xy(-8., -30.);
        let p = Point::from_xy(0., 0.);
        let b = Point::from_xy(2., -6.);
        let tip = spline_nib_join(a, p, b, 8.).unwrap();
        assert!(tip.bounds().bottom() > 16.);
        assert!(spline_nib_join(a, p, Point::from_xy(0.5, -1.5), 8.).is_none());
        assert!(spline_nib_join(a, p, Point::from_xy(-4., -15.), 8.).is_none());
    }

    #[test]
    fn right_angle_join_reaches_both_offset_edges() {
        let corner = Point::from_xy(10., 10.);
        let a = Point::from_xy(10., 20.);
        let b = Point::from_xy(20., 10.);
        for (left, right) in [(a, b), (b, a)] {
            let path = pointed_join(left, corner, right, 3., false).unwrap();
            for (x, y) in [(7., 10.), (7., 7.), (10., 7.)] {
                assert!(
                    path.points()
                        .iter()
                        .any(|p| (*p - Point::from_xy(x, y)).length() < 0.001)
                );
            }
        }
        assert!(pointed_join(a, corner, Point::from_xy(10., 0.), 3., false).is_none());
    }

    #[test]
    fn flat_tail_extends_along_the_bisector_without_an_unbounded_miter() {
        let a = Point::from_xy(8., 0.);
        let b = Point::from_xy(12., 0.);
        let tip = Point::from_xy(10., 100.);
        for (left, right) in [(a, b), (b, a)] {
            let join = pointed_join(left, tip, right, 4., true).unwrap();
            assert_eq!(join.bounds().bottom(), 110.);
            assert_eq!(join.bounds().left(), 8.);
            assert_eq!(join.bounds().right(), 12.);
        }
        assert!(pointed_join(a, tip, a, 4., true).is_none());
    }

    #[test]
    fn tail_join_preserves_pressure_from_a_hidden_knot() {
        let mut mid = point(32., 28.);
        mid.width = 4.;
        let mut body = stroke(
            0x118,
            1.5,
            0,
            &[
                point(4., 4.),
                point(60., 4.),
                point(60., 28.),
                mid,
                point(4., 28.),
            ],
        );
        let mut tail = stroke(
            0x1118,
            0.,
            0,
            &[point(24., 18.), point(32., 54.), point(40., 18.)],
        );
        tail[76..80].copy_from_slice(&0x111_u32.to_be_bytes());
        tail[84..88].fill(0);
        body.extend(tail);
        let mut canvas = Pixmap::new(64, 64).unwrap();
        let stats = draw_vector(
            &mut canvas.as_mut(),
            &vector_data(&body),
            Transform::identity(),
            None,
            |_, _| {
                Ok(Some(super::super::balloon::Pen {
                    aa: 0,
                    flat: false,
                    dynamics: None,
                }))
            },
        )
        .unwrap();
        assert_eq!(stats.drawn, 2);
        // The splice removes the wide middle knot from the path. Both
        // sides of the remaining horizontal edge still grow towards it.
        assert_eq!(rgba(&canvas, 20, 25), [0, 0, 0, 255]);
        assert_eq!(rgba(&canvas, 44, 25), [0, 0, 0, 255]);
        assert_eq!(rgba(&canvas, 9, 25), [255; 4]);
        // At y=39 the left flank is at x=28.8. Its radius remains 1.5.
        assert_eq!(rgba(&canvas, 28, 39), [0, 0, 0, 255]);
        assert_eq!(rgba(&canvas, 26, 39), [0; 4]);
    }

    #[test]
    fn straight_tail_inherits_frame_and_removes_base_seam() {
        let mut body = stroke(
            0x118,
            1.5,
            0,
            &[
                point(3., 3.),
                point(29., 3.),
                point(29., 18.),
                point(3., 18.),
            ],
        );
        let mut tail = stroke(
            0x1118,
            0.,
            0,
            &[point(8., 10.), point(16., 30.), point(24., 10.)],
        );
        tail[76..80].copy_from_slice(&0x111_u32.to_be_bytes());
        tail[84..88].fill(0);
        body.extend(tail);
        let data = vector_data(&body);
        let mut pixmap = Pixmap::new(32, 32).unwrap();
        let stats = draw_vector(
            &mut pixmap.as_mut(),
            &data,
            Transform::identity(),
            None,
            |_, _| {
                Ok(Some(super::super::balloon::Pen {
                    aa: 0,
                    flat: false,
                    dynamics: None,
                }))
            },
        )
        .unwrap();
        assert_eq!((stats.drawn, stats.skipped), (2, 0));
        assert_eq!(rgba(&pixmap, 16, 18), [255; 4]);
        assert_eq!(rgba(&pixmap, 16, 22), [255; 4]);
        assert_eq!(rgba(&pixmap, 16, 29), [0, 0, 0, 255]);
        assert_eq!(rgba(&pixmap, 5, 23), [0; 4]);
    }

    #[test]
    fn thought_tail_draws_all_loops_using_the_parent_pen() {
        let mut body = stroke(
            0x118,
            1.,
            0,
            &[
                point(3., 3.),
                point(29., 3.),
                point(29., 12.),
                point(3., 12.),
            ],
        );
        for (y, paint) in [(26., 0x11u32), (18., 0x13u32)] {
            let mut dot = stroke(
                0x188,
                0.,
                0,
                &[
                    point(11., y),
                    point(16., y + 3.),
                    point(21., y),
                    point(16., y - 3.),
                ],
            );
            dot[76..80].copy_from_slice(&paint.to_be_bytes());
            dot[84..88].fill(0);
            body.extend(dot);
        }
        let mut pixmap = Pixmap::new(32, 32).unwrap();
        let stats = draw_vector(
            &mut pixmap.as_mut(),
            &vector_data(&body),
            Transform::identity(),
            None,
            |_, _| {
                Ok(Some(super::super::balloon::Pen {
                    aa: 0,
                    flat: false,
                    dynamics: None,
                }))
            },
        )
        .unwrap();
        assert_eq!((stats.drawn, stats.skipped), (3, 0));
        for y in [18, 26] {
            assert_eq!(rgba(&pixmap, 16, y), [255; 4]);
            assert_eq!(rgba(&pixmap, 11, y), [0, 0, 0, 255]);
        }
    }

    #[test]
    fn draws_quadratic_frame_with_a_curved_closing_segment() {
        let body = stroke(
            0x3128,
            2.0,
            0,
            &[
                point(8.0, 8.0).with_controls(&[(16.0, 8.0)]),
                point(24.0, 8.0).with_controls(&[(24.0, 16.0)]),
                point(24.0, 24.0).with_controls(&[(2.0, 28.0)]),
            ],
        );
        let (pixmap, stats) = render(body, Transform::identity());
        assert_eq!((stats.drawn, stats.skipped), (1, 0));
        assert_eq!(rgba(&pixmap, 13, 18), [255, 255, 255, 255]);
        assert_eq!(rgba(&pixmap, 7, 16), [0, 0, 0, 255]);
        assert!((1..255).contains(&rgba(&pixmap, 4, 16)[3]));
        assert_eq!(rgba(&pixmap, 2, 16), [0, 0, 0, 0]);
    }

    #[cfg(feature = "image")]
    #[test]
    fn exports_uncached_balloon_with_layer_border_through_the_canvas_compositor() {
        let body = stroke(
            0x3118,
            2.0,
            0,
            &[
                point(8.0, 8.0),
                point(24.0, 8.0),
                point(24.0, 24.0),
                point(8.0, 24.0),
            ],
        );
        let (mut clip, database) = clip_fixture(&body);
        let page = clip
            .render_canvas_from_database(&database, 2, crate::RenderOptions::default())
            .unwrap();
        assert_eq!(page.report.rendered_layers, 1);
        let pixel = |x: usize, y: usize| (y * 32 + x) * 4;
        let mut png = Cursor::new(Vec::new());
        page.image
            .into_dynamic_image()
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let exported = image::load_from_memory(png.get_ref()).unwrap().into_rgba8();
        let pixels = exported.as_raw();
        assert_eq!(pixels[3], 0);
        assert_eq!(&pixels[pixel(18, 16)..][..4], &[255, 255, 255, 255]);
        assert_eq!(&pixels[pixel(10, 16)..][..4], &[0, 0, 0, 255]);
        assert_eq!(&pixels[pixel(7, 16)..][..4], &[0, 0, 255, 255]);
    }

    #[test]
    fn later_fill_only_frame_covers_previous_stroke_without_an_outline() {
        let mut body = stroke(
            0x11,
            2.0,
            0xff00_0000,
            &[point(3.0, 14.0), point(29.0, 14.0)],
        );
        body.extend(stroke(
            0x2118,
            0.0,
            0,
            &[
                point(8.0, 8.0),
                point(24.0, 8.0),
                point(24.0, 24.0),
                point(8.0, 24.0),
            ],
        ));
        let (pixmap, stats) = render(body, Transform::from_translate(2.0, 3.0));
        assert_eq!((stats.drawn, stats.skipped), (2, 0));
        assert_eq!(rgba(&pixmap, 7, 17), [255, 0, 0, 255]);
        assert_eq!(rgba(&pixmap, 10, 17), [255, 255, 255, 255]);
        assert_eq!(rgba(&pixmap, 10, 10), [0, 0, 0, 0]);
    }

    #[test]
    fn uses_cubic_source_controls_and_averages_point_factors() {
        let body = stroke(
            0x41,
            3.0,
            0xff00_0000,
            &[
                TestPoint {
                    width: 0.0,
                    opacity: 0.0,
                    ..point(6.0, 20.0).with_controls(&[(6.0, 4.0), (26.0, 4.0)])
                },
                point(26.0, 20.0),
            ],
        );
        let (pixmap, stats) = render(body, Transform::identity());
        assert_eq!((stats.drawn, stats.skipped), (1, 0));
        assert_eq!(rgba(&pixmap, 15, 8), [128, 0, 0, 128]);
        assert_eq!(rgba(&pixmap, 15, 11), [0, 0, 0, 0]);
        assert_eq!(rgba(&pixmap, 15, 20), [0, 0, 0, 0]);
    }

    #[test]
    fn draws_a_single_point_as_a_dot_and_skips_geometry_outside_numeric_range() {
        let mut body = stroke(0x11, 2.0, 0xff00_0000, &[point(16.0, 16.0)]);
        body.extend(stroke(
            0x11,
            2.0,
            0,
            &[point(1e100, 16.0), point(8.0, 16.0)],
        ));
        let (pixmap, stats) = render(body, Transform::identity());
        assert_eq!((stats.drawn, stats.skipped), (1, 1));
        assert_eq!(rgba(&pixmap, 16, 16), [255, 0, 0, 255]);
        assert_eq!(rgba(&pixmap, 9, 16), [0, 0, 0, 0]);
    }

    #[derive(Clone, Copy)]
    struct TestPoint {
        position: (f64, f64),
        controls: [(f64, f64); 2],
        width: f32,
        opacity: f32,
    }

    impl TestPoint {
        fn with_controls(mut self, controls: &[(f64, f64)]) -> Self {
            self.controls[..controls.len()].copy_from_slice(controls);
            self
        }
    }

    fn point(x: f64, y: f64) -> TestPoint {
        TestPoint {
            position: (x, y),
            controls: [(0.0, 0.0); 2],
            width: 1.0,
            opacity: 1.0,
        }
    }

    fn stroke(flags: u32, radius: f64, red: u32, points: &[TestPoint]) -> Vec<u8> {
        let frame = flags & 0x08 != 0;
        let header = if frame { 100 } else { 88 };
        let point_size = match flags & 0x00f0 {
            0x20 => 104,
            0x40 => 120,
            _ => 88,
        };
        let mut bytes = vec![0; header + points.len() * point_size];
        for (offset, value) in [
            (0, header as u32),
            (4, if frame { 76 } else { 72 }),
            (8, point_size as u32),
            (12, 88),
            (16, points.len() as u32),
            (20, flags),
            (40, red),
            (52, u32::MAX),
            (56, u32::MAX),
            (60, u32::MAX),
        ] {
            bytes[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
        }
        bytes[64..72].copy_from_slice(&1.0_f64.to_be_bytes());
        if frame {
            let paint: u32 = if radius == 0.0 { 0x120 } else { 0x130 };
            bytes[76..80].copy_from_slice(&paint.to_be_bytes());
            bytes[84..88].copy_from_slice(&1_u32.to_be_bytes());
            bytes[88..96].copy_from_slice(&radius.to_be_bytes());
        } else {
            bytes[76..84].copy_from_slice(&radius.to_be_bytes());
        }
        for (record, point) in bytes[header..].chunks_exact_mut(point_size).zip(points) {
            record[..8].copy_from_slice(&point.position.0.to_be_bytes());
            record[8..16].copy_from_slice(&point.position.1.to_be_bytes());
            record[56..60].copy_from_slice(&point.width.to_be_bytes());
            record[60..64].copy_from_slice(&point.opacity.to_be_bytes());
            for (control, (x, y)) in record[88..]
                .as_chunks_mut::<16>()
                .0
                .iter_mut()
                .zip(point.controls)
            {
                control[..8].copy_from_slice(&x.to_be_bytes());
                control[8..].copy_from_slice(&y.to_be_bytes());
            }
        }
        bytes
    }

    fn render(body: Vec<u8>, transform: Transform) -> (Pixmap, VectorRenderStats) {
        let vector = vector_data(&body);
        let mut pixmap = Pixmap::new(32, 32).unwrap();
        let stats = draw_vector(&mut pixmap.as_mut(), &vector, transform, None, |_, _| {
            Ok(None)
        })
        .unwrap();
        (pixmap, stats)
    }

    fn rgba(pixmap: &Pixmap, x: u32, y: u32) -> [u8; 4] {
        let pixel = pixmap.pixel(x, y).unwrap();
        [pixel.red(), pixel.green(), pixel.blue(), pixel.alpha()]
    }

    fn vector_data(body: &[u8]) -> VectorData {
        let (mut clip, database) = clip_fixture(body);
        let limits = Limits::default();
        let sources = database.vector_data_sources(3, limits).unwrap();
        clip.read_vector(&database, &sources[0], limits).unwrap()
    }

    fn layer_border() -> Vec<u8> {
        let mut bytes = vec![0; 4];
        bytes.extend(2_u32.to_be_bytes());
        let mut edge = 1_u32.to_be_bytes().to_vec();
        edge.extend(2.0_f64.to_be_bytes());
        edge.extend([0_u32, 0, u32::MAX].map(u32::to_be_bytes).concat());
        for (name, parameters, sized) in [
            ("EffectEdge", edge.as_slice(), false),
            ("EffectTone", &[0; 76], false),
            ("EffectTextureMap", &[0; 4], true),
            ("EffectApplyOpacity", &1_u32.to_be_bytes(), true),
            ("EffectToneAreaColor", &[0; 4], true),
            ("EffectTonePosterize", &[0; 4], true),
            ("EffectWaterEdge", &[0; 4], true),
            ("EffectLine", &[0; 4], true),
        ] {
            bytes.extend((name.len() as u32).to_be_bytes());
            for unit in name.encode_utf16() {
                bytes.extend(unit.to_be_bytes());
            }
            if sized {
                bytes.extend((4 + parameters.len() as u32).to_be_bytes());
            }
            bytes.extend(parameters);
        }
        bytes.extend([1_u32, 1, 200].map(u32::to_be_bytes).concat());
        let length = bytes.len() as u32;
        bytes[..4].copy_from_slice(&length.to_be_bytes());
        bytes
    }

    fn clip_fixture(body: &[u8]) -> (ClipFile<Cursor<Vec<u8>>>, Database) {
        const ID: &[u8] = b"extrnlid0123456789ABCDEF0123456789ABCDEF";
        fn chunk(file: &mut Vec<u8>, tag: &[u8; 8], payload: &[u8]) {
            file.extend_from_slice(tag);
            file.extend_from_slice(&(payload.len() as u64).to_be_bytes());
            file.extend_from_slice(payload);
        }

        let mut external = Vec::new();
        external.extend_from_slice(&(ID.len() as u64).to_be_bytes());
        external.extend_from_slice(ID);
        external.extend_from_slice(&(body.len() as u64).to_be_bytes());
        external.extend_from_slice(body);
        let external_offset = 80_u64;
        let database_offset = external_offset + 16 + external.len() as u64;
        let mut header = Vec::new();
        header.extend_from_slice(&256_u64.to_be_bytes());
        header.extend_from_slice(&database_offset.to_be_bytes());
        header.extend_from_slice(&16_u64.to_be_bytes());
        header.extend_from_slice(&[0; 16]);

        let mut file = b"CSFCHUNK".to_vec();
        file.extend_from_slice(&0_u64.to_be_bytes());
        file.extend_from_slice(&24_u64.to_be_bytes());
        chunk(&mut file, b"CHNKHead", &header);
        assert_eq!(file.len() as u64, external_offset);
        chunk(&mut file, b"CHNKExta", &external);
        chunk(&mut file, b"CHNKSQLi", b"db!");
        chunk(&mut file, b"CHNKFoot", b"");
        let file_size = file.len() as u64;
        file[8..16].copy_from_slice(&file_size.to_be_bytes());

        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE VectorObjectList (MainId INTEGER, CanvasId INTEGER, LayerId INTEGER, VectorData BLOB);
                 CREATE TABLE ExternalChunk (ExternalID BLOB, Offset INTEGER);
                 CREATE TABLE Project (ProjectInternalVersion TEXT, ProjectCanvas INTEGER);
                 INSERT INTO Project VALUES ('test', 2);
                 CREATE TABLE Canvas (MainId INTEGER, CanvasUnit INTEGER, CanvasWidth REAL, CanvasHeight REAL,
                    CanvasResolution REAL, CanvasRootFolder INTEGER, CanvasCurrentLayer INTEGER,
                    CanvasChannelBytes INTEGER, CanvasDefaultChannelOrder INTEGER,
                    CanvasDoSimulateColor INTEGER, CanvasUseColorAdjustment INTEGER,
                    CanvasDefaultColorTypeIndex INTEGER);
                 INSERT INTO Canvas VALUES (2, 0, 32, 32, 72, 1, 3, 1, 33, 0, 0, 0);
                 CREATE TABLE Layer (MainId INTEGER, CanvasId INTEGER, LayerName TEXT, LayerType INTEGER,
                    LayerOpacity INTEGER, LayerComposite INTEGER, LayerLock INTEGER, LayerClip INTEGER,
                    LayerMasking INTEGER, LayerFolder INTEGER, LayerVisibility INTEGER, LayerNextIndex INTEGER,
                    LayerFirstChildIndex INTEGER, LayerRenderMipmap INTEGER, LayerLayerMaskMipmap INTEGER,
                    LayerOffsetX INTEGER, LayerOffsetY INTEGER);
                 INSERT INTO Layer VALUES (1, 2, 'root', 256, 256, 0, 0, 0, 0, 1, 1, 0, 3, 0, 0, 0, 0);
                 INSERT INTO Layer VALUES (3, 2, 'balloon', 0, 256, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 2, 0);
                 ALTER TABLE Layer ADD COLUMN FilterLayerV132 INTEGER;
                 ALTER TABLE Layer ADD COLUMN FilterLayerColorMixingInfo INTEGER;
                 ALTER TABLE Layer ADD COLUMN GradationFillColorMixingInfo INTEGER;
                 ALTER TABLE Layer ADD COLUMN UsePreviewMaskColorType INTEGER;
                 ALTER TABLE Layer ADD COLUMN EffectRangeType INTEGER;
                 ALTER TABLE Layer ADD COLUMN UsePreviewColorType INTEGER;
                 ALTER TABLE Layer ADD COLUMN DrawToRenderOffscreenType INTEGER;
                 ALTER TABLE Layer ADD COLUMN LayerEffectInfo BLOB;
                 ALTER TABLE Layer ADD COLUMN LayerEffectAttached INTEGER;
                 ALTER TABLE Layer ADD COLUMN LayerEffectEdgeNewRender INTEGER;
                 ALTER TABLE Layer ADD COLUMN EffectLayerRenderType INTEGER;
                 ALTER TABLE Layer ADD COLUMN EffectRenderType INTEGER;
                 ALTER TABLE Layer ADD COLUMN EffectReferAreaType INTEGER;
                 ALTER TABLE Layer ADD COLUMN EffectSetUpdateRectType INTEGER;
                 ALTER TABLE Layer ADD COLUMN EffectOffscreenFixType INTEGER;
                 ALTER TABLE Layer ADD COLUMN EffectOffscreenMoveType INTEGER;
                 UPDATE Layer SET DrawToRenderOffscreenType = 40, LayerEffectAttached = 1,
                    LayerEffectEdgeNewRender = 1, EffectLayerRenderType = 10,
                    EffectRenderType = 10, EffectReferAreaType = 10, EffectSetUpdateRectType = 10,
                    EffectOffscreenFixType = 10, EffectOffscreenMoveType = 10 WHERE MainId = 3;",
            )
            .unwrap();
        connection
            .execute(
                "UPDATE Layer SET LayerEffectInfo = ?1 WHERE MainId = 3",
                [layer_border()],
            )
            .unwrap();
        connection
            .execute("INSERT INTO VectorObjectList VALUES (1, 2, 3, ?1)", [ID])
            .unwrap();
        connection
            .execute(
                "INSERT INTO ExternalChunk VALUES (?1, ?2)",
                rusqlite::params![ID, external_offset as i64],
            )
            .unwrap();
        let database = Database::from_connection(connection).unwrap();
        let clip = ClipFile::open(Cursor::new(file)).unwrap();
        (clip, database)
    }
}
