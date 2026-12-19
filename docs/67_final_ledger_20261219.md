# 67. 週期完了台帳 — 2026-12-19 (Phase 5–6 close-out)

基準: `origin/main @ e12421ec`。docs/56 (2026-12-14 統合レポート) 以降の
全統合を台帳化し、H 保留・NOT_RUN・既知逸脱・並行作業事故を 1 箇所に
閉じる。docs/04 §8 の 95 要件 ID に対する**今週期で証拠が動いた領域のみ**
差分を記録し、触れていない ID は 2026-10-28 状態のまま (再監査済みでない
ことを明示)。詳細は各 docs を参照し、本 docs は重複しない。

## 1. 今週期の統合一覧 (#1386 → C4c)

| PR/コミット | 内容 | 要件領域 | 証跡 docs |
| --- | --- | --- | --- |
| #1386 | X-1 起床 reach + X-2 6 面ダスト | B (redstone) | docs/55 |
| #1387 | X-3 タイマー sidecar 永続 | B/E | docs/55 |
| #1388 | Parity U 看板・スカル往復 | E | docs/46 系 |
| #1389 | prune ハーネス offline 再生 | F/ops | docs/47 系 |
| #1390 | dispenser/dropper 9-slot window | D | — |
| #1391/#1392 | skull 144 / bed 配置統合 | D/placement | — |
| #1393 | /summon ChestedHorse 系 | C | — |
| #1394 | C11 experience.json journal + grid | E/D | — |
| #1395 | protocol-5 窓マトリクス + ADD-102 | N/S/G | docs/57 |
| #1396/#1397/#1400 | 1.7.10 配置表 strict 化 (131 訂正) | D/placement | docs/58 |
| #1398 | エンチャ dead-code 退役 | G | — |
| #1399 | 商人 0x3F MC\|TrList + C17 | S/window | docs/57 §5 |
| #1401 | ビーコン MC\|Beacon + 0x35 action 3 | S/window | docs/57 §5 |
| #1402 | X-4 TileTicks 判断 (汎用台帳却下) | B | docs/59 |
| #1403 | A10 TravelCheckpoint 意図ジャーナル | A10 | docs/60 |
| #1404 | **C4a** TileTicks 台帳往復 | E41–E50 | docs/61 |
| #1405 | boss summon (EnderDragon/WitherBoss) | C | docs/62 |
| #1406 | **C4b** ground-drop Entities 往復 | E41–E50 | docs/63 |
| #1407 | golem 生成の村戸ゲート (1.7.10) | C | docs/62 §7 |
| #1408 | /effect ID 表訂正 (2=Slowness) | commands | — |
| #1409 | save_state shim 退役 (dead-code sweep) | G | docs/64 |
| e165386f* | **雷雨落雷 0x2C + /toggledownfall** | C/天気 | docs/65 |
| e12421ec* | **C4c** hanging (絵・額縁) 往復 | E41–E50 | docs/66 |
| #1410 | 週期完了台帳 (本 docs) | 台帳 | docs/67 |
| #1411 | console ワーキングセット・スパークライン (160 部リング) | F/ops | docs/47 追補 |
| #1413 | **hot-fix**: 0x2C 本文の x/y/z 座標 triple 欠落 (雷雨時の実クライアント desync) | N/S/wire | docs/65 エラータ |
| #1414 | 落雷のエンティティダメージ (`Lightning` 帰属・死因メッセージ) | C/天気 | docs/65 §7 |
| #1416 | 落雷の実ソース検証 — 検証済み AABB・クリーパー帯電 (byte 17)・豚→Pigman | C/天気 | docs/65 §8 |
| #1418 | **Mob 6 種バッチ2** — Squid/Silverfish/Mooshroom/SnowMan/Bat/WitherSkeleton (実ソース検証・mooshroom 変換・wither melee) | C/Mob | docs/70 |

\* 2 件は PR レコードなしの direct main push (管理上の異常 — §7)。

## 2. 要件領域の差分 (証拠ありのみ)

- **E41–E50 (ワールドデータ/Anvil 無損)**: 自己スナップショット往復が
  タイル (C2/C3/U) → 台帳 (C4a) → ドロップ (C4b) → 吊り下げ (C4c) まで
  `IRW1` エンベロープ方式で無損化済み。エンベロープなしエンティティ
  (バニラワールド吸收) は全面 fail-closed 継続。**残: 車両 (C4x-2 進行中)、
  Mob (C4d)、矢/オーブ**。E46/E47 は opt-in/CLI 検証経路へ再編済み (docs/57 §8)。
- **A10 (多ディメンション)**: TravelCheckpoint 意図ジャーナル配線済み
  (docs/60)。kill -9 再生前後で二重転送なしを wire 実測。
- **A01/A02 (worldgen 基盤)**: genlayer/noise は意図的隔離継続
  (docs/64 keep 判断)。full vanilla terrain chain はマルチ PR 項目のまま
  (opt-in `--generator` の設計のみ残務。IRW4 ビットは不変)。
- **S/window**: 全 legacy S2C チャネル退役完了、KNOWN_LEGACY_CHANNELS=∅
  (docs/57)。in-game 表示は #573 ゲート。
- **B (レッドストーン)**: X-1/X-2/X-3 統合、X-4 は「汎用台帳不要」で判断
  クローズ (docs/59)。容認差: 溶岩 4-tick 位相 ≤3t のみ (テスト固定)。
