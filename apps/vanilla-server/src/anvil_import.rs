//! Strict and bounded importer for snapshots created by this server's Anvil
//! exporter. Arbitrary Minecraft/Forge worlds are *not* supported: importing
//! them as sparse flat worlds could silently destroy terrain or tile entities.
//! All bytes are validated before a new IRW1 save can be published.
use crate::brewing::{Brewer, Brewers};
use crate::chests::{Chests, CHEST_SLOTS};
use crate::furnaces::{Furnace, Furnaces};
use crate::hoppers::{Hoppers, HOPPER_SLOTS};
use crate::inventory::Stack;
use crate::legacy_inventory_nbt::{self, SlotItem, TileEntity};
use crate::world::{self, World};
use fastnbt::ByteArray;
use flate2::{read::GzDecoder, read::ZlibDecoder};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read};
use std::path::Path;

const MAX_REGION_BYTES: u64 = 32 * 1024 * 1024;
const MAX_CHUNK_NBT: u64 = 2 * 1024 * 1024;
const MAX_LEVEL_DAT: u64 = 1024 * 1024;
const MAX_CHUNKS: usize = 256;
const MAX_REGIONS: usize = 256;

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}
fn wrap(err: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, err.to_string())
}

#[derive(Deserialize)]
struct SnapshotLevel {
    #[serde(rename = "Data")]
    data: SnapshotInfo,
}
#[derive(Deserialize)]
struct SnapshotInfo {
    #[serde(rename = "LevelName")]
    name: String,
    #[serde(rename = "generatorName")]
    generator: String,
    #[serde(rename = "version")]
    version: i32,
}
#[derive(Deserialize)]
struct ChunkRoot {
    #[serde(rename = "Level")]
    level: ChunkLevel,
}
#[derive(Deserialize)]
struct ChunkLevel {
    #[serde(rename = "xPos")]
    x: i32,
    #[serde(rename = "zPos")]
    z: i32,
    #[serde(rename = "Sections")]
    sections: Vec<ChunkSection>,
    #[serde(rename = "Entities", default)]
    entities: Vec<fastnbt::Value>,
    #[serde(rename = "TileEntities", default)]
    tile_entities: Vec<fastnbt::Value>,
    #[serde(rename = "TileTicks", default)]
    tile_ticks: Vec<fastnbt::Value>,
}
#[derive(Deserialize)]
struct ChunkSection {
    #[serde(rename = "Y")]
    y: i8,
    #[serde(rename = "Blocks")]
    blocks: ByteArray,
    #[serde(rename = "Data")]
    metadata: ByteArray,
    #[serde(rename = "Add", default)]
    add: Option<ByteArray>,
}

type Position = (i32, i32, i32);

/// TileEntity contents restored from the snapshot, keyed by absolute block
/// position. The IRW world file itself has no container storage; these maps
/// become the native sidecar stores at publish time, so a snapshot written by
/// `--export-anvil` (which projects sidecars and spawner blocks into chunk
/// TileEntities) round-trips without silently dropping stored items.
#[derive(Default)]
struct Restored {
    seen: BTreeSet<Position>,
    chests: BTreeMap<Position, [Option<Stack>; CHEST_SLOTS]>,
    furnaces: BTreeMap<Position, Furnace>,
    hoppers: BTreeMap<Position, [Option<Stack>; HOPPER_SLOTS]>,
    brewers: BTreeMap<Position, Brewer>,
    spawners: BTreeMap<Position, crate::mobs::SpawnerSpec>,
    signs: BTreeMap<Position, [String; 4]>,
    skulls: BTreeMap<Position, u8>,
    drops: Vec<crate::ground_items::GroundItem>,
    hangings: Vec<crate::hanging::Hanging>,
    boats: Vec<crate::vehicles::StoredBoat>,
    carts: Vec<crate::minecarts::StoredCart>,
    mobs: Vec<crate::mobs::ImportedMob>,
    arrows: Vec<crate::mobs::ImportedArrow>,
    orbs: Vec<crate::mobs::ImportedOrb>,
}

fn reject(reason: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason.to_string())
}

fn item_to_stack(item: &SlotItem) -> io::Result<Stack> {
    // The exporter never emits per-item extras; anything unknown here was not
    // produced by this server and cannot be represented as an IRW stack.
    if !item.extra.is_empty() {
        return Err(invalid("unknown item fields cannot be imported"));
    }
    let count = u8::try_from(item.count).map_err(|_| invalid("negative tile item count"))?;
    Ok(Stack {
        id: item.id,
        count,
        damage: item.damage,
        nbt: item
            .tag
            .as_ref()
            .map(crate::item_nbt::from_value)
            .transpose()?,
    })
}

/// `validate_tiles` already bounds `Slot` per known container capacity and
/// rejects duplicates; the checks here are defense in depth for this fixed
/// array conversion.
fn slots_to_array<const N: usize>(tile: &TileEntity) -> io::Result<[Option<Stack>; N]> {
    let mut slots: [Option<Stack>; N] = [None; N];
    let items = tile
        .items
        .as_ref()
        .ok_or_else(|| invalid("container tile entity has no Items list"))?;
    for item in items {
        if item.slot < 0 {
            return Err(invalid("negative tile inventory slot"));
        }
        let index = item.slot as usize;
        if index >= N {
            return Err(invalid("tile inventory slot exceeds container capacity"));
        }
        if slots[index].replace(item_to_stack(item)?).is_some() {
            return Err(invalid("duplicate tile inventory slot"));
        }
    }
    Ok(slots)
}

fn nonnegative_short(tile: &TileEntity, field: &str) -> io::Result<u16> {
    match tile.extra.get(field) {
        Some(fastnbt::Value::Short(value)) if *value >= 0 => Ok(*value as u16),
        _ => Err(reject(format!(
            "tile entity field {field} is missing, typed or negative"
        ))),
    }
}

fn reject_unknown_fields(tile: &TileEntity, allowed: &[&str]) -> io::Result<()> {
    for field in tile.extra.keys() {
        if !allowed.contains(&field.as_str()) {
            return Err(reject(format!(
                "unknown tile entity field {field} on {}",
                tile.id
            )));
        }
    }
    Ok(())
}

/// Accept exactly the TileEntity kinds this server's exporter writes and
/// attach them to the freshly imported blocks. Everything else stays rejected:
/// a tile whose block disagrees would misattribute stored items.
fn absorb_tile(world: &World, restored: &mut Restored, value: &fastnbt::Value) -> io::Result<()> {
    let bytes = fastnbt::to_bytes(value).map_err(wrap)?;
    let tile: TileEntity = fastnbt::from_bytes(&bytes).map_err(wrap)?;
    let pos = (tile.x, tile.y, tile.z);
    if !restored.seen.insert(pos) {
        return Err(reject(format!(
            "duplicate tile entity position ({}, {}, {})",
            tile.x, tile.y, tile.z
        )));
    }
    let block = world.get(pos.0, pos.1, pos.2) >> 4;
    match tile.id.as_str() {
        // The live spawner cooldown lives in the mob snapshot. A tile that
        // merely re-states the derived dungeon default needs no further
        // storage; a tile carrying custom parameters (EntityId or any spawn
        // field) is preserved losslessly as a spawner override and published
        // with the destination's mob snapshot sidecar.
        "MobSpawner" => {
            if tile.items.is_some() || block != 52 {
                return Err(invalid(
                    "MobSpawner tile does not match an IRW spawner block",
                ));
            }
            reject_unknown_fields(
                &tile,
                &[
                    "EntityId",
                    "Delay",
                    "MinSpawnDelay",
                    "MaxSpawnDelay",
                    "SpawnCount",
                    "MaxNearbyEntities",
                    "RequiredPlayerRange",
                    "SpawnRange",
                ],
            )?;
            let entity_id = match tile.extra.get("EntityId") {
                Some(fastnbt::Value::String(id)) => id.clone(),
                _ => return Err(invalid("MobSpawner tile has no EntityId")),
            };
            let defaults = crate::mobs::SpawnerSpec::default();
            let mut spec = defaults.clone();
            spec.entity_id = entity_id.clone();
            let short = |field: &str, default: &mut u16| -> io::Result<()> {
                match tile.extra.get(field) {
                    None => Ok(()),
                    Some(fastnbt::Value::Short(value)) if *value >= 0 => {
                        *default = *value as u16;
                        Ok(())
                    }
                    _ => Err(reject(format!(
                        "MobSpawner field {field} is typed or negative"
                    ))),
                }
            };
            short("Delay", &mut spec.delay)?;
            short("MinSpawnDelay", &mut spec.min_spawn_delay)?;
            short("MaxSpawnDelay", &mut spec.max_spawn_delay)?;
            short("SpawnCount", &mut spec.spawn_count)?;
            short("MaxNearbyEntities", &mut spec.max_nearby_entities)?;
            short("RequiredPlayerRange", &mut spec.required_player_range)?;
            short("SpawnRange", &mut spec.spawn_range)?;
            let derived = crate::mobs::dungeon_spawner_entity_id(pos.0, pos.1, pos.2);
            let plain = entity_id == derived
                && spec.delay == defaults.delay
                && spec.min_spawn_delay == defaults.min_spawn_delay
                && spec.max_spawn_delay == defaults.max_spawn_delay
                && spec.spawn_count == defaults.spawn_count
                && spec.max_nearby_entities == defaults.max_nearby_entities
                && spec.required_player_range == defaults.required_player_range
                && spec.spawn_range == defaults.spawn_range;
            if !plain {
                let mut holder = crate::mobs::Mobs::default();
                holder.set_spawner_spec(pos, spec)?;
                if let Some(spec) = holder.spawner_spec(pos) {
                    restored.spawners.insert(pos, spec.clone());
                }
            }
        }
        "Chest" => {
            if !matches!(block, 54 | 146) {
                return Err(invalid("chest tile does not match a chest block"));
            }
            reject_unknown_fields(&tile, &[])?;
            restored.chests.insert(pos, slots_to_array(&tile)?);
        }
        "Furnace" => {
            if !matches!(block, 61 | 62) {
                return Err(invalid("furnace tile does not match a furnace block"));
            }
            reject_unknown_fields(&tile, &["BurnTime", "CookTime"])?;
            let burn_left = nonnegative_short(&tile, "BurnTime")?;
            let cook = nonnegative_short(&tile, "CookTime")?;
            // 1.7.10 persists only the remaining burn ticks; the IRW total is
            // set to the remainder so the staged validator keeps its
            // burn_left <= burn_total invariant.
            restored.furnaces.insert(
                pos,
                Furnace {
                    slots: slots_to_array(&tile)?,
                    burn_left,
                    burn_total: burn_left,
                    cook,
                },
            );
        }
        "Hopper" => {
            if block != 154 {
                return Err(invalid("hopper tile does not match a hopper block"));
            }
            reject_unknown_fields(&tile, &[])?;
            restored.hoppers.insert(pos, slots_to_array(&tile)?);
        }
        // Vanilla 1.7.10 registers the brewing-stand TileEntity as "Cauldron".
        "Cauldron" => {
            if block != 117 {
                return Err(invalid(
                    "brewing-stand tile does not match a brewing-stand block",
                ));
            }
            reject_unknown_fields(&tile, &["BrewTime"])?;
            restored.brewers.insert(
                pos,
                Brewer {
                    slots: slots_to_array(&tile)?,
                    brew_time: nonnegative_short(&tile, "BrewTime")?,
                },
            );
        }
        // Sign text rides the decoration sidecar after import; the four
        // legacy text fields are the only payload (rotation is block meta).
        "Sign" => {
            if !matches!(block, 63 | 68) {
                return Err(invalid("sign tile does not match a sign block"));
            }
            if tile.items.is_some() {
                return Err(invalid("Sign tile must not carry an Items list"));
            }
            reject_unknown_fields(&tile, &["Text1", "Text2", "Text3", "Text4"])?;
            let mut lines = std::array::from_fn(|_| String::new());
            for (index, field) in ["Text1", "Text2", "Text3", "Text4"].iter().enumerate() {
                match tile.extra.get(*field) {
                    None => {}
                    Some(fastnbt::Value::String(text)) => lines[index] = text.clone(),
                    _ => {
                        return Err(reject(format!("Sign field {field} is not a string")));
                    }
                }
            }
            if !crate::decorations::valid_sign_lines(&lines) {
                return Err(invalid("sign text exceeds the 1.7.10 line contract"));
            }
            restored.signs.insert(pos, lines);
        }
        // TileEntitySkull keeps only the skull type; body rotation is the
        // block metadata, which the chunk import already restores.
        "Skull" => {
            if block != 144 {
                return Err(invalid("skull tile does not match a skull block"));
            }
            if tile.items.is_some() {
                return Err(invalid("Skull tile must not carry an Items list"));
            }
            reject_unknown_fields(&tile, &["SkullType"])?;
            let kind = match tile.extra.get("SkullType") {
                Some(fastnbt::Value::Byte(value)) if (0..=6).contains(value) => *value as u8,
                _ => return Err(invalid("Skull tile has an invalid SkullType")),
            };
            restored.skulls.insert(pos, kind);
        }
        other => {
            return Err(reject(format!(
                "tile entity type {other} was not produced by this exporter and cannot be imported"
            )))
        }
    }
    Ok(())
}

