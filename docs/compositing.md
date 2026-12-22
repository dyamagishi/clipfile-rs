# Experimental static canvas reconstruction

The `render` feature adds `ClipFile::render_canvas(canvas_id, RenderOptions)`.
It is unreleased; use this checkout or a pinned Git dependency while it is being
calibrated, rather than the published 1.1.0 crate.

2026-12-15 に再測定した [レイヤー効果32条件の結果と判定基準](layer-effects-coverage.md) は別紙にまとめた。

本書に記載したCSP比較の件数・精度は過去の実測記録であり、現在のソースで
再検証した結果ではない。現行の通常テストは外部データを取得せず、内部生成入力を
用いて回帰を検出する。CSP出力との新たな同等性を保証するものではない。

It reads the saved leaf caches, measured fill primitives and layer tree; it does not extract the embedded
preview or reuse the root cache as its answer. `image` additionally enables PNG
export through `export_canvas`:

```console
cargo run --features render,image --example export_canvas -- input.clip 2 new-output.png
```

Append `--hide-paper` to explicitly omit the document's paper fill.
Append `--embed-icc` to embed the stored modern canvas RGB profile without
changing pixel values. Automatic selection requires a stored RGB destination.
For CMYK proof documents or an absent destination, also pass
`--rgb-profile working-rgb.icc` with the actual RGB working profile used for the
native export. The example reads that file within the color-settings byte
limit; it does not infer it from a profile name. An explicit profile can also
tag a legacy document without a portable stored RGB profile.
These options can be combined with `--hide-paper`. Missing profile bytes,
non-RGB profiles and out-of-bounds ICC tag records fail before output creation.
This option does not search installed profiles or apply a color transform.

The output path must be new. Unsupported states are errors, with no normal-mode
or transparent-layer substitution. The result contains an RGBA8 `RasterImage`
and a `RenderReport` with the canvas ID, evaluated leaf count and charged pixel
buffer bound, including sparse-mask tile metadata. `RenderOptions` controls the working-buffer budget, group-depth
limit, and explicit paper omission. `PaperPolicy::Document` is the default.
Plain paper fills with measured byte-replicated RGB settings are generated
from the saved paper-color fields; unknown fill settings are rejected.

When a vector or point-text layer has no saved layer raster, the renderer
draws supported strokes, closed balloon fills, and text objects into the leaf
buffer. Text objects use their own saved raster when available. Otherwise,
supported horizontal and vertical layouts are shaped using installed fonts.
Object pixels pass through the existing layer-mask, border, opacity, and
blend stages. Reconstructed paths and font rendering are approximations.

### Balloon outlines

The 600 dpi balloon fixtures also cover a straight triangular tail or
a chain of four-knot thought bubbles after a solid frame. The renderer
uses the parent pen for both and anchors text to the parent frame alone.
The triangular join expects both base points inside a simple frame and
one boundary intersection on each side. Bent tails remain unverified.

Supported half-thickness flat pens use the saved `BrushStyle.RotationBase`
angle in degrees clockwise. The renderer measures distance in the rotated
pen coordinates and uses the same ellipse for pointed joins. A missing
angle defaults to zero. Dynamic rotation and individual brush impressions
remain unverified.

### Fonts for uncached lettering

For ordinary point text and text anchored to a single balloon, the renderer
uses a valid object raster first. If it is absent, the default renderer loads
system fonts once per canvas, matches PostScript, family or full face names,
and searches for substitute glyphs when needed. A missing required glyph
produces an error. Vertical and horizontal layout are supported. Font outlines
can differ from CSP in metrics, hinting and antialiasing.

For uncached balloon dialogue the 600 dpi checks cover uniform-size
Japanese lines and columns with percentage line spacing, corner brackets,
compressed Japanese commas and stops, sideways ASCII columns and a single
horizontal digit pair in a vertical Japanese line. Some settings are inferred
from the saved advance box. The style checks include whole-object bold, italic, horizontal underline
and strikeout, and disabling text antialiasing independently of the balloon
outline. Bold uses a heavy face in the named family when available and
otherwise approximates synthetic weight. Decorations use font metrics.
Mixed-weight and slanted text reads UTF-16 ranges from tag 11. Partial
underlines and strikeouts follow tags 16 and 20. Mixed-size tests cover
single-line Japanese dialogue, with size changes relative to the first
character. For mixed families, tag 11 display names are matched to tag 57
PostScript names per range. A range without a name inherits the first
character's face. Tests include vertical and horizontal switches between
Meiryo, Yu Gothic and Yu Mincho, including a simultaneous weight and size
change. Arbitrary punctuation sequences,
rich formatting and other fonts may use different metrics.

Add local font files to the system collection with repeated `--font` arguments.
This makes faces available for matching without changing the document or
installing them. It does not force a different font on all text.

```console
cargo run --features render,image --example export_canvas -- input.clip 2 output.png --font lettering.otf
```

To restrict rendering to an explicit set of fonts, use the library API.

```rust
let mut fonts = clipfile::FontDatabase::new();
fonts.load_font_file("lettering.otf")?;
// Optionally call fonts.load_system_fonts() to add installed faces.
let page = clip.render_canvas_with_fonts(2, clipfile::RenderOptions::default(), &fonts)?;
```

The report counts separately drawn text objects in `cached_text_objects` and
`font_text_objects`. Text already baked into a whole layer is excluded.
`substituted_font` indicates that at least one visible non-space character used
a substitute face.

## 過去のCSP実測範囲

The independently reviewed finite matrix passed all 707 declared conditions
against synthetic documents saved and exported in CSP 5.1.5 EX, at eight-bit
RGB with transparency enabled, 100% scale and no ICC conversion/embedding.
The retained corpus contains 345 snapshots: 332 pixel comparisons and 13
expected diagnostic failures, with no missing or failed cases. Each compared
RGBA component differs by at most one. All pixel snapshots were reopened in
CSP after saving. These results validate the recorded matrix and configuration;
other CSP versions, settings and arbitrary documents remain unverified.

Current pixel evaluation covers all 28 known leaf modes (`0..=26`, `36`).
Isolated folders using the known leaf modes, pass-through folders (mode `30`)
with partial opacity, independent leaf/mask placement, Gray8 leaf/folder masks and clipping chains have
initial implementations. A clipping chain is composed against its masked base
alpha at full base opacity, then scaled by the base opacity and applied to the
backdrop using the base layer's mode. A pass-through
clipping base instead leaves following clipping siblings independent, including
when that folder is hidden. The retained repeated-multiply and multi-clip
calibration regressions, including the retained complex hue reductions, now
meet the tolerance. Independent review covered the finite matrix, arithmetic,
tree evaluation, comparison rules, API and shared-data boundary.

Folder placement, orphan clipping and clipped pass-through folders still
have explicit uncalibrated-state failures. Recognized vector/text renderer
kinds use the same leaf-cache path when pixels are present. Measured native
vector/text samples saved with version-compatibility information have present
RGBA caches and match the same-appearance raster samples. In those paired
CSP 5.1.5 saves, omitting compatibility information left the required external
cache pixels absent; these samples still fail explicitly. Cache availability
must be checked in each saved file. The renderer does not change application
settings or redraw vector/text primitives. Unknown flags/modes and missing
required cache pixels are rejected. The following additional calibration is
ongoing and was not covered by the original independent review.

### Ongoing correction, effect and color calibration

The renderer now evaluates brightness/contrast, levels, tone curves,
hue/saturation/luminosity, color balance, inversion, posterization and threshold.
For tone curves with fixed black and white output endpoints and for rising
three-point curves with lifted black and fixed white, evaluate each
RGB channel first, pass the rounded 16-bit word through the master curve,
then take the high byte. Use 32 straight segments per quadratic B-spline
span. Compute the slope from the original vertices in input coordinates
0 to 65536 and output coordinates 0 to 65535. Start each run at the rounded
input position with the original output value. An identity channel still
converts between these coordinate ranges. Other output endpoints retain
the earlier sampled spline path. See the [curve comparisons](layer-effects-status.md)
for the measured range of control counts.

Gradient maps have implementations for normal RGB, Oklab and linear RGB mixing.
Native perceptual mixing supports 2 through 8 ordered stops at positions 0 through
32768, including coincident positions, the implicit interpolation curve and
explicit quadratic curves with 2 through 4 points. Explicit input coordinates
must increase strictly from 0 to 1; output coordinates must remain in that range.
Zero opacity denotes an absent stop color; positive opacity denotes a present
color. Brightness correction supports 0 through 4. The implementation uses
quantized cone responses, a modified PQ transfer and separate Q31/Q15 weight
conversions. The mixing and transfer functions are generated from arithmetic;
no measured color lookup table is embedded. An independent 384-cell Native
holdout crosses new endpoint words and opaque, low and partial source alpha,
with each RGBA component within one. A separate independent 192-cell Native
holdout covers multiple stops, explicit curves, positions and color presence,
also within one per RGBA component. Exact curve endpoints preserve their raw
color words, and explicit curves are evaluated without a sampled polyline.
An additional independent 175-cell Native matrix crosses brightness correction
0 through 4 with 28 supported blend modes and correction opacity
0/1/2/127/128/129/255. It uses new endpoint words, curves, color presence and
source RGBA, with every component within one. These contexts use the existing
correction blend and opacity arithmetic after evaluating the perceptual map;
no separate fitted blend table is embedded. A further independent 128-cell
Native matrix crosses eight constant or spatial Gray8 masks, clipping off/on
and eight source-alpha patterns, with representative blend modes and opacities.
All components remain within one. Perceptual maps use the existing correction
mask placement, mask arithmetic and clipping path; unmeasured effect
combinations remain unsupported.

A visible normal correction at full opacity can act as the base of one
clipped normal raster with no other effects at 50% or 100% opacity. The
correction operates directly on the accumulated backdrop. The following
raster then composites normally onto the corrected backdrop, including
its alpha. For example two alpha-128 pixels yield alpha 191 here, while
a raster clipping base would preserve alpha 128. The default correction
mask was left white in the native comparisons. Other upper layer types,
multiple clipped companions and non-normal blend modes are unqualified.
Other perceptual stop layouts and curve states remain unsupported. Extended gradient
metadata preserves the raw mixing and brightness selectors. Stop positions,
color-presence words and explicit curves are interpreted only within the
measured ranges.

An additional combined corpus run passes 459 snapshots, including the
previous 707-condition regression and expected diagnostics, and all 315 cells
of the correction blend/opacity matrix and nine additional proof-profile and
adjustment controls. HSL compound precision, color-balance
gamma and gradient interpolation refinements preserve the standalone control
matrices while resolving the measured context failures. The negative-luminosity,
positive-saturation HSL branch uses a finite-matrix word-scale approximation;
its constants are not established as the native implementation's exact rules.
These are subset results. Additional overlapping-alpha edge controls exposed
a separate intermediate-quantization error, described below. Unimplemented
effects and color transforms remain tracked. General correction/effect
equivalence has not been achieved.

Measured layer-color mapping and outer edges have initial implementations.
Layer color decodes the high byte of each saved main/sub RGB word, then maps
integer luminance between those RGB8 endpoints while retaining alpha.
Round the sub-color weight to Q15 first, using
`w = (luminance * 32768 + 127) / 255` with integer division.
The channel result is `(main * (32768 - w) + sub * w + 16384) >> 15`.
A single rounding after interpolation can miss a byte near half steps.
When drawing opacity reflection is disabled, the second and fourth words
of the five-word trailer select antialiasing and opacity reflection,
respectively. The supported standalone normal raster path computes the
border underlay directly. For a nontransparent sample at distance d and
width w, quantize each coverage with
`max(0, ceil(256 * clamp(x, 0, 1)) - 1)`. The outer coverage uses
`w + 1.5 - d`, and the inner one uses
`clamp(w + 0.5 - d, 0, 1) * min(w - 0.5, 1)`. Interpolate the two integers
by source alpha, truncating the result. With antialiasing disabled, values
below 128 become transparent and the rest opaque. Take the maximum of
overlapping contributions, then composite the original over the underlay.
The UI clamps these widths to at least 1 pixel.

