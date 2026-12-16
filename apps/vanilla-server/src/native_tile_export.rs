//! E47: Offline, read-only projection of the server's persisted container
//! inventories into Minecraft Java 1.7.10 TileEntity NBT for Anvil export.
//! This does not enable live Anvil writes or discard unknown imported NBT.
use crate::brewing::{Brewer, Brewers};
use crate::chests::{Chests, CHEST_SLOTS};
use crate::furnaces::{Furnace, Furnaces};
use crate::hoppers::{Hoppers, HOPPER_SLOTS};
use crate::inventory::Stack;
use crate::legacy_inventory_nbt::{self, SlotItem, TileEntity};
use crate::mobs::SpawnerSpec;
use crate::world::World;
use fastnbt::Value;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::io::{self, ErrorKind};
use std::path::Path;

type Column = (i32, i32);
type Position = (i32, i32, i32);
pub(crate) type TileColumns = BTreeMap<Column, Vec<Value>>;

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message)
}

#[derive(Deserialize)]
struct NativeEntries<T> {
    entries: BTreeMap<String, T>,
}

/// The subset of the mob snapshot needed for the spawner projection. The
/// snapshot's identity fields are verified against the exporting world so a
/// foreign file can never project spawner tiles into this snapshot.
#[derive(Deserialize)]
struct MobSnapshot {
    format: u8,
    seed: Option<u64>,
    dimension: crate::dimensions::Dimension,
    state: MobState,
}

#[derive(Deserialize)]
struct MobState {
    #[serde(default)]
    spawner_specs: BTreeMap<String, SpawnerSpec>,
}

/// Reuse the source store's own load/validate/encode path before decoding its
/// private coordinate map. This avoids accepting unchecked JSON on export.
fn entries<T: DeserializeOwned>(validated_bytes: Vec<u8>) -> io::Result<BTreeMap<String, T>> {
    let decoded: NativeEntries<T> = serde_json::from_slice(&validated_bytes)
        .map_err(|_| invalid("native container export schema changed"))?;
    Ok(decoded.entries)
}

fn position(key: &str) -> io::Result<Position> {
    let mut fields = key.split(',');
    let parse = |field: Option<&str>| {
        field
            .ok_or_else(|| invalid("native tile coordinate missing"))?
            .parse::<i32>()
            .map_err(|_| invalid("native tile coordinate invalid"))
    };
    let xyz = (
        parse(fields.next())?,
        parse(fields.next())?,
        parse(fields.next())?,
    );
    if fields.next().is_some() || format!("{},{},{}", xyz.0, xyz.1, xyz.2) != key {
        return Err(invalid("noncanonical native tile coordinate"));
    }
    Ok(xyz)
}

fn items(slots: &[Option<Stack>]) -> io::Result<Vec<SlotItem>> {
    slots
        .iter()
        .enumerate()
        .filter_map(|(slot, stack)| stack.map(|stack| (slot, stack)))
        .map(|(slot, stack)| {
            if !stack.is_valid() {
                return Err(invalid("invalid item in native tile"));
            }
            // Never drop named/enchantment NBT when exporting native sidecars
            // to Anvil. Legacy books without an attached tag use world-owned
            // reference IDs rather than vanilla Damage and must fail closed.
            if matches!(stack.id, 386 | 387) && stack.damage > 0 && stack.nbt.is_none() {
                return Err(invalid(
                    "legacy book reference cannot be exported as vanilla NBT",
                ));
            }
            let tag = stack.nbt.map(crate::item_nbt::value).transpose()?;
            Ok(SlotItem {
                slot: i8::try_from(slot).map_err(|_| invalid("tile slot exceeds signed byte"))?,
                id: stack.id,
                count: i8::try_from(stack.count).map_err(|_| invalid("tile stack too large"))?,
                damage: stack.damage,
                tag,
                extra: BTreeMap::new(),
            })
        })
        .collect()
}

