# Minecraft Java Edition 1.7.10 command support

Commands here target **Java 1.7.10 (Protocol 5)**, not the latest Java/Bedrock syntax.
Modern commands such as `/fill`, `/execute`, `/locate`, `/title` and `/worldborder` were not in 1.7.10.

References:
- Official Minecraft command overview: https://www.minecraft.net/en-us/article/minecraft-commands
- Minecraft Wiki command history (version checks): https://minecraft.wiki/w/Commands

## In-game commands

All players: `/help`, `/?`, `/list`, `/me <action>`,
`/tell <player> <message>` (aliases `/msg`, `/w`).
Chat permissions and existing per-session spam limits also apply to `/me` and private messages.
Private messages are delivered to the target only (and echoed to the sender).

**Verified OP only (online-mode):**
- Level 2+: `/time set <ticks|day|night>`, `/time add <ticks>`, `/time query daytime`,
  `/weather <clear|rain|thunder>`, legacy `/weather set <...>`, `/toggledownfall`,
  `/tp <x> <y> <z>`, `/tp <player> <x> <y> <z>` (also `/teleport`),
  `/gamemode <survival|creative|0|1> [player]`,
  `/give <player> <item|numeric-id> [amount=1] [data=0]`
- Level 3+: existing `/kick`, `/ban`, `/pardon`, `/ban-ip` and related actions
- Level 4: existing `/op`, `/deop`, `/save`, `/permission`

Numeric and `~`-relative teleport coordinates are supported. Coordinates must stay
within the server's validated world bounds. Hardcore mode rejects gamemode changes.
Give supports up to 64 items per call (including splitting unstackable items), checks
legacy item/data validity, and rejects full inventories rather than dropping or duplicating items.
A subset of common `minecraft:` item names is supported; all supported vanilla numeric
IDs remain available. Full registry coverage, arbitrary NBT and selector arguments are **not implemented**.

Offline-mode usernames are unverified and **cannot run OP commands**, even if
`/op` is issued from the host console. This is intentional security behavior.

## Host console

Console commands are prefixed by `/` and include `/help`, `/list`, `/say`, `/me`,
`/tell`, `/msg`, `/w`, `/give`, `/tp`, `/teleport`,
`/gamemode`, `/difficulty`, `/gamerule`, `/time`, `/weather`, `/toggledownfall`,
`/scoreboard`, `/save`, `/op`, `/deop`, `/kick`, `/ban`,
`/pardon`, `/whitelist`, `/permission`, and `/stop`, with existing
server-specific subsets for the larger admin commands.

All console commands remain audit logged; state-changing commands refuse execution
if the audit log is unavailable. Commands affecting a live player's inventory,
gamemode, or position are queued to that player's session thread.

## Verification

`cargo fmt --all -- --check`
`cargo test -p vanilla-server`
`cargo clippy --workspace --all-targets -- -D warnings`

Automated unit tests cover command parsing, permission bypass separation,
legacy time aliases, relative coordinate validation and give argument bounds.
For acceptance, test with **two vanilla 1.7.10 clients** and verify that
an offline-mode player gets permission denied for `/give`, `/tp`,
`/gamemode` regardless of their displayed username.

## Phase 2: /clear and /setblock

- `/clear [player] [item] [data=-1] [maxCount=-1]`: on a verified OP
  or as `/clear <player> ...` on the host console. No item means all normal
  player inventory items; Ender Chest and external storage remain untouched.
  `maxCount=0` is read-only counting. Writes are owned, saved and resynced
  by the target player's session.
- `/setblock <x> <y> <z> <block> [data=0] [replace|keep|destroy]`: accepts
  absolute coordinates from console; in-game OPs may use `~` offsets.
  This phase intentionally supports a curated whitelist of ordinary terrain
  blocks and numeric IDs only. It rejects overwriting existing TileEntities
  and blocks requiring live tile data. `destroy` drops the removed block the
  way a properly equipped harvest would (stone yields cobblestone, mature
  wheat yields wheat) plus the same deterministic bonus drops as survival
  mining; drops are staged before the world save and published only after
  it, so a failed command mints no items and a successful one loses none.
  Blocks with no harvest drop (glass, bedrock, fire) mint nothing.
  The world is saved before a Protocol 5 block-change packet
  reaches players in the same dimension.
- No target selectors such as `@a` or `@p` yet; name-only targets are used.

These limits prevent accidental inventory loss and incorrect 1.7.10 block NBT.

## Phase 3: /effect and /summon (Java 1.7.10)

