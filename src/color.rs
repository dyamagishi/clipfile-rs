//! Stored canvas color metadata, independent of display and export conversion.
use rusqlite::OptionalExtension;

use crate::{Database, Error, Limits, Result};

/// Canonical intent selectors saved by CSP's proof-preview dialog.
///
/// These values are CSP metadata values, rather than ICC header intent values.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProofRenderingIntent {
    /// Preserve perceptual color relationships (CSP value 1).
    Perceptual,
    /// Saturation intent (CSP value 2).
    Saturation,
    /// Relative colorimetric intent (CSP value 3).
    RelativeColorimetric,
    /// Absolute colorimetric intent (CSP value 4).
    AbsoluteColorimetric,
}

/// A stored profile name and opaque ICC payload.
///
/// A name without bytes is retained as such; no host profile is looked up.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ColorProfileData {
    name: Option<String>,
    bytes: Option<Vec<u8>>,
}

impl ColorProfileData {
    /// Stored name, without interpreting it as an installed profile.
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Original profile bytes, including unknown or malformed ICC data.
    #[must_use]
    pub fn bytes(&self) -> Option<&[u8]> {
        self.bytes.as_deref()
    }
}

/// Color metadata saved for one canvas.
///
/// Raw switches and library/intent values remain available even when unknown.
/// Reading these settings does not apply a color transform or a proof preview.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CanvasColorSettings {
    source: ColorProfileData,
    destination: ColorProfileData,
    simulation_source: ColorProfileData,
    simulation_destination: ColorProfileData,
    simulation_enabled: Option<i64>,
    simulation_intent: Option<i64>,
    simulation_library: Option<i64>,
    adjustment_enabled: Option<i64>,
    adjustment_curve: Option<Vec<u8>>,
    adjustment_levels: Option<Vec<u8>>,
    default_color_type: Option<i64>,
}

impl CanvasColorSettings {
    /// Raw legacy `CanvasSrcProfileName` / `CanvasSrcProfile` fields.
    #[must_use]
    pub const fn source_profile(&self) -> &ColorProfileData {
        &self.source
    }
    /// Raw legacy `CanvasDstProfileName` / `CanvasDstProfile` fields.
    #[must_use]
    pub const fn destination_profile(&self) -> &ColorProfileData {
        &self.destination
    }
    /// Stored `CanvasSimulateSrcProfile` and its name.
    ///
    /// This is the stored RGB source of the preview configuration. When the
    /// destination is also RGB, native PNG exports tag the destination instead.
    /// With a CMYK destination, the exported RGB tag can come from the host's
    /// working profile and differ from this stored source. The working profile
    /// is not necessarily saved in the document. Tags do not request a pixel
    /// conversion, and missing bytes do not identify a portable working space.
    #[must_use]
    pub const fn simulation_source_profile(&self) -> &ColorProfileData {
        &self.simulation_source
    }
    /// Destination profile for the saved preview configuration.
    ///
    /// An RGB destination supplies the measured native PNG profile tag; a CMYK
    /// destination describes proof display, not the RGB PNG's color space.
    #[must_use]
    pub const fn simulation_destination_profile(&self) -> &ColorProfileData {
        &self.simulation_destination
    }
    /// Raw `CanvasDoSimulateColor` value.
    #[must_use]
    pub const fn simulation_enabled_raw(&self) -> Option<i64> {
        self.simulation_enabled
    }
    /// Raw proof-preview rendering intent.
    #[must_use]
    pub const fn simulation_intent_raw(&self) -> Option<i64> {
        self.simulation_intent
    }
    /// Interprets the canonical intent selectors measured in the native UI.
    ///
    /// Zero displays as perceptual in the measured CSP version, but cannot be
    /// selected in that dialog. It and future values remain raw metadata.
    #[must_use]
    pub const fn simulation_intent(&self) -> Option<ProofRenderingIntent> {
        match self.simulation_intent {
            Some(1) => Some(ProofRenderingIntent::Perceptual),
            Some(2) => Some(ProofRenderingIntent::Saturation),
            Some(3) => Some(ProofRenderingIntent::RelativeColorimetric),
            Some(4) => Some(ProofRenderingIntent::AbsoluteColorimetric),
            _ => None,
        }
    }
    /// Raw proof-preview color-library selector.
    #[must_use]
    pub const fn simulation_library_raw(&self) -> Option<i64> {
        self.simulation_library
    }
    /// Raw `CanvasUseColorAdjustment` value.
    #[must_use]
    pub const fn adjustment_enabled_raw(&self) -> Option<i64> {
        self.adjustment_enabled
    }
    /// Original adjustment tone-curve bytes, without interpreting their layout.
    #[must_use]
    pub fn adjustment_curve_raw(&self) -> Option<&[u8]> {
        self.adjustment_curve.as_deref()
    }
    /// Original adjustment levels bytes, without interpreting their layout.
    #[must_use]
    pub fn adjustment_levels_raw(&self) -> Option<&[u8]> {
        self.adjustment_levels.as_deref()
    }
    /// Raw default color-expression selector.
    #[must_use]
    pub const fn default_color_type_raw(&self) -> Option<i64> {
        self.default_color_type
    }
}

