#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ruby_uses_utf16_parent_range_and_reserves_the_outer_margin() {
        let mut data = Vec::new();
        for value in [1u32, 2, 1, 20] {
            data.extend(value.to_le_bytes());
        }
        for value in [
            13u16,
            50,
            0,
            0,
            0,
            2,
            1,
            'あ' as u16,
            'い' as u16,
            'F' as u16,
        ] {
            data.extend(value.to_le_bytes());
        }
        let mut bounds = [0., 0., 280., 200.];
        let runs = vertical_ruby(&data, "𠮷字\r\n次", &mut bounds, 100., &[(0, 12, 30.)]);
        assert_eq!(bounds[2], 230.);
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].reading, "あい");
        assert_eq!(runs[0].font, "F");
        assert_eq!(runs[0].bounds, [230., 100., 280., 200.]);
        data[4..8].copy_from_slice(&0u32.to_le_bytes());
        data[8..12].copy_from_slice(&3u32.to_le_bytes());
        let mut wide = [0., 0., 150., 200.];
        let distributed = vertical_ruby(&data, "𠮷字", &mut wide, 100., &[]);
        assert_eq!(distributed[0].bounds, [100., 0., 150., 200.]);
        assert_eq!(distributed[0].size, 50.);
        data[20..22].copy_from_slice(&(-40_i16).to_le_bytes());
        let mut shifted = [0., 20., 150., 220.];
        let run = vertical_ruby(&data, "𠮷字", &mut shifted, 100., &[]);
        assert_eq!(run[0].bounds, [100., 18., 150., 218.]);
        data.pop();
        assert!(vertical_ruby(&data, "𠮷字", &mut bounds, 100., &[]).is_empty());
    }

    fn attributes(direction: u32) -> Vec<u8> {
        let mut bounds = Vec::new();
        for edge in [100_i32, 200, 500, 700] {
            bounds.extend(edge.to_le_bytes());
        }
        let mut bytes = Vec::new();
        let font_size = 1200_u32.to_le_bytes();
        let direction = direction.to_le_bytes();
        for (tag, data) in [
            (31_u32, b"Example Japanese".as_slice()),
            (32, &font_size),
            (33, &direction),
            (34, &[0; 12]),
            (42, bounds.as_slice()),
        ] {
            bytes.extend(tag.to_le_bytes());
            bytes.extend((data.len() as u32).to_le_bytes());
            bytes.extend(data);
        }
        bytes
    }

    #[test]
    fn decodes_text_box_in_pixels_and_font_size_from_dpi() {
        let bytes = attributes(16);
        let style = decode_style(&bytes, "縦\r\n書き", 600.0, (5, -8)).unwrap();
        assert_eq!(style.bounds, [105.0, 192.0, 505.0, 692.0]);
        assert_eq!(style.font, "Example Japanese");
        assert_eq!(style.font_size, 100.0);
        assert!(style.vertical);
        assert_eq!(style.color, [0, 0, 0]);
    }

    #[test]
    fn decodes_style_buttons_independently_of_direction_and_smoothing() {
        let mut bytes = attributes(19);
        let style = decode_style(&bytes, "太字", 600., (0, 0)).unwrap();
        assert!(style.vertical && style.anti_alias);
        assert_eq!(style.style_flags & 3, 3);
        for word in [48u32, 4, 2] {
            bytes.extend(word.to_le_bytes());
        }
        let style = decode_style(&bytes, "太字", 600., (0, 0)).unwrap();
        assert!(!style.anti_alias);
    }

    #[test]
    fn decodes_horizontal_and_rejects_a_truncated_parameter() {
        let mut bytes = attributes(0);
        assert!(
            !decode_style(&bytes, "Horizontal", 72.0, (0, 0))
                .unwrap()
                .vertical
        );
        bytes.pop();
        assert!(decode_style(&bytes, "Horizontal", 72.0, (0, 0)).is_none());
    }

    #[cfg(feature = "build")]
    #[test]
    fn composites_saved_vertical_text_without_requiring_a_font() {
        use std::io::Cursor;

        use crate::{Limits, PixelFormat, RasterDocumentBuilder, RasterImage, RasterLayerOptions};
        use rusqlite::{Connection, MAIN_DB, params};

        let mut builder = RasterDocumentBuilder::new(2, 3, Limits::default()).unwrap();
        let ink = RasterImage::from_pixels(
            2,
            3,
            PixelFormat::Rgba8,
            [0, 0, 0, 255, 0, 0, 0, 0].repeat(3),
        )
        .unwrap();
        let layer = builder
            .add_layer(ink, RasterLayerOptions::new("synthetic text"))
            .unwrap();
        let mut clip = ClipFile::open(Cursor::new(builder.build().unwrap())).unwrap();
        let mut original = clip.open_database().unwrap();
        let bytes = original.connection_mut().serialize(MAIN_DB).unwrap();
        let mut connection = Connection::open_in_memory().unwrap();
        connection
            .deserialize_read_exact(MAIN_DB, &*bytes, bytes.len(), false)
            .unwrap();
        connection
            .execute_batch(
                "UPDATE Canvas SET CanvasWidth = 8, CanvasHeight = 8;
             ALTER TABLE Layer ADD COLUMN TextLayerType INTEGER;
             ALTER TABLE Layer ADD COLUMN TextLayerString BLOB;
             ALTER TABLE Layer ADD COLUMN TextLayerAttributes BLOB;",
            )
            .unwrap();
        let offscreen_id = 999_u32;
        assert_eq!(
            connection
                .execute(
                    "INSERT INTO Offscreen (MainId, CanvasId, LayerId, Attribute, BlockData)
                 SELECT ?1, o.CanvasId, o.LayerId, o.Attribute, o.BlockData
                 FROM Layer l JOIN Mipmap m ON l.LayerRenderMipmap = m.MainId
                 JOIN MipmapInfo i ON m.BaseMipmapInfo = i.MainId
                 JOIN Offscreen o ON i.Offscreen = o.MainId WHERE l.MainId = ?2",
                    params![offscreen_id, layer],
                )
                .unwrap(),
            1,
        );
        let bounds = [3_i32, 2, 5, 5].map(i32::to_le_bytes).concat();
        let mut attributes = Vec::new();
        for (tag, payload) in [
            (33_u32, 16_u32.to_le_bytes().as_slice()),
            (42, bounds.as_slice()),
            (50, offscreen_id.to_le_bytes().as_slice()),
        ] {
            attributes.extend(tag.to_le_bytes());
            attributes.extend((payload.len() as u32).to_le_bytes());
            attributes.extend(payload);
        }
        connection
            .execute(
                "UPDATE Layer SET LayerType = 0, LayerRenderMipmap = 0, TextLayerType = 0,
             TextLayerString = ?1, TextLayerAttributes = ?2 WHERE MainId = ?3",
                params!["縦書き".as_bytes(), attributes, layer],
            )
            .unwrap();
        let database = Database::from_connection(connection).unwrap();
        let rendered = clip
            .render_canvas_from_database(&database, 2, crate::RenderOptions::default())
            .unwrap();
        let control = crate::RenderState {
            omit_text: true,
            allow_caches: false,
            ..Default::default()
        };
        let empty = clip
            .render_with_database_and_fonts(
                &database,
                2,
                crate::RenderOptions::default(),
                None,
                Some(&control),
            )
            .unwrap();
        assert!(
            empty
                .image
                .pixels()
                .as_chunks::<4>()
                .0
                .iter()
                .all(|p| p[3] == 0)
        );
        let mut png = Cursor::new(Vec::new());
        rendered
            .image
            .into_dynamic_image()
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let decoded = image::load_from_memory(png.get_ref()).unwrap().into_rgba8();
        for y in 2..5 {
            assert_eq!(decoded.get_pixel(3, y).0, [0, 0, 0, 255]);
            assert_eq!(decoded.get_pixel(4, y).0[3], 0);
        }
    }

    fn parameter(bytes: &mut Vec<u8>, tag: u32, value: &[u8]) {
        bytes.extend(tag.to_le_bytes());
        bytes.extend((value.len() as u32).to_le_bytes());
        bytes.extend(value);
    }

    #[test]
    fn balloon_cache_wins_without_fonts_and_keeps_its_padded_origin() {
        // The local quad starts 1.5 px right and 0.5 px down. Round padding
        // up for the bitmap dimensions, but never subtract it from the anchor.
        let mut bytes = Vec::new();
        parameter(
            &mut bytes,
            42,
            &[-2i32, -1, 1, 1].map(i32::to_le_bytes).concat(),
        );
        parameter(&mut bytes, 50, &7u32.to_le_bytes());
        parameter(
            &mut bytes,
            64,
            &[150i32, 50, 450, 50, 450, 250, 150, 250]
                .map(i32::to_le_bytes)
                .concat(),
        );
        let mut canvas = Pixmap::new(12, 12).unwrap();
        let mut working = WorkingSet {
            limit: 4096,
            ..Default::default()
        };
        let stats = TextRenderer::new(600.)
            .draw_objects(
                &mut canvas,
                std::iter::once(("あ", bytes.as_slice())),
                true,
                (6, 5),
                &mut working,
                |cache, _| {
                    assert_eq!(cache.offscreen_id, 7);
                    assert_eq!(cache.dimensions, (5, 3));
                    Ok(Some(
                        crate::RasterImage::from_pixels(
                            5,
                            3,
                            crate::PixelFormat::Rgba8,
                            [0, 0, 0, 255].repeat(15),
                        )
                        .unwrap(),
                    ))
                },
            )
            .unwrap();
        assert_eq!((stats.drawn, stats.cached, stats.skipped), (1, 1, 0));
        // No font metadata was supplied. With caches disabled the same
        // reference must never be read, even when its placement is valid.
        working.source_only = true;
        let uncached = TextRenderer::new(600.)
            .draw_objects(
                &mut canvas,
                std::iter::once(("あ", bytes.as_slice())),
                true,
                (6, 5),
                &mut working,
                |_, _| panic!("source-only mode consulted a glyph cache"),
            )
            .unwrap();
        assert_eq!((uncached.cached, uncached.skipped), (0, 1));
        assert!(working.fonts.is_none());
        for y in 0..12 {
            for x in 0..12 {
                let inside = (4..9).contains(&x) && (4..7).contains(&y);
                assert_eq!(
                    canvas.pixel(x, y).unwrap().alpha(),
                    if inside { 255 } else { 0 }
                );
            }
        }
    }

    #[test]
    fn missing_balloon_cache_uses_named_face_and_preserves_reading_order() {
        // The test font maps あ to a square and い to a triangle.
        let mut fonts = crate::FontDatabase::new();
        fonts.load_font_data(include_bytes!("../../tests/fixtures/dialogue/shapes.ttf").to_vec());
        for (vertical, name) in [(true, "Clip Test"), (false, "Clip Test Regular")] {
            for dangling in [false, true] {
                let mut bytes = Vec::new();
                parameter(&mut bytes, 31, name.as_bytes());
                parameter(&mut bytes, 32, &1200u32.to_le_bytes());
                parameter(
                    &mut bytes,
                    33,
                    &(if vertical { 16u32 } else { 0 }).to_le_bytes(),
                );
                parameter(&mut bytes, 34, &[0; 12]);
                // At 600 dpi, two full-width 12 pt glyphs occupy 200 px.
                let bounds = if vertical {
                    [-50i32, -100, 50, 100]
                } else {
                    [-100, -50, 100, 50]
                };
                parameter(&mut bytes, 42, &bounds.map(i32::to_le_bytes).concat());
                if dangling {
                    parameter(&mut bytes, 50, &7u32.to_le_bytes());
                }
                for (text, square_first) in [("あい", true), ("いあ", false)] {
                    let mut canvas = Pixmap::new(240, 240).unwrap();
                    let mut working = WorkingSet {
                        fonts: Some(fonts.clone()),
                        limit: 1 << 20,
                        ..Default::default()
                    };
                    let mut requested = false;
                    let stats = TextRenderer::new(600.)
                        .draw_objects(
                            &mut canvas,
                            std::iter::once((text, bytes.as_slice())),
                            true,
                            (120, 120),
                            &mut working,
                            |cache, _| {
                                assert_eq!(cache.offscreen_id, 7);
                                requested = true;
                                Ok(None)
                            },
                        )
                        .unwrap();
                    assert_eq!(requested, dangling);
                    assert_eq!((stats.drawn, stats.cached, stats.missing_glyphs), (1, 0, 0));
                    assert!(!stats.substituted_font);
                    let mut ink = [0u64; 2];
                    for (i, pixel) in canvas.pixels().iter().enumerate() {
                        if pixel.alpha() == 0 {
                            continue;
                        }
                        let (x, y) = (i % 240, i / 240);
                        let (along, across) = if vertical { (y, x) } else { (x, y) };
                        assert!((70..170).contains(&across));
                        ink[usize::from(along >= 120)] += u64::from(pixel.alpha());
                    }
                    assert!(ink[0] > 0 && ink[1] > 0);
                    assert_eq!(ink[0] > ink[1], square_first, "{text} {vertical} {ink:?}");
                }
            }
        }
    }

    #[test]
    fn reads_percent_line_spacing_and_converts_utf16_style_runs() {
        let mut spacing = [0; 34];
        spacing[..4].copy_from_slice(&1_u32.to_le_bytes());
        spacing[12..16].copy_from_slice(&18_u32.to_le_bytes());
        spacing[16..18].copy_from_slice(&1_u16.to_le_bytes());
        spacing[26..34].copy_from_slice(&130.0_f64.to_le_bytes());
        spacing[8..12].copy_from_slice(&3_u32.to_le_bytes());
        assert!(matches!(
            &read_line_spacing_runs(&spacing, "ab", 100.0)[..],
            [(0, 2, gap)] if (*gap - 30.0).abs() < 0.01
        ));
        assert!(read_line_spacing_runs(&spacing, "", 100.0).is_empty());
        let spacing = read_line_spacing_runs(&spacing, "あいう", 100.0);
        assert!(matches!(&spacing[..], [(0, 9, gap)] if (*gap - 30.0).abs() < 0.01));

        let mut runs = [0; 34];
        runs[..4].copy_from_slice(&1_u32.to_le_bytes());
        runs[4..8].copy_from_slice(&2_u32.to_le_bytes());
        runs[8..12].copy_from_slice(&1_u32.to_le_bytes());
        runs[12..16].copy_from_slice(&26_u32.to_le_bytes());
        runs[17] = 2;
        runs[24..32].copy_from_slice(&125.0_f64.to_le_bytes());
        assert_eq!(read_size_runs(&runs, "𠮷あ", 100.0), [(4, 7, 125.0)]);
    }

    #[test]
    fn mixed_style_and_decoration_offsets_count_utf16_units() {
        let mut bytes = attributes(2);
        let mut styles = 2u32.to_le_bytes().to_vec();
        let mut marks = 2u32.to_le_bytes().to_vec();
        for (start, count, flags) in [(0u32, 2u32, 2u8), (2, 1, 0)] {
            let mut record = [0u8; 30];
            record[..4].copy_from_slice(&start.to_le_bytes());
            record[4..8].copy_from_slice(&count.to_le_bytes());
            record[8..12].copy_from_slice(&26u32.to_le_bytes());
            record[12] = flags;
            if start == 2 {
                record[8..12].copy_from_slice(&28u32.to_le_bytes());
                record[28] = 1;
                styles.extend(record);
                styles.extend(('明' as u16).to_le_bytes());
            } else {
                styles.extend(record);
            }
            record[8..12].copy_from_slice(&2u32.to_le_bytes());
            record[12] = u8::from(start == 2);
            marks.extend(&record[..14]);
        }
        let mut names = vec![1, 0, 3, 0];
        names.extend("明".as_bytes());
        names.extend([2, 0, b'P', b'S']);
        for (id, data) in [(11u32, styles), (16, marks), (57, names)] {
            bytes.extend(id.to_le_bytes());
            bytes.extend((data.len() as u32).to_le_bytes());
            bytes.extend(data);
        }
        let style = decode_style(&bytes, "𠮷あ", 600., (0, 0)).unwrap();
        assert_eq!(style.font_runs, [(4, 7, "PS")]);
        assert_eq!(style.style_runs, [(0, 4, 2), (4, 7, 0)]);
        assert_eq!(style.decoration_runs[0], [(0, 4, false), (4, 7, true)]);
        assert!(style.decoration_runs[1].is_empty());
    }

    #[test]
    fn resolves_object_cache_placement_without_font_parameters() {
        let mut bytes = Vec::new();
        let bounds = [-3_i32, 8, 9, 24].map(i32::to_le_bytes).concat();
        for (id, payload) in [(42_u32, bounds.as_slice()), (50, &7_u32.to_le_bytes())] {
            bytes.extend(id.to_le_bytes());
            bytes.extend((payload.len() as u32).to_le_bytes());
            bytes.extend(payload);
        }
        let cache = cached_text_placement(&bytes, (4, -2), false).unwrap();
        assert_eq!(cache.offscreen_id, 7);
        assert_eq!(cache.origin, (1, 6));
        assert_eq!(cache.dimensions, (12, 16));
        bytes.extend_from_within(bytes.len() - 12..);
        assert!(cached_text_placement(&bytes, (0, 0), false).is_none());
    }

    #[test]
    fn places_a_text_cache_with_local_baseline_padding() {
        let rect = [10_i32, 12, 26, 18].map(i32::to_le_bytes).concat();
        let quad = [0_i32, 200, 1600, 200, 1600, 800, 0, 800]
            .map(i32::to_le_bytes)
            .concat();
        let mut bytes = Vec::new();
        for (id, payload) in [
            (42_u32, rect.as_slice()),
            (50, &7_u32.to_le_bytes()),
            (64, &quad),
        ] {
            bytes.extend(id.to_le_bytes());
            bytes.extend((payload.len() as u32).to_le_bytes());
            bytes.extend(payload);
        }
        let cache = cached_text_placement(&bytes, (0, 0), false).unwrap();
        assert_eq!(cache.origin, (10, 10));
        assert_eq!(cache.dimensions, (16, 8));
    }

    #[test]
    fn does_not_add_padding_past_a_negative_quad_edge() {
        let quad = [-900_i32, 0, -300, 0, -300, 500, -900, 500]
            .map(i32::to_le_bytes)
            .concat();
        assert_eq!(upright_quad_padding(&quad).unwrap()[..], [0, 0]);
    }

    #[test]
    fn centers_a_transformed_cache_without_rotating_its_pixels_twice() {
        let rect = [100_i32, 200, 120, 240].map(i32::to_le_bytes).concat();
        let quad = [0_i32, -1_000, 1_500, 0, 0, 1_000, -1_500, 0]
            .map(i32::to_le_bytes)
            .concat();
        let mut bytes = Vec::new();
        for (id, payload) in [
            (42_u32, rect.as_slice()),
            (50, &81_u32.to_le_bytes()),
            (64, &quad),
        ] {
            bytes.extend(id.to_le_bytes());
            bytes.extend((payload.len() as u32).to_le_bytes());
            bytes.extend(payload);
        }
        let cache = cached_text_placement(&bytes, (0, 0), false).unwrap();
        assert_eq!(cache.origin, (95, 210));
        assert_eq!(cache.dimensions, (30, 20));
    }
}
use std::{
    io::{Read, Seek},
    str,
};

