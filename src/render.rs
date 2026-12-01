//! Strict reconstruction of saved leaf caches and measured fill primitives.

mod edge;
mod fill_tone;
mod gradient;
mod line;
mod material_line;
mod material_mono;
mod objects;
mod text;
mod text_glyphs;
mod texture;
mod tone;
mod vector;
mod water;
mod water_standard;

use gradient::{calibrated_gradient_stops, calibrated_perceptual_stops, correction_gradient_table};

use std::io::{Read, Seek};

use rusqlite::{params, types::Value};

use crate::{
    CanvasColorSettings, ClipFile, ColorBalanceAdjustment, Correction, CorrectionCurve,
    CorrectionLevel, Database, Document, Error, Layer, LayerTree, Limits, PixelFormat, RasterImage,
    Result,
};

/// Whether the document's paper layer participates in reconstruction.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PaperPolicy {
    /// Respect its stored visibility and color.
    #[default]
    Document,
    /// Explicitly omit paper, preserving transparent canvas regions.
    Hidden,
}

/// Strict rendering options; unsupported states always fail.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RenderOptions {
    /// Aggregate byte budget for live pixel buffers and mask-tile buffers.
    pub max_working_bytes: u64,
    /// Additional group-depth bound, independent of document parsing limits.
    pub max_group_depth: u32,
    /// Handling of the document's paper layer.
    pub paper: PaperPolicy,
}

impl Default for RenderOptions {
    fn default() -> Self {
        Self {
            max_working_bytes: Limits::default().max_raster_bytes(),
            max_group_depth: 64,
            paper: PaperPolicy::Document,
        }
    }
}

/// Reconstruction details. Successful rendering is not a universal CSP-parity claim.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RenderReport {
    /// Selected canvas.
    pub canvas_id: i64,
    /// Number of visible leaf caches, fill primitives and corrections evaluated.
    pub rendered_layers: u64,
    /// Peak charged render-buffer bound (masks reserve RGBA worst-case space,
    /// plus sparse-mask tile metadata; parser metadata and bounded tile scratch
    /// are excluded).
    pub peak_pixel_bytes: u64,
}

/// A reconstructed canvas and its resource report.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CanvasRender {
    /// Eight-bit straight RGBA, including transparent background.
    pub image: RasterImage,
    /// Reconstruction details.
    pub report: RenderReport,
}

struct WorkingSet {
    current: u64,
    peak: u64,
    limit: u64,
}

struct Mask {
    image: RasterImage,
    offset: (i64, i64),
    outside: u8,
    charged: u64,
    sparse_line_tiles: Option<SparseLineTiles>,
}

struct SparseLineTiles {
    grid_width: u32,
    block_width: u32,
    block_height: u32,
    present: Vec<bool>,
}

impl Mask {
    fn apply_sparse_line_default(&self, image: &mut RasterImage, in_clipping_stack: bool) {
        if self.sparse_line_tiles.is_none() {
            return;
        }
        let width = image.width() as usize;
        for (index, mut pixel) in image.rgba8_pixels_mut().unwrap().enumerate() {
            if pixel.a != 0
                && self.sparse_line_default((index % width) as i64, (index / width) as i64)
            {
                // A material in either clipping role contributes no pixel where its
                // sparse white mask has no payload; an ordinary material keeps
                // the native neutral gray work-plane value instead.
                if in_clipping_stack {
                    pixel.a = 0;
                    continue;
                }
                pixel.r = 128;
                pixel.g = 128;
                pixel.b = 128;
            }
        }
    }

    fn sparse_line_default(&self, x: i64, y: i64) -> bool {
        let Some(tiles) = &self.sparse_line_tiles else {
            return false;
        };
        let (Some(x), Some(y)) = (x.checked_sub(self.offset.0), y.checked_sub(self.offset.1))
        else {
            return false;
        };
        if x < 0
            || y < 0
            || x >= i64::from(self.image.width())
            || y >= i64::from(self.image.height())
        {
            return false;
        }
        let index = u64::from(y as u32 / tiles.block_height) * u64::from(tiles.grid_width)
            + u64::from(x as u32 / tiles.block_width);
        usize::try_from(index)
            .ok()
            .and_then(|index| tiles.present.get(index))
            .is_some_and(|present| !present)
    }

    fn value(&self, x: i64, y: i64) -> u8 {
        let Some(x) = x.checked_sub(self.offset.0) else {
            return self.outside;
        };
        let Some(y) = y.checked_sub(self.offset.1) else {
            return self.outside;
        };
        if x < 0
            || y < 0
            || x >= i64::from(self.image.width())
            || y >= i64::from(self.image.height())
        {
            return self.outside;
        }
        self.image.pixels()[(y as u64 * u64::from(self.image.width()) + x as u64) as usize]
    }
}

impl WorkingSet {
    fn charge(&mut self, bytes: u64) -> Result<()> {
        let value = self
            .current
            .checked_add(bytes)
            .ok_or(Error::OffsetOverflow)?;
        if value > self.limit {
            return Err(Error::LimitExceeded {
                resource: "render working pixel bytes",
                value,
                limit: self.limit,
            });
        }
        self.current = value;
        self.peak = self.peak.max(value);
        Ok(())
    }

    fn release(&mut self, bytes: u64) {
        self.current -= bytes;
    }

    fn canvas(&mut self, width: u32, height: u32) -> Result<Vec<u8>> {
        let size = u64::from(width)
            .checked_mul(u64::from(height))
            .and_then(|value| value.checked_mul(4))
            .ok_or(Error::OffsetOverflow)?;
        self.charge(size)?;
        let size = usize::try_from(size).map_err(|_| Error::OffsetOverflow)?;
        let mut pixels = Vec::new();
        pixels
            .try_reserve_exact(size)
            .map_err(|_| Error::LimitExceeded {
                resource: "render pixel allocation",
                value: size as u64,
                limit: self.limit,
            })?;
        pixels.resize(size, 255);
        for pixel in pixels.chunks_exact_mut(4) {
            pixel[3] = 0;
        }
        Ok(pixels)
    }
}

fn unsupported<T>(layer_id: Option<i64>, reason: impl Into<String>) -> Result<T> {
    Err(Error::UnsupportedRender {
        layer_id,
        reason: reason.into(),
    })
}

fn neutral(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Integer(value) => *value == 0,
        Value::Real(value) => *value == 0.0,
        Value::Text(value) => value.is_empty(),
        Value::Blob(value) => value.is_empty(),
    }
}

fn masked_image_effect_range(database: &Database, layer_id: i64) -> Result<bool> {
    if !database.schema().has_column("Layer", "EffectRangeType") {
        return Ok(false);
    }
    let value: Value = database.connection().query_row(
        "SELECT EffectRangeType FROM Layer WHERE MainId = ?1",
        [layer_id],
        |row| row.get(0),
    )?;
    Ok(value == Value::Integer(1))
}

fn require_neutral(
    database: &Database,
    table: &str,
    id: i64,
    columns: &[&str],
    layer: Option<i64>,
) -> Result<()> {
    for column in columns {
        if !database.schema().has_column(table, column) {
            return unsupported(layer, format!("unknown state: {table}.{column} is absent"));
        }
        // Identifiers are internal constants; the document supplies only a bound ID.
        let value: Value = database.connection().query_row(
            &format!("SELECT {column} FROM {table} WHERE MainId = ?1"),
            [id],
            |row| row.get(0),
        )?;
        if !neutral(&value) {
            return unsupported(layer, format!("active {table}.{column} is not calibrated"));
        }
    }
    Ok(())
}

fn has_rgb_proof_headers(settings: &CanvasColorSettings, destination: &[u8]) -> bool {
    let has_header = |bytes: Option<&[u8]>, space: &[u8]| {
        bytes.is_some_and(|bytes| {
            bytes.len() >= 128 && &bytes[16..20] == space && &bytes[36..40] == b"acsp"
        })
    };
    has_header(settings.simulation_source_profile().bytes(), b"RGB ")
        && has_header(
            settings.simulation_destination_profile().bytes(),
            destination,
        )
}

fn validate_proof_preview(database: &Database, canvas_id: i64, limits: Limits) -> Result<()> {
    if !database
        .schema()
        .has_column("Canvas", "CanvasDoSimulateColor")
    {
        return unsupported(
            None,
            "unknown state: Canvas.CanvasDoSimulateColor is absent",
        );
    }
    let value: Value = database.connection().query_row(
        "SELECT CanvasDoSimulateColor FROM Canvas WHERE MainId = ?1",
        [canvas_id],
        |row| row.get(0),
    )?;
    // Native RGB PNG export retains the canvas RGB bytes with either an RGB
    // assignment or a CMYK proof preview enabled or disabled. This switch
    // does not request a pixel transform. Future states remain errors.
    match value {
        Value::Null | Value::Integer(0) => Ok(()),
        Value::Integer(1) => {
            let settings = database.canvas_color_settings(canvas_id, limits)?.unwrap();
            // Zero is a retained legacy selector; current CSP values are 1..=4.
            // Unknown values cannot silently inherit a measured proof state.
            if settings
                .simulation_intent_raw()
                .is_some_and(|intent| !(0..=4).contains(&intent))
            {
                return unsupported(None, "unknown active proof rendering intent");
            }
            if has_rgb_proof_headers(&settings, b"CMYK")
                || has_rgb_proof_headers(&settings, b"RGB ")
            {
                Ok(())
            } else {
                // Retain the missing-profile diagnostic: a switch alone does
                // not establish the measured profile-backed state.
                unsupported(
                    None,
                    "active Canvas.CanvasDoSimulateColor is not calibrated: missing RGB source and RGB/CMYK destination profile headers",
                )
            }
        }
        _ => unsupported(None, "unknown Canvas.CanvasDoSimulateColor state"),
    }
}

fn validate_raw_rgb_adjustment(database: &Database, canvas_id: i64, limits: Limits) -> Result<()> {
    const COLUMN: &str = "CanvasUseColorAdjustment";
    if !database.schema().has_column("Canvas", COLUMN) {
        return unsupported(
            None,
            "unknown state: Canvas.CanvasUseColorAdjustment is absent",
        );
    }
    let value: Value = database.connection().query_row(
        "SELECT CanvasUseColorAdjustment FROM Canvas WHERE MainId = ?1",
        [canvas_id],
        |row| row.get(0),
    )?;
    match value {
        Value::Null | Value::Integer(0) => Ok(()),
        Value::Integer(1) => {
            let settings = database.canvas_color_settings(canvas_id, limits)?.unwrap();
            // Native RGB8 exports retain the leaf RGB even with a nonidentity
            // CMYK proof curve or retained custom levels. These display settings
            // do not request a transform of this raw-RGB output. Recognize the
            // measured layout without evaluating or discarding its raw payload.
            let curves = settings.adjustment_curve_raw().filter(|b| b.len() == 4160);
            let known_curves = curves.is_some_and(|bytes| {
                bytes.chunks_exact(130).all(|curve| {
                    let count = usize::from(u16::from_be_bytes([curve[0], curve[1]]));
                    if !(2..=32).contains(&count) {
                        return false;
                    }
                    curve[2..2 + count * 4]
                        .chunks_exact(4)
                        .map(|point| u16::from_be_bytes([point[0], point[1]]))
                        .try_fold(0, |last, x| (x >= last).then_some(x))
                        .is_some()
                })
            });
            if has_rgb_proof_headers(&settings, b"CMYK")
                && known_curves
                && settings
                    .adjustment_levels_raw()
                    .is_some_and(|b| b.len() == 320)
            {
                Ok(())
            } else {
                unsupported(
                    None,
                    "active Canvas.CanvasUseColorAdjustment is not calibrated: missing RGB/CMYK profiles or unknown adjustment layout",
                )
            }
        }
        _ => unsupported(None, "unknown Canvas.CanvasUseColorAdjustment state"),
    }
}

// The renderer uses the saved leaf cache, but a recorded image-material
// original must still resolve to its own block-data object. Checking that
// reference does not decode or redraw the original bitmap.
fn validate_material_original<R: Read + Seek>(
    clip: &mut ClipFile<R>,
    database: &Database,
    layer: &Layer,
) -> Result<()> {
    if !is_image_material(database, layer)?
        || !database
            .schema()
            .has_column("Layer", "ResizableOriginalMipmap")
    {
        return Ok(());
    }
    let value: Value = database.connection().query_row(
        "SELECT ResizableOriginalMipmap FROM Layer WHERE MainId=?1",
        [layer.id()],
        |row| row.get(0),
    )?;
    if neutral(&value) {
        return Ok(());
    }
    let Value::Integer(mipmap) = value else {
        return unsupported(
            Some(layer.id()),
            "unknown material original cache reference",
        );
    };
    let missing = || Error::UnsupportedRender {
        layer_id: Some(layer.id()),
        reason: "referenced material original cache has no external block data".to_owned(),
    };
    let source = database.raster_source(mipmap)?.ok_or_else(missing)?;
    let identifier = source.external_identifier().ok_or_else(missing)?;
    let record = database.external_chunk(identifier)?.ok_or_else(missing)?;
    let chunk = clip.chunk_at_offset(record.offset())?;
    if chunk.kind() != crate::ChunkKind::External {
        return Err(missing());
    }
    let object = clip.inspect_external_chunk(&chunk)?;
    if object.header().identifier() != identifier || object.body() != crate::ExternalBody::BlockData
    {
        return Err(missing());
    }
    Ok(())
}

impl<R: Read + Seek> ClipFile<R> {
    /// Reconstructs a static canvas from saved leaf caches, supported vector
    /// and text objects, and measured fill primitives, with no fallback to
    /// preview/root-cache pixels or normal blending for unsupported modes.
    ///
    /// This API is experimental. The finite CSP 5.1.5 EX matrix documented in
    /// `docs/compositing.md` records passed subsets and known calibration
    /// failures. Unmeasured configurations and arbitrary documents remain
    /// unverified. Unimplemented effects, color transforms and unknown states
    /// fail explicitly. Rendering never modifies the input file.
    pub fn render_canvas(
        &mut self,
        canvas_id: i64,
        options: RenderOptions,
    ) -> Result<CanvasRender> {
        let database = self.open_database()?;
        self.render_canvas_from_database(&database, canvas_id, options)
    }

