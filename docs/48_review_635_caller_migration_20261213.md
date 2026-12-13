# 48 — Review: #635 移行の完全性監査 (呼び出し元・ワークフロー・手順)（2026-12-13）

## 目的

Track A–D（GenLayer / Anvil / Rust 運用系）の実装が一段落したので、**issue
#635 の受入条件**、とりわけ「旧ツールの呼び出し元・GitHub Actions・README・
起動手順を Rust 版へ移行」の成立状況を棚卸しする。コード移行は済んでいても、
**実運用の呼び出し元が旧実装を指したままなら移行は未完了**である。本レビューは
変更を伴わず、残作業をリスク分類して明示する。

## 移行対象 × 呼び出し元の現状

| 旧実装 | Rust 実装 | 実運用の呼び出し元 | 現状 | 切替リスク |
|---|---|---|---|---|
| `scripts/prune_merged_pr_branches.py` | `apps/branch-prune`（drop-in: `--apply` / `GITHUB_TOKEN(contents:write)` / `GITHUB_REPOSITORY` / 既定 dry-run） | **`.github/workflows/prune-merged-branches.yml` L30** が今も `python3 … --apply` を**毎週 cron 実行**（`contents: write`） | 旧 Python が現役 | **H**（破壊的・定期自動・ブランチ削除） |
| `tools/maintenance_supervisor.py` | `apps/maintenance-supervisor`（16 テスト） | 工作流の呼び出し元は**無し**（docs/31 のオプトイン手動手順のみ） | 手動 ops のみ | L（呼び出し元切替は手順文書の差し替え） |
| `tools/ServerGui.cs` + `run-windows-gui.ps1` | `apps/server-console`（docs/47・main `e2256558`）+ `run-console.ps1` | `run-windows.ps1` L69 が対話デスクトップ時依旧 WinForms を起動 | 旧 WinForms が既定 | **M**（実機 TUI 受入が前提／NOT_RUN） |

## 監査結論

- **コード移行: 3 対象すべて完了**（Rust 実装が存在し、ローカルゲート PASS）。
- **呼び出し元移行: 2 件が未完了。いずれも意図的に自動切替しない**:
  1. **prune ワークフロー（H）** — Rust 版は機能的に同一だが、`--apply` を
     本番 for 一度も走らせていない。**POLICY_RULES の H リスク**（破壊的・
     定期自動・contents:write）に該当し、管理者承認なく切らない。推奨手順は下記。
  2. **GUI 既定経路（M）** — Rust コンソールの**実機 TUI 受入（NOT_RUN）**が
     前提。実機確認前に `run-windows.ps1` の既定を切り替えない。
- **README / 手順書**: `docs/31` が `python3 tools/maintenance_supervisor.py` の
  手順を残す（オプトイン手順。Rust 版手順への差替えは低风险だが、supervisor の
  実機運用確認と同時にやるのが安全）。`docs/28` は歴史計画書なので編集しない。
- 旧実装ファイル自体の削除は管理者指示により**保留**（docs/47 §残作業）。

## prune ワークフロー切替の推奨手順（承認後に実施・本レビューでは実施せず）

1. `apps/branch-prune` を**まず `--apply` なし（dry-run）**で本番 equivalent の
   環境変数で 1 週間ぶん実行し、旧 Python 版の候補一覧と差分 0 を確認。
2. 差分 0 を確認できた PR で `prune-merged-branches.yml` を Rust バイナリ起動に
   差し替え（`cargo build --release -p branch-prune` → `target/release/branch-prune --apply`）。
   workflow の `paths`  triggers を `scripts/...py` から `apps/branch-prune/**` へ更新。
3. 切替 PR は H として管理者承認を経る。Python 版は段階移行方針で暫く保持。

## 実機待ち（ユーザー依存・NOT_RUN）

- Windows 実機での Rust コンソール TUI 目視（join/left 表示・graceful stop・
  Ctrl+C/Ctrl+Q）。→ 充足後に GUI 既定経路の切替判断へ。
- #573 実クライアント受け入れ（コンソール経由の運用確認を含む）。

## 再現（読み取り監査）

```powershell
# 呼び出し元の所在（変更を伴う切替は本レビューでは行わない）
rg -n "maintenance_supervisor|prune_merged_pr_branches|ServerGui|run-windows-gui" --glob '!docs/2[0-9]*'
# branch-prune が drop-in である確認
rg -n -- "--apply|GITHUB_TOKEN|GITHUB_REPOSITORY|dry-run" apps/branch-prune/src/main.rs
```
