//! Finite-matrix calibration of standard watercolor on saved RGBA8 raster caches.
//! Word conversions and boundary quantization are empirical; this does not
//! establish equivalence for other layer contexts or native pixel formats.
use crate::{Error, LayerWaterEdgeEffect, PixelFormat, RasterImage, Result};

pub(super) struct Plan {
    left: usize,
    top: usize,
    width: usize,
    height: usize,
    domain: (usize, usize),
    blur_domain: (usize, usize),
    query_bounds: Option<(i64, i64, i64, i64)>,
    radius: usize,
    effect: LayerWaterEdgeEffect,
    bytes: u64,
}

impl Plan {
    fn query_contains(&self, x: usize, y: usize) -> bool {
        self.query_bounds.is_none_or(|(left, top, right, bottom)| {
            (x as i64) >= left && (x as i64) < right && (y as i64) >= top && (y as i64) < bottom
        })
    }
    pub(super) const fn working_bytes(&self) -> u64 {
        self.bytes
    }
}

pub(super) fn prepare(image: &RasterImage, effect: LayerWaterEdgeEffect) -> Result<Plan> {
    prepare_internal(image, effect, None)
}

/// Native masked standard water bounds neighborhood queries by the canvas,
/// while the separable blur still uses the decoded cache's tile frame.
pub(super) fn prepare_for_canvas(
    image: &RasterImage,
    effect: LayerWaterEdgeEffect,
    origin: (i64, i64),
    dimensions: (u32, u32),
) -> Result<Plan> {
    let bounds = (
        origin.0.checked_neg().ok_or(Error::OffsetOverflow)?,
        origin.1.checked_neg().ok_or(Error::OffsetOverflow)?,
        i64::from(dimensions.0)
            .checked_sub(origin.0)
            .ok_or(Error::OffsetOverflow)?,
        i64::from(dimensions.1)
            .checked_sub(origin.1)
            .ok_or(Error::OffsetOverflow)?,
    );
    prepare_internal(image, effect, Some(bounds))
}

fn prepare_internal(
    image: &RasterImage,
    effect: LayerWaterEdgeEffect,
    query_bounds: Option<(i64, i64, i64, i64)>,
) -> Result<Plan> {
    let (width, height) = (image.width() as usize, image.height() as usize);
    let domain = (
        width
            .div_ceil(256)
            .checked_mul(256)
            .ok_or(Error::OffsetOverflow)?,
        height
            .div_ceil(256)
            .checked_mul(256)
            .ok_or(Error::OffsetOverflow)?,
    );
    let (mut left, mut top, mut right, mut bottom) = (width, height, 0, 0);
    for (i, pixel) in image.pixels().as_chunks::<4>().0.iter().enumerate() {
        if pixel[3] != 0 {
            left = left.min(i % width);
            top = top.min(i / width);
            right = right.max(i % width + 1);
            bottom = bottom.max(i / width + 1);
        }
    }
    let radius = effect.range().ceil() as usize;
    let margin = radius + effect.blur_width().ceil() as usize + 2;
    if right == 0 {
        // A transparent cache needs no filtering, but still returns an image.
        (left, top, right, bottom) = (0, 0, 1, 1);
    } else {
        left = left.saturating_sub(margin);
        top = top.saturating_sub(margin);
        right = (right + margin).min(domain.0);
        bottom = (bottom + margin).min(domain.1);
    }
    let (width, height) = (right - left, bottom - top);
    let elements = width.checked_mul(height).ok_or(Error::OffsetOverflow)?;
    // Source/output RGBA, horizontal maximum, u16 distance, and two RGBA
    // filter buffers. Charge these together before any work allocation.
    let bytes = elements
        .checked_mul(15)
        .and_then(|v| v.checked_add(21 * 8))
        .ok_or(Error::OffsetOverflow)? as u64;
    Ok(Plan {
        left,
        top,
        width,
        height,
        domain,
        blur_domain: if query_bounds.is_none() {
            (image.width() as usize, image.height() as usize)
        } else {
            domain
        },
        query_bounds,
        radius,
        effect,
        bytes,
    })
}

