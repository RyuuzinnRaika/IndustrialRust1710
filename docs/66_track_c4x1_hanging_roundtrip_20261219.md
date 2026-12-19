# 66. Track C4x-1 — Anvil `Entities` 往復: 吊り下げ系 `Painting`/`ItemFrame` (2026-12-19)

基準: `origin/main @ ca921a40` (docs/64 final sweep の直後)。docs/63 §5 の
後続 C4x の最初の作業単位。docs/59 §3 の Track C 契約（消費者のいない保存を
しない・取込時は対応ストアへマージ・バニラワールド直接取込は fail-closed
維持）の `Entities` 側第二段。C4b（docs/63）の `IRW1` エンベロープ方式を
そのまま再利用するため、フォーマットは前方互換（未知 `k` は従来どおり拒否）。

## 1. 適用範囲（ゲート）

- **自サーバーのスナップショット往復のみ**: `.irw` (+ `.hanging.json`) →
  `--export-anvil` の `.mca` → `--import-anvil` で再取込。level identity
  ゲートに加えてエンティティごとの §3 検証を二重に課す。バニラワールドの
  `Entities` は従来どおり全件拒否（エンベロープなしの `Painting`/`ItemFrame`
  を含むチャンクは `decode_chunk` 全体が失敗）。
- `.irw` バイナリ形式・既定の本番保存形式・FS16/FS08 は無変更。
- 対象は **`.hanging.json` の吊り下げ系のみ**（`Hangings` ストア: 絵
  321・額縁 389）。Mob/矢/XPオーブ/ボート/トロッコ/PrimedTNT は対象外
  （後続 C4x。未知 `k` 拒否により将来も前互換）。

## 2. エンコーディング（書出）

`export_with_storage`（`--export-anvil` の実経路）がソースワールドの
`.hanging.json` を読み、各行を vanilla 1.7.10 の `Entities` 複合へ投影する
（`snapshot_entities::encode_hanging`）:

| キー | 値 |
| --- | --- |
| `id` | `"Painting"` / `"ItemFrame"`（`Hanging::kind` と必須一致） |
| `Pos` | エンジン anchor 胞（支-wall 前の空気胞）の中心 `[x+0.5, y+0.5, z+0.5]` |
| `Motion` | `[0,0,0]`（ストアは速度を持たせない設計） |
| `Rotation` | `[0,0]` |
| `Direction` | Int: vanilla hanging 方向（0 +Z / 1 -X / 2 -Z / 3 +X。`hanging::facing()` の既存写像と同一） |
| `Motive` | 絵のみ: タイトル（1.7.10 の 26 motif 表からのみ来る） |
| `Item` | 額縁のみ: `{id: Short, Count: Byte, Damage: Short}` または**空複合**（空枠。vanilla `EntityItemFrame` と同じく常時書出） |
| `ItemRotation` | 額縁のみ: Int 0..=7 |
| `IRW1` | **エンジン行の JSON エンベロープ**: `{"v":1,"k":"hang","h":<Hanging JSON そのまま>}` |

- `h` は `.hanging.json` 行そのものの serde 表現（id/at/face/kind）。額縁内
  アイテムの NBT ハンドルはバイト列として埋め込まれ、取込時に再 intern —
  C4b のドロップと同じ契約（表示用 `Item` スロットへ `tag` は書かない。
  外部リーダーは NBT 無しで見るが、本サーバーの復元はエンベロープが正）。
- ドロップ時と同様、`Pos` は表示情報で、復元の正はエンベロープ。ただし
  表示と実体が食い違うスナップショットを作らないよう §3 で相互検証する。
- **必要列の取込み**: 絵の footprint と支-wall は anchor と別チャンク列に
  跨がり得る（chunk 境界の壁など）。`Hangings::required_columns` が
  footprint 胞と wall 胞の全列を計算し、エンティティのいない列でも
  スナップショットへ追加する（空 `Entities` 付きで書出）。これがないと
  取込先ワールドが wall を持たず、§3 の参照検証が正当な往復まで拒否してしまう。

## 3. 復号と検証（取込）— 全項目 fail-closed

`decode_chunk` のエンティティ処理は `snapshot_entities::decode_entity` の
ディスパッチへ更新（共有 envelope 読取: 複合形状 → `IRW1` String → 4096
バイト上限 → JSON probe → `v == 1` 必須 → `k` で仕分け。未知 `k`・未知 `v`
は丸ごと拒否）。`k == "hang"` は `decode_hanging`:

1. 型付きペイロード `{"v":1,"k":"hang","h":...}`（`deny_unknown_fields`）
2. `h.valid()` — **ストア自身の行契約と同一関数**（`Hanging::valid` に統合:
   id >= 1_600_000_000、face ∈ {2,3,4,5}、ワールド境界内、額縁 rotation <= 7・
   count 1・`is_valid()`、絵 motif は 1.7.10 表の 26 種のみ）
3. anchor が**格納チャンク列内**でなければ拒否
4. vanilla 投影との相互検証: クラスラベル、`Pos` 3 Double が anchor+0.5 と
   ±0.05 以内、`Direction` == facing(face)、絵は `Motive` 一致（型不一致も
   拒否）、額縁は `ItemRotation` 一致 + `Item` 複合が空枠なら空・所持なら
   id/Count/Damage 一致（改ざん・型違いは拒否）
