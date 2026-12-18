# 58. 配置テーブル訂正 — トリップワイヤーフック 407 誤識別 (2026-12-18)

基準: `origin/main @ 985d34e6`。対象 PR `pr/placement-407-correction`。
方針 (Rust-only / GitHub Actions Rust CI 不使用 / PR+FF push / ライブ 25565・
本番ワールド非接触 / 実クライアント未検証は NOT_RUN) は遵守。

## 1. 誤りの発端

`9add38ab` (placement: tighten item->block conversion to the 1.7.10 registry) は
raw-id フォールバックを締約する際、`placement_block_for` に

```rust
407 => 131, // tripwire hook -> tripwire source
```

を追加した。**これは誤識別**である。Java Edition 1.7.10 のアイテム/ブロック
ID テーブル (権威: minecraft-data `data/pc/1.7`、docs/57 §3 と同じ出典) では:

| ID | 1.7.10 名前 | 実体 |
|---|---|---|
| 131 | `tripwire_hook` | トリップワイヤーフック。**ブロック ID と同一の自動 ItemBlock** |
| 401 | `fireworks` | ロケット花火 (非ブロックアイテム) |
| 407 | `tnt_minecart` | TNT トロッコ (乗り物、非ブロックアイテム) |

つまりフックのアイテム ID は 131 であり、407 でも 401 でもない。
`9add38ab` は「407 がフックである」という前提でマッピングを作り、add102 も
その前提で `407 -> 131` の受理をアサートしていた。docs/57 §5 の
「tripwire フック 407⇒131 を追加」の記述も同じ誤りを継承していた。

影響: 407 (TNT トロッコ) を手に右クリックするとフックが生成され、407 は
スポーンエッグ級の「アイテムに化けたブロック mint」経路に乗っていた。
逆に本来のフック 131 はマッピング表には無く、締約後の raw-id 分岐で
初めて置ける状態だった (挙動は正しいが表の注釈が嘘)。

## 2. 訂正内容 (製品)

`apps/vanilla-server/src/main.rs`:

- `placement_block_for` から `407 => 131` を**削除**。
- 407・401 はフォールバックで自己 ID を返し、`world::is_placeable` ゲートで
  拒否 → 既存の可視 air resync になる (287 と同じ扱い)。131 は
  `world.rs::is_placeable` の 1.7.10 配置可能表に含まれるため、raw-id
  分岐で自己配置 (vanilla ItemBlock  semantics と一致)。
- 壁面限定ルールは本番ゲート側 (配置条件の `(block_id != 131 ||
  (2..=5).contains(&face))` + `World::can_support`) に既にあり、純関数には
  置かない。方角メタ (0=S/1=W/2=N/3=E) の既存分岐もそのままで正しい。
- 関数 doc は「フックは ItemBlock 131・407 は TNT トロッコ・401 は花火で
  いずれもフック化してはならない (docs/58)」に更新。

## 3. 訂正内容 (テスト)

- ユニット (`legacy_placement_orientation_tests`): 受理表から `(407,0,131)` を
  削除し、`131 -> 131` の自己配置受理と `407`/`401` の非配置
  (`is_placeable` 拒否) をアサート。拒否セットに 401・407 を追加。
- wire (`add102_placeable_item_matrix_wire.rs`): フック壁テストを
  `creative_give 131` + 東面クリックに変更し、ブロック 131 と方角メタ 3
  (東面 = vanilla `BlockTripwireHook` の outward face 3) をアサート。
  拒否ループに 407・401 を追加 (air resync 確認)。

## 3.5 権威テーブルによる裏取り (2026-12-18 実測)

minecraft-data `data/pc/1.7/items.json` (raw.githubusercontent の
`PrismarineJS/minecraft-data` master を直接取得) で該当 ID を機械照合した実測値:

| ID | minecraft-data name | displayName |
|---|---|---|
| 131 | `tripwire_hook` | Tripwire Hook |
| 287 | `string` | String |
| 401 | `fireworks` | Firework Rocket |
| 402 | `firework_charge` | Firework Star |
| 404 | `comparator` | Redstone Comparator |
| 406 | `quartz` | Nether Quartz |
| 407 | `tnt_minecart` | Minecart with TNT |
| 408 | `hopper_minecart` | Minecart with Hopper |

本訂正 (131 受理・407/401 拒否) はこの表と完全一致。

### 並列ブランチ警告: `pr/placement-table-strict-refuse` (`23c27c35`・PR #1397 は duplicate で close 済み)

同じ配置テーブル領域を書く並列セッションのブランチが「tripwire hook item
**401** now places block 131 (parity fix)」と主張し、add102 にも `401->131`
を固定しようとしていた。上記の実測により **401 はロケット花火**であり、
このブランチは docs/57 の 330/427 誤読に続く**第 3 の ID 誤読**を含める。
PR #1397 は本訂正の重複として **closed (duplicate of #1396)** 済みで、
リモートブランチも削除したため再統合の経路はない。今後この領域を扱う際は
minecraft-data 1.7 の名前照合 (docs/57 §3 と同じ出典) を必ず経ること。

## 4. docs/57 との整合

docs/57 §5・§7 の「407⇒131 を追加」記述は本レポート向けに訂正済み
(誤りを消さず、訂正先として docs/58 を明示)。docs/57 §3 の「鉄のドアは
330 (427 は 1.8+)」と同じ種類の**ID テーブル誤読の再発**であり、配置系
アイテムを扱う際は minecraft-data 1.7 の名前照合を必ず経ること。

## 5. 検証 (订正会话で全ゲート再实测済み)

订正会话 (starbed-3) で `906544a3` の内容をそのまま全ゲート再実行した実測値:

- `cargo fmt --all -- --check`: 通過 (exit 0・差分なし)。
- `cargo clippy --workspace --all-targets -- -D warnings`: 通過 (exit 0)。
- `cargo test --workspace --all-targets`: **全通過** (EXIT=0、全ターゲット合計
  **1632 件 PASS・失敗 0**。`legacy_placement_orientation_tests` 9/9、
  `add102_placeable_item_matrix_wire` 2/2 — 131 受理+東面 meta 3、
  407/401 の wire 拒否を含む)。
- `cargo build --release -p vanilla-server -p legacy-status-server`: 通過 (exit 0)。
- protocol-5 ウィンドウマトリクス (release バイナリ): **38 チェック / 38 PASS /
  0 FAIL** + 文書化済み乖離 2 (コマンドブロック stricter ポリシー、beacon
  レガシー 0x84 チャネル)。docs/57 §4 基準 (37 PASS + 3 乖離) から村人
  MC|TrList 移行 (`3144364e`) で 0x6A 乖離が消え改善、回帰なし。
- `python -m unittest test_language_policy test_verify_branch_prune_parity`
  (tools/): 9 tests OK (新規 Python 製品コードなし)。
- minecraft-data `data/pc/1.7/items.json` を订正会话でも再取得し、§3.5 の表を
  機械照合で再確認 (131 `tripwire_hook` / 401 `fireworks` / 407 `tnt_minecart`)。
- GitHub Actions Rust CI: 起動していない (方針遵守)。
- 実クライアント (無改造 1.7.10) でのフック配置目視: **NOT_RUN** (#573 方針)。
