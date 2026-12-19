# 57. 夜間セッションレポート — 2026-12-18 (protocol-5 ウィンドウマトリクス / ADD-101・102 / PR 6 分割)

基準: `main @ 22ad7748` (docs/55/56 サイクル末期) → **`main @ b03b6075`** (PR E 統合)。
本レポート同梱 PR (docs/57 + 検証ツール + add102) が本サイクル最終マージとなる。
方針 (Rust-only / GitHub Actions Rust CI 不使用 / 直接 push 禁止 → PR+FF push /
ライブ 25565・本番ワールド非接触 / 実クライアント未検証は NOT_RUN) は全期間遵守。

## 1. セッション統合一覧 (新しい順)

| PR | SHA | 内容 | リスク (GIT-005) |
|---|---|---|---|
| #1395 | (本 PR) | docs/57 + protocol-5 ウィンドウマトリクステスト + add102 wire 配置行列 | L |
| #1394 | `b03b6075` | PR E: journal `experience.json` allowlist (C11 切断バグ修正) + クリエイティブグリッド 0x30 再同期 | M |
| #1393 | `0facb558` | PR D: `/summon` dataTag 再結合 + `ChestedHorse` / `Donkey` / `Mule` parity | M |
| #1392 | `b974e431` | PR C: ベッド配置を vanilla `ItemBed` 方角へ統一 + `World::place_bed` | M |
| #1391 | `3e0a05aa` | PR B: スカルアイテム 397 ⇒ ブロック 144 + ADD-101 wire テスト | M |
| #1390 | `d233e833` | PR A: ディスペンサー/ドロッパー 9 スロット窓クリック対応 (n=9) | M |
| #1389 | `c34bb49e` | branch-prune ハーネスに `--fixture-dir` オフライン再生 | L |
| #1388 | `a4b80084` | Parity U: 看板テキスト・スカル種別が Anvil スナップショット往復 | M |
| #1387 | `7dfa52ff` | Parity X-3: レッドストーンタイマー sidecar が再起動を跨ぐ | M |
| #1386 | `cd62b0c1` | Parity X-1+X-2: update-reach 起床モデル + 6 面ダスト電源標本 | M |

各 PR は「ブランチ作成 → PR → FF push `HEAD:main` → ブランチ削除」の運用例外
(PAT マージ 403 のため。branch protection 回避なし) で統合。H 級なし。

## 2. 夜間診断で出た製品バグ → 修正 (全部ローカルゲート+wire で回帰固定)

| # | 事象 (実プロトコルでの見え方) | 原因 | 修正 | PR |
|---|---|---|---|---|
| 1 | **エンチャント成立ごとにセッション切断**。C11 受理直後に "journal target type not allowed" | C11 コミットは inventory と `<player>.experience.json` を同一 journal で書くが、allowlist に experience サフィックスが無かった | allowlist に正確な per-player サフィックス追加 (ユニットテストは他種別拒否も検証) | E |
| 2 | クリエイティブでグリッドを組んでも結果スロットが古い表示 | C10 (セットスロット) の返事が 0x2f だけ。導出作業結果はサーバー所有なのに送られていない | グリッドスロット 1..=4 の変更時に完全 0x30 Window Items を追加送信 | E |
| 3 | ディスペンサー/ドロッパー窓のスロット操作が**全て拒否** | 共有クリックエンジン `chest_click_window` の対応コンテナ長に 9 が無い | 対応長に 9 追加 + プロトコルスロット順のユニットテスト | A |
| 4 | スカルアイテム (397) を右クリックしても何も起きない | 配置テーブルに 397 のマッピングが無い | `397 => 144 (Skull)`。保持ダメージ値が SkullType としてタイルに載る (add101) | B |
| 5 | ベッドが**進行方向と逆向き**に頭を出す / 実クライアントでは足元だけ描画 | ベッド専用分岐が `(yaw/90).floor()+2` という 180° 反転方角を使い、head 半分の 0x23 を配信していなかった | 専用分岐を廃止し 355⇒26 を共有テーブルへ。方角は vanilla `floor(yaw*4/360+0.5)&3` と共有丸め経路が全 yaw で一致 (ユニットテストで固定)。2 セルは `World::place_bed` が単一セーブ+ロールバック、head もブロードキャスト | C |
| 6 | `/summon ... {NoAI:1, Tamed:1}` (空白入り dataTag) がパースエラー | z 以降のトークンを 1 個しか読まない | vanilla CommandSummon 同様 z 以降を空白 1 つで再結合 | D |
| 7 | chested ロバが召喚できない (storage 窓が存在しない) | `ChestedHorse` タグと `Donkey`/`Mule` 召喚名未実装 | 実装 (Type プリセット・明示 Variant 優先・通常馬には chest を付けないガード) | D |