White edges combined with the default circular tone support integer
widths 1 through 32. For widths of at least 2, nonzero source alpha fills
the interior. The outer ring uses a minimum source alpha per squared
distance before screening. A 72-pixel grid isolates all 256 alpha values
even at width 32. A second arrangement with overlapping outlines and
points at the canvas edges matches native RGBA at widths 11, 16, 23 and 32.

With reflection enabled, edge widths from 0.1 through 10 have been measured in simple
normal-mode, full-opacity contexts. The maximum over the edge kernel supplies
an alpha target. The edge-only underlay is recovered by removing foreground
coverage and rounding to a byte, before recomposing alpha with normal mode's
measured Q15 inverse alpha. The resulting alpha can be one byte below the
target where partial sources overlap; using the target directly can amplify
that difference in low-alpha RGB. Both alpha and RGB then use normal-over's
measured stages: quantize source alpha to Q15 first, then divide its color
weight by the recomposed alpha. Combining those divisions changes low-alpha
RGB, including the measured byte wrap; a zero-alpha underlay copies the
source directly. This order retains the original sparse-point controls and
the previous cached vector-edge controls within tolerance. Eleven fresh
independent Native raster documents cross widths 0.1 through 10 with five
edge colors and new colored, low/partial/opaque sources, overlapping islands,
and canvas-boundary pixels; every RGBA component is within one. These are
finite controls, not a claim about arbitrary effect combinations.

Additional Native raster controls verify edge expansion before layer opacity
and blending. A fresh independent 224-cell matrix crosses all 28 leaf modes
with opacity 0/1/17/63/127/128/255/256, using new RGB and spatial alpha fields,
opaque and partial backdrops, low-alpha contacts and six edge widths. Every
RGBA component is within one. This admits sole raster edges without masks,
clipping or layer color at those measured opacity values. Other combinations
retain explicit validation failures. Earlier matrices exposed real failures
and remain regression controls; fitting them alone was not qualification.

The controls also isolate general blend arithmetic from the effect: Native
edge output exactly matches a paired ordinary raster with the expanded pixels.
Burn and dodge truncate their pure byte-color quotient; overlay uses the
measured hard-light byte product stages with its backdrop selecting the branch.
These modes round the first alpha interpolation to a byte. Glow dodge instead
quantizes source alpha to Q15 before multiplying RGB and truncating its quotient.
The second interpolation remains separate. These are finite RGB8 results;
effect masks, clipping and other combined effects require their own evidence.

Native pixel-layer masks add two measured states: kind3 with masking flag0
and black outside, or flag1 and white outside. The corresponding saved Gray8
mask cache must be present. A mask created through CSP's selection and mask
commands establishes these states; attaching a mask reference to kind1 alone
does not establish an equivalent Native document. Toggling compatibility
saving did not repair that incorrectly constructed state.

For type 3 raster layers, EffectRangeType 1 masks the input once before
effect evaluation. Truncate source alpha times mask coverage divided by 255.
Zero coverage clears RGB too. Positive coverage preserves RGB even if alpha
truncates to zero, which affects the minimum color weight in standard watercolor.
In ordinary image range, unreflected borders instead mask the expanded
underlay and source independently before normal-over. Binary masks alone
cannot distinguish that rule from masking the merged result. See the
[42 native range comparisons](layer-effects-status.md).

At half opacity an unmasked raster with an unreflected edge draws the
border first, then the ink, each with its own scaled alpha. On a clipped
layer both passes preserve the base alpha. When the effect is on the base
itself, the base opacity scales the completed clipping group once. The
native checks use a 3px blue edge with both antialias settings. Sparse
points distinguish the two settings on the base and the standalone layer.

For reflected raster edges in image range, expand the edge first, then apply the existing layer
opacity, truncated byte-mask product and leaf blend. Native binary and partial
mask controls distinguish this order from premasking or rounding the mask
product. Two fresh independent matrices contain 224 cells each, one per outside
default, crossing all 28 leaf modes and opacity 0/1/17/63/127/128/255/256 with
new colors, spatial alpha, opaque/partial backdrops, byte-mask fields and
independent mask offsets. Every RGBA component is within one. Whole foreground,
background and mask caches, including physical padding and world defaults,
were checked before their reference pixels. This extends the finite raster
mask context. An additional 96 calibration and independent conditions cover
one edge layer paired with one ordinary normal raster in a clipping stack,
with the edge as base or clipped sibling, and with a disabled, black-outside
or white-outside mask. The measured edge/companion opacity pairs are
0/256, 1/255, 17/128, 63/127, 127/63, 128/17, 255/1 and 256/0.
These pairs do not establish every opacity combination. Separate native
tests cover an ordinary raster base at full opacity and an upper reflected
edge at 128 or 256. The two-layer matrix also includes both watercolor
styles, line extraction, circle tone and layer color in either role.
For three normal raster layers the measured base opacity is 256 and both
clipped siblings use 128. For four layers the measured opacities alternate
between 256 and 128, starting with either value. Evaluate each raster
independently before painting in tree order with the base alpha locked.
Each raster can have its own layer color. In the combined three-layer
tests, the color applies after screening or line extraction and before
white edge expansion. A reflected tone consumes opacity when generating
the screen. Ordinary base opacity scales the finished stack once.
The [clipping matrix](layer-effects-status.md) records the measured
orders. The renderer uses the same loop for additional siblings, which
have not been compared beyond four visible rasters.

A separate normal-blend raster subset combines layer color with an outer edge
in full-image range 0. It admits plain opacity 127/256, a black-outside mask
at opacity 128, or a clipped edge at opacity 255 over one plain opacity-256
base. Four calibration and four reserved independent conditions distribute
edge widths 0.5/2/5/10, new endpoint colors and opaque/low/spatial alpha;
all RGBA components match exactly, including the independent canvas and tile
crossings. Layer color maps the source before edge expansion, followed by the
existing mask, opacity and clipping stages. The reversed color/edge order
fails both sets. The separate three-layer tests use the default white 3px edge. Their
results do not extend to arbitrary colored edge settings.

A second finite normal-blend raster subset combines an outer edge with a
luminance circular tone at 72 dpi, 30 LPI and 45 degrees. Opacity reflection
is on, posterization is off, position is `(0,0)`, and layer color is disabled.
The admitted edge widths in this 30 LPI profile are 0.5/2/5/10. Contexts are plain opacity 127/256,
a black-outside output mask at opacity 128, or a clipped opacity-255 layer
over one plain opacity-256 companion, all in full-image effect range.
The edge envelope uses the original source alpha, with measured radial alpha
cutoffs for all 256 byte-alpha values at each width. Tone generation reads
the original color and alpha with reflected opacity. The envelope and tone
ink are then drawn separately through the output mask and clipping stage.
The fixed four calibration and four independent conditions match exactly;
a fresh four-condition confirmation with shifted geometry and new alpha
neighbors also matches in every RGBA component. Original failed comparisons
are retained. Other widths, opacity pairs, masked-image range, colored
combinations and use as a clipping base remain outside this qualification.

Two further finite subsets combine the same 72 dpi, 30 LPI, 45-degree
luminance circular tone with standard watercolor or genuine image-material
Gray line extraction. Both use reflected opacity, no tone posterization,
position `(0,0)`, no layer color, normal blend and full-image effect range.
Contexts are plain opacity 127/256, a black-outside mask at opacity 128,
or a clipped opacity-255 layer over one ordinary opacity-256 companion.
The combined layer cannot itself be a clipping base.

Standard watercolor runs before tone generation. The blurred RGB intermediate
uses the same source/ring normalization for tone and standalone rendering.
The earlier comparisons below describe the version tested at that time.
Four calibration and four original independent conditions, followed by four
fresh independent confirmations after a rounding correction, agree exactly.
The retained watercolor-only intermediate and all 322 related documents also
pass. The initial one-pixel tone failure and a failed broad normalization
change are preserved in the local evidence.

For image-material Gray line extraction, raw-source tone ink is drawn first
with Normal blending, then the extracted line plane multiplies the backdrop.
Byte mask and opacity quantization make that order observable. The material
requires its present unreduced source cache, original/frame metadata and
precision selector 2. Validation includes line widths 1/2/3/5, detection
words 15/128/255 and independent canvas/tile-boundary fields. Four calibration
and four reserved independent conditions pass whole-frame RGBA tolerance 1;
all 534 related line, tone and material documents also pass. Masks in the
image-effect range, additional color/reduction effects and unmeasured
clipping companions remain explicit errors. These results qualify the
recorded finite intersections, not arbitrary effect products.

For a single normal-blend masked edge, the additional effect range "masked
image" (`EffectRangeType` 1) applies the truncated byte mask product to source
alpha before expansion and does not mask the expanded result again. The
"full image" range 0 retains the output-mask order above. A fixed 32-condition
matrix crosses both mask defaults, both ranges and opacity 1/127/255/256 with
calibration and independent inputs, including actual canvas and tile crossings;
every RGBA component matches exactly. Other effect-range values, clipped
masked-image edges and combined effects remain outside this qualification.

Folder edges, vivid watercolor, standard watercolor, circular tone and layer
color each have 32 additional required conditions: normal or multiply blending,
or normal blending with a saved black- or
white-outside Gray8 mask, at opacity 1/127/255/256 with calibration and
independent inputs. Masked folders retain Native kind2/masking32 metadata;
the mask's saved default determines outside coverage. Children are composed
before the boundary effect, followed by folder opacity, mask and blending.
Each family opts in to these states separately from the general layer-kind
policy. The circular-tone folder sample uses 30 LPI, 45 degrees, 72 dpi,
luminance, reflected opacity and no posterization: folder opacity enters the
composed density before tone generation, followed by the output mask. Layer
color maps the composed children before ordinary opacity, mask and blending;
four declared main/sub color pairs were used for its additional matrix.

Additional [folder comparisons](layer-effects-status.md) use a Multiply
child over an external backdrop. The saved pass-through selector remains
30 when enabling a boundary or tone, but those effects isolate the folder
like normal mode. A layer color alone keeps pass-through and gives the same
output as the unmodified pass-through control. The 60 LPI 72 dpi image-color
circle tone was checked along with both boundary styles at 100% and 50%.
For Multiply, exact half ties in the intermediate rational color produce
the lower output byte on the inverse gray ramp across all 256 alpha values.

The normal full-opacity folder matrix also covers ten combinations of
boundary, circle tone and layer color, plus all fifteen nonempty selections
at both ranges with a feathered mask. The tone envelope uses the unscreened
alpha and its full dilation radius even though the folder has no output
padding. In image range the envelope and ink receive separate output masks.
In masked-image range watercolor and tone each read through the mask, so
the screen samples the watercolor result through the mask a second time.
Use the cropped watercolor origin for both mask sampling and screen phase.
Layer color maps the screened pixels before placement.

Native folder contents are clipped to the canvas before an outer edge;
saved leaf pixels outside the canvas can still contribute to that edge.
Vivid watercolor samples the intersection of the saved RGBA8 cache and the
canvas, replicating this intersection's boundary. Transparent margins inside
that region remain significant. The square neighborhood radius is the ceiling
of the stored range, within the measured range 1 through 20.

