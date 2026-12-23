//! Construct records and pixels from individual rules. No saved document is needed.
use super::*;
use crate::{RasterDocumentBuilder, RasterLayerOptions};
use rusqlite::{Connection, MAIN_DB};
use std::io::Cursor;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Boundary {
    None,
    Edge,
    Standard,
    Vivid,
}

fn payload(boundary: Boundary, line: bool, tone: bool) -> Vec<u8> {
    make_payload(boundary, line, tone, false)
}

fn make_payload(boundary: Boundary, line: bool, tone: bool, texture: bool) -> Vec<u8> {
    let mut data = vec![0; 4];
    data.extend(2_u32.to_be_bytes());
    let edge = boundary != Boundary::None;
    for (name, len) in [
        ("EffectEdge", 24),
        ("EffectTone", 76),
        ("EffectTextureMap", if texture { 12 } else { 4 }),
        ("EffectApplyOpacity", 4),
        ("EffectToneAreaColor", 4),
        ("EffectTonePosterize", 4),
        ("EffectWaterEdge", 56),
        ("EffectLine", 96),
    ] {
        data.extend((name.len() as u32).to_be_bytes());
        data.extend(name.encode_utf16().flat_map(u16::to_be_bytes));
        if !matches!(name, "EffectEdge" | "EffectTone") {
            data.extend((len as u32 + 4).to_be_bytes());
        }
        let mut p = vec![0; len];
        match name {
            "EffectEdge" if edge => {
                p[3] = 1;
                p[4..12].copy_from_slice(&3_f64.to_be_bytes());
                p[12..].fill(255);
            }
            "EffectTone" if tone => {
                for (offset, word) in [(0, 1_u32), (12, 1), (20, 20), (32, 1), (40, 45), (44, 30)] {
                    p[offset..offset + 4].copy_from_slice(&word.to_be_bytes());
                }
                p[4..12].copy_from_slice(&72_f64.to_be_bytes());
                p[24..32].copy_from_slice(&60_f64.to_be_bytes());
            }
            "EffectWaterEdge" if matches!(boundary, Boundary::Standard | Boundary::Vivid) => {
                p[3] = 1;
                p[39] = u8::from(boundary == Boundary::Vivid);
                for (offset, value) in [
                    (4, 2_f64),
                    (12, 50.),
                    (20, 20.),
                    (28, 10.),
                    (40, 100.),
                    (48, 50.),
                ] {
                    p[offset..offset + 8].copy_from_slice(&value.to_be_bytes());
                }
            }
            "EffectLine" if line => {
                p[3] = 1;
                p[7] = 1;
                p[8..12].fill(240);
                p[31] = 15;
                for offset in [32, 40] {
                    p[offset..offset + 8].copy_from_slice(&5_f64.to_be_bytes());
                }
                p[51] = 4;
                for i in 0..4 {
                    p[55 + i * 8] = i as u8;
                    p[59 + i * 8] = 1;
                }
                // A single inactive node suffices for this version.
                p[87] = 1;
            }
            "EffectTextureMap" if texture => {
                p[3] = 1;
                p[7] = 50;
                p[8..].copy_from_slice(&0x7fffffff_u32.to_be_bytes());
            }
            "EffectApplyOpacity" => p[3] = 1,
            _ => {}
        }
        data.extend(p);
    }
    data.extend(
        [u32::from(edge), 1, 200, 1, 1]
            .into_iter()
            .flat_map(u32::to_be_bytes),
    );
    let len = data.len() as u32;
    data[..4].copy_from_slice(&len.to_be_bytes());
    data
}

fn setup(input: RasterImage) -> (ClipFile<Cursor<Vec<u8>>>, Database) {
    setup_layers(input, None)
}

fn setup_layers(
    input: RasterImage,
    base: Option<RasterImage>,
) -> (ClipFile<Cursor<Vec<u8>>>, Database) {
    setup_stack(input, None, base)
}

fn setup_stack(
    input: RasterImage,
    middle: Option<RasterImage>,
    base: Option<RasterImage>,
) -> (ClipFile<Cursor<Vec<u8>>>, Database) {
    let mut builder =
        RasterDocumentBuilder::new(input.width(), input.height(), Limits::default()).unwrap();
    if let Some(base) = base {
        builder
            .add_layer(base, RasterLayerOptions::new("base"))
            .unwrap();
    }
    if let Some(middle) = middle {
        builder
            .add_layer(middle, RasterLayerOptions::new("middle"))
            .unwrap();
    }
    builder
        .add_layer(input, RasterLayerOptions::new("ink"))
        .unwrap();
    setup_builder(builder)
}

fn setup_builder(builder: RasterDocumentBuilder) -> (ClipFile<Cursor<Vec<u8>>>, Database) {
    setup_bytes(builder.build().unwrap())
}

fn setup_masked(image: RasterImage, mask: &[u8]) -> (ClipFile<Cursor<Vec<u8>>>, Database) {
    setup_masked_with_default(image, mask, false)
}

fn setup_masked_with_default(
    image: RasterImage,
    mask: &[u8],
    white: bool,
) -> (ClipFile<Cursor<Vec<u8>>>, Database) {
    setup_masked_pair(image, mask, white, None, false)
}

fn setup_masked_pair(
    image: RasterImage,
    mask: &[u8],
    white: bool,
    companion: Option<RasterImage>,
    masked_base: bool,
) -> (ClipFile<Cursor<Vec<u8>>>, Database) {
    let dimensions = (image.width(), image.height());
    let (clip, _) = if masked_base {
        setup_layers(companion.unwrap(), Some(image))
    } else {
        setup_layers(image, companion)
    };
    let name = if masked_base { "base" } else { "ink" };
    let (clip, db) = attach_mask(clip, name, dimensions, mask, white);
    db.connection()
        .execute(
            "UPDATE Layer SET LayerType=3,LayerVisibility=3,LayerMasking=?1 WHERE LayerLayerMaskMipmap=1000",
            [white],
        )
        .unwrap();
    (clip, db)
}

fn attach_mask(
    mut clip: ClipFile<Cursor<Vec<u8>>>,
    name: &str,
    dimensions: (u32, u32),
    mask: &[u8],
    white: bool,
) -> (ClipFile<Cursor<Vec<u8>>>, Database) {
    let (body, attr) = crate::builder::test_mask_tile(dimensions.0, dimensions.1, mask, white);
    let mut writer = clip.writer().unwrap();
    let identifier = format!("extrnlid{:032X}", 1000);
    writer
        .add_external_body(identifier.as_bytes(), body)
        .unwrap();
    let conn = writer.database_mut().connection_mut();
    conn.execute(
        "INSERT INTO Offscreen VALUES(NULL,1000,2,3,?1,?2)",
        params![attr, identifier.as_bytes()],
    )
    .unwrap();
    conn.execute_batch(
        "INSERT INTO MipmapInfo VALUES(NULL,1000,2,3,100,1000,0);
        INSERT INTO Mipmap VALUES(NULL,1000,2,3,1,1000);",
    )
    .unwrap();
    conn.execute(
        "UPDATE Layer SET LayerLayerMaskMipmap=1000 WHERE LayerName=?1",
        [name],
    )
    .unwrap();
    let mut bytes = Vec::new();
    writer.write_to(&mut bytes).unwrap();
    setup_bytes(bytes)
}

fn setup_bytes(bytes: Vec<u8>) -> (ClipFile<Cursor<Vec<u8>>>, Database) {
    let mut clip = ClipFile::open(Cursor::new(bytes)).unwrap();
    let mut original = clip.open_database().unwrap();
    let bytes = original.connection_mut().serialize(MAIN_DB).unwrap();
    let mut db = Connection::open_in_memory().unwrap();
    db.deserialize_read_exact(MAIN_DB, &*bytes, bytes.len(), false)
        .unwrap();
    db.execute_batch(
        "
        ALTER TABLE Layer ADD COLUMN SpecialRulerManager INTEGER;
        ALTER TABLE Layer ADD COLUMN RulerRange INTEGER;
        ALTER TABLE Layer ADD COLUMN OutputAttribute INTEGER;
        ALTER TABLE Layer ADD COLUMN LayerColorTypeIndex INTEGER;
        ALTER TABLE Layer ADD COLUMN LayerColorTypeBlackChecked INTEGER;
        ALTER TABLE Layer ADD COLUMN LayerColorTypeWhiteChecked INTEGER;
        ALTER TABLE Layer ADD COLUMN LayerEffectInfo BLOB;
        ALTER TABLE Layer ADD COLUMN FilterLayerInfo BLOB;
        ALTER TABLE Layer ADD COLUMN SpecialRenderType INTEGER;
        ALTER TABLE Layer ADD COLUMN ResizableImageInfo BLOB;
        ALTER TABLE Layer ADD COLUMN ResizableOriginalMipmap INTEGER;
        ALTER TABLE Layer ADD COLUMN DrawToRenderOffscreenType INTEGER;
        ALTER TABLE Layer ADD COLUMN DrawUpperMipmapForMonochromeIndex INTEGER;
        ALTER TABLE Layer ADD COLUMN DrawUpperMipmapForMonochromeUse INTEGER;
        ALTER TABLE Layer ADD COLUMN DrawColorEnable INTEGER;
        ALTER TABLE Layer ADD COLUMN DrawColorMainRed INTEGER DEFAULT 0;
        ALTER TABLE Layer ADD COLUMN DrawColorMainGreen INTEGER DEFAULT 0;
        ALTER TABLE Layer ADD COLUMN DrawColorMainBlue INTEGER DEFAULT 4294967295;
        ALTER TABLE Layer ADD COLUMN DrawColorSubRed INTEGER DEFAULT 4294967295;
        ALTER TABLE Layer ADD COLUMN DrawColorSubGreen INTEGER DEFAULT 4294967295;
        ALTER TABLE Layer ADD COLUMN DrawColorSubBlue INTEGER DEFAULT 4294967295;
    ",
    )
    .unwrap();
    for (name, value) in [
        ("PreviewColorTypeIndex", 2_i64),
        ("PreviewColorTypeBlackChecked", 1),
        ("PreviewColorTypeWhiteChecked", 1),
        ("PreviewColorTypeColorToAlpha", 1),
        ("PreviewColorTypeApplyOpacity", 1),
        ("PreviewColorTypeThresholdImage", 0x8000_0000),
        ("PreviewColorTypeThresholdAlpha", 0x8000_0000),
        ("PreviewColorTypeApplyOpacityNewRender", 1),
        ("LayerEffectEdgeNewRender", 1),
        ("EffectLayerRenderType", 10),
        ("EffectRenderType", 10),
        ("EffectReferAreaType", 10),
        ("EffectSetUpdateRectType", 10),
        ("EffectOffscreenFixType", 10),
        ("EffectOffscreenMoveType", 10),
        ("DrawUpperMipmapForLineIndex", 2),
        ("DrawUpperMipmapForLineFlag", 1),
    ] {
        db.execute_batch(&format!("ALTER TABLE Layer ADD COLUMN {name} INTEGER; UPDATE Layer SET {name}={value} WHERE LayerType=1;")).unwrap();
    }
    (clip, Database::from_connection(db).unwrap())
}

fn render(
    clip: &mut ClipFile<Cursor<Vec<u8>>>,
    db: &Database,
    b: Boundary,
    line: bool,
    tone: bool,
    color: bool,
) -> RasterImage {
    let active = b != Boundary::None || line || tone;
    db.connection().execute("UPDATE Layer SET LayerEffectInfo=?1,LayerEffectAttached=?2,LayerEffectHas1_0_19=?2,DrawColorEnable=?3 WHERE LayerType IN (1,3)",
        params![active.then(||payload(b,line,tone)),active,color]).unwrap();
    clip.render_canvas_from_database(db, 2, RenderOptions::default())
        .unwrap_or_else(|e| panic!("{b:?} line={line} tone={tone} color={color}: {e}"))
        .image
}

fn at(image: &RasterImage, x: usize, y: usize) -> [u8; 4] {
    image.pixels()[(y * image.width() as usize + x) * 4..][..4]
        .try_into()
        .unwrap()
}

#[test]
fn wide_and_fractional_plain_edges_are_distinct_from_the_tone_kernel() {
    let mut pixels = vec![0; 75 * 3 * 4];
    pixels[(75 + 37) * 4 + 3] = 255;
    let (mut clip, db) =
        setup(RasterImage::from_pixels(75, 3, PixelFormat::Rgba8, pixels).unwrap());
    for (width, tone, expected) in [
        (32_f64, false, Some((33, 127))),
        (12.5, false, Some((13, 255))),
        (2.7, false, Some((4, 51))),
        (32.1, false, None),
        (11., true, Some((11, 255))),
        (32., true, Some((32, 255))),
        (11.5, true, None),
        (33., true, None),
    ] {
        let mut record = payload(Boundary::Edge, false, tone);
        let start = parameter_offset(&record, "Edge") + 4;
        record[start..start + 8].copy_from_slice(&width.to_be_bytes());
        db.connection().execute("UPDATE Layer SET LayerEffectInfo=?1,LayerEffectAttached=1,LayerEffectHas1_0_19=1 WHERE LayerType=1",[&record]).unwrap();
        let result = clip.render_canvas_from_database(&db, 2, RenderOptions::default());
        if let Some((distance, alpha)) = expected {
            let image = result.unwrap().image;
            for x in [37 - distance, 37 + distance] {
                assert_eq!(at(&image, x, 1), [255, 255, 255, alpha]);
            }
            assert_eq!(at(&image, 38 + distance, 1)[3], 0);
        } else {
            assert!(matches!(result, Err(Error::UnsupportedRender { .. })));
        }
    }
}

#[test]
fn wide_tone_envelope_uses_radial_thresholds_before_screening() {
    // At width 11 the axial rim needs alpha 2. One pixel off axis
    // (squared distance 122) it needs 23. The interior only needs 1.
    let mut pixels = vec![0; 100 * 3 * 4];
    for (x, alpha) in [(12, 1), (37, 2), (62, 22), (87, 23)] {
        pixels[4 * (100 + x) + 3] = alpha;
    }
    let (mut clip, db) =
        setup(RasterImage::from_pixels(100, 3, PixelFormat::Rgba8, pixels).unwrap());
    let mut record = payload(Boundary::Edge, false, true);
    let start = parameter_offset(&record, "Edge") + 4;
    record[start..start + 8].copy_from_slice(&11_f64.to_be_bytes());
    db.connection().execute("UPDATE Layer SET LayerEffectInfo=?1,LayerEffectAttached=1,LayerEffectHas1_0_19=1 WHERE LayerType=1",[&record]).unwrap();
    let image = clip
        .render_canvas_from_database(&db, 2, RenderOptions::default())
        .unwrap()
        .image;
    for (x, y, a) in [
        (22, 1, 255),
        (23, 1, 0),
        (48, 1, 255),
        (73, 0, 0),
        (98, 0, 255),
    ] {
        assert_eq!(at(&image, x, y)[3], a);
    }
}

#[test]
fn edge_without_opacity_reflection_interpolates_the_outer_band() {
    let mut pixels = vec![0; 24 * 4];
    for (x, alpha) in [(5, 1), (17, 2)] {
        pixels[4 * x + 3] = alpha;
    }
    let (mut clip, db) =
        setup(RasterImage::from_pixels(24, 1, PixelFormat::Rgba8, pixels).unwrap());
    // Native unreflected borders can leave this older marker unset.
    db.connection()
        .execute_batch(
            "ALTER TABLE Layer RENAME COLUMN LayerEffectHas1_0_19 TO BuilderEdgeFlag;
         ALTER TABLE Layer ADD COLUMN LayerEffectHas1_0_19 INTEGER;",
        )
        .unwrap();
    for (version, smooth, outer) in [
        (1, true, [127, 128]),
        (0, true, [127, 128]),
        (1, false, [0, 255]),
    ] {
        let mut record = payload(Boundary::Edge, false, false);
        let start = parameter_offset(&record, "Edge");
        for (i, byte) in [20_u32, 80, 130].into_iter().enumerate() {
            record[start + 12 + i * 4..start + 16 + i * 4]
                .copy_from_slice(&(byte * 0x01010101).to_be_bytes());
        }
        let tail = record.len() - 20;
        record[tail + 3] = version;
        record[tail + 7] = u8::from(smooth);
        record[tail + 15] = 0;
        db.connection().execute("UPDATE Layer SET LayerEffectInfo=?1,LayerEffectAttached=1,LayerEffectHas1_0_19=NULL WHERE LayerType=1",[record]).unwrap();
        let image = clip
            .render_canvas_from_database(&db, 2, RenderOptions::default())
            .unwrap()
            .image;
        for (x, alpha) in [5, 17].into_iter().zip(outer) {
            assert_eq!(at(&image, x + 1, 0), [20, 80, 130, 255]);
            assert_eq!(at(&image, x + 3, 0)[3], alpha);
            assert_eq!(at(&image, x + 5, 0)[3], 0);
        }
    }
}

#[test]
fn edge_rejects_unknown_selectors_and_unmeasured_combinations() {
    let input = RasterImage::from_pixels(1, 1, PixelFormat::Rgba8, vec![20, 80, 130, 128]).unwrap();
    let (mut clip, db) = setup(input);
    for (aa, reflect, line, tone) in [
        (2, 0, false, false),
        (1, 2, false, false),
        (0, 0, true, false),
        (1, 0, false, true),
    ] {
        let mut record = payload(Boundary::Edge, line, tone);
        let tail = record.len() - 20;
        record[tail + 7] = aa;
        record[tail + 15] = reflect;
        db.connection().execute("UPDATE Layer SET LayerEffectInfo=?1,LayerEffectAttached=1,LayerEffectHas1_0_19=1 WHERE LayerType=1",[record]).unwrap();
        assert!(matches!(
            clip.render_canvas_from_database(&db, 2, RenderOptions::default()),
            Err(Error::UnsupportedRender { .. })
        ));
    }
}

