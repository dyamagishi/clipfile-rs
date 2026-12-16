//! Specified-density tone fills use one lattice cell with no Bayer modulation.
use crate::{LayerToneEffect, RasterImage};

pub(in crate::render) fn apply(image: &mut RasterImage, effect: LayerToneEffect) {
    if effect.dot_shape_raw() == 7 {
        super::noise::apply_specified_fill(image, effect);
        return;
    }
    let (bx, by) = super::projected_basis(effect.screen_pitch(), effect.angle_raw());
    let screen = specified_circle(bx, by, effect.specified_density_percent_raw());
    let width = image.width() as usize;
    for (i, mut pixel) in image.rgba8_pixels_mut().unwrap().enumerate() {
        let black = screen.at((i % width) as i64, (i / width) as i64);
        pixel.r = if black { 0 } else { 255 };
        pixel.g = pixel.r;
        pixel.b = pixel.r;
        pixel.a = if black { 255 } else { 0 };
    }
}

// At 600 dpi / 5 LPI the projected side is at most ceil(120√2 + 1).
// Store one bit per cell position, including the rotated bounding box.
const FILL_SIDE: usize = 171;
const FILL_WORDS: usize = (FILL_SIDE * FILL_SIDE).div_ceil(64);

struct FillScreen {
    bx: i64,
    by: i64,
    black: [u64; FILL_WORDS],
}

impl FillScreen {
    fn at(&self, x: i64, y: i64) -> bool {
        let (bx, by) = (self.bx, self.by);
        let area = bx * bx + by * by;
        let u = (x * bx + y * by).div_euclid(area);
        let v = (y * bx - x * by).div_euclid(area);
        let mut x = x - u * bx + v * by;
        let y = y - u * by - v * bx;
        if bx == 0 && x == 0 {
            x = -by;
        }
        let index = y as usize * FILL_SIDE + (x + by) as usize;
        self.black[index / 64] & (1u64 << (index % 64)) != 0
    }
}

// Solid circles choose a fresh radius for the whole cell. The scan stops
// at the requested count, even if several points share the limiting radius.
fn specified_circle(bx: i32, by: i32, percent: u32) -> FillScreen {
    let area = bx * bx + by * by;
    let wanted = (area as usize * percent as usize + 50) / 100;
    // Measured transitions where a radial shell stays intact instead of
    // splitting at the quota. Key by projected cell and rounded count so
    // equivalent pitches and quarter turns use the same geometry. Keep
    // the exact squared distance here, even for a wide print cell.
    let (wanted, step) = match (bx, by, wanted) {
        (3, 3, 12) | (28, 28, 627) => (wanted - 1, 1),
        (10, 0, 68) | (0, 10, 68) => (wanted + 1, 1),
        _ => (wanted, bx + by + 1),
    };
    let mut screen = FillScreen {
        bx: bx.into(),
        by: by.into(),
        black: [0; FILL_WORDS],
    };
    if wanted == 0 {
        return screen;
    }
    // Tenths keep symmetric distances equal around the +0.1 cell offset.
    // In the smallest cells a majority of black spots leaves symmetric
    // edge positions tied. Preserve the scan order across these ties.
    let bias = i32::from(area > 9 || 2 * wanted <= area as usize);
    let distance = |x: i32, y: i32| (5 * x - bias).pow(2) + (5 * y - bias).pow(2);
    let cell = || {
        (0..bx + by).flat_map(|y| {
            (-by..bx).filter_map(move |x| {
                let inside = bx == 0
                    || (0..area).contains(&(x * bx + y * by))
                        && (0..area).contains(&(y * bx - x * by));
                inside.then_some((x, y))
            })
        })
    };
    // Sweep in hundredths of the inclusive width of the rotated
    // bounding box. Points reached in the same step share a rank.
    // After contact on small diagonal cells, all sites except the
    // lattice vertex compete in scan order. The vertex fills last.
    let contact = bx == by && bx <= 3 && wanted * 4 >= 3 * area as usize;
    let rank = |(x, y): (i32, i32)| {
        if contact {
            i32::from(x == 0 && y == 0)
        } else {
            distance(2 * x - bx + by, 2 * y - bx - by) / step
        }
    };
    // Find the smallest squared radius that covers enough points. This
    // avoids storing a list of coordinates and ranks for large print dots.
    let (mut low, mut high) = cell()
        .map(rank)
        .fold((i32::MAX, i32::MIN), |(lo, hi), r| (lo.min(r), hi.max(r)));
    while low < high {
        let mid = low + (high - low) / 2;
        if cell().filter(|&p| rank(p) <= mid).take(wanted).count() >= wanted {
            high = mid;
        } else {
            low = mid + 1;
        }
    }
    for (x, y) in cell().filter(|&p| rank(p) <= low).take(wanted) {
        let index = y as usize * FILL_SIDE + (x + by) as usize;
        screen.black[index / 64] |= 1u64 << (index % 64);
    }
    screen
}

