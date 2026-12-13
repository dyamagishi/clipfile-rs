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

fn parse(frame: &[u8], canvas: (u32, u32)) -> Option<Bounds> {
    if frame.len() != 184 {
        return None;
    }
    let word = |offset| u32::from_be_bytes(frame[offset..offset + 4].try_into().unwrap());
    let number = |offset| f64::from_be_bytes(frame[offset..offset + 8].try_into().unwrap());
    for (offset, expected) in [
        (0, 120),
        (4, 16),
        (8, 4),
        (12, 0),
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
    if width < 7 || height < 7 || number(40) != 1.0 || number(48) != 1.0 || number(56) != 0.0 {
        return None;
    }
    let quad: [[f64; 2]; 4] = std::array::from_fn(|i| [number(120 + i * 16), number(128 + i * 16)]);
    if quad
        .iter()
        .flatten()
        .any(|v| !v.is_finite() || v.fract() != 0.0)
    {
        return None;
    }
    let [left, top] = quad[0];
    let [right, bottom] = quad[3];
    if quad[1] != [right, top]
        || quad[2] != [left, bottom]
        || right - left != f64::from(width)
        || bottom - top != f64::from(height)
        || number(64) != (left + right) / 2.0
        || number(72) != (top + bottom) / 2.0
        || number(80) != f64::from(width) / 2.0
        || number(88) != f64::from(height) / 2.0
        || left < 0.0
        || top < 0.0
        || right > f64::from(canvas.0)
        || bottom > f64::from(canvas.1)
    {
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
mod tests {
    use super::*;

    fn frame(width: u32, height: u32, left: f64, top: f64) -> Vec<u8> {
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