The vivid response uses nearest-Q15 source alpha. Its box mean truncates the
horizontal average before averaging vertically. Positive alpha contrast and
an exact-zero support count form the Q15 weight; the zero-support denominator
excludes the nonzero center. Strength scales the quantized weight. Boundary
colors and alpha are evaluated in floating point, mixed in premultiplied form,
and converted back to straight RGB. Alpha is rounded once to Q15 and converted
to a byte using the calibrated minus-one endpoint convention. RGB under zero
alpha has no effect. These global stages are a finite compatibility model;
they are not a claim of exact Native arithmetic for every input.

Another 32 fixed required conditions cover unmasked Multiply, a genuine
black-outside Gray8 mask, or either clipping role with one plain normal raster
companion at opacity 256. Vivid-layer opacity is 1/127/255/256. Calibration and
the original reserved independent 16-condition set each match within one per
RGBA component; a hidden-backdrop control isolates the effect output.

A further 32 fixed conditions cover genuine kind3 masks with matching black-
or white-outside metadata, effect range 0 or 1, and those four opacities under
normal blending. Range 1 truncates source alpha times the mask to a byte
before the vivid effect. Range 0 applies the mask after effect and layer
opacity. Whole-frame calibration and retained original independent inputs
match exactly, including tile crossings and pixels extending past the canvas.
The original independent failure was used as seen evidence during repair and
remains recorded. A fresh 16-condition auxiliary source set, locked before
Native acquisition after the repair, independently confirms the revised model
without replacing any fixed input or reference. Other combined contexts retain
their validation boundaries.

Prefix storage reuses two integer channels for the separable mean and zero
counts, retaining sixteen bytes per prefix cell. The bounded allocation is
charged to the render working limit before allocation.

Standard watercolor handles the measured RGBA8 raster states with normal
blending, full opacity, no mask or clipping, and no other active effect, plus
the additional folder contexts described above. Another 32 required raster
conditions cover a genuine black-outside Gray8 mask (kind3/masking0/default0),
normal clipping on either side of one plain raster companion at opacity256,
or multiply blending, with own opacity1/127/255/256. Original calibration and
independent inputs remain fixed; after an alpha-word correction, a fresh
16-condition independent comparison also passes without replacing the first
failure record. The earlier model expanded the seven-bit source alpha by bit repetition.
Subsequent EX 5.1.4 ramps distinguish the original low bit from a repeated
high bit. The source and neighborhood now use 258 times the upper seven
bits plus the original low bit. Output alpha uses upper-inclusive bins of
128 words. In the blurred blend only the color weight has a minimum of one.
See [layer effect measurements](layer-effects-status.md) for current checks.
The historical mask, clipping and multiply comparisons have not been
repeated with this change.
Another 32 fixed conditions cover normal-blend standard watercolor with genuine
black- or white-outside masks, effect range 0/1 and opacity 1/127/255/256.
Range 1 first quantizes source alpha times the mask to a byte, then runs the
watercolor effect without applying a second output mask. Range 0 masks the
completed effect. For these masked leaves, transparent-distance and alpha-maximum
queries stop at the actual canvas boundary, while Gaussian filtering retains
the decoded cache's allocated tile frame. Cutting both stages at the same
boundary changes blurred pixels. The fixed conditions and a fresh 16-condition
confirmation with a different canvas width and new source patterns agree within
one in every RGBA component. White-outside masks in this extension require
normal blending and no clipping or other active effect.
A separate eight-condition calibration/independent subset combines standard
watercolor with layer color: full-image range 0, normal blending, plain
opacity 127/256, a black-outside mask at opacity 128, or clipped opacity 255
over one plain opacity-256 raster base. Watercolor runs before layer-color
mapping, followed by the existing output mask, opacity and clipping stages.
All RGBA components agree within one, including independent canvas and tile
crossings. Reversing the effect and color mapping fails both input sets.
This qualification excludes colored watercolor as a clipping base, masked
image range and other unmeasured opacity or companion combinations.

The finite matrix contains 1,234 parameter/source cells in 20 Native documents,
including a third independent 384-cell holdout. Their full-canvas comparisons
remain within one level in each RGBA component; RGB is ignored only when both
alpha values are zero. Range 1–20, transparency influence 1–100, brightness
influence 0–100 and blur width 0–10 delimit the implemented controls; arbitrary
values within these intervals have not all been independently measured.
The model uses Euclidean distance to transparent pixels, a square alpha
maximum, global Bayer phase, and separable quantized Gaussian filtering.
Filtering respects the allocated 256-pixel tile frame and excludes its final
row from distance and maximum queries. Neighborhood alpha uses the same
Q15 word expansion before the blurred and unblurred branches. Keeping the
old lower-precision expansion in the unblurred path could change alpha by
one and amplify that difference when compositing the completed watercolor.
For folder input, a row containing painted pixels clears RGB under zero
alpha before filtering. A fully transparent row keeps its clear color,
which affects the minimum source weight between rows of tone dots. Both
the original ramp and an independent inverse gray ramp distinguish these
cases when the backdrop is hidden. Word conversions remain finite-matrix models.
Only the affected bounds and filter margin are allocated, with scratch and
output storage charged before allocation. Combined effects and additional
contexts beyond the declared matrix remain unfinished. Circular tone rendering supports the measured
72-dpi, 8/9/10/12/14.4/18/30/60-LPI raster states at 0, 15, 30, 45, 60 and 75 degrees, plus the
previously measured 30/60-LPI states at 90 degrees. These use image color or
luminance. The baseline context uses normal blending and full opacity, with
72-dpi context extensions described below. The renderer grows circular regions
in density order and shrinks the remaining
corner holes, preserving the radius termination and raster scan order. It
constructs the Q12 screen and Bayer dither procedurally. Luminance is quantized
before the integer alpha product; combining these stages changes binary pixels.
For standalone image-color circular screens at 45 degrees with a projected
component above 14 pixels, the renderer instead uses a radial transfer.
It projects distances from the nearest dark dot using a scale of
`0.7071 * sqrt(2)`. For a white hole, the major coordinate measured from
the hole becomes `1 - (1 - major) * scale`. Using the same radial offset
for all directions loses single-word transitions. The fitted area gain is
6430.8374 up to half a cell, followed by an angular sweep from 1608 to 2047.
The [measurement matrix](layer-effects-status.md) separates 15 full-period
luminance charts from 12 larger screens sampled near their thresholds.

An independent set of 384 colored and partially transparent inputs validates
the eight-frequency model at 0 and 45 degrees, including phase shifts and both
density sources. A separate independent 256-cell Native holdout validates the
four additional angles with new RGBA inputs and shifted positions, with exact
RGBA agreement. These rotated screens retain fractional pitch until basis
rounding, count the points in the fused polygon raster and traverse periodic
neighbors from each 256-pixel work tile. Periodic border duplicates can change
both density and dither; mathematical cell area alone is insufficient. Their
screen storage and temporary points are bounded on the stack.
Square, diamond, line, cross and ellipse screens additionally support the same
eight frequencies and six angles in the measured RGBA8 raster context. An
independent 480-cell Native holdout crosses all five shapes, frequencies, angles
and both density sources, with new alpha/color patterns and shifted positions;
every RGBA component matches exactly. Rectangles and stripes grow by point
count. Lines order candidates by perpendicular position, then parallel position,
so partial steps do not follow raster scan order. Ellipses use a 4:3 axis ratio
and quantized basis components. These shapes require a raster leaf and retain
the baseline effect-context restrictions, with 72-dpi extensions described below.
Additional measured raster states use 96, 144, 300 and 600 dpi. At each
resolution, the admitted frequencies are `resolution * f / 72` LPI for
`f` equal to 8, 9 or 10, with shapes 1 through 6, the six angles above and both
density sources. Four independently saved Native matrices contain 864 fresh
RGBA and alpha patterns at shifted positions; every component matches exactly.
Screen pitch uses the stored tone resolution divided by frequency, retaining
the fractional value until basis rounding. The same effect-context restrictions
apply. Other resolutions, frequencies, angles and contexts remain unsupported.

The radial primitives with selectors 8 through 24 support the eight measured
frequencies and six angles at 72 dpi, with both density sources. An independent
1,632-cell Native matrix crosses all those controls using fresh RGBA, alpha
patterns and offsets; every component matches exactly. Normalized angular
radius coefficients define the primitive geometry. Count-controlled radial
growth and complementary corner holes generate the density screen, using the
same periodic traversal and dither as the other shapes. These coefficients are
geometry parameters, not sampled screen images. The raster effect-context
restrictions above still apply.

Noise screens support the measured 72-dpi raster states with sizes 10, 23, 30,
999 or 1000, coefficients 0, 1, 100 or 1000, angles 0, 45, 90 or 135 degrees,
and both density sources. The stored frequency is inactive for noise; the eight
frequencies listed above are accepted. The raw size and coefficient words are
available through `LayerToneEffect` without discarding future values. The
measured UI bounds are size 10 through 1000 and coefficient zero through 1000;
the listed finite settings apply to the earlier raster contexts. Standalone
image-color noise with a zero-leading raster trailer and stored 60 LPI now
accepts both UI ranges at 72 and 600 dpi, integer angles from 0 through 359
degrees and integer positions from -100 to 100 on each axis. See
[layer effects coverage](layer-effects-status.md) for the individual comparisons.
The function uses a fixed permutation and unit-gradient
basis, single-precision cubic interpolation and a density mapping generated from
512 by 512 samples. These coefficients define the function independently of
source images; no sampled screen image is embedded. Density projects Q12
luminance through source alpha before the mapping, while image-color mode
compares alpha separately to preserve white noise pixels. A 256-level scalar
matrix, a 128-cell RGBA calibration matrix and an independent 192-cell holdout
with fresh colors, offsets and constant or spatial alpha match exactly in every
RGBA component. A further 640-cell parameter calibration and independent
320-cell matrix cross the listed sizes, coefficients, angles and density sources
with new colors, alpha patterns and offsets, again matching exactly. Rotation
repeats each quarter turn while the stored angle selects the stretch axis.
Clamped axis frequencies select one or one-and-a-half octaves. A bounded
cache holds up to 160 mappings keyed by the clamped frequencies, octave
and pattern origin. A separate Native promotion
of the old 8-LPI diagnostic confirms that the inactive frequency does not change
the noise pixels. The same raster effect-context restrictions apply.

At 72 dpi, the raster tone state also supports layer opacities 0, 1, 17, 63,
127, 128 and 255 in addition to 256. Its enabled opacity-reflection control
applies opacity before generating the tone: expand source alpha to the repeated
16-bit word, multiply by opacity, divide by 256, then take the high byte.
For example, alpha 169 at opacity 127 becomes 84; multiplying the original
byte directly would give 83. The binary tone output receives no second opacity
factor. After a 96-cell calibration, an independent 576-cell matrix crosses all
24 shapes, six partial opacities, both density sources and fresh random or
spatial RGBA inputs with exact agreement. At the same resolution, mask-bearing
pixel layers also support these tone controls and partial opacities. Native
mask creation sets the pixel-plus-mask layer flags to 3; preserving mask cache
references on a pixel-only flag value of 1 does not establish a valid Native
input. The mask applies after tone generation, retaining the resulting binary
colors while scaling output alpha. A separate independent 576-cell matrix
crosses all 24 shapes, opacities 17/127/256, four constant or spatial mask
patterns, both density sources and independently shifted mask positions; every
RGBA component matches exactly. A four-cell Native construction pilot also
matches. Other raster effect-context restrictions still apply; partial opacity
or masks for other resolutions remain unsupported.

