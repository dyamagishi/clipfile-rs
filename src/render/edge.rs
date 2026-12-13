use crate::{Error, LayerEdgeEffect, PixelFormat, RasterImage, Result};

/// Expand the straight-alpha cache before layer opacity and compositing.
/// Factor the dilation target into an edge-only underlay before recomposing
/// its alpha. Compositing the dilation itself would inflate partial alpha.
pub(super) fn expand_edge(
    image: &RasterImage,
    effect: LayerEdgeEffect,
    halo: u32,
) -> Result<RasterImage> {
    let width = image
        .width()
        .checked_add(halo * 2)
        .ok_or(Error::OffsetOverflow)?;
    let height = image
        .height()
        .checked_add(halo * 2)
        .ok_or(Error::OffsetOverflow)?;
    let size = u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|value| value.checked_mul(4))
        .ok_or(Error::OffsetOverflow)?;
    let size = usize::try_from(size).map_err(|_| Error::OffsetOverflow)?;
    let mut output = vec![0; size];
    let color = effect
        .rgb_raw()
        .map(|word| (f64::from(word) * 255.0 / f64::from(u32::MAX)).round() as u8);
    for pixel in output.as_chunks_mut::<4>().0 {
        pixel[..3].copy_from_slice(&color);
    }
    let mut kernel = Vec::new();
    let extent = (effect.width() + 1.5).ceil() as i64;
    let padding = i64::from(halo);
    for dy in -extent..=extent {
        for dx in -extent..=extent {
            // Native sparse-point sweeps distinguish quantizing coverage to
            // 0..255 downward, then rounding its product with source alpha.
            let coverage = ((effect.width() + 1.5 - (dx as f64).hypot(dy as f64)).clamp(0.0, 1.0)
                * 255.0)
                .floor() as u32;
            if coverage != 0 {
                kernel.push((dx, dy, coverage));
            }
        }
    }
    for (index, source) in image.pixels().as_chunks::<4>().0.iter().enumerate() {
        if source[3] == 0 {
            continue;
        }
        let x = (index % image.width() as usize) as i64 + padding;
        let y = (index / image.width() as usize) as i64 + padding;
        for &(dx, dy, coverage) in &kernel {
            let (target_x, target_y) = (x + dx, y + dy);
            if target_x < 0
                || target_y < 0
                || target_x >= i64::from(width)
                || target_y >= i64::from(height)
            {
                continue;
            }
            let target = (target_y as usize * width as usize + target_x as usize) * 4 + 3;
            let alpha = ((u32::from(source[3]) * coverage + 127) / 255) as u8;
            output[target] = output[target].max(alpha);
        }
    }
    for (index, source) in image.pixels().as_chunks::<4>().0.iter().enumerate() {
        if source[3] == 0 {
            continue;
        }
        let x = index % image.width() as usize + halo as usize;
        let y = index / image.width() as usize + halo as usize;
        let target = (y * width as usize + x) * 4;
        // Factor the target into an edge-only underlay. Reuse BOTH the
        // measured normal-over alpha and its separately quantized source
        // alpha / output-alpha color weight, including its zero-underlay path.
        output[target + 3] =
            edge_underlay_alpha(u32::from(source[3]), u32::from(output[target + 3])) as u8;
        super::normal_over(&mut output[target..target + 4], *source);
    }
    RasterImage::from_pixels(width, height, PixelFormat::Rgba8, output)
}

fn edge_underlay_alpha(source: u32, target: u32) -> u32 {
    if source == 255 {
        return 0;
    }
    let remaining = 255 - source;
    ((target - source) * 255 + remaining / 2) / remaining
}

// Finite circle-tone edge responses: all byte-alpha values measured at
// four widths. Entries are squared relative distance and minimum source alpha.
const TONE_EDGE_ALPHA_05: &[(i64, u16)] = &[(0, 128), (1, 128), (2, 220)];

const TONE_EDGE_ALPHA_2: &[(i64, u16)] = &[(0, 1), (1, 1), (2, 1), (4, 2), (5, 83), (8, 191)];

const TONE_EDGE_ALPHA_5: &[(i64, u16)] = &[
    (0, 1),
    (1, 1),
    (2, 1),
    (4, 1),
    (5, 1),
    (8, 1),
    (9, 1),
    (10, 1),
    (13, 1),
    (16, 1),
    (17, 1),
    (18, 1),
    (20, 1),
    (25, 2),
    (26, 44),
    (29, 112),
    (32, 152),
    (34, 191),
];

