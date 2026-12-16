//! Calibrated vivid-water evaluation of saved RGBA8 raster caches.
use super::unsupported;
use crate::{Error, LayerWaterEdgeEffect, PixelFormat, RasterImage, Result};

pub(super) struct WaterPlan {
    bounds: Option<(usize, usize, usize, usize)>,
    sample_bounds: (usize, usize, usize, usize),
    radius: usize,
    stride: usize,
    rows: usize,
    bytes: u64,
    effect: LayerWaterEdgeEffect,
}

impl WaterPlan {
    pub(super) const fn working_bytes(&self) -> u64 {
        self.bytes
    }
}

/// Find the affected region and bound the prefix-sum allocation before making it.
pub(super) fn prepare(
    image: &RasterImage,
    effect: LayerWaterEdgeEffect,
    layer_id: i64,
) -> Result<WaterPlan> {
    prepare_with_bounds(
        image,
        effect,
        layer_id,
        (0, 0, image.width() as usize, image.height() as usize),
    )
}

pub(super) fn prepare_in_canvas(
    image: &RasterImage,
    effect: LayerWaterEdgeEffect,
    layer_id: i64,
    offset: (i64, i64),
    canvas: (u32, u32),
) -> Result<WaterPlan> {
    let width = i64::from(image.width());
    let height = i64::from(image.height());
    let bounds = (
        offset.0.saturating_neg().clamp(0, width) as usize,
        offset.1.saturating_neg().clamp(0, height) as usize,
        i64::from(canvas.0).saturating_sub(offset.0).clamp(0, width) as usize,
        i64::from(canvas.1)
            .saturating_sub(offset.1)
            .clamp(0, height) as usize,
    );
    prepare_with_bounds(image, effect, layer_id, bounds)
}

fn prepare_with_bounds(
    image: &RasterImage,
    effect: LayerWaterEdgeEffect,
    layer_id: i64,
    sample_bounds: (usize, usize, usize, usize),
) -> Result<WaterPlan> {
    if image.format() != PixelFormat::Rgba8 {
        return unsupported(Some(layer_id), "water edge requires an RGBA8 cache");
    }
    let width = image.width() as usize;
    let height = image.height() as usize;
    let (mut left, mut top, mut right, mut bottom) = (width, height, 0, 0);
    for (index, pixel) in image.pixels().as_chunks::<4>().0.iter().enumerate() {
        if pixel[3] == 0 {
            continue;
        }
        let (x, y) = (index % width, index / width);
        if x < sample_bounds.0
            || y < sample_bounds.1
            || x >= sample_bounds.2
            || y >= sample_bounds.3
        {
            continue;
        }
        left = left.min(x);
        top = top.min(y);
        right = right.max(x + 1);
        bottom = bottom.max(y + 1);
    }
    let radius = effect.range().ceil() as usize;
    if left == width {
        return Ok(WaterPlan {
            bounds: None,
            sample_bounds,
            radius,
            stride: 0,
            rows: 0,
            bytes: 0,
            effect,
        });
    }
    let stride = (right - left)
        .checked_add(radius * 2 + 1)
        .ok_or(Error::OffsetOverflow)?;
    let rows = (bottom - top)
        .checked_add(radius * 2 + 1)
        .ok_or(Error::OffsetOverflow)?;
    let elements = stride.checked_mul(rows).ok_or(Error::OffsetOverflow)?;
    let elements = u64::try_from(elements).map_err(|_| Error::OffsetOverflow)?;
    // Bound both the allocation and every accumulated alpha sum.
    elements.checked_mul(32768).ok_or(Error::OffsetOverflow)?;
    let bytes = elements.checked_mul(16).ok_or(Error::OffsetOverflow)?;
    Ok(WaterPlan {
        bounds: Some((left, top, right, bottom)),
        sample_bounds,
        radius,
        stride,
        rows,
        bytes,
        effect,
    })
}