use tiny_skia::{ColorU8, IntSize, Pixmap, PixmapPaint, Transform};

use super::WorkingSet;
use super::text_glyphs::{self, TextAlignment, TextGlyphLayout};
use crate::{ClipFile, Database, Error, Result, TextLayerData};

pub(super) struct TextRenderer {
    dpi: f64,
}

#[derive(Default)]
pub(super) struct TextStats {
    pub drawn: usize,
    pub cached: usize,
    pub skipped: usize,
    pub missing_glyphs: usize,
    pub substituted_font: bool,
}

impl TextRenderer {
    pub(super) fn new(dpi: f64) -> Self {
        Self { dpi }
    }

    pub(super) fn draw_layer<R: Read + Seek>(
        &self,
        clip: &mut ClipFile<R>,
        database: &Database,
        pixmap: &mut Pixmap,
        layer: &TextLayerData,
        offset: (i64, i64),
        working: &mut WorkingSet,
    ) -> Result<TextStats> {
        self.draw_objects(
            pixmap,
            layer
                .objects()
                .iter()
                .map(|obj| (obj.text(), obj.attributes())),
            layer.text_layer_type() == 1,
            offset,
            working,
            |cache, limit| {
                clip.decode_text_object_cache(
                    database,
                    layer.layer_id(),
                    cache.offscreen_id,
                    cache.dimensions,
                    limit,
                )
            },
        )
    }