`LayerToneEffect::specified_density_percent_raw` reads the separate stored
density percentage. CSP fill tones use color-source selector 2 for "use
specified density"; a measured 17-percent control stores 17 in this word.
The API preserves the word for other selectors and future values. A measured
solid-fill layout now supports selector 2 Noise tone at 72 dpi, 60 LPI, size 23,
coefficient 0, angle 45 and position zero. This initial subset requires a
256-by-32 RGB8 canvas, normal full opacity, a root-level solid primitive and a
present full-white Gray8 mask. These restrictions apply to the noise fill. Generation uses the specified percentage,
rounded to a byte before querying the generated noise distribution, followed
by a floating-point noise comparison; the underlying solid RGB is independent
of this density. Eight calibration snapshots and eight fresh independent
density/color snapshots match every RGBA component exactly, including both
endpoints and independently changed solid colors. They were saved, exported
and reopened in CSP before the Rust comparison. This primitive path does not
decode or substitute the fill layer's default-white render-cache metadata. A missing
fill cache is not replaced with a guessed raster density.

Simple Tone also supports a circular specified-density solid fill at 72 and
600 dpi with 5–85 LPI, integer angles below 360 degrees, position zero
and full opacity. Project the fractional pitch onto the two axes before
rounding. Reduce canvas coordinates to one lattice cell and use the stored
percentage to select a radius. Candidates reached in the same radial step
are taken in row order. Small diagonal cells switch to scan order with
the lattice vertex last at contact. Three measured transitions keep a
whole radial shell together, changing the rounded count by one site.
Apply the mask after screening, independent of inactive gradient bounds
in the solid record. The [fill comparisons](layer-effects-status.md)
cover sampled frequencies, angles, masks and densities. Other shell
transitions and nested or clipped fills remain unverified.

The stored "reflect layer opacity" word is available through
`LayerEffects::tone_opacity_reflection_raw`. At 72 dpi, an unmasked,
normal-blend pixel tone also supports this switch off: generation uses the
unattenuated source alpha and ordinary layer opacity scales the binary
output. An independent 576-cell matrix crosses all 24 shapes, six partial
opacities and both density sources using fresh RGBA inputs. Another 96 cells
cover opacity zero and full opacity for all shapes and both density sources;
all components agree exactly. Masks, clipping, other blend modes and other
resolutions with this switch off remain outside this qualification.

At 72 dpi, unmasked normal-blend pixel tones also support posterization with
one through eight nodes. The enable word and complete raw node list are
available through `LayerEffects::tone_posterization_enabled_raw` and
`tone_posterization_points_raw`. Image-color mode first converts RGB to the
measured grayscale byte, then posterizes grayscale and transparency separately.
Luminance mode first converts grayscale into transparency, then posterizes that
alpha. Reflected opacity follows these operations. After grayscale and color
calibrations, an independent 768-cell matrix crosses all 24 shapes, both opacity
reflection settings, both density sources and all eight node counts. Opacities
and fresh RGBA patterns are distributed across that matrix; every component
matches exactly. Masks, clipping, other blends and other resolutions remain
outside this posterization qualification.

`LayerToneEffect::dot_position` retains the stored X/Y coordinates. The
measured 72-dpi unmasked, normal-blend pixel context admits positions `(0,0)`,
`(-7,3)`, `(7,-3)` and `(1,1)`, with either opacity-reflection setting and
posterization off. The standalone circle and noise screens described in
[layer effects coverage](layer-effects-status.md) admit additional positions.
Pattern movement retains the world's 256-pixel render-tile boundaries and
shifts the initial screen point inside each tile. Noise additionally rebuilds
its unrotated 512-square empirical distribution for the stored origin. The cache
evicts the oldest entry when inserting a new mapping at capacity.
After a one-pixel tile-boundary failure was retained and corrected, a fresh
864-cell all-shape matrix and the unchanged independent 480-cell noise-control
matrix agree exactly in every RGBA component.

At 72 dpi, an unmasked normal-blend pixel tone can also use layer color.
Layer color maps the generated tone's black and white pixels after tone
generation. A separate 576-cell matrix covers all 24 shapes, both density
sources, two stored color-word pairs, opacity 17/127/256 and fresh opaque
and spatial-alpha inputs; every RGBA component differs by at most one.
A further fresh 768-cell matrix crosses all 24 shapes, both density sources,
opacity reflection off/on, posterization off/on, two raw color-word palettes
and opaque/spatial-alpha inputs. Opacity 17/127/256, the four admitted pattern
positions and one through four posterization nodes are distributed across
that matrix; every RGBA component matches exactly. Posterization operates
before tone generation and its opacity-reflection stage; layer color follows
generation. A former unreflected-color diagnostic was separately saved and
exported in CSP with its original source pixels and settings, also matching
exactly. Masks, clipping and other resolutions remain outside this combined
qualification.

For a standalone normal raster layer without a mask or clipping, the
60 LPI circular screen at 45 degrees also supports density controls at
600 dpi. Both 72 and 600 dpi were checked with image color and luminance,
at full opacity and half opacity, with and without the default two-node
posterization. At half opacity the reflection switch determines whether
opacity changes dot coverage or attenuates the final ink. Posterized
screens without layer color were also checked at offset (-7,3) at half
opacity. The renderer shares the 72 dpi node evaluator for up to eight
nodes. The new measurements only cover the default pair at 600 dpi.

An additional eight-condition calibration/independent subset covers layer color
with a luminance-density circular tone at 72 dpi, 30 LPI and 45 degrees,
opacity reflection on, posterization off, position zero and full-image range 0.
Besides plain opacity 127/256, it admits a black-outside mask at opacity 128
and a clipped tone at opacity 255 over one plain opacity-256 base. Generation
still precedes layer color; the existing output mask and clipping stages are
retained. Fresh inputs and endpoints, including actual canvas and tile crossings,
match exactly in RGBA. Other masked/clipped colored-tone states remain rejected.

The six blend-qualified pixel-tone shapes (raw 1, 2, 6, 7, 8 and 24) also admit
layer color with all 28 supported leaf blend modes in a separate finite subset.
It requires 72 dpi, 30 LPI, angle zero, full layer opacity, opacity reflection on,
posterization off, pattern position zero, stored noise size 30 and coefficient
zero, without masks or clipping. Generation precedes layer color, and the
existing blend arithmetic then combines the colored tone with its backdrop.
A 56-cell order calibration and a fresh independent 336-cell matrix cover
the six shapes, all leaf modes and both image-color/luminance density sources.
Two fresh palettes, opaque/spatial source alpha and opaque/partial backdrop
alpha are distributed across the independent matrix. A further fresh 56-cell
holdout crosses all leaf modes and both density sources with non-byte-replicated
raw color words; shapes and two palettes are distributed across that holdout.
These three Native documents retain their complete source and backdrop caches
and were saved, exported and reopened before comparison. Every compared RGBA
component differs by at most one. This extension uses the existing tone,
layer-color and blend calculations without a separate fitted color table or
additional pixel buffer. Partial layer opacity, other frequencies, angles,
posterization, shifted patterns and clipping stacks remain outside this
colored-blend qualification and are rejected.

For the same 72-dpi masked pixel-tone context, the Native effect range
"masked image" (`EffectRangeType` 1) applies the Gray8 mask to source alpha
before tone generation. The mask product is quantized to eight bits before
the separate reflected-opacity operation; it is not applied again to the
binary output. A four-cell order calibration and an independent 576-cell
matrix cover all 24 shapes, opacities 17/127/256, four mask patterns, both
density sources and shifted mask coordinates with exact RGBA agreement.
Other effect-range values and contexts remain rejected.

For the EX raster records at 72 dpi, the feathered-mask comparisons cover
all 24 shapes at 60 lpi and 45 degrees, plus circular tones at half opacity
with both density sources, posterization and opacity reflection. With an
edge and a screen, range 1 masks their shared source once. Range 0 masks
the expanded envelope and the ink independently at placement. Watercolor
instead feeds its output to the screen. In range 1 both stages read through
the mask, so a cropped water result uses its updated canvas origin for the
second lookup. This also holds with layer color enabled. See the
[comparison matrix](layer-effects-status.md) for the measured contexts.

For the measured two-raster clipping pairs, one layer has the default
72 dpi effects at full or half opacity, with or without a black-default
mask. The other layer is plain at full opacity. For a screened base, apply
opacity to screen density. Leave the edge underlay and line at full
strength and skip the final group attenuation. For a screened upper layer,
attenuate its line separately before applying the output mask. Even when
the line truncates to zero, a positive input with positive mask and opacity
still participates in the last Multiply interpolation. If the upper raster is masked, place its branches directly over the
base, preserving base alpha at each step. The extracted line multiplies
the screen **and the base visible through it**. Over unscreened watercolor
it uses Normal. For a reflected 3 px edge with a line, paint the edge
underlay and the line separately. At a break in an opaque run this
clipped underlay can pick up translucent coverage across the break.
The isolated layer retains the opaque-run rule.

In the same masked raster setting, line extraction reads the original
pixels independently of watercolor and tone. In image range the two
outputs receive the mask separately before the line is placed over water
(Normal) or screened ink (Multiply). For a nonempty line sample attenuated
to zero by a positive mask, Multiply still interpolates each nontransparent
backdrop channel as `(255 * backdrop + line) / 256` with truncation.
For extracted lines with the default reflected 3 px edge, the underlay
retains the outermost opaque sample. Across a gap the opposite opaque run
contributes along the row or column through distance four, with coverage
255 through three and 127 at four. Separate isolated-point and gap controls
distinguish this from diagonal expansion. These measurements cover default
line controls on black-default feathered masks.

Layer and mask translations use separate cache origins. Add the layer
offset to its render cache offset for pixels. For the mask, add the layer
offset, relative mask offset and mask cache offset. A (-109,+94) drag on
the 256 px ramp resulted in a (-256,0) mask origin with a (-147,-94)
mask cache offset. The linked drag moved the pixel cache too. Sampling
the screen still uses canvas coordinates. White-default masks with flag
1 retain full coverage outside the stored mask. The translated controls
include both mask orders and the full edge, line, tone and color stack
with all three boundary choices.

For an unmasked ordinary raster with both inks and default thresholds,
the preview controls cover all 31 nonempty combinations of boundary,
line, circle screen and layer color at full and half opacity. Watercolor
uses continuous gray even in monochrome. Standard watercolor with a
screen converts after filtering RGB. Vivid watercolor and unscreened
standard watercolor convert first. For a gray screen, quantize the ink
word before applying alpha.

At half opacity a plain line falls below the default monochrome alpha
threshold, including when paired only with screen and optional color.
A boundary instead keeps the line branch at full opacity for conversion
and attenuates it during placement. A reflected monochrome border can
therefore vanish while its line remains. For gray, the separated border
repeats the opaque sample at a cache boundary. Place line and watercolor
separately, so two fully covered samples at half opacity yield alpha 190.
Screened combinations reflect opacity into density before multiplying
the line over the result. Apply layer color separately to each branch.

For masked gray and monochrome previews with both inks enabled, the
measured single effects are the default white edge, line, circular tone
and layer color. In monochrome image range the expanded underlay is
binarized before the mask attenuates it and the original ink separately.
A shifted mask over dark pixels checks the resulting intermediate RGB as
well as alpha. In masked-image range the alpha threshold instead sees the
masked input. The controls use full layer opacity and default thresholds.

In masked-image range, a two-ink monochrome watercolor preview
thresholds the mask independently. Keep the original source alpha at
mask values 128 through 255. Below 128 set alpha to zero, clearing
source RGB only at mask zero. The retained color at 1 through 127
affects the minimum source weight of the standard blur. When screening
the expanded watercolor, threshold the mask again at the new origin.
The white edge paired with line extraction or a circular tone also
uses this independent mask threshold before forming the envelope. In image range the mask
remains fractional during placement. These checks cover a black-default
feathered mask at full opacity and default preview thresholds.

