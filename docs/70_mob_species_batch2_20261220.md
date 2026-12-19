# 70. Mob 6 種バッチ2 — Squid/Silverfish/Mooshroom/SnowMan/Bat/WitherSkeleton (2026-12-20)

基準: `origin/main @ 4ae34b3a` (#1416 落雷検証マージ後)。対象 PR `mob-species-batch2`。
方針 (Rust-only / GitHub Actions Rust CI 不使用 / PR+FF push / ライブ 25565・
本番ワールド非接触 / 実クライアント未検証は NOT_RUN / 1.8 以降の機能を持たせない) は遵守。

docs/62 (dead_code 4 種の検証・WitherBoss summon) に続く、docs/67 §8-3 の
「Mob 6 種」増分である。

## 1. 検証ソース (単一ミラーの注意)

デコンパイル 1.7.10 ソースは前回に引き続き第三者ミラー
`vmarchaud/Alkazia` (`1.7.10/Client/src/minecraft/net/minecraft/...`) を使用した。
このミラーには ambient パッケージ (EntityBat) が無いため、Bat のみ別ミラー
`Bukkit/mc-dev` の混淆前ソース (`EntityBat.java`) で検証した。**両ミラーとも
公式配布物ではなく単一ソース**である。docs/65 §8 と同じ前提・同じ留保。
取得ファイルは開発機 `%TEMP%\mc1710\` に保存 (リポジトリには入れない)。

## 2. ワイヤー検証 (spawn 0x0F の DataWatcher)

| 項目 | 実装 | 検証箇所 |
| --- | --- | --- |
| プロトコル ID: Squid 94 / Silverfish 60 / Mooshroom 96 / SnowMan 97 / Bat 65 | `Kind::protocol()` | `EntityList.addMapping` 各行 (Squid 94・Silverfish 60・Bat 65・Mooshroom は **`MushroomCow` 名前**で 96・SnowMan 97) |
| WitherSkeleton は Skeleton (51) の変種 | `Kind::WitherSkeleton.protocol() == 51` | `EntityList` に WitherSkeleton 名前は**存在しない**。`EntitySkeleton#setSkeletonType` L367-370 |
| skeleton type = byte index 13 (型 0) | spawn で `[13, 1]` を送信 | `EntitySkeleton#entityInit` の `datawatcher.addObject(13, Byte)`。型 1 のみ送信し、通常スケルトンの spawn はバイト不変 |
| 新 5 種に非既定 watcher 無し | spawn は型/帯電フラグを持たない | EntitySquid/Silverfish/Snowman/Bat の `entityInit` に追加 watcher 無し (Bat の sleeping flag byte 16 は既定 0 = 起きている飛び状態なので送信省略 = vanilla の wire 既定と同値) |
| NBT `SkeletonType` (byte) | `/summon Skeleton ... {SkeletonType:n}` | `EntitySkeleton#readEntityFromNBT` L389-392 / `write` L404 |

## 3. ステータス・ドロップ検証

| 種 | HP | サイズ (half×height) | ドロップ | 検証箇所 |
| --- | --- | --- | --- | --- |
| Squid | 10 | 0.475 × 0.95 | ink sac (dye 351/damage 0) 1-3 | `applyEntityAttributes` L51・`setSize` L44・`dropFewItems` L103-109 (`rand.nextInt(3+looting)+1`) |
| Silverfish | 8 | 0.15 × 0.7 | なし | L32-37 (maxHealth 8・attackDamage 1)。`dropFewItems` 無し |
| Mooshroom | 10 | 0.55 × 1.4 | beef 363 1-3 + leather 334 0-2 (牛と同一) | `EntityMooshroom extends EntityCow` でオーバーライド無し |
| SnowMan | **4** | 0.2 × 1.8 | snowball 332 **0-15** | `applyEntityAttributes` L49 (4.0D)・`setSize` L29・`dropFewItems` L95-102 (`rand.nextInt(16)` 個を 1 個ずつ) |
| Bat | 6 | 0.25 × 0.9 | なし | mc-dev `maxHealth 6.0D`・`setSize(0.5F, 0.9F)` |
| WitherSkeleton | 20 | 0.36 × 2.34 | bone 352 0-2 + coal 263 (1/3 確率で 1 個) | `setSize(0.72F, 2.34F)` L374 (type 1)。骨・石炭は `EntitySkeleton#dropFewItems` |

与ダメージは既存の spider=2 パターンに合わせ silverfish=1 (検証済みの
attackDamage 1.0D)、wither skeleton=2 (bow 無し type-1 の基本値。後述)。

## 4. 挙動検証と実装

- **WitherSkeleton melee**: `EntitySkeleton#attackEntityAsMob` L112-118 —
  命中時 `PotionEffect(Potion.wither.id /*20*/, 200)` を**難易度に関係なく**
  付与。`pending_target_effects` に (20, 200) を積んで 0x1D で配信 (cave spider
  poison と同じ経路)。
- **太陽火炎非耐性→耐性**: `setSkeletonType` L370 `isImmuneToFire = type==1`。
  本サーバの日焼けどころは `Kind::Zombie | Kind::Skeleton` のみなので、
  別 Kind 化により自動的に燃えない (テストで制御群と共確認)。
- **Mooshroom bowl→stew**: `EntityMooshroom#interact` — held が bowl (281) なら
  mushroom stew (282) に置換 (スタック時は空きスロットが必要、無ければ無効果)。
  既存 `Inventory::exchange_one_held` が vanilla と同一の原子的置換。
- **Mooshroom + bucket**: bowl/shears でなければ `super.interact` = EntityCow の
  搾乳に通る。`can_milk` を Cow に加え Mooshroom も受理。
- **Mooshroom shears**: 1.7.10 のこの処理は**死亡変換** — mooshroom を消し
  (setDead)、同一位置・**同一現在 HP** の牛を新生成、red mushroom (block item 40)
  を 5 個スポーン、shears 耐久 -1。`shear_mooshroom` + main.rs の C02 経路で実装
  (mob 差分は落雷の豚変換と同じく broadcast 前に `creatures.save`)。
  ※ 1.8 の「sheared mooshroom 状態」ではないことに注意 (1.7.10 は即牛化)。
- **Mooshroom breeding**: 牛の wheat (296) を継承。
- **カウント/ピースフル**: squid・mooshroom は animal budget、silverfish・
  wither skeleton は monster cap、bat は両方外 (ambient)。snow golem は
  iron golem と同じ「 constructed guardian」= peaceful_safe・cap 外・非敵対。
- **自然湧きテーブルは不変**: vanilla の squid 水中/MushroomIsland/Bat 暗所の
  自然湧きは本サーバの陸上決定論的スポーンモデルに載せない (既存ロール列を
  動かさないための設計判断)。5 種は summon 専用 (spawner は既存の
  `SPAWNER_ENTITY_IDS` 4 種のまま)。

## 5. 記録された逸脱 (vanilla と異なる — 意図的)

1. **Bat**: 天井での Sleep/Hang AI (DataWatcher byte 16 の bit 0) と ambient
   洞穴スポーン無し。常時飛行 wander のみ。watcher は既定 0 で wire 上は
   vanilla の起きて飛ぶ蝙蝠と同値。
2. **Squid**: 水中移動/陸上息苦しみダメージ/自然水中スポーン無し。summon のみ。
3. **Silverfish**: infested block・被弾時の群れ湧き (`summonInfestants`) 無し。
   melee (1 point) のみ。
4. **SnowMan**: snowball 遠隔攻撃 (IRangedAttackMob・L108) は mob-vs-mob 戦闘が
   無い本エンジンでは不打通。雨/高気温融解・水中溺水ダメージ・snow layer
   足跡無し。summon のみの非敵対守衛。
5. **WitherSkeleton**: 自然ネザースポーン (onSpawnWithEgg: 石剣・attackDamage
   **4.0**・melee AI) と弓所持時の火矢 (`attackEntityWithRangedAttack` L347-349
   `setFire(100)`)、石剣のスポーン装備は対象外。`/summon Skeleton
   {SkeletonType:1}` は剣を持たない type-1 と一致 (melee 2 + wither 200t)。
6. **経験値**: 既存エンジン簡略化 (passive=2/hostile=5) のまま。種別 vanilla 値
   (例 squid 1-3) とは個別一致しない — 既存挙動の変更は本 PR の範囲外。
7. **Brown mooshroom** (1.8+) は引き続き恒久的に対象外。

## 6. summon 名 (EntityList 準拠)

`Squid` / `Silverfish` / `MushroomCow` / `SnowMan` / `Bat` を新規受理。
`Mooshroom` と `WitherSkeleton` は 1.7.10 の登録名ではないため**拒否**
(wither skeleton は `Skeleton` + `{SkeletonType:1}` で召喚)。
`SkeletonType` は schema 上 0/1 のみを受理し、それ以外はエラー
(Profession と同じ規律)。他エンティティに付けた場合は vanilla 同様に無視。

## 7. 永続化

`Kind` の serde 文字列に 6 変種が増えるだけ (既存フィールド不変・`.irw` 形式
不変)。旧ワールドは影響なし。変換で生まれた牛は新 ID の通常 Mob として保存。

## 8. 品質ゲート

| ゲート | 結果 |
| --- | --- |
| `cargo fmt --all -- --check` | EXIT=0 |
| `cargo clippy --workspace --all-targets -- -D warnings` | EXIT=0 |
| `python tools/test_language_policy.py` | OK (2 tests) |
| `cargo test --workspace --all-targets` | 下記 §8.1 |
| release build (vanilla-server / legacy-status-server) | 下記 §8.1 |
| 実機 (#573) | **NOT_RUN** |

### 8.1 実行結果 (2026-12-20、rebase 後ツリー `dd79d5e5` 由来)

| 実行 | 結果 |
| --- | --- |
| `cargo test --workspace --all-targets` | **1702 passed / 94 suites / 0 failed / 1 ignored / EXIT=0** |
| `cargo build --release -p vanilla-server -p legacy-status-server` | EXIT=0 |
| 取りこぼし `vanilla-server.exe` | 0 |

内訳: 直近台帳 baseline 1685 (docs/67 §9) + #1417 (C4x-3) が追加した 7 本
(adopt/snapshot/e2e) + 本 PR の 11 本 (mobs 10 + commands 1) = 1702。
`test result: FAILED` は 0 行。fmt/clippy/language policy は再実行して全て
EXIT=0 (docs/70 §8 表)。Actions Rust CI は方針により不使用。