fn source_word(alpha: u8) -> u32 {
    // Source and neighborhood use the same packed weight. The low bit
    // survives even when adjacent alphas map to the same output byte.
    u32::from(alpha / 2) * 258 + u32::from(alpha % 2)
}

fn output_alpha(word: u32) -> u8 {
    (word.saturating_sub(1) / 128).min(255) as u8
}

fn mix_filtered(pixel: &mut [u8], filtered: [u8; 4]) {
    let source = source_word(pixel[3]);
    let ring = (u32::from(filtered[3]) * 257).div_ceil(2);
    // The color blend retains one unit of source weight even
    // over a clear pixel. Coverage still uses the actual sum.
    let color_weight = source.max(1);
    let denominator = color_weight + ring;
    for channel in 0..3 {
        let numerator =
            color_weight * u32::from(pixel[channel]) + ring * u32::from(filtered[channel]);
        pixel[channel] = ((numerator * 2 + denominator) / (2 * denominator)) as u8;
    }
    pixel[3] = output_alpha(source + ring);
}

fn bayer(x: i64, y: i64) -> u32 {
    let (x, y) = (x.rem_euclid(16) as u32, y.rem_euclid(16) as u32);
    let mut rank = 0;
    for bit in 0..4 {
        let digit = match ((x >> bit) & 1, (y >> bit) & 1) {
            (0, 0) => 0,
            (1, 0) => 2,
            (0, 1) => 3,
            _ => 1,
        };
        rank = rank * 4 + digit;
    }
    rank
}

fn boundary(pixel: &[u8], brightness: f64, channel: usize) -> f64 {
    let high = *pixel[..3].iter().max().unwrap();
    if high == 0 {
        -2.0 * brightness
    } else {
        f64::from(pixel[channel]) * (f64::from(high) - 2.0 * brightness) / f64::from(high)
    }
}

/// RGBA8 separable filtering: retain unquantized alpha for unpremultiplication,
/// then floor both alpha and color at each pass. Unmasked blur excludes
/// taps beyond the decoded image. Masked blur uses the allocated tile frame.
fn filter_pixel(
    pixels: &[u8],
    plan: &Plan,
    x: usize,
    y: usize,
    horizontal: bool,
    taps: &[u64],
) -> [u8; 4] {
    let radius = (taps.len() / 2) as i64;
    let (mut divisor, mut alpha, mut premultiplied) = (0_u64, 0_u64, [0_u64; 3]);
    for (j, &tap) in taps.iter().enumerate() {
        let delta = j as i64 - radius;
        let sx = x as i64 + if horizontal { delta } else { 0 };
        let sy = y as i64 + if horizontal { 0 } else { delta };
        let gx = plan.left as i64 + sx;
        let gy = plan.top as i64 + sy;
        if gx < 0 || gy < 0 || gx >= plan.blur_domain.0 as i64 || gy >= plan.blur_domain.1 as i64 {
            continue;
        }
        divisor += tap;
        if sx < 0 || sy < 0 || sx >= plan.width as i64 || sy >= plan.height as i64 {
            continue;
        }
        let pixel = &pixels[(sy as usize * plan.width + sx as usize) * 4..][..4];
        let weight = tap * u64::from(pixel[3]);
        alpha += weight;
        for channel in 0..3 {
            premultiplied[channel] += weight * u64::from(pixel[channel]);
        }
    }
    if alpha == 0 || divisor == 0 {
        return [0; 4];
    }
    [
        (premultiplied[0] / alpha) as u8,
        (premultiplied[1] / alpha) as u8,
        (premultiplied[2] / alpha) as u8,
        (alpha / divisor) as u8,
    ]
}

