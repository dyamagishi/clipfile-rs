# CSP実測に基づく静止画合成互換性の実行指示書

> この文書は過去のCSP実測作業の計画を保存したもので、現在の開発・テスト手順ではない。
> 外部corpus比較harnessとPython比較スクリプトは廃止した。通常の回帰検証は
> 入力を内部生成するRustテストで行う。以下の外部環境の取得・操作・比較手順を
> 通常開発の前提として実行しない。現行手順は `docs/development.md` を参照する。

## 実行担当への指示

あなたはこの文書を受け取った実行担当である。CLIP STUDIO PAINT（以下CSP）をcomputer-useして正解を実測し、Rust実装、画像比較、レビュー、修正を進める。
目的は、`.clip`の保存済みrender cacheから静止画を再合成し、CSPの同状態PNGと各RGBA成分の最大絶対差1以下で一致させること。
文書作成時点ではCSP実測・実装・fixture生成は未実施である。受領後は計画作成で止めず、以下を順に実行し、定義した全ケースの合格まで進める。
過去の会話や別PCからの追加資料は必要ない。外部corpusはこれから採取する。
本文中の`src/...`・`docs/...`等は、全てcloneしたリポジトリのrootを基準とする。この文書の配置場所には依存しない。

完了条件は有限の網羅行列の全件合格であり、無限の組合せではない。
失敗caseの除外、許容差の緩和、未検証caseの合格扱いで完了にしない。

## 最初に行うこと: clone、環境確認、baseline

作業用の親directoryで次を実行する。公開forkに存在するbranchから取得し、基準commitへ固定して作業branchを作る。
`feat/raster-document-builder`はupstreamにはないため、clone先を取り違えない。
この文書は会話またはファイルで別送されるもので、clone先に入っているとは仮定しない。
以下のコマンド例はBash/zsh用である。WindowsではGit Bashで実行し、Rustの導入は後述のWindows用手順を使う。
以降のコマンドは、clone直後の`cd clipfile-rs`を除きリポジトリrootで実行する。

```console
git clone --branch feat/raster-document-builder https://github.com/dyamagishi/clipfile-rs.git clipfile-rs
cd clipfile-rs
git remote add upstream https://github.com/Aodaruma/clipfile-rs.git
git fetch origin 625874c4586385b400fb0dda60e145402fa3ba09
git switch --detach 625874c4586385b400fb0dda60e145402fa3ba09
git rev-parse HEAD
git switch -c feat/csp-compositing
mkdir -p tester/csp-compositing/{input,reference,actual,diff,manifest,log,scripts,db}
```

`git rev-parse HEAD`が`625874c4586385b400fb0dda60e145402fa3ba09`と一致することを確認する。
branch先端が更新されていても上記基準を使う。fetchできない場合はremoteと通信状況を確認し、別のcommitへ黙って変更しない。
既存directoryや作業branchがある場合は`git status`とHEADを調べ、未保存変更を保全して再開する。

Rust未導入なら公式rustup installerを実行し、terminalへPATHを反映する。Unix系環境での導入例は次の通り。

```console
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs -o /tmp/clipfile-rustup-init.sh
sh /tmp/clipfile-rustup-init.sh -y --profile minimal
. "$HOME/.cargo/env"
```

Windowsでは公式rustup-init.exeを使用し、必要なMSVC build toolsを準備する。
macOSではC compilerとSDK、Linuxでは対応するC build toolchainを確認する。欠落は実際のエラーから特定する。

```console
rustup toolchain install stable --profile minimal --component rustfmt --component clippy
rustup toolchain install 1.89.0 --profile minimal
cargo +stable --version
rustc +stable --version
cargo +stable fmt --all --check
cargo +stable clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo +stable test --workspace --all-targets --all-features --locked
cargo +1.89.0 test --workspace --all-targets --all-features --locked
cargo +stable doc --workspace --all-features --no-deps
cargo +stable package -p clipfile --locked
cargo +stable package -p clipfile-svg --locked
```

