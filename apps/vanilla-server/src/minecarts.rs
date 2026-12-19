//! B14: bounded, server-authoritative rideable minecart foundation.
//! Straight/sloped rails, corners, collision guards, powered-rail junction
//! switching and same-axis momentum exchange are supported. Chest minecarts
//! carry a persistent 27-slot container opened by right-click; furnace,
//! hopper and TNT contents carts remain out of scope. Track C4x (docs/68)
//! additionally projects the persisted registry through this server's Anvil
//! snapshot `Entities` lists.
use crate::inventory::Stack;
use crate::multiplayer::{self, Event};
use crate::physics;
use crate::player::PlayerPosition;
use crate::vehicles::attachment;
use crate::world::World;
use legacy_protocol::write_varint;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, ErrorKind, Read};
use std::path::{Path, PathBuf};

const FIRST_ID: i32 = 1_500_000;
pub(crate) const MAX_CARTS: usize = 64;
// Version 2 adds the chest-cart flag and its 27-slot contents; version 1
// files (rideable carts only) still load and re-save as version 2.
const SAVE_VERSION: u8 = 2;
const ACCEPTED_VERSIONS: [u8; 2] = [1, 2];
const MAX_SAVE_BYTES: u64 = 512 * 1024;
const CART_SLOTS: usize = 27;

type RailCell = (i32, i32, i32);
type RailSample = (u16, u16, f64, bool, RailCell);

#[derive(Clone, Debug)]
struct Cart {
    id: i32,
    position: PlayerPosition,
    speed: f64,
    direction: i8,
    east_west: bool,
    rider: Option<i32>,
    last_tick: u64,
    // A chest cart carries a 27-slot container; a rideable cart keeps
    // an empty vector and can never become a container in-place.
    chest: bool,
    contents: Vec<Option<Stack>>,
}

fn rail(world: &World, pos: PlayerPosition) -> Option<(u16, u16)> {
    let (x, y, z) = (
        pos.x.floor() as i32,
        (pos.y - 0.5).floor() as i32,
        pos.z.floor() as i32,
    );
    let state = world.get(x, y, z);
    let id = state >> 4;
    (matches!(id, 27 | 28 | 66 | 157) && rail_exits(id, state & 15).is_some())
        .then_some((id, state & 15))
}

fn straight_axis(id: u16, meta: u16) -> Option<bool> {
    match if id == 66 { meta } else { meta & 7 } {
        0 | 4 | 5 => Some(false), // north/south, ascending N/S
        1..=3 => Some(true),      // east/west, ascending E/W
        _ => None,                // corners and switches need an explicit turn solver
    }
}

/** Each rail end points to a neighboring cell (with an elevation offset).
 * Only the ordinary rail block (66) supports curves 6..=9 in 1.7.10.
 */
fn rail_exits(id: u16, meta: u16) -> Option<[(i32, i32, i32); 2]> {
    let shape = if id == 66 { meta } else { meta & 7 };
    Some(match shape {
        0 => [(0, 0, -1), (0, 0, 1)],
        1 => [(-1, 0, 0), (1, 0, 0)],
        2 => [(-1, 0, 0), (1, 1, 0)],
        3 => [(-1, 1, 0), (1, 0, 0)],
        4 => [(0, 1, -1), (0, 0, 1)],
        5 => [(0, 0, -1), (0, 1, 1)],
        6 if id == 66 => [(0, 0, 1), (1, 0, 0)],
        7 if id == 66 => [(0, 0, 1), (-1, 0, 0)],
        8 if id == 66 => [(0, 0, -1), (-1, 0, 0)],
        9 if id == 66 => [(0, 0, -1), (1, 0, 0)],
        _ => return None,
    })
}

/// Validate both reciprocal endpoints and matching heights before crossing
/// a cell boundary; contact with an unconnected perpendicular rail is unsafe.
fn tracks_connected(
    from: (i32, i32, i32),
    from_id: u16,
    from_meta: u16,
    to: (i32, i32, i32),
    to_id: u16,
    to_meta: u16,
) -> bool {
    let (Some(first), Some(second)) = (rail_exits(from_id, from_meta), rail_exits(to_id, to_meta))
    else {
        return false;
    };
    first.iter().any(|&(dx, dy, dz)| {
        (from.0 + dx, from.2 + dz) == (to.0, to.2)
            && second.iter().any(|&(rx, ry, rz)| {
                (to.0 + rx, to.2 + rz) == (from.0, from.2) && from.1 + dy == to.1 + ry
            })
    })
}

/// Rail center height in world coordinates. Ascending rails climb one
/// block over the width of the rail cell. Player-position Y is rail
/// baseline + 0.5, consistent with normal minecart placement.
fn rail_height(y: i32, id: u16, meta: u16, x: f64, z: f64) -> f64 {
    let fraction_x = x.rem_euclid(1.0);
    let fraction_z = z.rem_euclid(1.0);
    let slope = match if id == 66 { meta } else { meta & 7 } {
        2 => fraction_x,
        3 => 1.0 - fraction_x,
        4 => 1.0 - fraction_z,
        5 => fraction_z,
        _ => 0.0,
    };
    f64::from(y) + 0.5 + slope
}

/// Find the actual rail in a column, including a high end of a slope
/// whose rail block is one Y below the cart's current feet position.
/// Refuse transitions with a vertical gap or a perpendicular rail.
fn straight_track(world: &World, at: PlayerPosition, axis: Option<bool>) -> Option<RailSample> {
    let (x, z) = (at.x.floor() as i32, at.z.floor() as i32);
    let base = (at.y - 0.5).floor() as i32;
    let mut selected: Option<(RailSample, f64)> = None;
    for y in [base, base - 1, base + 1] {
        let block = world.get(x, y, z);
        let (id, meta) = (block >> 4, block & 15);
        if !matches!(id, 27 | 28 | 66 | 157) {
            continue;
        }
        let curved = id == 66 && (6..=9).contains(&meta);
        let east_west = if curved {
            // A corner has both axes: preserve the current one until its center.
            axis.unwrap_or(true)
        } else {
            let Some(straight) = straight_axis(id, meta) else {
                continue;
            };
            if axis.is_some_and(|wanted| wanted != straight) {
                continue;
            }
            straight
        };
        let height = rail_height(y, id, meta, at.x, at.z);
        let distance = (height - at.y).abs();
        if distance > 0.51 {
            continue;
        }
        if selected.is_none_or(|candidate| distance < candidate.1) {
            selected = Some(((id, meta, height, east_west, (x, y, z)), distance));
        }
    }
    selected.map(|(sample, _)| sample)
}

impl Cart {
    fn spawn(&self) -> Event {
        let mut body = Vec::new();
        write_varint(self.id as u32, &mut body);
        body.push(10); // Protocol 5 object type: minecart
        for value in [self.position.x, self.position.y, self.position.z] {
            body.extend_from_slice(&((value * 32.0).floor() as i32).to_be_bytes());
        }
        body.extend_from_slice(&[0, 0]); // pitch, yaw
        body.extend_from_slice(&[0, 0, 0, u8::from(self.chest)]); // subtype
        Event { id: 0x0e, body }
    }

