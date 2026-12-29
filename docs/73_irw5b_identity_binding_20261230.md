# 73. IRW5-b — 生成器の身元の保存と biome グリッド（2026-12-30）

基準: `origin/main @ 16a198f3`（docs/72 の IRW5-a）。docs/72 §3 の実装。

## 1. 身元サイドカー

- 場所: `<world>.generator.json`（`.mobs.json` と同じ階層）。
- 内容: `{"v":1,"generator":"irw4"}`。
- **このプロセスが新しく作ったワールドにだけ** create-only で書く
  （単一ワールド、`--dimension-root` の 3 次元、`--import-anvil`）。
- サイドカーの無い既存ワールドは irw4 として扱い、ファイルを作らない。
- 起動拒否: 未知の `v`・生成器名・余分なフィールド、壊れた JSON、4 KiB 超、
  通常ファイルでないもの、`--generator` との不一致、`vanilla` の束縛。
  既存ファイルは書き換えない。
- `--verify-world` も同じ厳格さで検査する。

## 2. biome グリッド

`worldgen::genlayer::chunk_biome_grid(seed, chunk_x, chunk_z)` は jar 検証済みの
fine layer から 256 バイト（`z*16+x`）を返す純関数。期待値は
`goldens_1710.txt` の VOR 行。**チャンク生成には未配線**で、
`--generator vanilla` は引き続き起動を拒否する。

## 3. 品質ゲート（ローカル。Actions Rust CI は方針により未実行）

| ゲート | 結果 |
| --- | --- |
| `cargo fmt --all -- --check` | PASS |
| `cargo clippy --workspace --all-targets -- -D warnings` | PASS |
| `cargo test --workspace --all-targets --no-fail-fast` | 96 suites、1729 passed / **1 failed** / 1 ignored |
| `cargo test -p vanilla-server --test protocol5_issues_425_434_tcp` を単独で 3 回 | 3 回とも 14/14 PASS |
| `python tools/test_language_policy.py` | OK |
| release build | **NOT_RUN** |
| 実機（#573） | **NOT_RUN** |

失敗した 1 件は `next198_status_after_response_counts_invalid_frames_but_not_idle`
（`excess_varint: graceful stop failed: exit code: 1`）。単独の再実行では
再現せず、不安定テストと推測するが、原因は未調査。