baseline結果、toolchain version、HEADを`tester/csp-compositing/log/`に記録し、既存失敗と新規失敗を区別する。
rustdocは既存CI同様に`RUSTDOCFLAGS=-D warnings`を指定して確認する（OSに合う環境変数設定を使う）。
computer-useの利用可能toolを調べ、`getState`等で実行PCのapp・画面を確認する。CSPのinstall・認証済みを仮定しない。
CSPが利用できない場合はinstall・login等の人にしかできない操作だけを依頼し、その間はbaselineやコード調査を進める。
利用できたらCSP version・保存・PNG書出しを確認し、Phase 0へ進む。既存corpusの到着を待たず新規採取する。

`manifest/coverage`に行列と採取状態、`manifest/progress.md`に完了Phase・次の操作・未確定事項と解消方法を記録する。
`input/`は不変`.clip`、`reference/`はCSP PNG、`actual/`はRust PNG、`diff/`は差分、`db/`は抽出DB、`scripts/`はローカル実験scriptとする。
各caseのhash・設定・結果をmanifestへ紐付ける。中断時もこの記録から再開できる状態を保つ。

## 確認済みの現状と未確認事項

- `src/model.rs`は29種類の既知合成モードのraw値を保持する。これは識別の確認であり、合成計算の確認ではない。
- `examples/export_raster.rs`は1レイヤーの保存済みrender mipmapを復号する。
- `examples/export_preview.rs`は埋め込みPNGを抽出する。全レイヤーの再合成ではない。
- `src/builder.rs`の`compose_folder`は通常合成とフォルダーopacityによる簡易previewである。
- `docs/model.md`にレイヤー木、opacity（raw 0～256）、マスク参照、クリッピング、可視性の読み取り範囲がある。
- `src/raster.rs`はrender/mask mipmapを解決する。種類を限定しないため、ベクター・テキストも保存cache取得を試せる。
- 現行`Layer`モデルにoffsetはなく、DBのレイヤー・render・mask各offsetを読む設計が必要である。
- `docs/building.md`のPython比較は生成文書の相互運用確認であり、CSPを正解とした合成検証ではない。
- この計画のためのCSP実測、正解PNG採取、各モードの数式・丸め・適用順の確認は未実施である。

通過フォルダー、クリッピングの基準α、マスクの有効状態・配置・適用順、用紙の表現、cacheに焼き込まれる効果、色設定の意味は実測で決める。
UI表示名とDB raw値の対応も採取し、一般的な画像処理の数式をCSPの事実として扱わない。

## 対応範囲

### 必須

- 静止画のキャンバス全体を、保存済みrender cacheから再合成する。
- ラスター、および利用可能なrender cacheを持つベクター・テキスト等のレイヤーを扱う。
- 既知29モード全てを対象にし、CSP UIに追加モードがあれば名前・raw値・対象レイヤーを棚卸しする。
- opacity、レイヤーとマスクのoffset、可視性、入れ子フォルダー、通過、マスク、クリッピングを扱う。
- 用紙の可視・非表示を明示し、透明背景を保てるようにする。用紙画素の取得・生成規則は実測で決める。
- 未知モード、必要cacheの欠落、未対応状態は検出・明示し、通常合成や透明レイヤーへ黙って置換しない。

### 別段階

補正レイヤー、レイヤー効果、色管理は別段階とする。今回のレンダラーではその存在・関連状態を調べ、未対応なら明示する。
検出に必要なDB列・フラグが確定しない状態も未知として報告し、完全対応を宣言しない。
原始データからのベクターブラシ・テキスト再描画、3D再描画、アニメーションの時刻評価、preview再生成は対象外。
非ラスターのcacheがない場合は再描画へ進まず、未対応として返す。
効果がcacheに含まれるかはサンプルで確認し、単なるcache利用を効果全般への対応と呼ばない。

## 実行場所とデータの保存

`docs/development.md`の実ファイル検証方針を維持する。
`.clip`、CSP PNG、入力画像、抽出DB、画像差分、スクリーンショット、実験記録の機微情報は`tester/`または外部保管先に置く。
自作の最小fixtureにも例外を設けず、Git・crateパッケージへ含めない。
画像を配列・base64等へ変換し、実質的なfixtureを通常テストへ持ち込むことも行わない。

