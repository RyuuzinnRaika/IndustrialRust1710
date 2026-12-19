# 65. 雷雨の落雷 (0x2C) と /toggledownfall (2026-12-19)

## 1. 背景 — 天気スタックの実況状態

本 PR 以前に既に実装済みだったもの (台帳確認で実測):

- `clock.rs`: 決定論的天気状態機 (override 0=auto/1=clear/2=rain/3=thunder、
  auto は `day % 7 ∈ {2,3}` 雨・`day % 3==` の thunder 位相。override は
  クロックファイル byte 36 でクラッシュ跨ぎ永続)
- S2C 0x2B ChangeGameState: join 時送信 + live tick が状態変化を検知して
  reason 1/2 (雨開始/停止)・7 (rain level)・8 (thunder level) を配信
- World 側効果: 冷涼バイオームの雪層堆積・水面 freezing・雨による火消し
  (`world/ecology.rs`・`world/special.rs`、live tick が毎バッチ
  `set_raining/set_thundering` を同期済み)
- `/weather` (chat=level 2 / console、`query`/`set`)

残っていたギャップが本 PR の対象: **(a) 雷雨の視認できる落雷が皆無、
(b) vanilla の既存コマンド名 `/toggledownfall` が無い**。

## 2. 落雷 — `lightning.rs`

- **発火条件**: 雷雨 (`weather.1`) の間、overworld のみ (雪氷観測ゲートと
  同一方針)、自然 seed を持つワールドで、ワールドティックあたり
  `(tick + seed) % 600 == 0` → **30 秒に 1 落**。加えて **雷雨開始tick は
  必ず 1 落** (`storm_onset`)。嵐の幕開けに雷が落ちる挙動で、live の
  wire テストも 30 秒待ちなしで決定論的に書ける。
- **位置**: seed と tick からのみ決定 (SplitMix64 mix。リアルタイム/RNG
  エントロピー皆無 → 再起動で同一の嵐を再生)。spawn からチェビシェフ
  ±64 ブロック (view distance 5 chunk の内側なのでスポーン付近のプレーヤー
  に必ず視認される)。カラムの地表は `World::surface_height_at`。
- **ワイヤ (1.7.10 正確)**: S2C 0x2C Spawn Global Entity =
  `Int entity id (BE) + Byte type (1 = bolt) + Int x + Int y + Int z`、
  座標は 1/32 ブロック固定小数点 (`floor(coord*32)`; x/z はセル中心なので
  `x*32+16`)。S2CPacketSpawnGlobalEntity の writePacketData は type の直後
  に座標 3 個を書く (1.7.10/1.8.9 共通・MCP 実測)。**座標省略はクライアント
  のストリームを 12 バイト不足させて desync するため必須**。1.7.10 クライ
  アントは global entity を描画し雷音を再生後、自律的に破棄する (後続
  packet 不要)。
  - **エラータ (同日 hot-fix)**: 初回統合 (e165386f) は本文を
    `Int + Byte` の 5 バイトとしていた。単体テスト・e2e とも同じ誤った
    形状を固定していたためローカルゲートを素通りし、実クライアントでは
    雷雨の落雷ごとに接続が壊れるレベルの欠陥だった。正しい 17 バイト
    本文へ修正し (`lightning.rs bolt_event`)、単体テストは 17 バイト固定、
    e2e `native_1710_toggledownfall_and_thunder_lightning_bolt` は
    本文長 17・x/z ≡ 16 (mod 32)・y ≡ 0 (mod 32) を検証。
    教訓: ハーネスはフレーム単位で読むため本文セマンティクスの欠落を
    検出できない — ワイヤ形状は MCP ソース実測値で固定する。
- **ID**: 全エンジンストア (player 小正数 / mob・arrow・orb 正数 / drop
  1,000,000,001〜) が正範囲のみを割当てるため、落雷 ID は **負範囲**
  (`i32::MIN` からの単調割当) を使用 — 生存中の衝突があり得ない。
