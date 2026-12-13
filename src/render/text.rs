#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn reads_percent_line_spacing_and_converts_utf16_style_runs() {
        let mut spacing = [0; 34];
        spacing[..4].copy_from_slice(&1_u32.to_le_bytes());
        spacing[12..16].copy_from_slice(&18_u32.to_le_bytes());
        spacing[16..18].copy_from_slice(&1_u16.to_le_bytes());
        spacing[26..34].copy_from_slice(&130.0_f64.to_le_bytes());
        spacing[8..12].copy_from_slice(&3_u32.to_le_bytes());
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
    fn resolves_object_cache_placement_without_font_parameters() {
        let mut bytes = Vec::new();
        let bounds = [-3_i32, 8, 9, 24].map(i32::to_le_bytes).concat();
        for (id, payload) in [(42_u32, bounds.as_slice()), (50, &7_u32.to_le_bytes())] {
            bytes.extend(id.to_le_bytes());
            bytes.extend((payload.len() as u32).to_le_bytes());
            bytes.extend(payload);
        }
        let cache = cached_text_placement(&bytes, (4, -2)).unwrap();
        assert_eq!(cache.offscreen_id, 7);
        assert_eq!(cache.origin, (1, 6));
        assert_eq!(cache.dimensions, (12, 16));
        bytes.extend_from_within(bytes.len() - 12..);
        assert!(cached_text_placement(&bytes, (0, 0)).is_none());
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
        let cache = cached_text_placement(&bytes, (0, 0)).unwrap();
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
        let cache = cached_text_placement(&bytes, (0, 0)).unwrap();
        assert_eq!(cache.origin, (95, 210));
        assert_eq!(cache.dimensions, (30, 20));
    }
}
use std::{
    cell::OnceCell,
    io::{Read, Seek},
    str,
};

use tiny_skia::{ColorU8, IntSize, Pixmap, PixmapPaint, Transform};

use super::WorkingSet;
use super::text_glyphs::{self, TextAlignment, TextGlyphLayout};
use crate::{ClipFile, Database, Error, Result, TextLayerData};

pub(super) struct TextRenderer {
    dpi: f64,
    fonts: OnceCell<fontdb::Database>,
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
            fonts: OnceCell::new(),
        }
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
        let mut stats = TextStats::default();
        for object in layer
            .objects()
            .iter()
            .filter(|object| !object.text().trim().is_empty())
        {
            if let Some(cache) = cached_text_placement(object.attributes(), offset) {
                match clip.decode_text_object_cache(
                    database,
                    layer.layer_id(),
                    cache.offscreen_id,
                    cache.dimensions,
                    working.limit - working.current,
                ) {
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
            let Some(style) = decode_style(object.attributes(), object.text(), self.dpi, offset)
            else {
                stats.skipped += 1;
                continue;
            };
            let fonts = self.fonts.get_or_init(|| {
                let mut fonts = fontdb::Database::new();
                fonts.load_system_fonts();
                fonts
            });
            let layout = TextGlyphLayout {
                text: object.text(),
                font: style.font,
                postscript: style.postscript,
                bounds: style.bounds,
                font_size: style.font_size,
                vertical: style.vertical,
                color: style.color,
                opacity: 1.0,
                alignment: style.alignment,
                line_spacing_runs: &style.line_spacing_runs,
                size_runs: &style.size_runs,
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

fn cached_text_placement(mut bytes: &[u8], offset: (i64, i64)) -> Option<TextCachePlacement> {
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
        let left = left.checked_sub(pad_left)?;
        let top = top.checked_sub(pad_top)?;
        let width = u32::try_from(right.checked_sub(left)?).ok()?;
        let height = u32::try_from(bottom.checked_sub(top)?).ok()?;
        ((left, width), (top, height))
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

struct TextStyle<'a> {
    font: &'a str,
    postscript: Option<&'a str>,
    font_size: f32,
    vertical: bool,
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
    let mut vertical = false;
    let mut color = [0; 3];
    let mut alignment = TextAlignment::Start;
    let mut spacing = &[][..];
    let mut runs = &[][..];
    let mut font_names = &[][..];
    while !bytes.is_empty() {
        let (tag, payload) = next_parameter(&mut bytes)?;
        match tag {
            11 => runs = payload,
            12 => alignment = read_alignment(payload),
            13 => spacing = payload,
            31 => font = str::from_utf8(payload).ok(),
            32 => size = u32_at(payload, 0),
            33 => vertical = u32_at(payload, 0)? & 16 != 0,
            34 => {
                color = [
                    u32_at(payload, 0)?,
                    u32_at(payload, 4)?,
                    u32_at(payload, 8)?,
                ]
                .map(|value| (value >> 24) as u8)
            }
            42 => bounds = Some(text_bounds(payload, offset)?.map(|coordinate| coordinate as f32)),
            57 => font_names = payload,
            64 if upright_quad_padding(payload).is_none() => return None,
            _ => {}
        }
    }
    let bounds = bounds?;
    if bounds[2] <= bounds[0] || bounds[3] <= bounds[1] {
        return None;
    }
    let font_size = (f64::from(size?) * dpi / 7_200.0) as f32;
    if !valid_font_size(font_size) {
        return None;
    }
    let font = font?;
    Some(TextStyle {
        font,
        postscript: postscript_name(font_names, font),
        font_size,
        vertical,
        color,
        bounds,
        // In the observed legacy vertical records, paragraph alignment does not
        // shift short columns along the reading axis.
        alignment: if vertical {
            TextAlignment::Start
        } else {
            alignment
        },
        line_spacing_runs: read_line_spacing_runs(spacing, text, font_size),
        size_runs: read_size_runs(runs, text, font_size),
    })
}

fn postscript_name<'a>(bytes: &'a [u8], font: &str) -> Option<&'a str> {
    let count = u16::from_le_bytes(bytes.get(..2)?.try_into().ok()?);
    let mut names = bytes.get(2..)?;
    let mut next_name = || {
        let len = u16::from_le_bytes(names.get(..2)?.try_into().ok()?);
        let (name, rest) = names.get(2..)?.split_at_checked(usize::from(len))?;
        names = rest;
        str::from_utf8(name).ok()
    };
    for _ in 0..count {
        let display = next_name()?;
        let postscript = next_name()?;
        if display == font && !postscript.is_empty() {
            return Some(postscript);
        }
    }
    None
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
    text_ranges(
        records(payload, 12).filter_map(|record| {
            let (start, end) = run_bounds(record)?;
            let mode = u16::from_le_bytes(record.get(12..14)?.try_into().ok()?);
            let percent = f64_at(record, 22)?;
            (mode == 1 && (1.0..=1000.0).contains(&percent)).then_some((
                start,
                end,
                font_size * (percent as f32 / 100.0 - 1.0),
            ))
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

fn text_ranges(
    ranges: impl Iterator<Item = (u32, u32, f32)>,
    text: &str,
) -> Vec<(usize, usize, f32)> {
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
