//! Quantized cone-response mixing for the measured gradient controls.

use crate::CorrectionGradientStop;

use super::super::quadratic_spline;

type Matrix = [[f64; 3]; 3];
type WordMatrix = [[i64; 3]; 3];

fn matrices() -> (WordMatrix, WordMatrix) {
    // Hunt–Pointer–Estevez cone responses, D65 white and sRGB primaries.
    let cones = [
        [0.38971, 0.68898, -0.07868],
        [-0.22981, 1.1834, 0.04641],
        [0.0, 0.0, 1.0],
    ];
    let white = [0.95047, 1.0, 1.08883];
    let primaries = [
        [0.4124, 0.3576, 0.1805],
        [0.2126, 0.7152, 0.0722],
        [0.0193, 0.1192, 0.9505],
    ];
    let matrix: Matrix = std::array::from_fn(|row| {
        let normalization: f64 = (0..3).map(|k| cones[row][k] * white[k]).sum();
        std::array::from_fn(|column| {
            (0..3)
                .map(|k| cones[row][k] * primaries[k][column] / normalization)
                .sum()
        })
    });
    let cofactor = |row: usize, column: usize| {
        let rows = [(row + 1) % 3, (row + 2) % 3];
        let columns = [(column + 1) % 3, (column + 2) % 3];
        matrix[rows[0]][columns[0]] * matrix[rows[1]][columns[1]]
            - matrix[rows[0]][columns[1]] * matrix[rows[1]][columns[0]]
    };
    let determinant: f64 = (0..3)
        .map(|column| matrix[0][column] * cofactor(0, column))
        .sum();
    let inverse: Matrix = std::array::from_fn(|row| {
        std::array::from_fn(|column| cofactor(column, row) / determinant)
    });
    let words = |m: Matrix| m.map(|row| row.map(|value| (value * 32_768.0).round() as i64));
    (words(matrix), words(inverse))
}

fn quantize(value: f64) -> i64 {
    (value * 32_768.0 + 0.5).clamp(0.0, 32_768.0) as i64
}

fn gamma(index: i64, brightness: i32, inverse: bool) -> i64 {
    let value = index as f64 / 32_768.0;
    let brightness = f64::from(brightness) / 4.0;
    let exponent = 1.0 + 1.4 * brightness;
    let offset = 0.055 * brightness;
    let denominator = 1.0 + (1.055 - 1.0) * brightness;
    let toe = 0.03928;
    let junction = ((toe + offset) / denominator).powf(exponent);
    quantize(if inverse {
        if value > junction {
            denominator * value.powf(1.0 / exponent) - offset
        } else {
            (denominator * junction.powf(1.0 / exponent) - offset) / junction * value
        }
    } else if value > toe {
        ((value + offset) / denominator).powf(exponent)
    } else {
        junction / toe * value
    })
}

fn pq(index: i64, inverse: bool) -> i64 {
    // CSP uses a modified PQ numerator. The standard 2413/128 coefficient
    // changes near-gamut colors by several byte levels in native controls.
    let value = index as f64 / 32_768.0;
    let c1 = 0.8359375;
    let c2 = 18.875;
    let c3 = 18.6875;
    quantize(if inverse {
        let power = value.powf(1.0 / 78.84375);
        ((power - c1).max(0.0) / (c2 - c3 * power)).powf(1.0 / 0.1593017578125) * 10_000.0 / 80.0
    } else {
        let power = (value * 80.0 / 10_000.0).powf(0.1593017578125);
        ((c1 + c2 * power) / (1.0 + c3 * power)).powf(78.84375)
    })
}

fn convert(color: [i64; 3], matrix: WordMatrix, brightness: i32, inverse: bool) -> [i64; 3] {
    let linear = color.map(|value| {
        let index = (value + 1) / 2;
        if inverse {
            pq(index, true)
        } else {
            gamma(index, brightness, false)
        }
    });
    matrix.map(|row| {
        let sum: i64 = (0..3).map(|k| row[k] * linear[k]).sum();
        let index = ((sum + 16_384) >> 15).clamp(0, 32_768);
        let word = if inverse {
            gamma(index, brightness, true)
        } else {
            pq(index, false)
        };
        (word * 65_535 + 16_384) >> 15
    })
}

fn table(colors: [[u32; 3]; 2], brightness: i32) -> [[u8; 3]; 256] {
    let rgb = colors.map(|color| color.map(|word| i64::from(word >> 16)));
    if rgb[0] == rgb[1] {
        return [rgb[0].map(|word| (word >> 8) as u8); 256];
    }
    let (forward, inverse) = matrices();
    let endpoints = rgb.map(|color| convert(color, forward, brightness, false));
    let mut result = [[0; 3]; 256];
    for (index, output) in result.iter_mut().enumerate() {
        if index == 0 || index == 255 {
            *output = colors[usize::from(index == 255)].map(|word| (word >> 24) as u8);
            continue;
        }
        let parameter = index as f64 / 255.0;
        let low = parameter.min(1.0 - parameter);
        let rate = low * (0.4 + 1.2 * low);
        let rate = if parameter <= 0.5 { rate } else { 1.0 - rate };
        *output = blend(rgb, endpoints, weight(rate), inverse, brightness);
    }
    result
}

fn weight(rate: f64) -> i64 {
    // Round at Q31, then discard the low 16 bits, rather than round at Q15.
    ((rate * 2_147_483_648.0 + 0.5) as i64) >> 16
}

