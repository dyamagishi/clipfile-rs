//! Count-controlled radial tone primitives in the admitted small cells.

use super::{Point, geometric::MAX_POINTS};

mod basis;

struct Curve {
    angle_offset: i32,
    period: i32,
    radii: &'static [f64],
}

#[derive(Clone, Copy)]
struct Metric {
    squared: f64,
    distance: f64,
    ratio: f64,
}

impl Metric {
    const EMPTY: Self = Self {
        squared: 0.0,
        distance: 0.0,
        ratio: 0.0,
    };

    fn inside(self, radius: f64, root: f64) -> bool {
        self.squared < radius && self.distance <= root * self.ratio
    }

    fn outside(self, radius: f64, root: f64) -> bool {
        self.squared >= radius || self.distance > root * self.ratio
    }
}

fn metric(x: f64, y: f64, curve: &Curve) -> Metric {
    let degree = y.atan2(x) * (180.0 / std::f64::consts::PI);
    let degree = (degree + if degree < 0.0 { -0.5 } else { 0.5 }) as i32;
    let index = (curve.angle_offset - degree).rem_euclid(curve.period);
    let index = if index < curve.period / 2 {
        index
    } else {
        curve.period - 1 - index
    };
    Metric {
        squared: x.mul_add(x, y * y),
        distance: y.mul_add(y, x * x).sqrt(),
        ratio: curve.radii[index as usize],
    }
}

pub(super) fn assign(points: &mut [Point], coordinates: &[[i32; 2]], bx: i32, by: i32, shape: u32) {
    let curve = &basis::CURVES[(shape - 8) as usize];
    let (cx, cy) = (f64::from(bx - by) / 2.0, f64::from(bx + by) / 2.0);
    let corners = [
        (-cx, -cy),
        (f64::from(bx) - cx, f64::from(by) - cy),
        (cx, cy),
        (-f64::from(by) - cx, f64::from(bx) - cy),
    ];
    let mut low = [Metric::EMPTY; MAX_POINTS];
    let mut holes = [[Metric::EMPTY; 4]; MAX_POINTS];
    for (i, &[x, y]) in coordinates.iter().enumerate() {
        let (x, y) = (f64::from(x) - cx, f64::from(y) - cy);
        low[i] = metric(x - 0.1, y - 0.1, curve);
        for (hole, (hx, hy)) in holes[i].iter_mut().zip(corners) {
            *hole = metric(x - hx - 0.1, y - hy - 0.1, curve);
        }
    }
    let width = bx + by;
    let limit = (f64::from(width + 1) / 2.0).powi(2);
    let step = f64::from(width) * f64::from(0.01_f32);
    let mut assigned = 0;
    for (start, end, growing) in [(0, 2048, true), (2048, 4096, false)] {
        let mut radius = if growing { 0.0 } else { limit };
        let mut previous = -1;
        for density in start..=end {
            let needed = (2 * points.len() as i32 * density + 4096) / 8192;
            if needed == previous {
                continue;
            }
            previous = needed;
            loop {
                let root = radius.max(0.0).sqrt();
                let mut candidates = [false; MAX_POINTS];
                for (i, point) in points.iter().enumerate() {
                    candidates[i] = if growing {
                        point.inner && low[i].inside(radius, root)
                    } else {
                        point.inner || holes[i].iter().all(|m| m.outside(radius, root))
                    };
                }
                if candidates[..points.len()].iter().filter(|&&b| b).count() >= needed as usize {
                    for (point, candidate) in points.iter_mut().zip(candidates) {
                        if assigned >= needed {
                            break;
                        }
                        if candidate && point.word == 4097 {
                            point.word = density;
                            assigned += 1;
                        }
                    }
                    break;
                }
                radius += if growing { step } else { -step };
                if (growing && radius > limit) || (!growing && radius < 0.0) {
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Curve, metric};

    #[test]
    fn circular_pretest_is_strict_but_radial_boundary_is_inclusive() {
        // Anonymous 3-4-5 geometry checks the two distinct boundary rules.
        let circle = Curve {
            angle_offset: 180,
            period: 4,
            radii: &[1.0, 1.0],
        };
        let m = metric(3.0, 4.0, &circle);
        assert_eq!(m.squared, 25.0);
        assert_eq!(m.distance, 5.0);
        assert!(!m.inside(25.0, 5.0));
        assert!(m.outside(25.0, 5.0));
        let radial = Curve {
            angle_offset: 180,
            period: 4,
            radii: &[0.5, 0.5],
        };
        let m = metric(3.0, 4.0, &radial);
        assert!(m.inside(100.0, 10.0));
        assert!(!m.outside(100.0, 10.0));
    }
}
