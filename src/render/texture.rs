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
    Nearest {
        reduction: u32,
        repeat: bool,
        origin: (i64, i64),
        size: (u32, u32),
    },
    Tiled {
        nearest: bool,
        mirror: bool,
        inverse: [[f64; 3]; 2],
        reduction: u32,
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
    let fixed = (sample_center(pos, src, dst) >> 24) as i64 - 128;
    fixed_taps(fixed, src, rotated)
}

fn sample_center(pos: u32, src: u32, dst: u32) -> u64 {
    let span = u64::from(src) << 32;
    let step = span / u64::from(dst);
    let center = span.div_ceil(2 * u64::from(dst));
    // pos < dst, so the last center is still inside the source span.
    step * u64::from(pos) + center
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
fn weighted(
    samples: impl Iterator<Item = ([u8; 4], u32)>,
    total: u32,
    round_opaque: bool,
) -> [u8; 4] {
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
    // Opaque transformed color samples round to the nearest byte.
    // Retain truncation for transparent edges and intermediate mip levels.
    let bias = if round_opaque && coverage == 255 * total {
        coverage / 2
    } else {
        0
    };
    let [r, g, b] = rgb.map(|v| ((v + bias) / coverage) as u8);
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
        false,
    )
}

impl Placement {
    /// Build the requested reduced tile once from the original pixels.
    /// Repeated sampling otherwise recomputes up to 64 taps per texel.
    pub(super) fn prepare_tile(
        &mut self,
        source: RasterImage,
        working: &mut super::WorkingSet,
    ) -> Result<RasterImage> {
        let (Self::Tiled { reduction, .. } | Self::Nearest { reduction, .. }) = self else {
            return Ok(source);
        };
        let step = *reduction;
        if step == 1 {
            return Ok(source);
        }
        let (w, h) = (source.width() / step, source.height() / step);
        let mut pixels = working.canvas(w, h)?;
        for (i, p) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            *p = reduced_pixel(&source, i % w as usize, i / w as usize, step);
        }
        working.release(source.pixels().len() as u64);
        *reduction = 1;
        RasterImage::from_pixels(w, h, crate::PixelFormat::Rgba8, pixels)
    }

    pub(super) fn sample(&self, image: &RasterImage, x: i64, y: i64) -> [u8; 4] {
        let (xs, ys, step) = match *self {
            Self::Nearest {
                reduction,
                repeat,
                origin,
                size: (w, h),
            } => {
                // The rasterizer rounds the transformed tile once. Repeating
                // the fractional source extent accumulates a phase error.
                let (x, y) = (x - origin.0, y - origin.1);
                let (x, y) = if repeat {
                    (x.rem_euclid(i64::from(w)), y.rem_euclid(i64::from(h)))
                } else {
                    (x, y)
                };
                if x < 0 || y < 0 || x >= i64::from(w) || y >= i64::from(h) {
                    return [0; 4];
                }
                let index =
                    |p: i64, src: u32, dst: u32| (sample_center(p as u32, src, dst) >> 32) as usize;
                return reduced_pixel(
                    image,
                    index(x, image.width() / reduction, w),
                    index(y, image.height() / reduction, h),
                    reduction,
                );
            }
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
            Self::Tiled {
                inverse,
                reduction,
                nearest,
                mirror,
            } => {
                let [u, v] = inverse
                    .map(|[a, b, c]| ((x as f64 * a + y as f64 * b + c) * 256.).floor() as i64);
                let (w, h) = (image.width() / reduction, image.height() / reduction);
                // Enlarged, upright bilinear tiles reflect around the end
                // texel on the reversed run. Rotated sampling and nearest
                // sampling use the boundary between texels instead.
                let reflected_center = !nearest
                    && inverse[0][1] == 0.
                    && inverse[1][0] == 0.
                    && (0.0..1.0).contains(&inverse[0][0])
                    && (0.0..1.0).contains(&inverse[1][1]);
                let wrap = |i: i64, n: u32| {
                    let n = i64::from(n);
                    let pos = i.rem_euclid(n);
                    if mirror && i.div_euclid(n) % 2 != 0 {
                        (n - 1 - pos + i64::from(reflected_center)).min(n - 1) as usize
                    } else {
                        pos as usize
                    }
                };
                if nearest {
                    let index = |coord: i64, n: u32| {
                        let i = (coord + 128) >> 8;
                        // Rotated mirrored tiles count negative samples
                        // from the previous tile before reflecting. This
                        // phase shift also applies on even negative runs.
                        let shift = mirror && inverse[0][1] != 0. && i < 0;
                        wrap(i - i64::from(shift), n)
                    };
                    return reduced_pixel(image, index(u, w), index(v, h), reduction);
                }
                // In a rotated enlargement, negative runs count
                // from the preceding texel, including on even repeats.
                // Move both interpolation taps together across seams.
                let half_turn = mirror
                    && inverse[0][1] == 0.
                    && inverse[1][0] == 0.
                    && inverse[0][0] < 0.
                    && inverse[1][1] < 0.
                    && inverse[0][0] > -1.
                    && inverse[1][1] > -1.;
                let oblique = mirror && inverse[0][1] != 0. && reduction == 1;
                let phase = |v: i64| {
                    if (half_turn || oblique) && v < -128 {
                        v - 256
                    } else {
                        v
                    }
                };
                let (u, v) = (phase(u), phase(v));
                let periodic = |v: i64, size: u32| {
                    let index = v >> 8;
                    let weight = (v & 255) as u32;
                    [
                        (wrap(index, size), 256 - weight),
                        (wrap(index + 1, size), weight),
                    ]
                };
                if reduction == 1 && (u | v) & 255 == 0 {
                    return pixel(image, wrap(u >> 8, w), wrap(v >> 8, h));
                }
                (periodic(u, w), periodic(v, h), reduction)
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
        // Only genuinely oblique sampling rounds opaque color.
        let round = matches!(self, Self::Oblique { inverse, .. } if inverse[0][0] != 0. && inverse[0][1] != 0.);
        if step == 1 {
            let [(x0, u), (x1, v)] = xs;
            let [(y0, a), (y1, b)] = ys;
            let samples = [
                (pixel(image, x0, y0), u * a),
                (pixel(image, x1, y0), v * a),
                (pixel(image, x0, y1), u * b),
                (pixel(image, x1, y1), v * b),
            ];
            if (u + v) == 256 && (a + b) == 256 && samples.iter().all(|(p, _)| p[3] == 255) {
                // Full coverage cancels the common alpha factor. The remaining
                // weights sum to 2^16, including at clamped image boundaries.
                let mut out = [255; 4];
                for c in 0..3 {
                    let sum: u32 = samples.iter().map(|(p, w)| u32::from(p[c]) * w).sum();
                    out[c] = ((sum + if round { 32768 } else { 0 }) >> 16) as u8;
                }
                return out;
            }
            return weighted(samples.into_iter(), 65536, round);
        }
        weighted(
            ys.into_iter().flat_map(|(sy, wy)| {
                xs.into_iter()
                    .map(move |(sx, wx)| (reduced_pixel(image, sx, sy, step), wx * wy))
            }),
            65536,
            round,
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
    fn tiled_material_wraps_both_sides_of_a_fractional_seam() {
        let image = RasterImage::from_pixels(
            2,
            1,
            crate::PixelFormat::Rgba8,
            vec![0, 0, 0, 255, 200, 200, 200, 255],
        )
        .unwrap();
        let snapped = Placement::Nearest {
            reduction: 1,
            origin: (-1, 2),
            size: (3, 1),
            repeat: true,
        };
        for x in [-7, -1, 5] {
            assert_eq!(snapped.sample(&image, x, 0)[0], 0);
            assert_eq!(snapped.sample(&image, x + 1, 1)[0], 200);
            assert_eq!(snapped.sample(&image, x + 2, 3)[0], 200);
        }
        let tile = Placement::Tiled {
            mirror: false,
            nearest: false,
            inverse: [[1., 0., -0.25], [0., 1., 0.]],
            reduction: 1,
        };
        for x in [-2, 0, 2] {
            assert_eq!(tile.sample(&image, x, -1), [50, 50, 50, 255]);
            assert_eq!(tile.sample(&image, x + 1, 2), [150, 150, 150, 255]);
        }
    }

    #[test]
    fn nearest_lookup_accumulates_the_truncated_step() {
        assert_eq!(
            [0, 1, 2, 3, 4, 5].map(|i| super::sample_center(i, 4, 6) >> 32),
            [0, 1, 1, 2, 2, 3]
        );
    }

    #[test]
    fn reflected_tiles_share_edge_samples_on_both_sides_of_the_origin() {
        let image = RasterImage::from_pixels(
            2,
            2,
            crate::PixelFormat::Rgba8,
            [10, 30, 50, 70]
                .into_iter()
                .flat_map(|v| [v, v, v, 255])
                .collect::<Vec<u8>>(),
        )
        .unwrap();
        // The oblique mirror uses the terminal texel on a negative
        // reversed run. The positive reversed run shares the edge.
        let oblique = Placement::Tiled {
            nearest: true,
            mirror: true,
            reduction: 1,
            inverse: [[1., -0.5, 0.], [0.5, 1., 0.]],
        };
        assert_eq!(oblique.sample(&image, 0, -1)[0], 70);
        assert_eq!(oblique.sample(&image, 0, 2)[0], 70);
        assert_eq!(oblique.sample(&image, 0, -3)[0], 30);
        for nearest in [false, true] {
            let tile = Placement::Tiled {
                nearest,
                mirror: true,
                inverse: [[1., 0., 0.], [0., 1., 0.]],
                reduction: 1,
            };
            assert_eq!(
                [-2, -1, 0, 1, 2, 3].map(|x| tile.sample(&image, x, -1)[0]),
                [30, 10, 10, 30, 30, 10]
            );
            assert_eq!(tile.sample(&image, -2, 2)[0], 70);
        }
        let tile = Placement::Tiled {
            nearest: false,
            mirror: true,
            inverse: [[1., 0., -0.5], [0., 1., 0.]],
            reduction: 1,
        };
        assert_eq!(
            [0, 1, 2].map(|x| tile.sample(&image, x, 0)[0]),
            [10, 20, 30]
        );
    }

    #[test]
    fn enlarged_mirror_keeps_the_forward_phase_and_reverses_at_the_last_texel() {
        let image = crate::RasterImage::from_pixels(
            3,
            1,
            crate::PixelFormat::Rgba8,
            [10, 20, 30]
                .into_iter()
                .flat_map(|v| [v, v, v, 255])
                .collect::<Vec<_>>(),
        )
        .unwrap();
        let tile = Placement::Tiled {
            nearest: false,
            mirror: true,
            inverse: [[0.5, 0., 0.], [0., 0.5, 0.]],
            reduction: 1,
        };
        assert_eq!(
            [0, 2, 4, 6, 8, 10, -2].map(|x| tile.sample(&image, x, 0)[0]),
            [10, 20, 30, 30, 30, 20, 20]
        );
    }

    #[test]
    fn half_turn_mirror_counts_backwards_before_interpolation() {
        let image = crate::RasterImage::from_pixels(
            3,
            1,
            crate::PixelFormat::Rgba8,
            [10, 20, 30]
                .into_iter()
                .flat_map(|v| [v, v, v, 255])
                .collect::<Vec<_>>(),
        )
        .unwrap();
        let tile = Placement::Tiled {
            nearest: false,
            mirror: true,
            reduction: 1,
            inverse: [[-0.5, 0., 0.], [0., -0.5, 0.]],
        };
        assert_eq!(
            [-2, 0, 2, 3, 4, 6, 8].map(|x| tile.sample(&image, x, 0)[0]),
            [20, 10, 20, 25, 30, 30, 20]
        );
    }

    #[test]
    fn opaque_oblique_samples_round_rgb_after_weighting() {
        let image = RasterImage::from_pixels(
            2,
            1,
            crate::PixelFormat::Rgba8,
            vec![20, 0, 17, 255, 21, 255, 19, 255],
        )
        .unwrap();
        let frame = Placement::Oblique {
            inverse: [[0.8, 0.6, 0.5], [-0.6, 0.8, 0.]],
            reduction: 1,
        };
        assert_eq!(frame.sample(&image, 0, 0), [21, 128, 18, 255]);
        let quarter_turn = Placement::Oblique {
            inverse: [[0., -0.75, 0.5], [0.75, 0., 0.]],
            reduction: 1,
        };
        assert_eq!(quarter_turn.sample(&image, 0, 0), [20, 127, 18, 255]);
        let reduction = Placement::Oblique {
            inverse: [[1.25, 0., 0.5], [0., 1.25, 0.]],
            reduction: 1,
        };
        assert_eq!(reduction.sample(&image, 0, 0), [20, 127, 18, 255]);
    }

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