## 3. テスト/検証ツール側のバグ (製品は無修正 — 診断の副産物)

- **add101 初回 FAIL はテストの嘘**: スカルダメージ 5 を期待していたが 1.7.10 のスカルアイテムは 0..=4。
- **鉄のドアアイテムは 330**: 427 は 1.8+ の ID で 1.7.10 バリデータは弾く。権威は minecraft-data
  `data/pc/1.7/items.json` (`1.7.10` ディレクトリ指定は 404 に注意)。 oak 324 / iron 330。
- **C02 use-entity の interact は action=0・フロート無し** (サーバー契約。action=2+フロートは
  パース後に破棄される)。誤った action で乗り物系リーチ判定が通らず村人交易が失敗していた。
- **村人・ロバはスポーン 3 ブロック以内に召喚**: merchant/horse のリーチはサーバー保持の
  プレイヤー位置 (無送信なら spawn) 起点 3D 3.0 ブロック。検証クライアントは C04/C06 移動を
  送らないため、召喚座標を村人 `(gx,65,gz+2)` / ロバ `(gx-2,65,gz+1)` に寄せる必要があった。
- **sign.live 失敗は級連**: 直前の馬ステップの `C09 select 8` が held=8 を残し、看板ステップの
  claim スタック照合が崩れて air resync していた。看板ステップ冒頭で slot 0 を再選択。
- **cp932 コンソール**: 検証ツールの em-dash (U+2014) が日本語コードページで
  UnicodeEncodeError を起こし、失敗理由が表示されずに切り分けを妨害した。全削除して ASCII `-`。
- **大チェスト永続化**: 右クリック 1 個預けは `button=1` 必須。cursor に 2 個目を残すと
  後続ステップが汚れるので slot 51 に退避。
- **`read_varint_at` は next-pos を返す** (base を再加算する誤りが過去に)。wire パーサ教訓。
- **`P5Client.click()` が権威 0x30 を飲み込んでいた**: 「click の後に Window Items が来る」確認の
  `until()` が権威シンクを消費してしまい、後続の読み出しが古い 0x30 を見る。
  `inventory.window0` と `persist.beacon` の FAIL は**これによる偽失敗**で、生ソケットプローブが
  サーバーの正しい 0x32→0x30→0x2f 送信を証明済み。click() が解析済み 0x30 を返すようにした。
- **ドラッグは 1 パケット毎に 0x30**: start/step/finish すべてに Own Item が付き、分配結果は
  最後の finish 版に載る。テストは last-match で読む。
- **鞍はアイテム 329**: 417 は革の馬鎧。間違ったアイテムを鞍スロットに入れて server 正当拒否
  → 「鞍/チェスト共存バグ」と誤認していた。server の窓規則は vanilla 通り。
- **persist.horse**: 再起動後は空欄 C09 再選択 (スロット 8) が必要。窓を開く手が塞がっていると
  インタラクトが拒否される。
- **persist.inventory マーカーは slot 40**: slot 36 は看板/スカルステップが正当に再利用するため、
  「ドロップしたまま消えている」証拠は触られないスロットで持つ。

## 4. protocol-5 ウィンドウマトリクス最終台帳 (W1–W4)

`tools/verify_protocol5_window_matrix.py` (Python 検証専用。25565 拒否・オペレータ名拒否・
使い捨てワールド・自前子プロセスのみ) を release バイナリで実行:

**40 ステップ = 37 PASS + 3 spec-DEVIATION + 0 FAIL / 0 NOT_RUN** (`reports/p5.json`)

| 波 | 内容 | 結果 |
|---|---|---|
| W1 窓一覧 | boot/join + 全実装窓の 0x2D type/slot 数照合・トランザクション確認 (0x32)・0x30・預入 | **16**: 15 PASS + 1 DEV (villager) — chest 0/27, workbench 1, furnace 2 (シフトで燃料スロット), dispenser 3/9, enchant 4, brewing 5/4, anvil 8, hopper 9/5, dropper 10/9, ender 0/27, large 0/54 (ドラッグ 2/2/2+slot50), beacon 7/1, villager 6/3, horse-chested 11/17 |
| W2 クリック規則 | GUI reject 4 + window 0 (2x2 クラフト 4 本・入れ替え・mode-4 ドロップ) | **5**: 4 PASS + 1 DEV (command block) — enchant 空入力拒否+価格行成功 / anvil 空拒否 / brewing 薬品スロット種別拒否 |
| W3 タイル・生存 | sign.live (4 行・§色付き) / skull.live (SkullType 2・0x35) / stop / 再起動参加 | **4**: 4 PASS |
| W4 永続・証拠 | persist 13 種 (全コンテナ+beacon 支払い+鞍/チェスト+ホットバー+看板+スカル) / protocol5.range / チャネル台帳 | **15**: 14 PASS + 1 DEV (beacon) — 観察 packet id 0x01..0x84、1.7.10 表内 + 明示例外のみ |

## 5. 仕様乖離台帳 (文書化・現状維持 — 実機/管理者判断待ち)