At 72 dpi, unmasked pixel tones with selectors 1, 2, 6, 7, 8 or 24 additionally
support the 28 leaf blend modes. Tone generation, including reflected layer
opacity, precedes ordinary blending with the backdrop. A 672-cell Native
matrix crosses those six shapes, all 28 modes, both density sources and opaque
or random-alpha backdrops; it includes 336 independent controls. RGB components
agree within one and alpha agrees exactly. The prediction uses generated tone
pixels and the previously qualified generic blend renderer. Masked blend
combinations remain outside this finite qualification.
Pixel flags and a present RGBA cache do not override active correction-renderer
metadata: a pixel layer retaining `SpecialRenderType` 13 is rejected explicitly.
Other active pixel-renderer selectors are also rejected.

Unmasked 72-dpi pixel tones support both clipping roles with one ordinary,
normal-blend, full-opacity pixel companion. Reflected opacity enters tone
generation before clipping. A tone base receives no second opacity factor on
the completed clipping stack. After a 32-cell order calibration, an independent
576-cell Native matrix crosses all 24 shapes, both roles, opacities 17/127/256,
both density sources and fresh opaque or spatial-alpha inputs; every RGBA
component matches exactly. Masked or blended clipping, additional active
effects and stacks with multiple visible clipping companions remain rejected.

Line extraction evaluates the measured raster, normal-blend, full-opacity
state with width adjustments 0 through 5, optional one- through eight-node
posterization and the default variant. With posterization disabled, it retains
source alpha. Enabling posterization quantizes luminance and inverse alpha
before white compositing; for example, source alpha 128 becomes 127 and alpha
63 becomes zero with the default nodes. Each node stores an input position
0 through 255 and output density 0 through 100 percent. For an input below
a node's position, its candidate gray is `min(255, (100-density)*256/100)`
with integer division. The table takes the minimum of all eligible candidates,
including nonmonotonic density sequences; input zero remains black and input
255 remains white. An independent 192-cell Native holdout covers one, two,
three, four, five and eight nodes, asymmetric positions, nonmonotonic densities,
and density endpoints, with exact RGBA agreement. Empty lists have produced
nonrepeatable Native output and remain rejected; their raw metadata is readable.
The renderer then applies directional compass kernels and the measured running-minimum
product, rounding after each enabled direction. Disabled directions skip that
product. Widening multiplies shifted baseline values and rounds each product.
Those baseline values are evaluated outside the cache against a white source
halo. For widened single blocks the top corner baselines can also receive
directional responses from the opposite bottom corners. The model cycles
rows 253–255, compares each right-side response with the local gradient,
and caps the left-side partial product before each multiplication after
the first vertical pass, leaving the directional minimum unchanged.
The corner rule was measured with all directions enabled. Repeated native
exports of a 512×256 ramp varied at the top and bottom edges. Processing uses the complete decoded cache before canvas cropping, including its edge and corner halo
behavior. At width zero, cache axes no longer than 256 pixels use one work
block; larger axes use 128-pixel blocks. Edge-halo corners remain white at
those boundaries, while interior pixels retain real neighboring samples.
The grayscale scratch plane is charged before allocation.
An independent RGBA matrix crosses all 16 direction subsets, detection amounts
0/127/255 and black fill off/on. Separately saved fast, high and highest
precision matrices have identical full-resolution pixels. Additional controls
cover all 256 black-fill thresholds. This finite evidence does not establish
native internal arithmetic or support widths above 5 or more than eight nodes.
For a normal raster with a mask at full opacity, the source range multiplies
alpha by the mask before extraction, so black fill sees the modified matte.
Posterization quantizes the resulting inverse alpha. In the other range,
the mask scales only the completed output. Separate comparisons cover
selected clipping stacks and combinations with other effects.

One measured combined state enables line extraction and tone together on a
72-dpi unmasked normal pixel layer at full opacity. Each branch reads the
original cache; the extracted line is then multiplied over the generated
tone. Tone opacity reflection must be on and pattern position `(0,0)`.
The admitted line controls use all four, up,
or left/right directions; detection words 0/15/128/255 and black-fill
thresholds 0/127/255. A fresh 576-cell matrix crosses all 24 tone shapes,
both density sources, black fill off/on, those three direction sets and
opaque/spatial-alpha inputs. Widths 0–5, all three precision modes and the
remaining tone controls are distributed across the matrix; every RGBA
component matches exactly. Other combined contexts remain rejected. The
extra RGBA branch and grayscale scratch count toward the working-byte limit.

The line and tone posterization switches also operate independently on
their respective original-cache branches. A separate 768-cell matrix crosses
all 24 tone shapes, both density sources, both posterization switches,
black fill off/on and fresh opaque/spatial-alpha inputs. Each set of nodes
can contain one through eight points; node counts and boundary positions and
densities are distributed across the matrix. Every RGBA component matches
exactly. Sharing either posterization pass between the branches is rejected
by the calibration controls.

This combined state can also enable layer color. Each completed line/tone
branch receives its own color mapping before Multiply. A fresh 768-cell
matrix crosses all 24 tone shapes, both density sources, both posterization
switches, two palettes of full raw color words and opaque/spatial-alpha
inputs. The line controls and posterization nodes are distributed as above.
All cells match within one per RGBA component. Applying color once to the
source or final composite fails the calibration controls. Decoding endpoints
before interpolation also prevents two one-byte errors from compounding
during Multiply. The same unmasked, normal, full-opacity 72-dpi context and
working-byte limit apply; other combinations remain unqualified.

Image-material renderer kind 20 can use a present leaf cache. Native default
monochrome reduction is already baked into that cache; the measured default
metadata state is accepted without applying another threshold. Texture
compositing is not baked into the same cache. Its normal, full-opacity material
state is evaluated over opaque or empty backdrops, without masks, clipping
or additional active effects. Eighteen Native documents cross six opaque
paper colors and strengths 1/30/100. A rounded white-matte intensity from the
integer RGB average, a stored tonal-reference word and final downward byte
quantization match this finite matrix within one per RGBA component. These
stages are an empirical model, with alternate models also fitting the bound.
Other contexts require the separate qualification below. This cache observation
is not support for every material effect or reduction setting.

For an unreduced full-canvas original with a missing derived pixel block,
the standalone texture path can sample the owned original directly. It
checks signed scales (absolute values 0.25–2), center, angle, rotation marker
and ordered corners. Quarter turns require integer corners. The inverse mapping
swaps and reverses axes around pixel centers before interpolation. Destination centers advance by a truncated
fixed-point step. Bilinear weights use eight fractional bits per axis,
with alpha-weighted RGB and truncated output coverage. At the boundary, upright enlargement
extends the edge pixel while quarter-turn rotations use transparent samples
for taps past the edge. Outside the quad transparent samples still contribute
the white-matte adjustment. Oblique rotations allow fractional corners after checking all four against
the pivot, angle and signed scales. At 50% and 25% the sampler reduces
the source in one or two 2×2 stages with byte truncation at each stage.
It anchors the inverse map at the first saved corner and rounds the forward
axes at the chosen resolution to eight decimal places before inversion.
This model matches [53 placement controls](layer-effects-status.md).
Line extraction retains its separate identity and stencil requirements.

A separate 32-condition Native matrix qualifies unreduced identity-frame image
materials with a black-outside Gray8 mask, either clipping role with one plain
normal raster companion at opacity 256, or unmasked Multiply. Material opacity
is 1, 127, 255, or 256; texture strengths 30 and 100 are distributed across both
16-condition calibration and reserved independent sets. The adjusted backdrop
RGB is floored and clamped first, then the ordinary alpha-locked blend applies
layer opacity, mask and blend mode. Partial backdrop alpha is retained exactly;
empty backdrop pixels remain empty. The comparisons match within one RGB byte
with exact alpha. A texture clipping base supplies no new coverage by itself.
The render cache remains full-canvas and the Original frame remains an identity
transform. An additional Native probe with an opaque background extending past
the Original rectangle confirms that contextual texture evaluation uses the
full saved cache extent; restricting it to the Original rectangle is incorrect.
Outside the separate color qualification below, these paths exclude layer
color, other active effects, masked clipping and additional clipping companions.

A separate eight-condition Native matrix enables layer color on unreduced
identity-frame texture materials. Native first floors and clamps the adjusted
backdrop RGB, maps that RGB through the existing layer-color endpoints, then
applies ordinary opacity and the byte mask through the alpha-locked mix. Mapping
the texture source before adjustment fails these controls. Four calibration and
four reserved independent conditions cover normal opacity 256 or 127, a black
outside/default-0 mask at opacity 128, and a clipped material at opacity 255 over
one ordinary normal raster companion at opacity 256. The 72-dpi canvas/cache is
1280x512 with a 256x63 Original, no reduction and effect range 0. The matrix uses
new opaque/low/spatial-alpha images and independent main/sub endpoint colors,
strengths 30/50/70/100 and four stored reference words. Every full-frame RGBA
comparison is within one RGB byte with exact alpha, including two independent
canvas/tile-boundary fields. Source pixels and all mask/cache mipmaps remain
unchanged after Native saving. A colored texture as the clipping base, additional
active effects or unmeasured structural states remain explicit failures.

A further eight-condition Native matrix enables both the material texture
control and the ordinary edge control. The edge branch expands the saved source
and performs ordinary Normal compositing; texture adjustment is bypassed while
both saved controls remain enabled. Four calibration and four reserved independent
conditions cover the same plain 256/127, black/default-0 mask 128, and clipped
255 over one plain 256 raster companion. The identity Original is 256x63 in a
1280x512 full-canvas cache at 72 dpi, with no layer color, reduction or masked-image
range. Edge widths 0.5/2/5/10 and new edge colors cross new opaque/low/spatial-alpha
inputs. Every RGBA component matches exactly, including two independent fields
that touch a canvas edge and cross an internal tile boundary. The existing edge,
mask, opacity and clipping calculations are reused unchanged. Other layer kinds,
compound clipping bases and third active effects remain explicit failures.

Another eight-condition Native matrix enables standard watercolor edges and
material texture together. Standard water evaluation produces the source for
ordinary Normal compositing, and the texture adjustment is bypassed. Both saved
controls and the underlying source cache remain unchanged. Four calibration and
four reserved independent conditions use the same four contexts and identity
geometry, with water ranges 1/2/5/20, transparency 30/100, brightness 0/100 and blur
0/3, plus texture strengths 30/50/70/100 and four reference words. New seeded RGB
and alpha inputs, including two independent canvas/tile-boundary fields, match
within one RGB byte with exact alpha. The existing standalone standard-water
kernel and compositing stages are unchanged. Layer color, reduction, other
primitive types, additional active effects and compound clipping bases remain
outside this finite qualification and are rejected explicitly.

Texture can also use the exact default material monochrome-reduction metadata
above, provided its saved leaf cache has binary alpha and visible black/white
pixels. One calibration and three independently acquired context controls
confirm that reduction is already baked before texture evaluation. The controls
rearrange the same input pixels and vary opaque paper colors, strengths 30/70/100
and an empty backdrop; they do not introduce new input color values or reduction
parameters. The renderer uses the saved reduced cache without a second threshold.
An unreduced or soft cache with these flags is rejected, including metadata-only
edits that have not regenerated the cache in CSP. Other reduction settings and
effect combinations remain unqualified.

Image-material line extraction can also use that exact default monochrome
reduction state. Unlike plain or textured materials, these Native saves retain
an unreduced leaf cache. The renderer extracts the lines first, then thresholds
the completed RGB and alpha at 128 before ordinary compositing. Thresholding
the source cache first fails the calibration controls. Two calibration documents
and four independent fresh-input controls (gray/monochrome extraction crossed
with opaque RGB/spatial RGBA inputs) match exactly in every RGBA component.
The measured context is a 256x32 canvas containing an identity 256x31 image at
the origin, normal blending, full opacity, root-level placement, no mask or
clipping, and precision selector 2. Stored line controls are black fill and
posterization off, width adjustment 0, detection word 15, all directions on,
and both monochrome scalar parameters 5.0. Other controls, frames, thresholds
and structural combinations remain unqualified. The reduction uses the live
line buffer in place and adds no image-buffer reservation.

