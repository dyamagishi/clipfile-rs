//! Procedural circular screens for the measured small-cell raster states.
use crate::{LayerToneEffect, RasterImage};

mod geometric;
mod noise;
mod outline;
mod rotated;

pub(super) fn apply_specified_fill(image: &mut RasterImage, effect: LayerToneEffect) {
    noise::apply_specified_fill(image, effect);
}

const MAX_PERIOD: usize = 24;
const MAX_POINTS: usize = 81;
const MAX_BASE_PERIOD: usize = 12;

#[derive(Clone, Copy)]
struct Point {
    inner: bool,
    radial: f64,
    hole: f64,
    word: i32,
    u: i32,
    v: i32,
}

fn converted_words(r: u8, g: u8, b: u8, a: u8) -> (i32, i32) {
    let luma = (28 * i32::from(r) + 77 * i32::from(g) + 151 * i32::from(b)) * 16 / 255;
    // Quantize luminance before alpha: combining these divisions changes
    // binary output for colored, partially transparent source pixels.
    let density = i32::from(a) * (4096 - luma) / 255;
    (4096 - density, 4096 - i32::from(a) * 4096 / 255)
}

fn density_words(points: &mut [Point], area: i32, width: i32) {
    let step = f64::from(width) * f64::from(0.01_f32);
    let half = f64::from(width + 1) / 2.0;
    let extent = half * half;
    let mut assigned = 0;
    for (start, end, growing) in [(0, 2048, true), (2048, 4096, false)] {
        let mut radius = if growing { 0.0 } else { extent };
        let mut previous = -1;
        for density in start..=end {
            let needed = (2 * area * density + 4096) / 8192;
            if needed == previous {
                continue;
            }
            previous = needed;
            loop {
                let candidate = |p: &Point| {
                    if growing {
                        p.inner && p.radial < radius
                    } else {
                        p.inner || p.hole >= radius
                    }
                };
                if points.iter().filter(|p| candidate(p)).count() >= needed as usize {
                    for point in points.iter_mut() {
                        if assigned >= needed {
                            break;
                        }
                        if point.word == 4097 && candidate(point) {
                            point.word = density;
                            assigned += 1;
                        }
                    }
                    break;
                }
                radius += if growing { step } else { -step };
                // Preserve the actual termination when a decrement crosses
                // zero before the final corner enters the candidate region.
                if (growing && radius > extent) || (!growing && radius < 0.0) {
                    break;
                }
            }
        }
    }
}

fn screen(side: i32, diagonal: bool) -> ([i32; MAX_PERIOD * MAX_PERIOD], usize) {
    let (bx, by) = if diagonal {
        let component = (f64::from(side) * std::f64::consts::FRAC_1_SQRT_2).round() as i32;
        (component, component)
    } else {
        (side, 0)
    };
    let area = bx * bx + by * by;
    let divisor = bx;
    let base_period = area / divisor;
    let dither_side = if area > 36 {
        2
    } else if area > 25 {
        3
    } else {
        4
    };
    let period = (base_period * dither_side) as usize;
    let cx = f64::from(bx - by) / 2.0;
    let cy = f64::from(bx + by) / 2.0;
    let corners = [
        (-cx, -cy),
        (f64::from(bx) - cx, f64::from(by) - cy),
        (f64::from(bx - by) - cx, f64::from(bx + by) - cy),
        (-f64::from(by) - cx, f64::from(bx) - cy),
    ];
    // All temporary data is bounded by the admitted cells and stays on stack.
    let mut points = [Point {
        inner: false,
        radial: 0.0,
        hole: 0.0,
        word: 4097,
        u: 0,
        v: 0,
    }; MAX_POINTS];
    let mut count = 0;
    for y in 0..=bx + by {
        for x in -by..=bx {
            let (u, v) = (bx * x + by * y, -by * x + bx * y);
            if !(0..area).contains(&u) || !(0..area).contains(&v) {
                continue;
            }
            let (px2, py2) = (2 * x - bx + by, 2 * y - bx - by);
            let inner = if diagonal {
                (-bx..bx).contains(&px2) && (-bx..bx).contains(&py2)
            } else {
                (-bx..bx).contains(&(px2 + py2)) && (-bx..bx).contains(&(py2 - px2))
            };
            let (p, q) = (f64::from(x) - cx, f64::from(y) - cy);
            let mut hole = f64::INFINITY;
            for (hx, hy) in corners {
                let dx = p - hx - 0.1;
                let dy = q - hy - 0.1;
                hole = hole.min(dx * dx + dy * dy);
            }
            points[count] = Point {
                inner,
                radial: (p - 0.1) * (p - 0.1) + (q - 0.1) * (q - 0.1),
                hole,
                word: 4097,
                u,
                v,
            };
            count += 1;
        }
    }
    density_words(&mut points[..count], area, bx + by);
    let mut words = [[0_i32; MAX_BASE_PERIOD]; MAX_BASE_PERIOD];
    for point in &points[..count] {
        words[(point.v / divisor) as usize][(point.u / divisor) as usize] =
            4096 - point.word.min(4096);
    }
    // Standard Bayer construction; crop and fill missing ranks for side three.
    let mut bayer = [[0_i32; 4]; 4];
    let pair = |x: i32, y: i32| ((x ^ y) << 1) | y;
    let mut used = 0_u16;
    for y in 0..dither_side {
        for x in 0..dither_side {
            let value = if dither_side == 2 {
                pair(x, y)
            } else {
                4 * pair(x & 1, y & 1) + pair((x >> 1) & 1, (y >> 1) & 1)
            };
            bayer[y as usize][x as usize] = value;
            if value < dither_side * dither_side {
                used |= 1 << value;
            }
        }
    }
    for row in &mut bayer[..dither_side as usize] {
        for value in &mut row[..dither_side as usize] {
            if *value >= dither_side * dither_side {
                *value = used.trailing_ones() as i32;
                used |= 1 << *value;
            }
        }
    }
    let mut result = [0; MAX_PERIOD * MAX_PERIOD];
    for y in 0..period {
        for x in 0..period {
            let u = bx * x as i32 + by * y as i32;
            let v = -by * x as i32 + bx * y as i32;
            let spot = words[(v.rem_euclid(area) / divisor) as usize]
                [(u.rem_euclid(area) / divisor) as usize];
            let noise_rank = bayer[v.div_euclid(area).rem_euclid(dither_side) as usize]
                [u.div_euclid(area).rem_euclid(dither_side) as usize];
            let denominator = area * dither_side * dither_side;
            let noise = (noise_rank * 8192 + denominator) / (2 * denominator);
            result[y * period + x] = spot - noise;
        }
    }
    (result, period)
}

