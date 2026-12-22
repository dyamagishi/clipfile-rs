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
                .any(|object| super::text::has_ink(object.text(), object.attributes()))
        });
        // Erasing the last stroke can remove the entire vector row.
        // Only a declared vector layer with an actual object table
        // represents an empty drawing. Missing chunks still fail on read.
        let empty_vector = vectors.is_empty()
            && text.is_none()
            && database.schema().table("VectorObjectList").is_some()
            && database
                .schema()
                .has_column("Layer", "DrawToRenderOffscreenType")
            && database.connection().query_row(
                "SELECT coalesce(DrawToRenderOffscreenType,0)=10 FROM Layer WHERE MainId=?1",
                [id],
                |row| row.get::<_, bool>(0),
            )?;
        Ok(
            (!vectors.is_empty() || text.is_some() || empty_vector).then_some(Self {
                id,
                vectors,
                text,
            }),
        )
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
        let mut text_renderer = super::text::TextRenderer::new(dpi);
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
        let taper = stream_taper(database, self.id)?;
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
            if balloon_id == Some(source.id()) {
                text_renderer.frames = data
                    .strokes()
                    .filter(|s| {
                        s.is_closed()
                            && s.kind() == Some(crate::VectorStrokeKind::Frame)
                            && !super::vector::is_tail(*s)
                    })
                    .map(|stroke| {
                        stroke
                            .bounds()
                            .map(|b| [b.left(), b.top(), b.right(), b.bottom()].map(i64::from))
                    })
                    .collect();
            }
            if has_aa
                && super::vector::ribbon::draw(
                    clip,
                    database,
                    source.canvas_id(),
                    &data,
                    &mut pixmap.as_mut(),
                    transform,
                    working,
                )?
            {
                continue;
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
            let stats =
                text_renderer.draw_layer(clip, database, &mut pixmap, layer, offset, working)?;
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
        let mut image = RasterImage::from_pixels(width, height, PixelFormat::Rgba8, pixels)?;
        apply_stream_expression(database, self.id, &mut image)?;
        Ok(image)
    }
}

// Converted line bursts retain the source brush RGB even on a two-ink
// monochrome vector layer. Reduce the completed fill and strokes together.
fn apply_stream_expression(database: &Database, id: i64, image: &mut RasterImage) -> Result<()> {
    if ["StreamLineIndex","LayerType","LayerColorTypeIndex","LayerColorTypeBlackChecked","LayerColorTypeWhiteChecked"]
        .iter().all(|c|database.schema().has_column("Layer",c))
        && database.connection().query_row(
            "SELECT EXISTS(SELECT 1 FROM Layer WHERE MainId=?1 AND LayerType=0 AND StreamLineIndex>0
             AND LayerColorTypeIndex=2 AND LayerColorTypeBlackChecked=1 AND LayerColorTypeWhiteChecked=1)",
            [id],|row|row.get::<_,bool>(0))?
    {
        super::expression::Preview::material_monochrome(128).apply_before_opacity(image);
    }
    Ok(())
}