fn push_tile(
    world: &World,
    columns: &mut TileColumns,
    pos: Position,
    expected_block: &[u16],
    id: &str,
    slots: &[Option<Stack>],
    extra: BTreeMap<String, Value>,
) -> io::Result<()> {
    let block = world.get(pos.0, pos.1, pos.2) >> 4;
    if !expected_block.contains(&block) {
        // Do not export orphaned inventories attached to air or the wrong
        // block: that could silently destroy or misattribute user items.
        return Err(invalid("native tile inventory does not match world block"));
    }
    let tile = TileEntity {
        id: id.to_owned(),
        x: pos.0,
        y: pos.1,
        z: pos.2,
        items: Some(items(slots)?),
        extra,
    };
    let nbt = fastnbt::to_bytes(&tile).map_err(|_| invalid("cannot encode native tile NBT"))?;
    let value =
        fastnbt::from_bytes::<Value>(&nbt).map_err(|_| invalid("cannot decode native tile NBT"))?;
    columns
        .entry((pos.0.div_euclid(16), pos.2.div_euclid(16)))
        .or_default()
        .push(value);
    Ok(())
}

/// Push one pre-built, item-less tile into its chunk column.
fn push_value_tile(columns: &mut TileColumns, tile: TileEntity) -> io::Result<()> {
    let nbt = fastnbt::to_bytes(&tile).map_err(|_| invalid("cannot encode decoration NBT"))?;
    let value =
        fastnbt::from_bytes::<Value>(&nbt).map_err(|_| invalid("cannot decode decoration NBT"))?;
    columns
        .entry((tile.x.div_euclid(16), tile.z.div_euclid(16)))
        .or_default()
        .push(value);
    Ok(())
}

