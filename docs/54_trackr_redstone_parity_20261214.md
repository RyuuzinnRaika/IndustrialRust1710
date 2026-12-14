# 54. Track R: レッドストーン 1.7.10 パリティ監査 (2026-12-14)

## 目的
- 1.7.10 レッドストーン機構のエンジン実装を Wiki 仕様 (minecraft.wiki
  Redstone / Quasi-connectivity 各記事) と突き合わせ、実データ上の乖離を
  1 件修正し、回帰固定用のゴールデン回路テスト 8 本を追加した。

## 監査結果 (実装済みの挙動 — 変更不要と確認)
| 機構 | 1.7.10 仕様 | エンジン実装 | 判定 |
|---|---|---|---|
| ダスト | 隣接で -1、15 本で減衰、支持面の強power | `block_tick` 回路評価 (支持下+水平+段差) | 一致 |
| トーチ反転 | 1 レッドストーン tick (2 ゲーム tick) | `pending_torches` +2 | 一致 |
| トーチ燃焼 | 60 tick 内 8 回消灯 → 160 tick 固定 | `torch_burnout_until` (+160) | 一致 |
| リピーター | 設定×2 ゲーム tick、側面ロック維持 | `pending_repeaters` delay=((meta>>2&3)+1)×2、`repeater_locked` | 一致 |
| コンパレータ | 2 ゲーム tick 遅延、比較/減算、容器強度 | `pending_comparators` +2、`comparator_strength`、容器 override (1.8 のケーキ値 3 系は採用せず 1.7.10 準拠) | 一致 |
| ボタン | 石 20 ゲーム tick / 木 30 ゲーム tick | `interact_device` 77→20 / 143→30 | 一致 (よく誤認される 30/15 ではなく Wiki 準拠の 20/30 を確認) |
| レッドストーンブロック | 全隣接面 15 | `signal_into` 152 => 15 | 一致 |
| ピストン QC/BUD | 上部空間の power をサンプリング (上部 2 段上・水平 4 隣) | `quasi_connected_from_above` + REG-164 テスト | 一致 |
| オブザーバー | 1.7.10 に存在しない (1.9 追加) | レジストリ・エンジンとも不在 | 一致 |
| ホッパー | 8 tick クールダウン搬出 | `hoppers.rs` (専用テストあり) | 一致 (範囲外詳細はホッパー側記録) |

## 修正した乖離 (1 件)
**ディスペンサー / ドロッパーの準接続 (quasi-connectivity) 欠落。**
- 仕様: QC はディスペンサー・ドロッパー・ピストンの性質 (Wiki「Tutorial:
  Quasi-connectivity」冒頭「a property of dispensers, droppers, and
  pistons… everything discussed here applies to dispensers and droppers
  as well」、ドロッパーは 13w03a (1.5) 追加時より QC 対象 → 1.7.10 でも有効)。
  「上部空間を起動しうるもの」はメカニズム本体を隣接起動できない位置
  (斜め上・2 段上) からも発火する。
- 従来: 23|158 の起動判定は `powered_near` (自ブロック 6 近傍の弱power) のみ
  = 上部空間サンプリング無し。ピストン (29|33) は QC 実装済み。
- 修正:
  1. `World::quasi_connected_from_above` (2 段上 + 上部空間の水平 4 隣からの
     power) を新設し、`push_piston` のインライン実装を共通化 (挙動不変)。
  2. `device_changes` の 23|158 分岐を
     `powered_near(x,y,z) || quasi_connected_from_above(x,y,z)` に拡張。
     発火は立上りエッジのみ (メタ bit 3) で、`block_tick` 側の
     `fired_devices` 検知 (world.rs) により実動作 (噴射/排出) も発火する。
  3. `wake_block_updates` 第 2 段 (O(36) 距離 2 探査) の `pending_devices`
     起動対象に 23|158 を追加 — QC ソース (斜め上・2 段上) の変化で
     ディスペンサーが再評価されるための配線 (ピストン等は既存)。

