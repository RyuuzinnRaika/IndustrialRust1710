//! Bounded, server-authoritative Minecraft 1.7.10 boats (object type 1).
//! Player session owns movement/consumption; client steering never supplies entity IDs.
//! Track C4x (docs/68) additionally projects the persisted registry through
//! this server's Anvil snapshot `Entities` lists.
use crate::multiplayer::{self, Event};
use crate::player::PlayerPosition;
use crate::world::World;
use legacy_protocol::write_varint;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

const FIRST_ID: i32 = 1_400_000;
pub(crate) const LIMIT: usize = 64;
const SAVE_VERSION: u8 = 1;
const MAX_SAVE_BYTES: u64 = 128 * 1024;
// Vanilla 1.7.10 boat bounding box: 1.5 blocks across and 0.6 high.
// The placement clearance is a separate rule, not a collision dimension.
const HULL_WIDTH: f64 = 1.5;
const HULL_HEIGHT: f64 = 0.6_f32 as f64;

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message)
}

#[derive(Clone, Debug)]
struct Boat {
    id: i32,
    position: PlayerPosition,
    velocity: [f64; 2],
    heading: f32,
    rider: Option<i32>,
    forward: f32,
    strafe: f32,
    last_tick: u64,
}
// These are disposable per-tick coordinates; persistent and wire formats do not change.
#[derive(Clone, Copy)]
struct BoatStep {
    center: [f64; 2],
    y: f64,
    delta: [f64; 2],
    remaining: u64,
    stopped: bool,
}

fn water_at(world: &World, p: PlayerPosition) -> bool {
    p.is_valid()
        && matches!(
            world.get(
                p.x.floor() as i32,
                (p.y - 0.25).floor() as i32,
                p.z.floor() as i32
            ) >> 4,
            8 | 9
        )
}

impl BoatStep {
    fn for_tick(boat: &Boat, now: u64) -> Self {
        Self {
            center: [boat.position.x, boat.position.z],
            y: boat.position.y,
            delta: [0.0; 2],
            remaining: now.saturating_sub(boat.last_tick).min(20),
            stopped: false,
        }
    }

    fn position(self, delta: [f64; 2]) -> PlayerPosition {
        PlayerPosition {
            x: self.center[0] + delta[0],
            y: self.y,
            z: self.center[1] + delta[1],
        }
    }

    fn moves(self, age: u64) -> bool {
        self.remaining >= age && !self.stopped
    }
}

fn clip_boat_axis(steps: &[BoatStep], motion: &mut [[f64; 2]], axis: usize) {
    // Same-time positions in both directions; use the resolved X positions
    // when testing Z. No pair may consume gap already reserved for its peer.
    for (i, a) in steps.iter().enumerate() {
        for (j, b) in steps.iter().enumerate().skip(i + 1) {
            if (a.y - b.y).abs() >= HULL_HEIGHT {
                continue;
            }
            let other = 1 - axis;
            let offset = if axis == 1 {
                (a.center[other] + motion[i][other]) - (b.center[other] + motion[j][other])
            } else {
                a.center[other] - b.center[other]
            };
            if offset.abs() >= HULL_WIDTH {
                continue;
            }
            let separation = b.center[axis] - a.center[axis];
            if separation == 0.0 {
                // A legacy overlapping save may still separate along this axis.
                continue;
            }
            let (left, right) = if separation > 0.0 { (i, j) } else { (j, i) };
            let gap = (separation.abs() - HULL_WIDTH).max(0.0);
            let a_toward = steps[left].delta[axis].max(0.0);
            let b_toward = (-steps[right].delta[axis]).max(0.0);
            if a_toward + b_toward > gap {
                // Give each hull an equal share of the gap unless the peer
                // needs less. Do not rely on a peer moving out of the way.
                let a_room = (gap * 0.5).max(gap - b_toward);
                let b_room = (gap * 0.5).max(gap - a_toward);
                motion[left][axis] = motion[left][axis].min(a_room);
                motion[right][axis] = motion[right][axis].max(-b_room);
            }
        }
    }
}

impl Boat {
    fn spawn(&self) -> Event {
        let mut body = Vec::new();
        write_varint(self.id as u32, &mut body);
        body.push(1); // Protocol 5 Spawn Object: boat
        for value in [self.position.x, self.position.y, self.position.z] {
            body.extend_from_slice(&((value * 32.0).floor() as i32).to_be_bytes());
        }
        body.extend_from_slice(&[0, 0]); // pitch / yaw
        body.extend_from_slice(&0i32.to_be_bytes()); // object data: no velocity
        Event { id: 0x0e, body }
    }
}

