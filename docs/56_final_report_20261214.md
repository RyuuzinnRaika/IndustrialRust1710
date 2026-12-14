# 56. 最終統合レポート — 2026-12-14 セッション (Track B/C/R/G + 運用)

基準: `main @ ac4dff4d` (docs/51 baseline) → **`main @ 22ad7748`** (本セッション最終)。
方針 (Rust-only / Actions Rust CI 不使用 / 直接 push 禁止→ PR+FF push /
ライブ 25565 非停止・非デプロイ) は全期間遵守。

## 1. セッション統合一覧 (新しい順)
| PR | SHA | 内容 |
|---|---|---|
| #1384 | `22ad7748` | docs/55 Track G 6 層台帳 |
| #1383 | `995917ca` | Track R: ディスペンサー/ドロッパー QC 修正 + ゴールデン回路 8 本 + docs/54 |
| #1382 | `59303b8b` | Track C3: MobSpawner 無損保存 (SpawnerSpec 8 フィールド) + docs/53 |
| #1381 | `2ff89fc8` | Track B: jar 検証ノイズ基盤 (JavaRandom + octaves、golden 95 本ビット一致) + docs/52 |
| (前半) | `ca1070e8` | branch-prune 往復整合ハーネス (Python) |
| (前半) | `ac4dff4d` | docs/51 統合ステータス baseline |
| #1379 | `c6927510` | docs/50 server-console 実機受け入れ手順 |
| #1378 | `94a6ca24` | C2 TileEntity 往復 + docs/49 |
| #1377 | `9ca232db` | ライブ 25565 復旧記録 + 検証ツール |

## 2. 各トラック到達点
- **Track B (ノイズ基盤)**: `worldgen/noise.rs` (JavaRandom + awj/awk/awl/awo)
  を jar リフレクションオラクルで golden 95 値 (seed 0..9) **ビット一致**。
  既存ワールド生成結果は不変 (既存経路は noise 未接続)。
- **Track C (Anvil 無損)**: C2 コンテナ系 + C3 MobSpawner。`<world>.mobs.json`
  に `SpawnerSpec` (serde default / 形式破壊なし) で EntityId+8 パラメータを
  保持し、import→spawn→export が往復。オーバーライド無し派生経路はビット同一。
- **Track R (レッドストーン)**: Wiki 準拠監査 10 機構。乖離 1 件
  (ディスペンサー/ドロッパー準接続欠落) を修正、ゴールデン回路 8 本追加。
  オブザーバー不在 (1.7.10 正) を確認。既知近似 3 件は文書化 (docs/54)。
- **Track G (台帳)**: 6 層台帳 22 項目 — U 2 / P 1 / X 3 / T 4 / N 11 / A 2
  (docs/55)。