- **C (Mob/エンティティ)**: boss summon 名前整合 (#1405)、golem 戸ゲート
  (#1407)、雷雨落雷 (docs/65)。**残 backlog: Squid/Silverfish/Mooshroom/
  SnowMan/WitherSkeleton/Bat の 6 種** (1.7.10 のみ・並行レーン調整要)。
- **D (インベントリ/操作)**: 配置表 strict 化、dispenser 窓、/effect 表。
- **F (管理/ops)**: prune offline 再生 (#1389)。#635 本番既定化は
  §3 の H 保留のまま。
- **N (セッション/認証)**: 変更なし — 2026-10-28 台帳がそのまま有効。

## 3. H リスク — 管理者承認保留中 (この週期も動かしていない)

1. **FS16** Anvil 昇格の既定化 (既定保存形式は IRW のまま不変)
2. **FS08** バニラワールドへの書き戻し (import/unlock 全面 fail-closed)
3. **#635** 移行済み Rust ops の**本番既定化** (auto-start / prune cron
   `--apply` / TUI 既定 GUI)
4. **E46/E47** save-stage の既定動作変更 (opt-in 化済み、既定不変)
5. **`.irw` バイナリ形式変更** — 今週期は全 PR で不要 (C4 シリーズは
   サイドカー+NBT 層のみ)

## 4. NOT_RUN レジストリ

| 項目 | 状態 |
| --- | --- |
| 無改造 1.7.10 クライアント実機 (#573) | **NOT_RUN** — 今週期の全機能 (窓・天気・往復復元・落雷) の in-game 確認はここだけが残ゲート |
| GitHub Actions Rust CI | 方針 (2026-10-27) により**全 PR 未実行**。ローカルゲート記録で代替 |
| server-console Linux 実機 | クロス clippy のみ。実機実行未実施 (docs/47) |
| server-console TUI 実機表示 | NOT_RUN (docs/47) |
| apps/server-console ワーキングセット/スパークライン | 未実装 (意図的簡略化として docs/47 に明記済み) |

## 5. 既知の逸脱・容認差 (集約)

- 溶岩グローバル 4-tick 位相の再起動時 ≤3 tick ずれ (docs/59、両側テスト)
- 落雷: 間隔 600t・半径 ±64・燃焼表 8 IDは本サーバー固定値 (docs/65 §2)。
  エンティティ意味論は 1.7.10 逆コンパイルミラーで検証済み (docs/65 §8):
  被弾 AABB (x±3+半幅, y-3..+9)・一律 5 (inFire 相当 = アーマー有効・vanilla
  と一致)・クリーパー帯電 byte 17 + 爆発 radius 6・豚→Zombie Pigman 変換。
  残る記録済み逸脱: 難易度スケーリング適用・着火 8 秒無・1 落 1 回・
  火 1 点設置・Pigman の金の剣無。茶モッシュルームは 1.8+ 機能で対象外
- 天候状態機は決定論的 7 日周期 + override (vanilla の乱数遷移ではない)
- command-block nonop 偏差・packet 範囲ゲート (docs/57 38 checks)
- console の経過時間タイムスタンプ等 (docs/47)

## 6. crates/ 状況

`industrial-core` / `legacy-protocol` / `mod-analyzer` — ワークスペース
スイート (94 suites) に含まれ緑。単独の週期変更なし。

## 7. 並行作業インシデント記録 (ガバナンス)

- 2026-12-19: **同一 worktree (`track-impl-all`) を 2 セッションが共有**し、
  C4c hanging WIP と雷雨作業が衝突 (編譯不能ツリー・ブランチ force-move)。
  解決: 雷雨側を専用 worktree `weather-lightning` へ分離、相手の未コミット
  WIP は `track-impl-all` の `stash@{0}` と
  `%TEMP%\foreign-hanging-wip-20261219.patch` に二重保存 (破壊なし)。
  相手は C4c を再適用して統合済み (docs/66)。
- **PR レコードなしの direct main push が 2 件** (weather e165386f、
  C4c e12421ec)。内容はローカルゲート・docs 記録ともに完备だが、
  PR/merge discipline の観点で次回から PR 経路を厳守すること。
- 教訓: セッションごとに専用 worktree + 着手前 `git ls-remote` 競合確認 +
  共有 worktree でのブランチ force-move 禁止。

## 8. 次セッション目標

1. **C4x-2 車両往復** (track-c4x-2-vehicles — 並行セッション進行中)
2. **C4d Mob エンベロープ** (`mobs.json` 50 級フィールド×種、`k` 拡張)
3. Mob 6 種 (Squid/Silverfish/Mooshroom/SnowMan/WitherSkeleton/Bat) —
   **12-20 完了** (docs/70: 実ソース検証・wire・ドロップ・mooshroom 変換・
   wither melee。自然湧きと mob-vs-mob AI は設計判断で見送り、逸脱記録済み)
4. 実機 #573 (OPERATOR) — §4 の唯一残ゲート
5. H 項目の管理者判断 (§3)

## 9. 品質ゲート (本 docs 基準ツリー e12421ec)

| ゲート | 結果 |
| --- | --- |
| `cargo test --workspace --all-targets` | **全通過** (EXIT=0、94 suites・1667 PASS・失敗 0) |
| `tools/test_language_policy.py` | OK (2 tests) |
| 実機 (#573) | **NOT_RUN** |

| # | 実行 | 結果 |
| --- | --- | --- |
| 1 | baseline @ `e12421ec` (C4c 統合後 main) | 1667 passed / 94 suites / 0 failed / exit 0 |