fn blend(
    rgb: [[i64; 3]; 2],
    endpoints: [[i64; 3]; 2],
    weight: i64,
    inverse: WordMatrix,
    brightness: i32,
) -> [u8; 3] {
    // Interior stops and explicit curves can also reach exact endpoints.
    // Preserve their raw words instead of making a lossy cone-space roundtrip.
    if weight == 0 || rgb[0] == rgb[1] {
        return rgb[0].map(|word| (word >> 8) as u8);
    }
    if weight == 32_768 {
        return rgb[1].map(|word| (word >> 8) as u8);
    }
    let mixed = std::array::from_fn(|channel| {
        (endpoints[0][channel] * (32_768 - weight) + endpoints[1][channel] * weight + 16_384) >> 15
    });
    convert(mixed, inverse, brightness, true).map(|word| (word >> 8) as u8)
}

fn curve_rate(points: &[[f64; 2]], value: f64) -> f64 {
    if value <= points[0][0] {
        return points[0][1];
    }
    let last = points[points.len() - 1];
    if value >= last[0] {
        return last[1];
    }
    if points.len() == 2 {
        return points[0][1]
            + (last[1] - points[0][1]) * (value - points[0][0]) / (last[0] - points[0][0]);
    }
    // Gradient curves use the quadratic spline itself, not a sampled polyline.
    let (mut low, mut high) = (0.0, 1.0);
    for _ in 0..48 {
        let middle = (low + high) / 2.0;
        if quadratic_spline(points, middle)[0] < value {
            low = middle;
        } else {
            high = middle;
        }
    }
    quadratic_spline(points, (low + high) / 2.0)[1]
}

pub(super) fn build(stops: &[CorrectionGradientStop], brightness: i32) -> [[u8; 3]; 256] {
    if stops.len() == 2
        && stops[0].position_raw() == 0
        && stops[1].position_raw() == 32_768
        && stops
            .iter()
            .all(|stop| stop.opacity_raw() != 0 && stop.current_color() == 0)
    {
        let colors = std::array::from_fn(|index| {
            let stop = &stops[index];
            [stop.red_raw(), stop.green_raw(), stop.blue_raw()]
        });
        return table(colors, brightness);
    }
    let (forward, inverse) = matrices();
    let mut positions = [0.0; 8];
    let mut rgb = [[0; 3]; 8];
    let mut endpoints = [[0; 3]; 8];
    for (index, stop) in stops.iter().enumerate() {
        positions[index] = f64::from(stop.position_raw()) * 255.0 / 32_768.0;
        rgb[index] =
            [stop.red_raw(), stop.green_raw(), stop.blue_raw()].map(|word| i64::from(word >> 16));
        endpoints[index] = convert(rgb[index], forward, brightness, false);
    }
    let endpoint = |index: usize| {
        if stops[index].opacity_raw() == 0 {
            [255; 3]
        } else {
            rgb[index].map(|word| (word >> 8) as u8)
        }
    };
    let last = stops.len() - 1;
    std::array::from_fn(|index| {
        let value = index as f64;
        if value < positions[0].ceil() {
            return endpoint(0);
        }
        if value >= positions[last].ceil() {
            return endpoint(last);
        }
        let right = positions[..stops.len()]
            .partition_point(|position| position.ceil() <= value)
            .clamp(1, last);
        let left = right - 1;
        if stops[left].opacity_raw() == 0 || stops[right].opacity_raw() == 0 {
            return endpoint(if stops[left].opacity_raw() != 0 {
                left
            } else {
                right
            });
        }
        let parameter = ((value - positions[left].ceil()) / (positions[right] - positions[left]))
            .clamp(0.0, 1.0);
        let rate = if stops[left].current_color() == 16 {
            let mut points = [[0.0; 2]; 4];
            for (output, point) in points.iter_mut().zip(stops[left].curve_points()) {
                *output = [point.input(), point.output()];
            }
            curve_rate(&points[..stops[left].curve_points().len()], parameter)
        } else {
            let low = parameter.min(1.0 - parameter);
            let rate = low * (0.4 + 1.2 * low);
            if parameter <= 0.5 { rate } else { 1.0 - rate }
        };
        blend(
            [rgb[left], rgb[right]],
            [endpoints[left], endpoints[right]],
            weight(rate),
            inverse,
            brightness,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::{blend, curve_rate, matrices, table};

    #[test]
    fn exact_mix_endpoints_bypass_cone_roundtrip() {
        let rgb = [[0, 65_535, 0], [65_535, 0, 65_535]];
        let inverse = matrices().1;
        assert_eq!(blend(rgb, [[0; 3]; 2], 0, inverse, 4), [0, 255, 0]);
        assert_eq!(blend(rgb, [[0; 3]; 2], 32_768, inverse, 4), [255, 0, 255]);
    }

    #[test]
    fn explicit_identity_curve_reaches_past_last_polyline_sample() {
        let value = 0.999969;
        for points in [
            &[[0.0, 0.0], [1.0, 1.0]][..],
            &[[0.0, 0.0], [0.5, 0.5], [1.0, 1.0]][..],
        ] {
            assert!((curve_rate(points, value) - value).abs() < 1e-12);
        }
    }

    #[test]
    fn native_modified_pq_and_weight_quantization_preserve_saturated_controls() {
        // Anonymous scalar controls, not a sampled gradient fixture.
        let green = table([[0; 3], [0, u32::MAX, 0]], 4);
        for (actual, expected) in green[254].into_iter().zip([6_u8, 255, 1]) {
            assert!(actual.abs_diff(expected) <= 1);
        }
        assert_eq!(table([[0; 3], [u32::MAX; 3]], 0)[128], [15; 3]);
    }

    #[test]
    fn raw_endpoint_words_hold_their_high_byte() {
        let endpoints = [[0x1234_5678, 0x89ab_cdef, 0x0102_0304], [u32::MAX; 3]];
        let colors = table(endpoints, 3);
        assert_eq!(colors[0], [0x12, 0x89, 0x01]);
        assert_eq!(colors[255], [255; 3]);
    }
}