pub(super) fn apply(image: &mut RasterImage, plan: WaterPlan) {
    let Some((left, top, right, bottom)) = plan.bounds else {
        return;
    };
    let width = image.width() as usize;
    let (sample_left, sample_top, sample_right, sample_bottom) = plan.sample_bounds;
    let mut integral = vec![[0_u64; 2]; plan.stride * plan.rows];
    let radius = plan.radius as i64;
    let diameter = plan.radius * 2 + 1;
    let d = diameter as u64;
    // Replicate the canvas/cache intersection, retaining transparent margins.
    // First collect nearest Q15 alpha sums in channel zero.
    for py in 0..plan.rows - 1 {
        let y = (top as i64 + py as i64 - radius).clamp(sample_top as i64, sample_bottom as i64 - 1)
            as usize;
        let mut row_sum = 0;
        for px in 0..plan.stride - 1 {
            let x = (left as i64 + px as i64 - radius)
                .clamp(sample_left as i64, sample_right as i64 - 1) as usize;
            let alpha = u64::from(image.pixels()[(y * width + x) * 4 + 3]);
            row_sum += (alpha * 32768 + 127) / 255;
            integral[(py + 1) * plan.stride + px + 1][0] =
                integral[py * plan.stride + px + 1][0] + row_sum;
        }
    }
    // Quantize the horizontal mean before summing vertically. Reuse channel
    // one for these vertical prefixes; no additional live allocation is needed.
    for py in 0..plan.rows - 1 {
        for i in 0..right - left {
            let upper = py * plan.stride;
            let lower = (py + 1) * plan.stride;
            let high = integral[lower + i + diameter][0] - integral[upper + i + diameter][0];
            let low = integral[lower + i][0] - integral[upper + i][0];
            let column = i + plan.radius + 1;
            integral[lower + column][1] = integral[upper + column][1] + (high - low) / d;
        }
    }
    // Channel zero is no longer needed for alpha sums; replace it with exact
    // zero-count prefixes, preserving the original sixteen bytes per cell.
    for py in 0..plan.rows - 1 {
        let y = (top as i64 + py as i64 - radius).clamp(sample_top as i64, sample_bottom as i64 - 1)
            as usize;
        let mut row_sum = 0;
        for px in 0..plan.stride - 1 {
            let x = (left as i64 + px as i64 - radius)
                .clamp(sample_left as i64, sample_right as i64 - 1) as usize;
            row_sum += u64::from(image.pixels()[(y * width + x) * 4 + 3] == 0);
            integral[(py + 1) * plan.stride + px + 1][0] =
                integral[py * plan.stride + px + 1][0] + row_sum;
        }
    }
    for (index, mut pixel) in image.rgba8_pixels_mut().unwrap().enumerate() {
        if pixel.a == 0 {
            continue;
        }
        let (x, y) = (index % width, index / width);
        if x < left || y < top || x >= right || y >= bottom {
            continue;
        }
        let j = y - top;
        let i = x - left;
        let source_alpha = (u64::from(pixel.a) * 32768 + 127) / 255;
        let column = i + plan.radius + 1;
        let mean = (integral[(j + diameter) * plan.stride + column][1]
            - integral[j * plan.stride + column][1])
            / d;
        let a = integral[j * plan.stride + i][0];
        let b = integral[j * plan.stride + i + diameter][0];
        let c = integral[(j + diameter) * plan.stride + i][0];
        let e = integral[(j + diameter) * plan.stride + i + diameter][0];
        let zeros = (e - b) - (c - a);
        let contrast = source_alpha.saturating_sub(mean) * 4;
        let zero_support = ((zeros * 32768) / (d * d - 1)) / 2;
        let kernel = (contrast + zero_support).min(32768);
        let influence = kernel as f64 / 32768.0 * plan.effect.strength() / 100.0;
        if influence == 0.0 {
            continue;
        }
        let alpha = source_alpha as f64 / 32768.0;
        let rgb = [pixel.r, pixel.g, pixel.b];
        let (boundary, boundary_alpha) = vivid_boundary(rgb, alpha, plan.effect.vividness());
        let output_alpha = alpha * (1.0 - influence) + boundary_alpha * influence;
        let output: [u8; 3] = std::array::from_fn(|channel| {
            let before = f64::from(rgb[channel]) / 255.0;
            let premultiplied =
                alpha * before * (1.0 - influence) + boundary_alpha * boundary[channel] * influence;
            (premultiplied / output_alpha * 255.0 + 0.50000001)
                .floor()
                .clamp(0.0, 255.0) as u8
        });
        [pixel.r, pixel.g, pixel.b] = output;
        let word = (output_alpha * 32768.0 + 0.50000001).floor() as u32;
        // Endpoint convention is calibrated on saved Native outputs. It is a
        // global range conversion, not a coordinate or color exception table.
        pixel.a = (word.saturating_sub(1) / 128).min(255) as u8;
    }
}