- **着火**: 地表が燃焼表 {5 planks, 17 log, 18 leaves, 35 wool, 46 TNT,
  47 bookshelf, 170 hay, 171 carpet} で直上が空気の場合のみ、その直上へ
  fire 51 (meta 0) を `update_and_save` (通常ジャーナル経路 = 永続)し、
  既存の 0x23 block update で配信。雨による消火は既存パイプラインが処理。

### 明記された逸脱 (docs/59 と同じ「検証できない数字は自分で固定」方針)

- 600 tick の間隔・±64 の半径・燃焼表は**本サーバーの固定ゲームプレイ値**。
  `World.updateWeather` の正確な確率/範囲/燃焼伝搬表は復元ソースが
  リポジトリに無いため再現主張しない。プロトコル・永続化層は 1.7.10 正確。
- ~~落雷は**エンティティへダメージを与えず**~~ → **同日 follow-up で実装**
  (§7、さらに §8 で実ソース検証)。エンティティダメージ + `Lightning` 由来 +
  死因メッセージ + クリーパー帯電 (byte 17) + 豚→Zombie Pigman 変換。
  茶モッシュルームは 1.8+ の機能のため対象外。
- 火の伝搬 (隣接燃焼) はエンジンに既存の火エンジンが無い為そのま
  ま (着火点のみ。既存の雨消火は効く)。

## 3. `/toggledownfall`

- chat (operator level 2 — `/weather` と同格) と console の両方に追加し、`command_completion::LEVEL_2` / `/help` (`COMMAND_GUIDE`)・`docs/34` も同期。
- `clock::toggle_downfall()` が共通状態遷移（降水があれば clear、無ければ rain）を提供し、既存の
  `weather_packets()` をハブへブロードキャスト (console 側は `/weather set`
  と同じく `save_ticks` で即時永続)。状態機の所有権は clock のまま。
  thunder 中に実行 → clear (vanilla と同じ「雨を消す」挙動)。

## 4. テスト

- `cadence_fires_deterministically_once_per_half_minute` — 3000tick 中に
  600 間隔でちょうど 5 落、同一 (seed,tick) は同一スケジュールを再生し、
  別 seed は位相がずれる。
- `storm_onset_opens_with_a_bolt_off_cadence` — 雷雨開始 tick は cadence
  外でも必ず落ち、直後の通常 tick は静か。
- `bolt_packet_matches_1_7_10_spawn_global_entity` — 0x2C の 17 バイト本文
  (`[-2147483648 BE, 1, x*32+16 BE, y*32 BE, z*32+16 BE]`) と負 ID 単調割当。
- `strike_ignites_flammable_surfaces_only` — 板材地表+直上空気 → fire 51 が
  永続保存される/石材地表は着火せず bolt のみ。
- `toggledownfall_flips_rain_and_clears_thunder` (`clock`) / `command_completion` `/tog` 補完・権限分離 / `native_1710_toggledownfall_and_thunder_lightning_bolt` (`protocol5_e2e`: `IRW3` シード世界で `/weather thunder` -> `0x2B`＋`0x2C` 負 ID 落雷 -> `/toggledownfall` 停止・再開)。
- 既存の天気回帰 (clock 永続・スノー/フリーズ・雨消火・0x2B 送信経路)
  は不変で緑。

## 5. 品質ゲート (ローカル。Actions Rust CI は方針上未実行)

