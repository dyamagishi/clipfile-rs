use std::ops::Range;

pub(super) enum Border {
    Path(tiny_skia::Path),
    Quad(Quad),
}

impl Border {
    pub(super) fn paint(&self, mask: &mut tiny_skia::Mask) {
        match self {
            Self::Path(path) => mask.fill_path(
                path,
                tiny_skia::FillRule::Winding,
                false,
                tiny_skia::Transform::identity(),
            ),
            Self::Quad(quad) => {
                let width = mask.width() as usize;
                for (y, row) in mask.data_mut().chunks_exact_mut(width).enumerate() {
                    let outer = quad.span(y, width, -quad.radius);
                    if outer.is_empty() {
                        continue;
                    }
                    let inner = quad.span(y, width, quad.radius);
                    if inner.is_empty() {
                        row[outer].fill(255);
                    } else {
                        row[outer.start..inner.start].fill(255);
                        row[inner.end..outer.end].fill(255);
                    }
                }
            }
        }
    }
}

pub(super) struct Quad {
    planes: [[f64; 3]; 4],
    radius: f64,
}

impl Quad {
    // Legacy panel corners carry a 0.001 bias on a pixel-center grid.
    // Work in that grid throughout. Rounding a long sloping edge to the
    // path rasterizer's fixed point can move isolated pixels by one row.
    pub(super) fn legacy(mut points: [[f64; 2]; 4], radius: f64) -> Option<Self> {
        if radius < 1. || radius.fract() != 0.5 {
            return None;
        }
        for v in points.iter_mut().flatten() {
            let aligned = (*v - 0.501).round();
            if (*v - aligned - 0.501).abs() > 1e-6 {
                return None;
            }
            *v = aligned;
        }
        let mut planes = [[0.; 3]; 4];
        let mut sloped = false;
        let mut winding = 0.;
        for i in 0..4 {
            let [x, y] = points[i];
            let [u, v] = points[(i + 1) % 4];
            let [a, b] = points[(i + 2) % 4];
            let (dx, dy) = (u - x, v - y);
            let (ex, ey) = (a - u, b - v);
            let cross = dx * ey - dy * ex;
            let length = dx.hypot(dy);
            // Concave corners and joins exceeding the default miter
            // limit of four still need the general stroker.
            if cross == 0.
                || cross * winding < 0.
                || dx * ex + dy * ey < -0.875 * length * ex.hypot(ey)
            {
                return None;
            }
            winding = cross.signum();
            sloped |= dx != 0. && dy != 0.;
            let (nx, ny) = (-dy * winding / length, dx * winding / length);
            planes[i] = [nx, ny, nx * x + ny * y];
        }
        sloped.then_some(Self { planes, radius })
    }

    // Each edge bounds a half-plane. Intersect their intervals on the
    // current scanline, once for the outer miter and once for the hole.
    fn span(&self, y: usize, width: usize, inset: f64) -> Range<usize> {
        let (mut left, mut right) = (0_f64, width as f64);
        for [nx, ny, origin] in self.planes {
            let limit = origin + inset - ny * y as f64;
            if nx > 0. {
                left = left.max((limit / nx).ceil());
            } else if nx < 0. {
                right = right.min((limit / nx).floor() + 1.);
            } else if limit > 0. {
                return 0..0;
            }
        }
        left as usize..right as usize
    }
}

#[test]
fn sloping_frame_uses_pixel_center_distance_in_either_winding() {
    let mut corners = [[-2., 2.], [98., 5.], [98., 20.], [-2., 20.]];
    for _ in 0..2 {
        let quad = Quad::legacy(corners.map(|p| p.map(|v| v + 0.501)), 1.5).unwrap();
        let mut mask = tiny_skia::Mask::new(110, 24).unwrap();
        Border::Quad(quad).paint(&mut mask);
        for x in 0..90 {
            for y in 0..12 {
                let distance =
                    (100. * (y as f64 - 2.) - 3. * (x as f64 + 2.)).abs() / 100_f64.hypot(3.);
                assert_eq!(mask.data()[110 * y + x] != 0, distance < 1.5);
            }
        }
        corners.reverse();
    }
    assert!(Quad::legacy(corners, 1.5).is_none());
}
