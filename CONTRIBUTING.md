# コントリビューション

`clipfile` の改善へのご協力ありがとうございます。

## 開発

対応する最小Rustバージョンは `Cargo.toml` の `package.rust-version` に記載している。
プルリクエストを作成する前に、次を実行する。

```console
cargo fmt --all --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-targets --all-features
cargo doc --all-features --no-deps
cargo package
```

パーサーや描画の変更には、小さく目的を絞った内部生成fixtureによる回帰テストを追加する。
通常回帰は、外部リポジトリ、実作品の `.clip`、ホスト固有の環境に依存させない。
内部生成fixtureの成功はCSP実測の代替ではなく、CSP互換性の保証範囲を広げるものではない。

実作品の `.clip`、作品から抽出したデータベースやデータ、出力画像、作品を入力とする
専用スクリプトはローカルに置き、Gitには登録しない。
回帰テストでは、実作品から分かった構造や挙動だけを、小さな合成データで再現する。

## リバースエンジニアリングの記録

各主張が、直接観測したものか、比較から推定したものか、他の実装を参考にしたものかを
記録する。分かる場合は、ファイルを生成したアプリケーションのバージョンも記載する。
解析した挙動をCELSYSの公式仕様として扱わない。
