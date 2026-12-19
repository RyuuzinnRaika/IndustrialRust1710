# 69. Track C4x-3 — Anvil `Entities` 往復: Mob `.mobs.json` (2026-12-20)

基準: `origin/main @ 4ae34b3a` (docs/68 Track C4x-2 車両往復 `b8d0a891` から
lightning semantics 1 コミットを経た最新へリベース済み。上流が `Mob` に追加
した `creeper_powered`（帯電状態・vanilla NBT `powered` 相当の永続フラグ、
`#[serde(default)]`）はそのままエンベロープの `m` に載り、取込後も保持される
— 上流自身の再起動テストが同ファイルで往復を固定済み)。docs/66 §5 /
docs/68 §5 の「後続 C4x」の次の作業単位で、docs/63 §5 の C4x 完遂へ向けた
第四段。`IRW1` エンベロープ方式（docs/63/66/68）をそのまま拡張するため
フォーマットは前方互換（未知 `k`・未知 `v` の拒否は不変）。

## 1. 適用範囲（ゲート）

- **自サーバーのスナップショット往復のみ**: `.irw` (+ `.mobs.json`) →
  `--export-anvil` の `.mca` → `--import-anvil` で再取込。level identity
  ゲートに加えてエンティティごとの §3 検証を二重に課す。バニラワールドの
  `Entities` は従来どおり全件拒否（エンベロープなしの `Zombie`/
  `EntityHorse`/`Villager` を含むチャンクは `decode_chunk` 全体が失敗）。
- `.irw` バイナリ形式・既定の本番保存形式・FS16/FS08 は無変更。
- 対象は **`.mobs.json` の `state.entities`（存続 Mob 全 23 種）**。
  `Mobs::load_or_new` が持込み時に走る全ストア契約（identity・ID 空間・
  上限）を書出側でもう一度走らせてから投影する。
  - **Arrow / XPOrb / 投射物・PrimedTnt は次段 C4x-4**（未知 `k` 拒否により
    将来も前互換）。
  - spawner override（`spawner_specs`/`spawner_next_tick`）は既存の
    IRW4 レンジャー経路のまま（docs/53）。store レベルの進行状態
    （`next_id` 以外の進行値、`dragon_defeated`、`enabled`/`difficulty`）は
    **渡り先ワールド自身のもの**。Mob 行のみが無損で渡る（§3-7）。

## 2. バニラ 1.7.10 投影（書出）

`export_with_storage`（`--export-anvil` の実経路）の `entity_columns` が
ソースワールドの `.mobs.json` を `Mobs::load_or_new`（欠 file は空ストア）
で読み、`export_entity_rows()`（BTreeMap の id 順）で各行を vanilla 1.7.10
の `Entities` 複合へ投影する（`snapshot_entities::encode_mob`）:

| キー | 値 |
| --- | --- |
| `id` | **Java 1.7.10 `EntityList` 登録名**（`Kind::nbt_id()`。`EntityHorse`・`VillagerGolem`・`LavaSlime`・`PigZombie`・`WitherBoss` など、プロトコル type id や death 名ではない 23 種。表は docs/71 で実サーバー jar の `EntityList` 定数プールに機械照合。当初この表は `ZombiePigman`・`Ocelot` としていたが 1.7.10 は `PigZombie`・`Ozelot` を登録しており docs/71 で是正） |
| `Pos` | 保存 float 位置 `[x,y,z]` そのまま（3 Double） |
| `Motion` | `[0,0,0]` — 永続行は速度を持たない（fresh summon と同一）。 knockback は `serde(skip)` の実行時値 |
| `Rotation` | `[0,0]`（2 Float）— Mob 行は heading を保存しない |
| `Health` | 保存 health（Float。ハート半分の vanilla と同一単位・`Mob::valid` の 1..=300） |
| `IRW1` | `{"v":1,"k":"mob","m":<StoredMob JSON そのまま>}` |

- `m` は `.mobs.json` の `state.entities` エントリそのものの serde 表現
  （custom name・名札可視・NoAI・馬の `pack`/`variant`/`tamed`/`chested`・
  村人 profession と交易履歴・狼の owner UUID・sitting/collar・baby・
  zombie_villager・spitter size 等）。**エンジン状態はエンベロープ内のみ**で
  運ばれる — vanilla 投影へ `Inventory`/`Attributes` 等は書かない（docs/63
  ドロップ・docs/66 額縁・docs/68 カート中身と同じ文書化済みの投影選択）。
  取込後は `serde(skip)` 系（rider/mount/leash・knockback・点灯状態など）は
  **再起動と同じ初期値**になる（元来保存されない状態）。
