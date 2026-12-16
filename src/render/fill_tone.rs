//! Recognizes the measured solid-fill primitive, independently of its render cache.

use crate::{Database, Layer, Result};
use rusqlite::{OptionalExtension, types::Value};

fn word(bytes: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn named(bytes: &[u8], offset: usize, name: &str) -> bool {
    word(bytes, offset) as usize == name.len()
        && bytes[offset + 4..offset + 4 + name.len() * 2]
            .as_chunks::<2>()
            .0
            .iter()
            .zip(name.bytes())
            .all(|(pair, expected)| *pair == [0, expected])
}

fn solid_layout(bytes: &[u8], circle: bool) -> bool {
    if bytes.len() != 300
        || word(bytes, 0) != 300
        || word(bytes, 4) != 2
        || !named(bytes, 8, "GradationData")
        || word(bytes, 38) != 80
        || !named(bytes, 122, "GradationSetting")
        || !named(bytes, 226, "GradationSettingAdd0001")
        || word(bytes, 276) != 20
    {
        return false;
    }
    // The measured solid selector retains an inactive two-stop gradient.
    // Its active color is repeated in the additional solid-color record.
    // Specified-density tone generation does not use that RGB value.
    let data = &bytes[42..122];
    for (offset, expected) in [
        (0, 24),
        (4, 28),
        (8, 2),
        (12, 16),
        (16, 1),
        (20, 3),
        (36, u32::MAX),
        (40, 1),
        (44, 0),
        (48, 0),
        (52, u32::MAX),
        (56, u32::MAX),
        (60, u32::MAX),
        (64, u32::MAX),
        (68, 2),
        (72, 32768),
        (76, 0),
    ] {
        if word(data, offset) != expected {
            return false;
        }
    }
    if bytes[66..78] != bytes[284..296]
        || bytes[66..78]
            .as_chunks::<4>()
            .0
            .iter()
            .any(|channel| channel.iter().any(|v| *v != channel[0]))
        || [word(bytes, 158), word(bytes, 162), word(bytes, 166)] != [0, 0, 1]
        || word(bytes, 280) != 1
        || word(bytes, 296) != 1
    {
        return false;
    }
    let geometry: [f64; 7] = std::array::from_fn(|i| {
        f64::from_be_bytes(bytes[170 + i * 8..178 + i * 8].try_into().unwrap())
    });
    if !circle {
        return geometry == [100., 100., 90., 128., 0., 128., 32.];
    }
    // A solid fill retains an inactive vertical gradient spanning the
    // selection bounds. Its position is not the origin of the dot screen.
    let [sx, sy, angle, x0, y0, x1, y1] = geometry;
    sx == 100.
        && sy == 100.
        && angle == 0.
        && x0 == x1
        && x0.is_finite()
        && y0.is_finite()
        && y1.is_finite()
        && y1 > y0
}

pub(super) fn calibrated(
    database: &Database,
    layer: &Layer,
    circle_dpi: Option<f64>,
) -> Result<bool> {
    let circle = circle_dpi.is_some();
    if layer.kind().raw() != 2
        || layer.is_folder()
        || layer.folder_flags() != 0
        || layer.is_clipped()
        || layer.opacity() != 256
        || layer.blend_mode().raw() != 0
        || !matches!(layer.visibility_flags(), 2 | 3)
        || !(layer.masking_flags() == 1 || circle && layer.masking_flags() == 0)
    {
        return Ok(false);
    }
    for (column, expected) in [
        ("DrawToRenderOffscreenType", 60),
        ("LayerOffsetX", 0),
        ("LayerOffsetY", 0),
        ("LayerRenderOffscrOffsetX", 0),
        ("LayerRenderOffscrOffsetY", 0),
    ] {
        if !database.schema().has_column("Layer", column) {
            return Ok(false);
        }
        let value: Value = database.connection().query_row(
            &format!("SELECT {column} FROM Layer WHERE MainId = ?1"),
            [layer.id()],
            |row| row.get(0),
        )?;
        if value != Value::Integer(expected) {
            return Ok(false);
        }
    }
    if database.schema().has_column("Layer", "SpecialRenderType") {
        let value: Value = database.connection().query_row(
            "SELECT SpecialRenderType FROM Layer WHERE MainId = ?1",
            [layer.id()],
            |row| row.get(0),
        )?;
        if !matches!(value, Value::Null | Value::Integer(0)) {
            return Ok(false);
        }
    }
    if !database.schema().has_column("Layer", "GradationFillInfo") {
        return Ok(false);
    }
    // Bound the read before SQLite copies a document-supplied blob.
    let bytes: Option<Vec<u8>> = database.connection().query_row(
        "SELECT GradationFillInfo FROM Layer WHERE MainId = ?1 AND typeof(GradationFillInfo) = 'blob' AND length(GradationFillInfo) = 300",
        [layer.id()], |row| row.get(0),
    ).optional()?;
    let dimensions: (f64, f64, f64) = database.connection().query_row(
        "SELECT CanvasWidth, CanvasHeight, CanvasResolution FROM Canvas WHERE MainId = ?1",
        [layer.canvas_id()],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let dimensions_ok = if circle {
        circle_dpi == Some(dimensions.2)
            && database
                .layer_mask_raster_source(layer.id())?
                .is_some_and(|mask| {
                    matches!(
                        (layer.masking_flags(), mask.attributes().default_fill()),
                        (0, 0) | (1, 1)
                    )
                })
    } else {
        dimensions == (256., 32., 72.)
    };
    Ok(dimensions_ok && bytes.as_deref().is_some_and(|b| solid_layout(b, circle)))
}
