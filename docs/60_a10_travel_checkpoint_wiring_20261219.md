# A10 travel-checkpoint wiring and staged multi-dimension API audit (2026-12-19)

This change connects the last durable piece of A10 multi-dimension travel and
retires the stale `dead_code` staging markers around the rest.

## 1. Audit: what was actually still disconnected

`cargo check` with every staged `allow(dead_code)` marker removed leaves exactly
these unreachable items on `origin/main` @ `8190656b`:

| Staged item | Status after this change |
| --- | --- |
| `DimensionWorlds::resolve_portal` / `resolve_arrival` / `safe_arrival` / `destination` / `portal_target` / `portal_contact_ready` | already live (portal handler, `main.rs` movement path) — stale markers deleted |
| `Hub::add_in_dimension` / `change_dimension` / `participants_in_dimension` / `broadcast_in_dimension(_view)` | already live (join admission, portal, death respawn, per-dimension fanout) — stale markers deleted |
| `Hub::positions_in_dimension` | **removed**: zero callers anywhere; `participants_in_dimension` is the id-carrying superset |
| `Hub::add` (legacy single-world) | kept for tests with one honest `allow`; production joins go through `add_in_dimension` |
| `DimensionManager::load_or_create` | kept as the single-dimension tooling/test entry point with one honest `allow`; the live server intentionally uses `load_all`, which preflights all three dimensions before creating any file |
| `TravelCheckpoint` (+ `new` / `load` / `save`) | **now wired into the session layer** (this document) |
| `dimensions.rs` module-level `#![allow(dead_code)]` | removed; the module is lint-clean in the production build |

## 2. Durable travel intent (docs/33 acceptance case 8)

Cross-dimension transitions are committed by one atomic `player.dat`
temp+fsync+rename (position, vitals and dimension in a single NBT write), so
the *location* transition is already exactly-once. The checkpoint records the
**intent** around that commit so a crash window cannot produce a double
transfer:

1. `DimensionWorlds::begin_travel` writes
   `<dimension-root>/travel/<player-save-file>.json` (TravelCheckpoint v1)
   immediately **before** the first player-file write of the transition.
2. The transition commits (`inventory/experience/achievements`, then
   `player.dat`), switches the hub/world, sends `0x07 Respawn` and re-syncs
   chunks and position.
3. `DimensionWorlds::finish_travel` deletes the intent after the re-sync.
   A failure to delete is harmless (see 4).

Wired paths:

- Portal travel (movement handler): `begin_travel` → commit → `finish_travel`.
- Cross-dimension death respawn (Nether/End death → Overworld): same order;
  same-dimension deaths write no checkpoint.
- Login (`handle`): before admission, `recover_travel_checkpoint` consumes any
  leftover intent.

## 3. Recovery semantics — the checkpoint is never replayed

`recover_travel_checkpoint(player_path, admitted_dimension)` compares the
intent against the dimension that `player.dat` selects (`admitted`):

| Outcome | Meaning | Action |
| --- | --- | --- |
| `Absent` | no file | normal login |
| `Committed` | intent dimension == `player.dat` dimension | the transition committed before the crash; finalize (delete), resume normally |
| `Discarded` | intent dimension != `player.dat` dimension | the commit never landed; abandon the transfer, resume at the saved site |
| `Corrupt` | unparseable / oversized / substituted file | remove untrusted bytes, continue from `player.dat` |

No outcome ever teleports the player: `player.dat` is the sole authority, so
an expired or stale checkpoint cannot double-forward. That is exactly the
docs/33 case-8 pass condition ("失効したCheckpointで二重転送されず、復旧後の
状態が整合"); per the docs/33 merge condition the case-8 failure mitigation is
documented here.

The intent file lives under `<dimension-root>/travel/`, never inside
`DIM-1`/`DIM1`, so world-directory and journal checks stay scoped to world
data. Reads and writes reuse the hardened `TravelCheckpoint` loader/saver
(symlink refusal at every ancestor, size-bounded read, staging file with
`create_new`, fsync before rename).

## 4. Deliberate limits

- No TTL/nonce in the checkpoint format: since recovery never replays intent,
  expiry cannot create or prevent a transfer; the `.dat` comparison subsumes
  it. A leftover file (e.g. `finish_travel` hit a read-only mount) is consumed
  by the next login the same way.
- A crash *during* the intent write itself leaves at worst a missing intent;
  `player.dat` still decides everything.
- The `travel/` directory is created lazily by the first travel and is not
  backed up as world data (it is transient session bookkeeping, like `.tmp`
  staging files).

## 5. Verification (all local; GitHub Actions Rust CI not run per policy)

- `cargo fmt --all -- --check`: clean.
- `cargo clippy --workspace --all-targets -- -D warnings`: clean.
- `cargo build --release -p vanilla-server -p legacy-status-server`: clean.
- `cargo test --workspace --all-targets` on the rebased tree:
  **94 suites, 1640 passed, 0 failed, exit 0** (no `reg184` flake in this run;
  the session-lock suite passed under the normal schedule).
- Unit tests: `dimensions::` 26/26 pass (adds path-derivation,
  committed/stale/corrupt recovery and begin/finish lifecycle tests);
  `multiplayer::` 35/35 pass after the `positions_in_dimension` consolidation.
- New wire tests `apps/vanilla-server/tests/add103_travel_checkpoint_recovery.rs`
  (multiworld `--dimension-root`, protocol-5 wire):
  1. `add103_stale_travel_checkpoint_never_double_forwards` — Nether intent +
     Overworld `player.dat` → login stays Overworld and consumes the file.
  2. `add103_corrupt_travel_checkpoint_is_removed_and_login_continues`.
  3. `add103_crash_after_portal_commit_resumes_once_in_the_end` — builds and
     activates a client-made End portal, `kill` immediately after `0x07`,
     restarts on the same root and asserts a single resume in The End with no
     surviving intent.
- Real-client (#573) 1.7.10 verification: **NOT_RUN**.

## 6. Known flake addendum (folded in from the placement-407 session)

`reg184_second_process_cannot_rewrite_a_live_world_and_lock_is_released`
(`tests/session_lock_two_processes.rs`) failed once with "server failed
graceful shutdown: exit code: 1" in a full-suite run executed under heavy
concurrent CI-style load from parallel sessions, then passed three subsequent
runs (two isolated, one full-suite). The code path (session.lock handoff under
process contention) is timing-sensitive and untouched by dimension work.
Guidance: rerun it isolated before treating a failure as blocking.