- 4096 バイト上限（`MAX_ENVELOPE_BYTES`）は書出時も適用: 実測で名前付き Mob
  + 中身馬でも余裕があるが、上限を超える行は書出段階で fail-closed
  （ドロップ/吊り下げ/車両と同一規則）。
- **必要列の追加は無し**: Mob は単胞で、支持ブロック契約を持たない（§3-6）。

## 3. 復号と検証（取込）— 全項目 fail-closed

`decode_chunk` のエンティティ処理は既存の `snapshot_entities::decode_entity`
ディスパッチへ `"mob"` を追加（共有 envelope 読取: 複合形状 → `IRW1` String
→ 4096 バイト上限 → JSON probe → `v == 1` 必須 → `k` で仕分け。未知 `k`・
未知 `v` は丸ごと拒否）。`mobs::decode_snapshot_mob`（`Mob` 型と行契約の
所在モジュールで実装。返り値 `ImportedMob` は publish まで不透明）:

1. 型付きペイロード `{"v":1,"k":"mob","m":...}`（`deny_unknown_fields`）
2. **ストア自身の行契約と同一関数**で検証（`Mob::valid` に統合。
   `load_or_new` の entities 条項がそのまま共有契約化: `tame_progress<=20`、
   saddle は Pig/Horse のみ、fence_anchor は passive のみ、位置
   `is_valid()`、`0<health<=300`、splitting は size ∈ {1,2,4}）
3. **共有 ID 空間**: `BASE_ID(500_000) <= id < 1_000_000`
   （`next_id` の上限 1_000_000 が保つ headroom を保存するため）
4. 位置胞が**格納チャンク列内**でなければ拒否
5. vanilla 投影との相互検証: クラスラベル = 保存 kind の 1.7.10
   `EntityList` 名（**kind 跨ぎ入替は拒否**。Cow の中に Skeleton は書けない）、
   `Pos` 3 Double が保存位置と ±0.05、`Motion` 3 Double がゼロ投影と
   ±0.05（型違い = Int 等は拒否）、`Rotation` 2 Float がゼロと ±0.05、
   `Health` が保存 health と ±0.05（Float 型必須・Short 等拒否）
6. チャンク横断で id 重複 → 拒否。合計が `MAX_LOADED_MOBS`(1024) 超 → 拒否
   （ドロップ 512・吊り下げ 256・車両 64+64 とは別枠）
7. 公開段: `Mobs::adopt_imported`（既存 spawner override と同一の
   `load_or_new` → `save` ブロック）が **id 保存・`next_id` を最大 id+1 へ
   送る**（後続のライブ召喚が取り込み行を黙って上書きする経路なし）+
   defense in depth として行契約・ID 空間・**mobs/arrows/orbs 共有 ID 空間の
   衝突**・上限を再実行。バニラ Mob は支持ブロック契約を持たないため
   hanging の `verify_world_references` / boat・cart の支持胞ゲートに
   相当する再検証は無し（ストア自身の再起動ロード `load_or_new` が
   ブロックを見ないのと同一契約）。
8. `Mobs::save` の既存規則（tmp+rename の原子的差替）がそのまま効く。
   **Mob も spawner も無い取込は `.mobs.json` を一切作らない**（従来と
   同一。分支条件は `spawners || mobs` の非空）。

## 4. 既存 C4b/C4x-1/2 との共通設計

- 書き出し側はライブストア読み取りのみ（`.irw` 読替なし・無副作用）。
  `load_or_new` の seed/dimension identity ゲートにより、別ワールドの
  `.mobs.json` は書出そのものを fail-closed。
- 取込側は「公開前全検証 → `Restored.mobs` 集約 → 公開」の 3 段構造に相乗り。
- エンベロープ probe 共有で、ドロップ/吊り下げ/車両/Mob/将来の投射物が
  同一の「未知は拒否」境界を共有。
- `Mob::valid` は docs/66 `Hanging::valid`・docs/68 `StoredBoat::valid`/
  `StoredCart::valid` と同じ「単一行契約」収束。

## 5. 明示的な非対象（後続・据え置き）

- **Arrow / XPOrb / 投射物 / PrimedTnt**: 書出も取込も無し（次段 C4x-4）。
- **乗馬状態**（rider/mount/leash）: 元来 `serde(skip)` で保存されず、
  往復でも復活しない（再起動と同一契約。docs/68 カート/ボートと同じ）。
- store レベル進行（`dragon_defeated`・spawner クールダウン・
  `last_tick`/`last_grave_tick` 等のクロック値）: 渡り先ワールドの
  `.mobs.json` が自身の値を持つ（既存 spawner override 経路と同じ境界）。
  唯一 `next_id` は契約上、取込 id を跨いで前方送りする。