- Git対象: 公開lib API、合成実装、PNG export example、通常Rust数値テスト、汎用的な比較harness、匿名のケース仕様・規則・集計結果。
- ローカルに残すもの: CSP操作・採取・DB調査用の検証専用script、fixture manifest実体、画像付きレポート。
- 共有harnessは外部corpusを比較するRustテスト基盤として実装し、特定作品の採取scriptや絶対パスを含めない。
- `tests/`等へ共有harnessを置く際は、既存の「検証専用scriptは`tester/`外へ出さない」規約と区別する範囲を独立レビューし、`docs/development.md`へ明記する。
- 外部corpus比較は引数や環境変数で明示起動する。未指定・欠落は「未検証」とし、合格や実作業完了として数えない。

採取・比較は新規の実験専用文書で行い、既存作品を編集・上書きしない。
作品名、画面の最近使った場所、実ユーザーのfilesystem名など、作品や利用者を特定する情報はGit文書へ記録しない。公開repository URLのaccount名はこの制限の対象ではない。
commit前には`git status --ignored --short tester/`と`cargo package --list`で混入を確認する。

## Phase 0: 正解画像の採取方法をpilotで確認

computer-useでCSPを操作し、まず通常合成の小さな文書で採取手順そのものを検証する。
不透明な単色、半透明の重なり、完全透明部分、用紙表示の切替、負offsetを含める。
完全透明画素のRGB保持と書出しα、8bit量子化、キャンバス寸法、保存前後の見た目を確認する。
Rust builderが任意モード・mask・clipを生成できるとは仮定しない。CSP UIで設定し、保存・再読込で指定状態が保持されることを確認する。
色patch atlasでUI操作回数を減らす案は、CSP上で同じ入力画素が保たれpatch間の干渉がないことをpilotで確認して採用する。

外部manifestには次を記録する。

- 匿名case ID、入力`.clip`と正解PNGのhash、採取順序、採取日時。
- CSP version/build、OS、キャンバス寸法、表現色・bit深度、関連UI設定。
- 合成モードのUI名とDB raw値、各opacity・可視性・offset・マスク・クリッピング・フォルダー状態。
- 用紙の有無・色・可視性、PNG書出し設定、出力profileと変換の有無。
- cache更新・保存・書出しが同一状態で行われたこと、および不明な設定。

正解採取の順序を固定する。

1. CSPで設定を変更し、描画更新を完了させる。cache更新の契機・確認方法をpilotで確かめる。
2. その状態を新しい`.clip`へ保存する。
3. レイヤー状態を変えず、同じキャンバスを8bit RGBAのPNGへ書き出す。αを保持する書出し設定を確認する。
4. 保存済み`.clip`を再度開き、必要なら同設定で再出力して同じ正解になることを確かめる。
5. `.clip`とPNGを不変snapshotとして凍結し、hashを付ける。比較中のCSP操作で上書きしない。

profile変換や透明度設定で比較条件が揃わなければ、この段階を通過しない。
保存前の画面表示だけを正解とせず、保存cacheとPNGの整合性を確認する。

**成果・受入条件:** 再現可能な採取手順、固定した出力設定、pilot snapshot、透明部分を含むoracle整合性の確認記録。

## Phase 1: モードと構造の棚卸し・網羅行列の固定

既知モードは次の29値である（`docs/model.md`）。

| raw | モード | raw | モード |
| ---: | --- | ---: | --- |
| 0 | 通常 | 15 | ソフトライト |
| 1 | 比較暗 | 16 | ハードライト |
| 2 | 乗算 | 17 | ビビッドライト |
| 3 | 焼き込みカラー | 18 | リニアライト |
| 4 | 焼き込みリニア | 19 | ピンライト |
| 5 | 減算 | 20 | ハードミックス |
| 6 | カラー比較暗 | 21 | 差の絶対値 |
| 7 | 比較明 | 22 | 除外 |
| 8 | スクリーン | 23 | 色相 |
| 9 | 覆い焼きカラー | 24 | 彩度 |
| 10 | 覆い焼き（発光） | 25 | カラー |
| 11 | 加算 | 26 | 輝度 |
| 12 | 加算（発光） | 30 | 通過 |
| 13 | カラー比較明 | 36 | 除算 |
| 14 | オーバーレイ | | |

