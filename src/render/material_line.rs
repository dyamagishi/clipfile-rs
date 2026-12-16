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
pub(super) fn original_placement(
    db: &Database,
    id: i64,
    size: (u32, u32),
) -> Result<Option<super::texture::Placement>> {
    let frame:Option<Vec<u8>>=db.connection().query_row(
        "SELECT CASE WHEN length(ResizableImageInfo)=184 AND LayerOffsetX=0 AND LayerOffsetY=0 THEN ResizableImageInfo END FROM Layer WHERE MainId=?1",
        [id],|row|row.get(0))?;
    Ok(frame.and_then(|bytes| source_frame(&bytes, size)))
}

fn source_frame(frame: &[u8], size: (u32, u32)) -> Option<super::texture::Placement> {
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
    if (word(32), word(36)) != size
        || [scale.0, scale.1]
            .iter()
            .any(|v| !(0.25..=64.).contains(&v.abs()))
        || [120, 16, 4, u32::from(angle != 0.), 0, 0, 2, 2]
            .iter()
            .enumerate()
            .any(|(i, v)| word(i * 4) != *v)
        || [3, 1, 0, 1, 0, 0]
            .iter()
            .enumerate()
            .any(|(i, v)| word(96 + i * 4) != *v)
    {
        return None;
    }
    let quad = std::array::from_fn(|i| [num(120 + i * 16), num(128 + i * 16)]);
    let placement = oblique_frame(
        quad,
        size,
        scale,
        angle,
        [num(64), num(72)],
        [num(80), num(88)],
    )?;
    if angle == 0. && scale.0 >= 1. && scale.1 >= 1. {
        // Upright enlargements snap the two outer corners independently.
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

fn oblique_frame(
    quad: [[f64; 2]; 4],
    (width, height): (u32, u32),
    (sx, sy): (f64, f64),
    angle: f64,
    [cx, cy]: [f64; 2],
    pivot: [f64; 2],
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
    let reduction = if scale <= 0.25 {
        4
    } else if scale <= 0.5 {
        2
    } else {
        1
    };
    if !width.is_multiple_of(reduction) || !height.is_multiple_of(reduction) {
        return None;
    }
    let [x, y] = quad[0];
    // Quantize the axes at the chosen mip level. Multiplying already
    // rounded full-resolution axes shifts half-pixel ties after reduction.
    let axis = |v: f64| (v * f64::from(reduction) * 1e8).round() / 1e8;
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
    Some(super::texture::Placement::Oblique { inverse, reduction })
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
