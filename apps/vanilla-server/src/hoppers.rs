//! Server-owned Minecraft 1.7.10 hopper inventory and bounded 8-tick transfers.
//! Hopper inventories, chests and furnaces are kept coherent by a redo journal.
use crate::chests::Chests;
use crate::furnaces::Furnaces;
use crate::inventory::Stack;
use crate::journal;
use crate::world::{self, World};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};

pub type Position = (i32, i32, i32);
pub const HOPPER_SLOTS: usize = 5;
const MAX_HOPPERS: usize = 512;
const MAX_BYTES: u64 = 128 * 1024;
const VERSION: u8 = 1;
fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, reason)
}
fn key((x, y, z): Position) -> String {
    format!("{x},{y},{z}")
}
fn parse_key(k: &str) -> io::Result<Position> {
    let parts = k.split(',').map(str::parse::<i32>).collect::<Vec<_>>();
    if parts.len() != 3 || parts.iter().any(Result::is_err) {
        return Err(invalid("bad hopper coordinates"));
    }
    let pos = (
        parts[0].as_ref().copied().unwrap(),
        parts[1].as_ref().copied().unwrap(),
        parts[2].as_ref().copied().unwrap(),
    );
    if key(pos) != k || !world::in_bounds(pos.0, pos.1, pos.2) {
        return Err(invalid("noncanonical hopper position"));
    }
    Ok(pos)
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hoppers {
    version: u8,
    entries: BTreeMap<String, [Option<Stack>; HOPPER_SLOTS]>,
    #[serde(skip)]
    revision: u64,
}
impl Default for Hoppers {
    fn default() -> Self {
        Self {
            version: VERSION,
            entries: BTreeMap::new(),
            revision: 0,
        }
    }
}
fn move_one(src: &mut [Option<Stack>], dst: &mut [Option<Stack>]) -> bool {
    for value in src.iter_mut() {
        let Some(mut stack) = *value else { continue };
        let target_index = dst
            .iter()
            .position(|target| {
                target.is_some_and(|s| {
                    s.id == stack.id
                        && s.damage == stack.damage
                        && s.nbt == stack.nbt
                        && s.count < s.max_count()
                })
            })
            .or_else(|| dst.iter().position(Option::is_none));
        let Some(index) = target_index else { continue };
        let target = &mut dst[index];
        if let Some(dest) = target {
            dest.count += 1;
        } else {
            *target = Some(Stack { count: 1, ..stack });
        }
        stack.count -= 1;
        *value = (stack.count != 0).then_some(stack);
        return true;
    }
    false
}
impl Hoppers {
    pub fn location(world: &Path) -> PathBuf {
        world.with_extension("hoppers.json")
    }
    fn validate(&self) -> io::Result<()> {
        if self.version != VERSION || self.entries.len() > MAX_HOPPERS {
            return Err(invalid("invalid hopper count or version"));
        }
        for (key, slots) in &self.entries {
            parse_key(key)?;
            if slots.iter().flatten().any(|stack| !stack.is_valid()) {
                return Err(invalid("invalid hopper item"));
            }
        }
        Ok(())
    }
    pub fn encoded(&self) -> io::Result<Vec<u8>> {
        self.validate()?;
        let bytes = serde_json::to_vec(self).map_err(|_| invalid("hopper encoding failed"))?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(invalid("hopper save too large"));
        }
        Ok(bytes)
    }
    fn save(&self, path: &Path) -> io::Result<()> {
        let bytes = self.encoded()?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let temp = path.with_extension("hoppers.tmp");
        let mut file = File::create(&temp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)
    }
    pub fn load(path: &Path) -> io::Result<Self> {
        let meta = match fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => return Err(err),
        };
        if !meta.file_type().is_file() || meta.len() > MAX_BYTES {
            return Err(invalid("invalid hopper save metadata"));
        }
        let bytes = fs::read(path)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(invalid("hopper save grew too large"));
        }
        let value: Self =
            serde_json::from_slice(&bytes).map_err(|_| invalid("malformed hopper data"))?;
        value.validate()?;
        Ok(value)
    }
    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn slots(&self, pos: Position) -> [Option<Stack>; HOPPER_SLOTS] {
        self.entries
            .get(&key(pos))
            .copied()
            .unwrap_or([None; HOPPER_SLOTS])
    }
    /// Snapshot committed hopper contents for vanilla comparator inputs.
    pub fn comparator_inputs(&self) -> BTreeMap<(i32, u8, i32), u8> {
        self.entries
            .iter()
            .filter_map(|(name, slots)| {
                let pos = parse_key(name).ok()?;
                let strength = crate::dispensers::comparator_strength(slots);
                (strength > 0).then_some(((pos.0, pos.1 as u8, pos.2), strength))
            })
            .collect()
    }
    pub fn has_contents(&self, pos: Position) -> bool {
        self.slots(pos).iter().any(Option::is_some)
    }
    pub fn staged_update(
        &self,
        pos: Position,
        slots: [Option<Stack>; HOPPER_SLOTS],
    ) -> io::Result<Self> {
        if !world::in_bounds(pos.0, pos.1, pos.2) || slots.iter().flatten().any(|s| !s.is_valid()) {
            return Err(invalid("invalid hopper update"));
        }
        let mut candidate = self.clone();
        candidate.entries.insert(key(pos), slots);
        candidate.revision = self.revision.wrapping_add(1);
        candidate.encoded()?;
        Ok(candidate)
    }
    /// Removing a mined hopper also clears its persisted tile inventory.
    /// Unlike staged_update(empty), this removes its registration entry.
    pub fn staged_remove(&self, pos: Position) -> io::Result<Self> {
        if !world::in_bounds(pos.0, pos.1, pos.2) {
            return Err(invalid("invalid hopper removal coordinate"));
        }
        let mut candidate = self.clone();
        candidate.entries.remove(&key(pos));
        candidate.revision = self.revision.wrapping_add(1);
        candidate.encoded()?;
        Ok(candidate)
    }

    pub fn commit_staged(&mut self, path: &Path, candidate: Self) -> io::Result<()> {
        candidate.save(path)?;
        *self = candidate;
        Ok(())
    }
    pub fn register(&mut self, path: &Path, pos: Position) -> io::Result<()> {
        if self.entries.contains_key(&key(pos)) {
            return Ok(());
        }
        let next = self.staged_update(pos, [None; HOPPER_SLOTS])?;
        self.commit_staged(path, next)
    }
    #[allow(clippy::too_many_arguments)] // World, three storages and their durable file paths.
    pub fn advance(
        &mut self,
        world: &World,
        chests: &mut Chests,
        chest_path: &Path,
        furnaces: &mut Furnaces,
        furnace_path: &Path,
        hopper_path: &Path,
        journal_path: &Path,
    ) -> io::Result<usize> {
        let mut transferred = 0;
        // Each hopper may attempt one push and one pull every eight ticks.
        // Bound the work to 64 configured hoppers per cycle.
        let positions: Vec<Position> = self
            .entries
            .keys()
            .take(64)
            .map(|name| parse_key(name))
            .collect::<io::Result<_>>()?;
        for (x, y, z) in positions {
            if world.get(x, y, z) >> 4 != 154 {
                continue;
            }
            let facing = world.get(x, y, z) & 7;
            let target = match facing {
                2 => (x, y, z - 1),
                3 => (x, y, z + 1),
                4 => (x - 1, y, z),
                5 => (x + 1, y, z),
                _ => (x, y - 1, z),
            };
            let below = if world::in_bounds(target.0, target.1, target.2) {
                world.get(target.0, target.1, target.2) >> 4
            } else {
                0
            };
            if below == 54 {
                let mut source = self.slots((x, y, z));
                let mut sink = chests.slots(target);
                if move_one(&mut source, &mut sink) {
                    let new_self = self.staged_update((x, y, z), source)?;
                    let new_chest = chests.staged_update(target, sink)?;
                    journal::commit(
                        journal_path,
                        &[
                            (hopper_path, new_self.encoded()?),
                            (chest_path, new_chest.encoded()?),
                        ],
                    )?;
                    *self = new_self;
                    *chests = new_chest;
                    transferred += 1;
                }
            } else if below == 61 || below == 62 {
                let mut source = self.slots((x, y, z));
                let mut furnace = furnaces.get(target);
                // Input hopper enters the furnace's smelting input, not its output.
                if move_one(&mut source, &mut furnace.slots[..1]) {
                    let new_self = self.staged_update((x, y, z), source)?;
                    let new_furnace = furnaces.staged_update(target, furnace)?;
                    journal::commit(
                        journal_path,
                        &[
                            (hopper_path, new_self.encoded()?),
                            (furnace_path, new_furnace.encoded()?),
                        ],
                    )?;
                    *self = new_self;
                    *furnaces = new_furnace;
                    transferred += 1;
                }
            }
            let above = (x, y + 1, z);
            if !world::in_bounds(above.0, above.1, above.2) {
                continue;
            }
            let source_block = world.get(above.0, above.1, above.2) >> 4;
            if source_block == 54 {
                let mut source = chests.slots(above);
                let mut dest = self.slots((x, y, z));
                if move_one(&mut source, &mut dest) {
                    let new_chest = chests.staged_update(above, source)?;
                    let new_self = self.staged_update((x, y, z), dest)?;
                    journal::commit(
                        journal_path,
                        &[
                            (chest_path, new_chest.encoded()?),
                            (hopper_path, new_self.encoded()?),
                        ],
                    )?;
                    *chests = new_chest;
                    *self = new_self;
                    transferred += 1;
                }
            } else if source_block == 61 || source_block == 62 {
                let mut furnace = furnaces.get(above);
                let mut dest = self.slots((x, y, z));
                if move_one(&mut furnace.slots[2..3], &mut dest) {
                    let new_furnace = furnaces.staged_update(above, furnace)?;
                    let new_self = self.staged_update((x, y, z), dest)?;
                    journal::commit(
                        journal_path,
                        &[
                            (furnace_path, new_furnace.encoded()?),
                            (hopper_path, new_self.encoded()?),
                        ],
                    )?;
                    *furnaces = new_furnace;
                    *self = new_self;
                    transferred += 1;
                }
            }
        }
        Ok(transferred)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn hopper_never_merges_unstackable_potions_or_mints_items() {
        let potion = Stack {
            id: 373,
            count: 1,
            damage: 8194,
            nbt: None,
        };
        let mut source = [Some(potion)];
        let mut target = [Some(potion); 5];
        assert!(!move_one(&mut source, &mut target));
        assert_eq!(source[0], Some(potion));
        target[4] = None;
        assert!(move_one(&mut source, &mut target));
        assert_eq!(source[0], None);
        assert_eq!(target[4], Some(potion));
        assert_eq!(
            target
                .iter()
                .flatten()
                .map(|item| u32::from(item.count))
                .sum::<u32>(),
            5
        );
    }
    use super::*;
    #[test]
    fn hopper_comparator_snapshot_tracks_transfer_inventory() {
        let pos = (2, 64, -3);
        let stack = Stack {
            id: 1,
            count: 64,
            damage: 0,
            nbt: None,
        };
        let full = Hoppers::default()
            .staged_update(pos, [Some(stack); HOPPER_SLOTS])
            .unwrap();
        assert_eq!(full.comparator_inputs().get(&(2, 64, -3)), Some(&15));
        let empty = full.staged_update(pos, [None; HOPPER_SLOTS]).unwrap();
        assert!(!empty.comparator_inputs().contains_key(&(2, 64, -3)));
    }

    fn total(slots: &[Option<Stack>]) -> u32 {
        slots.iter().flatten().map(|s| u32::from(s.count)).sum()
    }
    /// ADD-037 / #461: full targets, partially-full targets and two
    /// hoppers pulling from one storage must never mint or delete items,
    /// and the summed counts must survive the hopper sidecar save.
    #[test]
    fn full_or_partial_targets_conserve_items_across_saves() {
        let stone = Stack {
            id: 1,
            count: 64,
            damage: 0,
            nbt: None,
        };
        let cobble = Stack {
            id: 4,
            count: 1,
            damage: 0,
            nbt: None,
        };
        // Fully occupied target with non-matching items: refused, no change.
        let mut source = [
            Some(Stack {
                count: 32,
                ..cobble
            }),
            None,
            None,
            None,
            None,
        ];
        let mut full_target = [Some(stone); 27];
        let source_before = source;
        let target_before = full_target;
        assert!(!move_one(&mut source, &mut full_target));
        assert_eq!(source, source_before);
        assert_eq!(full_target, target_before);

        // Partially free matching slot: exactly one moves, totals conserved.
        let mut partial_target = [Some(stone); 26];
        partial_target[0] = Some(Stack {
            count: 63,
            ..cobble
        });
        let total_before = total(&source) + total(&partial_target);
        assert!(move_one(&mut source, &mut partial_target));
        assert_eq!(source[0].unwrap().count, 31);
        assert_eq!(partial_target[0].unwrap().count, 64);
        assert_eq!(total(&source) + total(&partial_target), total_before);

        // Two hoppers pull from one chest until both are full: the summed
        // count never drifts and the loop stops on a refused move.
        let mut chest = vec![
            Some(Stack {
                count: 64,
                ..cobble
            });
            27
        ];
        let mut hopper_a = [None; HOPPER_SLOTS];
        let mut hopper_b = [None; HOPPER_SLOTS];
        let chest_total = total(&chest);
        let mut moves = 0u32;
        while move_one(&mut chest, &mut hopper_a) || move_one(&mut chest, &mut hopper_b) {
            moves += 1;
            assert!(moves <= 27 * 64, "transfer loop must terminate");
        }
        assert_eq!(
            moves,
            2 * HOPPER_SLOTS as u32 * 64,
            "both hoppers stack-fill exactly"
        );
        assert_eq!(
            total(&chest) + total(&hopper_a) + total(&hopper_b),
            chest_total,
            "concurrent pulls conserve every item"
        );

        // The pull result persists through the sidecar: reload totals equal.
        let dir = std::env::temp_dir().join(format!(
            "ir1710-hoppers-conservation-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("hoppers.json");
        let mut hoppers = Hoppers::default();
        let staged = hoppers.staged_update((4, 64, 4), hopper_a).unwrap();
        hoppers
            .commit_staged(&path, staged.staged_update((5, 64, 5), hopper_b).unwrap())
            .unwrap();
        let reloaded = Hoppers::load(&path).unwrap();
        assert_eq!(
            total(&reloaded.slots((4, 64, 4))) + total(&reloaded.slots((5, 64, 5))),
            2 * HOPPER_SLOTS as u32 * 64,
            "save round-trip keeps every transferred item"
        );
        let _ = fs::remove_dir_all(&dir);
    }
    /// ADD-057 / #481: Minecraft Java 1.7.10 hoppers are not affected by
    /// redstone power (the powered lock predates 1.5 and returned only in
    /// 1.9), so a hopper receiving a signal must keep transferring. Every
    /// transfer across a power edge — the cycle right before the signal
    /// arrives and the cycle right after it leaves — still commits the
    /// source removal, the destination insert and both sidecar saves in
    /// one journal transaction, exactly once per cycle.
    #[test]
    fn power_edges_commit_each_hopper_transfer_exactly_once() {
        use crate::chests::Chests;
        use crate::furnaces::Furnaces;

        let stone = Stack {
            id: 1,
            count: 64,
            damage: 0,
            nbt: None,
        };
        let root = std::env::temp_dir().join(format!(
            "ir1710-hoppers-power-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let world_path = root.join("power-edge.irw");
        let chest_path = Chests::location(&world_path);
        let furnace_path = Furnaces::location(&world_path);
        let hopper_path = Hoppers::location(&world_path);
        let journal_path = world_path.with_extension("pending-txn.json");

        // Chest below, down-facing hopper, chest above, and a redstone
        // block on the +X side strongly powering the hopper's own cell.
        // The block is placed and removed across the test to create the
        // powered-edge ticks.
        let mut world = World::new();
        world
            .update_and_save(&world_path, 0, 63, 0, 54 << 4)
            .unwrap();
        world
            .update_and_save(&world_path, 0, 64, 0, 154 << 4)
            .unwrap();
        world
            .update_and_save(&world_path, 0, 65, 0, 54 << 4)
            .unwrap();
        let powered = 152u16 << 4; // redstone block: always on, always strong
        world
            .update_and_save(&world_path, 1, 64, 0, powered)
            .unwrap();
        assert_eq!(world.signal_into((1, 64, 0), (0, 64, 0)), 15);

        let mut hoppers = Hoppers::default();
        hoppers.register(&hopper_path, (0, 64, 0)).unwrap();
        let mut hopper_slots = [None; HOPPER_SLOTS];
        hopper_slots[0] = Some(stone);
        let staged = hoppers.staged_update((0, 64, 0), hopper_slots).unwrap();
        hoppers.commit_staged(&hopper_path, staged).unwrap();
        let mut chests = Chests::default();
        let mut above_slots = [None; 27];
        above_slots[0] = Some(Stack { count: 8, ..stone });
        let staged = chests.staged_update((0, 65, 0), above_slots).unwrap();
        chests.commit_staged(&chest_path, staged).unwrap();
        let mut furnaces = Furnaces::default();

        let total = |hoppers: &Hoppers, chests: &Chests| -> u32 {
            let into = |slots: &[Option<Stack>]| -> u32 {
                slots
                    .iter()
                    .flatten()
                    .filter(|item| item.id == 1)
                    .map(|item| u32::from(item.count))
                    .sum::<u32>()
            };
            into(&hoppers.slots((0, 64, 0)))
                + into(&chests.slots((0, 63, 0)))
                + into(&chests.slots((0, 65, 0)))
        };
        assert_eq!(total(&hoppers, &chests), 72);

        // Cycle while powered: 1.7.10 hoppers ignore power, so the push
        // into the lower chest and the pull from the upper chest each
        // commit exactly once in this single cycle.
        let moved = hoppers
            .advance(
                &world,
                &mut chests,
                &chest_path,
                &mut furnaces,
                &furnace_path,
                &hopper_path,
                &journal_path,
            )
            .unwrap();
        assert_eq!(moved, 2, "one powered hopper pushes once and pulls once");

        // Then the signal leaves and returns across further cycles; the
        // hopper is powered on even edges and unpowered on odd ones, yet
        // every cycle still moves exactly one push + one pull, and the
        // combined stone count never drifts.
        for toggle in 0..4 {
            let block = if toggle % 2 == 0 { 0 } else { powered };
            world.update_and_save(&world_path, 1, 64, 0, block).unwrap();
            let moved = hoppers
                .advance(
                    &world,
                    &mut chests,
                    &chest_path,
                    &mut furnaces,
                    &furnace_path,
                    &hopper_path,
                    &journal_path,
                )
                .unwrap();
            assert_eq!(moved, 2, "power edge {toggle} moves one push + pull");
            assert_eq!(total(&hoppers, &chests), 72, "edge {toggle}");
        }

        // The persisted sidecars match the in-memory exactly-once result:
        // five cycles moved five stone down and five stone in.
        let reloaded_hoppers = Hoppers::load(&hopper_path).unwrap();
        let reloaded_chests = Chests::load(&chest_path).unwrap();
        assert_eq!(total(&reloaded_hoppers, &reloaded_chests), 72);
        assert_eq!(
            reloaded_chests
                .slots((0, 63, 0))
                .iter()
                .flatten()
                .map(|item| u32::from(item.count))
                .sum::<u32>(),
            5,
            "each push committed exactly once"
        );
        assert_eq!(
            reloaded_chests
                .slots((0, 65, 0))
                .iter()
                .flatten()
                .map(|item| u32::from(item.count))
                .sum::<u32>(),
            3,
            "the upper chest lost exactly its five pulled items"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn transfer_one_respects_stack_boundaries_and_item_conservation() {
        let mut src = [Some(Stack {
            id: 4,
            count: 3,
            damage: 0,
            nbt: None,
        }); 5];
        let mut target = [Some(Stack {
            id: 4,
            count: 63,
            damage: 0,
            nbt: None,
        }); 27];
        assert!(move_one(&mut src, &mut target));
        assert_eq!(src[0].unwrap().count, 2);
        assert_eq!(target[0].unwrap().count, 64);
        assert_eq!(
            src.iter()
                .flatten()
                .map(|s| u32::from(s.count))
                .sum::<u32>()
                + target
                    .iter()
                    .flatten()
                    .map(|s| u32::from(s.count))
                    .sum::<u32>(),
            15 + 27 * 63
        );
    }
}

#[cfg(test)]
mod issue1082_potion_nbt_probe {
    use super::*;
    fn potion(amplifier: i8, damage: i16) -> Stack {
        use fastnbt::Value;
        use std::collections::HashMap;
        let effect = Value::Compound(HashMap::from([
            ("Id".into(), Value::Byte(1)),
            ("Amplifier".into(), Value::Byte(amplifier)),
            ("Duration".into(), Value::Int(200)),
        ]));
        let nbt = Value::Compound(HashMap::from([(
            "CustomPotionEffects".into(),
            Value::List(vec![effect]),
        )]));
        Stack {
            id: 373,
            count: 1,
            damage,
            nbt: Some(crate::item_nbt::from_value(&nbt).unwrap()),
        }
    }

    #[test]
    fn tagged_potions_use_empty_hopper_slots_and_never_combine() {
        let first = potion(0, 8194);
        let altered_tag = potion(1, 8194);
        let altered_damage = Stack {
            damage: 8193,
            ..first
        };
        assert!(first.is_valid() && altered_tag.is_valid() && altered_damage.is_valid());
        assert_ne!(
            crate::item_nbt::wire(first.nbt.unwrap()),
            crate::item_nbt::wire(altered_tag.nbt.unwrap())
        );
        let mut source = [Some(altered_tag), Some(altered_damage)];
        let mut target = [Some(first); 5];
        assert!(!move_one(&mut source, &mut target));
        assert_eq!(source, [Some(altered_tag), Some(altered_damage)]);
        assert_eq!(target, [Some(first); 5]);
        target[4] = None;
        assert!(move_one(&mut source, &mut target));
        assert_eq!(source, [None, Some(altered_damage)]);
        assert_eq!(target[4], Some(altered_tag));
        assert!(!move_one(&mut source, &mut target));
        assert_eq!(source[1], Some(altered_damage));
        assert_eq!(target[0], Some(first));
        assert_eq!(
            crate::item_nbt::wire(target[4].unwrap().nbt.unwrap()),
            crate::item_nbt::wire(altered_tag.nbt.unwrap())
        );
    }
}
