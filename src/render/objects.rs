use std::io::{Read, Seek};

use rusqlite::OptionalExtension;
use tiny_skia::{IntSize, Pixmap, Transform};

use crate::{
    ClipFile, Database, Error, Limits, PixelFormat, RasterImage, Result, TextLayerData,
    VectorDataSource,
};

use super::{WorkingSet, unsupported};

pub(super) struct LayerObjects {
    id: i64,
    vectors: Vec<VectorDataSource>,
    text: Option<TextLayerData>,
}

impl LayerObjects {
    pub(super) fn read(database: &Database, id: i64, limits: Limits) -> Result<Option<Self>> {
        let vectors = database.vector_data_sources(id, limits)?;
        let text = database.point_text_layer(id, limits)?.filter(|layer| {
            layer
                .objects()
                .iter()
                .any(|object| !object.text().trim().is_empty())
        });
        Ok((!vectors.is_empty() || text.is_some()).then_some(Self { id, vectors, text }))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn rasterize<R: Read + Seek>(
        &self,
        clip: &mut ClipFile<R>,
        database: &Database,
        dimensions: (u32, u32),
        origin: (i64, i64),
        offset: (i64, i64),
        dpi: f64,
        working: &mut WorkingSet,
    ) -> Result<RasterImage> {
        let (width, height) = dimensions;
        let size = IntSize::from_wh(width, height).ok_or(Error::OffsetOverflow)?;
        let mut pixels = working.canvas(width, height)?;
        pixels.fill(0);
        let mut pixmap = Pixmap::from_vec(pixels, size).ok_or(Error::OffsetOverflow)?;
        let offset = (
            offset
                .0
                .checked_sub(origin.0)
                .ok_or(Error::OffsetOverflow)?,
            offset
                .1
                .checked_sub(origin.1)
                .ok_or(Error::OffsetOverflow)?,
        );
        let transform = Transform::from_translate(offset.0 as f32, offset.1 as f32);
        let mut brushes = std::collections::BTreeMap::new();
        let has_aa = ["BrushStyle", "FillStyle"].iter().all(|table| {
            ["CanvasId", "MainId", "AntiAlias"]
                .iter()
                .all(|column| database.schema().has_column(table, column))
        }) && database.schema().has_column("BrushStyle", "StyleFlag");
        let mut text_offset = offset;
        let balloon_id = if self
            .text
            .as_ref()
            .is_some_and(|layer| layer.text_layer_type() == 1)
            && database
                .schema()
                .has_column("Layer", "VectorNormalBalloonIndex")
        {
            database.connection().query_row(
                "SELECT VectorNormalBalloonIndex FROM Layer WHERE MainId=?1",
                [self.id],
                |row| row.get::<_, Option<i64>>(0),
            )?
        } else {
            None
        };
        let stream_fill = if database.schema().has_column("Layer", "StreamLineIndex")
            && database
                .schema()
                .has_column("Layer", "VectorNormalFillIndex")
        {
            database
                .connection()
                .query_row(
                    "SELECT VectorNormalFillIndex FROM Layer WHERE MainId=?1 AND StreamLineIndex>0",
                    [self.id],
                    |r| r.get::<_, Option<i64>>(0),
                )
                .optional()?
                .flatten()
        } else {
            None
        };
        let taper = if stream_fill.is_some()
            && [
                "LayerId",
                "BrushStyleIndex",
                "InOutType",
                "UseIn",
                "UseOut",
                "OutRatio",
                "CanvasId",
            ]
            .iter()
            .all(|c| database.schema().has_column("StreamLine", c))
            && has_aa
        {
            database.connection().query_row(
                "SELECT s.OutRatio FROM StreamLine s JOIN BrushStyle b ON b.CanvasId=s.CanvasId AND b.MainId=s.BrushStyleIndex
                 WHERE s.LayerId=?1 AND s.InOutType=1 AND s.UseOut=1 AND s.UseIn=0 AND b.AntiAlias=0 AND s.OutRatio>0 AND s.OutRatio<=1",
                 [self.id],|r|r.get::<_,f32>(0)).optional()?
        } else {
            None
        };
        for source in &self.vectors {
            let data = clip.read_vector(database, source, clip.limits())?;
            if stream_fill == Some(source.id()) {
                for stroke in data.strokes() {
                    if !draw_stream_fill(&mut pixmap, stroke, transform) {
                        return unsupported(Some(self.id), "unsupported stream fill path");
                    }
                }
                continue;
            }
            if balloon_id == Some(source.id())
                && let Some(center) = balloon_center(&data)
            {
                text_offset = (
                    offset
                        .0
                        .checked_add(center.0)
                        .ok_or(Error::OffsetOverflow)?,
                    offset
                        .1
                        .checked_add(center.1)
                        .ok_or(Error::OffsetOverflow)?,
                );
            }
            let stats = super::vector::draw_vector(
                &mut pixmap.as_mut(),
                &data,
                transform,
                taper,
                |id, fill| {
                    if !has_aa {
                        return Ok(None);
                    }
                    let key = (source.canvas_id(), id, fill);
                    if let Some(&aa) = brushes.get(&key) {
                        return Ok(aa);
                    }
                    let aa = solid_frame_pen(database, key)?;
                    brushes.insert(key, aa);
                    Ok(aa)
                },
            )?;
            if stats.skipped != 0 {
                return unsupported(Some(self.id), "vector layer contains unsupported strokes");
            }
        }
        if !working.omit_text
            && let Some(layer) = &self.text
        {
            let text = super::text::TextRenderer::new(dpi);
            let stats =
                text.draw_layer(clip, database, &mut pixmap, layer, text_offset, working)?;
            working.cached_text_objects += stats.cached;
            working.font_text_objects += stats.drawn - stats.cached;
            working.substituted_font |= stats.substituted_font;
            if stats.skipped != 0 || stats.missing_glyphs != 0 {
                return unsupported(
                    Some(self.id),
                    "text layout or required glyphs are unavailable",
                );
            }
        }
        let mut pixels = pixmap.take();
        for pixel in pixels.as_chunks_mut::<4>().0 {
            let alpha = u32::from(pixel[3]);
            if (1..255).contains(&alpha) {
                for channel in &mut pixel[..3] {
                    *channel = ((u32::from(*channel) * 255 + alpha / 2) / alpha).min(255) as u8;
                }
            }
        }
        RasterImage::from_pixels(width, height, PixelFormat::Rgba8, pixels)
    }
}

// On a single-frame balloon, the saved text rectangle is relative to
// the center of its owning vector, including when a glyph cache is present.
fn balloon_center(data: &crate::VectorData) -> Option<(i64, i64)> {
    let mut frames = data.strokes().filter(|s| {
        s.is_closed()
            && s.kind() == Some(crate::VectorStrokeKind::Frame)
            && !super::vector::is_tail(*s)
    });
    let frame = frames.next()?;
    if frames.next().is_some() {
        return None;
    }
    let bounds = frame.bounds()?;
    Some((
        (i64::from(bounds.left()) + i64::from(bounds.right())).div_euclid(2),
        (i64::from(bounds.top()) + i64::from(bounds.bottom())).div_euclid(2),
    ))
}

// Only the observed solid brush and hard-edged fill were measured.
fn solid_frame_pen(
    database: &Database,
    key: (i64, u32, u32),
) -> Result<Option<super::balloon::Pen>> {
    let flat = if database.schema().has_column("BrushStyle", "ThicknessBase") {
        "COALESCE(b.StyleFlag=118856 AND b.ThicknessBase=0.5,0)"
    } else {
        "0"
    };
    let dynamics = if database.schema().has_column("BrushStyle", "SizeEffector") {
        "CASE WHEN length(b.SizeEffector)=32 THEN b.SizeEffector END"
    } else {
        "NULL"
    };
    let sql=format!("SELECT b.AntiAlias, {flat}, {dynamics} FROM BrushStyle b JOIN FillStyle f ON f.CanvasId=b.CanvasId
         WHERE b.CanvasId=?1 AND b.MainId=?2 AND f.MainId=?3
         AND b.StyleFlag IN (49152,114688,116224,118856) AND f.AntiAlias=0 AND b.AntiAlias BETWEEN 0 AND 3");
    Ok(database
        .connection()
        .query_row(&sql, key, |r| {
            let flat = r.get(1)?;
            Ok(super::balloon::Pen {
                aa: r.get(0)?,
                flat,
                dynamics: if flat {
                    r.get::<_, Option<Vec<u8>>>(2)?
                        .as_deref()
                        .and_then(super::balloon::SizeCurve::read)
                } else {
                    None
                },
            })
        })
        .optional()?)
}

// The fill paired with a stream-line stroke list has no pen radius.
// Both header generations store RGB words followed by a floating opacity.
fn draw_stream_fill(
    pixmap: &mut Pixmap,
    stroke: crate::VectorStroke<'_>,
    transform: Transform,
) -> bool {
    use tiny_skia::{FillRule, Paint, PathBuilder};
    let header = stroke.raw_header();
    if !matches!(
        (header.len(), stroke.layout().point_section_size()),
        (76, 72) | (80, 76)
    ) || stroke.layout().point_size() != 88
        || stroke.point_count() < 3
        || header[20..24] != 0x182u32.to_be_bytes()
    {
        return false;
    }
    let alpha = f64::from_be_bytes(header[64..72].try_into().unwrap());
    if !(0.0..=1.).contains(&alpha) {
        return false;
    }
    let mut paint = Paint::default();
    paint.set_color_rgba8(
        header[40],
        header[44],
        header[48],
        (alpha * 255.).round() as u8,
    );
    paint.anti_alias = false;
    let mut path = PathBuilder::new();
    for (i, p) in stroke.raw_points().as_chunks::<88>().0.iter().enumerate() {
        let x = f64::from_be_bytes(p[..8].try_into().unwrap());
        let y = f64::from_be_bytes(p[8..16].try_into().unwrap());
        if ![x, y]
            .iter()
            .all(|v| v.is_finite() && v.abs() < f64::from(i32::MAX / 4))
        {
            return false;
        }
        if i == 0 {
            path.move_to(x as f32, y as f32);
        } else {
            path.line_to(x as f32, y as f32);
        }
    }
    path.close();
    let Some(path) = path.finish() else {
        return false;
    };
    pixmap.fill_path(&path, &paint, FillRule::Winding, transform, None);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_pen_requires_matching_canvas_and_solid_styles() {
        let connection = rusqlite::Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE BrushStyle (CanvasId, MainId, StyleFlag, AntiAlias);
             CREATE TABLE FillStyle (CanvasId, MainId, AntiAlias);
             INSERT INTO BrushStyle VALUES (1,2,116224,0),(2,2,116224,3),(2,3,116224,4),(2,4,1,1),(2,5,118856,1),(2,6,114688,0);
             INSERT INTO FillStyle VALUES (1,5,0),(2,5,0),(2,6,1);",
            )
            .unwrap();
        let db = Database::from_connection(connection).unwrap();
        assert_eq!(
            solid_frame_pen(&db, (1, 2, 5)).unwrap().map(|p| p.aa),
            Some(0)
        );
        assert_eq!(
            solid_frame_pen(&db, (2, 2, 5)).unwrap().map(|p| p.aa),
            Some(3)
        );
        assert_eq!(
            solid_frame_pen(&db, (2, 5, 5)).unwrap().map(|p| p.aa),
            Some(1)
        );
        assert_eq!(
            solid_frame_pen(&db, (2, 6, 5)).unwrap().map(|p| p.aa),
            Some(0)
        );
        for key in [(3, 2, 5), (2, 3, 5), (2, 4, 5), (2, 2, 6)] {
            assert_eq!(solid_frame_pen(&db, key).unwrap().map(|p| p.aa), None);
        }
    }
}
