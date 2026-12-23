use rusqlite::OptionalExtension;

use crate::{Database, Error, Result};

/// Enabled layer-color mapping, distinct from the palette's label color.
///
/// The raw color words range from zero through `u32::MAX`. This effect is
/// applied to saved pixels; it is not baked into the leaf render cache.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LayerColorEffect {
    enabled_raw: i64,
    main: [u32; 3],
    sub: [u32; 3],
}

impl LayerColorEffect {
    /// Stored enable value. One is the measured enabled state.
    #[must_use]
    pub const fn enabled_raw(self) -> i64 {
        self.enabled_raw
    }

    /// Raw RGB words assigned to black input pixels.
    #[must_use]
    pub const fn main_rgb_raw(self) -> [u32; 3] {
        self.main
    }

    /// Raw RGB words assigned to white input pixels.
    #[must_use]
    pub const fn sub_rgb_raw(self) -> [u32; 3] {
        self.sub
    }
}

impl Database {
    /// Reads an enabled layer-color effect without decoding raster pixels.
    ///
    /// Returns `None` for absent rows, disabled effects, and paper layers,
    /// whose drawing-color fields describe the paper itself. CSP adds these
    /// columns on demand; absent enable metadata also means no layer color.
    /// An enabled effect with missing or invalid RGB words is an error.
    pub fn layer_color_effect(&self, layer_id: i64) -> Result<Option<LayerColorEffect>> {
        if !self.schema().has_column("Layer", "DrawColorEnable") {
            return Ok(None);
        }
        let state: Option<(Option<i64>, i64)> = self
            .connection()
            .query_row(
                "SELECT DrawColorEnable, LayerType FROM Layer WHERE MainId = ?1",
                [layer_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((Some(enabled_raw), kind)) = state else {
            return Ok(None);
        };
        if enabled_raw == 0 || kind == 1584 {
            return Ok(None);
        }
        let columns = [
            "DrawColorMainRed",
            "DrawColorMainGreen",
            "DrawColorMainBlue",
            "DrawColorSubRed",
            "DrawColorSubGreen",
            "DrawColorSubBlue",
        ];
        if columns
            .iter()
            .any(|column| !self.schema().has_column("Layer", column))
        {
            return Err(Error::InvalidDocument {
                reason: "enabled layer color has missing RGB columns".to_owned(),
            });
        }
        let mut words = [0; 6];
        let mut absent_sub = 0;
        for (index, column) in columns.iter().enumerate() {
            let raw: Option<i64> = self.connection().query_row(
                &format!("SELECT {column} FROM Layer WHERE MainId = ?1"),
                [layer_id],
                |row| row.get(0),
            )?;
            // Legacy layers can omit the whole secondary color. The
            // unconfigured endpoint of the layer-color ramp is white.
            if index >= 3 && raw.is_none() {
                absent_sub += 1;
                words[index] = u32::MAX;
                continue;
            }
            words[index] = raw
                .and_then(|word| u32::try_from(word).ok())
                .ok_or_else(|| Error::InvalidDocument {
                    reason: "enabled layer color has an invalid RGB word".to_owned(),
                })?;
        }
        if matches!(absent_sub, 1 | 2) {
            return Err(Error::InvalidDocument {
                reason: "incomplete layer sub-color".to_owned(),
            });
        }
        Ok(Some(LayerColorEffect {
            enabled_raw,
            main: words[..3].try_into().unwrap(),
            sub: words[3..].try_into().unwrap(),
        }))
    }
}

#[cfg(feature = "render")]
impl LayerColorEffect {
    pub(crate) fn map_rgb(self, rgb: [u8; 3]) -> [u8; 3] {
        let luminance = (298_912 * u32::from(rgb[0])
            + 586_611 * u32::from(rgb[1])
            + 114_478 * u32::from(rgb[2]))
            / 1_000_000;
        // Quantize the interpolation weight before mixing. Direct division
        // by 255 changes near-halfway results for some endpoint pairs.
        let weight = (luminance * 32768 + 127) / 255;
        std::array::from_fn(|channel| {
            // Native RGB8 decodes the endpoint high bytes before interpolation.
            // Normalizing the complete words can shift an endpoint by one;
            // coloring two branches before Multiply compounds that error.
            let from = self.main[channel] >> 24;
            let to = self.sub[channel] >> 24;
            ((from * (32768 - weight) + to * weight + 16384) >> 15) as u8
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    #[cfg(feature = "render")]
    #[test]
    fn layer_color_rounds_weight_to_q15_before_interpolation() {
        let effect = LayerColorEffect {
            enabled_raw: 1,
            main: [0, 229 << 24, 37 << 24],
            sub: [229 << 24, 0, 37 << 24],
        };
        // 229 * 103 / 255 is just below 92.5. The Q15 weight
        // moves the product above that midpoint in either direction.
        assert_eq!(effect.map_rgb([103; 3]), [93, 136, 37]);
        assert_eq!(effect.map_rgb([152; 3]), [136, 93, 37]);
        // At this midpoint Q14 would give 44 instead.
        let narrow = LayerColorEffect {
            main: [0; 3],
            sub: [94 << 24; 3],
            ..effect
        };
        assert_eq!(narrow.map_rgb([118; 3]), [43; 3]);
        for gray in 0..=255_u8 {
            let [up, down, constant] = effect.map_rgb([gray; 3]);
            assert_eq!(u16::from(up) + u16::from(down), 229);
            assert_eq!(constant, 37);
        }
    }

    #[cfg(feature = "render")]
    #[test]
    fn native_layer_color_endpoints_use_high_bytes() {
        let effect = LayerColorEffect {
            enabled_raw: 1,
            main: [0xff00_0000, 0x7fff_ffff, 0x0100_0000],
            sub: [0x0101_0101, 0xffff_fffe, 0x8000_0000],
        };
        // Native opaque black/white tone controls retain these RGB8 endpoints.
        assert_eq!(effect.map_rgb([0; 3]), [255, 127, 1]);
        assert_eq!(effect.map_rgb([255; 3]), [1, 255, 128]);
    }

    #[test]
    fn enabled_layer_color_requires_complete_bounded_words_but_paper_is_separate() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE Layer (MainId INTEGER, LayerType INTEGER, DrawColorEnable INTEGER,
             DrawColorMainRed INTEGER, DrawColorMainGreen INTEGER, DrawColorMainBlue INTEGER,
             DrawColorSubRed INTEGER, DrawColorSubGreen INTEGER, DrawColorSubBlue INTEGER);
             INSERT INTO Layer VALUES (1, 1, 1, 0, 1, 4294967295, 4294967295, 1, 0);
             INSERT INTO Layer VALUES (2, 1, 1, -1, 0, 0, 0, 0, 0);
             INSERT INTO Layer VALUES (3, 1, 1, 0, 0, 0, 4294967296, 0, 0);
             INSERT INTO Layer VALUES (4, 1, 1, NULL, 0, 0, 0, 0, 0);
             INSERT INTO Layer VALUES (5, 1, 0, NULL, NULL, NULL, NULL, NULL, NULL);
             INSERT INTO Layer VALUES (6, 1584, 1, 0, 0, 0, NULL, NULL, NULL);
             INSERT INTO Layer VALUES (7, 1, 2, 0, 0, 0, 0, 0, 0);
             INSERT INTO Layer VALUES (8, 1, 1, 0, 1, 2, NULL, NULL, NULL);
             INSERT INTO Layer VALUES (9, 1, 1, 0, 1, 2, NULL, 1, NULL);",
            )
            .unwrap();
        let database = Database::from_connection(connection).unwrap();
        let color = database.layer_color_effect(1).unwrap().unwrap();
        assert_eq!(color.main_rgb_raw(), [0, 1, u32::MAX]);
        assert_eq!(color.sub_rgb_raw(), [u32::MAX, 1, 0]);
        assert_eq!(
            database
                .layer_color_effect(8)
                .unwrap()
                .unwrap()
                .sub_rgb_raw(),
            [u32::MAX; 3]
        );
        for id in [2, 3, 4, 9] {
            assert!(matches!(
                database.layer_color_effect(id),
                Err(Error::InvalidDocument { .. })
            ));
        }
        for id in [5, 6, 999] {
            assert_eq!(database.layer_color_effect(id).unwrap(), None);
        }
        assert_eq!(
            database
                .layer_color_effect(7)
                .unwrap()
                .unwrap()
                .enabled_raw(),
            2
        );
    }
}

/// One named parameter record in a version-two layer-effect payload.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LayerEffectSection {
    name: String,
    parameters: Box<[u8]>,
}

impl LayerEffectSection {
    /// Native record name, retained verbatim.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Parameter bytes, excluding the record name and any size prefix.
    #[must_use]
    pub fn parameters(&self) -> &[u8] {
        &self.parameters
    }
}

/// Bounded layer-effect metadata, including opaque future attributes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LayerEffects {
    version: u32,
    raw: Box<[u8]>,
    sections: Vec<LayerEffectSection>,
    trailing: Box<[u8]>,
}

/// Parameters of an enabled outer edge effect.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LayerEdgeEffect {
    width: f64,
    reflect_opacity: Option<u32>,
    antialias: Option<u32>,
    color: [u32; 3],
}

/// Confirmed controls of an enabled tone effect.
///
/// Other controls remain in the effect section's parameter bytes. Reading
/// these values does not imply support for rendering the stored tone pattern.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LayerToneEffect {
    resolution: f64,
    frequency: f64,
    color_source: u32,
    specified_density: u32,
    shape: u32,
    angle: u32,
    noise_size: u32,
    noise_coefficient: u32,
    #[cfg(feature = "render")]
    pub(crate) linear_noise: bool,
    position: [f64; 2],
}

/// Enabled image-material texture controls retained without normalization.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LayerTextureEffect {
    strength: u32,
    reference: u32,
}

/// Confirmed controls of an enabled line-extraction record.
///
/// Unrecognized controls remain available through the complete effect section.
/// Reading this metadata does not imply support for rendering every setting.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LayerLineEffect {
    black_fill: u32,
    black_threshold: u32,
    posterization: u32,
    width: u32,
    detection: u32,
    directions: [u32; 4],
    method: u32,
    monochrome_density: u64,
    monochrome_garbage: u64,
}

impl LayerLineEffect {
    /// Material-only detection method: measured gray zero and monochrome one.
    /// Future words are retained; reading them does not imply rendering support.
    #[must_use]
    pub const fn detection_method_raw(self) -> u32 {
        self.method
    }

    /// Stored monochrome density parameter, rather than the displayed UI value.
    /// Native raw 2.0 displays line density 8.0. Future/nonfinite bits are retained.
    #[must_use]
    pub fn monochrome_density_parameter_raw(self) -> f64 {
        f64::from_bits(self.monochrome_density)
    }

    /// Stored material-only monochrome garbage-removal parameter.
    /// Future/nonfinite bits are retained without clamping.
    #[must_use]
    pub fn monochrome_garbage_removal_raw(self) -> f64 {
        f64::from_bits(self.monochrome_garbage)
    }

    /// Stored "posterize before extraction" switch, including future words.
    #[must_use]
    pub const fn posterization_enabled_raw(self) -> u32 {
        self.posterization
    }

