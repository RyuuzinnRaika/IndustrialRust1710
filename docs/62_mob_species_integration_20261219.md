# 62. Mob 種統合台帳 — dead_code 4 種の一次ソース検証と boss summon (2026-12-19)

基準: `origin/main @ 9b7bac23` (beacon vanilla 化まで)。対象 PR `p2-mob-species`。
方針 (Rust-only / GitHub Actions Rust CI 不使用 / PR+FF push / ライブ 25565・
本番ワールド非接触 / 実クライアント未検証は NOT_RUN) は遵守。

## 1. 発端

`mobs.rs` の `Kind` enum に `#[allow(dead_code)] // Registered for the Protocol 5
species integration.` が 4 つ残っていた: **CaveSpider (45) / Ghast (50) /
EnderDragon (57) / Wither (59)**。「登録だけされて構築経路がない」検証対象として
Phase 2 に計上したが、実測は以下のとおり **4 つともマーカーが古いまたは誤り**
だった。

## 2. 一次ソース検証

### 2.1 自然湧きテーブル (復元ソース `mcp918/biome/BiomeGenBase.java`)

1.7.10 のベース hostile list (コンストラクタ L206-212):

| エンティティ | 重み | min-max |
|---|---|---|
| Spider | 100 | 4-4 |
| Zombie | 100 | 4-4 |
| Skeleton | 100 | 4-4 |
| Creeper | 100 | 4-4 |
| Slime | 100 | 4-4 |
| Enderman | 10 | 1-4 |
| Witch | 5 | 1-1 |

合計 515。本サーバの `overworld_monster_kind` (roll % 515、同じ 7 種・同じ重み)
は**権威テーブルと完全一致**しており、CaveSpider と Ghast はベースリストに
**存在しない** (地獄バイオーム側の話で、Overworld の自然湧きに彼らを出さない
のは vanilla 的に正しい)。よって自然湧きテーブル側の変更は不要。

### 2.2 エンティティ ID / summon 名 (minecraft-data `data/pc/1.7/entities.json`、機械照合)

| ID | 名前 | 備考 |
|---|---|---|
| 56 | `Ghast` | `Kind::Ghast.protocol() == 56` 一致 |
| 59 | `CaveSpider` | 一致 |
| 63 | `EnderDragon` | 一致 (弾側 63 `Fireball` は別名前空間) |
| 64 | `WitherBoss` | **`Wither` ではない**。`Kind::Wither.protocol() == 64` 一致 |
| 66 | `WitherSkull` | `ProjectileKind::WitherSkull.protocol() == 66` 一致 |

## 3. 各変種のライブ経路 (検証結果)

| 変種 | 旧マーカー | 実態 |
|---|---|---|
| CaveSpider | dead_code | **ライブ済み**: `/summon CaveSpider` (`summon_command`) とダンジョン spawner (`dungeon_spawner_entity_id` → `"CaveSpider"`)。マーカー削除 |
| Ghast | dead_code | **ライブ済み**: `/summon Ghast` と Nether 自然湧き (`spawn_natural` の地獄分岐)。マーカー削除 |
| EnderDragon | dead_code | **ライブ済み**: プレイヤー初回の End 進入で `summon_boss(63)` が確定湧き (mobs.rs tick 内、`dragon_defeated` まで 1 体のみ)。マーカー削除 |
| Wither | dead_code | **boss エンジンは完成済みだが summon 名が無く召喚不能**だった (HP 300・WitherSkull 射撃・Nether Star 399 ドロップ・despawn 永久化は既存・テスト済み)。本 PR で `/summon WitherBoss` を配線。マーカー削除 |

`summon_boss(64)` の本番呼び出し元は soul sand 構築のみであり、そちらは
§5 の follow-up のまま。dead_code マーカー 4 削除後、
`cargo clippy --workspace --all-targets -- -D warnings` は 0 (全変種が到達可能
コードで構築されることの機械確認)。

## 4. 本 PR の変更

