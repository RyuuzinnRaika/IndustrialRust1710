# 68. Track C4x-2 — Anvil `Entities` 往復: 車両 `Boat`/`MinecartRideable`/`MinecartChest` (2026-12-19)

基準: `origin/main @ 8739b3fe` (docs/66 Track C4x-1 hanging 往復 `e12421ec`
から weather/lightning 系 5 コミットを経た最新へリベース済み。上流変更は
本 PR の 5 ファイルと重ならない)。docs/66 §5 の「後続 C4x」の次の作業単位で、
docs/63 §5 の C4x 完遂へ向けた第三段。
`IRW1` エンベロープ方式（docs/63/66）をそのまま拡張するためフォーマットは
前方互換（未知 `k`・未知 `v` の拒否は不変）。

## 1. 適用範囲（ゲート）

- **自サーバーのスナップショット往復のみ**: `.irw` (+ `.boats.json` /
  `.minecarts.json`) → `--export-anvil` の `.mca` → `--import-anvil` で
  再取込。level identity ゲートに加えてエンティティごとの §3 検証を二重に課す。
  バニラワールドの `Entities` は従来どおり全件拒否（エンベロープなしの
  `Boat`/`MinecartRideable`/`MinecartChest` を含むチャンクは `decode_chunk`
  全体が失敗）。
- `.irw` バイナリ形式・既定の本番保存形式・FS16/FS08 は無変更。
- 対象は **`.boats.json` のボートと `.minecarts.json` のトロッコ**
  （rideable 328・chest 342。**chest カートの 27 スロット中身も往復対象**）。
  furnace/hopper/TNT 中身カートはストア自体が非対象のため対象外。Mob/矢/
  XPオーブ/スロー物/PrimedTNT は後続 C4x（未知 `k` 拒否により将来も前互換）。

## 2. エンコーディング（書出）

`export_with_storage`（`--export-anvil` の実経路）がソースワールドの
`.boats.json` / `.minecarts.json` を `Boats::load` / `Minecarts::load`（欠 file
は空ストア）で読み、`rows()`（保存経路と同一の `stored_snapshot` 検証を再走）
で取り出した各行を vanilla 1.7.10 の `Entities` 複合へ投影する
（`snapshot_entities::encode_boat` / `encode_minecart`）:

| キー | Boat | Minecart |
| --- | --- | --- |
| `id` | `"Boat"` | `"MinecartRideable"` / `"MinecartChest"`（`chest` フラグと必須一致） |
| `Pos` | 保存 float 位置 `[x,y,z]` そのまま | 同左（線路上の復元位置） |
| `Motion` | `[velocity[0], 0, velocity[1]]`（保存 x/z 漂流） | 進行軸上の速度 `[speed*direction,0,0]`（E-W）/ `[0,0,speed*direction]`（N-S） |
| `Rotation` | `[heading, 0]`（保存 yaw） | `[0,0]`（カートは heading を持たない） |
| `IRW1` | `{"v":1,"k":"boat","b":<StoredBoat JSON そのまま>}` | `{"v":1,"k":"cart","c":<StoredCart JSON そのまま>}` |

- `b`/`c` はそれぞれ `.boats.json` / `.minecarts.json` 行そのものの serde
  表現。chest カートの 27 スロット（`contents`）は**エンベロープ内のみ**で
  運ばれる — vanilla 投影へ `Items` は書かない（docs/63 のドロップ・docs/66
  の額縁と同じ文書化済みの投影選択。`tag` NBT もエンベロープ経由で、取込時に
  再 intern）。
- **必要列の追加は無し**: 車両は単胞で、支持ブロック（船底下の水胞・カート
  直下のレール胞）は常にエンティティ自身のチャンク列内にある。hanging の
  `required_columns` に相当する拡張は不要（§3 の取込時検証はこの同一胞を見る）。
