# 53. Track C: MobSpawner 無損保存 (2026-12-14)

## 目的
- docs/49 §残課題の筆頭「MobSpawner は EntityId が派生デフォルトのみ」を解消し、
  Anvil スナップショットに保存された MobSpawner の **EntityId とスポンパラメータ
  全体** (Delay / MinSpawnDelay / MaxSpawnDelay / SpawnCount /
  MaxNearbyEntities / RequiredPlayerRange / SpawnRange) を無損で保持する。
- 既存ワールド形式・既存スナップショット形式の破壊なし (後方互換)。

## 従来動作と変更点
| 観点 | 従来 | 本変更 |
|---|---|---|
| import | EntityId が派生値 (`dungeon_spawner_entity_id`) と一致する TileEntity のみ受理。カスタム値は即拒否 (=無損でなかった) | 派生値+デフォルトなら従来どおり破棄。それ以外は検証した上で `SpawnerSpec` オーバーライドとして保持し、`<world>.mobs.json` に公開 |
| ライブ生成 | 常に派生種別・固定パラメータ (±4 / 4試行 / 周辺6 / クールダウン 200..799) | オーバーライドがあれば種別・起動範囲 (RequiredPlayerRange)・周辺上限・配置範囲 (SpawnRange)・SpawnCount 回数・クールダウン幅 (Min..Max) を反映。オーバーライド無しは**ビット同一の従来経路** |
| export | 導出時常に派生 EntityId+デフォルト値を投影 | `mobs.json` のオーバーライドをそのまま MobSpawner TileEntity として投影。導出済み派生タイルとの重複は座標集合で排除 |

## 実装
- `mobs.rs`
  - `SpawnerSpec` (barrel 1.7.10 `TileEntityMobSpawner` の 8 フィールド) を追加。
    `Mobs.spawner_specs: BTreeMap<String, SpawnerSpec>` は `#[serde(default)]` の
    ため、既存の `<world>.mobs.json` (本フィールド無し) はそのまま読める。
    ロード時検証: 件数 ≤512、正規 `x,y,z` キーかつワールド範囲内、
    EntityId は許可集合 {Zombie, Skeleton, Spider, CaveSpider}、
    各数値の範囲 (min ≤ max など)。違反はスナップショット拒否 (fail-closed)。
  - `spawn_from_spawners`: オーバーライド解決は `Option` ゲート。
    RequiredPlayerRange はエンジン側 16 ブロック探索の**絞り込み専用**に適用
    (拡大方向は据え置き — ドキュメント化された制限)。
    SpawnCount は 1 起動あたり最大 16 試行にクランプ (パックケット扇出上限)。
  - `set_spawner_spec` / `spawner_spec` は `pub(crate)`。ランタイムから
    オーバーライドを書き換える経路は無い (1.7.10 の生存プレイで spawner の
    種別変更手段は存在しないため、import 専用・読み取り専用)。
- `anvil_import.rs`
  - `Restored.spawners` に保持。`absorb_tile` は 8 フィールドを厳格検証:
    型違い・負値は即時拒否、`Cow` など許可外の種別は拒否。
  - `publish_containers` がオーバーライド有時のみ `<destination>.mobs.json`
    を発行 (`Mobs::load_or_new` の seed/dimension 検証で他人ファイルは拒否)。
    オーバーライド無しの import は以前と完全に同じ出力 (ファイル増加なし)。
- `native_tile_export.rs`
  - `mobs.json` を読む際 format/seed/dimension を実ワールドと突合し、
    オーバーライド座標に実際 spawner ブロック (52) が無ければ export 失敗。
    SpawnerSpec を 16bit 範囲チェック付きで Short として投影 (Items 無し)。
- `anvil_export.rs`
  - `spawner_tile_entities` はオーバーライド投影済み座標をスキップし、
    同一座標の MobSpawner 重複出力を防止。

## テスト (新規 5 本 + 既存 2 本の回帰)
1. `mobs::tests::imported_spawner_override_spawns_saved_species_and_parameters`
   — 種別反転 (CaveSpider)、クールダウン窓 [120,420]、
   RequiredPlayerRange=8 で 12 ブロック離れると起動しない (エンジンは起動可能
   な距離でも spec が遮る)、SpawnCount=16/上限 6 で 1 起動複数湧き、
   スナップショット往復と「フィールド無し旧スナップショット」の読込互換。
2. `anvil_import::tests::custom_spawner_parameters_are_preserved_and_validated`
   — カスタム 8 フィールドの保持 / 派生+デフォルトは非保持 / 種別 `Cow` 拒否 /
   Delay 負値拒否。
3. `anvil_import::tests::imported_spawner_overrides_publish_into_the_mob_snapshot`
   — 公開された mobs.json を `Mobs::load_or_new` が同一 spec で再読込。
   オーバーライド無し import は mobs.json を生成しない。
4. `native_tile_export::tests::preserved_spawner_overrides_project_once_with_saved_parameters`
   — 投影は 1 タイルのみ (派生重複なし)・全値保持・他人スナップショット拒否・
   spawner ブロック無し孤児オーバーライド拒否。
5. (上記 2 と同一テスト内で負値/型検査証)
- 既存回帰: `generated_spawners_project_valid_1710_nbt_without_orphans` /
  `container_and_spawner_tiles_roundtrip_into_native_sidecars` /
  `foreign_or_mismatched_tile_entities_are_rejected` /
  `dungeon_spawner_creates_bounded_mobs_and_remembers_cooldown` PASS。

## 品質ゲート (ローカル、ポリシーにより Actions Rust CI は不使用)
- `cargo fmt --all -- --check`: PASS
- `cargo clippy --workspace --all-targets -- -D warnings`: PASS
- `cargo test --workspace --all-targets --no-fail-fast`:
  1 件 (`next198_status_after_response_counts_invalid_frames_but_not_idle`、
  一時ファイル置換の Windows アクセス拒否 = 高並列負荷時の一時的ロック) が
  落ちたが、単独再実行で 14/14 PASS。本変更は TCP/保存経路に無関係。
- `cargo build --release -p vanilla-server -p legacy-status-server`: PASS
- 実機 (25565) 検証: NOT_RUN (デプロイ済みバイナリは変更しない)。

## 制約 (文書化済み)
- RequiredPlayerRange の 16 ブロック超の拡大はエンジン側探索半径の都合で
  適用されない (保存自体は無損、起動判定のみ 16 上限)。
- SpawnData (湧きmobのNBTカスタム) は 1.7.10 でもアセットとしてほぼ使われず、
  本サーバは未知フィールドとして従来どおり拒否 (fail-closed)。
- EntityId は許可 4 種のみ (CaveSpider を追加)。他mod/他種別は拒否で無損
  保存の範囲外。