    fn draw_objects<'a>(
        &self,
        pixmap: &mut Pixmap,
        objects: impl Iterator<Item = (&'a str, &'a [u8])>,
        balloon: bool,
        offset: (i64, i64),
        working: &mut WorkingSet,
        mut load_cache: impl FnMut(&TextCachePlacement, u64) -> Result<Option<crate::RasterImage>>,
    ) -> Result<TextStats> {
        let mut stats = TextStats::default();
        for (text, attributes) in objects.filter(|(text, _)| !text.trim().is_empty()) {
            if !working.source_only
                && let Some(cache) = cached_text_placement(attributes, offset, balloon)
            {
                match load_cache(&cache, working.limit - working.current) {
                    Ok(Some(image)) => {
                        draw_saved_text(pixmap, image, cache.origin, working)?;
                        stats.drawn += 1;
                        stats.cached += 1;
                        continue;
                    }
                    Ok(None) => {}
                    Err(error) if unusable_cache(&error) => {}
                    Err(error) => return Err(error),
                }
            }
            let Some(style) = decode_style(attributes, text, self.dpi, offset) else {
                stats.skipped += 1;
                continue;
            };
            let fonts = working.fonts.get_or_insert_with(|| {
                let mut fonts = fontdb::Database::new();
                fonts.load_system_fonts();
                fonts
            });
            let layout = TextGlyphLayout {
                outer_ruby: false,
                ruby_pitch: None,
                balloon,
                text,
                font: style.font,
                postscript: style.postscript,
                bounds: style.bounds,
                font_size: style.font_size,
                vertical: style.vertical,
                style_flags: style.style_flags,
                font_runs: &style.font_runs,
                style_runs: &style.style_runs,
                decoration_runs: &style.decoration_runs,
                anti_alias: style.anti_alias,
                color: style.color,
                opacity: 1.0,
                // Legacy standalone vertical text uses the column start.
                alignment: if style.vertical && !balloon {
                    TextAlignment::Start
                } else {
                    style.alignment
                },
                line_spacing_runs: &style.line_spacing_runs,
                size_runs: &style.size_runs,
            };
            for ruby in &style.ruby {
                let result = text_glyphs::draw_text(
                    &mut pixmap.as_mut(),
                    fonts,
                    TextGlyphLayout {
                        outer_ruby: ruby.outer,
                        ruby_pitch: Some(
                            (ruby.bounds[3] - ruby.bounds[1]) / ruby.reading.chars().count() as f32,
                        ),
                        text: &ruby.reading,
                        font: &ruby.font,
                        postscript: Some(&ruby.font),
                        bounds: ruby.bounds,
                        font_size: ruby.size,
                        style_flags: 16,
                        font_runs: &[],
                        style_runs: &[],
                        decoration_runs: &[vec![], vec![]],
                        line_spacing_runs: &[],
                        size_runs: &[],
                        ..layout
                    },
                );
                stats.missing_glyphs += result.missing_glyphs;
                stats.substituted_font |= result.substituted_font;
                stats.skipped += usize::from(!result.drawn);
            }
            let outcome = text_glyphs::draw_text(&mut pixmap.as_mut(), fonts, layout);
            stats.drawn += usize::from(outcome.drawn);
            stats.skipped += usize::from(!outcome.drawn);
            stats.missing_glyphs += outcome.missing_glyphs;
            stats.substituted_font |= outcome.substituted_font;
        }
        Ok(stats)
    }
}

