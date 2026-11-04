# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project follows [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- 実験的な `render` feature と `render_canvas`、描画設定・リソース報告API。
  保存済みキャッシュからの静止画合成を行い、未対応状態は明示的に拒否する。
- raw値と制限を保持する色設定・レイヤー効果metadata API、および明示的な
  RGB/CMYK ICC変換API。CSPとの互換性の実測範囲は合成ガイドに記載する。
- Typed line-extraction controls and saved precision selectors, plus measured
  RGB8 raster evaluation for width adjustments 0 through 5, optional
  posterization with 1 through 8 bounded nodes and the default variant. A
  borrowed node iterator retains variable-length metadata, including unknown
  words. Posterization quantizes luminance and
  transparency before extraction. Other contexts continue to return unsupported errors.
- Optional `build` feature and `RasterDocumentBuilder` for template-free RGBA
  documents with positioned raster layers, opacity, nested folders, mipmap
  metadata, thumbnails, and generated or explicit PNG previews.
- PNG/directory `build_raster` example supporting clip-file legacy/version-2
  metadata, canvas sizing, name/natural ordering, and glob filtering.
- 外部ファイルや別リポジトリを必要としない、生成データによるbuilder・CLI・
  公開canvas合成APIの回帰テスト。

### Changed

- `build_raster` のディレクトリ入力は指定した名前順・自然順とglobに従う。
  特定のファイル名の優先や `combine*.png` の暗黙の除外を廃止した。
- 外部CSP corpusのignored testとPython-builder比較スクリプトを廃止した。
  通常の回帰検証は内部で入力を生成し、過去のCSP実測記録とは区別する。

### Fixed

- builderが効果なしのmetadataを明示するようにし、生成した文書を厳密な
  `render_canvas` で読めない問題を修正した。
- builderの負の配置座標がrender cacheのオフセットで相殺される問題を修正した。
- Animation reading now selects tracks through the requested timeline's
  `FirstTrack` chain instead of requiring every track in its bank to belong to
  that timeline. Independent timelines sharing a bank no longer fail validation.
- Image-cel tracks without an `ImageCelName` curve now remain readable with
  empty selection keys. Other curves and inline saved values are preserved
  without inventing a timeline-wide cel selection.

## [clipfile-svg 0.1.1] - 2026-08-04

### Added

- `clipfile-svg` viewport origins independent from display size, balanced
  nested layer groups, loss severity and omission policies, report merging,
  one-point dot counts, and complete skip-reason counts.

### Fixed

- `clipfile-svg` now emits semantically valid one-point strokes as visible
  circles instead of silently skipping them, while preserving the meaning of
  `paths_written` and avoiding a false spline-approximation count for dots.

### Changed

- The SVG export example now writes beside the destination and atomically
  publishes a complete new file without overwriting an existing output.

## [1.1.0] - 2026-08-04

### Added

- Lossless typed vector-data reading across observed variable header and point
  record layouts, exposing geometry, curve controls, colors, brush sizing,
  stroke opacity, point width/opacity factors, and raw forward-compatible
  fields.
- A separate workspace crate, `clipfile-svg`, with streaming `quick-xml`
  output, configurable loss policies, and an aggregate approximation report
  for splines, variable factors, brush rendering, colors, and frame fills.

## [1.0.0] - 2026-07-25

### Added

- Format-independent and format-specific immutable/mutable
  RGBA8/Gray8/GrayAlpha8 pixel iterators with named channels, channel bounds,
  common inversion, and explicit checked or saturating arithmetic helpers.
- Validated GrayAlpha8 raster decoding and writing for the observed planar
  alpha/value tile layout.
- Optional zero-copy consuming conversion from `RasterImage` to image-rs
  `DynamicImage`, plus checked conversion back from supported 8-bit image-rs
  buffers, without making image-rs a default dependency.
- High-level ruler-layer discovery that hides schema probing and SQL while
  validating every returned layer.
- High-level correction-layer discovery and SQL-free raster discovery in
  examples.
- Semantic raster replacement helpers that retain the image format and select
  CSP-compatible checksums automatically.
- Animation helpers for explicit timeline loading, template-complete key
  insertion, internal image-cel value assignment, and known track-kind names.
- A public API-level audit documenting typed semantic entry points and the
  intentional forward-compatibility escape hatches.
- Template-based plain raster-layer cloning with regenerated row identities,
  layer UUID, external IDs, tree links, CSP-compatible base pixels, and fresh
  non-stale derived-cache references.
- Text-object removal with synchronized primary/additional arrays and safe
  primary-object promotion while retaining at least one object.
- Conservative vector-stroke template cloning and removal for the validated
  92-byte-header/88-byte-point layout, preserving all unknown fields.
- Primary/secondary animation-curve key insertion and removal, normalized
  image-cel Track cloning from a complete kind-2000 template, and Track
  unlinking with timeline-chain repair.
- Purpose-specific examples and safety documentation for each new semantic
  write operation.

### Changed

- Document render-cache boundaries explicitly: raster clones invalidate
  derived references, while vector edits and canvas previews are not
  regenerated automatically.

### Fixed

- Enable all crate features for rust-analyzer in VS Code so feature-gated
  examples receive complete type analysis and inlay hints.

## [0.5.0] - 2026-07-24

### Added

- Typed constants and stable names for all 29 observed layer blend modes,
  while retaining lossless raw-value construction for future modes.
- Conservative write APIs for per-character-width-preserving text content,
  atomic text-object template cloning with fresh document-wide IDs, validated
  vector translation and opaque bodies, typed animation values, existing
  curve keys, and cel tags.
