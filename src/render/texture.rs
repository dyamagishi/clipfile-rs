//! Material texture modifies backdrop RGB without changing coverage.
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

#[derive(Clone, Copy)]
pub(super) enum Placement {
    Aligned {
        origin: (i64, i64),
        size: (u32, u32),
        swap_axes: bool,
        reverse: (bool, bool),
        rotated: bool,
    },
    Oblique {
        // Rows of the inverse transform in source pixel-center coordinates.
        inverse: [[f64; 3]; 2],
        reduction: u32,
    },
}

// Map destination pixel centers into source space with eight fractional bits.
// The rotated material samples transparent pixels past its edges.
// Upright scaling extends the nearest source pixel instead.
fn taps(pos: u32, src: u32, dst: u32, rotated: bool) -> [(usize, u32); 2] {
    // Model the measured phase with a truncated fixed-point step and
    // rounded-up first center. Recomputing each ratio independently puts
    // later exact half pixels one bin too high at e.g. 150% enlargement.
    let span = u64::from(src) << 32;
    let step = span / u64::from(dst);
    let center = span.div_ceil(2 * u64::from(dst));
    // pos < dst, so the last center is still inside the source span.
    let fixed = ((step * u64::from(pos) + center) >> 24) as i64 - 128;
    fixed_taps(fixed, src, rotated)
}

fn fixed_taps(fixed: i64, src: u32, rotated: bool) -> [(usize, u32); 2] {
    let first = fixed >> 8;
    let weight = (fixed & 255) as u32;
    let tap = |v: i64, weight: u32| {
        let index = v.clamp(0, i64::from(src) - 1);
        (
            index as usize,
            if rotated && index != v { 0 } else { weight },
        )
    };
    [tap(first, 256 - weight), tap(first + 1, weight)]
}

fn pixel(image: &RasterImage, x: usize, y: usize) -> [u8; 4] {
    let i = (y * image.width() as usize + x) * 4;
    image.pixels()[i..i + 4].try_into().unwrap()
}

// Use the same straight-alpha reconstruction for bilinear sampling and
// successive 2x2 reductions. Each reduction truncates to bytes separately.
fn weighted(samples: impl Iterator<Item = ([u8; 4], u32)>, total: u32) -> [u8; 4] {
    let mut coverage = 0;
    let mut rgb = [0_u32; 3];
    for (p, w) in samples {
        let weight = w * u32::from(p[3]);
        coverage += weight;
        for (sum, v) in rgb.iter_mut().zip(p) {
            *sum += weight * u32::from(v);
        }
    }
    if coverage == 0 {
        return [0; 4];
    }
    let [r, g, b] = rgb.map(|v| (v / coverage) as u8);
    [r, g, b, (coverage / total) as u8]
}

fn reduced_pixel(image: &RasterImage, x: usize, y: usize, step: u32) -> [u8; 4] {
    if step == 1 {
        return pixel(image, x, y);
    }
    weighted(
        (0..4).map(|i| {
            (
                reduced_pixel(image, 2 * x + i % 2, 2 * y + i / 2, step / 2),
                1,
            )
        }),
        4,
    )
}

impl Placement {
    pub(super) fn sample(&self, image: &RasterImage, x: i64, y: i64) -> [u8; 4] {
        let (xs, ys, step) = match *self {
            Self::Aligned {
                origin,
                size: (w, h),
                swap_axes,
                reverse,
                rotated,
            } => {
                let (x, y) = (x - origin.0, y - origin.1);
                let (x, y) = if swap_axes { (y, x) } else { (x, y) };
                // A reversed pixel center lies one unit below its corner.
                let x = if reverse.0 { -1 - x } else { x };
                let y = if reverse.1 { -1 - y } else { y };
                if x < 0 || y < 0 || x >= i64::from(w) || y >= i64::from(h) {
                    return [0; 4];
                }
                if (w, h) == (image.width(), image.height()) {
                    return pixel(image, x as usize, y as usize);
                }
                (
                    taps(x as u32, image.width(), w, rotated),
                    taps(y as u32, image.height(), h, rotated),
                    1,
                )
            }
            Self::Oblique { inverse, reduction } => {
                let [u, v] = inverse
                    .map(|[a, b, c]| ((x as f64 * a + y as f64 * b + c) * 256.).floor() as i64);
                let (w, h) = (image.width() / reduction, image.height() / reduction);
                if u <= -256 || v <= -256 || u >= i64::from(w) * 256 || v >= i64::from(h) * 256 {
                    return [0; 4];
                }
                (fixed_taps(u, w, true), fixed_taps(v, h, true), reduction)
            }
        };
        weighted(
            ys.into_iter().flat_map(|(sy, wy)| {
                xs.into_iter()
                    .map(move |(sx, wx)| (reduced_pixel(image, sx, sy, step), wx * wy))
            }),
            65536,
        )
    }
}

