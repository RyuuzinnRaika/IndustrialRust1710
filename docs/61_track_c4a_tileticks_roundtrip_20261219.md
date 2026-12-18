# 61. Track C4a — Anvil `TileTicks` 無損ラウンドトリップ仕様 (2026-12-19)

基準: `origin/main @ b1c12f4b`。docs/59 §3 の Track C 引き継ぎ仕様（「保存だけ
して誰も消費しない形にしない」「取込時は起床集合へマージ + 再出力時に再エンコード」）
の最初の作業単位 (C4a: TileTicks)。`Entities` 往復は C4b として別途。

## 1. 適用範囲（ゲート）

- **自サーバーのスナップショット往復のみ**: `.irw` (+ X-3 `.timers.json`) →
  `--export-anvil` の `.mca` → `--import-anvil` で再取込。バニラワールド直接
  取込は従来どおり fail-closed（`anvil_import` の level identity ゲート
  `"IndustrialRust1710 Export"` を通るスナップショットのみ受理）。
- FS16 (Anvil 昇格) / FS08 (バニラへの書き戻し承認) の**対象外**。`.irw`
  バイナリ形式は無変更（既定の本番保存形式に一切触れない）。
- `Entities` キーは C4b まで従来どおり拒否を維持
  （「entities cannot be imported yet」）。

## 2. エンコーディング（書出）

エクスポートは X-4 台帳 (`World::scheduled_timers()`、docs/59 §2 の状態級と
1:1) を、チャンク単位の vanilla `TileTicks` 7 キー複合リストとして書く:

| キー | 値 |
| --- | --- |
| `i` | ブロック ID（メタなし） |
| `x`,`z` | チャンクローカル 0..15、`y` は絶対 0..255 |
| `p` | クラス引数 `TimerClass::snapshot_param`（下表） |
| `pt` | 固定 4（vanilla 優先域 0..15 内） |
| `t` | **残りティック** 1..=160（スナップショットの `Time` は 0 固定のため、絶対期限でなく残り値） |

`p` によるクラス区別（領域は互いに素。両方向で一意に復号）:

| クラス | `p` |
| --- | --- |
| ButtonRelease | 0 |
| TorchFlip{light} | 8 + light (8/9) |
| TorchExtinguish | 16 |
| TorchBurnout | 24 |
| Repeater{pending} | 32 + pending (32/33) |
| Comparator{strength} | 48 + strength (48..=63) |

vanilla 1.7.10 の `updateTick` は上記全ファミリーで `p` を再読メタから
決定し無視するため、外部リーダーには無害なブロック再チェックへ劣化する。
台帳エントリのブロックが消滅/置換済みの場合は書出時にスキップ
（台帳は書き出されるチャンクの状態と必ず一致する）。

`TorchExtinguish` は締切表でなく集合なので `t=1` の最小値で出力し、
インポート側は値を消費しない。

## 3. 復号と検証（取込）— 全項目 fail-closed

1 エントリごとに以下を全て検証し、1つでも失敗すれば**公開前に**インポート
全体を拒否する:

1. 7 キーすべて存在且つ Int
2. `x`,`z` ∈ 0..15、`y` ∈ 0..255（チャンクカラム内）
3. `pt` ∈ 0..=15（vanilla 優先域）
4. `t` ∈ 1..=160（台帳の上限 = トーチ燃焼 160t）
5. `p` が上表のエンコーディングから一意に復号できる（未知値拒否）
6. クラスと `i` のブロックファミリーが一致（`block_family_ok`）
7. `i` が実際にその位置へインポートされたブロックと一致
8. チャンクあたりエントリ数上限 4096（フラッディング防止）

成功したエントリは `World::stage_scheduled_timer` で対応する起床集合・
締切表（`pending_buttons/torches/repeaters/comparators`、燃焼台帳、消灯集合）
へ**ライブクロック基準でマージ**され、取込完了時に X-3 `.timers.json`
サイドカーとして公開される。よって取込後の初回起動は再腕（満了値）でなく
**正確な残りティック**でカウントダウンを再開する。アイドル台帳はサイドカー
を残さない（`World::save_timers` の既存挙動と一致）。

## 4. `scheduled_timers()` 単一供給源化と境界

X-3 サイドカー (`save_timers`) も `scheduled_timers()` を唯一の供給源として
生成する（台帳グループはティックループが永続化する締切集合と正確に同一）。
境界規定: 締切がまさに現 tick のエントリは**残り 1 にクランプして保持**する
（旧実装は残り 0 で記録。現 tick 発火前のクラッシュ窓でエントリを失わない
ため、また TileTicks の `t ≥ 1` 境界と両立するため）。精度への影響は
当該エントリが最大 1 tick 遅れて発火する方向のみで、取りこぼしは無い。

## 5. テスト

- `timer_ledger_roundtrips_through_snapshot_tile_ticks`（anvil_import）:
  6 クラスをライブ台帳でエクスポート → インポート → サイドカーの残り値
  完全一致 + 再ロード後の台帳に全クラスが復元されること。
- `forged_snapshot_tile_ticks_fail_closed_in_decode`: 未知 `p`、クラス/ID
  不一致、`t` 範囲外（0/161）、カラム外座標、キー欠損/型違い、空ワールドの
  位置不一致を全て拒否。
- 既存 X-3 ゲート（`timers_sidecar_survives_a_real_button_press_restart`、
  `..._exact_remaining_countdown` ほか）は不変で緑。

## 6. 品質ゲート（ローカル。Actions Rust CI は方針上未実行）

| ゲート | 結果 |
| --- | --- |
| `cargo fmt --all -- --check` | PASS (exit 0) |
| `cargo clippy --workspace --all-targets -- -D warnings` | PASS (exit 0) |
| `cargo test --workspace --all-targets` | **全通過** (EXIT=0、94 suites・1643 PASS・失敗 0) |
| `cargo build --release -p vanilla-server -p legacy-status-server` | PASS (exit 0) |
| `tools/test_language_policy.py` | OK (2 tests) |
| 実機 (#573) | **NOT_RUN** |