表の日本語名は採取時に対象CSP UIと照合する。通過はフォルダーで検証し、無理にleafへ設定しない。
追加モードは黙って除外せず同じ行列へ追加する。対応を後送するなら未達項目として残す。

行列は「ケースID、モード、入力値群、構造、背景、期待設定、採取状態、比較結果」を持つ外部manifestで列挙する。
以下を最低集合とし、pilot後に具体的なケース数・seed・生成規則・hashを固定する。

| ケース群 | 有限の組合せと具体例 |
| --- | --- |
| 全モード基本 | 各モードに、黒・白・灰・RGB/CMY・低彩度・異なる輝度の色対を同じ小キャンバスのpatchとして配置。α255、opacity256、透明/不透明背景を別caseにする。通過は同じpatchを持つfolderで検証。 |
| 全モード境界 | RGBの0,1,127,128,254,255、αの0,1,127,128,254,255、opacityの0,1,128,255,256。全直積ではなく固定した値対表とし、分岐閾値の前後、除算の0、同値・極値・無彩色を全モードに含める。 |
| opacityとα | 全モードで「画素αのみ半透明」「opacityのみ半透明」「両方半透明」を比較。下地も半透明の場合と、α0の下地・上地を含める。 |
| 配置と可視性 | 全モードで正負offset、canvas外の部分、canvas端、非表示layer。代表モードでタイル境界をまたぐ配置とマスクの独立offset。実タイル寸法はparserの取得値で確定。 |
| フォルダー | 全モードで通常folder内のleaf、folder自体への適用が可能ならそれも確認。通常/通過folderとopacity256/128を組み合わせ、下地がfolder外にあるcaseを含める。 |
| マスク | 全モードで白黒灰マスク、画素αとの重なり、無効化状態。代表例でfolder mask、独立offset、canvas外部分、反転等のUI状態が存在すれば棚卸しして追加。 |
| クリッピング | 全モードで下地が不透明/半透明/α0の領域を持つcase。代表例で連続する2枚以上のclip、非表示の基準layer、folderとの境界、mask付き基準layerを含める。 |
| 深い代表例 | 通常・乗算・発光2種・ソフトライト・色相/彩度/カラー/輝度・除算・通過を代表に、3階層folderと4枚以上のlayerへmask/clip/opacityを交差配置する。 |
| cache種類 | 同じ外観のラスター・ベクター・テキストを保存cacheで比較。cache欠落、補正、効果、未知状態は診断のcaseも作る。 |
| seed固定ランダム | RGB/α/opacity/offset、順序、通常/通過folder、mask/clipを制約付きで生成。seedとcase数を固定し、各モードへ少なくとも1集合を割当てる。追加モードにも割当てる。 |

構造の直積を曖昧に「網羅」と呼ばない。全モードへ割り当てるcaseと代表モードのみのcaseをmanifest上で区別する。
実際のタイルサイズ・UIの設定可能条件に合わせた具体化は、確認した事実と理由を残して行う。
ランダム集合のcase数は実行コストをpilotで測って決定し、未決定のまま実装完了条件を閉じない。
具体的な行列は実行担当が実測に基づき決定し、独立レビューで欠落を点検して固定する。通常の設計判断を確認待ちにしない。

**成果・受入条件:** 追加モードを含む棚卸し、有限で再実行可能な行列、各caseの不変snapshot、未対応・未確認一覧。

## Phase 2: Rust側のAPIと合成基盤

公開lib APIとPNG出力exampleを提供する。既存の単層export・preview抽出とは目的を分ける。
API名やfeature名は以下の提案を出発点に、実行担当が既存規約・実測に基づき決定し独立レビューして確定する。確認待ちで止めない。

- 提案: `ClipFile::render_canvas`等がcanvas IDとoptionsを受け取り、`RasterImage`と診断情報を返す。
- 提案: `export_canvas` exampleが新規PNGパスへ出力し、未対応項目・検証状態を表示する。
- 未確定: 独立`render` featureか既存`raster`への追加か。PNG codecは既存`image` featureへ寄せる。
- 未確定: report型、エラー分類、公開optionsの最小範囲。厳密な出力では未対応状態を失敗にする。

