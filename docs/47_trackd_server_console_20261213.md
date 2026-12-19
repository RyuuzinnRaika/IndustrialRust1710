# 47 — Track D: 運用系 #635 移行 — Rust 管理コンソール `apps/server-console`（2026-12-13）

## 目的と範囲

issue #635（移行済み debt）のうち、**`tools/ServerGui.cs`（C# WinForms 管理
GUI）の Rust 置き換え**を実施した。`maintenance_supervisor.py` →
`apps/maintenance-supervisor`、`prune_merged_pr_branches.py` →
`apps/branch-prune` は既に移行済み（`407009ec` / `35e42606`）で、本トラックの
残ギャップは GUI のみだった。

- 新アプリ: `apps/server-console`（単一バイナリ、クロスプラットフォーム）。
  提示層は crossterm のターミナル UI（TTY 時）と、非 TTY 時に自動切替する
  `--headless` パイプモード。依存は **crossterm =0.28.1 と ctrlc =3.5 のみ**。
  プロセス計測は sysinfo 等を使わず kernel32 FFI / `/proc` の手書き実装。
- **旧実装は保持**（管理者指示により issue の「移行後の旧ファイル削除」手順は
  保留）。`run-windows.ps1` / `run-windows-gui.ps1` / `windows-gui.yml` は
  **無変更**。windows-gui ワークフローの trigger paths は指定ファイル列挙の
  ため、本追加（`run-console.ps1` ほか）では発火しない。
- 追加する起動ラッパーは `run-console.ps1` のみ（最小の build+launch+exit code
  伝搬。Minecraft 規則・世界操作・常駐監視は持たない）。

## C# 動作契約 → Rust 対応（`tools/ServerGui.cs` との1対1）

| C# 契約 | Rust 実装 | 固定テスト |
|---------|-----------|-----------|
| pending キュー 5000 行上限・先頭破棄 | `Session.lines` / `queue_line` の `MAX_LOG_LINES = 5000` | `session_tracks_players_and_bounded_log` |
| `^joined: ([A-Za-z0-9_]{1,16}) \(` | `parse_join`（正規表現なし、受理集合同一） | `join_and_left_follow_the_csharp_regex_shape` |
| `^left: ([A-Za-z0-9_]{1,16})\s*$` | `parse_left` | 同上 |
| online = OrdinalIgnoreCase HashSet + OrdinalIgnoreCase ソート | `Players`（小文字キー集合＋初出スペル表示・小文字順） | `players_are_deduplicated_case_insensitively_and_sorted` |
| `category=keepalive_timeout` (大文字小文字無視) → 状態メッセージ | `is_keepalive_timeout` → 同一文言 | `keepalive_status_is_case_insensitive` |
| `NormalizeCommand`: trim + 先頭スラッシュ補完（` list `→`/list`、`   `→``） | `normalize_command`（windows-gui.yml スモークケース準拠） | `normalize_matches_the_winforms_smoke_cases` |
| 入力 `/stop` は stdin 前に停止ボタン経路へ横取り | `submit` → `is_stop_command`（大文字小文字無視）→ `request_stop` | `stop_detection_is_case_insensitive` |
| RequestStop 一度のみ / stopping 後は他コマンド送信しない / exit 後不可 | `Session::request_stop` の FSM（`stopping`/`exit_code` ゲート） | `graceful_stop_is_requested_once_and_never_after_exit` |
| 「Server process exited (code N).」+ 状態 + 終了コード伝搬 | `observe_exit` → main の `process::exit(code)` | 同上＋実機スモーク exit 7 |
| CPU% = `TotalProcessorTime` 増分 / wall / コア数 | `cpu_percent`（Windows: `GetProcessTimes`、Linux: utime+stime） | `cpu_percentage_is_per_core_and_never_negative` |
| Memory = `WorkingSet64` | Windows: `K32GetProcessMemoryInfo` / Linux: statm RSS | TUI 表示 |
| 「Memory: waiting for server」「Avg tick: not available」 | 同一ラベル（スレッド数表示を追加） | — |
| 「ERROR: Could not start server: …」「ERROR: Cannot send command: …」 | 同一文言 | — |
| PowerShell 5.1 用の手書き QuoteArgument | 不要（子プロセス引数は Vec のまま `Command::args`） | `args_require_the_server_and_forward_the_rest` |

追加機能（C# に無いが運用上安全側に拡張）: `--headless`（CI・パイプ向け）、
PageUp/PageDown/End スクロール、Ctrl+C = 窓閉じ相当の graceful stop 要求のみ
（強制 kill はどの経路でも行わない）、stop 進行中の Ctrl+Q のみ離脱可、
Linux 対応。

## プラットフォーム計測

- **Windows**: kernel32 FFI（`OpenProcess(QUERY_LIMITED_INFORMATION)` /
  `GetProcessTimes` / `K32GetProcessMemoryInfo` / `CreateToolhelp32Snapshot`+
  `Thread32First/Next`）。全ハンドル全経路 close。
- **Linux**: `/proc/<pid>/stat`（comm の括弧を `rsplit_once(')')` で処理）と
  `/proc/<pid>/statm`。USER_HZ=100 前提（サポート対象の一般ビルド）。
- クロス検証: `cargo check` / `cargo clippy --all-targets -D warnings` を
  `x86_64-unknown-linux-musl` で **PASS**（リンカ不要の check 系のみ。
  Linux 実機での実行検証は未実施）。

## 既知の簡略化・逸脱（意図的）

