#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn balloon_number_selects_the_body_independently_of_text_order() {
        let mut renderer = TextRenderer::new(600.);
        renderer.frames = vec![Some([-10, -3, 20, 0]), Some([20, 50, 60, 90])];
        let origin = |number: u32| {
            let attrs: Vec<u8> = [45, 4, number]
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect();
            renderer.object_origin(&attrs, (-7, 3)).unwrap()
        };
        assert_eq!(origin(2), (33, 73));
        assert_eq!(origin(1), (-2, 1));
        assert_eq!(origin(0), (-7, 3));
        assert_eq!(origin(3), (-7, 3));
    }

    #[test]
    fn standalone_ruby_survives_erasure_of_the_parent_text() {
        let mut data = Vec::new();
        for word in [1u32, 0, 1, 20] {
            data.extend(word.to_le_bytes());
        }
        for word in [
            0u16,
            50,
            0,
            0,
            0,
            2,
            1,
            'か' as u16,
            'な' as u16,
            'F' as u16,
        ] {
            data.extend(word.to_le_bytes());
        }
        let mut attributes = 19u32.to_le_bytes().to_vec();
        attributes.extend((data.len() as u32).to_le_bytes());
        attributes.extend(&data);
        assert!(has_ink("　", &attributes));
        let mut bounds = [0., 20., 150., 140.];
        let runs = vertical_ruby(&data, "　", &mut bounds, 100., &[]);
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].reading, "かな");
        assert_eq!(runs[0].bounds[1], 20.);
        // The erased columns still anchor a fractional reading cell
        // at the outside edge. Only the glyph size rounds upwards.
        let mut wide = [0., 20., 300., 400.];
        let runs = vertical_ruby(&data, "　\n　", &mut wide, 101., &[]);
        assert_eq!(runs[0].size, 51.);
        assert_eq!(runs[0].bounds[0], 250.);
        // Parent-bound ruby is dormant when only spaces remain.
        attributes[24] = 13;
        assert!(!has_ink("　", &attributes));
        assert!(!has_ink("　", &attributes[..15]));
        assert!(has_ink("字", &attributes));
    }

    #[test]
    fn centered_proportional_reading_preserves_ink_and_parent_center() {
        let mut data = Vec::new();
        let font = "ＭＳ Ｐゴシック";
        let reading = "そら";
        let length =
            (14 + (font.encode_utf16().count() + reading.encode_utf16().count()) * 2) as u32;
        for word in [1u32, 0, 1, length] {
            data.extend(word.to_le_bytes());
        }
        for word in [1u16, 50, 0, 200, 0, 2, font.encode_utf16().count() as u16]
            .into_iter()
            .chain(reading.encode_utf16())
            .chain(font.encode_utf16())
        {
            data.extend(word.to_le_bytes());
        }
        let mut bounds = [0., 0., 180., 100.];
        let runs = vertical_ruby_layout(&data, "空", &mut bounds, 100., &[], true);
        assert_eq!(runs[0].size, 50.);
        assert_eq!(runs[0].bounds, [122.5, 5., 172.5, 95.]);
        assert_eq!(bounds, [0., 0., 130., 100.]);
        let mut wide = [0., 0., 200., 100.];
        let runs = vertical_ruby_layout(&data, "空", &mut wide, 100., &[], true);
        assert_eq!(wide, [0., 0., 133., 100.]);
        assert_eq!(runs[0].bounds, [132.5, 5., 182.5, 95.]);
    }

    #[test]
    fn centered_outer_ruby_keeps_wide_parent_pitch() {
        let mut data = Vec::new();
        for value in [1u32, 0, 1, 22] {
            data.extend(value.to_le_bytes());
        }
        for value in [
            1u16,
            50,
            0,
            100,
            0,
            3,
            1,
            'あ' as u16,
            'お' as u16,
            'い' as u16,
            'F' as u16,
        ] {
            data.extend(value.to_le_bytes());
        }
        let mut bounds = [0., 0., 387.5, 500.];
        let readings = vertical_ruby_layout(
            &data,
            "青\n空",
            &mut bounds,
            100.,
            &[(0, 4, 0.), (4, 7, 50.)],
            true,
        );
        assert_eq!(bounds[2], 332.5);
        assert_eq!(readings.len(), 1);
        assert!((readings[0].bounds[0] - 321.).abs() < 0.01);
        assert_eq!(readings[0].bounds[3] - readings[0].bounds[1], 135.);
    }

    #[test]
    fn leading_ruby_can_extend_beyond_a_nonempty_parent() {
        let mut data = Vec::new();
        for value in [1u32, 0, 1, 22] {
            data.extend(value.to_le_bytes());
        }
        for value in [
            0u16,
            50,
            0,
            0,
            0,
            3,
            1,
            'み' as u16,
            'ど' as u16,
            'り' as u16,
            'F' as u16,
        ] {
            data.extend(value.to_le_bytes());
        }
        let mut bounds = [0., 10., 290., 410.];
        let readings = vertical_ruby_layout(
            &data,
            "緑\n空",
            &mut bounds,
            100.,
            &[(0, 4, 0.), (4, 7, 30.)],
            false,
        );
        assert_eq!(readings.len(), 1);
        assert!(readings[0].outer);
        assert!(readings[0].tight);
        assert_eq!(readings[0].bounds, [224., 10., 274., 160.]);
        assert_eq!(bounds, [0., 10., 240., 410.]);
        assert_eq!(
            ruby_parent_ink_bounds(bounds, 100., &readings),
            [-2., 10., 238., 410.]
        );
        assert_eq!(ruby_parent_ink_bounds(bounds, 100., &[]), bounds);
    }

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
        // A zero first spacing run does not collapse subsequent columns.
        // Keep the reading next to the middle column of a wider saved box.
        data[4..8].copy_from_slice(&3u32.to_le_bytes());
        data[8..12].copy_from_slice(&1u32.to_le_bytes());
        data[20..22].fill(0);
        let mut block = [0., 0., 400., 100.];
        let run = vertical_ruby(
            &data,
            "甲\r\n乙\r\n丙",
            &mut block,
            100.,
            &[(0, 3, 0.), (3, 13, 40.)],
        );
        assert_eq!(run[0].bounds, [250., 0., 300., 100.]);
        data[4..8].copy_from_slice(&1u32.to_le_bytes());
        data[16..18].copy_from_slice(&5u16.to_le_bytes());
        let mut compact = [0., 0., 184., 175.];
        let run = vertical_ruby(&data, "ョ甲", &mut compact, 100., &[]);
        assert_eq!(compact[2], 134.);
        assert_eq!(run[0].bounds, [117., 75., 167., 175.]);
        data[4..8].copy_from_slice(&0u32.to_le_bytes());
        let mut pitched = [0., 0., 300., 100.];
        vertical_ruby(
            &data,
            "甲\r\n乙",
            &mut pitched,
            100.,
            &[(0, 3, 0.), (3, 9, 30.)],
        );
        assert_eq!(pitched[2], 239.);
        data[16..18].copy_from_slice(&13u16.to_le_bytes());
        let mut distributed = [0., 0., 300., 100.];
        vertical_ruby(
            &data,
            "甲\r\n乙",
            &mut distributed,
            100.,
            &[(0, 3, 0.), (3, 9, 30.)],
        );
        assert_eq!(distributed[2], 239.);
        let mut spaced = [0., 0., 300., 100.];
        vertical_ruby(&data, "甲\n乙", &mut spaced, 100., &[(0, 7, 30.)]);
        assert_eq!(spaced[2], 239.);
        let mut blank = [0., 0., 500., 100.];
        vertical_ruby(&data, "甲\n\n乙", &mut blank, 100.5, &[(0, 8, 50.25)]);
        assert_eq!(blank[2], 421.);
        data[16..18].copy_from_slice(&1u16.to_le_bytes());
        data[18..20].copy_from_slice(&75u16.to_le_bytes());
        let mut overhang = [0., 0., 180., 121.];
        let run = vertical_ruby(&data, "甲", &mut overhang, 100., &[]);
        assert_eq!(overhang[1], 21.);
        assert_eq!(run[0].bounds[1], 0.5);
        let mut tight = [0., 0., 180., 105.];
        vertical_ruby(&data, "甲", &mut tight, 100., &[]);
        assert_eq!(tight[1], 5.);
        let mut folded = [0., 0., 332.5, 220.];
        data[4..8].copy_from_slice(&2u32.to_le_bytes());
        let reading = vertical_ruby(
            &data,
            "乙\n甲!?",
            &mut folded,
            100.,
            &[(0, 4, 0.), (4, 9, 50.)],
        );
        assert_eq!(folded[1], 18.);
        assert_eq!(reading[0].bounds[1], 0.);
        data[4..8].copy_from_slice(&0u32.to_le_bytes());
        data.pop();
        assert!(vertical_ruby(&data, "𠮷字", &mut bounds, 100., &[]).is_empty());
    }

    #[test]
    fn explicit_ink_must_cover_the_full_utf16_range() {
        let mut b = 2u32.to_le_bytes().to_vec();
        for (start, len) in [(0u32, 2u32), (2, 1)] {
            b.extend(start.to_le_bytes());
            b.extend(len.to_le_bytes());
            b.extend(16u32.to_le_bytes());
            b.extend([0, 1, 0, 255, 0, 160, 0, 128]);
        }
        assert_eq!(uniform_run_color(&b, "𠮷字"), Some([255, 160, 128]));
        assert_eq!(uniform_run_color(&b, "𠮷字あ"), None);
        b[43] = 0;
        assert_eq!(uniform_run_color(&b, "𠮷字"), None);
        b[43] = 128;
        b[17] = 2;
        assert_eq!(uniform_run_color(&b, "𠮷字"), None);
    }

    #[test]
    fn balloon_coordinates_distinguish_absolute_and_center_relative_boxes() {
        let frame = [400, 600, 600, 1000];
        for (rect, absolute) in [
            ([450i32, 700, 550, 900], true),
            ([450, 610, 550, 1005], true),
            ([395, 700, 550, 900], true),
            ([410, 595, 580, 1005], false),
            ([555, 720, 690, 810], false),
            ([-50, -100, 50, 100], false),
            ([650, 700, 750, 900], false),
        ] {
            let mut data = Vec::new();
            parameter(
                &mut data,
                42,
                &rect
                    .into_iter()
                    .flat_map(i32::to_le_bytes)
                    .collect::<Vec<_>>(),
            );
            parameter(&mut data, 64, &[0; 32]);
            assert_eq!(absolute_balloon_box(&data, frame), absolute);
        }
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
    fn vertical_antique_cache_requires_a_complete_override_to_recompose() {
        let bytes = attributes(16);
        let text = "春\r\n秋";
        let mut s = decode_style(&bytes, text, 600., (0, 0)).unwrap();
        s.font = "メイリオ";
        s.auxiliary_font = Some("I-OTFアンチックStd B");
        s.line_spacing_runs = vec![(0, text.len(), 12.)];
        s.font_runs = vec![(0, text.len(), "HG明朝B".into())];
        assert_eq!(s.recomposed_columns(text), Some("HG明朝B"));
        s.font_runs[0].2 = "ComicStudio-GA".into();
        assert_eq!(s.recomposed_columns(text), Some("ComicStudio-GA"));
        s.line_spacing_runs = vec![(0, 3, 0.), (3, text.len(), 12.)];
        assert_eq!(s.recomposed_columns(text), None);
        s.line_spacing_runs = vec![(0, text.len(), 12.)];
        s.font_runs[0].1 = 3;
        assert_eq!(s.recomposed_columns(text), None);
        s.font_runs[0].1 = text.len();
        s.auxiliary_font = None;
        assert_eq!(s.recomposed_columns(text), None);
    }

    #[test]
    fn recomposed_heading_requires_auxiliary_face_and_single_row_geometry() {
        let bytes = attributes(0);
        let mut s = decode_style(&bytes, "3：4", 600., (0, 0)).unwrap();
        s.font = "A-OTF 新ゴ Pro H";
        s.font_size = 80.;
        s.bounds = [0., 0., 240., 110.];
        s.auxiliary_font = Some("I-OTFアンチックStd B");
        assert!(s.recomposed_heading("3：4"));
        assert!(!s.recomposed_heading("3\n4"));
        s.bounds[3] = 80.;
        assert!(!s.recomposed_heading("3：4"));
        s.bounds[3] = 110.;
        s.auxiliary_font = None;
        assert!(!s.recomposed_heading("3：4"));
    }

    #[test]
    fn legacy_mixed_gothic_caption_requires_complete_horizontal_runs() {
        let bytes = attributes(0);
        let mut style = decode_style(&bytes, "章A", 600., (0, 0)).unwrap();
        style.font = "メイリオ";
        style.auxiliary_font = Some("I-OTFアンチックStd B");
        style.font_runs = vec![
            (0, 3, "HGS重ね角ｺﾞｼｯｸH".into()),
            (3, 4, "HGP創英角ｺﾞｼｯｸUB".into()),
        ];
        assert!(style.mixed_gothic_caption("章A"));
        assert!(!style.mixed_gothic_caption("章AB"));
        style.vertical = true;
        assert!(!style.mixed_gothic_caption("章A"));
        style.vertical = false;
        style.font_runs[1].2 = style.font_runs[0].2.clone();
        assert!(!style.mixed_gothic_caption("章A"));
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
    fn blank_text_without_external_pixels_is_transparent_in_both_modes() {
        use crate::{Limits, PixelFormat, RasterDocumentBuilder, RasterImage, RasterLayerOptions};
        use rusqlite::{Connection, MAIN_DB, params};
        use std::io::Cursor;

        let mut builder = RasterDocumentBuilder::new(2, 2, Limits::default()).unwrap();
        let layer = builder
            .add_layer(
                RasterImage::from_pixels(2, 2, PixelFormat::Rgba8, vec![255; 16]).unwrap(),
                RasterLayerOptions::new("blank"),
            )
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
                "ALTER TABLE Layer ADD COLUMN TextLayerType INTEGER;
             ALTER TABLE Layer ADD COLUMN TextLayerString BLOB;
             ALTER TABLE Layer ADD COLUMN TextLayerAttributes BLOB;",
            )
            .unwrap();
        connection
            .execute(
                "UPDATE Layer SET LayerType=0, TextLayerType=0, TextLayerString=?1,
             TextLayerAttributes=x'210000000400000010000000' WHERE MainId=?2",
                params!["　\r\n　".as_bytes(), layer],
            )
            .unwrap();
        connection
            .execute(
                "UPDATE Offscreen SET BlockData=NULL WHERE LayerId=?1",
                [layer],
            )
            .unwrap();
        let database = Database::from_connection(connection).unwrap();
        for allow_caches in [true, false] {
            let state = crate::RenderState {
                allow_caches,
                ..Default::default()
            };
            let rendered = clip
                .render_with_database_and_fonts(
                    &database,
                    2,
                    crate::RenderOptions::default(),
                    None,
                    Some(&state),
                )
                .unwrap();
            assert!(
                rendered
                    .image
                    .pixels()
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|p| p[3] == 0)
            );
        }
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
    fn relative_size_preserves_integral_vertical_advances() {
        let mut runs = [0; 34];
        runs[..4].copy_from_slice(&1_u32.to_le_bytes());
        runs[8..12].copy_from_slice(&2_u32.to_le_bytes());
        runs[12..16].copy_from_slice(&26_u32.to_le_bytes());
        runs[17] = 2;
        let base = 1600.0 * 600.0 / 7200.0;
        runs[24..32].copy_from_slice(&93.75_f64.to_le_bytes());
        assert_eq!(read_size_runs(&runs, "天地", base), [(0, 6, 125.0)]);
        runs[24..32].copy_from_slice(&93.0_f64.to_le_bytes());
        assert_eq!(read_size_runs(&runs, "天地", base), [(0, 6, 124.0)]);
    }

    #[test]
    fn tracking_after_a_surrogate_pair_uses_point_units() {
        let mut data = [1u32, 2, 2, 8].map(u32::to_le_bytes).concat();
        data.extend(2.0f64.to_le_bytes());
        assert_eq!(read_tracking_runs(&data, "𠮷!!", 360.), [(4, 6, 10.)]);
        assert!(read_tracking_runs(&data[..23], "𠮷!!", 360.).is_empty());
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
        let name_tag_len = 8 + names.len();
        for (id, data) in [(11u32, styles), (16, marks), (57, names)] {
            bytes.extend(id.to_le_bytes());
            bytes.extend((data.len() as u32).to_le_bytes());
            bytes.extend(data);
        }
        let style = decode_style(&bytes, "𠮷あ", 600., (0, 0)).unwrap();
        assert_eq!(style.font_runs, [(4, 7, "PS".into())]);
        let legacy =
            decode_style(&bytes[..bytes.len() - name_tag_len], "𠮷あ", 600., (0, 0)).unwrap();
        assert_eq!(legacy.font_runs, [(4, 7, "明".into())]);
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

        let auxiliary = [4u8, 0, 50, 0, 0, 0, 0, 0, 0, 0, 1, 0, b'A'];
        bytes.extend(47u32.to_le_bytes());
        bytes.extend((auxiliary.len() as u32).to_le_bytes());
        bytes.extend(auxiliary);
        let cache = cached_text_placement(&bytes, (0, 0), false).unwrap();
        assert_eq!(cache.origin, (10, 12));
        assert_eq!(cache.dimensions, (16, 8));
        bytes.extend(33u32.to_le_bytes());
        bytes.extend(4u32.to_le_bytes());
        bytes.extend(16u32.to_le_bytes());
        assert_eq!(
            cached_text_placement(&bytes, (0, 0), false).unwrap().origin,
            (10, 10)
        );
    }

    #[test]
    fn rotated_text_preserves_center_and_rejects_skew() {
        let quad = |x: i32| {
            [0_i32, 0, 600, 800, x, 1100, -400, 300]
                .map(i32::to_le_bytes)
                .concat()
        };
        let bounds = [13., 20., 23., 25.];
        let matrix = text_transform(&quad(200), bounds).unwrap();
        let mut center = tiny_skia::Point::from_xy(18., 22.5);
        matrix.map_point(&mut center);
        assert!((center - tiny_skia::Point::from_xy(18., 22.5)).length() < 1e-4);
        let mut corner = tiny_skia::Point::from_xy(13., 20.);
        matrix.map_point(&mut corner);
        assert!((corner - tiny_skia::Point::from_xy(17., 17.)).length() < 1e-4);
        assert!(text_transform(&quad(250), bounds).is_none());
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
    pub(super) frames: Vec<Option<[i64; 4]>>,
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
        Self {
            dpi,
            frames: vec![],
        }
    }

    fn object_origin(&self, attributes: &[u8], offset: (i64, i64)) -> Result<(i64, i64)> {
        // Tag 45 selects a one-based balloon body. Text array order
        // need not follow the order of the closed contours.
        let frame = match self.frames.as_slice() {
            [] => return Ok(offset),
            [frame] => *frame,
            frames => {
                let mut data = attributes;
                let mut index = None;
                while let Some((tag, payload)) = next_parameter(&mut data) {
                    if tag == 45 {
                        index = u32_at(payload, 0).and_then(|v| v.checked_sub(1));
                        break;
                    }
                }
                index
                    .and_then(|i| frames.get(i as usize))
                    .copied()
                    .flatten()
            }
        };
        let Some(b) = frame else {
            return Ok(offset);
        };
        if absolute_balloon_box(attributes, b) {
            return Ok(offset);
        }
        Ok((
            offset
                .0
                .checked_add((b[0] + b[2]).div_euclid(2))
                .ok_or(Error::OffsetOverflow)?,
            offset
                .1
                .checked_add((b[1] + b[3]).div_euclid(2))
                .ok_or(Error::OffsetOverflow)?,
        ))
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
        let system_fonts = || {
            let mut fonts = fontdb::Database::new();
            fonts.load_system_fonts();
            fonts
        };
        for (text, attributes) in objects.filter(|(text, attrs)| has_ink(text, attrs)) {
            let offset = self.object_origin(attributes, offset)?;
            let style = decode_style(attributes, text, self.dpi, offset);
            if !working.source_only
                && let Some(cache) = cached_text_placement(attributes, offset, balloon)
                && (balloon
                    || !style.as_ref().is_some_and(|s| {
                        if s.recomposed_heading(text) {
                            let db = working.fonts.get_or_insert_with(system_fonts);
                            text_glyphs::family_covers(
                                db,
                                "Arial",
                                text.chars().filter(char::is_ascii),
                            ) && text_glyphs::family_covers(
                                db,
                                "MS PGothic",
                                text.chars().filter(|c| !c.is_ascii()),
                            )
                        } else if let Some(family) = s.recomposed_columns(text) {
                            let db = working.fonts.get_or_insert_with(system_fonts);
                            text_glyphs::missing_family(db, family)
                                && text_glyphs::family_covers(
                                    db,
                                    "MS Gothic",
                                    text.chars().filter(|&c| !matches!(c, '\r' | '\n')),
                                )
                        } else {
                            s.mixed_gothic_caption(text)
                                && text_glyphs::family_covers(
                                    working.fonts.get_or_insert_with(system_fonts),
                                    "MS Gothic",
                                    text.chars(),
                                )
                        }
                    }))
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
            let Some(style) = style else {
                stats.skipped += 1;
                continue;
            };
            let fonts = working.fonts.get_or_insert_with(system_fonts);
            let font_runs: Vec<_> = style
                .font_runs
                .iter()
                .map(|(a, b, name)| (*a, *b, name.as_ref()))
                .collect();
            let layout = TextGlyphLayout {
                transform: style.transform,
                outer_ruby: false,
                tight_ruby: false,
                ruby_pitch: None,
                balloon,
                text,
                font: style.font,
                postscript: style.postscript,
                auxiliary_font: style.auxiliary_font,
                bounds: style.bounds,
                font_size: style.font_size,
                vertical: style.vertical,
                style_flags: style.style_flags,
                font_runs: &font_runs,
                folded_style: style.folded_style,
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
                width_runs: &style.width_runs,
                tracking_runs: &style.tracking_runs,
                line_spacing_runs: &style.line_spacing_runs,
                size_runs: &style.size_runs,
            };
            for ruby in &style.ruby {
                let result = text_glyphs::draw_text(
                    &mut pixmap.as_mut(),
                    fonts,
                    TextGlyphLayout {
                        outer_ruby: ruby.outer,
                        tight_ruby: ruby.tight,
                        ruby_pitch: Some(
                            (ruby.bounds[3] - ruby.bounds[1]) / ruby.reading.chars().count() as f32,
                        ),
                        text: &ruby.reading,
                        font: &ruby.font,
                        postscript: Some(&ruby.font),
                        auxiliary_font: None,
                        bounds: ruby.bounds,
                        font_size: ruby.size,
                        style_flags: 16,
                        font_runs: &[],
                        folded_style: 0,
                        style_runs: &[],
                        decoration_runs: &[vec![], vec![]],
                        width_runs: &[],
                        tracking_runs: &[],
                        line_spacing_runs: &[],
                        size_runs: &[],
                        ..layout
                    },
                );
                stats.missing_glyphs += result.missing_glyphs;
                stats.substituted_font |= result.substituted_font;
                stats.skipped += usize::from(!result.drawn);
            }
            if text.trim().is_empty() {
                stats.drawn += usize::from(!style.ruby.is_empty());
                stats.skipped += usize::from(style.ruby.is_empty());
                continue;
            }
            let layout = TextGlyphLayout {
                bounds: ruby_parent_ink_bounds(style.bounds, style.font_size, &style.ruby),
                ..layout
            };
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
    let mut auxiliary = false;
    let mut vertical = false;
    let mut quad = &[][..];
    while !bytes.is_empty() {
        let (tag, payload) = next_parameter(&mut bytes)?;
        match tag {
            42 if bounds.is_none() && payload.len() == 16 => {
                bounds = Some(text_bounds(payload, offset)?)
            }
            33 => vertical = u32_at(payload, 0)? & 16 != 0,
            47 => auxiliary = auxiliary_font_name(payload).is_some(),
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
        // Balloon bounds already anchor the padded raster. Horizontal
        // point text with an auxiliary face also includes its baseline
        // padding in the raster origin. Keep the padded decode size.
        let (x, y) = if balloon || (auxiliary && !vertical && pad_left == 0) {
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

// Erasing the parent text can leave a visible reading on placeholder spaces.
pub(super) fn has_ink(text: &str, mut attributes: &[u8]) -> bool {
    if !text.trim().is_empty() {
        return true;
    }
    while let Some((tag, payload)) = next_parameter(&mut attributes) {
        if tag == 19
            && records(payload, 12).any(|r| {
                r.get(12..14) == Some(&[0, 0]) && r.get(22..24).is_some_and(|count| count != [0, 0])
            })
        {
            return true;
        }
    }
    false
}

struct Ruby {
    outer: bool,
    tight: bool,
    reading: String,
    font: String,
    size: f32,
    bounds: [f32; 4],
}

// Tag 19 uses UTF-16 offsets into the original string, including both
// units of a CRLF. The reading and font name follow the two unit counts.
#[cfg(test)]
fn vertical_ruby(
    payload: &[u8],
    text: &str,
    bounds: &mut [f32; 4],
    size: f32,
    spacing: &[(usize, usize, f32)],
) -> Vec<Ruby> {
    vertical_ruby_layout(payload, text, bounds, size, spacing, true)
}

// The same wide cells used by converted_centers can carry an inner
// reading. Their side bearings are wider than ordinary Gothic cells.
fn wide_ruby_centers(
    span: f32,
    size: f32,
    offsets: impl Iterator<Item = usize>,
    spacing: &[(usize, usize, f32)],
) -> Option<Vec<f32>> {
    let em = size.floor().max(1.);
    let mut columns = vec![(em, 1.)];
    for offset in offsets.skip(1) {
        let extra = spacing
            .iter()
            .find(|&&(a, b, _)| a <= offset && offset < b)?
            .2;
        columns.push((em, 1. + extra / em));
    }
    let cells: f32 = columns.iter().map(|&(_, pitch)| pitch).sum();
    if cells <= 1. || (span - cells * 1.33 * em).abs() > 0.06 * em {
        return None;
    }
    text_glyphs::converted_centers(span, &columns, |_| false)
}

#[test]
fn inner_reading_follows_wide_parent_cells() {
    let spacing = [(0, 4, 0.), (4, 8, 50.)];
    let centers = wide_ruby_centers(332.5, 100., [0, 4].into_iter(), &spacing).unwrap();
    assert!((centers[0] - 266.).abs() < 0.001);
    assert!((centers[1] - 66.5).abs() < 0.001);
    assert!(wide_ruby_centers(260., 100., [0, 4].into_iter(), &spacing).is_none());
}

// A tight outer reading overlaps the bearing of the first parent column.
// Offset the parent by half the 4% column padding, keeping both the
// reading's anchor and the distance between parent columns unchanged.
fn ruby_parent_ink_bounds(mut bounds: [f32; 4], em: f32, readings: &[Ruby]) -> [f32; 4] {
    if readings
        .iter()
        .any(|r| r.tight && r.outer && r.bounds[0] < bounds[2])
    {
        let bearing = (em * 0.02).round();
        bounds[0] -= bearing;
        bounds[2] -= bearing;
    }
    bounds
}

fn vertical_ruby_layout(
    payload: &[u8],
    text: &str,
    bounds: &mut [f32; 4],
    size: f32,
    spacing: &[(usize, usize, f32)],
    converted: bool,
) -> Vec<Ruby> {
    let ranges = text_ranges(
        records(payload, 12).filter_map(|r| {
            let (start, end) = run_bounds(r)?;
            let word = |at: usize| Some(u16::from_le_bytes(r.get(at..at + 2)?.try_into().ok()?));
            let mode = word(12)?;
            // Mode zero anchors the reading at the column start, even
            // when the annotated text is still present.
            if !matches!(mode, 0 | 1 | 5 | 9 | 13) {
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
            let raw_em = size * f32::from(ratio) / 100.;
            let em = if mode == 0 {
                raw_em.ceil()
            } else {
                raw_em.round()
            }
            .max(1.);
            // Signed adjustments in thousandths of the reading em.
            // The first is along the line, the second across columns.
            let shift = em * f32::from(word(16)? as i16) / 1000.;
            let gap = em * f32::from(word(18)? as i16) / 1000.;
            let inset = if mode == 0 && text.trim().is_empty() {
                raw_em.floor().max(1.)
            } else {
                em
            };
            Some((start, end, (reading, font, em, shift, gap, mode, inset)))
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
    let span = bounds[2] - bounds[0];
    let use_span = rows.len() > 1
        && span > width + 2.
        && !ranges.iter().any(|(start, _, _)| *start < rows[1].0);
    let wide = (converted && use_span)
        .then(|| wide_ruby_centers(span, size, rows.iter().map(|r| r.0), spacing))
        .flatten();
    let mut output = vec![];
    let mut reserved = span;
    let mut overhang = 0_f32;
    for (start, end, (reading, font, em, shift, gap, mode, inset)) in ranges {
        let Some(&(offset, row, x)) = rows.iter().rev().find(|r| r.0 <= start) else {
            continue;
        };
        if end > offset + row.len() {
            continue;
        }
        // Centered outer readings sit alongside a full set of wide
        // cells. Test the span without the reading and its signed gap.
        let wide_parent = if converted && mode == 1 && offset == 0 && rows.len() > 1 && gap >= 0. {
            let parent = span - em - gap;
            wide_ruby_centers(parent, size, rows.iter().map(|r| r.0), spacing)
                .map(|positions| (parent, positions[0]))
        } else {
            None
        };
        let natural = reading.chars().count() as f32 * em;
        let cells = |s: &str| {
            s.chars()
                .map(|c| if c == ' ' { 0.25 } else { 1. })
                .sum::<f32>()
        };
        // Short readings distribute over the entire annotated range.
        // Long ones may overhang both ends without condensing the glyphs.
        let parent = cells(&text[start..end]);
        // A centered proportional Gothic reading beside a single converted
        // column uses condensed integral cells. Retain the full ink size.
        let compact_pitch = (converted
            && rows.len() == 1
            && mode == 1
            && font == "ＭＳ Ｐゴシック"
            && span >= size + em
            && reading.chars().count() > 1)
            .then(|| (em * 0.9).ceil());
        let mut len = natural.max(parent * size.round());
        if mode == 1 || mode == 9 {
            // Centered legacy readings use a slightly condensed pitch.
            len = if let Some(pitch) = compact_pitch {
                pitch * reading.chars().count() as f32
            } else if (wide.is_some() || wide_parent.is_some())
                && start == offset
                && natural > parent * size.round()
            {
                // A long reading at the head of a wide column uses
                // integral, condensed cells on both sides of the parent.
                (em * 0.9).round() * reading.chars().count() as f32
            } else {
                natural * 0.94
            };
            if start == offset {
                overhang = overhang.max((len - parent * size.round()) * 0.5);
            }
        } else if mode == 5 && reading.chars().count() > 1 {
            // The first and last em boxes align with the parent edges.
            // The glyph renderer takes a cell pitch, including both
            // half cells outside the first and last glyph centers.
            let count = reading.chars().count() as f32;
            len = (len - em) * count / (count - 1.);
        }
        let center = cells(&text[offset..start]) + parent * 0.5;
        let mut y = bounds[1] + center * size.round() - len / 2. + shift.round();
        if mode == 0 && start == offset {
            y = bounds[1] + shift.round();
        }
        // The prefix is local to this column. Single-column converted
        // readings already account for all compact advances below.
        if converted && rows.len() > 1 {
            y -= text[offset..start].matches('・').count() as f32
                * text_glyphs::converted_spacing('・', size.floor()).1;
        }
        // Converted proportional text includes the parent side bearings
        // in its saved span. Put the reading beside the ink, preserving
        // those bearings on the parent and the compact kana advance.
        if mode != 13 && rows.len() == 1 && span >= size + em {
            let parent_width = span - em;
            // When both columns use the legacy wide pitch, subtract
            // the entire ruby cell from the parent span. The reading
            // itself stays anchored to the original outside edge.
            let parent_span = if compact_pitch.is_some()
                && (span - (size.floor() + em) * 1.33).abs() <= size * 0.06
            {
                span - (em * 1.33).round()
            } else {
                parent_width
            };
            reserved = reserved.min(parent_span);
            y -= text[..start]
                .chars()
                .map(|ch| text_glyphs::converted_spacing(ch, size).1)
                .sum::<f32>();
            // The signed gap is measured to the reading cell, not its ink.
            let bearing = (em - compact_pitch.unwrap_or(em)) * 0.5;
            let left = bounds[0] + (parent_width + size) * 0.5 + gap - bearing;
            output.push(Ruby {
                outer: false,
                tight: mode == 0,
                reading,
                font,
                size: em,
                bounds: [left, y, left + em, y + len],
            });
            continue;
        }
        let incoming_pitch = rows.len() > 1
            && spacing.len() > 1
            && spacing[0].2 == 0.
            && spacing.iter().any(|r| r.2 != 0.);
        let outer = offset == 0 && span > width;
        let room_for_reading = outer && rows.len() > 1 && span >= width * 1.04 + em;
        let expanded = converted && room_for_reading;
        // Mode zero also occurs with a modern default face and a
        // legacy family specified only in the parent style run.
        let leading = mode == 0 && room_for_reading && !text.trim().is_empty();
        if (mode != 13 || incoming_pitch || expanded) && rows.len() > 1 && offset == 0 {
            // Converted text can store zero spacing for the first
            // column. The following columns carry the incoming pitch.
            // Blank paragraphs occupy integral columns too. Rounding
            // their pitch only at the end shifts all the columns to the
            // right of a blank, especially in long vertical captions.
            let cell = (size * 1.04).ceil();
            let integral = expanded && rows.iter().any(|r| r.1.trim().is_empty());
            let source = size;
            let size = size.floor().max(1.);
            let advance = rows
                .iter()
                .skip(1)
                .map(|&(at, _, _)| {
                    let extra = spacing
                        .iter()
                        .find(|&&(a, b, _)| a <= at && at < b)
                        .map_or(0., |r| r.2);
                    if integral {
                        (cell * (1. + extra / source)).round()
                    } else {
                        size + extra
                    }
                })
                .sum::<f32>();
            let parent_width = if let Some((parent, _)) = wide_parent {
                parent
            } else if leading {
                // A leading reading reserves its own cell. Keep the
                // accumulated column rounding in the parent span.
                span - em
            } else if integral {
                cell + advance
            } else {
                ((size + advance) * 1.04).round()
            };
            if parent_width < span {
                reserved = reserved.min(parent_width);
            }
        }
        let left = if let Some((_, center)) = wide_parent {
            bounds[0] + center + size.round() * 0.5 + gap
        } else if leading {
            // The reading overlaps the outside bearing of the parent.
            bounds[2] - em - (em * 0.3125).round() + gap
        } else if outer {
            // An erased parent leaves the reading at the outer edge.
            // The saved cell is rounded outwards, its offset downwards.
            bounds[2] - inset
        } else if use_span {
            let index = rows.partition_point(|r| r.0 < offset);
            let center = wide.as_ref().map_or_else(
                || text_glyphs::column_center(span, size.round(), rows.len(), index),
                |positions| positions[index],
            );
            (bounds[0] + center + size.round() * 0.5 + gap).min(bounds[2] - em)
        } else {
            (bounds[0] + width - x + size.round() + gap).min(bounds[2] - em)
        };
        if mode == 13 && outer && !incoming_pitch && !expanded {
            reserved = reserved.min(width);
        }
        output.push(Ruby {
            outer,
            tight: mode == 0,
            reading,
            font,
            size: em,
            bounds: [left, y, left + em, y + len],
        });
    }
    // A reading above the first character moves the entire block,
    // including adjacent columns. Never shift the parent past its box.
    if overhang > 0. {
        let longest = rows
            .iter()
            .map(|(_, row, _)| {
                // Terminal horizontal marks occupy one vertical cell.
                let prefix = row.trim_end_matches(['!', '?']);
                if converted && (2..=4).contains(&(row.len() - prefix.len())) {
                    prefix.chars().count() + 1
                } else {
                    row.chars().count()
                }
            })
            .max()
            .unwrap_or(0);
        let available = bounds[3] - bounds[1] - longest as f32 * size.floor();
        let inset = overhang.round().min(available.max(0.));
        bounds[1] += inset;
        for ruby in &mut output {
            ruby.bounds[1] += inset;
            ruby.bounds[3] += inset;
        }
    }
    if reserved < span {
        bounds[2] = bounds[0] + reserved;
    }
    output
}

struct TextStyle<'a> {
    transform: Transform,
    ruby: Vec<Ruby>,
    font: &'a str,
    postscript: Option<&'a str>,
    auxiliary_font: Option<&'a str>,
    font_size: f32,
    vertical: bool,
    style_flags: u32,
    font_runs: Vec<(usize, usize, std::borrow::Cow<'a, str>)>,
    folded_style: u32,
    style_runs: Vec<(usize, usize, u32)>,
    decoration_runs: [Vec<(usize, usize, bool)>; 2],
    anti_alias: bool,
    color: [u8; 3],
    bounds: [f32; 4],
    alignment: TextAlignment,
    width_runs: Vec<(usize, usize, f32)>,
    tracking_runs: Vec<(usize, usize, f32)>,
    line_spacing_runs: Vec<(usize, usize, f32)>,
    size_runs: Vec<(usize, usize, f32)>,
}

impl TextStyle<'_> {
    fn recomposed_columns(&self, text: &str) -> Option<&str> {
        let [(0, end, family)] = self.font_runs.as_slice() else {
            return None;
        };
        (self.vertical
            && self.font == "メイリオ"
            && self.postscript.is_none()
            && *end == text.len()
            && self.tracking_runs.is_empty()
            && self.size_runs.is_empty()
            && self.ruby.is_empty()
            && text_glyphs::lines(text)
                .filter(|(_, s)| !s.is_empty())
                .nth(1)
                .is_some()
            // A converted ComicStudio run can also retain obsolete ink
            // inside matching bounds. Only Mincho needs a bearing change.
            && matches!(family.as_ref(), "ComicStudio-GA" | "ＤＦＧ極太明朝体" | "HG明朝B")
            && text_glyphs::uniform_antique_columns(self.auxiliary_font, &self.line_spacing_runs))
        .then_some(family.as_ref())
    }

    // Imported headings with an auxiliary face can retain the heavier
    // original raster even though CSP displays the recomposed row.
    fn recomposed_heading(&self, text: &str) -> bool {
        !self.vertical
            && self.font == "A-OTF 新ゴ Pro H"
            && self.auxiliary_font.is_some()
            && self.postscript.is_none()
            && self.font_runs.is_empty()
            && self.tracking_runs.is_empty()
            && self.size_runs.is_empty()
            && self.ruby.is_empty()
            && !text.contains(['\r', '\n'])
            && text_glyphs::shin_go_baseline(
                self.font_size,
                self.bounds[3] - self.bounds[1],
                self.auxiliary_font,
            )
            .is_some()
    }

    // Converted horizontal captions mixing fixed and proportional Gothic
    // can retain the original lettering even when CSP recomposes the
    // editable runs. A matching raster size alone is insufficient.
    fn mixed_gothic_caption(&self, text: &str) -> bool {
        if self.vertical
            || self.font != "メイリオ"
            || self.auxiliary_font.is_none()
            || self.postscript.is_some()
            || self.font_runs.len() < 2
            || text.contains(['\r', '\n'])
            || !self.ruby.is_empty()
        {
            return false;
        }
        let mut end = 0;
        let mut mixed = false;
        for (start, stop, name) in &self.font_runs {
            if *start != end || !matches!(name.as_ref(), "HGS重ね角ｺﾞｼｯｸH" | "HGP創英角ｺﾞｼｯｸUB")
            {
                return false;
            }
            mixed |= *name != self.font_runs[0].2;
            end = *stop;
        }
        mixed && end == text.len()
    }
}

// Tag 47 can carry a second family name even when there are no
// ruby runs. It does not replace the object's primary font.
fn auxiliary_font_name(payload: &[u8]) -> Option<&str> {
    if payload.get(..2)? != 4u16.to_le_bytes() {
        return None;
    }
    let len = usize::from(u16::from_le_bytes(payload.get(10..12)?.try_into().ok()?));
    str::from_utf8(payload.get(12..12 + len)?)
        .ok()
        .filter(|name| !name.is_empty())
}

#[test]
fn auxiliary_family_uses_a_bounded_utf8_byte_count() {
    let mut data = vec![4, 0, 50, 0, 0, 0, 0, 0, 0, 0, 3, 0];
    assert_eq!(auxiliary_font_name(&data), None);
    data.extend_from_slice("字A".as_bytes());
    assert_eq!(auxiliary_font_name(&data), Some("字"));
    data[10] = 2;
    assert_eq!(auxiliary_font_name(&data), None);
    data[10] = 0;
    assert_eq!(auxiliary_font_name(&data), None);
    assert_eq!(auxiliary_font_name(&data[..11]), None);
}

fn decode_style<'a>(
    mut bytes: &'a [u8],
    text: &str,
    dpi: f64,
    offset: (i64, i64),
) -> Option<TextStyle<'a>> {
    let (mut font, mut size, mut bounds) = (None, None, None);
    let mut quad = &[][..];
    let mut style_flags = 0;
    let mut anti_alias = true;
    let mut color = [0; 3];
    let mut alignment = TextAlignment::Start;
    let mut decorations = [&[][..]; 2];
    let mut widths = &[][..];
    let mut tracking = &[][..];
    let mut spacing = &[][..];
    let mut ruby = &[][..];
    let mut runs = &[][..];
    let mut font_names = &[][..];
    let mut auxiliary_font = None;
    while !bytes.is_empty() {
        let (tag, payload) = next_parameter(&mut bytes)?;
        match tag {
            11 => runs = payload,
            12 => alignment = read_alignment(payload),
            13 => spacing = payload,
            14 => tracking = payload,
            26 => widths = payload,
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
            47 => auxiliary_font = auxiliary_font_name(payload),
            48 => anti_alias = u32_at(payload, 0)? != 2,
            57 => font_names = payload,
            64 => quad = payload,
            _ => {}
        }
    }
    let mut bounds = bounds?;
    if bounds[2] <= bounds[0] || bounds[3] <= bounds[1] {
        return None;
    }
    let transform = text_transform(quad, bounds)?;
    // Apply run percentages before narrowing to f32. For example, 16 pt at
    // 600 dpi scaled to 93.75% is exactly 125 px. Rounding the base first
    // can lose a pixel per character when legacy advances are truncated.
    let base_size = f64::from(size?) * dpi / 7_200.0;
    let font_size = base_size as f32;
    if !valid_font_size(font_size) {
        return None;
    }
    let font = font?;
    let names = postscript_names(font_names);
    let line_spacing_runs = read_line_spacing_runs(spacing, text, font_size);
    let mut ruby = if style_flags & 16 != 0 {
        vertical_ruby_layout(
            ruby,
            text,
            &mut bounds,
            font_size,
            &line_spacing_runs,
            !names.contains_key(font) && text_glyphs::uses_legacy_gothic_fallback(font),
        )
    } else {
        vec![]
    };
    for run in &mut ruby {
        if let Some(ps) = names.get(run.font.as_str()) {
            run.font = ps.to_string();
        }
    }
    if let Some(ink) = uniform_run_color(runs, text) {
        color = ink;
    }
    Some(TextStyle {
        transform,
        ruby,
        font,
        postscript: names.get(font).copied(),
        auxiliary_font,
        font_runs: text_ranges(
            records(runs, 4).filter_map(|record| {
                let (start, end) = run_bounds(record)?;
                let name = run_font_name(record)?;
                // Older objects omit the PostScript table. Preserve explicit
                // family changes without replacing the default face.
                let face = match names.get(name.as_str()) {
                    Some(&ps) => std::borrow::Cow::Borrowed(ps),
                    None if name != font => std::borrow::Cow::Owned(name),
                    None => return None,
                };
                Some((start, end, face))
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
        width_runs: read_width_runs(widths, text),
        tracking_runs: read_tracking_runs(tracking, text, dpi),
        size_runs: read_size_runs(runs, text, base_size),
        folded_style: uniform_folded_style(runs, text),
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

// Tag 42 is the unrotated box. Tag 64 describes its corners in
// hundredths of a pixel relative to the object's local origin.
fn text_transform(quad: &[u8], [l, t, r, b]: [f32; 4]) -> Option<Transform> {
    if upright_quad_padding(quad).is_some() {
        return Some(Transform::identity());
    }
    let [x0, y0, x1, y1, x2, y2, x3, y3] = text_quad(quad)?.map(|v| f64::from(v) / 100.);
    let (dx, dy) = (x1 - x0, y1 - y0);
    let (ex, ey) = (x3 - x0, y3 - y0);
    let w = dx.hypot(dy);
    let h = ex.hypot(ey);
    if w < 1.
        || h < 1.
        || (w - f64::from(r - l)).abs() > 1.
        || (h - f64::from(b - t)).abs() > 1.
        || (x2 - x1 - ex).hypot(y2 - y1 - ey) > 0.04
        || (ex + h * dy / w).hypot(ey - h * dx / w) > 0.04 * (1. + h / w)
    {
        return None;
    }
    let (cos, sin) = ((dx / w) as f32, (dy / w) as f32);
    let (x, y) = ((l + r) * 0.5, (t + b) * 0.5);
    Some(Transform::from_row(
        cos,
        sin,
        -sin,
        cos,
        x - cos * x + sin * y,
        y - sin * x - cos * y,
    ))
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

// Tag 26 stores horizontal and vertical percentages in UTF-16 ranges.
// Vertical type can change the glyph width independently of its advance.
fn read_width_runs(payload: &[u8], text: &str) -> Vec<(usize, usize, f32)> {
    text_ranges(
        records(payload, 12).filter_map(|record| {
            let (start, end) = run_bounds(record)?;
            let width = f64_at(record, 12)?;
            let height = f64_at(record, 20)?;
            ((1.0..=1000.0).contains(&width) && width != 100. && height == 100.).then_some((
                start,
                end,
                (width / 100.) as f32,
            ))
        }),
        text,
    )
}

#[test]
fn vertical_width_ranges_follow_utf16_and_reject_partial_or_invalid_scales() {
    let mut data = vec![];
    for n in [2u32, 0, 2, 16] {
        data.extend(n.to_le_bytes());
    }
    data.extend(175f64.to_le_bytes());
    data.extend(100f64.to_le_bytes());
    for n in [2u32, 1, 16] {
        data.extend(n.to_le_bytes());
    }
    data.extend(75f64.to_le_bytes());
    data.extend(100f64.to_le_bytes());
    let read = |bytes: &[u8]| read_width_runs(bytes, "𠮷山");
    assert_eq!(read(&data), [(0, 4, 1.75), (4, 7, 0.75)]);
    assert_eq!(read(&data[..data.len() - 1]), [(0, 4, 1.75)]);
    data[16..24].copy_from_slice(&f64::NAN.to_le_bytes());
    assert_eq!(read(&data), [(4, 7, 0.75)]);
    data[44..52].copy_from_slice(&0f64.to_le_bytes());
    assert!(read(&data).is_empty());
}

// Tag 14 ranges are in UTF-16 units and the spacing is in points.
fn read_tracking_runs(payload: &[u8], text: &str, dpi: f64) -> Vec<(usize, usize, f32)> {
    text_ranges(
        records(payload, 12).filter_map(|record| {
            let (start, end) = run_bounds(record)?;
            let px = (f64_at(record, 12)? * dpi / 72.) as f32;
            (px.is_finite() && px != 0. && px.abs() <= 4096.).then_some((start, end, px))
        }),
        text,
    )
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
// Older text records keep the object color as a default even when
// every character has a different explicit ink. Offsets count UTF-16 units.
fn uniform_run_color(payload: &[u8], text: &str) -> Option<[u8; 3]> {
    let mut next = 0;
    let mut ink = None;
    for record in records(payload, 4) {
        let (start, end) = run_bounds(record)?;
        if start != next || record.get(13)? & 1 == 0 {
            return None;
        }
        let rgb = [*record.get(15)?, *record.get(17)?, *record.get(19)?];
        if ink.is_some_and(|c| c != rgb) {
            return None;
        }
        ink = Some(rgb);
        next = end;
    }
    if next as usize == text.encode_utf16().count() {
        ink
    } else {
        None
    }
}

// A single face run can carry bold/italic for embedded Latin cells
// even when the legacy object's default flags only specify direction.
fn uniform_folded_style(payload: &[u8], text: &str) -> u32 {
    if u32_at(payload, 0) == Some(1)
        && let Some(record) = records(payload, 4).next()
        && let Some((0, end)) = run_bounds(record)
        && end as usize == text.encode_utf16().count()
    {
        return u32::from(record.get(12).copied().unwrap_or_default() & 3);
    }
    0
}

#[test]
fn folded_style_requires_a_complete_utf16_range() {
    let mut bytes = [1u32, 0, 4, 10].map(u32::to_le_bytes).concat();
    bytes.extend([1, 3]);
    assert_eq!(uniform_folded_style(&bytes, "𠮷!!"), 1);
    assert_eq!(uniform_folded_style(&bytes, "あ!!"), 0);
}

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

fn read_size_runs(payload: &[u8], text: &str, base_size: f64) -> Vec<(usize, usize, f32)> {
    text_ranges(
        records(payload, 4).filter_map(|record| {
            let (start, end) = run_bounds(record)?;
            let size = (base_size * f64_at(record, 20)? / 100.0) as f32;
            (record.get(13)? & 2 != 0 && valid_font_size(size) && size != base_size as f32)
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

// Converted balloons may already express tag 42 in layer coordinates.
// The last line's advance box can extend past the border. Require a
// box that fits the frame in size and whose center is inside it before
// translation, but outside it after adding the frame center.
pub(super) fn absolute_balloon_box(mut bytes: &[u8], frame: [i64; 4]) -> bool {
    let mut rect = None;
    let mut empty_quad = false;
    while let Some((tag, payload)) = next_parameter(&mut bytes) {
        match tag {
            42 if payload.len() == 16 => rect = text_bounds(payload, (0, 0)),
            64 => empty_quad = payload == [0; 32],
            _ => {}
        }
    }
    let Some([left, top, right, bottom]) = rect else {
        return false;
    };
    let [l, t, r, b] = frame;
    empty_quad
        && right - left <= r - l
        && bottom - top <= b - t
        && (2 * l..=2 * r).contains(&(left + right))
        && (2 * t..=2 * b).contains(&(top + bottom))
        && right > left
        && bottom > top
        && ((left + right).abs() > r - l || (top + bottom).abs() > b - t)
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
