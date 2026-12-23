use crate::{Correction, CorrectionGradientStop, Result};

use super::{CurvePolyline, unsupported};

mod perceptual;

pub(super) fn calibrated_perceptual_stops(
    stops: &[CorrectionGradientStop],
    brightness: i32,
) -> bool {
    (0..=4).contains(&brightness)
        && (2..=8).contains(&stops.len())
        && stops.iter().all(|stop| {
            (0..=32_768).contains(&stop.position_raw())
                && match stop.current_color() {
                    0 => stop.curve_points().is_empty(),
                    16 => {
                        let points = stop.curve_points();
                        (2..=4).contains(&points.len())
                            && points[0].input() == 0.0
                            && points[points.len() - 1].input() == 1.0
                            && points.iter().all(|point| {
                                (0.0..=1.0).contains(&point.input())
                                    && (0.0..=1.0).contains(&point.output())
                            })
                            && points
                                .windows(2)
                                .all(|pair| pair[0].input() < pair[1].input())
                    }
                    _ => false,
                }
        })
        && stops
            .windows(2)
            .all(|pair| pair[0].position_raw() <= pair[1].position_raw())
}

pub(super) fn calibrated_gradient_stops(stops: &[CorrectionGradientStop]) -> bool {
    stops.len() >= 2
        && stops.iter().all(|stop| {
            (0..=32_768).contains(&stop.position_raw())
                && matches!(stop.current_color(), 0 | 16)
                && (stop.current_color() == 0
                    || ((2..=32).contains(&stop.curve_points().len())
                        && stop.curve_points().iter().all(|point| {
                            (0.0..=1.0).contains(&point.input())
                                && (0.0..=1.0).contains(&point.output())
                        })
                        && stop
                            .curve_points()
                            .windows(2)
                            .all(|pair| pair[0].input() <= pair[1].input())))
        })
        && stops
            .windows(2)
            .all(|pair| pair[0].position_raw() <= pair[1].position_raw())
}

pub(super) fn correction_gradient_table(correction: &Correction) -> Result<Option<[[u8; 3]; 256]>> {
    if let Correction::GradientMapWithMixing {
        stops,
        mixing_mode: 1,
        brightness_correction,
    } = correction
    {
        if !calibrated_perceptual_stops(stops, *brightness_correction) {
            return unsupported(None, "perceptual gradient control state is not calibrated");
        }
        return Ok(Some(perceptual::build(stops, *brightness_correction)));
    }
    let (stops, mode) = match correction {
        Correction::GradientMap { stops } => (stops, 0),
        Correction::GradientMapWithMixing {
            stops, mixing_mode, ..
        } => (stops, *mixing_mode),
        _ => return Ok(None),
    };
    if !calibrated_gradient_stops(stops) || !matches!(mode, 0 | 2 | 3) {
        return unsupported(None, "gradient control state is not calibrated");
    }
    let nodes: Vec<_> = stops
        .iter()
        .map(|stop| Node {
            position: f64::from(stop.position_raw()) * 255.0 / 32_768.0,
            color: [stop.red_raw(), stop.green_raw(), stop.blue_raw()]
                .map(|word| f64::from(word) / f64::from(u32::MAX)),
            has_color: stop.opacity_raw() != 0,
            curve: if stop.current_color() & 16 != 0 {
                let points: Vec<_> = stop
                    .curve_points()
                    .iter()
                    .map(|point| [point.input() * 65_535.0, point.output() * 65_535.0])
                    .collect();
                Some(CurvePolyline::from_points(&points))
            } else {
                None
            },
        })
        .collect();
    Ok(Some(build_table(&nodes, mode)))
}

struct Node {
    position: f64,
    color: [f64; 3],
    has_color: bool,
    curve: Option<CurvePolyline>,
}

fn build_table(nodes: &[Node], mode: i32) -> [[u8; 3]; 256] {
    let mut table = [[0; 3]; 256];
    let mut segment = 0;
    for (index, output) in table.iter_mut().enumerate() {
        // Outside the stops, CSP holds the endpoint color. The final stop
        // also overrides the preceding curve's requested endpoint mix rate.
        if (index as f64) < nodes[0].position.ceil() {
            *output = stop_color(&nodes[0]);
            continue;
        }
        if index as f64 >= nodes.last().unwrap().position.ceil() {
            let last = nodes.last().unwrap();
            *output = stop_color(last);
            continue;
        }
        while segment + 2 < nodes.len() && index as f64 >= nodes[segment + 1].position.ceil() {
            segment += 1;
        }
        let left = &nodes[segment];
        let right = &nodes[segment + 1];
        // In correction maps, stop opacity is a color-presence switch. Every
        // positive stored value behaves alike; zero selects the other stop,
        // or white when neither stop has a color. It does not change alpha.
        if !left.has_color || !right.has_color {
            *output = if left.has_color {
                stop_color(left)
            } else {
                stop_color(right)
            };
            continue;
        }
        // Round the starting sample upward while retaining the fractional
        // span. Short segments and steep explicit curves distinguish these.
        let span = right.position - left.position;
        let parameter = ((index as f64 - left.position.ceil()) / span).clamp(0.0, 1.0);
        let weight = if let Some(curve) = &left.curve {
            curve.apply(parameter * 65_535.0) / 65_535.0
        } else {
            implicit_weight(parameter)
        };
        let convert = |color: [f64; 3]| match mode {
            2 => linear_to_oklab(color.map(srgb_to_linear)),
            3 => color.map(srgb_to_linear),
            _ => color,
        };
        let from = convert(left.color);
        let to = convert(right.color);
        let color =
            std::array::from_fn(|channel| from[channel] + (to[channel] - from[channel]) * weight);
        let color = match mode {
            2 => oklab_to_linear(color).map(linear_to_srgb),
            3 => color.map(linear_to_srgb),
            _ => color,
        };
        // Interpolated colors use the measured 16-bit-word to byte scale.
        // The small difference from 256 is amplified by pin-light blending.
        *output = color.map(|value| (value * 65_535.0 / 256.0).clamp(0.0, 255.0) as u8);
    }
    table
}