    /// Java 1.7.10 EntityMinecart reads its subtype from DataWatcher byte
    /// 17 (0 = rideable, 1 = chest). Object spawn carries no DataWatcher,
    /// so every chest-cart viewer needs this follow-up metadata packet;
    /// without it the client renders a chest-less (but fully functional)
    /// cart.
    fn chest_metadata(&self) -> Option<Event> {
        if !self.chest {
            return None;
        }
        let mut body = self.id.to_be_bytes().to_vec();
        body.push(17); // byte type 0, index 17
        body.push(1); // CartType.CHEST
        body.push(0x7f);
        Some(Event { id: 0x1c, body })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StoredCart {
    pub(crate) id: i32,
    pub(crate) position: PlayerPosition,
    pub(crate) speed: f64,
    pub(crate) direction: i8,
    pub(crate) east_west: bool,
    // Version 1 files predate chest carts; every default keeps them
    // loadable byte-for-byte unchanged.
    #[serde(default)]
    pub(crate) chest: bool,
    #[serde(default)]
    pub(crate) contents: Vec<Option<Stack>>,
}
impl StoredCart {
    /// Row contract shared by the snapshot validator below and the Anvil
    /// snapshot decoder (docs/68): the caller separately owns the
    /// `next`-derived id ceiling and the id ordering.
    pub(crate) fn valid(&self) -> bool {
        self.id >= FIRST_ID
            && self.position.is_valid()
            && self.speed.is_finite()
            && self.speed.abs() <= 0.4
            && matches!(self.direction, -1 | 1)
            // A chest cart saves exactly one full container; a rideable
            // cart must not smuggle slots. Item IDs and counts face the
            // same 1.7.10 bounds as every other persisted container.
            && self.contents.len() <= CART_SLOTS
            && self.contents.len() == usize::from(self.chest) * CART_SLOTS
            && self.contents.iter().flatten().all(|stack| stack.is_valid())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CartSave {
    version: u8,
    next: i32,
    carts: Vec<StoredCart>,
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, reason)
}

/// Fold the IEEE negative zero back to +0.0 after velocity division; the
/// snapshot validator and JSON output should never observe "-0.0".
fn normalize_zero(value: f64) -> f64 {
    if value == 0.0 {
        0.0
    } else {
        value
    }
}

#[derive(Clone, Default)]
pub struct Minecarts {
    next: i32,
    carts: BTreeMap<i32, Cart>,
}

impl Minecarts {
    pub fn location(world_path: &Path) -> PathBuf {
        world_path.with_extension("minecarts.json")
    }

    /// Persist only permanent vehicle data. Rider entity IDs are session-local
    /// and must never attach a new player to a cart after a server restart.
    pub fn encoded(&self) -> io::Result<Vec<u8>> {
        let snapshot = self.stored_snapshot()?;
        let bytes = serde_json::to_vec(&snapshot)?;
        if bytes.len() as u64 > MAX_SAVE_BYTES {
            return Err(invalid("minecart snapshot is too large"));
        }
        Ok(bytes)
    }

    fn stored_snapshot(&self) -> io::Result<CartSave> {
        if self.carts.len() > MAX_CARTS
            || self.next < 0
            || FIRST_ID.checked_add(self.next).is_none()
        {
            return Err(invalid("minecart registry exceeds bounds"));
        }
        let carts = self
            .carts
            .values()
            .map(|cart| StoredCart {
                id: cart.id,
                position: cart.position,
                speed: cart.speed,
                direction: cart.direction,
                east_west: cart.east_west,
                chest: cart.chest,
                contents: cart.contents.clone(),
            })
            .collect();
        let snapshot = CartSave {
            version: SAVE_VERSION,
            next: self.next,
            carts,
        };
        Self::validate_snapshot(&snapshot)?;
        Ok(snapshot)
    }

    /// Validated persisted rows for the Anvil snapshot exporter (docs/68).
    pub(crate) fn rows(&self) -> io::Result<Vec<StoredCart>> {
        Ok(self.stored_snapshot()?.carts)
    }

    /// Track C4x (docs/68): rebuild the registry from rows decoded out of
    /// this server's own Anvil snapshot. Ids are kept verbatim and `next`
    /// advances past the highest id, so a live placement can never reuse an
    /// imported identifier; the store's full snapshot validation (ordering,
    /// row contract, capacity) runs before anything is returned. Riders are
    /// session-local and, exactly like `load`, never survive.
    pub(crate) fn from_snapshot(rows: &[StoredCart]) -> io::Result<Self> {
        let mut carts = BTreeMap::new();
        for row in rows {
            if carts
                .insert(
                    row.id,
                    Cart {
                        id: row.id,
                        position: row.position,
                        speed: row.speed,
                        direction: row.direction,
                        east_west: row.east_west,
                        rider: None,
                        last_tick: 0,
                        chest: row.chest,
                        contents: row.contents.clone(),
                    },
                )
                .is_some()
            {
                return Err(invalid("duplicate snapshot minecart id"));
            }
        }
        let next = match carts.keys().next_back() {
            Some(&highest) => (highest - FIRST_ID)
                .checked_add(1)
                .ok_or_else(|| invalid("minecart identifier overflow"))?,
            None => 0,
        };
        let state = Self { next, carts };
        state.stored_snapshot()?;
        Ok(state)
    }

    /// True when the cart position rests on a rail block of the given
    /// world. The Anvil importer re-checks every restored row against the
    /// blocks it actually wrote (docs/68).
    pub(crate) fn rests_on_rail(world: &World, position: PlayerPosition) -> bool {
        rail(world, position).is_some()
    }

    fn validate_snapshot(snapshot: &CartSave) -> io::Result<()> {
        if !ACCEPTED_VERSIONS.contains(&snapshot.version)
            || snapshot.next < 0
            || snapshot.carts.len() > MAX_CARTS
        {
            return Err(invalid("invalid minecart snapshot metadata"));
        }
        let next = FIRST_ID
            .checked_add(snapshot.next)
            .ok_or_else(|| invalid("minecart identifier overflow"))?;
        let mut previous = FIRST_ID - 1;
        for cart in &snapshot.carts {
            if cart.id <= previous || cart.id >= next || !cart.valid() {
                return Err(invalid("invalid or duplicate saved minecart"));
            }
            previous = cart.id;
        }
        Ok(())
    }

    /// Load a bounded versioned snapshot or start empty for old worlds. The
    /// caller runs journal recovery first; malformed saves fail closed.
    pub fn load(path: &Path, tick: u64) -> io::Result<Self> {
        // Do not follow symlinks or accept directories as vehicle snapshots.
        // A missing save is a legacy world; a non-regular entry is not.
        let len = match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.file_type().is_file() => metadata.len(),
            Ok(_) => return Err(invalid("minecart save must be a regular file")),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error),
        };
        if len > MAX_SAVE_BYTES {
            return Err(invalid("minecart file is too large"));
        }
        // A file can grow after the metadata check. Bound the actual read
        // to the maximum accepted size plus one sentinel byte so that a
        // concurrent writer cannot cause an unbounded allocation.
        let file = fs::File::open(path)?;
        if !file.metadata()?.is_file() {
            return Err(invalid("minecart save must be a regular file"));
        }
        let mut bytes = Vec::new();
        file.take(MAX_SAVE_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_SAVE_BYTES {
            return Err(invalid("minecart file is too large"));
        }
        let snapshot: CartSave = serde_json::from_slice(&bytes)?;
        Self::validate_snapshot(&snapshot)?;
        let carts = snapshot
            .carts
            .into_iter()
            .map(|saved| {
                (
                    saved.id,
                    Cart {
                        id: saved.id,
                        position: saved.position,
                        speed: saved.speed,
                        direction: saved.direction,
                        east_west: saved.east_west,
                        rider: None,
                        last_tick: tick,
                        chest: saved.chest,
                        contents: saved.contents,
                    },
                )
            })
            .collect();
        Ok(Self {
            next: snapshot.next,
            carts,
        })
    }

    pub fn can_place(&self, world: &World, at: PlayerPosition) -> bool {
        self.carts.len() < MAX_CARTS
            && self.next.checked_add(FIRST_ID).is_some()
            && at.is_valid()
            && rail(world, at).is_some()
            && self.carts.values().all(|other| {
                (other.position.x - at.x).hypot(other.position.z - at.z) > 1.0
                    || (other.position.y - at.y).abs() > 1.0
            })
    }

    pub fn place(
        &mut self,
        world: &World,
        at: PlayerPosition,
        tick: u64,
        chest: bool,
    ) -> Option<Event> {
        if !self.can_place(world, at) {
            return None;
        }
        let id = FIRST_ID.checked_add(self.next)?;
        self.next = self.next.checked_add(1)?;
        let (x, y, z) = (
            at.x.floor() as i32,
            (at.y - 0.5).floor() as i32,
            at.z.floor() as i32,
        );
        let state = world.get(x, y, z);
        let at = PlayerPosition {
            y: rail_height(y, state >> 4, state & 15, at.x, at.z),
            ..at
        };
        let cart = Cart {
            id,
            position: at,
            speed: 0.0,
            direction: 1,
            east_west: straight_axis(state >> 4, state & 15).unwrap_or(false),
            rider: None,
            last_tick: tick,
            chest,
            contents: if chest {
                vec![None; CART_SLOTS]
            } else {
                Vec::new()
            },
        };
        let spawned = cart.spawn();
        self.carts.insert(id, cart);
        Some(spawned)
    }

    /// The identifier the next successful `place` will allocate.
    pub fn next_cart_id(&self) -> Option<i32> {
        FIRST_ID.checked_add(self.next)
    }

    /// The follow-up DataWatcher packet every viewer needs after a chest
    /// cart's spawn event so the client renders the container.
    pub fn metadata_event(&self, id: i32) -> Option<Event> {
        self.carts.get(&id).and_then(Cart::chest_metadata)
    }

    /// Server-side world position of a live cart.
    pub fn cart_position(&self, id: i32) -> Option<PlayerPosition> {
        self.carts.get(&id).map(|cart| cart.position)
    }

    /// A copy of the cart's container, or None for a rideable cart.
    pub fn slots(&self, id: i32) -> Option<Vec<Option<Stack>>> {
        let cart = self.carts.get(&id)?;
        cart.chest.then(|| cart.contents.clone())
    }

    /// Replace a chest cart's container on a staged clone. Callers follow
    /// the established pattern: clone, stage, journal, then publish.
    pub fn set_slots(&mut self, id: i32, slots: &[Option<Stack>]) -> bool {
        let Some(cart) = self.carts.get_mut(&id) else {
            return false;
        };
        if !cart.chest || slots.len() != CART_SLOTS {
            return false;
        }
        cart.contents = slots.to_vec();
        true
    }

    /// Destroy a cart within arm's reach: detach its rider, remove it and
    /// hand the caller the item(s) the world should receive (cart item
    /// plus container contents). The caller persists the staged registry
    /// and ground pool in one journal transaction, mirroring boats.
    pub fn break_cart(
        &mut self,
        id: i32,
        player: PlayerPosition,
    ) -> Option<(Vec<Event>, PlayerPosition, Vec<Stack>)> {
        let cart = self.carts.get(&id)?;
        if (cart.position.x - player.x).hypot(cart.position.z - player.z) > 5.0 {
            return None;
        }
        let cart = self.carts.remove(&id)?;
        let mut events = Vec::new();
        if let Some(rider) = cart.rider {
            events.push(attachment(rider, -1));
        }
        events.push(multiplayer::destroy(id));
        let mut drops = vec![Stack {
            id: if cart.chest { 342 } else { 328 },
            count: 1,
            damage: 0,
            nbt: None,
        }];
        drops.extend(cart.contents.into_iter().flatten());
        Some((events, cart.position, drops))
    }

    pub fn mount(&mut self, id: i32, rider: i32, position: PlayerPosition) -> Option<Event> {
        // Non-finite coordinates bypass ordinary distance comparisons (NaN
        // compares false), allowing a malformed position to mount remotely.
        if !position.is_valid() || self.cart_for(rider).is_some() {
            return None;
        }
        let cart = self.carts.get_mut(&id)?;
        // Java 1.7.10: chest minecarts never accept a rider; their
        // interaction opens the container instead.
        if cart.rider.is_some()
            || cart.chest
            || (cart.position.x - position.x).hypot(cart.position.z - position.z) > 4.0
            || (cart.position.y - position.y).abs() > 3.0
        {
            return None;
        }
        cart.rider = Some(rider);
        Some(attachment(rider, id))
    }

    pub fn cart_for(&self, rider: i32) -> Option<i32> {
        self.carts
            .values()
            .find(|c| c.rider == Some(rider))
            .map(|c| c.id)
    }

    pub fn rider_position(&self, rider: i32) -> Option<PlayerPosition> {
        self.carts
            .values()
            .find(|c| c.rider == Some(rider))
            .map(|c| PlayerPosition {
                y: c.position.y + 0.1,
                ..c.position
            })
    }

    /// Find a supported, collision-free position beside a ridden cart.
    /// Search is deliberately bounded so a blocked dismount leaves the rider
    /// mounted instead of placing them inside blocks or below the world.
    pub fn safe_dismount_position(&self, world: &World, rider: i32) -> Option<PlayerPosition> {
        let cart = self.carts.values().find(|cart| cart.rider == Some(rider))?;
        const DIRECTIONS: [(f64, f64); 8] = [
            (1.0, 0.0),
            (-1.0, 0.0),
            (0.0, 1.0),
            (0.0, -1.0),
            (1.0, 1.0),
            (1.0, -1.0),
            (-1.0, 1.0),
            (-1.0, -1.0),
        ];
        const RADII: [f64; 4] = [0.85, 1.25, 1.75, 2.25];
        const HEIGHTS: [f64; 9] = [0.0, -1.0, 1.0, -0.5, 0.5, -1.5, 1.5, -2.0, 2.0];
        let base_y = cart.position.y.floor();

        for dy in HEIGHTS {
            for radius in RADII {
                for (dx, dz) in DIRECTIONS {
                    let candidate = PlayerPosition {
                        x: cart.position.x + dx * radius,
                        y: base_y + dy,
                        z: cart.position.z + dz * radius,
                    };
                    if physics::supported(world, &candidate)
                        && !physics::collides(world, &candidate)
                    {
                        return Some(candidate);
                    }
                }
            }
        }
        None
    }

    /// Return the attachment packet that restores a client-side dismount when
    /// no safe server-side position exists.
    pub fn rider_attachment(&self, rider: i32) -> Option<Event> {
        let cart = self.carts.values().find(|cart| cart.rider == Some(rider))?;
        Some(attachment(rider, cart.id))
    }

    pub fn dismount(&mut self, rider: i32) -> Option<Event> {
        let cart = self.carts.values_mut().find(|c| c.rider == Some(rider))?;
        cart.rider = None;
        Some(attachment(rider, -1))
    }

    /// A bounded push along the rail axis. Never accepts a client position.
    pub fn control(&mut self, rider: i32, forward: f32, heading: f32) -> bool {
        // Reject malformed or out-of-range client movement rather than
        // letting a large finite input inject an impossible cart impulse.
        if !forward.is_finite() || !heading.is_finite() || !(-1.0..=1.0).contains(&forward) {
            return false;
        }
        let Some(cart) = self.carts.values_mut().find(|c| c.rider == Some(rider)) else {
            return false;
        };
        // Minecraft yaw: 0=south, 90=west, 180=north,
        // 270=east. Steering direction must follow the rail axis.
        let yaw = heading.rem_euclid(360.0);
        cart.direction = if cart.east_west {
            if yaw < 180.0 {
                -1
            } else {
                1
            }
        } else if !(90.0..270.0).contains(&yaw) {
            1
        } else {
            -1
        };
        if forward.abs() > 0.01 {
            cart.speed = (cart.speed + f64::from(forward) * 0.012).clamp(-0.4, 0.4);
        }
        true
    }

    pub fn tick(&mut self, world: &World, now: u64) -> Vec<(PlayerPosition, Event)> {
        let mut events = Vec::new();
        // Use a bounded snapshot, updated after each cart moves, so no two
        // server-authoritative carts can occupy the same physical volume.
        let mut occupied: BTreeMap<_, _> = self
            .carts
            .iter()
            .map(|(&id, cart)| (id, (cart.position, cart.east_west)))
            .collect();
        // Momentum exchange is applied after the whole pass: two carts
        // cannot be mutably borrowed at once, and velocities (unlike
        // positions) cannot create an overlap by being written late.
        let mut exchanges: Vec<(i32, i32, f64)> = Vec::new();
        for cart in self.carts.values_mut() {
            let steps = now.saturating_sub(cart.last_tick).min(20);
            if steps == 0 {
                continue;
            }
            cart.last_tick = now;
            for _ in 0..steps {
                let Some((id, meta, height, east_west, current_cell)) =
                    straight_track(world, cart.position, Some(cart.east_west))
                else {
                    cart.speed = 0.0;
                    break;
                };
                cart.position.y = height;
                cart.east_west = east_west;
                if id == 27 {
                    if meta & 8 != 0 {
                        let drive = if cart.speed < 0.0 { -1.0 } else { 1.0 };
                        cart.speed = (cart.speed + drive * 0.06).clamp(-0.4, 0.4);
                    } else {
                        cart.speed *= 0.5;
                    }
                } else {
                    cart.speed *= if cart.rider.is_some() { 0.995 } else { 0.96 };
                }
                if cart.speed.abs() < 0.002 {
                    cart.speed = 0.0;
                    break;
                }
                let advance = cart.speed * f64::from(cart.direction);
                let mut next = PlayerPosition {
                    x: cart.position.x + if east_west { advance } else { 0.0 },
                    z: cart.position.z + if east_west { 0.0 } else { advance },
                    ..cart.position
                };
                let mut next_axis = east_west;
                let mut next_direction = cart.direction;
                // Vanilla's junction switch: an ACTIVE powered rail placed in
                // line with the direction of travel past a curved rail takes
                // the cart straight through the corner; unpowered, the curve
                // captures it. The override deliberately skips the
                // reciprocal-connection rule below - that is exactly what
                // makes the corner+powered-rail station switch work in 1.7.10.
                let straight_switch = id == 66 && (6..=9).contains(&meta) && {
                    let step = advance.signum() as i32;
                    let ahead = (
                        current_cell.0 + if east_west { step } else { 0 },
                        current_cell.1,
                        current_cell.2 + if east_west { 0 } else { step },
                    );
                    let state = world.get(ahead.0, ahead.1, ahead.2);
                    state >> 4 == 27 && state & 8 != 0
                };
                if !straight_switch && id == 66 && (6..=9).contains(&meta) {
                    let center = if east_west {
                        f64::from(current_cell.0) + 0.5
                    } else {
                        f64::from(current_cell.2) + 0.5
                    };
                    let coordinate = if east_west {
                        cart.position.x
                    } else {
                        cart.position.z
                    };
                    let to_center = center - coordinate;
                    // Turn at the center, continuing with any distance left
                    // in this tick along the connected outgoing half-track.
                    if to_center.abs() > 1e-9
                        && to_center.signum() == advance.signum()
                        && to_center.abs() <= advance.abs()
                    {
                        let exits = rail_exits(id, meta).expect("valid corner shape");
                        let entry_sign = -advance.signum() as i32;
                        let has_entry = exits.iter().any(|&(dx, _, dz)| {
                            if east_west {
                                dx == entry_sign
                            } else {
                                dz == entry_sign
                            }
                        });
                        if !has_entry {
                            cart.speed = 0.0;
                            break;
                        }
                        let outgoing = exits
                            .iter()
                            .find(|&&(dx, _, _)| (dx != 0) != east_west)
                            .expect("corner has a perpendicular exit");
                        let remainder = advance.abs() - to_center.abs();
                        next = cart.position;
                        if east_west {
                            next.x = center;
                            next.z += f64::from(outgoing.2) * remainder;
                        } else {
                            next.z = center;
                            next.x += f64::from(outgoing.0) * remainder;
                        }
                        next_axis = !east_west;
                        let outbound = if next_axis { outgoing.0 } else { outgoing.2 };
                        next_direction = (f64::from(outbound) * cart.speed.signum()) as i8;
                    }
                }
                // Uphill/downhill transitions must physically meet; a rail
                // one block above or below cannot teleport the cart.
                let Some((next_id, next_meta, next_height, _, next_cell)) =
                    straight_track(world, next, Some(next_axis))
                else {
                    cart.speed = 0.0;
                    break;
                };
                if !straight_switch
                    && current_cell != next_cell
                    && !tracks_connected(current_cell, id, meta, next_cell, next_id, next_meta)
                {
                    cart.speed = 0.0;
                    break;
                }
                if (next_height - cart.position.y).abs() > 0.51 {
                    cart.speed = 0.0;
                    break;
                }
                let next = PlayerPosition {
                    y: next_height,
                    ..next
                };
                if !next.is_valid() {
                    cart.speed = 0.0;
                    break;
                }
                let hit = occupied
                    .iter()
                    .find_map(|(&other_id, (position, other_axis))| {
                        (other_id != cart.id
                            && (position.x - next.x).abs() < 0.9
                            && (position.y - next.y).abs() < 0.75
                            && (position.z - next.z).abs() < 0.9)
                            .then_some((other_id, *other_axis))
                    });
                if let Some((other_id, other_axis)) = hit {
                    // Vanilla's equal-mass exchange: two carts sharing a rail
                    // axis trade velocities along it, so a runner launches a
                    // parked cart and stops itself. Carts on different axes
                    // still stop - no velocity swap is safe when one would
                    // have to leave its rail line - and either way the
                    // mover never enters the occupied volume.
                    if other_axis == next_axis {
                        exchanges.push((cart.id, other_id, cart.speed * f64::from(cart.direction)));
                    }
                    cart.speed = 0.0;
                    break;
                }
                cart.position = next;
                cart.east_west = next_axis;
                cart.direction = next_direction;
                occupied.insert(cart.id, (next, next_axis));
            }
            events.push((
                cart.position,
                multiplayer::teleport(cart.id, &cart.position, 0.0, 0.0),
            ));
        }
        // Apply the deferred velocity swaps. Speed stays signed against each
        // cart's own direction convention; `-0.0` is normalized so the JSON
        // snapshot never grows a negative-zero field.
        for (mover_id, hit_id, mover_velocity) in exchanges {
            let hit_velocity = self
                .carts
                .get(&hit_id)
                .map_or(0.0, |cart| cart.speed * f64::from(cart.direction));
            if let Some(hit) = self.carts.get_mut(&hit_id) {
                hit.speed = normalize_zero(mover_velocity / f64::from(hit.direction));
            }
            if let Some(mover) = self.carts.get_mut(&mover_id) {
                mover.speed = normalize_zero(hit_velocity / f64::from(mover.direction));
            }
        }
        events
    }

    pub fn snapshot(&self, observer: PlayerPosition) -> Vec<Event> {
        let mut events = Vec::new();
        for cart in self
            .carts
            .values()
            .filter(|c| multiplayer::visible(&observer, &c.position))
        {
            events.push(cart.spawn());
            if let Some(metadata) = cart.chest_metadata() {
                events.push(metadata);
            }
            if let Some(rider) = cart.rider {
                events.push(attachment(rider, cart.id));
            }
        }
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    // Use a fresh directory per test, including when tests run in parallel or
    // a previous process left files behind. Never delete a shared PID path.
    static NEXT_TEST_DIR: AtomicU64 = AtomicU64::new(0);

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            loop {
                let sequence = NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir().join(format!(
                    "ir1710-carts-test-{}-{sequence}",
                    std::process::id()
                ));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("cannot create minecart test directory: {error}"),
                }
            }
        }

        fn file(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn minecart_load_missing_snapshot_starts_empty_without_creating_file() {
        let directory = TestDir::new();
        let path = directory.file("missing.json");
        let restored = Minecarts::load(&path, 10).unwrap();
        assert!(restored.carts.is_empty());
        assert!(!path.exists());
    }

    #[test]
    fn minecart_load_rejects_non_regular_save_paths() {
        let directory = TestDir::new();
        let path = directory.file("snapshot.json");
        fs::create_dir(&path).unwrap();

        let error = Minecarts::load(&path, 10).err().unwrap();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
    }

    #[test]
    fn chest_carts_persist_their_contents_across_restart() {
        let directory = TestDir::new();
        let path = directory.file("chest.json");
        let mut world = World::new();
        for x in 0..8 {
            world.import_block(x, 65, 0, (66 << 4) | 1).unwrap();
        }
        let mut carts = Minecarts::default();
        let at = PlayerPosition {
            x: 0.5,
            y: 65.5,
            z: 0.5,
        };
        carts.place(&world, at, 0, true).unwrap();
        let id = FIRST_ID;
        let mut slots = vec![None; CART_SLOTS];
        slots[0] = Some(Stack {
            id: 267,
            count: 1,
            damage: 0,
            nbt: None,
        });
        slots[26] = Some(Stack {
            id: 331,
            count: 64,
            damage: 0,
            nbt: None,
        });
        assert!(carts.set_slots(id, &slots));
        fs::write(&path, carts.encoded().unwrap()).unwrap();
        let restored = Minecarts::load(&path, 5).unwrap();
        assert_eq!(restored.slots(id).unwrap(), slots);
        // Rideable carts never expose a container.
        carts
            .place(&world, PlayerPosition { x: 4.5, ..at }, 0, false)
            .unwrap();
        assert!(carts.slots(FIRST_ID + 1).unwrap_or_default().is_empty());
        assert!(!carts.set_slots(FIRST_ID + 1, &slots));
        // A staged replacement survives only on the staged registry.
        let mut staged = carts.clone();
        assert!(staged.set_slots(id, &[None; CART_SLOTS]));
        assert_eq!(carts.slots(id).unwrap(), slots);
        fs::remove_file(path).ok();
    }

    #[test]
    fn legacy_version_one_cart_saves_load_as_rideable_only() {
        let directory = TestDir::new();
        let path = directory.file("legacy.json");
        fs::write(
            &path,
            r#"{"version":1,"next":1,"carts":[{"id":1500000,"position":{"x":0.5,"y":65.5,"z":0.5},"speed":0.0,"direction":1,"east_west":true}]}"#,
        )
        .unwrap();
        let restored = Minecarts::load(&path, 7).unwrap();
        assert_eq!(restored.carts.len(), 1);
        assert!(restored.slots(FIRST_ID).is_none());
    }

    #[test]
    fn invalid_saved_containers_fail_closed() {
        let directory = TestDir::new();
        let base = r#"{"version":2,"next":1,"carts":[{"id":1500000,"position":{"x":0.5,"y":65.5,"z":0.5},"speed":0.0,"direction":1,"east_west":true,"chest":true,"contents":"#;
        let too_many_slots = format!("[{}]", vec!["null"; 28].join(","));
        let cases: Vec<&str> = vec![
            // Too many slots.
            too_many_slots.as_str(),
            // Rideable cart smuggling one slot.
            r#"[{"id":267,"count":1,"damage":0}]"#,
            // Unknown item id.
            r#"[{"id":9999,"count":1,"damage":0}]"#,
            // Count above the 1.7.10 stack maximum for a sword.
            r#"[{"id":267,"count":64,"damage":0}]"#,
            // Zero count.
            r#"[{"id":331,"count":0,"damage":0}]"#,
        ];
        for contents in cases {
            let path = directory.file("bad.json");
            let json = format!("{base}{contents}") + "]}" + "]" + "}";
            fs::write(&path, json).unwrap_or_else(|error| panic!("cannot write bad.json: {error}"));
            let error = Minecarts::load(&path, 1)
                .err()
                .unwrap_or_else(|| panic!("container {contents} must be rejected"));
            assert_eq!(error.kind(), ErrorKind::InvalidData);
        }
    }

    #[test]
    fn breaking_a_chest_cart_yields_cart_plus_contents_and_blocks_mounts() {
        let mut world = World::new();
        for x in 0..8 {
            world.import_block(x, 65, 0, (66 << 4) | 1).unwrap();
        }
        let mut carts = Minecarts::default();
        let at = PlayerPosition {
            x: 0.5,
            y: 65.5,
            z: 0.5,
        };
        carts.place(&world, at, 0, true).unwrap();
        let mut slots = vec![None; CART_SLOTS];
        slots[3] = Some(Stack {
            id: 264,
            count: 3,
            damage: 0,
            nbt: None,
        });
        carts.set_slots(FIRST_ID, &slots);
        assert_eq!(carts.slots(FIRST_ID).unwrap(), slots);
        // A chest cart never accepts a rider; its interaction opens the GUI.
        assert!(carts.mount(FIRST_ID, 55, at).is_none());
        // Out of reach: untouched.
        let far = PlayerPosition { x: 20.5, ..at };
        assert!(carts.break_cart(FIRST_ID, far).is_none());
        let (events, position, drops) = carts.break_cart(FIRST_ID, at).unwrap();
        assert_eq!(position, at);
        assert_eq!(events.len(), 1);
        assert_eq!(drops.len(), 2);
        assert_eq!(drops[0].id, 342);
        assert_eq!((drops[1].id, drops[1].count), (264, 3));
        assert!(carts.slots(FIRST_ID).is_none());
        // A rideable cart drops only itself.
        carts.place(&world, at, 0, false).unwrap();
        let (_, _, drops) = carts.break_cart(FIRST_ID + 1, at).unwrap();
        assert_eq!(drops.len(), 1);
        assert_eq!(drops[0].id, 328);
        // A chest cart's spawn data announces the chest subtype and the
        // follow-up DataWatcher announces index 17.
        carts.place(&world, at, 0, true).unwrap();
        let cart = carts.carts.get(&(FIRST_ID + 2)).unwrap();
        let spawn = cart.spawn();
        assert_eq!(&spawn.body[spawn.body.len() - 4..], &[0, 0, 0, 1]);
        let metadata = cart.chest_metadata().unwrap();
        assert_eq!(metadata.id, 0x1c);
        assert_eq!(&metadata.body[4..], &[17, 1, 0x7f]);
    }

    #[cfg(unix)]
    #[test]
    fn minecart_load_rejects_symlink_even_to_valid_snapshot() {
        use std::os::unix::fs::symlink;

        let directory = TestDir::new();
        let target = directory.file("target.json");
        let link = directory.file("link.json");
        fs::write(&target, Minecarts::default().encoded().unwrap()).unwrap();
        symlink(&target, &link).unwrap();

        let error = Minecarts::load(&link, 10).err().unwrap();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
    }

    #[test]
    fn minecart_snapshot_size_limit_accepts_boundary_and_rejects_one_extra_byte() {
        let directory = TestDir::new();
        let path = directory.file("snapshot.json");

        let mut bytes = Minecarts::default().encoded().unwrap();
        bytes.resize(MAX_SAVE_BYTES as usize, b' ');
        fs::write(&path, &bytes).unwrap();
        let restored = Minecarts::load(&path, 42).unwrap();
        assert!(restored.carts.is_empty());

        bytes.push(b' ');
        fs::write(&path, &bytes).unwrap();
        let error = Minecarts::load(&path, 42).err().unwrap();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
    }

    #[test]
    fn durable_snapshot_restores_carts_without_reusing_player_attachment() {
        let directory = TestDir::new();
        let path = directory.file("snapshot.json");
        let mut world = World::new();
        world.import_block(0, 65, 0, (66 << 4) | 1).unwrap();
        let position = PlayerPosition {
            x: 0.5,
            y: 65.5,
            z: 0.5,
        };
        let mut carts = Minecarts::default();
        assert!(carts.place(&world, position, 10, false).is_some());
        assert!(carts.mount(FIRST_ID, 22, position).is_some());
        carts.carts.get_mut(&FIRST_ID).unwrap().speed = 0.3;
        std::fs::write(&path, carts.encoded().unwrap()).unwrap();
        let mut restored = Minecarts::load(&path, 500).unwrap();
        let saved = restored.carts.get(&FIRST_ID).unwrap();
        assert_eq!(saved.speed, 0.3);
        assert_eq!(saved.position, position);
        assert_eq!(saved.last_tick, 500);
        assert_eq!(saved.rider, None);
        assert!(restored.place(&world, position, 500, false).is_none());
        // TestDir owns cleanup; never remove a shared process-wide path.
    }

    #[test]
    fn corrupted_and_duplicate_cart_entries_fail_closed() {
        let directory = TestDir::new();
        let path = directory.file("corrupt.json");
        for malformed in [
            r#"{"version":1,"next":1,"carts":[{"id":1500000,"position":{"x":0.5,"y":65.5,"z":0.5},"speed":0.1,"direction":1,"east_west":false},{"id":1500000,"position":{"x":0.5,"y":65.5,"z":0.5},"speed":0.1,"direction":1,"east_west":false}]}"#,
            r#"{"version":1,"next":1,"carts":[{"id":1500000,"position":{"x":0.5,"y":65.5,"z":0.5},"speed":99.0,"direction":1,"east_west":false}]}"#,
            r#"{"version":3,"next":0,"carts":[]}"#,
        ] {
            std::fs::write(&path, malformed).unwrap();
            assert!(Minecarts::load(&path, 10).is_err());
        }
        // TestDir owns cleanup; never remove a shared process-wide path.
    }

    #[test]
    fn ascending_east_connects_lower_and_upper_tracks() {
        let mut world = World::new();
        world.import_block(0, 64, 0, (27 << 4) | 9).unwrap();
        world.import_block(1, 64, 0, (27 << 4) | 10).unwrap();
        world.import_block(2, 65, 0, (27 << 4) | 9).unwrap();
        let at = PlayerPosition {
            x: 0.8,
            y: 64.5,
            z: 0.5,
        };
        let mut carts = Minecarts::default();
        carts.place(&world, at, 0, false).unwrap();
        let cart = carts.carts.get_mut(&FIRST_ID).unwrap();
        cart.speed = 0.34;
        cart.direction = 1;
        for tick in 1..7 {
            carts.tick(&world, tick);
        }
        let at = carts.carts[&FIRST_ID].position;
        assert!(at.x > 2.0, "cart failed to climb: {}", at.x);
        assert!(
            (at.y - 65.5).abs() < 0.05,
            "incorrect slope height: {}",
            at.y
        );
    }

    #[test]
    fn slope_rejects_unconnected_one_block_jump() {
        let mut world = World::new();
        world.import_block(0, 64, 0, (27 << 4) | 9).unwrap();
        world.import_block(1, 65, 0, (27 << 4) | 9).unwrap();
        let at = PlayerPosition {
            x: 0.85,
            y: 64.5,
            z: 0.5,
        };
        let mut carts = Minecarts::default();
        carts.place(&world, at, 0, false).unwrap();
        let cart = carts.carts.get_mut(&FIRST_ID).unwrap();
        cart.speed = 0.35;
        carts.tick(&world, 1);
        assert!(carts.carts[&FIRST_ID].position.x < 1.0);
        assert_eq!(carts.carts[&FIRST_ID].speed, 0.0);
    }

    #[test]
    fn minecart_stops_before_perpendicular_unconnected_track() {
        let mut world = World::new();
        world.import_block(0, 65, 0, (27 << 4) | 9).unwrap();
        world.import_block(1, 65, 0, (27 << 4) | 8).unwrap();
        let origin = PlayerPosition {
            x: 0.85,
            y: 65.5,
            z: 0.5,
        };
        let mut carts = Minecarts::default();
        carts.place(&world, origin, 0, false).unwrap();
        let cart = carts.carts.get_mut(&FIRST_ID).unwrap();
        cart.speed = 0.35;
        cart.direction = 1;
        carts.tick(&world, 1);
        assert!((carts.carts[&FIRST_ID].position.x - origin.x).abs() < f64::EPSILON);
        assert_eq!(carts.carts[&FIRST_ID].speed, 0.0);
    }

    #[test]
    fn colliding_minecarts_stop_before_overlapping() {
        let mut world = World::new();
        for x in 0..4 {
            // Keep the target cart parked on an ordinary rail; powered
            // rails accelerate even an unridden cart in this simulation.
            let rail = if x == 2 { (66 << 4) | 1 } else { (27 << 4) | 9 };
            world.import_block(x, 65, 0, rail).unwrap();
        }
        let mut carts = Minecarts::default();
        let left = PlayerPosition {
            x: 0.5,
            y: 65.5,
            z: 0.5,
        };
        let right = PlayerPosition {
            x: 2.5,
            y: 65.5,
            z: 0.5,
        };
        carts.place(&world, left, 0, false).unwrap();
        carts.place(&world, right, 0, false).unwrap();
        carts.carts.get_mut(&FIRST_ID).unwrap().speed = 0.4;
        // Powered rails may re-accelerate a blocked cart on later ticks;
        // the safety property is that the vehicles never overlap.
        for tick in 1..40 {
            carts.tick(&world, tick);
            let first = &carts.carts[&FIRST_ID];
            let other = &carts.carts[&(FIRST_ID + 1)];
            assert!(
                other.position.x - first.position.x >= 0.9,
                "overlapping carts after tick {tick}"
            );
        }
    }

    #[test]
    fn player_yaw_respects_east_west_and_north_south_tracks() {
        let mut world = World::new();
        world.import_block(0, 65, 0, (27 << 4) | 9).unwrap();
        world.import_block(0, 65, 1, (27 << 4) | 8).unwrap();
        let mut east_west = Minecarts::default();
        let at = PlayerPosition {
            x: 0.5,
            y: 65.5,
            z: 0.5,
        };
        east_west.place(&world, at, 0, false).unwrap();
        east_west.mount(FIRST_ID, 22, at).unwrap();
        assert!(east_west.control(22, 1.0, 90.0));
        assert_eq!(east_west.carts[&FIRST_ID].direction, -1);
        assert!(east_west.control(22, 1.0, 270.0));
        assert_eq!(east_west.carts[&FIRST_ID].direction, 1);

        let mut north_south = Minecarts::default();
        let at = PlayerPosition {
            x: 0.5,
            y: 65.5,
            z: 1.5,
        };
        north_south.place(&world, at, 0, false).unwrap();
        north_south.mount(FIRST_ID, 23, at).unwrap();
        assert!(north_south.control(23, 1.0, 0.0));
        assert_eq!(north_south.carts[&FIRST_ID].direction, 1);
        assert!(north_south.control(23, 1.0, 180.0));
        assert_eq!(north_south.carts[&FIRST_ID].direction, -1);
    }

    #[test]
    fn all_four_vanilla_curves_turn_at_the_center() {
        for (shape, incoming_x, outgoing_z) in [(6, 1, 1), (7, -1, 1), (8, -1, -1), (9, 1, -1)] {
            let mut world = World::new();
            world.import_block(0, 65, 0, (66 << 4) | shape).unwrap();
            world
                .import_block(incoming_x, 65, 0, (27 << 4) | 9)
                .unwrap();
            for distance in 1..=3 {
                world
                    .import_block(0, 65, outgoing_z * distance, (27 << 4) | 8)
                    .unwrap();
            }
            let origin = PlayerPosition {
                x: f64::from(incoming_x) + 0.5,
                y: 65.5,
                z: 0.5,
            };
            let mut carts = Minecarts::default();
            carts.place(&world, origin, 0, false).unwrap();
            let cart = carts.carts.get_mut(&FIRST_ID).unwrap();
            cart.speed = 0.4;
            cart.direction = -incoming_x as i8;
            for tick in 1..8 {
                carts.tick(&world, tick);
            }
            let result = &carts.carts[&FIRST_ID];
            assert!(
                (result.position.x - 0.5).abs() < 1e-6,
                "corner {shape} left its centerline: {:?}",
                result.position
            );
            assert!(
                (result.position.z - 0.5) * f64::from(outgoing_z) > 0.5,
                "corner {shape} did not turn: {:?}",
                result.position
            );
            assert_eq!(result.position.y, 65.5);
        }
    }

    #[test]
    fn curve_rejects_nonreciprocal_neighbor() {
        let mut world = World::new();
        world.import_block(-1, 65, 0, (27 << 4) | 9).unwrap();
        world.import_block(0, 65, 0, (66 << 4) | 6).unwrap(); // east and south, no west
        let at = PlayerPosition {
            x: -0.2,
            y: 65.5,
            z: 0.5,
        };
        let mut carts = Minecarts::default();
        carts.place(&world, at, 0, false).unwrap();
        let cart = carts.carts.get_mut(&FIRST_ID).unwrap();
        cart.speed = 0.35;
        cart.direction = 1;
        carts.tick(&world, 1);
        assert_eq!(carts.carts[&FIRST_ID].position.x, at.x);
        assert_eq!(carts.carts[&FIRST_ID].speed, 0.0);
    }

    #[test]
    fn minecart_placement_rejects_invalid_rail_shapes() {
        let at = PlayerPosition {
            x: 0.5,
            y: 65.5,
            z: 0.5,
        };
        let mut world = World::new();
        // Ordinary rails only have shapes 0..=9. Powered, detector and
        // activator rails only have shapes 0..=5 (bit 3 is their power flag).
        for (id, meta) in [
            (66u16, 10u16),
            (66, 15),
            (27, 6),
            (27, 7),
            (28, 6),
            (157, 7),
        ] {
            world.import_block(0, 65, 0, (id << 4) | meta).unwrap();
            let mut carts = Minecarts::default();
            assert!(!carts.can_place(&world, at), "invalid rail {id}:{meta}");
            assert!(
                carts.place(&world, at, 0, false).is_none(),
                "invalid rail {id}:{meta}"
            );
            assert!(carts.carts.is_empty());
        }
        // Preserve normal and curved rails, plus the valid power flag on
        // powered/detector/activator rails.
        for (id, meta) in [
            (66u16, 0u16),
            (66, 9),
            (27, 8),
            (27, 13),
            (28, 9),
            (157, 13),
        ] {
            world.import_block(0, 65, 0, (id << 4) | meta).unwrap();
            let mut carts = Minecarts::default();
            assert!(carts.can_place(&world, at), "valid rail {id}:{meta}");
            assert!(
                carts.place(&world, at, 0, false).is_some(),
                "valid rail {id}:{meta}"
            );
        }
    }

    #[test]
    fn only_ordinary_rails_support_curves() {
        assert!(rail_exits(66, 6).is_some());
        assert!(rail_exits(66, 9).is_some());
        assert!(rail_exits(27, 6).is_none());
        assert!(rail_exits(28, 7).is_none());
        assert!(rail_exits(157, 6).is_none());
    }

    #[test]
    fn minecart_mount_rejects_invalid_player_positions() {
        let mut world = World::new();
        world.import_block(0, 65, 0, (66 << 4) | 1).unwrap();
        let at = PlayerPosition {
            x: 0.5,
            y: 65.5,
            z: 0.5,
        };
        let mut carts = Minecarts::default();
        assert!(carts.place(&world, at, 0, false).is_some());
        for invalid in [
            PlayerPosition { x: f64::NAN, ..at },
            PlayerPosition {
                y: f64::INFINITY,
                ..at
            },
            PlayerPosition {
                z: f64::NEG_INFINITY,
                ..at
            },
            PlayerPosition {
                x: f64::from(crate::world::WORLD_LIMIT),
                ..at
            },
            PlayerPosition { y: 256.0, ..at },
        ] {
            assert!(carts.mount(FIRST_ID, 42, invalid).is_none());
            assert_eq!(carts.cart_for(42), None);
        }
        assert!(carts.mount(FIRST_ID, 42, at).is_some());
    }

    #[test]
    fn minecart_control_rejects_invalid_impulses_without_mutation() {
        let mut world = World::new();
        world.import_block(0, 65, 0, (66 << 4) | 1).unwrap();
        let at = PlayerPosition {
            x: 0.5,
            y: 65.5,
            z: 0.5,
        };
        let mut carts = Minecarts::default();
        assert!(carts.place(&world, at, 0, false).is_some());
        assert!(carts.mount(FIRST_ID, 42, at).is_some());
        let before = carts.carts[&FIRST_ID].clone();
        for (forward, heading) in [
            (f32::NAN, 90.0),
            (f32::INFINITY, 90.0),
            (f32::NEG_INFINITY, 90.0),
            (2.0, 90.0),
            (-2.0, 90.0),
            (f32::MAX, 90.0),
            (1.0, f32::NAN),
            (1.0, f32::INFINITY),
        ] {
            assert!(!carts.control(42, forward, heading));
            let after = &carts.carts[&FIRST_ID];
            assert_eq!(after.speed, before.speed);
            assert_eq!(after.direction, before.direction);
        }
        assert!(carts.control(42, 1.0, 270.0));
        assert!(carts.carts[&FIRST_ID].speed > before.speed);
    }

    #[test]
    fn minecart_mount_and_rail_bounds() {
        let mut world = World::new();
        world.import_block(0, 65, 0, 27 << 4 | 9).unwrap();
        world.import_block(1, 65, 0, 27 << 4 | 9).unwrap();
        let at = PlayerPosition {
            x: 0.5,
            y: 65.5,
            z: 0.5,
        };
        let mut carts = Minecarts::default();
        let packet = carts.place(&world, at, 0, false).unwrap();
        assert_eq!(packet.id, 0x0e);
        let mut data = packet.body.as_slice();
        assert_eq!(
            legacy_protocol::read_varint(&mut data).unwrap(),
            FIRST_ID as u32
        );
        assert_eq!(data[0], 10);
        let id = FIRST_ID;
        assert_eq!(carts.mount(id, 11, at).unwrap().id, 0x1b);
        assert!(carts.mount(id, 12, at).is_none());
        assert!(carts.control(11, 1.0, 90.0));
        for tick in 1..10 {
            carts.tick(&world, tick);
        }
        assert!(carts.rider_position(11).is_some());
        assert_eq!(carts.dismount(11).unwrap().id, 0x1b);
        assert!(carts.cart_for(11).is_none());
    }

    #[test]
    fn minecart_dismount_chooses_supported_clear_ground_and_preserves_mount_if_blocked() {
        let mut world = World::new();
        for x in -5..=5 {
            for z in -5..=5 {
                world.import_block(x, 63, z, 2 << 4).unwrap();
            }
        }
        world.import_block(0, 64, 0, 66 << 4).unwrap();
        let at = PlayerPosition {
            x: 0.5,
            y: 64.5,
            z: 0.5,
        };
        let mut carts = Minecarts::default();
        carts.place(&world, at, 0, false).unwrap();
        carts.mount(FIRST_ID, 11, at).unwrap();

        let safe = carts.safe_dismount_position(&world, 11).unwrap();
        assert_eq!(safe.y, 64.0);
        assert!(physics::supported(&world, &safe));
        assert!(!physics::collides(&world, &safe));
        assert!((safe.x - at.x).hypot(safe.z - at.z) >= 0.85);

        let mut enclosed = world.clone();
        for x in -4..=4 {
            for z in -4..=4 {
                if (x, z) == (0, 0) {
                    continue;
                }
                for y in 64..=66 {
                    enclosed.import_block(x, y, z, 1 << 4).unwrap();
                }
            }
        }
        assert!(carts.safe_dismount_position(&enclosed, 11).is_none());
        let restore = carts.rider_attachment(11).unwrap();
        assert_eq!(restore.id, 0x1b);
        assert_eq!(
            i32::from_be_bytes(restore.body[4..8].try_into().unwrap()),
            FIRST_ID
        );
        assert_eq!(carts.cart_for(11), Some(FIRST_ID));
    }

    /// Vanilla's station switch: the curved rail captures the cart unless an
    /// ACTIVE powered rail sits directly ahead in the direction of travel,
    /// which drags the cart straight through the corner. Unpowered, the cart
    /// takes the branch; powered, it never leaves the straight line.
    #[test]
    fn active_powered_rail_ahead_overrides_a_corner() {
        for (power_bit, expect_straight) in [(0u16, false), (8u16, true)] {
            let mut world = World::new();
            // Approach west->corner(7: south+west exits)->straight ahead.
            world.import_block(-1, 65, 0, (66 << 4) | 1).unwrap();
            world.import_block(0, 65, 0, (66 << 4) | 7).unwrap();
            world
                .import_block(1, 65, 0, (27 << 4) | 1 | power_bit)
                .unwrap();
            world
                .import_block(2, 65, 0, (27 << 4) | 1 | power_bit)
                .unwrap();
            // The southern branch, only meaningful in the unpowered case.
            world.import_block(0, 65, 1, 66 << 4).unwrap();
            world.import_block(0, 65, 2, 66 << 4).unwrap();
            let origin = PlayerPosition {
                x: -0.5,
                y: 65.5,
                z: 0.5,
            };
            let mut carts = Minecarts::default();
            carts.place(&world, origin, 0, false).unwrap();
            let cart = carts.carts.get_mut(&FIRST_ID).unwrap();
            cart.speed = 0.4;
            cart.direction = 1;
            for tick in 1..=10 {
                carts.tick(&world, tick);
            }
            let result = &carts.carts[&FIRST_ID];
            if expect_straight {
                assert!(
                    result.position.x > 1.5,
                    "active powered rail must pull the cart straight: {:?}",
                    result.position
                );
                assert_eq!(result.position.z, 0.5, "straight switch drifted laterally");
            } else {
                assert!(
                    (result.position.x - 0.5).abs() < 1e-6,
                    "unpowered switch must turn at the corner center: {:?}",
                    result.position
                );
                assert!(
                    result.position.z > 1.5,
                    "unpowered switch must take the branch: {:?}",
                    result.position
                );
            }
        }
    }

    /// Equal-mass momentum exchange: a runner hitting a parked cart on the
    /// same rail axis launches it and stops itself; the gap never collapses.
    #[test]
    fn running_cart_launches_a_parked_one_on_the_same_axis() {
        let mut world = World::new();
        for x in 0..8 {
            world.import_block(x, 65, 0, (66 << 4) | 1).unwrap();
        }
        let mut carts = Minecarts::default();
        carts
            .place(
                &world,
                PlayerPosition {
                    x: 0.5,
                    y: 65.5,
                    z: 0.5,
                },
                0,
                false,
            )
            .unwrap();
        carts
            .place(
                &world,
                PlayerPosition {
                    x: 1.7,
                    y: 65.5,
                    z: 0.5,
                },
                0,
                false,
            )
            .unwrap();
        carts.carts.get_mut(&FIRST_ID).unwrap().speed = 0.4;
        let parked = FIRST_ID + 1;
        let mut previous_gap = 1.2;
        for tick in 1..=10 {
            carts.tick(&world, tick);
            let runner = &carts.carts[&FIRST_ID];
            let target = &carts.carts[&parked];
            let gap = target.position.x - runner.position.x;
            assert!(gap >= 0.9 - 1e-9, "carts overlapped after tick {tick}");
            if tick >= 3 {
                assert!(
                    target.position.x > 1.7,
                    "parked cart was never launched: {:?}",
                    target.position
                );
                assert!(gap >= previous_gap - 1e-9 || target.speed > runner.speed);
            }
            previous_gap = gap;
        }
        assert!(
            carts.carts[&FIRST_ID].position.x < 1.5,
            "runner kept rolling past the collision point"
        );
    }

    /// Track C4x (docs/68): the Anvil snapshot path keeps identifiers
    /// verbatim (chest contents included), advances `next` past the highest
    /// imported id so a live placement can never reuse one, and refuses
    /// duplicate or contract-breaking rows before anything is kept.
    #[test]
    fn snapshot_import_preserves_ids_and_blocks_next_collision() {
        let mut world = World::new();
        for x in 0..8 {
            world.import_block(x, 65, 0, (66 << 4) | 1).unwrap();
        }
        let mut carts = Minecarts::default();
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
        let mut slots = vec![None; CART_SLOTS];
        slots[5] = Some(Stack {
            id: 264,
            count: 2,
            damage: 0,
            nbt: None,
        });
        assert!(carts.set_slots(FIRST_ID, &slots));
        carts.carts.get_mut(&(FIRST_ID + 1)).unwrap().speed = 0.3;
        let rows = carts.rows().unwrap();
        let mut restored = Minecarts::from_snapshot(&rows).unwrap();
        assert_eq!(
            restored.rows().unwrap(),
            rows,
            "the registry must re-serialize the imported rows verbatim"
        );
        assert_eq!(
            restored.slots(FIRST_ID).unwrap(),
            slots,
            "chest contents must come back through the snapshot path"
        );
        assert_eq!(restored.next, 2);
        assert_eq!(restored.next_cart_id(), Some(FIRST_ID + 2));
        // A later live placement continues above the imported ids.
        restored
            .place(
                &world,
                PlayerPosition {
                    x: 7.5,
                    y: 65.5,
                    z: 0.5,
                },
                0,
                false,
            )
            .unwrap();
        assert!(restored.carts.contains_key(&(FIRST_ID + 2)));
        // Duplicate rows are refused whole.
        let mut doubled = rows.clone();
        doubled.push(rows[0].clone());
        assert!(Minecarts::from_snapshot(&doubled).is_err());
        // So is a rideable row smuggling container slots.
        let mut smuggled = rows.clone();
        smuggled[1].contents = vec![None; CART_SLOTS];
        assert!(Minecarts::from_snapshot(&smuggled).is_err());
        // An empty snapshot yields an empty registry.
        assert!(Minecarts::from_snapshot(&[]).unwrap().carts.is_empty());
    }
}