fn draw_saved_text(
    layer: &mut Pixmap,
    image: crate::RasterImage,
    origin: (i64, i64),
    working: &mut WorkingSet,
) -> Result<()> {
    let (width, height) = (image.width(), image.height());
    if origin.0 >= i64::from(layer.width())
        || origin.1 >= i64::from(layer.height())
        || origin.0 <= -i64::from(width)
        || origin.1 <= -i64::from(height)
    {
        return Ok(());
    }
    let x = i32::try_from(origin.0).map_err(|_| Error::OffsetOverflow)?;
    let y = i32::try_from(origin.1).map_err(|_| Error::OffsetOverflow)?;
    let size = IntSize::from_wh(width, height).ok_or(Error::OffsetOverflow)?;
    let input_bytes = image.pixels().len() as u64;
    working.charge(input_bytes)?;
    let mut rgba = if image.format() == crate::PixelFormat::GrayAlpha8 {
        let mut rgba = working.canvas(width, height)?;
        for (pixel, [gray, alpha]) in rgba
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(image.pixels().as_chunks::<2>().0)
        {
            *pixel = [*gray, *gray, *gray, *alpha];
        }
        drop(image);
        working.release(input_bytes);
        rgba
    } else {
        image.into_pixels()
    };
    for pixel in rgba.as_chunks_mut::<4>().0 {
        let [r, g, b, a] = *pixel;
        let color = ColorU8::from_rgba(r, g, b, a).premultiply();
        *pixel = [color.red(), color.green(), color.blue(), color.alpha()];
    }
    let bytes = rgba.len() as u64;
    let cache = Pixmap::from_vec(rgba, size).ok_or(Error::OffsetOverflow)?;
    layer.draw_pixmap(
        x,
        y,
        cache.as_ref(),
        &PixmapPaint::default(),
        Transform::identity(),
        None,
    );
    drop(cache);
    working.release(bytes);
    Ok(())
}