| ゲート | 結果 |
| --- | --- |
| `cargo fmt --all -- --check` | **PASS** (exit 0) |
| `cargo clippy --workspace --all-targets -- -D warnings` | **PASS** (exit 0) |
| `cargo test --workspace --all-targets` | **PASS** (`1658 passed, 0 failed` / `94 suites`, `1 ignored`) |
| `cargo build --release -p vanilla-server -p legacy-status-server` | **PASS** (exit 0) |
| `tools/test_language_policy.py` | **PASS** (2 tests OK) |
| 実機 (#573) | **NOT_RUN** |

## 6. 運用メモ — worktree 分離

本 PR の実装中に並行エージェントが `track-impl-all` worktree へ C4c
(hanging entity) の WIP を同時投入し同一ツリーが編譯不能化したため、
本作業は専用 worktree `weather-lightning` へ分離して検証した。相手の
未コミット WIP は破壊せず stash@{0} と `%TEMP%\foreign-hanging-wip-20261219.patch`
に二重保存してある。

## 7. エンティティダメージ follow-up (2026-12-19)

落雷がエンティティを傷めるようにした (`Mobs::queue_lightning_hits`)。
**※本節の固定値と vanilla 解釈の一部は §8 の実ソース検証で差し替えられた
(2026-12-20)。下線取り消し箇所がエラータ対象。**

- ~~**被弾範囲 (固定値)**: struck セル中心から Chebyshev 水平 ≤ 3.5 ブロック、
  地表直上セルから鉛直 ≤ 2.5 ブロック (地上エンティティ向けの AABB 等価)。
  vanilla `EntityLightningBolt` の AABB expand(3,0,3) 相当だが復元ソースが
  無いため本サーバーの固定値として明記。~~ → **§8 で検証済み AABB に修正**
  (水平 ±3+半幅、鉛直 -3..+9)。
- **ダメージ**: 発生源では一律 5 (2.5 ハート)。プレイヤーは既存の
  blast ダメージきょうパイプライン (`pending_blast_damage`) に合流するため、
  **このサーバーの難易度スケーリングとアーマー減算がそのまま適用される**。
  ~~vanilla の lightningBolt は non-blockable (アーマー/難易度非適用) で、
  これは記録済みの逸脱~~ → **§8 検証でこの解釈は誤りと判明**: 1.7.10 の落雷
  ダメージは `DamageSource.inFire` で **アーマーは有効**。残る逸脱は
  難易度スケーリングのみ (vanilla の火ダメージは難易度非スケーリング)。
  帰属 (`DamageOrigin::Lightning`) と死因メッセージは正確なまま。
  ~~= 1.7.10 の death.attack.lightning 語彙~~ → このメッセージ自体は
  1.8+ の `death.attack.lightningBolt` 由来のサーバー作成語彙 (§8)。
  雷雨と爆発が同一 tick に当たれば従来どおり `Mixed` になる。
- **Mob の死後処理は爆殺と完全同一**: status 2/3・health metadata・ノックバック・
  death drop・slime 分裂・ライダー脱着・destroy。weather kill は XP orb を
  生成しない (非戦闘キル)。 MOB 状態は packet 配信前に save (TNT と同一順序、
  World → Mob ロック順を厳守)。
- **テスト**: 箱内のみ被弾 (辺縁 3.5 は内 / 4.0 と鉛直 3.0 は外・一律 5 ダメージ)、
  瀕死 Mob の死亡 + 羊の loot + XP orb なし、近接参加者に `Lightning` 由来の
  pending、遠方参加者 0、`DeathCause::Lightning` の code/メッセージ。
  (辺縁値は §8 の検証済み箱で書き換え済み)
- **据え置き**: ~~クリーパー帯電・茶モッシュルーム (metadata index 未検証 —
  0x2C エラータと同じ過ちを避けるため実測ソースが揃うまで保留)~~ →
  **§8 でクリーパー帯電・豚の変換を実装**。茶モッシュルームは **1.8 以降の
  機能**と判明したため 1.7.10 サーバーとして対象外 (未実装が正しい)。
  火の伝搬は引き続き後続。

## 8. 実ソース検証 follow-up (2026-12-20) — 検証済み 1.7.10 意味論

復元ソース不在だった落雷まわりの数値を、第三者の 1.7.10 逆コンパイルミラー
(`vmarchaud/Alkazia` の `1.7.10/Client/src/minecraft/net/minecraft/...`、
2026-12-19/20 取得) で検証し、固定値を実測値へ差し替えた。ミラー単一
ソースである点は残課題だが、クレパー帯電 index (17) は同一ファイル内 3 箇所
(`entityInit` / `getPowered` / NBT `powered`) + 1.8.9 Mojmap ソースと
相互一致し、その他はファイル全体を読み切って抽出した。

### 検証で確定した 1.7.10 の挙動と実装状態

| 項目 | 検証値 (1.7.10) | 本サーバー |
| --- | --- | --- |
| 被弾箱 | `EntityLightningBolt.onUpdate`: AABB `[x±3] × [y-3, y+9] × [z±3]` をエンティティ AABB と交差判定 (bolt 生存中毎 tick 収集) | **同一 AABB** (`lightning_reaches`。エンティティ半幅は `projectile_hitbox`、プレイヤー 0.3×1.8)。ダメージは 1 落 1 回に統合 (vanilla の毎 tick 収集は hurtResistantTime で実質吸収されるため結果同値) |
| 本体ダメージ | `Entity.onStruckByLightning` = `dealFireDamage(5)` → `DamageSource.inFire` (5 ダメージ・**アーマー有効**・火) + 着火 8 秒 | 一律 5 を共通キューへ (**アーマー適用 = vanilla と一致**)。難易度スケーリングが適用される = 逸脱。着火状態機は未実装 = 逸脱 (`DamageOrigin::Lightning` doc) |
| `DamageSource.lightningBolt` | **1.7.10 には存在しない** (inFire を使用) | 帰属専用 `Lightning` を維持。死因 "was struck by lightning" は 1.8+ 語彙の借用 = 記録済み逸脱 (vanilla なら火死読まれ) |
| クリーパー帯電 | `EntityCreeper.onStruckByLightning`: super 後 DataWatcher **byte 17** = 1。爆発は `explosionRadius * 2` | **実装**: 被弾生存クリーパーに `creeper_powered` (snapshot 永続 = vanilla NBT `powered` 相当) + 0x1C `[17,1,0x7f]` 配信 + spawn packet に `[17,1]` + 爆発 radius **6.0** (通常 3.0) |
| 豚の変換 | `EntityPig.onStruckByLightning`: **super を呼ばない** = ダメージ無し・loot 無し。その場で新 ID の Zombie Pigman を生成し豚は消滅 (鞍は継承しない。1.7.10 は金の剣を持たせる) | **実装** (位置・体力 20・新 ID・destroy+spawn・loot 無し)。金の剣は mob 装備機構が無く対象外 = 記録済み逸脱。エンティティ上限到達時は変換見合わせ (vanilla に上限なし) |
| 茶モッシュルーム | **1.7.10 では存在しない挙動** (1.8 で追加) | 実装せず (正) |
| 火の設置 | `doFireTick` && 難易度 NORMAL/HARD && chunk 読込済で、bolt 直上 + ランダム 4 点 (±1 各軸) の空気に `canPlaceBlockAt` なら fire | 従来どおり着火点 1 個・燃焼表 8 ID 固定 = 逸脱のまま (§2) |

### テスト (+4・書換 2)

- `lightning_strike_damages_mobs_inside_the_verified_box_only` — 牛で辺縁を
  実測: 水平 3.4 内 / 3.6 外、+6 被弾 / +9 外 (strict)、-4 (頭が交差) 被弾 / -5 外。
- `lightning_charges_surviving_creepers_and_doubles_their_blast` — 被弾クリーパー
  15 体力 + `[17,1,0x7f]` 配信 1 回 (再落雷で重複しない)、起爆 radius 6.0、
  無傷対照は 3.0 のまま。
- `lightning_converts_pigs_into_zombie_pigmen_without_damage` — 体力 1 の豚も
  無傷で変換 (新 ID・体力 20・同一位置)、loot/XP ゼロ、遠方の豚は無事。
- `charged_creepers_keep_their_aura_across_restarts` — save/reload で
  `creeper_powered` 保持、respawn packet に `[17,1]` (無帯電は出ない)。
- 既存の死亡/帰属テスト (羊の finisher・pending 由来・死因メッセージ) は
  検証済み箱でも緑のまま。