pub fn attachment(entity: i32, mount: i32) -> Event {
    let mut body = Vec::with_capacity(9);
    body.extend_from_slice(&entity.to_be_bytes());
    body.extend_from_slice(&mount.to_be_bytes()); // -1 = dismount
    body.push(0); // false: riding, not a leash
    Event { id: 0x1b, body }
}

#[derive(Clone, Default)]
pub struct Boats {
    next: i32,
    active: BTreeMap<i32, Boat>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BoatSave {
    version: u8,
    next: i32,
    boats: Vec<StoredBoat>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StoredBoat {
    pub(crate) id: i32,
    pub(crate) position: PlayerPosition,
    pub(crate) velocity: [f64; 2],
    pub(crate) heading: f32,
}
impl StoredBoat {
    /// Row contract shared by the snapshot validator below and the Anvil
    /// snapshot decoder (docs/68): one stored boat is exactly what the
    /// registry refuses to persist otherwise (the caller separately owns
    /// the `next`-derived id ceiling and the id ordering).
    pub(crate) fn valid(&self) -> bool {
        self.id >= FIRST_ID
            && self.position.is_valid()
            && self
                .velocity
                .iter()
                .all(|v| v.is_finite() && v.abs() <= 0.35)
            && self.heading.is_finite()
            && (0.0..360.0).contains(&self.heading)
    }
}
impl Boats {
    pub fn location(world_path: &Path) -> PathBuf {
        world_path.with_extension("boats.json")
    }

    /// Validated persisted rows for the Anvil snapshot exporter (docs/68).
    /// Runs the same `stored_snapshot` validation the save path uses.
    pub(crate) fn rows(&self) -> io::Result<Vec<StoredBoat>> {
        Ok(self.stored_snapshot()?.boats)
    }

    /// Track C4x (docs/68): rebuild the registry from rows decoded out of
    /// this server's own Anvil snapshot. Ids are kept verbatim and `next`
    /// advances past the highest id, so a live placement can never reuse an
    /// imported identifier; the store's full snapshot validation (ordering,
    /// row contract, capacity) runs before anything is returned. Riders are
    /// session-local and, exactly like `load`, never survive.
    pub(crate) fn from_snapshot(rows: &[StoredBoat]) -> io::Result<Self> {
        let mut active = BTreeMap::new();
        for row in rows {
            if active
                .insert(
                    row.id,
                    Boat {
                        id: row.id,
                        position: row.position,
                        velocity: row.velocity,
                        heading: row.heading,
                        rider: None,
                        forward: 0.0,
                        strafe: 0.0,
                        last_tick: 0,
                    },
                )
                .is_some()
            {
                return Err(invalid("duplicate snapshot boat id"));
            }
        }
        let next = match active.keys().next_back() {
            Some(&highest) => (highest - FIRST_ID)
                .checked_add(1)
                .ok_or_else(|| invalid("boat identifier overflow"))?,
            None => 0,
        };
        let state = Self { next, active };
        state.stored_snapshot()?;
        Ok(state)
    }

    fn stored_snapshot(&self) -> io::Result<BoatSave> {
        if self.active.len() > LIMIT || self.next < 0 || FIRST_ID.checked_add(self.next).is_none() {
            return Err(invalid("boat registry exceeds bounds"));
        }
        let snapshot = BoatSave {
            version: SAVE_VERSION,
            next: self.next,
            boats: self
                .active
                .values()
                .map(|boat| StoredBoat {
                    id: boat.id,
                    position: boat.position,
                    velocity: boat.velocity,
                    heading: boat.heading,
                })
                .collect(),
        };
        Self::validate_snapshot(&snapshot)?;
        Ok(snapshot)
    }

    fn validate_snapshot(snapshot: &BoatSave) -> io::Result<()> {
        if snapshot.version != SAVE_VERSION || snapshot.next < 0 || snapshot.boats.len() > LIMIT {
            return Err(invalid("invalid boat snapshot metadata"));
        }
        let next = FIRST_ID
            .checked_add(snapshot.next)
            .ok_or_else(|| invalid("boat identifier overflow"))?;
        let mut previous = FIRST_ID - 1;
        for boat in &snapshot.boats {
            if boat.id <= previous || boat.id >= next || !boat.valid() {
                return Err(invalid("invalid or duplicate saved boat"));
            }
            previous = boat.id;
        }
        Ok(())
    }

    pub fn encoded(&self) -> io::Result<Vec<u8>> {
        let bytes = serde_json::to_vec(&self.stored_snapshot()?)
            .map_err(|_| invalid("encode boat snapshot"))?;
        if bytes.len() as u64 > MAX_SAVE_BYTES {
            return Err(invalid("boat snapshot is too large"));
        }
        Ok(bytes)
    }

    /// Loads permanent boat state while intentionally dropping session-local riders.
    pub fn load(path: &Path, tick: u64) -> io::Result<Self> {
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error),
        };
        if !metadata.file_type().is_file() || metadata.len() > MAX_SAVE_BYTES {
            return Err(invalid("boat save file type or size invalid"));
        }
        let bytes = fs::read(path)?;
        if bytes.len() as u64 > MAX_SAVE_BYTES {
            return Err(invalid("boat save file grew beyond size cap"));
        }
        let snapshot: BoatSave =
            serde_json::from_slice(&bytes).map_err(|_| invalid("invalid boat snapshot JSON"))?;
        Self::validate_snapshot(&snapshot)?;
        let active = snapshot
            .boats
            .into_iter()
            .map(|saved| {
                (
                    saved.id,
                    Boat {
                        id: saved.id,
                        position: saved.position,
                        velocity: saved.velocity,
                        heading: saved.heading,
                        rider: None,
                        forward: 0.0,
                        strafe: 0.0,
                        last_tick: tick,
                    },
                )
            })
            .collect();
        Ok(Self {
            next: snapshot.next,
            active,
        })
    }

