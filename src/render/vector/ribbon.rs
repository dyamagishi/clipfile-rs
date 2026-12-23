//! Pressure-sensitive ribbons and variable-size color tips on closed spline frames.
use super::*;
use crate::render::{CurvePolyline, WorkingSet, balloon};
use crate::{ClipFile, Database, PixelFormat, RasterImage, Result};
use rusqlite::OptionalExtension;
use std::io::{Read, Seek};

struct Pattern {
    ids: Vec<u32>,
    floor: f32,
    curve: CurvePolyline,
    spacing: Option<f32>,
}
impl Pattern {
    // The flat-pen loops may precede the textured outline. Look up
    // each distinct brush only once, keeping the original paint order.
    fn find(
        db: &Database,
        canvas: i64,
        brushes: impl Iterator<Item = u32>,
    ) -> Result<Option<(u32, Self)>> {
        let mut seen = Vec::new();
        for brush in brushes {
            if seen.contains(&brush) {
                continue;
            }
            if let Some(pattern) = Self::read(db, canvas, brush)? {
                return Ok(Some((brush, pattern)));
            }
            seen.push(brush);
        }
        Ok(None)
    }

    fn read(db: &Database, canvas: i64, brush: u32) -> Result<Option<Self>> {
        for (table, cols) in [
            (
                "BrushStyle",
                &[
                    "CanvasId",
                    "MainId",
                    "AntiAlias",
                    "PatternStyle",
                    "SizeEffector",
                    "StyleFlag",
                ][..],
            ),
            (
                "BrushPatternStyle",
                &[
                    "CanvasId",
                    "MainId",
                    "ImageIndex",
                    "ImageNumber",
                    "OrderType",
                    "Reverse2",
                ],
            ),
            ("BrushPatternImage", &["CanvasId", "MainId", "Mipmap"]),
            (
                "BrushEffectorGraphData",
                &[
                    "CanvasId",
                    "MainId",
                    "ControlPoints",
                    "ControlNumber",
                    "ControlDataSize",
                ],
            ),
        ] {
            if !cols.iter().all(|c| db.schema().has_column(table, c)) {
                return Ok(None);
            }
        }
        // A randomized frame brush stamps whole color tips at a
        // fraction of the pen diameter instead of stretching a ribbon.
        if ["IntervalBase", "IntervalEffector", "RotationEffector", "ThicknessBase", "ThicknessEffector"]
            .iter()
            .all(|k| db.schema().has_column("BrushStyle", k))
            && let Some((spacing, indices)) = db
                .connection()
                .query_row(
                    "SELECT b.IntervalBase,p.ImageIndex FROM BrushStyle b JOIN BrushPatternStyle p
                 ON p.CanvasId=b.CanvasId AND p.MainId=b.PatternStyle
                 WHERE b.CanvasId=?1 AND b.MainId=?2 AND b.AntiAlias=0 AND b.StyleFlag=49232
                 AND b.SizeEffector=x'0000008100000000' AND b.RotationEffector=67
                 AND b.IntervalEffector=x'000000813f000000' AND b.ThicknessEffector=x'000000813f800000'
                 AND b.ThicknessBase=1 AND b.IntervalBase BETWEEN 0.03 AND 1
                 AND p.OrderType=3 AND p.Reverse2=0 AND p.ImageNumber BETWEEN 1 AND 16
                 AND length(p.ImageIndex)=4*p.ImageNumber",
                    (canvas, brush),
                    |r| Ok((r.get::<_, f32>(0)?, r.get::<_, Vec<u8>>(1)?)),
                )
                .optional()?
        {
            return Ok(Some(Self {
                ids: indices
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .copied()
                    .map(u32::from_be_bytes)
                    .collect(),
                floor: 1.,
                curve: CurvePolyline::from_points(&[[0., 0.], [1., 1.]]),
                spacing: Some(spacing),
            }));
        }
        let Some((eff, indices)) = db
            .connection()
            .query_row(
                "SELECT b.SizeEffector,p.ImageIndex FROM BrushStyle b JOIN BrushPatternStyle p
             ON p.CanvasId=b.CanvasId AND p.MainId=b.PatternStyle
             WHERE b.CanvasId=?1 AND b.MainId=?2 AND b.AntiAlias=0 AND b.StyleFlag IN (114736,115248)
             AND length(b.SizeEffector)=12 AND p.OrderType=3 AND p.Reverse2=0
             AND p.ImageNumber BETWEEN 1 AND 16 AND length(p.ImageIndex)=4*p.ImageNumber",
                (canvas, brush),
                |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, Vec<u8>>(1)?)),
            )
            .optional()?
        else {
            return Ok(None);
        };
        let [mode, lo, graph] = eff.as_chunks::<4>().0[..] else {
            return Ok(None);
        };
        let floor = f32::from_be_bytes(lo);
        if u32::from_be_bytes(mode) != 17 || !(0.0..=1.).contains(&floor) {
            return Ok(None);
        }
        let graph_id = u32::from_be_bytes(graph);
        let query = "SELECT ControlPoints FROM BrushEffectorGraphData WHERE CanvasId=?1 AND MainId=?2
             AND ControlDataSize=16 AND ControlNumber BETWEEN 2 AND 32 AND length(ControlPoints)=16*ControlNumber";
        let Some(bytes) = db
            .connection()
            .query_row(query, (canvas, graph_id), |r| r.get::<_, Vec<u8>>(0))
            .optional()?
        else {
            return Ok(None);
        };
        let controls = bytes
            .as_chunks::<16>()
            .0
            .iter()
            .map(|p| {
                p.as_chunks::<8>().0[..]
                    .try_into()
                    .map(|a: [[u8; 8]; 2]| a.map(f64::from_be_bytes))
                    .unwrap()
            })
            .collect::<Vec<_>>();
        if controls.len() < 2
            || !controls.iter().flatten().all(|v| (0.0..=1.).contains(v))
            || controls.windows(2).any(|p| p[0][0] > p[1][0])
        {
            return Ok(None);
        }
        let ids = indices
            .as_chunks::<4>()
            .0
            .iter()
            .copied()
            .map(u32::from_be_bytes)
            .collect();
        Ok(Some(Self {
            ids,
            floor,
            curve: CurvePolyline::from_points(&controls),
            spacing: None,
        }))
    }

    fn scale(&self, p: f32) -> f32 {
        self.floor + (1. - self.floor) * self.curve.apply(p.into()) as f32
    }
}

