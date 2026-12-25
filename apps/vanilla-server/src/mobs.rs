//! Bounded Protocol 5 natural-survival entities. No external entity registry.
use crate::inventory::Stack;
use crate::multiplayer::{self, Event};
use crate::navigation;
use crate::physics;
use crate::player::PlayerPosition;
use crate::world::{LightSampler, World};
use legacy_protocol::write_varint;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

#[cfg(test)]
#[path = "mobs/issue1117_creeper_peaceful.rs"]
mod issue1117_creeper_peaceful;

const BASE_ID: i32 = 500_000;
const MAX_STEPS: u64 = 4;
const ATTACK_INTERVAL: u64 = 20;
const VANILLA_HOSTILE_CAP: usize = 70;
const VANILLA_PASSIVE_CAP: usize = 10;
// A bounded resource guard, not a per-server cap of 70: the natural mob cap
// scales with the *union* of player-centred 17x17 chunk areas.
const MAX_NATURAL_PER_CATEGORY: usize = 512;
pub(crate) const MAX_LOADED_MOBS: usize = 1024;
pub(crate) const ARROW_CAP: usize = 128;
// Natural village Iron Golem approximation (see Mobs::spawn_village_golems):
// one deterministic attempt per 600 simulated ticks (30 s) with a
// 1-in-700-equivalent roll per (seed, village, attempt window).
const VILLAGE_GOLEM_ATTEMPT_INTERVAL: u64 = 600;
const VILLAGE_GOLEM_CHANCE_DENOMINATOR: u64 = 700;
/// Horizontal radius around the village centre inside which a live Iron
/// Golem blocks a new attempt. The generated footprint spans |dx| <= 31,
/// |dz| <= 26, so a golem standing anywhere on the village still counts.
const VILLAGE_GOLEM_SCAN_RADIUS: f64 = 32.0;
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
enum Kind {
    Zombie,
    Cow,
    Pig,
    Horse,
    Sheep,
    Chicken,
    Skeleton,
    Creeper,
    Spider,
    CaveSpider,
    Enderman,
    Slime,
    Witch,
    Ghast,
    Blaze,
    ZombiePigman,
    MagmaCube,
    Villager,
    IronGolem,
    EnderDragon,
    Wither,
    Wolf,
    Ocelot,
    /// 1.7.10 species added from EntityList + per-entity sources (docs/70):
    /// Squid 94, Silverfish 60, Mooshroom 96 ("MushroomCow"), SnowMan 97,
    /// Bat 65. The Wither Skeleton is a Skeleton (protocol 51) carrying
    /// DataWatcher byte 13 = 1, modelled as its own Kind because its
    /// hitbox, fire immunity and melee effect all derive from that type.
    Squid,
    Silverfish,
    Mooshroom,
    SnowMan,
    Bat,
    WitherSkeleton,
}
impl Kind {
    fn death_name(self) -> &'static str {
        match self {
            Self::Zombie => "Zombie",
            Self::Cow => "Cow",
            Self::Pig => "Pig",
            Self::Horse => "Horse",
            Self::Sheep => "Sheep",
            Self::Chicken => "Chicken",
            Self::Skeleton => "Skeleton",
            Self::Creeper => "Creeper",
            Self::Spider => "Spider",
            Self::CaveSpider => "Cave Spider",
            Self::Enderman => "Enderman",
            Self::Slime => "Slime",
            Self::Witch => "Witch",
            Self::Ghast => "Ghast",
            Self::Blaze => "Blaze",
            Self::ZombiePigman => "Zombie Pigman",
            Self::MagmaCube => "Magma Cube",
            Self::Villager => "Villager",
            Self::IronGolem => "Iron Golem",
            Self::EnderDragon => "Ender Dragon",
            Self::Wither => "Wither",
            Self::Wolf => "Wolf",
            Self::Ocelot => "Ocelot",
            Self::Squid => "Squid",
            Self::Silverfish => "Silverfish",
            Self::Mooshroom => "Mooshroom",
            Self::SnowMan => "Snowman",
            Self::Bat => "Bat",
            Self::WitherSkeleton => "Wither Skeleton",
        }
    }
    fn protocol(self) -> u8 {
        match self {
            Self::Zombie => 54,
            Self::Cow => 92,
            Self::Pig => 90,
            Self::Horse => 100,
            Self::Sheep => 91,
            Self::Chicken => 93,
            Self::Skeleton => 51,
            Self::Creeper => 50,
            Self::Spider => 52,
            Self::CaveSpider => 59,
            Self::Enderman => 58,
            Self::Slime => 55,
            Self::Witch => 66,
            Self::Ghast => 56,
            Self::Blaze => 61,
            Self::ZombiePigman => 57,
            Self::MagmaCube => 62,
            Self::Villager => 120,
            Self::IronGolem => 99,
            Self::EnderDragon => 63,
            Self::Wither => 64,
            Self::Wolf => 95,
            Self::Ocelot => 98,
            // EntityList addMapping IDs verified from the 1.7.10 source
            // (docs/70); the Wither Skeleton shares the Skeleton id 51.
            Self::Squid => 94,
            Self::Silverfish => 60,
            Self::Mooshroom => 96,
            Self::SnowMan => 97,
            Self::Bat => 65,
            Self::WitherSkeleton => 51,
        }
    }
    /// The Java 1.7.10 `EntityList` registry name written into Anvil
    /// `Entities` compound `id` tags. Distinct from the protocol spawn
    /// packet's type id and from death messages: `EntityHorse` not `Horse`,
    /// `VillagerGolem` not `IronGolem`, `LavaSlime` not `MagmaCube`,
    /// `PigZombie` not `ZombiePigman`, `WitherBoss` not `Wither`. The table
    /// is machine-checked against the real 1.7.10 server jar's `EntityList`
    /// constant pool in `nbt_id_names_match_the_1_7_10_entity_list`
    /// (docs/71: an earlier revision claimed `ZombiePigman`, a
    /// minecraft-data comment name that the 1.7.10 jar never registers).
    /// The snapshot exporter projects exactly this name and the importer
    /// cross-checks it against the envelope's species, so a forged class
    /// label can never restore a different Mob than the one stored.
    pub(crate) fn nbt_id(self) -> &'static str {
        match self {
            Self::Zombie => "Zombie",
            Self::Cow => "Cow",
            Self::Pig => "Pig",
            Self::Horse => "EntityHorse",
            Self::Sheep => "Sheep",
            Self::Chicken => "Chicken",
            Self::Skeleton => "Skeleton",
            Self::Creeper => "Creeper",
            Self::Spider => "Spider",
            Self::CaveSpider => "CaveSpider",
            Self::Enderman => "Enderman",
            Self::Slime => "Slime",
            Self::Witch => "Witch",
            Self::Ghast => "Ghast",
            Self::Blaze => "Blaze",
            Self::ZombiePigman => "PigZombie",
            Self::MagmaCube => "LavaSlime",
            Self::Villager => "Villager",
            Self::IronGolem => "VillagerGolem",
            Self::EnderDragon => "EnderDragon",
            Self::Wither => "WitherBoss",
            Self::Wolf => "Wolf",
            // docs/71 §1 jar machine check: the jar registers `Ozelot`;
            // `Ocelot` is the 1.8-era spelling never registered in 1.7.10.
            Self::Ocelot => "Ozelot",
            // docs/70 species batch 2. The mooshroom registers as
            // `MushroomCow` and there is no `WitherSkeleton` EntityList
            // name: the wither skeleton is a Skeleton (its type rides the
            // DataWatcher byte 13 / `SkeletonType` NBT byte), so the
            // envelope label stays `Skeleton` exactly like vanilla NBT.
            Self::Squid => "Squid",
            Self::Silverfish => "Silverfish",
            Self::Mooshroom => "MushroomCow",
            Self::SnowMan => "SnowMan",
            Self::Bat => "Bat",
            Self::WitherSkeleton => "Skeleton",
        }
    }
    fn passive(self) -> bool {
        matches!(
            self,
            Self::Cow
                | Self::Pig
                | Self::Horse
                | Self::Sheep
                | Self::Chicken
                | Self::Villager
                | Self::Wolf
                | Self::Ocelot
                | Self::Mooshroom
                // 1.7.10 squid and bats never attack; both wander on their
                // own (bat flight/ceiling roost and squid water steering are
                // simplified to the shared wander, docs/70).
                | Self::Squid
                | Self::Bat
        )
    }
    /// Vanilla natural-spawn caps count animals and monsters, not villagers,
    /// golems or constructed/summoned bosses. Keeping this distinct from
    /// peaceful-safe/despawnable prevents persistent entities consuming a
    /// player's natural spawn budget.
    fn counts_toward_natural_cap(self, passive: bool) -> bool {
        if passive {
            matches!(
                self,
                Self::Cow
                    | Self::Pig
                    | Self::Horse
                    | Self::Sheep
                    | Self::Chicken
                    // Vanilla counts squid and mooshrooms toward the animal
                    // budget (EntityCreature); ambient bats are excluded.
                    | Self::Squid
                    | Self::Mooshroom
            )
        } else {
            matches!(
                self,
                Self::Zombie
                    | Self::Skeleton
                    | Self::Creeper
                    | Self::Spider
                    | Self::CaveSpider
                    | Self::Enderman
                    | Self::Slime
                    | Self::Witch
                    | Self::Ghast
                    | Self::Blaze
                    | Self::ZombiePigman
                    | Self::MagmaCube
                    // EntitySilverfish and the wither skeleton extend
                    // EntityMob, so vanilla's monster cap counts them.
                    | Self::Silverfish
                    | Self::WitherSkeleton
            )
        }
    }
    fn peaceful_safe(self) -> bool {
        // The snow golem is a constructed guardian like the iron golem: it
        // stays when Peaceful clears every hostile Mob.
        self.passive() || matches!(self, Self::IronGolem | Self::SnowMan)
    }
    /// Bosses and constructed guardians are persistent; they must never be
    /// culled by the ordinary hostile 32/128-block distance despawn rules.
    fn despawnable(self) -> bool {
        !self.peaceful_safe() && !matches!(self, Self::EnderDragon | Self::Wither)
    }
    fn splitting(self) -> bool {
        matches!(self, Self::Slime | Self::MagmaCube)
    }
    fn hostile_to_players(self) -> bool {
        !self.peaceful_safe() && !matches!(self, Self::ZombiePigman | Self::Enderman)
    }
    fn health(self) -> i16 {
        match self {
            Self::Chicken => 4,
            Self::Sheep | Self::Pig | Self::Cow => 10,
            Self::Horse => 30,
            Self::Spider => 16,
            Self::CaveSpider => 12,
            Self::Enderman => 40,
            Self::Slime | Self::MagmaCube => 1,
            Self::Witch => 26,
            Self::Ghast => 10,
            Self::Blaze | Self::ZombiePigman => 20,
            Self::Villager => 20,
            Self::IronGolem => 100,
            Self::EnderDragon => 200,
            Self::Wither => 300,
            Self::Creeper => 20,
            Self::Skeleton => 20,
            Self::Zombie => 20,
            Self::Wolf => 20,
            Self::Ocelot => 10,
            // Verified 1.7.10 applyEntityAttributes maxima (docs/70):
            // silverfish 8, bat 6, snow golem 4; squid/mooshroom are 10.
            Self::Squid => 10,
            Self::Silverfish => 8,
            Self::Mooshroom => 10,
            Self::SnowMan => 4,
            Self::Bat => 6,
            Self::WitherSkeleton => 20,
        }
    }
    fn drop(self, size: u8) -> Option<Stack> {
        let id = match self {
            Self::Zombie => 367,
            Self::Cow => 363,
            Self::Pig => 319,
            Self::Horse => 334,
            Self::Sheep => 35,
            Self::Chicken => 365,
            Self::Skeleton => 352,
            Self::Creeper => 289,
            Self::Spider | Self::CaveSpider => 287,
            Self::Enderman => 368,
            Self::Slime if size > 1 => return None,
            Self::Slime => 341,
            Self::Witch => 331,
            Self::Ghast => 370,
            Self::Blaze => 369,
            Self::ZombiePigman => 367,
            Self::MagmaCube if size > 1 => return None,
            Self::MagmaCube => 378,
            Self::IronGolem => 265,
            // Vanilla 1.7.10 Wither boss always drops one Nether Star.
            Self::Wither => 399,
            // 1.7.10 dropFewItems (docs/70): squid 1-3 ink sacs (dye 351
            // damage 0), mooshroom the cow's beef, snow golem 0-15
            // snowballs (332), wither skeleton bones. Silverfish and bats
            // drop nothing.
            Self::Squid => 351,
            Self::Mooshroom => 363,
            Self::SnowMan => 332,
            Self::WitherSkeleton => 352,
            Self::Villager
            | Self::EnderDragon
            | Self::Wolf
            | Self::Ocelot
            | Self::Silverfish
            | Self::Bat => return None,
        };
        Some(Stack {
            id,
            count: 1,
            damage: 0,
            nbt: None,
        })
    }
    fn breeding_food(self, held: i16) -> bool {
        match self {
            Self::Cow | Self::Sheep => held == 296,
            // 1.7.10 EntityMooshroom extends EntityCow: wheat breeds it.
            Self::Mooshroom => held == 296,
            Self::Pig => held == 391,
            // Java 1.7.10 horses enter love mode only with golden apples
            // or golden carrots; ordinary apples, wheat and sugar heal/tame.
            Self::Horse => matches!(held, 322 | 396),
            Self::Chicken => matches!(held, 295 | 361 | 362),
            // Java 1.7.10 wolves enter love mode with any meat item, and the
            // same meat heals a wounded tamed wolf (see `feed`). Porkchop
            // 319/320, beef 363/364, chicken 365/366, rotten flesh 367.
            Self::Wolf => matches!(held, 319 | 320 | 363 | 364 | 365 | 366 | 367),
            // Java 1.7.10 ocelots enter love mode with raw or cooked fish.
            Self::Ocelot => matches!(held, 349 | 350),
            _ => false,
        }
    }
}
/// Serde codec for the 36-byte wolf owner UUID (serde lacks array N>32 impls).
mod uuid36 {
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(bytes: &[u8; 36], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(std::str::from_utf8(bytes).unwrap_or(""))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<[u8; 36], D::Error> {
        let text = String::deserialize(deserializer)?;
        let mut out = [0u8; 36];
        let source = text.as_bytes();
        let len = source.len().min(36);
        out[..len].copy_from_slice(&source[..len]);
        Ok(out)
    }
}
fn zero_uuid() -> [u8; 36] {
    [0; 36]
}
/// A /summon CustomName stored as bytes so `Mob` stays `Copy`. The 64-byte
/// cap matches vanilla's own name limit; `len` 0 means no name was set.
#[derive(Clone, Copy, Debug)]
struct CustomName {
    bytes: [u8; 64],
    len: u8,
}
impl Default for CustomName {
    fn default() -> Self {
        Self {
            bytes: [0; 64],
            len: 0,
        }
    }
}
impl CustomName {
    fn text(&self) -> Option<&str> {
        (self.len > 0)
            .then(|| std::str::from_utf8(&self.bytes[..self.len as usize]).ok())
            .flatten()
    }
    fn set(&mut self, name: &str) {
        self.len = name.len().min(64) as u8;
        self.bytes[..self.len as usize].copy_from_slice(&name.as_bytes()[..self.len as usize]);
    }
}
/// Serde codec for the capped name buffer (serde lacks array N>32 impls).
mod name64 {
    use super::CustomName;
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(name: &CustomName, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(name.text().unwrap_or(""))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<CustomName, D::Error> {
        let text = String::deserialize(deserializer)?;
        let mut out = CustomName::default();
        out.set(&text);
        Ok(out)
    }
}
/// Java 1.7.10 EntityHorse variant types. The vanilla wire stores them in
/// DataWatcher int 19 at bits 8..=31 (`type << 8`, style bits stay zero).
/// Natural spawns and plain `/summon Horse` always produce `HORSE_VARIANT_HORSE`.
pub const HORSE_VARIANT_HORSE: u8 = 0;
/// 1.7.10 `EntityHorse.getType() == 1`: chest-capable, accepts a saddle.
pub const HORSE_VARIANT_DONKEY: u8 = 1;
/// 1.7.10 `EntityHorse.getType() == 2`: chest-capable and sterile.
pub const HORSE_VARIANT_MULE: u8 = 2;
/// The chest region size of `ContainerHorseWindow` (window slots 2..=16).
pub const HORSE_CHEST_SLOTS: usize = 15;

/// The server-owned horse storage behind the Protocol 5 window type 11
/// (`ContainerHorseInventory`): saddle slot, armour slot and the 15-slot
/// chest region that only a chested donkey or mule exposes. Everything is
/// persisted inside `<world>.mobs.json` with the Mob, so restarts, the
/// journal-recovery flow and multi-session sharing reuse the exact snapshot
/// machinery that taming and saddling already proved.
///
/// The saddle item follows this codebase's existing saddle economy (the
/// interact-saddle path and death drops both use item 329, see `Mobs::saddle`
/// and `Mob::extra_death_drops`); vanilla's 353 remains a tracked item-id
/// discrepancy outside this feature's scope.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct HorsePack {
    /// Window slot 0: exactly one saddle (item 329) or nothing.
    pub saddle: Option<Stack>,
    /// Window slot 1: exactly one horse armour (items 417..=420) or nothing.
    /// Only the plain-horse variant may wear armour in 1.7.10.
    pub armor: Option<Stack>,
    /// Window slots 2..=16: only present while `has_chest`.
    pub chest: [Option<Stack>; HORSE_CHEST_SLOTS],
    /// The 1.7.10 `hasChest` state: set once by right-clicking a chest (item
    /// 54) onto a tamed donkey or mule, and dropped as an item on death.
    pub has_chest: bool,
}

impl HorsePack {
    /// Saddle item id as used throughout this codebase (see the struct doc).
    pub const SADDLE_ITEM: i16 = 329;
    /// 1.7.10 `Item.chest` id that equips the donkey/mule chest.
    pub const CHEST_ITEM: i16 = 54;

    /// Java 1.7.10 `EntityHorse.getArmorItemMeta` backing items: leather,
    /// iron, gold and diamond horse armour.
    pub fn accepts_armor(id: i16) -> bool {
        matches!(id, 417..=420)
    }

    /// The vanilla storage length: `hasChest ? 15 + 2 : 2`. The Protocol 5
    /// window item count and the click engine both key off this value.
    pub fn storage_len(&self) -> usize {
        if self.has_chest {
            2 + HORSE_CHEST_SLOTS
        } else {
            2
        }
    }

    /// The storage slots in window order: saddle, armour, then the chest
    /// region only while chested — matching `EntityHorse.getSizeInventory`.
    pub fn window_slots(&self) -> Vec<Option<Stack>> {
        let mut slots = Vec::with_capacity(self.storage_len());
        slots.push(self.saddle);
        slots.push(self.armor);
        if self.has_chest {
            slots.extend_from_slice(&self.chest);
        }
        slots
    }

    /// Re-validate a click-engine result against the 1.7.10 container rules.
    /// The client never dictates the layout: the length must match the
    /// stored `has_chest`, the saddle slot accepts one saddle item only, the
    /// armour slot one armour item and only on the plain-horse variant, and
    /// the chest region exists for donkeys and mules only. A false return
    /// means the caller must discard the whole click.
    pub fn validate(variant: u8, has_chest: bool, slots: &[Option<Stack>]) -> bool {
        let expected = if has_chest { 2 + HORSE_CHEST_SLOTS } else { 2 };
        if slots.len() != expected {
            return false;
        }
        let saddle_ok = match slots.first().copied().flatten() {
            None => true,
            Some(item) => item.count == 1 && item.id == Self::SADDLE_ITEM,
        };
        if !saddle_ok {
            return false;
        }
        let armor_ok = match slots.get(1).copied().flatten() {
            None => true,
            Some(item) => {
                item.count == 1 && variant == HORSE_VARIANT_HORSE && Self::accepts_armor(item.id)
            }
        };
        if !armor_ok {
            return false;
        }
        if has_chest {
            if !matches!(variant, HORSE_VARIANT_DONKEY | HORSE_VARIANT_MULE) {
                return false;
            }
            if slots[2..]
                .iter()
                .any(|slot| slot.is_some_and(|item| item.count == 0))
            {
                return false;
            }
        }
        true
    }
}

/// The curated `/summon` NBT subset handed over by `commands`; each field
/// maps to exactly one 1.7.10 entity concept (DataWatcher name pair, the
/// NoAI AI tag, the EntityHorse Tamed/Variant pair). Full SNBT, items and
/// boss data remain out of scope.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SummonOptions {
    pub custom_name: Option<String>,
    pub name_visible: bool,
    pub no_ai: bool,
    /// 1.7.10 `/summon ... {Tamed:1}`; accepted for horses only.
    pub tamed: bool,
    /// 1.7.10 `/summon ... {Variant:n}` horse type (0..=2); horses only.
    pub variant: u8,
    /// 1.7.10 `/summon ... {ChestedHorse:1}`; the donkey/mule storage flag.
    /// Vanilla EntityHorse#readEntityFromNBT reads `ChestedHorse`; a plain
    /// horse ignores the tag because saddle and chest are mutually
    /// exclusive. Required for the chested-storage GUI window to exist.
    pub chested: bool,
    /// 1.7.10 `/summon ... {Profession:n}` villager profession (0..=4);
    /// villagers only. Vanilla EntityVillager#readEntityFromNBT reads the
    /// `Profession` int, so an explicit tag must pin the trade table. An
    /// absent tag keeps vanilla's random per-spawn assignment.
    pub profession: Option<u8>,
    /// 1.7.10 `/summon Skeleton ... {SkeletonType:n}` (0 skeleton, 1 wither
    /// skeleton); vanilla EntitySkeleton#readEntityFromNBT reads the
    /// `SkeletonType` byte. Skeletons only 窶・every other entity ignores the
    /// tag. Type 1 renders the wither skeleton, stands 2.34 tall, is immune
    /// to fire and burns its melee victims.
    pub skeleton_type: Option<u8>,
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
struct Mob {
    id: i32,
    kind: Kind,
    position: PlayerPosition,
    health: i16,
    hit_tick: u64,
    /// 1.7.10 hit impulse is runtime motion, not persistent world-state data.
    #[serde(skip)]
    knockback: [f64; 3],
    /// Consecutive simulated ticks outside every player's 32-block safe zone.
    /// Missing in older snapshots, so default to a fresh despawn grace period.
    #[serde(default)]
    far_from_player_ticks: u32,
    bite_tick: u64,
    fuse: u8,
    /// Client fuse direction (DataWatcher byte 16). Rebuild from the actual
    /// line of sight on the next tick after loading a Mob snapshot.
    #[serde(skip)]
    creeper_igniting: bool,
    /// 1.7.10 EntityCreeper DataWatcher byte 17 (`getPowered`, NBT tag
    /// `powered`): a lightning strike charges the creeper permanently and
    /// doubles the radius of its blast. Verified against decompiled 1.7.10
    /// EntityCreeper (entityInit/getPowered/NBT all use index 17, docs/65).
    #[serde(default)]
    creeper_powered: bool,
    breed_tick: u64,
    /// The 600-tick vanilla love window; absent in older snapshots.
    #[serde(default)]
    love_until: u64,
    baby: bool,
    age_ticks: u32,
    waypoint: Option<PlayerPosition>,
    sheared: bool,
    next_egg_tick: u64,
    profession: u8,
    /// Merchant trades completed per list entry and the accumulated villager
    /// XP (#1131). 1.7.10 assigns the profession at spawn, so the trade
    /// history belongs to this entity and survives restarts in the snapshot.
    #[serde(default)]
    trade_uses: [u8; crate::villager_trades::MAX_OFFERS],
    #[serde(default)]
    trade_xp: u32,
    size: u8,
    anger_until: u64,
    // Transient local light decision. Recomputed from the actual world each
    // server tick; do not persist a stale day/night aggression state.
    #[serde(skip)]
    bright_spider: bool,
    #[serde(default)]
    zombie_villager: bool,
    #[serde(default)]
    can_break_wooden_doors: bool,
    #[serde(default)]
    door_break_target: Option<[i32; 3]>,
    #[serde(default)]
    door_break_started: u64,
    #[serde(default)]
    saddled: bool,
    /// Horse inventory (saddle/armour/chest) for `Kind::Horse`; ignored by
    /// every other kind and by pigs (the pig saddle stays the flag above).
    /// Defaults keep every pre-feature `<world>.mobs.json` loadable.
    #[serde(default)]
    pack: HorsePack,
    /// EntityHorse variant type (0 horse, 1 donkey, 2 mule); wire value is
    /// `type << 8` at DataWatcher int 19.
    #[serde(default)]
    variant: u8,
    #[serde(default)]
    tamed: bool,
    #[serde(default)]
    tame_progress: u8,
    /// 1.7.10 EntityWolf owner identity: the offline-mode player UUID string
    /// (DataWatcher index 20) stored as its 36 ASCII bytes so Mob stays Copy.
    /// `owner_bound` distinguishes "no owner" from the all-zero array, and
    /// ownership persists across restarts through the JSON snapshot.
    #[serde(default = "zero_uuid", with = "uuid36")]
    owner: [u8; 36],
    #[serde(default)]
    owner_bound: bool,
    /// DataWatcher byte 16 bit 0x10. A sitting wolf never wanders or follows.
    #[serde(default)]
    sitting: bool,
    /// DataWatcher int 19 low byte: collar colour, synced to every tracker.
    #[serde(default)]
    collar: u8,
    /// Transient attack command target; the owner re-issues it each swing.
    #[serde(skip)]
    attack_target: Option<i32>,
    #[serde(default)]
    fence_anchor: Option<[i32; 3]>,
    #[serde(skip)]
    rider: Option<i32>,
    /// Spider jockey only: the vehicle Mob this entity rides. Mirrors the
    /// `rider` link from the passenger side (instead of marking the spider
    /// as ridden) so the jockey's spider keeps its own hunt AI and the
    /// player-mount suppression at `rider` stays untouched. Runtime-only
    /// like `rider`: each entity persists individually to
    /// `<world>.mobs.json`, so a restart un-jockeys the pair and the
    /// skeleton walks on its own.
    #[serde(skip)]
    mount: Option<i32>,
    #[serde(skip)]
    leash_holder: Option<i32>,
    #[serde(skip)]
    last_ride_tick: u64,
    /// /summon CustomName: the 1.7.10 Entity DataWatcher string at index 2.
    #[serde(default, with = "name64")]
    custom_name: CustomName,
    /// DataWatcher byte index 3: render the nametag without a crosshair.
    #[serde(default)]
    name_visible: bool,
    /// /summon NoAI: the server simulation never walks, targets, bites,
    /// ignites, breeds or breaks doors for this Mob. Block push-out, damage
    /// and the hit flash stay active, as they are physics, not AI.
    #[serde(default)]
    no_ai: bool,
}
impl Mob {
    /// The single persisted-row contract, shared by [`Mobs::load_or_new`] and
    /// the Anvil `Entities` snapshot decoder (docs/69) exactly like
    /// `Hanging::valid` (docs/66) and `StoredBoat::valid` (docs/68): tame
    /// progress inside the vanilla 0..=20 window, the saddle flag only on
    /// the two saddlable species this store models, fence anchors only on
    /// passives, a finite in-bounds position, positive health inside the
    /// boss ceiling (Wither's 300), and splitting cubes restricted to the
    /// three real sizes. The id checks (BASE_ID floor, map-key agreement,
    /// the 1_000_000 next-id headroom) stay with the store, which owns the
    /// shared ID space.
    fn valid(&self) -> bool {
        self.tame_progress <= 20
            && (matches!(self.kind, Kind::Pig | Kind::Horse) || !self.saddled)
            && (self.fence_anchor.is_none() || self.kind.passive())
            && self.position.is_valid()
            && self.health > 0
            && self.health <= 300
            && (!self.kind.splitting() || matches!(self.size, 1 | 2 | 4))
    }
    fn spawn(self) -> Event {
        let mut body = Vec::new();
        write_varint(self.id as u32, &mut body);
        body.push(self.kind.protocol());
        for p in [self.position.x, self.position.y, self.position.z] {
            body.extend_from_slice(&((p * 32.0).floor() as i32).to_be_bytes());
        }
        body.extend_from_slice(&[0, 0, 0]);
        for _ in 0..3 {
            body.extend_from_slice(&0i16.to_be_bytes());
        }
        body.extend_from_slice(&[0, 0]); // flags byte
        if self.baby {
            if matches!(self.kind, Kind::Zombie | Kind::ZombiePigman) {
                // Zombie and pig-zombie use a byte child flag at index 12.
                // Sending the ageable-mob integer here makes 1.7.10's
                // EntityZombie cast the watcher value to Byte and crash.
                body.extend_from_slice(&[12, 1]);
            } else {
                // Other ageable mobs encode their growing age as an integer.
                body.push((2 << 5) | 12); // metadata index 12, type 2 (int)
                body.extend_from_slice(&(-24000i32).to_be_bytes());
            }
        }
        if self.kind == Kind::Zombie && self.zombie_villager {
            // Protocol 5 / Java 1.7.10: zombie DataWatcher byte 13
            // distinguishes infected villagers from ordinary zombies.
            body.extend_from_slice(&[13, 1]);
        }
        if self.kind.splitting() {
            body.push(16); // DataWatcher byte index 16: slime/magma cube size
            body.push(self.size);
        }
        if self.kind == Kind::Villager {
            body.push((2 << 5) | 16); // profession integer: farmer (0)
            body.extend_from_slice(&i32::from(self.profession).to_be_bytes());
        }
        if self.kind == Kind::Creeper {
            // Protocol 5 / 1.7.10: DataWatcher byte 16, -1 idle or 1 igniting.
            body.extend_from_slice(&[16, if self.creeper_igniting { 1 } else { 255 }]);
            if self.creeper_powered {
                // EntityCreeper DataWatcher byte 17 (verified 1.7.10):
                // charged. Uncharged spawn packets stay byte-identical.
                body.extend_from_slice(&[17, 1]);
            }
        }
        if self.kind == Kind::WitherSkeleton {
            // EntitySkeleton DataWatcher byte 13 = skeleton type
            // (verified 1.7.10, docs/70): 1 renders the black wither
            // skeleton. Squid/silverfish/snow golem/bat have no non-default
            // watcher entries here, so their spawns stay byte-plain.
            body.push(13);
            body.push(1);
        }
        if self.kind == Kind::Sheep {
            body.push(16); // sheep colour + sheared bit (byte metadata)
            body.push(if self.sheared { 0x10 } else { 0 });
        }
        if self.kind == Kind::Pig {
            body.push(16); // pig saddle metadata byte
            body.push(u8::from(self.saddled));
        }
        if self.kind == Kind::Horse {
            body.push((2 << 5) | 16); // horse flags int
            body.extend_from_slice(&self.horse_flags().to_be_bytes());
            body.push((2 << 5) | 19); // variant int: type << 8, style bits 0
            body.extend_from_slice(&(i32::from(self.variant) << 8).to_be_bytes());
        }
        if self.kind == Kind::Wolf {
            // Java 1.7.10 EntityDataWatcher: byte 16 (0x02 tamed, 0x10 sitting),
            // int 19 (collar colour, +256 while tamed) and string 20 (owner UUID).
            self.push_wolf_fields(&mut body);
        }
        if self.kind == Kind::Ocelot {
            // Java 1.7.10 EntityOcelot: byte 16 (0x02 sitting, 0x04 tamed)
            // and string 19 (owner UUID).
            self.push_ocelot_fields(&mut body);
        }
        if let Some(name) = self.custom_name.text() {
            // Java 1.7.10 Entity: string index 2 (custom name) and byte
            // index 3 (always render the nametag). Trackers draw the tag
            // from these; a re-tracked player sees the same name.
            body.push((5 << 5) | 2);
            write_varint(name.len() as u32, &mut body);
            body.extend_from_slice(name.as_bytes());
            body.push(3);
            body.push(u8::from(self.name_visible));
        }
        // All living mobs expose health as a float at DataWatcher index 6,
        // not only bosses. New joiners must observe the current shared HP.
        body.push((3 << 5) | 6);
        body.extend_from_slice(&f32::from(self.health).to_be_bytes());
        body.push(0x7f);
        Event { id: 0x0f, body }
    }
    /// Java 1.7.10 EntityHorse DataWatcher int 16: bit 1 tamed, bit 2
    /// saddled, bit 6 bedecked (armour equipped) and bit 7 chested. Both the
    /// spawn packet and every equipment update reuse this one encoding.
    fn horse_flags(self) -> i32 {
        (i32::from(self.tamed) * 2)
            | (i32::from(self.saddled) * 4)
            | (i32::from(self.pack.armor.is_some()) * 0x40)
            | (i32::from(self.pack.has_chest) * 0x80)
    }
    fn mount_metadata(self) -> Event {
        let mut body = self.id.to_be_bytes().to_vec();
        if self.kind == Kind::Horse {
            body.push((2 << 5) | 16);
            body.extend_from_slice(&self.horse_flags().to_be_bytes());
        } else {
            body.push(16);
            body.push(u8::from(self.saddled));
        }
        body.push(0x7f);
        Event { id: 0x1c, body }
    }
    /// Protocol 5 Entity Metadata (0x1C): server-authoritative current HP.
    fn health_metadata(self) -> Event {
        let mut body = self.id.to_be_bytes().to_vec();
        body.push((3 << 5) | 6); // DataWatcher index 6, float
        body.extend_from_slice(&f32::from(self.health.max(0)).to_be_bytes());
        body.push(0x7f);
        Event { id: 0x1c, body }
    }
    /// Shared DataWatcher encoding for the three wolf fields, used by both
    /// the spawn packet and later state updates so trackers never diverge.
    fn push_wolf_fields(&self, body: &mut Vec<u8>) {
        body.push(16); // byte: 0x02 tamed | 0x10 sitting
        let flags = (u8::from(self.tamed) * 0x02) | (u8::from(self.sitting) * 0x10);
        body.push(flags);
        body.push((2 << 5) | 19); // int: collar colour + 0x100 while tamed
        let collar = i32::from(self.collar) + if self.tamed { 256 } else { 0 };
        body.extend_from_slice(&collar.to_be_bytes());
        body.push((5 << 5) | 20); // string: owner UUID, empty while untamed
        let owner = self.owner_uuid().unwrap_or("");
        write_varint(owner.len() as u32, body);
        body.extend_from_slice(owner.as_bytes());
    }
    fn wolf_state_update(&self) -> Event {
        let mut body = self.id.to_be_bytes().to_vec();
        self.push_wolf_fields(&mut body);
        body.push(0x7f);
        Event { id: 0x1c, body }
    }
    /// The bound owner's UUID string, or None while unowned. Only a canonical
    /// 36-character ASCII UUID (as `offline_uuid` renders) can ever be bound.
    fn owner_uuid(&self) -> Option<&str> {
        self.owner_bound
            .then(|| std::str::from_utf8(&self.owner).ok())
            .flatten()
    }
    /// Java 1.7.10 EntityOcelot DataWatcher: byte 16 (0x02 sitting, 0x04
    /// tamed) and string 19 (owner UUID). Note the sitting/tamed bits and the
    /// owner index differ from the wolf, so trackers must not share encoders.
    fn push_ocelot_fields(&self, body: &mut Vec<u8>) {
        body.push(16);
        let flags = (u8::from(self.tamed) * 0x04) | (u8::from(self.sitting) * 0x02);
        body.push(flags);
        body.push((5 << 5) | 19); // string: owner UUID, empty while wild
        let owner = self.owner_uuid().unwrap_or("");
        write_varint(owner.len() as u32, body);
        body.extend_from_slice(owner.as_bytes());
    }
    fn ocelot_state_update(&self) -> Event {
        let mut body = self.id.to_be_bytes().to_vec();
        self.push_ocelot_fields(&mut body);
        body.push(0x7f);
        Event { id: 0x1c, body }
    }
    /// The DataWatcher update for whichever tamed pet kind this Mob is.
    fn pet_state_update(&self) -> Event {
        match self.kind {
            Kind::Ocelot => self.ocelot_state_update(),
            _ => self.wolf_state_update(),
        }
    }
    /// Update the server fuse timer once per simulated 20TPS tick.
    /// Return the DataWatcher transition only on ignition/defusing, so the
    /// 1.7.10 client renders the fuse without spamming metadata packets.
    fn step_creeper_fuse(&mut self, ignite: bool) -> Option<Event> {
        if self.kind != Kind::Creeper {
            return None;
        }
        let previous = self.creeper_igniting;
        self.creeper_igniting = ignite;
        self.fuse = if ignite {
            self.fuse.saturating_add(1).min(30)
        } else {
            self.fuse.saturating_sub(1)
        };
        if previous == ignite {
            return None;
        }
        let mut body = self.id.to_be_bytes().to_vec();
        body.extend_from_slice(&[16, if ignite { 1 } else { 255 }, 0x7f]);
        Some(Event { id: 0x1c, body })
    }
    /// Broadcast a creeper that lightning just charged. 1.7.10
    /// EntityCreeper.onStruckByLightning writes DataWatcher byte 17 = 1 and
    /// the client tints the mob with the electric aura; only a survivor needs
    /// the update, so this fires exactly once per entity per strike.
    fn creeper_charged_update(self) -> Event {
        let mut body = self.id.to_be_bytes().to_vec();
        body.extend_from_slice(&[17, 1, 0x7f]);
        Event { id: 0x1c, body }
    }

    fn status(self, value: u8) -> Event {
        let mut body = self.id.to_be_bytes().to_vec();
        body.push(value);
        Event { id: 0x1a, body }
    }
    /// Protocol 5 S12 Entity Velocity: i32 entity ID and three i16 speeds (x8000).
    fn velocity_packet(self) -> Event {
        let mut body = Vec::with_capacity(10);
        body.extend_from_slice(&self.id.to_be_bytes());
        for velocity in self.knockback {
            let value = (velocity * 8000.0)
                .round()
                .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
            body.extend_from_slice(&value.to_be_bytes());
        }
        Event { id: 0x12, body }
    }

    /// Vanilla-style living-entity hit impulse: away from the attacker, with
    /// half of any existing motion retained and upward speed capped at 0.4.
    fn knockback_from(&mut self, attacker: PlayerPosition) -> Event {
        let dx = self.position.x - attacker.x;
        let dz = self.position.z - attacker.z;
        let length = dx.hypot(dz);
        // Identical positions are possible in multiplayer and must not cause NaNs.
        let (x, z) = if length > 1e-6 {
            (dx / length, dz / length)
        } else if self.id & 1 == 0 {
            (1.0, 0.0)
        } else {
            (-1.0, 0.0)
        };
        self.knockback[0] = (self.knockback[0] * 0.5 + x * 0.4).clamp(-0.8, 0.8);
        self.knockback[1] = (self.knockback[1] * 0.5 + 0.4).min(0.4);
        self.knockback[2] = (self.knockback[2] * 0.5 + z * 0.4).clamp(-0.8, 0.8);
        self.waypoint = None;
        self.velocity_packet()
    }

    /// Integrate an authoritative 20Hz knockback step, stopping at the actual
    /// species hitbox rather than teleporting through a solid block. Resolve
    /// each axis separately so a wall does not cancel sliding along it.
    fn tick_knockback(&mut self, world: &World) -> Option<PlayerPosition> {
        let original = self.position;
        let (half_width, height) = projectile_hitbox(self);
        for axis in [0usize, 2, 1] {
            let velocity = self.knockback[axis];
            if velocity.abs() < 0.001 {
                continue;
            }
            let origin = self.position;
            let steps = (velocity.abs() / 0.2).ceil() as usize;
            let mut clear_fraction = 0.0;
            let mut collision = false;
            for step in 1..=steps {
                let fraction = step as f64 / steps as f64;
                let mut candidate = origin;
                match axis {
                    0 => candidate.x += velocity * fraction,
                    1 => candidate.y += velocity * fraction,
                    _ => candidate.z += velocity * fraction,
                }
                if !candidate.is_valid()
                    || physics::collides_sized(world, &candidate, half_width, height)
                {
                    let mut low = clear_fraction;
                    let mut high = fraction;
                    // Resolve the face within a fraction of one block; no
                    // tunnelling through thin partial blocks or floor jitter.
                    for _ in 0..12 {
                        let mid = (low + high) * 0.5;
                        let mut probe = origin;
                        match axis {
                            0 => probe.x += velocity * mid,
                            1 => probe.y += velocity * mid,
                            _ => probe.z += velocity * mid,
                        }
                        if probe.is_valid()
                            && !physics::collides_sized(world, &probe, half_width, height)
                        {
                            low = mid;
                        } else {
                            high = mid;
                        }
                    }
                    clear_fraction = low;
                    collision = true;
                    break;
                }
                clear_fraction = fraction;
            }
            match axis {
                0 => self.position.x += velocity * clear_fraction,
                1 => self.position.y += velocity * clear_fraction,
                _ => self.position.z += velocity * clear_fraction,
            }
            if collision {
                self.knockback[axis] = 0.0;
            }
        }
        // Ordinary living mobs slow down and fall. Flying species keep their
        // vertical lift but still lose horizontal impulse through drag.
        self.knockback[0] *= 0.6;
        self.knockback[2] *= 0.6;
        let flying = matches!(
            self.kind,
            Kind::Ghast | Kind::Blaze | Kind::Wither | Kind::EnderDragon
        );
        if !flying {
            if physics::supported(world, &self.position) && self.knockback[1] <= 0.0 {
                self.knockback[1] = 0.0;
            } else {
                self.knockback[1] = (self.knockback[1] - 0.08) * 0.98;
            }
        } else {
            self.knockback[1] *= 0.6;
        }
        for component in &mut self.knockback {
            if component.abs() < 0.01 {
                *component = 0.0;
            }
        }
        (distance_3d(original, self.position) > 1e-7).then_some(self.position)
    }

    fn attack_animation(self) -> Event {
        // 1.7.10 S0B Animation: entity ID VarInt, animation 0 (swing arm).
        let mut body = Vec::with_capacity(6);
        write_varint(self.id as u32, &mut body);
        body.push(0);
        Event { id: 0x0b, body }
    }
    fn death_drop(self) -> Option<(Stack, (i32, i32, i32))> {
        // Baby farm animals produce neither adult meat nor wool. Sheared
        // sheep cannot drop a second wool block on death.
        if (self.baby && self.kind.passive()) || (self.kind == Kind::Sheep && self.sheared) {
            return None;
        }
        let mut stack = self.kind.drop(self.size)?;
        // Vanilla 1.7.10 drops are not a guaranteed one item for every mob.
        // Use a reproducible roll from the server-owned entity and death tick.
        // Looting, rare drops and cooked loot are tracked separately in C26.
        let roll = hash(self.id as u64 ^ self.hit_tick.rotate_left(17) ^ 0x2f56a163);
        stack.count = match self.kind {
            Kind::Cow | Kind::Pig | Kind::Mooshroom => (1 + roll % 3) as u8,
            Kind::Horse => ((roll >> 4) % 3) as u8, // 0-2 leather, not guaranteed
            Kind::Zombie | Kind::Skeleton | Kind::Creeper | Kind::Spider | Kind::CaveSpider => {
                ((roll >> 4) % 3) as u8
            }
            Kind::Enderman | Kind::Ghast | Kind::Blaze => ((roll >> 6) % 2) as u8,
            // dropFewItems loops (docs/70): squid rand(3)+1 = 1-3 ink sacs,
            // snow golem rand(16) = 0-15 snowballs, wither skeleton 0-2
            // bones like the ordinary skeleton.
            Kind::Squid => (1 + roll % 3) as u8,
            Kind::SnowMan => (roll % 16) as u8,
            Kind::WitherSkeleton => ((roll >> 4) % 3) as u8,
            _ => stack.count,
        };
        (stack.count > 0).then_some(self.drop_stack(stack))
    }
    fn drop_stack(self, stack: Stack) -> (Stack, (i32, i32, i32)) {
        (
            stack,
            (
                self.position.x.floor() as i32,
                self.position.y.floor() as i32,
                self.position.z.floor() as i32,
            ),
        )
    }
    /// Secondary common drops are separate server-owned stacks, never an
    /// overwrite of the primary drop. Babies cannot produce adult loot.
    fn extra_death_drops(self) -> Vec<(Stack, (i32, i32, i32))> {
        if self.baby && self.kind.passive() {
            return Vec::new();
        }
        // Saddles are persistent equipment, not random creature loot. Drop
        // exactly one on death for both rideable species, never at despawn.
        // Java 1.7.10 EntityHorse.dropEquipment additionally returns the
        // armour, the chest item and every stored chest stack on death.
        if self.kind == Kind::Horse {
            let mut stacks = Vec::new();
            if self.saddled {
                stacks.push(Stack {
                    id: HorsePack::SADDLE_ITEM,
                    count: 1,
                    damage: 0,
                    nbt: None,
                });
            }
            if let Some(armor) = self.pack.armor {
                stacks.push(armor);
            }
            if self.pack.has_chest {
                stacks.push(Stack {
                    id: HorsePack::CHEST_ITEM,
                    count: 1,
                    damage: 0,
                    nbt: None,
                });
                stacks.extend(self.pack.chest.iter().copied().flatten());
            }
            return stacks
                .into_iter()
                .map(|stack| self.drop_stack(stack))
                .collect();
        }
        if self.saddled && self.kind == Kind::Pig {
            return vec![self.drop_stack(Stack {
                id: 329,
                count: 1,
                damage: 0,
                nbt: None,
            })];
        }
        let roll = hash(self.id as u64 ^ self.hit_tick.rotate_left(17) ^ 0xb52c8c91);
        let (id, count) = match self.kind {
            Kind::Cow | Kind::Mooshroom => (334, (roll % 3) as u8), // 0-2 leather
            Kind::Chicken => (288, (roll % 3) as u8),               // 0–2 feathers
            Kind::Skeleton => (262, (roll % 3) as u8),              // 0–2 arrows
            // 1.7.10 EntitySkeleton type 1 also drops one coal on 1-in-3
            // (dropFewItems `rand.nextInt(3) == 0`); the stone sword is
            // spawn equipment this engine does not model (docs/70).
            Kind::WitherSkeleton => (263, u8::from(roll.is_multiple_of(3))),
            _ => return Vec::new(),
        };
        if count == 0 {
            Vec::new()
        } else {
            vec![self.drop_stack(Stack {
                id,
                count,
                damage: 0,
                nbt: None,
            })]
        }
    }
    fn experience_on_player_kill(self) -> u16 {
        if self.baby && self.kind.passive() {
            0
        } else {
            match self.kind {
                Kind::EnderDragon => 12_000,
                Kind::Wither => 50,
                _ if self.kind.passive() => 2,
                _ => 5,
            }
        }
    }
    fn nearby(self, position: PlayerPosition, radius: f64) -> bool {
        let dx = self.position.x - position.x;
        let dz = self.position.z - position.z;
        let dy = self.position.y - position.y;
        dx * dx + dy * dy + dz * dz <= radius * radius
    }
}
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
enum ProjectileKind {
    #[default]
    Arrow,
    WitchPotion,
    GhastFireball,
    BlazeFireball,
    WitherSkull,
}
impl ProjectileKind {
    fn protocol(self) -> u8 {
        match self {
            Self::Arrow => 60,
            Self::WitchPotion => 73,
            Self::GhastFireball => 63,
            Self::BlazeFireball => 64,
            Self::WitherSkull => 66,
        }
    }
    fn gravity(self) -> f64 {
        match self {
            Self::Arrow => 0.05,
            Self::WitchPotion => 0.05,
            _ => 0.0,
        }
    }
    /// The Java 1.7.10 `EntityList` registry name of each projectile row the
    /// arrow store can hold (docs/71), machine-checked against the real
    /// 1.7.10 server jar's `EntityList` constant pool: the ghast's fireball
    /// registers as `Fireball`, the blaze's as `SmallFireball`, and witch
    /// potions as `ThrownPotion` — never the modern `SplashPotion`. The
    /// snapshot exporter projects exactly this name and the importer
    /// cross-checks it against the envelope's kind, so a GhastFireball
    /// payload behind an `Arrow` label refuses.
    pub(crate) fn nbt_id(self) -> &'static str {
        match self {
            Self::Arrow => "Arrow",
            Self::WitchPotion => "ThrownPotion",
            Self::GhastFireball => "Fireball",
            Self::BlazeFireball => "SmallFireball",
            Self::WitherSkull => "WitherSkull",
        }
    }
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
struct Arrow {
    id: i32,
    position: PlayerPosition,
    velocity: [f64; 3],
    shooter: Option<i32>,
    // Preserve the firing Mob's species even if it despawns before impact.
    #[serde(default)]
    shooter_kind: Option<Kind>,
    hostile: bool,
    #[serde(default)]
    kind: ProjectileKind,
    age: u16,
    damage: u8,
    /// A Ghast fireball that a player has deflected (1.7.10
    /// EntityFireball.attackEntityFrom). Vanilla swaps the shootingEntity
    /// to the attacker, which also voids the shooter collision exclusion;
    /// this flag is the repo stand-in so the return trip may hit the Ghast
    /// itself while attribution stays with the original source.
    #[serde(default)]
    reflected: bool,
}
impl Arrow {
    /// The single persisted-arrow contract, shared by [`Mobs::load_or_new`]
    /// and the Anvil `Entities` snapshot decoder (docs/71), exactly like
    /// `Mob::valid`: finite in-bounds position, the 100-tick age bound the
    /// arrow worker despawns at, and finite velocity inside 8 blocks/tick
    /// (the fastest dispenser shot stays well under this).
    fn valid(&self) -> bool {
        self.position.is_valid()
            && self.age < 100
            && self
                .velocity
                .iter()
                .all(|v| v.is_finite() && v.abs() <= 8.0)
    }
    fn spawn(self) -> Event {
        let mut body = Vec::new();
        write_varint(self.id as u32, &mut body);
        body.push(self.kind.protocol()); // Protocol 5 spawn object
        for p in [self.position.x, self.position.y, self.position.z] {
            body.extend_from_slice(&((p * 32.0).floor() as i32).to_be_bytes());
        }
        body.extend_from_slice(&[0, 0]);
        body.extend_from_slice(&self.shooter.unwrap_or(0).to_be_bytes());
        if self.shooter.is_some() {
            for speed in self.velocity {
                body.extend_from_slice(
                    &((speed * 8000.0).clamp(-32768.0, 32767.0) as i16).to_be_bytes(),
                );
            }
        }
        Event { id: 0x0e, body }
    }
}
#[derive(Debug)]
pub struct Attack {
    pub events: Vec<Event>,
    pub drop: Option<(Stack, (i32, i32, i32))>,
    pub experience: u32,
}
/// Source attribution is observation-only and never changes damage numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DamageOrigin {
    Mob {
        kind: &'static str,
        entity_id: i32,
    },
    Projectile {
        kind: &'static str,
        shooter_kind: Option<&'static str>,
        shooter_id: Option<i32>,
    },
    Explosion {
        kind: &'static str,
        source_id: Option<i32>,
    },
    WitherEffect,
    /// A weather bolt (docs/65 §8). Verified 1.7.10 semantics: the strike
    /// runs `Entity.onStruckByLightning` - 5 damage through `DamageSource.inFire`
    /// (armour applies) plus 8 seconds of burning. This server queues the 5
    /// through the same blast pipeline, so difficulty scaling applies and
    /// the burning state is skipped: both are recorded deviations. The
    /// attribution itself is exact.
    Lightning,
    Mixed,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlayerHit {
    pub amount: u8,
    pub origin: DamageOrigin,
}

#[derive(Debug)]
pub struct Explosion {
    pub position: PlayerPosition,
    pub radius: f64,
    pub origin: DamageOrigin,
}
impl Explosion {
    pub fn packet(&self) -> Event {
        let mut body = Vec::new();
        for v in [self.position.x, self.position.y, self.position.z] {
            body.extend_from_slice(&(v as f32).to_be_bytes());
        }
        body.extend_from_slice(&(self.radius as f32).to_be_bytes());
        body.extend_from_slice(&0i32.to_be_bytes()); // block records arrive as S23 updates
        for _ in 0..3 {
            body.extend_from_slice(&0.0f32.to_be_bytes());
        }
        Event { id: 0x27, body }
    }
}
/// Optional Entity Metadata together with a changed grass block coordinate.
pub type GrazingUpdate = (Option<Event>, (i32, i32, i32));

#[derive(Default, Debug, Deserialize, Serialize)]
pub struct Mobs {
    entities: BTreeMap<i32, Mob>,
    arrows: BTreeMap<i32, Arrow>,
    orbs: BTreeMap<i32, (PlayerPosition, u16, u64)>,
    #[serde(skip)]
    pending_hits: Vec<(PlayerPosition, u8, u64, DamageOrigin)>,
    #[serde(skip)]
    pending_blast_damage: BTreeMap<i32, (u8, DamageOrigin)>,
    /// Ten-tick post-hit immunity is per authenticated player, not per Mob.
    #[serde(skip)]
    last_player_damage_tick: BTreeMap<i32, u64>,
    #[serde(skip)]
    pending_drops: Vec<(Stack, (i32, i32, i32))>,
    /// Wooden buttons touched by an Arrow projectile this tick. Arrow
    /// simulation only borrows the world read-only, so the session loop
    /// drains these and applies each press with World::press_button_by_arrow.
    #[serde(skip)]
    pending_button_presses: Vec<(i32, i32, i32)>,
    #[serde(skip)]
    pending_effects: Vec<(PlayerPosition, u8, u16, u64)>,
    // Melee effects are keyed by the authenticated player Entity ID, never
    // by a position that multiple players can occupy simultaneously.
    #[serde(skip)]
    pending_target_effects: BTreeMap<i32, (u8, u16, u64)>,
    /// Server-produced 1.7.10 arm swings, emitted only after a real melee hit.
    #[serde(skip)]
    pending_melee_animations: Vec<Event>,
    #[serde(skip)]
    active_effects: BTreeMap<i32, (u8, u64, u64)>,
    #[serde(skip)]
    explosions: Vec<Explosion>,
    last_tick: u64,
    #[serde(default)]
    last_graze_tick: u64,
    /// Next eligible spawn tick per spawner coordinate. Persist across restarts
    /// so reconnecting players cannot reset a dungeon's spawn cooldown.
    #[serde(default)]
    spawner_next_tick: BTreeMap<String, u64>,
    /// Vanilla 1.7.10 `TileEntityMobSpawner` parameters preserved losslessly
    /// through Anvil import. Spawners without an override keep the derived
    /// IRW4 dungeon defaults, so pre-feature `<world>.mobs.json` files and
    /// tile-free worlds behave exactly as before.
    #[serde(default)]
    spawner_specs: BTreeMap<String, SpawnerSpec>,
    #[serde(skip)]
    last_leash_tick: u64,
    // Runtime-only flag. Default false (not paused) on new/load.
    #[serde(skip)]
    natural_spawning_paused: bool,
    /// Daylight is the world-clock position, not server uptime (which starts
    /// with a different 1.7.10 solar offset and can be changed by /time).
    #[serde(skip)]
    daylight_offset: Option<u64>,
    next_id: i32,
    dragon_defeated: bool,
    enabled: bool,
    difficulty: Option<u8>,
    #[serde(skip)]
    storage: Option<PathBuf>,
    #[serde(skip)]
    last_saved: u64,
    /// Latest observed position per tamed-wolf owner UUID. Runtime-only: the
    /// session loop refreshes it from authenticated movement packets, and a
    /// restart rebuilds it as players log back in (ownership itself persists
    /// in each Mob's `owner` field).
    #[serde(skip, default)]
    owners: BTreeMap<String, PlayerPosition>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MobSnapshot {
    format: u8,
    seed: Option<u64>,
    dimension: crate::dimensions::Dimension,
    state: Mobs,
}
/// `IRW1` envelope payload for one persisted Mob (docs/69). `m` is the exact
/// `Mob` serialization the `.mobs.json` state map uses, so the snapshot round
/// trip cannot drift from the persisted format; every transient `serde(skip)`
/// field resets to its default on load exactly like a restart.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MobEnvelope {
    v: u8,
    k: String,
    m: Mob,
}
/// One persisted Mob prepared for the Anvil `Entities` envelope (docs/69):
/// the vanilla 1.7.10 `EntityList` class label, the stored position and
/// health for the `Pos`/`Health` projections, and the exact store row as
/// envelope JSON bytes.
pub(crate) struct MobExportRow {
    pub(crate) class: &'static str,
    pub(crate) position: PlayerPosition,
    pub(crate) health: i16,
    pub(crate) envelope: String,
}
/// One Mob accepted by [`decode_snapshot_mob`], opaque until
/// [`Mobs::adopt_imported`] re-runs the store contract and publishes it into
/// the live ID space.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ImportedMob(Mob);

impl ImportedMob {
    pub(crate) fn id(self) -> i32 {
        self.0.id
    }
}
/// Row contract of one persisted XP orb `(position, amount, age)` (docs/71):
/// the amount is never zero (an empty orb is deleted, never stored) and the
/// position is finite and in bounds. The age is a despawn timer and rides
/// the envelope unchecked, exactly like a Mob's AI timers.
fn orb_row_ok(position: &PlayerPosition, amount: u16) -> bool {
    amount != 0 && position.is_valid()
}
/// `IRW1` envelope payloads for the C4x-4 classes (docs/71). `a` is the
/// exact `Arrow` serialization `.mobs.json` uses; `o` names the tuple
/// fields the orb map stores so the envelope is self-describing.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ArrowEnvelope {
    v: u8,
    k: String,
    a: Arrow,
}
/// One persisted XP orb named for the envelope (the store keeps the bare
/// tuple; naming cannot drift because export and import both derive from
/// the same fields).
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
struct OrbRow {
    id: i32,
    position: PlayerPosition,
    amount: u16,
    age: u64,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OrbEnvelope {
    v: u8,
    k: String,
    o: OrbRow,
}
/// One persisted Arrow prepared for the Anvil `Entities` envelope (docs/71).
pub(crate) struct ArrowExportRow {
    pub(crate) class: &'static str,
    pub(crate) position: PlayerPosition,
    pub(crate) velocity: [f64; 3],
    pub(crate) envelope: String,
}
/// One persisted XP orb prepared for the Anvil `Entities` envelope.
pub(crate) struct OrbExportRow {
    pub(crate) position: PlayerPosition,
    pub(crate) amount: u16,
    pub(crate) envelope: String,
}
/// Arrow / orb rows accepted by the snapshot decoders, opaque until the
/// publish-time adopt re-runs the contract and the shared-ID-space rules.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ImportedArrow(Arrow);
#[derive(Clone, Copy, Debug)]
pub(crate) struct ImportedOrb(OrbRow);

impl ImportedArrow {
    pub(crate) fn id(self) -> i32 {
        self.0.id
    }
}
impl ImportedOrb {
    pub(crate) fn id(self) -> i32 {
        self.0.id
    }
}
/// The 1.7.10 `EntityList` name of the XP-orb snapshot class (the Mob and
/// projectile tables live on `Kind::nbt_id` / `ProjectileKind::nbt_id`).
pub(crate) const XPORB_NBT_ID: &str = "XPOrb";
/// Cap of the XP-orb category, shared by [`Mobs::load_or_new`] and the
/// snapshot import (the arrow cap reuses the private `ARROW_CAP`).
pub(crate) const MAX_ORBS: usize = 256;
#[cfg(test)]
fn test_arrow(id: i32, x: f64, y: f64, z: f64, velocity: [f64; 3]) -> Arrow {
    Arrow {
        id,
        position: PlayerPosition { x, y, z },
        velocity,
        shooter: None,
        shooter_kind: None,
        hostile: false,
        kind: ProjectileKind::Arrow,
        age: 7,
        damage: 2,
        reflected: false,
    }
}
#[cfg(test)]
fn arrow_envelope_text(arrow: &Arrow) -> String {
    serde_json::to_string(&ArrowEnvelope {
        v: crate::snapshot_entities::ENVELOPE_VERSION,
        k: "arrow".to_string(),
        a: *arrow,
    })
    .unwrap()
}
#[cfg(test)]
fn arrow_export_row_for(arrow: &Arrow) -> ArrowExportRow {
    ArrowExportRow {
        class: arrow.kind.nbt_id(),
        position: arrow.position,
        velocity: arrow.velocity,
        envelope: arrow_envelope_text(arrow),
    }
}
#[cfg(test)]
fn test_orb_row(id: i32, x: f64, y: f64, z: f64, amount: u16, age: u64) -> OrbRow {
    OrbRow {
        id,
        position: PlayerPosition { x, y, z },
        amount,
        age,
    }
}
#[cfg(test)]
fn orb_envelope_text(row: &OrbRow) -> String {
    serde_json::to_string(&OrbEnvelope {
        v: crate::snapshot_entities::ENVELOPE_VERSION,
        k: "orb".to_string(),
        o: *row,
    })
    .unwrap()
}
#[cfg(test)]
fn orb_export_row_for(row: &OrbRow) -> OrbExportRow {
    OrbExportRow {
        position: row.position,
        amount: row.amount,
        envelope: orb_envelope_text(row),
    }
}
#[cfg(test)]
fn imported_arrow(arrow: Arrow) -> ImportedArrow {
    ImportedArrow(arrow)
}
#[cfg(test)]
fn imported_orb(row: OrbRow) -> ImportedOrb {
    ImportedOrb(row)
}
// Crate-visible test constructors: only rows the snapshot contract already
// makes public cross the module boundary, never the private Arrow/OrbRow.
#[cfg(test)]
pub(crate) fn test_arrow_export_row(
    id: i32,
    x: f64,
    y: f64,
    z: f64,
    velocity: [f64; 3],
) -> ArrowExportRow {
    arrow_export_row_for(&test_arrow(id, x, y, z, velocity))
}
#[cfg(test)]
pub(crate) fn test_orb_export_row(
    id: i32,
    x: f64,
    y: f64,
    z: f64,
    amount: u16,
    age: u64,
) -> OrbExportRow {
    orb_export_row_for(&test_orb_row(id, x, y, z, amount, age))
}
#[cfg(test)]
pub(crate) fn test_imported_arrow(
    id: i32,
    x: f64,
    y: f64,
    z: f64,
    velocity: [f64; 3],
) -> ImportedArrow {
    ImportedArrow(test_arrow(id, x, y, z, velocity))
}
#[cfg(test)]
pub(crate) fn test_imported_orb(
    id: i32,
    x: f64,
    y: f64,
    z: f64,
    amount: u16,
    age: u64,
) -> ImportedOrb {
    ImportedOrb(test_orb_row(id, x, y, z, amount, age))
}
/// Decode one snapshot Mob envelope (docs/69). Fail-closed on every
/// divergence, exactly like `decode_drop`/`decode_hanging`/`decode_boat`:
/// the shared store contract [`Mob::valid`], the Protocol 5 ID space
/// (BASE_ID floor and the 1_000_000 headroom `next_id` needs), the chunk
/// column of the stored position, and the full vanilla cross-check — the
/// class label must equal the envelope species' 1.7.10 `EntityList` name
/// (so a `Cow` payload behind a `Skeleton` label refuses), the three `Pos`
/// doubles must sit inside 0.05 of the stored position, `Motion` doubles
/// and `Rotation` floats inside 0.05 of the zero projection, and `Health`
/// inside 0.05 of the stored health. A tampered snapshot can never restore
/// a different Mob than the one its vanilla projection shows.
pub(crate) fn decode_snapshot_mob(
    chunk: (i32, i32),
    value: &fastnbt::Value,
) -> io::Result<ImportedMob> {
    let (fields, kind_name) = crate::snapshot_entities::envelope_of(value)?;
    if kind_name != "mob" {
        return Err(invalid("snapshot entity is not a mob"));
    }
    let payload = crate::snapshot_entities::envelope_text(fields)?;
    let envelope: MobEnvelope =
        serde_json::from_str(payload).map_err(|_| invalid("invalid snapshot entity envelope"))?;
    if envelope.v != crate::snapshot_entities::ENVELOPE_VERSION || envelope.k != "mob" {
        return Err(invalid("unknown snapshot entity envelope"));
    }
    let mob = envelope.m;
    if mob.id < BASE_ID || mob.id >= 1_000_000 {
        return Err(invalid("snapshot mob id outside the shared mob id space"));
    }
    if !mob.valid() {
        return Err(invalid("snapshot mob identity invalid"));
    }
    let at = (
        (mob.position.x.floor() as i32).div_euclid(16),
        (mob.position.z.floor() as i32).div_euclid(16),
    );
    if at != chunk {
        return Err(invalid("snapshot mob outside its chunk column"));
    }
    let expected_class = mob.kind.nbt_id();
    if !matches!(fields.get("id"), Some(fastnbt::Value::String(class)) if class == expected_class) {
        return Err(invalid("snapshot mob class disagrees with its envelope"));
    }
    let coordinates = match fields.get("Pos") {
        Some(fastnbt::Value::List(entries)) if entries.len() == 3 => entries,
        _ => return Err(invalid("snapshot mob Pos must hold three doubles")),
    };
    for (index, coordinate) in coordinates.iter().enumerate() {
        let fastnbt::Value::Double(seen) = coordinate else {
            return Err(invalid("snapshot mob Pos entries must be doubles"));
        };
        let exact = [mob.position.x, mob.position.y, mob.position.z][index];
        if (*seen - exact).abs() > 0.05 {
            return Err(invalid("snapshot mob Pos disagrees with its envelope"));
        }
    }
    let motion = match fields.get("Motion") {
        Some(fastnbt::Value::List(entries)) if entries.len() == 3 => entries,
        _ => return Err(invalid("snapshot mob Motion must hold three doubles")),
    };
    for entry in motion {
        let fastnbt::Value::Double(seen) = entry else {
            return Err(invalid("snapshot mob Motion entries must be doubles"));
        };
        if seen.abs() > 0.05 {
            return Err(invalid("snapshot mob Motion disagrees with its envelope"));
        }
    }
    let rotation = match fields.get("Rotation") {
        Some(fastnbt::Value::List(entries)) if entries.len() == 2 => entries,
        _ => return Err(invalid("snapshot mob Rotation must hold two floats")),
    };
    for entry in rotation {
        let fastnbt::Value::Float(seen) = entry else {
            return Err(invalid("snapshot mob Rotation entries must be floats"));
        };
        if f64::from(*seen).abs() > 0.05 {
            return Err(invalid("snapshot mob Rotation disagrees with its envelope"));
        }
    }
    match fields.get("Health") {
        Some(fastnbt::Value::Float(seen))
            if (f64::from(*seen) - f64::from(mob.health)).abs() <= 0.05 => {}
        _ => return Err(invalid("snapshot mob Health disagrees with its envelope")),
    }
    Ok(ImportedMob(mob))
}
/// Decode one snapshot Arrow envelope (docs/71). Same fail-closed shape as
/// [`decode_snapshot_mob`]: shared row contract [`Arrow::valid`], the
/// Protocol 5 ID space, chunk column, `Arrow` class label and the vanilla
/// cross-checks. Arrows are the one snapshot class whose projection carries
/// live motion — `Motion` must sit inside 0.05 of the stored velocity, so a
/// tampered compound can never import an arrow flying differently than it
/// is shown. `Rotation` stays the zero pair: the engine stores no arrow
/// heading (1.7.10 derives it from motion).
pub(crate) fn decode_snapshot_arrow(
    chunk: (i32, i32),
    value: &fastnbt::Value,
) -> io::Result<ImportedArrow> {
    let (fields, kind_name) = crate::snapshot_entities::envelope_of(value)?;
    if kind_name != "arrow" {
        return Err(invalid("snapshot entity is not an arrow"));
    }
    let payload = crate::snapshot_entities::envelope_text(fields)?;
    let envelope: ArrowEnvelope =
        serde_json::from_str(payload).map_err(|_| invalid("invalid snapshot entity envelope"))?;
    if envelope.v != crate::snapshot_entities::ENVELOPE_VERSION || envelope.k != "arrow" {
        return Err(invalid("unknown snapshot entity envelope"));
    }
    let arrow = envelope.a;
    if arrow.id < BASE_ID || arrow.id >= 1_000_000 {
        return Err(invalid("snapshot arrow id outside the shared id space"));
    }
    if !arrow.valid() {
        return Err(invalid("snapshot arrow identity invalid"));
    }
    let at = (
        (arrow.position.x.floor() as i32).div_euclid(16),
        (arrow.position.z.floor() as i32).div_euclid(16),
    );
    if at != chunk {
        return Err(invalid("snapshot arrow outside its chunk column"));
    }
    let expected_class = arrow.kind.nbt_id();
    if !matches!(fields.get("id"), Some(fastnbt::Value::String(class)) if class == expected_class) {
        return Err(invalid("snapshot arrow class disagrees with its envelope"));
    }
    let coordinates = match fields.get("Pos") {
        Some(fastnbt::Value::List(entries)) if entries.len() == 3 => entries,
        _ => return Err(invalid("snapshot arrow Pos must hold three doubles")),
    };
    for (index, coordinate) in coordinates.iter().enumerate() {
        let fastnbt::Value::Double(seen) = coordinate else {
            return Err(invalid("snapshot arrow Pos entries must be doubles"));
        };
        let exact = [arrow.position.x, arrow.position.y, arrow.position.z][index];
        if (*seen - exact).abs() > 0.05 {
            return Err(invalid("snapshot arrow Pos disagrees with its envelope"));
        }
    }
    let motion = match fields.get("Motion") {
        Some(fastnbt::Value::List(entries)) if entries.len() == 3 => entries,
        _ => return Err(invalid("snapshot arrow Motion must hold three doubles")),
    };
    for (index, entry) in motion.iter().enumerate() {
        let fastnbt::Value::Double(seen) = entry else {
            return Err(invalid("snapshot arrow Motion entries must be doubles"));
        };
        if (*seen - arrow.velocity[index]).abs() > 0.05 {
            return Err(invalid("snapshot arrow Motion disagrees with its envelope"));
        }
    }
    let rotation = match fields.get("Rotation") {
        Some(fastnbt::Value::List(entries)) if entries.len() == 2 => entries,
        _ => return Err(invalid("snapshot arrow Rotation must hold two floats")),
    };
    for entry in rotation {
        let fastnbt::Value::Float(seen) = entry else {
            return Err(invalid("snapshot arrow Rotation entries must be floats"));
        };
        if f64::from(*seen).abs() > 0.05 {
            return Err(invalid(
                "snapshot arrow Rotation disagrees with its envelope",
            ));
        }
    }
    Ok(ImportedArrow(arrow))
}
/// Decode one snapshot XP-orb envelope (docs/71). Same fail-closed shape;
/// the vanilla projection cross-checks `Value` as the 1.7.10 **Short** the
/// decompiled `EntityXPOrb` writes (`setShort("Value", …)`), so a forged
/// Short-typed amount that disagrees with the envelope refuses. `Age` is
/// deliberately not projected: the store's u64 despawn timer is engine
/// state, like a Mob's AI timers, and rides only in the envelope.
pub(crate) fn decode_snapshot_orb(
    chunk: (i32, i32),
    value: &fastnbt::Value,
) -> io::Result<ImportedOrb> {
    let (fields, kind_name) = crate::snapshot_entities::envelope_of(value)?;
    if kind_name != "orb" {
        return Err(invalid("snapshot entity is not an experience orb"));
    }
    let payload = crate::snapshot_entities::envelope_text(fields)?;
    let envelope: OrbEnvelope =
        serde_json::from_str(payload).map_err(|_| invalid("invalid snapshot entity envelope"))?;
    if envelope.v != crate::snapshot_entities::ENVELOPE_VERSION || envelope.k != "orb" {
        return Err(invalid("unknown snapshot entity envelope"));
    }
    let row = envelope.o;
    if row.id < BASE_ID || row.id >= 1_000_000 {
        return Err(invalid("snapshot orb id outside the shared id space"));
    }
    if !orb_row_ok(&row.position, row.amount) {
        return Err(invalid("snapshot orb identity invalid"));
    }
    // 1.7.10 writes the amount as a Short: an amount above i16::MAX cannot
    // be projected faithfully, so the snapshot refuses it exactly like an
    // oversized envelope (the live store may still hold such a merged orb).
    if row.amount > i16::MAX as u16 {
        return Err(invalid("snapshot orb amount exceeds the vanilla Short"));
    }
    let at = (
        (row.position.x.floor() as i32).div_euclid(16),
        (row.position.z.floor() as i32).div_euclid(16),
    );
    if at != chunk {
        return Err(invalid("snapshot orb outside its chunk column"));
    }
    if !matches!(fields.get("id"), Some(fastnbt::Value::String(class)) if class == XPORB_NBT_ID) {
        return Err(invalid("snapshot orb class disagrees with its envelope"));
    }
    let coordinates = match fields.get("Pos") {
        Some(fastnbt::Value::List(entries)) if entries.len() == 3 => entries,
        _ => return Err(invalid("snapshot orb Pos must hold three doubles")),
    };
    for (index, coordinate) in coordinates.iter().enumerate() {
        let fastnbt::Value::Double(seen) = coordinate else {
            return Err(invalid("snapshot orb Pos entries must be doubles"));
        };
        let exact = [row.position.x, row.position.y, row.position.z][index];
        if (*seen - exact).abs() > 0.05 {
            return Err(invalid("snapshot orb Pos disagrees with its envelope"));
        }
    }
    let motion = match fields.get("Motion") {
        Some(fastnbt::Value::List(entries)) if entries.len() == 3 => entries,
        _ => return Err(invalid("snapshot orb Motion must hold three doubles")),
    };
    for entry in motion {
        let fastnbt::Value::Double(seen) = entry else {
            return Err(invalid("snapshot orb Motion entries must be doubles"));
        };
        if seen.abs() > 0.05 {
            return Err(invalid("snapshot orb Motion disagrees with its envelope"));
        }
    }
    let rotation = match fields.get("Rotation") {
        Some(fastnbt::Value::List(entries)) if entries.len() == 2 => entries,
        _ => return Err(invalid("snapshot orb Rotation must hold two floats")),
    };
    for entry in rotation {
        let fastnbt::Value::Float(seen) = entry else {
            return Err(invalid("snapshot orb Rotation entries must be floats"));
        };
        if f64::from(*seen).abs() > 0.05 {
            return Err(invalid("snapshot orb Rotation disagrees with its envelope"));
        }
    }
    match fields.get("Value") {
        Some(fastnbt::Value::Short(seen))
            if u16::try_from(*seen).is_ok_and(|seen| seen == row.amount) => {}
        _ => return Err(invalid("snapshot orb Value disagrees with its envelope")),
    }
    Ok(ImportedOrb(row))
}
fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}
fn hash(mut x: u64) -> u64 {
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58476d1ce4e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d049bb133111eb);
    x ^ (x >> 31)
}

/// The stable mob selected for an IRW4 dungeon spawner. Share this lookup
/// with the Anvil NBT exporter so EntityId never disagrees with live spawning.
pub(crate) fn dungeon_spawner_entity_id(x: i32, y: i32, z: i32) -> &'static str {
    let salt = (x as i64 as u64).wrapping_mul(0x9e3779b185ebca87)
        ^ (y as i64 as u64).wrapping_mul(0xc2b2ae3d27d4eb4f)
        ^ (z as i64 as u64).wrapping_mul(0x165667b19e3779f9);
    match hash(salt) % 4 {
        0 | 1 => "Zombie",
        2 => "Skeleton",
        _ => "Spider",
    }
}

/// The mob names a spawner override may name; exactly the species this
/// server's spawner loop knows how to create (1.7.10 dungeon set, plus the
/// Cave Spider species already registered for Protocol 5).
pub(crate) const SPAWNER_ENTITY_IDS: [&str; 4] = ["Zombie", "Skeleton", "Spider", "CaveSpider"];

/// Vanilla 1.7.10 `TileEntityMobSpawner` fields kept verbatim so an exported
/// snapshot round-trips without flattening a customized spawner back to the
/// derived dungeon default. `delay` is persistence fidelity only: the live
/// cooldown remains in [`Mobs::spawner_next_tick`].
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct SpawnerSpec {
    pub entity_id: String,
    pub delay: u16,
    pub min_spawn_delay: u16,
    pub max_spawn_delay: u16,
    pub spawn_count: u16,
    pub max_nearby_entities: u16,
    pub required_player_range: u16,
    pub spawn_range: u16,
}

impl Default for SpawnerSpec {
    /// The defaults vanilla 1.7.10 writes into a fresh spawner, and the same
    /// values this server's exporter projects for a derived dungeon spawner.
    fn default() -> Self {
        Self {
            entity_id: "Zombie".to_owned(),
            delay: 20,
            min_spawn_delay: 200,
            max_spawn_delay: 800,
            spawn_count: 4,
            max_nearby_entities: 6,
            required_player_range: 16,
            spawn_range: 4,
        }
    }
}

/// Canonical `x,y,z` spawner key inside the world's block bounds.
fn spawner_key_ok(key: &str) -> bool {
    let coords: Vec<_> = key.split(',').map(str::parse::<i32>).collect();
    coords.len() == 3
        && coords.iter().all(Result::is_ok)
        && crate::world::in_bounds(
            coords[0].as_ref().copied().unwrap_or(0),
            coords[1].as_ref().copied().unwrap_or(-1),
            coords[2].as_ref().copied().unwrap_or(0),
        )
}
/// Vanilla yaw zero faces positive Z and positive yaw turns towards negative X.
fn facing_angles(from: PlayerPosition, to: PlayerPosition) -> (f32, f32) {
    let dx = to.x - from.x;
    let dz = to.z - from.z;
    let horizontal = dx.hypot(dz);
    let yaw = if horizontal < 1e-6 {
        0.0
    } else {
        (-dx).atan2(dz).to_degrees() as f32
    };
    let pitch = -(to.y - from.y).atan2(horizontal).to_degrees() as f32;
    (yaw, pitch)
}

fn facing_packets(id: i32, yaw: f32, pitch: f32) -> [Event; 2] {
    let angle = |degrees: f32| (degrees.rem_euclid(360.0) * 256.0 / 360.0) as u8;
    let mut look = id.to_be_bytes().to_vec();
    look.push(angle(yaw));
    look.push(angle(pitch));
    let mut head = id.to_be_bytes().to_vec();
    head.push(angle(yaw));
    [
        Event {
            id: 0x16,
            body: look,
        }, // S16 Entity Look
        Event {
            id: 0x19,
            body: head,
        }, // S19 Entity Head Look
    ]
}

fn distance(a: PlayerPosition, b: PlayerPosition) -> f64 {
    (a.x - b.x).hypot(a.z - b.z)
}
fn distance_3d(a: PlayerPosition, b: PlayerPosition) -> f64 {
    ((a.x - b.x).powi(2) + (a.y - b.y).powi(2) + (a.z - b.z).powi(2)).sqrt()
}
/// Choose a live wooden door in a generated village, bounded annex, or a
/// nearby player-built house with asymmetric sky exposure. The independent
/// door fallback is deliberately bounded; it does not implement a complete
/// vanilla village registry, population cap, or door lifetime.
/// Re-read the authoritative world each tick so removed doors are not AI goals.
fn villager_door_destination(world: &World, at: PlayerPosition) -> Option<PlayerPosition> {
    if !at.is_valid() {
        return None;
    }
    let (x, z) = (at.x.floor() as i32, at.z.floor() as i32);
    // A generated village can have live doors on a different floor.
    // Still consider nearby player-built houses instead of suppressing the
    // fallback whenever any generated door happens to exist.
    let doors = world
        .village_doors_with_bounded_annex(x, z)
        .unwrap_or_default()
        .into_iter()
        .chain(world.independent_player_village_doors_near_at(x, at.y.floor() as i32, z));
    doors
        .into_iter()
        .filter_map(|[x, y, z]| {
            // Keep generated-village and independent-house goals on the same
            // reachable floor. A 3D radius alone lets a villager on an upper
            // floor walk toward an inaccessible ground-level door.
            if (f64::from(y) - at.y.floor()).abs() > 4.0 {
                return None;
            }
            // 1.7.10 lower-half metadata bits 0..1 encode door facing.
            // Approach from the exterior side rather than the closed door.
            let (tx, tz) = match world.get(x, y, z) & 3 {
                0 => (f64::from(x) + 0.5, f64::from(z) + 1.5),
                1 => (f64::from(x) - 0.5, f64::from(z) + 0.5),
                2 => (f64::from(x) + 0.5, f64::from(z) - 0.5),
                _ => (f64::from(x) + 1.5, f64::from(z) + 0.5),
            };
            let target = PlayerPosition {
                x: tx,
                y: f64::from(y),
                z: tz,
            };
            (distance_3d(at, target) <= 32.0).then_some(target)
        })
        .min_by(|a, b| distance_3d(at, *a).total_cmp(&distance_3d(at, *b)))
}
fn can_see(world: &World, source: PlayerPosition, target: PlayerPosition) -> bool {
    let start = PlayerPosition {
        y: source.y + 1.3,
        ..source
    };
    let end = PlayerPosition {
        y: target.y + 1.2,
        ..target
    };
    let span = distance_3d(start, end);
    let steps = (span * 4.0).ceil() as usize;
    if steps == 0 {
        return true;
    }
    if steps > 128 {
        return false;
    }
    (1..steps).all(|step| {
        let t = step as f64 / steps as f64;
        let (x, y, z) = (
            (start.x + (end.x - start.x) * t).floor() as i32,
            (start.y + (end.y - start.y) * t).floor() as i32,
            (start.z + (end.z - start.z) * t).floor() as i32,
        );
        !matches!(world.get(x,y,z) >> 4, 1..=5 | 7 | 12..=17 | 20 | 24 | 35 | 41..=49 | 54 | 56 | 57 | 98 | 155)
    })
}
fn sunlight(now: u64) -> bool {
    (0..=12000).contains(&(now % 24000))
}
/// In Java 1.7.10, both spider variants acquire targets in light below 12.
/// Night reduces the effective skylight, while block light remains unchanged.
fn spider_bright_light(block: u8, sky: u8, now: u64) -> bool {
    let sky = sky.saturating_sub(if sunlight(now) { 0 } else { 11 });
    block.max(sky) >= 12
}
fn spawn_light_ok(block: u8, sky: u8, now: u64, passive: bool) -> bool {
    let effective_sky = sky.saturating_sub(if sunlight(now) { 0 } else { 11 });
    if passive {
        block.max(effective_sky) >= 9
    } else {
        block < 8 && effective_sky < 8
    }
}

/// Vanilla animals need grass and sufficient *combined* light, not direct
/// access to the sky. A roofed, torch-lit grass enclosure remains eligible.
fn natural_passive_habitat_ok(ground: u16, block: u8, sky: u8, now: u64) -> bool {
    ground == 2 && spawn_light_ok(block, sky, now, true)
}

/// Vanilla 1.7.10 slime chunks allow underground slimes at Y < 40
/// regardless of light level. Swamp surface slimes and every other species
/// still obey the ordinary spawn-light check.
fn natural_spawn_species_light_ok(
    kind: Kind,
    world_seed: u64,
    at: (i32, i32, i32),
    light: (u8, u8),
    now: u64,
    passive: bool,
) -> bool {
    (kind == Kind::Slime && is_slime_cave_location(world_seed, at.0, at.1, at.2))
        || spawn_light_ok(light.0, light.1, now, passive)
}
/// True only when a block's unit interval has positive overlap with the
/// entity's interval. Widen before adding one: `block + 1` overflows at
/// i32::MAX even though the floating-point AABB is still representable.
fn block_overlaps_axis(block: i32, min: f64, max: f64) -> bool {
    let start = f64::from(block);
    start < max && start + 1.0 > min
}

/// Ghasts store their position at the centre of a 4x4x4 AABB. Use
/// the same precise solid-block collision shapes as other natural spawns,
/// while rejecting fluids separately (fluids have no collision shapes).
/// Merely touching the outer face of a block is not an intersection.
fn ghast_has_clearance(world: &World, p: PlayerPosition) -> bool {
    if !p.is_valid() {
        return false;
    }
    let feet = PlayerPosition { y: p.y - 2.0, ..p };
    if !feet.is_valid() || physics::collides_sized(world, &feet, 2.0, 4.0) {
        return false;
    }
    let (min_x, max_x) = (p.x - 2.0, p.x + 2.0);
    let (min_y, max_y) = (p.y - 2.0, p.y + 2.0);
    let (min_z, max_z) = (p.z - 2.0, p.z + 2.0);
    ((min_x.floor() as i32)..=(max_x.floor() as i32)).all(|x| {
        ((min_y.floor() as i32)..=(max_y.floor() as i32)).all(|y| {
            ((min_z.floor() as i32)..=(max_z.floor() as i32)).all(|z| {
                if !block_overlaps_axis(x, min_x, max_x)
                    || !block_overlaps_axis(y, min_y, max_y)
                    || !block_overlaps_axis(z, min_z, max_z)
                {
                    return true;
                }
                !matches!(world.get(x, y, z) >> 4, 8..=11)
            })
        })
    })
}

/// Return the horizontal half-width and vertical height used by natural
/// spawning. Keep entity-to-entity and terrain clearance on the same hull.
fn natural_spawn_body_dimensions(kind: Kind, size: u8) -> (f64, f64) {
    if kind.splitting() {
        let edge = 0.6 * f64::from(size);
        return (edge / 2.0, edge);
    }
    let half_width = match kind {
        Kind::Ghast => 2.0,
        Kind::Spider | Kind::Horse | Kind::IronGolem => 0.7,
        Kind::Cow | Kind::Pig | Kind::Sheep => 0.45,
        Kind::CaveSpider => 0.35,
        Kind::Chicken => 0.2,
        // 1.7.10 setSize halves (docs/70). These hulls keep a summoned
        // squid or wither skeleton from being overlapped away by a later
        // natural-spawn clearance pass.
        Kind::Mooshroom => 0.45,
        Kind::Silverfish => 0.15,
        Kind::Squid => 0.475,
        Kind::SnowMan => 0.2,
        Kind::Bat => 0.25,
        Kind::WitherSkeleton => 0.36,
        _ => 0.3,
    };
    // Use each species' 1.7.10 Entity#setSize height. A blanket two-block
    // hull incorrectly rejects pigs/chickens/spiders below low ceilings and
    // changes the vertical entity-overlap test for natural spawn packs.
    let height = match kind {
        Kind::Ghast => 4.0,
        Kind::Enderman | Kind::IronGolem => 2.9,
        Kind::Horse => 1.6,
        Kind::Creeper => 1.7,
        Kind::Zombie | Kind::ZombiePigman | Kind::Blaze | Kind::Villager => 1.8,
        Kind::Witch => 1.95,
        // Java 1.7.10 skeletons were 1.95 tall; 1.99 was introduced in 1.9.
        Kind::Skeleton => 1.95,
        Kind::Cow | Kind::Sheep => 1.3,
        Kind::Spider | Kind::Pig => 0.9,
        Kind::Chicken => 0.7,
        Kind::CaveSpider => 0.5,
        // setSize heights (docs/70): the mooshroom box is exactly the
        // cow's, the wither skeleton stands 2.34 tall.
        Kind::Mooshroom => 1.3,
        Kind::Silverfish => 0.7,
        Kind::Squid => 0.95,
        Kind::SnowMan => 1.8,
        Kind::Bat => 0.9,
        Kind::WitherSkeleton => 2.34,
        _ => 2.0,
    };
    (half_width, height)
}

/// Vanilla natural spawns must not overlap already loaded living entities.
/// Check all three AABB axes, including the chosen slime size and floating
/// ghasts (whose stored position is the center rather than the feet).
fn natural_spawn_entity_clearance(
    entities: &BTreeMap<i32, Mob>,
    kind: Kind,
    at: PlayerPosition,
    size: u8,
) -> bool {
    let (half_width, height) = natural_spawn_body_dimensions(kind, size);
    let bottom = if kind == Kind::Ghast {
        at.y - height / 2.0
    } else {
        at.y
    };
    entities.values().all(|mob| {
        let (other_half, other_height) = natural_spawn_body_dimensions(mob.kind, mob.size);
        let other_bottom = if mob.kind == Kind::Ghast {
            mob.position.y - other_height / 2.0
        } else {
            mob.position.y
        };
        (at.x - mob.position.x).abs() >= half_width + other_half
            || (at.z - mob.position.z).abs() >= half_width + other_half
            || bottom >= other_bottom + other_height
            || other_bottom >= bottom + height
    })
}

/// Flying ghasts must be able to spawn in air. A generic ground-support
/// test here would discard every valid floating ghast candidate.
fn natural_spawn_body_ok(world: &World, kind: Kind, at: PlayerPosition, size: u8) -> bool {
    if kind == Kind::Ghast {
        return ghast_has_clearance(world, at);
    }
    if !physics::supported(world, &at) {
        return false;
    }
    // Fluids have no solid collision boxes. Test the horizontal extent of
    // the species' body, not just the center column: a spider/horse can
    // overlap liquid in the next block while its feet remain on dry ground.
    // EntitySlime#setSlimeSize uses a 0.6 * size cube in Java 1.7.10.
    // The selected natural-spawn size must be used before inserting it.
    let (half_width, body_height) = natural_spawn_body_dimensions(kind, size);
    let y = at.y.floor() as i32;
    // The player-sized physics collision check misses solid blocks intersecting
    // wide spiders/horses or the upper part of a large slime/enderman.
    if physics::collides_sized(world, &at, half_width, body_height) {
        return false;
    }
    let max_y = (at.y + body_height).ceil() as i32;
    let min_x = (at.x - half_width).floor() as i32;
    let max_x = (at.x + half_width).floor() as i32;
    let min_z = (at.z - half_width).floor() as i32;
    let max_z = (at.z + half_width).floor() as i32;
    (min_x..=max_x).all(|x| {
        (min_z..=max_z).all(|z| {
            // A face-touching block has zero overlap and is not inside the
            // entity's AABB (important at exact integer boundaries).
            if !block_overlaps_axis(x, at.x - half_width, at.x + half_width)
                || !block_overlaps_axis(z, at.z - half_width, at.z + half_width)
            {
                return true;
            }
            (y..max_y).all(|by| !matches!(world.get(x, by, z) >> 4, 8..=11))
        })
    })
}

/// A bounded, collision-swept aerial step. Ghasts keep their distance and
/// circle their target while blazes try to gain altitude for ranged attacks.
/// Flight never requires a supporting ground block.
fn flying_step(
    world: &World,
    kind: Kind,
    from: PlayerPosition,
    target: PlayerPosition,
    tick: u64,
) -> Option<PlayerPosition> {
    if !matches!(kind, Kind::Ghast | Kind::Blaze) || !from.is_valid() || !target.is_valid() {
        return None;
    }
    let dx = target.x - from.x;
    let dz = target.z - from.z;
    let horizontal = dx.hypot(dz);
    let (step_x, step_z) = if horizontal > 0.01 {
        let (ux, uz) = (dx / horizontal, dz / horizontal);
        if kind == Kind::Ghast {
            if horizontal < 16.0 {
                (-ux * 0.10, -uz * 0.10)
            } else if horizontal > 28.0 {
                (ux * 0.10, uz * 0.10)
            } else {
                let sign = if (tick / 80).is_multiple_of(2) {
                    1.0
                } else {
                    -1.0
                };
                (-uz * 0.10 * sign, ux * 0.10 * sign)
            }
        } else if horizontal < 5.0 {
            (-ux * 0.10, -uz * 0.10)
        } else if horizontal > 10.0 {
            (ux * 0.10, uz * 0.10)
        } else {
            (0.0, 0.0)
        }
    } else {
        (0.0, 0.0)
    };
    let desired_y = target.y + if kind == Kind::Ghast { 8.0 } else { 3.0 };
    let step_y = (desired_y - from.y).clamp(-0.08, 0.08);
    let next = PlayerPosition {
        x: from.x + step_x,
        y: from.y + step_y,
        z: from.z + step_z,
    };
    if next.is_valid()
        && physics::valid_movement(world, &from, &next)
        && (kind != Kind::Ghast || ghast_has_clearance(world, next))
        && distance_3d(from, next) > 0.0001
    {
        Some(next)
    } else {
        None
    }
}

/// Endermen occupy a 0.6 × 2.9 block AABB. A center-column check
/// alone can teleport the head into a neighboring solid block or water when
/// the body overlaps a block edge. Check every intersecting block in the
/// complete hitbox, then require a supporting floor and ordinary collision.
fn enderman_teleport_safe(world: &World, position: PlayerPosition) -> bool {
    if !position.is_valid() || !(1.0..=252.0).contains(&position.y) {
        return false;
    }
    // The small epsilon makes an exactly touching AABB face non-overlapping.
    const EPSILON: f64 = 1e-7;
    let min_x = (position.x - 0.3).floor() as i32;
    let max_x = (position.x + 0.3 - EPSILON).floor() as i32;
    let min_y = position.y.floor() as i32;
    let max_y = (position.y + 2.9 - EPSILON).floor() as i32;
    let min_z = (position.z - 0.3).floor() as i32;
    let max_z = (position.z + 0.3 - EPSILON).floor() as i32;
    (min_x..=max_x).all(|x| {
        (min_y..=max_y).all(|y| {
            (min_z..=max_z)
                .all(|z| crate::world::in_bounds(x, y, z) && world.get(x, y, z) >> 4 == 0)
        })
    }) && physics::supported(world, &position)
        && !physics::collides(world, &position)
}

/// An Enderman has a wider/taller hitbox than the player's collision
/// primitive. Inspect all intersecting source/flowing water blocks, including
/// water touching the body edge rather than only the center column.
fn enderman_touches_water(world: &World, position: PlayerPosition) -> bool {
    if !position.is_valid() {
        return false;
    }
    const EPSILON: f64 = 1e-7;
    let min_x = (position.x - 0.3).floor() as i32;
    let max_x = (position.x + 0.3 - EPSILON).floor() as i32;
    let min_y = position.y.floor() as i32;
    let max_y = (position.y + 2.9 - EPSILON).floor() as i32;
    let min_z = (position.z - 0.3).floor() as i32;
    let max_z = (position.z + 0.3 - EPSILON).floor() as i32;
    (min_x..=max_x).any(|x| {
        (min_y..=max_y).any(|y| {
            (min_z..=max_z).any(|z| {
                crate::world::in_bounds(x, y, z) && matches!(world.get(x, y, z) >> 4, 8 | 9)
            })
        })
    })
}

fn sky_exposed(world: &World, p: PlayerPosition) -> bool {
    let x = p.x.floor() as i32;
    let z = p.z.floor() as i32;
    ((p.y as i32 + 2)..=255).all(|y| world.get(x, y, z) == 0)
}
/// Sample nine rays across a target's body. Solid blocks attenuate the
/// exposure before damage is distributed to players and mobs.
fn blast_exposure(world: &World, from: PlayerPosition, to: PlayerPosition) -> f64 {
    // Sample all three axes of a standing entity, not a single X/Y plane.
    // A shielding wall to the north/south must attenuate damage just like
    // a corresponding east/west wall. Bound the work to 27 short rays.
    let mut clear = 0u8;
    for ox in [-0.3, 0.0, 0.3] {
        for oz in [-0.3, 0.0, 0.3] {
            for height in [0.1, 0.9, 1.6] {
                let target = PlayerPosition {
                    x: to.x + ox,
                    y: to.y + height,
                    z: to.z + oz,
                };
                let span = distance_3d(from, target);
                let steps = (span * 3.0).ceil().max(1.0) as usize;
                let blocked = (1..steps).any(|n| {
                    let t = n as f64 / steps as f64;
                    let (x, y, z) = (
                        (from.x + (target.x - from.x) * t).floor() as i32,
                        (from.y + (target.y - from.y) * t).floor() as i32,
                        (from.z + (target.z - from.z) * t).floor() as i32,
                    );
                    !matches!(
                        world.get(x, y, z) >> 4,
                        0 | 6
                            | 8..=11
                            | 18
                            | 30
                            | 31
                            | 37..=40
                            | 50
                            | 55
                            | 59
                            | 63
                            | 65
                            | 66
                            | 69
                            | 70
                            | 72
                            | 75
                            | 76
                            | 77
                            | 78
                            | 83
                            | 90
                            | 106
                            | 111
                    )
                });
                if !blocked {
                    clear += 1;
                }
            }
        }
    }
    f64::from(clear) / 27.0
}
fn blast_damage(world: &World, blast: &Explosion, target: PlayerPosition) -> u8 {
    let dist = distance_3d(blast.position, target);
    if dist >= blast.radius * 2.0 {
        return 0;
    }
    let impact =
        (1.0 - dist / (blast.radius * 2.0)) * blast_exposure(world, blast.position, target);
    ((impact * impact + impact) * 7.0 * blast.radius + 1.0)
        .floor()
        .clamp(0.0, 255.0) as u8
}
/// A bolt hits an entity whose box overlaps the strike box. 1.7.10
/// `EntityLightningBolt.onUpdate` collects everything intersecting
/// `[x-3, x+3] x [y-3, y+9] [z-3, z+3]` around the bolt (verified from
/// decompiled source, docs/65 §8 — much taller than wide), tested against
/// the entity's own box. See `Mobs::queue_lightning_hits`.
fn lightning_reaches(
    bolt: PlayerPosition,
    entity: PlayerPosition,
    half_width: f64,
    height: f64,
) -> bool {
    (entity.x - bolt.x).abs() < 3.0 + half_width
        && (entity.z - bolt.z).abs() < 3.0 + half_width
        && entity.y < bolt.y + 9.0
        && entity.y + height > bolt.y - 3.0
}
/// Shared 1.7.10 Mob collision dimensions for arrows and their tick snapshots.
fn projectile_hitbox(mob: &Mob) -> (f64, f64) {
    match mob.kind {
        Kind::Ghast => (2.0, 4.0),
        Kind::EnderDragon => (4.0, 8.0),
        Kind::Wither => (0.9, 3.5),
        Kind::IronGolem => (0.7, 2.7),
        Kind::Enderman => (0.45, 2.9),
        Kind::Slime | Kind::MagmaCube => {
            let edge = f64::from(mob.size) * 0.51;
            (edge, edge * 2.0)
        }
        Kind::Spider | Kind::CaveSpider => (0.7, 0.9),
        Kind::Chicken => (0.3, 0.7),
        Kind::Cow | Kind::Pig | Kind::Sheep => (0.55, 1.4),
        // 1.7.10 setSize values (docs/70): silverfish 0.3x0.7, squid
        // 0.95x0.95, snow golem 0.4x1.8, bat 0.5x0.9 and the wither
        // skeleton's large 0.72x2.34 box (EntitySkeleton.setSkeletonType).
        Kind::Silverfish => (0.15, 0.7),
        Kind::Squid => (0.475, 0.95),
        Kind::Mooshroom => (0.55, 1.4),
        Kind::SnowMan => (0.2, 1.8),
        Kind::Bat => (0.25, 0.9),
        Kind::WitherSkeleton => (0.36, 2.34),
        Kind::Zombie => {
            // Reuse the verified 1.7.10 spawn dimensions: adult 0.6x1.8,
            // baby 0.3x0.9. Current-version wiki sizes are not 1.7.10.
            let (half_width, height) = natural_spawn_body_dimensions(Kind::Zombie, 1);
            if mob.baby {
                (half_width * 0.5, height * 0.5)
            } else {
                (half_width, height)
            }
        }
        _ => (0.45, if mob.baby { 1.0 } else { 1.95 }),
    }
}
/// 1.7.10 EntityAIAttackOnCollide compares squared *feet* distance
/// against (attacker.width * 2)^2 + target.width. A generic 1.6-block
/// sphere makes zombies strike too far, especially while a player jumps.
/// Limit this legacy-specific correction to zombies; other Mob AI reach
/// remains on the original path until separately verified.
fn melee_reaches_player(mob: &Mob, player: PlayerPosition) -> bool {
    if mob.kind != Kind::Zombie {
        return mob.nearby(player, 1.6);
    }
    if !player.is_valid() {
        return false;
    }
    let (half_width, _) = projectile_hitbox(mob);
    let reach_squared = (half_width * 4.0).powi(2) + 0.6;
    let dx = mob.position.x - player.x;
    let dy = mob.position.y - player.y;
    let dz = mob.position.z - player.z;
    dx * dx + dy * dy + dz * dz <= reach_squared
}

/// Projectile collisions must intersect the mob's body, not its feet.
fn projectile_hits_mob(mob: &Mob, point: PlayerPosition) -> bool {
    let (radius, height) = projectile_hitbox(mob);
    (point.x - mob.position.x).hypot(point.z - mob.position.z) <= radius
        && point.y >= mob.position.y - 0.25
        && point.y <= mob.position.y + height + 0.25
}
/// Vanilla Java 1.7.10's pre-attack-cooldown base melee damage (HP).
/// ItemTool applies a material bonus of 0/1/2/3 for wood+gold/stone/iron/
/// diamond, on top of 1 for shovels, 2 for pickaxes or 3 for axes.
/// Swords have a base of 4 and hoes/other items use the bare-hand 1 HP.
fn damage_held(held: Option<Stack>) -> i16 {
    match held.map(|s| s.id) {
        // Swords: wood, gold, stone, iron, diamond.
        Some(268 | 283) => 4,
        Some(272) => 5,
        Some(267) => 6,
        Some(276) => 7,
        // Axes.
        Some(271 | 286) => 3,
        Some(275) => 4,
        Some(258) => 5,
        Some(279) => 6,
        // Pickaxes.
        Some(270 | 285) => 2,
        Some(274) => 3,
        Some(257) => 4,
        Some(278) => 5,
        // Shovels.
        Some(273) => 2,
        Some(256) => 3,
        Some(277) => 4,
        _ => 1,
    }
}
impl Mobs {
    /// Called only after the console has durably recorded the new difficulty.
    /// The next world tick despawns hostile mobs on Peaceful, while damage and
    /// natural spawning immediately consult the updated setting.
    pub fn set_difficulty(&mut self, difficulty: u8) {
        self.difficulty = Some(difficulty.min(3));
    }

    /// Crash-resilient, bounded entity snapshot scoped to this exact world.
    /// An absent snapshot is a fresh world; a malformed one aborts startup.
    pub fn load_or_new(
        world: &World,
        enabled: bool,
        difficulty: u8,
        path: &Path,
    ) -> io::Result<Self> {
        let mut state = if path.exists() {
            let bytes = fs::read(path)?;
            if bytes.len() > 2 * 1024 * 1024 {
                return Err(invalid("mob snapshot too large"));
            }
            let saved: MobSnapshot =
                serde_json::from_slice(&bytes).map_err(|_| invalid("invalid mob snapshot"))?;
            if saved.format != 1
                || saved.seed != world.natural_seed()
                || saved.dimension != world.dimension()
            {
                return Err(invalid("mob snapshot belongs to a different world"));
            }
            let value = saved.state;
            let max_id = value
                .entities
                .keys()
                .chain(value.arrows.keys())
                .chain(value.orbs.keys())
                .copied()
                .max()
                .unwrap_or(BASE_ID - 1);
            if value.next_id <= max_id
                || value.next_id < BASE_ID
                || value.next_id > 1_000_000
                || value.entities.len() > MAX_LOADED_MOBS
                // All three entity categories share a single Protocol 5 ID
                // space. Reject corrupt snapshots that reuse an ID.
                || value.entities.keys().any(|id| {
                    value.arrows.contains_key(id) || value.orbs.contains_key(id)
                })
                || value.arrows.keys().any(|id| value.orbs.contains_key(id))
                || value.arrows.len() > ARROW_CAP
                || value.orbs.len() > MAX_ORBS
                || value.spawner_next_tick.len() > 512
                || value.spawner_next_tick.keys().any(|key| !spawner_key_ok(key))
                || value.spawner_specs.len() > 512
                || value.spawner_specs.iter().any(|(key, spec)| {
                    !spawner_key_ok(key)
                        || !SPAWNER_ENTITY_IDS.contains(&spec.entity_id.as_str())
                        || spec.min_spawn_delay == 0
                        || spec.min_spawn_delay > spec.max_spawn_delay
                        || spec.spawn_count == 0
                        || spec.spawn_count > 4096
                        || spec.max_nearby_entities == 0
                        || spec.max_nearby_entities > 4096
                        || spec.required_player_range == 0
                        || spec.required_player_range > 128
                        || spec.spawn_range == 0
                        || spec.spawn_range > 32
                })
                || value.entities.iter().any(|(&id, mob)| {
                    id < BASE_ID || id != mob.id || !mob.valid()
                })
                || value
                    .arrows
                    .iter()
                    .any(|(&id, arrow)| id < BASE_ID || id != arrow.id || !arrow.valid())
                || value.orbs.iter().any(|(&id, (pos, amount, _))| {
                    id < BASE_ID || !orb_row_ok(pos, *amount)
                })
            {
                return Err(invalid("invalid mob identity, position or bounds"));
            }
            value
        } else {
            Self::new_with_difficulty(world, enabled, difficulty)
        };
        state.enabled = enabled && world.is_natural();
        state.difficulty = Some(difficulty.min(3));
        state.storage = Some(path.to_path_buf());
        Ok(state)
    }
    /// Atomic replacement; the old snapshot survives failed serialization or write.
    pub fn save(&self, world: &World) -> io::Result<()> {
        let Some(path) = &self.storage else {
            return Ok(());
        };
        let snapshot = serde_json::json!({
            "format": 1,
            "seed": world.natural_seed(),
            "dimension": world.dimension(),
            "state": self,
        });
        let data = serde_json::to_vec(&snapshot)
            .map_err(|_| invalid("mob snapshot serialization failed"))?;
        if data.len() > 2 * 1024 * 1024 {
            return Err(invalid("mob snapshot too large"));
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("mobs.tmp");
        let mut file = File::create(&tmp)?;
        file.write_all(&data)?;
        file.sync_all()?;
        fs::rename(tmp, path)?;
        Ok(())
    }
    /// Track C4x-3 (docs/69): every persisted Mob as one Anvil `Entities`
    /// envelope row, in ID order. The vanilla projection carries the
    /// 1.7.10 `EntityList` label, the stored position, a zero `Motion` and
    /// `Rotation` (the persisted row has no motion, exactly like a freshly
    /// summoned idle Mob) and the stored health; the full engine row rides
    /// only in the envelope bytes, the same documented projection choice as
    /// drops, hangings and vehicles (docs/63/66/68). The per-envelope
    /// 4096-byte bound is enforced here, so a world whose live row cannot
    /// fit (an extreme custom name plus a full horse pack) refuses export
    /// whole instead of dropping the Mob silently.
    pub(crate) fn export_entity_rows(&self) -> io::Result<Vec<MobExportRow>> {
        self.entities
            .values()
            .map(|mob| {
                let envelope = MobEnvelope {
                    v: crate::snapshot_entities::ENVELOPE_VERSION,
                    k: "mob".to_string(),
                    m: *mob,
                };
                let payload = serde_json::to_vec(&envelope)
                    .map_err(|_| invalid("snapshot mob envelope serialization failed"))?;
                if payload.len() as u64 > crate::snapshot_entities::MAX_ENVELOPE_BYTES {
                    return Err(invalid("snapshot mob envelope oversized"));
                }
                let text =
                    String::from_utf8(payload).map_err(|_| invalid("envelope must be UTF-8"))?;
                Ok(MobExportRow {
                    class: mob.kind.nbt_id(),
                    position: mob.position,
                    health: mob.health,
                    envelope: text,
                })
            })
            .collect()
    }
    /// Publish imported Mobs into the live store (docs/69): ids are adopted
    /// verbatim and `next_id` is advanced past the highest imported id, so a
    /// later live spawn can never silently overwrite an imported row — the
    /// same contract as `from_snapshot` for drops, hangings and vehicles
    /// (docs/63/66/68). Defense in depth: the shared row contract, the
    /// ID-space floor and the 1_000_000 headroom, and collisions against
    /// every category sharing the Protocol 5 ID space (mobs, arrows, orbs)
    /// all run again here, and the whole store stays inside
    /// [`MAX_LOADED_MOBS`].
    pub(crate) fn adopt_imported(&mut self, rows: &[ImportedMob]) -> io::Result<usize> {
        let mut added = 0;
        let mut max_id = self.next_id - 1;
        for ImportedMob(mob) in rows {
            let mob = *mob;
            if mob.id < BASE_ID || mob.id >= 1_000_000 || !mob.valid() {
                return Err(invalid("imported mob row violates the store contract"));
            }
            if self.entities.contains_key(&mob.id)
                || self.arrows.contains_key(&mob.id)
                || self.orbs.contains_key(&mob.id)
            {
                return Err(invalid("imported mob id collides with a live entity"));
            }
            if self.entities.len() + 1 > MAX_LOADED_MOBS {
                return Err(invalid("imported mobs exceed the loaded-Mob cap"));
            }
            max_id = max_id.max(mob.id);
            self.entities.insert(mob.id, mob);
            added += 1;
        }
        if self.next_id <= max_id {
            self.next_id = max_id + 1;
        }
        Ok(added)
    }
    /// Track C4x-4 (docs/71): persisted arrows as `Entities` envelope rows,
    /// in ID order. `Motion` carries the stored velocity verbatim, so the
    /// vanilla compound shows exactly the flight the engine will resume
    /// (arrows are the one snapshot class whose stored state includes
    /// motion). The 4096-byte bound applies per envelope like every class.
    pub(crate) fn export_arrow_rows(&self) -> io::Result<Vec<ArrowExportRow>> {
        self.arrows
            .values()
            .map(|arrow| {
                let envelope = ArrowEnvelope {
                    v: crate::snapshot_entities::ENVELOPE_VERSION,
                    k: "arrow".to_string(),
                    a: *arrow,
                };
                let payload = serde_json::to_vec(&envelope)
                    .map_err(|_| invalid("snapshot arrow envelope serialization failed"))?;
                if payload.len() as u64 > crate::snapshot_entities::MAX_ENVELOPE_BYTES {
                    return Err(invalid("snapshot arrow envelope oversized"));
                }
                let text =
                    String::from_utf8(payload).map_err(|_| invalid("envelope must be UTF-8"))?;
                Ok(ArrowExportRow {
                    class: arrow.kind.nbt_id(),
                    position: arrow.position,
                    velocity: arrow.velocity,
                    envelope: text,
                })
            })
            .collect()
    }
    /// Track C4x-4 (docs/71): persisted XP orbs as `Entities` envelope rows,
    /// in ID order. The vanilla projection carries the amount as 1.7.10's
    /// `ExperienceValue`; the despawn age rides only in the envelope.
    pub(crate) fn export_orb_rows(&self) -> io::Result<Vec<OrbExportRow>> {
        self.orbs
            .iter()
            .map(|(id, (position, amount, age))| {
                // The projection writes 1.7.10's Short `Value`: refuse an
                // amount it cannot carry, mirroring decode_snapshot_orb.
                if *amount > i16::MAX as u16 {
                    return Err(invalid("snapshot orb amount exceeds the vanilla Short"));
                }
                let envelope = OrbEnvelope {
                    v: crate::snapshot_entities::ENVELOPE_VERSION,
                    k: "orb".to_string(),
                    o: OrbRow {
                        id: *id,
                        position: *position,
                        amount: *amount,
                        age: *age,
                    },
                };
                let payload = serde_json::to_vec(&envelope)
                    .map_err(|_| invalid("snapshot orb envelope serialization failed"))?;
                if payload.len() as u64 > crate::snapshot_entities::MAX_ENVELOPE_BYTES {
                    return Err(invalid("snapshot orb envelope oversized"));
                }
                let text =
                    String::from_utf8(payload).map_err(|_| invalid("envelope must be UTF-8"))?;
                Ok(OrbExportRow {
                    position: *position,
                    amount: *amount,
                    envelope: text,
                })
            })
            .collect()
    }
    /// Publish imported arrows (docs/71). Same contract as
    /// [`Mobs::adopt_imported`]: ids verbatim, `next_id` advanced past them,
    /// shared row contract (`Arrow::valid`), the BASE_ID..1_000_000 ID space
    /// and collisions against every other category re-checked here, and the
    /// category stays inside `ARROW_CAP`.
    pub(crate) fn adopt_imported_arrows(&mut self, rows: &[ImportedArrow]) -> io::Result<usize> {
        let mut added = 0;
        let mut max_id = self.next_id - 1;
        for ImportedArrow(arrow) in rows {
            let arrow = *arrow;
            if arrow.id < BASE_ID || arrow.id >= 1_000_000 || !arrow.valid() {
                return Err(invalid("imported arrow row violates the store contract"));
            }
            if self.entities.contains_key(&arrow.id)
                || self.arrows.contains_key(&arrow.id)
                || self.orbs.contains_key(&arrow.id)
            {
                return Err(invalid("imported arrow id collides with a live entity"));
            }
            if self.arrows.len() + 1 > ARROW_CAP {
                return Err(invalid("imported arrows exceed the arrow cap"));
            }
            max_id = max_id.max(arrow.id);
            self.arrows.insert(arrow.id, arrow);
            added += 1;
        }
        if self.next_id <= max_id {
            self.next_id = max_id + 1;
        }
        Ok(added)
    }
    /// Publish imported XP orbs (docs/71): same contract shape as
    /// [`Mobs::adopt_imported`], with the orb row contract
    /// (`orb_row_ok`) and the [`MAX_ORBS`] cap.
    pub(crate) fn adopt_imported_orbs(&mut self, rows: &[ImportedOrb]) -> io::Result<usize> {
        let mut added = 0;
        let mut max_id = self.next_id - 1;
        for ImportedOrb(row) in rows {
            let row = *row;
            if row.id < BASE_ID || row.id >= 1_000_000 || !orb_row_ok(&row.position, row.amount) {
                return Err(invalid("imported orb row violates the store contract"));
            }
            if self.entities.contains_key(&row.id)
                || self.arrows.contains_key(&row.id)
                || self.orbs.contains_key(&row.id)
            {
                return Err(invalid("imported orb id collides with a live entity"));
            }
            if self.orbs.len() + 1 > MAX_ORBS {
                return Err(invalid("imported orbs exceed the XP-orb cap"));
            }
            max_id = max_id.max(row.id);
            self.orbs
                .insert(row.id, (row.position, row.amount, row.age));
            added += 1;
        }
        if self.next_id <= max_id {
            self.next_id = max_id + 1;
        }
        Ok(added)
    }
    /// Attach a lossless vanilla spawner parameter override at a block
    /// position. Only Anvil import calls this: 1.7.10 survival offers no way
    /// to re-point a live spawner, so the table stays read-only at runtime.
    pub(crate) fn set_spawner_spec(
        &mut self,
        pos: (i32, i32, i32),
        spec: SpawnerSpec,
    ) -> io::Result<()> {
        let key = format!("{},{},{}", pos.0, pos.1, pos.2);
        if !spawner_key_ok(&key) {
            return Err(invalid("spawner override outside world bounds"));
        }
        if !SPAWNER_ENTITY_IDS.contains(&spec.entity_id.as_str()) {
            return Err(invalid("spawner override entity is not spawnable here"));
        }
        if spec.min_spawn_delay == 0 || spec.min_spawn_delay > spec.max_spawn_delay {
            return Err(invalid("spawner override delay range is invalid"));
        }
        if spec.spawn_count == 0
            || spec.spawn_count > 4096
            || spec.max_nearby_entities == 0
            || spec.max_nearby_entities > 4096
        {
            return Err(invalid("spawner override counts are out of range"));
        }
        if spec.required_player_range == 0
            || spec.required_player_range > 128
            || spec.spawn_range == 0
            || spec.spawn_range > 32
        {
            return Err(invalid("spawner override ranges are out of range"));
        }
        if self.spawner_specs.len() >= 512 && !self.spawner_specs.contains_key(&key) {
            return Err(invalid("too many spawner overrides"));
        }
        self.spawner_specs.insert(key, spec);
        Ok(())
    }
    /// The preserved vanilla parameters for one spawner, if an import set
    /// any. Shared by the live spawn loop and the Anvil export projection.
    pub(crate) fn spawner_spec(&self, pos: (i32, i32, i32)) -> Option<&SpawnerSpec> {
        self.spawner_specs
            .get(&format!("{},{},{}", pos.0, pos.1, pos.2))
    }
    fn insert(&mut self, kind: Kind, position: PlayerPosition, baby: bool) -> Event {
        self.insert_sized(kind, position, baby, 1)
    }
    fn insert_sized(
        &mut self,
        kind: Kind,
        position: PlayerPosition,
        baby: bool,
        size: u8,
    ) -> Event {
        self.insert_sized_health(kind, position, baby, size, None)
    }
    /// Insert with an explicit health value. The 1.7.10 mooshroom shear
    /// replacement copies the original mob's health (`setHealth`) before it
    /// is ever seen, so the value must be set before the spawn packet is
    /// built 窶・a post-insert adjustment would broadcast the wrong watcher.
    fn insert_sized_health(
        &mut self,
        kind: Kind,
        position: PlayerPosition,
        baby: bool,
        size: u8,
        health: Option<i16>,
    ) -> Event {
        let size = if kind.splitting() {
            size.clamp(1, 4)
        } else {
            1
        };
        let id = self.next_id;
        self.next_id += 1;
        let mob = Mob {
            id,
            kind,
            position,
            health: health.unwrap_or(if kind.splitting() {
                i16::from(size) * i16::from(size)
            } else {
                kind.health()
            }),
            hit_tick: 0,
            knockback: [0.0; 3],
            far_from_player_ticks: 0,
            bite_tick: 0,
            fuse: 0,
            creeper_igniting: false,
            creeper_powered: false,
            breed_tick: 0,
            love_until: 0,
            baby,
            age_ticks: 0,
            waypoint: None,
            sheared: false,
            next_egg_tick: self.last_tick + 6000 + u64::from(id.unsigned_abs() % 6000),
            profession: (hash(self.last_tick ^ id as u64) % 5) as u8,
            trade_uses: [0; crate::villager_trades::MAX_OFFERS],
            trade_xp: 0,
            size,
            anger_until: 0,
            bright_spider: false,
            zombie_villager: false,
            // Java's uncommon break-door capability is assigned on spawn,
            // not enabled for every zombie in Hard mode.
            can_break_wooden_doors: kind == Kind::Zombie
                && hash(self.last_tick ^ id as u64 ^ 0x2a3814f7).is_multiple_of(20),
            door_break_target: None,
            door_break_started: 0,
            saddled: false,
            pack: HorsePack::default(),
            variant: HORSE_VARIANT_HORSE,
            tamed: false,
            tame_progress: 0,
            owner: [0; 36],
            owner_bound: false,
            sitting: false,
            collar: 14, // Java 1.7.10 default red collar, shown once tamed.
            attack_target: None,
            fence_anchor: None,
            rider: None,
            mount: None,
            leash_holder: None,
            last_ride_tick: 0,
            custom_name: CustomName::default(),
            name_visible: false,
            no_ai: false,
        };
        let event = mob.spawn();
        self.entities.insert(id, mob);
        event
    }
    /// Java 1.7.10 natural spider jockey: the adult spider spawns first,
    /// then an adult skeleton at the same spot, then the Attach Entities
    /// (0x1B) packet binds the skeleton to the spider (the codebase-wide
    /// mount mechanism, mirrored by `dismount`'s vehicle-id -1 detach).
    /// Unlike modern versions' baby zombie jockeys, 1.7.10 spiders carry a
    /// skeleton — which keeps its bow AI and shoots from the spider's back.
    /// The link lives only in memory: `Mob::mount` is `#[serde(skip)]`, the
    /// snapshot stores both entities individually, and a restart lets the
    /// skeleton walk on its own. The caller validates both bodies'
    /// clearance and the caps, because this inserts two entities at once.
    fn spawn_spider_jockey(&mut self, at: PlayerPosition) -> Vec<Event> {
        let mut events = vec![self.insert_sized(Kind::Spider, at, false, 1)];
        let spider = self.next_id - 1;
        let skeleton_event = self.insert_sized(Kind::Skeleton, at, false, 1);
        let skeleton = self.next_id - 1;
        if let Some(rider) = self.entities.get_mut(&skeleton) {
            rider.mount = Some(spider);
        }
        events.push(skeleton_event);
        events.push(crate::vehicles::attachment(skeleton, spider));
        events
    }
    /// Persist a bounded 1.7.10 Mob summon *before* publishing the spawn
    /// packet. Reuse the same entity IDs, AI and save format as natural spawns.
    /// The curated NBT subset (CustomName, CustomNameVisible, NoAI, Tamed,
    /// Variant) arrives
    /// already validated by `commands::summon_arguments`; full SNBT and
    /// equipment require their own implementations. Bosses use the exact
    /// 1.7.10 EntityList names (EnderDragon 63, WitherBoss 64) and share the
    /// engine-tested boss AI, health and drops; the soul-sand/wither-skull
    /// build still has no implementation and is tracked separately.
    pub fn summon_command(
        &mut self,
        world: &World,
        entity: &str,
        at: PlayerPosition,
        nbt: &SummonOptions,
    ) -> io::Result<Event> {
        let mut kind = match entity {
            "Zombie" => Kind::Zombie,
            "Skeleton" => Kind::Skeleton,
            "Creeper" => Kind::Creeper,
            "Spider" => Kind::Spider,
            "CaveSpider" => Kind::CaveSpider,
            "Enderman" => Kind::Enderman,
            "Slime" => Kind::Slime,
            "Witch" => Kind::Witch,
            "Cow" => Kind::Cow,
            "Pig" => Kind::Pig,
            "Sheep" => Kind::Sheep,
            "Chicken" => Kind::Chicken,
            "Horse" | "EntityHorse" | "Donkey" | "Mule" => Kind::Horse,
            "Wolf" => Kind::Wolf,
            // The jar registers `Ozelot`; `Ocelot` stays accepted as the
            // long-standing alias (like Horse|EntityHorse above).
            "Ocelot" | "Ozelot" => Kind::Ocelot,
            "Villager" => Kind::Villager,
            "VillagerGolem" => Kind::IronGolem,
            "PigZombie" => Kind::ZombiePigman,
            "LavaSlime" => Kind::MagmaCube,
            "Blaze" => Kind::Blaze,
            "Ghast" => Kind::Ghast,
            // 1.7.10 EntityList names (minecraft-data data/pc/1.7
            // entities.json: 63 EnderDragon, 64 WitherBoss). /summon is not
            // the dragon's natural End-entry path; it bypasses summon_boss
            // progression rules exactly like vanilla createEntityByName, so
            // multiple summons are not restricted here. "Wither" is not a
            // 1.7.10 name and stays rejected.
            "EnderDragon" => Kind::EnderDragon,
            "WitherBoss" => Kind::Wither,
            // EntityList addMapping names verified from the 1.7.10 source
            // (docs/70). The mooshroom registers as `MushroomCow`; plain
            // "Mooshroom" is not a 1.7.10 name and stays rejected. The
            // wither skeleton has no name of its own 窶・it arrives as a
            // Skeleton with the `SkeletonType` tag below.
            "Squid" => Kind::Squid,
            "Silverfish" => Kind::Silverfish,
            "MushroomCow" => Kind::Mooshroom,
            "SnowMan" => Kind::SnowMan,
            "Bat" => Kind::Bat,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "unsupported 1.7.10 Mob name",
                ))
            }
        };
        // EntitySkeleton#readEntityFromNBT reads `SkeletonType` (verified
        // 1.7.10): 1 = wither skeleton. Every other entity ignores the tag,
        // and commands refuses values outside {0, 1} up front.
        if kind == Kind::Skeleton && nbt.skeleton_type == Some(1) {
            kind = Kind::WitherSkeleton;
        }
        // Explicit /summon is distinct from *natural* spawning. Flat worlds
        // must still run AI for summoned mobs even with natural spawning off.
        if !at.is_valid()
            || physics::collides(world, &at)
            || self.entities.len() >= MAX_LOADED_MOBS
            || self.next_id >= 1_000_000
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Mob spawn position/cap invalid",
            ));
        }
        if self.difficulty == Some(0) && !kind.peaceful_safe() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "hostile Mob cannot remain in Peaceful",
            ));
        }
        let previous_id = self.next_id;
        let mut packet = self.insert(kind, at, false);
        if nbt.no_ai
            || nbt.name_visible
            || nbt.custom_name.is_some()
            || nbt.tamed
            || nbt.variant != 0
            || nbt.chested
            || nbt.profession.is_some()
        {
            // Apply the tag before the save below and rebuild the spawn
            // packet, so the first tracker and the durable snapshot agree.
            let mob = self.entities.get_mut(&previous_id).expect("inserted Mob");
            mob.no_ai = nbt.no_ai;
            mob.name_visible = nbt.name_visible;
            if let Some(name) = &nbt.custom_name {
                mob.custom_name.set(name);
            }
            // 1.7.10 EntityHorse NBT: Tamed and Variant are horse concepts;
            // `commands` refuses the keys for other species upstream is not
            // possible (shared subset), so a non-horse summon ignores them.
            if kind == Kind::Horse {
                mob.tamed = nbt.tamed;
                // 1.7.10 registers Donkey and Mule as EntityHorse names that
                // preset the Type tag; an explicit Variant wins (vanilla
                // createEntityFromNBT applies Type after the name default).
                mob.variant = match entity {
                    "Donkey" if nbt.variant == 0 => HORSE_VARIANT_DONKEY,
                    "Mule" if nbt.variant == 0 => HORSE_VARIANT_MULE,
                    _ => nbt.variant,
                };
                // ChestedHorse only exists for donkeys and mules; a plain
                // horse with the tag stays chest-free (HorsePack::validate
                // would otherwise reject every future click).
                mob.pack.has_chest =
                    nbt.chested && matches!(mob.variant, HORSE_VARIANT_DONKEY | HORSE_VARIANT_MULE);
            }
            // 1.7.10 EntityVillager NBT: Profession is a villager concept,
            // ignored on other species exactly like the horse tags. When it
            // is absent, the random per-spawn assignment from vanilla stays.
            if kind == Kind::Villager {
                if let Some(profession) = nbt.profession {
                    mob.profession = profession;
                }
            }
            packet = mob.spawn();
        }
        if let Err(error) = self.save(world) {
            self.entities.remove(&previous_id);
            self.next_id = previous_id;
            return Err(error);
        }
        Ok(packet)
    }

    /// An egg impact may spawn one baby chicken, under the existing Mob cap.
    pub fn hatch_egg(&mut self, world: &World, at: PlayerPosition) -> Option<Event> {
        if self.entities.len() >= MAX_LOADED_MOBS
            || self.next_id >= 1_000_000
            || !at.is_valid()
            || physics::collides(world, &at)
        {
            return None;
        }
        Some(self.insert(Kind::Chicken, at, true))
    }
    /// Set zombie-villager metadata before sending the authoritative spawn.
    /// The former villager's age and profession survive for future curing.
    fn insert_zombie_villager(
        &mut self,
        position: PlayerPosition,
        baby: bool,
        profession: u8,
    ) -> Event {
        let id = self.next_id;
        let _ = self.insert(Kind::Zombie, position, baby);
        let mob = self.entities.get_mut(&id).expect("newly inserted zombie");
        mob.zombie_villager = true;
        mob.profession = profession;
        mob.spawn()
    }

    /// Resolve zombie-on-villager melee on the server. The existing mob tick
    /// calls this once; each zombie's bite cooldown prevents duplicated hits.
    fn zombies_attack_villagers(
        &mut self,
        now: u64,
        world: &World,
        players: &[PlayerPosition],
        events: &mut Vec<Event>,
    ) {
        if self.difficulty == Some(0) {
            return;
        }
        let attackers: Vec<_> = self
            .entities
            .values()
            .filter(|mob| {
                mob.kind == Kind::Zombie
                    && !mob.no_ai
                    && mob.health > 0
                    && (mob.bite_tick == 0 || now.saturating_sub(mob.bite_tick) >= ATTACK_INTERVAL)
            })
            .map(|mob| (mob.id, mob.position))
            .collect();
        for (zombie_id, origin) in attackers {
            let victim_id = self
                .entities
                .values()
                .filter(|mob| {
                    mob.kind == Kind::Villager
                        && mob.nearby(origin, 1.6)
                        // A player closer than the villager takes target
                        // priority; the zombie must not burn its bite cooldown
                        // by attacking a collocated villager instead.
                        && !players.iter().any(|player| {
                            distance_3d(origin, *player)
                                <= distance_3d(origin, mob.position)
                        })
                        && can_see(world, origin, mob.position)
                })
                .min_by(|a, b| {
                    distance_3d(origin, a.position).total_cmp(&distance_3d(origin, b.position))
                })
                .map(|mob| mob.id);
            let Some(victim_id) = victim_id else { continue };
            if let Some(zombie) = self.entities.get_mut(&zombie_id) {
                zombie.bite_tick = now;
            }
            let Some(villager) = self.entities.get_mut(&victim_id) else {
                continue;
            };
            villager.health -= 3;
            events.push(villager.status(if villager.health <= 0 { 3 } else { 2 }));
            if villager.health > 0 {
                events.push(villager.health_metadata());
                events.push(villager.knockback_from(origin));
                continue;
            }
            // Old entity ID must be destroyed before any replacement is sent
            // to multiple clients; only the shared next_id allocates new IDs.
            let victim = self.entities.remove(&victim_id).expect("living victim");
            events.push(multiplayer::destroy(victim_id));
            let roll = hash(now ^ zombie_id as u64 ^ victim_id as u64);
            if zombie_infects_villager(self.difficulty.unwrap_or(2), roll)
                && self.entities.len() < MAX_LOADED_MOBS
                && self.next_id < 1_000_000
            {
                events.push(self.insert_zombie_villager(
                    victim.position,
                    victim.baby,
                    victim.profession,
                ));
            }
        }
    }
    /// Construct a server-owned boss. External summoning rules must validate
    /// soul sand/skulls or End progression before calling this method.
    pub fn summon_boss(
        &mut self,
        world: &World,
        kind: u8,
        position: PlayerPosition,
    ) -> Option<Event> {
        let creature = match kind {
            63 => Kind::EnderDragon,
            64 => Kind::Wither,
            _ => return None,
        };
        if !position.is_valid()
            || !self.enabled
            || self.entities.len() >= MAX_LOADED_MOBS
            || self.next_id >= 1_000_000
            || self.difficulty == Some(0)
            || self.entities.values().any(|entity| entity.kind == creature)
            || (creature == Kind::EnderDragon
                && (world.dimension() != crate::dimensions::Dimension::End || self.dragon_defeated))
        {
            return None;
        }
        Some(self.insert(creature, position, false))
    }
    /// A value-bound merchant snapshot for opening the 1.7.10 trade window:
    /// (profession, per-entry uses, accumulated villager XP). Binding to a
    /// value keeps the session free to re-lock the registry afterwards.
    pub fn merchant_snapshot(
        &self,
        id: i32,
        player: PlayerPosition,
    ) -> Option<(u8, [u8; crate::villager_trades::MAX_OFFERS], u32)> {
        let villager = self.entities.get(&id)?;
        if villager.kind != Kind::Villager || !villager.nearby(player, 3.0) {
            return None;
        }
        Some((villager.profession, villager.trade_uses, villager.trade_xp))
    }
    /// Terms for a selected trade entry, or None when the counterparty is no
    /// longer tradeable: dead, out of reach, or not yet unlocked. Purely a
    /// check; the caller commits the inventory exchange first and only then
    /// records the use via `merchant_record`, so a rejected trade never
    /// debits (#1091).
    pub fn merchant_terms(
        &self,
        id: i32,
        player: PlayerPosition,
        button: usize,
    ) -> Option<crate::villager_trades::TradeOffer> {
        let (profession, uses, _) = self.merchant_snapshot(id, player)?;
        if button >= crate::villager_trades::unlocked_count(&uses) {
            return None;
        }
        Some(crate::villager_trades::table(profession)[button])
    }
    /// Record a completed trade: the entry's uses saturate and the villager
    /// accumulates XP exactly once per committed exchange (#1131).
    pub fn merchant_record(&mut self, id: i32, button: usize) {
        let Some(villager) = self.entities.get_mut(&id) else {
            return;
        };
        if villager.kind != Kind::Villager {
            return;
        }
        let entry = button.min(crate::villager_trades::MAX_OFFERS - 1);
        let xp = crate::villager_trades::table(villager.profession)[entry].xp;
        villager.trade_uses[entry] = villager.trade_uses[entry].saturating_add(1);
        villager.trade_xp = villager.trade_xp.saturating_add(u32::from(xp));
    }
    /// Split a defeated large slime/magma cube; every child receives an
    /// independent authoritative ID and an ordinary Protocol 5 spawn packet.
    fn split(&mut self, parent: Mob) -> Vec<Event> {
        if !parent.kind.splitting() || parent.size <= 1 {
            return Vec::new();
        }
        let child_size = parent.size / 2;
        let count = 2 + (hash(parent.id as u64 ^ self.last_tick) % 3) as usize;
        let mut events = Vec::new();
        for index in 0..count {
            if self.entities.len() >= MAX_LOADED_MOBS || self.next_id >= 1_000_000 {
                break;
            }
            let angle = (index as f64) * std::f64::consts::TAU / count as f64;
            let position = PlayerPosition {
                x: parent.position.x + angle.cos() * 0.4,
                y: parent.position.y,
                z: parent.position.z + angle.sin() * 0.4,
            };
            if position.is_valid() {
                events.push(self.insert_sized(parent.kind, position, false, child_size));
            }
        }
        events
    }
    /// Natural Survival only, preserving flat E2E world behaviour.
    pub fn new_with_difficulty(world: &World, enabled: bool, difficulty: u8) -> Self {
        // Do not place fixed zombies/skeletons near (0,0) at world creation:
        // that bypassed all biome, light, player-radius and world-spawn checks.
        // Only the validated natural-spawn tick may create initial monsters.
        Self {
            next_id: BASE_ID,
            enabled: enabled && world.is_natural(),
            difficulty: Some(difficulty.min(3)),
            ..Self::default()
        }
    }
    /// Snapshot only living server-authoritative Mob positions for block
    /// contact sensors. Does not expose client-provided movement or mutate AI.
    pub fn contact_positions(&self) -> Vec<PlayerPosition> {
        self.entities.values().map(|mob| mob.position).collect()
    }

    /// Read-only, bounded hitboxes for dispenser arrows. No Mob state is
    /// modified while the projectile worker advances its physics.
    pub fn projectile_targets(&self) -> Vec<(i32, PlayerPosition, f64, f64)> {
        self.entities
            .values()
            .filter(|mob| mob.health > 0)
            .map(|mob| {
                let (radius, height) = projectile_hitbox(mob);
                (mob.id, mob.position, radius, height)
            })
            .collect()
    }

    /// Apply one server-confirmed dispenser arrow hit. Damage and death drops
    /// are authoritative; the normal invulnerability window prevents duplicate
    /// damage when multiple projectiles strike in the same tick.
    pub fn damage_from_dispenser_arrow(
        &mut self,
        id: i32,
        tick: u64,
    ) -> Option<(PlayerPosition, Vec<Event>)> {
        let mob = self.entities.get_mut(&id)?;
        if mob.hit_tick != 0 && tick.saturating_sub(mob.hit_tick) < 10 {
            return None;
        }
        mob.hit_tick = tick;
        mob.health -= 2;
        let killed = mob.health <= 0;
        let at = mob.position;
        let mut events = if killed {
            vec![mob.status(3), multiplayer::destroy(id)]
        } else {
            vec![mob.status(2), mob.health_metadata()]
        };
        if killed {
            let mob = self.entities.remove(&id)?;
            if let Some(drop) = mob.death_drop() {
                self.pending_drops.push(drop);
            }
            self.pending_drops.extend(mob.extra_death_drops());
            if mob.kind == Kind::EnderDragon {
                self.dragon_defeated = true;
            }
            let last = mob.position;
            events.extend(self.split(mob));
            self.detach_riders(id, last, &mut events);
        }
        Some((at, events))
    }

    /// Push server-owned living entities displaced by an extending piston.
    /// The caller must durably save Mobs before publishing these teleports.
    pub fn push_by_piston(
        &mut self,
        world: &World,
        piston: &crate::world::PistonAction,
    ) -> Vec<Event> {
        if !piston.extending {
            return Vec::new();
        }
        let mut events = Vec::new();
        for mob in self.entities.values_mut() {
            if let Some(next) =
                physics::piston_push_candidate(world, &mob.position, piston.pos, piston.facing)
            {
                mob.position = next;
                events.push(multiplayer::teleport(mob.id, &next, 0.0, 0.0));
            }
        }
        events
    }

    pub fn spawn_events(&self) -> impl Iterator<Item = Event> + '_ {
        self.entities
            .values()
            .copied()
            .map(Mob::spawn)
            .chain(self.tether_snapshots())
            .chain(self.arrows.values().copied().map(Arrow::spawn))
            .chain(self.orbs.iter().map(|(&id, &(at, amount, _))| {
                let mut body = Vec::new();
                write_varint(id as u32, &mut body);
                for value in [at.x, at.y, at.z] {
                    body.extend_from_slice(&((value * 32.0).floor() as i32).to_be_bytes());
                }
                body.extend_from_slice(&(amount as i16).to_be_bytes());
                Event { id: 0x11, body }
            }))
    }
    /// Spawn a server-owned XP orb. No immediate XP award occurs. An orb
    /// requested outside the block column (a void death) is refused: like
    /// vanilla, the drop simply disappears rather than persisting a fixed-
    /// point entity below the world floor.
    pub fn spawn_xp(&mut self, at: PlayerPosition, amount: u16) -> Option<Event> {
        if amount == 0 || !at.is_valid() || self.orbs.len() >= 256 || self.next_id >= 1_000_000 {
            return None;
        }
        let id = self.next_id;
        self.next_id += 1;
        self.orbs.insert(id, (at, amount, self.last_tick));
        let mut body = Vec::new();
        write_varint(id as u32, &mut body);
        for value in [at.x, at.y, at.z] {
            body.extend_from_slice(&((value * 32.0).floor() as i32).to_be_bytes());
        }
        body.extend_from_slice(&(amount as i16).to_be_bytes());
        Some(Event { id: 0x11, body })
    }
    /// Grant XP durably before consuming its world orb. The caller holds the
    /// shared Mob mutex during the commit closure; another player's session
    /// cannot claim this same entity while its owner is being persisted.
    /// On save failure there is no destroy packet or orb removal to replay.
    pub fn collect_xp_committed(
        &mut self,
        player: PlayerPosition,
        collector: i32,
        commit: impl FnOnce(u32) -> io::Result<()>,
    ) -> io::Result<Option<(u32, Vec<Event>)>> {
        let Some((&id, &(_, amount, _))) = self.orbs.iter().find(|(_, (at, _, _))| {
            let d =
                (at.x - player.x).powi(2) + (at.y - player.y).powi(2) + (at.z - player.z).powi(2);
            d <= 2.25
        }) else {
            return Ok(None);
        };
        let credited = u32::from(amount);
        // No in-memory mutation or Protocol 5 events can precede the durable
        // XP write. The only fallible step runs before the removal below.
        commit(credited)?;
        self.orbs.remove(&id);
        // Protocol 5 S0D Collect Item reads two big-endian i32 entity IDs.
        // VarInts make this packet too short, disconnecting vanilla 1.7.10.
        let mut body = Vec::with_capacity(8);
        body.extend_from_slice(&id.to_be_bytes());
        body.extend_from_slice(&collector.to_be_bytes());
        Ok(Some((
            credited,
            vec![Event { id: 0x0d, body }, multiplayer::destroy(id)],
        )))
    }

    /// Compatibility helper for in-process Mob tests only. Runtime pickups
    /// must use collect_xp_committed with a durable player-XP write.
    #[cfg(test)]
    pub fn collect_xp(
        &mut self,
        player: PlayerPosition,
        collector: i32,
    ) -> Option<(u32, Vec<Event>)> {
        self.collect_xp_committed(player, collector, |_| Ok(()))
            .ok()
            .flatten()
    }
    pub fn take_drops(&mut self) -> Vec<(Stack, (i32, i32, i32))> {
        std::mem::take(&mut self.pending_drops)
    }
    pub fn take_explosions(&mut self) -> Vec<Explosion> {
        std::mem::take(&mut self.explosions)
    }
    /// Drain the wooden buttons an Arrow touched this tick. The session
    /// loop applies each press through World::press_button_by_arrow and
    /// broadcasts the resulting block change.
    pub fn take_button_presses(&mut self) -> Vec<(i32, i32, i32)> {
        std::mem::take(&mut self.pending_button_presses)
    }
    /// An explosion damages every nearby participant once, with wall
    /// occlusion, and damages server-owned mobs before clients are notified.
    pub fn queue_explosion_hits(
        &mut self,
        world: &World,
        explosions: &[Explosion],
        participants: &[(i32, PlayerPosition)],
    ) -> Vec<Event> {
        let mut events = Vec::new();
        for explosion in explosions {
            for &(id, player) in participants {
                let raw = blast_damage(world, explosion, player);
                if raw == 0 {
                    continue;
                }
                let entry = self
                    .pending_blast_damage
                    .entry(id)
                    .or_insert((0, explosion.origin));
                entry.0 = entry.0.saturating_add(raw).min(40);
                if entry.1 != explosion.origin {
                    entry.1 = DamageOrigin::Mixed;
                }
            }
            let affected: Vec<_> = self
                .entities
                .values()
                .filter_map(|mob| {
                    let raw = blast_damage(world, explosion, mob.position);
                    (raw > 0).then_some((mob.id, raw))
                })
                .collect();
            let mut dead = Vec::new();
            for (id, raw) in affected {
                if let Some(mob) = self.entities.get_mut(&id) {
                    mob.health -= i16::from(raw);
                    events.push(mob.status(if mob.health <= 0 { 3 } else { 2 }));
                    if mob.health > 0 {
                        events.push(mob.health_metadata());
                        events.push(mob.knockback_from(explosion.position));
                    }
                    if mob.health <= 0 {
                        dead.push(id);
                    }
                }
            }
            for id in dead {
                if let Some(mob) = self.entities.remove(&id) {
                    if let Some(drop) = mob.death_drop() {
                        self.pending_drops.push(drop);
                    }
                    self.pending_drops.extend(mob.extra_death_drops());
                    events.push(multiplayer::destroy(id));
                    let last = mob.position;
                    events.extend(self.split(mob));
                    self.detach_riders(id, last, &mut events);
                }
            }
        }
        events
    }
    /// Lightning strike damage (docs/65 §7/§8). 1.7.10 semantics verified
    /// from decompiled source: every entity whose box overlaps the bolt's
    /// strike box gets `Entity.onStruckByLightning` — 5 damage through the
    /// `inFire` source (armor applies; see `DamageOrigin::Lightning` for the
    /// scaling deviations) plus per-kind overrides. Deaths mirror explosion
    /// kills exactly (drops, splits, riders).
    ///
    /// Overrides verified in 1.7.10: `EntityPig` never calls super — a struck
    /// pig takes no damage and is replaced on the spot by a fresh
    /// Zombie Pigman (vanilla hands it a golden sword; this engine models no
    /// mob equipment, recorded deviation). `EntityCreeper` calls super first
    /// and then charges: a surviving creeper gains DataWatcher byte 17 and
    /// doubles its blast radius. Brown mooshroom conversion is a 1.8+
    /// feature and is deliberately absent from this 1.7.10 server.
    pub fn queue_lightning_hits(
        &mut self,
        at: PlayerPosition,
        participants: &[(i32, PlayerPosition)],
    ) -> Vec<Event> {
        const DAMAGE: u8 = 5;
        // The 1.7.10 player box is 0.6 wide and 1.8 tall.
        const PLAYER_HALF_WIDTH: f64 = 0.3;
        const PLAYER_HEIGHT: f64 = 1.8;
        let mut events = Vec::new();
        for &(id, player) in participants {
            if !lightning_reaches(at, player, PLAYER_HALF_WIDTH, PLAYER_HEIGHT) {
                continue;
            }
            let entry = self
                .pending_blast_damage
                .entry(id)
                .or_insert((0, DamageOrigin::Lightning));
            entry.0 = entry.0.saturating_add(DAMAGE).min(40);
            if entry.1 != DamageOrigin::Lightning {
                entry.1 = DamageOrigin::Mixed;
            }
        }
        let affected: Vec<_> = self
            .entities
            .values()
            .filter(|mob| {
                let (half_width, height) = projectile_hitbox(mob);
                lightning_reaches(at, mob.position, half_width, height)
            })
            .map(|mob| (mob.id, mob.kind))
            .collect();
        let mut dead = Vec::new();
        let mut struck_pigs = Vec::new();
        for (id, kind) in affected {
            if kind == Kind::Pig {
                struck_pigs.push(id);
                continue;
            }
            if let Some(mob) = self.entities.get_mut(&id) {
                mob.health -= i16::from(DAMAGE);
                events.push(mob.status(if mob.health <= 0 { 3 } else { 2 }));
                if mob.health > 0 {
                    events.push(mob.health_metadata());
                    events.push(mob.knockback_from(at));
                    if mob.kind == Kind::Creeper && !mob.creeper_powered {
                        // EntityCreeper.onStruckByLightning: super call first
                        // (the 5 damage above), then DataWatcher byte 17 = 1.
                        mob.creeper_powered = true;
                        events.push(mob.creeper_charged_update());
                    }
                }
                if mob.health <= 0 {
                    dead.push(id);
                }
            }
        }
        for id in dead {
            if let Some(mob) = self.entities.remove(&id) {
                if let Some(drop) = mob.death_drop() {
                    self.pending_drops.push(drop);
                }
                self.pending_drops.extend(mob.extra_death_drops());
                events.push(multiplayer::destroy(id));
                let last = mob.position;
                events.extend(self.split(mob));
                self.detach_riders(id, last, &mut events);
            }
        }
        for id in struck_pigs {
            // EntityPig.onStruckByLightning: no damage, no loot, the pig is
            // destroyed and a brand-new Zombie Pigman spawns in its place.
            // The engine's entity cap can refuse the replacement, leaving
            // the pig unharmed — vanilla has no such cap.
            if self.entities.len() >= MAX_LOADED_MOBS || self.next_id >= 1_000_000 {
                continue;
            }
            if let Some(pig) = self.entities.remove(&id) {
                events.push(multiplayer::destroy(id));
                events.push(self.insert(Kind::ZombiePigman, pig.position, false));
            }
        }
        events
    }

    /// Attack a mob with authoritative held equipment, reach and cooldown.
    pub fn player_attack(
        &mut self,
        id: i32,
        at: PlayerPosition,
        held: Option<Stack>,
        tick: u64,
    ) -> Option<Attack> {
        let mob = self.entities.get_mut(&id)?;
        // Entity positions refer to FEET; the actual attack comes from the
        // player's eye and can reach a large/tall Mob's bounding box even
        // when the feet-to-feet 3-D distance exceeds three blocks.
        let (half_width, height) = projectile_hitbox(mob);
        let horizontal = (mob.position.x - at.x).hypot(mob.position.z - at.z);
        let eye = at.y + 1.62;
        let gap_y = if eye < mob.position.y {
            mob.position.y - eye
        } else if eye > mob.position.y + height {
            eye - (mob.position.y + height)
        } else {
            0.0
        };
        let reach = 3.0 + half_width;
        if horizontal.hypot(gap_y) > reach
            || (mob.hit_tick != 0 && tick.saturating_sub(mob.hit_tick) < 10)
        {
            return None;
        }
        mob.hit_tick = tick;
        mob.health -= damage_held(held);
        let killed = mob.health <= 0;
        let impulse = (!killed).then(|| mob.knockback_from(at));
        let result = Attack {
            events: if killed {
                vec![mob.status(3), multiplayer::destroy(id)]
            } else {
                vec![
                    mob.status(2),
                    mob.health_metadata(),
                    impulse.expect("living mob"),
                ]
            },
            drop: if killed { mob.death_drop() } else { None },
            experience: if killed {
                u32::from(mob.experience_on_player_kill())
            } else {
                0
            },
        };
        let mut result = result;
        if killed {
            self.pending_drops.extend(mob.extra_death_drops());
            if let Some(parent) = self.entities.remove(&id) {
                if parent.kind == Kind::EnderDragon {
                    self.dragon_defeated = true;
                }
                let last = parent.position;
                result.events.extend(self.split(parent));
                self.detach_riders(id, last, &mut result.events);
            }
        } else if mob.kind == Kind::ZombiePigman {
            // Pigmen communicate retaliation to their nearby group; an
            // unrelated Enderman never receives this anger state.
            let position = mob.position;
            self.alert_nearby_pigmen(position, tick);
        } else if matches!(mob.kind, Kind::Enderman | Kind::Spider | Kind::CaveSpider) {
            // A spider attacked in bright light must retaliate even though
            // naturally neutral spiders do not start fights on their own.
            mob.anger_until = tick.saturating_add(1200);
        }
        Some(result)
    }

    /// A single attacked pigman warns its local herd, including itself.
    /// Limits are bounded to an already loaded set of Mob entities.
    fn alert_nearby_pigmen(&mut self, attacked: PlayerPosition, tick: u64) {
        let until = tick.saturating_add(1200);
        for peer in self.entities.values_mut() {
            if peer.kind != Kind::ZombiePigman {
                continue;
            }
            let dx = peer.position.x - attacked.x;
            let dz = peer.position.z - attacked.z;
            let dy = (peer.position.y - attacked.y).abs();
            if dx * dx + dz * dz <= 32.0 * 32.0 && dy <= 16.0 {
                peer.anger_until = peer.anger_until.max(until);
            }
        }
    }

    /// Hard-only wooden-door breaking (240 ticks, server authority).
    /// The caller holds the world and mob locks and broadcasts BOTH changed
    /// block coordinates after this method returns. Existing doors are never
    /// edited on Easy/Normal or by zombies without the rare capability.
    pub fn break_wooden_doors(
        &mut self,
        world: &mut World,
        world_path: &Path,
        now: u64,
        players: &[PlayerPosition],
    ) -> io::Result<Vec<(i32, i32, i32)>> {
        if self.difficulty != Some(3) {
            for mob in self.entities.values_mut() {
                mob.door_break_target = None;
            }
            return Ok(Vec::new());
        }
        let mut targets = players.to_vec();
        targets.extend(
            self.entities
                .values()
                .filter(|mob| mob.kind == Kind::Villager)
                .map(|mob| mob.position),
        );
        let mut broken = Vec::new();
        for mob in self.entities.values_mut() {
            if mob.kind != Kind::Zombie || !mob.can_break_wooden_doors || mob.health <= 0 {
                continue;
            }
            let current = targets
                .iter()
                .copied()
                .filter(|target| distance_3d(*target, mob.position) <= 16.0)
                .filter_map(|target| {
                    closed_wooden_door_on_path(world, mob.position, target)
                        .map(|door| (distance_3d(target, mob.position), door))
                })
                .min_by(|a, b| a.0.total_cmp(&b.0))
                .map(|(_, door)| door);
            if current != mob.door_break_target {
                mob.door_break_target = current;
                mob.door_break_started = now;
                continue;
            }
            let Some([x, y, z]) = current else { continue };
            if now.saturating_sub(mob.door_break_started) < 240 {
                continue;
            }
            // A paired world transaction never publishes half a door.
            if world.update_many_and_save(world_path, &[(x, y, z, 0), (x, y + 1, z, 0)])? {
                broken.extend([(x, y, z), (x, y + 1, z)]);
                self.pending_drops.push((
                    Stack {
                        id: 324, // wooden door item
                        count: 1,
                        damage: 0,
                        nbt: None,
                    },
                    (x, y, z),
                ));
            }
            mob.door_break_target = None;
            mob.door_break_started = 0;
            if broken.len() >= 8 {
                break; // maximum four paired door edits per caller pass
            }
        }
        if !broken.is_empty() {
            self.save(world)?;
        }
        Ok(broken)
    }

    /// Grazing is server-owned and persisted before clients see sheep wool
    /// regrowth. Each sheep has a bounded chance every other game tick:
    /// adults 1/500, babies 1/25. Grass blocks turn into dirt on success.
    /// At most four grazing edits run in a single global tick.
    pub fn graze(
        &mut self,
        world: &mut World,
        world_path: &Path,
        tick: u64,
    ) -> io::Result<Vec<GrazingUpdate>> {
        if tick <= self.last_graze_tick || !tick.is_multiple_of(2) {
            return Ok(Vec::new());
        }
        self.last_graze_tick = tick;
        let mut events = Vec::new();
        for mob in self.entities.values_mut() {
            if events.len() >= 4 {
                break;
            }
            if mob.kind != Kind::Sheep {
                continue;
            }
            let chance = if mob.baby { 25 } else { 500 };
            if !hash(tick ^ (mob.id as u64).wrapping_mul(0x9e3779b97f4a7c15)).is_multiple_of(chance)
            {
                continue;
            }
            let (x, y, z) = (
                mob.position.x.floor() as i32,
                mob.position.y.floor() as i32 - 1,
                mob.position.z.floor() as i32,
            );
            if !(0..255).contains(&y) || world.get(x, y, z) >> 4 != 2 {
                continue;
            }
            // Do not mutate the Mob before the world snapshot commits.
            if world.update_and_save(world_path, x, y, z, 3 << 4)? {
                if mob.sheared {
                    mob.sheared = false;
                    let mut body = mob.id.to_be_bytes().to_vec();
                    body.extend_from_slice(&[16, 0, 0x7f]);
                    events.push((Some(Event { id: 0x1c, body }), (x, y, z)));
                } else {
                    // A grass change still needs a block packet, even when
                    // the sheep already has its wool.
                    events.push((None, (x, y, z)));
                }
            }
        }
        if !events.is_empty() {
            self.save(world)?;
        }
        Ok(events)
    }

    /// Cow milking is read-only for the animal; inventory substitution and
    /// persistence belong to the authenticated player session.
    pub fn can_milk(&self, id: i32, at: PlayerPosition, held: Option<Stack>) -> bool {
        held.is_some_and(|item| item.id == 325)
            && self.entities.get(&id).is_some_and(|mob| {
                // EntityMooshroom#interact delegates everything that is
                // neither bowl nor shears to EntityCow#interact, so a
                // mooshroom accepts the cow's bucket exactly like a cow.
                matches!(mob.kind, Kind::Cow | Kind::Mooshroom) && !mob.baby && mob.nearby(at, 3.0)
            })
    }
    /// 1.7.10 EntityMooshroom#interact bowl branch: an adult mooshroom
    /// turns one held bowl (281) into mushroom stew (282). The caller
    /// performs the atomic inventory exchange (`exchange_one_held`), so a
    /// stacked bowl is never consumed when the inventory has no room.
    pub fn can_mushroom_stew(&self, id: i32, at: PlayerPosition, held: Option<Stack>) -> bool {
        held.is_some_and(|item| item.id == 281)
            && self
                .entities
                .get(&id)
                .is_some_and(|mob| mob.kind == Kind::Mooshroom && !mob.baby && mob.nearby(at, 3.0))
    }
    /// 1.7.10 EntityMooshroom#interact shears branch: the mooshroom is
    /// destroyed on the spot, a fresh adult cow takes its place at the
    /// same position with the same health, and five red mushroom (40)
    /// items pop out. Shears durability wear is caller-owned, exactly as
    /// for sheep shearing. Returns the destroy/spawn events plus drops.
    pub fn shear_mooshroom(
        &mut self,
        id: i32,
        at: PlayerPosition,
        held: Option<Stack>,
    ) -> Option<(Vec<Event>, Vec<Stack>)> {
        let mob = self.entities.get(&id)?;
        if mob.kind != Kind::Mooshroom
            || mob.baby
            || held?.id != 359
            || !mob.nearby(at, 3.0)
            || self.next_id >= 1_000_000
        {
            return None;
        }
        let position = mob.position;
        // Vanilla copies the current health onto the replacement cow.
        let health = mob.health.clamp(1, Kind::Cow.health());
        self.entities.remove(&id)?;
        let mut events = vec![multiplayer::destroy(id)];
        // A rider could not exist in this engine (mooshrooms are not
        // mountable), but mirror the pig-conversion detach defensively.
        self.detach_riders(id, position, &mut events);
        events.push(self.insert_sized_health(Kind::Cow, position, false, 1, Some(health)));
        let drops = (0..5)
            .map(|_| Stack {
                id: 40,
                count: 1,
                damage: 0,
                nbt: None,
            })
            .collect();
        Some((events, drops))
    }
    /// Sheep shearing is server-authoritative and changes the shared entity metadata.
    pub fn shear(
        &mut self,
        id: i32,
        at: PlayerPosition,
        held: Option<Stack>,
    ) -> Option<(Stack, Event)> {
        let mob = self.entities.get_mut(&id)?;
        if mob.kind != Kind::Sheep
            || mob.sheared
            || mob.baby
            || held?.id != 359
            || !mob.nearby(at, 3.0)
        {
            return None;
        }
        mob.sheared = true;
        let mut body = id.to_be_bytes().to_vec();
        body.extend_from_slice(&[16, 0x10, 0x7f]);
        Some((
            Stack {
                id: 35,
                count: 2,
                damage: 0,
                nbt: None,
            },
            Event { id: 0x1c, body },
        ))
    }

    /// Only a nearby, eligible animal can receive a saddle (item debit is caller-owned).
    pub fn can_saddle(&self, id: i32, player: PlayerPosition) -> bool {
        self.entities.get(&id).is_some_and(|mob| {
            matches!(mob.kind, Kind::Pig | Kind::Horse)
                && (mob.kind == Kind::Pig || mob.tamed)
                && !mob.baby
                && !mob.saddled
                && !mob.pack.has_chest
                && mob.nearby(player, 3.0)
        })
    }
    pub fn saddle(&mut self, id: i32, player: PlayerPosition) -> Option<Event> {
        if !self.can_saddle(id, player) {
            return None;
        }
        let mob = self.entities.get_mut(&id)?;
        mob.saddled = true;
        if mob.kind == Kind::Horse {
            // The GUI window slot 0 is the durable truth for a horse saddle;
            // keep the flag (mount checks, wire bit 2) in lockstep with it.
            mob.pack.saddle = Some(Stack {
                id: HorsePack::SADDLE_ITEM,
                count: 1,
                damage: 0,
                nbt: None,
            });
        }
        Some(mob.mount_metadata())
    }
    /// Java 1.7.10 EntityHorse: right-clicking a chest (item 54) onto a tamed
    /// donkey or mule attaches the 15-slot chest permanently. Saddle and
    /// chest are mutually exclusive, and plain horses reject the chest.
    /// The caller debits the held item (see the saddle path's discipline).
    pub fn can_chest(&self, id: i32, held: i16, player: PlayerPosition) -> bool {
        held == HorsePack::CHEST_ITEM
            && self.entities.get(&id).is_some_and(|mob| {
                mob.kind == Kind::Horse
                    && mob.tamed
                    && matches!(mob.variant, HORSE_VARIANT_DONKEY | HORSE_VARIANT_MULE)
                    && !mob.pack.has_chest
                    && !mob.saddled
                    && !mob.baby
                    && mob.nearby(player, 3.0)
            })
    }
    pub fn equip_chest(&mut self, id: i32, held: i16, player: PlayerPosition) -> Option<Event> {
        if !self.can_chest(id, held, player) {
            return None;
        }
        let mob = self.entities.get_mut(&id)?;
        mob.pack.has_chest = true;
        Some(mob.mount_metadata())
    }
    /// C0B Entity Action 4 is the vanilla "open horse inventory" key press
    /// while riding: only the tamed horse this rider is on owns the window.
    pub fn horse_vehicle_of(&self, rider: i32) -> Option<i32> {
        self.entities
            .iter()
            .find(|(_, mob)| mob.kind == Kind::Horse && mob.tamed && mob.rider == Some(rider))
            .map(|(id, _)| *id)
    }
    /// The authoritative storage for one horse window: a nearby tamed adult
    /// horse, its variant and `hasChest`, and the current window-order slots.
    pub fn horse_window(
        &self,
        id: i32,
        player: PlayerPosition,
    ) -> Option<(u8, bool, Vec<Option<Stack>>)> {
        let mob = self.entities.get(&id)?;
        if mob.kind != Kind::Horse || !mob.tamed || mob.baby || !mob.nearby(player, 6.0) {
            return None;
        }
        Some((mob.variant, mob.pack.has_chest, mob.pack.window_slots()))
    }
    /// Applies one validated click result to a horse's stored slots and
    /// returns the wire update. `HorsePack::validate` re-checks the whole
    /// window first: a rejected layout mutates nothing and returns `None`.
    /// The saddle flag follows slot 0 so mounting, wire bit 2 and the death
    /// drop keep a single source of truth.
    pub fn horse_store(
        &mut self,
        id: i32,
        slots: &[Option<Stack>],
        player: PlayerPosition,
    ) -> Option<Event> {
        let has_chest = {
            let mob = self.entities.get(&id)?;
            if mob.kind != Kind::Horse
                || !mob.tamed
                || mob.baby
                || !mob.nearby(player, 6.0)
                || !HorsePack::validate(mob.variant, mob.pack.has_chest, slots)
            {
                return None;
            }
            mob.pack.has_chest
        };
        let mut pack = HorsePack {
            saddle: slots.first().copied().flatten(),
            armor: slots.get(1).copied().flatten(),
            chest: [None; HORSE_CHEST_SLOTS],
            has_chest,
        };
        if has_chest {
            for (target, source) in pack.chest.iter_mut().zip(slots.iter().skip(2)) {
                *target = *source;
            }
        }
        let mob = self.entities.get_mut(&id)?;
        mob.pack = pack;
        mob.saddled = pack.saddle.is_some();
        Some(mob.mount_metadata())
    }
    /// Record the latest authenticated position for an owner UUID so tamed
    /// wolves can follow and defend without the AI receiving player names.
    pub fn note_owner(&mut self, owner_uuid: &str, position: PlayerPosition) {
        if position.is_valid() {
            self.owners.insert(owner_uuid.to_owned(), position);
        }
    }
    pub fn can_tame(&self, id: i32) -> bool {
        self.entities.get(&id).is_some_and(|mob| {
            matches!(mob.kind, Kind::Wolf | Kind::Ocelot)
                && !mob.tamed
                && !mob.baby
                && mob.health > 0
        })
    }
    /// Java 1.7.10 taming is species-specific: a bone tames a wolf, fish
    /// tames an ocelot. Reject the wrong item so an ocelot cannot be bound by
    /// a bone (and vice versa) before the session debits the held stack.
    pub fn can_tame_with(&self, id: i32, held: i16) -> bool {
        self.entities.get(&id).is_some_and(|mob| {
            self.can_tame(id)
                && match mob.kind {
                    Kind::Wolf => held == 352,
                    Kind::Ocelot => matches!(held, 349 | 350),
                    _ => false,
                }
        })
    }
    /// Java 1.7.10 taming: bind the wolf/ocelot to the player's UUID, restore
    /// full species HP and sync the species metadata. The session layer
    /// debits the (already kind-validated) held item separately.
    pub fn tame(&mut self, id: i32, owner_uuid: &str) -> Option<Vec<Event>> {
        let bytes = owner_uuid.as_bytes();
        if bytes.len() != 36 || !owner_uuid.is_ascii() || !self.can_tame(id) {
            return None;
        }
        let mob = self.entities.get_mut(&id)?;
        let full = mob.kind.health();
        mob.tamed = true;
        mob.owner.copy_from_slice(bytes);
        mob.owner_bound = true;
        mob.health = full; // 1.7.10 setTamed restores full species HP.
        let snapshot = *mob;
        let mut events = vec![snapshot.status(7)]; // taming hearts
        events.push(snapshot.pet_state_update());
        events.push(snapshot.health_metadata());
        Some(events)
    }
    /// Owner-only right-click: toggle the sitting flag and sync the species
    /// byte 16 to every tracker. Non-owners (and untamed pets) do nothing.
    pub fn pet_sit_toggle(&mut self, id: i32, owner_uuid: &str) -> Option<Event> {
        let mob = self.entities.get_mut(&id)?;
        if !matches!(mob.kind, Kind::Wolf | Kind::Ocelot)
            || !mob.tamed
            || mob.owner_uuid() != Some(owner_uuid)
        {
            return None;
        }
        mob.sitting = !mob.sitting;
        mob.waypoint = None;
        mob.attack_target = None;
        Some(mob.pet_state_update())
    }
    /// The owner's melee swing commands every one of their wolves to attack
    /// the same victim (1.7.10 wolves join their owner's fight).
    pub fn order_wolves(&mut self, owner_uuid: &str, victim_id: i32) {
        if owner_uuid.is_empty() || !self.entities.contains_key(&victim_id) {
            return;
        }
        for mob in self.entities.values_mut() {
            if mob.kind == Kind::Wolf
                && mob.tamed
                && !mob.sitting
                && mob.owner_uuid() == Some(owner_uuid)
            {
                mob.attack_target = Some(victim_id);
            }
        }
    }
    pub fn use_mount(&mut self, id: i32, rider: i32, player: PlayerPosition) -> Option<Vec<Event>> {
        if self.entities.values().any(|mob| mob.rider == Some(rider)) {
            return None;
        }
        let mob = self.entities.get_mut(&id)?;
        if !matches!(mob.kind, Kind::Pig | Kind::Horse)
            || mob.baby
            || mob.rider.is_some()
            || !mob.nearby(player, 4.0)
        {
            return None;
        }
        let mut result = Vec::new();
        if mob.kind == Kind::Horse && !mob.tamed {
            mob.tame_progress = mob.tame_progress.saturating_add(1);
            if mob.tame_progress >= 3 {
                mob.tamed = true;
                result.push(mob.mount_metadata());
                result.push(mob.status(7)); // taming hearts
            }
        } else if !mob.saddled {
            return None;
        }
        mob.rider = Some(rider);
        result.push(crate::vehicles::attachment(rider, id));
        Some(result)
    }
    pub fn rider_position(&self, rider: i32) -> Option<PlayerPosition> {
        self.entities
            .values()
            .find(|mob| mob.rider == Some(rider))
            .map(|mob| PlayerPosition {
                y: (mob.position.y + 0.8).min(255.8),
                ..mob.position
            })
    }
    /// The Mob entity this rider currently sits on, for the Hub's tracked
    /// mount cache (view-entry Attach replays read that cache).
    pub fn mount_of(&self, rider: i32) -> Option<i32> {
        self.entities
            .values()
            .find(|mob| mob.rider == Some(rider))
            .map(|mob| mob.id)
    }
    pub fn is_riding(&self, rider: i32) -> bool {
        self.rider_position(rider).is_some()
    }
    pub fn dismount(&mut self, rider: i32) -> Option<Event> {
        let mob = self
            .entities
            .values_mut()
            .find(|mob| mob.rider == Some(rider))?;
        mob.rider = None;
        Some(crate::vehicles::attachment(rider, -1))
    }
    /// A jockey's vehicle died: every passenger detaches at the vehicle's
    /// last position, so the skeleton drops onto the spider's block and
    /// walks (and keeps attacking) on its own. The reverse needs nothing
    /// here -- the runtime link lives on the passenger, dies with it, and
    /// 1.7.10 clients release a rider once its vehicle entity is destroyed.
    /// Called after each `entities.remove` of a Mob, mirroring the
    /// `dismount` detach broadcast.
    fn detach_riders(&mut self, vehicle: i32, at: PlayerPosition, events: &mut Vec<Event>) {
        for mob in self.entities.values_mut() {
            if mob.mount == Some(vehicle) {
                mob.mount = None;
                mob.knockback = [0.0; 3];
                mob.position = at;
                events.push(crate::vehicles::attachment(mob.id, -1));
                events.push(multiplayer::teleport(mob.id, &at, 0.0, 0.0));
            }
        }
    }
    pub fn steer_rider(
        &mut self,
        rider: i32,
        world: &World,
        forward: f32,
        yaw: f32,
        holding_carrot: bool,
        now: u64,
    ) -> Vec<Event> {
        if !forward.is_finite() || !yaw.is_finite() {
            return Vec::new();
        }
        let Some(mob) = self
            .entities
            .values_mut()
            .find(|mob| mob.rider == Some(rider))
        else {
            return Vec::new();
        };
        if now <= mob.last_ride_tick {
            return Vec::new();
        }
        mob.last_ride_tick = now;
        if !mob.saddled || (mob.kind == Kind::Pig && !holding_carrot) {
            return Vec::new();
        }
        let radians = (yaw as f64).to_radians();
        let speed = if mob.kind == Kind::Horse { 0.22 } else { 0.11 };
        let step = f64::from(forward.clamp(-1.0, 1.0)) * speed;
        let next = PlayerPosition {
            x: mob.position.x - radians.sin() * step,
            z: mob.position.z + radians.cos() * step,
            ..mob.position
        };
        if next.is_valid()
            && physics::valid_movement(world, &mob.position, &next)
            && physics::supported(world, &next)
        {
            mob.position = next;
            return vec![multiplayer::teleport(mob.id, &next, yaw, 0.0)];
        }
        Vec::new()
    }
    /// Leash packet 0x1B is server-owned; a fence tie remains in the saved Mob.
    pub fn can_leash(&self, id: i32, holder: i32, player: PlayerPosition) -> bool {
        holder > 0
            && self.entities.get(&id).is_some_and(|mob| {
                mob.kind.passive()
                    && !mob.baby
                    && mob.rider.is_none()
                    && mob.leash_holder.is_none()
                    && mob.fence_anchor.is_none()
                    && mob.nearby(player, 5.0)
            })
    }
    pub fn leash(&mut self, id: i32, holder: i32, player: PlayerPosition) -> Option<Event> {
        if !self.can_leash(id, holder, player) {
            return None;
        }
        self.entities.get_mut(&id)?.leash_holder = Some(holder);
        Some(Self::leash_packet(id, holder))
    }
    fn leash_packet(id: i32, holder: i32) -> Event {
        let mut body = Vec::with_capacity(9);
        body.extend_from_slice(&id.to_be_bytes());
        body.extend_from_slice(&holder.to_be_bytes());
        body.push(1);
        Event { id: 0x1b, body }
    }
    fn knot_id(mob_id: i32) -> i32 {
        2_000_000 + mob_id
    }
    fn knot_spawn(mob_id: i32, anchor: [i32; 3]) -> Event {
        let mut body = Vec::new();
        write_varint(Self::knot_id(mob_id) as u32, &mut body);
        body.push(77);
        for value in anchor {
            let fixed = ((f64::from(value) + 0.5) * 32.0) as i32;
            body.extend_from_slice(&fixed.to_be_bytes());
        }
        body.extend_from_slice(&[0, 0]);
        body.extend_from_slice(&0i32.to_be_bytes());
        Event { id: 0x0e, body }
    }
    pub fn tie_fence(&mut self, holder: i32, anchor: [i32; 3]) -> Vec<Event> {
        let mut events = Vec::new();
        for mob in self.entities.values_mut() {
            let dx = mob.position.x - f64::from(anchor[0]);
            let dz = mob.position.z - f64::from(anchor[2]);
            if mob.leash_holder == Some(holder) && dx.hypot(dz) <= 8.0 && events.len() < 32 {
                mob.leash_holder = None;
                mob.fence_anchor = Some(anchor);
                events.push(Self::knot_spawn(mob.id, anchor));
                events.push(Self::leash_packet(mob.id, Self::knot_id(mob.id)));
            }
        }
        events
    }
    pub fn untie_fence(&mut self, anchor: [i32; 3]) -> Vec<Event> {
        let mut result = Vec::new();
        for mob in self.entities.values_mut() {
            if mob.fence_anchor == Some(anchor) {
                mob.fence_anchor = None;
                result.push(Self::leash_packet(mob.id, -1));
                result.push(multiplayer::destroy(Self::knot_id(mob.id)));
            }
        }
        result
    }
    pub fn release_player(&mut self, holder: i32) -> Vec<Event> {
        let mut result = Vec::new();
        if let Some(detach) = self.dismount(holder) {
            result.push(detach);
        }
        for mob in self.entities.values_mut() {
            if mob.leash_holder == Some(holder) {
                mob.leash_holder = None;
                result.push(Self::leash_packet(mob.id, -1));
            }
        }
        result
    }
    pub fn tether_snapshots(&self) -> Vec<Event> {
        let mut result = Vec::new();
        for mob in self.entities.values() {
            if let Some(anchor) = mob.fence_anchor {
                result.push(Self::knot_spawn(mob.id, anchor));
                result.push(Self::leash_packet(mob.id, Self::knot_id(mob.id)));
            } else if let Some(holder) = mob.leash_holder {
                result.push(Self::leash_packet(mob.id, holder));
            }
            if let Some(rider) = mob.rider {
                result.push(crate::vehicles::attachment(rider, mob.id));
            }
            if let Some(mount) = mob.mount {
                // Re-track viewers must render a live jockey too: the
                // passenger-side link replays the same 0x1B attach.
                result.push(crate::vehicles::attachment(mob.id, mount));
            }
        }
        result
    }
    /// Follow a verified player entity or a persisted fence anchor once per tick.
    pub fn advance_leashes(
        &mut self,
        world: &World,
        now: u64,
        players: &[(i32, PlayerPosition)],
    ) -> Vec<Event> {
        if now <= self.last_leash_tick {
            return Vec::new();
        }
        self.last_leash_tick = now;
        let mut events = Vec::new();
        for mob in self.entities.values_mut() {
            let destination = if let Some(anchor) = mob.fence_anchor {
                Some(PlayerPosition {
                    x: f64::from(anchor[0]) + 0.5,
                    y: f64::from(anchor[1]),
                    z: f64::from(anchor[2]) + 0.5,
                })
            } else {
                mob.leash_holder.and_then(|id| {
                    players
                        .iter()
                        .find(|(owner, _)| *owner == id)
                        .map(|(_, p)| *p)
                })
            };
            let Some(target) = destination else { continue };
            let dx = target.x - mob.position.x;
            let dz = target.z - mob.position.z;
            let gap = dx.hypot(dz);
            if gap > 10.0 {
                mob.leash_holder = None;
                if mob.fence_anchor.take().is_some() {
                    events.push(multiplayer::destroy(Self::knot_id(mob.id)));
                }
                events.push(Self::leash_packet(mob.id, -1));
                continue;
            }
            if gap > 2.5 && gap.is_finite() && now.is_multiple_of(2) {
                let step = 0.18;
                let next = PlayerPosition {
                    x: mob.position.x + dx / gap * step,
                    z: mob.position.z + dz / gap * step,
                    ..mob.position
                };
                if next.is_valid()
                    && physics::valid_movement(world, &mob.position, &next)
                    && physics::supported(world, &next)
                {
                    mob.position = next;
                    events.push(multiplayer::teleport(mob.id, &next, 0.0, 0.0));
                }
            }
        }
        events
    }
    /// Animal breeding consumes feed only if a nearby same-kind partner exists.
    /// Each parent must be fed independently within a 600-tick love window.
    /// A single feeding produces hearts, NOT a calf; after breeding, both
    /// parents have the vanilla 6,000-tick cooldown. The caller debits only
    /// successful feed operations and broadcasts all authoritative events.
    pub fn feed(
        &mut self,
        id: i32,
        player: PlayerPosition,
        held: Option<Stack>,
        tick: u64,
    ) -> Option<Vec<Event>> {
        let first = *self.entities.get(&id)?;
        let food = held?.id;
        if first.kind == Kind::Wolf
            && first.tamed
            && !first.baby
            && first.health < 20
            && first.kind.breeding_food(food)
            && first.nearby(player, 3.0)
        {
            // 1.7.10 EntityWolf: a wounded tamed wolf eats the owner's meat
            // for +4 HP instead of entering love mode.
            let mob = self.entities.get_mut(&id)?;
            mob.health = (mob.health + 4).min(20);
            let snapshot = *mob;
            return Some(vec![snapshot.status(10), snapshot.health_metadata()]);
        }
        if !first.nearby(player, 3.0)
            || self.entities.len() >= MAX_LOADED_MOBS
            || self.next_id >= 1_000_000
            || !first.kind.passive()
            || first.baby
            || !first.kind.breeding_food(food)
            || (first.kind == Kind::Horse && !first.tamed)
            // 1.7.10: a mule is sterile; it never enters love mode.
            || (first.kind == Kind::Horse && first.variant == HORSE_VARIANT_MULE)
            || (first.kind == Kind::Wolf && !first.tamed)
            || (first.breed_tick != 0 && tick.saturating_sub(first.breed_tick) < 6000)
            || tick < first.love_until
        {
            return None;
        }

        // Vanilla love lasts 600 ticks, even when no mate is present.
        self.entities.get_mut(&id)?.love_until = tick.saturating_add(600);
        let mut events = vec![first.status(18)];
        let mate_id = self
            .entities
            .values()
            .find(|mate| {
                mate.id != id
                    && mate.kind == first.kind
                    && (mate.kind != Kind::Horse || mate.tamed)
                    && (mate.kind != Kind::Horse || mate.variant != HORSE_VARIANT_MULE)
                    && !mate.baby
                    && mate.love_until > tick
                    && (mate.breed_tick == 0 || tick.saturating_sub(mate.breed_tick) >= 6000)
                    && distance_3d(mate.position, first.position) < 7.0
            })
            .map(|mate| mate.id);
        if let Some(mate_id) = mate_id {
            for parent_id in [id, mate_id] {
                if let Some(parent) = self.entities.get_mut(&parent_id) {
                    parent.love_until = 0;
                    parent.breed_tick = tick;
                }
            }
            // 1.7.10 horse breeding: same-variant parents reproduce their own
            // type; a horse paired with a donkey always foals a mule. The
            // spawn event is rebuilt so trackers see the inherited variant.
            let mate_variant = self
                .entities
                .get(&mate_id)
                .map_or(first.variant, |mate| mate.variant);
            let child_variant = if first.kind == Kind::Horse && first.variant != mate_variant {
                HORSE_VARIANT_MULE
            } else {
                first.variant
            };
            let mut child_event = self.insert(first.kind, first.position, true);
            if first.kind == Kind::Horse && child_variant != HORSE_VARIANT_HORSE {
                let child = self.next_id - 1;
                if let Some(foal) = self.entities.get_mut(&child) {
                    foal.variant = child_variant;
                    child_event = foal.spawn();
                }
            }
            events.push(child_event);
        }
        Some(events)
    }
    /// Charging and ammunition are managed by the player session before this call.
    pub fn fire_arrow(
        &mut self,
        shooter: Option<i32>,
        at: PlayerPosition,
        yaw: f32,
        pitch: f32,
        speed: f64,
        damage: u8,
    ) -> Option<Event> {
        if self.arrows.len() >= ARROW_CAP
            || self.next_id >= 1_000_000
            || !at.is_valid()
            || !yaw.is_finite()
            || !pitch.is_finite()
        {
            return None;
        }
        let y = (yaw as f64).to_radians();
        let p = (pitch as f64).to_radians();
        let vx = -y.sin() * p.cos() * speed;
        let vz = y.cos() * p.cos() * speed;
        let vy = -p.sin() * speed;
        let id = self.next_id;
        self.next_id += 1;
        let shooter_kind = shooter.and_then(|id| self.entities.get(&id).map(|mob| mob.kind));
        let hostile = shooter_kind.is_some();
        let arrow = Arrow {
            id,
            hostile,
            shooter_kind,
            position: PlayerPosition {
                y: at.y + 1.3,
                ..at
            },
            velocity: [vx, vy, vz],
            shooter,
            kind: ProjectileKind::Arrow,
            age: 0,
            damage,
            reflected: false,
        };
        let event = arrow.spawn();
        self.arrows.insert(id, arrow);
        Some(event)
    }
    fn fire_special(
        &mut self,
        shooter: i32,
        at: PlayerPosition,
        yaw: f32,
        pitch: f32,
        kind: ProjectileKind,
    ) -> Option<Event> {
        let (speed, damage) = match kind {
            ProjectileKind::WitchPotion => (0.75, 2),
            ProjectileKind::GhastFireball => (0.7, 6),
            ProjectileKind::BlazeFireball => (0.9, 5),
            ProjectileKind::WitherSkull => (0.85, 7),
            ProjectileKind::Arrow => return None,
        };
        self.fire_arrow(Some(shooter), at, yaw, pitch, speed, damage)?;
        let id = self.next_id - 1;
        let projectile = self.arrows.get_mut(&id)?;
        projectile.kind = kind;
        Some(projectile.spawn())
    }
    /// 1.7.10 `EntityFireball.attackEntityFrom`: a melee hit reverses a
    /// Ghast's fireball along the attacker's look vector. Only the large
    /// Ghast fireball deflects — Blaze fireballs and Wither skulls
    /// hard-code a rejection — and the swing must land within the six
    /// blocks NetHandlerPlayServer allows (eye height included). The
    /// deflected shot keeps its shooter attribution but gains the
    /// `reflected` flag, which replaces vanilla's shooter swap: the mob
    /// collision filter stops honouring the exclusion, so the return trip
    /// can hit the Ghast. The age reset grants a full flight window;
    /// vanilla fireballs never age out, the repo model caps projectiles
    /// at 100 ticks.
    pub fn reflect_fireball(
        &mut self,
        id: i32,
        yaw: f32,
        pitch: f32,
        from: &PlayerPosition,
    ) -> bool {
        if !yaw.is_finite() || !pitch.is_finite() {
            return false;
        }
        let Some(arrow) = self.arrows.get(&id) else {
            return false;
        };
        if arrow.kind != ProjectileKind::GhastFireball {
            return false;
        }
        let dx = arrow.position.x - from.x;
        let dy = arrow.position.y - (from.y + 1.62);
        let dz = arrow.position.z - from.z;
        if dx * dx + dy * dy + dz * dz > 36.0 {
            return false;
        }
        let yaw = (yaw as f64).to_radians();
        let pitch = (pitch as f64).to_radians();
        let direction = [
            -yaw.sin() * pitch.cos(),
            -pitch.sin(),
            yaw.cos() * pitch.cos(),
        ];
        Self::deflect(&mut self.arrows, id, &direction)
    }
    /// Flip one Ghast fireball onto the attacker's direction. Vanilla sets
    /// the fireball motion to the look vector — a unit vector — and the
    /// repo projectile model stores a plain per-tick velocity, so the unit
    /// direction transfers directly.
    fn deflect(arrows: &mut BTreeMap<i32, Arrow>, id: i32, direction: &[f64; 3]) -> bool {
        let Some(arrow) = arrows.get_mut(&id) else {
            return false;
        };
        if arrow.kind != ProjectileKind::GhastFireball || !direction.iter().all(|v| v.is_finite()) {
            return false;
        }
        arrow.velocity = *direction;
        arrow.age = 0;
        arrow.reflected = true;
        true
    }
    /// Spawn attempts use dimension, biome, true 3D player distance, support,
    /// and the world's propagated sky and block light. Runtime safety limits
    /// are separate from the vanilla per-eligible-chunk cap calculation.
    fn spawn_natural(
        &mut self,
        now: u64,
        world: &World,
        lighting: &mut LightSampler<'_>,
        players: &[PlayerPosition],
        events: &mut Vec<Event>,
    ) {
        if !self.enabled
            || self.natural_spawning_paused
            || players.is_empty()
            || self.entities.len() >= MAX_LOADED_MOBS
            || !now.is_multiple_of(20)
        {
            return;
        }
        // Mob-cap accounting includes finite player heights outside build
        // limits, but these snapshots must not anchor a spawn attempt. Only
        // in-world players may consume one of the four bounded origin rolls.
        let valid_players: Vec<_> = players
            .iter()
            .copied()
            .filter(PlayerPosition::is_valid)
            .collect();
        if valid_players.is_empty() {
            return;
        }
        let passive = self
            .entities
            .values()
            .filter(|mob| mob.kind.counts_toward_natural_cap(true))
            .count();
        let hostile = self
            .entities
            .values()
            .filter(|m| m.kind.counts_toward_natural_cap(false))
            .count();
        let hostile_cap = natural_spawn_capacity(players, VANILLA_HOSTILE_CAP);
        let passive_cap = natural_spawn_capacity(players, VANILLA_PASSIVE_CAP);
        let dimension = world.dimension();
        let daytime = self.daylight_at(now);
        for index in 0..4u64 {
            let seed = hash(
                now ^ index.wrapping_mul(0x9e3779b97f4a7c15) ^ world.natural_seed().unwrap_or(0),
            );
            let player = valid_players[(seed as usize) % valid_players.len()];
            let (offset_x, offset_z) = natural_spawn_horizontal_offset(seed);
            // A world-border coordinate plus a bounded spawn offset can
            // exceed i32. Never wrap or clamp it into a different chunk.
            let Some(x) = natural_spawn_offset_block(player.x, offset_x) else {
                continue;
            };
            let Some(z) = natural_spawn_offset_block(player.z, offset_z) else {
                continue;
            };
            // Overworld has a heightmap; Nether and End have ceilings/islands
            // instead, so seek a bounded standable cavern floor.
            let height = world.surface_height_at(x, z);
            let mut y = if let Some(height) = height {
                height + 1
            } else {
                let start = 24 + ((seed >> 16) % 88) as i32;
                let mut found = None;
                for offset in 0..88 {
                    let probe = 24 + (start - 24 + offset) % 88;
                    if world.get(x, probe - 1, z) >> 4 != 0
                        && world.get(x, probe, z) == 0
                        && world.get(x, probe + 1, z) == 0
                    {
                        found = Some(probe);
                        break;
                    }
                }
                let Some(ground) = found else { continue };
                ground
            };
            // Underground probes seek a two-block-tall air pocket above solid
            // ground. Never create arbitrary mobs inside rock or liquids.
            if dimension == crate::dimensions::Dimension::Overworld
                && seed & 3 == 0
                && height.is_some_and(|h| h > 18)
            {
                let height = height.unwrap();
                let mut probe = 12 + ((seed >> 17) % (height - 13) as u64) as i32;
                for _ in 0..20 {
                    if world.get(x, probe - 1, z) != 0
                        && world.get(x, probe, z) == 0
                        && world.get(x, probe + 1, z) == 0
                    {
                        y = probe;
                        break;
                    }
                    probe = if probe + 1 < height { probe + 1 } else { 12 };
                }
            }
            let position = PlayerPosition {
                x: x as f64 + 0.5,
                y: y as f64,
                z: z as f64 + 0.5,
            };
            // Species has not been chosen yet: demanding ground support here
            // silently excludes every otherwise valid flying Ghast. Validate
            // the selected species' body below for each attempted pack member.
            if !natural_spawn_origin_ok(world, position, &valid_players) {
                continue;
            }
            let biome = world.biome_at(x, z);
            // Mushroom islands have no ordinary animal/monster spawn entries
            // in Java 1.7.10. Mooshrooms need their own species implementation.
            if dimension == crate::dimensions::Dimension::Overworld
                && !overworld_biome_allows_natural_spawn(biome)
            {
                continue;
            }
            let overworld = dimension == crate::dimensions::Dimension::Overworld;
            let (block, sky) = lighting.light_at(x, y, z);
            let is_passive = overworld
                && now.is_multiple_of(400)
                && natural_spawn_passive_roll(seed)
                && natural_passive_habitat_ok(world.get(x, y - 1, z) >> 4, block, sky, daytime);
            // Select the species before applying light rules: slime-chunk
            // cave spawns are legal even at light level 15.
            let (kind, swamp_bonus) = if is_passive {
                if passive >= passive_cap || !overworld_biome_allows_passive_spawn(biome) {
                    continue;
                }
                (
                    overworld_passive_kind(biome, hash(seed ^ 0x31acb4105ff327ab)),
                    false,
                )
            } else {
                if self.difficulty == Some(0) || hostile >= hostile_cap {
                    continue;
                }
                match dimension {
                    crate::dimensions::Dimension::Overworld => {
                        overworld_monster_entry(biome, hash(seed ^ 0xd1a7c4b500137e6d))
                    }
                    crate::dimensions::Dimension::Nether => {
                        // Blaze spawning is limited to the existing fortress substrate.
                        let fortress = world.get(x, y - 1, z) >> 4 == 112;
                        let kind = if fortress && seed.is_multiple_of(4) {
                            Kind::Blaze
                        } else if (seed >> 24).is_multiple_of(12) {
                            Kind::Ghast
                        } else if (seed >> 24).is_multiple_of(8) {
                            Kind::MagmaCube
                        } else {
                            Kind::ZombiePigman
                        };
                        (kind, false)
                    }
                    crate::dimensions::Dimension::End => (Kind::Enderman, false),
                }
            };
            let size = if kind.splitting() {
                match (seed >> 33) % 3 {
                    0 => 1,
                    1 => 2,
                    _ => 4,
                }
            } else {
                1
            };
            let spawn_position = if kind == Kind::Ghast {
                PlayerPosition {
                    y: position.y + 4.0,
                    ..position
                }
            } else {
                position
            };
            if kind == Kind::Ghast
                && (!spawn_position.is_valid() || !ghast_has_clearance(world, spawn_position))
            {
                continue;
            }
            // Once a species is selected, attempt a bounded same-species
            // pack. Recheck every proposed position: one safe center does not
            // make nearby blocks/biomes/light levels safe. This preserves the
            // older server's CPU and snapshot guards (at most six per cycle).
            let mobs_before_attempt = self.entities.len();
            let pack_attempts = natural_pack_attempts_for_entry(kind, seed, swamp_bonus);
            for member in 0..pack_attempts {
                if self.entities.len() >= MAX_LOADED_MOBS || self.next_id >= 1_000_000 {
                    break;
                }
                let candidate = if member == 0 {
                    spawn_position
                } else {
                    let h = hash(seed ^ (member as u64).wrapping_mul(0x517cc1b727220a95));
                    let dx = (h % 6) as i32 - ((h >> 8) % 6) as i32;
                    let dz = ((h >> 16) % 6) as i32 - ((h >> 24) % 6) as i32;
                    let Some(nx) = x.checked_add(dx) else {
                        continue;
                    };
                    let Some(nz) = z.checked_add(dz) else {
                        continue;
                    };
                    let ny = if overworld && height.is_some_and(|surface| y > surface) {
                        world
                            .surface_height_at(nx, nz)
                            .map_or(y, |surface| surface + 1)
                    } else {
                        y
                    };
                    PlayerPosition {
                        x: f64::from(nx) + 0.5,
                        y: f64::from(ny) + if kind == Kind::Ghast { 4.0 } else { 0.0 },
                        z: f64::from(nz) + 0.5,
                    }
                };
                if !candidate.is_valid()
                    || !natural_spawn_location_ok(world, candidate, &valid_players)
                    || !natural_spawn_body_ok(world, kind, candidate, size)
                    || !natural_spawn_entity_clearance(&self.entities, kind, candidate, size)
                {
                    continue;
                }
                let (cx, cy, cz) = (
                    candidate.x.floor() as i32,
                    candidate.y.floor() as i32,
                    candidate.z.floor() as i32,
                );
                // Every pack member rechecks its own biome and ground,
                // including species-specific entries at biome boundaries.
                if !natural_pack_member_biome_ok(world, kind, (cx, cy, cz), is_passive) {
                    continue;
                }
                let candidate_light = if overworld {
                    let light = if (cx, cy, cz) == (x, y, z) {
                        (block, sky)
                    } else {
                        lighting.light_at(cx, cy, cz)
                    };
                    if !natural_spawn_species_light_ok(
                        kind,
                        world.natural_seed().unwrap_or(0),
                        (cx, cy, cz),
                        light,
                        daytime,
                        is_passive,
                    ) {
                        continue;
                    }
                    Some(light)
                } else {
                    None
                };
                if kind == Kind::Blaze && world.get(cx, cy - 1, cz) >> 4 != 112 {
                    continue;
                }
                if kind == Kind::Enderman && world.get(cx, cy + 2, cz) >> 4 != 0 {
                    continue;
                }
                if kind == Kind::Slime
                    && !slime_cave_spawn_ok(
                        world.natural_seed().unwrap_or(0),
                        cx,
                        cy,
                        cz,
                        hash(seed ^ (member as u64).wrapping_mul(0x8cb9_2baa) ^ 0x69b7_c2d3),
                    )
                    && !swamp_slime_spawn_ok(
                        world.biome_at(cx, cz),
                        cy,
                        now,
                        hash(seed ^ (member as u64).wrapping_mul(0x65d2_1b0c_91fa_3e47)),
                        candidate_light.unwrap_or_else(|| lighting.light_at(cx, cy, cz)),
                    )
                {
                    continue;
                }
                let current_category = self
                    .entities
                    .values()
                    .filter(|mob| mob.kind.counts_toward_natural_cap(is_passive))
                    .count();
                if current_category >= if is_passive { passive_cap } else { hostile_cap } {
                    break;
                }
                let roll = hash(seed ^ (member as u64).wrapping_mul(0x9e3779b97f4a7c15));
                let baby = kind == Kind::Zombie && (roll >> 21).is_multiple_of(20);
                if kind == Kind::Zombie && (roll >> 26).is_multiple_of(20) {
                    events.push(self.insert_zombie_villager(candidate, baby, 0));
                } else if kind == Kind::Spider
                    && spider_jockey_roll(roll)
                    // Java 1.7.10: the spider spawn pass gets one
                    // independent 1% chance to add a skeleton rider. If the
                    // caps only leave room for one entity, or the bodies do
                    // not fit this pocket, the spider spawns alone instead.
                    // Cave spiders never take a rider in this version.
                    && self.entities.len() + 2 <= MAX_LOADED_MOBS
                    && self.next_id + 1 < 1_000_000
                    && current_category + 2 <= hostile_cap
                    && natural_spawn_body_ok(world, Kind::Spider, candidate, 1)
                    && natural_spawn_entity_clearance(&self.entities, Kind::Spider, candidate, 1)
                    && natural_spawn_body_ok(world, Kind::Skeleton, candidate, 1)
                    && natural_spawn_entity_clearance(
                        &self.entities,
                        Kind::Skeleton,
                        candidate,
                        1,
                    )
                {
                    events.extend(self.spawn_spider_jockey(candidate));
                } else {
                    events.push(self.insert_sized(kind, candidate, baby, size));
                }
            }
            // A rejected pack must not consume the whole spawn cycle: try
            // the remaining bounded origins when no member was inserted.
            if self.entities.len() > mobs_before_attempt {
                break; // Bound per-cycle packets and CPU after a successful pack.
            }
        }
    }
    /// Minecraft 1.7.10-style dungeon spawner activation. Check at most once
    /// per second: the block must still exist, a player must be nearby, no
    /// more than six matching mobs may inhabit the local spawner area and no
    /// more than the global entity cap may exist. A failed attempt still
    /// advances the persisted cooldown; time is the restored server tick.
    fn spawn_from_spawners(
        &mut self,
        now: u64,
        world: &World,
        players: &[PlayerPosition],
        events: &mut Vec<Event>,
    ) {
        if !self.enabled || self.difficulty == Some(0) || !now.is_multiple_of(20) {
            return;
        }
        for (x, y, z) in world.nearby_spawners(players) {
            if self.entities.len() >= MAX_LOADED_MOBS || self.next_id >= 1_000_000 {
                break;
            }
            let key = format!("{x},{y},{z}");
            if self
                .spawner_next_tick
                .get(&key)
                .is_some_and(|tick| *tick > now)
            {
                continue;
            }
            // Keep this persisted table bounded even when players explore
            // more than 512 distinct dungeons. Evict an old cooldown rather
            // than permanently disabling every newly discovered spawner.
            if self.spawner_next_tick.len() >= 512 && !self.spawner_next_tick.contains_key(&key) {
                if let Some(oldest) = self
                    .spawner_next_tick
                    .iter()
                    .min_by_key(|(_, tick)| *tick)
                    .map(|(key, _)| key.clone())
                {
                    self.spawner_next_tick.remove(&oldest);
                }
            }
            let salt = (x as i64 as u64).wrapping_mul(0x9e3779b185ebca87)
                ^ (y as i64 as u64).wrapping_mul(0xc2b2ae3d27d4eb4f)
                ^ (z as i64 as u64).wrapping_mul(0x165667b19e3779f9);
            // An imported vanilla spawner overrides species, activation range,
            // crowd cap, placement box and cooldown window. A spawner without
            // an override follows the byte-identical derived default path.
            let spec = self.spawner_specs.get(&key).cloned();
            if let Some(spec) = &spec {
                let range = f64::from(spec.required_player_range);
                let center_x = f64::from(x) + 0.5;
                let center_z = f64::from(z) + 0.5;
                let near = players.iter().any(|player| {
                    player.is_valid()
                        && (player.x - center_x).powi(2)
                            + (player.y - f64::from(y)).powi(2)
                            + (player.z - center_z).powi(2)
                            <= range * range
                });
                if !near {
                    continue;
                }
            }
            // Use the same stable entity ID as offline Anvil TileEntity NBT.
            let kind = match spec.as_ref().map_or_else(
                || dungeon_spawner_entity_id(x, y, z),
                |s| s.entity_id.as_str(),
            ) {
                "Zombie" => Kind::Zombie,
                "Skeleton" => Kind::Skeleton,
                "CaveSpider" => Kind::CaveSpider,
                _ => Kind::Spider,
            };
            let nearby_mobs = self
                .entities
                .values()
                .filter(|mob| {
                    mob.kind == kind
                        && (mob.position.x - (f64::from(x) + 0.5)).abs() <= 8.0
                        && (mob.position.y - f64::from(y)).abs() <= 4.0
                        && (mob.position.z - (f64::from(z) + 0.5)).abs() <= 8.0
                })
                .count();
            let crowd_cap = spec
                .as_ref()
                .map_or(6, |spec| usize::from(spec.max_nearby_entities));
            if nearby_mobs < crowd_cap {
                let range = i64::from(
                    spec.as_ref()
                        .map_or(4, |spec| spec.spawn_range.clamp(1, 16)),
                );
                let width = range * 2 + 1;
                let attempts = i64::from(
                    spec.as_ref()
                        .map_or(4, |spec| spec.spawn_count.clamp(1, 16)),
                );
                let mut spawned = 0usize;
                for attempt in 0..attempts {
                    if nearby_mobs + spawned >= crowd_cap {
                        break;
                    }
                    let roll = hash(salt ^ now ^ (attempt as u64).wrapping_mul(0x94d049bb133111eb));
                    let sx = x + (roll % width as u64) as i32 - range as i32;
                    let sz = z + ((roll >> 8) % width as u64) as i32 - range as i32;
                    let sy = y + ((roll >> 16) % 3) as i32 - 1;
                    let position = PlayerPosition {
                        x: f64::from(sx) + 0.5,
                        y: f64::from(sy),
                        z: f64::from(sz) + 0.5,
                    };
                    if !position.is_valid()
                        || !matches!(
                            world.get(sx, sy - 1, sz) >> 4,
                            1..=5 | 7 | 12 | 13 | 24 | 48 | 49 | 87 | 88 | 89 | 112 | 121
                        )
                        || world.get(sx, sy, sz) != 0
                        || world.get(sx, sy + 1, sz) != 0
                        || physics::collides(world, &position)
                    {
                        continue;
                    }
                    events.push(self.insert(kind, position, false));
                    spawned += 1;
                    if spec.is_none() {
                        break; // One new mob per spawner/second, bounded packet fan-out.
                    }
                }
            }
            let cooldown = match spec {
                Some(spec) => {
                    let span = u64::from(spec.max_spawn_delay - spec.min_spawn_delay) + 1;
                    u64::from(spec.min_spawn_delay) + hash(salt ^ now ^ 0x5a0f) % span
                }
                None => 200 + hash(salt ^ now ^ 0x5a0f) % 600,
            };
            self.spawner_next_tick
                .insert(key, now.saturating_add(cooldown));
        }
    }
    /// Natural Iron Golem village spawning: a documented deterministic
    /// approximation of Java 1.7.10 village golem creation, not an exact
    /// port of the vanilla village-registry timing.
    ///
    /// Vanilla 1.7.10 gates golem creation on its live village registry: a
    /// Village aggregates doors and villagers, enforces population minimums
    /// and a per-village cooldown, and rolls roughly 1/700 before creating
    /// at most one golem per village. This server generates fixed village
    /// footprints (`worldgen::village_center`) but keeps no villager
    /// population registry, so the approximation is: every 600
    /// simulated ticks, for each in-world player standing inside a village
    /// footprint column (which by construction places them within ~32 blocks
    /// of that footprint's centre), on non-peaceful difficulty, with at least
    /// one intact generated house door in the live world and no live Iron
    /// Golem inside the scan radius, take one deterministic
    /// 1-in-700 roll keyed on (seed, village centre, attempt window). A
    /// success inserts exactly one golem at the village ground near the
    /// centre through the ordinary `insert` path (0x0F spawn broadcast).
    ///
    /// The door gate mirrors the 1.7.10 village definition: a Village is
    /// built from its registered doors, so a footprint whose two generated
    /// house doors have all been broken or replaced is not a village and
    /// rolls nothing (`worldgen::village_live_house_doors` reads the live
    /// world including player edits; either complete door pair counts, and
    /// the open/closed state is allowed exactly like vanilla).
    ///
    /// Known deviations: no villager population requirement; the proximity
    /// scan replaces vanilla's registry slot, so a golem pushed or led beyond
    /// the scan radius can eventually be replaced; and attempts key on the
    /// 600-tick window instead of a persisted registry clock (the proximity
    /// scan keeps restarts duplicate-free). Java golems sit outside the
    /// hostile/passive natural mob caps (see `Kind::counts_toward_natural_cap`),
    /// so this pass draws no budget from them; the `MAX_LOADED_MOBS` and
    /// entity-ID guards still apply.
    fn spawn_village_golems(
        &mut self,
        now: u64,
        world: &World,
        players: &[PlayerPosition],
        events: &mut Vec<Event>,
    ) {
        if !self.enabled
            || self.natural_spawning_paused
            || self.difficulty == Some(0)
            || players.is_empty()
            || self.entities.len() >= MAX_LOADED_MOBS
            || self.next_id >= 1_000_000
            || !now.is_multiple_of(VILLAGE_GOLEM_ATTEMPT_INTERVAL)
        {
            return;
        }
        // Generated villages exist only in the IRW4 Overworld; the Nether
        // and End never contain a footprint worth defending.
        let Some((seed, crate::dimensions::Dimension::Overworld)) = world.extended_identity()
        else {
            return;
        };
        let window = now / VILLAGE_GOLEM_ATTEMPT_INTERVAL;
        for player in players {
            if self.entities.len() >= MAX_LOADED_MOBS || self.next_id >= 1_000_000 {
                break;
            }
            // Corrupt coordinates beyond the world border never anchor an
            // attempt, matching the natural pack-spawn guard.
            let (Some(x), Some(z)) = (
                natural_spawn_offset_block(player.x, 0),
                natural_spawn_offset_block(player.z, 0),
            ) else {
                continue;
            };
            // village_center takes block coordinates and returns Some only
            // for a column inside the generated footprint (|dx| <= 31,
            // |dz| <= 26): that containment *is* the bounded-radius gate.
            let Some((cx, base, cz)) = crate::worldgen::village_center(seed, x, z) else {
                continue;
            };
            // 1.7.10 villages are door-defined: a Village is built from its
            // registered doors, so a footprint whose two generated house
            // doors have all been broken or replaced is not a village and
            // gets no golem roll. Either intact pair (lower half plus its
            // upper half, any open/closed state) satisfies the gate.
            let doors_live = crate::worldgen::village_live_house_doors(seed, x, z, |bx, by, bz| {
                world.get(bx, by, bz)
            })
            .is_some_and(|doors| doors.iter().any(|door| door.is_some()));
            if !doors_live {
                continue;
            }
            let centre_x = f64::from(cx) + 0.5;
            let centre_z = f64::from(cz) + 0.5;
            if self.entities.values().any(|mob| {
                mob.kind == Kind::IronGolem
                    && (mob.position.x - centre_x).abs() <= VILLAGE_GOLEM_SCAN_RADIUS
                    && (mob.position.z - centre_z).abs() <= VILLAGE_GOLEM_SCAN_RADIUS
            }) {
                continue;
            }
            let roll = village_golem_roll(seed, cx, cz, window);
            if !roll.is_multiple_of(VILLAGE_GOLEM_CHANCE_DENOMINATOR) {
                continue;
            }
            let Some(position) = village_golem_position(cx, base, cz, roll) else {
                continue;
            };
            let (bx, by, bz) = (
                position.x.floor() as i32,
                position.y.floor() as i32,
                position.z.floor() as i32,
            );
            // Require solid ground and three clear blocks for the 2.7-block
            // body; a buried or roofed candidate simply forfeits this window.
            if !position.is_valid()
                || world.get(bx, by - 1, bz) >> 4 == 0
                || world.get(bx, by, bz) != 0
                || world.get(bx, by + 1, bz) != 0
                || world.get(bx, by + 2, bz) != 0
                || physics::collides(world, &position)
            {
                continue;
            }
            events.push(self.insert(Kind::IronGolem, position, false));
        }
    }
    /// The world GameRule controls only natural spawning, never existing mob AI.
    pub fn set_natural_spawning(&mut self, allowed: bool) {
        self.natural_spawning_paused = !allowed;
    }
    /// Tick at most four elapsed 20Hz steps; caller owns broadcast fan-out.
    /// The client-visible 1.7.10 time (0=sunrise, 6000=noon, 18000=midnight)
    /// must drive day/night AI. Server ticks alone represent uptime and need
    /// not match the visible sun, especially after /time set.
    pub fn tick_at_daytime(
        &mut self,
        now: u64,
        daytime: u64,
        world: &World,
        players: &[PlayerPosition],
    ) -> Vec<Event> {
        self.daylight_offset = Some((daytime % 24_000 + 24_000 - now % 24_000) % 24_000);
        self.tick(now, world, players)
    }

    fn daylight_at(&self, tick: u64) -> u64 {
        (tick % 24_000 + self.daylight_offset.unwrap_or(0)) % 24_000
    }

    pub fn tick(&mut self, now: u64, world: &World, players: &[PlayerPosition]) -> Vec<Event> {
        // Each connected session can poll the shared world in the same 20 Hz
        // tick. Execute world simulation only once, including natural spawns.
        // Never let an out-of-order clock sample rewind the Mob timeline.
        if now <= self.last_tick {
            return Vec::new();
        }
        let steps = now.saturating_sub(self.last_tick).min(MAX_STEPS);
        self.last_tick = now;
        let mut events = Vec::new();
        let mut lighting = world.lighting_sampler();
        // Vanilla orbs expire after five minutes (6,000 server ticks); broadcast
        // destruction so clients do not retain ghosts after the server frees them.
        self.orbs.retain(|id, orb| {
            if now.saturating_sub(orb.2) >= 6000 {
                events.push(multiplayer::destroy(*id));
                false
            } else {
                true
            }
        });
        self.pending_hits
            .retain(|(_, _, t, _)| now.saturating_sub(*t) < 30);
        if self.difficulty == Some(0) {
            self.entities.retain(|id, mob| {
                if mob.kind.peaceful_safe() {
                    true
                } else {
                    events.push(multiplayer::destroy(*id));
                    false
                }
            });
        }
        if self.enabled
            && world.dimension() == crate::dimensions::Dimension::End
            && !self.dragon_defeated
            && !players.is_empty()
            && !self
                .entities
                .values()
                .any(|mob| mob.kind == Kind::EnderDragon)
        {
            // The End has exactly one natural dragon until its defeat is saved.
            if let Some(spawn) = self.summon_boss(
                world,
                63,
                PlayerPosition {
                    x: 0.5,
                    y: 95.0,
                    z: 0.5,
                },
            ) {
                events.push(spawn);
            }
        }
        // Despawn and natural-spawn chunk selection must agree about valid
        // player coordinates. Finite X/Z outside the i32 block range are
        // corrupt snapshots, not distant players; finite Y outside build
        // height still counts as a valid reference.
        let has_valid_online_player = players
            .iter()
            .any(|&player| natural_spawn_player_chunk(player).is_some());
        for step in 0..steps {
            // A catch-up call simulates up to four distinct 20 Hz ticks.
            // Reusing `now` for every step would repeat one 1/800 despawn
            // roll rather than giving each elapsed tick its own chance.
            let simulated_tick = now - (steps - 1 - step);
            let simulated_daytime = self.daylight_at(simulated_tick);
            // A delayed poll may cross a 20-tick spawner or natural-spawn
            // boundary without landing on it. Run both against the simulated
            // tick so neither attempt is lost; persisted spawner cooldowns
            // still prevent duplicate activation on subsequent ticks.
            self.spawn_from_spawners(simulated_tick, world, players, &mut events);
            self.spawn_natural(simulated_tick, world, &mut lighting, players, &mut events);
            self.spawn_village_golems(simulated_tick, world, players, &mut events);
            let mut shots = Vec::new();
            let mut dead = Vec::new();
            let villagers: Vec<_> = self
                .entities
                .values()
                .filter(|mob| mob.kind == Kind::Villager)
                .map(|mob| mob.position)
                .collect();
            // Wolf follow/defence needs owner positions and the commanded
            // victim; copy them before the &mut entity iteration so no
            // borrow of the live map outlives the loop.
            let owners = self.owners.clone();
            let has_commanded_wolf = self
                .entities
                .values()
                .any(|mob| mob.kind == Kind::Wolf && mob.attack_target.is_some());
            let attack_snapshot: BTreeMap<i32, PlayerPosition> = if has_commanded_wolf {
                self.entities
                    .iter()
                    .map(|(id, mob)| (*id, mob.position))
                    .collect()
            } else {
                BTreeMap::new()
            };
            for mob in self.entities.values_mut() {
                // Vanilla Entity#pushOutOfBlocks safety net: when a piston
                // head sweeps into this mob's cell (or a late edit buries
                // it), every waypoint candidate below is rejected and the
                // mob would freeze inside the stone. Nudge it toward the
                // nearest free face each tick, the way vanilla's repeated
                // motion push converges. The shared player hull is
                // deliberate: navigation::advance_step and spider climbing
                // validate their candidates against physics::collides, so
                // pushing with the wider spawn hull would fight positions
                // the mover itself just accepted (a wall-clinging spider).
                // Ghasts store a center position and the dragon owns a
                // server orbit; neither has a feet-origin box to translate.
                if !matches!(mob.kind, Kind::Ghast | Kind::EnderDragon) {
                    if let Some(pushed) = physics::push_out_of_block(world, &mob.position) {
                        mob.position = pushed;
                        events.push(multiplayer::teleport(mob.id, &pushed, 0.0, 0.0));
                    }
                }
                // /summon NoAI: physics above (the block push-out) stays
                // active, but every AI decision below - walking, targeting,
                // biting, fusing, breeding, door breaking - is skipped, the
                // way vanilla gates EntityLiving's AI updates on the tag.
                if mob.no_ai {
                    continue;
                }
                if mob.baby {
                    mob.age_ticks = mob.age_ticks.saturating_add(1);
                    if mob.age_ticks >= 24000 {
                        mob.baby = false;
                        let mut body = mob.id.to_be_bytes().to_vec();
                        body.push((2 << 5) | 12);
                        body.extend_from_slice(&0i32.to_be_bytes());
                        body.push(0x7f);
                        events.push(Event { id: 0x1c, body });
                    }
                }
                // Egg laying is a timed biological action, not wandering AI.
                // Leashed or fence-anchored adult chickens must keep laying.
                if mob.kind == Kind::Chicken && !mob.baby && now >= mob.next_egg_tick {
                    mob.next_egg_tick = now + 6000 + hash(now ^ mob.id as u64) % 6000;
                    self.pending_drops.push((
                        Stack {
                            id: 344,
                            count: 1,
                            damage: 0,
                            nbt: None,
                        },
                        (
                            mob.position.x.floor() as i32,
                            mob.position.y.floor() as i32,
                            mob.position.z.floor() as i32,
                        ),
                    ));
                }
                // Restraints suppress independent wandering and ordinary despawn,
                // but must not make undead immune to daylight damage.
                // Catch-up simulates up to four distinct ticks. Checking the
                // final clock value for each step burns undead up to four
                // times on a single 20-tick boundary (or misses a boundary).
                if matches!(mob.kind, Kind::Zombie | Kind::Skeleton)
                    && sunlight(simulated_daytime)
                    && sky_exposed(world, mob.position)
                    && simulated_tick.is_multiple_of(20)
                {
                    mob.health -= 1;
                    if mob.health <= 0 {
                        if let Some(drop) = mob.death_drop() {
                            self.pending_drops.push(drop);
                        }
                        self.pending_drops.extend(mob.extra_death_drops());
                        events.push(mob.status(3));
                        dead.push(mob.id);
                        continue;
                    }
                    events.push(mob.status(2));
                    events.push(mob.health_metadata());
                }
                // Water is dangerous even to a neutral, non-aggro Enderman.
                // Handle it before the normal nearest-player/anger early exits:
                // otherwise an Enderman can remain submerged indefinitely.
                if mob.kind == Kind::Enderman && enderman_touches_water(world, mob.position) {
                    // Throttle environmental damage to once per second in
                    // the bounded 20TPS catch-up loop, and never make water
                    // count as a player kill (no combat XP).
                    if simulated_tick.is_multiple_of(20) {
                        mob.health -= 1;
                        if mob.health <= 0 {
                            if let Some(drop) = mob.death_drop() {
                                self.pending_drops.push(drop);
                            }
                            self.pending_drops.extend(mob.extra_death_drops());
                            events.push(mob.status(3));
                            dead.push(mob.id);
                            continue;
                        }
                        events.push(mob.status(2));
                        events.push(mob.health_metadata());
                    }
                    // At most eight deterministic attempts this simulated
                    // tick; all candidates pass the full 0.6x2.9 AABB guard.
                    for attempt in 0..8u64 {
                        let salt = hash(simulated_tick ^ mob.id as u64 ^ (attempt << 24) ^ 0x5eead);
                        let destination = PlayerPosition {
                            x: mob.position.x + ((salt & 15) as f64 - 7.5),
                            y: mob.position.y,
                            z: mob.position.z + (((salt >> 8) & 15) as f64 - 7.5),
                        };
                        if enderman_teleport_safe(world, destination) {
                            mob.position = destination;
                            mob.waypoint = None;
                            // Like vanilla Entity#teleportTo, arriving at the
                            // destination zeroes motion: a knockback impulse
                            // taken before the warp must never be integrated
                            // from the new coordinates.
                            mob.knockback = [0.0; 3];
                            events.push(multiplayer::teleport(mob.id, &destination, 0.0, 0.0));
                            break;
                        }
                    }
                    continue;
                }
                if mob.knockback != [0.0; 3] {
                    if mob.mount.is_some() {
                        // A hit jockey absorbs the impulse: independent
                        // passenger motion would fight the client's pin to
                        // the vehicle. The damage and flash already went out.
                        mob.knockback = [0.0; 3];
                    } else {
                        // A knockback tick interrupts the attack's continuous
                        // line of sight; a partially ignited fuse must cool down.
                        if let Some(packet) = mob.step_creeper_fuse(false) {
                            events.push(packet);
                        }
                        if let Some(position) = mob.tick_knockback(world) {
                            events.push(multiplayer::teleport(mob.id, &position, 0.0, 0.0));
                        }
                        // Do not let A* pursuit overwrite the hit impulse this tick.
                        continue;
                    }
                }
                if mob.rider.is_some() || mob.leash_holder.is_some() || mob.fence_anchor.is_some() {
                    if let Some(packet) = mob.step_creeper_fuse(false) {
                        events.push(packet);
                    }
                    continue; // Mounted or leashed animals never wander independently.
                }
                let nearest_distance = distance_to_players(mob.position, players);
                // With no online players, chunks have no active despawn
                // reference point. Infinity must not be treated as a player
                // farther than 128 blocks, or every hostile vanishes on logout.
                if mob.kind.despawnable() && has_valid_online_player && nearest_distance > 128.0 {
                    dead.push(mob.id);
                    continue;
                }
                // The 1/800 random despawn roll starts only after this mob
                // has spent 600 simulated ticks outside the 32-block zone.
                // Server uptime or the last combat hit is not the mob's age.
                // Vanilla's near-player reset is strictly < 32 blocks.
                // At exactly 32 the age advances, but the random cull is
                // strictly > 32 blocks (distance squared > 1024).
                if nearest_distance < 32.0 {
                    mob.far_from_player_ticks = 0;
                } else if mob.kind.despawnable() && has_valid_online_player {
                    mob.far_from_player_ticks = mob.far_from_player_ticks.saturating_add(1);
                    if nearest_distance > 32.0
                        && mob.far_from_player_ticks > 600
                        && hash(simulated_tick ^ mob.id as u64).is_multiple_of(800)
                    {
                        dead.push(mob.id);
                        continue;
                    }
                }
                if matches!(mob.kind, Kind::Spider | Kind::CaveSpider) {
                    let p = mob.position;
                    let (block, sky) = lighting.light_at(
                        p.x.floor() as i32,
                        p.y.floor() as i32,
                        p.z.floor() as i32,
                    );
                    // Evaluate light at each simulated tick, not the final catch-up
                    // time: sunset can fall between the bounded steps.
                    mob.bright_spider = spider_bright_light(block, sky, simulated_daytime);
                }
                if matches!(mob.kind, Kind::Wolf | Kind::Ocelot) && mob.tamed {
                    // Java 1.7.10 EntityTameablePet: a sitting pet holds
                    // position; a commanded wolf chases the owner's victim;
                    // otherwise the pet follows its owner beyond the ordinary
                    // 12-block animal scan. Owner coordinates come from
                    // authenticated session packets, never from client claims.
                    if mob.sitting {
                        continue;
                    }
                    let commanded = mob
                        .attack_target
                        .and_then(|victim| attack_snapshot.get(&victim).copied());
                    if mob.attack_target.is_some() && commanded.is_none() {
                        mob.attack_target = None; // victim vanished; stand down
                    }
                    let owner_at = mob.owner_uuid().and_then(|uuid| owners.get(uuid).copied());
                    let destination = match (commanded, owner_at) {
                        (Some(victim), _) => victim,
                        (None, Some(at)) if distance(mob.position, at) > 6.0 => at,
                        (None, Some(_)) | (None, None) => continue,
                    };
                    let reach = if commanded.is_some() { 1.9 } else { 3.0 };
                    if distance(mob.position, destination) <= reach {
                        continue;
                    }
                    if simulated_tick.is_multiple_of(20) || mob.waypoint.is_none() {
                        mob.waypoint = navigation::next_step(world, mob.position, destination, 64);
                    }
                    if mob
                        .waypoint
                        .is_some_and(|p| distance(p, mob.position) < 0.25)
                    {
                        mob.waypoint = None;
                    }
                    let waypoint = mob.waypoint.unwrap_or(PlayerPosition {
                        y: mob.position.y,
                        ..destination
                    });
                    if let Some(candidate) =
                        navigation::advance_step(world, mob.position, waypoint, 0.3)
                    {
                        let (yaw, pitch) = facing_angles(mob.position, candidate);
                        mob.position = candidate;
                        events.push(multiplayer::teleport(mob.id, &candidate, yaw, pitch));
                    }
                    continue;
                }
                let nearest = players
                    .iter()
                    .copied()
                    .filter(|p| {
                        mob.nearby(
                            *p,
                            match mob.kind {
                                Kind::Ghast => 64.0,
                                Kind::Blaze | Kind::Wither => 48.0,
                                _ if mob.kind.passive() => 12.0,
                                _ => 24.0,
                            },
                        )
                    })
                    .min_by(|a, b| {
                        distance(*a, mob.position).total_cmp(&distance(*b, mob.position))
                    });
                let village_target = if mob.kind == Kind::Villager {
                    villager_door_destination(world, mob.position)
                } else {
                    None
                };
                let prey = (mob.kind == Kind::Zombie)
                    .then(|| {
                        villagers
                            .iter()
                            .copied()
                            .filter(|at| {
                                distance_3d(mob.position, *at) <= 16.0
                                    && can_see(world, mob.position, *at)
                            })
                            .min_by(|a, b| {
                                distance_3d(mob.position, *a)
                                    .total_cmp(&distance_3d(mob.position, *b))
                            })
                    })
                    .flatten();
                let target = match (nearest, prey) {
                    (Some(player), Some(villager))
                        if distance_3d(mob.position, villager)
                            < distance_3d(mob.position, player) =>
                    {
                        villager
                    }
                    (None, Some(villager)) => villager,
                    (Some(player), _) => village_target.unwrap_or(player),
                    (None, None) => match village_target {
                        Some(door) => door,
                        None => {
                            // No reachable player: a lit creeper must unwind
                            // its fuse instead of freezing mid-ignition.
                            if let Some(packet) = mob.step_creeper_fuse(false) {
                                events.push(packet);
                            }
                            continue;
                        }
                    },
                };
                if matches!(mob.kind, Kind::Spider | Kind::CaveSpider)
                    && mob.bright_spider
                    && simulated_tick >= mob.anger_until
                {
                    continue; // Light >= 12: neutral, unless attacked first.
                }
                let d = distance(target, mob.position);
                // Turn to face the selected player before advancing. A head-look
                // packet is required in addition to body yaw for 1.7.10 mobs.
                let (facing_yaw, facing_pitch) = facing_angles(mob.position, target);
                if simulated_tick.is_multiple_of(5) {
                    events.extend(facing_packets(mob.id, facing_yaw, facing_pitch));
                }
                if mob.kind == Kind::EnderDragon {
                    // Server-owned orbit while the fight is active.
                    let angle = now as f64 * 0.015;
                    let next = PlayerPosition {
                        x: angle.cos() * 24.0,
                        y: 95.0 + (angle * 0.5).sin() * 8.0,
                        z: angle.sin() * 24.0,
                    };
                    if next.is_valid() {
                        mob.position = next;
                        events.push(multiplayer::teleport(mob.id, &next, 0.0, 0.0));
                    }
                    continue;
                }
                if mob.kind == Kind::IronGolem {
                    continue; // Guardian targeting is handled separately below.
                }
                if matches!(mob.kind, Kind::Enderman | Kind::ZombiePigman) && now >= mob.anger_until
                {
                    continue; // Neutral until attacked; anger expires after 60 seconds.
                }
                if mob.kind == Kind::Enderman && now.is_multiple_of(40) {
                    // A bounded teleport attempt; never move through a wall or
                    // into an unloaded/invalid coordinate. Shared server event.
                    for attempt in 0..8u64 {
                        let h = hash(now ^ mob.id as u64 ^ (attempt << 24));
                        let new_pos = PlayerPosition {
                            x: mob.position.x + ((h & 15) as f64 - 7.5),
                            y: mob.position.y,
                            z: mob.position.z + (((h >> 8) & 15) as f64 - 7.5),
                        };
                        if enderman_teleport_safe(world, new_pos) {
                            mob.position = new_pos;
                            mob.waypoint = None;
                            events.push(multiplayer::teleport(mob.id, &new_pos, 0.0, 0.0));
                            break;
                        }
                    }
                }
                if mob.kind == Kind::Creeper {
                    // Minecraft 1.7.10 starts the fuse within 3 blocks and
                    // continues an existing fuse out to 7, but must always
                    // break off when the target is hidden behind a wall.
                    let within_fuse_range = if mob.creeper_igniting {
                        d < 7.0
                    } else {
                        d < 3.0
                    };
                    let ignite = within_fuse_range && can_see(world, mob.position, target);
                    if let Some(packet) = mob.step_creeper_fuse(ignite) {
                        events.push(packet);
                    }
                    if mob.fuse >= 30 {
                        self.explosions.push(Explosion {
                            position: mob.position,
                            // EntityCreeper.onDeath (verified 1.7.10): a
                            // charged creeper detonates at explosionRadius*2.
                            radius: if mob.creeper_powered { 6.0 } else { 3.0 },
                            origin: DamageOrigin::Explosion {
                                kind: "Creeper",
                                source_id: Some(mob.id),
                            },
                        });
                        dead.push(mob.id);
                        continue;
                    }
                }
                if mob.kind == Kind::Skeleton
                    && d < 16.0
                    && can_see(world, mob.position, target)
                    && now.saturating_sub(mob.bite_tick) >= 40
                {
                    mob.bite_tick = now;
                    let yaw = (-(target.x - mob.position.x))
                        .atan2(target.z - mob.position.z)
                        .to_degrees() as f32;
                    let pitch = -(target.y + 1.0 - mob.position.y).atan2(d).to_degrees() as f32;
                    shots.push((mob.id, mob.position, yaw, pitch, ProjectileKind::Arrow));
                }
                let spell = match mob.kind {
                    Kind::Witch if d < 12.0 => Some((ProjectileKind::WitchPotion, 60)),
                    Kind::Blaze if d < 24.0 => Some((ProjectileKind::BlazeFireball, 40)),
                    Kind::Ghast if d < 64.0 => Some((ProjectileKind::GhastFireball, 60)),
                    Kind::Wither if d < 40.0 => Some((ProjectileKind::WitherSkull, 40)),
                    _ => None,
                };
                if let Some((kind, interval)) = spell {
                    if can_see(world, mob.position, target)
                        && now.saturating_sub(mob.bite_tick) >= interval
                    {
                        mob.bite_tick = now;
                        let yaw = (-(target.x - mob.position.x))
                            .atan2(target.z - mob.position.z)
                            .to_degrees() as f32;
                        let pitch = -(target.y + 1.0 - mob.position.y).atan2(d).to_degrees() as f32;
                        shots.push((mob.id, mob.position, yaw, pitch, kind));
                    }
                }
                if mob.mount.is_some() {
                    // Spider jockey passenger: the client pins it to the
                    // vehicle, so the server never integrates its own
                    // movement, retreat step or waypoint (a hit just absorbs
                    // the impulse above). Target selection, facing packets
                    // and the skeleton's bow above all stay active — the
                    // 1.7.10 jockey skeleton keeps shooting from the spider's
                    // back — and melee paths (`hurt_player_detailed`,
                    // `zombies_attack_villagers`) resolve from the
                    // passenger's stored position like every other Mob.
                    continue;
                }
                if matches!(mob.kind, Kind::Ghast | Kind::Blaze) {
                    if let Some(next) = flying_step(world, mob.kind, mob.position, target, now) {
                        mob.position = next;
                        events.push(multiplayer::teleport(
                            mob.id,
                            &next,
                            facing_yaw,
                            facing_pitch,
                        ));
                    }
                    continue;
                }
                let destination = if mob.kind == Kind::Villager && village_target.is_some() {
                    target
                } else if mob.kind == Kind::Skeleton && d < 7.0 {
                    PlayerPosition {
                        x: mob.position.x + (mob.position.x - target.x),
                        z: mob.position.z + (mob.position.z - target.z),
                        ..mob.position
                    }
                } else if mob.kind.passive() {
                    if !(now / 80 + mob.id as u64).is_multiple_of(4) {
                        continue;
                    }
                    PlayerPosition {
                        x: mob.position.x + if mob.id % 2 == 0 { 1.0 } else { -1.0 },
                        z: mob.position.z + if mob.id % 3 == 0 { 1.0 } else { -1.0 },
                        ..mob.position
                    }
                } else {
                    target
                };
                if d < if mob.kind.passive() { 1.0 } else { 1.5 } {
                    continue;
                }
                if now.is_multiple_of(20) || mob.waypoint.is_none() {
                    mob.waypoint = navigation::next_step(world, mob.position, destination, 64);
                }
                if mob
                    .waypoint
                    .is_some_and(|p| distance(p, mob.position) < 0.25)
                {
                    mob.waypoint = None;
                }
                // Without an A* waypoint retain the old flat pursuit
                // fallback, rather than demanding a multi-block vertical jump
                // directly towards a player standing high above the mob.
                let waypoint = mob.waypoint.unwrap_or(PlayerPosition {
                    y: mob.position.y,
                    ..destination
                });
                let dx = waypoint.x - mob.position.x;
                let dz = waypoint.z - mob.position.z;
                let len = dx.hypot(dz);
                if len < 1e-6 {
                    continue;
                }
                let speed = if mob.kind.passive() {
                    0.065
                } else if mob.kind.splitting() {
                    0.08 + f64::from(mob.size) * 0.025
                } else if mob.baby {
                    0.18
                } else {
                    0.11
                };
                if let Some(candidate) =
                    navigation::advance_step(world, mob.position, waypoint, speed)
                {
                    let (movement_yaw, movement_pitch) = facing_angles(mob.position, candidate);
                    mob.position = candidate;
                    events.push(multiplayer::teleport(
                        mob.id,
                        &candidate,
                        movement_yaw,
                        movement_pitch,
                    ));
                } else if matches!(mob.kind, Kind::Spider | Kind::CaveSpider) {
                    // Both spider variants climb alongside a wall, never through it.
                    let front = PlayerPosition {
                        x: mob.position.x + dx / len * 0.6,
                        z: mob.position.z + dz / len * 0.6,
                        ..mob.position
                    };
                    let wall = world.get(
                        front.x.floor() as i32,
                        front.y.floor() as i32,
                        front.z.floor() as i32,
                    ) >> 4;
                    if wall != 0 && !matches!(wall, 8..=11) {
                        let climbed = PlayerPosition {
                            y: mob.position.y + 0.2,
                            ..mob.position
                        };
                        if climbed.is_valid() && !physics::collides(world, &climbed) {
                            mob.position = climbed;
                            events.push(multiplayer::teleport(
                                mob.id,
                                &climbed,
                                facing_yaw,
                                facing_pitch,
                            ));
                        }
                    }
                }
            }
            self.zombies_attack_villagers(now, world, players, &mut events);
            // Iron golems target nearby hostile mobs, never players or villagers.
            // Resolve after the iteration to avoid mutable aliasing and keep
            // each hit authoritative for all connected clients.
            let guardians: Vec<Mob> = self
                .entities
                .values()
                .filter(|m| {
                    m.kind == Kind::IronGolem
                        && !m.no_ai
                        && (m.bite_tick == 0 || now.saturating_sub(m.bite_tick) >= 20)
                })
                .copied()
                .collect();
            for guardian in guardians {
                let victim = self
                    .entities
                    .values()
                    .filter(|other| {
                        other.kind.hostile_to_players() && other.nearby(guardian.position, 3.0)
                    })
                    .min_by(|a, b| {
                        distance(a.position, guardian.position)
                            .total_cmp(&distance(b.position, guardian.position))
                    })
                    .map(|mob| mob.id);
                if let Some(victim) = victim {
                    if let Some(golem) = self.entities.get_mut(&guardian.id) {
                        golem.bite_tick = now;
                    }
                    if let Some(enemy) = self.entities.get_mut(&victim) {
                        enemy.health -= 7;
                        events.push(enemy.status(if enemy.health <= 0 { 3 } else { 2 }));
                        if enemy.health > 0 {
                            events.push(enemy.health_metadata());
                            events.push(enemy.knockback_from(guardian.position));
                        }
                        if enemy.health <= 0 {
                            if let Some(drop) = enemy.death_drop() {
                                self.pending_drops.push(drop);
                            }
                            self.pending_drops.extend(enemy.extra_death_drops());
                            dead.push(victim);
                        }
                    }
                }
            }
            // A tamed wolf joins its owner's fight: the attack command set by
            // `order_wolves` bites the victim at most twice per second while
            // in melee reach, resolved after the iteration like golem strikes.
            let commanded_bites: Vec<(i32, i32)> = self
                .entities
                .values()
                .filter(|wolf| {
                    wolf.kind == Kind::Wolf
                        && !wolf.no_ai
                        && wolf.tamed
                        && !wolf.sitting
                        && (wolf.bite_tick == 0 || now.saturating_sub(wolf.bite_tick) >= 10)
                })
                .filter_map(|wolf| {
                    let victim = wolf.attack_target?;
                    self.entities
                        .get(&victim)
                        .filter(|target| target.health > 0 && target.nearby(wolf.position, 2.5))
                        .map(|_| (wolf.id, victim))
                })
                .collect();
            for (wolf_id, victim) in commanded_bites {
                let origin = self.entities[&wolf_id].position;
                if let Some(wolf) = self.entities.get_mut(&wolf_id) {
                    wolf.bite_tick = now;
                }
                if let Some(enemy) = self.entities.get_mut(&victim) {
                    enemy.health -= 4;
                    events.push(enemy.status(if enemy.health <= 0 { 3 } else { 2 }));
                    if enemy.health > 0 {
                        events.push(enemy.health_metadata());
                        events.push(enemy.knockback_from(origin));
                    }
                    if enemy.health <= 0 {
                        if let Some(drop) = enemy.death_drop() {
                            self.pending_drops.push(drop);
                        }
                        self.pending_drops.extend(enemy.extra_death_drops());
                        dead.push(victim);
                    }
                }
            }
            dead.sort_unstable();
            dead.dedup();
            for id in dead {
                if let Some(parent) = self.entities.remove(&id) {
                    events.push(multiplayer::destroy(id));
                    let last = parent.position;
                    events.extend(self.split(parent));
                    self.detach_riders(id, last, &mut events);
                }
            }
            for (id, at, yaw, pitch, kind) in shots {
                let event = if kind == ProjectileKind::Arrow {
                    self.fire_arrow(Some(id), at, yaw, pitch, 1.5, 3)
                } else {
                    self.fire_special(id, at, yaw, pitch, kind)
                };
                if let Some(packet) = event {
                    events.push(packet);
                }
            }
            self.tick_arrows(world, players, now, &mut events);
        }
        if self.explosions.len() > 32 {
            self.explosions.truncate(32);
        }
        if now.saturating_sub(self.last_saved) >= 100 {
            if let Err(error) = self.save(world) {
                eprintln!("Mob snapshot save failed: {error}");
            } else {
                self.last_saved = now;
            }
        }
        events
    }
    fn tick_arrows(
        &mut self,
        world: &World,
        players: &[PlayerPosition],
        now: u64,
        events: &mut Vec<Event>,
    ) {
        let mut removed = Vec::new();
        let mut arrow_hits = Vec::new();
        // Player-shot arrows can bat an incoming Ghast fireball back
        // (the wiki's "deflected ... using a projectile"). The sweep may
        // not mutate the arrow map while iterating it, so fireball
        // positions are snapshotted here and each deflection is applied
        // once the sweep has finished.
        let fireballs: Vec<(i32, PlayerPosition)> = self
            .arrows
            .values()
            .filter(|a| a.kind == ProjectileKind::GhastFireball)
            .map(|a| (a.id, a.position))
            .collect();
        let mut deflections: Vec<(i32, [f64; 3])> = Vec::new();
        for arrow in self.arrows.values_mut() {
            arrow.age = arrow.age.saturating_add(1);
            let previous = arrow.position;
            let next = PlayerPosition {
                x: previous.x + arrow.velocity[0],
                y: previous.y + arrow.velocity[1],
                z: previous.z + arrow.velocity[2],
            };
            arrow.velocity[0] *= 0.99;
            arrow.velocity[1] = arrow.velocity[1] * 0.99 - arrow.kind.gravity();
            arrow.velocity[2] *= 0.99;
            if arrow.age >= 100 || !next.is_valid() {
                removed.push(arrow.id);
                continue;
            }
            // Segment sweep, rather than only testing the endpoint. A fast
            // skeleton arrow must not tunnel through a wall or a player.
            let length = distance_3d(previous, next);
            let steps = (length * 4.0).ceil().clamp(1.0, 32.0) as usize;
            let mut impacted = false;
            for step in 1..=steps {
                let t = step as f64 / steps as f64;
                let sample = PlayerPosition {
                    x: previous.x + (next.x - previous.x) * t,
                    y: previous.y + (next.y - previous.y) * t,
                    z: previous.z + (next.z - previous.z) * t,
                };
                let half_size = match arrow.kind {
                    ProjectileKind::Arrow => 0.25,
                    ProjectileKind::GhastFireball => 0.5,
                    ProjectileKind::BlazeFireball | ProjectileKind::WitherSkull => 0.15625,
                    ProjectileKind::WitchPotion => 0.125,
                };
                // Buttons carry no collision shape (physics::shapes), so a
                // flying Arrow passes through the button's own cell on its
                // way into the wall behind it. 1.7.10 lets an Arrow press a
                // wooden button but never a stone one, so queue every 143
                // cell this sample touches; the session loop drains these
                // and applies World::press_button_by_arrow while the arrow
                // keeps flying to its normal impact.
                if arrow.kind == ProjectileKind::Arrow {
                    let cell = (
                        sample.x.floor() as i32,
                        sample.y.floor() as i32,
                        sample.z.floor() as i32,
                    );
                    if world.get(cell.0, cell.1, cell.2) >> 4 == 143
                        && !self.pending_button_presses.contains(&cell)
                    {
                        self.pending_button_presses.push(cell);
                    }
                }
                if !sample.is_valid() || physics::projectile_collides(world, &sample, half_size) {
                    if matches!(
                        arrow.kind,
                        ProjectileKind::GhastFireball | ProjectileKind::WitherSkull
                    ) {
                        self.explosions.push(Explosion {
                            position: sample,
                            radius: 1.0,
                            origin: DamageOrigin::Explosion {
                                kind: if arrow.kind == ProjectileKind::WitherSkull {
                                    "Wither Skull"
                                } else {
                                    "Ghast Fireball"
                                },
                                source_id: arrow.shooter,
                            },
                        });
                    }
                    impacted = true;
                    break;
                }
                if arrow.hostile {
                    if let Some(hit) = players.iter().find(|p| {
                        (p.x - sample.x).hypot(p.z - sample.z) < 0.85
                            && (p.y + 0.9 - sample.y).abs() < 1.3
                    }) {
                        self.pending_hits.push((
                            *hit,
                            arrow.damage,
                            now,
                            DamageOrigin::Projectile {
                                kind: match arrow.kind {
                                    ProjectileKind::Arrow => "Arrow",
                                    ProjectileKind::WitchPotion => "Witch Potion",
                                    ProjectileKind::GhastFireball => "Ghast Fireball",
                                    ProjectileKind::BlazeFireball => "Blaze Fireball",
                                    ProjectileKind::WitherSkull => "Wither Skull",
                                },
                                shooter_kind: arrow.shooter_kind.map(Kind::death_name),
                                shooter_id: arrow.shooter,
                            },
                        ));
                        match arrow.kind {
                            ProjectileKind::WitchPotion => {
                                self.pending_effects.push((*hit, 19, 160, now));
                            }
                            ProjectileKind::WitherSkull => {
                                self.pending_effects.push((*hit, 20, 100, now));
                            }
                            ProjectileKind::GhastFireball => {
                                self.explosions.push(Explosion {
                                    position: sample,
                                    radius: 1.0,
                                    origin: DamageOrigin::Explosion {
                                        kind: "Ghast Fireball",
                                        source_id: arrow.shooter,
                                    },
                                });
                            }
                            _ => {}
                        }
                        impacted = true;
                        break;
                    }
                }
                // EntityArrow.onUpdate → fireball.attackEntityFrom: a
                // player-shot arrow that touches a Ghast fireball dies
                // with a normal impact and the fireball adopts the
                // arrow's flight direction as the attacker's look vector.
                // Dispenser arrows carry no living shooter, so vanilla
                // rejects those hits.
                if arrow.kind == ProjectileKind::Arrow && !arrow.hostile && arrow.shooter.is_some()
                {
                    if let Some((id, _)) = fireballs.iter().find(|(_, at)| {
                        (at.x - sample.x).hypot(at.z - sample.z) < 1.05
                            && (at.y - sample.y).abs() < 1.05
                    }) {
                        let length = (arrow.velocity[0] * arrow.velocity[0]
                            + arrow.velocity[1] * arrow.velocity[1]
                            + arrow.velocity[2] * arrow.velocity[2])
                            .sqrt();
                        if length > 0.0 {
                            deflections.push((
                                *id,
                                [
                                    arrow.velocity[0] / length,
                                    arrow.velocity[1] / length,
                                    arrow.velocity[2] / length,
                                ],
                            ));
                        }
                        impacted = true;
                        break;
                    }
                }
                // Skeleton arrows can hit a different mob. Preserve
                // existing special-projectile splash handling separately,
                // and never collide with the firing entity. A reflected
                // Ghast fireball replaces vanilla's shooter swap with the
                // `reflected` flag: it strikes mobs — including the Ghast
                // that fired it — and explodes on impact.
                if let Some(mob) = self.entities.values().find(|mob| {
                    (arrow.kind == ProjectileKind::Arrow
                        || (arrow.reflected && arrow.kind == ProjectileKind::GhastFireball))
                        && (arrow.reflected || mob.id != arrow.shooter.unwrap_or(-1))
                        && projectile_hits_mob(mob, sample)
                }) {
                    if arrow.kind == ProjectileKind::GhastFireball {
                        self.explosions.push(Explosion {
                            position: sample,
                            radius: 1.0,
                            origin: DamageOrigin::Explosion {
                                kind: "Ghast Fireball",
                                source_id: arrow.shooter,
                            },
                        });
                    }
                    arrow_hits.push((
                        mob.id,
                        arrow.damage,
                        !arrow.hostile && arrow.shooter.is_some(),
                        arrow.position,
                    ));
                    impacted = true;
                    break;
                }
            }
            if impacted {
                removed.push(arrow.id);
                continue;
            }
            arrow.position = next;
            events.push(multiplayer::teleport(arrow.id, &next, 0.0, 0.0));
        }
        for (id, direction) in deflections {
            // A fireball that already impacted this tick is gone, and the
            // get_mut simply misses.
            Self::deflect(&mut self.arrows, id, &direction);
        }
        let mut earned_xp = Vec::new();
        for (id, damage, player_shot, from) in arrow_hits {
            if let Some(mob) = self.entities.get_mut(&id) {
                mob.health -= i16::from(damage);
                if mob.health <= 0 {
                    if let Some(drop) = mob.death_drop() {
                        self.pending_drops.push(drop);
                    }
                    self.pending_drops.extend(mob.extra_death_drops());
                    if player_shot {
                        earned_xp.push((mob.position, mob.experience_on_player_kill()));
                    }
                    events.push(mob.status(3));
                    events.push(multiplayer::destroy(id));
                    if let Some(parent) = self.entities.remove(&id) {
                        if parent.kind == Kind::EnderDragon {
                            self.dragon_defeated = true;
                        }
                        let last = parent.position;
                        events.extend(self.split(parent));
                        self.detach_riders(id, last, events);
                    }
                } else {
                    events.push(mob.status(2));
                    events.push(mob.health_metadata());
                    events.push(mob.knockback_from(from));
                }
            }
        }
        for (at, amount) in earned_xp {
            if let Some(event) = self.spawn_xp(at, amount) {
                events.push(event);
            }
        }
        for id in removed {
            self.arrows.remove(&id);
            events.push(multiplayer::destroy(id));
        }
    }
    /// Apply a hostile potion effect to the correct player, not all peers.
    /// Caller broadcasts the generated Protocol 5 entity-effect packet.
    pub fn take_player_effects(
        &mut self,
        player_id: i32,
        player: PlayerPosition,
        tick: u64,
    ) -> Vec<Event> {
        let mut packets = Vec::new();
        let mut remaining = Vec::new();
        for (at, effect, duration, created) in std::mem::take(&mut self.pending_effects) {
            if tick.saturating_sub(created) >= 30 {
                continue;
            }
            if distance_3d(at, player) < 0.85 {
                self.active_effects
                    .insert(player_id, (effect, tick + u64::from(duration), tick));
                let mut body = player_id.to_be_bytes().to_vec();
                body.push(effect);
                body.push(0); // amplifier 0
                body.extend_from_slice(&(duration as i16).to_be_bytes());
                packets.push(Event { id: 0x1d, body });
            } else {
                remaining.push((at, effect, duration, created));
            }
        }
        self.pending_effects = remaining;
        if let Some((effect, duration, created)) = self.pending_target_effects.remove(&player_id) {
            if tick.saturating_sub(created) < 30 {
                self.active_effects
                    .insert(player_id, (effect, tick + u64::from(duration), tick));
                let mut body = player_id.to_be_bytes().to_vec();
                body.push(effect);
                body.push(0); // amplifier 0
                body.extend_from_slice(&(duration as i16).to_be_bytes());
                packets.push(Event { id: 0x1d, body });
            }
        }
        packets
    }
    #[cfg(test)]
    pub fn hurt_player(&mut self, player_id: i32, player: PlayerPosition, tick: u64) -> u8 {
        self.hurt_player_with_health(player_id, player, tick, 20.0)
    }
    /// Drain animation packets generated by the most recent authoritative hit.
    pub fn take_melee_animations(&mut self) -> Vec<Event> {
        std::mem::take(&mut self.pending_melee_animations)
    }

    #[cfg(test)]
    pub fn hurt_player_with_health(
        &mut self,
        player_id: i32,
        player: PlayerPosition,
        tick: u64,
        health: f32,
    ) -> u8 {
        self.hurt_player_detailed(player_id, player, tick, health)
            .amount
    }

    /// Return the exact damage used for combat plus provenance captured
    /// when the attack was emitted, without trusting a client-supplied name.
    pub fn hurt_player_detailed(
        &mut self,
        player_id: i32,
        player: PlayerPosition,
        tick: u64,
        health: f32,
    ) -> PlayerHit {
        let (mut amount, mut source) = match self.pending_blast_damage.remove(&player_id) {
            Some((damage, origin)) if damage > 0 => (damage, Some(origin)),
            _ => (0, None),
        };
        let mut accumulate = |damage: u8, origin: DamageOrigin| {
            if damage == 0 {
                return;
            }
            amount = amount.saturating_add(damage);
            source = Some(match source {
                None => origin,
                Some(previous) if previous == origin => previous,
                Some(_) => DamageOrigin::Mixed,
            });
        };
        self.pending_hits.retain(|(p, damage, when, origin)| {
            if tick.saturating_sub(*when) < 30 && (p.x - player.x).hypot(p.z - player.z) < 0.75 {
                accumulate(*damage, *origin);
                false
            } else {
                tick.saturating_sub(*when) < 30
            }
        });
        for mob in self.entities.values_mut() {
            if (mob.kind.hostile_to_players()
                || (matches!(mob.kind, Kind::Enderman | Kind::ZombiePigman)
                    && tick < mob.anger_until))
                && (!matches!(mob.kind, Kind::Spider | Kind::CaveSpider)
                    || !mob.bright_spider
                    || tick < mob.anger_until)
                && !matches!(
                    mob.kind,
                    Kind::Skeleton
                        | Kind::Creeper
                        | Kind::Ghast
                        | Kind::Blaze
                        | Kind::Witch
                        | Kind::EnderDragon
                        | Kind::Wither
                )
                && melee_reaches_player(mob, player)
                && (mob.bite_tick == 0 || tick.saturating_sub(mob.bite_tick) >= ATTACK_INTERVAL)
            {
                mob.bite_tick = tick;
                if self.difficulty != Some(0) {
                    self.pending_melee_animations.push(mob.attack_animation());
                }
                let points = match mob.kind {
                    // Verified 1.7.10 attackDamage attributes (docs/70):
                    // spider 2, silverfish 1, skeleton family 2; everything
                    // else keeps this server's pinned 3 points.
                    Kind::Spider | Kind::CaveSpider => 2,
                    Kind::Silverfish => 1,
                    Kind::WitherSkeleton => 2,
                    _ => 3,
                };
                accumulate(
                    points,
                    DamageOrigin::Mob {
                        kind: mob.kind.death_name(),
                        entity_id: mob.id,
                    },
                );
                // Only the targeted player receives the cave-spider effect.
                let poison_duration = match self.difficulty.unwrap_or(2) {
                    2 if mob.kind == Kind::CaveSpider => 140,
                    3 if mob.kind == Kind::CaveSpider => 300,
                    _ => 0,
                };
                if poison_duration > 0 {
                    self.pending_target_effects
                        .insert(player_id, (19, poison_duration, tick));
                }
                // EntitySkeleton.attackEntityAsMob type 1 (verified 1.7.10):
                // a wither skeleton melee hit always adds Wither I for 200
                // ticks (10 s) to the struck living target.
                if mob.kind == Kind::WitherSkeleton {
                    self.pending_target_effects
                        .insert(player_id, (20, 200, tick));
                }
                break;
            }
        }
        if let Some((effect, expires, last)) = self.active_effects.get_mut(&player_id) {
            if tick >= *expires {
                self.active_effects.remove(&player_id);
            } else if tick.saturating_sub(*last) >= (if *effect == 19 { 25 } else { 40 }) {
                *last = tick;
                if *effect == 20 || health > 1.0 {
                    accumulate(
                        1,
                        if *effect == 20 {
                            DamageOrigin::WitherEffect
                        } else {
                            DamageOrigin::Unknown
                        },
                    );
                }
            }
        }
        // Keep damage scaling and invulnerability behavior unchanged.
        let scaled = match self.difficulty.unwrap_or(1) {
            0 => 0,
            1 => amount.div_ceil(2),
            3 => amount.saturating_mul(3).div_ceil(2),
            _ => amount,
        };
        if scaled > 0 {
            if self
                .last_player_damage_tick
                .get(&player_id)
                .is_some_and(|&last| tick >= last && tick - last < 10)
            {
                return PlayerHit {
                    amount: 0,
                    origin: DamageOrigin::Unknown,
                };
            }
            self.last_player_damage_tick.insert(player_id, tick);
        }
        PlayerHit {
            amount: scaled,
            origin: if scaled == 0 {
                DamageOrigin::Unknown
            } else {
                source.unwrap_or(DamageOrigin::Unknown)
            },
        }
    }
}
/// Minecraft 1.7.10 BiomeGenBase spawn entries: sheep/pig/chicken/cow
/// weights 12/10/10/8. Plains add horses (weight 5); savannas (weight 1).
/// The roll is supplied by the server, never by the client.
fn horse_spawn_weight(biome: u8) -> u64 {
    match biome {
        1 | 129 => 5,             // Plains / sunflower plains
        35 | 36 | 163 | 164 => 1, // Savanna and variants
        _ => 0,
    }
}

/// Mushroom Island and Mushroom Island Shore (IDs 14/15) clear the vanilla
/// ordinary creature and monster lists. The special Mooshroom entry is not
/// represented by the current Kind enum; never substitute a cow or hostile mob.
fn overworld_biome_allows_natural_spawn(biome: u8) -> bool {
    !matches!(biome, 14 | 15)
}

/// Vanilla 1.7.10 Desert, Snow, and Beach biome constructors clear the
/// inherited passive creature list. Stone Beach (25) and Cold Beach (26)
/// must not silently inherit ordinary farm-animal entries. Apply this filter
/// at both the pack origin and each member: an adjacent plains pack must not
/// spawn cows on a beach, in Ice Plains or Desert Hills. Mutated Desert (130)
/// and Ice Plains Spikes (140) inherit their parent's empty passive list.
/// Mesa (37-39) explicitly clears that list in 1.7.10, and mutated Mesa
/// (165-167) copies the empty list. A grass patch does not override it.
fn overworld_biome_allows_passive_spawn(biome: u8) -> bool {
    !matches!(
        biome,
        0 | 2 | 7 | 8 | 9 | 10 | 11 | 12 | 13 | 14 | 15 | 16 | 17 | 24 | 25 | 26 | 130 | 140
    ) && !matches!(biome, 37..=39 | 165..=167)
}

/// Every member of a natural passive pack must have its species in the
/// destination biome's spawn list. In 1.7.10 horses are listed only in
/// Plains/Savanna variants, even if an adjacent Forest has grass and light.
fn overworld_biome_allows_passive_species(biome: u8, kind: Kind) -> bool {
    overworld_biome_allows_passive_spawn(biome)
        && (kind != Kind::Horse || horse_spawn_weight(biome) > 0)
}

/// Apply the destination biome's spawn list to every pack member, not just
/// the first successful origin. Ground support alone does not make a river,
/// ocean, beach, or mesa grass patch eligible for ordinary farm animals.
fn natural_pack_member_biome_ok(
    world: &World,
    kind: Kind,
    at: (i32, i32, i32),
    passive: bool,
) -> bool {
    if world.dimension() != crate::dimensions::Dimension::Overworld {
        return true;
    }
    let (x, y, z) = at;
    let biome = world.biome_at(x, z);
    overworld_biome_allows_natural_spawn(biome)
        && (!passive
            || (world.get(x, y - 1, z) >> 4 == 2
                && overworld_biome_allows_passive_species(biome, kind)))
}

fn overworld_passive_kind(biome: u8, roll: u64) -> Kind {
    let weight = horse_spawn_weight(biome);
    match roll % (40 + weight) {
        0..=11 => Kind::Sheep,
        12..=21 => Kind::Pig,
        22..=31 => Kind::Chicken,
        32..=39 => Kind::Cow,
        _ => Kind::Horse,
    }
}

/// Swamp slimes are subject to the lunar phase in Java 1.7.10, unlike
/// underground slime-chunk spawns. Day zero is a full moon; day four is
/// a new moon. Use independent deterministic rolls for the 50% gate,
/// lunar brightness and the 0..7 light threshold.
fn swamp_slime_spawn_ok(biome: u8, y: i32, now: u64, seed: u64, light: (u8, u8)) -> bool {
    if !matches!(biome, 6 | 134) || !(51..70).contains(&y) {
        return false;
    }
    let moon_quarters = [4_u64, 3, 2, 1, 0, 1, 2, 3][((now / 24_000) % 8) as usize];
    if moon_quarters == 0 {
        return false;
    }
    let effective_sky = light.1.saturating_sub(if sunlight(now) { 0 } else { 11 });
    let brightness = light.0.max(effective_sky);
    let light_roll = (hash(seed ^ 0x40d5_3a2b_2d10_28f1) % 8) as u8;
    let moon_roll = hash(seed ^ 0x9f71_428c_40e2_a503) % 65_536;
    let half_roll = hash(seed ^ 0x65d2_1b0c_91fa_3e47) & 1 == 0;
    half_roll && brightness <= light_roll && moon_roll < moon_quarters * 16_384
}

/// Minecraft 1.7.10 default hostile list: four common monsters and Slime
/// each weight 100, Enderman weight 10, Witch weight 5 (total 515).
/// A selected slime must still pass its chunk/swamp and light checks; an
/// invalid species is not silently replaced with another kind.
fn overworld_monster_kind(roll: u64) -> Kind {
    match roll % 515 {
        0..=99 => Kind::Spider,
        100..=199 => Kind::Zombie,
        200..=299 => Kind::Skeleton,
        300..=399 => Kind::Creeper,
        400..=499 => Kind::Slime,
        500..=509 => Kind::Enderman,
        _ => Kind::Witch,
    }
}

/// Swampland (6) adds a second Slime entry with weight 1 and group size 1
/// to the inherited 515-weight hostile list. Its mutated biome (134) copies
/// the parent's spawn entries. Preserve the distinct entry rather
/// than silently using the inherited Slime pack size of four.
fn overworld_monster_entry(biome: u8, roll: u64) -> (Kind, bool) {
    let total_weight = if matches!(biome, 6 | 134) { 516 } else { 515 };
    let selected = roll % total_weight;
    if selected == 515 {
        (Kind::Slime, true)
    } else {
        (overworld_monster_kind(selected), false)
    }
}

/// Attempt the species-specific 1.7.10 pack size. Every attempt independently
/// checks collision, biome, distance, light and both resource limits.
fn natural_pack_attempts(kind: Kind, seed: u64) -> usize {
    match kind {
        Kind::Witch | Kind::Ghast => 1,
        Kind::Enderman => 1 + ((seed >> 40) % 4) as usize,
        Kind::Horse => 2 + ((seed >> 40) % 5) as usize,
        _ => 4,
    }
}

/// The extra Swampland Slime entry requests exactly one mob, unlike the
/// inherited four-member Slime entry. Keep this rule independently testable.
fn natural_pack_attempts_for_entry(kind: Kind, seed: u64, swamp_bonus: bool) -> usize {
    if swamp_bonus {
        1
    } else {
        natural_pack_attempts(kind, seed)
    }
}

/// Use separate random bits for the horizontal spawn side and the passive
/// spawn attempt. Reusing bit zero for both makes passive packs spawn only
/// east of players, leaving the western half of eligible terrain empty.
fn natural_spawn_x_sign(seed: u64) -> i32 {
    if seed & 1 == 0 {
        1
    } else {
        -1
    }
}

/// Convert a player coordinate and a bounded spawn offset without the
/// saturating float-to-int cast or signed overflow changing the spawn chunk.
fn natural_spawn_offset_block(origin: f64, offset: i32) -> Option<i32> {
    let block = origin.floor();
    if !block.is_finite() || block < f64::from(i32::MIN) || block > f64::from(i32::MAX) {
        return None;
    }
    (block as i32).checked_add(offset)
}

/// Keep the bounded origin search symmetric across all four cardinal
/// directions. Previously the long offset was always on X, so candidates
/// could never be far north or south of a player. Low bits choose direction
/// independently of the passive/hostile attempt; the radius uses higher bits.
fn natural_spawn_horizontal_offset(seed: u64) -> (i32, i32) {
    // Reach the outer eligible chunks too: 24..=88 never sampled the
    // 89..=120-block band even though the 17x17 chunk cap includes it.
    // A 120-block long offset and a 32-block lateral offset remain inside
    // the 128-block 3D player-distance limit before vertical checks.
    let radius = 24 + ((seed >> 3) % 97) as i32;
    let lateral = ((seed >> 8) % 65) as i32 - 32;
    let long_offset = natural_spawn_x_sign(seed) * radius;
    if seed & 4 == 0 {
        (long_offset, lateral)
    } else {
        (lateral, long_offset)
    }
}

fn natural_spawn_passive_roll(seed: u64) -> bool {
    seed & 2 == 0
}

/// Java 1.7.10 gives every natural spider one independent 1% chance to
/// arrive as a spider jockey with a skeleton rider. Reuses the shared
/// deterministic hash (same pattern as the rare door-breaking capability
/// roll), so a given world seed and spawn attempt always reproduce the
/// same jockey decision.
fn spider_jockey_roll(roll: u64) -> bool {
    hash(roll ^ 0x1b87_3593_3532_93fd).is_multiple_of(100)
}

/// Deterministic golem attempt roll for one generated village in one
/// 600-tick window. A pass is `roll % 700 == 0` (1/700-equivalent, mirroring
/// vanilla's per-attempt village golem chance without its registry clock).
fn village_golem_roll(seed: u64, cx: i32, cz: i32, window: u64) -> u64 {
    hash(
        seed ^ 0x1a3b_5c7d_9e0f_2468
            ^ (cx as i64 as u64).wrapping_mul(0x9e37_79b1_85eb_ca87)
            ^ (cz as i64 as u64).wrapping_mul(0xc2b2_ae3d_27d4_eb4f)
            ^ window.wrapping_mul(0x1656_67b1_9e37_79f9),
    )
}

/// Deterministic Iron Golem candidate beside the village centre for a roll
/// that already passed `village_golem_roll`. Vanilla searches a random
/// 16x3x16 box around the centre; the exact centre is the well, so this
/// stays on the cleared east-west road band (|dz| <= 1, |dx| <= 29) and
/// outside the well footprint (|dx| <= 2). Returns None only when the
/// offset would leave the i32 block range.
fn village_golem_position(cx: i32, base: i32, cz: i32, roll: u64) -> Option<PlayerPosition> {
    let distance = 4 + (roll % 25) as i32;
    let dx = if roll & 32 == 0 { distance } else { -distance };
    let dz = ((roll >> 5) % 3) as i32 - 1;
    Some(PlayerPosition {
        x: f64::from(cx.checked_add(dx)?) + 0.5,
        y: f64::from(base) + 1.0,
        z: f64::from(cz.checked_add(dz)?) + 0.5,
    })
}

/// Unique 17x17 eligible chunk union. Java 1.7.10 counts the entire
/// 289-chunk square, but divides by 256 (not 289) when scaling the mob cap.
/// Modern Java versions use 289; retaining the legacy divisor is important
/// for a single player's 79-monster/11-animal caps.
fn natural_spawn_capacity(players: &[PlayerPosition], base: usize) -> usize {
    natural_mob_cap(players, base).min(MAX_NATURAL_PER_CATEGORY)
}

/// Only in-world X/Z coordinates may contribute to the eligible-chunk union.
/// Java 1.7.10 counts online players above build height or in the void, so
/// height must not affect the cap. But corrupt positions beyond our world
/// border must not inflate caps or act as distance/despawn references.
fn natural_spawn_player_chunk(player: PlayerPosition) -> Option<(i64, i64)> {
    let limit = f64::from(crate::world::WORLD_LIMIT);
    if !player.y.is_finite()
        || !(-limit..limit).contains(&player.x)
        || !(-limit..limit).contains(&player.z)
    {
        return None;
    }
    let x = natural_spawn_offset_block(player.x, 0)?;
    let z = natural_spawn_offset_block(player.z, 0)?;
    Some((i64::from(x.div_euclid(16)), i64::from(z.div_euclid(16))))
}

fn natural_mob_cap(players: &[PlayerPosition], base: usize) -> usize {
    let mut chunks = std::collections::BTreeSet::new();
    for &player in players {
        // Widen before extending the 17x17 square at signed block limits.
        let Some((cx, cz)) = natural_spawn_player_chunk(player) else {
            continue;
        };
        for x in cx - 8..=cx + 8 {
            for z in cz - 8..=cz + 8 {
                chunks.insert((x, z));
            }
        }
    }
    // Java Edition 1.7.10 SpawnerAnimals: cap * eligibleChunks / 256.
    // The 17x17 border chunks count toward the cap even when not eligible
    // as actual pack-spawn origins.
    base.saturating_mul(chunks.len()) / 256
}
/// Java 1.7.10 counts the 17x17 square for the mob cap, but its outer
/// one-chunk border is ineligible for natural spawn attempts. A chunk is
/// eligible if it lies in the interior 15x15 square of *any* online player.
/// Use signed chunk coordinates and widened subtraction for negative worlds.
fn natural_spawn_chunk_eligible(at: PlayerPosition, players: &[PlayerPosition]) -> bool {
    let Some((cx, cz)) = natural_spawn_player_chunk(at) else {
        return false;
    };
    players
        .iter()
        .filter_map(|&player| natural_spawn_player_chunk(player))
        .any(|(px, pz)| (cx - px).abs() <= 7 && (cz - pz).abs() <= 7)
}

fn distance_to_players(p: PlayerPosition, players: &[PlayerPosition]) -> f64 {
    players
        .iter()
        .filter(|&&player| natural_spawn_player_chunk(player).is_some())
        .map(|other| distance_3d(p, *other))
        .fold(f64::INFINITY, f64::min)
}
/// Java Edition 1.7.10 slime-chunk selection; compatible with java.util.Random.
/// Chunk arithmetic is **signed 32-bit** (Java int), then widened to Java long
/// with wrapping signed 64-bit addition. The RNG consumes nextInt(10).
/// Search only the 3x3 blocks in front of a zombie's feet. A candidate
/// must be a CLOSED wooden door with a complete upper/lower half, stand
/// between hunter and target, and lie within the narrow pursuit corridor.
fn closed_wooden_door_on_path(
    world: &World,
    from: PlayerPosition,
    target: PlayerPosition,
) -> Option<[i32; 3]> {
    let dx = target.x - from.x;
    let dz = target.z - from.z;
    let horizontal_sq = dx * dx + dz * dz;
    if horizontal_sq < 4.0 || (target.y - from.y).abs() > 2.0 {
        return None;
    }
    let start_x = from.x.floor() as i32;
    let start_y = from.y.floor() as i32;
    let start_z = from.z.floor() as i32;
    for x in start_x - 1..=start_x + 1 {
        for z in start_z - 1..=start_z + 1 {
            let lower = world.get(x, start_y, z);
            let upper = world.get(x, start_y + 1, z);
            if lower >> 4 != 64
                || lower & 8 != 0
                || lower & 4 != 0
                || upper >> 4 != 64
                || upper & 8 == 0
            {
                continue;
            }
            let door_x = f64::from(x) + 0.5 - from.x;
            let door_z = f64::from(z) + 0.5 - from.z;
            let along = (door_x * dx + door_z * dz) / horizontal_sq;
            let cross = (door_x * dz - door_z * dx).abs() / horizontal_sq.sqrt();
            if (0.0..1.0).contains(&along)
                && cross <= 0.75
                && door_x * door_x + door_z * door_z <= 2.25
            {
                return Some([x, start_y, z]);
            }
        }
    }
    None
}

fn is_slime_chunk(world_seed: u64, chunk_x: i32, chunk_z: i32) -> bool {
    let x_square = chunk_x.wrapping_mul(chunk_x).wrapping_mul(0x4c1906) as i64;
    let x_linear = chunk_x.wrapping_mul(0x5ac0db) as i64;
    let z_square = (chunk_z.wrapping_mul(chunk_z) as i64).wrapping_mul(0x4307a7);
    let z_linear = chunk_z.wrapping_mul(0x5f24f) as i64;
    let mixed = (world_seed as i64)
        .wrapping_add(x_square)
        .wrapping_add(x_linear)
        .wrapping_add(z_square)
        .wrapping_add(z_linear)
        ^ 0x3ad8025f_i64;
    const JAVA_MASK: u64 = (1 << 48) - 1;
    let mut rng = ((mixed as u64) ^ 0x5deece66d) & JAVA_MASK;
    loop {
        rng = rng.wrapping_mul(0x5deece66d).wrapping_add(0xb) & JAVA_MASK;
        let bits = (rng >> 17) as u32; // java.util.Random.next(31)
        let candidate = bits % 10;
        // Java's signed-int overflow rejection path for nextInt(non-power-of-2).
        if i64::from(bits) - i64::from(candidate) + 9 <= i64::from(i32::MAX) {
            return candidate == 0;
        }
    }
}

/// Block-to-chunk coordinates must floor toward negative infinity, not zero.
fn is_slime_cave_location(world_seed: u64, x: i32, y: i32, z: i32) -> bool {
    y < 40 && is_slime_chunk(world_seed, x.div_euclid(16), z.div_euclid(16))
}

/// Java 1.7.10's EntitySlime::getCanSpawnHere applies a separate 1-in-10
/// random gate even after the world-seed slime-chunk and Y<40 checks pass.
/// Do not conflate the chunk's 10% eligibility with the per-attempt 10% roll.
fn slime_cave_spawn_ok(world_seed: u64, x: i32, y: i32, z: i32, roll: u64) -> bool {
    is_slime_cave_location(world_seed, x, y, z) && roll.is_multiple_of(10)
}

/// Vanilla 1.7.10 villager infection chance by world difficulty.
fn zombie_infects_villager(difficulty: u8, roll: u64) -> bool {
    match difficulty {
        3 => true,
        2 => roll & 1 == 0,
        _ => false,
    }
}
/// Natural-spawn origin checks are independent of entity shape: a Ghast may
/// be selected while floating above a valid Nether candidate floor.
fn natural_spawn_origin_ok(world: &World, at: PlayerPosition, players: &[PlayerPosition]) -> bool {
    at.is_valid() && natural_spawn_location_ok(world, at, players)
}
/// Respect both the closest *online player* and Overworld world-spawn
/// exclusion zones. This guard runs for every natural spawn candidate.
fn natural_spawn_location_ok(
    world: &World,
    at: PlayerPosition,
    players: &[PlayerPosition],
) -> bool {
    // Java 1.7.10 excludes candidates at *or within* 24 blocks of the
    // nearest player; the valid inner boundary is strictly greater than 24.
    let nearest = distance_to_players(at, players);
    if nearest <= 24.0 || nearest > 128.0 || !natural_spawn_chunk_eligible(at, players) {
        return false;
    }
    if world.dimension() == crate::dimensions::Dimension::Overworld {
        let origin = PlayerPosition {
            x: 0.5,
            y: world.spawn_y(),
            z: 0.5,
        };
        // The world-spawn exclusion uses the same inclusive 24-block sphere.
        if distance_3d(at, origin) <= 24.0 {
            return false;
        }
    }
    true
}
#[cfg(test)]
mod tests {
    use super::*;

    /// #665 / #230: failed XP persistence must not eat the world orb.
    /// A subsequent attempt can still collect it exactly once.
    #[test]
    fn xp_pickup_save_failure_preserves_orb_and_retry_awards_once() {
        use crate::experience::Experience;
        let at = PlayerPosition {
            x: 1.5,
            y: 64.0,
            z: -3.5,
        };
        let mut mobs = Mobs::default();
        mobs.spawn_xp(at, 17).unwrap();
        assert_eq!(mobs.orbs.len(), 1);
        let root = std::env::temp_dir().join(format!(
            "industrialrust-xp-claim-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let blocker = root.join("not-a-directory");
        std::fs::write(&blocker, b"blocked").unwrap();
        let invalid_path = blocker.join("xp.json");
        let valid_path = root.join("xp.json");
        let mut experience = Experience::default();

        let failed = mobs.collect_xp_committed(at, 21, |amount| {
            let mut next = experience;
            assert!(next.grant(amount));
            next.save(&invalid_path)?;
            experience = next;
            Ok(())
        });
        assert!(failed.is_err());
        assert_eq!(experience.total, 0);
        assert_eq!(mobs.orbs.len(), 1, "orb must remain after write failure");

        let committed = mobs
            .collect_xp_committed(at, 21, |amount| {
                let mut next = experience;
                assert!(next.grant(amount));
                next.save(&valid_path)?;
                experience = next;
                Ok(())
            })
            .unwrap()
            .unwrap();
        assert_eq!(committed.0, 17);
        assert_eq!(committed.1.len(), 2);
        assert!(mobs.orbs.is_empty());
        assert_eq!(experience.total, 17);
        assert_eq!(Experience::load(&valid_path).unwrap().total, 17);
        assert!(mobs
            .collect_xp_committed(at, 22, |_| panic!("duplicate award"))
            .unwrap()
            .is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    /// #442: two independent sessions share a single Mob mutex. Even when
    /// both are in pickup range, the same world XP entity is credited once.
    #[test]
    fn concurrent_xp_pickup_credits_one_player_only() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Mutex;

        let at = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        let mut state = Mobs::default();
        state.spawn_xp(at, 13).unwrap();
        let shared = Mutex::new(state);
        let writes = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for collector in [101, 102] {
                let shared = &shared;
                let writes = &writes;
                scope.spawn(move || {
                    let mut mobs = shared.lock().unwrap();
                    let _ = mobs
                        .collect_xp_committed(at, collector, |amount| {
                            assert_eq!(amount, 13);
                            writes.fetch_add(1, Ordering::SeqCst);
                            Ok(())
                        })
                        .unwrap();
                });
            }
        });
        assert_eq!(writes.load(Ordering::SeqCst), 1);
        assert!(shared.lock().unwrap().orbs.is_empty());
    }

    /// ADD-048 / #472: two players competing for the same world XP orbs,
    /// plus one failing persistence attempt, must together gain exactly the
    /// spawned orb total: nothing duplicated, nothing lost. The runtime
    /// holds the shared Mob mutex across the durable XP commit, so a second
    /// session can never claim an orb that another player is persisting.
    #[test]
    fn competing_xp_orb_contact_credits_the_spawned_total_exactly_once() {
        use crate::experience::Experience;
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::sync::Mutex;

        let at = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        let mut state = Mobs::default();
        let expected: u32 = [5u16, 7, 9]
            .into_iter()
            .map(|amount| {
                state.spawn_xp(at, amount).unwrap();
                u32::from(amount)
            })
            .sum();
        assert_eq!(expected, 21);
        let shared = Mutex::new(state);

        // A failed durable XP write credits nobody and keeps every orb.
        // The closure mirrors the runtime session: the player's XP object
        // is only replaced after the simulated save succeeds.
        let experience = Experience::default();
        let outcome = shared
            .lock()
            .unwrap()
            .collect_xp_committed(at, 101, |amount| {
                let mut next = experience;
                assert!(next.grant(amount));
                // The simulated disk write fails here, exactly where the
                // runtime calls Experience::save, so `experience` must
                // stay untouched and the orb must not be consumed.
                let _ = next;
                Err(io::Error::other("simulated XP save failure"))
            });
        assert!(outcome.is_err(), "the simulated save failure must surface");
        assert_eq!(experience.total, 0, "a refused commit must not credit XP");
        assert_eq!(
            shared.lock().unwrap().orbs.len(),
            3,
            "a failed save must not consume an orb"
        );

        // Two sessions then poll while both stand inside pickup range,
        // exactly as the runtime pickup loop does under one shared Mob
        // mutex. The combined XP of both players must equal the orb total.
        let credited = AtomicU32::new(0);
        let totals = std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for collector in [101i32, 102] {
                let shared = &shared;
                let credited = &credited;
                handles.push(scope.spawn(move || {
                    let mut experience = Experience::default();
                    loop {
                        let outcome = shared
                            .lock()
                            .unwrap()
                            .collect_xp_committed(at, collector, |amount| {
                                assert!(experience.grant(amount));
                                credited.fetch_add(amount, Ordering::SeqCst);
                                Ok(())
                            })
                            .unwrap();
                        if outcome.is_none() {
                            break;
                        }
                    }
                    experience.total
                }));
            }
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .sum::<u32>()
        });
        assert_eq!(
            totals, expected,
            "both players combined gained exactly the spawned orb total"
        );
        assert_eq!(
            credited.load(Ordering::SeqCst),
            expected,
            "every committed grant was counted once"
        );
        assert!(
            shared.lock().unwrap().orbs.is_empty(),
            "the last committed orb left the world"
        );
    }

    /// REG-194 / #830: exercise entity creation, ordinary far-player
    /// despawn, ID allocation and pool reclamation repeatedly without any
    /// real world saves or external Minecraft clients. This is a synthetic
    /// in-process regression, not a measurement of a populated live server.
    #[test]
    fn repeated_hostile_spawn_and_despawn_releases_all_entity_state() {
        let world = World::new();
        let at = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        let far = PlayerPosition { x: 512.5, ..at };
        let mut mobs = Mobs::default();
        let initial_id = mobs.next_id;
        let baseline_rss = reg194_linux_rss_kib();
        let mut peak_entities = 0usize;
        let mut peak_rss = baseline_rss;
        const ROUNDS: usize = 512;
        const PER_ROUND: usize = 32;
        for round in 0..ROUNDS {
            for index in 0..PER_ROUND {
                mobs.insert(
                    Kind::Creeper,
                    PlayerPosition {
                        x: at.x + (index % 8) as f64,
                        z: at.z + (index / 8) as f64,
                        ..at
                    },
                    false,
                );
            }
            peak_entities = peak_entities.max(mobs.entities.len());
            assert_eq!(
                mobs.entities.len(),
                PER_ROUND,
                "unexpected entity accumulation before round {round}"
            );
            // A valid player more than 128 blocks away triggers immediate
            // vanilla hostile despawn. Natural spawning is disabled in this
            // isolated default Mobs instance, so no unrelated spawns occur.
            let now = (round as u64 + 1) * 20;
            mobs.tick(now, &world, &[far]);
            assert!(
                mobs.entities.is_empty(),
                "retained hostile entities after round {round}"
            );
            assert!(mobs.arrows.is_empty());
            assert!(mobs.orbs.is_empty());
            if round % 32 == 31 {
                if let Some(rss) = reg194_linux_rss_kib() {
                    peak_rss = Some(peak_rss.unwrap_or(rss).max(rss));
                }
            }
        }
        assert_eq!(peak_entities, PER_ROUND);
        assert_eq!(
            mobs.next_id,
            initial_id + (ROUNDS * PER_ROUND) as i32,
            "EntityID allocator reused or skipped an ID during soak"
        );
        assert!(mobs.entities.is_empty());
        eprintln!(
            "REG-194 synthetic rounds={ROUNDS} created={} peak_entities={peak_entities} \
             process_rss_baseline_kib={baseline_rss:?} process_rss_peak_kib={peak_rss:?} \
             process_rss_end_kib={:?}; memory is observational, not a leak verdict",
            ROUNDS * PER_ROUND,
            reg194_linux_rss_kib()
        );
    }

    #[cfg(target_os = "linux")]
    fn reg194_linux_rss_kib() -> Option<u64> {
        std::fs::read_to_string("/proc/self/status")
            .ok()?
            .lines()
            .find(|line| line.starts_with("VmRSS:"))?
            .split_whitespace()
            .nth(1)?
            .parse()
            .ok()
    }

    #[cfg(not(target_os = "linux"))]
    fn reg194_linux_rss_kib() -> Option<u64> {
        None
    }

    #[test]
    fn melee_knockback_is_away_from_attacker_and_respects_hit_immunity() {
        let mut mobs = Mobs::default();
        let at = PlayerPosition {
            x: 0.5,
            y: 70.0,
            z: 0.5,
        };
        let attacker = PlayerPosition { x: -1.0, ..at };
        mobs.insert(Kind::Zombie, at, false);
        let id = mobs.next_id - 1;
        let attack = mobs.player_attack(id, attacker, None, 20).unwrap();
        let velocity = attack.events.iter().find(|event| event.id == 0x12).unwrap();
        assert_eq!(velocity.body.len(), 10);
        assert_eq!(&velocity.body[..4], &id.to_be_bytes());
        assert_eq!(
            i16::from_be_bytes(velocity.body[4..6].try_into().unwrap()),
            3200
        );
        assert_eq!(
            i16::from_be_bytes(velocity.body[6..8].try_into().unwrap()),
            3200
        );
        assert_eq!(
            i16::from_be_bytes(velocity.body[8..10].try_into().unwrap()),
            0
        );
        assert!(mobs.player_attack(id, attacker, None, 21).is_none());
        assert_eq!(mobs.entities[&id].knockback, [0.4, 0.4, 0.0]);
        let events = mobs.tick(21, &World::new(), &[]);
        assert!(mobs.entities[&id].position.x > at.x);
        assert!(events.iter().any(|event| event.id == 0x18));
    }

    /// NEXT-028 / #1011: an Enderman that warps away while still carrying
    /// melee knockback must arrive at the destination with zero velocity,
    /// exactly like vanilla Entity#teleportTo. The impulse taken before
    /// the warp may never be integrated from the new coordinates.
    #[test]
    fn next028_enderman_water_warp_clears_residual_knockback() {
        let mut world = World::new();
        for x in 0..32 {
            for z in 0..32 {
                world.import_block(x, 63, z, 1 << 4).unwrap();
            }
        }
        let mut mobs = Mobs::default();
        let at = PlayerPosition {
            x: 16.5,
            y: 64.0,
            z: 16.5,
        };
        mobs.insert(Kind::Enderman, at, false);
        let id = mobs.next_id - 1;
        mobs.player_attack(id, PlayerPosition { x: 15.5, ..at }, None, 20)
            .unwrap();
        assert_ne!(mobs.entities[&id].knockback, [0.0; 3], "hit lands impulse");

        // Water rises under the mob: it must warp away on this tick.
        world.import_block(16, 64, 16, 8 << 4).unwrap();
        let events = mobs.tick(41, &world, &[]);
        let warped = mobs.entities.get(&id).unwrap();
        let warped_position = warped.position;
        assert_ne!(warped_position, at, "water forces a warp");
        assert_eq!(
            warped.knockback, [0.0; 3],
            "warp must zero the pre-warp velocity at the destination"
        );
        assert!(
            events
                .iter()
                .any(|event| event.id == 0x18 && event.body[..4] == id.to_be_bytes()),
            "warp publishes an entity teleport"
        );

        // Later ticks from the destination: nothing moves — the old
        // impulse is gone and a neutral Enderman stands still.
        for tick in 42..=45 {
            mobs.tick(tick, &world, &[]);
            assert_eq!(
                mobs.entities.get(&id).unwrap().position,
                warped_position,
                "old knockback fired from the destination at tick {tick}"
            );
        }
    }

    #[test]
    fn knockback_sweeps_mob_hitbox_against_wall_without_tunnelling() {
        let mut world = World::new();
        world.import_block(1, 70, 0, 1 << 4).unwrap();
        let at = PlayerPosition {
            x: 0.5,
            y: 70.0,
            z: 0.5,
        };
        let attacker = PlayerPosition { x: -1.0, ..at };
        let mut mobs = Mobs::default();
        mobs.insert(Kind::Zombie, at, false);
        let id = mobs.next_id - 1;
        mobs.player_attack(id, attacker, None, 20).unwrap();
        let (half_width, height) = projectile_hitbox(&mobs.entities[&id]);
        assert_eq!((half_width, height), (0.3, 1.8));
        for tick in 21..=25 {
            mobs.tick(tick, &world, &[]);
            let position = mobs.entities[&id].position;
            // The wall begins at x=1.0: the zombie's right edge must
            // stop at that face, using its 1.7.10 half-width of 0.3.
            assert!(position.x <= 1.0 - half_width + 0.001, "tick {tick}");
            assert!(
                !physics::collides_sized(&world, &position, half_width, height),
                "zombie entered solid wall at tick {tick}"
            );
        }
        // The old 0.45 half-width stopped at x=0.55; the correct
        // 1.7.10 zombie reaches the wall without tunnelling through it.
        assert!(mobs.entities[&id].position.x > 0.6);
    }

    /// The per-tick `pushOutOfBlocks` safety net: a mob buried by a late
    /// world edit (piston head, command) must escape on the next tick and
    /// publish its teleport instead of freezing inside the stone.
    #[test]
    fn a_mob_buried_in_a_fresh_block_is_pushed_out_by_the_tick() {
        let mut world = World::new();
        let at = PlayerPosition {
            x: 0.5,
            y: 64.0,
            z: 0.5,
        };
        let mut mobs = Mobs::default();
        mobs.insert(Kind::Zombie, at, false);
        let id = mobs.next_id - 1;
        world.import_block(0, 64, 0, 1 << 4).unwrap();
        let events = mobs.tick(21, &world, &[]);
        let position = mobs.entities[&id].position;
        assert_ne!(position, at, "buried mob must be nudged, not frozen");
        assert!(
            !physics::collides(&world, &position),
            "push-out left the mob inside stone at {position:?}"
        );
        assert!(
            events
                .iter()
                .any(|event| event.id == 0x18 && event.body[..4] == id.to_be_bytes()),
            "push-out publishes an entity teleport"
        );
    }

    /// The curated /summon dataTag: the DataWatcher name pair (string 2,
    /// visibility byte 3) rides on the spawn packet, NoAI freezes every
    /// server AI decision while the mob stays damageable, and both tags
    /// survive the durable snapshot round trip.
    #[test]
    fn summon_data_tag_names_the_mob_and_noai_freezes_only_ai() {
        let world = World::new();
        let path = std::env::temp_dir().join(format!(
            "ir1710-summon-nbt-{}-{:?}.mobs.json",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_file(&path);
        let mut mobs = Mobs::load_or_new(&world, true, 2, &path).unwrap();
        // The prototype floor tops out at y=64; standing mobs walk on it.
        let at = PlayerPosition {
            x: 0.5,
            y: 64.0,
            z: 0.5,
        };
        let options = SummonOptions {
            custom_name: Some("Betsy".to_owned()),
            name_visible: true,
            no_ai: true,
            ..SummonOptions::default()
        };
        let packet = mobs.summon_command(&world, "Zombie", at, &options).unwrap();
        // Spawn packet carries string index 2 "Betsy" and byte index 3 = 1.
        let mut expected = Vec::new();
        expected.push((5 << 5) | 2);
        expected.push(5);
        expected.extend_from_slice(b"Betsy");
        expected.push(3);
        expected.push(1);
        assert!(
            packet.body.windows(expected.len()).any(|w| w == expected),
            "spawn packet missing the name DataWatcher pair"
        );

        // Control: an ordinary zombie across the watcher does close in, so
        // the NoAI assertions below cannot pass on a dead simulation setup.
        let control_at = PlayerPosition {
            x: 10.5,
            y: 64.0,
            z: 0.5,
        };
        mobs.summon_command(&world, "Zombie", control_at, &SummonOptions::default())
            .unwrap();
        let control_id = mobs.next_id - 1;
        let watcher = PlayerPosition {
            x: 5.5,
            y: 64.0,
            z: 0.5,
        };
        let id = mobs.next_id - 2;
        for tick in 21..=61 {
            let events = mobs.tick(tick, &world, &[watcher]);
            assert_eq!(mobs.entities[&id].position, at, "NoAI zombie wandered");
            assert!(
                !events
                    .iter()
                    .any(|event| event.id == 0x18 && event.body[..4] == id.to_be_bytes()),
                "NoAI zombie published movement at tick {tick}"
            );
        }
        assert!(
            mobs.entities[&control_id].position.x < 10.4,
            "control zombie never approached; the NoAI check would be vacuous"
        );
        // Still damageable: only AI is off, not the entity itself.
        assert!(
            mobs.damage_from_dispenser_arrow(id, 42).is_some(),
            "NoAI zombie took no damage"
        );
        assert!(
            mobs.entities[&id].health < 20,
            "NoAI zombie health unchanged"
        );

        // Durable across restart.
        let loaded = Mobs::load_or_new(&world, true, 2, &path).unwrap();
        let stored = &loaded.entities[&id];
        assert!(stored.no_ai);
        assert!(stored.name_visible);
        assert_eq!(stored.custom_name.text(), Some("Betsy"));
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn mob_motion_is_transient_across_snapshots() {
        let mut mobs = Mobs::default();
        let at = PlayerPosition {
            x: 0.5,
            y: 70.0,
            z: 0.5,
        };
        mobs.insert(Kind::Zombie, at, false);
        let id = mobs.next_id - 1;
        mobs.player_attack(id, PlayerPosition { x: -1.0, ..at }, None, 20)
            .unwrap();
        let json = serde_json::to_string(&mobs.entities[&id]).unwrap();
        assert!(!json.contains("knockback"));
        let restored: Mob = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.knockback, [0.0; 3]);
    }

    #[test]
    fn s07_every_materials_25_tool_types_inflict_correct_mob_melee_damage() {
        // The player-to-Mob path, not just damage_held(), must honor all
        // five crafting materials in Minecraft Java 1.7.10.
        for (material, sword, axe, pickaxe, shovel, hoe, bonus) in [
            ("wood", 268, 271, 270, 269, 290, 0),
            ("stone", 272, 275, 274, 273, 291, 1),
            ("iron", 267, 258, 257, 256, 292, 2),
            ("gold", 283, 286, 285, 284, 294, 0),
            ("diamond", 276, 279, 278, 277, 293, 3),
        ] {
            for (tool_type, id, expected) in [
                ("sword", sword, 4 + bonus),
                ("axe", axe, 3 + bonus),
                ("pickaxe", pickaxe, 2 + bonus),
                ("shovel", shovel, 1 + bonus),
                ("hoe", hoe, 1),
            ] {
                let player = PlayerPosition::default();
                let mut mobs = Mobs::default();
                mobs.insert(Kind::Enderman, player, false);
                let mob_id = mobs.next_id - 1;
                let original = mobs.entities[&mob_id].health;
                let weapon = Some(Stack {
                    id,
                    count: 1,
                    damage: 0,
                    nbt: None,
                });
                assert!(mobs.player_attack(mob_id, player, weapon, 20).is_some());
                assert_eq!(
                    mobs.entities[&mob_id].health,
                    original - expected,
                    "material={material} tool={tool_type} id={id}"
                );
                // Duplicate packets in the same invulnerability window do
                // not deal additional damage, regardless of material.
                assert!(mobs.player_attack(mob_id, player, weapon, 21).is_none());
                assert_eq!(mobs.entities[&mob_id].health, original - expected);
            }
        }
    }

    #[test]
    fn s07_legacy_tool_damage_matches_survival_tiers() {
        let equipped = |id| {
            Some(Stack {
                id,
                count: 1,
                damage: 0,
                nbt: None,
            })
        };
        for (id, damage) in [
            // All five sword materials.
            (268, 4),
            (272, 5),
            (267, 6),
            (276, 7),
            (283, 4),
            // Wood, stone, iron, diamond, gold axes.
            (271, 3),
            (275, 4),
            (258, 5),
            (279, 6),
            (286, 3),
            // Wood, stone, iron, diamond, gold pickaxes.
            (270, 2),
            (274, 3),
            (257, 4),
            (278, 5),
            (285, 2),
            // Shovels.
            (269, 1),
            (273, 2),
            (256, 3),
            (277, 4),
            (284, 1),
            // Hoes were not bonus-attack tools in Java 1.7.10.
            (290, 1),
            (291, 1),
            (292, 1),
            (293, 1),
            (294, 1),
            (265, 1), // An iron ingot is not an iron weapon.
        ] {
            assert_eq!(damage_held(equipped(id)), damage, "item ID {id}");
        }
        assert_eq!(damage_held(None), 1);
    }

    #[test]
    fn s07_iron_tool_melee_changes_mob_hp_and_sword_kill_spawns_loot_once() {
        let pos = PlayerPosition::default();
        let stack = |id| {
            Some(Stack {
                id,
                count: 1,
                damage: 0,
                nbt: None,
            })
        };
        let mut mobs = Mobs::default();
        let id = mobs.next_id;
        mobs.insert(Kind::Cow, pos, false);
        let original = mobs.entities[&id].health;
        assert!(original > 0);

        assert!(mobs.player_attack(id, pos, stack(257), 20).is_some());
        assert_eq!(mobs.entities[&id].health, original - 4);
        // One mob's 10-tick hit immunity blocks a duplicate packet.
        assert!(mobs.player_attack(id, pos, stack(267), 21).is_none());
        assert_eq!(mobs.entities[&id].health, original - 4);
        let fatal = mobs.player_attack(id, pos, stack(267), 30).unwrap();
        assert!(fatal.drop.is_some());
        assert!(!mobs.entities.contains_key(&id));
        assert!(mobs.player_attack(id, pos, stack(267), 40).is_none());
        assert_eq!(
            fatal.events.iter().filter(|event| event.id == 0x13).count(),
            1
        );
    }

    #[test]
    fn next031_killed_mob_is_absent_from_every_later_snapshot() {
        // Join and respawn replay both read spawn_events(). Once a Mob dies
        // (removed under the same mutex that guards attacks and snapshots),
        // no later snapshot and no further simulation tick may resurrect it.
        let pos = PlayerPosition::default();
        let mut mobs = Mobs::default();
        let id = mobs.next_id;
        mobs.insert(Kind::Chicken, pos, false);
        let sword = Some(Stack {
            id: 267,
            count: 1,
            damage: 0,
            nbt: None,
        });
        let fatal = mobs
            .player_attack(id, pos, sword, 20)
            .expect("an iron sword kills a 4 HP Chicken in one hit");
        assert!(fatal.events.iter().any(|event| event.id == 0x1a
            && event.body.len() == 5
            && event.body[..4] == id.to_be_bytes()
            && event.body[4] == 3));
        assert!(fatal.events.iter().any(|event| event.id == 0x13));

        let spawned_ids = |state: &Mobs| -> Vec<i32> {
            state
                .spawn_events()
                .filter(|event| event.id == 0x0f)
                .map(|event| {
                    let mut body = event.body.as_slice();
                    i32::try_from(legacy_protocol::read_varint(&mut body).unwrap()).unwrap()
                })
                .collect()
        };
        assert!(!spawned_ids(&mobs).contains(&id), "dead Mob in snapshot");

        // Continued simulation must not re-add the dead entity either.
        let world = World::new();
        for tick in 21..41 {
            mobs.tick_at_daytime(tick, 6000, &world, &[pos]);
        }
        assert!(
            !spawned_ids(&mobs).contains(&id),
            "dead Mob revived by tick"
        );
    }
    #[test]
    fn command_summon_in_flat_world_survives_restart_without_enabling_natural_spawns() {
        let world = World::new();
        let path = std::env::temp_dir().join(format!(
            "ir1710-summon-{}-{:?}.mobs.json",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_file(&path);
        let mut mobs = Mobs::load_or_new(&world, true, 2, &path).unwrap();
        assert!(!mobs.enabled);
        let at = PlayerPosition {
            x: 0.5,
            y: 90.0,
            z: 0.5,
        };
        let packet = mobs
            .summon_command(&world, "Cow", at, &SummonOptions::default())
            .unwrap();
        assert_eq!(packet.id, 0x0f);
        assert_eq!(mobs.entities.len(), 1);
        assert!(mobs
            .summon_command(&world, "minecraft:netherite", at, &SummonOptions::default())
            .is_err());
        let loaded = Mobs::load_or_new(&world, true, 2, &path).unwrap();
        assert_eq!(loaded.entities.len(), 1);
        assert!(!loaded.enabled);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn command_summon_accepts_the_vanilla_1_7_10_boss_names() {
        let world = World::new();
        let path = std::env::temp_dir().join(format!(
            "ir1710-summon-boss-{}-{:?}.mobs.json",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_file(&path);
        let mut mobs = Mobs::load_or_new(&world, true, 2, &path).unwrap();
        // Open air high above the flat prototype floor: the dragon hull
        // (4 x 8) and the Wither (0.9 x 3.5) must both clear terrain.
        let at = PlayerPosition {
            x: 0.5,
            y: 110.0,
            z: 0.5,
        };
        for (name, kind, type_id) in [
            ("EnderDragon", Kind::EnderDragon, 63u8),
            ("WitherBoss", Kind::Wither, 64),
        ] {
            let packet = mobs
                .summon_command(&world, name, at, &SummonOptions::default())
                .unwrap();
            assert_eq!(packet.id, 0x0f);
            // Spawn Mob body is [varint entity id][u8 type][extra]. Walk the
            // id varint, then read the type byte right behind it.
            let mut offset = 0usize;
            while packet.body[offset] & 0x80 != 0 {
                offset += 1;
                assert!(offset + 1 < packet.body.len(), "truncated id varint");
            }
            assert_eq!(packet.body[offset + 1], type_id, "Spawn Mob type byte");
            let mob = &mobs.entities[&(mobs.next_id - 1)];
            assert_eq!(mob.kind, kind);
            assert_eq!(mob.health, kind.health());
        }
        assert_eq!(mobs.entities.len(), 2);
        // 1.7.10 registers the Wither as "WitherBoss" (minecraft-data
        // data/pc/1.7 entities.json id 64); "Wither" is not a valid 1.7.10
        // /summon name and must stay rejected like other unknown names.
        assert!(mobs
            .summon_command(&world, "Wither", at, &SummonOptions::default())
            .is_err());
        assert_eq!(mobs.entities.len(), 2);

        // Both bosses persist with the ordinary snapshot: a restart restores
        // them with their species, so the dragon defeat / Wither kill state
        // machine keeps working across reloads.
        let loaded = Mobs::load_or_new(&world, true, 2, &path).unwrap();
        assert_eq!(loaded.entities.len(), 2);
        assert!(loaded
            .entities
            .values()
            .any(|mob| mob.kind == Kind::EnderDragon));
        assert!(loaded.entities.values().any(|mob| mob.kind == Kind::Wither));
        std::fs::remove_file(path).unwrap();

        // Peaceful keeps its documented rule for bosses too: they are not
        // peaceful-safe, so the summon is refused before any entity exists.
        let peaceful_path = std::env::temp_dir().join(format!(
            "ir1710-summon-boss-peaceful-{}-{:?}.mobs.json",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_file(&peaceful_path);
        let mut peaceful = Mobs::load_or_new(&world, true, 0, &peaceful_path).unwrap();
        assert!(peaceful
            .summon_command(&world, "WitherBoss", at, &SummonOptions::default())
            .is_err());
        assert!(peaceful
            .summon_command(&world, "EnderDragon", at, &SummonOptions::default())
            .is_err());
        assert!(peaceful.entities.is_empty());
        // Every summon was refused, so no snapshot file was ever written.
        let _ = std::fs::remove_file(peaceful_path);
    }

    #[test]
    fn natural_spawn_fluid_overlap_is_strict_and_safe_at_i32_limits() {
        // Touching either face of a water/lava block is not a collision.
        assert!(!block_overlaps_axis(4, 5.0, 7.0));
        assert!(!block_overlaps_axis(7, 5.0, 7.0));
        assert!(block_overlaps_axis(6, 5.0, 7.0));

        // Integer addition in the old fluid check panicked in debug builds
        // when a candidate hull reached the signed world-coordinate limit.
        let max = f64::from(i32::MAX);
        assert!(block_overlaps_axis(i32::MAX, max + 0.5, max + 1.5));
        assert!(!block_overlaps_axis(i32::MAX, max + 1.0, max + 2.0));
        let min = f64::from(i32::MIN);
        assert!(block_overlaps_axis(i32::MIN, min - 0.5, min + 0.5));
    }

    #[test]
    fn natural_spawn_hulls_use_species_heights() {
        for (kind, half_width, height) in [
            (Kind::Spider, 0.7, 0.9),
            (Kind::CaveSpider, 0.35, 0.5),
            (Kind::Chicken, 0.2, 0.7),
            (Kind::Pig, 0.45, 0.9),
            (Kind::Cow, 0.45, 1.3),
            (Kind::Sheep, 0.45, 1.3),
            (Kind::Horse, 0.7, 1.6),
            (Kind::Creeper, 0.3, 1.7),
            (Kind::Zombie, 0.3, 1.8),
            (Kind::ZombiePigman, 0.3, 1.8),
            (Kind::Blaze, 0.3, 1.8),
            (Kind::Villager, 0.3, 1.8),
            (Kind::Witch, 0.3, 1.95),
            (Kind::Skeleton, 0.3, 1.95),
            (Kind::Enderman, 0.3, 2.9),
            (Kind::IronGolem, 0.7, 2.9),
        ] {
            assert_eq!(
                natural_spawn_body_dimensions(kind, 1),
                (half_width, height),
                "{kind:?}"
            );
        }
        // Splitting mobs retain their size-dependent cubic hitboxes.
        assert_eq!(natural_spawn_body_dimensions(Kind::Slime, 4), (1.2, 2.4));
    }

    #[test]
    fn legacy_skeleton_height_prevents_false_pack_overlap() {
        let mut mobs = Mobs::default();
        let feet = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        mobs.insert(Kind::Skeleton, feet, false);
        // The 1.7.10 skeleton AABB ends at Y=66.95, not 67.0.
        let above = PlayerPosition { y: 66.96, ..feet };
        assert!(natural_spawn_entity_clearance(
            &mobs.entities,
            Kind::Chicken,
            above,
            1
        ));
        let overlapping = PlayerPosition { y: 66.94, ..feet };
        assert!(!natural_spawn_entity_clearance(
            &mobs.entities,
            Kind::Chicken,
            overlapping,
            1
        ));
    }

    #[test]
    fn natural_spawn_low_ceiling_allows_short_species_but_not_tall_animals() {
        let mut world = World::new();
        world.import_block(0, 64, 0, 2 << 4).unwrap();
        world.import_block(0, 66, 0, 1 << 4).unwrap();
        let feet = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        assert!(natural_spawn_body_ok(&world, Kind::Pig, feet, 1));
        assert!(natural_spawn_body_ok(&world, Kind::Chicken, feet, 1));
        assert!(natural_spawn_body_ok(&world, Kind::Spider, feet, 1));
        assert!(!natural_spawn_body_ok(&world, Kind::Cow, feet, 1));
        assert!(!natural_spawn_body_ok(&world, Kind::Horse, feet, 1));
    }

    #[test]
    fn natural_ghast_candidates_can_float_but_cannot_overlap_walls() {
        let mut world = World::new();
        let air = PlayerPosition {
            x: 0.5,
            y: 80.0,
            z: 0.5,
        };
        assert!(!physics::supported(&world, &air));
        assert!(natural_spawn_body_ok(&world, Kind::Ghast, air, 1));
        assert!(!natural_spawn_body_ok(&world, Kind::Skeleton, air, 1));
        world.import_block(2, 80, 0, 1 << 4).unwrap();
        assert!(!natural_spawn_body_ok(&world, Kind::Ghast, air, 1));
    }

    #[test]
    fn ghast_clearance_distinguishes_face_contact_from_volume_overlap() {
        let at = PlayerPosition {
            x: 0.0,
            y: 80.0,
            z: 0.0,
        };
        // A centered four-block-wide Ghast occupies [-2,2] on X and Z
        // and [78,82] on Y. The adjacent faces must not reject spawning.
        for (x, y, z) in [(2, 80, 0), (-3, 80, 0), (0, 82, 0), (0, 77, 0), (0, 80, 2)] {
            let mut world = World::new();
            world.import_block(x, y, z, 1 << 4).unwrap();
            assert!(
                ghast_has_clearance(&world, at),
                "face contact at ({x},{y},{z}) is not overlap"
            );
        }
        // Solid blocks in the actual hull, including its negative faces,
        // must still be rejected.
        for (x, y, z) in [(1, 80, 0), (-2, 80, 0), (0, 81, 0), (0, 78, 0), (0, 80, -2)] {
            let mut world = World::new();
            world.import_block(x, y, z, 1 << 4).unwrap();
            assert!(
                !ghast_has_clearance(&world, at),
                "solid block at ({x},{y},{z}) overlaps the Ghast"
            );
        }
        for (x, y, z, blocked) in [
            (2, 80, 0, false),
            (1, 80, 0, true),
            (0, 82, 0, false),
            (0, 81, 0, true),
        ] {
            let mut world = World::new();
            world.import_block(x, y, z, 8 << 4).unwrap();
            assert_eq!(
                ghast_has_clearance(&world, at),
                !blocked,
                "fluid at ({x},{y},{z})"
            );
        }
    }

    #[test]
    fn ghast_spawn_clearance_rejects_water_and_lava() {
        let at = PlayerPosition {
            x: 0.5,
            y: 80.0,
            z: 0.5,
        };
        for fluid in [8u16, 9, 10, 11] {
            let mut world = World::new();
            assert!(ghast_has_clearance(&world, at));
            world.import_block(1, 80, 0, fluid << 4).unwrap();
            assert!(
                !ghast_has_clearance(&world, at),
                "fluid {fluid} must block ghast spawning"
            );
            assert!(!natural_spawn_body_ok(&world, Kind::Ghast, at, 1));
        }
    }

    #[test]
    fn natural_land_mobs_reject_water_and_lava_in_their_body() {
        let at = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        for fluid in [8u16, 9, 10, 11] {
            for body_y in [65, 66] {
                let mut world = World::new();
                world.import_block(0, 64, 0, 1 << 4).unwrap();
                assert!(natural_spawn_body_ok(&world, Kind::Zombie, at, 1));
                assert!(natural_spawn_body_ok(&world, Kind::Cow, at, 1));
                world.import_block(0, body_y, 0, fluid << 4).unwrap();
                for kind in [Kind::Zombie, Kind::Cow, Kind::Slime] {
                    let size = if kind == Kind::Slime && body_y == 66 {
                        4
                    } else {
                        1
                    };
                    assert!(
                        !natural_spawn_body_ok(&world, kind, at, size),
                        "{kind:?} must not spawn in fluid {fluid} at y={body_y}"
                    );
                }
            }
            // The Enderman's third block is part of its spawn body too.
            let mut world = World::new();
            world.import_block(0, 64, 0, 1 << 4).unwrap();
            assert!(natural_spawn_body_ok(&world, Kind::Enderman, at, 1));
            world.import_block(0, 67, 0, fluid << 4).unwrap();
            assert!(!natural_spawn_body_ok(&world, Kind::Enderman, at, 1));
        }
    }

    #[test]
    fn wide_natural_mobs_reject_fluid_in_adjacent_body_columns() {
        let center = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        for fluid in [8u16, 9, 10, 11] {
            let mut world = World::new();
            world.import_block(0, 64, 0, 1 << 4).unwrap();
            for kind in [Kind::Spider, Kind::Horse, Kind::IronGolem] {
                assert!(natural_spawn_body_ok(&world, kind, center, 1));
            }
            world.import_block(1, 65, 0, fluid << 4).unwrap();
            // Wide mobs overlap x=1 even though their center is in x=0.
            for kind in [Kind::Spider, Kind::Horse, Kind::IronGolem] {
                assert!(!natural_spawn_body_ok(&world, kind, center, 1));
            }
            // A 0.6-wide zombie at the center does not overlap x=1.
            assert!(natural_spawn_body_ok(&world, Kind::Zombie, center, 1));
            let edge = PlayerPosition { x: 0.85, ..center };
            assert!(!natural_spawn_body_ok(&world, Kind::Cow, edge, 1));
        }

        // Negative coordinates and the Z axis use the same AABB logic.
        let mut world = World::new();
        world.import_block(-1, 64, -1, 1 << 4).unwrap();
        let negative = PlayerPosition {
            x: -0.5,
            y: 65.0,
            z: -0.5,
        };
        assert!(natural_spawn_body_ok(&world, Kind::Spider, negative, 1));
        world.import_block(-1, 65, 0, 9 << 4).unwrap();
        assert!(!natural_spawn_body_ok(&world, Kind::Spider, negative, 1));
    }

    #[test]
    fn natural_spawns_reject_overlapping_mobs_with_species_sized_aabbs() {
        let mut mobs = Mobs::default();
        let at = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        assert!(natural_spawn_entity_clearance(
            &mobs.entities,
            Kind::Zombie,
            at,
            1
        ));
        mobs.insert(Kind::Zombie, at, false);
        assert!(!natural_spawn_entity_clearance(
            &mobs.entities,
            Kind::Zombie,
            at,
            1
        ));
        // Touching faces are not overlapping bodies.
        assert!(natural_spawn_entity_clearance(
            &mobs.entities,
            Kind::Zombie,
            PlayerPosition { x: 1.5, ..at },
            1
        ));
        assert!(natural_spawn_entity_clearance(
            &mobs.entities,
            Kind::Zombie,
            PlayerPosition { y: 67.0, ..at },
            1
        ));
        assert!(!natural_spawn_entity_clearance(
            &mobs.entities,
            Kind::Zombie,
            PlayerPosition { y: 66.5, ..at },
            1
        ));
        // A zombie is 1.8 blocks tall, not 2.0. A candidate whose feet
        // exactly touch its head must not be rejected as overlapping.
        assert!(natural_spawn_entity_clearance(
            &mobs.entities,
            Kind::Creeper,
            PlayerPosition { y: 66.8, ..at },
            1
        ));
        assert!(!natural_spawn_entity_clearance(
            &mobs.entities,
            Kind::Creeper,
            PlayerPosition { y: 66.75, ..at },
            1
        ));

        mobs.insert_sized(Kind::Slime, PlayerPosition { x: 5.5, ..at }, false, 4);
        assert!(!natural_spawn_entity_clearance(
            &mobs.entities,
            Kind::Zombie,
            PlayerPosition { x: 6.5, ..at },
            1
        ));
        assert!(natural_spawn_entity_clearance(
            &mobs.entities,
            Kind::Zombie,
            PlayerPosition { x: 7.5, ..at },
            1
        ));

        // A ghast's stored Y is its center: Y=70 spans [68,72].
        mobs.insert(
            Kind::Ghast,
            PlayerPosition {
                x: 12.5,
                y: 70.0,
                ..at
            },
            false,
        );
        assert!(!natural_spawn_entity_clearance(
            &mobs.entities,
            Kind::Zombie,
            PlayerPosition {
                x: 12.5,
                y: 67.0,
                ..at
            },
            1
        ));
        assert!(natural_spawn_entity_clearance(
            &mobs.entities,
            Kind::Zombie,
            PlayerPosition {
                x: 12.5,
                y: 65.0,
                ..at
            },
            1
        ));
    }

    #[test]
    fn natural_mob_solid_clearance_uses_species_width_and_height() {
        let at = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        let mut world = World::new();
        world.import_block(0, 64, 0, 1 << 4).unwrap();
        for kind in [Kind::Zombie, Kind::Spider, Kind::Horse, Kind::Enderman] {
            assert!(natural_spawn_body_ok(&world, kind, at, 1));
        }
        // An adjacent solid wall misses a player's AABB but clips wide mobs.
        world.import_block(1, 65, 0, 1 << 4).unwrap();
        assert!(natural_spawn_body_ok(&world, Kind::Zombie, at, 1));
        for kind in [Kind::Spider, Kind::Horse, Kind::IronGolem] {
            assert!(!natural_spawn_body_ok(&world, kind, at, 1));
        }
        for kind in [Kind::Slime, Kind::MagmaCube] {
            assert!(natural_spawn_body_ok(&world, kind, at, 1));
            assert!(!natural_spawn_body_ok(&world, kind, at, 2));
            assert!(!natural_spawn_body_ok(&world, kind, at, 4));
        }

        // Tall Endermen must also reject a ceiling above a zombie's head.
        world.import_block(1, 65, 0, 0).unwrap();
        world.import_block(0, 67, 0, 1 << 4).unwrap();
        assert!(natural_spawn_body_ok(&world, Kind::Zombie, at, 1));
        assert!(!natural_spawn_body_ok(&world, Kind::Enderman, at, 1));

        // A half slab only collides when its shape intersects the actual body.
        world.import_block(0, 67, 0, 0).unwrap();
        world.import_block(1, 65, 0, 44 << 4).unwrap();
        assert!(!natural_spawn_body_ok(&world, Kind::Spider, at, 1));
        assert!(natural_spawn_body_ok(&world, Kind::Zombie, at, 1));
    }

    #[test]
    fn natural_slimes_and_magma_cubes_use_selected_size_for_fluid_clearance() {
        let at = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        for kind in [Kind::Slime, Kind::MagmaCube] {
            for fluid in [8u16, 9, 10, 11] {
                let mut world = World::new();
                world.import_block(0, 64, 0, 1 << 4).unwrap();
                for size in [1, 2, 4] {
                    assert!(natural_spawn_body_ok(&world, kind, at, size));
                }
                // Size 1 is 0.6 wide, while size 2 already reaches x=1.
                world.import_block(1, 65, 0, fluid << 4).unwrap();
                assert!(natural_spawn_body_ok(&world, kind, at, 1));
                assert!(!natural_spawn_body_ok(&world, kind, at, 2));
                assert!(!natural_spawn_body_ok(&world, kind, at, 4));

                let mut world = World::new();
                world.import_block(0, 64, 0, 1 << 4).unwrap();
                // Size 4 is 2.4 tall; size 1 and 2 do not reach y=67.
                world.import_block(0, 67, 0, fluid << 4).unwrap();
                assert!(natural_spawn_body_ok(&world, kind, at, 1));
                assert!(natural_spawn_body_ok(&world, kind, at, 2));
                assert!(!natural_spawn_body_ok(&world, kind, at, 4));
            }
        }
    }

    #[test]
    fn flying_mobs_move_without_a_ground_support_block() {
        let world = World::new();
        let from = PlayerPosition {
            x: 0.5,
            y: 80.0,
            z: 0.5,
        };
        let player = PlayerPosition {
            x: 36.5,
            y: 75.0,
            z: 0.5,
        };
        assert!(!physics::supported(&world, &from));
        let ghast = flying_step(&world, Kind::Ghast, from, player, 100).unwrap();
        assert!(ghast.x > from.x);
        assert!(ghast.y > from.y);
        let blaze = flying_step(&world, Kind::Blaze, from, player, 100).unwrap();
        assert!(blaze.x > from.x);
        assert!(blaze.y < from.y);
        assert!(flying_step(&world, Kind::Zombie, from, player, 100).is_none());
    }

    #[test]
    fn ghast_large_body_cannot_clip_through_a_block_or_ceiling() {
        let mut world = World::new();
        let from = PlayerPosition {
            x: 0.5,
            y: 80.0,
            z: 0.5,
        };
        let target = PlayerPosition {
            x: 36.5,
            y: 80.0,
            z: 0.5,
        };
        assert!(ghast_has_clearance(&world, from));
        world.import_block(2, 80, 0, 1 << 4).unwrap();
        assert!(!ghast_has_clearance(&world, from));
        assert!(flying_step(&world, Kind::Ghast, from, target, 20).is_none());
        // A blaze has a smaller collision envelope and still moves.
        assert!(flying_step(&world, Kind::Blaze, from, target, 20).is_some());
    }

    #[test]
    fn sheared_sheep_regrows_only_after_persisted_grass_consumption() {
        let mut world = World::new();
        world.import_block(0, 64, 0, 2 << 4).unwrap();
        let path = std::env::temp_dir().join(format!("ir1710-grazing-{}.irw", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut mobs = Mobs::default();
        let id = mobs.next_id;
        mobs.insert(
            Kind::Sheep,
            PlayerPosition {
                x: 0.5,
                y: 65.0,
                z: 0.5,
            },
            false,
        );
        mobs.entities.get_mut(&id).unwrap().sheared = true;
        let successful_tick = (2..50000u64)
            .step_by(2)
            .find(|tick| {
                hash(*tick ^ (id as u64).wrapping_mul(0x9e3779b97f4a7c15)).is_multiple_of(500)
            })
            .unwrap();
        // Before grazing, the wool stays sheared.
        assert!(mobs.entities.get(&id).unwrap().sheared);
        let changes = mobs.graze(&mut world, &path, successful_tick).unwrap();
        assert_eq!(changes.len(), 1);
        let metadata = changes[0].0.as_ref().unwrap();
        assert_eq!(metadata.id, 0x1c);
        assert_eq!(&metadata.body[..4], &id.to_be_bytes());
        assert_eq!(&metadata.body[4..], &[16, 0, 0x7f]);
        assert!(!mobs.entities.get(&id).unwrap().sheared);
        assert_eq!(world.get(0, 64, 0) >> 4, 3);
        assert!(mobs
            .graze(&mut world, &path, successful_tick)
            .unwrap()
            .is_empty());
        assert_eq!(World::load(&path).unwrap().get(0, 64, 0) >> 4, 3);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn mounted_pig_requires_saddle_and_horse_tames_on_server() {
        let mut mobs = Mobs {
            next_id: BASE_ID,
            ..Mobs::default()
        };
        let at = PlayerPosition::default();
        let pig = mobs.next_id;
        mobs.insert(Kind::Pig, at, false);
        assert!(mobs.use_mount(pig, 2, at).is_none());
        assert!(mobs.can_saddle(pig, at));
        assert_eq!(mobs.saddle(pig, at).unwrap().id, 0x1c);
        assert!(mobs.use_mount(pig, 2, at).is_some());
        assert_eq!(mobs.dismount(2).unwrap().id, 0x1b);
        let horse = mobs.next_id;
        mobs.insert(Kind::Horse, at, false);
        for _ in 0..3 {
            assert!(mobs.use_mount(horse, 3, at).is_some());
            mobs.dismount(3).unwrap();
        }
        assert!(mobs.can_saddle(horse, at));
    }

    /// REG-109 / #745: mount -> dismount -> remount cycles must keep the
    /// rider exactly on the mount's back, and neither a Shift-dismount nor
    /// a disconnect may leave a ghost rider behind. A stale rider would
    /// block every later mount (use_mount refuses while any mob claims the
    /// rider) and re-broadcast a bogus attach packet on rejoin.
    #[test]
    fn mount_dismount_cycles_track_the_mount_and_leave_no_ghost_rider() {
        let mut mobs = Mobs {
            next_id: BASE_ID,
            ..Mobs::default()
        };
        let at = PlayerPosition {
            x: 12.25,
            y: 64.0,
            z: -7.5,
        };
        let pig = mobs.next_id;
        mobs.insert(Kind::Pig, at, false);
        mobs.saddle(pig, at).unwrap();
        let attach = |entity: i32, mount: i32| {
            [
                entity.to_be_bytes().as_slice(),
                mount.to_be_bytes().as_ref(),
                &[0],
            ]
            .concat()
        };

        for cycle in 0..3 {
            assert!(mobs.use_mount(pig, 2, at).is_some(), "cycle {cycle}");
            assert!(mobs.is_riding(2));
            // The session pins the player to this position every movement
            // packet: the mount's exact x/z, 0.8 blocks above its feet.
            assert_eq!(
                mobs.rider_position(2),
                Some(PlayerPosition {
                    x: at.x,
                    y: at.y + 0.8,
                    z: at.z,
                })
            );
            // The join snapshot re-broadcasts the live attach (0x1b).
            let snapshots = mobs.tether_snapshots();
            assert_eq!(snapshots.len(), 1);
            assert_eq!(snapshots[0].id, 0x1b);
            assert_eq!(snapshots[0].body, attach(2, pig));
            // Shift-dismount: one detach and zero residue.
            let detach = mobs.dismount(2).unwrap();
            assert_eq!(detach.id, 0x1b);
            assert_eq!(detach.body, attach(2, -1));
            assert!(!mobs.is_riding(2));
            assert_eq!(mobs.rider_position(2), None);
            assert!(
                mobs.tether_snapshots().is_empty(),
                "no ghost rider survives cycle {cycle}"
            );
        }

        // A disconnect while riding releases exactly like Shift: one detach
        // packet, no ghost, and the next mount attempt succeeds.
        assert!(mobs.use_mount(pig, 2, at).is_some());
        let released = mobs.release_player(2);
        assert_eq!(released.len(), 1);
        assert_eq!(released[0].id, 0x1b);
        assert_eq!(released[0].body, attach(2, -1));
        assert!(!mobs.is_riding(2));
        assert!(mobs.tether_snapshots().is_empty());
        assert!(mobs.use_mount(pig, 2, at).is_some());
    }

    /// NEXT-025 / #1008: once the rider detaches, stale riding input must
    /// find no link. Steering from the former rider emits nothing and can
    /// never move the saddled animal (and an unrelated rider steering a
    /// mounted animal likewise does nothing); a later mount starts clean
    /// and steers again.
    #[test]
    fn next025_stale_steering_after_dismount_moves_nothing() {
        let mut world = World::new();
        for z in -9..=-7 {
            world.import_block(12, 63, z, 1 << 4).unwrap();
        }
        let mut mobs = Mobs {
            next_id: BASE_ID,
            ..Mobs::default()
        };
        let at = PlayerPosition {
            x: 12.25,
            y: 64.0,
            z: -7.5,
        };
        let pig = mobs.next_id;
        mobs.insert(Kind::Pig, at, false);
        mobs.saddle(pig, at).unwrap();

        // Seated, a forward press with a carrot-on-a-stick moves the mount.
        assert!(mobs.use_mount(pig, 2, at).is_some());
        assert_eq!(mobs.steer_rider(2, &world, 1.0, 0.0, true, 1).len(), 1);
        let stepped = mobs.entities.get(&pig).unwrap().position;
        assert!(stepped.z > at.z, "seated steering advances the mount");

        // A rider who never mounted cannot drive the seated animal either.
        assert!(mobs.steer_rider(9, &world, 1.0, 0.0, true, 2).is_empty());
        assert_eq!(mobs.entities.get(&pig).unwrap().position, stepped);

        // Shift-dismount, then the stale riding burst a lagging client
        // delivers: every packet finds no link and moves nothing.
        mobs.dismount(2).unwrap();
        for tick in 3..=12 {
            assert!(mobs.steer_rider(2, &world, 1.0, 0.0, true, tick).is_empty());
        }
        assert_eq!(mobs.entities.get(&pig).unwrap().position, stepped);

        // A fresh mount after the burst is clean and steers again.
        assert!(mobs.use_mount(pig, 2, at).is_some());
        assert_eq!(mobs.steer_rider(2, &world, 1.0, 0.0, true, 13).len(), 1);
        assert!(mobs.entities.get(&pig).unwrap().position.z > stepped.z);
    }

    /// Spider jockey rolls are a pure deterministic hash of the spawn
    /// attempt: the same value never flips its verdict, and a large sweep
    /// lands on Java 1.7.10's 1% rate (neither always-on nor always-off).
    #[test]
    fn spider_jockey_roll_is_deterministic_and_one_in_a_hundred() {
        for probe in 0..5_000u64 {
            assert_eq!(
                spider_jockey_roll(probe),
                spider_jockey_roll(probe),
                "the same roll value must never flip its jockey verdict"
            );
        }
        let hits = (0..100_000u64)
            .filter(|probe| spider_jockey_roll(*probe))
            .count();
        assert!(
            (800..=1_200).contains(&hits),
            "expected roughly a 1% jockey rate, observed {hits} per 100_000"
        );
        let small = (0..1_000u64)
            .filter(|probe| spider_jockey_roll(*probe))
            .count();
        assert!(
            (1..=25).contains(&small),
            "both verdicts must recur on short sweeps, observed {small}"
        );
    }

    /// The forced jockey path must emit exactly the vanilla packet order:
    /// adult spider spawn, then adult skeleton spawn at the same block,
    /// then the Attach Entities (0x1B) payload binding skeleton -> spider.
    #[test]
    fn forced_spider_jockey_spawns_spider_skeleton_then_attach() {
        let mut mobs = Mobs {
            next_id: BASE_ID,
            ..Mobs::default()
        };
        let at = PlayerPosition {
            x: 20.5,
            y: 64.0,
            z: -12.5,
        };
        let events = mobs.spawn_spider_jockey(at);
        assert_eq!(events.len(), 3);
        let spider = BASE_ID;
        let skeleton = BASE_ID + 1;
        let varint = |value: i32| {
            let mut encoded = Vec::new();
            write_varint(value as u32, &mut encoded);
            encoded
        };
        assert_eq!(events[0].id, 0x0f);
        assert!(events[0]
            .body
            .starts_with(&[varint(spider).as_slice(), &[Kind::Spider.protocol()]].concat()));
        assert_eq!(events[1].id, 0x0f);
        assert!(events[1]
            .body
            .starts_with(&[varint(skeleton).as_slice(), &[Kind::Skeleton.protocol()]].concat()));
        // 1.7.10 jockeys carry an ADULT skeleton: no child DataWatcher flag.
        assert!(!events[1].body.windows(2).any(|pair| pair == [12, 1]));
        // Attach Entities: passenger skeleton, vehicle spider, leash flag 0.
        assert_eq!(events[2].id, 0x1b);
        assert_eq!(
            events[2].body,
            [
                skeleton.to_be_bytes().as_slice(),
                spider.to_be_bytes().as_ref(),
                &[0],
            ]
            .concat()
        );
        let rider = mobs.entities.get(&skeleton).unwrap();
        assert_eq!(rider.kind, Kind::Skeleton);
        assert!(!rider.baby);
        assert_eq!(rider.mount, Some(spider));
        assert_eq!(rider.position, at);
        let steed = mobs.entities.get(&spider).unwrap();
        assert!(!steed.baby);
        // The passenger-side link leaves the mount-side `rider` field for
        // player animals, so the spider's own AI stays unsuppressed.
        assert_eq!(steed.rider, None);
        assert_eq!(steed.position, at);
        // A viewer who starts tracking the pair now must see the attach.
        let snapshots = mobs.tether_snapshots();
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].id, 0x1b);
        assert_eq!(snapshots[0].body, events[2].body);
    }

    /// Killing the spider detaches the jockey at the spider's last block:
    /// an explicit -1 attach plus a teleport so clients release the
    /// skeleton exactly where the mount fell, walking (and shooting) on.
    #[test]
    fn jockey_spider_death_leaves_the_skeleton_walking() {
        let mut mobs = Mobs {
            next_id: BASE_ID,
            ..Mobs::default()
        };
        let at = PlayerPosition {
            x: 4.5,
            y: 64.0,
            z: 4.5,
        };
        mobs.spawn_spider_jockey(at);
        let spider = BASE_ID;
        let skeleton = BASE_ID + 1;
        mobs.entities.get_mut(&spider).unwrap().health = 1;
        let death = mobs.player_attack(spider, at, None, 10).unwrap();
        assert!(death.drop.is_some(), "the spider died");
        assert!(!mobs.entities.contains_key(&spider));
        let rider = mobs
            .entities
            .get(&skeleton)
            .expect("the jockey survives its mount");
        assert_eq!(rider.mount, None);
        assert_eq!(
            rider.position, at,
            "the skeleton lands on the spider's block"
        );
        let detach = [
            skeleton.to_be_bytes().as_slice(),
            (-1i32).to_be_bytes().as_ref(),
            &[0],
        ]
        .concat();
        assert!(
            death
                .events
                .iter()
                .any(|event| event.id == 0x1b && event.body == detach),
            "clients must receive the -1 attach for the freed skeleton"
        );
        assert!(
            death.events.iter().any(|event| {
                event.id == 0x18 && event.body.starts_with(&skeleton.to_be_bytes())
            }),
            "the freed skeleton is teleported to the mount's last position"
        );
        assert!(
            mobs.tether_snapshots().is_empty(),
            "no ghost attach remains"
        );
    }

    /// Killing the skeleton rider leaves the spider exactly as it stood: the
    /// runtime link lived on the removed passenger, so nothing dangles and
    /// no attach is ever replayed for the dead jockey.
    #[test]
    fn jockey_skeleton_death_leaves_the_spider() {
        let mut mobs = Mobs {
            next_id: BASE_ID,
            ..Mobs::default()
        };
        let at = PlayerPosition {
            x: 4.5,
            y: 64.0,
            z: 4.5,
        };
        mobs.spawn_spider_jockey(at);
        let spider = BASE_ID;
        let skeleton = BASE_ID + 1;
        mobs.entities.get_mut(&skeleton).unwrap().health = 1;
        let death = mobs.player_attack(skeleton, at, None, 10).unwrap();
        assert!(death.drop.is_some(), "the skeleton died");
        assert!(!mobs.entities.contains_key(&skeleton));
        let steed = mobs
            .entities
            .get(&spider)
            .expect("the spider survives its rider");
        assert_eq!(steed.rider, None);
        assert_eq!(steed.health, Kind::Spider.health());
        assert!(
            mobs.tether_snapshots().is_empty(),
            "no ghost mount link replays after the rider dies"
        );
    }

    /// The passenger never integrates its own motion — not the approach,
    /// not the skeleton's close-range retreat — while the spider actively
    /// hunts, and the mounted skeleton still shoots arrows from the back
    /// (Java 1.7.10). A hit absorbed while riding cannot slide it off.
    #[test]
    fn mounted_jockey_skeleton_still_shoots_but_never_moves() {
        let world = World::new();
        let from = PlayerPosition {
            x: 0.5,
            y: 64.0,
            z: 0.5,
        };
        let player = PlayerPosition { x: 8.5, ..from };
        // Control: this exact setup really does move an unmounted skeleton
        // (it closes distance from 8.5 blocks), so the frozen-jockey
        // assertions below cannot pass vacuously.
        let mut alone = Mobs::default();
        alone.insert(Kind::Skeleton, from, false);
        alone.last_tick = 11_998;
        alone.tick(12_002, &world, &[player]);
        assert!(
            alone.entities[&0].position.x > from.x,
            "the control skeleton must prove this setup moves skeletons"
        );
        let mut mobs = Mobs {
            next_id: BASE_ID,
            ..Mobs::default()
        };
        mobs.spawn_spider_jockey(from);
        let spider = BASE_ID;
        let skeleton = BASE_ID + 1;
        mobs.last_tick = 11_998;
        let events = mobs.tick(12_002, &world, &[player]);
        mobs.tick(12_004, &world, &[player]);
        assert_eq!(
            mobs.entities[&skeleton].position, from,
            "a mounted passenger never integrates its own movement"
        );
        assert!(
            mobs.entities[&spider].position.x > from.x,
            "the spider keeps hunting with its passenger aboard"
        );
        // The 1.7.10 jockey skeleton keeps its bow: an arrow Spawn Object
        // (Protocol 5 0x0E, with a 10-byte trailer) must appear among this
        // tick's events.
        assert!(
            events.iter().any(|event| event.id == 0x0e),
            "the mounted skeleton must shoot arrows"
        );
        // A hit absorbed while riding must not slide the passenger off.
        mobs.entities.get_mut(&skeleton).unwrap().knockback = [1.0, 0.0, 0.0];
        mobs.tick(12_006, &world, &[player]);
        assert_eq!(mobs.entities[&skeleton].position, from);
        assert_eq!(mobs.entities[&skeleton].knockback, [0.0; 3]);
    }

    /// Entities persist individually and the mount link is runtime-only
    /// (documented un-jockey semantics): after a snapshot save/reload the
    /// spider and skeleton both exist, but neither carries a link.
    #[test]
    fn jockey_link_does_not_survive_a_restart() {
        let world = World::natural(4_711);
        let path = std::env::temp_dir().join(format!(
            "industrialrust-jockey-{}-{:?}.mobs.json",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_file(&path);
        let mut mobs = Mobs::load_or_new(&world, true, 2, &path).unwrap();
        let at = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        mobs.spawn_spider_jockey(at);
        assert_eq!(
            mobs.entities
                .values()
                .filter(|mob| mob.kind == Kind::Skeleton && mob.mount == Some(BASE_ID))
                .count(),
            1
        );
        mobs.save(&world).unwrap();
        let reloaded = Mobs::load_or_new(&world, true, 2, &path).unwrap();
        assert_eq!(reloaded.entities.len(), 2);
        assert_eq!(
            reloaded
                .entities
                .values()
                .filter(|mob| mob.kind == Kind::Skeleton && !mob.baby)
                .count(),
            1
        );
        assert_eq!(
            reloaded
                .entities
                .values()
                .filter(|mob| mob.kind == Kind::Spider && !mob.baby)
                .count(),
            1
        );
        assert!(reloaded
            .entities
            .values()
            .all(|mob| mob.mount.is_none() && mob.rider.is_none()));
        assert!(reloaded.tether_snapshots().is_empty());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn leash_cannot_attach_to_hostile_or_duplicate_animal() {
        let mut mobs = Mobs {
            next_id: BASE_ID,
            ..Mobs::default()
        };
        let at = PlayerPosition::default();
        let cow = mobs.next_id;
        mobs.insert(Kind::Cow, at, false);
        let zombie = mobs.next_id;
        mobs.insert(Kind::Zombie, at, false);
        assert!(!mobs.can_leash(zombie, 1, at));
        assert_eq!(mobs.leash(cow, 1, at).unwrap().id, 0x1b);
        assert!(!mobs.can_leash(cow, 1, at));
        let tied = mobs.tie_fence(1, [0, 64, 0]);
        assert_eq!(tied.len(), 2);
        assert_eq!(mobs.untie_fence([0, 64, 0]).len(), 2);
    }

    #[test]
    fn wolf_tames_with_bone_binds_owner_uuid_and_owner_sits_it() {
        let mut mobs = Mobs {
            next_id: BASE_ID,
            ..Mobs::default()
        };
        let at = PlayerPosition::default();
        let wolf = mobs.next_id;
        let spawn = mobs.insert(Kind::Wolf, at, false);
        assert_eq!(spawn.id, 0x0f);
        // The spawn packet writes the entity ID as a varint: 500_000 encodes
        // in three bytes, so the wire type follows at body[3].
        assert_eq!(spawn.body[3], 95, "Protocol 5 wolf wire type 95");
        assert!(mobs.can_tame(wolf));
        let owner = "0d5a1c2b-3333-4444-8888-555555555555";
        let events = mobs.tame(wolf, owner).expect("a bone tames the wolf");
        assert_eq!(events[0].id, 0x1a); // entity effect 7: taming hearts
        assert_eq!(events[0].body[4], 7);
        let metadata = events
            .iter()
            .find(|event| {
                event.id == 0x1c && event.body[..4] == wolf.to_be_bytes() && event.body[4] == 16
            })
            .expect("wolf byte 16 / int 19 / string 20 update");
        assert_eq!(metadata.body[5] & 0x02, 0x02, "tamed bit in byte 16");
        assert_eq!(metadata.body[5] & 0x10, 0, "the wolf stands after taming");
        assert!(metadata
            .body
            .windows(owner.len())
            .any(|window| window == owner.as_bytes()));
        let stored = &mobs.entities[&wolf];
        assert!(stored.tamed);
        assert_eq!(stored.owner_uuid(), Some(owner));
        assert_eq!(stored.health, 20, "taming restores full 1.7.10 wolf HP");
        // Sit is owner-only and toggles the synced 0x10 bit.
        assert!(mobs.pet_sit_toggle(wolf, "not-the-owner").is_none());
        assert!(!mobs.entities[&wolf].sitting);
        let sit = mobs.pet_sit_toggle(wolf, owner).unwrap();
        assert_eq!(sit.id, 0x1c);
        assert_eq!(sit.body[5] & 0x10, 0x10);
        assert!(mobs.entities[&wolf].sitting);
        assert!(mobs.pet_sit_toggle(wolf, owner).is_some());
        assert!(!mobs.entities[&wolf].sitting);
        // A tamed wolf cannot be re-bound to another owner.
        assert!(mobs.tame(wolf, "someone-else").is_none());
    }

    #[test]
    fn tamed_wolf_owner_health_and_collar_survive_snapshot_restart() {
        let mut mobs = Mobs {
            next_id: BASE_ID,
            ..Mobs::default()
        };
        let wolf = mobs.next_id;
        mobs.insert(Kind::Wolf, PlayerPosition::default(), false);
        let owner = "aa11bb22-ccdd-3344-5566-778899001122";
        mobs.tame(wolf, owner).unwrap();
        mobs.entities.get_mut(&wolf).unwrap().health = 13; // wounded
        mobs.entities.get_mut(&wolf).unwrap().collar = 5;
        mobs.pet_sit_toggle(wolf, owner).unwrap();
        let restored: Mobs = serde_json::from_slice(&serde_json::to_vec(&mobs).unwrap()).unwrap();
        let wolf = &restored.entities[&wolf];
        assert_eq!(wolf.owner_uuid(), Some(owner), "帰属は再起動を跨ぐ");
        assert_eq!(wolf.health, 13, "負傷状態は永続化する");
        assert_eq!(wolf.collar, 5, "首輪の色は永続化する");
        assert!(wolf.sitting, "座り状態は永続化する");
    }

    #[test]
    fn tamed_wolf_follows_owner_until_sitting_and_ignores_despawn_culls() {
        let mut world = World::new();
        for x in 0..=12 {
            world.import_block(x, 64, 0, 1u16 << 4).unwrap();
        }
        let mut mobs = Mobs {
            next_id: BASE_ID,
            ..Mobs::default()
        };
        let origin = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        let wolf = mobs.next_id;
        mobs.insert(Kind::Wolf, origin, false);
        let owner = "11111111-2222-3333-4444-555555555555";
        mobs.tame(wolf, owner).unwrap();
        // The owner stands ten blocks east and no player enters the ordinary
        // 12-block animal scan: the session registry still drives following.
        mobs.note_owner(
            owner,
            PlayerPosition {
                x: 10.5,
                y: 65.0,
                z: 0.5,
            },
        );
        mobs.last_tick = 0;
        let events = mobs.tick(1, &world, &[]);
        assert!(
            mobs.entities[&wolf].position.x > origin.x,
            "walk towards owner"
        );
        assert!(events.iter().any(|event| event.id == 0x18));
        // Sitting stops the follow completely.
        mobs.pet_sit_toggle(wolf, owner).unwrap();
        let sat = mobs.entities[&wolf].position;
        for t in 2..=41 {
            mobs.last_tick = t - 1;
            mobs.tick(t, &world, &[]);
        }
        assert_eq!(mobs.entities[&wolf].position, sat, "sitting holds position");
        mobs.pet_sit_toggle(wolf, owner).unwrap();
        // Far from every online player for over 600 ticks: the tamed wolf is
        // never distance-culled.
        for t in 42..=700 {
            mobs.last_tick = t - 1;
            mobs.tick(
                t,
                &world,
                &[PlayerPosition {
                    x: 500.5,
                    y: 65.0,
                    z: 0.5,
                }],
            );
        }
        assert!(mobs.entities.contains_key(&wolf), "tamed wolf persists");
        // And it keeps walking toward the registry position when not sitting.
        assert!(mobs.entities[&wolf].position.x > sat.x);
    }

    #[test]
    fn owner_punch_orders_tamed_wolves_to_bite_the_same_victim() {
        let mut world = World::new();
        for x in 0..=4 {
            world.import_block(x, 64, 0, 1u16 << 4).unwrap();
        }
        let mut mobs = Mobs {
            next_id: BASE_ID,
            ..Mobs::default()
        };
        let origin = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        let wolf = mobs.next_id;
        mobs.insert(Kind::Wolf, origin, false);
        let zombie = mobs.next_id;
        mobs.insert(
            Kind::Zombie,
            PlayerPosition {
                x: 3.5,
                y: 65.0,
                z: 0.5,
            },
            false,
        );
        let owner = "66666666-7777-8888-9999-aaaaaaaaaaaa";
        mobs.tame(wolf, owner).unwrap();
        mobs.note_owner(owner, origin);
        let sword = Some(Stack {
            id: 267,
            count: 1,
            damage: 0,
            nbt: None,
        });
        assert!(mobs.player_attack(zombie, origin, sword, 1).is_some());
        mobs.order_wolves(owner, zombie);
        assert_eq!(mobs.entities[&wolf].attack_target, Some(zombie));
        for t in 2..=60 {
            mobs.last_tick = t - 1;
            mobs.tick(t, &world, &[origin]);
        }
        assert_ne!(mobs.entities[&wolf].bite_tick, 0, "the wolf bit its victim");
        let hurt = mobs
            .entities
            .get(&zombie)
            .is_none_or(|zombie| zombie.health < 20);
        assert!(hurt, "the ordered wolf damages the owner's victim");
        // A command naming an absent entity is a no-op that cannot wedge the
        // AI: the stale target clears on the next simulated tick.
        mobs.entities.get_mut(&wolf).unwrap().attack_target = Some(999_999);
        mobs.last_tick = 60;
        mobs.tick(61, &world, &[origin]);
        assert_eq!(
            mobs.entities[&wolf].attack_target, None,
            "a vanished victim clears the command"
        );
    }

    #[test]
    fn tamed_wolf_eats_meat_to_heal_and_wild_wolves_refuse_love() {
        let mut mobs = Mobs {
            next_id: BASE_ID,
            ..Mobs::default()
        };
        let at = PlayerPosition::default();
        let wolf = mobs.next_id;
        mobs.insert(Kind::Wolf, at, false);
        let owner = "bbbbbbbb-cccc-dddd-eeee-ffffffffffff";
        mobs.tame(wolf, owner).unwrap();
        mobs.entities.get_mut(&wolf).unwrap().health = 10;
        let beef = Some(Stack {
            id: 363,
            count: 1,
            damage: 0,
            nbt: None,
        });
        let events = mobs
            .feed(wolf, at, beef, 100)
            .expect("meat heals a wounded tamed wolf");
        assert_eq!(mobs.entities[&wolf].health, 14, "+4 HP per 1.7.10 bite");
        assert!(events.iter().any(|event| event.id == 0x1c));
        // Untamed wolves never enter love mode from meat.
        let wild = mobs.next_id;
        mobs.insert(Kind::Wolf, at, false);
        assert!(mobs.feed(wild, at, beef, 200).is_none());
        assert_eq!(mobs.entities[&wild].love_until, 0);
    }

    #[test]
    fn ocelot_tames_with_fish_binds_owner_uuid_and_sits_on_command() {
        let mut mobs = Mobs {
            next_id: BASE_ID,
            ..Mobs::default()
        };
        let at = PlayerPosition::default();
        let ocelot = mobs.next_id;
        let spawn = mobs.insert(Kind::Ocelot, at, false);
        // Spawn writes the entity ID as a varint: 500_000 is three bytes, so
        // the Protocol 5 ocelot wire type follows at body[3].
        assert_eq!(spawn.body[3], 98, "Protocol 5 ocelot wire type 98");
        assert!(mobs.can_tame(ocelot));
        // Species-specific taming item: a bone cannot bind an ocelot.
        assert!(!mobs.can_tame_with(ocelot, 352));
        assert!(mobs.can_tame_with(ocelot, 349));
        let owner = "22222222-3333-4444-5555-666666666666";
        let events = mobs.tame(ocelot, owner).expect("fish tames the ocelot");
        assert_eq!(events[0].id, 0x1a); // entity effect 7: taming hearts
        let md = events
            .iter()
            .find(|event| {
                event.id == 0x1c && event.body[..4] == ocelot.to_be_bytes() && event.body[4] == 16
            })
            .expect("ocelot byte 16 / string 19 update");
        assert_eq!(md.body[5] & 0x04, 0x04, "tamed bit 0x04 in ocelot byte 16");
        assert_eq!(md.body[5] & 0x02, 0, "not sitting right after taming");
        assert!(md
            .body
            .windows(owner.len())
            .any(|window| window == owner.as_bytes()));
        let stored = &mobs.entities[&ocelot];
        assert_eq!(stored.owner_uuid(), Some(owner));
        assert_eq!(stored.health, 10, "1.7.10 ocelot full HP is 10");
        // Sitting is owner-only, then syncs the 0x02 bit to all trackers.
        assert!(mobs
            .pet_sit_toggle(ocelot, "00000000-0000-4000-8000-000000000000")
            .is_none());
        let sit = mobs.pet_sit_toggle(ocelot, owner).unwrap();
        assert_eq!(sit.id, 0x1c);
        assert_eq!(sit.body[5] & 0x02, 0x02, "sitting bit set");
        assert_eq!(sit.body[5] & 0x04, 0x04, "still tamed while sitting");
        assert!(mobs.entities[&ocelot].sitting);
    }

    #[test]
    fn tamed_ocelot_owner_and_posture_survive_snapshot_restart() {
        let mut mobs = Mobs {
            next_id: BASE_ID,
            ..Mobs::default()
        };
        let ocelot = mobs.next_id;
        mobs.insert(Kind::Ocelot, PlayerPosition::default(), false);
        let owner = "77777777-8888-9999-aaaa-bbbbbbbbbbbb";
        mobs.tame(ocelot, owner).unwrap();
        mobs.entities.get_mut(&ocelot).unwrap().health = 6;
        mobs.pet_sit_toggle(ocelot, owner).unwrap();
        let restored: Mobs = serde_json::from_slice(&serde_json::to_vec(&mobs).unwrap()).unwrap();
        let cat = &restored.entities[&ocelot];
        assert_eq!(cat.owner_uuid(), Some(owner), "帰属は再起動を跨ぐ");
        assert!(cat.sitting, "座り状態は永続化する");
        assert_eq!(cat.health, 6, "負傷状態は永続化する");
    }

    #[test]
    fn tamed_ocelot_follows_owner_until_sitting() {
        let mut world = World::new();
        for x in 0..=12 {
            world.import_block(x, 64, 0, 1u16 << 4).unwrap();
        }
        let mut mobs = Mobs {
            next_id: BASE_ID,
            ..Mobs::default()
        };
        let origin = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        let ocelot = mobs.next_id;
        mobs.insert(Kind::Ocelot, origin, false);
        let owner = "cccccccc-dddd-eeee-ffff-000000000000";
        mobs.tame(ocelot, owner).unwrap();
        mobs.note_owner(
            owner,
            PlayerPosition {
                x: 10.5,
                y: 65.0,
                z: 0.5,
            },
        );
        mobs.last_tick = 0;
        let events = mobs.tick(1, &world, &[]);
        assert!(
            mobs.entities[&ocelot].position.x > origin.x,
            "the cat walks toward its owner"
        );
        assert!(events.iter().any(|event| event.id == 0x18));
        mobs.pet_sit_toggle(ocelot, owner).unwrap();
        let sat = mobs.entities[&ocelot].position;
        for t in 2..=41 {
            mobs.last_tick = t - 1;
            mobs.tick(t, &world, &[]);
        }
        assert_eq!(
            mobs.entities[&ocelot].position, sat,
            "sitting cat holds position"
        );
    }

    #[test]
    fn dungeon_spawner_creates_bounded_mobs_and_remembers_cooldown() {
        let seed = 42;
        let mut world = World::expanded(seed, crate::dimensions::Dimension::Overworld);
        let (x, y, z) = crate::worldgen::dungeon_spawner_in_cell(seed, 0, 0);
        // A controlled platform supplies four valid spawn attempts without
        // changing the generated spawner itself.
        for dx in -4..=4 {
            for dz in -4..=4 {
                for (height, block) in [(y - 1, 1 << 4), (y, 0), (y + 1, 0)] {
                    world.import_block(x + dx, height, z + dz, block).unwrap();
                }
            }
        }
        world.import_block(x, y, z, 52 << 4).unwrap();
        let player = PlayerPosition {
            x: f64::from(x) + 0.5,
            y: f64::from(y) + 2.0,
            z: f64::from(z) + 0.5,
        };
        let mut mobs = Mobs::new_with_difficulty(&world, true, 2);
        // Simulate a heavily explored server: old cooldown slots must not
        // permanently suppress active spawners after reaching the size cap.
        for i in 0..512 {
            mobs.spawner_next_tick.insert(format!("{i},64,{i}"), 0);
        }
        let mut events = Vec::new();
        mobs.spawn_from_spawners(20, &world, &[player], &mut events);
        assert_eq!(events.len(), 1);
        assert_eq!(mobs.spawner_next_tick.len(), 512);
        assert!(mobs.spawner_next_tick.contains_key(&format!("{x},{y},{z}")));
        let mut second = Vec::new();
        mobs.spawn_from_spawners(40, &world, &[player], &mut second);
        assert!(second.is_empty());
        let restored: Mobs = serde_json::from_slice(&serde_json::to_vec(&mobs).unwrap()).unwrap();
        assert_eq!(restored.spawner_next_tick, mobs.spawner_next_tick);
        world.import_block(x, y, z, 0).unwrap();
        mobs.spawn_from_spawners(10_000, &world, &[player], &mut second);
        assert!(second.is_empty());
    }

    fn flat_spawner_platform(world: &mut World, x: i32, y: i32, z: i32) {
        for dx in -4..=4 {
            for dz in -4..=4 {
                for (height, block) in [(y - 1, 1 << 4), (y, 0), (y + 1, 0)] {
                    world.import_block(x + dx, height, z + dz, block).unwrap();
                }
            }
        }
        world.import_block(x, y, z, 52 << 4).unwrap();
    }

    #[test]
    fn imported_spawner_override_spawns_saved_species_and_parameters() {
        let seed = 42;
        let mut world = World::expanded(seed, crate::dimensions::Dimension::Overworld);
        let (x, y, z) = crate::worldgen::dungeon_spawner_in_cell(seed, 0, 0);
        flat_spawner_platform(&mut world, x, y, z);
        let player = PlayerPosition {
            x: f64::from(x) + 0.5,
            y: f64::from(y) + 2.0,
            z: f64::from(z) + 0.5,
        };
        // Flip the species away from the derived dungeon default so the
        // override is observable in the spawned mob.
        let species = if dungeon_spawner_entity_id(x, y, z) == "CaveSpider" {
            "Zombie"
        } else {
            "CaveSpider"
        };
        let expected = match species {
            "Zombie" => Kind::Zombie,
            _ => Kind::CaveSpider,
        };
        let spec = SpawnerSpec {
            entity_id: species.to_owned(),
            delay: 7,
            min_spawn_delay: 100,
            max_spawn_delay: 400,
            spawn_count: 1,
            max_nearby_entities: 3,
            required_player_range: 8,
            spawn_range: 2,
        };
        let mut mobs = Mobs::new_with_difficulty(&world, true, 2);
        mobs.set_spawner_spec((x, y, z), spec.clone()).unwrap();
        let mut events = Vec::new();
        mobs.spawn_from_spawners(20, &world, &[player], &mut events);
        assert_eq!(events.len(), 1);
        assert_eq!(mobs.entities.values().next().unwrap().kind, expected);
        let cooldown = mobs.spawner_next_tick[&format!("{x},{y},{z}")];
        assert!(
            (120..=420).contains(&cooldown),
            "override delay window applies"
        );

        // The preserved RequiredPlayerRange tightens activation: a player the
        // engine would still see (12 blocks) no longer trips this spawner.
        let far = PlayerPosition {
            x: f64::from(x) + 12.0,
            y: f64::from(y),
            z: f64::from(z) + 0.5,
        };
        let mut idle = Mobs::new_with_difficulty(&world, true, 2);
        idle.set_spawner_spec((x, y, z), spec.clone()).unwrap();
        let mut far_events = Vec::new();
        idle.spawn_from_spawners(20, &world, &[far], &mut far_events);
        assert!(far_events.is_empty());
        assert!(idle.spawner_next_tick.is_empty());

        // Vanilla SpawnCount is honoured per activation.
        let mut swarm = Mobs::new_with_difficulty(&world, true, 2);
        swarm
            .set_spawner_spec(
                (x, y, z),
                SpawnerSpec {
                    spawn_count: 16,
                    max_nearby_entities: 6,
                    ..spec.clone()
                },
            )
            .unwrap();
        let mut many = Vec::new();
        swarm.spawn_from_spawners(20, &world, &[player], &mut many);
        // Deterministic rolls at this fixed seed: an override may release more
        // than one mob per activation, unlike the derived one-per-second path.
        assert!(
            (2..=6).contains(&many.len()),
            "spawn count 16 with cap 6 gave {}",
            many.len()
        );

        // Snapshot round-trip keeps the override, and a pre-feature snapshot
        // without the field still loads.
        let restored: Mobs = serde_json::from_slice(&serde_json::to_vec(&mobs).unwrap()).unwrap();
        assert_eq!(restored.spawner_spec((x, y, z)), Some(&spec));
        let mut legacy = serde_json::to_value(&mobs).unwrap();
        legacy
            .as_object_mut()
            .unwrap()
            .remove("spawner_specs")
            .unwrap();
        let legacy: Mobs = serde_json::from_value(legacy).unwrap();
        assert!(legacy.spawner_specs.is_empty());
    }
    #[test]
    fn dungeon_spawner_catches_up_twenty_tick_boundary_without_duplicate_spawn() {
        let seed = 42;
        let mut world = World::expanded(seed, crate::dimensions::Dimension::Overworld);
        let (x, y, z) = crate::worldgen::dungeon_spawner_in_cell(seed, 0, 0);
        for dx in -4..=4 {
            for dz in -4..=4 {
                for (height, block) in [(y - 1, 1 << 4), (y, 0), (y + 1, 0)] {
                    world.import_block(x + dx, height, z + dz, block).unwrap();
                }
            }
        }
        world.import_block(x, y, z, 52 << 4).unwrap();
        let player = PlayerPosition {
            x: f64::from(x) + 0.5,
            y: f64::from(y) + 2.0,
            z: f64::from(z) + 0.5,
        };
        let mut mobs = Mobs::new_with_difficulty(&world, true, 2);
        mobs.set_natural_spawning(false);
        let key = format!("{x},{y},{z}");

        // The server is polled at 19 and 21, never at the actual 20-tick
        // spawner boundary. The bounded catch-up must still activate it.
        assert!(mobs.tick(19, &world, &[player]).is_empty());
        assert!(!mobs.spawner_next_tick.contains_key(&key));
        let events = mobs.tick(21, &world, &[player]);
        assert_eq!(events.iter().filter(|event| event.id == 0x0f).count(), 1);
        assert_eq!(mobs.entities.len(), 1);
        let cooldown = mobs.spawner_next_tick[&key];
        assert!(cooldown > 21);

        // Repeated session polling at the same tick must not rerun a spawner.
        assert!(mobs.tick(21, &world, &[player]).is_empty());
        assert_eq!(mobs.entities.len(), 1);
        assert_eq!(mobs.spawner_next_tick[&key], cooldown);
    }

    #[test]
    fn living_health_metadata_is_shared_on_spawn_and_after_damage() {
        let mut mobs = Mobs::default();
        let at = PlayerPosition::default();
        let spawn = mobs.insert(Kind::Cow, at, false);
        let id = mobs.next_id - 1;
        assert_eq!(spawn.id, 0x0f);
        assert!(spawn.body.ends_with(&[0x66, 0x41, 0x20, 0, 0, 0x7f]));
        let attack = mobs.player_attack(id, at, None, 20).unwrap();
        assert_eq!(attack.events.len(), 3);
        assert_eq!(attack.events[2].id, 0x12);
        let health_packet = &attack.events[1];
        assert_eq!(health_packet.id, 0x1c);
        assert_eq!(&health_packet.body[..4], &id.to_be_bytes());
        assert_eq!(&health_packet.body[4..], &[0x66, 0x41, 0x10, 0, 0, 0x7f]);
        // Rejoining clients obtain the same current health value.
        let snapshot = mobs.spawn_events().next().unwrap();
        assert!(snapshot.body.ends_with(&[0x66, 0x41, 0x10, 0, 0, 0x7f]));
    }

    /// NEXT-040 measurement helper: returns (full-sync bytes, delta bytes) for
    /// one 1-damage state change and pins that both transports carry the
    /// byte-identical visible state.
    fn next040_delta_vs_full(kind: Kind) -> (usize, usize) {
        let mut mobs = Mobs::default();
        let at = PlayerPosition::default();
        let spawn = mobs.insert(kind, at, false);
        let id = mobs.next_id - 1;
        assert_eq!(spawn.id, 0x0f);
        let attack = mobs.player_attack(id, at, None, 20).unwrap();
        let delta = attack
            .events
            .iter()
            .find(|event| event.id == 0x1c)
            .expect("health metadata delta after damage");
        // A client that never saw the delta learns the same state from the
        // authoritative full Spawn (0x0f) metadata tail.
        let snapshot = mobs.spawn_events().next().unwrap();
        assert!(
            snapshot.body.ends_with(&delta.body[4..]),
            "delta and full sync must agree on the visible state"
        );
        (spawn.body.len(), delta.body.len())
    }

    #[test]
    fn next040_metadata_delta_byte_reduction_is_recorded() {
        // Acceptance: a single visible-state change reaches observers as a
        // metadata delta (0x1C) and the byte saving against a full 0x0F
        // respawn resync is recorded. The delta must convey exactly the same
        // health value as the full metadata tail (pinned in the helper).
        let mut lines = Vec::new();
        for (name, kind) in [("Sheep", Kind::Sheep), ("Wolf", Kind::Wolf)] {
            let (full, delta) = next040_delta_vs_full(kind);
            assert!(
                delta * 2 < full,
                "{name}: delta {delta}B should be under half of full resync {full}B"
            );
            lines.push(format!(
                "NEXT-040 {name}: full_spawn={full}B delta_metadata={delta}B saved={}B",
                full - delta
            ));
        }
        // The recorded measurement (kept in the test log for the issue trail).
        println!("{}", lines.join("\n"));
        assert_eq!(lines.len(), 2);
    }

    #[test]
    fn repeated_sessions_do_not_rewind_or_double_advance_world_ticks() {
        let world = World::new();
        let mut mobs = Mobs::default();
        let player = PlayerPosition::default();
        mobs.insert(Kind::Zombie, player, false);
        mobs.tick(100, &world, &[player]);
        assert_eq!(mobs.last_tick, 100);
        assert!(mobs.tick(100, &world, &[player]).is_empty());
        assert!(mobs.tick(99, &world, &[player]).is_empty());
        assert_eq!(mobs.last_tick, 100);
        assert!(mobs.tick(101, &world, &[player]).is_empty());
        assert_eq!(mobs.last_tick, 101);
    }

    #[test]
    fn only_nearby_adult_cows_are_milkable() {
        let at = PlayerPosition::default();
        let mut mobs = Mobs::default();
        let bucket = Some(Stack {
            id: 325,
            count: 1,
            damage: 0,
            nbt: None,
        });
        let cow = mobs.next_id;
        mobs.insert(Kind::Cow, at, false);
        let calf = mobs.next_id;
        mobs.insert(Kind::Cow, at, true);
        let pig = mobs.next_id;
        mobs.insert(Kind::Pig, at, false);
        assert!(mobs.can_milk(cow, at, bucket));
        assert!(!mobs.can_milk(calf, at, bucket));
        assert!(!mobs.can_milk(pig, at, bucket));
        assert!(!mobs.can_milk(cow, at, None));
        assert!(!mobs.can_milk(
            cow,
            PlayerPosition {
                x: at.x + 4.0,
                ..at
            },
            bucket
        ));
    }

    #[test]
    fn daylight_spiders_are_neutral_in_both_ai_and_melee_until_attacked() {
        // A bright, unprovoked spider cannot inflict a close-range hit. The
        // same mob retaliates when attacked and calms when anger expires.
        let at = PlayerPosition::default();
        for kind in [Kind::Spider, Kind::CaveSpider] {
            let mut mobs = Mobs {
                difficulty: Some(2),
                ..Mobs::default()
            };
            let id = mobs.next_id;
            mobs.insert(kind, at, false);
            mobs.entities.get_mut(&id).unwrap().bright_spider = true;
            assert_eq!(mobs.hurt_player(777, at, 20), 0);
            assert!(mobs.player_attack(id, at, None, 21).is_some());
            assert_eq!(mobs.hurt_player(777, at, 42), 2);
            mobs.entities.get_mut(&id).unwrap().anger_until = 0;
            assert_eq!(mobs.hurt_player(777, at, 100), 0);
        }
    }

    #[test]
    fn solar_time_follows_visible_clock_not_server_uptime() {
        let world = World::new();
        let pos = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        let mut mobs = Mobs::default();
        mobs.insert(Kind::Zombie, pos, false);
        let id = mobs.next_id - 1;
        mobs.entities.get_mut(&id).unwrap().leash_holder = Some(777);
        mobs.last_tick = 199;
        // The wall clock shows noon, even though uptime tick 200 could have
        // been mapped to night by /time set.
        mobs.tick_at_daytime(200, 6000, &world, &[]);
        assert_eq!(mobs.entities[&id].health, 19);
        // /time set night must stop burning at the very next tick.
        mobs.tick_at_daytime(220, 18000, &world, &[]);
        assert_eq!(mobs.entities[&id].health, 19);
        mobs.tick_at_daytime(240, 6040, &world, &[]);
        assert_eq!(mobs.entities[&id].health, 18);
    }

    #[test]
    fn death_provenance_tracks_the_mob_entity_from_melee() {
        let pos = PlayerPosition::default();
        let mut mobs = Mobs {
            difficulty: Some(2),
            ..Mobs::default()
        };
        mobs.insert(Kind::Zombie, pos, false);
        let killer_id = mobs.next_id - 1;
        let hit = mobs.hurt_player_detailed(700, pos, 30, 2.0);
        assert!(hit.amount > 0);
        assert_eq!(
            hit.origin,
            DamageOrigin::Mob {
                kind: "Zombie",
                entity_id: killer_id,
            }
        );
        assert_eq!(mobs.hurt_player_detailed(700, pos, 31, 2.0).amount, 0);
    }

    #[test]
    fn projectile_keeps_source_species_after_shooter_disappears() {
        let pos = PlayerPosition::default();
        let mut mobs = Mobs {
            difficulty: Some(2),
            ..Mobs::default()
        };
        mobs.insert(Kind::Skeleton, pos, false);
        let shooter_id = mobs.next_id - 1;
        mobs.fire_arrow(Some(shooter_id), pos, 0.0, 0.0, 1.5, 3)
            .unwrap();
        let arrow = *mobs.arrows.values().next().unwrap();
        assert_eq!(arrow.shooter_kind, Some(Kind::Skeleton));
        mobs.entities.remove(&shooter_id);
        mobs.pending_hits.push((
            pos,
            arrow.damage,
            40,
            DamageOrigin::Projectile {
                kind: "Arrow",
                shooter_kind: arrow.shooter_kind.map(Kind::death_name),
                shooter_id: arrow.shooter,
            },
        ));
        let hit = mobs.hurt_player_detailed(701, pos, 40, 3.0);
        assert_eq!(
            hit.origin,
            DamageOrigin::Projectile {
                kind: "Arrow",
                shooter_kind: Some("Skeleton"),
                shooter_id: Some(shooter_id),
            }
        );
    }

    #[test]
    fn multiple_distinct_causes_never_claim_one_killer() {
        let pos = PlayerPosition::default();
        let mut mobs = Mobs {
            difficulty: Some(2),
            ..Mobs::default()
        };
        mobs.pending_blast_damage.insert(
            702,
            (
                5,
                DamageOrigin::Explosion {
                    kind: "TNT",
                    source_id: Some(9),
                },
            ),
        );
        mobs.pending_hits.push((
            pos,
            3,
            50,
            DamageOrigin::Projectile {
                kind: "Arrow",
                shooter_kind: Some("Skeleton"),
                shooter_id: Some(123),
            },
        ));
        let hit = mobs.hurt_player_detailed(702, pos, 50, 4.0);
        assert_eq!(hit.amount, 8);
        assert_eq!(hit.origin, DamageOrigin::Mixed);
    }

    #[test]
    fn zombie_projectile_and_knockback_hitboxes_match_1710_spawn_dimensions() {
        let mut mobs = Mobs::default();
        let at = PlayerPosition::default();
        let adult_id = mobs.next_id;
        mobs.insert(Kind::Zombie, at, false);
        let baby_id = mobs.next_id;
        mobs.insert(Kind::Zombie, at, true);
        let adult = &mobs.entities[&adult_id];
        let baby = &mobs.entities[&baby_id];
        assert_eq!(projectile_hitbox(adult), (0.3, 1.8));
        assert_eq!(projectile_hitbox(baby), (0.15, 0.9));
        assert!(projectile_hits_mob(
            adult,
            PlayerPosition {
                x: at.x + 0.29,
                ..at
            }
        ));
        assert!(!projectile_hits_mob(
            adult,
            PlayerPosition {
                x: at.x + 0.31,
                ..at
            }
        ));
    }

    /// Reconstructed Protocol 5 jump apex: nearby contact remains possible
    /// when the full 1.7.10 squared-distance rule (not an AABB shortcut) passes.
    #[test]
    fn zombie_melee_reaches_jump_apex_and_respects_bite_timing() {
        let grounded = PlayerPosition {
            x: 0.5,
            y: 64.0,
            z: 0.5,
        };
        let jumping = PlayerPosition {
            y: 65.24918707874468,
            ..grounded
        };
        let mob_pos = PlayerPosition { x: 1.1, ..grounded };
        let mut mobs = Mobs {
            difficulty: Some(2),
            ..Mobs::default()
        };
        mobs.insert(Kind::Zombie, mob_pos, false);
        let id = mobs.next_id - 1;
        assert!(melee_reaches_player(&mobs.entities[&id], jumping));
        assert_eq!(mobs.hurt_player(51, jumping, 20), 3);
        assert_eq!(mobs.hurt_player(51, jumping, 39), 0);
        assert_eq!(mobs.hurt_player(51, jumping, 40), 3);
    }

    /// REG-153 / #789: when a player ducks behind a full wall or
    /// disconnects, a creeper already in the fuse animation cools down.
    /// A new visible target starts it again without spawning phantom damage.
    #[test]
    fn reg153_creeper_fuse_defuses_on_lost_sight_and_reignites_on_reacquire() {
        let mut world = World::new();
        let at = PlayerPosition {
            x: 0.5,
            y: 64.0,
            z: 0.5,
        };
        let player = PlayerPosition { x: 2.5, ..at };
        let mut mobs = Mobs::default();
        mobs.insert(Kind::Creeper, at, false);
        let id = mobs.next_id - 1;
        assert!(can_see(&world, at, player));

        let first = mobs.tick(1, &world, &[player]);
        assert_eq!(mobs.entities[&id].fuse, 1);
        assert!(mobs.entities[&id].creeper_igniting);
        let mut ignition_metadata = id.to_be_bytes().to_vec();
        ignition_metadata.extend_from_slice(&[16, 1, 0x7f]);
        assert!(first
            .iter()
            .any(|p| p.id == 0x1c && p.body == ignition_metadata));

        // A two-block high stone barrier fully breaks the line of sight.
        for y in 64..=66 {
            world.import_block(1, y, 0, 1 << 4).unwrap();
        }
        assert!(!can_see(&world, mobs.entities[&id].position, player));
        let hidden = mobs.tick(2, &world, &[player]);
        assert_eq!(mobs.entities[&id].fuse, 0);
        assert!(!mobs.entities[&id].creeper_igniting);
        let mut defuse_metadata = id.to_be_bytes().to_vec();
        defuse_metadata.extend_from_slice(&[16, 255, 0x7f]);
        assert!(hidden
            .iter()
            .any(|p| p.id == 0x1c && p.body == defuse_metadata));

        for y in 64..=66 {
            world.import_block(1, y, 0, 0).unwrap();
        }
        let reacquired = mobs.tick(3, &world, &[player]);
        assert_eq!(mobs.entities[&id].fuse, 1);
        assert!(reacquired.iter().any(|p| p.id == 0x1c));
        let lost = mobs.tick(4, &world, &[]);
        assert_eq!(mobs.entities[&id].fuse, 0);
        assert!(!mobs.entities[&id].creeper_igniting);
        assert!(lost.iter().any(|p| p.id == 0x1c));
        assert!(mobs.take_explosions().is_empty());
    }

    /// REG-153 / #789: the fuse reaches 30 only after 30 simulated ticks
    /// with a visible player. The entity is destroyed once and cannot
    /// create an additional explosion during a later network poll.
    #[test]
    fn reg153_creeper_explodes_once_at_30_visible_ticks() {
        let world = World::new();
        let at = PlayerPosition {
            x: 0.5,
            y: 64.0,
            z: 0.5,
        };
        let player = PlayerPosition { x: 2.0, ..at };
        let mut mobs = Mobs::default();
        mobs.insert(Kind::Creeper, at, false);
        let id = mobs.next_id - 1;
        let mut explosion_count = 0usize;
        for tick in 1..=35 {
            mobs.tick(tick, &world, &[player]);
            explosion_count += mobs.take_explosions().len();
        }
        assert_eq!(explosion_count, 1);
        assert!(!mobs.entities.contains_key(&id));
    }

    #[test]
    fn zombie_melee_refuses_jump_reach_exceeding_vanilla_squared_limit() {
        let grounded = PlayerPosition {
            x: 0.5,
            y: 64.0,
            z: 0.5,
        };
        let mob_pos = PlayerPosition { x: 1.1, ..grounded };
        let mut mobs = Mobs {
            difficulty: Some(2),
            ..Mobs::default()
        };
        mobs.insert(Kind::Zombie, mob_pos, false);
        let id = mobs.next_id - 1;
        let jumping = PlayerPosition {
            x: 0.2,
            y: 65.24918707874468,
            ..grounded
        };
        // Generic 1.6-block distance accepts this, but vanilla's
        // (0.6*2)^2 + 0.6 squared reach rejects it.
        assert!(mobs.entities[&id].nearby(jumping, 1.6));
        assert!(!melee_reaches_player(&mobs.entities[&id], jumping));
        assert_eq!(mobs.hurt_player(52, jumping, 20), 0);

        let high = PlayerPosition {
            y: 66.1,
            ..grounded
        };
        assert!(!melee_reaches_player(&mobs.entities[&id], high));
        let too_far = PlayerPosition {
            x: -0.5,
            ..grounded
        };
        assert!(!melee_reaches_player(&mobs.entities[&id], too_far));
    }

    #[test]
    fn hostile_hits_have_per_player_ten_tick_damage_grace() {
        let player = PlayerPosition::default();
        let mut mobs = Mobs::default();
        mobs.insert(Kind::Zombie, player, false);
        assert!(mobs.hurt_player(45, player, 20) > 0);
        mobs.pending_blast_damage.insert(
            45,
            (
                8,
                DamageOrigin::Explosion {
                    kind: "Creeper",
                    source_id: Some(500_001),
                },
            ),
        );
        assert_eq!(mobs.hurt_player(45, player, 21), 0);
        mobs.pending_blast_damage.insert(
            45,
            (
                8,
                DamageOrigin::Explosion {
                    kind: "Creeper",
                    source_id: Some(500_001),
                },
            ),
        );
        assert!(mobs.hurt_player(45, player, 30) > 0);
        mobs.pending_blast_damage.insert(
            46,
            (
                8,
                DamageOrigin::Explosion {
                    kind: "Creeper",
                    source_id: Some(500_001),
                },
            ),
        );
        assert!(mobs.hurt_player(46, player, 31) > 0);
    }

    #[test]
    fn melee_reaches_mob_body_on_vertical_steps_without_long_range_hits() {
        let player = PlayerPosition {
            x: 0.5,
            y: 64.0,
            z: 0.5,
        };
        let mob_pos = PlayerPosition {
            x: 3.0,
            y: 66.0,
            z: 0.5,
        };
        let mut mobs = Mobs::default();
        mobs.insert(Kind::Zombie, mob_pos, false);
        let id = mobs.next_id - 1;
        assert!(mobs.player_attack(id, player, None, 20).is_some());
        let distant = PlayerPosition { x: -8.0, ..player };
        assert!(mobs.player_attack(id, distant, None, 31).is_none());
    }

    #[test]
    fn spider_brightness_accounts_for_night_and_artificial_light() {
        assert!(spider_bright_light(0, 15, 6000));
        assert!(!spider_bright_light(0, 15, 18000));
        assert!(spider_bright_light(12, 0, 18000));
        assert!(!spider_bright_light(11, 0, 6000));
    }

    #[test]
    fn spider_sunset_catch_up_matches_split_simulation() {
        // Sunset is between ticks 12_000 and 12_001. A catch-up of four
        // simulated ticks must not retroactively treat the daylight ticks
        // as night (for either spider variant).
        let world = World::new();
        let from = PlayerPosition {
            x: 0.5,
            y: 64.0,
            z: 0.5,
        };
        let player = PlayerPosition { x: 8.5, ..from };
        assert!(world.light_at(0, 64, 0).1 >= 12);
        for kind in [Kind::Spider, Kind::CaveSpider] {
            let make_mobs = || {
                let mut mobs = Mobs::default();
                mobs.insert(kind, from, false);
                mobs.last_tick = 11_998;
                mobs
            };
            let mut catch_up = make_mobs();
            let mut split = make_mobs();
            catch_up.tick(12_002, &world, &[player]);
            split.tick(12_000, &world, &[player]);
            split.tick(12_002, &world, &[player]);
            let actual = catch_up.entities.get(&0).unwrap();
            let expected = split.entities.get(&0).unwrap();
            assert_eq!(actual.position, expected.position, "{kind:?}");
            assert!(actual.position.x > from.x, "{kind:?} must pursue at night");
            assert!(!actual.bright_spider);
        }
    }

    #[test]
    fn cave_spider_poison_targets_only_bitten_player_and_respects_difficulty() {
        let at = PlayerPosition::default();
        for (difficulty, expected_duration) in [(1u8, 0u16), (2, 140), (3, 300)] {
            let mut mobs = Mobs {
                difficulty: Some(difficulty),
                ..Mobs::default()
            };
            mobs.insert(Kind::CaveSpider, at, false);
            assert!(mobs.hurt_player_with_health(17, at, 40, 20.0) > 0);
            assert!(mobs.take_player_effects(18, at, 41).is_empty());
            let events = mobs.take_player_effects(17, at, 41);
            assert_eq!(events.len(), usize::from(expected_duration > 0));
            if expected_duration > 0 {
                assert_eq!(events[0].id, 0x1d);
                assert_eq!(&events[0].body[..4], &17i32.to_be_bytes());
                assert_eq!(events[0].body[4], 19);
                assert_eq!(
                    &events[0].body[6..8],
                    &(expected_duration as i16).to_be_bytes()
                );
            }
        }
    }

    #[test]
    fn add046_saved_breeding_cooldown_and_growth_match_the_uninterrupted_clock() {
        use crate::clock::Clock;

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("ir1710-add046-{}-{unique}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let mob_path = root.join("world.mobs.json");
        let clock_path = root.join("world.clock");
        let world = World::new();
        let position = PlayerPosition {
            x: 1.5,
            y: 64.0,
            z: 1.5,
        };
        let wheat = Some(Stack {
            id: 296,
            count: 1,
            damage: 0,
            nbt: None,
        });
        let born = 500;
        let mut original = Mobs::load_or_new(&world, true, 2, &mob_path).unwrap();
        original.tick(born, &world, &[position]);
        original.insert(Kind::Cow, position, false);
        let first = original.next_id - 1;
        original.insert(Kind::Cow, PlayerPosition { x: 2.5, ..position }, false);
        let second = original.next_id - 1;
        assert!(original.feed(first, position, wheat, born).is_some());
        let first_birth = original.feed(second, position, wheat, born).unwrap();
        assert_eq!(first_birth.iter().filter(|e| e.id == 0x0f).count(), 1);
        let calf = original.next_id - 1;
        assert_eq!(original.entities.len(), 3);

        // Pair the real mob save with a deterministic IRT2 checkpoint.
        // Starting a live clock thread would add wall-time jitter to the edge assertions.
        let checkpoint = |mobs: &Mobs, tick: u64| {
            mobs.save(&world).unwrap();
            let mut bytes = b"IRT2".to_vec();
            for value in [tick, !tick, 0, u64::MAX] {
                bytes.extend_from_slice(&value.to_be_bytes());
            }
            bytes.push(0);
            fs::write(&clock_path, bytes).unwrap();
            let loaded_tick = Clock::load_ticks(&clock_path).unwrap();
            assert_eq!(loaded_tick, tick);
            let loaded = Mobs::load_or_new(&world, true, 2, &mob_path).unwrap();
            assert_eq!(loaded.last_tick, loaded_tick);
            (loaded, loaded_tick)
        };

        let (mut recovered, loaded_tick) = checkpoint(&original, born);
        for mobs in [&mut original, &mut recovered] {
            assert_eq!(mobs.entities[&calf].age_ticks, 0);
            assert!(mobs.entities[&calf].baby);
            for id in [first, second] {
                assert_eq!(mobs.entities[&id].breed_tick, loaded_tick);
                assert!(mobs.feed(id, position, wheat, loaded_tick + 1).is_none());
                assert!(mobs.feed(id, position, wheat, loaded_tick + 5999).is_none());
            }
            assert_eq!(mobs.entities.len(), 3);
            let eligible = loaded_tick + 6000;
            let events = mobs.feed(first, position, wheat, eligible).unwrap();
            assert_eq!(events.iter().filter(|e| e.id == 0x0f).count(), 0);
            let events = mobs.feed(second, position, wheat, eligible).unwrap();
            assert_eq!(events.iter().filter(|e| e.id == 0x0f).count(), 1);
            assert_eq!(mobs.entities.len(), 4);
            assert_eq!(mobs.entities[&first].breed_tick, eligible);
            assert_eq!(mobs.entities[&second].breed_tick, eligible);
            assert!(mobs.feed(first, position, wheat, eligible + 1).is_none());
        }

        // Isolate a near-maturity snapshot from the parent case. Use the exact
        // same logical ticks for the freshly loaded path and the no-restart control.
        let just_before = born + 23_998;
        original.last_tick = just_before;
        original.entities.get_mut(&calf).unwrap().age_ticks = 23_998;
        let (mut recovered, loaded_tick) = checkpoint(&original, just_before);
        let mut adult_event = calf.to_be_bytes().to_vec();
        adult_event.extend_from_slice(&[0x4c, 0, 0, 0, 0, 0x7f]);
        for mobs in [&mut original, &mut recovered] {
            assert_eq!(mobs.entities[&calf].age_ticks, 23_998);
            assert!(mobs.entities[&calf].baby);
            let mut juvenile_metadata = vec![0x4c];
            juvenile_metadata.extend_from_slice(&(-24_000i32).to_be_bytes());
            assert!(mobs.entities[&calf]
                .spawn()
                .body
                .windows(5)
                .any(|b| b == juvenile_metadata));
            for (delta, age, is_baby, announced) in [
                (1, 23_999, true, 0),
                (2, 24_000, false, 1),
                (3, 24_000, false, 0),
            ] {
                let events = mobs.tick(loaded_tick + delta, &world, &[position]);
                assert_eq!(mobs.entities[&calf].age_ticks, age);
                assert_eq!(mobs.entities[&calf].baby, is_baby);
                assert_eq!(
                    events
                        .iter()
                        .filter(|e| e.id == 0x1c && e.body == adult_event)
                        .count(),
                    announced
                );
            }
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn mob_snapshot_roundtrips_ids_health_ages_and_world_identity() {
        let world = World::natural(98765);
        let path = std::env::temp_dir().join(format!(
            "industrialrust-mobs-{}-persist.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let mut mobs = Mobs::load_or_new(&world, true, 2, &path).unwrap();
        let at = PlayerPosition {
            x: 4.5,
            y: 65.0,
            z: 4.5,
        };
        let event = mobs.insert(Kind::Villager, at, false);
        let id = mobs.next_id - 1;
        assert_eq!(event.id, 0x0f);
        if let Some(mob) = mobs.entities.get_mut(&id) {
            mob.health = 13;
            mob.age_ticks = 74;
            mob.profession = 3;
        }
        mobs.insert_sized(Kind::Slime, at, false, 4);
        mobs.save(&world).unwrap();
        let loaded = Mobs::load_or_new(&world, true, 2, &path).unwrap();
        assert_eq!(loaded.entities.get(&id).unwrap().health, 13);
        assert_eq!(loaded.entities.get(&id).unwrap().age_ticks, 74);
        assert_eq!(loaded.entities.get(&id).unwrap().profession, 3);
        assert!(loaded.next_id > id);
        assert_eq!(
            loaded
                .spawn_events()
                .filter(|event| event.id == 0x0f)
                .count(),
            loaded.entities.len()
        );
        assert!(Mobs::load_or_new(&World::natural(11), true, 2, &path).is_err());
        std::fs::write(&path, b"{garbled").unwrap();
        assert!(Mobs::load_or_new(&world, true, 2, &path).is_err());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn snapshots_reject_duplicate_entity_ids_across_mobs_and_xp() {
        let world = World::natural(9981);
        let path = std::env::temp_dir().join(format!(
            "industrialrust-mobs-{}-duplicate-entity.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let mut mobs = Mobs::load_or_new(&world, true, 2, &path).unwrap();
        let at = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        mobs.insert(Kind::Cow, at, false);
        let id = mobs.next_id - 1;
        mobs.orbs.insert(id, (at, 5, 0));
        mobs.save(&world).unwrap();
        assert!(Mobs::load_or_new(&world, true, 2, &path).is_err());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn natural_pack_attempts_are_bounded_and_species_specific() {
        for seed in [0, 1u64 << 40, 2u64 << 40, 3u64 << 40, u64::MAX] {
            assert_eq!(natural_pack_attempts(Kind::Zombie, seed), 4);
            assert_eq!(natural_pack_attempts(Kind::Sheep, seed), 4);
            assert!((1..=4).contains(&natural_pack_attempts(Kind::Enderman, seed)));
            assert!((2..=6).contains(&natural_pack_attempts(Kind::Horse, seed)));
            assert_eq!(natural_pack_attempts(Kind::Ghast, seed), 1);
            assert_eq!(natural_pack_attempts(Kind::Witch, seed), 1);
        }
        assert_eq!(natural_pack_attempts(Kind::Horse, 0), 2);
        assert_eq!(natural_pack_attempts(Kind::Horse, 4u64 << 40), 6);
    }

    #[test]
    fn overworld_spawn_entries_use_species_weights_not_uniform_selection() {
        for (kind, expected) in [
            (Kind::Spider, 100),
            (Kind::Zombie, 100),
            (Kind::Skeleton, 100),
            (Kind::Creeper, 100),
            (Kind::Slime, 100),
            (Kind::Enderman, 10),
            (Kind::Witch, 5),
        ] {
            assert_eq!(
                (0..515)
                    .filter(|roll| overworld_monster_kind(*roll) == kind)
                    .count(),
                expected,
                "{kind:?}"
            );
        }
        for (kind, expected) in [
            (Kind::Sheep, 12),
            (Kind::Pig, 10),
            (Kind::Chicken, 10),
            (Kind::Cow, 8),
        ] {
            assert_eq!(
                (0..40)
                    .filter(|roll| overworld_passive_kind(4, *roll) == kind)
                    .count(),
                expected,
                "{kind:?}"
            );
        }
        assert_eq!(
            (0..45)
                .filter(|roll| overworld_passive_kind(1, *roll) == Kind::Horse)
                .count(),
            5
        );
        assert_eq!(
            (0..41)
                .filter(|roll| overworld_passive_kind(35, *roll) == Kind::Horse)
                .count(),
            1
        );
        for biome in [2, 3, 4, 18, 21] {
            assert_eq!(horse_spawn_weight(biome), 0);
            assert!((0..256).all(|roll| overworld_passive_kind(biome, roll) != Kind::Horse));
        }
    }

    #[test]
    fn swamp_slime_bonus_spawn_entry_uses_its_own_weight_and_single_member_pack() {
        // The default 515-weight list is unchanged outside Swampland.
        for biome in [1, 4] {
            assert_eq!(
                (0..515)
                    .filter(|&roll| overworld_monster_entry(biome, roll).0 == Kind::Slime)
                    .count(),
                100
            );
            assert!((0..515).all(|roll| !overworld_monster_entry(biome, roll).1));
        }
        // In Swampland, the inherited 100-weight Slime entry and the
        // separate weight-1 single-member entry both remain selectable.
        let mut slimes = 0;
        let mut bonus = 0;
        for roll in 0..516 {
            let (kind, single_member) = overworld_monster_entry(6, roll);
            if kind == Kind::Slime {
                slimes += 1;
            }
            if single_member {
                bonus += 1;
                assert_eq!(kind, Kind::Slime);
            }
        }
        assert_eq!(slimes, 101);
        assert_eq!(bonus, 1);
        assert_eq!(overworld_monster_entry(6, 515), (Kind::Slime, true));
        assert_eq!(overworld_monster_entry(134, 515), (Kind::Slime, true));
        assert_eq!(overworld_monster_entry(6, 1031), (Kind::Slime, true));
        assert_eq!(overworld_monster_entry(6, 514), (Kind::Witch, false));
        assert_eq!(natural_pack_attempts_for_entry(Kind::Slime, 0, false), 4);
        assert_eq!(natural_pack_attempts_for_entry(Kind::Slime, 0, true), 1);
        assert_eq!(natural_pack_attempts_for_entry(Kind::Witch, 0, false), 1);
    }

    #[test]
    fn tethered_undead_still_take_daylight_damage() {
        let mut world = World::new();
        // A roof above the head must still protect a restrained zombie.
        world.import_block(10, 67, 0, 1 << 4).unwrap();
        let mut mobs = Mobs::default();
        let at = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        mobs.insert(Kind::Zombie, at, false);
        let leashed = mobs.next_id - 1;
        mobs.entities.get_mut(&leashed).unwrap().leash_holder = Some(42);
        mobs.insert(Kind::Skeleton, PlayerPosition { x: 5.5, ..at }, false);
        let anchored = mobs.next_id - 1;
        mobs.entities.get_mut(&anchored).unwrap().fence_anchor = Some([5, 65, 0]);
        mobs.insert(Kind::Zombie, PlayerPosition { x: 10.5, ..at }, false);
        let sheltered = mobs.next_id - 1;
        mobs.entities.get_mut(&sheltered).unwrap().leash_holder = Some(42);

        mobs.tick(20, &world, &[]);
        assert!(mobs.entities[&leashed].health < Kind::Zombie.health());
        assert!(mobs.entities[&anchored].health < Kind::Skeleton.health());
        assert_eq!(mobs.entities[&sheltered].health, Kind::Zombie.health());
        // Restraints remain attached; sunlight must not detach or move them.
        assert_eq!(mobs.entities[&leashed].leash_holder, Some(42));
        assert_eq!(mobs.entities[&anchored].fence_anchor, Some([5, 65, 0]));
    }

    #[test]
    fn daylight_damage_uses_each_simulated_tick_once_during_catch_up() {
        let world = World::new();
        let mut mobs = Mobs::default();
        let at = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        mobs.insert(Kind::Zombie, at, false);
        let zombie = mobs.next_id - 1;
        mobs.insert(Kind::Skeleton, PlayerPosition { x: 5.5, ..at }, false);
        let skeleton = mobs.next_id - 1;
        // Keep both mobs stationary so only daylight damage affects HP.
        mobs.entities.get_mut(&zombie).unwrap().leash_holder = Some(42);
        mobs.entities.get_mut(&skeleton).unwrap().fence_anchor = Some([5, 65, 0]);

        // The first call simulates ticks 17..=20, not tick 20 four times.
        mobs.tick(20, &world, &[]);
        assert_eq!(mobs.entities[&zombie].health, Kind::Zombie.health() - 1);
        assert_eq!(mobs.entities[&skeleton].health, Kind::Skeleton.health() - 1);

        // Polling the same tick or advancing fewer than 20 ticks adds no burn.
        mobs.tick(20, &world, &[]);
        mobs.tick(23, &world, &[]);
        assert_eq!(mobs.entities[&zombie].health, Kind::Zombie.health() - 1);

        // The second catch-up window includes tick 40 exactly once.
        mobs.tick(40, &world, &[]);
        assert_eq!(mobs.entities[&zombie].health, Kind::Zombie.health() - 2);
        assert_eq!(mobs.entities[&skeleton].health, Kind::Skeleton.health() - 2);
    }

    #[test]
    fn tethered_adult_chickens_lay_eggs_without_duplicate_ticks() {
        let world = World::new();
        let at = PlayerPosition {
            x: 10.5,
            y: 65.0,
            z: 12.5,
        };
        let mut mobs = Mobs::default();
        mobs.insert(Kind::Chicken, at, false);
        let adult_id = mobs.next_id - 1;
        mobs.insert(Kind::Chicken, at, true);
        let baby_id = mobs.next_id - 1;

        // Leashing suppresses wandering but not an adult's egg timer.
        let adult = mobs.entities.get_mut(&adult_id).unwrap();
        adult.leash_holder = Some(42);
        adult.next_egg_tick = 1;
        let baby = mobs.entities.get_mut(&baby_id).unwrap();
        baby.fence_anchor = Some([10, 65, 12]);
        baby.next_egg_tick = 1;

        mobs.tick(1, &world, &[]);
        let drops = mobs.take_drops();
        assert_eq!(drops.len(), 1);
        assert_eq!(drops[0].0.id, 344);
        assert_eq!(drops[0].0.count, 1);
        assert_eq!(drops[0].1, (10, 65, 12));

        // Repeated polls and later ticks before the cooldown never duplicate.
        mobs.tick(1, &world, &[]);
        mobs.tick(2, &world, &[]);
        assert!(mobs.take_drops().is_empty());

        // A fence anchor must also leave egg laying enabled.
        let adult = mobs.entities.get_mut(&adult_id).unwrap();
        adult.leash_holder = None;
        adult.fence_anchor = Some([10, 65, 12]);
        adult.next_egg_tick = 3;
        mobs.tick(3, &world, &[]);
        assert_eq!(mobs.take_drops().len(), 1);
        assert!(mobs.entities[&baby_id].baby);
    }

    #[test]
    fn horse_breeding_requires_taming_and_golden_food() {
        let at = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        let mut mobs = Mobs::default();
        mobs.insert(Kind::Horse, at, false);
        let first = mobs.next_id - 1;
        mobs.insert(Kind::Horse, PlayerPosition { x: 2.5, ..at }, false);
        let second = mobs.next_id - 1;
        let held = |id| {
            Some(Stack {
                id,
                count: 1,
                damage: 0,
                nbt: None,
            })
        };

        // Golden food cannot breed an untamed horse.
        assert!(mobs.feed(first, at, held(396), 100).is_none());
        mobs.entities.get_mut(&first).unwrap().tamed = true;
        for id in [260, 296, 353] {
            assert!(mobs.feed(first, at, held(id), 100).is_none());
        }
        assert!(mobs.feed(first, at, held(396), 100).is_some());
        // The untamed second horse cannot be put into love mode.
        assert!(mobs.feed(second, at, held(322), 101).is_none());
        assert_eq!(mobs.entities.len(), 2);

        mobs.entities.get_mut(&second).unwrap().tamed = true;
        assert!(mobs.feed(second, at, held(322), 102).is_some());
        assert_eq!(mobs.entities.len(), 3);
        assert!(mobs
            .entities
            .values()
            .any(|mob| mob.kind == Kind::Horse && mob.baby));
        assert_eq!(mobs.entities[&first].breed_tick, 102);
        assert_eq!(mobs.entities[&second].breed_tick, 102);
    }

    #[test]
    fn adult_horses_drop_zero_to_two_leather_not_always_one() {
        let at = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        let mut observed = [false; 3];
        for id in BASE_ID..BASE_ID + 256 {
            let mut state = Mobs {
                next_id: id,
                ..Mobs::default()
            };
            state.insert(Kind::Horse, at, false);
            let horse = state.entities[&id];
            if let Some((leather, _)) = horse.death_drop() {
                assert_eq!(leather.id, 334);
                assert!((1..=2).contains(&leather.count));
                observed[leather.count as usize] = true;
            } else {
                observed[0] = true;
            }
        }
        assert!(observed.iter().all(|seen| *seen));
    }

    #[test]
    fn passive_spawn_roll_is_independent_of_all_four_spawn_directions() {
        // Bit zero chooses positive/negative; bit two chooses X/Z as the
        // long axis; bit one chooses the passive attempt independently.
        for seed in 0_u64..8 {
            let sign = if seed & 1 == 0 { 1 } else { -1 };
            let (dx, dz) = natural_spawn_horizontal_offset(seed);
            if seed & 4 == 0 {
                assert_eq!((dx, dz), (24 * sign, -32));
            } else {
                assert_eq!((dx, dz), (-32, 24 * sign));
            }
            assert_eq!(natural_spawn_passive_roll(seed), seed & 2 == 0);
        }
    }

    #[test]
    fn slime_chunk_cave_spawns_ignore_light_without_weakening_other_spawn_rules() {
        let seed = 0;
        let slime_chunk = (0..128)
            .find(|&chunk| is_slime_chunk(seed, chunk, 0))
            .expect("find a slime chunk");
        let other_chunk = (0..128)
            .find(|&chunk| !is_slime_chunk(seed, chunk, 0))
            .expect("find a non-slime chunk");
        let sx = slime_chunk * 16 + 8;
        let ox = other_chunk * 16 + 8;
        let now = 6000; // Daytime, so ordinary hostile light rules reject 15.
        assert!(!spawn_light_ok(15, 15, now, false));
        assert!(natural_spawn_species_light_ok(
            Kind::Slime,
            seed,
            (sx, 30, 8),
            (15, 15),
            now,
            false
        ));
        assert!(!natural_spawn_species_light_ok(
            Kind::Slime,
            seed,
            (ox, 30, 8),
            (15, 15),
            now,
            false
        ));
        assert!(!natural_spawn_species_light_ok(
            Kind::Slime,
            seed,
            (sx, 40, 8),
            (15, 15),
            now,
            false
        ));
        assert!(!natural_spawn_species_light_ok(
            Kind::Zombie,
            seed,
            (sx, 30, 8),
            (15, 15),
            now,
            false
        ));
        assert!(natural_spawn_species_light_ok(
            Kind::Cow,
            seed,
            (sx, 65, 8),
            (15, 15),
            now,
            true
        ));
    }

    #[test]
    fn torchlit_roofed_grass_remains_eligible_for_passive_spawning() {
        let mut world = World::new();
        let at = PlayerPosition {
            x: 2.5,
            y: 70.0,
            z: 2.5,
        };
        world.import_block(2, 69, 2, 2 << 4).unwrap(); // grass
        world.import_block(2, 72, 2, 1 << 4).unwrap(); // roof
        world.import_block(3, 70, 2, 50 << 4).unwrap(); // torch
        assert!(!sky_exposed(&world, at));
        let (block, sky) = world.light_at(2, 70, 2);
        assert!(
            block >= 9,
            "torch must illuminate the roofed spawn location"
        );
        assert!(natural_passive_habitat_ok(2, block, sky, 6000));
        assert!(natural_passive_habitat_ok(2, block, sky, 18000));
        assert!(!natural_passive_habitat_ok(1, block, sky, 6000));
        assert!(!natural_passive_habitat_ok(2, 8, 0, 6000));
        assert!(natural_passive_habitat_ok(2, 0, 15, 6000));
    }

    #[test]
    fn mushroom_islands_exclude_ordinary_natural_mobs_and_pack_members() {
        // Both the origin and each proposed pack member use this predicate.
        for biome in [14, 15] {
            assert!(!overworld_biome_allows_natural_spawn(biome));
        }
        for biome in [0, 1, 6, 35, 129] {
            assert!(overworld_biome_allows_natural_spawn(biome));
        }
    }

    #[test]
    fn snow_and_desert_variants_reject_passive_spawns_at_origin_and_pack_edges() {
        // Both origin selection and pack-member validation use this filter.
        // These biomes clear the ordinary passive spawn list in Java 1.7.10.
        for biome in [2, 12, 13, 17, 130, 140] {
            assert!(
                !overworld_biome_allows_passive_spawn(biome),
                "biome {biome} must not spawn ordinary passive mobs"
            );
        }
        // Plains, sunflower plains, taiga and savanna retain passive entries.
        for biome in [1, 4, 5, 6, 35, 129] {
            assert!(overworld_biome_allows_passive_spawn(biome));
        }
        for biome in [14, 15] {
            assert!(!overworld_biome_allows_passive_spawn(biome));
            assert!(!overworld_biome_allows_natural_spawn(biome));
        }
    }

    #[test]
    fn all_three_legacy_beach_biomes_reject_passive_spawns() {
        // The ordinary Beach, Stone Beach and Cold Beach constructors
        // clear the farm-animal list in Java 1.7.10. Both origin and pack
        // member checks share this predicate, even beside a grassy biome.
        for biome in [16, 25, 26] {
            assert!(
                !overworld_biome_allows_passive_spawn(biome),
                "beach biome {biome} must reject passive packs"
            );
            // Their ordinary hostile list is not empty.
            assert!(overworld_biome_allows_natural_spawn(biome));
        }
        for biome in [1, 4, 5, 6] {
            assert!(overworld_biome_allows_passive_spawn(biome));
        }
    }

    #[test]
    fn horse_pack_members_cannot_cross_into_biomes_without_horse_entries() {
        // A pack may start in Plains or Savanna, but its later members
        // must not appear in an adjacent Forest, Taiga or Swamp on grass.
        for biome in [1, 129, 35, 36, 163, 164] {
            assert!(overworld_biome_allows_passive_species(biome, Kind::Horse));
            assert!(overworld_biome_allows_passive_species(biome, Kind::Cow));
        }
        for biome in [4, 5, 6, 18, 27] {
            assert!(!overworld_biome_allows_passive_species(biome, Kind::Horse));
            assert!(overworld_biome_allows_passive_species(biome, Kind::Cow));
        }
        for biome in [0, 14, 16, 25, 37, 165] {
            assert!(!overworld_biome_allows_passive_species(biome, Kind::Horse));
            assert!(!overworld_biome_allows_passive_species(biome, Kind::Cow));
        }
    }

    #[test]
    fn mesa_biomes_reject_ordinary_passive_packs_even_on_grass() {
        // Java 1.7.10 BiomeGenMesa clears spawnableCreatureList for all
        // three variants. BiomeGenMutated copies that empty list.
        // The same predicate guards both the pack origin and its members.
        for biome in [37, 38, 39, 165, 166, 167] {
            assert!(!overworld_biome_allows_passive_spawn(biome));
            // Mesa still permits the ordinary hostile spawn list.
            assert!(overworld_biome_allows_natural_spawn(biome));
        }
        // A nearby pack may still spawn in an eligible grassy biome.
        for biome in [1, 4, 5, 6, 35] {
            assert!(overworld_biome_allows_passive_spawn(biome));
        }
    }

    #[test]
    fn ocean_biomes_reject_passive_packs_even_at_grassy_boundary_blocks() {
        // BiomeGenOcean, BiomeGenOcean (frozen), and Deep Ocean clear
        // spawnableCreatureList in 1.7.10. A neighboring plains pack must
        // not admit a member on a grass block in any of these biomes.
        // The same predicate guards both pack origin and each member.
        for (biome, name) in [(0, "Ocean"), (10, "Frozen Ocean"), (24, "Deep Ocean")] {
            assert!(
                !overworld_biome_allows_passive_spawn(biome),
                "{name} must reject ordinary passive mobs at origin and pack edges"
            );
            // These biomes retain the ordinary hostile-spawn list.
            assert!(overworld_biome_allows_natural_spawn(biome));
        }
        // A pack may still originate or continue in an eligible neighboring
        // biome; rejecting ocean members must not reject the entire pack.
        for biome in [1, 4, 5, 6, 35] {
            assert!(overworld_biome_allows_passive_spawn(biome));
        }
    }

    #[test]
    fn irw4_plains_pack_members_recheck_river_biome_on_real_world_columns() {
        // Fixed IRW4 seed and two nearby columns on opposite sides of a
        // Plains (1) -> River (7) boundary. Both receive identical grass
        // support and air clearance; biome alone must reject river animals.
        let mut world = World::expanded(42, crate::dimensions::Dimension::Overworld);
        let plains = (835, 142);
        let river = (837, 142);
        assert_eq!(world.biome_at(plains.0, plains.1), 1);
        assert_eq!(world.biome_at(river.0, river.1), 7);
        let mut positions = Vec::new();
        for (x, z) in [plains, river] {
            let y = world.surface_height_at(x, z).unwrap() + 1;
            world.import_block(x, y - 1, z, 2 << 4).unwrap();
            world.import_block(x, y, z, 0).unwrap();
            world.import_block(x, y + 1, z, 0).unwrap();
            positions.push((x, y, z));
        }
        let plains_at = positions[0];
        let river_at = positions[1];
        for kind in [Kind::Cow, Kind::Sheep, Kind::Horse] {
            assert!(natural_pack_member_biome_ok(&world, kind, plains_at, true));
            assert!(
                !natural_pack_member_biome_ok(&world, kind, river_at, true),
                "{kind:?} crossed into River despite valid grass"
            );
        }
        // River's ordinary hostile list remains available. Do not reject
        // monster packs just because the passive spawn list is empty.
        assert!(natural_pack_member_biome_ok(
            &world,
            Kind::Zombie,
            river_at,
            false
        ));
        // The per-member light gate remains independent of biome/ground.
        assert!(natural_spawn_species_light_ok(
            Kind::Cow,
            42,
            plains_at,
            (9, 0),
            6000,
            true
        ));
        assert!(!natural_spawn_species_light_ok(
            Kind::Cow,
            42,
            plains_at,
            (8, 0),
            6000,
            true
        ));
    }

    #[test]
    fn irw4_natural_pack_loop_does_not_spawn_sheep_across_plains_river_edge() {
        // Exercise spawn_natural itself, not only its per-member predicate.
        // Seed 42 at tick 58_400 selects a passive Sheep pack with origin
        // (835, 142); member 2 probes (837, 142) in the adjacent River.
        let mut world = World::expanded(42, crate::dimensions::Dimension::Overworld);
        let now = 58_400_u64;
        let seed = hash(now ^ 42);
        assert_eq!(natural_spawn_horizontal_offset(seed), (-68, 13));
        assert!(natural_spawn_passive_roll(seed));
        assert_eq!(
            overworld_passive_kind(1, hash(seed ^ 0x31acb4105ff327ab)),
            Kind::Sheep
        );
        let river_member_roll = hash(seed ^ 2_u64.wrapping_mul(0x517cc1b727220a95));
        let river_dx = (river_member_roll % 6) as i32 - ((river_member_roll >> 8) % 6) as i32;
        let river_dz =
            ((river_member_roll >> 16) % 6) as i32 - ((river_member_roll >> 24) % 6) as i32;
        assert_eq!((river_dx, river_dz), (2, 0));
        assert_eq!(world.biome_at(835, 142), 1);
        assert_eq!(world.biome_at(837, 142), 7);

        // Make all four deterministic pack columns equally standable.
        // River rejection must come from its spawn list, not missing grass,
        // collision, water, or insufficient light.
        for (dx, dz) in [(0, 0), (3, -1), (2, 0), (2, 1)] {
            let (x, z) = (835 + dx, 142 + dz);
            let y = world.surface_height_at(x, z).unwrap() + 1;
            world.import_block(x, y - 1, z, 2 << 4).unwrap();
            world.import_block(x, y, z, 0).unwrap();
            world.import_block(x, y + 1, z, 0).unwrap();
        }
        let player = PlayerPosition {
            x: 903.5,
            y: world.spawn_y(),
            z: 129.5,
        };
        let river_y = world.surface_height_at(837, 142).unwrap() + 1;
        let river_at = PlayerPosition {
            x: 837.5,
            y: f64::from(river_y),
            z: 142.5,
        };
        assert!(natural_spawn_location_ok(&world, river_at, &[player]));
        assert!(natural_spawn_body_ok(&world, Kind::Sheep, river_at, 1));
        let mut lighting = world.lighting_sampler();
        let light = lighting.light_at(837, river_y, 142);
        assert!(natural_spawn_species_light_ok(
            Kind::Sheep,
            42,
            (837, river_y, 142),
            light,
            now,
            true
        ));
        assert!(!natural_pack_member_biome_ok(
            &world,
            Kind::Sheep,
            (837, river_y, 142),
            true
        ));

        let mut mobs = Mobs::new_with_difficulty(&world, true, 2);
        let mut events = Vec::new();
        mobs.spawn_natural(now, &world, &mut lighting, &[player], &mut events);
        assert!(
            !mobs.entities.is_empty(),
            "the Plains origin must produce a Sheep"
        );
        assert_eq!(events.len(), mobs.entities.len());
        for mob in mobs.entities.values() {
            assert_eq!(mob.kind, Kind::Sheep);
            let x = mob.position.x.floor() as i32;
            let z = mob.position.z.floor() as i32;
            assert!(
                overworld_biome_allows_passive_species(world.biome_at(x, z), mob.kind),
                "pack member spawned in forbidden biome at ({x}, {z})"
            );
            assert_ne!((x, z), (837, 142), "River member bypassed its spawn list");
        }

        // C21: The same live pack loop must honor the *animal* cap, not only
        // the monster cap tested elsewhere. In Java 1.7.10 one player's
        // 17x17 eligible-chunk union gives floor(10 * 289 / 256) = 11.
        // Place existing cows away from the origin so body collisions cannot
        // mask an accidental cap overshoot.
        assert_eq!(natural_spawn_capacity(&[player], VANILLA_PASSIVE_CAP), 11);
        let filler = PlayerPosition {
            x: 4096.5,
            y: 65.0,
            z: 4096.5,
        };
        let spawn_with_animals = |preexisting: usize| {
            let mut capped = Mobs::new_with_difficulty(&world, true, 2);
            for _ in 0..preexisting {
                capped.insert(Kind::Cow, filler, false);
            }
            let mut packets = Vec::new();
            let mut sampler = world.lighting_sampler();
            capped.spawn_natural(now, &world, &mut sampler, &[player], &mut packets);
            assert_eq!(
                packets.iter().filter(|event| event.id == 0x0f).count(),
                capped.entities.len() - preexisting,
                "each live spawn must have exactly one Protocol 5 notification"
            );
            capped
                .entities
                .values()
                .filter(|mob| mob.kind.counts_toward_natural_cap(true))
                .count()
        };
        assert_eq!(
            spawn_with_animals(11),
            11,
            "a full animal cap must block new sheep"
        );
        assert_eq!(
            spawn_with_animals(10),
            11,
            "one free animal slot must admit exactly one sheep, not a full pack"
        );
    }

    #[test]
    fn swamp_slimes_obey_moon_phase_light_and_height_without_affecting_cave_slimes() {
        let full_moon = 18_000_u64;
        let new_moon = full_moon + 4 * 24_000;
        let mut full_moon_successes = 0;
        let mut half_moon_successes = 0;
        for seed in 0..8_192_u64 {
            if swamp_slime_spawn_ok(6, 60, full_moon, seed, (0, 0)) {
                full_moon_successes += 1;
            }
            // Mutated Swampland inherits the extra Slime spawn entry and
            // must pass the same moon, light and height gates as Swampland.
            assert_eq!(
                swamp_slime_spawn_ok(134, 60, full_moon, seed, (0, 0)),
                swamp_slime_spawn_ok(6, 60, full_moon, seed, (0, 0))
            );
            if swamp_slime_spawn_ok(6, 60, full_moon + 2 * 24_000, seed, (0, 0)) {
                half_moon_successes += 1;
            }
            assert!(!swamp_slime_spawn_ok(6, 60, new_moon, seed, (0, 0)));
            assert!(!swamp_slime_spawn_ok(134, 60, new_moon, seed, (0, 0)));
            assert!(!swamp_slime_spawn_ok(6, 60, full_moon, seed, (8, 0)));
            assert!(!swamp_slime_spawn_ok(6, 50, full_moon, seed, (0, 0)));
            assert!(!swamp_slime_spawn_ok(6, 70, full_moon, seed, (0, 0)));
            assert!(!swamp_slime_spawn_ok(134, 70, full_moon, seed, (0, 0)));
            assert!(!swamp_slime_spawn_ok(1, 60, full_moon, seed, (0, 0)));
        }
        assert!(full_moon_successes > 0);
        assert!(half_moon_successes > 0);
        assert!(half_moon_successes < full_moon_successes);
        // Underground slime chunks remain valid at Y=39 independently of
        // the lunar phase; Y=40 is outside the cave-only exemption.
        let chunk_x = (0..64).find(|&x| is_slime_chunk(0, x, 0)).unwrap();
        assert!(is_slime_cave_location(0, chunk_x * 16, 39, 0));
        assert!(!is_slime_cave_location(0, chunk_x * 16, 40, 0));
    }

    #[test]
    fn cave_slimes_require_per_attempt_one_in_ten_roll_after_chunk_selection() {
        let slime_chunk = (0..64).find(|&x| is_slime_chunk(0, x, 0)).unwrap();
        let non_slime_chunk = (0..64).find(|&x| !is_slime_chunk(0, x, 0)).unwrap();
        let x = slime_chunk * 16;
        // A slime chunk is not a guaranteed spawn: only one in ten
        // independently sampled candidate rolls can pass at Y < 40.
        assert_eq!(
            (0..100_u64)
                .filter(|&roll| slime_cave_spawn_ok(0, x, 39, 0, roll))
                .count(),
            10
        );
        assert!((0..100_u64).all(|roll| !slime_cave_spawn_ok(0, x, 40, 0, roll)));
        assert!(
            (0..100_u64).all(|roll| { !slime_cave_spawn_ok(0, non_slime_chunk * 16, 39, 0, roll) })
        );
        // Block-to-chunk conversion must continue to use floor division.
        assert_eq!(
            slime_cave_spawn_ok(0, -1, 39, 0, 0),
            is_slime_chunk(0, -1, 0)
        );
    }

    #[test]
    fn natural_spawn_coordinate_offsets_reject_overflow_and_invalid_positions() {
        assert_eq!(natural_spawn_offset_block(0.5, 24), Some(24));
        assert_eq!(natural_spawn_offset_block(-0.5, -24), Some(-25));
        assert_eq!(natural_spawn_offset_block(f64::from(i32::MAX), 1), None);
        assert_eq!(natural_spawn_offset_block(f64::from(i32::MIN), -1), None);
        assert_eq!(
            natural_spawn_offset_block(f64::from(i32::MAX) + 1.0, -1),
            None
        );
        assert_eq!(
            natural_spawn_offset_block(f64::from(i32::MAX) - 1.0, 1),
            Some(i32::MAX)
        );
        assert_eq!(
            natural_spawn_offset_block(f64::from(i32::MIN) + 1.0, -1),
            Some(i32::MIN)
        );
        assert_eq!(natural_spawn_offset_block(f64::NAN, 0), None);
        assert_eq!(natural_spawn_offset_block(f64::INFINITY, 0), None);
    }

    #[test]
    fn natural_spawn_offsets_stay_inside_the_bounded_search_radius() {
        let mut reached_outer_band = [false; 4];
        for seed in 0_u64..8192 {
            let (dx, dz) = natural_spawn_horizontal_offset(seed);
            let horizontal_distance = f64::from(dx).hypot(f64::from(dz));
            assert!((24.0..=128.0).contains(&horizontal_distance));
            // The outer eligible band must be reachable in every direction;
            // a previous 88-block maximum silently excluded it entirely.
            if dx >= 110 {
                reached_outer_band[0] = true;
            }
            if dx <= -110 {
                reached_outer_band[1] = true;
            }
            if dz >= 110 {
                reached_outer_band[2] = true;
            }
            if dz <= -110 {
                reached_outer_band[3] = true;
            }
        }
        assert!(
            reached_outer_band.iter().all(|reached| *reached),
            "outer eligible spawn band must be sampled in all four directions"
        );
    }

    #[test]
    fn natural_spawn_skips_outer_border_chunks_but_counts_them_for_caps() {
        let player = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        let candidate = |x: f64, z: f64| PlayerPosition { x, z, ..player };
        // The cap includes 17x17 chunks; spawning only uses the 15x15
        // interior. Negative coordinates must use floor division.
        assert_eq!(natural_mob_cap(&[player], 70), 79);
        assert!(natural_spawn_chunk_eligible(
            candidate(127.5, 0.5),
            &[player]
        ));
        assert!(natural_spawn_chunk_eligible(
            candidate(-111.5, 0.5),
            &[player]
        ));
        assert!(!natural_spawn_chunk_eligible(
            candidate(128.5, 0.5),
            &[player]
        ));
        assert!(!natural_spawn_chunk_eligible(
            candidate(-112.5, 0.5),
            &[player]
        ));
        assert!(!natural_spawn_chunk_eligible(
            candidate(0.5, -112.5),
            &[player]
        ));
        // A chunk on one player's border may be interior to another.
        let second = candidate(-128.5, 0.5);
        assert!(natural_spawn_chunk_eligible(
            candidate(-112.5, 0.5),
            &[player, second]
        ));
        assert!(!natural_spawn_chunk_eligible(candidate(0.5, 0.5), &[]));
    }

    #[test]
    fn natural_spawn_24_block_exclusion_is_strict_for_players_and_world_spawn() {
        let world = World::natural(42);
        let y = world.spawn_y();
        let at = |x: f64| PlayerPosition { x, y, z: 0.5 };
        let player = at(400.5);
        // The 1.7.10 nearest-player check excludes exactly 24 blocks, not
        // just distances strictly smaller than 24.
        assert!(!natural_spawn_location_ok(&world, at(423.5), &[player]));
        assert!(!natural_spawn_location_ok(&world, at(424.5), &[player]));
        assert!(natural_spawn_location_ok(&world, at(424.501), &[player]));
        // A more distant second player must not override the closest one.
        assert!(!natural_spawn_location_ok(
            &world,
            at(424.5),
            &[at(500.5), player]
        ));

        // The world-spawn point at (0.5, spawn_y, 0.5) has its own 24-block
        // exclusion, even when the nearest online player is farther away.
        let far_player = at(64.5);
        assert!(!natural_spawn_location_ok(&world, at(23.5), &[far_player]));
        assert!(!natural_spawn_location_ok(&world, at(24.5), &[far_player]));
        assert!(natural_spawn_location_ok(&world, at(24.501), &[far_player]));
    }

    #[test]
    fn natural_spawn_128_block_outer_radius_is_three_dimensional() {
        // The outer limit is a 3D sphere, not a horizontal radius.
        // Keep X/Z in the same eligible chunk while varying only height.
        let world = World::natural(42);
        let player = PlayerPosition {
            x: 400.5,
            y: 200.0,
            z: 400.5,
        };
        let candidate = |y: f64| PlayerPosition { y, ..player };
        assert_eq!(distance_to_players(candidate(72.0), &[player]), 128.0);
        assert!(natural_spawn_location_ok(
            &world,
            candidate(72.0),
            &[player]
        ));
        assert!(!natural_spawn_location_ok(
            &world,
            candidate(71.999),
            &[player]
        ));
        assert!(natural_spawn_location_ok(
            &world,
            candidate(72.001),
            &[player]
        ));

        // A second, closer player can exclude an otherwise eligible position.
        let near = PlayerPosition { y: 96.0, ..player };
        assert!(!natural_spawn_location_ok(
            &world,
            candidate(72.0),
            &[player, near]
        ));
        let outside_inner = PlayerPosition { y: 97.0, ..player };
        assert!(natural_spawn_location_ok(
            &world,
            candidate(72.0),
            &[player, outside_inner]
        ));
    }

    #[test]
    fn natural_spawn_location_rejects_border_even_within_distance_limit() {
        let world = World::natural(42);
        let y = world.spawn_y();
        let player = PlayerPosition {
            x: 400.5,
            y,
            z: 0.5,
        };
        // Player chunk 25, candidate chunk 17: exactly eight chunks west.
        // Its 113-block distance passes the radius check, but not the
        // 1.7.10 interior-chunk eligibility check.
        let border = PlayerPosition { x: 287.5, ..player };
        let interior = PlayerPosition { x: 288.5, ..player };
        assert!((24.0..=128.0).contains(&distance_to_players(border, &[player])));
        assert!(!natural_spawn_location_ok(&world, border, &[player]));
        assert!(natural_spawn_location_ok(&world, interior, &[player]));
    }

    #[test]
    fn mob_cap_uses_unique_17_by_17_chunks_not_player_count() {
        let a = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        let b = PlayerPosition { x: 16.5, ..a };
        // 1.7.10 uses 17x17 counted chunks but a 256 divisor.
        assert_eq!(natural_mob_cap(&[a], 70), 79);
        assert_eq!(natural_mob_cap(&[a], 10), 11);
        assert_eq!(natural_mob_cap(&[a, a], 70), 79);
        // One-chunk X offset adds 17 previously uncounted chunks.
        assert_eq!(natural_mob_cap(&[a, b], 70), 83);
        assert_eq!(natural_mob_cap(&[], 70), 0);
        let distant = PlayerPosition { x: 512.5, ..a };
        // Two disjoint 17x17 areas must count all 578 chunks once.
        assert_eq!(natural_spawn_capacity(&[a, distant], 70), 158);
        assert_eq!(natural_spawn_capacity(&[a, distant], 10), 22);
        assert_eq!(natural_spawn_capacity(&[a, a], 70), 79);
        // Negative block coordinates must floor to the correct chunk.
        let west = PlayerPosition { x: -0.5, ..a };
        assert_eq!(natural_mob_cap(&[a, west], 70), 83);
    }

    #[test]
    fn natural_spawn_live_pack_respects_multiplayer_chunk_union_cap() {
        // The live spawn loop must use the 17x17 chunk UNION, not a
        // per-player count or the cap of just the first player. Keep all
        // pre-existing mobs far from both spawn origins so their collision
        // boxes do not suppress an otherwise eligible pack.
        let world = World::natural(0);
        let near = PlayerPosition {
            x: 512.5,
            y: world.spawn_y(),
            z: 512.5,
        };
        let distant = PlayerPosition { x: 1024.5, ..near };
        assert_eq!(natural_spawn_capacity(&[near], VANILLA_HOSTILE_CAP), 79);
        assert_eq!(
            natural_spawn_capacity(&[near, distant], VANILLA_HOSTILE_CAP),
            158
        );

        let filler = PlayerPosition {
            x: 4096.5,
            y: 65.0,
            z: 4096.5,
        };
        let seeded_mobs = |count| {
            let mut mobs = Mobs::new_with_difficulty(&world, true, 2);
            for _ in 0..count {
                mobs.insert(Kind::Zombie, filler, false);
            }
            mobs
        };
        let spawn_once = |mobs: &mut Mobs, players: &[PlayerPosition]| {
            let mut events = Vec::new();
            let mut lighting = world.lighting_sampler();
            mobs.spawn_natural(18_040, &world, &mut lighting, players, &mut events);
            events
        };

        // At the single-player limit, the same deterministic tick cannot
        // create a mob or send a Protocol 5 spawn packet.
        let mut single = seeded_mobs(79);
        assert!(spawn_once(&mut single, &[near]).is_empty());
        assert_eq!(single.entities.len(), 79);

        // The distant second player contributes a disjoint 17x17 area.
        // With 79 existing hostiles, the natural pack must still be eligible.
        let mut expanded = seeded_mobs(79);
        let expanded_events = spawn_once(&mut expanded, &[near, distant]);
        assert!(
            expanded.entities.len() > 79,
            "a disjoint second player must increase the live spawn budget"
        );
        assert!(expanded_events.iter().any(|event| event.id == 0x0f));

        // Near the expanded limit, a multi-member pack may create exactly
        // one more mob, even when the selected species permits a larger pack.
        let mut nearly_full = seeded_mobs(157);
        let limited_events = spawn_once(&mut nearly_full, &[near, distant]);
        assert_eq!(nearly_full.entities.len(), 158);
        assert_eq!(
            limited_events
                .iter()
                .filter(|event| event.id == 0x0f)
                .count(),
            1
        );
    }

    #[test]
    fn natural_spawn_live_pack_respects_overlapping_player_chunk_caps() {
        // Two players one chunk apart share 16x17 chunks. Their union is
        // 306 chunks, not 578: the 1.7.10 hostile cap is 83, not 158.
        // Exercise the real spawn loop rather than only natural_mob_cap.
        let world = World::natural(0);
        let first = PlayerPosition {
            x: 512.5,
            y: world.spawn_y(),
            z: 512.5,
        };
        let adjacent = PlayerPosition { x: 528.5, ..first };
        let diagonal = PlayerPosition {
            x: 640.5,
            z: 640.5,
            ..first
        };
        assert_eq!(
            natural_spawn_capacity(&[first, adjacent], VANILLA_HOSTILE_CAP),
            83
        );
        assert_eq!(
            natural_spawn_capacity(&[first, diagonal], VANILLA_HOSTILE_CAP),
            135
        );

        let filler = PlayerPosition {
            x: 4096.5,
            y: 65.0,
            z: 4096.5,
        };
        let seeded_mobs = |count| {
            let mut mobs = Mobs::new_with_difficulty(&world, true, 2);
            for _ in 0..count {
                mobs.insert(Kind::Zombie, filler, false);
            }
            mobs
        };
        let spawn_once = |mobs: &mut Mobs, players: &[PlayerPosition]| {
            let mut events = Vec::new();
            let mut lighting = world.lighting_sampler();
            mobs.spawn_natural(18_040, &world, &mut lighting, players, &mut events);
            events
        };

        // At the exact union cap, no pack may create a mob or a Protocol 5
        // spawn packet, even though two players are online.
        for (players, cap) in [(vec![first, adjacent], 83), (vec![first, diagonal], 135)] {
            let mut full = seeded_mobs(cap);
            assert!(spawn_once(&mut full, &players).is_empty());
            assert_eq!(full.entities.len(), cap);

            let mut almost_full = seeded_mobs(cap - 1);
            let events = spawn_once(&mut almost_full, &players);
            let spawned = almost_full.entities.len() - (cap - 1);
            assert!(
                spawned <= 1,
                "a pack must not exceed the overlapping union cap"
            );
            assert_eq!(
                events.iter().filter(|event| event.id == 0x0f).count(),
                spawned,
                "each newly spawned mob needs one Protocol 5 spawn event"
            );
        }
    }

    #[test]
    fn natural_mob_cap_diagonal_overlap_and_border_membership() {
        let a = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        // An eight-chunk diagonal offset overlaps the two 17x17 squares
        // in exactly 9x9 chunks. Count the union, not 2 * 289 chunks.
        let b = PlayerPosition {
            x: 128.5,
            z: 128.5,
            ..a
        };
        assert_eq!(natural_mob_cap(&[a, b], 70), 135);
        assert_eq!(natural_mob_cap(&[b, a, a], 70), 135);
        assert_eq!(natural_mob_cap(&[a, b], 10), 19);
        assert_eq!(natural_spawn_capacity(&[a, b], 70), 135);

        let at = |x: f64, z: f64| PlayerPosition { x, z, ..a };
        // Chunk (8, 0) is on both players' outer border and cannot spawn.
        assert!(!natural_spawn_chunk_eligible(at(128.5, 0.5), &[a, b]));
        // Chunk (8, 1) is on A's border but inside B's 15x15 area.
        assert!(natural_spawn_chunk_eligible(at(128.5, 16.5), &[a, b]));
        // Chunk (7, 0) remains eligible through A's interior.
        assert!(natural_spawn_chunk_eligible(at(112.5, 0.5), &[a, b]));
    }

    #[test]
    fn natural_mob_cap_handles_world_border_signed_coordinates() {
        // The 17x17 union extends beyond a player's chunk at the world edge.
        // Both signs must remain valid without integer overflow or saturation.
        let edge = |x: f64, z: f64| PlayerPosition { x, y: 65.0, z };
        let limit = f64::from(crate::world::WORLD_LIMIT);
        let max = edge(limit - 0.5, limit - 0.5);
        let min = edge(-limit, -limit);
        assert_eq!(natural_mob_cap(&[max], 70), 79);
        assert_eq!(natural_mob_cap(&[min], 10), 11);
        assert_eq!(natural_mob_cap(&[max, max], 70), 79);
        assert_eq!(natural_mob_cap(&[min, max], 70), 158);
        assert!(natural_spawn_chunk_eligible(max, &[max]));
        assert!(natural_spawn_chunk_eligible(min, &[min]));

        // The positive border is exclusive, but the negative border is inclusive.
        // Out-of-world coordinates must not protect mobs from despawning,
        // or make a candidate chunk eligible.
        for outside in [
            edge(limit, 0.5),
            edge(-limit - 0.5, 0.5),
            edge(0.5, limit),
            edge(0.5, -limit - 0.5),
            edge(f64::from(i32::MAX), 0.5),
            edge(f64::from(i32::MIN), 0.5),
        ] {
            assert_eq!(natural_mob_cap(&[outside], 70), 0);
            assert_eq!(natural_mob_cap(&[max, outside], 70), 79);
            assert!(!natural_spawn_chunk_eligible(outside, &[outside]));
            assert!(!natural_spawn_chunk_eligible(outside, &[max]));
            assert_eq!(distance_to_players(max, &[outside, max]), 0.0);
            assert_eq!(distance_to_players(max, &[outside]), f64::INFINITY);
        }
        // Out-of-height players at valid X/Z still count for vanilla caps.
        let above = PlayerPosition { y: 300.0, ..min };
        assert_eq!(natural_mob_cap(&[above], 70), 79);
    }

    #[test]
    fn natural_spawn_ignores_malformed_player_chunks() {
        let valid = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        let invalid = [
            PlayerPosition {
                x: f64::NAN,
                ..valid
            },
            PlayerPosition {
                z: f64::INFINITY,
                ..valid
            },
            PlayerPosition {
                y: f64::NEG_INFINITY,
                ..valid
            },
            PlayerPosition {
                x: f64::from(i32::MAX) + 1.0,
                ..valid
            },
            PlayerPosition {
                z: f64::from(i32::MIN) - 1.0,
                ..valid
            },
        ];
        for malformed in invalid {
            assert_eq!(natural_mob_cap(&[malformed], 70), 0);
            assert_eq!(natural_mob_cap(&[valid, malformed], 70), 79);
            assert!(!natural_spawn_chunk_eligible(malformed, &[valid]));
            assert!(!natural_spawn_chunk_eligible(valid, &[malformed]));
            assert!(natural_spawn_chunk_eligible(valid, &[valid, malformed]));
        }
        // Java 1.7.10 derives the eligible chunk union from player X/Z,
        // including players below the world or above build height.
        for y in [-1.0, 256.0, 300.0] {
            let out_of_height = PlayerPosition { y, ..valid };
            assert_eq!(natural_mob_cap(&[out_of_height], 70), 79);
            assert!(natural_spawn_chunk_eligible(valid, &[out_of_height]));
        }
    }

    #[test]
    fn adult_loot_varies_with_entity_but_respects_vanilla_common_ranges() {
        let at = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        let mut observed_cow_leather = false;
        let mut observed_chicken_feathers = false;
        for id in 500_000..500_080 {
            for (kind, item_id, low, high) in [
                (Kind::Cow, 363, 1, 3),
                (Kind::Pig, 319, 1, 3),
                (Kind::Chicken, 365, 1, 1),
                (Kind::Sheep, 35, 1, 1),
                (Kind::Wither, 399, 1, 1),
            ] {
                let mut mobs = Mobs {
                    next_id: id,
                    ..Mobs::default()
                };
                mobs.insert(kind, at, false);
                let mob = mobs.entities[&id];
                let (stack, _) = mob.death_drop().expect("adult primary drop");
                assert_eq!(stack.id, item_id);
                assert!((low..=high).contains(&stack.count));
                for (extra, _) in mob.extra_death_drops() {
                    assert!(extra.count >= 1 && extra.count <= 2);
                    if kind == Kind::Cow {
                        assert_eq!(extra.id, 334);
                        observed_cow_leather = true;
                    }
                    if kind == Kind::Chicken {
                        assert_eq!(extra.id, 288);
                        observed_chicken_feathers = true;
                    }
                }
            }
        }
        assert!(observed_cow_leather);
        assert!(observed_chicken_feathers);
    }

    #[test]
    fn a_player_kill_enqueues_secondary_loot_exactly_once() {
        let at = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        let mut mobs = Mobs {
            next_id: BASE_ID,
            ..Mobs::default()
        };
        mobs.insert(Kind::Cow, at, false);
        let id = mobs.next_id - 1;
        mobs.entities.get_mut(&id).unwrap().health = 1;
        let expected = mobs.entities[&id].extra_death_drops().len();
        let hit = mobs.player_attack(id, at, None, 10).unwrap();
        assert!(hit.drop.is_some());
        assert_eq!(mobs.take_drops().len(), expected);
        assert!(mobs.player_attack(id, at, None, 20).is_none());
        assert!(mobs.take_drops().is_empty());
    }

    #[test]
    fn simultaneous_slime_splits_share_ids_with_mobs_arrows_xp_and_rejoins() {
        // ADD-045 / C27: both deaths happen in one shared Mob state, with
        // other entity categories allocated between the two split batches.
        let world = World::natural(20_261_027);
        let path = std::env::temp_dir().join(format!(
            "industrialrust-add045-{}-{:?}.mobs.json",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_file(&path);
        let mut mobs = Mobs::load_or_new(&world, true, 2, &path).unwrap();
        let at = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        let slime_id = mobs.next_id;
        mobs.insert_sized(Kind::Slime, at, false, 4);
        let magma_id = mobs.next_id;
        mobs.insert_sized(Kind::MagmaCube, PlayerPosition { x: 3.5, ..at }, false, 4);

        // Kill through the real player-attack path rather than manually
        // removing the parent: destruction must precede every child spawn.
        mobs.entities.get_mut(&slime_id).unwrap().health = 1;
        let slime_start = mobs.next_id;
        let slime_death = mobs.player_attack(slime_id, at, None, 20).unwrap();
        assert_eq!(slime_death.events[0].id, 0x1a);
        assert_eq!(slime_death.events[1].id, 0x13);
        assert_eq!(
            slime_death.events[1].body,
            multiplayer::destroy(slime_id).body
        );
        let slime_children: Vec<_> = slime_death.events.into_iter().skip(2).collect();
        assert!((2..=4).contains(&slime_children.len()));
        let after_slime_split = mobs.next_id;
        // A delayed/replayed lethal hit cannot split an already removed parent.
        assert!(mobs.player_attack(slime_id, at, None, 21).is_none());
        assert_eq!(mobs.next_id, after_slime_split);

        let cow_id = mobs.next_id;
        let cow = mobs.insert(Kind::Cow, at, false);
        let xp_id = mobs.next_id;
        let xp = mobs.spawn_xp(at, 5).unwrap();
        let arrow_id = mobs.next_id;
        let arrow = mobs.fire_arrow(None, at, 0.0, 0.0, 1.0, 2).unwrap();

        mobs.entities.get_mut(&magma_id).unwrap().health = 1;
        let magma_start = mobs.next_id;
        let magma_death = mobs
            .player_attack(magma_id, PlayerPosition { x: 3.5, ..at }, None, 21)
            .unwrap();
        assert_eq!(magma_death.events[0].id, 0x1a);
        assert_eq!(magma_death.events[1].id, 0x13);
        assert_eq!(
            magma_death.events[1].body,
            multiplayer::destroy(magma_id).body
        );
        let magma_children: Vec<_> = magma_death.events.into_iter().skip(2).collect();
        assert!((2..=4).contains(&magma_children.len()));
        let after_magma_split = mobs.next_id;
        assert!(mobs
            .player_attack(magma_id, PlayerPosition { x: 3.5, ..at }, None, 22)
            .is_none());
        assert_eq!(mobs.next_id, after_magma_split);

        // Protocol 5 entity spawns must encode exactly the ID allocated by
        // the server, including each child and the interleaved categories.
        let assert_packet = |event: &Event, packet_id: u32, entity_id: i32| {
            let mut encoded = Vec::new();
            write_varint(entity_id as u32, &mut encoded);
            assert_eq!(event.id, packet_id);
            assert!(event.body.starts_with(&encoded), "entity {entity_id}");
        };
        for (offset, event) in slime_children.iter().enumerate() {
            assert_packet(event, 0x0f, slime_start + offset as i32);
        }
        assert_packet(&cow, 0x0f, cow_id);
        assert_packet(&xp, 0x11, xp_id);
        assert_packet(&arrow, 0x0e, arrow_id);
        for (offset, event) in magma_children.iter().enumerate() {
            assert_packet(event, 0x0f, magma_start + offset as i32);
        }

        let ids: std::collections::BTreeSet<_> = mobs
            .entities
            .keys()
            .chain(mobs.arrows.keys())
            .chain(mobs.orbs.keys())
            .copied()
            .collect();
        let total = mobs.entities.len() + mobs.arrows.len() + mobs.orbs.len();
        assert_eq!(ids.len(), total, "entity IDs overlap between categories");
        assert!(!ids.contains(&slime_id));
        assert!(!ids.contains(&magma_id));
        assert!(ids.iter().all(|id| *id >= BASE_ID && *id < mobs.next_id));

        // Repeated join snapshots must reuse the same authoritative entity
        // IDs; this unit test does not replace multi-client socket E2E.
        let snapshot: Vec<_> = mobs
            .spawn_events()
            .map(|event| (event.id, event.body))
            .collect();
        assert_eq!(snapshot.len(), total);
        for id in &ids {
            let mut encoded = Vec::new();
            write_varint(*id as u32, &mut encoded);
            assert_eq!(
                snapshot
                    .iter()
                    .filter(|(packet, body)| {
                        matches!(*packet, 0x0e | 0x0f | 0x11) && body.starts_with(&encoded)
                    })
                    .count(),
                1,
                "entity {id} is missing or duplicated in the join snapshot"
            );
        }
        let second_client: Vec<_> = mobs
            .spawn_events()
            .map(|event| (event.id, event.body))
            .collect();
        assert_eq!(second_client, snapshot);

        mobs.save(&world).unwrap();
        let mut reloaded = Mobs::load_or_new(&world, true, 2, &path).unwrap();
        let after_restart: Vec<_> = reloaded
            .spawn_events()
            .map(|event| (event.id, event.body))
            .collect();
        assert_eq!(after_restart, snapshot);
        assert_eq!(reloaded.next_id, mobs.next_id);
        // Freed parent IDs must stay retired after a restart. A new entity
        // continues the same global sequence rather than filling old holes.
        let next_after_restart = reloaded.next_id;
        assert!(next_after_restart > *ids.iter().max().unwrap());
        let new_cow = reloaded.insert(Kind::Cow, at, false);
        assert_packet(&new_cow, 0x0f, next_after_restart);
        assert_eq!(reloaded.next_id, next_after_restart + 1);
        assert!(!ids.contains(&next_after_restart));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn slime_split_at_entity_id_limit_never_reuses_or_wraps_ids() {
        let at = PlayerPosition::default();
        let mut mobs = Mobs {
            next_id: 999_998,
            ..Mobs::default()
        };
        let parent_id = mobs.next_id;
        mobs.insert_sized(Kind::Slime, at, false, 4);
        let parent = mobs.entities[&parent_id];
        mobs.entities.get_mut(&parent_id).unwrap().health = 1;
        let death = mobs.player_attack(parent_id, at, None, 20).unwrap();
        // Death status, parent destroy, and exactly one remaining child ID.
        assert_eq!(death.events.len(), 3);
        assert_eq!(death.events[0].id, 0x1a);
        assert_eq!(death.events[1].body, multiplayer::destroy(parent_id).body);
        assert_eq!(death.events[2].id, 0x0f);
        assert_eq!(mobs.next_id, 1_000_000);
        assert!(!mobs.entities.contains_key(&parent_id));
        assert!(mobs.entities.contains_key(&999_999));
        assert!(mobs.player_attack(parent_id, at, None, 21).is_none());
        assert!(mobs.split(parent).is_empty());
        assert!(mobs.spawn_xp(at, 1).is_none());
        assert!(mobs.fire_arrow(None, at, 0.0, 0.0, 1.0, 2).is_none());
    }

    #[test]
    fn concurrent_slime_and_magma_deaths_keep_ids_unique_under_shared_mob_lock() {
        // Two session workers may submit lethal hits at the same instant.
        // The server serializes access to its shared Mobs state with a mutex;
        // both split batches must still allocate distinct Protocol 5 IDs.
        let at = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        let magma_at = PlayerPosition { x: 3.5, ..at };
        let mut state = Mobs {
            next_id: BASE_ID,
            ..Mobs::default()
        };
        let slime_id = state.next_id;
        state.insert_sized(Kind::Slime, at, false, 4);
        let magma_id = state.next_id;
        state.insert_sized(Kind::MagmaCube, magma_at, false, 4);
        state.entities.get_mut(&slime_id).unwrap().health = 1;
        state.entities.get_mut(&magma_id).unwrap().health = 1;

        let shared = std::sync::Mutex::new(state);
        let start = std::sync::Barrier::new(3);
        let (slime_events, magma_events) = std::thread::scope(|scope| {
            let slime = scope.spawn(|| {
                start.wait();
                shared
                    .lock()
                    .unwrap()
                    .player_attack(slime_id, at, None, 20)
                    .unwrap()
                    .events
            });
            let magma = scope.spawn(|| {
                start.wait();
                shared
                    .lock()
                    .unwrap()
                    .player_attack(magma_id, magma_at, None, 20)
                    .unwrap()
                    .events
            });
            start.wait();
            (slime.join().unwrap(), magma.join().unwrap())
        });

        for (parent_id, events) in [(slime_id, &slime_events), (magma_id, &magma_events)] {
            assert_eq!(events[0].id, 0x1a);
            assert_eq!(events[1].body, multiplayer::destroy(parent_id).body);
        }
        let children: Vec<_> = slime_events
            .iter()
            .skip(2)
            .chain(magma_events.iter().skip(2))
            .collect();
        assert!((4..=8).contains(&children.len()));
        let mobs = shared.into_inner().unwrap();
        assert_eq!(mobs.entities.len(), children.len());
        assert!(!mobs.entities.contains_key(&slime_id));
        assert!(!mobs.entities.contains_key(&magma_id));
        assert_eq!(mobs.next_id, BASE_ID + 2 + children.len() as i32);

        // Every child must appear in the actual spawn event stream exactly
        // once, regardless of which thread obtained the lock first.
        for (&id, mob) in &mobs.entities {
            assert_eq!(mob.id, id);
            let mut encoded = Vec::new();
            write_varint(id as u32, &mut encoded);
            assert_eq!(
                children
                    .iter()
                    .filter(|event| event.id == 0x0f && event.body.starts_with(&encoded))
                    .count(),
                1,
                "concurrent split entity {id} is missing or duplicated"
            );
        }
    }

    #[test]
    fn concurrent_duplicate_lethal_hits_split_the_same_parent_only_once() {
        // Two clients can attack the same low-health slime in one server tick.
        // The shared Mobs mutex must serialize the death transition so the
        // removed parent cannot allocate a second batch of child IDs.
        let at = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        let mut state = Mobs {
            next_id: BASE_ID,
            ..Mobs::default()
        };
        let parent_id = state.next_id;
        state.insert_sized(Kind::Slime, at, false, 4);
        state.entities.get_mut(&parent_id).unwrap().health = 1;

        let shared = std::sync::Mutex::new(state);
        let start = std::sync::Barrier::new(3);
        let (first, second) = std::thread::scope(|scope| {
            let first = scope.spawn(|| {
                start.wait();
                shared
                    .lock()
                    .unwrap()
                    .player_attack(parent_id, at, None, 20)
            });
            let second = scope.spawn(|| {
                start.wait();
                shared
                    .lock()
                    .unwrap()
                    .player_attack(parent_id, at, None, 20)
            });
            start.wait();
            (first.join().unwrap(), second.join().unwrap())
        });

        let attacks = [first, second];
        assert_eq!(
            attacks.iter().filter(|attack| attack.is_some()).count(),
            1,
            "a second simultaneous attack must not kill the same parent twice"
        );
        let death = attacks.into_iter().flatten().next().unwrap();
        assert_eq!(death.events[0].id, 0x1a);
        assert_eq!(death.events[1].id, 0x13);
        assert_eq!(death.events[1].body, multiplayer::destroy(parent_id).body);

        let mobs = shared.into_inner().unwrap();
        let children = death.events.len() - 2;
        assert!((2..=4).contains(&children));
        assert_eq!(mobs.entities.len(), children);
        assert!(!mobs.entities.contains_key(&parent_id));
        assert_eq!(mobs.next_id, BASE_ID + 1 + children as i32);
        for (&id, mob) in &mobs.entities {
            assert_eq!(mob.id, id);
            let mut encoded = Vec::new();
            write_varint(id as u32, &mut encoded);
            assert_eq!(
                death.events[2..]
                    .iter()
                    .filter(|event| event.id == 0x0f && event.body.starts_with(&encoded))
                    .count(),
                1,
                "child {id} must have exactly one Protocol 5 spawn event"
            );
        }
    }

    #[test]
    fn split_snapshots_reject_cross_category_id_aliases_after_restart() {
        // ADD-045: a persisted split child must never share a Protocol 5 ID
        // with an arrow or XP orb, even if the snapshot was corrupted.
        let world = World::natural(20_261_028);
        let path = std::env::temp_dir().join(format!(
            "industrialrust-add045-alias-{}-{:?}.mobs.json",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_file(&path);
        let at = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        let mut mobs = Mobs::load_or_new(&world, true, 2, &path).unwrap();
        let parent_id = mobs.next_id;
        mobs.insert_sized(Kind::Slime, at, false, 4);
        mobs.entities.get_mut(&parent_id).unwrap().health = 1;
        mobs.player_attack(parent_id, at, None, 20).unwrap();
        let child_id = *mobs.entities.keys().next().unwrap();
        assert_ne!(child_id, parent_id);

        let arrow_id = mobs.next_id;
        assert!(mobs.fire_arrow(None, at, 0.0, 0.0, 1.0, 2).is_some());
        let orb_id = mobs.next_id;
        assert!(mobs.spawn_xp(at, 5).is_some());
        mobs.save(&world).unwrap();
        assert!(Mobs::load_or_new(&world, true, 2, &path).is_ok());

        // Mob/arrow alias: keep the arrow's internal ID consistent with its
        // map key, so rejection specifically exercises cross-category checks.
        let original_arrow = mobs.arrows.remove(&arrow_id).unwrap();
        mobs.arrows.insert(
            child_id,
            Arrow {
                id: child_id,
                ..original_arrow
            },
        );
        mobs.save(&world).unwrap();
        assert!(Mobs::load_or_new(&world, true, 2, &path).is_err());
        mobs.arrows.remove(&child_id);
        mobs.arrows.insert(arrow_id, original_arrow);

        // Arrow/orb alias: no Mob key overlaps this ID, so the third pair of
        // category checks cannot be accidentally covered by the first one.
        let original_orb = mobs.orbs.remove(&orb_id).unwrap();
        mobs.orbs.insert(arrow_id, original_orb);
        mobs.save(&world).unwrap();
        assert!(Mobs::load_or_new(&world, true, 2, &path).is_err());
        mobs.orbs.remove(&arrow_id);
        mobs.orbs.insert(orb_id, original_orb);

        // A backward allocator cursor must also be rejected, even with
        // otherwise unique keys across all three categories.
        let next_id = mobs.next_id;
        mobs.next_id = orb_id;
        mobs.save(&world).unwrap();
        assert!(Mobs::load_or_new(&world, true, 2, &path).is_err());
        mobs.next_id = next_id;
        mobs.save(&world).unwrap();
        assert!(Mobs::load_or_new(&world, true, 2, &path).is_ok());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn eggs_and_slime_splits_share_the_current_loaded_mob_limit() {
        let world = World::new();
        let at = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        let mut mobs = Mobs {
            next_id: BASE_ID,
            ..Mobs::default()
        };
        for _ in 0..129 {
            mobs.insert(Kind::Cow, at, false);
        }
        assert!(mobs.hatch_egg(&world, at).is_some());
        mobs.insert_sized(Kind::Slime, at, false, 4);
        let parent = mobs.entities.remove(&(mobs.next_id - 1)).unwrap();
        assert!(!mobs.split(parent).is_empty());
        mobs.enabled = true;
        mobs.next_id = 1_000_000;
        assert!(mobs.hatch_egg(&world, at).is_none());
        assert!(mobs.spawn_xp(at, 5).is_none());
        assert!(mobs.fire_arrow(None, at, 0.0, 0.0, 1.0, 1).is_none());
        assert!(mobs.summon_boss(&world, 64, at).is_none());
        assert!(mobs.split(parent).is_empty());
    }

    #[test]
    fn saddled_horses_and_pigs_return_one_saddle_on_death() {
        let at = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        for kind in [Kind::Horse, Kind::Pig] {
            let mut mobs = Mobs {
                next_id: BASE_ID,
                ..Mobs::default()
            };
            mobs.insert(kind, at, false);
            let id = mobs.next_id - 1;
            let animal = mobs.entities.get_mut(&id).unwrap();
            animal.saddled = true;
            animal.health = 1;
            assert!(mobs.player_attack(id, at, None, 20).is_some());
            let loot = mobs.take_drops();
            assert_eq!(loot.len(), 1);
            assert_eq!(loot[0].0.id, 329);
            assert_eq!(loot[0].0.count, 1);
            assert!(mobs.player_attack(id, at, None, 40).is_none());
            assert!(mobs.take_drops().is_empty());
        }
    }

    #[test]
    fn horse_pack_validation_follows_the_1710_container_rules() {
        let saddle = Some(Stack {
            id: HorsePack::SADDLE_ITEM,
            count: 1,
            damage: 0,
            nbt: None,
        });
        let armor = Some(Stack {
            id: 418,
            count: 1,
            damage: 0,
            nbt: None,
        });
        let grass = Some(Stack {
            id: 2,
            count: 7,
            damage: 0,
            nbt: None,
        });
        // Slot lengths follow EntityHorse.getSizeInventory (2 or 17).
        let mut pack = HorsePack::default();
        assert_eq!(pack.storage_len(), 2);
        pack.has_chest = true;
        assert_eq!(pack.storage_len(), 2 + HORSE_CHEST_SLOTS);

        // Plain horse: saddle + armour, no chest region exists.
        assert!(HorsePack::validate(
            HORSE_VARIANT_HORSE,
            false,
            &[saddle, armor]
        ));
        assert!(!HorsePack::validate(
            HORSE_VARIANT_HORSE,
            false,
            &[saddle, armor, grass]
        ));
        // The saddle slot is saddle-only; the armour slot armour-only.
        assert!(!HorsePack::validate(
            HORSE_VARIANT_HORSE,
            false,
            &[armor, saddle]
        ));
        assert!(!HorsePack::validate(
            HORSE_VARIANT_HORSE,
            false,
            &[saddle, grass]
        ));
        let doubled = saddle.map(|item| Stack { count: 2, ..item });
        assert!(!HorsePack::validate(
            HORSE_VARIANT_HORSE,
            false,
            &[doubled, None]
        ));
        // Armour is horse-only; the chest region is donkey/mule-only.
        assert!(!HorsePack::validate(
            HORSE_VARIANT_DONKEY,
            false,
            &[saddle, armor]
        ));
        let mut mule_chest = vec![None, None];
        mule_chest.extend(std::iter::repeat_n(grass, HORSE_CHEST_SLOTS));
        assert!(HorsePack::validate(HORSE_VARIANT_MULE, true, &mule_chest));
        let mut plain_chest = vec![saddle, None];
        plain_chest.extend(std::iter::repeat_n(None, HORSE_CHEST_SLOTS));
        assert!(!HorsePack::validate(
            HORSE_VARIANT_HORSE,
            true,
            &plain_chest
        ));
    }

    #[test]
    fn gui_saddle_slot_and_mount_flag_never_diverge() {
        let at = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        let mut mobs = Mobs {
            next_id: BASE_ID,
            ..Mobs::default()
        };
        mobs.insert(Kind::Horse, at, false);
        let horse = mobs.next_id - 1;
        mobs.entities.get_mut(&horse).unwrap().tamed = true;
        let saddle = Some(Stack {
            id: HorsePack::SADDLE_ITEM,
            count: 1,
            damage: 0,
            nbt: None,
        });
        let armor = Some(Stack {
            id: 419,
            count: 1,
            damage: 0,
            nbt: None,
        });

        // Interact-saddling seeds the GUI slot so both paths agree.
        let event = mobs.saddle(horse, at).unwrap();
        assert_eq!(mobs.entities[&horse].pack.saddle, saddle);
        assert!(event.body.starts_with(&horse.to_be_bytes()));

        // A GUI click that removes the saddle also drops the wire flag.
        let update = mobs.horse_store(horse, &[None, armor], at).unwrap();
        let stored = &mobs.entities[&horse];
        assert!(!stored.saddled);
        assert_eq!(stored.pack.saddle, None);
        assert_eq!(stored.pack.armor, armor);
        // DW16 int carries bedecked 0x40 with tamed and saddled cleared.
        let flags = i32::from_be_bytes(
            update.body[update.body.len() - 5..update.body.len() - 1]
                .try_into()
                .unwrap(),
        );
        assert_eq!(flags, 0x40 | 0x02);
        // And putting it back restores the flag.
        mobs.horse_store(horse, &[saddle, armor], at).unwrap();
        assert!(mobs.entities[&horse].saddled);
        assert_eq!(mobs.entities[&horse].pack.armor, armor);
    }

    #[test]
    fn chest_requires_tamed_chested_variant_and_blocks_saddle() {
        let at = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        let mut mobs = Mobs {
            next_id: BASE_ID,
            ..Mobs::default()
        };
        mobs.insert(Kind::Horse, at, false);
        let plain = mobs.next_id - 1;
        mobs.insert(Kind::Horse, PlayerPosition { x: 40.5, ..at }, false);
        let donkey = mobs.next_id - 1;
        mobs.entities.get_mut(&donkey).unwrap().variant = HORSE_VARIANT_DONKEY;
        mobs.entities.get_mut(&plain).unwrap().tamed = true;
        mobs.entities.get_mut(&donkey).unwrap().tamed = true;

        // Only the chest item on a tamed donkey/mule qualifies.
        assert!(!mobs.can_chest(plain, HorsePack::CHEST_ITEM, at));
        assert!(!mobs.can_chest(donkey, 329, PlayerPosition { x: 40.5, ..at }));
        assert!(!mobs.can_chest(donkey, HorsePack::CHEST_ITEM, at)); // too far
        assert!(mobs.can_chest(
            donkey,
            HorsePack::CHEST_ITEM,
            PlayerPosition { x: 40.5, ..at }
        ));
        let event = mobs
            .equip_chest(
                donkey,
                HorsePack::CHEST_ITEM,
                PlayerPosition { x: 40.5, ..at },
            )
            .unwrap();
        assert!(mobs.entities[&donkey].pack.has_chest);
        let flags = i32::from_be_bytes(
            event.body[event.body.len() - 5..event.body.len() - 1]
                .try_into()
                .unwrap(),
        );
        assert_eq!(flags, 0x80 | 0x02); // chested + tamed, no saddle
                                        // 1.7.10 mutual exclusion: a chested animal rejects the saddle.
        assert!(!mobs.can_saddle(donkey, PlayerPosition { x: 40.5, ..at }));
        // The chested window exposes exactly 17 storage slots.
        let (_, chested, slots) = mobs
            .horse_window(donkey, PlayerPosition { x: 40.5, ..at })
            .unwrap();
        assert!(chested);
        assert_eq!(slots.len(), 2 + HORSE_CHEST_SLOTS);
    }

    #[test]
    fn horse_death_returns_saddle_armor_chest_and_contents() {
        let at = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        let stack = |id: i16, count: u8| Stack {
            id,
            count,
            damage: 0,
            nbt: None,
        };

        // Phase 1: a plain horse wears saddle + armour and returns exactly
        // both — never a flag/slot double saddle.
        let mut mobs = Mobs {
            next_id: BASE_ID,
            ..Mobs::default()
        };
        mobs.insert(Kind::Horse, at, false);
        let horse = mobs.next_id - 1;
        mobs.entities.get_mut(&horse).unwrap().tamed = true;
        mobs.horse_store(
            horse,
            &[Some(stack(HorsePack::SADDLE_ITEM, 1)), Some(stack(419, 1))],
            at,
        )
        .unwrap();
        assert!(mobs.entities[&horse].saddled);
        mobs.entities.get_mut(&horse).unwrap().health = 1;
        mobs.player_attack(horse, at, None, 20).unwrap();
        let mut ids: Vec<i16> = mobs.take_drops().into_iter().map(|(s, _)| s.id).collect();
        ids.sort_unstable();
        assert_eq!(ids.iter().filter(|id| **id == 329).count(), 1);
        assert!(ids.contains(&419));
        assert!(!ids.contains(&54), "no chest item on a plain horse");

        // Phase 2: a chested mule returns the chest item plus every stored
        // stack (armour is horse-only, so none is equipped).
        let mut mobs = Mobs {
            next_id: BASE_ID,
            ..Mobs::default()
        };
        mobs.insert(Kind::Horse, at, false);
        let mule = mobs.next_id - 1;
        mobs.entities.get_mut(&mule).unwrap().tamed = true;
        mobs.entities.get_mut(&mule).unwrap().variant = HORSE_VARIANT_MULE;
        mobs.entities.get_mut(&mule).unwrap().pack.has_chest = true;
        let mut slots = vec![None, None, Some(stack(276, 1)), Some(stack(297, 3))];
        slots.extend(std::iter::repeat_n(None, HORSE_CHEST_SLOTS - 2));
        mobs.horse_store(mule, &slots, at).unwrap();
        mobs.entities.get_mut(&mule).unwrap().health = 1;
        mobs.player_attack(mule, at, None, 20).unwrap();
        let mut ids: Vec<i16> = mobs.take_drops().into_iter().map(|(s, _)| s.id).collect();
        ids.sort_unstable();
        assert!(ids.contains(&54), "chest item: {ids:?}");
        assert!(ids.contains(&276), "chest content: {ids:?}");
        assert!(ids.contains(&297), "chest content: {ids:?}");
        assert!(!ids.contains(&329), "unridden mule has no saddle");
        assert_eq!(
            mobs.take_drops().len(),
            0,
            "leather roll may add drops but never repeats equipment"
        );
    }

    #[test]
    fn horse_x_donkey_foals_a_mule_and_mules_stay_sterile() {
        let at = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        let mut mobs = Mobs::default();
        mobs.insert(Kind::Horse, at, false);
        let stallion = mobs.next_id - 1;
        mobs.insert(Kind::Horse, PlayerPosition { x: 2.5, ..at }, false);
        let jenny = mobs.next_id - 1;
        for id in [stallion, jenny] {
            mobs.entities.get_mut(&id).unwrap().tamed = true;
        }
        mobs.entities.get_mut(&jenny).unwrap().variant = HORSE_VARIANT_DONKEY;
        let gold_apple = Some(Stack {
            id: 322,
            count: 1,
            damage: 0,
            nbt: None,
        });
        assert!(mobs.feed(stallion, at, gold_apple, 100).is_some());
        assert!(mobs.feed(jenny, at, gold_apple, 101).is_some());
        let foal = mobs
            .entities
            .values()
            .find(|mob| mob.baby)
            .expect("horse x donkey foals");
        assert_eq!(foal.variant, HORSE_VARIANT_MULE);

        // Same-variant parents reproduce their own type.
        let mut mobs = Mobs::default();
        mobs.insert(Kind::Horse, at, false);
        let a = mobs.next_id - 1;
        mobs.insert(Kind::Horse, PlayerPosition { x: 2.5, ..at }, false);
        let b = mobs.next_id - 1;
        for id in [a, b] {
            let mob = mobs.entities.get_mut(&id).unwrap();
            mob.tamed = true;
            mob.variant = HORSE_VARIANT_DONKEY;
        }
        assert!(mobs.feed(a, at, gold_apple, 100).is_some());
        assert!(mobs.feed(b, at, gold_apple, 101).is_some());
        assert_eq!(
            mobs.entities
                .values()
                .find(|mob| mob.baby)
                .expect("donkey x donkey foals a donkey")
                .variant,
            HORSE_VARIANT_DONKEY
        );

        // A mule never enters love mode and never mates, even with a nearby
        // tamed partner in love.
        let mut mobs = Mobs::default();
        mobs.insert(Kind::Horse, at, false);
        let sterile = mobs.next_id - 1;
        mobs.insert(Kind::Horse, PlayerPosition { x: 2.5, ..at }, false);
        let partner = mobs.next_id - 1;
        for id in [sterile, partner] {
            let mob = mobs.entities.get_mut(&id).unwrap();
            mob.tamed = true;
            mob.variant = HORSE_VARIANT_MULE;
        }
        assert!(mobs.feed(sterile, at, gold_apple, 100).is_none());
        assert_eq!(mobs.entities[&sterile].love_until, 0);
        mobs.entities.get_mut(&partner).unwrap().variant = HORSE_VARIANT_HORSE;
        assert!(mobs.feed(partner, at, gold_apple, 101).is_some());
        // The horse is in love but the only candidate mate is a sterile mule.
        assert_eq!(mobs.entities.len(), 2);
    }

    #[test]
    fn summon_tamed_variant_reaches_the_spawn_wires() {
        let world = World::new();
        let at = PlayerPosition {
            x: 0.5,
            y: 64.0,
            z: 0.5,
        };
        let dir = std::env::temp_dir();
        let path = dir.join(format!(
            "ir1710-horse-summon-{}.mobs.json",
            std::process::id()
        ));
        let mut mobs = Mobs::load_or_new(&world, true, 2, &path).unwrap();
        let options = SummonOptions {
            tamed: true,
            variant: HORSE_VARIANT_DONKEY,
            ..SummonOptions::default()
        };
        let packet = mobs.summon_command(&world, "Horse", at, &options).unwrap();
        let body = &packet.body;
        // DW int 16 flags: tamed (2) set, saddled clear.
        let flags_at = body
            .windows(2)
            .position(|w| w[0] == ((2 << 5) | 16))
            .unwrap();
        let flags = i32::from_be_bytes(body[flags_at + 1..flags_at + 5].try_into().unwrap());
        assert_eq!(flags & 0x02, 0x02);
        // DW int 19: variant type 1 shifted to bits 8..=31.
        let variant_at = body
            .windows(2)
            .position(|w| w[0] == ((2 << 5) | 19))
            .unwrap();
        let variant = i32::from_be_bytes(body[variant_at + 1..variant_at + 5].try_into().unwrap());
        assert_eq!(variant, 1 << 8);
        // The durable snapshot keeps both tags across the exact save format.
        mobs.save(&world).unwrap();
        drop(mobs);
        let reopened = Mobs::load_or_new(&world, true, 2, &path).unwrap();
        let horse = reopened.entities.values().next().unwrap();
        assert!(horse.tamed);
        assert_eq!(horse.variant, HORSE_VARIANT_DONKEY);
    }

    /// The villager e2e (and #573 follow-ups) trade the farmer table, which
    /// is only deterministic when `/summon {Profession:0}` pins it; vanilla
    /// randomises the profession per spawn otherwise (EntityVillager ctor).
    #[test]
    fn summon_profession_pins_terms_wires_and_snapshot() {
        let world = World::new();
        let at = PlayerPosition {
            x: 0.5,
            y: 64.0,
            z: 0.5,
        };
        let dir = std::env::temp_dir();
        let path = dir.join(format!(
            "ir1710-villager-profession-{}-{:?}.mobs.json",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_file(&path);
        let mut mobs = Mobs::load_or_new(&world, true, 2, &path).unwrap();
        let options = SummonOptions {
            profession: Some(0),
            ..SummonOptions::default()
        };
        let packet = mobs
            .summon_command(&world, "Villager", at, &options)
            .unwrap();
        let id = mobs.next_id - 1;
        assert_eq!(mobs.entities.get(&id).unwrap().profession, 0);
        // The farmer entry zero is emeralds -> bread regardless of the
        // spawn-tick hash the randomised path would have used.
        let terms = mobs.merchant_terms(id, at, 0).unwrap();
        assert_eq!((terms.buy1, terms.sell), ((388, 2), (297, 3)));
        // DataWatcher int 16 (jar yv.s): the spawn packet carries the
        // pinned profession, so the client skin matches the trade table.
        let dw_at = packet
            .body
            .windows(2)
            .position(|w| w[0] == ((2 << 5) | 16))
            .unwrap();
        let dw = i32::from_be_bytes(packet.body[dw_at + 1..dw_at + 5].try_into().unwrap());
        assert_eq!(dw, 0);
        // A butcher pin survives the durable snapshot exactly.
        let options = SummonOptions {
            profession: Some(4),
            ..SummonOptions::default()
        };
        let at2 = PlayerPosition {
            x: 4.5,
            y: 64.0,
            z: 0.5,
        };
        mobs.summon_command(&world, "Villager", at2, &options)
            .unwrap();
        mobs.save(&world).unwrap();
        drop(mobs);
        let reopened = Mobs::load_or_new(&world, true, 2, &path).unwrap();
        let professions: Vec<u8> = reopened
            .entities
            .values()
            .filter(|mob| mob.kind == Kind::Villager)
            .map(|mob| mob.profession)
            .collect();
        assert!(
            professions.contains(&0) && professions.contains(&4),
            "{professions:?}"
        );
    }

    #[test]
    fn horse_inventory_survives_the_mobs_snapshot() {
        let world = World::new();
        let at = PlayerPosition {
            x: 0.5,
            y: 64.0,
            z: 0.5,
        };
        let dir = std::env::temp_dir();
        let path = dir.join(format!(
            "ir1710-horse-snapshot-{}.mobs.json",
            std::process::id()
        ));
        let mut mobs = Mobs::load_or_new(&world, true, 2, &path).unwrap();
        mobs.insert(Kind::Horse, at, false);
        let horse = mobs.next_id - 1;
        mobs.entities.get_mut(&horse).unwrap().tamed = true;
        mobs.entities.get_mut(&horse).unwrap().variant = HORSE_VARIANT_DONKEY;
        mobs.entities.get_mut(&horse).unwrap().pack.has_chest = true;
        let diamond = Stack {
            id: 420,
            count: 1,
            damage: 0,
            nbt: None,
        };
        let rails = Stack {
            id: 66,
            count: 12,
            damage: 0,
            nbt: None,
        };
        let mut slots = vec![None, None, Some(diamond), Some(rails)];
        slots.extend(std::iter::repeat_n(None, HORSE_CHEST_SLOTS - 2));
        mobs.horse_store(horse, &slots, at).unwrap();
        mobs.save(&world).unwrap();
        drop(mobs);
        let reopened = Mobs::load_or_new(&world, true, 2, &path).unwrap();
        let stored = &reopened.entities.values().next().unwrap().pack;
        assert!(stored.has_chest);
        assert_eq!(stored.armor, None);
        assert_eq!(stored.chest[0], Some(diamond));
        assert_eq!(stored.chest[1], Some(rails));
        assert_eq!(stored.chest[2], None);
    }

    #[test]
    fn only_a_ridden_tamed_horse_owns_an_openable_window() {
        let at = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        let mut mobs = Mobs {
            next_id: BASE_ID,
            ..Mobs::default()
        };
        mobs.insert(Kind::Horse, at, false);
        let horse = mobs.next_id - 1;
        let rider = 9001;
        // Untamed: no vehicle, no window.
        assert_eq!(mobs.horse_vehicle_of(rider), None);
        assert!(mobs.horse_window(horse, at).is_none());
        mobs.entities.get_mut(&horse).unwrap().tamed = true;
        // Tamed but not ridden: C0B action 4 still has no horse to show.
        assert_eq!(mobs.horse_vehicle_of(rider), None);
        mobs.entities.get_mut(&horse).unwrap().rider = Some(rider);
        assert_eq!(mobs.horse_vehicle_of(rider), Some(horse));
        // Out of reach (6 blocks) the window is refused.
        assert!(mobs
            .horse_window(horse, PlayerPosition { x: 20.5, ..at })
            .is_none());
        assert!(mobs.horse_window(horse, at).is_some());
    }

    #[test]
    fn baby_animals_and_sheared_sheep_do_not_drop_adult_loot_or_xp() {
        let at = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        let mut mobs = Mobs::default();
        mobs.insert(Kind::Cow, at, true);
        let cow = mobs.next_id - 1;
        mobs.entities.get_mut(&cow).unwrap().health = 1;
        let killed = mobs.player_attack(cow, at, None, 10).unwrap();
        assert!(killed.drop.is_none());
        assert_eq!(killed.experience, 0);

        mobs.insert(Kind::Sheep, at, false);
        let sheep = mobs.next_id - 1;
        mobs.entities.get_mut(&sheep).unwrap().sheared = true;
        assert!(mobs.entities[&sheep].death_drop().is_none());
    }

    #[test]
    fn out_of_range_player_positions_are_not_despawn_references() {
        let world = World::new();
        let at = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        // These are finite numbers, but no signed 32-bit block coordinate
        // represents them. They must not trigger a global hostile cull.
        let invalid = [
            PlayerPosition {
                x: f64::from(i32::MAX) + 1.0,
                ..at
            },
            PlayerPosition {
                z: f64::from(i32::MIN) - 1.0,
                ..at
            },
        ];
        assert_eq!(distance_to_players(at, &invalid), f64::INFINITY);
        let mut mobs = Mobs::default();
        mobs.insert(Kind::Zombie, at, false);
        let id = mobs.next_id - 1;
        mobs.entities.get_mut(&id).unwrap().far_from_player_ticks = 600;
        mobs.tick(1, &world, &invalid);
        assert!(mobs.entities.contains_key(&id));
        assert_eq!(mobs.entities[&id].far_from_player_ticks, 600);

        // Near the world border, an invalid coordinate can look closer than
        // a real distant player. Ignore it for the nearest-player test.
        let limit = f64::from(crate::world::WORLD_LIMIT);
        let edge = PlayerPosition {
            x: limit - 2.5,
            ..at
        };
        let outside = PlayerPosition {
            x: limit + 1.0,
            ..at
        };
        assert!(distance_to_players(edge, &[outside, at]) > 128.0);
        let near = PlayerPosition {
            x: edge.x - 10.0,
            ..at
        };
        assert!(distance_to_players(edge, &[outside, near]) < 32.0);
    }

    #[test]
    fn malformed_online_player_positions_do_not_force_hostile_despawn() {
        let world = World::new();
        let at = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        let mut mobs = Mobs::default();
        mobs.insert(Kind::Zombie, at, false);
        let id = mobs.next_id - 1;
        mobs.entities.get_mut(&id).unwrap().far_from_player_ticks = 600;

        // A corrupted connection position is not a 128-block-away player.
        let invalid = [
            PlayerPosition { x: f64::NAN, ..at },
            PlayerPosition {
                z: f64::INFINITY,
                ..at
            },
        ];
        mobs.tick(1, &world, &invalid);
        assert!(mobs.entities.contains_key(&id));
        assert_eq!(mobs.entities[&id].far_from_player_ticks, 600);

        // A valid nearby player still resets the timer, even when a bad
        // position is present in the same online snapshot.
        let near = PlayerPosition { x: 1.5, ..at };
        mobs.tick(2, &world, &[invalid[0], near]);
        assert!(mobs.entities.contains_key(&id));
        assert_eq!(mobs.entities[&id].far_from_player_ticks, 0);

        // Valid players outside 128 blocks must still despawn the hostile.
        let far = PlayerPosition { x: 200.5, ..at };
        mobs.tick(3, &world, &[invalid[0], far]);
        assert!(!mobs.entities.contains_key(&id));
    }

    #[test]
    fn no_online_players_do_not_despawn_or_age_hostiles() {
        let world = World::new();
        let at = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        let mut mobs = Mobs::default();
        mobs.insert(Kind::Zombie, at, false);
        let id = mobs.next_id - 1;
        // A pre-existing mob can have accumulated time outside the 32-block
        // safe zone before the final player logs out. Offline time must not
        // advance its random despawn timer or immediately cull the entity.
        mobs.entities.get_mut(&id).unwrap().far_from_player_ticks = 600;
        mobs.tick(20, &world, &[]);
        mobs.tick(40, &world, &[]);
        assert!(mobs.entities.contains_key(&id));
        assert_eq!(mobs.entities[&id].far_from_player_ticks, 600);

        // Once a player reconnects beyond 128 blocks, ordinary despawning
        // resumes rather than leaving the mob permanently exempt.
        let far = PlayerPosition { x: 512.5, ..at };
        mobs.tick(60, &world, &[far]);
        assert!(!mobs.entities.contains_key(&id));
    }

    #[test]
    fn newly_spawned_hostiles_get_a_full_far_player_despawn_grace_period() {
        let world = World::new();
        let at = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        let far = PlayerPosition { x: 64.5, ..at };
        let mut mobs = Mobs::default();
        mobs.insert(Kind::Zombie, at, false);
        let id = mobs.next_id - 1;
        // At this uptime the old hit_tick=0 logic immediately despawned
        // a newly inserted mob on its first eligible 1/800 random roll.
        let first_roll = (1000_u64..100_000)
            .find(|tick| hash(*tick ^ id as u64).is_multiple_of(800))
            .unwrap();
        mobs.tick(first_roll, &world, &[far]);
        assert!(mobs.entities.contains_key(&id));
        assert_eq!(mobs.entities[&id].far_from_player_ticks, 4);

        // Re-entering the safe radius clears the accumulated far-away age.
        mobs.tick(first_roll + 1, &world, &[at]);
        assert_eq!(mobs.entities[&id].far_from_player_ticks, 0);

        // Once 600 distant ticks have elapsed, a matching roll can despawn.
        mobs.entities.get_mut(&id).unwrap().far_from_player_ticks = 600;
        let eligible_roll = (first_roll + 2..first_roll + 100_000)
            .find(|tick| hash(*tick ^ id as u64).is_multiple_of(800))
            .unwrap();
        mobs.tick(eligible_roll, &world, &[far]);
        assert!(!mobs.entities.contains_key(&id));
    }

    #[test]
    fn hostile_despawn_rolls_once_per_simulated_catch_up_tick() {
        let world = World::new();
        let at = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        let far = PlayerPosition { x: 64.5, ..at };
        let mut mobs = Mobs::default();
        mobs.insert(Kind::Creeper, at, false);
        let id = mobs.next_id - 1;
        mobs.entities.get_mut(&id).unwrap().far_from_player_ticks = 600;

        // Four elapsed simulation steps include now-3, now-2, now-1,
        // and now. The old implementation reused the final roll four
        // times and missed an eligible roll at now-1.
        let catch_up_tick = (1000_u64..100_000)
            .find(|tick| {
                hash((*tick - 1) ^ id as u64).is_multiple_of(800)
                    && !hash(*tick ^ id as u64).is_multiple_of(800)
            })
            .expect("an earlier catch-up tick with an independent despawn roll");
        mobs.tick(catch_up_tick, &world, &[far]);
        assert!(
            !mobs.entities.contains_key(&id),
            "the now-1 despawn roll must run during four-step catch-up"
        );
    }

    #[test]
    fn hostile_despawn_uses_strict_32_block_random_cull_boundary() {
        let world = World::new();
        let at = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        let mut exact = Mobs::default();
        exact.insert(Kind::Creeper, at, false);
        let id = exact.next_id - 1;
        let roll_tick = (1000_u64..100_000)
            .find(|tick| hash(*tick ^ id as u64).is_multiple_of(800))
            .unwrap();

        // At exactly 32 blocks, vanilla advances the far-player age but
        // does not reset it or execute the 1/800 random despawn roll.
        exact.entities.get_mut(&id).unwrap().far_from_player_ticks = 600;
        let boundary = PlayerPosition {
            x: at.x + 32.0,
            ..at
        };
        exact.tick(roll_tick, &world, &[boundary]);
        assert!(exact.entities.contains_key(&id));
        assert_eq!(exact.entities[&id].far_from_player_ticks, 604);

        // Moving even slightly farther permits the same eligible roll.
        let mut outside = Mobs::default();
        outside.insert(Kind::Creeper, at, false);
        outside.entities.get_mut(&id).unwrap().far_from_player_ticks = 600;
        outside.tick(
            roll_tick,
            &world,
            &[PlayerPosition {
                x: at.x + 32.001,
                ..at
            }],
        );
        assert!(!outside.entities.contains_key(&id));

        // A player just inside the boundary resets the far-player age.
        let mut inside = Mobs::default();
        inside.insert(Kind::Creeper, at, false);
        inside.entities.get_mut(&id).unwrap().far_from_player_ticks = 600;
        inside.tick(
            roll_tick,
            &world,
            &[PlayerPosition {
                x: at.x + 31.999,
                ..at
            }],
        );
        assert_eq!(inside.entities[&id].far_from_player_ticks, 0);
    }

    #[test]
    fn hostile_despawn_uses_closest_valid_player_at_128_block_boundary() {
        let world = World::new();
        let at = PlayerPosition {
            x: -128.5,
            y: 65.0,
            z: -32.5,
        };
        let farther = PlayerPosition {
            x: at.x + 192.0,
            ..at
        };
        let invalid = PlayerPosition { z: f64::NAN, ..at };
        // A farther player and a malformed snapshot must not override the
        // nearest valid player, including across negative world coordinates.
        for (label, nearest, survives, expected_age) in [
            (
                "inside 32 blocks",
                PlayerPosition {
                    x: at.x - 31.0,
                    ..at
                },
                true,
                0,
            ),
            (
                "exactly 128 blocks",
                PlayerPosition {
                    x: at.x - 128.0,
                    ..at
                },
                true,
                1,
            ),
            (
                "just outside 128 blocks",
                PlayerPosition {
                    x: at.x - 128.001,
                    ..at
                },
                false,
                0,
            ),
        ] {
            let mut mobs = Mobs::default();
            mobs.insert(Kind::Creeper, at, false);
            let id = mobs.next_id - 1;
            mobs.tick(1, &world, &[farther, invalid, nearest]);
            assert_eq!(mobs.entities.contains_key(&id), survives, "{label}");
            if survives {
                assert_eq!(
                    mobs.entities[&id].far_from_player_ticks, expected_age,
                    "{label}"
                );
            }
        }
    }

    #[test]
    fn hostile_random_despawn_requires_more_than_600_distant_ticks_without_loot() {
        let world = World::new();
        let at = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        let far = PlayerPosition { x: 40.5, ..at };
        let mut young = Mobs::default();
        young.insert(Kind::Creeper, at, false);
        let id = young.next_id - 1;
        let roll_tick = (1000_u64..100_000)
            .find(|tick| hash(*tick ^ id as u64).is_multiple_of(800))
            .expect("a deterministic 1/800 despawn roll");

        // The age threshold is strict: a successful roll at exactly 600
        // distant ticks must not despawn the mob or create loot.
        young.last_tick = roll_tick - 1;
        young.entities.get_mut(&id).unwrap().far_from_player_ticks = 599;
        let young_events = young.tick(roll_tick, &world, &[far]);
        assert!(young.entities.contains_key(&id));
        assert_eq!(young.entities[&id].far_from_player_ticks, 600);
        assert!(!young_events.iter().any(|event| event.id == 0x13));
        assert!(young.take_drops().is_empty());

        // The same deterministic roll becomes eligible after 600 full ticks.
        // Despawning sends exactly one entity removal, never death loot or XP.
        let mut old = Mobs::default();
        old.insert(Kind::Creeper, at, false);
        assert_eq!(old.next_id - 1, id);
        old.last_tick = roll_tick - 1;
        old.entities.get_mut(&id).unwrap().far_from_player_ticks = 600;
        let old_events = old.tick(roll_tick, &world, &[far]);
        assert!(!old.entities.contains_key(&id));
        assert_eq!(
            old_events
                .iter()
                .filter(|event| event.id == 0x13 && event.body == multiplayer::destroy(id).body)
                .count(),
            1
        );
        assert!(old.take_drops().is_empty());
        assert!(old
            .tick(roll_tick + 1, &world, &[far])
            .iter()
            .all(|event| event.id != 0x13));
    }

    #[test]
    fn legacy_mob_snapshots_default_missing_far_player_age_to_zero() {
        let mut mobs = Mobs::default();
        let at = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        mobs.insert(Kind::Zombie, at, false);
        let id = mobs.next_id - 1;
        let mut saved = serde_json::to_value(mobs.entities[&id]).unwrap();
        saved
            .as_object_mut()
            .unwrap()
            .remove("far_from_player_ticks");
        let restored: Mob = serde_json::from_value(saved).unwrap();
        assert_eq!(restored.far_from_player_ticks, 0);
    }

    #[test]
    fn distant_players_do_not_despawn_a_wither_or_golem() {
        let world = World::new();
        let at = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        let far = PlayerPosition { x: 512.5, ..at };
        let mut mobs = Mobs::default();
        for kind in [Kind::Wither, Kind::IronGolem, Kind::Zombie] {
            mobs.insert(kind, at, false);
        }
        mobs.tick(1, &world, &[far]);
        assert!(mobs.entities.values().any(|m| m.kind == Kind::Wither));
        assert!(mobs.entities.values().any(|m| m.kind == Kind::IronGolem));
        assert!(!mobs.entities.values().any(|m| m.kind == Kind::Zombie));
    }

    #[test]
    fn player_bow_kill_awards_orb_once_and_despawns_the_arrow() {
        let world = World::new();
        let at = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        let mut mobs = Mobs::default();
        mobs.insert(Kind::Cow, PlayerPosition { z: 2.5, ..at }, false);
        let target = mobs.next_id - 1;
        mobs.entities.get_mut(&target).unwrap().health = 1;
        mobs.fire_arrow(Some(9_999), at, 0.0, 30.0, 2.0, 3).unwrap();
        let mut events = Vec::new();
        mobs.tick_arrows(&world, &[], 1, &mut events);
        assert!(!mobs.entities.contains_key(&target));
        assert!(mobs.arrows.is_empty());
        assert_eq!(mobs.orbs.len(), 1);
        assert_eq!(mobs.orbs.values().next().unwrap().1, 2);
        assert_eq!(events.iter().filter(|event| event.id == 0x11).count(), 1);
    }

    /// REG-165 / #801: a flying Arrow queues a press for every wooden
    /// button cell it sweeps through — stone buttons and every other
    /// projectile kind stay inert — while the arrow itself still impacts
    /// the wall behind the button and is removed exactly as before.
    #[test]
    fn arrows_touch_wooden_buttons_but_never_stone_or_fireballs() {
        let mut world = World::new();
        for z in 0..3 {
            world.import_block(4, 65, z, 1 << 4).unwrap();
        }
        world.import_block(3, 65, 0, 143 << 4).unwrap();
        world.import_block(3, 65, 1, 77 << 4).unwrap();
        world.import_block(3, 65, 2, 143 << 4).unwrap();
        let mut mobs = Mobs::default();
        // yaw -90 flies along +x; arrows spawn 1.3 blocks above `at`, so
        // the whole flight stays inside y-cell 65.
        assert!(mobs
            .fire_arrow(
                None,
                PlayerPosition {
                    x: 0.5,
                    y: 63.8,
                    z: 0.5
                },
                -90.0,
                0.0,
                2.0,
                3
            )
            .is_some());
        assert!(mobs
            .fire_arrow(
                None,
                PlayerPosition {
                    x: 0.5,
                    y: 63.8,
                    z: 1.5
                },
                -90.0,
                0.0,
                2.0,
                3
            )
            .is_some());
        let mut events = Vec::new();
        // First tick: both arrows are still short of the button cells.
        mobs.tick_arrows(&world, &[], 1, &mut events);
        assert!(mobs.take_button_presses().is_empty());
        // Second tick: both sweep through x=3. Only the wooden button is
        // queued; the stone button beside it stays unreported. Both arrows
        // then hit the wall and are removed, exactly as before this change.
        mobs.tick_arrows(&world, &[], 2, &mut events);
        assert_eq!(mobs.take_button_presses(), vec![(3, 65, 0)]);
        assert!(mobs.arrows.is_empty());
        assert!(mobs.take_button_presses().is_empty());
        // A ghast fireball flies through the second wooden button and must
        // not press it: only the Arrow kind activates buttons, and the
        // fireball still dies against the wall with its explosion.
        mobs.fire_special(
            999,
            PlayerPosition {
                x: 0.5,
                y: 63.8,
                z: 2.5,
            },
            -90.0,
            0.0,
            ProjectileKind::GhastFireball,
        )
        .unwrap();
        for tick in 3..12 {
            mobs.tick_arrows(&world, &[], tick, &mut events);
            assert!(
                mobs.take_button_presses().is_empty(),
                "fireballs never press buttons"
            );
        }
        assert!(mobs.arrows.is_empty(), "the fireball hit the wall");
        assert!(!mobs.take_explosions().is_empty());
    }

    #[test]
    fn villager_ai_tracks_live_village_doors_without_a_player_target() {
        let mut world = World::expanded(42, crate::dimensions::Dimension::Overworld);
        let mut village = None;
        'search: for gx in -8..=8 {
            for gz in -8..=8 {
                let x = gx * 192 + 48;
                let z = gz * 192 + 48;
                if let Some([Some(first), Some(second)]) = world.live_village_house_doors(x, z) {
                    village = Some((x, z, first, second));
                    break 'search;
                }
            }
        }
        let (cx, cz, first, second) = village.expect("seed 42 has generated villages");
        let middle = PlayerPosition {
            x: f64::from(cx) + 0.5,
            y: f64::from(first[1]),
            z: f64::from(cz) + 0.5,
        };
        let first_goal = PlayerPosition {
            x: f64::from(first[0]) + 0.5,
            y: f64::from(first[1]),
            z: f64::from(first[2]) + 1.5,
        };
        let second_goal = PlayerPosition {
            x: f64::from(second[0]) + 0.5,
            y: f64::from(second[1]),
            z: f64::from(second[2]) - 0.5,
        };
        assert_eq!(villager_door_destination(&world, middle), Some(first_goal));
        // Generated doors must obey the same four-block vertical reach as
        // independent player-built houses, even when horizontally nearby.
        assert_eq!(
            villager_door_destination(
                &world,
                PlayerPosition {
                    y: middle.y + 8.0,
                    ..middle
                }
            ),
            None
        );
        assert_eq!(
            villager_door_destination(
                &world,
                PlayerPosition {
                    y: middle.y - 8.0,
                    ..middle
                }
            ),
            None
        );
        assert_eq!(
            villager_door_destination(
                &world,
                PlayerPosition {
                    y: middle.y + 4.0,
                    ..middle
                }
            ),
            Some(first_goal)
        );

        // The floor of the villager's feet coordinate defines its block Y;
        // fractional positions on the fourth block still count as reachable.
        assert_eq!(
            villager_door_destination(
                &world,
                PlayerPosition {
                    y: middle.y + 4.75,
                    ..middle
                }
            ),
            Some(first_goal)
        );

        // The mob tick must use the live door even without a nearby player.
        let outside = PlayerPosition {
            z: f64::from(first[2]) + 3.5,
            ..first_goal
        };
        let mut mobs = Mobs::new_with_difficulty(&world, false, 2);
        let id = mobs.next_id;
        mobs.insert(Kind::Villager, outside, false);
        mobs.tick(1, &world, &[]);
        let villager = mobs.entities.get(&id).unwrap();
        assert!(
            villager.position != outside || villager.waypoint.is_some(),
            "villager must plan or move toward an intact generated door"
        );

        let original_lower = world.get(first[0], first[1], first[2]);
        world.import_block(first[0], first[1], first[2], 0).unwrap();
        assert_eq!(villager_door_destination(&world, middle), Some(second_goal));
        world
            .import_block(second[0], second[1], second[2], 1 << 4)
            .unwrap();
        assert_eq!(villager_door_destination(&world, middle), None);
        let before = mobs.entities.get(&id).unwrap().position;
        mobs.tick(2, &world, &[]);
        assert_eq!(mobs.entities.get(&id).unwrap().position, before);
        world
            .import_block(first[0], first[1], first[2], original_lower)
            .unwrap();
        assert_eq!(villager_door_destination(&world, middle), Some(first_goal));

        // A newly placed wooden door becomes a live village goal. The same
        // lower/upper-half validation rejects it after either half is removed.
        world.import_block(first[0], first[1], first[2], 0).unwrap();
        let added = [cx, first[1], cz + 8];
        world
            .import_block(added[0], added[1] - 1, added[2], 1 << 4)
            .unwrap();
        world
            .import_block(added[0], added[1], added[2], 64 << 4)
            .unwrap();
        world
            .import_block(added[0], added[1] + 1, added[2], 64 << 4 | 8)
            .unwrap();
        assert_eq!(
            villager_door_destination(&world, middle),
            Some(PlayerPosition {
                x: f64::from(cx) + 0.5,
                y: f64::from(first[1]),
                z: f64::from(cz) + 9.5,
            })
        );
        world
            .import_block(added[0], added[1] + 1, added[2], 0)
            .unwrap();
        assert_eq!(villager_door_destination(&world, middle), None);
        // A player-built door one block outside the static footprint can
        // extend a village only when connected to a live core door.
        world
            .import_block(second[0], second[1], second[2], 64 << 4 | 2)
            .unwrap();
        let annex = [second[0] + 15, second[1], second[2]];
        let outside = PlayerPosition {
            x: f64::from(annex[0]) + 0.5,
            y: f64::from(annex[1]),
            z: f64::from(annex[2]) + 0.5,
        };
        assert_eq!(villager_door_destination(&world, outside), None);
        world
            .import_block(annex[0], annex[1] - 1, annex[2], 1 << 4)
            .unwrap();
        world
            .import_block(annex[0], annex[1], annex[2], 64 << 4 | 2)
            .unwrap();
        world
            .import_block(annex[0], annex[1] + 1, annex[2], 64 << 4 | 8)
            .unwrap();
        assert_eq!(
            villager_door_destination(&world, outside),
            Some(PlayerPosition {
                x: f64::from(annex[0]) + 0.5,
                y: f64::from(annex[1]),
                z: f64::from(annex[2]) - 0.5,
            })
        );
        world.import_block(annex[0], annex[1], annex[2], 0).unwrap();
        assert_eq!(villager_door_destination(&world, outside), None);
        assert_eq!(
            villager_door_destination(
                &World::expanded(42, crate::dimensions::Dimension::Nether),
                middle
            ),
            None
        );
    }

    #[test]
    fn villager_can_target_independent_player_built_house() {
        let mut world = World::expanded(42, crate::dimensions::Dimension::Overworld);
        let (x, z) = (-8..=8)
            .flat_map(|gx| (-8..=8).map(move |gz| (gx * 192 + 48, gz * 192 + 48)))
            .find(|&(x, z)| world.village_doors_with_bounded_annex(x, z).is_none())
            .expect("seed 42 has a location without a generated village");
        let y = 200;
        let at = PlayerPosition {
            x: f64::from(x) + 0.5,
            y: f64::from(y),
            z: f64::from(z) + 3.5,
        };
        world.import_block(x, y - 1, z, 1 << 4).unwrap();
        world.import_block(x, y, z, 64 << 4).unwrap();
        world.import_block(x, y + 1, z, 64 << 4 | 8).unwrap();
        assert_eq!(villager_door_destination(&world, at), None);
        world.import_block(x, y + 3, z + 1, 1 << 4).unwrap();
        assert_eq!(
            villager_door_destination(&world, at),
            Some(PlayerPosition {
                x: f64::from(x) + 0.5,
                y: f64::from(y),
                z: f64::from(z) + 1.5,
            })
        );
        // A door on a different floor must not attract this villager.
        let upper_floor = PlayerPosition {
            y: f64::from(y + 16),
            ..at
        };
        assert_eq!(villager_door_destination(&world, upper_floor), None);
        world.import_block(x, y + 3, z + 1, 0).unwrap();
        assert_eq!(villager_door_destination(&world, at), None);
        assert_eq!(
            villager_door_destination(
                &World::expanded(42, crate::dimensions::Dimension::Nether),
                at
            ),
            None
        );
    }

    #[test]
    fn villager_can_target_roofed_player_house_above_generated_village() {
        let mut world = World::expanded(42, crate::dimensions::Dimension::Overworld);
        let (x, z) = (-8..=8)
            .flat_map(|gx| (-8..=8).map(move |gz| (gx * 192 + 48, gz * 192 + 48)))
            .find(|&(x, z)| world.live_village_house_doors(x, z).is_some())
            .expect("seed 42 has a generated village");
        let y = 200;
        // The house is outside the generated footprint and cannot connect
        // to its ground-level doors, but is within 32 blocks of this villager.
        let house_x = x + 40;
        let at = PlayerPosition {
            x: f64::from(x + 9) + 0.5,
            y: f64::from(y),
            z: f64::from(z) + 3.5,
        };
        assert!(world.village_doors_with_bounded_annex(x + 9, z).is_some());
        assert_eq!(
            villager_door_destination(&world, at),
            None,
            "generated ground-level doors must not attract an upper-floor villager"
        );

        // The independent house must remain eligible even while the generated
        // village still has intact doors. Previously Some(generated doors)
        // suppressed the independent-house lookup altogether.
        for (bx, by, bz, block) in [
            (house_x, y - 1, z, 1 << 4),
            (house_x, y, z, 64 << 4),
            (house_x, y + 1, z, 64 << 4 | 8),
            (house_x, y + 3, z + 1, 1 << 4),
        ] {
            world.import_block(bx, by, bz, block).unwrap();
        }
        let goal = PlayerPosition {
            x: f64::from(house_x) + 0.5,
            y: f64::from(y),
            z: f64::from(z) + 1.5,
        };
        assert_eq!(villager_door_destination(&world, at), Some(goal));
        world.import_block(house_x, y + 3, z + 1, 0).unwrap();
        assert_eq!(villager_door_destination(&world, at), None);
        world.import_block(house_x, y + 3, z + 1, 1 << 4).unwrap();
        assert_eq!(villager_door_destination(&world, at), Some(goal));
    }

    #[test]
    fn merchant_snapshot_terms_and_record_follow_the_profession_table() {
        let mut mobs = Mobs::default();
        let at = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        mobs.insert(Kind::Villager, at, false);
        mobs.entities.get_mut(&0).unwrap().profession = 0;
        let (profession, uses, xp) = mobs.merchant_snapshot(0, at).unwrap();
        assert_eq!((profession, uses, xp), (0, [0; 4], 0));
        // Only the unlocked prefix is tradeable.
        let first = mobs.merchant_terms(0, at, 0).unwrap();
        assert_eq!(first.sell, (297, 3)); // farmer: emeralds -> bread
        assert!(mobs.merchant_terms(0, at, 1).is_none());
        // Distance and identity gates reject without mutating anything.
        assert!(mobs
            .merchant_snapshot(0, PlayerPosition { x: 50.0, ..at })
            .is_none());
        mobs.insert(Kind::Zombie, at, false);
        let zombie = mobs.next_id - 1;
        assert!(mobs.merchant_snapshot(zombie, at).is_none());
        // Two completed uses unlock entry one; XP accumulates once each.
        mobs.merchant_record(0, 0);
        mobs.merchant_record(0, 0);
        let (_, uses, xp) = mobs.merchant_snapshot(0, at).unwrap();
        assert_eq!((uses, xp), ([2, 0, 0, 0], 2));
        assert!(mobs.merchant_terms(0, at, 1).is_some());
        // Recording for a dead or non-villager id is inert.
        mobs.merchant_record(zombie, 0);
        mobs.merchant_record(9_999, 0);
    }

    #[test]
    fn merchant_trade_history_persists_across_restart() {
        let world = World::natural(98777);
        let path = std::env::temp_dir().join(format!(
            "industrialrust-mobs-{}-merchants.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let mut mobs = Mobs::load_or_new(&world, true, 2, &path).unwrap();
        let at = PlayerPosition {
            x: 4.5,
            y: 65.0,
            z: 4.5,
        };
        mobs.insert(Kind::Villager, at, false);
        let id = mobs.next_id - 1;
        mobs.entities.get_mut(&id).unwrap().profession = 3;
        mobs.merchant_record(id, 0);
        mobs.merchant_record(id, 0);
        mobs.save(&world).unwrap();
        let loaded = Mobs::load_or_new(&world, true, 2, &path).unwrap();
        let (profession, uses, xp) = loaded.merchant_snapshot(id, at).unwrap();
        assert_eq!(profession, 3);
        assert_eq!(uses, [2, 0, 0, 0]);
        // Blacksmith entry zero grants 1 XP per use.
        assert_eq!(xp, 2);
        // Entry one is unlocked after the restart, exactly as recorded.
        assert!(loaded.merchant_terms(id, at, 1).is_some());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn special_mobs_launch_bounded_distinct_projectile_objects() {
        let mut mobs = Mobs::default();
        let at = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        for kind in [Kind::Witch, Kind::Blaze, Kind::Ghast, Kind::Wither] {
            mobs.insert(kind, at, false);
        }
        let target = PlayerPosition { x: 6.5, ..at };
        let packets = mobs.tick(80, &World::new(), &[target]);
        for kind in [
            ProjectileKind::WitchPotion,
            ProjectileKind::BlazeFireball,
            ProjectileKind::GhastFireball,
            ProjectileKind::WitherSkull,
        ] {
            assert!(mobs.arrows.values().any(|a| a.kind == kind));
            assert!(packets
                .iter()
                .any(|packet| packet.id == 0x0e && packet.body.contains(&kind.protocol())));
        }
    }

    #[test]
    fn wither_death_drops_exactly_one_nether_star() {
        let mut mobs = Mobs::default();
        let at = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        mobs.insert(Kind::Wither, at, false);
        let wither = *mobs.entities.values().next().unwrap();
        let (star, position) = wither.death_drop().expect("Nether Star reward");
        assert_eq!(star.id, 399);
        assert_eq!(star.count, 1);
        assert_eq!(position, (0, 65, 0));
        assert_eq!(wither.experience_on_player_kill(), 50);
        assert!(Kind::EnderDragon.drop(1).is_none());
    }

    #[test]
    fn end_dragon_boss_reappears_neither_after_death_nor_after_reload() {
        let world = World::expanded(42, crate::dimensions::Dimension::End);
        let path = std::env::temp_dir().join(format!(
            "industrialrust-mobs-{}-dragon.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let mut mobs = Mobs::load_or_new(&world, true, 2, &path).unwrap();
        let target = PlayerPosition {
            x: 0.5,
            y: 95.0,
            z: 0.5,
        };
        mobs.tick(1, &world, &[target]);
        let (id, pos) = mobs
            .entities
            .values()
            .find(|m| m.kind == Kind::EnderDragon)
            .map(|mob| (mob.id, mob.position))
            .unwrap();
        mobs.entities.get_mut(&id).unwrap().health = 1;
        let defeated = mobs.player_attack(id, pos, None, 100).unwrap();
        assert_eq!(defeated.experience, 12_000);
        assert!(mobs.dragon_defeated);
        mobs.save(&world).unwrap();
        let mut restored = Mobs::load_or_new(&world, true, 2, &path).unwrap();
        restored.tick(101, &world, &[target]);
        assert!(!restored
            .entities
            .values()
            .any(|mob| mob.kind == Kind::EnderDragon));
        let _ = std::fs::remove_file(path);
    }

    /// REG-179 / #815: Nether species routing limits Blazes to the nether
    /// fortress substrate (nether brick 112), and every spawn must clear the
    /// body-collision test first. Pin over a generated fortress region that
    /// mobs never materialise inside solid or liquid cells, that ground
    /// dwellers stand on real ground, that every Blaze stands on fortress
    /// brick (corridor floor y=54 or bridge slab y=58), and that the
    /// fortress floors actually participate in natural spawning.
    #[test]
    fn reg179_nether_spawns_never_spawn_inside_blocks_and_blazes_stay_on_brick() {
        let world = World::expanded(42, crate::dimensions::Dimension::Nether);
        // Cell (0, 0) fortress: floor 112 at y=54, slab 112 at y=58, three
        // open corridor rows y 55..=57, x 75..=116, z 94..=98.
        assert_eq!(world.get(96, 54, 96) >> 4, 112);
        assert_eq!(world.get(96, 55, 96), 0);
        assert_eq!(world.get(96, 57, 96), 0);
        assert_eq!(world.get(96, 58, 96) >> 4, 112);
        // Anchor west of the corridor: the long-axis rolls (24..=120 blocks)
        // reach into the corridor while the lateral axis (|offset| <= 32)
        // can straddle its five-block depth.
        let player = PlayerPosition {
            x: 60.5,
            y: 55.0,
            z: 96.5,
        };
        let mut mobs = Mobs::new_with_difficulty(&world, true, 2);
        let mut lighting = world.lighting_sampler();
        let mut events = Vec::new();
        let mut total = 0_u64;
        let mut blazes = 0_u64;
        let mut fortress_floor = 0_u64;
        for cycle in 1..=600_u64 {
            mobs.spawn_natural(cycle * 20, &world, &mut lighting, &[player], &mut events);
            events.clear();
            for mob in mobs.entities.values() {
                total += 1;
                let x = mob.position.x.floor() as i32;
                let y = mob.position.y.floor() as i32;
                let z = mob.position.z.floor() as i32;
                // "Never spawn inside the wrong block": both body cells of
                // every species must be pure air, not even a liquid.
                assert_eq!(
                    world.get(x, y, z),
                    0,
                    "{:?} body cell ({x},{y},{z}) is not air",
                    mob.kind
                );
                assert_eq!(
                    world.get(x, y + 1, z),
                    0,
                    "{:?} head cell ({x},{},{z}) is not air",
                    mob.kind,
                    y + 1
                );
                if mob.kind == Kind::Blaze {
                    blazes += 1;
                    assert_eq!(
                        world.get(x, y - 1, z) >> 4,
                        112,
                        "Blaze spawned off the fortress substrate at ({x},{y},{z})"
                    );
                } else if !matches!(
                    mob.kind,
                    Kind::Ghast | Kind::Wither | Kind::EnderDragon | Kind::Blaze
                ) {
                    assert_ne!(
                        world.get(x, y - 1, z) >> 4,
                        0,
                        "{:?} is floating at ({x},{y},{z})",
                        mob.kind
                    );
                }
                if world.get(x, y - 1, z) >> 4 == 112 {
                    fortress_floor += 1;
                }
            }
            mobs.entities.clear();
        }
        assert!(total > 0, "the Nether spawn loop produced nothing");
        assert!(
            fortress_floor > 0,
            "no natural spawn ever stood on the fortress brick floors"
        );
        assert!(
            blazes > 0,
            "the fortress corridor never routed a single Blaze over {total} spawns"
        );
    }

    #[test]
    fn enderman_teleport_rejects_low_ceiling_liquid_and_missing_floor() {
        let mut world = World::new();
        let standing = PlayerPosition {
            x: 0.5,
            y: 64.0,
            z: 0.5,
        };
        assert!(enderman_teleport_safe(&world, standing));
        world.import_block(0, 66, 0, 1 << 4).unwrap();
        assert!(!enderman_teleport_safe(&world, standing));
        world.import_block(0, 66, 0, 0).unwrap();
        world.import_block(0, 64, 0, 9 << 4).unwrap();
        assert!(!enderman_teleport_safe(&world, standing));
        world.import_block(0, 64, 0, 0).unwrap();
        world.import_block(0, 63, 0, 0).unwrap();
        assert!(!enderman_teleport_safe(&world, standing));
    }

    /// REG-155 / #791: the Enderman's fractional X/Z position may overlap
    /// an adjacent block even though its central three-block column is empty.
    #[test]
    fn reg155_enderman_teleport_rejects_partial_hitbox_water_and_head_collision() {
        let mut world = World::new();
        let edge = PlayerPosition {
            x: 0.8,
            y: 64.0,
            z: 0.5,
        };
        assert!(enderman_teleport_safe(&world, edge));

        // At X=0.8 the Enderman overlaps column X=1 by 0.1 blocks.
        // A player-height collision test misses this head-level obstruction.
        world.import_block(1, 66, 0, 1 << 4).unwrap();
        assert!(!enderman_teleport_safe(&world, edge));
        world.import_block(1, 66, 0, 0).unwrap();
        assert!(enderman_teleport_safe(&world, edge));

        // An adjacent source-water block must not become a valid landing.
        world.import_block(1, 64, 0, 9 << 4).unwrap();
        assert!(!enderman_teleport_safe(&world, edge));
        world.import_block(1, 64, 0, 0).unwrap();
        assert!(enderman_teleport_safe(&world, edge));

        // Check the Z side independently so swapping axes cannot bypass it.
        let edge_z = PlayerPosition {
            x: 0.5,
            y: 64.0,
            z: 0.8,
        };
        world.import_block(0, 66, 1, 1 << 4).unwrap();
        assert!(!enderman_teleport_safe(&world, edge_z));
    }

    /// REG-155 / #791: neutral Endermen must attempt a safe teleport on
    /// water contact, even without a target player or an active anger timer.
    #[test]
    fn reg155_neutral_enderman_escapes_water_and_broadcasts_teleport() {
        let mut world = World::new();
        let original = PlayerPosition {
            x: 0.5,
            y: 64.0,
            z: 0.5,
        };
        world.import_block(0, 64, 0, 9 << 4).unwrap();
        let mut mobs = Mobs::default();
        let id = mobs.next_id;
        mobs.insert(Kind::Enderman, original, false);
        assert!(enderman_touches_water(&world, original));
        let packets = mobs.tick(1, &world, &[]);
        let mob = mobs.entities.get(&id).unwrap();
        assert_ne!(mob.position, original, "water must trigger an escape");
        assert!(!enderman_touches_water(&world, mob.position));
        assert!(enderman_teleport_safe(&world, mob.position));
        assert!(packets
            .iter()
            .any(|packet| packet.id == 0x18 && packet.body.starts_with(&id.to_be_bytes())));
    }

    /// All adjacent teleport destinations underwater: bounded attempts,
    /// no false teleport packet and damage at most once at tick 20.
    #[test]
    fn reg155_enderman_trapped_in_water_cannot_loop_or_teleport_into_liquid() {
        let mut world = World::new();
        for x in -9..=9 {
            for z in -9..=9 {
                world.import_block(x, 64, z, 8 << 4).unwrap();
            }
        }
        let original = PlayerPosition {
            x: 0.5,
            y: 64.0,
            z: 0.5,
        };
        let mut mobs = Mobs::default();
        let id = mobs.next_id;
        mobs.insert(Kind::Enderman, original, false);
        let health = mobs.entities.get(&id).unwrap().health;
        let packets = mobs.tick(20, &world, &[]);
        assert_eq!(mobs.entities.get(&id).unwrap().position, original);
        assert_eq!(mobs.entities.get(&id).unwrap().health, health - 1);
        assert!(!packets.iter().any(|packet| packet.id == 0x18));
        let later = mobs.tick(21, &world, &[]);
        assert!(!later.iter().any(|packet| packet.id == 0x18));
        assert_eq!(mobs.entities.get(&id).unwrap().health, health - 1);
    }

    #[test]
    fn special_mob_ids_health_and_metadata_are_protocol5() {
        assert_eq!(Kind::Enderman.protocol(), 58);
        assert_eq!(Kind::Slime.protocol(), 55);
        assert_eq!(Kind::Witch.protocol(), 66);
        assert_eq!(Kind::Ghast.protocol(), 56);
        assert_eq!(Kind::Blaze.protocol(), 61);
        assert_eq!(Kind::ZombiePigman.protocol(), 57);
        assert_eq!(Kind::MagmaCube.protocol(), 62);
        assert_eq!(Kind::Villager.protocol(), 120);
        assert_eq!(Kind::IronGolem.protocol(), 99);
        assert_eq!(Kind::EnderDragon.protocol(), 63);
        assert_eq!(Kind::Wither.protocol(), 64);
        assert_eq!(Kind::IronGolem.health(), 100);
        assert_eq!(Kind::Wither.health(), 300);
        let mut mobs = Mobs::default();
        let pos = PlayerPosition::default();
        let size = mobs.insert_sized(Kind::Slime, pos, false, 4);
        assert!(size.body.windows(2).any(|bytes| bytes == [16, 4]));
        assert_eq!(mobs.entities.get(&0).unwrap().health, 16);
        let baby = mobs.insert(Kind::Zombie, pos, true);
        assert!(baby.body.windows(2).any(|bytes| bytes == [12, 1]));
        assert!(!baby
            .body
            .windows(5)
            .any(|bytes| bytes == [76, 255, 255, 162, 64]));
        let villager = mobs.insert(Kind::Villager, pos, false);
        assert!(villager
            .body
            .windows(5)
            .any(|bytes| bytes == [80, 0, 0, 0, 0]));
        let baby_pigman = mobs.insert(Kind::ZombiePigman, pos, true);
        assert!(baby_pigman.body.windows(2).any(|bytes| bytes == [12, 1]));
        let baby_cow = mobs.insert(Kind::Cow, pos, true);
        assert!(baby_cow
            .body
            .windows(5)
            .any(|bytes| bytes == [76, 255, 255, 162, 64]));
    }

    #[test]
    fn defeated_large_slimes_split_with_unique_shared_ids_and_no_air_drop() {
        let mut mobs = Mobs::default();
        let pos = PlayerPosition::default();
        mobs.insert_sized(Kind::Slime, pos, false, 4);
        mobs.entities.get_mut(&0).unwrap().health = 1;
        let attack = mobs.player_attack(0, pos, None, 20).unwrap();
        assert!(attack.drop.is_none());
        assert!(attack.events.iter().any(|event| event.id == 0x13));
        let children: Vec<_> = mobs.entities.values().copied().collect();
        assert!((2..=4).contains(&children.len()));
        assert!(children.iter().all(|child| child.kind == Kind::Slime
            && child.size == 2
            && child.health == 4
            && child.id != 0));
        let id = children[0].id;
        mobs.entities.get_mut(&id).unwrap().health = 1;
        let result = mobs.player_attack(id, pos, None, 30).unwrap();
        assert!(result.drop.is_none());
        assert!(mobs.entities.values().any(|mob| mob.size == 1));
        let unique: std::collections::BTreeSet<_> = mobs.entities.keys().copied().collect();
        assert_eq!(unique.len(), mobs.entities.len());
        assert_eq!(
            mobs.spawn_events()
                .filter(|packet| packet.id == 0x0f)
                .count(),
            mobs.entities.len()
        );
    }

    #[test]
    fn pigman_retaliation_spreads_to_nearby_pigmen_but_not_distant_or_other_mobs() {
        let mut mobs = Mobs::default();
        let at = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        let attacked = mobs.next_id;
        mobs.insert(Kind::ZombiePigman, at, false);
        let nearby = mobs.next_id;
        mobs.insert(Kind::ZombiePigman, PlayerPosition { x: 31.5, ..at }, false);
        let above = mobs.next_id;
        mobs.insert(
            Kind::ZombiePigman,
            PlayerPosition {
                y: at.y + 17.0,
                ..at
            },
            false,
        );
        let distant = mobs.next_id;
        mobs.insert(Kind::ZombiePigman, PlayerPosition { x: 33.5, ..at }, false);
        let other_kind = mobs.next_id;
        mobs.insert(Kind::Cow, at, false);

        assert!(mobs.entities.values().all(|mob| mob.anger_until == 0));
        assert!(mobs.player_attack(attacked, at, None, 20).is_some());
        assert_eq!(mobs.entities[&attacked].anger_until, 1220);
        assert_eq!(mobs.entities[&nearby].anger_until, 1220);
        assert_eq!(mobs.entities[&above].anger_until, 0);
        assert_eq!(mobs.entities[&distant].anger_until, 0);
        assert_eq!(mobs.entities[&other_kind].anger_until, 0);
        // Another attack extends the shared timer instead of shortening it.
        assert!(mobs.player_attack(attacked, at, None, 40).is_some());
        assert_eq!(mobs.entities[&nearby].anger_until, 1240);
        assert!(mobs.hurt_player(900, at, 1240) == 0);
    }

    #[test]
    fn hard_zombie_breaks_only_closed_wooden_door_after_240_ticks() {
        let path = std::env::temp_dir().join(format!(
            "industrialrust-hard-zombie-door-{}.irw",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let mut world = World::new();
        assert!(world.place_door(&path, 1, 64, 0, 64, 0).unwrap());
        let from = PlayerPosition {
            x: 0.5,
            y: 64.0,
            z: 0.5,
        };
        let target = PlayerPosition { x: 4.5, ..from };
        assert_eq!(
            closed_wooden_door_on_path(&world, from, target),
            Some([1, 64, 0])
        );
        let mut mobs = Mobs {
            difficulty: Some(3),
            ..Mobs::default()
        };
        mobs.insert(Kind::Zombie, from, false);
        mobs.entities.get_mut(&0).unwrap().can_break_wooden_doors = true;
        assert!(mobs
            .break_wooden_doors(&mut world, &path, 20, &[target])
            .unwrap()
            .is_empty());
        assert!(mobs
            .break_wooden_doors(&mut world, &path, 259, &[target])
            .unwrap()
            .is_empty());
        assert_eq!(world.get(1, 64, 0) >> 4, 64);
        let changed = mobs
            .break_wooden_doors(&mut world, &path, 260, &[target])
            .unwrap();
        assert_eq!(changed, vec![(1, 64, 0), (1, 65, 0)]);
        assert_eq!(world.get(1, 64, 0), 0);
        assert_eq!(world.get(1, 65, 0), 0);
        let drops = mobs.take_drops();
        assert_eq!(drops.len(), 1);
        assert_eq!(drops[0].0.id, 324);
        assert!(mobs
            .break_wooden_doors(&mut world, &path, 261, &[target])
            .unwrap()
            .is_empty());
        assert!(mobs.take_drops().is_empty());
        let restored = World::load(&path).unwrap();
        assert_eq!(restored.get(1, 64, 0), 0);
        assert_eq!(restored.get(1, 65, 0), 0);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn zombies_cannot_break_on_nonhard_or_through_open_and_iron_doors() {
        let path = std::env::temp_dir().join(format!(
            "industrialrust-door-guard-{}.irw",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let mut world = World::new();
        assert!(world.place_door(&path, 1, 64, 0, 64, 0).unwrap());
        let from = PlayerPosition {
            x: 0.5,
            y: 64.0,
            z: 0.5,
        };
        let target = PlayerPosition { x: 4.5, ..from };
        let mut mobs = Mobs {
            difficulty: Some(2),
            ..Mobs::default()
        };
        mobs.insert(Kind::Zombie, from, false);
        mobs.entities.get_mut(&0).unwrap().can_break_wooden_doors = true;
        assert!(mobs
            .break_wooden_doors(&mut world, &path, 20, &[target])
            .unwrap()
            .is_empty());
        mobs.difficulty = Some(3);
        // Entering Hard does not retroactively accrue Normal-mode progress.
        assert!(mobs
            .break_wooden_doors(&mut world, &path, 260, &[target])
            .unwrap()
            .is_empty());
        assert_eq!(world.get(1, 64, 0) >> 4, 64);
        // An opened door is not a valid breaking target.
        world
            .update_and_save(&path, 1, 64, 0, (64 << 4) | 4)
            .unwrap();
        assert_eq!(closed_wooden_door_on_path(&world, from, target), None);
        mobs.break_wooden_doors(&mut world, &path, 600, &[target])
            .unwrap();
        assert_eq!(world.get(1, 64, 0) >> 4, 64);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn slime_chunks_match_java_1710_seed_and_negative_chunk_coordinates() {
        // Golden answers computed from java.util.Random.nextInt(10), not the
        // mob tick's hash-based spawn-attempt RNG.
        for (seed, cx, cz, expected) in [
            (0_u64, 0, 0, false),
            (1, 12, -3, true),
            (1, 100, 100, true),
            (1, -1, -1, false),
            (12345, -100, 300, true),
            (12345, 12, -3, false),
            (u64::MAX, 0, 0, false),
        ] {
            assert_eq!(
                is_slime_chunk(seed, cx, cz),
                expected,
                "seed={seed}, chunk=({cx},{cz})"
            );
        }
        // A block coordinate of -1 belongs to chunk -1, not chunk 0.
        assert_eq!(
            is_slime_cave_location(1, -1, 20, -1),
            is_slime_chunk(1, -1, -1)
        );
        assert!(is_slime_cave_location(1, 12 * 16, 39, -3 * 16));
        assert!(!is_slime_cave_location(1, 12 * 16, 40, -3 * 16));
        assert!(!is_slime_cave_location(1, 12 * 16 + 16, 39, -3 * 16));
    }

    #[test]
    fn neutral_pigmen_retaliate_only_when_attacked() {
        let mut mobs = Mobs::default();
        let pos = PlayerPosition::default();
        let spawn = mobs.insert(Kind::ZombiePigman, pos, false);
        assert_eq!(spawn.id, 0x0f);
        assert_eq!(mobs.hurt_player(900, pos, 10), 0);
        mobs.player_attack(0, pos, None, 20).unwrap();
        assert!(mobs.hurt_player(900, pos, 21) > 0);
        assert_eq!(mobs.hurt_player(900, pos, 1220), 0);
    }

    #[test]
    fn iron_golem_protects_villagers_and_survives_peaceful() {
        let mut mobs = Mobs::default();
        let pos = PlayerPosition::default();
        mobs.difficulty = Some(0);
        mobs.insert(Kind::Villager, pos, false);
        mobs.insert(Kind::IronGolem, pos, false);
        mobs.insert(Kind::Zombie, pos, false);
        let packets = mobs.tick(10, &World::new(), &[pos]);
        assert!(packets.iter().any(|event| event.id == 0x13));
        assert_eq!(mobs.entities.len(), 2);
        mobs.difficulty = Some(1);
        mobs.insert(Kind::Zombie, pos, false);
        mobs.tick(30, &World::new(), &[pos]);
        assert_eq!(mobs.entities.get(&3).unwrap().health, 13);
        assert_eq!(mobs.hurt_player(999, pos, 31), 2); // Easy halves melee damage
    }

    #[test]
    fn skeleton_arrow_remains_hostile_after_shooter_dies() {
        let mut mobs = Mobs::default();
        let pos = PlayerPosition::default();
        mobs.insert(Kind::Skeleton, pos, false);
        mobs.fire_arrow(Some(0), pos, 0.0, 0.0, 2.0, 3).unwrap();
        assert!(mobs.arrows.values().next().unwrap().hostile);
        mobs.entities.remove(&0);
        assert!(mobs.arrows.values().next().unwrap().hostile);
    }

    /// NEXT-036 / #1019: a player's EntityID is minted by the Hub and never
    /// enters the Mob registry, so an in-flight arrow outlives its shooter's
    /// session by construction. A hit must still apply the snapshot damage
    /// even though the shooter resolves to nothing at impact time.
    #[test]
    fn arrow_from_a_logged_out_player_still_damages_the_mob() {
        let mut mobs = Mobs::default();
        mobs.insert(
            Kind::Cow,
            PlayerPosition {
                x: 4.5,
                y: 64.0,
                z: 0.5,
            },
            false,
        );
        let cow = mobs.next_id - 1;
        // Shooter 7 is a Hub-side player ID: no entity with that ID exists
        // (or ever existed) in this registry, exactly the post-logout state.
        mobs.fire_arrow(
            Some(7),
            PlayerPosition {
                x: 0.5,
                y: 64.0,
                z: 0.5,
            },
            -90.0,
            0.0,
            2.0,
            3,
        )
        .unwrap();
        let arrow = mobs.arrows.values().next().unwrap();
        assert_eq!(arrow.shooter, Some(7));
        assert_eq!(arrow.shooter_kind, None, "players are not Mob kinds");
        assert!(!arrow.hostile, "a player arrow never becomes hostile");
        let arrow_id = arrow.id;
        let mut events = Vec::new();
        // Tick 1 reaches x=2.5; tick 2 sweeps across the cow's body column.
        mobs.tick_arrows(&World::new(), &[], 1, &mut events);
        mobs.tick_arrows(&World::new(), &[], 2, &mut events);
        assert_eq!(
            mobs.entities.get(&cow).map(|mob| mob.health),
            Some(7),
            "the full arrow damage lands although the shooter is gone"
        );
        assert!(mobs.arrows.is_empty(), "the arrow is consumed by the hit");
        assert!(
            events.iter().any(|event| event.id == 0x1c
                && event.body.len() == 10
                && event.body[..4] == cow.to_be_bytes()
                && event.body[4] == ((3 << 5) | 6)
                && f32::from_be_bytes(event.body[5..9].try_into().unwrap()) == 7.0
                && event.body[9] == 0x7f),
            "the 0x1C health metadata carries the post-hit value"
        );
        assert!(
            events.iter().any(|event| event.id == 0x13
                && event.body.len() == 5
                && event.body[0] == 1
                && event.body[1..] == arrow_id.to_be_bytes()),
            "the impacted arrow is destroyed for every observer"
        );
        assert!(
            !events.iter().any(|event| event.id == 0x11),
            "a non-lethal hit mints no experience orb"
        );
    }

    /// NEXT-036 / #1019: killing credit survives the shooter's logout. The
    /// XP orb is granted from the fire-time snapshot (`!hostile &&
    /// shooter.is_some()`), never from a live registry lookup that a logged
    /// out player would fail.
    #[test]
    fn arrow_kill_by_a_logged_out_player_still_grants_experience() {
        let mut mobs = Mobs::default();
        mobs.insert(
            Kind::Cow,
            PlayerPosition {
                x: 4.5,
                y: 64.0,
                z: 0.5,
            },
            false,
        );
        let cow = mobs.next_id - 1;
        mobs.entities.get_mut(&cow).unwrap().health = 3;
        mobs.fire_arrow(
            Some(9),
            PlayerPosition {
                x: 0.5,
                y: 64.0,
                z: 0.5,
            },
            -90.0,
            0.0,
            2.0,
            3,
        )
        .unwrap();
        let mut events = Vec::new();
        mobs.tick_arrows(&World::new(), &[], 1, &mut events);
        mobs.tick_arrows(&World::new(), &[], 2, &mut events);
        assert!(
            !mobs.entities.contains_key(&cow),
            "the killing arrow lands after the shooter logged out"
        );
        assert!(
            events
                .iter()
                .any(|event| event.id == 0x13 && event.body[1..] == cow.to_be_bytes()),
            "the dead Mob is destroyed on the wire"
        );
        assert!(
            events.iter().any(|event| event.id == 0x11),
            "the kill still credits the (departed) player with an XP orb"
        );
        assert!(
            !mobs.take_drops().is_empty(),
            "the death still queues its loot exactly once"
        );
    }

    /// NEXT-036 / #1019: the arrow's own lifetime is age-bounded and never
    /// tied to the shooter's presence: at age 100 it despawns with a
    /// Destroy even when its shooter ID resolves to nothing.
    #[test]
    fn arrows_despawn_at_age_100_even_when_the_shooter_is_gone() {
        let mut mobs = Mobs::default();
        mobs.fire_arrow(
            Some(11),
            PlayerPosition {
                x: 0.5,
                y: 64.0,
                z: 0.5,
            },
            -90.0,
            0.0,
            0.1,
            1,
        )
        .unwrap();
        let arrow_id = mobs.next_id - 1;
        mobs.arrows.get_mut(&arrow_id).unwrap().age = 99;
        let mut events = Vec::new();
        mobs.tick_arrows(&World::new(), &[], 1, &mut events);
        assert!(
            mobs.arrows.is_empty(),
            "age 100 expires the arrow regardless of the shooter"
        );
        assert!(
            events
                .iter()
                .any(|event| event.id == 0x13 && event.body[1..] == arrow_id.to_be_bytes()),
            "the expired arrow emits its destroy packet"
        );
    }
    #[test]
    fn explosion_damages_all_nearby_players_once_even_when_overlapping() {
        let mut mobs = Mobs::default();
        let nearby = PlayerPosition {
            x: 1.0,
            y: 65.0,
            z: 1.0,
        };
        let far = PlayerPosition {
            x: 100.0,
            y: 65.0,
            z: 100.0,
        };
        let explosions = [Explosion {
            position: nearby,
            radius: 3.0,
            origin: DamageOrigin::Explosion {
                kind: "Creeper",
                source_id: Some(123),
            },
        }];
        mobs.queue_explosion_hits(
            &World::new(),
            &explosions,
            &[(1, nearby), (2, nearby), (3, far)],
        );
        let first = mobs.hurt_player(1, nearby, 10);
        let second = mobs.hurt_player(2, nearby, 10);
        assert!(first > 0);
        assert_eq!(first, second);
        assert_eq!(mobs.hurt_player(1, nearby, 10), 0);
        assert_eq!(mobs.hurt_player(2, nearby, 10), 0);
        assert_eq!(mobs.hurt_player(3, far, 10), 0);
    }

    /// The strike box is the verified 1.7.10 `EntityLightningBolt` AABB:
    /// `x +/- 3 + half width`, `feet < y + 9` and `feet + height > y - 3`
    /// (docs/65 §8). Cows are 0.55 half-wide and 1.4 tall in this engine,
    /// so the horizontal cut falls between 3.5 and 3.6 blocks.
    #[test]
    fn lightning_strike_damages_mobs_inside_the_verified_box_only() {
        let bolt = PlayerPosition {
            x: 10.5,
            y: 65.0,
            z: 10.5,
        };
        let mut mobs = Mobs::default();
        mobs.insert(Kind::Cow, bolt, false);
        let struck = mobs.next_id - 1;
        // Just inside the horizontal edge (3.4 < 3.55), then beyond it.
        mobs.insert(
            Kind::Cow,
            PlayerPosition {
                x: 13.9,
                y: 65.0,
                z: 10.5,
            },
            false,
        );
        let edge = mobs.next_id - 1;
        mobs.insert(
            Kind::Cow,
            PlayerPosition {
                x: 14.1,
                y: 65.0,
                z: 10.5,
            },
            false,
        );
        let outside = mobs.next_id - 1;
        // The verified box reaches 9 blocks above the bolt: six up is still
        // struck, and feet at exactly bolt y + 9 miss (strict upper bound).
        mobs.insert(
            Kind::Cow,
            PlayerPosition {
                x: 10.5,
                y: 71.0,
                z: 10.5,
            },
            false,
        );
        let aloft = mobs.next_id - 1;
        mobs.insert(
            Kind::Cow,
            PlayerPosition {
                x: 10.5,
                y: 74.0,
                z: 10.5,
            },
            false,
        );
        let high = mobs.next_id - 1;
        // Below the bolt the box ends where the cow's head stops reaching:
        // feet at y - 4 (head 62.4) still overlaps y - 3, feet at y - 5 miss.
        mobs.insert(
            Kind::Cow,
            PlayerPosition {
                x: 10.5,
                y: 61.0,
                z: 10.5,
            },
            false,
        );
        let sunk = mobs.next_id - 1;
        mobs.insert(
            Kind::Cow,
            PlayerPosition {
                x: 10.5,
                y: 60.0,
                z: 10.5,
            },
            false,
        );
        let deep = mobs.next_id - 1;

        let events = mobs.queue_lightning_hits(bolt, &[]);
        assert_eq!(mobs.entities[&struck].health, 5, "flat 5 damage");
        assert_eq!(mobs.entities[&edge].health, 5, "the edge is inside");
        assert_eq!(mobs.entities[&outside].health, 10, "beyond the box");
        assert_eq!(mobs.entities[&aloft].health, 5, "six blocks up is struck");
        assert_eq!(mobs.entities[&high].health, 10, "feet at y+9 miss");
        assert_eq!(mobs.entities[&sunk].health, 5, "head overlaps the box");
        assert_eq!(mobs.entities[&deep].health, 10, "fully below the box");
        // Four victims: hurt status (0x1a value 2), health metadata and a
        // knockback each; nobody died, so no destroy packets exist.
        assert_eq!(
            events
                .iter()
                .filter(|event| event.id == 0x1a && event.body.last() == Some(&2))
                .count(),
            4
        );
        assert!(
            !events.iter().any(|event| event.id == 0x13),
            "healthy cows survive the bolt"
        );
    }

    /// EntityCreeper.onStruckByLightning (verified 1.7.10) takes the 5 damage
    /// through super and then sets DataWatcher byte 17. A charged creeper
    /// broadcasts the metadata once and detonates at double radius.
    #[test]
    fn lightning_charges_surviving_creepers_and_doubles_their_blast() {
        let bolt = PlayerPosition {
            x: 0.5,
            y: 64.0,
            z: 0.5,
        };
        let world = World::new();
        let mut mobs = Mobs::default();
        mobs.insert(Kind::Creeper, bolt, false);
        let id = mobs.next_id - 1;
        let events = mobs.queue_lightning_hits(bolt, &[]);
        assert_eq!(mobs.entities[&id].health, 15, "the super-call damage");
        assert!(mobs.entities[&id].creeper_powered);
        let mut charge = id.to_be_bytes().to_vec();
        charge.extend_from_slice(&[17, 1, 0x7f]);
        assert!(
            events
                .iter()
                .any(|event| event.id == 0x1c && event.body == charge),
            "byte 17 = 1 is broadcast to trackers"
        );
        // A second bolt onto the already-charged creeper never re-sends it.
        let again = mobs.queue_lightning_hits(bolt, &[]);
        assert!(!again
            .iter()
            .any(|event| event.id == 0x1c && event.body == charge));

        // The charge survives into the detonation: fuse out with a visible
        // player and the blast is radius 6, not 3 (EntityCreeper.onDeath).
        let player = PlayerPosition { x: 2.0, ..bolt };
        let mut radii = Vec::new();
        for tick in 1..=120 {
            mobs.tick(tick, &world, &[player]);
            radii.extend(mobs.take_explosions().iter().map(|blast| blast.radius));
        }
        assert_eq!(radii, vec![6.0], "one charged blast at double radius");

        // Control: an untouched creeper still detonates at the plain radius.
        let mut plain = Mobs::default();
        plain.insert(Kind::Creeper, bolt, false);
        let mut radii = Vec::new();
        for tick in 1..=120 {
            plain.tick(tick, &world, &[player]);
            radii.extend(plain.take_explosions().iter().map(|blast| blast.radius));
        }
        assert_eq!(radii, vec![3.0], "uncharged creepers stay at radius 3");
    }

    /// EntityPig.onStruckByLightning (verified 1.7.10) never calls super:
    /// the pig takes no damage and no loot, it is destroyed and a fresh full
    /// health Zombie Pigman spawns in exactly its place.
    #[test]
    fn lightning_converts_pigs_into_zombie_pigmen_without_damage() {
        let bolt = PlayerPosition {
            x: 10.5,
            y: 65.0,
            z: 10.5,
        };
        let mut mobs = Mobs::default();
        // Even a one-hit pig converts whole: vanilla applies no damage.
        mobs.insert(Kind::Pig, bolt, false);
        let pig = mobs.next_id - 1;
        mobs.entities.get_mut(&pig).unwrap().health = 1;
        mobs.insert(
            Kind::Pig,
            PlayerPosition {
                x: 16.5,
                y: 65.0,
                z: 10.5,
            },
            false,
        );
        let distant = mobs.next_id - 1;

        let events = mobs.queue_lightning_hits(bolt, &[]);
        assert!(!mobs.entities.contains_key(&pig), "the pig is gone");
        let mut destroyed = vec![1u8];
        destroyed.extend_from_slice(&pig.to_be_bytes());
        assert!(events
            .iter()
            .any(|event| event.id == 0x13 && event.body == destroyed));
        let replacements: Vec<_> = mobs
            .entities
            .values()
            .filter(|mob| mob.kind == Kind::ZombiePigman)
            .collect();
        assert_eq!(replacements.len(), 1, "exactly one pigman appears");
        let pigman = replacements[0];
        assert_eq!(pigman.position, bolt, "the pigman takes the pig's place");
        assert_eq!(pigman.health, 20, "a brand-new 1.7.10 pigman");
        assert_ne!(pigman.id, pig, "vanilla spawns a new entity id");
        assert_eq!(
            mobs.entities[&distant].health, 10,
            "the far pig is untouched"
        );
        assert_eq!(mobs.entities[&distant].kind, Kind::Pig);
        assert!(
            mobs.take_drops().is_empty(),
            "a converted pig leaves no pork or saddle behind"
        );
        assert!(
            !events.iter().any(|event| event.id == 0x11),
            "the conversion mints no XP orb"
        );
    }

    /// The charge is durable NBT-style state (`powered` in vanilla): it must
    /// survive a restart through the JSON snapshot, and the respawn packet
    /// seen by joining clients must carry byte 17 so the aura renders.
    #[test]
    fn charged_creepers_keep_their_aura_across_restarts() {
        let root = std::env::temp_dir().join(format!(
            "industrialrust-lightning-charge-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("mobs.json");
        let world = World::new();
        let bolt = PlayerPosition {
            x: 20.5,
            y: 65.0,
            z: 20.5,
        };
        let mut mobs = Mobs::load_or_new(&world, true, 2, &path).unwrap();
        mobs.insert(Kind::Creeper, bolt, false);
        let charged = mobs.next_id - 1;
        mobs.insert(
            Kind::Creeper,
            PlayerPosition {
                x: 40.5,
                y: 65.0,
                z: 20.5,
            },
            false,
        );
        let plain = mobs.next_id - 1;
        mobs.queue_lightning_hits(bolt, &[]);
        mobs.save(&world).unwrap();

        let reloaded = Mobs::load_or_new(&world, true, 2, &path).unwrap();
        assert!(reloaded.entities[&charged].creeper_powered);
        assert!(!reloaded.entities[&plain].creeper_powered);
        let body = reloaded.entities[&charged].spawn().body;
        assert!(body.windows(2).any(|pair| pair == [17, 1]));
        let body = reloaded.entities[&plain].spawn().body;
        assert!(!body.windows(2).any(|pair| pair == [17, 1]));
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn lightning_finishes_wounded_mobs_and_queues_lightning_player_hits() {
        let bolt = PlayerPosition {
            x: 10.5,
            y: 65.0,
            z: 10.5,
        };
        let mut mobs = Mobs::default();
        mobs.insert(Kind::Sheep, bolt, false);
        let id = mobs.next_id - 1;
        mobs.entities.get_mut(&id).unwrap().health = 3;
        let near = PlayerPosition {
            x: 11.5,
            y: 65.0,
            z: 10.5,
        };
        let far = PlayerPosition {
            x: 40.5,
            y: 65.0,
            z: 10.5,
        };
        let events = mobs.queue_lightning_hits(bolt, &[(7, near), (8, far)]);
        assert!(!mobs.entities.contains_key(&id));
        assert!(events
            .iter()
            .any(|event| event.id == 0x1a && event.body.last() == Some(&3)));
        assert!(events.iter().any(|event| event.id == 0x13));
        assert!(
            !events.iter().any(|event| event.id == 0x11),
            "a weather kill mints no XP orb events"
        );
        let drops = mobs.take_drops();
        assert!(
            drops.iter().any(|(stack, _)| stack.id == 35),
            "the sheep drops its loot like any other death"
        );
        // The near participant carries the queued Lightning origin; the far
        // one carries nothing.
        let hit = mobs.hurt_player_detailed(7, near, 50, 20.0);
        assert!(hit.amount > 0);
        assert_eq!(hit.origin, DamageOrigin::Lightning);
        let miss = mobs.hurt_player_detailed(8, far, 50, 20.0);
        assert_eq!(miss.amount, 0);
    }

    /// ADD-049 / #473: an explosion chain that overlaps the same Mob must
    /// kill and loot it exactly once. Reprocessing a blast (a late TNT
    /// notification or chunk re-send replaying the same event) must never
    /// queue the same death's items a second time, and the durable store
    /// must reflect exactly one death.
    #[test]
    fn chained_explosions_kill_and_loot_each_mob_exactly_once() {
        let at = PlayerPosition {
            x: 2.5,
            y: 65.0,
            z: 2.5,
        };
        let blast = |x: f64| Explosion {
            position: PlayerPosition { x, ..at },
            radius: 4.0,
            origin: DamageOrigin::Explosion {
                kind: "TNT",
                source_id: None,
            },
        };
        let root = std::env::temp_dir().join(format!(
            "industrialrust-add049-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("mobs.json");
        let world = World::new();
        let mut mobs = Mobs::load_or_new(&world, true, 2, &path).unwrap();
        mobs.insert(Kind::Pig, at, false);
        let id = mobs.next_id - 1;
        let animal = mobs.entities.get_mut(&id).unwrap();
        animal.saddled = true;
        animal.health = 1;

        // Two overlapping blasts of one chain in the same batch: the Mob
        // dies under the first, so the second finds nothing left to kill.
        let events = mobs.queue_explosion_hits(&world, &[blast(2.5), blast(3.0)], &[]);
        assert_eq!(
            events.iter().filter(|event| event.id == 0x13).count(),
            1,
            "the Mob is destroyed exactly once across the chain"
        );
        assert!(!mobs.entities.contains_key(&id));
        assert!(
            !events.iter().any(|event| event.id == 0x11),
            "an explosion kill mints no XP orb events"
        );
        let first = mobs.take_drops();
        assert!(!first.is_empty(), "the saddled pig drops its loot");
        assert_eq!(
            first.iter().filter(|(stack, _)| stack.id == 329).count(),
            1,
            "exactly one saddle for one death"
        );

        // A replayed blast after the death cannot re-kill the removed
        // entity or requeue its loot; pending drops drain exactly once.
        let replay = mobs.queue_explosion_hits(&world, &[blast(2.5)], &[]);
        assert!(replay.is_empty(), "a replayed blast produces no events");
        assert!(mobs.take_drops().is_empty(), "pending drops drain once");

        // The durable store reflects one death: a reload keeps the Mob gone
        // and never resurrects pending loot.
        mobs.save(&world).unwrap();
        let mut reloaded = Mobs::load_or_new(&world, true, 2, &path).unwrap();
        assert!(
            !reloaded.entities.contains_key(&id),
            "the killed Mob stays dead across a reload"
        );
        assert!(
            reloaded.take_drops().is_empty(),
            "a reload cannot re-queue the committed death loot"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn xp_orb_pickup_uses_protocol5_fixed_width_entity_ids() {
        let pos = PlayerPosition::default();
        for collector in [1i32, 128, -7] {
            let mut mobs = Mobs {
                next_id: BASE_ID,
                ..Mobs::default()
            };
            let spawn = mobs.spawn_xp(pos, 5).unwrap();
            assert_eq!(spawn.id, 0x11);
            let (amount, events) = mobs.collect_xp(pos, collector).unwrap();
            assert_eq!(amount, 5);
            assert_eq!(events.len(), 2);
            let pickup = &events[0];
            assert_eq!(pickup.id, 0x0d);
            let mut expected = BASE_ID.to_be_bytes().to_vec();
            expected.extend_from_slice(&collector.to_be_bytes());
            assert_eq!(pickup.body, expected);
            assert_eq!(pickup.body.len(), 8);
            assert_eq!(events[1].id, 0x13);
            assert_eq!(events[1].body, {
                let mut bytes = vec![1u8];
                bytes.extend_from_slice(&BASE_ID.to_be_bytes());
                bytes
            });
            assert!(mobs.orbs.is_empty());
            assert!(mobs.collect_xp(pos, collector).is_none());
        }
    }

    #[test]
    fn xp_orbs_expire_after_five_minutes_and_notify_clients() {
        let mut mobs = Mobs::default();
        let at = PlayerPosition::default();
        let spawned = mobs.spawn_xp(at, 5).unwrap();
        let id = *mobs.orbs.keys().next().unwrap();
        assert_eq!(spawned.id, 0x11);
        assert_eq!(mobs.tick(5999, &World::new(), &[]).len(), 0);
        assert!(mobs.orbs.contains_key(&id));
        let destroyed = mobs.tick(6000, &World::new(), &[]);
        assert_eq!(destroyed.len(), 1);
        assert_eq!(destroyed[0].id, 0x13);
        assert!(mobs.orbs.is_empty());
        assert_eq!(mobs.spawn_events().count(), 0);
    }
    #[test]
    fn world_spawn_and_player_exclusion_apply_to_all_natural_candidates() {
        let world = World::natural(42);
        let y = world.spawn_y();
        let player = PlayerPosition { x: 60.5, y, z: 0.5 };
        let candidate = |x| PlayerPosition { x, y, z: 0.5 };
        assert!(!natural_spawn_location_ok(
            &world,
            candidate(24.4),
            &[player]
        ));
        assert!(!natural_spawn_location_ok(
            &world,
            candidate(24.5),
            &[player]
        ));
        assert!(natural_spawn_location_ok(
            &world,
            candidate(24.501),
            &[player]
        ));
        assert!(!natural_spawn_location_ok(
            &world,
            candidate(36.6),
            &[candidate(40.0)]
        ));
        assert!(!natural_spawn_location_ok(
            &world,
            candidate(200.5),
            &[player]
        ));
        assert!(!natural_spawn_location_ok(&world, candidate(45.5), &[]));
        assert!(Mobs::new_with_difficulty(&world, true, 0)
            .entities
            .is_empty());
        assert!(Mobs::new_with_difficulty(&world, true, 3)
            .entities
            .is_empty());
    }
    #[test]
    fn zombie_attacks_player_before_equally_close_villager() {
        let at = PlayerPosition::default();
        let world = World::new();
        let mut mobs = Mobs {
            difficulty: Some(2),
            ..Mobs::default()
        };
        mobs.insert(Kind::Zombie, at, false);
        mobs.insert(Kind::Villager, at, false);
        let mut packets = Vec::new();
        mobs.zombies_attack_villagers(20, &world, &[at], &mut packets);
        assert!(packets.is_empty());
        assert_eq!(mobs.entities.get(&1).unwrap().health, 20);
        assert_eq!(mobs.hurt_player(900, at, 21), 3);
    }
    #[test]
    fn zombie_villager_infection_survives_restart_and_new_clients() {
        let world = World::natural(2468);
        let path = std::env::temp_dir().join(format!(
            "industrialrust-mobs-{}-infected.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let mut mobs = Mobs::load_or_new(&world, true, 3, &path).unwrap();
        let at = PlayerPosition {
            x: 40.5,
            y: 200.0,
            z: 40.5,
        };
        let attacker_id = mobs.next_id;
        mobs.insert(Kind::Zombie, at, false);
        let original_villager_id = mobs.next_id;
        mobs.insert(
            Kind::Villager,
            PlayerPosition {
                x: at.x + 1.0,
                ..at
            },
            true,
        );
        mobs.entities
            .get_mut(&original_villager_id)
            .unwrap()
            .profession = 4;
        let mut events = Vec::new();
        for tick in (20..=140).step_by(20) {
            mobs.zombies_attack_villagers(tick, &world, &[], &mut events);
        }

        let infected = *mobs
            .entities
            .values()
            .find(|mob| mob.zombie_villager)
            .expect("hard difficulty should infect the villager");
        assert_eq!(events.iter().filter(|event| event.id == 0x13).count(), 1);
        assert_eq!(events.iter().filter(|event| event.id == 0x0f).count(), 1);
        assert!(!mobs.entities.contains_key(&original_villager_id));
        assert!(infected.id > original_villager_id);
        assert!(infected.baby);
        assert_eq!(infected.profession, 4);
        mobs.save(&world).unwrap();

        let restored = Mobs::load_or_new(&world, true, 3, &path).unwrap();
        assert_eq!(restored.entities.len(), 2);
        assert!(restored.entities.contains_key(&attacker_id));
        assert!(!restored.entities.contains_key(&original_villager_id));
        let rejoined = *restored.entities.get(&infected.id).unwrap();
        assert_eq!(rejoined.kind, Kind::Zombie);
        assert!(rejoined.zombie_villager);
        assert_eq!(rejoined.profession, 4);
        assert!(rejoined.baby);
        assert_eq!(rejoined.health, infected.health);
        assert_eq!(restored.next_id, infected.id + 1);
        // An observer connecting only after restart sees the infected flag
        // and the same unique ID through the authoritative spawn snapshot.
        let snapshot = restored
            .spawn_events()
            .find(|event| event.id == 0x0f && event.body.windows(2).any(|w| w == [13, 1]))
            .expect("new client must receive zombie-villager metadata");
        let mut expected_id = Vec::new();
        write_varint(infected.id as u32, &mut expected_id);
        assert!(snapshot.body.starts_with(&expected_id));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn zombie_villager_metadata_and_infection_follow_difficulty() {
        let at = PlayerPosition {
            x: 0.5,
            y: 64.0,
            z: 0.5,
        };
        let world = World::new();
        for (difficulty, convert) in [(1, false), (3, true)] {
            let mut mobs = Mobs {
                difficulty: Some(difficulty),
                ..Mobs::default()
            };
            let zombie_id = mobs.next_id;
            mobs.insert(Kind::Zombie, at, false);
            let villager_id = mobs.next_id;
            mobs.insert(
                Kind::Villager,
                PlayerPosition {
                    x: at.x + 1.0,
                    ..at
                },
                false,
            );
            mobs.entities.get_mut(&villager_id).unwrap().profession = 2;
            let mut all_events = Vec::new();
            for tick in (20..=140).step_by(20) {
                mobs.zombies_attack_villagers(tick, &world, &[], &mut all_events);
            }
            assert!(!mobs.entities.contains_key(&villager_id));
            assert!(all_events.iter().any(|event| event.id == 0x13));
            let infected: Vec<_> = mobs
                .entities
                .values()
                .filter(|mob| mob.zombie_villager)
                .collect();
            assert_eq!(infected.len(), usize::from(convert));
            assert!(mobs.entities.contains_key(&zombie_id));
            if convert {
                let infected = infected[0];
                assert!(infected.id != villager_id && infected.id != zombie_id);
                assert_eq!(infected.profession, 2);
                assert!(infected
                    .spawn()
                    .body
                    .windows(2)
                    .any(|entry| entry == [13, 1]));
            }
        }
        let mut previous = Mobs::default();
        previous.insert(Kind::Zombie, at, false);
        let mut legacy = serde_json::to_value(previous.entities.get(&0).unwrap()).unwrap();
        let _ = legacy.as_object_mut().unwrap().remove("zombie_villager");
        let old: Mob = serde_json::from_value(legacy).unwrap();
        assert!(!old.zombie_villager);
        assert!(!zombie_infects_villager(1, 0));
        assert!(zombie_infects_villager(2, 0));
        assert!(!zombie_infects_villager(2, 1));
        assert!(zombie_infects_villager(3, 1));
    }
    #[test]
    fn natural_spawning_skips_malformed_players_without_losing_valid_origins() {
        // The first origin can select an invalid player when the online
        // snapshot mixes malformed coordinates with a legitimate player.
        // Such entries must not consume the bounded four origin attempts.
        let world = World::natural(0);
        let valid = PlayerPosition {
            x: 512.5,
            y: world.spawn_y(),
            z: 512.5,
        };
        let invalid = [
            PlayerPosition {
                x: f64::NAN,
                ..valid
            },
            PlayerPosition {
                z: f64::INFINITY,
                ..valid
            },
            PlayerPosition {
                x: f64::from(i32::MAX) + 1.0,
                ..valid
            },
            // These are valid for chunk-union mob-cap accounting, but not
            // for choosing an in-world natural-spawn origin.
            PlayerPosition { y: -1.0, ..valid },
            PlayerPosition { y: 256.0, ..valid },
            PlayerPosition { y: 300.0, ..valid },
            PlayerPosition {
                x: f64::from(crate::world::WORLD_LIMIT),
                ..valid
            },
            PlayerPosition {
                z: -f64::from(crate::world::WORLD_LIMIT) - 1.0,
                ..valid
            },
        ];
        let now = 18_040;
        let mut baseline = Mobs::new_with_difficulty(&world, true, 2);
        let mut baseline_events = Vec::new();
        let mut baseline_lighting = world.lighting_sampler();
        baseline.spawn_natural(
            now,
            &world,
            &mut baseline_lighting,
            &[valid],
            &mut baseline_events,
        );
        assert!(!baseline.entities.is_empty());

        let snapshot = |mobs: &Mobs| {
            mobs.entities
                .values()
                .map(|mob| {
                    (
                        mob.kind,
                        mob.position.x.to_bits(),
                        mob.position.y.to_bits(),
                        mob.position.z.to_bits(),
                    )
                })
                .collect::<Vec<_>>()
        };
        for bad in invalid {
            for online in [[bad, valid], [valid, bad]] {
                let mut mixed = Mobs::new_with_difficulty(&world, true, 2);
                let mut mixed_events = Vec::new();
                let mut mixed_lighting = world.lighting_sampler();
                mixed.spawn_natural(now, &world, &mut mixed_lighting, &online, &mut mixed_events);
                assert_eq!(snapshot(&mixed), snapshot(&baseline));
                assert_eq!(mixed_events.len(), baseline_events.len());
            }
        }
        let mut invalid_only = Mobs::new_with_difficulty(&world, true, 2);
        let mut invalid_events = Vec::new();
        let mut invalid_lighting = world.lighting_sampler();
        invalid_only.spawn_natural(
            now,
            &world,
            &mut invalid_lighting,
            &invalid,
            &mut invalid_events,
        );
        assert!(invalid_only.entities.is_empty());
        assert!(invalid_events.is_empty());
    }

    #[test]
    fn natural_spawning_catch_up_does_not_skip_a_crossed_twenty_tick_boundary() {
        // The poll ends at 18_041, but the two simulated ticks include
        // 18_040. The old now-only gate skipped the entire spawn attempt.
        let world = World::natural(0);
        let player = PlayerPosition {
            x: 512.5,
            y: world.spawn_y(),
            z: 512.5,
        };
        let mut mobs = Mobs::new_with_difficulty(&world, true, 2);
        mobs.last_tick = 18_039;
        let events = mobs.tick(18_041, &world, &[player]);
        assert!(
            mobs.entities.values().any(|mob| mob.kind == Kind::Zombie),
            "the crossed 20-tick boundary must trigger the eligible pack"
        );
        assert!(
            events.iter().any(|event| event.id == 0x0f),
            "the spawned mob must be announced to Protocol 5 clients"
        );
        let entity_count = mobs.entities.len();
        assert!(mobs.tick(18_041, &world, &[player]).is_empty());
        assert_eq!(mobs.entities.len(), entity_count);
    }

    #[test]
    fn natural_spawning_retries_after_a_pack_with_no_eligible_members() {
        // At this tick, the first origin selects a surface slime in plains
        // (ineligible), while the second selects a zombie. A failed first
        // pack must not stop the remaining three bounded origin attempts.
        let world = World::natural(0);
        let now = 18_040_u64;
        let first_seed = hash(now);
        let second_seed = hash(now ^ 0x9e3779b97f4a7c15);
        assert_eq!(
            overworld_monster_kind(hash(first_seed ^ 0xd1a7c4b500137e6d)),
            Kind::Slime
        );
        assert_eq!(
            overworld_monster_kind(hash(second_seed ^ 0xd1a7c4b500137e6d)),
            Kind::Zombie
        );
        let player = PlayerPosition {
            x: 512.5,
            y: world.spawn_y(),
            z: 512.5,
        };
        let (dx, dz) = natural_spawn_horizontal_offset(first_seed);
        let first_y = world.surface_height_at(512 + dx, 512 + dz).unwrap() + 1;
        assert!(first_y >= 40);
        assert_eq!(world.biome_at(512 + dx, 512 + dz), 1);

        let mut mobs = Mobs::new_with_difficulty(&world, true, 2);
        let mut events = Vec::new();
        let mut lighting = world.lighting_sampler();
        mobs.spawn_natural(now, &world, &mut lighting, &[player], &mut events);
        assert!(
            mobs.entities.values().any(|mob| mob.kind == Kind::Zombie),
            "second origin must be attempted after the rejected slime pack"
        );
        assert!(!events.is_empty());
    }

    #[test]
    fn natural_mobs_spawn_in_protocol5() {
        let world = World::natural(42);
        let mut mobs = Mobs::new_with_difficulty(&world, true, 1);
        // Starting a new world never sidesteps the spawn eligibility checks.
        assert!(mobs.entities.is_empty());
        assert_eq!(mobs.next_id, BASE_ID);
        let position = PlayerPosition {
            x: 32.5,
            y: world.spawn_y(),
            z: 32.5,
        };
        mobs.insert(Kind::Zombie, position, false);
        let zombie = *mobs.entities.values().next().unwrap();
        assert_eq!(zombie.kind, Kind::Zombie);
        let packet = zombie.spawn();
        assert_eq!(packet.id, 0x0f);
        assert_eq!(packet.body[3], 54);
        assert!(packet.body.ends_with(&[0x66, 0x41, 0xa0, 0, 0, 0x7f]));
        let position = zombie.position;
        for tick in [100, 111] {
            assert!(mobs
                .player_attack(
                    zombie.id,
                    position,
                    Some(Stack {
                        id: 276,
                        count: 1,
                        damage: 0,
                        nbt: None,
                    }),
                    tick
                )
                .unwrap()
                .drop
                .is_none());
        }
        assert_eq!(
            mobs.player_attack(
                zombie.id,
                position,
                Some(Stack {
                    id: 276,
                    count: 1,
                    damage: 0,
                    nbt: None,
                }),
                122
            )
            .unwrap()
            .drop
            .unwrap()
            .0
            .id,
            367
        );
    }
    #[test]
    fn passive_animals_require_two_feedings_and_obey_breeding_cooldown() {
        let mut mobs = Mobs::default();
        let at = PlayerPosition::default();
        let wheat = Some(Stack {
            id: 296,
            count: 1,
            damage: 0,
            nbt: None,
        });
        mobs.insert(Kind::Cow, at, false);
        mobs.insert(
            Kind::Cow,
            PlayerPosition {
                x: at.x + 1.0,
                ..at
            },
            false,
        );
        let first = mobs.feed(0, at, wheat, 100).unwrap();
        assert_eq!(first.len(), 1); // heart effect only
        assert!(!mobs.entities.values().any(|m| m.baby));
        assert!(mobs.feed(0, at, wheat, 101).is_none()); // no repeated payment
        let second = mobs.feed(1, at, wheat, 102).unwrap();
        assert_eq!(second.len(), 2); // hearts plus authoritative calf
        assert_eq!(mobs.entities.values().filter(|m| m.baby).count(), 1);
        assert!(mobs.feed(0, at, wheat, 103).is_none());
        assert!(mobs.feed(1, at, wheat, 6101).is_none());
        assert!(mobs.feed(0, at, wheat, 6102).is_some());
    }

    #[test]
    fn natural_cap_excludes_persistent_villagers_guardians_and_bosses() {
        for species in [
            Kind::Villager,
            Kind::IronGolem,
            Kind::Wither,
            Kind::EnderDragon,
        ] {
            assert!(!species.counts_toward_natural_cap(true));
            assert!(!species.counts_toward_natural_cap(false));
        }
        assert!(Kind::Cow.counts_toward_natural_cap(true));
        assert!(Kind::Ghast.counts_toward_natural_cap(false));
        assert!(!Kind::Ghast.counts_toward_natural_cap(true));
    }

    #[test]
    fn natural_ghast_origin_does_not_require_ground_support() {
        let world = World::new();
        let floating = PlayerPosition {
            x: 64.5,
            y: 80.0,
            z: 0.5,
        };
        let player = PlayerPosition { x: 0.5, ..floating };
        assert!(!physics::supported(&world, &floating));
        assert!(natural_spawn_origin_ok(&world, floating, &[player]));
        assert!(natural_spawn_body_ok(&world, Kind::Ghast, floating, 1));
        assert!(!natural_spawn_body_ok(&world, Kind::Skeleton, floating, 1));
    }

    #[test]
    fn hostile_arrows_can_hit_other_mobs_without_hitting_the_shooter() {
        let mut mobs = Mobs::default();
        let at = PlayerPosition {
            x: 0.5,
            y: 70.0,
            z: 0.5,
        };
        mobs.insert(Kind::Skeleton, at, false);
        mobs.insert(Kind::Cow, PlayerPosition { x: 2.5, ..at }, false);
        mobs.fire_arrow(Some(0), at, 0.0, 0.0, 1.5, 3).unwrap();
        let projectile = mobs.arrows.values_mut().next().unwrap();
        projectile.position = PlayerPosition {
            x: 1.6,
            y: 71.3,
            z: 0.5,
        };
        projectile.velocity = [1.0, 0.0, 0.0];
        let mut events = Vec::new();
        mobs.tick_arrows(&World::new(), &[], 10, &mut events);
        assert_eq!(mobs.entities.get(&0).unwrap().health, 20);
        assert_eq!(mobs.entities.get(&1).unwrap().health, 7);
        assert!(mobs.arrows.is_empty());
    }

    #[test]
    fn natural_spawn_checks_propagated_light_and_night() {
        let mut world = World::new();
        let x = 2;
        let y = 70;
        let z = 2;
        assert_eq!(world.light_at(x, y, z).0, 0);
        assert!(!spawn_light_ok(0, 15, 6000, false));
        assert!(spawn_light_ok(0, 15, 18000, false));
        assert!(!spawn_light_ok(9, 0, 18000, false));
        world.import_block(x, y, z, 50 << 4).unwrap();
        assert_eq!(world.light_at(x + 1, y, z).0, 13);
        assert!(!spawn_light_ok(
            world.light_at(x + 1, y, z).0,
            0,
            18000,
            false
        ));
    }
    #[test]
    fn skeleton_line_of_sight_is_blocked_by_a_stone_wall() {
        let mut world = World::new();
        let a = PlayerPosition {
            x: 0.5,
            y: 66.0,
            z: 0.5,
        };
        let b = PlayerPosition {
            x: 4.5,
            y: 66.0,
            z: 0.5,
        };
        assert!(can_see(&world, a, b));
        world.import_block(2, 67, 0, 1 << 4).unwrap();
        assert!(!can_see(&world, a, b));
    }
    #[test]
    fn explosions_respect_block_occlusion() {
        let mut world = World::new();
        let source = PlayerPosition {
            x: 0.5,
            y: 66.0,
            z: 0.5,
        };
        let target = PlayerPosition {
            x: 4.5,
            y: 66.0,
            z: 0.5,
        };
        let blast = Explosion {
            position: source,
            radius: 3.0,
            origin: DamageOrigin::Explosion {
                kind: "Creeper",
                source_id: None,
            },
        };
        let clear = blast_damage(&world, &blast, target);
        assert!(clear > 0);
        for y in 66..=68 {
            for z in -1..=1 {
                world.import_block(2, y, z, 1 << 4).unwrap();
            }
        }
        assert!(blast_damage(&world, &blast, target) < clear);
    }
    #[test]
    fn explosion_exposure_samples_both_horizontal_axes_symmetrically() {
        let from = PlayerPosition {
            x: 0.5,
            y: 66.0,
            z: 0.5,
        };
        let east = PlayerPosition { x: 4.5, ..from };
        let south = PlayerPosition { z: 4.5, ..from };
        let clear = World::new();
        assert_eq!(blast_exposure(&clear, from, east), 1.0);
        assert_eq!(blast_exposure(&clear, from, south), 1.0);

        let mut east_wall = World::new();
        let mut south_wall = World::new();
        for y in 66..=68 {
            for offset in -1..=1 {
                east_wall.import_block(2, y, offset, 1 << 4).unwrap();
                south_wall.import_block(offset, y, 2, 1 << 4).unwrap();
            }
        }
        let east_exposure = blast_exposure(&east_wall, from, east);
        let south_exposure = blast_exposure(&south_wall, from, south);
        assert!(east_exposure < 1.0);
        assert_eq!(east_exposure, south_exposure);
    }

    #[test]
    fn sheep_shearing_is_single_use_and_shared_with_joiners() {
        let mut mobs = Mobs::default();
        let at = PlayerPosition {
            x: 0.5,
            y: 66.0,
            z: 0.5,
        };
        let spawn = mobs.insert(Kind::Sheep, at, false);
        assert_eq!(spawn.id, 0x0f);
        let held = Some(Stack {
            id: 359,
            count: 1,
            damage: 0,
            nbt: None,
        });
        let (wool, metadata) = mobs.shear(0, at, held).unwrap();
        assert_eq!(wool.id, 35);
        assert_eq!(metadata.id, 0x1c);
        assert!(mobs.shear(0, at, held).is_none());
        let snapshot = mobs.spawn_events().next().unwrap();
        assert!(snapshot.body.windows(2).any(|part| part == [16, 0x10]));
    }
    #[test]
    fn flat_world_has_no_mobs_and_bow_shot_is_bounded() {
        assert!(Mobs::new_with_difficulty(&World::new(), true, 1)
            .entities
            .is_empty());
        let mut mobs = Mobs::default();
        assert!(mobs
            .fire_arrow(None, PlayerPosition::default(), 0.0, 0.0, 3.0, 4)
            .is_some());
        assert_eq!(mobs.arrows.len(), 1);
        assert_eq!(mobs.arrows.values().next().unwrap().spawn().id, 0x0e);
    }
    #[test]
    fn dispenser_arrow_mob_damage_and_death_are_not_duplicated() {
        let mut mobs = Mobs::default();
        let at = PlayerPosition {
            x: 2.0,
            y: 70.0,
            z: 0.5,
        };
        let id = mobs.next_id;
        mobs.insert(Kind::Cow, at, false);
        let initial_health = mobs.entities[&id].health;
        assert!(mobs
            .projectile_targets()
            .iter()
            .any(|target| target.0 == id));
        let (hit_at, events) = mobs.damage_from_dispenser_arrow(id, 20).unwrap();
        assert_eq!(hit_at.x, at.x);
        assert_eq!(events.len(), 2);
        assert_eq!(mobs.entities[&id].health, initial_health - 2);
        assert!(mobs.damage_from_dispenser_arrow(id, 20).is_none());
        assert_eq!(mobs.entities[&id].health, initial_health - 2);
        mobs.entities.get_mut(&id).unwrap().health = 2;
        let (_, events) = mobs.damage_from_dispenser_arrow(id, 30).unwrap();
        assert!(events.iter().any(|event| event.id == 0x13));
        assert!(!mobs.entities.contains_key(&id));
        assert!(mobs.damage_from_dispenser_arrow(id, 40).is_none());
        assert!(mobs
            .projectile_targets()
            .iter()
            .all(|target| target.0 != id));
    }

    /// First generated-village footprint centre for the seed, found through
    /// the pure `worldgen::village_center` lookup (same style as the
    /// worldgen village tests).
    fn golem_village_for(seed: u64) -> (i32, i32, i32) {
        for gx in -8..=8i32 {
            for gz in -8..=8i32 {
                let cx = gx * 192 + 48;
                let cz = gz * 192 + 48;
                if let Some(centre) = crate::worldgen::village_center(seed, cx, cz) {
                    return centre;
                }
            }
        }
        panic!("seed {seed} must generate a village within cells -8..8");
    }

    /// The first `count` attempt windows whose deterministic 1/700 village
    /// golem roll passes, so tests exercise a guaranteed "forced" success
    /// without any production test hook.
    fn passing_golem_windows(seed: u64, cx: i32, cz: i32, count: usize) -> Vec<u64> {
        (1..200_000u64)
            .filter(|window| {
                village_golem_roll(seed, cx, cz, *window)
                    .is_multiple_of(VILLAGE_GOLEM_CHANCE_DENOMINATOR)
            })
            .take(count)
            .collect()
    }

    #[test]
    fn peaceful_blocks_natural_village_golem_spawning() {
        let seed = 42;
        let world = World::expanded(seed, crate::dimensions::Dimension::Overworld);
        let (cx, base, cz) = golem_village_for(seed);
        let window = passing_golem_windows(seed, cx, cz, 1)[0];
        let player = PlayerPosition {
            x: f64::from(cx) + 0.5,
            y: f64::from(base) + 1.0,
            z: f64::from(cz) + 0.5,
        };
        let mut mobs = Mobs::new_with_difficulty(&world, true, 0);
        let mut events = Vec::new();
        mobs.spawn_village_golems(
            window * VILLAGE_GOLEM_ATTEMPT_INTERVAL,
            &world,
            &[player],
            &mut events,
        );
        assert!(events.is_empty());
        assert!(mobs.entities.is_empty());
    }

    #[test]
    fn players_far_from_any_village_spawn_no_golem() {
        let seed = 42;
        let world = World::expanded(seed, crate::dimensions::Dimension::Overworld);
        let (cx, base, cz) = golem_village_for(seed);
        let window = passing_golem_windows(seed, cx, cz, 1)[0];
        // One block past the footprint edge resolves to no village at all,
        // and a column far outside every 192-block cell never anchors one.
        assert_eq!(crate::worldgen::village_center(seed, cx + 32, cz), None);
        assert_eq!(crate::worldgen::village_center(seed, cx + 600, cz), None);
        for offset_x in [32.5, 600.5] {
            let far = PlayerPosition {
                x: f64::from(cx) + offset_x,
                y: f64::from(base) + 1.0,
                z: f64::from(cz) + 0.5,
            };
            let mut mobs = Mobs::new_with_difficulty(&world, true, 2);
            let mut events = Vec::new();
            mobs.spawn_village_golems(
                window * VILLAGE_GOLEM_ATTEMPT_INTERVAL,
                &world,
                &[far],
                &mut events,
            );
            assert!(events.is_empty(), "no village under x offset {offset_x}");
            assert!(mobs.entities.is_empty());
        }
    }

    #[test]
    fn passing_roll_spawns_exactly_one_golem_at_the_village_road() {
        let seed = 42;
        let world = World::expanded(seed, crate::dimensions::Dimension::Overworld);
        let (cx, base, cz) = golem_village_for(seed);
        let windows = passing_golem_windows(seed, cx, cz, 1);
        let window = windows[0];
        let expected =
            village_golem_position(cx, base, cz, village_golem_roll(seed, cx, cz, window))
                .expect("the candidate stays inside i32 block range");
        // The candidate must sit on the generated village road: outside the
        // well, inside the cleared east-west band, on solid ground.
        let bx = expected.x.floor() as i32;
        let bz = expected.z.floor() as i32;
        assert!((bx - cx).abs() >= 4 && (bx - cx).abs() <= 29);
        assert!((bz - cz).abs() <= 1);
        assert_ne!(world.get(bx, base, bz) >> 4, 0, "solid village road");
        assert_eq!(world.get(bx, base + 1, bz), 0, "feet level is clear");
        let player = PlayerPosition {
            x: f64::from(cx) + 0.5,
            y: f64::from(base) + 1.0,
            z: f64::from(cz) + 0.5,
        };
        let mut mobs = Mobs::new_with_difficulty(&world, true, 2);
        let mut events = Vec::new();
        mobs.spawn_village_golems(
            window * VILLAGE_GOLEM_ATTEMPT_INTERVAL,
            &world,
            &[player],
            &mut events,
        );
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].id, 0x0f,
            "spawned through the 0x0F broadcast path"
        );
        let golems: Vec<_> = mobs
            .entities
            .values()
            .filter(|mob| mob.kind == Kind::IronGolem)
            .collect();
        assert_eq!(golems.len(), 1);
        assert_eq!(golems[0].position, expected);
        assert_eq!(golems[0].health, Kind::IronGolem.health());
    }

    #[test]
    fn broken_village_doors_block_the_golem_roll_until_rebuilt() {
        // 1.7.10 villages are door-defined: a Village is built from its
        // registered doors, so the golem pass requires at least one intact
        // generated house door in the live world (player edits included).
        let seed = 42;
        let mut world = World::expanded(seed, crate::dimensions::Dimension::Overworld);
        let (cx, base, cz) = golem_village_for(seed);
        let windows = passing_golem_windows(seed, cx, cz, 8);
        let player = PlayerPosition {
            x: f64::from(cx) + 0.5,
            y: f64::from(base) + 1.0,
            z: f64::from(cz) + 0.5,
        };
        // The generated village ships intact doors, so the first passing
        // window still spawns through the ordinary insert path.
        let mut mobs = Mobs::new_with_difficulty(&world, true, 2);
        let mut first = Vec::new();
        mobs.spawn_village_golems(
            windows[0] * VILLAGE_GOLEM_ATTEMPT_INTERVAL,
            &world,
            &[player],
            &mut first,
        );
        assert_eq!(first.len(), 1, "intact doors keep the roll alive");
        assert!(mobs
            .entities
            .values()
            .any(|mob| mob.kind == Kind::IronGolem));

        // Break every generated house door half. The footprint is then not
        // a village: further passing windows must roll nothing at all.
        let doors = crate::worldgen::village_house_doors(seed, cx, cz)
            .expect("doors for the village centre column");
        for [dx, dy, dz] in doors {
            world.import_block(dx, dy, dz, 0).unwrap();
            world.import_block(dx, dy + 1, dz, 0).unwrap();
        }
        mobs.entities.retain(|_, mob| mob.kind != Kind::IronGolem);
        let mut broken = Vec::new();
        mobs.spawn_village_golems(
            windows[1] * VILLAGE_GOLEM_ATTEMPT_INTERVAL,
            &world,
            &[player],
            &mut broken,
        );
        assert!(broken.is_empty(), "a doorless footprint gets no golem");
        assert!(mobs.entities.is_empty());

        // One rebuilt complete door pair (lower half plus upper half) is
        // enough to make the footprint a village again.
        let [dx, dy, dz] = doors[0];
        world.import_block(dx, dy, dz, 64 << 4).unwrap();
        world.import_block(dx, dy + 1, dz, (64 << 4) | 8).unwrap();
        let rebuilt = windows[2..].iter().any(|window| {
            let mut events = Vec::new();
            mobs.spawn_village_golems(
                window * VILLAGE_GOLEM_ATTEMPT_INTERVAL,
                &world,
                &[player],
                &mut events,
            );
            !events.is_empty()
        });
        assert!(rebuilt, "one rebuilt door pair restores the village");
        assert!(mobs
            .entities
            .values()
            .any(|mob| mob.kind == Kind::IronGolem));
    }

    #[test]
    fn a_live_golem_inside_the_footprint_blocks_the_next_attempt() {
        let seed = 42;
        let world = World::expanded(seed, crate::dimensions::Dimension::Overworld);
        let (cx, base, cz) = golem_village_for(seed);
        let windows = passing_golem_windows(seed, cx, cz, 2);
        assert_eq!(windows.len(), 2);
        let player = PlayerPosition {
            x: f64::from(cx) + 0.5,
            y: f64::from(base) + 1.0,
            z: f64::from(cz) + 0.5,
        };
        let mut mobs = Mobs::new_with_difficulty(&world, true, 2);
        let mut first = Vec::new();
        mobs.spawn_village_golems(
            windows[0] * VILLAGE_GOLEM_ATTEMPT_INTERVAL,
            &world,
            &[player],
            &mut first,
        );
        assert_eq!(first.len(), 1);
        // The second window also rolls a pass, but the living golem inside
        // the scan radius enforces one golem per village footprint.
        let mut second = Vec::new();
        mobs.spawn_village_golems(
            windows[1] * VILLAGE_GOLEM_ATTEMPT_INTERVAL,
            &world,
            &[player],
            &mut second,
        );
        assert!(second.is_empty());
        assert_eq!(
            mobs.entities
                .values()
                .filter(|mob| mob.kind == Kind::IronGolem)
                .count(),
            1
        );
    }

    #[test]
    fn village_golem_attempts_respect_cadence_difficulty_switches_and_caps() {
        let seed = 42;
        let world = World::expanded(seed, crate::dimensions::Dimension::Overworld);
        let (cx, base, cz) = golem_village_for(seed);
        let window = passing_golem_windows(seed, cx, cz, 1)[0];
        let now = window * VILLAGE_GOLEM_ATTEMPT_INTERVAL;
        let player = PlayerPosition {
            x: f64::from(cx) + 0.5,
            y: f64::from(base) + 1.0,
            z: f64::from(cz) + 0.5,
        };
        // Off the 600-tick cadence: no attempt at all.
        let mut mobs = Mobs::new_with_difficulty(&world, true, 2);
        let mut events = Vec::new();
        mobs.spawn_village_golems(now - 1, &world, &[player], &mut events);
        assert!(events.is_empty());
        // Mobs disabled entirely, and the doMobSpawning GameRule, both block.
        for (enabled, natural) in [(false, true), (true, false)] {
            let mut mobs = Mobs::new_with_difficulty(&world, enabled, 2);
            mobs.set_natural_spawning(natural);
            let mut events = Vec::new();
            mobs.spawn_village_golems(now, &world, &[player], &mut events);
            assert!(events.is_empty(), "enabled={enabled} natural={natural}");
        }
        // Non-peaceful difficulties 1..=3 all accept the passing roll.
        for difficulty in 1..=3 {
            let mut mobs = Mobs::new_with_difficulty(&world, true, difficulty);
            let mut events = Vec::new();
            mobs.spawn_village_golems(now, &world, &[player], &mut events);
            assert_eq!(events.len(), 1, "difficulty {difficulty} spawns the golem");
        }
        // The global loaded-Mob cap blocks the attempt.
        let mut capped = Mobs::new_with_difficulty(&world, true, 2);
        while capped.entities.len() < MAX_LOADED_MOBS {
            capped.insert(Kind::Cow, player, false);
        }
        let mut events = Vec::new();
        capped.spawn_village_golems(now, &world, &[player], &mut events);
        assert!(events.is_empty());
        assert!(capped
            .entities
            .values()
            .all(|mob| mob.kind != Kind::IronGolem));
        // Villages are an Overworld structure: the Nether never attempts.
        let nether = World::expanded(seed, crate::dimensions::Dimension::Nether);
        let mut mobs = Mobs::new_with_difficulty(&nether, true, 2);
        let mut events = Vec::new();
        mobs.spawn_village_golems(now, &nether, &[player], &mut events);
        assert!(events.is_empty());
    }

    #[test]
    fn village_golem_spawns_once_through_the_tick_cadence() {
        let seed = 42;
        let world = World::expanded(seed, crate::dimensions::Dimension::Overworld);
        let (cx, base, cz) = golem_village_for(seed);
        let window = passing_golem_windows(seed, cx, cz, 1)[0];
        let now = window * VILLAGE_GOLEM_ATTEMPT_INTERVAL;
        let player = PlayerPosition {
            x: f64::from(cx) + 0.5,
            y: f64::from(base) + 1.0,
            z: f64::from(cz) + 0.5,
        };
        let mut mobs = Mobs::new_with_difficulty(&world, true, 2);
        mobs.last_tick = now - 1;
        mobs.tick(now, &world, &[player]);
        let golems: Vec<_> = mobs
            .entities
            .values()
            .filter(|mob| mob.kind == Kind::IronGolem)
            .map(|mob| mob.position)
            .collect();
        assert_eq!(golems.len(), 1, "the 600-tick boundary spawns via tick");
        assert_eq!(
            golems[0],
            village_golem_position(cx, base, cz, village_golem_roll(seed, cx, cz, window)).unwrap()
        );
        // Ordinary ticks keep the single golem; nothing re-rolls mid-window.
        mobs.tick(now + 1, &world, &[player]);
        assert_eq!(
            mobs.entities
                .values()
                .filter(|mob| mob.kind == Kind::IronGolem)
                .count(),
            1
        );
    }
}

#[cfg(test)]
mod protocol5_facing_regression_tests {
    use super::*;

    #[test]
    fn walking_mob_faces_its_waypoint_when_path_differs_from_target() {
        let mut world = World::new();
        for x in 0..=1 {
            world.import_block(x, 64, 0, 1u16 << 4).unwrap();
        }
        let origin = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        let target = PlayerPosition { z: -5.5, ..origin };
        let mut mobs = Mobs::default();
        mobs.insert(Kind::Zombie, origin, false);
        let id = mobs.next_id - 1;
        mobs.entities.get_mut(&id).unwrap().waypoint = Some(PlayerPosition { x: 1.5, ..origin });

        let events = mobs.tick(1, &world, &[target]);
        let movement = events
            .iter()
            .find(|event| event.id == 0x18 && event.body[..4] == id.to_be_bytes())
            .expect("zombie should walk towards the waypoint");
        assert_eq!(movement.body[16], 192, "walking east should face east");
    }

    #[test]
    fn mob_looks_towards_player_on_both_axes() {
        let origin = PlayerPosition {
            x: 0.5,
            y: 64.0,
            z: 0.5,
        };
        let east = PlayerPosition {
            x: 5.5,
            y: 64.0,
            z: 0.5,
        };
        let north = PlayerPosition {
            x: 0.5,
            y: 66.0,
            z: -5.5,
        };
        let (yaw, pitch) = facing_angles(origin, east);
        assert!((yaw + 90.0).abs() < 0.01);
        assert_eq!(pitch, 0.0);
        let (yaw, pitch) = facing_angles(origin, north);
        assert!((yaw.abs() - 180.0).abs() < 0.01);
        assert!(pitch < 0.0);
        let packets = facing_packets(1234, yaw, pitch);
        assert_eq!(packets[0].id, 0x16);
        assert_eq!(packets[0].body.len(), 6);
        assert_eq!(&packets[0].body[..4], &1234i32.to_be_bytes());
        assert_eq!(packets[1].id, 0x19);
        assert_eq!(packets[1].body.len(), 5);
        assert_eq!(packets[0].body[4], packets[1].body[4]);
    }

    #[test]
    fn baby_zombies_fit_a_one_block_passage_and_adults_do_not() {
        // REG-151 / #787: 1.7.10 gives the baby zombie 0.3x0.9 and the adult
        // 0.6x1.8 (pinned by
        // zombie_projectile_and_knockback_hitboxes_match_1710_spawn_dimensions).
        // A one-block-high passage above the grass floor therefore fits the
        // baby and never squeezes the adult into a solid ceiling; the same
        // two-block corridor admits both.
        let mut world = World::new();
        world.import_block(0, 65, 0, 1 << 4).unwrap(); // one block above the floor
        let at = PlayerPosition {
            x: 0.5,
            y: 64.0,
            z: 0.5,
        };
        let mut mobs = Mobs::default();
        mobs.insert(Kind::Zombie, at, false);
        mobs.insert(Kind::Zombie, at, true);
        let adult = &mobs.entities[&0];
        let baby = &mobs.entities[&1];
        let (baby_half, baby_height) = projectile_hitbox(baby);
        let (adult_half, adult_height) = projectile_hitbox(adult);
        assert!(
            !physics::collides_sized(&world, &at, baby_half, baby_height),
            "baby zombie must fit the one-block passage"
        );
        assert!(
            physics::collides_sized(&world, &at, adult_half, adult_height),
            "adult zombie must not fit the one-block passage"
        );
        // Same column with a two-block corridor: both fit.
        let mut taller = World::new();
        taller.import_block(0, 66, 0, 1 << 4).unwrap();
        assert!(!physics::collides_sized(
            &taller,
            &at,
            baby_half,
            baby_height
        ));
        assert!(!physics::collides_sized(
            &taller,
            &at,
            adult_half,
            adult_height
        ));
    }

    #[test]
    fn spider_climbs_a_three_block_wall_and_reaches_the_roof() {
        // REG-154 / #790: when navigation is blocked by a wall, a spider
        // crawls UP the wall face at 0.2 per tick, never inside a solid
        // cell, and resumes ordinary routing once it clears the top edge.
        let mut world = World::new();
        for y in 64..=66 {
            for z in -1..=1 {
                world.import_block(3, y, z, 1 << 4).unwrap();
            }
        }
        let mut mobs = Mobs::default();
        mobs.insert(
            Kind::Spider,
            PlayerPosition {
                x: 0.5,
                y: 64.0,
                z: 0.5,
            },
            false,
        );
        // Night (matches spider_sunset_catch_up_matches_split_simulation):
        // spiders are aggressive after sunset. The target hides behind the
        // three-block wall. Start one tick before the loop so each tick()
        // advances exactly one simulated tick (no catch-up burst).
        mobs.last_tick = 12_999;
        let player = PlayerPosition {
            x: 6.5,
            y: 64.0,
            z: 0.5,
        };
        let mut previous = PlayerPosition {
            x: 0.5,
            y: 64.0,
            z: 0.5,
        };
        let mut crossed = false;
        for tick in 13_000..15_000u64 {
            mobs.tick(tick, &world, &[player]);
            let spider = mobs.entities.get(&0).copied().expect("spider present");
            assert!(
                !physics::collides(&world, &spider.position),
                "spider inside wall at tick {tick}: {:?}",
                spider.position
            );
            let dx = (spider.position.x - previous.x).abs();
            let dy = (spider.position.y - previous.y).abs();
            let dz = (spider.position.z - previous.z).abs();
            assert!(
                dx <= 0.21 && dy <= 0.21 && dz <= 0.21,
                "spider moved too fast (teleport) at tick {tick}: {previous:?} -> {:?}",
                spider.position
            );
            previous = spider.position;
            if spider.position.x > 3.5 {
                crossed = true;
                break;
            }
        }
        assert!(
            crossed,
            "spider never crossed the wall (last: {previous:?})"
        );
    }

    fn ghast_fireball_store() -> (World, Mobs, i32, i32) {
        let world = World::new();
        let mut mobs = Mobs::default();
        let ghast_at = PlayerPosition {
            x: 10.0,
            y: 65.8,
            z: 0.5,
        };
        mobs.insert(Kind::Ghast, ghast_at, false);
        let ghast = mobs.next_id - 1;
        mobs.fire_special(ghast, ghast_at, 90.0, 0.0, ProjectileKind::GhastFireball)
            .expect("Ghast fireball spawn");
        let fireball = mobs.next_id - 1;
        // Incoming shot travels along -x at the repo Ghast speed.
        mobs.arrows.get_mut(&fireball).unwrap().velocity = [-0.7, 0.0, 0.0];
        (world, mobs, ghast, fireball)
    }

    /// 1.7.10 EntityFireball.attackEntityFrom: a melee swing within the
    /// six-block server reach reverses the fireball along the attacker's
    /// look vector, resets its flight window and keeps the Ghast as the
    /// damage attribution. Out of reach or non-finite aim never lands.
    #[test]
    fn a_melee_swing_reflects_a_ghast_fireball_along_the_attacker_look() {
        let (_world, mut mobs, ghast, fireball) = ghast_fireball_store();
        let player = PlayerPosition {
            x: 2.0,
            y: 64.0,
            z: 0.5,
        };
        assert!(
            !mobs.reflect_fireball(fireball, -90.0, 0.0, &player),
            "a fireball eight blocks away is out of melee reach"
        );
        mobs.arrows.get_mut(&fireball).unwrap().position.x = 4.0;
        // yaw -90, pitch 0 is the +x look: straight back at the Ghast.
        assert!(mobs.reflect_fireball(fireball, -90.0, 0.0, &player));
        let shot = mobs.arrows.get(&fireball).unwrap();
        assert!(shot.reflected);
        let unit = shot.velocity;
        assert!(
            (unit[0] - 1.0).abs() < 1e-9 && unit[1].abs() < 1e-9 && unit[2].abs() < 1e-9,
            "deflected shot must fly the exact look vector: {unit:?}"
        );
        assert_eq!(shot.age, 0, "the return trip gets a fresh window");
        assert_eq!(shot.shooter, Some(ghast), "attribution stays");
        mobs.arrows.get_mut(&fireball).unwrap().reflected = false;
        mobs.arrows.get_mut(&fireball).unwrap().velocity = [-0.7, 0.0, 0.0];
        assert!(mobs.reflect_fireball(fireball, -90.0, -30.0, &player));
        assert!(
            mobs.arrows.get(&fireball).unwrap().velocity[1] > 0.4,
            "looking up must lift the deflected shot"
        );
    }

    /// Only the large Ghast fireball deflects: Blaze fireballs and plain
    /// arrows hard-code the vanilla rejection, unknown ids and non-finite
    /// aim are inert.
    #[test]
    fn blaze_fireballs_plain_arrows_and_stale_ids_never_deflect() {
        let (_world, mut mobs, ghast, fireball) = ghast_fireball_store();
        let player = PlayerPosition {
            x: 8.5,
            y: 64.0,
            z: 0.5,
        };
        mobs.arrows.get_mut(&fireball).unwrap().position.x = 9.0;
        mobs.fire_special(
            ghast,
            PlayerPosition {
                x: 9.0,
                y: 65.8,
                z: 2.5,
            },
            90.0,
            0.0,
            ProjectileKind::BlazeFireball,
        )
        .expect("Blaze fireball spawn");
        let blaze = mobs.next_id - 1;
        assert!(!mobs.reflect_fireball(blaze, -90.0, 0.0, &player));
        mobs.fire_arrow(
            None,
            PlayerPosition {
                x: 9.0,
                y: 65.8,
                z: 4.5,
            },
            90.0,
            0.0,
            1.5,
            3,
        )
        .expect("plain arrow spawn");
        let arrow = mobs.next_id - 1;
        assert!(!mobs.reflect_fireball(arrow, -90.0, 0.0, &player));
        assert!(!mobs.reflect_fireball(999_999, -90.0, 0.0, &player));
        assert!(!mobs.reflect_fireball(fireball, f32::NAN, 0.0, &player));
        assert!(!mobs.arrows.get(&fireball).unwrap().reflected);
    }

    /// An incoming fireball passes straight through its own Ghast, but a
    /// deflected one ignores the shooter exclusion, damages the Ghast and
    /// queues the impact explosion the session later applies to everyone
    /// nearby.
    #[test]
    fn a_reflected_fireball_strikes_the_ghast_that_fired_it() {
        let (world, mut mobs, ghast, fireball) = ghast_fireball_store();
        let player = PlayerPosition {
            x: 0.5,
            y: 64.0,
            z: 0.5,
        };
        mobs.arrows.get_mut(&fireball).unwrap().position = PlayerPosition {
            x: 3.0,
            y: 67.1,
            z: 0.5,
        };
        // Control: the same shot flying +x while still owned by the Ghast
        // sails through the exclusion.
        mobs.arrows.get_mut(&fireball).unwrap().velocity = [0.7, 0.0, 0.0];
        for tick in 1..=4 {
            let mut events = Vec::new();
            mobs.tick_arrows(&world, &[player], tick, &mut events);
        }
        assert_eq!(mobs.entities.get(&ghast).unwrap().health, 10);
        mobs.arrows.get_mut(&fireball).unwrap().velocity = [-0.7, 0.0, 0.0];
        mobs.arrows.get_mut(&fireball).unwrap().position.x = 2.5;
        assert!(mobs.reflect_fireball(fireball, -90.0, 0.0, &player));
        for tick in 5..=12 {
            let mut events = Vec::new();
            mobs.tick_arrows(&world, &[player], tick, &mut events);
        }
        let explosions = mobs.take_explosions();
        assert_eq!(explosions.len(), 1, "the mob hit must explode once");
        assert!(matches!(
            explosions[0].origin,
            DamageOrigin::Explosion {
                kind: "Ghast Fireball",
                source_id: Some(id)
            } if id == ghast
        ));
        assert!(
            mobs.entities
                .get(&ghast)
                .is_none_or(|ghast| ghast.health < 10),
            "the deflected shot must damage its own Ghast"
        );
        assert!(mobs.arrows.is_empty(), "the fireball is consumed");
    }

    /// EntityArrow.onUpdate routes an arrow hit into the fireball's
    /// attackEntityFrom: the arrow dies with a normal impact and the
    /// fireball adopts the arrow's flight direction. Dispenser arrows
    /// carry no living shooter, so vanilla rejects those.
    #[test]
    fn a_player_shot_arrow_bats_a_fireball_and_dies_itself() {
        let (world, mut mobs, _ghast, fireball) = ghast_fireball_store();
        // A high lane (y 67) clears the flat floor as arrows fall, and
        // z = 8.0 keeps both shots far outside the Ghast's own hitbox.
        mobs.arrows.get_mut(&fireball).unwrap().position = PlayerPosition {
            x: 6.0,
            y: 67.1,
            z: 8.0,
        };
        // Dispenser arrow (no shooter): passes, no deflection.
        mobs.fire_arrow(
            None,
            PlayerPosition {
                x: 0.5,
                y: 65.8,
                z: 8.0,
            },
            -90.0,
            0.0,
            2.0,
            3,
        )
        .expect("dispenser arrow");
        let dispenser = mobs.next_id - 1;
        for tick in 1..=8 {
            let mut events = Vec::new();
            mobs.tick_arrows(&world, &[], tick, &mut events);
        }
        assert!(!mobs.arrows.get(&fireball).unwrap().reflected);
        assert!(mobs.arrows.contains_key(&dispenser));
        // Player-shot arrow (shooter set, no mob shooter_kind).
        mobs.arrows.get_mut(&fireball).unwrap().position.x = 6.0;
        mobs.arrows.get_mut(&fireball).unwrap().velocity = [-0.7, 0.0, 0.0];
        mobs.fire_arrow(
            Some(9_000),
            PlayerPosition {
                x: 0.5,
                y: 65.8,
                z: 8.0,
            },
            -90.0,
            0.0,
            2.0,
            3,
        )
        .expect("player arrow");
        let shot = mobs.next_id - 1;
        for tick in 9..=16 {
            let mut events = Vec::new();
            mobs.tick_arrows(&world, &[], tick, &mut events);
        }
        assert!(
            !mobs.arrows.contains_key(&shot),
            "the batting arrow is consumed by the impact"
        );
        let deflected = mobs.arrows.get(&fireball).expect("fireball lives on");
        assert!(deflected.reflected);
        assert!(deflected.velocity[0] > 0.9, "flown back along +x");
    }

    /// docs/69: `adopt_imported` defense in depth. Rows arrive already
    /// validated by the snapshot decoder, but the publish step re-runs the
    /// contract and the shared-ID-space collision rules — a broken row (a
    /// `ImportedMob` can only be built inside this module, which is exactly
    /// why) and an id that a live entity already holds must both refuse the
    /// whole publish, and `next_id` must end above every adopted id.
    #[test]
    fn adopt_imported_preserves_ids_and_refuses_collisions() {
        let world = World::new();
        let path = std::env::temp_dir().join(format!(
            "ir1710-adopt-{}-{:?}.mobs.json",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_file(&path);
        let mut source = Mobs::load_or_new(&world, true, 2, &path).unwrap();
        let at = PlayerPosition {
            x: 0.5,
            y: 90.0,
            z: 0.5,
        };
        source
            .summon_command(&world, "Cow", at, &SummonOptions::default())
            .unwrap();
        let rows: Vec<ImportedMob> = source
            .export_entity_rows()
            .unwrap()
            .iter()
            .map(|row| {
                let encoded = crate::snapshot_entities::encode_mob(row).unwrap();
                let chunk = (
                    (row.position.x.floor() as i32).div_euclid(16),
                    (row.position.z.floor() as i32).div_euclid(16),
                );
                decode_snapshot_mob(chunk, &encoded).unwrap()
            })
            .collect();
        let mut target =
            Mobs::load_or_new(&world, true, 2, &path.with_extension("target")).unwrap();
        assert_eq!(target.adopt_imported(&rows).unwrap(), 1);
        assert!(target.entities.contains_key(&500_000));
        assert_eq!(target.next_id, 500_001, "next must clear the adopted id");
        // A second adoption of the same ids collides with the live row.
        let err = target.adopt_imported(&rows).unwrap_err();
        assert!(err.to_string().contains("collides"), "{err}");
        // Defense in depth: a hand-broken row (dead health) is refused even
        // though the type system alone cannot express it from outside.
        let mut broken = *target.entities.get(&500_000).unwrap();
        broken.health = 0;
        let err = target.adopt_imported(&[ImportedMob(broken)]).unwrap_err();
        assert!(err.to_string().contains("store contract"), "{err}");
        // An id held by an Arrow (shared Protocol 5 ID space) also refuses,
        // and only the collision rule catches it: the id is inside the mob
        // ID space and the row is otherwise a valid live Mob.
        let arrow_id = 500_500;
        let mut arrow_owner = *target.entities.get(&500_000).unwrap();
        arrow_owner.id = arrow_id;
        target.arrows.insert(
            arrow_id,
            Arrow {
                id: arrow_id,
                position: at,
                velocity: [0.0; 3],
                shooter: None,
                shooter_kind: None,
                hostile: false,
                kind: ProjectileKind::Arrow,
                age: 0,
                damage: 1,
                reflected: false,
            },
        );
        let err = target
            .adopt_imported(&[ImportedMob(arrow_owner)])
            .unwrap_err();
        assert!(err.to_string().contains("collides"), "{err}");
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("target"));
    }

    #[test]
    fn new_species_wire_identity_defaults_and_hitboxes() {
        // EntityList addMapping IDs and applyEntityAttributes maxima, plus
        // the Entity#setSize hulls, all verified from 1.7.10 sources
        // (docs/70). The wither skeleton shares the Skeleton protocol id.
        let expected = [
            (Kind::Squid, 94u8, 10i16, (0.475, 0.95)),
            (Kind::Silverfish, 60, 8, (0.15, 0.7)),
            (Kind::Mooshroom, 96, 10, (0.55, 1.4)),
            (Kind::SnowMan, 97, 4, (0.2, 1.8)),
            (Kind::Bat, 65, 6, (0.25, 0.9)),
            (Kind::WitherSkeleton, 51, 20, (0.36, 2.34)),
        ];
        for (kind, protocol, health, hull) in expected {
            assert_eq!(kind.protocol(), protocol, "{kind:?}");
            assert_eq!(kind.health(), health, "{kind:?}");
            let mut mobs = Mobs::default();
            mobs.insert(kind, PlayerPosition::default(), false);
            let mob = mobs.entities.values().next().unwrap();
            assert_eq!(projectile_hitbox(mob), hull, "{kind:?}");
        }
    }

    #[test]
    fn new_species_spawn_watchers_match_1710() {
        // Only the wither skeleton carries a species watcher at spawn
        // (EntitySkeleton byte 13 = 1). The other five have no non-default
        // DataWatcher entries in 1.7.10, so their packets must stay free of
        // creeper/skeleton/zombie-villager flags.
        let mut mobs = Mobs::default();
        for kind in [
            Kind::Squid,
            Kind::Silverfish,
            Kind::Mooshroom,
            Kind::SnowMan,
            Kind::Bat,
        ] {
            mobs.insert(kind, PlayerPosition::default(), false);
        }
        for mob in mobs.entities.values() {
            let body = mob.spawn().body;
            assert!(
                !body
                    .windows(2)
                    .any(|pair| pair == [13, 1] || pair == [17, 1]),
                "{:?} must spawn without type/charged watchers",
                mob.kind
            );
        }
        let mut mobs = Mobs::default();
        mobs.insert(Kind::WitherSkeleton, PlayerPosition::default(), false);
        let body = mobs.entities.values().next().unwrap().spawn().body;
        assert!(
            body.windows(2).any(|pair| pair == [13, 1]),
            "wither skeletons must send skeleton type byte 13 = 1"
        );
    }

    #[test]
    fn summon_resolves_verified_species_names_and_skeleton_type() {
        let world = World::new();
        let at = PlayerPosition {
            x: 0.5,
            y: 64.0,
            z: 0.5,
        };
        for (name, kind) in [
            ("Squid", Kind::Squid),
            ("Silverfish", Kind::Silverfish),
            ("MushroomCow", Kind::Mooshroom),
            ("SnowMan", Kind::SnowMan),
            ("Bat", Kind::Bat),
        ] {
            let mut mobs = Mobs::default();
            mobs.summon_command(&world, name, at, &SummonOptions::default())
                .expect(name);
            assert_eq!(mobs.entities.values().next().unwrap().kind, kind, "{name}");
        }
        // 1.7.10 registers the mooshroom only as MushroomCow, and the wither
        // skeleton has no name of its own at all.
        let mut mobs = Mobs::default();
        for name in ["Mooshroom", "WitherSkeleton"] {
            assert!(
                mobs.summon_command(&world, name, at, &SummonOptions::default())
                    .is_err(),
                "{name} is not a 1.7.10 EntityList name"
            );
        }
        // EntitySkeleton#readEntityFromNBT reads the SkeletonType byte.
        let mut mobs = Mobs::default();
        mobs.summon_command(
            &world,
            "Skeleton",
            at,
            &SummonOptions {
                skeleton_type: Some(1),
                ..SummonOptions::default()
            },
        )
        .unwrap();
        assert_eq!(
            mobs.entities.values().next().unwrap().kind,
            Kind::WitherSkeleton
        );
        let mut mobs = Mobs::default();
        mobs.summon_command(
            &world,
            "Skeleton",
            at,
            &SummonOptions {
                skeleton_type: Some(0),
                ..SummonOptions::default()
            },
        )
        .unwrap();
        assert_eq!(mobs.entities.values().next().unwrap().kind, Kind::Skeleton);
        // Every other entity ignores the tag exactly like vanilla NBT.
        let mut mobs = Mobs::default();
        mobs.summon_command(
            &world,
            "MushroomCow",
            at,
            &SummonOptions {
                skeleton_type: Some(1),
                ..SummonOptions::default()
            },
        )
        .unwrap();
        assert_eq!(mobs.entities.values().next().unwrap().kind, Kind::Mooshroom);
    }

    #[test]
    fn wither_skeleton_melee_applies_wither_for_200_ticks() {
        // EntitySkeleton#attackEntityAsMob type 1: unconditional
        // PotionEffect(Potion.wither.id, 200) on the struck target.
        let at = PlayerPosition::default();
        for difficulty in [1u8, 2, 3] {
            let mut mobs = Mobs {
                difficulty: Some(difficulty),
                ..Mobs::default()
            };
            mobs.insert(Kind::WitherSkeleton, at, false);
            assert!(mobs.hurt_player_with_health(17, at, 40, 20.0) > 0);
            let events = mobs.take_player_effects(17, at, 41);
            assert_eq!(events.len(), 1, "difficulty {difficulty}");
            assert_eq!(events[0].id, 0x1d);
            assert_eq!(&events[0].body[..4], &17i32.to_be_bytes());
            assert_eq!(events[0].body[4], 20, "Potion.wither id");
            assert_eq!(events[0].body[5], 0, "amplifier 0");
            assert_eq!(&events[0].body[6..8], &200i16.to_be_bytes());
        }
    }

    #[test]
    fn wither_skeleton_never_burns_in_daylight() {
        // setSkeletonType sets isImmuneToFire; sunlight burning is the
        // observable consequence, so the wither variant must keep full HP
        // while an ordinary zombie burns.
        let world = World::new();
        let pos = PlayerPosition {
            x: 0.5,
            y: 65.0,
            z: 0.5,
        };
        let mut mobs = Mobs::default();
        mobs.insert(Kind::WitherSkeleton, pos, false);
        mobs.insert(Kind::Skeleton, pos, false);
        let wither_id = mobs.next_id - 2;
        mobs.last_tick = 199;
        mobs.tick_at_daytime(200, 6000, &world, &[]);
        assert_eq!(mobs.entities[&wither_id].health, 20, "immune to sunburn");
        assert_eq!(
            mobs.entities
                .values()
                .filter(|m| m.kind == Kind::Skeleton)
                .map(|m| m.health)
                .max(),
            Some(19),
            "control skeleton burns"
        );
    }

    #[test]
    fn new_species_population_peaceful_and_hostile_rules() {
        // EntityCreature squid/mooshroom count toward the animal budget,
        // EntitySilverfish and the wither skeleton toward the monster cap;
        // ambient bats count toward neither. The snow golem is a golem:
        // never capped, never cleared by Peaceful, never player-hostile.
        assert!(Kind::Squid.counts_toward_natural_cap(true));
        assert!(Kind::Mooshroom.counts_toward_natural_cap(true));
        assert!(!Kind::Squid.counts_toward_natural_cap(false));
        assert!(Kind::Silverfish.counts_toward_natural_cap(false));
        assert!(Kind::WitherSkeleton.counts_toward_natural_cap(false));
        assert!(!Kind::Bat.counts_toward_natural_cap(true));
        assert!(!Kind::Bat.counts_toward_natural_cap(false));
        assert!(!Kind::SnowMan.counts_toward_natural_cap(false));
        assert!(Kind::SnowMan.peaceful_safe());
        assert!(!Kind::SnowMan.hostile_to_players());
        assert!(!Kind::Silverfish.peaceful_safe());
        assert!(Kind::Silverfish.hostile_to_players());
        assert!(Kind::WitherSkeleton.hostile_to_players());
        assert!(Kind::Squid.passive() && Kind::Bat.passive());
        // Peaceful clearing keeps constructed guardians and animals only.
        let mut mobs = Mobs {
            difficulty: Some(0),
            ..Mobs::default()
        };
        mobs.insert(Kind::SnowMan, PlayerPosition::default(), false);
        mobs.insert(Kind::Silverfish, PlayerPosition::default(), false);
        mobs.insert(Kind::Squid, PlayerPosition::default(), false);
        mobs.insert(Kind::Bat, PlayerPosition::default(), false);
        let kept: Vec<_> = mobs
            .entities
            .values()
            .filter(|mob| mob.kind.peaceful_safe())
            .map(|mob| mob.kind)
            .collect();
        assert!(kept.contains(&Kind::SnowMan));
        assert!(kept.contains(&Kind::Squid));
        assert!(kept.contains(&Kind::Bat));
        assert!(!kept.contains(&Kind::Silverfish));
    }

    #[test]
    fn new_species_death_loot_follows_drop_few_items() {
        // Deterministic per-id rolls; the ranges mirror the verified 1.7.10
        // dropFewItems loops (docs/70).
        let mut counts = vec![];
        for id in 1..40 {
            let mut mobs = Mobs::default();
            mobs.insert(Kind::Squid, PlayerPosition::default(), false);
            let mob = mobs.entities.values_mut().next().unwrap();
            mob.id = id;
            mob.hit_tick = (id as u64) * 7;
            let drop = mob.death_drop().expect("squid always drops ink");
            assert_eq!(drop.0.id, 351);
            assert_eq!(drop.0.damage, 0, "ink sac is dye metadata 0");
            counts.push(drop.0.count);
        }
        assert!(counts.iter().all(|count| (1..=3).contains(count)));
        assert!(counts.len() > 1);

        let mut snowballs = vec![];
        let mut zero = false;
        for id in 1..60 {
            let mut mobs = Mobs::default();
            mobs.insert(Kind::SnowMan, PlayerPosition::default(), false);
            let mob = mobs.entities.values_mut().next().unwrap();
            mob.id = id;
            mob.hit_tick = (id as u64) * 11;
            match mob.death_drop() {
                Some(drop) => {
                    assert_eq!(drop.0.id, 332);
                    snowballs.push(drop.0.count);
                }
                None => zero = true,
            }
        }
        assert!(snowballs.iter().all(|count| (1..=15).contains(count)));
        assert!(zero, "rand(16) must produce empty drops for some kills");

        for kind in [Kind::Silverfish, Kind::Bat] {
            let mut mobs = Mobs::default();
            mobs.insert(kind, PlayerPosition::default(), false);
            let mob = mobs.entities.values().next().unwrap();
            assert!(mob.death_drop().is_none(), "{kind:?} drops nothing");
            assert!(mob.extra_death_drops().is_empty());
        }

        // Mooshroom loot is exactly the cow's: beef 1-3 plus leather 0-2.
        let mut mobs = Mobs::default();
        mobs.insert(Kind::Mooshroom, PlayerPosition::default(), false);
        let mob = mobs.entities.values_mut().next().unwrap();
        mob.id = 5;
        mob.hit_tick = 40;
        let beef = mob.death_drop().expect("adult mooshroom beef");
        assert_eq!(beef.0.id, 363);
        assert!((1..=3).contains(&beef.0.count));
        let extras = mob.extra_death_drops();
        assert_eq!(extras.len(), 1);
        assert_eq!(extras[0].0.id, 334);
        assert!(extras[0].0.count <= 2);

        // Wither skeleton: bones 0-2 primary, coal on one in three.
        let mut coal = 0;
        for id in 1..60 {
            let mut mobs = Mobs::default();
            mobs.insert(Kind::WitherSkeleton, PlayerPosition::default(), false);
            let mob = mobs.entities.values_mut().next().unwrap();
            mob.id = id;
            mob.hit_tick = (id as u64) * 13;
            if let Some(drop) = mob.death_drop() {
                assert_eq!(drop.0.id, 352);
                assert!(drop.0.count <= 2);
            }
            let extras = mob.extra_death_drops();
            assert!(extras.len() <= 1);
            if let Some(extra) = extras.first() {
                assert_eq!((extra.0.id, extra.0.count), (263, 1), "coal");
                coal += 1;
            }
        }
        assert!(coal > 0 && coal < 60, "coal must be an uncommon roll");
    }

    #[test]
    fn mooshroom_interactions_follow_entitymooshroom_interact() {
        let at = PlayerPosition::default();
        let mut mobs = Mobs::default();
        mobs.insert(Kind::Mooshroom, at, false);
        let id = mobs.next_id - 1;
        // Bowl gives stew; a bucket milks through EntityCow#interact.
        let bowl = Some(Stack {
            id: 281,
            count: 1,
            damage: 0,
            nbt: None,
        });
        let bucket = Some(Stack {
            id: 325,
            count: 1,
            damage: 0,
            nbt: None,
        });
        assert!(mobs.can_mushroom_stew(id, at, bowl));
        assert!(!mobs.can_mushroom_stew(id, at, bucket));
        assert!(mobs.can_milk(id, at, bucket));
        assert!(!mobs.can_milk(id, at, bowl));
        // Shearing swaps in a cow with the SAME current health and pops
        // five red mushrooms; the mooshroom is gone.
        mobs.entities.get_mut(&id).unwrap().health = 4;
        let shears = Some(Stack {
            id: 359,
            count: 1,
            damage: 0,
            nbt: None,
        });
        let (events, drops) = mobs.shear_mooshroom(id, at, shears).expect("sheared");
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].id, 0x13);
        assert_eq!(events[1].id, 0x0f);
        assert_eq!(drops.len(), 5);
        assert!(drops
            .iter()
            .all(|stack| (stack.id, stack.count, stack.damage) == (40, 1, 0)));
        assert!(!mobs.entities.contains_key(&id));
        let cow = mobs.entities.values().next().expect("replacement cow");
        assert_eq!(cow.kind, Kind::Cow);
        assert_eq!(cow.health, 4, "vanilla copies the live health");
        assert_eq!(cow.position, at);
        // A plain cow or a baby mooshroom cannot be shear-converted.
        assert!(mobs.shear_mooshroom(cow.id, at, shears).is_none());
        mobs.insert(Kind::Mooshroom, at, true);
        let baby = mobs.next_id - 1;
        assert!(mobs.shear_mooshroom(baby, at, shears).is_none());
        assert!(!mobs.can_mushroom_stew(baby, at, bowl));
        assert!(!mobs.can_milk(baby, at, bucket));
    }

    #[test]
    fn mooshroom_breeds_with_wheat_like_cows() {
        assert!(Kind::Mooshroom.breeding_food(296));
        assert!(!Kind::Mooshroom.breeding_food(331));
    }

    /// docs/71: every class label this server writes into an Anvil `Entities`
    /// compound must be a name the real Java 1.7.10 game registers. The list
    /// below was read out of the shipped server jar's `EntityList` constant
    /// pool (`sg.class`, the map the game compares NBT `id` tags against) —
    /// not out of modern data sets, whose comment names invented forms like
    /// `ZombiePigman` that 1.7.10 never registers (it registers `PigZombie`).
    /// A label the game never registered could never round-trip through a
    /// vanilla tool, so the whole table is pinned here against the jar set.
    #[test]
    fn nbt_id_names_match_the_real_1_7_10_entity_list() {
        const ENTITY_LIST: &[&str] = &[
            "Item",
            "Painting",
            "Arrow",
            "Snowball",
            "Fireball",
            "SmallFireball",
            "ThrownEnderpearl",
            "ThrownExpBottle",
            "WitherSkull",
            "ThrownPotion",
            "PrimedTnt",
            "XPOrb",
            "Boat",
            "Minecart",
            "MinecartChest",
            "MinecartFurnace",
            "MinecartTNT",
            "MinecartHopper",
            "MinecartSpawner",
            "MinecartCommandBlock",
            "MinecartRideable",
            "ItemFrame",
            "LeashKnot",
            "EnderCrystal",
            "EnderDragon",
            "FireworksRocketEntity",
            "Bat",
            "Blaze",
            "CaveSpider",
            "Chicken",
            "Cow",
            "Creeper",
            "Enderman",
            "Ghast",
            "Giant",
            "LavaSlime",
            "Ozelot",
            "Pig",
            "PigZombie",
            "Sheep",
            "Silverfish",
            "Skeleton",
            "Slime",
            "SnowMan",
            "Spider",
            "Squid",
            "Villager",
            "VillagerGolem",
            "Witch",
            "WitherBoss",
            "Wolf",
            "Zombie",
            "EntityHorse",
            "MushroomCow",
            "Monster",
            "Mob",
        ];
        let species = [
            Kind::Zombie,
            Kind::Cow,
            Kind::Pig,
            Kind::Horse,
            Kind::Sheep,
            Kind::Chicken,
            Kind::Skeleton,
            Kind::Creeper,
            Kind::Spider,
            Kind::CaveSpider,
            Kind::Enderman,
            Kind::Slime,
            Kind::Witch,
            Kind::Ghast,
            Kind::Blaze,
            Kind::ZombiePigman,
            Kind::MagmaCube,
            Kind::Villager,
            Kind::IronGolem,
            Kind::EnderDragon,
            Kind::Wither,
            Kind::Wolf,
            Kind::Ocelot,
            // Species batch 2 (docs/70): all six must project jar names too.
            Kind::Squid,
            Kind::Silverfish,
            Kind::Mooshroom,
            Kind::SnowMan,
            Kind::Bat,
            Kind::WitherSkeleton,
        ];
        for kind in species {
            assert!(
                ENTITY_LIST.contains(&kind.nbt_id()),
                "{kind:?} projects {} which the 1.7.10 EntityList never registers",
                kind.nbt_id()
            );
        }
        // The trap species, pinned pair by pair against the jar.
        assert_eq!(Kind::ZombiePigman.nbt_id(), "PigZombie");
        assert_eq!(Kind::Horse.nbt_id(), "EntityHorse");
        assert_eq!(Kind::MagmaCube.nbt_id(), "LavaSlime");
        assert_eq!(Kind::IronGolem.nbt_id(), "VillagerGolem");
        assert_eq!(Kind::Wither.nbt_id(), "WitherBoss");
        assert_eq!(Kind::EnderDragon.nbt_id(), "EnderDragon");
        assert_eq!(Kind::Ocelot.nbt_id(), "Ozelot");
        // docs/70 batch 2 traps, re-pinned against the jar set here: the
        // mooshroom registers as `MushroomCow`, and the wither skeleton has
        // no EntityList name of its own — it is a `Skeleton` whose variant
        // rides the DataWatcher byte, so its envelope label is `Skeleton`.
        assert_eq!(Kind::Mooshroom.nbt_id(), "MushroomCow");
        assert_eq!(Kind::SnowMan.nbt_id(), "SnowMan");
        assert_eq!(Kind::Squid.nbt_id(), "Squid");
        assert_eq!(Kind::Silverfish.nbt_id(), "Silverfish");
        assert_eq!(Kind::Bat.nbt_id(), "Bat");
        assert_eq!(Kind::WitherSkeleton.nbt_id(), "Skeleton");
        // C4x-4 projectiles (docs/71): the ghast's fireball registers as
        // plain `Fireball`, the blaze's as `SmallFireball`, witch potions
        // as `ThrownPotion` — never the modern `SplashPotion`.
        assert_eq!(ProjectileKind::Arrow.nbt_id(), "Arrow");
        assert_eq!(ProjectileKind::WitchPotion.nbt_id(), "ThrownPotion");
        assert_eq!(ProjectileKind::GhastFireball.nbt_id(), "Fireball");
        assert_eq!(ProjectileKind::BlazeFireball.nbt_id(), "SmallFireball");
        assert_eq!(ProjectileKind::WitherSkull.nbt_id(), "WitherSkull");
        assert_eq!(XPORB_NBT_ID, "XPOrb");
    }

    /// docs/71 correction: the superseded `ZombiePigman` label (a
    /// minecraft-data comment name) must refuse an import even when the
    /// whole projection otherwise agrees — the jar registers `PigZombie`,
    /// so that is what export writes and what decode cross-checks.
    #[test]
    fn pig_zombie_projects_the_label_the_jar_registers() {
        let world = World::new();
        let path = std::env::temp_dir().join(format!(
            "ir1710-pigzombie-{}-{:?}.mobs.json",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_file(&path);
        let mut mobs = Mobs::load_or_new(&world, true, 2, &path).unwrap();
        mobs.summon_command(
            &world,
            "PigZombie",
            PlayerPosition {
                x: 0.5,
                y: 90.0,
                z: 0.5,
            },
            &SummonOptions::default(),
        )
        .unwrap();
        let row = mobs.export_entity_rows().unwrap().pop().unwrap();
        assert_eq!(row.class, "PigZombie");
        let encoded = crate::snapshot_entities::encode_mob(&row).unwrap();
        decode_snapshot_mob((0, 0), &encoded).unwrap();
        let fastnbt::Value::Compound(fields) = &encoded else {
            panic!("encoder must produce a compound")
        };
        let mut forged = fields.clone();
        forged.insert(
            "id".to_string(),
            fastnbt::Value::String("ZombiePigman".to_string()),
        );
        let err = decode_snapshot_mob((0, 0), &fastnbt::Value::Compound(forged)).unwrap_err();
        assert!(err.to_string().contains("class disagrees"), "{err}");
        let _ = std::fs::remove_file(&path);
    }

    /// docs/71: every arrow category round-trips byte-identically through
    /// `encode_arrow` / `decode_snapshot_arrow` / `adopt_imported_arrows`,
    /// each ProjectileKind projecting its own jar-registered class label,
    /// and the stored velocity rides the `Motion` projection verbatim.
    #[test]
    fn arrow_envelopes_roundtrip_exactly() {
        let world = World::new();
        let path = std::env::temp_dir().join(format!(
            "ir1710-arrow-rt-{}-{:?}.mobs.json",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_file(&path);
        let mut target = Mobs::load_or_new(&world, true, 2, &path).unwrap();
        let mut originals = Vec::new();
        for (index, kind) in [
            ProjectileKind::Arrow,
            ProjectileKind::WitchPotion,
            ProjectileKind::GhastFireball,
            ProjectileKind::BlazeFireball,
            ProjectileKind::WitherSkull,
        ]
        .into_iter()
        .enumerate()
        {
            let mut arrow = test_arrow(
                500_200 + index as i32,
                3.5 + index as f64,
                90.0,
                4.5,
                [0.4, -0.1, 0.2],
            );
            arrow.kind = kind;
            let row = arrow_export_row_for(&arrow);
            assert_eq!(row.class, kind.nbt_id());
            let encoded = crate::snapshot_entities::encode_arrow(&row).unwrap();
            let decoded = decode_snapshot_arrow((0, 0), &encoded).unwrap();
            target
                .adopt_imported_arrows(std::slice::from_ref(&decoded))
                .unwrap();
            originals.push(row.envelope);
        }
        assert_eq!(target.next_id, 500_205, "next must clear every adopted id");
        let exported = target.export_arrow_rows().unwrap();
        assert_eq!(exported.len(), 5);
        for (before, after) in originals.iter().zip(exported.iter()) {
            assert_eq!(
                before, &after.envelope,
                "the arrow row must come back byte-exact, velocity and kind included"
            );
        }
        let _ = std::fs::remove_file(&path);
    }

    /// docs/71: a tampered Arrow can never restore a different flight than
    /// its vanilla projection shows, and no contract lie survives decode —
    /// class swaps, typed-lie projections, drift, the shared ID space, the
    /// 100-tick age bound, the 8-block velocity bound and envelope version/k
    /// /unknown-field forgeries each refuse with the envelope-only decoder
    /// reached through the shared dispatcher's envelope path.
    #[test]
    fn forged_arrow_projections_and_payloads_fail_closed() {
        let arrow = test_arrow(500_200, 3.5, 90.0, 4.5, [0.4, -0.1, 0.2]);
        let row = arrow_export_row_for(&arrow);
        let encoded = crate::snapshot_entities::encode_arrow(&row).unwrap();
        decode_snapshot_arrow((0, 0), &encoded).unwrap();
        let fastnbt::Value::Compound(fields) = &encoded else {
            panic!("encoder must produce a compound")
        };
        let rebuild = |changes: Vec<(&str, fastnbt::Value)>,
                       envelope: Option<serde_json::Value>|
         -> fastnbt::Value {
            let mut map = fields.clone();
            if let Some(json) = envelope {
                map.insert(
                    "IRW1".to_string(),
                    fastnbt::Value::String(serde_json::to_string(&json).unwrap()),
                );
            }
            for (key, value) in changes {
                map.insert(key.to_string(), value);
            }
            fastnbt::Value::Compound(map)
        };
        let fastnbt::Value::String(text) = fields.get("IRW1").unwrap() else {
            panic!("envelope must be a string")
        };
        let base: serde_json::Value = serde_json::from_str(text).unwrap();

        // Class swap: an Arrow payload behind the XP-orb label refuses.
        let err = decode_snapshot_arrow(
            (0, 0),
            &rebuild(
                vec![("id", fastnbt::Value::String("XPOrb".to_string()))],
                None,
            ),
        )
        .unwrap_err();
        assert!(err.to_string().contains("class disagrees"), "{err}");
        // Projection lies (the envelope still tells the truth).
        let err = decode_snapshot_arrow(
            (0, 0),
            &rebuild(
                vec![(
                    "Pos",
                    fastnbt::Value::List(vec![
                        fastnbt::Value::Double(3.7),
                        fastnbt::Value::Double(90.0),
                        fastnbt::Value::Double(4.5),
                    ]),
                )],
                None,
            ),
        )
        .unwrap_err();
        assert!(err.to_string().contains("Pos disagrees"), "{err}");
        let err = decode_snapshot_arrow(
            (0, 0),
            &rebuild(
                vec![(
                    "Motion",
                    fastnbt::Value::List(vec![
                        fastnbt::Value::Int(1),
                        fastnbt::Value::Double(0.0),
                        fastnbt::Value::Double(0.0),
                    ]),
                )],
                None,
            ),
        )
        .unwrap_err();
        assert!(err.to_string().contains("must be doubles"), "{err}");
        let err = decode_snapshot_arrow(
            (0, 0),
            &rebuild(
                vec![(
                    "Motion",
                    fastnbt::Value::List(vec![
                        fastnbt::Value::Double(0.5),
                        fastnbt::Value::Double(-0.1),
                        fastnbt::Value::Double(0.2),
                    ]),
                )],
                None,
            ),
        )
        .unwrap_err();
        assert!(err.to_string().contains("Motion disagrees"), "{err}");
        let err = decode_snapshot_arrow(
            (0, 0),
            &rebuild(
                vec![(
                    "Rotation",
                    fastnbt::Value::List(vec![
                        fastnbt::Value::Float(1.0),
                        fastnbt::Value::Float(0.0),
                    ]),
                )],
                None,
            ),
        )
        .unwrap_err();
        assert!(err.to_string().contains("Rotation disagrees"), "{err}");
        let err = decode_snapshot_arrow((1, 1), &encoded).unwrap_err();
        assert!(err.to_string().contains("chunk column"), "{err}");
        // Typed-lie payloads with the honest projection still attached.
        let mut stale = base.clone();
        stale["a"]["age"] = serde_json::Value::from(100_i64);
        let err = decode_snapshot_arrow((0, 0), &rebuild(vec![], Some(stale))).unwrap_err();
        assert!(err.to_string().contains("identity invalid"), "{err}");
        let mut fast = base.clone();
        fast["a"]["velocity"] = serde_json::json!([9.0, 0.0, 0.0]);
        let err = decode_snapshot_arrow((0, 0), &rebuild(vec![], Some(fast))).unwrap_err();
        assert!(err.to_string().contains("identity invalid"), "{err}");
        let mut low = base.clone();
        low["a"]["id"] = serde_json::Value::from(499_999_i64);
        let err = decode_snapshot_arrow((0, 0), &rebuild(vec![], Some(low))).unwrap_err();
        assert!(err.to_string().contains("shared id space"), "{err}");
        let mut high = base.clone();
        high["a"]["id"] = serde_json::Value::from(1_000_000_i64);
        let err = decode_snapshot_arrow((0, 0), &rebuild(vec![], Some(high))).unwrap_err();
        assert!(err.to_string().contains("shared id space"), "{err}");
        let mut v2 = base.clone();
        v2["v"] = serde_json::Value::from(2_i64);
        let err = decode_snapshot_arrow((0, 0), &rebuild(vec![], Some(v2))).unwrap_err();
        assert!(
            err.to_string().contains("unknown snapshot entity envelope"),
            "{err}"
        );
        let mut crossed = base.clone();
        crossed["k"] = serde_json::Value::from("orb");
        let err = decode_snapshot_arrow((0, 0), &rebuild(vec![], Some(crossed))).unwrap_err();
        assert!(err.to_string().contains("not an arrow"), "{err}");
        let mut extra = base.clone();
        extra["extra"] = serde_json::Value::from(1_i64);
        let err = decode_snapshot_arrow((0, 0), &rebuild(vec![], Some(extra))).unwrap_err();
        assert!(
            err.to_string().contains("invalid snapshot entity envelope"),
            "{err}"
        );
    }

    /// docs/71: XP orbs round-trip byte-identically (the u64 despawn age
    /// included — it is engine state and rides the envelope only), and the
    /// amount is cross-checked as the 1.7.10 **Short** `Value` the
    /// decompiled `EntityXPOrb` writes: Double-typed or disagreeing Shorts
    /// refuse, zero amounts refuse, and an amount above the Short refuses
    /// the snapshot even though the live store may legally hold it.
    #[test]
    fn orb_envelopes_roundtrip_and_forgeries_fail_closed() {
        let world = World::new();
        let path = std::env::temp_dir().join(format!(
            "ir1710-orb-rt-{}-{:?}.mobs.json",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_file(&path);
        let mut target = Mobs::load_or_new(&world, true, 2, &path).unwrap();
        let original = test_orb_row(500_300, 3.5, 90.0, 4.5, 120, 40);
        let row = orb_export_row_for(&original);
        let encoded = crate::snapshot_entities::encode_orb(&row).unwrap();
        let decoded = decode_snapshot_orb((0, 0), &encoded).unwrap();
        target
            .adopt_imported_orbs(std::slice::from_ref(&decoded))
            .unwrap();
        assert_eq!(target.next_id, 500_301);
        let exported = target.export_orb_rows().unwrap();
        assert_eq!(exported.len(), 1);
        assert_eq!(
            exported[0].envelope, row.envelope,
            "the orb row must come back byte-exact, despawn age included"
        );
        // The adopted tuple really holds the envelope's age (40), not the
        // publish tick: adopt stores rows verbatim.
        assert_eq!(target.orbs.get(&500_300).unwrap().2, 40);
        let fastnbt::Value::Compound(fields) = &encoded else {
            panic!("encoder must produce a compound")
        };
        let rebuild = |changes: Vec<(&str, fastnbt::Value)>,
                       envelope: Option<serde_json::Value>|
         -> fastnbt::Value {
            let mut map = fields.clone();
            if let Some(json) = envelope {
                map.insert(
                    "IRW1".to_string(),
                    fastnbt::Value::String(serde_json::to_string(&json).unwrap()),
                );
            }
            for (key, value) in changes {
                map.insert(key.to_string(), value);
            }
            fastnbt::Value::Compound(map)
        };
        let fastnbt::Value::String(text) = fields.get("IRW1").unwrap() else {
            panic!("envelope must be a string")
        };
        let base: serde_json::Value = serde_json::from_str(text).unwrap();

        // A vanilla `Value` must be the jar's Short; Double-typed lies and
        // disagreeing Shorts both refuse.
        let err = decode_snapshot_orb(
            (0, 0),
            &rebuild(vec![("Value", fastnbt::Value::Double(120.0))], None),
        )
        .unwrap_err();
        assert!(err.to_string().contains("Value disagrees"), "{err}");
        let err = decode_snapshot_orb(
            (0, 0),
            &rebuild(vec![("Value", fastnbt::Value::Short(119))], None),
        )
        .unwrap_err();
        assert!(err.to_string().contains("Value disagrees"), "{err}");
        // Negative Shorts cannot name an amount.
        let err = decode_snapshot_orb(
            (0, 0),
            &rebuild(vec![("Value", fastnbt::Value::Short(-120))], None),
        )
        .unwrap_err();
        assert!(err.to_string().contains("Value disagrees"), "{err}");
        // Zero-value orbs are deleted in life, never stored, never imported.
        let mut empty = base.clone();
        empty["o"]["amount"] = serde_json::Value::from(0_i64);
        let err = decode_snapshot_orb((0, 0), &rebuild(vec![], Some(empty))).unwrap_err();
        assert!(err.to_string().contains("identity invalid"), "{err}");
        // Above the Short the 1.7.10 projection cannot stay faithful.
        let mut huge = base.clone();
        huge["o"]["amount"] = serde_json::Value::from(32_768_i64);
        let err = decode_snapshot_orb((0, 0), &rebuild(vec![], Some(huge))).unwrap_err();
        assert!(
            err.to_string().contains("exceeds the vanilla Short"),
            "{err}"
        );
        // Class swap and motion lies refuse like every other class.
        let err = decode_snapshot_orb(
            (0, 0),
            &rebuild(
                vec![("id", fastnbt::Value::String("Arrow".to_string()))],
                None,
            ),
        )
        .unwrap_err();
        assert!(err.to_string().contains("class disagrees"), "{err}");
        let err = decode_snapshot_orb(
            (0, 0),
            &rebuild(
                vec![(
                    "Motion",
                    fastnbt::Value::List(vec![
                        fastnbt::Value::Double(0.5),
                        fastnbt::Value::Double(0.0),
                        fastnbt::Value::Double(0.0),
                    ]),
                )],
                None,
            ),
        )
        .unwrap_err();
        assert!(err.to_string().contains("Motion disagrees"), "{err}");
        let err = decode_snapshot_orb((1, 1), &encoded).unwrap_err();
        assert!(err.to_string().contains("chunk column"), "{err}");
        let mut crossed = base.clone();
        crossed["k"] = serde_json::Value::from("arrow");
        let err = decode_snapshot_orb((0, 0), &rebuild(vec![], Some(crossed))).unwrap_err();
        assert!(err.to_string().contains("not an experience orb"), "{err}");
        let mut low = base.clone();
        low["o"]["id"] = serde_json::Value::from(499_999_i64);
        let err = decode_snapshot_orb((0, 0), &rebuild(vec![], Some(low))).unwrap_err();
        assert!(err.to_string().contains("shared id space"), "{err}");
        let _ = std::fs::remove_file(&path);
    }

    /// docs/71: publish-time defense in depth for the two new categories —
    /// ids verbatim with `next_id` advanced past them, the shared row
    /// contract re-run, and collisions refused against EVERY category in
    /// the shared Protocol 5 ID space (live Mobs, adopted arrows, adopted
    /// orbs), with each category keeping its own cap.
    #[test]
    fn adopt_imported_arrows_and_orbs_preserve_ids_and_refuse_collisions() {
        let world = World::new();
        let path = std::env::temp_dir().join(format!(
            "ir1710-adopt-ao-{}-{:?}.mobs.json",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_file(&path);
        let mut target = Mobs::load_or_new(&world, true, 2, &path).unwrap();
        target
            .summon_command(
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
        let arrows = [
            imported_arrow(test_arrow(500_100, 3.5, 90.0, 4.5, [0.4, 0.0, 0.0])),
            imported_arrow(test_arrow(500_101, 4.5, 90.0, 4.5, [0.0, 0.0, 0.0])),
        ];
        assert_eq!(target.adopt_imported_arrows(&arrows).unwrap(), 2);
        assert_eq!(target.next_id, 500_102);
        let orbs = [
            imported_orb(test_orb_row(500_200, 5.5, 90.0, 4.5, 5, 3)),
            imported_orb(test_orb_row(500_201, 6.5, 90.0, 4.5, 9, 7)),
        ];
        assert_eq!(target.adopt_imported_orbs(&orbs).unwrap(), 2);
        assert_eq!(target.next_id, 500_202);
        // Re-adopting either category collides with the live rows.
        let err = target.adopt_imported_arrows(&arrows).unwrap_err();
        assert!(err.to_string().contains("collides"), "{err}");
        let err = target.adopt_imported_orbs(&orbs).unwrap_err();
        assert!(err.to_string().contains("collides"), "{err}");
        // Cross-category: an arrow into the live Cow's id and an orb into an
        // adopted arrow's id both refuse — one ID space, three categories.
        let err = target
            .adopt_imported_arrows(&[imported_arrow(test_arrow(
                500_000, 3.5, 90.0, 4.5, [0.0; 3],
            ))])
            .unwrap_err();
        assert!(err.to_string().contains("collides"), "{err}");
        let err = target
            .adopt_imported_orbs(&[imported_orb(test_orb_row(500_100, 3.5, 90.0, 4.5, 5, 0))])
            .unwrap_err();
        assert!(err.to_string().contains("collides"), "{err}");
        // Hand-broken rows (only constructible inside this module) refuse.
        let mut stale = test_arrow(500_400, 3.5, 90.0, 4.5, [0.0; 3]);
        stale.age = 100;
        let err = target
            .adopt_imported_arrows(&[imported_arrow(stale)])
            .unwrap_err();
        assert!(err.to_string().contains("store contract"), "{err}");
        let err = target
            .adopt_imported_orbs(&[imported_orb(test_orb_row(500_401, 3.5, 90.0, 4.5, 0, 0))])
            .unwrap_err();
        assert!(err.to_string().contains("store contract"), "{err}");
        // ID space edges.
        let err = target
            .adopt_imported_arrows(&[imported_arrow(test_arrow(
                499_999, 3.5, 90.0, 4.5, [0.0; 3],
            ))])
            .unwrap_err();
        assert!(err.to_string().contains("store contract"), "{err}");
        let err = target
            .adopt_imported_orbs(&[imported_orb(test_orb_row(1_000_000, 3.5, 90.0, 4.5, 5, 0))])
            .unwrap_err();
        assert!(err.to_string().contains("store contract"), "{err}");
        // Caps: 2 arrows in already; the category tops out at ARROW_CAP.
        let mut many = Vec::new();
        for id in 500_500..500_500 + (ARROW_CAP as i32) {
            many.push(imported_arrow(test_arrow(id, 3.5, 90.0, 4.5, [0.0; 3])));
        }
        let err = target.adopt_imported_arrows(&many).unwrap_err();
        assert!(err.to_string().contains("arrow cap"), "{err}");
        // Like adopt_imported (docs/69), a refused publish leaves this
        // throwaway instance dirty BY DESIGN: the import caller aborts and
        // discards the store before mobs.save, so nothing partial can ever
        // reach a sidecar file.
        let _ = std::fs::remove_file(&path);
    }
}