#[cfg(test)]
mod tests {
    #[test]
    fn specified_circle_rounds_cell_coverage_without_dithering() {
        for b in [2, 7] {
            for density in 0..=100 {
                let screen = super::specified_circle(b, b, density);
                let period = i64::from(2 * b);
                let mut count = 0;
                for y in 0..period {
                    for x in 0..period {
                        count += i32::from(screen.at(x, y));
                        assert_eq!(screen.at(x, y), screen.at(x + period / 2, y + period / 2));
                    }
                }
                assert_eq!(count, 2 * ((2 * b * b * density as i32 + 50) / 100));
            }
        }
    }

    #[test]
    fn dense_print_fill_keeps_the_axial_points_past_dot_contact() {
        let screen = super::specified_circle(7, 7, 75);
        assert!(screen.at(0, 12) && screen.at(5, 7));
        assert!(!screen.at(11, 3));
        let tiny = super::specified_circle(2, 2, 75);
        assert!(!tiny.at(0, 0) && !tiny.at(0, 3));
        assert!(tiny.at(3, 1));
    }

    #[test]
    fn small_diagonal_fills_gain_an_axial_pair_before_contact() {
        for (percent, expected) in [(60, 11), (64, 11), (67, 11), (68, 11), (70, 13), (71, 13)] {
            let screen = super::specified_circle(3, 3, percent);
            let black = (0..6)
                .map(|y| (0..6).filter(|&x| screen.at(x, y)).count())
                .sum::<usize>();
            assert_eq!(black, 2 * expected);
            assert_eq!(screen.at(-2, 3), screen.at(0, 1));
            assert_eq!(screen.at(0, 1), expected == 13);
        }
        for percent in [75, 80] {
            let screen = super::specified_circle(3, 3, percent);
            assert!(!screen.at(0, 0) && !screen.at(0, 4));
            assert!(screen.at(-1, 4) && screen.at(0, 1));
        }
    }

    #[test]
    fn axis_print_dot_adds_the_symmetric_pair_together() {
        for (percent, expected) in [(67, 67), (68, 69), (69, 69)] {
            let screen = super::specified_circle(10, 0, percent);
            let black = (0..10)
                .map(|y| (0..10).filter(|&x| screen.at(x, y)).count())
                .sum::<usize>();
            assert_eq!(black, expected);
            assert_eq!(screen.at(1, 3), screen.at(3, 1));
            assert_eq!(screen.at(1, 3), expected == 69);
        }
    }

    #[test]
    fn complete_print_shell_excludes_the_next_radius() {
        let screen = super::specified_circle(28, 28, 40);
        for y in 0i64..56 {
            for x in -28i64..28 {
                if x.abs() + (y - 28).abs() < 28 {
                    let distance = (10 * x - 1).pow(2) + (10 * (y - 28) - 1).pow(2);
                    assert_eq!(screen.at(x, y), distance < 20000);
                }
            }
        }
    }

    #[test]
    fn tiny_axis_fill_breaks_symmetric_ties_in_scan_order() {
        let half = super::specified_circle(3, 0, 50);
        assert!(!half.at(0, 0));
        assert!(half.at(1, 0) && half.at(2, 0));
        assert!(half.at(0, 1) && half.at(1, 1) && half.at(2, 1));
        assert!((0..3).all(|x| !half.at(x, 2)));
    }

    #[test]
    fn print_radius_steps_include_tied_candidates_in_row_order() {
        let screen = super::specified_circle(44, 44, 18);
        // Both squared distances fall in the same 0.88-wide radius step.
        // The earlier row wins even though its point is slightly farther.
        assert!(screen.at(15, 43));
        assert!(!screen.at(5, 58));
    }

    #[test]
    fn largest_diagonal_fill_uses_the_rounded_pitch() {
        let screen = super::specified_circle(85, 85, 40);
        let black = (0..170)
            .map(|y| (0..170).filter(|&x| screen.at(x, y)).count())
            .sum::<usize>();
        assert_eq!(black, 170 * 170 * 40 / 100);
        assert!(screen.at(0, 85));
        assert!(!screen.at(0, 0));
    }

    #[test]
    fn all_supported_projections_tile_without_gaps() {
        for pitch in [3., 4.5, 6., 10., 14.4, 20.] {
            for angle in 0..90 {
                let (bx, by) = super::super::projected_basis(pitch, angle);
                let full = super::specified_circle(bx, by, 100);
                for y in -1..=bx + by {
                    for x in -by..=bx {
                        assert!(full.at(x.into(), y.into()), "basis {bx},{by} at {x},{y}");
                    }
                }
            }
        }
    }
}