- `/effect <player> <id|name> [seconds=30] [amplifier=0]`, and
  `/effect <player> clear`. Seconds `0` removes just that effect.
  Accepted IDs are `1` Speed, `2` Slowness, `6` instant Health, `7` instant Damage,
  `9` Nausea, `10` Regeneration, `15` Blindness, `16` Night Vision,
  `17` Hunger, `18` Weakness, `19` Poison, `20` Wither and `23` instant
  Saturation (1.7.10 ids per minecraft-data data/pc/1.7 effects.json:
  Slowness is 2 and Weakness is 18): these use the existing per-session status-effect clock and
  Protocol 5 add/remove packets. Health/Damage/Saturation apply once and
  are never stored; Regeneration, Poison and Wither tick on the server
  (poison floors at 1 HP, wither can kill); Nausea, Blindness, Night
  Vision, Slowness and Weakness are client-rendered from the same packet
  (Weakness has no server-side melee penalty yet). Durations are bounded to
  1200 seconds, amplifier to 0..3. The server does not persist effects on logout.
  Absorption, Resistance, Fire Resistance, Water Breathing, Invisibility and
  1.8+ particle visibility arguments are rejected.
- `/summon <entity> [x y z] [dataTag]`: supports 1.7.10 capitalized entity
  names such as `Zombie`, `Cow`, `Pig`, `Creeper`, `Skeleton`, and a selected
  list of other existing Mob types. Supports flat and natural Overworld
  worlds; world collision, capacity, Peaceful and position limits are enforced.
  Entities are saved before the spawn packet is broadcast. Commands from
  the host console require absolute coordinates; verified OP players can
  use `~` coordinates or omit the position. The optional `dataTag` is parsed
  with the full SNBT grammar (nested compounds, lists, typed arrays, `b/s/l/
  f/d` suffixes, quoted or bare strings with escapes), bounded against hostile
  input. The command then applies a pre-1.8 key schema: `CustomName:"name"`
  (DataWatcher string 2), `CustomNameVisible:1` and `NoAI:1`, each any 0/1
  integer tag. Unknown keys are refused rather than ignored, so a typo can
  never silently drop a tag. Bosses, other NBT payloads,
  selectors, and entities without existing AI are not yet supported.

These commands share the existing verified-OP level-2 gate and console audit log.

## Sequential command roadmap (#649): items 01 and 02

- **01 /enchant** `/enchant <player> <numericId> [level=1]` works from the
  host console and verified in-game OPs. IDs must be in the 1.7.10 registry;
  enchantability, compatibility, level ceilings and pre-existing enchants
  are validated using the same rules as anvil operations. Held-item NBT
  keeps unknown tags and prior damage; the target's own session stages
  the edit and saves the inventory **before** sending the Protocol 5 set-slot
  packet. No XP is charged for a command enchant.
- **02 /testforblock** `/testforblock <x> <y> <z> <block> [data=-1]`
  uses read-only authoritative world data. Data `-1` matches any
  metadata; values 0..15 match exactly. Players can specify `~`
  relative coordinates; console only accepts absolute coordinates.
  Query failure does not mutate world or inventory. Numeric ID and
  legacy name validation deliberately reject newer 1.8+ blocks.
- Neither command yet implements arbitrary target selectors, new
  blockstate syntax or command-block success-count integration.
- Planned ordered follow-up: https://github.com/RyuuzinnRaika/IndustrialRust1710/issues/649

## Roadmap item 03: /seed

- `/seed` displays the actual persisted IRW world generation seed to
  verified in-game OP level 2 or the host console. It uses the active
  world state, not an untrusted player packet or inferred default.
- Flat IRW1 worlds have no persisted seed. The command reports an error
  rather than showing a fictional value; the save format is not rewritten.
- Invalid or extra arguments are rejected. Tests cover both seeded and
  legacy flat worlds.

## Roadmap items 05–07: world spawn, player gamerule, player difficulty (Draft)

The following changes are implemented in a separate branch and **must not be
reported as merged or validated** until Rust tests, local release build,
native 1.7.10 sessions, and the prior item 04 are checked.

### 05 `/setworldspawn [x y z]`

- Present in Minecraft Java **1.7.2+**. `/setworldspawn` uses the verified
  level-2 OP's current Overworld block location. `/setworldspawn x y z`
  supports 1.7.10 `~` relative coordinates for in-game senders; console
  needs three absolute coordinates.
- No 1.16+ yaw argument or 1.13+ local `^` coordinates.
- The world spawn is stored as an atomic, bounded `.worldspawn.json`
  **IRW sidecar** beside the server's active world file; unlike native Anvil,
  IRW has no writable `level.dat` spawn metadata yet. The original save
  format remains unchanged.
- Save completes before a Protocol 5 **S05 Spawn Position (0x05)** packet is
  broadcast. New joins get the stored value, and default world-spawn
  respawns use it when a safe surface is available. Missing values retain
  legacy origin (0, surface, 0). Invalid/corrupt sidecars fail closed.
- Invalid positions, other dimensions, and malformed console forms are
  rejected. Existing explicit bed/command-spawn overrides are not changed.

### 06 `/gamerule <name> [true|false]` (in-game verified OP)

- OP level 2 can read/change the same authoritative rules as the host console:
  `doDaylightCycle`, `keepInventory`, `doMobSpawning`.
- Not-yet-implemented legacy rules are rejected rather than advertised as
  working. Only exact `true`/`false` accepted.
- Uses the same file-backed mutation helper as console; writes to disk
  before publishing the shared state, including the live daylight clock.