#[test]
fn three_pixel_tone_envelope_uses_inclusive_alpha_cutoffs() {
    let mut pixels = vec![0; 60 * 10 * 4];
    for (i, a) in [1, 2, 63, 64, 143, 144].into_iter().enumerate() {
        pixels[(5 * 60 + 5 + 10 * i) * 4 + 3] = a;
    }
    let (mut clip, db) =
        setup(RasterImage::from_pixels(60, 10, PixelFormat::Rgba8, pixels).unwrap());
    let image = render(&mut clip, &db, Boundary::Edge, false, true, false);
    for dy in 0..3 {
        let x = 8 + 20 * dy;
        assert_eq!(at(&image, x, 5 + dy)[3], 0);
        assert_eq!(at(&image, x + 10, 5 + dy)[3], 255);
    }
}

#[test]
fn raster_effect_combinations_preserve_ink_and_independent_line_alpha() {
    let mut pixels = vec![0; 64 * 48 * 4];
    for y in 6..42 {
        for x in 6..42 {
            pixels[(y * 64 + x) * 4..][..4].copy_from_slice(&[254, 0, 0, 127]);
        }
    }
    pixels[(24 * 64 + 55) * 4 + 3] = 255;
    let (mut clip, db) =
        setup(RasterImage::from_pixels(64, 48, PixelFormat::Rgba8, pixels).unwrap());
    for boundary in [
        Boundary::None,
        Boundary::Edge,
        Boundary::Standard,
        Boundary::Vivid,
    ] {
        for flags in 0..8 {
            let (line, tone, color) = (flags & 4 != 0, flags & 2 != 0, flags & 1 != 0);
            let image = render(&mut clip, &db, boundary, line, tone, color);
            let ink = at(&image, 55, 24);
            assert_eq!(ink[3], 255);
            assert_eq!(ink[2], if color { 255 } else { 0 });
            let center = at(&image, 24, 24);
            if line && !tone && matches!(boundary, Boundary::Standard | Boundary::Vivid) {
                assert_eq!(center[3], 190);
                if !color {
                    assert_eq!(center, [255, 170, 170, 190]);
                }
            }
            if tone && !line {
                assert!(matches!(center[3], 0 | 255));
            }
        }
    }
}

#[test]
fn unmeasured_combined_effects_do_not_fall_back_to_partial_rendering() {
    let input = RasterImage::from_pixels(1, 1, PixelFormat::Rgba8, vec![64, 32, 16, 127]).unwrap();
    let (mut clip, db) = setup(input);
    let record = payload(Boundary::Standard, true, true);
    for (name, offset, value) in [
        ("Line", 24, 2),
        ("Tone", 12, 99),
        ("WaterEdge", 36, 2),
        ("TextureMap", 0, 1),
    ] {
        let mut invalid = record.clone();
        let start = parameter_offset(&invalid, name);
        invalid[start + offset + 3] = value;
        db.connection().execute("UPDATE Layer SET LayerEffectInfo=?1,LayerEffectAttached=1,LayerEffectHas1_0_19=1 WHERE LayerType=1",[invalid]).unwrap();
        assert!(
            matches!(
                clip.render_canvas_from_database(&db, 2, RenderOptions::default()),
                Err(Error::UnsupportedRender { .. })
            ),
            "{name}"
        );
    }
}

#[test]
fn widened_lines_keep_the_last_source_row_in_the_previous_gradient() {
    for height in [255, 256, 257] {
        let input = RasterImage::from_pixels(
            8,
            height,
            PixelFormat::Rgba8,
            [160, 160, 160, 255].repeat(8 * height as usize),
        )
        .unwrap();
        let (mut clip, db) = setup(input);
        let mut record = payload(Boundary::None, true, false);
        let start = parameter_offset(&record, "Line");
        record[start + 23] = 1;
        db.connection().execute("UPDATE Layer SET LayerEffectInfo=?1,LayerEffectAttached=1,LayerEffectHas1_0_19=1 WHERE LayerType=1",[&record]).unwrap();
        let image = clip
            .render_canvas_from_database(&db, 2, RenderOptions::default())
            .unwrap()
            .image;
        let bottom = height as usize - 1;
        assert_eq!(
            at(&image, 4, bottom)[0],
            if height == 256 { 255 } else { 0 }
        );
        assert_eq!(at(&image, 4, bottom - 1)[0], 255);
        assert_eq!(at(&image, 0, bottom - 1)[0], 0);
    }
}

#[test]
fn standalone_line_controls_accept_only_bounded_values() {
    let input = RasterImage::from_pixels(9, 9, PixelFormat::Rgba8, [128, 128, 128, 255].repeat(81))
        .unwrap();
    let (mut clip, db) = setup(input);
    let record = payload(Boundary::None, true, false);
    let start = parameter_offset(&record, "Line");
    for (offset, value, expected) in [
        (8, 0x7f7f_7f7f_u32, Some(0)),
        (8, 0x8080_8080, Some(255)),
        (8, 0x8080_8081, None),
        (20, 5, Some(255)),
        (20, 6, None),
        (28, 255, Some(255)),
        (28, 256, None),
        (56, 0, Some(255)),
        (56, 2, None),
    ] {
        let mut settings = record.clone();
        settings[start + offset..start + offset + 4].copy_from_slice(&value.to_be_bytes());
        db.connection().execute("UPDATE Layer SET LayerEffectInfo=?1,LayerEffectAttached=1,LayerEffectHas1_0_19=1 WHERE LayerType=1",[settings]).unwrap();
        let result = clip.render_canvas_from_database(&db, 2, RenderOptions::default());
        if let Some(gray) = expected {
            assert_eq!(at(&result.unwrap().image, 4, 4), [gray, gray, gray, 255]);
        } else {
            assert!(matches!(result, Err(Error::UnsupportedRender { .. })));
        }
    }
}

fn set_mask_range(db: &Database, before: bool) {
    let rows = db
        .connection()
        .execute(
            "UPDATE Layer SET EffectRangeType=?1 WHERE LayerType=3",
            [before],
        )
        .unwrap();
    assert_eq!(rows, 1);
}

fn render_with_range(
    clip: &mut ClipFile<Cursor<Vec<u8>>>,
    db: &Database,
    record: &[u8],
    before: bool,
) -> Result<RasterImage> {
    db.connection().execute(
        "UPDATE Layer SET EffectRangeType=?1,LayerEffectInfo=?2,
         LayerEffectAttached=1,LayerEffectHas1_0_19=1 WHERE LayerType IN (1,3)",
        params![before, record],
    )?;
    Ok(clip
        .render_canvas_from_database(db, 2, RenderOptions::default())?
        .image)
}

fn active_effects() -> impl Iterator<Item = (Boundary, bool, bool, bool)> {
    [
        Boundary::None,
        Boundary::Edge,
        Boundary::Standard,
        Boundary::Vivid,
    ]
    .into_iter()
    .flat_map(|b| {
        let first = i32::from(b == Boundary::None);
        (first..8).map(move |flags| (b, flags & 4 != 0, flags & 2 != 0, flags & 1 != 0))
    })
}

// Keep the watercolor blur inside the cache on both masked and plain layers.
fn inset_alpha_patch() -> RasterImage {
    let mut pixels = vec![0; 48 * 48 * 4];
    for y in 17..31 {
        for x in 17..31 {
            pixels[(y * 48 + x) * 4..][..4].copy_from_slice(&[
                42,
                93,
                135,
                ((x + y) * 7 % 256) as u8,
            ]);
        }
    }
    RasterImage::from_pixels(48, 48, PixelFormat::Rgba8, pixels).unwrap()
}

#[test]
fn half_opacity_preview_with_a_full_mask_preserves_each_stack() {
    let input = inset_alpha_patch();
    let (mut masked, md) = setup_masked(input.clone(), &[255; 48 * 48]);
    let (mut plain, pd) = setup(input);
    for kind in [1, 2] {
        for db in [&md, &pd] {
            db.connection().execute("UPDATE Layer SET UsePreviewColorType=1, PreviewColorTypeIndex=?1, LayerOpacity=128 WHERE LayerType IN (1,3)",[kind]).unwrap();
        }
        for (boundary, line, tone, color) in active_effects() {
            let reference = render(&mut plain, &pd, boundary, line, tone, color);
            for before in [false, true] {
                set_mask_range(&md, before);
                let actual = render(&mut masked, &md, boundary, line, tone, color);
                assert!(
                    actual.pixels() == reference.pixels(),
                    "kind={kind} before={before} {boundary:?} line={line} tone={tone} color={color}"
                );
            }
        }
    }
}

#[test]
fn tiled_clipping_matches_isolation_on_sparse_and_partial_tiles() {
    let (w, h) = (519, 263);
    let mut builder = RasterDocumentBuilder::new(w, h, Limits::default()).unwrap();
    let mut base = vec![0; w as usize * h as usize * 4];
    for (x, y, a) in [(0, 0, 255), (255, 255, 1), (256, 255, 128), (518, 262, 159)] {
        let p = (y * w as usize + x) * 4;
        base[p..p + 4].copy_from_slice(&[32, 74, 193, a]);
    }
    for (name, pixels) in [
        ("base", base),
        ("first", [172, 92, 12, 113].repeat((w * h) as usize)),
        ("second", [0, 101, 208, 222].repeat((w * h) as usize)),
    ] {
        builder
            .add_layer(
                RasterImage::from_pixels(w, h, PixelFormat::Rgba8, pixels).unwrap(),
                RasterLayerOptions::new(name),
            )
            .unwrap();
    }
    let (mut clip, db) = setup_builder(builder);
    db.connection().execute_batch("UPDATE Layer SET LayerClip=(LayerName!='base'),LayerOpacity=CASE WHEN LayerName='first' THEN 256 ELSE 128 END WHERE LayerType=1").unwrap();
    let document = Document::load(&db, clip.limits()).unwrap();
    let ids: Vec<_> = ["base", "first", "second"]
        .into_iter()
        .map(|name| {
            db.connection()
                .query_row(
                    "SELECT MainId FROM Layer WHERE LayerName=?1",
                    [name],
                    |row| row.get(0),
                )
                .unwrap()
        })
        .collect();
    let mut work = WorkingSet {
        selected_state: true,
        limit: RenderOptions::default().max_working_bytes,
        ..Default::default()
    };
    let mut count = 0;
    let mut pixels = work.canvas(w, h).unwrap();
    assert!(
        clip.try_tiled_stack(
            &db,
            &document,
            &ids,
            &mut pixels,
            (w, h),
            &mut work,
            &mut count
        )
        .unwrap()
    );
    assert_eq!(count, 3);
    assert_eq!(work.current, pixels.len() as u64);
    let expected = clip
        .render_canvas_from_database(&db, 2, RenderOptions::default())
        .unwrap();
    assert!(pixels == expected.image.pixels());
    assert_eq!(at(&expected.image, 518, 262)[3], 79);
    assert_eq!(at(&expected.image, 3, 262), [255, 255, 255, 0]);

    // Ineligible siblings must leave the backdrop untouched for the fallback.
    db.connection()
        .execute(
            "UPDATE Layer SET LayerOffsetX=1 WHERE LayerName='second'",
            [],
        )
        .unwrap();
    assert!(
        !clip
            .try_tiled_stack(
                &db,
                &document,
                &ids,
                &mut pixels,
                (w, h),
                &mut work,
                &mut count
            )
            .unwrap()
    );
    assert_eq!(count, 3);
    assert!(pixels == expected.image.pixels());
}

#[test]
fn plain_clipping_pair_agrees_with_full_coverage_mask() {
    let input = inset_alpha_patch();
    let companion = RasterImage::from_pixels(
        48,
        48,
        PixelFormat::Rgba8,
        [208, 60, 42, 121].repeat(48 * 48),
    )
    .unwrap();
    for on_base in [false, true] {
        let (mut masked, md) = setup_masked_pair(
            input.clone(),
            &[255; 48 * 48],
            false,
            Some(companion.clone()),
            on_base,
        );
        let (mut plain, pd) = if on_base {
            setup_layers(companion.clone(), Some(input.clone()))
        } else {
            setup_layers(input.clone(), Some(companion.clone()))
        };
        for opacity in [128, 256] {
            for (boundary, line, tone, color) in active_effects() {
                let active = boundary != Boundary::None || line || tone;
                for db in [&pd, &md] {
                    let c = db.connection();
                    c.execute("UPDATE Layer SET LayerClip=1 WHERE LayerName='ink'", [])
                        .unwrap();
                    c.execute("UPDATE Layer SET LayerOpacity=?1, LayerEffectInfo=?2, LayerEffectAttached=?3,
                        LayerEffectHas1_0_19=?3,DrawColorEnable=?4 WHERE LayerName=?5",
                        params![opacity,active.then(||payload(boundary,line,tone)),active,color,if on_base {"base"} else {"ink"}]).unwrap();
                }
                let expected = masked
                    .render_canvas_from_database(&md, 2, RenderOptions::default())
                    .unwrap();
                let actual = plain
                    .render_canvas_from_database(&pd, 2, RenderOptions::default())
                    .unwrap_or_else(|e| {
                        panic!("{on_base} {opacity} {boundary:?} {line} {tone} {color}: {e}")
                    });
                assert!(
                    actual.image.pixels() == expected.image.pixels(),
                    "{on_base} {opacity} {boundary:?} {line} {tone} {color}"
                );
            }
        }
    }
}

#[test]
fn clipped_masked_effects_keep_base_coverage_in_both_orders() {
    let solid =
        |p: [u8; 4]| RasterImage::from_pixels(16, 16, PixelFormat::Rgba8, p.repeat(256)).unwrap();
    let mask: Vec<u8> = (0..=255).collect();
    for masked_base in [false, true] {
        let input = solid([71, 110, 143, 196]);
        let plain = solid([30, 75, 15, if masked_base { 255 } else { 89 }]);
        let (mut clip, db) =
            setup_masked_pair(input.clone(), &mask, false, Some(plain), masked_base);
        let (mut single, control) = setup_masked(input, &mask);
        let c = db.connection();
        c.execute("UPDATE Layer SET LayerClip=1 WHERE LayerName='ink'", [])
            .unwrap();
        for opacity in [256, 128] {
            c.execute(
                "UPDATE Layer SET LayerOpacity=?1 WHERE LayerType=3",
                [opacity],
            )
            .unwrap();
            for before in [false, true] {
                set_mask_range(&db, before);
                set_mask_range(&control, before);
                for (b, line, tone, color) in active_effects() {
                    let active = b != Boundary::None || line || tone;
                    c.execute("UPDATE Layer SET LayerEffectInfo=?1,LayerEffectAttached=?2,LayerEffectHas1_0_19=?2,DrawColorEnable=?3 WHERE LayerType=3",
                params![active.then(||payload(b,line,tone)),active,color]).unwrap();
                    let got = clip
                        .render_canvas_from_database(&db, 2, RenderOptions::default())
                        .unwrap_or_else(|e| {
                            panic!("{b:?} {line} {tone} {color} {before} {masked_base}: {e}")
                        })
                        .image;
                    if masked_base {
                        let base = render(&mut single, &control, b, line, tone, color);
                        if opacity == 128 && tone && (b == Boundary::Edge || line) {
                            // The screen absorbs opacity. The border or line
                            // can still leave more than 50% base coverage.
                            assert!(got.pixels().as_chunks::<4>().0.iter().any(|p| p[3] > 127));
                        }
                        for (actual, original) in got
                            .pixels()
                            .as_chunks::<4>()
                            .0
                            .iter()
                            .zip(base.pixels().as_chunks::<4>().0.iter())
                        {
                            if opacity == 256 || !tone {
                                assert_eq!(
                                    actual[3],
                                    scaled_alpha(original[3], opacity),
                                    "{b:?} line={line} color={color} before={before} opacity={opacity}"
                                );
                            }
                            if actual[3] != 0 {
                                assert_eq!(actual[..3], [30, 75, 15]);
                            }
                        }
                    } else {
                        assert_eq!(
                            got.pixels().as_chunks::<4>().0.iter().find(|p| p[3] != 89),
                            None,
                            "{b:?} {line} {tone} {color} before={before}"
                        );
                        assert!(
                            got.pixels()
                                .as_chunks::<4>()
                                .0
                                .iter()
                                .any(|p| p[..3] != [30, 75, 15])
                        );
                    }
                }
            }
        }
        c.execute("UPDATE Layer SET LayerOpacity=128 WHERE LayerType=1", [])
            .unwrap();
        assert!(matches!(
            clip.render_canvas_from_database(&db, 2, RenderOptions::default()),
            Err(Error::UnsupportedRender { .. })
        ));
    }
}