fn vivid_boundary(rgb: [u8; 3], alpha: f64, vividness: f64) -> ([f64; 3], f64) {
    let low = f64::from(*rgb.iter().min().unwrap()) / 255.0;
    let maximum = f64::from(*rgb.iter().max().unwrap()) / 255.0;
    let span = maximum - low;
    let high = 1.5 * low - 0.5 + span * (0.5 + 1.6 * vividness / 100.0);
    let low = high - 4.0 * span;
    let low = low.max(0.5 * low - 0.75 * (1.0 - maximum));
    let output_alpha = (alpha * (1.5 + 0.5 * maximum)).min(1.0);
    let alpha_increase = output_alpha - alpha;
    let output_low = (alpha_increase + alpha * low).max(0.0) / output_alpha;
    // Limit the premultiplied high value before unpremultiplication. Clamping
    // it to output_alpha would change the hue of translucent vivid highlights.
    let output_high = (alpha_increase + alpha * high).clamp(0.0, 1.0) / output_alpha;
    if span == 0.0 {
        return ([output_low; 3], output_alpha);
    }
    let source_low = f64::from(*rgb.iter().min().unwrap()) / 255.0;
    (
        rgb.map(|channel| {
            output_low
                + (output_high - output_low) * (f64::from(channel) / 255.0 - source_low) / span
        }),
        output_alpha,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn effect() -> LayerWaterEdgeEffect {
        let mut raw = vec![0; 4];
        raw.extend_from_slice(&2_u32.to_be_bytes());
        for (name, size) in [
            ("EffectEdge", 24),
            ("EffectTone", 76),
            ("EffectTextureMap", 0),
            ("EffectApplyOpacity", 0),
            ("EffectToneAreaColor", 0),
            ("EffectTonePosterize", 0),
            ("EffectWaterEdge", 56),
        ] {
            raw.extend_from_slice(&(name.len() as u32).to_be_bytes());
            for unit in name.encode_utf16() {
                raw.extend_from_slice(&unit.to_be_bytes());
            }
            if !matches!(name, "EffectEdge" | "EffectTone") {
                raw.extend_from_slice(&(size + 4_u32).to_be_bytes());
            }
            let offset = raw.len();
            raw.resize(offset + size as usize, 0);
            if name == "EffectEdge" {
                raw[offset..offset + 4].copy_from_slice(&1_u32.to_be_bytes());
            } else if name == "EffectWaterEdge" {
                raw[offset..offset + 4].copy_from_slice(&1_u32.to_be_bytes());
                raw[offset + 4..offset + 12].copy_from_slice(&2_f64.to_be_bytes());
                raw[offset + 36..offset + 40].copy_from_slice(&1_u32.to_be_bytes());
                raw[offset + 40..offset + 48].copy_from_slice(&100_f64.to_be_bytes());
                raw[offset + 48..offset + 56].copy_from_slice(&50_f64.to_be_bytes());
            }
        }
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
            .water_edge()
            .unwrap()
    }

    #[test]
    fn prefix_plan_is_charged_before_allocation_and_ignores_hidden_color() {
        let effect = effect();
        let mut pixels = vec![0; 10 * 10 * 4];
        pixels[(5 * 10 + 5) * 4..(5 * 10 + 5) * 4 + 4].copy_from_slice(&[90, 80, 70, 255]);
        let image = RasterImage::from_pixels(10, 10, PixelFormat::Rgba8, pixels.clone()).unwrap();
        let plan = prepare(&image, effect, 123).unwrap();
        assert_eq!(plan.working_bytes(), 6 * 6 * 16);
        let mut working = super::super::WorkingSet {
            current: 400,
            peak: 400,
            limit: 975,
            ..Default::default()
        };
        assert!(matches!(
            working.charge(plan.working_bytes()),
            Err(Error::LimitExceeded {
                value: 976,
                limit: 975,
                ..
            })
        ));
        assert_eq!(working.current, 400);

        pixels[(5 * 10 + 5) * 4 + 3] = 127;
        let partial = RasterImage::from_pixels(10, 10, PixelFormat::Rgba8, pixels.clone()).unwrap();
        assert_eq!(prepare(&partial, effect, 123).unwrap().working_bytes(), 576);
        pixels[0] = 1;
        let mut hidden = RasterImage::from_pixels(10, 10, PixelFormat::Rgba8, pixels).unwrap();
        let mut visible = partial;
        let plan = prepare(&hidden, effect, 123).unwrap();
        apply(&mut hidden, plan);
        let plan = prepare(&visible, effect, 123).unwrap();
        apply(&mut visible, plan);
        for (a, b) in hidden
            .pixels()
            .as_chunks::<4>()
            .0
            .iter()
            .zip(visible.pixels().as_chunks::<4>().0)
        {
            assert_eq!(a[3], b[3]);
            if a[3] != 0 {
                assert_eq!(a, b);
            }
        }
        let gray = RasterImage::from_pixels(1, 1, PixelFormat::Gray8, [1]).unwrap();
        assert!(matches!(
            prepare(&gray, effect, 123),
            Err(Error::UnsupportedRender {
                layer_id: Some(123),
                ..
            })
        ));
        let empty = RasterImage::from_pixels(2, 2, PixelFormat::Rgba8, [0; 16]).unwrap();
        assert_eq!(prepare(&empty, effect, 123).unwrap().working_bytes(), 0);
    }

    #[test]
    fn opaque_vivid_boundary_clamps_extrema_before_interpolation() {
        let bytes = |rgb, vividness| {
            vivid_boundary(rgb, 1.0, vividness)
                .0
                .map(|v| (v * 255.0).round() as u8)
        };
        assert_eq!(bytes([128, 128, 128], 0.0), [65; 3]);
        assert_eq!(bytes([128, 63, 191], 0.0), [16, 0, 31]);
        assert_eq!(bytes([128, 63, 191], 50.0), [68, 0, 133]);
        assert_eq!(bytes([255, 0, 0], 50.0), [204, 0, 0]);
        assert_eq!(bytes([192, 211, 235], 0.0), [10, 86, 182]);
        assert_eq!(bytes([192, 211, 235], 50.0), [44, 120, 216]);
        assert_eq!(bytes([192, 211, 235], 100.0), [79, 155, 251]);
    }
}