fn reflected_alpha(alpha: u8, opacity: u32) -> u8 {
    // Expand a byte to the repeated 16-bit word, multiply before reducing
    // precision, then take the high byte. A direct Q8 multiply differs for
    // partial alpha, for example alpha 169 at opacity 127.
    (u32::from(alpha) * 257 * opacity / 65_536) as u8
}

pub(super) fn posterize(image: &mut RasterImage, color_source: u32, table: &[u8; 256]) {
    for mut pixel in image.rgba8_pixels_mut().unwrap() {
        let gray = (298_912 * u32::from(pixel.r)
            + 586_611 * u32::from(pixel.g)
            + 114_478 * u32::from(pixel.b))
            / 1_000_000;
        if color_source == 0 {
            let level = table[gray as usize];
            pixel.r = level;
            pixel.g = level;
            pixel.b = level;
            pixel.a = 255 - table[usize::from(255 - pixel.a)];
        } else {
            // Luminance-to-transparency precedes posterization. Quantizing
            // grayscale and alpha separately gives different binary dots.
            let density = u32::from(pixel.a) * (255 - gray) / 255;
            pixel.r = 0;
            pixel.g = 0;
            pixel.b = 0;
            pixel.a = 255 - table[(255 - density) as usize];
        }
    }
}

pub(super) fn apply(
    image: &mut RasterImage,
    effect: LayerToneEffect,
    offset: (i64, i64),
    opacity: u32,
) {
    if opacity != 256 {
        for mut pixel in image.rgba8_pixels_mut().unwrap() {
            pixel.a = reflected_alpha(pixel.a, opacity);
        }
    }
    if effect.dot_shape_raw() == 7 {
        noise::apply(image, effect, offset);
        return;
    }
    if effect.dot_shape_raw() != 1 || matches!(effect.angle_raw(), 15 | 30 | 60 | 75) {
        rotated::apply(image, effect, offset);
        return;
    }
    let side = (effect.stored_resolution() / effect.frequency())
        .round()
        .max(3.0) as i32;
    let (thresholds, period) = screen(side, effect.angle_raw() % 90 == 45);
    let [px, py] = effect.dot_position().map(|value| value as i64);
    let ox = (offset.0.rem_euclid(period as i64) - px).rem_euclid(period as i64) as usize;
    let oy = (offset.1.rem_euclid(period as i64) - py).rem_euclid(period as i64) as usize;
    let width = image.width() as usize;
    for (index, mut pixel) in image.rgba8_pixels_mut().unwrap().enumerate() {
        if pixel.a == 0 {
            continue;
        }
        let x = (ox + index % width % period) % period;
        let y = (oy + index / width % period) % period;
        let threshold = thresholds[y * period + x];
        let (gray, alpha_gray) = converted_words(pixel.r, pixel.g, pixel.b, pixel.a);
        let black = gray == 0 || gray < threshold;
        let visible =
            (pixel.a == 255 || alpha_gray < threshold) && (effect.color_source_raw() == 0 || black);
        let value = if black { 0 } else { 255 };
        pixel.r = value;
        pixel.g = value;
        pixel.b = value;
        pixel.a = if visible { 255 } else { 0 };
    }
}

#[cfg(test)]
mod tests {
    use super::{converted_words, reflected_alpha, screen};

    #[test]
    fn reflected_opacity_reduces_precision_after_multiplying_the_repeated_word() {
        assert_eq!(reflected_alpha(169, 127), 84);
        assert_eq!(reflected_alpha(128, 127), 63);
        assert_eq!(reflected_alpha(255, 127), 126);
        for alpha in 0..=255 {
            assert_eq!(reflected_alpha(alpha, 0), 0);
            assert_eq!(reflected_alpha(alpha, 256), alpha);
        }
    }

    #[test]
    fn colored_alpha_uses_two_separate_integer_divisions() {
        let (opaque, _) = converted_words(181, 36, 2, 255);
        assert!(opaque < 512);
        let (partial, _) = converted_words(23, 239, 175, 17);
        assert!(partial >= 4014);
        assert_eq!(converted_words(0, 0, 0, 0), (4096, 4096));
        assert_eq!(converted_words(255, 255, 255, 255), (4096, 0));
    }

    #[test]
    fn radius_termination_preserves_unfilled_corner_words() {
        assert_eq!(screen(7, false).0[0], 0);
        assert_eq!(screen(9, false).0[0], 0);
        assert!(screen(8, false).0[0] > 0);
        assert!(screen(6, false).0[0] > 0);
    }
}