    /// Stored black-fill switch; measured Boolean values are zero and one.
    #[must_use]
    pub const fn black_fill_enabled_raw(self) -> u32 {
        self.black_fill
    }

    /// Packed inverse grayscale word used by the black-fill threshold.
    /// For example, the UI threshold 15 is stored as `0xf0f0_f0f0`.
    #[must_use]
    pub const fn black_fill_threshold_word_raw(self) -> u32 {
        self.black_threshold
    }

    /// Stored line-width adjustment word, without signed-value interpretation.
    #[must_use]
    pub const fn width_adjustment_raw(self) -> u32 {
        self.width
    }

    /// Inverse detection amount: the measured UI value is `255 - raw`.
    /// Future words outside that range are retained.
    #[must_use]
    pub const fn detection_raw(self) -> u32 {
        self.detection
    }

    /// Enable words in storage order: left, up, right, down.
    #[must_use]
    pub const fn directions_raw(self) -> [u32; 4] {
        self.directions
    }
}

impl LayerTextureEffect {
    /// Stored percentage word; measured Native controls include 1, 30 and 100.
    #[must_use]
    pub const fn strength_raw(self) -> u32 {
        self.strength
    }

    /// Stored tonal-reference word, preserved across Native texture saves.
    #[must_use]
    pub const fn reference_word_raw(self) -> u32 {
        self.reference
    }
}

impl LayerToneEffect {
    /// Resolution stored in the tone record, in dots per inch.
    #[must_use]
    pub const fn stored_resolution(self) -> f64 {
        self.resolution
    }

    /// Maximum pitch for the 45-degree circular threshold table.
    #[cfg(feature = "render")]
    pub(crate) const MAX_DIAGONAL_PITCH: f64 = 240.0;

    #[cfg(feature = "render")]
    pub(crate) fn screen_pitch(self) -> f64 {
        (self.resolution / self.frequency).max(3.0)
    }

    /// Stored tone frequency, in lines per inch.
    #[must_use]
    pub const fn frequency(self) -> f64 {
        self.frequency
    }

    /// Raw color-source selector: image color zero, luminance one, and
    /// specified density two on measured fill layers.
    #[must_use]
    pub const fn color_source_raw(self) -> u32 {
        self.color_source
    }

    #[cfg(feature = "render")]
    pub(crate) fn raster_density_screen(self) -> bool {
        matches!(self.resolution, 72.0 | 600.0)
            && self.frequency == 60.0
            && self.shape == 1
            && self.angle == 45
            && [[0.0, 0.0], [-7.0, 3.0]].contains(&self.position)
            && self.color_source <= 1
    }

    /// Stored density percentage used by the specified-density selector (two).
    ///
    /// CSP fill-tone controls store this word separately from the fill color;
    /// an observed 17-percent control stores 17. The word is retained for other
    /// selectors and future values without clamping. Reading it does not imply
    /// rendering support for fill tones or for an unknown percentage.
    #[must_use]
    pub const fn specified_density_percent_raw(self) -> u32 {
        self.specified_density
    }

    /// Raw dot-shape selector. Measured UI shapes use 1 through 24 in menu
    /// order, starting with circle (1). Future words are retained.
    #[must_use]
    pub const fn dot_shape_raw(self) -> u32 {
        self.shape
    }

    /// Stored angle word, without normalizing future values.
    #[must_use]
    pub const fn angle_raw(self) -> u32 {
        self.angle
    }

    /// Stored noise-size word. The measured UI range is 10 through 1000.
    /// Reading a value does not imply rendering support for that setting.
    #[must_use]
    pub const fn noise_size_raw(self) -> u32 {
        self.noise_size
    }

    /// Stored noise stretch coefficient, without normalizing future words.
    /// The measured UI range is zero through 1000.
    #[must_use]
    pub const fn noise_coefficient_raw(self) -> u32 {
        self.noise_coefficient
    }

    /// Stored X/Y pattern position, without normalizing future values.
    /// Reading these coordinates does not imply rendering support for them.
    #[must_use]
    pub const fn dot_position(self) -> [f64; 2] {
        self.position
    }

    #[cfg(feature = "render")]
    fn has_legacy_position(self) -> bool {
        [[0.0, 0.0], [-7.0, 3.0], [7.0, -3.0], [1.0, 1.0]].contains(&self.position)
    }
}

/// Parameters retained for an enabled watercolor boundary effect.
///
/// Both expression styles retain their own controls. Reading these values does
/// not imply that every expression, input alpha or combination can be rendered.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LayerWaterEdgeEffect {
    range: f64,
    transparency: f64,
    brightness: f64,
    blur: f64,
    expression: u32,
    strength: f64,
    vividness: f64,
}

impl LayerWaterEdgeEffect {
    /// Stored boundary range, before native pixel-radius quantization.
    #[must_use]
    pub const fn range(self) -> f64 {
        self.range
    }
    /// Retained normal-expression transparency influence.
    #[must_use]
    pub const fn transparency_influence(self) -> f64 {
        self.transparency
    }
    /// Retained normal-expression brightness influence.
    #[must_use]
    pub const fn brightness_influence(self) -> f64 {
        self.brightness
    }
    /// Retained normal-expression blur width.
    #[must_use]
    pub const fn blur_width(self) -> f64 {
        self.blur
    }
    /// Raw expression selector: measured normal zero and vivid one.
    #[must_use]
    pub const fn expression_raw(self) -> u32 {
        self.expression
    }
    /// Retained vivid-expression strength.
    #[must_use]
    pub const fn strength(self) -> f64 {
        self.strength
    }
    /// Retained vivid-expression vividness influence.
    #[must_use]
    pub const fn vividness(self) -> f64 {
        self.vividness
    }
}

impl LayerEdgeEffect {
    /// Stored edge width in canvas pixels.
    #[must_use]
    pub const fn width(self) -> f64 {
        self.width
    }

    /// Stored drawing-opacity reflection selector, if the trailer includes it.
    #[must_use]
    pub const fn opacity_reflection_raw(self) -> Option<u32> {
        self.reflect_opacity
    }

    /// Stored border antialiasing selector. Inactive when reflection is on.
    #[must_use]
    pub const fn antialias_raw(self) -> Option<u32> {
        self.antialias
    }

    /// Raw RGB words of the edge color.
    #[must_use]
    pub const fn rgb_raw(self) -> [u32; 3] {
        self.color
    }
}

impl LayerEffects {
    #[cfg(feature = "render")]
    pub(crate) fn active(&self) -> Option<bool> {
        if self.version != 2
            || self.sections.len() != 8
            || (self.trailing.as_ref() != [1_u32, 1, 200, 1, 1].map(u32::to_be_bytes).concat()
                && !((self.raster_trailer() || self.legacy_print_trailer())
                    && [0, 1, 2, 7]
                        .iter()
                        .all(|&i| self.sections[i].parameters.get(..4) == Some(&[0; 4])))
                && self.calibrated_texture().is_none()
                && self.calibrated_fill_tone().is_none()
                && self.calibrated_tone().is_none()
                && self.calibrated_line().is_none()
                && self.calibrated_line_tone().is_none()
                && self.calibrated_edge_parameters(false).is_none()
                && self.legacy_simple_edge().is_none()
                && self.calibrated_material_monochrome().is_none())
        {
            return None;
        }
        let mut active = false;
        for index in [0, 1, 2, 7] {
            let bytes = self.sections[index].parameters.get(..4)?;
            match u32::from_be_bytes(bytes.try_into().unwrap()) {
                0 => {}
                1 => active = true,
                _ => return None,
            }
        }
        Some(active)
    }
    /// Stored payload version. Unknown versions retain their raw attributes.
    #[must_use]
    pub const fn version(&self) -> u32 {
        self.version
    }

    /// Complete native parameter payload, including its length and version.
    #[must_use]
    pub fn raw_attributes(&self) -> &[u8] {
        &self.raw
    }

    /// Recognized version-two records in storage order.
    #[must_use]
    pub fn sections(&self) -> &[LayerEffectSection] {
        &self.sections
    }

    /// Original bytes after the last recognized record.
    #[must_use]
    pub fn trailing_attributes(&self) -> &[u8] {
        &self.trailing
    }

    // Older records can omit just the final tone selector, preserving
    // the boundary opacity selector immediately after the threshold.
    fn short_edge_trailer(&self) -> bool {
        matches!(
            self.trailing.as_ref(),
            [0, 0, 0, 1, 0, 0, 0, 0 | 1, 0, 0, 0, 200, 0, 0, 0, 0]
        )
    }

    /// Enabled edge parameters, when the version and first record are recognized.
    /// Other effects and rendering compatibility must be checked separately.
    #[must_use]
    pub fn edge(&self) -> Option<LayerEdgeEffect> {
        let section = self.sections.first()?;
        if section.name != "EffectEdge" || section.parameters.len() != 24 {
            return None;
        }
        let p = &section.parameters;
        if u32::from_be_bytes(p[..4].try_into().unwrap()) != 1 {
            return None;
        }
        let trailer_word = |start: usize| {
            if self.trailing.len() != 20
                && !self.short_edge_trailer()
                && !(start == 4
                    && matches!(
                        self.trailing.as_ref(),
                        [0, 0, 0, 1, 0, 0, 0, 0 | 1, 0, 0, 0, 200]
                    ))
            {
                return None;
            }
            self.trailing
                .get(start..start + 4)
                .map(|bytes| u32::from_be_bytes(bytes.try_into().unwrap()))
        };
        Some(LayerEdgeEffect {
            reflect_opacity: trailer_word(12),
            antialias: trailer_word(4),
            width: f64::from_be_bytes(p[4..12].try_into().unwrap()),
            color: std::array::from_fn(|i| {
                u32::from_be_bytes(p[12 + i * 4..16 + i * 4].try_into().unwrap())
            }),
        })
    }

    /// Enabled tone controls in the recognized fixed-size record.
    ///
    /// Future selectors are retained. Other controls and rendering
    /// compatibility must be checked separately.
    #[must_use]
    pub fn tone(&self) -> Option<LayerToneEffect> {
        let p = &self
            .sections
            .iter()
            .find(|s| s.name == "EffectTone")?
            .parameters;
        if p.len() != 76 || u32::from_be_bytes(p[..4].try_into().unwrap()) != 1 {
            return None;
        }
        Some(LayerToneEffect {
            #[cfg(feature = "render")]
            linear_noise: false,
            resolution: f64::from_be_bytes(p[4..12].try_into().unwrap()),
            frequency: f64::from_be_bytes(p[24..32].try_into().unwrap()),
            color_source: u32::from_be_bytes(p[16..20].try_into().unwrap()),
            specified_density: u32::from_be_bytes(p[20..24].try_into().unwrap()),
            shape: u32::from_be_bytes(p[12..16].try_into().unwrap()),
            angle: u32::from_be_bytes(p[40..44].try_into().unwrap()),
            noise_size: u32::from_be_bytes(p[44..48].try_into().unwrap()),
            noise_coefficient: u32::from_be_bytes(p[48..52].try_into().unwrap()),
            position: std::array::from_fn(|i| {
                f64::from_be_bytes(p[60 + i * 8..68 + i * 8].try_into().unwrap())
            }),
        })
    }

