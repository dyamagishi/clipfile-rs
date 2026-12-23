use crate::{Error, LayerEdgeEffect, PixelFormat, RasterImage, Result};

/// Expand the straight-alpha cache before layer opacity and compositing.
/// Reflected borders factor a target alpha into an edge-only underlay.
/// Unreflected borders calculate the underlay directly.
pub(super) fn expand_edge(
    image: &RasterImage,
    effect: LayerEdgeEffect,
    halo: u32,
) -> Result<RasterImage> {
    expand_with_mask(image, effect, halo, None)
}

pub(super) fn expand_with_mask(
    image: &RasterImage,
    effect: LayerEdgeEffect,
    halo: u32,
    mask: Option<(&super::Mask, (i64, i64))>,
) -> Result<RasterImage> {
    expand(image, effect, halo, mask, EdgeOutput::Composite)
}

pub(super) fn underlay(
    image: &RasterImage,
    effect: LayerEdgeEffect,
    halo: u32,
) -> Result<RasterImage> {
    expand(image, effect, halo, None, EdgeOutput::Underlay)
}

pub(super) fn line_underlay(
    image: &RasterImage,
    effect: LayerEdgeEffect,
    halo: u32,
) -> Result<RasterImage> {
    expand(image, effect, halo, None, EdgeOutput::LineUnderlay)
}

#[derive(PartialEq)]
enum EdgeOutput {
    Composite,
    Underlay,
    LineUnderlay,
}

fn expand(
    image: &RasterImage,
    effect: LayerEdgeEffect,
    halo: u32,
    mask: Option<(&super::Mask, (i64, i64))>,
    kind: EdgeOutput,
) -> Result<RasterImage> {
    let width = image
        .width()
        .checked_add(halo * 2)
        .ok_or(Error::OffsetOverflow)?;
    let height = image
        .height()
        .checked_add(halo * 2)
        .ok_or(Error::OffsetOverflow)?;
    let size = u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|value| value.checked_mul(4))
        .ok_or(Error::OffsetOverflow)?;
    let size = usize::try_from(size).map_err(|_| Error::OffsetOverflow)?;
    let mut output = vec![0; size];
    let color = effect
        .rgb_raw()
        .map(|word| (f64::from(word) * 255.0 / f64::from(u32::MAX)).round() as u8);
    let reflect = effect.opacity_reflection_raw().is_some_and(|v| v != 0);
    let smooth = effect.antialias_raw() != Some(0);
    let padding = i64::from(halo);
    let kernel = EdgeKernel::new(effect.width(), reflect, smooth);
    let src = image.pixels().as_chunks::<4>().0;
    super::render_bands(
        output.as_chunks_mut::<4>().0,
        width as usize,
        |top, band| {
            band.fill([color[0], color[1], color[2], 0]);
            kernel.expand_band(
                src,
                image.width() as usize,
                halo as usize,
                top,
                band,
                width as usize,
            );
        },
    );
    if kind == EdgeOutput::Underlay {
        return RasterImage::from_pixels(width, height, PixelFormat::Rgba8, output);
    }
    // Only a separated line with the default 3 px reflected border uses
    // this path. Factor coverage before attenuating the two branches.
    if reflect && (mask.is_some() || kind == EdgeOutput::LineUnderlay) {
        debug_assert_eq!(effect.width(), 3.0);
        let w = image.width() as usize;
        let src = image.pixels().as_chunks::<4>().0;
        for (index, source) in src.iter().enumerate() {
            if source[3] == 0 {
                continue;
            }
            let x = index % w;
            let y = index / w;
            let alpha =
                &mut output[((y + halo as usize) * width as usize + x + halo as usize) * 4 + 3];
            *alpha = if source[3] == 255 {
                opaque_line_underlay(src, w, x, y, kind == EdgeOutput::LineUnderlay)
            } else {
                edge_underlay_alpha(u32::from(source[3]), u32::from(*alpha)) as u8
            };
        }
    }

    if kind == EdgeOutput::LineUnderlay {
        return RasterImage::from_pixels(width, height, PixelFormat::Rgba8, output);
    }
    if let Some((mask, (x, y))) = mask {
        for (i, pixel) in output.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let mx = x.saturating_add((i % width as usize) as i64 - padding);
            let my = y.saturating_add((i / width as usize) as i64 - padding);
            pixel[3] = (u32::from(pixel[3]) * u32::from(mask.value(mx, my)) / 255) as u8;
        }
    }
    for (index, source) in image.pixels().as_chunks::<4>().0.iter().enumerate() {
        if source[3] == 0 {
            continue;
        }
        let x = index % image.width() as usize + halo as usize;
        let y = index / image.width() as usize + halo as usize;
        let target = (y * width as usize + x) * 4;
        if reflect && mask.is_none() {
            output[target + 3] =
                edge_underlay_alpha(u32::from(source[3]), u32::from(output[target + 3])) as u8;
        }
        let mut top = *source;
        if let Some((mask, (ox, oy))) = mask {
            let mx = ox.saturating_add(x as i64 - padding);
            let my = oy.saturating_add(y as i64 - padding);
            top[3] = (u32::from(top[3]) * u32::from(mask.value(mx, my)) / 255) as u8;
        }
        super::normal_over(&mut output[target..target + 4], top);
    }
    RasterImage::from_pixels(width, height, PixelFormat::Rgba8, output)
}

