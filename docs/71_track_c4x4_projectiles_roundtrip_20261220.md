# 71. Track C4x-4 — Arrow / XPOrb の Anvil `Entities` 往復と EntityList 名の実 jar 機械照合（2026-12-20）

基準: `origin/main @ 2a7f4c0d`（docs/69 Track C4x-3 Mob 往復）。docs/68 §5 /
docs/69 §5 の「後続 C4x」の次の作業単位で、docs/63 §5 の C4x 完遂へ向けた
第五段。本 PR は二つの柱を持つ:

1. **C4x-4 本体**: `.mobs.json` の矢・オーブ 2 カテゴリを IRW1 エンベロープ
   （docs/63/66/68/69）で Anvil `Entities` へ往復させる。
2. **実 jar 機械照合と是正**: クラスラベル表を実 Minecraft 1.7.10 サーバー
   jar の `EntityList` 定数プールへ突き合わせ、C4x-3 まで入っていた
   **`ZombiePigman`（誤）→ `PigZombie`（正）** を修正し、表全体をテストで
   固定した。

## 1. 実 jar による EntityList 名の機械照合（本 PR の権威根拠）

- 検証対象: `mc-server-1.7.10.jar`（検証用スナップショット。展開・再展開は
  せず、単一エントリのメモリ内読み出しと Android Studio 同梱 javap の
  逆アセンブルのみ）。
- `EntityList`（難名 `sg`）の定数プールが NBT `id` タグと照合される登録名
  の**完全集合**。抽出された登録名には `Arrow`・`XPOrb`・`Snowball`・
  `Fireball`・`SmallFireball`・`ThrownPotion`・`ThrownEnderpearl`・
  `ThrownExpBottle`・`WitherSkull`・`PrimedTnt`・`PigZombie`・
  `MushroomCow`・`SnowMan`・`VillagerGolem`・`LavaSlime`・`EntityHorse`・
  `WitherBoss`・`EnderDragon` などがある。
- **`ZombiePigman` は jar のどこにも存在しない**。minecraft-data の
  `1.7/entities.json` はコメント名 `Zombie Pigman` を持つが、これは実 server
  が登録する NBT id ではない（docs/62 §2.2 は spawn egg / summon 名の照合
  表であり、この区別を NBT 名側へ引き写す誤りが C4x-3 に混入した）。
  `nbt_id()` は `PigZombie` を出力するよう修正し、`docs/69` の表も訂正した。
  同じ機械照合は**第二の誤りも検出した**: C4x-3 まで `Kind::Ocelot` は
  `Ocelot` を出力していたが、1.7.10 の登録名は `Ozelot`（`Ocelot` は 1.8 系
  の綴りで jar に存在しない。`nbt_id()` は `Ozelot` を出力し、`summon_command`
  は vanilla 名 `Ozelot` を受理、既存エイリアス `Ocelot` は従来どおり可）。
  - **破壊的注記**: この修正より前に `--export-anvil` で作られたスナップ
    ショット（`id: "ZombiePigman"` の Mob 行）は import 時に「class
    disagrees」で拒否される。C4x-3 機能は稼働ワールド未提供で、テスト
    一時ディレクトリの成果物のみ。エンベロープの `v`/`k` は不変。
- XP オーブの実体（`EntityXPOrb`、難名 `sq`）は `javap -c` で
  `writeEntityToNBT`/`readEntityToNBT` を直接確認: 書き出しは
  **`setShort("Health")` / `setShort("Age")` / `setShort("Value")`** の 3
  Short のみ（+ 親の `Pos`/`Motion`/`Rotation`）。**XP 量のフィールド名は
  1.7.10 では `Value`（Short）**。近代理論の `ExperienceValue` 等は 1.7.10
  では一切登録されていない（jar 内文字列ゼロ）。

## 2. 保存実態とスコープ決定

