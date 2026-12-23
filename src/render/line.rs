//! Measured RGB8 line extraction with bounded posterization controls.

use crate::{LayerLineEffect, RasterImage};

pub(super) fn posterization_table(points: impl Iterator<Item = [u32; 2]>) -> [u8; 256] {
    let mut table = [255; 256];
    for [position, density] in points {
        let gray = ((100 - density) * 256 / 100).min(255) as u8;
        for level in &mut table[..position as usize] {
            *level = (*level).min(gray);
        }
    }
    table[0] = 0;
    table
}

pub(super) fn prepare_gray(
    image: &mut RasterImage,
    effect: LayerLineEffect,
    table: &[u8; 256],
) -> Vec<u8> {
    if effect.posterization_enabled_raw() == 0 {
        return image
            .pixels()
            .as_chunks::<4>()
            .0
            .iter()
            .map(matte_gray)
            .collect();
    }
    image
        .rgba8_pixels_mut()
        .unwrap()
        .map(|mut pixel| {
            let level = table[luminance(pixel.r, pixel.g, pixel.b) as usize];
            // Posterization quantizes transparency through the same table.
            // Applying the color table directly to opacity gives different alpha.
            pixel.a = 255 - table[usize::from(255 - pixel.a)];
            (255 - (255 - u32::from(level)) * u32::from(pixel.a) / 255) as u8
        })
        .collect()
}

pub(super) fn luminance(red: u8, green: u8, blue: u8) -> u32 {
    (298_912 * u32::from(red) + 586_611 * u32::from(green) + 114_478 * u32::from(blue)) / 1_000_000
}

fn matte_gray(pixel: &[u8; 4]) -> u8 {
    let luminance = luminance(pixel[0], pixel[1], pixel[2]);
    // Quantize luminance before compositing against white. Reversing these
    // operations changes detection and black-fill decisions at partial alpha.
    (255 - (255 - luminance) * u32::from(pixel[3]) / 255) as u8
}

pub(super) fn apply(image: &mut RasterImage, gray: &[u8], effect: LayerLineEffect) {
    let width = image.width() as usize;
    let height = image.height() as usize;
    let extended = effect.width_adjustment_raw() != 0;
    let black_threshold = 255 - effect.black_fill_threshold_word_raw().to_be_bytes()[0];
    for (index, mut pixel) in image.rgba8_pixels_mut().unwrap().enumerate() {
        if pixel.a == 0 {
            continue;
        }
        let position = ((index % width) as i64, (index / width) as i64);
        let base = |x, y| {
            // In a single 256-row work block, widening stops writing
            // baselines before row 255. The source row still contributes
            // to the gradient above it, and earlier taps can reach it.
            if extended && height <= 256 && y >= 255 {
                return 255;
            }
            let level = sample(gray, (width, height), (x, y), (x, y), extended) as u8;
            if effect.black_fill_enabled_raw() == 1 && level < 255 && level <= black_threshold {
                0
            } else {
                extract_value(
                    gray,
                    (width, height),
                    (x, y),
                    effect.directions_raw(),
                    effect.detection_raw(),
                    extended,
                )
            }
        };
        let value = widen(position, effect.width_adjustment_raw(), base);
        pixel.r = value;
        pixel.g = value;
        pixel.b = value;
    }
}

fn widen(position: (i64, i64), width: u32, base: impl Fn(i64, i64) -> u32) -> u8 {
    let mut value = base(position.0, position.1);
    // Widening multiplies shifted baseline results, rounding each step. In
    // particular, a baseline outside the cache must still be evaluated
    // from the white source halo and its real interior neighbors.
    let taps = [(1, 0), (0, 1), (-1, 0), (0, -1), (-1, 1)];
    for (dx, dy) in taps.into_iter().take(width as usize) {
        value = (value * base(position.0 - dx, position.1 - dy) + 127) / 255;
    }
    value as u8
}