pub(super) fn implicit_weight(parameter: f64) -> f64 {
    // Implicit quadratic spline: (0,0), (.25,.1), (.75,.9), (1,1).
    let low = parameter.min(1.0 - parameter);
    let weight = low * (0.4 + 1.2 * low);
    if parameter <= 0.5 {
        weight
    } else {
        1.0 - weight
    }
}

fn stop_color(node: &Node) -> [u8; 3] {
    if node.has_color {
        node.color
            .map(|value| (value * 256.0).clamp(0.0, 255.0) as u8)
    } else {
        [255; 3]
    }
}

fn srgb_to_linear(value: f64) -> f64 {
    if value <= 0.04045 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_to_srgb(value: f64) -> f64 {
    if value <= 0.0031308 {
        value * 12.92
    } else {
        1.055 * value.powf(1.0 / 2.4) - 0.055
    }
}

// Oklab's published linear-sRGB matrices (2021-01-25), public domain:
// https://bottosson.github.io/posts/oklab/
fn linear_to_oklab([red, green, blue]: [f64; 3]) -> [f64; 3] {
    let l = (0.4122214708 * red + 0.5363325363 * green + 0.0514459929 * blue).cbrt();
    let m = (0.2119034982 * red + 0.6806995451 * green + 0.1073969566 * blue).cbrt();
    let s = (0.0883024619 * red + 0.2817188376 * green + 0.6299787005 * blue).cbrt();
    [
        0.2104542553 * l + 0.7936177850 * m - 0.0040720468 * s,
        1.9779984951 * l - 2.4285922050 * m + 0.4505937099 * s,
        0.0259040371 * l + 0.7827717662 * m - 0.8086757660 * s,
    ]
}

fn oklab_to_linear([lightness, a, b]: [f64; 3]) -> [f64; 3] {
    let l = (lightness + 0.3963377774 * a + 0.2158037573 * b).powi(3);
    let m = (lightness - 0.1055613458 * a - 0.0638541728 * b).powi(3);
    let s = (lightness - 0.0894841775 * a - 1.2914855480 * b).powi(3);
    [
        4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s,
        -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s,
        -0.0041960863 * l - 0.7034186147 * m + 1.7076147010 * s,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_final_stop_overrides_curve_and_transparent_stops_use_color_presence() {
        let mut nodes = [
            Node {
                position: 0.0,
                color: [0.0; 3],
                has_color: true,
                curve: Some(CurvePolyline::from_points(&[
                    [0.0, 65_535.0],
                    [65_535.0, 0.0],
                ])),
            },
            Node {
                position: 255.0,
                color: [1.0; 3],
                has_color: true,
                curve: None,
            },
        ];
        let inverted = build_table(&nodes, 0);
        assert_eq!(inverted[0], [255; 3]);
        assert_eq!(inverted[254], [1; 3]);
        assert_eq!(inverted[255], [255; 3]);
        nodes[0].curve = None;
        nodes[0].has_color = false;
        assert_eq!(build_table(&nodes, 0), [[255; 3]; 256]);
        nodes[0].has_color = true;
        nodes[1].has_color = false;
        let missing_white = build_table(&nodes, 0);
        assert!(missing_white[..255].iter().all(|color| *color == [0; 3]));
        assert_eq!(missing_white[255], [255; 3]);
    }

    #[test]
    fn native_black_white_mixing_modes_have_distinct_midpoints() {
        let nodes = [
            Node {
                position: 0.0,
                color: [0.0; 3],
                has_color: true,
                curve: None,
            },
            Node {
                position: 255.0,
                color: [1.0; 3],
                has_color: true,
                curve: None,
            },
        ];
        for (mode, expected) in [(0, 128_u8), (2, 100), (3, 188)] {
            let table = build_table(&nodes, mode);
            assert!(
                table[128]
                    .into_iter()
                    .all(|value| value.abs_diff(expected) <= 1)
            );
            assert_eq!(table[0], [0; 3]);
            assert_eq!(table[255], [255; 3]);
            if mode == 0 {
                assert_eq!(table[246], [251; 3]);
            }
        }
    }
}