- `summon_command`: vanilla 1.7.10 EntityList 名 **`EnderDragon`** と
  **`WitherBoss`** を受理。`/summon` は vanilla `createEntityByName` と同じく
  boss 進行規則 (`summon_boss` の「同種 1 体」「End 限定」) を**バイパス**する
  ため素の `insert` を使う (複数召喚可)。**`Wither` は 1.7.10 の名前として拒否
  維持**。peaceful ゲート (`hostile Mob cannot remain in Peaceful`) は boss に
  も従来どおり適用。
- 単体 `command_summon_accepts_the_vanilla_1_7_10_boss_names`: Spawn Mob の
  型バイト 63/64、HP 200/300、スナップショット往復 (再起動で種復元)、
  `"Wither"` 拒否、peaceful 拒否を固定。
- e2e `native_1710_command_summon_bosses_spawn_and_wither_fires_skulls`:
  コンソール `/summon` → Spawn Mob **type 63** / **type 64** の受信、続けて
  With の **WitherSkull (Spawn Object type 66)** 発射受信 — boss AI が
  command summon で実際に稼働するワイヤ証明。
- `Kind` の dead_code マーカー 4 削除と `summon_command` doc comment 更新。

## 5. follow-up (据え置き・別 PR)

1. **Wither の soul sand + wither skull 構築召喚** (vanilla の自然生成経路):
   配置フック・T 字パターン検査・素材消去・スポーン無敵 (watchable) が未実装。
   `summon_boss(64)` は準備済みなので構築側だけで接続できる。H リスク側。
2. **End ディメンションのセッションルーティング** (Phase 3 / A10): dragon の
   確定湧き・`dragon_defeated` 永続化は mob 側配線済みだが、End へ入れる
   セッション側が multiplayer.rs の staged API のまま。
3. 実クライアント受け入れ (#573 E42): boss 召喚の in-game 表示 (boss HUD は
   クライアント側のエンティティクラス由来) も NOT_RUN のまま OPERATOR ゲート。

## 6. ゲート記録 (このコミット)

- `cargo fmt --all -- --check` → 0
- `cargo clippy --workspace --all-targets -- -D warnings` → 0 (マーカー削除後も警告なし)
- `cargo test --workspace --all-targets` → 0 (1645 passed / 0 failed、boss summon
  単体 + e2e 含む。`origin/main @ df86ce6b` への rebase 後ツリーで再実行)
- `cargo build --release -p vanilla-server -p legacy-status-server` → 0
- `python -m unittest tools.test_language_policy` → OK
- `python tools/verify_protocol5_window_matrix.py --json-out reports/p5.json` →
  exit 0: **38 checks / 38 PASS / 0 FAIL、spec_deviation 1** (command-block
  nonop のみ)。`protocol5.range` は "observed ids 0x01..0x39, all inside the
  authoritative 1.7.10 table" — boss 召喚は packet id を増やさない
  (Spawn Mob 0x0f / Spawn Object 0x0e のみ) ことの回帰確認
- GitHub Actions Rust CI: ポリシーにより不使用 (GIT-005: ローカル記録で代替)
- リアルクライアント受け入れ: NOT_RUN (E42 は OPERATOR ゲート維持)

## 7. 続き — 村 golem のドアゲート配線 (`worldgen::village_live_house_doors`)

同セッションの後続コミット (`p2b-golem-door-gate`)。`worldgen.rs` の
`#[allow(dead_code)] // Live world callers are not yet wired to villager AI.`
が付いていた `village_live_house_doors` は、`spawn_village_golems` の doc
comment が自ら「Known deviations: **no villager/door requirement**」と記録して
いたギャップの検証ヘルパーだった。

- **vanilla 根拠**: 1.7.10 の Village/VillageCollection は登録済みドア
  (`TileEntityDoor` → `VillageDoorInfo`) から構築される**ドア定義の村**であり、
  ドアの無い集合は村として成立しない。golem 生成試行は村に対して行われる
  (1.7.10 Village の 600 tick / 1-in-700 近似は §3 既有の実装記録)。