Image materials can also use gray line extraction (method word 0). This
effect remains outside their saved render cache. After the existing line
posterization, extraction and width adjustment, native evaluation omits three
pixels around the original image quad, independently of the canvas boundary.
An independent 48-cell matrix uses new opaque/spatial-alpha inputs, original
sizes 128x63 and 7x7, widths 0–5, posterization off/on and distributed black
fill, detection, threshold, directions, precision and one through eight nodes.
All RGBA components match exactly, including the one valid pixel in each 7x7
image. The calibrated context requires an unscaled, unrotated, axis-aligned
integer image quad fully inside a 72-dpi canvas, a present full-canvas RGBA8
cache, normal blend, the opacity, clipping and mask contexts below, and no reduction
or other effects. Original bitmap pixels are not redrawn. Unknown frame
states remain explicit failures.

Monochrome image-material extraction (method word 1) additionally reconstructs
alpha-weighted density, derivatives, floating-point nonmaximum suppression and
seed-relative weak-edge following. The histogram uses cached pixels within
the original image quad. Native work-block splitting, halo copying, width
adjustment and result copying run before the same three-pixel quad stencil.
The measured subset uses original sizes 128x63 or 256x31, 72 dpi, normal blend,
the opacity and clipping contexts below, fast/high/highest precision (raw 1–3),
all sixteen direction flag combinations, widths 0–5 and finite stored density/garbage parameters in
0–10. In this monochrome path the direction flags do not alter Canny extraction.
Black fill supports all replicated-byte thresholds 0–255. It compares nonzero
density against the threshold before width adjustment.
With black fill disabled the threshold retains its measured default 240.
Posterization supports one to eight stored nodes, each with input position
0–255 and output density 0–100 percent. Unordered nodes, duplicate positions,
nonmonotonic densities and endpoint positions retain the measured lookup rules.
The histogram remains based on the unposterized original-image extent; the
working image and inverse alpha are quantized before extraction. Other node
counts remain unqualified. The detection control retains its default 15.
Canvas/cache sizes are 256x32, 256x127, 256x128, 512x128 and
512x256; padded or displaced caches are not admitted by this path. Both
observed native trailer forms and the native null reduction default are
recognized only for this monochrome method. Missing schema columns, active
reduction, clipping contexts outside the subset below, layer color, other effects and
unmeasured geometry remain explicit failures. The source RGBA allocation is reused; density and
bounded work buffers and the 256-byte posterization table are charged before
allocation.

A further 64 required conditions qualify both line methods under a black-outside
Gray8 mask, either clipping role with one plain raster companion at opacity 256,
and unmasked multiply blending, each at material opacity 1, 127, 255, or 256.
Each method has separate 16-condition calibration and reserved independent
comparisons, including fractional alpha and distinct image data. The numeric
line kernels are unchanged. Multiply is admitted only for an unreduced,
unclipped kind-0 image material without an enabled mask or layer color; the
existing metadata, identity-frame and precision checks still apply. The
monochrome frame qualification also includes a 256x63 Original image with
1280x512 or 512x768 full-size caches. Other unmeasured geometries remain
explicitly unsupported.

Eight further Native conditions combine Monochrome extraction with layer color.
Extraction precedes the existing endpoint color mapping; coloring the raw image
before extraction fails the controls. Four calibration and four reserved
independent conditions cover normal opacity 256 or 127, a black/default-0 mask
at opacity 128, and a clipped material at opacity 255 over one plain normal raster
companion at opacity 256. The identity Original is 256x63 in a full 1280x512 cache
at 72 dpi, precision 2, no reduction and effect range 0. Widths 1/2/3/5 use density
and garbage parameters 5.0, detection 15, black fill and posterization off, and the
inactive black-fill threshold 240. New opaque/low/spatial-alpha images and color
endpoints match exactly in all full-frame RGBA components. Two independent fields
touch a canvas edge and cross an internal tile boundary. Extraction and color
kernels are unchanged. A colored Mono material as the clipping base and other
unmeasured combined states remain explicit failures.

An additional historical control retains its unchanged 18-layer input, with
sixteen 128x63 identity-frame materials in a 512x256 full-canvas cache. One
material has enabled layer color; the other fifteen remain uncolored, and
paper is visible. Native saving preserves all Original/cache planes. Both
the separate Mono/color model and the merged renderer match the complete
Native RGBA image exactly. This extends the measured geometry evidence;
it does not add a condition to the fixed mandatory matrix. The former
rejection expectation and its failed regression record are retained locally.

A separate 32-condition Native matrix covers enabled Gray8 masks on the Gray
line method at precision 2, normal blend, opacity 1, 127, 255, or 256, both
black/default-0 and white/default-1 mask pairs, and both effect ranges. The
ordinary range extracts lines before applying the mask. The masked-image range
first quantizes source alpha as `floor(alpha * mask / 255)`, extracts lines from
that source, and consumes the mask once. Calibration and reserved independent
sets each contain 16 conditions; all RGBA bytes match exactly. Eight independent
cases touch a real canvas edge and cross an internal 256-pixel tile boundary.
The image frame remains an identity transform with a full-canvas render cache.
Native may save the white mask in a larger, tightly tiled frame to retain a
shifted mask outside the canvas; that frame must cover the whole render cache.
This range qualification excludes clipping, layer color and other active effects.

Another 32-condition Native matrix qualifies the corresponding Monochrome
method with the same mask pairs, opacity values, precision and effect ranges.
Its Original-image histogram is collected before the source mask is applied.
The masked-image range then quantizes source alpha by the byte mask, rebuilds
the gray work plane, and extracts lines using those Original-image thresholds.
The mask is consumed once. Both 16-condition sets match exactly, including eight
independent cases that touch a canvas edge and cross an internal tile boundary.
The existing histogram and bounded extraction buffers are reused; this adds no
full-size image allocation.

When unmasked, both material line methods support stored layer opacity values 0, 1, 17, 63,
127, 128, 255 and 256. Extraction runs before ordinary output opacity. A line
material can also be the base of one visible clipping sibling: that sibling
must be a plain raster layer with normal blend, no mask, layer color or active
effect, and one of the same eight opacity values. Base opacity scales the
finished clipping stack. A Native matrix crosses both methods and all 8x8
selected base/sibling opacity pairs; every RGBA component matches exactly.
The opposite clipping role is also supported: one unmasked line material may
be clipped over a plain normal-blend raster base without a mask, layer color
or active effect. Both layers use the same eight measured opacity values.
Material extraction and its own output opacity run before clipping; raster
base opacity scales the finished stack. A 64-condition Native matrix covers
both methods, four source families and the eight base opacities. A further
128-condition matrix crosses both methods and all 8x8 material/base opacity
pairs. Every RGBA component matches exactly, with the actual saved-input
render matching its frozen pre-save prediction before reference comparison.
These counts include full-opacity baselines and transparent controls. The
first matrix has 48 contexts with a visible numerical effect and 16 transparent
controls; the second has 72 numerical effects (70 exceeding one component
value), 56 transparent controls and 16 full-material-opacity baseline cells.
Multiple visible clipping siblings and other base or companion contexts
remain unqualified. The masked clipped-material subset is described below.

Both methods also evaluate enabled Gray8 masks on Native masked image materials
(raw kind 2, renderer 20, with original-image, frame and mask metadata). This
state is distinguished from kind-2 fill primitives and folders. The measured
mask context uses normal blend, the same eight measured opacity values,
the identity image frame and no other active effect. A material may be
unclipped without clipping siblings or be clipped over the single plain raster
base described above or provide the masked base for one plain normal-blend
raster clipping sibling. Both layers use the same eight measured opacity
values. Masks on the plain raster companion, multiple visible siblings and
combined active effects remain unqualified.
Zero-default masks use masking flag 0; white-default masks use flag 1. Measured
older Gray snapshots with flag 0 and white default are also recognized. Other
fallback flags remain unqualified. Extraction and its three-pixel frame stencil
run before ordinary mask alpha multiplication.

Mask pixels alone do not describe every measured Native result. When a
white-default mask mixes populated and empty 256x256 tiles, the empty-payload
regions of an unclipped material retain neutral RGB 128 in the line work
plane, with prepared alpha unchanged. For either clipping role, an empty
tile in this mixed map instead contributes no source pixel. A clipped
material preserves its raster base; an empty masked material base also
suppresses the clipped raster sibling at those pixels. Entirely empty and entirely populated masks use the ordinary kernel.
The renderer reads actual block-payload presence to preserve this distinction;
it does not look up reference-image pixels. This mixed sparse path requires a
full-canvas mask at zero offset, a canonical 256-pixel grid and ordered native
one-channel blocks. Its tile-presence buffer is charged before allocation.

Independent matrices cover 64 zero-default mask conditions across both methods
and two further 32-condition white-default matrices for Gray and Monochrome.
They use opaque/spatial-alpha source images, constant and spatial masks, and
sparse versus explicitly populated white controls. All RGBA components match
exactly. Original pixels, effect payloads, frame, mask values and source caches
remain unchanged in these full-opacity measurements. Two additional Native
matrices contain 64 zero-default and 64 white-default masked opacity conditions.
They cross both extraction methods, opaque and spatial source alpha, constant
and spatial masks, and the eight selected opacity values, with every RGBA
component matching exactly. Sparse-white and explicitly populated white masks
also agree at opacity 1 and 127. Extraction and the sparse work-plane handling
run before the existing ordinary output-opacity and mask arithmetic.

Masked clipped materials have a separate 128-condition Native qualification.
The first 64 conditions cover both methods, opaque/spatial-alpha inputs,
zero/white mask defaults, constant/spatial/random/circular and sparse-white
masks, and all eight raster-base opacities with material opacity 128 or 256.
Six previously unopened documents (48 conditions) independently confirm the
sparse clipping rule after a retained failed first comparison; 16 previously
seen conditions are calibration only. Another 64 conditions include all eight
material and raster-base opacities in each document, with rotated associations
to the eight mask patterns. This is a finite representative intersection, not
a full Cartesian product. The prior unmasked matrix separately crosses all
8x8 material/base opacity pairs. Every RGBA component matches exactly.
The latter 64 conditions include 24 with a numerical visible contribution,
32 transparent opacity controls and eight with no contribution from the mask.
Every source cache, original bitmap, world-mask value, mask default, tile
payload presence, effect payload and frame remains exact, except that Native
may clear a computed material cache at zero opacity. Rendering the actual saved
input must equal the frozen pre-save prediction before reference comparison.
The ordinary raster base cache is always compared strictly.

Masked image materials also have a separate clipping-base matrix: 64 Native
conditions cross both extraction methods, opaque/spatial-alpha inputs,
zero/white mask defaults and eight selected base/sibling opacity pairs with
rotated mask patterns. These are representative intersections, not a full
Cartesian product of all mask and opacity settings. Extraction and masking
precede the raster sibling's alpha-locked blend, then material-base opacity
scales the finished stack. Empty tiles of mixed sparse-white masks suppress
the complete stack. A failed first comparison is retained; six previously
unopened documents (48 conditions) independently confirm the corrected rule,
and 16 previously seen conditions are calibration only. Every RGBA component
matches exactly. All material and raster caches, including zero-opacity base
caches, all original bitmaps, world masks, defaults, payload presence, effect
payloads, frames and tree state remain exact in this matrix.

One formerly rejected input is separately saved and exported in Native with
its original ID and input bytes retained. The whole output and its sixteen
control cells match exactly after strict input and reopen checks. Its raster
companion has no alpha overlap with the base, so this is a guard/preservation
control (one admitted context and fifteen baseline/control cells), not another
nontrivial clipping measurement. The independent matrix supplies that evidence.