内部は木の走査、配置・mask、clip集合、通常/通過group、画素のblend/alpha/opacityを分ける。
未知フラグを保持し、順序・mask有効状態・offsetの解釈は実測根拠を付ける。
サイズ・深さ・メモリ使用量には既存`Limits`の考え方を適用し、巨大な中間bufferを無制限に作らない。
render cacheが取得できても、それだけで元レイヤー状態全体を再現したと判定しない。

**成果・受入条件:** API/featureの確定、構造診断、通常合成のpilot一致、cache欠落・未対応の明示、既存exportの動作維持。

## Phase 3: 実測・実装・比較の反復

各モードは基本→境界→構造→深い代表例→固定ランダムの順に比較する。
修正前には、失敗caseを再現し、入力cache・DB値・適用順・中間α・出力差をローカルで観測する。
一般式を導入する場合もCSPの数値例で検証し、整数丸め、clamp、αとの相互作用を確かめる。
同じ修正案が2回効かなければ3回目を重ねず、ケースを分割し、中間値を再計測する。
失敗から最小caseを追加し、行列と通常数値テストへ必要な規則を反映する。

画像比較はprofile等の採取条件を固定した8bit RGBA上で行う。

- キャンバス寸法は完全一致を要求する。
- 全画素のαを比較し、最大絶対差を1以下とする。
- RGBも各成分の最大絶対差を1以下とする。ただし両画像でαが0の画素だけRGB比較から除く。
- 片方だけα0の画素はRGBも比較する。小さいαという理由で除外しない。
- 平均誤差・見た目・一致率のみで合格にしない。色変換やresizeで差を隠さない。
- reportには成分別最大差、不合格画素数、座標、snapshot hash、実行versionを残す。画像差分は外部保存する。

**成果・受入条件:** 固定行列の全件合格、追加した失敗caseも合格、未知・未対応を正常画像として扱わないこと。

## Phase 4: CIと外部corpusでの最終検証

通常CIには、CSPで確認した計算規則、分岐境界、少数の匿名数値例をRust単体テストとして残す。
画像を丸ごと数値化したfixtureは残さない。数値例には検証規則・匿名case ID・確認条件の説明を付ける。
外部corpus用harnessは同じ比較規則を使い、明示起動時にmanifest全件と欠落件数を報告する。
CSPのない通常CIが通っても、外部corpus比較が未実施ならCSP互換検証は未完了と報告する。

既存CIに沿ってfmt、workspace/all-targets/all-featuresのClippy・tests、rustdoc、package確認を行う。
独立レビューでは合成順・丸め・未知状態・比較除外・データ混入を確認し、指摘修正後に関連caseを再実行する。
新設exampleと比較harnessについて、確定したfeature名・引数・外部manifestの指定方法を使う再実行コマンドを共有ドキュメントへ記載する。
検証記録にはplaceholderなしの実際の実行コマンドを残す。外部corpusの実パス・hashはローカル記録に置く。

**成果・受入条件:** 通常CI合格、対象Rust commitと外部corpus hashを紐付けた全件合格記録、レビュー指摘の解消、Git/crateへの実データ混入なし。

## 最終提出と完了判定

実行順序は次の通り。

1. 対象CSP versionと関連設定を記録し、Phase 0で採取手順を成立させる。
2. UIモードとDB値を棚卸しし、行列・seed・case数・追加モードの扱いを確定する。
3. 外部snapshotを採取し、公開APIを確定してRust実装と数値テストを進める。
4. 外部比較、失敗の観測、修正、再比較、独立レビューを全件合格まで繰り返す。
5. 未対応の補正・効果・色管理は検出範囲と残件を明示して別段階へ引き継ぐ。

「全件合格」は固定した行列と記録したCSP条件に対してのみ述べる。未確認のCSP版・設定や全作品への完全互換は主張しない。
最終報告に変更概要、実装ref、CSP version、総case数と合否、実行コマンド、残件を含める。
外部corpusの場所・hash・詳細reportはGitへ書かず、利用者へのローカル報告で提示する。
進捗記録や計画の更新だけを完了としない。未達caseが残る場合は完了を宣言せず、観測・修正・再比較を続ける。
