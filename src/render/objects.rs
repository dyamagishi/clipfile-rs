use std::io::{Read, Seek};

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
        for source in &self.vectors {
            let data = clip.read_vector(database, source, clip.limits())?;
            let stats = super::vector::draw_vector(&mut pixmap.as_mut(), &data, transform);
            if stats.skipped != 0 {
                return unsupported(Some(self.id), "vector layer contains unsupported strokes");
            }
        }
        if let Some(layer) = &self.text {
            let text = super::text::TextRenderer::new(dpi);
            let stats = text.draw_layer(clip, database, &mut pixmap, layer, offset, working)?;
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