/// Load persisted stores only, never currently mutable in-memory state. The
/// export caller must hold the world session lock and reject pending journals.
pub(crate) fn load(world: &World, world_path: &Path) -> io::Result<TileColumns> {
    let mut columns = TileColumns::new();
    let chests = Chests::load(&Chests::location(world_path))?;
    for (key, slots) in entries::<[Option<Stack>; CHEST_SLOTS]>(chests.encoded()?)? {
        push_tile(
            world,
            &mut columns,
            position(&key)?,
            &[54, 146],
            "Chest",
            &slots,
            BTreeMap::new(),
        )?;
    }

    let furnaces = Furnaces::load(&Furnaces::location(world_path))?;
    for (key, furnace) in entries::<Furnace>(furnaces.encoded()?)? {
        let mut extra = BTreeMap::new();
        extra.insert("BurnTime".into(), Value::Short(furnace.burn_left as i16));
        extra.insert("CookTime".into(), Value::Short(furnace.cook as i16));
        push_tile(
            world,
            &mut columns,
            position(&key)?,
            &[61, 62],
            "Furnace",
            &furnace.slots,
            extra,
        )?;
    }

    let hoppers = Hoppers::load(&Hoppers::location(world_path))?;
    for (key, slots) in entries::<[Option<Stack>; HOPPER_SLOTS]>(hoppers.encoded()?)? {
        push_tile(
            world,
            &mut columns,
            position(&key)?,
            &[154],
            "Hopper",
            &slots,
            BTreeMap::new(),
        )?;
    }

    let brewers = Brewers::load(&Brewers::location(world_path))?;
    for (key, stand) in entries::<Brewer>(brewers.encoded()?)? {
        let mut extra = BTreeMap::new();
        extra.insert("BrewTime".into(), Value::Short(stand.brew_time as i16));
        // Vanilla 1.7.10 registers the brewing-stand TileEntity as "Cauldron".
        push_tile(
            world,
            &mut columns,
            position(&key)?,
            &[117],
            "Cauldron",
            &stand.slots,
            extra,
        )?;
    }

    // Import-preserved MobSpawner parameters ride in the mob snapshot. An
    // absent snapshot simply means every spawner keeps its derived dungeon
    // projection. A foreign or corrupt snapshot fails the export closed.
    let mobs_path = world_path.with_extension("mobs.json");
    if mobs_path.exists() {
        let bytes = std::fs::read(&mobs_path)?;
        if bytes.len() > 2 * 1024 * 1024 {
            return Err(invalid("mob snapshot too large for export"));
        }
        let snapshot: MobSnapshot = serde_json::from_slice(&bytes)
            .map_err(|_| invalid("native mob snapshot schema changed"))?;
        if snapshot.format != 1
            || snapshot.seed != world.natural_seed()
            || snapshot.dimension != world.dimension()
        {
            return Err(invalid("mob snapshot belongs to a different world"));
        }
        for (key, spec) in snapshot.state.spawner_specs {
            let pos = position(&key)?;
            if world.get(pos.0, pos.1, pos.2) >> 4 != 52 {
                // Never project a spawner tile onto a block that is not a
                // spawner: the override would misattribute live state.
                return Err(invalid(
                    "native spawner override does not match a spawner block",
                ));
            }
            let mut extra = BTreeMap::new();
            extra.insert("EntityId".into(), Value::String(spec.entity_id));
            for (field, value) in [
                ("Delay", spec.delay),
                ("MinSpawnDelay", spec.min_spawn_delay),
                ("MaxSpawnDelay", spec.max_spawn_delay),
                ("SpawnCount", spec.spawn_count),
                ("MaxNearbyEntities", spec.max_nearby_entities),
                ("RequiredPlayerRange", spec.required_player_range),
                ("SpawnRange", spec.spawn_range),
            ] {
                let value = i16::try_from(value)
                    .map_err(|_| invalid("spawner override exceeds 1.7.10 short range"))?;
                extra.insert(field.into(), Value::Short(value));
            }
            // Spawner tiles carry no Items list, unlike containers.
            let tile = TileEntity {
                id: "MobSpawner".to_owned(),
                x: pos.0,
                y: pos.1,
                z: pos.2,
                items: None,
                extra,
            };
            let nbt = fastnbt::to_bytes(&tile).map_err(|_| invalid("cannot encode spawner NBT"))?;
            let value = fastnbt::from_bytes::<Value>(&nbt)
                .map_err(|_| invalid("cannot decode spawner NBT"))?;
            columns
                .entry((pos.0.div_euclid(16), pos.2.div_euclid(16)))
                .or_default()
                .push(value);
        }
    }

    // Sign text and skull type ride the decoration sidecar. A record whose
    // block has vanished would project orphaned text onto another block,
    // so the projection re-checks the block id and fails closed.
    let decorations = crate::decorations::Decorations::load(
        &crate::decorations::Decorations::location(world_path),
    )?;
    for (key, lines) in decorations.signs_iter() {
        let pos = position(key)?;
        if !matches!(world.get(pos.0, pos.1, pos.2) >> 4, 63 | 68) {
            return Err(invalid("sign text does not match a sign block"));
        }
        let mut extra = BTreeMap::new();
        for (field, line) in ["Text1", "Text2", "Text3", "Text4"].into_iter().zip(lines) {
            extra.insert(field.to_owned(), Value::String(line.clone()));
        }
        push_value_tile(
            &mut columns,
            TileEntity {
                id: "Sign".to_owned(),
                x: pos.0,
                y: pos.1,
                z: pos.2,
                items: None,
                extra,
            },
        )?;
    }
    for (key, kind) in decorations.skulls_iter() {
        let pos = position(key)?;
        let block = world.get(pos.0, pos.1, pos.2);
        if block >> 4 != 144 {
            return Err(invalid("skull type does not match a skull block"));
        }
        let mut extra = BTreeMap::new();
        extra.insert("SkullType".to_owned(), Value::Byte(*kind as i8));
        // Vanilla TileEntitySkull has no Rot field: the body rotation is
        // the block metadata, exported as-is inside the chunk data.
        push_value_tile(
            &mut columns,
            TileEntity {
                id: "Skull".to_owned(),
                x: pos.0,
                y: pos.1,
                z: pos.2,
                items: None,
                extra,
            },
        )?;
    }

    for (&chunk, values) in &columns {
        legacy_inventory_nbt::validate_tiles(values, Some(chunk))?;
    }
    Ok(columns)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::legacy_inventory_nbt::TileEntity;

    fn spec_json(entity_id: &str) -> serde_json::Value {
        serde_json::json!({
            "entity_id": entity_id,
            "delay": 7,
            "min_spawn_delay": 100,
            "max_spawn_delay": 400,
            "spawn_count": 3,
            "max_nearby_entities": 5,
            "required_player_range": 8,
            "spawn_range": 2,
        })
    }

    fn snapshot(world: &World, specs: serde_json::Value) -> String {
        serde_json::json!({
            "format": 1,
            "seed": world.natural_seed(),
            "dimension": world.dimension(),
            "state": { "spawner_specs": specs },
        })
        .to_string()
    }

    #[test]
    fn preserved_spawner_overrides_project_once_with_saved_parameters() {
        let seed = 42;
        let world = World::expanded(seed, crate::dimensions::Dimension::Overworld);
        let (x, y, z) = crate::worldgen::dungeon_spawner_in_cell(seed, 0, 0);
        let root = std::env::temp_dir().join(format!(
            "ir1710-spawner-export-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let world_path = root.join("over.irw");
        let specs = serde_json::json!({ format!("{x},{y},{z}"): spec_json("CaveSpider") });
        std::fs::write(
            world_path.with_extension("mobs.json"),
            snapshot(&world, specs),
        )
        .unwrap();

        let columns = load(&world, &world_path).unwrap();
        let tiles = columns
            .get(&(x.div_euclid(16), z.div_euclid(16)))
            .expect("override tile column");
        let spawners: Vec<TileEntity> = tiles
            .iter()
            .filter_map(|value| {
                fastnbt::from_bytes::<TileEntity>(&fastnbt::to_bytes(value).unwrap()).ok()
            })
            .filter(|tile| tile.id == "MobSpawner")
            .collect();
        // Exactly one projection: the override tile, not a derived duplicate.
        assert_eq!(spawners.len(), 1);
        let tile = &spawners[0];
        assert_eq!((tile.x, tile.y, tile.z), (x, y, z));
        assert!(tile.items.is_none());
        assert_eq!(
            tile.extra["EntityId"],
            Value::String("CaveSpider".to_owned())
        );
        assert_eq!(tile.extra["Delay"], Value::Short(7));
        assert_eq!(tile.extra["MinSpawnDelay"], Value::Short(100));
        assert_eq!(tile.extra["MaxSpawnDelay"], Value::Short(400));
        assert_eq!(tile.extra["SpawnCount"], Value::Short(3));
        assert_eq!(tile.extra["MaxNearbyEntities"], Value::Short(5));
        assert_eq!(tile.extra["RequiredPlayerRange"], Value::Short(8));
        assert_eq!(tile.extra["SpawnRange"], Value::Short(2));

        // A foreign snapshot must fail the export closed, not project.
        std::fs::write(
            world_path.with_extension("mobs.json"),
            "{\"format\":1,\"seed\":7,\"dimension\":\"Overworld\",\"state\":{}}",
        )
        .unwrap();
        let err = load(&world, &world_path).unwrap_err();
        assert!(err.to_string().contains("different world"), "{err}");

        // An orphaned override (no spawner block beneath) also fails closed.
        let orphans = serde_json::json!({ "100,70,100": spec_json("Zombie") });
        std::fs::write(
            world_path.with_extension("mobs.json"),
            snapshot(&world, orphans),
        )
        .unwrap();
        let err = load(&world, &world_path).unwrap_err();
        assert!(err.to_string().contains("spawner block"), "{err}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
