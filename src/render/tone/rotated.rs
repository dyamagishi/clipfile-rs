//! Finite circular-screen rasters and their periodic neighbor traversal.

use crate::{LayerToneEffect, RasterImage};

use super::geometric::{self, MAX_POINTS as POINTS};
use super::{Point, converted_words, density_words, outline};

// At 600 dpi / 60 lpi the projected components can sum to 15.
const SIDE: usize = 30;
const PIXELS: usize = SIDE * SIDE;

struct Screen {
    values: [i32; PIXELS],
    right: [usize; PIXELS],
    down: [usize; PIXELS],
    width: i32,
    bx: i32,
    by: i32,
    period: i64,
}

fn bayer(side: i32) -> [[i32; 4]; 4] {
    let pair = |x: i32, y: i32| ((x ^ y) << 1) | y;
    let mut ranks = [[0; 4]; 4];
    let mut used = 0_u16;
    for y in 0..side {
        for x in 0..side {
            let rank = if side == 2 {
                pair(x, y)
            } else {
                4 * pair(x & 1, y & 1) + pair(x >> 1, y >> 1)
            };
            ranks[y as usize][x as usize] = rank;
            if rank < side * side {
                used |= 1 << rank;
            }
        }
    }
    for row in &mut ranks[..side as usize] {
        for rank in &mut row[..side as usize] {
            if *rank >= side * side {
                *rank = used.trailing_ones() as i32;
                used |= 1 << *rank;
            }
        }
    }
    ranks
}

fn cell(bx: i32, by: i32, shape: u32) -> ([Point; POINTS], [[i32; 2]; POINTS], usize) {
    let cx = f64::from(bx - by) / 2.0;
    let cy = f64::from(bx + by) / 2.0;
    let corners = [
        (-cx, -cy),
        (f64::from(bx) - cx, f64::from(by) - cy),
        (cx, cy),
        (-f64::from(by) - cx, f64::from(bx) - cy),
    ];
    let vertices = [[by, -bx], [bx, by], [-by, bx], [-bx, -by]];
    let mut points = [Point {
        inner: false,
        radial: 0.0,
        hole: 0.0,
        word: 4097,
        u: 0,
        v: 0,
    }; POINTS];
    let mut coordinates = [[0; 2]; POINTS];
    let mut count = 0;
    let rising = f64::from(by) / f64::from(bx);
    let falling = -f64::from(bx) / f64::from(by);
    for y in 0..bx + by {
        for x in -by..bx {
            let p = f64::from(x) - cx;
            let q = f64::from(y) - cy;
            // Fused slope tests preserve the raster's periodic border points.
            // Counting mathematical area instead changes density and dither.
            let inside = if bx == 0 {
                (-by..0).contains(&x)
            } else if by == 0 {
                (0..bx).contains(&x)
            } else {
                q >= rising.mul_add(p + cx, -cy)
                    && q < rising.mul_add(p - cx, cy)
                    && q >= falling.mul_add(p + cx, -cy)
                    && q < falling.mul_add(p - cx, cy)
            };
            if !inside {
                continue;
            }
            let px = 2 * x - bx + by;
            let py = 2 * y - bx - by;
            let inner = (0..4).all(|index| {
                let [ax, ay] = vertices[index];
                let [ex, ey] = vertices[(index + 1) % 4];
                let (dx, dy) = (ex - ax, ey - ay);
                let cross = dx * (py - ay) - dy * (px - ax);
                if dx > 0 || dx == 0 && dy < 0 {
                    cross >= 0
                } else {
                    cross > 0
                }
            });
            let mut hole = f64::INFINITY;
            for (hx, hy) in corners {
                let (dx, dy) = (p - hx - 0.1, q - hy - 0.1);
                hole = hole.min(dx * dx + dy * dy);
            }
            points[count] = Point {
                inner,
                radial: (p - 0.1) * (p - 0.1) + (q - 0.1) * (q - 0.1),
                hole,
                word: 4097,
                u: 0,
                v: 0,
            };
            coordinates[count] = [x, y];
            count += 1;
        }
    }
    match shape {
        1 => density_words(&mut points[..count], count as i32, bx + by),
        6 => geometric::ellipse(&mut points[..count], &coordinates[..count], bx, by),
        8..=24 => outline::assign(&mut points[..count], &coordinates[..count], bx, by, shape),
        _ => geometric::rectangular(&mut points[..count], &coordinates[..count], bx, by, shape),
    }
    (points, coordinates, count)
}

