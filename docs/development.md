# 開発・公開手順

## 現在の構成

- workspace crate: `clipfile 1.1.0`、`clipfile-svg 0.1.0`
- edition: Rust 2024
- MSRV: Rust 1.85
- license: MIT
- 既定featureの依存: なし
- `sqlite` feature: `rusqlite` と同梱SQLite（システムのSQLite開発環境は不要）
- `raster` feature: `sqlite` + pure-Rust zlib展開
- `render` feature: `raster` + 実験的な厳密な静止画合成（CSP 5.1.5 EXの固定707条件は過去の実測記録。現在の回帰検証は内部生成データを使用し、未測定条件は未検証）
- `image` feature: `raster` + image-rs `DynamicImage` 変換とPNG codec
- `animation` feature: `sqlite` + BINCタイムライン曲線
- `timelapse` feature: `sqlite` + zlibタイムラプスBLOB
- `write` feature: `sqlite` + zlib再圧縮と検証済みcontainer再構築
- `build` feature: `write` + `image` + テンプレート不要のラスタ文書生成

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

### 内部生成fixtureによる通常回帰

`tests/render_canvas.rs` は、テスト内で生成した小さなfixtureを使い、保存・再読込から
canvas合成までを検証する。外部リポジトリ、実作品の`.clip`、参照PNG、外部renderer、
ホスト固有の環境変数は不要であり、通常のall-featuresテストにも含まれる。
個別には次で実行する。

```console
cargo test --features build,render --test render_canvas --locked
```

内部回帰は、生成した入力に対する実装上の期待画素と診断を確認する。
CLIP STUDIO PAINTでの実測や出力比較を代替するものではなく、通常CIの成功から
CSP互換性や未測定条件への対応を主張しない。CSP実測で得た知見と、内部生成fixtureで
保証する範囲を区別して記録する。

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