    pub fn can_place(&self, world: &World, at: PlayerPosition) -> bool {
        self.active.len() < LIMIT
            && self.next.checked_add(FIRST_ID).is_some()
            && at.is_valid()
            && Self::floats_on_water(world, at)
            && self
                .active
                .values()
                .all(|b| (b.position.x - at.x).hypot(b.position.z - at.z) > 1.4)
    }
    /// True when the boat position floats on a water cell of the given
    /// world. The Anvil importer re-checks every restored row against the
    /// blocks it actually wrote (docs/68).
    pub(crate) fn floats_on_water(world: &World, position: PlayerPosition) -> bool {
        matches!(
            world.get(
                position.x.floor() as i32,
                (position.y - 0.25).floor() as i32,
                position.z.floor() as i32,
            ) >> 4,
            8 | 9
        )
    }
    pub fn place(&mut self, world: &World, at: PlayerPosition, tick: u64) -> Option<Event> {
        if !self.can_place(world, at) {
            return None;
        }
        let id = FIRST_ID.checked_add(self.next)?;
        self.next = self.next.checked_add(1)?;
        let boat = Boat {
            id,
            position: at,
            velocity: [0.0, 0.0],
            heading: 0.0,
            rider: None,
            forward: 0.0,
            strafe: 0.0,
            last_tick: tick,
        };
        let spawn = boat.spawn();
        self.active.insert(id, boat);
        Some(spawn)
    }
    pub fn mount(&mut self, boat: i32, rider: i32, player: PlayerPosition) -> Option<Event> {
        if self.active.values().any(|b| b.rider == Some(rider)) {
            return None;
        }
        let entry = self.active.get_mut(&boat)?;
        if entry.rider.is_some()
            || (entry.position.x - player.x).hypot(entry.position.z - player.z) > 4.0
            || (entry.position.y - player.y).abs() > 3.0
        {
            return None;
        }
        entry.rider = Some(rider);
        Some(attachment(rider, boat))
    }
    pub fn boat_for(&self, rider: i32) -> Option<i32> {
        self.active
            .values()
            .find(|b| b.rider == Some(rider))
            .map(|b| b.id)
    }
    pub fn rider_position(&self, rider: i32) -> Option<PlayerPosition> {
        self.active
            .values()
            .find(|b| b.rider == Some(rider))
            .map(|b| PlayerPosition {
                y: (b.position.y + 0.3).min(255.9),
                ..b.position
            })
    }
    pub fn control(&mut self, rider: i32, strafe: f32, forward: f32, heading: f32) -> bool {
        if !strafe.is_finite() || !forward.is_finite() || !heading.is_finite() {
            return false;
        }
        let Some(boat) = self.active.values_mut().find(|b| b.rider == Some(rider)) else {
            return false;
        };
        boat.strafe = strafe.clamp(-1.0, 1.0);
        boat.forward = forward.clamp(-1.0, 1.0);
        boat.heading = heading.rem_euclid(360.0);
        true
    }
    pub fn dismount(&mut self, rider: i32) -> Option<Event> {
        let boat = self.active.values_mut().find(|b| b.rider == Some(rider))?;
        boat.rider = None;
        boat.forward = 0.0;
        boat.strafe = 0.0;
        Some(attachment(rider, -1))
    }
    pub fn break_boat(
        &mut self,
        id: i32,
        player: PlayerPosition,
    ) -> Option<(Vec<Event>, PlayerPosition)> {
        let boat = self.active.get(&id)?;
        if (boat.position.x - player.x).hypot(boat.position.z - player.z) > 5.0 {
            return None;
        }
        let boat = self.active.remove(&id)?;
        let mut events = Vec::new();
        if let Some(rider) = boat.rider {
            events.push(attachment(rider, -1));
        }
        events.push(multiplayer::destroy(id));
        Some((events, boat.position))
    }
    /// Advances each boat at most once per server tick, independent of client packet rate.
    /// Only a valid water column can propel a boat; solid obstacles stop its motion.
    pub fn tick(&mut self, world: &World, now: u64) -> Vec<(PlayerPosition, Event)> {
        let mut steps: Vec<_> = self
            .active
            .values()
            .map(|boat| BoatStep::for_tick(boat, now))
            .collect();
        let max_steps = steps.iter().map(|step| step.remaining).max().unwrap_or(0);
        if max_steps == 0 {
            return Vec::new();
        }
        let mut motions = vec![[0.0; 2]; steps.len()];
        // Simulate the same age before considering a later step for any boat.
        for age in (1..=max_steps).rev() {
            for (step, boat) in steps.iter_mut().zip(self.active.values_mut()) {
                step.delta = [0.0; 2];
                if !step.moves(age) {
                    continue;
                }
                let rad = (boat.heading as f64).to_radians();
                let (sin, cos) = (rad.sin(), rad.cos());
                let forward = f64::from(boat.forward);
                let strafe = f64::from(boat.strafe);
                step.delta = [
                    (boat.velocity[0] * 0.84 + (-sin * forward + cos * strafe) * 0.035)
                        .clamp(-0.35, 0.35),
                    (boat.velocity[1] * 0.84 + (cos * forward + sin * strafe) * 0.035)
                        .clamp(-0.35, 0.35),
                ];
                if !water_at(world, step.position(step.delta)) {
                    step.stopped = true;
                    step.delta = [0.0; 2];
                    boat.velocity = [0.0; 2];
                }
            }
            loop {
                for (motion, step) in motions.iter_mut().zip(&steps) {
                    *motion = step.delta;
                }
                clip_boat_axis(&steps, &mut motions, 0);
                clip_boat_axis(&steps, &mut motions, 1);
                // Clipping a diagonal can change the destination cell. Park
                // that hull if the new cell is dry, and resolve again with its
                // stationary bounding box. Every retry stops at least one hull.
                let mut retry = false;
                for ((step, motion), boat) in
                    steps.iter_mut().zip(&motions).zip(self.active.values_mut())
                {
                    if *motion != step.delta && !water_at(world, step.position(*motion)) {
                        step.stopped = true;
                        step.delta = [0.0; 2];
                        boat.velocity = [0.0; 2];
                        retry = true;
                    }
                }
                if !retry {
                    break;
                }
            }
            for ((step, motion), boat) in
                steps.iter_mut().zip(&motions).zip(self.active.values_mut())
            {
                if step.moves(age) {
                    boat.position = step.position(*motion);
                    step.center = [boat.position.x, boat.position.z];
                    boat.velocity = std::array::from_fn(|axis| {
                        if motion[axis] == step.delta[axis] {
                            motion[axis]
                        } else {
                            0.0
                        }
                    });
                }
            }
        }
        self.active
            .values_mut()
            .zip(steps)
            .filter(|(_, step)| step.remaining != 0)
            .map(|(boat, _)| {
                boat.last_tick = now;
                (
                    boat.position,
                    multiplayer::teleport(boat.id, &boat.position, boat.heading, 0.0),
                )
            })
            .collect()
    }
    pub fn snapshot(&self, observer: PlayerPosition) -> Vec<Event> {
        let mut events = Vec::new();
        for boat in self
            .active
            .values()
            .filter(|b| multiplayer::visible(&observer, &b.position))
        {
            events.push(boat.spawn());
            if let Some(rider) = boat.rider {
                events.push(attachment(rider, boat.id));
            }
        }
        events
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn boat_spawn_mount_and_bounded_controls() {
        let world = World::new();
        let at = PlayerPosition {
            x: 0.5,
            y: 65.25,
            z: 0.5,
        };
        // A flat world may not contain water: invalid boat placements remain rejected.
        assert!(!Boats::default().can_place(&world, at));
        let mut boats = Boats::default();
        assert!(boats.mount(FIRST_ID, 2, at).is_none());
        assert!(!boats.control(2, f32::NAN, 0.0, 0.0));
        assert!(world.get(0, 65, 0) != 8 << 4 || !boats.can_place(&world, at));
        assert_eq!(attachment(2, 5).body.len(), 9);
    }

    /// NEXT-024 / #1007: the mount registry must hold exactly one rider
    /// link. Double-mounting the same boat or a second boat while seated is
    /// rejected, a dismount yields one detach (-1) and clears the link so a
    /// later mount succeeds again — the water-surface foot switch can never
    /// leave a phantom double mount behind.
    #[test]
    fn next024_dismount_releases_rider_and_double_mount_stays_rejected() {
        let root = std::env::temp_dir().join(format!("ir1710-boat-n024-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let world_path = root.join("flat.irw");
        let mut world = World::new();
        world
            .update_and_save(&world_path, 0, 64, 0, 8 << 4)
            .unwrap();
        world
            .update_and_save(&world_path, 3, 64, 0, 8 << 4)
            .unwrap();
        let position = PlayerPosition {
            x: 0.5,
            y: 64.45,
            z: 0.5,
        };
        let mut boats = Boats::default();
        let spawn = boats.place(&world, position, 1).unwrap();
        let mut spawn_body = spawn.body.as_slice();
        let first = i32::try_from(legacy_protocol::read_varint(&mut spawn_body).unwrap()).unwrap();
        let second_spawn = boats
            .place(&world, PlayerPosition { x: 3.5, ..position }, 1)
            .unwrap();
        let mut second_body = second_spawn.body.as_slice();
        let second =
            i32::try_from(legacy_protocol::read_varint(&mut second_body).unwrap()).unwrap();

        assert!(boats.mount(first, 17, position).is_some());
        assert_eq!(boats.boat_for(17), Some(first));
        let rider = boats.rider_position(17).unwrap();
        assert_eq!((rider.x, rider.z), (0.5, 0.5));
        assert!(rider.y > position.y, "rider rides above the deck");

        // Double mount: the seated rider cannot take either boat again.
        assert!(boats.mount(first, 17, position).is_none());
        assert!(boats.mount(second, 17, position).is_none());
        assert_eq!(boats.boat_for(17), Some(first));

        // One detach event, link cleared, repeat dismounts are silent.
        let detach = boats.dismount(17).unwrap();
        assert_eq!(detach.id, 0x1b);
        assert_eq!(&detach.body[4..8], &(-1i32).to_be_bytes());
        assert_eq!(boats.boat_for(17), None);
        assert!(boats.rider_position(17).is_none());
        assert!(boats.dismount(17).is_none());

        // After the clean dismount the same rider may board again — and
        // the fresh mount is still exclusive.
        assert!(boats.mount(first, 17, position).is_some());
        assert!(boats.mount(second, 17, position).is_none());
        fs::remove_dir_all(root).unwrap();
    }

    /// NEXT-029 / #1012: driving a boat into the shore — slowly or at full
    /// throttle — must never tunnel into land, teleport the hull, break the
    /// boat or drop anything. Each 20 Hz step re-samples the cell directly
    /// under the hull; the first step that would leave the water column is
    /// rejected, so the reported positions stay within one bounded physics
    /// hop of each other and the hull parks at the last water cell. The tick
    /// only ever publishes teleports (id 0x18), never a destroy (0x13) or an
    /// item spawn, and the boat is still intact afterwards. Breaking it drops
    /// exactly once: a second break finds no boat and is silent.
    fn next029_dock_holds_at_shore_without_break_or_teleport(speed: f32, start: f64) {
        let root = std::env::temp_dir().join(format!(
            "ir1710-boat-n029-{}-{}-{}",
            std::process::id(),
            speed,
            start
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let world_path = root.join("flat.irw");
        let mut world = World::new();
        // A four-cell water channel; the shore (dry air) begins at x = 4.
        for x in 0..=3 {
            world
                .update_and_save(&world_path, x, 64, 0, 8 << 4)
                .unwrap();
        }
        assert_eq!(world.get(4, 64, 0) >> 4, 0, "shore cell must be dry");

        let at = PlayerPosition {
            x: start,
            y: 64.45,
            z: 0.5,
        };
        let mut boats = Boats::default();
        let spawn = boats.place(&world, at, 0).unwrap();
        let mut body = spawn.body.as_slice();
        let id = i32::try_from(legacy_protocol::read_varint(&mut body).unwrap()).unwrap();
        assert!(boats.mount(id, 5, at).is_some());

        // Heading 270° drives the hull toward +x, straight at the shore.
        boats.control(5, 0.0, speed, 270.0);
        let mut previous = at;
        for tick in 1..=120 {
            let events = boats.tick(&world, tick);
            for (pos, event) in &events {
                assert_eq!(
                    event.id, 0x18,
                    "docking must never emit a destroy/drop event: {event:?}"
                );
                // No unnatural jump: every report is one bounded step away.
                let hop = (pos.x - previous.x).hypot(pos.z - previous.z);
                assert!(
                    hop <= 0.36,
                    "hull teleported by {hop}: {previous:?} -> {pos:?}"
                );
                previous = *pos;
                let cell = (
                    pos.x.floor() as i32,
                    (pos.y - 0.25).floor() as i32,
                    pos.z.floor() as i32,
                );
                assert!(
                    matches!(world.get(cell.0, cell.1, cell.2) >> 4, 8 | 9),
                    "hull left the water column during docking at {pos:?}"
                );
            }
        }

        // It reached the shore and parked inside the last water cell — never
        // inside the dry one — and full throttle keeps it pinned there.
        let docked = previous;
        assert!(
            docked.x >= 3.5 && docked.x < 4.0,
            "expected to dock at the shore edge, got {docked:?}"
        );
        for tick in 121..=135 {
            for (pos, _) in &boats.tick(&world, tick) {
                assert!(
                    pos.x < 4.0 && (pos.x - docked.x).abs() < 1e-9,
                    "docked boat slid or teleported to {pos:?} at tick {tick}"
                );
            }
        }

        // Docking never damaged the boat: the rider is still seated.
        assert_eq!(boats.boat_for(5), Some(id), "docking broke the boat");

        // Breaking the parked boat yields one detach + one destroy; the very
        // next break finds nothing, so no second drop can follow.
        let (events, drop_at) = boats.break_boat(id, docked).unwrap();
        assert_eq!(drop_at, docked);
        assert!(events.iter().any(|e| e.id == 0x1b), "rider detach missing");
        assert!(events.iter().any(|e| e.id == 0x13), "destroy event missing");
        assert!(
            boats.break_boat(id, docked).is_none(),
            "duplicate break must be silent"
        );
        assert_eq!(boats.boat_for(5), None);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn next029_full_speed_dock_never_breaks_teleports_or_drops() {
        next029_dock_holds_at_shore_without_break_or_teleport(1.0, 0.5);
    }

    #[test]
    fn next029_low_speed_dock_never_breaks_teleports_or_drops() {
        next029_dock_holds_at_shore_without_break_or_teleport(0.2, 3.0);
    }

    /// NEXT-086 / #1069: approach another occupied boat in an open channel,
    /// and make sure the close encounter never creates a third hull or
    /// issues premature destruction. This does not specify contact physics.
    #[test]
    fn next086_close_boats_keep_two_ids_and_only_break_once() {
        fn spawned_id(event: &Event) -> i32 {
            assert_eq!(event.id, 0x0e);
            let mut body = event.body.as_slice();
            let id = legacy_protocol::read_varint(&mut body).unwrap() as i32;
            assert_eq!(body[0], 1, "boat object type");
            id
        }

        let mut world = World::new();
        for x in 0..=7 {
            world.import_block(x, 64, 0, 8 << 4).unwrap();
        }
        let left = PlayerPosition {
            x: 2.5,
            y: 64.45,
            z: 0.5,
        };
        let right = PlayerPosition { x: 5.5, ..left };
        let mut boats = Boats::default();
        let a = spawned_id(&boats.place(&world, left, 0).unwrap());
        let b = spawned_id(&boats.place(&world, right, 0).unwrap());
        assert_ne!(a, b);
        assert!(boats.mount(a, 17, left).is_some());
        assert!(boats.mount(b, 18, right).is_some());
        assert!(boats.control(17, 0.0, 1.0, 270.0));
        assert!(boats.control(18, 0.0, 1.0, 90.0));

        let mut encountered = false;
        for tick in 1..=30 {
            let events = boats.tick(&world, tick);
            assert_eq!(events.len(), 2, "tick {tick}");
            for (expected, (_, event)) in [a, b].into_iter().zip(events.iter()) {
                assert_eq!(event.id, 0x18, "unexpected lifecycle event at tick {tick}");
                assert_eq!(&event.body[..4], &expected.to_be_bytes(), "tick {tick}");
            }
            let gap = (events[0].0.x - events[1].0.x).abs();
            encountered |= gap <= 1.6;
            assert_eq!(boats.boat_for(17), Some(a));
            assert_eq!(boats.boat_for(18), Some(b));
        }
        assert!(encountered, "boats never got close enough");
        assert_eq!(boats.next, 2, "encounter must not allocate a new boat");
        let observer = PlayerPosition { x: 4.0, ..left };
        let visible: Vec<_> = boats
            .snapshot(observer)
            .into_iter()
            .filter(|event| event.id == 0x0e)
            .map(|event| spawned_id(&event))
            .collect();
        assert_eq!(visible, [a, b]);
        let (broken, _) = boats.break_boat(a, observer).unwrap();
        assert_eq!(broken.len(), 2);
        assert_eq!(broken[0].id, 0x1b);
        assert_eq!(broken[0].body[..8], attachment(17, -1).body[..8]);
        assert_eq!(broken[1].id, 0x13);
        assert_eq!(&broken[1].body[1..5], &a.to_be_bytes());
        assert!(boats.break_boat(a, observer).is_none());
        assert_eq!(boats.boat_for(17), None);
        assert_eq!(boats.boat_for(18), Some(b));
        assert_eq!(spawned_id(&boats.snapshot(observer)[0]), b);
    }

    // Compare physical sides, not allocation order. Endpoint equality here
    // is a scheduling guard, not proof of contact or absence of tunneling.
    #[test]
    fn next086_open_water_order_and_catch_up_equivalence() {
        fn run(reverse_ids: bool, batched: bool, other_lane: bool) -> [PlayerPosition; 2] {
            let mut world = World::new();
            for z in [0, 8] {
                for x in 0..=9 {
                    world.import_block(x, 64, z, 8 << 4).unwrap();
                }
            }
            let left = PlayerPosition {
                x: 3.5,
                y: 64.45,
                z: 0.5,
            };
            let right = PlayerPosition {
                x: 6.5,
                z: if other_lane { 8.5 } else { 0.5 },
                ..left
            };
            let mut boats = Boats::default();
            let mut by_side = [0, 0];
            for side in if reverse_ids { [1, 0] } else { [0, 1] } {
                let start = [left, right][side];
                let event = boats.place(&world, start, 0).unwrap();
                let id = legacy_protocol::read_varint(&mut event.body.as_slice()).unwrap() as i32;
                by_side[side] = id;
                let rider = 17 + side as i32;
                assert!(boats.mount(id, rider, start).is_some());
                assert!(boats.control(rider, 0.0, 1.0, [270.0, 90.0][side]));
            }
            if batched {
                boats.tick(&world, 20);
            } else {
                for tick in 1..=20 {
                    boats.tick(&world, tick);
                }
            }
            let positions = by_side.map(|id| boats.active[&id].position);
            if !other_lane {
                let gap = positions[1].x - positions[0].x;
                assert!(
                    (gap - HULL_WIDTH).abs() < 1e-9,
                    "expected contact, got {gap}"
                );
            } else {
                assert!(positions[0].x > left.x + 1.0);
                assert!(positions[1].x < right.x - 1.0);
            }
            positions
        }

        for other_lane in [false, true] {
            let expected = run(false, false, other_lane);
            for (reverse, batched) in [(true, false), (false, true), (true, true)] {
                assert_eq!(
                    run(reverse, batched, other_lane),
                    expected,
                    "lane={other_lane}, reverse={reverse}, batched={batched}"
                );
            }
        }
    }

    #[test]
    fn contact_caps_three_boats_without_relying_on_a_peer_to_move() {
        fn simulate(layout: [usize; 3]) -> [[f64; 2]; 3] {
            let steps = layout.map(|i| BoatStep {
                center: [[0.0, 0.0], [1.6, 0.0], [3.2, 0.0]][i],
                y: 64.45,
                delta: [[0.30, 0.0], [0.35, 0.0], [-0.35, 0.0]][i],
                remaining: 1,
                stopped: false,
            });
            let mut motion = steps.map(|step| step.delta);
            clip_boat_axis(&steps, &mut motion, 0);
            clip_boat_axis(&steps, &mut motion, 1);
            let mut by_position = [[0.0; 2]; 3];
            for (id, &physical) in layout.iter().enumerate() {
                by_position[physical] = motion[id];
            }
            by_position
        }
        let expected = simulate([0, 1, 2]);
        for layout in [[0, 2, 1], [1, 0, 2], [1, 2, 0], [2, 0, 1], [2, 1, 0]] {
            assert_eq!(simulate(layout), expected);
        }
        let x = std::array::from_fn::<_, 3, _>(|i| i as f64 * 1.6 + expected[i][0]);
        assert!(x[1] - x[0] >= HULL_WIDTH - 1e-9);
        assert!((x[2] - x[1] - HULL_WIDTH).abs() < 1e-9);
    }

    #[test]
    fn contact_leaves_separate_heights_and_legacy_boats_moving_away_alone() {
        let a = BoatStep {
            center: [0.0, 0.0],
            y: 64.45,
            delta: [0.35, 0.0],
            remaining: 1,
            stopped: false,
        };
        for steps in [
            [
                a,
                BoatStep {
                    center: [1.6, 0.0],
                    y: a.y + 1.0,
                    delta: [-0.35, 0.0],
                    ..a
                },
            ],
            [
                BoatStep {
                    delta: [-0.35, 0.0],
                    ..a
                },
                BoatStep {
                    center: [0.5, 0.0],
                    ..a
                },
            ],
            [
                a,
                BoatStep {
                    center: [1.55, 1.60],
                    delta: [0.0, 0.0],
                    ..a
                },
            ],
        ] {
            let expected = steps.map(|step| step.delta);
            let mut motion = expected;
            clip_boat_axis(&steps, &mut motion, 0);
            clip_boat_axis(&steps, &mut motion, 1);
            assert_eq!(motion, expected);
        }
    }

    #[test]
    fn diagonal_water_check_parks_at_last_valid_cell_after_contact() {
        let mut world = World::new();
        for (x, z) in [(0, 0), (1, 1), (2, 0)] {
            world.import_block(x, 64, z, 8 << 4).unwrap();
        }
        let start = PlayerPosition {
            x: 0.9,
            y: 64.45,
            z: 0.9,
        };
        let obstacle = PlayerPosition {
            x: 2.45,
            z: 0.5,
            ..start
        };
        let mut boats = Boats::default();
        assert!(boats.place(&world, start, 0).is_some());
        assert!(boats.place(&world, obstacle, 0).is_some());
        // Diagonal destination is water; clipping X leaves the diagonal
        // destination in a dry cell. Neither axis should move the hull there.
        boats.active.get_mut(&FIRST_ID).unwrap().velocity = [0.35, 0.35];
        let events = boats.tick(&world, 1);
        assert_eq!(
            events.iter().map(|(p, _)| *p).collect::<Vec<_>>(),
            [start, obstacle]
        );
        assert_eq!(boats.active[&FIRST_ID].velocity, [0.0, 0.0]);
    }

    #[test]
    fn boat_snapshot_restores_entity_without_session_rider() {
        let root = std::env::temp_dir().join(format!("ir1710-boat-save-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let world_path = root.join("flat.irw");
        let path = Boats::location(&world_path);
        let mut world = World::new();
        world
            .update_and_save(&world_path, 0, 64, 0, 8 << 4)
            .unwrap();
        let position = PlayerPosition {
            x: 0.5,
            y: 64.45,
            z: 0.5,
        };
        let mut boats = Boats::default();
        let spawn = boats.place(&world, position, 1).unwrap();
        let mut spawn_body = spawn.body.as_slice();
        let id = i32::try_from(legacy_protocol::read_varint(&mut spawn_body).unwrap()).unwrap();
        assert!(boats.mount(id, 17, position).is_some());
        fs::write(&path, boats.encoded().unwrap()).unwrap();

        let restored = Boats::load(&path, 100).unwrap();
        let events = restored.snapshot(position);
        assert_eq!(events.len(), 1, "session-local rider must not be restored");
        let mut restored_body = events[0].body.as_slice();
        assert_eq!(
            legacy_protocol::read_varint(&mut restored_body).unwrap(),
            id as u32
        );
        fs::remove_dir_all(root).unwrap();
    }

    /// Track C4x (docs/68): the Anvil snapshot path keeps identifiers
    /// verbatim, advances `next` past the highest imported id so a live
    /// placement can never reuse one, and refuses duplicate rows and any
    /// row that breaks the store contract before anything is kept.
    #[test]
    fn snapshot_import_preserves_ids_and_blocks_next_collision() {
        let mut world = World::new();
        for x in 0..6 {
            world.import_block(x, 64, 0, 8 << 4).unwrap();
        }
        let mut boats = Boats::default();
        boats
            .place(
                &world,
                PlayerPosition {
                    x: 0.5,
                    y: 64.45,
                    z: 0.5,
                },
                3,
            )
            .unwrap();
        boats
            .place(
                &world,
                PlayerPosition {
                    x: 4.5,
                    y: 64.45,
                    z: 0.5,
                },
                3,
            )
            .unwrap();
        boats.active.get_mut(&FIRST_ID).unwrap().heading = 45.0;
        boats.active.get_mut(&FIRST_ID).unwrap().velocity = [0.2, -0.1];
        let rows = boats.rows().unwrap();
        let mut restored = Boats::from_snapshot(&rows).unwrap();
        assert_eq!(
            restored.rows().unwrap(),
            rows,
            "the registry must re-serialize the imported rows verbatim"
        );
        assert_eq!(restored.next, 2);
        // A later live placement continues above the imported ids.
        world.import_block(20, 64, 0, 8 << 4).unwrap();
        restored
            .place(
                &world,
                PlayerPosition {
                    x: 20.5,
                    y: 64.45,
                    z: 0.5,
                },
                9,
            )
            .unwrap();
        assert!(restored.active.contains_key(&(FIRST_ID + 2)));
        // A duplicate row is refused whole, exactly like the sidecar loader.
        let mut doubled = rows.clone();
        doubled.push(rows[0].clone());
        assert!(Boats::from_snapshot(&doubled).is_err());
        // So is a row outside the contract (velocity past the physics cap).
        let mut runaway = rows.clone();
        runaway[0].velocity = [0.9, 0.0];
        assert!(Boats::from_snapshot(&runaway).is_err());
        // An empty snapshot yields an empty registry.
        assert!(Boats::from_snapshot(&[]).unwrap().active.is_empty());
    }
}