fn unusable_cache(error: &Error) -> bool {
    match error {
        Error::InvalidRaster { .. }
        | Error::UnsupportedRaster { .. }
        | Error::InvalidBlockData { .. }
        | Error::InvalidExternalChunk { .. }
        | Error::InvalidChunkTag { .. }
        | Error::ChunkOutOfBounds { .. }
        | Error::OffsetOverflow => true,
        Error::Io(error) => {
            error.raw_os_error().is_none()
                && matches!(
                    error.kind(),
                    std::io::ErrorKind::InvalidData | std::io::ErrorKind::InvalidInput
                )
        }
        _ => false,
    }
}

struct TextCachePlacement {
    offscreen_id: i64,
    origin: (i64, i64),
    dimensions: (u32, u32),
}

fn cached_text_placement(
    mut bytes: &[u8],
    offset: (i64, i64),
    balloon: bool,
) -> Option<TextCachePlacement> {
    let (mut id, mut bounds) = (None, None);
    let mut quad = &[][..];
    while !bytes.is_empty() {
        let (tag, payload) = next_parameter(&mut bytes)?;
        match tag {
            42 if bounds.is_none() && payload.len() == 16 => {
                bounds = Some(text_bounds(payload, offset)?)
            }
            50 if id.is_none() && payload.len() == 4 => id = Some(i64::from(u32_at(payload, 0)?)),
            42 | 50 => return None,
            64 => quad = payload,
            _ => {}
        }
    }
    let [left, top, right, bottom] = bounds?;
    if right <= left || bottom <= top {
        return None;
    }
    let ((left, width), (top, height)) = if let Some(padding) = upright_quad_padding(quad) {
        let [pad_left, pad_top] = padding;
        let padded_left = left.checked_sub(pad_left)?;
        let padded_top = top.checked_sub(pad_top)?;
        let width = u32::try_from(right.checked_sub(padded_left)?).ok()?;
        let height = u32::try_from(bottom.checked_sub(padded_top)?).ok()?;
        // Balloon bounds already anchor the padded raster. Ordinary point
        // text anchors the ink and needs the padding subtracted.
        let (x, y) = if balloon {
            (left, top)
        } else {
            (padded_left, padded_top)
        };
        ((x, width), (y, height))
    } else {
        let [x0, y0, x1, y1, x2, y2, x3, y3] = text_quad(quad)?;
        (
            transformed_cache_axis(left, right, [x0, x1, x2, x3])?,
            transformed_cache_axis(top, bottom, [y0, y1, y2, y3])?,
        )
    };
    let offscreen_id = id?;
    (offscreen_id != 0 && width != 0 && height != 0).then_some(TextCachePlacement {
        offscreen_id,
        origin: (left, top),
        dimensions: (width, height),
    })
}