impl Screen {
    fn build(resolution: f64, frequency: f64, angle: u32, shape: u32) -> Self {
        let (bx, by) = super::projected_basis((resolution / frequency).max(3.0), angle);
        let area = bx * bx + by * by;
        let side = if area > 36 {
            2
        } else if area > 25 {
            3
        } else {
            4
        };
        let (points, coordinates, count) = cell(bx, by, shape);
        let mut divisor = (bx, by);
        while divisor.1 != 0 {
            divisor = (divisor.1, divisor.0 % divisor.1);
        }
        let mut screen = Self {
            values: [-1; PIXELS],
            right: [0; PIXELS],
            down: [0; PIXELS],
            width: (bx + by) * side,
            bx: bx * side,
            by: by * side,
            period: i64::from(area / divisor.0 * side),
        };
        let ranks = bayer(side);
        for cv in 0..side {
            for cu in 0..side {
                let denominator = count as i32 * side * side;
                let noise =
                    (ranks[cv as usize][cu as usize] * 8192 + denominator) / (2 * denominator);
                for (point, &[x, y]) in points[..count].iter().zip(&coordinates[..count]) {
                    let x = x + bx * cu - by * cv;
                    let y = y + by * cu + bx * cv;
                    let index = screen.index(x, y).unwrap();
                    screen.values[index] = 4096 - (point.word + noise).clamp(0, 4096);
                }
            }
        }
        for y in 0..screen.width {
            for x in -screen.by..screen.bx {
                let index = screen.index(x, y).unwrap();
                if screen.values[index] >= 0 {
                    screen.right[index] = screen.neighbor(x + 1, y);
                    screen.down[index] = screen.neighbor(x, y + 1);
                }
            }
        }
        screen
    }

    fn index(&self, x: i32, y: i32) -> Option<usize> {
        if (-self.by..self.bx).contains(&x) && (0..self.width).contains(&y) {
            Some((y * self.width + x + self.by) as usize)
        } else {
            None
        }
    }

    fn neighbor(&self, mut x: i32, mut y: i32) -> usize {
        for _ in 0..4 {
            if let Some(index) = self.index(x, y)
                && self.values[index] >= 0
            {
                return index;
            }
            // Adjacent-cell search has a fixed geometric order. Periodic
            // duplicates remain distinct while they are inside the raster.
            let shifts = [
                (self.by, -self.bx),
                (self.bx, self.by),
                (-self.by, self.bx),
                (-self.bx, -self.by),
            ];
            let (nx, ny) = shifts
                .into_iter()
                .map(|(dx, dy)| (x + dx, y + dy))
                .find(|&(nx, ny)| self.index(nx, ny).is_some())
                .expect("admitted screen has a periodic neighbor");
            (x, y) = (nx, ny);
        }
        unreachable!("admitted screen neighbor reaches a painted point")
    }

    fn initial(&self, tile_x: i64, tile_y: i64, position: [i32; 2]) -> usize {
        // Reduce before multiplying, even for an extreme saved layer offset.
        let x = tile_x.rem_euclid(self.period) * 256 - i64::from(position[0]);
        let y = tile_y.rem_euclid(self.period) * 256 - i64::from(position[1]);
        let (bx, by) = (i64::from(self.bx), i64::from(self.by));

        let area = bx * bx + by * by;
        let cu = (bx * x + by * y).div_euclid(area);
        let cv = (-by * x + bx * y).div_euclid(area);
        let x = (x - cu * bx + cv * by) as i32;
        let y = (y - cu * by - cv * bx) as i32;
        // A near-vertical projected vector retains its rotated dither.
        // Its horizontal interval is [-by, 0), including at the origin.
        let x = if bx == 0 && x == 0 { -self.by } else { x };
        let index = self.index(x, y).unwrap();
        debug_assert!(self.values[index] >= 0);
        index
    }
}