- **1.8+ 種は存在しない**（`Kind` 自体が 1.7.10 の 23 種。投影名表も
  1.7 のみ。Rabbit/Guardian/Endermite 等は入り込む余地なし）。

## 6. テスト

- `snapshot_entities` 単位（新規 4）:
  - `mob_envelopes_roundtrip_exactly`: 実 `summon_command` 経路の 6 種
    （Cow・名前付き Zombie・tamed/chested 馬(variant 1)・profession 4 村人・
    Slime・WitherBoss 300HP）を完全ラウンドトリップ。クラスラベルは 1.7.10
    `EntityList` 名（`EntityHorse`/`WitherBoss`…）を固定、採用ストアの再
    シリアライズが**バイト一致**、`next_id` 前方送り後のライブ召喚が
    `500_006` を取ること（取込 id の再利用なし）。
  - `vanilla_mobs_without_the_envelope_are_refused`: vanilla 形 `Zombie` /
    `Villager` / `EntityHorse`（LivingEntity キー一式・エンベロープなし）を
    ディスパッチ・直接双方で拒否。
  - `forged_mob_projections_fail_closed`: クラスラベル入替、`Pos` 64 ブロック
    乖離、`Motion` Int 型・消去、`Rotation` 180°、`Health` 改ざん・Short 型、
    別チャンク列での decode、オーバーサイズ・エンベロープ。
  - `forged_mob_envelope_payloads_fail_closed`: **投影を偽ペイロードに一致
    再構築しても**契約が拒否する typed-lie 行列 — id 499_999/1_000_000、
    health 0/301、Cow への saddle 密輸、`tame_progress` 21、Slime size 3、
    Zombie への fence_anchor、kind 跨ぎ（Skeleton in Cow label）、`v=2`、
    `k` 跨ぎ（ディスパッチ経由）、未知フィールド密輸。
- `mobs` 単位（新規 1）: `adopt_imported_contract` — id 保存 + `next_id`
  前方送り + 同一 id 再採用の衝突拒否 + 手組み壊行（health 0）拒否 +
  **Arrow との共有 ID 空間衝突**拒否。
- `anvil_import` e2e（新規 2 + 拡張 1）:
  - `mobs_roundtrip_through_snapshot_entities`: 実 `.mobs.json`（summon 5 種）
    → `export_with_storage` → `import` → 再ロードが**ストア自身の全ロード
    契約（identity ゲート込み）を通過**し、全エンティティ行（custom name・
    馬 pack・profession・boss HP・id 込み）が**バイト一致**。
  - `forged_mob_envelopes_refuse_before_publish`: 投影一致の health 0 偽行も
    `decode_chunk` 段階で "identity invalid"、`Restored.mobs` は空。
  - `foreign_vanilla_entities_stay_fail_closed_in_decode` 拡張: vanilla 形
    `Zombie` / `EntityHorse`（エンベローブなし）を含むチャンク decode 全体が
    拒否。
- 既存の C4b/C4x-1/2/C4a/タイル往復・Mob 全テストは不変で緑。

## 7. 品質ゲート（ローカル。Actions Rust CI は方針上未実行）

コミット確定ツリー `69f507c5`（`origin/main @ 4ae34b3a` の直上）で全ゲートを実測:

| ゲート | 結果 |
| --- | --- |
| `cargo fmt --all -- --check` | PASS (exit 0) |
| `cargo clippy --workspace --all-targets -- -D warnings` | PASS (exit 0) |
| `cargo test --workspace --all-targets` | **94 suites 全通過・1692 passed / 0 failed / 1 ignored (EXIT=0)** |
| `cargo build --release -p vanilla-server -p legacy-status-server` | PASS (exit 0・泄漏プロセス 0) |
| `python -m unittest tools.test_language_policy` | OK (exit 0) |
| 実機 (#573) | **NOT_RUN** |

件数は docs/68 基準 1682 + 上流 `4ae34b3a`（lightning 意味づけ）の新規
テスト + 本 PR 新規テスト関数 7（snapshot_entities 4・mobs 1・anvil_import 2。
既存 `foreign_vanilla_entities_…` への Mob 行列は同関数内拡張で件数増なし）
= 1692 と整合（リベース前 `b8d0a891` ベースの実測では 1689 = 1682+7、
リベース後の再実測で 1692）。clippy 修正（`Mob::valid` の同値簡形化・
`SnapshotEntity::Mob` boxing・空白のみ）も最終ツリーで再確認済み。既知の
e46 PermissionDenied フレークは全実行で再発せず。