fn transformed_cache_axis(start: i64, end: i64, vertices: [i32; 4]) -> Option<(i64, u32)> {
    // Transformed pixels are already baked into the cache. Center the local
    // quad on the original rectangle before accounting for local-origin padding.
    let min = i64::from(vertices.into_iter().min()?);
    let max = i64::from(vertices.into_iter().max()?);
    if max <= min {
        return None;
    }
    let original = i64::from(u32::try_from(end.checked_sub(start)?).ok()?);
    let shift = (original * 100 - (max - min) - 2 * min.max(0)).div_euclid(200);
    let length = u32::try_from((max - min.min(0) + 99) / 100).ok()?;
    Some((start.checked_add(shift)?, length))
}

fn next_parameter<'a>(bytes: &mut &'a [u8]) -> Option<(u32, &'a [u8])> {
    let tag = u32_at(bytes, 0)?;
    let len = usize::try_from(u32_at(bytes, 4)?).ok()?;
    let (payload, tail) = bytes.get(8..)?.split_at_checked(len)?;
    *bytes = tail;
    Some((tag, payload))
}

struct Ruby {
    outer: bool,
    reading: String,
    font: String,
    size: f32,
    bounds: [f32; 4],
}

// Tag 19 uses UTF-16 offsets into the original string, including both
// units of a CRLF. The reading and font name follow the two unit counts.
fn vertical_ruby(
    payload: &[u8],
    text: &str,
    bounds: &mut [f32; 4],
    size: f32,
    spacing: &[(usize, usize, f32)],
) -> Vec<Ruby> {
    let ranges = text_ranges(
        records(payload, 12).filter_map(|r| {
            let (start, end) = run_bounds(r)?;
            let word = |at: usize| Some(u16::from_le_bytes(r.get(at..at + 2)?.try_into().ok()?));
            if word(12)? != 13 {
                return None;
            }
            let ratio = word(14)?;
            if !(1..=100).contains(&ratio) {
                return None;
            }
            let count = usize::from(word(22)?);
            if count == 0 {
                return None;
            }
            let split = 26 + count * 2;
            let decode = |bytes: &[u8]| {
                char::decode_utf16(
                    bytes
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .copied()
                        .map(u16::from_le_bytes),
                )
                .collect::<std::result::Result<String, _>>()
                .ok()
            };
            let reading = decode(r.get(26..split)?)?;
            let font = decode(r.get(split..split + 2 * usize::from(word(24)?))?)?;
            let em = (size * f32::from(ratio) / 100.).round().max(1.);
            // Signed adjustments in thousandths of the reading em.
            // The first is along the line, the second across columns.
            let shift = em * f32::from(word(16)? as i16) / 1000.;
            let gap = em * f32::from(word(18)? as i16) / 1000.;
            Some((start, end, (reading, font, em, shift, gap)))
        }),
        text,
    );
    if ranges.is_empty() {
        return vec![];
    }
    let mut width = size.round();
    let rows = text_glyphs::lines(text)
        .map(|(offset, row)| {
            if offset != 0 {
                width += (size + spacing.first().map_or(0., |s| s.2)).round();
            }
            (offset, row, width)
        })
        .collect::<Vec<_>>();
    let mut output = vec![];
    for (start, end, (reading, font, em, shift, gap)) in ranges {
        let Some(&(offset, row, x)) = rows.iter().rev().find(|r| r.0 <= start) else {
            continue;
        };
        if end > offset + row.len() {
            continue;
        }
        let natural = reading.chars().count() as f32 * em;
        let cells = |s: &str| {
            s.chars()
                .map(|c| if c == ' ' { 0.25 } else { 1. })
                .sum::<f32>()
        };
        // Short readings distribute over the entire annotated range.
        // Long ones may overhang both ends without condensing the glyphs.
        let parent = cells(&text[start..end]);
        let len = natural.max(parent * size.round());
        let center = cells(&text[offset..start]) + parent * 0.5;
        let y = bounds[1] + center * size.round() - len / 2. + shift.round();
        let outer = offset == 0 && bounds[2] - bounds[0] > width;
        let left = if outer {
            bounds[2] - em
        } else {
            (bounds[0] + width - x + size.round() + gap).min(bounds[2] - em)
        };
        output.push(Ruby {
            outer,
            reading,
            font,
            size: em,
            bounds: [left, y, left + em, y + len],
        });
    }
    if output.iter().any(|r| r.outer) {
        bounds[2] = bounds[2].min(bounds[0] + width);
    }
    output
}