pub(super) fn apply(image: &mut RasterImage, effect: LayerToneEffect, offset: (i64, i64)) {
    let screen = Screen::build(
        effect.stored_resolution(),
        effect.frequency(),
        effect.angle_raw(),
        effect.dot_shape_raw(),
    );
    let width = image.width() as usize;
    let position = effect.dot_position().map(|value| value as i32);
    let rx = offset.0.rem_euclid(256) as usize;
    let ry = offset.1.rem_euclid(256) as usize;
    let mut state = 0;
    for (index, mut pixel) in image.rgba8_pixels_mut().unwrap().enumerate() {
        let (x, y) = (index % width, index / width);
        let (lx, ly) = ((rx + x) % 256, (ry + y) % 256);
        if x == 0 || lx == 0 {
            let tx = offset.0.div_euclid(256) + ((rx + x) / 256) as i64;
            let ty = offset.1.div_euclid(256) + ((ry + y) / 256) as i64;
            // Pattern position moves the initial screen point, not the
            // world's 256-pixel render-tile boundaries.
            state = screen.initial(tx, ty, position);
            for _ in 0..ly {
                state = screen.down[state];
            }
            for _ in 0..lx {
                state = screen.right[state];
            }
        }
        let threshold = screen.values[state];
        state = screen.right[state];
        if pixel.a == 0 {
            continue;
        }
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
    use super::{Screen, cell};

    #[test]
    fn fused_polygon_borders_can_exceed_the_cell_area() {
        assert_eq!(cell(3, 2, 1).2, 14);
        assert_eq!(cell(6, 4, 1).2, 53);
        assert_eq!(cell(3, 4, 1).2, 26);
    }

    #[test]
    fn admitted_graphs_keep_all_neighbors_inside_the_painted_screen() {
        for frequency in [8.0, 9.0, 10.0, 12.0, 14.4, 18.0, 30.0, 60.0] {
            for angle in [0, 15, 30, 45, 60, 75] {
                for shape in 1..=6 {
                    let screen = Screen::build(72.0, frequency, angle, shape);
                    for (index, value) in screen.values.iter().enumerate() {
                        if *value >= 0 {
                            assert!(screen.values[screen.right[index]] >= 0);
                            assert!(screen.values[screen.down[index]] >= 0);
                        }
                    }
                    for x in [i64::MIN / 256, -1, 0, 1, i64::MAX / 256] {
                        assert!(screen.values[screen.initial(x, x, [0; 2])] >= 0);
                    }
                }
            }
        }
    }

    #[test]
    fn diagonal_print_stripes_interleave_edges_in_scan_order() {
        let (points, coords, count) = cell(7, 7, 4);
        let density = |xy| {
            let index = coords[..count].iter().position(|&p| p == xy).unwrap();
            points[index].word
        };
        // First pair of edges at y - x = 6 and 8 around the center line.
        // On the second row the left edge precedes the right edge.
        assert!(density([-3, 3]) < density([-4, 4]));
        assert!(density([-4, 4]) < density([-2, 4]));
        assert!(density([-2, 4]) < density([-3, 5]));
    }

    #[test]
    fn diagonal_print_shapes_cover_four_cells_per_screen() {
        // 600 dpi / 60 lpi projected onto the diagonal rounds to (7,7).
        // The two-by-two ordered dither spans a 28 pixel axis period.
        for shape in (2..=6).chain(8..=24) {
            let screen = Screen::build(600., 60., 45, shape);
            assert_eq!(screen.period, 28);
            let values = screen
                .values
                .into_iter()
                .filter(|&v| v >= 0)
                .collect::<Vec<_>>();
            assert_eq!(values.len(), 4 * (7 * 7 + 7 * 7));
            assert!(values.iter().all(|&v| v <= 4096));
            for (i, &v) in screen.values.iter().enumerate() {
                if v < 0 {
                    continue;
                }
                for next in [&screen.right, &screen.down] {
                    let end = (0..screen.period).fold(i, |j, _| next[j]);
                    assert_eq!(end, i, "shape {shape}");
                }
            }
        }
    }

    #[test]
    fn circular_rotations_keep_tile_starts_and_neighbors_painted() {
        for dpi in [72., 600.] {
            for angle in 0..90 {
                let screen = Screen::build(dpi, 60., angle, 1);
                for i in 0..screen.values.len() {
                    if screen.values[i] >= 0 {
                        assert!(screen.values[screen.right[i]] >= 0);
                        assert!(screen.values[screen.down[i]] >= 0);
                    }
                }
                for x in 0..screen.period {
                    for y in 0..screen.period {
                        screen.initial(x, y, [0; 2]);
                        screen.initial(0, 0, [x as i32, y as i32]);
                    }
                }
            }
        }
    }

    #[test]
    fn pattern_position_retains_the_world_tile_boundary() {
        // Anonymous Native 72-dpi shape23/18-LPI/30-degree control at
        // position(1,1). World pixel(513,4901) is black for gray word336.
        // Moving the tile boundary with the pattern instead yields white.
        let screen = Screen::build(72.0, 18.0, 30, 23);
        let mut actual = screen.initial(2, 19, [1, 1]);
        for _ in 0..37 {
            actual = screen.down[actual];
        }
        actual = screen.right[actual];
        assert_eq!(screen.values[actual], 438);
        let mut shifted_tile = screen.initial(2, 19, [0; 2]);
        for _ in 0..36 {
            shifted_tile = screen.down[shifted_tile];
        }
        assert_eq!(screen.values[shifted_tile], 0);
        assert!(336 < screen.values[actual]);
    }
}