pub(in crate::render) fn draw<R: Read + Seek>(
    clip: &mut ClipFile<R>,
    db: &Database,
    canvas: i64,
    data: &VectorData,
    pixmap: &mut PixmapMut<'_>,
    transform: Transform,
    working: &mut WorkingSet,
) -> Result<bool> {
    if data.stroke_count() > 64
        || data.strokes().any(|s| {
            s.kind() != Some(VectorStrokeKind::Frame)
                || s.curve_kind() != Some(VectorCurveKind::Spline)
                || !s.is_closed()
                || s.style().is_none()
        })
    {
        return Ok(false);
    }
    if data
        .strokes()
        .map(|s| u64::from(s.point_count()))
        .sum::<u64>()
        > 4096
    {
        return Ok(false);
    }
    let Some((pattern_id, pattern)) = Pattern::find(
        db,
        canvas,
        data.strokes()
            .filter_map(|s| s.style().map(|st| st.brush_id())),
    )?
    else {
        return Ok(false);
    };
    if pattern.spacing.is_some()
        && data
            .strokes()
            .any(|s| s.style().is_none_or(|t| t.brush_id() != pattern_id))
    {
        return Ok(false);
    }
    let mut contours = Vec::new();
    let mut pens = Vec::new();
    let mut cost = 0.;
    for stroke in data.strokes() {
        let st = stroke.style().unwrap();
        // A single balloon can combine a ribbon body with solid
        // flat-pen loops. Preserve the same interior for both brushes.
        let pen = if st.brush_id() == pattern_id {
            None
        } else {
            let key = (
                canvas,
                st.brush_id(),
                st.fill_style_id().unwrap_or_default(),
            );
            let Some(pen) = crate::render::objects::solid_frame_pen(db, key)?
                .filter(|pen| pen.flat && stroke.point_count() <= 256)
            else {
                return Ok(false);
            };
            Some(pen)
        };
        pens.push(pen);
        let Some(contour) = prepare(stroke, transform, &pattern) else {
            return Ok(false);
        };
        cost += contour.cost;
        if cost > 8_000_000. {
            return Ok(false);
        }
        contours.push(contour);
    }
    let mut tips = Vec::new();
    let mut bytes = 0;
    for id in &pattern.ids {
        let mip = db.connection().query_row(
            "SELECT Mipmap FROM BrushPatternImage WHERE CanvasId=?1 AND MainId=?2",
            (canvas, *id),
            |row| row.get(0),
        )?;
        let Some(src) = db.raster_source(mip)? else {
            working.release(bytes);
            return Ok(false);
        };
        let size = u64::from(src.attributes().bitmap_width())
            * u64::from(src.attributes().bitmap_height());
        if size > 4_194_304 {
            working.release(bytes);
            return Ok(false);
        }
        working.charge(4 * size)?;
        bytes += 4 * size;
        let tip = clip.decode_raster(db, &src)?;
        if tip.format()
            != if pattern.spacing.is_some() {
                PixelFormat::Rgba8
            } else {
                PixelFormat::Gray8
            }
            || !tip.data_state().is_present()
            || tip.height() < tip.width()
        {
            working.release(bytes);
            return Ok(false);
        }
        tips.push(tip);
    }
    if tips.is_empty() {
        return Ok(false);
    }
    // All fills share one union. A later outline must not cut through
    // an earlier balloon, even when the strokes have separate seeds.
    let paths = contours
        .iter()
        .map(|c| {
            if pattern.spacing.is_some() {
                balloon::flatten_dabs(&c.path)
            } else {
                balloon::flatten(&c.path, Point::default())
            }
        })
        .collect::<Vec<_>>();
    let adjacent = |i: usize| {
        let bounds = contours[i].path.bounds();
        contours
            .iter()
            .enumerate()
            .filter(move |(k, other)| *k != i && bounds.intersect(&other.path.bounds()).is_some())
            .map(|(k, _)| &paths[k])
    };
    let mut pairs = 0u64;
    for (i, c) in contours.iter().enumerate() {
        for other in adjacent(i) {
            let count = other
                .iter()
                .filter(|edge| can_occlude(c.path.bounds(), edge))
                .count();
            pairs += paths[i].len() as u64 * count as u64;
        }
    }
    // Count both directions, as the winding test casts a ray to the right.
    if pairs > 32_000_000 {
        working.release(bytes);
        return Ok(false);
    }
    if let Some(spacing) = pattern.spacing {
        let mut dabs = Vec::new();
        for tip in tips {
            let size = tiny_skia::IntSize::from_wh(tip.width(), tip.height())
                .ok_or(crate::Error::OffsetOverflow)?;
            let mut pixels = tip.into_pixels();
            for p in pixels.as_chunks_mut::<4>().0 {
                let a = u16::from(p[3]);
                for v in &mut p[..3] {
                    *v = ((u16::from(*v) * a + 127) / 255) as u8;
                }
            }
            dabs.push(
                tiny_skia::Pixmap::from_vec(pixels, size).ok_or(crate::Error::OffsetOverflow)?,
            );
        }
        for c in &contours {
            let mut ink = paint(c.fill, 1.);
            ink.anti_alias = false;
            pixmap.fill_path(&c.path, &ink, FillRule::Winding, transform, None);
        }
        for (i, c) in contours.iter().enumerate() {
            let others = adjacent(i).map(Vec::as_slice).collect::<Vec<_>>();
            paint_dabs(pixmap, transform, c, &dabs, spacing, &paths[i], &others);
        }
        working.release(bytes);
        return Ok(true);
    }
    for c in &contours {
        let mut ink = paint(c.fill, 1.);
        ink.anti_alias = false;
        pixmap.fill_path(&c.path, &ink, FillRule::Winding, transform, None);
    }
    for (i, (c, stroke)) in contours.iter().zip(data.strokes()).enumerate() {
        let offset = if pens[i].is_some() {
            Point::from_xy(transform.tx, transform.ty)
        } else {
            Point::default()
        };
        let occluders = adjacent(i)
            .map(|path| {
                path.iter()
                    .filter(|edge| can_occlude(c.path.bounds(), edge))
                    .map(|&(a, b, v, len)| (a + offset, b + offset, v, len))
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        let others = occluders.iter().map(Vec::as_slice).collect::<Vec<_>>();
        if let Some(pen) = pens[i] {
            let mut solid = balloon::Interiors::default();
            let radius = c.style.brush_radius().unwrap() as f32;
            // Match stand-alone flat-pen joins, suppressing corners
            // that fall inside a neighbouring balloon in canvas space.
            let mut ink = paint(c.style.main_color(), 1.);
            ink.anti_alias = pen.aa != 0;
            for j in 0..c.knots.len() {
                let p = c.knots[j].0;
                let Some(point) = stroke.point(j) else {
                    continue;
                };
                let Some(flags) = point.flags() else { continue };
                if !flags.is_corner()
                    || others
                        .iter()
                        .any(|edges| balloon::inside(edges, p + offset))
                {
                    continue;
                }
                let n = c.knots.len();
                let a = c.knots[(j + n - 1) % n].0;
                let b = c.knots[(j + 1) % n].0;
                // Use the pen radius, not the ribbon's pressure curve.
                let width = point.width_factor().unwrap_or(0.);
                if let Some(join) = spline_nib_join(
                    a,
                    p,
                    b,
                    (radius * width, pen.angle),
                    flags,
                    pen.tip_scale(point.raw()),
                    smooth_return(stroke, j, a, p, b),
                ) && checked_extent(&join, 0., transform).is_some()
                {
                    pixmap.fill_path(&join, &ink, FillRule::Winding, transform, None);
                }
            }
            balloon::outline(
                pixmap,
                &c.path,
                transform,
                (radius, stroke, None),
                pen,
                (c.style.main_color(), c.style.opacity()),
                &mut solid,
            );
            solid.flush_against(pixmap, &others);
            continue;
        }
        paint_ribbon(pixmap, transform, c, &tips, &paths[i], &others);
    }
    working.release(bytes);
    Ok(true)
}

// A crossing or a rightward winding ray must meet the vertical
// span of the contour. Keep the outside probe's subpixel margin.
fn can_occlude(bounds: tiny_skia::Rect, &(a, b, _, _): &balloon::Edge) -> bool {
    const PAD: f32 = 1. / 64.;
    a.y.max(b.y) >= bounds.top() - PAD
        && a.y.min(b.y) <= bounds.bottom() + PAD
        && a.x.max(b.x) >= bounds.left() - PAD
}

#[derive(Clone, Copy)]
struct Restart {
    distance: f32,
    seed: u32,
    corner: bool,
}

struct Contour {
    knots: Vec<(Point, f32)>,
    path: Path,
    style: crate::VectorStrokeStyle,
    fill: VectorColor,
    cost: f32,
    seed: u32,
    restarts: Vec<Restart>,
}

fn prepare(stroke: VectorStroke<'_>, transform: Transform, pattern: &Pattern) -> Option<Contour> {
    // A two-knot ribbon doubles back on itself. Its interior is
    // empty but its short pen mark is still part of the group.
    let min_points = if pattern.spacing.is_some() { 3 } else { 2 };
    if !(min_points..=2048).contains(&stroke.point_count()) || stroke.layout().point_size() != 88 {
        return None;
    }
    // The 100-byte frame record stores the per-stroke random seed
    // immediately after the brush radius.
    if stroke.raw_header().len() != 100 {
        return None;
    }
    let seed = u32::from_be_bytes(stroke.raw_header()[96..100].try_into().ok()?);
    let style = stroke.style()?;
    let fill = style.frame_fill_color()?;
    let limit = if pattern.spacing.is_some() {
        400.
    } else {
        128.
    };
    let radius = style.brush_radius().filter(|r| (1.0..=limit).contains(r))?;
    if style.opacity() != 1. {
        return None;
    }
    let mut restarts = Vec::new();
    let mut knots = Vec::new();
    for p in stroke.points() {
        let pos = raster_point(p.position()?)?;
        let pressure = f32::from_be_bytes(p.raw()[36..40].try_into().unwrap());
        if !(0.0..=1.).contains(&pressure)
            || !matches!(p.width_factor(), Some(0. | 1.))
            || p.opacity_factor() != Some(1.)
        {
            return None;
        }
        let distance = f32::from_be_bytes(p.raw()[76..80].try_into().ok()?);
        if pattern.spacing.is_some() && !(0.0..=radius as f32 * 2.).contains(&distance) {
            return None;
        }
        restarts.push(Restart {
            distance,
            seed: u32::from_be_bytes(p.raw()[80..84].try_into().ok()?),
            corner: p.flags().is_some_and(|flags| flags.is_corner()),
        });
        knots.push((
            pos,
            radius as f32 * pattern.scale(pressure) * p.width_factor()?,
        ));
    }
    let mut builder = PathBuilder::new();
    builder.move_to(knots[0].0.x, knots[0].0.y);
    closed_spline(&mut builder, stroke)?;
    builder.close();
    let path = builder
        .finish()
        .filter(|p| checked_extent(p, radius as f32, transform).is_some())?;
    let cost = knots
        .iter()
        .zip(knots.iter().cycle().skip(1))
        .map(|(a, b)| (a.0 - b.0).length())
        .sum::<f32>()
        * radius as f32;
    Some(Contour {
        knots,
        path,
        style,
        fill,
        cost,
        seed,
        restarts,
    })
}

struct TipOrder(u32);

impl TipOrder {
    // The per-point state advances once for each random effector.
    // A ribbon consumes only a tip choice on each wrap.
    fn draw(&mut self) -> u32 {
        self.0 = self.0.wrapping_mul(1_103_515_245).wrapping_add(1_234_567);
        self.0 & 0x7fff_ffff
    }

    fn next(&mut self, count: usize) -> usize {
        ((u64::from(self.draw()) * count as u64) >> 31) as usize
    }

    fn dab(&mut self, count: usize, diameter: f32, spacing: f32) -> (usize, f32, f32) {
        let unit = 1. / 2_147_483_648.;
        let size = diameter * (self.draw() as f32 * unit);
        let index = self.next(count);
        self.draw(); // Thickness has a 100% minimum but still consumes a draw.
        let pitch = size * spacing * (0.5 + 0.5 * self.draw() as f32 * unit);
        (index, size, pitch.max(1.))
    }
}

fn dab_transform(center: Point, tangent: Point, scale: f32, w: f32, h: f32) -> Transform {
    let (x, y) = (scale * tangent.x, scale * tangent.y);
    Transform::from_row(
        x,
        y,
        -y,
        x,
        center.x - (w * x - h * y) * 0.5,
        center.y - (w * y + h * x) * 0.5,
    )
}

// Sample the direction over a quarter pixel. Close to a subdivision
// boundary this spans both chords, so tiny changes in phase do not
// switch the entire stamp abruptly. Keep sharp corners independent.
fn dab_tangent(
    edges: &[balloon::Edge],
    i: usize,
    tangent: Point,
    phase: f32,
    length: f32,
) -> Point {
    let radius = 0.125_f32.min(length * 0.5);
    let gap = phase.min(length - phase);
    if gap >= radius {
        // A short chord at the end of a smooth bend can flip a large
        // stamp by a full degree. Carry the last two-pixel heading
        // across it, without moving the stamp or crossing a corner.
        if length < 2. && i > 0 {
            let (_, end, v, norm) = edges[i - 1];
            if norm >= 4. && end == edges[i].0 {
                let span = norm.sqrt();
                let incoming = Point::from_xy(v.x / span, v.y / span);
                if tangent.x * incoming.x + tangent.y * incoming.y >= 0.99 {
                    return incoming;
                }
            }
        }
        return tangent;
    }
    let neighbor = if phase < radius {
        (i + edges.len() - 1) % edges.len()
    } else {
        (i + 1) % edges.len()
    };
    let (_, _, v, norm) = edges[neighbor];
    let span = norm.sqrt();
    let other = Point::from_xy(v.x / span, v.y / span);
    if tangent.x * other.x + tangent.y * other.y < 0.99 {
        return tangent;
    }
    let weight = 0.5 * (1. - gap / radius.min(span)).max(0.);
    tangent
        + Point::from_xy(
            (other.x - tangent.x) * weight,
            (other.y - tangent.y) * weight,
        )
}

fn dab_direction(v: Point) -> Point {
    let angle = v.y.atan2(v.x).to_degrees().round().to_radians();
    Point::from_xy(angle.cos(), angle.sin())
}

// This brush mode is limited to AntiAlias=0. Keep the source tip's
// discrete opacity levels even when rotating or shrinking the stamp.
fn dab_paint() -> tiny_skia::PixmapPaint {
    tiny_skia::PixmapPaint {
        quality: tiny_skia::FilterQuality::Nearest,
        ..Default::default()
    }
}

// Closed, direction-following stamps consume a full random draw at
// the seam to establish the first spacing. The first painted tip is
// the one after that advance. Knot restarts already include this phase.
fn start_dabs(seed: u32, count: usize, diameter: f32, spacing: f32) -> (TipOrder, f32) {
    let mut order = TipOrder(seed);
    let (_, _, phase) = order.dab(count, diameter, spacing);
    (order, phase)
}

fn paint_dabs(
    pixmap: &mut PixmapMut<'_>,
    transform: Transform,
    contour: &Contour,
    tips: &[tiny_skia::Pixmap],
    spacing: f32,
    edges: &[balloon::Edge],
    others: &[&[balloon::Edge]],
) {
    let diameter = contour.style.brush_radius().unwrap() as f32 * 2.;
    let mut knot = 0;
    let (mut order, mut phase) = start_dabs(contour.seed, tips.len(), diameter, spacing);
    let offset = Point::from_xy(transform.tx, transform.ty);
    let winding = balloon::winding_sign(edges);
    let mut cuts = Vec::new();
    let brush = dab_paint();
    for (i, &edge) in edges.iter().enumerate() {
        let (a, _, v, norm) = edge;
        let length = norm.sqrt();
        let tangent = Point::from_xy(v.x / length, v.y / length);
        while phase < length {
            let (index, size, pitch) = order.dab(tips.len(), diameter, spacing);
            let tip = &tips[index];
            let mut visible = false;
            balloon::exposed(edge, winding, others, &mut cuts, |lo, hi| {
                visible |= lo * length <= phase && phase <= hi * length
            });
            if visible && size > 0. {
                let direction = dab_direction(dab_tangent(edges, i, tangent, phase, length));
                // Color stamps use a half-pixel origin in flipped Y coordinates.
                let center =
                    a + offset + Point::from_xy(tangent.x * phase - 0.5, tangent.y * phase + 0.5);
                let matrix = dab_transform(
                    center,
                    direction,
                    size / tip.height() as f32,
                    tip.width() as f32,
                    tip.height() as f32,
                );
                pixmap.draw_pixmap(0, 0, tip.as_ref(), &brush, matrix, None);
            }
            phase += pitch;
        }
        phase -= length;
        // Each knot records the distance to the next dab and the
        // generator state before it. Avoid accumulating chord error.
        if knot + 1 < contour.knots.len() && edge.1 == contour.knots[knot + 1].0 {
            knot += 1;
            phase = contour.restarts[knot].distance;
            order.0 = contour.restarts[knot].seed;
        }
    }
}

struct RibbonSections {
    clipped: bool,
    entry_pitch: bool,
    knots: Vec<(Point, f32)>,
    edges: Vec<balloon::Edge>,
    advances: Vec<f32>,
    spline_normals: Vec<Option<Point>>,
}

// The saved distance to the next section is measured on the spline.
// Preserve explicit corners between sections. Advancing the texture by
// the chord length instead cuts across bends and shifts every later row.
fn ribbon_sections(
    knots: &[(Point, f32)],
    restarts: &[Restart],
    edges: &[balloon::Edge],
) -> Option<RibbonSections> {
    const STEP: f32 = 4.;
    const LIMIT: usize = 65_536;
    // Consecutive zero-width knots close a clipped frame. An isolated
    // zero can be a pressure taper and keeps the original spline.
    let clipped = knots
        .iter()
        .zip(knots.iter().cycle().skip(1))
        .any(|(a, b)| a.1 == 0. && b.1 == 0.);
    if (!clipped && knots.iter().any(|&(_, r)| r == 0.))
        || restarts.first()?.distance != 0.
        || !restarts.iter().any(|s| s.distance > 0.)
        || restarts.iter().any(|s| !(0.0..=STEP).contains(&s.distance))
    {
        return None;
    }
    // Only infer a continuous pitch on a spline seam. With an
    // explicit corner at both ends the closing segment is a straight
    // join, and a restart on that segment is not guaranteed. Keep
    // integrating the varying width unless the tips are magnified.
    let continuous = !(clipped || restarts.first()?.corner && restarts.last()?.corner);
    let mut samples = Vec::new();
    let mut advances = Vec::new();
    let mut spline_normals = Vec::new();
    let mut position = 0.;
    let mut start = 0;
    let mut k = 0;
    for (i, &(_, end, _, _)) in edges.iter().enumerate() {
        let next = (k + 1) % knots.len();
        if end != knots[next].0 && i + 1 != edges.len() {
            continue;
        }
        let span = &edges[start..=i];
        let length = span.iter().map(|e| e.3.sqrt()).sum::<f32>();
        // Keep the boundary and the transition to/from zero as saved.
        // Subdividing the return would create extra texture samples
        // at the clipped ends of the visible line.
        if knots[k].1 == 0. || knots[next].1 == 0. {
            samples.push(knots[k]);
            spline_normals.push(None);
            advances.push(position);
            position += length;
            start = i + 1;
            k = next;
            continue;
        }
        let after_clip = knots[(k + knots.len() - 1) % knots.len()].1 == 0.;
        let mut phase = restarts[k].distance;
        // Avoid duplicating a section within the subpixel tolerance
        // of an explicit corner, including the preceding step's end.
        if (after_clip || restarts[k].corner) && phase > 0.01 && (after_clip || phase < STEP - 0.01)
        {
            samples.push(knots[k]);
            spline_normals.push(None);
            advances.push(position);
        }
        let mut distance = 0.;
        for &(a, _, v, sq) in span {
            let len = sq.sqrt();
            while phase < len {
                if samples.len() >= LIMIT {
                    return None;
                }
                let center = a + Point::from_xy(v.x * phase / len, v.y * phase / len);
                let width = knots[k].1 + (knots[next].1 - knots[k].1) * (distance + phase) / length;
                let advance = position + distance + phase;
                // Adjacent spans can both reach the same section after
                // rounding to canvas coordinates. A zero-length chord
                // would discard the sampled path for the entire stroke.
                if samples.last().is_none_or(|previous| previous.0 != center)
                    || advances.last().is_some_and(|last| advance - last > 0.01)
                {
                    samples.push((center, width));
                    spline_normals.push(Some(Point::from_xy(v.y / len, -v.x / len)));
                    advances.push(advance);
                }
                phase += STEP;
            }
            phase -= len;
            distance += len;
        }
        // The next restart fixes the arc length modulo one section.
        // Use the flattened length to count whole sections only. At
        // the closing seam there is no subsequent saved phase.
        let gap = restarts[k].distance - length - restarts[next].distance;
        let corrected = position + length + (gap - (gap / STEP).round() * STEP);
        position = if continuous
            && next != 0
            && corrected > position
            && advances.last().is_none_or(|&last| corrected > last)
        {
            corrected
        } else {
            position + length
        };
        start = i + 1;
        k = next;
    }
    if samples.len() < 3 || samples.len() > LIMIT || k != 0 {
        return None;
    }
    let mut lines = Vec::with_capacity(samples.len());
    for (a, b) in samples.iter().zip(samples.iter().cycle().skip(1)) {
        let v = b.0 - a.0;
        let sq = v.dot(v);
        if sq <= 0. {
            return None;
        }
        lines.push((a.0, b.0, v, sq));
    }
    for i in 0..advances.len() {
        advances[i] = advances.get(i + 1).copied().unwrap_or(position) - advances[i];
    }
    Some(RibbonSections {
        clipped,
        entry_pitch: clipped || continuous,
        knots: samples,
        spline_normals,
        edges: lines,
        advances,
    })
}

// At each sampled section the incoming and outgoing chords share
// one cross section. Keep the mean unnormalized: the projected width
// contracts at a turn and vanishes at an exact reversal.
fn section_normal(a: Point, b: Point) -> Point {
    Point::from_xy((a.x + b.x) * 0.5, (a.y + b.y) * 0.5)
}

// A chord can cross a tight bend between two samples. Recover the
// flattened spline's normal when the discrepancy at the brush edge
// exceeds one canvas pixel. Keep explicit corners and contracted
// sections at sharp turns, where the tangent alone would fan out.
fn spline_section_normal(chord: Point, spline: Option<Point>, radius: f32) -> Point {
    match spline {
        Some(n) if chord.length() >= 0.8 && (n - chord).length() * radius > 1. => n,
        _ => chord,
    }
}

// Opposite turns at the two ends of a sampled chord can pull both
// normals to the same side. On wide ribbons that cuts across the S bend.
// Bow the interpolated section back toward the chord, keeping both joins
// fixed. The measured ramp starts at two chord lengths of tip deflection
// and reaches half correction at three. Exclude short corner fragments
// and strongly contracted sections near a reversal.
fn ribbon_bow(left: Point, right: Point, axis: Point, len: f32, radius: f32) -> Point {
    if len <= 3.
        || left.length() <= 0.9
        || right.length() <= 0.9
        || (left - axis).dot(right - axis) <= 0.
    {
        return Point::default();
    }
    let delta = axis - section_normal(left, right);
    let scale = 2. * (delta.length() * radius / len - 2.).clamp(0., 1.);
    Point::from_xy(delta.x * scale, delta.y * scale)
}

// Above 2x magnification a single texture row covers several pixels.
// Accumulating many rounded substeps can shift a thin line by a pixel
// on long contours. Anchor fixed-pitch sections to their full advance.
fn magnified_row_end(phase: f32, pitch: f32, radius: f32, tip_width: u32) -> Option<f32> {
    let width = tip_width as f32;
    if radius <= width {
        return None;
    }
    let end = phase + pitch * width / (2. * radius);
    // A narrower tip may not reach the seam under its own pitch.
    // In that case retain the distance already integrated across it.
    (end >= 0.).then_some(end)
}

fn ribbon_start_phase(knots: &[(Point, f32)], restarts: &[Restart], tip_width: u32) -> f32 {
    // A short straight lead between two explicit corners can contain
    // just one regular 4px section. On a widening lead the measured
    // texture starts about half a section ahead at the exit scale.
    let ([(a, entry), (b, exit), ..], [first, second, ..]) = (knots, restarts) else {
        return 0.;
    };
    if first.corner
        && second.corner
        && *entry > 0.
        && exit > entry
        && (4.0..8.0).contains(&(*b - *a).length())
    {
        tip_width as f32 / exit.max(0.5)
    } else {
        0.
    }
}

// When a tip spans more than two pixels per texel, its repeating
// pattern uses the section entry radius through a hard closing seam
// too. Keep one pitch rule for the contour, including tip switches.
fn magnified_contour(knots: &[(Point, f32)], narrowest: u32) -> bool {
    narrowest != 0 && knots.iter().any(|&(_, radius)| radius > narrowest as f32)
}

fn paint_ribbon(
    pixmap: &mut PixmapMut<'_>,
    transform: Transform,
    contour: &Contour,
    tips: &[RasterImage],
    edges: &[balloon::Edge],
    others: &[&[balloon::Edge]],
) {
    let sections = ribbon_sections(&contour.knots, &contour.restarts, edges).filter(|s| {
        s.edges
            .len()
            .saturating_mul(others.iter().map(|e| e.len()).sum())
            <= 32_000_000
    });
    let (knots, edges) = sections
        .as_ref()
        .map(|s| (&s.knots, s.edges.as_slice()))
        .unwrap_or((&contour.knots, edges));
    let entry_pitch = sections.as_ref().is_some_and(|s| {
        s.entry_pitch
            || magnified_contour(
                knots,
                tips.iter().map(RasterImage::width).min().unwrap_or(0),
            )
    });
    let style = contour.style;
    let seed = contour.seed;
    let winding = balloon::winding_sign(edges);
    let mut cuts = Vec::new();
    let mut visible = Vec::new();
    let offset = Point::from_xy(transform.tx, transform.ty);
    let [r, g, b] = style.main_color().rgb_8bit();
    // Advance through the long dimension by arc length in units of
    // the local diameter. Restart the sequence for each contour.
    let mut order = TipOrder(seed);
    let mut tip_index = order.next(tips.len());
    let mut phase = sections.as_ref().map_or(0., |_| {
        ribbon_start_phase(&contour.knots, &contour.restarts, tips[tip_index].width())
    });
    let mut previous_normal: Option<Point> = None;
    let mut k = 0;
    let mut start = 0;
    for (index, &(_, end, _, _)) in edges.iter().enumerate() {
        if end != knots[(k + 1) % knots.len()].0 && index + 1 != edges.len() {
            continue;
        }
        let span = &edges[start..=index];
        let length = span.iter().map(|e| e.3.sqrt()).sum::<f32>();
        let r0 = knots[k].1;
        k = (k + 1) % knots.len();
        // Zero-width segments complete the fill along the clipped frame
        // without consuming any of the ribbon tip.
        if r0 == 0. && knots[k].1 == 0. {
            previous_normal = None;
            start = index + 1;
            continue;
        }
        let mut distance = 0.;
        for (j, &edge) in span.iter().enumerate() {
            let (a, _, v, norm2) = edge;
            visible.clear();
            balloon::exposed(edge, winding, others, &mut cuts, |lo, hi| {
                visible.push((lo, hi))
            });
            let len = norm2.sqrt();
            let steps = (len * 2.).ceil() as usize;
            let normal = Point::from_xy(v.y / len, -v.x / len);
            let (left, right) = if sections.is_some() {
                let side = |i: usize| {
                    let (_, _, v, sq) = edges[i];
                    let length = sq.sqrt();
                    Point::from_xy(v.y / length, -v.x / length)
                };
                let i = start + j;
                let prev = (i + edges.len() - 1) % edges.len();
                let next = (i + 1) % edges.len();
                let left = if r0 == 0. || knots[prev].1 == 0. {
                    normal
                } else {
                    section_normal(side(prev), normal)
                };
                let right = if knots[next].1 == 0. || knots[(next + 1) % knots.len()].1 == 0. {
                    normal
                } else {
                    section_normal(normal, side(next))
                };
                (left, right)
            } else {
                (normal, normal)
            };
            let (left, right, bow) = if let Some(s) = &sections {
                let i = start + j;
                let next = (i + 1) % knots.len();
                let l = spline_section_normal(left, s.spline_normals[i], r0);
                let r = spline_section_normal(right, s.spline_normals[next], knots[next].1);
                // The chord-based correction would bend these sections
                // a second time after restoring the spline direction.
                let bow = if l == left && r == right {
                    ribbon_bow(left, right, normal, len, r0)
                } else {
                    Point::default()
                };
                (l, r, bow)
            } else {
                (left, right, Point::default())
            };
            let turn = right - left;
            // Sample the moving ends of the cross section as well as its center.
            let steps = steps + (turn.length() * r0 * 2.).ceil() as usize;
            // At a saved knot, bridge the two cross sections with the
            // same tip row. Flattening vertices inside a span are not
            // joins and must not add ink at tight bends.
            if let Some(prev) = previous_normal
                && sections.is_none()
                && distance == 0.
                && visible.first().is_some_and(|s| s.0 == 0.)
            {
                sweep_normals(prev, normal, r0, |n| {
                    stamp(
                        pixmap,
                        a + offset,
                        n,
                        r0,
                        &tips[tip_index],
                        RibbonRow::Join(phase),
                        [r, g, b, 255],
                    )
                });
            }
            previous_normal = visible.last().filter(|s| s.1 == 1.).map(|_| normal);
            let pitch = sections.as_ref().map_or(len, |s| s.advances[start + j]);
            // Each resampled section advances by the
            // diameter at its entry. The ink itself still tapers.
            let fixed_pitch = entry_pitch && r0 > 0. && knots[k].1 > 0.;
            let mut section_phase = phase;
            for j in 0..steps {
                let f = (j as f32 + 0.5) / steps as f32;
                let width = r0 + (knots[k].1 - r0) * (distance + len * f) / length;
                let center = a + Point::from_xy(v.x * f, v.y * f) + offset;
                let tip = &tips[tip_index];
                let pitch_radius = if fixed_pitch { r0 } else { width };
                let step = pitch / steps as f32 * tip.width() as f32 / (2. * pitch_radius.max(0.5));
                if visible.iter().any(|&(lo, hi)| f >= lo && f <= hi) {
                    let normal = left + Point::from_xy(turn.x * f, turn.y * f);
                    let weight = f * (1. - f);
                    let normal = normal + Point::from_xy(bow.x * weight, bow.y * weight);
                    let curvature = if sections.as_ref().is_some_and(|s| s.clipped) {
                        (turn.y * normal.x - turn.x * normal.y) / len
                    } else {
                        0.
                    };
                    let row = RibbonRow::Span(phase + 0.5 * step, curvature);
                    stamp(pixmap, center, normal, width, tip, row, [r, g, b, 255]);
                }
                phase = if fixed_pitch && j + 1 == steps {
                    magnified_row_end(section_phase, pitch, r0, tip.width()).unwrap_or(phase + step)
                } else {
                    phase + step
                };
                if phase >= tip.height() as f32 {
                    // Keep the section origin in the next tip's coordinates.
                    // The final sample sets the pitch for that tip's rows.
                    section_phase -= tip.height() as f32;
                    phase -= tip.height() as f32;
                    tip_index = order.next(tips.len());
                }
            }
            distance += len;
        }
        start = index + 1;
    }
}

fn sweep_normals(from: Point, to: Point, radius: f32, mut sample: impl FnMut(Point)) {
    let delta = to - from;
    let steps = (delta.length() * radius * 2.).ceil() as usize;
    for i in 1..steps {
        let t = i as f32 / steps as f32;
        sample(from + Point::from_xy(delta.x * t, delta.y * t));
    }
}

#[derive(Clone, Copy)]
enum RibbonRow {
    Span(f32, f32),
    Join(f32),
}

// In a clipped ribbon the outer edge of a tight turn sweeps farther
// than the centerline. Map the projected pixel offset back to the
// centerline when the stretch exceeds half a sample. The inside can
// fold over, so it retains the original row projection.
fn ribbon_row_offset(along: f32, curvature: f32, across: f32) -> f32 {
    let stretch = 1. + curvature * across;
    if stretch > 1.5 {
        along / stretch
    } else {
        along
    }
}

fn stamp(
    canvas: &mut PixmapMut<'_>,
    center: Point,
    normal: Point,
    r: f32,
    tip: &RasterImage,
    row: RibbonRow,
    ink: [u8; 4],
) {
    // Sweep candidate pixels, then map their centers back into the
    // brush image. Several samples can land on one canvas pixel. Using
    // their individual texels would dilate thin marks in the ribbon.
    let n = (4. * r).ceil() as usize;
    let width = tip.width() as usize;
    let height = tip.height() as usize;
    let normal2 = normal.dot(normal);
    if normal2 == 0. || n == 0 {
        return;
    }
    let scale = width as f32 / (2. * r);
    let (w, h) = (canvas.width() as i32, canvas.height() as i32);
    let pixels = canvas.data_mut();
    for i in 0..n {
        let t = (i as f32 + 0.5) / n as f32;
        let d = (2. * t - 1.) * r;
        let x = (center.x + normal.x * d).floor() as i32;
        let y = (center.y + normal.y * d).floor() as i32;
        if (0..w).contains(&x) && (0..h).contains(&y) {
            let delta = Point::from_xy(x as f32 + 0.5, y as f32 + 0.5) - center;
            // The interpolated normal at a corner can be shorter than
            // one. Invert its scale, keeping the texture row fixed.
            let column = (0.5 + 0.5 * delta.dot(normal) / (r * normal2)) * width as f32;
            if !(0.0..width as f32).contains(&column) {
                continue;
            }
            let phase = match row {
                RibbonRow::Join(phase) => phase,
                RibbonRow::Span(phase, curvature) => {
                    let along = (delta.y * normal.x - delta.x * normal.y) * scale;
                    phase + ribbon_row_offset(along, curvature, delta.dot(normal))
                }
            };
            let index = (phase as usize % height) * width + column as usize;
            if tip.pixels()[index] < 128 {
                continue;
            }
            let j = 4 * (y as usize * w as usize + x as usize);
            pixels[j..j + 4].copy_from_slice(&ink);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contour_magnification_uses_the_peak_diameter_and_narrowest_tip() {
        let knots = [(Point::default(), 7.), (Point::from_xy(8., 3.), 16.)];
        assert!(!magnified_contour(&knots, 16));
        assert!(magnified_contour(&knots, 15));
        assert!(!magnified_contour(&knots, 0));
        assert!(!magnified_contour(&[], 15));
    }

    #[test]
    fn closed_dabs_begin_one_random_pitch_after_the_seam() {
        let mut expected = TipOrder(17);
        let first = expected.dab(4, 240., 0.125);
        let (mut actual, phase) = start_dabs(17, 4, 240., 0.125);
        assert!(phase > 0.);
        assert_eq!(phase, first.2);
        assert_eq!(actual.dab(4, 240., 0.125), expected.dab(4, 240., 0.125));
    }

    #[test]
    fn spline_normal_corrects_wide_bends_but_preserves_corners_and_reversals() {
        let chord = Point::from_xy(0., -1.);
        let tangent = Point::from_xy(0.6, -0.8);
        assert_eq!(spline_section_normal(chord, Some(tangent), 1.), chord);
        assert_eq!(spline_section_normal(chord, Some(tangent), 12.), tangent);
        assert_eq!(spline_section_normal(chord, None, 12.), chord);
        let contracted = Point::from_xy(0., -0.5);
        assert_eq!(
            spline_section_normal(contracted, Some(tangent), 12.),
            contracted
        );
    }

    #[test]
    fn ribbon_sections_keep_corners_and_spline_distance() {
        let a = Point::from_xy(0., 0.);
        let b = Point::from_xy(6., 0.);
        let c = Point::from_xy(6., 8.);
        let edges = [(a, b, b - a, 36.), (b, c, c - b, 64.), (c, a, a - c, 100.)];
        let mut knots = [(a, 3.), (b, 6.), (c, 6.)];
        let mut restarts = [0., 2., 2.].map(|distance| Restart {
            distance,
            seed: 0,
            corner: false,
        });
        let s = ribbon_sections(&knots, &restarts, &edges).unwrap();
        assert_eq!(s.knots[1], (Point::from_xy(4., 0.), 5.));
        assert_eq!(s.knots[2].0, Point::from_xy(6., 2.));
        assert_eq!(s.advances, [4.; 6]);
        assert!(s.edges[1].3.sqrt() < s.advances[1]);
        restarts[1].corner = true;
        let s = ribbon_sections(&knots, &restarts, &edges).unwrap();
        assert_eq!(s.knots[2], knots[1]);
        assert_eq!(s.spline_normals[1], Some(Point::from_xy(0., -1.)));
        assert_eq!(s.spline_normals[2], None);
        assert_eq!(s.spline_normals[3], Some(Point::from_xy(1., 0.)));
        assert_eq!(s.advances, [4., 2., 2., 4., 4., 4., 4.]);
        knots[2].1 = 0.;
        assert!(ribbon_sections(&knots, &restarts, &edges).is_none());
    }

    #[test]
    fn short_widening_corner_lead_uses_half_a_section_at_exit_scale() {
        let mut knots = [(Point::default(), 10.), (Point::from_xy(0., 6.), 12.)];
        let mut restarts = [Restart {
            distance: 0.,
            seed: 0,
            corner: true,
        }; 2];
        restarts[1].distance = 2.;
        assert_eq!(ribbon_start_phase(&knots, &restarts, 36), 3.);
        restarts[0].corner = false;
        assert_eq!(ribbon_start_phase(&knots, &restarts, 36), 0.);
        restarts[0].corner = true;
        knots[1].0.y = 8.;
        assert_eq!(ribbon_start_phase(&knots, &restarts, 36), 0.);
        knots[1].0.y = 6.;
        knots[0].1 = 0.;
        assert_eq!(ribbon_start_phase(&knots, &restarts, 36), 0.);
    }

    #[test]
    fn magnified_pitch_uses_one_advance_per_section() {
        let mut phase = 2048.;
        for _ in 0..256 {
            phase = magnified_row_end(phase, 4., 64., 32).unwrap();
        }
        assert_eq!(phase, 2304.);
        assert_eq!(magnified_row_end(phase, 2., 64., 32), Some(2304.5));
        assert_eq!(magnified_row_end(phase, 4., 32., 32), None);
        assert_eq!(magnified_row_end(phase, 4., 0., 32), None);
        // The first tip ended three quarters of a row past the origin.
        assert_eq!(magnified_row_end(-0.75, 4., 64., 32), Some(0.25));
        assert_eq!(magnified_row_end(-0.75, 4., 64., 16), None);
    }

    #[test]
    fn saved_phase_prevents_flattening_error_accumulating_across_knots() {
        let a = Point::default();
        let b = Point::from_xy(5.875, 0.);
        let c = Point::from_xy(5.875, 7.875);
        let knots = [(a, 2.), (b, 3.), (c, 4.)];
        let restarts = [0., 2., 2.].map(|distance| Restart {
            distance,
            seed: 0,
            corner: false,
        });
        let edges = [(a, b), (b, c), (c, a)].map(|(p, q)| (p, q, q - p, (q - p).dot(q - p)));
        let s = ribbon_sections(&knots, &restarts, &edges).unwrap();
        assert!(s.entry_pitch);
        assert_eq!(&s.advances[..4], &[4.; 4]);
        assert_eq!(s.knots[2].0, Point::from_xy(5.875, 2.));
        let closing = edges[2].3.sqrt();
        assert!((s.advances.iter().sum::<f32>() - (14. + closing)).abs() < 0.001);

        let mut corners = restarts;
        corners[0].corner = true;
        corners[2].corner = true;
        let s = ribbon_sections(&knots, &corners, &edges).unwrap();
        assert!(!s.entry_pitch);
        assert!((s.advances.iter().sum::<f32>() - (13.75 + closing)).abs() < 0.001);
    }

    #[test]
    fn adjoining_spans_reaching_one_section_keep_its_distance_once() {
        let a = Point::from_xy(8192., 8192.);
        let b = Point::from_xy(8196., 8192. + 1. / 32.);
        let c = Point::from_xy(8196., 8200.);
        let knots = [(a, 2.), (b, 3.), (c, 4.)];
        // The first chord is just longer than a step. Its last sample
        // and the next restart are closer than one coordinate ULP.
        let restarts = [0., 0.00006, 0.03125].map(|distance| Restart {
            distance,
            seed: 0,
            corner: false,
        });
        let edges = [(a, b), (b, c), (c, a)].map(|(p, q)| (p, q, q - p, (q - p).dot(q - p)));
        let s = ribbon_sections(&knots, &restarts, &edges).unwrap();
        assert_eq!(s.knots.iter().filter(|k| k.0 == b).count(), 1);
        assert!(s.advances.iter().all(|&d| d > 0.));
        let length: f32 = edges.iter().map(|e| e.3.sqrt()).sum();
        assert!((s.advances.iter().sum::<f32>() - length).abs() < 0.001);
    }

    #[test]
    fn clipping_preserves_return_knots_and_resamples_visible_sections() {
        let a = Point::from_xy(0., 0.);
        let b = Point::from_xy(10., 0.);
        let c = Point::from_xy(10., 8.);
        let d = Point::from_xy(0., 8.);
        let knots = [(a, 2.), (b, 7.), (c, 0.), (d, 0.)];
        let restarts = [0., 2., 2., 0.].map(|distance| Restart {
            distance,
            seed: 0,
            corner: false,
        });
        let edges =
            [(a, b), (b, c), (c, d), (d, a)].map(|(p, q)| (p, q, q - p, (q - p).dot(q - p)));
        let s = ribbon_sections(&knots, &restarts, &edges).unwrap();
        assert!(s.entry_pitch);
        assert_eq!(s.knots[1], (Point::from_xy(4., 0.), 4.));
        assert_eq!(s.knots[2], (Point::from_xy(8., 0.), 6.));
        assert_eq!(&s.knots[3..], &knots[1..]);
        assert_eq!(s.advances, [4., 4., 2., 8., 10., 8.]);
    }

    #[test]
    fn ribbon_inflection_only_bows_wide_regular_spans() {
        let axis = Point::from_xy(1., 0.);
        let side = Point::from_xy(0.96, 0.24);
        let opposite = Point::from_xy(0.96, -0.24);
        let zero = Point::default();
        assert_eq!(ribbon_bow(side, opposite, axis, 4., 60.), zero);
        assert_eq!(ribbon_bow(side, side, axis, 4., 30.), zero);
        assert_eq!(ribbon_bow(side, side, axis, 2., 60.), zero);
        assert_eq!(ribbon_bow(side, zero, axis, 4., 60.), zero);
        let bow = ribbon_bow(side, side, axis, 4., 60.);
        assert_eq!(
            side + Point::from_xy(bow.x * 0.25, bow.y * 0.25),
            section_normal(side, axis)
        );
        let partial = ribbon_bow(side, side, axis, 4., 40.);
        assert!(partial.y < 0. && partial.y > bow.y);
    }

    #[test]
    fn sampled_ribbon_contracts_on_turns_and_reversals() {
        let x = Point::from_xy(1., 0.);
        let y = Point::from_xy(0., 1.);
        assert_eq!(section_normal(x, x), x);
        assert_eq!(section_normal(x, y), Point::from_xy(0.5, 0.5));
        assert_eq!(section_normal(y, x), section_normal(x, y));
        assert_eq!(section_normal(x, Point::from_xy(-1., 0.)), Point::default());
    }

    #[test]
    fn ribbon_turn_bridges_tip_edges_without_rounding_the_corner() {
        let start = Point::from_xy(1., 0.);
        let end = Point::from_xy(0., 1.);
        let mut previous = start;
        sweep_normals(start, end, 12., |n| {
            assert!((n.x + n.y - 1.).abs() < 0.00001);
            assert!((n - previous).length() * 12. <= 0.501);
            previous = n;
        });
        assert!((end - previous).length() * 12. <= 0.501);
        sweep_normals(start, start, 12., |_| panic!("no join on a straight run"));
    }

    #[test]
    fn ribbon_outer_edge_projects_back_to_the_centerline() {
        assert_eq!(ribbon_row_offset(2., 0.25, 4.), 1.);
        assert_eq!(ribbon_row_offset(-2., -0.25, -4.), -1.);
        assert_eq!(ribbon_row_offset(2., 0.25, -4.), 2.);
        assert_eq!(ribbon_row_offset(2., 0., 12.), 2.);
        assert_eq!(ribbon_row_offset(2., 0.25, 2.), 2.);
    }

    #[test]
    fn short_stamp_chord_keeps_the_incoming_heading_only_on_a_smooth_bend() {
        let start = Point::default();
        let join = Point::from_xy(2., 0.);
        let incoming = Point::from_xy(1., 0.);
        for (v, expected) in [
            (Point::from_xy(1.8, 0.02), incoming),
            (Point::from_xy(0., 1.), Point::from_xy(0., 1.)),
        ] {
            let len = v.length();
            let edges = [(start, join, join, 4.), (join, join + v, v, len * len)];
            let dir = Point::from_xy(v.x / len, v.y / len);
            assert_eq!(dab_tangent(&edges, 1, dir, 0.5, len), expected);
        }
    }

    #[test]
    fn stamp_heading_blends_only_at_smooth_joins() {
        let axis = Point::from_xy(1., 0.);
        let origin = Point::default();
        let edge = |v: Point| (origin, v, v, v.x * v.x + v.y * v.y);
        let mut edges = [edge(axis), edge(Point::from_xy(2., 0.05))];
        assert_eq!(dab_tangent(&edges, 0, axis, 0.5, 1.), axis);
        let incoming = dab_tangent(&edges, 0, axis, 1., 1.);
        let len = edges[1].3.sqrt();
        let outgoing = dab_tangent(&edges, 1, Point::from_xy(2. / len, 0.05 / len), 0., len);
        assert!((incoming - outgoing).length() < 1e-6);
        assert!(dab_direction(incoming).y > 0.);
        edges[1] = edge(Point::from_xy(0., 1.));
        assert_eq!(dab_tangent(&edges, 0, axis, 1., 1.), axis);
    }

    #[test]
    fn variable_tips_have_pixel_minimum_spacing_and_integer_degree_rotation() {
        assert_eq!(TipOrder(1).dab(2, 10., 0.04).2, 1.);
        let axis = Point::from_xy(1., 0.);
        assert_eq!(dab_direction(Point::from_xy(1., 0.008)), axis);
        let dir = dab_direction(Point::from_xy(1., 0.009));
        assert!((dir.y - 1_f32.to_radians().sin()).abs() < 1e-6);
    }

    #[test]
    fn aliased_color_stamp_preserves_discrete_alpha() {
        let mut tip = tiny_skia::Pixmap::new(4, 8).unwrap();
        for (i, p) in tip.data_mut().as_chunks_mut::<4>().0.iter_mut().enumerate() {
            p[3] = [0, 63, 127, 255][i % 4];
        }
        let mut canvas = tiny_skia::Pixmap::new(12, 12).unwrap();
        let matrix = dab_transform(
            Point::from_xy(6., 6.),
            Point::from_xy(0.8, 0.6),
            0.875,
            4.,
            8.,
        );
        canvas.draw_pixmap(0, 0, tip.as_ref(), &dab_paint(), matrix, None);
        let alpha: Vec<_> = canvas
            .data()
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| p[3])
            .collect();
        assert!(alpha.contains(&63) && alpha.contains(&127));
        assert!(alpha.iter().all(|v| matches!(v, 0 | 63 | 127 | 255)));
    }

    #[test]
    fn stamp_center_and_long_axis_follow_the_contour() {
        let center = Point::from_xy(20., 30.);
        let m = dab_transform(center, Point::from_xy(0., 1.), 2., 4., 10.);
        let mut p = Point::from_xy(2., 5.);
        m.map_point(&mut p);
        assert_eq!(p, center);
        let mut top = Point::from_xy(2., 0.);
        m.map_point(&mut top);
        assert_eq!(top, Point::from_xy(30., 30.));
    }

    #[test]
    fn winding_rays_retain_distant_right_edges_and_probe_margin() {
        let bounds = tiny_skia::Rect::from_xywh(2., 3., 6., 4.).unwrap();
        let test = |x, y| {
            let p = Point::from_xy(x, y);
            can_occlude(bounds, &(p, p, Point::default(), 0.))
        };
        assert!(test(100., 5.));
        assert!(test(2., 7.007));
        assert!(!test(1., 5.));
        assert!(!test(3., 7.1));
    }

    #[test]
    fn tip_sequence_restarts_for_each_contour() {
        for seed in [1, 0x80000001] {
            let mut order = TipOrder(seed);
            assert_eq!(
                std::array::from_fn::<_, 5, _>(|_| order.next(2)),
                [1, 0, 1, 1, 1]
            );
        }
    }

    #[test]
    fn random_tip_advances_four_effectors_and_scales_spacing() {
        let mut order = TipOrder(1);
        let (index, size, pitch) = order.dab(4, 100., 0.1);
        assert_eq!(index, 1);
        assert!((size - 51.44392).abs() < 0.001);
        assert!((pitch - 4.941).abs() < 0.002);
        assert_eq!(order.next(4), 2);
    }

    #[test]
    fn pressure_curve_scales_above_minimum_width() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE BrushStyle(CanvasId,MainId,AntiAlias,StyleFlag,PatternStyle,SizeEffector);
            CREATE TABLE BrushPatternStyle(CanvasId,MainId,ImageIndex,ImageNumber,OrderType,Reverse2);
            CREATE TABLE BrushPatternImage(CanvasId,MainId,Mipmap);
            CREATE TABLE BrushEffectorGraphData(CanvasId,MainId,ControlPoints,ControlDataSize,ControlNumber);
            INSERT INTO BrushStyle VALUES(2,8,0,114736,4,x'000000113e80000000000007');
            INSERT INTO BrushPatternStyle VALUES(2,4,x'0000000300000002',2,3,0);").unwrap();
        let points = [0_f64, 0., 0.5, 0., 1., 1.].map(f64::to_be_bytes).concat();
        c.execute(
            "INSERT INTO BrushEffectorGraphData VALUES(2,7,?,16,3)",
            [points],
        )
        .unwrap();
        let db = Database::from_connection(c).unwrap();
        assert!(Pattern::read(&db, 1, 8).unwrap().is_none());
        let (brush, p) = Pattern::find(&db, 2, [5, 5, 8].into_iter())
            .unwrap()
            .unwrap();
        assert_eq!(brush, 8);
        assert!(Pattern::find(&db, 2, [5, 5].into_iter()).unwrap().is_none());
        assert_eq!(p.ids, [3, 2]);
        assert_eq!(p.scale(0.), 0.25);
        assert!((p.scale(0.5) - 0.4375).abs() < 0.001);
        // The final lookup uses the last of 2048 samples on [0, 1).
        let t = 2047.0_f32 / 2048.;
        assert_eq!(p.scale(1.), 0.25 + 0.75 * t * t);
    }

    #[test]
    fn ribbon_pixel_center_selects_one_texel_and_keeps_the_join_row() {
        let hit = |center, normal, radius, row, index: usize| {
            let mut mask = [0; 16];
            mask[index] = 255;
            let tip = RasterImage::from_pixels(4, 4, PixelFormat::Gray8, mask).unwrap();
            let mut out = tiny_skia::Pixmap::new(1, 1).unwrap();
            stamp(
                &mut out.as_mut(),
                center,
                normal,
                radius,
                &tip,
                row,
                [0, 0, 0, 255],
            );
            out.data()[3] == 255
        };
        let span = |index| {
            hit(
                Point::from_xy(0.5, 0.25),
                Point::from_xy(1., 0.),
                0.5,
                RibbonRow::Span(0.25, 0.),
                index,
            )
        };
        // The pixel center projects to column 2 and a quarter pixel
        // down the stroke, one texture row beyond the sample.
        assert!(span(6));
        assert!(!span(2));
        assert!(!span(4));

        let join = |index| {
            hit(
                Point::from_xy(0.25, 0.25),
                Point::from_xy(0.5, 0.),
                1.,
                RibbonRow::Join(0.25),
                index,
            )
        };
        assert!(join(3));
        assert!(!join(2));
        assert!(!join(7));
    }

    #[test]
    fn ribbon_phase_selects_tip_row_and_clips_at_canvas_boundary() {
        let tip = RasterImage::from_pixels(2, 2, PixelFormat::Gray8, [255, 0, 0, 255]).unwrap();
        let mut out = tiny_skia::Pixmap::new(3, 3).unwrap();
        let ink = [0, 0, 0, 255];
        for (x, y, phase) in [(1., 0., 0.), (1., 1., 1.), (0., 2., 0.)] {
            stamp(
                &mut out.as_mut(),
                Point::from_xy(x, y),
                Point::from_xy(1., 0.),
                1.,
                &tip,
                RibbonRow::Join(phase),
                ink,
            );
        }
        assert_eq!(
            out.data()
                .as_chunks::<4>()
                .0
                .iter()
                .map(|p| p[3])
                .collect::<Vec<_>>(),
            [255, 0, 0, 0, 255, 0, 0, 0, 0]
        );
    }
}
