//! Strict reconstruction of saved leaf caches and measured fill primitives.

mod balloon;
mod state;
pub use state::{LayerComp, RenderState};
mod edge;
#[cfg(all(test, feature = "build"))]
mod effect_tests;
mod expression;
mod fill_tone;
mod frame;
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
    /// Text objects drawn from their saved glyph rasters.
    pub cached_text_objects: usize,
    /// Text objects laid out from font outlines instead of a saved raster.
    pub font_text_objects: usize,
    /// Whether any of those objects required a replacement glyph font.
    pub substituted_font: bool,
    /// Editable object or material layers drawn from a derived layer raster.
    /// Excludes original raster layers, masks, and per-object glyph rasters.
    pub cached_object_layers: usize,
}

/// A reconstructed canvas and its resource report.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CanvasRender {
    /// Eight-bit straight RGBA, including transparent background.
    pub image: RasterImage,
    /// Reconstruction details.
    pub report: RenderReport,
}

#[derive(Default)]
struct WorkingSet {
    spare: Vec<u8>,
    source_only: bool,
    selected_state: bool,
    omit_text: bool,
    fonts: Option<fontdb::Database>,
    cached_text_objects: usize,
    font_text_objects: usize,
    substituted_font: bool,
    cached_object_layers: usize,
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
    // Preserve canvas coordinates for the screen phase, even when only a
    // small masked region needs an intermediate image.
    fn region(&self, canvas: (u32, u32)) -> ((i64, i64), (u32, u32)) {
        if self.outside != 0 {
            return ((0, 0), canvas);
        }
        let (mut l, mut t, mut r, mut b) = (canvas.0 as i64, canvas.1 as i64, 0, 0);
        for (row, pixels) in self
            .image
            .pixels()
            .chunks_exact(self.image.width() as usize)
            .enumerate()
        {
            let y = self.offset.1.saturating_add(row as i64);
            if !(0..canvas.1 as i64).contains(&y) {
                continue;
            }
            let (blocks, tail) = pixels.as_chunks::<32>();
            let start = blocks
                .iter()
                .position(|chunk| *chunk != [0; 32])
                .unwrap_or(blocks.len());
            if start == blocks.len() && tail.iter().all(|v| *v == 0) {
                continue;
            }
            let end = if tail.iter().any(|v| *v != 0) {
                pixels.len()
            } else {
                32 * (blocks.iter().rposition(|chunk| *chunk != [0; 32]).unwrap() + 1)
            };
            l = l.min(self.offset.0.saturating_add((start * 32) as i64).max(0));
            r = r.max(
                self.offset
                    .0
                    .saturating_add(end as i64)
                    .min(canvas.0 as i64),
            );
            t = t.min(y);
            b = y + 1;
        }
        if l >= r || t >= b {
            return ((0, 0), (1, 1));
        }
        ((l, t), ((r - l) as u32, (b - t) as u32))
    }

    /// Convert the masked source alpha to a byte before evaluating an
    /// effect. The caller must skip the output mask after this operation.
    fn apply_to_source(&self, image: &mut RasterImage, origin: (i64, i64)) {
        self.apply_input(image, origin, false);
    }

