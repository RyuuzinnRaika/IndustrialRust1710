//! Minecraft Java 1.7.10 beacon (block 138) functional core.
//!
//! Server-owned beacon state lives in a world sidecar (`<world>.beacons.json`)
//! keyed by block position: the GUI-selected primary/secondary effect ids and
//! one payment slot item. A beacon activates only while its mineral pyramid is
//! complete (level >= 1) *and* the payment slot holds a valid payment; an
//! activation consumes that payment exactly once and applies the stored
//! primary effect to the session player standing within range.
//!
//! Scope boundaries (deliberately documented, not accidental):
//!   * Pyramid level counts only valid mineral blocks (iron 42, gold 41,
//!     diamond 57, emerald 133) in the four standard layers under the beacon
//!     column. The 1.7.10 zero-light-opacity sky rule is enforced by
//!     [`crate::world::World::beacon_level`] on top of this pure counter.
//!   * The secondary effect is stored, validated and echoed exactly like the
//!     primary one, but only the primary effect is applied to players; vanilla
//!     simultaneous secondary application is not simulated by this core.
//!   * Activation runs from each session's own beacon tick; the first session
//!     whose player is in range consumes the payment. There is no separate
//!     beacon scheduler thread.
use crate::inventory::Stack;
use crate::world;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};

pub type Position = (i32, i32, i32);
const VERSION: u8 = 1;
const MAX_BEACONS: usize = 256;
const MAX_BYTES: u64 = 256 * 1024;

/// Highest pyramid level: four complete mineral layers.
pub const MAX_LEVEL: u8 = 4;
/// Activation cadence of the session beacon tick (2 s at 20 TPS).
pub const ACTIVATION_TICKS: u64 = 40;
/// Fixed bounded effect duration re-applied by every activation (6 s).
pub const EFFECT_DURATION_TICKS: u16 = 120;

/// Beacon GUI effect family: speed 1, haste 3, regeneration 5, strength 8.
pub fn is_family(id: i32) -> bool {
    matches!(id, 1 | 3 | 5 | 8)
}

/// One selection value is allowed at a pyramid level: 0 (none), a family
/// effect, or resistance (9) only on a complete four-level pyramid.
pub fn is_selectable(id: i32, level: u8) -> bool {
    id == 0 || is_family(id) || (id == 9 && level == MAX_LEVEL)
}

/// Validates a complete C->S 133 selection pair against the current level.
pub fn selection_allowed(primary: i32, secondary: i32, level: u8) -> bool {
    is_selectable(primary, level) && is_selectable(secondary, level)
}

/// The legacy payment slot accepts exactly one iron ingot (265), gold ingot
/// (266), diamond (264) or emerald (388). Anything else never mutates state.
pub fn payment_accepts(item: Stack) -> bool {
    matches!(item.id, 264 | 265 | 266 | 388)
        && item.count == 1
        && item.damage == 0
        && item.nbt.is_none()
        && item.is_valid()
}

/// Server-owned amplifier table (documented, not vanilla's exact tiers):
///
/// | effect        | id | amplifier                      |
/// |---------------|----|--------------------------------|
/// | Speed         |  1 | `level - 1` (0..=3)            |
/// | Haste         |  3 | `level - 1` (0..=3)            |
/// | Regeneration  |  5 | 0                              |
/// | Strength      |  8 | 0                              |
/// | Resistance    |  9 | 0, only at a level-4 pyramid   |
///
/// Returns `None` when the beacon must emit nothing (level 0, unselected or
/// resistance after a pyramid downgrade below level 4).
pub fn amplifier_for(id: i32, level: u8) -> Option<(u8, u8)> {
    if level == 0 {
        return None;
    }
    match id {
        1 | 3 => Some((id as u8, level.saturating_sub(1))),
        5 | 8 => Some((id as u8, 0)),
        9 if level == MAX_LEVEL => Some((9, 0)),
        _ => None,
    }
}

/// Activation effect for the stored primary selection at the current level.
/// The secondary selection is intentionally never applied (see module docs).
pub fn activation_effect(primary: i32, level: u8) -> Option<(u8, u8)> {
    amplifier_for(primary, level)
}

/// Vanilla 1.7.10 beacon radius: 10 blocks plus 10 per complete layer.
pub fn radius_for(level: u8) -> i32 {
    10 + 10 * i32::from(level)
}