- **Track D (Rust ops)**: コード移行済み (#635)。実走・既定化ゲートは承認待ち。

## 3. 品質ゲート (全統合対象、ローカル)
| ゲート | 結果 |
|---|---|
| `cargo fmt --all -- --check` | PASS |
| `cargo clippy --workspace --all-targets -- -D warnings` | PASS |
| `cargo test --workspace --all-targets --no-fail-fast` | Track R で **全件 PASS**。C3 時点で既知の Windows ファイルロック flake 1 件 (単独再実行 PASS) のみ |
| `cargo build --release -p vanilla-server -p legacy-status-server` | PASS |
| GitHub Actions Rust CI | 方針上 **未実行** (手動 trigger 不使用) |
| 実機 in-game (#573) | **NOT_RUN** (全機能共通ゲート) |

## 4. 一致率サマリ
- レッドストーン照合: 監査時 9/10 (90%) → 修正後 照合済み挙動 100%、
  残 3 は X 分離 (docs/54/55)。
- ノイズ golden: 95/95 = **100% ビット一致**。
- ライブ復旧実接続: 5/5 ゲート PASS。

## 5. ブロッカー (外部ゲート)
1. **#573 実クライアント検証**: 馬窓・反射・GUI・コマンド・C2/C3 復元・
   レッドストーンの in-game 確認。OPERATOR が機械の前にいる必要がある。
   → §7 手順書参照。
2. **管理者承認待ち**: 自動起動有効化 (§6)、prune cron 切替 + `--apply`、
   TUI 既定 GUI 化 (docs/50 12 項目 PASS 後)、IRW 保存形式変更要の
   X-3 (タイマー永続化)。
3. **GITHUB_TOKEN ローカル不在**: prune 整合ハーネス実走 NOT_RUN。
   次単位: ハーネスへ `--fixture-dir` オフラインモード (明示 opt-in、
   fail-closed 維持) を追加してロジック先行検証。
4. **StarBED サブエージェント**: 過去サイクルで通信失敗のため本セッションは
   全トラック直列・メイン AI 直実装。

## 6. 自動起動 (再発防止) 設計 — 有効化は管理者承認待ち
docs/41 §9 の停止教訓 (OS 再起動でサーバプロセス消失、復旧まで人手 ~28h)。

**方式 (提案)**: Windows Task Scheduler のログオン時/ブート時タスク +
`maintenance-supervisor` (Rust 済み) の `--autostart` モード。
1. タスク: `IndustrialRust1710-AutoStart`、SYSTEM 権限、遅延起動 60s
   (ネットワーク待ち)、再接続リトライ 3 回。
2. supervisor が起動前チェック: (a) 25565 リッスン済みなら何もしない
   (二重起動防止)、(b) `--verify-world` PASS を要求、FAIL なら起動せず
   通知 (journal/メール) — **検証通らぬバイナリ・ワールドの自動起動作禁止**。
3. 起動後は `check_server_ready` → READY 確認、60s 内 READY 不可なら
   停止して障害ログ (自動再起動ループ抑止: 連続 3 回失敗で停止固定)。
4. バイナリ差し替え運用は不変 (デプロイ記録 SHA と突合、不一致は起動拒否)。
5. 解除はタスク無効化のみ (設定ファイル不要、監査容易)。

現状 **未実施** (承認ゲート)。有効化手順はこの設計 + docs/50 手順書に準拠。

## 7. #573 実クライアント検証手順 (OPERATOR 向け簡易版)
docs/50 が TUI (#635) 手順なので、ゲーム側の一本道を列挙する:
1. 検証用コピーワールドでテストサーバ起動 (本番 25565 は使用しない)。
2. 1.7.10 公式クライアントで接続 → チャンク受領・移動・再接続を確認。
3. 馬: taming → 鞍/鎧/チェスト装着 → 窓 (type 11) 往復 → 返却。
4. ガスト: ファイアボール反射が射手自身に当たる実画面確認。
5. コンテナ: Anvil import 済みの Chest/Furnace/MobSpawner (カスタム
   EntityId) がワールドで復元され、spawner が保存種別で湧くこと。
6. レッドストーン: docs/54 ゴールデン 8 回路を実ワールドに組んで
   同一挙動 (トーチ 2 tick、リピーター 2 tick 刻み、ボタン 20/30、
   ディスペンサー斜め上発火) を確認。
7. 管理コマンド: /give /setblock /summon /tp /gamemode /ban /whitelist 往復。
8. 結果を #573 に記録 → docs/55 の N 項目を A へ昇格。

## 8. 次セッションの推奨目標
1. X-2 (ダスト真上電源) の jar オラクル判定 — ir-tb-oracle 環境再利用。
2. prune 整合ハーネス `--fixture-dir` 実装 (Python tools/、承認不要で先行可)。
3. ノイズ基盤の次単位: noise 実接続 (既存生成非破壊の version gate 設計)。
4. #573 実施 (OPERATOR 同席時) — 全 N 項目の一括 A 昇格。
5. 承認が下りたものから §6 自動起動 → 実装 PR (Rust supervisor 側)。