const TONE_EDGE_ALPHA_10: &[(i64, u16)] = &[
    (0, 1),
    (1, 1),
    (2, 1),
    (4, 1),
    (5, 1),
    (8, 1),
    (9, 1),
    (10, 1),
    (13, 1),
    (16, 1),
    (17, 1),
    (18, 1),
    (20, 1),
    (25, 1),
    (26, 1),
    (29, 1),
    (32, 1),
    (34, 1),
    (36, 1),
    (37, 1),
    (40, 1),
    (41, 1),
    (45, 1),
    (49, 1),
    (50, 1),
    (52, 1),
    (53, 1),
    (58, 1),
    (61, 1),
    (64, 1),
    (65, 1),
    (68, 1),
    (72, 1),
    (73, 1),
    (74, 1),
    (80, 1),
    (81, 1),
    (82, 1),
    (85, 1),
    (89, 1),
    (90, 1),
    (97, 1),
    (98, 1),
    (100, 2),
    (101, 24),
    (104, 74),
    (106, 96),
    (109, 121),
    (113, 148),
    (116, 176),
    (117, 188),
];

pub(super) fn expand_tone_envelope(
    image: &RasterImage,
    effect: LayerEdgeEffect,
    halo: u32,
) -> Result<RasterImage> {
    let profile = if effect.width() == 0.5 {
        TONE_EDGE_ALPHA_05
    } else if effect.width() == 2.0 {
        TONE_EDGE_ALPHA_2
    } else if effect.width() == 5.0 {
        TONE_EDGE_ALPHA_5
    } else if effect.width() == 10.0 {
        TONE_EDGE_ALPHA_10
    } else {
        return Err(Error::UnsupportedRender {
            layer_id: None,
            reason: "combined edge/tone width is not calibrated".to_owned(),
        });
    };
    let width = image
        .width()
        .checked_add(halo * 2)
        .ok_or(Error::OffsetOverflow)?;
    let height = image
        .height()
        .checked_add(halo * 2)
        .ok_or(Error::OffsetOverflow)?;
    let size = u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|v| v.checked_mul(4))
        .ok_or(Error::OffsetOverflow)?;
    let mut output = vec![0; usize::try_from(size).map_err(|_| Error::OffsetOverflow)?];
    let color = effect
        .rgb_raw()
        .map(|word| (f64::from(word) * 255.0 / f64::from(u32::MAX)).round() as u8);
    for pixel in output.as_chunks_mut::<4>().0 {
        pixel[..3].copy_from_slice(&color);
    }
    let mut kernel = Vec::new();
    let extent = i64::from(halo);
    for dy in -extent..=extent {
        for dx in -extent..=extent {
            let squared = dx * dx + dy * dy;
            if let Some(&(_, minimum)) = profile.iter().find(|&&(radius, _)| radius == squared) {
                kernel.push((dx, dy, minimum));
            }
        }
    }
    for (index, pixel) in image.pixels().as_chunks::<4>().0.iter().enumerate() {
        if pixel[3] == 0 {
            continue;
        }
        let x = (index % image.width() as usize) as i64 + i64::from(halo);
        let y = (index / image.width() as usize) as i64 + i64::from(halo);
        for &(dx, dy, minimum) in &kernel {
            if u16::from(pixel[3]) < minimum {
                continue;
            }
            let tx = x + dx;
            let ty = y + dy;
            if tx >= 0 && ty >= 0 && tx < i64::from(width) && ty < i64::from(height) {
                output[(ty as usize * width as usize + tx as usize) * 4 + 3] = 255;
            }
        }
    }
    RasterImage::from_pixels(width, height, PixelFormat::Rgba8, output)
}

#[cfg(test)]
mod tests {
    use super::edge_underlay_alpha;

    #[test]
    fn low_alpha_edge_uses_normal_over_color_quantization() {
        // Anonymous normal/full-opacity native boundary controls: byte
        // source alpha1, dilation target2, white or black edge. The two
        // Q15 divisions stay separate, including measured RGB byte wrap.
        let underlay = edge_underlay_alpha(1, 2) as u8;
        assert_eq!(underlay, 1);
        let mut white = [255, 255, 255, underlay];
        super::super::normal_over(&mut white, [0, 0, 0, 1]);
        assert_eq!(white, [255, 255, 255, 1]);
        let mut black = [0, 0, 0, underlay];
        super::super::normal_over(&mut black, [255, 255, 255, 1]);
        assert_eq!(black, [0, 0, 0, 1]);
    }

    #[test]
    fn overlapping_partial_edge_retains_intermediate_alpha_quantization() {
        let recomposed_alpha = |source, target| {
            super::super::normal_over_alpha(source, edge_underlay_alpha(source, target))
        };
        // Anonymous CSP 5.1.5 EX numerical controls: normal/full-opacity,
        // white width-0.5 edge, no mask/clip/profile conversion. The two
        // positive source pixels overlap another point's expanded coverage.
        assert_eq!(recomposed_alpha(14, 15), 14);
        assert_eq!(recomposed_alpha(1, 90), 89);
        assert_eq!(recomposed_alpha(0, 90), 90);
        assert_eq!(recomposed_alpha(255, 255), 255);
    }
}