impl Database {
    /// Reads stored canvas color metadata under an aggregate allocation limit.
    ///
    /// Missing optional columns are represented by `None`; an absent canvas
    /// returns `None`. Payload lengths are checked before copying names, ICC
    /// data, or adjustment blobs out of SQLite. ICC contents remain opaque.
    pub fn canvas_color_settings(
        &self,
        canvas_id: i64,
        limits: Limits,
    ) -> Result<Option<CanvasColorSettings>> {
        if !self.schema().has_column("Canvas", "MainId") {
            return Ok(None);
        }
        const PAYLOADS: [&str; 10] = [
            "CanvasSrcProfileName",
            "CanvasSrcProfile",
            "CanvasDstProfileName",
            "CanvasDstProfile",
            "CanvasSimulateSrcProfileName",
            "CanvasSimulateSrcProfile",
            "CanvasSimulateDstProfileName",
            "CanvasSimulateDstProfile",
            "CanvasColorAdjustmentToneCurve",
            "CanvasColorAdjustmentLevel",
        ];
        let column = |name: &str| {
            if self.schema().has_column("Canvas", name) {
                name.to_owned()
            } else {
                "NULL".to_owned()
            }
        };
        let lengths = PAYLOADS
            .iter()
            .map(|name| format!("coalesce(length(CAST({} AS BLOB)),0)", column(name)))
            .collect::<Vec<_>>()
            .join("+");
        let length: Option<i64> = self
            .connection()
            .query_row(
                &format!("SELECT {lengths} FROM Canvas WHERE MainId = ?1"),
                [canvas_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(length) = length else {
            return Ok(None);
        };
        let size = u64::try_from(length).map_err(|_| Error::InvalidDocument {
            reason: "negative canvas color-metadata size".to_owned(),
        })?;
        if size > limits.max_color_settings_bytes() {
            return Err(Error::LimitExceeded {
                resource: "canvas color-settings bytes",
                value: size,
                limit: limits.max_color_settings_bytes(),
            });
        }
        let columns = PAYLOADS
            .into_iter()
            .chain([
                "CanvasDoSimulateColor",
                "CanvasSimulateRenderingIntent",
                "CanvasSimulateUseLibraryType",
                "CanvasUseColorAdjustment",
                "CanvasDefaultColorTypeIndex",
            ])
            .map(column)
            .collect::<Vec<_>>()
            .join(",");
        self.connection()
            .query_row(
                &format!("SELECT {columns} FROM Canvas WHERE MainId = ?1"),
                [canvas_id],
                |row| {
                    Ok(CanvasColorSettings {
                        source: ColorProfileData {
                            name: row.get(0)?,
                            bytes: row.get(1)?,
                        },
                        destination: ColorProfileData {
                            name: row.get(2)?,
                            bytes: row.get(3)?,
                        },
                        simulation_source: ColorProfileData {
                            name: row.get(4)?,
                            bytes: row.get(5)?,
                        },
                        simulation_destination: ColorProfileData {
                            name: row.get(6)?,
                            bytes: row.get(7)?,
                        },
                        adjustment_curve: row.get(8)?,
                        adjustment_levels: row.get(9)?,
                        simulation_enabled: row.get(10)?,
                        simulation_intent: row.get(11)?,
                        simulation_library: row.get(12)?,
                        adjustment_enabled: row.get(13)?,
                        default_color_type: row.get(14)?,
                    })
                },
            )
            .map(Some)
            .map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    #[test]
    fn missing_optional_columns_and_absent_canvas_remain_distinct() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch("CREATE TABLE Canvas(MainId INTEGER); INSERT INTO Canvas VALUES(7)")
            .unwrap();
        let database = Database::from_connection(connection).unwrap();
        let settings = database
            .canvas_color_settings(7, Limits::default())
            .unwrap()
            .unwrap();
        assert_eq!(settings.source_profile(), &ColorProfileData::default());
        assert_eq!(settings.simulation_enabled_raw(), None);
        assert!(
            database
                .canvas_color_settings(8, Limits::default())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn profiles_are_not_substituted_for_each_other_and_unknown_values_survive() {
        let connection = Connection::open_in_memory().unwrap();
        connection.execute_batch("CREATE TABLE Canvas(MainId INTEGER, CanvasSrcProfileName TEXT, CanvasSrcProfile BLOB, CanvasSimulateSrcProfileName TEXT, CanvasSimulateSrcProfile BLOB, CanvasSimulateDstProfile BLOB, CanvasDoSimulateColor INTEGER, CanvasSimulateRenderingIntent INTEGER, CanvasSimulateUseLibraryType INTEGER, CanvasColorAdjustmentToneCurve BLOB); INSERT INTO Canvas VALUES(7,'source',X'000102','proof',X'ff',X'aabb',9,17,23,X'0405')").unwrap();
        let database = Database::from_connection(connection).unwrap();
        let settings = database
            .canvas_color_settings(7, Limits::default())
            .unwrap()
            .unwrap();
        assert_eq!(settings.source_profile().name(), Some("source"));
        assert_eq!(
            settings.source_profile().bytes(),
            Some([0, 1, 2].as_slice())
        );
        assert_eq!(settings.simulation_source_profile().name(), Some("proof"));
        assert_eq!(
            settings.simulation_source_profile().bytes(),
            Some([255].as_slice())
        );
        assert_eq!(
            settings.simulation_destination_profile().bytes(),
            Some([170, 187].as_slice())
        );
        assert_eq!(settings.simulation_enabled_raw(), Some(9));
        assert_eq!(settings.simulation_intent_raw(), Some(17));
        assert_eq!(settings.simulation_intent(), None);
        assert_eq!(settings.simulation_library_raw(), Some(23));
        assert_eq!(settings.adjustment_curve_raw(), Some([4, 5].as_slice()));
    }

    #[test]
    fn csp_intent_values_are_distinct_from_icc_header_intents() {
        let connection = Connection::open_in_memory().unwrap();
        connection.execute_batch("CREATE TABLE Canvas(MainId INTEGER, CanvasSimulateRenderingIntent INTEGER); INSERT INTO Canvas VALUES(1,1),(2,2),(3,3),(4,4),(5,0),(6,5),(7,-1),(8,NULL)").unwrap();
        let database = Database::from_connection(connection).unwrap();
        let expected = [
            Some(ProofRenderingIntent::Perceptual),
            Some(ProofRenderingIntent::Saturation),
            Some(ProofRenderingIntent::RelativeColorimetric),
            Some(ProofRenderingIntent::AbsoluteColorimetric),
            None,
            None,
            None,
            None,
        ];
        for (index, intent) in expected.into_iter().enumerate() {
            let settings = database
                .canvas_color_settings(index as i64 + 1, Limits::default())
                .unwrap()
                .unwrap();
            assert_eq!(settings.simulation_intent(), intent);
        }
    }

    #[test]
    fn allocation_limit_counts_all_utf8_names_and_opaque_payloads_before_reads() {
        let connection = Connection::open_in_memory().unwrap();
        connection.execute_batch("CREATE TABLE Canvas(MainId INTEGER, CanvasSrcProfileName TEXT, CanvasSrcProfile BLOB, CanvasDstProfile BLOB, CanvasColorAdjustmentLevel BLOB); INSERT INTO Canvas VALUES(7,'色',zeroblob(4),zeroblob(5),zeroblob(6))").unwrap();
        let database = Database::from_connection(connection).unwrap();
        assert!(matches!(
            database.canvas_color_settings(7, Limits::default().with_max_color_settings_bytes(17)),
            Err(Error::LimitExceeded {
                resource: "canvas color-settings bytes",
                value: 18,
                limit: 17
            })
        ));
        assert!(
            database
                .canvas_color_settings(7, Limits::default().with_max_color_settings_bytes(18))
                .unwrap()
                .is_some()
        );
    }
}