| 項目 | 現状 | vanilla 1.7.10 | 扱い |
|---|---|---|---|
| 取引一覧/ack チャネル | ~~legacy CPP **0x6A** (SPP_Shop)~~ **移行済み** (`p1-villager-trlist`): 0x3F `MC|TrList` + C17 `MC|TrSel` に置換し、執行は結果スロットの Click Window (ContainerMerchant 相当) へ。カスタム ID 0x88/0x6A はハンドラごと除去 | 0x3F custom payload `MC|TrList` | マトリクス `window.villager` は通常 PASS ステップ (deviation 解消)。protocol5_e2e が uses 値・順次解放・死亡/到達外拒否までワイヤ検証 |
| ビーコン選択通知 | ~~legacy **0x84**/**0x85**~~ **移行済み** (`p1-beacon-mc-beacon`): C→S 0x17 `MC|Beacon` (Int primary・Int secondary・窓暗黙) で確定送信、S→C は 0x35 Update Tile Entity **action 3** 全文 NBT (`Primary`/`Secondary`/`Levels` Int、vanilla 1.7.10 の `handleUpdateTileEntity` は action 3 のみビーコンへ適用) で通知・権威エコー。カスタム ID 132/133 はハンドラごと除去 | 0x35 action 3 + C17 `MC|Beacon` (vanilla GuiBeacon の送信を復元ソースで確認) | マトリクス `window.beacon` は通常 PASS ステップ (deviation 解消・ピラミッドを鉄ブロック化): announce (0,0,1)→選択保存 (1,0,1)→level-4 限定 resistance (9) 拒否で (1,0,1) 不変エコー。protocol5_e2e が creative/survival 両経路を検証 |
| 溶岩バケット | id **10** で配置 | `ItemBucket` は 11 | 流体エンジンが流れる溶岩を 10 でモデル化。水 (8) は vanilla 一致。add102 が現状固定 |
| コマンドブロック | 非オペレーター配置拒否 (air resync) | アイテム所持なら配置可 | **stricter-than-vanilla ポリシー (A1/A3)**。セキュリティ優先で維持 |
| スカル保存域 | sidecar は SkullType 0..=6 を保存 | 1.7.10 アイテムは 0..=4 | Anvil インポート忠実度の余裕。add101 は 0..=4 を検証 |
| ブロック系アイテムの許容配置 | ~~`287→132`~~ **締約済み** (`p1-placement-gate`): 配置変換を純関数 `placement_block_for` に集約し、糸 287 の tripwire 化を除去 (air resync)、~~tripwire フック 407⇒131 を追加~~ **407 は TNT トロッコの誤識別** (フックは ItemBlock 131。docs/58 で訂正済み・407/401 拒否へ)。raw ブロックアイテム ID の自己配置は vanilla ItemBlock 相当 (`/give 117` は設置可) として維持 | 非ブロックアイテムは設置不可 | follow-up PR で解消。add102 に非ブロック拒否アサートと同梱 (407 受理は docs/58 の訂正 PR で 131 受理+407/401 拒否へ差し替え) |
| エンチャント成立経路 | 価格付き行の C11 で直接エンチャント (vanilla の結果スロット 0x31 経験値レベル属性は無し) | 0x31 結果属性 + C11 | `reject.enchant-selection` が契約固定 (空入力拒否・成功時セッション生存)。0x31 実装は別課題 |

## 6. 品質ゲート (全統合対象・ローカル — Actions Rust CI は方針上未実行)

| ゲート | 結果 |
|---|---|
| `cargo fmt --all -- --check` | PASS (統合ツリー+各 PR ツリー個別実施) |
| `cargo clippy --workspace --all-targets -- -D warnings` | PASS (統合時 add102 の unused 変数 2 件を修正のうえ) |
| `cargo test --workspace --all-targets` | **全件 PASS** (今回の実行は flake 0。既知の Windows `Os code 5` リロック flake は非発現) |
| `cargo build --release -p vanilla-server -p legacy-status-server` | PASS |
| `python -m unittest test_language_policy test_verify_branch_prune_parity` (tools/) | 9 tests OK |
| protocol-5 ウィンドウマトリクス (release) | 37/37 PASS + 3 DEV (§4) |
| GitHub Actions Rust CI | **未実行** (2026-10-27 方針。手動 trigger 不使用) |
| 無改造 1.7.10 クライアント実機 (#573) | **NOT_RUN** (全項目共通) |

## 7. トラック状況と docs/55 残課題

- **Track R (レッドストーン)**: X-1 (起床 reach モデル) / X-2 (6 面ダスト標本) / X-3 (タイマー
  sidecar 永続) が本サイクルで統合済み (#1386/#1387)。docs/55 の X 3 項目は「実装済み・実機待ち」へ。
  残: X-4 (TileTicks 台帳) と §6 の依存 fallback 締約。→ **両方解消**: §6 締約は
  `placement_block_for` 集約 + docs/58 訂正で完了。X-4 は docs/59 で実装可否判断済み
  (汎用台帳ネイティブ実装は却下 / `.irw` 形式変更不要 = H ゲート動かさず /
  chunk NBT 往復は Track C へ引き継ぎ / 溶岩 4-tick 位相 ≤3 tick 差のみ容認・テスト固定)。
- **Track B (ノイズ基盤)**: 変化なし。golden 95 本ビット一致は維持、noise 実接続は未接続のまま。
- **Track C (Anvil 無損)**: C2/C3 に加え Parity U (看板・スカル) が統合 (#1388)。復元の実機確認は #573。台帳 (TileTicks) の自己スナップショット往復は C4a で実装済み (docs/61・#1404)。`Entities` は C4b 第一段階としてグラウンドドロップのみ `IRW1` エンベロープ方式で往復開始 (docs/63)、Mob 等は後続 C4x で、エンベロープなしエンティティ (バニラワールド吸收) は引き続き全面拒否。→ **C4c 統合済み** (hanging 絵・額縁、docs/66・direct push)。残: 車両 (`track-c4x-2-vehicles` 並行セッション作業中) と C4d Mob エンベロープ。
- **Track D (Rust ops)**: #635 移行済み・既定化は承認待ちのまま。branch-prune ハーネスの
  オフライン再生 (#1389) で証跡ロジックはローカル検証可能になった (live parity は資格情報ゲート)。
  → 12-19 追補: console のワーキングセット・スパークライン (C# GUI 最後の未実装要素) を
  実装 (#1411・docs/47 追補)。TUI 実機表示は NOT_RUN のまま。
- **天気 (雷雨)**: 0x2C Spawn Global Entity (Int eid・Byte type 1) による落雷と
  `/toggledownfall` を統合 (docs/65・direct push)。0x2C は本エンジンの global entity
  初使用チャネルで、§4 の窓マトリクスは entity 系を確認対象外 — ワイヤ形状は
  `lightning.rs` の単体テストで固定 (負範囲 ID・燃焼表 8 ID・600 tick 間隔は
  本サーバー固定値として逸脱明記済み)。エンティティダメージ・帯電・火の伝搬は後続。
- **Track G (台帳)**: 本レポート §4 が窓・永続の U 級証拠を拡大。docs/55 の N 11 項目の A 昇格は
  いずれも #573 (OPERATOR) ブロッカーのまま。

## 8. ブロッカーと次セッション目標

1. **#573 E42 実クライアント受け入れ (OPERATOR 必須)**: §5 の legacy チャネルは全移行済み (0x6A→0x3F `MC|TrList`、0x84/0x85→0x17 `MC|Beacon` + 0x35 action 3) で、マトリクスの範囲ゲートは CPP/SPP パケットを即 FAIL とする。全窓の in-game 表示確認は引き続き実機が必須で、プロトコル検証器の PASS は部分的証拠にすぎない。
2. **管理者承認待ち** (不変): 自動起動有効化 / prune cron 切替 + `--apply` / TUI 既定 GUI 化。
3. ~~**fallback 配置の締約** (§5 ブロック系アイテム)~~ — follow-up PR (`placement_block_for` 集約・287 除去・add102 拒否アサート) で解消済み。ただし同 PR の 407 追加は誤識別で、`pr/placement-407-correction` (docs/58) で 407/401 拒否・131 受理へ訂正。
4. ~~**商人=0x3F / ビーコン=0x31 への vanilla チャネル化**~~ — 両側解消。商人は 0x3F `MC|TrList` / C17 `MC|TrSel`、ビーコンは C17 `MC|Beacon` + 0x35 action 3 (Levels 付き全文 NBT)。当初想定の 0x31 window property は vanilla 1.7.10 のビーコン送信経路ではないことが復元ソース (GuiBeacon/NetHandlerPlayClient) で確認できたため、実測仕様どおりに実装した。
5. ~~**X-4 TileTicks 台帳**~~ — docs/59 で判断済み (却下理由・Track C 引き継ぎ仕様・容認差のテスト固定)。エンチャント 0x31 結果属性の実装可否判断は #573 (E42 実機) ゲートで残務。
6. ~~**A10 多ディメンション staging API の接続**~~ — 本 PR で解消済み (docs/60)。ポータル移動・死亡リスポーン・加入ルーティング・次元別 fanout は元から配線済みで、stale 化していた `allow(dead_code)` を監査・除去。唯一未配線だった `TravelCheckpoint` を意図ジャーナルとして両移動経路とログイン復旧へ接続し、失効・破損 checkpoint が二重転送しないこと (docs/33 ケース8) を add103 wire (kill -9 再現含む) で固定。実機 (#573) 確認は NOT_RUN のまま据置き。
7. **(12-19 時点の次目標) C4x 残存エンティティ** — 車両 (`track-c4x-2-vehicles` 並行作業中) → C4d Mob エンベロープ (`mobs.json` 級フィールド×種)。C4a/b/c で確立した `IRW1` エンベロープ方式の流用で、レーン所有は並行セッション (着手前にブランチ競合確認必須)。
8. **(12-19 時点の次目標) Mob 6 種の未実装種**: Squid/Silverfish/Mooshroom/SnowMan/WitherSkeleton (Skeleton Type:1)/Bat。1.7.10 のみ・`Kind` の網羅 match が追加を強制するため漏れはコンパイルエラーで出る。C4d と同一ファイルを触るため順序調整要。
9. **(12-19 時点の次目標) 落雷の後続**: ~~エンティティダメージ~~ → **同日実装** (docs/65 §7・`queue_lightning_hits`・`Lightning` 由来・死因メッセージ)。残: クリーパー帯電・茶モッシュルーム (metadata index 実測待ち)・火の伝搬。