fn sample(
    gray: &[u8],
    size: (usize, usize),
    neighbor: (i64, i64),
    position: (i64, i64),
    extended: bool,
) -> i32 {
    let (x, y) = neighbor;
    let outside_x = x < 0 || x >= size.0 as i64;
    let outside_y = y < 0 || y >= size.1 as i64;
    // An axis no longer than 256 pixels is processed as one work block.
    // Larger axes have 128-pixel blocks. Missing edge samples extend the
    // source, except at work-block halo corners, which remain white.
    // Interior samples still cross work-block boundaries normally.
    let cross_x = size.0 > 256 && x.div_euclid(128) != position.0.div_euclid(128);
    let cross_y = size.1 > 256 && y.div_euclid(128) != position.1.div_euclid(128);
    if (extended && (outside_x || outside_y))
        || (outside_x && (outside_y || cross_y))
        || (outside_y && cross_x)
    {
        return 255;
    }
    let x = x.clamp(0, size.0 as i64 - 1) as usize;
    let y = y.clamp(0, size.1 as i64 - 1) as usize;
    i32::from(gray[y * size.0 + x])
}

fn directional_gradients(sample: impl Fn(i64, i64) -> i32) -> [i32; 4] {
    let northwest = sample(-1, -1);
    let north = sample(0, -1);
    let northeast = sample(1, -1);
    let west = sample(-1, 0);
    let center = sample(0, 0);
    let east = sample(1, 0);
    let southwest = sample(-1, 1);
    let south = sample(0, 1);
    let southeast = sample(1, 1);
    let horizontal = northwest + west + southwest - northeast - east - southeast;
    let vertical = northwest + north + northeast - southwest - south - southeast;
    [
        horizontal + north + south - 2 * center,
        vertical + west + east - 2 * center,
        -horizontal + north + south - 2 * center,
        -vertical + west + east - 2 * center,
    ]
}

// Widening on a single work block can carry responses from the bottom
// corners into the first two baseline rows (including the outside tap).
// Keep the carried directional responses separate from the ordinary
// source kernel so they cannot change neighboring pixels.
fn corner_gradients(gray: &[u8], (width, height): (usize, usize), (x, y): (i64, i64)) -> [i32; 4] {
    let read = |col: usize, row: usize| {
        if col < width && row < height {
            i32::from(gray[row * width + col])
        } else {
            255
        }
    };
    // The final three source rows appear in cyclic order on the
    // opposite side. Never wrap an ordinary in-bounds sample.
    directional_gradients(|dx, dy| {
        let col = x + dx;
        if (0..256).contains(&col) {
            return 255;
        }
        read(
            col.rem_euclid(256) as usize,
            253 + (y + dy).rem_euclid(3) as usize,
        )
    })
}

