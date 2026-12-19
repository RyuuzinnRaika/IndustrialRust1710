//! Thunderstorm lightning strikes for this server's weather cycle (docs/65).
//!
//! The weather state machine, the 0x2B rain/thunder levels and the world-side
//! effects (snow layers, freezing, rain extinguishing fire) already existed;
//! what was missing was the storm's visible strike. During thunder this
//! module places one deterministic bolt per fixed cadence into the loaded
//! spawn region and projects it as the exact Java 1.7.10 S2C
//! `Spawn Global Entity` packet (0x2C: Int entity id, Byte type 1, then
//! the Int x/y/z triple at 1/32-block fixed-point), which the 1.7.10
//! client renders and plays the thunder sound for. The original merged
//! body omitted the coordinate triple and desynced client streams; this
//! is the hot-fix (docs/65 errata).
//!
//! Deliberate, recorded deviations (docs/65): the strike cadence and the
//! flammable set are this server's pinned gameplay values, not a
//! bit-verified reproduction of `World.updateWeather` probabilities (the
//! decompiled source for those numbers is not in this repository, and the
//! protocol/persistence layers above them are 1.7.10-exact). A strike
//! damages entities through `Mobs::queue_lightning_hits` with the
//! verified 1.7.10 overrides (docs/65 §8): surviving creepers charge,
//! pigs become Zombie Pigmen; burning and the multi-tick re-strike model
//! stay unemulated.
use crate::multiplayer::Event;
use crate::world::World;
use std::io;
use std::path::Path;

/// One strike per this many world ticks while thundering: thirty seconds.
/// Bounded so a long storm shows roughly one bolt every half minute and an
/// idle world pays nothing.
const CADENCE_TICKS: u64 = 600;
/// Bolts stay within this Chebyshev radius of spawn. The default view
/// distance is five chunks, so 64 blocks is always inside the loaded region
/// of a player at spawn and the flash is actually visible.
const STRIKE_RADIUS: i32 = 64;
/// 1.7.10 flammable surfaces this server lets a strike ignite: planks, logs,
/// leaves, wool, TNT, bookshelf, hay bale, carpet. Ignition only lands on
/// top of one of these with air above, mirroring the fire column the 1.7.10
/// client already renders for `/setblock ... fire`.
const FLAMMABLE: [u16; 8] = [5, 17, 18, 35, 46, 47, 170, 171];

/// Per-world transient bolt id allocator. Every persisted or live entity
/// store in this engine allocates positive ids (players small and positive,
/// mobs/arrows/orbs positive, ground drops above one billion), so the
/// negative range is provably free. Bolts are display-only: the client
/// retires the global entity after its one-tick lifetime and no later
/// packet ever references the id again.
#[derive(Default)]
pub struct LightningState {
    next_id: i32,
}

impl LightningState {
    fn take_id(&mut self) -> i32 {
        if self.next_id == 0 {
            self.next_id = i32::MIN;
        }
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        id
    }
}

/// One strike's outward effects, already encoded for the session hub.
pub struct Strike {
    /// S2C 0x2C Spawn Global Entity (Int entity id, Byte type 1, Int x/y/z
    /// fixed-point at 1/32 block).
    pub bolt: Event,
    /// World cell the bolt struck (column x, surface y, column z). Callers
    /// use it for the entity-damage box (docs/65 follow-up).
    pub position: (i32, i32, i32),
    /// Cells that changed to fire and need the normal 0x23 block update.
    pub ignited: Vec<(i32, i32, i32)>,
}