fn bounded_read(path: &Path, max: u64) -> io::Result<Vec<u8>> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.file_type().is_file() || meta.len() > max {
        return Err(invalid("Anvil input file type or size is not supported"));
    }
    let raw = fs::read(path)?;
    if raw.len() as u64 > max {
        return Err(invalid("Anvil input grew beyond its permitted size"));
    }
    Ok(raw)
}
fn bounded_decompress<R: Read>(decoder: R, max: u64) -> io::Result<Vec<u8>> {
    let mut decoded = Vec::new();
    decoder.take(max + 1).read_to_end(&mut decoded)?;
    if decoded.len() as u64 > max {
        return Err(invalid("NBT decompression limit exceeded"));
    }
    Ok(decoded)
}
fn snapshot_marker(source: &Path) -> io::Result<()> {
    let _ = crate::level_dat::read_level_file(&source.join("level.dat"))?;
    let level = bounded_read(&source.join("level.dat"), MAX_LEVEL_DAT)?;
    let bytes = bounded_decompress(GzDecoder::new(&level[..]), MAX_LEVEL_DAT)?;
    // Iterative nesting/length bound before fastnbt's recursive decoder.
    crate::legacy_nbt::bounded_nbt(&bytes)?;
    let root: SnapshotLevel = fastnbt::from_bytes(&bytes).map_err(wrap)?;
    if root.data.name != "IndustrialRust1710 Export"
        || root.data.generator != "flat"
        || root.data.version != 19133
    {
        return Err(invalid("not an IndustrialRust1710 flat Anvil export"));
    }
    Ok(())
}

fn region_coords(name: &str) -> io::Result<(i32, i32)> {
    let fields: Vec<_> = name.split('.').collect();
    if fields.len() != 4 || fields[0] != "r" || fields[3] != "mca" {
        return Err(invalid("unsupported region filename"));
    }
    let x = fields[1]
        .parse::<i32>()
        .map_err(|_| invalid("invalid region x"))?;
    let z = fields[2]
        .parse::<i32>()
        .map_err(|_| invalid("invalid region z"))?;
    // A region is 32 chunks across. Imported blocks must lie within the
    // server's bounded sparse world.
    let region_limit = world::WORLD_LIMIT / 16 / 32;
    if !(-region_limit..region_limit).contains(&x) || !(-region_limit..region_limit).contains(&z) {
        return Err(invalid("region outside bounded flat world"));
    }
    Ok((x, z))
}

fn decode_chunk(
    world: &mut World,
    restored: &mut Restored,
    nbt: &[u8],
    cx: i32,
    cz: i32,
) -> io::Result<()> {
    // Shared Minecraft 1.7.10 legacy NBT validation before the strict,
    // self-export-only IRW import conversion below.
    let _ = crate::legacy_nbt::parse_chunk(nbt, cx, cz)?;
    let root: ChunkRoot = fastnbt::from_bytes(nbt).map_err(wrap)?;
    let chunk = root.level;
    if (chunk.x, chunk.z) != (cx, cz) {
        return Err(invalid(
            "Anvil chunk NBT coordinates do not match region header",
        ));
    }
    // Track C4b/C4x (docs/63, docs/66, docs/68): the only accepted entities
    // are this exporter's own `IRW1`-enveloped projections. decode_entity
    // routes the envelope kind to a verifying decoder, and every foreign,
    // tampered or out-of-bounds compound - including any envelope kind this
    // build does not implement yet - fails the whole import, so vanilla-world
    // entity absorption stays refused.
    for entity in &chunk.entities {
        match crate::snapshot_entities::decode_entity((cx, cz), entity)? {
            crate::snapshot_entities::SnapshotEntity::Drop(item) => {
                if restored.drops.len() + 1 > crate::ground_items::MAX_DROPS {
                    return Err(invalid("snapshot entities exceed the ground-item cap"));
                }
                if restored.drops.iter().any(|seen| seen.id == item.id) {
                    return Err(invalid("duplicate snapshot ground-item id"));
                }
                restored.drops.push(item);
            }
            crate::snapshot_entities::SnapshotEntity::Hanging(hanging) => {
                if restored.hangings.len() + 1 > crate::hanging::MAX_HANGING {
                    return Err(invalid("snapshot entities exceed the hanging cap"));
                }
                if restored.hangings.iter().any(|seen| seen.id == hanging.id) {
                    return Err(invalid("duplicate snapshot hanging id"));
                }
                restored.hangings.push(hanging);
            }
            crate::snapshot_entities::SnapshotEntity::Boat(boat) => {
                if restored.boats.len() + 1 > crate::vehicles::LIMIT {
                    return Err(invalid("snapshot entities exceed the boat cap"));
                }
                if restored.boats.iter().any(|seen| seen.id == boat.id) {
                    return Err(invalid("duplicate snapshot boat id"));
                }
                restored.boats.push(boat);
            }
            crate::snapshot_entities::SnapshotEntity::Minecart(cart) => {
                if restored.carts.len() + 1 > crate::minecarts::MAX_CARTS {
                    return Err(invalid("snapshot entities exceed the minecart cap"));
                }
                if restored.carts.iter().any(|seen| seen.id == cart.id) {
                    return Err(invalid("duplicate snapshot minecart id"));
                }
                restored.carts.push(cart);
            }
            crate::snapshot_entities::SnapshotEntity::Mob(mob) => {
                // Track C4x-3 (docs/69): the decoded row is opaque
                // (ImportedMob) until publish; the chunk-span duplicate check
                // mirrors drops/hangings/vehicles, and the loaded-Mob cap is
                // the store's own MAX_LOADED_MOBS.
                if restored.mobs.len() + 1 > crate::mobs::MAX_LOADED_MOBS {
                    return Err(invalid("snapshot entities exceed the mob cap"));
                }
                if restored.mobs.iter().any(|seen| seen.id() == mob.id()) {
                    return Err(invalid("duplicate snapshot mob id"));
                }
                restored.mobs.push(*mob);
            }
            crate::snapshot_entities::SnapshotEntity::Arrow(arrow) => {
                // Track C4x-4 (docs/71): same shape as Mobs. Cross-category
                // ID collisions (mobs / arrows / orbs share one Protocol 5
                // space) are refused at publish, where the three adopt_*
                // calls run against one live store in order.
                if restored.arrows.len() + 1 > crate::mobs::ARROW_CAP {
                    return Err(invalid("snapshot entities exceed the arrow cap"));
                }
                if restored.arrows.iter().any(|seen| seen.id() == arrow.id()) {
                    return Err(invalid("duplicate snapshot arrow id"));
                }
                restored.arrows.push(arrow);
            }
            crate::snapshot_entities::SnapshotEntity::Orb(orb) => {
                if restored.orbs.len() + 1 > crate::mobs::MAX_ORBS {
                    return Err(invalid("snapshot entities exceed the XP-orb cap"));
                }
                if restored.orbs.iter().any(|seen| seen.id() == orb.id()) {
                    return Err(invalid("duplicate snapshot orb id"));
                }
                restored.orbs.push(orb);
            }
        }
    }
    if chunk.sections.len() > 16 {
        return Err(invalid("too many Anvil sections"));
    }
    let mut section_ys = BTreeSet::new();
    for section in chunk.sections {
        let sy = i32::from(section.y);
        if !(0..16).contains(&sy) || !section_ys.insert(sy) {
            return Err(invalid("duplicate or invalid Anvil section Y"));
        }
        if section.blocks.len() != 4096 || section.metadata.len() != 2048 || section.add.is_some() {
            return Err(invalid(
                "unsupported Anvil block arrays or Add high-ID tags",
            ));
        }
        for (idx, &raw_id) in section.blocks.iter().enumerate() {
            let id = (raw_id as u8) as u16;
            let nibble = section.metadata[idx / 2] as u8;
            let meta = if idx & 1 == 0 {
                nibble & 15
            } else {
                nibble >> 4
            };
            if (id == 0 && meta != 0) || (id != 0 && !world::is_importable(id)) {
                let y = sy * 16 + (idx / 256) as i32;
                let z = cz * 16 + ((idx / 16) % 16) as i32;
                let x = cx * 16 + (idx % 16) as i32;
                return Err(reject(format!(
                    "unsupported block ID {id} or metadata {meta} in Anvil snapshot at ({x}, {y}, {z})"
                )));
            }
            let y = sy * 16 + (idx / 256) as i32;
            let z = cz * 16 + ((idx / 16) % 16) as i32;
            let x = cx * 16 + (idx % 16) as i32;
            let block = (id << 4) | u16::from(meta);
            world.import_block(x, y, z, block)?;
        }
    }
    // This world assumes bedrock/dirt/grass at 60..63. Without section 3,
    // "missing blocks" would be mistaken for its flat baseline.
    if !section_ys.contains(&3) {
        return Err(invalid(
            "Anvil chunk is missing the mandatory flat ground section",
        ));
    }
    // Blocks are in place, so tile-to-block checks below see the same state
    // the exporter validated when it projected sidecars into this chunk.
    legacy_inventory_nbt::validate_tiles(&chunk.tile_entities, Some((cx, cz)))?;
    for tile in &chunk.tile_entities {
        absorb_tile(world, restored, tile)?;
    }
    // Track C4a (docs/61): the snapshot's `TileTicks` list is the X-4 timer
    // ledger written by this server's own exporter. Every entry must agree
    // with the blocks imported above; anything else fails the whole import
    // before a single byte is published.
    if chunk.tile_ticks.len() > MAX_TICKS_PER_CHUNK {
        return Err(invalid("too many Anvil TileTicks entries in one chunk"));
    }
    for tick in &chunk.tile_ticks {
        let entry = decode_scheduled_tick((cx, cz), tick, world)?;
        world.stage_scheduled_timer(entry);
    }
    Ok(())
}

/// Per-chunk bound on snapshot `TileTicks` entries. The full timer ledger
/// of a 65_536-edit world cannot legitimately exceed a few hundred entries
/// per chunk; the cap fails a flood before staging can grow it.
const MAX_TICKS_PER_CHUNK: usize = 4096;

/// Decode one snapshot `TileTicks` entry (docs/61) into a ledger entry.
/// Validation is exhaustive and fail-closed: vanilla's seven keys all
/// present as Ints, chunk-local x/z with absolute y, the 1..=160 ledger
/// countdown bound, a class parameter from this server's documented
/// encoding (docs/61 `TimerClass::snapshot_param`), and agreement between
/// the stored block id, the class family and the block imported at that
/// position. Foreign or forged entries never reach the world.
fn decode_scheduled_tick(
    chunk: (i32, i32),
    tick: &fastnbt::Value,
    world: &World,
) -> io::Result<world::ScheduledTimer> {
    let fastnbt::Value::Compound(fields) = tick else {
        return Err(invalid("Anvil TileTicks entry must be a compound"));
    };
    let int = |name: &str| match fields.get(name) {
        Some(fastnbt::Value::Int(value)) => Some(*value),
        _ => None,
    };
    let (Some(id), Some(lx), Some(y), Some(lz), Some(param), Some(priority), Some(remaining)) = (
        int("i"),
        int("x"),
        int("y"),
        int("z"),
        int("p"),
        int("pt"),
        int("t"),
    ) else {
        return Err(invalid("Anvil TileTicks entry is missing keys"));
    };
    if !(0..16).contains(&lx) || !(0..16).contains(&lz) || !(0..256).contains(&y) {
        return Err(invalid("Anvil TileTicks position outside the chunk column"));
    }
    if !(0..=15).contains(&priority) {
        return Err(invalid(
            "Anvil TileTicks priority outside the vanilla range",
        ));
    }
    let remaining = u64::try_from(remaining)
        .ok()
        .filter(|value| (1..=160).contains(value))
        .ok_or_else(|| invalid("Anvil TileTicks countdown outside the 1..=160 ledger bound"))?;
    let id = u16::try_from(id).map_err(|_| invalid("Anvil TileTicks block id out of range"))?;
    let class = world::TimerClass::from_snapshot_param(param)
        .ok_or_else(|| invalid("unknown snapshot TileTicks class parameter"))?;
    if !class.block_family_ok(id) {
        return Err(invalid("Anvil TileTicks class disagrees with its block id"));
    }
    let position = (chunk.0 * 16 + lx, y as u8, chunk.1 * 16 + lz);
    if world.get(position.0, i32::from(position.1), position.2) >> 4 != id {
        return Err(invalid(
            "Anvil TileTicks block id disagrees with the imported block",
        ));
    }
    Ok(world::ScheduledTimer {
        position,
        class,
        remaining: Some(remaining),
    })
}

