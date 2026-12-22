//! Procedural circular screens for raster and print resolutions.
use super::WorkingSet;
use crate::{LayerToneEffect, RasterImage, Result};

mod geometric;
mod noise;
mod outline;
mod rotated;

mod solid;
pub(super) use solid::apply as apply_specified_fill;

// Keep the fractional pitch until the rotated basis is rounded.
fn projected_basis(pitch: f64, angle: u32) -> (i32, i32) {
    let radians = f64::from(angle % 90) * std::f64::consts::PI / 180.0;
    let (sin, cos) = radians.sin_cos();
    ((pitch * cos + 0.5) as i32, (pitch * sin + 0.5) as i32)
}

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

// Diagonal cells through (14,14) use ordered point assignment and a
// Bayer repeat. Larger cells follow the radial transfer directly.
const MAX_SMALL_COMPONENT: i32 = 14;
const MAX_BASE_PERIOD: usize = MAX_SMALL_COMPONENT as usize * 2;
const MAX_PERIOD: usize = 2 * MAX_BASE_PERIOD;
const MAX_POINTS: usize = MAX_BASE_PERIOD * MAX_BASE_PERIOD / 2;

fn basis(pitch: f64, diagonal: bool) -> (i32, i32) {
    if diagonal {
        let c = (pitch * std::f64::consts::FRAC_1_SQRT_2).round() as i32;
        (c, c)
    } else {
        (pitch.round() as i32, 0)
    }
}

// In diagonal line screens the perpendicular phase spans a full
// period over two projected components. A quarter turn exchanges axes.
fn stripe_threshold(x: i64, y: i64, component: i64, cross: bool) -> i32 {
    let phase = if cross { x + y } else { y - x };
    let distance = (phase.rem_euclid(2 * component) - component).abs();
    4096 - ((distance * 4096 + component / 2) / component) as i32
}

fn print_screen(component: i32, working: &mut WorkingSet) -> Result<Vec<i32>> {
    let period = 2 * component;
    working.charge((period * period) as u64 * size_of::<i32>() as u64)?;
    let mut table = Vec::with_capacity((period * period) as usize);
    // With the native +0.1 offset a half-cell tie belongs to the lower
    // center. Alternating centers are black dots and white holes.
    let axis = |p: i32| {
        let center = (p + (component - 1) / 2) / component;
        let delta = (f64::from(p - center * component) - 0.1) / f64::from(component);
        (center, delta.abs())
    };
    let half = 2047.;
    // Measured in density words per squared cell radius. The exact
    // mathematical area coefficient (2047 * pi) misses transitions in
    // large screens. The edge sweep starts at the nearest whole word.
    const AREA_GAIN: f64 = 6_430.837_4;
    const PROJECTION: f64 = (7071.0 / 10000.0) * std::f64::consts::SQRT_2;
    let contact = (AREA_GAIN / 4.).round();
    for y in 0..period {
        let (cy, dy) = axis(y);
        for x in 0..period {
            let (cx, dx) = axis(x);
            // At half the cell width the circle meets the square. Beyond
            // contact, interpolate by the angle swept along its edge.
            let hole = (cx + cy) % 2 == 0;
            // At the positive half-cell corner a dot switches precisely
            // at half density. The opposite (white) corner still uses the
            // swept angle. Only even components have exact half-cell ties.
            if !hole
                && 2 * (x - cx * component) == component
                && 2 * (y - cy * component) == component
            {
                table.push(2049);
                continue;
            }
            // Project from the nearest black dot, including when the
            // sample lies in the neighboring white hole. The diagonal
            // projection is measured at four decimal places. Scaling a
            // hole about its own center loses the angular dependence.
            let major = dx.max(dy);
            let minor = dx.min(dy) * PROJECTION;
            let along = if hole {
                1.0 - (1.0 - major) * PROJECTION
            } else {
                major * PROJECTION
            };
            let squared = along * along + minor * minor;
            let level = if squared <= 0.25 {
                squared * AREA_GAIN
            } else {
                let radius = squared.sqrt();
                contact + (half - contact) * (0.5 / radius).acos() / std::f64::consts::FRAC_PI_4
            } as i32;
            table.push(if hole { 2 + level } else { 4096 - level });
        }
    }
    Ok(table)
}