- CSP-compatible `BlockCheckSum` generation using Adler-32 over the
  little-endian compressed-size prefix and zlib payload, while retaining the
  explicit zero-checksum compatibility mode.
- Safe staging of new external objects before SQLite, including generated
  index rows, repaired offsets, duplicate and limit checks, rollback helpers,
  and strict reopened-output validation.
- Conservative animation Track cloning with regenerated row/track/external
  identities, independent primary and secondary mixer bodies, complete
  unknown-column preservation, and validated timeline-chain insertion.

### Fixed

- Preserve the observed SQLite storage class for newly indexed external
  identifiers so generated files remain readable by CLIP STUDIO PAINT.
- Keep the Track allocation high-water mark in `ElemScheme` synchronized when
  cloning animation tracks.

## [0.4.0] - 2026-07-24

### Added

- Opt-in `write` support with an editable in-memory SQLite database, exact
  no-change round trips, external-body replacement, offset repair, and
  create-new output validation.
- Validated re-encoding of one existing block-data tile with an explicit
  zero-checksum compatibility opt-in and a small raster-editing example.
- Purpose-specific document, preview, text, vector, raster, animation, and
  time-lapse examples with an examples guide and annotated processing steps.

### Fixed

- Keep animation and page-management validation compatible with the declared
  Rust 1.85 minimum version.

### Documentation

- Define full-image, vector, text, and animation semantic writing as the
  priority before a stable 1.0 release, with time-lapse and 3D following later.

## [0.3.0] - 2026-07-24

### Added

- Bounded decoding of inline animation `TrackValueMap` entries, including
  observed floating-point and indexed-text values with opaque fallback.
- Secondary action-mixer presence reporting on `AnimationTrack`.
- Streaming time-lapse frame indexing with internal record, sequence,
  RIFF/WebP boundary, and observed VP8 dimension validation.
- Verified time-lapse full key-frame and positioned delta-patch helpers.
- Validated animation `FirstTrack` / `TrackNextIndex` chains and helpers for
  observed folder, static-image, paper, play-time, and audio track kinds.
- Sparse double-precision `FCurve` decoding for validated secondary
  action-mixer value records.
- Raster-state helpers for distinguishing default-filled images from decoded
  external block data.
- Common opaque block-status reporting through `BlockData::uniform_status`
  when every block in an external object agrees.
- Bounded standalone `.cmc` page-management loading with validated node trees,
  raw link preservation, and traversal-safe page-path resolution.
- Bounded decoding of all nine observed correction-layer kinds, including
  fixed-point raw values, gradient curves, and opaque future-kind fallback.
- Validated vector-ruler references and typed, bounded metadata for all nine
  observed special-ruler table kinds and perspective vanishing-point chains.
- Validated 2D-camera layer snapshots, typed kind-`2005` saved-position values,
  and axis-qualified primary and secondary position/center curves.
- Verified 2D-camera rotation in degrees and scale/opacity percentages.
- Secondary-curve decoding across observed metadata-header variants, including
  double-precision `PlayTime` records.

### Documentation

- Clarify that observed time-lapse streams encode frame order but no
  recoverable wall-clock timestamp.

## [0.2.0] - 2026-07-23

### Added

- Direct resolution of a layer-mask raster source through `Database::layer_mask_raster_source`.
- Bounded `CanvasPreview` extraction with PNG IHDR dimension validation.
- Bounded raw access to external vector-layer data through
  `Database::vector_data_sources` and `ClipFile::read_vector_data`.
- Bounded read and streaming copy APIs for complete external-object bodies.
- Bounded UTF-8 text-layer extraction with opaque attribute preservation and
  checked parsing of additional-object arrays.
- Optional timeline and image-cel selection decoding, including bounded BINC
  mixer parsing and layer-UUID resolution.
- Generic primary action-mixer `FCurve` access with raw track kinds,
  interpolation, slopes, optional tags, and audio/play-time curve support.
- Optional validated time-lapse manager, record, and blob chains with bounded
  allocation and streaming zlib decoding.
- Indexed external-object resolution through `ClipFile::resolve_external_object`.

### Documentation

- Record real-file validation of 8-bit grayscale layer masks and opaque vector
  references, UTF-8 text storage, and image-cel animation curves; anonymize
  local-corpus reporting.

## [0.1.0] - 2026-07-22

### Added

- Initial crate and project infrastructure.
- Streaming parser for the CLIP top-level container.
- Structural validation and an `inspect` example.
- Configurable parsing safety limits.
- External-body classification and block-data indexing.
- Optional bundled-SQLite access, schema discovery, and external-index validation.
- Optional offscreen metadata parsing, bounded zlib tile decoding, and raster assembly.
- Project, canvas, layer, and cycle-checked layer-tree models.

[Unreleased]: https://github.com/Aodaruma/clipfile-rs/compare/clipfile-svg-v0.1.1...HEAD
[clipfile-svg 0.1.1]: https://github.com/Aodaruma/clipfile-rs/compare/clipfile-svg-v0.1.0...clipfile-svg-v0.1.1
[1.1.0]: https://github.com/Aodaruma/clipfile-rs/compare/v1.0.0...v1.1.0
[1.0.0]: https://github.com/Aodaruma/clipfile-rs/compare/v0.5.0...v1.0.0
[0.5.0]: https://github.com/Aodaruma/clipfile-rs/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/Aodaruma/clipfile-rs/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/Aodaruma/clipfile-rs/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/Aodaruma/clipfile-rs/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/Aodaruma/clipfile-rs/releases/tag/v0.1.0
