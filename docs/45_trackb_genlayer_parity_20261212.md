# 45. Track B: 1.7.10 vanilla GenLayer 地形パリティ（2026-12-12）

## 目的と接地基準（ground truth）

- 目的: 公式 Minecraft Java 1.7.10 サーバーの biome 生成チェーン（GenLayer 群）を
  Rust でセル単位完全一致で再現する（Track B / A01 系レイヤ単位）。
- 接地基準: 公式 `server.jar`（SHA-1 `952438ac…41df29`）。`javap` とリフレクションで
  ルール・シード・レジストリを実測し、非公式ミラー（Legacy-Connector 等）や
  mcp918 ツリー（1.8 ハイブリッド）は一切根拠にしない。
- 分離性: 新規モジュールは `apps/vanilla-server/src/worldgen/genlayer/` 配下に
  `#[allow(dead_code)]` で隔離。`worldgen.rs` の IRW4 ジェネレータと既存 IRW ワールドは
  一切変更していない（ランタイム動作不変）。

## 実装

- `chain.rs`: 公式ファクトリ `axn.a(long, ahm=null)` のデフォルトグラフを忠実に再現。
  island→fuzzy→addIsland 群→zoom→RMTMO→snow→edge→mushroom→deepOcean→
  Biome→BiomeEdge→zoom 群→Hills→RareBiome→zoom 群→Shore→smooth→
  （river 側: riverInit+zoom→River）→RiverMix→Voronoi。
  - シード供給は jar 実測モデル（ ctor `b=advance³(salt,salt)`、チャンク状態
    `c=advance³(ws,b)`、RiverMix 形式の `a(long)` オーバーライドを川側に適用）。
- `shore.rs`（Shore）: ブランチ順・ヘルパーはバイトコード実測どおり。
  - ジャングル中心判定と隣接 `c()` は `getBiomeClass()==BiomeGenJungle`
    （21,22,23 に加え変種 **149,151** を含む）。
  - メサ枝（中心はリテラル 37/38）: 隣接 oceanic で保持、Otherwise 全隣接が
    `instanceof BiomeGenMesa`（**37,38,39,165,166,167**）で保持、そうでなければ
    砂漠(2)へ侵食。39 と変種メサを中心では扱わない。
  - 雪枝は `getEnableSnow()`（**140,158** を含む実測セット）。
- `biomes.rs`: `registry_class()` で jar レジストリの完全クラスグループを保持。
  `axn.a(II)`（isSameBiomeClass）は「a==b → 38/39 のリテラル短絡 → クラス一致」で、
  `165~38` は true / `38~165` は false の非対称（jar 実測マトリクスで全登録 ID 対照）。
- `voronoi.rs`: `ayb` と javap 突合済みの窓計算・ジッター・コピー（奇数窓での
  IntCache 行オフセットコピー相当の安全化を含む）。

## パリティ検証結果（すべて official jar 実測値との照合）

| 検証 | 内容 | 結果 |
| --- | --- | --- |
| ゴールデン | `goldens_1710.txt` 90 ウィンドウ（シード 9 種 = 0,±1,42,-12345,987654321,MIN,MAX,1234567890123 × 領域 5 種 = 原点・負座標・(117,-83)・MAX 近傍・MIN）MIX/PW/VOR | **90/90 一致（PASS）** |
| ルールプローブ | `rule_probes_1710.txt`（BiomeEdge/Shore/Hills/RareBiome の合成近傍 6362 件/レイヤ級） | **PASS** |
| ステージ二分法 | 約 45 ステージ全段のグリッド dump を jar と照合。窓 11 件 × シード 6 種（負座標含む）。以前は Shore(Z1a) が最初の発散点（変種メサ 165 を Rust が Mesa クラスと認識できず 37→2 侵食）→ クラスチェック修正後 **全段 0 diff** | **PASS** |
| 39 ステージシード検証 | seed 0 系 bisection（前回まで） | **PASS** |

- 整合条件: ゴールデンファイルの座標はレイヤ固有座標（mix/scale 0）、チャンク境界・
  負座標・i64 MIN/MAX シード・訪問順非依存（単一クエリ==分割クエリ）をユニットテストで担保。

## ゲート（ローカル実行・2026-12-12）

| ゲート | コマンド | 結果 |
| --- | --- | --- |
| fmt | `cargo fmt --all -- --check` | **PASS** |
| テスト | `cargo test --workspace --all-targets --no-fail-fast` | **PASS**（workspace 全体 exit 0 / genlayer 83 passed） |
| clippy | `cargo clippy --workspace --all-targets -- -D warnings` | **PASS** |
| リリースビルド | `cargo build --release -p vanilla-server -p legacy-status-server` | **PASS** |
| GitHub Actions Rust CI | 方針により実行禁止 | **NOT_RUN**（方針準拠、ローカルで代替） |
| 実クライアント受け入れ（#573） | 要 ryuu7777777 再接続 | **NOT_RUN** |

## コミット

- `43f2f6dc` feat(worldgen): 1.7.10 vanilla GenLayer terrain parity vs official jar
  （ブランチ `codex/track-b-genlayer-20261211`、本レポートと同 PR で squash マージ）
- マージ SHA: （この下の docs コミット、または PR を参照）

## 残作業・ブロッカー・次アクション

- 残作業:
  - バイナリ生成済みチャンクの biome 実測照合（soak 環境でのスクリーンショット照合）は
    Track B の実地受け入れとして未実施（ゲートはユニット/オラクル水準）。
  - ルールプローブの合成近傍に変種 ID（149/151/165 等）のケース追加（現状は実測
     ステージ二分法とユニットテストで覆われている）。
- ブロッカー: StarBED-2/3/4 エンドポイントがタイムアウト中のためシリアル実行継続
 （Track C/D/checkpoint で再試行）。#573 実機確認はユーザー再接続待ち。
- 次: Track C（Anvil 141–160、マトリクス文書は Track C 側で追加予定）→
  Track D（#635 Rust 運用移行）。

## 検証再現手順（開発ハーネス）

- ハーネス（jar 側 dump）: `%TEMP%\opencode\ir-tb-oracle\harness\StageProbe3.java`
 （全ステージ）, `CellProbe.java`, `RuleProbe.java`, `ClassDump.java`, `SameClass.java`。
 実行: `javac -cp mc-server-1.7.10.jar` → `java -cp mc-server-1.7.10.jar;harness <Main>`。
- Rust 側: `GAP_STAGES=<seed>,<x>,<z>[,w] cargo test -p vanilla-server chain::tests::stage_dump -- --nocapture`。
- 照合: `python harness\stage3_compare.py <seed>,<x>,<z>[,w]`（各段の一致/差分と最初の発散段を表示）。