5. チャンク横断で id 重複 → 拒否。吊り下げ合計が `Hangings` の MAX_HANGING
   (256) 超 → 拒否（ドロップの MAX_DROPS 512 とは別枠で数える。docs/63 §3-8
   の「合計が MAX_DROPS 超」は、吊り下げがドロップ枠を食わないようストア別
   上限へ整理した）
6. 公開段: `Hangings::from_snapshot`（id 保存・`next` を最大 id+1 へ送り、
   ストア自身の `validate()` 再走）→ **`verify_world_references`**:
   footprint 全胞が空気・支-wall が実在・重複フットプリント無しを、この
   import が書き終えたブロック状態に対して検証。壁のない位置への絵/額縁は
   サイドカーを残さず拒否（ exporter は §2 の必要列取込みで常に通過させる）
7. `write_sidecar` の既存規則（既存ファイルはバイト一致の再試行のみ許容）が
   そのまま効く。吊り下げなしの取込出力は従来とバイト同一。

from_snapshot の `next` は `max(id) - FIRST + 1`（u16 超過なら u16::MAX に
クランプ — `stage_place` は u16::MAX で割当拒否するため、取り込んだ行が
後続のライブ配置で黙って上書きされる経路は存在しない）。

## 4. 既存 C4b/C4a との共通設計

- 書き出し側はライブストア読み取りのみ（`.irw` 読替なし・無副作用）。
- 取込側は「公開前全検証 → Restored 集約 → 公開」の 3 段構造に相乗り
  （`Restored.hangings` 追加）。
- エンベロープ probe の共有で、ドロップ/吊り下げ/将来の Mob が同一の
  「未知は拒否」境界を共有する。

## 5. 明示的な非対象（後続 C4x）

- Mob (`mobs.json`)、矢、XP オーブ、ボート/トロッコ、スロー物、PrimedTNT:
  書出も取込も現段階では無し（§1 と同じ）。
- プレイヤー/ペット所有権/チェストトロッコの中身: 対象外。

## 6. テスト

- `snapshot_entities` 単位: 絵 1 種 + 中身入り額縁の実 `stage_place` 行での
  完全ラウンドトリップ（ディスパッチ経由含む）、エンベローブなし vanilla
  `Painting` 拒否、偽造マトリクス（クラスラベル入替、`Direction` ±1、
  `Pos` 1 ブロック乖離、チャンク列外、`Motive` 置換/型違い、
  `ItemRotation` 変更、`Item` スロット改ざん/型違い、JSON ペイロード改ざん:
  id 下限割れ・face 7・rotation 9・motif "Backplant" — 1.8+ アート相当）。
- `hanging` 単位: `from_snapshot` の id 保存 + `next` 衝突防止 + 重複拒否、
  ストア契約の偽造行拒否（id/face/rotation/motif）、chunk 境界壁の
  `required_columns`（anchor 列 1・wall 列 0 の両方）。
- `hangings_roundtrip_through_snapshot_entities` (anvil_import): 実
  `stage_place` + `stage_frame_use` の絵・額縁 2 行 → `export_with_storage`
  → `import` → 再ロード `.hanging.json` が **id 込みでバイト一致**、かつ
  再ロードワールドで `verify_world_references` 緑。
- `hangings_without_their_supporting_blocks_refuse_publish` (anvil_import):
  壁のないワールドへの公開は "orphaned hanging" で拒否、サイドカー残さず。
- `foreign_vanilla_entities_stay_fail_closed_in_decode` 拡張: vanilla 形
  `Painting`（エンベローブなし）を含むチャンク decode 全体が拒否。
- 既存の C4b/C4a/タイル往復テストは不変で緑。

## 7. 品質ゲート（ローカル。Actions Rust CI は方針上未実行）

| ゲート | 結果 |
| --- | --- |
| `cargo fmt --all -- --check` | PASS (exit 0) |
| `cargo clippy --workspace --all-targets -- -D warnings` | PASS (exit 0) |
| `cargo test --workspace --all-targets` | 全通過 (EXIT=0) |
| `cargo build --release -p vanilla-server -p legacy-status-server` | PASS (exit 0・泄漏プロセス 0) |
| `tools/test_language_policy.py` | OK |
| 実機 (#573) | **NOT_RUN** |

## 8. 共有ワークツリー事故報告（この PR 作成中）

同時期の別セッション（village door / weather PR 群）が**同じワークツリー**で
11:38〜12:54 の間にブランチ移動（`track-c4x-1-hanging` 経由の
`pr/p4-weather-lightning` 作成、ref 上 878c5ea4 へ移動）を行い、その過程で
本 PR の `hanging.rs` 未コミット編集の一部がディスクから消失した（内容自体は
`snapshot_rebuild...` テストが示す通り再適用済み・全テスト緑）。別セッションの
コミット（878c5ea4/af54cd44）は本 PR の変更ファイルと重複せず、取り込み事故は
発生していない。以後の本作業は専用ワークツリーへ隔離して継続する。