- 4096 バイト上限（`MAX_ENVELOPE_BYTES`）は書出時も適用: chest カート 1 台で
  27 スロット分の JSON でも 〜400 B 程度で余裕があるが、上限超過のコンテナを
  持つワールドは書出段階で fail-closed（ドロップ/吊り下げと同一規則）。

## 3. 復号と検証（取込）— 全項目 fail-closed

`decode_chunk` のエンティティ処理は既存の `decode_entity` ディスパッチへ
`"boat"` / `"cart"` を追加（共有 envelope 読取: 複合形状 → `IRW1` String →
4096 バイト上限 → JSON probe → `v == 1` 必須 → `k` で仕分け。未知 `k`・未知
`v` は丸ごと拒否）。

`decode_boat` / `decode_minecart`（双方とも `decode_drop`/`decode_hanging` と
同一の fail-closed 構造）:

1. 型付きペイロード `{"v":1,"k":"boat","b":...}` / `{"v":1,"k":"cart","c":...}`
   （`deny_unknown_fields`）
2. **ストア自身の行契約と同一関数**で検証（WIP で統合済みの `StoredBoat::valid`
   / `StoredCart::valid` に収束）:
   - ボート: id >= 1_400_000、`position.is_valid()`、|velocity| <= 0.35・有限、
     heading 有限かつ 0..360
   - カート: id >= 1_500_000、位置同上、|speed| <= 0.4・有限、direction ∈
     {-1,1}、`contents.len() == chest*27`（rideable は 0 — **スロット密輸拒否**）、
     全スタック `is_valid()`（1.7.10 の id/count/damage 境界）
3. 位置胞が**格納チャンク列内**でなければ拒否
4. vanilla 投影との相互検証: クラスラベル（chest フラグと一致必須 — 入替は
   拒否）、`Pos` 3 Double が保存位置と ±0.05 以内、`Motion` が §2 の投影値と
   ±0.05 以内（型違い = Int 等は拒否）、`Rotation` が heading / `[0,0]` と一致
5. チャンク横断で id 重複 → 拒否。合計がストア上限（`Boats` LIMIT 64・
   `Minecarts` MAX_CARTS 64）超 → 拒否（ドロップ 512・吊り下げ 256 とは別枠）
6. 公開段: `Boats::from_snapshot` / `Minecarts::from_snapshot`（id 保存・
   `next` を最大 id+1 へ送り、ストア自身の `stored_snapshot` 検証を再走 — rider
   は `load` と同様に復活させない）→ **支持ブロック参照検証**: 全ボート行は
   `Boats::floats_on_water`、全カート行は `Minecarts::rests_on_rail` を、この
   import が書き終えたブロック状態に対して再確認。水・レールのない位置への
   復元は "orphaned boat" / "orphaned minecart" でサイドカーを残さず拒否
   （hanging の `verify_world_references` と同じ公開時ゲート）
7. `write_sidecar` の既存規則（既存ファイルはバイト一致の再試行のみ許容）が
   そのまま効く。車両なしの取込出力は従来とバイト同一。

from_snapshot の `next` は `max(id) - FIRST + 1` で、後続のライブ配置
（`place`）は必ず取込 id の上を取り、取り込まれた行が黙って上書きされる経路は
存在しない（docs/66 と同一契約。衝突時は `place` が割り当てない）。

## 4. 既存 C4b/C4x-1/C4a との共通設計

- 書き出し側はライブストア読み取りのみ（`.irw` 読替なし・無副作用）。
- 取込側は「公開前全検証 → Restored 集約（`Restored.boats` /
  `Restored.carts` 追加）→ 公開」の 3 段構造に相乗り。
- エンベロープ probe 共有で、ドロップ/吊り下げ/車両/将来の Mob が同一の
  「未知は拒否」境界を共有。

## 5. 明示的な非対象（後続 C4x）

- Mob (`mobs.json`)、矢、XP オーブ、スロー物、PrimedTNT: 書出も取込も
  現段階では無し（§1 と同じ）。
