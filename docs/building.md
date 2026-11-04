# Template-free raster documents

The optional `build` feature creates a `.clip` without an existing file. It
enables `write`, `image`, `raster`, and SQLite. The core builder accepts typed
RGBA images; PNG discovery and metadata JSON handling live in the example.

```toml
[dependencies]
clipfile = { version = "1.1", features = ["build"] }
```

`build` is introduced after the 1.1.0 release: until it is released, use this
checkout or a pinned Git dependency instead of the published 1.1.0 crate.

## API

```rust,no_run
use clipfile::{Limits, PixelFormat, RasterDocumentBuilder, RasterImage, RasterLayerOptions};

let mut builder = RasterDocumentBuilder::new(320, 180, Limits::default())?;
let folder = builder.add_folder("Paint", None, 256)?;
let image = RasterImage::from_pixels(32, 24, PixelFormat::Rgba8, vec![255; 32 * 24 * 4])?;
let mut options = RasterLayerOptions::new("Patch");
options.parent = Some(folder);
options.offset = (10, -5);
options.opacity = 154;
builder.add_layer(image, options)?;
builder.write_to_path("new-document.clip")?;
# Ok::<(), Box<dyn std::error::Error>>(())
```

Supported:

- explicit positive canvas dimensions, including a transparent empty document;
- multiple RGBA8 raster layers, with mixed input sizes;
- positive/negative layer offsets and `0..=256` opacity;
- nested normal-blend folders and insertion-ordered sibling stacks;
- independent layer UUIDs and external IDs even for duplicate names;
- five linked mipmap metadata levels, 512×512 thumbnails, and a PNG preview;
- generated native alpha + B/G/R/X tiles and CSP-compatible Adler-32 checksums;
- explicit preview replacement, including a different preview image size;
- bounded generation using `Limits`, structural/database/tree validation, and
  create-new output semantics.

`None` as a parent means the root; folder IDs must come from the same builder.
Children are stacked bottom-to-top in insertion order.
格納領域には正のオフセットを埋め込み、負のオフセットは描画時に適用して
キャンバス端で切り取ります。他実装とのraw metadataの同値は保証しません。

Lower mipmap levels use absent external IDs (derived cache metadata), following
the Python implementation. Thumbnails use image-rs Lanczos resizing. Transparent
native pixels use the Python builder's white color/padding convention, so hidden
RGB at alpha zero is normalized rather than preserved byte-for-byte.

The default preview uses normal alpha-over and folder-group opacity. It is a
convenience preview, not a full CSP renderer; supply a reference preview with
`set_preview` when exact application rendering is required.

## PNG example

```console
cargo run --features build --example build_raster -- input.png new-output.clip
cargo run --features build --example build_raster -- layers/ new-output.clip --order natural
cargo run --features build --example build_raster -- layers/ new-output.clip --metadata layers/metadata.json --canvas-size 1024x768 --preview reference.png
```

Options: `--canvas-size auto|WIDTHxHEIGHT`, `--metadata`, `--preview`,
`--order name|natural`, `--pattern GLOB`.

Single PNGs infer their canvas from input dimensions. Unannotated directories
use the maximum width/height. Explicit dimensions override metadata; metadata
without canvas size follows clip-file's 1024×768 default. The example discovers
`metadata.json` automatically. It supports legacy filename-keyed entries and
version-2 `layers`/`folders` metadata, including `source_opacity`, nested folder
paths, and optional declared image sizes. JSON dependencies are example-only.

ディレクトリ内のPNGは `--pattern` に一致するファイルをすべて対象にし、
`--order name`（既定）または `--order natural` の順に並べます。
`combine*.png` や `layer_tiles.png` などのファイル名にも特別な扱いはありません。
出力先は未作成のパスで、親ディレクトリが存在している必要があります。

## Provenance and verification

The initial SQLite schema, row defaults, object relationships, offset storage,
tile wrappers, and cache layout are based on
[clip-file's builder](https://github.com/olduvai-jp/clip-file/blob/63b0c250e847d042e68a2347ce0b8fc4891ec212/clip_parser/builder.py)
and its `builder_constants.py` and `test_build_clip.py`. These are
reverse-engineered conventions, not an official CELSYS specification.

Synthetic Rust regression tests cover multi-tile partial-alpha rasters, edge
padding, positive/negative offsets, checksums, duplicate names, nested folders,
empty documents, preview overrides, limits, parent validity, non-overwriting
output, and subsequent editing with `ClipWriter`.

検証用PNGとmetadata JSONはRustテスト内で一時ディレクトリに生成します。
別リポジトリ、Python環境、外部の作例画像を取得する必要はありません。
CLI回帰テストは単一PNG、フラットなスタック、位置と不透明度、入れ子の
フォルダー、異なる画像サイズと自然順、負のオフセット、明示キャンバスサイズ、
プレビュー置換、glob選択を確認します。`render`有効時には、CLIで生成した
単一・混在サイズ・位置と不透明度・入れ子フォルダーの文書を描画し、
プレビューを参照せず固定期待RGBAで全画素を照合します。
さらに通常の名前順とファイル名に
特別な扱いがないことも確認します。

```console
cargo test --all-features --lib --tests --examples
```

上記の内部テストは、生成処理と読戻しの回帰を検証します。CSPによる
相互運用性の確認は、以下の過去の実機検証とは区別します。

Rust生成ファイルは、当初CSPで開き直して再保存せずに確認していました。
その後のCSP 5.1.5 EXによる合成画像の実機検証では、計測したラスターデータで
PNG入力の保持と保存・再オープン後の書き出し安定性を確認しました。
マスクやフォルダーの追加時には`ElemScheme`の割り当て上限値の不足が判明し、
生成した行から上限値を初期化するよう修正しています。その修正後、CSPで
マスク・フォルダーを編集する往復操作についてIDの一意性とカウンター更新を
確認しました。これらの確認は、任意のベクター・テキスト・アニメーションの
生成や、CSPとの完全な合成互換性を保証するものではありません。