1. 各行のタイムスタンプは C# の壁時計ではなく**サーバ起動からの経過時間**
   `[h:mm:ss]`（日時依存クレートを追加しない方針）。装飾的差異とみなす。
2. ~~C# のワーキングセット・スパークライン（160 サンプルのグラフ）は未実装~~
   → **2026-12-19 実装済み**（下記「スパークライン追補」）。
3. TUI は WinForms ではなく文字 UI。見出し・ペイン分割・状態欄は対応配置。
4. 「Avg tick: not available」は C# 同様、サーバが平均ティックを出力しない
   ためプレースホルダのまま。

## ゲート結果（2026-12-13）

| ゲート | 結果 |
|--------|------|
| `cargo test -p server-console` | **PASS** (13 passed / 0 failed) |
| `cargo fmt --all -- --check` | **PASS** |
| `cargo clippy --workspace --all-targets -- -D warnings` | **PASS** |
| `cargo clippy -p server-console --target x86_64-unknown-linux-musl --all-targets -- -D warnings` | **PASS** |
| `cargo test --workspace --all-targets --no-fail-fast` | **PASS** (全スイート ok / 0 failed。vanilla-server bin 1331 passed・1 ignored、protocol5_e2e 65 passed、server-console 13 passed。既知の並列 flake は今回の実行では未発生) |
| `cargo build --release -p vanilla-server -p legacy-status-server -p server-console` | **PASS** (2 分 53 秒。`target\release\vanilla-server.exe` が検証中別プロセスにロックされていたため一時 target-dir `ir-target-trackd` で実施。生成物: vanilla-server 7.7MB / server-console 0.5MB / legacy-status-server 0.2MB) |
| ヘッドレス実機スモーク（子プロセス起動→join/left 解析→exit code 7 伝搬） | **PASS** |
| ヘッドレス実機スモーク（stdin 転送 `list`→`/list`、`/STOP` 横取り、stop 後は転送せず、終了コード 0） | **PASS** |
| TUI 実機表示（Windows コンソール） | **NOT_RUN**（ユーザー実機確認待ち） |
| 実クライアント (#573) 接続下の運用 | **NOT_RUN** |

GitHub Actions Rust CI はリポジトリ方針により**実行しない**。

## 再現手順

```powershell
cargo test -p server-console
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
rustup target add x86_64-unknown-linux-musl   # 初回のみ
cargo clippy -p server-console --target x86_64-unknown-linux-musl --all-targets -- -D warnings
# ヘッドレススモーク（リポジトリ外の一時 child で可）:
("list","/STOP") | .\target\debug\server-console.exe --server powershell.exe --headless -- -NoProfile -NonInteractive -Command 'while($true){$l=[Console]::In.ReadLine(); if($null -eq $l){exit 3}; Write-Output (''GOT ''+$l); if($l -ieq ''/stop''){exit 0}}'
```

## 運用上の注意（2026-12-13 時点）

- 検証中に**ライブ 25565 サーバ（旧 PID 46700）が停止している**のを確認。
  再起動は運用判断のため実施していない（本トラックでは触れていない）。
- `target\release\vanilla-server.exe` が検証中一時的にロックされたため、
  release ビルドは一時 target-dir 併用を許可する（別セッションのソーク名残）。

## 残作業（Track D 次単位）

1. Windows 実機での TUI 表示・Ctrl+C/Ctrl+Q・Graceful stop の目視確認
   （NOT_RUN の解消。ユーザー再接続待ち）。
2. `run-windows.ps1` の GUI 経路を Rust コンソールへ切り替える判断
   （windows-gui.yml の扱いを含む。本トラックでは意図的に未着手）。
3. 旧実装（`ServerGui.cs` / `maintenance_supervisor.py` /
   `prune_merged_pr_branches.py`）の削除は管理者承認があるまで保留。
4. #573 実クライアント受け入れと併せて、コンソール経由の join/left 表示を実環境で確認。

## スパークライン追補（2026-12-19）

C# GUI のワーキングセット・スパークライン（160 サンプル）をテキスト版で
実装。簡略化リスト §2 は解消済み。

- `Sparkline`: 160 サンプルのリングバッファ。sampler スレッドが毎秒の
  working-set サンプルを push（Windows/Linux 共通、サンプラ自体は既存）。
- 描画は 8 水準 Unicode ブロック `▁▂▃▄▅▆▇█`。ウィンドウ内の自最小〜最大で
  スケール（平坦時は基準線 `▁`）。左ペイン幅に収まらない場合は**直近の
  履歴**を見せる（`render(width)` が末尾幅分を返す）。
- ヘッダの `Memory: N MiB` 直下に 1 行追加。サンプル 0 件では行自体を出さない。
- テスト 4 件追加（リング上限 160・スケーリング・幅クランプで直近保持・
  フレーム描画にブロックが現れる）。`server-console` 17 passed。

### ゲート（この追補のみ。2026-12-13 の表は不変）

| ゲート | 結果 |
| --- | --- |
| `cargo fmt --all -- --check` | PASS |
| `cargo clippy --workspace --all-targets -- -D warnings` | PASS |
| `cargo clippy -p server-console --target x86_64-unknown-linux-musl --all-targets -- -D warnings` | PASS |
| `cargo test -p server-console` | **PASS** (17 passed / 0 failed) |
| `cargo test --workspace --all-targets` | **PASS** (94 suites・1671 passed・0 failed・exit 0) |
| TUI 実機表示 | **NOT_RUN**（§残作業 1 と同一ゲート） |