/// Test the player-sized bounding box against the vanilla beacon search box.
/// The beacon block's unit box expands by the level radius on every side;
/// vanilla then sets its upper Y bound to the world height (256).
pub fn in_range(beacon: Position, level: u8, player: (f64, f64, f64)) -> bool {
    let radius = f64::from(radius_for(level));
    let (x, y, z) = (
        f64::from(beacon.0),
        f64::from(beacon.1),
        f64::from(beacon.2),
    );
    let half = crate::physics::HALF_WIDTH;
    player.0 + half > x - radius
        && player.0 - half < x + 1.0 + radius
        && player.1 + crate::physics::HEIGHT > y - radius
        && player.1 < 256.0
        && player.2 + half > z - radius
        && player.2 - half < z + 1.0 + radius
}

/// Bounded documented pyramid rule: the level is the count of *consecutive*
/// complete mineral layers starting at layer 1. Layer `L` is the full
/// `(2L+1)²` square at `y = beacon.y - L`, centered on the beacon column, and
/// every cell must be a valid mineral block (iron 42, gold 41, diamond 57,
/// emerald 133). At most four layers are inspected, so the rule samples at
/// most 9 + 25 + 49 + 81 = 164 cells regardless of world size. This counter
/// never samples the beam column; the 1.7.10 beam-transparency rule is
/// applied by [`crate::world::World::beacon_level`] before calling it.
/// `block_at` receives and returns plain block ids (not shifted states).
pub fn pyramid_level(block_at: impl Fn(i32, i32, i32) -> u16, pos: Position) -> u8 {
    let (x, y, z) = pos;
    let mut level = 0u8;
    for layer in 1..=i32::from(MAX_LEVEL) {
        let Some(layer_y) = y.checked_sub(layer) else {
            break;
        };
        let mut complete = true;
        for dx in -layer..=layer {
            for dz in -layer..=layer {
                let (bx, bz) = (x + dx, z + dz);
                if !world::in_bounds(bx, layer_y, bz)
                    || !matches!(block_at(bx, layer_y, bz), 41 | 42 | 57 | 133)
                {
                    complete = false;
                    break;
                }
            }
            if !complete {
                break;
            }
        }
        if !complete {
            break;
        }
        level += 1;
    }
    level
}

/// The custom payload channel the vanilla 1.7.10 beacon GUI uses to send
/// its selection: C->S 0x17 "MC|Beacon" with exactly Int primary and Int
/// secondary, sent when the player confirms and the GUI closes. Replaces
/// the legacy CPP 0x85 request.
pub const SELECTION_CHANNEL: &str = "MC|Beacon";

/// S->C 0x35 Update Tile Entity for the beacon (vanilla action 3; the 1.7.10
/// client only applies the NBT for action 3 on a beacon tile): the block
/// position, action byte 3, then Short gzipped NBT with the full tile tag —
/// id, x, y, z, and Primary, Secondary and Levels as Ints, exactly what
/// TileEntityBeacon.readFromNBT consumes. GuiBeacon enables the effect
/// buttons from Levels, so the level must ride in the tag; the legacy S2C
/// 0x84 triple is gone.
pub fn tile_update(
    position: Position,
    primary: i32,
    secondary: i32,
    level: u8,
) -> io::Result<Vec<u8>> {
    use flate2::{write::GzEncoder, Compression};
    use serde::Serialize;

    #[derive(Serialize)]
    struct BeaconNbt<'a> {
        id: &'a str,
        x: i32,
        y: i32,
        z: i32,
        #[serde(rename = "Primary")]
        primary: i32,
        #[serde(rename = "Secondary")]
        secondary: i32,
        #[serde(rename = "Levels")]
        levels: i32,
    }
    let (x, y, z) = position;
    let nbt = fastnbt::to_bytes(&BeaconNbt {
        id: "Beacon",
        x,
        y,
        z,
        primary,
        secondary,
        levels: i32::from(level),
    })
    .map_err(|_| invalid("invalid beacon selection NBT"))?;
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&nbt)?;
    let gzip = encoder.finish()?;
    if gzip.len() > i16::MAX as usize {
        return Err(invalid("oversized beacon tile NBT"));
    }
    let mut body = Vec::new();
    body.extend_from_slice(&x.to_be_bytes());
    body.extend_from_slice(&(y as i16).to_be_bytes());
    body.extend_from_slice(&z.to_be_bytes());
    body.push(3); // the 1.7.10 client applies beacon NBT only for action 3
    body.extend_from_slice(&(gzip.len() as i16).to_be_bytes());
    body.extend_from_slice(&gzip);
    Ok(body)
}

