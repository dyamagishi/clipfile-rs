//! Count-controlled rectangles, stripes and ellipses for the admitted screens.

use super::{Point, density_words};

// The diagonal 600 dpi / 60 lpi screen has 98 points. Keep the
// shape workspaces as large as the cell builder's output buffer.
pub(super) const MAX_POINTS: usize = 128;

pub(super) fn rectangular(
    points: &mut [Point],
    coordinates: &[[i32; 2]],
    bx: i32,
    by: i32,
    shape: u32,
) {
    let (cx, cy) = (f64::from(bx - by) / 2.0, f64::from(bx + by) / 2.0);
    let (m1, m2) = if shape == 3 {
        if bx == by {
            (0.0, 0.0)
        } else {
            let first = f64::from(by - bx) / f64::from(bx + by);
            let second = -1.0 / first;
            (first.max(second), first.min(second))
        }
    } else {
        (
            f64::from(by) / f64::from(bx),
            if by == 0 {
                0.0
            } else {
                -f64::from(bx) / f64::from(by)
            },
        )
    };
    let norms = [(1.0 + m1 * m1).sqrt(), (1.0 + m2 * m2).sqrt()];
    let mut local = [[0.0; 2]; MAX_POINTS];
    let mut projected = [[0.0; 2]; MAX_POINTS];
    let mut order = [0; MAX_POINTS];
    let norm = f64::from(bx * bx + by * by).sqrt();
    let (ux, uy) = (f64::from(bx) / norm, f64::from(by) / norm);
    for (index, &[x, y]) in coordinates.iter().enumerate() {
        let (p, q) = (f64::from(x) - cx, f64::from(y) - cy);
        local[index] = [p - 0.1, q - 0.1];
        projected[index] = [
            (p + 0.5).mul_add(ux, (q + 0.5) * uy),
            (p + 0.5).mul_add(-uy, (q + 0.5) * ux),
        ];
        order[index] = index;
    }
    // The 98-point diagonal print cell allocates each new pair of
    // stripe edges in raster order, including left-to-right row ties.
    if shape == 4 && (bx, by) != (7, 7) {
        // Lines assign equal-width candidates across the stripe, then along
        // it. Raster scan order changes which end receives a partial step.
        order[..points.len()].sort_unstable_by(|&a, &b| {
            let [along_a, across_a] = projected[a];
            let [along_b, across_b] = projected[b];
            if (across_a - across_b).abs() < 1e-5 {
                along_a.total_cmp(&along_b)
            } else {
                across_a.total_cmp(&across_b)
            }
        });
    }
    let count = points.len() as i32;
    let width = f64::from(bx + by);
    let step = width * f64::from(0.01_f32);
    let (mut assigned, mut previous) = (0, -1);
    let mut radius = 0.0;
    let mut candidates = [false; MAX_POINTS];
    for density in 0..=4096 {
        let needed = (2 * count * density + 4096) / 8192;
        if previous == needed {
            continue;
        }
        previous = needed;
        loop {
            let (r1, r2) = (radius * norms[0], radius * norms[1]);
            for (candidate, &[p, q]) in candidates.iter_mut().zip(&local[..points.len()]) {
                *candidate = m1.mul_add(p, -r1) <= q && q < m1.mul_add(p, r1);
                if shape != 4 {
                    *candidate &= if m2 == 0.0 {
                        -r2 <= p && p < r2
                    } else {
                        m2.mul_add(p, -r2) <= q && q < m2.mul_add(p, r2)
                    };
                }
            }
            if candidates[..points.len()]
                .iter()
                .filter(|&&value| value)
                .count()
                >= needed as usize
            {
                for &index in &order[..points.len()] {
                    if assigned >= needed {
                        break;
                    }
                    if candidates[index] && points[index].word == 4097 {
                        points[index].word = density;
                        assigned += 1;
                    }
                }
                break;
            }
            radius += step;
            if radius > 2.0 * width {
                break;
            }
        }
    }
    if shape == 5 {
        for point in points {
            point.word = 4096 - point.word;
        }
    }
}

pub(super) fn ellipse(points: &mut [Point], coordinates: &[[i32; 2]], bx: i32, by: i32) {
    let norm = f64::from(bx * bx + by * by).sqrt();
    let component =
        |value: i32| ((f64::from(value) / norm * 10_000.0 + 0.5) as i32) as f64 / 10_000.0;
    let (sin, cos) = (component(by), component(bx));
    let metric = |p: f64, q: f64| {
        let u = p.mul_add(cos, q * sin) * 0.75;
        let v = p.mul_add(sin, -q * cos);
        u.mul_add(u, v * v)
    };
    let (cx, cy) = (f64::from(bx - by) / 2.0, f64::from(bx + by) / 2.0);
    let corners = [
        (-cx, -cy),
        (f64::from(bx) - cx, f64::from(by) - cy),
        (cx, cy),
        (-f64::from(by) - cx, f64::from(bx) - cy),
    ];
    for (point, &[x, y]) in points.iter_mut().zip(coordinates) {
        let (p, q) = (f64::from(x) - cx, f64::from(y) - cy);
        point.radial = metric(p - 0.1, q - 0.1);
        point.hole = corners
            .iter()
            .map(|&(hx, hy)| metric(p - hx - 0.1, q - hy - 0.1))
            .fold(f64::INFINITY, f64::min);
    }
    let count = points.len() as i32;
    density_words(points, count, bx + by);
}

#[cfg(test)]
mod tests {
    use super::{Point, rectangular};

    #[test]
    fn line_steps_fill_the_negative_band_before_the_positive_band() {
        let mut points = [Point {
            inner: false,
            radial: 0.0,
            hole: 0.0,
            word: 4097,
            u: 0,
            v: 0,
        }; 4];
        // Two equal-distance bands, interleaved in raster scan order.
        let coordinates = [[0, 1], [-1, 2], [1, 2], [0, 3]];
        rectangular(&mut points, &coordinates, 2, 2, 4);
        assert!(points[0].word < points[2].word);
        assert!(points[2].word < points[1].word);
    }
}