An additional 32-condition Native matrix places these masked line materials
and their plain raster companions inside normal or pass-through folders.
It crosses both extraction methods and both outer-folder modes with eight
representative cells per document: depths one or three, mixed normal/pass-through
inner folders, the eight selected outer-folder opacities, and both material
clipping roles. Material opacity is 256, raster opacity is 128, the source is
spatial-alpha RGBA, masks use the white default, and paper remains outside the
folders. These are selected intersections, not a Cartesian product of all
folder, opacity and mask states. Every RGBA component matches exactly without
changing the extraction or generic folder algorithms. Twenty-four cells differ
numerically from their full-folder-opacity controls; eight do not. Actual saved
inputs reproduce the frozen predictions before reference comparison. All leaf
originals, plain raster caches, world masks, tile presence, frames, folder
metadata and tree state remain exact. Native clears four computed material
caches under zero-opacity ancestors; those bounded controls still reproduce
their frozen output. The working-set checks include the additional nested
folder buffers and reject a depth-three path when the configured depth limit
is two.

All original bitmaps remain unchanged. Outside the zero-opacity layer or ancestor
controls, source caches remain unchanged. Native may clear those computed render
caches or fold mask offsets into a new tile
frame. The qualification records strict cache and world-mask comparisons:
mask differences are permitted only outside the three-pixel valid line rim,
and rendering the actual saved input must still equal the frozen pre-save
prediction before comparing the Native PNG. Other opacity values, clipping,
reduction, color and combined-effect contexts outside this subset remain unqualified.

In standalone zero-opacity controls, Native saves clear the computed material
render cache to transparent while retaining the original bitmap and settings.
The measured material-as-base clipping controls retain the unbaked cache even
with zero base opacity. In the opposite role, a zero-opacity clipped material
may have its computed cache cleared while the raster base cache remains exact.
These saved states match the pre-save predictions; rendering continues
to use the present leaf cache and does not redraw original bitmap pixels.
When an image material records an original mipmap reference, that reference must
resolve to an external block-data object. A dangling original reference is an
explicit error even if the computed leaf cache is present. This check inspects
the object header without allocating or decoding the original pixels.

Active proof-preview metadata accepts the retained legacy intent value zero
and current CSP intent values one through four. Unknown stored intent values
are rejected before output; they do not inherit the raw-RGB export behavior of
the measured proof states.

Raw method and monochrome density/garbage parameters are available through
`LayerLineEffect`; reading them does not imply rendering support.

`Database::layer_color_effect` exposes enabled main/sub color words.
`Database::layer_effects` preserves bounded versioned payloads and named effect
sections, with typed outer-edge, watercolor, tone, texture and line views. Line
controls retain the black-fill switch and inverse threshold word, raw width
adjustment, inverse detection amount and four direction words.
`Database::line_extraction_precision_raw` separately retains the saved precision
selector, including unknown integers and absent metadata. Texture
retains raw strength and tonal-reference words. The tone view exposes
the stored resolution, frequency, image-color/luminance selector, dot shape and
angle without implying rendering support. Individually selected and reopened
UI controls establish shape codes 1–24 in menu order, with circle at 1; the
reserved word previously mistaken for shape is retained in the raw section.
Unknown controls remain in the raw
section. Watercolor retains both
styles' controls, including `vividness()`, and unknown expression selectors
without implying rendering support. `Database::canvas_color_settings` separately
preserves legacy source/destination profiles, modern simulation profiles,
intent/library selectors and opaque adjustment data. For an RGB destination,
native PNG exports tag `CanvasSimulateDstProfile`. With a CMYK proof destination,
they can use the host's RGB working profile instead of the stored
`CanvasSimulateSrcProfile`; that working profile need not be in the document.
Profile names never trigger
host-profile lookup. Aggregate UTF-8
name, ICC and adjustment sizes are checked before allocation using
`Limits::max_color_settings_bytes`; effect payloads have their own byte limit.
`simulation_intent()` exposes the native dialog's canonical values through
`ProofRenderingIntent`: 1 perceptual, 2 saturation, 3 relative colorimetric and
4 absolute colorimetric. These are not ICC header intent numbers. Stored zero
displays as perceptual in the measured version but is not selectable in the
dialog; it and unknown values remain available through the raw accessor.

