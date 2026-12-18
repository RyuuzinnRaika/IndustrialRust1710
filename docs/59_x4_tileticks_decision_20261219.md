# 59. X-4 TileTicks 台帳 — 実装可否判断 (2026-12-19)

基準: `origin/main @ 551c9c2c`。本レポートは docs/57 §7 Track R 残行および §8 目標 5
(**X-4 TileTicks 台帳の実装可否判断**) の回答。docs/55:38「vanilla TileTicks 相当の
タイマー永続化は X-4 と関連し承認ゲート分離」、docs/54 §X-3「IRW 保存形式変更は
承認ゲート分離 (H)」を前提とする。方針 (Rust-only / Actions Rust CI 不使用 /
ライブ 25565・本番ワールド非接触 / 実クライアント未検証は NOT_RUN) は遵守。

## 1. 判断 (結論)

1. **汎用バニラ風 `TileTicks` 台帳 (i,x,y,z,p,pt,t) のネイティブ実装は却下**。
   本エンジンは `NextTickListEntry` 相当の汎用ティックリストを持たず、
   サブシステム別の起床集合・締切表 (`world.rs` World フィールド
   `pending_gravity/fluid/circuit/support/ecology/weather/devices` と
   `pending_buttons/torches/repeaters/comparators` + 燃焼台帳) で動作する。
   汎用台帳を追加するのは**スケジューラの H リスク書き換え**で、
   「残り時間が正確に残っている状態」はすべて既に正確保存済みのため、
   導入しても観測可能な忠実度利得はゼロ (デッドコード化は 985d34e6 の
   死滅プリミティブ除去方針にも反する)。
2. **`.irw` バイナリ形式の変更は H (管理者承認要) のまま、且つ不要**。
   台帳系状態は全クラスが sidecar (X-3 `.timers.json` 方式) または既存
   `.irw` TNT トレーラで保持されており、新セクションを要求する残存状態は
   存在しない。承認ゲートを動かす必要がないのが本判断の実務的帰結。
3. **バニラチャンク NBT の `TileTicks`/`Entities` 往復は Track C の仕事として
   引き継ぐ**。現状 `anvil_import.rs` は両キーを fail-closed 拒否
   (`:420-421`「entities or scheduled ticks cannot be imported」)、
   `legacy_nbt.rs` は読み取り専用で「FS08 承認まで書き戻し禁止」を明記。
   無損往復 (取込→保存→再出力) は Track C でコンシューマを定義するまで
    raw リストを保存しない (消費者なしの不透明保存 = 同上のデッドコード方針違反)。
4. **残存する既知の忠実度差は 1 件のみ、容認**: 地上溶岩の 4-tick 大域位相。
   再起動時に位相 0 から再開始するため、バニラの位置毎残り時間に対し
   **最大 3 tick 早い/遅い流れの再開**になり得る。起床集合再腕による
   「流れの取りこぼしゼロ」は保証される (本 PR の新テストで固定)。

## 2. 監査表 — vanilla スケジュールティック級 → 本エンジン → 永続化先

| vanilla TileTicks が保持するもの | 本エンジンの実体 | 永続化 | 再起動精度 |
|---|---|---|---|
| ボタン/圧板解放 (20/10t) | `pending_buttons` (締切表) | `.timers.json` X-3 (残り相対) | **正確** (`timers_sidecar_survives_a_real_button_press_restart`) |
| トーチ反転 2t 遅延 | `pending_torches` | 同上 | **正確** |
| リピーター/コンパレーター遅延 | `pending_repeaters/comparators` | 同上 | **正確** (`..._exact_remaining_countdown`) |
| トーチ燃焼 160t クールダウン | `torch_burnout_until` + 消灯履歴 | 同上 (`burnout`/`extinguishes`) | **正確** |
| TNT 導火線 / 派生 TNT / 吹っ飛び | `primed_tnt` ほか | **`.irw` TNT1–TNT4 トレーラ** (TNT4 は固定小数点運動まで) | **正確** (`tnt_restart_retains_fuse_and_reemits_spawn`, `primed_tnt_falls_bounces_and_keeps_motion_across_restart`) |
| 水の流れ | `pending_fluid` 起床集合 | ロード時全流体位置の再腕 (`world.rs` 読込スキャン) | 取りこぼしなし (毎 tick 大域なので位相差なし、`falling_water..._survives_reload`) |
| 溶岩の流れ (4t 大域位相) | 同上 | 同上 | 取りこぼしなし・**位相 ≤3 tick 差 (容認)** — 本 PR 新テスト `lava_flow_resumes_on_the_next_cadence_tick_after_reload` |
| 砂/砂利落下継続 | `pending_gravity` 起床集合 | 同上 | 取りこぼしなし (`sand_gravel_fall_one_cell_per_tick_and_restore_after_reload`) |
| 回路/支持/生態/装置の再評価 | 起床集合 (遅延なし) | 同上 | 意味的に同一 (直近 tick で再評価、`powered_weighted_plates_release_after_world_reload` ほか) |
| スポーン周波等のワールド級乱数 | クロック + 乱数シード | シードは `.irw`/`.clock` | バニラも未保存 (tick list 外) |

起床集合の「再腕による過剰スケジューリング」(静的水源や支持健全ブロックまで
再評価する) は、全再評価が冪等な安全判定であるためバニラとの観測差はなし。

## 3. Track C への引き継ぎ仕様 (次の作業単位)

- 取込側: `anvil_import.rs:420-421` の拒否を、**チャンク毎 `TileTicks`/`Entities`
  の無損キャプチャ**へ置換する際は、保存だけして誰も消費しない形にしない。
  消費先の最低限 = 取込時に `World` の対応起床集合へのマージ (エンジン動作との整合)
  + 再出力時の再エンコード。`legacy_nbt.rs` の読み取り型
  (`ChunkLevel.tile_ticks`) はそのまま入力として使える。
- 書出側: `anvil_export.rs:229` は `Entities` を常に空で書いている。無損化は
  取込側と対で、**FS16 (Anvil 昇格ゲート)/FS08 (書き戻し承認) の対象外**である
  「自サーバーのスナップショット往復 (`.irw` → `.mca` → 再取込)」に限定して先行できる。
- バニラワールド直接取込 (`docs/14` fail-closed 方針) の解禁は H 据え置き。

## 4. 変更点 (本 PR)

- `world.rs` テスト 1 本追加: `lava_flow_resumes_on_the_next_cadence_tick_after_reload`
  — 溶岩を位相 2 で中断 → リロード → 新クロックの 4-tick 境界まで漏らさず、
  超過せずに流れが再開することを固定 (上記容認差の上側/下側両境界)。
- 製品コード変更なし (判断のみ。#1 のとおり新台帳は意図的に実装しない)。
- docs/57 §7/§8 の X-4 行を判断済みへ更新。

## 5. 品質ゲート

| ゲート | 結果 |
|---|---|
| `cargo fmt --all -- --check` | PASS (exit 0) |
| `cargo clippy --workspace --all-targets -- -D warnings` | PASS (exit 0) |
| `cargo test --workspace --all-targets` | **全通過** (EXIT=0、合計 1633 PASS・失敗 0。新テスト `lava_flow_resumes_on_the_next_cadence_tick_after_reload` を含む) |
| `cargo build --release -p vanilla-server -p legacy-status-server` | PASS (exit 0・残存プロセス 0) |
| `python -m unittest test_language_policy test_verify_branch_prune_parity` (tools/) | 9 tests OK |
| GitHub Actions Rust CI | **未実行** (2026-10-27 方針) |
| 無改造 1.7.10 クライアント実機 (#573) | **NOT_RUN** |
