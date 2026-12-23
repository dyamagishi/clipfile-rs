//! Measured noise screens and their generated density mappings.

use crate::{LayerToneEffect, RasterImage};
use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};

mod basis;

#[derive(Clone, Copy, PartialEq)]
struct Parameters {
    x: f32,
    y: f32,
    octave: f32,
}

fn parameters(effect: LayerToneEffect) -> Parameters {
    // Preserve the successive single-precision divisions and multiplication.
    // Folding this expression in double precision changes spatial samples.
    let value = 100.0_f32 / effect.noise_size_raw() as f32;
    let value = value * 40.0;
    let frequency = value / 255.0;
    let stretch = (effect.noise_coefficient_raw() + 10) as f32 / 10.0;
    let swapped = effect.angle_raw() % 180 > 89;
    let (x, y) = if swapped {
        (frequency, frequency / stretch)
    } else {
        (frequency / stretch, frequency)
    };
    let x = x.clamp(0.002, 0.998);
    let y = y.clamp(0.002, 0.998);
    Parameters {
        x,
        y,
        octave: if x > 0.99 && y > 0.99 { 1.5 } else { 1.0 },
    }
}

fn gradients() -> &'static [[f32; 2]; 256] {
    static GRADIENTS: OnceLock<[[f32; 2]; 256]> = OnceLock::new();
    GRADIENTS.get_or_init(|| {
        basis::GRADIENT_NUMERATORS
            .map(|direction| direction.map(|component| (f64::from(component) / 1_000_000.0) as f32))
    })
}

fn basic(x: f32, y: f32, gradients: &[[f32; 2]; 256]) -> f32 {
    let x = x + 65_536.0;
    let y = y + 65_536.0;
    let ix = x as i32;
    let iy = y as i32;
    let rx = x - ix as f32;
    let ry = y - iy as f32;
    let tx = (rx * rx) * rx.mul_add(-2.0, 3.0);
    let ty = (ry * ry) * ry.mul_add(-2.0, 3.0);
    let dot = |dx: u32, dy: u32| {
        let px = basis::PERMUTATION[(ix as u32).wrapping_add(dx) as usize & 255];
        let hash =
            basis::PERMUTATION[(u32::from(px) + (iy as u32).wrapping_add(dy) % 256) as usize & 255];
        let gradient = gradients[usize::from(hash)];
        (rx - dx as f32).mul_add(gradient[0], (ry - dy as f32) * gradient[1])
    };
    let a = dot(0, 0);
    let b = dot(1, 0);
    let c = dot(0, 1);
    let d = dot(1, 1);
    let top = tx.mul_add(b - a, a);
    let bottom = tx.mul_add(d - c, c);
    ty.mul_add(bottom - top, top)
}

fn value(x: f32, y: f32, octave: f32, gradients: &[[f32; 2]; 256]) -> f32 {
    // Preserve the successive single-precision operations even when the
    // admitted octave count produces a single sample.
    let mut sum = 0.0;
    let mut amplitude = 0.0;
    let mut scale = octave;
    while scale >= 1.0 {
        sum += basic(scale * x, scale * y, gradients) / scale;
        amplitude += 1.0 / scale;
        scale *= 0.5;
    }
    let normalized = (sum / amplitude) / 1.141_421_3_f32;
    (((normalized * 2.0) * 0.5) + 0.5).clamp(0.0, 1.0)
}

// A full UI range has too many parameter combinations to index directly.
// Cache the effective spatial frequencies and origin. Rotation affects the
// histogram only through the already selected stretch axis.
fn density(parameters: &Parameters, position: [f64; 2]) -> [u8; 256] {
    type Entry = ((Parameters, [f64; 2]), [u8; 256]);
    const CAPACITY: usize = 160;
    static CACHE: Mutex<VecDeque<Entry>> = Mutex::new(VecDeque::new());
    let key = (*parameters, position);
    {
        let cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, table)) = cache.iter().find(|(stored, _)| *stored == key) {
            return *table;
        }
    }
    // Build the histogram without blocking unrelated render jobs.
    let table = build_density(parameters, position);
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if !cache.iter().any(|(stored, _)| *stored == key) {
        if cache.len() == CAPACITY {
            cache.pop_front();
        }
        cache.push_back((key, table));
    }
    table
}