fn small_screen(bx: i32, by: i32) -> ([i32; MAX_PERIOD * MAX_PERIOD], usize) {
    let diagonal = by != 0;
    let area = bx * bx + by * by;
    debug_assert!(area as usize <= MAX_POINTS);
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
    working: &mut WorkingSet,
) -> Result<()> {
    apply_screen(image, effect, offset, opacity, working, false)
}

// A gray watercolor cache quantizes ink coverage, not brightness.
// These differ by one Q12 unit even for equal R, G and B values.
fn gray_words(gray: u8, alpha: u8) -> (i32, i32) {
    let ink = (255 - i32::from(gray)) * 4096 / 255;
    let alpha = i32::from(alpha);
    (4096 - alpha * ink / 255, 4096 - alpha * 4096 / 255)
}

pub(super) fn apply_screen(
    image: &mut RasterImage,
    effect: LayerToneEffect,
    offset: (i64, i64),
    opacity: u32,
    working: &mut WorkingSet,
    gray_cache: bool,
) -> Result<()> {
    if opacity != 256 {
        for mut pixel in image.rgba8_pixels_mut().unwrap() {
            pixel.a = reflected_alpha(pixel.a, opacity);
        }
    }
    if effect.dot_shape_raw() == 7 {
        noise::apply(image, effect, offset);
        return Ok(());
    }
    let stripe = effect.dot_shape_raw() == 4
        && effect.angle_raw() % 90 == 45
        && effect.screen_pitch() >= 21.;
    if !stripe && (effect.dot_shape_raw() != 1 || !effect.angle_raw().is_multiple_of(45)) {
        rotated::apply(image, effect, offset);
        return Ok(());
    }
    let (bx, by) = basis(effect.screen_pitch(), effect.angle_raw() % 90 == 45);
    let use_print_screen = bx == by && bx > MAX_SMALL_COMPONENT;
    let small;
    let large;
    let (thresholds, period): (&[i32], usize) = if stripe {
        (&[], (2 * bx) as usize)
    } else if use_print_screen {
        large = print_screen(bx, working)?;
        (&large, (2 * bx) as usize)
    } else {
        small = small_screen(bx, by);
        (&small.0, small.1)
    };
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
        let threshold = if stripe {
            stripe_threshold(
                x as i64,
                y as i64,
                i64::from(bx),
                effect.angle_raw() % 180 >= 90,
            )
        } else {
            thresholds[y * period + x]
        };
        let (gray, alpha_gray) = if gray_cache {
            gray_words(pixel.r, pixel.a)
        } else {
            converted_words(pixel.r, pixel.g, pixel.b, pixel.a)
        };
        let black = gray == 0 || gray < threshold;
        let visible =
            (pixel.a == 255 || alpha_gray < threshold) && (effect.color_source_raw() == 0 || black);
        let value = if black { 0 } else { 255 };
        pixel.r = value;
        pixel.g = value;
        pixel.b = value;
        pixel.a = if visible { 255 } else { 0 };
    }
    if use_print_screen {
        working.release(std::mem::size_of_val(thresholds) as u64);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::small_screen;
    #[test]
    fn diagonal_stripes_repeat_and_turn_at_a_quarter_rotation() {
        let sample = |x, y| super::stripe_threshold(x, y, 15, false);
        assert_eq!(sample(0, 0), 0);
        assert_eq!(sample(0, 15), 4096);
        for x in -32..32 {
            assert_eq!(sample(x, 7), sample(x + 30, 7));
            assert_eq!(sample(x, 7), sample(x + 1, 8));
            assert_eq!(sample(x, 7), super::stripe_threshold(-x, 7, 15, true));
        }
    }

    #[test]
    fn gray_cache_quantizes_ink_before_alpha() {
        let (gray, visibility) = super::gray_words(27, 58);
        let (rgb, rgb_visibility) = super::converted_words(27, 27, 27, 58);
        assert_eq!((gray, rgb), (3264, 3263));
        assert_eq!(visibility, rgb_visibility);
        assert_eq!(super::gray_words(0, 255), (0, 0));
        assert_eq!(super::gray_words(255, 255), (4096, 0));
    }

    use super::{WorkingSet, converted_words, reflected_alpha};

    #[test]
    fn diagonal_projection_precedes_pitch_rounding() {
        for frequency in [15., 20.] {
            assert_eq!(super::basis(72. / frequency, true), (3, 3));
        }
    }

    #[test]
    fn large_circular_thresholds_alternate_dots_and_holes_without_dithering() {
        let mut work = WorkingSet {
            limit: u64::MAX,
            ..Default::default()
        };
        let cell = super::print_screen(17, &mut work).unwrap();
        assert_eq!(cell.len(), 34 * 34);
        assert_eq!(work.current, 34 * 34 * 4);
        // Before contact, near contact, and after contact with both edges.
        for (x, y, value) in [(1, 1, 38), (5, 7, 1595), (8, 8, 2004), (18, 3, 3891)] {
            assert_eq!(cell[y * 34 + x], value);
            assert_eq!(cell[x * 34 + y], value);
            assert_eq!(cell[((y + 17) % 34) * 34 + (x + 17) % 34], value);
        }
        // Projected pitch 15 has a one-word boundary at (-5,-1) in a dot.
        let other = super::print_screen(15, &mut work).unwrap();
        assert_eq!(other[29 * 30 + 10], 3319);
    }

    #[test]
    fn equal_distances_split_only_when_projected_from_an_adjacent_dot() {
        let mut work = WorkingSet {
            limit: u64::MAX,
            ..Default::default()
        };
        let cell = super::print_screen(15, &mut work).unwrap();
        // Both squared distances are 54.02 before projection. For holes
        // the distance along the major axis to the nearest dot differs.
        let at = |dx: i32, dy: i32, center: i32| {
            let x = (center + dx).rem_euclid(30);
            let y = dy.rem_euclid(30);
            cell[(y * 30 + x) as usize]
        };
        assert_eq!(at(-6, -4, 0), 1545);
        assert_eq!(at(-7, 2, 0), 1546);
        assert_eq!(at(-6, -4, 15), at(-7, 2, 15));
        assert_eq!(at(-6, -4, 15), 2553);
    }

    #[test]
    fn large_screen_density_boundaries_use_projected_area_then_edge_angle() {
        let mut work = WorkingSet {
            limit: u64::MAX,
            ..Default::default()
        };
        let cell = super::print_screen(28, &mut work).unwrap();
        // Before and after the radius reaches the side of the cell.
        assert_eq!(cell[9 * 56 + 47], 1330);
        assert_eq!(cell[14 * 56 + 9], 1922);
        let large = super::print_screen(170, &mut work).unwrap();
        assert_eq!(large[27 * 340 + 134], 3646);
        assert_eq!(large[59 * 340], 773);
    }

    #[test]
    fn half_cell_ties_switch_only_the_dot_at_half_density() {
        let mut work = WorkingSet {
            limit: u64::MAX,
            ..Default::default()
        };
        for component in [16, 18, 20, 24, 28] {
            let table = super::print_screen(component, &mut work).unwrap();
            let half = (component / 2) as usize;
            let stride = 4 * half;
            assert_eq!(table[half * stride + 3 * half], 2049);
            assert_eq!(table[3 * half * stride + half], 2049);
            assert!(table[half * stride + half] < 2049);
            assert!(table[half * stride + 3 * half - 1] > 2049);
        }
    }

    #[test]
    fn large_print_screen_respects_workspace_limit_before_allocation() {
        let mut work = WorkingSet {
            limit: 340 * 340 * 4 - 1,
            ..Default::default()
        };
        assert!(matches!(
            super::print_screen(170, &mut work),
            Err(crate::Error::LimitExceeded { .. })
        ));
        assert_eq!((work.current, work.peak), (0, 0));
    }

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
        assert_eq!(small_screen(7, 0).0[0], 0);
        assert_eq!(small_screen(9, 0).0[0], 0);
        assert!(small_screen(8, 0).0[0] > 0);
        assert!(small_screen(6, 0).0[0] > 0);
    }
}