// A row of the circular kernel has nonincreasing coverage with distance
// from its center. For equal-alpha runs only the nearest point contributes
// to the maximum, including after quantization and thresholding.
struct EdgeKernel {
    rows: Vec<Vec<(u32, u32)>>,
    reflect: bool,
    smooth: bool,
}

impl EdgeKernel {
    fn new(width: f64, reflect: bool, smooth: bool) -> Self {
        // Without opacity reflection CSP uses 256 coverage bins, with the
        // upper endpoint included (half coverage maps to 127).
        let bin = |v: f64| ((v.clamp(0., 1.) * 256.).ceil() as u32).saturating_sub(1);
        let extent = (width + 1.5).ceil() as usize;
        let mut rows = Vec::new();
        for dy in 0..=extent {
            let mut row = Vec::new();
            for dx in 0..=extent {
                let span = width + 1.5 - (dx as f64).hypot(dy as f64);
                let coverage = if reflect {
                    (span.clamp(0., 1.) * 255.) as u32
                } else {
                    bin(span)
                };
                if coverage == 0 {
                    break;
                }
                let inner = if reflect {
                    0
                } else {
                    bin((span - 1.).clamp(0., 1.) * (width - 0.5).min(1.))
                };
                row.push((inner, coverage));
            }
            if row.is_empty() {
                break;
            }
            rows.push(row);
        }
        Self {
            rows,
            reflect,
            smooth,
        }
    }

    fn alpha(&self, a: u8, (inner, coverage): (u32, u32)) -> u8 {
        if self.reflect {
            return ((u32::from(a) * coverage + 127) / 255) as u8;
        }
        let v = inner + u32::from(a) * (coverage - inner) / 255;
        if self.smooth {
            v as u8
        } else {
            u8::from(v >= 128) * 255
        }
    }

    fn expand_band(
        &self,
        src: &[[u8; 4]],
        stride: usize,
        pad: usize,
        top: usize,
        band: &mut [[u8; 4]],
        width: usize,
    ) {
        let radius = self.rows.len().saturating_sub(1);
        let bottom = top + band.len() / width;
        let start = top.saturating_sub(radius + pad);
        let end = (bottom + radius)
            .saturating_sub(pad)
            .min(src.len() / stride);
        for sy in start..end {
            let row = &src[sy * stride..(sy + 1) * stride];
            let y = sy + pad;
            let mut x = 0;
            while x < stride {
                let a = row[x][3];
                let left = x + pad;
                x += 1;
                if a == 0 {
                    continue;
                }
                while x < stride && row[x][3] == a {
                    x += 1;
                }
                let right = x + pad;
                for ty in y.saturating_sub(radius).max(top)..(y + radius + 1).min(bottom) {
                    let weights = &self.rows[ty.abs_diff(y)];
                    let base = (ty - top) * width;
                    let dst = &mut band[base..base + width];
                    let center = self.alpha(a, weights[0]);
                    if center == 0 {
                        continue;
                    }
                    for p in &mut dst[left..right] {
                        p[3] = p[3].max(center);
                    }
                    for (i, &weight) in weights[1..].iter().enumerate() {
                        let alpha = self.alpha(a, weight);
                        if alpha == 0 {
                            break;
                        }
                        if i < left {
                            let p = &mut dst[left - i - 1];
                            p[3] = p[3].max(alpha);
                        }
                        if right + i < width {
                            let p = &mut dst[right + i];
                            p[3] = p[3].max(alpha);
                        }
                    }
                }
            }
        }
    }
}

