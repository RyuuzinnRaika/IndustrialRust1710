# 49: Track C — C2 TileEntity 往復（Anvil インポート復元、2026-12-14）

docs/46 §残作業 1 の実施記録。**エクスポート形式は無変更**（バイト同一）。
変更はインポート側・レジストリ側のみ。

## 1. 問題

`--export-anvil` はコンテナ（Chest/Furnace/Hopper/Cauldron=精錬台）をネイティブ
サイドカーから、スポナーを IRW ブロック 52 から、それぞれチャンク
TileEntities へ射影して書き出す一方、`--import-anvil` は TileEntities を
**全面拒否**していた。そのためストレージ付きスナップショットは往復不能だった。

## 2. 設計判断（fail-closed 原則）

1. **受け入れるのは自サーバーのエクスポートが書く型のみ**:
   `Chest`(ブロック 54/146)、`Furnace`(61/62、+BurnTime/CookTime)、
   `Hopper`(154)、`Cauldron`(117、+BrewTime)、`MobSpawner`(52)。
   Sign / Skull / RecordPlayer / Dispenser など他の全型は従来どおり拒否
   （メッセージを型名入り改善: 「…was not produced by this exporter」）。
2. **ブロック⇔タイルの相互検証**: タイル位置のブロックが期待 ID と一致しない
   場合は拒否（誤った位置へのアイテム紐付けを防止）。MobSpawner は
   `EntityId` が `dungeon_spawner_entity_id(x,y,z)` の導出値と一致し、
   Items を持たないこと要求。スロット境界・重複スロット・重複位置は
   `legacy_inventory_nbt::validate_tiles`（容量テーブル）で既存の検証を再利用。
   既知フィールド以外の extra（タイル/アイテムとも）は拒否。
3. **復元先はネイティブ サイドカー**: Chests/Furnaces/Hoppers/Brewers の JSON を
   宛先 IRW と同じ場所（`with_extension("<kind>.json")`）に生成。空のストアは
   ファイルを作らない（タイルなしスナップショットは従来の出力と同一形）。
   スポナー タイルは**検証後に破棄** — IRW ではブロック 52 が権威で、クールダウンは
   エクスポート時点でも永続化されていない（export 側契約と対）。
4. **ルートの再配布（dupe）防止**: 復元された Chest 座標はすべて
   `generated_claimed` にマーク（新規 `Chests::staged_claim`）。手続き生成の
   ルート初期化が「空のはずの」復元済みチェストにアイテムを補充する経路を
   封じる。非生成座標のクレームは無害（クレームは生成ルート初期化時のみ参照）。
5. **Furnace の burn_total**: 1.7.10 は残り燃焼チックのみ永続化するため、
   インポート時は `burn_total = BurnTime(残り)` に正規化
   （ストア不変式 `burn_left <= burn_total` を維持。再投入まで進捗バーは縮む）。
6. **公開順序（all-or-nothing）**: 全リージョンをメモリ上で検証し終えてから
   (a) サイドカー → (b) `world.save_new()` の順に公開。世界ファイルが唯一の
   commit 指標で、中断時はリトライが同一バイトを再書込みして完了する。
   既存サイドカーとは**バイト同一の場合のみ再使用**し、内容が異なる場合は拒否、
   ディレクトリ/特殊ファイルも拒否（`write_sidecar`）。
7. **配置権限との分離**: インポート ブロックホワイトリストを
   `world::is_importable = is_placeable ∪ {52, 61, 62}` として新設。
   スポナー（worldgen 生成）とカマド（サイドカー契約）は「配置は不可だが
   IRW 世界に存在し得る」ため、スナップショット受け入れ側だけ広げた。
   **ライブ配置ゲートは `is_placeable` のまま無変更**（テストで不変を確認）。
8. **CLI**: `--import-anvil` の報告に復元サイドカー数を追加
   （`(... , N container sidecars)`）。

## 3. 変更ファイル

- `apps/vanilla-server/src/anvil_import.rs` — `Restored` 収集、`absorb_tile`、
  `publish_containers`/`write_sidecar`、`import` が `(列数, 編集列数, サイドカー数)` を
  返す。エラーメッセージにブロック ID/座標を追加（診断性）。
- `apps/vanilla-server/src/chests.rs` — `Chests::staged_claim`（新規・検証済み）。
- `apps/vanilla-server/src/world.rs` — `is_importable`（新規）+ ホワイトリスト不変テスト。
- `apps/vanilla-server/src/main.rs` — インポート報告文のみ。

## 4. テスト（新規 5 本、`anvil_import::tests` / `world::tests`）

1. `container_and_spawner_tiles_roundtrip_into_native_sidecars` —
   チェスト/トラップチェスト/燃焼中カマド/ホッパー/精錬台/スポナーを含む
   世界を `export_with_storage` → `import` し、サイドカーの内容・燃焼/調理値・
   クレーム・ブロック 52 を照合（往復 PASS）。
2. `foreign_or_mismatched_tile_entities_are_rejected` — Sign 型拒否、ブロック
   不一致、容量外スロット、EntityId 不一致スポナー、未知 extra、すべて拒否。
3. `matching_tiles_decode_into_the_restored_maps` — 正しい Chest/MobSpawner
   ペアは受理され、スポナーはサイドカーを作らないこと。
4. `sidecar_publishing_only_repeats_identical_retries` — 再試行は同一バイトのみ
   再使用、別内容・ディレクトリは拒否。
5. `import_whitelist_adds_generated_state_without_granting_placement` —
   `is_importable` の拡大が配置側を拡大しないこと。

## 5. ゲート結果（ローカルのみ / GitHub Actions Rust CI は方針上 未実行）

- `cargo fmt --all -- --check`: **PASS**
- `cargo test --workspace --all-targets --no-fail-fast`: （下記 §5.1 実測値）
- `cargo clippy --workspace --all-targets -- -D warnings`: （下記 §5.1 実測値）
- 実機 in-game（エクスポート→インポート→コンテナ開封のクライアント確認）:
  **NOT_RUN**（#573 実機ゲートと同一理由）。

### 5.1 実測値（2026-12-14、track-c worktree）

- `cargo fmt --all -- --check`: **PASS**
- `cargo test --workspace --all-targets --no-fail-fast`: **PASS**
  （91 ターゲット・1,606 passed / 0 failed、ローカル実行）
- `cargo clippy --workspace --all-targets -- -D warnings`: **PASS**
- GitHub Actions Rust CI: 方針上 **未実行**（NOT_RUN。ローカル記録のみ）。

## 6. 非対象（次単位）

- Entities / TileTicks の復元（引き続き全面拒否。Mob は `flat.mobs.json`、
  実体はサーバー側生成が権威）。
- Sign / Skull / RecordPlayer など IRW にネイティブ equivalent のない TileEntity
  （docs/46 §50 の skull ノートと同一理由）。
- FS16（Anvil 主保存昇格）— docs/17 ゲート条件充足後の別トラック。
