# 51: 統合進捗・機能監査レポート（2026-12-14）

指令（2026-12-13）の 3 本柱 — (1) ライブ 25565 復旧、(2) #635 受け入れ準備、
(3) Track B/C 並行開発 + ゲーム機能監査 — の到達点。判定は 4 段階:

- **完全完了** = 実装 + 自動テスト + 実機（クライアント）検証まで確認
- **実装済み未検証** = 実装 + 自動テストあり。実機 in-game は #573 ゲートで NOT_RUN
- **部分実装** = 中核はあるがバニラ全機能の網羅・照合が未完了
- **完全未実装** = 該当コードなし

> 本レポートの機能監査は**静的監査**（コード + テスト + 既知 jar oracle 参照）であり、
> 全機能の実機踏破は行っていない。実機検証は例外なく #573（実クライアント）待ち。

---

## 1. ライブサーバー 25565 復旧 — 完全完了（ローカル検証）

- 停止原因: **Windows Update による OS 再起動**（12/12 16:41〜16:46、Event 1074 /
  TrustedInstaller.exe + MoUsoCoreWorker.exe、LastBoot 16:45:49）。アプリ起因の
  痕跡なし（最終窓 TPS 20.01・missed_ticks 0 で強制 kill まで健全）。→ docs/41 §9
- 整合性: 配置 exe SHA256 `33D09E77…C6B8AB` = 12/11 デプロイ記録と一致、world =
  12/11 フルバックアップとバイト一致、`--verify-world` PASS（IRW 9 files）。
- 復旧（12/13 20:39）: 直前バックアップ → 同一 exe 起動 **PID 18344** →
  `check_server_ready` READY → 起動後 `--verify-world` PASS。
- 実接続 5 ゲート（新規 `tools/verify_live_25565_recovery.py`、RaikaDebug）:
  **login / chunks / movement / save / reconnect 全 PASS**。
- 本レポート作成時点も稼働継続: TPS 20.0・missed_ticks 0・MSPT mean 0.23ms。
- 再発防止（自動起動）は**管理者承認待ち・未実施**（docs/41 §9.5）。
- main SHA: `9ca232db`（docs/41 §9 + 検証ツール）。

## 2. #635 移行 — 受け入れ準備完了（実機・承認ゲートは残存）

- **Rust ops 3 アプリ**（server-console / branch-prune / maintenance-supervisor）は
  既に main（docs/47・docs/48）。コード移行は完了、caller 切替は保留。
- **TUI 実機受け入れ手順** = docs/50（12 項目、WinForms 契約基準）。
  main `c6927510`。チェックリスト自体は **NOT_RUN**（OPERATOR 実機必要）。
- **branch-prune 往復整合ハーネス** = `tools/verify_branch_prune_parity.py`
  （Python 既存 vs Rust 代替の dry-run candidate 集合を diff、dry-run 専用、
  GITHUB_TOKEN 必須で fail-closed）。main `ca1070e8`。
  実走は **NOT_RUN**（ローカルに GITHUB_TOKEN なし / GitHub は MCP 経由のみ）。
  1 週間の soak 比較後に cron 切替・`--apply`（管理者承認要）。
- 旧実装（maintenance_supervisor.py / prune_merged_pr_branches.py / ServerGui.cs）
  削除は caller 切替完了まで保留。

## 3. Track C — Anvil TileEntity 往復（C2） 完全完了（ローカル検証）

- 実装: インポートが自エクスポートの書く TileEntity（Chest 54/146 / Furnace 61/62
  +Burn/Cook / Hopper 154 / Cauldron(精錬台) 117 +BrewTime / MobSpawner 52）のみ
  受け、ネイティブ サイドカーへ復元。MobSpawner は検証後破棄（ブロック 52 が権威）。
- dupe 防止: 復元 Chest 座標を `generated_claimed` マーク（新規 `Chests::staged_claim`）。
- 権限分離: `world::is_importable = is_placeable ∪ {52,61,62}`（**ライブ配置は不変**）。
- all-or-nothing 公開（サイドカー → save_new が commit 指標）。
- テスト新規 5 本。docs/49。main `94a6ca24`。
- ゲート: fmt PASS / workspace test **1,606 passed・0 failed**（91 ターゲット）/
  clippy `-D warnings` PASS。実機 in-game **NOT_RUN**（#573）。
- 非対象（次単位）: Entities/TileTicks、Sign/Skull 等ネイティブ equivalent 不在型、
  FS16（Anvil 主保存昇格）。

## 4. Track B — 地形 worldgen パリティ（このセッションでは前進なし）

- 並列分析を試みたサブエージェント（explore）が **2 回連続で通信失敗**
  （ECONNREFUSED → ヘッダ待ち timeout）。StarBED 並列経路は**未実証**。
- 結果、Track B の gap 分析は**このセッションでは未完了**（完全未着手ではない:
  docs/45 に 2f2b4047 の GenLayer 地形パリティが main 済み。次の 1 単位選定が未了）。
- 次アクション: サブエージェント無しで gap 分析を直実施、または StarBED 疎通回復後に再試行。

