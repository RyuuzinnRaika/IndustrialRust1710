# 74. IRW5-c1 — 密度地形成（aqz）のビット一致移植（2026-12-31）

基準: `docs/73` の IRW5-b。ここでは 1.7.10 のデフォルトオーバーワールドの
基盤地形（stone/water/air、海面 63）を作る `aqz`（RandomLevelSource）を
Rust の未配線モジュールとして移植し、jar 由来のゴールドンで検証した。

## 1. 追加したもの

- `apps/vanilla-server/src/worldgen/terrain.rs`
  - `terrain_shape(seed, chunk_x, chunk_z) -> [u8; 65_536]`
    （索引 `(x << 12) | (z << 8) | y`、`STONE`/`WATER`/`AIR` の 3 値）。
  - 内部: 生物群系の粗い 10×10 グリッド（`genlayer::chunk_coarse_biomes`、
    既存の jar 検証済み GenLayer のラッパー）→ `am`/`an` テーブル（61 件、
    jar ダンプとビット一致テスト付き）→ 密度 825 個（5×5×33、
    索引 `(x5*5+z5)*33+y5`）→ 8  subdivision 補間して塗り込み。
- `terrain_goldens_1710.txt`: `BIOME` 61 行、`MD5` 48 チャンク、`RLE` 3 チャンク。
  すべて Oracle（下記）が jar から生成。
- **チャンク生成には未配線**。`--generator vanilla` の起動拒否は変わらない。

## 2. jar 側セマンティクス（バイトコードから確定）

- 生成子の RNG 消費順: `j(16) k(16) l(8) m(4 simplex) a(10) b(16) c(8)`。
  `m`/`a`/`c` は地形では使わないが状態送りだけに必要。
- 重み `r[(dx+2)+(dz+2)*5] = 10 / sqrt(dx²+dz²+0.2)`（float の sqrt は
  double に上げてから `(float)`）。
- 密度: `g=b(200,200) flat`、`d=l(8.555150000000001, 4.277575000000001, …)`、
  `e=j`、`f=k`（各 684.412）。カーブは `g/8000.0`（**800 ではない**）。
  `qh.b` は通常の 3 引数線形補間。隣接重みは `am > 中心 am` で半分。
  AMPLIFIED 分岐（`ahm.e`）はデフォルトワールドでは来ないため未実装。
- ブロック充填: 4 頂点の補間値の y 送り（`d00 += s00` など）は **ky ループ
  本体の末尾**にある。ループの外に置くと y 方向の補間が効かず、高さ 80 の
  台地になる（移植中に実際に起きた不具合）。値は `value += step` の繰り返し
  加算で、索引の基点は `((kx+x5*4)<<12) | ((z5*4)<<8) | y`、z 方向へは 256 ずつ
  進む。

## 3. Oracle

- `tools/TerrainShapeOracle.java`: 公式 1.7.10 クライアント jar のコードを
  そのまま呼び出す。署名付き jar は既定パッケージのクラスと混在できないため、
  展開して `META-INF` を除いたものを classpath に使う（手順はファイル冒頭）。
  抽象の `ahb` の代わりに具象 `mt` を `Unsafe` で確保し、`t`（設定）と
  `x`（WorldInfo）をリフレクションで設定する。`aji.p()` のブロック初期化が
  必要（無いと air だけのゴールドンになる）。
- 再生成の確認: Oracle を再実行した出力はコミット済みゴールドンと一致した。
  48 チャンクの MD5 はすべて異なり、27 チャンクは水を含む。`RLE` の 3 件は
  水のない陸地チャンクである。

## 4. 品質ゲート（ローカル。Actions Rust CI は方針により未実行）

| ゲート | 結果 |
| --- | --- |
| `cargo fmt --all -- --check` | PASS |
| `cargo clippy --workspace --all-targets -- -D warnings` | PASS |
| `cargo test --workspace --all-targets --no-fail-fast` | 1733 passed / 0 failed / 1 ignored |
| `cargo test -p vanilla-server --bin vanilla-server -- worldgen` | 119 passed / 0 failed |
| `python tools/test_language_policy.py` | OK |
| release build | **NOT_RUN** |
| 実機（#573） | **NOT_RUN** |