fn build_density(parameters: &Parameters, position: [f64; 2]) -> [u8; 256] {
    let gradients = gradients();
    let mut histogram = [0_u32; 256];
    for y in 0..512 {
        for x in 0..512 {
            let sample = value(
                ((f64::from(x) - position[0]) * f64::from(parameters.x)) as f32,
                ((f64::from(y) - position[1]) * f64::from(parameters.y)) as f32,
                parameters.octave,
                gradients,
            );
            histogram[(sample * 255.0) as usize] += 1;
        }
    }
    let mut cumulative = [0_u32; 256];
    let mut count = 0;
    for (sum, bin) in cumulative.iter_mut().zip(histogram) {
        count += bin;
        *sum = count;
    }
    let mut density = [0_u8; 256];
    density[255] = 255;
    for (input, mapped) in density.iter_mut().enumerate().take(255).skip(1) {
        // Compare the empirical CDF strictly, using exact integer ratios.
        *mapped = cumulative
            .iter()
            .position(|&sum| u64::from(sum) * 255 > input as u64 * 262_144)
            .unwrap_or(255) as u8;
    }
    density
}

pub(super) fn apply(image: &mut RasterImage, effect: LayerToneEffect, offset: (i64, i64)) {
    let parameters = parameters(effect);
    let position = effect.dot_position();
    let density_table = (!effect.linear_noise).then(|| density(&parameters, position));
    let gradients = gradients();
    // Coordinate rotation repeats each quarter turn; the stored angle still
    // determines which axis receives the stretch coefficient.
    let radians = f64::from(effect.angle_raw() % 90) * std::f64::consts::PI / 180.0;
    let (sine, cosine) = radians.sin_cos();
    let width = image.width() as usize;
    for (index, mut pixel) in image.rgba8_pixels_mut().unwrap().enumerate() {
        if pixel.a == 0 {
            continue;
        }
        // Far-outside offsets must follow placement's saturating coordinate
        // arithmetic, including on debug builds with overflow checks enabled.
        let x = offset.0.saturating_add((index % width) as i64) as f64 - position[0];
        let y = offset.1.saturating_add((index / width) as i64) as f64 - position[1];
        let u = x.mul_add(cosine, y * sine);
        let v = x.mul_add(-sine, y * cosine);
        let sample = value(
            (u * f64::from(parameters.x)) as f32,
            (v * f64::from(parameters.y)) as f32,
            parameters.octave,
            gradients,
        );
        let covered = |input: u8| {
            if let Some(table) = &density_table {
                i32::from(table[usize::from(input)]) > sample.mul_add(255.0, -0.5) as i32
            } else {
                linear_coverage(input, sample)
            }
        };
        let luma = (28 * u32::from(pixel.r) + 77 * u32::from(pixel.g) + 151 * u32::from(pixel.b))
            * 16
            / 255;
        let density = u32::from(pixel.a) * (4096 - luma) / 4096;
        let black = covered(density as u8);
        let visible = if effect.color_source_raw() == 1 {
            black
        } else {
            covered(pixel.a)
        };
        let color = if black { 0 } else { 255 };
        pixel.r = color;
        pixel.g = color;
        pixel.b = color;
        pixel.a = if visible { 255 } else { 0 };
    }
}

// The byte-input route starts laying ink at level two, then
// compares the lower edge of each rounded level to the screen.
fn linear_coverage(input: u8, sample: f32) -> bool {
    input == 255
        || (input > 1 && f64::from(sample) < linear_threshold(2 * u32::from(input) - 1, 510))
}

// Version 100 screens compare the signed noise directly, scaled by
// 1.5 around mid-gray. Convert that threshold to value()'s normalized
// range without quantizing a percentage or equalizing the histogram.
fn linear_threshold(input: u32, maximum: u32) -> f64 {
    let density = f64::from(input) / f64::from(maximum);
    if input == 0 || input == maximum {
        return density;
    }
    0.5 + (density - 0.5) / (1.5 * 1.141_421_3)
}

// The legacy constant fill compares against the octave-weighted sum.
// value() divides by its amplitude, so restore the octave factor in
// the threshold when both frequencies saturate.
fn fill_threshold(percent: u32, octave: f32) -> f64 {
    if percent == 0 || percent == 100 {
        return f64::from(percent) / 100.;
    }
    0.5 + (linear_threshold(percent, 100) - 0.5) * f64::from(octave)
}