    /// Stored "reflect layer opacity" word for tone generation.
    ///
    /// Measured Boolean values are zero and one. Future words are retained;
    /// missing or differently sized records return `None`.
    #[must_use]
    pub fn tone_opacity_reflection_raw(&self) -> Option<u32> {
        let p = &self
            .sections
            .iter()
            .find(|s| s.name == "EffectApplyOpacity")?
            .parameters;
        Some(u32::from_be_bytes(p.as_ref().try_into().ok()?))
    }

    /// Stored tone-posterization enable word, including future values.
    #[must_use]
    pub fn tone_posterization_enabled_raw(&self) -> Option<u32> {
        let p = &self
            .sections
            .iter()
            .find(|s| s.name == "EffectTonePosterize")?
            .parameters;
        Some(u32::from_be_bytes(p.get(..4)?.try_into().ok()?))
    }

    /// Stored tone nodes as `[input_position, output_density_percent]`.
    ///
    /// Nodes are borrowed without allocation, including when disabled.
    /// Empty lists and future words are retained; rendering is checked separately.
    #[must_use]
    pub fn tone_posterization_points_raw(
        &self,
    ) -> Option<impl ExactSizeIterator<Item = [u32; 2]> + '_> {
        let p = &self
            .sections
            .iter()
            .find(|s| s.name == "EffectTonePosterize")?
            .parameters;
        let count = usize::try_from(u32::from_be_bytes(p.get(4..8)?.try_into().ok()?)).ok()?;
        if p.len() != count.checked_mul(8)?.checked_add(8)? {
            return None;
        }
        Some(p[8..].as_chunks::<8>().0.iter().map(|pair| {
            [
                u32::from_be_bytes(pair[..4].try_into().unwrap()),
                u32::from_be_bytes(pair[4..].try_into().unwrap()),
            ]
        }))
    }

    /// Enabled image-material texture parameters in a recognized record.
    /// Reading future words does not imply support for rendering them.
    #[must_use]
    pub fn texture(&self) -> Option<LayerTextureEffect> {
        let p = &self
            .sections
            .iter()
            .find(|s| s.name == "EffectTextureMap")?
            .parameters;
        if p.len() != 12 || p[..4] != 1_u32.to_be_bytes() {
            return None;
        }
        Some(LayerTextureEffect {
            strength: u32::from_be_bytes(p[4..8].try_into().unwrap()),
            reference: u32::from_be_bytes(p[8..12].try_into().unwrap()),
        })
    }

    /// Enabled line-extraction controls in a recognized variable-size record.
    /// Unknown selector values are retained; rendering is checked separately.
    #[must_use]
    pub fn line(&self) -> Option<LayerLineEffect> {
        let p = self.line_parameters()?;
        let word = |offset| u32::from_be_bytes(p[offset..offset + 4].try_into().unwrap());
        Some(LayerLineEffect {
            black_fill: word(4),
            black_threshold: word(8),
            posterization: word(12),
            width: word(20),
            detection: word(28),
            directions: std::array::from_fn(|i| word(56 + i * 8)),
            method: word(24),
            monochrome_density: u64::from_be_bytes(p[32..40].try_into().unwrap()),
            monochrome_garbage: u64::from_be_bytes(p[40..48].try_into().unwrap()),
        })
    }

    /// Stored posterization nodes as `[input_position, output_density_percent]`.
    ///
    /// This borrows the enabled line record without allocating. Unknown words
    /// and an empty node list are retained; rendering is checked separately.
    #[must_use]
    pub fn line_posterization_points_raw(
        &self,
    ) -> Option<impl ExactSizeIterator<Item = [u32; 2]> + '_> {
        let p = self.line_parameters()?;
        Some(p[88..].as_chunks::<8>().0.iter().map(|pair| {
            [
                u32::from_be_bytes(pair[..4].try_into().unwrap()),
                u32::from_be_bytes(pair[4..].try_into().unwrap()),
            ]
        }))
    }

    fn line_parameters(&self) -> Option<&[u8]> {
        let p = &self
            .sections
            .iter()
            .find(|s| s.name == "EffectLine")?
            .parameters;
        if p.len() < 88 || p[..4] != 1_u32.to_be_bytes() {
            return None;
        }
        let word = |offset| u32::from_be_bytes(p[offset..offset + 4].try_into().unwrap());
        let count = usize::try_from(word(84)).ok()?;
        if count.checked_mul(8)?.checked_add(88)? != p.len()
            || word(48) != 4
            || (0..4).any(|i| word(52 + i * 8) != i as u32)
        {
            return None;
        }
        Some(p)
    }

    #[cfg(feature = "render")]
    pub(crate) fn default_raster_line(&self) -> bool {
        self.line_controls(false).is_some_and(|line| {
            line.black_fill == 1
                && line.black_threshold == 0xf0f0_f0f0
                && line.posterization == 0
                && line.width == 0
                && line.detection == 15
                && line.directions == [1; 4]
        })
    }

    #[cfg(feature = "render")]
    pub(crate) fn boundary_line_overlay(&self) -> Option<LayerLineEffect> {
        if self.edge().is_some()
            && (self.water_edge().is_some() || self.default_raster_tone())
            && self.default_raster_line()
        {
            self.line()
        } else {
            None
        }
    }

    #[cfg(feature = "render")]
    pub(crate) fn calibrated_line(&self) -> Option<LayerLineEffect> {
        self.calibrated_line_with_tone(false)
    }

    #[cfg(feature = "render")]
    fn calibrated_line_with_tone(&self, allow_tone: bool) -> Option<LayerLineEffect> {
        self.calibrated_line_parameters(allow_tone, false)
    }

    #[cfg(feature = "render")]
    pub(crate) fn calibrated_material_monochrome(&self) -> Option<LayerLineEffect> {
        let line = self.calibrated_line_parameters(false, true)?;
        ((line.black_fill == 1 || line.black_threshold == 0xf0f0_f0f0)
            && line.width <= 5
            && line.detection == 15)
            .then_some(line)
    }

    #[cfg(feature = "render")]
    fn line_controls(&self, monochrome: bool) -> Option<LayerLineEffect> {
        let line = self.line()?;
        if self.sections.len() != 8
            || line.black_fill > 1
            || line.posterization > 1
            || line.width > 5
            || line.detection > 255
            || line.directions.iter().any(|&value| value > 1)
            || line
                .black_threshold
                .to_be_bytes()
                .windows(2)
                .any(|w| w[0] != w[1])
        {
            return None;
        }
        let p = &self.sections[7].parameters;
        for offset in [16, 24] {
            let expected = u32::from(monochrome && offset == 24);
            if p.get(offset..offset + 4)? != expected.to_be_bytes() {
                return None;
            }
        }
        for offset in [32, 40] {
            let bytes: [u8; 8] = p.get(offset..offset + 8)?.try_into().ok()?;
            let value = f64::from_be_bytes(bytes);
            if if monochrome {
                !value.is_finite() || !(0.0..=10.0).contains(&value)
            } else {
                value != 5.0
            } {
                return None;
            }
        }
        let mut points = self.line_posterization_points_raw()?;
        if !(1..=8).contains(&points.len())
            || points.any(|[position, density]| position > 255 || density > 100)
            || self.sections[3].parameters.as_ref() != 1_u32.to_be_bytes()
        {
            return None;
        }
        Some(line)
    }

    #[cfg(feature = "render")]
    fn calibrated_line_parameters(
        &self,
        allow_tone: bool,
        monochrome: bool,
    ) -> Option<LayerLineEffect> {
        let line = self.line_controls(monochrome)?;
        if self.trailing.as_ref() != [1_u32, 1, 200, 1, 1].map(u32::to_be_bytes).concat()
            && !(!monochrome && !allow_tone && self.legacy_print_trailer() && self.edge().is_none())
            // EX 5.1.4 writes a zero leading word for standalone raster lines,
            // including edited controls. The combination rules below still
            // require measured settings for other active effects.
            && !((monochrome || !allow_tone || self.default_raster_line()) && self.raster_trailer())
        {
            return None;
        }
        for index in [0, 1, 2] {
            if index == 0
                && !monochrome
                && !allow_tone
                && self.edge().is_some()
                && self.default_raster_line()
                && self.calibrated_edge_parameters(false).is_some()
            {
                continue;
            }
            if index == 1 && allow_tone {
                continue;
            }
            if self.sections[index].parameters.get(..4)? != [0; 4] {
                return None;
            }
        }
        Some(line)
    }

    #[cfg(feature = "render")]
    pub(crate) fn calibrated_edge_texture(&self) -> Option<(LayerEdgeEffect, LayerTextureEffect)> {
        let edge = self.edge()?;
        let texture = self.texture()?;
        if self.sections.len() != 8
            || ![0.5, 2.0, 5.0, 10.0].contains(&edge.width())
            || !(1..=100).contains(&texture.strength)
            || self.sections[3].parameters.as_ref() != 1_u32.to_be_bytes()
            || self.trailing.as_ref() != [1_u32, 1, 200, 1, 1].map(u32::to_be_bytes).concat()
        {
            return None;
        }
        for name in ["EffectTone", "EffectWaterEdge", "EffectLine"] {
            if self
                .sections
                .iter()
                .find(|s| s.name == name)?
                .parameters
                .get(..4)?
                != [0; 4]
            {
                return None;
            }
        }
        Some((edge, texture))
    }

    #[cfg(feature = "render")]
    pub(crate) fn calibrated_standard_texture(
        &self,
    ) -> Option<(LayerWaterEdgeEffect, LayerTextureEffect)> {
        let water = self.water_edge()?;
        let texture = self.texture()?;
        if self.sections.len() != 8
            || water.expression != 0
            || !(1.0..=20.0).contains(&water.range)
            || !(1.0..=100.0).contains(&water.transparency)
            || !(0.0..=100.0).contains(&water.brightness)
            || !(0.0..=10.0).contains(&water.blur)
            || !(1..=100).contains(&texture.strength)
            || self.sections[3].parameters.as_ref() != 1_u32.to_be_bytes()
            || self.trailing.as_ref() != [1_u32, 1, 200, 1, 1].map(u32::to_be_bytes).concat()
        {
            return None;
        }
        for name in ["EffectTone", "EffectLine"] {
            if self
                .sections
                .iter()
                .find(|s| s.name == name)?
                .parameters
                .get(..4)?
                != [0; 4]
            {
                return None;
            }
        }
        Some((water, texture))
    }

    #[cfg(feature = "render")]
    pub(crate) fn calibrated_texture(&self) -> Option<LayerTextureEffect> {
        if let Some((_, texture)) = self.calibrated_edge_texture() {
            return Some(texture);
        }
        if let Some((_, texture)) = self.calibrated_standard_texture() {
            return Some(texture);
        }
        let effect = self.texture()?;
        if !(1..=100).contains(&effect.strength) || self.sections.len() != 8 {
            return None;
        }
        for index in [0, 1, 7] {
            if self.sections[index].parameters.get(..4)? != [0; 4] {
                return None;
            }
        }
        if self.sections[3].parameters.as_ref() != 1_u32.to_be_bytes()
            || self.trailing.as_ref() != [0_u32, 1, 200, 1, 1].map(u32::to_be_bytes).concat()
        {
            return None;
        }
        Some(effect)
    }

    /// Enabled watercolor parameters in the recognized version-two record.
    /// Inactive controls and future expression selectors remain available.
    #[must_use]
    pub fn water_edge(&self) -> Option<LayerWaterEdgeEffect> {
        self.edge()?;
        let p = &self
            .sections
            .iter()
            .find(|s| s.name == "EffectWaterEdge")?
            .parameters;
        if p.len() != 56 || u32::from_be_bytes(p[..4].try_into().unwrap()) != 1 {
            return None;
        }
        let number = |start| f64::from_be_bytes(p[start..start + 8].try_into().unwrap());
        Some(LayerWaterEdgeEffect {
            range: number(4),
            transparency: number(12),
            brightness: number(20),
            blur: number(28),
            expression: u32::from_be_bytes(p[36..40].try_into().unwrap()),
            strength: number(40),
            vividness: number(48),
        })
    }

    #[cfg(feature = "render")]
    // EX 5.1.4 can save a zero leading trailer word on a raster without a border.
    pub(crate) fn raster_trailer(&self) -> bool {
        self.trailing.as_ref() == [0_u32, 1, 200, 1, 1].map(u32::to_be_bytes).concat()
    }

    #[cfg(feature = "render")]
    pub(crate) fn default_raster_boundary(&self) -> bool {
        if let Some(water) = self.water_edge() {
            water.range == 2.0
                && match water.expression {
                    0 => {
                        water.transparency == 50.0 && water.brightness == 20.0 && water.blur == 10.0
                    }
                    1 => water.strength == 100.0 && water.vividness == 50.0,
                    _ => false,
                }
        } else {
            self.edge()
                .is_some_and(|edge| edge.width == 3.0 && edge.color == [u32::MAX; 3])
        }
    }

    #[cfg(feature = "render")]
    pub(crate) fn default_raster_tone(&self) -> bool {
        self.default_raster_screen() && self.tone().is_some_and(|t| t.shape == 1)
    }

    #[cfg(feature = "render")]
    pub(crate) fn default_raster_screen(&self) -> bool {
        self.tone().is_some_and(|t| {
            t.resolution == 72.0
                && t.frequency == 60.0
                && t.color_source == 0
                && (1..=24).contains(&t.shape)
                && t.angle == 45
                && t.position == [0.0; 2]
        }) && self.tone_opacity_reflection_raw() == Some(1)
            && self.tone_posterization_enabled_raw() == Some(0)
    }

    #[cfg(feature = "render")]
    // Converted print screens store a signed pixel origin in the legacy
    // integer fields. The later double-precision origin is empty.
    pub(crate) fn legacy_print_trailer(&self) -> bool {
        self.version == 2
            && matches!(self.trailing.len(), 12)
            && [0u32, 1]
                .into_iter()
                .any(|v| self.trailing.as_ref() == [v, 1, 200].map(u32::to_be_bytes).concat())
            && self.sections.len() == 8
            && self.sections[6].parameters.len() == 36
            && self.sections[6].parameters.get(..4) == Some(&[0; 4])
    }

    #[cfg(feature = "render")]
    pub(crate) fn print_tone(&self) -> Option<LayerToneEffect> {
        self.print_screen_parameters(false)
    }

    #[cfg(feature = "render")]
    fn print_screen_parameters(&self, with_edge: bool) -> Option<LayerToneEffect> {
        let mut tone = self.tone()?;
        if self.version != 2
            || self.sections.len() != 8
            || !(self.raster_trailer()
                || self.legacy_print_trailer()
                || self.trailing.as_ref() == [0_u32, 1, 100, 1, 1].map(u32::to_be_bytes).concat())
            || !matches!(tone.resolution, 600. | 720.)
            || !(matches!(tone.shape, 1 | 7)
                || matches!(tone.shape, 4 | 5) && tone.color_source == 2
                || tone.shape == 4
                    && tone.color_source == 1
                    && tone.angle % 90 == 45
                    && (tone.screen_pitch() >= 21. || tone.screen_pitch() <= 10.))
            || tone.angle >= 360
            || (tone.angle % 90 != 45
                && tone.screen_pitch()
                    > if tone.angle.is_multiple_of(90) {
                        14.
                    } else {
                        10.
                    }
                && tone.color_source != 2
                && tone.shape != 7)
            || !(5.0..=85.).contains(&tone.frequency)
            || tone.screen_pitch() > 120.
            || tone.color_source > 2
            || tone.specified_density > 100
            || !(10..=1000).contains(&tone.noise_size)
            || (tone.noise_coefficient != 0 && (tone.shape != 7 || tone.noise_coefficient > 1000))
            || tone
                .position
                .iter()
                .any(|v| v.fract() != 0. || v.abs() > 32768.)
            || !matches!(self.tone_opacity_reflection_raw(), Some(0 | 1))
            || self.tone_posterization_enabled_raw() != Some(0)
            || (!with_edge && self.sections[0].parameters.get(..4) != Some(&[0; 4]))
            || [2, 7]
                .iter()
                .any(|&i| self.sections[i].parameters.get(..4) != Some(&[0; 4]))
        {
            return None;
        }
        let p = &self.sections[1].parameters;
        if p.get(32..40)? != [0, 0, 0, 1, 0, 0, 0, 0] {
            return None;
        }
        for (value, i) in tone.position.iter_mut().zip([52, 56]) {
            *value += f64::from(i32::from_be_bytes(p[i..i + 4].try_into().unwrap()));
            if *value < i32::MIN as f64 || *value > i32::MAX as f64 {
                return None;
            }
        }
        tone.linear_noise = tone.shape == 7
            && self.trailing.as_ref() == [0_u32, 1, 100, 1, 1].map(u32::to_be_bytes).concat();
        Some(tone)
    }

    #[cfg(feature = "render")]
    pub(crate) fn calibrated_tone(&self) -> Option<LayerToneEffect> {
        if let Some(t) = self.print_tone() {
            return (t.color_source != 2).then_some(t);
        }
        self.calibrated_tone_with_line(false)
            .or_else(|| self.calibrated_edge_tone().map(|(_, tone)| tone))
            .or_else(|| self.calibrated_standard_tone().map(|(_, tone)| tone))
            .or_else(|| {
                self.calibrated_vivid_water()?;
                self.calibrated_tone_parameters(false, false, true)
            })
    }

    #[cfg(feature = "render")]
    pub(crate) fn calibrated_fill_tone(&self) -> Option<LayerToneEffect> {
        if let Some(t) = self.print_tone() {
            return (t.color_source == 2).then_some(t);
        }
        let tone = self.calibrated_tone_parameters(false, true, false)?;
        (tone.color_source == 2
            && tone.specified_density <= 100
            && (tone.shape == 7
                && tone.resolution == 72.0
                && tone.noise_size == 23
                && tone.frequency == 60.0
                && tone.angle == 45
                || tone.shape == 1
                    && matches!(tone.resolution, 72.0 | 600.0)
                    && (5.0..=85.0).contains(&tone.frequency)
                    && tone.screen_pitch() <= 120.0
                    && tone.angle < 360
                    && tone.noise_size == 10)
            && tone.noise_coefficient == 0
            && tone.position == [0.0; 2]
            && self.tone_opacity_reflection_raw() == Some(1)
            && self.tone_posterization_enabled_raw() == Some(0))
        .then_some(tone)
    }

    #[cfg(feature = "render")]
    fn calibrated_tone_with_line(&self, allow_line: bool) -> Option<LayerToneEffect> {
        self.calibrated_tone_parameters(allow_line, false, false)
    }

    #[cfg(feature = "render")]
    fn calibrated_tone_parameters(
        &self,
        allow_line: bool,
        allow_fill: bool,
        allow_edge: bool,
    ) -> Option<LayerToneEffect> {
        let tone = self.tone()?;
        // The circular 45° screen rounds after projecting the pitch. Other shapes
        // and rotations have independent, smaller work tables.
        let print_circle = matches!(
            tone.resolution,
            72.0 | 96.0 | 144.0 | 300.0 | 350.0 | 600.0 | 1200.0
        ) && (5.0..=85.0).contains(&tone.frequency)
            && tone.shape == 1
            && tone.angle == 45
            && tone.color_source == 0
            && !allow_fill
            && !allow_edge
            && !allow_line
            && tone.screen_pitch() <= LayerToneEffect::MAX_DIAGONAL_PITCH;
        // General rotations use a bounded, discrete lattice. Keep the
        // larger print screen separate from the small-cell renderer.
        let standalone_screen = tone.angle < 360
            && tone.color_source == 0
            && matches!(tone.resolution, 72.0 | 600.0)
            && tone.frequency == 60.0
            && tone
                .position
                .iter()
                .all(|p| p.fract() == 0.0 && (-100.0..=100.0).contains(p))
            && self.raster_trailer()
            && !allow_fill
            && !allow_edge
            && !allow_line;
        let rotated_circle = standalone_screen && tone.shape == 1;
        let raster_noise = standalone_screen
            && tone.shape == 7
            && (10..=1000).contains(&tone.noise_size)
            && tone.noise_coefficient <= 1000;
        // A 600 dpi, 60 lpi diagonal cell has 7² + 7² samples. Only
        // standalone raster screens use this extended shape range.
        let print_shape = standalone_screen
            && tone.resolution == 600.0
            && tone.angle == 45
            && tone.position == [0.0; 2]
            && tone.noise_size == 30
            && tone.noise_coefficient == 0;
        let density_screen =
            tone.raster_density_screen() && !allow_fill && !allow_edge && !allow_line;
        let fill_circle =
            allow_fill && tone.shape == 1 && tone.color_source == 2 && tone.noise_size == 10;
        let frequency_measured = fill_circle
            || density_screen
            || raster_noise
            || print_shape
            || rotated_circle
            || print_circle
            || (tone.resolution == 72.0
                && matches!(
                    tone.frequency,
                    8.0 | 9.0 | 10.0 | 12.0 | 14.4 | 18.0 | 30.0 | 60.0
                ))
            || (matches!(tone.resolution, 96.0 | 144.0 | 300.0 | 600.0)
                && [8.0, 9.0, 10.0]
                    .into_iter()
                    .any(|f| tone.frequency == tone.resolution * f / 72.0));
        let angle_measured = fill_circle
            || rotated_circle
            || matches!(tone.angle, 0 | 15 | 30 | 45 | 60 | 75)
            || (tone.angle == 90 && tone.shape == 1 && matches!(tone.frequency, 30.0 | 60.0));
        if !frequency_measured
            || tone.color_source > if allow_fill { 2 } else { 1 }
            || !matches!(tone.shape, 1..=24)
            || (tone.shape >= 7 && tone.resolution != 72.0 && !print_shape && !raster_noise)
            || (tone.shape == 7
                && !raster_noise
                && (!matches!(tone.noise_size, 10 | 23 | 30 | 999 | 1000)
                    || !matches!(tone.noise_coefficient, 0 | 1 | 100 | 1000)
                    || !matches!(tone.angle, 0 | 45 | 90 | 135)))
            || (tone.shape != 7
                && (!angle_measured
                    || (!fill_circle && tone.noise_size != 30)
                    || tone.noise_coefficient != 0))
            || self.sections.len() != 8
        {
            return None;
        }
        let p = &self.sections[1].parameters;
        for (offset, value) in [(20, 20_u32), (32, 1), (36, 0)] {
            if allow_fill && offset == 20 {
                continue;
            }
            if p.get(offset..offset + 4)? != value.to_be_bytes() {
                return None;
            }
        }
        if p.get(52..60)? != [0; 8]
            || (!rotated_circle
                && !raster_noise
                && !density_screen
                && (!tone.has_legacy_position()
                    || (tone.position != [0.0; 2] && tone.resolution != 72.0)))
            || (!allow_edge && self.sections[0].parameters.get(..4)? != [0; 4])
            || self.sections[2].parameters.get(..4)? != [0; 4]
            || (!allow_line
                && self.sections[7].parameters.get(..4)? != [0; 4]
                && !(allow_edge && self.default_raster_tone() && self.default_raster_line()))
            || !matches!(self.tone_opacity_reflection_raw(), Some(0 | 1))
            || (tone.resolution != 72.0
                && !density_screen
                && self.tone_opacity_reflection_raw() != Some(1))
            || self.trailing.as_ref()
                != [u32::from(!allow_fill), 1, 200, 1, 1]
                    .map(u32::to_be_bytes)
                    .concat()
                // EX 5.1.4 records the same trailer for all raster dot
                // shapes. Keep fill, edge and line combinations separate.
                && !(!allow_edge
                    && !allow_fill
                    && (!allow_line || self.default_raster_tone())
                    && self.raster_trailer())
        {
            return None;
        }
        match self.tone_posterization_enabled_raw()? {
            0 => {}
            1 if tone.resolution == 72.0 || density_screen => {
                let mut points = self.tone_posterization_points_raw()?;
                if !(1..=8).contains(&points.len())
                    || points.any(|[position, density]| position > 255 || density > 100)
                {
                    return None;
                }
            }
            _ => return None,
        }
        Some(tone)
    }

    #[cfg(feature = "render")]
    pub(crate) fn calibrated_line_tone(&self) -> Option<(LayerLineEffect, LayerToneEffect)> {
        let line = self.calibrated_line_with_tone(true)?;
        let tone = self.calibrated_tone_with_line(true)?;
        if self.tone_opacity_reflection_raw() != Some(1)
            || tone.resolution != 72.0
            || tone.position != [0.0; 2]
            || !matches!(line.directions, [1, 1, 1, 1] | [0, 1, 0, 0] | [1, 0, 1, 0])
            || !matches!(line.detection, 0 | 15 | 128 | 255)
            || !(matches!(line.black_threshold.to_be_bytes()[0], 0 | 128 | 255)
                || self.default_raster_line() && self.default_raster_tone())
        {
            return None;
        }
        Some((line, tone))
    }

    #[cfg(feature = "render")]
    pub(crate) fn calibrated_standard_water(&self) -> Option<LayerWaterEdgeEffect> {
        self.calibrated_standard_water_parameters(false)
            .or_else(|| self.calibrated_standard_tone().map(|(water, _)| water))
            .or_else(|| self.calibrated_standard_texture().map(|(water, _)| water))
    }

    #[cfg(feature = "render")]
    pub(crate) fn calibrated_standard_tone(
        &self,
    ) -> Option<(LayerWaterEdgeEffect, LayerToneEffect)> {
        let water = self.calibrated_standard_water_parameters(true)?;
        let tone = self.calibrated_tone_parameters(false, false, true)?;
        if self.default_raster_boundary() && self.default_raster_tone() {
            return Some((water, tone));
        }
        (tone.resolution == 72.0
            && tone.frequency == 30.0
            && tone.color_source == 1
            && tone.shape == 1
            && tone.angle == 45
            && tone.position == [0.0; 2]
            && self.tone_opacity_reflection_raw() == Some(1)
            && self.tone_posterization_enabled_raw() == Some(0))
        .then_some((water, tone))
    }

    #[cfg(feature = "render")]
    fn calibrated_standard_water_parameters(
        &self,
        allow_tone: bool,
    ) -> Option<LayerWaterEdgeEffect> {
        let effect = self.water_edge()?;
        if effect.expression != 0
            || !(1.0..=20.0).contains(&effect.range)
            || !(1.0..=100.0).contains(&effect.transparency)
            || !(0.0..=100.0).contains(&effect.brightness)
            || !(0.0..=10.0).contains(&effect.blur)
            || self.sections.len() != 8
        {
            return None;
        }
        for name in ["EffectTone", "EffectTextureMap", "EffectLine"] {
            if name == "EffectLine"
                && (!allow_tone || self.default_raster_tone())
                && self.default_raster_boundary()
                && self.default_raster_line()
            {
                continue;
            }
            if allow_tone && name == "EffectTone" {
                continue;
            }
            if self
                .sections
                .iter()
                .find(|s| s.name == name)?
                .parameters
                .get(..4)?
                != [0; 4]
            {
                return None;
            }
        }
        if self.sections[3].parameters.as_ref() != 1_u32.to_be_bytes()
            || self.trailing.as_ref() != [1_u32, 1, 200, 1, 1].map(u32::to_be_bytes).concat()
        {
            return None;
        }
        Some(effect)
    }

    #[cfg(feature = "render")]
    pub(crate) fn calibrated_vivid_water(&self) -> Option<LayerWaterEdgeEffect> {
        let effect = self.water_edge()?;
        if effect.expression != 1
            || !(1.0..=20.0).contains(&effect.range)
            || !(1.0..=100.0).contains(&effect.strength)
            || !(0.0..=100.0).contains(&effect.vividness)
            || self.sections.len() != 8
        {
            return None;
        }
        for name in ["EffectTone", "EffectTextureMap", "EffectLine"] {
            if name == "EffectLine" && self.default_raster_boundary() && self.default_raster_line()
            {
                continue;
            }
            if name == "EffectTone"
                && self.default_raster_boundary()
                && self.default_raster_tone()
                && self
                    .calibrated_tone_parameters(false, false, true)
                    .is_some()
            {
                continue;
            }
            if self
                .sections
                .iter()
                .find(|s| s.name == name)?
                .parameters
                .get(..4)?
                != [0; 4]
            {
                return None;
            }
        }
        if self.sections[3].parameters.as_ref() != 1_u32.to_be_bytes()
            || self.trailing.as_ref() != [1_u32, 1, 200, 1, 1].map(u32::to_be_bytes).concat()
        {
            return None;
        }
        Some(effect)
    }

    #[cfg(feature = "render")]
    pub(crate) fn calibrated_edge_tone(&self) -> Option<(LayerEdgeEffect, LayerToneEffect)> {
        if self.legacy_print_trailer() {
            let edge = self.edge()?;
            let tone = self.print_screen_parameters(true)?;
            return (edge.width().fract() == 0.
                && (1.0..=32.).contains(&edge.width())
                && tone.shape == 1
                && tone.color_source == 0
                && tone.angle == 45
                && self.tone_opacity_reflection_raw() == Some(1))
            .then_some((edge, tone));
        }
        let edge = self.calibrated_edge_parameters(true)?;
        let tone = self.calibrated_tone_parameters(false, false, true)?;
        if edge.width().fract() == 0.0
            && edge.rgb_raw() == [u32::MAX; 3]
            && self.default_raster_tone()
        {
            return Some((edge, tone));
        }
        ([0.5, 2.0, 5.0, 10.0].contains(&edge.width())
            && tone.resolution == 72.0
            && tone.frequency == 30.0
            && tone.color_source == 1
            && tone.shape == 1
            && tone.angle == 45
            && tone.position == [0.0; 2]
            && self.tone_opacity_reflection_raw() == Some(1)
            && self.tone_posterization_enabled_raw() == Some(0))
        .then_some((edge, tone))
    }

    #[cfg(feature = "render")]
    pub(crate) fn calibrated_edge(&self) -> Option<LayerEdgeEffect> {
        self.calibrated_edge_parameters(false)
            .or_else(|| self.legacy_simple_edge())
            .or_else(|| self.calibrated_edge_tone().map(|(edge, _)| edge))
            .or_else(|| self.calibrated_edge_texture().map(|(edge, _)| edge))
    }

    #[cfg(feature = "render")]
    pub(crate) fn legacy_simple_edge(&self) -> Option<LayerEdgeEffect> {
        let edge = self.edge()?;
        if self.version != 2
            || self.sections.len() != 8
            || !self.short_edge_trailer()
                && !matches!(
                    self.trailing.as_ref(),
                    [0, 0, 0, 1, 0, 0, 0, 0 | 1, 0, 0, 0, 200]
                )
            || self.sections[3].parameters.as_ref() != 1_u32.to_be_bytes()
            || !(0.1..=40.0).contains(&edge.width())
        {
            return None;
        }
        [1, 2, 6, 7]
            .into_iter()
            .all(|index| self.sections[index].parameters.get(..4) == Some(&[0; 4]))
            .then_some(edge)
    }

    #[cfg(feature = "render")]
    fn calibrated_edge_parameters(&self, allow_tone: bool) -> Option<LayerEdgeEffect> {
        let edge = self.edge()?;
        // The tone path additionally restricts widths to measured rings.
        let max_width = if !allow_tone && edge.opacity_reflection_raw() == Some(0) {
            50.0
        } else {
            32.0
        };
        if !(0.1..=max_width).contains(&edge.width) || self.sections.len() != 8 {
            return None;
        }
        for name in [
            "EffectTone",
            "EffectTextureMap",
            "EffectWaterEdge",
            "EffectLine",
        ] {
            if name == "EffectLine"
                && (!allow_tone || self.default_raster_tone())
                && self.default_raster_boundary()
                && self.default_raster_line()
            {
                continue;
            }
            if allow_tone && name == "EffectTone" {
                continue;
            }
            let section = self.sections.iter().find(|s| s.name == name)?;
            if section.parameters.get(..4)? != [0; 4] {
                return None;
            }
        }
        if self.sections[3].parameters.as_ref() != 1_u32.to_be_bytes() {
            return None;
        }
        if self.trailing.as_ref() != [1_u32, 1, 200, 1, 1].map(u32::to_be_bytes).concat() {
            let aa = edge.antialias_raw()?;
            if allow_tone
                || edge.width < 1.0
                || aa > 1
                || self.sections[7].parameters.get(..4)? != [0; 4]
                || ![0_u32, 1].iter().any(|&legacy| {
                    self.trailing.as_ref() == [legacy, aa, 200, 0, 1].map(u32::to_be_bytes).concat()
                })
            {
                return None;
            }
        }
        Some(edge)
    }
}