struct TextStyle<'a> {
    ruby: Vec<Ruby>,
    font: &'a str,
    postscript: Option<&'a str>,
    font_size: f32,
    vertical: bool,
    style_flags: u32,
    font_runs: Vec<(usize, usize, &'a str)>,
    style_runs: Vec<(usize, usize, u32)>,
    decoration_runs: [Vec<(usize, usize, bool)>; 2],
    anti_alias: bool,
    color: [u8; 3],
    bounds: [f32; 4],
    alignment: TextAlignment,
    line_spacing_runs: Vec<(usize, usize, f32)>,
    size_runs: Vec<(usize, usize, f32)>,
}

fn decode_style<'a>(
    mut bytes: &'a [u8],
    text: &str,
    dpi: f64,
    offset: (i64, i64),
) -> Option<TextStyle<'a>> {
    let (mut font, mut size, mut bounds) = (None, None, None);
    let mut style_flags = 0;
    let mut anti_alias = true;
    let mut color = [0; 3];
    let mut alignment = TextAlignment::Start;
    let mut decorations = [&[][..]; 2];
    let mut spacing = &[][..];
    let mut ruby = &[][..];
    let mut runs = &[][..];
    let mut font_names = &[][..];
    while !bytes.is_empty() {
        let (tag, payload) = next_parameter(&mut bytes)?;
        match tag {
            11 => runs = payload,
            12 => alignment = read_alignment(payload),
            13 => spacing = payload,
            19 => ruby = payload,
            16 => decorations[0] = payload,
            20 => decorations[1] = payload,
            31 => font = str::from_utf8(payload).ok(),
            32 => size = u32_at(payload, 0),
            33 => style_flags = u32_at(payload, 0)?,
            34 => {
                color = [
                    u32_at(payload, 0)?,
                    u32_at(payload, 4)?,
                    u32_at(payload, 8)?,
                ]
                .map(|value| (value >> 24) as u8)
            }
            42 => bounds = Some(text_bounds(payload, offset)?.map(|coordinate| coordinate as f32)),
            48 => anti_alias = u32_at(payload, 0)? != 2,
            57 => font_names = payload,
            64 if upright_quad_padding(payload).is_none() => return None,
            _ => {}
        }
    }
    let mut bounds = bounds?;
    if bounds[2] <= bounds[0] || bounds[3] <= bounds[1] {
        return None;
    }
    let font_size = (f64::from(size?) * dpi / 7_200.0) as f32;
    if !valid_font_size(font_size) {
        return None;
    }
    let font = font?;
    let names = postscript_names(font_names);
    let line_spacing_runs = read_line_spacing_runs(spacing, text, font_size);
    let mut ruby = if style_flags & 16 != 0 {
        vertical_ruby(ruby, text, &mut bounds, font_size, &line_spacing_runs)
    } else {
        vec![]
    };
    for run in &mut ruby {
        if let Some(ps) = names.get(run.font.as_str()) {
            run.font = ps.to_string();
        }
    }
    Some(TextStyle {
        ruby,
        font,
        postscript: names.get(font).copied(),
        font_runs: text_ranges(
            records(runs, 4).filter_map(|record| {
                let (start, end) = run_bounds(record)?;
                let name = run_font_name(record)?;
                Some((start, end, *names.get(name.as_str())?))
            }),
            text,
        ),
        font_size,
        vertical: style_flags & 16 != 0,
        style_flags,
        anti_alias,
        color,
        bounds,
        alignment,
        line_spacing_runs,
        size_runs: read_size_runs(runs, text, font_size),
        style_runs: read_style_runs(runs, text),
        decoration_runs: decorations.map(|data| {
            text_ranges(
                records(data, 12).filter_map(|r| {
                    let (start, end) = run_bounds(r)?;
                    Some((start, end, *r.get(12)? != 0))
                }),
                text,
            )
        }),
    })
}

// Tag 11 uses UTF-16 display names. Tag 57 pairs their UTF-8 equivalents
// with the PostScript names used for matching installed faces.
fn run_font_name(record: &[u8]) -> Option<String> {
    let n = usize::from(u16::from_le_bytes(record.get(28..30)?.try_into().ok()?));
    if n == 0 {
        return None;
    }
    let units = record
        .get(30..30 + 2 * n)?
        .as_chunks::<2>()
        .0
        .iter()
        .copied()
        .map(u16::from_le_bytes);
    char::decode_utf16(units)
        .collect::<std::result::Result<String, _>>()
        .ok()
}

fn postscript_names(bytes: &[u8]) -> std::collections::HashMap<&str, &str> {
    let Some((count, mut names)) = bytes.split_first_chunk::<2>() else {
        return Default::default();
    };
    let mut next_name = || {
        let len = u16::from_le_bytes(names.get(..2)?.try_into().ok()?);
        let (name, rest) = names.get(2..)?.split_at_checked(usize::from(len))?;
        names = rest;
        str::from_utf8(name).ok()
    };
    (0..u16::from_le_bytes(*count))
        .map_while(|_| Some((next_name()?, next_name()?)))
        .filter(|(_, ps)| !ps.is_empty())
        .collect()
}

fn upright_quad_padding(bytes: &[u8]) -> Option<[i64; 2]> {
    if bytes.is_empty() {
        return Some([0; 2]);
    }
    let quad = text_quad(bytes)?;
    let [x0, y0, x1, y1, x2, y2, x3, y3] = quad;
    // Legacy objects store all zeroes. Upright point text stores a local
    // clockwise rectangle whose dimensions agree with the pixel bounds.
    if quad == [0; 8] {
        return Some([0; 2]);
    }
    if x0 != x3 || x1 != x2 || y0 != y1 || y2 != y3 || x0 >= x1 || y0 >= y3 {
        return None;
    }
    // Local coordinates are in hundredths of a pixel. Some caches include
    // space from the local origin to the ink rectangle, such as a horizontal
    // line whose quad begins below y=0.
    Some([i64::from(x0), i64::from(y0)].map(|edge| (edge.max(0) + 99) / 100))
}

