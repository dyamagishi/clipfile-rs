# 開発・公開手順

## 現在の構成

- workspace crate: `clipfile 1.1.0`、`clipfile-svg 0.1.0`
- edition: Rust 2024
- MSRV: Rust 1.85
- license: MIT
- 既定featureの依存: なし
- `sqlite` feature: `rusqlite` と同梱SQLite（システムのSQLite開発環境は不要）
- `raster` feature: `sqlite` + pure-Rust zlib展開
- `render` feature: `raster` + 実験的な厳密な静止画合成（CSP 5.1.5 EXの固定707条件に合格。未測定条件は未検証）
- `image` feature: `raster` + image-rs `DynamicImage` 変換とPNG codec
- `animation` feature: `sqlite` + BINCタイムライン曲線
- `timelapse` feature: `sqlite` + zlibタイムラプスBLOB
- `write` feature: `sqlite` + zlib再圧縮と検証済みcontainer再構築

CIはLinux、Windows、macOSのstableとLinuxのMSRVでテストし、fmt、Clippy、rustdoc、`cargo package` も検証する。DependabotはCargo依存とGitHub Actionsを週次確認する。

## ローカル検証

```console
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-targets --all-features --locked
cargo doc --workspace --all-features --no-deps
cargo package -p clipfile --locked
cargo package -p clipfile-svg --locked
```

ローカルサンプルを検証する場合:

```console
cargo run --example inspect -- tester/data/example.clip
cargo run --features sqlite --example inspect -- tester/data/example.clip --database
cargo run --features sqlite --example inspect -- tester/data/example.clip --document
cargo run --features raster --example inspect -- tester/data/example.clip --raster
```

`tester/` はGit管理対象外である。サンプル、抽出DB、参考リポジトリ、解析結果を置けるが、「ignoreされている」ことは再配布許可を意味しない。機密作品や第三者作品をissueへ添付しない。

実ファイル検証では次の境界を守る。

- `.clip`、抽出DB、画像出力、検証専用スクリプトは `tester/` の外へ出さない。
- commit前に `git status --ignored --short tester/` と `cargo package --list` で混入がないことを確認する。
- 文書化するのは匿名IDまたは集計値、形式上必要な構造・数値だけとする。
- 元ファイル名、作品名、レイヤー名、ユーザー名、絶対パス、画面に表示された最近使った場所をdocs・テスト名・commit messageへ記録しない。

### 外部CSP corpusの比較基盤

`tests/csp_corpus.rs` は、外部manifestとcanvas export実行ファイルを明示指定して
比較する汎用Rust harnessである。通常CIに含めるのは比較規則の少数の数値テストだけで、
外部CSP比較自体はignored testとして未検証と表示する。通常CIの成功はCSP互換性を意味しない。
canvas rendererは別途実装・検証中であり、このharnessだけで合成対応を宣言しない。

この共有harnessは作品固有の採取・DB調査スクリプトとは区別する。共有してよいのは
比較コードと匿名の規則だけであり、画像、`.clip`、manifest実体、採取スクリプト、
画像付きreportは引き続き`tester/`または外部保存先へ置く。この境界は独立レビュー対象とする。

明示起動には次の環境変数を設定する。

- `CLIPFILE_CSP_MANIFEST`: 外部のversion-1 JSON manifest。
- `CLIPFILE_CSP_RENDERER`: canvas export実行ファイルのパス。
  引数は入力`.clip`、canvas ID、新規PNG出力パスの順。
- `CLIPFILE_CSP_RENDERER_VERSION`: 検証対象commit等の実装ref。
- `CLIPFILE_CSP_OUTPUT`: まだ存在しない外部結果ディレクトリ。親は事前に作成する。

```console
cargo test --features image --test csp_corpus --locked -- --ignored --nocapture
```