Native RGB PNG probes with an assigned Adobe RGB profile and with CMYK
proof preview enabled or disabled retain the original RGBA bytes. The known
preview-enable state is accepted when RGB source and RGB or CMYK destination
profile headers are present. An independent 24-document Native matrix crosses
sRGB, Display P3 and ROMM RGB destinations with preview off/on and all four
canonical intents. New opaque, low and partial source alpha and color inputs
remain exact in every RGBA component. ICC-enabled outputs embed the stored RGB
destination bytes exactly; neither assignment nor preview changes those PNG
pixel values. Generic CMYK intent controls and a separately assigned
Japan Color profile preserve the RGB PNG and unbaked leaf bytes. A native
inverse proof curve and retained custom proof levels also leave raw RGB PNG
unchanged, including a retained inverse curve with preview disabled. Nonidentity
levels selected and changed in the native preview UI also retain the raw RGBA.
Canonical adjustment-enable value 1 is accepted with RGB-source/CMYK-destination headers, a 4160-byte
curve layout containing 32 bounded monotonic input-point arrays and 320-byte
level data. The renderer does not evaluate these display adjustments. Missing
profiles, unknown enable states and unrecognized layouts remain errors.
An ICC-enabled CMYK-preview export can embed an external working RGB profile
that differs from the stored preview source. These observations distinguish the profile tag
and proof preview from the compared RGB pixel values. The example exports raw
RGBA and optionally embeds the stored canvas RGB profile with `--embed-icc`.
Legacy source/destination fields do not provide a reliable substitute: native
legacy-only probes used a host working profile instead of the legacy RGB tag.
They remain available as raw metadata and do not change the measured raw RGB
output. Without modern source-profile bytes, automatic `--embed-icc` fails
explicitly; `--rgb-profile` supplies the export tag without a host lookup.
The canvas example does not perform a requested output-space conversion.
Proof rendering and the full additional finite matrix remain under investigation. The official
[profile-preview documentation](https://help.clip-studio.com/ja-jp/manual_jp/210_files/カラープロファイルのプレビュー表示【PRO__47_EX】.htm)
describes the canvas/preview distinction; the pixel claims above come from the
native probes.

### Explicit RGB conversion

The `render` feature also provides `RgbToRgbTransform` for caller-supplied
source and destination ICC bytes. `convert_pixel` converts three straight RGB8
channels. `convert_rgb8` returns opaque RGBA8; `convert_rgba8` converts the
three color channels while copying every alpha byte exactly, including at
alpha zero. It does not flatten, premultiply or implicitly transform saved
CLIP caches. The caller supplies the actual input color values and profiles.

The supported structural subset is version-2/4 RGB/XYZ display or input
profiles with D50 PCS headers, nonsingular colorant matrices and sampled,
gamma or parametric tone curves of types 0 through 4. Sampled curves are
monotone and bounded to 65536 entries. Parametric curves retain their encoded
piecewise branches, including stored junction discontinuities. Precomputed
RGB8 rounding boundaries use the deterministic bounded inverse without fitting
those junctions; they also preserve precision near black for steep gamma curves. LUT and
custom connection overrides, unsupported device classes, malformed spans,
missing or duplicate required tags and unsupported curves fail explicitly.
No profile-name lookup or substitute color space is used.

`ColorTransformMode::Icc` processes the matrix/TRC mapping. Perceptual,
saturation and relative selectors use that common mapping because these
profiles contain no distinct gamut tables. Absolute colorimetric additionally
uses the stored source/destination media-white ratio. No black-point
compensation is applied. This finite implementation is compared against the
independent ICC reference CMM in 72 full-frame tests: all nine ordered pairs
among sRGB, Display P3 and ROMM, four intent selectors and two fresh color
fields containing every alpha byte. RGB differs by at most one and alpha is
exact; accepting another profile is not evidence of CSP parity for it.

Twelve fixed Native conditions qualify actual opaque P3/ROMM to sRGB PDF
import for the perceptual, saturation and relative selectors: six calibration
and six reserved independent inputs generated after their respective model
locks. The eight saturation/relative cases keep the requested selector in the
PDF and the CSP preferences; two independent cases cross a 512-pixel tile
boundary on 768-pixel canvases. Full converted leaf caches and final Native PNGs match
the explicit API within one per RGBA component, and caches equal Native PNGs
exactly. Original source bytes and ICCs, owned eight-bit caches, standalone
preservation and one clean reopen were audited before comparison. Raw RGB
identity fails these controls, so this is numerical conversion evidence.

Twenty-four further fixed conditions qualify a Native composition workflow
for those two sources, the sRGB destination and the same three selectors,
with spatial and low-alpha inputs. Twelve calibration cases preceded a model
lock; twelve fresh reserved independent cases followed it, including six
768-pixel canvases crossing a 512-pixel tile boundary. The original straight
RGBA is split into RGB and A8 before Native processing. CSP converts the
opaque ICC-tagged RGB PDF, imports the original A8 as a white RGB layer,
creates a selection from that layer's alpha, masks the converted RGB and
applies the mask to the raster layer. CSP then saves the CLIP and exports
the final transparent PNG; no external alpha restoration follows Native
processing. Converted RGB controls differ from raw identity and match the
explicit API within one. Applying the mask retains the converted cache's
straight RGB, including hidden RGB at zero alpha. The original A8 is exact
in the saved input layer, converted cache and final PNG. Full-frame RGBA
agrees with the explicit API within one; cache/PNG equality uses the fixed
mutually-zero-alpha RGB exemption, since Native PNG clears hidden RGB there.
All owned cache chains were checked for CanvasId, LayerId, eight-bit format,
scale sequence and count; each document was cleanly reopened once. This
qualifies the finite RGB-plus-A8 composition route and does not establish
that direct RGBA PDF import preserves transparency.

These matrix/TRC profiles share the same numerical mapping for perceptual,
saturation and relative selectors. The finite agreement does not establish
that CSP internally distinguishes those selectors. These measured routes
have not established arbitrary RGB destinations or direct RGBA import
transparency preservation. Retained
absolute-intent tests differ from normative absolute conversion. Additional
opaque movie controls with global RGB/intent changes, including import into
a canvas with actual embedded P3 profiles, match sRGB/perceptual values or
raw input rather than the requested output in those measured contexts.
Those controls do not qualify additional matrix rows or exclude every other
Native route. `CspImport` is therefore rejected by this RGB API; no broader
measured import policy is implied. Thirty-six fixed RGB conditions are
qualified. The remaining 108 comprise 96 conditions with other RGB
destinations and 12 sRGB-destination absolute-intent conditions; they remain
under investigation.

Profile bytes, dimensions and both input/output raster sizes are bounded.
Compiled table storage plus the live output is charged before allocation;
borrowed input and profile buffers are excluded from working storage.
`working_bytes()` reports the compiled storage. Three-byte RGB inputs have
their larger four-byte outputs checked separately. Native-backed resource
checks cover a dimension below the canvas size, peak working bytes minus one,
the exact peak and image, default/reporting and malformed input length.

The example converts packed RGB8, or RGBA8 with `--alpha`, and tags the PNG
with the actual destination ICC. Its intent argument is 1 perceptual,
2 saturation, 3 relative or 4 absolute:

```console
cargo run --features render,image --example convert_rgb -- input-rgba8.raw 256 32 source-rgb.icc target-rgb.icc new-output.png 1 --alpha
```

### Explicit CMYK conversion

The `render` feature provides `CmykToRgbTransform`, separately from canvas
reconstruction. Call `new(source_icc, destination_icc, limits, options)` with
actual input/output profile bytes and `ColorTransformOptions`. `convert_pixel`
takes four CMYK ink bytes and returns three RGB bytes; `convert_cmyk8` takes
tightly packed CMYK8 and dimensions and returns opaque RGBA8.
`convert_cmyka8` takes tightly packed CMYKA8 and returns straight RGBA8,
copying every alpha byte exactly without flattening or premultiplication.
RGB is converted even at zero alpha. Callers decode container-specific ink
polarity and transparency into this explicit layout. Input bytes
mean C/M/Y/K, with 0 for no ink and 255 for full ink. They are not RGBA bytes.
The API does not decode TIFF files, find installed profiles or perform proof display.

`ColorTransformMode::Icc`, the default, uses the ICC reference pipeline's single
legacy-Lab normalization for `mft2`. Select `ColorTransformMode::CspImport`
explicitly to reproduce the measured CSP import. The latter includes an
additional legacy-Lab normalization observed with `mft2` tags, including in
version-4 profiles; this is a measured compatibility rule, not an ICC standard
rule or proof of CSP's internal implementation. Normalized Lab may exceed its
nominal range before conversion to nonnegative XYZ. Version-4 LUT sources use
inverse perceptual reference-black PCS adjustment only for perceptual intent;
saturation and relative colorimetric do not receive that adjustment. Absolute
colorimetric additionally applies the stored source/destination media-white
ratio before the RGB destination matrix. Profile data supplies the LUT, input/output curves,
colorants and gamma; no profile names or measured pixel lookup table are used.

The accepted structural subset is a version-2/4 CMYK/Lab printer profile with
an eight-bit `mft1` or sixteen-bit `mft2` intent-selected A2B LUT, and a
version-4 RGB/XYZ display profile with matrix colorants and type-zero parametric
curves. Perceptual selects A2B0, saturation A2B2, and relative or absolute
colorimetric A2B1, with the ICC-defined A2B0 fallback when the selected tag is
absent. Both profiles require D50 PCS illuminants. LUT grids are bounded to
2 through 33; `mft2` input/output curve counts are bounded to 2 through 4096.
RGB LUT overrides, multi-process overrides and malformed required tags fail
explicitly. `CspImport` additionally rejects the unqualified version-4
`mft1` path. Processing uses full four-dimensional linear interpolation and
2048 sampled inverse-curve entries. Accepting a profile in this structural
subset does not establish CSP parity for that profile.

`Limits` bounds aggregate profile bytes, dimensions and both input and output
byte counts, including the fifth alpha byte when present. The
working budget charges the compiled tables plus live output, including variable
curve-table sizes, before allocating them. Borrowed input buffers, caller-owned
profiles and temporary stack variables are excluded. `working_bytes()` reports
the charged compiled storage before output allocation.

Seven independently frozen Native conversion conditions match within one per
RGBA component in CSP 5.1.5 EX: three `mft1` cases, two version-2 `mft2` cases
and two version-4 `mft2` cases. Each includes 8192 opaque CMYK8 samples with
new random and boundary inks; independently changed source input/output curves
are also included. These are seven conversion conditions, not 57344 independent
parameter settings. The measured source profiles use nine-point LUT grids,
256 input entries and 2 or 256 output entries, with the same destination
matrix/gamma profile and perceptual settings. Native converted caches equal
Native RGB PNGs exactly, and all documents were saved and reopened. Five
additional calibration/paired-control documents, including the original failed
hypotheses, now also meet the tolerance without reacquiring their Native output.
The default `Icc` mode is separately compared against the ICC reference CMM;
its sixteen-bit LUT output is not claimed to match CSP's import.

The separate example reads raw CMYK8 and writes a new PNG tagged with its
actual destination RGB space:

```console
cargo run --features render,image --example convert_cmyk -- input-cmyk8.raw 256 32 source-cmyk.icc target-rgb.icc new-output.png
```

Append `--csp-import` to request the measured CSP import behavior and `--alpha`
for five-byte CMYKA8 input. `--intent=1`, `--intent=2`, `--intent=3` and
`--intent=4` select perceptual, saturation, relative and absolute colorimetric;
the default remains perceptual. Twelve additional fixed Native conditions cover
perceptual alpha conversion: six calibration and six independently frozen
cases across version-2 `mft1`, version-2 `mft2` and version-4 `mft2` sources.
Opaque and spatial alpha inputs include all 256 alpha bytes. Three independent
cases cross actual 256-pixel tile boundaries on a 768-pixel canvas. Full Native
RGB components differ by at most one and alpha is exact, with sources, profiles,
owned eight-bit caches and one clean reopen checked before comparison. The
existing twelve opaque conversions remain byte-identical. This extends the
measured perceptual CMYK subset; other profile layouts remain
unqualified. RGB processing uses the separate finite API described above.
An imported CLIP cache is already RGB. Its legacy source/destination profile
fields can record conversion history; `render_canvas` must not apply that
transform again. Raw cache rendering and explicit conversion are tested separately.
The official [file-opening documentation](https://help.clip-studio.com/ja-jp/manual_jp/210_files/ファイルを開く.htm)
describes CMYK TIFF import conversion; the numerical qualification above comes
from Native saved documents and exports.

An additional fixed matrix covers the other three CMYK intents across the
same three source-profile structures and opaque or spatial alpha. Eighteen
completed calibration conditions and eighteen fresh independent conditions
match Native converted caches and final PNGs within one per RGB component,
with exact alpha. All independent sources and predictions were fixed after the
numerical model lock and before their Native exports. The earlier version-4
saturation failure is retained; removing the perceptual-only PCS adjustment
is confirmed by two fresh saturation inputs, while the old candidates differ
by up to fourteen. The final calibration document passed one explicitly
authorized diagnostic reopen without saving; its original failed reopen
record and unchanged saved bytes are retained. All thirty-six additional
conditions now qualify, together with the earlier twelve perceptual cases:
forty-eight fixed CMYK conditions. This finite result does not complete the
remaining RGB or full color-management matrix.

## Measured arithmetic distinctions

Normal and non-normal paths use different alpha quantization. Normal-mode
pilot data quantizes inverse source alpha to a `32767` scale before truncating
the remaining destination alpha. RGB separately rounds source alpha to a
`32768` scale, then truncates the division by output alpha to a Q15 weight.
The two divisions must remain separate. This also produces the observed
low-alpha RGB wrap without a special case. A complete alpha-pair plane at
fixed colors matches native RGBA exactly. Pass-through group RGB also truncates
its weight to Q15 after rounding output alpha; two independent measured
before/after group reductions match exactly. Non-normal color interpolation
uses the rounded normal-over alpha as its denominator. Some modes emit a
saturated alpha sum while retaining that denominator for RGB. Multiplication
rounds after the source-alpha and backdrop-alpha interpolations, followed by
a truncated Q8 interpolation. Its opaque-backdrop color/alpha cube matches
exactly, and the translucent-backdrop boundary cube is within tolerance.
An independently measured arbitrary-alpha clipped-stack blend also matches
exactly with this order. These
are bounded measurements, not a universal exactness claim. Several modes also
quantize their intermediate color before the final alpha interpolation. Screen,
soft light and vivid light quantize the pure mode color first. Hard light's
bright branch rounds its product before doubling the screen result. Glow
dodge rounds the source-alpha product, then truncates its division to a byte
before the final interpolation. Glow addition clamps and quantizes after
applying source alpha, with exact half ties downward. Nonseparable modes use quantized luminance with
weights `19661:38666:7209` over `65536`, and quantize both the blend color and
the first interpolation. Their upper gamut correction adds the integer
half-denominator to the signed numerator, then divides toward zero before
adding luminance. Retaining a fractional half changes negative differences
with odd denominators. Standalone leaf alpha is multiplied by opacity before
the mask. Isolated-folder masks follow the same order. Clipping bases instead
defer opacity until after masking and the clipped siblings; native opacity128
and opacity255 paired probes preserve the full-opacity stack's RGB exactly.
On the measured EX pass-through folders, truncate the combined weight to
Q15 as `(opacity * 128 * mask) / 255` before interpolating the before/after
buffers. This supersedes the earlier byte-scale approximation. For example,
at opacity 128 and mask 254, interpolating green at alpha 1 toward opaque
blue yields (0, 0, 255, 127). A weight of 127/256 instead gives
(0, 1, 254, 127). For an isolated folder with layer color only, a stored
input-range flag does not move masking ahead of group opacity.
A generic floating-point source-over substitution does not reproduce these
calibration cases.

Other measured boundaries include source wins on equal rounded luminance for
darker/lighter-color comparison, and asymmetric hard-mix pairs `(128,127)` and
`(127,128)`. These are numerical observations from the stated CSP configuration;
they are not an official file-format specification.

現在の回帰検証は、[開発手順](development.md)に記載した内部生成データによる
通常のRustテストで行う。外部manifest・画像・rendererに依存するRust harnessと
別リポジトリに依存するPython比較スクリプトは廃止した。
本書のCSP比較件数・精度は過去の実測記録であり、現在のソースで再実行した結果ではない。
内部テストは実装の回帰を検出するもので、CSPの画素出力との同等性を新たに証明しない。
作品、画像fixture、採取スクリプト、corpusの絶対パスや非公開hashはリポジトリへ含めない。
External references must follow native UI cache invalidation. Patching a child
mode in a file and toggling only its parent can leave an obsolete compound
cache; native child-mode changes and child visibility changes are checked
against each other during acquisition. A saved setting alone does not prove
that the exported PNG used that setting.

## Rendering an individual visibility state

Use the render feature with both examples to inspect IDs and render the same document without editing it.

```powershell
cargo run --release --features "render image" --example inspect_document -- drawing.clip
cargo run --release --features "render image" --example export_canvas -- drawing.clip 1 saved.png --source-only --working-mib 2048
cargo run --release --features "render image" --example export_canvas -- drawing.clip 1 print.png --source-only --omit-drafts --working-mib 2048
cargo run --release --features "render image" --example export_canvas -- drawing.clip 1 outlines.png --source-only --omit-drafts --omit-text --working-mib 2048
cargo run --release --features "render image" --example export_canvas -- drawing.clip 1 variant.png --source-only --comp 7 --show 42 --hide 43
```

Use the canvas, comp and layer IDs from inspection. Choose a new output path for each invocation.
The work limit is in MiB and covers charged pixel buffers. High-resolution nested groups can require more than the default 1024 MiB.

* `Database::layer_comps` follows the palette chain. It excludes the manager's internal last-state record.
* `ClipFile::render_state` starts from saved visibility. An optional comp sets visibility and mask enablement by layer UUID. Layers absent from the snapshot keep their existing state. Explicit show/hide applies afterward. Showing a child still requires a visible parent. The optional export filter excludes draft subtrees with OutputAttribute 1.
* Only participating layers are rendered and checked for unsupported effects. The existing render_canvas entry point still validates hidden layers. Structural validation applies to the whole document in both paths.
* `RenderState::default()` disables derived rasters. Raster paint, raster masks and original material bitmaps are source data. Vector strokes, stream-line paths and glyphs are drawn from their editable records. The example loads installed fonts for state rendering. Check the font substitution field on the report. Unsupported source types can still fail.
* Use `--omit-text` to diagnose editable text separately from the outline and fill of its balloon. Rasterized lettering stays visible. Compare the result with a matching text-disabled export. Use the full render for the final comparison.
* Vertical text uses saved column extents to check punctuation compression and horizontal pairs. Ruby annotations use the UTF-16 parent range and the reading and font strings in tag 19. Font substitution can affect character outlines, spacing, and the border around text.
* Affine image sampling, wide borders, stream fills, balloon joins and text layout remain experimental. An exported PNG alone does not establish pixel parity. Named comp decoding has synthetic coverage, and needs confirmation against a document with an actual named palette entry.