fn extract_value(
    gray: &[u8],
    size: (usize, usize),
    position: (i64, i64),
    directions: [u32; 4],
    detection: u32,
    extended: bool,
) -> u32 {
    let (x, y) = position;
    let gradients =
        directional_gradients(|dx, dy| sample(gray, size, (x + dx, y + dy), position, extended));
    let carry = if extended
        && size.0 <= 256
        && size.1 <= 256
        && (-1..=0).contains(&y)
        && size.1 as i64 > 255 + y
        && matches!(x, -1 | 0 | 255 | 256)
    {
        Some(corner_gradients(gray, size, position))
    } else {
        None
    };
    let shade = |gradient: i32| {
        let level = gradient.clamp(0, 255) as u32;
        if level <= detection { 255 } else { 255 - level }
    };
    let mut minimum = 255;
    let mut value = 255;
    // Disabled directions do not participate. Each enabled direction also
    // multiplies the running minimum, so this measured order matters.
    for index in [1, 3, 0, 2] {
        if directions[index] == 0 {
            continue;
        }
        // On the right, the carried response competes with the
        // current gradient. On the left it limits the accumulated product
        // just before multiplication, starting with the second pass.
        if let Some(carry) = &carry {
            if x >= 255 {
                minimum = minimum.min(shade(carry[index]));
            } else if index != 1 {
                value = value.min(shade(carry[index]));
            }
        }
        minimum = minimum.min(shade(gradients[index]));
        value = (value * minimum + 127) / 255;
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    fn extract(
        gray: &[u8],
        size: (usize, usize),
        position: (usize, usize),
        directions: [u32; 4],
        detection: u32,
    ) -> u8 {
        extract_value(
            gray,
            size,
            (position.0 as i64, position.1 as i64),
            directions,
            detection,
            false,
        ) as u8
    }

    #[test]
    fn luminance_precedes_white_compositing() {
        assert_eq!(matte_gray(&[8, 63, 191, 127]), 159);
        assert_eq!(matte_gray(&[0, 63, 191, 1]), 255);
        assert_eq!(matte_gray(&[1, 200, 17, 0]), 255);
        assert_eq!(matte_gray(&[0, 0, 0, 255]), 0);
        assert_eq!(matte_gray(&[255, 255, 255, 255]), 255);
    }

    #[test]
    fn default_posterization_quantizes_color_and_inverse_alpha() {
        let table = posterization_table([[64, 75], [128, 50], [192, 25]].into_iter());
        for (source, gray) in [
            (0, 0),
            (1, 64),
            (63, 64),
            (64, 128),
            (127, 128),
            (128, 192),
            (191, 192),
            (192, 255),
            (255, 255),
        ] {
            assert_eq!(table[source], gray);
        }
        assert_eq!(255 - table[255 - 128], 127);
        assert_eq!(255 - table[255 - 63], 0);
        assert_eq!(255 - table[255 - 1], 0);
        assert_eq!(255 - table[255 - 255], 255);
    }

    #[test]
    fn nonmonotonic_nodes_take_the_minimum_eligible_gray() {
        let points = [[48, 75], [112, 25], [176, 80], [232, 10]];
        let table = posterization_table(points.into_iter());
        assert_eq!(table, posterization_table(points.into_iter().rev()));
        for (level, gray) in [
            (0, 0),
            (1, 51),
            (111, 51),
            (175, 51),
            (176, 230),
            (231, 230),
            (232, 255),
            (255, 255),
        ] {
            assert_eq!(table[level], gray);
        }
    }

    #[test]
    fn cache_dimensions_determine_horizontal_and_vertical_work_blocks() {
        for (width, height, top, side) in [
            (256, 256, 255, 255),
            (256, 512, 255, 40),
            (512, 256, 40, 255),
            (512, 512, 40, 40),
        ] {
            let gray = vec![160; width * height];
            assert_eq!(extract(&gray, (width, height), (127, 0), [1; 4], 15), top);
            assert_eq!(extract(&gray, (width, height), (0, 128), [1; 4], 15), side);
        }
    }

    #[test]
    fn isolated_dark_impulse_measures_direction_order_and_kernel() {
        let mut gray = vec![255; 81];
        gray[4 * 9 + 4] = 239;
        // Anonymous RGB8 observations, with the common maximum-one tolerance.
        let expected = [[197_u8, 197, 197], [224, 150, 239], [210, 210, 210]];
        for (y, row) in expected.iter().enumerate() {
            for (x, &value) in row.iter().enumerate() {
                let actual = extract(&gray, (9, 9), (x + 3, y + 3), [1; 4], 15);
                assert!(actual.abs_diff(value) <= 1);
            }
        }
        assert_eq!(extract(&gray, (9, 9), (4, 4), [0; 4], 15), 255);
        assert_eq!(extract(&gray, (9, 9), (4, 4), [1; 4], 255), 255);
    }

    #[test]
    fn widened_dark_impulse_rounds_each_direction_and_product() {
        let mut gray = vec![255; 81];
        gray[4 * 9 + 4] = 239;
        let expected = [
            (1, [[197, 152, 152], [224, 132, 141], [210, 173, 173]]),
            (2, [[197, 152, 152], [173, 102, 109], [184, 102, 162]]),
            (5, [[134, 69, 142], [65, 61, 90], [89, 79, 162]]),
        ];
        for (width, rows) in expected {
            for (y, row) in rows.into_iter().enumerate() {
                for (x, value) in row.into_iter().enumerate() {
                    let actual = widen(((x + 3) as i64, (y + 3) as i64), width, |x, y| {
                        extract_value(&gray, (9, 9), (x, y), [1; 4], 15, true)
                    });
                    assert_eq!(actual, value);
                }
            }
        }
    }

    #[test]
    fn widened_corner_carry_rotates_only_the_last_three_rows() {
        let mut gray = vec![255; 256 * 256];
        // A dark sample 45 levels below white yields 210. Its position
        // determines how many remaining passes multiply that minimum.
        let product = |passes| (0..passes).fold(255, |v, _| (v * 210 + 127) / 255);
        for (row, passes) in [(252, 0), (253, 2), (254, 4), (255, 3)] {
            gray[row * 256] = 210;
            let level =
                |x, y, extended| extract_value(&gray, (256, 256), (x, y), [1; 4], 15, extended);
            assert_eq!(level(255, 0, true), product(passes));
            assert_eq!(level(255, 0, false), 255);
            assert_eq!(level(255, 1, true), 255);
            assert_eq!(level(254, 0, true), 255);
            gray[row * 256] = 255;
        }
    }

    #[test]
    fn widened_left_corner_caps_the_running_product() {
        let mut gray = vec![255; 256 * 256];
        for row in 253..256 {
            gray[row * 256 + 255] = 220;
        }
        let level = |x, y| extract_value(&gray, (256, 256), (x, y), [1; 4], 15, true);
        assert_eq!(level(0, 0), 255 - 3 * 35);
        assert_eq!(level(-1, 0), 255 - 2 * 35);
        assert_eq!(level(1, 0), 255);
        assert_eq!(level(0, 1), 255);
    }

    #[test]
    fn left_carry_does_not_replace_the_directional_minimum() {
        let mut gray = vec![255; 256 * 256];
        for y in 0..4 {
            gray[y * 256..y * 256 + 4].fill(246);
        }
        for y in 253..256 {
            gray[y * 256 + 255] = 233;
        }
        let base = |x, y| extract_value(&gray, (256, 256), (x, y), [1; 4], 15, true);
        // The second pass limits the outer tap. At the origin the
        // accumulated product is already darker than the final carry.
        assert_eq!(base(0, 0), 163);
        assert_eq!(base(-1, 0), 182);
        assert_eq!(widen((0, 0), 1, base), 116);
        assert_eq!(widen((0, 0), 5, base), 26);
    }

    #[test]
    fn carried_gradient_caps_the_partial_product_before_the_last_multiply() {
        let mut gray = vec![255; 256 * 256];
        for y in 0..4 {
            gray[y * 256..y * 256 + 4].fill(246);
        }
        for y in 253..256 {
            gray[y * 256 + 254..y * 256 + 256].fill(220);
        }
        let base = |x, y| extract_value(&gray, (256, 256), (x, y), [1; 4], 15, true);
        // Three passes with shade 228 give 182. The carried shade
        // caps it at 150 before the fourth multiplication by 228.
        assert_eq!(base(0, 0), 134);
        assert_eq!(widen((0, 0), 1, base), 73);
        assert_eq!(widen((0, 0), 5, base), 13);
    }

    #[test]
    fn cache_halo_extends_edges_and_retains_white_corners() {
        let gray = vec![224; 9];
        assert_eq!(extract(&gray, (3, 3), (0, 0), [1; 4], 15), 152);
        assert_eq!(extract(&gray, (3, 3), (1, 0), [1; 4], 15), 255);
        assert_eq!(extract(&[224], (1, 1), (0, 0), [1; 4], 15), 255);
    }

    #[test]
    fn cache_side_halo_corners_repeat_at_work_block_boundaries() {
        let gray = vec![224; 3 * 768];
        assert_eq!(sample(&gray, (3, 768), (-1, 126), (0, 127), false), 224);
        assert_eq!(sample(&gray, (3, 768), (-1, 128), (0, 127), false), 255);
        assert_eq!(sample(&gray, (3, 768), (-1, 127), (0, 128), false), 255);
        assert_eq!(sample(&gray, (3, 768), (3, 127), (2, 128), false), 255);
        assert_eq!(sample(&gray, (3, 768), (0, 127), (0, 128), false), 224);
        assert_eq!(sample(&gray, (3, 768), (-1, 129), (0, 128), false), 224);
    }
}