## 5. ゲーム機能監査（静的監査・6 領域）

| 領域 | 判定 | 実装の所在（要約） | 自動テスト | 実機(#573) |
|------|------|--------------------|-----------|-----------|
| 馬インベントリ | 実装済み未検証 | `mobs.rs` `horse_window`/`horse_store`/`horse_vehicle_of`、鞍・鎧・チェスト相互排他、`window_open::encode_horse`(型11)。`commands.rs` Summon の Variant(0馬/1ロバ/2ラバ) | 多数（taming/breeding/drop/鞍鎧チェスト返却/コンテナ規則 10068 等） | NOT_RUN |
| ガスト反射帰属 | 実装済み未検証 | `mobs.rs` `reflect_fireball` + `reflected` フラグ（vanilla の shooter 差替えの代替）。衝突判定で「撃ったガストにも当たる」 | 有（`a_reflected_fireball_strikes_the_ghast_that_fired_it`、 blaze/矢/NaN は反射不可） | NOT_RUN |
| Mob 次元分離 | 実装済み未検証 | `dimensions.rs` DimensionManager（Nether=-1/Overworld=0/End=1、ファイル分離・座標変換）。Mob は `<world>.mobs.json` に次元別永続化 → 次元ごとにストアが分離 | 次元モジュール + jockey 永続化テスト | NOT_RUN |
| レッドストーン | 部分実装 | `world.rs` に本物の配線伝搬（dust -1 減衰・`signal_into` 光源/強給電不透明・昇降・変更バジェット反復）、`wake_block_updates`、timed 解放。`chests/dispensers` comparator 強度。配置可: dust55/torch50/76/repeater93-94/comparator149-150/daylight151 | 伝搬・comparator・解放のテスト有 | NOT_RUN |
| GUI（ウィンドウ） | 実装済み未検証 | `window_open.rs` Protocol5 数値 window type（encode/encode_horse）、chest/furnace/workstation/brewing/enchanting 窓。`main.rs` active_horse/active_window 同期 | `all_supported_window_kinds_have_legacy_protocol5_wire_layout` 他 | NOT_RUN |
| 管理コマンド | 実装済み未検証 | `commands.rs` 構造コマンド表: /give /setblock /effect /summon /enchant /tp /gamemode /time /weather /difficulty /gamerule /op /deop /kick /ban /whitelist /stop + /help /list /me /tell。`command_completion.rs` レベル別補完。`admin.rs` OP/ban/whitelist の vanilla 互換 JSON 永続化（offline で OP 権限昇格なし） | コマンド単位のテスト多数 | NOT_RUN |
| #573 実クライアント | ゲート自体 NOT_RUN | 実機 in-game 検証（0x35 GUI 往復・馬窓・反射の実画面確認）を以て上記を完全完了へ昇格 | — | 実施待ち |

補足:
- レッドストーンを「部分実装」にした根拠: 配線・松明・リピーター・コンパレータ・
  日照センサーの**中核伝搬**は実装・テスト済みだが、1.7.10 全レッドストーン要素
  （例: 複合クロック、ピストン連鎖との相互作用、観測系辺りのエッジ）までの**網羅照合**
  は本静的監査では確認できていない。バニラ jar との差分照合が未了の領域を残す。
- 上記いずれも**完全未実装はない**。実機検証の一本道（#573）が残るのみ。

---

## 6. ゲート結果サマリ（ローカルのみ / GitHub Actions Rust CI は方針上 未実行）

| 項目 | main SHA | 判定 |
|------|----------|------|
| live 25565 復旧 + docs/41 §9 + 検証ツール | `9ca232db` | 復旧 PASS / 実機 #573 NOT_RUN |
| C2 Anvil TileEntity 往復 + docs/49 | `94a6ca24` | fmt/test(1606/0)/clippy PASS / 実機 NOT_RUN |
| docs/50 TUI 受け入れ手順 | `c6927510` | docs / 実装受入 NOT_RUN（要 OPERATOR） |
| branch-prune 整合ハーネス | `ca1070e8` | py_compile/policy PASS / 実走 NOT_RUN（要 GITHUB_TOKEN） |
| Track B gap 分析 | — | このセッション未完了（サブエージェント通信失敗×2） |

## 7. 残タスク / ブロッカー

1. **実機検証 #573**（最重要ゲート）: 馬窓・反射・GUI・管理コマンド・C2 復元コンテナの
   実クライアント確認。→ 機械の前に OPERATOR が必要（コード側は全対応済み）。
2. **docs/50 全 12 項目 PASS 記録** → その後 `run-windows.ps1` 既定 GUI を Rust 化。
3. **branch-prune 1 週間 soak 比較**（要 GITHUB_TOKEN）→ cron 切替 + `--apply`（要管理者承認）。
4. **Track B gap 分析**を直実施 or StarBED 疎通回復後に再試行（次の 1 単位を選定）。
5. **自動起動（再発防止）**の承認判断（docs/41 §9.5）。
6. C2 次単位: Entities/TileTicks 復元、FS16（Anvil 主保存昇格）は docs/17 ゲート後。