### 07 `/difficulty <0|1|2|3|peaceful|easy|normal|hard>`

- OP level 2 uses the same bounds, durable override, Mob lock and AtomicU8
  update as the console. Hardcore remains hard (3).
- Tick-side Vitals and Mob logic consult the live difficulty; on Protocol 5
  the difficulty in S01 Join Game and S07 Respawn reflects it on new
  join/respawn, not via an invented 1.8+ packet.
- `/difficulty query` is a host-console maintenance extension only, not
  advertised as a vanilla 1.7.10 client command.

Manual acceptance: restart and confirm each setting persists; compare
console and verified in-game OP behavior; test permission-denied in
offline-mode; reject malformed arguments, unknown gamerules, and non-finite
spawn coordinates; verify S05 spawn packets, compass behavior and survival
respawn with no bed; check hardcore lock and live Mob changes.

Sources: https://mcasset.cloud/1.7.10-pre4/assets/minecraft/lang/en_US.lang
and https://minecraft.wiki/w/Commands/setworldspawn

## Roadmap item 04: /spawnpoint (implementation PR; validation pending)

- Legacy 1.7.10 forms: `/spawnpoint`, `/spawnpoint <player>`,
  and `/spawnpoint <player> <x> <y> <z>`. OP level 2 or host console.
  All targets must be **online** and in the Overworld. No `@a` selectors
  or newer `angle` argument. For a named player with no coordinates, use
  that player's current block position. In-game `~` coordinates are
  relative to the authenticated command sender; console coordinates
  must be absolute.
- Reject unknown/malformed arguments, overflows, coordinates outside the
  1.7.10 world limits, unsafe spawn positions, and target sessions in the
  Nether/End. A clear two-block space with nearby support is required;
  this is a deliberate first-phase safety restriction.
- The target's **own session thread** persists its respawn coordinates
  in a versioned `.spawnpoint.json` sidecar beside its player `.dat`
  file, preserving online-mode UUID separation. The write uses a temporary
  file and rename before success is reported. Periodic movement saves,
  gamemode inventory swaps, and portal moves never overwrite the setting.
- On a survival death, a still-safe command-set spawn wins over an earlier
  bed spawn. A *new* successful bed use clears the explicit command override.
  Invalidated/obstructed command spawn points fall back to the normal
  world spawn (rather than spawning inside terrain). Console updates are
  audit-logged and queued like existing `/give` and `/enchant`.
- This does **not** alter the global world spawn / Protocol 5 compass
  spawn-position packet: `/setworldspawn` is separate roadmap item 05.

Manual acceptance (still required before merge): verify authenticated OP
and console commands; offline-mode impersonation fails OP permission;
survival death and respawn after a full restart; bed supersession;
missing/corrupt sidecar; /spawnpoint from/to Nether/End is refused;
stress repeated changes while players move; verify old player NBT is intact.

Version cross-check:
https://minecraft.wiki/w/Commands/spawnpoint
## Vanilla 1.7.10 Tab completion

Press **Tab** in the vanilla Java 1.7.10 chat/command input. The unmodified
client sends C14 `Tab Complete` (play/serverbound packet `0x14`), containing
one Minecraft string. The server responds on the same player connection
with S3A `Tab Complete` (play/clientbound packet `0x3A`): a VarInt
candidate count and that many Minecraft strings. **There is no Brigadier
transaction ID or modern command-tree packet in Protocol 5.**

Implemented suggestions:

- Command names, including `/help`, `/tell`, `/msg`, `/w`, and
  currently implemented verified-OP commands, filtered by required level.
- Currently online player usernames for private messages and supported
  target-player admin commands (no arbitrary offline name guessing).
- Existing 1.7.10 command arguments such as `/gamemode creative`,
  `/time set day`, `/weather rain`, `/summon Zombie`,
  bounded common legacy item/block names, and `~` for relative coordinates.
- Ordinary chat username completion, as supported by the vanilla client.

No server-side command executes on Tab. Completion cannot authorize
privileged actions: OP level is loaded for the **verified UUID** of the
current session; offline-mode users are never treated as OP by name.
No 1.8+ command suggestions (e.g. `/fill` or `/execute`).
The server caps requests at 256 characters and responses at 32 suggestions,
with deduplicated, deterministic ordering. The vanilla client owns
display/cycling/selection; no new GUI or mod is required.

Regression checks: Rust unit tests cover command names, OP isolation,
partial username matching, /spawnpoint targets, /setworldspawn,\n/gamerule, /difficulty arguments, invalid input, and the S3A
VarInt/string wire format. A native Protocol 5 TCP integration test sends
a real C14 and checks the S3A response, including that unauthorized
players cannot enumerate OP-only commands.

No GitHub Actions are required or invoked by this feature. For local acceptance,
run `cargo fmt --all -- --check`, `cargo test -p vanilla-server`,
`cargo clippy --workspace --all-targets -- -D warnings`, and verify the
actual Java 1.7.10 client's Tab suggestions on Windows.

Wire reference: https://prismarinejs.github.io/minecraft-data/protocol/pc/1.7/