// An opaque run keeps a full underlay on its outermost sample.
// Across a narrow break the opposite opaque run also contributes
// along the scan axis, at full coverage through 3 px and 127 at 4 px.
fn opaque_line_underlay(src: &[[u8; 4]], w: usize, x: usize, y: usize, clipped: bool) -> u8 {
    let h = src.len() / w;
    let mut coverage = 0;
    for (dx, dy) in [(-1, 0), (1, 0), (0, -1), (0, 1)] {
        let alpha = |d: isize| {
            let px = x.wrapping_add_signed(dx * d);
            let py = y.wrapping_add_signed(dy * d);
            if clipped {
                // The cache edge is not a break in an opaque line. Repeat
                // its last sample when looking for the opposite side.
                let px = x.saturating_add_signed(dx * d).min(w - 1);
                let py = y.saturating_add_signed(dy * d).min(h - 1);
                src[py * w + px][3]
            } else if px < w && py < h {
                src[py * w + px][3]
            } else {
                0
            }
        };
        if alpha(1) != 255 {
            return 255;
        }
        // An isolated layer sees only opposite opaque runs. When painting
        // directly into a clipping base, the underlay also picks up partial
        // coverage from the far side of the break.
        if !clipped {
            if alpha(2) != 255 && alpha(3) == 255 {
                return 255;
            }
            if (alpha(2) != 255 || alpha(3) != 255) && alpha(4) == 255 {
                coverage = 127;
            }
            continue;
        }
        if alpha(2) < alpha(3) {
            for side in [-1, 0, 1] {
                let px = x.wrapping_add_signed(dx * 3 - dy * side);
                let py = y.wrapping_add_signed(dy * 3 + dx * side);
                if px < w && py < h {
                    coverage = coverage.max(src[py * w + px][3]);
                }
            }
        }
        if alpha(3) < alpha(4) {
            coverage = coverage.max(alpha(4) / 2);
        }
    }
    coverage
}

fn edge_underlay_alpha(source: u32, target: u32) -> u32 {
    if source == 255 {
        return 0;
    }
    let remaining = 255 - source;
    ((target - source) * 255 + remaining / 2) / remaining
}

