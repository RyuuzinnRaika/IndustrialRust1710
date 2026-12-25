//! Bounded, sparse, deterministic flat world streamed by chunk.
//! IRW1 is temporary storage; this is NOT Anvil/NBT/Forge world storage.
use std::collections::{BTreeMap, BTreeSet, VecDeque};
mod devices;
mod ecology;
mod lighting;
mod special;
#[cfg(test)]
mod terrain_packet_regressions;
pub(crate) use lighting::LightSampler;
pub use special::TntEvent;
use std::fs;
#[cfg(test)]
use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Temporary world edge (blocks). Prevents unbounded player edits or packet positions.
/// Coordinates x/z must be in [-WORLD_LIMIT, WORLD_LIMIT).
pub const WORLD_LIMIT: i32 = 16_384;
pub const VIEW_DISTANCE: i32 = 2; // Send a 5x5 chunk window per connected player.
pub const MIN_CHUNK: i32 = -WORLD_LIMIT / 16;
pub const MAX_CHUNK: i32 = WORLD_LIMIT / 16 - 1;
const MAX_EDITS: usize = 65_536;
const MAX_PRIMED_TNT: usize = 4096;
const MAX_PENDING_TNT: usize = MAX_EDITS;
const MAX_PENDING_BLAST: usize = MAX_EDITS;
// A loaded 5x5 view contains at most 6_400 surface columns per player.
// Keep weather observations bounded even after prolonged exploration.
const MAX_WEATHER_COLUMNS: usize = 16_384;
const MAGIC: &[u8; 4] = b"IRW1";
const NATURAL_MAGIC: &[u8; 4] = b"IRW2";
const BIOME_MAGIC: &[u8; 4] = b"IRW3";
const EXPANDED_MAGIC: &[u8; 4] = b"IRW4";
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Generation {
    #[default]
    Flat,
    Natural(u64),
    Biomes(u64),
    Expanded(u64, crate::dimensions::Dimension),
}
type Position = (i32, u8, i32);

/// One class of the engine's remaining-time ledger (X-3). The X-4 decision
/// (docs/59) rejected a generic vanilla tick list; these classes are the
/// entire countdown state, and each one corresponds to a block update that
/// vanilla 1.7.10 schedules through its own tick list. The Track C snapshot
/// round trip encodes them through Anvil `TileTicks` entries (docs/61).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TimerClass {
    /// Pending release of a button, pressure plate or tripwire reset.
    ButtonRelease,
    /// A redstone torch inversion one tick later, carrying the lit state.
    TorchFlip { light: bool },
    /// A recorded extinguish counting toward a torch burn-out.
    TorchExtinguish,
    /// Remaining ticks of a torch's 160-tick burn-out cool-down.
    TorchBurnout,
    /// A repeater output transition.
    Repeater { pending: bool },
    /// A delayed comparator analog output.
    Comparator { strength: u8 },
}

impl TimerClass {
    /// Block ids this class may schedule; the snapshot importer refuses an
    /// entry whose stored block id disagrees with the class.
    pub(crate) fn block_family_ok(self, id: u16) -> bool {
        match self {
            TimerClass::ButtonRelease => matches!(id, 70 | 72 | 77 | 131 | 132 | 143 | 147 | 148),
            TimerClass::TorchFlip { .. }
            | TimerClass::TorchExtinguish
            | TimerClass::TorchBurnout => matches!(id, 75 | 76),
            TimerClass::Repeater { .. } => matches!(id, 93 | 94),
            TimerClass::Comparator { .. } => matches!(id, 149 | 150),
        }
    }

    /// The `p` parameter this server writes into its own snapshot
    /// `TileTicks` entries (docs/61). Vanilla 1.7.10 `updateTick` for every
    /// family above re-reads block metadata and ignores the parameter, so
    /// foreign readers are unaffected; the ranges stay disjoint so both
    /// directions of the snapshot round trip decode the class exactly.
    pub(crate) fn snapshot_param(self) -> i32 {
        match self {
            TimerClass::ButtonRelease => 0,
            TimerClass::TorchFlip { light } => 8 + i32::from(light),
            TimerClass::TorchExtinguish => 16,
            TimerClass::TorchBurnout => 24,
            TimerClass::Repeater { pending } => 32 + i32::from(pending),
            TimerClass::Comparator { strength } => 48 + i32::from(strength),
        }
    }

    /// Inverse of [`TimerClass::snapshot_param`]; unknown parameters fail
    /// closed so a forged or foreign-format entry is never half-applied.
    pub(crate) fn from_snapshot_param(param: i32) -> Option<TimerClass> {
        match param {
            0 => Some(TimerClass::ButtonRelease),
            8 => Some(TimerClass::TorchFlip { light: false }),
            9 => Some(TimerClass::TorchFlip { light: true }),
            16 => Some(TimerClass::TorchExtinguish),
            24 => Some(TimerClass::TorchBurnout),
            32 => Some(TimerClass::Repeater { pending: false }),
            33 => Some(TimerClass::Repeater { pending: true }),
            48..=63 => Some(TimerClass::Comparator {
                strength: (param - 48) as u8,
            }),
            _ => None,
        }
    }
}

/// One live ledger entry with its remaining game ticks. `None` occurs only
/// for [`TimerClass::TorchExtinguish`], a ledger set member rather than a
/// countdown; the snapshot writer emits the minimum tick for it and the
/// importer never consumes that value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ScheduledTimer {
    pub(crate) position: Position,
    pub(crate) class: TimerClass,
    pub(crate) remaining: Option<u64>,
}
// Reuse a compact name for the block tick's changed positions and committed drops.
pub type BlockTickResult = (Vec<(i32, i32, i32)>, Vec<crate::ground_items::GroundItem>);
// Changed cells and the rolled harvest items a single creeper blast yields.
pub type CreeperBlastResult = (Vec<(i32, i32, i32)>, Vec<WorldDrop>);
#[derive(Default, Clone, Debug)]
pub struct World {
    edits: BTreeMap<Position, u16>,
    generation: Generation,
    // In-memory wake-up queue only. Reconstructed from placed blocks on load.
    pending_gravity: BTreeSet<Position>,
    pending_fluid: BTreeSet<Position>,
    pending_circuit: BTreeSet<Position>,
    pending_support: BTreeSet<Position>,
    pending_ecology: BTreeSet<Position>,
    // Weather surfaces are scheduled separately to avoid disturbing crop ticks.
    pending_weather: BTreeSet<Position>,
    // FIFO eviction prevents long-running servers from retaining every
    // cold column a player has ever loaded; does not create a new scheduler.
    pending_weather_order: VecDeque<Position>,
    pending_devices: BTreeSet<Position>,
    pending_repeaters: BTreeMap<Position, (u64, bool)>,
    // Java 1.7.10 torches invert their supporting block after a two-game-tick
    // delay. A timestamped target prevents instantaneous oscillation.
    pending_torches: BTreeMap<Position, (u64, bool)>,
    // Only successful 76->75 transitions count toward torch burn-out.
    // Runtime-only, as in vanilla: 8 extinguishes in 60 game ticks cause
    // a 160-tick cool-down before the torch may relight.
    pending_torch_extinguishes: BTreeSet<Position>,
    torch_toggle_history: BTreeMap<Position, VecDeque<u64>>,
    torch_burnout_until: BTreeMap<Position, u64>,
    // Comparator analog output (0..15) is not encoded in block metadata.
    // Reconstructed by queued evaluation after loading IRW snapshots.
    comparator_outputs: BTreeMap<Position, u8>,
    // Live committed device inventories; never serialize analog cache into IRW.
    device_comparator_inputs: BTreeMap<Position, u8>,
    pending_comparators: BTreeMap<Position, (u64, u8)>,
    comparator_ready: BTreeMap<Position, u8>,
    pending_buttons: BTreeMap<Position, u64>,
    pending_drops: Vec<WorldDrop>,
    // Fired devices are published only after the block snapshot is durable.
    pending_device_activations: Vec<(i32, i32, i32)>,
    // Protocol 5 piston animation is published only after the world save.
    pending_piston_actions: Vec<PistonAction>,
    // A committed piston move still occupies moving-block space for three
    // world ticks. The final block snapshot is durable immediately; this
    // runtime-only record models the 1.7.10 TileEntityPiston in-flight window
    // and prevents a sticky piston from pulling a block still extending.
    piston_sweep_ghosts: BTreeMap<Position, PistonSweep>,
    // Sparse pending client-facing lighting invalidations, not part of IRW files.
    pending_light_chunks: BTreeSet<(i32, i32)>,
    // Monotonic simulation phase; no catch-up while the server is stopped.
    fluid_phase: u64,
    // Set from Clock; the weather simulation has one authoritative owner.
    raining: bool,
    // Thunder is the stronger 1.7.10 storm state; it implies rain in the
    // Clock weather model and dims sky light further than plain rain.
    thundering: bool,
    day_time: i64,
    primed_tnt: BTreeMap<i32, special::PrimedTnt>,
    // Durable overflow queue: a chain-lit block must not be lost on /stop.
    pending_chain_tnt: BTreeSet<Position>,
    // TNT3: explosion removals deferred by IRW edit capacity.
    pending_blast_edits: BTreeMap<Position, u16>,
    next_tnt_id: i32,
    tnt_events: Vec<special::TntEvent>,
    // Only live worlds bind to a session; standalone conversions and tests
    // retain their portable save behavior, while clones share one OS lock.
    save_session: Option<(PathBuf, Arc<Mutex<crate::session_lock::WorldSessionLock>>)>,
}

const CHUNK_BLOCK_CACHE_WIDTH: i32 = 18;
const CHUNK_BLOCK_CACHE_CELLS: usize = 18 * 18 * 256;

/// Transient block snapshot for one chunk plus the one-block lighting halo.
/// It is discarded after packet serialization and never enters world saves.
struct ChunkBlockCache {
    min_x: i32,
    min_z: i32,
    blocks: Vec<u16>,
}

impl ChunkBlockCache {
    fn new(world: &World, chunk_x: i32, chunk_z: i32) -> Self {
        let min_x = chunk_x * 16 - 1;
        let min_z = chunk_z * 16 - 1;
        let mut cache = Self {
            min_x,
            min_z,
            blocks: vec![0; CHUNK_BLOCK_CACHE_CELLS],
        };
        if let Generation::Expanded(seed, crate::dimensions::Dimension::Overworld) =
            world.generation
        {
            for z in min_z..min_z + CHUNK_BLOCK_CACHE_WIDTH {
                for x in min_x..min_x + CHUNK_BLOCK_CACHE_WIDTH {
                    let column = crate::worldgen::OverworldColumn::new(seed, x, z);
                    for y in 0..256 {
                        let block = if !in_bounds(x, y, z) {
                            0
                        } else {
                            world
                                .edits
                                .get(&(x, y as u8, z))
                                .copied()
                                .unwrap_or_else(|| column.block_at(y))
                        };
                        cache.set(x, y, z, block);
                    }
                }
            }
        } else {
            for y in 0..256 {
                for z in min_z..min_z + CHUNK_BLOCK_CACHE_WIDTH {
                    for x in min_x..min_x + CHUNK_BLOCK_CACHE_WIDTH {
                        cache.set(x, y, z, world.get(x, y, z));
                    }
                }
            }
        }
        cache
    }

    fn index(&self, x: i32, y: i32, z: i32) -> Option<usize> {
        if !(self.min_x..self.min_x + CHUNK_BLOCK_CACHE_WIDTH).contains(&x)
            || !(self.min_z..self.min_z + CHUNK_BLOCK_CACHE_WIDTH).contains(&z)
            || !(0..256).contains(&y)
        {
            return None;
        }
        Some(
            ((y * CHUNK_BLOCK_CACHE_WIDTH * CHUNK_BLOCK_CACHE_WIDTH)
                + ((z - self.min_z) * CHUNK_BLOCK_CACHE_WIDTH)
                + (x - self.min_x)) as usize,
        )
    }

    fn get(&self, x: i32, y: i32, z: i32) -> Option<u16> {
        self.index(x, y, z).map(|index| self.blocks[index])
    }

    fn set(&mut self, x: i32, y: i32, z: i32, block: u16) {
        if let Some(index) = self.index(x, y, z) {
            self.blocks[index] = block;
        }
    }
}

/// A persisted world mutation can create a temporary ground-item event.
/// World state is written first, then the 20TPS worker saves item entities.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorldDrop {
    pub pos: (i32, i32, i32),
    pub stack: crate::inventory::Stack,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PistonSweep {
    expires: u64,
    facing: u8,
    extending: bool,
}

/// A committed piston base transition for Protocol 5 block-action packets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PistonAction {
    pub pos: (i32, i32, i32),
    pub block_id: u16,
    pub facing: u8,
    pub extending: bool,
}

/// A gravity block moved exactly one vertical cell during one 20Hz world tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GravityMove {
    pub from: (i32, i32, i32),
    pub to: (i32, i32, i32),
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
#[cfg(test)]
#[path = "world/save_new_retry_tests.rs"]
mod save_new_retry_tests;
#[cfg(all(test, windows))]
#[path = "world/save_sharing_tests.rs"]
mod save_sharing_tests;

/// Context for an unsuccessful publish, retaining both the rename failure and
/// an optional failure to remove this save's staging file.
pub(crate) struct WorldSavePublishFailure {
    staging: PathBuf,
    destination: PathBuf,
    pub(crate) rename: io::Error,
    pub(crate) cleanup: Option<io::Error>,
}

impl std::fmt::Debug for WorldSavePublishFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The previous io::Error carried a String, whose Debug was quoted.
        std::fmt::Debug::fmt(&self.to_string(), formatter)
    }
}

impl std::fmt::Display for WorldSavePublishFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "replace world save {} from {}: {}",
            self.destination.display(),
            self.staging.display(),
            self.rename
        )?;
        if let Some(cleanup_error) = &self.cleanup {
            write!(
                formatter,
                "; failed to remove own temporary file {}: {cleanup_error}",
                self.staging.display()
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for WorldSavePublishFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.rename)
    }
}

/// Publish a fully synced staging image or report the rename failure after
/// removing only the temporary file created by this save invocation. A failed
/// rename must not strand `flat.tmp` and permanently block subsequent saves.
/// Do not delete or rewrite the existing destination on a failure.
fn publish_staged_world_save(
    staging: &Path,
    destination: &Path,
    rename: impl FnMut(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    // Retain the session save mutex while retrying a brief sharing denial.
    if let Err(error) = crate::save_replace::rename_with_retry(staging, destination, rename) {
        let kind = error.kind();
        let cleanup = fs::remove_file(staging).err();
        return Err(io::Error::new(
            kind,
            WorldSavePublishFailure {
                staging: staging.to_path_buf(),
                destination: destination.to_path_buf(),
                rename: error,
                cleanup,
            },
        ));
    }
    Ok(())
}
/// Preserve the final hard-link error together with the previous path context.
struct NewWorldPublishFailure {
    staging: PathBuf,
    destination: PathBuf,
    source: io::Error,
}

impl std::fmt::Debug for NewWorldPublishFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&self.to_string(), formatter)
    }
}

impl std::fmt::Display for NewWorldPublishFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "failed to publish new world file {} from {}: {}",
            self.destination.display(),
            self.staging.display(),
            self.source
        )
    }
}

impl std::error::Error for NewWorldPublishFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// The staging file belongs to this invocation; never remove the destination.
fn publish_new_world(
    staging: &Path,
    destination: &Path,
    hard_link: impl FnMut(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    let published = crate::save_replace::hard_link_with_retry(staging, destination, hard_link)
        .map_err(|error| {
            io::Error::new(
                error.kind(),
                NewWorldPublishFailure {
                    staging: staging.to_path_buf(),
                    destination: destination.to_path_buf(),
                    source: error,
                },
            )
        });
    // Preserve save_new's existing best-effort cleanup on both outcomes.
    let _ = fs::remove_file(staging);
    published
}

pub fn in_bounds(x: i32, y: i32, z: i32) -> bool {
    (-WORLD_LIMIT..WORLD_LIMIT).contains(&x)
        && (0..=255).contains(&y)
        && (-WORLD_LIMIT..WORLD_LIMIT).contains(&z)
}
/// Blocks that a snapshot produced by this server's own Anvil exporter may
/// contain: every placeable block plus state the server itself creates
/// without a placement event  EIRW4 dungeon spawner blocks (52, written by
/// world generation) and furnace blocks (61/62, whose burn/cook progress the
/// native sidecar persists). Live block placement keeps using `is_placeable`,
/// so widening the import whitelist never grants new in-game placements.
pub fn is_importable(block_id: u16) -> bool {
    // 75 is the redstone torch in its inverted or burn-out state: the
    // server creates it without a placement event (X-3 timers), so a
    // snapshot carrying one must re-import (docs/60).
    matches!(block_id, 52 | 61 | 62 | 75) || is_placeable(block_id)
}
pub fn is_placeable(block_id: u16) -> bool {
    // Ordinary renderable 1.7.10 blocks only; limited sand/gravel gravity.
    matches!(
        block_id,
        1 | 2
            | 3
            | 8 // flowing water: simplified bounded propagation
            | 10 // flowing lava
            | 6 // saplings
            | 31 | 32 | 37 | 38 // tall grass, dead bush and flowers
            | 30 // cobweb: no collision, sinks entities and resets fall distance
            | 18 // leaves
            | 59 // wheat
            | 60 // farmland (via hoe)
            | 27 | 28 | 66 | 157 // rails (powered/detector/normal/activator)
            | 160 // stained glass pane: connections render client-side; meta is the dye color
            | 144 // skull (rotation metadata; type is not persisted by IRW)
            | 152 // block of redstone (emits no light in 1.7.10)
            | 153 // Nether quartz ore
            | 81 | 83 // cactus and sugar cane
            | 104 | 105 // pumpkin/melon stems
            | 115 // Nether wart
            | 127 // cocoa pods
            | 107 // fence gate
            | 85 | 113 | 139 // fence/Nether fence/wall: 1.5-tall collision box;
            // the fence-click lead-tie anchor above already expects placed fences
            | 44 | 126 // half slabs
            | 53 | 67 | 108 | 109 | 114 | 128 | 134 | 135 | 136 | 156 | 163 | 164 // stairs
            | 149 | 150 // comparator
            | 131 | 132 // tripwire and hook
            | 151 // daylight detector
            | 118 // cauldron
            | 138 // beacon
            | 120 // end portal frame
            | 46 // TNT
            | 78 | 79 // snow layer and ice
            | 70 | 72 | 147 | 148 // pressure plates
            | 77 | 143 // buttons
            | 23 | 158 // dispenser/dropper
            | 29 | 33 // pistons
            | 64 | 71 // doors
            | 96 // trapdoors
            | 93 | 94 // repeater
            | 141 | 142 // carrot/potato
            | 50 // wall/ground torch: simplified attachment
            | 55 // redstone dust (client item 331)
            | 69 // lever
            | 76 // powered redstone torch
            | 4
            | 5
            | 7
            | 12
            | 13
            | 14 // gold ore
            | 15 // iron ore
            | 16 // coal ore
            | 17
            | 20
            | 21 // lapis ore
            | 24
            | 35
            | 41
            | 42
            | 45
            | 49
            | 26 // two-block bed
            | 25 // note block
            | 63 | 68 // standing/wall signs
            | 84 // jukebox
            | 92 // cake
            | 140 // flower pot
            | 54 | 146 // normal/trapped chest (single or double)
            | 130 // Ender Chest: per-player storage, not a TileEntity chest
            | 117 // brewing stand
            | 154 // hopper
            | 56 // diamond ore
            | 57
            | 47 // bookshelf: used by the enchanting table
            | 116 // enchanting table
            | 145 // anvil
            | 58 // crafting table: opens workbench window when used
            | 73 // redstone ore
            | 80
            | 82
            | 87
            | 89
            | 98
            | 129 // emerald ore
            | 155
            | 159
            | 162 // acacia / dark oak logs
            | 168
            | 169
            | 170
            | 172
            | 173
    )
}
impl World {
    /// Bind this live world's IRW saves to the startup session.lock. Any
    /// subsequent clone (e.g. an atomic two-block edit) keeps this binding.
    pub fn bind_save_session(
        &mut self,
        world_path: &Path,
        session: Arc<Mutex<crate::session_lock::WorldSessionLock>>,
    ) -> io::Result<()> {
        let mut lock = session
            .lock()
            .map_err(|_| invalid("session lock mutex poisoned"))?;
        lock.verify()?;
        drop(lock);
        self.save_session = Some((world_path.to_path_buf(), session));
        Ok(())
    }

    /// Verify the live world still owns session.lock before a journal can
    /// publish serialized IRW bytes. Full cross-file atomicity is FS12.
    fn verify_save_session(&self, path: Option<&Path>) -> io::Result<()> {
        if let Some((world_path, session)) = &self.save_session {
            if path.is_some_and(|path| path != world_path) {
                return Err(invalid("world save path differs from session-locked world"));
            }
            session
                .lock()
                .map_err(|_| invalid("session lock mutex poisoned"))?
                .verify()?;
            if world_path.with_extension("pending-txn.json").exists() {
                return Err(invalid("pending world redo requires recovery before save"));
            }
        }
        Ok(())
    }

    pub fn set_raining(&mut self, raining: bool) {
        self.raining = raining;
    }
    pub fn set_thundering(&mut self, thundering: bool) {
        self.thundering = thundering;
    }
    pub fn set_day_time(&mut self, value: i64) {
        self.day_time = value.rem_euclid(24_000);
    }
    /// Tracks which chunk columns contain changes, without allocating a full world.
    pub fn drain_drops(&mut self) -> Vec<WorldDrop> {
        std::mem::take(&mut self.pending_drops)
    }

    pub fn drain_device_activations(&mut self) -> Vec<(i32, i32, i32)> {
        std::mem::take(&mut self.pending_device_activations)
    }

    pub fn drain_piston_actions(&mut self) -> Vec<PistonAction> {
        std::mem::take(&mut self.pending_piston_actions)
    }

    pub fn piston_sweep_at(&self, x: i32, y: i32, z: i32) -> bool {
        in_bounds(x, y, z)
            && self
                .piston_sweep_ghosts
                .get(&(x, y as u8, z))
                .is_some_and(|motion| motion.expires > self.fluid_phase)
    }

    /// The old 1.7.10 piston implementation skips sticky pulling when the
    /// target is an outward-moving piston TileEntity with matching facing.
    /// The block is already committed to its destination in IRW, so consult
    /// the transient motion record instead of that final block ID.
    fn piston_extending_at(&self, x: i32, y: i32, z: i32, facing: u8) -> bool {
        in_bounds(x, y, z)
            && self
                .piston_sweep_ghosts
                .get(&(x, y as u8, z))
                .is_some_and(|motion| {
                    motion.expires > self.fluid_phase && motion.extending && motion.facing == facing
                })
    }

    /// Bounded per-worker budget; remaining light updates survive the next tick.
    pub fn drain_light_chunks(&mut self, budget: usize) -> Vec<(i32, i32)> {
        let chunks: Vec<_> = self
            .pending_light_chunks
            .iter()
            .take(budget)
            .copied()
            .collect();
        for chunk in &chunks {
            self.pending_light_chunks.remove(chunk);
        }
        chunks
    }

    /// Only refresh when opacity or emission changes, not merely metadata.
    /// The 15-block Manhattan halo includes chunk boundaries and corners.
    fn mark_lighting_changed(&mut self, x: i32, z: i32, old: u16, new: u16) {
        if lighting::lighting_signature(old) == lighting::lighting_signature(new) {
            return;
        }
        let (cx, cz) = (x.div_euclid(16), z.div_euclid(16));
        for chunk_x in cx - 1..=cx + 1 {
            for chunk_z in cz - 1..=cz + 1 {
                if !(MIN_CHUNK..=MAX_CHUNK).contains(&chunk_x)
                    || !(MIN_CHUNK..=MAX_CHUNK).contains(&chunk_z)
                {
                    continue;
                }
                let min_x = chunk_x * 16;
                let min_z = chunk_z * 16;
                let dx = (min_x - x).max(x - (min_x + 15)).max(0);
                let dz = (min_z - z).max(z - (min_z + 15)).max(0);
                if dx + dz <= 15 {
                    self.pending_light_chunks.insert((chunk_x, chunk_z));
                }
            }
        }
    }

    pub fn edited_chunks(&self) -> BTreeSet<(i32, i32)> {
        self.edits
            .keys()
            .map(|&(x, _, z)| (x.div_euclid(16), z.div_euclid(16)))
            .collect()
    }
    pub fn new() -> Self {
        Self::default()
    }
    pub fn natural(seed: u64) -> Self {
        Self {
            generation: Generation::Natural(seed),
            ..Self::default()
        }
    }
    pub fn is_natural(&self) -> bool {
        matches!(
            self.generation,
            Generation::Natural(_) | Generation::Biomes(_) | Generation::Expanded(_, _)
        )
    }
    pub fn is_biome_world(&self) -> bool {
        matches!(self.generation, Generation::Biomes(_))
    }
    /// Opt-in IRW4 world. Older world versions retain their exact terrain.
    pub fn expanded(seed: u64, dimension: crate::dimensions::Dimension) -> Self {
        Self {
            generation: Generation::Expanded(seed, dimension),
            ..Self::default()
        }
    }
    pub fn extended_identity(&self) -> Option<(u64, crate::dimensions::Dimension)> {
        match self.generation {
            Generation::Expanded(seed, dim) => Some((seed, dim)),
            _ => None,
        }
    }
    /// Returns deterministic starting stacks only for an untouched IRW4 dungeon chest.
    pub fn generated_dungeon_loot(&self, x: i32, y: i32, z: i32) -> Option<[(i16, u8); 3]> {
        match self.generation {
            Generation::Expanded(seed, crate::dimensions::Dimension::Overworld)
                if self.get(x, y, z) >> 4 == 54 =>
            {
                crate::worldgen::dungeon_loot(seed, x, y, z)
            }
            _ => None,
        }
    }
    /// Resolve generated village doors against the authoritative live block state.
    /// Unlike static worldgen coordinates, this excludes doors removed or
    /// replaced by players. Only IRW4 Overworld villages have this layout.
    /// The live villager AI (A07) consumes this bounded two-door lookup on
    /// demand so it never caches stale generated blocks.
    pub fn live_village_house_doors(&self, x: i32, z: i32) -> Option<[Option<[i32; 3]>; 2]> {
        let (seed, dimension) = self.extended_identity()?;
        if dimension != crate::dimensions::Dimension::Overworld {
            return None;
        }
        // A generated door is no longer a valid village goal when the block
        // beneath its lower half is removed or replaced by non-solid terrain.
        // Match the live support check used for player-built village doors.
        let doors = crate::worldgen::village_live_house_doors(seed, x, z, |dx, dy, dz| {
            self.get(dx, dy, dz)
        })?;
        Some(doors.map(|door| {
            door.filter(|&[dx, dy, dz]| self.can_support(dx, dy, dz, self.get(dx, dy, dz)))
        }))
    }
    /// Resolve intact generated and player-built wooden doors inside a generated
    /// village footprint. This is a live, bounded lookup, not a persistent
    /// village registry: only edited lower halves are scanned and each candidate
    /// must have an intact upper half. Iron doors are not villager houses.
    ///
    /// Keep generated doors and select the nearest edited doors by 3D distance
    /// to the village center. Edit-map iteration is ordered by x/y/z, which
    /// otherwise lets distant doors exhaust the 128-door budget before nearby
    /// houses are considered. Equal distances use coordinates as a stable tie-break.
    pub fn village_doors_including_player_edits(&self, x: i32, z: i32) -> Option<Vec<[i32; 3]>> {
        let (seed, dimension) = self.extended_identity()?;
        if dimension != crate::dimensions::Dimension::Overworld {
            return None;
        }
        let (cx, cy, cz) = crate::worldgen::village_center(seed, x, z)?;
        let mut doors: BTreeSet<[i32; 3]> = self
            .live_village_house_doors(x, z)?
            .into_iter()
            .flatten()
            .collect();
        let remaining = 128usize.saturating_sub(doors.len());
        let mut nearest = BTreeSet::new();
        for (&(dx, dy, dz), &lower) in self.edits.range(
            (cx.saturating_sub(31), 0u8, i32::MIN)..=(cx.saturating_add(31), u8::MAX, i32::MAX),
        ) {
            if (i64::from(dz) - i64::from(cz)).abs() > 26
                || dy == u8::MAX
                || lower >> 4 != 64
                || lower & 8 != 0
            {
                continue;
            }
            let upper = self.get(dx, i32::from(dy) + 1, dz);
            if upper >> 4 == 64 && upper & 8 != 0 && self.can_support(dx, i32::from(dy), dz, lower)
            {
                let door = [dx, i32::from(dy), dz];
                if doors.contains(&door) {
                    continue;
                }
                let x_delta = i64::from(dx) - i64::from(cx);
                let y_delta = i64::from(dy) - i64::from(cy);
                let z_delta = i64::from(dz) - i64::from(cz);
                let distance = x_delta * x_delta + y_delta * y_delta + z_delta * z_delta;
                nearest.insert((distance, door));
                if nearest.len() > remaining {
                    nearest.pop_last();
                }
            }
        }
        doors.extend(nearest.into_iter().map(|(_, door)| door));
        Some(doors.into_iter().collect())
    }
    /// A bounded, live extension of an existing generated village: accept
    /// player-built doors outside its original footprint when a chain of
    /// intact doors connects them to the generated village. Each link spans
    /// at most 16 horizontal blocks and 4 vertical blocks, and the search
    /// stays within 16 blocks of the original footprint. Removing a bridge
    /// door immediately removes
    /// disconnected annex doors from the live result.
    /// This does not create independent villages or implement vanilla
    /// sky-exposure/population-based village boundary rules.
    pub fn village_doors_with_bounded_annex(&self, x: i32, z: i32) -> Option<Vec<[i32; 3]>> {
        let (seed, dimension) = self.extended_identity()?;
        if dimension != crate::dimensions::Dimension::Overworld {
            return None;
        }
        // An annex is limited to 16 blocks beyond the generated footprint.
        // Its coordinates still fall in the same 192-block generation cell.
        let cell_x = x.div_euclid(192).checked_mul(192)?.checked_add(48)?;
        let cell_z = z.div_euclid(192).checked_mul(192)?.checked_add(48)?;
        let (cx, _, cz) = crate::worldgen::village_center(
            seed,
            x.clamp(cell_x - 31, cell_x + 31),
            z.clamp(cell_z - 26, cell_z + 26),
        )?;
        let offset_x = (i64::from(x) - i64::from(cx)).abs();
        let offset_z = (i64::from(z) - i64::from(cz)).abs();
        if offset_x > 47 || offset_z > 42 {
            return None;
        }

        let core = self.village_doors_including_player_edits(cx, cz)?;
        if core.is_empty() {
            return None;
        }
        let mut doors: BTreeSet<[i32; 3]> = core.iter().copied().collect();
        // Collect a bounded set of live player-built doors near the village.
        // A door joins the annex only through a chain of intact doors with
        // at most 16 horizontal and 4 vertical blocks between lower halves.
        // The edit map is sorted by x/y/z, not by proximity. Keeping the
        // first 512 doors can discard the only connected annex door when
        // distant edits happen to sort first. Prefer candidates closest in
        // 3D to a live core door, prioritizing doors reachable from the core
        // before distance and then a deterministic coordinate tie-break.
        let mut candidates = BTreeSet::new();
        for (&(dx, dy, dz), &lower) in self.edits.range(
            (cx.saturating_sub(47), 0u8, i32::MIN)..=(cx.saturating_add(47), u8::MAX, i32::MAX),
        ) {
            let x_distance = (i64::from(dx) - i64::from(cx)).abs();
            let z_distance = (i64::from(dz) - i64::from(cz)).abs();
            if z_distance > 42
                || (x_distance <= 31 && z_distance <= 26)
                || dy == u8::MAX
                || lower >> 4 != 64
                || lower & 8 != 0
            {
                continue;
            }
            let upper = self.get(dx, i32::from(dy) + 1, dz);
            if upper >> 4 == 64 && upper & 8 != 0 && self.can_support(dx, i32::from(dy), dz, lower)
            {
                // The 512-candidate budget must favor a door that can
                // actually join the core. A nearby door on another floor
                // (vertical gap > 4) must not evict a valid bridge door.
                let (unreachable, distance) = core
                    .iter()
                    .map(|anchor| {
                        let x_delta = i64::from(dx) - i64::from(anchor[0]);
                        let y_delta = i64::from(dy) - i64::from(anchor[1]);
                        let z_delta = i64::from(dz) - i64::from(anchor[2]);
                        (
                            x_delta * x_delta + z_delta * z_delta > 16 * 16 || y_delta.abs() > 4,
                            x_delta * x_delta + y_delta * y_delta + z_delta * z_delta,
                        )
                    })
                    .min()
                    .unwrap_or((true, i64::MAX));
                candidates.insert((unreachable, distance, [dx, i32::from(dy), dz]));
                if candidates.len() > 512 {
                    candidates.pop_last();
                }
            }
        }
        let candidates: BTreeSet<_> = candidates.into_iter().map(|(_, _, door)| door).collect();

        let mut annex = Vec::new();
        let mut frontier = core;
        while let Some([ax, ay, az]) = frontier.pop() {
            if doors.len() >= 128 {
                break;
            }
            for door in &candidates {
                if doors.len() >= 128 {
                    break;
                }
                if doors.contains(door) {
                    continue;
                }
                let x_delta = i64::from(door[0]) - i64::from(ax);
                let z_delta = i64::from(door[2]) - i64::from(az);
                let y_delta = i64::from(door[1]) - i64::from(ay);
                if x_delta * x_delta + z_delta * z_delta <= 16 * 16 && y_delta.abs() <= 4 {
                    doors.insert(*door);
                    annex.push(*door);
                    frontier.push(*door);
                }
            }
        }
        // Outside the original footprint, a nearby live annex door is
        // required; do not make empty terrain count as an expanded village.
        if (offset_x > 31 || offset_z > 26)
            && !annex.iter().any(|[ax, _, az]| {
                let x_delta = i64::from(x) - i64::from(*ax);
                let z_delta = i64::from(z) - i64::from(*az);
                x_delta * x_delta + z_delta * z_delta <= 16 * 16
            })
        {
            return None;
        }
        Some(doors.into_iter().collect())
    }
    /// Whether a column has an unobstructed path to the sky above a door.
    /// Use the same opaque-block classification as the client light arrays,
    /// but do not confuse lateral skylight with direct sky exposure.
    fn village_column_sees_sky(&self, x: i32, y: i32, z: i32) -> bool {
        if !(0..=255).contains(&y) {
            return false;
        }
        // The artificial IRW world boundary is not a solid roof. Treat
        // columns beyond it as open sky so edge doors cannot become houses
        // solely because a five-block sample crosses the world limit.
        if !(-WORLD_LIMIT..WORLD_LIMIT).contains(&x) || !(-WORLD_LIMIT..WORLD_LIMIT).contains(&z) {
            return true;
        }
        (y..=255).all(|height| lighting::lighting_signature(self.get(x, height, z)).0)
    }

    /// Find a small set of player-built wooden doors that could establish a
    /// village independently of generated structures. A door is a candidate
    /// only when its halves are intact, it has a supporting block, and the
    /// five sky-exposure samples on opposite sides differ (the 1.7.10 door
    /// "inside/outside" rule). This is a live, bounded local query, not a
    /// persistent village registry or a complete population/radius model.
    ///
    /// Only edited door lower halves are considered. Generated doors remain
    /// owned by the generated-village lookup, and Nether/End doors are ignored.
    #[allow(dead_code)] // Compatibility API; live villager AI uses the height-aware variant.
    pub fn independent_player_village_doors_near(&self, x: i32, z: i32) -> Vec<[i32; 3]> {
        self.independent_player_village_doors_filtered(x, z, None)
    }

    /// Height-aware door lookup for live villager AI. A house on another
    /// floor must not consume the bounded candidate budget or become a goal.
    /// This is a local heuristic, not a complete vanilla village registry.
    pub fn independent_player_village_doors_near_at(
        &self,
        x: i32,
        y: i32,
        z: i32,
    ) -> Vec<[i32; 3]> {
        if !(0..=255).contains(&y) {
            return Vec::new();
        }
        self.independent_player_village_doors_filtered(x, z, Some(y))
    }

    fn independent_player_village_doors_filtered(
        &self,
        x: i32,
        z: i32,
        at_y: Option<i32>,
    ) -> Vec<[i32; 3]> {
        if !matches!(
            self.generation,
            Generation::Expanded(_, crate::dimensions::Dimension::Overworld)
        ) || !in_bounds(x, 64, z)
        {
            return Vec::new();
        }
        // Edits are ordered by x/y/z, not by proximity. Keeping the first
        // 32 doors can hide a nearby house behind 32 distant ones.
        // Retain the 32 closest valid doors in deterministic distance order.
        let mut nearest = BTreeSet::new();
        for (&(dx, dy, dz), &lower) in self.edits.range(
            (x.saturating_sub(32), 0u8, i32::MIN)..=(x.saturating_add(32), u8::MAX, i32::MAX),
        ) {
            let x_delta = i64::from(dx) - i64::from(x);
            let z_delta = i64::from(dz) - i64::from(z);
            let distance_squared = x_delta * x_delta + z_delta * z_delta;
            // A lower half at y=253 can still have an upper half at 254
            // and an asymmetric roof at 255. At y=254 there is no room
            // for the sky-exposure sample two blocks above the lower half.
            if distance_squared > 32 * 32
                || dy == 0
                || dy > 253
                || lower >> 4 != 64
                || lower & 8 != 0
            {
                continue;
            }
            let height = i32::from(dy);
            let height_delta = at_y.map_or(0, |at_y| i64::from(height) - i64::from(at_y));
            if height_delta.abs() > 4 {
                continue;
            }
            let key = (
                distance_squared + height_delta * height_delta,
                [dx, height, dz],
            );
            // No farther candidate can displace the current farthest door.
            // Skip expensive sky checks for such candidates.
            if nearest.len() >= 32 && nearest.last().is_some_and(|last| key >= *last) {
                continue;
            }
            let upper = self.get(dx, height + 1, dz);
            // Match the same solid-support rule used when placing a door.
            // Water, torches, and other non-solid blocks cannot anchor a house.
            if upper >> 4 != 64 || upper & 8 == 0 || !self.can_support(dx, height, dz, lower) {
                continue;
            }
            // Lower-half metadata 0/2 faces along Z, 1/3 along X.
            let (axis_x, axis_z) = if lower & 1 == 0 { (0, 1) } else { (1, 0) };
            let covered = |side: i32| {
                (1..=5)
                    .filter(|step| {
                        !self.village_column_sees_sky(
                            dx + axis_x * step * side,
                            height + 2,
                            dz + axis_z * step * side,
                        )
                    })
                    .count()
            };
            if covered(1) != covered(-1) {
                nearest.insert(key);
                if nearest.len() > 32 {
                    nearest.pop_last();
                }
            }
        }
        nearest.into_iter().map(|(_, door)| door).collect()
    }
    /// Bounded lookup of intact dungeon spawners close to active players.
    /// IRW4 generated sites are indexed by their 64-block feature cells so
    /// this never walks ungenerated chunks or scans a large 3D volume.
    /// Spawners added through block edits are also included.
    pub fn nearby_spawners(
        &self,
        players: &[crate::player::PlayerPosition],
    ) -> Vec<(i32, i32, i32)> {
        let players: Vec<_> = players
            .iter()
            .copied()
            .filter(|p| p.is_valid())
            .take(32)
            .collect();
        if players.is_empty() {
            return Vec::new();
        }
        let nearby = |x: i32, y: i32, z: i32| {
            players.iter().any(|p| {
                (p.x - (f64::from(x) + 0.5)).powi(2)
                    + (p.y - (f64::from(y) + 0.5)).powi(2)
                    + (p.z - (f64::from(z) + 0.5)).powi(2)
                    <= 16.0 * 16.0
            })
        };
        let mut found = BTreeSet::new();
        if let Generation::Expanded(seed, crate::dimensions::Dimension::Overworld) = self.generation
        {
            for player in &players {
                let gx = (player.x.floor() as i32).div_euclid(64);
                let gz = (player.z.floor() as i32).div_euclid(64);
                for rx in gx - 1..=gx + 1 {
                    for rz in gz - 1..=gz + 1 {
                        let (x, y, z) = crate::worldgen::dungeon_spawner_in_cell(seed, rx, rz);
                        if nearby(x, y, z) && self.get(x, y, z) >> 4 == 52 {
                            found.insert((x, y, z));
                        }
                    }
                }
            }
        }
        for (&(x, y, z), &block) in &self.edits {
            if block >> 4 == 52 && nearby(x, i32::from(y), z) {
                found.insert((x, i32::from(y), z));
            }
        }
        found.into_iter().take(128).collect()
    }

    /// Enumerate actual spawner blocks in one chunk for lossless Anvil
    /// TileEntity projection. Edits that removed generated spawners are
    /// respected, and explicitly placed spawners are included. This lookup
    /// does not create or modify a chunk.
    pub(crate) fn spawners_in_chunk(&self, cx: i32, cz: i32) -> Vec<(i32, i32, i32)> {
        let mut found = BTreeSet::new();
        if let Generation::Expanded(seed, crate::dimensions::Dimension::Overworld) = self.generation
        {
            let gx = cx.div_euclid(4);
            let gz = cz.div_euclid(4);
            let (x, y, z) = crate::worldgen::dungeon_spawner_in_cell(seed, gx, gz);
            if x.div_euclid(16) == cx && z.div_euclid(16) == cz && self.get(x, y, z) >> 4 == 52 {
                found.insert((x, y, z));
            }
        }
        for (&(x, y, z), &block) in &self.edits {
            if block >> 4 == 52 && x.div_euclid(16) == cx && z.div_euclid(16) == cz {
                found.insert((x, i32::from(y), z));
            }
        }
        found.into_iter().collect()
    }

    pub fn with_biomes(seed: u64) -> Self {
        Self {
            generation: Generation::Biomes(seed),
            ..Self::default()
        }
    }
    pub fn natural_seed(&self) -> Option<u64> {
        match self.generation {
            Generation::Natural(seed)
            | Generation::Biomes(seed)
            | Generation::Expanded(seed, _) => Some(seed),
            Generation::Flat => None,
        }
    }
    /// Biome at a natural spawn candidate (legacy flat/natural worlds use plains).
    pub fn biome_at(&self, x: i32, z: i32) -> u8 {
        match self.generation {
            Generation::Biomes(seed) => crate::terrain::biome(seed, x, z),
            Generation::Expanded(seed, crate::dimensions::Dimension::Overworld) => {
                crate::worldgen::biome(seed, x, z)
            }
            Generation::Expanded(_, crate::dimensions::Dimension::Nether) => 8,
            Generation::Expanded(_, crate::dimensions::Dimension::End) => 9,
            _ => 1,
        }
    }
    pub fn dimension(&self) -> crate::dimensions::Dimension {
        self.extended_identity()
            .map(|(_, dimension)| dimension)
            .unwrap_or(crate::dimensions::Dimension::Overworld)
    }
    /// Uses the active generator, not the legacy terrain generator, for mob candidates.
    pub fn surface_height_at(&self, x: i32, z: i32) -> Option<i32> {
        match self.generation {
            Generation::Flat => None,
            Generation::Natural(seed) => Some(crate::terrain::surface(seed, x, z)),
            Generation::Biomes(seed) => Some(crate::terrain::biome_surface(seed, x, z)),
            Generation::Expanded(seed, crate::dimensions::Dimension::Overworld) => {
                Some(crate::worldgen::height(seed, x, z))
            }
            Generation::Expanded(_, _) => None,
        }
    }
    fn register_weather_column(&mut self, pos: Position) {
        if self.pending_weather.contains(&pos) {
            return;
        }
        if self.pending_weather.len() == MAX_WEATHER_COLUMNS {
            if let Some(oldest) = self.pending_weather_order.pop_front() {
                self.pending_weather.remove(&oldest);
            }
        }
        self.pending_weather.insert(pos);
        self.pending_weather_order.push_back(pos);
    }

    fn unregister_weather_column(&mut self, pos: Position) {
        if self.pending_weather.remove(&pos) {
            self.pending_weather_order.retain(|&stored| stored != pos);
        }
    }

    /// Keep natural, unedited weather columns near loaded client chunks
    /// eligible for snow/ice updates. The existing 20TPS world tick is the
    /// only scheduler; observing a chunk does not write or mutate its blocks.
    pub fn observe_weather_chunk(&mut self, cx: i32, cz: i32) {
        if self.dimension() != crate::dimensions::Dimension::Overworld {
            return;
        }
        let (Some(x0), Some(z0)) = (cx.checked_mul(16), cz.checked_mul(16)) else {
            return;
        };
        for dx in 0..16 {
            for dz in 0..16 {
                let (x, z) = (x0 + dx, z0 + dz);
                if !in_bounds(x, 64, z) || !self.is_cold_biome(x, z) {
                    continue;
                }
                let Some(base_y) = self.surface_height_at(x, z) else {
                    continue;
                };
                let mut top = base_y.clamp(0, 254);
                // Include shallow trees/raised surface edits and sea-level
                // water without scanning all 256 Y cells for every chunk.
                for y in top + 1..=(top + 24).min(254) {
                    if self.get(x, y, z) != 0 {
                        top = y;
                    }
                }
                if matches!(
                    self.get(x, top, z) >> 4,
                    1 | 2 | 3 | 4 | 5 | 8 | 9 | 12 | 13 | 24 | 80
                ) {
                    self.register_weather_column((x, top as u8, z));
                }
            }
        }
    }
    /// Weather slots are bounded and evicted in observation order, without
    /// affecting persistent terrain data or active redstone processing.
    #[cfg(test)]
    fn weather_tracking_len(&self) -> usize {
        self.pending_weather.len()
    }

    pub fn spawn_y(&self) -> f64 {
        match self.generation {
            Generation::Natural(seed) => f64::from(crate::terrain::surface(seed, 0, 0) + 1),
            Generation::Biomes(seed) => f64::from(crate::terrain::biome_surface(seed, 0, 0) + 1),
            Generation::Expanded(seed, crate::dimensions::Dimension::Overworld) => {
                f64::from(crate::worldgen::height(seed, 0, 0) + 1)
            }
            Generation::Expanded(_, crate::dimensions::Dimension::Nether) => 80.0,
            Generation::Expanded(_, crate::dimensions::Dimension::End) => 81.0,
            Generation::Flat => 65.0,
        }
    }
    fn base_block(&self, x: i32, y: u8, z: i32) -> u16 {
        match self.generation {
            Generation::Flat => Self::default_block(y),
            Generation::Natural(seed) => crate::terrain::block(seed, x, i32::from(y), z),
            Generation::Biomes(seed) => crate::terrain::biome_block(seed, x, i32::from(y), z),
            Generation::Expanded(seed, dim) => {
                crate::worldgen::block(seed, dim, x, i32::from(y), z)
            }
        }
    }
    pub fn default_block(y: u8) -> u16 {
        match y {
            60 => 7 << 4,
            61 | 62 => 3 << 4,
            63 => 2 << 4,
            _ => 0,
        }
    }
    fn chunk_block_cache(&self, chunk_x: i32, chunk_z: i32) -> Option<ChunkBlockCache> {
        (!matches!(self.generation, Generation::Flat))
            .then(|| ChunkBlockCache::new(self, chunk_x, chunk_z))
    }
    pub fn get(&self, x: i32, y: i32, z: i32) -> u16 {
        if !in_bounds(x, y, z) {
            return 0;
        }
        self.edits
            .get(&(x, y as u8, z))
            .copied()
            .unwrap_or_else(|| self.base_block(x, y as u8, z))
    }
    /// A changed cell may be a new gravity block or the support of one above it.
    /// Only queue known falling blocks; never scan the whole flat world per tick.
    fn wake_gravity(&mut self, x: i32, y: i32, z: i32) {
        for candidate_y in [y, y + 1] {
            if !in_bounds(x, candidate_y, z) {
                continue;
            }
            if matches!(self.get(x, candidate_y, z) >> 4, 12 | 13 | 145) {
                self.pending_gravity.insert((x, candidate_y as u8, z));
            }
        }
    }

    /// Advance bounded falling sand/gravel exactly one vertical block per tick.
    /// All changes in one tick are saved together; disk failure restores the
    /// previous sparse world and keeps the queue intact for a safe retry.
    pub fn gravity_tick(&mut self, path: &Path, budget: usize) -> io::Result<Vec<GravityMove>> {
        let scheduled: Vec<Position> = self.pending_gravity.iter().take(budget).copied().collect();
        let mut undo: BTreeMap<Position, Option<u16>> = BTreeMap::new();
        let mut moved = Vec::new();
        for &(x, y, z) in &scheduled {
            let height = i32::from(y);
            let block = self.get(x, height, z);
            if height == 0 || !matches!(block >> 4, 12 | 13 | 145) {
                continue;
            }
            if self.get(x, height - 1, z) != 0 {
                continue;
            }
            let upper = (x, y, z);
            let lower = (x, y - 1, z);
            for cell in [upper, lower] {
                undo.entry(cell)
                    .or_insert_with(|| self.edits.get(&cell).copied());
            }
            self.set_gravity_cell(upper, 0);
            self.set_gravity_cell(lower, block);
            moved.push(GravityMove {
                from: (x, height, z),
                to: (x, height - 1, z),
            });
        }
        if !moved.is_empty() {
            let written = if self.edits.len() > MAX_EDITS {
                Err(invalid("gravity tick would exceed IRW1 edit capacity"))
            } else {
                self.save(path)
            };
            if let Err(error) = written {
                for (cell, old) in undo {
                    match old {
                        Some(value) => {
                            self.edits.insert(cell, value);
                        }
                        None => {
                            self.edits.remove(&cell);
                        }
                    }
                }
                return Err(error);
            }
        }
        for position in scheduled {
            self.pending_gravity.remove(&position);
        }
        // Wake moving blocks for the next tick, and the block above their
        // former location, which may now have become unsupported.
        for movement in &moved {
            self.mark_lighting_changed(movement.from.0, movement.from.2, 12 << 4, 0);
            self.mark_lighting_changed(movement.to.0, movement.to.2, 0, 12 << 4);
            self.wake_gravity(movement.to.0, movement.to.1, movement.to.2);
            self.wake_gravity(movement.from.0, movement.from.1, movement.from.2);
            // The landing cell received a block (placement semantics) and
            // the source cell lost one (removal semantics, auto-detected
            // because the cell is now air).
            self.wake_block_updates_with_source(movement.to.0, movement.to.1, movement.to.2, 0);
            self.wake_block_updates(movement.from.0, movement.from.1, movement.from.2);
        }
        Ok(moved)
    }

    /// Mutate the sparse representation without writing a partial tick.
    fn set_gravity_cell(&mut self, (x, y, z): Position, block: u16) {
        let key = (x, y, z);
        if block == self.base_block(x, y, z) {
            self.edits.remove(&key);
        } else {
            self.edits.insert(key, block);
        }
    }

    /// Wake fluids and powered dust around an edited block, without scanning
    /// every generated chunk. Source types are 1.7.10 8=water and 10=lava.
    fn wake_block_updates(&mut self, x: i32, y: i32, z: i32) {
        let source = self.get(x, y, z);
        self.wake_block_updates_with_source(x, y, z, source);
    }

    /// Wake pending evaluators after a change at (x, y, z). `source` is the
    /// block that left the cell (0 when a block was placed), so the Java
    /// reach classes survive a removal: the changed cell may already be air.
    ///
    /// Java 1.7.10 update topology (wiki "Tutorial:Quasi-connectivity"
    /// update tables, plus `Block.updateNearbyBlocks` for placement and
    /// removal):
    ///
    /// - Placement/removal of any block runs `updateNearbyBlocks`, which is
    ///   the update-based QC ("BUD") path reaching two taxicab blocks.
    /// - Wire, torch, repeater and comparator *state changes* also notify up
    ///   to two blocks away.
    /// - Buttons, levers, plates, hooks, detector rails and trapped chests
    ///   notify themselves plus the neighbourhood of their attachment block.
    /// - Every other state change only touches its immediate neighbours.
    ///
    /// Waking beyond those classes makes update-based QC circuits converge
    /// too eagerly: a mechanism that merely *should* be active must stay
    /// inert until an update actually reaches it.
    fn wake_block_updates_with_source(&mut self, x: i32, y: i32, z: i32, source: u16) {
        for (nx, ny, nz) in [
            (x, y, z),
            (x + 1, y, z),
            (x - 1, y, z),
            (x, y, z + 1),
            (x, y, z - 1),
            (x, y + 1, z),
            (x, y - 1, z),
        ] {
            if !in_bounds(nx, ny, nz) {
                continue;
            }
            let id = self.get(nx, ny, nz) >> 4;
            let pos = (nx, ny as u8, nz);
            if matches!(id, 8..=11) {
                self.pending_fluid.insert(pos);
            }
            if id == 55 {
                self.pending_circuit.insert(pos);
            }
            if matches!(id, 2 | 3 | 8 | 9) {
                self.register_weather_column(pos);
            } else {
                self.unregister_weather_column(pos);
            }
            if matches!(
                id,
                6 | 18 | 51 | 59 | 60 | 78 | 79 | 81 | 83 | 104 | 105 | 115 | 127 | 141 | 142 | 161
            ) {
                self.pending_ecology.insert(pos);
            } else {
                self.pending_ecology.remove(&pos);
            }
            if matches!(
                id,
                6 | 31
                    | 32
                    | 37
                    | 38
                    | 50
                    | 63
                    | 68
                    | 69
                    | 140
                    | 81
                    | 83
                    | 104
                    | 105
                    | 115
                    | 127
                    | 55
                    | 59
                    | 27
                    | 28
                    | 65
                    | 66
                    | 157
                    | 171
                    | 70
                    | 131
                    | 132
                    | 147
                    | 148
                    | 151
                    | 72
                    | 75
                    | 76
                    | 77
                    | 93
                    | 94
                    | 141
                    | 142
                    | 143
                    | 64
                    | 71
                    | 96
            ) {
                self.pending_support.insert(pos);
            }
            if !matches!(id, 75 | 76) {
                self.pending_torches.remove(&pos);
                self.pending_torch_extinguishes.remove(&pos);
                self.torch_toggle_history.remove(&pos);
                self.torch_burnout_until.remove(&pos);
            }
            if matches!(
                id,
                23 | 27
                    | 29
                    | 33
                    | 34
                    | 46
                    | 75
                    | 76
                    | 93
                    | 94
                    | 131
                    | 137
                    | 147
                    | 148
                    | 149
                    | 150
                    | 151
                    | 157
                    | 158
            ) {
                self.pending_devices.insert(pos);
            } else {
                self.pending_devices.remove(&pos);
                self.pending_repeaters.remove(&pos);
                self.pending_comparators.remove(&pos);
                self.comparator_outputs.remove(&pos);
            }
        }
        // Reach-gated second stage. A strong input may power a solid
        // neighbour and weakly feed dust or a device one block behind it, so
        // placement/removal and the four reach-2 component classes probe the
        // fixed O(36) taxicab-2 neighbourhood; attachment components instead
        // wake the six neighbours of their attachment block.
        const FACES: [(i32, i32, i32); 6] = [
            (1, 0, 0),
            (-1, 0, 0),
            (0, 1, 0),
            (0, -1, 0),
            (0, 0, 1),
            (0, 0, -1),
        ];
        let id = source >> 4;
        let cell = self.get(x, y, z);
        // Placement, removal or a different-ID replacement runs the Java
        // `updateNearbyBlocks` path (two-block reach). `source == 0` marks
        // callers that know a block appeared or vanished at this cell.
        // Same-ID metadata flips follow the component's own reach class.
        let changed_kind = source == 0 || cell >> 4 != id;
        let reach_two = changed_kind || matches!(id, 55 | 75 | 76 | 93 | 94 | 149 | 150);
        if reach_two {
            for (dx, dy, dz) in FACES {
                for (ex, ey, ez) in FACES {
                    let (nx, ny, nz) = (x + dx + ex, y + dy + ey, z + dz + ez);
                    if !in_bounds(nx, ny, nz) {
                        continue;
                    }
                    let pos = (nx, ny as u8, nz);
                    match self.get(nx, ny, nz) >> 4 {
                        55 => {
                            self.pending_circuit.insert(pos);
                        }
                        23 | 27 | 29 | 33 | 75 | 76 | 93 | 94 | 149 | 150 | 157 | 158 => {
                            self.pending_devices.insert(pos);
                        }
                        _ => {}
                    }
                }
            }
        } else if matches!(id, 28 | 69 | 70 | 72 | 77 | 131 | 143 | 147 | 148) {
            // Attachment components update the neighbourhood of the block
            // they hang on. The legacy metadata identifies that parent:
            // plates, chests and detector rails sit on the block below;
            // levers and buttons use the torch orientation table (1..4
            // wall faces, everything else the floor).
            let parent = match id {
                69 => match source & 7 {
                    0 | 7 => (0, 1, 0),
                    1 => (-1, 0, 0),
                    2 => (1, 0, 0),
                    3 => (0, 0, -1),
                    4 => (0, 0, 1),
                    _ => (0, -1, 0),
                },
                77 | 143 => match source & 7 {
                    1 => (-1, 0, 0),
                    2 => (1, 0, 0),
                    3 => (0, 0, -1),
                    4 => (0, 0, 1),
                    _ => (0, -1, 0),
                },
                _ => (0, -1, 0),
            };
            let (px, py, pz) = (x + parent.0, y + parent.1, z + parent.2);
            for (ex, ey, ez) in FACES {
                let (nx, ny, nz) = (px + ex, py + ey, pz + ez);
                if !in_bounds(nx, ny, nz) {
                    continue;
                }
                let pos = (nx, ny as u8, nz);
                match self.get(nx, ny, nz) >> 4 {
                    55 => {
                        self.pending_circuit.insert(pos);
                    }
                    23 | 27 | 29 | 33 | 75 | 76 | 93 | 94 | 149 | 150 | 157 | 158 => {
                        self.pending_devices.insert(pos);
                    }
                    _ => {}
                }
            }
        }
    }
    fn wake_leaves(&mut self, x: i32, y: i32, z: i32) {
        for dx in -4..=4 {
            for dz in -4..=4 {
                for dy in -4..=4 {
                    let (nx, ny, nz) = (x + dx, y + dy, z + dz);
                    if in_bounds(nx, ny, nz) && matches!(self.get(nx, ny, nz) >> 4, 18 | 161) {
                        self.pending_ecology.insert((nx, ny as u8, nz));
                    }
                }
            }
        }
    }

    /// Item created when a world tick removes or piston-breaks a block.
    /// Evaluated against the pre-tick world so its legacy metadata survives.
    fn tick_drop_for_change(&self, (x, y, z): Position, next: u16) -> Option<WorldDrop> {
        let old = self.get(x, i32::from(y), z);
        // A piston can replace a fragile torch/rail directly
        // with its head or the last shifted solid. The destroyed
        // attachment still drops an item even if the new cell is
        // non-air. Other replacement paths retain prior behavior.
        if old == 0 || (next != 0 && (next == old || !devices::piston_breakable(old))) {
            return None;
        }
        let pos = (x, i32::from(y), z);
        let id = old >> 4;
        let item_id = match id {
            6 => 6,
            50 => 50,
            55 => 331,
            59 => {
                if old & 7 == 7 {
                    296
                } else {
                    295
                }
            }
            // Piston-destroy reaction still drops the block's
            // *item*, including powered/detector/activator rails.
            27 | 28 | 66 | 157 => id as i16,
            37..=40 => id as i16,
            63 | 68 => 323, // signs use the standing-sign item
            140 => 390,     // flower pot block -> item
            84 => 84,       // jukebox destroyed by a world tick
            25 => 25,       // note block destroyed by a world tick
            65 | 69 | 70 | 72 | 77 | 131 | 143 | 147 | 148 => id as i16,
            132 => 287,       // tripwire drops string
            149 | 150 => 404, // comparator item, not powered block
            30 => 287,        // cobweb without silk touch
            81 | 83 | 111 | 171 => id as i16,
            127 => 351, // cocoa beans (brown dye)
            115 => 372, // nether wart item
            175 => 175, // double-height flower
            75 | 76 => 76,
            93 | 94 => 356,
            141 => 391,
            142 => 392,
            64 if old & 8 == 0 => 324,
            71 if old & 8 == 0 => 330,
            96 => 96,
            18 | 161 => {
                return crate::survival::additional_drop(old, pos, self.fluid_phase)
                    .map(|stack| WorldDrop { pos, stack });
            }
            // Tall grass and ferns have no guaranteed block item; the
            // server's mining path yields at most a probabilistic seed via
            // additional_drop, so tick/piston destruction shares exactly
            // that roll instead of silently discarding the potential seed.
            31 => {
                return crate::survival::additional_drop(old, pos, self.fluid_phase)
                    .map(|stack| WorldDrop { pos, stack });
            }
            _ => return None,
        };
        let stack = crate::inventory::Stack {
            id: item_id,
            count: if id == 127 {
                (1 + ((old & 12) >> 2)) as u8
            } else {
                1
            },
            damage: if id == 127 {
                3 // cocoa item/dye damage
            } else if matches!(id, 6 | 38 | 171 | 175) {
                (old & 15) as i16
            } else {
                0
            },
            nbt: None,
        };
        Some(WorldDrop { pos, stack })
    }

    /// Drop for one merged world-tick change: the attachment/piston rules,
    /// with an explosion fallback for solid cells a blast deletes. Fragile
    /// blocks keep their deterministic tick drop; the fallback never fires
    /// for a cell the rules above already produced.
    fn change_drop(
        &self,
        pos: Position,
        next: u16,
        blast_cells: &std::collections::BTreeSet<Position>,
    ) -> Option<WorldDrop> {
        self.tick_drop_for_change(pos, next).or_else(|| {
            (next == 0 && blast_cells.contains(&pos)).then(|| self.blast_drop_for_cell(pos))?
        })
    }

    /// Item an explosion leaves behind in one cell: the tool-independent
    /// harvest-table item at a stable ~1-in-3 roll keyed on cell and tick.
    fn blast_drop_for_cell(&self, (x, y, z): Position) -> Option<WorldDrop> {
        let old = self.get(x, i32::from(y), z);
        let stack = special::blast_harvest_item(old, (x, i32::from(y), z), self.fluid_phase)?;
        Some(WorldDrop {
            pos: (x, i32::from(y), z),
            stack,
        })
    }

    /// Bounded 20TPS flow/conduction step. IRW save occurs once per tick.
    /// Empty fluid destinations and wire strengths are staged before mutation.
    #[cfg(test)]
    pub fn block_tick(&mut self, path: &Path, budget: usize) -> io::Result<Vec<(i32, i32, i32)>> {
        self.block_tick_inner(path, budget, None, None)
            .map(|(changed, _)| changed)
    }

    /// Tick world blocks together with their materialized ground-item drops.
    /// A detached attachment and the item it creates have one crash-recoverable
    /// world/ground journal transaction; no item is broadcast before commit.
    #[cfg(test)]
    pub fn block_tick_with_ground(
        &mut self,
        path: &Path,
        budget: usize,
        ground: &mut crate::ground_items::GroundItems,
        ground_path: &Path,
    ) -> io::Result<BlockTickResult> {
        self.block_tick_inner(path, budget, Some((ground, ground_path)), None)
    }

    /// Live server tick: world edits, item entities, and decorative tile data
    /// are committed together when support failure or piston moves remove them.
    pub fn block_tick_with_ground_and_decorations(
        &mut self,
        path: &Path,
        budget: usize,
        ground: &mut crate::ground_items::GroundItems,
        ground_path: &Path,
        decorations: &mut crate::decorations::Decorations,
        decoration_path: &Path,
    ) -> io::Result<BlockTickResult> {
        self.block_tick_inner(
            path,
            budget,
            Some((ground, ground_path)),
            Some((decorations, decoration_path)),
        )
    }

    fn block_tick_inner(
        &mut self,
        path: &Path,
        budget: usize,
        mut ground: Option<(&mut crate::ground_items::GroundItems, &Path)>,
        mut decorations: Option<(&mut crate::decorations::Decorations, &Path)>,
    ) -> io::Result<BlockTickResult> {
        let mut committed_drops = Vec::new();
        self.fluid_phase = self.fluid_phase.wrapping_add(1);
        // Snapshot before any TNT movement; disk failure restores exactly
        // the positions and velocities that were durably committed.
        let mut moving_tnt_before = (!self.primed_tnt.is_empty()).then(|| self.primed_tnt.clone());
        let moving_events_before = self.tnt_events.len();
        self.advance_tnt_physics();
        self.piston_sweep_ghosts
            .retain(|_, motion| motion.expires > self.fluid_phase);
        // Lava updates every fourth server tick, water every tick. Delayed
        // lava positions remain queued rather than getting silently dropped.
        let wet: Vec<Position> = self
            .pending_fluid
            .iter()
            .filter(|&&(x, y, z)| {
                // Nether lava flows on every scheduled server tick; in the
                // Overworld and End we retain the slower four-tick cadence.
                !matches!(self.get(x, i32::from(y), z) >> 4, 10 | 11)
                    || self.dimension() == crate::dimensions::Dimension::Nether
                    || self.fluid_phase.is_multiple_of(4)
            })
            .take(budget)
            .copied()
            .collect();
        let wired: Vec<Position> = self.pending_circuit.iter().take(budget).copied().collect();
        let supported: Vec<Position> = self.pending_support.iter().take(budget).copied().collect();
        let mut changes: BTreeMap<Position, u16> = self.ecology_changes(budget);
        // A powered rail or redstone torch can change metadata on the same
        // tick that its supporting block disappears. Never let a device
        // state update resurrect an attachment detached by ecology.
        for (pos, next) in self.device_changes(budget) {
            if changes.get(&pos) != Some(&0) {
                changes.insert(pos, next);
            }
        }
        let (special, blast_cells) = self.special_changes(budget);
        changes.extend(special);
        // Timed redstone components must release power on the authoritative
        // world tick, not merely disappear from the in-memory timer table.
        // Stage their reset in the same durable snapshot as other updates.
        let expired_timers: Vec<Position> = self
            .pending_buttons
            .iter()
            .filter(|&(_, deadline)| self.fluid_phase >= *deadline)
            .take(budget)
            .map(|(&pos, _)| pos)
            .collect();
        for &(x, y, z) in &expired_timers {
            let old = self.get(x, i32::from(y), z);
            let reset = match old >> 4 {
                70 | 72 => old & !1,        // Stone and wooden pressure plates.
                77 | 131 | 143 => old & !8, // Buttons and tripwire hooks.
                132 => old & !1,            // Tripwire: clear triggered, retain attachment.
                147 | 148 => old & !15,     // Weighted analog pressure plates.
                _ => old,
            };
            if reset != old {
                changes.entry((x, y, z)).or_insert(reset);
            }
        }
        for &(x, y, z) in &wet {
            let y = i32::from(y);
            let block = self.get(x, y, z);
            let id = match block >> 4 {
                8 | 9 => 8,
                10 | 11 => 10,
                _ => continue,
            };
            // Water cannot be placed normally in the Nether. Remove any
            // imported or leftover flowing water during the next bounded
            // fluid update without allowing it to spread first.
            if id == 8 && self.dimension() == crate::dimensions::Dimension::Nether {
                changes.insert((x, y as u8, z), 0);
                continue;
            }
            let mut level = block & 15;
            // One level per horizontal step in the Nether; two for lava
            // elsewhere, and one for water in every dimension.
            let horizontal_cost: u16 =
                if id == 10 && self.dimension() != crate::dimensions::Dimension::Nether {
                    2
                } else {
                    1
                };
            let adjacent = [
                (x - 1, y, z),
                (x + 1, y, z),
                (x, y, z - 1),
                (x, y, z + 1),
                (x, y - 1, z),
                (x, y + 1, z),
            ];
            // Resolve water/lava contact before flowing, preserving the
            // source-lava -> obsidian and flowing-lava -> cobblestone rules.
            if id == 10 {
                if adjacent.iter().any(|&(nx, ny, nz)| {
                    in_bounds(nx, ny, nz) && matches!(self.get(nx, ny, nz) >> 4, 8 | 9)
                }) {
                    changes.insert((x, y as u8, z), (if level == 0 { 49 } else { 4 }) << 4);
                    continue;
                }
            } else {
                for &(nx, ny, nz) in &adjacent {
                    if !in_bounds(nx, ny, nz) {
                        continue;
                    }
                    let other = self.get(nx, ny, nz);
                    if matches!(other >> 4, 10 | 11) {
                        changes.insert(
                            (nx, ny as u8, nz),
                            (if other & 15 == 0 { 49 } else { 4 }) << 4,
                        );
                    }
                }
            }
            // A flow cell must be connected to a better upstream level.
            // This makes disconnected rivers recede after their source is
            // removed, instead of leaving permanent unsupported water.
            if level != 0 {
                let above = self.get(x, y + 1, z);
                let above_id = above >> 4;
                let fed_from_above = above_id == id || above_id == id + 1;
                // Falling fluids use metadata level 8, not level 1. They
                // remain falling while fed vertically from their source.
                let mut next = if fed_from_above { 8 } else { 9 };
                let sides = [(x - 1, z), (x + 1, z), (x, z - 1), (x, z + 1)];
                let mut source_neighbors = 0;
                for (nx, nz) in sides {
                    let other = self.get(nx, y, nz);
                    if other >> 4 == id || other >> 4 == id + 1 {
                        if other & 15 == 0 {
                            source_neighbors += 1;
                        }
                        // Falling neighbors (metadata 8) are not a horizontal
                        // upstream source; only stationary lateral flow feeds.
                        if other & 15 < 8 {
                            next = next.min((other & 15) + horizontal_cost);
                        }
                    }
                }
                let solid_below = y > 0 && !matches!(self.get(x, y - 1, z) >> 4, 0 | 8..=11);
                if id == 8 && source_neighbors >= 2 && solid_below {
                    next = 0;
                }
                if next > 8 || (next == 8 && !fed_from_above) {
                    changes.insert((x, y as u8, z), 0);
                    continue;
                }
                if next != level {
                    changes.insert((x, y as u8, z), (id << 4) | next);
                    level = next;
                }
            }
            // Level 7 cannot spread sideways, but it can still fall.
            let down = (x, y - 1, z);
            // Flow down first. Falling lava contacting water below creates
            // stone at the destination rather than replacing the water.
            if in_bounds(down.0, down.1, down.2) {
                let below = self.get(down.0, down.1, down.2);
                if id == 10 && matches!(below >> 4, 8 | 9) {
                    changes.insert((down.0, down.1 as u8, down.2), 1 << 4);
                    continue;
                }
            }
            let falling =
                in_bounds(down.0, down.1, down.2) && self.get(down.0, down.1, down.2) == 0;
            let targets: Vec<(i32, i32, i32)> = if falling {
                vec![down]
            } else if (level & 7) + horizontal_cost > 7 {
                Vec::new()
            } else {
                vec![(x + 1, y, z), (x - 1, y, z), (x, y, z + 1), (x, y, z - 1)]
            };
            for (nx, ny, nz) in targets {
                if !in_bounds(nx, ny, nz) {
                    continue;
                }
                let existing = self.get(nx, ny, nz);
                let next_level = if falling {
                    8
                } else {
                    (level & 7) + horizontal_cost
                };
                let desired = (id << 4) | next_level;
                if existing == 0 || (existing >> 4 == id && existing & 15 > next_level) {
                    let target = (nx, ny as u8, nz);
                    if changes
                        .get(&target)
                        .is_none_or(|&v| v == 0 || (v >> 4 == id && v & 15 > next_level))
                    {
                        changes.insert(target, desired);
                    }
                }
            }
        }

        for &(x, y, z) in &wired {
            let y = i32::from(y);
            let current = self.get(x, y, z);
            if current >> 4 != 55 {
                continue;
            }
            let mut strongest = 0u16;
            // Redstone torches, redstone blocks and strongly powered opaque
            // supports beneath the wire also provide power. Previously this
            // code inspected only horizontal neighbours and could not energize
            // dust placed directly on a powered block.
            strongest = strongest.max(u16::from(self.signal_into((x, y - 1, z), (x, y, z))));
            // Java 1.7.10 wire polls all six faces: a source directly ABOVE
            // the wire (redstone block, pressed button/plate, strongly powered
            // opaque relay) feeds it. Dust is excluded from that query
            // because `signal_into` reports a wire at full strength towards
            // the block beneath it; a vertical wire instead carries its level
            // with the ordinary one-strength decay.
            let above = self.get(x, y + 1, z);
            if above >> 4 == 55 {
                strongest = strongest.max((above & 15).saturating_sub(1));
            } else {
                strongest = strongest.max(u16::from(self.signal_into((x, y + 1, z), (x, y, z))));
            }
            let below = self.get(x, y - 1, z);
            if below >> 4 == 55 {
                strongest = strongest.max((below & 15).saturating_sub(1));
            }
            for (nx, nz) in [(x - 1, z), (x + 1, z), (x, z - 1), (x, z + 1)] {
                // Dust climbs one block when there is air above the
                // current dust, or descends along a block edge.
                let height = if self.get(nx, y, nz) >> 4 == 55 {
                    y
                } else if self.get(nx, y, nz) != 0 && self.get(x, y + 1, z) == 0 {
                    y + 1
                } else {
                    y - 1
                };
                for check_y in [y, height] {
                    if !in_bounds(nx, check_y, nz) {
                        continue;
                    }
                    let power = self.get(nx, check_y, nz);
                    let signal = if power >> 4 == 55 {
                        (power & 15).saturating_sub(1)
                    } else {
                        u16::from(self.signal_into((nx, check_y, nz), (x, y, z)))
                    };
                    strongest = strongest.max(signal);
                }
            }
            if current & 15 != strongest {
                changes.insert((x, y as u8, z), (55 << 4) | strongest);
            }
        }

        // Retry persisted blast edits if their original blocks are untouched.
        for (&(x, y, z), &expected) in self.pending_blast_edits.iter().take(budget) {
            if self.get(x, i32::from(y), z) == expected {
                changes.entry((x, y, z)).or_insert(0);
            }
        }

        // Apply the exact final block changes, after fluid/redstone merging.
        // TNT removed from the world must have a reserved primed-entity slot:
        // overflowing the 4096-entity IRW trailer used to abort both gameplay
        // saves and the final /stop save. Leave excess TNT blocks in place,
        // rather than erasing them or creating an unpersistable entity.
        let detonating = self
            .primed_tnt
            .values()
            .filter(|tnt| tnt.explode_at <= self.fluid_phase)
            .take(4)
            .count();
        let available =
            MAX_PRIMED_TNT.saturating_sub(self.primed_tnt.len().saturating_sub(detonating));
        let mut primed_on_commit = Vec::new();
        let mut deferred = Vec::new();
        let mut pending_chain_additions = BTreeSet::new();
        for (&(x, y, z), &new) in &changes {
            if new == 0 && self.get(x, i32::from(y), z) >> 4 == 46 {
                if primed_on_commit.len() < available {
                    primed_on_commit.push((x, i32::from(y), z));
                } else {
                    deferred.push((x, y, z));
                }
            }
        }
        for pos in deferred {
            if self.tnt_hit_by_blast((pos.0, i32::from(pos.1), pos.2)) {
                pending_chain_additions.insert(pos);
            }
            changes.remove(&pos);
        }

        // A burst can clear hundreds of generated stone/dirt cells, each
        // of which creates a new sparse edit. Near the legacy IRW 65,536-edit
        // capacity, never let the entire world tick or /stop fail because
        // the blast would allocate more overrides than can be persisted.
        // Prefer deletions of existing edits; defer excess new overrides.
        let released = changes
            .iter()
            .filter(|(&(x, y, z), &next)| {
                self.edits.contains_key(&(x, y, z)) && next == self.base_block(x, y, z)
            })
            .count();
        let mut remaining_edit_slots =
            MAX_EDITS.saturating_sub(self.edits.len().saturating_sub(released));
        let mut over_budget = Vec::new();
        for (&(x, y, z), &next) in &changes {
            if !self.edits.contains_key(&(x, y, z)) && next != self.base_block(x, y, z) {
                if remaining_edit_slots == 0 {
                    over_budget.push((x, y, z));
                } else {
                    remaining_edit_slots -= 1;
                }
            }
        }
        let mut delayed_blast = BTreeMap::new();
        for pos in over_budget {
            if blast_cells.contains(&pos)
                && changes.get(&pos) == Some(&0)
                && self.get(pos.0, i32::from(pos.1), pos.2) >> 4 != 46
                && !self.pending_blast_edits.contains_key(&pos)
                && self.pending_blast_edits.len() + delayed_blast.len() < MAX_PENDING_BLAST
            {
                delayed_blast.insert(pos, self.get(pos.0, i32::from(pos.1), pos.2));
            }
            if changes.get(&pos) == Some(&0)
                && self.get(pos.0, i32::from(pos.1), pos.2) >> 4 == 46
                && (self.pending_chain_tnt.contains(&pos)
                    || self.tnt_hit_by_blast((pos.0, i32::from(pos.1), pos.2)))
            {
                pending_chain_additions.insert(pos);
            }
            changes.remove(&pos);
        }
        // Block supports must not disappear unless every corresponding
        // item can also be stored. On a full ground pool, keep the original
        // block in the world and retry its support check on a later tick.
        // This applies to regular support detachments and piston breakage.
        let mut deferred_drops = Vec::new();
        if let Some((ground, _)) = ground.as_ref() {
            let mut reserved = 0usize;
            for (&pos, &next) in &changes {
                let mut needed = usize::from(self.change_drop(pos, next, &blast_cells).is_some());
                if let Some((stored, _)) = decorations.as_ref() {
                    let old_id = self.get(pos.0, i32::from(pos.1), pos.2) >> 4;
                    if old_id != next >> 4 {
                        let at = (pos.0, i32::from(pos.1), pos.2);
                        if old_id == 84 && stored.record(at).is_some() {
                            needed += 1;
                        }
                        if old_id == 140 && stored.pot(at).is_some() {
                            needed += 1;
                        }
                    }
                }
                if needed != 0 {
                    if reserved + needed > 256 || !ground.has_capacity_for(reserved + needed) {
                        deferred_drops.push(pos);
                    } else {
                        reserved += needed;
                    }
                }
            }
            for pos in &deferred_drops {
                changes.remove(pos);
            }
        }
        // Never spawn an entity for a TNT block whose removal was dropped by
        // the edit budget. Otherwise /stop persists a TNT block AND entity.
        primed_on_commit.retain(|&(x, y, z)| changes.get(&(x, y as u8, z)) == Some(&0));

        // Persist newly delayed explosions and discard entries only when
        // their block change has committed or its original block is gone.
        let finished_blast: Vec<_> = self
            .pending_blast_edits
            .iter()
            .take(budget)
            .filter(|&(pos, &expected)| {
                changes.contains_key(pos) || self.get(pos.0, i32::from(pos.1), pos.2) != expected
            })
            .map(|(&pos, _)| pos)
            .collect();
        let blast_queue_mutates = !finished_blast.is_empty() || !delayed_blast.is_empty();
        let mut pending_blast_before =
            blast_queue_mutates.then(|| self.pending_blast_edits.clone());
        for pos in finished_blast {
            // A replay removed by the edit budget is still pending.
            if changes.contains_key(&pos)
                || self
                    .pending_blast_edits
                    .get(&pos)
                    .is_some_and(|&expected| self.get(pos.0, i32::from(pos.1), pos.2) != expected)
            {
                self.pending_blast_edits.remove(&pos);
            }
        }
        self.pending_blast_edits.extend(delayed_blast);
        let pending_blast_changed = pending_blast_before
            .as_ref()
            .is_some_and(|before| *before != self.pending_blast_edits);

        // The pending chain is in TNT2, so save failures must also roll this
        // queue back, just like the primed entities and sparse block edits.
        let stale: Vec<_> = self
            .pending_chain_tnt
            .iter()
            .take(budget)
            .copied()
            .filter(|&(x, y, z)| self.get(x, i32::from(y), z) >> 4 != 46)
            .collect();
        let pending_will_change = !stale.is_empty()
            || pending_chain_additions
                .iter()
                .any(|pos| !self.pending_chain_tnt.contains(pos))
            || primed_on_commit
                .iter()
                .any(|&(x, y, z)| self.pending_chain_tnt.contains(&(x, y as u8, z)));
        // Avoid copying a potentially 65k-position queue on quiet ticks.
        let mut pending_chain_before = pending_will_change.then(|| self.pending_chain_tnt.clone());
        for pos in pending_chain_additions {
            self.pending_chain_tnt.insert(pos);
        }
        for pos in stale {
            self.pending_chain_tnt.remove(&pos);
        }
        // Advance the primed entity state BEFORE the atomic IRW snapshot.
        // On any storage failure, undo the state and newly queued packets.
        // Do not clone up to 4096 TNT entities on quiet 20TPS ticks.
        // Only due detonations or new block ignitions mutate this state.
        let mut primed_before = moving_tnt_before.take().or_else(|| {
            (detonating != 0 || !primed_on_commit.is_empty()).then(|| self.primed_tnt.clone())
        });
        let tnt_events_before = moving_events_before;
        if primed_before.is_some() {
            self.finalize_tnt(&primed_on_commit);
        }
        // Keep pending markers visible until the shortened fuse is selected.
        for &(x, y, z) in &primed_on_commit {
            self.pending_chain_tnt.remove(&(x, y as u8, z));
        }
        let pending_chain_changed = pending_chain_before
            .as_ref()
            .is_some_and(|before| *before != self.pending_chain_tnt);
        let tnt_changed = primed_before.is_some();

        // The pre-change block for every cell: removals must keep the
        // removed block's reach class even though the cell is air by the
        // time the wake runs after commit.
        let old_blocks: BTreeMap<Position, u16> = changes
            .keys()
            .map(|&p| (p, self.get(p.0, i32::from(p.1), p.2)))
            .collect();

        if !changes.is_empty() {
            // Decaying oak leaves may yield a sapling or apple. Stage these
            // before mutation, but expose them only after a successful save.
            let mut detached_drops: Vec<WorldDrop> = changes
                .iter()
                .filter_map(|(&pos, &next)| self.change_drop(pos, next, &blast_cells))
                .take(256)
                .collect();
            // A falling flower pot carries its flower; a removed jukebox
            // contains a separate music disc. Neither may be lost when the
            // block and its decorative sidecar are removed by a world tick.
            let mut decoration_positions = Vec::new();
            if let Some((stored, _)) = decorations.as_ref() {
                for (&(x, y, z), &next) in &changes {
                    let old_id = self.get(x, i32::from(y), z) >> 4;
                    if old_id == next >> 4 || !matches!(old_id, 25 | 63 | 68 | 84 | 140 | 144) {
                        continue;
                    }
                    let at = (x, i32::from(y), z);
                    decoration_positions.push(at);
                    if old_id == 84 {
                        if let Some(id) = stored.record(at) {
                            detached_drops.push(WorldDrop {
                                pos: at,
                                stack: crate::inventory::Stack {
                                    id,
                                    count: 1,
                                    damage: 0,
                                    nbt: None,
                                },
                            });
                        }
                    } else if old_id == 140 {
                        if let Some(stack) = stored.pot(at) {
                            detached_drops.push(WorldDrop { pos: at, stack });
                        }
                    }
                }
            }
            let dirty_light: Vec<_> = changes
                .iter()
                .filter_map(|(&(x, y, z), &new)| {
                    let old = self.get(x, i32::from(y), z);
                    (lighting::lighting_signature(old) != lighting::lighting_signature(new))
                        .then_some((x, z, old, new))
                })
                .collect();
            let piston_actions: Vec<_> = changes
                .iter()
                .filter_map(|(&(x, y, z), &new)| {
                    let old = self.get(x, i32::from(y), z);
                    (matches!(old >> 4, 29 | 33) && old >> 4 == new >> 4 && (old ^ new) & 8 != 0)
                        .then_some(PistonAction {
                            pos: (x, i32::from(y), z),
                            block_id: old >> 4,
                            facing: (old & 7) as u8,
                            extending: new & 8 != 0,
                        })
                })
                .collect();
            // Conservative swept AABB coverage over three simulation ticks.
            // This does not replace 1.7.10's moving-piston tile-entity model.
            let mut swept = BTreeMap::new();
            for action in &piston_actions {
                let (dx, dy, dz) = match action.facing {
                    0 => (0, -1, 0),
                    1 => (0, 1, 0),
                    2 => (0, 0, -1),
                    3 => (0, 0, 1),
                    4 => (-1, 0, 0),
                    _ => (1, 0, 0),
                };
                for step in 1..=13 {
                    let (x, y, z) = (
                        action.pos.0 + dx * step,
                        action.pos.1 + dy * step,
                        action.pos.2 + dz * step,
                    );
                    if !in_bounds(x, y, z) {
                        break;
                    }
                    let position = (x, y as u8, z);
                    let before = self.get(x, y, z);
                    if changes.get(&position).is_some_and(|&after| before != after) {
                        swept
                            .entry(position)
                            .or_insert((action.facing, action.extending));
                    }
                }
            }
            let fired_devices: Vec<_> = changes
                .iter()
                .filter_map(|(&(x, y, z), &new)| {
                    let old = self.get(x, i32::from(y), z);
                    ((matches!(new >> 4, 23 | 158)
                        && new >> 4 == old >> 4
                        && old & 8 == 0
                        && new & 8 != 0)
                        || (new >> 4 == 137 && old >> 4 == 137 && old & 1 == 0 && new & 1 != 0))
                        .then_some((x, i32::from(y), z))
                })
                .collect();
            let undo: Vec<(Position, Option<u16>)> = changes
                .keys()
                .map(|&p| (p, self.edits.get(&p).copied()))
                .collect();
            for (&position, &block) in &changes {
                self.set_gravity_cell(position, block);
            }
            let mut committed_pool = None;
            let mut committed_decorations = None;
            let saved = if self.edits.len() > MAX_EDITS {
                Err(invalid("fluid or redstone exceeds world edit budget"))
            } else if (ground.is_some() && !detached_drops.is_empty())
                || (decorations.is_some() && !decoration_positions.is_empty())
            {
                (|| -> io::Result<()> {
                    let mut changes = vec![(path, self.encoded()?)];
                    let mut next_pool = None;
                    if !detached_drops.is_empty() {
                        if let Some((pool, ground_path)) = ground.as_ref() {
                            let positions = detached_drops
                                .iter()
                                .map(|drop| (drop.stack, drop.pos))
                                .collect::<Vec<_>>();
                            let (staged, spawned) = pool.stage_put_at_positions(
                                &positions,
                                crate::ground_items::DropSource::BlockBreak,
                            )?;
                            changes.push((*ground_path, staged.encoded()?));
                            next_pool = Some((staged, spawned));
                        }
                    }
                    let mut next_decorations = None;
                    if !decoration_positions.is_empty() {
                        if let Some((stored, decoration_path)) = decorations.as_ref() {
                            let staged = stored.staged_remove_many(&decoration_positions)?;
                            changes.push((*decoration_path, staged.encoded()?));
                            next_decorations = Some(staged);
                        }
                    }
                    crate::journal::commit(&path.with_extension("pending-txn.json"), &changes)?;
                    committed_pool = next_pool;
                    committed_decorations = next_decorations;
                    Ok(())
                })()
            } else {
                self.save(path)
            };
            if let Err(error) = saved {
                if let Some(before) = primed_before.take() {
                    self.primed_tnt = before;
                }
                if let Some(before) = pending_chain_before.take() {
                    self.pending_chain_tnt = before;
                }
                if let Some(before) = pending_blast_before.take() {
                    self.pending_blast_edits = before;
                }
                self.tnt_events.truncate(tnt_events_before);
                self.comparator_ready.clear();
                self.pending_torch_extinguishes.clear();
                for (pos, original) in undo {
                    match original {
                        Some(block) => {
                            self.edits.insert(pos, block);
                        }
                        None => {
                            self.edits.remove(&pos);
                        }
                    }
                }
                return Err(error);
            }
            if let Some((pool, spawned)) = committed_pool {
                if let Some((live, _)) = ground.as_mut() {
                    **live = pool;
                }
                committed_drops = spawned;
            } else {
                // Preserve the stand-alone block_tick API used by existing
                // offline tests and tools, which still drain these events.
                self.pending_drops.extend(detached_drops);
            }
            if let Some(staged) = committed_decorations {
                if let Some((live, _)) = decorations.as_mut() {
                    **live = staged;
                }
            }
            self.pending_device_activations.extend(fired_devices);
            self.pending_piston_actions.extend(piston_actions);
            for (position, (facing, extending)) in swept {
                if self.piston_sweep_ghosts.len() >= 2048
                    && !self.piston_sweep_ghosts.contains_key(&position)
                {
                    break;
                }
                self.piston_sweep_ghosts.insert(
                    position,
                    PistonSweep {
                        expires: self.fluid_phase.saturating_add(3),
                        facing,
                        extending,
                    },
                );
            }
            for (x, z, old, new) in dirty_light {
                self.mark_lighting_changed(x, z, old, new);
            }
        } else if !self.comparator_ready.is_empty()
            || tnt_changed
            || pending_chain_changed
            || pending_blast_changed
            || (!self.primed_tnt.is_empty() && self.fluid_phase.is_multiple_of(20))
        {
            // Analog-only updates need a successful save even when the
            // comparator's on/off block ID has not changed.
            if let Err(error) = self.save(path) {
                if let Some(before) = primed_before.take() {
                    self.primed_tnt = before;
                }
                if let Some(before) = pending_chain_before.take() {
                    self.pending_chain_tnt = before;
                }
                if let Some(before) = pending_blast_before.take() {
                    self.pending_blast_edits = before;
                }
                self.tnt_events.truncate(tnt_events_before);
                self.comparator_ready.clear();
                self.pending_torch_extinguishes.clear();
                return Err(error);
            }
        }

        // Count only extinguishes that were actually committed; otherwise a
        // failed world save could burn out a torch that never switched off.
        for pos in std::mem::take(&mut self.pending_torch_extinguishes) {
            if self.get(pos.0, i32::from(pos.1), pos.2) >> 4 != 75 {
                continue;
            }
            let toggles = self.torch_toggle_history.entry(pos).or_default();
            while toggles
                .front()
                .is_some_and(|&tick| self.fluid_phase.saturating_sub(tick) > 60)
            {
                toggles.pop_front();
            }
            toggles.push_back(self.fluid_phase);
            if toggles.len() >= 8 {
                self.torch_burnout_until
                    .insert(pos, self.fluid_phase.saturating_add(160));
            }
        }

        // Publish analog changes only after the block snapshot committed.
        // Same-output-state comparator strength changes still wake nearby dust.
        let ready = std::mem::take(&mut self.comparator_ready);
        for (pos, strength) in ready {
            if self.get(pos.0, i32::from(pos.1), pos.2) >> 4 == 150 && strength > 0 {
                self.comparator_outputs.insert(pos, strength);
            } else {
                self.comparator_outputs.remove(&pos);
            }
            self.wake_block_updates(pos.0, i32::from(pos.1), pos.2);
        }
        for pos in wet {
            self.pending_fluid.remove(&pos);
        }
        for pos in wired {
            self.pending_circuit.remove(&pos);
        }
        for pos in supported {
            self.pending_support.remove(&pos);
        }
        // Capacity-deferred blocks retain a wake-up marker, even if they
        // were in this tick's processed support set.
        for pos in deferred_drops {
            self.pending_support.insert(pos);
        }
        // Clear timers only after the world save succeeded, so a storage
        // failure cannot silently leave a permanently powered component.
        for pos in expired_timers {
            self.pending_buttons.remove(&pos);
        }
        let mut changed = Vec::with_capacity(changes.len());
        for (&(x, y, z), &old) in &old_blocks {
            changed.push((x, i32::from(y), z));
            self.wake_block_updates_with_source(x, i32::from(y), z, old);
        }
        Ok((changed, committed_drops))
    }

    /// Commit a creeper explosion as one durable world transition.
    ///
    /// The former handler saved the entire IRW file once for EACH of up to
    /// 64 broken blocks while holding the shared World mutex. On Windows this
    /// could stall player movement and leave a half-exploded world on a failed
    /// save. Select from the original state, then publish only after one save.
    /// Returns the changed cells plus the harvest items the blast yields;
    /// the caller commits them to the ground pool afterwards, mirroring Mob
    /// loot so a crash loses items rather than duplicating them.
    pub fn creeper_blast_and_save(
        &mut self,
        path: &Path,
        center: (i32, i32, i32),
        radius: f64,
    ) -> io::Result<CreeperBlastResult> {
        if !radius.is_finite() || !(0.0..=4.0).contains(&radius) {
            return Err(invalid("invalid creeper explosion radius"));
        }
        let (cx, cy, cz) = center;
        let mut changed = Vec::new();
        'blast: for y in (cy - 3).max(1)..=(cy + 3).min(254) {
            for x in cx - 3..=cx + 3 {
                for z in cz - 3..=cz + 3 {
                    if !in_bounds(x, y, z) {
                        continue;
                    }
                    let distance_squared = i64::from(x - cx).pow(2)
                        + i64::from(y - cy).pow(2)
                        + i64::from(z - cz).pow(2);
                    if (distance_squared as f64) > radius * radius {
                        continue;
                    }
                    let previous = self.get(x, y, z);
                    if previous == 0 || !special::blast_breakable(previous >> 4) {
                        continue;
                    }
                    changed.push((x, y, z, previous));
                    if changed.len() == 64 {
                        break 'blast;
                    }
                }
            }
        }
        if changed.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        // Snapshot the harvest items from the original blocks before the
        // blast mutates them; the roll is keyed on cell + tick so a retry of
        // the same tick is stable, and only a committed removal yields an item.
        let drops: Vec<WorldDrop> = changed
            .iter()
            .filter_map(|&(x, y, z, previous)| {
                special::blast_harvest_item(previous, (x, y, z), self.fluid_phase).map(|stack| {
                    WorldDrop {
                        pos: (x, y, z),
                        stack,
                    }
                })
            })
            .collect();
        let mut next = self.clone();
        for &(x, y, z, previous) in &changed {
            let key = (x, y as u8, z);
            if next.base_block(x, y as u8, z) == 0 {
                next.edits.remove(&key);
            } else {
                next.edits.insert(key, 0);
            }
            if next.edits.len() > MAX_EDITS {
                return Err(invalid("creeper explosion exceeds world edit capacity"));
            }
            next.mark_lighting_changed(x, z, previous, 0);
            next.wake_gravity(x, y, z);
            next.wake_block_updates(x, y, z);
            if matches!(previous >> 4, 17 | 162) {
                next.wake_leaves(x, y, z);
            }
        }
        next.save(path)?;
        *self = next;
        Ok((
            changed.into_iter().map(|(x, y, z, _)| (x, y, z)).collect(),
            drops,
        ))
    }

    /// Locate the other half of an intact 1.7.10 bed or door before mining.
    /// Matching block IDs, orientation and opposing half bits prevent an
    /// unrelated neighboring block from being destroyed.
    pub fn mining_partner(&self, x: i32, y: i32, z: i32) -> Option<(i32, i32, i32)> {
        if !in_bounds(x, y, z) {
            return None;
        }
        let block = self.get(x, y, z);
        let id = block >> 4;
        let head_or_upper = block & 8 != 0;
        let partner = match id {
            64 | 71 => (x, if head_or_upper { y - 1 } else { y + 1 }, z),
            26 => {
                // 1.7.10 bed facing: 0=south, 1=west, 2=north, 3=east.
                let (dx, dz) = match block & 3 {
                    0 => (0, 1),
                    1 => (-1, 0),
                    2 => (0, -1),
                    _ => (1, 0),
                };
                if head_or_upper {
                    (x - dx, y, z - dz)
                } else {
                    (x + dx, y, z + dz)
                }
            }
            _ => return None,
        };
        if !in_bounds(partner.0, partner.1, partner.2) {
            return None;
        }
        let other = self.get(partner.0, partner.1, partner.2);
        (other >> 4 == id
            && (other & 8 != 0) != head_or_upper
            && (id != 26 || other & 3 == block & 3))
            .then_some(partner)
    }

    /// Persist a small related block edit (such as the two bed halves) as
    /// one world snapshot, never exposing a half-built object to clients.
    pub fn update_many_and_save(
        &mut self,
        path: &Path,
        changes: &[(i32, i32, i32, u16)],
    ) -> io::Result<bool> {
        if changes.is_empty() || changes.len() > 2 {
            return Err(invalid("invalid batch size"));
        }
        let mut next = self.clone();
        let mut seen = BTreeSet::new();
        let mut changed = false;
        for &(x, y, z, block) in changes {
            if !in_bounds(x, y, z) || block >> 4 > 255 || !seen.insert((x, y, z)) {
                return Err(invalid("invalid batched block update"));
            }
            let previous = next.get(x, y, z);
            if previous == block {
                continue;
            }
            let key = (x, y as u8, z);
            if block == next.base_block(x, y as u8, z) {
                next.edits.remove(&key);
            } else {
                next.edits.insert(key, block);
            }
            if next.edits.len() > MAX_EDITS {
                return Err(invalid("too many edited blocks"));
            }
            next.wake_gravity(x, y, z);
            next.wake_block_updates_with_source(x, y, z, previous);
            changed = true;
        }
        if changed {
            next.save(path)?;
            *self = next;
        }
        Ok(changed)
    }
    /// Prepare a single player-mined cell without publishing an IRW file.
    /// Pair this candidate with inventory, tile-entity and ground-item
    /// snapshots in journal::commit, and swap the live World only on success.
    pub fn stage_mining_removal(&self, x: i32, y: i32, z: i32) -> io::Result<Option<Self>> {
        if !in_bounds(x, y, z) {
            return Ok(None);
        }
        let previous = self.get(x, y, z);
        if previous == 0 {
            return Ok(None);
        }
        let mut next = self.clone();
        let key = (x, y as u8, z);
        if next.base_block(x, y as u8, z) == 0 {
            next.edits.remove(&key);
        } else {
            next.edits.insert(key, 0);
        }
        if next.edits.len() > MAX_EDITS {
            return Err(invalid("mining would exceed world edit capacity"));
        }
        next.pending_blast_edits.remove(&key);
        next.mark_lighting_changed(x, z, previous, 0);
        next.wake_gravity(x, y, z);
        next.wake_block_updates(x, y, z);
        if matches!(previous >> 4, 17 | 162) {
            next.wake_leaves(x, y, z);
        }
        next.encoded()?;
        Ok(Some(next))
    }

    pub fn update_and_save(
        &mut self,
        path: &Path,
        x: i32,
        y: i32,
        z: i32,
        block: u16,
    ) -> io::Result<bool> {
        if !in_bounds(x, y, z) || block >> 4 > 255 {
            return Ok(false);
        }
        // Vanilla 1.7.10 water bucket evaporation: reject placement before
        // creating a persisted water block in the Nether.
        if self.dimension() == crate::dimensions::Dimension::Nether && matches!(block >> 4, 8 | 9) {
            return Ok(false);
        }
        let previous = self.get(x, y, z);
        if previous == block {
            return Ok(false);
        }
        let key = (x, y as u8, z);
        let old = self.edits.get(&key).copied();
        if block == self.base_block(x, y as u8, z) {
            self.edits.remove(&key);
        } else {
            if old.is_none() && self.edits.len() >= MAX_EDITS {
                return Err(invalid("too many changed blocks"));
            }
            self.edits.insert(key, block);
        }
        // A player's newer edit cancels an older delayed explosion. Save
        // the cancellation together with the new block, not after it.
        let deferred_before = self.pending_blast_edits.remove(&key);
        if let Err(e) = self.save(path) {
            match old {
                Some(value) => {
                    self.edits.insert(key, value);
                }
                None => {
                    self.edits.remove(&key);
                }
            }
            if let Some(value) = deferred_before {
                self.pending_blast_edits.insert(key, value);
            }
            return Err(e);
        }
        self.mark_lighting_changed(x, z, previous, block);
        self.wake_gravity(x, y, z);
        self.wake_block_updates_with_source(x, y, z, previous);
        if matches!(previous >> 4, 17 | 162) || matches!(block >> 4, 17 | 162) {
            self.wake_leaves(x, y, z);
        }
        Ok(true)
    }
    /// Opt-in E46 bridge for one existing Overworld Anvil chunk.
    /// Uses the same multi-block redo transaction as atomic related edits.
    #[allow(dead_code)] // Deliberately not enabled in the live IRW save worker.
    pub fn update_and_flush_existing_anvil(
        &mut self,
        path: &Path,
        x: i32,
        y: i32,
        z: i32,
        block: u16,
    ) -> io::Result<bool> {
        self.update_many_and_flush_existing_anvil(path, &[(x, y, z, block)])
    }

    /// E46 opt-in bridge for up to 32 explicit block changes across at most
    /// seven EXISTING Anvil regions (the eighth redo participant is IRW).
    ///
    /// Check that the old IRW disk image matches this exact live generation
    /// and that EVERY touched Anvil block matches the IRW source before
    /// committing ANY changes. The existing redo journal then publishes the
    /// next IRW snapshot and all region images together, not one at a time.
    /// This does NOT activate Anvil as the live server's primary store.
    #[allow(dead_code)] // Requires explicit migration validation before use.
    pub fn update_many_and_flush_existing_anvil(
        &mut self,
        path: &Path,
        changes: &[(i32, i32, i32, u16)],
    ) -> io::Result<bool> {
        if changes.is_empty() || changes.len() > 32 {
            return Err(invalid("E46 Anvil batch must contain 1..32 blocks"));
        }
        if self.dimension() != crate::dimensions::Dimension::Overworld {
            return Err(invalid("E46 Anvil block bridge supports Overworld only"));
        }
        let (bound_path, session) = self
            .save_session
            .as_ref()
            .ok_or_else(|| invalid("E46 Anvil block write requires session.lock"))?;
        if bound_path != path {
            return Err(invalid("Anvil block write path differs from bound world"));
        }

        // Validate the whole request before even considering an early no-op.
        // A duplicate is not a legitimate multi-block transaction: it could
        // hide an inconsistent final state in a last-writer-wins map.
        let mut seen = BTreeSet::new();
        let mut different = Vec::new();
        for &(x, y, z, block) in changes {
            if !in_bounds(x, y, z) || block >> 4 > 255 || !seen.insert((x, y, z)) {
                return Err(invalid("E46 invalid or duplicate Anvil block change"));
            }
            let previous = self.get(x, y, z);
            if previous != block {
                different.push((x, y, z, previous, block));
            }
        }
        if different.is_empty() {
            return Ok(false);
        }

        // Construct but do NOT publish the next world generation. All checks,
        // disk writes and journal replay gates precede the memory transition.
        let old_irw = self.encoded()?;
        if fs::read(path)? != old_irw {
            return Err(invalid("E46 IRW memory and disk differ before Anvil save"));
        }
        let mut next = self.clone();
        let mut regions = BTreeSet::new();
        for &(x, y, z, _, block) in &different {
            let key = (x, y as u8, z);
            if block == next.base_block(x, y as u8, z) {
                next.edits.remove(&key);
            } else {
                if !next.edits.contains_key(&key) && next.edits.len() >= MAX_EDITS {
                    return Err(invalid("too many changed blocks for E46 Anvil save"));
                }
                next.edits.insert(key, block);
            }
            regions.insert((x.div_euclid(512), z.div_euclid(512)));
        }
        if regions.len() > 7 {
            return Err(invalid("E46 Anvil batch exceeds seven region participants"));
        }
        let next_irw = next.encoded()?;
        // The old and new byte images are now immutable while we hold the OS
        // session lock. Other Rust saves must obtain this same session lock.
        let session = Arc::clone(session);
        let mut lock = session
            .lock()
            .map_err(|_| invalid("E46 session lock mutex poisoned"))?;
        lock.verify()?;
        if path.parent() != Some(lock.world_dir()) {
            return Err(invalid("E46 Anvil world must be in locked root directory"));
        }
        let mut source_images = BTreeMap::new();
        for &(rx, rz) in &regions {
            let region_path = lock
                .world_dir()
                .join("region")
                .join(format!("r.{rx}.{rz}.mca"));
            let metadata = fs::symlink_metadata(&region_path)?;
            if !metadata.file_type().is_file()
                || metadata.len() < 8192
                || metadata.len() > 8 * 1024 * 1024
            {
                return Err(invalid("E46 invalid or oversized Anvil source region"));
            }
            source_images.insert((rx, rz), fs::read(&region_path)?);
        }
        // Reuse a decoded chunk per (cx, cz) to keep the preflight bounded.
        // Never trust just the updated NBT: compare every old block state.
        let mut original_chunks = BTreeMap::new();
        for &(x, y, z, previous, _) in &different {
            let chunk_pos = (x.div_euclid(16), z.div_euclid(16));
            if let std::collections::btree_map::Entry::Vacant(entry) =
                original_chunks.entry(chunk_pos)
            {
                let (cx, cz) = chunk_pos;
                let snapshot = &source_images[&(cx.div_euclid(32), cz.div_euclid(32))];
                let mut reader = fastanvil::Region::from_stream(std::io::Cursor::new(snapshot))
                    .map_err(|error| io::Error::other(error.to_string()))?;
                let bytes = reader
                    .read_chunk(cx.rem_euclid(32) as usize, cz.rem_euclid(32) as usize)
                    .map_err(|error| io::Error::other(error.to_string()))?
                    .ok_or_else(|| invalid("E46 dirty save requires existing Anvil chunks"))?;
                entry.insert(crate::legacy_nbt::parse_chunk(&bytes, cx, cz)?);
            }
            let original = &original_chunks[&chunk_pos];
            let index = (y as usize % 16) * 256
                + z.rem_euclid(16) as usize * 16
                + x.rem_euclid(16) as usize;
            let (old_id, old_meta) = original
                .level
                .sections
                .iter()
                .find(|section| section.y == (y / 16) as i8)
                .and_then(|section| section.block_at(index))
                .unwrap_or((0, 0));
            if (old_id << 4) | u16::from(old_meta) != previous {
                return Err(invalid("E46 Anvil block disagrees with authoritative IRW"));
            }
        }
        let dirty: Vec<_> = different
            .iter()
            .map(|&(x, y, z, _, block)| (x, y, z, block))
            .collect();
        crate::legacy_region_rewrite::flush_irw_block_edits_under_lock_expected(
            &mut lock,
            crate::dimensions::Dimension::Overworld,
            &dirty,
            &source_images,
            path,
            &old_irw,
            &next_irw,
        )?;
        drop(lock);
        // Block wake queues, lighting and leaves become visible only after
        // every participant of the redo transaction was published.
        for (x, y, z, previous, block) in different {
            next.mark_lighting_changed(x, z, previous, block);
            next.wake_gravity(x, y, z);
            next.wake_block_updates_with_source(x, y, z, previous);
            if matches!(previous >> 4, 17 | 162) || matches!(block >> 4, 17 | 162) {
                next.wake_leaves(x, y, z);
            }
        }
        *self = next;
        Ok(true)
    }

    /// E46 opt-in: atomically add ONE previously absent Anvil chunk together
    /// with the next IRW image after 1..32 explicit block edits inside it.
    ///
    /// Restricted to pristine flat Overworld chunks: until native container
    /// state is transactionally migrated, we cannot safely synthesize NBT
    /// for a chunk that has already been modified or generated elsewhere.
    /// Existing chunks must use update_many_and_flush_existing_anvil instead.
    #[allow(dead_code)] // Not wired to live block/tick saves.
    pub fn update_many_and_create_missing_anvil_chunk(
        &mut self,
        path: &Path,
        changes: &[(i32, i32, i32, u16)],
    ) -> io::Result<()> {
        if self.generation != Generation::Flat
            || self.dimension() != crate::dimensions::Dimension::Overworld
        {
            return Err(invalid("E46 new Anvil chunks require flat Overworld"));
        }
        if changes.is_empty() || changes.len() > 32 {
            return Err(invalid("E46 new-chunk batch must contain 1..32 blocks"));
        }
        let (bound, session) = self
            .save_session
            .as_ref()
            .ok_or_else(|| invalid("E46 new chunk requires bound session.lock"))?;
        if bound != path {
            return Err(invalid("E46 new chunk IRW path differs from bound session"));
        }
        let mut seen = BTreeSet::new();
        let mut target_chunk = None;
        for &(x, y, z, block) in changes {
            let chunk = (x.div_euclid(16), z.div_euclid(16));
            if !in_bounds(x, y, z)
                || block >> 4 > 255
                || block == self.get(x, y, z)
                || !seen.insert((x, y, z))
                || target_chunk.is_some_and(|existing| existing != chunk)
            {
                return Err(invalid("E46 invalid or cross-chunk block insertion"));
            }
            target_chunk = Some(chunk);
        }
        let (cx, cz) = target_chunk.ok_or_else(|| invalid("missing target chunk"))?;
        if self
            .edits
            .keys()
            .any(|&(x, _, z)| x.div_euclid(16) == cx && z.div_euclid(16) == cz)
        {
            return Err(invalid("E46 will not synthesize a previously edited chunk"));
        }
        let old_irw = self.encoded()?;
        if fs::read(path)? != old_irw {
            return Err(invalid("E46 new chunk IRW memory/disk image mismatch"));
        }
        let mut next = self.clone();
        for &(x, y, z, block) in changes {
            let key = (x, y as u8, z);
            if block == next.base_block(x, y as u8, z) {
                next.edits.remove(&key);
            } else {
                if !next.edits.contains_key(&key) && next.edits.len() >= MAX_EDITS {
                    return Err(invalid("E46 new chunk exceeds IRW edit budget"));
                }
                next.edits.insert(key, block);
            }
        }
        let next_irw = next.encoded()?;
        // Reuse the same 1.7.10 section/heightmap encoder as the offline
        // exporter. Flat pristine chunks contain no existing native tiles.
        let encoded_chunk = crate::anvil_export::nbt_for_chunk(&next, cx, cz, &[], &[])?;
        let mut chunk = crate::legacy_nbt::parse_chunk(&encoded_chunk, cx, cz)?;
        // Export's constant lighting placeholders are NOT a live relight.
        chunk
            .level
            .extra
            .insert("LightPopulated".to_owned(), fastnbt::Value::Byte(0));
        let encoded_chunk = fastnbt::to_bytes(&chunk)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))?;
        crate::legacy_nbt::parse_chunk(&encoded_chunk, cx, cz)?;

        let session = Arc::clone(session);
        let mut lock = session
            .lock()
            .map_err(|_| invalid("E46 new chunk session mutex poisoned"))?;
        lock.verify()?;
        if path.parent() != Some(lock.world_dir()) {
            return Err(invalid("E46 new chunk world path outside locked root"));
        }
        let (rx, rz) = (cx.div_euclid(32), cz.div_euclid(32));
        let region_path = lock
            .world_dir()
            .join("region")
            .join(format!("r.{rx}.{rz}.mca"));
        let source = match fs::symlink_metadata(&region_path) {
            Ok(meta) if meta.file_type().is_file() => {
                if meta.len() < 8192 || meta.len() > 8 * 1024 * 1024 {
                    return Err(invalid("E46 new chunk source region size invalid"));
                }
                Some(fs::read(&region_path)?)
            }
            Ok(_) => return Err(invalid("E46 new chunk source region must be regular file")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        crate::legacy_region_rewrite::insert_irw_chunks_under_lock_expected(
            &mut lock,
            crate::dimensions::Dimension::Overworld,
            &[((cx, cz), encoded_chunk.as_slice())],
            &BTreeMap::from([((rx, rz), source)]),
            path,
            &old_irw,
            &next_irw,
        )?;
        drop(lock);
        for &(x, y, z, block) in changes {
            let previous = self.get(x, y, z);
            next.mark_lighting_changed(x, z, previous, block);
            next.wake_gravity(x, y, z);
            next.wake_block_updates_with_source(x, y, z, previous);
            if matches!(previous >> 4, 17 | 162) || matches!(block >> 4, 17 | 162) {
                next.wake_leaves(x, y, z);
            }
        }
        *self = next;
        Ok(())
    }

    /// Apply one parsed block to a *detached* import world. Call save_new only
    /// after every Anvil chunk has been validated; never persist partial imports.
    pub fn import_block(&mut self, x: i32, y: i32, z: i32, block: u16) -> io::Result<()> {
        if !in_bounds(x, y, z) || block >> 4 > 255 {
            return Err(invalid("imported block outside 1.7.10 world limits"));
        }
        let key = (x, y as u8, z);
        if block == self.base_block(x, y as u8, z) {
            if self.edits.remove(&key).is_some() {
                self.wake_gravity(x, y, z);
                // Import/reset semantics follow placement reach so a whole
                // imported circuit re-evaluates from every seeded cell.
                self.wake_block_updates_with_source(x, y, z, 0);
            }
            return Ok(());
        }
        if !self.edits.contains_key(&key) && self.edits.len() >= MAX_EDITS {
            return Err(invalid("Anvil import exceeds IRW1 edit limit"));
        }
        self.edits.insert(key, block);
        self.wake_gravity(x, y, z);
        self.wake_block_updates_with_source(x, y, z, 0);
        Ok(())
    }

    /// Publish a new IRW1 file only after all bytes are durable.
    /// hard_link is atomic and fails if the destination already exists.
    /// An interrupted import may leave the .importing staging file, but never
    /// replaces a source world or an existing target.
    pub fn save_new(&self, path: &Path) -> io::Result<()> {
        crate::server_config::reject_parent_traversal(path)?;
        if path.exists() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "IRW1 target exists",
            ));
        }
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        let staging = path.with_extension("importing");
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staging)
            .map_err(|err| {
                io::Error::new(
                    err.kind(),
                    format!(
                        "failed to create new world staging file {}: {err}",
                        staging.display()
                    ),
                )
            })?;
        let written = self.write_to(&mut file).and_then(|_| file.sync_all());
        drop(file);
        if let Err(err) = written {
            let _ = fs::remove_file(&staging);
            return Err(io::Error::new(
                err.kind(),
                format!(
                    "failed to write new world staging file {}: {err}",
                    staging.display()
                ),
            ));
        }
        publish_new_world(&staging, path, |source, destination| {
            fs::hard_link(source, destination)
        })
    }

    pub fn load(path: &Path) -> io::Result<Self> {
        crate::server_config::reject_parent_traversal(path)?;
        // The immediate world parent must also be real: a symlink parent
        // otherwise makes even a regular world file refer outside this world.
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            match fs::symlink_metadata(parent) {
                Ok(metadata) if !metadata.file_type().is_dir() => {
                    return Err(invalid("world load parent must be a real directory"));
                }
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::new()),
                Err(error) => return Err(error),
            }
        }
        // fs::read follows symbolic links (even a dangling link used to look
        // like a missing world). Refuse non-regular entries before reading.
        match fs::symlink_metadata(path) {
            Ok(metadata) if !metadata.file_type().is_file() => {
                return Err(invalid("world file must be a real regular file"));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::new()),
            Err(error) => return Err(error),
        }
        let bytes = fs::read(path)?;

        if bytes.len() < 8 {
            return Err(invalid("bad world header"));
        }
        let (mut world, offset) = match &bytes[..4] {
            value if value == MAGIC => (Self::new(), 8),
            value if value == NATURAL_MAGIC && bytes.len() >= 16 => {
                let seed = u64::from_be_bytes(bytes[4..12].try_into().unwrap());
                (Self::natural(seed), 16)
            }
            value if value == BIOME_MAGIC && bytes.len() >= 16 => {
                let seed = u64::from_be_bytes(bytes[4..12].try_into().unwrap());
                (Self::with_biomes(seed), 16)
            }
            value if value == EXPANDED_MAGIC && bytes.len() >= 17 => {
                let seed = u64::from_be_bytes(bytes[4..12].try_into().unwrap());
                let dimension = crate::dimensions::Dimension::from_protocol(bytes[12] as i8)
                    .ok_or_else(|| invalid("invalid IRW4 dimension id"))?;
                (Self::expanded(seed, dimension), 17)
            }
            _ => return Err(invalid("unknown IRW world format")),
        };
        let count = u32::from_be_bytes(bytes[offset - 4..offset].try_into().unwrap()) as usize;
        if count > MAX_EDITS {
            return Err(invalid("world edit count exceeds limit"));
        }
        let blocks_end = offset + count * 11;
        // Optional IRW TNT1 extension: older snapshots have no trailer.
        // Every stored fuse is relative to the next loaded world tick,
        // preventing accidental detonation after a server restart.
        if bytes.len() < blocks_end {
            return Err(invalid("world file length/count mismatch"));
        }
        let trailer = &bytes[blocks_end..];
        if !trailer.is_empty() {
            if trailer.len() < 6
                || (&trailer[..4] != b"TNT1"
                    && &trailer[..4] != b"TNT2"
                    && &trailer[..4] != b"TNT3"
                    && &trailer[..4] != b"TNT4")
            {
                return Err(invalid("unrecognized world entity trailer"));
            }
            let primed_count = u16::from_be_bytes(trailer[4..6].try_into().unwrap()) as usize;
            let moving = &trailer[..4] == b"TNT4";
            let entity_stride = if moving { 44 } else { 20 };
            let primed_end = 6 + primed_count * entity_stride;
            if primed_count > MAX_PRIMED_TNT || trailer.len() < primed_end {
                return Err(invalid("invalid primed TNT trailer length"));
            }
            if &trailer[..4] == b"TNT2" || &trailer[..4] == b"TNT3" || &trailer[..4] == b"TNT4" {
                let queued = &trailer[primed_end..];
                if queued.len() < 4 {
                    return Err(invalid("truncated queued TNT trailer"));
                }
                let count = u32::from_be_bytes(queued[..4].try_into().unwrap()) as usize;
                let chain_end = 4 + count * 9;
                if count > MAX_PENDING_TNT || queued.len() < chain_end {
                    return Err(invalid("invalid queued TNT trailer length"));
                }
                if &trailer[..4] == b"TNT2" && queued.len() != chain_end {
                    return Err(invalid("unexpected TNT2 trailer data"));
                }
                for entry in queued[4..chain_end].as_chunks::<9>().0 {
                    let x = i32::from_be_bytes(entry[..4].try_into().unwrap());
                    let y = i32::from(entry[4]);
                    let z = i32::from_be_bytes(entry[5..9].try_into().unwrap());
                    if !in_bounds(x, y, z) || !world.pending_chain_tnt.insert((x, y as u8, z)) {
                        return Err(invalid("invalid or duplicate queued TNT position"));
                    }
                }
                if &trailer[..4] == b"TNT3" || &trailer[..4] == b"TNT4" {
                    let pending = &queued[chain_end..];
                    if pending.len() < 4 {
                        return Err(invalid("truncated blast backlog"));
                    }
                    let count = u32::from_be_bytes(pending[..4].try_into().unwrap()) as usize;
                    if count > MAX_PENDING_BLAST || pending.len() != 4 + count * 11 {
                        return Err(invalid("invalid blast backlog length"));
                    }
                    for item in pending[4..].as_chunks::<11>().0 {
                        let x = i32::from_be_bytes(item[..4].try_into().unwrap());
                        let y = item[4];
                        let z = i32::from_be_bytes(item[5..9].try_into().unwrap());
                        let expected = u16::from_be_bytes(item[9..11].try_into().unwrap());
                        if !in_bounds(x, i32::from(y), z)
                            || expected == 0
                            || expected >> 4 == 46
                            || world
                                .pending_blast_edits
                                .insert((x, y, z), expected)
                                .is_some()
                        {
                            return Err(invalid("invalid deferred explosion"));
                        }
                    }
                }
            } else if trailer.len() != primed_end {
                return Err(invalid("unexpected TNT1 trailer data"));
            }
            for entry in trailer[6..primed_end].chunks_exact(entity_stride) {
                let entity_id = i32::from_be_bytes(entry[..4].try_into().unwrap());
                let x = i32::from_be_bytes(entry[4..8].try_into().unwrap());
                let y = i32::from_be_bytes(entry[8..12].try_into().unwrap());
                let z = i32::from_be_bytes(entry[12..16].try_into().unwrap());
                let remaining = u32::from_be_bytes(entry[16..20].try_into().unwrap());
                if entity_id < 10_000_001 || !in_bounds(x, y, z) || remaining == 0 {
                    return Err(invalid("invalid primed TNT entity"));
                }
                let mut entity =
                    special::PrimedTnt::legacy(entity_id, (x, y, z), u64::from(remaining));
                if moving {
                    for axis in 0..3 {
                        entity.position_fp[axis] = i32::from_be_bytes(
                            entry[20 + axis * 4..24 + axis * 4].try_into().unwrap(),
                        );
                        entity.velocity_fp[axis] = i32::from_be_bytes(
                            entry[32 + axis * 4..36 + axis * 4].try_into().unwrap(),
                        );
                    }
                    if entity.pos
                        != (
                            entity.position_fp[0].div_euclid(4096),
                            entity.position_fp[1].div_euclid(4096),
                            entity.position_fp[2].div_euclid(4096),
                        )
                        || entity
                            .velocity_fp
                            .iter()
                            .any(|&v| i64::from(v).abs() > 16384)
                    {
                        return Err(invalid("invalid persisted TNT motion"));
                    }
                }
                if world.primed_tnt.insert(entity_id, entity).is_some() {
                    return Err(invalid("duplicate primed TNT entity"));
                }
                world.next_tnt_id = world.next_tnt_id.max(entity_id);
                // A reconnected 1.7.10 client needs to see surviving TNT.
                world.tnt_events.push(TntEvent::Spawn {
                    entity_id,
                    pos: (x, y, z),
                });
            }
        }
        for entry in bytes[offset..blocks_end].as_chunks::<11>().0 {
            let x = i32::from_be_bytes(entry[0..4].try_into().unwrap());
            let y = entry[4];
            let z = i32::from_be_bytes(entry[5..9].try_into().unwrap());
            let block = u16::from_be_bytes(entry[9..11].try_into().unwrap());
            if !in_bounds(x, y as i32, z) || block >> 4 > 255 {
                return Err(invalid("world has out-of-range block"));
            }
            if world.edits.insert((x, y, z), block).is_some() {
                return Err(invalid("duplicate world block"));
            }
            if matches!(block >> 4, 12 | 13 | 145) {
                world.pending_gravity.insert((x, y, z));
            }
            if matches!(block >> 4, 8..=11) {
                world.pending_fluid.insert((x, y, z));
            }
            if block >> 4 == 55 {
                world.pending_circuit.insert((x, y, z));
            }
            if matches!(block >> 4, 2 | 3 | 8 | 9) {
                world.register_weather_column((x, y, z));
            }
            if matches!(
                block >> 4,
                6 | 18 | 51 | 59 | 60 | 78 | 79 | 81 | 83 | 104 | 105 | 115 | 127 | 141 | 142 | 161
            ) {
                world.pending_ecology.insert((x, y, z));
            }
            if matches!(
                block >> 4,
                6 | 50
                    | 55
                    | 59
                    | 63
                    | 68
                    | 69
                    | 140
                    | 27
                    | 28
                    | 65
                    | 66
                    | 157
                    | 171
                    | 70
                    | 131
                    | 132
                    | 147
                    | 148
                    | 151
                    | 72
                    | 75
                    | 76
                    | 77
                    | 93
                    | 94
                    | 141
                    | 142
                    | 143
                    | 64
                    | 71
                    | 96
                    | 149
                    | 150
            ) {
                world.pending_support.insert((x, y, z));
            }
            if matches!(
                block >> 4,
                23 | 27
                    | 29
                    | 33
                    | 46
                    | 93
                    | 94
                    | 131
                    | 137
                    | 147
                    | 148
                    | 149
                    | 150
                    | 151
                    | 157
                    | 158
            ) {
                world.pending_devices.insert((x, y, z));
            }
            if matches!(block >> 4, 75 | 76) {
                world.pending_devices.insert((x, y, z));
            }
            if (matches!(block >> 4, 70 | 72) && block & 1 != 0)
                || (matches!(block >> 4, 77 | 143) && block & 8 != 0)
                // Weighted pressure plates store their signal in all four
                // metadata bits. Re-arm their release after a restart just
                // like binary plates, or a saved nonzero level stays powered.
                || (matches!(block >> 4, 147 | 148) && block & 15 != 0)
            {
                // Existing weighted-plate contacts expire after 10 ticks.
                // Keep this consistent across save/reload; other devices retain 20.
                let release_delay = if matches!(block >> 4, 147 | 148) {
                    10
                } else {
                    20
                };
                world.pending_buttons.insert((x, y, z), release_delay);
            }
        }
        Ok(world)
    }

    /// X-4 ledger accessor (docs/59): the whole remaining-time state in one
    /// list, as remaining ticks relative to the live clock. An entry whose
    /// deadline falls on this very tick is still reported with a minimum of
    /// one remaining tick, so a crash in the save-then-fire window can never
    /// silently drop a pending release. This is the single source of truth
    /// for both the `.timers.json` sidecar and the Track C Anvil `TileTicks`
    /// snapshot (docs/61).
    pub(crate) fn scheduled_timers(&self) -> Vec<ScheduledTimer> {
        let now = self.fluid_phase;
        let live = |expiry: u64| expiry.saturating_sub(now).max(1);
        let mut entries = Vec::new();
        entries.extend(
            self.pending_buttons
                .iter()
                .filter_map(|(position, &expiry)| {
                    (expiry >= now).then_some(ScheduledTimer {
                        position: *position,
                        class: TimerClass::ButtonRelease,
                        remaining: Some(live(expiry)),
                    })
                }),
        );
        entries.extend(
            self.pending_torches
                .iter()
                .filter_map(|(position, &(expiry, light))| {
                    (expiry >= now).then_some(ScheduledTimer {
                        position: *position,
                        class: TimerClass::TorchFlip { light },
                        remaining: Some(live(expiry)),
                    })
                }),
        );
        entries.extend(
            self.pending_torch_extinguishes
                .iter()
                .map(|&position| ScheduledTimer {
                    position,
                    class: TimerClass::TorchExtinguish,
                    remaining: None,
                }),
        );
        entries.extend(
            self.torch_burnout_until
                .iter()
                .filter_map(|(position, &expiry)| {
                    (expiry >= now).then_some(ScheduledTimer {
                        position: *position,
                        class: TimerClass::TorchBurnout,
                        remaining: Some(live(expiry)),
                    })
                }),
        );
        entries.extend(self.pending_repeaters.iter().filter_map(
            |(position, &(expiry, pending))| {
                (expiry >= now).then_some(ScheduledTimer {
                    position: *position,
                    class: TimerClass::Repeater { pending },
                    remaining: Some(live(expiry)),
                })
            },
        ));
        entries.extend(self.pending_comparators.iter().filter_map(
            |(position, &(expiry, strength))| {
                (expiry >= now).then_some(ScheduledTimer {
                    position: *position,
                    class: TimerClass::Comparator { strength },
                    remaining: Some(live(expiry)),
                })
            },
        ));
        entries
    }

    /// Stage one validated ledger entry from the Track C snapshot importer
    /// (docs/61). Deadlines are relative to the live clock exactly like
    /// [`World::load_timers`]; the importer stages onto a freshly built
    /// world and publishes the timer sidecar before the IRW is committed.
    pub(crate) fn stage_scheduled_timer(&mut self, timer: ScheduledTimer) {
        let deadline = self.fluid_phase + timer.remaining.unwrap_or(1);
        match timer.class {
            TimerClass::ButtonRelease => {
                self.pending_buttons.insert(timer.position, deadline);
            }
            TimerClass::TorchFlip { light } => {
                self.pending_torches
                    .insert(timer.position, (deadline, light));
            }
            TimerClass::TorchExtinguish => {
                self.pending_torch_extinguishes.insert(timer.position);
            }
            TimerClass::TorchBurnout => {
                self.torch_burnout_until.insert(timer.position, deadline);
            }
            TimerClass::Repeater { pending } => {
                self.pending_repeaters
                    .insert(timer.position, (deadline, pending));
            }
            TimerClass::Comparator { strength } => {
                self.pending_comparators
                    .insert(timer.position, (deadline, strength));
            }
        }
    }

    /// X-3 parity: `<world>.timers.json`  Ethe mobs.json-style optional
    /// cache for redstone timers that IRW1 deliberately does not contain.
    /// Pending button/plate releases, torch inversions, repeater and
    /// comparator delays and burn-out windows are stored as *remaining*
    /// ticks relative to the saved clock, so loading them onto a freshly
    /// started world (whose clock is zero) restores the exact countdown.
    /// A missing sidecar leaves the historical full-length re-arm untouched;
    /// a sidecar stamped with a different seed or dimension fails closed.
    pub fn timers_location(path: &Path) -> PathBuf {
        path.with_extension("timers.json")
    }

    /// True when at least one redstone timer would lose state on restart.
    pub fn timers_active(&self) -> bool {
        !self.pending_buttons.is_empty()
            || !self.pending_torches.is_empty()
            || !self.pending_repeaters.is_empty()
            || !self.pending_comparators.is_empty()
            || !self.pending_torch_extinguishes.is_empty()
            || !self.torch_burnout_until.is_empty()
    }

    /// Atomically publish (or, once idle, remove) the timer sidecar.
    /// The clock is never advanced by this write: entries keep counting
    /// down in memory while the file mirrors their remaining ticks.
    pub fn save_timers(&self, path: &Path) -> io::Result<()> {
        crate::server_config::reject_parent_traversal(path)?;
        if !self.timers_active() {
            return match fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error),
            };
        }
        let position = |&(x, y, z): &Position| {
            vec![
                serde_json::json!(x),
                serde_json::json!(y),
                serde_json::json!(z),
            ]
        };
        // Single source of truth (scheduled_timers): the ledger grouping
        // below is exactly the countdown set the tick loop would persist.
        let mut buttons = Vec::new();
        let mut torches = Vec::new();
        let mut repeaters = Vec::new();
        let mut comparators = Vec::new();
        let mut extinguishes = Vec::new();
        let mut burnout = Vec::new();
        for entry in self.scheduled_timers() {
            let mut row = position(&entry.position);
            match entry.class {
                TimerClass::ButtonRelease => {
                    row.push(serde_json::json!(entry.remaining.unwrap_or(0)));
                    buttons.push(row);
                }
                TimerClass::TorchFlip { light } => {
                    row.push(serde_json::json!(entry.remaining.unwrap_or(0)));
                    row.push(serde_json::json!(light));
                    torches.push(row);
                }
                TimerClass::TorchExtinguish => extinguishes.push(row),
                TimerClass::TorchBurnout => {
                    row.push(serde_json::json!(entry.remaining.unwrap_or(0)));
                    burnout.push(row);
                }
                TimerClass::Repeater { pending } => {
                    row.push(serde_json::json!(entry.remaining.unwrap_or(0)));
                    row.push(serde_json::json!(pending));
                    repeaters.push(row);
                }
                TimerClass::Comparator { strength } => {
                    row.push(serde_json::json!(entry.remaining.unwrap_or(0)));
                    row.push(serde_json::json!(strength));
                    comparators.push(row);
                }
            }
        }
        let snapshot = serde_json::json!({
            "format": 1,
            "seed": self.natural_seed(),
            "dimension": self.dimension(),
            "buttons": buttons,
            "torches": torches,
            "repeaters": repeaters,
            "comparators": comparators,
            "extinguishes": extinguishes,
            "burnout": burnout,
        });
        let data = serde_json::to_vec(&snapshot)
            .map_err(|_| invalid("timer sidecar serialization failed"))?;
        if data.len() > 512 * 1024 {
            return Err(invalid("timer sidecar too large"));
        }
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        match fs::symlink_metadata(path) {
            Ok(metadata) if !metadata.file_type().is_file() => {
                return Err(invalid("timer sidecar destination must be a regular file"));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let temp = path.with_extension("timers.json.tmp");
        {
            let mut file = fs::File::create(&temp)?;
            file.write_all(&data)?;
            file.sync_all()?;
        }
        let published =
            crate::save_replace::rename_with_retry(&temp, path, |from, to| fs::rename(from, to));
        if published.is_err() {
            let _ = fs::remove_file(&temp);
        }
        published
    }

    /// Merge a previously saved countdown into a freshly loaded world.
    /// Validation is exhaustive and fail-closed: nothing is mutated unless
    /// the whole document parses, matches this world's stamp and stays
    /// inside the tick/position bounds a 1.7.10 timer can ever reach.
    pub fn load_timers(&mut self, path: &Path) -> io::Result<bool> {
        crate::server_config::reject_parent_traversal(path)?;
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        if bytes.len() > 512 * 1024 {
            return Err(invalid("timer sidecar too large"));
        }
        let saved: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|_| invalid("invalid timer sidecar"))?;
        let expected_seed = serde_json::to_value(self.natural_seed())
            .map_err(|_| invalid("seed serialization failed"))?;
        let expected_dimension = serde_json::to_value(self.dimension())
            .map_err(|_| invalid("dimension serialization failed"))?;
        if saved.get("format").and_then(serde_json::Value::as_u64) != Some(1)
            || saved.get("seed") != Some(&expected_seed)
            || saved.get("dimension") != Some(&expected_dimension)
        {
            return Err(invalid("timer sidecar belongs to a different world"));
        }
        let position = |entry: &serde_json::Value| -> Option<Position> {
            let x = i32::try_from(entry.get(0)?.as_i64()?).ok()?;
            let y = u8::try_from(entry.get(1)?.as_u64()?).ok()?;
            let z = i32::try_from(entry.get(2)?.as_i64()?).ok()?;
            in_bounds(x, i32::from(y), z).then_some((x, y, z))
        };
        // Each countdown must cover at least one game tick and no legacy
        // redstone timer runs longer than the 160-tick burn-out window.
        let ticks = |entry: &serde_json::Value| -> Option<u64> {
            let value = entry.as_u64()?;
            (1..=160).contains(&value).then_some(value)
        };
        let mut buttons = Vec::new();
        let corrupt = || invalid("invalid timer sidecar entry");
        for entry in saved
            .get("buttons")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
        {
            let pos = position(entry).ok_or_else(corrupt)?;
            let remaining_ticks = entry.get(3).and_then(ticks).ok_or_else(corrupt)?;
            buttons.push((pos, remaining_ticks));
        }
        let mut torches = Vec::new();
        for entry in saved
            .get("torches")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
        {
            let pos = position(entry).ok_or_else(corrupt)?;
            let remaining_ticks = entry.get(3).and_then(ticks).ok_or_else(corrupt)?;
            let light = entry
                .get(4)
                .and_then(serde_json::Value::as_bool)
                .ok_or_else(corrupt)?;
            torches.push((pos, (remaining_ticks, light)));
        }
        let mut repeaters = Vec::new();
        for entry in saved
            .get("repeaters")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
        {
            let pos = position(entry).ok_or_else(corrupt)?;
            let remaining_ticks = entry.get(3).and_then(ticks).ok_or_else(corrupt)?;
            let pending = entry
                .get(4)
                .and_then(serde_json::Value::as_bool)
                .ok_or_else(corrupt)?;
            repeaters.push((pos, (remaining_ticks, pending)));
        }
        let mut comparators = Vec::new();
        for entry in saved
            .get("comparators")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
        {
            let pos = position(entry).ok_or_else(corrupt)?;
            let remaining_ticks = entry.get(3).and_then(ticks).ok_or_else(corrupt)?;
            let raw = entry.get(4).and_then(serde_json::Value::as_u64);
            let strength = raw
                .and_then(|value| u8::try_from(value).ok())
                .filter(|strength| *strength <= 15)
                .ok_or_else(corrupt)?;
            comparators.push((pos, (remaining_ticks, strength)));
        }
        let mut extinguishes = Vec::new();
        for entry in saved
            .get("extinguishes")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
        {
            extinguishes.push(position(entry).ok_or_else(corrupt)?);
        }
        let mut burnout = Vec::new();
        for entry in saved
            .get("burnout")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
        {
            let pos = position(entry).ok_or_else(corrupt)?;
            let remaining_ticks = entry.get(3).and_then(ticks).ok_or_else(corrupt)?;
            burnout.push((pos, remaining_ticks));
        }
        if buttons.len() > 4096
            || torches.len() > 4096
            || repeaters.len() > 4096
            || comparators.len() > 4096
            || burnout.len() > 4096
            || extinguishes.len() > 4096
        {
            return Err(invalid("timer sidecar exceeds the entry budget"));
        }
        // The loaded clock is zero, so the stored remaining ticks are the
        // absolute expiries. Existing metadata re-arms are overwritten by
        // the exact countdown; re-arms absent from the sidecar (timers the
        // file never saw) keep their conservative release valve.
        for (pos, value) in buttons {
            self.pending_buttons.insert(pos, value);
        }
        for (pos, value) in torches {
            self.pending_torches.insert(pos, value);
        }
        for (pos, value) in repeaters {
            self.pending_repeaters.insert(pos, value);
        }
        for (pos, value) in comparators {
            self.pending_comparators.insert(pos, value);
        }
        for pos in extinguishes {
            self.pending_torch_extinguishes.insert(pos);
        }
        for (pos, value) in burnout {
            self.torch_burnout_until.insert(pos, value);
        }
        Ok(true)
    }

    /// Monotonic world clock used by the redstone and fluid timers.
    /// A freshly loaded world starts at zero, which is what the timer
    /// sidecar's remaining-tick convention relies on.
    pub fn clock_phase(&self) -> u64 {
        self.fluid_phase
    }

    fn write_to(&self, f: &mut impl Write) -> io::Result<()> {
        match self.generation {
            Generation::Flat => f.write_all(MAGIC)?,
            Generation::Natural(seed) => {
                f.write_all(NATURAL_MAGIC)?;
                f.write_all(&seed.to_be_bytes())?;
            }
            Generation::Biomes(seed) => {
                f.write_all(BIOME_MAGIC)?;
                f.write_all(&seed.to_be_bytes())?;
            }
            Generation::Expanded(seed, dim) => {
                f.write_all(EXPANDED_MAGIC)?;
                f.write_all(&seed.to_be_bytes())?;
                f.write_all(&[dim.protocol_id() as u8])?;
            }
        }
        f.write_all(&(self.edits.len() as u32).to_be_bytes())?;
        for (&(x, y, z), &block) in &self.edits {
            f.write_all(&x.to_be_bytes())?;
            f.write_all(&[y])?;
            f.write_all(&z.to_be_bytes())?;
            f.write_all(&block.to_be_bytes())?;
        }
        if !self.primed_tnt.is_empty()
            || !self.pending_chain_tnt.is_empty()
            || !self.pending_blast_edits.is_empty()
        {
            if self.primed_tnt.len() > MAX_PRIMED_TNT
                || self.pending_chain_tnt.len() > MAX_PENDING_TNT
                || self.pending_blast_edits.len() > MAX_PENDING_BLAST
            {
                return Err(invalid("TNT entity or pending queue capacity exceeded"));
            }
            f.write_all(if !self.primed_tnt.is_empty() {
                b"TNT4"
            } else if !self.pending_blast_edits.is_empty() {
                b"TNT3"
            } else if !self.pending_chain_tnt.is_empty() {
                b"TNT2"
            } else {
                b"TNT1"
            })?;
            f.write_all(&(self.primed_tnt.len() as u16).to_be_bytes())?;
            for tnt in self.primed_tnt.values() {
                let remaining = tnt.explode_at.saturating_sub(self.fluid_phase);
                if remaining > u64::from(u32::MAX) {
                    return Err(invalid("invalid primed TNT fuse"));
                }
                f.write_all(&tnt.entity_id.to_be_bytes())?;
                f.write_all(&tnt.pos.0.to_be_bytes())?;
                f.write_all(&tnt.pos.1.to_be_bytes())?;
                f.write_all(&tnt.pos.2.to_be_bytes())?;
                // A tick processes at most four detonations. If more than
                // four TNT share a deadline, the remaining entities are
                // overdue but still valid. Persist those as due next tick:
                // a zero fuse is invalid on disk and previously aborted
                // both world-tick writes and the final shutdown save.
                f.write_all(&(remaining.max(1) as u32).to_be_bytes())?;
                for coordinate in tnt.position_fp.into_iter().chain(tnt.velocity_fp) {
                    f.write_all(&coordinate.to_be_bytes())?;
                }
            }
            if !self.pending_chain_tnt.is_empty()
                || !self.pending_blast_edits.is_empty()
                || !self.primed_tnt.is_empty()
            {
                f.write_all(&(self.pending_chain_tnt.len() as u32).to_be_bytes())?;
                for &(x, y, z) in &self.pending_chain_tnt {
                    f.write_all(&x.to_be_bytes())?;
                    f.write_all(&[y])?;
                    f.write_all(&z.to_be_bytes())?;
                }
            }
            if !self.pending_blast_edits.is_empty() || !self.primed_tnt.is_empty() {
                f.write_all(&(self.pending_blast_edits.len() as u32).to_be_bytes())?;
                for (&(x, y, z), &expected) in &self.pending_blast_edits {
                    f.write_all(&x.to_be_bytes())?;
                    f.write_all(&[y])?;
                    f.write_all(&z.to_be_bytes())?;
                    f.write_all(&expected.to_be_bytes())?;
                }
            }
        }
        Ok(())
    }
    /// Encode the same bounded IRW snapshot used by save(), for journaled
    /// inventory/world transactions without an intermediate live disk write.
    pub fn encoded(&self) -> io::Result<Vec<u8>> {
        self.verify_save_session(None)?;
        if self.edits.len() > MAX_EDITS {
            return Err(invalid("world edits exceed IRW capacity"));
        }
        let mut bytes = Vec::new();
        self.write_to(&mut bytes)?;
        Ok(bytes)
    }
    pub fn save(&self, path: &Path) -> io::Result<()> {
        crate::server_config::reject_parent_traversal(path)?;
        // Keep the session mutex held across staging and publication, so
        // another Rust write on the same world cannot interleave with us.
        // Re-verify immediately before renaming the finished IRW snapshot.
        let mut session_guard = if let Some((bound_path, session)) = &self.save_session {
            if bound_path != path {
                return Err(invalid("world save path differs from session-locked world"));
            }
            Some(
                session
                    .lock()
                    .map_err(|_| invalid("session lock mutex poisoned"))?,
            )
        } else {
            None
        };
        if let Some(guard) = session_guard.as_mut() {
            guard.verify()?;
            if path.with_extension("pending-txn.json").exists() {
                return Err(invalid(
                    "pending world redo requires recovery before IRW save",
                ));
            }
        }
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            // Never stage a world save inside a linked directory.
            match fs::symlink_metadata(parent) {
                Ok(metadata) if !metadata.file_type().is_dir() => {
                    return Err(invalid("world save parent must be a real directory"));
                }
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    fs::create_dir_all(parent)?;
                }
                Err(error) => return Err(error),
            }
            if !fs::symlink_metadata(parent)?.file_type().is_dir() {
                return Err(invalid("world save parent changed during preflight"));
            }
        }
        // The destination may be absent on first save, but may never be a
        // symbolic link or special file on subsequent saves.
        match fs::symlink_metadata(path) {
            Ok(metadata) if !metadata.file_type().is_file() => {
                return Err(invalid("world save destination must be a regular file"));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let temp = path.with_extension("tmp");
        // File::create follows a substituted symlink and truncates its target.
        // A stale or malicious staging path must fail closed instead of
        // overwriting another file (possibly outside this world directory).
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("create temporary world save {}: {error}", temp.display()),
                )
            })?;
        // A serialization/write/sync failure must not strand a half-written
        // flat.tmp. Close the handle before cleanup: Windows otherwise refuses
        // removal of a file that this process still has open.
        let written = self.write_to(&mut f).and_then(|_| f.sync_all());
        drop(f);
        let staged = written.and_then(|_| {
            if let Some(guard) = session_guard.as_mut() {
                guard.verify()?;
            }
            Ok(())
        });
        if let Err(error) = staged {
            // create_new above means this invocation owns this staging file.
            // Never remove a pre-existing path after an AlreadyExists error.
            if let Err(cleanup_error) = fs::remove_file(&temp) {
                return Err(io::Error::new(
                    error.kind(),
                    format!(
                        "world save staging failed: {error}; failed to remove own temporary file {}: {cleanup_error}",
                        temp.display()
                    ),
                ));
            }
            return Err(error);
        }
        // A rename failure (including Windows sharing/access-denied errors)
        // leaves the prior world intact. Clear only the staging file owned by
        // this call so a later save can retry rather than hitting AlreadyExists.
        publish_staged_world_save(&temp, path, |src, dst| fs::rename(src, dst))
    }
    /// Copy only the generation identity and edits capable of affecting a
    /// Protocol 5 chunk (including its 15-block light-source halo).
    /// Chunk generation/lighting can then run without holding the live World
    /// mutex. No timer queues, entities, or save-session locks are copied.
    ///
    /// This is a consistent point-in-time block snapshot: later live changes
    /// are announced separately with the normal block/light updates.
    pub fn chunk_read_snapshot(&self, chunk_x: i32, chunk_z: i32) -> Self {
        let min_x = chunk_x * 16;
        let min_z = chunk_z * 16;
        let mut snapshot = Self {
            generation: self.generation,
            ..Self::default()
        };
        // Block-light propagation can originate within 15 blocks of any
        // edge; skylight uses a smaller one-cell halo. Include both.
        for (&(x, y, z), &block) in self
            .edits
            .range((min_x - 15, 0, i32::MIN)..(min_x + 31, 0, i32::MIN))
        {
            if (min_z - 15..min_z + 31).contains(&z) {
                snapshot.edits.insert((x, y, z), block);
            }
        }
        snapshot
    }

    /// Serializes the pre-1.8 Section ID/metadata/light arrays in Y-major order.
    /// The first two sections are always present for the flat base ground; other
    /// sections are transmitted when edited. This avoids dropping high-altitude
    /// or underground edits on re-login or crossing a chunk boundary.
    pub fn chunk_data(&self, chunk_x: i32, chunk_z: i32) -> (u16, Vec<u8>) {
        let block_cache = self.chunk_block_cache(chunk_x, chunk_z);
        let mut mask: u16 = if self.extended_identity().is_some() {
            0x01ff
        } else if self.is_natural() {
            0x00ff
        } else {
            (1 << 3) | (1 << 4)
        };
        let min_x = chunk_x * 16;
        let min_z = chunk_z * 16;
        // An x-range BTreeMap scan avoids walking every edit for every chunk.
        for (&(_, y, z), _) in self
            .edits
            .range((min_x, 0, i32::MIN)..(min_x + 16, 0, i32::MIN))
        {
            if (min_z..min_z + 16).contains(&z) {
                mask |= 1u16 << (y / 16);
            }
        }
        let sections: Vec<i32> = (0..16).filter(|y| (mask & (1 << y)) != 0).collect();
        let mut bytes = Vec::with_capacity(sections.len() * 10240 + 256);
        // Emit IDs and collect metadata in one pass. Generated blocks can
        // evaluate expensive biome/noise functions, so reading them a second
        // time for the nibble array doubles that part of chunk snapshot work.
        // Keep Protocol 5's wire layout unchanged: all IDs, then all metadata.
        let mut metadata = Vec::with_capacity(sections.len() * 2048);
        for &section in &sections {
            for y in 0..16 {
                for z in 0..16 {
                    for x in (0..16).step_by(2) {
                        let ax = chunk_x * 16 + x;
                        let bx = ax + 1;
                        let by = section * 16 + y;
                        let bz = chunk_z * 16 + z;
                        let a = block_cache
                            .as_ref()
                            .and_then(|cache| cache.get(ax, by, bz))
                            .unwrap_or_else(|| self.get(ax, by, bz));
                        let b = block_cache
                            .as_ref()
                            .and_then(|cache| cache.get(bx, by, bz))
                            .unwrap_or_else(|| self.get(bx, by, bz));
                        bytes.push((a >> 4) as u8);
                        bytes.push((b >> 4) as u8);
                        metadata.push((a as u8 & 15) | ((b as u8 & 15) << 4));
                    }
                }
            }
        }
        bytes.extend_from_slice(&metadata);
        let (block_light, sky_light) = if let Some(cache) = block_cache.as_ref() {
            self.light_arrays_with(chunk_x, chunk_z, |x, y, z| {
                cache.get(x, y, z).unwrap_or_else(|| self.get(x, y, z))
            })
        } else {
            self.light_arrays(chunk_x, chunk_z)
        };
        for channel in [&block_light, &sky_light] {
            for &section in &sections {
                for y in 0..16 {
                    for z in 0..16 {
                        for x in (0..16).step_by(2) {
                            let offset = ((section * 16 + y) * 256 + z * 16 + x) as usize;
                            bytes.push(channel[offset] | (channel[offset + 1] << 4));
                        }
                    }
                }
            }
        }
        for z in 0..16 {
            for x in 0..16 {
                // One authoritative biome lookup for gameplay and Protocol 5.
                // Preserve existing IRW1-IRW4 generation and biome IDs.
                bytes.push(self.biome_at(chunk_x * 16 + x, chunk_z * 16 + z));
            }
        }
        (mask, bytes)
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn traversal_world_paths_are_rejected_before_creating_or_changing_files() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "ir1710-path-traversal-{}-{stamp}",
            std::process::id()
        ));
        let nested = root.join("child");
        fs::create_dir_all(&nested).unwrap();
        let outside = root.join("outside.irw");
        let original = b"unrelated, not an IRW file";
        fs::write(&outside, original).unwrap();
        // The path would resolve to a real, existing file if its '..'
        // component were followed. No path operation may touch that file.
        let traversing = nested.join("..").join("outside.irw");
        for error in [
            World::new().save(&traversing).unwrap_err(),
            World::new().save_new(&traversing).unwrap_err(),
            World::load(&traversing).expect_err("unsafe path must fail"),
        ] {
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        }
        assert_eq!(fs::read(&outside).unwrap(), original.to_vec());
        assert!(!root.join("outside.tmp").exists());
        assert!(!root.join("outside.importing").exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn transient_world_rename_interruption_retries_without_losing_staging() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "ir1710-rename-retry-{}-{stamp}",
            std::process::id()
        ));
        fs::create_dir(&root).unwrap();
        let staging = root.join("save.tmp");
        let destination = root.join("save.irw");
        fs::write(&staging, b"durable staged world bytes").unwrap();
        let mut attempts = 0;
        publish_staged_world_save(&staging, &destination, |src, dst| {
            attempts += 1;
            if attempts < 3 {
                Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "injected temporary rename interruption",
                ))
            } else {
                fs::rename(src, dst)
            }
        })
        .unwrap();
        assert_eq!(attempts, 3);
        assert_eq!(
            fs::read(&destination).unwrap(),
            b"durable staged world bytes"
        );
        assert!(!staging.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failed_world_rename_cleans_owned_temp_and_preserves_original_snapshot() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "ir1710-world-rename-failed-{}-{stamp}",
            std::process::id()
        ));
        // The original test world is fresh, never a pre-existing save.
        fs::create_dir(&root).unwrap();
        let save = root.join("flat.irw");
        World::new().save(&save).unwrap();
        let original = fs::read(&save).unwrap();
        let temp = save.with_extension("tmp");
        fs::write(&temp, b"complete staged new snapshot").unwrap();

        // Model an OS rename denial without depending on antivirus timing or
        // Windows sharing semantics. The production path passes fs::rename.
        let error = publish_staged_world_save(&temp, &save, |_, _| {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "injected rename denied",
            ))
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read(&save).unwrap(), original);
        assert!(matches!(
            fs::symlink_metadata(&temp),
            Err(error) if error.kind() == io::ErrorKind::NotFound
        ));

        // Subsequent saves must not fail due to the prior owned staging path.
        World::new().save(&save).unwrap();
        assert!(World::load(&save).is_ok());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn world_publish_error_retains_original_os_error_and_display() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "ir1710-world-rename-cause-{}-{stamp}",
            std::process::id()
        ));
        fs::create_dir(&root).unwrap();
        let staging = root.join("save.tmp");
        let destination = root.join("save.irw");
        fs::write(&staging, b"new synthetic snapshot").unwrap();
        fs::write(&destination, b"original synthetic snapshot").unwrap();
        let original = io::Error::from_raw_os_error(5);
        let expected_kind = original.kind();
        let expected_display = format!(
            "replace world save {} from {}: {original}",
            destination.display(),
            staging.display()
        );

        let error = publish_staged_world_save(&staging, &destination, |_, _| {
            Err(io::Error::from_raw_os_error(5))
        })
        .unwrap_err();
        assert_eq!(error.kind(), expected_kind);
        assert_eq!(error.to_string(), expected_display);
        assert_eq!(
            format!("{error:?}"),
            format!("{:?}", io::Error::new(expected_kind, expected_display))
        );
        // A context-wrapped io::Error has no outer raw code. The stored
        // underlying io::Error retains it for diagnostic consumers.
        assert_eq!(error.raw_os_error(), None);
        let context = error
            .get_ref()
            .and_then(|value| value.downcast_ref::<WorldSavePublishFailure>())
            .expect("publish error context");
        assert_eq!(context.rename.raw_os_error(), Some(5));
        assert!(context.cleanup.is_none());
        let source = std::error::Error::source(context)
            .and_then(|value| value.downcast_ref::<io::Error>())
            .expect("original rename error as source");
        assert_eq!(source.raw_os_error(), Some(5));
        assert_eq!(
            fs::read(&destination).unwrap(),
            b"original synthetic snapshot"
        );
        assert!(!staging.exists());
        fs::remove_file(&destination).unwrap();
        fs::remove_dir(&root).unwrap();
    }

    #[test]
    fn world_publish_error_retains_cleanup_error_separately() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "ir1710-world-rename-cleanup-cause-{}-{stamp}",
            std::process::id()
        ));
        fs::create_dir(&root).unwrap();
        // A directory cannot be removed by remove_file. This synthetic
        // staging entry deterministically exercises the cleanup-error path.
        let staging = root.join("save.tmp");
        let destination = root.join("save.irw");
        fs::create_dir(&staging).unwrap();
        fs::write(&destination, b"original synthetic snapshot").unwrap();
        let original = io::Error::from_raw_os_error(5);
        let expected_kind = original.kind();

        let error = publish_staged_world_save(&staging, &destination, |_, _| {
            Err(io::Error::from_raw_os_error(5))
        })
        .unwrap_err();
        assert_eq!(error.kind(), expected_kind);
        let context = error
            .get_ref()
            .and_then(|value| value.downcast_ref::<WorldSavePublishFailure>())
            .expect("publish error context");
        assert_eq!(context.rename.raw_os_error(), Some(5));
        let cleanup = context.cleanup.as_ref().expect("cleanup failure retained");
        let expected_display = format!(
            "replace world save {} from {}: {original}; failed to remove own temporary file {}: {cleanup}",
            destination.display(), staging.display(), staging.display()
        );
        assert_eq!(error.to_string(), expected_display);
        assert_eq!(
            format!("{error:?}"),
            format!("{:?}", io::Error::new(expected_kind, expected_display))
        );
        assert_eq!(
            fs::read(&destination).unwrap(),
            b"original synthetic snapshot"
        );
        assert!(staging.is_dir());
        fs::remove_dir(&staging).unwrap();
        fs::remove_file(&destination).unwrap();
        fs::remove_dir(&root).unwrap();
    }

    #[test]
    fn world_save_serialization_failure_cleans_owned_staging_and_preserves_world() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "ir1710-world-save-failed-{}-{stamp}",
            std::process::id()
        ));
        // Create-only directory: never reuse or remove an existing test world.
        fs::create_dir(&root).unwrap();
        let save = root.join("flat.irw");
        let staging = save.with_extension("tmp");
        World::new().save(&save).unwrap();
        let original = fs::read(&save).unwrap();

        let mut bad = World::new();
        bad.primed_tnt.insert(
            10_000_001,
            special::PrimedTnt::legacy(10_000_001, (0, 64, 0), u64::from(u32::MAX) + 1),
        );
        // write_to writes the IRW header before discovering invalid TNT fuse.
        let error = bad.save(&save).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read(&save).unwrap(), original);
        assert!(matches!(
            fs::symlink_metadata(&staging),
            Err(error) if error.kind() == io::ErrorKind::NotFound
        ));

        // A corrected world may retry without hitting AlreadyExists.
        bad.primed_tnt.clear();
        bad.save(&save).unwrap();
        assert!(World::load(&save).is_ok());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn world_save_does_not_truncate_an_existing_staging_file() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "ir1710-safe-staging-{}-{stamp}",
            std::process::id()
        ));
        fs::create_dir(&root).unwrap();
        let save = root.join("flat.irw");
        let staging = save.with_extension("tmp");
        let sentinel = b"do not overwrite a left-over staging file";
        fs::write(&staging, sentinel).unwrap();
        let error = World::new().save(&save).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&staging).unwrap(), sentinel.to_vec());
        assert!(!save.exists());
        fs::remove_file(&staging).unwrap();
        World::new().save(&save).unwrap();
        assert!(World::load(&save).is_ok());
        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn world_save_rejects_staging_symlink_without_touching_target() {
        use std::os::unix::fs::symlink;

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "ir1710-symlink-staging-{}-{stamp}",
            std::process::id()
        ));
        fs::create_dir(&root).unwrap();
        let save = root.join("flat.irw");
        let staging = save.with_extension("tmp");
        let unrelated = root.join("unrelated.dat");
        let sentinel = b"never truncate unrelated data";
        fs::write(&unrelated, sentinel).unwrap();
        symlink(&unrelated, &staging).unwrap();
        let error = World::new().save(&save).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&unrelated).unwrap(), sentinel.to_vec());
        let staging_type = fs::symlink_metadata(&staging).unwrap().file_type();
        assert!(staging_type.is_symlink());
        assert!(!save.exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn linked_world_file_is_not_loaded_or_replaced() {
        use std::os::unix::fs::symlink;

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "ir1710-linked-world-{}-{stamp}",
            std::process::id()
        ));
        fs::create_dir(&root).unwrap();
        let real = root.join("real.irw");
        World::new().save(&real).unwrap();
        let original = fs::read(&real).unwrap();
        let link = root.join("alias.irw");
        symlink(&real, &link).unwrap();
        assert_eq!(
            World::load(&link).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            World::new().save(&link).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(fs::read(&real).unwrap(), original);
        let link_type = fs::symlink_metadata(&link).unwrap().file_type();
        assert!(link_type.is_symlink());
        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn linked_world_parent_is_rejected_before_staging() {
        use std::os::unix::fs::symlink;

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "ir1710-linked-parent-{}-{stamp}",
            std::process::id()
        ));
        fs::create_dir(&root).unwrap();
        let unrelated = root.join("unrelated");
        fs::create_dir(&unrelated).unwrap();
        let existing = unrelated.join("existing.irw");
        World::new().save(&existing).unwrap();
        let original = fs::read(&existing).unwrap();
        let linked = root.join("world-link");
        symlink(&unrelated, &linked).unwrap();
        let load_error = World::load(&linked.join("existing.irw")).unwrap_err();
        assert_eq!(load_error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read(&existing).unwrap(), original);
        let world_path = linked.join("flat.irw");
        let error = World::new().save(&world_path).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(!unrelated.join("flat.tmp").exists());
        assert!(!unrelated.join("flat.irw").exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn add076_restored_backup_rejects_link_swapped_world_file() {
        // ADD-076 / #501: the save-side and load-side symlink cases were
        // pinned by #728, but the restore composition was not: take a real
        // backup, restore it to a fresh directory, then swap the restored
        // world file for a symlink to an outside file. Loading the restored
        // world must fail safely and the outside file must stay untouched.
        use std::os::unix::fs::symlink;

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "ir1710-restore-link-{}-{stamp}",
            std::process::id()
        ));
        fs::create_dir(&root).unwrap();
        let source = root.join("world");
        fs::create_dir(&source).unwrap();
        World::new().save(&source.join("flat.irw")).unwrap();

        // A genuine offline backup of the stopped world.
        let mut session = crate::session_lock::WorldSessionLock::acquire(&source).unwrap();
        let backup = root.join("backup");
        crate::backup_world::create(&source, &backup, &mut session).unwrap();
        drop(session);
        assert!(backup.join("flat.irw").is_file());

        // Restore = copy the backup tree into a fresh world directory.
        let restored = root.join("restored");
        fs::create_dir(&restored).unwrap();
        for entry in fs::read_dir(&backup).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_file() {
                fs::copy(entry.path(), restored.join(entry.file_name())).unwrap();
            }
        }
        // The untouched restored copy loads normally.
        World::load(&restored.join("flat.irw")).unwrap();

        // Swap the restored world file for a link to an outside sentinel.
        let outside = root.join("outside.irw");
        let sentinel = b"restore must never read or replace these bytes";
        fs::write(&outside, sentinel).unwrap();
        fs::remove_file(restored.join("flat.irw")).unwrap();
        symlink(&outside, restored.join("flat.irw")).unwrap();

        let error = World::load(&restored.join("flat.irw")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read(&outside).unwrap(), sentinel);
        let link_type = fs::symlink_metadata(restored.join("flat.irw"))
            .unwrap()
            .file_type();
        assert!(link_type.is_symlink());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn unsupported_world_versions_fail_closed_without_touching_original_bytes() {
        // All files belong to this test. Never use a real user's world path.
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let mut invalid_dimension = b"IRW4".to_vec();
        invalid_dimension.extend_from_slice(&42u64.to_be_bytes());
        invalid_dimension.push(9); // Not Overworld/Nether/End.
        invalid_dimension.extend_from_slice(&0u32.to_be_bytes());
        let fixtures = [
            ("unknown-irw", b"IRW5\0\0\0\0".to_vec()),
            ("unknown-trailer", b"IRW1\0\0\0\0TNT5\0\0".to_vec()),
            ("unknown-dimension", invalid_dimension),
        ];
        for (name, bytes) in fixtures {
            let path = std::env::temp_dir().join(format!(
                "ir1710-unsupported-{name}-{}-{stamp}.irw",
                std::process::id()
            ));
            // create_new prevents accidental overwrite of an unrelated file.
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .unwrap();
            file.write_all(&bytes).unwrap();
            file.sync_all().unwrap();
            drop(file);
            let error = World::load(&path).expect_err("must fail closed");
            assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{name}");
            assert_eq!(fs::read(&path).unwrap(), bytes, "{name}");
            fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn creeper_blast_is_single_durable_transition_and_preserves_tile_blocks() {
        let path = std::env::temp_dir().join(format!(
            "industrialrust1710-creeper-batch-{}.irw",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let mut world = World::new();
        world.import_block(0, 64, 0, 1 << 4).unwrap();
        world.import_block(1, 64, 0, 50 << 4).unwrap();
        world.import_block(0, 64, 1, 54 << 4).unwrap(); // chest contents protected
        world.import_block(5, 64, 0, 1 << 4).unwrap();
        world.save(&path).unwrap();
        let (changed, _) = world
            .creeper_blast_and_save(&path, (0, 64, 0), 3.0)
            .unwrap();
        assert!(changed.contains(&(0, 64, 0)));
        assert!(changed.contains(&(1, 64, 0)));
        assert!(!changed.contains(&(0, 64, 1)));
        assert_eq!(world.get(0, 64, 0), 0);
        assert_eq!(world.get(0, 64, 1), 54 << 4);
        assert_eq!(world.get(5, 64, 0), 1 << 4);
        let reloaded = World::load(&path).unwrap();
        assert_eq!(reloaded.get(0, 64, 0), 0);
        assert_eq!(reloaded.get(1, 64, 0), 0);
        assert_eq!(reloaded.get(0, 64, 1), 54 << 4);
        std::fs::remove_file(path).unwrap();
    }

    /// The creeper transaction returns the same rolled harvest set for the
    /// cells it deleted; the caller commits them to the ground pool after
    /// the durable blast save.
    #[test]
    fn creeper_blast_returns_the_rolled_harvest_items() {
        let path = std::env::temp_dir().join(format!(
            "industrialrust1710-creeper-drops-{}.irw",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let mut world = World::new();
        for x in -2..=2 {
            for z in -2..=2 {
                world.import_block(x, 64, z, 1 << 4).unwrap();
            }
        }
        world.save(&path).unwrap();
        let before = world.clone();
        let phase = world.fluid_phase;
        let (changed, drops) = world
            .creeper_blast_and_save(&path, (0, 64, 0), 3.0)
            .unwrap();
        assert!(!changed.is_empty());
        // Recompute the roll over every cell the blast could reach, from
        // the snapshot, so floor blocks use their own harvest entries.
        let mut expected: std::collections::BTreeSet<((i32, i32, i32), i16)> =
            std::collections::BTreeSet::new();
        let mut destroyed = 0;
        for y in 61..=67 {
            for x in -3..=3 {
                for z in -3..=3 {
                    let previous = before.get(x, y, z);
                    if previous != 0 && world.get(x, y, z) == 0 {
                        destroyed += 1;
                        if let Some(stack) = special::blast_harvest_item(previous, (x, y, z), phase)
                        {
                            expected.insert(((x, y, z), stack.id));
                        }
                    }
                }
            }
        }
        let yielded: std::collections::BTreeSet<((i32, i32, i32), i16)> = drops
            .into_iter()
            .map(|drop| (drop.pos, drop.stack.id))
            .collect();
        assert_eq!(yielded, expected, "creeper loot must equal the roll");
        assert!(destroyed >= 8, "the blast must delete a real volume");
        assert!(
            !expected.is_empty(),
            "a full blast volume at a third rate cannot all miss"
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn add030_self_oscillating_circuit_stays_bounded_and_settles() {
        let path = std::env::temp_dir().join(format!("ir1710-add030-{}.irw", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut world = World::new();
        for x in -2..=26 {
            for z in -2..=6 {
                world.import_block(x, 63, z, 1 << 4).unwrap();
            }
        }
        // Self-oscillating repeater ring: dust corners, repeaters
        // mid-side facing clockwise. Seeded with a 4-tick lever pulse,
        // the pulse circulates on its own through neighbor updates.
        world.import_block(0, 64, 0, 55 << 4).unwrap();
        world.import_block(1, 64, 0, (93 << 4) | 1).unwrap();
        world.import_block(2, 64, 0, 55 << 4).unwrap();
        world.import_block(2, 64, 1, (93 << 4) | 2).unwrap();
        world.import_block(2, 64, 2, 55 << 4).unwrap();
        world.import_block(1, 64, 2, (93 << 4) | 3).unwrap();
        world.import_block(0, 64, 2, 55 << 4).unwrap();
        world.import_block(0, 64, 1, 93 << 4).unwrap();
        // An unrelated lever line far away: it must keep working
        // while the oscillator runs.
        world.import_block(20, 64, 0, (69 << 4) | 5).unwrap();
        for x in 21..=24 {
            world.import_block(x, 64, 0, 55 << 4).unwrap();
        }
        world.import_block(-1, 64, 0, (69 << 4) | 13).unwrap();
        world.save(&path).unwrap();
        for _ in 0..4 {
            world.block_tick(&path, 64).unwrap();
        }
        world.update_and_save(&path, -1, 64, 0, 0).unwrap();

        let phase0 = world.fluid_phase;
        let mut transitions = 0;
        let mut prev = world.get(1, 64, 0) >> 4;
        for tick in 0..280 {
            if tick == 100 {
                world
                    .update_and_save(&path, 20, 64, 0, (69 << 4) | 13)
                    .unwrap();
            }
            let changed = world.block_tick(&path, 8).unwrap();
            assert!(
                changed.len() <= 64,
                "unbounded block changes on tick {tick}: {}",
                changed.len()
            );
            assert!(
                world.pending_circuit.len() <= 128,
                "unbounded pending circuit on tick {tick}"
            );
            let now = world.get(1, 64, 0) >> 4;
            if now != prev {
                transitions += 1;
                prev = now;
            }
        }
        assert_eq!(
            world.fluid_phase,
            phase0 + 280,
            "the world tick must advance on every call while a loop runs"
        );
        assert!(
            transitions >= 8,
            "the seeded pulse must keep circulating on its own, saw {transitions}"
        );
        assert_eq!(
            world.get(24, 64, 0),
            (55 << 4) | 12,
            "unrelated line still propagates while the loop runs"
        );

        // Break the loop: the circuit must settle to a fixed state and
        // persist it, instead of oscillating or jamming the queues.
        world.update_and_save(&path, 2, 64, 2, 0).unwrap();
        for _ in 0..200 {
            world.block_tick(&path, 8).unwrap();
        }
        for &(x, z) in &[(1, 0), (2, 1), (1, 2), (0, 1)] {
            assert_eq!(world.get(x, 64, z) >> 4, 93, "repeater stuck on at {x},{z}");
        }
        for &(x, z) in &[(0, 0), (2, 0), (0, 2)] {
            assert_eq!(world.get(x, 64, z), 55 << 4, "dust stuck on at {x},{z}");
        }
        let reloaded = World::load(&path).unwrap();
        for &(x, z) in &[(1, 0), (2, 1), (1, 2), (0, 1), (0, 0), (2, 0), (0, 2)] {
            assert_eq!(reloaded.get(x, 64, z), world.get(x, 64, z));
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn add027_blast_across_chunk_border_matches_saved_edits() {
        let path = std::env::temp_dir().join(format!("ir1710-add027-{}.irw", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut world = World::new();
        // A stone slab spanning the four chunks around corner (16, 16),
        // plus a control block far outside any blast radius. The world
        // has its own terrain below the slab, so snapshot the whole
        // blast bounding box before firing.
        let mut slab = Vec::new();
        for x in 12..=19 {
            for z in 12..=19 {
                world.import_block(x, 64, z, 1 << 4).unwrap();
                slab.push((x, 64, z));
            }
        }
        world.import_block(24, 64, 24, 1 << 4).unwrap();
        world.save(&path).unwrap();
        let mut before = std::collections::BTreeMap::new();
        for x in 12..=18 {
            for y in 61..=67 {
                for z in 12..=18 {
                    before.insert((x, y, z), world.get(x, y, z));
                }
            }
        }

        // Blast centered on the chunk corner cell (15, 64, 15).
        let (changed, _) = world
            .creeper_blast_and_save(&path, (15, 64, 15), 3.0)
            .unwrap();
        let changed_set: std::collections::BTreeSet<_> = changed.iter().copied().collect();
        assert!(!changed_set.is_empty());
        // The notified set must really span all four chunks.
        assert!(changed_set.iter().any(|&(x, _, z)| x < 16 && z < 16));
        assert!(changed_set.iter().any(|&(x, _, z)| x >= 16 && z < 16));
        assert!(changed_set.iter().any(|&(x, _, z)| x < 16 && z >= 16));
        assert!(changed_set.iter().any(|&(x, _, z)| x >= 16 && z >= 16));
        // Only previously non-air cells may be notified.
        for &cell in &changed_set {
            assert_ne!(before[&cell], 0, "notified air cell {cell:?}");
        }

        // Live state and the persisted edits must agree exactly with
        // the notification set: notified -> air, everything else as it
        // was before, in memory and after reload.
        let reloaded = World::load(&path).unwrap();
        for (&cell, &previous) in &before {
            let expected = if changed_set.contains(&cell) {
                0
            } else {
                previous
            };
            assert_eq!(world.get(cell.0, cell.1, cell.2), expected, "live {cell:?}");
            assert_eq!(
                reloaded.get(cell.0, cell.1, cell.2),
                expected,
                "reloaded {cell:?}"
            );
        }
        for &cell in &slab {
            if !changed_set.contains(&cell) {
                assert_eq!(reloaded.get(cell.0, cell.1, cell.2), 1 << 4);
            }
        }
        assert_eq!(world.get(24, 64, 24), 1 << 4);
        assert_eq!(reloaded.get(24, 64, 24), 1 << 4);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn add028_snow_and_ice_melt_at_block_light_12_and_persist() {
        let path =
            std::env::temp_dir().join(format!("ir1710-add028-melt-{}.irw", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut world = World::new();
        // Snow station: layer beside a floor torch (metadata 5; block
        // light 13 at distance 1). Ice station: a walled cell with a
        // torch standing on the ice (face light 14), so meltwater is
        // contained and cannot wash the other stations. Two dark
        // controls far from any light.
        world.import_block(0, 63, 0, 1 << 4).unwrap();
        world.import_block(0, 64, 0, 78 << 4).unwrap();
        world.import_block(1, 63, 0, 1 << 4).unwrap();
        world.import_block(1, 64, 0, (50 << 4) | 5).unwrap();
        world.import_block(20, 63, 0, 1 << 4).unwrap();
        world.import_block(20, 64, 0, 79 << 4).unwrap();
        world.import_block(20, 65, 0, (50 << 4) | 5).unwrap();
        for (x, z) in [(19, 0), (21, 0), (20, -1), (20, 1)] {
            world.import_block(x, 64, z, 1 << 4).unwrap();
        }
        world.import_block(8, 63, 0, 1 << 4).unwrap();
        world.import_block(8, 64, 0, 78 << 4).unwrap();
        world.import_block(12, 63, 0, 1 << 4).unwrap();
        world.import_block(12, 64, 0, 79 << 4).unwrap();
        world.save(&path).unwrap();
        // Reload so the load scan registers the snow/ice cells as
        // ecology candidates, exactly as after a server restart.
        let mut world = World::load(&path).unwrap();
        assert_eq!(world.get(0, 64, 0), 78 << 4);
        assert_eq!(world.get(20, 64, 0), 79 << 4);
        // The load scan registered both cells; keep only the test
        // cells so the budgeted iteration reaches them
        // deterministically (the rule under test is the melt).
        assert!(world.pending_ecology.contains(&(0, 64, 0)));
        assert!(world.pending_ecology.contains(&(20, 64, 0)));
        world
            .pending_ecology
            .retain(|pos| matches!(pos, (0, 64, 0) | (20, 64, 0) | (8, 64, 0) | (12, 64, 0)));
        assert!(world.light_at(0, 64, 0).0 >= 12, "torch light reaches snow");
        assert!(world.light_at(8, 64, 0).0 < 12, "control stays dark");
        for _ in 0..200 {
            world.block_tick(&path, 512).unwrap();
        }
        assert_eq!(world.get(0, 64, 0), 0, "snow melts at block light >= 12");
        assert!(
            matches!(world.get(20, 64, 0) >> 4, 8 | 9),
            "ice melts to water, got {}",
            world.get(20, 64, 0) >> 4
        );
        assert_eq!(world.get(8, 64, 0), 78 << 4, "dark control snow stays");
        assert_eq!(world.get(12, 64, 0), 79 << 4, "dark control ice stays");
        let reloaded = World::load(&path).unwrap();
        assert_eq!(reloaded.get(0, 64, 0), 0);
        assert!(matches!(reloaded.get(20, 64, 0) >> 4, 8 | 9));
        assert_eq!(reloaded.get(8, 64, 0), 78 << 4);
        assert_eq!(reloaded.get(12, 64, 0), 79 << 4);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn add028_rain_forms_snow_and_ice_in_cold_biomes() {
        let path =
            std::env::temp_dir().join(format!("ir1710-add028-form-{}.irw", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut world = World::expanded(42, crate::dimensions::Dimension::Overworld);
        // In the expanded worldgen, cold-biome land columns carry a
        // snow layer and open water is unfrozen at the surface. Find
        // one of each.
        let mut snow_col = None;
        let mut water_col = None;
        'scan: for x in -256..256 {
            for z in -256..256 {
                if !world.is_cold_biome(x, z) {
                    continue;
                }
                for y in (40..=140).rev() {
                    let cell = world.get(x, y, z);
                    if cell == 0 {
                        continue;
                    }
                    if cell >> 4 == 78 && snow_col.is_none() {
                        snow_col = Some((x, y, z));
                    } else if cell >> 4 == 9 && water_col.is_none() {
                        water_col = Some((x, y, z));
                    }
                    break;
                }
                if snow_col.is_some() && water_col.is_some() {
                    break 'scan;
                }
            }
        }
        let (sx, sy, sz) = snow_col.expect("a snow-covered cold column exists");
        let (wx, wy, wz) = water_col.expect("an open-water cold column exists");
        // Clear the snow layer: the solid top underneath becomes the
        // weather column, and rain must lay a fresh layer on it.
        world.import_block(sx, sy, sz, 0).unwrap();
        let solid = world.get(sx, sy - 1, sz);
        assert!(
            matches!(solid >> 4, 1 | 2 | 3 | 4 | 5 | 12 | 13 | 24 | 80),
            "cleared column exposes a snow-eligible top, got {}",
            solid >> 4
        );
        world.observe_weather_chunk(sx.div_euclid(16), sz.div_euclid(16));
        world.observe_weather_chunk(wx.div_euclid(16), wz.div_euclid(16));
        world.set_raining(true);
        world.save(&path).unwrap();
        for _ in 0..80 {
            world.block_tick(&path, 512).unwrap();
        }
        assert_eq!(world.get(sx, sy, sz), 78 << 4, "snow layer re-forms");
        assert_eq!(world.get(wx, wy, wz), 79 << 4, "surface water freezes");
        let reloaded = World::load(&path).unwrap();
        assert_eq!(reloaded.get(sx, sy, sz), 78 << 4);
        assert_eq!(reloaded.get(wx, wy, wz), 79 << 4);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn chunk_read_snapshot_matches_live_packets_with_edits_and_light_halo() {
        for mut world in [
            World::new(),
            World::with_biomes(42),
            World::expanded(42, crate::dimensions::Dimension::Overworld),
        ] {
            // One inside the chunk, one on each 15-block light halo edge,
            // and one far away that must not inflate the snapshot.
            for (x, z, block) in [
                (-16, -16, (50 << 4) | 1),
                (-31, -16, 50 << 4),
                (-1, -16, 50 << 4),
                (-16, -31, 50 << 4),
                (-16, -1, 50 << 4),
                (200, 200, 89 << 4),
            ] {
                world.import_block(x, 70, z, block).unwrap();
            }
            let snapshot = world.chunk_read_snapshot(-1, -1);
            assert_eq!(snapshot.chunk_data(-1, -1), world.chunk_data(-1, -1));
            assert!(snapshot.edits.len() < world.edits.len());
            assert_eq!(
                snapshot.get(200, 70, 200),
                snapshot.base_block(200, 70, 200)
            );
        }
    }

    #[test]
    fn expanded_overworld_streams_seeded_biomes_instead_of_flat_sections() {
        let world = World::expanded(42, crate::dimensions::Dimension::Overworld);
        let mut heights = BTreeSet::new();
        let mut biomes = BTreeSet::new();
        // Include negative coordinates and cross several noise/biome regions.
        for x in (-768..=768).step_by(96) {
            for z in (-768..=768).step_by(96) {
                heights.insert(world.surface_height_at(x, z).unwrap());
                biomes.insert(world.biome_at(x, z));
            }
        }
        assert!(heights.len() >= 8, "expanded terrain unexpectedly flat");
        assert!(biomes.len() >= 3, "expanded world lacks biome variation");

        let (mask, data) = world.chunk_data(0, 0);
        assert_eq!(
            mask, 0x01ff,
            "expanded Overworld must stream terrain sections"
        );
        // Protocol 5 chunk data ends with 256 column biome IDs in Z-major order.
        let transmitted_biomes = &data[data.len() - 256..];
        for z in [0, 7, 15] {
            for x in [0, 7, 15] {
                assert_eq!(
                    transmitted_biomes[(z * 16 + x) as usize],
                    world.biome_at(x, z),
                    "chunk biome differs from world generator"
                );
            }
        }
        assert_ne!(mask, World::new().chunk_data(0, 0).0);
    }

    fn e46_fixture(label: &str, divergent_anvil: bool) -> (PathBuf, World) {
        let base = std::env::temp_dir().join(format!(
            "industrial-e46-world-{}-{}-{:?}",
            label,
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let root = base.join("anvil");
        let mut exported = World::new();
        if divergent_anvil {
            exported.import_block(2, 90, 3, 5 << 4).unwrap();
        }
        crate::anvil_export::export(&exported, &root).unwrap();
        let path = root.join("flat.irw");
        let mut world = World::new();
        world.save_new(&path).unwrap();
        let lock = Arc::new(Mutex::new(
            crate::session_lock::WorldSessionLock::acquire(&root).unwrap(),
        ));
        world.bind_save_session(&path, lock).unwrap();
        (base, world)
    }

    #[test]
    fn e46_bound_world_block_write_updates_anvil_and_irw_together() {
        let (base, mut world) = e46_fixture("durable", false);
        let root = base.join("anvil");
        let path = root.join("flat.irw");
        assert!(world
            .update_and_flush_existing_anvil(&path, 2, 90, 3, (5 << 4) | 7)
            .unwrap());
        assert!(!world
            .update_and_flush_existing_anvil(&path, 2, 90, 3, (5 << 4) | 7)
            .unwrap());
        assert!(world
            .update_and_flush_existing_anvil(&path, 2, 90, 3, (5 << 4) | 3)
            .unwrap());
        assert_eq!(world.get(2, 90, 3), (5 << 4) | 3);
        assert_eq!(World::load(&path).unwrap().get(2, 90, 3), (5 << 4) | 3);
        let mut region =
            fastanvil::Region::from_stream(File::open(root.join("region/r.0.0.mca")).unwrap())
                .unwrap();
        let chunk =
            crate::legacy_nbt::parse_chunk(&region.read_chunk(0, 0).unwrap().unwrap(), 0, 0)
                .unwrap();
        assert_eq!(
            chunk
                .level
                .sections
                .iter()
                .find(|s| s.y == 5)
                .unwrap()
                .block_at((90 % 16) * 256 + 3 * 16 + 2),
            Some((5, 3))
        );
        assert!(!path.with_extension("pending-txn.json").exists());
        drop(region);
        drop(world);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn e46_refuses_divergent_anvil_without_modifying_world() {
        let (base, mut world) = e46_fixture("anvil-drift", true);
        let root = base.join("anvil");
        let irw_path = root.join("flat.irw");
        let region_path = root.join("region/r.0.0.mca");
        let irw_before = fs::read(&irw_path).unwrap();
        let region_before = fs::read(&region_path).unwrap();
        assert!(world
            .update_and_flush_existing_anvil(&irw_path, 2, 90, 3, (1 << 4) | 2)
            .is_err());
        assert_eq!(world.get(2, 90, 3), 0);
        assert_eq!(fs::read(&irw_path).unwrap(), irw_before);
        assert_eq!(fs::read(&region_path).unwrap(), region_before);
        drop(world);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn e46_refuses_stale_irw_and_pending_redo_without_publishing_anvil() {
        let (base, mut world) = e46_fixture("failclosed", false);
        let root = base.join("anvil");
        let irw_path = root.join("flat.irw");
        let region_path = root.join("region/r.0.0.mca");
        let irw_before = fs::read(&irw_path).unwrap();
        let region_before = fs::read(&region_path).unwrap();
        fs::write(&irw_path, b"stale file").unwrap();
        assert!(world
            .update_and_flush_existing_anvil(&irw_path, 2, 90, 3, 5 << 4)
            .is_err());
        assert_eq!(fs::read(&region_path).unwrap(), region_before);
        fs::write(&irw_path, &irw_before).unwrap();
        fs::write(irw_path.with_extension("pending-txn.json"), b"pending").unwrap();
        assert!(world.save(&irw_path).is_err());
        assert!(world.encoded().is_err());
        assert!(world
            .update_and_flush_existing_anvil(&irw_path, 2, 90, 3, 5 << 4)
            .is_err());
        assert_eq!(fs::read(&irw_path).unwrap(), irw_before);
        assert_eq!(fs::read(&region_path).unwrap(), region_before);
        assert_eq!(world.get(2, 90, 3), 0);
        drop(world);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn e46_multi_block_flush_crosses_chunks_and_region_boundaries_atomically() {
        let (base, mut world) = e46_fixture("multi-region", false);
        let root = base.join("anvil");
        let path = root.join("flat.irw");
        let changes = [
            (0, 90, 0, (5 << 4) | 7),
            (1, 90, 0, (5 << 4) | 3),
            (16, 90, 0, 1 << 4),
            (-1, 90, 0, (17 << 4) | 2),
            (-1, 90, -1, 4 << 4),
        ];
        assert!(world
            .update_many_and_flush_existing_anvil(&path, &changes)
            .unwrap());
        for &(x, y, z, block) in &changes {
            assert_eq!(world.get(x, y, z), block);
            assert_eq!(World::load(&path).unwrap().get(x, y, z), block);
            let region_path = root.join("region").join(format!(
                "r.{}.{}.mca",
                x.div_euclid(512),
                z.div_euclid(512)
            ));
            let mut region =
                fastanvil::Region::from_stream(File::open(&region_path).unwrap()).unwrap();
            let nbt = region
                .read_chunk(
                    x.div_euclid(16).rem_euclid(32) as usize,
                    z.div_euclid(16).rem_euclid(32) as usize,
                )
                .unwrap()
                .unwrap();
            let chunk =
                crate::legacy_nbt::parse_chunk(&nbt, x.div_euclid(16), z.div_euclid(16)).unwrap();
            let index = (y as usize % 16) * 256
                + z.rem_euclid(16) as usize * 16
                + x.rem_euclid(16) as usize;
            let (id, metadata) = chunk
                .level
                .sections
                .iter()
                .find(|section| section.y == (y / 16) as i8)
                .unwrap()
                .block_at(index)
                .unwrap();
            assert_eq!((id << 4) | u16::from(metadata), block);
        }
        assert!(!path.with_extension("pending-txn.json").exists());
        // All no-op edits remain a no-op, not a redundant redo write.
        assert!(!world
            .update_many_and_flush_existing_anvil(&path, &changes)
            .unwrap());
        drop(world);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn e46_multi_block_divergent_later_chunk_rolls_back_all_participants() {
        let (base, mut world) = e46_fixture("multi-stale", true);
        let root = base.join("anvil");
        let irw = root.join("flat.irw");
        let regions = [
            root.join("region/r.0.0.mca"),
            root.join("region/r.-1.0.mca"),
        ];
        let original_irw = fs::read(&irw).unwrap();
        let before: Vec<_> = regions.iter().map(|p| fs::read(p).unwrap()).collect();
        assert!(world
            .update_many_and_flush_existing_anvil(&irw, &[(-1, 90, 0, 1 << 4), (2, 90, 3, 4 << 4)],)
            .is_err());
        for &(x, y, z) in &[(-1, 90, 0), (2, 90, 3)] {
            assert_eq!(world.get(x, y, z), 0);
        }
        assert_eq!(fs::read(&irw).unwrap(), original_irw);
        for (path, expected) in regions.iter().zip(before.iter()) {
            assert_eq!(fs::read(path).unwrap(), *expected);
        }
        assert!(!irw.with_extension("pending-txn.json").exists());
        drop(world);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn e46_multi_block_rejects_duplicates_invalid_and_missing_chunks() {
        let (base, mut world) = e46_fixture("multi-invalid", false);
        let root = base.join("anvil");
        let irw = root.join("flat.irw");
        let region = root.join("region/r.0.0.mca");
        let before_irw = fs::read(&irw).unwrap();
        let before_region = fs::read(&region).unwrap();
        assert!(world
            .update_many_and_flush_existing_anvil(&irw, &[])
            .is_err());
        assert!(world
            .update_many_and_flush_existing_anvil(&irw, &[(0, 90, 0, 1 << 4), (0, 90, 0, 2 << 4)])
            .is_err());
        assert!(world
            .update_many_and_flush_existing_anvil(&irw, &[(0, 256, 0, 1 << 4)])
            .is_err());
        assert!(world
            .update_many_and_flush_existing_anvil(&irw, &[(0, 90, 0, 4096)])
            .is_err());
        // Anvil snapshot exports spawn chunks only; x=512 is absent.
        assert!(
            world
                .update_many_and_flush_existing_anvil(
                    &irw,
                    &[(0, 90, 0, 1 << 4), (512, 90, 0, 1 << 4)],
                )
                .is_err()
        );
        assert_eq!(fs::read(&irw).unwrap(), before_irw);
        assert_eq!(fs::read(&region).unwrap(), before_region);
        assert_eq!(world.get(0, 90, 0), 0);
        drop(world);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn e46_multi_block_changes_in_same_chunk_preserve_other_blocks() {
        let (base, mut world) = e46_fixture("same-chunk", false);
        let root = base.join("anvil");
        let irw = root.join("flat.irw");
        let patches = [(2, 90, 3, (5 << 4) | 1), (3, 90, 3, (5 << 4) | 2)];
        assert!(world
            .update_many_and_flush_existing_anvil(&irw, &patches)
            .unwrap());
        assert_eq!(world.get(2, 90, 3), (5 << 4) | 1);
        assert_eq!(world.get(3, 90, 3), (5 << 4) | 2);
        assert_eq!(World::load(&irw).unwrap().get(3, 90, 3), (5 << 4) | 2);
        drop(world);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn e46_creates_missing_chunk_inside_existing_region_and_keeps_original() {
        let (base, mut world) = e46_fixture("missing-in-region", false);
        let root = base.join("anvil");
        let path = root.join("flat.irw");
        let region_path = root.join("region/r.0.0.mca");
        let before_chunk = {
            let mut region =
                fastanvil::Region::from_stream(File::open(&region_path).unwrap()).unwrap();
            assert!(region.read_chunk(4, 0).unwrap().is_none());
            region.read_chunk(0, 0).unwrap().unwrap()
        };
        world
            .update_many_and_create_missing_anvil_chunk(
                &path,
                &[(64, 90, 2, (5 << 4) | 7), (65, 90, 2, 1 << 4)],
            )
            .unwrap();
        assert_eq!(World::load(&path).unwrap().get(64, 90, 2), (5 << 4) | 7);
        assert_eq!(world.get(65, 90, 2), 1 << 4);
        let mut region = fastanvil::Region::from_stream(File::open(&region_path).unwrap()).unwrap();
        assert_eq!(region.read_chunk(0, 0).unwrap().unwrap(), before_chunk);
        let chunk =
            crate::legacy_nbt::parse_chunk(&region.read_chunk(4, 0).unwrap().unwrap(), 4, 0)
                .unwrap();
        let section = chunk
            .level
            .sections
            .iter()
            .find(|section| section.y == 5)
            .unwrap();
        assert_eq!(section.block_at((90 % 16) * 256 + 2 * 16), Some((5, 7)));
        assert_eq!(section.block_at((90 % 16) * 256 + 2 * 16 + 1), Some((1, 0)));
        assert_eq!(
            chunk.level.extra.get("LightPopulated"),
            Some(&fastnbt::Value::Byte(0))
        );
        assert!(!path.with_extension("pending-txn.json").exists());
        drop(region);
        drop(world);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn e46_creates_whole_missing_region_with_irw_same_generation() {
        let (base, mut world) = e46_fixture("new-region", false);
        let root = base.join("anvil");
        let path = root.join("flat.irw");
        let new_region = root.join("region/r.1.-1.mca");
        assert!(!new_region.exists());
        world
            .update_many_and_create_missing_anvil_chunk(&path, &[(512, 90, -512, 4 << 4)])
            .unwrap();
        assert_eq!(World::load(&path).unwrap().get(512, 90, -512), 4 << 4);
        let mut region = fastanvil::Region::from_stream(File::open(&new_region).unwrap()).unwrap();
        let chunk =
            crate::legacy_nbt::parse_chunk(&region.read_chunk(0, 0).unwrap().unwrap(), 32, -32)
                .unwrap();
        let block = chunk
            .level
            .sections
            .iter()
            .find(|section| section.y == 5)
            .unwrap();
        assert_eq!(block.block_at((90 % 16) * 256), Some((4, 0)));
        assert!(region.read_chunk(1, 0).unwrap().is_none());
        drop(region);
        drop(world);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn e46_missing_chunk_rejects_collisions_and_bad_inputs_without_writes() {
        let (base, mut world) = e46_fixture("new-guard", false);
        let root = base.join("anvil");
        let path = root.join("flat.irw");
        let region_path = root.join("region/r.0.0.mca");
        let old_irw = fs::read(&path).unwrap();
        let old_region = fs::read(&region_path).unwrap();
        // Already present in the exported spawn region: must NEVER replace.
        assert!(world
            .update_many_and_create_missing_anvil_chunk(&path, &[(0, 90, 0, 1 << 4)])
            .is_err());
        assert!(world
            .update_many_and_create_missing_anvil_chunk(
                &path,
                &[(64, 90, 2, 5 << 4), (64, 90, 2, 4 << 4)],
            )
            .is_err());
        assert!(world
            .update_many_and_create_missing_anvil_chunk(
                &path,
                &[(64, 90, 2, 5 << 4), (80, 90, 2, 4 << 4)],
            )
            .is_err());
        assert!(world
            .update_many_and_create_missing_anvil_chunk(&path, &[(64, 256, 2, 5 << 4)])
            .is_err());
        assert!(world
            .update_many_and_create_missing_anvil_chunk(&path, &[(64, 90, 2, 4096)])
            .is_err());
        assert_eq!(fs::read(&path).unwrap(), old_irw);
        assert_eq!(fs::read(&region_path).unwrap(), old_region);
        assert_eq!(world.get(64, 90, 2), 0);
        drop(world);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn e46_new_chunk_rejects_stale_irw_and_previously_edited_column() {
        let (base, mut world) = e46_fixture("missing-stale", false);
        let root = base.join("anvil");
        let path = root.join("flat.irw");
        let old_irw = fs::read(&path).unwrap();
        fs::write(&path, b"not the bound IRW generation").unwrap();
        assert!(world
            .update_many_and_create_missing_anvil_chunk(&path, &[(64, 90, 2, 4 << 4)])
            .is_err());
        assert!(!root.join("region/r.1.0.mca").exists());
        fs::write(&path, &old_irw).unwrap();
        // This IRW already has edits outside any corresponding Anvil chunk.
        world.import_block(64, 90, 2, 1 << 4).unwrap();
        assert!(world
            .update_many_and_create_missing_anvil_chunk(&path, &[(65, 90, 2, 4 << 4)])
            .is_err());
        assert_eq!(fs::read(&path).unwrap(), old_irw);
        drop(world);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn e46_does_not_implicitly_bind_or_create_anvil_storage() {
        let mut detached = World::new();
        assert!(detached
            .update_and_flush_existing_anvil(Path::new("nonexistent-e46.irw"), 0, 64, 0, 1 << 4,)
            .is_err());
        assert_eq!(detached.get(0, 64, 0), 0);
    }

    #[test]
    fn chunk_ids_and_metadata_match_direct_world_samples() {
        // The optimized single-pass packing must retain section order and
        // low/high nibble order, including sparse high sections and negatives.
        let mut world = World::new();
        for (x, y, z, block) in [
            (-16, 70, -1, (35 << 4) | 14),
            (-15, 200, -1, (1 << 4) | 3),
            (-1, 64, -16, (35 << 4) | 5),
            (0, 150, 0, (35 << 4) | 7),
        ] {
            world.import_block(x, y, z, block).unwrap();
        }
        for (cx, cz) in [(-1, -1), (0, 0), (1, -1)] {
            let (mask, packet) = world.chunk_data(cx, cz);
            let sections: Vec<i32> = (0..16).filter(|y| mask & (1 << y) != 0).collect();
            let mut expected_ids = Vec::new();
            let mut expected_metadata = Vec::new();
            for &section in &sections {
                for y in 0..16 {
                    for z in 0..16 {
                        for x in 0..16 {
                            let state = world.get(cx * 16 + x, section * 16 + y, cz * 16 + z);
                            expected_ids.push((state >> 4) as u8);
                        }
                    }
                }
            }
            for &section in &sections {
                for y in 0..16 {
                    for z in 0..16 {
                        for x in (0..16).step_by(2) {
                            let a = world.get(cx * 16 + x, section * 16 + y, cz * 16 + z);
                            let b = world.get(cx * 16 + x + 1, section * 16 + y, cz * 16 + z);
                            expected_metadata.push((a as u8 & 15) | ((b as u8 & 15) << 4));
                        }
                    }
                }
            }
            let ids = expected_ids.len();
            let metadata = expected_metadata.len();
            assert_eq!(&packet[..ids], expected_ids.as_slice());
            assert_eq!(&packet[ids..ids + metadata], expected_metadata.as_slice());
            assert_eq!(packet.len(), sections.len() * 10240 + 256);
        }
    }

    #[test]
    fn live_village_doors_follow_world_edits_and_ignore_other_dimensions() {
        let seed = 42;
        let mut world = World::expanded(seed, crate::dimensions::Dimension::Overworld);
        let mut negative_checked = false;
        let mut positive_checked = false;
        for gx in -8..=8 {
            for gz in -8..=8 {
                let x = gx * 192 + 48;
                let z = gz * 192 + 48;
                let negative = gx < 0 && gz < 0 && !negative_checked;
                let positive = gx > 0 && gz > 0 && !positive_checked;
                if !negative && !positive {
                    continue;
                }
                let Some(doors) = world.live_village_house_doors(x, z) else {
                    continue;
                };
                let [first, second] = doors;
                let [dx, dy, dz] = first.expect("generated first house door");
                assert!(second.is_some(), "generated second house door");
                let lower = world.get(dx, dy, dz);
                let upper = world.get(dx, dy + 1, dz);

                world.import_block(dx, dy, dz, 0).unwrap();
                assert_eq!(world.live_village_house_doors(x, z), Some([None, second]));
                world.import_block(dx, dy, dz, lower).unwrap();

                // Opening a door and changing its upper-half hinge metadata
                // must not make an otherwise intact wooden door disappear.
                world.import_block(dx, dy, dz, lower ^ 4).unwrap();
                world.import_block(dx, dy + 1, dz, upper ^ 1).unwrap();
                assert_eq!(world.live_village_house_doors(x, z), Some(doors));

                world.import_block(dx, dy + 1, dz, 71 << 4 | 8).unwrap();
                assert_eq!(world.live_village_house_doors(x, z), Some([None, second]));
                world.import_block(dx, dy, dz, lower).unwrap();
                world.import_block(dx, dy + 1, dz, upper).unwrap();
                assert_eq!(world.live_village_house_doors(x, z), Some(doors));

                // Both halves may survive a terrain edit even though a door
                // without a solid foundation must cease being a village goal.
                let support = world.get(dx, dy - 1, dz);
                for unsupported in [0, 9 << 4, 50 << 4] {
                    world.import_block(dx, dy - 1, dz, unsupported).unwrap();
                    assert_eq!(world.live_village_house_doors(x, z), Some([None, second]));
                }
                world.import_block(dx, dy - 1, dz, support).unwrap();
                assert_eq!(world.live_village_house_doors(x, z), Some(doors));
                if negative {
                    negative_checked = true;
                } else {
                    positive_checked = true;
                }
            }
        }
        assert!(negative_checked && positive_checked);
        assert_eq!(world.live_village_house_doors(i32::MIN, 0), None);
        assert_eq!(World::new().live_village_house_doors(0, 0), None);
        assert_eq!(
            World::expanded(seed, crate::dimensions::Dimension::Nether)
                .live_village_house_doors(0, 0),
            None
        );
    }

    #[test]
    fn mining_partner_finds_only_valid_bed_and_door_halves() {
        let mut world = World::new();
        for id in [64_u16, 71] {
            world.import_block(2, 64, 3, id << 4 | 2).unwrap();
            world.import_block(2, 65, 3, id << 4 | 8).unwrap();
            assert_eq!(world.mining_partner(2, 64, 3), Some((2, 65, 3)));
            assert_eq!(world.mining_partner(2, 65, 3), Some((2, 64, 3)));
            world.import_block(2, 65, 3, 1 << 4).unwrap();
            assert_eq!(world.mining_partner(2, 64, 3), None);
        }
        for (facing, dx, dz) in [(0, 0, 1), (1, -1, 0), (2, 0, -1), (3, 1, 0)] {
            world.import_block(10, 64, 10, 26 << 4 | facing).unwrap();
            world
                .import_block(10 + dx, 64, 10 + dz, 26 << 4 | facing | 8)
                .unwrap();
            assert_eq!(
                world.mining_partner(10, 64, 10),
                Some((10 + dx, 64, 10 + dz))
            );
            assert_eq!(
                world.mining_partner(10 + dx, 64, 10 + dz),
                Some((10, 64, 10))
            );
            world
                .import_block(10 + dx, 64, 10 + dz, 26 << 4 | ((facing + 1) & 3) | 8)
                .unwrap();
            assert_eq!(world.mining_partner(10, 64, 10), None);
            world.import_block(10, 64, 10, 0).unwrap();
            world.import_block(10 + dx, 64, 10 + dz, 0).unwrap();
        }
        world.import_block(4, 255, 4, 64 << 4).unwrap();
        assert_eq!(world.mining_partner(4, 255, 4), None);
        assert_eq!(world.mining_partner(i32::MIN, 64, 0), None);
    }

    #[test]
    fn journaled_container_mining_preserves_all_slots_and_clears_saved_tile_state() {
        use crate::brewing::{Brewer, Brewers};
        use crate::chests::{Chests, CHEST_SLOTS};
        use crate::dispensers::{Devices, DEVICE_SLOTS};
        use crate::furnaces::{Furnace, Furnaces, FURNACE_SLOTS};
        use crate::ground_items::GroundItems;
        use crate::hoppers::{Hoppers, HOPPER_SLOTS};
        use crate::inventory::Stack;

        let root = std::env::temp_dir().join(format!(
            "ir1710-container-mining-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        for id in [54_u16, 61, 154, 23, 158, 117] {
            let world_file = root.join(format!("container-{id}.irw"));
            let drop_file = GroundItems::location(&world_file);
            let journal_file = world_file.with_extension("pending-txn.json");
            let source = Stack {
                id: if id == 117 { 373 } else { 264 },
                count: if id == 117 { 1 } else { 17 },
                damage: 0,
                nbt: None,
            };
            let mut original_world = World::new();
            original_world.import_block(0, 64, 0, id << 4).unwrap();
            original_world.save(&world_file).unwrap();
            let staged_world = original_world
                .stage_mining_removal(0, 64, 0)
                .unwrap()
                .unwrap();
            assert_eq!(original_world.get(0, 64, 0) >> 4, id);
            let ground = GroundItems::default();
            let block_drop = Stack {
                id: match id {
                    61 => 61,
                    117 => 379,
                    _ => id as i16,
                },
                count: 1,
                damage: 0,
                nbt: None,
            };
            let (next_ground, entities) = ground
                .stage_put_many(
                    &[block_drop, source],
                    (0, 64, 0),
                    crate::ground_items::DropSource::BlockBreak,
                )
                .unwrap();
            assert_eq!(entities.len(), 2);
            let (storage_file, storage_bytes) = match id {
                54 => {
                    let mut slots = [None; CHEST_SLOTS];
                    slots[4] = Some(source);
                    let storage = Chests::default().staged_update((0, 64, 0), slots).unwrap();
                    fs::write(Chests::location(&world_file), storage.encoded().unwrap()).unwrap();
                    let staged = storage
                        .staged_update((0, 64, 0), [None; CHEST_SLOTS])
                        .unwrap();
                    (Chests::location(&world_file), staged.encoded().unwrap())
                }
                61 => {
                    let mut furnace = Furnace::default();
                    furnace.slots[1] = Some(source);
                    let storage = Furnaces::default()
                        .staged_update((0, 64, 0), furnace)
                        .unwrap();
                    fs::write(Furnaces::location(&world_file), storage.encoded().unwrap()).unwrap();
                    let staged = storage
                        .staged_update((0, 64, 0), Furnace::default())
                        .unwrap();
                    assert_eq!(furnace.slots.len(), FURNACE_SLOTS);
                    (Furnaces::location(&world_file), staged.encoded().unwrap())
                }
                154 => {
                    let mut slots = [None; HOPPER_SLOTS];
                    slots[4] = Some(source);
                    let storage = Hoppers::default().staged_update((0, 64, 0), slots).unwrap();
                    fs::write(Hoppers::location(&world_file), storage.encoded().unwrap()).unwrap();
                    let staged = storage.staged_remove((0, 64, 0)).unwrap();
                    (Hoppers::location(&world_file), staged.encoded().unwrap())
                }
                23 | 158 => {
                    let mut slots = [None; DEVICE_SLOTS];
                    slots[8] = Some(source);
                    let storage = Devices::default().staged_update((0, 64, 0), slots).unwrap();
                    let file = Devices::location(&world_file);
                    fs::write(&file, storage.encoded().unwrap()).unwrap();
                    let staged = storage
                        .staged_update((0, 64, 0), [None; DEVICE_SLOTS])
                        .unwrap();
                    (file, staged.encoded().unwrap())
                }
                117 => {
                    let mut stand = Brewer::default();
                    stand.slots[0] = Some(source);
                    let storage = Brewers::default().staged_update((0, 64, 0), stand).unwrap();
                    let file = Brewers::location(&world_file);
                    fs::write(&file, storage.encoded().unwrap()).unwrap();
                    let staged = storage
                        .staged_update((0, 64, 0), Brewer::default())
                        .unwrap();
                    (file, staged.encoded().unwrap())
                }
                _ => unreachable!(),
            };
            assert_eq!(
                fs::read(&world_file).unwrap(),
                original_world.encoded().unwrap()
            );
            crate::journal::commit(
                &journal_file,
                &[
                    (world_file.as_path(), staged_world.encoded().unwrap()),
                    (storage_file.as_path(), storage_bytes),
                    (drop_file.as_path(), next_ground.encoded().unwrap()),
                ],
            )
            .unwrap();
            assert_eq!(World::load(&world_file).unwrap().get(0, 64, 0), 0);
            match id {
                54 => assert!(!Chests::load(&storage_file).unwrap().is_nonempty((0, 64, 0))),
                61 => assert!(!Furnaces::load(&storage_file)
                    .unwrap()
                    .get((0, 64, 0))
                    .occupied()),
                154 => assert!(!Hoppers::load(&storage_file)
                    .unwrap()
                    .has_contents((0, 64, 0))),
                23 | 158 => assert!(Devices::load(&storage_file)
                    .unwrap()
                    .slots((0, 64, 0))
                    .iter()
                    .all(Option::is_none)),
                117 => assert!(!Brewers::load(&storage_file)
                    .unwrap()
                    .is_nonempty((0, 64, 0))),
                _ => unreachable!(),
            };
            let actual: Vec<_> = GroundItems::load(&drop_file)
                .unwrap()
                .items()
                .map(|item| item.stack)
                .collect();
            assert_eq!(actual, vec![block_drop, source]);
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn journaled_devices_and_brewer_keep_every_occupied_slot_after_mining() {
        use crate::brewing::{Brewer, Brewers};
        use crate::dispensers::{Devices, DEVICE_SLOTS};
        use crate::ground_items::GroundItems;
        use crate::inventory::Stack;

        let root = std::env::temp_dir().join(format!(
            "ir1710-device-brewer-mining-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        for id in [23_u16, 158, 117] {
            let world_path = root.join(format!("{id}.irw"));
            let ground_path = GroundItems::location(&world_path);
            let journal_path = world_path.with_extension("pending-txn.json");
            let mut world = World::new();
            world.import_block(0, 64, 0, id << 4).unwrap();
            world.save(&world_path).unwrap();
            let staged_world = world.stage_mining_removal(0, 64, 0).unwrap().unwrap();
            let make_stack = |id, count| Stack {
                id,
                count,
                damage: 0,
                nbt: None,
            };
            let (storage_path, old_bytes, new_bytes, contents) = if id == 117 {
                let mut stand = Brewer::default();
                stand.slots[0] = Some(make_stack(373, 1));
                stand.slots[2] = Some(make_stack(374, 1));
                stand.slots[3] = Some(make_stack(372, 5));
                let original = Brewers::default().staged_update((0, 64, 0), stand).unwrap();
                let staged = original
                    .staged_update((0, 64, 0), Brewer::default())
                    .unwrap();
                (
                    Brewers::location(&world_path),
                    original.encoded().unwrap(),
                    staged.encoded().unwrap(),
                    stand.slots.into_iter().flatten().collect::<Vec<_>>(),
                )
            } else {
                let mut slots = [None; DEVICE_SLOTS];
                slots[0] = Some(make_stack(1, 64));
                slots[4] = Some(make_stack(264, 17));
                slots[8] = Some(make_stack(373, 1));
                let original = Devices::default().staged_update((0, 64, 0), slots).unwrap();
                let staged = original
                    .staged_update((0, 64, 0), [None; DEVICE_SLOTS])
                    .unwrap();
                (
                    Devices::location(&world_path),
                    original.encoded().unwrap(),
                    staged.encoded().unwrap(),
                    slots.into_iter().flatten().collect::<Vec<_>>(),
                )
            };
            fs::write(&storage_path, old_bytes).unwrap();
            let block_item = make_stack(if id == 117 { 379 } else { id as i16 }, 1);
            let mut all_drops = vec![block_item];
            all_drops.extend(contents.iter().copied());
            let (staged_ground, _) = GroundItems::default()
                .stage_put_many(
                    &all_drops,
                    (0, 64, 0),
                    crate::ground_items::DropSource::BlockBreak,
                )
                .unwrap();
            crate::journal::commit(
                &journal_path,
                &[
                    (world_path.as_path(), staged_world.encoded().unwrap()),
                    (storage_path.as_path(), new_bytes),
                    (ground_path.as_path(), staged_ground.encoded().unwrap()),
                ],
            )
            .unwrap();
            assert_eq!(World::load(&world_path).unwrap().get(0, 64, 0), 0);
            if id == 117 {
                assert_eq!(
                    Brewers::load(&storage_path).unwrap().get((0, 64, 0)),
                    Brewer::default()
                );
            } else {
                assert!(Devices::load(&storage_path)
                    .unwrap()
                    .slots((0, 64, 0))
                    .iter()
                    .all(Option::is_none));
            }
            let saved_drops = GroundItems::load(&ground_path)
                .unwrap()
                .items()
                .map(|entity| entity.stack)
                .collect::<Vec<_>>();
            assert_eq!(
                saved_drops, all_drops,
                "every stack survives for block {id}"
            );
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn staged_mining_removal_keeps_original_unchanged_until_publish() {
        let world = World::new();
        let original = world.get(0, 63, 0);
        assert_ne!(original, 0);
        let next = world.stage_mining_removal(0, 63, 0).unwrap().unwrap();
        assert_eq!(world.get(0, 63, 0), original);
        assert_eq!(next.get(0, 63, 0), 0);
        assert!(next.stage_mining_removal(0, 63, 0).unwrap().is_none());
        assert!(world.stage_mining_removal(0, -1, 0).unwrap().is_none());
    }

    #[test]
    fn mining_both_structure_halves_persists_one_atomic_world_snapshot() {
        let path =
            std::env::temp_dir().join(format!("ir1710-paired-mining-{}.irw", std::process::id()));
        let _ = fs::remove_file(&path);
        let mut world = World::new();
        world.import_block(7, 64, 7, 26 << 4 | 3).unwrap();
        world.import_block(8, 64, 7, 26 << 4 | 3 | 8).unwrap();
        let partner = world.mining_partner(8, 64, 7).unwrap();
        assert_eq!(partner, (7, 64, 7));
        assert!(world
            .update_many_and_save(
                &path,
                &[(8, 64, 7, 0), (partner.0, partner.1, partner.2, 0)]
            )
            .unwrap());
        let restored = World::load(&path).unwrap();
        assert_eq!(restored.get(8, 64, 7), 0);
        assert_eq!(restored.get(7, 64, 7), 0);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn player_built_village_doors_follow_edits_and_survive_restart() {
        let seed = 42;
        let mut world = World::expanded(seed, crate::dimensions::Dimension::Overworld);
        let (cx, base, cz) = (-8..=8)
            .flat_map(|gx| (-8..=8).map(move |gz| (gx * 192 + 48, gz * 192 + 48)))
            .find_map(|(x, z)| crate::worldgen::village_center(seed, x, z))
            .expect("seed 42 has a generated village");
        let generated = world.live_village_house_doors(cx, cz).unwrap();
        let placed = [cx, base + 1, cz + 8];
        let outside = [cx + 32, base + 1, cz];
        let mut expected: BTreeSet<[i32; 3]> = generated.into_iter().flatten().collect();
        world
            .import_block(placed[0], placed[1] - 1, placed[2], 1 << 4)
            .unwrap();
        assert_eq!(
            world.village_doors_including_player_edits(cx, cz),
            Some(expected.iter().copied().collect())
        );
        // A lone lower half is never a valid door.
        world
            .import_block(placed[0], placed[1], placed[2], 64 << 4)
            .unwrap();
        assert!(!world
            .village_doors_including_player_edits(cx, cz)
            .unwrap()
            .contains(&placed));
        world
            .import_block(placed[0], placed[1] + 1, placed[2], 64 << 4 | 8)
            .unwrap();
        expected.insert(placed);
        assert_eq!(
            world.village_doors_including_player_edits(cx, cz),
            Some(expected.iter().copied().collect())
        );
        // Upper-half replacement, including an iron door, invalidates it.
        world
            .import_block(placed[0], placed[1] + 1, placed[2], 71 << 4 | 8)
            .unwrap();
        assert!(!world
            .village_doors_including_player_edits(cx, cz)
            .unwrap()
            .contains(&placed));
        world
            .import_block(placed[0], placed[1] + 1, placed[2], 64 << 4 | 9)
            .unwrap();
        world
            .import_block(outside[0], outside[1], outside[2], 64 << 4)
            .unwrap();
        world
            .import_block(outside[0], outside[1] + 1, outside[2], 64 << 4 | 8)
            .unwrap();
        assert!(!world
            .village_doors_including_player_edits(cx, cz)
            .unwrap()
            .contains(&outside));
        // Removing a generated door must also remove it from the combined set.
        let removed = generated[0].unwrap();
        world
            .import_block(removed[0], removed[1], removed[2], 0)
            .unwrap();
        expected.remove(&removed);
        assert_eq!(
            world.village_doors_including_player_edits(cx, cz),
            Some(expected.iter().copied().collect())
        );
        let path = std::env::temp_dir().join(format!(
            "ir1710-player-village-doors-{}.irw",
            std::process::id()
        ));
        let _ = fs::remove_file(&path);
        world.save(&path).unwrap();
        let restored = World::load(&path).unwrap();
        assert_eq!(
            restored.village_doors_including_player_edits(cx, cz),
            Some(expected.into_iter().collect())
        );
        assert_eq!(
            restored.village_doors_including_player_edits(cx + 32, cz),
            None
        );
        assert_eq!(
            restored.village_doors_including_player_edits(i32::MIN, 0),
            None
        );
        assert_eq!(
            World::expanded(seed, crate::dimensions::Dimension::Nether)
                .village_doors_including_player_edits(cx, cz),
            None
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn village_core_prioritizes_nearby_door_after_many_distant_edits() {
        let seed = 42;
        let mut world = World::expanded(seed, crate::dimensions::Dimension::Overworld);
        let (cx, base, cz) = (-8..=8)
            .flat_map(|gx| (-8..=8).map(move |gz| (gx * 192 + 48, gz * 192 + 48)))
            .find_map(|(x, z)| crate::worldgen::village_center(seed, x, z))
            .expect("seed 42 has a generated village");
        let generated = world.live_village_house_doors(cx, cz).unwrap();

        // More than 128 valid but distant doors sort before the nearby door
        // in the edit map. They must not consume the entire live door budget.
        for x_offset in -30..=-25 {
            for z_offset in -20..=20 {
                let x = cx + x_offset;
                let z = cz + z_offset;
                world.import_block(x, 199, z, 1 << 4).unwrap();
                world.import_block(x, 200, z, 64 << 4).unwrap();
                world.import_block(x, 201, z, 64 << 4 | 8).unwrap();
            }
        }
        let near = [cx + 2, base + 1, cz + 10];
        world
            .import_block(near[0], near[1] - 1, near[2], 1 << 4)
            .unwrap();
        world
            .import_block(near[0], near[1], near[2], 64 << 4)
            .unwrap();
        world
            .import_block(near[0], near[1] + 1, near[2], 64 << 4 | 8)
            .unwrap();

        let doors = world.village_doors_including_player_edits(cx, cz).unwrap();
        assert_eq!(doors.len(), 128);
        assert!(doors.contains(&near), "nearby door must not be crowded out");
        for door in generated.into_iter().flatten() {
            assert!(
                doors.contains(&door),
                "generated village door must be retained"
            );
        }
        assert!(!doors.contains(&[cx - 30, 200, cz - 20]));

        world
            .import_block(near[0], near[1] + 1, near[2], 0)
            .unwrap();
        assert!(!world
            .village_doors_including_player_edits(cx, cz)
            .unwrap()
            .contains(&near));
        world
            .import_block(near[0], near[1] + 1, near[2], 64 << 4 | 8)
            .unwrap();
        assert!(world
            .village_doors_including_player_edits(cx, cz)
            .unwrap()
            .contains(&near));
    }

    #[test]
    fn village_annex_uses_only_connected_live_doors_and_survives_restart() {
        let seed = 42;
        let mut world = World::expanded(seed, crate::dimensions::Dimension::Overworld);
        let (cx, _, cz) = (-8..=8)
            .flat_map(|gx| (-8..=8).map(move |gz| (gx * 192 + 48, gz * 192 + 48)))
            .find_map(|(x, z)| crate::worldgen::village_center(seed, x, z))
            .expect("seed 42 has a generated village");
        let anchor = world.live_village_house_doors(cx, cz).unwrap()[1].unwrap();
        let annex = [anchor[0] + 15, anchor[1], anchor[2]];
        let chained = [anchor[0] + 30, anchor[1], anchor[2]];
        let disconnected = [cx - 45, anchor[1], cz + 40];
        // An upper-floor door is horizontally adjacent to the annex but
        // cannot form a village link across a sixteen-block vertical gap.
        let elevated = [annex[0], annex[1] + 16, annex[2] + 1];
        assert_eq!(
            world.village_doors_with_bounded_annex(chained[0], chained[2]),
            None
        );
        for door in [annex, chained, disconnected, elevated] {
            world
                .import_block(door[0], door[1] - 1, door[2], 1 << 4)
                .unwrap();
            world
                .import_block(door[0], door[1], door[2], 64 << 4 | 2)
                .unwrap();
            world
                .import_block(door[0], door[1] + 1, door[2], 64 << 4 | 8)
                .unwrap();
        }
        let active = world
            .village_doors_with_bounded_annex(chained[0], chained[2])
            .unwrap();
        assert!(active.contains(&annex));
        assert!(active.contains(&chained));
        assert!(!active.contains(&disconnected));
        assert!(!active.contains(&elevated));
        assert!(!world
            .village_doors_including_player_edits(cx, cz)
            .unwrap()
            .contains(&annex));
        assert_eq!(world.village_doors_with_bounded_annex(cx + 48, cz), None);

        let path =
            std::env::temp_dir().join(format!("ir1710-village-annex-{}.irw", std::process::id()));
        let _ = fs::remove_file(&path);
        world.save(&path).unwrap();
        let mut restored = World::load(&path).unwrap();
        let restored_doors = restored
            .village_doors_with_bounded_annex(chained[0], chained[2])
            .unwrap();
        assert!(restored_doors.contains(&chained));
        assert!(!restored_doors.contains(&elevated));
        // The distant annex door must disappear when its only bridge breaks,
        // even though its two halves remain intact in the live world.
        restored
            .import_block(annex[0], annex[1] + 1, annex[2], 0)
            .unwrap();
        assert_eq!(
            restored.village_doors_with_bounded_annex(chained[0], chained[2]),
            None
        );
        assert_eq!(
            restored.village_doors_with_bounded_annex(annex[0], annex[2]),
            None
        );
        assert_eq!(restored.village_doors_with_bounded_annex(i32::MIN, 0), None);
        assert_eq!(
            World::expanded(seed, crate::dimensions::Dimension::Nether)
                .village_doors_with_bounded_annex(cx, cz),
            None
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn village_annex_across_chunk_boundary_expires_and_recovers_after_restart() {
        let seed = 42;
        for negative in [true, false] {
            let mut world = World::expanded(seed, crate::dimensions::Dimension::Overworld);
            let (cx, _, cz) = (-8..=8)
                .flat_map(|gx| (-8..=8).map(move |gz| (gx * 192 + 48, gz * 192 + 48)))
                .filter(|&(x, z)| (x < 0 && z < 0) == negative)
                .find_map(|(x, z)| crate::worldgen::village_center(seed, x, z))
                .expect("seed 42 has villages in both signed quadrants");
            let anchor = world.live_village_house_doors(cx, cz).unwrap()[1].unwrap();
            // The bridge is in the core footprint, but the next door is in
            // the adjacent chunk and outside the generated village footprint.
            let bridge = [anchor[0] + 14, anchor[1], anchor[2]];
            let remote = [anchor[0] + 30, anchor[1], anchor[2]];
            assert_eq!(bridge[0].rem_euclid(16), 15);
            assert_eq!(remote[0].rem_euclid(16), 15);
            assert_eq!(remote[0].div_euclid(16), bridge[0].div_euclid(16) + 1);

            for door in [bridge, remote] {
                world
                    .import_block(door[0], door[1] - 1, door[2], 1 << 4)
                    .unwrap();
                world
                    .import_block(door[0], door[1], door[2], 64 << 4)
                    .unwrap();
                world
                    .import_block(door[0], door[1] + 1, door[2], 64 << 4 | 8)
                    .unwrap();
            }
            let active = world
                .village_doors_with_bounded_annex(remote[0], remote[2])
                .expect("annex should cross the chunk boundary");
            assert!(active.contains(&bridge));
            assert!(active.contains(&remote));

            // The remote door is intact, but losing its only supporting
            // bridge must immediately disconnect it from the generated village.
            world
                .import_block(bridge[0], bridge[1] - 1, bridge[2], 9 << 4)
                .unwrap();
            assert_eq!(
                world.village_doors_with_bounded_annex(remote[0], remote[2]),
                None
            );
            world
                .import_block(bridge[0], bridge[1] - 1, bridge[2], 1 << 4)
                .unwrap();
            assert!(world
                .village_doors_with_bounded_annex(remote[0], remote[2])
                .unwrap()
                .contains(&remote));

            let path = std::env::temp_dir().join(format!(
                "ir1710-annex-chunk-{}-{}.irw",
                std::process::id(),
                if negative { "negative" } else { "positive" }
            ));
            let _ = fs::remove_file(&path);
            world.save(&path).unwrap();
            let mut restored = World::load(&path).unwrap();
            assert!(restored
                .village_doors_with_bounded_annex(remote[0], remote[2])
                .unwrap()
                .contains(&remote));
            restored
                .import_block(remote[0], remote[1] + 1, remote[2], 0)
                .unwrap();
            assert_eq!(
                restored.village_doors_with_bounded_annex(remote[0], remote[2]),
                None
            );
            restored
                .import_block(remote[0], remote[1] + 1, remote[2], 64 << 4 | 8)
                .unwrap();
            assert!(restored
                .village_doors_with_bounded_annex(remote[0], remote[2])
                .unwrap()
                .contains(&remote));
            fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn village_annex_prioritizes_connected_door_after_many_distant_edits() {
        let seed = 42;
        let mut world = World::expanded(seed, crate::dimensions::Dimension::Overworld);
        let (cx, _, cz) = (-8..=8)
            .flat_map(|gx| (-8..=8).map(move |gz| (gx * 192 + 48, gz * 192 + 48)))
            .find_map(|(x, z)| crate::worldgen::village_center(seed, x, z))
            .expect("seed 42 has a generated village");
        let anchor = world.live_village_house_doors(cx, cz).unwrap()[1].unwrap();
        let annex = [anchor[0] + 15, anchor[1], anchor[2]];

        // These 512 intact but vertically disconnected doors sort before
        // the annex in the edit map. They used to exhaust its candidate cap.
        for x in -47..=-32 {
            for z in -42..=-27 {
                for y in [180, 200] {
                    world.import_block(cx + x, y - 1, cz + z, 1 << 4).unwrap();
                    world.import_block(cx + x, y, cz + z, 64 << 4).unwrap();
                    world
                        .import_block(cx + x, y + 1, cz + z, 64 << 4 | 8)
                        .unwrap();
                }
            }
        }
        world
            .import_block(annex[0], annex[1] - 1, annex[2], 1 << 4)
            .unwrap();
        world
            .import_block(annex[0], annex[1], annex[2], 64 << 4 | 2)
            .unwrap();
        world
            .import_block(annex[0], annex[1] + 1, annex[2], 64 << 4 | 8)
            .unwrap();
        let doors = world
            .village_doors_with_bounded_annex(annex[0], annex[2])
            .expect("connected annex remains reachable despite distant edits");
        assert!(doors.contains(&annex));
        assert!(!doors.contains(&[cx - 47, 180, cz - 42]));
    }

    #[test]
    fn village_annex_prioritizes_reachable_bridge_over_nearby_upper_floor_doors() {
        let seed = 42;
        let mut world = World::expanded(seed, crate::dimensions::Dimension::Overworld);
        let (cx, _, cz) = (-8..=8)
            .flat_map(|gx| (-8..=8).map(move |gz| (gx * 192 + 48, gz * 192 + 48)))
            .find_map(|(x, z)| crate::worldgen::village_center(seed, x, z))
            .expect("seed 42 has a generated village");
        // A player-built core door can bridge into the bounded annex.
        let core = [cx + 30, 200, cz];
        let bridge = [cx + 46, 200, cz];
        for door in [core, bridge] {
            world
                .import_block(door[0], door[1] - 1, door[2], 1 << 4)
                .unwrap();
            world
                .import_block(door[0], door[1], door[2], 64 << 4)
                .unwrap();
            world
                .import_block(door[0], door[1] + 1, door[2], 64 << 4 | 8)
                .unwrap();
        }
        // More than 512 doors are closer in 3D to the core than the
        // bridge, but every one is at least five blocks higher.
        // Their foundations and upper halves are all intact.
        let mut distractors = 0;
        'fill: for y in [205, 208] {
            for dx in 32..=45 {
                for dz in -15..=15 {
                    let x_distance = i64::from(dx - 30);
                    let z_distance = i64::from(dz);
                    let y_distance = i64::from(y - 200);
                    if x_distance * x_distance + y_distance * y_distance + z_distance * z_distance
                        >= 16 * 16
                    {
                        continue;
                    }
                    let door = [cx + dx, y, cz + dz];
                    world
                        .import_block(door[0], door[1] - 1, door[2], 1 << 4)
                        .unwrap();
                    world
                        .import_block(door[0], door[1], door[2], 64 << 4)
                        .unwrap();
                    world
                        .import_block(door[0], door[1] + 1, door[2], 64 << 4 | 8)
                        .unwrap();
                    distractors += 1;
                    if distractors == 520 {
                        break 'fill;
                    }
                }
            }
        }
        assert_eq!(distractors, 520);
        let doors = world
            .village_doors_with_bounded_annex(bridge[0], bridge[2])
            .expect("a reachable bridge must survive the candidate budget");
        assert!(doors.contains(&core));
        assert!(doors.contains(&bridge));
        assert!(!doors.contains(&[cx + 32, 205, cz]));
    }

    #[test]
    fn player_built_village_doors_expire_when_support_is_removed() {
        let seed = 42;
        let mut world = World::expanded(seed, crate::dimensions::Dimension::Overworld);
        let (cx, base, cz) = (-8..=8)
            .flat_map(|gx| (-8..=8).map(move |gz| (gx * 192 + 48, gz * 192 + 48)))
            .find_map(|(x, z)| crate::worldgen::village_center(seed, x, z))
            .expect("seed 42 has a generated village");
        let core = [cx, base + 1, cz + 8];
        let anchor = world.live_village_house_doors(cx, cz).unwrap()[1].unwrap();
        let annex = [anchor[0] + 15, anchor[1], anchor[2]];

        for door in [core, annex] {
            world
                .import_block(door[0], door[1] - 1, door[2], 1 << 4)
                .unwrap();
            world
                .import_block(door[0], door[1], door[2], 64 << 4)
                .unwrap();
            world
                .import_block(door[0], door[1] + 1, door[2], 64 << 4 | 8)
                .unwrap();
        }
        assert!(world
            .village_doors_including_player_edits(cx, cz)
            .unwrap()
            .contains(&core));
        assert!(world
            .village_doors_with_bounded_annex(annex[0], annex[2])
            .unwrap()
            .contains(&annex));

        // A door whose lower half is still present must nevertheless expire
        // immediately when its supporting block is no longer solid.
        world
            .import_block(core[0], core[1] - 1, core[2], 9 << 4)
            .unwrap();
        assert!(!world
            .village_doors_including_player_edits(cx, cz)
            .unwrap()
            .contains(&core));
        world
            .import_block(annex[0], annex[1] - 1, annex[2], 50 << 4)
            .unwrap();
        assert_eq!(
            world.village_doors_with_bounded_annex(annex[0], annex[2]),
            None
        );

        let path = std::env::temp_dir().join(format!(
            "ir1710-village-door-support-{}.irw",
            std::process::id()
        ));
        let _ = fs::remove_file(&path);
        world.save(&path).unwrap();
        let mut restored = World::load(&path).unwrap();
        assert!(!restored
            .village_doors_including_player_edits(cx, cz)
            .unwrap()
            .contains(&core));
        assert_eq!(
            restored.village_doors_with_bounded_annex(annex[0], annex[2]),
            None
        );
        for door in [core, annex] {
            restored
                .import_block(door[0], door[1] - 1, door[2], 1 << 4)
                .unwrap();
        }
        assert!(restored
            .village_doors_including_player_edits(cx, cz)
            .unwrap()
            .contains(&core));
        assert!(restored
            .village_doors_with_bounded_annex(annex[0], annex[2])
            .unwrap()
            .contains(&annex));
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn independent_player_village_requires_roof_asymmetry_and_survives_restart() {
        let mut world = World::expanded(42, crate::dimensions::Dimension::Overworld);
        let door = [-1000, 200, -1000];
        let support = 1 << 4;
        world
            .import_block(door[0], door[1] - 1, door[2], support)
            .unwrap();
        world
            .import_block(door[0], door[1], door[2], 64 << 4)
            .unwrap();
        world
            .import_block(door[0], door[1] + 1, door[2], 64 << 4 | 8)
            .unwrap();
        let doors = |world: &World| world.independent_player_village_doors_near(door[0], door[2]);
        assert!(
            doors(&world).is_empty(),
            "a bare outdoor door is not a village"
        );
        world
            .import_block(door[0], door[1] + 3, door[2] + 1, support)
            .unwrap();
        assert_eq!(doors(&world), vec![door]);
        // A door must stop qualifying as a house as soon as its support
        // disappears or becomes a non-solid block. Restoring stone makes
        // the same live door eligible again without rebuilding its halves.
        for unsupported in [0, 9 << 4, 50 << 4] {
            world
                .import_block(door[0], door[1] - 1, door[2], unsupported)
                .unwrap();
            assert!(
                doors(&world).is_empty(),
                "unsupported block {unsupported} must not anchor a village door"
            );
        }
        world
            .import_block(door[0], door[1] - 1, door[2], support)
            .unwrap();
        assert_eq!(doors(&world), vec![door]);
        world
            .import_block(door[0], door[1] + 3, door[2] - 1, support)
            .unwrap();
        assert!(doors(&world).is_empty(), "symmetric roofs are not a house");
        world
            .import_block(door[0], door[1] + 3, door[2] - 1, 0)
            .unwrap();
        assert_eq!(doors(&world), vec![door]);
        world
            .import_block(door[0], door[1] + 1, door[2], 0)
            .unwrap();
        assert!(
            doors(&world).is_empty(),
            "a broken upper half invalidates the door"
        );
        world
            .import_block(door[0], door[1] + 1, door[2], 64 << 4 | 8)
            .unwrap();
        assert_eq!(doors(&world), vec![door]);
        assert!(world
            .independent_player_village_doors_near(door[0] + 100, door[2])
            .is_empty());
        let path = std::env::temp_dir().join(format!(
            "ir1710-independent-village-{}.irw",
            std::process::id()
        ));
        let _ = fs::remove_file(&path);
        world.save(&path).unwrap();
        let restored = World::load(&path).unwrap();
        assert_eq!(
            restored.independent_player_village_doors_near(door[0], door[2]),
            vec![door]
        );
        assert!(World::expanded(42, crate::dimensions::Dimension::Nether)
            .independent_player_village_doors_near(door[0], door[2])
            .is_empty());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn independent_player_village_recognizes_roof_at_world_ceiling() {
        let mut world = World::expanded(42, crate::dimensions::Dimension::Overworld);
        // A wooden door can have its lower half at y=253, upper half at
        // y=254, and an asymmetric roof at the last valid block height.
        let door = [-1000, 253, -1000];
        let stone = 1 << 4;
        for (x, y, z, block) in [
            (door[0], door[1] - 1, door[2], stone),
            (door[0], door[1], door[2], 64 << 4),
            (door[0], door[1] + 1, door[2], 64 << 4 | 8),
            (door[0], 255, door[2] + 1, stone),
        ] {
            world.import_block(x, y, z, block).unwrap();
        }
        let at_door = |world: &World| {
            world.independent_player_village_doors_near_at(door[0], door[1], door[2])
        };
        assert_eq!(at_door(&world), vec![door]);
        assert_eq!(
            world.independent_player_village_doors_near(door[0], door[2]),
            vec![door]
        );
        assert!(world
            .independent_player_village_doors_near_at(door[0], 248, door[2])
            .is_empty());

        // Roof removal must invalidate the house immediately; restoring the
        // same block must work without rebuilding the door or its support.
        world.import_block(door[0], 255, door[2] + 1, 0).unwrap();
        assert!(at_door(&world).is_empty());
        world
            .import_block(door[0], 255, door[2] + 1, stone)
            .unwrap();
        assert_eq!(at_door(&world), vec![door]);

        let path = std::env::temp_dir().join(format!(
            "ir1710-village-ceiling-door-{}.irw",
            std::process::id()
        ));
        let _ = fs::remove_file(&path);
        world.save(&path).unwrap();
        let restored = World::load(&path).unwrap();
        assert_eq!(at_door(&restored), vec![door]);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn independent_player_village_prioritizes_nearby_doors_over_edit_order() {
        fn add_roofed_door(world: &mut World, x: i32, z: i32) {
            let y = 200;
            world.import_block(x, y - 1, z, 1 << 4).unwrap();
            world.import_block(x, y, z, 64 << 4).unwrap();
            world.import_block(x, y + 1, z, 64 << 4 | 8).unwrap();
            world.import_block(x, y + 3, z + 1, 1 << 4).unwrap();
        }

        let mut world = World::expanded(42, crate::dimensions::Dimension::Overworld);
        // All 32 distant doors precede x=0 in the edit map. The former
        // first-32 strategy never returned the much closer door at (0, 0).
        for x in -25..=-18 {
            for z in [-12, -4, 4, 12] {
                add_roofed_door(&mut world, x, z);
            }
        }
        add_roofed_door(&mut world, 0, 0);
        let doors = world.independent_player_village_doors_near(0, 0);
        assert_eq!(doors.len(), 32);
        assert_eq!(doors[0], [0, 200, 0]);
        assert!(doors.contains(&[0, 200, 0]));
        assert_eq!(
            world.independent_player_village_doors_near(100, 100),
            Vec::<[i32; 3]>::new()
        );
    }

    #[test]
    fn independent_player_village_does_not_target_different_floors() {
        fn add_roofed_door(world: &mut World, x: i32, y: i32, z: i32) {
            world.import_block(x, y - 1, z, 1 << 4).unwrap();
            world.import_block(x, y, z, 64 << 4).unwrap();
            world.import_block(x, y + 1, z, 64 << 4 | 8).unwrap();
            world.import_block(x, y + 3, z + 1, 1 << 4).unwrap();
        }

        let mut world = World::expanded(42, crate::dimensions::Dimension::Overworld);
        add_roofed_door(&mut world, 0, 200, 0);
        add_roofed_door(&mut world, 2, 220, 0);
        assert_eq!(
            world.independent_player_village_doors_near_at(0, 200, 0),
            vec![[0, 200, 0]]
        );
        assert_eq!(
            world.independent_player_village_doors_near_at(0, 220, 0),
            vec![[2, 220, 0]]
        );
        assert!(world
            .independent_player_village_doors_near_at(0, 190, 0)
            .is_empty());
        assert!(world
            .independent_player_village_doors_near_at(0, -1, 0)
            .is_empty());
        // Preserve the old horizontal-only API for existing consumers.
        assert_eq!(world.independent_player_village_doors_near(0, 0).len(), 2);
    }

    #[test]
    fn independent_village_world_border_is_not_a_roof() {
        let mut world = World::expanded(42, crate::dimensions::Dimension::Overworld);
        let y = 200;
        let z = 0;
        // A door facing the artificial X world edge must not acquire a
        // fake roof merely because its five-block sample leaves the map.
        // A real roof on the interior side must still qualify as a house.
        for (x, inside) in [(WORLD_LIMIT - 2, -1), (-WORLD_LIMIT + 1, 1)] {
            world.import_block(x, y - 1, z, 1 << 4).unwrap();
            world.import_block(x, y, z, 64 << 4 | 1).unwrap();
            world.import_block(x, y + 1, z, 64 << 4 | 8).unwrap();
            assert!(
                world
                    .independent_player_village_doors_near_at(x, y, z)
                    .is_empty(),
                "world border must not count as a roof at x={x}"
            );
            world.import_block(x + inside, y + 3, z, 1 << 4).unwrap();
            assert_eq!(
                world.independent_player_village_doors_near_at(x, y, z),
                vec![[x, y, z]],
                "an interior roof should qualify the door at x={x}"
            );
        }
    }

    #[test]
    fn generated_spawner_lookup_tracks_removal_and_placement() {
        let seed = 42;
        let mut overworld = World::expanded(seed, crate::dimensions::Dimension::Overworld);
        let (x, y, z) = crate::worldgen::dungeon_spawner_in_cell(seed, 0, 0);
        let player = crate::player::PlayerPosition {
            x: f64::from(x) + 0.5,
            y: f64::from(y) + 1.0,
            z: f64::from(z) + 0.5,
        };
        assert!(overworld.nearby_spawners(&[player]).contains(&(x, y, z)));
        overworld.import_block(x, y, z, 0).unwrap();
        assert!(!overworld.nearby_spawners(&[player]).contains(&(x, y, z)));
        overworld.import_block(x, y, z, 52 << 4).unwrap();
        assert!(overworld.nearby_spawners(&[player]).contains(&(x, y, z)));
        let nether = World::expanded(seed, crate::dimensions::Dimension::Nether);
        assert!(!nether.nearby_spawners(&[player]).contains(&(x, y, z)));
    }

    #[test]
    fn flower_support_break_detaches_original_variant_after_commit() {
        let path = std::env::temp_dir().join(format!("ir1710-flower-{}.irw", std::process::id()));
        let _ = fs::remove_file(&path);
        let mut world = World::new();
        let flower = (38 << 4) | 5;
        assert!(world.can_support(1, 64, 1, flower));
        world.update_and_save(&path, 1, 64, 1, flower).unwrap();
        world.update_and_save(&path, 1, 63, 1, 0).unwrap();
        assert!(world.block_tick(&path, 64).unwrap().contains(&(1, 64, 1)));
        assert_eq!(world.get(1, 64, 1), 0);
        assert!(world
            .drain_drops()
            .iter()
            .any(|drop| drop.stack.id == 38 && drop.stack.damage == 5));
        assert_eq!(World::load(&path).unwrap().get(1, 64, 1), 0);
        assert!(!world.can_support(1, 64, 1, 31 << 4));
        assert!(!world.can_support(1, 64, 1, 32 << 4));
        world.import_block(1, 63, 1, 12 << 4).unwrap();
        assert!(world.can_support(1, 64, 1, 32 << 4));
        fs::remove_file(path).unwrap();
    }
    #[test]
    fn powered_detector_activator_and_plain_rails_drop_when_floor_removed() {
        let root = std::env::temp_dir().join(format!("ir1710-rail-support-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        for id in [27_u16, 28, 66, 157] {
            let path = root.join(format!("{id}.irw"));
            let mut world = World::new();
            let rail = id << 4 | if id == 66 { 1 } else { 8 };
            world.update_and_save(&path, 0, 64, 0, rail).unwrap();
            assert!(world.can_support(0, 64, 0, rail));
            world.update_and_save(&path, 0, 63, 0, 0).unwrap();
            assert!(!world.can_support(0, 64, 0, rail));
            // Reconstruct support queues from saved edits after a server restart.
            let mut recovered = World::load(&path).unwrap();
            assert_eq!(recovered.get(0, 64, 0), rail);
            assert!(recovered
                .block_tick(&path, 64)
                .unwrap()
                .contains(&(0, 64, 0)));
            assert_eq!(recovered.get(0, 64, 0), 0);
            let items = recovered.drain_drops();
            assert_eq!(items.len(), 1, "rail {id} must drop once");
            assert_eq!(items[0].stack.id, id as i16);
            assert_eq!(items[0].stack.count, 1);
            assert_eq!(World::load(&path).unwrap().get(0, 64, 0), 0);
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ladder_detaches_when_backing_wall_breaks_but_not_other_neighbor() {
        let path =
            std::env::temp_dir().join(format!("ir1710-ladder-support-{}.irw", std::process::id()));
        let _ = fs::remove_file(&path);
        let mut world = World::new();
        // Legacy metadata 2 attaches to a block at Z+1.
        world.update_and_save(&path, 0, 64, 1, 1 << 4).unwrap();
        world.update_and_save(&path, 0, 64, 0, 65 << 4 | 2).unwrap();
        assert!(world.can_support(0, 64, 0, 65 << 4 | 2));
        world.update_and_save(&path, 1, 64, 0, 1 << 4).unwrap();
        world.update_and_save(&path, 1, 64, 0, 0).unwrap();
        world.block_tick(&path, 64).unwrap();
        assert_eq!(world.get(0, 64, 0) >> 4, 65);
        world.update_and_save(&path, 0, 64, 1, 0).unwrap();
        assert!(!world.can_support(0, 64, 0, 65 << 4 | 2));
        assert!(world.block_tick(&path, 64).unwrap().contains(&(0, 64, 0)));
        let fallen = world.drain_drops();
        assert_eq!(fallen.len(), 1);
        assert_eq!(fallen[0].stack.id, 65);
        assert_eq!(World::load(&path).unwrap().get(0, 64, 0), 0);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn carpet_drops_when_floor_breaks_and_survives_an_unrelated_edit() {
        let path =
            std::env::temp_dir().join(format!("ir1710-carpet-support-{}.irw", std::process::id()));
        let _ = fs::remove_file(&path);
        let mut world = World::new();
        // 1.7.10 carpet supports a non-solid block as long as it is non-air.
        let mut supported_by_torch = World::new();
        supported_by_torch.import_block(3, 64, 4, 50 << 4).unwrap();
        assert!(supported_by_torch.can_support(3, 65, 4, 171 << 4));
        assert!(!supported_by_torch.can_support(3, 66, 4, 171 << 4));
        let carpet = (171 << 4) | 11;
        world.update_and_save(&path, 3, 64, 3, carpet).unwrap();
        assert!(world.can_support(3, 64, 3, carpet));
        world.update_and_save(&path, 4, 64, 3, 1 << 4).unwrap();
        world.block_tick(&path, 64).unwrap();
        assert_eq!(world.get(3, 64, 3), carpet);
        world.update_and_save(&path, 3, 63, 3, 0).unwrap();
        assert!(world.block_tick(&path, 64).unwrap().contains(&(3, 64, 3)));
        let fallen = world.drain_drops();
        assert_eq!(fallen.len(), 1);
        assert_eq!(fallen[0].stack.id, 171);
        assert_eq!(fallen[0].stack.damage, 11);
        assert_eq!(World::load(&path).unwrap().get(3, 64, 3), 0);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn world_tick_commits_different_attachment_drops_with_world_in_one_journal() {
        use crate::ground_items::GroundItems;
        let root = std::env::temp_dir().join(format!(
            "ir1710-atomic-world-drops-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        ));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("world.irw");
        let drops_path = GroundItems::location(&path);
        let mut world = World::new();
        for (x, block) in [
            (1, 50 << 4 | 5),  // floor torch
            (2, 27 << 4 | 8),  // powered rail
            (3, 38 << 4 | 5),  // colored flower
            (4, 171 << 4 | 3), // colored carpet
        ] {
            world.update_and_save(&path, x, 64, 1, block).unwrap();
            world.update_and_save(&path, x, 63, 1, 0).unwrap();
        }
        let mut ground = GroundItems::default();
        let (changed, spawned) = world
            .block_tick_with_ground(&path, 64, &mut ground, &drops_path)
            .unwrap();
        assert_eq!(changed.len(), 4);
        assert_eq!(spawned.len(), 4);
        assert!(
            world.drain_drops().is_empty(),
            "server must not emit duplicate drops"
        );
        let saved = World::load(&path).unwrap();
        for x in 1..=4 {
            assert_eq!(saved.get(x, 64, 1), 0, "attachment must be cleared in IRW");
        }
        let reloaded = GroundItems::load(&drops_path).unwrap();
        let items = reloaded.items().map(|item| item.stack).collect::<Vec<_>>();
        assert_eq!(items.len(), 4);
        assert!(items.iter().any(|stack| stack.id == 50));
        assert!(items.iter().any(|stack| stack.id == 27));
        assert!(items
            .iter()
            .any(|stack| stack.id == 38 && stack.damage == 5));
        assert!(items
            .iter()
            .any(|stack| stack.id == 171 && stack.damage == 3));
        for (x, id) in [(1, 50), (2, 27), (3, 38), (4, 171)] {
            let dropped = spawned.iter().find(|item| item.stack.id == id).unwrap();
            assert_eq!(dropped.position, [(x * 32) + 16, (64 * 32) + 16, 32 + 16]);
        }
        assert!(!path.with_extension("pending-txn.json").exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn full_ground_pool_defers_attachment_until_capacity_returns() {
        use crate::ground_items::GroundItems;
        use crate::inventory::Stack;
        let root = std::env::temp_dir().join(format!(
            "ir1710-deferred-world-drops-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        ));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("world.irw");
        let drops_path = GroundItems::location(&path);
        let item = Stack {
            id: 4,
            count: 1,
            damage: 0,
            nbt: None,
        };
        // Ground item pool has 512 slots in this server.
        let filled = vec![(item, (0, 64, 0)); 512];
        let (mut ground, _) = GroundItems::default()
            .stage_put_at_positions(&filled, crate::ground_items::DropSource::BlockBreak)
            .unwrap();
        assert!(!ground.has_capacity_for(1));
        let mut world = World::new();
        world
            .update_and_save(&path, 10, 64, 10, 50 << 4 | 5)
            .unwrap();
        world.update_and_save(&path, 10, 63, 10, 0).unwrap();
        let (changed, spawned) = world
            .block_tick_with_ground(&path, 64, &mut ground, &drops_path)
            .unwrap();
        assert!(spawned.is_empty());
        assert!(!changed.contains(&(10, 64, 10)));
        assert_eq!(World::load(&path).unwrap().get(10, 64, 10) >> 4, 50);
        let id = ground.items().next().unwrap().id;
        let (with_room, _) = ground.stage_take(id).unwrap().unwrap();
        ground = with_room;
        let (changed, spawned) = world
            .block_tick_with_ground(&path, 64, &mut ground, &drops_path)
            .unwrap();
        assert!(changed.contains(&(10, 64, 10)));
        assert_eq!(spawned.len(), 1);
        assert_eq!(spawned[0].stack.id, 50);
        assert_eq!(World::load(&path).unwrap().get(10, 64, 10), 0);
        assert_eq!(GroundItems::load(&drops_path).unwrap().items().count(), 512);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn duplicate_journal_target_rejects_auto_drop_without_removing_block() {
        use crate::ground_items::GroundItems;
        let root = std::env::temp_dir().join(format!(
            "ir1710-failed-world-drops-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        ));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("world.irw");
        let drops_path = GroundItems::location(&path);
        let mut world = World::new();
        world
            .update_and_save(&path, 12, 64, 12, 50 << 4 | 5)
            .unwrap();
        world.update_and_save(&path, 12, 63, 12, 0).unwrap();
        let before = fs::read(&path).unwrap();
        let mut pool = GroundItems::default();
        // An identical world/ground path is rejected before writing the redo
        // record, exercising the rollback branch deterministically.
        assert!(world
            .block_tick_with_ground(&path, 64, &mut pool, &path)
            .is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(world.get(12, 64, 12) >> 4, 50);
        assert_eq!(pool.items().count(), 0);
        assert!(!path.with_extension("pending-txn.json").exists());
        let (_, spawned) = world
            .block_tick_with_ground(&path, 64, &mut pool, &drops_path)
            .unwrap();
        assert_eq!(spawned.len(), 1);
        assert_eq!(GroundItems::load(&drops_path).unwrap().items().count(), 1);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn support_loss_journals_sign_text_and_potted_flower_with_all_drops() {
        use crate::decorations::Decorations;
        use crate::ground_items::GroundItems;
        use crate::inventory::Stack;
        let root = std::env::temp_dir().join(format!(
            "ir1710-sign-pot-tick-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        ));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("world.irw");
        let decoration_path = Decorations::location(&path);
        let ground_path = GroundItems::location(&path);
        let sign = (0, 64, 0);
        let pot = (2, 64, 0);
        let flower = Stack {
            id: 38,
            count: 1,
            damage: 2,
            nbt: None,
        };
        let mut w = World::new();
        w.update_and_save(&path, sign.0, sign.1, sign.2, 63 << 4)
            .unwrap();
        w.update_and_save(&path, pot.0, pot.1, pot.2, 140 << 4)
            .unwrap();
        let mut stored = Decorations::default();
        stored
            .set_sign(
                &decoration_path,
                sign,
                [
                    "Saved text".into(),
                    String::new(),
                    String::new(),
                    String::new(),
                ],
            )
            .unwrap();
        stored = stored.stage_pot(pot, Some(flower)).unwrap();
        fs::write(&decoration_path, stored.encoded().unwrap()).unwrap();
        stored.verify_world_references(&w).unwrap();

        // Break both supports, then atomically save the detached blocks,
        // their contained items, and the now-empty tile-entity sidecar.
        w.update_and_save(&path, sign.0, sign.1 - 1, sign.2, 0)
            .unwrap();
        w.update_and_save(&path, pot.0, pot.1 - 1, pot.2, 0)
            .unwrap();
        let mut ground = GroundItems::default();
        let (changed, spawned) = w
            .block_tick_with_ground_and_decorations(
                &path,
                64,
                &mut ground,
                &ground_path,
                &mut stored,
                &decoration_path,
            )
            .unwrap();
        assert!(changed.contains(&sign));
        assert!(changed.contains(&pot));
        assert_eq!(spawned.len(), 3);
        assert_eq!(
            spawned.iter().filter(|item| item.stack.id == 323).count(),
            1
        );
        assert_eq!(
            spawned.iter().filter(|item| item.stack.id == 390).count(),
            1
        );
        assert!(spawned.iter().any(|item| item.stack == flower));
        assert!(w.drain_drops().is_empty());
        let restarted_world = World::load(&path).unwrap();
        assert_eq!(restarted_world.get(sign.0, sign.1, sign.2), 0);
        assert_eq!(restarted_world.get(pot.0, pot.1, pot.2), 0);
        let restarted_decorations = Decorations::load(&decoration_path).unwrap();
        restarted_decorations
            .verify_world_references(&restarted_world)
            .unwrap();
        assert_eq!(restarted_decorations.pot(pot), None);
        assert!(restarted_decorations
            .sign_packets_in(&[(0, 0)].into_iter().collect())
            .unwrap()
            .is_empty());
        assert_eq!(GroundItems::load(&ground_path).unwrap().items().count(), 3);
        assert!(!path.with_extension("pending-txn.json").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn full_ground_pool_defers_potted_flower_and_preserves_sidecar() {
        use crate::decorations::Decorations;
        use crate::ground_items::GroundItems;
        use crate::inventory::Stack;
        let root = std::env::temp_dir().join(format!(
            "ir1710-pot-capacity-tick-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        ));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("world.irw");
        let decoration_path = Decorations::location(&path);
        let ground_path = GroundItems::location(&path);
        let pos = (4, 64, 4);
        let flower = Stack {
            id: 37,
            count: 1,
            damage: 0,
            nbt: None,
        };
        let mut w = World::new();
        w.update_and_save(&path, pos.0, pos.1, pos.2, 140 << 4)
            .unwrap();
        w.update_and_save(&path, pos.0, pos.1 - 1, pos.2, 0)
            .unwrap();
        let mut stored = Decorations::default().stage_pot(pos, Some(flower)).unwrap();
        fs::write(&decoration_path, stored.encoded().unwrap()).unwrap();

        let filler = Stack {
            id: 4,
            count: 1,
            damage: 0,
            nbt: None,
        };
        let (mut ground, _) = GroundItems::default()
            .stage_put_at_positions(
                &vec![(filler, (0, 64, 0)); 511],
                crate::ground_items::DropSource::BlockBreak,
            )
            .unwrap();
        let (changed, spawned) = w
            .block_tick_with_ground_and_decorations(
                &path,
                64,
                &mut ground,
                &ground_path,
                &mut stored,
                &decoration_path,
            )
            .unwrap();
        assert!(!changed.contains(&pos));
        assert!(spawned.is_empty());
        assert_eq!(w.get(pos.0, pos.1, pos.2) >> 4, 140);
        assert_eq!(stored.pot(pos), Some(flower));
        assert_eq!(
            World::load(&path).unwrap().get(pos.0, pos.1, pos.2) >> 4,
            140
        );
        assert_eq!(
            Decorations::load(&decoration_path).unwrap().pot(pos),
            Some(flower)
        );

        let removed_id = ground.items().next().unwrap().id;
        let (with_room, _) = ground.stage_take(removed_id).unwrap().unwrap();
        ground = with_room;
        let (changed, spawned) = w
            .block_tick_with_ground_and_decorations(
                &path,
                64,
                &mut ground,
                &ground_path,
                &mut stored,
                &decoration_path,
            )
            .unwrap();
        assert!(changed.contains(&pos));
        assert_eq!(spawned.len(), 2);
        assert!(spawned.iter().any(|item| item.stack.id == 390));
        assert!(spawned.iter().any(|item| item.stack == flower));
        let restarted_world = World::load(&path).unwrap();
        Decorations::load(&decoration_path)
            .unwrap()
            .verify_world_references(&restarted_world)
            .unwrap();
        assert_eq!(
            GroundItems::load(&ground_path).unwrap().items().count(),
            512
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn lever_drops_after_its_backing_block_is_removed_on_every_mount() {
        let root = std::env::temp_dir().join(format!(
            "ir1710-lever-mount-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        for (metadata, support) in [
            (0u16, (0, 65, 0)),
            (7, (0, 65, 0)),
            (1, (-1, 64, 0)),
            (2, (1, 64, 0)),
            (3, (0, 64, -1)),
            (4, (0, 64, 1)),
            (5, (0, 63, 0)),
            (6, (0, 63, 0)),
        ] {
            let path = root.join(format!("lever-{metadata}.irw"));
            let mut world = World::new();
            world
                .update_and_save(&path, support.0, support.1, support.2, 1 << 4)
                .unwrap();
            let lever = (69 << 4) | metadata | 8;
            assert!(world.can_support(0, 64, 0, lever));
            world.update_and_save(&path, 0, 64, 0, lever).unwrap();
            world.block_tick(&path, 64).unwrap();
            assert_eq!(world.get(0, 64, 0), lever);
            world
                .update_and_save(&path, support.0, support.1, support.2, 0)
                .unwrap();
            assert!(
                world.block_tick(&path, 64).unwrap().contains(&(0, 64, 0)),
                "mount metadata {metadata} did not detach"
            );
            assert_eq!(world.get(0, 64, 0), 0);
            let items = world.drain_drops();
            assert_eq!(items.iter().filter(|drop| drop.stack.id == 69).count(), 1);
            assert_eq!(World::load(&path).unwrap().get(0, 64, 0), 0);
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn lit_and_unlit_redstone_torches_drop_once_when_attachment_is_destroyed() {
        let root = std::env::temp_dir().join(format!(
            "ir1710-redstone-torch-support-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        for block_id in [75u16, 76] {
            for (metadata, support) in [
                (1u16, (-1, 64, 0)),
                (2, (1, 64, 0)),
                (3, (0, 64, -1)),
                (4, (0, 64, 1)),
                (5, (0, 63, 0)),
            ] {
                let path = root.join(format!("{block_id}-{metadata}.irw"));
                let mut world = World::new();
                world
                    .update_and_save(&path, support.0, support.1, support.2, 1 << 4)
                    .unwrap();
                let torch = (block_id << 4) | metadata;
                assert!(world.can_support(0, 64, 0, torch));
                world.update_and_save(&path, 0, 64, 0, torch).unwrap();
                world
                    .update_and_save(&path, support.0, support.1, support.2, 0)
                    .unwrap();
                assert!(world.block_tick(&path, 64).unwrap().contains(&(0, 64, 0)));
                assert_eq!(world.get(0, 64, 0), 0);
                let drops = world.drain_drops();
                assert_eq!(
                    drops.iter().filter(|drop| drop.stack.id == 76).count(),
                    1,
                    "torch ID {block_id}, mount {metadata}"
                );
                world.block_tick(&path, 64).unwrap();
                assert!(world.drain_drops().is_empty(), "duplicate torch drop");
                assert_eq!(World::load(&path).unwrap().get(0, 64, 0), 0);
            }
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unsupported_torch_detaches_into_an_item_after_commit() {
        let path =
            std::env::temp_dir().join(format!("ir1710-attachment-{}.irw", std::process::id()));
        let _ = fs::remove_file(&path);
        let mut w = World::new();
        w.update_and_save(&path, 1, 64, 1, (50 << 4) | 5).unwrap();
        w.update_and_save(&path, 1, 63, 1, 0).unwrap();
        let changed = w.block_tick(&path, 64).unwrap();
        assert!(changed.contains(&(1, 64, 1)));
        assert_eq!(w.get(1, 64, 1), 0);
        assert!(w.drain_drops().iter().any(|drop| drop.stack.id == 50));
        let restored = World::load(&path).unwrap();
        assert_eq!(restored.get(1, 64, 1), 0);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn light_refreshes_are_bounded_to_chunks_and_only_follow_committed_edits() {
        let path =
            std::env::temp_dir().join(format!("ir1710-light-dirty-{}.irw", std::process::id()));
        let _ = fs::remove_file(&path);
        let mut w = World::new();
        w.update_and_save(&path, 15, 64, 15, 50 << 4).unwrap();
        let first = w.drain_light_chunks(1);
        assert_eq!(first, vec![(0, 0)]);
        let remaining = w.drain_light_chunks(32);
        assert!(remaining.contains(&(1, 1)));
        assert!(!remaining.contains(&(2, 2)));
        assert!(w.drain_light_chunks(1).is_empty());
        // Metadata-only updates cannot change the light field.
        w.update_and_save(&path, 15, 64, 15, (50 << 4) | 5).unwrap();
        assert!(w.drain_light_chunks(32).is_empty());
        // A failed save neither mutates the block nor queues a relight.
        let failure_path = path.join("invalid.irw");
        assert!(w.update_and_save(&failure_path, 15, 64, 15, 0).is_err());
        assert!(w.drain_light_chunks(32).is_empty());
        w.update_and_save(&path, 15, 64, 15, 0).unwrap();
        assert!(!w.drain_light_chunks(32).is_empty());
        let restored = World::load(&path).unwrap();
        assert_eq!(restored.get(15, 64, 15), 0);
        fs::remove_file(path).unwrap();
    }

    /// REG-193 / #829: a bounded queue must converge under simultaneous
    /// sand/gravel updates without duplicating blocks or losing settled state.
    /// This does not model an EntityFallingBlock packet or prove 20TPS at load.
    #[test]
    fn gravity_256_sand_gravel_columns_respect_budget_and_save_conservation() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "ir1710-reg193-gravity-{}-{nanos}",
            std::process::id()
        ));
        // Create-only test world: never delete a directory from an older run.
        fs::create_dir(&root).unwrap();
        let save = root.join("isolated.irw");
        let mut world = World::new();
        const SIDE: i32 = 16;
        const BUDGET: usize = 32;
        for dx in 0..SIDE {
            for dz in 0..SIDE {
                let id = if (dx + dz) % 2 == 0 { 12 << 4 } else { 13 << 4 };
                world.import_block(100 + dx, 68, 100 + dz, id).unwrap();
            }
        }
        assert_eq!(world.pending_gravity.len(), (SIDE * SIDE) as usize);
        world.save(&save).unwrap();
        let started = std::time::Instant::now();
        let mut processed = 0usize;
        let mut max_per_tick = 0usize;
        let mut max_tick_ms = 0u128;
        let mut iterations = 0usize;
        // Four downward moves for each column and at most one queue
        // dequeue per scheduled position. 64 ticks leaves ample headroom.
        for _ in 0..64 {
            iterations += 1;
            let tick_started = std::time::Instant::now();
            let moves = world.gravity_tick(&save, BUDGET).unwrap();
            max_tick_ms = max_tick_ms.max(tick_started.elapsed().as_millis());
            assert!(moves.len() <= BUDGET, "gravity budget exceeded");
            processed += moves.len();
            max_per_tick = max_per_tick.max(moves.len());
            if world.pending_gravity.is_empty() {
                break;
            }
        }
        assert!(
            world.pending_gravity.is_empty(),
            "gravity queue did not drain under the fixed tick budget"
        );
        assert_eq!(processed, (SIDE * SIDE * 4) as usize);
        assert!(max_per_tick <= BUDGET);
        let reloaded = World::load(&save).unwrap();
        for dx in 0..SIDE {
            for dz in 0..SIDE {
                let x = 100 + dx;
                let z = 100 + dz;
                let id = if (dx + dz) % 2 == 0 { 12 << 4 } else { 13 << 4 };
                assert_eq!(reloaded.get(x, 64, z), id);
                for y in 65..=68 {
                    assert_eq!(
                        reloaded.get(x, y, z),
                        0,
                        "duplicate or unfinished falling block at ({x},{y},{z})"
                    );
                }
            }
        }
        eprintln!(
            "REG-193 synthetic columns={} moves={processed} iterations={iterations} \
             max_per_tick={max_per_tick} budget={BUDGET} max_tick_ms={max_tick_ms} \
             elapsed_ms={}; real server TPS/Entity load NOT_RUN",
            SIDE * SIDE,
            started.elapsed().as_millis()
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sand_gravel_fall_one_cell_per_tick_and_restore_after_reload() {
        let path = std::env::temp_dir().join(format!(
            "ir1710-gravity-{}-{:?}.irw",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_file(&path);
        let mut world = World::new();
        world
            .update_and_save(&path, 2, 67, -2, (12 << 4) | 1)
            .unwrap();
        world.update_and_save(&path, 3, 66, -2, 13 << 4).unwrap();
        let first = world.gravity_tick(&path, 64).unwrap();
        assert_eq!(first.len(), 2);
        assert_eq!(world.get(2, 66, -2), (12 << 4) | 1);
        assert_eq!(world.get(3, 65, -2), 13 << 4);
        // In-flight queue state is reconstructed from durable sparse edits.
        let mut restored = World::load(&path).unwrap();
        assert_eq!(restored.gravity_tick(&path, 64).unwrap().len(), 2);
        for _ in 0..8 {
            restored.gravity_tick(&path, 64).unwrap();
        }
        assert_eq!(restored.get(2, 64, -2), (12 << 4) | 1);
        assert_eq!(restored.get(3, 64, -2), 13 << 4);
        assert!(restored.gravity_tick(&path, 64).unwrap().is_empty());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn breaking_support_wakes_gravity_and_saves_undo_on_failure() {
        let path =
            std::env::temp_dir().join(format!("ir1710-gravity-support-{}.irw", std::process::id()));
        let _ = fs::remove_file(&path);
        let mut world = World::new();
        world.update_and_save(&path, 0, 64, 0, 12 << 4).unwrap();
        assert!(world.gravity_tick(&path, 64).unwrap().is_empty());
        world.update_and_save(&path, 0, 63, 0, 0).unwrap();
        // A regular file cannot be used as the parent directory of a save.
        let blocked = path.join("world.irw");
        let err = world.gravity_tick(&blocked, 64);
        assert!(err.is_err());
        assert_eq!(world.get(0, 64, 0), 12 << 4);
        assert_eq!(world.get(0, 63, 0), 0);
        assert_eq!(world.gravity_tick(&path, 64).unwrap().len(), 1);
        assert_eq!(world.get(0, 63, 0), 12 << 4);
        assert_eq!(world.get(0, 64, 0), 0);
        assert!(world.gravity_tick(&path, 64).unwrap().is_empty());
        fs::remove_file(path).unwrap();
    }

    /// REG-181 / #817: one world snapshot must contain both sides of an
    /// adjacent-chunk edit across the transaction preparation and replay
    /// failure windows. Test-only fault injection touches disposable IRW.
    #[test]
    fn reg181_adjacent_chunks_replay_same_world_generation_after_torn_save() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("ir1710-reg181-{}-{stamp}", std::process::id()));
        fs::create_dir(&root).unwrap(); // exclusive create; never reuse user saves
        let coordinates = [(15, 65, 0, 1u16 << 4), (16, 65, 0, 3u16 << 4)];

        for phase in ["preparation", "prepared", "torn-target", "applied"] {
            let dir = root.join(phase);
            fs::create_dir(&dir).unwrap();
            let path = dir.join("flat.irw");
            let journal = dir.join("flat.pending-txn.json");
            let old = World::new();
            old.save_new(&path).unwrap();
            let before = fs::read(&path).unwrap();

            let mut staged = old.clone();
            for &(x, y, z, block) in &coordinates {
                staged.import_block(x, y, z, block).unwrap();
            }
            let new_bytes = staged.encoded().unwrap();
            assert_ne!(new_bytes, before);
            let checksum = new_bytes.iter().fold(0xcbf29ce484222325u64, |hash, byte| {
                (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
            });
            let prepared = serde_json::to_vec(&serde_json::json!({
                "version": 1,
                "files": [{
                    "relative": "flat.irw",
                    "contents": new_bytes,
                    "checksum": checksum
                }]
            }))
            .unwrap();

            match phase {
                "preparation" => {
                    // Crash before publishing the durable journal: the old
                    // valid pair must remain intact. A partial preparation
                    // file must never be mistaken for a committed record.
                    fs::write(journal.with_extension("journal.tmp"), b"partial").unwrap();
                    crate::journal::recover(&journal).unwrap();
                    assert_eq!(fs::read(&path).unwrap(), before);
                    let loaded = World::load(&path).unwrap();
                    assert_eq!(loaded.get(15, 65, 0), 0);
                    assert_eq!(loaded.get(16, 65, 0), 0);
                    continue;
                }
                "prepared" => {
                    fs::write(&journal, &prepared).unwrap();
                    assert_eq!(fs::read(&path).unwrap(), before);
                }
                "torn-target" => {
                    // Model a process crash in the target application
                    // phase, after the durable record was committed.
                    fs::write(&journal, &prepared).unwrap();
                    fs::write(&path, b"truncated IRW after crash").unwrap();
                }
                "applied" => {
                    // Rename succeeded but journal unlink did not.
                    fs::write(&journal, &prepared).unwrap();
                    fs::write(&path, staged.encoded().unwrap()).unwrap();
                }
                _ => unreachable!(),
            }

            crate::journal::recover(&journal).unwrap();
            assert!(!journal.exists());
            assert_eq!(fs::read(&path).unwrap(), staged.encoded().unwrap());
            let recovered = World::load(&path).unwrap();
            for &(x, y, z, block) in &coordinates {
                assert_eq!(
                    recovered.get(x, y, z),
                    block,
                    "{phase}: cross-chunk generation is inconsistent at {x},{y},{z}"
                );
            }
            // Re-running startup cannot create an extra block, lose an
            // edit, or alter the already committed world bytes.
            crate::journal::recover(&journal).unwrap();
            assert_eq!(fs::read(&path).unwrap(), staged.encoded().unwrap());
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn seeded_natural_world_roundtrip_isolated_from_irw1() {
        let path = std::env::temp_dir().join(format!("ir1710-natural-{}.irw", std::process::id()));
        let _ = fs::remove_file(&path);
        let mut generated = World::natural(42);
        assert!(generated.is_natural());
        assert_eq!(generated.natural_seed(), Some(42));
        assert!(generated.spawn_y() > 50.0);
        let surface = crate::terrain::surface(42, -17, 16);
        assert_eq!(generated.get(-17, surface, 16), 2 << 4);
        generated
            .update_and_save(&path, -17, surface, 16, 0)
            .unwrap();
        assert_eq!(&fs::read(&path).unwrap()[..4], b"IRW2");
        let again = World::load(&path).unwrap();
        assert_eq!(again.natural_seed(), Some(42));
        assert_eq!(again.get(-17, surface, 16), 0);
        assert_eq!(again.get(-17, surface - 1, 16), 3 << 4);
        let (mask, packet) = again.chunk_data(-2, 1);
        assert_eq!(mask, 0xff);
        assert_eq!(packet.len(), 8 * 10240 + 256);
        fs::remove_file(path).unwrap();
        assert_eq!(World::new().chunk_data(0, 0).0, 0x18);
    }
    #[test]
    fn nether_lava_spreads_every_tick_with_one_level_per_horizontal_step() {
        let path =
            std::env::temp_dir().join(format!("ir1710-nether-lava-{}.irw", std::process::id()));
        let _ = fs::remove_file(&path);
        let mut world = World::expanded(42, crate::dimensions::Dimension::Nether);
        // Carve a deterministic floor and open channel independent of the
        // Nether generator's native terrain.
        for x in -1..=4 {
            for z in -1..=1 {
                world.import_block(x, 63, z, 87 << 4).unwrap();
                world.import_block(x, 64, z, 0).unwrap();
            }
        }
        world.update_and_save(&path, 0, 64, 0, 10 << 4).unwrap();
        world.block_tick(&path, 128).unwrap();
        // The first tick must flow (Overworld lava waits four ticks).
        assert_eq!(world.get(1, 64, 0), (10 << 4) | 1);
        for _ in 0..24 {
            world.block_tick(&path, 256).unwrap();
        }
        assert_eq!(world.get(2, 64, 0), (10 << 4) | 2);
        assert_eq!(World::load(&path).unwrap().get(2, 64, 0), (10 << 4) | 2);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn overworld_lava_attenuates_twice_as_fast_as_water() {
        let path = std::env::temp_dir().join(format!(
            "ir1710-lava-attenuation-{}.irw",
            std::process::id()
        ));
        let _ = fs::remove_file(&path);
        let mut world = World::new();
        world.update_and_save(&path, 0, 64, 0, 10 << 4).unwrap();
        for _ in 0..48 {
            world.block_tick(&path, 128).unwrap();
        }
        assert_eq!(world.get(1, 64, 0), (10 << 4) | 2);
        assert_eq!(world.get(2, 64, 0), (10 << 4) | 4);
        assert_eq!(world.get(3, 64, 0), (10 << 4) | 6);
        assert_eq!(world.get(4, 64, 0), 0);
        let loaded = World::load(&path).unwrap();
        assert_eq!(loaded.get(3, 64, 0), (10 << 4) | 6);
        fs::remove_file(path).unwrap();
    }
    #[test]
    fn water_flow_and_circuit_propagation_are_bounded_and_persistent() {
        let path =
            std::env::temp_dir().join(format!("ir1710-fluid-circuit-{}.irw", std::process::id()));
        let _ = fs::remove_file(&path);
        let mut w = World::new();
        // Water above the grass: first tick flows down only.
        w.update_and_save(&path, 5, 66, 5, 8 << 4).unwrap();
        let first = w.block_tick(&path, 64).unwrap();
        assert!(first.contains(&(5, 65, 5)));
        assert_eq!(w.get(5, 65, 5), (8 << 4) | 8);
        assert_eq!(w.get(6, 65, 5), 0);
        // Falling level-8 water reaches y=64 before spreading at level 1.
        assert!(w.block_tick(&path, 64).unwrap().contains(&(5, 64, 5)));
        assert!(w.block_tick(&path, 64).unwrap().contains(&(6, 64, 5)));
        assert_eq!(w.get(6, 64, 5), (8 << 4) | 1);
        // Lever -> one wire -> adjacent wire, with 15 and then 14.
        w.update_and_save(&path, 0, 64, 0, (69 << 4) | 13).unwrap();
        w.update_and_save(&path, 1, 64, 0, 55 << 4).unwrap();
        w.update_and_save(&path, 2, 64, 0, 55 << 4).unwrap();
        w.block_tick(&path, 64).unwrap();
        assert_eq!(w.get(1, 64, 0), (55 << 4) | 15);
        w.block_tick(&path, 64).unwrap();
        assert_eq!(w.get(2, 64, 0), (55 << 4) | 14);
        // Turning off the lever decays a wire chain to zero.
        w.update_and_save(&path, 0, 64, 0, (69 << 4) | 5).unwrap();
        for _ in 0..35 {
            w.block_tick(&path, 64).unwrap();
        }
        assert_eq!(w.get(1, 64, 0), 55 << 4);
        assert_eq!(w.get(2, 64, 0), 55 << 4);
        let saved = World::load(&path).unwrap();
        assert_eq!(saved.get(5, 65, 5), (8 << 4) | 1);
        assert_eq!(saved.get(1, 64, 0), 55 << 4);
        fs::remove_file(path).unwrap();
    }
    #[test]
    fn water_lava_contacts_solidify_sources_and_flowing_lava_atomically() {
        let path =
            std::env::temp_dir().join(format!("ir1710-lava-contact-{}.irw", std::process::id()));
        let _ = fs::remove_file(&path);
        let mut world = World::new();
        // On the flat world's solid grass, each fluid is confined to y=64.
        world.update_and_save(&path, 0, 64, 0, 8 << 4).unwrap();
        world.update_and_save(&path, 1, 64, 0, 10 << 4).unwrap();
        world.update_and_save(&path, -3, 64, 0, 8 << 4).unwrap();
        world
            .update_and_save(&path, -2, 64, 0, (10 << 4) | 3)
            .unwrap();

        // A failed batch save must not leave a solid block in memory or
        // consume the queued contacts. The following retry must work.
        assert!(world.block_tick(&path.join("invalid"), 64).is_err());
        assert_eq!(world.get(1, 64, 0), 10 << 4);
        assert_eq!(world.get(-2, 64, 0), (10 << 4) | 3);
        let changed = world.block_tick(&path, 64).unwrap();
        assert!(changed.contains(&(1, 64, 0)));
        assert!(changed.contains(&(-2, 64, 0)));
        assert_eq!(world.get(1, 64, 0), 49 << 4); // obsidian
        assert_eq!(world.get(-2, 64, 0), 4 << 4); // cobblestone
        assert_eq!(World::load(&path).unwrap().get(1, 64, 0), 49 << 4);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn source_flow_respects_edit_budget_and_legacy_flat() {
        let mut w = World::new();
        assert!(w
            .block_tick(Path::new("/no-write-when-empty"), 64)
            .unwrap()
            .is_empty());
        assert!(is_placeable(55) && is_placeable(69) && is_placeable(76));
        assert!(is_placeable(8) && is_placeable(10));
        w.import_block(0, 67, 0, 10 << 4).unwrap();
        assert_eq!(w.get(0, 67, 0) >> 4, 10);
    }

    /// Track C / Anvil 141-160: every block the 1.7.10 jar registers in the
    /// window must pass the placement and Anvil import gate.
    #[test]
    fn anvil_window_registry_covers_every_jar_block_141_to_160() {
        for id in 141u16..=160 {
            assert!(is_placeable(id), "jar block {id} must be placeable");
        }
        // Out-of-window sentinels the registry must not accidentally admit.
        assert!(!is_placeable(137)); // command block: separate gated path
        assert!(!is_placeable(138 + 64)); // high unregistered id stays out
        assert!(!is_placeable(177)); // banners are tile entities, not blocks
    }

    /// C2 / Anvil TileEntity roundtrip: the snapshot whitelist may cover state
    /// the server generates itself, but that must never widen live placement.
    #[test]
    fn import_whitelist_adds_generated_state_without_granting_placement() {
        assert!(is_importable(52) && is_importable(61) && is_importable(62));
        assert!(!is_placeable(52)); // dungeon spawners come from worldgen only
        assert!(!is_placeable(61) && !is_placeable(62)); // furnace state is sidecar-owned
        for id in 1..=160u16 {
            if is_placeable(id) {
                assert!(is_importable(id), "placeable {id} must stay importable");
            }
        }
        assert!(!is_importable(137));
        assert!(!is_importable(177));
    }
    #[test]
    fn flat_and_bounds() {
        let w = World::new();
        assert_eq!(w.get(0, 63, 0), 2 << 4);
        assert_eq!(w.get(-32, 60, -32), 7 << 4);
        assert_eq!(w.get(-33, 63, 0), 2 << 4);
        assert_eq!(w.get(WORLD_LIMIT, 63, 0), 0);
        assert_eq!(w.get(-WORLD_LIMIT - 1, 63, 0), 0);
        assert_eq!(w.chunk_data(-1, 0).0, 0x18);
        assert_eq!(w.chunk_data(-1, 0).1.len(), 20736);
        assert_eq!(w.chunk_data(0, 0).1[15 * 256], 2);
    }
    #[test]
    fn indexed_chunk_sections_respect_both_negative_and_positive_boundaries() {
        let mut world = World::new();
        world.import_block(-1, 145, -1, 4 << 4).unwrap();
        world.import_block(0, 210, -1, 4 << 4).unwrap();
        world.import_block(-1, 226, 0, 4 << 4).unwrap();
        world.import_block(15, 241, 15, 4 << 4).unwrap();
        assert_eq!(world.chunk_data(-1, -1).0, 0x18 | (1 << 9));
        assert_eq!(world.chunk_data(0, -1).0, 0x18 | (1 << 13));
        assert_eq!(world.chunk_data(-1, 0).0, 0x18 | (1 << 14));
        assert_eq!(world.chunk_data(0, 0).0, 0x18 | (1 << 15));
    }

    #[test]
    fn live_world_refuses_irw_writes_after_session_lock_is_stolen() {
        let root = std::env::temp_dir().join(format!(
            "ir1710-guarded-irw-save-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir(&root).unwrap();
        let world_path = root.join("flat.irw");
        let session = Arc::new(Mutex::new(
            crate::session_lock::WorldSessionLock::acquire(&root).unwrap(),
        ));
        let mut world = World::new();
        world
            .bind_save_session(&world_path, Arc::clone(&session))
            .unwrap();
        world.save(&world_path).unwrap();
        let before = fs::read(&world_path).unwrap();
        // A cloned editor must carry the same ownership requirement.
        let cloned = world.clone();
        assert!(cloned.save(&root.join("wrong.irw")).is_err());
        session
            .lock()
            .unwrap()
            .replace_timestamp_for_test(0)
            .unwrap();
        assert!(cloned.save(&world_path).is_err());
        assert!(cloned.encoded().is_err());
        assert_eq!(fs::read(&world_path).unwrap(), before);
        assert!(!world_path.with_extension("tmp").exists());
        drop(cloned);
        drop(world);
        drop(session);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn persist_and_rollback() {
        let path = std::env::temp_dir().join(format!(
            "industrial-world-test-{}-{}.bin",
            std::process::id(),
            196710u32
        ));
        let _ = fs::remove_file(&path);
        let mut w = World::new();
        assert!(w.update_and_save(&path, -1, 65, 2, 4 << 4).unwrap());
        let loaded = World::load(&path).unwrap();
        assert_eq!(loaded.get(-1, 65, 2), 4 << 4);
        assert_eq!(loaded.get(-1, 63, 2), 2 << 4);
        fs::remove_file(&path).unwrap();
        assert!(!w
            .update_and_save(&path, WORLD_LIMIT, 65, 2, 4 << 4)
            .unwrap());
    }
    #[test]
    fn never_replaces_an_existing_import_target() {
        let base = std::env::temp_dir().join(format!("ir1710-world-import-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let target = base.join("imported.irw");
        let mut world = World::new();
        world.import_block(-49, 145, 19, (4 << 4) | 2).unwrap();
        world.import_block(1, 63, 1, 0).unwrap();
        world.save_new(&target).unwrap();
        let first = fs::read(&target).unwrap();
        assert_eq!(
            World::load(&target).unwrap().get(-49, 145, 19),
            (4 << 4) | 2
        );
        assert_eq!(World::load(&target).unwrap().get(1, 63, 1), 0);
        assert!(world.save_new(&target).is_err());
        assert_eq!(fs::read(&target).unwrap(), first);
        fs::remove_dir_all(base).unwrap();
    }
    #[test]
    fn corrupt_save_rejected() {
        let path = std::env::temp_dir().join(format!(
            "industrial-corrupt-test-{}.bin",
            std::process::id()
        ));
        fs::write(&path, b"IRW1\x00\x00\x00\x01").unwrap();
        assert!(World::load(&path).is_err());
        fs::remove_file(&path).unwrap();
    }

    /// ADD-087 / #512: one standardized fixture matrix for save corruption
    /// verdicts. A valid IRW1 save is written by save_new (with two edits so
    /// the record region is real), then three corrupted derivatives are read
    /// back: a corrupted magic, a file truncated in the middle of the record
    /// region, and an unknown magic. Every rejected fixture must (a) fail
    /// closed with a deterministic verdict identical on a second load, and
    /// (b) leave its bytes byte-for-byte untouched  Ea failed load may never
    /// rewrite or truncate the save it just refused.
    #[test]
    fn corrupt_fixture_matrix_fails_closed_deterministically_without_writes() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "industrial-corrupt-matrix-{}-{stamp}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let source = root.join("source.irw");
        let mut world = World::new();
        assert!(world
            .update_and_save(&source, 4, 65, 7, 16u16)
            .expect("write stone edit"));
        let valid_bytes = fs::read(&source).unwrap();
        // IRW1 flat layout: magic(4) + count(4) + 11 bytes per edit record.
        assert_eq!(valid_bytes.len(), 8 + 11, "unexpected fixture layout");

        // Corrupt the first magic byte.
        let mut bad_magic = valid_bytes.clone();
        bad_magic[0] = b'X';
        // Cut the file in the middle of the first record: the header still
        // declares its edit count but the records run past the end of file.
        let mut truncated = valid_bytes.clone();
        truncated.truncate(8 + 6);
        // Unknown IRW version byte.
        let mut bad_version = valid_bytes.clone();
        bad_version[..4].copy_from_slice(b"IRW9");

        let cases: [(&str, Vec<u8>, bool); 4] = [
            ("valid", valid_bytes, true),
            ("bad-magic", bad_magic, false),
            ("truncated", truncated, false),
            ("bad-version", bad_version, false),
        ];
        let mut refused = Vec::new();
        for (name, bytes, expect_ok) in cases {
            let path = root.join(format!("{name}.irw"));
            fs::write(&path, &bytes).unwrap();
            let first = World::load(&path);
            let second = World::load(&path);
            assert_eq!(
                fs::read(&path).unwrap(),
                bytes,
                "{name}: load must never rewrite the save"
            );
            if expect_ok {
                assert!(
                    first.is_ok() && second.is_ok(),
                    "{name}: valid save refused"
                );
            } else {
                let first = match first {
                    Ok(_) => panic!("{name}: corrupt save accepted"),
                    Err(error) => error.to_string(),
                };
                let second = match second {
                    Ok(_) => panic!("{name}: corrupt save accepted (reload)"),
                    Err(error) => error.to_string(),
                };
                refused.push((name, first, second));
            }
        }
        // Rejection is deterministic: identical verdict text on reload.
        for (name, first, second) in refused {
            assert_eq!(first, second, "{name}: verdict not deterministic");
            assert!(!first.is_empty(), "{name}: empty rejection reason");
        }
        fs::remove_dir_all(&root).unwrap();
    }
    #[test]
    fn sparse_edits_survive_cross_chunk_and_section_boundaries() {
        let path =
            std::env::temp_dir().join(format!("industrial-chunks-{}.irw", std::process::id()));
        let _ = fs::remove_file(&path);
        let mut world = World::new();
        for (x, y, z, block) in [
            (-49, 2, 19, 4 << 4),
            (56, 145, -33, 5 << 4),
            (63, 64, 0, 1 << 4),
        ] {
            assert!(world.update_and_save(&path, x, y, z, block).unwrap());
        }
        let loaded = World::load(&path).unwrap();
        assert_eq!(loaded.get(56, 145, -33), 5 << 4);
        assert_eq!(loaded.get(-49, 2, 19), 4 << 4);
        let (mask, binary) = loaded.chunk_data(3, -3);
        assert_eq!(mask, 0x18 | (1 << 9));
        assert_eq!(binary.len(), 3 * 10240 + 256);
        // Section 9 (y=144..159) follows section 3 and 4 in ascending Y order.
        let index_in_section = 256 + 15 * 16 + 8;
        assert_eq!(binary[2 * 4096 + index_in_section as usize], 5);
        assert_eq!(loaded.chunk_data(-4, 1).0, 0x19);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn water_sources_regenerate_and_disconnected_flows_recede() {
        let path =
            std::env::temp_dir().join(format!("ir1710-water-recede-{}.irw", std::process::id()));
        let _ = fs::remove_file(&path);
        let mut w = World::new();
        w.update_and_save(&path, -1, 64, 0, 8 << 4).unwrap();
        w.update_and_save(&path, 1, 64, 0, 8 << 4).unwrap();
        w.update_and_save(&path, 0, 64, 0, (8 << 4) | 1).unwrap();
        w.block_tick(&path, 64).unwrap();
        assert_eq!(w.get(0, 64, 0), 8 << 4);
        w.update_and_save(&path, -1, 64, 0, 0).unwrap();
        w.update_and_save(&path, 1, 64, 0, 0).unwrap();
        w.update_and_save(&path, 0, 64, 0, 0).unwrap();
        for _ in 0..90 {
            w.block_tick(&path, 64).unwrap();
        }
        assert_eq!(w.get(0, 64, 0), 0);
        assert_eq!(World::load(&path).unwrap().get(0, 64, 0), 0);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn lava_delay_and_cross_chunk_block_light() {
        let path =
            std::env::temp_dir().join(format!("ir1710-lava-delay-{}.irw", std::process::id()));
        let _ = fs::remove_file(&path);
        let mut w = World::new();
        w.update_and_save(&path, 0, 64, 0, 10 << 4).unwrap();
        for _ in 0..3 {
            w.block_tick(&path, 64).unwrap();
        }
        assert_eq!(w.get(1, 64, 0), 0);
        w.block_tick(&path, 64).unwrap();
        assert_eq!(w.get(1, 64, 0), (10 << 4) | 2);
        w.update_and_save(&path, 15, 64, 0, 50 << 4).unwrap();
        let (block, sky) = w.light_arrays(1, 0);
        assert!(block[64 * 256] > 0);
        assert_eq!(sky[80 * 256], 15);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn add024_boundary_torch_removal_restores_neighbor_chunk_light() {
        let path = std::env::temp_dir().join(format!("ir1710-add024-{}.irw", std::process::id()));
        let _ = fs::remove_file(&path);
        let mut w = World::new();
        // Baselines with no light source anywhere. Index 64*256 in chunk
        // (1, 0) is the seam cell (16, 64, 0), one block past the border.
        let (base0, _) = w.light_arrays(0, 0);
        let (base1, _) = w.light_arrays(1, 0);
        assert_eq!(base1[64 * 256], 0);
        // Place a torch on the last column of chunk 0: relight work must
        // be queued for both chunks and light must cross the seam.
        w.update_and_save(&path, 15, 64, 0, 50 << 4).unwrap();
        let queued = w.drain_light_chunks(usize::MAX);
        assert!(
            queued.contains(&(0, 0)) && queued.contains(&(1, 0)),
            "placement relight must cover both chunks: {queued:?}"
        );
        let (lit0, _) = w.light_arrays(0, 0);
        let (lit1, _) = w.light_arrays(1, 0);
        assert!(lit1[64 * 256] > 0, "torch light must cross into chunk 1");
        assert!(lit0 != base0 && lit1 != base1);
        // Break it: the removal must queue both chunks again and both
        // BlockLight arrays must fall back to the exact baseline, so the
        // two chunks agree at the seam with no stale light left behind.
        w.update_and_save(&path, 15, 64, 0, 0).unwrap();
        let queued = w.drain_light_chunks(usize::MAX);
        assert!(
            queued.contains(&(0, 0)) && queued.contains(&(1, 0)),
            "removal relight must cover both chunks: {queued:?}"
        );
        assert_eq!(w.light_arrays(0, 0).0, base0);
        assert_eq!(w.light_arrays(1, 0).0, base1);
        // Re-place: the lit state is restored exactly (relight idempotent).
        w.update_and_save(&path, 15, 64, 0, 50 << 4).unwrap();
        assert_eq!(w.light_arrays(0, 0).0, lit0);
        assert_eq!(w.light_arrays(1, 0).0, lit1);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn next068_repeated_daytime_rewinds_do_not_replay_wheat_growth() {
        const CROP: (i32, i32, i32) = (4, 64, 2);
        const Y: i32 = CROP.1;
        let root = std::env::temp_dir().join(format!(
            "ir1710-next068-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        fs::create_dir(&root).unwrap();
        let plain_path = root.join("plain.irw");
        let rewind_path = root.join("rewind.irw");
        let mut plain = World::new();
        for (x, y, z, block) in [
            (4, 63, 2, (60 << 4) | 7),
            (5, 63, 2, 9 << 4),
            (5, 62, 2, 1 << 4),
            (6, 63, 2, 1 << 4),
            (5, 63, 1, 1 << 4),
            (5, 63, 3, 1 << 4),
            (4, Y, 2, (59 << 4) | 4),
        ] {
            plain.update_and_save(&plain_path, x, y, z, block).unwrap();
        }
        fs::copy(&plain_path, &rewind_path).unwrap();
        // Reload both equally so their ecology queues start identically.
        let mut plain = World::load(&plain_path).unwrap();
        let mut rewind = World::load(&rewind_path).unwrap();
        let mut stages = Vec::new();
        let mut rewind_day = 6_000;
        for tick in 1..=160 {
            plain.set_day_time(6_000 + tick);
            if let Some(target) = match tick {
                1 => Some(1400),
                19 => Some(1200),
                39 => Some(1000),
                59 => Some(800),
                _ => None,
            } {
                assert!(target < rewind_day);
                rewind_day = target;
            } else {
                rewind_day += 1;
            }
            rewind.set_day_time(rewind_day);
            assert_eq!(rewind.day_time, rewind_day);
            let plain_changed = plain.block_tick(&plain_path, 64).unwrap().contains(&CROP);
            let rewind_changed = rewind.block_tick(&rewind_path, 64).unwrap().contains(&CROP);
            let expected = plain.get(CROP.0, Y, CROP.2);
            assert_eq!(rewind_changed, plain_changed, "crop update at tick {tick}");
            assert_eq!(
                rewind.get(CROP.0, Y, CROP.2),
                expected,
                "crop at tick {tick}"
            );
            assert_eq!(expected >> 4, 59, "wheat must remain planted");
            if plain_changed {
                stages.push(expected & 7);
            }
        }

        assert_eq!(
            stages,
            [5, 6, 7],
            "positive control must reach maturity once"
        );
        for path in [&plain_path, &rewind_path] {
            let restored = World::load(path).unwrap();
            assert_eq!(restored.get(CROP.0, Y, CROP.2), (59 << 4) | 7);
            assert_eq!(restored.get(CROP.0, Y - 1, CROP.2), (60 << 4) | 7);
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn crops_hydrate_and_grow_saplings_become_trees_and_attachments_fall() {
        let path = std::env::temp_dir().join(format!("ir1710-ecology-{}.irw", std::process::id()));
        let _ = fs::remove_file(&path);
        let mut w = World::new();
        w.update_and_save(&path, 0, 63, 0, 60 << 4).unwrap();
        w.update_and_save(&path, 2, 64, 0, 8 << 4).unwrap();
        w.update_and_save(&path, 0, 64, 0, 59 << 4).unwrap();
        w.update_and_save(&path, 8, 64, 0, 6 << 4).unwrap();
        for _ in 0..400 {
            w.block_tick(&path, 64).unwrap();
        }
        assert_eq!(w.get(0, 63, 0), (60 << 4) | 7);
        assert_eq!(w.get(0, 64, 0), (59 << 4) | 7);
        assert_eq!(w.get(8, 64, 0) >> 4, 17);
        // A broken support causes a torch to detach via the next tick.
        w.update_and_save(&path, 12, 64, 0, 50 << 4).unwrap();
        w.update_and_save(&path, 12, 63, 0, 0).unwrap();
        w.block_tick(&path, 64).unwrap();
        assert_eq!(w.get(12, 64, 0), 0);
        assert_eq!(World::load(&path).unwrap().get(0, 64, 0), (59 << 4) | 7);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn nether_rejects_placed_water_and_cleans_imported_water_on_tick() {
        let path =
            std::env::temp_dir().join(format!("ir1710-nether-water-{}.irw", std::process::id()));
        let _ = fs::remove_file(&path);
        let mut world = World::expanded(42, crate::dimensions::Dimension::Nether);
        assert!(!world.update_and_save(&path, 0, 110, 0, 8 << 4).unwrap());
        assert!(!path.exists(), "rejected water must not cause a disk write");

        world.import_block(0, 110, 0, 9 << 4).unwrap();
        let changed = world.block_tick(&path, 64).unwrap();
        assert!(changed.contains(&(0, 110, 0)));
        assert_eq!(world.get(0, 110, 0), 0);
        assert_eq!(World::load(&path).unwrap().get(0, 110, 0), 0);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn device_fires_once_per_rising_edge_only_after_world_save() {
        let path =
            std::env::temp_dir().join(format!("ir1710-device-trigger-{}.irw", std::process::id()));
        let _ = fs::remove_file(&path);
        let mut world = World::new();
        world
            .update_and_save(&path, 0, 65, 0, (23 << 4) | 5)
            .unwrap();
        world.update_and_save(&path, -1, 65, 0, 152 << 4).unwrap();
        world.block_tick(&path, 64).unwrap();
        assert_eq!(world.drain_device_activations(), vec![(0, 65, 0)]);
        for _ in 0..4 {
            world.block_tick(&path, 64).unwrap();
        }
        assert!(world.drain_device_activations().is_empty());
        assert_eq!(World::load(&path).unwrap().get(0, 65, 0) & 8, 8);
        world.update_and_save(&path, -1, 65, 0, 0).unwrap();
        world.block_tick(&path, 64).unwrap();
        assert_eq!(world.get(0, 65, 0) & 8, 0);
        world.update_and_save(&path, -1, 65, 0, 152 << 4).unwrap();
        world.block_tick(&path, 64).unwrap();
        assert_eq!(world.drain_device_activations(), vec![(0, 65, 0)]);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn command_block_fires_once_per_rising_edge() {
        // Vanilla 1.7.10 BlockCommandBlock: triggered bit 0, execution only
        // on the rising edge of isBlockIndirectlyGettingPowered.
        let path = std::env::temp_dir().join(format!(
            "ir1710-command-block-trigger-{}.irw",
            std::process::id()
        ));
        let _ = fs::remove_file(&path);
        let mut world = World::new();
        world.update_and_save(&path, 0, 65, 0, 137 << 4).unwrap();
        world.block_tick(&path, 64).unwrap();
        assert!(world.drain_device_activations().is_empty());
        world.update_and_save(&path, -1, 65, 0, 152 << 4).unwrap();
        world.block_tick(&path, 64).unwrap();
        assert_eq!(world.drain_device_activations(), vec![(0, 65, 0)]);
        for _ in 0..4 {
            world.block_tick(&path, 64).unwrap();
        }
        assert!(world.drain_device_activations().is_empty());
        assert_eq!(World::load(&path).unwrap().get(0, 65, 0) & 1, 1);
        world.update_and_save(&path, -1, 65, 0, 0).unwrap();
        world.block_tick(&path, 64).unwrap();
        assert_eq!(world.get(0, 65, 0) & 1, 0);
        world.update_and_save(&path, -1, 65, 0, 152 << 4).unwrap();
        world.block_tick(&path, 64).unwrap();
        assert_eq!(world.drain_device_activations(), vec![(0, 65, 0)]);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn piston_action_is_published_once_after_durable_world_commit() {
        let path =
            std::env::temp_dir().join(format!("ir1710-piston-action-{}.irw", std::process::id()));
        let _ = fs::remove_file(&path);
        let mut world = World::new();
        world
            .update_and_save(&path, 1, 64, 0, (33 << 4) | 5)
            .unwrap();
        world.update_and_save(&path, 0, 64, 0, 152 << 4).unwrap();
        world.block_tick(&path, 64).unwrap();
        assert_eq!(
            world.drain_piston_actions(),
            vec![PistonAction {
                pos: (1, 64, 0),
                block_id: 33,
                facing: 5,
                extending: true,
            }]
        );
        world.block_tick(&path, 64).unwrap();
        assert!(world.drain_piston_actions().is_empty());
        world.update_and_save(&path, 0, 64, 0, 0).unwrap();
        world.block_tick(&path, 64).unwrap();
        assert_eq!(
            world.drain_piston_actions(),
            vec![PistonAction {
                pos: (1, 64, 0),
                block_id: 33,
                facing: 5,
                extending: false,
            }]
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn piston_replacing_a_torch_with_its_head_keeps_the_item_drop() {
        let path = std::env::temp_dir().join(format!(
            "ir1710-piston-torch-drop-{}.irw",
            std::process::id()
        ));
        let _ = fs::remove_file(&path);
        let mut world = World::new();
        world
            .update_and_save(&path, -1, 64, 0, (69 << 4) | 13)
            .unwrap();
        world
            .update_and_save(&path, 0, 64, 0, (33 << 4) | 5)
            .unwrap();
        world
            .update_and_save(&path, 1, 64, 0, (50 << 4) | 5)
            .unwrap();
        world.block_tick(&path, 64).unwrap();
        assert_eq!(world.get(1, 64, 0) >> 4, 34);
        assert!(world
            .drain_drops()
            .iter()
            .any(|drop| { drop.pos == (1, 64, 0) && drop.stack.id == 50 }));
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn piston_destruction_drops_rail_and_device_item_ids() {
        for (block_id, metadata, expected_item, expected_damage) in [
            (27u16, 0u16, 27i16, 0i16), // powered rail
            (28, 0, 28, 0),             // detector rail
            (157, 0, 157, 0),           // activator rail
            (69, 1, 69, 0),             // lever
            (149, 0, 404, 0),           // comparator
            (68, 2, 323, 0),            // wall sign
            (132, 0, 287, 0),           // tripwire string
            (127, 8, 351, 3),           // cocoa beans
        ] {
            let path = std::env::temp_dir().join(format!(
                "ir1710-piston-items-{}-{block_id}.irw",
                std::process::id()
            ));
            let _ = fs::remove_file(&path);
            let mut world = World::new();
            world.update_and_save(&path, -1, 64, 0, 152 << 4).unwrap();
            world
                .update_and_save(&path, 0, 64, 0, (33 << 4) | 5)
                .unwrap();
            if block_id == 68 {
                // A metadata-2 wall sign needs its south (+Z) support;
                // otherwise attachment cleanup removes it before piston contact.
                world.update_and_save(&path, 1, 64, 1, 1 << 4).unwrap();
            }
            if block_id == 127 {
                // Cocoa metadata 0 faces south and needs a jungle log behind it.
                world
                    .update_and_save(&path, 1, 64, 1, (17u16 << 4) | 3)
                    .unwrap();
            }
            world
                .update_and_save(&path, 1, 64, 0, (block_id << 4) | metadata)
                .unwrap();
            world.block_tick(&path, 64).unwrap();
            assert_eq!(world.get(1, 64, 0) >> 4, 34, "block {block_id}");
            let drops = world.drain_drops();
            assert!(
                drops.iter().any(|drop| {
                    drop.pos == (1, 64, 0)
                        && drop.stack.id == expected_item
                        && drop.stack.damage == expected_damage
                }),
                "piston silently discarded item {block_id}: {drops:?}"
            );
            fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn piston_destroyed_tall_grass_follows_the_mining_seed_roll() {
        // The server's mining oracle (survival::additional_drop) gives a
        // fern a deterministic 1-in-8 seed roll keyed on cell + tick.
        // Piston destruction must share that roll: it must drop a seed
        // where mining would, and must never mint one where mining would
        // not (so pistons never exceed what a player harvest yields).
        let mut winner: Option<i32> = None;
        for ox in 0..64_i32 {
            let pos = (ox + 1, 64, 0);
            if crate::survival::additional_drop((31 << 4) | 1, pos, 1).is_some() {
                winner = Some(ox);
                break;
            }
        }
        let ox = winner.expect("a fern column yielding a seed within 64 cells");

        let seeded = |ox: i32, meta: u16| -> Vec<(i16, i16)> {
            let path = std::env::temp_dir().join(format!(
                "ir1710-piston-grass-{}-{meta}.irw",
                std::process::id()
            ));
            let _ = fs::remove_file(&path);
            let mut world = World::new();
            // Bushes need dirt/grass soil; the default stone floor would
            // detach them before the piston arrives.
            world.import_block(ox + 1, 63, 0, 2 << 4).unwrap();
            world
                .update_and_save(&path, ox - 1, 64, 0, (69 << 4) | 13)
                .unwrap();
            world
                .update_and_save(&path, ox, 64, 0, (33 << 4) | 5)
                .unwrap();
            world
                .update_and_save(&path, ox + 1, 64, 0, (31 << 4) | meta)
                .unwrap();
            world.block_tick(&path, 64).unwrap();
            assert_eq!(
                world.get(ox + 1, 64, 0) >> 4,
                34,
                "piston head must replace meta {meta}"
            );
            let drops: Vec<(i16, i16)> = world
                .drain_drops()
                .into_iter()
                .filter(|drop| drop.pos == (ox + 1, 64, 0))
                .map(|drop| (drop.stack.id, drop.stack.damage))
                .collect();
            fs::remove_file(path).unwrap();
            drops
        };

        let drops = seeded(ox, 1);
        assert!(
            drops.iter().any(|(id, _)| *id == 295),
            "fern on a winning roll must drop its seed: {drops:?}"
        );
        let control = seeded(ox, 0);
        assert!(
            !control.iter().any(|(id, _)| *id == 295),
            "meta-0 bush must not mint a seed: {control:?}"
        );
    }

    #[test]
    fn piston_collision_sweep_expires_after_three_ticks() {
        let path =
            std::env::temp_dir().join(format!("ir1710-piston-sweep-{}.irw", std::process::id()));
        let _ = fs::remove_file(&path);
        let mut w = World::new();
        w.update_and_save(&path, 0, 65, 0, (33 << 4) | 5).unwrap();
        w.update_and_save(&path, 1, 65, 0, 1 << 4).unwrap();
        w.update_and_save(&path, -1, 65, 0, 152 << 4).unwrap();
        w.block_tick(&path, 64).unwrap();
        assert!(w.piston_sweep_at(1, 65, 0));
        assert!(w.piston_sweep_at(2, 65, 0));
        for _ in 0..3 {
            w.block_tick(&path, 64).unwrap();
        }
        assert!(!w.piston_sweep_at(1, 65, 0));
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn piston_pushes_dust_powered_block_and_doors_have_both_halves() {
        let path = std::env::temp_dir().join(format!("ir1710-device-{}.irw", std::process::id()));
        let _ = fs::remove_file(&path);
        let mut w = World::new();
        w.update_and_save(&path, -1, 64, 0, (69 << 4) | 13).unwrap();
        w.update_and_save(&path, 0, 64, 0, 55 << 4).unwrap();
        w.update_and_save(&path, 1, 64, 0, (33 << 4) | 5).unwrap();
        w.update_and_save(&path, 2, 64, 0, 1 << 4).unwrap();
        for _ in 0..6 {
            w.block_tick(&path, 64).unwrap();
        }
        assert_eq!(w.get(1, 64, 0), (33 << 4) | 13);
        assert_eq!(w.get(2, 64, 0), (34 << 4) | 5);
        assert_eq!(w.get(3, 64, 0), 1 << 4);
        w.update_and_save(&path, -1, 64, 0, (69 << 4) | 5).unwrap();
        for _ in 0..35 {
            w.block_tick(&path, 64).unwrap();
        }
        assert_eq!(w.get(1, 64, 0), (33 << 4) | 5);
        assert_eq!(w.get(2, 64, 0), 0);
        assert_eq!(w.get(3, 64, 0), 1 << 4);
        assert!(w.place_door(&path, 5, 64, 0, 64, 2).unwrap());
        assert_eq!(w.get(5, 65, 0), (64 << 4) | 8);
        assert_eq!(
            w.interact_device(&path, 5, 65, 0).unwrap(),
            vec![(5, 64, 0), (5, 65, 0)]
        );
        assert_ne!(w.get(5, 64, 0) & 4, 0);
        w.update_and_save(&path, 5, 64, 0, 0).unwrap();
        w.block_tick(&path, 64).unwrap();
        assert_eq!(w.get(5, 65, 0), 0);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn irw3_biomes_are_opt_in_and_old_generation_is_unchanged() {
        let path = std::env::temp_dir().join(format!("ir1710-biomes-{}.irw", std::process::id()));
        let _ = fs::remove_file(&path);
        let old = World::natural(42);
        let new = World::with_biomes(42);
        assert!(!old.is_biome_world() && new.is_biome_world());
        assert_eq!(old.get(0, crate::terrain::surface(42, 0, 0), 0), 2 << 4);
        let mut seen = std::collections::BTreeSet::new();
        for x in (-1500..=1500).step_by(100) {
            for z in (-1500..=1500).step_by(100) {
                seen.insert(crate::terrain::biome(42, x, z));
            }
        }
        assert_eq!(seen, [0u8, 1, 2, 3, 4].into_iter().collect());
        new.save_new(&path).unwrap();
        assert_eq!(&fs::read(&path).unwrap()[..4], b"IRW3");
        let reloaded = World::load(&path).unwrap();
        assert!(reloaded.is_biome_world());
        assert_eq!(reloaded.natural_seed(), Some(42));
        assert_eq!(old.get(20, 60, 20), World::natural(42).get(20, 60, 20));
        fs::remove_file(path).unwrap();
    }
}

#[cfg(test)]
mod group_b_regression_tests {
    use super::*;

    fn temp(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("ir1710-b-{name}-{}.irw", std::process::id()))
    }

    #[test]
    fn powered_weighted_plates_release_after_world_reload() {
        for (id, count, level) in [(147u16, 7usize, 7u16), (148, 11, 2)] {
            let path = temp(&format!("weighted-restart-{id}"));
            let _ = std::fs::remove_file(&path);
            let mut world = World::new();
            // Preserve a solid support under the plate across save/reload.
            world.update_and_save(&path, 0, 64, 0, 1 << 4).unwrap();
            world.update_and_save(&path, 0, 65, 0, id << 4).unwrap();
            assert!(world.press_weighted_plate(&path, 0, 65, 0, count).unwrap());
            assert_eq!(world.get(0, 65, 0), (id << 4) | level);

            let mut restored = World::load(&path).unwrap();
            assert_eq!(restored.get(0, 65, 0), (id << 4) | level);
            assert_eq!(restored.pending_buttons.get(&(0, 65, 0)), Some(&10u64));
            for _ in 0..9 {
                restored.block_tick(&path, 64).unwrap();
                assert_eq!(restored.get(0, 65, 0), (id << 4) | level);
            }
            let changed = restored.block_tick(&path, 64).unwrap();
            assert!(changed.contains(&(0, 65, 0)));
            assert_eq!(restored.get(0, 65, 0), id << 4);
            assert!(!restored.pending_buttons.contains_key(&(0, 65, 0)));
            let reloaded = World::load(&path).unwrap();
            assert_eq!(reloaded.get(0, 65, 0), id << 4);
            assert!(!reloaded.pending_buttons.contains_key(&(0, 65, 0)));
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn add023_pressed_button_release_survives_reload_exactly_once() {
        fn press_and_count_releases(path: &std::path::Path, reload: bool) -> (usize, u16) {
            let mut world = World::new();
            world.update_and_save(path, 0, 64, 0, 1 << 4).unwrap();
            world.update_and_save(path, 0, 65, 0, 77 << 4).unwrap();
            world.interact_device(path, 0, 65, 0).unwrap();
            assert_eq!(world.get(0, 65, 0), (77 << 4) | 8);
            if reload {
                // Simulate a restart (or a chunk leaving and returning):
                // the world is rebuilt purely from the saved IRW state.
                world = World::load(path).unwrap();
                assert_eq!(world.get(0, 65, 0), (77 << 4) | 8);
                assert!(
                    world.pending_buttons.contains_key(&(0, 65, 0)),
                    "the pending release must be re-armed on load, not lost"
                );
            }
            let mut releases = 0;
            for _ in 0..40 {
                let changed = world.block_tick(path, 64).unwrap();
                releases += changed.iter().filter(|&&c| c == (0, 65, 0)).count();
            }
            assert!(world.pending_buttons.is_empty());
            (releases, world.get(0, 65, 0))
        }
        let control_path = temp("add023-control");
        let _ = std::fs::remove_file(&control_path);
        let (control_releases, control_final) = press_and_count_releases(&control_path, false);
        assert_eq!(control_releases, 1);
        assert_eq!(control_final, 77 << 4);

        let path = temp("add023-reload");
        let _ = std::fs::remove_file(&path);
        let (releases, final_block) = press_and_count_releases(&path, true);
        assert_eq!(releases, 1, "release must fire exactly once after reload");
        assert_eq!(
            final_block, control_final,
            "reloaded run must end in the same state as the uninterrupted run"
        );
        std::fs::remove_file(control_path).unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn falling_water_uses_legacy_level_eight_and_survives_reload() {
        let path = temp("flow-level8");
        let _ = std::fs::remove_file(&path);
        let mut world = World::new();
        world.update_and_save(&path, 0, 75, 0, 8 << 4).unwrap();
        world.block_tick(&path, 64).unwrap();
        assert_eq!(world.get(0, 74, 0), (8 << 4) | 8);
        let mut reloaded = World::load(&path).unwrap();
        reloaded.block_tick(&path, 64).unwrap();
        assert_eq!(reloaded.get(0, 74, 0), (8 << 4) | 8);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn lava_flow_resumes_on_the_next_cadence_tick_after_reload() {
        // X-4 decision evidence (docs/59): the engine carries fluid work
        // as wake-up positions on a global four-tick lava cadence, so a
        // restart mid-cadence must neither lose the queued flow nor run
        // it off-schedule. Vanilla keeps per-position remaining ticks in
        // TileTicks; the accepted deviation here is a bounded <=3-tick
        // phase shift onto the fresh clock's next cadence boundary.
        let path = temp("lava-cadence-reload");
        let _ = std::fs::remove_file(&path);
        let mut world = World::new();
        world.update_and_save(&path, 0, 64, 0, 10 << 4).unwrap();
        // Phase 2 of the cadence: the source is queued but must not have
        // spread yet, so the interruption happens mid-flight.
        world.block_tick(&path, 64).unwrap();
        world.block_tick(&path, 64).unwrap();
        assert_eq!(world.get(1, 64, 0), 0);
        let mut reloaded = World::load(&path).unwrap();
        // The loader re-arms every saved fluid position; the fresh clock
        // keeps the cadence, so no flow leaks before its fourth tick.
        for _ in 0..3 {
            reloaded.block_tick(&path, 64).unwrap();
            assert_eq!(
                reloaded.get(1, 64, 0),
                0,
                "lava must still honor the four-tick cadence after reload"
            );
        }
        reloaded.block_tick(&path, 64).unwrap();
        assert_eq!(
            reloaded.get(1, 64, 0),
            (10 << 4) | 2,
            "queued lava must spread within one cadence after reload"
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn comparator_uses_delayed_analog_output_and_survives_world_reload() {
        let path = temp("comparator-delay");
        let _ = std::fs::remove_file(&path);
        let mut world = World::new();
        // Comparator requires a floor; world reload checks support validity.
        world.update_and_save(&path, 0, 64, 0, 1 << 4).unwrap();
        // A floor-mounted source must have a solid block directly below.
        world.update_and_save(&path, -1, 64, 0, 1 << 4).unwrap();
        world
            .update_and_save(&path, -1, 65, 0, (69 << 4) | 13)
            .unwrap();
        world
            .update_and_save(&path, 0, 65, 0, (149 << 4) | 1)
            .unwrap();
        world.block_tick(&path, 64).unwrap();
        assert_eq!(world.get(0, 65, 0) >> 4, 149);
        world.block_tick(&path, 64).unwrap();
        world.block_tick(&path, 64).unwrap();
        assert_eq!(world.get(0, 65, 0) >> 4, 150);
        assert!(world.power_into((0, 65, 0), (1, 65, 0)));
        let mut restored = World::load(&path).unwrap();
        for _ in 0..3 {
            restored.block_tick(&path, 64).unwrap();
        }
        assert!(restored.power_into((0, 65, 0), (1, 65, 0)));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn cactus_and_netther_wart_support_is_validated() {
        let mut world = World::new();
        world.import_block(0, 64, 0, 12 << 4).unwrap();
        world.import_block(1, 64, 0, 88 << 4).unwrap();
        assert!(world.can_support(0, 65, 0, 81 << 4));
        assert!(world.can_support(1, 65, 0, 115 << 4));
        assert!(!world.can_support(0, 65, 0, 115 << 4));
        assert!(!world.can_support(1, 65, 0, 83 << 4));
    }

    /// REG-161 / #797: sustained redstone source toggles must remain
    /// bounded per authoritative 20TPS world update, then fully settle.
    #[test]
    fn reg161_high_frequency_clock_has_bounded_queue_and_can_be_stopped() {
        let path = temp("reg161-redstone-clock");
        let _ = std::fs::remove_file(&path);
        let mut world = World::new();
        // One source and a 24-cell dust wire across a chunk boundary.
        // Alternate at 20-tick intervals so the wake queue is repeatedly
        // hit while previous signal propagation is still in progress.
        for x in 1..=24 {
            world.import_block(x, 64, 0, 55 << 4).unwrap();
        }
        for tick in 0..1200 {
            if tick % 20 == 0 {
                let powered = (tick / 20) % 2 == 0;
                world
                    .update_and_save(&path, 0, 64, 0, (69 << 4) | if powered { 13 } else { 5 })
                    .unwrap();
            }
            let changed = world.block_tick(&path, 8).unwrap();
            assert!(
                changed.len() <= 64,
                "unbounded block changes on tick {tick}"
            );
            assert!(
                world.pending_circuit.len() <= 128,
                "unbounded pending circuit on tick {tick}"
            );
            assert!(changed.iter().all(|&(x, y, z)| in_bounds(x, y, z)));
        }
        // Power off must eventually release the entire 24-cell line,
        // including dust across x=15/16.
        world
            .update_and_save(&path, 0, 64, 0, (69 << 4) | 5)
            .unwrap();
        for _ in 0..100 {
            world.block_tick(&path, 8).unwrap();
        }
        for x in 1..=24 {
            assert_eq!(world.get(x, 64, 0), 55 << 4, "stuck dust x={x}");
        }
        assert!(world.pending_circuit.len() <= 128);
        let restored = World::load(&path).unwrap();
        for x in [1, 15, 16, 24] {
            assert_eq!(restored.get(x, 64, 0), 55 << 4);
        }
        std::fs::remove_file(path).unwrap();
    }

    /// REG-162 / #798: chunk boundaries at x=-16,0,16 must not change
    /// the power-loss-per-dust rule (15,14,...,1,0).
    #[test]
    fn reg162_dust_strength_crosses_negative_and_positive_chunk_boundaries() {
        let path = temp("reg162-chunk-dust");
        let _ = std::fs::remove_file(&path);
        let mut world = World::new();
        // Both chains cross 16-block chunk borders. Keep the endpoints
        // separated so neither source powers the other chain.
        for source_x in [-18, 14] {
            world
                .update_and_save(&path, source_x, 64, 0, (69 << 4) | 13)
                .unwrap();
            for distance in 1..=17 {
                world
                    .update_and_save(&path, source_x + distance, 64, 0, 55 << 4)
                    .unwrap();
            }
        }
        for _ in 0..48 {
            world.block_tick(&path, 32).unwrap();
        }
        for source_x in [-18, 14] {
            for distance in 1..=17 {
                let expected = 15u16.saturating_sub((distance - 1) as u16);
                let actual = world.get(source_x + distance, 64, 0);
                assert_eq!(
                    actual,
                    (55 << 4) | expected,
                    "source={source_x} distance={distance}"
                );
            }
        }
        // Remove sources and verify both sides of each chunk seam decay.
        for x in [-18, 14] {
            world
                .update_and_save(&path, x, 64, 0, (69 << 4) | 5)
                .unwrap();
        }
        for _ in 0..64 {
            world.block_tick(&path, 32).unwrap();
        }
        for source_x in [-18, 14] {
            for distance in 1..=17 {
                assert_eq!(
                    world.get(source_x + distance, 64, 0),
                    55 << 4,
                    "stale power source={source_x} distance={distance}"
                );
            }
        }
        let restored = World::load(&path).unwrap();
        for x in [-17, -16, -1, 15, 16, 31] {
            assert_eq!(restored.get(x, 64, 0), 55 << 4);
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn comparator_strength_is_not_rounded_up_to_fifteen_by_dust() {
        let path = temp("comparator-strength");
        let _ = std::fs::remove_file(&path);
        let mut world = World::new();
        world.import_block(0, 64, 0, 1 << 4).unwrap();
        world.import_block(0, 65, 0, (150 << 4) | 1).unwrap();
        world.comparator_outputs.insert((0, 65, 0), 5);
        world.import_block(1, 65, 0, 55 << 4).unwrap();
        assert_eq!(world.signal_into((0, 65, 0), (1, 65, 0)), 5);
        assert_eq!(world.signal_into((0, 65, 0), (0, 65, 1)), 0);
        world.block_tick(&path, 64).unwrap();
        assert_eq!(world.get(1, 65, 0), (55 << 4) | 5);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn repeater_strongly_powers_cube_and_not_its_own_input() {
        let path = temp("conductor-direction");
        let _ = std::fs::remove_file(&path);
        let mut world = World::new();
        world.import_block(0, 65, 0, (94 << 4) | 1).unwrap();
        world.import_block(1, 65, 0, 1 << 4).unwrap();
        world.import_block(2, 65, 0, 55 << 4).unwrap();
        assert_eq!(world.signal_into((1, 65, 0), (2, 65, 0)), 15);
        assert_eq!(world.signal_into((1, 65, 0), (0, 65, 0)), 0);
        world.block_tick(&path, 64).unwrap();
        assert_eq!(world.get(2, 65, 0), (55 << 4) | 15);
        // A deleted power source must invalidate the distant dust, too.
        world.update_and_save(&path, 0, 65, 0, 0).unwrap();
        world.block_tick(&path, 64).unwrap();
        assert_eq!(world.get(2, 65, 0), 55 << 4);
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn raining_extinguishes_fire_through_existing_tick_pipeline() {
        let path = temp("rain-fire");
        let _ = std::fs::remove_file(&path);
        let mut world = World::new();
        world.update_and_save(&path, 0, 65, 0, 51 << 4).unwrap();
        world.set_raining(true);
        for _ in 0..20 {
            world.block_tick(&path, 64).unwrap();
        }
        assert_eq!(world.get(0, 65, 0), 0);
        assert_eq!(World::load(&path).unwrap().get(0, 65, 0), 0);
        std::fs::remove_file(path).unwrap();
    }
}

#[cfg(test)]
fn isolated_chunk_regression_world(label: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let scratch = std::env::temp_dir().join(format!(
        "ir1710-chunk-regression-{label}-{}-{nanos}",
        std::process::id()
    ));
    // Exclusive creation: never overwrite/delete a pre-existing world.
    std::fs::create_dir(&scratch).unwrap();
    let path = scratch.join("isolated.irw");
    (scratch, path)
}

#[cfg(test)]
mod reg111_117_chunk_coordinate_tests {
    use super::*;

    /// REG-111 / #747: signed world positions on all four quadrants must
    /// land in the correct 1.7.10 full-column packet, across save/reload.
    #[test]
    fn negative_chunk_corners_reconstruct_the_same_packet_after_reload() {
        let (scratch, path) = isolated_chunk_regression_world("quadrants");
        let mut world = World::new();
        for x in [-16, -1, 0, 15, 16] {
            for z in [-16, -1, 0, 15, 16] {
                world
                    .update_and_save(&path, x, 65, z, (35 << 4) | 3)
                    .unwrap();
            }
        }
        let restored = World::load(&path).unwrap();
        for x in [-16, -1, 0, 15, 16] {
            for z in [-16, -1, 0, 15, 16] {
                assert_eq!(restored.get(x, 65, z), (35 << 4) | 3);
            }
        }
        for cx in [-1, 0, 1] {
            for cz in [-1, 0, 1] {
                let live = world.chunk_data(cx, cz);
                assert_eq!(world.chunk_read_snapshot(cx, cz).chunk_data(cx, cz), live);
                assert_eq!(
                    restored.chunk_read_snapshot(cx, cz).chunk_data(cx, cz),
                    live
                );
            }
        }
        std::fs::remove_dir_all(scratch).unwrap();
    }

    /// REG-117 / #753: 1.7.10 Y coordinates are 0..=255 inclusive.
    /// A rejected out-of-range edit must neither wrap to 0 nor modify disk.
    #[test]
    fn world_y_zero_and_255_roundtrip_while_out_of_range_edits_are_rejected() {
        let (scratch, path) = isolated_chunk_regression_world("height");
        let mut world = World::new();
        assert!(world.update_and_save(&path, -1, 0, 0, 1 << 4).unwrap());
        assert!(world.update_and_save(&path, -1, 255, 0, 2 << 4).unwrap());
        let original = std::fs::read(&path).unwrap();
        for y in [-1, 256, i32::MIN, i32::MAX] {
            assert!(!world.update_and_save(&path, -1, y, 0, 3 << 4).unwrap());
        }
        assert_eq!(std::fs::read(&path).unwrap(), original);
        let restored = World::load(&path).unwrap();
        assert_eq!(restored.get(-1, 0, 0), 1 << 4);
        assert_eq!(restored.get(-1, 255, 0), 2 << 4);
        let (mask, _) = restored.chunk_data(-1, 0);
        assert_ne!(mask & 1, 0, "Y=0 section missing");
        assert_ne!(mask & (1 << 15), 0, "Y=255 section missing");
        assert_eq!(world.chunk_data(-1, 0), restored.chunk_data(-1, 0));
        std::fs::remove_dir_all(scratch).unwrap();
    }
}

#[cfg(test)]
mod reg116_cave_generation_order_tests {
    use super::*;

    /// REG-116 / #752: the generated cave cross-section may not depend on
    /// whether a player visits the east or west chunk first. Persisted IRW4
    /// worlds must reproduce the same Protocol 5 full-column bytes.
    #[test]
    fn cave_boundaries_are_visit_order_and_restart_independent() {
        let seed = 42u64;
        let chunks = [(-2, -1), (-1, -1), (0, -1), (1, -1)];
        let (scratch, path) = isolated_chunk_regression_world("caves");
        let world = World::expanded(seed, crate::dimensions::Dimension::Overworld);

        // Query every column in the reverse order before taking a second
        // set of snapshots in the forward order.
        let reversed: Vec<_> = chunks
            .iter()
            .rev()
            .map(|&(cx, cz)| (cx, cz, world.chunk_read_snapshot(cx, cz).chunk_data(cx, cz)))
            .collect();
        let forward: Vec<_> = chunks
            .iter()
            .map(|&(cx, cz)| (cx, cz, world.chunk_read_snapshot(cx, cz).chunk_data(cx, cz)))
            .collect();
        for (cx, cz, expected) in &forward {
            assert_eq!(
                reversed
                    .iter()
                    .find(|(x, z, _)| x == cx && z == cz)
                    .map(|(_, _, packet)| packet),
                Some(expected),
                "generated chunk ({cx},{cz}) changed with visit order"
            );
        }

        world.save_new(&path).unwrap();
        let restored = World::load(&path).unwrap();
        for (cx, cz, expected) in forward {
            assert_eq!(
                restored.chunk_read_snapshot(cx, cz).chunk_data(cx, cz),
                expected,
                "generated chunk ({cx},{cz}) changed after restart"
            );
        }
        // Sample both sides of negative and positive chunk seams at cave
        // depths. This also detects a stale per-chunk generation cache.
        for x in [-33, -32, -17, -16, -1, 0, 15, 16] {
            for z in [-16, -15, -1] {
                for y in [8, 16, 24, 32, 40, 48, 56, 64] {
                    assert_eq!(
                        world.get(x, y, z),
                        restored.get(x, y, z),
                        "cross-chunk cave seam at ({x},{y},{z})"
                    );
                }
            }
        }
        std::fs::remove_dir_all(scratch).unwrap();
    }
}

#[cfg(test)]
mod weather_observation_limits_tests {
    use super::*;

    #[test]
    fn old_weather_columns_are_evicted_and_revisited_columns_are_recorded() {
        let mut world = World::new();
        // Exercise the actual legal coordinate range around zero.
        let first_x = -(MAX_WEATHER_COLUMNS as i32) / 2;
        for offset in 0..(MAX_WEATHER_COLUMNS as i32 + 20) {
            world.register_weather_column((first_x + offset, 64, 0));
        }
        assert_eq!(world.weather_tracking_len(), MAX_WEATHER_COLUMNS);
        assert_eq!(world.pending_weather_order.len(), MAX_WEATHER_COLUMNS);
        assert!(!world.pending_weather.contains(&(first_x, 64, 0)));
        assert!(world.pending_weather.contains(&(
            first_x + MAX_WEATHER_COLUMNS as i32 + 19,
            64,
            0
        )));
        world.register_weather_column((first_x, 64, 0));
        assert!(world.pending_weather.contains(&(first_x, 64, 0)));
        assert!(!world.pending_weather.contains(&(first_x + 20, 64, 0)));
    }

    #[test]
    fn block_replacement_removes_weather_registration_and_order_entry() {
        let mut world = World::new();
        world.register_weather_column((0, 64, 0));
        world.register_weather_column((1, 64, 0));
        world.unregister_weather_column((0, 64, 0));
        assert_eq!(world.weather_tracking_len(), 1);
        assert_eq!(world.pending_weather_order.len(), 1);
        world.register_weather_column((0, 64, 0));
        assert_eq!(world.pending_weather_order.len(), 2);
        assert_eq!(world.pending_weather_order[0], (1, 64, 0));
    }
}

#[cfg(test)]
mod piston_chunk_quasi_regressions {
    use super::*;

    /// REG-164 / #800: Java 1.7.10 quasi-connectivity samples the
    /// block above the piston, including power two blocks higher or
    /// horizontally beside that upper position. Switching the power off
    /// must retract the piston, and both phases must be durable.
    #[test]
    fn upper_power_sources_trigger_and_release_quasi_connected_pistons() {
        for (index, source) in [(0, (0, 66, 0)), (1, (1, 65, 0))] {
            // Exclusive creation protects both pre-existing data and parallel runs.
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let scratch = std::env::temp_dir().join(format!(
                "ir1710-reg164-qc-{}-{index}-{nanos}",
                std::process::id()
            ));
            std::fs::create_dir(&scratch).unwrap();
            let path = scratch.join("isolated.irw");
            let mut world = World::new();
            world
                .update_and_save(&path, 0, 64, 0, (33 << 4) | 5)
                .unwrap();
            world
                .update_and_save(&path, source.0, source.1, source.2, 152 << 4)
                .unwrap();
            for _ in 0..4 {
                world.block_tick(&path, 64).unwrap();
            }
            assert_eq!(world.get(0, 64, 0), (33 << 4) | 13);
            assert_eq!(world.get(1, 64, 0) >> 4, 34);
            assert_eq!(World::load(&path).unwrap().get(0, 64, 0) & 8, 8);

            world
                .update_and_save(&path, source.0, source.1, source.2, 0)
                .unwrap();
            for _ in 0..4 {
                world.block_tick(&path, 64).unwrap();
            }
            assert_eq!(world.get(0, 64, 0), (33 << 4) | 5);
            assert_eq!(world.get(1, 64, 0), 0);
            assert_eq!(World::load(&path).unwrap().get(0, 64, 0) & 8, 0);
            std::fs::remove_dir_all(scratch).unwrap();
        }
    }

    /// ADD-026 / #450: piston writes across the positive chunk
    /// boundary must atomically publish the base, head and destination.
    #[test]
    fn piston_push_across_chunk_border_survives_reload_without_duplication() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let scratch = std::env::temp_dir().join(format!(
            "ir1710-add026-piston-border-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir(&scratch).unwrap();
        let path = scratch.join("isolated.irw");
        let mut world = World::new();
        world
            .update_and_save(&path, 15, 64, 0, (33 << 4) | 5)
            .unwrap();
        world.update_and_save(&path, 16, 64, 0, 1 << 4).unwrap();
        world
            .update_and_save(&path, 14, 64, 0, (69 << 4) | 13)
            .unwrap();
        for _ in 0..4 {
            world.block_tick(&path, 64).unwrap();
        }
        for snapshot in [&world, &World::load(&path).unwrap()] {
            assert_eq!(snapshot.get(15, 64, 0), (33 << 4) | 13);
            assert_eq!(snapshot.get(16, 64, 0) >> 4, 34);
            assert_eq!(snapshot.get(17, 64, 0), 1 << 4);
        }

        world.update_and_save(&path, 14, 64, 0, 0).unwrap();
        for _ in 0..4 {
            world.block_tick(&path, 64).unwrap();
        }
        let restored = World::load(&path).unwrap();
        for snapshot in [&world, &restored] {
            assert_eq!(snapshot.get(15, 64, 0), (33 << 4) | 5);
            assert_eq!(snapshot.get(16, 64, 0), 0);
            assert_eq!(snapshot.get(17, 64, 0), 1 << 4);
        }
        std::fs::remove_dir_all(scratch).unwrap();
    }

    fn timer_scratch(label: &str) -> (PathBuf, PathBuf) {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "ir1710-timers-{label}-{}-{stamp}",
            std::process::id()
        ));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("world.irw");
        (root, path)
    }

    #[test]
    fn timers_sidecar_restores_the_exact_remaining_countdown() {
        let (root, path) = timer_scratch("roundtrip");
        let mut world = World::new();
        world.save_new(&path).unwrap();
        // A pressed button with 18 ticks scheduled, six of them elapsed.
        world.fluid_phase = 6;
        world.pending_buttons.insert((0, 64, 0), 24);
        world.pending_torches.insert((1, 64, 0), (10, true));
        world.pending_repeaters.insert((2, 64, 0), (9, false));
        world.pending_comparators.insert((3, 64, 0), (8, 12));
        world.pending_torch_extinguishes.insert((4, 64, 0));
        world.torch_burnout_until.insert((5, 64, 0), 164);
        world.save_timers(&World::timers_location(&path)).unwrap();

        let mut reloaded = World::load(&path).unwrap();
        assert_eq!(reloaded.clock_phase(), 0);
        assert_eq!(reloaded.pending_buttons.len(), 0);
        assert!(reloaded
            .load_timers(&World::timers_location(&path))
            .unwrap());
        assert_eq!(reloaded.pending_buttons.get(&(0, 64, 0)), Some(&18));
        assert_eq!(reloaded.pending_torches.get(&(1, 64, 0)), Some(&(4, true)));
        assert_eq!(
            reloaded.pending_repeaters.get(&(2, 64, 0)),
            Some(&(3, false))
        );
        assert_eq!(
            reloaded.pending_comparators.get(&(3, 64, 0)),
            Some(&(2, 12))
        );
        assert!(reloaded.pending_torch_extinguishes.contains(&(4, 64, 0)));
        assert_eq!(reloaded.torch_burnout_until.get(&(5, 64, 0)), Some(&158));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn timers_sidecar_disappears_once_the_world_is_idle() {
        let (root, path) = timer_scratch("idle");
        let mut world = World::new();
        world.save_new(&path).unwrap();
        let sidecar = World::timers_location(&path);
        // Idle worlds never create the file, and idle saves are no-ops.
        world.save_timers(&sidecar).unwrap();
        assert!(!sidecar.exists());

        world.pending_buttons.insert((0, 64, 0), 20);
        world.save_timers(&sidecar).unwrap();
        assert!(sidecar.exists());
        world.pending_buttons.clear();
        world.save_timers(&sidecar).unwrap();
        assert!(!sidecar.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn timers_sidecar_fails_closed_on_foreign_or_malformed_documents() {
        let (root, path) = timer_scratch("fail-closed");
        let mut world = World::new();
        world.save_new(&path).unwrap();
        let sidecar = World::timers_location(&path);

        // An absent sidecar is the historical behavior, not an error.
        assert!(!world.load_timers(&sidecar).unwrap());

        let dimension = serde_json::to_value(world.dimension()).unwrap();
        // A document stamped for another world may never bleed timers in.
        fs::write(
            &sidecar,
            serde_json::json!({
                "format": 1,
                "seed": 1234,
                "dimension": dimension,
                "buttons": [[0, 64, 0, 5]],
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            world
                .load_timers(&sidecar)
                .expect_err("foreign seed must fail")
                .kind(),
            io::ErrorKind::InvalidData
        );
        assert!(world.pending_buttons.is_empty());

        for corrupt in [
            "not json".to_string(),
            serde_json::json!({"format": 2, "seed": null, "dimension": dimension}).to_string(),
            // A zero or absurd countdown cannot exist in 1.7.10.
            serde_json::json!({
                "format": 1, "seed": null, "dimension": dimension,
                "buttons": [[0, 64, 0, 0]],
            })
            .to_string(),
            serde_json::json!({
                "format": 1, "seed": null, "dimension": dimension,
                "buttons": [[0, 64, 0, 4_000_000]],
            })
            .to_string(),
            serde_json::json!({
                "format": 1, "seed": null, "dimension": dimension,
                "comparators": [[0, 64, 0, 5, 16]],
            })
            .to_string(),
            serde_json::json!({
                "format": 1, "seed": null, "dimension": dimension,
                "buttons": [[0, 300, 0, 5]],
            })
            .to_string(),
        ] {
            fs::write(&sidecar, corrupt).unwrap();
            assert_eq!(
                world
                    .load_timers(&sidecar)
                    .expect_err("corrupt sidecar must fail")
                    .kind(),
                io::ErrorKind::InvalidData
            );
            assert!(world.pending_buttons.is_empty());
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn timers_sidecar_survives_a_real_button_press_restart() {
        let (root, path) = timer_scratch("button-live");
        let mut world = World::new();
        world.import_block(0, 63, 0, 1 << 4).unwrap();
        world
            .update_and_save(&path, 0, 64, 0, (77 << 4) | 5)
            .unwrap();
        world.interact_device(&path, 0, 64, 0).unwrap();
        world.block_tick(&path, 64).unwrap();
        assert!(world.timers_active(), "press must schedule a release");
        let sidecar = World::timers_location(&path);
        world.save_timers(&sidecar).unwrap();

        // Reload: metadata re-arm first (historical full 20 ticks), then
        // the sidecar pins the strictly shorter true countdown.
        let mut reloaded = World::load(&path).unwrap();
        let rearmed = *reloaded
            .pending_buttons
            .get(&(0, 64, 0))
            .expect("metadata re-arm must schedule the pressed button");
        assert!(reloaded
            .load_timers(&World::timers_location(&path))
            .unwrap());
        let exact = *reloaded.pending_buttons.get(&(0, 64, 0)).unwrap();
        assert!(exact < rearmed, "{exact} must beat the {rearmed} re-arm");

        // The restored timer still releases the button on schedule.
        for _ in 0..exact {
            reloaded.block_tick(&path, 64).unwrap();
        }
        assert_eq!(reloaded.get(0, 64, 0) & 8, 0, "button must release");
        std::fs::remove_dir_all(root).unwrap();
    }
}