// Stream lines can be saved without a fill object or even a FillStyle
// table. The taper depends only on their brush and StreamLine settings.
fn stream_taper(database: &Database, layer_id: i64) -> Result<Option<super::vector::Taper>> {
    let centered = if ["Kind", "BasePointType"]
        .iter()
        .all(|name| database.schema().has_column("StreamLine", name))
    {
        "CASE WHEN s.Kind=0 AND s.BasePointType=1 AND s.UseIn=1 AND s.UseOut=1 THEN 1 ELSE 0 END"
    } else {
        "0"
    };
    let hardness = if database.schema().has_column("BrushStyle", "Hardness") {
        "b.Hardness"
    } else {
        "NULL"
    };
    Ok(
        if database.schema().has_column("Layer", "StreamLineIndex")
            && ["MainId", "CanvasId", "AntiAlias"]
                .iter()
                .all(|c| database.schema().has_column("BrushStyle", c))
            && [
                "LayerId",
                "BrushStyleIndex",
                "InOutType",
                "UseIn",
                "UseOut",
                "InRatio",
                "OutRatio",
                "CanvasId",
            ]
            .iter()
            .all(|c| database.schema().has_column("StreamLine", c))
        {
            database.connection().query_row(
                &format!("SELECT CASE WHEN s.UseIn=1 THEN s.InRatio ELSE 0 END,
                        CASE WHEN s.UseOut=1 THEN s.OutRatio ELSE 0 END, {hardness}, {centered}
                 FROM StreamLine s JOIN BrushStyle b ON b.CanvasId=s.CanvasId AND b.MainId=s.BrushStyleIndex
                 WHERE s.LayerId=?1 AND EXISTS(SELECT 1 FROM Layer WHERE MainId=?1 AND StreamLineIndex>0) AND s.InOutType=1 AND b.AntiAlias=0
                 AND (s.UseIn=1 OR s.UseOut=1)
                 AND (s.UseIn=0 OR (s.UseIn=1 AND s.InRatio>0 AND s.InRatio<=1))
                 AND (s.UseOut=0 OR (s.UseOut=1 AND s.OutRatio>0 AND s.OutRatio<=1))"),
                [layer_id],
                |r| Ok(super::vector::Taper {
                    centered: r.get(3)?,
                    ratios: [r.get(0)?, r.get(1)?],
                    hardness: r.get::<_, Option<f32>>(2)?.unwrap_or(1.),
                }),
            ).optional()?
        } else {
            None
        },
    )
}

// A single frame provides the origin for center-relative text rectangles.
// Only the observed solid brush and hard-edged fill were measured.
pub(super) fn solid_frame_pen(
    database: &Database,
    key: (i64, u32, u32),
) -> Result<Option<super::balloon::Pen>> {
    let flat = if database.schema().has_column("BrushStyle", "ThicknessBase") {
        "COALESCE(b.StyleFlag IN (118856,119368,120392) AND b.ThicknessBase=0.5,0)"
    } else {
        "0"
    };
    let round = if database.schema().has_column("BrushStyle", "ThicknessBase") {
        "b.StyleFlag=114696 AND b.ThicknessBase BETWEEN 0.99 AND 1"
    } else {
        "0"
    };
    let dynamics = if database.schema().has_column("BrushStyle", "SizeEffector") {
        "CASE WHEN length(b.SizeEffector) IN (12,16,32,36) OR (b.StyleFlag=49152 AND length(b.SizeEffector)=20) THEN b.SizeEffector END"
    } else {
        "NULL"
    };
    let rotation = if database.schema().has_column("BrushStyle", "RotationBase") {
        "COALESCE(b.RotationBase,0)"
    } else {
        "0"
    };
    let sql=format!("SELECT b.AntiAlias, {flat}, {dynamics}, b.StyleFlag, {rotation} FROM BrushStyle b JOIN FillStyle f ON f.CanvasId=b.CanvasId
         WHERE b.CanvasId=?1 AND b.MainId=?2 AND f.MainId=?3
         AND (b.StyleFlag IN (49152,114688,116224,118856,119368,120392) OR ({round})) AND f.AntiAlias=0 AND b.AntiAlias BETWEEN 0 AND 3");
    let Some((aa, flat, bytes, flags, degrees)) = database
        .connection()
        .query_row(&sql, key, |r| {
            Ok((
                r.get(0)?,
                r.get::<_, bool>(1)?,
                r.get::<_, Option<Vec<u8>>>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, f64>(4)?,
            ))
        })
        .optional()?
    else {
        return Ok(None);
    };
    let bytes = bytes.as_deref().unwrap_or_default();
    use super::balloon::SizeCurve;
    let velocity = if flat { SizeCurve::read(bytes) } else { None };
    // This flat nib stores a secondary speed graph alongside the primary
    // pressure response. Use the first graph for the contour width.
    let source = if flat {
        if matches!((flags, bytes.len()), (119368 | 120392, 36) | (118856, 32))
            && velocity.is_some()
        {
            Some((
                f32::from_be_bytes(bytes[4..8].try_into().unwrap()),
                u32::from_be_bytes(bytes[8..12].try_into().unwrap()),
            ))
        } else {
            None
        }
    } else {
        SizeCurve::pressure_source(bytes)
    };
    let mut dynamics = if let Some((floor, graph)) = source
        && [
            "CanvasId",
            "MainId",
            "ControlNumber",
            "ControlDataSize",
            "ControlPoints",
        ]
        .iter()
        .all(|c| database.schema().has_column("BrushEffectorGraphData", c))
    {
        database.connection().query_row(
            "SELECT ControlPoints FROM BrushEffectorGraphData WHERE CanvasId=?1 AND MainId=?2 AND ControlDataSize=16 AND ControlNumber=?3 AND length(ControlPoints)=16*?3",
            (key.0, graph, if bytes.len()==20 {2} else {3}),
            |r| r.get::<_, Vec<u8>>(0),
        ).optional()?.and_then(|points| SizeCurve::pressure_graph(floor, &points, flat, !flat && matches!(bytes.len(),16|20))).or(velocity)
    } else {
        velocity
    };
    // The two-graph flat pen uses the local pressure width at a
    // pointed join. The extended style has another graph and does
    // not share this response.
    let pressure_tip = flat && flags == 118856 && bytes.len() == 32;
    if pressure_tip
        && aa == 1
        && let Some(SizeCurve::Pressure { speed_limit, .. }) = &mut dynamics
    {
        let graph = u32::from_be_bytes(bytes[16..20].try_into().unwrap());
        let floor = f32::from_be_bytes(bytes[20..24].try_into().unwrap());
        *speed_limit=database.connection().query_row(
            "SELECT ControlPoints FROM BrushEffectorGraphData WHERE CanvasId=?1 AND MainId=?2 AND ControlDataSize=16 AND ControlNumber=4 AND length(ControlPoints)=64",
            (key.0,graph), |r|r.get::<_,Vec<u8>>(0),
        ).optional()?.and_then(|points|super::balloon::SpeedLimit::read(floor,&points));
    }
    Ok(Some(super::balloon::Pen {
        aa,
        flat,
        angle: if flat && degrees.is_finite() {
            ((degrees % 180.).to_radians()) as f32
        } else {
            0.
        },
        dynamics,
        pressure_tip,
    }))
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
    fn stream_brush_color_is_reduced_only_for_monochrome_vectors() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE Layer(MainId, LayerType, StreamLineIndex, LayerColorTypeIndex, LayerColorTypeBlackChecked, LayerColorTypeWhiteChecked);
            INSERT INTO Layer VALUES(1,0,5,1,1,1),(2,0,0,2,1,1),(3,0,6,2,1,1);").unwrap();
        let db = Database::from_connection(c).unwrap();
        let pixels = vec![250, 248, 241, 255, 32, 34, 35, 255];
        let mut image = RasterImage::from_pixels(2, 1, PixelFormat::Rgba8, pixels.clone()).unwrap();
        for id in [1, 2] {
            apply_stream_expression(&db, id, &mut image).unwrap();
            assert_eq!(image.pixels(), pixels);
        }
        apply_stream_expression(&db, 3, &mut image).unwrap();
        assert_eq!(image.pixels(), [255, 255, 255, 255, 0, 0, 0, 255]);
    }

    #[test]
    fn brush_only_stream_preserves_the_leading_taper() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE Layer(MainId,StreamLineIndex);
            CREATE TABLE BrushStyle(MainId,CanvasId,AntiAlias);
            CREATE TABLE StreamLine(CanvasId,LayerId,BrushStyleIndex,InOutType,UseIn,UseOut,InRatio,OutRatio);
            INSERT INTO Layer VALUES(8,1),(9,0);
            INSERT INTO BrushStyle VALUES(2,1,0);
            INSERT INTO StreamLine VALUES(1,8,2,1,1,0,1.0,0.3),(1,9,2,1,1,0,1.0,0.3);").unwrap();
        let db = Database::from_connection(c).unwrap();
        assert_eq!(stream_taper(&db, 8).unwrap().unwrap().ratios, [1., 0.]);
        assert_eq!(stream_taper(&db, 9).unwrap(), None);
    }

    #[test]
    fn only_two_sided_parallel_streams_use_the_center_anchors() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE Layer(MainId,StreamLineIndex);
            CREATE TABLE BrushStyle(MainId,CanvasId,AntiAlias);
            CREATE TABLE StreamLine(CanvasId,LayerId,BrushStyleIndex,InOutType,UseIn,UseOut,InRatio,OutRatio,Kind,BasePointType);
            INSERT INTO Layer VALUES(1,1),(2,2),(3,3);
            INSERT INTO BrushStyle VALUES(4,1,0);
            INSERT INTO StreamLine VALUES
            (1,1,4,1,1,1,0.3,0.4,0,1),
            (1,2,4,1,1,1,0.3,0.4,1,1),
            (1,3,4,1,1,0,0.3,0.4,0,1);").unwrap();
        let db = Database::from_connection(c).unwrap();
        for id in 1..=3 {
            assert_eq!(stream_taper(&db, id).unwrap().unwrap().centered, id == 1);
        }
    }

    #[test]
    fn flat_pens_resolve_the_primary_graph_in_their_canvas() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE BrushStyle (CanvasId,MainId,StyleFlag,AntiAlias,ThicknessBase,SizeEffector);
             CREATE TABLE FillStyle (CanvasId,MainId,AntiAlias);
             CREATE TABLE BrushEffectorGraphData(CanvasId,MainId,ControlNumber,ControlDataSize,ControlPoints);
             INSERT INTO BrushStyle VALUES(1,1,120392,1,0.5,x'000000F13F000000000000093F8000000000000A3E8000003F0000003F8000000000000B');
             INSERT INTO FillStyle VALUES (1,2,0);"
        ).unwrap();
        let points: Vec<_> = [0., 0., 0.25, 0.75, 1., 1.]
            .into_iter()
            .flat_map(f64::to_be_bytes)
            .collect();
        c.execute(
            "INSERT INTO BrushEffectorGraphData VALUES(1,9,3,16,?1)",
            [points],
        )
        .unwrap();
        let db = Database::from_connection(c).unwrap();
        for (style, size) in [(119368, 36), (120392, 36), (118856, 32)] {
            db.connection()
                .execute(
                    "UPDATE BrushStyle SET StyleFlag=?1,SizeEffector=substr(SizeEffector,1,?2)",
                    [style, size],
                )
                .unwrap();
            let pen = solid_frame_pen(&db, (1, 1, 2)).unwrap().unwrap();
            assert!(matches!(
                pen.dynamics,
                Some(crate::render::balloon::SizeCurve::Pressure {
                    flat: true,
                    floor: 0.5,
                    control: [0.25, 0.75],
                    speed_taper: false,
                    speed_limit: None,
                })
            ));
        }
    }

    #[test]
    fn half_thickness_pen_with_spacing_flags_keeps_its_flat_nib() {
        let connection = rusqlite::Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE BrushStyle (CanvasId, MainId, StyleFlag, AntiAlias, ThicknessBase);
             CREATE TABLE FillStyle (CanvasId, MainId, AntiAlias);
             INSERT INTO BrushStyle VALUES (1,2,120392,1,0.5);
             INSERT INTO FillStyle VALUES (1,3,0);",
            )
            .unwrap();
        let db = Database::from_connection(connection).unwrap();
        let pen = solid_frame_pen(&db, (1, 2, 3)).unwrap().unwrap();
        assert!(pen.flat);
        assert_eq!(pen.aa, 1);
        assert_eq!(pen.angle, 0.);
    }

    #[test]
    fn only_flat_pens_apply_the_saved_nib_rotation() {
        let connection = rusqlite::Connection::open_in_memory().unwrap();
        connection.execute_batch(
            "CREATE TABLE BrushStyle (CanvasId, MainId, StyleFlag, AntiAlias, ThicknessBase, RotationBase);
             CREATE TABLE FillStyle (CanvasId, MainId, AntiAlias);
             INSERT INTO BrushStyle VALUES (1,1,118856,1,0.5,225),(1,2,118856,1,1,30);
             INSERT INTO FillStyle VALUES (1,3,0);"
        ).unwrap();
        let db = Database::from_connection(connection).unwrap();
        let pen = |id| solid_frame_pen(&db, (1, id, 3)).unwrap().unwrap();
        assert_eq!(pen(1).angle, std::f32::consts::FRAC_PI_4);
        assert_eq!(pen(2).angle, 0.);
    }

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