impl Database {
    /// Reads the saved line-extraction precision selector independently of
    /// the effect payload. Measured UI values are fast (1), high (2), and
    /// highest (3). Missing columns, NULL values, and absent rows return `None`;
    /// unknown integer selectors are retained without normalization.
    pub fn line_extraction_precision_raw(&self, layer_id: i64) -> Result<Option<i64>> {
        if !self
            .schema()
            .has_column("Layer", "DrawUpperMipmapForLineIndex")
        {
            return Ok(None);
        }
        let value: Option<Option<i64>> = self
            .connection()
            .query_row(
                "SELECT DrawUpperMipmapForLineIndex FROM Layer WHERE MainId = ?1",
                [layer_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(value.flatten())
    }

    /// Reads the saved initialization flag for the line precision selector.
    /// Missing metadata returns `None`; unknown integer words are retained.
    /// Native saved controls use one. An uninitialized selector can be replaced
    /// with the application's default when the document is opened.
    pub fn line_extraction_precision_flag_raw(&self, layer_id: i64) -> Result<Option<i64>> {
        if !self
            .schema()
            .has_column("Layer", "DrawUpperMipmapForLineFlag")
        {
            return Ok(None);
        }
        let value: Option<Option<i64>> = self
            .connection()
            .query_row(
                "SELECT DrawUpperMipmapForLineFlag FROM Layer WHERE MainId = ?1",
                [layer_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(value.flatten())
    }

    /// Reads layer-effect parameters under the supplied allocation limit.
    ///
    /// Unknown payload versions and attributes are retained. This does not
    /// imply that every effect or parameter combination can be rendered.
    pub fn layer_effects(
        &self,
        layer_id: i64,
        limits: crate::Limits,
    ) -> Result<Option<LayerEffects>> {
        if !self.schema().has_column("Layer", "LayerEffectInfo") {
            return Ok(None);
        }
        let length: Option<Option<i64>> = self
            .connection()
            .query_row(
                "SELECT length(LayerEffectInfo) FROM Layer WHERE MainId = ?1",
                [layer_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(Some(length)) = length else {
            return Ok(None);
        };
        let size = u64::try_from(length).map_err(|_| effect_error("negative effect length"))?;
        if size > limits.max_layer_effect_bytes() {
            return Err(Error::LimitExceeded {
                resource: "layer-effect bytes",
                value: size,
                limit: limits.max_layer_effect_bytes(),
            });
        }
        let raw: Vec<u8> = self.connection().query_row(
            "SELECT LayerEffectInfo FROM Layer WHERE MainId = ?1",
            [layer_id],
            |row| row.get(0),
        )?;
        parse_effects(raw).map(Some)
    }
}

fn effect_error(reason: &str) -> Error {
    Error::InvalidDocument {
        reason: format!("layer effects: {reason}"),
    }
}

fn parse_effects(raw: Vec<u8>) -> Result<LayerEffects> {
    if raw.len() < 8 {
        return Err(effect_error("truncated length/version"));
    }
    if u32::from_be_bytes(raw[..4].try_into().unwrap()) as usize != raw.len() {
        return Err(effect_error("payload length mismatch"));
    }
    let version = u32::from_be_bytes(raw[4..8].try_into().unwrap());
    let mut offset = 8_usize;
    let mut sections = Vec::new();
    if version == 2 {
        for (expected, fixed_size) in [
            ("EffectEdge", Some(24)),
            ("EffectTone", Some(76)),
            ("EffectTextureMap", None),
            ("EffectApplyOpacity", None),
            ("EffectToneAreaColor", None),
            ("EffectTonePosterize", None),
            ("EffectWaterEdge", None),
            ("EffectLine", None),
        ] {
            let Some(header) = raw.get(offset..offset + 4) else {
                break;
            };
            let count = u32::from_be_bytes(header.try_into().unwrap()) as usize;
            // Names in the recognized format are short UTF-16 strings. Stop
            // at a future record without allocating its untrusted name length.
            if count != expected.len() {
                break;
            }
            let end = offset
                .checked_add(4 + count * 2)
                .ok_or_else(|| effect_error("record name offset overflow"))?;
            let Some(name_bytes) = raw.get(offset + 4..end) else {
                return Err(effect_error("truncated record name"));
            };
            if !name_bytes
                .as_chunks::<2>()
                .0
                .iter()
                .zip(expected.bytes())
                .all(|(word, ascii)| *word == [0, ascii])
            {
                break;
            }
            let (start, size) = if let Some(size) = fixed_size {
                (end, size)
            } else {
                let bytes = raw
                    .get(end..end + 4)
                    .ok_or_else(|| effect_error("truncated record size"))?;
                let size = u32::from_be_bytes(bytes.try_into().unwrap()) as usize;
                if size < 4 {
                    return Err(effect_error("record size excludes its header"));
                }
                (end + 4, size - 4)
            };
            let parameter_end = start
                .checked_add(size)
                .ok_or_else(|| effect_error("record parameter offset overflow"))?;
            let payload = raw
                .get(start..parameter_end)
                .ok_or_else(|| effect_error("truncated record parameters"))?;
            sections.push(LayerEffectSection {
                name: expected.to_owned(),
                parameters: payload.into(),
            });
            offset = parameter_end;
        }
    }
    Ok(LayerEffects {
        version,
        sections,
        trailing: raw[offset..].into(),
        raw: raw.into(),
    })
}

#[cfg(test)]
mod payload_tests {
    use super::*;
    use crate::Limits;
    use rusqlite::Connection;

    #[test]
    fn line_precision_retains_unknown_values_and_distinguishes_absent_metadata() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE Layer (MainId INTEGER, DrawUpperMipmapForLineIndex INTEGER,
                DrawUpperMipmapForLineFlag INTEGER);
             INSERT INTO Layer VALUES (1, NULL, NULL), (2, 1, 1), (3, 2, 1),
             (4, 3, 1), (5, 99, -1), (6, 2, 0);",
            )
            .unwrap();
        let database = Database::from_connection(connection).unwrap();
        for (id, expected) in [
            (1, None),
            (2, Some(1)),
            (3, Some(2)),
            (4, Some(3)),
            (5, Some(99)),
            (6, Some(2)),
            (7, None),
        ] {
            assert_eq!(
                database.line_extraction_precision_raw(id).unwrap(),
                expected
            );
        }
        for (id, expected) in [
            (1, None),
            (2, Some(1)),
            (3, Some(1)),
            (4, Some(1)),
            (5, Some(-1)),
            (6, Some(0)),
            (7, None),
        ] {
            assert_eq!(
                database.line_extraction_precision_flag_raw(id).unwrap(),
                expected
            );
        }
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch("CREATE TABLE Layer (MainId INTEGER);")
            .unwrap();
        let database = Database::from_connection(connection).unwrap();
        assert_eq!(database.line_extraction_precision_raw(1).unwrap(), None);
        assert_eq!(
            database.line_extraction_precision_flag_raw(1).unwrap(),
            None
        );
    }

    #[test]
    #[cfg(feature = "render")]
    fn line_metadata_keeps_future_controls_while_rendering_requires_measured_settings() {
        let names = [
            "EffectEdge",
            "EffectTone",
            "EffectTextureMap",
            "EffectApplyOpacity",
            "EffectToneAreaColor",
            "EffectTonePosterize",
            "EffectWaterEdge",
            "EffectLine",
        ];
        let lengths = [24, 76, 12, 4, 12, 24, 56, 112];
        let sections = names
            .into_iter()
            .zip(lengths)
            .map(|(name, length)| LayerEffectSection {
                name: name.to_owned(),
                parameters: vec![0; length].into(),
            })
            .collect();
        let mut effects = LayerEffects {
            version: 2,
            raw: Box::default(),
            sections,
            trailing: [1_u32, 1, 200, 1, 1].map(u32::to_be_bytes).concat().into(),
        };
        effects.sections[3]
            .parameters
            .copy_from_slice(&1_u32.to_be_bytes());
        let p = &mut effects.sections[7].parameters;
        for (offset, value) in [(0, 1_u32), (4, 1), (8, 0xf0f0_f0f0), (28, 15), (48, 4)] {
            p[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
        }
        for offset in [32, 40] {
            p[offset..offset + 8].copy_from_slice(&5_f64.to_be_bytes());
        }
        for i in 0..4 {
            p[52 + i * 8..56 + i * 8].copy_from_slice(&(i as u32).to_be_bytes());
            p[56 + i * 8..60 + i * 8].copy_from_slice(&1_u32.to_be_bytes());
        }
        p[84..].copy_from_slice(
            &[3_u32, 64, 75, 128, 50, 192, 25]
                .map(u32::to_be_bytes)
                .concat(),
        );
        let line = effects.line().unwrap();
        assert_eq!(line.black_fill_enabled_raw(), 1);
        assert_eq!(line.black_fill_threshold_word_raw(), 0xf0f0_f0f0);
        assert_eq!(line.posterization_enabled_raw(), 0);
        assert_eq!(line.width_adjustment_raw(), 0);
        assert_eq!(line.detection_raw(), 15);
        assert_eq!(line.directions_raw(), [1; 4]);
        assert_eq!(line.detection_method_raw(), 0);
        assert_eq!(line.monochrome_density_parameter_raw(), 5.0);
        assert_eq!(line.monochrome_garbage_removal_raw(), 5.0);
        let mut monochrome = effects.clone();
        let p = &mut monochrome.sections[7].parameters;
        p[24..28].copy_from_slice(&1_u32.to_be_bytes());
        p[32..40].copy_from_slice(&2_f64.to_be_bytes());
        p[40..48].copy_from_slice(&7_f64.to_be_bytes());
        let raw = monochrome.line().unwrap();
        assert_eq!(raw.detection_method_raw(), 1);
        assert_eq!(raw.monochrome_density_parameter_raw(), 2.0);
        assert_eq!(raw.monochrome_garbage_removal_raw(), 7.0);
        assert!(monochrome.calibrated_line().is_none());
        monochrome.sections[7].parameters[24..28].copy_from_slice(&99_u32.to_be_bytes());
        monochrome.sections[7].parameters[32..40]
            .copy_from_slice(&0x7ff8_0000_0000_1234_u64.to_be_bytes());
        assert_eq!(monochrome.line().unwrap().detection_method_raw(), 99);
        assert_eq!(
            monochrome
                .line()
                .unwrap()
                .monochrome_density_parameter_raw()
                .to_bits(),
            0x7ff8_0000_0000_1234
        );
        assert!(monochrome.calibrated_line().is_none());
        // The observed Native image-material monochrome route has two
        // trailer forms. Neither grants ordinary raster/gray-line support.
        let mut measured_mono = effects.clone();
        let p = &mut measured_mono.sections[7].parameters;
        p[4..8].copy_from_slice(&0_u32.to_be_bytes());
        p[20..24].copy_from_slice(&2_u32.to_be_bytes());
        p[24..28].copy_from_slice(&1_u32.to_be_bytes());
        p[32..40].copy_from_slice(&0_f64.to_be_bytes());
        p[40..48].copy_from_slice(&10_f64.to_be_bytes());
        for first in [0_u32, 1] {
            measured_mono.trailing = [first, 1, 200, 1, 1].map(u32::to_be_bytes).concat().into();
            assert!(measured_mono.calibrated_material_monochrome().is_some());
            assert!(measured_mono.calibrated_line().is_none());
            assert_eq!(measured_mono.active(), Some(true));
        }
        measured_mono.trailing = [2_u32, 1, 200, 1, 1].map(u32::to_be_bytes).concat().into();
        assert!(measured_mono.calibrated_material_monochrome().is_none());
        measured_mono.trailing = [0_u32, 1, 200, 1, 1].map(u32::to_be_bytes).concat().into();
        for value in [f64::NAN, f64::INFINITY, -0.1, 10.1] {
            measured_mono.sections[7].parameters[32..40].copy_from_slice(&value.to_be_bytes());
            assert!(measured_mono.calibrated_material_monochrome().is_none());
            assert!(measured_mono.line().is_some());
        }
        let mut combined = effects.clone();
        let p = &mut combined.sections[1].parameters;
        for (offset, value) in [(0, 1_u32), (12, 1), (20, 20), (32, 1), (44, 30)] {
            p[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
        }
        p[4..12].copy_from_slice(&72_f64.to_be_bytes());
        p[24..32].copy_from_slice(&30_f64.to_be_bytes());
        combined.sections[7].parameters[8..12].copy_from_slice(&0x8080_8080_u32.to_be_bytes());
        assert!(combined.calibrated_line().is_none());
        assert!(combined.calibrated_tone().is_none());
        assert!(combined.calibrated_line_tone().is_some());
        let mut posterized = combined.clone();
        posterized.sections[7].parameters[12..16].copy_from_slice(&1_u32.to_be_bytes());
        assert!(posterized.calibrated_line_tone().is_some());
        posterized.sections[5].parameters = [1_u32, 2, 60, 50, 120, 30]
            .map(u32::to_be_bytes)
            .concat()
            .into();
        assert!(posterized.calibrated_line_tone().is_some());
        for (section, offset, word) in [(3, 0, 0_u32), (5, 0, 1), (7, 12, 99), (7, 28, 99)] {
            let mut unsupported = combined.clone();
            unsupported.sections[section].parameters[offset..offset + 4]
                .copy_from_slice(&word.to_be_bytes());
            assert!(unsupported.calibrated_line_tone().is_none());
        }
        assert_eq!(
            effects
                .line_posterization_points_raw()
                .unwrap()
                .collect::<Vec<_>>(),
            [[64, 75], [128, 50], [192, 25]]
        );
        assert!(effects.calibrated_line().is_some());
        let mut posterized = effects.clone();
        posterized.sections[7].parameters[12..16].copy_from_slice(&1_u32.to_be_bytes());
        assert_eq!(
            posterized
                .calibrated_line()
                .unwrap()
                .posterization_enabled_raw(),
            1
        );
        for width in 1_u32..=5 {
            let mut widened = effects.clone();
            widened.sections[7].parameters[20..24].copy_from_slice(&width.to_be_bytes());
            assert_eq!(
                widened.calibrated_line().unwrap().width_adjustment_raw(),
                width
            );
        }
        for (offset, value) in [
            (4, 2_u32),
            (8, 0x1234_5678),
            (12, 2),
            (16, 1),
            (20, 6),
            (24, 1),
            (28, 256),
            (56, 2),
        ] {
            let mut future = effects.clone();
            future.sections[7].parameters[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
            assert!(future.line().is_some());
            assert!(future.calibrated_line().is_none());
            if offset == 12 {
                assert_eq!(future.line().unwrap().posterization_enabled_raw(), 2);
            }
        }
        for offset in [48, 52] {
            let mut future = effects.clone();
            future.sections[7].parameters[offset..offset + 4]
                .copy_from_slice(&99_u32.to_be_bytes());
            assert!(future.line().is_none());
            assert_eq!(
                &future.sections()[7].parameters()[offset..offset + 4],
                99_u32.to_be_bytes()
            );
        }
        for count in [0_usize, 1, 2, 4, 5, 8, 9] {
            let mut variable = effects.clone();
            let mut p = variable.sections[7].parameters[..84].to_vec();
            p.extend_from_slice(&(count as u32).to_be_bytes());
            for _ in 0..count {
                p.extend_from_slice(&91_u32.to_be_bytes());
                p.extend_from_slice(&37_u32.to_be_bytes());
            }
            variable.sections[7].parameters = p.into();
            assert!(variable.line().is_some());
            let points = variable.line_posterization_points_raw().unwrap();
            assert_eq!(points.len(), count);
            assert!(points.into_iter().all(|point| point == [91, 37]));
            assert_eq!(
                variable.calibrated_line().is_some(),
                (1..=8).contains(&count)
            );
        }
        for (offset, value) in [(88, 256_u32), (92, 101)] {
            let mut future = effects.clone();
            future.sections[7].parameters[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
            assert!(future.line().is_some());
            assert!(future.calibrated_line().is_none());
            assert_eq!(
                future
                    .line_posterization_points_raw()
                    .unwrap()
                    .next()
                    .unwrap()[(offset - 88) / 4],
                value
            );
        }
        for count in [0_u32, 2, 4, u32::MAX] {
            let mut malformed = effects.clone();
            malformed.sections[7].parameters[84..88].copy_from_slice(&count.to_be_bytes());
            assert!(malformed.line().is_none());
            assert!(malformed.line_posterization_points_raw().is_none());
        }
        effects.sections[0].parameters[..4].copy_from_slice(&1_u32.to_be_bytes());
        assert!(effects.line().is_some());
        assert!(effects.calibrated_line().is_none());
    }

    fn edge_payload() -> Vec<u8> {
        let mut raw = vec![0; 4];
        raw.extend_from_slice(&2_u32.to_be_bytes());
        raw.extend_from_slice(&10_u32.to_be_bytes());
        for unit in "EffectEdge".encode_utf16() {
            raw.extend_from_slice(&unit.to_be_bytes());
        }
        raw.extend_from_slice(&1_u32.to_be_bytes());
        raw.extend_from_slice(&1.5_f64.to_be_bytes());
        for word in [0_u32, 1, u32::MAX] {
            raw.extend_from_slice(&word.to_be_bytes());
        }
        let length = raw.len() as u32;
        raw[..4].copy_from_slice(&length.to_be_bytes());
        raw
    }

    #[test]
    #[cfg(feature = "render")]
    fn short_boundary_trailer_requires_an_uncombined_edge() {
        let mut effects = parse_effects(edge_payload()).unwrap();
        let mut sections = effects.sections.to_vec();
        for name in [
            "EffectTone",
            "EffectTextureMap",
            "EffectApplyOpacity",
            "EffectToneAreaColor",
            "EffectTonePosterize",
            "EffectWaterEdge",
            "EffectLine",
        ] {
            sections.push(LayerEffectSection {
                name: name.to_owned(),
                parameters: u32::from(name == "EffectApplyOpacity")
                    .to_be_bytes()
                    .to_vec()
                    .into(),
            });
        }
        effects.sections = sections;
        effects.trailing = [1_u32, 1, 200, 0].map(u32::to_be_bytes).concat().into();
        assert_eq!(effects.active(), Some(true));
        let edge = effects.calibrated_edge().unwrap();
        assert_eq!(edge.opacity_reflection_raw(), Some(0));
        assert_eq!(edge.antialias_raw(), Some(1));
        effects.sections[1].parameters[3] = 1;
        assert!(effects.legacy_simple_edge().is_none());
        effects.sections[1].parameters[3] = 0;
        effects.trailing[15] = 2;
        assert!(effects.active().is_none());
    }

    #[test]
    #[cfg(feature = "render")]
    fn texture_keeps_future_words_but_requires_the_measured_material_tail() {
        let names = [
            "EffectEdge",
            "EffectTone",
            "EffectTextureMap",
            "EffectApplyOpacity",
            "EffectToneAreaColor",
            "EffectTonePosterize",
            "EffectWaterEdge",
            "EffectLine",
        ];
        let lengths = [24, 76, 12, 4, 12, 24, 56, 112];
        let sections = names
            .into_iter()
            .zip(lengths)
            .map(|(name, length)| LayerEffectSection {
                name: name.to_owned(),
                parameters: vec![0; length].into(),
            })
            .collect();
        let mut effects = LayerEffects {
            version: 2,
            raw: Box::default(),
            sections,
            trailing: [0_u32, 1, 200, 1, 1].map(u32::to_be_bytes).concat().into(),
        };
        effects.sections[2].parameters[..4].copy_from_slice(&1_u32.to_be_bytes());
        effects.sections[2].parameters[4..8].copy_from_slice(&30_u32.to_be_bytes());
        effects.sections[2].parameters[8..12].copy_from_slice(&u32::MAX.to_be_bytes());
        effects.sections[3]
            .parameters
            .copy_from_slice(&1_u32.to_be_bytes());
        let texture = effects.texture().unwrap();
        assert_eq!(texture.strength_raw(), 30);
        assert_eq!(texture.reference_word_raw(), u32::MAX);
        assert_eq!(effects.active(), Some(true));
        assert!(effects.calibrated_texture().is_some());
        for value in [0_u32, 101, u32::MAX] {
            let mut future = effects.clone();
            future.sections[2].parameters[4..8].copy_from_slice(&value.to_be_bytes());
            assert_eq!(future.texture().unwrap().strength_raw(), value);
            assert!(future.calibrated_texture().is_none());
            assert!(future.active().is_none());
        }
        for index in [0, 1, 7] {
            let mut combined = effects.clone();
            combined.sections[index].parameters[..4].copy_from_slice(&1_u32.to_be_bytes());
            assert!(combined.calibrated_texture().is_none());
        }
        effects.trailing[3] = 1;
        assert!(effects.calibrated_texture().is_none());
        effects.sections[2].parameters[..4].fill(0);
        assert!(effects.texture().is_none());
    }

    #[test]
    fn tone_fixed_record_is_independent_of_edge_and_preserves_future_selectors() {
        let mut raw = edge_payload();
        // A tone can be enabled while the preceding outer-edge record is off.
        raw[32..36].copy_from_slice(&0_u32.to_be_bytes());
        raw.extend_from_slice(&10_u32.to_be_bytes());
        for unit in "EffectTone".encode_utf16() {
            raw.extend_from_slice(&unit.to_be_bytes());
        }
        let start = raw.len();
        raw.resize(start + 76, 0);
        for (offset, word) in [
            (0, 1_u32),
            (12, 123),
            (16, 99),
            (20, u32::MAX - 3),
            (36, 777),
            (40, u32::MAX),
            (44, u32::MAX - 1),
            (48, u32::MAX - 2),
        ] {
            raw[start + offset..start + offset + 4].copy_from_slice(&word.to_be_bytes());
        }
        raw[start + 4..start + 12].copy_from_slice(&72_f64.to_be_bytes());
        raw[start + 24..start + 32].copy_from_slice(&30_f64.to_be_bytes());
        let length = raw.len() as u32;
        raw[..4].copy_from_slice(&length.to_be_bytes());
        let mut effects = parse_effects(raw.clone()).unwrap();
        assert!(effects.edge().is_none());
        let tone = effects.tone().unwrap();
        assert_eq!(tone.stored_resolution(), 72.0);
        assert_eq!(tone.frequency(), 30.0);
        assert_eq!(tone.color_source_raw(), 99);
        assert_eq!(tone.specified_density_percent_raw(), u32::MAX - 3);
        assert_eq!(tone.dot_shape_raw(), 123);
        assert_eq!(tone.angle_raw(), u32::MAX);
        assert_eq!(tone.noise_size_raw(), u32::MAX - 1);
        assert_eq!(tone.noise_coefficient_raw(), u32::MAX - 2);
        assert_eq!(effects.raw_attributes(), raw);
        effects.sections[1].parameters[16..20].copy_from_slice(&2_u32.to_be_bytes());
        effects.sections[1].parameters[20..24].copy_from_slice(&17_u32.to_be_bytes());
        let specified = effects.tone().unwrap();
        assert_eq!(specified.color_source_raw(), 2);
        assert_eq!(specified.specified_density_percent_raw(), 17);
        effects.sections[1].parameters[..4].copy_from_slice(&0_u32.to_be_bytes());
        assert!(effects.tone().is_none());

        // Unlike variable-size records, EffectTone starts with an enable word,
        // not a length. Its complete fixed payload is required by the parser.
        raw.pop();
        let length = raw.len() as u32;
        raw[..4].copy_from_slice(&length.to_be_bytes());
        assert!(parse_effects(raw).is_err());
    }

    #[test]
    #[cfg(feature = "render")]
    fn circle_tone_rejects_unmeasured_controls_without_losing_raw_selectors() {
        let mut tone = vec![0; 76];
        for (offset, value) in [(0, 1_u32), (12, 1), (20, 20), (32, 1), (44, 30)] {
            tone[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
        }
        tone[4..12].copy_from_slice(&72_f64.to_be_bytes());
        tone[24..32].copy_from_slice(&30_f64.to_be_bytes());
        let mut effects = parse_effects(edge_payload()).unwrap();
        effects.sections[0].parameters[..4].fill(0);
        for (name, parameters) in [
            ("EffectTone", tone),
            ("EffectTextureMap", vec![0; 12]),
            ("EffectApplyOpacity", 1_u32.to_be_bytes().to_vec()),
            ("EffectToneAreaColor", vec![0; 12]),
            ("EffectTonePosterize", vec![0; 24]),
            // Retained watercolor controls do not enable an inactive edge.
            ("EffectWaterEdge", vec![1; 56]),
            ("EffectLine", vec![0; 112]),
        ] {
            effects.sections.push(LayerEffectSection {
                name: name.to_owned(),
                parameters: parameters.into(),
            });
        }
        effects.trailing = [1_u32, 1, 200, 1, 1].map(u32::to_be_bytes).concat().into();
        assert!(effects.calibrated_tone().is_some());
        assert_eq!(effects.tone_opacity_reflection_raw(), Some(1));
        for word in [0_u32, 1, 99] {
            let mut changed = effects.clone();
            changed.sections[3].parameters = word.to_be_bytes().to_vec().into();
            assert_eq!(changed.tone_opacity_reflection_raw(), Some(word));
            assert_eq!(changed.calibrated_tone().is_some(), word <= 1);
        }
        for (position, calibrated) in [
            ([0.0_f64, 0.0], true),
            ([-7.0, 3.0], true),
            ([7.0, -3.0], true),
            ([1.0, 1.0], true),
            ([2.0, 2.0], false),
            ([0.5, 0.0], false),
            ([f64::NAN, 0.0], false),
        ] {
            let mut changed = effects.clone();
            for (i, value) in position.into_iter().enumerate() {
                changed.sections[1].parameters[60 + i * 8..68 + i * 8]
                    .copy_from_slice(&value.to_be_bytes());
            }
            let stored = changed.tone().unwrap().dot_position();
            if position[0].is_nan() {
                assert!(stored[0].is_nan());
            } else {
                assert_eq!(stored, position);
            }
            assert_eq!(changed.calibrated_tone().is_some(), calibrated);
        }
        for (enabled, points, calibrated) in [
            (1_u32, vec![[60_u32, 50], [120, 30]], true),
            (99, vec![[60, 50]], false),
            (1, vec![[256, 50]], false),
            (1, vec![[60, 101]], false),
            (1, vec![], false),
            (1, vec![[60, 50]; 9], false),
        ] {
            let mut changed = effects.clone();
            let words = std::iter::once(enabled)
                .chain(std::iter::once(points.len() as u32))
                .chain(points.iter().flatten().copied());
            changed.sections[5].parameters = words.flat_map(u32::to_be_bytes).collect();
            assert_eq!(changed.tone_posterization_enabled_raw(), Some(enabled));
            assert_eq!(
                changed
                    .tone_posterization_points_raw()
                    .unwrap()
                    .collect::<Vec<_>>(),
                points
            );
            assert_eq!(changed.calibrated_tone().is_some(), calibrated);
            changed.sections[5].parameters[4..8].copy_from_slice(&u32::MAX.to_be_bytes());
            assert!(changed.tone_posterization_points_raw().is_none());
        }
        for frequency in [8_f64, 9.0, 10.0, 12.0, 14.4, 18.0, 30.0, 60.0] {
            for angle in [0_u32, 15, 30, 45, 60, 75] {
                let mut changed = effects.clone();
                changed.sections[1].parameters[24..32].copy_from_slice(&frequency.to_be_bytes());
                changed.sections[1].parameters[40..44].copy_from_slice(&angle.to_be_bytes());
                assert!(changed.calibrated_tone().is_some());
            }
        }
        for (offset, value) in [
            (12, 25_u32),
            (16, 2),
            (20, 21),
            (32, 0),
            (36, 1),
            (40, 46),
            (44, 31),
            (48, 1),
        ] {
            let mut changed = effects.clone();
            changed.sections[1].parameters[offset..offset + 4]
                .copy_from_slice(&value.to_be_bytes());
            assert!(changed.tone().is_some());
            assert!(changed.calibrated_tone().is_none(), "offset {offset}");
        }
        for (offset, value) in [
            (4, f64::NAN),
            (4, 144.0),
            (24, 7.0),
            (24, 11.0),
            (24, f64::INFINITY),
        ] {
            let mut changed = effects.clone();
            changed.sections[1].parameters[offset..offset + 8]
                .copy_from_slice(&value.to_be_bytes());
            assert!(changed.calibrated_tone().is_none());
        }
        for index in [0, 2, 5, 7] {
            let mut changed = effects.clone();
            changed.sections[index].parameters[..4].copy_from_slice(&1_u32.to_be_bytes());
            assert!(changed.calibrated_tone().is_none());
        }
        effects.trailing[0] = 1;
        assert!(effects.calibrated_tone().is_none());
    }

    #[test]
    #[cfg(feature = "render")]
    fn standard_water_rejects_unknown_controls_and_combined_effects() {
        let sections = [
            ("EffectEdge", 24),
            ("EffectTone", 76),
            ("EffectTextureMap", 12),
            ("EffectApplyOpacity", 4),
            ("EffectToneAreaColor", 12),
            ("EffectTonePosterize", 24),
            ("EffectWaterEdge", 56),
            ("EffectLine", 112),
        ]
        .into_iter()
        .map(|(name, length)| LayerEffectSection {
            name: name.to_owned(),
            parameters: vec![0; length].into(),
        })
        .collect();
        let mut effects = LayerEffects {
            version: 2,
            raw: Box::default(),
            sections,
            trailing: [1_u32, 1, 200, 1, 1].map(u32::to_be_bytes).concat().into(),
        };
        for index in [0, 3, 6] {
            effects.sections[index].parameters[..4].copy_from_slice(&1_u32.to_be_bytes());
        }
        for (offset, value) in [(4, 1.5_f64), (12, 23.0), (20, 42.0), (28, 7.0)] {
            effects.sections[6].parameters[offset..offset + 8]
                .copy_from_slice(&value.to_be_bytes());
        }
        assert!(effects.calibrated_standard_water().is_some());
        for (offset, value) in [
            (4, f64::NAN),
            (4, 0.0),
            (4, 21.0),
            (12, 0.0),
            (12, 101.0),
            (20, -1.0),
            (20, 101.0),
            (28, -1.0),
            (28, 11.0),
            (28, f64::INFINITY),
        ] {
            let mut changed = effects.clone();
            changed.sections[6].parameters[offset..offset + 8]
                .copy_from_slice(&value.to_be_bytes());
            assert!(changed.water_edge().is_some());
            assert!(changed.calibrated_standard_water().is_none());
        }
        for index in [1, 2, 7] {
            let mut changed = effects.clone();
            changed.sections[index].parameters[..4].copy_from_slice(&1_u32.to_be_bytes());
            assert!(changed.calibrated_standard_water().is_none());
        }
        effects.sections[6].parameters[36..40].copy_from_slice(&99_u32.to_be_bytes());
        assert!(effects.calibrated_standard_water().is_none());
    }

    #[test]
    fn water_parameters_preserve_inactive_controls_and_future_expressions() {
        let mut parameters = 1_u32.to_be_bytes().to_vec();
        for value in [1.5_f64, 23.0, 42.0, 7.0] {
            parameters.extend_from_slice(&value.to_be_bytes());
        }
        parameters.extend_from_slice(&99_u32.to_be_bytes());
        for value in [67_f64, 81.0] {
            parameters.extend_from_slice(&value.to_be_bytes());
        }
        let mut effects = parse_effects(edge_payload()).unwrap();
        effects.sections.push(LayerEffectSection {
            name: "EffectWaterEdge".to_owned(),
            parameters: parameters.into(),
        });
        let water = effects.water_edge().unwrap();
        assert_eq!(water.range(), 1.5);
        assert_eq!(water.transparency_influence(), 23.0);
        assert_eq!(water.brightness_influence(), 42.0);
        assert_eq!(water.blur_width(), 7.0);
        assert_eq!(water.expression_raw(), 99);
        assert_eq!(water.strength(), 67.0);
        assert_eq!(water.vividness(), 81.0);
        effects.sections[0].parameters[..4].copy_from_slice(&0_u32.to_be_bytes());
        assert!(effects.water_edge().is_none());
    }

    #[test]
    fn bounded_effect_parser_preserves_future_data_and_rejects_truncation() {
        let raw = edge_payload();
        let parsed = parse_effects(raw.clone()).unwrap();
        let edge = parsed.edge().unwrap();
        assert_eq!(edge.width(), 1.5);
        assert_eq!(edge.rgb_raw(), [0, 1, u32::MAX]);
        for length in 0..raw.len() {
            let mut truncated = raw[..length].to_vec();
            if length >= 4 {
                truncated[..4].copy_from_slice(&(length as u32).to_be_bytes());
            }
            // A payload may end after the version without any known record.
            if length == 8 || (9..12).contains(&length) {
                continue;
            }
            assert!(parse_effects(truncated).is_err(), "length {length}");
        }
        let mut future = raw.clone();
        future[4..8].copy_from_slice(&99_u32.to_be_bytes());
        let parsed = parse_effects(future.clone()).unwrap();
        assert_eq!(parsed.raw_attributes(), future);
        assert_eq!(parsed.trailing_attributes(), &future[8..]);
        assert!(parsed.sections().is_empty());
        let mut future_record = raw;
        future_record.extend_from_slice(&[0, 0, 0, 123, 1, 2, 3]);
        let length = future_record.len() as u32;
        future_record[..4].copy_from_slice(&length.to_be_bytes());
        let parsed = parse_effects(future_record).unwrap();
        assert_eq!(parsed.trailing_attributes(), &[0, 0, 0, 123, 1, 2, 3]);
    }

    #[test]
    fn effect_limit_is_checked_before_blob_loading() {
        let connection = Connection::open_in_memory().unwrap();
        connection.execute_batch("CREATE TABLE Layer (MainId INTEGER, LayerEffectInfo BLOB); INSERT INTO Layer VALUES (1, zeroblob(4096));").unwrap();
        let database = Database::from_connection(connection).unwrap();
        assert!(matches!(
            database.layer_effects(1, Limits::default().with_max_layer_effect_bytes(8)),
            Err(Error::LimitExceeded {
                resource: "layer-effect bytes",
                value: 4096,
                limit: 8
            })
        ));
    }
}
