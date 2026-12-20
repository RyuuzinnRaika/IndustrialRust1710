# 72. IRW5 — オプトイン generator 身元契約と位相計画（IRW5-a・2026-12-20）

基準: `origin/main @ c126ebfb`（docs/71 Track C4x-4 完了）。docs/67 §2 の
**「full vanilla terrain chain はマルチ PR 規模のまま（opt-in `--generator`
の設計のみ残務、IRW4 ビット互換不変）」**という明示残務の第一段。本 PR は
**IRW5-a = 身元（identity）契約のみ**で、地形生成は一切変更しない（IRW1–IRW4
の全バイト互換を維持）。

## 1. 背景: 検証済みだが未配線の 2 基盤

- `worldgen.rs`（IRW4）は冒頭で「**Mojang の 1.7.10 地形アルゴリズムでも
  ビット_clone_でもない」と明言**している。この免責は製品の正直性の核。
- **A01 `worldgen::genlayer`**: 実 jar バイトコードから機械照合済みの 1.7.10
  DEFAULT ワールド GenLayer 全チェーン（Island … RiverMix、salt・グラフ順序・
  シード再帰まで再現、`chain.rs`）。golden 250 KB + rule probe 2.6 MB で検証。
  現状 `#[allow(dead_code)]`（意図的分離・docs/64 keep 判断）。
- **A02 `worldgen::noise`**: jar の awk/awj/awl/awo をビット一致で移植
  （Notch octaves・simplex・JVM 演算順・わな（floor の 0.0 挙動、ySize==1
  経路、16_777_216 モジュロ、8 引数 2D 経路の y origin 10）まで再現）。
  golden は raw IEEE-754 ビット一致。同じく未配線。
- 未配線の理由: 既存 IRW1–IRW4 ワールドの未編集チャンクは**再起動ごとに
  同じ地形で再生成されなければならない**。基盤を IRW4 に繋いだ瞬間にSaved
  ワールドの地形が変わる＝許されない。よって新 generator は**オプトインで
  新ワールドにだけ**効き、身元がファイルに刻まれるまで起動毎の CLI 語彙に
  すぎない——その語彙と発動条件を固定するのが本 PR。

## 2. IRW5-a（本 PR）: `--generator` 文法と起動ゲート

新規 `generator.rs`（Rust）:

| 入力 | 解釈 | 起動 |
| --- | --- | --- |
| 未指定 | `Irw4`（全保存ワールドの身元） | OK（現状と同一挙動） |
| `irw4` | `Irw4` の明示宣言 | OK |
| `vanilla` | IRW5 位相 b/c の地形チェーンの**予約名** | **拒否**（下記） |
| その他（`irw5`・大文字・`flat`・空欄…） | 文法違反 | 起動前 `invalid --generator (irw4 or vanilla)` |

- 文法は完全一致・別名なし・大文字小文字の緩みなし。**誤字が既定へ
  黙って落ちない**こと（envelope の unknown `k` 拒否と同じ哲学）。
- `vanilla` の拒否は `ErrorKind::Unsupported`、メッセージに docs/72 への参照
  と「**IRW4 地形へラベルを貼り替えるくらいなら起動しない**」の理由を持つ。
  本ビルドで `vanilla` を通すと IRW4 地形を vanilla 地形と偽って配信する
  ことになる——快照系でエンベロープなし複合を全面的に拒否してきた契約の
  延長として fail-closed。
- **ゲート位置**: パス検証直後・シード型検証の後、オフラインモード
  （export/import/inspect/backup）・セッションロック・ワールド作成・ソケット
  より前。`--generator vanilla --export-anvil …` も拒否（身元の嘘で読み取り
  経路を動かさない）。既存の read-only モード（`--verify-world`・
  `--check-config` 等）は引数の直列検証により本フラグとの併用が最初から
  成立せず、黙って無視される経路は存在しない。
- `--help` に `[--generator irw4|vanilla]` を明記。

**変更不変条件（本 PR）**: IRW1–IRW4 ファイルのバイト列・保存ファイル集合・
read-only モード・デフォルト起動経路すべて不変。新規永続ファイルなし。

テスト: `generator.rs` 単体 2（文法マトリクス 17 語 + 往復、`vanilla` 拒否の
kind/メッセージ固定）、e2e 2（`irw5a_generator_identity_fail_closed.rs`:
予約身元が**ワールドも任意のファイルも作らず**に拒否されること／未登録名の
拒否と help の文法記載）。

## 3. IRW5-b（将来）: 身元の実バインドと biome グリッド

- 新規ワールド作成時にだけサイドカー `generator.json`（IRW の `.mobs.json`
  と同階層・同一作成規律）へ `{"v":1,"generator":"irw4"|"vanilla"}` を
  **create-only** で書く。**不在＝irw4**（既存ワールドのディレクトリは
  永久に触れない）。既存ファイルと CLI 要求の不一致は起動拒否（再バインド
  禁止）。偽造（unknown `v`・unknown generator・不正 JSON）は起動拒否。
- `vanilla` 身元のワールドは chunk biome 配列を A01 `chain.rs` の jar 検証済み
  グリッドから生成（Amidst 互換の biome 列が初めて意味を持つ）。地形形状・
  surface・cave が追いつくまでの中間身元は作らない（franken-world 禁止）。
- Anvil import が作るワールドは irw4 のまま（import 契約は生成器を跨がない）。

## 4. IRW5-c（将来）: 地形チェーン本体

- jar の地形プロバイダ（javap 済み・oracle 保存済み）の port と golden 化:
  A02 noise からの高さ場、sea level 63、surface band、3D cave carve。
  **golden 一致を確認できるまで bit-identical を名乗らない**（IRW4 の免責と
  同水準の正直性を各 phase に課す）。
- decorator（鉱脈・樹木・構造物）は独立判断。IRW4 の feature 表を継ぐか
  vanilla 分布へ寄せるかは docs/72 追補で決める。
- Nether/End の terrain は対象外（現行次元契約の不変を維持）。

## 5. 正直性の境界（本 PR でやらないこと）

- `vanilla` ワールドはこのビルドでは**作成も起動もできない**（予約のみ）。
- ワールドへの身元書き込みは行わない（§3 の実装まで不在＝irw4 据え置き）。
- server.properties への `generator=` プロパティ追加は行わない（CLI 語彙が
  発明される段で同時に設計する。`level-type` は従来どおり無視）。
- 実機（#573）: NOT_RUN。

## 6. 品質ゲート（ローカル。Actions Rust CI は方針上未実行）

コミット確定ツリー `92e321c5`（`origin/main @ c126ebfb` の直上）で全ゲートを実測:

| ゲート | 結果 |
| --- | --- |
| `cargo fmt --all -- --check` | PASS (exit 0) |
| `cargo clippy --workspace --all-targets -- -D warnings` | PASS (exit 0) |
| `cargo test --workspace --all-targets` | **95 suites 全通過・1715 passed / 0 failed / 1 ignored (EXIT=0)** |
| `cargo build --release -p vanilla-server -p legacy-status-server` | PASS (exit 0・泄漏プロセス 0) |
| `python -m unittest tools.test_language_policy` | OK (exit 0) |
| 実機 (#573) | **NOT_RUN** |

件数は docs/71 基準 1711 + 本 PR 新規 4（generator 単体 2・e2e 2）= 1715、
suites は e2e ファイル増で 94→95 と整合。
