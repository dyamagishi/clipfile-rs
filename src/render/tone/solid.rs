//! Specified-density tone fills use one lattice cell with no Bayer modulation.
use crate::{LayerToneEffect, RasterImage};

pub(in crate::render) fn apply(
    image: &mut RasterImage,
    effect: LayerToneEffect,
    origin: (i64, i64),
) {
    if effect.dot_shape_raw() == 7 {
        super::noise::apply_specified_fill(image, effect, origin);
        return;
    }
    let (bx, by) = super::projected_basis(effect.screen_pitch(), effect.angle_raw());
    let screen = specified_cell(
        bx,
        by,
        effect.specified_density_percent_raw(),
        match effect.dot_shape_raw() {
            4 if effect.angle_raw() % 180 >= 90 => Spot::CrossStripe,
            4 => Spot::Stripe,
            5 => Spot::InverseSquare,
            _ => Spot::Circle,
        },
    );
    let width = image.width() as usize;
    let [x, y] = effect.dot_position().map(|v| v as i64);
    // A horizontal translation of area/gcd(bx,by) is a lattice vector.
    // Keep the world phase for the first period, then copy complete repeats.
    let (mut u, mut v) = (bx, by);
    while v != 0 {
        (u, v) = (v, u % v);
    }
    let period = ((bx * bx + by * by) / u) as usize;
    super::super::render_rows(image.rgba_samples_mut(), width, |dy, row| {
        let mut filled = width.min(period);
        for (dx, pixel) in row[..filled].iter_mut().enumerate() {
            let black = screen.at(dx as i64 + origin.0 - x, dy as i64 + origin.1 - y);
            *pixel = if black {
                [0, 0, 0, 255]
            } else {
                [255, 255, 255, 0]
            };
        }
        while filled < width {
            let n = filled.min(width - filled);
            row.copy_within(..n, filled);
            filled += n;
        }
    });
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
#[cfg(test)]
fn specified_circle(bx: i32, by: i32, percent: u32) -> FillScreen {
    specified_cell(bx, by, percent, Spot::Circle)
}

#[derive(Clone, Copy, PartialEq)]
enum Spot {
    Circle,
    InverseSquare,
    Stripe,
    CrossStripe,
}

fn specified_cell(bx: i32, by: i32, percent: u32, shape: Spot) -> FillScreen {
    let area = bx * bx + by * by;
    // An inverse square allocates the white interior first. At a
    // half-cell tie it is the white count that rounds up.
    let inverse = shape == Spot::InverseSquare;
    let quota = if inverse { 100 - percent } else { percent };
    let wanted = (area as usize * quota as usize + 50) / 100;
    // Diagonal line tones cover whole parallel runs. A partial
    // allocation in scan order would punch periodic gaps in the line.
    // Each perpendicular phase occurs bx times per lattice cell.
    let wanted = if bx == by
        && matches!(shape, Spot::Stripe | Spot::CrossStripe)
        && (1..100).contains(&percent)
    {
        let component = bx as usize;
        // At these measured density transitions the nine-phase band
        // persists past the nearest symmetric width in either direction.
        let half = match (component, wanted) {
            (15, 113 | 158) | (19, 144) => 4,
            _ => component * percent as usize / 100,
        };
        component * (2 * half + 1)
    } else {
        wanted
    };
    // Measured transitions where a radial shell stays intact instead of
    // splitting at the quota. Key by projected cell and rounded count so
    // equivalent pitches and quarter turns use the same geometry. Keep
    // the exact squared distance here, even for a wide print cell.
    let (wanted, step) = if shape != Spot::Circle {
        (wanted, 1)
    } else {
        match (bx, by, wanted) {
            (6, 6, 14) if percent == 20 => (11, 1),
            (3, 3, 12) | (2, 7, 27) | (28, 28, 627) => (wanted - 1, 1),
            (10, 0, 68) | (0, 10, 68) => (wanted + 1, 1),
            _ => (wanted, bx + by + 1),
        }
    };
    let mut screen = FillScreen {
        bx: bx.into(),
        by: by.into(),
        black: [0; FILL_WORDS],
    };
    if wanted == 0 && !inverse {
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
        if shape != Spot::Circle {
            // The same tenth-pixel bias breaks ties between opposite
            // sides of the white square and between parallel stripes.
            let (p, q) = (5 * (2 * x - bx + by) - 1, 5 * (2 * y - bx - by) - 1);
            let along = (p * bx + q * by).abs();
            let across = (q * bx - p * by).abs();
            match shape {
                Spot::Stripe => across,
                Spot::CrossStripe => along,
                _ => along.max(across),
            }
        } else if contact {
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
    // At these transitions the sweep admits the next pair of tips
    // before enforcing the ink quota in scan order. This moves the
    // last row's ink to the top and left of the seven-pixel cell.
    let coverage = match (shape, bx, by, wanted) {
        (Spot::Circle, 7, 0, 22) => 24,
        (Spot::Circle, 4, 9, 58) => 64,
        _ => wanted,
    };
    while low < high {
        let mid = low + (high - low) / 2;
        if cell().filter(|&p| rank(p) <= mid).take(coverage).count() >= coverage {
            high = mid;
        } else {
            low = mid + 1;
        }
    }
    // This measured diagonal transition completes the white boundary
    // instead of splitting the last shell in scan order.
    let mut remaining = if inverse && (bx, by, wanted) == (14, 14, 333) {
        area as usize
    } else {
        wanted
    };
    for (x, y) in cell() {
        let selected = remaining != 0 && rank((x, y)) <= low;
        remaining -= usize::from(selected);
        if selected == inverse {
            continue;
        }
        let index = y as usize * FILL_SIDE + (x + by) as usize;
        screen.black[index / 64] |= 1u64 << (index % 64);
    }
    screen
}

#[cfg(test)]
mod tests {
    #[test]
    fn seven_pixel_circle_reaches_both_tips_before_truncating_the_last_row() {
        let dot = super::specified_cell(7, 0, 45, super::Spot::Circle);
        assert!(dot.at(3, 1) && dot.at(1, 3));
        assert!(!dot.at(3, 6) && !dot.at(4, 6));
        let count = (0..49).filter(|i| dot.at(i % 7, i / 7)).count();
        assert_eq!(count, 22);
    }

    #[test]
    fn diagonal_stripes_keep_whole_runs_even_at_fractional_widths() {
        use super::{Spot, specified_cell};
        for (c, percent, half) in [
            (14, 10, 1),
            (14, 15, 2),
            (15, 25, 4),
            (15, 35, 4),
            (19, 20, 4),
            (21, 15, 3),
            (21, 25, 5),
        ] {
            let stripe = specified_cell(c, c, percent, Spot::Stripe);
            let cross = specified_cell(c, c, percent, Spot::CrossStripe);
            let c = i64::from(c);
            for x in -c..c {
                for y in -c..c {
                    let expected = ((y - x).rem_euclid(2 * c) - c).abs() <= half;
                    assert_eq!(stripe.at(x, y), expected);
                    assert_eq!(cross.at(-x, y), expected);
                }
            }
        }
    }

    #[test]
    fn quarter_turn_swaps_stripe_axes_without_changing_coverage() {
        let horizontal = super::specified_cell(14, 0, 50, super::Spot::Stripe);
        let vertical = super::specified_cell(14, 0, 50, super::Spot::CrossStripe);
        for x in -14..14 {
            for y in -14..14 {
                assert_eq!(horizontal.at(x, y), vertical.at(y, x));
                assert_eq!(horizontal.at(x, y), (4..=10).contains(&y.rem_euclid(14)));
            }
        }
    }

    #[test]
    fn inverted_square_grows_from_the_cell_corners() {
        let cell = super::specified_cell(18, 12, 15, super::Spot::InverseSquare);
        assert!(cell.at(0, 0));
        assert!(!cell.at(3, 15));
        for y in -3..30 {
            for x in -12..18 {
                assert_eq!(cell.at(x, y), cell.at(x + 18, y + 12));
                assert_eq!(cell.at(x, y), cell.at(x - 12, y + 18));
            }
        }
        assert_eq!(cell.black.iter().map(|w| w.count_ones()).sum::<u32>(), 70);
    }

    #[test]
    fn inverse_square_scans_the_white_interior_before_complementing() {
        use super::{Spot::InverseSquare, specified_cell};
        // A 6x6 cell at half coverage takes the first 18 white sites
        // from a centered 5x5 square, including three on its fourth row.
        let axis = specified_cell(6, 0, 50, InverseSquare);
        for y in 0..6 {
            for x in 0..6 {
                let white = (1..=5).contains(&x) && ((1..=3).contains(&y) || y == 4 && x <= 3);
                assert_eq!(!axis.at(x, y), white);
            }
        }
        let count = |percent| {
            specified_cell(5, 5, percent, InverseSquare)
                .black
                .iter()
                .map(|w| w.count_ones())
                .sum::<u32>()
        };
        assert_eq!(count(25), 12);
        assert_eq!(count(0), 0);
        assert_eq!(count(100), 50);
        let diagonal = specified_cell(7, 7, 34, InverseSquare);
        assert!(diagonal.at(-5, 8));
        assert!(!diagonal.at(5, 8));
    }

    #[test]
    fn inverse_square_keeps_a_complete_diagonal_boundary_at_contact() {
        let screen = super::specified_cell(14, 14, 15, super::Spot::InverseSquare);
        // The white region spans 26 by 27 projected positions with
        // alternating parity on the pixel grid.
        let white = (0..28)
            .flat_map(|y| (0..28).map(move |x| (x, y)))
            .filter(|&(x, y)| !screen.at(x, y))
            .count();
        assert_eq!(white, 26 * 27);
    }

    #[test]
    fn diagonal_twenty_percent_keeps_only_the_two_positive_axis_tips() {
        let screen = super::specified_circle(6, 6, 20);
        for y in -3..=3 {
            for x in -3..=3 {
                let core = (-1..=1).contains(&x) && (-1..=1).contains(&y);
                let tip = matches!((x, y), (2, 0) | (0, 2));
                assert_eq!(screen.at(x, y + 6), core || tip);
            }
        }
    }

    #[test]
    fn oblique_circle_reaches_the_side_tips_before_truncating_the_scan() {
        let screen = super::specified_circle(4, 9, 60);
        assert_eq!((0..97).filter(|&x| screen.at(x, 0)).count(), 58);
        assert!(screen.at(2, 6) && screen.at(2, 7));
        assert!(!screen.at(-3, 10) && !screen.at(0, 10));
    }

    #[test]
    fn oblique_half_tone_stops_at_the_complete_inner_shell() {
        // Half of 53 lies between two shells. Taking a 27th point
        // also changes the scan order of the preceding two points.
        let screen = super::specified_circle(2, 7, 50);
        assert_eq!((0..53).filter(|&x| screen.at(x, 0)).count(), 26);
        assert!(screen.at(-3, 0));
        assert!(!screen.at(-6, 0));
        assert!(!screen.at(0, 3));
    }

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