`.mobs.json`（docs/69 と同一ファイル・同一読込契約 `load_or_new`）には
3 カテゴリがある: `entities`（Mob・docs/69 で往復済み）、`arrows`
（`Arrow` 行・`ProjectileKind` で Arrow/WitchPotion/GhastFireball/
BlazeFireball/WitherSkull を区別・cap 128）、`orbs`
（`(位置, 量 u16, age u64)` タプル・cap 256）。

- **Arrow / XPOrb = 本 PR で書出し・取込の両方を配線**（下記 §3〜§5）。
- **`Throwables`（スノーボール・卵・エンダーパール等、投擲物 worker）は
  不変**: 同モジュールには serde・保存経路が一切なく（grep で serde/save/
  json ゼロ）、`.mobs.json` に保存行が存在しない。失う永続状態が無い以上
  往復対象も無く、docs/69 の riding link（実行時専用）と同じ整理で
  「保存実態なし＝対象外」と明文化する。将来保存行が増えた日は unknown
  `k` 拒否（docs/63）で前方互換。
- **`PrimedTnt` も対象外**: 起爆中 TNT は `World` のスナップショット形式
  自体（`world.rs` の専用セクション・`MAX_PRIMED_TNT`）が所有し、
  `--import-anvil` が再構築する先は「チャンク＋サイドカー」であって
  起爆タイマ（最大 80 tick）を跨がない。vanilla の PrimedTNT 永続化とは
  契約の所在が異なる旨をここに記録し、エンベロープ種としては導入しない
  （将来導入する場合も `v`/`k` 既存値と衝突しない）。

## 3. 書出し（`anvil_export::entity_columns`）

docs/69 と同じ `Mobs::load_or_new` ハンドルを再利用し、同じ契約再実行の
上流で `export_arrow_rows()` / `export_orb_rows()` を `Entities` へ追加
（BTreeMap id 順・単一セルなので追加列なし・エンベロープ 4096 byte 上限は
クラス共通）。

| キー | Arrow | XPOrb |
| --- | --- | --- |
| `id` | `ProjectileKind::nbt_id()` — `Arrow` / `ThrownPotion` / `Fireball` / `SmallFireball` / `WitherSkull`（§1 の jar 登録名。modern な `SplashPotion` 等は不可） | `XPOrb` |
| `Pos` | 保存位置そのまま（3 Double） | 保存位置そのまま（3 Double） |
| `Motion` | **保存 velocity そのまま**（3 Double）— 矢は保存行が飛行状態を持つ唯一の快照クラス。エンジンが向きの保存を持たない vanilla 実態（motion から導出）と一致 | `[0,0,0]`（3 Double） |
| `Rotation` | `[0,0]`（2 Float） | `[0,0]`（2 Float） |
| `Value` | — | **Short**（§1 で `setShort("Value")` を逆アセンブル確認）。`i16::MAX` を超える量は Short で表現不能なため書出し側で拒否（ライヴストアはマージ済み大量を保持しうる） |
| `IRW1` | `{"v":1,"k":"arrow","a":<Arrow JSON そのまま>}` | `{"v":1,"k":"orb","o":{id,position,amount,age}}`（タプルに名前を付けたもの。両端が同一フィールド由来で名前漂移不能） |

- 矢の `Age` は 1.7.10 と違いエンジン専用（100 tick で despawn、vanilla の
  6000 tick とは別物）。投影には載せずエンベロープのみで渡る（Mob の AI
  タイマと同方針）。
- オーブの u64 despawn age も同じくエンベロープ専用（1.7.10 の Short `Age`
  とは単位・意味が別で、偽装照合対象にすると vanilla 互換の噓になるため）。

## 4. 取込（`decode_entity` ディスパッチ + `anvil_import`）

docs/69 と同一の fail-closed 連鎖。`decode_snapshot_arrow` /
`decode_snapshot_orb`（mobs.rs 内 — `Arrow`/オーブ行契約は mobs の private）:

- 共有行契約の一本化: `load_or_new` にインライン展開されていた矢検証を
  **`Arrow::valid`**（位置 is_valid・`age < 100`・velocity 有限かつ |v|≤8）、
  オーブ検証を **`orb_row_ok`**（量 ≠ 0・位置 is_valid）へ抽出し、再起動
  ロードと快照 import が同じ契約文を共有（docs/69 の `Mob::valid` と同型）。
- Protocol 5 共有 ID 空間: `BASE_ID ≦ id < 1_000_000`（`next_id` の
  headroom 保証は Mob と同一）。
- チャンク列: 保存位置の列外複合は拒否。
- クラス照合: ラベルはエンベロープの `kind` の jar 登録名と一致必須
  （GhastFireball を `Arrow` ラベルで通さない。XPOrb 側は `Arrow` 等との
  交差拒否）。
- 射影クロスチェック: `Pos` は保存位置から 0.05 以内。**Arrow の `Motion`
  は保存 velocity と 0.05 以内**（見せる飛行と保存飛行が乖離できない）。
  オーブの `Motion`/`Rotation` は零射影（Int 型化は型で拒否）。**オーブの
  `Value` は Short 型かつエンベロープ量と完全一致**（Double 型化・±ずらし
  ・負値すべて拒否。`amount > i16::MAX` はスナップショット拒否）。
- `decode_chunk`: カテゴリ内重複 id 拒否（Mob/boat/cart/drop と同型）・
  カテゴリ cap（`ARROW_CAP` を pub(crate) 化、`MAX_ORBS = 256` は
  `load_or_new` と共有定数化）。**カテゴリ間衝突（Mob/矢/オーブは単一の
  Protocol 5 ID 空間）は publish で拒否**（下記 §5）。
- `publish_containers`: spawner 上書きと同じ `.mobs.json` 発行ブロックで
  `adopt_imported` → `adopt_imported_arrows` → `adopt_imported_orbs` を
  同一ライブストアに対して順に実行。ids そのまま・`next_id` は採用最大 id
  の上へ・共有行契約と全カテゴリ突合の防衛再実行。**オーブも矢も支持
  ブロック契約なし**（矢がブロックに刺さったまま保存されるのが vanilla
  実態。docs/69 Mob と同じく再起動ロードと同一ゲート）。失敗時は既存
  設計どおり import 全体が abort しストアは捨てられるため、部分的な
  カテゴリ発行はサイドカーへ届かない。

## 5. テスト（新規 9 関数）

- mobs.rs（6）:
  - `nbt_id_names_match_the_real_1_7_10_entity_list` — Kind 全 29 種
    （species batch 2 の 6 種を含む・rebase 時に拡張）+ ProjectileKind 5 種 +
    `XPOrb` を、jar から抽出した登録名集合に包含照合。`PigZombie`・`Ozelot`・
    `MushroomCow`・`SnowMan`・WitherSkeleton の `Skeleton` 等のわな種は
    pair ごと等値固定。
  - `pig_zombie_projects_the_label_the_jar_registers` — 実 summon → 書出し
    `id == "PigZombie"`・旧誤名 `ZombiePigman` ラベルは射影一致でも拒否。
  - `arrow_envelopes_roundtrip_exactly` — 5 ProjectileKind 全部を
    encode→decode→adopt→再 export でバイト一致・`next_id` 引き継ぎ。
  - `forged_arrow_projections_and_payloads_fail_closed` — ラベル差替・
    Pos/Motion（Int 型化・0.1 乖離）/Rotation 偽造・列外・age 100・
    velocity 9.0・id 499_999 / 1_000_000・`v=2`・`k` 交差・unknown field。
  - `orb_envelopes_roundtrip_and_forgeries_fail_closed` — バイト一致 +
    age 保存確認。`Value` の Double 型化 / ±1 / 負値、量 0、量 32_768
    （Short 上限超）、`Arrow` ラベル、Motion 偽造、列外、`k` 交差、id 下限。
  - `adopt_imported_arrows_and_orbs_preserves_ids_and_refuse_collisions` —
    ids 保持・next 進行・再採用衝突・**カテゴリ間衝突**（Cow id への矢、
    採用済矢 id へのオーブ）・手壊し行・ID 空間境界・cap（部分発行は
    import abort でサイドカーへ届かない設計として明記）。