#[test]
fn linked_translation_repositions_both_inputs_but_not_the_screen_grid() {
    // Keep both drawings farther than the water filter's support from
    // cache edges. Moving the cache also moves its blur boundary.
    let scene = |left: usize, top: usize| {
        let mut pixels = vec![0; 48 * 48 * 4];
        let mut mask = vec![0; 48 * 48];
        for row in 0..10 {
            for col in 0..10 {
                let i = (top + row) * 48 + left + col;
                pixels[i * 4..i * 4 + 4].copy_from_slice(&[55, 79, 131, 215]);
                mask[i] = (col * 17 + row * 9) as u8;
            }
        }
        setup_masked(
            RasterImage::from_pixels(48, 48, PixelFormat::Rgba8, pixels).unwrap(),
            &mask,
        )
    };
    let (mut moved, db) = scene(22, 17);
    let (mut baked, control) = scene(18, 20);
    db.connection()
        .execute_batch("UPDATE Layer SET LayerOffsetX=-4,LayerOffsetY=3 WHERE LayerType=3")
        .unwrap();
    for before in [false, true] {
        for database in [&db, &control] {
            set_mask_range(database, before);
        }
        for (b, line, tone, color) in active_effects() {
            let expected = render(&mut baked, &control, b, line, tone, color);
            let actual = render(&mut moved, &db, b, line, tone, color);
            assert!(
                actual.pixels() == expected.pixels(),
                "{b:?} before={before} line={line} tone={tone} color={color}"
            );
        }
    }
}

#[test]
fn translated_white_mask_keeps_uncovered_pixels_in_combined_effects() {
    let mut mask = vec![255; 256];
    for y in 1..14 {
        mask[y * 16 + 3..y * 16 + 10].fill(0);
    }
    let mut placed = vec![255; 256];
    for y in 5..16 {
        placed[y * 16..y * 16 + 9].copy_from_slice(&mask[(y - 5) * 16 + 7..(y - 4) * 16]);
    }
    let image = RasterImage::from_pixels(16, 16, PixelFormat::Rgba8, [56, 87, 32, 215].repeat(256))
        .unwrap();
    let (mut moved, db) = setup_masked_with_default(image.clone(), &mask, true);
    let (mut baked, control) = setup_masked_with_default(image, &placed, true);
    db.connection()
        .execute_batch("UPDATE Layer SET LayerMaskOffsetX=-7,LayerMaskOffsetY=5 WHERE LayerType=3")
        .unwrap();
    for before in [false, true] {
        for database in [&db, &control] {
            set_mask_range(database, before);
        }
        for (b, line, tone, color) in active_effects() {
            let expected = render(&mut baked, &control, b, line, tone, color);
            let actual = render(&mut moved, &db, b, line, tone, color);
            assert!(
                actual.pixels() == expected.pixels(),
                "{b:?} before={before} line={line} tone={tone} color={color}"
            );
            assert!(at(&actual, 14, 3)[3] > 0);
        }
    }
    db.connection()
        .execute_batch("UPDATE Layer SET LayerMasking=0 WHERE LayerType=3")
        .unwrap();
    assert!(matches!(
        moved.render_canvas_from_database(&db, 2, RenderOptions::default()),
        Err(Error::UnsupportedRender { .. })
    ));
}

#[test]
fn mask_translation_combines_layer_relative_and_cache_offsets_once() {
    let size = 16;
    let mut mask = vec![0; size * size];
    let mut placed = mask.clone();
    for y in 2..14 {
        for x in 2..14 {
            let alpha = ((x * 17 + y * 13) % 256) as u8;
            mask[y * size + x] = alpha;
            if x >= 5 && y + 3 < size {
                placed[(y + 3) * size + x - 5] = alpha;
            }
        }
    }
    let image =
        RasterImage::from_pixels(16, 16, PixelFormat::Rgba8, [48, 76, 109, 181].repeat(256))
            .unwrap();
    let (mut moved, db) = setup_masked(image.clone(), &mask);
    let (mut baked, control) = setup_masked(image, &placed);
    // Keep the pixel cache stationary. Layer + relative mask + offscreen
    // offsets place the mask at (-5, 3), crossing the canvas on two sides.
    db.connection()
        .execute_batch(
            "UPDATE Layer SET LayerOffsetX=4,LayerOffsetY=-5,
         LayerRenderOffscrOffsetX=-4,LayerRenderOffscrOffsetY=5,
         LayerMaskOffsetX=-11,LayerMaskOffsetY=9,
         LayerMaskOffscrOffsetX=2,LayerMaskOffscrOffsetY=-1 WHERE LayerType=3",
        )
        .unwrap();
    for before in [false, true] {
        for database in [&db, &control] {
            set_mask_range(database, before);
        }
        for (b, line, tone, color) in active_effects() {
            let expected = render(&mut baked, &control, b, line, tone, color);
            let actual = render(&mut moved, &db, b, line, tone, color);
            assert!(
                actual.pixels() == expected.pixels(),
                "{b:?} before={before} line={line} tone={tone} color={color}"
            );
        }
    }
}

#[test]
fn masked_line_threshold_reads_alpha_only_in_source_range() {
    let image = RasterImage::from_pixels(9, 9, PixelFormat::Rgba8, [128, 128, 128, 255].repeat(81))
        .unwrap();
    let (mut clip, db) = setup_masked(image, &[128; 81]);
    let mut record = payload(Boundary::None, true, false);
    let start = parameter_offset(&record, "Line");
    record[start + 8..start + 12].fill(127);
    record[start + 23] = 5;
    for before in [false, true] {
        let actual = render_with_range(&mut clip, &db, &record, before).unwrap();
        let shade = if before { 255 } else { 0 };
        assert_eq!(at(&actual, 4, 4), [shade, shade, shade, 128]);
    }
    record[start + 23] = 6;
    db.connection()
        .execute(
            "UPDATE Layer SET LayerEffectInfo=?1 WHERE LayerType=3",
            [record],
        )
        .unwrap();
    let document = Document::load(&db, clip.limits()).unwrap();
    assert!(matches!(
        validate_layer(&db, &document, document.layer(3).unwrap(), clip.limits()),
        Err(Error::UnsupportedRender { .. })
    ));
}

#[test]
fn posterized_line_quantizes_only_masks_applied_to_the_source() {
    let input =
        RasterImage::from_pixels(5, 1, PixelFormat::Rgba8, [70, 80, 90, 255].repeat(5)).unwrap();
    let values = [0, 127, 128, 254, 255];
    let (mut clip, db) = setup_masked(input, &values);
    let mut record = payload(Boundary::None, true, false);
    let start = parameter_offset(&record, "Line");
    record[start + 15] = 1;
    record[start + 91] = 128;
    record[start + 95] = 50;
    for before in [false, true] {
        let actual = render_with_range(&mut clip, &db, &record, before).unwrap();
        // One node maps inverse alpha 1..127 to 128 and 128..255 to white.
        let alpha = std::array::from_fn(|i| at(&actual, i, 0)[3]);
        assert_eq!(
            alpha,
            if before {
                [0, 0, 127, 127, 255]
            } else {
                values
            }
        );
    }
}

#[test]
fn soft_mask_preserves_the_last_multiply_step_for_faint_lines() {
    let line = RasterImage::from_pixels(
        4,
        1,
        PixelFormat::Rgba8,
        vec![
            0, 128, 255, 1, 0, 128, 255, 0, 0, 128, 255, 1, 0, 128, 255, 1,
        ],
    )
    .unwrap();
    let mask = gray_mask(&[127, 127, 0, 127], (12, 3), 0);
    let full = gray_mask(&[255, 255, 0, 255], (12, 3), 0);
    for (mask, opacity) in [(&mask, 256), (&full, 128)] {
        let mut pixels = [255, 128, 0, 127].repeat(4);
        pixels[15] = 0;
        place_line_overlay(
            &mut pixels,
            (4, 1),
            &line,
            (12, 3),
            (12, 3),
            Some(mask),
            LineBlend::Multiply {
                alpha_lock: opacity == 128,
                opacity,
            },
        );
        assert_eq!(&pixels[..4], &[254, 128, 0, 127]);
        assert_eq!(&pixels[4..12], &[255, 128, 0, 127, 255, 128, 0, 127]);
        assert_eq!(&pixels[12..], &[255, 128, 0, 0]);
    }
}

#[test]
fn masked_line_border_keeps_the_underlay_at_an_alpha_transition() {
    for alpha in [0, 1, 128, 254, 255] {
        let mut pixels = [120, 120, 120, 255].repeat(81);
        pixels[4 * (4 * 9 + 4) + 3] = alpha;
        let image = RasterImage::from_pixels(9, 9, PixelFormat::Rgba8, pixels).unwrap();
        let (mut clip, db) = setup_masked(image, &[128; 81]);
        let actual = render(&mut clip, &db, Boundary::Edge, true, false, false);
        assert_eq!(at(&actual, 3, 3)[3], 128);
        assert_eq!(
            at(&actual, 2, 4)[3],
            if alpha < 255 {
                normal_over_alpha(128, 128) as u8
            } else {
                128
            }
        );
        assert_eq!(
            at(&actual, 1, 4)[3],
            if alpha < 255 {
                normal_over_alpha(128, 63) as u8
            } else {
                128
            }
        );
        let overlap = normal_over_alpha(128, 128) as u8;
        for (x, y) in [(3, 4), (5, 4), (4, 3), (4, 5)] {
            assert_eq!(
                at(&actual, x, y)[3],
                if alpha == 255 { 128 } else { overlap }
            );
        }
    }
}