- **配線**: `spawn_village_golems` は footprint 判定直後、live world
  (プレイヤー編集込み) を読む `village_live_house_doors` で**生成家ドア 2 個の
  うち少なくとも 1 組の完全な対** (下半分 + 上半分、開閉状態は問わない —
  vanilla の bit 3  semantics) を要求。全ドア破損時の footprint は golem
  roll を引かない。deviation のうち**村人人口要求は未実装のまま** (doc
  comment 更新済み)。
- テスト `broken_village_doors_block_the_golem_roll_until_rebuilt`: 生成直後
  (ドア完好) は窓 0 で召喚 → 全ドア `import_block(0)` 後は窓 1 で roll 空 →
  1 組復元 (`64<<4` + `(64<<4)|8`) で後続窓に召喚復活。既存 golem/village
  テスト 9+48 件は全て不変 PASS。
- ゲート (このコミット): fmt 0 / clippy 0 /
  `cargo test --workspace --all-targets` 0 (rebase 後 1651 passed、初回実行の
  `world::tests::e46_creates_missing_chunk_...` PermissionDenied は本ユニット
  非接触の Windows ファイルロック flake — 単体 3 回連続 PASS 確認後、全体
  再実行で green) / release 0 / 言語ポリシー OK /
  マトリクス 38 checks 38 PASS・spec_deviation 1 (command-block nonop のみ)・
  `protocol5.range` は表内。

## 8. 効果 ID 訂正 — Slowness は 2、Weakness は 18 (`p2c-effect-ids`)

`/effect` のエイリアスマッピングが **`slowness => 18`** で、ID 2 を
「未実装」として拒否していた。vanilla 1.7.10 の権威テーブル
(minecraft-data `data/pc/1.7/effects.json`、機械照合) は:

| ID | 1.7.10 |
|---|---|
| 1 | Speed |
| **2** | **Slowness** |
| 9 / 10 | Nausea / Regeneration |
| 15–17 | Blindness / NightVision / Hunger |
| **18** | **Weakness** |
| 19 / 20 | Poison / Wither |
| 23 | Saturation |

つまり `slowness => 18` は**Weakness を送る誤り**で、実クライアントでは
灰色の粒子のみ表示され移動減速が起きない。さらに `brewing::effect` は
ポーション meta を base 8 → effect **18** (Weakness, meta 8200)、base 10 →
effect **2** (Slowness, meta 8202) と復号しており (飲用経路
`main.rs` が消費)、サーバ内部で不整合だった。docs/34 と docs/37 も同じ
誤 ID を継承していた。

- 修正: `valid_effect_kind` に **2** を追加、エイリアスを `slowness => 2` に
  訂正し **`weakness => 18`** を追加。移動/描画級 (1/2/9/15/16/18) は
  beacon Speed と同じ 0x1D/0x1E リレーのみ (クライアント側で移動速度補正)。
  Weakness は既存の brew 薬経路と同じく**配信のみ**で、バニラの近接ペナルティは
  未実装 (deviation として明記)。
- 記録上の誤り: docs/37 L276「Slowness（18)」、docs/34 L90「`18` Slowness」
  — 両方訂正し、訂正理由を明記。
- テスト: エイリアス表 (slowness⇒2 / weakness⇒18)、`/effect 2 10 1` の
  数値受理、21/22 の拒否維持。e2e はコンソール `/effect <player> 2` →
  0x1D の効果 ID バイト 2、`/effect <player> 18` → 18 の配信を検証。
- ゲート (このコミット): fmt 0 / clippy 0 /
  `cargo test --workspace --all-targets` 0 (1652 passed / 0 failed) /
  release 0 / 言語ポリシー OK / マトリクス 38 checks 38 PASS・
  spec_deviation 1 (command-block nonop のみ)・`protocol5.range` は表内。