- カート/ボートの**乗馬状態**（rider）: 元来セッションローカルで保存されず、
  往復でも復活しない（`load` と同一の契約）。
- furnace/hopper/TNT カート: ストア自体が未実装（`minecarts.rs` §冒頭）。

## 6. テスト

- `snapshot_entities` 単位（新規 4):
  - `vehicle_envelopes_roundtrip_exactly`: サイドカー JSON 契約そのものから
    作った漂航ボート・E-W 走行カート・2 スタック入り chest カートを完全
    ラウンドトリップ（ディスパッチ経由含む・`PartialEq` 完全一致）。
  - `vanilla_vehicles_without_the_envelope_are_refused`: vanilla 形 `Boat` /
    `MinecartRideable` / `MinecartChest`（エンベローブなし）を単体・
    ディスパッチ双方で拒否。
  - `forged_vehicle_projections_fail_closed`: クラスラベル入替、`Pos` 64/9000
    ブロック乖離、`Motion` 消去・型違い（Int）、`Rotation` 乖離、チャンク列外、
    オーバーサイズ・ペイロード。
  - `forged_vehicle_envelope_payloads_fail_closed`: id 下限割れ（ボート範囲へ
    落ちるカート id 含む）、velocity 0.9・speed 99・heading 400、direction 3、
    rideable へのスロット密輸、chest の空 `contents`、count 0、`v=2`・`k` 跨ぎ
    （decode 単体・ディスパッチ双方）。
- `vehicles` / `minecarts` 単位（各 1 追加): `from_snapshot` の id 保存 +
  `next` 衝突防止（次 `place` が FIRST_ID+2 を取る）+ 重複行拒否 + 契約逸脱行
  （velocity 上限超 / rideable の中身密輸）拒否 + 空スナップショット + chest
  中身の完全一致。
- `vehicles_roundtrip_through_snapshot_entities` (anvil_import): レール 8 胞 +
  水路 3 胞の実 `place` 行（chest 中身 2 スタック込み）→
  `export_with_storage` → `import` → 再ロード `.boats.json` /
  `.minecarts.json` が **id・中身込みでバイト一致**。
- `vehicles_without_their_supporting_blocks_refuse_publish` (anvil_import):
  レール/水のないワールドへの公開は "orphaned minecart" / "orphaned boat" で
  拒否、サイドカー残さず。
- `foreign_vanilla_entities_stay_fail_closed_in_decode` 拡張: vanilla 形
  `Boat` / `MinecartChest`（エンベローブなし）を含むチャンク decode 全体が拒否。
- 既存の C4b/C4x-1/C4a/タイル往復テストは不変で緑。

## 7. 品質ゲート（ローカル。Actions Rust CI は方針上未実行）

リベース後ツリー `df1c9d93`（`origin/main @ 8739b3fe` の直上）で全ゲートを実測:

| ゲート | 結果 |
| --- | --- |
| `cargo fmt --all -- --check` | PASS (exit 0) |
| `cargo clippy --workspace --all-targets -- -D warnings` | PASS (exit 0) |
| `cargo test --workspace --all-targets` | **94 suites 全通過・1682 passed / 0 failed / 1 ignored (EXIT=0)** |
| `cargo build --release -p vanilla-server -p legacy-status-server` | PASS (exit 0・泄漏プロセス 0) |
| `python -m unittest tools.test_language_policy` | OK (exit 0) |
| 実機 (#573) | **NOT_RUN** |

リベース前の初回フル実行で `world::tests::e46_multi_block_flush_crosses_chunks_and_region_boundaries_atomically`
が Windows の一時的ファイルロック (PermissionDenied) で 1 件失敗 — 本 PR は
`world.rs`・e46 ステージング経路を一切変更せず、単体 3 連続再実行緑 + フル
再実行緑で既知フレーク（docs/62 §7 前例）と確認済み。リベース後最終ツリー
では 94/94 suites を単一実行で全通過 (0 failed) している。
