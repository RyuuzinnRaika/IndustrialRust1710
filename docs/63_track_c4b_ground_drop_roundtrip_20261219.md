# 63. Track C4b — Anvil `Entities` 往復 第一段階: グラウンドドロップ (2026-12-19)

基準: `origin/main @ df86ce6b` (C4a / docs/61 の直後)。docs/59 §3 の Track C
契約（消費者のいない保存をしない・取込時は対応ストアへマージ・バニラワールド
直接取込は fail-closed 維持）の `Entities` 側の最初の作業単位。Mob・乗物・
吊り下げ系は後続の C4x（本 docs の §5）。

## 1. 適用範囲（ゲート）

- **自サーバーのスナップショット往復のみ**: `.irw` (+ `.drops.json`) →
  `--export-anvil` の `.mca` → `--import-anvil` で再取込。取込は level
  identity ゲート（`"IndustrialRust1710 Export"`）を通るスナップショットのみ
  受理するが、**それだけでは足りない**ため、エンティティごとに §3 の
  エンベロープ検証を二重に課す。バニラワールドの `Entities` は従来どおり
  全件拒否。
- `.irw` バイナリ形式は無変更。既定の本番保存形式・FS16・FS08 には触れない。
- 対象は **`.drops.json` のグラウンドドロップのみ**（`GroundItems` ストア）。
  Mob/矢/XPオーブ/乗物/額縁・絵はエクスポート対象外（従来どおり書出なし）、
  取込側はエンベロープのない全エンティティを拒否し続ける。

## 2. エンコーディング（書出）

`export_with_storage`（`--export-anvil` の実経路）がソースワールドの
`.drops.json` を読み、各 `GroundItem` を vanilla 1.7.10 の `Entities` 複合へ
投影する（`snapshot_entities::encode_drop`）:

| キー | 値 |
| --- | --- |
| `id` | `"Item"`（vanilla dropped-item） |
| `Pos` | 固定点 /32 座標を Double 3 つ（ストアの `position` と厳密一致） |
| `Motion` | `[0,0,0]`（ストアは速度を持たせない設計。再ロードも静止） |
| `Rotation` | `[0,0]` |
| `Item` | `{id: Short, Count: Byte, Damage: Short}`（`GroundItem.stack`） |
| `IRW1` | **エンジン状態の JSON エンベロープ**（下記） |

`IRW1` は vanilla に存在しないキー名で、値は
`{"v":1,"k":"drop","g":<GroundItem JSON そのまま>}`。`g` は `.drops.json`
行そのものの serde 表現（id / position / stack。アイテム NBT ハンドルは
バイト列として埋め込まれ、取込時に再 intern — サイドカーのクラッシュ跨ぎと
同一経路）。よって往復が永続化形式から逸脱する経路が存在しない。

ドロップの所在チャンクは `Entities` の入るチャンク列と必ず一致。ドロップが
ビュー距離外にあってもそのチャンク列はエクスポート対象に追加される
（`chunks.extend(entities.keys())`、タイルの既存挙動と同型）。

## 3. 復号と検証（取込）— 全項目 fail-closed

`decode_chunk` の従来全面拒否（「entities cannot be imported yet」）は
`decode_drop` の検証付き復号に置換された。1 エントリごとに:

1. `IRW1` String キーが存在しない → **拒否**（バニラワールド吸收は不可）
2. エンベロープが 4096 バイト超 → パース前に拒否
3. JSON が `deny_unknown_fields` 形式に不合致 → 拒否
4. `v != 1` または `k != "drop"` → 拒否（将来フォーマットを半分読みしない）
5. `g.id <= 1_000_000_000` または `stack.is_valid()` 不成立 → 拒否
   （ストア自身の `GroundItem::valid` と同一契約）
6. 位置がワールド境界外 / **格納チャンク列外** → 拒否
7. vanilla 投影との相互検証: `id == "Item"`、`Pos` の 3 Double が
   `g.position` と ±0.05 以内、`Item` スロットの id/Count/Damage が
   `g.stack` と一致 → いずれか乖離なら拒否（表示と実体が食い違う
   スナップショットを作らせない）
8. チャンク横断で id 重複 → 拒否。合計が `GroundItems` の MAX_DROPS (512)
   超 → 拒否

成功分は `Restored.drops` に集約され、公開段で `GroundItems::from_snapshot`
（ストア自身の `validate()` を再走、`next_id` = 最大 id で次回ドロップと
衝突しない）経由でネイティブ `.drops.json` として公開される。既存の
`write_sidecar` 規則（既存ファイルはバイト一致の再試行のみ許容）がそのまま
効く。空なら何も書かないため、ドロップなしの取込出力は従来とバイト同一。

## 4. C4a との共通設計

- 書き出し側はライブストア読み取りのみ（`.irw` 読替なし・無副作用）。
- 取込側は「公開前全検証 → Restored 集約 → 公開」の既存 3 段構造に相乗り。
- 台帳 (C4a) と異なり残り時間状態は無いため、タイマー系サイドカーとの干渉なし。

## 5. 明示的な非対象（後続 C4x）

- Mob (`mobs.json`)、矢、XP オーブ、ボート/トロッコ、絵/額縁、スロー物:
  書出も取込も現段階では無し。Mob は 50 前後のフィールド×種別で、素の
  vanilla NBT 投影は失われる AI 状態を隠すため、同じ `IRW1` エンベロープ
  方式で種別に段階導入する（`k` 値で拡張、未知 `k` は拒否なので前互換）。
- プレイヤー/ペット所有権/チェストトロッコの中身: 対象外。

## 6. テスト

- `snapshot_entities` 単位テスト: 完全ラウンドトリップ、バニラ形
  （エンベローブなし）拒否、偽造マトリクス（`v`/`k` 改ざん、count 0、
  クラスラベル `XPOrb` 化、`Pos` 乖離、`Item` スロット改ざん、チャンク列外、
  超過サイズ）。
- `ground_drops_roundtrips_through_snapshot_entities` (anvil_import):
  実 `put()` で作った 2 ドロップ → `export_with_storage` → `import` →
  再ロードした `.drops.json` が **id 込みで完全一致**。
- `foreign_vanilla_entities_stay_fail_closed_in_decode` (anvil_import):
  エンベロープなし `Item` を含むチャンク NBT の `decode_chunk` 全体が拒否、
  同一位置の本物エンベロープは復号される対比検証。
- 既存の C4a/X-3/タイル往復テストは不変で緑。

## 7. 品質ゲート（ローカル。Actions Rust CI は方針上未実行）

| ゲート | 結果 |
| --- | --- |
| `cargo fmt --all -- --check` | PASS (exit 0) |
| `cargo clippy --workspace --all-targets -- -D warnings` | PASS (exit 0) |
| `cargo test --workspace --all-targets` | **全通過** (EXIT=0、94 suites・1650 PASS・失敗 0) |
| `cargo build --release -p vanilla-server -p legacy-status-server` | PASS (exit 0・泄漏プロセス 0) |
| `tools/test_language_policy.py` | OK (2 tests) |
| 実機 (#573) | **NOT_RUN** |
