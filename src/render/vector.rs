pub(super) mod ribbon;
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
                | (Some(0x1188), 4..=32, Some(0x111))
                | (Some(0x188), 4, Some(0x11 | 0x13))
        )
}

// A curved tail may store a shoulder on only one side of the tip.
// In that case its single interior corner disambiguates the two layouts.
fn tail_tip(tail: VectorStroke<'_>) -> Option<usize> {
    match tail.point_count() {
        3 => Some(1),
        5 => Some(2),
        count @ 4..=32 => {
            let mut tip = None;
            for i in 1..count as usize - 1 {
                if tail.point(i)?.flags()?.is_corner() && tip.replace(i).is_some() {
                    return None;
                }
            }
            tip
        }
        _ => None,
    }
}

pub(super) fn draw_vector(
    pixmap: &mut PixmapMut<'_>,
    vector: &VectorData,
    transform: Transform,
    taper: Option<Taper>,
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

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Taper {
    pub centered: bool,
    pub(super) ratios: [f32; 2],
    pub(super) hardness: f32,
}

// Generated focus lines carry the taper in StreamLine rather than in
// individual width factors. Only collapse collinear, constant-width runs.
fn draw_tapered_ray(
    pixmap: &mut PixmapMut<'_>,
    stroke: VectorStroke<'_>,
    transform: Transform,
    Taper {
        centered,
        ratios: [start, end],
        hardness,
    }: Taper,
) -> Option<()> {
    let style = stroke.style()?;
    if style.kind() != VectorStrokeKind::Normal
        || !matches!(
            stroke.curve_kind()?,
            VectorCurveKind::Straight | VectorCurveKind::Quadratic
        )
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
    if length < 1.
        || !(0.0..=64.).contains(&radius)
        || !((0.0..=1.).contains(&start) && (0.0..=1.).contains(&end) && start + end > 0.)
    {
        return None;
    }
    let normal = Point::from_xy(-v.y / length, v.x / length);
    let mut previous = 0.;
    for (index, point) in stroke.points().enumerate() {
        let f = point.factors()?;

        if f.width_factor() != 1. || f.opacity_factor() != 1. {
            return None;
        }

        let controls = point
            .control_points()
            .take(usize::from(index + 1 < stroke.point_count() as usize));
        for pos in std::iter::once(point.position()?).chain(controls) {
            let p = raster_point(pos)? - a;
            let along = p.x * normal.y - p.y * normal.x;
            if (p.x * normal.x + p.y * normal.y).abs() > 0.01 || along < previous - 0.01 {
                return None;
            }
            previous = along;
        }
    }
    let (start, end) = if centered
        && stroke.point_count() == 4
        && stroke.curve_kind() == Some(VectorCurveKind::Straight)
    {
        // A centered stream has two anchors delimiting its constant-width
        // middle. Each ratio applies to the span outside its own anchor.
        let near = raster_point(stroke.point(1)?.position()?)?;
        let far = raster_point(stroke.point(2)?.position()?)?;
        (
            start * (near - a).length() / length,
            end * (b - far).length() / length,
        )
    } else {
        (start, end)
    };
    // When both ramps span the whole line, meet at the midpoint.
    let total = (start + end).max(1.);
    let (start, end) = (start / total, end / total);
    let mut path = PathBuilder::new();
    // The two ramps are measured independently from their respective
    // endpoints. Leave a constant-width section between the ramps.
    // A smooth cubic joins the full-width section with zero slope.
    // Either tip keeps about one tenth of a pixel of radius.
    // With the 95% hardness brush the binary stamp keeps a visible
    // minimum tip. Approximate its pixel-grid offset and thresholded edge.
    let soft = hardness == 0.95 && start > 0. && end > 0.;
    let a = if soft {
        a + Point::from_xy(0.28, 0.28)
    } else {
        a
    };
    let width = |f: f32| {
        let ramp = f * (1.5 - 0.5 * f * f);
        if soft {
            (radius * ramp - 0.10).max(0.75)
        } else {
            let tip = radius.min(0.1);
            tip + (radius - tip) * ramp
        }
    };
    let first = if start > 0. { width(0.) } else { radius };
    path.move_to(a.x + normal.x * first, a.y + normal.y * first);
    let mut side = |sign: f32, t: f32, u: f32| {
        let r = sign * width(1. - u);
        path.line_to(a.x + t * v.x + normal.x * r, a.y + t * v.y + normal.y * r);
    };
    for sign in [1., -1.] {
        let (near, far) = if sign > 0. {
            (start, end)
        } else {
            (end, start)
        };
        let along = |t: f32| if sign > 0. { t } else { 1. - t };
        if near > 0. {
            for i in 0..=24 {
                let u = i as f32 / 24.;
                side(sign, along(near * u), 1. - u);
            }
        } else {
            side(sign, along(0.), 0.);
        }
        if far > 0. {
            for i in 0..=24 {
                let u = i as f32 / 24.;
                side(sign, along(1. - far * (1. - u)), u);
            }
        } else {
            side(sign, along(1.), 0.);
        }
    }
    path.close();
    if start == 0. {
        // The full-width end of an out-only ray retains the first
        // brush stamp. Its octagon is aligned with the canvas axes,
        // independent of the ray angle. Match the body's winding so
        // translucent strokes are filled only once at the overlap.
        path.move_to(a.x + radius, a.y);
        for i in 1..8 {
            let (sin, cos) = (-(i as f32) * std::f32::consts::FRAC_PI_4).sin_cos();
            path.line_to(a.x + radius * cos, a.y + radius * sin);
        }
        path.close();
    }
    let path = path.finish()?;
    checked_extent(&path, 0., transform)?;
    let mut brush = paint(style.main_color(), style.opacity());
    brush.anti_alias = false;
    pixmap.fill_path(&path, &brush, FillRule::Winding, transform, None);
    Some(())
}

// Converted pen records store a separate radius multiplier before
// the generic width/opacity factors. Approximate each quadratic by
// tapered segments and round each join with its own local radius.
fn converted_pen(stroke: VectorStroke<'_>, base: f32) -> Option<Path> {
    if stroke.layout().header_size() != 92
        || !matches!(stroke.flags()?.raw(), 0x2011 | 0x2021)
        || stroke.point_count() > 8192
        || !(0.0..=256.).contains(&base)
    {
        return None;
    }
    let radius = |p: VectorPoint<'_>| {
        let multiplier = f32::from_be_bytes(p.raw().get(36..40)?.try_into().ok()?);
        // Interpolating a taper down to zero can leave a negative
        // residual smaller than one unit of f32 precision at full pressure.
        // Keep the pressure profile instead of rejecting the entire path.
        let multiplier = if (-f32::EPSILON..0.).contains(&multiplier) {
            0.
        } else {
            multiplier
        };
        let r = base * multiplier * p.width_factor()?;
        (r.is_finite() && (0.0..=512.).contains(&r)).then_some(r)
    };
    let scaled = |p: Point, s: f32| Point::from_xy(p.x * s, p.y * s);
    let mut it = stroke.points();
    let mut prev = it.next()?;
    let mut a = raster_point(prev.position()?)?;
    let mut r = radius(prev)?;
    let mut path = PathBuilder::new();
    path.push_circle(a.x, a.y, r);
    for point in it {
        let b = raster_point(point.position()?)?;
        let end = radius(point)?;
        let mid = scaled(a + b, 0.5);
        let control = match prev.control_points().next() {
            Some(p) => raster_point(p)?,
            None => mid,
        };
        let steps = ((control - mid).length().sqrt() * 2.).ceil().clamp(1., 16.) as usize;
        let mut last = a;
        let mut last_r = r;
        for i in 1..=steps {
            let u = i as f32 / steps as f32;
            let next = scaled(a, (1. - u) * (1. - u))
                + scaled(control, 2. * u * (1. - u))
                + scaled(b, u * u);
            let next_r = r + (end - r) * u;
            let delta = next - last;
            let len = delta.length();
            if len > 0.0001 {
                let normal = Point::from_xy(delta.y / len, -delta.x / len);
                let start = last + scaled(normal, last_r);
                path.move_to(start.x, start.y);
                for p in [
                    next + scaled(normal, next_r),
                    next - scaled(normal, next_r),
                    last - scaled(normal, last_r),
                ] {
                    path.line_to(p.x, p.y);
                }
                path.close();
            }
            path.push_circle(next.x, next.y, next_r);
            last = next;
            last_r = next_r;
        }
        prev = point;
        a = b;
        r = end;
    }
    path.finish()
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
    if style.kind() == VectorStrokeKind::Normal
        && !stroke.is_closed()
        && !dot
        && let Some(pen_path) = converted_pen(stroke, nominal_width as f32 * 0.5)
    {
        checked_extent(&pen_path, 0., transform)?;
        union.flush(pixmap);
        outline.anti_alias = false;
        pixmap.fill_path(&pen_path, &outline, FillRule::Winding, transform, None);
        return Some(());
    }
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
        // Text balloons may retain an invisible outline for positioning.
        // Render their text separately even when the saved contour is complex.
        return (style.kind() == VectorStrokeKind::Frame
            && curve == VectorCurveKind::Straight
            && style.brush_radius() == Some(0.)
            && ((stroke.point_count() == 4 && style.brush_id() == 0)
                || (stroke.is_closed()
                    && style.frame_paint_flags() == Some(0x160)
                    && style.fill_style_id() == Some(0))))
        .then_some(());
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
            && (stroke.point_count() <= 32 || (spline && stroke.point_count() <= 256))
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
        let round_pressure = pen.dynamics.filter(|effect| {
            !pen.flat
                && pen.aa == 1
                && matches!(
                    effect,
                    super::balloon::SizeCurve::Pressure { flat: false, .. }
                )
        });
        let spline_tip = curve == VectorCurveKind::Spline && (pen.flat || round_pressure.is_some());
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
                    if let Some(effect) = round_pressure {
                        pressure_spline_join(a, p, b, r * effect.knot_scale(point.raw()))
                    } else {
                        spline_nib_join(
                            a,
                            p,
                            b,
                            (r, pen.angle),
                            point.flags()?,
                            pen.tip_scale(point.raw()),
                            smooth_return(stroke, i, a, p, b),
                        )
                    }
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
            if let Some(join) = pointed_join_along(a, p, b, r, pen.flat.then_some(pen.angle), None)
            {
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

// An acute corner of a pressure-sensitive round spline projects
// past the circular cap. Leave wider bends to the normal outline.
fn pressure_spline_join(a: Point, p: Point, b: Point, r: f32) -> Option<Path> {
    let (u, v) = (p - a, p - b);
    if u.dot(v) <= 0.5 * u.length() * v.length() {
        return None;
    }
    pointed_join(a, p, b, r, false)
}

// Sample beyond the shorter flank only within the same smooth span.
fn smooth_return(
    stroke: VectorStroke<'_>,
    i: usize,
    a: Point,
    p: Point,
    b: Point,
) -> Option<Point> {
    let n = stroke.point_count() as usize;
    if n < 4 {
        return None;
    }
    let step = if (a - p).length() < (b - p).length() {
        n - 1
    } else {
        1
    };
    let j = (i + step) % n;
    if stroke.point(j)?.flags()?.is_corner() {
        return None;
    }
    raster_point(stroke.point((j + step) % n)?.position()?)
}

// Flat spline pens distinguish a plain corner from a pointed one.
// Bit 1 accompanies the corner bit on miters, including reversals
// whose two flanks both fit inside the brush diameter.
fn spline_nib_join(
    a: Point,
    p: Point,
    b: Point,
    (r, angle): (f32, f32),
    flags: crate::VectorPointFlags,
    knot_scale: Option<f32>,
    beyond: Option<Point>,
) -> Option<Path> {
    if !flags.is_corner() || flags.raw() & 2 == 0 {
        return None;
    }
    // Very short corrections can carry the same flags. Require both
    // flanks to extend behind the apex along the bisector; a lateral
    // correction alone cannot establish a pointed end.
    let (left, right) = (p - a, p - b);
    let (u, v) = (left.length(), right.length());
    if u == 0. || v == 0. {
        return None;
    }
    let cos_half = (0.5 + 0.5 * left.dot(right) / (u * v)).max(0.).sqrt();
    if u.min(v) * cos_half < 0.15 * r {
        return None;
    }
    // Use the same horizontal diameter as the adjoining pressure
    // contour. For other flat pens retain the measured 80% width.
    let diameter = knot_scale.unwrap_or(1.6) * r;
    // A smooth return inside the nib can turn away by more than a
    // radius at the very next knot. In that case the long flank sets
    // the direction of the capped miter. Keep the original opening.
    let direction = knot_scale.and(beyond).and_then(|q| {
        let (long, short) = if u > v { (left, right) } else { (right, left) };
        let cross = |a: Point, b: Point| a.x * b.y - a.y * b.x;
        let bend = cross(short, p - q);
        let radius = diameter * 0.5;
        (u.min(v) < radius
            && u.max(v) > diameter
            && cos_half * cos_half > 0.96
            && long.dot(p - q) > 0.
            && bend * cross(long, short) > 0.
            && bend.abs() > radius * u.min(v))
        .then_some(long)
    });
    pointed_join_along(a, p, b, diameter, Some(angle), direction)
}

// A curved tail can end in a pointed join. Limit the extension at
// acute angles so nearly parallel sides cannot create an unbounded spike.
fn pointed_join(a: Point, p: Point, b: Point, r: f32, flat: bool) -> Option<Path> {
    pointed_join_along(a, p, b, r, flat.then_some(0.), None)
}

fn pointed_join_along(
    a: Point,
    p: Point,
    b: Point,
    r: f32,
    nib_angle: Option<f32>,
    direction: Option<Point>,
) -> Option<Path> {
    let flat = nib_angle.is_some();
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
    let axis = if let Some(v) = direction {
        unit(v)?
    } else {
        axis
    };
    // The support of the elliptical nib in the normal direction is
    // smaller on a horizontal tail. Keep the bisector in canvas space.
    let r = if let Some(angle) = nib_angle {
        let (sin, cos) = angle.sin_cos();
        let along = axis.x * cos + axis.y * sin;
        let across = axis.y * cos - axis.x * sin;
        r * 0.5 * across.hypot(along * 0.5)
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
                    pressure_tip: false,
                    angle: 0.,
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
    fn centered_stream_uses_each_outer_span_for_its_taper() {
        let body = stroke(
            0x11,
            5.,
            0,
            &[
                point(4., 16.),
                point(44., 16.),
                point(64., 16.),
                point(124., 16.),
            ],
        );
        let vector = vector_data(&body);
        let mut pixmap = Pixmap::new(128, 32).unwrap();
        draw_tapered_ray(
            &mut pixmap.as_mut(),
            vector.strokes().next().unwrap(),
            Transform::identity(),
            Taper {
                centered: true,
                ratios: [0.5, 0.5],
                hardness: 1.,
            },
        )
        .unwrap();
        // Full width after 20 px on the left and 30 px on the right.
        assert_eq!(rgba(&pixmap, 25, 20)[3], 255);
        assert_eq!(rgba(&pixmap, 93, 20)[3], 255);
        assert_eq!(rgba(&pixmap, 108, 20)[3], 0);
        assert_eq!(rgba(&pixmap, 8, 20)[3], 0);
    }

    #[test]
    fn quadratic_speed_line_requires_straight_controls_and_tapers_both_ends() {
        for y in [16., 24.] {
            let mut a = point(4., 16.);
            a.controls[0] = (32., y);
            let body = stroke(0x21, 4., 0, &[a, point(60., 16.)]);
            let vector = vector_data(&body);
            let mut pixmap = Pixmap::new(64, 32).unwrap();
            let result = draw_tapered_ray(
                &mut pixmap.as_mut(),
                vector.strokes().next().unwrap(),
                Transform::identity(),
                Taper {
                    centered: false,
                    ratios: [1., 1.],
                    hardness: 1.,
                },
            );
            assert_eq!(result.is_some(), y == 16.);
            if result.is_some() {
                assert_eq!(rgba(&pixmap, 32, 13)[3], 255);
                for x in [6, 58] {
                    assert_eq!(rgba(&pixmap, x, 13)[3], 0);
                }
            }
        }
    }

    #[test]
    fn reduced_hardness_keeps_both_binary_ray_tips_visible() {
        let body = stroke(0x11, 4., 0, &[point(4., 16.), point(124., 16.)]);
        let vector = vector_data(&body);
        for hardness in [0.95, 1.] {
            let mut pixmap = Pixmap::new(128, 32).unwrap();
            draw_tapered_ray(
                &mut pixmap.as_mut(),
                vector.strokes().next().unwrap(),
                Transform::identity(),
                Taper {
                    centered: false,
                    ratios: [0.5, 0.5],
                    hardness,
                },
            )
            .unwrap();
            for x in [5, 122] {
                assert_eq!(rgba(&pixmap, x, 16)[3] != 0, hardness == 0.95);
                assert_eq!(rgba(&pixmap, x, 18)[3], 0);
            }
            assert_eq!(rgba(&pixmap, 64, 18)[3], 255);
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
            Taper {
                centered: false,
                ratios: [0., 0.5],
                hardness: 1.,
            },
        )
        .unwrap();
        let width = |x| (0..32).filter(|&y| rgba(&pixmap, x, y)[3] != 0).count();
        // The leading stamp extends past the center of the first point.
        assert_ne!(rgba(&pixmap, 0, 16)[3], 0);
        assert_eq!(rgba(&pixmap, 0, 14)[3], 0);
        assert_eq!(rgba(&pixmap, 61, 16)[3], 0);
        assert_eq!(width(6), 8);
        assert_eq!(width(30), 8);
        assert!(width(32) > width(48) && width(48) > width(56));
    }

    #[test]
    fn full_length_out_taper_matches_reversed_in_taper() {
        let body = stroke(0x11, 6., 0, &[point(4., 16.), point(100., 16.)]);
        let vector = vector_data(&body);
        let widths = |ratios| {
            let mut pixmap = Pixmap::new(104, 32).unwrap();
            draw_tapered_ray(
                &mut pixmap.as_mut(),
                vector.strokes().next().unwrap(),
                Transform::identity(),
                Taper {
                    centered: false,
                    ratios,
                    hardness: 1.,
                },
            )
            .unwrap();
            [20, 40, 60, 80].map(|x| {
                let x = if ratios[0] > 0. { 103 - x } else { x };
                (0..32).filter(|&y| rgba(&pixmap, x, y)[3] != 0).count()
            })
        };
        assert_eq!(widths([0., 1.]), widths([1., 0.]));
    }

    #[test]
    fn focus_line_start_and_end_use_independent_lengths() {
        let body = stroke(0x11, 4., 0, &[point(4., 16.), point(60., 16.)]);
        let vector = vector_data(&body);
        for ratios in [[1., 0.], [0.3, 0.3]] {
            let mut pixmap = Pixmap::new(64, 32).unwrap();
            draw_tapered_ray(
                &mut pixmap.as_mut(),
                vector.strokes().next().unwrap(),
                Transform::identity(),
                Taper {
                    centered: false,
                    ratios,
                    hardness: 1.,
                },
            )
            .unwrap();
            let width = |x| (0..32).filter(|&y| rgba(&pixmap, x, y)[3] != 0).count();
            assert!(width(5) < width(32));
            if ratios[1] > 0. {
                assert_eq!(width(32), 8);
                assert!(width(58) < width(32));
            } else {
                assert_eq!(width(58), 8);
            }
        }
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
    fn translated_ribbon_interior_hides_only_overlapping_flat_pen_edges() {
        use crate::render::balloon;
        let data = vector_data(&rectangle(8));
        let stroke = data.strokes().next().unwrap();
        let path = PathBuilder::from_rect(tiny_skia::Rect::from_xywh(16., 16., 32., 32.).unwrap());
        let cover = PathBuilder::from_rect(tiny_skia::Rect::from_xywh(32., 24., 24., 16.).unwrap());
        let edges = balloon::flatten(&cover, Point::from_xy(5., 2.));
        let mut canvas = Pixmap::new(64, 64).unwrap();
        let mut union = balloon::Interiors::default();
        balloon::outline(
            &mut canvas.as_mut(),
            &path,
            Transform::from_translate(5., 2.),
            (4., stroke, None),
            balloon::Pen {
                aa: 0,
                flat: true,
                pressure_tip: false,
                angle: 0.,
                dynamics: None,
            },
            (stroke.style().unwrap().main_color(), 1.),
            &mut union,
        );
        union.flush_against(&mut canvas.as_mut(), &[&edges]);
        assert_eq!(rgba(&canvas, 53, 34)[3], 0);
        assert_eq!(rgba(&canvas, 53, 21)[3], 255);
        assert_eq!(rgba(&canvas, 21, 34)[3], 255);
    }

    #[test]
    fn dense_spline_preserves_pen_profile() {
        for flat in [true, false] {
            let points: Vec<_> = (0..128)
                .map(|i| {
                    let (sin, cos) = (f64::from(i) * std::f64::consts::TAU / 128.).sin_cos();
                    let mut p = point(48. + 32. * cos, 48. + 32. * sin);
                    if !flat && cos < -0.5 {
                        p.width = 0.25;
                    }
                    p
                })
                .collect();
            let mut canvas = Pixmap::new(96, 96).unwrap();
            let stats = draw_vector(
                &mut canvas.as_mut(),
                &vector_data(&stroke(0x188, 8., 0, &points)),
                Transform::identity(),
                None,
                |_, _| {
                    Ok(Some(super::super::balloon::Pen {
                        aa: 0,
                        flat,
                        pressure_tip: false,
                        angle: 0.,
                        dynamics: None,
                    }))
                },
            )
            .unwrap();
            assert_eq!((stats.drawn, stats.skipped), (1, 0));
            let black = [0, 0, 0, 255];
            let horizontal = (0..32).filter(|&x| rgba(&canvas, x, 48) == black).count();
            let vertical = (0..32).filter(|&y| rgba(&canvas, 48, y) == black).count();
            assert_eq!((horizontal, vertical), if flat { (8, 4) } else { (4, 16) });
        }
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
                    pressure_tip: false,
                    angle: 0.,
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
    fn spline_nib_distinguishes_a_point_from_a_plain_corner() {
        let a = Point::from_xy(-8., -30.);
        let p = Point::from_xy(0., 0.);
        let b = Point::from_xy(2., -6.);
        let join = |bits| {
            spline_nib_join(
                a,
                p,
                b,
                (8., 0.),
                crate::VectorPointFlags::from_raw(bits),
                None,
                None,
            )
        };
        assert!(join(3).unwrap().bounds().bottom() > 16.);
        assert!(join(1).is_none());
        assert!(join(2).is_none());
        assert!(join(0x4000_0003).is_some());
    }

    #[test]
    fn flat_pressure_tip_uses_contour_width_without_moving_the_corner() {
        let tip = |scale| {
            spline_nib_join(
                Point::from_xy(-1., -16.),
                Point::default(),
                Point::from_xy(1., -16.),
                (8., 0.),
                crate::VectorPointFlags::from_raw(3),
                Some(scale),
                None,
            )
            .unwrap()
            .bounds()
        };
        assert_eq!(tip(2.).bottom(), 40.);
        assert_eq!(tip(1.).bottom(), 20.);
        assert_eq!(tip(1.).width(), 8.);
        assert_eq!(tip(2.).top(), 0.);
    }

    #[test]
    fn capped_pressure_miter_follows_the_long_flank_at_a_tight_return() {
        let long = Point::from_xy(0., -40.);
        let short = Point::from_xy(1., -4.);
        let flags = crate::VectorPointFlags::from_raw(3);
        for (a, b) in [(long, short), (short, long)] {
            let apex = |q| {
                spline_nib_join(a, Point::default(), b, (10., 0.), flags, Some(2.), q)
                    .unwrap()
                    .points()[1]
            };
            assert_eq!(
                apex(Some(Point::from_xy(30., -20.))),
                Point::from_xy(0., 50.)
            );
            assert!(apex(None).x < 0.);
            assert_eq!(apex(Some(Point::from_xy(5., -20.))), apex(None));
            assert_eq!(apex(Some(Point::from_xy(-30., -20.))), apex(None));
        }
    }

    #[test]
    fn flat_tip_requires_both_flanks_to_recede_from_the_apex() {
        let apex = Point::default();
        let flags = crate::VectorPointFlags::from_raw(3);
        let a = Point::from_xy(-5., -10.);
        let b = Point::from_xy(0.72, -1.36);
        assert!(b.length() > 1.5);
        for (a, b) in [(a, b), (b, a)] {
            assert!(spline_nib_join(a, apex, b, (10., 0.), flags, None, None).is_none());
            assert!(spline_nib_join(a, apex, b, (8., 0.), flags, None, None).is_some());
        }
    }

    #[test]
    fn round_spline_tip_follows_pressure_and_manual_width() {
        let curve = super::super::balloon::SizeCurve::Pressure {
            floor: 0.5,
            control: [0.5, 0.5],
            flat: false,
            speed_taper: false,
            speed_limit: None,
        };
        let mut record = [0_u8; 88];
        record[36..40].copy_from_slice(&0.25_f32.to_be_bytes());
        let apex = Point::from_xy(0., 0.);
        let a = Point::from_xy(-2., -30.);
        let b = Point::from_xy(2., -30.);
        let extent = |raw: &[u8]| {
            pressure_spline_join(a, apex, b, 8. * curve.knot_scale(raw))
                .unwrap()
                .bounds()
                .bottom()
        };
        assert_eq!(extent(&record), 20.);
        record[34] = 0x10;
        assert_eq!(extent(&record), 32.);
        assert!(pressure_spline_join(a, apex, Point::from_xy(30., 0.), 8.).is_none());
    }

    #[test]
    fn spline_reversal_with_one_long_flank_keeps_a_bounded_point() {
        let p = Point::from_xy(0., 0.);
        let long = Point::from_xy(0., -40.);
        let short = Point::from_xy(0.02, -1.75);
        for (a, b) in [(long, short), (short, long)] {
            let tip = spline_nib_join(
                a,
                p,
                b,
                (10., 0.),
                crate::VectorPointFlags::from_raw(3),
                None,
                None,
            )
            .unwrap();
            assert!((39.9..=40.).contains(&tip.bounds().bottom()));
        }
        assert!(
            spline_nib_join(
                long,
                p,
                Point::from_xy(0., -4.),
                (10., 0.),
                crate::VectorPointFlags::from_raw(3),
                None,
                None
            )
            .is_none()
        );
    }

    #[test]
    fn acute_spline_tip_can_have_two_short_flanks() {
        let apex = Point::from_xy(0., 0.);
        // Both chords are shorter than the radius. They still define
        // distinct directions and the miter must stay bounded.
        let tip = spline_nib_join(
            Point::from_xy(-0.4, -3.),
            apex,
            Point::from_xy(0.4, -3.),
            (12., 0.),
            crate::VectorPointFlags::from_raw(3),
            None,
            None,
        )
        .unwrap();
        assert!(tip.bounds().bottom() > 12.);
        assert!(tip.bounds().bottom() <= 48.01);
        assert!(
            spline_nib_join(
                Point::from_xy(-0.1, -3.),
                apex,
                Point::from_xy(0.1, -3.),
                (12., 0.),
                crate::VectorPointFlags::from_raw(3),
                None,
                None
            )
            .is_some()
        );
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
                    pressure_tip: false,
                    angle: 0.,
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
                    pressure_tip: false,
                    angle: 0.,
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
                    pressure_tip: false,
                    angle: 0.,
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
    fn only_a_declared_empty_vector_is_a_blank_drawing() {
        let (clip, database) = clip_fixture(&[0]);
        let db = database.connection();
        db.execute("DELETE FROM VectorObjectList", []).unwrap();
        let read =
            || crate::render::objects::LayerObjects::read(&database, 3, clip.limits()).unwrap();
        assert!(read().is_none());
        db.execute(
            "UPDATE Layer SET DrawToRenderOffscreenType=10 WHERE MainId=3",
            [],
        )
        .unwrap();
        assert!(read().is_some());
    }

    #[cfg(feature = "image")]
    #[test]
    fn shared_ruler_scope_on_a_folder_is_editing_only() {
        let (mut clip, database) = clip_fixture(&[0]);
        let db = database.connection();
        db.execute(
            "UPDATE Layer SET LayerFolder=1, LayerEffectAttached=0, LayerEffectInfo=NULL,
            DrawToRenderOffscreenType=NULL, LayerOffsetX=0 WHERE MainId=3",
            [],
        )
        .unwrap();
        let mut render =
            || clip.render_canvas_from_database(&database, 2, crate::RenderOptions::default());
        let plain = render().unwrap();
        db.execute("UPDATE Layer SET LayerVisibility=5 WHERE MainId=3", [])
            .unwrap();
        assert!(render().is_err());
        db.execute("UPDATE Layer SET RulerRange=2 WHERE MainId=3", [])
            .unwrap();
        assert_eq!(plain.image.pixels(), render().unwrap().image.pixels());
    }

    #[cfg(feature = "image")]
    #[test]
    fn frame_border_moves_with_mask_even_when_bitmap_origin_cancels_it() {
        let body = stroke(
            0x1118,
            1.,
            0,
            &[
                point(6., 8.),
                point(21., 8.),
                point(21., 18.),
                point(6., 18.),
            ],
        );
        let (mut clip, db) = clip_fixture(&body);
        db.connection().execute(
            "UPDATE Layer SET LayerFolder=1,LayerMasking=114,LayerVisibility=3,LayerEffectAttached=0,LayerEffectInfo=NULL,LayerOffsetX=0,LayerMaskOffsetX=-2,LayerMaskOffsetY=5,LayerMaskOffscrOffsetX=2,LayerMaskOffscrOffsetY=-5 WHERE MainId=3",[]).unwrap();
        let page = clip
            .render_canvas_from_database(&db, 2, crate::RenderOptions::default())
            .unwrap();
        let alpha = |x: usize, y: usize| page.image.pixels()[(y * 32 + x) * 4 + 3];
        assert_eq!(alpha(4, 15), 255);
        assert_eq!(alpha(12, 13), 255);
        assert_eq!(alpha(12, 8), 0);
        assert_eq!(alpha(8, 15), 0);
    }

    #[cfg(feature = "image")]
    #[test]
    fn fill_only_frame_does_not_draw_its_saved_pen() {
        for (paint, expected) in [(0x120_u32, 0), (0x130, 255)] {
            let mut body = stroke(
                0x3118,
                2.,
                0,
                &[
                    point(5., 6.),
                    point(24., 6.),
                    point(24., 20.),
                    point(5., 20.),
                ],
            );
            body[76..80].copy_from_slice(&paint.to_be_bytes());
            body[80..84].copy_from_slice(&1_u32.to_be_bytes());
            let (mut clip, db) = clip_fixture(&body);
            db.connection().execute(
                "UPDATE Layer SET LayerFolder=1,LayerMasking=114,LayerVisibility=3,LayerEffectAttached=0,LayerEffectInfo=NULL,LayerOffsetX=0 WHERE MainId=3",[]).unwrap();
            let page = clip
                .render_canvas_from_database(&db, 2, crate::RenderOptions::default())
                .unwrap();
            for x in [4, 5] {
                assert_eq!(page.image.pixels()[(12 * 32 + x) * 4 + 3], expected);
            }
        }
    }

    #[cfg(feature = "image")]
    #[test]
    fn white_only_frame_suppresses_black_outline() {
        let mut body = stroke(
            0x3118,
            2.,
            0,
            &[
                point(5., 6.),
                point(24., 6.),
                point(24., 20.),
                point(5., 20.),
            ],
        );
        body[76..80].copy_from_slice(&0x130_u32.to_be_bytes());
        let (mut clip, db) = clip_fixture(&body);
        for black in [0, 1] {
            db.connection().execute(
                "UPDATE Layer SET LayerFolder=1,LayerMasking=114,LayerVisibility=3,
                 LayerEffectAttached=0,LayerEffectInfo=NULL,LayerOffsetX=0,ComicFrameColorTypeIndex=2,
                 ComicFrameColorTypeWhiteChecked=1,ComicFrameColorTypeBlackChecked=?1 WHERE MainId=3",
                [black],
            ).unwrap();
            let page = clip
                .render_canvas_from_database(&db, 2, crate::RenderOptions::default())
                .unwrap();
            assert_eq!(page.image.pixels()[(12 * 32 + 4) * 4 + 3], black * 255);
        }
    }

    #[cfg(feature = "image")]
    #[test]
    fn frame_fill_must_resolve_in_the_same_canvas_as_its_pen() {
        let mut body = stroke(
            0x3118,
            2.,
            0,
            &[
                point(5., 6.),
                point(24., 6.),
                point(24., 20.),
                point(5., 20.),
            ],
        );
        for (offset, value) in [(76, 0x130_u32), (80, 1), (84, 2)] {
            body[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
        }
        let (mut clip, db) = clip_fixture(&body);
        db.connection()
            .execute_batch(
                "UPDATE Layer SET LayerFolder=1,LayerMasking=114,LayerVisibility=3,
             LayerEffectAttached=0,LayerEffectInfo=NULL,LayerOffsetX=0 WHERE MainId=3;
             INSERT INTO BrushStyle VALUES(2,1);
             INSERT INTO FillStyle VALUES(1,2);",
            )
            .unwrap();
        for expected in [0, 255] {
            let page = clip
                .render_canvas_from_database(&db, 2, crate::RenderOptions::default())
                .unwrap();
            assert_eq!(page.image.pixels()[(12 * 32 + 4) * 4 + 3], expected);
            db.connection()
                .execute("UPDATE FillStyle SET CanvasId=2", [])
                .unwrap();
        }
    }

    #[cfg(feature = "image")]
    #[test]
    fn linked_frame_border_survives_disabling_its_mask() {
        let body = stroke(
            0x1118,
            1.,
            0,
            &[
                point(6., 8.),
                point(21., 8.),
                point(21., 18.),
                point(6., 18.),
            ],
        );
        let (mut clip, db) = clip_fixture(&body);
        db.connection().execute(
            "UPDATE Layer SET LayerFolder=1,LayerMasking=114,LayerVisibility=1,
             VectorNormalBalloonIndex=1,LayerEffectAttached=0,LayerEffectInfo=NULL,LayerOffsetX=0 WHERE MainId=3",
            [],
        ).unwrap();
        let page = clip
            .render_canvas_from_database(&db, 2, crate::RenderOptions::default())
            .unwrap();
        assert_eq!(page.image.pixels()[(12 * 32 + 6) * 4 + 3], 255);
        assert_eq!(page.image.pixels()[(12 * 32 + 10) * 4 + 3], 0);
    }

    #[cfg(feature = "image")]
    #[test]
    fn disabled_frame_skips_its_stored_contour() {
        let (mut clip, database) = clip_fixture(&[0]);
        database.connection().execute(
            "UPDATE Layer SET LayerFolder=1, LayerMasking=114, LayerEffectAttached=0, LayerEffectInfo=NULL, LayerOffsetX=0 WHERE MainId=3", []
        ).unwrap();
        let render = |clip: &mut ClipFile<Cursor<Vec<u8>>>| {
            clip.render_canvas_from_database(&database, 2, crate::RenderOptions::default())
        };
        let page = render(&mut clip).unwrap();
        assert!(
            page.image
                .pixels()
                .as_chunks::<4>()
                .0
                .iter()
                .all(|rgba| rgba[3] == 0)
        );
        database
            .connection()
            .execute("UPDATE Layer SET LayerVisibility=3 WHERE MainId=3", [])
            .unwrap();
        assert!(render(&mut clip).is_err());
    }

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

    #[test]
    fn transparent_balloon_keeps_its_unpainted_contour() {
        let mut body = stroke(
            0x3118,
            0.,
            0,
            &[
                point(1., 1.),
                point(12., 2.),
                point(20., 14.),
                point(15., 22.),
                point(2., 18.),
            ],
        );
        body[72..76].copy_from_slice(&1u32.to_be_bytes());
        body[76..80].copy_from_slice(&0x160u32.to_be_bytes());
        body[84..88].fill(0);
        let (image, stats) = render(body, Transform::identity());
        assert_eq!((stats.drawn, stats.skipped), (1, 0));
        assert!(image.data().iter().all(|v| *v == 0));
    }

    #[test]
    fn converted_taper_tolerates_roundoff_at_zero_pressure() {
        let mut start = point(5., 16.);
        start.controls[0] = (16., 16.);
        let mut bytes = stroke(0x2021, 8., 0, &[start, point(27., 16.)]);
        bytes.splice(76..76, 2u32.to_be_bytes());
        bytes[0..4].copy_from_slice(&92u32.to_be_bytes());
        bytes[4..8].copy_from_slice(&76u32.to_be_bytes());
        bytes[128..132].copy_from_slice(&0.75f32.to_be_bytes());
        let mut draw = |w: f32| {
            bytes[232..236].copy_from_slice(&w.to_be_bytes());
            render(bytes.clone(), Transform::identity()).0
        };
        let zero = draw(0.);
        assert_eq!(rgba(&zero, 5, 12)[3], 255);
        assert_eq!(rgba(&zero, 26, 12)[3], 0);
        assert_eq!(draw(-f32::EPSILON / 16.).data(), zero.data());
        assert_ne!(draw(-0.25).data(), zero.data());
    }

    #[test]
    fn converted_quadratic_uses_local_radius_instead_of_average_width() {
        let mut start = point(5., 16.);
        start.controls[0] = (16., 16.);
        let mut bytes = stroke(0x2021, 8., 0, &[start, point(27., 16.)]);
        bytes.splice(76..76, 2u32.to_be_bytes());
        bytes[0..4].copy_from_slice(&92u32.to_be_bytes());
        bytes[4..8].copy_from_slice(&76u32.to_be_bytes());
        for (record, multiplier) in bytes[92..]
            .as_chunks_mut::<104>()
            .0
            .iter_mut()
            .zip([0.125f32, 0.75])
        {
            record[36..40].copy_from_slice(&multiplier.to_be_bytes());
        }
        // Converted pen records also carry local pressure when a brush is assigned.
        for brush in [0u32, 1] {
            bytes[72..76].copy_from_slice(&brush.to_be_bytes());
            let (image, stats) = render(bytes.clone(), Transform::identity());
            assert_eq!((stats.drawn, stats.skipped), (1, 0));
            assert_eq!(rgba(&image, 5, 12)[3], 0);
            assert_eq!(rgba(&image, 26, 12)[3], 255);
            assert_eq!(rgba(&image, 16, 13)[3], 255);
            assert_eq!(rgba(&image, 16, 10)[3], 0);
            assert!((5..28).all(|x| rgba(&image, x, 16)[3] == 255));
        }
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
                "CREATE TABLE BrushStyle(CanvasId INTEGER,MainId INTEGER);
                 CREATE TABLE FillStyle(CanvasId INTEGER,MainId INTEGER);
                 CREATE TABLE VectorObjectList (MainId INTEGER, CanvasId INTEGER, LayerId INTEGER, VectorData BLOB);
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
                 ALTER TABLE Layer ADD COLUMN VectorNormalBalloonIndex INTEGER;
                 ALTER TABLE Layer ADD COLUMN ComicFrameColorTypeIndex INTEGER;
                 ALTER TABLE Layer ADD COLUMN ComicFrameColorTypeBlackChecked INTEGER;
                 ALTER TABLE Layer ADD COLUMN ComicFrameColorTypeWhiteChecked INTEGER;
                 ALTER TABLE Layer ADD COLUMN LayerMaskOffsetX INTEGER DEFAULT 0;
                 ALTER TABLE Layer ADD COLUMN LayerMaskOffsetY INTEGER DEFAULT 0;
                 ALTER TABLE Layer ADD COLUMN LayerMaskOffscrOffsetX INTEGER DEFAULT 0;
                 ALTER TABLE Layer ADD COLUMN LayerMaskOffscrOffsetY INTEGER DEFAULT 0;
                 ALTER TABLE Layer ADD COLUMN RulerRange INTEGER;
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