pub(super) fn apply(
    image: &RasterImage,
    plan: Plan,
    origin: (i64, i64),
) -> Result<(RasterImage, (i64, i64))> {
    let (w, h) = (plan.width, plan.height);
    let mut output = vec![0_u8; w * h * 4];
    let mut maximum = vec![0_u8; w * h];
    let cap = (plan.radius + 2) as u16;
    let mut distance = vec![cap; w * h];
    for y in 0..h {
        for x in 0..w {
            let (sx, sy) = (plan.left + x, plan.top + y);
            if sx < image.width() as usize && sy < image.height() as usize {
                let at = (sy * image.width() as usize + sx) * 4;
                output[(y * w + x) * 4..][..4].copy_from_slice(&image.pixels()[at..at + 4]);
            }
            // The native exclusive column window omits the final physical
            // row from both zero-distance queries and maximum-alpha queries.
            if sy != plan.domain.1 - 1
                && plan.query_contains(sx, sy)
                && output[(y * w + x) * 4 + 3] == 0
            {
                distance[y * w + x] = 0;
            }
        }
    }
    for x in 0..w {
        for y in 1..h {
            distance[y * w + x] = distance[y * w + x].min(distance[(y - 1) * w + x] + 1);
        }
        for y in (0..h - 1).rev() {
            distance[y * w + x] = distance[y * w + x].min(distance[(y + 1) * w + x] + 1);
        }
    }
    for y in 0..h {
        if plan.top + y == plan.domain.1 - 1 {
            continue;
        }
        for x in 0..w {
            maximum[y * w + x] = (x.saturating_sub(plan.radius)..=(x + plan.radius).min(w - 1))
                .filter(|&sx| plan.query_contains(plan.left + sx, plan.top + y))
                .map(|sx| output[(y * w + sx) * 4 + 3])
                .max()
                .unwrap_or(0);
        }
    }
    let blur = plan.effect.blur_width();
    let mut ring = vec![0_u8; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            let at = (y * w + x) * 4;
            let pixel = &output[at..at + 4];
            if pixel[3] == 0 {
                continue;
            }
            let mut square = u32::from(cap).pow(2);
            for sx in x.saturating_sub(plan.radius + 1)..=(x + plan.radius + 1).min(w - 1) {
                square = square
                    .min((sx.abs_diff(x) as u32).pow(2) + u32::from(distance[y * w + sx]).pow(2));
            }
            let depth = (f64::from(square).sqrt() - 1.0).max(0.0);
            let gain = if depth == 0.0 {
                3.0
            } else {
                10.0 * (plan.effect.range() - depth).max(0.0) / (plan.effect.range() + 1.0)
            };
            let gx = origin
                .0
                .checked_add((plan.left + x) as i64)
                .ok_or(Error::OffsetOverflow)?;
            let gy = origin
                .1
                .checked_add((plan.top + y) as i64)
                .ok_or(Error::OffsetOverflow)?;
            let gain = gain
                * (0.95 + 0.0004 * f64::from(bayer(gx, gy)))
                * plan.effect.transparency_influence()
                / 100.0;
            let alpha = (y.saturating_sub(plan.radius)..=(y + plan.radius).min(h - 1))
                .map(|sy| maximum[sy * w + x])
                .max()
                .unwrap();
            // The neighborhood alpha uses the same word expansion before
            // the blurred and unblurred ring branches.
            let field = source_word(alpha);
            let word = f64::from(field) * gain;
            if blur > 0.0 {
                ring[at + 3] = (word * 255.0 / 32768.0 + 0.50000001).floor().min(255.0) as u8;
                for channel in 0..3 {
                    ring[at + channel] =
                        (boundary(pixel, plan.effect.brightness_influence(), channel)
                            .clamp(0.0, 255.0)
                            + 0.50000001)
                            .floor() as u8;
                }
            } else {
                let source = f64::from(source_word(pixel[3]));
                let denominator = source + word;
                let result: [u8; 3] = std::array::from_fn(|channel| {
                    ((source * f64::from(pixel[channel])
                        + word * boundary(pixel, plan.effect.brightness_influence(), channel))
                        / denominator
                        + 0.50000001)
                        .floor()
                        .clamp(0.0, 255.0) as u8
                });
                output[at..at + 3].copy_from_slice(&result);
                output[at + 3] = output_alpha((source + word + 0.50000001) as u32);
            }
        }
    }
    if blur > 0.0 {
        let sigma = (blur * blur / (2.0 * 255_f64.ln())).sqrt();
        let denominator = sigma * (sigma + sigma);
        let radius = (denominator * 255_f64.ln()).sqrt() as i32;
        let taps: Vec<u64> = (-radius..=radius)
            .map(|i| (65535.0 * (-f64::from(i * i) / denominator).exp()).floor() as u64)
            .collect();
        let mut horizontal = vec![0_u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                horizontal[(y * w + x) * 4..][..4]
                    .copy_from_slice(&filter_pixel(&ring, &plan, x, y, true, &taps));
            }
        }
        for y in 0..h {
            for x in 0..w {
                let filtered = filter_pixel(&horizontal, &plan, x, y, false, &taps);
                let at = (y * w + x) * 4;
                mix_filtered(&mut output[at..at + 4], filtered);
            }
        }
    }
    for pixel in output.as_chunks_mut::<4>().0 {
        if pixel[3] == 0 {
            pixel[..3].fill(0);
        }
    }
    let result = RasterImage::from_pixels(w as u32, h as u32, PixelFormat::Rgba8, output)?;
    Ok((result, (plan.left as i64, plan.top as i64)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_low_bit_and_upper_inclusive_alpha_bins() {
        assert_eq!(
            [0, 1, 2, 3, 128, 129, 254, 255].map(source_word),
            [0, 1, 258, 259, 16512, 16513, 32766, 32767]
        );
        assert_eq!(
            [0, 1, 127, 128, 129, 256, 257, 32768, 65535].map(output_alpha),
            [0, 0, 0, 0, 1, 1, 2, 255, 255]
        );
        assert_eq!(
            [126, 127, 128, 129, 130, 131].map(|a| output_alpha(source_word(a))),
            [126, 126, 128, 129, 131, 131]
        );
    }

    #[test]
    fn blurred_rgb_keeps_a_minimum_weight_only_at_zero_coverage() {
        let mut clear = [0; 4];
        mix_filtered(&mut clear, [0, 107, 0, 1]);
        assert_eq!(clear, [0, 106, 0, 1]);
        // An extra unit of weight at nonzero coverage lowers green to 129.
        let mut ink = [66, 66, 66, 4];
        mix_filtered(&mut ink, [43, 137, 43, 34]);
        assert_eq!(ink, [45, 130, 45, 38]);
    }

    fn effect() -> LayerWaterEdgeEffect {
        let mut raw = vec![0; 4];
        raw.extend_from_slice(&2_u32.to_be_bytes());
        for (name, size) in [
            ("EffectEdge", 24),
            ("EffectTone", 76),
            ("EffectTextureMap", 4),
            ("EffectApplyOpacity", 4),
            ("EffectToneAreaColor", 4),
            ("EffectTonePosterize", 4),
            ("EffectWaterEdge", 56),
            ("EffectLine", 112),
        ] {
            raw.extend_from_slice(&(name.len() as u32).to_be_bytes());
            for unit in name.encode_utf16() {
                raw.extend_from_slice(&unit.to_be_bytes());
            }
            if !matches!(name, "EffectEdge" | "EffectTone") {
                raw.extend_from_slice(&(size + 4_u32).to_be_bytes());
            }
            let start = raw.len();
            raw.resize(start + size as usize, 0);
            match name {
                "EffectEdge" | "EffectApplyOpacity" => {
                    raw[start..start + 4].copy_from_slice(&1_u32.to_be_bytes())
                }
                "EffectWaterEdge" => {
                    raw[start..start + 4].copy_from_slice(&1_u32.to_be_bytes());
                    for (offset, value) in [(4, 20_f64), (12, 100.0), (20, 73.0), (28, 10.0)] {
                        raw[start + offset..start + offset + 8]
                            .copy_from_slice(&value.to_be_bytes());
                    }
                }
                _ => {}
            }
        }
        raw.extend_from_slice(&[1_u32, 1, 200, 1, 1].map(u32::to_be_bytes).concat());
        let length = raw.len() as u32;
        raw[..4].copy_from_slice(&length.to_be_bytes());
        let connection = rusqlite::Connection::open_in_memory().unwrap();
        connection
            .execute_batch("CREATE TABLE Layer (MainId INTEGER, LayerEffectInfo BLOB)")
            .unwrap();
        connection
            .execute("INSERT INTO Layer VALUES (1, ?1)", [raw])
            .unwrap();
        crate::Database::from_connection(connection)
            .unwrap()
            .layer_effects(1, crate::Limits::default())
            .unwrap()
            .unwrap()
            .calibrated_standard_water()
            .unwrap()
    }

    fn point(height: u32, y: usize) -> RasterImage {
        let mut pixels = vec![0; 256 * height as usize * 4];
        pixels[(y * 256 + 128) * 4..][..4].copy_from_slice(&[211, 173, 127, 255]);
        RasterImage::from_pixels(256, height, PixelFormat::Rgba8, pixels).unwrap()
    }

    fn at(image: &RasterImage, shift: (i64, i64), x: i64, y: i64) -> [u8; 4] {
        let (x, y) = ((x - shift.0) as usize, (y - shift.1) as usize);
        image.pixels()[(y * image.width() as usize + x) * 4..][..4]
            .try_into()
            .unwrap()
    }

    #[test]
    fn final_allocated_row_is_excluded_but_logical_canvas_row_is_filtered() {
        let effect = effect();
        let image = point(256, 255);
        let (result, shift) = apply(&image, prepare(&image, effect).unwrap(), (0, 0)).unwrap();
        assert_eq!(at(&result, shift, 128, 254)[3], 0);
        assert_eq!(at(&result, shift, 128, 255), [211, 173, 127, 255]);
        let image = point(257, 256);
        let (result, shift) = apply(&image, prepare(&image, effect).unwrap(), (0, 0)).unwrap();
        assert!(at(&result, shift, 128, 255)[3] > 0);
        assert!(at(&result, shift, 128, 257)[3] > 0);
        assert!(at(&result, shift, 128, 256)[0] < 211);
    }

    #[test]
    fn unmasked_blur_excludes_padding_from_the_divisor_only() {
        let image = point(19, 18);
        let unmasked = prepare(&image, effect()).unwrap();
        let masked = prepare_for_canvas(&image, effect(), (0, 0), (256, 19)).unwrap();
        assert_eq!(unmasked.domain, masked.domain);
        let mut pixels = vec![0; unmasked.width * unmasked.height * 4];
        let x = 128 - unmasked.left;
        let y = 18 - unmasked.top;
        pixels[(y * unmasked.width + x) * 4 + 3] = 240;
        // The last row has two in-image taps. The masked operation includes
        // the third, transparent tap in the allocated tile as well.
        let alpha = |plan| filter_pixel(&pixels, plan, x, y, false, &[1, 1, 1])[3];
        assert_eq!(alpha(&unmasked), 120);
        assert_eq!(alpha(&masked), 80);
    }

    #[test]
    fn crop_memory_is_bounded_and_charged_before_filter_allocation() {
        let image = point(2048, 1000);
        let plan = prepare(&image, effect()).unwrap();
        assert_eq!((plan.width, plan.height), (65, 65));
        let bytes = plan.working_bytes();
        assert!(bytes < image.pixels().len() as u64);
        let mut working = super::super::WorkingSet {
            current: image.pixels().len() as u64,
            peak: image.pixels().len() as u64,
            limit: image.pixels().len() as u64 + bytes - 1,
            ..Default::default()
        };
        let before = working.current;
        assert!(matches!(
            working.charge(bytes),
            Err(Error::LimitExceeded { .. })
        ));
        assert_eq!(working.current, before);
    }
}