pub(super) fn apply(
    target: &mut [u8],
    dimensions: (u32, u32),
    image: &RasterImage,
    offset: (i64, i64),
    effect: LayerTextureEffect,
    original: Option<Placement>,
) {
    // Even outside a moved quad the texture transfer sees transparent
    // source pixels, which are matted to white before computing the delta.
    let transfer = TextureTransfer::new(effect.reference_word_raw(), effect.strength_raw());
    if let Some(frame) = original {
        let width = dimensions.0 as usize;
        for (i, dst) in target.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            if dst[3] != 0 {
                let src = frame.sample(image, (i % width) as i64, (i / width) as i64);
                transfer.apply(dst, &src);
            }
        }
        return;
    }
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
            transfer.apply(destination, source);
        }
    }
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
    let transfer = TextureTransfer::new(effect.reference_word_raw(), effect.strength_raw());
    for y in top..bottom {
        for x in left..right {
            let src = (((y - offset.1) as u64 * u64::from(image.width()) + (x - offset.0) as u64)
                * 4) as usize;
            let dst = ((y as u64 * u64::from(dimensions.0) + x as u64) * 4) as usize;
            let pixel = &mut target[dst..dst + 4];
            if pixel[3] == 0 {
                continue;
            }
            let delta = transfer.adjustment(&image.pixels()[src..src + 4]);
            let mut color = [0_u8; 4];
            for c in 0..3 {
                color[c] = (i32::from(pixel[c]) + delta).clamp(0, 255) as u8;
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
    let transfer = TextureTransfer::new(effect.reference_word_raw(), effect.strength_raw());
    for y in top..bottom {
        for x in left..right {
            let src = (((y - offset.1) as u64 * u64::from(image.width()) + (x - offset.0) as u64)
                * 4) as usize;
            let dst = ((y as u64 * u64::from(dimensions.0) + x as u64) * 4) as usize;
            let pixel = &mut target[dst..dst + 4];
            if pixel[3] == 0 {
                continue;
            }
            let delta = transfer.adjustment(&image.pixels()[src..src + 4]);
            let mut color = [0_u8; 4];
            for c in 0..3 {
                color[c] = (i32::from(pixel[c]) + delta).clamp(0, 255) as u8;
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

struct TextureTransfer {
    reference: i32,
    gain: i32,
}

impl TextureTransfer {
    fn new(reference: u32, strength: u32) -> Self {
        // Callers admit only a calibrated strength in 1..=100.
        Self {
            reference: (u64::from(u32::MAX - reference) * 256 / u64::from(u32::MAX)) as i32,
            gain: ((strength * 256 + 50) / 100) as i32,
        }
    }

    fn apply(&self, destination: &mut [u8], source: &[u8]) {
        let delta = self.adjustment(source);
        for channel in &mut destination[..3] {
            *channel = (i32::from(*channel) + delta).clamp(0, 255) as u8;
        }
    }

    fn adjustment(&self, source: &[u8]) -> i32 {
        // Average before matting. CSP truncates the distance from white,
        // then scales the signed adjustment by an eight-bit fixed-point gain.
        let gray = source[..3].iter().map(|&v| i32::from(v)).sum::<i32>() / 3;
        let matte = 255 - (255 - gray) * i32::from(source[3]) / 255;
        // Negative changes round down, including fractions of a single step.
        ((self.reference - matte) * self.gain) >> 8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oblique_samples_include_partial_coverage_across_the_edge() {
        let image = RasterImage::from_pixels(
            4,
            4,
            crate::PixelFormat::Rgba8,
            [11, 27, 42, 255].repeat(16),
        )
        .unwrap();
        let frame = Placement::Oblique {
            inverse: [[0.8, 0.6, -0.25], [-0.6, 0.8, 0.5]],
            reduction: 2,
        };
        assert_eq!(frame.sample(&image, 0, 0), [11, 27, 42, 191]);
        assert_eq!(frame.sample(&image, 0, 1), [11, 27, 42, 179]);
        assert_eq!(frame.sample(&image, 3, 0), [0; 4]);
    }

    #[test]
    fn mip_levels_truncate_before_the_next_average() {
        let mut data = [50, 80, 90, 4].repeat(16);
        for index in [0, 1, 4, 2, 3, 6, 8, 9, 12, 10, 11, 14] {
            data[index * 4 + 3] = 5;
        }
        // A single 4x4 average gives 5. The first reduction yields
        // three blocks of 4 and one of 5, averaging down to 4.
        data[15 * 4 + 3] = 8;
        let image = RasterImage::from_pixels(4, 4, crate::PixelFormat::Rgba8, data).unwrap();
        assert_eq!(reduced_pixel(&image, 1, 1, 2), [50, 80, 90, 5]);
        assert_eq!(reduced_pixel(&image, 0, 0, 4), [50, 80, 90, 4]);
    }

    #[test]
    fn texture_samples_weight_color_by_coverage_and_truncate_alpha() {
        let image = RasterImage::from_pixels(
            2,
            2,
            crate::PixelFormat::Rgba8,
            vec![255, 0, 0, 255, 0, 255, 0, 0, 0, 0, 255, 128, 0, 255, 0, 0],
        )
        .unwrap();
        let placement = Placement::Aligned {
            origin: (-1, 2),
            size: (1, 1),
            swap_axes: false,
            reverse: (false, false),
            rotated: false,
        };
        // Transparent green cannot tint the red and blue samples.
        assert_eq!(placement.sample(&image, -1, 2), [169, 0, 85, 95]);
        assert_eq!(placement.sample(&image, 0, 2), [0; 4]);
        assert_eq!(taps(2, 4, 6, false), [(1, 214), (2, 42)]);
    }

    #[test]
    fn texture_reversals_map_pixel_centers_before_interpolation() {
        let pixels: Vec<u8> = (1..=6).flat_map(|v| [v, 0, 0, 255]).collect();
        let image = RasterImage::from_pixels(3, 2, crate::PixelFormat::Rgba8, pixels).unwrap();
        for (swap_axes, reverse, origin, expected) in [
            (false, (true, false), (3, 0), [3, 2, 1, 6, 5, 4]),
            (false, (false, true), (0, 2), [4, 5, 6, 1, 2, 3]),
            (true, (false, true), (2, 0), [4, 1, 5, 2, 6, 3]),
            (true, (true, false), (0, 3), [3, 6, 2, 5, 1, 4]),
            (true, (true, true), (2, 3), [6, 3, 5, 2, 4, 1]),
        ] {
            let p = Placement::Aligned {
                origin,
                size: (3, 2),
                swap_axes,
                reverse,
                rotated: swap_axes,
            };
            let stride = if swap_axes { 2 } else { 3 };
            for (i, v) in expected.into_iter().enumerate() {
                assert_eq!(
                    p.sample(&image, (i % stride) as i64, (i / stride) as i64),
                    [v, 0, 0, 255]
                );
            }
            assert_eq!(p.sample(&image, -1, 0), [0; 4]);
            assert_eq!(p.sample(&image, stride as i64, 0), [0; 4]);
        }
    }

    #[test]
    fn rotated_enlargement_uses_transparent_outside_samples() {
        let image =
            RasterImage::from_pixels(2, 2, crate::PixelFormat::Rgba8, [11, 42, 65, 255].repeat(4))
                .unwrap();
        let p = Placement::Aligned {
            origin: (4, 0),
            size: (4, 4),
            swap_axes: true,
            reverse: (false, true),
            rotated: true,
        };
        for y in 0..4 {
            for x in 0..4 {
                let edges = usize::from(x == 0 || x == 3) + usize::from(y == 0 || y == 3);
                assert_eq!(p.sample(&image, x, y), [11, 42, 65, [255, 191, 143][edges]]);
            }
        }
    }

    #[test]
    fn fractional_texture_steps_preserve_initial_and_later_half_pixel_phases() {
        assert_eq!(taps(1, 8, 12, false), [(0, 128), (1, 128)]);
        assert_eq!(taps(4, 8, 12, false), [(2, 129), (3, 127)]);
        assert_eq!(taps(2, 8, 10, false), [(1, 129), (2, 127)]);
        assert_eq!(taps(3, 8, 4, false), [(6, 128), (7, 128)]);
    }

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
        let full = TextureTransfer::new(1_523_935_759, 100);
        for (source, expected) in [([116, 0, 0, 255], 255), ([119, 0, 0, 255], 254)] {
            assert_eq!(128 + full.adjustment(&source), expected);
        }
        let transfer = TextureTransfer::new(1_523_935_759, 30);
        assert_eq!(transfer.gain, 77);
        let empty = transfer.adjustment(&[0, 0, 0, 0]);
        assert_eq!(empty, transfer.adjustment(&[255, 47, 129, 0]));
        assert_eq!(128 + empty, 100);
        // Average and then truncate the distance from white. Rounding
        // the matte to nearest instead makes the second pixel too bright.
        let partial = TextureTransfer {
            reference: 162,
            gain: 256,
        };
        assert_eq!(partial.adjustment(&[0, 0, 0, 128]), 35);
        assert_eq!(partial.adjustment(&[1, 1, 1, 128]), 34);
    }
}