// Widths of two or more pixels cover the interior for every nonzero source alpha.
// Only the outer ring needs measured (squared distance, minimum alpha)
// pairs. Narrow strokes have their own response at the center.
#[rustfmt::skip]
fn tone_edge_ring(width: f64) -> Result<&'static [(i64, u8)]> {
    match width {
        0.5 => Ok(&[(0, 128), (1, 128), (2, 220)]),
        1.0 => Ok(&[(0, 2), (1, 87), (2, 123)]),
        2.0 => Ok(&[(4, 2), (5, 83), (8, 191)]),
        3.0 => Ok(&[(9, 2), (10, 64), (13, 144)]),
        4.0 => Ok(&[(16, 2), (17, 52), (18, 85), (20, 125)]),
        5.0 => Ok(&[(25, 2), (26, 44), (29, 112), (32, 152), (34, 191)]),
        6.0 => Ok(&[(36, 2), (37, 38), (40, 102), (41, 115), (45, 162)]),
        7.0 => Ok(&[(49, 2), (50, 34), (52, 78), (53, 93), (58, 145), (61, 186)]),
        8.0 => Ok(&[
            (64, 2),
            (65, 29),
            (68, 86),
            (72, 127),
            (73, 134),
            (74, 143),
            (80, 230),
        ]),
        9.0 => Ok(&[
            (81, 2),
            (82, 27),
            (85, 79),
            (89, 120),
            (90, 127),
            (97, 197),
            (98, 214),
        ]),
        10.0 => Ok(&[
            (100, 2),
            (101, 24),
            (104, 74),
            (106, 96),
            (109, 121),
            (113, 148),
            (116, 176),
            (117, 188),
        ]),
        11.0 => Ok(&[
            (121, 2), (122, 23), (125, 69), (128, 100), (130, 115), (136, 153),
            (137, 161),
        ]),
        12.0 => Ok(&[
            (144, 2), (145, 21), (146, 38), (148, 65), (149, 76), (153, 110),
            (157, 132), (160, 151), (162, 166), (164, 185),
        ]),
        13.0 => Ok(&[
            (169, 2), (170, 19), (173, 62), (178, 105), (180, 117), (181, 123),
            (185, 142), (193, 211), (194, 224),
        ]),
        14.0 => Ok(&[
            (196, 2), (197, 19), (200, 58), (202, 78), (205, 101), (208, 118),
            (212, 136), (218, 174), (221, 202),
        ]),
        15.0 => Ok(&[
            (225, 2), (226, 17), (229, 54), (232, 82), (233, 89), (234, 97),
            (241, 132), (242, 136), (244, 146), (245, 152), (250, 186),
        ]),
        16.0 => Ok(&[
            (256, 2), (257, 16), (260, 52), (261, 62), (265, 93), (269, 115),
            (272, 128), (274, 135), (277, 150), (281, 174), (288, 242),
        ]),
        17.0 => Ok(&[
            (289, 2), (290, 16), (292, 40), (293, 51), (296, 76), (298, 89),
            (305, 124), (306, 128), (313, 159), (314, 165), (317, 184), (320, 210),
        ]),
        18.0 => Ok(&[
            (324, 2), (325, 16), (328, 48), (333, 86), (337, 108), (338, 112),
            (340, 121), (346, 142), (349, 157), (353, 180), (356, 203), (360, 244),
        ]),
        19.0 => Ok(&[
            (361, 2), (362, 14), (365, 45), (369, 77), (370, 83), (373, 100),
            (377, 117), (386, 150), (388, 160), (389, 165), (392, 183), (394, 197),
            (397, 223),
        ]),
        20.0 => Ok(&[
            (400, 2), (401, 14), (404, 44), (405, 52), (409, 80), (410, 86),
            (416, 114), (421, 131), (424, 141), (425, 145), (433, 186), (436, 207),
        ]),
        21.0 => Ok(&[
            (441, 2), (442, 14), (445, 42), (449, 71), (450, 78), (452, 89),
            (457, 111), (458, 115), (461, 125), (464, 134), (466, 141), (468, 148),
            (477, 195), (481, 226), (482, 235),
        ]),
        22.0 => Ok(&[
            (484, 2), (485, 12), (488, 41), (490, 56), (493, 76), (500, 108),
            (505, 125), (509, 136), (512, 147), (514, 154), (520, 184), (521, 190),
            (522, 196),
        ]),
        23.0 => Ok(&[
            (529, 2), (530, 12), (533, 40), (538, 73), (541, 89), (544, 101),
            (545, 106), (548, 116), (549, 119), (554, 133), (557, 142), (562, 161),
            (565, 176), (569, 198),
        ]),
        24.0 => Ok(&[
            (576, 2), (577, 12), (578, 21), (580, 38), (584, 65), (585, 70),
            (586, 77), (592, 103), (593, 107), (596, 117), (601, 130), (605, 142),
            (610, 160), (612, 169), (613, 173), (617, 194),
        ]),
        25.0 => Ok(&[
            (625, 2), (626, 12), (628, 29), (629, 37), (634, 68), (637, 84),
            (640, 97), (641, 101), (648, 123), (650, 128), (653, 135), (656, 144),
            (657, 148), (661, 162), (666, 185), (673, 230), (674, 239),
        ]),
        26.0 => Ok(&[
            (676, 2), (677, 10), (680, 35), (685, 67), (689, 86), (692, 98),
            (697, 115), (698, 118), (701, 125), (706, 138), (709, 147), (712, 157),
            (720, 192), (722, 203), (724, 217), (725, 224),
        ]),
        27.0 => Ok(&[
            (729, 2), (730, 10), (733, 34), (738, 65), (740, 75), (745, 96),
            (746, 100), (754, 123), (757, 130), (761, 141), (765, 152), (769, 167),
            (772, 179), (773, 184), (776, 200), (778, 211),
        ]),
        28.0 => Ok(&[
            (784, 2), (785, 10), (788, 34), (793, 64), (794, 68), (797, 82),
            (800, 94), (801, 98), (802, 101), (808, 118), (809, 121), (810, 123),
            (818, 142), (820, 148), (821, 152), (829, 181), (832, 196), (833, 201),
        ]),
        29.0 => Ok(&[
            (841, 2), (842, 10), (845, 32), (848, 51), (850, 62), (853, 76),
            (857, 92), (865, 117), (866, 119), (872, 132), (873, 134), (877, 145),
            (881, 157), (882, 160), (884, 167), (890, 192), (898, 240),
        ]),
        30.0 => Ok(&[
            (900, 2), (901, 10), (904, 32), (905, 38), (909, 60), (914, 82),
            (916, 89), (922, 109), (925, 117), (928, 124), (929, 126), (932, 132),
            (936, 142), (937, 144), (941, 155), (949, 185), (953, 203), (954, 210),
        ]),
        31.0 => Ok(&[
            (961, 2), (962, 10), (964, 24), (965, 31), (968, 48), (970, 59),
            (976, 84), (977, 88), (980, 98), (981, 101), (985, 112), (986, 115),
            (997, 139), (1000, 146), (1009, 174), (1010, 178), (1013, 190), (1017, 210),
            (1018, 215), (1021, 234),
        ]),
        32.0 => Ok(&[
            (1024, 2), (1025, 10), (1028, 29), (1033, 57), (1037, 75), (1040, 86),
            (1042, 93), (1044, 99), (1049, 113), (1053, 122), (1058, 132), (1060, 136),
            (1061, 138), (1066, 151), (1069, 160), (1073, 172), (1076, 184), (1082, 211),
            (1088, 250),
        ]),
        _ => Err(Error::UnsupportedRender {
            layer_id: None,
            reason: "combined edge/tone width is not calibrated".to_owned(),
        }),
    }
}