/// SplitMix64 output mix: deterministic, seed- and tick-dependent, with no
/// real-time or OS entropy anywhere, so a restart replays the same storm.
fn mix(mut value: u64) -> u64 {
    value = value.wrapping_add(0x9E37_79B9_7F4A_7C15);
    value = (value ^ (value >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    value ^ (value >> 31)
}

/// The exact Java 1.7.10 Spawn Global Entity body for a lightning bolt:
/// big-endian Int entity id, Byte type 1, then Int x/y/z at 1/32-block
/// fixed-point (`floor(coord * 32)` — the MCP packet writes the coordinate
/// triple right after the type byte; a body without it desynchronizes the
/// client's stream). The triple is part of S2CPacketSpawnGlobalEntity in
/// both 1.7.10 and 1.8.9; the 1.7.10 entity id is a plain Int, not a VarInt.
fn bolt_event(entity_id: i32, x: i32, y: i32, z: i32) -> Event {
    let mut body = Vec::with_capacity(17);
    body.extend_from_slice(&entity_id.to_be_bytes());
    body.push(1);
    // Cell centres horizontally, the surface top vertically, in 1/32 blocks.
    body.extend_from_slice(&(x * 32 + 16).to_be_bytes());
    body.extend_from_slice(&(y * 32).to_be_bytes());
    body.extend_from_slice(&(z * 32 + 16).to_be_bytes());
    Event { id: 0x2c, body }
}

/// Advance the storm by one world tick. Returns `Ok(None)` on every tick
/// that is not a scheduled strike; a scheduled strike picks a deterministic
/// column, broadcasts nothing itself and reports what to publish. A column
/// without a natural surface is skipped without consuming the cadence slot
/// twice (the same tick never re-enters: callers run this once per tick).
/// `storm_onset` marks the tick thunder began: a storm always opens with a
/// bolt, which also keeps the live wire testable without waiting out a
/// half-minute cadence slot.
pub fn strike(
    world: &mut World,
    path: &Path,
    seed: u64,
    tick: u64,
    storm_onset: bool,
    state: &mut LightningState,
) -> io::Result<Option<Strike>> {
    if !(storm_onset || (tick.wrapping_add(seed)).rem_euclid(CADENCE_TICKS) == 0) {
        return Ok(None);
    }
    let spread = u64::from((STRIKE_RADIUS * 2 + 1) as u32);
    let roll = mix(seed ^ tick.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let x = (roll % spread) as i32 - STRIKE_RADIUS;
    let z = ((roll >> 32) % spread) as i32 - STRIKE_RADIUS;
    let Some(surface) = world.surface_height_at(x, z) else {
        return Ok(None);
    };
    let bolt = bolt_event(state.take_id(), x, surface + 1, z);
    // Ignite only a flammable surface with air directly above it, so fire
    // never replaces a block the player placed nor floats unsupported.
    let surface_id = world.get(x, surface, z) >> 4;
    let mut ignited = Vec::new();
    let ignitable = FLAMMABLE.contains(&surface_id) && world.get(x, surface + 1, z) >> 4 == 0;
    if ignitable && world.update_and_save(path, x, surface + 1, z, 51 << 4)? {
        ignited.push((x, surface + 1, z));
    }
    Ok(Some(Strike {
        bolt,
        position: (x, surface, z),
        ignited,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "ir1710-lightning-{name}-{}-{:?}.irw",
            std::process::id(),
            std::thread::current().id()
        ))
    }

    #[test]
    fn cadence_fires_deterministically_once_per_half_minute() {
        let path = temp("cadence");
        let _ = std::fs::remove_file(&path);
        let world = World::with_biomes(7);
        world.save(&path).unwrap();
        let mut state = LightningState::default();
        let mut world = World::load(&path).unwrap();
        let mut fired = Vec::new();
        for tick in 0..3_000 {
            if strike(&mut world, &path, 7, tick, false, &mut state)
                .unwrap()
                .is_some()
            {
                fired.push(tick);
            }
        }
        assert!(
            fired.windows(2).all(|pair| pair[1] - pair[0] == 600) && fired.len() == 5,
            "expected one strike every 600 ticks, got {fired:?}"
        );
        // The same seed and tick replay the same schedule; another seed
        // shifts the phase, so worlds never strike in lockstep.
        let mut other = LightningState::default();
        for tick in 0..3_000 {
            let mine = strike(&mut world, &path, 7, tick, false, &mut state)
                .unwrap()
                .is_some();
            let theirs = strike(&mut world, &path, 8, tick, false, &mut other)
                .unwrap()
                .is_some();
            assert_eq!(mine, fired.contains(&tick));
            if tick == 0 {
                assert!(!theirs, "seed 8 must not share seed 7's phase");
            }
        }
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn storm_onset_opens_with_a_bolt_off_cadence() {
        let path = temp("onset");
        let _ = std::fs::remove_file(&path);
        let world = World::with_biomes(11);
        world.save(&path).unwrap();
        let mut world = World::load(&path).unwrap();
        let mut state = LightningState::default();
        // Tick 1 is not a scheduled strike for seed 11, but the onset flag
        // opens the storm immediately; the very next ordinary tick is quiet
        // again until the cadence returns.
        assert!((1u64.wrapping_add(11)).rem_euclid(CADENCE_TICKS) != 0);
        let onset = strike(&mut world, &path, 11, 1, true, &mut state)
            .unwrap()
            .expect("the opening tick of thunder must strike");
        assert_eq!(onset.bolt.id, 0x2c);
        assert!(strike(&mut world, &path, 11, 2, false, &mut state)
            .unwrap()
            .is_none());
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn bolt_packet_matches_1_7_10_spawn_global_entity() {
        // S2CPacketSpawnGlobalEntity: Int entity id, Byte type, then the
        // x/y/z triple at 1/32 block fixed-point. Dropping the triple would
        // leave the client's packet reader 12 bytes short and desync every
        // connection during a storm, so the exact bytes are pinned.
        let event = bolt_event(-2_147_483_648, 10, 64, -20);
        assert_eq!(event.id, 0x2c);
        assert_eq!(
            event.body,
            vec![
                0x80, 0, 0, 0, // entity id i32::MIN
                1, // type: lightning bolt
                0, 0, 1, 0x50, // x = 10 -> (10*32+16) = 336
                0, 0, 8, 0, // y = 64 -> 2048
                0xFF, 0xFF, 0xFD, 0x90, // z = -20 -> -624 (two's complement BE)
            ]
        );
        // Ids stay strictly inside the negative range no store uses.
        let mut state = LightningState::default();
        let first = state.take_id();
        let second = state.take_id();
        assert_eq!(first, i32::MIN);
        assert_eq!(second, i32::MIN + 1);
    }

    #[test]
    fn strike_ignites_flammable_surfaces_only() {
        let path = temp("fire");
        let _ = std::fs::remove_file(&path);
        let mut world = World::with_biomes(3);
        world.save(&path).unwrap();
        // Find the scheduled tick for this seed inside the spawn radius,
        // then plant a plank and a stone column at the chosen cell.
        let seed = 3u64;
        let tick = (0..600u64)
            .find(|tick| (tick.wrapping_add(seed)).rem_euclid(CADENCE_TICKS) == 0)
            .unwrap();
        let spread = u64::from((STRIKE_RADIUS * 2 + 1) as u32);
        let roll = mix(seed ^ tick.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let x = (roll % spread) as i32 - STRIKE_RADIUS;
        let z = ((roll >> 32) % spread) as i32 - STRIKE_RADIUS;
        let surface = world.surface_height_at(x, z).unwrap();
        // Force a clean column: trees or foliage above the surface would
        // (correctly) refuse ignition, and this test owns the fire rule,
        // not the obstruction rule.
        for dy in 1..=8 {
            world.update_and_save(&path, x, surface + dy, z, 0).unwrap();
        }
        world
            .update_and_save(&path, x, surface, z, (5 << 4) | 1)
            .unwrap(); // oak planks
        let mut state = LightningState::default();
        let strike_result = strike(&mut world, &path, seed, tick, false, &mut state)
            .unwrap()
            .expect("scheduled tick must strike");
        assert_eq!(strike_result.ignited, vec![(x, surface + 1, z)]);
        assert_eq!(world.get(x, surface + 1, z), 51 << 4, "fire placed");
        assert_eq!(
            World::load(&path).unwrap().get(x, surface + 1, z),
            51 << 4,
            "the strike save is durable"
        );

        // A stone surface with air above never catches fire, but the bolt
        // itself still renders.
        world.update_and_save(&path, x, surface + 1, z, 0).unwrap();
        world.update_and_save(&path, x, surface, z, 1 << 4).unwrap();
        let tick2 = tick + CADENCE_TICKS;
        let strike_result = strike(&mut world, &path, seed, tick2, false, &mut state)
            .unwrap()
            .expect("scheduled tick must strike");
        assert!(strike_result.ignited.is_empty(), "stone does not burn");
        assert_eq!(strike_result.bolt.id, 0x2c);
        std::fs::remove_file(&path).unwrap();
    }
}