    fn render_canvas_from_database(
        &mut self,
        database: &Database,
        canvas_id: i64,
        options: RenderOptions,
    ) -> Result<CanvasRender> {
        let document = Document::load(database, self.limits())?;
        let canvas = document
            .canvas(canvas_id)
            .ok_or_else(|| Error::UnsupportedRender {
                layer_id: None,
                reason: format!("canvas {canvas_id} does not exist"),
            })?;
        let scale = match canvas.unit() {
            0 if canvas.width().fract() == 0.0 && canvas.height().fract() == 0.0 => 1.0,
            0 => return unsupported(None, "fractional canvas dimensions"),
            1 => canvas.resolution() / 2.54,
            2 => canvas.resolution() / 25.4,
            _ => return unsupported(None, "canvas unit is not supported"),
        };
        let scaled = [canvas.width(), canvas.height()].map(|value| (value * scale).round());
        if !scaled
            .iter()
            .all(|value| (1.0..=f64::from(self.limits().max_canvas_dimension())).contains(value))
        {
            return unsupported(None, "canvas dimensions are outside render limits");
        }
        let [width, height] = scaled.map(|value| value as u32);
        validate_proof_preview(database, canvas_id, self.limits())?;
        validate_raw_rgb_adjustment(database, canvas_id, self.limits())?;
        require_neutral(
            database,
            "Canvas",
            canvas_id,
            &["CanvasDefaultColorTypeIndex"],
            None,
        )?;
        // Profile records describe tags and proof settings, not a requested
        // conversion of this raw RGB output. Native RGB8 exports with both
        // modern and legacy-only profile metadata retain the cached RGB values.
        // ICC tagging is a separate export choice; missing modern source bytes
        // must not be replaced with a legacy or host working-space guess.
        let channel_bytes: i64 = database.connection().query_row(
            "SELECT CanvasChannelBytes FROM Canvas WHERE MainId = ?1",
            [canvas_id],
            |row| row.get(0),
        )?;
        if channel_bytes != 1 {
            return unsupported(None, "canvas is not eight-bit");
        }
        let channel_order: i64 = database.connection().query_row(
            "SELECT CanvasDefaultChannelOrder FROM Canvas WHERE MainId = ?1",
            [canvas_id],
            |row| row.get(0),
        )?;
        if channel_order != 33 {
            return unsupported(None, "canvas channel order is not calibrated");
        }
        if options.max_group_depth > 128 {
            return unsupported(
                None,
                "group-depth option exceeds the recursive renderer's hard limit of 128",
            );
        }
        let tree = document
            .layer_tree(canvas_id)
            .ok_or_else(|| Error::UnsupportedRender {
                layer_id: None,
                reason: "missing layer tree".to_owned(),
            })?;
        if !tree.unreachable_layer_ids().is_empty() {
            return unsupported(None, "unreachable layer rows need explicit interpretation");
        }
        // Hidden folders do not hide unknown modes, flags or active effects
        // from diagnostics. Cache decoding still follows effective visibility.
        for layer in document
            .layers()
            .iter()
            .filter(|layer| layer.canvas_id() == canvas_id)
        {
            validate_layer(database, layer, self.limits())?;
        }
        let root =
            document
                .layer(tree.root_layer_id())
                .ok_or_else(|| Error::UnsupportedRender {
                    layer_id: None,
                    reason: "missing root layer".to_owned(),
                })?;
        validate_layer(database, root, self.limits())?;
        if root.blend_mode().raw() != 0 || root.opacity() != 256 || root.visibility_flags() != 1 {
            return unsupported(Some(root.id()), "root state is not calibrated");
        }
        let mut working = WorkingSet {
            current: 0,
            peak: 0,
            limit: options.max_working_bytes,
        };
        let mut pixels = working.canvas(width, height)?;
        let mut count = 0;
        self.render_children(
            database,
            &document,
            tree,
            tree.root_layer_id(),
            &mut pixels,
            (width, height),
            options,
            0,
            &mut working,
            &mut count,
        )?;
        Ok(CanvasRender {
            image: RasterImage::from_pixels(width, height, PixelFormat::Rgba8, pixels)?,
            report: RenderReport {
                canvas_id,
                rendered_layers: count,
                peak_pixel_bytes: working.peak,
            },
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn render_children(
        &mut self,
        database: &Database,
        document: &Document,
        tree: &LayerTree,
        parent: i64,
        target: &mut [u8],
        dimensions: (u32, u32),
        options: RenderOptions,
        depth: u32,
        working: &mut WorkingSet,
        count: &mut u64,
    ) -> Result<()> {
        if depth > options.max_group_depth {
            return Err(Error::LimitExceeded {
                resource: "render group depth",
                value: u64::from(depth),
                limit: u64::from(options.max_group_depth),
            });
        }
        let children = tree.children_of(parent).unwrap_or_default();
        let mut index = 0;
        while index < children.len() {
            let base = document
                .layer(children[index])
                .ok_or_else(|| Error::UnsupportedRender {
                    layer_id: Some(children[index]),
                    reason: "missing layer row".to_owned(),
                })?;
            if base.is_clipped() {
                return unsupported(
                    Some(base.id()),
                    "clipping has no preceding base in this folder",
                );
            }
            let mut end = index + 1;
            while end < children.len()
                && document.layer(children[end]).is_some_and(Layer::is_clipped)
            {
                end += 1;
            }
            let has_visible_clip = children[index + 1..end]
                .iter()
                .any(|id| document.layer(*id).is_some_and(Layer::is_visible));
            if has_visible_clip {
                let base_effects = database.layer_effects(base.id(), self.limits())?;
                let material_line_base = is_image_material(database, base)?
                    && base_effects
                        .as_ref()
                        .and_then(|effects| {
                            effects
                                .calibrated_line()
                                .or(effects.calibrated_material_monochrome())
                        })
                        .is_some();
                if base_effects
                    .as_ref()
                    .and_then(|effects| effects.calibrated_line_tone())
                    .is_some()
                {
                    return unsupported(
                        Some(base.id()),
                        "line/tone clipping stack is not calibrated",
                    );
                }
                let base_water = base_effects.as_ref().and_then(|effects| {
                    effects
                        .calibrated_standard_water()
                        .or(effects.calibrated_vivid_water())
                });
                let base_tone = base_effects.and_then(|effects| effects.calibrated_tone());
                let material_texture_base =
                    calibrated_material_texture_context(database, base, self.limits())?;
                let mut visible_clip_count = 0_usize;
                let mut visible_clip = None;
                let mut clipped_tone = None;
                let mut clipped_edge = None;
                let mut clipped_water = None;
                let mut has_material_line_clip = false;
                let mut has_material_texture_clip = false;
                let mut has_material_line_tone_clip = false;
                for id in &children[index + 1..end] {
                    let Some(layer) = document.layer(*id).filter(|layer| layer.is_visible()) else {
                        continue;
                    };
                    visible_clip_count += 1;
                    visible_clip = Some(layer);
                    let effects = database.layer_effects(layer.id(), self.limits())?;
                    if effects
                        .as_ref()
                        .and_then(|effects| effects.calibrated_edge())
                        .is_some()
                    {
                        clipped_edge = Some(layer);
                    }
                    if effects
                        .as_ref()
                        .and_then(|effects| {
                            effects
                                .calibrated_standard_water()
                                .or(effects.calibrated_vivid_water())
                        })
                        .is_some()
                    {
                        clipped_water = Some(layer);
                    }
                    has_material_texture_clip |=
                        calibrated_material_texture_context(database, layer, self.limits())?;
                    has_material_line_clip |= is_image_material(database, layer)?
                        && effects.as_ref().is_some_and(|effects| {
                            effects.calibrated_line().is_some()
                                || effects.calibrated_material_monochrome().is_some()
                        });
                    if effects
                        .as_ref()
                        .and_then(|effects| effects.calibrated_line_tone())
                        .is_some()
                    {
                        if !calibrated_material_line_tone_context(database, layer, self.limits())? {
                            return unsupported(
                                Some(layer.id()),
                                "line/tone clipping stack is not calibrated",
                            );
                        }
                        has_material_line_tone_clip = true;
                    }
                    if let Some(effect) = effects.and_then(|effects| effects.calibrated_tone()) {
                        clipped_tone = Some(effect);
                    }
                }
                if has_material_line_tone_clip
                    && (visible_clip_count != 1
                        || base.is_folder()
                        || base.kind().raw() != 1
                        || base.visibility_flags() & 2 != 0
                        || base.blend_mode().raw() != 0
                        || base.opacity() != 256
                        || database.layer_color_effect(base.id())?.is_some()
                        || database
                            .layer_effects(base.id(), self.limits())?
                            .is_some_and(|effects| effects.active() != Some(false)))
                {
                    return unsupported(
                        Some(base.id()),
                        "material line/tone clipping companion is not calibrated",
                    );
                }
                if material_texture_base || has_material_texture_clip {
                    if material_texture_base
                        && (calibrated_material_color_texture_context(
                            database,
                            base,
                            self.limits(),
                        )? || calibrated_material_edge_texture_context(
                            database,
                            base,
                            self.limits(),
                        )? || calibrated_material_standard_texture_context(
                            database,
                            base,
                            self.limits(),
                        )?)
                    {
                        return unsupported(
                            Some(base.id()),
                            "combined texture clipping base is not calibrated",
                        );
                    }
                    let companion = if material_texture_base {
                        visible_clip.unwrap()
                    } else {
                        base
                    };
                    if visible_clip_count != 1
                        || companion.is_folder()
                        || companion.kind().raw() != 1
                        || companion.visibility_flags() & 2 != 0
                        || companion.blend_mode().raw() != 0
                        || companion.opacity() != 256
                        || database.layer_color_effect(companion.id())?.is_some()
                        || database
                            .layer_effects(companion.id(), self.limits())?
                            .is_some_and(|effects| effects.active() != Some(false))
                    {
                        return unsupported(
                            Some(base.id()),
                            "texture clipping companion state is not calibrated",
                        );
                    }
                }
                if base_water.is_some() || clipped_water.is_some() {
                    if visible_clip_count != 1 {
                        return unsupported(
                            Some(base.id()),
                            "water clipping companion count is not calibrated",
                        );
                    }
                    let (water, companion) = if base_water.is_some() {
                        (base, visible_clip.unwrap())
                    } else {
                        (clipped_water.unwrap(), base)
                    };
                    if water.is_folder()
                        || water.kind().raw() != 1
                            && !calibrated_material_standard_texture_context(
                                database,
                                water,
                                self.limits(),
                            )?
                        || water.visibility_flags() & 2 != 0
                        || water.blend_mode().raw() != 0
                        || !matches!(water.opacity(), 1 | 127 | 255 | 256)
                        || (database.layer_color_effect(water.id())?.is_some()
                            && (!water.is_clipped() || water.opacity() != 255))
                        || (database
                            .layer_effects(water.id(), self.limits())?
                            .is_some_and(|effects| effects.calibrated_standard_tone().is_some())
                            && (!water.is_clipped() || water.opacity() != 255))
                        || companion.is_folder()
                        || companion.kind().raw() != 1
                        || companion.visibility_flags() & 2 != 0
                        || companion.blend_mode().raw() != 0
                        || companion.opacity() != 256
                        || database.layer_color_effect(companion.id())?.is_some()
                        || database
                            .layer_effects(companion.id(), self.limits())?
                            .is_some_and(|effects| effects.active() != Some(false))
                    {
                        return unsupported(
                            Some(water.id()),
                            "water clipping companion state is not calibrated",
                        );
                    }
                }
                if let Some(edge) = clipped_edge {
                    // New clipped-edge contexts were measured with one plain
                    // normal base and these paired opacities. Do not infer a
                    // Cartesian product or a multi-companion clipping stack.
                    if visible_clip_count != 1
                        || base.is_folder()
                        || base.kind().raw() != 1
                        || base.visibility_flags() & 2 != 0
                        || base.blend_mode().raw() != 0
                        || database.layer_color_effect(base.id())?.is_some()
                        || database
                            .layer_effects(base.id(), self.limits())?
                            .is_some_and(|effects| effects.active() != Some(false))
                        || if database.layer_color_effect(edge.id())?.is_some()
                            || database
                                .layer_effects(edge.id(), self.limits())?
                                .is_some_and(|effects| effects.calibrated_edge_tone().is_some())
                            || calibrated_material_edge_texture_context(
                                database,
                                edge,
                                self.limits(),
                            )?
                        {
                            (edge.opacity(), base.opacity()) != (255, 256)
                        } else {
                            !matches!(
                                (edge.opacity(), base.opacity()),
                                (0, 256)
                                    | (1, 255)
                                    | (17, 128)
                                    | (63, 127)
                                    | (127, 63)
                                    | (128, 17)
                                    | (255, 1)
                                    | (256, 0)
                            )
                        }
                    {
                        return unsupported(
                            Some(edge.id()),
                            "edge clipping stack context is not calibrated",
                        );
                    }
                }
                if has_material_line_clip
                    && (visible_clip_count != 1
                        || base.is_folder()
                        || base.kind().raw() != 1
                        || base.visibility_flags() & 2 != 0
                        || base.blend_mode().raw() != 0
                        || !matches!(base.opacity(), 0 | 1 | 17 | 63 | 127 | 128 | 255 | 256)
                        || database.layer_color_effect(base.id())?.is_some()
                        || database
                            .layer_effects(base.id(), self.limits())?
                            .is_some_and(|effects| effects.active() != Some(false)))
                {
                    return unsupported(
                        Some(visible_clip.unwrap().id()),
                        "image-material line context is not calibrated",
                    );
                }
                if let Some(clip) = visible_clip {
                    if calibrated_material_color_mono_context(database, clip, self.limits())?
                        && base.opacity() != 256
                    {
                        return unsupported(
                            Some(clip.id()),
                            "colored Mono clipping companion opacity is not calibrated",
                        );
                    }
                }
                if material_line_base {
                    if calibrated_material_color_mono_context(database, base, self.limits())? {
                        return unsupported(
                            Some(base.id()),
                            "colored Mono clipping base is not calibrated",
                        );
                    }
                    let clip = visible_clip.unwrap();
                    if visible_clip_count != 1
                        || clip.is_folder()
                        || clip.kind().raw() != 1
                        || clip.visibility_flags() & 2 != 0
                        || clip.blend_mode().raw() != 0
                        || !matches!(clip.opacity(), 0 | 1 | 17 | 63 | 127 | 128 | 255 | 256)
                        || database.layer_color_effect(clip.id())?.is_some()
                        || database
                            .layer_effects(clip.id(), self.limits())?
                            .is_some_and(|effects| effects.active() != Some(false))
                    {
                        return unsupported(
                            Some(base.id()),
                            "image-material line clipping companion is not calibrated",
                        );
                    }
                }
                if let Some(effect) = base_tone.or(clipped_tone) {
                    if visible_clip_count != 1 {
                        return unsupported(
                            Some(base.id()),
                            "tone clipping stack companion count is not calibrated",
                        );
                    }
                    let clip = visible_clip.unwrap();
                    let (tone_layer, companion) = if base_tone.is_some() {
                        (base, clip)
                    } else {
                        (clip, base)
                    };
                    if tone_layer.is_folder()
                        || tone_layer.kind().raw() != 1
                        || tone_layer.visibility_flags() & 2 != 0
                        || tone_layer.blend_mode().raw() != 0
                        || effect.stored_resolution() != 72.0
                        || effect.dot_position() != [0.0; 2]
                        || database
                            .layer_effects(tone_layer.id(), self.limits())?
                            .and_then(|effects| effects.tone_opacity_reflection_raw())
                            != Some(1)
                        || database
                            .layer_effects(tone_layer.id(), self.limits())?
                            .and_then(|effects| effects.tone_posterization_enabled_raw())
                            != Some(0)
                        || (tone_layer.is_clipped()
                            && database.layer_color_effect(tone_layer.id())?.is_some()
                            && (tone_layer.opacity() != 255 || companion.opacity() != 256))
                        || !plain_tone_clipping_companion(database, companion, self.limits())?
                    {
                        return unsupported(
                            Some(tone_layer.id()),
                            "tone clipping stack context is not calibrated",
                        );
                    }
                }
                if base.is_folder() && base.blend_mode().raw() == 30 {
                    // Native pass-through folders provide no isolated alpha
                    // for following clipping siblings. CSP evaluates those
                    // siblings independently, even when this base is hidden.
                    self.render_node(
                        database,
                        document,
                        tree,
                        base.id(),
                        target,
                        dimensions,
                        options,
                        depth,
                        working,
                        count,
                        false,
                        false,
                    )?;
                    for id in &children[index + 1..end] {
                        self.render_node(
                            database, document, tree, *id, target, dimensions, options, depth,
                            working, count, false, false,
                        )?;
                    }
                    index = end;
                    continue;
                }
                if !calibrated_mode(base.blend_mode().raw()) {
                    return unsupported(
                        Some(base.id()),
                        "clipping base blend mode is not calibrated",
                    );
                }
                let mut group = working.canvas(dimensions.0, dimensions.1)?;
                self.render_node(
                    database,
                    document,
                    tree,
                    base.id(),
                    &mut group,
                    dimensions,
                    options,
                    depth,
                    working,
                    count,
                    true,
                    false,
                )?;
                for id in &children[index + 1..end] {
                    self.render_node(
                        database, document, tree, *id, &mut group, dimensions, options, depth,
                        working, count, false, true,
                    )?;
                }
                for (destination, source) in target.chunks_exact_mut(4).zip(group.chunks_exact(4)) {
                    // Ordinary base opacity scales the finished stack. A tone
                    // base already reflected its opacity into density before
                    // clipping and receives no second attenuation here.
                    let mut source: [u8; 4] = source.try_into().unwrap();
                    let opacity = if base_tone.is_some() {
                        256
                    } else {
                        base.opacity() as u32
                    };
                    source[3] = scaled_alpha(source[3], opacity);
                    blend_over(base.blend_mode().raw(), destination, source);
                }
                working.release(group.len() as u64);
            } else {
                self.render_node(
                    database,
                    document,
                    tree,
                    base.id(),
                    target,
                    dimensions,
                    options,
                    depth,
                    working,
                    count,
                    false,
                    false,
                )?;
            }
            index = end;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn render_node(
        &mut self,
        database: &Database,
        document: &Document,
        tree: &LayerTree,
        id: i64,
        target: &mut [u8],
        dimensions: (u32, u32),
        options: RenderOptions,
        depth: u32,
        working: &mut WorkingSet,
        count: &mut u64,
        clipping_base: bool,
        alpha_lock: bool,
    ) -> Result<()> {
        let id = &id;
        let layer = document
            .layer(*id)
            .ok_or_else(|| Error::UnsupportedRender {
                layer_id: Some(*id),
                reason: "missing layer row".to_owned(),
            })?;
        validate_layer(database, layer, self.limits())?;
        let mode = if clipping_base {
            0
        } else {
            layer.blend_mode().raw()
        };
        let mut opacity = if clipping_base {
            256
        } else {
            layer.opacity() as u32
        };
        if !layer.is_visible() {
            return Ok(());
        }
        if layer.kind().raw() == 1584 && options.paper == PaperPolicy::Hidden {
            return Ok(());
        }
        if layer.kind().raw() == 1584 {
            let source = paper_color(database, layer)?;
            for destination in target.chunks_exact_mut(4) {
                normal_over(destination, source);
            }
            *count += 1;
            return Ok(());
        }
        let mask = if layer.visibility_flags() & 2 != 0 {
            Some(self.render_mask(database, layer, working)?)
        } else {
            None
        };
        if layer.kind().raw() == 2 && !layer.is_folder() && !is_image_material(database, layer)? {
            let effect = database
                .layer_effects(*id, self.limits())?
                .and_then(|effects| effects.calibrated_fill_tone())
                .ok_or_else(|| Error::UnsupportedRender {
                    layer_id: Some(*id),
                    reason: "fill tone is not calibrated".to_owned(),
                })?;
            let uniform_mask = mask.as_ref().is_some_and(|mask| {
                mask.offset == (0, 0)
                    && mask.outside == 255
                    && mask.image.width() >= dimensions.0
                    && mask.image.height() >= dimensions.1
                    && mask.image.pixels().iter().all(|&value| value == 255)
            });
            if depth != 0 || clipping_base || alpha_lock || !uniform_mask {
                return unsupported(
                    Some(*id),
                    "fill tone requires a root-level primitive and present full-white mask",
                );
            }
            // This is an explicitly recognized solid-fill primitive. Do not
            // decode or substitute its default-white render-cache metadata.
            let pixels = working.canvas(dimensions.0, dimensions.1)?;
            let bytes = pixels.len() as u64;
            let mut image =
                RasterImage::from_pixels(dimensions.0, dimensions.1, PixelFormat::Rgba8, pixels)?;
            tone::apply_specified_fill(&mut image, effect);
            for (destination, source) in target
                .chunks_exact_mut(4)
                .zip(image.pixels().chunks_exact(4))
            {
                normal_over(destination, source.try_into().unwrap());
            }
            working.release(bytes);
            if let Some(mask) = mask {
                working.release(mask.charged);
            }
            *count += 1;
            return Ok(());
        }
        if layer.kind().is_correction() {
            if clipping_base {
                return unsupported(
                    Some(*id),
                    "correction clipping-base state is not calibrated",
                );
            }
            let correction = database
                .correction_layer(*id, self.limits())?
                .ok_or_else(|| Error::UnsupportedRender {
                    layer_id: Some(*id),
                    reason: "correction parameters are absent".to_owned(),
                })?;
            let tables = correction_tables(correction.correction())?;
            let gradient = correction_gradient_table(correction.correction())?;
            for (index, destination) in target.chunks_exact_mut(4).enumerate() {
                if destination[3] == 0 {
                    continue;
                }
                let color = if let Some(gradient) = &gradient {
                    let index = (298_912 * u32::from(destination[0])
                        + 586_611 * u32::from(destination[1])
                        + 114_478 * u32::from(destination[2])
                        + 500_000)
                        / 1_000_000;
                    gradient[index.min(255) as usize]
                } else if let Some(tables) = &tables {
                    std::array::from_fn(|channel| {
                        tables[channel][usize::from(destination[channel])]
                    })
                } else {
                    correction_color(
                        correction.correction(),
                        [destination[0], destination[1], destination[2]],
                    )?
                };
                let mut strength = scaled_alpha(255, opacity);
                if let Some(mask) = &mask {
                    let value = mask.value(
                        (index % dimensions.0 as usize) as i64,
                        (index / dimensions.0 as usize) as i64,
                    );
                    strength = (u32::from(strength) * u32::from(value) / 255) as u8;
                }
                apply_blend(
                    mode,
                    destination,
                    [color[0], color[1], color[2], strength],
                    true,
                );
            }
            *count += 1;
        } else if layer.is_folder() {
            if alpha_lock && mode == 30 {
                return unsupported(Some(*id), "clipped pass-through folder is not calibrated");
            }
            let offset: (i64, i64) = database.connection().query_row(
                "SELECT LayerOffsetX, LayerOffsetY FROM Layer WHERE MainId = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            if offset != (0, 0) {
                return unsupported(Some(*id), "folder placement is not calibrated");
            }
            match mode {
                30 if opacity == 256 && mask.is_none() => self.render_children(
                    database,
                    document,
                    tree,
                    *id,
                    target,
                    dimensions,
                    options,
                    depth + 1,
                    working,
                    count,
                )?,
                30 => {
                    let mut group = working.canvas(dimensions.0, dimensions.1)?;
                    group.copy_from_slice(target);
                    self.render_children(
                        database,
                        document,
                        tree,
                        *id,
                        &mut group,
                        dimensions,
                        options,
                        depth + 1,
                        working,
                        count,
                    )?;
                    for (index, (before, after)) in target
                        .chunks_exact_mut(4)
                        .zip(group.chunks_exact(4))
                        .enumerate()
                    {
                        if let Some(mask) = &mask {
                            let m = mask.value(
                                (index % dimensions.0 as usize) as i64,
                                (index / dimensions.0 as usize) as i64,
                            );
                            let scale = if m == 255 { 1.0 } else { f64::from(m) / 256.0 };
                            interpolate_pass_weight(
                                before,
                                after,
                                f64::from(opacity) / 256.0 * scale,
                            );
                        } else {
                            interpolate_pass_group(before, after, opacity);
                        }
                    }
                    working.release(group.len() as u64);
                }
                mode if calibrated_mode(mode) => {
                    let edge_effect = database
                        .layer_effects(*id, self.limits())?
                        .and_then(|effects| effects.calibrated_edge());
                    // Native outside-source probes isolate the folder within
                    // the canvas before evaluating its edge.
                    let mut group = working.canvas(dimensions.0, dimensions.1)?;
                    self.render_children(
                        database,
                        document,
                        tree,
                        *id,
                        &mut group,
                        dimensions,
                        options,
                        depth + 1,
                        working,
                        count,
                    )?;
                    if let Some(effect) = database.layer_color_effect(*id)? {
                        for pixel in group.chunks_exact_mut(4) {
                            let color = effect.map_rgb(pixel[..3].try_into().unwrap());
                            pixel[..3].copy_from_slice(&color);
                        }
                    }
                    if let Some(effect) = edge_effect {
                        let bytes = group.len() as u64;
                        working.charge(bytes)?;
                        let image = RasterImage::from_pixels(
                            dimensions.0,
                            dimensions.1,
                            PixelFormat::Rgba8,
                            group,
                        )?;
                        group = edge::expand_edge(&image, effect, 0)?.into_pixels();
                        working.release(bytes);
                    }
                    if let Some(effect) = database
                        .layer_effects(*id, self.limits())?
                        .and_then(|effects| effects.calibrated_tone())
                    {
                        let mut image = RasterImage::from_pixels(
                            dimensions.0,
                            dimensions.1,
                            PixelFormat::Rgba8,
                            group,
                        )?;
                        // Reflected folder opacity enters the composed density
                        // before tone generation, then its mask is applied.
                        tone::apply(&mut image, effect, (0, 0), opacity);
                        group = image.into_pixels();
                        opacity = 256;
                    }
                    if let Some(effect) = database
                        .layer_effects(*id, self.limits())?
                        .and_then(|effects| effects.calibrated_vivid_water())
                    {
                        let mut image = RasterImage::from_pixels(
                            dimensions.0,
                            dimensions.1,
                            PixelFormat::Rgba8,
                            group,
                        )?;
                        let plan = water::prepare(&image, effect, *id)?;
                        let scratch = plan.working_bytes();
                        working.charge(scratch)?;
                        water::apply(&mut image, plan);
                        working.release(scratch);
                        group = image.into_pixels();
                    }
                    if let Some(effect) = database
                        .layer_effects(*id, self.limits())?
                        .and_then(|effects| effects.calibrated_standard_water())
                    {
                        // The group's clear RGB must not enter blurred
                        // boundaries through the kernel's source-word bias.
                        for pixel in group.chunks_exact_mut(4) {
                            if pixel[3] == 0 {
                                pixel[..3].fill(0);
                            }
                        }
                        let image = RasterImage::from_pixels(
                            dimensions.0,
                            dimensions.1,
                            PixelFormat::Rgba8,
                            group,
                        )?;
                        let plan = water_standard::prepare(&image, effect)?;
                        let scratch = plan.working_bytes();
                        working.charge(scratch)?;
                        let (result, shift) = water_standard::apply(&image, plan, (0, 0))?;
                        group = image.into_pixels();
                        group.fill(0);
                        for (index, pixel) in result.pixels().chunks_exact(4).enumerate() {
                            let x = shift.0 + (index % result.width() as usize) as i64;
                            let y = shift.1 + (index / result.width() as usize) as i64;
                            if x >= 0
                                && y >= 0
                                && x < i64::from(dimensions.0)
                                && y < i64::from(dimensions.1)
                            {
                                let at = (y as usize * dimensions.0 as usize + x as usize) * 4;
                                group[at..at + 4].copy_from_slice(pixel);
                            }
                        }
                        drop(result);
                        working.release(scratch);
                    }
                    for (index, (destination, pixel)) in target
                        .chunks_exact_mut(4)
                        .zip(group.chunks_exact(4))
                        .enumerate()
                    {
                        let mut source: [u8; 4] = pixel.try_into().unwrap();
                        source[3] = scaled_alpha(source[3], opacity);
                        if let Some(mask) = &mask {
                            let m = mask.value(
                                (index % dimensions.0 as usize) as i64,
                                (index / dimensions.0 as usize) as i64,
                            );
                            source[3] = (u32::from(source[3]) * u32::from(m) / 255) as u8;
                        }
                        apply_blend(mode, destination, source, alpha_lock);
                    }
                    working.release(group.len() as u64);
                }
                _ => {
                    return unsupported(Some(*id), "folder mode/opacity has not been calibrated");
                }
            }
        } else {
            let source = database.layer_raster_source(*id)?;
            let material = is_image_material(database, layer)?;
            let objects = if layer.kind().raw() == 0 && !material {
                let cached = source
                    .as_ref()
                    .and_then(|source| source.external_identifier());
                if let Some(cached) = cached
                    && database.external_chunk(cached)?.is_some()
                {
                    None
                } else {
                    objects::LayerObjects::read(database, *id, self.limits())?
                }
            } else {
                None
            };
            if objects.is_none() {
                if layer.kind().raw() == 0 || material {
                    if !database
                        .schema()
                        .has_column("Layer", "DrawToRenderOffscreenType")
                    {
                        return unsupported(Some(*id), "unknown non-raster cache renderer kind");
                    }
                    let kind: Option<i64> = database.connection().query_row(
                        "SELECT DrawToRenderOffscreenType FROM Layer WHERE MainId = ?1",
                        [id],
                        |row| row.get(0),
                    )?;
                    if !matches!(kind, Some(10 | 11 | 20 | 40)) {
                        return unsupported(
                            Some(*id),
                            "non-raster cache renderer kind is not calibrated",
                        );
                    }
                } else if !matches!(layer.kind().raw(), 1 | 3) {
                    return unsupported(Some(*id), "leaf cache kind has not been calibrated");
                }
            }
            if !calibrated_mode(mode) {
                return unsupported(Some(*id), "blend mode has not been calibrated");
            }
            validate_material_original(self, database, layer)?;
            let (mut image, mut size, object_origin) = if let Some(objects) = objects {
                let (x, y) = database.connection().query_row(
                    "SELECT LayerOffsetX, LayerOffsetY FROM Layer WHERE MainId = ?1",
                    [id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                let dpi = document
                    .canvas(layer.canvas_id())
                    .expect("validated canvas")
                    .resolution();
                let halo = database
                    .layer_effects(*id, self.limits())?
                    .and_then(|effects| effects.calibrated_edge())
                    .map_or(0, |edge| (edge.width() + 1.5).ceil() as u32);
                let origin = (-i64::from(halo), -i64::from(halo));
                let padded = (
                    dimensions
                        .0
                        .checked_add(2 * halo)
                        .ok_or(Error::OffsetOverflow)?,
                    dimensions
                        .1
                        .checked_add(2 * halo)
                        .ok_or(Error::OffsetOverflow)?,
                );
                let image =
                    objects.rasterize(self, database, padded, origin, (x, y), dpi, working)?;
                let size = image.pixels().len() as u64;
                (image, size, Some(origin))
            } else {
                let source = source.ok_or_else(|| Error::UnsupportedRender {
                    layer_id: Some(*id),
                    reason: "required render cache is absent".to_owned(),
                })?;
                let size = u64::from(source.attributes().bitmap_width())
                    .checked_mul(u64::from(source.attributes().bitmap_height()))
                    .and_then(|value| value.checked_mul(4))
                    .ok_or(Error::OffsetOverflow)?;
                working.charge(size)?;
                let image = self.decode_raster(database, &source)?;
                if !image.data_state().is_present() {
                    return unsupported(Some(*id), "required cache has no external pixels");
                }
                (image, size, None)
            };
            if image.format() != PixelFormat::Rgba8 {
                return unsupported(Some(*id), "leaf cache is not RGBA8");
            }
            let mut mask_applied_before_effect = false;
            // Native masked-image range quantizes source alpha before Gray extraction.
            if layer.kind().raw() == 2
                && is_image_material(database, layer)?
                && masked_image_effect_range(database, *id)?
                && database
                    .layer_effects(*id, self.limits())?
                    .is_some_and(|effects| {
                        effects.calibrated_line().is_some()
                            && effects.calibrated_material_monochrome().is_none()
                    })
            {
                if let Some(mask) = &mask {
                    // Identity material geometry has checked zero cache offsets.
                    let width = image.width() as usize;
                    for (index, mut pixel) in image.rgba8_pixels_mut().unwrap().enumerate() {
                        let x = (index % width) as i64;
                        let y = (index / width) as i64;
                        pixel.a = (u32::from(pixel.a) * u32::from(mask.value(x, y)) / 255) as u8;
                    }
                    mask_applied_before_effect = true;
                }
            }
            // Frozen competing order: byte alpha-mask before vivid watercolor.
            if masked_image_effect_range(database, *id)?
                && database
                    .layer_effects(*id, self.limits())?
                    .is_some_and(|effects| {
                        effects.calibrated_vivid_water().is_some()
                            && effects.calibrated_standard_water().is_none()
                            && effects.calibrated_edge().is_none()
                            && effects.calibrated_tone().is_none()
                    })
            {
                if let Some(mask) = &mask {
                    let mask_offset = database.connection().query_row(
                        "SELECT LayerOffsetX, LayerOffsetY, LayerRenderOffscrOffsetX, LayerRenderOffscrOffsetY FROM Layer WHERE MainId = ?1",
                        [*id], |row| Ok((row.get::<_,i64>(0)?, row.get::<_,i64>(1)?, row.get::<_,i64>(2)?, row.get::<_,i64>(3)?)),
                    )?;
                    let mask_x = mask_offset
                        .0
                        .checked_add(mask_offset.2)
                        .ok_or(Error::OffsetOverflow)?;
                    let mask_y = mask_offset
                        .1
                        .checked_add(mask_offset.3)
                        .ok_or(Error::OffsetOverflow)?;
                    let width = image.width() as usize;
                    for (index, mut pixel) in image.rgba8_pixels_mut().unwrap().enumerate() {
                        let px = mask_x.saturating_add((index % width) as i64);
                        let py = mask_y.saturating_add((index / width) as i64);
                        pixel.a = (u32::from(pixel.a) * u32::from(mask.value(px, py)) / 255) as u8;
                    }
                    mask_applied_before_effect = true;
                }
            }
            if let Some(effect) = database
                .layer_effects(*id, self.limits())?
                .and_then(|effects| effects.calibrated_vivid_water())
            {
                let offset = database.connection().query_row(
                    "SELECT LayerOffsetX, LayerOffsetY, LayerRenderOffscrOffsetX, LayerRenderOffscrOffsetY FROM Layer WHERE MainId = ?1",
                    [*id], |row| Ok((row.get::<_,i64>(0)?, row.get::<_,i64>(1)?, row.get::<_,i64>(2)?, row.get::<_,i64>(3)?)),
                )?;
                let world_offset = (
                    offset
                        .0
                        .checked_add(offset.2)
                        .ok_or(Error::OffsetOverflow)?,
                    offset
                        .1
                        .checked_add(offset.3)
                        .ok_or(Error::OffsetOverflow)?,
                );
                let plan = water::prepare_in_canvas(&image, effect, *id, world_offset, dimensions)?;
                let bytes = plan.working_bytes();
                working.charge(bytes)?;
                water::apply(&mut image, plan);
                working.release(bytes);
            }
            if let Some((effect, table)) =
                database
                    .layer_effects(*id, self.limits())?
                    .and_then(|effects| {
                        let effect = effects.calibrated_material_monochrome()?;
                        let table =
                            line::posterization_table(effects.line_posterization_points_raw()?);
                        Some((effect, table))
                    })
            {
                if alpha_lock && !layer.is_clipped() {
                    return unsupported(
                        Some(*id),
                        "image-material line clipping stack is not calibrated",
                    );
                }
                let extent = material_line::monochrome_bounds(database, *id, layer.canvas_id())?
                    .and_then(|bounds| bounds.monochrome_extent());
                let Some(extent) = extent.filter(|_| {
                    material_mono::calibrated_dimensions(image.width(), image.height())
                }) else {
                    return unsupported(
                        Some(*id),
                        "image-material monochrome geometry is not calibrated",
                    );
                };
                let bytes =
                    material_mono::working_bytes(image.width() as usize, image.height() as usize);
                working.charge(bytes)?;
                image = if masked_image_effect_range(database, *id)? {
                    if let Some(mask) = &mask {
                        mask_applied_before_effect = true;
                        material_mono::apply_masked(image, extent, effect, &table, |x, y| {
                            mask.value(x as i64, y as i64)
                        })?
                    } else {
                        material_mono::apply(image, extent, effect, &table)?
                    }
                } else {
                    material_mono::apply(image, extent, effect, &table)?
                };
                working.release(bytes);
                if !mask_applied_before_effect {
                    if let Some(mask) = &mask {
                        mask.apply_sparse_line_default(
                            &mut image,
                            layer.is_clipped() || clipping_base,
                        );
                    }
                }
            } else if let Some((effect, table)) = database
                .layer_effects(*id, self.limits())?
                .and_then(|effects| {
                    let effect = effects.calibrated_line()?;
                    let table = line::posterization_table(effects.line_posterization_points_raw()?);
                    Some((effect, table))
                })
            {
                let bytes = size / 4;
                working.charge(bytes)?;
                let gray = line::prepare_gray(&mut image, effect, &table);
                line::apply(&mut image, &gray, effect);
                drop(gray);
                working.release(bytes);
                if is_image_material(database, layer)? && !mask_applied_before_effect {
                    if let Some(mask) = &mask {
                        mask.apply_sparse_line_default(
                            &mut image,
                            layer.is_clipped() || clipping_base,
                        );
                    }
                }
                if is_image_material(database, layer)? {
                    let Some(bounds) = material_line::bounds(database, *id, layer.canvas_id())?
                    else {
                        return unsupported(
                            Some(*id),
                            "image-material line geometry is not calibrated",
                        );
                    };
                    material_line::clip(&mut image, bounds);
                }
            }
            if default_material_reduction(database, layer)?
                && database
                    .layer_effects(*id, self.limits())?
                    .is_some_and(|effects| {
                        effects
                            .calibrated_line()
                            .or(effects.calibrated_material_monochrome())
                            .is_some()
                    })
            {
                if depth != 0 || clipping_base || alpha_lock {
                    return unsupported(
                        Some(*id),
                        "reduced image-material line stack is not calibrated",
                    );
                }
                // Line extraction reads the unreduced cache. The default
                // monochrome thresholds act on its completed RGB/alpha.
                for mut pixel in image.rgba8_pixels_mut().unwrap() {
                    pixel.r = if pixel.r >= 128 { 255 } else { 0 };
                    pixel.g = if pixel.g >= 128 { 255 } else { 0 };
                    pixel.b = if pixel.b >= 128 { 255 } else { 0 };
                    pixel.a = if pixel.a >= 128 { 255 } else { 0 };
                }
            }
            let (mut x, mut y) = if let Some(origin) = object_origin {
                origin
            } else {
                let offset = database.connection().query_row(
                    "SELECT LayerOffsetX, LayerOffsetY, LayerRenderOffscrOffsetX, LayerRenderOffscrOffsetY FROM Layer WHERE MainId = ?1",
                    params![id], |row| Ok((row.get::<_,i64>(0)?, row.get::<_,i64>(1)?, row.get::<_,i64>(2)?, row.get::<_,i64>(3)?)),
                )?;
                (
                    offset
                        .0
                        .checked_add(offset.2)
                        .ok_or(Error::OffsetOverflow)?,
                    offset
                        .1
                        .checked_add(offset.3)
                        .ok_or(Error::OffsetOverflow)?,
                )
            };
            if let Some((edge_effect, tone_effect)) = database
                .layer_effects(*id, self.limits())?
                .and_then(|effects| effects.calibrated_edge_tone())
            {
                if clipping_base {
                    return unsupported(
                        Some(*id),
                        "combined edge/tone clipping base is not calibrated",
                    );
                }
                working.charge(size)?;
                let coverage = RasterImage::from_pixels(
                    image.width(),
                    image.height(),
                    PixelFormat::Rgba8,
                    image.pixels().to_vec(),
                )?;
                tone::apply(&mut image, tone_effect, (x, y), layer.opacity() as u32);
                let halo = (edge_effect.width() + 1.5).ceil() as u32;
                let width = image
                    .width()
                    .checked_add(halo * 2)
                    .ok_or(Error::OffsetOverflow)?;
                let height = image
                    .height()
                    .checked_add(halo * 2)
                    .ok_or(Error::OffsetOverflow)?;
                let expanded_size = u64::from(width)
                    .checked_mul(u64::from(height))
                    .and_then(|v| v.checked_mul(4))
                    .ok_or(Error::OffsetOverflow)?;
                working.charge(expanded_size)?;
                let envelope = edge::expand_tone_envelope(&coverage, edge_effect, halo)?;
                drop(coverage);
                working.release(size);
                let px = x
                    .checked_sub(i64::from(halo))
                    .ok_or(Error::OffsetOverflow)?;
                let py = y
                    .checked_sub(i64::from(halo))
                    .ok_or(Error::OffsetOverflow)?;
                place_normal(
                    target,
                    dimensions,
                    &envelope,
                    (px, py),
                    layer.opacity() as u32,
                    mask.as_ref(),
                    mode,
                    alpha_lock,
                );
                place_normal(
                    target,
                    dimensions,
                    &image,
                    (x, y),
                    256,
                    mask.as_ref(),
                    mode,
                    alpha_lock,
                );
                drop(image);
                working.release(size);
                drop(envelope);
                working.release(expanded_size);
                if let Some(mask) = mask {
                    working.release(mask.charged);
                }
                *count += 1;
                return Ok(());
            }
            let color_effect = database.layer_color_effect(*id)?;
            if color_effect.is_some()
                && layer.blend_mode().raw() != 0
                && database
                    .layer_effects(*id, self.limits())?
                    .is_some_and(|effects| effects.calibrated_tone().is_some())
                && (clipping_base || alpha_lock)
            {
                return unsupported(
                    Some(*id),
                    "colored tone blend clipping stack is not calibrated",
                );
            }
            let mut color_applied_per_branch =
                calibrated_material_color_texture_context(database, layer, self.limits())?;
            // Native draws raw-source tone ink before the extracted Gray line.
            // Byte mask/opacity quantization makes the stage order observable.
            if calibrated_material_line_tone_context(database, layer, self.limits())? {
                if clipping_base {
                    return unsupported(
                        Some(*id),
                        "material line/tone clipping base is not calibrated",
                    );
                }
                let effects = database.layer_effects(*id, self.limits())?.unwrap();
                let (line_effect, tone_effect) = effects.calibrated_line_tone().unwrap();
                let table =
                    line::posterization_table(effects.line_posterization_points_raw().unwrap());
                let bounds = material_line::bounds(database, *id, layer.canvas_id())?.unwrap();
                working.charge(size)?;
                let mut toned = RasterImage::from_pixels(
                    image.width(),
                    image.height(),
                    PixelFormat::Rgba8,
                    image.pixels().to_vec(),
                )?;
                tone::apply(&mut toned, tone_effect, (x, y), layer.opacity() as u32);
                working.charge(size / 4)?;
                let gray = line::prepare_gray(&mut image, line_effect, &table);
                line::apply(&mut image, &gray, line_effect);
                drop(gray);
                working.release(size / 4);
                material_line::clip(&mut image, bounds);
                if let Some(mask) = &mask {
                    mask.apply_sparse_line_default(&mut image, layer.is_clipped());
                }
                place_normal(
                    target,
                    dimensions,
                    &toned,
                    (x, y),
                    256,
                    mask.as_ref(),
                    mode,
                    alpha_lock,
                );
                place_normal(
                    target,
                    dimensions,
                    &image,
                    (x, y),
                    layer.opacity() as u32,
                    mask.as_ref(),
                    2,
                    alpha_lock,
                );
                drop(image);
                drop(toned);
                working.release(size);
                working.release(size);
                if let Some(mask) = mask {
                    working.release(mask.charged);
                }
                *count += 1;
                return Ok(());
            }
            if let Some((line_effect, tone_effect, line_table, tone_table)) = database
                .layer_effects(*id, self.limits())?
                .and_then(|effects| {
                    let (line_effect, tone_effect) = effects.calibrated_line_tone()?;
                    let line_table =
                        line::posterization_table(effects.line_posterization_points_raw()?);
                    let tone_table = if effects.tone_posterization_enabled_raw() == Some(1) {
                        Some(line::posterization_table(
                            effects.tone_posterization_points_raw()?,
                        ))
                    } else {
                        None
                    };
                    Some((line_effect, tone_effect, line_table, tone_table))
                })
            {
                // Both branches read the original cache. Sequential effect
                // application changes RGB and the union of their alpha.
                working.charge(size)?;
                let mut toned = RasterImage::from_pixels(
                    image.width(),
                    image.height(),
                    PixelFormat::Rgba8,
                    image.pixels().to_vec(),
                )?;
                if let Some(table) = &tone_table {
                    tone::posterize(&mut toned, tone_effect.color_source_raw(), table);
                }
                tone::apply(&mut toned, tone_effect, (x, y), 256);
                working.charge(size / 4)?;
                // Line posterization affects its own original-cache branch.
                let gray = line::prepare_gray(&mut image, line_effect, &line_table);
                line::apply(&mut image, &gray, line_effect);
                drop(gray);
                working.release(size / 4);
                if let Some(effect) = color_effect {
                    // Each completed branch is colored before their Multiply.
                    for branch in [&mut image, &mut toned] {
                        for mut pixel in branch.rgba8_pixels_mut().unwrap() {
                            let [red, green, blue] = effect.map_rgb([pixel.r, pixel.g, pixel.b]);
                            pixel.r = red;
                            pixel.g = green;
                            pixel.b = blue;
                        }
                    }
                    color_applied_per_branch = true;
                }
                let mut pixels = toned.into_pixels();
                for (destination, source) in pixels
                    .chunks_exact_mut(4)
                    .zip(image.pixels().chunks_exact(4))
                {
                    blend_over(2, destination, source.try_into().unwrap());
                }
                image = RasterImage::from_pixels(
                    image.width(),
                    image.height(),
                    PixelFormat::Rgba8,
                    pixels,
                )?;
                working.release(size);
            }
            // Native masked-image range quantizes source alpha before standard water.
            if masked_image_effect_range(database, *id)?
                && database
                    .layer_effects(*id, self.limits())?
                    .is_some_and(|effects| {
                        effects.calibrated_standard_water().is_some()
                            && effects.calibrated_edge().is_none()
                            && effects.calibrated_tone().is_none()
                    })
            {
                if let Some(mask) = &mask {
                    let width = image.width() as usize;
                    for (index, mut pixel) in image.rgba8_pixels_mut().unwrap().enumerate() {
                        let px = x.saturating_add((index % width) as i64);
                        let py = y.saturating_add((index / width) as i64);
                        pixel.a = (u32::from(pixel.a) * u32::from(mask.value(px, py)) / 255) as u8;
                    }
                    mask_applied_before_effect = true;
                }
            }
            if let Some(effect) = database
                .layer_effects(*id, self.limits())?
                .and_then(|effects| effects.calibrated_standard_water())
            {
                let plan = if mask.is_some() {
                    water_standard::prepare_for_canvas(&image, effect, (x, y), dimensions)?
                } else {
                    water_standard::prepare(&image, effect)?
                };
                let bytes = plan.working_bytes();
                working.charge(bytes)?;
                let before_tone = database
                    .layer_effects(*id, self.limits())?
                    .is_some_and(|effects| effects.calibrated_standard_tone().is_some());
                let (result, shift) = if before_tone {
                    water_standard::apply_before_tone(&image, plan, (x, y))?
                } else {
                    water_standard::apply(&image, plan, (x, y))?
                };
                image = result;
                working.release(size);
                size = image.pixels().len() as u64;
                working.release(bytes - size);
                x = x.checked_add(shift.0).ok_or(Error::OffsetOverflow)?;
                y = y.checked_add(shift.1).ok_or(Error::OffsetOverflow)?;
            }
            // Native masked-image range quantizes source alpha before edge expansion.
            if masked_image_effect_range(database, *id)?
                && database
                    .layer_effects(*id, self.limits())?
                    .is_some_and(|effects| {
                        effects.calibrated_edge().is_some() && effects.calibrated_tone().is_none()
                    })
            {
                if let Some(mask) = &mask {
                    let width = image.width() as usize;
                    for (index, mut pixel) in image.rgba8_pixels_mut().unwrap().enumerate() {
                        let px = x.saturating_add((index % width) as i64);
                        let py = y.saturating_add((index / width) as i64);
                        pixel.a = (u32::from(pixel.a) * u32::from(mask.value(px, py)) / 255) as u8;
                    }
                    mask_applied_before_effect = true;
                }
            }
            if let Some((effect, reflection, posterization)) = database
                .layer_effects(*id, self.limits())?
                .and_then(|effects| {
                    let effect = effects.calibrated_tone()?;
                    let reflection = effects.tone_opacity_reflection_raw()?;
                    let posterization = if effects.tone_posterization_enabled_raw() == Some(1) {
                        Some(line::posterization_table(
                            effects.tone_posterization_points_raw()?,
                        ))
                    } else {
                        None
                    };
                    Some((effect, reflection, posterization))
                })
            {
                if masked_image_effect_range(database, *id)? {
                    if let Some(mask) = &mask {
                        let width = image.width() as usize;
                        for (index, mut pixel) in image.rgba8_pixels_mut().unwrap().enumerate() {
                            let px = x.saturating_add((index % width) as i64);
                            let py = y.saturating_add((index / width) as i64);
                            // Native "masked image" first quantizes the mask
                            // product to a byte, then reflects layer opacity
                            // into tone density. Keep these stages separate.
                            pixel.a =
                                (u32::from(pixel.a) * u32::from(mask.value(px, py)) / 255) as u8;
                        }
                        mask_applied_before_effect = true;
                    }
                }
                if let Some(table) = &posterization {
                    tone::posterize(&mut image, effect.color_source_raw(), table);
                }
                let tone_opacity = if reflection == 1 {
                    layer.opacity() as u32
                } else {
                    256
                };
                tone::apply(&mut image, effect, (x, y), tone_opacity);
                if reflection == 1 {
                    // Reflected opacity already entered density; an
                    // unreflected tone instead uses ordinary output opacity.
                    opacity = 256;
                }
            }
            // A standalone tone is colored after generation; combined line/tone
            // has already colored its two branches separately.
            if let Some(effect) = color_effect.filter(|_| !color_applied_per_branch) {
                for mut pixel in image.rgba8_pixels_mut().unwrap() {
                    let [red, green, blue] = effect.map_rgb([pixel.r, pixel.g, pixel.b]);
                    pixel.r = red;
                    pixel.g = green;
                    pixel.b = blue;
                }
            }
            if let Some(effect) = database
                .layer_effects(*id, self.limits())?
                .and_then(|effects| effects.calibrated_edge())
            {
                let halo = (effect.width() + 1.5).ceil() as u32;
                let width = image
                    .width()
                    .checked_add(halo * 2)
                    .ok_or(Error::OffsetOverflow)?;
                let height = image
                    .height()
                    .checked_add(halo * 2)
                    .ok_or(Error::OffsetOverflow)?;
                let expanded_size = u64::from(width)
                    .checked_mul(u64::from(height))
                    .and_then(|v| v.checked_mul(4))
                    .ok_or(Error::OffsetOverflow)?;
                working.charge(expanded_size)?;
                image = edge::expand_edge(&image, effect, halo)?;
                working.release(size);
                size = expanded_size;
                x = x
                    .checked_sub(i64::from(halo))
                    .ok_or(Error::OffsetOverflow)?;
                y = y
                    .checked_sub(i64::from(halo))
                    .ok_or(Error::OffsetOverflow)?;
            }
            if let Some(effect) = database
                .layer_effects(*id, self.limits())?
                .and_then(|effects| {
                    if effects.calibrated_edge_texture().is_some()
                        || effects.calibrated_standard_texture().is_some()
                    {
                        None
                    } else {
                        effects.calibrated_texture()
                    }
                })
            {
                if default_material_reduction(database, layer)? {
                    texture::validate_monochrome_cache(&image, *id)?;
                }
                if calibrated_material_color_texture_context(database, layer, self.limits())? {
                    texture::apply_colored_context(
                        target,
                        dimensions,
                        &image,
                        (x, y),
                        effect,
                        opacity,
                        mask.as_ref(),
                        mode,
                        color_effect.unwrap(),
                    );
                } else {
                    if calibrated_material_texture_context(database, layer, self.limits())?
                        && (opacity != 256
                            || mode != 0
                            || mask.is_some()
                            || alpha_lock
                            || clipping_base)
                    {
                        texture::apply_context(
                            target,
                            dimensions,
                            &image,
                            (x, y),
                            effect,
                            opacity,
                            mask.as_ref(),
                            mode,
                        );
                    } else {
                        texture::apply(target, dimensions, &image, (x, y), effect, *id)?;
                    }
                }
            } else {
                place_normal(
                    target,
                    dimensions,
                    &image,
                    (x, y),
                    opacity,
                    if mask_applied_before_effect {
                        None
                    } else {
                        mask.as_ref()
                    },
                    mode,
                    alpha_lock,
                );
            }
            working.release(size);
            *count += 1;
        }
        if let Some(mask) = mask {
            working.release(mask.charged);
        }

        Ok(())
    }

    fn render_mask(
        &mut self,
        database: &Database,
        layer: &Layer,
        working: &mut WorkingSet,
    ) -> Result<Mask> {
        let source = database
            .layer_mask_raster_source(layer.id())?
            .ok_or_else(|| Error::UnsupportedRender {
                layer_id: Some(layer.id()),
                reason: "enabled mask has no cache".to_owned(),
            })?;
        let mut charged = u64::from(source.attributes().bitmap_width())
            .checked_mul(u64::from(source.attributes().bitmap_height()))
            .and_then(|value| value.checked_mul(4))
            .ok_or(Error::OffsetOverflow)?;
        working.charge(charged)?;
        let outside = match source.attributes().default_fill() {
            0 => 0,
            1 => 255,
            _ => return unsupported(Some(layer.id()), "unknown mask default fill"),
        };
        let image = self.decode_raster(database, &source)?;
        if !image.data_state().is_present() || image.format() != PixelFormat::Gray8 {
            return unsupported(Some(layer.id()), "mask requires a present Gray8 cache");
        }
        let raw = database.connection().query_row(
            "SELECT LayerOffsetX, LayerOffsetY, LayerMaskOffsetX, LayerMaskOffsetY, LayerMaskOffscrOffsetX, LayerMaskOffscrOffsetY FROM Layer WHERE MainId = ?1",
            [layer.id()], |row| Ok((row.get::<_,i64>(0)?,row.get::<_,i64>(1)?,row.get::<_,i64>(2)?,row.get::<_,i64>(3)?,row.get::<_,i64>(4)?,row.get::<_,i64>(5)?)),
        )?;
        let x = raw
            .0
            .checked_add(raw.2)
            .and_then(|value| value.checked_add(raw.4))
            .ok_or(Error::OffsetOverflow)?;
        let y = raw
            .1
            .checked_add(raw.3)
            .and_then(|value| value.checked_add(raw.5))
            .ok_or(Error::OffsetOverflow)?;
        let mut sparse_line_tiles = None;
        if outside == 255
            && layer.kind().raw() == 2
            && is_image_material(database, layer)?
            && database
                .layer_effects(layer.id(), self.limits())?
                .is_some_and(|effects| {
                    effects.calibrated_line().is_some()
                        || effects.calibrated_material_monochrome().is_some()
                })
        {
            let identifier =
                source
                    .external_identifier()
                    .ok_or_else(|| Error::UnsupportedRender {
                        layer_id: Some(layer.id()),
                        reason: "sparse mask reference is absent".to_owned(),
                    })?;
            let record =
                database
                    .external_chunk(identifier)?
                    .ok_or_else(|| Error::UnsupportedRender {
                        layer_id: Some(layer.id()),
                        reason: "sparse mask external chunk is absent".to_owned(),
                    })?;
            let chunk = self.chunk_at_offset(record.offset())?;
            let object = self.inspect_external_chunk(&chunk)?;
            let data = self.read_block_data(&object)?;
            let attr = source.attributes();
            let count = u64::from(attr.block_grid_width())
                .checked_mul(u64::from(attr.block_grid_height()))
                .ok_or(Error::OffsetOverflow)?;
            if data.blocks().len() as u64 != count
                || data
                    .blocks()
                    .iter()
                    .enumerate()
                    .any(|(i, block)| block.index() as usize != i)
            {
                return unsupported(
                    Some(layer.id()),
                    "sparse material mask tile order is not calibrated",
                );
            }
            let any_present = data.blocks().iter().any(|block| block.payload().is_some());
            let any_empty = data.blocks().iter().any(|block| block.payload().is_none());
            if any_present && any_empty {
                if data.blocks().iter().any(|block| {
                    block.status() != 1
                        || block.parameters().channel_count() != 1
                        || (block.parameters().width(), block.parameters().height()) != (256, 256)
                }) {
                    return unsupported(
                        Some(layer.id()),
                        "sparse material mask block layout is not calibrated",
                    );
                }
                let cache = database.layer_raster_source(layer.id())?.ok_or_else(|| {
                    Error::UnsupportedRender {
                        layer_id: Some(layer.id()),
                        reason: "material cache is absent".to_owned(),
                    }
                })?;
                if (x, y) != (0, 0)
                    || attr.bitmap_width() < cache.attributes().bitmap_width()
                    || attr.bitmap_height() < cache.attributes().bitmap_height()
                    || (attr.packing().block_width(), attr.packing().block_height()) != (256, 256)
                    || attr.block_grid_width() != attr.bitmap_width().div_ceil(256)
                    || attr.block_grid_height() != attr.bitmap_height().div_ceil(256)
                {
                    return unsupported(
                        Some(layer.id()),
                        "sparse material mask placement is not calibrated",
                    );
                }
                working.charge(count)?;
                charged = charged.checked_add(count).ok_or(Error::OffsetOverflow)?;
                sparse_line_tiles = Some(SparseLineTiles {
                    grid_width: attr.block_grid_width(),
                    block_width: attr.packing().block_width(),
                    block_height: attr.packing().block_height(),
                    present: data
                        .blocks()
                        .iter()
                        .map(|block| block.payload().is_some())
                        .collect(),
                });
            }
        }
        Ok(Mask {
            image,
            offset: (x, y),
            outside,
            charged,
            sparse_line_tiles,
        })
    }
}

fn calibrated_effect_layer_kind(database: &Database, layer: &Layer) -> Result<bool> {
    if layer.is_folder() {
        return Ok(layer.kind().raw() == 0);
    }
    if matches!(layer.kind().raw(), 1 | 3) {
        return Ok(true);
    }
    if layer.kind().raw() != 0
        || !database
            .schema()
            .has_column("Layer", "DrawToRenderOffscreenType")
    {
        return Ok(false);
    }
    let kind: Option<i64> = database.connection().query_row(
        "SELECT DrawToRenderOffscreenType FROM Layer WHERE MainId = ?1",
        [layer.id()],
        |row| row.get(0),
    )?;
    Ok(matches!(kind, Some(10 | 40)))
}

// Effect families opt in separately to these measured folder mask, mode and
// opacity states, without changing the general layer-kind policy.
fn calibrated_folder_effect_context(database: &Database, layer: &Layer) -> Result<bool> {
    if !layer.is_folder()
        || layer.is_clipped()
        || !matches!(layer.blend_mode().raw(), 0 | 2)
        || !matches!(layer.opacity(), 1 | 127 | 255 | 256)
    {
        return Ok(false);
    }
    if layer.visibility_flags() & 2 == 0 {
        return Ok(layer.kind().raw() == 0 && matches!(layer.masking_flags(), 0 | 32));
    }
    Ok(layer.kind().raw() == 2
        && layer.masking_flags() == 32
        && database
            .layer_mask_raster_source(layer.id())?
            .is_some_and(|source| matches!(source.attributes().default_fill(), 0 | 1)))
}

fn default_material_reduction(database: &Database, layer: &Layer) -> Result<bool> {
    if layer.kind().raw() != 0 || layer.is_folder() {
        return Ok(false);
    }
    default_material_reduction_fields(database, layer.id())
}

fn default_material_reduction_fields(database: &Database, layer_id: i64) -> Result<bool> {
    for column in ["DrawToRenderOffscreenType", "UsePreviewColorType"] {
        if !database.schema().has_column("Layer", column) {
            return Ok(false);
        }
    }
    let state: (Value, Value) = database.connection().query_row(
        "SELECT DrawToRenderOffscreenType, UsePreviewColorType FROM Layer WHERE MainId = ?1",
        [layer_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if state != (Value::Integer(20), Value::Integer(1)) {
        return Ok(false);
    }
    for (column, expected) in [
        ("PreviewColorTypeIndex", 2),
        ("PreviewColorTypeBlackChecked", 1),
        ("PreviewColorTypeWhiteChecked", 1),
        ("PreviewColorTypeColorToAlpha", 1),
        ("PreviewColorTypeApplyOpacity", 1),
        ("PreviewColorTypeThresholdImage", 2_147_483_648),
        ("PreviewColorTypeThresholdAlpha", 2_147_483_648),
        ("PreviewColorTypeApplyOpacityNewRender", 1),
        ("DrawUpperMipmapForMonochromeIndex", 1),
        ("DrawUpperMipmapForMonochromeUse", 1),
    ] {
        if !database.schema().has_column("Layer", column) {
            return Ok(false);
        }
        let value: Value = database.connection().query_row(
            &format!("SELECT {column} FROM Layer WHERE MainId = ?1"),
            [layer_id],
            |row| row.get(0),
        )?;
        if value != Value::Integer(expected) {
            return Ok(false);
        }
    }
    // These fields identify the measured default reduction state. Plain
    // material and texture caches already contain it; line extraction instead
    // reads the unreduced cache and thresholds its completed output.
    Ok(true)
}

fn calibrated_material_color_mono_context(
    database: &Database,
    layer: &Layer,
    limits: Limits,
) -> Result<bool> {
    if !is_image_material(database, layer)?
        || layer.is_folder()
        || layer.blend_mode().raw() != 0
        || database
            .layer_color_effect(layer.id())?
            .is_none_or(|effect| effect.enabled_raw() != 1)
        || masked_image_effect_range(database, layer.id())?
        || !database.schema().has_column("Layer", "UsePreviewColorType")
        || database.line_extraction_precision_flag_raw(layer.id())? != Some(1)
        || database.line_extraction_precision_raw(layer.id())? != Some(2)
        || material_line::monochrome_bounds(database, layer.id(), layer.canvas_id())?.is_none()
        || database
            .layer_effects(layer.id(), limits)?
            .is_none_or(|effects| effects.calibrated_material_monochrome().is_none())
    {
        return Ok(false);
    }
    let reduction: Value = database.connection().query_row(
        "SELECT UsePreviewColorType FROM Layer WHERE MainId=?1",
        [layer.id()],
        |r| r.get(0),
    )?;
    if reduction != Value::Integer(0) {
        return Ok(false);
    }
    if layer.visibility_flags() & 2 != 0 {
        return Ok(layer.kind().raw() == 2
            && !layer.is_clipped()
            && layer.opacity() == 128
            && layer.masking_flags() == 0
            && database
                .layer_mask_raster_source(layer.id())?
                .is_some_and(|m| m.attributes().default_fill() == 0));
    }
    Ok(layer.kind().raw() == 0
        && layer.masking_flags() == 0
        && if layer.is_clipped() {
            layer.opacity() == 255
        } else {
            matches!(layer.opacity(), 127 | 256)
        })
}

fn calibrated_material_line_tone_context(
    database: &Database,
    layer: &Layer,
    limits: Limits,
) -> Result<bool> {
    if !is_image_material(database, layer)?
        || layer.is_folder()
        || layer.blend_mode().raw() != 0
        || database.layer_color_effect(layer.id())?.is_some()
        || masked_image_effect_range(database, layer.id())?
        || !database.schema().has_column("Layer", "UsePreviewColorType")
        || database.line_extraction_precision_flag_raw(layer.id())? != Some(1)
        || database.line_extraction_precision_raw(layer.id())? != Some(2)
        || material_line::bounds(database, layer.id(), layer.canvas_id())?.is_none()
    {
        return Ok(false);
    }
    let Some(effects) = database.layer_effects(layer.id(), limits)? else {
        return Ok(false);
    };
    let Some((_, tone)) = effects.calibrated_line_tone() else {
        return Ok(false);
    };
    if tone.stored_resolution() != 72.0
        || tone.dot_shape_raw() != 1
        || tone.frequency() != 30.0
        || tone.angle_raw() != 45
        || tone.color_source_raw() != 1
        || tone.dot_position() != [0.0; 2]
        || effects.tone_posterization_enabled_raw() != Some(0)
    {
        return Ok(false);
    }
    let reduction: Value = database.connection().query_row(
        "SELECT UsePreviewColorType FROM Layer WHERE MainId=?1",
        [layer.id()],
        |r| r.get(0),
    )?;
    if reduction != Value::Integer(0) {
        return Ok(false);
    }
    if layer.visibility_flags() & 2 != 0 {
        return Ok(layer.kind().raw() == 2
            && !layer.is_clipped()
            && layer.opacity() == 128
            && layer.masking_flags() == 0
            && database
                .layer_mask_raster_source(layer.id())?
                .is_some_and(|m| m.attributes().default_fill() == 0));
    }
    Ok(layer.kind().raw() == 0
        && layer.masking_flags() == 0
        && if layer.is_clipped() {
            layer.opacity() == 255
        } else {
            matches!(layer.opacity(), 127 | 256)
        })
}

fn calibrated_material_color_texture_context(
    database: &Database,
    layer: &Layer,
    limits: Limits,
) -> Result<bool> {
    if !is_image_material(database, layer)?
        || layer.is_folder()
        || layer.blend_mode().raw() != 0
        || database
            .layer_color_effect(layer.id())?
            .is_none_or(|effect| effect.enabled_raw() != 1)
        || masked_image_effect_range(database, layer.id())?
        || !database.schema().has_column("Layer", "UsePreviewColorType")
        || material_line::bounds(database, layer.id(), layer.canvas_id())?.is_none()
        || database
            .layer_effects(layer.id(), limits)?
            .is_none_or(|effects| effects.calibrated_texture().is_none())
    {
        return Ok(false);
    }
    let reduction: Value = database.connection().query_row(
        "SELECT UsePreviewColorType FROM Layer WHERE MainId=?1",
        [layer.id()],
        |r| r.get(0),
    )?;
    if reduction != Value::Integer(0) {
        return Ok(false);
    }
    if layer.visibility_flags() & 2 != 0 {
        return Ok(layer.kind().raw() == 2
            && !layer.is_clipped()
            && layer.opacity() == 128
            && layer.masking_flags() == 0
            && database
                .layer_mask_raster_source(layer.id())?
                .is_some_and(|m| m.attributes().default_fill() == 0));
    }
    Ok(layer.kind().raw() == 0
        && layer.masking_flags() == 0
        && if layer.is_clipped() {
            layer.opacity() == 255
        } else {
            matches!(layer.opacity(), 127 | 256)
        })
}

fn calibrated_material_edge_texture_context(
    database: &Database,
    layer: &Layer,
    limits: Limits,
) -> Result<bool> {
    if !is_image_material(database, layer)?
        || layer.is_folder()
        || layer.blend_mode().raw() != 0
        || database.layer_color_effect(layer.id())?.is_some()
        || masked_image_effect_range(database, layer.id())?
        || !database.schema().has_column("Layer", "UsePreviewColorType")
        || material_line::bounds(database, layer.id(), layer.canvas_id())?.is_none()
        || database
            .layer_effects(layer.id(), limits)?
            .is_none_or(|effects| effects.calibrated_edge_texture().is_none())
    {
        return Ok(false);
    }
    let reduction: Value = database.connection().query_row(
        "SELECT UsePreviewColorType FROM Layer WHERE MainId=?1",
        [layer.id()],
        |r| r.get(0),
    )?;
    if reduction != Value::Integer(0) {
        return Ok(false);
    }
    if layer.visibility_flags() & 2 != 0 {
        return Ok(layer.kind().raw() == 2
            && !layer.is_clipped()
            && layer.opacity() == 128
            && layer.masking_flags() == 0
            && database
                .layer_mask_raster_source(layer.id())?
                .is_some_and(|m| m.attributes().default_fill() == 0));
    }
    Ok(layer.kind().raw() == 0
        && layer.masking_flags() == 0
        && if layer.is_clipped() {
            layer.opacity() == 255
        } else {
            matches!(layer.opacity(), 127 | 256)
        })
}

fn calibrated_material_standard_texture_context(
    database: &Database,
    layer: &Layer,
    limits: Limits,
) -> Result<bool> {
    if !is_image_material(database, layer)?
        || layer.is_folder()
        || layer.blend_mode().raw() != 0
        || database.layer_color_effect(layer.id())?.is_some()
        || masked_image_effect_range(database, layer.id())?
        || !database.schema().has_column("Layer", "UsePreviewColorType")
        || material_line::bounds(database, layer.id(), layer.canvas_id())?.is_none()
        || database
            .layer_effects(layer.id(), limits)?
            .is_none_or(|effects| effects.calibrated_standard_texture().is_none())
    {
        return Ok(false);
    }
    let reduction: Value = database.connection().query_row(
        "SELECT UsePreviewColorType FROM Layer WHERE MainId=?1",
        [layer.id()],
        |r| r.get(0),
    )?;
    if reduction != Value::Integer(0) {
        return Ok(false);
    }
    if layer.visibility_flags() & 2 != 0 {
        return Ok(layer.kind().raw() == 2
            && !layer.is_clipped()
            && layer.opacity() == 128
            && layer.masking_flags() == 0
            && database
                .layer_mask_raster_source(layer.id())?
                .is_some_and(|m| m.attributes().default_fill() == 0));
    }
    Ok(layer.kind().raw() == 0
        && layer.masking_flags() == 0
        && if layer.is_clipped() {
            layer.opacity() == 255
        } else {
            matches!(layer.opacity(), 127 | 256)
        })
}

fn calibrated_material_texture_context(
    database: &Database,
    layer: &Layer,
    limits: Limits,
) -> Result<bool> {
    let effects = database.layer_effects(layer.id(), limits)?;
    if effects
        .as_ref()
        .is_some_and(|effects| effects.calibrated_edge_texture().is_some())
    {
        return calibrated_material_edge_texture_context(database, layer, limits);
    }
    if effects
        .as_ref()
        .is_some_and(|effects| effects.calibrated_standard_texture().is_some())
    {
        return calibrated_material_standard_texture_context(database, layer, limits);
    }
    if calibrated_material_color_texture_context(database, layer, limits)? {
        return Ok(true);
    }
    if !is_image_material(database, layer)?
        || !matches!(layer.opacity(), 1 | 127 | 255 | 256)
        || !matches!(layer.blend_mode().raw(), 0 | 2)
        || layer.is_clipped() && layer.blend_mode().raw() != 0
        || database.layer_color_effect(layer.id())?.is_some()
        || database
            .layer_effects(layer.id(), limits)?
            .is_none_or(|effects| effects.calibrated_texture().is_none())
        || material_line::bounds(database, layer.id(), layer.canvas_id())?.is_none()
    {
        return Ok(false);
    }
    let reduction: Value = database.connection().query_row(
        "SELECT UsePreviewColorType FROM Layer WHERE MainId=?1",
        [layer.id()],
        |r| r.get(0),
    )?;
    if reduction != Value::Integer(0) {
        return Ok(false);
    }
    if layer.visibility_flags() & 2 == 0 {
        return Ok(layer.kind().raw() == 0 && matches!(layer.masking_flags(), 0 | 32));
    }
    Ok(layer.kind().raw() == 2
        && layer.blend_mode().raw() == 0
        && !layer.is_clipped()
        && layer.masking_flags() == 0
        && database
            .layer_mask_raster_source(layer.id())?
            .is_some_and(|mask| mask.attributes().default_fill() == 0))
}

fn is_image_material(database: &Database, layer: &Layer) -> Result<bool> {
    if !matches!(layer.kind().raw(), 0 | 2)
        || layer.is_folder()
        || !database
            .schema()
            .has_column("Layer", "DrawToRenderOffscreenType")
    {
        return Ok(false);
    }
    let kind: Value = database.connection().query_row(
        "SELECT DrawToRenderOffscreenType FROM Layer WHERE MainId = ?1",
        [layer.id()],
        |row| row.get(0),
    )?;
    if kind != Value::Integer(20) {
        return Ok(false);
    }
    if layer.kind().raw() == 2 {
        for column in [
            "ResizableOriginalMipmap",
            "ResizableImageInfo",
            "LayerLayerMaskMipmap",
            "LayerLayerMaskThumbnail",
        ] {
            if !database.schema().has_column("Layer", column) {
                return Ok(false);
            }
        }
        let valid: i64 = database.connection().query_row(
            "SELECT CASE WHEN typeof(ResizableOriginalMipmap)='integer' AND ResizableOriginalMipmap>0
                AND typeof(ResizableImageInfo)='blob' AND length(ResizableImageInfo)=184
                AND typeof(LayerLayerMaskMipmap)='integer' AND LayerLayerMaskMipmap>0
                AND typeof(LayerLayerMaskThumbnail)='integer' AND LayerLayerMaskThumbnail>0
                THEN 1 ELSE 0 END FROM Layer WHERE MainId=?1",
            [layer.id()],
            |row| row.get(0),
        )?;
        return Ok(valid == 1);
    }
    Ok(true)
}

fn require_inactive_effect_flags(database: &Database, layer_id: i64) -> Result<()> {
    for column in ["LayerEffectAttached", "LayerEffectHas1_0_19"] {
        if !database.schema().has_column("Layer", column) {
            if column == "LayerEffectAttached" {
                continue;
            }
            return unsupported(
                Some(layer_id),
                format!("unknown state: Layer.{column} is absent"),
            );
        }
        let value: Value = database.connection().query_row(
            &format!("SELECT {column} FROM Layer WHERE MainId = ?1"),
            [layer_id],
            |row| row.get(0),
        )?;
        if !matches!(value, Value::Null | Value::Integer(0 | 1)) {
            return unsupported(Some(layer_id), "inactive effect metadata is not calibrated");
        }
    }
    Ok(())
}

fn plain_tone_clipping_companion(
    database: &Database,
    layer: &Layer,
    limits: Limits,
) -> Result<bool> {
    if layer.is_folder()
        || layer.kind().raw() != 1
        || layer.visibility_flags() & 2 != 0
        || layer.blend_mode().raw() != 0
        || layer.opacity() != 256
        || database.layer_color_effect(layer.id())?.is_some()
    {
        return Ok(false);
    }
    Ok(database
        .layer_effects(layer.id(), limits)?
        .is_none_or(|effects| effects.active() == Some(false)))
}

fn validate_layer(database: &Database, layer: &Layer, limits: Limits) -> Result<()> {
    let id = Some(layer.id());
    // Native filter dispatch can remain active even when pixel flags and a
    // present RGBA cache suggest an ordinary raster. Do not silently render
    // that cache as a pixel layer while ignoring its correction renderer.
    if matches!(layer.kind().raw(), 1 | 3)
        && database.schema().has_column("Layer", "SpecialRenderType")
    {
        let renderer: Value = database.connection().query_row(
            "SELECT SpecialRenderType FROM Layer WHERE MainId = ?1",
            [layer.id()],
            |row| row.get(0),
        )?;
        if renderer == Value::Integer(13) {
            return unsupported(id, "pixel layer has correction renderer metadata");
        }
        if !neutral(&renderer) {
            return unsupported(id, "pixel renderer metadata is not calibrated");
        }
    }
    let color_effect = database.layer_color_effect(layer.id())?;
    if let Some(effect) = color_effect {
        let folder_color_context = calibrated_folder_effect_context(database, layer)?;
        if effect.enabled_raw() != 1
            || !calibrated_effect_layer_kind(database, layer)?
                && !folder_color_context
                && !calibrated_material_color_mono_context(database, layer, limits)?
                && !calibrated_material_color_texture_context(database, layer, limits)?
            || layer.is_folder() && layer.blend_mode().raw() != 0 && !folder_color_context
        {
            return unsupported(id, "layer-color effect state is not calibrated");
        }
    }
    let effects = database.layer_effects(layer.id(), limits)?;
    let fill = effects
        .as_ref()
        .and_then(|effects| effects.calibrated_fill_tone());
    if fill.is_some() && !fill_tone::calibrated(database, layer)? {
        return unsupported(id, "specified-density fill primitive is not calibrated");
    }
    let known_inactive_effects = effects
        .as_ref()
        .is_some_and(|effects| effects.active() == Some(false));
    if layer.kind().raw() == 2 && is_image_material(database, layer)? {
        let measured_line = effects.as_ref().is_some_and(|effects| {
            effects.calibrated_line().is_some()
                || effects.calibrated_material_monochrome().is_some()
        }) || calibrated_material_line_tone_context(database, layer, limits)?;
        let measured_texture = calibrated_material_texture_context(database, layer, limits)?;
        if (!measured_line && !measured_texture)
            || !matches!(layer.opacity(), 0 | 1 | 17 | 63 | 127 | 128 | 255 | 256)
        {
            return unsupported(id, "masked image-material line context is not calibrated");
        }
        let mask = database.layer_mask_raster_source(layer.id())?;
        let known_default = mask.is_some_and(|mask| {
            match (layer.masking_flags(), mask.attributes().default_fill()) {
                (0, 0) | (1, 1) => true,
                // Older measured Gray snapshots retain flag0 with white default.
                (0, 1) => effects
                    .as_ref()
                    .is_some_and(|effects| effects.calibrated_line().is_some()),
                _ => false,
            }
        });
        if !matches!(layer.masking_flags(), 0 | 1)
            || layer.visibility_flags() & 2 == 0
            || !known_default
        {
            return unsupported(id, "image-material mask fallback state is not calibrated");
        }
    }
    let hidden_solid_fill = !layer.is_visible()
        && (effects.is_none() || known_inactive_effects)
        && fill_tone::calibrated(database, layer)?;
    // Genuine Native UI masks couple white outside with masking flag1.
    // Keep this separate from unknown masking words and missing caches.
    let white_raster_mask = layer.kind().raw() == 3
        && !layer.is_folder()
        && layer.visibility_flags() & 2 != 0
        && layer.masking_flags() == 1
        && database
            .layer_mask_raster_source(layer.id())?
            .is_some_and(|source| source.attributes().default_fill() == 1);
    let boundary_active = if let Some(effects) = &effects {
        let Some(active) = effects.active() else {
            return unsupported(id, "unknown layer-effect parameter state");
        };
        if active {
            if effects.calibrated_edge_texture().is_some()
                && !calibrated_material_edge_texture_context(database, layer, limits)?
            {
                return unsupported(
                    id,
                    "combined edge/texture material context is not calibrated",
                );
            }
            if effects.calibrated_standard_texture().is_some()
                && !calibrated_material_standard_texture_context(database, layer, limits)?
            {
                return unsupported(
                    id,
                    "combined standard/texture material context is not calibrated",
                );
            }
            let edge = effects.calibrated_edge();
            let legacy_edge = effects.legacy_simple_edge().is_some();
            let water = effects.calibrated_vivid_water();
            let standard_water = effects.calibrated_standard_water();
            let tone = effects.calibrated_tone();
            if effects.calibrated_edge_tone().is_some() {
                let context = color_effect.is_none()
                    && !layer.is_folder()
                    && layer.blend_mode().raw() == 0
                    && !masked_image_effect_range(database, layer.id())?
                    && if layer.visibility_flags() & 2 != 0 {
                        layer.kind().raw() == 3
                            && !layer.is_clipped()
                            && layer.opacity() == 128
                            && layer.masking_flags() == 0
                            && database
                                .layer_mask_raster_source(layer.id())?
                                .is_some_and(|source| source.attributes().default_fill() == 0)
                    } else {
                        layer.kind().raw() == 1
                            && layer.masking_flags() == 0
                            && if layer.is_clipped() {
                                layer.opacity() == 255
                            } else {
                                matches!(layer.opacity(), 127 | 256)
                            }
                    };
                if !context {
                    return unsupported(id, "combined edge/tone context is not calibrated");
                }
            }
            let toned_standard_context = effects.calibrated_standard_tone().is_some();
            if toned_standard_context {
                let context = color_effect.is_none()
                    && !layer.is_folder()
                    && layer.blend_mode().raw() == 0
                    && !masked_image_effect_range(database, layer.id())?
                    && if layer.visibility_flags() & 2 != 0 {
                        layer.kind().raw() == 3
                            && !layer.is_clipped()
                            && layer.opacity() == 128
                            && layer.masking_flags() == 0
                            && database
                                .layer_mask_raster_source(layer.id())?
                                .is_some_and(|source| source.attributes().default_fill() == 0)
                    } else {
                        layer.kind().raw() == 1
                            && layer.masking_flags() == 0
                            && if layer.is_clipped() {
                                layer.opacity() == 255
                            } else {
                                matches!(layer.opacity(), 127 | 256)
                            }
                    };
                if !context {
                    return unsupported(
                        id,
                        "combined standard-water/tone context is not calibrated",
                    );
                }
            }
            let line_tone = effects.calibrated_line_tone();
            let material_line_tone =
                calibrated_material_line_tone_context(database, layer, limits)?;
            if line_tone.is_some()
                && (layer.is_folder()
                    || layer.kind().raw() != 1
                    || layer.visibility_flags() & 2 != 0
                    || layer.blend_mode().raw() != 0
                    || layer.opacity() != 256
                    || layer.is_clipped())
                && !material_line_tone
            {
                return unsupported(id, "line/tone layer context is not calibrated");
            }
            if tone.is_some_and(|effect| effect.dot_position() != [0.0; 2])
                && (layer.is_folder()
                    || layer.kind().raw() != 1
                    || layer.visibility_flags() & 2 != 0
                    || layer.blend_mode().raw() != 0
                    || layer.is_clipped()
                    || effects.tone_posterization_enabled_raw() != Some(0)
                        && color_effect.is_none())
            {
                return unsupported(id, "positioned tone layer context is not calibrated");
            }
            if tone.is_some()
                && effects.tone_posterization_enabled_raw() == Some(1)
                && (layer.is_folder()
                    || layer.kind().raw() != 1
                    || layer.visibility_flags() & 2 != 0
                    || layer.blend_mode().raw() != 0
                    || layer.is_clipped())
            {
                return unsupported(id, "posterized tone layer context is not calibrated");
            }
            if tone.is_some()
                && effects.tone_opacity_reflection_raw() == Some(0)
                && (layer.is_folder()
                    || layer.kind().raw() != 1
                    || layer.visibility_flags() & 2 != 0
                    || layer.blend_mode().raw() != 0
                    || layer.is_clipped())
            {
                return unsupported(id, "unreflected tone layer context is not calibrated");
            }
            let masked_pixel_tone = tone.is_some_and(|effect| {
                layer.kind().raw() == 3
                    && layer.visibility_flags() & 2 != 0
                    && effect.stored_resolution() == 72.0
            });
            let blended_pixel_tone = tone.is_some_and(|effect| {
                layer.kind().raw() == 1
                    && layer.visibility_flags() & 2 == 0
                    && effect.stored_resolution() == 72.0
                    && matches!(effect.dot_shape_raw(), 1 | 2 | 6 | 7 | 8 | 24)
                    && calibrated_mode(layer.blend_mode().raw())
            });
            let clipped_pixel_tone = tone.is_some_and(|effect| {
                layer.kind().raw() == 1
                    && layer.visibility_flags() & 2 == 0
                    && layer.blend_mode().raw() == 0
                    && effect.stored_resolution() == 72.0
            });
            let colored_pixel_tone = line_tone.is_some()
                || tone.is_some_and(|effect| {
                    layer.kind().raw() == 1
                        && layer.visibility_flags() & 2 == 0
                        && (layer.blend_mode().raw() == 0
                            || blended_pixel_tone
                                && layer.opacity() == 256
                                && effects.tone_opacity_reflection_raw() == Some(1)
                                && effects.tone_posterization_enabled_raw() == Some(0)
                                && effect.dot_position() == [0.0, 0.0]
                                && effect.frequency() == 30.0
                                && effect.angle_raw() == 0
                                && effect.noise_size_raw() == 30
                                && effect.noise_coefficient_raw() == 0)
                        && !layer.is_clipped()
                        && effect.stored_resolution() == 72.0
                });
            let colored_circle_tone_context = tone.is_some_and(|effect| {
                effect.stored_resolution() == 72.0
                    && effect.dot_shape_raw() == 1
                    && effect.frequency() == 30.0
                    && effect.angle_raw() == 45
                    && effect.color_source_raw() == 1
                    && effect.dot_position() == [0.0; 2]
            }) && effects.tone_opacity_reflection_raw()
                == Some(1)
                && effects.tone_posterization_enabled_raw() == Some(0)
                && color_effect.is_some()
                && !layer.is_folder()
                && layer.blend_mode().raw() == 0
                && !masked_image_effect_range(database, layer.id())?
                && if layer.visibility_flags() & 2 != 0 {
                    layer.kind().raw() == 3
                        && !layer.is_clipped()
                        && layer.opacity() == 128
                        && layer.masking_flags() == 0
                        && database
                            .layer_mask_raster_source(layer.id())?
                            .is_some_and(|source| source.attributes().default_fill() == 0)
                } else {
                    layer.kind().raw() == 1
                        && layer.is_clipped()
                        && layer.opacity() == 255
                        && layer.masking_flags() == 0
                };
            let texture = effects.calibrated_texture();
            let material_texture_context =
                calibrated_material_texture_context(database, layer, limits)?;
            let monochrome = effects.calibrated_material_monochrome();
            let line = effects.calibrated_line().or(monochrome);
            let material_line = line.is_some() && is_image_material(database, layer)?;
            let material_color_mono =
                calibrated_material_color_mono_context(database, layer, limits)?;
            let blended_material_line = material_line
                && layer.kind().raw() == 0
                && !layer.is_folder()
                && layer.blend_mode().raw() == 2
                && matches!(layer.opacity(), 1 | 127 | 255 | 256)
                && !layer.is_clipped()
                && layer.visibility_flags() & 2 == 0
                && color_effect.is_none()
                && !default_material_reduction(database, layer)?;
            if monochrome.is_some() && !material_line {
                return unsupported(id, "monochrome extraction requires an image-material layer");
            }
            if material_line {
                if default_material_reduction(database, layer)? {
                    let effect = line.unwrap();
                    if layer.opacity() != 256
                        || layer.is_clipped()
                        || layer.visibility_flags() & 2 != 0
                        || effect.black_fill_enabled_raw() != 0
                        || effect.black_fill_threshold_word_raw() != 0xf0f0_f0f0
                        || effect.posterization_enabled_raw() != 0
                        || effect.width_adjustment_raw() != 0
                        || effect.detection_raw() != 15
                        || effect.directions_raw() != [1; 4]
                        || effect.monochrome_density_parameter_raw() != 5.0
                        || effect.monochrome_garbage_removal_raw() != 5.0
                        || database.line_extraction_precision_raw(layer.id())? != Some(2)
                    {
                        return unsupported(
                            id,
                            "reduced image-material line controls are not calibrated",
                        );
                    }
                }
                if monochrome.is_some()
                    && !matches!(
                        database.line_extraction_precision_raw(layer.id())?,
                        Some(1..=3)
                    )
                {
                    return unsupported(
                        id,
                        "image-material monochrome precision is not calibrated",
                    );
                }
                if layer.blend_mode().raw() != 0 && !blended_material_line
                    || !matches!(layer.opacity(), 0 | 1 | 17 | 63 | 127 | 128 | 255 | 256)
                    || (layer.visibility_flags() & 2 != 0 && layer.kind().raw() != 2)
                    || color_effect.is_some() && !material_color_mono
                {
                    return unsupported(id, "image-material line context is not calibrated");
                }
                let geometry = if monochrome.is_some() {
                    material_line::monochrome_bounds(database, layer.id(), layer.canvas_id())?
                } else {
                    material_line::bounds(database, layer.id(), layer.canvas_id())?
                };
                if geometry.is_none() {
                    return unsupported(id, "image-material line geometry is not calibrated");
                }
            }
            if edge.is_none()
                && water.is_none()
                && standard_water.is_none()
                && tone.is_none()
                && texture.is_none()
                && line.is_none()
                && line_tone.is_none()
                && fill.is_none()
            {
                return unsupported(id, "layer effect is not calibrated");
            }
            if (line.is_some() || line_tone.is_some())
                && (layer.is_folder()
                    || layer.kind().raw() != 1 && !material_line && !material_line_tone
                    || database.line_extraction_precision_flag_raw(layer.id())? != Some(1)
                    || !matches!(
                        database.line_extraction_precision_raw(layer.id())?,
                        Some(1..=3)
                    ))
            {
                return unsupported(
                    id,
                    "line-extraction layer kind or precision is not calibrated",
                );
            }
            if texture.is_some() && !is_image_material(database, layer)? {
                return unsupported(id, "texture layer kind is not calibrated");
            }
            if texture.is_some() && !default_material_reduction(database, layer)? {
                require_neutral(database, "Layer", layer.id(), &["UsePreviewColorType"], id)?;
            }
            let folder_tone_context = tone.is_some_and(|effect| {
                effect.stored_resolution() == 72.0
                    && effect.dot_shape_raw() == 1
                    && effect.frequency() == 30.0
                    && effect.angle_raw() == 45
                    && effect.color_source_raw() == 1
                    && effect.dot_position() == [0.0; 2]
            }) && effects.tone_opacity_reflection_raw() == Some(1)
                && effects.tone_posterization_enabled_raw() == Some(0)
                && color_effect.is_none()
                && calibrated_folder_effect_context(database, layer)?;
            if tone.is_some()
                && (layer.is_folder()
                    || !matches!(layer.kind().raw(), 1 | 3)
                    || tone.is_some_and(|effect| effect.dot_shape_raw() != 1)
                        && layer.kind().raw() != 1
                        && !masked_pixel_tone)
                && !folder_tone_context
            {
                return unsupported(id, "tone layer kind is not calibrated");
            }
            let folder_boundary_context =
                (edge.is_some() || water.is_some() || standard_water.is_some())
                    && color_effect.is_none()
                    && calibrated_folder_effect_context(database, layer)?;
            if water.is_some()
                && (layer.is_folder() || !matches!(layer.kind().raw(), 1 | 3))
                && !folder_boundary_context
            {
                return unsupported(id, "water-edge layer kind is not calibrated");
            }
            // Measured standard-water leaf contexts: native masks or normal/multiply,
            // with clipped roles separately bounded by the stack validation.
            let colored_standard_context = standard_water.is_some()
                && color_effect.is_some()
                && !layer.is_folder()
                && layer.blend_mode().raw() == 0
                && !masked_image_effect_range(database, layer.id())?
                && if layer.visibility_flags() & 2 != 0 {
                    layer.kind().raw() == 3
                        && !layer.is_clipped()
                        && layer.opacity() == 128
                        && layer.masking_flags() == 0
                        && database
                            .layer_mask_raster_source(layer.id())?
                            .is_some_and(|source| source.attributes().default_fill() == 0)
                } else {
                    layer.kind().raw() == 1
                        && layer.masking_flags() == 0
                        && if layer.is_clipped() {
                            layer.opacity() == 255
                        } else {
                            matches!(layer.opacity(), 127 | 256)
                        }
                };
            let leaf_standard_context = standard_water.is_some()
                && !layer.is_folder()
                && color_effect.is_none()
                && matches!(layer.blend_mode().raw(), 0 | 2)
                && matches!(layer.opacity(), 1 | 127 | 255 | 256)
                && (!layer.is_clipped() || layer.blend_mode().raw() == 0)
                && if layer.visibility_flags() & 2 != 0 {
                    layer.kind().raw() == 3
                        && !layer.is_clipped()
                        && database
                            .layer_mask_raster_source(layer.id())?
                            .is_some_and(|source| {
                                matches!(
                                    (layer.masking_flags(), source.attributes().default_fill()),
                                    (0, 0)
                                ) || (layer.blend_mode().raw() == 0
                                    && matches!(
                                        (layer.masking_flags(), source.attributes().default_fill()),
                                        (1, 1)
                                    ))
                            })
                } else {
                    layer.kind().raw() == 1 && matches!(layer.masking_flags(), 0 | 32)
                };
            if standard_water.is_some()
                && (layer.is_folder() || layer.kind().raw() != 1)
                && !folder_boundary_context
                && !leaf_standard_context
                && !toned_standard_context
                && !colored_standard_context
                && !calibrated_material_standard_texture_context(database, layer, limits)?
            {
                return unsupported(id, "standard water-edge layer kind is not calibrated");
            }
            let leaf_vivid_context = water.is_some()
                && !layer.is_folder()
                && color_effect.is_none()
                && matches!(layer.blend_mode().raw(), 0 | 2)
                && matches!(layer.opacity(), 1 | 127 | 255 | 256)
                && (!layer.is_clipped() || layer.blend_mode().raw() == 0)
                && if layer.visibility_flags() & 2 != 0 {
                    layer.kind().raw() == 3
                        && !layer.is_clipped()
                        && (white_raster_mask
                            || (layer.masking_flags() == 0
                                && database
                                    .layer_mask_raster_source(layer.id())?
                                    .is_some_and(|source| source.attributes().default_fill() == 0)))
                } else {
                    layer.kind().raw() == 1 && matches!(layer.masking_flags(), 0 | 32)
                };
            // Measured raster edges expand before layer opacity and blending.
            // Other effect combinations retain their existing validation.
            let blended_raster_edge = edge.is_some()
                && layer.kind().raw() == 1
                && !layer.is_folder()
                && (!layer.is_clipped() || layer.blend_mode().raw() == 0)
                && layer.visibility_flags() & 2 == 0
                && color_effect.is_none()
                && calibrated_mode(layer.blend_mode().raw())
                && matches!(layer.opacity(), 0 | 1 | 17 | 63 | 127 | 128 | 255 | 256);
            // Measured raster edges precede the
            // existing opacity, byte-mask and blend stages. Native pairs are
            // kind3 black/masking0/default0 or white/masking1/default1.
            let masked_raster_edge = edge.is_some()
                && layer.kind().raw() == 3
                && !layer.is_folder()
                && (!layer.is_clipped() || layer.blend_mode().raw() == 0)
                && layer.visibility_flags() & 2 != 0
                && (white_raster_mask
                    || layer.masking_flags() == 0
                        && database
                            .layer_mask_raster_source(layer.id())?
                            .is_some_and(|source| source.attributes().default_fill() == 0))
                && color_effect.is_none()
                && calibrated_mode(layer.blend_mode().raw())
                && matches!(layer.opacity(), 0 | 1 | 17 | 63 | 127 | 128 | 255 | 256);
            let colored_raster_edge = edge.is_some()
                && color_effect.is_some()
                && !layer.is_folder()
                && layer.blend_mode().raw() == 0
                && !masked_image_effect_range(database, layer.id())?
                && if layer.visibility_flags() & 2 != 0 {
                    layer.kind().raw() == 3
                        && !layer.is_clipped()
                        && layer.opacity() == 128
                        && layer.masking_flags() == 0
                        && database
                            .layer_mask_raster_source(layer.id())?
                            .is_some_and(|source| source.attributes().default_fill() == 0)
                } else {
                    layer.kind().raw() == 1
                        && layer.masking_flags() == 0
                        && matches!(layer.opacity(), 127 | 255 | 256)
                        && (!layer.is_clipped() || layer.opacity() == 255)
                };
            let masked_vivid_context = water.is_some()
                && !layer.is_folder()
                && layer.kind().raw() == 3
                && layer.visibility_flags() & 2 != 0
                && layer.blend_mode().raw() == 0
                && matches!(layer.opacity(), 1 | 127 | 255 | 256)
                && !layer.is_clipped()
                && color_effect.is_none()
                && edge.is_none()
                && tone.is_none()
                && standard_water.is_none()
                && database
                    .layer_mask_raster_source(layer.id())?
                    .is_some_and(|source| {
                        matches!(
                            (layer.masking_flags(), source.attributes().default_fill()),
                            (0, 0) | (1, 1)
                        )
                    });
            if (color_effect.is_some() && !colored_pixel_tone
                || texture.is_none()
                    && !material_line
                    && fill.is_none()
                    && !calibrated_effect_layer_kind(database, layer)?
                || layer.blend_mode().raw() != 0 && !blended_pixel_tone
                || layer.opacity() != 256
                    && !material_line
                    && !tone.is_some_and(|effect| {
                        (layer.kind().raw() == 1 || masked_pixel_tone)
                            && effect.stored_resolution() == 72.0
                            && matches!(layer.opacity(), 0 | 1 | 17 | 63 | 127 | 128 | 255)
                    })
                || layer.is_clipped() && !clipped_pixel_tone && !material_line
                || layer.visibility_flags() & 2 != 0
                    && !masked_pixel_tone
                    && fill.is_none()
                    && !material_line)
                && !blended_raster_edge
                && !masked_raster_edge
                && !colored_raster_edge
                && !colored_circle_tone_context
                && !folder_boundary_context
                && !folder_tone_context
                && !leaf_standard_context
                && !masked_vivid_context
                && !leaf_vivid_context
                && !toned_standard_context
                && !colored_standard_context
                && !blended_material_line
                && !material_texture_context
                && !material_line_tone
                && !material_color_mono
            {
                return unsupported(id, "edge-effect layer context is not calibrated");
            }
            for (column, expected) in [
                ("LayerEffectAttached", 1),
                ("LayerEffectHas1_0_19", 1),
                ("LayerEffectEdgeNewRender", 1),
                ("EffectLayerRenderType", 10),
                ("EffectRenderType", 10),
                ("EffectReferAreaType", 10),
                ("EffectSetUpdateRectType", 10),
                ("EffectOffscreenFixType", 10),
                ("EffectOffscreenMoveType", 10),
            ] {
                if !database.schema().has_column("Layer", column) {
                    if legacy_edge && column == "LayerEffectHas1_0_19" {
                        continue;
                    }
                    return unsupported(id, "edge-effect metadata is absent");
                }
                let value: Value = database.connection().query_row(
                    &format!("SELECT {column} FROM Layer WHERE MainId = ?1"),
                    [layer.id()],
                    |row| row.get(0),
                )?;
                if legacy_edge && column == "LayerEffectEdgeNewRender" && value == Value::Null {
                    continue;
                }
                // Native standard water, tone, texture and line-only saves leave this older
                // edge flag NULL, while retaining their own active payloads.
                if (standard_water.is_some()
                    || tone.is_some()
                    || texture.is_some()
                    || line.is_some()
                    || line_tone.is_some()
                    || fill.is_some())
                    && column == "LayerEffectHas1_0_19"
                    && value == Value::Null
                {
                    continue;
                }
                if value != Value::Integer(expected) {
                    return unsupported(id, "edge-effect metadata is not calibrated");
                }
            }
            true
        } else {
            false
        }
    } else {
        false
    };
    if known_inactive_effects {
        // Native saves retain the payload and attachment flags after the
        // effect's own enable switch is cleared. Unknown payloads never take
        // this path, and non-Boolean attachment metadata still fails.
        require_inactive_effect_flags(database, layer.id())?;
    } else if !boundary_active && database.schema().has_column("Layer", "LayerEffectAttached") {
        require_neutral(database, "Layer", layer.id(), &["LayerEffectAttached"], id)?;
    }
    let mut extended_gradient = false;
    if layer.kind().is_correction() {
        let correction = database
            .correction_layer(layer.id(), limits)?
            .ok_or_else(|| Error::UnsupportedRender {
                layer_id: id,
                reason: "correction parameters are absent".to_owned(),
            })?;
        if layer.kind().raw() != 4098
            || correction.special_render_type() != Some(13)
            || !calibrated_correction(correction.correction())
        {
            return unsupported(
                id,
                "correction layers are not evaluated for this uncalibrated state",
            );
        }
        if let Correction::GradientMapWithMixing { mixing_mode, .. } = correction.correction() {
            if !database
                .schema()
                .has_column("Layer", "FilterLayerColorMixingInfo")
            {
                return unsupported(id, "gradient mixing metadata is absent");
            }
            let mixing: Value = database.connection().query_row(
                "SELECT FilterLayerColorMixingInfo FROM Layer WHERE MainId = ?1",
                [layer.id()],
                |row| row.get(0),
            )?;
            if correction.format_v132() != Some(1)
                || if *mixing_mode == 0 {
                    !neutral(&mixing)
                } else {
                    mixing != Value::Integer(1)
                }
            {
                return unsupported(id, "gradient mixing metadata is not calibrated");
            }
            extended_gradient = true;
        }
    }
    if layer.blend_mode().known_name().is_none() {
        return unsupported(
            id,
            format!("unknown blend mode {}", layer.blend_mode().raw()),
        );
    }
    // The closed-folder bit changes only palette expansion. It is retained by
    // native CSP folder duplication and is already exposed by the layer model.
    let folder_flags = if layer.is_folder() { 3 | 16 } else { 3 };
    if layer.visibility_flags() & !3 != 0 || layer.folder_flags() & !folder_flags != 0 {
        return unsupported(id, "unknown visibility/folder flags");
    }
    if layer.clip_flags() & !1 != 0 {
        return unsupported(id, "unknown clipping flags");
    }
    if !(matches!(layer.masking_flags(), 0 | 32)
        || white_raster_mask
        || layer.kind().is_correction() && matches!(layer.masking_flags(), 1 | 33)
        || (fill.is_some() || hidden_solid_fill) && layer.masking_flags() == 1
        || layer.kind().raw() == 2
            && is_image_material(database, layer)?
            && layer.masking_flags() == 1)
    {
        return unsupported(id, "unknown masking flags");
    }
    if !extended_gradient {
        require_neutral(
            database,
            "Layer",
            layer.id(),
            &["FilterLayerV132", "FilterLayerColorMixingInfo"],
            id,
        )?;
    }
    require_neutral(
        database,
        "Layer",
        layer.id(),
        &["GradationFillColorMixingInfo", "UsePreviewMaskColorType"],
        id,
    )?;
    let masked_image_tone = !layer.is_folder()
        && layer.kind().raw() == 3
        && layer.visibility_flags() & 2 != 0
        && layer.blend_mode().raw() == 0
        && !layer.is_clipped()
        && effects
            .as_ref()
            .and_then(|effects| effects.calibrated_tone())
            .is_some_and(|effect| effect.stored_resolution() == 72.0);
    // Measured single-edge masked-image states.
    let masked_range_edge = !layer.is_folder()
        && layer.kind().raw() == 3
        && layer.visibility_flags() & 2 != 0
        && layer.blend_mode().raw() == 0
        && matches!(layer.opacity(), 1 | 127 | 255 | 256)
        && !layer.is_clipped()
        && color_effect.is_none()
        && effects.as_ref().is_some_and(|effects| {
            effects.calibrated_edge().is_some() && effects.calibrated_tone().is_none()
        })
        && database
            .layer_mask_raster_source(layer.id())?
            .is_some_and(|mask| {
                matches!(
                    (layer.masking_flags(), mask.attributes().default_fill()),
                    (0, 0) | (1, 1)
                )
            });
    // Measured single standard-water masked-image states.
    let masked_range_standard = !layer.is_folder()
        && layer.kind().raw() == 3
        && layer.visibility_flags() & 2 != 0
        && layer.blend_mode().raw() == 0
        && matches!(layer.opacity(), 1 | 127 | 255 | 256)
        && !layer.is_clipped()
        && color_effect.is_none()
        && effects.as_ref().is_some_and(|effects| {
            effects.calibrated_standard_water().is_some()
                && effects.calibrated_edge().is_none()
                && effects.calibrated_tone().is_none()
        })
        && database
            .layer_mask_raster_source(layer.id())?
            .is_some_and(|mask| {
                matches!(
                    (layer.masking_flags(), mask.attributes().default_fill()),
                    (0, 0) | (1, 1)
                )
            });
    let masked_range_vivid = !layer.is_folder()
        && layer.kind().raw() == 3
        && layer.visibility_flags() & 2 != 0
        && layer.blend_mode().raw() == 0
        && matches!(layer.opacity(), 1 | 127 | 255 | 256)
        && !layer.is_clipped()
        && color_effect.is_none()
        && effects.as_ref().is_some_and(|effects| {
            effects.calibrated_vivid_water().is_some()
                && effects.calibrated_standard_water().is_none()
                && effects.calibrated_edge().is_none()
                && effects.calibrated_tone().is_none()
        })
        && database
            .layer_mask_raster_source(layer.id())?
            .is_some_and(|mask| {
                matches!(
                    (layer.masking_flags(), mask.attributes().default_fill()),
                    (0, 0) | (1, 1)
                )
            });
    let masked_range_material_gray = !layer.is_folder()
        && layer.kind().raw() == 2
        && is_image_material(database, layer)?
        && layer.visibility_flags() & 2 != 0
        && layer.blend_mode().raw() == 0
        && matches!(layer.opacity(), 1 | 127 | 255 | 256)
        && !layer.is_clipped()
        && color_effect.is_none()
        && database.line_extraction_precision_raw(layer.id())? == Some(2)
        && effects.as_ref().is_some_and(|effects| {
            effects.calibrated_line().is_some()
                && effects.calibrated_material_monochrome().is_none()
                && effects.calibrated_tone().is_none()
                && effects.calibrated_edge().is_none()
                && effects.calibrated_vivid_water().is_none()
                && effects.calibrated_standard_water().is_none()
        })
        && database
            .layer_mask_raster_source(layer.id())?
            .is_some_and(|mask| {
                matches!(
                    (layer.masking_flags(), mask.attributes().default_fill()),
                    (0, 0) | (1, 1)
                )
            });
    let masked_range_material_mono = !layer.is_folder()
        && layer.kind().raw() == 2
        && is_image_material(database, layer)?
        && layer.visibility_flags() & 2 != 0
        && layer.blend_mode().raw() == 0
        && matches!(layer.opacity(), 1 | 127 | 255 | 256)
        && !layer.is_clipped()
        && color_effect.is_none()
        && database.line_extraction_precision_raw(layer.id())? == Some(2)
        && effects.as_ref().is_some_and(|effects| {
            effects.calibrated_material_monochrome().is_some()
                && effects.calibrated_line().is_none()
                && effects.calibrated_tone().is_none()
                && effects.calibrated_edge().is_none()
                && effects.calibrated_vivid_water().is_none()
                && effects.calibrated_standard_water().is_none()
        })
        && database
            .layer_mask_raster_source(layer.id())?
            .is_some_and(|mask| {
                matches!(
                    (layer.masking_flags(), mask.attributes().default_fill()),
                    (0, 0) | (1, 1)
                )
            });
    if !((masked_image_tone
        || masked_range_edge
        || masked_range_standard
        || masked_range_vivid
        || masked_range_material_gray
        || masked_range_material_mono)
        && masked_image_effect_range(database, layer.id())?)
    {
        require_neutral(database, "Layer", layer.id(), &["EffectRangeType"], id)?;
    }
    if !default_material_reduction(database, layer)? {
        require_neutral(database, "Layer", layer.id(), &["UsePreviewColorType"], id)?;
    }
    if !boundary_active
        && !known_inactive_effects
        && database
            .schema()
            .has_column("Layer", "LayerEffectHas1_0_19")
    {
        require_neutral(database, "Layer", layer.id(), &["LayerEffectHas1_0_19"], id)?;
    }
    Ok(())
}

fn calibrated_correction(correction: &Correction) -> bool {
    match correction {
        Correction::GradientMap { stops } => return calibrated_gradient_stops(stops),
        Correction::GradientMapWithMixing {
            stops,
            mixing_mode: 1,
            brightness_correction,
        } => return calibrated_perceptual_stops(stops, *brightness_correction),
        Correction::GradientMapWithMixing {
            stops,
            mixing_mode: 0 | 2 | 3,
            brightness_correction: 0..=4,
        } => return calibrated_gradient_stops(stops),
        Correction::ColorBalance {
            keep_luminosity,
            shadows,
            midtones,
            highlights,
        } => {
            return matches!(keep_luminosity, 0 | 1)
                && [shadows, midtones, highlights].into_iter().all(|range| {
                    balance_axes(*range)
                        .into_iter()
                        .all(|axis| (-100.0..=100.0).contains(&axis))
                });
        }
        Correction::Levels { channels } => {
            return channels.iter().all(|level| {
                level.input_left_raw() < level.input_mid_raw()
                    && level.input_mid_raw() < level.input_right_raw()
            });
        }
        Correction::ToneCurve { channels } => {
            return channels.iter().all(|curve| {
                let points = curve.points();
                (2..=32).contains(&points.len())
                    && points[1..points.len() - 1]
                        .windows(2)
                        .all(|pair| pair[0].input_raw() <= pair[1].input_raw())
            });
        }
        _ => {}
    }
    matches!(
        correction,
        Correction::BrightnessContrast {
            brightness: -100..=100,
            contrast: -100..=100,
        } | Correction::HueSaturationLuminosity {
            hue: -180..=180,
            saturation: -100..=100,
            luminosity: -100..=100,
        } | Correction::ReverseGradient
            | Correction::Posterization { levels: 2..=20 }
            | Correction::Threshold { level: 0..=255 }
    )
}

struct LevelTransform {
    input_left: f64,
    input_span: f64,
    gamma: f64,
    output_left: f64,
    output_span: f64,
}

impl LevelTransform {
    fn new(level: CorrectionLevel) -> Self {
        Self::from_words([
            level.input_left_raw(),
            level.input_mid_raw(),
            level.input_right_raw(),
            level.output_left_raw(),
            level.output_right_raw(),
        ])
    }

    fn from_words(words: [u16; 5]) -> Self {
        let [left, mid, right, output_left, output_right] = words.map(f64::from);
        Self {
            input_left: left,
            input_span: right - left,
            gamma: ((0.5_f64.ln() / ((mid - left) / (right - left)).ln()) * 1000.0)
                .round()
                .clamp(100.0, 10_000.0)
                / 1000.0,
            output_left,
            output_span: output_right - output_left,
        }
    }

    fn apply(&self, value: f64) -> f64 {
        self.output_left
            + self.output_span
                * ((value - self.input_left) / self.input_span)
                    .clamp(0.0, 1.0)
                    .powf(self.gamma)
    }
}

struct CurvePolyline {
    points: Vec<[f64; 2]>,
}

impl CurvePolyline {
    fn new(curve: &CorrectionCurve) -> Self {
        let mut points: Vec<_> = curve
            .points()
            .iter()
            .map(|point| [f64::from(point.input_raw()), f64::from(point.output_raw())])
            .collect();
        // Native evaluation fixes the horizontal endpoints; saved endpoint
        // input words are retained by the parser but do not change the curve.
        points[0][0] = 0.0;
        points.last_mut().unwrap()[0] = 65_535.0;
        let mut curve = Self::from_points(&points);
        // Tone-curve samples retain integer output words before the
        // horizontal lookup. Gradient controls use their own real-valued
        // coordinates through `from_points` instead.
        for point in &mut curve.points {
            point[1] = point[1].floor();
        }
        curve
    }

    fn from_points(points: &[[f64; 2]]) -> Self {
        // The native quadratic B-spline is sampled before lookup. Excluding
        // the last parameter is observable when a nearly vertical master
        // curve follows another channel curve at its white endpoint.
        Self {
            points: (0..2048)
                .map(|index| quadratic_spline(points, f64::from(index) / 2048.0))
                .collect(),
        }
    }

    fn apply(&self, value: f64) -> f64 {
        let right = self.points.partition_point(|point| point[0] <= value);
        if right == 0 {
            return self.points[0][1];
        }
        if right == self.points.len() {
            return self.points[right - 1][1];
        }
        let [left_x, left_y] = self.points[right - 1];
        let [right_x, right_y] = self.points[right];
        let fraction = (value - left_x) / (right_x - left_x);
        left_y + (right_y - left_y) * fraction
    }
}

fn quadratic_spline(points: &[[f64; 2]], parameter: f64) -> [f64; 2] {
    if points.len() == 2 {
        return std::array::from_fn(|channel| {
            points[0][channel] * (1.0 - parameter) + points[1][channel] * parameter
        });
    }
    let segments = points.len() - 2;
    let parameter = parameter * segments as f64;
    let span = (parameter.floor() as usize + 2).min(points.len() - 1);
    let knot = |index: usize| index.saturating_sub(2).min(segments) as f64;
    let mut values = [points[span - 2], points[span - 1], points[span]];
    for level in 1..=2 {
        for index in (level..=2).rev() {
            let left = span - 2 + index;
            let fraction = (parameter - knot(left)) / (knot(left + 3 - level) - knot(left));
            values[index] = std::array::from_fn(|channel| {
                values[index - 1][channel] * (1.0 - fraction) + values[index][channel] * fraction
            });
        }
    }
    values[2]
}

fn correction_tables(correction: &Correction) -> Result<Option<[[u8; 256]; 3]>> {
    if !matches!(
        correction,
        Correction::Levels { .. } | Correction::ToneCurve { .. } | Correction::ColorBalance { .. }
    ) {
        return Ok(None);
    }
    if !calibrated_correction(correction) {
        return unsupported(None, "level/curve control state is not calibrated");
    }
    let mut tables = [[0; 256]; 3];
    match correction {
        Correction::ColorBalance {
            keep_luminosity,
            shadows,
            midtones,
            highlights,
        } => {
            tables = color_balance_tables(
                *keep_luminosity == 1,
                balance_axes(*shadows),
                balance_axes(*midtones),
                balance_axes(*highlights),
            )?;
        }
        Correction::Levels { channels } => {
            let transforms: [_; 4] =
                std::array::from_fn(|index| LevelTransform::new(channels[index]));
            for channel in 0..3 {
                for (value, output) in tables[channel].iter_mut().enumerate() {
                    let intermediate = transforms[channel + 1].apply(value as f64 * 257.0);
                    *output = (transforms[0].apply(intermediate) / 256.0).clamp(0.0, 255.0) as u8;
                }
            }
        }
        Correction::ToneCurve { channels } => {
            let transforms: [_; 4] =
                std::array::from_fn(|index| CurvePolyline::new(&channels[index]));
            for channel in 0..3 {
                for (value, output) in tables[channel].iter_mut().enumerate() {
                    let intermediate = transforms[channel + 1].apply(value as f64 * 257.0);
                    *output = (transforms[0].apply(intermediate) / 256.0).clamp(0.0, 255.0) as u8;
                }
            }
        }
        _ => unreachable!(),
    }
    Ok(Some(tables))
}

fn balance_axes(range: ColorBalanceAdjustment) -> [f64; 3] {
    [range.cyan(), range.magenta(), range.yellow()].map(f64::from)
}

fn color_balance_tables(
    keep_luminosity: bool,
    shadows: [f64; 3],
    midtones: [f64; 3],
    highlights: [f64; 3],
) -> Result<[[u8; 256]; 3]> {
    let mut tables = [[0; 256]; 3];
    let shadow_maximum = shadows.into_iter().fold(f64::NEG_INFINITY, f64::max);
    let highlight_minimum = highlights.into_iter().fold(f64::INFINITY, f64::min);
    let midtone_sum: f64 = midtones.iter().sum();
    for channel in 0..3 {
        let (left, right, midpoint) = if keep_luminosity {
            // The native "keep luminosity" switch normalizes the
            // parameter ranges before building channel curves. It does
            // not replace each output pixel's luminance.
            (
                (shadow_maximum - shadows[channel]) * 255.0,
                65_535.0 - (highlights[channel] - highlight_minimum) * 255.0,
                1.125 * midtones[channel] - 0.375 * midtone_sum,
            )
        } else {
            let shadow = shadows[channel];
            let highlight = highlights[channel];
            (
                (-shadow).max(0.0) * 244.8,
                65_535.0 - highlight.max(0.0) * 244.8,
                midtones[channel]
                    + shadow * if shadow < 0.0 { 0.6 } else { 0.4 }
                    + highlight * if highlight > 0.0 { 0.6 } else { 0.4 },
            )
        };
        // Native crossed/coincident endpoints retain the right endpoint and
        // reduce the span to one word, producing an increasing threshold.
        let left = left.min(right - 1.0);
        let gamma = 0.5_f64.ln() / (0.5 - midpoint / 500.0).ln();
        // Native keep-luminosity sweeps expose a small exponent bias. This
        // finite-range approximation also resolves sensitive blend contexts;
        // retain the identity exponent for endpoint-only linear curves.
        let gamma = if keep_luminosity && midpoint != 0.0 {
            gamma * 0.99988
        } else {
            gamma
        };
        for (value, output) in tables[channel].iter_mut().enumerate() {
            let input = ((value as f64 * 257.0 - left) / (right - left)).clamp(0.0, 1.0);
            *output = (65_535.0 * input.powf(gamma) / 256.0).clamp(0.0, 255.0) as u8;
        }
    }
    Ok(tables)
}

fn correction_color(correction: &Correction, color: [u8; 3]) -> Result<[u8; 3]> {
    match correction {
        Correction::HueSaturationLuminosity {
            hue: -180..=180,
            saturation: -100..=100,
            luminosity: -100..=100,
        } => {
            let Correction::HueSaturationLuminosity {
                hue,
                saturation,
                luminosity,
            } = correction
            else {
                unreachable!()
            };
            Ok(hue_saturation_luminosity(
                color,
                *hue,
                *saturation,
                *luminosity,
            ))
        }
        Correction::BrightnessContrast {
            brightness: -100..=100,
            contrast: -100..=100,
        } => {
            let Correction::BrightnessContrast {
                brightness,
                contrast,
            } = correction
            else {
                unreachable!()
            };
            Ok(color.map(|value| brightness_contrast(value, *brightness, *contrast)))
        }
        // Native RGB/alpha ramps retain alpha and invert each straight RGB byte.
        Correction::ReverseGradient => Ok(color.map(|value| 255 - value)),
        Correction::Posterization { levels: 2..=20 } => {
            let Correction::Posterization { levels } = correction else {
                unreachable!()
            };
            let levels = *levels as u32;
            Ok(color.map(|value| {
                // CSP expands the input byte to a 16-bit word before selecting
                // a band. Selecting on the original byte moves boundaries for
                // e.g. six levels. Output words are truncated back to bytes.
                let band = (u32::from(value) * 257 * levels / 65_536).min(levels - 1);
                (band * 65_535 / (levels - 1) / 256) as u8
            }))
        }
        Correction::Threshold { level: 0..=255 } => {
            let Correction::Threshold { level } = correction else {
                unreachable!()
            };
            // Native threshold sweeps distinguish this precision from both
            // rounded 0.299/0.587/0.114 and the blend modes' luminance. Keep the
            // fractional part until the final comparison/truncation.
            let luminance = (298_912 * u32::from(color[0])
                + 586_611 * u32::from(color[1])
                + 114_478 * u32::from(color[2]))
                / 1_000_000;
            Ok([if luminance >= *level as u32 { 255 } else { 0 }; 3])
        }
        _ => unsupported(None, "correction color calculation is not calibrated"),
    }
}

fn hue_saturation_luminosity(
    color: [u8; 3],
    hue: i32,
    saturation: i32,
    luminosity: i32,
) -> [u8; 3] {
    if hue == 0 && saturation == 0 && luminosity == 0 {
        return color;
    }
    let [red, green, blue] = color.map(f64::from);
    let negative_compound = luminosity < 0 && saturation > 0;
    let maximum = red.max(green).max(blue);
    let minimum = red.min(green).min(blue);
    let difference = maximum - minimum;
    let mut value = maximum;
    let mut amount = if maximum == 0.0 {
        0.0
    } else {
        difference / maximum
    };
    let original_hue = if difference == 0.0 {
        0.0
    } else if maximum == red {
        ((green - blue) / difference).rem_euclid(6.0)
    } else if maximum == green {
        (blue - red) / difference + 2.0
    } else {
        (red - green) / difference + 4.0
    };

    // Native compound probes put luminosity before saturation. Coefficients
    // are rounded to single precision, then used with double-precision pixel
    // values. Both that precision boundary and the complementary expression
    // below are observable at integer floor/ceiling boundaries.
    if luminosity < 0 {
        let factor = f64::from((100 + luminosity) as f32 / 100.0);
        value = (value * factor).ceil();
    } else if luminosity > 0 {
        let factor = f64::from((100 - luminosity) as f32 / 100.0);
        value = (255.0 - (255.0 - value) * factor).floor();
        amount *= factor;
    }

    if saturation > 0 && amount > 0.0 && value > 0.0 {
        let minimum = if luminosity == 0 {
            minimum
        } else {
            value * (1.0 - amount)
        };
        let mut strength = f64::from(saturation) / 100.0;
        if minimum > 0.0 {
            strength = strength.min((255.0 - value) / minimum);
        }
        let expanded_value = value + minimum * strength;
        let expanded_amount = amount + (1.0 - amount) * strength;
        if negative_compound {
            // The negative-luminosity compound probes retain finer saturation
            // precision than the other branches. This word-scale approximation
            // also preserves the measured value boundary before truncation.
            value = (expanded_value
                * if minimum > 0.0 {
                    65535.0 / 65536.0
                } else {
                    1.0
                })
            .floor();
            amount = (expanded_amount * 65535.0).floor() / 65535.0;
        } else {
            value = expanded_value.floor();
            amount = (expanded_amount * 256.0).ceil() / 256.0;
        }
        amount = amount.clamp(0.0, 1.0);
    } else if saturation < 0 {
        let factor = f64::from(100 + saturation) / 100.0;
        value = (value - value * amount * (1.0 - factor) / 2.0).ceil();
        amount *= factor;
    }

    let mut hue = (original_hue + f64::from(hue) / 60.0).rem_euclid(6.0);
    // Remainder of a tiny negative value can round to exactly 6.0.
    if hue >= 6.0 {
        hue = 0.0;
    }
    let fraction = hue - hue.floor();
    let chroma = value * amount;
    let low = value - chroma;
    let rise = low + chroma * fraction;
    let fall = value - chroma * fraction;
    let color = match hue as u32 {
        0 => [value, rise, low],
        1 => [fall, value, low],
        2 => [low, value, rise],
        3 => [low, fall, value],
        4 => [rise, low, value],
        _ => [value, low, fall],
    };
    // Finite native compound matrices place the byte boundary one fractional
    // word above truncation; keep this correction local to that measured branch.
    let byte_bias = if negative_compound { 1.0 / 256.0 } else { 0.0 };
    color.map(|component| (component + byte_bias).clamp(0.0, 255.0) as u8)
}

fn brightness_contrast(value: u8, brightness: i32, contrast: i32) -> u8 {
    // Native eight-bit parameter sweeps: expanded input words, signed offset,
    // and asymmetric contrast. Positive contrast scales the brightness offset;
    // negative contrast applies brightness after compression. Integer arithmetic
    // retains the measured quantization at byte boundaries.
    let input = 514 * i64::from(value) - 65_535;
    let offset = 516 * i64::from(brightness);
    if contrast == 100 {
        return if input + offset >= 0 { 255 } else { 0 };
    }
    if contrast == -100 && brightness == 0 {
        return if value < 128 { 127 } else { 128 };
    }
    let (numerator, denominator) = if contrast > 0 {
        let remaining = i64::from(100 - contrast);
        ((input + offset) * 100 + 65_536 * remaining, 512 * remaining)
    } else {
        (
            input * i64::from(100 + contrast) + offset * 100 + 6_553_600,
            51_200,
        )
    };
    (numerator.max(0) / denominator).min(255) as u8
}

fn paper_color(database: &Database, layer: &Layer) -> Result<[u8; 4]> {
    let id = Some(layer.id());
    if layer.opacity() != 256
        || layer.blend_mode().raw() != 0
        || layer.is_clipped()
        || layer.visibility_flags() & 2 != 0
    {
        return unsupported(
            id,
            "paper blend/opacity/mask/clipping state is not calibrated",
        );
    }
    for column in [
        "DrawColorMainRed",
        "DrawColorMainGreen",
        "DrawColorMainBlue",
        "DrawColorEnable",
        "SpecialRenderType",
        "MonochromeFillInfo",
    ] {
        if !database.schema().has_column("Layer", column) {
            return unsupported(id, format!("unknown paper state: {column} is absent"));
        }
    }
    let (red, green, blue, enabled, special, fill, x, y):
        (i64, i64, i64, i64, i64, Vec<u8>, i64, i64) = database.connection().query_row(
            "SELECT DrawColorMainRed, DrawColorMainGreen, DrawColorMainBlue, DrawColorEnable, SpecialRenderType, MonochromeFillInfo, LayerOffsetX, LayerOffsetY FROM Layer WHERE MainId = ?1",
            [layer.id()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?, row.get(7)?)),
        )?;
    if enabled != 1 || special != 20 || (x, y) != (0, 0) {
        return unsupported(id, "paper fill kind/placement is not calibrated");
    }
    if !plain_paper_fill(&fill) {
        return unsupported(id, "unknown paper monochrome-fill settings");
    }
    let mut color = [0, 0, 0, 255];
    for (channel, value) in [red, green, blue].into_iter().enumerate() {
        let value = u32::try_from(value).map_err(|_| Error::UnsupportedRender {
            layer_id: id,
            reason: "paper color is outside the unsigned channel range".to_owned(),
        })?;
        if value % 0x0101_0101 != 0 {
            return unsupported(id, "paper color is not calibrated byte-replicated RGB");
        }
        color[channel] = (value / 0x0101_0101) as u8;
    }
    Ok(color)
}

fn plain_paper_fill(data: &[u8]) -> bool {
    // Tagged settings record: byte length, version, UTF-16BE tag length/tag,
    // then four scalar settings. Reject additional/unknown fields.
    if data.len() != 62 {
        return false;
    }
    let scalar = |offset| u32::from_be_bytes(data[offset..offset + 4].try_into().unwrap());
    if scalar(0) != 62 || scalar(4) != 1 || scalar(8) != 17 {
        return false;
    }
    let tag: Vec<u16> = data[12..46]
        .chunks_exact(2)
        .map(|bytes| u16::from_be_bytes([bytes[0], bytes[1]]))
        .collect();
    String::from_utf16(&tag).is_ok_and(|tag| tag == "MonochromeSetting")
        && [scalar(46), scalar(50), scalar(54), scalar(58)] == [0, 0, 0, 1]
}

#[allow(clippy::too_many_arguments)]
fn place_normal(
    target: &mut [u8],
    dimensions: (u32, u32),
    image: &RasterImage,
    offset: (i64, i64),
    opacity: u32,
    mask: Option<&Mask>,
    mode: i64,
    alpha_lock: bool,
) {
    let left = offset.0.max(0);
    let top = offset.1.max(0);
    let right = offset
        .0
        .saturating_add(i64::from(image.width()))
        .min(i64::from(dimensions.0));
    let bottom = offset
        .1
        .saturating_add(i64::from(image.height()))
        .min(i64::from(dimensions.1));
    for y in top..bottom {
        for x in left..right {
            let source_index = (((y - offset.1) as u64 * u64::from(image.width())
                + (x - offset.0) as u64)
                * 4) as usize;
            let destination_index = ((y as u64 * u64::from(dimensions.0) + x as u64) * 4) as usize;
            let mut source: [u8; 4] = image.pixels()[source_index..source_index + 4]
                .try_into()
                .unwrap();
            source[3] = scaled_alpha(source[3], opacity);
            if let Some(mask) = mask {
                source[3] = (u32::from(source[3]) * u32::from(mask.value(x, y)) / 255) as u8;
            }
            apply_blend(
                mode,
                &mut target[destination_index..destination_index + 4],
                source,
                alpha_lock,
            );
        }
    }
}

fn scaled_alpha(alpha: u8, opacity: u32) -> u8 {
    (u32::from(alpha) * opacity / 256) as u8
}

fn calibrated_mode(mode: i64) -> bool {
    matches!(mode, 0..=26 | 36)
}

fn interpolate_pass_group(before: &mut [u8], after: &[u8], opacity: u32) {
    interpolate_pass_weight(before, after, f64::from(opacity) / 256.0);
}

fn interpolate_pass_weight(before: &mut [u8], after: &[u8], opacity: f64) {
    let alpha =
        (f64::from(before[3]) * (1.0 - opacity) + f64::from(after[3]) * opacity).round() as u32;
    if before[3] == 0 && alpha != 0 {
        before[..3].copy_from_slice(&after[..3]);
    } else if alpha != 0 {
        // The RGB interpolation uses rounded output alpha, and complementary
        // weights summing to one. Independently normalizing premultiplied
        // before/after colors loses the observed low-alpha rounding.
        let weight = (f64::from(after[3]) * opacity * 32768.0 / f64::from(alpha)).floor() as i64;
        for channel in 0..3 {
            let d = i64::from(before[channel]);
            let s = i64::from(after[channel]);
            let value = (d * 32768 + (s - d) * weight + 16384).div_euclid(32768);
            before[channel] = value.clamp(0, 255) as u8;
        }
    }
    before[3] = alpha as u8;
}

fn color_luminance(color: [f64; 3]) -> f64 {
    let color = color.map(|v| (v * 255.0).round() as u32);
    f64::from((19661 * color[0] + 38666 * color[1] + 7209 * color[2] + 32768) / 65536)
}

fn set_saturation(color: [f64; 3], saturation: f64) -> [f64; 3] {
    let color = color.map(|v| (v * 255.0).round());
    let saturation = (saturation * 255.0).round();
    let low = color.into_iter().fold(f64::INFINITY, f64::min);
    let high = color.into_iter().fold(f64::NEG_INFINITY, f64::max);
    if high == low {
        return [0.0; 3];
    }
    color.map(|v| ((v - low) * saturation / (high - low)).round() / 255.0)
}

fn set_luminance(color: [f64; 3], luminance: f64) -> [f64; 3] {
    let delta = luminance - color_luminance(color);
    let mut color = color.map(|v| (v * 255.0).round() + delta);
    let low = color.into_iter().fold(f64::INFINITY, f64::min);
    let high = color.into_iter().fold(f64::NEG_INFINITY, f64::max);
    if low < 0.0 {
        color = color.map(|v| luminance + (v - luminance) * luminance / (luminance - low));
    }
    if high > 255.0 {
        // Add the integer half-denominator before signed division toward zero.
        // Keeping a fractional half changes negative differences when the
        // denominator is odd; rounding the final color changes them further.
        color = color.map(|v| {
            let numerator = (v - luminance) as i64 * (255.0 - luminance) as i64;
            let denominator = (high - luminance) as i64;
            luminance + ((numerator + denominator / 2) / denominator) as f64
        });
    }
    color.map(|v| v.clamp(0.0, 255.0) / 255.0)
}

fn luminance8(color: [f64; 3]) -> u32 {
    color_luminance(color) as u32
}

fn dodge(base: f64, source: f64) -> f64 {
    if base <= 0.0 {
        0.0
    } else if source >= 1.0 {
        1.0
    } else {
        (base / (1.0 - source)).min(1.0)
    }
}

fn pure_blend(mode: i64, base: [f64; 3], source: [f64; 3]) -> [f64; 3] {
    if matches!(mode, 23..=26) {
        let saturation = |color: [f64; 3]| {
            color.into_iter().fold(f64::NEG_INFINITY, f64::max)
                - color.into_iter().fold(f64::INFINITY, f64::min)
        };
        let color = match mode {
            23 => set_luminance(
                set_saturation(source, saturation(base)),
                color_luminance(base),
            ),
            24 => set_luminance(
                set_saturation(base, saturation(source)),
                color_luminance(base),
            ),
            25 => set_luminance(source, color_luminance(base)),
            26 => set_luminance(base, color_luminance(source)),
            _ => unreachable!(),
        };
        // Nonseparable modes quantize both the blend color and its first
        // interpolation before applying the backdrop-alpha interpolation.
        return color.map(|v| (v * 255.0).round() / 255.0);
    }
    if matches!(mode, 6 | 13) {
        let take_source = if mode == 6 {
            luminance8(source) <= luminance8(base)
        } else {
            luminance8(source) >= luminance8(base)
        };
        return if take_source { source } else { base };
    }
    let mut out = [0.0; 3];
    for channel in 0..3 {
        let d = base[channel];
        let s = source[channel];
        let value = match mode {
            1 => d.min(s),
            2 => d * s,
            3 => {
                let d8 = (d * 255.0).round() as u32;
                let s8 = (s * 255.0).round() as u32;
                // Truncate the burn quotient before taking its complement.
                let color = if d8 == 255 {
                    255
                } else {
                    ((255 - d8) * 255)
                        .checked_div(s8)
                        .map_or(0, |quotient| 255 - quotient.min(255))
                };
                f64::from(color) / 255.0
            }
            4 => d + s - 1.0,
            5 => d - s,
            7 => d.max(s),
            8 => d + s - d * s,
            9 => {
                let d8 = (d * 255.0).round() as u32;
                let s8 = (s * 255.0).round() as u32;
                let color = if d8 == 0 {
                    0
                } else if s8 == 255 {
                    255
                } else {
                    (d8 * 255 / (255 - s8)).min(255)
                };
                f64::from(color) / 255.0
            }
            10 => dodge(d, s),
            11 | 12 => d + s,
            14 => {
                let d8 = (d * 255.0).round() as u32;
                let s8 = (s * 255.0).round() as u32;
                // Overlay uses the measured hard-light byte stages, with
                // the backdrop selecting the branch instead of the source.
                let color = if d8 <= 127 {
                    (2 * d8 * s8 + 127) / 255
                } else {
                    2 * (d8 + s8 - (d8 * s8 + 127) / 255) - 255
                };
                f64::from(color) / 255.0
            }
            15 => {
                let curve = if d <= 0.25 {
                    ((16.0 * d - 12.0) * d + 4.0) * d
                } else {
                    d.sqrt()
                };
                if s <= 0.5 {
                    d - (1.0 - 2.0 * s) * d * (1.0 - d)
                } else {
                    d + (2.0 * s - 1.0) * (curve - d)
                }
            }
            16 => {
                let d8 = (d * 255.0).round() as u32;
                let s8 = (s * 255.0).round() as u32;
                let color = if s8 <= 127 {
                    (2 * d8 * s8 + 127) / 255
                } else {
                    // The bright branch rounds the product before doubling
                    // the screen result. Rounding only its final value loses
                    // the measured odd/even color boundary.
                    2 * (d8 + s8 - (d8 * s8 + 127) / 255) - 255
                };
                f64::from(color) / 255.0
            }
            17 => {
                // Vivid light quantizes its pure color to a byte before
                // either alpha interpolation. Integer ratios preserve exact
                // half ties that binary floating-point division can lose.
                let d8 = (d * 255.0).round() as u32;
                let s8 = (s * 255.0).round() as u32;
                let color = if s8 == 0 {
                    0
                } else if s8 <= 127 {
                    let denominator = 2 * s8;
                    let numerator = (denominator * 255).saturating_sub((255 - d8) * 255);
                    (numerator + denominator / 2) / denominator
                } else if s8 == 255 {
                    255
                } else {
                    let denominator = 2 * (255 - s8);
                    ((d8 * 255 + denominator / 2) / denominator).min(255)
                };
                f64::from(color) / 255.0
            }
            18 => d + 2.0 * s - 1.0,
            19 => {
                if s <= 0.5 {
                    d.min(2.0 * s)
                } else {
                    d.max(2.0 * s - 1.0)
                }
            }
            20 => {
                let d8 = (d * 255.0).round() as u32;
                let s8 = (s * 255.0).round() as u32;
                // Measured boundary is asymmetric: (128,127)->255 but
                // (127,128)->0; preserve CSP's backdrop conversion to 0..256.
                f64::from(u8::from(d8 + s8 + (d8 >> 7) >= 256))
            }
            21 => (d - s).abs(),
            22 => d + s - 2.0 * d * s,
            36 => {
                if d == 0.0 {
                    0.0
                } else if s == 0.0 {
                    1.0
                } else {
                    d / s
                }
            }
            _ => unreachable!("mode was checked before pixel traversal"),
        };
        out[channel] = value.clamp(0.0, 1.0);
        if matches!(mode, 8 | 15) {
            out[channel] = (out[channel] * 255.0).round() / 255.0;
        }
    }
    out
}

fn apply_blend(mode: i64, destination: &mut [u8], source: [u8; 4], alpha_lock: bool) {
    let alpha = destination[3];
    if alpha_lock {
        if alpha == 0 {
            return;
        }
        destination[3] = 255;
    }
    blend_over(mode, destination, source);
    if alpha_lock {
        destination[3] = alpha;
    }
}

fn blend_over(mode: i64, destination: &mut [u8], source: [u8; 4]) {
    if mode == 0 {
        normal_over(destination, source);
        return;
    }
    let sa = u32::from(source[3]);
    let da = u32::from(destination[3]);
    if sa == 0 {
        return;
    }
    if da == 0 {
        destination.copy_from_slice(&source);
        return;
    }
    let alpha = (sa * 255 + da * (255 - sa) + 127) / 255;
    let p = f64::from(da) / f64::from(alpha);
    let t = f64::from(sa) / f64::from(alpha);
    let base = std::array::from_fn(|channel| f64::from(destination[channel]) / 255.0);
    let source_color = std::array::from_fn(|channel| f64::from(source[channel]) / 255.0);
    let blended = pure_blend(mode, base, source_color);
    for channel in 0..3 {
        let d = base[channel];
        let s = source_color[channel];
        let result = if mode == 2 {
            // Multiply first interpolates the unquantized source-alpha blend
            // with the source using backdrop alpha. Only then is that result
            // rounded to a byte, followed by a truncated Q8 lerp of weight255.
            // Rounding the opaque blend before the backdrop interpolation
            // introduces errors that accumulate in nested groups.
            let d8 = u32::from(destination[channel]);
            let s8 = u32::from(source[channel]);
            let denominator = u64::from(alpha) * 65025;
            let numerator = u64::from(s8) * u64::from(alpha - da) * 65025
                + u64::from(d8) * u64::from(da) * u64::from((255 - sa) * 255 + s8 * sa);
            let intermediate = (numerator + denominator / 2) / denominator;
            ((u64::from(s8) + 255 * intermediate) / 256) as f64 / 255.0
        } else if mode == 10 {
            // Glow dodge quantizes source alpha to Q15 before its color product,
            // truncates the division to a byte, then interpolates with source color.
            let source_alpha_q15 = (sa * 32768 + 127) / 255;
            let weighted_source = (u32::from(source[channel]) * source_alpha_q15 + 16384) / 32768;
            let d8 = u32::from(destination[channel]);
            let glow = if d8 == 0 {
                0
            } else if weighted_source == 255 {
                255
            } else {
                (d8 * 255 / (255 - weighted_source)).min(255)
            };
            (1.0 - p) * s + p * f64::from(glow) / 255.0
        } else if mode == 12 {
            // Glow addition clamps and rounds after applying alpha, before
            // the backdrop-alpha interpolation. Its exact half ties go down.
            let d8 = u32::from(destination[channel]);
            let s8 = u32::from(source[channel]);
            let glow = ((d8 * alpha + s8 * sa + (alpha - 1) / 2) / alpha).min(255);
            (1.0 - p) * s + p * f64::from(glow) / 255.0
        } else if matches!(mode, 3 | 5 | 7 | 8 | 9 | 14..=17 | 21 | 23..=26) {
            let intermediate = ((1.0 - t) * d + t * blended[channel]) * 255.0;
            (1.0 - p) * s + p * intermediate.round() / 255.0
        } else {
            // Two successive interpolations use the rounded normal-over alpha
            // as denominator, including modes with a different output alpha.
            (1.0 - p) * s + p * (1.0 - t) * d + p * t * blended[channel]
        };
        destination[channel] = (result * 255.0).round().clamp(0.0, 255.0) as u8;
    }
    destination[3] = if matches!(mode, 8 | 9 | 10 | 15 | 16) {
        (sa + da).min(255) as u8
    } else {
        alpha as u8
    };
}

fn normal_over_alpha(sa: u32, da: u32) -> u32 {
    // CSP quantizes the inverse source alpha to 0..32767 before truncating
    // the remaining backdrop alpha. A direct /255 product differs at exact
    // divisibility boundaries, and those one-byte errors accumulate in groups.
    // Opaque backdrops retain their opaque alpha rather than taking that path.
    let inverse_alpha = ((255 - sa) * 32767 + 127) / 255;
    let remaining = if da == 255 {
        255 - sa
    } else {
        da * inverse_alpha / 32767
    };
    remaining + sa
}

fn normal_over(destination: &mut [u8], source: [u8; 4]) {
    let sa = u32::from(source[3]);
    let da = u32::from(destination[3]);
    if sa == 0 {
        return;
    }
    if da == 0 || sa == 255 {
        destination.copy_from_slice(&source);
        return;
    }
    let alpha = normal_over_alpha(sa, da);
    // Color quantizes source alpha first, then truncates the division by
    // output alpha to a Q15 weight. Fusing these divisions loses ties,
    // including the measured low-alpha wrap.
    let source_alpha_q15 = (sa * 32768 + 127) / 255;
    let weight = i64::from(source_alpha_q15 * 255 / alpha);
    for channel in 0..3 {
        let d = i64::from(destination[channel]);
        let s = i64::from(source[channel]);
        destination[channel] = (d * 32768 + (s - d) * weight + 16384).div_euclid(32768) as u8;
    }
    destination[3] = alpha as u8;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_rgb_accepts_known_proof_preview_switches_but_not_future_states() {
        let connection = rusqlite::Connection::open_in_memory().unwrap();
        connection.execute_batch("CREATE TABLE Canvas(MainId INTEGER, CanvasDoSimulateColor, CanvasSimulateSrcProfile BLOB, CanvasSimulateDstProfile BLOB); INSERT INTO Canvas(MainId,CanvasDoSimulateColor) VALUES(1,NULL),(2,0),(3,1),(4,2),(5,-1),(6,'1'),(7,1.0),(8,X'01'),(9,1),(10,1),(11,1)").unwrap();
        let mut source = [0_u8; 128];
        source[16..20].copy_from_slice(b"RGB ");
        source[36..40].copy_from_slice(b"acsp");
        let mut destination = source;
        destination[16..20].copy_from_slice(b"CMYK");
        connection
            .execute(
                "UPDATE Canvas SET CanvasSimulateSrcProfile=?1, CanvasSimulateDstProfile=?2 WHERE MainId=3",
                params![source.as_slice(), destination.as_slice()],
            )
            .unwrap();
        // Separate RGB destination and unsupported Lab header controls. No
        // profile data or pixel arrays from the native corpus are embedded.
        connection.execute("UPDATE Canvas SET CanvasSimulateSrcProfile=?1,CanvasSimulateDstProfile=?1 WHERE MainId=10", [source.as_slice()]).unwrap();
        destination[16..20].copy_from_slice(b"Lab ");
        connection.execute("UPDATE Canvas SET CanvasSimulateSrcProfile=?1,CanvasSimulateDstProfile=?2 WHERE MainId=11", params![source.as_slice(),destination.as_slice()]).unwrap();
        let database = Database::from_connection(connection).unwrap();
        for id in [1, 2, 3, 10] {
            validate_proof_preview(&database, id, Limits::default()).unwrap();
        }
        for id in (4..=9).chain([11]) {
            assert!(matches!(
                validate_proof_preview(&database, id, Limits::default()),
                Err(Error::UnsupportedRender { .. })
            ));
        }
        assert!(matches!(
            validate_proof_preview(
                &database,
                3,
                Limits::default().with_max_color_settings_bytes(255)
            ),
            Err(Error::LimitExceeded { .. })
        ));
        let connection = rusqlite::Connection::open_in_memory().unwrap();
        connection
            .execute_batch("CREATE TABLE Canvas(MainId INTEGER); INSERT INTO Canvas VALUES(1)")
            .unwrap();
        let database = Database::from_connection(connection).unwrap();
        assert!(matches!(
            validate_proof_preview(&database, 1, Limits::default()),
            Err(Error::UnsupportedRender { reason, .. }) if reason.contains("is absent")
        ));
    }

    #[test]
    fn raw_rgb_proof_adjustment_requires_profiles_bounded_layout_and_canonical_switch() {
        let connection = rusqlite::Connection::open_in_memory().unwrap();
        connection.execute_batch("CREATE TABLE Canvas(MainId INTEGER, CanvasUseColorAdjustment, CanvasSimulateSrcProfile BLOB, CanvasSimulateDstProfile BLOB, CanvasColorAdjustmentToneCurve BLOB, CanvasColorAdjustmentLevel BLOB); INSERT INTO Canvas(MainId,CanvasUseColorAdjustment) VALUES(1,1),(2,0),(3,NULL),(4,2),(5,-1),(6,'1'),(7,1.0),(8,X'01')").unwrap();
        let mut source = [0_u8; 128];
        source[16..20].copy_from_slice(b"RGB ");
        source[36..40].copy_from_slice(b"acsp");
        let mut destination = source;
        destination[16..20].copy_from_slice(b"CMYK");
        let mut curves = vec![0_u8; 4160];
        for curve in curves.chunks_exact_mut(130) {
            // Anonymous two-point inverse curves, encoded as big-endian u16s.
            curve[..10].copy_from_slice(&[0, 2, 0, 0, 255, 255, 255, 255, 0, 0]);
        }
        let levels = vec![0_u8; 320];
        let database = Database::from_connection(connection).unwrap();
        assert!(matches!(
            validate_raw_rgb_adjustment(&database, 1, Limits::default()),
            Err(Error::UnsupportedRender { .. })
        ));
        database.connection().execute("UPDATE Canvas SET CanvasSimulateSrcProfile=?1,CanvasSimulateDstProfile=?2,CanvasColorAdjustmentToneCurve=?3,CanvasColorAdjustmentLevel=?4 WHERE MainId=1", params![source.as_slice(),destination.as_slice(),curves,levels]).unwrap();
        for id in 1..=3 {
            validate_raw_rgb_adjustment(&database, id, Limits::default()).unwrap();
        }
        for id in 4..=8 {
            assert!(matches!(
                validate_raw_rgb_adjustment(&database, id, Limits::default()),
                Err(Error::UnsupportedRender { .. })
            ));
        }
        assert!(matches!(
            validate_raw_rgb_adjustment(
                &database,
                1,
                Limits::default().with_max_color_settings_bytes(4735)
            ),
            Err(Error::LimitExceeded { value: 4736, .. })
        ));
        database
            .connection()
            .execute(
                "UPDATE Canvas SET CanvasColorAdjustmentToneCurve=zeroblob(4160) WHERE MainId=1",
                [],
            )
            .unwrap();
        assert!(matches!(
            validate_raw_rgb_adjustment(&database, 1, Limits::default()),
            Err(Error::UnsupportedRender { .. })
        ));
    }

    #[test]
    fn inactive_effect_flags_allow_retained_booleans_but_reject_unknown_metadata() {
        let connection = rusqlite::Connection::open_in_memory().unwrap();
        connection.execute_batch("CREATE TABLE Layer(MainId INTEGER, LayerEffectAttached INTEGER, LayerEffectHas1_0_19 INTEGER); INSERT INTO Layer VALUES(1,1,1),(2,0,NULL),(3,99,1),(4,1,99)").unwrap();
        let database = Database::from_connection(connection).unwrap();
        for id in [1, 2] {
            require_inactive_effect_flags(&database, id).unwrap();
        }
        for id in [3, 4] {
            assert!(matches!(
                require_inactive_effect_flags(&database, id),
                Err(Error::UnsupportedRender { .. })
            ));
        }
        let connection = rusqlite::Connection::open_in_memory().unwrap();
        connection
            .execute_batch("CREATE TABLE Layer(MainId INTEGER); INSERT INTO Layer VALUES(1)")
            .unwrap();
        let database = Database::from_connection(connection).unwrap();
        assert!(
            matches!(require_inactive_effect_flags(&database, 1), Err(Error::UnsupportedRender { reason, .. }) if reason.contains("LayerEffectHas1_0_19 is absent"))
        );
    }

    #[test]
    fn normal_calibration_preserves_integer_alpha_and_low_alpha_wrap() {
        // Anonymous calibration: low-alpha ramp, native-CSP reconstruction;
        // raw normal mode, opacity256, no paper/profile/mask/clip, CSP5.1.5.
        let mut destination = [0, 128, 255, 1];
        normal_over(&mut destination, [255, 127, 0, 1]);
        assert_eq!(destination, [0, 127, 255, 1]);
        let mut destination = [0, 0, 0, 1];
        normal_over(&mut destination, [201, 81, 49, 64]);
        assert_eq!(destination, [201, 81, 49, 64]);
        // The source-alpha and weight divisions round at separate stages.
        let mut destination = [72, 122, 12, 58];
        normal_over(&mut destination, [184, 193, 131, 14]);
        assert_eq!(destination, [95, 137, 36, 68]);
    }

    #[test]
    fn normal_inverse_alpha_quantizes_before_multiplication() {
        // Anonymous native constant-color reduction of a nested-group failure;
        // the complete 256x256 alpha plane independently confirms this order.
        let mut destination = [142, 57, 209, 153];
        normal_over(&mut destination, [189, 147, 115, 70]);
        assert_eq!(destination, [160, 92, 172, 180]);
        let mut opaque = [142, 57, 209, 255];
        normal_over(&mut opaque, [189, 147, 115, 70]);
        assert_eq!(opaque[3], 255);
    }

    #[test]
    fn working_budget_counts_nested_buffers_before_allocation() {
        let mut working = WorkingSet {
            current: 0,
            peak: 0,
            limit: 8,
        };
        let canvas = working.canvas(1, 1).unwrap();
        let group = working.canvas(1, 1).unwrap();
        assert!(working.canvas(1, 1).is_err());
        working.release(group.len() as u64);
        working.release(canvas.len() as u64);
        assert_eq!((working.current, working.peak), (0, 8));
    }

    #[test]
    fn nonnormal_calibration_uses_rounded_alpha_and_mode_specific_alpha() {
        // Anonymous boundary atlas, opaque layer opacity256, CSP5.1.5.
        let source = [255, 127, 0, 127];
        let mut darken = [0, 128, 255, 127];
        blend_over(1, &mut darken, source);
        assert_eq!(darken, [85, 127, 57, 191]);
        let mut screen = [0, 128, 255, 127];
        blend_over(8, &mut screen, source);
        assert_eq!(screen, [198, 156, 170, 254]);
        let mut mix = [127, 128, 0, 255];
        blend_over(20, &mut mix, [128, 127, 255, 255]);
        assert_eq!(mix, [0, 255, 0, 255]);
    }

    #[test]
    fn glow_calibration_places_alpha_before_the_mode_clamp() {
        // Anonymous alpha-same and boundary probes; CSP5.1.5, opacity256.
        let mut add = [0, 255, 0, 1];
        blend_over(12, &mut add, [0, 0, 255, 1]);
        assert_eq!(add, [0, 128, 191, 2]);
        let mut dodge = [120, 57, 55, 254];
        blend_over(10, &mut dodge, [248, 100, 153, 128]);
        for (actual, expected) in dodge.into_iter().zip([233_u8, 70, 78, 255]) {
            assert!(actual.abs_diff(expected) <= 1);
        }
    }

    #[test]
    fn burn_dodge_and_overlay_preserve_byte_stages() {
        // Anonymous CSP 5.1.5 EX reductions: partial backdrop, ordinary
        // raster pixels, opacity already reflected in the source alpha.
        // Quantize pure colors and the first interpolation separately.
        let mut burn = [242, 60, 3, 252];
        blend_over(3, &mut burn, [108, 181, 228, 247]);
        assert_eq!(burn, [225, 4, 3, 255]);
        let mut dodge = [52, 216, 179, 248];
        blend_over(9, &mut dodge, [106, 70, 146, 235]);
        assert_eq!(dodge, [85, 248, 247, 255]);
        let mut overlay = [63, 102, 163, 221];
        blend_over(14, &mut overlay, [191, 125, 165, 250]);
        assert_eq!(overlay, [107, 103, 188, 254]);
    }

    #[test]
    fn glow_dodge_quantizes_alpha_before_its_color_product() {
        // Anonymous native arithmetic reductions on RGB8 pixels. Fusing
        // source alpha with the color product moves the division boundary.
        let mut opaque = [61, 238, 204, 255];
        blend_over(10, &mut opaque, [227, 22, 118, 214]);
        assert_eq!(opaque[0], 239);
        let mut partial = [32, 158, 21, 205];
        blend_over(10, &mut partial, [59, 181, 233, 226]);
        assert_eq!(partial[2], 131);
    }

    #[test]
    fn multiply_keeps_the_measured_quantization_stages() {
        // Anonymous opaque color/alpha cube and translucent paired ramps,
        // CSP5.1.5, opacity256, no paper/profile/mask/clip.
        let mut opaque = [128, 128, 255, 255];
        blend_over(2, &mut opaque, [0, 128, 127, 1]);
        assert_eq!(opaque, [126, 128, 253, 255]);
        let mut translucent = [0, 255, 0, 1];
        blend_over(2, &mut translucent, [0, 0, 255, 127]);
        assert_eq!(translucent, [0, 0, 253, 128]);
        // Anonymous arbitrary-alpha reduction: rounding before the
        // backdrop interpolation gave [130,138,116,155] instead.
        let mut arbitrary = [189, 144, 122, 116];
        blend_over(2, &mut arbitrary, [74, 164, 141, 72]);
        assert_eq!(arbitrary, [131, 138, 115, 155]);
    }

    #[test]
    fn nonseparable_calibration_quantizes_luminance_and_both_interpolations() {
        // Anonymous direct-luminance and opaque/partial-alpha paired probes.
        assert_eq!(color_luminance([0.0, 1.0, 1.0]), 178.0);
        assert_eq!(color_luminance([1.0, 0.0, 0.0]), 77.0);
        assert_eq!(
            color_luminance([11.0 / 255.0, 151.0 / 255.0, 201.0 / 255.0]),
            114.0
        );
        // Anonymous opaque hue pair with an upper-gamut correction. Rounding
        // the signed difference produces138, rather than137.
        let hue = pure_blend(23, [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]);
        assert_eq!(hue.map(|v| (v * 255.0).round() as u8), [138, 138, 255]);
        // Anonymous opaque color reduction: numerator -220, denominator63.
        // The integer half31 is added before signed division, giving -3.
        let gamut = pure_blend(25, [211.0 / 255.0; 3], [94.0 / 255.0, 0.0, 26.0 / 255.0]);
        assert_eq!(gamut.map(|v| (v * 255.0).round() as u8), [255, 190, 208]);
        let mut color = [143, 204, 54, 254];
        blend_over(25, &mut color, [185, 52, 61, 254]);
        for (actual, expected) in color.into_iter().zip([255_u8, 132, 140, 255]) {
            assert!(actual.abs_diff(expected) <= 1);
        }
    }

    #[test]
    fn clipping_preserves_base_alpha_before_group_composition() {
        // Anonymous two-/three-layer paired clipping probes, CSP5.1.5.
        let mut base = [0, 128, 255, 127];
        apply_blend(0, &mut base, [255, 127, 0, 127], true);
        assert_eq!(base, [127, 128, 128, 127]);
        let mut absent = [255, 255, 255, 0];
        apply_blend(10, &mut absent, [255, 0, 0, 255], true);
        assert_eq!(absent, [255, 255, 255, 0]);
    }

    #[test]
    fn clipping_defers_base_opacity_until_after_mask_and_siblings() {
        // Anonymous masked-base/linear-burn pair, CSP5.1.5: full base
        // opacity gives alpha24; raw opacity255 gives alpha23 with the
        // same RGB. Standalone opacity-before-mask would give alpha24.
        let mut base = [183, 60, 226, 24];
        apply_blend(4, &mut base, [164, 164, 215, 151], true);
        base[3] = scaled_alpha(base[3], 255);
        for (actual, expected) in base.into_iter().zip([129_u8, 24, 202, 23]) {
            assert!(actual.abs_diff(expected) <= 1);
        }
    }

    #[test]
    fn pass_group_interpolates_with_rounded_alpha_and_complementary_weights() {
        // Anonymous pass-opacity128 and transparent-backdrop probes.
        let mut before = [255, 0, 0, 1];
        interpolate_pass_group(&mut before, &[0, 254, 0, 192], 128);
        assert_eq!(before, [3, 251, 0, 97]);
        let mut absent = [255, 255, 255, 0];
        interpolate_pass_group(&mut absent, &[0, 0, 255, 255], 128);
        assert_eq!(absent, [0, 0, 255, 128]);
        let mut before = [95, 137, 36, 68];
        interpolate_pass_group(&mut before, &[114, 124, 60, 75], 128);
        assert_eq!(before, [105, 130, 48, 72]);
    }

    #[test]
    fn pass_folder_mask_uses_its_measured_256_scale() {
        // Anonymous masked-pass alpha atlas: group opacity128, mask254,
        // before alpha1, full-after alpha255. A /255 mask changes alpha and
        // amplifies the RGB difference beyond the permitted tolerance.
        let mut before = [0, 255, 0, 1];
        interpolate_pass_weight(&mut before, &[0, 0, 255, 255], 0.5 * 254.0 / 256.0);
        assert_eq!(before, [0, 1, 254, 127]);
        let mut empty = [255, 255, 255, 0];
        interpolate_pass_weight(&mut empty, &[0, 0, 255, 255], 0.5 / 256.0);
        assert_eq!(empty[3], 0);
    }
    #[test]
    fn correction_inversion_uses_byte_strength_without_changing_alpha() {
        // Native CSP5.1.5 inversion, opacity128, white enabled mask, alpha1.
        // Half-strength floating interpolation would emit128 for black;
        // the measured strength is127/255, with unchanged alpha.
        for (input, expected) in [(0, 127), (255, 128)] {
            let mut pixel = [input, input, input, 1];
            let color = correction_color(&Correction::ReverseGradient, [input; 3]).unwrap();
            apply_blend(
                0,
                &mut pixel,
                [color[0], color[1], color[2], scaled_alpha(255, 128)],
                true,
            );
            assert_eq!(pixel, [expected, expected, expected, 1]);
        }
    }

    #[test]
    fn correction_posterization_and_threshold_keep_native_boundaries() {
        // Native CSP5.1.5 scalar/color ramps, full opacity, white mask.
        let poster = Correction::Posterization { levels: 4 };
        assert_eq!(correction_color(&poster, [63; 3]).unwrap(), [0; 3]);
        assert_eq!(correction_color(&poster, [64; 3]).unwrap(), [85; 3]);
        let threshold = Correction::Threshold { level: 127 };
        assert_eq!(correction_color(&threshold, [127; 3]).unwrap(), [255; 3]);
        assert_eq!(correction_color(&threshold, [0, 216, 0]).unwrap(), [0; 3]);
        assert_eq!(
            correction_color(&Correction::Posterization { levels: 6 }, [213; 3]).unwrap(),
            [255; 3]
        );
        assert_eq!(
            correction_color(&Correction::Posterization { levels: 3 }, [86; 3]).unwrap(),
            [127; 3]
        );
        assert_eq!(
            correction_color(&Correction::Threshold { level: 55 }, [184, 0, 0]).unwrap(),
            [0; 3]
        );
        assert_eq!(
            correction_color(&Correction::Threshold { level: 4 }, [0, 0, 35]).unwrap(),
            [255; 3]
        );
    }

    #[test]
    fn correction_brightness_contrast_respects_signed_order_and_endpoints() {
        // Independent native scalar pilots and parameter sweep boundaries.
        assert_eq!(brightness_contrast(215, 20, 0), 235);
        assert_eq!(brightness_contrast(216, 20, 0), 237);
        assert_eq!(brightness_contrast(127, 0, -100), 127);
        assert_eq!(brightness_contrast(128, 0, -100), 128);
        assert_eq!(brightness_contrast(0, -100, -100), 27);
        assert_eq!(brightness_contrast(255, 100, -100), 228);
        assert_eq!(brightness_contrast(27, 100, 100), 0);
        assert_eq!(brightness_contrast(28, 100, 100), 255);
        assert_eq!(brightness_contrast(127, 20, -35), 147);
        assert!(brightness_contrast(127, 20, 35).abs_diff(158) <= 1);
    }

    #[test]
    fn correction_color_balance_normalizes_controls_before_building_curves() {
        // Independent native midpoint pilots: keep-luminosity changes each
        // channel's curve, including pixels whose other channels are zero.
        let midtones = [20.0, 0.0, 0.0];
        let free = color_balance_tables(false, [0.0; 3], midtones, [0.0; 3]).unwrap();
        let keep = color_balance_tables(true, [0.0; 3], midtones, [0.0; 3]).unwrap();
        for (value, expected_free, expected_keep) in [
            (64, [74_u8, 64, 64], [71_u8, 60, 60]),
            (128, [138, 128, 128], [135, 124, 124]),
            (192, [198, 192, 192], [197, 190, 190]),
        ] {
            for channel in 0..3 {
                assert!(free[channel][value].abs_diff(expected_free[channel]) <= 1);
                assert!(keep[channel][value].abs_diff(expected_keep[channel]) <= 1);
            }
        }
        // Native byte boundaries that nonlinear blend modes amplify.
        assert_eq!([keep[0][15], keep[0][127]], [19, 135]);
        assert_eq!([keep[1][147], keep[2][147]], [144, 144]);
        let shadows = color_balance_tables(true, [-100.0, 0.0, 0.0], [0.0; 3], [0.0; 3]).unwrap();
        assert!(shadows[0][128].abs_diff(47) <= 1);
        assert_eq!([shadows[1][128], shadows[2][128]], [128, 128]);
        for shadow_maximum in [27.0, 28.0, 29.0] {
            let crossing = color_balance_tables(
                true,
                [-100.0, shadow_maximum, 27.0],
                [0.0; 3],
                [100.0, -30.0, -30.0],
            )
            .unwrap();
            assert_eq!([crossing[0][126], crossing[0][127]], [0, 255]);
        }
    }

    #[test]
    fn correction_levels_clamp_gamma_and_apply_channel_before_master() {
        // Native level controls retain 16-bit words, including extreme midpoint
        // positions. Their exponents stop at 0.1 and 10 rather than infinity.
        let shadows = LevelTransform::from_words([0, 1, 65_535, 0, 65_535]);
        assert_eq!((shadows.apply(257.0) / 256.0) as u8, 147);
        let highlights = LevelTransform::from_words([0, 65_534, 65_535, 0, 65_535]);
        assert_eq!((highlights.apply(224.0 * 257.0) / 256.0) as u8, 70);
        let master = LevelTransform::from_words([0, 16_384, 65_535, 0, 65_535]);
        let blue = LevelTransform::from_words([0, 24_576, 49_152, 0, 65_535]);
        let output = (master.apply(blue.apply(128.0 * 257.0)) / 256.0) as u8;
        assert!(output.abs_diff(209) <= 1);
    }

    #[test]
    fn correction_curve_sampling_preserves_the_native_composed_white_endpoint() {
        // Native quadratic control points with a nearly vertical white end.
        // Exact analytic composition returns 255 at both ends. The saved CSP
        // image has 255 at black and 240 at white after this curve is composed
        // with itself, exposing the sampled path's excluded last parameter.
        let curve =
            CurvePolyline::from_points(&[[0.0, 65_535.0], [65_534.0, 0.0], [65_535.0, 65_535.0]]);
        assert_eq!((curve.apply(curve.apply(0.0)) / 256.0) as u8, 255);
        assert_eq!((curve.apply(curve.apply(65_535.0)) / 256.0) as u8, 240);
    }

    #[test]
    fn parallel_line_tone_composition_preserves_branch_alpha() {
        // Anonymous Native combined-effect controls: line gray77/alpha104
        // over an opaque white tone is181/255, while an absent tone preserves
        // the line alpha. Treating both effects as a sequential RGB filter
        // cannot reproduce this union of alpha.
        for (mut tone, line, expected) in [
            (
                [255, 255, 255, 255],
                [77, 77, 77, 104],
                [181, 181, 181, 255],
            ),
            ([0, 0, 0, 255], [164, 164, 164, 255], [0, 0, 0, 255]),
            ([0, 0, 0, 0], [77, 77, 77, 104], [77, 77, 77, 104]),
            // Native raw-color endpoint on both branches: a one-byte error
            // in each red endpoint would compound to two after Multiply.
            ([255, 127, 1, 255], [255, 127, 1, 255], [255, 63, 0, 255]),
        ] {
            blend_over(2, &mut tone, line);
            assert_eq!(tone, expected);
        }
    }

    #[test]
    fn correction_hsl_retains_native_coefficient_precision_and_operation_order() {
        // Native grayscale integer boundaries distinguish f32 coefficients
        // promoted to f64 from evaluating all coefficient arithmetic in f64.
        assert_eq!(hue_saturation_luminosity([160; 3], 0, 0, -20), [129; 3]);
        assert_eq!(hue_saturation_luminosity([160; 3], 0, 0, 20), [178; 3]);
        assert_eq!(hue_saturation_luminosity([0; 3], 0, 0, 20), [50; 3]);
        assert_eq!(hue_saturation_luminosity([255; 3], 0, 0, -20), [205; 3]);
        // Luminosity must precede saturation; the opposite order produces a
        // much less saturated red. This endpoint is from a compound UI probe.
        assert_eq!(
            hue_saturation_luminosity([128, 0, 0], 0, 100, 50),
            [255, 41, 41]
        );
        assert_eq!(
            hue_saturation_luminosity([255, 0, 0], 0, -50, 0),
            [192, 96, 96]
        );
        // Exact sector-boundary rotation must wrap to red, including tiny
        // negative remainders that floating-point arithmetic rounds to six.
        assert_eq!(
            hue_saturation_luminosity([50, 60, 0], -70, 0, 0),
            [60, 0, 0]
        );
        // Negative luminosity followed by positive saturation exposes word
        // precision: a byte-scale saturation ceiling changes these colors and
        // nonlinear blend modes amplify the resulting one-byte differences.
        assert_eq!(
            hue_saturation_luminosity([151, 104, 128], 45, 30, -20),
            [145, 87, 69]
        );
        assert_eq!(
            hue_saturation_luminosity([128, 147, 171], 45, 30, -20),
            [112, 87, 167]
        );
        assert_eq!(
            hue_saturation_luminosity([13, 37, 241], 45, 30, -20),
            [129, 7, 196]
        );
    }
}
