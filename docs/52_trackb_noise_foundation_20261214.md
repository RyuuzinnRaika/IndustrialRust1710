# 52. Track B: 1.7.10 ノイズ生成基盤の jar 照合 Rust 移植 (2026-12-14)

## 目的
- docs/51 §Track B の指示どおり、 vanilla サーバーの地形生成が依存する
  乱数・ノイズ基盤を公式 jar のバイトコードを正解として Rust へ移植し、
  jar 出力とのビット単位一致をゴールデンテストで固定する。
- IRW4 の既存生成結果は一切変更しない(ノイズ基盤のみの先行実装。
  将来のバージョン付き生成器がオプトインする形で使う)。

## jar 側の対応関係(難読化名 → Rust)
| jar クラス | 難読化名 | Rust (`apps/vanilla-server/src/worldgen/noise.rs`) |
|---|---|---|
| `NoiseGenerator` (Notch 3D) | `awj` | `PerlinNoise` |
| `NoiseGeneratorOctaves` | `awk` | `NotchOctaves` |
| `NoiseGeneratorOctaves2` | `awl` | `SimplexOctaves` |
| `NoiseGeneratorSimplex` | `awo` | `SimplexNoise` |
| `java.util.Random` | (JDK 21) | `JavaRandom` |

注: `genlayer.rs` の `GenLayerRng` は GenLayer 専用 LCG であり
`java.util.Random` とは別物。ノイズ系は共有 `Random` をオクターブごとに
「3×nextDouble(×256) + 256 回の nextInt(256-i)+i スワップ」で消費するため、
`JavaRandom` をノイズモジュール内に独立実装した。

## JDK 21 の `java.util.Random` 実測仕様(ゴールデンで確定)
- `next(bits)`: `state = (state*0x5DEECE66D+0xB) & (2^48-1)`、`state >> (48-bits)`。
- `nextInt()` = `next(32)`。
- `nextInt(bound)`:
  - 2 べき: `(int)((bound * (long)next(31)) >> 31)`。
  - それ以外: JDK 21 の `for (int u = r; u - (r = u % bound) + m < 0; u = next(31));`
    ループ(JDK 7 系とは見た目が同じだが式符号が異なる。JBR 21.0.11 の
    リフレクション計測で状態遷移 1 回あたり `next(31) % bound` 相当となることを確認)。
- `nextDouble()` = `((long)next(26) << 27) + next(27)) * 2^-53`
  (2^27 倍。2^26 ではない — 移植中に一度誤り、ゴールデンで検出)。

## 移植で再現した jar の癖(すべてバイトコード由来)
- `awj` fill: X 外側→Z 中間→Y 内側、Y のハッシュ値が変わるまで 4 辺補間値を
  キャッシュ再利用。`noise[i] += val * (1.0/amplitude)`。
- `ySize == 1` 平坦経路: 1 角のみ 2 勾配 (`grad2`)、他は `y=0.0` の 3 勾配。
- `awk`: オクターブ毎 `amp` 半減、`dx = (double)x * amp * scaleX` の順序、
  long 床値→`% 16777216` のラップは X/Z のみ。旧 8 引数版は y 原点 10・
  ySize 1・scaleY 1.0 固定で 3 つ目の double 引数を無視。
- `awo`: 床値が `d > 0 ? (int)d : (int)d - 1`(+0.0 が -1 になる癖)、
  F2 = 0.5(√3−1)、G2 = (3−√3)/6、12 勾配、×70。point はオフセット無視、
  fill はオフセット加算。`awl` の 9 引数 populate は 0.55 固定、8 引数版は 0.5。

## 検証
### ハーネス(Java・計測のみ / 本番非依存)
- `NoiseOracle.java` を JBR 21 + 難読化 `mc-server-1.7.10.jar` で実行し、
  シード 0..9 の出力を IEEE-754 ビット列(16 進)でダンプ
  → `noise_goldens_1710.txt` (95 行, 226KB 相当)。
  - LCG: int32×8 / nextInt(256)×4 / nextInt(268435455)×3 / nextInt(1) / nextDouble×4
  - AWJOFF / AWOFF: オフセット 3 倍
  - AWK(3 次元・平坦) / AWL(populate・point) / AWOF・AWOP: 各形状
- `LcgProbe.java`(リフレクション)で内部状態まで突合し、Rust 側
  `lcg_check` 出力と状態 hex が完全一致することも確認。

### Rust
- `worldgen::noise::tests::matches_jar_noise_goldens_bit_for_bit`:
  全 95 行をビット単位一致で PASS。
- ローカル品質ゲート(`origin/main ac4dff4d` ベース、worktree `track-b-genlayer`):
  - `cargo fmt --all -- --check`: PASS
  - `cargo clippy --workspace --all-targets -- -D warnings`: PASS
  - `cargo test --workspace --all-targets --no-fail-fast`: 全 PASS。
    ただし `basename_world_shutdown` の 1 件は並列高負荷時に 15 秒シャットダウン
    期限に間に合わない既存の負荷依存 flake として、単独実行で PASS を確認
    (本 PR の変更は純粋な数値モジュール追加で無関係)。
  - `cargo build --release -p vanilla-server -p legacy-status-server`: PASS
- GitHub Actions の Rust CI は方針上実行しない(ローカル検証のみ記録)。

## 影響範囲
- 追加: `apps/vanilla-server/src/worldgen/noise.rs`、
  `apps/vanilla-server/src/worldgen/noise_goldens_1710.txt`、本ドキュメント。
- `worldgen.rs` に `#[allow(dead_code)] mod noise;` の 1 行のみ追加。
  IRW4 の生成コード・既存 IRW ワールドの生成結果は不変。
- サーバー挙動・プロトコル・保存形式の変更なし(実機検証 NOT_RUN で可)。

## 次の一手
- この基盤を使った 1.7.10 地形生成器(CaveGen/Min生成の jar 照合)への展開は、
  IRW4 との住み分け(バージョンゲート)設計を docs/51 §4 に沿って別途行う。