    fn apply_input(&self, image: &mut RasterImage, (x, y): (i64, i64), binary: bool) {
        let width = image.width() as usize;
        for (index, mut pixel) in image.rgba8_pixels_mut().unwrap().enumerate() {
            let px = x.saturating_add((index % width) as i64);
            let py = y.saturating_add((index / width) as i64);
            let coverage = self.value(px, py);
            // Monochrome boundaries can threshold coverage independently
            // of source alpha. A nonzero mask below the cutoff still retains
            // the source RGB for standard watercolor's minimum blur weight.
            if binary {
                if coverage < 128 {
                    pixel.a = 0;
                }
            } else {
                pixel.a = (u32::from(pixel.a) * u32::from(coverage) / 255) as u8;
            }
            if coverage == 0 {
                pixel.r = 0;
                pixel.g = 0;
                pixel.b = 0;
            }
        }
    }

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
        // Retain a single scratch buffer only within the existing high-water mark.
        if self.spare.capacity() as u64 > self.peak.saturating_sub(value) {
            self.spare = Vec::new();
        }
        self.current = value;
        self.peak = self.peak.max(value);
        Ok(())
    }

    fn release(&mut self, bytes: u64) {
        self.current -= bytes;
    }

    fn recycle(&mut self, pixels: Vec<u8>) {
        self.release(pixels.len() as u64);
        if pixels.len() >= 1024 * 1024 && pixels.capacity() == pixels.len() {
            self.spare = pixels;
        }
    }

    fn canvas(&mut self, width: u32, height: u32) -> Result<Vec<u8>> {
        self.filled_canvas(width, height, false)
    }

    fn filled_canvas(&mut self, width: u32, height: u32, black: bool) -> Result<Vec<u8>> {
        let size = u64::from(width)
            .checked_mul(u64::from(height))
            .and_then(|value| value.checked_mul(4))
            .ok_or(Error::OffsetOverflow)?;
        let mut pixels = if self.spare.len() as u64 == size {
            std::mem::take(&mut self.spare)
        } else {
            Vec::new()
        };
        self.charge(size)?;
        let size = usize::try_from(size).map_err(|_| Error::OffsetOverflow)?;
        if !pixels.is_empty() {
            let clear = if black { [0; 4] } else { [255, 255, 255, 0] };
            render_rows(pixels.as_chunks_mut::<4>().0, width as usize, |_, row| {
                row.fill(clear)
            });
            return Ok(pixels);
        }
        pixels
            .try_reserve_exact(size)
            .map_err(|_| Error::LimitExceeded {
                resource: "render pixel allocation",
                value: size as u64,
                limit: self.limit,
            })?;
        if black {
            pixels.resize(size, 0);
            return Ok(pixels);
        }
        // Initialize transparent white in one pass with a repeating RGBA block.
        const CLEAR: [[u8; 4]; 256] = [[255, 255, 255, 0]; 256];
        let block = CLEAR.as_flattened();
        for _ in 0..size / block.len() {
            pixels.extend_from_slice(block);
        }
        pixels.extend_from_slice(&block[..size % block.len()]);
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
                bytes.as_chunks::<130>().0.iter().all(|curve| {
                    let count = usize::from(u16::from_be_bytes([curve[0], curve[1]]));
                    if !(2..=32).contains(&count) {
                        return false;
                    }
                    curve[2..2 + count * 4]
                        .as_chunks::<4>()
                        .0
                        .iter()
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

// Even when using a derived cache, verify the original material reference.
fn validate_material_original<R: Read + Seek>(
    clip: &mut ClipFile<R>,
    database: &Database,
    layer: &Layer,
) -> Result<Option<crate::RasterSource>> {
    if !is_image_material(database, layer)?
        || !database
            .schema()
            .has_column("Layer", "ResizableOriginalMipmap")
    {
        return Ok(None);
    }
    let value: Value = database.connection().query_row(
        "SELECT ResizableOriginalMipmap FROM Layer WHERE MainId=?1",
        [layer.id()],
        |row| row.get(0),
    )?;
    if neutral(&value) {
        return Ok(None);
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
    Ok(Some(source))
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

    /// Render using a caller-supplied font collection for uncached text.
    ///
    /// Saved text rasters still take precedence. Only the supplied collection
    /// is searched. Call `fonts.load_system_fonts()` to include installed fonts.
    /// Font selection first tries the stored PostScript name, then the family.
    pub fn render_canvas_with_fonts(
        &mut self,
        canvas_id: i64,
        options: RenderOptions,
        fonts: &crate::FontDatabase,
    ) -> Result<CanvasRender> {
        let database = self.open_database()?;
        self.render_with_database_and_fonts(
            &database,
            canvas_id,
            options,
            Some(fonts.clone()),
            None,
        )
    }

    fn render_canvas_from_database(
        &mut self,
        database: &Database,
        canvas_id: i64,
        options: RenderOptions,
    ) -> Result<CanvasRender> {
        self.render_with_database_and_fonts(database, canvas_id, options, None, None)
    }

    fn render_with_database_and_fonts(
        &mut self,
        database: &Database,
        canvas_id: i64,
        options: RenderOptions,
        fonts: Option<fontdb::Database>,
        state: Option<&RenderState>,
    ) -> Result<CanvasRender> {
        let mut document = Document::load(database, self.limits())?;
        if let Some(state) = state {
            state.apply(database, &mut document, canvas_id, self.limits())?;
        }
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
        // The default for newly created layers does not convert existing RGB layers.
        if state.is_none()
            || !database
                .schema()
                .has_column("Canvas", "CanvasDefaultColorTypeIndex")
            || !matches!(
                database.connection().query_row(
                    "SELECT CanvasDefaultColorTypeIndex FROM Canvas WHERE MainId=?1",
                    [canvas_id],
                    |r| r.get::<_, Option<i64>>(0),
                )?,
                Some(1 | 2)
            )
        {
            require_neutral(
                database,
                "Canvas",
                canvas_id,
                &["CanvasDefaultColorTypeIndex"],
                None,
            )?;
        }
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
        if channel_order != 33 && !(state.is_some() && channel_order == 17) {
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
        if state.is_none() {
            for layer in document
                .layers()
                .iter()
                .filter(|l| l.canvas_id() == canvas_id)
            {
                validate_layer(database, &document, layer, self.limits())?;
            }
        }
        let root =
            document
                .layer(tree.root_layer_id())
                .ok_or_else(|| Error::UnsupportedRender {
                    layer_id: None,
                    reason: "missing root layer".to_owned(),
                })?;
        validate_layer(database, &document, root, self.limits())?;
        if root.blend_mode().raw() != 0 || root.opacity() != 256 || root.visibility_flags() != 1 {
            return unsupported(Some(root.id()), "root state is not calibrated");
        }
        let mut working = WorkingSet {
            source_only: state.is_some_and(|s| !s.allow_caches),
            selected_state: state.is_some(),
            omit_text: state.is_some_and(|s| s.omit_text),
            fonts,
            limit: options.max_working_bytes,
            ..WorkingSet::default()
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
                cached_text_objects: working.cached_text_objects,
                font_text_objects: working.font_text_objects,
                substituted_font: working.substituted_font,
                cached_object_layers: working.cached_object_layers,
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
            if working.selected_state && !base.is_visible() {
                index = end;
                continue;
            }
            if has_visible_clip {
                // For a pair, one raster carries the effects and the other
                // must be an unmodified full-opacity companion.
                let effect_pair = if let [other] = &children[index + 1..end] {
                    let other = document.layer(*other).unwrap();
                    let (effect, plain) = if default_pair_effects(database, base, self.limits())? {
                        (true, other)
                    } else {
                        (default_pair_effects(database, other, self.limits())?, base)
                    };
                    effect
                        && plain_raster_clipping_companion(database, plain, self.limits())?
                        && expression::read(database, plain)?.is_none()
                } else {
                    false
                };
                if !effect_pair
                    && base.opacity() == 128
                    && default_pair_effects(database, base, self.limits())?
                {
                    return unsupported(
                        Some(base.id()),
                        "half-opacity effect requires a plain clipped sibling",
                    );
                }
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
                if !effect_pair
                    && base_effects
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
                let base_tone = base_effects.as_ref().and_then(|effects| {
                    effects.calibrated_tone().or_else(|| {
                        if effect_pair {
                            effects.calibrated_line_tone().map(|(_, tone)| tone)
                        } else {
                            None
                        }
                    })
                });
                let material_texture_base =
                    calibrated_material_texture_context(database, base, self.limits())?;
                let mut visible_clip_count = 0_usize;
                let mut visible_clip = None;
                let mut clipped_tone = None;
                let mut clipped_preview = None;
                let mut clipped_edge = None;
                let mut clipped_water = None;
                let mut has_material_line_clip = false;
                let mut has_material_texture_clip = false;
                let mut has_material_line_tone_clip = false;
                for id in &children[index + 1..end] {
                    let Some(layer) = document.layer(*id).filter(|layer| layer.is_visible()) else {
                        continue;
                    };
                    if !effect_pair
                        && layer.kind().raw() == 3
                        && default_pair_effects(database, layer, self.limits())?
                        && (masked_image_effect_range(database, layer.id())?
                            || database.layer_color_effect(layer.id())?.is_some()
                            || database
                                .layer_effects(layer.id(), self.limits())?
                                .is_some_and(|fx| fx.line().is_some()))
                    {
                        return unsupported(
                            Some(layer.id()),
                            "masked effect requires a plain clipping base",
                        );
                    }
                    visible_clip_count += 1;
                    visible_clip = Some(layer);
                    if expression::read(database, layer)?.is_some() {
                        clipped_preview = Some(layer.id());
                    }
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
                    if !effect_pair
                        && effects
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
                if let Some(id) = clipped_preview
                    && (visible_clip_count != 1
                        || !plain_raster_clipping_companion(database, base, self.limits())?
                        || expression::read(database, base)?.is_some())
                {
                    return unsupported(
                        Some(id),
                        "expression clipping companion is not calibrated",
                    );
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
                let raster_stack = effect_pair
                    || visible_clip_count >= 2
                        && default_raster_stack(
                            database,
                            document,
                            &children[index..end],
                            self.limits(),
                        )?;
                if !raster_stack && (base_water.is_some() || clipped_water.is_some()) {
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
                        || !matches!(water.opacity(), 1 | 127 | 128 | 255 | 256)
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
                if !raster_stack && let Some(edge) = clipped_edge {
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
                            ) && !(edge.kind().raw() == 1
                                && edge.visibility_flags() & 2 == 0
                                && matches!((edge.opacity(), base.opacity()), (128 | 256, 256)))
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
                if let Some(clip) = visible_clip
                    && calibrated_material_color_mono_context(database, clip, self.limits())?
                    && base.opacity() != 256
                {
                    return unsupported(
                        Some(clip.id()),
                        "colored Mono clipping companion opacity is not calibrated",
                    );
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
                // An untoned material can take a screened gradient and
                // additional ordinary rasters. Each companion is composited
                // against the same locked base alpha, in sibling order.
                let mut material_stack = clipped_tone.is_some()
                    && base_tone.is_none()
                    && base.kind().raw() == 2
                    && base.opacity() == 256
                    && base.visibility_flags() == 3
                    && base.blend_mode().raw() == 0
                    && is_image_material(database, base)?;
                if material_stack {
                    for layer in children[index + 1..end]
                        .iter()
                        .filter_map(|&id| document.layer(id))
                        .filter(|l| l.is_visible())
                    {
                        if !print_companion(database, layer, self.limits())? {
                            material_stack = false;
                            break;
                        }
                    }
                }
                if !raster_stack
                    && !material_stack
                    && let Some(effect) = base_tone.or(clipped_tone)
                {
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
                    // The full-opacity print screen is generated before
                    // the single clipped raster is composited into the base.
                    let print_base = base_tone.is_some()
                        && !base.is_folder()
                        && (base.kind().raw() == 2
                            || base.kind().raw() == 3
                                && base.blend_mode().raw() == 0
                                && effect.dot_shape_raw() == 1
                                && effect.color_source_raw() == 0)
                        && base.opacity() == 256
                        && matches!(base.blend_mode().raw(), 0 | 2)
                        && base.visibility_flags() == 3
                        && database
                            .layer_effects(base.id(), self.limits())?
                            .is_some_and(|fx| fx.print_tone().is_some())
                        && print_companion(database, companion, self.limits())?;
                    let legacy_material_base = base_tone.is_some()
                        && !base.is_folder()
                        && base.kind().raw() == 0
                        && base.visibility_flags() == 1
                        && base.opacity() == 256
                        && base.blend_mode().raw() == 0
                        && is_image_material(database, base)?
                        && base_effects.is_some_and(|fx| {
                            fx.legacy_print_trailer() && fx.print_tone().is_some()
                        })
                        && plain_raster_clipping_companion(database, companion, self.limits())?;
                    let legacy_clip = tone_layer.is_clipped()
                        && tone_layer.kind().raw() == 1
                        && matches!(tone_layer.blend_mode().raw(), 0 | 2)
                        && tone_layer.visibility_flags() == 1
                        && database
                            .layer_effects(tone_layer.id(), self.limits())?
                            .is_some_and(|fx| {
                                fx.legacy_print_trailer() && fx.print_tone().is_some()
                            })
                        && (plain_raster_clipping_companion(database, companion, self.limits())?
                            || (companion.kind().raw() == 1
                                && companion.opacity() == 256
                                && companion.visibility_flags() == 1
                                && companion.blend_mode().raw() == 0
                                && database.layer_color_effect(companion.id())?.is_none()
                                && database
                                    .layer_effects(companion.id(), self.limits())?
                                    .is_some_and(|fx| fx.legacy_simple_edge().is_some())));
                    if !print_base
                        && !legacy_material_base
                        && !legacy_clip
                        && (tone_layer.is_folder()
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
                            || !plain_raster_clipping_companion(
                                database,
                                companion,
                                self.limits(),
                            )?)
                    {
                        return unsupported(
                            Some(tone_layer.id()),
                            "tone clipping stack context is not calibrated",
                        );
                    }
                }
                let base_mode = effective_mode(database, base, self.limits())?;
                let correction_base = base.kind().is_correction();
                if correction_base {
                    let top = visible_clip.unwrap();
                    if !base.is_visible()
                        || base_mode != 0
                        || base.opacity() != 256
                        || visible_clip_count != 1
                        || !matches!(top.opacity(), 128 | 256)
                        || !plain_raster_clipping_layer(database, top, self.limits())?
                        || expression::read(database, top)?.is_some()
                    {
                        return unsupported(
                            Some(base.id()),
                            "correction clipping stack is not calibrated",
                        );
                    }
                }
                if correction_base || (base.is_folder() && base_mode == 30) {
                    // Neither a correction nor a pass-through folder supplies
                    // isolated alpha. Apply the correction to the backdrop
                    // first, then composite the clipped raster normally.
                    // Pass-through folders also do this when hidden.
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
                if !calibrated_mode(base_mode) {
                    return unsupported(
                        Some(base.id()),
                        "clipping base blend mode is not calibrated",
                    );
                }
                if working.selected_state
                    && base_tone.is_none()
                    && self.try_tiled_stack(
                        database,
                        document,
                        &children[index..end],
                        target,
                        dimensions,
                        working,
                        count,
                    )?
                {
                    index = end;
                    continue;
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
                // Tone opacity was already reflected into density before clipping.
                let opacity = if base_tone.is_some() {
                    256
                } else {
                    base.opacity() as u32
                };
                let width = dimensions.0 as usize;
                let src = group.as_chunks::<4>().0;
                render_rows(target.as_chunks_mut::<4>().0, width, |y, row| {
                    for (destination, source) in row.iter_mut().zip(&src[y * width..]) {
                        let mut source = *source;
                        if source[3] == 0 {
                            continue;
                        }

                        source[3] = scaled_alpha(source[3], opacity);
                        blend_over(base_mode, destination, source);
                    }
                });
                working.recycle(group);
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

    // A clipped raster can change color only where the base has alpha.
    // Keep those tiles in isolation until every layer has decoded successfully.
    // Effects, masks and shifted grids still use the full group renderer.
    #[allow(clippy::too_many_arguments)]
    fn try_tiled_stack(
        &mut self,
        database: &Database,
        document: &Document,
        ids: &[i64],
        target: &mut [u8],
        dimensions: (u32, u32),
        working: &mut WorkingSet,
        count: &mut u64,
    ) -> Result<bool> {
        let mut layers = Vec::new();
        for &id in ids {
            let Some(layer) = document.layer(id) else {
                return Ok(false);
            };
            if !layer.is_visible() {
                continue;
            }
            if layer.kind().raw() != 1
                || layer.is_folder()
                || layer.visibility_flags() & 2 != 0
                || !calibrated_mode(layer.blend_mode().raw())
                || database.layer_effects(id, self.limits())?.is_some()
                || database.layer_color_effect(id)?.is_some()
                || expression::read(database, layer)?.is_some()
                || raster_offset(database, id)? != (0, 0)
            {
                return Ok(false);
            }
            validate_layer(database, document, layer, self.limits())?;
            let Some(source) = database.layer_raster_source(id)? else {
                return Ok(false);
            };
            layers.push((source, layer.blend_mode().raw(), layer.opacity() as u32));
        }
        if layers.len() < 2 || layers[0].0.attributes().default_fill() != 0 {
            return Ok(false);
        }
        let (width, height) = (dimensions.0 as usize, dimensions.1 as usize);
        // Reserve at most the same number of pixels as the ordinary stack,
        // even when all tiles are populated. Edge tiles exclude grid padding.
        let budget = target.len() as u64;
        working.charge(budget)?;
        let columns = width.div_ceil(256);
        let tiles: Vec<_> = (0..columns * height.div_ceil(256))
            .map(|_| std::sync::Mutex::new(Vec::<[u8; 4]>::new()))
            .collect();
        for (index, (source, mode, opacity)) in layers.iter().enumerate() {
            let attr = source.attributes();
            let size = u64::from(attr.bitmap_width())
                .checked_mul(u64::from(attr.bitmap_height()))
                .and_then(|v| v.checked_mul(4))
                .ok_or(Error::OffsetOverflow)?;
            working.charge(size)?;
            let visited = self.visit_alpha_tiles(database, source, &|tile| {
                let x = (tile.index() % attr.block_grid_width()) as usize * 256;
                let y = (tile.index() / attr.block_grid_width()) as usize * 256;
                if x >= width || y >= height {
                    return Ok(());
                }
                let mut storage = tiles[y / 256 * columns + x / 256].lock().unwrap();
                let stride = (width - x).min(256);
                let rows = (height - y).min(256);
                if index == 0 {
                    storage.resize(stride * rows, [0; 4]);
                } else if storage.is_empty() {
                    return Ok(());
                }
                let w = stride.min(attr.bitmap_width() as usize - x);
                let h = rows.min(attr.bitmap_height() as usize - y);
                for (sy, row) in storage.chunks_exact_mut(stride).take(h).enumerate() {
                    alpha_tile_row(tile.bytes(), sy * 256, &mut row[..w], |dst, src, _| {
                        if index == 0 {
                            *dst = src;
                        } else if dst[3] != 0 {
                            blend_sample(*mode, dst, src, *opacity, 255, true);
                        }
                    });
                }
                Ok(())
            })?;
            working.release(size);
            if !visited {
                working.release(budget);
                return Ok(false);
            }
        }
        let (_, mode, opacity) = layers[0];
        let tiles: Vec<_> = tiles.into_iter().map(|t| t.into_inner().unwrap()).collect();
        render_rows(target.as_chunks_mut::<4>().0, width, |y, row| {
            let start = y / 256 * columns;
            for (out, tile) in row.chunks_mut(256).zip(&tiles[start..start + columns]) {
                if tile.is_empty() {
                    continue;
                }
                let pos = y % 256 * out.len();
                for (dst, &pixel) in out.iter_mut().zip(&tile[pos..]) {
                    if pixel[3] != 0 {
                        let mut src = pixel;
                        src[3] = scaled_alpha(src[3], opacity);
                        blend_over(mode, dst, src);
                    }
                }
            }
        });
        working.release(budget);
        *count += layers.len() as u64;
        Ok(true)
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
        if working.selected_state && !layer.is_visible() {
            return Ok(());
        }
        validate_layer(database, document, layer, self.limits())?;
        let mode = if clipping_base {
            0
        } else {
            effective_mode(database, layer, self.limits())?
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
            let source = paper_color(database, layer, working.selected_state)?;
            for destination in target.as_chunks_mut::<4>().0 {
                normal_over(destination, source);
            }
            *count += 1;
            return Ok(());
        }
        let mut borders = Vec::new();
        // Turning off clipping keeps an explicitly linked vector border.
        // A disabled bitmap mask alone requires no vector data.
        let mask = if frame_folder(layer) {
            let enabled = layer.visibility_flags() & 2 != 0;
            let linked = !enabled
                && database
                    .schema()
                    .has_column("Layer", "VectorNormalBalloonIndex")
                && database.connection().query_row(
                    "SELECT coalesce(VectorNormalBalloonIndex,0)>0 FROM Layer WHERE MainId=?1",
                    [id],
                    |r| r.get::<_, bool>(0),
                )?;
            if enabled || linked {
                if !matches!(mode, 0 | 30) {
                    return unsupported(Some(*id), "unsupported frame folder blend");
                }
                self.frame_mask(database, layer, dimensions, working, &mut borders)?
            } else {
                None
            }
        } else if layer.visibility_flags() & 2 != 0 {
            Some(self.render_mask(database, layer, working)?)
        } else {
            None
        };
        let stream = is_stream_line(database, layer)?;
        let unmasked_fill = fill_tone::unmasked(database, layer)?;
        // An object with an attached mask also uses kind 2. Its
        // renderer tag distinguishes editable lettering from a fill.
        let masked_text = layer.kind().raw() == 2
            && database
                .schema()
                .has_column("Layer", "DrawToRenderOffscreenType")
            && database.connection().query_row(
                "SELECT coalesce(DrawToRenderOffscreenType,0)=40 FROM Layer WHERE MainId=?1",
                [id],
                |r| r.get::<_, bool>(0),
            )?;
        if (layer.kind().raw() == 2 || unmasked_fill)
            && !masked_text
            && !layer.is_folder()
            && !stream
            && !is_image_material(database, layer)?
        {
            let fx = database.layer_effects(*id, self.limits())?;
            let gradient = fx
                .as_ref()
                .and_then(|f| f.print_tone())
                .filter(|t| t.color_source_raw() != 2);
            let solid = (unmasked_fill && fx.is_none()
                || fx.as_ref().is_some_and(|f| f.active() == Some(false)))
                && fill_tone::calibrated(
                    database,
                    layer,
                    document.canvas(layer.canvas_id()).map(|c| c.resolution()),
                )?;
            let plain_ramp = !solid
                && fx.as_ref().is_some_and(|f| f.active() == Some(false))
                && database.schema().has_column("Layer", "GradationFillInfo")
                && database
                    .schema()
                    .has_column("Layer", "DrawToRenderOffscreenType");
            let effect = fx.as_ref().and_then(|f| f.calibrated_fill_tone());
            if (mask.is_some() || unmasked_fill)
                && (gradient.is_some() || solid || plain_ramp)
                && (!clipping_base || gradient.is_some() && layer.opacity() == 256)
                && (!alpha_lock || gradient.is_some() && mode == 0 && layer.opacity() == 256)
                && (mode == 0 || mode == 2 && gradient.is_some())
            {
                let (origin, size) = mask
                    .as_ref()
                    .map_or(((0, 0), dimensions), |m| m.region(dimensions));
                let pixels = working.canvas(size.0, size.1)?;
                let bytes = pixels.len() as u64;
                let mut image =
                    RasterImage::from_pixels(size.0, size.1, PixelFormat::Rgba8, pixels)?;
                if !solid {
                    fill_tone::gradient(
                        database,
                        *id,
                        &mut image,
                        mask.as_ref(),
                        origin,
                        gradient.map(|t| t.linear_noise),
                    )?;
                    if let Some(t) = gradient {
                        tone::apply_screen(&mut image, t, origin, 256, working, false)?;
                    }
                } else {
                    let rgb: Vec<u8> = database.connection().query_row(
                        "SELECT substr(GradationFillInfo,285,12) FROM Layer WHERE MainId=?1",
                        [*id],
                        |r| r.get(0),
                    )?;
                    for mut p in image.rgba8_pixels_mut().unwrap() {
                        p.r = rgb[0];
                        p.g = rgb[4];
                        p.b = rgb[8];
                        p.a = 255;
                    }
                }
                colorize_branch(&mut image, database.layer_color_effect(*id)?);
                place_normal(
                    target,
                    dimensions,
                    &image,
                    origin,
                    opacity,
                    mask.as_ref(),
                    mode,
                    alpha_lock,
                );
                working.release(bytes + mask.as_ref().map_or(0, |m| m.charged));
                *count += 1;
                return Ok(());
            }
            let effect = effect.ok_or_else(|| Error::UnsupportedRender {
                layer_id: Some(*id),
                reason: "fill tone is not calibrated".into(),
            })?;
            let supported_mask = effect.dot_shape_raw() != 7
                || effect.stored_resolution() >= 600.
                || mask.as_ref().is_some_and(|mask| {
                    mask.offset == (0, 0)
                        && mask.outside == 255
                        && mask.image.width() >= dimensions.0
                        && mask.image.height() >= dimensions.1
                        && mask.image.pixels().iter().all(|&value| value == 255)
                });
            if (depth != 0 && effect.dot_shape_raw() != 1 && effect.stored_resolution() < 600.)
                || ((clipping_base || alpha_lock) && effect.stored_resolution() < 600.)
                || mask.is_none() && !unmasked_fill
                || !supported_mask
            {
                return unsupported(
                    Some(*id),
                    "fill tone requires a root-level primitive with a supported mask",
                );
            }
            // This is an explicitly recognized solid-fill primitive. Do not
            // decode or substitute its default-white render-cache metadata.
            let (origin, size) = mask
                .as_ref()
                .map_or(((0, 0), dimensions), |m| m.region(dimensions));
            let pixels = working.canvas(size.0, size.1)?;
            let bytes = pixels.len() as u64;
            let mut image = RasterImage::from_pixels(size.0, size.1, PixelFormat::Rgba8, pixels)?;
            tone::apply_specified_fill(&mut image, effect, origin);
            colorize_branch(&mut image, database.layer_color_effect(*id)?);
            place_normal(
                target,
                dimensions,
                &image,
                origin,
                opacity,
                mask.as_ref(),
                mode,
                alpha_lock,
            );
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
            let full_strength = scaled_alpha(255, opacity);
            let soft_light = (mode == 15 && target.len() >= 4 * 1024 * 1024 && full_strength != 0)
                .then(|| soft_light_table(full_strength));
            let error = std::sync::OnceLock::new();
            let correction = correction.correction();
            render_rows(
                target.as_chunks_mut::<4>().0,
                dimensions.0 as usize,
                |y, row| {
                    for (x, destination) in row.iter_mut().enumerate() {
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
                            match correction_color(
                                correction,
                                [destination[0], destination[1], destination[2]],
                            ) {
                                Ok(color) => color,
                                Err(e) => {
                                    let _ = error.set(e);
                                    return;
                                }
                            }
                        };
                        let strength = mask.as_ref().map_or(full_strength, |m| {
                            (u32::from(full_strength) * u32::from(m.value(x as i64, y as i64))
                                / 255) as u8
                        });
                        if strength == 0 {
                            continue;
                        }
                        if strength == full_strength
                            && let Some(table) = &soft_light
                        {
                            for (d, s) in destination.iter_mut().zip(color) {
                                *d = table[usize::from(*d)][usize::from(s)];
                            }
                            continue;
                        }
                        if mode == 0 && strength == 255 {
                            destination[..3].copy_from_slice(&color);
                            continue;
                        }
                        apply_blend(
                            mode,
                            destination,
                            [color[0], color[1], color[2], strength],
                            true,
                        );
                    }
                },
            );
            if let Some(e) = error.into_inner() {
                return Err(e);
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
                30 if opacity == 256 && mask.is_none() && borders.is_empty() => self
                    .render_children(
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
                    paint_frame_borders(&mut group, dimensions, borders, working)?;
                    let width = dimensions.0 as usize;
                    let src = group.as_chunks::<4>().0;
                    render_rows(target.as_chunks_mut::<4>().0, width, |y, row| {
                        for (x, (before, after)) in
                            row.iter_mut().zip(&src[y * width..]).enumerate()
                        {
                            if let Some(mask) = &mask {
                                let m = mask.value(x as i64, y as i64);
                                interpolate_masked_pass(before, after, opacity, m);
                            } else {
                                interpolate_pass_group(before, after, opacity);
                            }
                        }
                    });
                    working.recycle(group);
                }
                mode if calibrated_mode(mode) => {
                    let effects = database.layer_effects(*id, self.limits())?;
                    // Native outside-source probes isolate the folder within
                    // the canvas before evaluating its edge.
                    let color = database.layer_color_effect(*id)?;
                    // A fresh target is already an isolated group. Reuse it
                    // for plain nested folders instead of retaining one more
                    // full canvas per level. Effects still get separate storage.
                    let reuse = working.selected_state
                        && mode == 0
                        && !alpha_lock
                        && opacity == 256
                        && color.is_none()
                        && effects.as_ref().is_none_or(|fx| fx.active() == Some(false))
                        && target
                            .as_chunks::<4>()
                            .0
                            .iter()
                            .all(|p| *p == [255, 255, 255, 0]);
                    let mut isolated = if reuse {
                        None
                    } else {
                        Some(working.canvas(dimensions.0, dimensions.1)?)
                    };
                    let group = isolated.as_deref_mut().unwrap_or(target);
                    self.render_children(
                        database,
                        document,
                        tree,
                        *id,
                        group,
                        dimensions,
                        options,
                        depth + 1,
                        working,
                        count,
                    )?;
                    paint_frame_borders(group, dimensions, borders, working)?;
                    if let Some(group) = isolated {
                        FolderComposite {
                            id: *id,
                            effects: effects.as_ref(),
                            color,
                            mask: mask.as_ref(),
                            mask_source: mask.is_some()
                                && masked_image_effect_range(database, *id)?,
                            mode,
                            opacity,
                            alpha_lock,
                        }
                        .place(group, target, dimensions, working)?;
                    } else {
                        finish_isolated_target(target, dimensions.0, mask.as_ref());
                    }
                }
                _ => {
                    return unsupported(Some(*id), "folder mode/opacity has not been calibrated");
                }
            }
        } else {
            let material = is_image_material(database, layer)?;
            let print_material = material
                && matches!(layer.kind().raw(), 0 | 2)
                && database.layer_effects(*id, self.limits())?.map_or(
                    layer.kind().raw() == 2,
                    |fx| {
                        fx.print_tone().is_some()
                            || (layer.kind().raw() == 2 && fx.active() == Some(false))
                            || (layer.kind().raw() == 0
                                && fx.legacy_print_trailer()
                                && fx.calibrated_line().is_some())
                    },
                );
            // A material can request monochrome reduction yet have no
            // derived pixels. In that case reduce the original even when
            // other layers in this render are allowed to use caches.
            let can_redraw_material = working.selected_state && print_material
                || working.selected_state
                    && material
                    && layer.kind().raw() == 0
                    && database
                        .layer_effects(*id, self.limits())?
                        .is_none_or(|fx| fx.active() == Some(false));
            let source = if stream
                || working.source_only && can_redraw_material
                || working.source_only && (layer.kind().raw() == 0 || masked_text) && !material
            {
                None
            } else {
                database.layer_raster_source(*id)?
            };
            let redraw_material = can_redraw_material
                && match source.as_ref().and_then(|s| s.external_identifier()) {
                    Some(key) => database.external_chunk(key)?.is_none(),
                    None => true,
                };
            let editable = (layer.kind().raw() == 0 || masked_text) && !material;
            let has_cache = editable
                && !stream
                && !working.source_only
                && match source.as_ref().and_then(|s| s.external_identifier()) {
                    Some(key) => database.external_chunk(key)?.is_some(),
                    None => false,
                };
            let objects = if stream || editable && (working.omit_text || !has_cache) {
                objects::LayerObjects::read(database, *id, self.limits())?
            } else {
                None
            };
            if editable && !has_cache && objects.is_none() {
                // Converted lettering can retain a point-text record made up
                // entirely of spaces. LayerObjects already ruled out vectors.
                if !clipping_base
                    && let Some(text) = database.point_text_layer(*id, self.limits())?
                    && !text.objects().is_empty()
                    && text
                        .objects()
                        .iter()
                        .all(|o| !text::has_ink(o.text(), o.attributes()))
                {
                    if let Some(mask) = mask {
                        working.release(mask.charged);
                    }
                    *count += 1;
                    return Ok(());
                }
                if working.source_only {
                    return unsupported(Some(*id), "object has no supported editable source");
                }
            }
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
            let original = validate_material_original(self, database, layer)?;
            let mut texture_frame = None;
            let mut crop = (0, 0);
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
            } else if redraw_material {
                let source = original.as_ref().ok_or_else(|| Error::UnsupportedRender {
                    layer_id: Some(*id),
                    reason: "material original is missing".into(),
                })?;
                let size = (
                    source.attributes().bitmap_width(),
                    source.attributes().bitmap_height(),
                );
                let Some((mut frame, delta)) =
                    material_line::original_placement(database, *id, size, dimensions)?
                else {
                    return unsupported(Some(*id), "unknown original material geometry");
                };
                let bytes = u64::from(size.0)
                    .checked_mul(u64::from(size.1))
                    .and_then(|n| n.checked_mul(4))
                    .ok_or(Error::OffsetOverflow)?;
                working.charge(bytes)?;
                let image = self.decode_raster(database, source)?;
                if !image.data_state().is_present() {
                    return unsupported(Some(*id), "missing original material");
                }
                let image = match image.format() {
                    PixelFormat::GrayAlpha8 => expand_gray_alpha(image)?,
                    PixelFormat::Gray8 => expand_single_ink(database, *id, image)?,
                    _ => image,
                };
                let image = frame.prepare_tile(image, working)?;
                let bytes = image.pixels().len() as u64;
                // With no effects or expression conversion the sampled pixel
                // can go straight to the destination without a second canvas.
                if !print_material
                    && layer.kind().raw() == 0
                    && database.layer_effects(*id, self.limits())?.is_none()
                    && database.layer_color_effect(*id)?.is_none()
                    && material_threshold(database, *id)?.is_none()
                    && expression::read(database, layer)?.is_none()
                {
                    render_rows(
                        target.as_chunks_mut::<4>().0,
                        dimensions.0 as usize,
                        |y, row| {
                            for (x, dst) in row.iter_mut().enumerate() {
                                if alpha_lock && dst[3] == 0 {
                                    continue;
                                }
                                let coverage =
                                    mask.as_ref().map_or(255, |m| m.value(x as i64, y as i64));
                                if coverage == 0 {
                                    continue;
                                }
                                let sample =
                                    frame.sample(&image, x as i64 - delta.0, y as i64 - delta.1);
                                if sample[3] != 0 {
                                    blend_sample(mode, dst, sample, opacity, coverage, alpha_lock);
                                }
                            }
                        },
                    );
                    working.release(bytes + mask.as_ref().map_or(0, |m| m.charged));
                    *count += 1;
                    return Ok(());
                }
                let (origin, region) = if print_material && let Some(m) = mask.as_ref() {
                    m.region(dimensions)
                } else {
                    ((0, 0), dimensions)
                };
                let mut pixels = working.canvas(region.0, region.1)?;
                render_rows(
                    pixels.as_chunks_mut::<4>().0,
                    region.0 as usize,
                    |y, row| {
                        for (x, pixel) in row.iter_mut().enumerate() {
                            // Tiled material masks often expose only a small part of a page.
                            if print_material
                                && mask.as_ref().is_some_and(|m| {
                                    m.value(origin.0 + x as i64, origin.1 + y as i64) == 0
                                })
                            {
                                continue;
                            }
                            *pixel = frame.sample(
                                &image,
                                origin.0 + x as i64 - delta.0,
                                origin.1 + y as i64 - delta.1,
                            );
                        }
                    },
                );
                working.release(bytes);
                let len = pixels.len() as u64;
                (
                    RasterImage::from_pixels(region.0, region.1, PixelFormat::Rgba8, pixels)?,
                    len,
                    Some(origin),
                )
            } else {
                let source = source.ok_or_else(|| Error::UnsupportedRender {
                    layer_id: Some(*id),
                    reason: "required render cache is absent".to_owned(),
                })?;
                // CSP can omit the derived cache after converting an entire raster
                // to an image material. Recover its verified position from the material quad.
                let source = if let Some(original) = original
                    && original.layer_id() == Some(*id)
                    && (
                        original.attributes().bitmap_width(),
                        original.attributes().bitmap_height(),
                    ) == dimensions
                    && (working.source_only
                        || match source.external_identifier() {
                            Some(id) => database.external_chunk(id)?.is_none(),
                            None => false,
                        })
                    && layer.kind().raw() == 0
                    && layer.opacity() == 256
                    && mode == 0
                    && !layer.is_clipped()
                    && mask.is_none()
                    && database.layer_color_effect(*id)?.is_none()
                    && database
                        .layer_effects(*id, self.limits())?
                        .is_some_and(|fx| {
                            fx.calibrated_texture().is_some()
                                && fx.calibrated_edge_texture().is_none()
                                && fx.calibrated_standard_texture().is_none()
                        })
                    && let Some(frame) = material_line::texture_frame(database, layer, dimensions)?
                {
                    texture_frame = Some(frame);
                    original
                } else if material && working.source_only {
                    return unsupported(
                        Some(*id),
                        "material transform requires original source rendering",
                    );
                } else {
                    source
                };
                let size = u64::from(source.attributes().bitmap_width())
                    .checked_mul(u64::from(source.attributes().bitmap_height()))
                    .and_then(|value| value.checked_mul(4))
                    .ok_or(Error::OffsetOverflow)?;
                working.charge(size)?;
                // Local blends are invariant to transparent padding. Retain
                // full extents for all effects and expression conversions.
                let image = if working.selected_state
                    && layer.kind().raw() == 1
                    && !material
                    && source.attributes().default_fill() == 0
                    && database.layer_effects(*id, self.limits())?.is_none()
                    && expression::read(database, layer)?.is_none()
                {
                    if database.layer_color_effect(*id)?.is_none() {
                        let offset = raster_offset(database, *id)?;
                        let attr = source.attributes();
                        // No neighboring samples or intermediate effect buffers are
                        // needed. Decode directly into disjoint canvas bands.
                        let bands: Vec<_> = target
                            .as_chunks_mut::<4>()
                            .0
                            .chunks_mut(dimensions.0 as usize * 256)
                            .map(std::sync::Mutex::new)
                            .collect();
                        if self.visit_alpha_tiles(database, &source, &|tile| {
                            let tx = tile.index() % attr.block_grid_width() * 256;
                            let ty = tile.index() / attr.block_grid_width() * 256;
                            let x = offset
                                .0
                                .checked_add(i64::from(tx))
                                .ok_or(Error::OffsetOverflow)?;
                            let y = offset
                                .1
                                .checked_add(i64::from(ty))
                                .ok_or(Error::OffsetOverflow)?;
                            let size = (
                                (attr.bitmap_width() - tx).min(256),
                                (attr.bitmap_height() - ty).min(256),
                            );
                            place_alpha_tile(
                                &bands,
                                dimensions,
                                tile.bytes(),
                                (x, y),
                                size,
                                |dst, src, x, y| {
                                    let coverage = mask.as_ref().map_or(255, |m| m.value(x, y));
                                    blend_sample(mode, dst, src, opacity, coverage, alpha_lock);
                                },
                            );
                            Ok(())
                        })? {
                            working.release(size + mask.as_ref().map_or(0, |m| m.charged));
                            *count += 1;
                            return Ok(());
                        }
                    }
                    let (image, offset) = self.decode_sparse_leaf(database, &source)?;
                    crop = offset;
                    image
                } else {
                    self.decode_raster(database, &source)?
                };
                if !image.data_state().is_present() {
                    return unsupported(Some(*id), "required cache has no external pixels");
                }
                if texture_frame.is_none() && (material || layer.kind().raw() == 0 || masked_text) {
                    working.cached_object_layers += 1;
                }
                (image, size, None)
            };
            if image.format() == PixelFormat::GrayAlpha8 && matches!(layer.kind().raw(), 0 | 1 | 3)
            {
                image = expand_gray_alpha(image)?;
            }
            if image.format() == PixelFormat::Gray8
                && working.selected_state
                && matches!(layer.kind().raw(), 1 | 3)
            {
                image = expand_single_ink(database, *id, image)?;
            }
            if image.format() != PixelFormat::Rgba8 {
                return unsupported(
                    Some(*id),
                    format!("unsupported leaf format {:?}", image.format()),
                );
            }
            let (mut x, mut y) = if let Some(origin) = object_origin {
                origin
            } else {
                raster_offset(database, *id)?
            };
            x = x
                .checked_add(i64::from(crop.0))
                .ok_or(Error::OffsetOverflow)?;
            y = y
                .checked_add(i64::from(crop.1))
                .ok_or(Error::OffsetOverflow)?;
            let leaf_effects = database.layer_effects(*id, self.limits())?;
            let masked_range = masked_image_effect_range(database, *id)?;
            let mut mask_applied_before_effect = false;
            // Native masked-image range quantizes source alpha before Gray extraction.
            if layer.kind().raw() == 2
                && is_image_material(database, layer)?
                && masked_range
                && leaf_effects.as_ref().is_some_and(|effects| {
                    effects.calibrated_line().is_some()
                        && effects.calibrated_material_monochrome().is_none()
                })
                && let Some(mask) = &mask
            {
                // Identity material geometry has checked zero cache offsets.
                let width = image.width() as usize;
                for (index, mut pixel) in image.rgba8_pixels_mut().unwrap().enumerate() {
                    let x = (index % width) as i64;
                    let y = (index / width) as i64;
                    pixel.a = (u32::from(pixel.a) * u32::from(mask.value(x, y)) / 255) as u8;
                }
                mask_applied_before_effect = true;
            }
            let preview = if redraw_material {
                material_threshold(database, *id)?.map(expression::Preview::material_monochrome)
            } else {
                None
            }
            .or(expression::read(database, layer)?);
            let water_preview = preview.is_some()
                && leaf_effects
                    .as_ref()
                    .is_some_and(|fx| fx.water_edge().is_some());
            // In input range, mask before effects sample the source.
            // On a clipped raster, color alone does not produce an effect
            // buffer, so the mask still follows opacity at placement.
            if layer.kind().raw() == 3
                && masked_range
                && (!alpha_lock
                    || leaf_effects
                        .as_ref()
                        .is_some_and(|fx| fx.active() == Some(true)))
                && let Some(mask) = &mask
            {
                let binary_mask = preview.is_some_and(|p| p.monochrome())
                    && leaf_effects.as_ref().is_some_and(|e| {
                        e.water_edge().is_some()
                            || e.edge().is_some() && (e.line().is_some() || e.tone().is_some())
                    });
                mask.apply_input(&mut image, (x, y), binary_mask);
                mask_applied_before_effect = true;
            }
            // Line extraction samples the original leaf, independently of water and tone.
            let mut overlay = None;
            if let Some(effects) = &leaf_effects
                && let Some(line) = effects.boundary_line_overlay()
            {
                working.charge(size)?;
                let mut branch = RasterImage::from_pixels(
                    image.width(),
                    image.height(),
                    PixelFormat::Rgba8,
                    image.pixels().to_vec(),
                )?;
                working.charge(size / 4)?;
                let table =
                    line::posterization_table(effects.line_posterization_points_raw().unwrap());
                let gray = line::prepare_gray(&mut branch, line, &table);
                line::apply(&mut branch, &gray, line);
                drop(gray);
                working.release(size / 4);
                overlay = Some(branch);
            }
            // With a screen, standard water filters the RGB channels
            // before conversion. Vivid water reads a gray source directly.
            let gray_after_water = water_preview
                && leaf_effects
                    .as_ref()
                    .is_some_and(|fx| fx.calibrated_standard_tone().is_some());
            if water_preview && !gray_after_water {
                expression::continuous_gray(&mut image);
            }
            if let Some(effect) = leaf_effects
                .as_ref()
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
            if let Some((effect, table)) = leaf_effects.as_ref().and_then(|effects| {
                let effect = effects.calibrated_material_monochrome()?;
                let table = line::posterization_table(effects.line_posterization_points_raw()?);
                Some((effect, table))
            }) {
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
                image = if masked_range {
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
                if !mask_applied_before_effect && let Some(mask) = &mask {
                    mask.apply_sparse_line_default(&mut image, layer.is_clipped() || clipping_base);
                }
            } else if let Some((effect, table)) = leaf_effects.as_ref().and_then(|effects| {
                let effect = effects.calibrated_line()?;
                let table = line::posterization_table(effects.line_posterization_points_raw()?);
                Some((effect, table))
            }) {
                let bytes = size / 4;
                working.charge(bytes)?;
                let gray = line::prepare_gray(&mut image, effect, &table);
                line::apply(&mut image, &gray, effect);
                drop(gray);
                working.release(bytes);
                if is_image_material(database, layer)?
                    && !mask_applied_before_effect
                    && let Some(mask) = &mask
                {
                    mask.apply_sparse_line_default(&mut image, layer.is_clipped() || clipping_base);
                }
                if is_image_material(database, layer)? {
                    let bounds = if leaf_effects
                        .as_ref()
                        .is_some_and(|fx| fx.legacy_print_trailer())
                    {
                        material_line::converted_bounds(database, *id)?
                    } else {
                        material_line::bounds(database, *id, layer.canvas_id())?
                            .map(material_line::Stencil::Rect)
                    };
                    let Some(bounds) = bounds else {
                        return unsupported(
                            Some(*id),
                            "image-material line geometry is not calibrated",
                        );
                    };
                    material_line::clip_stencil(&mut image, bounds);
                }
            }
            let reduced_line = leaf_effects.as_ref().is_some_and(|effects| {
                effects
                    .calibrated_line()
                    .or(effects.calibrated_material_monochrome())
                    .is_some()
            });
            if default_material_reduction(database, layer)? && reduced_line {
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
            let original_origin = (x, y);
            let color_effect = database.layer_color_effect(*id)?;
            if let Some((edge_effect, tone_effect)) = leaf_effects
                .as_ref()
                .and_then(|effects| effects.calibrated_edge_tone())
            {
                if clipping_base && !default_pair_effects(database, layer, self.limits())? {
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
                tone::apply(
                    &mut image,
                    tone_effect,
                    (x, y),
                    layer.opacity() as u32,
                    working,
                )?;
                colorize_branch(&mut image, color_effect);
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
                let output_mask = mask.as_ref().filter(|_| !mask_applied_before_effect);
                place_normal(
                    target,
                    dimensions,
                    &envelope,
                    (px, py),
                    opacity,
                    output_mask,
                    mode,
                    alpha_lock,
                );
                place_normal(
                    target,
                    dimensions,
                    &image,
                    (x, y),
                    256,
                    output_mask,
                    mode,
                    alpha_lock,
                );
                if let Some(mut branch) = overlay {
                    if let Some(p) = preview {
                        p.apply_before_opacity(&mut branch);
                    }
                    colorize_branch(&mut branch, color_effect);
                    place_line_overlay(
                        target,
                        dimensions,
                        &branch,
                        (x, y),
                        (0, 0),
                        output_mask,
                        LineBlend::Multiply {
                            alpha_lock,
                            opacity,
                        },
                    );
                    working.release(size);
                }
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
            if color_effect.is_some()
                && layer.blend_mode().raw() != 0
                && leaf_effects
                    .as_ref()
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
                let effects = leaf_effects.as_ref().unwrap();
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
                tone::apply(
                    &mut toned,
                    tone_effect,
                    (x, y),
                    layer.opacity() as u32,
                    working,
                )?;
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
            if let Some((line_effect, tone_effect, line_table, tone_table)) =
                leaf_effects.as_ref().and_then(|effects| {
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
                let screen_opacity = if alpha_lock || clipping_base || preview.is_some() {
                    layer.opacity() as u32
                } else {
                    256
                };
                tone::apply(&mut toned, tone_effect, (x, y), screen_opacity, working)?;
                if alpha_lock || preview.is_some() {
                    opacity = 256;
                }
                working.charge(size / 4)?;
                // Line posterization affects its own original-cache branch.
                let gray = line::prepare_gray(&mut image, line_effect, &line_table);
                line::apply(&mut image, &gray, line_effect);
                drop(gray);
                working.release(size / 4);
                // Use the same placement order as a screened water boundary.
                overlay = Some(image);
                image = toned;
            }
            if let Some(effect) = leaf_effects
                .as_ref()
                .and_then(|effects| effects.calibrated_standard_water())
            {
                let plan = if mask.is_some() {
                    water_standard::prepare_for_canvas(&image, effect, (x, y), dimensions)?
                } else {
                    water_standard::prepare(&image, effect)?
                };
                let bytes = plan.working_bytes();
                working.charge(bytes)?;
                let (result, shift) = water_standard::apply(&image, plan, (x, y))?;
                image = result;
                working.release(size);
                size = image.pixels().len() as u64;
                working.release(bytes - size);
                x = x.checked_add(shift.0).ok_or(Error::OffsetOverflow)?;
                y = y.checked_add(shift.1).ok_or(Error::OffsetOverflow)?;
            }
            if let Some((effect, reflection, posterization)) =
                leaf_effects.as_ref().and_then(|effects| {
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
                if gray_after_water {
                    expression::continuous_gray(&mut image);
                }
                // Reapply the same mask rule when screening the expanded
                // watercolor at its new canvas origin.
                if mask_applied_before_effect
                    && leaf_effects
                        .as_ref()
                        .is_some_and(|fx| fx.water_edge().is_some())
                    && let Some(mask) = &mask
                {
                    mask.apply_input(&mut image, (x, y), preview.is_some_and(|p| p.monochrome()));
                }
                if let Some(table) = &posterization {
                    tone::posterize(&mut image, effect.color_source_raw(), table);
                }
                let tone_opacity = if reflection == 1 {
                    layer.opacity() as u32
                } else {
                    256
                };
                // A print raster carries the luminance grid with its
                // backing pixels. Fill layers anchor their grid on canvas.
                let screen_origin = if layer.kind().raw() == 1
                    && effect.dot_shape_raw() == 1
                    && effect.color_source_raw() == 1
                    && leaf_effects
                        .as_ref()
                        .is_some_and(|fx| fx.print_tone().is_some())
                {
                    (0, 0)
                } else {
                    (x, y)
                };
                tone::apply_screen(
                    &mut image,
                    effect,
                    screen_origin,
                    tone_opacity,
                    working,
                    water_preview,
                )?;
                if reflection == 1 {
                    // Reflected opacity already entered density; an
                    // unreflected tone instead uses ordinary output opacity.
                    opacity = 256;
                }
            }
            // Native tone and line extraction consume the original RGB.
            // Expression reduction precedes layer color and border expansion.
            // Line ink paired with a border is reduced before placement.
            // Only the border reflects opacity in its threshold.
            let preview_line_edge = preview.is_some()
                && leaf_effects.as_ref().is_some_and(|e| {
                    e.line().is_some() && e.edge().is_some() && e.tone().is_none()
                });
            if let Some(preview) = preview.filter(|_| !water_preview) {
                if preview_line_edge {
                    preview.apply_before_opacity(&mut image);
                } else {
                    preview.apply(&mut image, &mut opacity);
                }
            }
            if let Some(mut branch) = overlay {
                let mut line_opacity = layer.opacity() as u32;
                if let Some(p) = preview {
                    if water_preview {
                        p.apply_before_opacity(&mut branch);
                    } else {
                        p.apply(&mut branch, &mut line_opacity);
                    }
                }
                colorize_branch(&mut image, color_effect);
                colorize_branch(&mut branch, color_effect);
                color_applied_per_branch = true;
                let output_mask = mask.as_ref().filter(|_| !mask_applied_before_effect);
                let toned = leaf_effects.as_ref().is_some_and(|e| e.tone().is_some());
                if alpha_lock || preview.is_some() {
                    // Place each branch independently. In particular Multiply
                    // must see the base color through holes in the screen.
                    place_normal(
                        target,
                        dimensions,
                        &image,
                        (x, y),
                        opacity,
                        output_mask,
                        mode,
                        alpha_lock,
                    );
                    if toned {
                        place_line_overlay(
                            target,
                            dimensions,
                            &branch,
                            original_origin,
                            (0, 0),
                            output_mask,
                            LineBlend::Multiply {
                                alpha_lock,
                                opacity: line_opacity,
                            },
                        );
                    } else {
                        place_normal(
                            target,
                            dimensions,
                            &branch,
                            original_origin,
                            line_opacity,
                            output_mask,
                            mode,
                            alpha_lock,
                        );
                    }
                    working.release(size);
                    working.release(branch.pixels().len() as u64);
                    if let Some(mask) = mask {
                        working.release(mask.charged);
                    }
                    *count += 1;
                    return Ok(());
                }
                if let Some(mask) = output_mask {
                    mask.apply_to_source(&mut image, (x, y));
                    mask_applied_before_effect = true;
                }
                let dimensions = (image.width(), image.height());
                let mut pixels = image.into_pixels();
                place_line_overlay(
                    &mut pixels,
                    dimensions,
                    &branch,
                    original_origin,
                    (x, y),
                    output_mask,
                    if toned {
                        LineBlend::Multiply {
                            alpha_lock: false,
                            opacity: 256,
                        }
                    } else {
                        LineBlend::Normal
                    },
                );
                image = RasterImage::from_pixels(
                    dimensions.0,
                    dimensions.1,
                    PixelFormat::Rgba8,
                    pixels,
                )?;
                working.release(branch.pixels().len() as u64);
            }
            // A standalone tone is colored after generation; combined line/tone
            // has already colored its two branches separately.
            if !color_applied_per_branch {
                colorize_branch(&mut image, color_effect);
            }
            if let Some(effect) = database
                .layer_effects(*id, self.limits())?
                .and_then(|effects| effects.calibrated_edge())
                // With reflected opacity below the monochrome cutoff the
                // border disappears, but the independent line remains.
                .filter(|_| {
                    !(preview_line_edge && preview.is_some_and(|p| p.suppresses_border(opacity)))
                })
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
                // A clipping base defers opacity to the completed group. On
                // the clipped layer CSP attenuates the unreflected border
                // and original ink independently against the same base.
                // A monochrome preview binarizes the border before a
                // soft output mask attenuates the border and ink separately.
                let mono_output_mask = mask.as_ref().filter(|_| {
                    !mask_applied_before_effect && preview.is_some_and(|p| p.monochrome())
                });
                let separate_line = preview_line_edge && opacity != 256
                    || alpha_lock && leaf_effects.as_ref().is_some_and(|e| e.line().is_some());
                if separate_line
                    || mono_output_mask.is_some()
                    || effect.opacity_reflection_raw() == Some(0)
                        && opacity != 256
                        && mask.is_none()
                {
                    let mut underlay = if separate_line {
                        edge::line_underlay(&image, effect, halo)?
                    } else {
                        edge::underlay(&image, effect, halo)?
                    };
                    if mono_output_mask.is_some() {
                        expression::quantize_edge(&mut underlay);
                    }
                    let offset = (
                        x.checked_sub(i64::from(halo))
                            .ok_or(Error::OffsetOverflow)?,
                        y.checked_sub(i64::from(halo))
                            .ok_or(Error::OffsetOverflow)?,
                    );
                    place_normal(
                        target,
                        dimensions,
                        &underlay,
                        offset,
                        opacity,
                        if separate_line {
                            mask.as_ref().filter(|_| !mask_applied_before_effect)
                        } else {
                            mono_output_mask
                        },
                        mode,
                        alpha_lock,
                    );
                    working.release(expanded_size);
                } else {
                    let branch_mask = mask
                        .as_ref()
                        .filter(|_| {
                            !mask_applied_before_effect
                                && (effect.opacity_reflection_raw() == Some(0)
                                    || leaf_effects.as_ref().is_some_and(|e| e.line().is_some()))
                        })
                        .map(|m| (m, (x, y)));
                    image = edge::expand_with_mask(&image, effect, halo, branch_mask)?;
                    mask_applied_before_effect |= branch_mask.is_some();
                    if preview.is_some_and(|p| p.monochrome()) {
                        expression::quantize_edge(&mut image);
                    }
                    working.release(size);
                    size = expanded_size;
                    x = x
                        .checked_sub(i64::from(halo))
                        .ok_or(Error::OffsetOverflow)?;
                    y = y
                        .checked_sub(i64::from(halo))
                        .ok_or(Error::OffsetOverflow)?;
                }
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
                        texture::apply(target, dimensions, &image, (x, y), effect, texture_frame);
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

    // Comic frame folders store the clipping contour as vector geometry.
    // The frame border is painted above its children. Include its outer
    // half in the mask so it survives isolation of the folder.
    fn frame_mask(
        &mut self,
        db: &Database,
        layer: &Layer,
        (w, h): (u32, u32),
        working: &mut WorkingSet,
        borders: &mut Vec<(frame::Border, [u8; 4])>,
    ) -> Result<Option<Mask>> {
        let id = layer.id();
        let invalid = || Error::UnsupportedRender {
            layer_id: Some(id),
            reason: "unsupported comic frame contour".into(),
        };
        let sources = db.vector_data_sources(id, self.limits())?;
        let [source] = sources.as_slice() else {
            return Err(invalid());
        };
        let vector = self.read_vector(db, source, self.limits())?;
        // The frame is vector geometry in mask space. Offscreen offsets
        // place the cached bitmap only and must not cancel a moved mask.
        let query = if ["LayerMaskOffsetX", "LayerMaskOffsetY"]
            .iter()
            .all(|c| db.schema().has_column("Layer", c))
        {
            "SELECT LayerOffsetX+coalesce(LayerMaskOffsetX,0),LayerOffsetY+coalesce(LayerMaskOffsetY,0) FROM Layer WHERE MainId=?1"
        } else {
            "SELECT LayerOffsetX,LayerOffsetY FROM Layer WHERE MainId=?1"
        };
        let (x, y): (i32, i32) = db
            .connection()
            .query_row(query, [id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        // Monochrome comic frames use their own expression controls.
        // White-only output drops black ink but retains the clipping path.
        let white_only = [
            "ComicFrameColorTypeIndex",
            "ComicFrameColorTypeBlackChecked",
            "ComicFrameColorTypeWhiteChecked",
        ]
        .iter()
        .all(|col| db.schema().has_column("Layer", col))
            && db.connection().query_row(
                "SELECT coalesce(ComicFrameColorTypeIndex=2 AND ComicFrameColorTypeBlackChecked=0
                    AND ComicFrameColorTypeWhiteChecked=1,0) FROM Layer WHERE MainId=?1",
                [id],
                |r| r.get::<_, bool>(0),
            )?;
        let charged = u64::from(w) * u64::from(h);
        let mut mask = if layer.visibility_flags() & 2 != 0 {
            working.charge(charged * 2)?;
            Some(tiny_skia::Mask::new(w, h).ok_or_else(invalid)?)
        } else {
            None
        };
        if vector.stroke_count() == 0 {
            return Err(invalid());
        }
        for stroke in vector.strokes() {
            if stroke.curve_kind() != Some(crate::VectorCurveKind::Straight)
                || stroke.kind() != Some(crate::VectorStrokeKind::Frame)
                || !stroke.is_closed()
                || stroke.point_count() < 3
            {
                return Err(invalid());
            }
            let mut path = tiny_skia::PathBuilder::new();
            let mut corners = [[0.; 2]; 4];
            for (i, p) in stroke.points().enumerate() {
                let v = p.position().ok_or_else(invalid)?;
                if let Some(point) = corners.get_mut(i) {
                    *point = [v.x() + f64::from(x), v.y() + f64::from(y)];
                }
                let (a, b) = ((v.x() + f64::from(x)) as f32, (v.y() + f64::from(y)) as f32);
                if !a.is_finite() || !b.is_finite() || a.abs().max(b.abs()) > 1e7 {
                    return Err(invalid());
                }
                if i == 0 {
                    path.move_to(a, b)
                } else {
                    path.line_to(a, b)
                }
            }
            path.close();
            let path = path.finish().ok_or_else(invalid)?;
            let style = stroke.style().ok_or_else(invalid)?;
            let radius = style.brush_radius().ok_or_else(invalid)?;
            if !(0.0..=256.).contains(&radius) {
                return Err(invalid());
            }
            // An unresolved fill leaves the mask empty when the paired
            // outline still resolves. If both references are lost, retain
            // the geometry for recovery instead of dropping the whole panel.
            if let Some(fill @ 1..) = style.fill_style_id()
                && matches!(style.frame_paint_flags(), Some(0x120 | 0x130))
                && ["CanvasId", "MainId"].iter().all(|col| {
                    db.schema().has_column("FillStyle", col)
                        && db.schema().has_column("BrushStyle", col)
                })
                && !db.connection().query_row(
                    "SELECT EXISTS(SELECT 1 FROM FillStyle WHERE CanvasId=?1 AND MainId=?2)",
                    (source.canvas_id(), fill),
                    |row| row.get::<_, bool>(0),
                )?
            {
                let mut brush = style.brush_id();
                // A fill-only outer frame may carry the pen on the inner
                // frame. Both masks then clip the artwork, including siblings.
                if style.frame_paint_flags() == Some(0x120)
                    && let Some(child) = layer.first_child_id()
                    && let [inner] = db.vector_data_sources(child, self.limits())?.as_slice()
                    && inner.canvas_id() == source.canvas_id()
                    && let Some(pen) = self
                        .read_vector(db, inner, self.limits())?
                        .strokes()
                        .next()
                        .and_then(|s| s.style())
                    && pen.frame_paint_flags() == Some(0x130)
                    && pen.fill_style_id() == Some(fill)
                {
                    brush = pen.brush_id();
                }
                if brush != 0
                    && db.connection().query_row(
                        "SELECT EXISTS(SELECT 1 FROM BrushStyle WHERE CanvasId=?1 AND MainId=?2)",
                        (source.canvas_id(), brush),
                        |row| row.get::<_, bool>(0),
                    )?
                {
                    continue;
                }
            }
            // A fill-only frame can retain the previous pen and radius.
            // Only an enabled outline extends the clipping contour.
            if radius > 0. && style.frame_paint_flags() != Some(0x120) {
                if style.opacity() != 1. {
                    return Err(invalid());
                }
                let line = path
                    .stroke(
                        &tiny_skia::Stroke {
                            width: 2. * radius as f32,
                            ..Default::default()
                        },
                        1.,
                    )
                    .ok_or_else(invalid)?;
                let c = style.main_color();
                if white_only && [c.red_8bit(), c.green_8bit(), c.blue_8bit()] == [0; 3] {
                    // The suppressed outline still removes its entire width
                    // from the interior, including the half inside the path.
                    let Some(mask) = mask.as_mut() else { continue };
                    mask.fill_path(
                        &path,
                        tiny_skia::FillRule::Winding,
                        false,
                        tiny_skia::Transform::identity(),
                    );
                    mask.invert();
                    mask.fill_path(
                        &line,
                        tiny_skia::FillRule::Winding,
                        false,
                        tiny_skia::Transform::identity(),
                    );
                    mask.invert();
                    continue;
                }
                let line = if stroke.point_count() == 4
                    && let Some(quad) = frame::Quad::legacy(corners, radius)
                {
                    frame::Border::Quad(quad)
                } else {
                    frame::Border::Path(line)
                };
                if let Some(mask) = mask.as_mut() {
                    line.paint(mask);
                }
                borders.push((line, [c.red_8bit(), c.green_8bit(), c.blue_8bit(), 255]));
            }
            if let Some(mask) = mask.as_mut() {
                mask.fill_path(
                    &path,
                    tiny_skia::FillRule::Winding,
                    false,
                    tiny_skia::Transform::identity(),
                );
            }
        }
        let Some(mask) = mask else { return Ok(None) };
        let image = RasterImage::from_pixels(w, h, PixelFormat::Gray8, mask.data().to_vec())?;
        working.release(charged);
        Ok(Some(Mask {
            image,
            charged,
            offset: (0, 0),
            outside: 0,
            sparse_line_tiles: None,
        }))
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
        // Keep the conservative reservation until decoding confirms Gray8.
        // Nested groups retain only one channel per live mask.
        let retained = image.pixels().len() as u64;
        working.release(charged.checked_sub(retained).ok_or(Error::OffsetOverflow)?);
        charged = retained;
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

/// CSP retains the pass-through selector when a folder effect is enabled,
/// but isolates the child composite before applying a boundary or tone.
/// Layer color alone leaves pass-through active and has no isolated pixels to map.
fn effective_mode(database: &Database, layer: &Layer, limits: Limits) -> Result<i64> {
    let mode = layer.blend_mode().raw();
    if layer.is_folder()
        && mode == 30
        && database
            .layer_effects(layer.id(), limits)?
            .is_some_and(|fx| fx.active() == Some(true))
    {
        return Ok(0);
    }
    Ok(mode)
}

// Effect families opt in separately to these measured folder mask, mode and
// opacity states, without changing the general layer-kind policy.
fn calibrated_folder_effect_context(database: &Database, layer: &Layer) -> Result<bool> {
    if !layer.is_folder() || layer.is_clipped() {
        return Ok(false);
    }
    if layer.kind().raw() == 0
        && layer.visibility_flags() & 2 == 0
        && layer.masking_flags() == 32
        && matches!(layer.blend_mode().raw(), 0 | 30)
        && matches!(layer.opacity(), 128 | 256)
    {
        return Ok(true);
    }
    let masked_default = layer.kind().raw() == 2
        && layer.visibility_flags() & 2 != 0
        && matches!(layer.blend_mode().raw(), 0 | 30)
        && matches!(layer.opacity(), 128 | 256);
    if !masked_default
        && (!matches!(layer.blend_mode().raw(), 0 | 2)
            || !matches!(layer.opacity(), 1 | 127 | 255 | 256))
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

fn is_stream_line(database: &Database, layer: &Layer) -> Result<bool> {
    Ok(layer.kind().raw() == 2
        && !layer.is_folder()
        && database.schema().has_column("Layer", "StreamLineIndex")
        && database.connection().query_row(
            "SELECT coalesce(StreamLineIndex,0)>0 FROM Layer WHERE MainId=?1",
            [layer.id()],
            |r| r.get::<_, bool>(0),
        )?)
}

fn default_material_reduction(database: &Database, layer: &Layer) -> Result<bool> {
    if layer.kind().raw() != 0 || layer.is_folder() {
        return Ok(false);
    }
    default_material_reduction_fields(database, layer.id())
}

fn default_material_reduction_fields(database: &Database, layer_id: i64) -> Result<bool> {
    Ok(material_threshold(database, layer_id)?.is_some())
}

fn material_threshold(database: &Database, layer_id: i64) -> Result<Option<u8>> {
    for column in ["DrawToRenderOffscreenType", "UsePreviewColorType"] {
        if !database.schema().has_column("Layer", column) {
            return Ok(None);
        }
    }
    let state: (Value, Value) = database.connection().query_row(
        "SELECT DrawToRenderOffscreenType, UsePreviewColorType FROM Layer WHERE MainId = ?1",
        [layer_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if state != (Value::Integer(20), Value::Integer(1)) {
        return Ok(None);
    }
    let mut threshold = 128;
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
            return Ok(None);
        }
        let value: Value = database.connection().query_row(
            &format!("SELECT {column} FROM Layer WHERE MainId = ?1"),
            [layer_id],
            |row| row.get(0),
        )?;
        if column == "PreviewColorTypeThresholdImage" && value == Value::Integer(0x7f7f7f7f) {
            threshold = 127;
        } else if value != Value::Integer(expected) {
            return Ok(None);
        }
    }
    // These fields identify the measured default reduction state. Plain
    // material and texture caches already contain it; line extraction instead
    // reads the unreduced cache and thresholds its completed output.
    Ok(Some(threshold))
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

fn is_text_object(database: &Database, layer: &Layer) -> Result<bool> {
    if !database.schema().has_column("Layer", "TextLayerString")
        || !database
            .schema()
            .has_column("Layer", "DrawToRenderOffscreenType")
    {
        return Ok(false);
    }
    Ok(database.connection().query_row(
        "SELECT coalesce(DrawToRenderOffscreenType,0)=40 AND TextLayerString IS NOT NULL FROM Layer WHERE MainId=?1",
        [layer.id()], |row| row.get(0),
    )?)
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

fn require_inactive_effect_flags(database: &Database, layer_id: i64, legacy: bool) -> Result<()> {
    for column in ["LayerEffectAttached", "LayerEffectHas1_0_19"] {
        if !database.schema().has_column("Layer", column) {
            if column == "LayerEffectAttached" || legacy {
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

/// A normal raster base and multiple clipped siblings at full or half opacity. Each
/// effect is evaluated on its own raster before painting into the locked
/// alpha of the base. Validate every visible member, including interior siblings.
fn default_raster_stack(
    database: &Database,
    document: &Document,
    ids: &[i64],
    limits: Limits,
) -> Result<bool> {
    for &id in ids {
        let Some(layer) = document.layer(id) else {
            return Ok(false);
        };
        if !layer.is_visible() {
            continue;
        }
        if layer.is_folder()
            || layer.kind().raw() != 1
            || layer.visibility_flags() & 2 != 0
            || layer.masking_flags() != 0
            || layer.blend_mode().raw() != 0
            || !matches!(layer.opacity(), 128 | 256)
            || expression::read(database, layer)?.is_some()
            || masked_image_effect_range(database, id)?
        {
            return Ok(false);
        }
        let Some(fx) = database.layer_effects(id, limits)? else {
            continue;
        };
        if fx.active() == Some(false) {
            continue;
        }
        let colored_opacity = if layer.is_clipped() { 128 } else { 256 };
        if !single_default_raster_effect(&fx)
            || layer.opacity() != colored_opacity && database.layer_color_effect(id)?.is_some()
        {
            return Ok(false);
        }
    }
    Ok(true)
}

// Each raster finishes both its effect and layer color before compositing.
// A second effect on the same raster can require a different branch order.
fn single_default_raster_effect(fx: &crate::LayerEffects) -> bool {
    if fx.texture().is_some() {
        return false;
    }
    match (fx.edge(), fx.tone(), fx.line()) {
        (Some(_), None, None) => {
            fx.default_raster_boundary()
                && (fx.calibrated_standard_water().is_some()
                    || fx.calibrated_vivid_water().is_some()
                    || fx.calibrated_edge().is_some_and(|e| {
                        e.opacity_reflection_raw() == Some(1) && e.antialias_raw() == Some(1)
                    }))
        }
        (None, Some(_), None) => fx.default_raster_tone(),
        (None, None, Some(_)) => fx.default_raster_line(),
        _ => false,
    }
}

fn default_pair_effects(database: &Database, layer: &Layer, limits: Limits) -> Result<bool> {
    if layer.is_folder()
        || !matches!(layer.opacity(), 128 | 256)
        || layer.masking_flags() != 0
        || layer.blend_mode().raw() != 0
        || !matches!(
            (layer.kind().raw(), layer.visibility_flags()),
            (1, 1) | (3, 3)
        )
        || expression::read(database, layer)?.is_some()
    {
        return Ok(false);
    }
    let color = database.layer_color_effect(layer.id())?.is_some();
    let fx = database.layer_effects(layer.id(), limits)?;
    if layer.kind().raw() == 3 {
        if database
            .layer_mask_raster_source(layer.id())?
            .is_none_or(|m| m.attributes().default_fill() != 0)
        {
            return Ok(false);
        }
    } else {
        let Some(e) = fx.as_ref() else {
            return Ok(false);
        };
        let count = [
            e.edge().is_some(),
            e.tone().is_some(),
            e.line().is_some(),
            color,
        ]
        .into_iter()
        .filter(|x| *x)
        .count();
        if count < 2 || masked_image_effect_range(database, layer.id())? {
            return Ok(false);
        }
    }
    Ok(
        (color || fx.as_ref().is_some_and(|e| e.active() == Some(true)))
            && fx.is_none_or(|e| {
                e.texture().is_none()
                    && (e.line().is_none() || e.default_raster_line())
                    && (e.edge().is_none() || e.default_raster_boundary())
                    && (e.tone().is_none() || e.default_raster_tone())
            }),
    )
}

fn print_companion(database: &Database, layer: &Layer, limits: Limits) -> Result<bool> {
    Ok(plain_raster_clipping_companion(database, layer, limits)?
        || (layer.kind().raw() == 2
            && layer.visibility_flags() == 3
            && layer.blend_mode().raw() == 0
            && layer.opacity() == 256
            && layer.is_clipped()
            && database
                .layer_effects(layer.id(), limits)?
                .is_some_and(|fx| fx.print_tone().is_some_and(|t| t.color_source_raw() != 2))))
}

fn plain_raster_clipping_companion(
    database: &Database,
    layer: &Layer,
    limits: Limits,
) -> Result<bool> {
    Ok(layer.opacity() == 256 && plain_raster_clipping_layer(database, layer, limits)?)
}

fn plain_raster_clipping_layer(database: &Database, layer: &Layer, limits: Limits) -> Result<bool> {
    if layer.is_folder()
        || layer.kind().raw() != 1
        || layer.visibility_flags() & 2 != 0
        || layer.blend_mode().raw() != 0
        || database.layer_color_effect(layer.id())?.is_some()
    {
        return Ok(false);
    }
    Ok(database
        .layer_effects(layer.id(), limits)?
        .is_none_or(|effects| effects.active() == Some(false)))
}

fn frame_folder(layer: &Layer) -> bool {
    layer.kind().raw() == 0 && layer.is_folder() && matches!(layer.masking_flags(), 112 | 114)
}

fn validate_layer(
    database: &Database,
    document: &Document,
    layer: &Layer,
    limits: Limits,
) -> Result<()> {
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
    let unmasked_fill = fill_tone::unmasked(database, layer)?;
    let print_kind = unmasked_fill
        || layer.kind().raw() == 2
        || layer.kind().raw() == 0 && is_image_material(database, layer)?;
    let print_color = print_kind
        && !layer.is_folder()
        && !layer.is_clipped()
        && layer.blend_mode().raw() == 0
        && database
            .layer_effects(layer.id(), limits)?
            .is_some_and(|fx| fx.print_tone().is_some());
    if let Some(effect) = color_effect {
        let colored_fill = layer.kind().raw() == 2
            && database
                .layer_effects(layer.id(), limits)?
                .is_some_and(|fx| fx.active() == Some(false))
            && fill_tone::calibrated(
                database,
                layer,
                document.canvas(layer.canvas_id()).map(|c| c.resolution()),
            )?;
        let folder_color_context = calibrated_folder_effect_context(database, layer)?;
        if effect.enabled_raw() != 1
            || !calibrated_effect_layer_kind(database, layer)?
                && !print_color
                && !colored_fill
                && !(layer.kind().raw() == 0
                    && is_image_material(database, layer)?
                    && layer.blend_mode().raw() == 0
                    && !layer.is_clipped()
                    && layer.masking_flags() == 0
                    && database.layer_effects(layer.id(), limits)?.is_none())
                && !folder_color_context
                && !calibrated_material_color_mono_context(database, layer, limits)?
                && !calibrated_material_color_texture_context(database, layer, limits)?
            || layer.is_folder() && layer.blend_mode().raw() != 0 && !folder_color_context
        {
            return unsupported(id, "layer-color effect state is not calibrated");
        }
    }
    let effects = database.layer_effects(layer.id(), limits)?;
    // A disabled mask leaves ordinary raster pixels. Screen those
    // pixels before applying the layer's multiply blend.
    let disabled_mask_screen = layer.kind().raw() == 3
        && layer.visibility_flags() & 2 == 0
        && layer.masking_flags() == 1
        && layer.blend_mode().raw() == 2
        && !layer.is_folder()
        && !layer.is_clipped()
        && color_effect.is_none()
        && effects.as_ref().is_some_and(|fx| {
            fx.print_tone().is_some_and(|t| t.color_source_raw() == 0)
                && fx.edge().is_none()
                && fx.line().is_none()
                && fx.texture().is_none()
        })
        && database.layer_mask_raster_source(layer.id())?.is_some();
    let fill = effects
        .as_ref()
        .and_then(|effects| effects.calibrated_fill_tone());
    if let Some(screen) = fill
        && !fill_tone::calibrated(
            database,
            layer,
            (screen.dot_shape_raw() == 1 || screen.stored_resolution() >= 600.)
                .then_some(screen.stored_resolution()),
        )?
    {
        return unsupported(id, "specified-density fill primitive is not calibrated");
    }
    let known_inactive_effects = effects
        .as_ref()
        .is_some_and(|effects| effects.active() == Some(false));
    // An unmasked material uses the leaf screening path, which
    // already folds reflected opacity into density before compositing.
    if print_kind
        && layer.opacity() != 256
        && !(layer.kind().raw() == 0
            && print_color
            && layer.masking_flags() == 0
            && layer.visibility_flags() & 2 == 0
            && is_image_material(database, layer)?)
        && effects.as_ref().is_some_and(|fx| {
            fx.print_tone().is_some() && fx.tone_opacity_reflection_raw() == Some(1)
        })
    {
        return unsupported(id, "partially opaque reflected print tone");
    }
    let print_material = (layer.kind().raw() == 2 || print_color || unmasked_fill)
        && (is_image_material(database, layer)?
            || effects
                .as_ref()
                .is_some_and(|fx| fx.print_tone().is_some_and(|t| t.color_source_raw() != 2))
                && database.schema().has_column("Layer", "GradationFillInfo"))
        && effects
            .as_ref()
            .is_none_or(|fx| fx.print_tone().is_some() || fx.active() == Some(false))
        && (layer.blend_mode().raw() == 0
            || layer.blend_mode().raw() == 14 && effects.is_none()
            || layer.blend_mode().raw() == 2
                && (layer.kind().raw() == 2 || unmasked_fill)
                && effects
                    .as_ref()
                    .is_some_and(|fx| fx.print_tone().is_some_and(|t| t.color_source_raw() == 0))
                && !is_image_material(database, layer)?)
        && (!layer.is_clipped()
            || layer.kind().raw() == 2
                && layer.opacity() == 256
                && layer.blend_mode().raw() == 0
                && layer.visibility_flags() == 3
                && !is_image_material(database, layer)?);
    if layer.kind().raw() == 2 && is_image_material(database, layer)? {
        let measured_line = effects.as_ref().is_some_and(|effects| {
            effects.calibrated_line().is_some()
                || effects.calibrated_material_monochrome().is_some()
        }) || calibrated_material_line_tone_context(database, layer, limits)?;
        let measured_texture = calibrated_material_texture_context(database, layer, limits)?;
        if !print_material
            && ((!measured_line && !measured_texture)
                || !matches!(layer.opacity(), 0 | 1 | 17 | 63 | 127 | 128 | 255 | 256))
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
        && fill_tone::calibrated(database, layer, None)?;
    // Genuine Native UI masks couple white outside with masking flag1.
    // Keep this separate from unknown masking words and missing caches.
    let white_raster_mask = layer.kind().raw() == 3
        && !layer.is_folder()
        && layer.visibility_flags() & 2 != 0
        && layer.masking_flags() == 1
        && database
            .layer_mask_raster_source(layer.id())?
            .is_some_and(|source| source.attributes().default_fill() == 1);
    let preview = expression::read(database, layer)?;
    let pair_base = matches!(layer.kind().raw(), 1 | 3)
        && !layer.is_clipped()
        && layer
            .next_sibling_id()
            .and_then(|id| document.layer(id))
            .is_some_and(|other| other.is_visible() && other.is_clipped());
    let pair_effect =
        (layer.is_clipped() || pair_base) && default_pair_effects(database, layer, limits)?;
    let masked_pixels = layer.kind().raw() == 3
        && !layer.is_folder()
        && layer.visibility_flags() & 2 != 0
        && (!layer.is_clipped() || pair_effect)
        && layer.blend_mode().raw() == 0
        && (white_raster_mask
            || layer.masking_flags() == 0
                && database
                    .layer_mask_raster_source(layer.id())?
                    .is_some_and(|source| source.attributes().default_fill() == 0));
    let default_preview = preview.is_some_and(|p| p.default_both_inks())
        && effects.as_ref().is_none_or(|e| {
            e.texture().is_none()
                && (e.line().is_none() || e.default_raster_line())
                && (e.edge().is_none() || e.default_raster_boundary())
                && (e.tone().is_none() || e.default_raster_tone())
        });
    let masked_preview_mix = masked_pixels
        && !white_raster_mask
        && !layer.is_clipped()
        && matches!(layer.opacity(), 128 | 256)
        && default_preview;
    let masked_pixels = masked_pixels && (preview.is_none() || masked_preview_mix);
    let masked_raster = masked_pixels && color_effect.is_none() && effects.is_some();
    let preview_stack = masked_preview_mix
        || layer.kind().raw() == 1
            && !layer.is_clipped()
            && layer.visibility_flags() == 1
            && layer.masking_flags() == 0
            && matches!(layer.opacity(), 128 | 256)
            && default_preview
            && effects.is_some();
    // A matching white mask and default fill cover the canvas outside
    // the cache. The full stack uses the same order for either default.
    let supported_mix = preview_stack
        || pair_effect
        || masked_pixels
            && layer.opacity() == 256
            && effects.as_ref().map_or(color_effect.is_some(), |e| {
                (e.line().is_none() || e.default_raster_line())
                    && e.texture().is_none()
                    && (e.edge().is_none() || e.default_raster_boundary())
                    && (e.tone().is_none() || e.default_raster_tone())
                    && (color_effect.is_some()
                        || e.line().is_some()
                        || e.edge().is_some() && e.tone().is_some())
            });
    let masked_source = masked_raster && layer.opacity() == 256;
    // Gray extraction reads the masked source or masks the final ink.
    // Width, black fill, detection and posterization keep their ordinary
    // parameter bounds in both orders.
    let masked_line = masked_source
        && effects.as_ref().is_some_and(|effects| {
            effects.calibrated_line().is_some()
                && effects.edge().is_none()
                && effects.tone().is_none()
                && effects.texture().is_none()
        });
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
            let legacy_screen = effects.legacy_print_trailer()
                && effects
                    .print_tone()
                    .is_some_and(|t| t.color_source_raw() == 0)
                && matches!(layer.kind().raw(), 1 | 3)
                && (layer.blend_mode().raw() == 0
                    || layer.kind().raw() == 1
                        && layer.is_clipped()
                        && layer.blend_mode().raw() == 2)
                && !layer.is_folder()
                && color_effect.is_none();
            let legacy_line = effects.legacy_print_trailer()
                && effects.calibrated_line().is_some()
                && (layer.kind().raw() == 1
                    || layer.kind().raw() == 0 && is_image_material(database, layer)?)
                && !layer.is_folder()
                && !layer.is_clipped()
                && layer.visibility_flags() == 1
                && layer.opacity() == 256
                && layer.blend_mode().raw() == 2
                && color_effect.is_none();
            let legacy_edge = effects.legacy_simple_edge().is_some()
                || legacy_line
                || (effects.legacy_print_trailer()
                    && (effects.print_tone().is_some()
                        || effects.calibrated_edge_tone().is_some()));
            let water = effects.calibrated_vivid_water();
            let standard_water = effects.calibrated_standard_water();
            let tone = effects.calibrated_tone();
            let ordinary_pixels = layer.kind().raw() == 1
                && !layer.is_folder()
                && layer.visibility_flags() & 2 == 0
                && layer.masking_flags() == 0
                && layer.blend_mode().raw() == 0
                && !masked_image_effect_range(database, layer.id())?;
            let plain_raster = ordinary_pixels && !layer.is_clipped() && layer.opacity() == 256;
            let density_raster =
                !layer.is_clipped() && tone.is_some_and(|t| t.raster_density_screen());
            let colored_clipped_effect = ordinary_pixels
                && layer.is_clipped()
                && layer.opacity() == 128
                && color_effect.is_some()
                && preview.is_none()
                && single_default_raster_effect(effects);
            let single_raster_effect = ordinary_pixels
                && color_effect.is_none()
                && matches!(layer.opacity(), 128 | 256)
                && effects.edge().is_none()
                && (((density_raster || effects.default_raster_tone())
                    && effects.line().is_none())
                    || (effects.default_raster_line() && effects.tone().is_none()));
            // A fully opaque, unclipped balloon or text object has no layer
            // opacity to reflect. Stroke its rasterized shape like a plain leaf.
            let object_edge = layer.kind().raw() == 0
                && !layer.is_folder()
                && !layer.is_clipped()
                && layer.opacity() == 256
                && layer.blend_mode().raw() == 0
                && layer.masking_flags() == 0
                && layer.visibility_flags() == 1
                && edge.is_some()
                && tone.is_none()
                && color_effect.is_none()
                && preview.is_none()
                && effects.line().is_none()
                && effects.texture().is_none()
                && ((database
                    .schema()
                    .has_column("Layer", "VectorNormalBalloonIndex")
                    && database.connection().query_row(
                        "SELECT coalesce(VectorNormalBalloonIndex,0)>0 FROM Layer WHERE MainId=?1",
                        [layer.id()],
                        |r| r.get::<_, bool>(0),
                    )?)
                    || is_text_object(database, layer)?);
            if edge.is_some_and(|edge| edge.opacity_reflection_raw() == Some(0))
                && !object_edge
                && !(layer.is_folder()
                    && layer.opacity() == 256
                    && calibrated_folder_effect_context(database, layer)?)
                && !masked_source
                && !(plain_raster && color_effect.is_some() && tone.is_none() && preview.is_none())
                && (!ordinary_pixels
                    || !matches!(layer.opacity(), 128 | 256)
                    || color_effect.is_some())
            {
                return unsupported(id, "unreflected edge layer context is not calibrated");
            }
            let toned_standard_context = effects.calibrated_standard_tone().is_some();
            let default_boundary_tone = effects.edge().is_some() && effects.default_raster_tone();
            let new_raster_context = default_boundary_tone
                || effects.raster_trailer()
                    && (tone.is_some()
                        || effects.calibrated_line().is_some()
                        || effects.default_raster_line());
            // Mask order is independent of the selected dot. Keep the
            // circular-only constraint for combined and folder effects.
            let masked_print = masked_source
                && effects
                    .print_tone()
                    .is_some_and(|t| t.color_source_raw() == 0 && t.dot_shape_raw() == 1)
                && effects.edge().is_none()
                && effects.line().is_none()
                && effects.texture().is_none();
            let masked_tone = masked_source
                && tone.is_some()
                && (effects.default_raster_screen() || masked_print)
                && effects.edge().is_none()
                && effects.line().is_none();
            let masked_density = masked_raster
                && layer.opacity() == 128
                && tone.is_some_and(|t| {
                    t.stored_resolution() == 72.0
                        && t.raster_density_screen()
                        && t.dot_position() == [0.; 2]
                })
                && effects.edge().is_none()
                && effects.line().is_none()
                && effects.texture().is_none();
            let folder_mix = layer.is_folder()
                && matches!(layer.blend_mode().raw(), 0 | 30)
                && matches!(layer.opacity(), 128 | 256)
                && effects.line().is_none()
                && effects.texture().is_none()
                && (effects.edge().is_none() || effects.default_raster_boundary())
                && (effects.tone().is_none() || effects.default_raster_tone())
                && calibrated_folder_effect_context(database, layer)?;
            let default_folder_tone = effects.default_raster_tone()
                && effects.line().is_none()
                && (folder_mix
                    || effects.edge().is_none()
                        && color_effect.is_none()
                        && calibrated_folder_effect_context(database, layer)?);
            if new_raster_context
                && !print_material
                && !default_folder_tone
                && !single_raster_effect
                && !colored_clipped_effect
                && !plain_raster
                && !masked_line
                && !masked_tone
                && !masked_density
                && !supported_mix
            {
                return unsupported(id, "default raster effect context is not calibrated");
            }
            if !default_boundary_tone
                && (effects.calibrated_edge_tone().is_some() || toned_standard_context)
            {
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
                    return unsupported(id, "combined boundary/tone context is not calibrated");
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
                && !supported_mix
            {
                return unsupported(id, "line/tone layer context is not calibrated");
            }
            if !print_material
                && tone.is_some_and(|effect| effect.dot_position() != [0.0; 2])
                && (layer.is_folder()
                    || layer.kind().raw() != 1
                    || layer.visibility_flags() & 2 != 0
                    || layer.blend_mode().raw() != 0
                    || layer.is_clipped()
                    || effects.tone_posterization_enabled_raw() != Some(0)
                        && color_effect.is_none()
                        && !single_raster_effect)
            {
                return unsupported(id, "positioned tone layer context is not calibrated");
            }
            if tone.is_some()
                && effects.tone_posterization_enabled_raw() == Some(1)
                && !masked_density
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
                && !print_material
                && !masked_density
                && (layer.is_folder()
                    || layer.kind().raw() != 1
                    || layer.visibility_flags() & 2 != 0
                    || layer.blend_mode().raw() != 0
                    || layer.is_clipped())
            {
                return unsupported(id, "unreflected tone layer context is not calibrated");
            }
            let masked_pixel_tone = masked_print
                || tone.is_some_and(|effect| {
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
            let colored_pixel_tone = plain_raster
                && (effects.default_raster_line()
                    || effects
                        .print_tone()
                        .is_some_and(|t| t.color_source_raw() != 2))
                || line_tone.is_some()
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
            let line = effects
                .calibrated_line()
                .or(monochrome)
                .or(effects.boundary_line_overlay());
            if effects.edge().is_some()
                && line.is_some()
                && (!(plain_raster || supported_mix)
                    || (edge.is_none() && standard_water.is_none() && water.is_none()))
            {
                return unsupported(id, "unmeasured boundary and line context");
            }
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
                let geometry = if legacy_line {
                    material_line::converted_bounds(database, layer.id())?
                } else if monochrome.is_some() {
                    material_line::monochrome_bounds(database, layer.id(), layer.canvas_id())?
                        .map(material_line::Stencil::Rect)
                } else {
                    material_line::bounds(database, layer.id(), layer.canvas_id())?
                        .map(material_line::Stencil::Rect)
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
                    || layer.kind().raw() != 1
                        && !material_line
                        && !material_line_tone
                        && !masked_line
                        && !supported_mix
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
            let folder_tone_context = default_folder_tone
                || tone.is_some_and(|effect| {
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
                && !print_material
                && !print_color
                && !disabled_mask_screen
                && !legacy_screen
                && !folder_tone_context
            {
                return unsupported(id, "tone layer kind is not calibrated");
            }
            let folder_boundary_context =
                (edge.is_some() || water.is_some() || standard_water.is_some())
                    && (folder_mix
                        || color_effect.is_none()
                            && calibrated_folder_effect_context(database, layer)?);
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
                && (matches!(layer.opacity(), 1 | 127 | 255 | 256)
                    || (ordinary_pixels && layer.opacity() == 128 && color_effect.is_none()))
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
                && !supported_mix
                && !calibrated_material_standard_texture_context(database, layer, limits)?
            {
                return unsupported(id, "standard water-edge layer kind is not calibrated");
            }
            let leaf_vivid_context = water.is_some()
                && !layer.is_folder()
                && (color_effect.is_none() || plain_raster && effects.default_raster_boundary())
                && matches!(layer.blend_mode().raw(), 0 | 2)
                && (matches!(layer.opacity(), 1 | 127 | 255 | 256)
                    || (ordinary_pixels && layer.opacity() == 128 && color_effect.is_none()))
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
                    && fill.is_none()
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
                && !supported_mix
                && !masked_line
                && !single_raster_effect
                && !colored_clipped_effect
                && !colored_raster_edge
                && !colored_circle_tone_context
                && !folder_boundary_context
                && !object_edge
                && !disabled_mask_screen
                && !legacy_screen
                && !legacy_line
                && !print_material
                && !print_color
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
                && !(layer.blend_mode().raw() == 2
                    && fill.is_some_and(|t| t.stored_resolution() >= 600.))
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
                    if legacy_edge
                        && matches!(column, "LayerEffectHas1_0_19" | "LayerEffectEdgeNewRender")
                    {
                        continue;
                    }
                    return unsupported(id, "edge-effect metadata is absent");
                }
                let value: Value = database.connection().query_row(
                    &format!("SELECT {column} FROM Layer WHERE MainId = ?1"),
                    [layer.id()],
                    |row| row.get(0),
                )?;
                if legacy_edge
                    && matches!(column, "LayerEffectHas1_0_19" | "LayerEffectEdgeNewRender")
                    && value == Value::Null
                {
                    continue;
                }
                // Native standard water, tone, texture and line-only saves leave this older
                // edge flag NULL, while retaining their own active payloads.
                if (standard_water.is_some()
                    || edge.is_some_and(|e| e.opacity_reflection_raw() == Some(0))
                    || edge.is_some() && preview.is_some_and(|p| p.monochrome())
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
        require_inactive_effect_flags(
            database,
            layer.id(),
            effects.as_ref().is_some_and(|fx| fx.legacy_print_trailer()),
        )?;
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
    // Bit 2 toggles the editing ruler, which is not part of canvas output.
    // A normal folder may carry the shared ruler scope even when
    // the actual manager is attached to a child layer.
    let shared_folder = matches!(layer.kind().raw(), 0 | 2) && layer.is_folder();
    let ruler_visible = if !frame_folder(layer)
        && layer.visibility_flags() & 4 != 0
        && (matches!(layer.kind().raw(), 1 | 3) || shared_folder)
    {
        let manager =
            !shared_folder && database.schema().has_column("Layer", "SpecialRulerManager");
        let range = database.schema().has_column("Layer", "RulerRange");
        let query = match (manager, range) {
            (true, true) => {
                "SELECT coalesce(SpecialRulerManager,0)>0 OR coalesce(RulerRange,0)=2 FROM Layer WHERE MainId=?1"
            }
            (false, true) => "SELECT coalesce(RulerRange,0)=2 FROM Layer WHERE MainId=?1",
            (true, false) => "SELECT coalesce(SpecialRulerManager,0)>0 FROM Layer WHERE MainId=?1",
            (false, false) => return unsupported(id, "unknown visibility/folder flags"),
        };
        database
            .connection()
            .query_row(query, [layer.id()], |r| r.get::<_, bool>(0))?
    } else {
        false
    };
    let visibility_mask = if ruler_visible || frame_folder(layer) {
        7
    } else {
        3
    };
    if layer.visibility_flags() & !visibility_mask != 0 || layer.folder_flags() & !folder_flags != 0
    {
        return unsupported(id, "unknown visibility/folder flags");
    }
    if layer.clip_flags() & !1 != 0 {
        return unsupported(id, "unknown clipping flags");
    }
    if !(frame_folder(layer)
        || matches!(layer.masking_flags(), 0 | 32)
        || white_raster_mask
        || disabled_mask_screen
        || matches!(
            (layer.kind().raw(), layer.is_folder(), layer.masking_flags()),
            (2, true, 34) | (3, false, 2)
        ) && layer.visibility_flags() & 2 != 0
            && database
                .layer_mask_raster_source(layer.id())?
                .is_some_and(|m| m.attributes().default_fill() <= 1)
        || layer.is_folder()
            && layer.kind().raw() == 2
            && layer.masking_flags() == 33
            && database
                .layer_mask_raster_source(layer.id())?
                .is_some_and(|m| m.attributes().default_fill() == 1)
        || layer.is_folder()
            && layer.masking_flags() == 34
            && layer.visibility_flags() & 2 == 0
            && database.layer_mask_raster_source(layer.id())?.is_none()
        || (layer.kind().raw() == 1
            || layer.kind().raw() == 0
                && (is_image_material(database, layer)? || is_text_object(database, layer)?))
            && layer.masking_flags() == 1
            && layer.visibility_flags() & 2 == 0
            && database.layer_mask_raster_source(layer.id())?.is_none()
        || layer.kind().is_correction() && matches!(layer.masking_flags(), 1 | 33)
        || (fill.is_some() || hidden_solid_fill || print_material) && layer.masking_flags() == 1
        || layer.kind().raw() == 2
            && layer.masking_flags() == 1
            && (is_image_material(database, layer)? || is_stream_line(database, layer)?))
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
    // Black-only alpha ramps have no chromatic interpolation. The
    // gradient decoder separately validates every stop and the geometry.
    let inactive_ramp = known_inactive_effects && layer.kind().raw()==2 && !layer.is_folder()
        && !layer.is_clipped() && layer.blend_mode().raw()==0 && layer.visibility_flags()==3
        && database.schema().has_column("Layer","GradationFillInfo")
        && database.schema().has_column("Layer","DrawToRenderOffscreenType")
        && database.connection().query_row("SELECT coalesce(DrawToRenderOffscreenType=60 AND length(GradationFillInfo) BETWEEN 300 AND 65536,0) FROM Layer WHERE MainId=?1",[layer.id()],|r|r.get::<_,bool>(0))?;
    let alpha_gradient = (print_material || inactive_ramp)
        && !is_image_material(database, layer)?
        && database
            .schema()
            .has_column("Layer", "GradationFillColorMixingInfo")
        && database.connection().query_row(
            "SELECT coalesce(GradationFillColorMixingInfo,0)=1 FROM Layer WHERE MainId=?1",
            [layer.id()],
            |r| r.get::<_, bool>(0),
        )?;
    if !alpha_gradient {
        require_neutral(
            database,
            "Layer",
            layer.id(),
            &["GradationFillColorMixingInfo"],
            id,
        )?;
    }
    require_neutral(
        database,
        "Layer",
        layer.id(),
        &["UsePreviewMaskColorType"],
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
    let masked_folder = layer.is_folder()
        && layer.visibility_flags() & 2 != 0
        && matches!(layer.blend_mode().raw(), 0 | 30)
        && matches!(layer.opacity(), 128 | 256)
        && (boundary_active || color_effect.is_some())
        && calibrated_folder_effect_context(database, layer)?;
    // A monochrome material with no additional effect can retain
    // the masked-image range. The mask still clips the sampled ink.
    let masked_reduction = print_material
        && layer.kind().raw() == 2
        && effects.is_none()
        && color_effect.is_none()
        && layer.visibility_flags() == 3
        && default_material_reduction_fields(database, layer.id())?;
    if !((masked_image_tone
        || masked_reduction
        || masked_folder
        || supported_mix
        || masked_line
        || masked_range_edge
        || masked_range_standard
        || masked_range_vivid
        || masked_range_material_gray
        || masked_range_material_mono)
        && masked_image_effect_range(database, layer.id())?)
    {
        require_neutral(database, "Layer", layer.id(), &["EffectRangeType"], id)?;
    }
    if preview.is_some() {
        if layer.kind().raw() == 3
            && (layer.is_clipped()
                || (boundary_active || color_effect.is_some()) && !masked_preview_mix
                || !matches!(layer.opacity(), 128 | 256)
                || layer.masking_flags() != 0
                || database
                    .layer_mask_raster_source(layer.id())?
                    .is_none_or(|m| m.attributes().default_fill() != 0))
        {
            return unsupported(id, "masked raster expression is not calibrated");
        }
        if layer.is_clipped()
            && (boundary_active || color_effect.is_some() || !matches!(layer.opacity(), 128 | 256))
        {
            return unsupported(id, "clipped raster expression is not calibrated");
        }
        if boundary_active
            && !preview_stack
            && !effects.as_ref().is_some_and(|e| {
                let active = [e.edge().is_some(), e.tone().is_some(), e.line().is_some()];
                active.into_iter().filter(|enabled| *enabled).count() == 1
                    && (e.calibrated_edge().is_some()
                        || e.calibrated_tone().is_some()
                        || e.calibrated_line().is_some())
            })
        {
            return unsupported(id, "combined raster expression is not calibrated");
        }
    } else if !default_material_reduction(database, layer)?
        && !(print_material
            && (effects.is_none()
                || known_inactive_effects
                || effects.as_ref().is_some_and(|fx| {
                    fx.print_tone()
                        .is_some_and(|t| t.color_source_raw() == 0 && t.dot_shape_raw() == 1)
                }))
            && is_image_material(database, layer)?
            && default_material_reduction_fields(database, layer.id())?)
    {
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

// Quadratic splines per channel with fixed black and white
// endpoints. Retain word precision between the channel and master passes.
struct CurveSegment {
    start: u16,
    output: f64,
    slope: f64,
}

struct CurveWords(Vec<CurveSegment>);

impl CurveWords {
    fn identity() -> Self {
        Self(vec![CurveSegment {
            start: 0,
            output: 0.0,
            slope: 65535.0 / 65536.0,
        }])
    }

    #[cfg(test)]
    fn single_control(x: u16, y: u16) -> Self {
        Self::sample(&[[0., 0.], [f64::from(x), f64::from(y)], [65535., 65535.]])
    }

    fn sample(points: &[[f64; 2]]) -> Self {
        // Each interior control contributes one quadratic span. Adjacent
        // spans meet at the midpoint between their two control points.
        let runs = 32 * (points.len() - 2);
        let mut segments = Vec::with_capacity(runs);
        let mut left = points[0];
        for i in 1..=runs {
            let mut right = quadratic_spline(points, i as f64 / runs as f64);
            right[0] *= 65536.0 / 65535.0;
            // Input spans 65536 slots. Snap only the start of each run.
            // Keep the geometric slope even when the endpoints round in
            // opposite directions. A run can cover no integer inputs.
            if right[0].round() > left[0].round() {
                segments.push(CurveSegment {
                    start: left[0].round() as u16,
                    output: left[1],
                    slope: (right[1] - left[1]) / (right[0] - left[0]),
                });
            }
            left = right;
        }
        Self(segments)
    }

    fn from_curve(curve: &CorrectionCurve) -> Option<Self> {
        let points = curve.points();
        let black = points.first()?.output_raw();
        // A lifted black point on a rising quadratic changes the initial
        // output, not the number of sampled segments. Keep other endpoint
        // configurations on the general spline path.
        if points.last()?.output_raw() != u16::MAX
            || (black != 0 && (points.len() != 3 || points[1].output_raw() < black))
        {
            return None;
        }
        if points.len() == 2 {
            return Some(Self::identity());
        }
        let mut controls = vec![[0., f64::from(black)]];
        for p in &points[1..points.len() - 1] {
            controls.push([f64::from(p.input_raw()), f64::from(p.output_raw())]);
        }
        controls.push([65535., 65535.]);
        Some(Self::sample(&controls))
    }

    fn apply(&self, input: u16) -> u16 {
        let i = self.0.partition_point(|segment| segment.start <= input);
        let segment = &self.0[i - 1];
        let delta = f64::from(input - segment.start);
        (segment.output + delta * segment.slope).round() as u16
    }

    fn after(&self, channel: &Self) -> [u8; 256] {
        std::array::from_fn(|byte| {
            let intermediate = channel.apply(byte as u16 * 257);
            (self.apply(intermediate) >> 8) as u8
        })
    }

    fn compose(curves: &[CorrectionCurve; 4]) -> Option<[[u8; 256]; 3]> {
        let [master, red, green, blue] = curves;
        let master = Self::from_curve(master)?;
        Some([
            master.after(&Self::from_curve(red)?),
            master.after(&Self::from_curve(green)?),
            master.after(&Self::from_curve(blue)?),
        ])
    }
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
                    *output =
                        (transforms[0].apply(intermediate).round() / 256.0).clamp(0.0, 255.0) as u8;
                }
            }
        }
        Correction::ToneCurve { channels } => {
            if let Some(composed) = CurveWords::compose(channels) {
                return Ok(Some(composed));
            }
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
            gamma * if midpoint > 0.0 { 0.99985 } else { 0.9999 }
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
    } else if saturation < 0 && hue == 0 && luminosity == 0 {
        // The standalone slider truncates the chroma ratio and the
        // reduction to Q16 separately. Subtracting the lost saturation
        // preserves the remainder at integer value boundaries.
        let ratio = (amount * 65536.).floor() as u64;
        let reduction = u64::from(saturation.unsigned_abs()) * 65536 / 100;
        let lost = (ratio * reduction) >> 16;
        value -= ((maximum as u64 * lost) >> 17) as f64;
        if lost == ratio {
            return [value as u8; 3];
        }
        amount = (ratio - lost) as f64 / 65536.;
    } else if saturation < 0 {
        let factor = f64::from(100 + saturation) / 100.0;
        value = (value - value * amount * (1.0 - factor) / 2.0).ceil();
        amount *= factor;
    }

    // The single hue control truncates the rotation and saturation at
    // separate word boundaries. Compound adjustments use the path above.
    let rotation = if luminosity == 0 && saturation == 0 {
        amount = (amount * 65536.0).floor() / 65536.0;
        (f64::from(hue) * 65535.0 / 60.0).trunc() / 65535.0
    } else {
        f64::from(hue) / 60.0
    };
    let mut hue = (original_hue + rotation).rem_euclid(6.0);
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

fn paper_color(database: &Database, layer: &Layer, selected: bool) -> Result<[u8; 4]> {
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
        "MonochromeFillInfo",
    ] {
        if !database.schema().has_column("Layer", column) {
            return unsupported(id, format!("unknown paper state: {column} is absent"));
        }
    }
    let special_column = if database.schema().has_column("Layer", "SpecialRenderType") {
        "coalesce(SpecialRenderType,20)"
    } else if selected
        && database
            .schema()
            .has_column("Layer", "DrawToRenderOffscreenType")
    {
        "CASE WHEN DrawToRenderOffscreenType=61 THEN 20 ELSE 0 END"
    } else {
        return unsupported(id, "unknown paper renderer");
    };
    let (red, green, blue, enabled, special, fill, x, y):
        (i64, i64, i64, i64, i64, Vec<u8>, i64, i64) = database.connection().query_row(
            &format!("SELECT DrawColorMainRed, DrawColorMainGreen, DrawColorMainBlue, DrawColorEnable, {special_column}, MonochromeFillInfo, LayerOffsetX, LayerOffsetY FROM Layer WHERE MainId = ?1"),
            [layer.id()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?, row.get(7)?)),
        )?;
    if enabled != 1 || special != 20 || !selected && (x, y) != (0, 0) {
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

// In a single-ink raster the channel stores coverage, not luminance.
fn expand_single_ink(db: &Database, id: i64, image: RasterImage) -> Result<RasterImage> {
    for name in [
        "LayerColorTypeIndex",
        "LayerColorTypeBlackChecked",
        "LayerColorTypeWhiteChecked",
    ] {
        if !db.schema().has_column("Layer", name) {
            return unsupported(Some(id), "unknown single ink");
        }
    }
    let flags=db.connection().query_row("SELECT LayerColorTypeIndex,LayerColorTypeBlackChecked,LayerColorTypeWhiteChecked FROM Layer WHERE MainId=?1",[id],|r|Ok((r.get::<_,Option<i64>>(0)?,r.get::<_,Option<i64>>(1)?,r.get::<_,Option<i64>>(2)?)))?;
    let ink = match flags {
        (Some(1 | 2), Some(1), Some(0)) => 0,
        (Some(1 | 2), Some(0), Some(1)) => 255,
        (None, None, None)
            if db.connection().query_row(
                "SELECT LayerType=2 AND DrawToRenderOffscreenType=20 FROM Layer WHERE MainId=?1",
                [id],
                |row| row.get::<_, bool>(0),
            )? =>
        {
            0
        }
        _ => return unsupported(Some(id), "unsupported single ink state"),
    };
    let (w, h) = (image.width(), image.height());
    let mut data = image.into_pixels();
    let len = data.len();
    data.resize(len.checked_mul(4).ok_or(Error::OffsetOverflow)?, 0);
    for i in (0..len).rev() {
        let a = data[i];
        data[4 * i..4 * i + 4].copy_from_slice(&[ink, ink, ink, a]);
    }
    RasterImage::from_pixels(w, h, PixelFormat::Rgba8, data)
}

// The decoded gray byte is straight luminance, independent of coverage.
// Grow backwards within the RGBA reservation already charged for this leaf.
fn expand_gray_alpha(image: RasterImage) -> Result<RasterImage> {
    let (w, h) = (image.width(), image.height());
    let mut data = image.into_pixels();
    let len = data.len();
    data.resize(len.checked_mul(2).ok_or(Error::OffsetOverflow)?, 0);
    // The upper half of the remaining input expands into non-overlapping
    // space. Move that boundary down until only the first pixel remains.
    let mut remaining = len / 2;
    while remaining > 1 {
        let split = remaining.div_ceil(2);
        let (input, output) = data.split_at_mut(4 * split);
        let src = &input[2 * split..2 * remaining];
        for (dst, &[g, a]) in output
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(src.as_chunks::<2>().0)
        {
            *dst = [g, g, g, a];
        }
        remaining = split;
    }
    if remaining != 0 {
        let (g, a) = (data[0], data[1]);
        data[..4].copy_from_slice(&[g, g, g, a]);
    }
    RasterImage::from_pixels(w, h, PixelFormat::Rgba8, data)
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
        .as_chunks::<2>()
        .0
        .iter()
        .map(|bytes| u16::from_be_bytes([bytes[0], bytes[1]]))
        .collect();
    String::from_utf16(&tag).is_ok_and(|tag| tag == "MonochromeSetting")
        && [scalar(46), scalar(50), scalar(54), scalar(58)] == [0, 0, 0, 1]
}

// Normal-over copies nontransparent pixels verbatim to a clear backdrop.
// Keep its transparent white for pixels erased by the final mask.
fn finish_isolated_target(target: &mut [u8], width: u32, mask: Option<&Mask>) {
    render_rows(target.as_chunks_mut::<4>().0, width as usize, |y, row| {
        for (x, pixel) in row.iter_mut().enumerate() {
            if pixel[3] != 0
                && let Some(mask) = mask
            {
                pixel[3] =
                    (u16::from(pixel[3]) * u16::from(mask.value(x as i64, y as i64)) / 255) as u8;
            }
            if pixel[3] == 0 {
                *pixel = [255, 255, 255, 0];
            }
        }
    });
}

fn paint_frame_borders(
    group: &mut [u8],
    dimensions: (u32, u32),
    borders: Vec<(frame::Border, [u8; 4])>,
    working: &mut WorkingSet,
) -> Result<()> {
    for (path, color) in borders {
        let bytes = u64::from(dimensions.0) * u64::from(dimensions.1);
        working.charge(bytes)?;
        let mut ink =
            tiny_skia::Mask::new(dimensions.0, dimensions.1).ok_or(Error::OffsetOverflow)?;
        path.paint(&mut ink);
        for (pixel, &coverage) in group.as_chunks_mut::<4>().0.iter_mut().zip(ink.data()) {
            if coverage != 0 {
                *pixel = color;
            }
        }
        working.release(bytes);
    }
    Ok(())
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
    place_pixels(
        target,
        dimensions,
        image,
        offset,
        |destination, source, x, y| {
            let coverage = mask.map_or(255, |m| m.value(x, y));
            blend_sample(mode, destination, source, opacity, coverage, alpha_lock);
        },
    );
}

enum LineBlend {
    Normal,
    Multiply { alpha_lock: bool, opacity: u32 },
}

fn place_line_overlay(
    target: &mut [u8],
    dimensions: (u32, u32),
    line: &RasterImage,
    line_origin: (i64, i64),
    target_origin: (i64, i64),
    mask: Option<&Mask>,
    blend: LineBlend,
) {
    let toned = matches!(blend, LineBlend::Multiply { .. });
    let (alpha_lock, opacity) = match blend {
        LineBlend::Multiply {
            alpha_lock,
            opacity,
        } => (alpha_lock, opacity),
        LineBlend::Normal => (false, 256),
    };
    let offset = (
        line_origin.0 - target_origin.0,
        line_origin.1 - target_origin.1,
    );
    place_pixels(target, dimensions, line, offset, |dst, src, x, y| {
        let m = mask.map_or(255, |mask| {
            mask.value(
                x.saturating_add(target_origin.0),
                y.saturating_add(target_origin.1),
            )
        });
        blend_sample(if toned { 2 } else { 0 }, dst, src, opacity, m, alpha_lock);
    });
}

fn blend_sample(
    mode: i64,
    dst: &mut [u8],
    mut src: [u8; 4],
    opacity: u32,
    mask: u8,
    alpha_lock: bool,
) {
    let a = (u16::from(scaled_alpha(src[3], opacity)) * u16::from(mask) / 255) as u8;
    // A positive sample can truncate to zero through either opacity
    // or masking. Multiply still runs its final Q8 interpolation.
    if mode == 2 && a == 0 && src[3] != 0 && opacity != 0 && mask != 0 && dst[3] != 0 {
        for c in 0..3 {
            dst[c] = ((u16::from(dst[c]) * 255 + u16::from(src[c])) / 256) as u8;
        }
        return;
    }
    src[3] = a;
    apply_blend(mode, dst, src, alpha_lock);
}

// Each operation finishes before the next layer can observe the canvas.
// Claim bands dynamically because artwork may occupy only a few dense rows.
fn render_rows(
    pixels: &mut [[u8; 4]],
    width: usize,
    render: impl Fn(usize, &mut [[u8; 4]]) + Sync,
) {
    render_bands(pixels, width, |first, band| {
        for (y, row) in band.chunks_exact_mut(width).enumerate() {
            render(first + y, row);
        }
    });
}

fn render_bands(
    pixels: &mut [[u8; 4]],
    width: usize,
    render: impl Fn(usize, &mut [[u8; 4]]) + Sync,
) {
    use rayon::prelude::*;
    if pixels.len() >= 256 * 1024
        && let Some(pool) = crate::raster::pixel_pool()
    {
        let rows = (64 * 1024 / width).max(1);
        pool.install(|| {
            pixels
                .par_chunks_mut(rows * width)
                .enumerate()
                .for_each(|(index, band)| render(index * rows, band));
        });
    } else {
        render(0, pixels);
    }
}

fn raster_offset(database: &Database, id: i64) -> Result<(i64, i64)> {
    let offset = database.connection().query_row(
                    "SELECT LayerOffsetX, LayerOffsetY, LayerRenderOffscrOffsetX, LayerRenderOffscrOffsetY FROM Layer WHERE MainId = ?1",
                    params![id], |row| Ok((row.get::<_,i64>(0)?, row.get::<_,i64>(1)?, row.get::<_,i64>(2)?, row.get::<_,i64>(3)?)),
                )?;
    Ok((
        offset
            .0
            .checked_add(offset.2)
            .ok_or(Error::OffsetOverflow)?,
        offset
            .1
            .checked_add(offset.3)
            .ok_or(Error::OffsetOverflow)?,
    ))
}

// Native RGBA tiles store a separate alpha plane followed by BGRx. Clip
// before reading either plane, including the padded right and bottom edges.
fn place_alpha_tile(
    bands: &[std::sync::Mutex<&mut [[u8; 4]]>],
    dimensions: (u32, u32),
    bytes: &[u8],
    (x, y): (i64, i64),
    size: (u32, u32),
    place: impl Fn(&mut [u8; 4], [u8; 4], i64, i64),
) {
    let left = x.max(0);
    let top = y.max(0);
    let right = x
        .saturating_add(i64::from(size.0))
        .min(i64::from(dimensions.0));
    let bottom = y
        .saturating_add(i64::from(size.1))
        .min(i64::from(dimensions.1));
    if right <= left || bottom <= top {
        return;
    }
    let width = (right - left) as usize;
    let mut row = top;
    while row < bottom {
        let mut band = bands[row as usize / 256].lock().unwrap();
        let end = bottom.min((row / 256 + 1) * 256);
        while row < end {
            let start = (row - y) as usize * 256 + (left - x) as usize;
            let out = (row as usize % 256) * dimensions.0 as usize + left as usize;
            let dst = &mut band[out..out + width];
            alpha_tile_row(bytes, start, dst, |pixel, src, i| {
                place(pixel, src, left + i as i64, row)
            });
            row += 1;
        }
    }
}

fn alpha_tile_row(
    bytes: &[u8],
    start: usize,
    dst: &mut [[u8; 4]],
    place: impl Fn(&mut [u8; 4], [u8; 4], usize),
) {
    let width = dst.len();
    // The validated 256-square layouts have distinct byte counts.
    let packed = bytes.len() == 16384;
    let (alpha, color) = bytes.split_at(if packed { 8192 } else { 65536 });
    if packed {
        for (i, pixel) in dst.iter_mut().enumerate() {
            let pos = start + i;
            let bit = 0x80 >> (pos % 8);
            if alpha[pos / 8] & bit != 0 {
                let g = u8::from(color[pos / 8] & bit != 0) * 255;
                place(pixel, [g, g, g, 255], i);
            }
        }
    } else if color.len() == 65536 {
        for (i, (&a, pixel)) in alpha[start..start + width].iter().zip(dst).enumerate() {
            if a != 0 {
                let g = color[start + i];
                place(pixel, [g, g, g, a], i);
            }
        }
    } else {
        let values = &color.as_chunks::<4>().0[start..start + width];
        for (i, ((&a, &[b, g, r, _]), pixel)) in alpha[start..start + width]
            .iter()
            .zip(values)
            .zip(dst)
            .enumerate()
        {
            if a != 0 {
                place(pixel, [r, g, b, a], i);
            }
        }
    }
}

fn place_pixels(
    target: &mut [u8],
    dimensions: (u32, u32),
    image: &RasterImage,
    offset: (i64, i64),
    place: impl Fn(&mut [u8], [u8; 4], i64, i64) + Sync,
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
    if right <= left || bottom <= top {
        return;
    }
    let width = (right - left) as usize;
    let src = image.pixels().as_chunks::<4>().0;
    let dst = target.as_chunks_mut::<4>().0;
    let stride = dimensions.0 as usize;
    let region = &mut dst[top as usize * stride..bottom as usize * stride];
    render_rows(region, stride, |dy, dest_row| {
        let y = top + dy as i64;
        let start = (y - offset.1) as usize * image.width() as usize + (left - offset.0) as usize;
        let row = &src[start..start + width];
        let out = &mut dest_row[left as usize..left as usize + width];
        for (i, (&pixel, dest)) in row.iter().zip(out).enumerate() {
            // Both ordinary blending and line overlays leave zero-alpha
            // source pixels untouched, including the toned multiply path.
            if pixel[3] != 0 {
                place(dest, pixel, left + i as i64, y);
            }
        }
    });
}

fn colorize_branch(image: &mut RasterImage, color: Option<crate::LayerColorEffect>) {
    if let Some(effect) = color {
        for mut pixel in image.rgba8_pixels_mut().unwrap() {
            [pixel.r, pixel.g, pixel.b] = effect.map_rgb([pixel.r, pixel.g, pixel.b]);
        }
    }
}

fn scaled_alpha(alpha: u8, opacity: u32) -> u8 {
    (u32::from(alpha) * opacity / 256) as u8
}

fn calibrated_mode(mode: i64) -> bool {
    matches!(mode, 0..=26 | 36)
}

/// Isolated folder rendering consumes the charged child canvas. Effects
/// read the composed children, never the backdrop outside the folder.
struct FolderComposite<'a> {
    id: i64,
    effects: Option<&'a crate::LayerEffects>,
    color: Option<crate::LayerColorEffect>,
    mask: Option<&'a Mask>,
    mask_source: bool,
    mode: i64,
    opacity: u32,
    alpha_lock: bool,
}

impl FolderComposite<'_> {
    fn place(
        &self,
        mut group: Vec<u8>,
        target: &mut [u8],
        dimensions: (u32, u32),
        working: &mut WorkingSet,
    ) -> Result<()> {
        let fx = self.effects;
        let mut opacity = self.opacity;
        let mode = self.mode;
        let alpha_lock = self.alpha_lock;
        let standard = fx.and_then(|f| f.calibrated_standard_water());
        if standard.is_some() {
            prepare_folder_water(&mut group, dimensions.0);
        }
        let mut image =
            RasterImage::from_pixels(dimensions.0, dimensions.1, PixelFormat::Rgba8, group)?;
        // Layer color alone maps RGB without creating an effect buffer.
        // Even a saved input-range flag then leaves masking after opacity.
        let (source_mask, output_mask) =
            if self.mask_source && fx.is_some_and(|e| e.active() == Some(true)) {
                (self.mask, None)
            } else {
                (None, self.mask)
            };
        if let Some(mask) = source_mask {
            mask.apply_to_source(&mut image, (0, 0));
        }
        let mut origin = (0, 0);
        if let Some(effect) = fx.and_then(|f| f.calibrated_vivid_water()) {
            let plan = water::prepare(&image, effect, self.id)?;
            let scratch = plan.working_bytes();
            working.charge(scratch)?;
            water::apply(&mut image, plan);
            working.release(scratch);
        }
        if let Some(effect) = standard {
            let plan = water_standard::prepare(&image, effect)?;
            let scratch = plan.working_bytes();
            working.charge(scratch)?;
            let old_size = image.pixels().len() as u64;
            (image, origin) = water_standard::apply(&image, plan, (0, 0))?;
            working.release(old_size);
            working.release(scratch - image.pixels().len() as u64);
        }
        // With masked-image range each stage reads a masked input.
        // Watercolor can expand coverage, so the screen must sample
        // through the mask again, at the cropped result's world origin.
        if let Some(mask) = source_mask
            && fx.is_some_and(|f| f.water_edge().is_some() && f.tone().is_some())
        {
            mask.apply_to_source(&mut image, origin);
        }
        let edge = fx.and_then(|f| f.calibrated_edge());
        let tone = fx.and_then(|f| f.calibrated_tone());
        let bytes = image.pixels().len() as u64;
        // The tone underlay uses coverage before screening. The
        // folder clips both branches to its canvas.
        if let (Some(effect), Some(_)) = (edge, tone) {
            working.charge(bytes)?;
            let envelope = edge::expand_tone_envelope(&image, effect, 0)?;
            place_normal(
                target,
                dimensions,
                &envelope,
                origin,
                opacity,
                output_mask,
                mode,
                alpha_lock,
            );
            drop(envelope);
            working.release(bytes);
        }
        if let Some(effect) = tone {
            tone::apply(&mut image, effect, origin, opacity, working)?;
            opacity = 256;
        }
        colorize_branch(&mut image, self.color);
        if let Some(effect) = edge
            && tone.is_none()
        {
            working.charge(bytes)?;
            image = edge::expand_edge(&image, effect, 0)?;
            working.release(bytes);
        }
        place_normal(
            target,
            dimensions,
            &image,
            origin,
            opacity,
            output_mask,
            mode,
            alpha_lock,
        );
        working.recycle(image.into_pixels());
        Ok(())
    }
}

/// Standard watercolor gives clear RGB a minimum mixing weight. A row
/// with painted pixels has black in its transparent gaps. An untouched
/// row keeps the folder buffer's clear color, including between dot rows.
fn prepare_folder_water(group: &mut [u8], width: u32) {
    for row in group.chunks_exact_mut(width as usize * 4) {
        if row.as_chunks::<4>().0.iter().any(|p| p[3] != 0) {
            for pixel in row.as_chunks_mut::<4>().0 {
                if pixel[3] == 0 {
                    pixel[..3].fill(0);
                }
            }
        }
    }
}

fn interpolate_pass_group(before: &mut [u8], after: &[u8], opacity: u32) {
    interpolate_pass_weight(before, after, f64::from(opacity) / 256.0);
}

// Truncate the product to Q15 before rounding the interpolated alpha.
// The subsequent color interpolation uses that rounded alpha.
fn interpolate_masked_pass(before: &mut [u8], after: &[u8], opacity: u32, mask: u8) {
    let weight = opacity * 128 * u32::from(mask) / 255;
    interpolate_pass_weight(before, after, f64::from(weight) / 32768.0);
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

// Correction layers lock backdrop alpha. Soft light is separable, so a
// single byte table covers all three channels at the layer's fixed strength.
// Partially masked pixels still use the general interpolation stages.
fn soft_light_table(strength: u8) -> Vec<[u8; 256]> {
    (0..=255u8)
        .map(|d| {
            std::array::from_fn(|s| {
                let mut dst = [d, d, d, 255];
                let s = s as u8;
                blend_over(15, &mut dst, [s, s, s, strength]);
                dst[0]
            })
        })
        .collect()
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
    if da == 255 && matches!(mode, 8 | 10 | 12) {
        // With an opaque backdrop the final interpolation selects the
        // intermediate byte exactly. Screen rounds twice with odd
        // denominators, first for color and then for coverage.
        let alpha_q15 = (sa * 32768 + 127) / 255;
        for channel in 0..3 {
            let d = u32::from(destination[channel]);
            let s = u32::from(source[channel]);
            destination[channel] = match mode {
                8 => d + (((255 - d) * s + 127) / 255 * sa + 127) / 255,
                10 => {
                    let weighted = (s * alpha_q15 + 16384) / 32768;
                    (d * 255 / (255 - weighted).max(1)).min(255)
                }
                _ => (d + (s * sa + 127) / 255).min(255),
            } as u8;
        }
        return;
    }
    if da == 255 && matches!(mode, 14 | 16) {
        // On an opaque backdrop the second interpolation is the identity.
        // The first has odd denominator 255, so a half tie is impossible.
        for channel in 0..3 {
            let d = u32::from(destination[channel]);
            let s = u32::from(source[channel]);
            let select = if mode == 14 { d } else { s };
            let color = if select <= 127 {
                (2 * d * s + 127) / 255
            } else {
                2 * (d + s - (d * s + 127) / 255) - 255
            };
            destination[channel] = ((d * (255 - sa) + color * sa + 127) / 255) as u8;
        }
        return;
    }
    let alpha = (sa * 255 + da * (255 - sa) + 127) / 255;
    if mode == 2 {
        // Multiply rounds after backdrop interpolation, then truncates a
        // weight-255 Q8 lerp. Equal alphas cancel the variable divisor.
        for channel in 0..3 {
            let d = u32::from(destination[channel]);
            let s = u32::from(source[channel]);
            let product = d * ((255 - sa) * 255 + s * sa);
            let intermediate = if da == alpha {
                // The reduced denominator is odd, so there are no half ties.
                (product + 32512) / 65025
            } else {
                // The numerator is bounded by 255 * 255 * 65025.
                let denominator = alpha * 65025;
                let numerator = s * (alpha - da) * 65025 + product * da;
                let rounded = (numerator + denominator / 2) / denominator;
                // Exact half ties resolve down without the Q8 lerp.
                if denominator % 2 == 0 && rounded * denominator == numerator + denominator / 2 {
                    destination[channel] = (rounded - 1) as u8;
                    continue;
                }
                rounded
            };
            destination[channel] = ((s + 255 * intermediate) / 256) as u8;
        }
        destination[3] = alpha as u8;
        return;
    }
    let p = f64::from(da) / f64::from(alpha);
    let t = f64::from(sa) / f64::from(alpha);
    let base = std::array::from_fn(|channel| f64::from(destination[channel]) / 255.0);
    let source_color = std::array::from_fn(|channel| f64::from(source[channel]) / 255.0);
    let blended = pure_blend(mode, base, source_color);
    for channel in 0..3 {
        let d = base[channel];
        let s = source_color[channel];
        let result = if mode == 10 {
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

const fn normal_over_alpha(sa: u32, da: u32) -> u32 {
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

// Pack the resulting alpha and Q15 color weight together so a normal
// blend needs one lookup for the two input alphas. The two quantizations
// must stay separate: at low alpha the weight can exceed 32768.
static NORMAL_WEIGHTS: [[u32; 256]; 256] = {
    let mut entries = [[0; 256]; 256];
    let mut sa = 1;
    while sa < 255 {
        let q15 = (sa * 32768 + 127) / 255;
        let mut da = 1;
        while da <= 255 {
            let alpha = normal_over_alpha(sa, da);
            entries[sa as usize][da as usize] = (alpha << 16) | (q15 * 255 / alpha);
            da += 1;
        }
        sa += 1;
    }
    entries
};

#[inline]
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
    let entry = NORMAL_WEIGHTS[sa as usize][da as usize];
    let weight = (entry & 65535) as i32;
    // A signed shift rounds negative intermediates toward minus infinity,
    // preserving the wrap when the color lies outside the byte range.
    for channel in 0..3 {
        let d = i32::from(destination[channel]);
        let s = i32::from(source[channel]);
        destination[channel] = (d + (((s - d) * weight + 16384) >> 15)) as u8;
    }
    destination[3] = (entry >> 16) as u8;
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
        for curve in curves.as_chunks_mut::<130>().0 {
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
    fn reused_group_matches_normal_over_clear_with_offset_mask() {
        let mask = Mask {
            image: RasterImage::from_pixels(2, 2, PixelFormat::Gray8, [0, 128, 255, 1]).unwrap(),
            offset: (1, 0),
            outside: 255,
            charged: 4,
            sparse_line_tiles: None,
        };
        let pixels = [
            3, 4, 5, 0, 1, 6, 8, 255, 15, 65, 57, 200, 1, 2, 3, 4, 67, 12, 34, 255, 78, 23, 54, 127,
        ];
        let image = RasterImage::from_pixels(3, 2, PixelFormat::Rgba8, pixels).unwrap();
        for m in [None, Some(&mask)] {
            let mut expected = [255, 255, 255, 0].repeat(6);
            place_normal(&mut expected, (3, 2), &image, (0, 0), 256, m, 0, false);
            let mut actual = pixels;
            finish_isolated_target(&mut actual, 3, m);
            assert_eq!(actual.as_slice(), expected);
        }
    }

    #[test]
    fn inactive_effect_flags_allow_retained_booleans_but_reject_unknown_metadata() {
        let connection = rusqlite::Connection::open_in_memory().unwrap();
        connection.execute_batch("CREATE TABLE Layer(MainId INTEGER, LayerEffectAttached INTEGER, LayerEffectHas1_0_19 INTEGER); INSERT INTO Layer VALUES(1,1,1),(2,0,NULL),(3,99,1),(4,1,99)").unwrap();
        let database = Database::from_connection(connection).unwrap();
        for id in [1, 2] {
            require_inactive_effect_flags(&database, id, false).unwrap();
        }
        for id in [3, 4] {
            assert!(matches!(
                require_inactive_effect_flags(&database, id, false),
                Err(Error::UnsupportedRender { .. })
            ));
        }
        let connection = rusqlite::Connection::open_in_memory().unwrap();
        connection
            .execute_batch("CREATE TABLE Layer(MainId INTEGER); INSERT INTO Layer VALUES(1)")
            .unwrap();
        let database = Database::from_connection(connection).unwrap();
        require_inactive_effect_flags(&database, 1, true).unwrap();
        assert!(
            matches!(require_inactive_effect_flags(&database, 1,false), Err(Error::UnsupportedRender { reason, .. }) if reason.contains("LayerEffectHas1_0_19 is absent"))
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
    fn normal_weights_match_two_stage_quantization_for_all_alpha_pairs() {
        for sa in 1..255_u32 {
            for da in 1..=255_u32 {
                let a = normal_over_alpha(sa, da);
                let weight = i64::from(((sa * 32768 + 127) / 255) * 255 / a);
                let mut dst = [255, 0, 192, da as u8];
                normal_over(&mut dst, [0, 255, 67, sa as u8]);
                let mix =
                    |d: i64, s: i64| (d * 32768 + (s - d) * weight + 16384).div_euclid(32768) as u8;
                assert_eq!(dst, [mix(255, 0), mix(0, 255), mix(192, 67), a as u8]);
            }
        }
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
            ..WorkingSet::default()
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
    fn folder_water_preserves_empty_rows_and_clears_gaps_in_painted_rows() {
        let clear = [255, 255, 255, 0];
        let ink = [14, 30, 52, 1];
        let mut group = [clear, clear, clear, ink, clear, clear].concat();
        prepare_folder_water(&mut group, 2);
        assert_eq!(group, [clear, clear, [0; 4], ink, clear, clear].concat());
    }

    #[test]
    fn multiply_distinguishes_truncated_coverage_from_transparency() {
        let pixel = |alpha, opacity, mask, locked| {
            let mut dst = [80, 120, 160, 192];
            blend_sample(2, &mut dst, [10, 120, 240, alpha], opacity, mask, locked);
            dst
        };
        for locked in [false, true] {
            assert_eq!(pixel(1, 128, 255, locked), [79, 120, 160, 192]);
            assert_eq!(pixel(2, 256, 64, locked), [79, 120, 160, 192]);
            for (a, opacity, mask) in [(0, 128, 255), (1, 0, 255), (1, 256, 0)] {
                assert_eq!(pixel(a, opacity, mask, locked), [80, 120, 160, 192]);
            }
        }
    }

    #[test]
    fn direct_tile_placement_matches_interleaved_at_band_and_canvas_edges() {
        let mut bytes = vec![0; 256 * 256 * 5];
        let mut rgba = Vec::new();
        for index in 0..256 * 256 {
            let a = (index * 17) as u8;
            let g = (index / 256) as u8;
            bytes[index] = a;
            let pos = 65536 + index * 4;
            bytes[pos..pos + 4].copy_from_slice(&[29, g, 14, 0]);
            if index / 256 < 249 && index % 256 < 233 {
                rgba.extend_from_slice(&[14, g, 29, a]);
            }
        }
        let image = RasterImage::from_pixels(233, 249, PixelFormat::Rgba8, rgba).unwrap();
        for offset in [
            (-129, 71),
            (11, -8),
            (234, 243),
            (i64::MIN, 0),
            (0, i64::MAX),
        ] {
            let mut expected = vec![127; 260 * 309 * 4];
            let mut actual = expected.clone();
            place_pixels(
                &mut expected,
                (260, 309),
                &image,
                offset,
                |dst, src, x, y| blend_sample(2, dst, src, 179, (x + y) as u8, false),
            );
            let bands: Vec<_> = actual
                .as_chunks_mut::<4>()
                .0
                .chunks_mut(260 * 256)
                .map(std::sync::Mutex::new)
                .collect();
            place_alpha_tile(
                &bands,
                (260, 309),
                &bytes,
                offset,
                (233, 249),
                |dst, src, x, y| blend_sample(2, dst, src, 179, (x + y) as u8, false),
            );
            assert!(actual == expected);
        }
    }

    #[test]
    fn scratch_canvas_clears_previous_pixels_and_obeys_high_water_mark() {
        let mut working = WorkingSet {
            limit: 1024 * 1024,
            ..WorkingSet::default()
        };
        let mut first = working.canvas(512, 512).unwrap();
        first.fill(73);
        working.recycle(first);
        let second = working.filled_canvas(512, 512, true).unwrap();
        assert!(second.iter().all(|b| *b == 0));
        working.recycle(second);
        let third = working.canvas(512, 512).unwrap();
        assert!(
            third
                .as_chunks::<4>()
                .0
                .iter()
                .all(|p| *p == [255, 255, 255, 0])
        );
        working.recycle(third);
        working.charge(1).unwrap();
        assert_eq!(working.spare.capacity(), 0);
        assert!(working.canvas(512, 512).is_err());
    }

    #[test]
    fn soft_light_table_keeps_locked_backdrop_alpha() {
        for strength in [1, 26, 127, 255] {
            let table = soft_light_table(strength);
            for d in 0..=255u8 {
                for a in [1, 128, 255] {
                    let mut dst = [d, 255 - d, 73, a];
                    let src = [164, d, 255 - d, strength];
                    let expected = [
                        table[d as usize][164],
                        table[255 - d as usize][d as usize],
                        table[73][255 - d as usize],
                        a,
                    ];
                    apply_blend(15, &mut dst, src, true);
                    assert_eq!(dst, expected);
                }
            }
        }
    }

    #[test]
    fn opaque_screen_and_glow_match_intermediate_rounding() {
        for d in 0..=255_u32 {
            for s in 0..=255_u32 {
                let base = f64::from(d) / 255.;
                let color = pure_blend(8, [base; 3], [f64::from(s) / 255.; 3])[0];
                for a in [1, 26, 59, 127, 128, 177, 214, 254, 255_u32] {
                    let t = f64::from(a) / 255.;
                    let screen = (((1. - t) * base + t * color) * 255.).round() as u32;
                    let weight = (s * ((a * 32768 + 127) / 255) + 16384) / 32768;
                    let dodge = if d == 0 {
                        0
                    } else if weight == 255 {
                        255
                    } else {
                        (d * 255 / (255 - weight)).min(255)
                    };
                    let add = ((d * 255 + s * a + 127) / 255).min(255);
                    for (mode, expected) in [(8, screen), (10, dodge), (12, add)] {
                        let mut dst = [d as u8, 0, 255, 255];
                        blend_over(mode, &mut dst, [s as u8, 0, 255, a as u8]);
                        assert_eq!(dst, [expected as u8, 0, 255, 255]);
                    }
                }
            }
        }
    }

    #[test]
    fn opaque_overlay_and_hard_light_match_two_stage_blending() {
        for mode in [14, 16] {
            for d in 0..=255_u8 {
                for s in 0..=255_u8 {
                    let base = f64::from(d) / 255.;
                    let color = pure_blend(mode, [base; 3], [f64::from(s) / 255.; 3])[0];
                    for a in [1, 26, 127, 128, 169, 200, 254, 255] {
                        let t = f64::from(a) / 255.;
                        let expected = (((1. - t) * base + t * color) * 255.).round() as u8;
                        let mut dst = [d, d, d, 255];
                        blend_over(mode, &mut dst, [s, s, s, a]);
                        assert_eq!(dst, [expected, expected, expected, 255]);
                    }
                }
            }
        }
    }

    #[test]
    fn gray_expansion_keeps_odd_row_tails_and_hidden_color() {
        for width in [1, 2, 3, 7, 8, 9, 255, 256, 257] {
            let bytes: Vec<_> = (0..width * 6).map(|n| (n * 97 + 1) as u8).collect();
            let expected: Vec<_> = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .flat_map(|&[g, a]| [g, g, g, a])
                .collect();
            let image = RasterImage::from_pixels(width, 3, PixelFormat::GrayAlpha8, bytes).unwrap();
            assert_eq!(expand_gray_alpha(image).unwrap().pixels(), expected);
        }
    }

    #[test]
    fn row_bands_preserve_absolute_coordinates_and_visit_each_pixel_once() {
        let width = 2049;
        for height in [3, 1025] {
            let mut pixels = vec![[0; 4]; width * height];
            render_rows(&mut pixels, width, |y, row| {
                for (x, pixel) in row.iter_mut().enumerate() {
                    assert_eq!(*pixel, [0; 4]);
                    *pixel = ((y * width + x + 1) as u32).to_le_bytes();
                }
            });
            for (i, pixel) in pixels.into_iter().enumerate() {
                assert_eq!(u32::from_le_bytes(pixel) as usize, i + 1);
            }
        }
    }

    #[test]
    fn multiply_matches_wide_reference_across_alpha_pairs() {
        for sa in 1..=255_u64 {
            for da in 1..=255_u64 {
                let alpha = (sa * 255 + da * (255 - sa) + 127) / 255;
                let denominator = alpha * 65025;
                for (d, s) in [
                    (255, 255),
                    (0, 255),
                    (255, 0),
                    (127, 129),
                    (sa, da),
                    (da, sa),
                ] {
                    let numerator = s * (alpha - da) * 65025 + d * da * ((255 - sa) * 255 + s * sa);
                    let rounded = (numerator + denominator / 2) / denominator;
                    let expected = if numerator % denominator * 2 == denominator {
                        numerator / denominator
                    } else {
                        (s + 255 * rounded) / 256
                    } as u8;
                    let mut dst = [d as u8, d as u8, d as u8, da as u8];
                    blend_over(2, &mut dst, [s as u8, s as u8, s as u8, sa as u8]);
                    assert_eq!(dst, [expected, expected, expected, alpha as u8]);
                }
            }
        }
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
        // Equal weights over black truncate the residual white channel.
        for alpha in [2, 4, 6, 8, 10] {
            let mut black = [0, 0, 0, alpha];
            blend_over(2, &mut black, [255, 255, 255, alpha]);
            assert_eq!(black, [127, 127, 127, 2 * alpha]);
        }
        // Half ties also occur with nonzero products and unequal weights.
        for (gray, alpha, expected, coverage) in [
            (72, 85, 112, 142),
            (180, 85, 112, 142),
            (51, 150, 91, 212),
            (0, 189, 52, 238),
        ] {
            let mut pixel = [gray, gray, gray, alpha];
            let inv = 255 - gray;
            blend_over(2, &mut pixel, [inv, inv, inv, alpha]);
            assert_eq!(pixel, [expected, expected, expected, coverage]);
        }
        let mut white = [255, 255, 255, 87];
        blend_over(2, &mut white, [0, 0, 0, 87]);
        assert_eq!(white, [101, 101, 101, 144]);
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
    fn pass_interpolation_at_a_fixed_half_byte_weight() {
        // The interpolation primitive still accepts this exact weight.
        // It differs from converting mask byte 254 at half opacity.
        let mut before = [0, 255, 0, 1];
        interpolate_pass_weight(&mut before, &[0, 0, 255, 255], 0.5 * 254.0 / 256.0);
        assert_eq!(before, [0, 1, 254, 127]);
        let mut empty = [255, 255, 255, 0];
        interpolate_pass_weight(&mut empty, &[0, 0, 255, 255], 0.5 / 256.0);
        assert_eq!(empty[3], 0);
    }

    #[test]
    fn pass_folder_mask_truncates_in_q15_before_alpha_and_rgb() {
        let mut before = [0, 255, 0, 1];
        interpolate_masked_pass(&mut before, &[0, 0, 255, 255], 128, 254);
        assert_eq!(before, [0, 0, 255, 127]);
        let mut empty = [255, 255, 255, 0];
        interpolate_masked_pass(&mut empty, &[0, 0, 255, 255], 128, 1);
        assert_eq!(empty[3], 0);
        // One channel changes by one byte if the product stays fractional.
        let mut dark = [0, 0, 0, 44];
        interpolate_masked_pass(&mut dark, &[115, 0, 0, 80], 128, 79);
        assert_eq!(dark, [28, 0, 0, 50]);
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
    fn lifted_black_quadratic_preserves_offset_and_word_grid() {
        let master = CurveWords::sample(&[[0., 8192.], [16384., 65535.], [65535., 65535.]]);
        let table = master.after(&CurveWords::identity());
        assert_eq!(table[0], 32);
        assert_eq!(table[15], 76);
        assert_eq!(table[55], 153);
        assert_eq!(table[255], 255);
    }

    #[test]
    fn curve_retains_sharp_bends_inside_a_word_grid_interval() {
        // At t = 1/32 the quadratic vertex is (62 P1 + P2) / 1024.
        // Its reflection has the same distance from the white endpoint.
        let first = |control: u32| (62 * control + 65535) as f64 / 1024.;
        let x = (first(1000) * 65536. / 65535.).round() as u16;
        let y = first(63500).round() as u16;
        let rising = CurveWords::single_control(1000, 63500);
        let reflected = CurveWords::single_control(64535, 2035);
        assert_eq!(rising.apply(x), y);
        assert_eq!(reflected.apply(0u16.wrapping_sub(x)), 65535 - y);
        for curve in [rising, reflected] {
            assert!((0..=u16::MAX).map(|word| curve.apply(word)).is_sorted());
        }
    }

    #[test]
    fn curve_segments_round_the_origin_but_keep_the_geometric_slope() {
        // A quadratic's first two interior vertices at t=1/32 and 2/32.
        for (x, y) in [(4800, 52000), (23768, 4000), (17412, 30123)] {
            let curve = CurveWords::single_control(x, y);
            let vertex =
                |c: u16, i: f64| (2.0 * (32. - i) * i * f64::from(c) + i * i * 65535.) / 1024.;
            let x1 = vertex(x, 1.) * 65536. / 65535.;
            let x2 = vertex(x, 2.) * 65536. / 65535.;
            let y1 = vertex(y, 1.);
            let slope = (vertex(y, 2.) - y1) / (x2 - x1);
            for i in x1.round() as u16..x2.round() as u16 {
                let expected = (y1 + (f64::from(i) - x1.round()) * slope).round() as u16;
                assert_eq!(curve.apply(i), expected, "control {x},{y} at {i}");
            }
        }
    }

    #[test]
    fn adjacent_curve_spans_meet_at_the_control_midpoint() {
        let curve = CurveWords::sample(&[
            [0., 0.],
            [12000., 54000.],
            [36000., 4000.],
            [65535., 65535.],
        ]);
        assert_eq!(curve.0.len(), 64);
        assert_eq!(curve.apply(24000), 29000);
        assert!(curve.apply(23000) > 29000 && curve.apply(25000) < 29000);
        let narrow = CurveWords::sample(&[[0., 0.], [0., 100.], [0., 200.], [65535., 65535.]]);
        assert_eq!(narrow.apply(0), 150);
        assert!(
            narrow
                .0
                .windows(2)
                .all(|pair| pair[0].start < pair[1].start)
        );
        assert!(narrow.0.iter().all(|segment| segment.slope.is_finite()));
    }

    #[test]
    fn single_master_curve_samples_in_word_space() {
        let curve = CurveWords::single_control(32850, 46856);
        let table = curve.after(&CurveWords::identity());
        for (input, output) in [
            (0, 0),
            (65, 85),
            (81, 105),
            (197, 216),
            (209, 225),
            (255, 255),
        ] {
            assert_eq!(table[input], output);
        }
    }

    #[test]
    fn master_table_interpolates_across_the_identity_midpoint() {
        for control in [0, 1, 16384, 32768, 65534, 65535] {
            let identity =
                CurveWords::single_control(control, control).after(&CurveWords::identity());
            assert_eq!(identity, std::array::from_fn(|i| i as u8));
        }
        for (x, y, midpoint) in [
            (60000, 8000, [39, 40]),
            (8000, 60000, [217, 218]),
            (40000, 4000, [58, 59]),
        ] {
            let table = CurveWords::single_control(x, y).after(&CurveWords::identity());
            assert!(table.is_sorted());
            assert_eq!(table[0], 0);
            assert_eq!(table[127..=128], midpoint);
            assert_eq!(table[255], 255);
        }
        // Quantizing the vertices can move these values across a byte boundary.
        let dark = CurveWords::single_control(40000, 4000).after(&CurveWords::identity());
        assert_eq!((dark[20], dark[200]), (3, 146));
        let steep = CurveWords::single_control(60000, 8000).after(&CurveWords::identity());
        assert_eq!((steep[203], steep[251]), (105, 225));
    }

    #[test]
    fn channel_curve_precedes_master_without_byte_quantization() {
        let master = CurveWords::single_control(16_000, 22_000);
        let channel = CurveWords::single_control(37_000, 10_000);
        let composed = master.after(&channel);
        assert_eq!(composed[127..=128], [86, 87]);
        assert_eq!(composed[254..], [254, 255]);
        assert_eq!(channel.after(&master)[127..=128], [85, 86]);
        let reduced = channel.apply(128 * 257) >> 8;
        assert_eq!(master.apply(reduced * 257) >> 8, 86);
    }

    #[test]
    fn identity_curve_converts_between_word_and_grid_coordinates() {
        let identity = CurveWords::identity();
        for byte in 0..=255u16 {
            assert_eq!(identity.apply(byte * 257), byte * 257 - (byte >> 7));
        }
        // Moving a control between channel and master changes which side
        // of the identity conversion gets the fractional sample.
        let curve = CurveWords::single_control(16_261, 22_636);
        assert_eq!(curve.after(&identity)[167], 177);
        assert_eq!(identity.after(&curve)[167], 176);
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
    fn correction_primary_rotation_and_midpoint_boundaries() {
        // A fully saturated primary and a tint expose different sides of
        // the same integer boundary after hue rotation.
        assert_eq!(hue_saturation_luminosity([60, 0, 0], 41, 0, 0), [60, 40, 0]);
        assert_eq!(
            hue_saturation_luminosity([15, 255, 15], 41, 0, 0),
            [15, 255, 179]
        );
        let table = color_balance_tables(true, [0.; 3], [26., 0., 0.], [0.; 3]).unwrap();
        assert_eq!(table[0][132], 142);
        let level = LevelTransform::from_words([0, 32767, 65535, 10548, 65535]);
        assert_eq!(level.apply(33. * 257.).round() as u32 >> 8, 69);
    }

    #[test]
    fn desaturation_quantizes_the_ratio_before_subtracting_chroma() {
        let gray = |rgb| hue_saturation_luminosity(rgb, 0, -100, 0);
        assert_eq!(gray([0; 3]), [0; 3]);
        assert_eq!(gray([190; 3]), [190; 3]);
        assert_eq!(gray([80, 160, 120]), [120; 3]);
        assert_eq!(gray([150, 50, 80]), [101; 3]);
        assert_eq!(gray([40, 51, 151]), [96; 3]);
        assert_eq!(gray([255, 0, 0]), [128; 3]);
    }

    #[test]
    fn partial_desaturation_preserves_the_fractional_value_remainder() {
        let fade = |rgb| hue_saturation_luminosity(rgb, 0, -8, 0);
        assert_eq!(fade([0; 3]), [0; 3]);
        assert_eq!(fade([200; 3]), [200; 3]);
        assert_eq!(fade([200, 150, 150]), [199, 153, 153]);
        assert_eq!(fade([150, 200, 150]), [153, 199, 153]);
        assert_eq!(fade([150, 150, 200]), [153, 153, 199]);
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