pub(super) fn apply_specified_fill(
    image: &mut RasterImage,
    effect: LayerToneEffect,
    origin: (i64, i64),
) {
    let parameters = parameters(effect);
    let position = effect.dot_position();
    let threshold = if effect.linear_noise {
        fill_threshold(effect.specified_density_percent_raw(), parameters.octave)
    } else {
        let table = density(&parameters, position);
        // Native's constant-input route rounds the percentage to a byte before
        // querying the generated CDF. Its sample comparison remains floating
        // point, unlike the ordinary pixel-input route above.
        let input =
            (f64::from(effect.specified_density_percent_raw()) / 100.0 * 255.0 + 0.5) as usize;
        f64::from(table[input]) / 255.0
    };
    let radians = f64::from(effect.angle_raw() % 90) * std::f64::consts::PI / 180.0;
    let (sine, cosine) = radians.sin_cos();
    let gradients = gradients();
    let width = image.width() as usize;
    super::super::render_rows(image.rgba_samples_mut(), width, |dy, row| {
        for (dx, pixel) in row.iter_mut().enumerate() {
            let x = origin.0 as f64 + dx as f64 - position[0];
            let y = origin.1 as f64 + dy as f64 - position[1];
            let u = x.mul_add(cosine, y * sine);
            let v = x.mul_add(-sine, y * cosine);
            let sample = value(
                (u * f64::from(parameters.x)) as f32,
                (v * f64::from(parameters.y)) as f32,
                parameters.octave,
                gradients,
            );
            let black =
                effect.specified_density_percent_raw() == 100 || f64::from(sample) < threshold;
            *pixel = if black {
                [0, 0, 0, 255]
            } else {
                [255, 255, 255, 0]
            };
        }
    });
}

#[cfg(test)]
mod tests {
    use super::{basic, gradients};

    #[test]
    fn byte_screen_uses_half_level_boundaries() {
        use super::linear_coverage;
        assert!(!linear_coverage(1, 0.));
        assert!(linear_coverage(2, 0.));
        assert!(!linear_coverage(128, 0.5));
        assert!(linear_coverage(129, 0.5));
        assert!(linear_coverage(255, 1.));
    }

    #[test]
    fn linear_screen_preserves_midpoint_and_complementary_densities() {
        assert_eq!(super::linear_threshold(0, 100), 0.);
        assert_eq!(super::linear_threshold(100, 100), 1.);
        assert_eq!(super::linear_threshold(50, 100), 0.5);
        for (p, level) in [(5, 60.48), (30, 97.71), (40, 112.61)] {
            let threshold = super::linear_threshold(p, 100);
            assert!((threshold * 255. - level).abs() < 0.01);
            assert!((threshold + super::linear_threshold(100 - p, 100) - 1.).abs() < 1e-10);
        }
    }

    #[test]
    fn saturated_noise_fill_preserves_the_octave_weight() {
        let threshold = super::fill_threshold(60, 1.5);
        assert!((0.58759..0.58764).contains(&threshold));
        assert!((super::fill_threshold(40, 1.5) + threshold - 1.).abs() < 1e-10);
        assert_eq!(super::fill_threshold(0, 1.5), 0.);
        assert_eq!(super::fill_threshold(100, 1.5), 1.);
    }

    #[test]
    fn density_cache_distinguishes_origin_and_stretch() {
        let bands = super::Parameters {
            x: 0.007,
            y: 0.025,
            octave: 1.0,
        };
        let swapped = super::Parameters {
            x: bands.y,
            y: bands.x,
            ..bands
        };
        let origin = [0.; 2];
        let table = super::density(&bands, origin);
        assert!(table.is_sorted());
        assert_eq!((table[0], table[255]), (0, 255));
        assert_ne!(table, super::density(&bands, [13., -27.]));
        assert_ne!(table, super::density(&swapped, origin));
        assert_eq!(table, super::density(&bands, origin));
    }

    #[test]
    fn lattice_values_and_periodic_wrap_follow_the_gradient_noise_definition() {
        let gradients = gradients();
        for x in [-3, 0, 127, 255, 256] {
            for y in [-2, 0, 128, 256] {
                assert_eq!(basic(x as f32, y as f32, gradients), 0.0);
            }
        }
        for (x, y) in [(0.125, 0.75), (-2.25, 3.5), (255.5, 127.125)] {
            let sample = basic(x, y, gradients);
            assert_eq!(sample, basic(x + 256.0, y, gradients));
            assert_eq!(sample, basic(x, y + 256.0, gradients));
        }
    }
}