## 追加テスト `world::devices::redstone_golden_1710` (8 本)
1. `dispensers_and_droppers_are_quasi_connected_from_the_space_above`
   — 斜め上トーチ (直隣接経路が無い形状) で 23/158 の bit3 が立上り、
   除去で戻る。QC 専用経路であることを形状で担保。
2. `dust_line_decays_one_level_per_block_and_dies_after_fifteen`
   — 15→1 減衰、16 本目は暗い。
3. `redstone_torch_inverts_after_two_game_ticks`
   — 強power化 2 tick 後に消灯 (3 tick 目)、除去後も同様に点灯。
4. `repeater_delay_steps_in_two_game_ticks`
   — 設定 1..4 の点灯 tick 差が厳密に 2 (レッドストーン tick 単位)。
5. `comparator_carries_container_strength_and_subtracts_side`
   — 容器強度 12 を 2 tick 遅延で保持、比較維持、減算切替で 12-8=4。
6. `dust_lines_cross_chunk_boundaries`
   — x=16 / x=-16 境界を跨ぐダスト列 (±14 トーチ、15/16/18 の強度保証)。
7. `buttons_release_after_twenty_and_thirty_game_ticks`
   — 石 20 / 木 30 の窓を固定 (19 で押下、duration で解除)。
8. `redstone_block_powers_dust_on_every_face`
   — 4 水平面 15、1 本先 14。
- テスト教訓: 支持 sweep で「空気中のダスト」は除去されるため、回路テストの
  ダストは全て石支持の上に構築した (エンジン仕様として妥当)。

## 既知の近似 (変更せず・文書化)
1. **update-based QC (純 BUD)**: vanilla は「起動条件を満たすが block update
   を受けるまで起動しない」遅延状態を持つ。本エンジンは wake 時に常に
   再評価するため immediate QC は一致、純 BUD の遅延挙動は簡略化。
   wake 距離 (2 ブロック) は vanilla の taxicab-2 更新と対応済み。
2. **真上の power サンプリング**: 回路評価は支持面 (下) + 水平 4 方向 + 段差
   を見るが、ダストの真上の電源 (吊りトーチ等) は拾わない。支持 sweep で
   浮遊ダストが除去される構成が大半のため実影響は稀。jar オラクル検証後に
   別 PR で判定する。
3. **再起動タイマー**: pending ボタン/リピーター/燃焼猶予は IRW に逐次
   永続化されず、ロード時に「満タンの duration」で re-arm (vanilla の
   TileTicks 残時間保存に対する近似)。既存 ADD-023 系テストで
   「解除は必ず 1 回」まで保証済み。IRW 保存形式変更は本番ワールド影響の
   ため承認待ちハイレスクとして分離。

## 品質ゲート (ローカル; ポリシーにより Actions Rust CI 不使用)
- `cargo fmt --all -- --check`: PASS
- `cargo clippy --workspace --all-targets -- -D warnings`: PASS
- `cargo test --workspace --all-targets --no-fail-fast`: 全件 PASS (0 失敗)
- `cargo build --release -p vanilla-server -p legacy-status-server`: PASS
- 実機 (25565) 検証: NOT_RUN (ライブサーバへはデプロイしない)

## 影響範囲とリスク
- 変更は `world/devices.rs` (23|158 判定 + 共通ヘルパー) と `world.rs`
  (wake 第 2 段の起動リストに 23|158) のみ。既存経路 (ピストン QC、
  ダスト、トーチ、リピーター、コンパレータ) はコード共有化のみで挙動不変。
- 動作変化は「ディスペンサー/ドロッパーが斜め上・2 段上の power にも
  反応する」= 1.7.10 準拠側の挙動へ寄せる修正。既存ワールドで上部空間に
  電源を這わせていた構築のみ影響 (1.7.10 では発火していたはずの構築)。
