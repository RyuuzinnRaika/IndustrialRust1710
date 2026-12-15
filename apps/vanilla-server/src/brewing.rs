//! Minecraft Java 1.7.10 fuel-free brewing and bounded potion effects.
//! Items are server-owned; ingredient consumption and bottle conversion commit
//! together to one world-owned JSON save. No modern blaze-powder fuel slot.
use crate::inventory::Stack;
use crate::world;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};

pub type Position = (i32, i32, i32);
const VERSION: u8 = 1;
const MAX_STANDS: usize = 512;
const MAX_BYTES: u64 = 256 * 1024;
const BREW_TICKS: u16 = 400;
fn invalid(msg: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, msg)
}
fn key((x, y, z): Position) -> String {
    format!("{x},{y},{z}")
}
fn valid_potion(item: Option<Stack>) -> bool {
    item.is_none_or(|s| {
        s.count == 1 && ((s.id == 373 && s.damage >= 0) || (s.id == 374 && s.damage == 0))
    })
}
fn is_reagent(item: Stack) -> bool {
    matches!(
        item.id,
        372 | 353 | 377 | 370 | 382 | 375 | 378 | 396 | 376 | 331 | 348 | 289
    )
}
/// Authoritative 1.7.10 brewing slot limits, used before GUI mutations and
/// when loading a saved brewing stand. Potion items and empty glass bottles
/// occupy one bottle slot each; only the fourth slot accepts brewing reagents.
pub fn slot_accepts(slot: i16, item: Stack) -> bool {
    if !item.is_valid() {
        return false;
    }
    match slot {
        0..=2 => valid_potion(Some(item)),
        3 => is_reagent(item),
        _ => false,
    }
}
/// Static 1.7.10 potion damage metadata: 0 is water, 16 awkward, 819x effects.
pub fn result(bottle: Stack, reagent: Stack) -> Option<Stack> {
    if bottle.id != 373 {
        return None;
    }
    let meta = bottle.damage as u16;
    let damage = match (meta, reagent.id) {
        (0, 372) => 16,      // nether wart -> awkward
        (0, 376) => 8200,    // weakness is brewed directly from water
        (16, 353) => 8194,   // swiftness
        (16, 377) => 8201,   // strength
        (16, 370) => 8193,   // regeneration
        (16, 382) => 8197,   // healing
        (16, 375) => 8196,   // poison
        (16, 378) => 8195,   // fire resistance
        (16, 396) => 8198,   // night vision
        (8198, 376) => 8206, // invisibility
        (8194, 376) => 8202, // slowness
        (8197, 376) => 8204, // harming
        (8196, 376) => 8204, // harming
        (8193 | 8194 | 8195 | 8196 | 8198 | 8200 | 8201, 331) => meta + 64, // extend
        (8193 | 8194 | 8196 | 8197 | 8201 | 8204, 348) => meta + 32, // upgrade
        (8193..=8300, 289) => meta | 0x4000, // splash variant
        _ => return None,
    };
    if damage == meta {
        return None;
    }
    Some(Stack {
        id: 373,
        count: 1,
        damage: damage as i16,
        nbt: None,
    })
}
/// Effect ID, amplifier, duration ticks, based on legacy potion damage metadata.
/// Duration modifiers are 1.7.10 style; 16384 splash flag does not extend time.
pub fn effect(potion: Stack) -> Option<(u8, u8, u16)> {
    if potion.id != 373 {
        return None;
    }
    let data = potion.damage as u16;
    let base = data & 0x3f;
    let extended = data & 0x40 != 0;
    let upgraded = data & 0x20 != 0;
    let (effect, base_duration) = match base {
        1 => (10, 900),
        2 => (1, 3600),
        3 => (12, 3600),
        4 => (19, 900),
        5 => (6, 1),
        6 => (16, 3600),
        14 => (14, 3600),
        8 => (18, 1800),
        9 => (5, 3600),
        10 => (2, 1800),
        12 => (7, 1),
        _ => return None,
    };
    let duration = if extended {
        base_duration * 2
    } else if upgraded && base_duration > 1 {
        base_duration / 2
    } else {
        base_duration
    };
    Some((effect, u8::from(upgraded), duration))
}
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Brewer {
    pub slots: [Option<Stack>; 4],
    pub brew_time: u16,
    // Tracks the item that armed the current in-process cycle. The native
    // snapshot format is unchanged; load seeds this from the saved slots.
    #[serde(skip)]
    pub(crate) active_reagent: Option<i16>,
}
impl Brewer {
    pub fn valid(&self) -> bool {
        self.slots
            .iter()
            .enumerate()
            .all(|(slot, item)| item.is_none_or(|s| slot_accepts(slot as i16, s)))
            && self.brew_time <= BREW_TICKS
    }
    fn product_possible(&self) -> bool {
        self.slots[3].is_some_and(|ingredient| {
            self.slots[..3]
                .iter()
                .flatten()
                .any(|&s| result(s, ingredient).is_some())
        })
    }
    fn tick(&mut self) -> bool {
        if !self.product_possible() {
            let changed = self.brew_time != 0;
            self.brew_time = 0;
            self.active_reagent = None;
            return changed;
        }
        let ingredient = self.slots[3].expect("available ingredient");
        if self.brew_time == 0 {
            self.brew_time = BREW_TICKS;
            self.active_reagent = Some(ingredient.id);
            return true;
        }
        self.brew_time -= 1;
        if self.brew_time == 0 {
            // 1.7.10 completes before comparing the previous reagent type.
            self.active_reagent = None;
            for slot in &mut self.slots[..3] {
                if let Some(value) = *slot {
                    if let Some(next) = result(value, ingredient) {
                        *slot = Some(next);
                    }
                }
            }
            let mut remaining = ingredient;
            remaining.count -= 1;
            self.slots[3] = (remaining.count != 0).then_some(remaining);
        } else if self.active_reagent != Some(ingredient.id) {
            self.brew_time = 0;
            self.active_reagent = None;
        }
        true
    }
    pub fn property(&self, window: u8) -> Vec<u8> {
        let mut packet = vec![window];
        packet.extend_from_slice(&0i16.to_be_bytes());
        packet.extend_from_slice(&(self.brew_time as i16).to_be_bytes());
        packet
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Brewers {
    version: u8,
    entries: BTreeMap<String, Brewer>,
    #[serde(skip)]
    revision: u64,
}
impl Default for Brewers {
    fn default() -> Self {
        Self {
            version: VERSION,
            entries: BTreeMap::new(),
            revision: 0,
        }
    }
}
impl Brewers {
    pub fn location(world: &Path) -> PathBuf {
        world.with_extension("brewers.json")
    }
    fn validate(&self) -> io::Result<()> {
        if self.version != VERSION || self.entries.len() > MAX_STANDS {
            return Err(invalid("brewer count/version"));
        }
        for (name, stand) in &self.entries {
            let parts = name.split(',').map(str::parse::<i32>).collect::<Vec<_>>();
            if parts.len() != 3 || parts.iter().any(Result::is_err) || !stand.valid() {
                return Err(invalid("bad brewing stand entry"));
            }
            let pos = (
                parts[0].as_ref().copied().unwrap(),
                parts[1].as_ref().copied().unwrap(),
                parts[2].as_ref().copied().unwrap(),
            );
            if !world::in_bounds(pos.0, pos.1, pos.2) || key(pos) != *name {
                return Err(invalid("bad brewing stand position"));
            }
        }
        Ok(())
    }
    pub fn encoded(&self) -> io::Result<Vec<u8>> {
        self.validate()?;
        let bytes = serde_json::to_vec(self).map_err(|_| invalid("encode brewing stand"))?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(invalid("brewer file too large"));
        }
        Ok(bytes)
    }
    fn save(&self, path: &Path) -> io::Result<()> {
        let bytes = self.encoded()?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let temp = path.with_extension("brewers.tmp");
        let mut file = File::create(&temp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(temp, path)
    }
    pub fn load(path: &Path) -> io::Result<Self> {
        let meta = match fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => return Err(err),
        };
        if !meta.file_type().is_file() || meta.len() > MAX_BYTES {
            return Err(invalid("brewer file metadata"));
        }
        let bytes = fs::read(path)?;
        let mut value: Self = serde_json::from_slice(&bytes).map_err(|_| invalid("brewer JSON"))?;
        value.validate()?;
        // Preserve native checkpoint resume behavior. Old snapshots have no
        // lineage for a reagent changed earlier than their last saved tick.
        for stand in value.entries.values_mut() {
            if stand.brew_time != 0 {
                stand.active_reagent = stand.slots[3].map(|item| item.id);
            }
        }
        Ok(value)
    }
    pub fn get(&self, pos: Position) -> Brewer {
        self.entries.get(&key(pos)).copied().unwrap_or_default()
    }
    pub fn is_nonempty(&self, pos: Position) -> bool {
        self.get(pos).slots.iter().any(Option::is_some)
    }
    pub fn staged_update(&self, pos: Position, stand: Brewer) -> io::Result<Self> {
        if !world::in_bounds(pos.0, pos.1, pos.2) || !stand.valid() {
            return Err(invalid("invalid brewing stand update"));
        }
        let mut candidate = self.clone();
        if stand == Brewer::default() {
            candidate.entries.remove(&key(pos));
        } else {
            candidate.entries.insert(key(pos), stand);
        }
        candidate.encoded()?;
        candidate.revision = self.revision.wrapping_add(1);
        Ok(candidate)
    }
    pub fn commit_staged(&mut self, path: &Path, next: Self) -> io::Result<()> {
        next.save(path)?;
        *self = next;
        Ok(())
    }
    pub fn advance(&mut self, path: &Path, steps: u32) -> io::Result<()> {
        if steps == 0 || self.entries.is_empty() {
            return Ok(());
        }
        let mut next = self.clone();
        let mut changed = false;
        for stand in next.entries.values_mut() {
            for _ in 0..steps.min(20) {
                if stand.tick() {
                    changed = true;
                }
            }
        }
        if changed {
            next.revision = self.revision.wrapping_add(1);
            next.save(path)?;
            *self = next;
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn brewing_1710_never_uses_fuel_and_consumes_one_ingredient() {
        let water = Stack {
            id: 373,
            count: 1,
            damage: 0,
            nbt: None,
        };
        let wart = Stack {
            id: 372,
            count: 2,
            damage: 0,
            nbt: None,
        };
        assert_eq!(result(water, wart).unwrap().damage, 16);
        let mut stand = Brewer {
            slots: [Some(water), None, None, Some(wart)],
            ..Brewer::default()
        };
        for _ in 0..=400 {
            stand.tick();
        }
        assert_eq!(stand.slots[0].unwrap().damage, 16);
        assert_eq!(stand.slots[3].unwrap().count, 1);
        assert_eq!(stand.brew_time, 0);
    }
    fn at_brew_boundary(left: u16) -> Brewer {
        let water = Stack {
            id: 373,
            count: 1,
            damage: 0,
            nbt: None,
        };
        let wart = Stack {
            id: 372,
            count: 2,
            ..water
        };
        let mut stand = Brewer {
            slots: [Some(water), None, None, Some(wart)],
            ..Brewer::default()
        };
        for _ in 0..=BREW_TICKS - left {
            stand.tick();
        }
        assert_eq!(stand.brew_time, left);
        stand
    }

    fn brew_state(stand: Brewer) -> (u16, i16, u8) {
        (
            stand.brew_time,
            stand.slots[0].unwrap().damage,
            stand.slots[3].map_or(0, |s| s.count),
        )
    }

    #[test]
    fn add038_controls_match_stock_near_completion() {
        for left in [1, 2] {
            let mut unchanged = at_brew_boundary(left);
            let mut removed = unchanged;
            let mut same_item = unchanged;
            let mut replaced = unchanged;
            removed.slots[3] = None;
            same_item.slots[3].as_mut().unwrap().count += 1;
            replaced.slots[3].as_mut().unwrap().id = 376;
            for stand in [&mut unchanged, &mut removed, &mut same_item, &mut replaced] {
                stand.tick();
            }
            assert_eq!(brew_state(removed), (0, 0, 0));
            if left == 1 {
                // The official completion tick uses the item currently in
                // the slot before checking an in-progress reagent identity.
                assert_eq!(brew_state(unchanged), (0, 16, 1));
                assert_eq!(brew_state(same_item), (0, 16, 2));
                assert_eq!(brew_state(replaced), (0, 8200, 1));
            } else {
                assert_eq!(brew_state(unchanged), (1, 0, 2));
                assert_eq!(brew_state(same_item), (1, 0, 3));
            }
        }
    }

    #[test]
    fn add038_different_reagent_with_two_ticks_left_cancels_and_rearms() {
        let mut stand = at_brew_boundary(2);
        stand.slots[3].as_mut().unwrap().id = 376;
        stand.tick();
        assert_eq!(brew_state(stand), (0, 0, 2));
        stand.tick();
        assert_eq!(brew_state(stand), (400, 0, 2));
        for _ in 0..399 {
            stand.tick();
        }
        assert_eq!(brew_state(stand), (1, 0, 2));
        stand.tick();
        assert_eq!(brew_state(stand), (0, 8200, 1));
    }

    #[test]
    fn add038_normal_number_key_update_and_saved_countdown() {
        use crate::inventory::Inventory;

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp = std::env::temp_dir().join(format!(
            "ir1710-brew-add038-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir(&temp).unwrap();
        let path = temp.join("world.brewers.json");
        let pos = (0, 64, 0);
        let initial = at_brew_boundary(2);
        let replacement = Stack {
            id: 376,
            ..initial.slots[3].unwrap()
        };
        let mut storage = Brewers::default();
        let staged = storage.staged_update(pos, initial).unwrap();
        storage.commit_staged(&path, staged).unwrap();
        let original_json = fs::read_to_string(&path).unwrap();
        assert!(!original_json.contains("active_reagent"));

        // Reload a native snapshot with the original reagent still in place.
        let mut resumed = Brewers::load(&path).unwrap();
        resumed.advance(&path, 1).unwrap();
        assert_eq!(brew_state(resumed.get(pos)), (1, 0, 2));
        resumed.advance(&path, 1).unwrap();
        assert_eq!(brew_state(resumed.get(pos)), (0, 16, 1));

        fn swap(store: &mut Brewers, at: Position, path: &Path, inventory: &mut Inventory) {
            let mut stand = store.get(at);
            assert!(inventory
                .chest_click_window(1, &mut stand.slots, 3, 0, 2)
                .is_some());
            let staged = store.staged_update(at, stand).unwrap();
            store.commit_staged(path, staged).unwrap();
        }

        for restore_original in [false, true] {
            let original = storage.staged_update(pos, initial).unwrap();
            storage.commit_staged(&path, original).unwrap();
            let mut player = Inventory::default();
            assert!(player.creative_set(36, Some(replacement)).unwrap());
            swap(&mut storage, pos, &path, &mut player);
            assert_eq!(storage.get(pos).slots[3], Some(replacement));
            if restore_original {
                swap(&mut storage, pos, &path, &mut player);
                assert_eq!(storage.get(pos).slots[3], initial.slots[3]);
            }
            // With two steps in one worker batch, a different reagent
            // cancels and re-arms, but restoring the same item completes.
            storage.advance(&path, 2).unwrap();
            let expected = if restore_original {
                (0, 16, 1)
            } else {
                (400, 0, 2)
            };
            assert_eq!(brew_state(storage.get(pos)), expected);
        }
        fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn empty_glass_bottle_is_valid_in_brewing_slots_but_cannot_brew() {
        let glass = Stack {
            id: 374,
            count: 1,
            damage: 0,
            nbt: None,
        };
        for slot in 0..3 {
            assert!(slot_accepts(slot, glass));
        }
        assert!(!slot_accepts(3, glass));
        assert!(!slot_accepts(0, Stack { count: 2, ..glass }));
        assert!(!slot_accepts(0, Stack { damage: 1, ..glass }));

        let wart = Stack { id: 372, ..glass };
        let mut stand = Brewer {
            slots: [Some(glass), None, None, Some(wart)],
            ..Brewer::default()
        };
        assert!(stand.valid());
        assert!(!stand.tick());
        assert_eq!(stand.slots[0], Some(glass));
        assert_eq!(stand.slots[3], Some(wart));
        assert_eq!(stand.brew_time, 0);

        let position = (0, 64, 0);
        let staged = Brewers::default().staged_update(position, stand).unwrap();
        let restored: Brewers = serde_json::from_slice(&staged.encoded().unwrap()).unwrap();
        assert_eq!(restored.get(position), stand);
    }
    #[test]
    fn reject_unbrewable_bottle_or_non_reagent() {
        let mut stand = Brewer::default();
        stand.slots[0] = Some(Stack {
            id: 264,
            count: 1,
            damage: 0,
            nbt: None,
        });
        assert!(!stand.valid());
        stand.slots[0] = None;
        stand.slots[3] = Some(Stack {
            id: 264,
            count: 1,
            damage: 0,
            nbt: None,
        });
        assert!(!stand.valid());
    }
}
