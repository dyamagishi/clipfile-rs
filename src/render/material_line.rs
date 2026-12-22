use rusqlite::{params, types::Value};

use crate::{Database, RasterImage, Result};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Bounds {
    left: u32,
    top: u32,
    right: u32,
    bottom: u32,
}

impl Bounds {
    pub(super) fn monochrome_extent(self) -> Option<[usize; 4]> {
        let (w, h) = (self.right - self.left + 6, self.bottom - self.top + 6);
        if !matches!((w, h), (128, 63) | (256, 31) | (256, 63)) {
            return None;
        }
        Some([
            (self.left - 3) as usize,
            (self.top - 3) as usize,
            (self.right + 3) as usize,
            (self.bottom + 3) as usize,
        ])
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Stencil {
    Rect(Bounds),
    Rotated {
        origin: [f64; 2],
        axes: [f64; 2],
        extent: [f64; 2],
    },
}

pub(super) fn converted_bounds(database: &Database, layer_id: i64) -> Result<Option<Stencil>> {
    let frame:Option<Vec<u8>>=database.connection().query_row(
        "SELECT CASE WHEN length(ResizableImageInfo)=184 AND LayerOffsetX=0 AND LayerOffsetY=0 THEN ResizableImageInfo END FROM Layer WHERE MainId=?1",
        [layer_id],|row|row.get(0))?;
    Ok(frame.as_deref().and_then(converted_line_bounds))
}

/// Recognize only the measured identity image frame and full-canvas cache.
/// The original bitmap is not decoded or redrawn here.
pub(super) fn bounds(database: &Database, layer_id: i64, canvas_id: i64) -> Result<Option<Bounds>> {
    bounds_with_defaults(database, layer_id, canvas_id, false)
}

/// A full-size texture can cross canvas edges. Line stencils still require
/// their entire quad inside the cache and never use this fallback.
pub(super) fn texture_frame(
    db: &Database,
    layer: &crate::Layer,
    dimensions: (u32, u32),
) -> Result<Option<super::texture::Placement>> {
    let Some(frame) = checked_frame(db, layer.id(), layer.canvas_id(), true)? else {
        return Ok(None);
    };
    if frame.reduced || frame.canvas != dimensions {
        return Ok(None);
    }
    Ok(geometry(&frame.bytes, Some(dimensions)))
}

pub(super) fn monochrome_bounds(
    database: &Database,
    layer_id: i64,
    canvas_id: i64,
) -> Result<Option<Bounds>> {
    bounds_with_defaults(database, layer_id, canvas_id, true)
}

fn bounds_with_defaults(
    database: &Database,
    layer_id: i64,
    canvas_id: i64,
    native_default: bool,
) -> Result<Option<Bounds>> {
    let Some(CheckedFrame {
        bytes: frame,
        canvas: (width, height),
        reduced: default_reduction,
    }) = checked_frame(database, layer_id, canvas_id, native_default)?
    else {
        return Ok(None);
    };
    let bounds = parse(&frame, (width, height));
    if default_reduction
        && ((width, height) != (256, 32)
            || bounds
                != Some(Bounds {
                    left: 3,
                    top: 3,
                    right: 253,
                    bottom: 28,
                }))
    {
        return Ok(None);
    }
    Ok(bounds)
}

struct CheckedFrame {
    bytes: Vec<u8>,
    canvas: (u32, u32),
    reduced: bool,
}

fn checked_frame(
    database: &Database,
    layer_id: i64,
    canvas_id: i64,
    native_default: bool,
) -> Result<Option<CheckedFrame>> {
    for column in [
        "ResizableImageInfo",
        "UsePreviewColorType",
        "LayerOffsetX",
        "LayerOffsetY",
        "LayerRenderOffscrOffsetX",
        "LayerRenderOffscrOffsetY",
    ] {
        if !database.schema().has_column("Layer", column) {
            return Ok(None);
        }
    }
    let (frame, reduction, offsets): (Option<Vec<u8>>, Value, [Value; 4]) =
        database.connection().query_row(
            "SELECT CASE WHEN typeof(ResizableImageInfo)='blob' AND length(ResizableImageInfo)=184
                THEN ResizableImageInfo END, UsePreviewColorType,
                LayerOffsetX, LayerOffsetY, LayerRenderOffscrOffsetX, LayerRenderOffscrOffsetY
             FROM Layer WHERE MainId=?1",
            [layer_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    [row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?],
                ))
            },
        )?;
    let Some(frame) = frame else {
        return Ok(None);
    };
    let default_reduction = reduction == Value::Integer(1)
        && super::default_material_reduction_fields(database, layer_id)?;
    if (reduction != Value::Integer(0)
        && !(native_default && reduction == Value::Null)
        && !default_reduction)
        || offsets.iter().any(|v| *v != Value::Integer(0))
    {
        return Ok(None);
    }
    let (width, height, resolution): (f64, f64, f64) = database.connection().query_row(
        "SELECT CanvasWidth,CanvasHeight,CanvasResolution FROM Canvas WHERE MainId=?1",
        params![canvas_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    if resolution != 72.0
        || [width, height].iter().any(|value| {
            !value.is_finite()
                || value.fract() != 0.0
                || *value <= 0.0
                || *value > f64::from(u32::MAX)
        })
    {
        return Ok(None);
    }
    let (width, height) = (width as u32, height as u32);
    let Some(source) = database.layer_raster_source(layer_id)? else {
        return Ok(None);
    };
    if (
        source.attributes().bitmap_width(),
        source.attributes().bitmap_height(),
    ) != (width, height)
    {
        return Ok(None);
    }
    Ok(Some(CheckedFrame {
        bytes: frame,
        canvas: (width, height),
        reduced: default_reduction,
    }))
}

// Image layers can use fractional translations and non-integral scales at
// any document resolution. The saved quad is already in canvas pixels.
type OriginalPlacement = (super::texture::Placement, (i64, i64));

pub(super) fn original_placement(
    db: &Database,
    id: i64,
    size: (u32, u32),
    canvas: (u32, u32),
) -> Result<Option<OriginalPlacement>> {
    let (frame, x, y): (Option<Vec<u8>>, i32, i32) = db.connection().query_row(
        "SELECT CASE WHEN length(ResizableImageInfo)=184 THEN ResizableImageInfo END,
        LayerOffsetX, LayerOffsetY FROM Layer WHERE MainId=?1",
        [id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    Ok(frame
        .and_then(|bytes| placed_frame(&bytes, size, Some((canvas, (x, y)))))
        .map(|frame| (frame, (i64::from(x), i64::from(y)))))
}

fn source_frame(frame: &[u8], size: (u32, u32)) -> Option<super::texture::Placement> {
    placed_frame(frame, size, None)
}

// If the original tile is entirely outside the page, CSP snaps the
// copy containing the page center. Translate both axes before rounding:
// fractional repeats can change the snapped width as well as the origin.
fn repeat_corners(
    mut start: [f64; 2],
    mut end: [f64; 2],
    canvas: (u32, u32),
    offset: (i32, i32),
) -> ([f64; 2], [f64; 2]) {
    let min = [-f64::from(offset.0), -f64::from(offset.1)];
    let span = [f64::from(canvas.0), f64::from(canvas.1)];
    if (0..2).any(|i| end[i] <= min[i] || start[i] >= min[i] + span[i]) {
        for i in 0..2 {
            let period = end[i] - start[i];
            let shift = ((min[i] + 0.5 * span[i] - start[i]) / period).floor() * period;
            start[i] += shift;
            end[i] += shift;
        }
    }
    (start, end)
}

#[test]
fn recenter_only_disjoint_tiles_before_snapping_both_axes() {
    let tile = |x| repeat_corners([x, -4.], [x + 9.8, 5.8], (24, 38), (0, 0));
    assert_eq!(tile(-5.).0, [-5., -4.]);
    let (lo, hi) = tile(-14.);
    assert_eq!(lo.map(f64::round), [6., 16.]);
    assert_eq!(hi.map(f64::round), [15., 25.]);
}

fn rebase_mirror(
    inverse: &mut [[f64; 3]; 2],
    size: (u32, u32),
    canvas: (u32, u32),
    offset: (i32, i32),
) {
    let lengths = [size.0, size.1].map(f64::from);
    let starts = [offset.0, offset.1].map(|o| -f64::from(o));
    let spans = [canvas.0, canvas.1].map(f64::from);
    for (i, row) in inverse.iter_mut().enumerate() {
        let step = row[i];
        let start = (starts[i] - 0.5) * step + row[2] + 0.5;
        let end = start + spans[i] * step;
        if start <= 0. || end >= lengths[i] {
            let period = 2. * lengths[i];
            row[2] -= ((start + end) * 0.5 / period).round() * period;
        }
    }
}

#[test]
fn off_page_mirror_preserves_the_direction_of_each_axis() {
    let mut inv = [[-0.5, 0., 2.25], [0., -0.5, -5.75]];
    rebase_mirror(&mut inv, (10, 10), (40, 120), (0, 0));
    assert_eq!(inv, [[-0.5, 0., 2.25], [0., -0.5, 34.25]]);
}

fn rebase_rotated_mirror(
    inverse: &mut [[f64; 3]; 2],
    size: (u32, u32),
    quad: [[f64; 2]; 4],
    canvas: (u32, u32),
    offset: (i32, i32),
) {
    let span = [f64::from(canvas.0), f64::from(canvas.1)];
    let min = [-f64::from(offset.0), -f64::from(offset.1)];
    if !(0..2).any(|i| {
        quad.iter().all(|p| p[i] <= min[i]) || quad.iter().all(|p| p[i] >= min[i] + span[i])
    }) {
        return;
    }
    // Only negative runs need moving. Shifting positive runs back
    // through zero would introduce a new sample phase at the origin.
    let [x, y] = [0, 1].map(|i| min[i] + span[i] * 0.5 - 0.5);
    for (row, n) in inverse.iter_mut().zip([size.0, size.1]) {
        let period = 2. * f64::from(n);
        let center = x * row[0] + y * row[1] + row[2] + 0.5;
        if center < 0. {
            row[2] -= (center / period).round() * period;
        }
    }
}

#[test]
fn rotated_mirror_keeps_the_forward_axis_of_an_off_page_tile() {
    // A 10x10 tile at twice its size, with unit direction (-0.6, 0.8).
    // The page center maps to (10,-20) in source texels.
    let mut inv = [[-0.3, 0.4, -3.45], [-0.4, -0.3, -4.85]];
    let quad = [[-10., 0.], [-22., 16.], [-26., -12.], [-38., 4.]];
    rebase_rotated_mirror(&mut inv, (10, 10), quad, (20, 80), (0, 0));
    assert_eq!(inv[0][2], -3.45);
    assert!((inv[1][2] - 15.15).abs() < 1e-8);
    let original = inv;
    rebase_rotated_mirror(&mut inv, (10, 10), quad, (20, 80), (18, 10));
    assert_eq!(inv, original);
}

type PagePlacement = ((u32, u32), (i32, i32));
fn placed_frame(
    frame: &[u8],
    size: (u32, u32),
    page: Option<PagePlacement>,
) -> Option<super::texture::Placement> {
    if frame.len() != 184 {
        return None;
    }
    if let Some(placement) = geometry(frame, Some(size)) {
        return Some(placement);
    }
    let word = |i: usize| u32::from_be_bytes(frame[i..i + 4].try_into().unwrap());
    let num = |i: usize| f64::from_be_bytes(frame[i..i + 8].try_into().unwrap());
    let angle = num(56);
    let scale = (num(40), num(48));
    let upright = angle == 0.
        && scale.0 >= 1.
        && scale.1 >= 1.
        && [16, 20, 96, 108, 112, 116].map(word) == [0, 0, 0, 0, 1, 1];
    let min_scale = if word(16) == 1 { 0.1 } else { 0.25 };
    if (word(32), word(36)) != size
        || [scale.0, scale.1]
            .iter()
            .any(|v| !(min_scale..=64.).contains(&v.abs()))
        || !upright
            && !matches!(
                (word(16), word(20), word(96)),
                (0, 0, 1 | 3) | (1, 3 | 19, 0 | 1 | 3)
            )
        || [120, 16, 4, u32::from(angle != 0.), word(16), word(20), 2, 2]
            .iter()
            .enumerate()
            .any(|(i, v)| word(i * 4) != *v)
        || !((word(112), word(116)) == (0, 0)
            || (word(16), word(112), word(116)) == (1, 1, 1)
            || upright
            || (word(16), word(96), word(112), word(116)) == (0, 1, 1, 1)
                && angle == 0.
                && scale.0 > 0.
                && scale.1 > 0.
            || (word(16), word(96), word(112), word(116)) == (1, 3, 0, 1)
            || (word(16), word(20), word(96), word(112), word(116)) == (1, 19, 1, 0, 1))
        || [word(96), 1, 0, u32::from(!upright)]
            .iter()
            .enumerate()
            .any(|(i, v)| word(96 + i * 4) != *v)
    {
        return None;
    }
    let quad = std::array::from_fn(|i| [num(120 + i * 16), num(128 + i * 16)]);
    let mut center = [num(64), num(72)];
    let mut pivot = [num(80), num(88)];
    // A nonrepeating nearest-neighbor transform can retain a moved
    // pivot. Convert its destination to the geometric center before
    // validating all four corners against the original dimensions.
    if word(16) == 0 && word(96) == 1 && angle == 0. && scale.0 > 0. && scale.1 > 0. {
        let mid = [f64::from(size.0) / 2., f64::from(size.1) / 2.];
        center[0] += (mid[0] - pivot[0]) * scale.0;
        center[1] += (mid[1] - pivot[1]) * scale.1;
        pivot = mid;
    }
    let mut placement = oblique_frame(
        quad,
        size,
        scale,
        angle,
        center,
        pivot,
        (word(16) == 1).then(|| (word(96) == 1, word(20) == 19)),
        page,
    )?;

    // A mirrored pattern repeats after two tiles. Rebase an off-page
    // tile by whole pairs so that the facing direction is retained.
    if let Some((canvas, offset)) = page
        && (angle.abs() == 180. || angle % 90. != 0.)
        && scale.0 > 1.
        && scale.1 > 1.
        && let super::texture::Placement::Tiled {
            ref mut inverse,
            mirror: true,
            nearest: false,
            ..
        } = placement
    {
        if angle.abs() == 180. {
            rebase_mirror(inverse, size, canvas, offset);
        } else {
            rebase_rotated_mirror(inverse, size, quad, canvas, offset);
        }
    }

    if word(96) == 1 && word(20) != 19 && angle == 0. && scale.0 > 0. && scale.1 > 0. {
        // Corner coordinates may be a few ulps short of a half-pixel
        // after the center-to-corner transformation.
        let snap = |v: f64| ((v * 1e8).round() / 1e8).round();
        // Use the original transform for both enlargements and
        // reductions that still sample the full-resolution mip.
        let (start, end) = if word(16) == 1
            && scale.0 > 0.5
            && scale.1 > 0.5
            && let Some((canvas, offset)) = page
        {
            // The stored rectangle can round a corner to a half pixel.
            // Reconstruct it from the transform before snapping the tile.
            let half = [scale.0 * pivot[0], scale.1 * pivot[1]];
            let start = [center[0] - half[0], center[1] - half[1]];
            let end = [center[0] + half[0], center[1] + half[1]];
            repeat_corners(start, end, canvas, offset)
        } else {
            (quad[0], quad[3])
        };
        let [x, y] = start.map(snap);
        // Repetition uses complete texels of the reduced original. A
        // trailing odd row or column is discarded before corner rounding.
        let reduction = match placement {
            super::texture::Placement::Tiled { reduction, .. } => reduction,
            _ => 1,
        };
        let r = snap(end[0] - f64::from(size.0 % reduction) * scale.0);
        let b = snap(end[1] - f64::from(size.1 % reduction) * scale.1);
        if r <= x || b <= y {
            return None;
        }
        return Some(super::texture::Placement::Nearest {
            repeat: word(16) == 1,
            reduction,
            origin: (x as i64, y as i64),
            size: ((r - x) as u32, (b - y) as u32),
        });
    }
    if word(16) == 1 {
        return Some(placement);
    }
    if angle == 0. && scale.0 > 0.5 && scale.1 > 0.5 {
        // Upright sampling from the full-resolution source snaps both
        // corners independently, even when shrinking the destination.
        // Sampling outside the resulting rectangle must stay transparent.
        let [x, y] = quad[0].map(f64::round);
        let [r, b] = quad[3].map(f64::round);
        return Some(super::texture::Placement::Aligned {
            origin: (x as i64, y as i64),
            size: ((r - x) as u32, (b - y) as u32),
            swap_axes: false,
            reverse: (false, false),
            rotated: false,
        });
    }
    Some(placement)
}

fn geometry(frame: &[u8], texture: Option<(u32, u32)>) -> Option<super::texture::Placement> {
    if frame.len() != 184 {
        return None;
    }
    let word = |offset| u32::from_be_bytes(frame[offset..offset + 4].try_into().unwrap());
    let number = |offset| f64::from_be_bytes(frame[offset..offset + 8].try_into().unwrap());
    for (offset, expected) in [
        (0, 120),
        (4, 16),
        (8, 4),
        (12, u32::from(texture.is_some() && number(56) != 0.0)),
        (16, 0),
        (20, 0),
        (24, 2),
        (28, 2),
        (96, 3),
        (100, 1),
        (104, 0),
        (108, 1),
        (112, 0),
        (116, 0),
    ] {
        if word(offset) != expected {
            return None;
        }
    }
    let (width, height) = (word(32), word(36));
    let (sx, sy, angle) = (number(40), number(48), number(56));
    if width < 7
        || height < 7
        || match texture {
            Some(size) => {
                size != (width, height) || [sx, sy].iter().any(|v| !(0.25..=2.0).contains(&v.abs()))
            }
            None => sx != 1.0 || sy != 1.0 || angle != 0.0,
        }
    {
        return None;
    }
    let (w, h) = (sx * f64::from(width), sy * f64::from(height));
    let quad: [[f64; 2]; 4] = std::array::from_fn(|i| [number(120 + i * 16), number(128 + i * 16)]);
    let (swap_axes, dx, dy) = match angle {
        0.0 => (false, w, h),
        90.0 => (true, w, -h),
        -90.0 => (true, -w, h),
        180.0 | -180.0 => (false, -w, -h),
        _ => {
            return oblique_frame(
                quad,
                (width, height),
                (sx, sy),
                angle,
                [number(64), number(72)],
                [number(80), number(88)],
                None,
                None,
            );
        }
    };
    if quad
        .iter()
        .flatten()
        .any(|v| !v.is_finite() || v.fract() != 0.0)
    {
        return None;
    }
    // The quad starts at the transformed source origin, which may be
    // any of the four corners. Check the two basis vectors independently.
    let [x, y] = quad[0];
    let ([ux, uy], [vx, vy]) = if swap_axes {
        ([0., dx], [dy, 0.])
    } else {
        ([dx, 0.], [0., dy])
    };
    if quad[1] != [x + ux, y + uy]
        || quad[2] != [x + vx, y + vy]
        || quad[3] != [x + ux + vx, y + uy + vy]
        || w.abs() > f64::from(u32::MAX)
        || h.abs() > f64::from(u32::MAX)
        || number(64) != (x + quad[3][0]) / 2.
        || number(72) != (y + quad[3][1]) / 2.
        || number(80) != f64::from(width) / 2.
        || number(88) != f64::from(height) / 2.
        || x.abs() > f64::from(i32::MAX)
        || y.abs() > f64::from(i32::MAX)
    {
        return None;
    }
    Some(super::texture::Placement::Aligned {
        origin: (x as i64, y as i64),
        size: (w.abs() as u32, h.abs() as u32),
        swap_axes,
        reverse: (dx < 0., dy < 0.),
        rotated: angle != 0.0,
    })
}

#[allow(clippy::too_many_arguments)]
fn oblique_frame(
    quad: [[f64; 2]; 4],
    (width, height): (u32, u32),
    (sx, sy): (f64, f64),
    angle: f64,
    [cx, cy]: [f64; 2],
    pivot: [f64; 2],
    tiled: Option<(bool, bool)>,
    page: Option<PagePlacement>,
) -> Option<super::texture::Placement> {
    let (w, h) = (f64::from(width), f64::from(height));
    if !(-180.0..=180.0).contains(&angle)
        || pivot != [w / 2., h / 2.]
        || [cx, cy]
            .iter()
            .any(|v| !v.is_finite() || v.abs() > f64::from(i32::MAX))
    {
        return None;
    }
    let (sin, cos) = angle.to_radians().sin_cos();
    // CSP stores rounded basis vectors. Validate the whole parallelogram
    // against the controls before using the first corner as the anchor.
    let tolerance = 1e-8 * (1. + w.max(h));
    for (i, [x, y]) in quad.iter().copied().enumerate() {
        let u = if i & 1 == 0 { -w / 2. } else { w / 2. } * sx;
        let v = if i & 2 == 0 { -h / 2. } else { h / 2. } * sy;
        if !x.is_finite()
            || !y.is_finite()
            || (x - cx - u * cos + v * sin).abs() > tolerance
            || (y - cy - u * sin - v * cos).abs() > tolerance
        {
            return None;
        }
    }
    let scale = sx.abs().max(sy.abs());
    let reduction = if tiled.is_some() && scale <= 0.125 {
        8
    } else if scale <= 0.25 {
        4
    } else if scale <= 0.5 {
        2
    } else {
        1
    };
    if width < reduction
        || height < reduction
        || (tiled.is_none()
            && (!width.is_multiple_of(reduction) || !height.is_multiple_of(reduction)))
    {
        return None;
    }
    // Upright repeats snap both corners after discarding incomplete mip texels.
    // Half-pixel ties move toward positive infinity on either side of zero.
    let repeat = angle == 0. && tiled == Some((false, false)) && sx > 0. && sy > 0.;
    // Mirrored nearest-neighbor tiles also snap the far edge. Keep the
    // original tile as the anchor so the reflected runs retain their parity.
    let mirrored =
        angle == 0. && tiled == Some((true, true)) && sx > 0. && sy > 0. && reduction == 1;
    // Reversing a source axis changes the sign of its snapped span.
    // It does not alternate the orientation on subsequent repeats.
    let reversed =
        angle == 0. && tiled == Some((true, false)) && (sx < 0. || sy < 0.) && reduction == 1;
    // Nearest-neighbor mirrors round ties away from zero. A tile
    // spanning zero can gain a pixel even at unit scale.
    let snap = |v: f64| {
        if mirrored || reversed {
            v.round()
        } else if repeat && reduction == 1 {
            ((v * 1e8).round() / 1e8 + 0.5).floor()
        } else {
            (v + 0.5).floor()
        }
    };
    // Interpolated mirror tiles also repeat at the snapped extent.
    // A fractional excess of even half a pixel compounds on later runs.
    let enlarged_mirror = angle == 0. && tiled == Some((false, true)) && sx > 1. && sy > 1.;
    let ([x, y], (sx, sy)) = if repeat || mirrored || enlarged_mirror || reversed {
        let (w, h) = (width - width % reduction, height - height % reduction);
        let end = [
            quad[3][0] - f64::from(width - w) * sx,
            quad[3][1] - f64::from(height - h) * sy,
        ];
        // A saved corner can be rounded to a half pixel even when the
        // center and scale put it just below the tie. Use both controls
        // for upright repeats at the original resolution.
        let (start, end) = if repeat && reduction == 1 {
            let half = [sx * pivot[0], sy * pivot[1]];
            ([cx - half[0], cy - half[1]], [cx + half[0], cy + half[1]])
        } else {
            (quad[0], end)
        };
        // The reduced tile repeats at its complete-texel extent, even
        // when skipping several periods to reach the page.
        let (start, end) = if repeat && let Some((canvas, offset)) = page {
            repeat_corners(start, end, canvas, offset)
        } else {
            (start, end)
        };
        let [x, y] = start.map(snap);
        (
            [x, y],
            (
                (snap(end[0]) - x) / f64::from(w),
                (snap(end[1]) - y) / f64::from(h),
            ),
        )
    } else if angle.abs() == 90.
        && reduction > 1
        && tiled == Some((false, false))
        && sx > 0.
        && sy > 0.
        && let Some((canvas, offset)) = page
    {
        // For a quarter turn, first choose the copy at page center
        // using the unreduced tile. Only then drop the odd mip edges.
        let (lo, hi) = repeat_corners(
            [quad[0][0].min(quad[3][0]), quad[0][1].min(quad[3][1])],
            [quad[0][0].max(quad[3][0]), quad[0][1].max(quad[3][1])],
            canvas,
            offset,
        );
        let origin = if angle > 0. {
            [hi[0], lo[1]]
        } else {
            [lo[0], hi[1]]
        };
        let origin = if origin == quad[0] {
            origin
        } else {
            // Quantize only the rebased copy, preserving existing subpixel
            // positions when the source tile already crosses the canvas.
            origin.map(|v| ((v * 1e8).round() / 1e8).floor())
        };
        (origin, (sx, sy))
    } else {
        (quad[0], (sx, sy))
    };

    // Full-resolution upright repeats already have integral edges. Keep
    // their ratio intact until the inverse is truncated to fixed point.
    // Quantize the other axes at the chosen mip level. Multiplying already
    // rounded full-resolution axes shifts half-pixel ties after reduction.
    let axis = |v: f64| {
        if repeat && reduction == 1 {
            v
        } else {
            (v * f64::from(reduction) * 1e8).round() / 1e8
        }
    };
    let (ax, ay) = (axis(sx * cos), axis(sx * sin));
    let (bx, by) = (axis(-sy * sin), axis(sy * cos));
    let det = ax * by - ay * bx;
    if det == 0. {
        return None;
    }
    let inverse = [[by / det, -bx / det], [-ay / det, ax / det]].map(|[a, b]| {
        let c = (0.5 - x) * a + (0.5 - y) * b - 0.5;
        [a, b, c].map(|n| (n * 4294967296.).trunc() / 4294967296.)
    });
    if let Some((nearest, mirror)) = tiled {
        Some(super::texture::Placement::Tiled {
            inverse,
            reduction,
            nearest,
            mirror,
        })
    } else {
        Some(super::texture::Placement::Oblique { inverse, reduction })
    }
}

// Converted upright materials can straddle the canvas. The extraction
// stencil is inset from the original quad, not the visible canvas edge.
fn converted_line_bounds(frame: &[u8]) -> Option<Stencil> {
    if frame.len() != 184 {
        return None;
    }
    let word = |i: usize| u32::from_be_bytes(frame[i..i + 4].try_into().unwrap());
    let num = |i: usize| f64::from_be_bytes(frame[i..i + 8].try_into().unwrap());
    if word(16) != 0 || num(40) <= 0. || num(48) <= 0. {
        return None;
    }
    source_frame(frame, (word(32), word(36)))?;
    if num(56) != 0. {
        let (sin, cos) = num(56).to_radians().sin_cos();
        let extent = [num(40) * f64::from(word(32)), num(48) * f64::from(word(36))];
        return extent.iter().all(|v| *v > 6.).then_some(Stencil::Rotated {
            origin: [num(120), num(128)],
            axes: [cos, sin],
            extent,
        });
    }
    let (l, t, r, b) = (
        num(120).round(),
        num(128).round(),
        num(168).round(),
        num(176).round(),
    );
    (r - l > 6. && b - t > 6.).then_some(Stencil::Rect(Bounds {
        left: (l + 3.) as u32,
        top: (t + 3.) as u32,
        right: (r - 3.) as u32,
        bottom: (b - 3.) as u32,
    }))
}

fn parse(frame: &[u8], canvas: (u32, u32)) -> Option<Bounds> {
    let super::texture::Placement::Aligned {
        origin: (left, top),
        size,
        ..
    } = geometry(frame, None)?
    else {
        return None;
    };
    let right = left + i64::from(size.0);
    let bottom = top + i64::from(size.1);
    if left < 0 || top < 0 || right > i64::from(canvas.0) || bottom > i64::from(canvas.1) {
        return None;
    }
    // The native valid stencil is relative to the image quad, rather than
    // the full-canvas render cache. Width/posterization run before this clip.
    Some(Bounds {
        left: left as u32 + 3,
        top: top as u32 + 3,
        right: right as u32 - 3,
        bottom: bottom as u32 - 3,
    })
}

pub(super) fn clip_stencil(image: &mut RasterImage, stencil: Stencil) {
    match stencil {
        Stencil::Rect(bounds) => clip(image, bounds),
        Stencil::Rotated {
            origin: [left, top],
            axes: [cos, sin],
            extent: [w, h],
        } => {
            let width = image.width() as usize;
            for (i, mut p) in image.rgba8_pixels_mut().unwrap().enumerate() {
                let x = (i % width) as f64 + 0.5 - left;
                let y = (i / width) as f64 + 0.5 - top;
                let u = x * cos + y * sin;
                let v = y * cos - x * sin;
                if u < 3. || v < 3. || u >= w - 3. || v >= h - 3. {
                    p.r = 0;
                    p.g = 0;
                    p.b = 0;
                    p.a = 0;
                }
            }
        }
    }
}

pub(super) fn clip(image: &mut RasterImage, bounds: Bounds) {
    let width = image.width() as usize;
    for (index, mut pixel) in image.rgba8_pixels_mut().unwrap().enumerate() {
        let x = (index % width) as u32;
        let y = (index / width) as u32;
        if x < bounds.left || x >= bounds.right || y < bounds.top || y >= bounds.bottom {
            pixel.r = 0;
            pixel.g = 0;
            pixel.b = 0;
            pixel.a = 0;
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(in crate::render) fn frame(width: u32, height: u32, left: f64, top: f64) -> Vec<u8> {
        let mut data = vec![0; 184];
        for (offset, value) in [
            (0, 120_u32),
            (4, 16),
            (8, 4),
            (24, 2),
            (28, 2),
            (32, width),
            (36, height),
            (96, 3),
            (100, 1),
            (108, 1),
        ] {
            data[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
        }
        let right = left + f64::from(width);
        let bottom = top + f64::from(height);
        for (offset, value) in [
            (40, 1.0_f64),
            (48, 1.0),
            (64, (left + right) / 2.0),
            (72, (top + bottom) / 2.0),
            (80, f64::from(width) / 2.0),
            (88, f64::from(height) / 2.0),
            (120, left),
            (128, top),
            (136, right),
            (144, top),
            (152, left),
            (160, bottom),
            (168, right),
            (176, bottom),
        ] {
            data[offset..offset + 8].copy_from_slice(&value.to_be_bytes());
        }
        data
    }

    #[test]
    fn converted_line_inset_precedes_canvas_clip() {
        let mut bytes = frame(40, 20, -10., 2.);
        assert_eq!(
            converted_line_bounds(&bytes),
            Some(Stencil::Rect(Bounds {
                left: 0,
                top: 5,
                right: 27,
                bottom: 19
            }))
        );
        bytes[168..176].copy_from_slice(&31f64.to_be_bytes());
        assert_eq!(converted_line_bounds(&bytes), None);
        assert_eq!(converted_line_bounds(&frame(6, 20, 0., 0.)), None);
    }

    #[test]
    fn material_offset_is_independent_of_source_quad() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE Layer(MainId,ResizableImageInfo,LayerOffsetX,LayerOffsetY)")
            .unwrap();
        c.execute(
            "INSERT INTO Layer VALUES(1,?1,19,-11)",
            [frame(6, 4, 0., 0.)],
        )
        .unwrap();
        let db = Database::from_connection(c).unwrap();
        let (_, offset) = original_placement(&db, 1, (6, 4), (16, 16))
            .unwrap()
            .unwrap();
        assert_eq!(offset, (19, -11));
        assert!(
            original_placement(&db, 1, (6, 5), (16, 16))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn mirrored_unit_tile_rounds_half_pixel_edges_away_from_zero() {
        let mut bytes = frame(6, 4, 1.5, -2.5);
        for (at, word) in [(16, 1u32), (20, 19), (96, 1), (112, 1), (116, 1)] {
            bytes[at..at + 4].copy_from_slice(&word.to_be_bytes());
        }
        let Some(crate::render::texture::Placement::Tiled { inverse, .. }) =
            source_frame(&bytes, (6, 4))
        else {
            panic!()
        };
        assert_eq!(inverse[0], [1., 0., -2.]);
        // -2.5..1.5 snaps to -3..2. The first and last halves of
        // the stretched run therefore sample different source rows.
        assert!((inverse[1][1] - 0.8).abs() < 1e-8);
        assert!((inverse[1][2] - 2.3).abs() < 1e-8);
    }

    #[test]
    fn reduced_quarter_turn_rebases_before_dropping_odd_texels() {
        // Full tile periods are 3.5 and 2.5. The copy containing (5,7)
        // starts at (6,6.5) before quantization to the mip grid.
        let Some(super::super::texture::Placement::Tiled {
            inverse, reduction, ..
        }) = oblique_frame(
            [[-1., -1.], [-1., 1.5], [-4.5, -1.], [-4.5, 1.5]],
            (5, 7),
            (0.5, 0.5),
            90.,
            [-2.75, 0.25],
            [2.5, 3.5],
            Some((false, false)),
            Some(((10, 14), (0, 0))),
        )
        else {
            panic!()
        };
        assert_eq!(reduction, 2);
        assert_eq!(inverse, [[0., 1., -6.], [-1., 0., 5.]]);
    }

    #[test]
    fn repeat_corner_uses_the_transform_before_half_pixel_rounding() {
        let Some(super::super::texture::Placement::Tiled { inverse, .. }) = oblique_frame(
            [[0., 0.5], [10.5, 0.5], [0., 11.], [10.5, 11.]],
            (7, 7),
            (1.5, 1.5),
            0.,
            [5.25, 5.74999995],
            [3.5, 3.5],
            Some((false, false)),
            None,
        ) else {
            panic!()
        };
        assert!((inverse[1][1] * 11. - 7.).abs() < 1e-6);
        assert_eq!(inverse[0][2], inverse[1][2]);
    }

    #[test]
    fn enlarged_mirrors_repeat_at_the_rounded_tile_extent() {
        let Some(super::super::texture::Placement::Tiled {
            inverse,
            mirror: true,
            nearest: false,
            ..
        }) = oblique_frame(
            [[0., 0.], [10.5, 0.], [0., 10.5], [10.5, 10.5]],
            (7, 7),
            (1.5, 1.5),
            0.,
            [5.25, 5.25],
            [3.5, 3.5],
            Some((false, true)),
            None,
        )
        else {
            panic!()
        };
        assert!((inverse[0][0] * 22. - 14.).abs() < 1e-6);
        assert!((inverse[1][1] * 22. - 14.).abs() < 1e-6);
    }

    #[test]
    fn reversed_nearest_tile_keeps_negative_scale_after_snapping() {
        let Some(super::super::texture::Placement::Tiled {
            inverse,
            mirror: false,
            nearest: true,
            ..
        }) = oblique_frame(
            [[9.3, 0.], [2.7, 0.], [9.3, 6.], [2.7, 6.]],
            (11, 10),
            (-0.6, 0.6),
            0.,
            [6., 3.],
            [5.5, 5.],
            Some((true, false)),
            None,
        )
        else {
            panic!()
        };
        assert!((inverse[0][0] * 6. + 11.).abs() < 1e-6);
        assert!((inverse[0][0] * 8. + inverse[0][2]).abs() < 0.5);
    }

    #[test]
    fn mirrored_nearest_shrink_snaps_both_edges() {
        let Some(super::super::texture::Placement::Tiled {
            inverse,
            mirror: true,
            nearest: true,
            ..
        }) = oblique_frame(
            [[1.7, 2.], [8.3, 2.], [1.7, 5.6], [8.3, 5.6]],
            (11, 6),
            (0.6, 0.6),
            0.,
            [5., 3.8],
            [5.5, 3.],
            Some((true, true)),
            None,
        )
        else {
            panic!()
        };
        assert!((inverse[0][0] * 6. - 11.).abs() < 1e-6);
        assert!((inverse[1][1] * 4. - 6.).abs() < 1e-6);
        assert!((inverse[0][2] + 3.25).abs() < 1e-6);
    }

    #[test]
    fn mirrored_tile_accepts_independent_axis_flags() {
        let mut bytes = frame(6, 4, 0., 0.);
        for (at, word) in [(16, 1u32), (20, 19), (96, 3), (112, 0), (116, 1)] {
            bytes[at..at + 4].copy_from_slice(&word.to_be_bytes());
        }
        assert!(matches!(
            source_frame(&bytes, (6, 4)),
            Some(crate::render::texture::Placement::Tiled {
                mirror: true,
                nearest: false,
                ..
            })
        ));
        bytes[96..100].copy_from_slice(&1u32.to_be_bytes());
        assert!(matches!(
            source_frame(&bytes, (6, 4)),
            Some(crate::render::texture::Placement::Tiled {
                mirror: true,
                nearest: true,
                ..
            })
        ));
    }

    #[test]
    fn reduced_repeat_snaps_only_complete_mip_texels() {
        let Some(super::super::texture::Placement::Tiled {
            inverse, reduction, ..
        }) = oblique_frame(
            [[0., 0.], [3.8, 0.], [0., 3.], [3.8, 3.]],
            (19, 15),
            (0.2, 0.2),
            0.,
            [1.9, 1.5],
            [9.5, 7.5],
            Some((false, false)),
            None,
        )
        else {
            panic!()
        };
        assert_eq!(reduction, 4);
        assert!((inverse[0][0] * 3. - 4.).abs() < 1e-7);
        assert!((inverse[1][1] * 2. - 3.).abs() < 1e-7);
    }

    #[test]
    fn off_page_repeat_uses_reduced_period_before_snapping() {
        let Some(super::super::texture::Placement::Tiled { inverse, .. }) = oblique_frame(
            [[0., -10.], [6.6, -10.], [0., -3.1], [6.6, -3.1]],
            (22, 23),
            (0.3, 0.3),
            0.,
            [3.3, -6.55],
            [11., 11.5],
            Some((false, false)),
            Some(((20, 10), (0, 0))),
        ) else {
            panic!()
        };
        // Center falls in [6.6,13.2] × [3.2,9.8] after discarding the odd row.
        assert!((inverse[0][0] * 6. - 11.).abs() < 1e-7);
        assert!((inverse[1][1] * 7. - 11.).abs() < 1e-7);
    }

    #[test]
    fn repeat_enlargement_snaps_the_far_corner_independently() {
        let Some(super::super::texture::Placement::Tiled { inverse, .. }) = oblique_frame(
            [[0.3, 0.6], [7.5, 0.6], [0.3, 6.], [7.5, 6.]],
            (4, 3),
            (1.8, 1.8),
            0.,
            [3.9, 3.3],
            [2., 1.5],
            Some((false, false)),
            None,
        ) else {
            panic!()
        };
        assert_eq!(inverse[0], [0.5, 0., -0.25]);
        assert!((inverse[1][1] - 0.6).abs() < 1e-8);
        assert!((inverse[1][2] + 0.8).abs() < 1e-8);
    }

    #[test]
    fn full_resolution_repeat_preserves_ratio_until_inverse_quantization() {
        let Some(super::super::texture::Placement::Tiled { inverse, .. }) = oblique_frame(
            [[0., 0.], [7., 0.], [0., 7.], [7., 7.]],
            (3, 3),
            (7. / 3., 7. / 3.),
            0.,
            [3.5, 3.5],
            [1.5, 1.5],
            Some((false, false)),
            None,
        ) else {
            panic!()
        };
        // At the middle pixel, truncating the inverse step and translation
        // leaves the sample just short of the second texel.
        let [a, _, c] = inverse[0];
        assert_eq!(((3. * a + c) * 256.).floor(), 255.);
    }

    #[test]
    fn disjoint_enlarged_repeat_snaps_the_copy_at_page_center() {
        let Some(super::super::texture::Placement::Tiled { inverse, .. }) = oblique_frame(
            [[-12., 1.], [-4.5, 1.], [-12., 8.5], [-4.5, 8.5]],
            (3, 3),
            (2.5, 2.5),
            0.,
            [-8.25, 4.75],
            [1.5, 1.5],
            Some((false, false)),
            Some(((24, 24), (0, 0))),
        ) else {
            panic!()
        };
        // Both axes move. The tile at the page center starts at
        // (10.5, 8.5) and ends at (18, 16) before snapping.
        for (row, axis, origin) in [(inverse[0], 0, 11.), (inverse[1], 1, 9.)] {
            assert!((row[axis] * 7. - 3.).abs() < 1e-8);
            assert!((row[2] + 0.5 + (origin - 0.5) * row[axis]).abs() < 1e-8);
        }
    }

    #[test]
    fn nearest_repeat_uses_transform_precision_at_half_pixel() {
        let mut bytes = frame(4, 2, 1.5, 0.);
        for (i, v) in [(16, 1u32), (20, 3), (96, 1)] {
            bytes[i..i + 4].copy_from_slice(&v.to_be_bytes());
        }
        for (i, v) in [
            (40, 1.25f64),
            (64, 3.99999998),
            (136, 6.49999996),
            (168, 6.49999996),
        ] {
            bytes[i..i + 8].copy_from_slice(&v.to_be_bytes());
        }
        assert!(matches!(
            super::placed_frame(&bytes, (4, 2), Some(((12, 12), (0, 0)))),
            Some(crate::render::texture::Placement::Nearest {
                repeat: true,
                origin: (1, 0),
                size: (5, 2),
                ..
            })
        ));
    }

    #[test]
    fn nearest_repeat_preserves_subpixel_origin_when_shrinking() {
        let mut bytes = frame(8, 4, 1.5, 0.);
        for (i, v) in [(16, 1u32), (20, 3), (96, 1)] {
            bytes[i..i + 4].copy_from_slice(&v.to_be_bytes());
        }
        // The serialized left corner rounded up to a half pixel.
        // The full transform places it just below that boundary.
        for (i, v) in [
            (40, 0.75f64),
            (48, 0.75),
            (64, 4.49999998),
            (72, 1.5),
            (136, 7.49999996),
            (160, 3.),
            (168, 7.49999996),
            (176, 3.),
        ] {
            bytes[i..i + 8].copy_from_slice(&v.to_be_bytes());
        }
        assert!(matches!(
            super::placed_frame(&bytes, (8, 4), Some(((16, 16), (0, 0)))),
            Some(crate::render::texture::Placement::Nearest {
                repeat: true,
                origin: (1, 0),
                size: (6, 3),
                reduction: 1
            })
        ));
    }

    #[test]
    fn nearest_material_with_both_axis_flags_stays_nonrepeating() {
        let mut bytes = frame(6, 4, 0., 0.);
        for index in [96, 112, 116] {
            bytes[index..index + 4].copy_from_slice(&1u32.to_be_bytes());
        }
        for (index, v) in [
            (40, 0.5f64),
            (48, 2.),
            (64, 1.),
            (72, 4.),
            (80, 2.),
            (136, 3.),
            (160, 8.),
            (168, 3.),
            (176, 8.),
        ] {
            bytes[index..index + 8].copy_from_slice(&v.to_be_bytes());
        }
        assert!(matches!(
            source_frame(&bytes, (6, 4)),
            Some(crate::render::texture::Placement::Nearest {
                repeat: false,
                size: (3, 8),
                ..
            })
        ));
    }

    #[test]
    fn interpolated_repeat_uses_the_declared_mirror_flag() {
        for (mode, expected) in [(3u32, false), (19, true)] {
            let mut bytes = frame(7, 5, 1., 2.);
            for (at, word) in [(16, 1), (20, mode), (116, 1)] {
                bytes[at..at + 4].copy_from_slice(&word.to_be_bytes());
            }
            assert!(
                matches!(source_frame(&bytes, (7,5)), Some(crate::render::texture::Placement::Tiled { nearest:false, mirror, .. }) if mirror == expected)
            );
        }
    }

    #[test]
    fn repeated_nearest_tiles_reduce_before_snapping_the_period() {
        let mut bytes = frame(5, 3, 0., 0.);
        for (at, word) in [(16, 1u32), (20, 3), (96, 1)] {
            bytes[at..at + 4].copy_from_slice(&word.to_be_bytes());
        }
        for (at, v) in [
            (40, 0.5f64),
            (48, 0.5),
            (64, 1.25),
            (72, 0.75),
            (136, 2.5),
            (160, 1.5),
            (168, 2.5),
            (176, 1.5),
        ] {
            bytes[at..at + 8].copy_from_slice(&v.to_be_bytes());
        }
        let placement = source_frame(&bytes, (5, 3)).unwrap();
        let image = crate::RasterImage::from_pixels(
            5,
            3,
            crate::PixelFormat::Rgba8,
            [
                0, 80, 160, 200, 255, 0, 80, 160, 200, 255, 255, 255, 255, 255, 255,
            ]
            .into_iter()
            .flat_map(|v| [v, v, v, 255])
            .collect::<Vec<u8>>(),
        )
        .unwrap();
        assert_eq!(
            [-1, 0, 1, 2].map(|x| placement.sample(&image, x, -1)[0]),
            [180, 40, 180, 40]
        );
    }

    #[test]
    fn nearest_tile_preserves_half_pixel_ties_after_transform_roundoff() {
        let mut bytes = frame(5, 4, 0., 0.);
        for (at, word) in [(16, 1u32), (20, 3), (96, 1)] {
            bytes[at..at + 4].copy_from_slice(&word.to_be_bytes());
        }
        let edge = 7.5_f64.next_down();
        for (at, v) in [
            (40, 1.5f64),
            (48, 1.5),
            (64, 3.75),
            (72, 3.),
            (136, edge),
            (160, 6.),
            (168, edge),
            (176, 6.),
        ] {
            bytes[at..at + 8].copy_from_slice(&v.to_be_bytes());
        }
        assert!(matches!(
            source_frame(&bytes, (5, 4)),
            Some(super::super::texture::Placement::Nearest { size: (8, 6), .. })
        ));
    }

    #[test]
    fn upright_reduction_snaps_the_extent_before_sampling() {
        let mut bytes = frame(8, 8, 0.4, -0.6);
        for (i, v) in [
            (40, 0.8f64),
            (48, 0.8),
            (64, 3.6),
            (72, 2.6),
            (136, 6.8),
            (160, 5.8),
            (168, 6.8),
            (176, 5.8),
        ] {
            bytes[i..i + 8].copy_from_slice(&v.to_be_bytes());
        }
        assert!(matches!(
            source_frame(&bytes, (8, 8)),
            Some(super::super::texture::Placement::Aligned {
                origin: (0, -1),
                size: (7, 7),
                rotated: false,
                ..
            })
        ));
    }

    #[test]
    fn upright_enlargement_rounds_both_destination_corners() {
        let mut bytes = frame(4, 4, 0.4, -0.6);
        for (i, v) in [
            (40, 1.6f64),
            (48, 1.6),
            (64, 3.6),
            (72, 2.6),
            (136, 6.8),
            (160, 5.8),
            (168, 6.8),
            (176, 5.8),
        ] {
            bytes[i..i + 8].copy_from_slice(&v.to_be_bytes());
        }
        for (filter, flags) in [(3u32, 0u32), (0, 1)] {
            bytes[96..100].copy_from_slice(&filter.to_be_bytes());
            bytes[108..112].copy_from_slice(&(1 - flags).to_be_bytes());
            for i in [112, 116] {
                bytes[i..i + 4].copy_from_slice(&flags.to_be_bytes());
            }
            assert!(matches!(
                source_frame(&bytes, (4, 4)),
                Some(super::super::texture::Placement::Aligned {
                    origin: (0, -1),
                    size: (7, 7),
                    rotated: false,
                    ..
                })
            ));
        }
    }

    #[test]
    fn original_material_accepts_fractional_translation_and_checks_last_corner() {
        let mut bytes = frame(16, 12, 0.25, -1.75);
        assert!(source_frame(&bytes, (16, 12)).is_some());
        assert!(source_frame(&bytes, (12, 16)).is_none());
        bytes[176..].copy_from_slice(&10.5f64.to_be_bytes());
        assert!(source_frame(&bytes, (16, 12)).is_none());
    }

    #[test]
    fn texture_quad_requires_consistent_dimensions_scale_and_center() {
        let mut f = frame(8, 8, -1., 2.);
        for (offset, value) in [
            (40, 1.5_f64),
            (48, 1.5),
            (64, 5.),
            (72, 8.),
            (136, 11.),
            (160, 14.),
            (168, 11.),
            (176, 14.),
        ] {
            f[offset..offset + 8].copy_from_slice(&value.to_be_bytes());
        }
        assert!(matches!(
            geometry(&f, Some((8, 8))),
            Some(super::super::texture::Placement::Aligned {
                origin: (-1, 2),
                size: (12, 12),
                ..
            })
        ));
        assert!(geometry(&f, None).is_none());
        assert!(geometry(&f, Some((7, 8))).is_none());
        for offset in [
            40, 48, 56, 64, 72, 80, 88, 120, 128, 136, 144, 152, 160, 168, 176,
        ] {
            let mut invalid = f.clone();
            invalid[offset..offset + 8].copy_from_slice(&0.125_f64.to_be_bytes());
            assert!(geometry(&invalid, Some((8, 8))).is_none());
        }
    }

    #[test]
    fn oblique_texture_validates_all_four_corners_against_angle_and_pivot() {
        let mut f = frame(10, 10, 0., 0.);
        f[15] = 1;
        f[56..64].copy_from_slice(&0.75_f64.atan().to_degrees().to_be_bytes());
        for (i, value) in [4_f64, -2., 12., 4., -2., 6., 6., 12.]
            .into_iter()
            .enumerate()
        {
            f[120 + 8 * i..128 + 8 * i].copy_from_slice(&value.to_be_bytes());
        }
        assert!(geometry(&f, Some((10, 10))).is_some());
        let mut pixels =
            RasterImage::from_pixels(10, 10, crate::PixelFormat::Rgba8, vec![255; 400]).unwrap();
        clip_stencil(&mut pixels, converted_line_bounds(&f).unwrap());
        let alpha = |x: usize, y: usize| pixels.pixels()[(y * 10 + x) * 4 + 3];
        assert_eq!(alpha(5, 5), 255);
        assert_eq!(alpha(3, 3), 0);
        assert_eq!(alpha(3, 4), 255);
        assert!(parse(&f, (20, 20)).is_none());
        for offset in [
            40, 48, 56, 64, 72, 80, 88, 120, 128, 136, 144, 152, 160, 168, 176,
        ] {
            for invalid in [0.125_f64, f64::NAN] {
                let mut changed = f.clone();
                changed[offset..offset + 8].copy_from_slice(&invalid.to_be_bytes());
                assert!(geometry(&changed, Some((10, 10))).is_none());
            }
        }
    }

    #[test]
    fn rotated_texture_requires_the_declared_angle_and_ordered_corners() {
        // A clockwise quarter turn of a non-square source. The destination
        // occupies [3,11) by [-1,9), but its first source corner is on the right.
        let mut f = frame(10, 8, 0., 0.);
        f[15] = 1;
        for (offset, value) in [
            (56, 90_f64),
            (64, 7.),
            (72, 4.),
            (120, 11.),
            (128, -1.),
            (136, 11.),
            (144, 9.),
            (152, 3.),
            (160, -1.),
            (168, 3.),
            (176, 9.),
        ] {
            f[offset..offset + 8].copy_from_slice(&value.to_be_bytes());
        }
        assert!(geometry(&f, Some((10, 8))).is_some());
        assert!(parse(&f, (32, 32)).is_none());
        for angle in [0., 45., 180., f64::NAN] {
            f[56..64].copy_from_slice(&angle.to_be_bytes());
            assert!(geometry(&f, Some((10, 8))).is_none());
        }
    }

    #[test]
    fn native_material_stencil_uses_image_extent_and_rejects_unknown_geometry() {
        // Anonymous Native minimum-image control: 7x7 at (128,64) leaves
        // exactly the one valid pixel (131,67), including after width5.
        let data = frame(7, 7, 128.0, 64.0);
        assert_eq!(
            parse(&data, (512, 256)),
            Some(Bounds {
                left: 131,
                top: 67,
                right: 132,
                bottom: 68
            })
        );
        assert!(parse(&data, (128, 64)).is_none());
        assert!(parse(&frame(6, 7, 0.0, 0.0), (512, 256)).is_none());
        assert!(parse(&frame(7, 7, -1.0, 0.0), (512, 256)).is_none());
        assert!(parse(&frame(7, 7, 0.5, 0.0), (512, 256)).is_none());
        for (offset, value) in [
            (40, 2.0_f64),
            (56, 0.25),
            (80, f64::NAN),
            (136, 136.0),
            (120, f64::INFINITY),
        ] {
            let mut future = data.clone();
            future[offset..offset + 8].copy_from_slice(&value.to_be_bytes());
            assert!(parse(&future, (512, 256)).is_none());
        }
        let mut future = data;
        future[100..104].copy_from_slice(&0_u32.to_be_bytes());
        assert!(parse(&future, (512, 256)).is_none());
        future[100..104].copy_from_slice(&1_u32.to_be_bytes());
        future[4..8].copy_from_slice(&99_u32.to_be_bytes());
        assert!(parse(&future, (512, 256)).is_none());
    }
}