- snapshot_entities.rs（1）: `c4x4_kinds_dispatch_and_foreign_projectiles_refuse`
  — ディスパッチャの `arrow`/`orb` 経路、`Value` が Encoder 側で Short 型
  であることの固定、`Fireball` ラベルへ交差した Arrow ペイロード拒否、
  エンベロープ無しの vanilla Arrow 複合（`damage` 付き）と vanilla XPOrb
  複合（jar 実フィールド `Value`/`Age`/`Health` Short 一式）の IRW1 拒否。
- anvil_import.rs（2 e2e）: `arrows_and_orbs_roundtrip_through_snapshot_entities`
  — 実ストア（矢 3・別チャンク列 1 含む + オーブ 2）→ export_with_storage
  → import → 再ロードでクラス・velocity・エンベロープ完全一致・ストア本来の
  ロード契約通過。`forged_arrow_and_orb_rows_refuse_before_publish` —
  age 100 矢と `Value` 不一致オーブが decode_chunk 段階で拒否され
  `Restored.arrows`/`Restored.orbs` が空のまま publish に届かないこと。
- docs/69 の既存テスト（`Kind::nbt_id` 依存）は `PigZombie` 是正後も全件
  green（pinning は `EntityHorse` 等のみで `ZombiePigman` 固定なしを確認）。

## 6. 非対象・既知の境界（明示）

- 矢の射手 (`shooter`/`shooter_kind`)・hostile・damage・reflected・
  WitchPotion の内容物はエンベロープで完全往復（Arrow serde そのまま）。
  ただし射手が別チャンクでも参照は id のみ（vanilla の ownerUUID とは
  別物・既存の保存実態）。
- オーブの「プレイヤー吸着」は実行時状態（`age` のみ保存）。
- `Throwables` / `PrimedTnt` のエンベロープ種は作らない（§2）。
- 実機（#573）: NOT_RUN。

## 7. 品質ゲート（ローカル。Actions Rust CI は方針上未実行）

コミット確定ツリー `4abfcbc5`（species batch 2 統合後の `origin/main @ 2e6e2a49` の直上）で全ゲートを実測:

| ゲート | 結果 |
| --- | --- |
| `cargo fmt --all -- --check` | PASS (exit 0) |
| `cargo clippy --workspace --all-targets -- -D warnings` | PASS (exit 0) |
| `cargo test --workspace --all-targets` | **94 suites 全通過・1711 passed / 0 failed / 1 ignored (EXIT=0)** |
| `cargo build --release -p vanilla-server -p legacy-status-server` | PASS (exit 0・泄漏プロセス 0) |
| `python -m unittest tools.test_language_policy` | OK (exit 0) |
| 実機 (#573) | **NOT_RUN** |

件数は docs/69 基準 1692 + species batch 2 (#1418) 新規 10 + 本 PR 新規
テスト関数 9（mobs 6・snapshot_entities 1・anvil_import e2e 2）= 1711 と
整合。初回フル実行では `nbt_id_names_match_the_real_1_7_10_entity_list`
が `Ocelot` を弾き（§1 の第二の誤り）、是正後に上記の単一グリーン実行で
確認。中間実行の 1 回では既知の Windows `PermissionDenied` フレーク
（`group_a_multiworld_boot` の tmp→save リネーム干渉・docs/62 §7 の e46
同型・本変更と無関係）が現れ、単体再実行 PASS → 再実行のフルスイートで
94/94・1711/0/1 を確認した。