fn invalid(msg: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, msg)
}
fn key((x, y, z): Position) -> String {
    format!("{x},{y},{z}")
}

/// One beacon tile: stored GUI selection plus the single payment slot item.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Beacon {
    pub primary: i32,
    pub secondary: i32,
    pub payment: Option<Stack>,
}
impl Beacon {
    /// Persisted-state invariants, checked when loading the sidecar and
    /// before staging any update. The resistance level-4 gate is enforced by
    /// the selection handler and the activation path, not by storage, so a
    /// pyramid built before selection round-trips intact.
    pub fn valid(&self) -> bool {
        matches!(self.primary, 0 | 1 | 3 | 5 | 8 | 9)
            && matches!(self.secondary, 0 | 1 | 3 | 5 | 8 | 9)
            && self.payment.is_none_or(payment_accepts)
    }
}

/// World-owned beacon sidecar, fail-closed like [`crate::brewing::Brewers`].
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Beacons {
    version: u8,
    entries: BTreeMap<String, Beacon>,
}
impl Default for Beacons {
    fn default() -> Self {
        Self {
            version: VERSION,
            entries: BTreeMap::new(),
        }
    }
}
impl Beacons {
    pub fn location(world: &Path) -> PathBuf {
        world.with_extension("beacons.json")
    }
    fn validate(&self) -> io::Result<()> {
        if self.version != VERSION || self.entries.len() > MAX_BEACONS {
            return Err(invalid("beacon count/version"));
        }
        for (name, beacon) in &self.entries {
            let parts = name.split(',').map(str::parse::<i32>).collect::<Vec<_>>();
            if parts.len() != 3 || parts.iter().any(Result::is_err) || !beacon.valid() {
                return Err(invalid("bad beacon entry"));
            }
            let pos = (
                parts[0].as_ref().copied().unwrap(),
                parts[1].as_ref().copied().unwrap(),
                parts[2].as_ref().copied().unwrap(),
            );
            if !world::in_bounds(pos.0, pos.1, pos.2) || key(pos) != *name {
                return Err(invalid("bad beacon position"));
            }
        }
        Ok(())
    }
    pub fn encoded(&self) -> io::Result<Vec<u8>> {
        self.validate()?;
        let bytes = serde_json::to_vec(self).map_err(|_| invalid("encode beacon"))?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(invalid("beacon file too large"));
        }
        Ok(bytes)
    }
    fn save(&self, path: &Path) -> io::Result<()> {
        let bytes = self.encoded()?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let temp = path.with_extension("beacons.tmp");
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
            return Err(invalid("beacon file metadata"));
        }
        let bytes = fs::read(path)?;
        let value: Self = serde_json::from_slice(&bytes).map_err(|_| invalid("beacon JSON"))?;
        value.validate()?;
        Ok(value)
    }
    pub fn get(&self, pos: Position) -> Beacon {
        self.entries.get(&key(pos)).copied().unwrap_or_default()
    }
    /// Entries that can still activate (a payment is stored). Keys already
    /// passed [`Beacons::validate`] on load/stage, so parsing is total.
    pub fn with_payment(&self) -> Vec<(Position, Beacon)> {
        self.entries
            .iter()
            .filter(|(_, beacon)| beacon.payment.is_some())
            .filter_map(|(name, beacon)| {
                let parts = name
                    .split(',')
                    .map(str::parse::<i32>)
                    .collect::<Result<Vec<_>, _>>()
                    .ok()?;
                if parts.len() != 3 {
                    return None;
                }
                Some(((parts[0], parts[1], parts[2]), *beacon))
            })
            .collect()
    }
    /// Validates and stages a whole-tile update; a default tile removes the
    /// entry so selection/payment state never lingers after a break or reset.
    pub fn staged_update(&self, pos: Position, beacon: Beacon) -> io::Result<Self> {
        if !world::in_bounds(pos.0, pos.1, pos.2) || !beacon.valid() {
            return Err(invalid("invalid beacon update"));
        }
        let mut candidate = self.clone();
        if beacon == Beacon::default() {
            candidate.entries.remove(&key(pos));
        } else {
            candidate.entries.insert(key(pos), beacon);
        }
        candidate.encoded()?;
        Ok(candidate)
    }
    pub fn commit_staged(&mut self, path: &Path, next: Self) -> io::Result<()> {
        next.save(path)?;
        *self = next;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn stack(id: i16, count: u8) -> Stack {
        Stack {
            id,
            count,
            damage: 0,
            nbt: None,
        }
    }

    /// Synthetic block source: only the listed cells are non-air.
    fn sampler(cells: &[((i32, i32, i32), u16)]) -> impl Fn(i32, i32, i32) -> u16 + '_ {
        let map: HashMap<(i32, i32, i32), u16> = cells.iter().copied().collect();
        move |x, y, z| map.get(&(x, y, z)).copied().unwrap_or(0)
    }

    /// Full mineral layer `layer` (block id 42) around the column at `(x, z)`,
    /// at the pyramid depth `y - layer` below the beacon.
    fn layer_cells(x: i32, y: i32, z: i32, layer: i32, id: u16) -> Vec<((i32, i32, i32), u16)> {
        let mut cells = Vec::new();
        for dx in -layer..=layer {
            for dz in -layer..=layer {
                cells.push(((x + dx, y - layer, z + dz), id));
            }
        }
        cells
    }

    #[test]
    fn sidecar_roundtrip_and_fail_closed_load() {
        let root = std::env::temp_dir().join(format!("beacon-sidecar-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("flat.irw");
        let beacons_file = Beacons::location(&path);
        assert_eq!(beacons_file.file_name().unwrap(), "flat.beacons.json");

        // A missing file is an empty, healthy store.
        let store = Beacons::load(&beacons_file).unwrap();
        assert_eq!(store.get((10, 70, -3)), Beacon::default());

        let beacon = Beacon {
            primary: 1,
            secondary: 8,
            payment: Some(stack(264, 1)),
        };
        let staged = store.staged_update((10, 70, -3), beacon).unwrap();
        staged.save(&beacons_file).unwrap();
        let reloaded = Beacons::load(&beacons_file).unwrap();
        assert_eq!(reloaded.get((10, 70, -3)), beacon);
        assert_eq!(reloaded.with_payment(), vec![((10, 70, -3), beacon)]);

        // Corrupt bytes fail closed instead of silently resetting state.
        fs::write(&beacons_file, b"{ not json").unwrap();
        assert!(Beacons::load(&beacons_file).is_err());

        // Unknown fields and invalid payments are rejected on load.
        fs::write(
            &beacons_file,
            br#"{"version":1,"entries":{"0,64,0":{"primary":1,"secondary":0,"payment":{"id":264,"count":2,"damage":0},"extra":1}}}"#,
        )
        .unwrap();
        assert!(Beacons::load(&beacons_file).is_err());

        // A default tile removes its entry, so breaks leave no orphans.
        fs::remove_file(&beacons_file).unwrap();
        let staged = store
            .staged_update((10, 70, -3), beacon)
            .unwrap()
            .staged_update((10, 70, -3), Beacon::default())
            .unwrap();
        assert_eq!(staged.get((10, 70, -3)), Beacon::default());
        assert!(staged.with_payment().is_empty());

        // Out-of-bounds positions and bad payments refuse the whole update.
        assert!(store.staged_update((i32::MAX, 0, 0), beacon).is_err());
        let mut bad = beacon;
        bad.payment = Some(stack(265, 3));
        assert!(!bad.valid());
        assert!(store.staged_update((1, 1, 1), bad).is_err());
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn pyramid_levels_on_synthetic_worlds() {
        let (x, y, z) = (0, 70, 0);
        // No pyramid: level 0.
        assert_eq!(pyramid_level(sampler(&[]), (x, y, z)), 0);
        // Layers 1 and 2 complete, layer 3 absent: level 2, even though the
        // (larger) layer 3 area was sampled.
        let mut cells = layer_cells(x, y, z, 1, 42);
        cells.extend(layer_cells(x, y, z, 2, 41));
        assert_eq!(pyramid_level(sampler(&cells), (x, y, z)), 2);
        // A single stone gap in layer 2 invalidates every layer above it.
        let mut holey = layer_cells(x, y, z, 1, 42);
        holey.extend(layer_cells(x, y, z, 2, 57));
        for cell in &mut holey {
            if cell.0 == (1, y - 2, 1) {
                cell.1 = 1;
            }
        }
        assert_eq!(pyramid_level(sampler(&holey), (x, y, z)), 1);
        // All four layers of mixed minerals: the bounded maximum level 4.
        let mut full = layer_cells(x, y, z, 1, 42);
        full.extend(layer_cells(x, y, z, 2, 41));
        full.extend(layer_cells(x, y, z, 3, 57));
        full.extend(layer_cells(x, y, z, 4, 133));
        assert_eq!(pyramid_level(sampler(&full), (x, y, z)), 4);
        // Non-mineral blocks (stone, bedrock, obsidian) never count.
        let junk: Vec<((i32, i32, i32), u16)> = (1..=4)
            .flat_map(|layer| layer_cells(x, y, z, layer, 1))
            .collect();
        assert_eq!(pyramid_level(sampler(&junk), (x, y, z)), 0);
        // A pyramid at the bottom of the world cannot extend below y=0.
        assert_eq!(pyramid_level(sampler(&[]), (0, 0, 0)), 0);
    }

    #[test]
    fn selection_validation_gates_resistance_to_level_four() {
        for id in [1, 3, 5, 8] {
            assert!(is_selectable(id, 1), "family effect {id} at level 1");
            assert!(is_selectable(id, 4));
        }
        assert!(is_selectable(0, 1)); // "none" clears a slot
        assert!(!is_selectable(9, 0));
        assert!(!is_selectable(9, 3), "resistance below a full pyramid");
        assert!(is_selectable(9, 4));
        for junk in [2, 4, 6, 7, 10, 20, -1, i32::MIN] {
            assert!(!is_selectable(junk, 4), "junk selection {junk}");
        }
        assert!(selection_allowed(1, 3, 1));
        assert!(selection_allowed(9, 9, 4));
        assert!(!selection_allowed(9, 1, 3), "resistance primary gate");
        assert!(!selection_allowed(1, 9, 3), "resistance secondary gate");
    }

    #[test]
    fn amplifier_table_and_activation_are_level_gated() {
        // Speed/Haste scale with the pyramid; regen/strength stay amplifier 0.
        assert_eq!(amplifier_for(1, 1), Some((1, 0)));
        assert_eq!(amplifier_for(1, 4), Some((1, 3)));
        assert_eq!(amplifier_for(3, 2), Some((3, 1)));
        assert_eq!(amplifier_for(5, 2), Some((5, 0)));
        assert_eq!(amplifier_for(8, 3), Some((8, 0)));
        assert_eq!(amplifier_for(9, 4), Some((9, 0)));
        // Level 0 or unselected emits nothing; resistance loses its gate when
        // the pyramid is destroyed below four layers.
        assert_eq!(amplifier_for(1, 0), None);
        assert_eq!(amplifier_for(0, 4), None);
        assert_eq!(amplifier_for(9, 3), None);
        assert_eq!(activation_effect(0, 2), None);
        assert_eq!(activation_effect(8, 2), Some((8, 0)));
    }

    #[test]
    fn beacon_effect_search_extends_up_to_world_height() {
        // Official 1.7.10 aoq.x expands the beacon AABB by level*10+10,
        // then sets the upper Y bound to the world's height.
        let beacon = (0, 70, 0);
        assert!(in_range(beacon, 1, (0.5, 100.0, 0.5)));
        assert!(in_range(beacon, 1, (0.5, 55.0, 0.5)));
        assert!(!in_range(beacon, 1, (0.5, 47.0, 0.5)));
        assert!(in_range(beacon, 1, (0.5, 255.9, 0.5)));
        assert!(!in_range(beacon, 1, (0.5, 256.0, 0.5)));
        assert!(in_range(beacon, 1, (0.5, 48.3, 0.5)));
        assert!(!in_range(beacon, 1, (0.5, 48.1, 0.5)));
        assert!(in_range(beacon, 1, (21.29, 70.0, 0.5)));
        assert!(!in_range(beacon, 1, (21.31, 70.0, 0.5)));
        assert!(in_range(beacon, 1, (-20.29, 70.0, 0.5)));
        assert!(!in_range(beacon, 1, (-20.31, 70.0, 0.5)));
        let negative = (-100, 70, -100);
        assert!(in_range(negative, 1, (-120.29, 70.0, -99.5)));
        assert!(!in_range(negative, 1, (-120.31, 70.0, -99.5)));
        assert!(in_range(negative, 1, (-99.5, 70.0, -120.29)));
        assert!(!in_range(negative, 1, (-99.5, 70.0, -120.31)));
    }

    #[test]
    fn activation_radius_is_ten_plus_ten_per_level() {
        assert_eq!(radius_for(1), 20);
        assert_eq!(radius_for(4), 50);
        let beacon = (0, 70, 0);
        assert!(in_range(beacon, 1, (20.0, 70.0, 0.0)));
        assert!(!in_range(beacon, 1, (21.5, 70.0, 0.0)));
        assert!(in_range(beacon, 4, (0.0, 70.0, -50.0)));
        assert!(!in_range(beacon, 1, (0.0, 256.0, 0.0)));
    }

    #[test]
    fn beacon_tile_update_wire_golden() {
        use flate2::read::GzDecoder;
        // 0x35: x i32, y i16, z i32, action u8 (3 = beacon), Short gzipped NBT.
        let body = tile_update((2, 65, 0), 1, 3, 4).unwrap();
        assert_eq!(&body[0..4], &2i32.to_be_bytes());
        assert_eq!(&body[4..6], &65i16.to_be_bytes());
        assert_eq!(&body[6..10], &0i32.to_be_bytes());
        // The 1.7.10 client applies beacon NBT only for action 3; action 1
        // would be read as a mob spawner update and dropped.
        assert_eq!(body[10], 3);
        let len = i16::from_be_bytes(body[11..13].try_into().unwrap()) as usize;
        assert_eq!(len, body.len() - 13);
        let mut decoder = GzDecoder::new(&body[13..]);
        let mut nbt = Vec::new();
        std::io::Read::read_to_end(&mut decoder, &mut nbt).unwrap();
        let value: fastnbt::Value = fastnbt::from_bytes(&nbt).unwrap();
        let fastnbt::Value::Compound(fields) = value else {
            panic!("root must be a compound");
        };
        let get = |name: &str| fields.get(name).expect("vanilla NBT key");
        // TileEntityBeacon.readFromNBT consumes exactly these Int keys.
        assert!(matches!(get("id"), fastnbt::Value::String(s) if s == "Beacon"));
        assert!(matches!(get("x"), fastnbt::Value::Int(2)));
        assert!(matches!(get("y"), fastnbt::Value::Int(65)));
        assert!(matches!(get("z"), fastnbt::Value::Int(0)));
        assert!(matches!(get("Primary"), fastnbt::Value::Int(1)));
        assert!(matches!(get("Secondary"), fastnbt::Value::Int(3)));
        assert!(matches!(get("Levels"), fastnbt::Value::Int(4)));
    }

    #[test]
    fn payment_matrix_accepts_only_single_valid_items() {
        for id in [265i16, 266, 264, 388] {
            assert!(payment_accepts(stack(id, 1)), "payment id {id}");
        }
        // Exactly one item: any other count is refused.
        assert!(!payment_accepts(stack(264, 2)));
        assert!(!payment_accepts(stack(265, 0)));
        // Wrong items, including the mineral *blocks* instead of ingots.
        for id in [41i16, 42, 57, 133, 263, 267, 388 + 1, 0] {
            assert!(!payment_accepts(stack(id, 1)), "rejected id {id}");
        }
        // Payment items carry no damage or NBT identity.
        assert!(!payment_accepts(Stack {
            id: 264,
            count: 1,
            damage: 1,
            nbt: None,
        }));
        assert!(!payment_accepts(Stack {
            id: 264,
            count: 1,
            damage: 0,
            nbt: Some(1),
        }));
        // Beacon::valid ties payment and selection invariants together.
        assert!(Beacon {
            primary: 1,
            secondary: 0,
            payment: Some(stack(388, 1)),
        }
        .valid());
        assert!(!Beacon {
            primary: 9,
            secondary: 7,
            payment: Some(stack(264, 4)),
        }
        .valid());
    }
}