pub(super) fn expand_tone_envelope(
    image: &RasterImage,
    effect: LayerEdgeEffect,
    halo: u32,
) -> Result<RasterImage> {
    let profile = tone_edge_ring(effect.width())?;
    let interior = if effect.width() < 2.0 {
        0
    } else {
        (effect.width() as i64).pow(2)
    };
    let width = image
        .width()
        .checked_add(halo * 2)
        .ok_or(Error::OffsetOverflow)?;
    let height = image
        .height()
        .checked_add(halo * 2)
        .ok_or(Error::OffsetOverflow)?;
    let size = u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|v| v.checked_mul(4))
        .ok_or(Error::OffsetOverflow)?;
    let mut output = vec![0; usize::try_from(size).map_err(|_| Error::OffsetOverflow)?];
    let color = effect
        .rgb_raw()
        .map(|word| (f64::from(word) * 255.0 / f64::from(u32::MAX)).round() as u8);
    for pixel in output.as_chunks_mut::<4>().0 {
        pixel[..3].copy_from_slice(&color);
    }
    let mut kernel = Vec::new();
    // A zero halo crops the result to a folder canvas. The dilation
    // kernel still has its full radius at interior pixels.
    let extent = (effect.width() + 1.5).ceil() as i64;
    for dy in -extent..=extent {
        for dx in -extent..=extent {
            let squared = dx * dx + dy * dy;
            if squared < interior {
                kernel.push((dx, dy, 1));
            } else if let Some(&(_, minimum)) =
                profile.iter().find(|&&(radius, _)| radius == squared)
            {
                kernel.push((dx, dy, minimum));
            }
        }
    }
    for (index, pixel) in image.pixels().as_chunks::<4>().0.iter().enumerate() {
        if pixel[3] == 0 {
            continue;
        }
        let x = (index % image.width() as usize) as i64 + i64::from(halo);
        let y = (index / image.width() as usize) as i64 + i64::from(halo);
        for &(dx, dy, minimum) in &kernel {
            if pixel[3] < minimum {
                continue;
            }
            let tx = x + dx;
            let ty = y + dy;
            if tx >= 0 && ty >= 0 && tx < i64::from(width) && ty < i64::from(height) {
                output[(ty as usize * width as usize + tx as usize) * 4 + 3] = 255;
            }
        }
    }
    RasterImage::from_pixels(width, height, PixelFormat::Rgba8, output)
}

#[cfg(test)]
mod tests {
    #[test]
    fn row_spans_match_individual_disks_across_band_boundaries() {
        let samples = [
            0, 1, 1, 1, 0, 125, 255, 255, 255, 255, 14, 14, 0, 3, 3, 3, 3, 0,
        ];
        let src: Vec<_> = samples.into_iter().map(|a| [0, 0, 0, a]).collect();
        for radius in [0.5, 1.25, 3., 8.] {
            for (reflect, smooth) in [(true, true), (false, true), (false, false)] {
                let kernel = super::EdgeKernel::new(radius, reflect, smooth);
                for pad in [0, 4] {
                    let w = 9 + pad * 2;
                    let mut actual = vec![[0; 4]; w * (2 + pad * 2)];
                    for (top, band) in actual.chunks_mut(w).enumerate() {
                        kernel.expand_band(&src, 9, pad, top, band, w);
                    }
                    for (i, p) in actual.iter().enumerate() {
                        let expected = src
                            .iter()
                            .enumerate()
                            .map(|(j, s)| {
                                if s[3] == 0 {
                                    return 0;
                                }
                                let dx = (i % w).abs_diff(j % 9 + pad);
                                let dy = (i / w).abs_diff(j / 9 + pad);
                                kernel
                                    .rows
                                    .get(dy)
                                    .and_then(|r| r.get(dx))
                                    .map_or(0, |&k| kernel.alpha(s[3], k))
                            })
                            .max()
                            .unwrap();
                        assert_eq!(p[3], expected);
                    }
                }
            }
        }
    }