manifestは`version: 1`と空でない`cases`配列を持つ。各caseは`id`、`clip`、
`reference`、`canvas_id`、`clip_sha256`、`reference_sha256`を指定する。
`expected_layers`には、layerの`id`と期待する`mode`、`opacity`、`kind`、
`visible`、`folder`、`clipping`、`mask_enabled`、`mask_present`のうち必要な設定を
明示する。`renderer_kind`、`offset_x/y`、`render_offset_x/y`、`mask_offset_x/y`、
`mask_offscreen_x/y`も整数の保存値として指定できる。少なくとも1層・1設定を要求し、
保存値が期待と異なれば比較前に不合格にする。
`visibility_flags`・`effect_flags`のraw値、`first_child`・`next_sibling`の参照ID、
case全体の`expected_layer_count`も指定でき、意図した構造の保存を検査できる。
`paper_policy`は省略または`document`で文書の用紙設定に従い、`hidden`ではrendererへ
末尾引数`--hide-paper`を渡す。対応するCSP参照PNGをcaseごとに指定する。
入力パスはmanifestの親を基準に解決する。画像は8bit RGBA PNGのみを受け付け、
変換・resizeを行わない。寸法と全画素のRGBAを比較し、最大絶対差1を超える画素を
不合格にする。RGB比較を除外するのは両画像のalphaが0の画素のみである。

診断caseは`expected_error`に正の`exit_code`と、期待する診断を特定する空でない
`stderr_contains`文字列配列を指定する。このcaseだけはPNG参照を省略できる。
指定した終了コード・全診断文字列が一致し、PNGが作成されていない場合に限り合格とする。
参照PNGも記録した診断caseではそのhashを検証するが、画素一致の実績には数えない。
reportでは画像case数と診断case数を分ける。

欠落、hash不一致、予期しないrenderer失敗、出力条件不一致を合格として数えない。
結果ディレクトリに成分別最大差、不合格数・先頭座標、snapshot hash、manifestと実行
ファイルのSHA-256、実装refを記録し、不一致画像にはRGB・alpha別の差分PNGを残す。
再実行では新しい結果ディレクトリを指定し、以前の出力を再利用しない。

通常の比較規則テストは次で実行する。

```console
cargo test --features image --test csp_corpus --locked
```

## crates.io公開

公開リポジトリは `https://github.com/Aodaruma/clipfile-rs` としてmanifestへ設定済みである。

`clipfile-svg`は`clipfile`の公開APIへ依存するため、両方を同時releaseする場合は必ずcoreを先に公開し、crates.io indexへの反映後にadapterを検証・公開する。

1. crate名とmanifest内の公開情報が最新であることを確認する。
2. `CHANGELOG.md` の `[Unreleased]` を対象versionへ移す。
3. `cargo package --list` で、サンプルや `tester/` が含まれないことを確認する。
4. 上記のローカル検証とCIをすべて通す。
5. `cargo publish --dry-run --locked -p <package>` を実行する。
6. crates.ioへGitHubアカウントでログインし、メールアドレスを検証する。
7. crates.ioで発行したAPI tokenを`cargo login`へ入力する。tokenをリポジトリやGitHub Actions secretへ保存しない。
8. `cargo publish --locked -p <package>` を実行する。この操作は取り消せず、同じversionを上書きできない。
9. crates.ioのcrate設定でTrusted Publisherを次のように登録する。
   - GitHub owner: `Aodaruma`
   - repository: `clipfile-rs`
   - workflow: `publish.yml`
   - environment: `release`
10. 公開したcommitへcoreは`v1.1.0`、adapterは`clipfile-svg-v0.1.0`形式の署名付きtagを作成してpushする。

tagのversionは`Cargo.toml`と一致しなければならない。`.github/workflows/publish.yml`は、未公開versionをOIDCの短期tokenでcrates.ioへ公開し、GitHub Releaseを作成する。すでに手動公開済みのversionは再公開せず、GitHub Release作成だけを行う。

crates.ioへ公開したversionは上書き・削除できない。問題があるversionはyankできるが、内容自体は残る。GitHubの`release` environmentには必要に応じて承認者やtag保護規則を設定する。

公式手順:

- [Publishing on crates.io](https://doc.rust-lang.org/cargo/reference/publishing.html)
- [`cargo publish`](https://doc.rust-lang.org/cargo/commands/cargo-publish.html)
- [Trusted Publishing](https://crates.io/docs/trusted-publishing)
- [The `rust-version` field](https://doc.rust-lang.org/cargo/reference/rust-version.html)

## バージョン方針

- 破壊的な公開API変更は、`0.x` の間もCHANGELOGへ明記する。
- MSRV変更はminor releaseで行い、CIのMSRV matrixと同時に更新する。
- ファイル形式の新しい推定を「対応」と呼ぶ前に、合成テストと複数の実ファイルで確認する。
- 書き込みAPIは、未知データを保全できるまで既定featureへ入れない。
