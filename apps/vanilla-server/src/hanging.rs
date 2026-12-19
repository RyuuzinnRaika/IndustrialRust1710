//! Bounded, world-owned hanging entities for Java 1.7.10 (Protocol 5).
//! Storage is an IRW JSON sidecar; Track C4x (docs/66) additionally projects
//! these entities through this server's Anvil snapshot `Entities` lists.
use crate::inventory::Stack;
use crate::multiplayer::Event;
use crate::world::{self, World};
use legacy_protocol::{write_string, write_varint};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};

type Position = (i32, i32, i32);
const VERSION: u8 = 1;
pub(crate) const MAX_HANGING: usize = 256;
const MAX_BYTES: u64 = 128 * 1024;
const FIRST_ENTITY_ID: i32 = 1_600_000_000;

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, reason)
}
fn facing(face: i8) -> Option<i32> {
    match face {
        2 => Some(2), // north
        3 => Some(0), // south
        4 => Some(1), // west
        5 => Some(3), // east
        _ => None,
    }
}
fn offset(face: i8) -> (i32, i32) {
    match face {
        2 => (0, -1),
        3 => (0, 1),
        4 => (-1, 0),
        _ => (1, 0),
    }
}
fn horizontal_right(face: i8) -> (i32, i32) {
    match face {
        2 => (1, 0),
        3 => (-1, 0),
        4 => (0, -1),
        _ => (0, 1),
    }
}
/// Blocks occupied in front of the supporting wall by a frame or painting.
fn occupied_cells(anchor: Position, face: i8, width: i32, height: i32) -> Vec<Position> {
    let (rx, rz) = horizontal_right(face);
    let mut cells = Vec::with_capacity((width * height) as usize);
    for column in 0..width {
        for row in 0..height {
            cells.push((
                anchor.0 + (column - (width - 1) / 2) * rx,
                anchor.1 + row - (height - 1) / 2,
                anchor.2 + (column - (width - 1) / 2) * rz,
            ));
        }
    }
    cells
}
const PAINTINGS: &[(&str, i32, i32)] = &[
    ("Pointer", 4, 4),
    ("Pigscene", 4, 4),
    ("BurningSkull", 4, 4),
    ("Skeleton", 4, 3),
    ("DonkeyKong", 4, 3),
    ("Fighters", 4, 2),
    ("Match", 2, 2),
    ("Bust", 2, 2),
    ("Stage", 2, 2),
    ("Void", 2, 2),
    ("SkullAndRoses", 2, 2),
    ("Wither", 2, 2),
    ("Pool", 2, 1),
    ("Courbet", 2, 1),
    ("Sea", 2, 1),
    ("Sunset", 2, 1),
    ("Creebet", 2, 1),
    ("Wanderer", 1, 2),
    ("Graham", 1, 2),
    ("Kebab", 1, 1),
    ("Aztec", 1, 1),
    ("Alban", 1, 1),
    ("Aztec2", 1, 1),
    ("Bomb", 1, 1),
    ("Plant", 1, 1),
    ("Wasteland", 1, 1),
];
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Kind {
    Frame {
        item: Option<Stack>,
        rotation: u8,
    },
    Painting {
        title: String,
        width: u8,
        height: u8,
    },
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hanging {
    pub id: i32,
    at: [i32; 3],
    face: i8,
    kind: Kind,
}
impl Hanging {
    /// Everything the store contract requires of one persisted entity. The
    /// store's `validate()` and the Anvil snapshot decoder (docs/66) share
    /// this single contract so a snapshot can never import a row the store
    /// itself would refuse to save.
    pub(crate) fn valid(&self) -> bool {
        self.id >= FIRST_ENTITY_ID
            && facing(self.face).is_some()
            && world::in_bounds(self.at[0], self.at[1], self.at[2])
            && match &self.kind {
                Kind::Frame { item, rotation } => {
                    *rotation <= 7
                        && !item.is_some_and(|stack| !stack.is_valid() || stack.count != 1)
                }
                Kind::Painting {
                    title,
                    width,
                    height,
                } => PAINTINGS.iter().any(|&(t, w, h)| {
                    t == title && w == i32::from(*width) && h == i32::from(*height)
                }),
            }
    }
    /// The air cell the entity occupies in front of its supporting wall.
    pub(crate) fn anchor(&self) -> [i32; 3] {
        self.at
    }
    pub(crate) fn kind(&self) -> &Kind {
        &self.kind
    }
    /// The vanilla 1.7.10 `Direction` int for this entity's stored face
    /// (0 +Z, 1 -X, 2 -Z, 3 +X); `valid()` already guarantees a face.
    pub(crate) fn direction(&self) -> i32 {
        facing(self.face).unwrap_or(0)
    }
    fn chunk(&self) -> (i32, i32) {
        (self.at[0].div_euclid(16), self.at[2].div_euclid(16))
    }
    fn covers(&self, pos: Position) -> bool {
        let (width, height) = match self.kind {
            Kind::Frame { .. } => (1, 1),
            Kind::Painting { width, height, .. } => (i32::from(width), i32::from(height)),
        };
        occupied_cells(
            (self.at[0], self.at[1], self.at[2]),
            self.face,
            width,
            height,
        )
        .contains(&pos)
    }
    pub fn near(&self, (x, y, z): Position) -> bool {
        // Compare as i64: untrusted player coordinates may be far outside the
        // bounded world; subtraction and abs must not overflow an i32.
        [x, y, z]
            .into_iter()
            .enumerate()
            .all(|(i, coordinate)| (i64::from(self.at[i]) - i64::from(coordinate)).abs() <= 6)
    }
    pub fn is_frame(&self) -> bool {
        matches!(self.kind, Kind::Frame { .. })
    }
    pub fn drop_position(&self) -> Position {
        (self.at[0], self.at[1], self.at[2])
    }
    pub fn drops(&self) -> Vec<Stack> {
        match &self.kind {
            Kind::Painting { .. } => vec![Stack {
                id: 321,
                count: 1,
                damage: 0,
                nbt: None,
            }],
            Kind::Frame { item, .. } => {
                let mut drops = vec![Stack {
                    id: 389,
                    count: 1,
                    damage: 0,
                    nbt: None,
                }];
                if let Some(stack) = item {
                    drops.push(*stack);
                }
                drops
            }
        }
    }
    pub fn destroy(&self) -> Event {
        let mut body = vec![1]; // S13 Destroy Entities: count signed byte
        body.extend_from_slice(&self.id.to_be_bytes());
        Event { id: 0x13, body }
    }
    pub fn metadata(&self) -> Option<Event> {
        let Kind::Frame { item, rotation } = &self.kind else {
            return None;
        };
        let mut body = self.id.to_be_bytes().to_vec();
        body.push(0xa8); // type 5 (Slot), index 8 for 1.7.10 Item Frame
                         // One ordinary vanilla Slot: -1 when empty, otherwise id/count/
                         // damage plus uncompressed self-delimiting NBT (TAG_End when none).
        crate::inventory::Inventory::encode_slot(&mut body, *item);
        body.push(9); // type 0 (Byte), datawatcher index 9 rotation
        body.push(*rotation);
        body.push(127); // End of metadata
        Some(Event { id: 0x1c, body })
    }
    pub fn spawn(&self) -> io::Result<Vec<Event>> {
        let mut body = Vec::new();
        write_varint(self.id as u32, &mut body);
        let direction = facing(self.face).ok_or_else(|| invalid("invalid hanging face"))?;
        match &self.kind {
            Kind::Painting { title, .. } => {
                write_string(title, &mut body)?;
                // Vanilla sends the solid wall block as the packet anchor:
                // EntityHanging.setDirection snaps the painting plane 9/16
                // block out of the anchor cell along `direction`, so an
                // air-cell anchor would render the art floating one block
                // off the wall on every 1.7.10 client.
                let (dx, dz) = offset(self.face);
                body.extend_from_slice(&(self.at[0] - dx).to_be_bytes());
                body.extend_from_slice(&self.at[1].to_be_bytes());
                body.extend_from_slice(&(self.at[2] - dz).to_be_bytes());
                body.extend_from_slice(&direction.to_be_bytes());
                Ok(vec![Event { id: 0x10, body }])
            }
            Kind::Frame { .. } => {
                // Vanilla's EntityTrackerEntry sends floor(pos * 32) of the
                // frame's integer wall-block position; the 1.7.10 client
                // case-71 handler recovers that block with (int)(coord /
                // 32.0) before setDirection reads the face from the data
                // int. Sending at * 32 + 16 (the air-cell center) floated
                // the frame half a block off the wall, and the (int)
                // truncation toward zero shifted every negative coordinate
                // one whole block over.
                body.push(71); // object spawn entity: item frame
                let (dx, dz) = offset(self.face);
                let wall = [self.at[0] - dx, self.at[1], self.at[2] - dz];
                for &coordinate in &wall {
                    body.extend_from_slice(&(coordinate * 32).to_be_bytes());
                }
                body.push(0); // pitch
                body.push(0); // yaw
                body.extend_from_slice(&direction.to_be_bytes());
                if direction != 0 {
                    body.extend_from_slice(&[0; 6]); // 3 velocity shorts
                }
                let mut packets = vec![Event { id: 0x0e, body }];
                if let Some(metadata) = self.metadata() {
                    packets.push(metadata);
                }
                Ok(packets)
            }
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hangings {
    version: u8,
    next: u16,
    entities: BTreeMap<i32, Hanging>,
}
impl Default for Hangings {
    fn default() -> Self {
        Self {
            version: VERSION,
            next: 0,
            entities: BTreeMap::new(),
        }
    }
}
impl Hangings {
    pub fn location(world: &Path) -> PathBuf {
        world.with_extension("hanging.json")
    }
    fn validate(&self) -> io::Result<()> {
        if self.version != VERSION || self.entities.len() > MAX_HANGING {
            return Err(invalid("invalid hanging version/capacity"));
        }
        for (id, entity) in &self.entities {
            if *id != entity.id || !entity.valid() {
                return Err(invalid("invalid hanging entity"));
            }
        }
        Ok(())
    }
    pub fn load(path: &Path) -> io::Result<Self> {
        let meta = match fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e),
        };
        if !meta.file_type().is_file() || meta.len() > MAX_BYTES {
            return Err(invalid("invalid hanging file"));
        }
        let data = fs::read(path)?;
        if data.len() as u64 > MAX_BYTES {
            return Err(invalid("oversized hanging file"));
        }
        let result: Self =
            serde_json::from_slice(&data).map_err(|_| invalid("invalid hanging JSON"))?;
        result.validate()?;
        Ok(result)
    }
    /// Verify persisted paintings/frames against the stopped IRW world.
    /// This is observational: do not respawn or remove entities during an
    /// integrity check, even when the supporting wall has disappeared.
    pub fn verify_world_references(&self, world: &World) -> io::Result<()> {
        let mut occupied = BTreeSet::new();
        for entity in self.entities.values() {
            let (width, height) = match &entity.kind {
                Kind::Frame { .. } => (1, 1),
                Kind::Painting { width, height, .. } => (i32::from(*width), i32::from(*height)),
            };
            let (dx, dz) = offset(entity.face);
            for (x, y, z) in occupied_cells(
                (entity.at[0], entity.at[1], entity.at[2]),
                entity.face,
                width,
                height,
            ) {
                if !world::in_bounds(x, y, z)
                    || !world::in_bounds(x - dx, y, z - dz)
                    || world.get(x, y, z) != 0
                    || world.get(x - dx, y, z - dz) == 0
                {
                    return Err(invalid(
                        "orphaned hanging: footprint obstructed or supporting wall missing",
                    ));
                }
                if !occupied.insert((x, y, z)) {
                    return Err(invalid("overlapping hanging entities in saved world"));
                }
            }
        }
        Ok(())
    }

    pub fn encoded(&self) -> io::Result<Vec<u8>> {
        self.validate()?;
        let data = serde_json::to_vec(self).map_err(|_| invalid("encode hanging JSON"))?;
        if data.len() as u64 > MAX_BYTES {
            return Err(invalid("too many hanging records"));
        }
        Ok(data)
    }
    pub fn save(&self, path: &Path) -> io::Result<()> {
        let data = self.encoded()?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let temp = path.with_extension("hanging.tmp");
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        let result = (|| {
            file.write_all(&data)?;
            file.sync_all()?;
            fs::rename(&temp, path)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result
    }
    pub fn get(&self, id: i32) -> Option<&Hanging> {
        self.entities.get(&id)
    }
    pub(crate) fn iter(&self) -> impl Iterator<Item = &Hanging> {
        self.entities.values()
    }
    /// Track C4x (docs/66): build a store from entities decoded out of this
    /// server's own Anvil snapshot. Ids are kept verbatim so the round trip
    /// restores the exact store rows; `next` advances past the highest id so
    /// the next live placement cannot overwrite an imported entity. Ids beyond
    /// the u16 placement space clamp `next` to its terminal value, where
    /// `stage_place` already refuses to allocate (never a silent overwrite).
    /// The store's own `validate()` runs before anything is returned.
    pub(crate) fn from_snapshot(entries: &[Hanging]) -> io::Result<Self> {
        let mut map = BTreeMap::new();
        for entity in entries {
            if map.insert(entity.id, entity.clone()).is_some() {
                return Err(invalid("duplicate snapshot hanging id"));
            }
        }
        let next = map
            .keys()
            .next_back()
            .map(|&highest| u16::try_from(highest - FIRST_ENTITY_ID + 1).unwrap_or(u16::MAX))
            .unwrap_or(0);
        let state = Self {
            version: VERSION,
            next,
            entities: map,
        };
        state.validate()?;
        Ok(state)
    }
    /// Chunk columns a correct import must hold so every persisted entity's
    /// footprint and supporting wall exist: the Anvil exporter pulls these
    /// into the snapshot even when no block edit or entity anchor lives
    /// there (a 4x4 painting's wall can sit entirely in the neighbouring
    /// column).
    pub(crate) fn required_columns(&self) -> BTreeSet<(i32, i32)> {
        let mut columns = BTreeSet::new();
        for entity in self.entities.values() {
            let (width, height) = match &entity.kind {
                Kind::Frame { .. } => (1, 1),
                Kind::Painting { width, height, .. } => (i32::from(*width), i32::from(*height)),
            };
            let (dx, dz) = offset(entity.face);
            let at = entity.anchor();
            for (x, _y, z) in occupied_cells((at[0], at[1], at[2]), entity.face, width, height) {
                columns.insert((x.div_euclid(16), z.div_euclid(16)));
                columns.insert(((x - dx).div_euclid(16), (z - dz).div_euclid(16)));
            }
        }
        columns
    }
    /// Spawn only entities in newly loaded chunks. Replaying every hanging
    /// entity at login or never replaying on a chunk transition is incorrect:
    /// the client forgets entities when their chunks are unloaded.
    pub fn spawn_events_in(&self, chunks: &BTreeSet<(i32, i32)>) -> io::Result<Vec<Event>> {
        let mut out = Vec::new();
        for entity in self.entities.values() {
            if chunks.contains(&entity.chunk()) {
                out.extend(entity.spawn()?);
            }
        }
        Ok(out)
    }
    pub fn destroy_events_in(&self, chunks: &BTreeSet<(i32, i32)>) -> Vec<Event> {
        self.entities
            .values()
            .filter(|entity| chunks.contains(&entity.chunk()))
            .map(Hanging::destroy)
            .collect()
    }
    fn painting_fits(
        &self,
        world: &World,
        anchor: Position,
        face: i8,
        width: i32,
        height: i32,
    ) -> bool {
        let (dx, dz) = offset(face);
        occupied_cells(anchor, face, width, height)
            .into_iter()
            .all(|(x, y, z)| {
                world::in_bounds(x, y, z)
                    && world.get(x, y, z) == 0
                    && world.get(x - dx, y, z - dz) != 0
                    && self
                        .entities
                        .values()
                        .all(|entity| !entity.covers((x, y, z)))
            })
    }
    pub fn stage_place(
        &self,
        world: &World,
        clicked: Position,
        face: i8,
        id: i16,
    ) -> io::Result<Option<(Self, Hanging)>> {
        if !matches!(id, 389 | 321)
            || !world::in_bounds(clicked.0, clicked.1, clicked.2)
            || facing(face).is_none()
            || self.next == u16::MAX
            || self.entities.len() >= MAX_HANGING
        {
            return Ok(None);
        }
        let (dx, dz) = offset(face);
        let at = (clicked.0 + dx, clicked.1, clicked.2 + dz);
        if !world::in_bounds(at.0, at.1, at.2)
            || world.get(clicked.0, clicked.1, clicked.2) == 0
            || world.get(at.0, at.1, at.2) != 0
            || self.entities.values().any(|e| e.covers(at))
        {
            return Ok(None);
        }
        let kind = if id == 389 {
            Kind::Frame {
                item: None,
                rotation: 0,
            }
        } else {
            let choices: Vec<_> = PAINTINGS
                .iter()
                .copied()
                .filter(|&(title, w, h)| {
                    !title.is_empty() && self.painting_fits(world, at, face, w, h)
                })
                .collect();
            if choices.is_empty() {
                return Ok(None);
            }
            // Choose among every motif that fits, rather than always selecting
            // the first 4x4 motif on a large wall.
            let index = (usize::from(self.next)
                + at.0.unsigned_abs() as usize
                + at.2.unsigned_abs() as usize)
                % choices.len();
            let (title, width, height) = choices[index];
            Kind::Painting {
                title: title.to_owned(),
                width: width as u8,
                height: height as u8,
            }
        };
        let entity = Hanging {
            id: FIRST_ENTITY_ID + i32::from(self.next),
            at: [at.0, at.1, at.2],
            face,
            kind,
        };
        let mut next = self.clone();
        next.next += 1;
        next.entities.insert(entity.id, entity.clone());
        next.encoded()?;
        Ok(Some((next, entity)))
    }
    pub fn stage_frame_use(
        &self,
        id: i32,
        item: Option<Stack>,
    ) -> io::Result<Option<(Self, bool, Event)>> {
        let Some(entity) = self.entities.get(&id) else {
            return Ok(None);
        };
        let Kind::Frame {
            item: old_item,
            rotation,
        } = &entity.kind
        else {
            return Ok(None);
        };
        let mut next = self.clone();
        let frame = next
            .entities
            .get_mut(&id)
            .ok_or_else(|| invalid("missing frame"))?;
        let (new_item, new_rotation, debit) = if old_item.is_some() {
            (*old_item, (rotation + 1) % 8, false)
        } else if let Some(stack) = item {
            if !stack.is_valid() {
                return Ok(None);
            }
            (Some(Stack { count: 1, ..stack }), 0, true)
        } else {
            return Ok(None);
        };
        frame.kind = Kind::Frame {
            item: new_item,
            rotation: new_rotation,
        };
        let packet = frame
            .metadata()
            .ok_or_else(|| invalid("invalid frame metadata"))?;
        next.encoded()?;
        Ok(Some((next, debit, packet)))
    }
    pub fn stage_remove(&self, id: i32) -> io::Result<Option<(Self, Hanging)>> {
        let mut next = self.clone();
        let Some(entity) = next.entities.remove(&id) else {
            return Ok(None);
        };
        next.encoded()?;
        Ok(Some((next, entity)))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn frame_placement_rotation_and_drops() {
        let mut world = World::new();
        world.import_block(0, 64, 0, 1 << 4).unwrap();
        let original = Hangings::default();
        let (state, frame) = original
            .stage_place(&world, (0, 64, 0), 3, 389)
            .unwrap()
            .unwrap();
        assert_eq!(frame.spawn().unwrap()[0].id, 0x0e);
        let item = Stack {
            id: 260,
            count: 7,
            damage: 0,
            nbt: None,
        };
        let (state, debit, packet) = state
            .stage_frame_use(frame.id, Some(item))
            .unwrap()
            .unwrap();
        assert!(debit);
        assert_eq!(packet.id, 0x1c);
        let (state, debit, _) = state.stage_frame_use(frame.id, None).unwrap().unwrap();
        assert!(!debit);
        let (_, removed) = state.stage_remove(frame.id).unwrap().unwrap();
        assert_eq!(removed.drops().len(), 2);
        assert_eq!(removed.drops()[1].count, 1);
    }

    /// Audit #1320: the frame's 0x0E spawn coordinates must be the wall
    /// block times 32, so the vanilla client's (int)(coord / 32.0) cast
    /// recovers the true wall cell on every axis — including negatives,
    /// where the removed `+ 16` air-cell center offset truncated one whole
    /// block over toward zero.
    #[test]
    fn audit1320_frame_spawn_reports_wall_block_times_32_including_negative_axes() {
        let mut world = World::new();
        world.import_block(0, 64, 0, 1 << 4).unwrap();
        world.import_block(-1, 64, -2, 1 << 4).unwrap();
        let (state, positive_wall) = Hangings::default()
            .stage_place(&world, (0, 64, 0), 3, 389)
            .unwrap()
            .unwrap();
        let (_, negative_wall) = state
            .stage_place(&world, (-1, 64, -2), 3, 389)
            .unwrap()
            .unwrap();
        let decoded = |hanging: &Hanging| -> ([i32; 3], (i32, i32, i32)) {
            let body = hanging.spawn().unwrap()[0].body.clone();
            let mut head = 0;
            while body[head] & 0x80 != 0 {
                head += 1;
            }
            head += 1; // past the entity-id VarInt
            assert_eq!(body[head], 71, "item frame object type");
            let coords = [
                i32::from_be_bytes(body[head + 1..head + 5].try_into().unwrap()),
                i32::from_be_bytes(body[head + 5..head + 9].try_into().unwrap()),
                i32::from_be_bytes(body[head + 9..head + 13].try_into().unwrap()),
            ];
            // The client casts with integer division toward zero.
            (
                coords,
                (
                    (coords[0] as f64 / 32.0) as i32,
                    (coords[1] as f64 / 32.0) as i32,
                    (coords[2] as f64 / 32.0) as i32,
                ),
            )
        };
        // Wall (0, 64, 0), face 3 (south): air cell (0, 64, 1).
        let (coords, recovered) = decoded(&positive_wall);
        assert_eq!(coords, [0, 64 * 32, 0]);
        assert_eq!(recovered, (0, 64, 0), "client recovers the wall block");
        // Wall (-1, 64, -2): with the old +16 center offset the x cast
        // truncated to 0 and the z cast to 0 — a whole block off.
        let (coords, recovered) = decoded(&negative_wall);
        assert_eq!(coords, [-32, 64 * 32, -64]);
        assert_eq!(
            recovered,
            (-1, 64, -2),
            "negative wall block must survive the (int)(coord / 32.0) cast"
        );
    }
    #[test]
    fn crossing_chunk_boundary_replays_only_newly_visible_entities() {
        let mut world = World::new();
        world.import_block(0, 64, 0, 1 << 4).unwrap();
        world.import_block(16, 64, 0, 1 << 4).unwrap();
        let (first, first_frame) = Hangings::default()
            .stage_place(&world, (0, 64, 0), 3, 389)
            .unwrap()
            .unwrap();
        let (both, second_frame) = first
            .stage_place(&world, (16, 64, 0), 3, 389)
            .unwrap()
            .unwrap();
        let west = BTreeSet::from([(0, 0)]);
        let east = BTreeSet::from([(1, 0)]);
        let west_spawns = both.spawn_events_in(&west).unwrap();
        let east_spawns = both.spawn_events_in(&east).unwrap();
        assert_eq!(west_spawns.len(), 2); // frame object + metadata
        assert_eq!(east_spawns.len(), 2);
        assert_ne!(first_frame.id, second_frame.id);
        assert_eq!(west_spawns[0].id, 0x0e);
        assert_eq!(east_spawns[0].id, 0x0e);
        assert_eq!(both.destroy_events_in(&west).len(), 1);
        assert!(both.spawn_events_in(&BTreeSet::new()).unwrap().is_empty());
        assert!(first_frame.near((0, 64, 1)));
        assert!(!first_frame.near((i32::MIN, i32::MAX, i32::MIN)));
    }
    #[test]
    fn paintings_choose_eligible_motifs_and_reserve_their_whole_footprint() {
        let mut world = World::new();
        for x in -2..=3 {
            for y in 62..=67 {
                world.import_block(x, y, 0, 1 << 4).unwrap();
            }
        }
        let (first, painting) = Hangings::default()
            .stage_place(&world, (0, 64, 0), 3, 321)
            .unwrap()
            .unwrap();
        let Kind::Painting { width, height, .. } = painting.kind else {
            panic!("expected painting");
        };
        assert!(width > 1 && height > 1);
        // The chosen motif can be 2x2, 4x3 or 4x4; select an actual
        // off-center cell rather than assuming a particular width or anchor.
        let off_center = occupied_cells((0, 64, 1), 3, i32::from(width), i32::from(height))
            .into_iter()
            .find(|&pos| pos != (0, 64, 1))
            .unwrap();
        assert!(first
            .stage_place(&world, (off_center.0, off_center.1, 0), 3, 389)
            .unwrap()
            .is_none());
        assert!(first
            .stage_place(&world, (i32::MAX, 64, 0), 3, 389)
            .unwrap()
            .is_none());
    }
    #[test]
    fn rejects_invalid_attachment_and_duplicate() {
        let world = World::new();
        assert!(Hangings::default()
            .stage_place(&world, (0, 64, 0), 3, 321)
            .unwrap()
            .is_none());
        assert!(Hangings::default()
            .stage_place(&world, (0, 63, 0), 1, 389)
            .unwrap()
            .is_none());
    }

    /// NEXT-038 / #1021: Protocol 5 Spawn Painting (0x10) carries the solid
    /// wall block the art hangs on, never the air cell in front of it. The
    /// 1.7.10 client runs EntityHanging.setDirection on the packet anchor and
    /// snaps the painting plane 9/16 block out of the *packet cell* along the
    /// direction byte, so an air-cell anchor renders every painting floating
    /// one block off the wall. The facing value itself keeps the vanilla
    /// table: clicked north face 2 -> 2, south 3 -> 0, west 4 -> 1, east
    /// 5 -> 3.
    #[test]
    fn painting_packets_anchor_the_wall_block_per_facing() {
        let mut world = World::new();
        for (x, z) in [(0, -1), (0, 1), (-1, 0), (1, 0)] {
            world.import_block(x, 64, z, 1 << 4).unwrap();
        }
        let cases = [
            ((0, 64, -1), 2i8, 2i32),
            ((0, 64, 1), 3, 0),
            ((-1, 64, 0), 4, 1),
            ((1, 64, 0), 5, 3),
        ];
        let mut state = Hangings::default();
        let mut paintings = Vec::new();
        for &(wall, face, direction) in &cases {
            let (next, placed) = state.stage_place(&world, wall, face, 321).unwrap().unwrap();
            state = next;
            paintings.push((placed, wall, direction));
        }
        let mut previous_id = 0;
        for (placed, wall, direction) in &paintings {
            let events = placed.spawn().unwrap();
            assert_eq!(events.len(), 1, "a painting is one 0x10 packet");
            assert_eq!(events[0].id, 0x10);
            let body = &events[0].body;
            let mut rest = &body[..];
            let mut id: i32 = 0;
            let mut shift = 0;
            loop {
                let byte = *rest.first().unwrap();
                rest = &rest[1..];
                id |= ((byte & 0x7f) as i32) << shift;
                if byte & 0x80 == 0 {
                    break;
                }
                shift += 7;
            }
            assert!(id >= FIRST_ENTITY_ID && id > previous_id, "ids ascend");
            previous_id = id;
            let id_end = body.len() - rest.len();
            // Title string: varshort byte length + UTF-16BE units.
            let title_len = u16::from_be_bytes([body[id_end], body[id_end + 1]]) as usize;
            assert!(
                title_len.is_multiple_of(2) && (2..=26).contains(&title_len),
                "vanilla art title byte bound"
            );
            let coords = id_end + 2 + title_len;
            assert_eq!(
                body.len(),
                coords + 16,
                "three anchor ints plus one direction int"
            );
            let anchor = [
                i32::from_be_bytes(body[coords..coords + 4].try_into().unwrap()),
                i32::from_be_bytes(body[coords + 4..coords + 8].try_into().unwrap()),
                i32::from_be_bytes(body[coords + 8..coords + 12].try_into().unwrap()),
            ];
            assert_eq!(
                anchor,
                [wall.0, wall.1, wall.2],
                "the packet must carry the clicked wall block, not the air cell"
            );
            assert_eq!(
                i32::from_be_bytes(body[coords + 12..coords + 16].try_into().unwrap()),
                *direction,
                "facing value for clicked face {}",
                placed.face
            );
        }
        // Join / chunk-transition replay re-emits the very same bodies.
        let replay = state
            .spawn_events_in(&BTreeSet::from([(0, 0), (0, -1), (-1, 0)]))
            .unwrap();
        let spawns: Vec<_> = replay.iter().filter(|event| event.id == 0x10).collect();
        assert_eq!(spawns.len(), 4, "every painting replays in its chunk");
        for ((placed, _, _), event) in paintings.iter().zip(&spawns) {
            assert_eq!(event.body, placed.spawn().unwrap()[0].body);
        }
    }

    /// Track C4x (docs/66): a store rebuilt from snapshot rows keeps the
    /// exact ids and moves the placement counter past them, so the first
    /// live placement after an import can never overwrite an entity that
    /// the snapshot restored.
    #[test]
    fn snapshot_rebuild_keeps_ids_and_moves_past_the_placement_counter() {
        let mut world = World::new();
        world.import_block(0, 64, 0, 1 << 4).unwrap();
        world.import_block(9, 64, 0, 1 << 4).unwrap();
        world.import_block(5, 64, 0, 1 << 4).unwrap();
        let (state, first) = Hangings::default()
            .stage_place(&world, (0, 64, 0), 3, 389)
            .unwrap()
            .unwrap();
        let (state, second) = state
            .stage_place(&world, (9, 64, 0), 3, 321)
            .unwrap()
            .unwrap();
        let rows: Vec<_> = state.iter().cloned().collect();
        let rebuilt = Hangings::from_snapshot(&rows).unwrap();
        assert_eq!(rebuilt.encoded().unwrap(), state.encoded().unwrap());
        // The counter sits one past the highest imported id, and the next
        // placement therefore gets a fresh id.
        let (later, third) = rebuilt
            .stage_place(&world, (5, 64, 0), 3, 389)
            .unwrap()
            .unwrap();
        assert!(third.id > first.id && third.id > second.id);
        assert_eq!(later.iter().count(), 3);
        // Duplicate rows refuse the rebuild instead of silently merging.
        assert!(Hangings::from_snapshot(&[first.clone(), first]).is_err());
    }

    /// The store contract rejects rows the snapshot decoder must also
    /// reject (docs/66 keeps both sides on the same `Hanging::valid`).
    #[test]
    fn store_contract_rejects_forged_rows() {
        let forged_id = Hanging {
            id: FIRST_ENTITY_ID - 1,
            at: [0, 64, 1],
            face: 3,
            kind: Kind::Frame {
                item: None,
                rotation: 0,
            },
        };
        assert!(!forged_id.valid());
        let forged_motif = Hanging {
            id: FIRST_ENTITY_ID,
            at: [0, 64, 1],
            face: 3,
            kind: Kind::Painting {
                title: "Backplant".to_owned(), // 1.8+ art, not 1.7.10
                width: 1,
                height: 1,
            },
        };
        assert!(!forged_motif.valid());
        let forged_spin = Hanging {
            id: FIRST_ENTITY_ID,
            at: [0, 64, 1],
            face: 3,
            kind: Kind::Frame {
                item: None,
                rotation: 8,
            },
        };
        assert!(!forged_spin.valid());
        let store = Hangings {
            version: VERSION,
            next: 1,
            entities: BTreeMap::from([(FIRST_ENTITY_ID, forged_motif)]),
        };
        assert!(store.encoded().is_err());
    }

    /// A painting anchored in one chunk column with its supporting wall in
    /// the neighbour must pull both columns into an Anvil snapshot (docs/66
    /// §2), or the imported world would lose the wall and refuse the row.
    #[test]
    fn required_columns_cover_anchors_walls_and_neighbours() {
        let mut world = World::new();
        world.import_block(15, 64, 3, 4 << 4).unwrap();
        let (state, painting) = Hangings::default()
            .stage_place(&world, (15, 64, 3), 5, 321)
            .unwrap()
            .unwrap();
        assert_eq!(painting.anchor(), [16, 64, 3]);
        assert_eq!(
            state.required_columns(),
            BTreeSet::from([(1, 0), (0, 0)]),
            "anchor column 1 and wall column 0 both required"
        );
    }
}