    #[test]
    fn clipped_line_distinguishes_cache_edges_fades_and_breaks() {
        let mut src = [[0, 0, 0, 255]; 9 * 9];
        for (x, y) in [(0, 0), (8, 0), (8, 8), (0, 8), (4, 0)] {
            assert_eq!(super::opaque_line_underlay(&src, 9, x, y, true), 0);
        }
        for (row, alpha) in src.as_chunks_mut::<9>().0[6..]
            .iter_mut()
            .zip([254, 238, 175])
        {
            row.fill([0, 0, 0, alpha]);
        }
        assert_eq!(super::opaque_line_underlay(&src, 9, 4, 4, true), 0);
        assert_eq!(super::opaque_line_underlay(&src, 9, 4, 5, true), 255);
    }

    #[test]
    fn clipped_underlay_sees_translucent_samples_across_the_break() {
        let mut src = [[0, 0, 0, 255]; 11 * 11];
        for row in src.as_chunks_mut::<11>().0.iter_mut().skip(7) {
            row.fill([0; 4]);
        }
        src[8 * 11 + 5][3] = 2;
        src[8 * 11 + 4][3] = 3;
        src[9 * 11 + 5][3] = 4;
        assert_eq!(super::opaque_line_underlay(&src, 11, 5, 5, false), 0);
        assert_eq!(super::opaque_line_underlay(&src, 11, 5, 5, true), 3);
    }

    use super::edge_underlay_alpha;

    #[test]
    fn integer_tone_rings_cover_each_reachable_outer_distance_once() {
        for width in 2_i64..=32 {
            let ring = super::tone_edge_ring(width as f64).unwrap();
            assert_eq!(ring.first(), Some(&(width * width, 2)));
            let mut distances = std::collections::BTreeSet::new();
            for x in 0..=width {
                for y in 0..=x {
                    let squared = x * x + y * y;
                    if (width.pow(2)..(width + 1).pow(2)).contains(&squared) {
                        distances.insert(squared);
                    }
                }
            }
            assert!(ring.iter().map(|&(r, _)| r).eq(distances), "width {width}");
            assert!(ring.windows(2).all(|pair| pair[0].1 <= pair[1].1));
        }
    }

    #[test]
    fn low_alpha_edge_uses_normal_over_color_quantization() {
        // Anonymous normal/full-opacity native boundary controls: byte
        // source alpha1, dilation target2, white or black edge. The two
        // Q15 divisions stay separate, including measured RGB byte wrap.
        let underlay = edge_underlay_alpha(1, 2) as u8;
        assert_eq!(underlay, 1);
        let mut white = [255, 255, 255, underlay];
        super::super::normal_over(&mut white, [0, 0, 0, 1]);
        assert_eq!(white, [255, 255, 255, 1]);
        let mut black = [0, 0, 0, underlay];
        super::super::normal_over(&mut black, [255, 255, 255, 1]);
        assert_eq!(black, [0, 0, 0, 1]);
    }

    #[test]
    fn overlapping_partial_edge_retains_intermediate_alpha_quantization() {
        let recomposed_alpha = |source, target| {
            super::super::normal_over_alpha(source, edge_underlay_alpha(source, target))
        };
        // Anonymous CSP 5.1.5 EX numerical controls: normal/full-opacity,
        // white width-0.5 edge, no mask/clip/profile conversion. The two
        // positive source pixels overlap another point's expanded coverage.
        assert_eq!(recomposed_alpha(14, 15), 14);
        assert_eq!(recomposed_alpha(1, 90), 89);
        assert_eq!(recomposed_alpha(0, 90), 90);
        assert_eq!(recomposed_alpha(255, 255), 255);
    }
}