/// Read a region's location table and bounded zlib chunk bodies, rejecting
/// overlapping sectors, forged NBT coordinates and decompression bombs.
fn read_region(
    world: &mut World,
    restored: &mut Restored,
    path: &Path,
    rx: i32,
    rz: i32,
    total: &mut usize,
) -> io::Result<()> {
    let raw = bounded_read(path, MAX_REGION_BYTES)?;
    if raw.len() < 8192 || raw.len() % 4096 != 0 {
        return Err(invalid("invalid Anvil region sector alignment"));
    }
    let sectors = raw.len() / 4096;
    let mut used = vec![false; sectors];
    used[0] = true;
    used[1] = true;
    for z in 0..32usize {
        for x in 0..32usize {
            let entry = (z * 32 + x) * 4;
            let offset = ((raw[entry] as usize) << 16)
                | ((raw[entry + 1] as usize) << 8)
                | raw[entry + 2] as usize;
            let count = raw[entry + 3] as usize;
            if offset == 0 && count == 0 {
                continue;
            }
            if offset < 2 || count == 0 || offset.checked_add(count).is_none_or(|end| end > sectors)
            {
                return Err(invalid("invalid Anvil location table offset"));
            }
            for sector in &mut used[offset..offset + count] {
                if *sector {
                    return Err(invalid("overlapping Anvil chunk sectors"));
                }
                *sector = true;
            }
            *total += 1;
            if *total > MAX_CHUNKS {
                return Err(invalid("Anvil import exceeds 256-column limit"));
            }
            let begin = offset * 4096;
            let compressed_size =
                u32::from_be_bytes(raw[begin..begin + 4].try_into().unwrap()) as usize;
            if compressed_size < 2 || compressed_size + 4 > count * 4096 || raw[begin + 4] != 2 {
                return Err(invalid("unsupported Anvil chunk length or compression"));
            }
            let body = &raw[begin + 5..begin + 4 + compressed_size];
            let nbt = bounded_decompress(ZlibDecoder::new(body), MAX_CHUNK_NBT)?;
            let cx = rx * 32 + x as i32;
            let cz = rz * 32 + z as i32;
            decode_chunk(world, restored, &nbt, cx, cz)?;
        }
    }
    Ok(())
}

/// Publish one container sidecar next to the destination IRW. A pre-existing
/// file is only re-written when it holds byte-identical content (an aborted
/// earlier attempt of this same import); anything else is refused so a fresh
/// import can never silently replace unrelated storage.
fn write_sidecar(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if !meta.file_type().is_file() {
            return Err(invalid("container sidecar path is not a regular file"));
        }
        if fs::read(path).map_err(|error| reject(error.to_string()))? != bytes {
            return Err(invalid(
                "a different container sidecar already occupies the destination",
            ));
        }
        return Ok(()); // identical retry artifact
    }
    fs::write(path, bytes).map_err(|error| reject(format!("cannot publish sidecar: {error}")))
}

/// Materialize restored TileEntity contents as the native sidecar stores.
/// Empty stores produce no files, keeping a tile-free import byte-compatible
/// with the previous importer output.
fn publish_containers(destination: &Path, restored: &Restored, world: &World) -> io::Result<usize> {
    let mut published = 0;
    if !restored.chests.is_empty() {
        let mut store = Chests::default();
        for (pos, slots) in &restored.chests {
            store = store.staged_update(*pos, *slots)?;
            // Restored contents outrank procedural loot: claim the position so
            // dungeon/village loot initialization can never refill this chest.
            store = store.staged_claim(*pos)?;
        }
        write_sidecar(&Chests::location(destination), &store.encoded()?)?;
        published += 1;
    }
    if !restored.furnaces.is_empty() {
        let mut store = Furnaces::default();
        for (pos, furnace) in &restored.furnaces {
            store = store.staged_update(*pos, *furnace)?;
        }
        write_sidecar(&Furnaces::location(destination), &store.encoded()?)?;
        published += 1;
    }
    if !restored.hoppers.is_empty() {
        let mut store = Hoppers::default();
        for (pos, slots) in &restored.hoppers {
            store = store.staged_update(*pos, *slots)?;
        }
        write_sidecar(&Hoppers::location(destination), &store.encoded()?)?;
        published += 1;
    }
    if !restored.brewers.is_empty() {
        let mut store = Brewers::default();
        for (pos, stand) in &restored.brewers {
            store = store.staged_update(*pos, *stand)?;
        }
        write_sidecar(&Brewers::location(destination), &store.encoded()?)?;
        published += 1;
    }
    if !restored.spawners.is_empty()
        || !restored.mobs.is_empty()
        || !restored.arrows.is_empty()
        || !restored.orbs.is_empty()
    {
        // Spawner overrides ride the mob snapshot: the server loads them at
        // startup and the exporter projects them back verbatim. A foreign
        // snapshot fails closed inside load_or_new (seed/dimension check).
        // Track C4x-3 (docs/69): enveloped Mobs join the same publish step.
        // adopt_imported re-runs the store contract, refuses ID collisions
        // against every category sharing the Protocol 5 ID space and
        // advances next_id past the highest imported id, so a live spawn
        // can never silently overwrite an imported row. Mobs have no
        // supporting-block contract (unlike boats, carts and hangings): a
        // stored row only has to sit inside the world bounds, which the
        // shared Mob::valid contract enforces, exactly like the store's own
        // restart load. Track C4x-4 (docs/71): arrows and XP orbs publish in
        // the same step against the same live store, so the three adopt_*
        // calls also refuse cross-category ID collisions inside the shared
        // space (a stored arrow may legally sit inside a block — stuck
        // arrows are the norm in vanilla — and an orb has no block
        // contract either, matching the store's own restart load).
        let path = destination.with_extension("mobs.json");
        let mut mobs = crate::mobs::Mobs::load_or_new(world, true, 1, &path)?;
        for (pos, spec) in &restored.spawners {
            mobs.set_spawner_spec(*pos, spec.clone())?;
        }
        mobs.adopt_imported(&restored.mobs)?;
        mobs.adopt_imported_arrows(&restored.arrows)?;
        mobs.adopt_imported_orbs(&restored.orbs)?;
        mobs.save(world)?;
        published += 1;
    }
    if !restored.signs.is_empty() || !restored.skulls.is_empty() {
        // Sign text and skull types share the decoration sidecar. Each
        // staged step re-validates the whole store, so a hostile snapshot
        // cannot publish malformed records; write_sidecar keeps the same
        // collision and retry rules as the container stores.
        let mut store = crate::decorations::Decorations::default();
        for (pos, lines) in &restored.signs {
            store = store.staged_sign(*pos, lines.clone())?;
        }
        for (pos, kind) in &restored.skulls {
            store = store.staged_skull(*pos, *kind)?;
        }
        write_sidecar(
            &crate::decorations::Decorations::location(destination),
            &store.encoded()?,
        )?;
        published += 1;
    }
    if !restored.drops.is_empty() {
        // Track C4b (docs/63): the enveloped entities come back as the exact
        // native `.drops.json` rows, ids included, so the imported world
        // shows and collects the very same drops the export carried.
        // from_snapshot re-runs the full store validation before publishing.
        let store = crate::ground_items::GroundItems::from_snapshot(&restored.drops)?;
        write_sidecar(
            &crate::ground_items::GroundItems::location(destination),
            &store.encoded()?,
        )?;
        published += 1;
    }
    if !restored.hangings.is_empty() {
        // Track C4x (docs/66): paintings and frames come back as the exact
        // `.hanging.json` rows. Beyond the store's own contract the rows
        // must also agree with the blocks this import just wrote: every
        // footprint cell is air and every supporting wall exists, so a
        // snapshot can never restore art onto a wall the world does not
        // have. The exporter keeps footprints and walls inside the written
        // columns (Hangings::required_columns), so a genuine round trip
        // always passes.
        let store = crate::hanging::Hangings::from_snapshot(&restored.hangings)?;
        store.verify_world_references(world)?;
        write_sidecar(
            &crate::hanging::Hangings::location(destination),
            &store.encoded()?,
        )?;
        published += 1;
    }
    if !restored.boats.is_empty() {
        // Track C4x (docs/68): boats come back as the exact `.boats.json`
        // rows. Every hull must float on a water cell this import actually
        // wrote, so a forged snapshot can never strand a boat on dry land.
        for row in &restored.boats {
            if !crate::vehicles::Boats::floats_on_water(world, row.position) {
                return Err(invalid(
                    "orphaned boat: its water cell is missing from the imported world",
                ));
            }
        }
        let store = crate::vehicles::Boats::from_snapshot(&restored.boats)?;
        write_sidecar(
            &crate::vehicles::Boats::location(destination),
            &store.encoded()?,
        )?;
        published += 1;
    }
    if !restored.carts.is_empty() {
        // Track C4x (docs/68): carts come back as the exact `.minecarts.json`
        // rows, chest contents included (they ride inside the envelope).
        // Every cart must rest on a connected rail this import actually
        // wrote, so a snapshot can never restore a cart onto removed track.
        for row in &restored.carts {
            if !crate::minecarts::Minecarts::rests_on_rail(world, row.position) {
                return Err(invalid(
                    "orphaned minecart: its rail cell is missing from the imported world",
                ));
            }
        }
        let store = crate::minecarts::Minecarts::from_snapshot(&restored.carts)?;
        write_sidecar(
            &crate::minecarts::Minecarts::location(destination),
            &store.encoded()?,
        )?;
        published += 1;
    }
    Ok(published)
}

