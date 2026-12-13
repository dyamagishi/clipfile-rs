//! Finite-calibrated material texture over opaque or transparent backdrops.
use super::unsupported;
use crate::{LayerTextureEffect, RasterImage, Result};

pub(super) fn validate_monochrome_cache(image: &RasterImage, layer_id: i64) -> Result<()> {
    // Default material monochrome reduction is baked before texture evaluation.
    // The qualified cache has binary alpha and visible black/white pixels.
    // Metadata-only edits can leave an unreduced cache: never threshold that
    // stale cache here or accept it as a saved monochrome result.
    if !image.pixels().as_chunks::<4>().0.iter().all(|pixel| {
        pixel[3] == 0
            || pixel[3] == 255 && (pixel[..3] == [0, 0, 0] || pixel[..3] == [255, 255, 255])
    }) {
        return unsupported(
            Some(layer_id),
            "Layer.UsePreviewColorType texture requires a saved binary monochrome cache",
        );
    }
    Ok(())
}

pub(super) fn apply(
    target: &mut [u8],
    dimensions: (u32, u32),
    image: &RasterImage,
    offset: (i64, i64),
    effect: LayerTextureEffect,
    layer_id: i64,
) -> Result<()> {
    let left = offset.0.max(0);
    let top = offset.1.max(0);
    let right = offset
        .0
        .saturating_add(i64::from(image.width()))
        .min(i64::from(dimensions.0));
    let bottom = offset
        .1
        .saturating_add(i64::from(image.height()))
        .min(i64::from(dimensions.1));
    let reference = 256.0 * (1.0 - f64::from(effect.reference_word_raw()) / f64::from(u32::MAX));
    let strength = f64::from(effect.strength_raw()) / 100.0;
    for y in top..bottom {
        for x in left..right {
            let source_index = (((y - offset.1) as u64 * u64::from(image.width())
                + (x - offset.0) as u64)
                * 4) as usize;
            let destination_index = ((y as u64 * u64::from(dimensions.0) + x as u64) * 4) as usize;
            let source = &image.pixels()[source_index..source_index + 4];
            let destination = &mut target[destination_index..destination_index + 4];
            if destination[3] == 0 {
                continue;
            }
            if destination[3] != 255 {
                return unsupported(
                    Some(layer_id),
                    "texture over partial backdrop alpha is not calibrated",
                );
            }
            let delta = adjustment(source, reference, strength);
            for channel in &mut destination[..3] {
                *channel = (f64::from(*channel) + delta).floor().clamp(0.0, 255.0) as u8;
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn apply_context(
    target: &mut [u8],
    dimensions: (u32, u32),
    image: &RasterImage,
    offset: (i64, i64),
    effect: LayerTextureEffect,
    opacity: u32,
    mask: Option<&super::Mask>,
    mode: i64,
) {
    let left = offset.0.max(0);
    let top = offset.1.max(0);
    let right = offset
        .0
        .saturating_add(i64::from(image.width()))
        .min(i64::from(dimensions.0));
    let bottom = offset
        .1
        .saturating_add(i64::from(image.height()))
        .min(i64::from(dimensions.1));
    let reference = 256.0 * (1.0 - f64::from(effect.reference_word_raw()) / f64::from(u32::MAX));
    let strength = f64::from(effect.strength_raw()) / 100.0;
    for y in top..bottom {
        for x in left..right {
            let src = (((y - offset.1) as u64 * u64::from(image.width()) + (x - offset.0) as u64)
                * 4) as usize;
            let dst = ((y as u64 * u64::from(dimensions.0) + x as u64) * 4) as usize;
            let pixel = &mut target[dst..dst + 4];
            if pixel[3] == 0 {
                continue;
            }
            let delta = adjustment(&image.pixels()[src..src + 4], reference, strength);
            let mut color = [0_u8; 4];
            for c in 0..3 {
                color[c] = (f64::from(pixel[c]) + delta).floor().clamp(0.0, 255.0) as u8;
            }
            color[3] = super::scaled_alpha(255, opacity);
            if let Some(mask) = mask {
                color[3] = (u32::from(color[3]) * u32::from(mask.value(x, y)) / 255) as u8;
            }
            super::apply_blend(mode, pixel, color, true);
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn apply_colored_context(
    target: &mut [u8],
    dimensions: (u32, u32),
    image: &RasterImage,
    offset: (i64, i64),
    effect: LayerTextureEffect,
    opacity: u32,
    mask: Option<&super::Mask>,
    mode: i64,
    effect_color: crate::LayerColorEffect,
) {
    let left = offset.0.max(0);
    let top = offset.1.max(0);
    let right = offset
        .0
        .saturating_add(i64::from(image.width()))
        .min(i64::from(dimensions.0));
    let bottom = offset
        .1
        .saturating_add(i64::from(image.height()))
        .min(i64::from(dimensions.1));
    let reference = 256.0 * (1.0 - f64::from(effect.reference_word_raw()) / f64::from(u32::MAX));
    let strength = f64::from(effect.strength_raw()) / 100.0;
    for y in top..bottom {
        for x in left..right {
            let src = (((y - offset.1) as u64 * u64::from(image.width()) + (x - offset.0) as u64)
                * 4) as usize;
            let dst = ((y as u64 * u64::from(dimensions.0) + x as u64) * 4) as usize;
            let pixel = &mut target[dst..dst + 4];
            if pixel[3] == 0 {
                continue;
            }
            let delta = adjustment(&image.pixels()[src..src + 4], reference, strength);
            let mut color = [0_u8; 4];
            for c in 0..3 {
                color[c] = (f64::from(pixel[c]) + delta).floor().clamp(0.0, 255.0) as u8;
            }
            let mapped = effect_color.map_rgb([color[0], color[1], color[2]]);
            color[..3].copy_from_slice(&mapped);
            color[3] = super::scaled_alpha(255, opacity);
            if let Some(mask) = mask {
                color[3] = (u32::from(color[3]) * u32::from(mask.value(x, y)) / 255) as u8;
            }
            super::apply_blend(mode, pixel, color, true);
        }
    }
}

fn adjustment(source: &[u8], reference: f64, strength: f64) -> f64 {
    let gray = source[..3].iter().map(|&v| u32::from(v)).sum::<u32>() / 3;
    let alpha = u32::from(source[3]);
    // A transparent source still darkens the backdrop within the material
    // extent. Its hidden RGB never contributes. These Q8/rounding stages are
    // a finite empirical model; alternate stages also fit the max1 matrix.
    let matte = (gray * alpha + 256 * (255 - alpha) + 127) / 255;
    strength * (reference - f64::from(matte))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monochrome_texture_rejects_unreduced_or_soft_cache() {
        let image =
            |pixel| RasterImage::from_pixels(1, 1, crate::PixelFormat::Rgba8, pixel).unwrap();
        for pixel in [vec![0, 0, 0, 255], vec![255; 4], vec![7, 83, 219, 0]] {
            assert!(validate_monochrome_cache(&image(pixel), 1).is_ok());
        }
        for pixel in [
            vec![127, 127, 127, 255],
            vec![0, 0, 0, 254],
            vec![0, 1, 0, 255],
        ] {
            assert!(validate_monochrome_cache(&image(pixel), 1).is_err());
        }
    }

    #[test]
    fn native_texture_quantization_boundaries_and_transparent_source() {
        // Anonymous RGB8 material/paper observations: strength100 and128gray
        // paper. Continuous RGB averaging incorrectly produces253 and252.
        let reference = 256.0 * (1.0 - 1_523_935_759.0 / f64::from(u32::MAX));
        for (source, expected) in [([116, 0, 0, 255], 255.0), ([119, 0, 0, 255], 254.0)] {
            assert_eq!(
                (128.0 + adjustment(&source, reference, 1.0)).floor(),
                expected
            );
        }
        let empty = adjustment(&[0, 0, 0, 0], reference, 0.3);
        assert_eq!(empty, adjustment(&[255, 47, 129, 0], reference, 0.3));
        assert_eq!((128.0 + empty).floor(), 100.0);
    }
}