#[test]
fn masked_lines_use_the_original_source_in_parallel_with_water_and_screen() {
    let mask: Vec<u8> = (0..=255).collect();
    let pixels: Vec<u8> = (0..256)
        .flat_map(|i| {
            if (i % 16) < 8 {
                [0, 0, 0, 255]
            } else {
                [180, 200, 230, 127]
            }
        })
        .collect();
    let image = RasterImage::from_pixels(16, 16, PixelFormat::Rgba8, pixels).unwrap();
    let (mut clip, db) = setup_masked(image, &mask);
    for before in [false, true] {
        set_mask_range(&db, before);
        for color in [false, true] {
            let line = render(&mut clip, &db, Boundary::None, true, false, color);
            for boundary in [
                Boundary::None,
                Boundary::Edge,
                Boundary::Standard,
                Boundary::Vivid,
            ] {
                for tone in [false, true] {
                    if !tone && matches!(boundary, Boundary::None | Boundary::Edge) {
                        continue;
                    }
                    let base = render(&mut clip, &db, boundary, false, tone, color);
                    let actual = render(&mut clip, &db, boundary, true, tone, color);
                    for i in 0..256 {
                        let mut expected = at(&base, i % 16, i / 16);
                        blend_over(
                            if tone { 2 } else { 0 },
                            &mut expected,
                            at(&line, i % 16, i / 16),
                        );
                        assert_eq!(
                            at(&actual, i % 16, i / 16),
                            expected,
                            "before={before} {boundary:?} tone={tone} color={color} i={i}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn masked_boundary_tone_and_color_apply_range_to_each_branch() {
    let mask: Vec<u8> = (0..=255).collect();
    let image =
        RasterImage::from_pixels(16, 16, PixelFormat::Rgba8, [64, 80, 112, 255].repeat(256))
            .unwrap();
    let (mut masked, db) = setup_masked(image.clone(), &mask);
    // Keep the same canvas bounds for the watercolor blur in both controls.
    let (mut plain, plain_db) = setup_masked(image.clone(), &[255; 256]);
    let mut painted = image;
    for (mut pixel, &m) in painted.rgba8_pixels_mut().unwrap().zip(&mask) {
        pixel.a = m;
    }
    let (mut source, source_db) = setup_masked(painted, &[255; 256]);
    for boundary in [
        Boundary::None,
        Boundary::Edge,
        Boundary::Standard,
        Boundary::Vivid,
    ] {
        for (tone, color) in [(false, true), (true, false), (true, true)] {
            let screened = if tone && matches!(boundary, Boundary::Standard | Boundary::Vivid) {
                // Water can extend beyond the masked source. The next
                // effect reads the water result through the same mask.
                let water = render(&mut source, &source_db, boundary, false, false, false);
                let (mut stage, stage_db) = setup_masked(water, &mask);
                stage_db
                    .connection()
                    .execute_batch("UPDATE Layer SET EffectRangeType=1 WHERE LayerType=3")
                    .unwrap();
                render(&mut stage, &stage_db, Boundary::None, false, true, color)
            } else {
                render(&mut source, &source_db, boundary, false, tone, color)
            };
            let full = render(&mut plain, &plain_db, boundary, false, tone, color);
            for before in [false, true] {
                set_mask_range(&db, before);
                let actual = render(&mut masked, &db, boundary, false, tone, color);
                if before {
                    assert!(
                        actual.pixels() == screened.pixels(),
                        "{boundary:?} tone={tone} color={color}"
                    );
                } else {
                    for (i, &m) in mask.iter().enumerate() {
                        let mut expected = at(&full, i % 16, i / 16);
                        expected[3] = (u16::from(expected[3]) * u16::from(m) / 255) as u8;
                        if expected[3] == 0 {
                            expected = [255, 255, 255, 0];
                        }
                        if boundary == Boundary::Edge && tone && m > 0 {
                            // The white envelope and ink are placed independently.
                            let ink = expected;
                            expected = [255, 255, 255, m];
                            normal_over(&mut expected, ink);
                        }
                        assert_eq!(
                            at(&actual, i % 16, i / 16),
                            expected,
                            "{boundary:?} tone={tone} color={color} m={m}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn masked_shape_support_does_not_enable_unmeasured_color_and_tone_pairs() {
    let input = RasterImage::from_pixels(1, 1, PixelFormat::Rgba8, vec![16, 32, 64, 255]).unwrap();
    let (mut clip, db) = setup_masked(input, &[128]);
    db.connection()
        .execute_batch("UPDATE Layer SET DrawColorEnable=1 WHERE LayerType=3")
        .unwrap();
    for boundary in [
        Boundary::None,
        Boundary::Edge,
        Boundary::Standard,
        Boundary::Vivid,
    ] {
        let mut record = payload(boundary, false, true);
        let offset = parameter_offset(&record, "Tone");
        record[offset + 15] = 2;
        for before in [false, true] {
            assert!(matches!(
                render_with_range(&mut clip, &db, &record, before),
                Err(Error::UnsupportedRender { .. })
            ));
        }
    }
}

#[test]
fn masked_dot_shapes_screen_source_alpha_or_keep_output_coverage() {
    let coverage: Vec<u8> = (0..=255).collect();
    let image =
        RasterImage::from_pixels(16, 16, PixelFormat::Rgba8, [90, 100, 130, 255].repeat(256))
            .unwrap();
    let (mut masked, db) = setup_masked(image.clone(), &coverage);
    let mut modulated = image.clone();
    for (mut pixel, &alpha) in modulated.rgba8_pixels_mut().unwrap().zip(&coverage) {
        pixel.a = alpha;
    }
    let (mut plain, plain_db) = setup(image);
    let (mut source, source_db) = setup(modulated);
    let mut record = payload(Boundary::None, false, true);
    let start = parameter_offset(&record, "Tone");
    for shape in 1..=24 {
        record[start + 15] = shape;
        let draw = |clip: &mut ClipFile<Cursor<Vec<u8>>>, db: &Database, before: bool| {
            render_with_range(clip, db, &record, before)
                .unwrap_or_else(|e| panic!("shape {shape}, before {before}: {e}"))
        };
        let before = draw(&mut masked, &db, true);
        let after = draw(&mut masked, &db, false);
        let screened = draw(&mut source, &source_db, false);
        let opaque = draw(&mut plain, &plain_db, false);
        assert_eq!(before.pixels(), screened.pixels(), "shape {shape}");
        for (i, &alpha) in coverage.iter().enumerate() {
            let (x, y) = (i % 16, i / 16);
            let mut expected = at(&opaque, x, y);
            expected[3] = alpha;
            if alpha == 0 {
                expected = [255, 255, 255, 0];
            }
            assert_eq!(
                at(&after, x, y),
                expected,
                "shape {shape}, coverage {alpha}"
            );
            assert!(matches!(at(&before, x, y)[3], 0 | 255));
        }
    }
}

#[test]
fn masked_tone_quantizes_coverage_before_or_after_density_and_opacity() {
    let mask: Vec<u8> = (0..=255).collect();
    let image = RasterImage::from_pixels(16, 16, PixelFormat::Rgba8, [35, 46, 59, 215].repeat(256))
        .unwrap();
    let (mut masked, db) = setup_masked(image.clone(), &mask);
    let (mut plain, plain_db) = setup(image.clone());
    let mut painted = image;
    for (mut p, &m) in painted.rgba8_pixels_mut().unwrap().zip(&mask) {
        p.a = (u16::from(p.a) * u16::from(m) / 255) as u8;
    }
    let (mut source, source_db) = setup(painted);
    for database in [&db, &plain_db, &source_db] {
        database
            .connection()
            .execute_batch("UPDATE Layer SET LayerOpacity=128 WHERE LayerType IN (1,3)")
            .unwrap();
    }
    for posterize in [false, true] {
        let mut record = payload(Boundary::None, false, true);
        if posterize {
            let p = parameter_offset(&record, "TonePosterize");
            record.splice(
                p - 4..p + 4,
                [28_u32, 1, 2, 60, 50, 120, 30]
                    .into_iter()
                    .flat_map(u32::to_be_bytes),
            );
            let len = record.len() as u32;
            record[..4].copy_from_slice(&len.to_be_bytes());
        }
        let t = parameter_offset(&record, "Tone");
        let flag = parameter_offset(&record, "ApplyOpacity");
        for luma in [false, true] {
            record[t + 19] = u8::from(luma);
            for reflect in [true, false] {
                record[flag + 3] = u8::from(reflect);
                let before = render_with_range(&mut masked, &db, &record, true).unwrap();
                let after = render_with_range(&mut masked, &db, &record, false).unwrap();
                let screened = render_with_range(&mut source, &source_db, &record, false).unwrap();
                let full = render_with_range(&mut plain, &plain_db, &record, false).unwrap();
                assert_eq!(before.pixels(), screened.pixels());
                let ink = if reflect { 255 } else { 127 };
                for (i, &m) in mask.iter().enumerate() {
                    let (x, y) = (i % 16, i / 16);
                    let a = at(&before, x, y)[3];
                    assert!(a == 0 || a == ink);
                    let expected = u16::from(at(&full, x, y)[3]) * u16::from(m) / 255;
                    assert_eq!(u16::from(at(&after, x, y)[3]), expected);
                }
            }
        }
    }
}

#[test]
fn standalone_circular_screen_repeats_every_quarter_turn() {
    let input = RasterImage::from_pixels(
        32,
        32,
        PixelFormat::Rgba8,
        [110, 110, 110, 255].repeat(32 * 32),
    )
    .unwrap();
    let (mut clip, db) = setup(input);
    let mut record = payload(Boundary::None, false, true);
    let start = parameter_offset(&record, "Tone");
    let mut render = |angle: u32| {
        record[start + 40..start + 44].copy_from_slice(&angle.to_be_bytes());
        db.connection().execute("UPDATE Layer SET LayerEffectInfo=?1,LayerEffectAttached=1,LayerEffectHas1_0_19=1 WHERE LayerType=1",[&record]).unwrap();
        clip.render_canvas_from_database(&db, 2, RenderOptions::default())
            .map(|result| result.image)
    };
    let axis = render(0).unwrap();
    let rotated = render(17).unwrap();
    let diagonal = render(45).unwrap();
    let vertical = render(89).unwrap();
    assert_ne!(vertical.pixels(), axis.pixels());
    assert_eq!(vertical.pixels(), render(359).unwrap().pixels());
    assert_ne!(axis.pixels(), rotated.pixels());
    assert_ne!(rotated.pixels(), diagonal.pixels());
    for turn in [90, 180, 270] {
        for (angle, reference) in [(0, &axis), (17, &rotated), (45, &diagonal)] {
            assert_eq!(render(angle + turn).unwrap().pixels(), reference.pixels());
        }
    }
    for angle in [360, u32::MAX] {
        assert!(matches!(
            render(angle),
            Err(Error::UnsupportedRender { .. })
        ));
    }
}

#[test]
fn raster_screen_position_moves_the_pattern_without_moving_the_layer() {
    let input = RasterImage::from_pixels(
        40,
        40,
        PixelFormat::Rgba8,
        [123, 123, 123, 255].repeat(40 * 40),
    )
    .unwrap();
    let (mut clip, db) = setup(input);
    let mut record = payload(Boundary::None, false, true);
    let start = parameter_offset(&record, "Tone");
    let mut render = |x: f64, y: f64| {
        record[start + 60..start + 68].copy_from_slice(&x.to_be_bytes());
        record[start + 68..start + 76].copy_from_slice(&y.to_be_bytes());
        db.connection().execute("UPDATE Layer SET LayerEffectInfo=?1,LayerEffectAttached=1,LayerEffectHas1_0_19=1 WHERE LayerType=1",[&record]).unwrap();
        clip.render_canvas_from_database(&db, 2, RenderOptions::default())
            .map(|result| result.image)
    };
    let base = render(0., 0.).unwrap();
    let moved = render(3., -5.).unwrap();
    assert_ne!(base.pixels(), moved.pixels());
    for y in 0..35 {
        for x in 3..40 {
            assert_eq!(at(&moved, x, y), at(&base, x - 3, y + 5));
        }
    }
    for (x, y) in [(-100., 100.), (100., -100.)] {
        assert!(render(x, y).is_ok());
    }
    for x in [0.5, f64::NAN, f64::INFINITY, -101., 101.] {
        assert!(matches!(
            render(x, 0.),
            Err(Error::UnsupportedRender { .. })
        ));
    }
}

#[test]
fn noise_stretch_swaps_axes_and_preserves_half_turns() {
    let input = RasterImage::from_pixels(
        32,
        32,
        PixelFormat::Rgba8,
        [95, 95, 95, 210].repeat(32 * 32),
    )
    .unwrap();
    let (mut clip, db) = setup(input);
    let mut record = payload(Boundary::None, false, true);
    let t = parameter_offset(&record, "Tone");
    record[t + 15] = 7;
    let mut render = |dpi: f64, size: u32, coefficient: u32, angle: u32, x: f64| {
        db.connection()
            .execute("UPDATE Canvas SET CanvasResolution=?1", [dpi])
            .unwrap();
        record[t + 4..t + 12].copy_from_slice(&dpi.to_be_bytes());
        record[t + 40..t + 44].copy_from_slice(&angle.to_be_bytes());
        record[t + 44..t + 48].copy_from_slice(&size.to_be_bytes());
        record[t + 48..t + 52].copy_from_slice(&coefficient.to_be_bytes());
        record[t + 60..t + 68].copy_from_slice(&x.to_be_bytes());
        db.connection().execute("UPDATE Layer SET LayerEffectInfo=?1,LayerEffectAttached=1,LayerEffectHas1_0_19=1 WHERE LayerType=1",[&record]).unwrap();
        clip.render_canvas_from_database(&db, 2, RenderOptions::default())
            .map(|result| result.image)
    };
    // With no stretch both frequencies hit their upper bound through
    // size 15. Size 16 changes both the frequency and the octave.
    let minimum = render(72., 10, 0, 45, 0.).unwrap();
    let stretched = render(600., 75, 15, 45, 0.).unwrap();
    assert_ne!(
        stretched.pixels(),
        render(600., 75, 0, 45, 0.).unwrap().pixels()
    );
    assert_eq!(
        stretched.pixels(),
        render(600., 75, 15, 225, 0.).unwrap().pixels()
    );
    for size in [12, 15] {
        assert_eq!(
            minimum.pixels(),
            render(72., size, 0, 45, 0.).unwrap().pixels()
        );
    }
    assert_ne!(
        minimum.pixels(),
        render(72., 16, 0, 45, 0.).unwrap().pixels()
    );
    let first = render(72., 47, 13, 23, 0.).unwrap();
    let swapped = render(72., 47, 13, 113, 0.).unwrap();
    assert_ne!(first.pixels(), swapped.pixels());
    assert_eq!(
        first.pixels(),
        render(600., 47, 13, 203, 0.).unwrap().pixels()
    );
    assert_eq!(
        swapped.pixels(),
        render(600., 47, 13, 293, 0.).unwrap().pixels()
    );
    assert_ne!(
        first.pixels(),
        render(600., 47, 13, 23, -39.).unwrap().pixels()
    );
    assert_eq!(
        render(72., 47, 0, 23, 0.).unwrap().pixels(),
        render(72., 47, 0, 113, 0.).unwrap().pixels()
    );
    for (size, coefficient, angle) in [(10, 0, 0), (1000, 1000, 359)] {
        assert!(render(600., size, coefficient, angle, 100.).is_ok());
    }
    for (size, coefficient, angle) in [(9, 0, 0), (1001, 0, 0), (30, 1001, 0), (30, 0, 360)] {
        assert!(matches!(
            render(72., size, coefficient, angle, 0.),
            Err(Error::UnsupportedRender { .. })
        ));
    }
}

#[test]
fn tone_density_separates_white_ink_and_opacity_from_screen_coverage() {
    let mut pixels = Vec::new();
    for y in 0..56 {
        let gray = if y < 28 { 0 } else { 255 };
        pixels.extend([gray, gray, gray, 255].repeat(28));
    }
    let (mut clip, db) =
        setup(RasterImage::from_pixels(28, 56, PixelFormat::Rgba8, pixels).unwrap());
    for dpi in [72_f64, 600.] {
        db.connection()
            .execute("UPDATE Canvas SET CanvasResolution=?1", [dpi])
            .unwrap();
        for luma in [false, true] {
            for reflect in [false, true] {
                let mut record = payload(Boundary::None, false, true);
                let tone = parameter_offset(&record, "Tone");
                record[tone + 4..tone + 12].copy_from_slice(&dpi.to_be_bytes());
                record[tone + 19] = u8::from(luma);
                let flag = parameter_offset(&record, "ApplyOpacity");
                record[flag + 3] = u8::from(reflect);
                db.connection().execute("UPDATE Layer SET LayerEffectInfo=?1,LayerEffectAttached=1,LayerEffectHas1_0_19=1,LayerOpacity=128 WHERE LayerType=1",[record]).unwrap();
                let image = clip
                    .render_canvas_from_database(&db, 2, RenderOptions::default())
                    .unwrap()
                    .image;
                let alpha = if reflect { 255 } else { 127 };
                let mut dots = 0;
                for i in 0..28 * 28 {
                    let p = at(&image, i % 28, i / 28);
                    let white = at(&image, i % 28, 28 + i / 28);
                    if p[3] != 0 {
                        assert_eq!(p, [0, 0, 0, alpha]);
                        dots += 1;
                    }
                    if luma {
                        assert_eq!(white[3], 0);
                    } else {
                        assert_eq!(white[3], p[3]);
                        if white[3] != 0 {
                            assert_eq!(white, [255, 255, 255, alpha]);
                        }
                    }
                }
                assert!(dots > 0);
                assert_eq!(dots < 28 * 28, reflect);
            }
        }
    }
}

#[test]
fn shifted_posterized_tone_moves_the_screen_without_moving_the_levels() {
    let input = RasterImage::from_pixels(
        28,
        28,
        PixelFormat::Rgba8,
        [45, 45, 45, 255].repeat(28 * 28),
    )
    .unwrap();
    let (mut clip, db) = setup(input);
    db.connection()
        .execute("UPDATE Canvas SET CanvasResolution=600", [])
        .unwrap();
    let mut record = payload(Boundary::None, false, true);
    let t = parameter_offset(&record, "Tone");
    record[t + 4..t + 12].copy_from_slice(&600_f64.to_be_bytes());
    let p = parameter_offset(&record, "TonePosterize");
    record.splice(
        p - 4..p + 4,
        [28_u32, 1, 2, 60, 50, 120, 30]
            .into_iter()
            .flat_map(u32::to_be_bytes),
    );
    let len = record.len() as u32;
    record[..4].copy_from_slice(&len.to_be_bytes());
    for luma in [false, true] {
        record[t + 19] = u8::from(luma);
        for reflect in [false, true] {
            let flag = parameter_offset(&record, "ApplyOpacity");
            record[flag + 3] = u8::from(reflect);
            let mut draw = |x: f64, y: f64| {
                record[t + 60..t + 68].copy_from_slice(&x.to_be_bytes());
                record[t + 68..t + 76].copy_from_slice(&y.to_be_bytes());
                db.connection().execute("UPDATE Layer SET LayerEffectInfo=?1,LayerEffectAttached=1,LayerEffectHas1_0_19=1,LayerOpacity=128 WHERE LayerType=1",[&record]).unwrap();
                clip.render_canvas_from_database(&db, 2, RenderOptions::default())
                    .unwrap()
                    .image
            };
            let original = draw(0., 0.);
            let shifted = draw(-7., 3.);
            assert_ne!(original.pixels(), shifted.pixels());
            for y in 0..28 {
                for x in 0..28 {
                    assert_eq!(
                        at(&shifted, x, y),
                        at(&original, (x + 7) % 28, (y + 25) % 28)
                    );
                }
            }
        }
    }
}

#[test]
fn raster_tone_trailer_preserves_shape_selection() {
    let input = RasterImage::from_pixels(9, 9, PixelFormat::Rgba8, [120, 120, 120, 255].repeat(81))
        .unwrap();
    let (mut clip, db) = setup(input);
    let mut record = payload(Boundary::None, false, true);
    let start = parameter_offset(&record, "Tone");
    for dpi in [72_f64, 600.] {
        record[start + 4..start + 12].copy_from_slice(&dpi.to_be_bytes());
        db.connection()
            .execute("UPDATE Canvas SET CanvasResolution=?1", [dpi])
            .unwrap();
        for shape in 0_u32..=25 {
            record[start + 12..start + 16].copy_from_slice(&shape.to_be_bytes());
            db.connection().execute("UPDATE Layer SET LayerEffectInfo=?1,LayerEffectAttached=1,LayerEffectHas1_0_19=1 WHERE LayerType=1",[&record]).unwrap();
            let result = clip.render_canvas_from_database(&db, 2, RenderOptions::default());
            if (1..=24).contains(&shape) {
                let image = result.unwrap().image;
                assert!(
                    image
                        .pixels()
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .all(|p| matches!(p, [0, 0, 0, 255] | [255, 255, 255, 255]))
                );
            } else {
                assert!(matches!(result, Err(Error::UnsupportedRender { .. })));
            }
        }
    }
}

fn parameter_offset(record: &[u8], name: &str) -> usize {
    let label = format!("Effect{name}")
        .encode_utf16()
        .flat_map(u16::to_be_bytes)
        .collect::<Vec<_>>();
    record
        .windows(label.len())
        .position(|s| s == label)
        .unwrap()
        + label.len()
        + if matches!(name, "Tone" | "Edge") {
            0
        } else {
            4
        }
}

#[test]
fn print_screen_keeps_its_period_and_rejects_unbounded_pitch() {
    let input = RasterImage::from_pixels(120, 4, PixelFormat::Rgba8, [96, 96, 96, 255].repeat(480))
        .unwrap();
    let (mut clip, db) = setup(input);
    let mut record = payload(Boundary::None, false, true);
    let start = parameter_offset(&record, "Tone");
    for (dpi, frequency, period) in [
        (600_f64, 60_f64, 28),
        (1200., 60., 56),
        (600., 25., 34),
        (600., 28., 30),
        (72., 15., 24),
        (72., 20., 24),
        (1200., 4., 0),
        (600., 86., 0),
        (2400., 60., 0),
    ] {
        record[start + 24..start + 32].copy_from_slice(&frequency.to_be_bytes());
        record[start + 4..start + 12].copy_from_slice(&dpi.to_be_bytes());
        db.connection()
            .execute("UPDATE Canvas SET CanvasResolution=?1", [dpi])
            .unwrap();
        db.connection().execute("UPDATE Layer SET LayerEffectInfo=?1,LayerEffectAttached=1,LayerEffectHas1_0_19=1 WHERE LayerType=1",[&record]).unwrap();
        let result = clip.render_canvas_from_database(&db, 2, RenderOptions::default());
        if period == 0 {
            assert!(matches!(result, Err(Error::UnsupportedRender { .. })));
            continue;
        }
        let image = result.unwrap().image;
        for y in 0..4 {
            for x in 0..120 - period {
                assert_eq!(at(&image, x, y), at(&image, x + period, y));
            }
        }
        assert!(image.pixels().as_chunks::<4>().0.iter().any(|p| p[0] == 0));
        assert!(
            image
                .pixels()
                .as_chunks::<4>()
                .0
                .iter()
                .any(|p| p[0] == 255)
        );
    }
}

#[test]
fn tone_stroke_switches_from_center_threshold_to_solid_interior() {
    let mut pixels = vec![0; 56 * 24 * 4];
    for (i, a) in [86, 87, 1, 51, 52].into_iter().enumerate() {
        pixels[(12 * 56 + 4 + 10 * i) * 4 + 3] = a;
    }
    let (mut clip, db) =
        setup(RasterImage::from_pixels(56, 24, PixelFormat::Rgba8, pixels).unwrap());
    let mut record = payload(Boundary::Edge, false, true);
    let start = parameter_offset(&record, "Edge");
    for width in 1..=10 {
        record[start + 4..start + 12].copy_from_slice(&f64::from(width).to_be_bytes());
        db.connection().execute("UPDATE Layer SET LayerEffectInfo=?1,LayerEffectAttached=1,LayerEffectHas1_0_19=1 WHERE LayerType=1",[&record]).unwrap();
        let image = clip
            .render_canvas_from_database(&db, 2, RenderOptions::default())
            .unwrap()
            .image;
        if width == 1 {
            assert_eq!(at(&image, 5, 12)[3], 0);
            assert_eq!(at(&image, 15, 12)[3], 255);
        } else {
            let distance = width as usize;
            assert_eq!(at(&image, 24, 12 + distance - 1)[3], 255);
            assert_eq!(at(&image, 24, 12 + distance)[3], 0);
        }
        if width == 4 {
            assert_eq!(at(&image, 35, 16)[3], 0);
            assert_eq!(at(&image, 45, 16)[3], 255);
        }
    }
}

#[test]
fn raster_preview_reads_thresholds_and_rejects_unknown_encoding() {
    let pixels = vec![255, 0, 0, 127, 255, 0, 0, 128, 0, 255, 0, 255];
    let (mut clip, db) = setup(RasterImage::from_pixels(3, 1, PixelFormat::Rgba8, pixels).unwrap());
    db.connection()
        .execute_batch("UPDATE Layer SET UsePreviewColorType=1 WHERE LayerType=1")
        .unwrap();
    let mono = render(&mut clip, &db, Boundary::None, false, false, false);
    assert_eq!(at(&mono, 0, 0)[3], 0);
    assert_eq!(at(&mono, 1, 0), [0, 0, 0, 255]);
    assert_eq!(at(&mono, 2, 0), [255; 4]);
    db.connection()
        .execute_batch("UPDATE Layer SET PreviewColorTypeIndex=1 WHERE LayerType=1")
        .unwrap();
    let gray = render(&mut clip, &db, Boundary::None, false, false, false);
    assert_eq!(at(&gray, 1, 0), [76, 76, 76, 128]);
    db.connection().execute_batch("UPDATE Layer SET PreviewColorTypeIndex=2, PreviewColorTypeThresholdImage=12345 WHERE LayerType=1").unwrap();
    assert!(matches!(
        clip.render_canvas_from_database(&db, 2, RenderOptions::default()),
        Err(Error::UnsupportedRender { .. })
    ));
}

#[test]
fn missing_reduced_material_cache_falls_back_to_original() {
    let solid = |rgba: [u8; 4]| {
        RasterImage::from_pixels(8, 8, PixelFormat::Rgba8, rgba.repeat(64)).unwrap()
    };
    let (mut clip, db) = setup_layers(solid([0, 0, 0, 255]), Some(solid([64, 64, 64, 128])));
    let c = db.connection();
    c.execute_batch("INSERT INTO Mipmap SELECT NULL,900,CanvasId,LayerId,1,901 FROM Mipmap WHERE MainId=(SELECT LayerRenderMipmap FROM Layer WHERE LayerName='ink');
        INSERT INTO MipmapInfo SELECT NULL,901,CanvasId,LayerId,100,902,0 FROM Mipmap WHERE MainId=900;
        INSERT INTO Offscreen SELECT NULL,902,CanvasId,LayerId,Attribute,CAST('extrnlid00000000000000000000000000000000' AS BLOB) FROM Offscreen WHERE LayerId=(SELECT MainId FROM Layer WHERE LayerName='ink') LIMIT 1;").unwrap();
    c.execute(
        "UPDATE Layer SET LayerType=0, DrawToRenderOffscreenType=20,
         ResizableOriginalMipmap=LayerRenderMipmap, LayerRenderMipmap=900,
         ResizableImageInfo=?1, UsePreviewColorType=1, DrawUpperMipmapForMonochromeUse=1,
         DrawUpperMipmapForMonochromeIndex=1 WHERE LayerName='ink'",
        [material_line::tests::frame(8, 8, 0., 0.)],
    )
    .unwrap();
    let id = c
        .query_row("SELECT MainId FROM Layer WHERE LayerName='ink'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert!(default_material_reduction_fields(&db, id).unwrap());
    let mut draw = |allow_caches| {
        let state = RenderState {
            allow_caches,
            ..Default::default()
        };
        let result = clip
            .render_with_database_and_fonts(&db, 2, RenderOptions::default(), None, Some(&state))
            .unwrap();
        assert_eq!(result.report.cached_object_layers, 0);
        result.image
    };
    let original = draw(false);
    assert_eq!(draw(true), original);
}

#[test]
fn texture_original_requires_matching_owner_and_tracks_signed_translation() {
    let solid = |rgba: [u8; 4]| {
        RasterImage::from_pixels(8, 8, PixelFormat::Rgba8, rgba.repeat(64)).unwrap()
    };
    let (mut clip, db) = setup_layers(solid([0, 0, 0, 255]), Some(solid([64, 64, 64, 128])));
    let c = db.connection();
    c.execute_batch("INSERT INTO Mipmap SELECT NULL,900,CanvasId,LayerId,1,901 FROM Mipmap WHERE MainId=(SELECT LayerRenderMipmap FROM Layer WHERE LayerName='ink');
        INSERT INTO MipmapInfo SELECT NULL,901,CanvasId,LayerId,100,902,0 FROM Mipmap WHERE MainId=900;
        INSERT INTO Offscreen SELECT NULL,902,CanvasId,LayerId,Attribute,CAST('extrnlid00000000000000000000000000000000' AS BLOB) FROM Offscreen WHERE LayerId=(SELECT MainId FROM Layer WHERE LayerName='ink') LIMIT 1;").unwrap();
    let frame = material_line::tests::frame;
    c.execute(
        "UPDATE Layer SET LayerType=0, DrawToRenderOffscreenType=20,
        ResizableOriginalMipmap=LayerRenderMipmap, LayerRenderMipmap=900,
        ResizableImageInfo=?1, LayerEffectInfo=?2,LayerEffectAttached=1,LayerEffectHas1_0_19=1
        WHERE LayerName='ink'",
        params![
            frame(8, 8, 0., 0.),
            make_payload(Boundary::None, false, false, true)
        ],
    )
    .unwrap();
    // Hold the geometry fixed while changing the claimed owner.
    c.execute_batch("UPDATE Offscreen SET LayerId=999 WHERE MainId!=902 AND LayerId=(SELECT MainId FROM Layer WHERE LayerName='ink')").unwrap();
    assert!(
        clip.render_canvas_from_database(&db, 2, RenderOptions::default())
            .is_err()
    );
    c.execute_batch("UPDATE Offscreen SET LayerId=(SELECT MainId FROM Layer WHERE LayerName='ink') WHERE LayerId=999").unwrap();
    let result = clip
        .render_canvas_from_database(&db, 2, RenderOptions::default())
        .unwrap();
    assert_eq!(at(&result.image, 0, 0), [128, 128, 128, 128]);
    for (dx, dy) in [(2, -3), (-1, 1), (-8, 0)] {
        c.execute(
            "UPDATE Layer SET ResizableImageInfo=?1 WHERE LayerName='ink'",
            [frame(8, 8, f64::from(dx), f64::from(dy))],
        )
        .unwrap();
        let shifted = clip
            .render_canvas_from_database(&db, 2, RenderOptions::default())
            .unwrap();
        for y in 0..8 {
            for x in 0..8 {
                let covered = (0..8).contains(&(x - dx)) && (0..8).contains(&(y - dy));
                let rgb = if covered { 128 } else { 0 };
                assert_eq!(
                    at(&shifted.image, x as usize, y as usize),
                    [rgb, rgb, rgb, 128]
                );
            }
        }
    }
    c.execute(
        "UPDATE Layer SET ResizableImageInfo=?1 WHERE LayerName='ink'",
        [frame(7, 8, 1., 0.)],
    )
    .unwrap();
    assert!(matches!(
        clip.render_canvas_from_database(&db, 2, RenderOptions::default()),
        Err(Error::UnsupportedRender { .. })
    ));
}

fn gray_mask(values: &[u8], offset: (i64, i64), outside: u8) -> Mask {
    Mask {
        image: RasterImage::from_pixels(
            values.len() as u32,
            1,
            PixelFormat::Gray8,
            values.to_vec(),
        )
        .unwrap(),
        offset,
        outside,
        charged: 0,
        sparse_line_tiles: None,
    }
}

#[test]
fn moved_print_raster_carries_its_luminance_screen() {
    let input = RasterImage::from_pixels(
        56,
        56,
        PixelFormat::Rgba8,
        [110, 110, 110, 255].repeat(56 * 56),
    )
    .unwrap();
    let (mut clip, db) = setup(input);
    let mut record = payload(Boundary::None, false, true);
    let t = parameter_offset(&record, "Tone");
    record[t + 4..t + 12].copy_from_slice(&600_f64.to_be_bytes());
    record[t + 19] = 1;
    record[t + 24..t + 32].copy_from_slice(&60_f64.to_be_bytes());
    record[t + 52..t + 56].copy_from_slice(&3_i32.to_be_bytes());
    db.connection()
        .execute("UPDATE Canvas SET CanvasResolution=600", [])
        .unwrap();
    db.connection().execute("UPDATE Layer SET LayerEffectInfo=?1,LayerEffectAttached=1,LayerEffectHas1_0_19=1,LayerOpacity=256 WHERE LayerType=1",[&record]).unwrap();
    let before = clip
        .render_canvas_from_database(&db, 2, RenderOptions::default())
        .unwrap()
        .image;
    db.connection()
        .execute(
            "UPDATE Layer SET LayerOffsetX=-4,LayerOffsetY=5 WHERE LayerType=1",
            [],
        )
        .unwrap();
    let after = clip
        .render_canvas_from_database(&db, 2, RenderOptions::default())
        .unwrap()
        .image;
    assert_ne!(before.pixels(), after.pixels());
    let mut changed = false;
    for y in 5..56 {
        for x in 0..52 {
            changed |= at(&before, x, y) != at(&before, x + 4, y - 5);
            assert_eq!(at(&after, x, y), at(&before, x + 4, y - 5));
        }
    }
    assert!(changed);
}

#[test]
fn translated_noise_fill_uses_signed_canvas_coordinates() {
    let blank = RasterImage::from_pixels(32, 32, PixelFormat::Rgba8, vec![0; 32 * 32 * 4]).unwrap();
    let (_, db) = setup(blank.clone());
    let mut record = payload(Boundary::None, false, true);
    let t = parameter_offset(&record, "Tone");
    record[t + 4..t + 12].copy_from_slice(&600_f64.to_be_bytes());
    record[t + 15] = 7;
    record[t + 19] = 2;
    let mut draw = |x: i32, y: i32, origin| {
        record[t + 52..t + 56].copy_from_slice(&x.to_be_bytes());
        record[t + 56..t + 60].copy_from_slice(&y.to_be_bytes());
        db.connection()
            .execute(
                "UPDATE Layer SET LayerEffectInfo=?1 WHERE LayerType=1",
                [&record],
            )
            .unwrap();
        let effect = db
            .layer_effects(3, Limits::default())
            .unwrap()
            .unwrap()
            .calibrated_fill_tone()
            .unwrap();
        let mut image = blank.clone();
        tone::apply_specified_fill(&mut image, effect, origin);
        image
    };
    let base = draw(0, 0, (20, 20));
    let moved = draw(-3, 5, (17, 25));
    assert_eq!(base.pixels(), moved.pixels());
    assert_ne!(base.pixels(), draw(-3, 5, (20, 20)).pixels());
}

#[test]
fn specified_fill_grid_follows_projected_basis_and_rejects_oversized_cells() {
    let blank = RasterImage::from_pixels(64, 64, PixelFormat::Rgba8, vec![0; 64 * 64 * 4]).unwrap();
    let (_, db) = setup(blank.clone());
    let mut record = payload(Boundary::None, false, true);
    let t = parameter_offset(&record, "Tone");
    record[t + 19] = 2;
    record[t + 23] = 40;
    record[t + 47] = 10;
    let mut draw = |dpi: f64, frequency: f64, angle: u32| {
        record[t + 4..t + 12].copy_from_slice(&dpi.to_be_bytes());
        record[t + 24..t + 32].copy_from_slice(&frequency.to_be_bytes());
        record[t + 40..t + 44].copy_from_slice(&angle.to_be_bytes());
        db.connection()
            .execute(
                "UPDATE Layer SET LayerEffectInfo=?1 WHERE LayerType=1",
                [&record],
            )
            .unwrap();
        let effect = db
            .layer_effects(3, Limits::default())
            .unwrap()
            .unwrap()
            .calibrated_fill_tone()?;
        let mut image = blank.clone();
        tone::apply_specified_fill(&mut image, effect, (0, 0));
        let mut region =
            RasterImage::from_pixels(7, 3, PixelFormat::Rgba8, vec![0; 7 * 3 * 4]).unwrap();
        tone::apply_specified_fill(&mut region, effect, (17, 25));
        for (row, expected) in region
            .pixels()
            .as_chunks::<28>()
            .0
            .iter()
            .zip(image.pixels().as_chunks::<256>().0.iter().skip(25))
        {
            assert_eq!(row, &expected[68..96]);
        }
        Some(image)
    };
    for (dpi, f, a, u, v) in [
        (72., 12., 30, 5, 3),
        (72., 5., 45, 10, 10),
        (600., 30., 0, 20, 0),
        (600., 60., 75, 3, 10),
    ] {
        let image = draw(dpi, f, a).unwrap();
        let mut black = 0;
        for y in 0..u + v {
            for x in 0..u + v {
                let pixel = at(&image, x + v, y);
                assert_eq!(pixel, at(&image, x + v + u, y + v));
                assert_eq!(pixel, at(&image, x, y + u));
                let px = x as i32 - v as i32;
                let (u, v, y) = (u as i32, v as i32, y as i32);
                let area = u * u + v * v;
                if (0..area).contains(&(u * px + v * y))
                    && (0..area).contains(&(u * y - v * px))
                    && pixel[3] == 255
                {
                    black += 1;
                }
            }
        }
        assert_eq!(black, ((u * u + v * v) * 40 + 50) / 100);
    }
    assert!(draw(600., 4., 45).is_none());
    assert!(draw(600., 5., 45).is_some());
    assert_eq!(draw(72., 60., 0), draw(72., 60., 90));
}

#[test]
fn specified_circle_repeats_whole_spots_and_masks_after_screening() {
    let blank = RasterImage::from_pixels(16, 16, PixelFormat::Rgba8, vec![0; 16 * 16 * 4]).unwrap();
    let (_, db) = setup(blank.clone());
    let mut record = payload(Boundary::None, false, true);
    let t = parameter_offset(&record, "Tone");
    record[t + 19] = 2;
    record[t + 47] = 10;
    for (density, count) in [(40, 3), (50, 4), (100, 8)] {
        record[t + 23] = density;
        db.connection()
            .execute(
                "UPDATE Layer SET LayerEffectInfo=?1 WHERE LayerType=1",
                [&record],
            )
            .unwrap();
        let fx = db
            .layer_effects(3, Limits::default())
            .unwrap()
            .unwrap()
            .calibrated_fill_tone()
            .unwrap();
        let mut image = blank.clone();
        tone::apply_specified_fill(&mut image, fx, (0, 0));
        assert_eq!(
            image
                .pixels()
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|p| p[3] != 0)
                .count(),
            32 * count
        );
        for y in 0..16 {
            for x in 0..16 {
                assert_eq!(at(&image, x, y), at(&image, x % 4, y % 4));
            }
        }
        // Once the circle reaches both negative neighbours, row order
        // fills the quota before the bottom neighbour can be visited.
        if density == 40 || density == 50 {
            assert_eq!(at(&image, 0, 3)[3], if density == 40 { 255 } else { 0 });
            assert_eq!(at(&image, 0, 1)[3], if density == 40 { 0 } else { 255 });
        }
        let mask = gray_mask(&[103; 16], (0, 0), 0);
        let mut out = vec![0; 16 * 16 * 4];
        place_normal(
            &mut out,
            (16, 16),
            &image,
            (0, 0),
            256,
            Some(&mask),
            0,
            false,
        );
        for x in 0..16 {
            assert_eq!(
                out[4 * x + 3],
                if at(&image, x, 0)[3] == 255 { 103 } else { 0 }
            );
        }
        assert!(out[64..].iter().all(|&v| v == 0));
    }
}

#[test]
fn masked_preview_and_effects_share_the_selected_range() {
    let mask: Vec<u8> = (0..=255).collect();
    let image = RasterImage::from_pixels(16, 16, PixelFormat::Rgba8, [51, 179, 7, 255].repeat(256))
        .unwrap();
    let (mut masked, db) = setup_masked(image.clone(), &mask);
    let (mut plain, control) = setup(image.clone());
    let mut painted = image;
    for (mut p, &a) in painted.rgba8_pixels_mut().unwrap().zip(&mask) {
        p.a = a;
    }
    let (mut source, painted_db) = setup(painted);
    for kind in [1, 2] {
        for database in [&db, &control, &painted_db] {
            database.connection().execute(
                "UPDATE Layer SET UsePreviewColorType=1,PreviewColorTypeIndex=?1 WHERE LayerType IN (1,3)",
                [kind],
            ).unwrap();
        }
        for (boundary, line, tone, color) in [
            (Boundary::Edge, false, false, false),
            (Boundary::None, true, false, false),
            (Boundary::None, false, true, false),
            (Boundary::None, false, false, true),
        ] {
            let full = render(&mut plain, &control, boundary, line, tone, color);
            let first = render(&mut source, &painted_db, boundary, line, tone, color);
            for before in [false, true] {
                set_mask_range(&db, before);
                let result = render(&mut masked, &db, boundary, line, tone, color);
                for (i, &m) in mask.iter().enumerate() {
                    let (x, y) = (i % 16, i / 16);
                    let mut expected = at(if before { &first } else { &full }, x, y);
                    if !before {
                        expected[3] = (u16::from(expected[3]) * u16::from(m) / 255) as u8;
                        if expected[3] == 0 {
                            expected = [255, 255, 255, 0];
                        }
                        if kind == 2 && boundary == Boundary::Edge && m > 0 {
                            // The binary underlay and opaque source each
                            // receive the fractional mask before normal-over.
                            let ink = expected;
                            expected = [255, 255, 255, m];
                            normal_over(&mut expected, ink);
                        }
                    }
                    assert_eq!(
                        at(&result, x, y),
                        expected,
                        "kind={kind} before={before} {boundary:?} line={line} tone={tone} color={color} mask={m}"
                    );
                }
            }
        }
    }
}

#[test]
fn masked_preview_rejects_unverified_combinations() {
    let image = RasterImage::from_pixels(1, 1, PixelFormat::Rgba8, vec![8, 16, 32, 255]).unwrap();
    let (mut clip, db) = setup_masked(image, &[192]);
    db.connection()
        .execute_batch("UPDATE Layer SET UsePreviewColorType=1 WHERE LayerType=3")
        .unwrap();
    db.connection()
        .execute_batch("UPDATE Layer SET LayerOpacity=64 WHERE LayerType=3")
        .unwrap();
    for before in [false, true] {
        let record = payload(Boundary::Edge, true, true);
        assert!(matches!(
            render_with_range(&mut clip, &db, &record, before),
            Err(Error::UnsupportedRender { .. })
        ));
    }
    db.connection()
        .execute_batch(
            "UPDATE Layer SET LayerOpacity=256,PreviewColorTypeWhiteChecked=0 WHERE LayerType=3",
        )
        .unwrap();
    let record = payload(Boundary::None, false, true);
    assert!(matches!(
        render_with_range(&mut clip, &db, &record, true),
        Err(Error::UnsupportedRender { .. })
    ));
}

#[test]
fn masked_preview_binarizes_source_before_feathering() {
    let image = RasterImage::from_pixels(
        3,
        1,
        PixelFormat::Rgba8,
        vec![255, 255, 255, 128, 0, 0, 0, 127, 0, 0, 0, 255],
    )
    .unwrap();
    let (mut clip, db) = setup_masked(image, &[11, 255, 187]);
    db.connection()
        .execute_batch("UPDATE Layer SET UsePreviewColorType=1 WHERE LayerType=3")
        .unwrap();
    let target = clip
        .render_canvas_from_database(&db, 2, RenderOptions::default())
        .unwrap()
        .image;
    assert_eq!(
        target.pixels(),
        &[255, 255, 255, 11, 255, 255, 255, 0, 0, 0, 0, 187]
    );
}

#[test]
fn masked_source_uses_world_coordinates_and_discards_hidden_colors() {
    for outside in [0, 255] {
        let mask = gray_mask(&[0, 1, 128, 255], (-1, 7), outside);
        let ink = [90, 120, 180, 129];
        let mut image = RasterImage::from_pixels(6, 1, PixelFormat::Rgba8, ink.repeat(6)).unwrap();
        mask.apply_to_source(&mut image, (-2, 7));
        let background = if outside == 0 { [0; 4] } else { ink };
        assert_eq!(at(&image, 0, 0), background);
        assert_eq!(at(&image, 1, 0), [0; 4]);
        // A nonzero mask preserves RGB even when byte alpha truncates to zero.
        assert_eq!(at(&image, 2, 0), [90, 120, 180, 0]);
        assert_eq!(at(&image, 3, 0), [90, 120, 180, 64]);
        assert_eq!(at(&image, 4, 0), ink);
        assert_eq!(at(&image, 5, 0), background);
    }
}

#[test]
fn masking_the_source_allows_a_border_beyond_the_mask() {
    let input =
        RasterImage::from_pixels(13, 1, PixelFormat::Rgba8, [30, 60, 90, 255].repeat(13)).unwrap();
    let mut mask = [0; 13];
    mask[6] = 255;
    let (mut clip, db) = setup_masked(input, &mask);
    let record = payload(Boundary::Edge, false, false);
    let expanded = render_with_range(&mut clip, &db, &record, true).unwrap();
    assert_eq!(at(&expanded, 6, 0), [30, 60, 90, 255]);
    assert_eq!(at(&expanded, 7, 0), [255; 4]);
    assert_eq!(at(&expanded, 11, 0)[3], 0);
    let cropped = render_with_range(&mut clip, &db, &record, false).unwrap();
    assert_eq!(at(&cropped, 6, 0), [30, 60, 90, 255]);
    assert_eq!(at(&cropped, 7, 0)[3], 0);
}

#[test]
fn unreflected_border_masks_both_branches_before_compositing() {
    let ink = RasterImage::from_pixels(1, 1, PixelFormat::Rgba8, vec![0, 0, 0, 255]).unwrap();
    let (_, db) = setup(ink.clone());
    let mut record = payload(Boundary::Edge, false, false);
    let tail = record.len() - 20;
    record[tail + 15] = 0;
    let id: i64 = db
        .connection()
        .query_row(
            "UPDATE Layer SET LayerEffectInfo=?1 WHERE LayerType=1 RETURNING MainId",
            [record],
            |row| row.get(0),
        )
        .unwrap();
    let edge = db
        .layer_effects(id, Limits::default())
        .unwrap()
        .unwrap()
        .calibrated_edge()
        .unwrap();
    let mask = gray_mask(&[128, 31], (-1, 3), 0);
    let result = edge::expand_with_mask(&ink, edge, 2, Some((&mask, (-1, 3)))).unwrap();
    let mut expected = [255, 255, 255, 128];
    normal_over(&mut expected, [0, 0, 0, 128]);
    assert_eq!(at(&result, 2, 2), expected);
    assert_eq!(at(&result, 3, 2), [255, 255, 255, 31]);
    assert_eq!(at(&result, 1, 2)[3], 0);
}

#[test]
fn correction_base_does_not_lock_the_next_raster_to_backdrop_alpha() {
    let row = |p: [u8; 4]| RasterImage::from_pixels(2, 1, PixelFormat::Rgba8, p.repeat(2)).unwrap();
    let input = RasterImage::from_pixels(
        2,
        1,
        PixelFormat::Rgba8,
        vec![20, 70, 100, 128, 255, 255, 255, 0],
    )
    .unwrap();
    let (mut clip, db) = setup_stack(input, Some(row([0; 4])), Some(row([30, 65, 100, 128])));
    let c = db.connection();
    let invert = [6_i32, 0]
        .into_iter()
        .flat_map(i32::to_be_bytes)
        .collect::<Vec<_>>();
    c.execute("UPDATE Layer SET LayerType=4098,SpecialRenderType=13,FilterLayerInfo=?1 WHERE LayerName='middle'",[invert]).unwrap();
    c.execute_batch("UPDATE Layer SET LayerClip=1 WHERE LayerName='ink'")
        .unwrap();
    for opacity in [256, 128] {
        c.execute(
            "UPDATE Layer SET LayerOpacity=?1 WHERE LayerName='ink'",
            [opacity],
        )
        .unwrap();
        let result = clip
            .render_canvas_from_database(&db, 2, RenderOptions::default())
            .unwrap()
            .image;
        let inverted = [225, 190, 155, 128];
        let mut expected = inverted;
        normal_over(&mut expected, [20, 70, 100, scaled_alpha(128, opacity)]);
        assert_eq!(at(&result, 0, 0), expected);
        assert_eq!(at(&result, 1, 0), inverted);
    }
    // Non-normal companions are outside the measured clipping rule.
    c.execute_batch("UPDATE Layer SET LayerComposite=2 WHERE LayerName='ink'")
        .unwrap();
    assert!(matches!(
        clip.render_canvas_from_database(&db, 2, RenderOptions::default()),
        Err(Error::UnsupportedRender { .. })
    ));
}

#[test]
fn clipped_preview_thresholds_ink_before_restoring_base_alpha() {
    let ink = RasterImage::from_pixels(
        3,
        1,
        PixelFormat::Rgba8,
        vec![127, 127, 127, 255, 128, 128, 128, 128, 255, 255, 255, 127],
    )
    .unwrap();
    let base =
        RasterImage::from_pixels(3, 1, PixelFormat::Rgba8, [30, 60, 90, 73].repeat(3)).unwrap();
    let (mut clip, db) = setup_layers(ink, Some(base));
    let c = db.connection();
    c.execute_batch("UPDATE Layer SET LayerClip=1,UsePreviewColorType=1 WHERE LayerName='ink'")
        .unwrap();
    let mut draw = || {
        clip.render_canvas_from_database(&db, 2, RenderOptions::default())
            .unwrap()
            .image
    };
    let mono = draw();
    assert_eq!(at(&mono, 0, 0), [0, 0, 0, 73]);
    assert_eq!(at(&mono, 1, 0), [255, 255, 255, 73]);
    assert_eq!(at(&mono, 2, 0), [30, 60, 90, 73]);
    c.execute_batch("UPDATE Layer SET PreviewColorTypeWhiteChecked=0 WHERE LayerName='ink'")
        .unwrap();
    assert_eq!(at(&draw(), 1, 0), [30, 60, 90, 73]);
    c.execute_batch("UPDATE Layer SET LayerOpacity=128 WHERE LayerName='ink'")
        .unwrap();
    assert_eq!(at(&draw(), 0, 0), [30, 60, 90, 73]);
    c.execute_batch("UPDATE Layer SET PreviewColorTypeApplyOpacity=0 WHERE LayerName='ink'")
        .unwrap();
    let mut expected = [30, 60, 90, 255];
    normal_over(&mut expected, [0, 0, 0, 127]);
    expected[3] = 73;
    assert_eq!(at(&draw(), 0, 0), expected);
    c.execute_batch("UPDATE Layer SET LayerOpacity=128 WHERE LayerName='base'")
        .unwrap();
    assert!(matches!(
        clip.render_canvas_from_database(&db, 2, RenderOptions::default()),
        Err(Error::UnsupportedRender { .. })
    ));
}

fn shorten_legacy_effects(fx: &mut Vec<u8>) {
    let water = parameter_offset(fx, "WaterEdge");
    fx[water - 4..water].copy_from_slice(&40u32.to_be_bytes());
    fx.drain(water + 36..water + 56);
    fx.truncate(fx.len() - 8);
    let len = fx.len() as u32;
    fx[..4].copy_from_slice(&len.to_be_bytes());
}

#[test]
fn inactive_legacy_effects_leave_pixels_unchanged() {
    let (mut clip, db) =
        setup(RasterImage::from_pixels(1, 1, PixelFormat::Rgba8, [9, 20, 70, 255]).unwrap());
    let mut fx = payload(Boundary::None, false, false);
    shorten_legacy_effects(&mut fx);
    db.connection()
        .execute(
            "UPDATE Layer SET LayerEffectInfo=?1 WHERE LayerType=1",
            [fx],
        )
        .unwrap();
    let rendered = clip
        .render_canvas_from_database(&db, 2, RenderOptions::default())
        .unwrap();
    assert_eq!(at(&rendered.image, 0, 0), [9, 20, 70, 255]);
}

#[test]
fn legacy_print_screen_keeps_its_separate_border() {
    let mut pixels = vec![0; 32 * 32 * 4];
    let idx = 4 * (16 * 32 + 16);
    pixels[idx..idx + 4].copy_from_slice(&[0, 0, 0, 255]);
    let (mut clip, db) =
        setup(RasterImage::from_pixels(32, 32, PixelFormat::Rgba8, pixels).unwrap());
    let mut fx = payload(Boundary::Edge, false, true);
    shorten_legacy_effects(&mut fx);
    let t = parameter_offset(&fx, "Tone");
    fx[t + 4..t + 12].copy_from_slice(&600_f64.to_be_bytes());
    fx[t + 19] = 0;
    fx[t + 52..t + 56].copy_from_slice(&5_i32.to_be_bytes());
    let e = parameter_offset(&fx, "Edge");
    fx[e + 4..e + 12].copy_from_slice(&6_f64.to_be_bytes());
    let c = db.connection();
    c.execute("UPDATE Canvas SET CanvasResolution=600", [])
        .unwrap();
    c.execute("UPDATE Layer SET LayerEffectInfo=?1,LayerEffectAttached=1,LayerEffectHas1_0_19=1 WHERE LayerType=1",[fx]).unwrap();
    let result = clip
        .render_canvas_from_database(&db, 2, RenderOptions::default())
        .unwrap()
        .image;
    assert_eq!(at(&result, 12, 16)[3], 255);
    assert_eq!(at(&result, 4, 16)[3], 0);
}

#[test]
fn converted_noise_clips_to_bordered_raster_coverage() {
    let ink =
        RasterImage::from_pixels(64, 1, PixelFormat::Rgba8, [0, 0, 0, 255].repeat(64)).unwrap();
    let mut base = vec![0; 64 * 4];
    base[16 * 4..48 * 4].fill(255);
    let base = RasterImage::from_pixels(64, 1, PixelFormat::Rgba8, base).unwrap();
    let (mut clip, db) = setup_layers(ink, Some(base));
    let c = db.connection();
    c.execute("UPDATE Canvas SET CanvasResolution=600", [])
        .unwrap();
    for top in [false, true] {
        let mut fx = payload(
            if top { Boundary::None } else { Boundary::Edge },
            false,
            top,
        );
        shorten_legacy_effects(&mut fx);
        if top {
            let start = parameter_offset(&fx, "Tone");
            fx[start + 4..start + 12].copy_from_slice(&600f64.to_be_bytes());
            fx[start + 15] = 7;
        }
        c.execute("UPDATE Layer SET LayerClip=?1,LayerEffectInfo=?2,LayerEffectAttached=1,LayerEffectHas1_0_19=1,LayerOpacity=?3 WHERE LayerType=1 AND (LayerName='ink')=?1",params![top,fx,if top {128} else {256}]).unwrap();
    }
    let image = clip
        .render_canvas_from_database(&db, 2, RenderOptions::default())
        .unwrap()
        .image;
    assert_eq!(at(&image, 0, 0)[3], 0);
    assert_eq!(at(&image, 15, 0)[3], 255);
    assert!((16..48).all(|x| at(&image, x, 0)[3] == 255));
    assert!((16..48).any(|x| at(&image, x, 0)[0] < 255));
    // Multiplying the black screen over white produces the same marks
    // and keeps the whole alpha of the bordered base.
    c.execute(
        "UPDATE Layer SET LayerComposite=2 WHERE LayerName='ink'",
        [],
    )
    .unwrap();
    let multiplied = clip
        .render_canvas_from_database(&db, 2, RenderOptions::default())
        .unwrap()
        .image;
    for x in 0..64 {
        assert_eq!(at(&multiplied, x, 0)[3], at(&image, x, 0)[3]);
    }
    assert!((16..48).any(|x| at(&multiplied, x, 0)[0] < 255));
}

#[test]
fn clipped_raster_effects_preserve_the_base_alpha() {
    let mut pixels = vec![0; 13 * 4];
    pixels[24..28].copy_from_slice(&[200, 80, 60, 255]);
    let ink = RasterImage::from_pixels(13, 1, PixelFormat::Rgba8, pixels).unwrap();
    let mut base = [0, 0, 0, 83].repeat(13);
    base[5 * 4 + 3] = 0;
    let base = RasterImage::from_pixels(13, 1, PixelFormat::Rgba8, base).unwrap();
    let (mut clip, db) = setup_layers(ink, Some(base));
    let c = db.connection();
    c.execute("UPDATE Layer SET LayerClip=1 WHERE LayerName='ink'", [])
        .unwrap();
    for (boundary, line) in [
        (Boundary::Edge, false),
        (Boundary::Standard, false),
        (Boundary::Vivid, false),
        (Boundary::None, true),
    ] {
        for opacity in [256, 128] {
            c.execute("UPDATE Layer SET LayerOpacity=?1,LayerEffectInfo=?2,LayerEffectAttached=1,LayerEffectHas1_0_19=1 WHERE LayerName='ink'",
                params![opacity,payload(boundary,line,false)]).unwrap();
            let image = clip
                .render_canvas_from_database(&db, 2, RenderOptions::default())
                .unwrap()
                .image;
            for x in 0..13 {
                assert_eq!(at(&image, x, 0)[3], if x == 5 { 0 } else { 83 });
            }
            if boundary == Boundary::Edge {
                let mut expected = [0, 0, 0, 255];
                normal_over(
                    &mut expected,
                    [255, 255, 255, if opacity == 256 { 255 } else { 127 }],
                );
                expected[3] = 83;
                assert_eq!(at(&image, 7, 0), expected);
                assert_eq!(at(&image, 11, 0), [0, 0, 0, 83]);
            }
        }
    }
}

#[test]
fn unreflected_edge_opacity_depends_on_its_clipping_role() {
    for on_top in [true, false] {
        let mut pixels = vec![0; 11 * 4];
        pixels[5 * 4 + 3] = 1;
        pixels[2 * 4 + 3] = 255;
        let point = RasterImage::from_pixels(11, 1, PixelFormat::Rgba8, pixels).unwrap();
        let flat =
            RasterImage::from_pixels(11, 1, PixelFormat::Rgba8, [0, 0, 0, 83].repeat(11)).unwrap();
        let (mut clip, db) = if on_top {
            setup_layers(point, Some(flat))
        } else {
            setup_layers(flat, Some(point))
        };
        let c = db.connection();
        c.execute("UPDATE Layer SET LayerClip=1 WHERE LayerName='ink'", [])
            .unwrap();
        for smooth in [false, true] {
            let mut record = payload(Boundary::Edge, false, false);
            let tail = record.len() - 20;
            record[tail + 7] = u8::from(smooth);
            record[tail + 15] = 0;
            for opacity in [128, 256] {
                c.execute("UPDATE Layer SET LayerEffectInfo=?1,LayerEffectAttached=1,LayerEffectHas1_0_19=1,LayerOpacity=?2 WHERE LayerName=?3",
                    params![record,opacity,if on_top {"ink"} else {"base"}]).unwrap();
                let result = clip
                    .render_canvas_from_database(&db, 2, RenderOptions::default())
                    .unwrap()
                    .image;
                if on_top && opacity == 128 {
                    // Half-opacity white border, then half-opacity black ink.
                    let mut expected = [0, 0, 0, 255];
                    normal_over(&mut expected, [255, 255, 255, 127]);
                    normal_over(&mut expected, [0, 0, 0, 127]);
                    expected[3] = 83;
                    assert_eq!(at(&result, 2, 0), expected);
                }
                for (x, coverage) in [(6, 255), (8, if smooth { 127 } else { 0 }), (10, 0)] {
                    let alpha = (coverage * opacity / 256) as u8;
                    if on_top {
                        let mut expected = [0, 0, 0, 255];
                        normal_over(&mut expected, [255, 255, 255, alpha]);
                        expected[3] = 83;
                        assert_eq!(at(&result, x, 0), expected);
                    } else {
                        assert_eq!(at(&result, x, 0)[3], alpha);
                    }
                }
            }
        }
    }
}

#[test]
fn clipped_siblings_use_the_same_alpha_and_composite_in_tree_order() {
    check_sibling_order(false, false);
}

#[test]
fn each_sibling_combines_color_and_effect_before_clipping() {
    check_sibling_order(true, false);
    check_sibling_order(true, true);
}

fn check_sibling_order(color: bool, extract: bool) {
    let solid =
        |p: [u8; 4]| RasterImage::from_pixels(16, 16, PixelFormat::Rgba8, p.repeat(256)).unwrap();
    let mut base = solid([128, 128, 128, 255]);
    for mut p in base.rgba8_pixels_mut().unwrap().take(128) {
        p.a = 0;
    }
    let mut middle = solid([224, 32, 32, 180]);
    if extract {
        for mut p in middle.rgba8_pixels_mut().unwrap().skip(176) {
            p.r = 255;
            p.g = 255;
            p.b = 255;
        }
    }
    let top = solid([16, 32, 240, 255]);
    let (mut clip, db) = setup_stack(top.clone(), Some(middle.clone()), Some(base.clone()));
    let c = db.connection();
    let mut separate = Vec::new();
    for (name, image, boundary, line, tone) in [
        ("base", base, Boundary::None, false, true),
        (
            "middle",
            middle,
            if extract {
                Boundary::None
            } else {
                Boundary::Standard
            },
            extract,
            false,
        ),
        (
            "ink",
            top,
            if extract {
                Boundary::Vivid
            } else {
                Boundary::Edge
            },
            false,
            false,
        ),
    ] {
        let clipped = name != "base";
        c.execute("UPDATE Layer SET LayerEffectInfo=?1,LayerEffectAttached=1,LayerEffectHas1_0_19=1,LayerClip=?2,LayerOpacity=?3,DrawColorEnable=?5 WHERE LayerName=?4",
            params![payload(boundary,line,tone),clipped,if clipped {128} else {256},name,color]).unwrap();
        let (mut one, one_db) = setup(image);
        separate.push(render(&mut one, &one_db, boundary, line, tone, color));
    }
    let actual = clip
        .render_canvas_from_database(&db, 2, RenderOptions::default())
        .unwrap()
        .image;
    let mut visible = 0;
    for y in 0..16 {
        for x in 0..16 {
            let mut expected = at(&separate[0], x, y);
            if expected[3] != 0 {
                visible += 1;
                let alpha = expected[3];
                expected[3] = 255;
                for image in &separate[1..] {
                    let mut pixel = at(image, x, y);
                    pixel[3] /= 2;
                    normal_over(&mut expected, pixel);
                }
                expected[3] = alpha;
            }
            assert_eq!(at(&actual, x, y), expected);
        }
    }
    assert!((1..256).contains(&visible));
    // A valid last sibling cannot qualify a different middle blend mode.
    c.execute(
        "UPDATE Layer SET LayerComposite=2 WHERE LayerName='middle'",
        [],
    )
    .unwrap();
    assert!(matches!(
        clip.render_canvas_from_database(&db, 2, RenderOptions::default()),
        Err(Error::UnsupportedRender { .. })
    ));
}

#[test]
fn four_rasters_alternate_opacity_and_keep_one_clipping_base() {
    let layers = [
        ("floor", Boundary::Edge, [120, 72, 34, 173]),
        ("first", Boundary::Standard, [34, 10, 216, 155]),
        ("second", Boundary::Vivid, [240, 32, 54, 109]),
        ("last", Boundary::None, [109, 175, 90, 83]),
    ];
    let mut builder = RasterDocumentBuilder::new(16, 16, Limits::default()).unwrap();
    let mut separate = Vec::new();
    for (name, b, pixel) in layers {
        let image =
            RasterImage::from_pixels(16, 16, PixelFormat::Rgba8, pixel.repeat(256)).unwrap();
        builder
            .add_layer(image.clone(), RasterLayerOptions::new(name))
            .unwrap();
        let (mut one, db) = setup(image);
        separate.push(render(&mut one, &db, b, false, false, b == Boundary::None));
    }
    let (mut clip, db) = setup_builder(builder);
    let c = db.connection();
    for (i, (name, b, _)) in layers.into_iter().enumerate() {
        let active = b != Boundary::None;
        c.execute("UPDATE Layer SET LayerEffectInfo=?1, LayerEffectAttached=?2, LayerEffectHas1_0_19=?2, LayerClip=?3, DrawColorEnable=?4 WHERE LayerName=?5",
        params![active.then(|| payload(b,false,false)),active,i>0,!active,name]).unwrap();
    }
    for half in [0, 1] {
        for (i, (name, _, _)) in layers.iter().enumerate() {
            c.execute(
                "UPDATE Layer SET LayerOpacity=?1 WHERE LayerName=?2",
                params![if i % 2 == half { 128 } else { 256 }, name],
            )
            .unwrap();
        }
        let actual = clip
            .render_canvas_from_database(&db, 2, RenderOptions::default())
            .unwrap()
            .image;
        for y in 0..16 {
            for x in 0..16 {
                let mut expected = at(&separate[0], x, y);
                let alpha = expected[3];
                expected[3] = 255;
                for (i, image) in separate.iter().enumerate().skip(1) {
                    let mut pixel = at(image, x, y);
                    if i % 2 == half {
                        pixel[3] /= 2;
                    }
                    normal_over(&mut expected, pixel);
                }
                expected[3] = if half == 0 { alpha / 2 } else { alpha };
                assert_eq!(at(&actual, x, y), expected);
            }
        }
    }
    c.execute(
        "UPDATE Layer SET LayerComposite=2 WHERE LayerName='second'",
        [],
    )
    .unwrap();
    assert!(matches!(
        clip.render_canvas_from_database(&db, 2, RenderOptions::default()),
        Err(Error::UnsupportedRender { .. })
    ));
}

#[test]
fn disabled_empty_frame_does_not_hide_children() {
    let mut builder = RasterDocumentBuilder::new(2, 1, Limits::default()).unwrap();
    let mut options = RasterLayerOptions::new("ink");
    options.parent = Some(builder.add_folder("group", None, 256).unwrap());
    let color = [12, 34, 56, 255];
    builder
        .add_layer(
            RasterImage::from_pixels(2, 1, PixelFormat::Rgba8, color.repeat(2)).unwrap(),
            options,
        )
        .unwrap();
    let (mut clip, db) = setup_bytes(builder.build().unwrap());
    db.connection().execute("UPDATE Layer SET LayerType=0,LayerComposite=0,LayerMasking=114,LayerVisibility=1 WHERE LayerName='group'",[]).unwrap();
    let result = clip
        .render_canvas_from_database(&db, 2, RenderOptions::default())
        .unwrap();
    assert_eq!(at(&result.image, 0, 0), color);
    db.connection()
        .execute(
            "UPDATE Layer SET LayerVisibility=3 WHERE LayerName='group'",
            [],
        )
        .unwrap();
    assert!(
        clip.render_canvas_from_database(&db, 2, RenderOptions::default())
            .is_err()
    );
}

#[test]
fn pass_folder_isolates_boundaries_and_tone_but_not_layer_color() {
    let mut builder = RasterDocumentBuilder::new(12, 12, Limits::default()).unwrap();
    let solid =
        |p: [u8; 4]| RasterImage::from_pixels(12, 12, PixelFormat::Rgba8, p.repeat(144)).unwrap();
    builder
        .add_layer(solid([0, 0, 0, 255]), RasterLayerOptions::new("base"))
        .unwrap();
    let folder = builder.add_folder("group", None, 256).unwrap();
    let mut options = RasterLayerOptions::new("ink");
    options.parent = Some(folder);
    builder
        .add_layer(solid([120, 180, 220, 255]), options)
        .unwrap();
    let bytes = builder.build().unwrap();
    let (mut clip, db) = setup_bytes(bytes.clone());
    let mask: Vec<u8> = (0..144)
        .map(|i| {
            if i % 12 < 4 {
                0
            } else if i % 12 < 8 {
                128
            } else {
                255
            }
        })
        .collect();
    let (mut masked, md) = attach_mask(
        ClipFile::open(Cursor::new(bytes)).unwrap(),
        "group",
        (12, 12),
        &mask,
        false,
    );
    md.connection()
        .execute_batch("UPDATE Layer SET LayerType=2,LayerVisibility=3 WHERE LayerName='group'")
        .unwrap();
    for (clip, db, orders) in [
        (&mut clip, &db, &[None][..]),
        (&mut masked, &md, &[Some(false), Some(true)][..]),
    ] {
        for order in orders {
            if let Some(before) = order {
                db.connection()
                    .execute(
                        "UPDATE Layer SET EffectRangeType=?1 WHERE LayerName='group'",
                        [before],
                    )
                    .unwrap();
            }
            let c = db.connection();
            c.execute_batch("UPDATE Layer SET LayerComposite=2 WHERE LayerName='ink';
        UPDATE Layer SET LayerMasking=32,LayerEffectEdgeNewRender=1,EffectLayerRenderType=10,EffectRenderType=10,
        EffectReferAreaType=10,EffectSetUpdateRectType=10,EffectOffscreenFixType=10,EffectOffscreenMoveType=10 WHERE LayerName='group';").unwrap();
            for opacity in [128, 256] {
                for (boundary, _, tone, color) in
                    active_effects().filter(|(_, line, _, _)| !line).chain(
                        std::iter::once((Boundary::None, false, false, false))
                            .filter(|_| order.is_none()),
                    )
                {
                    let active = tone || boundary != Boundary::None;
                    c.execute("UPDATE Layer SET LayerOpacity=?1,LayerEffectInfo=?2,LayerEffectAttached=?3,LayerEffectHas1_0_19=?3,DrawColorEnable=?4 WHERE MainId=?5",
                params![opacity,active.then(||payload(boundary,false,tone)),active,color,folder]).unwrap();
                    let mut compose = |mode: i64| {
                        c.execute(
                            "UPDATE Layer SET LayerComposite=?1 WHERE MainId=?2",
                            params![mode, folder],
                        )
                        .unwrap();
                        clip.render_canvas_from_database(db, 2, RenderOptions::default())
                            .unwrap()
                            .image
                    };
                    let normal = compose(0);
                    let pass = compose(30);
                    if active {
                        assert_eq!(normal, pass);
                        assert_ne!(pass, solid([0, 0, 0, 255]));
                    } else {
                        assert_eq!(pass, solid([0, 0, 0, 255]));
                        assert_ne!(normal, pass);
                    }
                }
            }
        }
    }
}

#[test]
fn nested_folders_apply_the_inner_border_before_outer_color_and_opacity() {
    let mut builder = RasterDocumentBuilder::new(13, 1, Limits::default()).unwrap();
    let outer = builder.add_folder("outer", None, 128).unwrap();
    let inner = builder.add_folder("inner", Some(outer), 256).unwrap();
    let mut options = RasterLayerOptions::new("ink");
    options.parent = Some(inner);
    let mut pixels = vec![0; 52];
    pixels[24..28].copy_from_slice(&[0, 0, 0, 255]);
    builder
        .add_layer(
            RasterImage::from_pixels(13, 1, PixelFormat::Rgba8, pixels).unwrap(),
            options,
        )
        .unwrap();
    let (mut clip, db) = setup_builder(builder);
    let c = db.connection();
    c.execute("UPDATE Layer SET LayerMasking=32,DrawColorEnable=1,DrawColorSubRed=0,DrawColorSubBlue=0 WHERE MainId=?1",[outer]).unwrap();
    c.execute("UPDATE Layer SET LayerComposite=30,LayerMasking=32,LayerEffectInfo=?1,LayerEffectAttached=1,
       LayerEffectHas1_0_19=1,LayerEffectEdgeNewRender=1,EffectLayerRenderType=10,EffectRenderType=10,
       EffectReferAreaType=10,EffectSetUpdateRectType=10,EffectOffscreenFixType=10,EffectOffscreenMoveType=10 WHERE MainId=?2",
       params![payload(Boundary::Edge,false,false),inner]).unwrap();
    let actual = clip
        .render_canvas_from_database(&db, 2, RenderOptions::default())
        .unwrap()
        .image;
    assert_eq!(at(&actual, 6, 0), [0, 0, 255, 127]);
    assert_eq!(at(&actual, 7, 0), [0, 255, 0, 127]);
    assert_eq!(at(&actual, 11, 0)[3], 0);
}

#[test]
fn folder_without_boundary_or_screen_masks_after_opacity_in_both_ranges() {
    let mask = gray_mask(&[201], (0, 0), 0);
    for mask_source in [true, false] {
        let mut work = WorkingSet {
            limit: 1024,
            ..WorkingSet::default()
        };
        let mut group = work.canvas(1, 1).unwrap();
        group.copy_from_slice(&[40, 80, 120, 13]);
        let mut out = [0; 4];
        FolderComposite {
            id: 1,
            effects: None,
            color: None,
            mask: Some(&mask),
            mask_source,
            mode: 0,
            opacity: 128,
            alpha_lock: false,
        }
        .place(group, &mut out, (1, 1), &mut work)
        .unwrap();
        // Mask first gives floor(13*201/255)/2 = 5 instead of 4.
        assert_eq!(out, [40, 80, 120, 4]);
    }
}

#[test]
fn folder_tone_and_border_mask_each_output_or_mask_the_source_once() {
    let input =
        RasterImage::from_pixels(11, 1, PixelFormat::Rgba8, [0, 0, 0, 255].repeat(11)).unwrap();
    let (_, db) = setup(input);
    let id: i64 = db
        .connection()
        .query_row(
            "UPDATE Layer SET LayerEffectInfo=?1 WHERE LayerName='ink' RETURNING MainId",
            [payload(Boundary::Edge, false, true)],
            |row| row.get(0),
        )
        .unwrap();
    let effects = db.layer_effects(id, Limits::default()).unwrap().unwrap();
    let mask = gray_mask(&[128], (5, 0), 0);
    for mask_source in [false, true] {
        let mut work = WorkingSet {
            limit: 1 << 20,
            ..WorkingSet::default()
        };
        let mut group = work.canvas(11, 1).unwrap();
        group[20..24].copy_from_slice(&[0, 0, 0, 255]);
        let mut target = vec![0; 44];
        FolderComposite {
            id,
            effects: Some(&effects),
            color: None,
            mask: Some(&mask),
            mask_source,
            mode: 0,
            opacity: 256,
            alpha_lock: false,
        }
        .place(group, &mut target, (11, 1), &mut work)
        .unwrap();
        assert_eq!(work.current, 0);
        assert_eq!(target[3], 0);
        if mask_source {
            // The original coverage generates an opaque underlay, which
            // extends outside the one-pixel mask even between tone dots.
            assert_eq!(&target[24..28], &[255; 4]);
            assert_eq!(target[23], 255);
        } else {
            let mut expected = [255, 255, 255, 128];
            normal_over(&mut expected, [0, 0, 0, 128]);
            assert_eq!(&target[20..24], &expected);
            assert_eq!(target[27], 0);
        }
    }
}

#[test]
fn masked_folder_watercolor_and_tone_each_read_through_the_mask() {
    let width = 48;
    let mut pixels = vec![0; width * width * 4];
    for y in 19..41 {
        for x in 18..38 {
            pixels[(y * width + x) * 4..][..4].copy_from_slice(&[95, 130, 178, 255]);
        }
    }
    let input = RasterImage::from_pixels(
        width as u32,
        width as u32,
        PixelFormat::Rgba8,
        pixels.clone(),
    )
    .unwrap();
    let (_, db) = setup(input);
    let mask = gray_mask(&[0, 20, 128, 210, 255], (24, 25), 128);
    let run = |source: Vec<u8>, boundary, tone, masked: bool| {
        let id: i64 = db
            .connection()
            .query_row(
                "UPDATE Layer SET LayerEffectInfo=?1 WHERE LayerName='ink' RETURNING MainId",
                [payload(boundary, false, tone)],
                |row| row.get(0),
            )
            .unwrap();
        let fx = db.layer_effects(id, Limits::default()).unwrap().unwrap();
        let mut target = vec![0; source.len()];
        let mut work = WorkingSet {
            current: source.len() as u64,
            limit: 1 << 22,
            ..WorkingSet::default()
        };
        FolderComposite {
            id,
            effects: Some(&fx),
            color: None,
            mask: masked.then_some(&mask),
            mask_source: true,
            mode: 0,
            opacity: 256,
            alpha_lock: false,
        }
        .place(source, &mut target, (width as u32, width as u32), &mut work)
        .unwrap();
        assert_eq!(work.current, 0);
        target
    };
    for water in [Boundary::Standard, Boundary::Vivid] {
        let actual = run(pixels.clone(), water, true, true);
        let first = run(pixels.clone(), water, false, true);
        assert_ne!(actual, run(first.clone(), Boundary::None, true, false));
        assert_eq!(actual, run(first, Boundary::None, true, true));
        let unmasked = run(pixels.clone(), water, false, false);
        assert_ne!(actual, run(unmasked, Boundary::None, true, true));
    }
}

#[test]
fn preview_stacks_separate_ink_from_reflected_opacity() {
    let image =
        RasterImage::from_pixels(32, 32, PixelFormat::Rgba8, [64, 110, 170, 255].repeat(1024))
            .unwrap();
    let (mut clip, db) = setup(image);
    for opacity in [128, 256] {
        let mut draw = |kind: i64, b, line, tone, color| {
            db.connection().execute("UPDATE Layer SET UsePreviewColorType=1,PreviewColorTypeIndex=?1,LayerOpacity=?2 WHERE LayerType=1",params![kind,opacity]).unwrap();
            render(&mut clip, &db, b, line, tone, color)
        };
        for (b, line, tone, color) in active_effects() {
            let gray = draw(1, b, line, tone, color);
            let mono = draw(2, b, line, tone, color);
            if matches!(b, Boundary::Standard | Boundary::Vivid) && !line {
                assert_eq!(gray.pixels(), mono.pixels());
            }
            if opacity != 128 || !line {
                continue;
            }
            match (b, tone) {
                (Boundary::None, true) => {
                    assert_eq!(mono.pixels(), draw(2, b, false, true, color).pixels())
                }
                (Boundary::Edge, false) => {
                    assert_eq!(at(&mono, 0, 0)[3], 127);
                    assert_eq!(at(&gray, 0, 0)[3], 127);
                }
                (Boundary::Standard | Boundary::Vivid, false) => {
                    for output in [&gray, &mono] {
                        assert_eq!(at(output, 16, 16)[3], 190);
                    }
                }
                _ => {}
            }
        }
    }
}

#[test]
fn monochrome_boundaries_threshold_the_mask_independently_of_source_alpha() {
    let mut pixels = [80, 125, 170, 45].repeat(1024);
    for pixel in pixels[..512 * 4].as_chunks_mut::<4>().0 {
        pixel[3] = 255;
    }
    let image = RasterImage::from_pixels(32, 32, PixelFormat::Rgba8, pixels).unwrap();
    let mask: Vec<_> = (0..1024)
        .map(|i| [0, 1, 127, 128, 255][(i % 32) / 7])
        .collect();
    let (mut clip, db) = setup_masked(image.clone(), &mask);
    // Equivalent binary coverage retains the same nonzero support.
    let normalized: Vec<u8> = mask
        .iter()
        .map(|&m| match m {
            0 => 0,
            1..=127 => 1,
            _ => 255,
        })
        .collect();
    let (mut plain, control) = setup_masked(image, &normalized);
    set_mask_range(&control, true);
    for d in [&db, &control] {
        d.connection()
            .execute_batch("UPDATE Layer SET UsePreviewColorType=1 WHERE LayerType IN (1,3)")
            .unwrap();
    }
    set_mask_range(&db, true);
    for (boundary, line, tone, color) in active_effects() {
        if boundary == Boundary::None || boundary == Boundary::Edge && !(line || tone) {
            continue;
        }
        let masked = render(&mut clip, &db, boundary, line, tone, color);
        let expected = render(&mut plain, &control, boundary, line, tone, color);
        assert!(
            masked.pixels() == expected.pixels(),
            "{boundary:?} line={line} tone={tone} color={color}"
        );
    }
}

#[test]
fn monochrome_water_mask_preserves_hidden_color_until_zero() {
    let mask = gray_mask(&[0, 1, 127, 128, 255], (0, 0), 0);
    let mut image =
        RasterImage::from_pixels(5, 1, PixelFormat::Rgba8, [82, 51, 33, 45].repeat(5)).unwrap();
    mask.apply_input(&mut image, (0, 0), true);
    assert_eq!(at(&image, 0, 0), [0; 4]);
    for x in [1, 2] {
        assert_eq!(at(&image, x, 0), [82, 51, 33, 0]);
    }
    for x in [3, 4] {
        assert_eq!(at(&image, x, 0), [82, 51, 33, 45]);
    }
}

#[test]
fn named_comp_uses_uuid_and_overrides_are_local() {
    let pixel = |rgb| RasterImage::from_pixels(1, 1, PixelFormat::Rgba8, rgb).unwrap();
    let (mut clip, db) = setup_layers(
        pixel(vec![255, 0, 0, 255]),
        Some(pixel(vec![0, 0, 255, 255])),
    );
    let c = db.connection();
    c.execute_batch("UPDATE Layer SET LayerName='same' WHERE LayerType=1;
        UPDATE LayerCompManager SET FirstLayerCompIndex=7;
        INSERT INTO LayerComp SELECT 2,7,3,0,'variant',CompUuid,CompLayerInfo FROM LayerComp WHERE MainId=1").unwrap();
    let mut bytes: Vec<u8> = c
        .query_row(
            "SELECT CompLayerInfo FROM LayerComp WHERE MainId=7",
            [],
            |r| r.get(0),
        )
        .unwrap();
    bytes[8 + 32 + 27] &= !1;
    c.execute(
        "UPDATE LayerComp SET CompLayerInfo=?1 WHERE MainId=7",
        [bytes],
    )
    .unwrap();
    assert_eq!(
        db.layer_comps(Limits::default()).unwrap(),
        vec![LayerComp {
            id: 7,
            name: "variant".into()
        }]
    );
    let mut state = RenderState {
        comp: Some(7),
        ..Default::default()
    };
    let mut draw = |s: &RenderState| {
        clip.render_with_database_and_fonts(&db, 2, RenderOptions::default(), None, Some(s))
            .map(|r| at(&r.image, 0, 0))
    };
    assert_eq!(draw(&state).unwrap(), [0, 0, 255, 255]);
    assert_eq!(draw(&RenderState::default()).unwrap(), [255, 0, 0, 255]);
    state.visibility.insert(4, true);
    assert_eq!(draw(&state).unwrap(), [255, 0, 0, 255]);
    state.visibility.insert(99, true);
    assert!(draw(&state).is_err());
    c.execute_batch("UPDATE LayerComp SET CompNextIndex=7 WHERE MainId=7")
        .unwrap();
    assert!(db.layer_comps(Limits::default()).is_err());
}

#[test]
fn straight_gray_preserves_partial_alpha_and_hidden_luminance() {
    let input = RasterImage::from_pixels(
        3,
        1,
        PixelFormat::GrayAlpha8,
        vec![17, 0, 73, 128, 255, 255],
    )
    .unwrap();
    let result = expand_gray_alpha(input).unwrap();
    assert_eq!(
        result.pixels(),
        [17, 17, 17, 0, 73, 73, 73, 128, 255, 255, 255, 255]
    );
}

#[test]
fn draft_folder_exclusion_is_separate_from_saved_visibility() {
    let mut b = RasterDocumentBuilder::new(1, 1, Limits::default()).unwrap();
    let folder = b.add_folder("sketch", None, 256).unwrap();
    let mut options = RasterLayerOptions::new("visible");
    options.parent = Some(folder);
    b.add_layer(
        RasterImage::from_pixels(1, 1, PixelFormat::Rgba8, vec![31, 67, 129, 255]).unwrap(),
        options,
    )
    .unwrap();
    let (mut clip, db) = setup_bytes(b.build().unwrap());
    db.connection()
        .execute_batch("UPDATE Layer SET OutputAttribute=1 WHERE LayerName='sketch'")
        .unwrap();
    for (omit_drafts, alpha) in [(false, 255), (true, 0), (false, 255)] {
        let state = RenderState {
            omit_drafts,
            ..Default::default()
        };
        let image = clip
            .render_with_database_and_fonts(&db, 2, RenderOptions::default(), None, Some(&state))
            .unwrap()
            .image;
        assert_eq!(at(&image, 0, 0)[3], alpha);
    }
}

#[test]
fn shared_ruler_visibility_keeps_folder_contents_visible() {
    let mut b = RasterDocumentBuilder::new(1, 1, Limits::default()).unwrap();
    let folder = b.add_folder("scope", None, 256).unwrap();
    let mut options = RasterLayerOptions::new("paint");
    options.parent = Some(folder);
    b.add_layer(
        RasterImage::from_pixels(1, 1, PixelFormat::Rgba8, vec![9, 20, 70, 255]).unwrap(),
        options,
    )
    .unwrap();
    let (mut clip, db) = setup_bytes(b.build().unwrap());
    db.connection()
        .execute_batch(
            "UPDATE Layer SET LayerType=2, LayerVisibility=5, RulerRange=2 WHERE LayerName='scope'",
        )
        .unwrap();
    let rendered = clip
        .render_canvas_from_database(&db, 2, RenderOptions::default())
        .unwrap();
    assert_eq!(at(&rendered.image, 0, 0), [9, 20, 70, 255]);
}

#[test]
fn editing_ruler_does_not_hide_paint_or_enable_a_mask() {
    let (mut clip, db) =
        setup(RasterImage::from_pixels(1, 1, PixelFormat::Rgba8, vec![9, 20, 70, 255]).unwrap());
    db.connection()
        .execute_batch("UPDATE Layer SET LayerVisibility=5 WHERE LayerType=1")
        .unwrap();
    assert!(
        clip.render_canvas_from_database(&db, 2, RenderOptions::default())
            .is_err()
    );
    db.connection()
        .execute_batch("UPDATE Layer SET SpecialRulerManager=1 WHERE LayerType=1")
        .unwrap();
    let rendered = clip
        .render_canvas_from_database(&db, 2, RenderOptions::default())
        .unwrap();
    assert_eq!(at(&rendered.image, 0, 0), [9, 20, 70, 255]);
    db.connection()
        .execute_batch("UPDATE Layer SET SpecialRulerManager=NULL,RulerRange=2 WHERE LayerType=1")
        .unwrap();
    let rendered = clip
        .render_canvas_from_database(&db, 2, RenderOptions::default())
        .unwrap();
    assert_eq!(at(&rendered.image, 0, 0), [9, 20, 70, 255]);
}

#[test]
fn legacy_and_unreflected_wide_borders_reach_the_full_radius() {
    let mut ink = vec![0; 106 * 4];
    // Any nonzero source leaves a solid interior, including legacy
    // payloads without opacity reflection.
    ink[53 * 4 + 3] = 9;
    let (mut clip, db) = setup(RasterImage::from_pixels(106, 1, PixelFormat::Rgba8, ink).unwrap());
    for (legacy, smooth) in [(false, true), (true, true), (true, false)] {
        let mut bytes = payload(Boundary::Edge, false, false);
        let width = parameter_offset(&bytes, "Edge") + 4;
        let radius = if legacy { 40f64 } else { 50f64 };
        bytes[width..width + 8].copy_from_slice(&radius.to_be_bytes());
        if legacy {
            bytes.truncate(bytes.len() - 8);
            let aa = bytes.len() - 5;
            bytes[aa] = u8::from(smooth);
            let len = bytes.len() as u32;
            bytes[..4].copy_from_slice(&len.to_be_bytes());
        } else {
            let reflect = bytes.len() - 5;
            bytes[reflect] = 0;
        }
        db.connection().execute("UPDATE Layer SET LayerEffectInfo=?1,LayerEffectAttached=1,LayerEffectHas1_0_19=1 WHERE LayerType=1",[bytes]).unwrap();
        let image = clip
            .render_canvas_from_database(&db, 2, RenderOptions::default())
            .unwrap()
            .image;
        let shift = if legacy { 10 } else { 0 };
        assert_eq!(at(&image, 4 + shift, 0), [255, 255, 255, 255]);
        if legacy {
            assert_eq!(at(&image, 13, 0)[3], if smooth { 131 } else { 255 });
            assert_eq!(at(&image, 12, 0)[3], if smooth { 4 } else { 0 });
        }
        assert_eq!(at(&image, 1 + shift, 0)[3], 0);
    }
}

#[test]
fn masked_layer_keeps_coverage_when_visibility_is_toggled() {
    let ink =
        RasterImage::from_pixels(3, 1, PixelFormat::Rgba8, [17, 81, 99, 255].repeat(3)).unwrap();
    let (mut clip, db) = setup_masked(ink, &[0, 128, 255]);
    db.connection()
        .execute_batch("UPDATE Layer SET LayerMasking=2 WHERE LayerType=3")
        .unwrap();
    let mut state = RenderState::default();
    for visible in [true, false, true] {
        state.visibility.insert(3, visible);
        let result = clip
            .render_with_database_and_fonts(&db, 2, RenderOptions::default(), None, Some(&state))
            .unwrap();
        let alphas = [0, 1, 2].map(|x| at(&result.image, x, 0)[3]);
        assert_eq!(alphas, if visible { [0, 128, 255] } else { [0; 3] });
    }
}

#[test]
fn single_ink_uses_the_gray_plane_as_coverage() {
    let (_, db) = setup(RasterImage::from_pixels(1, 1, PixelFormat::Rgba8, vec![0; 4]).unwrap());
    let id = db
        .connection()
        .query_row(
            "SELECT MainId FROM Layer WHERE LayerType=1 LIMIT 1",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap();
    for (black, white, ink) in [(1, 0, 0u8), (0, 1, 255)] {
        db.connection().execute("UPDATE Layer SET LayerColorTypeIndex=1,LayerColorTypeBlackChecked=?1,LayerColorTypeWhiteChecked=?2 WHERE MainId=?3",[black,white,id]).unwrap();
        let image = RasterImage::from_pixels(3, 1, PixelFormat::Gray8, vec![0, 91, 255]).unwrap();
        let result = expand_single_ink(&db, id, image).unwrap();
        assert_eq!(
            result.pixels(),
            [ink, ink, ink, 0, ink, ink, ink, 91, ink, ink, ink, 255]
        );
    }
}

#[test]
fn normal_export_omits_story_information_but_keeps_monochrome_art() {
    let (mut clip, db) =
        setup(RasterImage::from_pixels(1, 1, PixelFormat::Rgba8, vec![11, 11, 11, 255]).unwrap());
    db.connection().execute_batch("UPDATE Canvas SET CanvasDefaultColorTypeIndex=2,CanvasDefaultChannelOrder=17;UPDATE Layer SET OutputAttribute=3 WHERE LayerType=1").unwrap();
    let state = RenderState {
        omit_drafts: true,
        ..Default::default()
    };
    for (kind, attr, alpha) in [(1, 3, 255), (800, 3, 0), (513, 2, 0)] {
        db.connection()
            .execute(
                "UPDATE Layer SET LayerType=?1,OutputAttribute=?2 WHERE MainId=3",
                [kind, attr],
            )
            .unwrap();
        let result = clip
            .render_with_database_and_fonts(&db, 2, RenderOptions::default(), None, Some(&state))
            .unwrap();
        assert_eq!(at(&result.image, 0, 0)[3], alpha);
    }
}

#[test]
fn cache_report_distinguishes_original_pixels_from_derived_layer_images() {
    let (mut clip, db) =
        setup(RasterImage::from_pixels(1, 1, PixelFormat::Rgba8, vec![1, 2, 3, 255]).unwrap());
    let state = RenderState {
        allow_caches: true,
        omit_drafts: true,
        ..Default::default()
    };
    for (kind, cached) in [(1, 0), (0, 1)] {
        db.connection()
            .execute(
                "UPDATE Layer SET LayerType=?1, DrawToRenderOffscreenType=40 WHERE MainId=3",
                [kind],
            )
            .unwrap();
        let result = clip
            .render_with_database_and_fonts(&db, 2, RenderOptions::default(), None, Some(&state))
            .unwrap();
        assert_eq!(result.report.cached_object_layers, cached);
        assert_eq!(result.report.cached_text_objects, 0);
        assert_eq!(at(&result.image, 0, 0), [1, 2, 3, 255]);
    }
}

#[test]
fn sparse_leaf_preserves_offset_and_cropped_edge_pixels() {
    // The builder omits empty blocks on offset layers.
    let mut builder = RasterDocumentBuilder::new(521, 269, Limits::default()).unwrap();
    let mut options = RasterLayerOptions::new("sparse");
    options.offset = (520, 268);
    let ink = RasterImage::from_pixels(1, 1, PixelFormat::Rgba8, vec![2, 3, 4, 255]).unwrap();
    builder.add_layer(ink, options).unwrap();
    let (mut clip, db) = setup_builder(builder);
    let source = db.layer_raster_source(3).unwrap().unwrap();
    let (tile, (x, y)) = clip.decode_sparse_leaf(&db, &source).unwrap();
    assert_eq!((x, y), (512, 256));
    assert_eq!((tile.width(), tile.height()), (9, 13));
    assert_eq!(at(&tile, 8, 12), [2, 3, 4, 255]);
    let result = clip
        .render_with_database_and_fonts(
            &db,
            2,
            RenderOptions::default(),
            None,
            Some(&RenderState::default()),
        )
        .unwrap();
    assert_eq!(at(&result.image, 520, 268), [2, 3, 4, 255]);
    assert_eq!(at(&result.image, 8, 12)[3], 0);
}

#[test]
fn parallel_tiles_visit_each_edge_once_with_partial_alpha() {
    // A non-divisible grid exercises the final interleaved scheduling round.
    let (width, height) = (1541, 1027);
    let mut builder = RasterDocumentBuilder::new(width, height, Limits::default()).unwrap();
    let mut pixels = Vec::new();
    for y in 0..height {
        for x in 0..width {
            pixels.extend_from_slice(&[(x / 256) as u8, (y / 256) as u8, 37, 134]);
        }
    }
    let image =
        RasterImage::from_pixels(width, height, PixelFormat::Rgba8, pixels.clone()).unwrap();
    builder
        .add_layer(image, RasterLayerOptions::new("bands"))
        .unwrap();
    let (mut clip, db) = setup_builder(builder);
    let source = db.layer_raster_source(3).unwrap().unwrap();
    assert!(clip.decode_raster(&db, &source).unwrap().pixels() == pixels);
    let result = clip
        .render_with_database_and_fonts(
            &db,
            2,
            RenderOptions::default(),
            None,
            Some(&RenderState::default()),
        )
        .unwrap();
    assert!(result.image.pixels() == pixels);
}