/// Convert ONLY snapshots previously generated with --export-anvil.
/// The destination is created only after the whole input validates. Existing
/// paths are never overwritten, regardless of validation outcome. Returns
/// (imported columns, edited columns, published container sidecars).
pub fn import(source: &Path, destination: &Path) -> io::Result<(usize, usize, usize)> {
    if destination.exists() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "destination IRW1 already exists",
        ));
    }
    if !source.is_dir() {
        return Err(invalid("Anvil source must be a directory"));
    }
    snapshot_marker(source)?;
    let mut regions = Vec::new();
    for entry in fs::read_dir(source.join("region"))? {
        let entry = entry?;
        let filename = entry.file_name();
        let name = filename.to_string_lossy();
        if !name.ends_with(".mca") {
            continue;
        }
        let (x, z) = region_coords(&name)?;
        regions.push((x, z, entry.path()));
        if regions.len() > MAX_REGIONS {
            return Err(invalid("too many Anvil region files"));
        }
    }
    if regions.is_empty() {
        return Err(invalid("Anvil snapshot contains no region files"));
    }
    regions.sort_by_key(|(x, z, _)| (*x, *z));
    // Different region filenames can decode to the same coordinates
    // (for example, r.0.0.mca and r.00.0.mca). Reject both before
    // changing even the in-memory world: otherwise the second file can
    // silently overwrite chunks from the first.
    for pair in regions.windows(2) {
        let (x, z, _) = &pair[0];
        if (*x, *z) == (pair[1].0, pair[1].1) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("duplicate Anvil region coordinates ({x}, {z})"),
            ));
        }
    }
    let mut world = World::new();
    let mut restored = Restored::default();
    let mut chunks = 0usize;
    for (x, z, file) in regions {
        read_region(&mut world, &mut restored, &file, x, z, &mut chunks)?;
    }
    // Prevent declaring an empty or partial source to be an imported world.
    if chunks < 25 {
        return Err(invalid("Anvil snapshot has fewer than 25 spawn columns"));
    }
    let edited = world.edited_chunks().len();
    // Sidecars are derived artifacts published before the world file: an
    // interrupted run leaves them harmless until a retry rewrites the same
    // validated bytes, and only save_new() marks the import as committed.
    let sidecars = publish_containers(destination, &restored, &world)?;
    // Track C4a (docs/61): publish the decoded ledger as the native X-3
    // timer sidecar, so the first boot of the imported world resumes the
    // exact countdowns instead of the loader's full-length re-arm. An idle
    // ledger leaves no file behind, matching World::save_timers.
    world.save_timers(&World::timers_location(destination))?;
    world.save_new(destination)?;
    Ok((chunks, edited, sidecars))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::anvil_export::{export, export_with_storage};
    use crate::brewing::Brewer;
    use serde::Serialize;

    fn stack(id: i16, count: u8) -> Stack {
        Stack {
            id,
            count,
            damage: 0,
            nbt: None,
        }
    }

    #[derive(Serialize)]
    struct TSection {
        #[serde(rename = "Y")]
        y: i8,
        #[serde(rename = "Blocks")]
        blocks: ByteArray,
        #[serde(rename = "Data")]
        metadata: ByteArray,
        #[serde(rename = "BlockLight")]
        block_light: ByteArray,
        #[serde(rename = "SkyLight")]
        sky_light: ByteArray,
    }
    #[derive(Serialize)]
    struct TLevel<'a> {
        #[serde(rename = "xPos")]
        x: i32,
        #[serde(rename = "zPos")]
        z: i32,
        #[serde(rename = "Sections")]
        sections: Vec<TSection>,
        #[serde(rename = "TileEntities")]
        tiles: &'a [fastnbt::Value],
    }
    #[derive(Serialize)]
    struct TRoot<'a> {
        #[serde(rename = "Level")]
        level: TLevel<'a>,
    }

    /// Legacy chunk NBT in the exporter's own layout: an empty flat ground
    /// section 3 plus section 4 with the requested block IDs placed by
    /// (local index, block id).
    fn synthetic_chunk(
        cx: i32,
        cz: i32,
        tiles: &[fastnbt::Value],
        raised: &[(usize, u8)],
    ) -> Vec<u8> {
        let mut blocks = vec![0i8; 4096];
        for (index, id) in raised {
            blocks[*index] = *id as i8;
        }
        let root = TRoot {
            level: TLevel {
                x: cx,
                z: cz,
                sections: vec![
                    TSection {
                        y: 3,
                        blocks: ByteArray::new(vec![0; 4096]),
                        metadata: ByteArray::new(vec![0; 2048]),
                        block_light: ByteArray::new(vec![0; 2048]),
                        sky_light: ByteArray::new(vec![-1; 2048]),
                    },
                    TSection {
                        y: 4,
                        blocks: ByteArray::new(blocks),
                        metadata: ByteArray::new(vec![0; 2048]),
                        block_light: ByteArray::new(vec![0; 2048]),
                        sky_light: ByteArray::new(vec![-1; 2048]),
                    },
                ],
                tiles,
            },
        };
        fastnbt::to_bytes(&root).unwrap()
    }

    fn tile_value(tile: &TileEntity) -> fastnbt::Value {
        let bytes = fastnbt::to_bytes(tile).unwrap();
        fastnbt::from_bytes(&bytes).unwrap()
    }

    fn tile(id: &str, x: i32, y: i32, z: i32, items: Option<Vec<(i8, i16, u8)>>) -> TileEntity {
        TileEntity {
            id: id.to_owned(),
            x,
            y,
            z,
            items: items.map(|entries| {
                entries
                    .into_iter()
                    .map(|(slot, item, count)| SlotItem {
                        slot,
                        id: item,
                        count: count as i8,
                        damage: 0,
                        tag: None,
                        extra: BTreeMap::new(),
                    })
                    .collect()
            }),
            extra: BTreeMap::new(),
        }
    }

    /// C2 / docs/46 follow-up: a snapshot exported with storage must import
    /// back into the native sidecar stores, with loot claims so restored
    /// chests can never be refilled by procedural generation.
    #[test]
    fn container_and_spawner_tiles_roundtrip_into_native_sidecars() {
        let root = std::env::temp_dir().join(format!(
            "ir1710-anvil-tiles-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let src = root.join("source.irw");
        let mut world = World::new();
        for (x, y, z, b) in [
            (1, 64, 1, 54 << 4),
            (2, 64, 1, (146 << 4) | 3),
            (3, 64, 1, 61 << 4),
            (4, 64, 1, 154 << 4),
            (5, 64, 1, 117 << 4),
            (6, 64, 1, 52),
            (7, 64, 1, (63 << 4) | 3),
            (8, 64, 1, (144 << 4) | 2),
        ] {
            world.update_and_save(&src, x, y, z, b).unwrap();
        }
        let mut chest_slots = [None; CHEST_SLOTS];
        chest_slots[7] = Some(stack(264, 3));
        let mut trapped = [None; CHEST_SLOTS];
        trapped[0] = Some(stack(280, 5));
        let mut chests = Chests::default();
        chests = chests.staged_update((1, 64, 1), chest_slots).unwrap();
        chests = chests.staged_update((2, 64, 1), trapped).unwrap();
        fs::write(Chests::location(&src), chests.encoded().unwrap()).unwrap();
        let furnaces = Furnaces::default()
            .staged_update(
                (3, 64, 1),
                Furnace {
                    slots: [Some(stack(263, 1)), None, None],
                    burn_left: 100,
                    burn_total: 200,
                    cook: 50,
                },
            )
            .unwrap();
        fs::write(Furnaces::location(&src), furnaces.encoded().unwrap()).unwrap();
        let mut hopper_slots = [None; HOPPER_SLOTS];
        hopper_slots[2] = Some(stack(4, 64));
        let hoppers = Hoppers::default()
            .staged_update((4, 64, 1), hopper_slots)
            .unwrap();
        fs::write(Hoppers::location(&src), hoppers.encoded().unwrap()).unwrap();
        let mut brew_slots = [None; 4];
        brew_slots[0] = Some(stack(373, 1));
        let brewers = Brewers::default()
            .staged_update(
                (5, 64, 1),
                Brewer {
                    slots: brew_slots,
                    brew_time: 100,
                },
            )
            .unwrap();
        fs::write(Brewers::location(&src), brewers.encoded().unwrap()).unwrap();
        // U parity: sign text and skull type live in the decoration sidecar.
        let decoration_src = crate::decorations::Decorations::location(&src);
        let mut decos = crate::decorations::Decorations::default();
        decos
            .set_sign(
                &decoration_src,
                (7, 64, 1),
                ["Hi".to_owned(), String::new(), String::new(), String::new()],
            )
            .unwrap();
        decos.set_skull(&decoration_src, (8, 64, 1), 3).unwrap();

        let snap = root.join("snapshot");
        // Every edited tile column is inside the export's flat view: 25 chunks.
        assert_eq!(export_with_storage(&world, &snap, &src).unwrap(), 25);
        let target = root.join("recovered.irw");
        assert_eq!(import(&snap, &target).unwrap(), (25, 1, 5));

        let back = World::load(&target).unwrap();
        assert_eq!(back.get(6, 64, 1), 52);
        assert_eq!(back.get(1, 64, 1), 54 << 4);
        let recovered = Chests::load(&Chests::location(&target)).unwrap();
        assert_eq!(recovered.slots((1, 64, 1))[7], Some(stack(264, 3)));
        assert_eq!(recovered.slots((2, 64, 1))[0], Some(stack(280, 5)));
        let claimed: serde_json::Value =
            serde_json::from_slice(&fs::read(Chests::location(&target)).unwrap()).unwrap();
        let claims = claimed["generated_claimed"].as_array().unwrap().clone();
        assert!(claims.contains(&serde_json::json!("1,64,1")), "{claims:?}");
        assert!(claims.contains(&serde_json::json!("2,64,1")), "{claims:?}");
        let furnace = Furnaces::load(&Furnaces::location(&target))
            .unwrap()
            .get((3, 64, 1));
        assert_eq!(furnace.slots[0], Some(stack(263, 1)));
        // 1.7.10 persists only the remaining burn ticks: the total resets to
        // the remainder so the store's burn_left <= burn_total invariant holds.
        assert_eq!(
            (furnace.burn_left, furnace.burn_total, furnace.cook),
            (100, 100, 50)
        );
        assert_eq!(
            Hoppers::load(&Hoppers::location(&target))
                .unwrap()
                .slots((4, 64, 1))[2],
            Some(stack(4, 64))
        );
        let brewer = Brewers::load(&Brewers::location(&target))
            .unwrap()
            .get((5, 64, 1));
        assert_eq!(brewer.slots[0], Some(stack(373, 1)));
        assert_eq!(brewer.brew_time, 100);
        // Sign text and skull type round-trip through the Anvil snapshot.
        let decos = crate::decorations::Decorations::load(
            &crate::decorations::Decorations::location(&target),
        )
        .unwrap();
        assert_eq!(
            decos.signs_iter().collect::<Vec<_>>(),
            vec![(
                "7,64,1",
                &["Hi".to_owned(), String::new(), String::new(), String::new()]
            )]
        );
        assert_eq!(
            decos.skulls_iter().collect::<Vec<_>>(),
            vec![("8,64,1", &3u8)]
        );
        // The skull body rotation is block metadata and survives the chunk path.
        assert_eq!(back.get(8, 64, 1), (144 << 4) | 2);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn foreign_or_mismatched_tile_entities_are_rejected() {
        // (raised blocks in section 4, tile, expected rejection)
        let cases = vec![
            (
                vec![],
                tile("Sign", 1, 64, 1, None),
                "sign tile does not match a sign block",
            ),
            (
                vec![],
                tile("Skull", 1, 64, 1, None),
                "skull tile does not match a skull block",
            ),
            (
                vec![(17, 63)],
                {
                    let mut sign = tile("Sign", 1, 64, 1, None);
                    sign.extra
                        .insert("Text1".into(), fastnbt::Value::String("x".repeat(16)));
                    sign
                },
                "sign text exceeds the 1.7.10 line contract",
            ),
            (
                vec![(17, 144)],
                {
                    let mut skull = tile("Skull", 1, 64, 1, None);
                    skull
                        .extra
                        .insert("SkullType".into(), fastnbt::Value::Byte(9));
                    skull
                },
                "invalid SkullType",
            ),
            (
                vec![],
                tile("Chest", 1, 64, 1, Some(vec![(0, 264, 1)])),
                "chest tile does not match a chest block",
            ),
            (
                vec![],
                tile("Chest", 1, 64, 1, Some(vec![(30, 264, 1)])),
                "tile entity inventory slot out of range",
            ),
            (
                vec![],
                tile("MobSpawner", 1, 64, 1, None),
                "does not match an IRW spawner block",
            ),
            (
                vec![(17, 54)],
                {
                    let mut t = tile("Chest", 1, 64, 1, Some(vec![(0, 264, 1)]));
                    t.extra.insert("Sneaky".into(), fastnbt::Value::Byte(1));
                    t
                },
                "unknown tile entity field Sneaky on Chest",
            ),
        ];
        for (raised, bad, expect) in cases {
            let mut world = World::new();
            let mut restored = Restored::default();
            let nbt = synthetic_chunk(0, 0, &[tile_value(&bad)], &raised);
            let err = decode_chunk(&mut world, &mut restored, &nbt, 0, 0).unwrap_err();
            assert!(err.to_string().contains(expect), "{bad:?}: {err}");
            assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
        }
    }

    #[test]
    fn matching_tiles_decode_into_the_restored_maps() {
        let mut spawner = tile("MobSpawner", 6, 64, 1, None);
        spawner.extra.insert(
            "EntityId".into(),
            fastnbt::Value::String(crate::mobs::dungeon_spawner_entity_id(6, 64, 1).to_owned()),
        );
        let chest = tile("Chest", 2, 64, 1, Some(vec![(3, 264, 2)]));
        let mut world = World::new();
        let mut restored = Restored::default();
        let nbt = synthetic_chunk(
            0,
            0,
            &[tile_value(&spawner), tile_value(&chest)],
            // Section 4 index is YZX: (6, 64, 1) -> 0*256 + 1*16 + 6 = 22,
            // (2, 64, 1) -> 0*256 + 1*16 + 2 = 18.
            &[(22, 52), (18, 54)],
        );
        decode_chunk(&mut world, &mut restored, &nbt, 0, 0).unwrap();
        // The spawner projection is consumed by the block itself.
        assert_eq!(restored.seen.len(), 2);
        assert_eq!(restored.chests[&(2, 64, 1)][3], Some(stack(264, 2)));
        assert!(restored.furnaces.is_empty());
        // The derived default projection is not stored as an override.
        assert!(restored.spawners.is_empty());
    }

    #[test]
    fn custom_spawner_parameters_are_preserved_and_validated() {
        let mut spawner = tile("MobSpawner", 6, 64, 1, None);
        for (field, value) in [
            ("EntityId", fastnbt::Value::String("CaveSpider".to_owned())),
            ("Delay", fastnbt::Value::Short(7)),
            ("MinSpawnDelay", fastnbt::Value::Short(100)),
            ("MaxSpawnDelay", fastnbt::Value::Short(400)),
            ("SpawnCount", fastnbt::Value::Short(3)),
            ("MaxNearbyEntities", fastnbt::Value::Short(5)),
            ("RequiredPlayerRange", fastnbt::Value::Short(8)),
            ("SpawnRange", fastnbt::Value::Short(2)),
        ] {
            spawner.extra.insert(field.to_owned(), value);
        }
        let mut world = World::new();
        let mut restored = Restored::default();
        let nbt = synthetic_chunk(0, 0, &[tile_value(&spawner)], &[(22, 52)]);
        decode_chunk(&mut world, &mut restored, &nbt, 0, 0).unwrap();
        let spec = &restored.spawners[&(6, 64, 1)];
        assert_eq!(spec.entity_id, "CaveSpider");
        assert_eq!(
            (spec.delay, spec.min_spawn_delay, spec.max_spawn_delay),
            (7, 100, 400)
        );
        assert_eq!((spec.spawn_count, spec.max_nearby_entities), (3, 5));
        assert_eq!((spec.required_player_range, spec.spawn_range), (8, 2));

        // Derived species with all-default fields stays an override-free path.
        let mut plain = tile("MobSpawner", 6, 64, 1, None);
        plain.extra.insert(
            "EntityId".into(),
            fastnbt::Value::String(crate::mobs::dungeon_spawner_entity_id(6, 64, 1).to_owned()),
        );
        plain
            .extra
            .insert("Delay".to_owned(), fastnbt::Value::Short(20));
        plain
            .extra
            .insert("MinSpawnDelay".to_owned(), fastnbt::Value::Short(200));
        plain
            .extra
            .insert("MaxSpawnDelay".to_owned(), fastnbt::Value::Short(800));
        plain
            .extra
            .insert("SpawnCount".to_owned(), fastnbt::Value::Short(4));
        plain
            .extra
            .insert("MaxNearbyEntities".to_owned(), fastnbt::Value::Short(6));
        plain
            .extra
            .insert("RequiredPlayerRange".to_owned(), fastnbt::Value::Short(16));
        plain
            .extra
            .insert("SpawnRange".to_owned(), fastnbt::Value::Short(4));
        let mut world = World::new();
        let mut restored = Restored::default();
        let nbt = synthetic_chunk(0, 0, &[tile_value(&plain)], &[(22, 52)]);
        decode_chunk(&mut world, &mut restored, &nbt, 0, 0).unwrap();
        assert!(restored.spawners.is_empty());

        // A species this server cannot spawn from a spawner is rejected.
        let mut foreign = tile("MobSpawner", 6, 64, 1, None);
        foreign
            .extra
            .insert("EntityId".into(), fastnbt::Value::String("Cow".to_owned()));
        let mut world = World::new();
        let mut restored = Restored::default();
        let nbt = synthetic_chunk(0, 0, &[tile_value(&foreign)], &[(22, 52)]);
        let err = decode_chunk(&mut world, &mut restored, &nbt, 0, 0).unwrap_err();
        assert!(err.to_string().contains("not spawnable"), "{err}");

        // A negative spawn field fails closed before any state is kept.
        let mut negative = tile("MobSpawner", 6, 64, 1, None);
        negative.extra.insert(
            "EntityId".into(),
            fastnbt::Value::String(crate::mobs::dungeon_spawner_entity_id(6, 64, 1).to_owned()),
        );
        negative
            .extra
            .insert("Delay".to_owned(), fastnbt::Value::Short(-1));
        let mut world = World::new();
        let mut restored = Restored::default();
        let nbt = synthetic_chunk(0, 0, &[tile_value(&negative)], &[(22, 52)]);
        let err = decode_chunk(&mut world, &mut restored, &nbt, 0, 0).unwrap_err();
        assert!(err.to_string().contains("Delay"), "{err}");
    }

    #[test]
    fn imported_spawner_overrides_publish_into_the_mob_snapshot() {
        let root = std::env::temp_dir().join(format!(
            "ir1710-anvil-spawner-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let destination = root.join("w.irw");
        let mut world = World::new();
        world.import_block(6, 64, 1, 52 << 4).unwrap();
        let spec = crate::mobs::SpawnerSpec {
            entity_id: "Skeleton".to_owned(),
            delay: 9,
            ..crate::mobs::SpawnerSpec::default()
        };
        let mut restored = Restored::default();
        restored.spawners.insert((6, 64, 1), spec.clone());
        let published = publish_containers(&destination, &restored, &world).unwrap();
        assert_eq!(published, 1);
        let mobs_path = destination.with_extension("mobs.json");
        assert!(mobs_path.exists());
        let loaded = crate::mobs::Mobs::load_or_new(&world, true, 1, &mobs_path).unwrap();
        assert_eq!(loaded.spawner_spec((6, 64, 1)), Some(&spec));

        // Spawner-free imports still publish no mob snapshot at all, keeping
        // the previous importer output byte-compatible.
        let empty = Restored::default();
        let other = root.join("v.irw");
        assert_eq!(publish_containers(&other, &empty, &world).unwrap(), 0);
        assert!(!root.join("v.mobs.json").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sidecar_publishing_only_repeats_identical_retries() {
        let root = std::env::temp_dir().join(format!(
            "ir1710-anvil-sidecar-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let sidecar = root.join("w.chests.json");
        write_sidecar(&sidecar, b"same").unwrap();
        write_sidecar(&sidecar, b"same").unwrap();
        let err = write_sidecar(&sidecar, b"different").unwrap_err();
        assert!(
            err.to_string().contains("different container sidecar"),
            "{err}"
        );
        let directory = root.join("w.furnaces.json");
        fs::create_dir(&directory).unwrap();
        assert!(write_sidecar(&directory, b"x").is_err());
        fs::remove_dir_all(root).unwrap();
    }

    /// ADD-097 / #522: an Anvil snapshot declaring a version this reader
    /// cannot certify (anything but the exact 1.7.10 DataVersion 19133)
    /// must abort the import BEFORE publishing anything, must never
    /// create or overwrite the target IRW (not even the `*.importing`
    /// staging file), and must not move a single snapshot byte. The
    /// IRW-side equivalent is `unsupported_world_versions_fail_closed_
    /// without_touching_original_bytes` plus the corrupt-fixture matrix.
    #[test]
    fn unknown_anvil_version_refuses_import_without_publishing_or_writes() {
        use crate::level_dat::{LevelData, LevelRoot};
        use flate2::{write::GzEncoder, Compression};
        use std::io::Write;
        let root = std::env::temp_dir().join(format!(
            "ir1710-anvil-import-version-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let snap = root.join("snapshot");
        export(&World::new(), &snap).unwrap();

        // Fault injection: rewrite the snapshot's OWN level.dat to declare
        // a future Anvil DataVersion the reader has no compatibility proof
        // for. Everything else in the snapshot stays byte-identical, so
        // only the version gate can reject it.
        let unsupported = LevelRoot {
            data: LevelData {
                format_version: 19_134,
                name: "IndustrialRust1710 Export".into(),
                seed: 0,
                spawn_x: 0,
                spawn_y: 64,
                spawn_z: 0,
                spawn_protection: crate::server_config::DEFAULT_SPAWN_PROTECTION,
                time: 0,
                day_time: None,
                game_type: None,
                generator: Some("flat".into()),
                raining: None,
                thundering: None,
                rain_time: None,
                thunder_time: None,
                game_rules: None,
                extra: Default::default(),
            },
            extra: Default::default(),
        };
        let encoded = fastnbt::to_bytes(&unsupported).unwrap();
        let gzipped = {
            let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
            encoder.write_all(&encoded).unwrap();
            encoder.finish().unwrap()
        };
        fs::write(snap.join("level.dat"), &gzipped).unwrap();
        // Baseline fingerprint AFTER injection (#495 lesson) so only
        // importer-caused changes are caught.
        let level_before = fs::read(snap.join("level.dat")).unwrap();
        let region_before = fs::read(snap.join("region/r.0.0.mca")).unwrap();

        let dest = root.join("recovered.irw");
        let error = match import(&snap, &dest) {
            Ok(imported) => panic!("unsupported Anvil version imported {imported:?}"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
        assert!(
            !dest.exists(),
            "a refused import must not publish a target IRW"
        );
        assert!(
            !root.join("recovered.importing").exists(),
            "a refused import must not even leave a staging file"
        );
        assert_eq!(
            fs::read(snap.join("level.dat")).unwrap(),
            level_before,
            "a refused import must not rewrite the snapshot level.dat"
        );
        assert_eq!(
            fs::read(snap.join("region/r.0.0.mca")).unwrap(),
            region_before,
            "a refused import must not touch snapshot regions"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn roundtrip_and_no_overwrite() {
        let root = std::env::temp_dir().join(format!("ir1710-anvil-import-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let src = root.join("source.irw");
        let mut world = World::new();
        for (x, y, z, b) in [
            (-49, 145, 19, (4 << 4) | 2),
            (0, 63, 0, 0),
            (60, 78, -42, 5 << 4),
            // A valid 1.7.10 trapped chest must survive the strict self-export roundtrip.
            (1, 64, 1, (146 << 4) | 3),
            // Track C: the 141-160 window blocks newly admitted to the
            // registry must round-trip through export and re-import intact.
            (2, 64, 1, (144 << 4) | 2),
            (3, 64, 1, 152 << 4),
            (4, 64, 1, 153 << 4),
            (5, 64, 1, (160 << 4) | 6),
        ] {
            world.update_and_save(&src, x, y, z, b).unwrap();
        }
        let source_bytes = fs::read(&src).unwrap();
        let snap = root.join("snapshot");
        assert_eq!(export(&world, &snap).unwrap(), 27);
        let target = root.join("recovered.irw");
        assert_eq!(import(&snap, &target).unwrap(), (27, 3, 0));
        assert_eq!(fs::read(&target).unwrap(), source_bytes);
        assert_eq!(World::load(&target).unwrap().get(1, 64, 1), (146 << 4) | 3);
        let recovered = World::load(&target).unwrap();
        assert_eq!(recovered.get(2, 64, 1), (144 << 4) | 2);
        assert_eq!(recovered.get(3, 64, 1), 152 << 4);
        assert_eq!(recovered.get(4, 64, 1), 153 << 4);
        assert_eq!(recovered.get(5, 64, 1), (160 << 4) | 6);
        assert_eq!(fs::read(&src).unwrap(), source_bytes);
        assert!(import(&snap, &target).is_err());
        assert_eq!(fs::read(&target).unwrap(), source_bytes);
        fs::remove_dir_all(root).unwrap();
    }

    /// Track C4a (docs/61): a snapshot exported while the X-4 timer ledger
    /// is live must come back as the native `.timers.json` sidecar with the
    /// exact remaining ticks, and the imported world must load that ledger.
    #[test]
    fn timer_ledger_roundtrips_through_snapshot_tile_ticks() {
        let root = std::env::temp_dir().join(format!(
            "ir1710-anvil-ticks-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let src = root.join("source.irw");
        let mut world = World::new();
        for (x, y, z, b) in [
            (1, 64, 1, (77 << 4) | 8), // pressed stone button
            (2, 64, 1, (93 << 4) | 1), // repeater
            (3, 64, 1, 149 << 4),      // comparator
            (4, 64, 1, 76 << 4),       // lit redstone torch
            (5, 64, 1, 75 << 4),       // burned-out redstone torch
        ] {
            world.update_and_save(&src, x, y, z, b).unwrap();
        }
        world.stage_scheduled_timer(world::ScheduledTimer {
            position: (1, 64, 1),
            class: world::TimerClass::ButtonRelease,
            remaining: Some(12),
        });
        world.stage_scheduled_timer(world::ScheduledTimer {
            position: (2, 64, 1),
            class: world::TimerClass::Repeater { pending: true },
            remaining: Some(3),
        });
        world.stage_scheduled_timer(world::ScheduledTimer {
            position: (3, 64, 1),
            class: world::TimerClass::Comparator { strength: 7 },
            remaining: Some(2),
        });
        world.stage_scheduled_timer(world::ScheduledTimer {
            position: (4, 64, 1),
            class: world::TimerClass::TorchFlip { light: false },
            remaining: Some(1),
        });
        world.stage_scheduled_timer(world::ScheduledTimer {
            position: (4, 64, 1),
            class: world::TimerClass::TorchExtinguish,
            remaining: None,
        });
        world.stage_scheduled_timer(world::ScheduledTimer {
            position: (5, 64, 1),
            class: world::TimerClass::TorchBurnout,
            remaining: Some(150),
        });

        let snap = root.join("snapshot");
        assert!(export(&world, &snap).is_ok());
        let target = root.join("recovered.irw");
        let imported = import(&snap, &target);
        assert!(imported.is_ok(), "import failed: {:?}", imported.err());

        // The ledger is published as the native X-3 sidecar with the exact
        // remaining ticks, so the imported world resumes countdowns.
        let sidecar: serde_json::Value =
            serde_json::from_slice(&fs::read(World::timers_location(&target)).unwrap()).unwrap();
        assert_eq!(sidecar["buttons"], serde_json::json!([[1, 64, 1, 12]]));
        assert_eq!(
            sidecar["repeaters"],
            serde_json::json!([[2, 64, 1, 3, true]])
        );
        assert_eq!(
            sidecar["comparators"],
            serde_json::json!([[3, 64, 1, 2, 7]])
        );
        assert_eq!(
            sidecar["torches"],
            serde_json::json!([[4, 64, 1, 1, false]])
        );
        assert_eq!(sidecar["extinguishes"], serde_json::json!([[4, 64, 1]]));
        assert_eq!(sidecar["burnout"], serde_json::json!([[5, 64, 1, 150]]));

        // And a fresh load of the recovered world reads the same ledger.
        let mut recovered = World::load(&target).unwrap();
        assert!(recovered
            .load_timers(&World::timers_location(&target))
            .unwrap());
        let ledger = recovered.scheduled_timers();
        for class in [
            world::TimerClass::ButtonRelease,
            world::TimerClass::Repeater { pending: true },
            world::TimerClass::Comparator { strength: 7 },
            world::TimerClass::TorchFlip { light: false },
            world::TimerClass::TorchExtinguish,
            world::TimerClass::TorchBurnout,
        ] {
            assert!(
                ledger.iter().any(|entry| entry.class == class),
                "ledger lost {class:?} across the snapshot roundtrip"
            );
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn forged_snapshot_tile_ticks_fail_closed_in_decode() {
        let world = World::new();
        let tick = |fields: [(&str, fastnbt::Value); 7]| -> fastnbt::Value {
            fastnbt::Value::Compound(
                fields
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), v))
                    .collect(),
            )
        };
        let ints = |i: i32, x: i32, y: i32, z: i32, p: i32, pt: i32, t: i32| {
            tick([
                ("i", fastnbt::Value::Int(i)),
                ("x", fastnbt::Value::Int(x)),
                ("y", fastnbt::Value::Int(y)),
                ("z", fastnbt::Value::Int(z)),
                ("p", fastnbt::Value::Int(p)),
                ("pt", fastnbt::Value::Int(pt)),
                ("t", fastnbt::Value::Int(t)),
            ])
        };
        // Unknown class parameters never decode.
        assert!(decode_scheduled_tick((0, 0), &ints(77, 1, 64, 1, 1, 4, 12), &world).is_err());
        // A class whose block family disagrees with the stored id is refused.
        assert!(
            decode_scheduled_tick((0, 0), &ints(5, 1, 64, 1, 0, 4, 12), &world).is_err(),
            "button class on an id-5 block must not decode"
        );
        // Deadlines outside the 1..=160 ledger bound are refused.
        assert!(decode_scheduled_tick((0, 0), &ints(77, 1, 64, 1, 0, 4, 0), &world).is_err());
        assert!(decode_scheduled_tick((0, 0), &ints(77, 1, 64, 1, 0, 4, 161), &world).is_err());
        // Local coordinates must stay inside the chunk column.
        assert!(decode_scheduled_tick((0, 0), &ints(77, 16, 64, 1, 0, 4, 12), &world).is_err());
        assert!(decode_scheduled_tick((0, 0), &ints(77, 1, 256, 1, 0, 4, 12), &world).is_err());
        // A missing vanilla key is refused rather than half-applied.
        let partial = tick([
            ("i", fastnbt::Value::Int(77)),
            ("x", fastnbt::Value::Int(1)),
            ("y", fastnbt::Value::Int(64)),
            ("z", fastnbt::Value::Int(1)),
            ("p", fastnbt::Value::Int(0)),
            ("pt", fastnbt::Value::Int(4)),
            ("t", fastnbt::Value::String("12".into())),
        ]);
        assert!(decode_scheduled_tick((0, 0), &partial, &world).is_err());
        // The stored block id must match what actually imported at that spot:
        // the world above is empty, so even a well-formed entry is refused.
        assert!(decode_scheduled_tick((0, 0), &ints(77, 1, 64, 1, 0, 4, 12), &world).is_err());
    }

    #[derive(Serialize)]
    struct ELevel<'a> {
        #[serde(rename = "xPos")]
        x: i32,
        #[serde(rename = "zPos")]
        z: i32,
        #[serde(rename = "Sections")]
        sections: Vec<TSection>,
        #[serde(rename = "Entities")]
        entities: &'a [fastnbt::Value],
        #[serde(rename = "TileEntities")]
        tiles: &'a [fastnbt::Value],
    }
    #[derive(Serialize)]
    struct ERoot<'a> {
        #[serde(rename = "Level")]
        level: ELevel<'a>,
    }

    /// Flat ground section plus section 4 (same baseline as `synthetic_chunk`)
    /// carrying an explicit `Entities` list.
    fn chunk_with_entities(cx: i32, cz: i32, entities: &[fastnbt::Value]) -> Vec<u8> {
        let root = ERoot {
            level: ELevel {
                x: cx,
                z: cz,
                sections: vec![
                    TSection {
                        y: 3,
                        blocks: ByteArray::new(vec![0; 4096]),
                        metadata: ByteArray::new(vec![0; 2048]),
                        block_light: ByteArray::new(vec![0; 2048]),
                        sky_light: ByteArray::new(vec![-1; 2048]),
                    },
                    TSection {
                        y: 4,
                        blocks: ByteArray::new(vec![0; 4096]),
                        metadata: ByteArray::new(vec![0; 2048]),
                        block_light: ByteArray::new(vec![0; 2048]),
                        sky_light: ByteArray::new(vec![-1; 2048]),
                    },
                ],
                entities,
                tiles: &[],
            },
        };
        fastnbt::to_bytes(&root).unwrap()
    }

    /// Track C4b (docs/63): an enveloped ground drop must survive the whole
    /// pipeline  Elive `.drops.json` -> exporter `Entities` projection ->
    /// importer decode -> published `.drops.json`  Ewith the exact store rows.
    #[test]
    fn ground_drops_roundtrip_through_snapshot_entities() {
        let root = std::env::temp_dir().join(format!(
            "ir1710-anvil-drops-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let src = root.join("source.irw");
        let mut world = World::new();
        world.update_and_save(&src, 1, 64, 1, 5 << 4).unwrap();
        let drops_path = crate::ground_items::GroundItems::location(&src);
        let mut drops = crate::ground_items::GroundItems::default();
        let sword = drops
            .put(
                &drops_path,
                stack(280, 12),
                (3, 65, 1),
                crate::ground_items::DropSource::BlockBreak,
            )
            .unwrap();
        let diamond = drops
            .put(
                &drops_path,
                stack(264, 1),
                (4, 65, 5),
                crate::ground_items::DropSource::BlockBreak,
            )
            .unwrap();

        let snap = root.join("snapshot");
        export_with_storage(&world, &snap, &src).unwrap();
        let target = root.join("recovered.irw");
        let imported = import(&snap, &target);
        assert!(imported.is_ok(), "import failed: {:?}", imported.err());

        let restored = crate::ground_items::GroundItems::load(
            &crate::ground_items::GroundItems::location(&target),
        )
        .unwrap();
        let mut got: Vec<_> = restored.items().cloned().collect();
        got.sort_by_key(|item| item.id);
        assert_eq!(
            got,
            vec![sword, diamond],
            "the drop rows must come back byte-exact, ids included"
        );
        fs::remove_dir_all(root).unwrap();
    }

    /// Track C4x (docs/66): a painting and a framed item must survive the
    /// whole pipeline: live `.hanging.json` -> exporter `Entities`
    /// projection -> importer decode -> published `.hanging.json`, with the
    /// exact store rows and ids. The framed item anchors in the chunk east
    /// of its supporting wall, so the export also proves the importer sees
    /// the supporting-wall columns the restored rows reference.
    #[test]
    fn hangings_roundtrip_through_snapshot_entities() {
        let root = std::env::temp_dir().join(format!(
            "ir1710-anvil-hangings-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let src = root.join("source.irw");
        let mut world = World::new();
        world.update_and_save(&src, 1, 64, 1, 4 << 4).unwrap();
        world.update_and_save(&src, 15, 64, 3, 4 << 4).unwrap();
        let mut store = crate::hanging::Hangings::default();
        let (next, _painting) = store
            .stage_place(&world, (1, 64, 1), 3, 321)
            .unwrap()
            .unwrap();
        store = next;
        let (next, frame) = store
            .stage_place(&world, (15, 64, 3), 5, 389)
            .unwrap()
            .unwrap();
        store = next;
        let (next, _debit, _packet) = store
            .stage_frame_use(frame.id, Some(stack(276, 1)))
            .unwrap()
            .unwrap();
        store = next;
        store
            .save(&crate::hanging::Hangings::location(&src))
            .unwrap();

        let snap = root.join("snapshot");
        export_with_storage(&world, &snap, &src).unwrap();
        let target = root.join("recovered.irw");
        let imported = import(&snap, &target);
        assert!(imported.is_ok(), "import failed: {:?}", imported.err());

        let restored =
            crate::hanging::Hangings::load(&crate::hanging::Hangings::location(&target)).unwrap();
        assert_eq!(
            restored.encoded().unwrap(),
            store.encoded().unwrap(),
            "the hanging rows must come back byte-exact, ids included"
        );
        // And the recovered world still passes the observational reference
        // check the live verifier runs on a stopped IRW.
        let back = World::load(&target).unwrap();
        restored.verify_world_references(&back).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    /// A restored hanging may not sit on a wall the imported world does not
    /// have: the publish-time reference check refuses it whole.
    #[test]
    fn hangings_without_their_supporting_blocks_refuse_publish() {
        let root = std::env::temp_dir().join(format!(
            "ir1710-anvil-hanging-orphan-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let destination = root.join("w.irw");
        // Row wants a wall at (1, 64, 1); the publish world is empty there.
        let mut builder = World::new();
        builder.import_block(1, 64, 1, 4 << 4).unwrap();
        let (_store, row) = crate::hanging::Hangings::default()
            .stage_place(&builder, (1, 64, 1), 3, 389)
            .unwrap()
            .unwrap();
        let mut restored = Restored::default();
        restored.hangings.push(row);
        let world = World::new();
        let err = publish_containers(&destination, &restored, &world).unwrap_err();
        assert!(err.to_string().contains("orphaned hanging"), "{err}");
        assert!(
            !crate::hanging::Hangings::location(&destination).exists(),
            "a refused publish leaves no sidecar behind"
        );
        fs::remove_dir_all(root).unwrap();
    }

    /// Track C4x (docs/68): a boat, a chest cart with contents and a
    /// rideable cart must survive the whole pipeline: live `.boats.json` /
    /// `.minecarts.json` -> exporter `Entities` projection -> importer
    /// decode -> published sidecars, with the exact store rows, ids and
    /// chest containers.
    #[test]
    fn vehicles_roundtrip_through_snapshot_entities() {
        use crate::player::PlayerPosition;
        let root = std::env::temp_dir().join(format!(
            "ir1710-anvil-vehicles-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let src = root.join("source.irw");
        let mut world = World::new();
        // A straight east-west rail line for two carts...
        for x in 0..8 {
            world
                .update_and_save(&src, x, 65, 0, (66 << 4) | 1)
                .unwrap();
        }
        // ...and a short water channel for one boat.
        for x in 10..13 {
            world.update_and_save(&src, x, 64, 0, 8 << 4).unwrap();
        }
        let mut carts = crate::minecarts::Minecarts::default();
        carts
            .place(
                &world,
                PlayerPosition {
                    x: 0.5,
                    y: 65.5,
                    z: 0.5,
                },
                0,
                true,
            )
            .unwrap();
        carts
            .place(
                &world,
                PlayerPosition {
                    x: 4.5,
                    y: 65.5,
                    z: 0.5,
                },
                0,
                false,
            )
            .unwrap();
        let mut slots = vec![None; 27];
        slots[0] = Some(stack(267, 1));
        slots[26] = Some(stack(331, 64));
        assert!(carts.set_slots(1_500_000, &slots));
        fs::write(
            crate::minecarts::Minecarts::location(&src),
            carts.encoded().unwrap(),
        )
        .unwrap();

        let mut boats = crate::vehicles::Boats::default();
        boats
            .place(
                &world,
                PlayerPosition {
                    x: 10.5,
                    y: 64.45,
                    z: 0.5,
                },
                0,
            )
            .unwrap();
        fs::write(
            crate::vehicles::Boats::location(&src),
            boats.encoded().unwrap(),
        )
        .unwrap();

        let snap = root.join("snapshot");
        export_with_storage(&world, &snap, &src).unwrap();
        let target = root.join("recovered.irw");
        let imported = import(&snap, &target);
        assert!(imported.is_ok(), "import failed: {:?}", imported.err());

        let restored_carts =
            crate::minecarts::Minecarts::load(&crate::minecarts::Minecarts::location(&target), 0)
                .unwrap();
        assert_eq!(
            restored_carts.encoded().unwrap(),
            carts.encoded().unwrap(),
            "the cart rows must come back byte-exact, ids and containers included"
        );
        // The imported sidecars carry the chest contents verbatim.
        assert_eq!(restored_carts.slots(1_500_000).unwrap(), slots);
        assert_eq!(
            crate::vehicles::Boats::load(&crate::vehicles::Boats::location(&target), 0)
                .unwrap()
                .encoded()
                .unwrap(),
            boats.encoded().unwrap(),
            "the boat rows must come back byte-exact, ids included"
        );
        fs::remove_dir_all(root).unwrap();
    }

    /// A restored vehicle may not sit on rail or water the imported world
    /// does not have: the publish-time reference check refuses it whole and
    /// leaves no sidecar behind, exactly like orphaned hangings.
    #[test]
    fn vehicles_without_their_supporting_blocks_refuse_publish() {
        use crate::player::PlayerPosition;
        let root = std::env::temp_dir().join(format!(
            "ir1710-anvil-vehicle-orphan-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let destination = root.join("w.irw");
        let world = World::new();

        // Cart row whose rail exists only in the builder world.
        let mut builder = World::new();
        builder
            .import_block(0, 65, 0, (66 << 4) | 1)
            .expect("builder rail");
        let mut carts = crate::minecarts::Minecarts::default();
        carts
            .place(
                &builder,
                PlayerPosition {
                    x: 0.5,
                    y: 65.5,
                    z: 0.5,
                },
                0,
                false,
            )
            .unwrap();
        let mut restored = Restored::default();
        restored.carts.push(carts.rows().unwrap().remove(0));
        let err = publish_containers(&destination, &restored, &world).unwrap_err();
        assert!(err.to_string().contains("orphaned minecart"), "{err}");
        assert!(
            !crate::minecarts::Minecarts::location(&destination).exists(),
            "a refused publish leaves no sidecar behind"
        );

        // Boat row whose water cell is gone from the publish world.
        let mut builder = World::new();
        builder
            .import_block(2, 64, 0, 8 << 4)
            .expect("builder water");
        let mut boats = crate::vehicles::Boats::default();
        boats
            .place(
                &builder,
                PlayerPosition {
                    x: 2.5,
                    y: 64.45,
                    z: 0.5,
                },
                0,
            )
            .unwrap();
        let mut restored = Restored::default();
        restored.boats.push(boats.rows().unwrap().remove(0));
        let err = publish_containers(&destination, &restored, &world).unwrap_err();
        assert!(err.to_string().contains("orphaned boat"), "{err}");
        assert!(
            !crate::vehicles::Boats::location(&destination).exists(),
            "a refused publish leaves no sidecar behind"
        );
        fs::remove_dir_all(root).unwrap();
    }

    /// Track C4x-3 (docs/69): real `/summon`-path Mobs persisted to a live
    /// `.mobs.json` — named Zombie, tamed chested EntityHorse, profession-4
    /// Villager, Cow and the 300-HP Wither boss — round-trip through the
    /// real `--export-anvil` and `--import-anvil` paths. The publish step's
    /// republished sidecar passes the store's own full load contract, and
    /// every entity row comes back byte-identical, ids included: the store
    /// level fields (next_id, spawner tables) legitimately belong to the new
    /// destination world, but not one Mob row may drift.
    #[test]
    fn mobs_roundtrip_through_snapshot_entities() {
        use crate::mobs::{Mobs, SummonOptions};
        use crate::player::PlayerPosition;
        let root = std::env::temp_dir().join(format!(
            "ir1710-anvil-mobs-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let src = root.join("source.irw");
        let world = World::new();
        let mut mobs =
            Mobs::load_or_new(&world, true, 2, &src.with_extension("mobs.json")).unwrap();
        let spot = |x: f64, y: f64, z: f64| PlayerPosition { x, y, z };
        mobs.summon_command(
            &world,
            "Zombie",
            spot(0.5, 90.0, 0.5),
            &SummonOptions {
                custom_name: Some("RustTester".to_string()),
                name_visible: true,
                ..SummonOptions::default()
            },
        )
        .unwrap();
        mobs.summon_command(
            &world,
            "EntityHorse",
            spot(2.5, 90.0, 0.5),
            &SummonOptions {
                tamed: true,
                variant: 1,
                chested: true,
                ..SummonOptions::default()
            },
        )
        .unwrap();
        mobs.summon_command(
            &world,
            "Villager",
            spot(4.5, 90.0, 0.5),
            &SummonOptions {
                profession: Some(4),
                ..SummonOptions::default()
            },
        )
        .unwrap();
        mobs.summon_command(
            &world,
            "Cow",
            spot(6.5, 90.0, 0.5),
            &SummonOptions::default(),
        )
        .unwrap();
        mobs.summon_command(
            &world,
            "WitherBoss",
            spot(8.5, 110.0, 0.5),
            &SummonOptions::default(),
        )
        .unwrap();
        mobs.save(&world).unwrap();
        let source_rows = mobs.export_entity_rows().unwrap();
        assert_eq!(source_rows.len(), 5);

        let snap = root.join("snapshot");
        export_with_storage(&world, &snap, &src).unwrap();
        let target = root.join("recovered.irw");
        let imported = import(&snap, &target);
        assert!(imported.is_ok(), "import failed: {:?}", imported.err());

        // The republished sidecar satisfies the store's own contract — the
        // same load_or_new validation a restart would run, identity gates
        // included — and every entity row is byte-identical.
        let recovered = World::load(&target).unwrap();
        let loaded =
            Mobs::load_or_new(&recovered, true, 2, &target.with_extension("mobs.json")).unwrap();
        let restored_rows = loaded.export_entity_rows().unwrap();
        assert_eq!(restored_rows.len(), 5);
        for (before, after) in source_rows.iter().zip(restored_rows.iter()) {
            assert_eq!(before.class, after.class);
            assert_eq!(
                before.envelope, after.envelope,
                "the Mob row must come back byte-exact, id, custom name, horse \
                 pack, profession and boss health included"
            );
        }
        fs::remove_dir_all(root).unwrap();
    }

    /// A forged mob envelope never reaches publish: the decoder refuses it
    /// inside `decode_chunk` (the store contract fires even with the
    /// projection rebuilt to agree with the forged row), so nothing ever
    /// lands in `Restored.mobs` for the publish step to adopt.
    #[test]
    fn forged_mob_envelopes_refuse_before_publish() {
        use crate::mobs::{Mobs, SummonOptions};
        use crate::player::PlayerPosition;
        let world = World::new();
        let path = std::env::temp_dir().join(format!(
            "ir1710-anvil-mob-forge-{}-{:?}.mobs.json",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_file(&path);
        let mut mobs = Mobs::load_or_new(&world, true, 2, &path).unwrap();
        mobs.summon_command(
            &world,
            "Cow",
            PlayerPosition {
                x: 0.5,
                y: 90.0,
                z: 0.5,
            },
            &SummonOptions::default(),
        )
        .unwrap();
        let row = mobs.export_entity_rows().unwrap().pop().unwrap();
        let mut json: serde_json::Value = serde_json::from_str(&row.envelope).unwrap();
        json["m"]["health"] = serde_json::Value::from(0_i64);
        let forged = fastnbt::Value::Compound(std::collections::HashMap::from([
            (
                "id".to_string(),
                fastnbt::Value::String(row.class.to_string()),
            ),
            (
                "Pos".to_string(),
                fastnbt::Value::List(vec![
                    fastnbt::Value::Double(row.position.x),
                    fastnbt::Value::Double(row.position.y),
                    fastnbt::Value::Double(row.position.z),
                ]),
            ),
            (
                "Motion".to_string(),
                fastnbt::Value::List(vec![
                    fastnbt::Value::Double(0.0),
                    fastnbt::Value::Double(0.0),
                    fastnbt::Value::Double(0.0),
                ]),
            ),
            (
                "Rotation".to_string(),
                fastnbt::Value::List(vec![fastnbt::Value::Float(0.0), fastnbt::Value::Float(0.0)]),
            ),
            ("Health".to_string(), fastnbt::Value::Float(0.0)),
            (
                "IRW1".to_string(),
                fastnbt::Value::String(serde_json::to_string(&json).unwrap()),
            ),
        ]));
        let nbt = chunk_with_entities(0, 0, &[forged]);
        let mut world = World::new();
        let mut restored = Restored::default();
        let err = decode_chunk(&mut world, &mut restored, &nbt, 0, 0).unwrap_err();
        assert!(err.to_string().contains("identity invalid"), "{err}");
        assert!(restored.mobs.is_empty());
        fs::remove_file(&path).unwrap();
    }

    /// docs/71: arrows and XP orbs from the live `.mobs.json` (including a
    /// second chunk column) project into the region `Entities` lists and
    /// come back byte-identically through a full export + import. The
    /// republished sidecar passes the store's own restart contract, and
    /// `next_id` on the destination clears every adopted id.
    #[test]
    fn arrows_and_orbs_roundtrip_through_snapshot_entities() {
        use crate::mobs::{test_imported_arrow, test_imported_orb, Mobs};
        let root = std::env::temp_dir().join(format!(
            "ir1710-anvil-ao-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let src = root.join("source.irw");
        let world = World::new();
        let mut mobs =
            Mobs::load_or_new(&world, true, 2, &src.with_extension("mobs.json")).unwrap();
        // Arrows stuck in blocks are the normal persisted state: neither
        // category has a supporting-block contract, exactly like the
        // store's own restart load (docs/69 for Mobs, docs/71 here).
        let arrows = [
            test_imported_arrow(500_100, 3.5, 90.0, 4.5, [0.4, -0.1, 0.2]),
            test_imported_arrow(500_101, 5.5, 90.0, 5.5, [0.0, 0.0, 0.0]),
            test_imported_arrow(500_102, 20.5, 90.0, 20.5, [0.2, 0.2, 0.0]),
        ];
        assert_eq!(mobs.adopt_imported_arrows(&arrows).unwrap(), 3);
        let orbs = [
            test_imported_orb(500_200, 7.5, 90.0, 7.5, 5, 3),
            test_imported_orb(500_201, 9.5, 90.0, 9.5, 120, 40),
        ];
        assert_eq!(mobs.adopt_imported_orbs(&orbs).unwrap(), 2);
        mobs.save(&world).unwrap();
        let source_arrows = mobs.export_arrow_rows().unwrap();
        let source_orbs = mobs.export_orb_rows().unwrap();
        assert_eq!(source_arrows.len(), 3);
        assert_eq!(source_orbs.len(), 2);

        let snap = root.join("snapshot");
        export_with_storage(&world, &snap, &src).unwrap();
        let target = root.join("recovered.irw");
        let imported = import(&snap, &target);
        assert!(imported.is_ok(), "import failed: {:?}", imported.err());

        let recovered = World::load(&target).unwrap();
        let loaded =
            Mobs::load_or_new(&recovered, true, 2, &target.with_extension("mobs.json")).unwrap();
        let restored_arrows = loaded.export_arrow_rows().unwrap();
        let restored_orbs = loaded.export_orb_rows().unwrap();
        assert_eq!(restored_arrows.len(), 3);
        assert_eq!(restored_orbs.len(), 2);
        for (before, after) in source_arrows.iter().zip(restored_arrows.iter()) {
            assert_eq!(before.class, after.class);
            assert_eq!(before.velocity, after.velocity);
            assert_eq!(
                before.envelope, after.envelope,
                "the arrow row must come back byte-exact, flight state included"
            );
        }
        for (before, after) in source_orbs.iter().zip(restored_orbs.iter()) {
            assert_eq!(before.amount, after.amount);
            assert_eq!(
                before.envelope, after.envelope,
                "the orb tuple must come back byte-exact, despawn age included"
            );
        }
        fs::remove_dir_all(root).unwrap();
    }

    /// docs/71: forged arrow/orb rows are refused inside `decode_chunk` —
    /// before any publish — so `Restored.arrows` / `Restored.orbs` stay
    /// empty and the sidecar is never touched, exactly like Mobs in docs/69.
    #[test]
    fn forged_arrow_and_orb_rows_refuse_before_publish() {
        use crate::mobs::{test_arrow_export_row, test_orb_export_row};
        let reforge = |encoded: &fastnbt::Value, changes: Vec<(&str, fastnbt::Value)>| {
            let fastnbt::Value::Compound(fields) = encoded else {
                panic!("encoder must produce a compound")
            };
            let mut map = fields.clone();
            for (key, value) in changes {
                map.insert(key.to_string(), value);
            }
            fastnbt::Value::Compound(map)
        };

        // An expired arrow (the 100-tick despawn age smuggled back to life)
        // refuses inside decode_chunk even though its projection agrees.
        let row = test_arrow_export_row(500_100, 3.5, 90.0, 4.5, [0.4, -0.1, 0.2]);
        let mut json: serde_json::Value = serde_json::from_str(&row.envelope).unwrap();
        json["a"]["age"] = serde_json::Value::from(100_i64);
        let forged = reforge(
            &crate::snapshot_entities::encode_arrow(&row).unwrap(),
            vec![(
                "IRW1",
                fastnbt::Value::String(serde_json::to_string(&json).unwrap()),
            )],
        );
        let nbt = chunk_with_entities(0, 0, &[forged]);
        let mut world = World::new();
        let mut restored = Restored::default();
        let err = decode_chunk(&mut world, &mut restored, &nbt, 0, 0).unwrap_err();
        assert!(err.to_string().contains("identity invalid"), "{err}");
        assert!(restored.arrows.is_empty());

        // A vanilla projection whose Short `Value` disagrees with the
        // envelope amount refuses too: the shown orb and the stored orb
        // can never diverge.
        let orb_row = test_orb_export_row(500_200, 3.5, 90.0, 4.5, 5, 3);
        let mismatched = reforge(
            &crate::snapshot_entities::encode_orb(&orb_row).unwrap(),
            vec![("Value", fastnbt::Value::Short(6))],
        );
        let nbt = chunk_with_entities(0, 0, &[mismatched]);
        let mut world = World::new();
        let mut restored = Restored::default();
        let err = decode_chunk(&mut world, &mut restored, &nbt, 0, 0).unwrap_err();
        assert!(err.to_string().contains("Value disagrees"), "{err}");
        assert!(restored.orbs.is_empty());
    }

    #[test]
    fn foreign_vanilla_entities_stay_fail_closed_in_decode() {
        // A vanilla-shaped dropped-item compound with no IRW1 envelope is
        // exactly what a foreign world carries: it must never import.
        let vanilla = fastnbt::Value::Compound(
            [
                ("id".to_string(), fastnbt::Value::String("Item".to_string())),
                (
                    "Pos".to_string(),
                    fastnbt::Value::List(vec![
                        fastnbt::Value::Double(3.5),
                        fastnbt::Value::Double(64.5),
                        fastnbt::Value::Double(1.5),
                    ]),
                ),
                ("Age".to_string(), fastnbt::Value::Short(12)),
            ]
            .into_iter()
            .collect::<std::collections::HashMap<_, _>>(),
        );
        let nbt = chunk_with_entities(0, 0, &[vanilla]);
        let mut world = World::new();
        let mut restored = Restored::default();
        let err = decode_chunk(&mut world, &mut restored, &nbt, 0, 0).unwrap_err();
        assert!(err.to_string().contains("IRW1"), "{err}");
        assert!(restored.drops.is_empty());

        // The same holds for vanilla hanging compounds (docs/66): a real
        // 1.7.10 Painting carries id/Pos/Direction/Motive and no envelope,
        // exactly what a foreign world exports.
        let painting = fastnbt::Value::Compound(
            [
                (
                    "id".to_string(),
                    fastnbt::Value::String("Painting".to_string()),
                ),
                (
                    "Pos".to_string(),
                    fastnbt::Value::List(vec![
                        fastnbt::Value::Double(1.5),
                        fastnbt::Value::Double(64.5),
                        fastnbt::Value::Double(2.5),
                    ]),
                ),
                ("Direction".to_string(), fastnbt::Value::Int(0)),
                (
                    "Motive".to_string(),
                    fastnbt::Value::String("Graham".to_string()),
                ),
            ]
            .into_iter()
            .collect::<std::collections::HashMap<_, _>>(),
        );
        let nbt = chunk_with_entities(0, 0, &[painting]);
        let mut world = World::new();
        let mut restored = Restored::default();
        let err = decode_chunk(&mut world, &mut restored, &nbt, 0, 0).unwrap_err();
        assert!(err.to_string().contains("IRW1"), "{err}");
        assert!(restored.hangings.is_empty());

        // Track C4x (docs/68): a real 1.7.10 Boat compound (and a vanilla
        // MinecartChest) carry the ordinary keys but no envelope, exactly
        // like every other foreign-world entity: refused whole.
        let boat = fastnbt::Value::Compound(
            [
                ("id".to_string(), fastnbt::Value::String("Boat".to_string())),
                (
                    "Pos".to_string(),
                    fastnbt::Value::List(vec![
                        fastnbt::Value::Double(2.5),
                        fastnbt::Value::Double(64.45),
                        fastnbt::Value::Double(1.5),
                    ]),
                ),
                (
                    "Rotation".to_string(),
                    fastnbt::Value::List(vec![
                        fastnbt::Value::Float(0.0),
                        fastnbt::Value::Float(0.0),
                    ]),
                ),
            ]
            .into_iter()
            .collect::<std::collections::HashMap<_, _>>(),
        );
        let nbt = chunk_with_entities(0, 0, &[boat]);
        let mut world = World::new();
        let mut restored = Restored::default();
        let err = decode_chunk(&mut world, &mut restored, &nbt, 0, 0).unwrap_err();
        assert!(err.to_string().contains("IRW1"), "{err}");
        assert!(restored.boats.is_empty());
        let minecart = fastnbt::Value::Compound(
            [
                (
                    "id".to_string(),
                    fastnbt::Value::String("MinecartChest".to_string()),
                ),
                (
                    "Pos".to_string(),
                    fastnbt::Value::List(vec![
                        fastnbt::Value::Double(0.5),
                        fastnbt::Value::Double(65.5),
                        fastnbt::Value::Double(0.5),
                    ]),
                ),
            ]
            .into_iter()
            .collect::<std::collections::HashMap<_, _>>(),
        );
        let nbt = chunk_with_entities(0, 0, &[minecart]);
        let mut world = World::new();
        let mut restored = Restored::default();
        let err = decode_chunk(&mut world, &mut restored, &nbt, 0, 0).unwrap_err();
        assert!(err.to_string().contains("IRW1"), "{err}");
        assert!(restored.carts.is_empty());

        // Track C4x-3 (docs/69): a real 1.7.10 Zombie and EntityHorse —
        // full living-entity keys, no envelope — are exactly what a foreign
        // world carries, and refuse whole like every other foreign entity.
        for class in ["Zombie", "EntityHorse"] {
            let mob = fastnbt::Value::Compound(
                [
                    ("id".to_string(), fastnbt::Value::String(class.to_string())),
                    (
                        "Pos".to_string(),
                        fastnbt::Value::List(vec![
                            fastnbt::Value::Double(1.5),
                            fastnbt::Value::Double(90.0),
                            fastnbt::Value::Double(1.5),
                        ]),
                    ),
                    (
                        "Motion".to_string(),
                        fastnbt::Value::List(vec![
                            fastnbt::Value::Double(0.0),
                            fastnbt::Value::Double(0.0),
                            fastnbt::Value::Double(0.0),
                        ]),
                    ),
                    ("Health".to_string(), fastnbt::Value::Float(20.0)),
                ]
                .into_iter()
                .collect::<std::collections::HashMap<_, _>>(),
            );
            let nbt = chunk_with_entities(0, 0, &[mob]);
            let mut world = World::new();
            let mut restored = Restored::default();
            let err = decode_chunk(&mut world, &mut restored, &nbt, 0, 0).unwrap_err();
            assert!(err.to_string().contains("IRW1"), "{err}");
            assert!(restored.mobs.is_empty());
        }

        // The same position with a genuine envelope decodes cleanly.
        let item = crate::ground_items::GroundItem {
            id: 1_000_000_001,
            position: [3 * 32 + 16, 65 * 32 + 16, 32 + 16],
            stack: stack(280, 12),
        };
        let nbt = chunk_with_entities(
            0,
            0,
            &[crate::snapshot_entities::encode_drop(&item).unwrap()],
        );
        let mut world = World::new();
        let mut restored = Restored::default();
        decode_chunk(&mut world, &mut restored, &nbt, 0, 0).unwrap();
        assert_eq!(restored.drops, vec![item]);
    }

    /// NEXT-166 / #1149: distinct, parseable region filenames can refer
    /// to the same 32x32 chunk-coordinate range. Reject such aliases before
    /// importing any data, without publishing even a staging destination.
    #[test]
    fn duplicate_anvil_region_coordinates_abort_without_mutating_source() {
        let root = std::env::temp_dir().join(format!(
            "ir1710-anvil-duplicate-region-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let snap = root.join("snapshot");
        export(&World::new(), &snap).unwrap();
        let original = snap.join("region/r.0.0.mca");
        let alias = snap.join("region/r.00.0.mca");
        fs::copy(&original, &alias).unwrap();
        let original_bytes = fs::read(&original).unwrap();
        let alias_bytes = fs::read(&alias).unwrap();
        let level_bytes = fs::read(snap.join("level.dat")).unwrap();
        let destination = root.join("recovered.irw");

        let err = import(&snap, &destination).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
        assert!(
            err.to_string()
                .contains("duplicate Anvil region coordinates (0, 0)"),
            "{err}"
        );
        assert!(!destination.exists());
        assert!(!destination.with_extension("importing").exists());
        assert_eq!(fs::read(&original).unwrap(), original_bytes);
        assert_eq!(fs::read(&alias).unwrap(), alias_bytes);
        assert_eq!(fs::read(snap.join("level.dat")).unwrap(), level_bytes);

        // The same input becomes importable after the duplicate alias is
        // removed. The canonical source and its other regions stay intact.
        fs::remove_file(alias).unwrap();
        assert!(import(&snap, &destination).is_ok());
        assert!(destination.exists());
        assert_eq!(fs::read(&original).unwrap(), original_bytes);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn invalid_region_must_not_create_target() {
        let root = std::env::temp_dir().join(format!("ir1710-anvil-tamper-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let snap = root.join("snapshot");
        export(&World::new(), &snap).unwrap();
        let region = snap.join("region/r.0.0.mca");
        let mut content = fs::read(&region).unwrap();
        content[0] = 255; // Offset points beyond region's end.
        fs::write(&region, content).unwrap();
        let dest = root.join("recovered.irw");
        assert!(import(&snap, &dest).is_err());
        assert!(!dest.exists());
        fs::remove_dir_all(root).unwrap();
    }

    /// ADD-070 / #495: source immutability across failed migrations. An
    /// incomplete input, an unwritable destination (capacity modelled by an
    /// occupied target) and an interrupted publish (a leftover
    /// `*.importing` staging file) must each abort while every snapshot byte
    /// stays identical, and the migration must stay retryable once the
    /// operator has cleared the cause.
    #[test]
    fn failed_migrations_keep_the_source_intact_and_retriable() {
        fn fingerprint_tree(root: &Path) -> u64 {
            let mut files = Vec::new();
            let mut stack = vec![root.to_path_buf()];
            while let Some(dir) = stack.pop() {
                for entry in fs::read_dir(&dir).unwrap() {
                    let entry = entry.unwrap();
                    let path = entry.path();
                    if path.is_dir() {
                        stack.push(path);
                    } else {
                        files.push(path);
                    }
                }
            }
            files.sort();
            let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
            for path in files {
                for byte in path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .as_bytes()
                {
                    hash = (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3);
                }
                for byte in fs::read(&path).unwrap() {
                    hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
                }
            }
            hash
        }
        let root = std::env::temp_dir().join(format!(
            "ir1710-anvil-import-immutable-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let snap = root.join("snapshot");
        export(&World::new(), &snap).unwrap();
        let baseline = fingerprint_tree(&snap);

        // (1) Incomplete input: a region truncated mid-write aborts the
        // migration and moves no snapshot byte. The baseline is taken
        // *after* the injection so only importer-caused changes are caught.
        let region = snap.join("region/r.0.0.mca");
        let original = fs::read(&region).unwrap();
        fs::write(&region, &original[..4096]).unwrap();
        let hostile = fingerprint_tree(&snap);
        let first = root.join("first.irw");
        assert!(import(&snap, &first).is_err());
        assert!(!first.exists());
        assert_eq!(
            fingerprint_tree(&snap),
            hostile,
            "the truncated input must stay exactly as delivered"
        );
        fs::write(&region, &original).unwrap();
        assert!(import(&snap, &first).is_ok(), "repaired input must import");
        // The importer publishes only the destination: even a successful
        // migration leaves the snapshot fingerprint at its exported value.
        assert_eq!(fingerprint_tree(&snap), baseline);

        // (2) Capacity shortage modelled by an occupied destination: the
        // import refuses the target without touching it or the snapshot.
        let blocked = root.join("blocked.irw");
        fs::write(&blocked, b"not-an-irw-file").unwrap();
        assert!(import(&snap, &blocked).is_err());
        assert_eq!(fs::read(&blocked).unwrap(), b"not-an-irw-file");
        assert_eq!(fingerprint_tree(&snap), baseline);

        // (3) Crash mid-migration: an interrupted save_new leaves exactly
        // one *.importing staging file and never the final target. The next
        // import must refuse to overwrite that staging file; after the
        // operator clears it the retry completes and the world loads.
        let third = root.join("third.irw");
        let staging = third.with_extension("importing");
        fs::write(&staging, b"partial-publish").unwrap();
        assert!(import(&snap, &third).is_err());
        assert!(staging.exists(), "an import must never overwrite staging");
        assert!(!third.exists());
        assert_eq!(fingerprint_tree(&snap), baseline);
        fs::remove_file(&staging).unwrap();
        assert!(import(&snap, &third).is_ok());
        assert_eq!(World::load(&third).unwrap().get(1, 64, 1), 0);
        fs::remove_dir_all(root).unwrap();
    }
}