fn text_quad(bytes: &[u8]) -> Option<[i32; 8]> {
    let bytes = <&[u8; 32]>::try_from(bytes).ok()?;
    Some(std::array::from_fn(|i| {
        i32::from_le_bytes(bytes[i * 4..i * 4 + 4].try_into().expect("four bytes"))
    }))
}

fn read_alignment(payload: &[u8]) -> TextAlignment {
    match payload.get(16) {
        Some(1) => TextAlignment::End,
        Some(2) => TextAlignment::Center,
        _ => TextAlignment::Start,
    }
}

fn read_line_spacing_runs(payload: &[u8], text: &str, font_size: f32) -> Vec<(usize, usize, f32)> {
    // A paragraph may retain its previous range after text is shortened.
    // Clip its end to the remaining UTF-16 units, preserving valid starts.
    let units = u32::try_from(text.encode_utf16().count()).unwrap_or(u32::MAX);
    text_ranges(
        records(payload, 12).filter_map(|record| {
            let (start, end) = run_bounds(record)?;
            let mode = u16::from_le_bytes(record.get(12..14)?.try_into().ok()?);
            let percent = f64_at(record, 22)?;
            (start < units && mode == 1 && (1.0..=1000.0).contains(&percent)).then_some((
                start,
                end.min(units),
                font_size * (percent as f32 / 100.0 - 1.0),
            ))
        }),
        text,
    )
}

// The lower two bits of each tag 11 record describe bold and italic
// independently of the object defaults. Offsets count UTF-16 units.
fn read_style_runs(payload: &[u8], text: &str) -> Vec<(usize, usize, u32)> {
    if u32_at(payload, 0).unwrap_or_default() < 2 {
        return Vec::new();
    }
    text_ranges(
        records(payload, 4).filter_map(|record| {
            let (start, end) = run_bounds(record)?;
            Some((start, end, u32::from(record.get(12)? & 3)))
        }),
        text,
    )
}

fn read_size_runs(payload: &[u8], text: &str, font_size: f32) -> Vec<(usize, usize, f32)> {
    text_ranges(
        records(payload, 4).filter_map(|record| {
            let (start, end) = run_bounds(record)?;
            let size = (f64::from(font_size) * f64_at(record, 20)? / 100.0) as f32;
            (record.get(13)? & 2 != 0 && valid_font_size(size) && size != font_size)
                .then_some((start, end, size))
        }),
        text,
    )
}

fn run_bounds(record: &[u8]) -> Option<(u32, u32)> {
    let start = u32_at(record, 0)?;
    let end = start.checked_add(u32_at(record, 4)?)?;
    (start < end).then_some((start, end))
}

fn text_ranges<T>(
    ranges: impl Iterator<Item = (u32, u32, T)>,
    text: &str,
) -> Vec<(usize, usize, T)> {
    let mut ranges = ranges.collect::<Vec<_>>();
    ranges.sort_unstable_by_key(|range| range.0);
    if ranges.is_empty() {
        return Vec::new();
    }
    let mut boundaries = text
        .char_indices()
        .map(|(byte, character)| (byte, character.len_utf16() as u32))
        .chain(std::iter::once((text.len(), 0)));
    let Some((mut byte, mut length)) = boundaries.next() else {
        return Vec::new();
    };
    let mut units = 0;
    let mut boundary = |target| {
        while units < target {
            units += length;
            (byte, length) = boundaries.next()?;
        }
        (units == target).then_some(byte)
    };
    let mut result = Vec::new();
    let mut previous_end = 0;
    for (start, end, value) in ranges {
        if start < previous_end {
            continue;
        }
        if let (Some(start_byte), Some(end_byte)) = (boundary(start), boundary(end)) {
            result.push((start_byte, end_byte, value));
        }
        previous_end = end;
    }
    result
}

fn records(bytes: &[u8], prefix_bytes: usize) -> impl Iterator<Item = &[u8]> {
    let count = u32_at(bytes, 0).unwrap_or(0) as usize;
    let mut remaining = bytes.get(4..).unwrap_or_default();
    std::iter::from_fn(move || {
        // Line-spacing sizes exclude the 12-byte item header. Style-run sizes
        // exclude only the four-byte start field.
        let len = usize::try_from(u32_at(remaining, 8)?)
            .ok()?
            .checked_add(prefix_bytes)?;
        if len < 12 {
            return None;
        }
        let (record, tail) = remaining.split_at_checked(len)?;
        remaining = tail;
        Some(record)
    })
    .take(count)
}

fn text_bounds(bytes: &[u8], (x, y): (i64, i64)) -> Option<[i64; 4]> {
    let coordinate = |at, offset| i64::from(u32_at(bytes, at)? as i32).checked_add(offset);
    Some([
        coordinate(0, x)?,
        coordinate(4, y)?,
        coordinate(8, x)?,
        coordinate(12, y)?,
    ])
}

fn u32_at(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

fn f64_at(bytes: &[u8], offset: usize) -> Option<f64> {
    Some(f64::from_le_bytes(
        bytes.get(offset..offset + 8)?.try_into().ok()?,
    ))
}

fn valid_font_size(size: f32) -> bool {
    (0.0..=16_384.0).contains(&size) && size != 0.0
}
