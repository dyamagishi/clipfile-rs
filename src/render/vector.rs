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

pub(super) fn draw_vector(
    pixmap: &mut PixmapMut<'_>,
    vector: &VectorData,
    transform: Transform,
) -> VectorRenderStats {
    let mut stats = VectorRenderStats::default();
    if !transform.is_valid() {
        stats.skipped = vector.stroke_count();
        return stats;
    }
    for stroke in vector {
        if draw_stroke(pixmap, stroke, transform).is_some() {
            stats.drawn += 1;
        } else {
            stats.skipped += 1;
        }
    }
    stats
}

fn draw_stroke(
    pixmap: &mut PixmapMut<'_>,
    stroke: VectorStroke<'_>,
    transform: Transform,
) -> Option<()> {
    let style = stroke.style()?;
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
    let mut previous = None;
    for point in std::iter::once(first).chain(points) {
        if let Some(source) = previous {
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
    let outline = paint(style.main_color(), style.opacity() * opacity_factor);
    if dot {
        if width == 0.0 {
            return None;
        }
        let dot = PathBuilder::from_circle(origin.x, origin.y, width / 2.0)?;
        checked_extent(&dot, 0.0, transform)?;
        pixmap.fill_path(&dot, &outline, FillRule::Winding, transform, None);
        return Some(());
    }

    let fill = if stroke.is_closed() {
        // The final record supplies the controls for the segment back to the first point.
        if matches!(curve, VectorCurveKind::Quadratic | VectorCurveKind::Cubic) {
            append_segment(&mut path, curve, previous?, origin)?;
        }
        path.close();
        style.frame_fill_color()
    } else {
        None
    };
    if fill.is_none() && width == 0.0 {
        return None;
    }
    let path = path.finish()?;
    checked_extent(&path, width / 2.0, transform)?;
    if let Some(color) = fill {
        pixmap.fill_path(
            &path,
            &paint(color, style.opacity()),
            FillRule::Winding,
            transform,
            None,
        );
    }
    if width > 0.0 {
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
        let stats = draw_vector(&mut pixmap.as_mut(), &vector, transform);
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
