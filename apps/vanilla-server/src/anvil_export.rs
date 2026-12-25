//! Export a snapshot of IRW1 sparse flat-world blocks to Minecraft 1.7.10
//! Anvil .mca regions. This never modifies or overwrites the IRW1 source.
//! Uses independently licensed MIT / Apache-2.0 fastnbt and MIT fastanvil.
use crate::world::{World, VIEW_DISTANCE};
use fastanvil::Region;
use fastnbt::{ByteArray, IntArray};
use flate2::{write::GzEncoder, Compression};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::{self, Seek, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_EXPORT_CHUNKS: usize = 256;
/// Vanilla's redstone-ish scheduling priority (`pt`) for the snapshot
/// `TileTicks` the timer ledger is written with (docs/61). Foreign readers
/// order these updates like any other redstone tick.
const SNAPSHOT_TICK_PRIORITY: i32 = 4;

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}
fn wrap(error: impl std::fmt::Display) -> io::Error {
    io::Error::other(error.to_string())
}
fn signed_bytes(bytes: Vec<u8>) -> ByteArray {
    ByteArray::new(bytes.into_iter().map(|byte| byte as i8).collect())
}

#[derive(Serialize)]
struct AnvilRoot {
    #[serde(rename = "Level")]
    level: AnvilLevel,
}
#[derive(Serialize)]
struct AnvilLevel {
    #[serde(rename = "xPos")]
    x: i32,
    #[serde(rename = "zPos")]
    z: i32,
    #[serde(rename = "LastUpdate")]
    last_update: i64,
    #[serde(rename = "TerrainPopulated")]
    terrain_populated: i8,
    #[serde(rename = "LightPopulated")]
    light_populated: i8,
    #[serde(rename = "InhabitedTime")]
    inhabited_time: i64,
    #[serde(rename = "Biomes")]
    biomes: ByteArray,
    #[serde(rename = "HeightMap")]
    height_map: IntArray,
    #[serde(rename = "Sections")]
    sections: Vec<AnvilSection>,
    #[serde(rename = "Entities")]
    entities: Vec<fastnbt::Value>,
    #[serde(rename = "TileTicks")]
    tile_ticks: Vec<fastnbt::Value>,
    #[serde(rename = "TileEntities")]
    tile_entities: Vec<fastnbt::Value>,
}
#[derive(Serialize)]
struct AnvilSection {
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
struct LevelDat {
    #[serde(rename = "Data")]
    data: LevelInfo,
}
#[derive(Serialize)]
struct LevelInfo {
    #[serde(rename = "LevelName")]
    name: String,
    #[serde(rename = "GameType")]
    game_type: i32,
    #[serde(rename = "version")]
    anvil_version: i32,
    #[serde(rename = "RandomSeed")]
    random_seed: i64,
    #[serde(rename = "generatorName")]
    generator: String,
    #[serde(rename = "generatorVersion")]
    generator_version: i32,
    #[serde(rename = "MapFeatures")]
    map_features: i8,
    #[serde(rename = "SpawnX")]
    spawn_x: i32,
    #[serde(rename = "SpawnY")]
    spawn_y: i32,
    #[serde(rename = "SpawnZ")]
    spawn_z: i32,
    #[serde(rename = "Time")]
    time: i64,
    #[serde(rename = "DayTime")]
    day_time: i64,
    #[serde(rename = "allowCommands")]
    allow_commands: i8,
    #[serde(rename = "initialized")]
    initialized: i8,
}

/// Project IRW4 spawner blocks to vanilla 1.7.10 "MobSpawner"
/// TileEntities. The native IRW world remains authoritative; this is an
/// offline snapshot, not live TileEntity persistence or a saved cooldown.
/// Coordinates whose projection already exists as a preserved-override tile
/// (loaded from the mob snapshot) are skipped so no duplicate is emitted.
fn spawner_tile_entities(
    world: &World,
    cx: i32,
    cz: i32,
    overridden: &BTreeSet<(i32, i32, i32)>,
) -> io::Result<Vec<fastnbt::Value>> {
    let mut output = Vec::new();
    for (x, y, z) in world.spawners_in_chunk(cx, cz) {
        if overridden.contains(&(x, y, z)) {
            continue;
        }
        let mut extra = BTreeMap::new();
        extra.insert(
            "EntityId".to_owned(),
            fastnbt::Value::String(crate::mobs::dungeon_spawner_entity_id(x, y, z).to_owned()),
        );
        for (field, value) in [
            ("Delay", 20),
            ("MinSpawnDelay", 200),
            ("MaxSpawnDelay", 800),
            ("SpawnCount", 4),
            ("MaxNearbyEntities", 6),
            ("RequiredPlayerRange", 16),
            ("SpawnRange", 4),
        ] {
            extra.insert(field.to_owned(), fastnbt::Value::Short(value));
        }
        let tile = crate::legacy_inventory_nbt::TileEntity {
            id: "MobSpawner".to_owned(),
            x,
            y,
            z,
            items: None,
            extra,
        };
        let encoded = fastnbt::to_bytes(&tile).map_err(wrap)?;
        output.push(fastnbt::from_bytes(&encoded).map_err(wrap)?);
    }
    Ok(output)
}

/// Positions of `MobSpawner` tiles that came from a preserved override, so
/// the derived projection does not duplicate them.
fn spawner_override_positions(tiles: &[fastnbt::Value]) -> BTreeSet<(i32, i32, i32)> {
    tiles
        .iter()
        .filter_map(|value| {
            let fastnbt::Value::Compound(fields) = value else {
                return None;
            };
            if !matches!(fields.get("id"), Some(fastnbt::Value::String(id)) if id == "MobSpawner") {
                return None;
            }
            let coord = |name: &str| match fields.get(name) {
                Some(fastnbt::Value::Int(value)) => Some(*value),
                _ => None,
            };
            Some((coord("x")?, coord("y")?, coord("z")?))
        })
        .collect()
}

/// The X-4 timer ledger (docs/59) written as vanilla `TileTicks` for this
/// server's own snapshot round trip (docs/61). `x`/`z` are chunk-local and
/// `y` absolute like vanilla; `t` carries the *remaining* ticks because the
/// exported level.dat fixes `Time` at 0, and `p` encodes the ledger class
/// through `TimerClass::snapshot_param`. Vanilla 1.7.10 `updateTick` for
/// every covered block family ignores `p` and re-reads metadata, so foreign
/// readers degrade these entries to harmless block re-checks while this
/// server's importer decodes them exactly. Entries whose block was removed
/// or replaced are skipped: the ledger must describe the written chunk.
fn snapshot_tile_ticks(world: &World, cx: i32, cz: i32) -> Vec<fastnbt::Value> {
    let base_x = cx * 16;
    let base_z = cz * 16;
    world
        .scheduled_timers()
        .into_iter()
        .filter(|entry| {
            entry.position.0 >= base_x
                && entry.position.0 < base_x + 16
                && entry.position.2 >= base_z
                && entry.position.2 < base_z + 16
        })
        .filter_map(|entry| {
            let id = world.get(
                entry.position.0,
                i32::from(entry.position.1),
                entry.position.2,
            ) >> 4;
            if id == 0 || !entry.class.block_family_ok(id) {
                return None;
            }
            let fields = HashMap::from([
                ("i".to_string(), fastnbt::Value::Int(i32::from(id))),
                (
                    "x".to_string(),
                    fastnbt::Value::Int(entry.position.0 - base_x),
                ),
                (
                    "y".to_string(),
                    fastnbt::Value::Int(i32::from(entry.position.1)),
                ),
                (
                    "z".to_string(),
                    fastnbt::Value::Int(entry.position.2 - base_z),
                ),
                (
                    "p".to_string(),
                    fastnbt::Value::Int(entry.class.snapshot_param()),
                ),
                (
                    "pt".to_string(),
                    fastnbt::Value::Int(SNAPSHOT_TICK_PRIORITY),
                ),
                (
                    "t".to_string(),
                    fastnbt::Value::Int(i32::try_from(entry.remaining.unwrap_or(1)).unwrap_or(160)),
                ),
            ]);
            Some(fastnbt::Value::Compound(fields))
        })
        .collect()
}

pub(crate) fn nbt_for_chunk(
    world: &World,
    cx: i32,
    cz: i32,
    tiles: &[fastnbt::Value],
    entities: &[fastnbt::Value],
) -> io::Result<Vec<u8>> {
    let mut sections = Vec::new();
    let base_x = cx * 16;
    let base_z = cz * 16;
    for section_y in 0..16i32 {
        let mut blocks = vec![0u8; 4096];
        let mut metadata = vec![0u8; 2048];
        let mut any_block = false;
        for dy in 0..16i32 {
            for z in 0..16i32 {
                for x in 0..16i32 {
                    let block = world.get(base_x + x, section_y * 16 + dy, base_z + z);
                    let idx = ((dy * 16 + z) * 16 + x) as usize;
                    blocks[idx] = (block >> 4) as u8;
                    metadata[idx / 2] |= ((block & 15) as u8) << ((idx % 2) * 4);
                    any_block |= block != 0;
                }
            }
        }
        if any_block {
            sections.push(AnvilSection {
                y: section_y as i8,
                blocks: signed_bytes(blocks),
                metadata: signed_bytes(metadata),
                block_light: signed_bytes(vec![0; 2048]),
                sky_light: signed_bytes(vec![255; 2048]),
            });
        }
    }
    let mut heights = vec![64i32; 256];
    for z in 0..16 {
        for x in 0..16 {
            let top = (0..256i32)
                .rev()
                .find(|&y| world.get(base_x + x, y, base_z + z) != 0)
                .map_or(0, |y| y + 1);
            heights[(z * 16 + x) as usize] = top;
        }
    }
    let root = AnvilRoot {
        level: AnvilLevel {
            x: cx,
            z: cz,
            last_update: 0,
            terrain_populated: 1,
            light_populated: 1,
            inhabited_time: 0,
            biomes: signed_bytes(vec![1; 256]),
            height_map: IntArray::new(heights),
            sections,
            entities: entities.to_vec(),
            tile_ticks: snapshot_tile_ticks(world, cx, cz),
            tile_entities: {
                let mut collected = tiles.to_vec();
                let overridden = spawner_override_positions(&collected);
                collected.extend(spawner_tile_entities(world, cx, cz, &overridden)?);
                crate::legacy_inventory_nbt::validate_tiles(&collected, Some((cx, cz)))?;
                collected
            },
        },
    };
    fastnbt::to_bytes(&root).map_err(wrap)
}

fn export_level_dat(directory: &Path) -> io::Result<()> {
    let content = LevelDat {
        data: LevelInfo {
            name: "IndustrialRust1710 Export".to_string(),
            game_type: 1,
            anvil_version: 19133,
            random_seed: 0,
            generator: "flat".to_string(),
            generator_version: 0,
            map_features: 0,
            spawn_x: 0,
            spawn_y: 65,
            spawn_z: 0,
            time: 0,
            day_time: 6000,
            allow_commands: 1,
            initialized: 1,
        },
    };
    let bytes = fastnbt::to_bytes(&content).map_err(wrap)?;
    let output = File::create(directory.join("level.dat"))?;
    let mut encoder = GzEncoder::new(output, Compression::default());
    encoder.write_all(&bytes)?;
    let file = encoder.finish()?;
    file.sync_all()
}

/// Writes into a private sibling directory and publishes it only once the
/// region files and level.dat are fully synchronized. The active IRW source
/// is never modified; this is still an offline snapshot, not live Anvil IO.
fn write_snapshot(
    world: &World,
    stage: &Path,
    chunks: &BTreeSet<(i32, i32)>,
    tiles: &crate::native_tile_export::TileColumns,
    entities: &EntityColumns,
) -> io::Result<()> {
    let regions_dir = stage.join("region");
    fs::create_dir(&regions_dir)?;
    let mut regions: BTreeMap<(i32, i32), Vec<(i32, i32)>> = BTreeMap::new();
    for &(cx, cz) in chunks {
        regions
            .entry((cx.div_euclid(32), cz.div_euclid(32)))
            .or_default()
            .push((cx, cz));
    }
    for ((rx, rz), columns) in regions {
        let filename = regions_dir.join(format!("r.{rx}.{rz}.mca"));
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(filename)?;
        let mut region = Region::create(file).map_err(wrap)?;
        for (cx, cz) in columns {
            let bytes = nbt_for_chunk(
                world,
                cx,
                cz,
                tiles.get(&(cx, cz)).map_or(&[], Vec::as_slice),
                entities.get(&(cx, cz)).map_or(&[], Vec::as_slice),
            )?;
            region
                .write_chunk(
                    cx.rem_euclid(32) as usize,
                    cz.rem_euclid(32) as usize,
                    &bytes,
                )
                .map_err(wrap)?;
        }
        let mut file = region.into_inner().map_err(wrap)?;
        let len = file.stream_position()?;
        file.set_len(len)?;
        file.sync_all()?;
    }
    export_level_dat(stage)?;
    #[cfg(unix)]
    {
        // File sync alone does not persist the new region directory entries
        // across a power failure.
        File::open(&regions_dir)?.sync_all()?;
        File::open(stage)?.sync_all()?;
    }
    Ok(())
}

/// Exports only spawn 5x5 and changed chunk columns, never an unbounded map.
/// The destination must not exist. Failed serialization cleans up the private
/// staging tree rather than exposing a partially written Minecraft world.
#[cfg(test)]
pub fn export(world: &World, dest: &Path) -> io::Result<usize> {
    export_tiles(world, dest, &Default::default(), &Default::default())
}

/// Offline exported worlds include persisted native container slots when
/// requested by the CLI; ordinary test exports remain side-effect free.
/// Track C4b/C4x (docs/63, docs/66, docs/68) additionally projects this
/// server's persisted ground drops, hanging entities and vehicle registries
/// (`.boats.json` / `.minecarts.json`) into the chunks' `Entities` lists as
/// enveloped vanilla compounds; the source directory is the live world.
pub fn export_with_storage(world: &World, dest: &Path, source: &Path) -> io::Result<usize> {
    let tiles = crate::native_tile_export::load(world, source)?;
    export_tiles(world, dest, &tiles, &entity_columns(world, source)?)
}

/// Per-chunk `Entities` lists built from the live sidecar stores.
/// `GroundItems::load` / `Hangings::load` / `Boats::load` / `Minecarts::load`
/// on a missing file yield the empty store, so worlds without entities
/// export exactly as before.
type EntityColumns = std::collections::BTreeMap<(i32, i32), Vec<fastnbt::Value>>;

fn entity_columns(world: &World, source: &Path) -> io::Result<EntityColumns> {
    let mut columns = drop_columns(source)?;
    let hangings = crate::hanging::Hangings::load(&crate::hanging::Hangings::location(source))?;
    for entity in hangings.iter() {
        let at = entity.anchor();
        let column = (at[0].div_euclid(16), at[2].div_euclid(16));
        columns
            .entry(column)
            .or_default()
            .push(crate::snapshot_entities::encode_hanging(entity)?);
    }
    // Footprints and supporting walls may sit in columns that hold neither
    // an edit nor an anchor (a wall behind a chunk-edge painting). Pull the
    // whole set in as (possibly empty) columns so the importer can verify
    // every restored entity against real blocks.
    for column in hangings.required_columns() {
        columns.entry(column).or_default();
    }
    // Track C4x (docs/68): vehicles occupy a single cell, and their
    // supporting block (the water cell under a hull, the rail cell under a
    // cart) always sits in the entity's own column, so no extra columns are
    // required beyond the entity anchor itself. `rows()` re-runs each
    // store's snapshot validation, so a malformed live sidecar can never
    // reach a region file.
    let boats = crate::vehicles::Boats::load(&crate::vehicles::Boats::location(source), 0)?;
    for row in boats.rows()? {
        let column = (
            (row.position.x.floor() as i32).div_euclid(16),
            (row.position.z.floor() as i32).div_euclid(16),
        );
        columns
            .entry(column)
            .or_default()
            .push(crate::snapshot_entities::encode_boat(&row)?);
    }
    let carts =
        crate::minecarts::Minecarts::load(&crate::minecarts::Minecarts::location(source), 0)?;
    for row in carts.rows()? {
        let column = (
            (row.position.x.floor() as i32).div_euclid(16),
            (row.position.z.floor() as i32).div_euclid(16),
        );
        columns
            .entry(column)
            .or_default()
            .push(crate::snapshot_entities::encode_minecart(&row)?);
    }
    // Track C4x-3 (docs/69): persisted Mobs project the same way. Loading
    // through `Mobs::load_or_new` re-runs the store's full snapshot contract
    // (identity, ID space, per-row bounds), so a malformed live
    // `.mobs.json` can never reach a region file; a row whose envelope
    // exceeds the shared bound refuses the whole export rather than
    // dropping the Mob. Mobs occupy a single cell, so no extra columns are
    // required, and `load_or_new`'s seed/dimension gate means a sidecar
    // from another world fails the export fail-closed.
    let mobs = crate::mobs::Mobs::load_or_new(world, true, 1, &source.with_extension("mobs.json"))?;
    for row in mobs.export_entity_rows()? {
        let column = (
            (row.position.x.floor() as i32).div_euclid(16),
            (row.position.z.floor() as i32).div_euclid(16),
        );
        columns
            .entry(column)
            .or_default()
            .push(crate::snapshot_entities::encode_mob(&row)?);
    }
    // Track C4x-4 (docs/71): the same store's arrow and XP-orb maps project
    // through the same load, so `load_or_new`'s contract covers them too —
    // including the arrow age/velocity bounds and the orb amount bound the
    // 1.7.10 Short `Value` projection requires. Both occupy a single cell
    // like Mobs, so no supporting columns are required.
    for row in mobs.export_arrow_rows()? {
        let column = (
            (row.position.x.floor() as i32).div_euclid(16),
            (row.position.z.floor() as i32).div_euclid(16),
        );
        columns
            .entry(column)
            .or_default()
            .push(crate::snapshot_entities::encode_arrow(&row)?);
    }
    for row in mobs.export_orb_rows()? {
        let column = (
            (row.position.x.floor() as i32).div_euclid(16),
            (row.position.z.floor() as i32).div_euclid(16),
        );
        columns
            .entry(column)
            .or_default()
            .push(crate::snapshot_entities::encode_orb(&row)?);
    }
    Ok(columns)
}

fn drop_columns(source: &Path) -> io::Result<EntityColumns> {
    let drops = crate::ground_items::GroundItems::load(
        &crate::ground_items::GroundItems::location(source),
    )?;
    let mut columns: EntityColumns = std::collections::BTreeMap::new();
    for item in drops.items() {
        let column = (
            item.position[0].div_euclid(32).div_euclid(16),
            item.position[2].div_euclid(32).div_euclid(16),
        );
        columns
            .entry(column)
            .or_default()
            .push(crate::snapshot_entities::encode_drop(item)?);
    }
    Ok(columns)
}

fn export_tiles(
    world: &World,
    dest: &Path,
    tiles: &crate::native_tile_export::TileColumns,
    entities: &EntityColumns,
) -> io::Result<usize> {
    let mut chunks: BTreeSet<(i32, i32)> = world.edited_chunks();
    for z in -VIEW_DISTANCE..=VIEW_DISTANCE {
        for x in -VIEW_DISTANCE..=VIEW_DISTANCE {
            chunks.insert((x, z));
        }
    }
    chunks.extend(tiles.keys().copied());
    chunks.extend(entities.keys().copied());
    if chunks.len() > MAX_EXPORT_CHUNKS {
        return Err(invalid("Anvil snapshot exceeds 256 chunk limit"));
    }
    match fs::symlink_metadata(dest) {
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "destination Minecraft world already exists",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let parent = dest
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let basename = dest
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| invalid("Anvil destination must have a name"))?;
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(wrap)?
        .as_nanos();
    let stage = parent.join(format!(
        ".{basename}.ir-export-{}-{nonce}",
        std::process::id()
    ));
    fs::create_dir(&stage)?;
    let result = (|| {
        write_snapshot(world, &stage, &chunks, tiles, entities)?;
        // Do not rename over a world that appeared during export. The check
        // prevents accidental overwrite during normal operation; concurrent
        // uncooperative directory creation still requires external locking.
        match fs::symlink_metadata(dest) {
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "destination Minecraft world appeared during export",
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        fs::rename(&stage, dest)?;
        #[cfg(unix)]
        File::open(parent)?.sync_all()?;
        Ok(chunks.len())
    })();
    if result.is_err() {
        // A crash may leave a hidden staging directory. Such directories are
        // never loaded as worlds, and ordinary errors clean up immediately.
        let _ = fs::remove_dir_all(&stage);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Deserialize)]
    struct ParsedRoot {
        #[serde(rename = "Level")]
        level: ParsedLevel,
    }
    #[derive(Deserialize)]
    struct ParsedLevel {
        #[serde(rename = "xPos")]
        x: i32,
        #[serde(rename = "zPos")]
        z: i32,
        #[serde(rename = "Sections")]
        sections: Vec<ParsedSection>,
        #[serde(rename = "HeightMap")]
        height_map: IntArray,
    }
    #[derive(Deserialize)]
    struct ParsedSection {
        #[serde(rename = "Y")]
        y: i8,
        #[serde(rename = "Blocks")]
        blocks: ByteArray,
        #[serde(rename = "Data")]
        metadata: ByteArray,
    }

    #[test]
    fn generated_spawners_project_valid_1710_nbt_without_orphans() {
        use crate::dimensions::Dimension;
        use crate::legacy_inventory_nbt::TileEntity;
        let seed = 42;
        let mut world = World::expanded(seed, Dimension::Overworld);
        let (x, y, z) = crate::worldgen::dungeon_spawner_in_cell(seed, -1, 0);
        let (cx, cz) = (x.div_euclid(16), z.div_euclid(16));
        let tiles = spawner_tile_entities(&world, cx, cz, &BTreeSet::new()).unwrap();
        assert_eq!(tiles.len(), 1);
        crate::legacy_inventory_nbt::validate_tiles(&tiles, Some((cx, cz))).unwrap();
        let tile: TileEntity = fastnbt::from_bytes(&fastnbt::to_bytes(&tiles[0]).unwrap()).unwrap();
        assert_eq!(tile.id, "MobSpawner");
        assert_eq!((tile.x, tile.y, tile.z), (x, y, z));
        assert_eq!(
            tile.extra["EntityId"],
            fastnbt::Value::String(crate::mobs::dungeon_spawner_entity_id(x, y, z).to_owned())
        );
        assert_eq!(tile.extra["Delay"], fastnbt::Value::Short(20));
        assert_eq!(tile.extra["RequiredPlayerRange"], fastnbt::Value::Short(16));

        // A player breaking a generated dungeon spawner must not resurrect
        // its tile entity when the Anvil snapshot is created.
        world.import_block(x, y, z, 0).unwrap();
        assert!(spawner_tile_entities(&world, cx, cz, &BTreeSet::new())
            .unwrap()
            .is_empty());

        // Explicitly placed spawners work for old flat worlds as well.
        let mut flat = World::new();
        flat.import_block(-1, 81, -1, 52 << 4).unwrap();
        assert_eq!(
            spawner_tile_entities(&flat, -1, -1, &BTreeSet::new())
                .unwrap()
                .len(),
            1
        );
        assert!(spawner_tile_entities(&flat, 0, 0, &BTreeSet::new())
            .unwrap()
            .is_empty());
    }

    #[test]
    fn exports_four_persisted_container_tiles_with_items_and_legacy_timers() {
        use crate::brewing::{Brewer, Brewers};
        use crate::chests::{Chests, CHEST_SLOTS};
        use crate::furnaces::{Furnace, Furnaces};
        use crate::hoppers::{Hoppers, HOPPER_SLOTS};
        use crate::inventory::Stack;
        use crate::legacy_inventory_nbt::TileEntity;

        let base = std::env::temp_dir().join(format!(
            "industrial-anvil-native-tiles-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir(&base).unwrap();
        let source = base.join("flat.irw");
        let dest = base.join("snapshot");
        let mut world = World::new();
        for (x, block) in [(1, 54u16), (2, 61), (3, 154), (4, 117)] {
            world
                .update_and_save(&source, x, 64, 1, block << 4)
                .unwrap();
        }
        let stack = Stack {
            id: 4,
            count: 7,
            damage: 0,
            nbt: None,
        };
        let mut chest_slots = [None; CHEST_SLOTS];
        chest_slots[26] = Some(stack);
        let chests = Chests::default()
            .staged_update((1, 64, 1), chest_slots)
            .unwrap();
        fs::write(Chests::location(&source), chests.encoded().unwrap()).unwrap();

        let furnace = Furnace {
            slots: [Some(stack), None, None],
            burn_left: 50,
            burn_total: 100,
            cook: 10,
        };
        let furnaces = Furnaces::default()
            .staged_update((2, 64, 1), furnace)
            .unwrap();
        fs::write(Furnaces::location(&source), furnaces.encoded().unwrap()).unwrap();

        let mut hopper_slots = [None; HOPPER_SLOTS];
        hopper_slots[4] = Some(stack);
        let hoppers = Hoppers::default()
            .staged_update((3, 64, 1), hopper_slots)
            .unwrap();
        fs::write(Hoppers::location(&source), hoppers.encoded().unwrap()).unwrap();

        let brewer = Brewer {
            slots: [
                Some(Stack {
                    id: 373,
                    count: 1,
                    damage: 0,
                    nbt: None,
                }),
                None,
                None,
                None,
            ],
            brew_time: 5,
            ..Brewer::default()
        };
        let brewers = Brewers::default()
            .staged_update((4, 64, 1), brewer)
            .unwrap();
        fs::write(Brewers::location(&source), brewers.encoded().unwrap()).unwrap();

        let world_before = fs::read(&source).unwrap();
        assert_eq!(export_with_storage(&world, &dest, &source).unwrap(), 25);
        assert_eq!(fs::read(&source).unwrap(), world_before);
        let file = File::open(dest.join("region/r.0.0.mca")).unwrap();
        let mut region = Region::from_stream(file).unwrap();
        let raw = region.read_chunk(0, 0).unwrap().unwrap();
        let parsed = crate::legacy_nbt::parse_chunk(&raw, 0, 0).unwrap();
        let mut tiles = BTreeMap::new();
        for value in &parsed.level.tile_entities {
            let decoded: TileEntity =
                fastnbt::from_bytes(&fastnbt::to_bytes(value).unwrap()).unwrap();
            tiles.insert(decoded.x, decoded);
        }
        assert_eq!(tiles.len(), 4);
        for (x, name, slot, item_id, count) in [
            (1, "Chest", 26i8, 4, 7),
            (2, "Furnace", 0, 4, 7),
            (3, "Hopper", 4, 4, 7),
            (4, "Cauldron", 0, 373, 1),
        ] {
            let tile = &tiles[&x];
            assert_eq!(tile.id, name);
            let items = tile.items.as_ref().unwrap();
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].slot, slot);
            assert_eq!(items[0].id, item_id);
            assert_eq!(items[0].count, count);
        }
        assert_eq!(tiles[&2].extra["BurnTime"], fastnbt::Value::Short(50));
        assert_eq!(tiles[&2].extra["CookTime"], fastnbt::Value::Short(10));
        assert_eq!(tiles[&4].extra["BrewTime"], fastnbt::Value::Short(5));
        fs::remove_dir_all(base).unwrap();
    }

    /// Track C4a (docs/61): the exporter writes the live timer ledger as
    /// vanilla-shaped `TileTicks` entries - chunk-local x/z, absolute y,
    /// the remaining countdown in `t`, the class parameter in `p` and the
    /// redstone priority in `pt` - so the legacy reader sees a real
    /// scheduled-tick list.
    #[test]
    fn timer_ledger_is_written_as_chunk_tile_ticks() {
        let base = std::env::temp_dir().join(format!(
            "ir1710-export-ticks-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let source = base.join("world.irw");
        let mut world = World::new();
        world
            .update_and_save(&source, 1, 64, 1, (77 << 4) | 8)
            .unwrap();
        world
            .update_and_save(&source, 2, 64, 1, (93 << 4) | 1)
            .unwrap();
        world.stage_scheduled_timer(crate::world::ScheduledTimer {
            position: (1, 64, 1),
            class: crate::world::TimerClass::ButtonRelease,
            remaining: Some(12),
        });
        world.stage_scheduled_timer(crate::world::ScheduledTimer {
            position: (2, 64, 1),
            class: crate::world::TimerClass::Repeater { pending: false },
            remaining: Some(3),
        });
        // A ledger entry whose block is gone must not be written.
        world.stage_scheduled_timer(crate::world::ScheduledTimer {
            position: (3, 64, 1),
            class: crate::world::TimerClass::ButtonRelease,
            remaining: Some(5),
        });
        let dest = base.join("snap");
        assert!(export(&world, &dest).is_ok());
        let mut region =
            Region::from_stream(File::open(dest.join("region/r.0.0.mca")).unwrap()).unwrap();
        let raw = region.read_chunk(0, 0).unwrap().unwrap();
        let parsed = crate::legacy_nbt::parse_chunk(&raw, 0, 0).unwrap();
        assert_eq!(
            parsed.level.tile_ticks.len(),
            2,
            "stale entry must be dropped"
        );
        let int = |entry: &fastnbt::Value, name: &str| match entry {
            fastnbt::Value::Compound(fields) => match fields.get(name) {
                Some(fastnbt::Value::Int(value)) => *value,
                other => panic!("missing Int {name}: {other:?}"),
            },
            other => panic!("not a compound: {other:?}"),
        };
        for (i, x, p, t) in [(77, 1, 0, 12), (93, 2, 32, 3)] {
            let found = parsed
                .level
                .tile_ticks
                .iter()
                .find(|e| int(e, "i") == i)
                .unwrap_or_else(|| panic!("missing TileTicks entry for block {i}"));
            assert_eq!(int(found, "x"), x);
            assert_eq!(int(found, "y"), 64);
            assert_eq!(int(found, "z"), 1);
            assert_eq!(int(found, "p"), p);
            assert_eq!(int(found, "pt"), 4);
            assert_eq!(int(found, "t"), t);
        }
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn mismatched_container_block_aborts_snapshot_without_writing_destination() {
        use crate::chests::{Chests, CHEST_SLOTS};
        use crate::inventory::Stack;
        let base = std::env::temp_dir().join(format!(
            "industrial-anvil-orphan-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir(&base).unwrap();
        let source = base.join("flat.irw");
        let dest = base.join("snapshot");
        let world = World::new();
        world.save(&source).unwrap();
        let mut slots = [None; CHEST_SLOTS];
        slots[0] = Some(Stack {
            id: 4,
            count: 1,
            damage: 0,
            nbt: None,
        });
        let state = Chests::default().staged_update((1, 64, 1), slots).unwrap();
        fs::write(Chests::location(&source), state.encoded().unwrap()).unwrap();
        assert!(export_with_storage(&world, &dest, &source).is_err());
        assert!(!dest.exists());
        assert!(source.is_file());
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn export_refuses_existing_world_without_touching_its_contents() {
        let base = std::env::temp_dir().join(format!(
            "industrial-anvil-no-overwrite-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir(&base).unwrap();
        let output = base.join("minecraft");
        fs::create_dir(&output).unwrap();
        fs::write(output.join("sentinel"), b"must-remain").unwrap();
        let error = export(&World::new(), &output).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(output.join("sentinel")).unwrap(), b"must-remain");
        assert_eq!(fs::read_dir(&base).unwrap().count(), 1);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn add066_negative_region_locations_and_safe_readback() {
        use crate::{dimensions::Dimension, legacy_chunk_store::ReadOnlyChunkCache};
        use std::io::Read;

        // Fixed expectations straddle the -32/-33 region boundary on both
        // axes. The two off-diagonal entries detect x/z index transposition.
        let cases = [
            ((-33, -32), "r.-2.-1.mca", 31, 2),
            ((-32, -33), "r.-1.-2.mca", 992, 5),
            ((-32, -32), "r.-1.-1.mca", 0, 8),
            ((-33, -33), "r.-2.-2.mca", 1_023, 13),
        ];
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("ir1710-add066-{}-{stamp}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let source = root.join("original.irw");
        let dest = root.join("snapshot");
        let mut world = World::new();
        for ((cx, cz), _, _, meta) in cases {
            world
                .update_and_save(&source, 16 * cx + 5, 69, 16 * cz + 11, (35 << 4) | meta)
                .unwrap();
        }
        let before = fs::read(&source).unwrap();
        assert_eq!(export(&world, &dest).unwrap(), 29);
        let mut reader = ReadOnlyChunkCache::open(&dest, 2).unwrap();
        const SECTOR: usize = 4096;
        for ((cx, cz), file, expected_index, meta) in cases {
            let path = dest.join("region").join(file);
            let bytes = fs::read(&path).unwrap();
            assert!(
                bytes.len() >= 3 * SECTOR && bytes.len().is_multiple_of(SECTOR),
                "{file}"
            );
            let mut claimed = BTreeSet::new();
            let mut target = None;
            // Independently read the standard big-endian location table.
            // No call to fastanvil's Region writer/reader for this check.
            for (index, entry) in bytes[..SECTOR].chunks_exact(4).enumerate() {
                let offset = u32::from_be_bytes([0, entry[0], entry[1], entry[2]]) as usize;
                let sectors = usize::from(entry[3]);
                if offset == 0 && sectors == 0 {
                    continue;
                }
                assert!(offset >= 2 && sectors > 0 && (offset + sectors) * SECTOR <= bytes.len());
                for sector in offset..offset + sectors {
                    assert!(
                        claimed.insert(sector),
                        "overlap in {file} at sector {sector}"
                    );
                }
                let start = offset * SECTOR;
                let length =
                    u32::from_be_bytes(bytes[start..start + 4].try_into().unwrap()) as usize;
                assert!(length >= 2 && length + 4 <= sectors * SECTOR);
                if index == expected_index {
                    target = Some(&bytes[start + 4..start + 4 + length]);
                }
            }
            let row = target.expect("expected fixed location entry missing");
            let mut raw = Vec::new();
            match row[0] {
                1 => flate2::read::GzDecoder::new(&row[1..])
                    .read_to_end(&mut raw)
                    .unwrap(),
                2 => flate2::read::ZlibDecoder::new(&row[1..])
                    .read_to_end(&mut raw)
                    .unwrap(),
                other => panic!("unsupported saved compression type {other}"),
            };
            let chunk: ParsedRoot = fastnbt::from_bytes(&raw).unwrap();
            assert_eq!((chunk.level.x, chunk.level.z), (cx, cz), "{file}");
            let section = chunk.level.sections.iter().find(|s| s.y == 4).unwrap();
            let slot = 5 * 256 + 11 * 16 + 5;
            assert_eq!(section.blocks[slot], 35);
            assert_eq!((section.metadata[slot / 2] as u8) >> 4, meta as u8);
            assert!(reader.get(Dimension::Overworld, cx, cz).unwrap().is_some());
            assert_eq!(fs::read(&path).unwrap(), bytes, "readback changed {file}");
        }

        // Simulate an interrupted copy by trimming one byte from a disposable
        // *export*, not the IRW source. A fresh reader must fail without
        // changing either file. Recovery publishes a separate complete export.
        let damaged = dest.join("region/r.-2.-1.mca");
        let healthy = fs::read(&damaged).unwrap();
        let short = &healthy[..healthy.len() - 1];
        fs::write(&damaged, short).unwrap();
        let mut reader = ReadOnlyChunkCache::open(&dest, 2).unwrap();
        let Err(error) = reader.get(Dimension::Overworld, -33, -32) else {
            panic!("partial region copy must be rejected");
        };
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("Anvil region file"));
        assert_eq!(fs::read(&damaged).unwrap(), short);
        let recovered = root.join("recovered");
        assert_eq!(export(&world, &recovered).unwrap(), 29);
        let mut reader = ReadOnlyChunkCache::open(&recovered, 2).unwrap();
        assert!(reader
            .get(Dimension::Overworld, -33, -32)
            .unwrap()
            .is_some());
        assert_eq!(fs::read(&source).unwrap(), before);
        assert_eq!(fs::read(&damaged).unwrap(), short);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn exports_regions_and_legacy_sections_without_touching_irw1() {
        let base =
            std::env::temp_dir().join(format!("industrial-anvil-export-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir(&base).unwrap();
        let original = base.join("flat.irw");
        let output = base.join("snapshot");
        let mut world = World::new();
        world
            .update_and_save(&original, -49, 145, 19, (4 << 4) | 2)
            .unwrap();
        let original_contents = fs::read(&original).unwrap();
        assert_eq!(export(&world, &output).unwrap(), 26);
        assert_eq!(original_contents, fs::read(&original).unwrap());
        assert!(output.join("level.dat").is_file());
        let file = File::open(output.join("region/r.-1.0.mca")).unwrap();
        let mut region = Region::from_stream(file).unwrap();
        let raw = region.read_chunk(28, 1).unwrap().unwrap();
        let parsed: ParsedRoot = fastnbt::from_bytes(&raw).unwrap();
        assert_eq!((parsed.level.x, parsed.level.z), (-4, 1));
        let sec = parsed.level.sections.iter().find(|s| s.y == 9).unwrap();
        // local x 15, z 3, y 1 -> (1*256 + 3*16 + 15)=319
        assert_eq!(sec.blocks[319], 4);
        assert_eq!((sec.metadata[319 / 2] as u8) >> 4, 2);
        assert_eq!(parsed.level.height_map[3 * 16 + 15], 146);
        assert!(export(&world, &output).is_err());
        fs::remove_dir_all(base).unwrap();
    }
}
