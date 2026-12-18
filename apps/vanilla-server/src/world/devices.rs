//! Time-bounded redstone inputs and basic mechanical block devices.
//! Changes are staged, then committed by World::block_tick atomically.
use super::{in_bounds, Position, World};
use std::collections::BTreeMap;
use std::io;
use std::path::Path;

#[cfg(test)]
#[path = "issue475_repeater_matrix.rs"]
mod issue475_repeater_matrix;

const NEIGHBORS: [(i32, i32, i32); 6] = [
    (1, 0, 0),
    (-1, 0, 0),
    (0, 1, 0),
    (0, -1, 0),
    (0, 0, 1),
    (0, 0, -1),
];
fn facing(meta: u16) -> (i32, i32, i32) {
    match meta & 7 {
        0 => (0, -1, 0),
        1 => (0, 1, 0),
        2 => (0, 0, -1),
        3 => (0, 0, 1),
        4 => (-1, 0, 0),
        _ => (1, 0, 0),
    }
}
/// 1.7.10 repeater metadata 0=N, 1=E, 2=S, 3=W.
fn repeater_direction(meta: u16) -> (i32, i32) {
    match meta & 3 {
        0 => (0, -1),
        1 => (1, 0),
        2 => (0, 1),
        _ => (-1, 0),
    }
}

/// Comparator compare mode preserves rear input only when it is at least
/// the strongest side input. Subtract mode removes that side strength.
/// Coordinates of the block to which a legacy redstone torch is attached.
fn redstone_torch_support(x: i32, y: i32, z: i32, metadata: u16) -> (i32, i32, i32) {
    match metadata & 7 {
        1 => (x - 1, y, z),
        2 => (x + 1, y, z),
        3 => (x, y, z - 1),
        4 => (x, y, z + 1),
        _ => (x, y - 1, z),
    }
}

fn comparator_strength(rear: u8, side: u8, subtract: bool) -> u8 {
    if subtract {
        rear.saturating_sub(side)
    } else if rear >= side {
        rear
    } else {
        0
    }
}

/// Full opaque cubes can pass weak current after a *strong* input.
fn full_conductor(id: u16) -> bool {
    matches!(
        id,
        1..=5 | 7 | 12..=17 | 19 | 21..=25 | 35 | 41..=43 | 45..=49
            | 56..=58 | 61 | 62 | 73 | 74 | 80 | 82 | 84 | 86..=89 | 91
            | 97..=100 | 103 | 110 | 112 | 121 | 123..=125 | 129 | 133
            | 137 | 152 | 153 | 155 | 158 | 159 | 162 | 170 | 172 | 173
    )
}

fn movable(block: u16) -> bool {
    // 1.7.10 allows pushing/retracting an unextended piston, but its
    // extended base is immovable (BlockPistonBase#canPushBlock).
    if matches!(block >> 4, 29 | 33) {
        return block & 8 == 0;
    }
    !matches!(
        block >> 4,
        0 | 7 | 8
            ..=11
                | 18
                | 23 // dispenser (tile entity)
                | 25 // note block (tile entity)
                | 34
                | 36 // moving piston (transient block, never pushable)
                | 49 // obsidian
                | 52 // spawner
                | 54
                | 61
                | 62
                | 64
                | 71
                | 75
                | 76
                | 84 // jukebox (tile entity)
                | 90 // nether portal (immovable)
                | 93
                | 94
                | 96
                | 116
                | 117
                | 119 // end portal (immovable)
                | 120 // end portal frame (immovable)
                | 127 // attached cocoa
                | 130
                | 137 // command block
                | 146 // trapped chest
                | 154 // hopper
                | 158 // dropper
                | 176 // standing banner
                | 177 // wall banner
                | 140 // flower pot (tile entity)
                | 144 // skull (tile entity)
                | 151 // daylight sensor (tile entity)
                | 138
    )
}

/// Fragile attached redstone components have a piston destroy reaction
/// in vanilla 1.7.10. They terminate a push rather than being translated
/// as solid blocks, and sticky pistons cannot pull them back.
/// Item-drop handling is tracked separately.
pub(super) fn piston_breakable(block: u16) -> bool {
    matches!(
        block >> 4,
        27 | 28 | 50 | 55 | 66 | 75 | 76 | 157
            | 69 // lever
            | 70 | 72 | 147 | 148 // pressure plates
            | 77 | 143 // buttons
            | 93 | 94 // redstone repeaters
            | 149 | 150 // comparators
            | 63 | 68 // standing and wall signs
            | 65 // ladder
            | 92 // cake
            | 131 | 132 // tripwire hooks and string
            | 18 // leaves
            | 30 // cobwebs
            | 51 // fire
            | 81 // cactus
            | 111 // lily pads
            | 127 // cocoa pods
            | 6 // saplings
            | 31 | 32 // tall grass and dead bush
            | 37
            ..=40 // flowers and mushrooms
            | 59 // wheat
            | 78 // snow layer
            | 83 // sugar cane
            | 104 | 105 // pumpkin and melon stems
            | 106 // vines
            | 115 // nether wart
            | 141 | 142 // carrots and potatoes
            | 144 // skull (non-solid circuits material)
            | 160 // stained glass pane (glass material)
            | 171 // carpet
            | 175 // double-height plants
    )
}

/// Coordinates of the two physical rail endpoints, including ascending slopes.
fn rail_endpoints(x: i32, y: i32, z: i32, metadata: u16) -> [(i32, i32, i32); 2] {
    match metadata & 7 {
        0 => [(x, y, z - 1), (x, y, z + 1)],
        1 => [(x - 1, y, z), (x + 1, y, z)],
        2 => [(x - 1, y, z), (x + 1, y + 1, z)],
        3 => [(x - 1, y + 1, z), (x + 1, y, z)],
        4 => [(x, y + 1, z - 1), (x, y, z + 1)],
        5 => [(x, y, z - 1), (x, y + 1, z + 1)],
        _ => [(x, y, z), (x, y, z)],
    }
}

/// Only rails with matching physical endpoints conduct power to each other.
fn rails_connected(
    from: (i32, i32, i32),
    from_meta: u16,
    to: (i32, i32, i32),
    to_meta: u16,
) -> bool {
    // At a slope boundary, the endpoints describe the neighboring track cell.
    let from_ends = rail_endpoints(from.0, from.1, from.2, from_meta);
    let to_ends = rail_endpoints(to.0, to.1, to.2, to_meta);
    from_ends.iter().any(|&(fx, fy, fz)| {
        fx == to.0
            && fz == to.2
            && to_ends
                .iter()
                .any(|&(tx, ty, tz)| tx == from.0 && tz == from.2 && fy == ty)
    })
}

impl World {
    /// Strict strong-power path. Never recursively query a conductor: this
    /// keeps the signal graph bounded even for rings of solid blocks.
    fn strong_signal_into(&self, from: (i32, i32, i32), to: (i32, i32, i32)) -> u8 {
        let (x, y, z) = from;
        let block = self.get(x, y, z);
        match block >> 4 {
            // Vanilla dust strongly powers the supporting block beneath it.
            // Other faces receive only its ordinary weak power; treating all
            // faces as strong would incorrectly energize adjacent conductors.
            55 if to == (x, y - 1, z) => (block & 15) as u8,
            // Detector rails weakly power neighboring blocks and strongly
            // power their solid support in Java Edition 1.7.10.
            28 if block & 8 != 0 && to == (x, y - 1, z) => 15,
            152 => 15,
            76 if to == (x, y + 1, z) => 15,
            94 => {
                let (dx, dz) = repeater_direction(block);
                if to == (x + dx, y, z + dz) {
                    15
                } else {
                    0
                }
            }
            150 => {
                let (dx, dz) = repeater_direction(block);
                if to == (x + dx, y, z + dz) {
                    self.comparator_outputs
                        .get(&(x, y as u8, z))
                        .copied()
                        .unwrap_or(0)
                } else {
                    0
                }
            }
            // Buttons and levers strongly power the block they are attached to.
            69 | 77 | 143 if block & 8 != 0 => {
                let attached = match block & 7 {
                    1 => (x - 1, y, z),
                    2 => (x + 1, y, z),
                    3 => (x, y, z - 1),
                    4 => (x, y, z + 1),
                    5 | 6 => (x, y - 1, z),
                    _ => (x, y + 1, z),
                };
                if to == attached {
                    15
                } else {
                    0
                }
            }
            _ => 0,
        }
    }

    /// A 1.7.10 dust line points toward neighboring wires (including one
    /// vertical step) and aligned repeaters/comparators. Other adjacent
    /// mechanisms do not automatically create a visual/output connection.
    fn dust_connects_to(&self, x: i32, y: i32, z: i32, dx: i32, dz: i32) -> bool {
        let nx = x + dx;
        let nz = z + dz;
        let neighbor = self.get(nx, y, nz);
        match neighbor >> 4 {
            55 => return true,
            93 | 94 | 149 | 150 => {
                let (fx, fz) = repeater_direction(neighbor);
                // A repeater/comparator joins dust on its input or output
                // axis, but not from the perpendicular locking side.
                return (fx, fz) == (dx, dz) || (fx, fz) == (-dx, -dz);
            }
            _ => {}
        }
        let opaque_neighbor = full_conductor(neighbor >> 4);
        if !opaque_neighbor && y > 0 && self.get(nx, y - 1, nz) >> 4 == 55 {
            return true;
        }
        self.get(x, y + 1, z) == 0
            && opaque_neighbor
            && in_bounds(nx, y + 1, nz)
            && self.get(nx, y + 1, nz) >> 4 == 55
    }

    /// The output shape is computed from the visible wire connections.
    /// An isolated 1.7.10 dust cross feeds all four horizontal directions;
    /// with one connection it forms a straight line in both directions.
    fn dust_points_into(&self, from: (i32, i32, i32), to: (i32, i32, i32)) -> bool {
        let (x, y, z) = from;
        let dx = to.0 - x;
        let dz = to.2 - z;
        if to.1 != y || dx.abs() + dz.abs() != 1 {
            return false;
        }
        let west = self.dust_connects_to(x, y, z, -1, 0);
        let east = self.dust_connects_to(x, y, z, 1, 0);
        let north = self.dust_connects_to(x, y, z, 0, -1);
        let south = self.dust_connects_to(x, y, z, 0, 1);
        let along_x = west || east;
        let along_z = north || south;
        if !along_x && !along_z {
            return true;
        }
        if along_x && !along_z {
            return dz == 0;
        }
        if along_z && !along_x {
            return dx == 0;
        }
        match (dx, dz) {
            (-1, 0) => west,
            (1, 0) => east,
            (0, -1) => north,
            (0, 1) => south,
            _ => false,
        }
    }

    /// Directional analog redstone strength; repeaters/comparators have a
    /// single output face. Dust propagates its stored 0..15 strength.
    pub(crate) fn signal_into(&self, from: (i32, i32, i32), to: (i32, i32, i32)) -> u8 {
        let (x, y, z) = from;
        let block = self.get(x, y, z);
        match block >> 4 {
            // Dust weakly powers only horizontal faces selected by its wire
            // shape and the supporting block below. It does not power above.
            55 if to == (x, y - 1, z) || self.dust_points_into(from, to) => (block & 15) as u8,
            55 => 0,
            28 if block & 8 != 0
                && NEIGHBORS
                    .iter()
                    .any(|&(dx, dy, dz)| to == (x + dx, y + dy, z + dz)) =>
            {
                15
            }
            69 | 77 | 143 => {
                if block & 8 != 0 {
                    15
                } else {
                    0
                }
            }
            70 | 72 => {
                if block & 1 != 0 {
                    15
                } else {
                    0
                }
            }
            131 => {
                if block & 8 != 0 {
                    15
                } else {
                    0
                }
            }
            147 | 148 | 151 => (block & 15) as u8,
            76 => {
                // Weak power reaches only the five adjacent faces that are
                // not the attachment block; vanilla does not energize its
                // backing block or any distant/diagonal position.
                let (dx, dy, dz) = (to.0 - x, to.1 - y, to.2 - z);
                if dx.abs() + dy.abs() + dz.abs() != 1
                    || to == redstone_torch_support(x, y, z, block)
                {
                    0
                } else {
                    15
                }
            }
            152 => 15,
            94 => {
                let (dx, dz) = repeater_direction(block);
                if to == (x + dx, y, z + dz) {
                    15
                } else {
                    0
                }
            }
            150 => {
                let (dx, dz) = repeater_direction(block);
                if to == (x + dx, y, z + dz) {
                    self.comparator_outputs
                        .get(&(x, y as u8, z))
                        .copied()
                        .unwrap_or(0)
                } else {
                    0
                }
            }
            id if full_conductor(id) => NEIGHBORS
                .iter()
                .filter_map(|&(dx, dy, dz)| {
                    let neighbor = (x + dx, y + dy, z + dz);
                    (neighbor != to).then(|| self.strong_signal_into(neighbor, from))
                })
                .max()
                .unwrap_or(0),
            _ => 0,
        }
    }

    /// Read a vanilla comparator override without treating it as redstone power.
    /// Only the comparator's rear input is allowed to consume these values.
    fn comparator_override_at(&self, pos: (i32, i32, i32)) -> Option<u8> {
        let state = self.get(pos.0, pos.1, pos.2);
        match state >> 4 {
            // Inventory-backed blocks share the same analog snapshot map.
            // Their signals are never emitted as ordinary redstone power.
            23 | 54 | 61 | 62 | 146 | 154 | 158 => Some(
                self.device_comparator_inputs
                    .get(&(pos.0, pos.1 as u8, pos.2))
                    .copied()
                    .unwrap_or(0),
            ),
            // Cake never supplied a comparator override in Java 1.7.10.
            // This was introduced in snapshot 14w28a for Java 1.8.
            118 => Some((state & 3) as u8),
            120 => Some(if state & 4 != 0 { 15 } else { 0 }),
            _ => None,
        }
    }

    /// A comparator can read an inventory/analog override through exactly one
    /// full opaque block behind it, unless that block already supplies power 15.
    /// The intermediate block does not become an ordinary analog power source.
    fn comparator_rear_input(&self, from: (i32, i32, i32), to: (i32, i32, i32)) -> u8 {
        if let Some(strength) = self.comparator_override_at(from) {
            return strength;
        }
        let power = self.signal_into(from, to);
        if power < 15 && full_conductor(self.get(from.0, from.1, from.2) >> 4) {
            let behind = (
                from.0 + (from.0 - to.0),
                from.1 + (from.1 - to.1),
                from.2 + (from.2 - to.2),
            );
            if let Some(strength) = self.comparator_override_at(behind) {
                return strength;
            }
        }
        power
    }

    /// Refresh analog overrides from committed dispenser/dropper inventories.
    /// Wake adjacent comparators only when a source's strength changes.
    pub fn set_device_comparator_inputs(&mut self, inputs: BTreeMap<Position, u8>) {
        // Protocol 5 comparator output is always 0..=15. Clamp malformed
        // external inventory snapshots before comparing or storing them so
        // oversized values cannot leak into the redstone signal graph.
        let inputs = inputs
            .into_iter()
            .map(|(pos, strength)| (pos, strength.min(15)))
            .collect::<BTreeMap<_, _>>();
        let positions: std::collections::BTreeSet<_> = self
            .device_comparator_inputs
            .keys()
            .chain(inputs.keys())
            .copied()
            .collect();
        for pos in positions {
            if self.device_comparator_inputs.get(&pos) != inputs.get(&pos) {
                self.wake_block_updates(pos.0, i32::from(pos.1), pos.2);
            }
        }
        self.device_comparator_inputs = inputs;
    }

    /// Merge live inventory snapshots only when the current world block still
    /// belongs to that storage type. A mined chest's stale file entry must not
    /// power a newly placed hopper at the same coordinates.
    pub fn set_inventory_comparator_inputs(
        &mut self,
        devices: BTreeMap<Position, u8>,
        chests: BTreeMap<Position, u8>,
        furnaces: BTreeMap<Position, u8>,
        hoppers: BTreeMap<Position, u8>,
    ) {
        let mut inputs = BTreeMap::new();
        for (source, allowed) in [
            (devices, &[23, 158][..]),
            (chests, &[54, 146][..]),
            (furnaces, &[61, 62][..]),
            (hoppers, &[154][..]),
        ] {
            for (pos, strength) in source {
                if allowed.contains(&(self.get(pos.0, i32::from(pos.1), pos.2) >> 4)) {
                    inputs.insert(pos, strength);
                }
            }
        }
        self.set_device_comparator_inputs(inputs);
    }

    pub(super) fn power_into(&self, from: (i32, i32, i32), to: (i32, i32, i32)) -> bool {
        self.signal_into(from, to) > 0
    }

    pub(super) fn powered_near(&self, x: i32, y: i32, z: i32) -> bool {
        NEIGHBORS
            .iter()
            .any(|&(dx, dy, dz)| self.power_into((x + dx, y + dy, z + dz), (x, y, z)))
    }

    /// An actively powered repeater facing perpendicular into either side
    /// locks the target's output state until the side source turns off.
    fn repeater_locked(&self, x: i32, y: i32, z: i32, meta: u16) -> bool {
        let (dx, dz) = repeater_direction(meta);
        for (sx, sz) in [(-dz, dx), (dz, -dx)] {
            let source = (x + sx, y, z + sz);
            // Vanilla repeaters can also be locked by an active comparator
            // facing into either side, not just by another repeater.
            if matches!(self.get(source.0, source.1, source.2) >> 4, 94 | 150)
                && self.power_into(source, (x, y, z))
            {
                return true;
            }
        }
        false
    }
    /// Power cannot travel infinitely across powered/activator rails.
    /// Bound traversal to eight rail segments as in 1.7.10.
    fn rail_powered(&self, x: i32, y: i32, z: i32, id: u16) -> bool {
        use std::collections::{BTreeSet, VecDeque};
        let mut seen = BTreeSet::from([(x, y, z)]);
        let mut next = VecDeque::from([(x, y, z, 0u8)]);
        while let Some((rx, ry, rz, distance)) = next.pop_front() {
            if self.powered_near(rx, ry, rz) {
                return true;
            }
            if distance >= 8 {
                continue;
            }
            let from_meta = self.get(rx, ry, rz) & 15;
            for (dx, dz) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
                for dy in [-1, 0, 1] {
                    let at = (rx + dx, ry + dy, rz + dz);
                    if !in_bounds(at.0, at.1, at.2) {
                        continue;
                    }
                    let neighbor = self.get(at.0, at.1, at.2);
                    if neighbor >> 4 == id
                        && rails_connected((rx, ry, rz), from_meta, at, neighbor & 15)
                        && seen.insert(at)
                    {
                        next.push_back((at.0, at.1, at.2, distance + 1));
                    }
                }
            }
        }
        false
    }

    /// Java 1.7.10 quasi-connectivity sampling: pistons, dispensers and
    /// droppers also react to anything that would activate the space directly
    /// above them. The engine samples power arriving into that space from two
    /// blocks above and from the four horizontal neighbours; the mechanism
    /// itself (the space below) is never sampled. Wake scheduling mirrors the
    /// two-block reach of `wake_block_updates`.
    fn quasi_connected_from_above(&self, x: i32, y: i32, z: i32) -> bool {
        (in_bounds(x, y + 2, z) && self.power_into((x, y + 2, z), (x, y + 1, z)))
            || [(1, 0), (-1, 0), (0, 1), (0, -1)]
                .into_iter()
                .any(|(ox, oz)| {
                    in_bounds(x + ox, y + 1, z + oz)
                        && self.power_into((x + ox, y + 1, z + oz), (x, y + 1, z))
                })
    }

    fn push_piston(
        &self,
        x: i32,
        y: i32,
        z: i32,
        block: u16,
        changes: &mut BTreeMap<Position, u16>,
    ) {
        // Only metadata 0..=5 denotes a piston face in 1.7.10.
        // Corrupt/unknown facings 6 and 7 must not default to east.
        if block & 7 > 5 {
            return;
        }
        let (dx, dy, dz) = facing(block);
        let extended = block & 8 != 0;
        // Pistons in 1.7.10 are also quasi-connected by power at the
        // block directly above them (BUD behavior).
        // Front-face power does not directly energize the piston itself.
        let on = NEIGHBORS
            .iter()
            .filter(|&&(ox, oy, oz)| (ox, oy, oz) != (dx, dy, dz))
            .any(|&(ox, oy, oz)| self.power_into((x + ox, y + oy, z + oz), (x, y, z)))
            || self.quasi_connected_from_above(x, y, z);
        if extended == on {
            return;
        }
        let head = (x + dx, y + dy, z + dz);
        // device_changes stages a complete tick in one map. A second piston
        // must never read the original value of an already staged base/head
        // or overwrite a move performed earlier in this same tick.
        if !in_bounds(head.0, head.1, head.2)
            || head.1 == 0
            || changes.contains_key(&(x, y as u8, z))
            || changes.contains_key(&(head.0, head.1 as u8, head.2))
        {
            return;
        }
        if on {
            // Push at most twelve contiguous movable blocks. Never overwrite
            // a chest/furnace inventory or an unbreakable block.
            let mut occupied = Vec::new();
            let mut target = head;
            loop {
                if !in_bounds(target.0, target.1, target.2) || target.1 == 0 {
                    return;
                }
                // The terminal cell is part of the write set too: another
                // scheduled action may already have claimed that destination.
                if changes.contains_key(&(target.0, target.1 as u8, target.2)) {
                    return;
                }
                let found = self.get(target.0, target.1, target.2);
                // Pistons replace water/lava in their path instead of
                // treating the liquid as an immovable solid block.
                if found == 0 || matches!(found >> 4, 8..=11) || piston_breakable(found) {
                    break;
                }
                if occupied.len() >= 12 || !movable(found) {
                    return;
                }
                occupied.push((target, found));
                target = (target.0 + dx, target.1 + dy, target.2 + dz);
            }
            for (pos, value) in occupied.into_iter().rev() {
                let dest = (pos.0 + dx, pos.1 + dy, pos.2 + dz);
                changes.insert((dest.0, dest.1 as u8, dest.2), value);
            }
            // Legacy head metadata bit 3 distinguishes a sticky piston head.
            let head_metadata = (block & 7) | if block >> 4 == 29 { 8 } else { 0 };
            changes.insert((head.0, head.1 as u8, head.2), (34 << 4) | head_metadata);
            changes.insert((x, y as u8, z), block | 8);
        } else {
            // A neighboring piston's head may occupy this cell. Only retract
            // the head that points in the same direction as this piston.
            let head_block = self.get(head.0, head.1, head.2);
            if block >> 4 == 29 {
                let far = (head.0 + dx, head.1 + dy, head.2 + dz);
                if in_bounds(far.0, far.1, far.2)
                    && changes.contains_key(&(far.0, far.1 as u8, far.2))
                {
                    return;
                }
            }
            if head_block >> 4 == 34 && (head_block & 7) == (block & 7) {
                changes.insert((head.0, head.1 as u8, head.2), 0);
                if block >> 4 == 29 {
                    let far = (head.0 + dx, head.1 + dy, head.2 + dz);
                    if in_bounds(far.0, far.1, far.2)
                        && !changes.contains_key(&(far.0, far.1 as u8, far.2))
                    {
                        let pulled = self.get(far.0, far.1, far.2);
                        if pulled != 0
                            && movable(pulled)
                            && !piston_breakable(pulled)
                            // Vanilla 1.7.10 fast-pulse rule: an extending
                            // moving-piston tile entity must settle at the far
                            // cell, rather than being instantly pulled back.
                            && !self.piston_extending_at(
                                far.0, far.1, far.2, (block & 7) as u8,
                            )
                        {
                            changes.insert((head.0, head.1 as u8, head.2), pulled);
                            changes.insert((far.0, far.1 as u8, far.2), 0);
                        }
                    }
                }
            }
            changes.insert((x, y as u8, z), block & !8);
        }
    }
    pub(super) fn device_changes(&mut self, budget: usize) -> BTreeMap<Position, u16> {
        let mut changes = BTreeMap::new();
        // A large number of expired buttons/plates must not bypass the
        // caller's per-tick work budget. Filter by deadline before taking
        // the budget, or early unexpired entries would starve later releases.
        let expired: Vec<_> = self
            .pending_buttons
            .iter()
            .filter(|(_, when)| self.fluid_phase >= **when)
            .take(budget)
            .map(|(&pos, &when)| (pos, when))
            .collect();
        for (pos, when) in expired.iter().copied() {
            if self.fluid_phase >= when {
                let (x, y, z) = pos;
                let current = self.get(x, i32::from(y), z);
                let flag = match current >> 4 {
                    70 | 72 => 1,
                    147 | 148 => 15,
                    _ => 8,
                };
                if matches!(current >> 4, 70 | 72 | 77 | 131 | 143 | 147 | 148)
                    && current & flag != 0
                {
                    changes.insert(pos, current & !flag);
                }
            }
        }
        // Expired input releases and scheduled devices share one scan budget.
        // Otherwise a busy clock can scan up to 2*budget positions per tick.
        let device_budget = budget.saturating_sub(expired.len());
        if self.pending_devices.is_empty() || device_budget == 0 {
            return changes;
        }
        let len = self.pending_devices.len();
        let start = (self.fluid_phase as usize).wrapping_mul(budget) % len;
        let scheduled: Vec<_> = self
            .pending_devices
            .iter()
            .cycle()
            .skip(start)
            .take(device_budget.min(len))
            .copied()
            .collect();
        for (x, y, z) in scheduled {
            let y = i32::from(y);
            let current = self.get(x, y, z);
            match current >> 4 {
                75 | 76 => {
                    let pos = (x, y as u8, z);
                    let support = redstone_torch_support(x, y, z, current);
                    let should_light = !self.power_into(support, (x, y, z));
                    let lit = current >> 4 == 76;
                    // After eight shutoffs within 60 ticks, vanilla keeps
                    // the torch unlit and schedules a retry after 160 ticks.
                    // A surrounding update must not relight it prematurely.
                    if !lit && should_light {
                        if let Some(&until) = self.torch_burnout_until.get(&pos) {
                            if self.fluid_phase < until {
                                self.pending_torches.remove(&pos);
                                continue;
                            }
                            // This is the vanilla 160-tick scheduled recovery
                            // check: do not add a second two-tick delay.
                            self.pending_torches.insert(pos, (self.fluid_phase, true));
                            self.torch_burnout_until.remove(&pos);
                        }
                    }
                    if should_light == lit {
                        self.pending_torches.remove(&pos);
                    } else {
                        // Redstone torches take one redstone tick (two game
                        // ticks) to invert an updated attachment block.
                        let entry = self
                            .pending_torches
                            .entry(pos)
                            .or_insert((self.fluid_phase + 2, should_light));
                        if entry.1 != should_light {
                            *entry = (self.fluid_phase + 2, should_light);
                        }
                        if entry.0 <= self.fluid_phase {
                            changes.insert(
                                pos,
                                ((if should_light { 76u16 } else { 75u16 }) << 4) | (current & 15),
                            );
                            if !should_light {
                                // Count after the world transition has been
                                // durably committed by block_tick_inner.
                                self.pending_torch_extinguishes.insert(pos);
                            }
                            self.pending_torches.remove(&pos);
                        }
                    }
                }
                93 | 94 => {
                    let (dx, dz) = repeater_direction(current);
                    let pos = (x, y as u8, z);
                    if self.repeater_locked(x, y, z, current) {
                        self.pending_repeaters.remove(&pos);
                        continue;
                    }
                    let desired = self.power_into((x - dx, y, z - dz), (x, y, z));
                    let active = current >> 4 == 94;
                    if desired == active {
                        self.pending_repeaters.remove(&pos);
                    } else {
                        let delay = (((current >> 2) & 3) + 1) as u64 * 2;
                        let entry = self
                            .pending_repeaters
                            .entry(pos)
                            .or_insert((self.fluid_phase + delay, desired));
                        if entry.1 != desired {
                            *entry = (self.fluid_phase + delay, desired);
                        }
                        if entry.0 <= self.fluid_phase {
                            changes.insert(
                                pos,
                                ((if desired { 94u16 } else { 93u16 }) << 4) | (current & 15),
                            );
                            self.pending_repeaters.remove(&pos);
                        }
                    }
                }
                149 | 150 => {
                    // Rear input and two side inputs are sampled independently.
                    // Metadata bit 2 chooses subtraction mode; bits 0..1 face.
                    let (dx, dz) = repeater_direction(current);
                    let rear = self.comparator_rear_input((x - dx, y, z - dz), (x, y, z));
                    let side = [(-dz, dx), (dz, -dx)]
                        .into_iter()
                        .map(|(sx, sz)| self.signal_into((x + sx, y, z + sz), (x, y, z)))
                        .max()
                        .unwrap_or(0);
                    let desired = comparator_strength(rear, side, current & 4 != 0);
                    let pos = (x, y as u8, z);
                    let output = self.comparator_outputs.get(&pos).copied().unwrap_or(0);
                    if desired == output {
                        self.pending_comparators.remove(&pos);
                    } else {
                        let entry = self
                            .pending_comparators
                            .entry(pos)
                            .or_insert((self.fluid_phase + 2, desired));
                        if entry.1 != desired {
                            *entry = (self.fluid_phase + 2, desired);
                        }
                        if entry.0 <= self.fluid_phase {
                            // Analog strength is applied after successful save
                            // in block_tick, so failed disk writes do not power clients.
                            self.comparator_ready.insert(pos, desired);
                            let active = desired != 0;
                            if active != (current >> 4 == 150) {
                                changes.insert(
                                    pos,
                                    ((if active { 150u16 } else { 149u16 }) << 4) | (current & 15),
                                );
                            }
                            self.pending_comparators.remove(&pos);
                        }
                    }
                }
                23 | 158 => {
                    // The 1.7.10 dispenser/dropper triggered bit is metadata
                    // bit 3. These are quasi-connectivity blocks: anything
                    // that would activate the space above also fires them.
                    // Fire only on a rising edge, never every tick.
                    let powered =
                        self.powered_near(x, y, z) || self.quasi_connected_from_above(x, y, z);
                    if powered != (current & 8 != 0) {
                        changes.insert((x, y as u8, z), current ^ 8);
                    }
                }
                137 => {
                    // Vanilla BlockCommandBlock keeps the previous power level
                    // in metadata bit 0 and triggers only on a rising edge.
                    // block_tick turns that edge into a queued execution.
                    let powered = self.powered_near(x, y, z);
                    if powered != (current & 1 != 0) {
                        changes.insert((x, y as u8, z), current ^ 1);
                    }
                }
                27 | 157 => {
                    let powered = self.rail_powered(x, y, z, current >> 4);
                    if powered != (current & 8 != 0) {
                        changes.insert((x, y as u8, z), current ^ 8);
                    }
                }
                29 | 33 => self.push_piston(x, y, z, current, &mut changes),
                34 => {
                    // A head whose extended base was mined must not survive
                    // as an invisible, permanently solid orphan. Validate
                    // the base on the next neighbour/tick notification.
                    let face = current & 7;
                    if face > 5 {
                        changes.insert((x, y as u8, z), 0);
                        continue;
                    }
                    let (dx, dy, dz) = facing(current);
                    let (bx, by, bz) = (x - dx, y - dy, z - dz);
                    let base = self.get(bx, by, bz);
                    if !matches!(base >> 4, 29 | 33) || base & 8 == 0 || base & 7 != face {
                        changes.insert((x, y as u8, z), 0);
                    }
                }
                _ => {}
            }
        }
        changes
    }

    /// Activate levers, buttons, doors, trapdoors or rotate repeater delays.
    /// The returned positions must be broadcast to Protocol 5 clients.
    pub fn interact_device(
        &mut self,
        path: &Path,
        x: i32,
        y: i32,
        z: i32,
    ) -> io::Result<Vec<(i32, i32, i32)>> {
        if !in_bounds(x, y, z) {
            return Ok(Vec::new());
        }
        let old = self.get(x, y, z);
        let id = old >> 4;
        let mut touched = Vec::new();
        let new = match id {
            69 => old ^ 8,
            77 | 143 => old | 8,
            96 => old ^ 4,
            93 | 94 => (old & !12) | (((((old & 12) >> 2) + 1) & 3) << 2),
            149 | 150 => old ^ 4, // Toggle comparator compare/subtract mode.
            107 => old ^ 4,       // Fence gate: open/closed.
            71 => {
                // Iron doors are powered only, not hand-operated.
                return Ok(Vec::new());
            }
            64 => {
                // Top-half clicks operate on the bottom-half metadata.
                let lower_y = if old & 8 != 0 { y - 1 } else { y };
                let bottom = self.get(x, lower_y, z);
                // Only an intact two-block wooden door can be operated.
                // Send BOTH halves after the durable bottom-half toggle: the
                // 1.7.10 client caches both halves for its door render state.
                if bottom >> 4 == id
                    && bottom & 8 == 0
                    && self.get(x, lower_y + 1, z) >> 4 == id
                    && self.get(x, lower_y + 1, z) & 8 != 0
                    && self.update_and_save(path, x, lower_y, z, bottom ^ 4)?
                {
                    touched.push((x, lower_y, z));
                    touched.push((x, lower_y + 1, z));
                }
                return Ok(touched);
            }
            _ => return Ok(Vec::new()),
        };
        if self.update_and_save(path, x, y, z, new)? {
            touched.push((x, y, z));
        }
        if matches!(id, 77 | 143) {
            self.pending_buttons.insert(
                (x, y as u8, z),
                self.fluid_phase + if id == 77 { 20 } else { 30 },
            );
        }
        Ok(touched)
    }

    /// Place both halves of a door in one save; failures roll back both cells.
    pub fn place_door(
        &mut self,
        path: &Path,
        x: i32,
        y: i32,
        z: i32,
        id: u16,
        orientation: u16,
    ) -> io::Result<bool> {
        if !matches!(id, 64 | 71)
            || !in_bounds(x, y, z)
            || !in_bounds(x, y + 1, z)
            || self.get(x, y, z) != 0
            || self.get(x, y + 1, z) != 0
            || !self.can_support(x, y, z, id << 4)
        {
            return Ok(false);
        }
        // Vanilla's top-half bit 0 selects the hinge side. Prefer a hinge
        // away from an adjacent matching door, otherwise prefer the side
        // with more adjacent opaque blocks (at foot and head heights).
        let (sx, sz) = match orientation & 3 {
            0 => (0, 1),
            1 => (-1, 0),
            2 => (0, -1),
            _ => (1, 0),
        };
        let left = (x - sx, z - sz);
        let right = (x + sx, z + sz);
        let adjacent_door = |(nx, nz): (i32, i32)| self.get(nx, y, nz) >> 4 == id;
        let solid_count = |(nx, nz): (i32, i32)| {
            [y, y + 1]
                .iter()
                .filter(|&&ny| full_conductor(self.get(nx, ny, nz) >> 4))
                .count()
        };
        let right_hinge = (adjacent_door(left) && !adjacent_door(right))
            || solid_count(right) > solid_count(left);
        let lower = (x, y as u8, z);
        let upper = (x, (y + 1) as u8, z);
        let old_lower = self.edits.get(&lower).copied();
        let old_upper = self.edits.get(&upper).copied();
        self.set_gravity_cell(lower, (id << 4) | (orientation & 3));
        self.set_gravity_cell(upper, (id << 4) | 8 | u16::from(right_hinge));
        let result = if self.edits.len() > super::MAX_EDITS {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "too many door edits",
            ))
        } else {
            self.save(path)
        };
        if let Err(error) = result {
            for (key, previous) in [(lower, old_lower), (upper, old_upper)] {
                match previous {
                    Some(value) => {
                        self.edits.insert(key, value);
                    }
                    None => {
                        self.edits.remove(&key);
                    }
                }
            }
            return Err(error);
        }
        self.mark_lighting_changed(x, z, 0, id << 4);
        self.wake_block_updates(x, y, z);
        self.wake_block_updates(x, y + 1, z);
        Ok(true)
    }

    /// Java 1.7.10 ItemBed/BlockBed: one bed spans two cells. The foot half
    /// lands on the clicked cell and the head half extends toward the face
    /// the player is looking; the upper-half bit (0x8) marks the head. Both
    /// cells must be empty and supported (BlockBed#canPlaceBlockAt and the
    /// two-cell check in ItemStack#onItemUse).
    pub fn place_bed(
        &mut self,
        path: &Path,
        x: i32,
        y: i32,
        z: i32,
        facing: u16,
    ) -> io::Result<bool> {
        // 1.7.10 horizontal facing: 0 south(+z), 1 west(-x), 2 north(-z),
        // 3 east(+x) — EnumFacing.getHorizontal front offsets.
        let (dx, dz) = match facing & 3 {
            0 => (0, 1),
            1 => (-1, 0),
            2 => (0, -1),
            _ => (1, 0),
        };
        let head = (x + dx, y, z + dz);
        if !in_bounds(x, y, z)
            || !in_bounds(head.0, head.1, head.2)
            || self.get(x, y, z) != 0
            || self.get(head.0, head.1, head.2) != 0
            || !self.can_support(x, y, z, 26 << 4)
            || !self.can_support(head.0, head.1, head.2, 26 << 4)
        {
            return Ok(false);
        }
        let foot_cell = (x, y as u8, z);
        let head_cell = (head.0, head.1 as u8, head.2);
        let old_foot = self.edits.get(&foot_cell).copied();
        let old_head = self.edits.get(&head_cell).copied();
        self.set_gravity_cell(foot_cell, (26 << 4) | (facing & 3));
        self.set_gravity_cell(head_cell, (26 << 4) | (facing & 3) | 8);
        let result = if self.edits.len() > super::MAX_EDITS {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "too many bed edits",
            ))
        } else {
            self.save(path)
        };
        if let Err(error) = result {
            for (key, previous) in [(foot_cell, old_foot), (head_cell, old_head)] {
                match previous {
                    Some(value) => {
                        self.edits.insert(key, value);
                    }
                    None => {
                        self.edits.remove(&key);
                    }
                }
            }
            return Err(error);
        }
        self.mark_lighting_changed(x, z, 0, 26 << 4);
        self.wake_block_updates(x, y, z);
        self.wake_block_updates(head.0, head.1, head.2);
        Ok(true)
    }

    /// Pressure plates stay down for ten ticks after last player contact.
    pub fn press_plate(&mut self, path: &Path, x: i32, y: i32, z: i32) -> io::Result<bool> {
        let block = self.get(x, y, z);
        if matches!(block >> 4, 147 | 148) {
            return self.press_weighted_plate(path, x, y, z, 1);
        }
        if !matches!(block >> 4, 70 | 72) {
            return Ok(false);
        }
        if block & 1 != 0 {
            // An already-pressed plate only refreshes its release timer.
            self.pending_buttons
                .insert((x, y as u8, z), self.fluid_phase + 10);
            return Ok(false);
        }
        // Do not arm a release timer until the pressed state is durable.
        // update_and_save rolls the block back on I/O failure; the timer
        // must follow the same commit boundary.
        let changed = self.update_and_save(path, x, y, z, block | 1)?;
        if changed {
            self.pending_buttons
                .insert((x, y as u8, z), self.fluid_phase + 10);
        }
        Ok(changed)
    }

    /// 1.7.10 arrows press wooden buttons (143) only; stone buttons (77)
    /// ignore them. A hand press releases in 15–30 ticks, but a stuck
    /// arrow holds the button until the projectile despawns (60 seconds),
    /// so the release deadline is 1200 ticks rather than the 30-tick
    /// wooden-hand value. Pressing an already-pressed button is a no-op:
    /// it must neither re-save nor extend another source's deadline.
    pub fn press_button_by_arrow(
        &mut self,
        path: &Path,
        x: i32,
        y: i32,
        z: i32,
    ) -> io::Result<bool> {
        if !in_bounds(x, y, z) {
            return Ok(false);
        }
        let old = self.get(x, y, z);
        if old >> 4 != 143 || old & 8 != 0 {
            return Ok(false);
        }
        // Arm the release only after the pressed state is durable;
        // update_and_save rolls the cell back on an I/O failure.
        let changed = self.update_and_save(path, x, y, z, old | 8)?;
        if changed {
            self.pending_buttons
                .insert((x, y as u8, z), self.fluid_phase + 1200);
        }
        Ok(changed)
    }
}

#[cfg(test)]
mod redstone_regression_tests {
    use super::*;
    use std::fs;

    /// REG-163 / #799: simultaneous inputs hold a torch inverted through
    /// an IRW restart; removing only one source must not relight it.
    #[test]
    fn multiple_inputs_keep_torch_inverted_through_restart() {
        // Exclusive fixture directory: never delete or overwrite an existing world.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let scratch =
            std::env::temp_dir().join(format!("ir1710-reg163-{}-{nanos}", std::process::id()));
        std::fs::create_dir(&scratch).unwrap();
        let path = scratch.join("isolated.irw");
        let mut world = World::new();
        world.update_and_save(&path, 0, 64, 0, 1 << 4).unwrap();
        world
            .update_and_save(&path, 0, 65, 0, (76 << 4) | 5)
            .unwrap();
        for (x, meta) in [(-1, 10), (1, 9)] {
            world
                .update_and_save(&path, x, 64, 0, (69 << 4) | meta)
                .unwrap();
        }
        for _ in 0..4 {
            world.block_tick(&path, 64).unwrap();
        }
        assert_eq!(world.get(0, 65, 0), (75 << 4) | 5);
        let mut recovered = World::load(&path).unwrap();
        for _ in 0..4 {
            recovered.block_tick(&path, 64).unwrap();
        }
        assert_eq!(recovered.get(0, 65, 0), (75 << 4) | 5);

        // One lever is turned off, but the other still strongly powers
        // the same support block. The torch must remain off.
        recovered
            .update_and_save(&path, -1, 64, 0, (69 << 4) | 2)
            .unwrap();
        for _ in 0..4 {
            recovered.block_tick(&path, 64).unwrap();
        }
        assert_eq!(recovered.get(0, 65, 0), (75 << 4) | 5);

        // Releasing the final input permits the two-game-tick inversion.
        recovered
            .update_and_save(&path, 1, 64, 0, (69 << 4) | 1)
            .unwrap();
        for _ in 0..4 {
            recovered.block_tick(&path, 64).unwrap();
        }
        assert_eq!(recovered.get(0, 65, 0), (76 << 4) | 5);
        let mut second_restart = World::load(&path).unwrap();
        for _ in 0..4 {
            second_restart.block_tick(&path, 64).unwrap();
        }
        assert_eq!(second_restart.get(0, 65, 0), (76 << 4) | 5);
        std::fs::remove_dir_all(scratch).unwrap();
    }

    /// REG-161 / #797: expire and device scans together must fit one
    /// budget, even when a high-frequency circuit arms both queues.
    #[test]
    fn expired_release_and_live_device_share_one_tick_budget() {
        let mut world = World::new();
        world.fluid_phase = 20;
        for x in 0..6 {
            world.import_block(x, 64, 0, (77 << 4) | 8).unwrap();
            world.pending_buttons.insert((x, 64, 0), 10);
        }
        for x in 20..26 {
            world.import_block(x, 64, 0, 23 << 4).unwrap();
            world.import_block(x, 65, 0, 152 << 4).unwrap();
        }
        let only_releases = world.device_changes(3);
        assert_eq!(only_releases.len(), 3);
        assert!(only_releases.keys().all(|&(x, _, _)| x < 6));
        assert!(only_releases.values().all(|&v| v == 77 << 4));

        // With only one due timer, two other device evaluations are allowed.
        world.pending_buttons.retain(|&(x, _, _), _| x == 0);
        let mixed = world.device_changes(3);
        assert!(mixed.len() <= 3);
        assert_eq!(mixed.get(&(0, 64, 0)), Some(&(77 << 4)));
        assert_eq!(mixed.keys().filter(|&&(x, _, _)| x >= 20).count(), 2);
        assert!(world.device_changes(0).is_empty());
    }

    /// REG-161 / #797: expired inputs are processed in bounded batches.
    /// Future deadlines must not starve already-expired inputs with larger
    /// coordinates when the per-tick budget is small.
    #[test]
    fn expired_redstone_timers_obey_budget_and_skip_unexpired_entries() {
        let mut world = World::new();
        world.fluid_phase = 20;
        for x in 0..24 {
            world.import_block(x, 64, 0, (77 << 4) | 8).unwrap();
            world
                .pending_buttons
                .insert((x, 64, 0), if x < 8 { 30 } else { 10 });
        }

        let staged = world.device_changes(3);
        assert_eq!(staged.len(), 3, "the release budget must not be exceeded");
        assert_eq!(
            staged.keys().map(|&(x, _, _)| x).collect::<Vec<_>>(),
            vec![8, 9, 10],
            "future deadlines must not consume the release budget"
        );
        assert!(staged.values().all(|&block| block == 77 << 4));
        assert!(world.device_changes(0).is_empty());
    }

    #[test]
    fn pressure_plate_failed_save_does_not_leave_a_release_timer() {
        let path = std::env::temp_dir().join(format!(
            "ir1710-b11-plate-commit-{}.irw",
            std::process::id()
        ));
        let staging = path.with_extension("tmp");
        let _ = fs::remove_file(&path);
        let _ = fs::remove_dir(&staging);
        // Block the atomic staging file deterministically with a directory.
        fs::create_dir(&staging).unwrap();
        let mut world = World::new();
        world.import_block(0, 64, 0, 70 << 4).unwrap();

        assert!(world.press_plate(&path, 0, 64, 0).is_err());
        assert_eq!(world.get(0, 64, 0), 70 << 4);
        assert!(!world.pending_buttons.contains_key(&(0, 64, 0)));

        fs::remove_dir(&staging).unwrap();
        assert!(world.press_plate(&path, 0, 64, 0).unwrap());
        assert_eq!(world.get(0, 64, 0), (70 << 4) | 1);
        assert_eq!(
            world.pending_buttons.get(&(0, 64, 0)),
            Some(&(world.fluid_phase + 10))
        );
        // A second contact refreshes the timer without rewriting the block.
        world.fluid_phase += 1;
        assert!(!world.press_plate(&path, 0, 64, 0).unwrap());
        assert_eq!(
            world.pending_buttons.get(&(0, 64, 0)),
            Some(&(world.fluid_phase + 10))
        );
        // The plate stays powered until the refreshed deadline. A failed
        // release save must not clear its state or discard the timer.
        assert_eq!(world.signal_into((0, 64, 0), (1, 64, 0)), 15);
        for _ in 0..9 {
            world.block_tick(&path, 64).unwrap();
            assert_eq!(world.get(0, 64, 0), (70 << 4) | 1);
        }
        fs::create_dir(&staging).unwrap();
        assert!(world.block_tick(&path, 64).is_err());
        assert_eq!(world.get(0, 64, 0), (70 << 4) | 1);
        assert!(world.pending_buttons.contains_key(&(0, 64, 0)));
        fs::remove_dir(&staging).unwrap();

        let changed = world.block_tick(&path, 64).unwrap();
        assert!(changed.contains(&(0, 64, 0)));
        assert_eq!(world.get(0, 64, 0), 70 << 4);
        assert_eq!(world.signal_into((0, 64, 0), (1, 64, 0)), 0);
        assert!(!world.pending_buttons.contains_key(&(0, 64, 0)));
        assert_eq!(World::load(&path).unwrap().get(0, 64, 0), 70 << 4);
        fs::remove_file(path).unwrap();
    }

    /// REG-165 / #801: in 1.7.10 an Arrow activates wooden buttons only —
    /// stone buttons ignore projectiles — and an arrow-activated button
    /// stays pressed until the arrow despawns: one minute (1200 ticks),
    /// not the 30-tick hand press.
    #[test]
    fn arrow_presses_only_wooden_buttons_and_holds_one_minute() {
        let path = std::env::temp_dir().join(format!(
            "ir1710-b11-arrow-button-{}.irw",
            std::process::id()
        ));
        let staging = path.with_extension("tmp");
        let _ = fs::remove_file(&path);
        let _ = fs::remove_dir(&staging);
        let mut world = World::new();
        world.fluid_phase = 100;
        world.import_block(0, 64, 0, 143 << 4).unwrap();
        world.import_block(1, 64, 0, 77 << 4).unwrap();
        world.import_block(2, 64, 0, 1 << 4).unwrap();

        // Stone buttons, plain blocks and out-of-bounds cells reject.
        assert!(!world.press_button_by_arrow(&path, 1, 64, 0).unwrap());
        assert!(!world.press_button_by_arrow(&path, 2, 64, 0).unwrap());
        assert!(!world.press_button_by_arrow(&path, 3, 256, 0).unwrap());
        assert_eq!(world.get(1, 64, 0), 77 << 4);
        assert_eq!(world.get(2, 64, 0), 1 << 4);
        assert!(!world.pending_buttons.contains_key(&(1, 64, 0)));

        // A failed press save must not arm a release timer either.
        fs::create_dir(&staging).unwrap();
        assert!(world.press_button_by_arrow(&path, 0, 64, 0).is_err());
        assert_eq!(world.get(0, 64, 0), 143 << 4);
        assert!(!world.pending_buttons.contains_key(&(0, 64, 0)));
        fs::remove_dir(&staging).unwrap();

        // The wooden button presses, powers its neighbours at 15 and holds
        // for the vanilla arrow-despawn window.
        assert!(world.press_button_by_arrow(&path, 0, 64, 0).unwrap());
        assert_eq!(world.get(0, 64, 0), (143 << 4) | 8);
        assert_eq!(world.signal_into((0, 64, 0), (0, 64, 1)), 15);
        assert_eq!(world.pending_buttons.get(&(0, 64, 0)), Some(&1300));
        // A second arrow touching the held button changes nothing: no
        // re-save, no extended deadline.
        assert!(!world.press_button_by_arrow(&path, 0, 64, 0).unwrap());
        assert_eq!(world.pending_buttons.get(&(0, 64, 0)), Some(&1300));
        assert_eq!(World::load(&path).unwrap().get(0, 64, 0), (143 << 4) | 8);

        // The generic expiry sweep releases the press residue-free: pull
        // the deadline forward and one block_tick unwinds the state.
        world.pending_buttons.insert((0, 64, 0), world.fluid_phase);
        let changed = world.block_tick(&path, 64).unwrap();
        assert!(changed.contains(&(0, 64, 0)));
        assert_eq!(world.get(0, 64, 0), 143 << 4);
        assert_eq!(world.signal_into((0, 64, 0), (0, 64, 1)), 0);
        assert!(!world.pending_buttons.contains_key(&(0, 64, 0)));
        assert_eq!(World::load(&path).unwrap().get(0, 64, 0), 143 << 4);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn isolated_dust_powers_all_four_sides_but_straight_wire_does_not() {
        let mut world = World::new();
        world.import_block(0, 64, 0, (55 << 4) | 11).unwrap();
        for target in [(1, 64, 0), (-1, 64, 0), (0, 64, 1), (0, 64, -1)] {
            assert_eq!(world.signal_into((0, 64, 0), target), 11);
        }
        world.import_block(1, 64, 0, 55 << 4).unwrap();
        assert_eq!(world.signal_into((0, 64, 0), (-1, 64, 0)), 11);
        assert_eq!(world.signal_into((0, 64, 0), (1, 64, 0)), 11);
        assert_eq!(world.signal_into((0, 64, 0), (0, 64, 1)), 0);
        assert_eq!(world.signal_into((0, 64, 0), (0, 64, -1)), 0);
        assert_eq!(world.strong_signal_into((0, 64, 0), (0, 63, 0)), 11);
    }

    #[test]
    fn dust_corner_only_points_toward_connected_wire_directions() {
        let mut world = World::new();
        world.import_block(0, 64, 0, (55 << 4) | 9).unwrap();
        world.import_block(1, 64, 0, 55 << 4).unwrap();
        world.import_block(0, 64, -1, 55 << 4).unwrap();
        assert_eq!(world.signal_into((0, 64, 0), (1, 64, 0)), 9);
        assert_eq!(world.signal_into((0, 64, 0), (0, 64, -1)), 9);
        assert_eq!(world.signal_into((0, 64, 0), (-1, 64, 0)), 0);
        assert_eq!(world.signal_into((0, 64, 0), (0, 64, 1)), 0);
    }

    #[test]
    fn dust_connects_to_aligned_repeaters_and_climbs_single_step() {
        let mut world = World::new();
        world.import_block(0, 64, 0, (55 << 4) | 13).unwrap();
        world.import_block(1, 64, 0, (93 << 4) | 1).unwrap();
        assert_eq!(world.signal_into((0, 64, 0), (0, 64, 1)), 0);
        world.import_block(1, 64, 0, (93 << 4) | 2).unwrap();
        assert_eq!(world.signal_into((0, 64, 0), (0, 64, 1)), 13);
        world.import_block(1, 64, 0, 1 << 4).unwrap();
        world.import_block(1, 65, 0, 55 << 4).unwrap();
        assert!(world.dust_connects_to(0, 64, 0, 1, 0));
        world.import_block(0, 65, 0, 1 << 4).unwrap();
        assert!(!world.dust_connects_to(0, 64, 0, 1, 0));
    }

    #[test]
    fn torch_support_direction_matches_legacy_metadata() {
        for (metadata, support) in [
            (1u16, (-1, 64, 0)),
            (2, (1, 64, 0)),
            (3, (0, 64, -1)),
            (4, (0, 64, 1)),
            (5, (0, 63, 0)),
        ] {
            assert_eq!(redstone_torch_support(0, 64, 0, metadata), support);
        }
    }

    #[test]
    fn lever_strongly_powers_only_its_eight_legacy_attachment_variants() {
        for (metadata, support) in [
            (0u16, (0, 65, 0)),
            (7, (0, 65, 0)),
            (1, (-1, 64, 0)),
            (2, (1, 64, 0)),
            (3, (0, 64, -1)),
            (4, (0, 64, 1)),
            (5, (0, 63, 0)),
            (6, (0, 63, 0)),
        ] {
            let mut world = World::new();
            world.import_block(0, 63, 0, 0).unwrap();
            world
                .import_block(support.0, support.1, support.2, 1 << 4)
                .unwrap();
            let lever = (69 << 4) | metadata;
            world.import_block(0, 64, 0, lever).unwrap();
            assert_eq!(world.strong_signal_into((0, 64, 0), support), 0);
            assert_eq!(world.signal_into((0, 64, 0), support), 0);
            world.import_block(0, 64, 0, lever | 8).unwrap();
            assert_eq!(world.strong_signal_into((0, 64, 0), support), 15);
            assert_eq!(world.signal_into((0, 64, 0), support), 15);
            assert_eq!(
                world.strong_signal_into((0, 64, 0), (0, 64, 2)),
                0,
                "lever state {metadata} strongly powers an unrelated side"
            );
        }
    }

    #[test]
    fn torch_inverts_powered_attachment_after_two_world_ticks() {
        let path =
            std::env::temp_dir().join(format!("ir1710-torch-invert-{}.irw", std::process::id()));
        let _ = fs::remove_file(&path);
        let mut world = World::new();
        // Torch stands on a stone support. A lever fixed to its west face
        // strongly powers that support, but not the torch itself.
        world.update_and_save(&path, 0, 64, 0, 1 << 4).unwrap();
        world
            .update_and_save(&path, 0, 65, 0, (76 << 4) | 5)
            .unwrap();
        world
            .update_and_save(&path, -1, 64, 0, (69 << 4) | 2)
            .unwrap();
        assert_eq!(world.signal_into((0, 65, 0), (1, 65, 0)), 15);
        world
            .update_and_save(&path, -1, 64, 0, (69 << 4) | 10)
            .unwrap();
        world.block_tick(&path, 64).unwrap();
        world.block_tick(&path, 64).unwrap();
        assert_eq!(world.get(0, 65, 0) >> 4, 76);
        world.block_tick(&path, 64).unwrap();
        assert_eq!(world.get(0, 65, 0), (75 << 4) | 5);
        assert_eq!(world.signal_into((0, 65, 0), (1, 65, 0)), 0);
        world
            .update_and_save(&path, -1, 64, 0, (69 << 4) | 2)
            .unwrap();
        for _ in 0..3 {
            world.block_tick(&path, 64).unwrap();
        }
        assert_eq!(world.get(0, 65, 0), (76 << 4) | 5);
        let restored = World::load(&path).unwrap();
        assert_eq!(restored.get(0, 65, 0), (76 << 4) | 5);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn torch_burns_out_after_eight_shutoffs_in_sixty_ticks_then_recovers() {
        let path = std::env::temp_dir().join(format!(
            "ir1710-torch-burnout-{}-{:?}.irw",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_file(&path);
        let mut world = World::new();
        world.update_and_save(&path, 0, 64, 0, 1 << 4).unwrap();
        world
            .update_and_save(&path, 0, 65, 0, (76 << 4) | 5)
            .unwrap();
        for cycle in 0..8 {
            // Wall-mounted lever strongly powers the torch's stone support.
            world
                .update_and_save(&path, -1, 64, 0, (69 << 4) | 10)
                .unwrap();
            for _ in 0..3 {
                world.block_tick(&path, 128).unwrap();
            }
            assert_eq!(world.get(0, 65, 0) >> 4, 75);
            world
                .update_and_save(&path, -1, 64, 0, (69 << 4) | 2)
                .unwrap();
            for _ in 0..3 {
                world.block_tick(&path, 128).unwrap();
            }
            assert_eq!(
                world.get(0, 65, 0) >> 4,
                if cycle < 7 { 76 } else { 75 },
                "unexpected torch state after cycle {cycle}"
            );
        }
        assert!(world.torch_burnout_until.contains_key(&(0, 65, 0)));
        for _ in 0..10 {
            world.block_tick(&path, 128).unwrap();
        }
        assert_eq!(world.get(0, 65, 0) >> 4, 75);
        for _ in 0..160 {
            world.block_tick(&path, 128).unwrap();
        }
        assert_eq!(world.get(0, 65, 0) >> 4, 76);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn powered_support_below_dust_feeds_full_strength_without_a_side_wire() {
        let path =
            std::env::temp_dir().join(format!("ir1710-dust-vertical-{}.irw", std::process::id()));
        let _ = fs::remove_file(&path);
        let mut world = World::new();
        world.update_and_save(&path, 0, 64, 0, 152 << 4).unwrap();
        world.update_and_save(&path, 0, 65, 0, 55 << 4).unwrap();
        world.update_and_save(&path, 1, 64, 0, 1 << 4).unwrap();
        world.update_and_save(&path, 1, 65, 0, 55 << 4).unwrap();
        world.update_and_save(&path, 2, 64, 0, 1 << 4).unwrap();
        world.update_and_save(&path, 2, 65, 0, 55 << 4).unwrap();
        world.block_tick(&path, 64).unwrap();
        assert_eq!(world.get(0, 65, 0) & 15, 15);
        world.block_tick(&path, 64).unwrap();
        // The redstone block also strongly powers the adjacent support,
        // so its first wire is directly energized at 15, not attenuated.
        assert_eq!(world.get(1, 65, 0) & 15, 15);
        for _ in 0..3 {
            world.block_tick(&path, 64).unwrap();
        }
        assert_eq!(world.get(2, 65, 0) & 15, 14);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn redstone_dust_strongly_powers_its_support_but_not_side_blocks() {
        let mut w = World::new();
        w.import_block(0, 64, 0, (55 << 4) | 9).unwrap();
        w.import_block(0, 63, 0, 1 << 4).unwrap();
        assert_eq!(w.strong_signal_into((0, 64, 0), (0, 63, 0)), 9);
        assert_eq!(w.signal_into((0, 63, 0), (1, 63, 0)), 9);
        for target in [(1, 64, 0), (-1, 64, 0), (0, 64, 1), (0, 64, -1), (0, 65, 0)] {
            assert_eq!(w.strong_signal_into((0, 64, 0), target), 0);
        }
        // Signal strength still determines the current carried through a cube.
        w.import_block(0, 64, 0, 55 << 4).unwrap();
        assert_eq!(w.signal_into((0, 63, 0), (1, 63, 0)), 0);
    }

    #[test]
    fn redstone_dust_never_weakly_powers_block_directly_above() {
        for strength in [0u16, 1, 7, 15] {
            let mut w = World::new();
            w.import_block(0, 63, 0, 1 << 4).unwrap();
            w.import_block(0, 64, 0, (55 << 4) | strength).unwrap();
            assert_eq!(
                w.signal_into((0, 64, 0), (0, 65, 0)),
                0,
                "dust strength {strength} must not power the block above"
            );
            assert!(!w.power_into((0, 64, 0), (0, 65, 0)));
            assert!(!w.powered_near(0, 65, 0));
            assert_eq!(
                w.signal_into((0, 64, 0), (1, 64, 0)),
                strength as u8,
                "horizontal dust output must be preserved"
            );
            assert_eq!(
                w.strong_signal_into((0, 64, 0), (0, 63, 0)),
                strength as u8,
                "dust must continue to strongly power its support"
            );
        }
    }

    #[test]
    fn vanilla_full_cubes_conduct_strong_redstone_but_partial_blocks_do_not() {
        let mut w = World::new();
        // Wool, double wooden slabs, quartz ore, newer logs, hay bales and
        // uncolored hardened clay are full opaque cubes in Java 1.7.10.
        // They must relay strong power just like stone.
        w.import_block(0, 65, 0, 152 << 4).unwrap();
        for id in [
            1u16, 21, 23, 25, 35, 84, 91, 97, 123, 124, 125, 153, 158, 162, 170, 172,
        ] {
            w.import_block(0, 64, 0, id << 4).unwrap();
            assert_eq!(
                w.signal_into((0, 64, 0), (1, 64, 0)),
                15,
                "full opaque block {id} should relay strong power"
            );
        }
        // Glass, wooden stairs and single slabs cannot relay it.
        for id in [20u16, 53, 44] {
            w.import_block(0, 64, 0, id << 4).unwrap();
            assert_eq!(
                w.signal_into((0, 64, 0), (1, 64, 0)),
                0,
                "non-full block {id} must not relay strong power"
            );
        }
    }

    #[test]
    fn opaque_device_blocks_relay_directional_strong_repeater_power() {
        let mut w = World::new();
        w.import_block(-1, 64, 0, (94 << 4) | 1).unwrap();
        // The repeater strongly powers the east face of the solid cube.
        // Jukeboxes, lamps and droppers must not block that power.
        for id in [21u16, 84, 91, 97, 123, 124, 158] {
            w.import_block(0, 64, 0, id << 4).unwrap();
            assert_eq!(
                w.signal_into((0, 64, 0), (1, 64, 0)),
                15,
                "opaque block {id} should relay repeater power"
            );
            assert_eq!(
                w.signal_into((0, 64, 0), (0, 65, 0)),
                15,
                "opaque block {id} should relay power upward"
            );
        }
        w.import_block(-1, 64, 0, (93 << 4) | 1).unwrap();
        assert_eq!(w.signal_into((0, 64, 0), (1, 64, 0)), 0);
    }

    #[test]
    fn powered_repeater_only_outputs_in_its_facing_direction() {
        let mut w = World::new();
        w.import_block(0, 64, 0, (94 << 4) | 1).unwrap();
        assert!(w.power_into((0, 64, 0), (1, 64, 0)));
        for target in [(-1, 64, 0), (0, 64, -1), (0, 64, 1), (0, 65, 0)] {
            assert!(!w.power_into((0, 64, 0), target));
        }
        assert!(w.powered_near(1, 64, 0));
        assert!(!w.powered_near(-1, 64, 0));
        assert!(!w.powered_near(0, 64, 1));
    }

    #[test]
    fn redstone_torch_weak_power_is_adjacent_and_excludes_attached_face() {
        for (meta, backing) in [
            (1u16, (-1, 64, 0)),
            (2, (1, 64, 0)),
            (3, (0, 64, -1)),
            (4, (0, 64, 1)),
            (5, (0, 63, 0)),
        ] {
            let mut world = World::new();
            world.import_block(0, 64, 0, (76 << 4) | meta).unwrap();
            for target in [
                (-1, 64, 0),
                (1, 64, 0),
                (0, 64, -1),
                (0, 64, 1),
                (0, 65, 0),
                (0, 63, 0),
            ] {
                let expected = if target == backing { 0 } else { 15 };
                assert_eq!(
                    world.signal_into((0, 64, 0), target),
                    expected,
                    "torch orientation {meta}, target {target:?}"
                );
                assert_eq!(
                    world.strong_signal_into((0, 64, 0), target),
                    if target == (0, 65, 0) { 15 } else { 0 }
                );
            }
            for far in [(2, 64, 0), (0, 66, 0), (1, 65, 0)] {
                assert_eq!(world.signal_into((0, 64, 0), far), 0);
            }
            world.import_block(0, 64, 0, (75 << 4) | meta).unwrap();
            assert_eq!(world.signal_into((0, 64, 0), (0, 65, 0)), 0);
            assert_eq!(world.strong_signal_into((0, 64, 0), (0, 65, 0)), 0);
        }
    }

    #[test]
    fn redstone_torch_does_not_weakly_power_its_support() {
        let mut w = World::new();
        for (meta, support) in [
            (1, (-1, 64, 0)),
            (2, (1, 64, 0)),
            (3, (0, 64, -1)),
            (4, (0, 64, 1)),
            (5, (0, 63, 0)),
        ] {
            w.import_block(0, 64, 0, (76 << 4) | meta).unwrap();
            assert_eq!(w.signal_into((0, 64, 0), support), 0);
            assert_eq!(w.signal_into((0, 64, 0), (0, 65, 0)), 15);
            assert_eq!(w.strong_signal_into((0, 64, 0), (0, 65, 0)), 15);
        }
    }

    #[test]
    fn repeater_locks_when_a_powered_side_repeater_points_into_it() {
        let mut w = World::new();
        w.import_block(0, 64, 0, (93 << 4) | 1).unwrap();
        w.import_block(0, 64, 1, 94 << 4).unwrap(); // north-facing side lock
        assert!(w.repeater_locked(0, 64, 0, 1));
        w.import_block(0, 64, 1, 93 << 4).unwrap();
        assert!(!w.repeater_locked(0, 64, 0, 1));
        w.import_block(0, 64, 1, (94 << 4) | 2).unwrap();
        assert!(!w.repeater_locked(0, 64, 0, 1));
    }

    #[test]
    fn comparator_side_output_locks_repeater_only_when_facing_and_powered() {
        let mut w = World::new();
        // East-facing repeater: its south-side comparator must face north.
        w.import_block(0, 64, 0, (93 << 4) | 1).unwrap();
        w.import_block(0, 64, 1, 150 << 4).unwrap();
        w.comparator_outputs.insert((0, 64, 1), 9);
        assert!(w.repeater_locked(0, 64, 0, 1));

        // A zero-strength comparator does not lock, even if its block is on.
        w.comparator_outputs.insert((0, 64, 1), 0);
        assert!(!w.repeater_locked(0, 64, 0, 1));

        // Comparator output pointing away from the repeater cannot lock it.
        w.comparator_outputs.insert((0, 64, 1), 9);
        w.import_block(0, 64, 1, (150 << 4) | 2).unwrap();
        assert!(!w.repeater_locked(0, 64, 0, 1));

        // An unpowered comparator does not lock the repeater.
        w.import_block(0, 64, 1, 149 << 4).unwrap();
        assert!(!w.repeater_locked(0, 64, 0, 1));
    }

    #[test]
    fn repeater_has_two_tick_minimum_delay_and_blocks_side_output() {
        let path =
            std::env::temp_dir().join(format!("ir1710-redstone-facing-{}.irw", std::process::id()));
        let _ = fs::remove_file(&path);
        let mut w = World::new();
        w.update_and_save(&path, -1, 64, 0, (69 << 4) | 13).unwrap();
        w.update_and_save(&path, 0, 64, 0, (93 << 4) | 1).unwrap();
        w.update_and_save(&path, 1, 64, 0, 55 << 4).unwrap();
        w.update_and_save(&path, 0, 64, 1, 55 << 4).unwrap();
        w.block_tick(&path, 64).unwrap();
        w.block_tick(&path, 64).unwrap();
        assert_eq!(w.get(0, 64, 0) >> 4, 93);
        assert_eq!(w.get(1, 64, 0) & 15, 0);
        w.block_tick(&path, 64).unwrap();
        assert_eq!(w.get(0, 64, 0) >> 4, 94);
        w.block_tick(&path, 64).unwrap();
        assert_eq!(w.get(1, 64, 0) & 15, 15);
        assert_eq!(w.get(0, 64, 1) & 15, 0);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn comparators_read_block_analog_overrides_without_powering_dust() {
        let mut w = World::new();
        let rear = (-1, 64, 0);
        let target = (0, 64, 0);
        for (block, expected) in [
            ((92 << 4), 0), // 1.7.10 cake: no comparator override.
            ((92 << 4) | 5, 0),
            ((92 << 4) | 6, 0), // Invalid/over-eaten legacy metadata.
            ((92 << 4) | 7, 0),
            ((92 << 4) | 15, 0),
            ((118 << 4) | 3, 3),
            ((118 << 4), 0),
            ((120 << 4) | 4, 15),
            ((120 << 4), 0),
        ] {
            w.import_block(rear.0, rear.1, rear.2, block).unwrap();
            assert_eq!(w.comparator_rear_input(rear, target), expected);
            assert_eq!(w.signal_into(rear, target), 0);
        }
    }

    #[test]
    fn reg166_cake_bites_do_not_power_comparator_in_java_1_7_10() {
        // Java 1.7.10 cake has six edible slices but NO comparator override.
        // Snapshot 14w28a first added cake analog output for Java 1.8.
        // The last cake bite still removes the block completely.
        // Each test uses a create-only scratch world, never an existing save.
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("ir1710-reg166-cake-{}-{stamp}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("cake.irw");
        let mut world = World::new();

        // Comparator faces east; cake is immediately behind it to the west.
        // Both require an actual supporting block, otherwise a broken
        // comparator would also report zero and make the test vacuously pass.
        world.update_and_save(&path, 0, 63, 0, 1 << 4).unwrap();
        world.update_and_save(&path, -1, 63, 0, 1 << 4).unwrap();
        world
            .update_and_save(&path, 0, 64, 0, (149 << 4) | 1)
            .unwrap();
        world.update_and_save(&path, -1, 64, 0, 92 << 4).unwrap();
        for bites in 0u16..=5 {
            let cake = (92 << 4) | bites;
            assert!(world.update_and_save(&path, -1, 64, 0, cake).unwrap() || bites == 0);
            for _ in 0..4 {
                world.block_tick(&path, 64).unwrap();
            }
            assert!(
                matches!(world.get(0, 64, 0) >> 4, 149 | 150),
                "comparator disappeared instead of remaining at zero output"
            );
            assert_eq!(
                world.comparator_rear_input((-1, 64, 0), (0, 64, 0)),
                0,
                "1.7.10 cake unexpectedly supplied comparator power after {bites} bites"
            );
            assert_eq!(
                world
                    .comparator_outputs
                    .get(&(0, 64, 0))
                    .copied()
                    .unwrap_or(0),
                0,
                "1.7.10 cake unexpectedly powered comparator after {bites} bites"
            );
            assert_eq!(
                world.signal_into((-1, 64, 0), (0, 64, 0)),
                0,
                "cake must neither power a comparator nor output ordinary redstone power"
            );
            let persisted = World::load(&path).unwrap();
            assert_eq!(persisted.get(-1, 64, 0), cake);
            assert!(
                matches!(persisted.get(0, 64, 0) >> 4, 149 | 150),
                "comparator must survive each snapshot"
            );
        }

        // The sixth bite removes the cake, and the comparator must decay to 0.
        world.update_and_save(&path, -1, 64, 0, 0).unwrap();
        for _ in 0..4 {
            world.block_tick(&path, 64).unwrap();
        }
        assert_eq!(
            world
                .comparator_outputs
                .get(&(0, 64, 0))
                .copied()
                .unwrap_or(0),
            0
        );
        assert_eq!(World::load(&path).unwrap().get(-1, 64, 0), 0);

        // Reload a partially eaten cake; no analog output may appear.
        world
            .update_and_save(&path, -1, 64, 0, (92 << 4) | 3)
            .unwrap();
        let mut reloaded = World::load(&path).unwrap();
        for _ in 0..4 {
            reloaded.block_tick(&path, 64).unwrap();
        }
        assert!(
            matches!(reloaded.get(0, 64, 0) >> 4, 149 | 150),
            "reloaded comparator unexpectedly disappeared"
        );
        assert_eq!(
            reloaded
                .comparator_outputs
                .get(&(0, 64, 0))
                .copied()
                .unwrap_or(0),
            0
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn comparator_reads_override_through_one_solid_block_only() {
        let mut w = World::new();
        let comparator = (0, 64, 0);
        let intermediate = (-1, 64, 0);
        let inventory = (-2, 64, 0);
        w.import_block(intermediate.0, intermediate.1, intermediate.2, 1 << 4)
            .unwrap();
        w.import_block(inventory.0, inventory.1, inventory.2, 23 << 4)
            .unwrap();
        w.device_comparator_inputs.insert((-2, 64, 0), 9);
        assert_eq!(w.comparator_rear_input(intermediate, comparator), 9);
        // Inventory overrides never power ordinary dust through stone.
        assert_eq!(w.signal_into(inventory, intermediate), 0);

        // A transparent block cannot bridge the comparator to an inventory.
        w.import_block(intermediate.0, intermediate.1, intermediate.2, 20 << 4)
            .unwrap();
        assert_eq!(w.comparator_rear_input(intermediate, comparator), 0);

        // A second opaque block does not extend the override lookup.
        w.import_block(intermediate.0, intermediate.1, intermediate.2, 1 << 4)
            .unwrap();
        w.import_block(inventory.0, inventory.1, inventory.2, 1 << 4)
            .unwrap();
        w.import_block(-3, 64, 0, 23 << 4).unwrap();
        w.device_comparator_inputs.insert((-3, 64, 0), 11);
        assert_eq!(w.comparator_rear_input(intermediate, comparator), 0);
    }

    #[test]
    fn comparator_direct_analog_override_takes_precedence_over_redstone() {
        let mut w = World::new();
        let comparator = (0, 64, 0);
        let rear = (-1, 64, 0);
        w.import_block(rear.0, rear.1, rear.2, (118 << 4) | 2)
            .unwrap();
        assert_eq!(w.comparator_rear_input(rear, comparator), 2);
        w.import_block(rear.0, rear.1, rear.2, 23 << 4).unwrap();
        w.device_comparator_inputs.insert((-1, 64, 0), 6);
        assert_eq!(w.comparator_rear_input(rear, comparator), 6);
    }

    #[test]
    fn comparator_reads_container_analog_snapshots_without_powering_dust() {
        // The 20TPS worker currently supplies dispenser/dropper snapshots.
        // Other container snapshots can use the same input path when wired.
        for id in [23u16, 54, 61, 62, 146, 154, 158] {
            let mut w = World::new();
            let rear = (-1, 64, 0);
            let comparator = (0, 64, 0);
            w.import_block(rear.0, rear.1, rear.2, id << 4).unwrap();
            w.device_comparator_inputs.insert((-1, 64, 0), 9);
            assert_eq!(
                w.comparator_rear_input(rear, comparator),
                9,
                "container {id} must expose its analog inventory signal"
            );
            assert_eq!(
                w.signal_into(rear, comparator),
                0,
                "container {id} must not emit ordinary redstone power"
            );
            w.device_comparator_inputs.remove(&(-1, 64, 0));
            assert_eq!(
                w.comparator_rear_input(rear, comparator),
                0,
                "container {id} must reset when its inventory becomes empty"
            );
        }
    }

    #[test]
    fn comparator_device_to_hopper_replacement_does_not_reuse_stale_inventory() {
        let mut w = World::new();
        let pos = (-1, 64, 0);
        let key = (-1, 64u8, 0);
        w.import_block(pos.0, pos.1, pos.2, 23 << 4).unwrap();

        let mut dispenser = BTreeMap::new();
        dispenser.insert(key, 12);
        w.set_inventory_comparator_inputs(
            dispenser.clone(),
            BTreeMap::new(),
            BTreeMap::new(),
            BTreeMap::new(),
        );
        assert_eq!(w.comparator_rear_input(pos, (0, 64, 0)), 12);

        // The old dispenser's persisted inventory must not power a hopper.
        w.import_block(pos.0, pos.1, pos.2, 154 << 4).unwrap();
        w.set_inventory_comparator_inputs(
            dispenser,
            BTreeMap::new(),
            BTreeMap::new(),
            BTreeMap::new(),
        );
        assert_eq!(w.comparator_rear_input(pos, (0, 64, 0)), 0);

        let mut hopper = BTreeMap::new();
        hopper.insert(key, 7);
        w.set_inventory_comparator_inputs(
            BTreeMap::new(),
            BTreeMap::new(),
            BTreeMap::new(),
            hopper.clone(),
        );
        assert_eq!(w.comparator_rear_input(pos, (0, 64, 0)), 7);

        // The reverse replacement must not leak a hopper's old analog level.
        w.import_block(pos.0, pos.1, pos.2, 158 << 4).unwrap();
        w.set_inventory_comparator_inputs(
            BTreeMap::new(),
            BTreeMap::new(),
            BTreeMap::new(),
            hopper,
        );
        assert_eq!(w.comparator_rear_input(pos, (0, 64, 0)), 0);
    }

    #[test]
    fn comparator_live_snapshots_ignore_stale_storage_at_replaced_blocks() {
        let mut w = World::new();
        let pos = (-1, 64, 0);
        w.import_block(pos.0, pos.1, pos.2, 54 << 4).unwrap();
        let mut chest = BTreeMap::new();
        chest.insert((-1, 64, 0), 9);
        w.set_inventory_comparator_inputs(
            BTreeMap::new(),
            chest.clone(),
            BTreeMap::new(),
            BTreeMap::new(),
        );
        assert_eq!(w.comparator_rear_input(pos, (0, 64, 0)), 9);
        w.import_block(pos.0, pos.1, pos.2, 154 << 4).unwrap();
        w.set_inventory_comparator_inputs(BTreeMap::new(), chest, BTreeMap::new(), BTreeMap::new());
        assert_eq!(w.comparator_rear_input(pos, (0, 64, 0)), 0);
        let mut hopper = BTreeMap::new();
        hopper.insert((-1, 64, 0), 6);
        w.set_inventory_comparator_inputs(
            BTreeMap::new(),
            BTreeMap::new(),
            BTreeMap::new(),
            hopper,
        );
        assert_eq!(w.comparator_rear_input(pos, (0, 64, 0)), 6);
    }

    #[test]
    fn comparator_inventory_snapshots_cannot_exceed_vanilla_signal_strength() {
        let mut w = World::new();
        w.import_block(-1, 64, 0, 23 << 4).unwrap();
        let mut inputs = BTreeMap::new();
        inputs.insert((-1, 64, 0), u8::MAX);
        w.set_device_comparator_inputs(inputs);
        assert_eq!(w.device_comparator_inputs.get(&(-1, 64, 0)), Some(&15));
        assert_eq!(w.comparator_rear_input((-1, 64, 0), (0, 64, 0)), 15);
        assert_eq!(w.signal_into((-1, 64, 0), (0, 64, 0)), 0);

        // The same cap applies when reading through one opaque block.
        w.import_block(-1, 64, 0, 1 << 4).unwrap();
        w.import_block(-2, 64, 0, 158 << 4).unwrap();
        let mut inputs = BTreeMap::new();
        inputs.insert((-2, 64, 0), 200);
        w.set_device_comparator_inputs(inputs);
        assert_eq!(w.comparator_rear_input((-1, 64, 0), (0, 64, 0)), 15);

        // Valid analog values remain unchanged, including zero.
        let mut inputs = BTreeMap::new();
        inputs.insert((-2, 64, 0), 7);
        w.set_device_comparator_inputs(inputs);
        assert_eq!(w.comparator_rear_input((-1, 64, 0), (0, 64, 0)), 7);
        let mut inputs = BTreeMap::new();
        inputs.insert((-2, 64, 0), 0);
        w.set_device_comparator_inputs(inputs);
        assert_eq!(w.comparator_rear_input((-1, 64, 0), (0, 64, 0)), 0);
    }

    #[test]
    fn comparator_reads_container_analog_through_one_opaque_block() {
        for id in [54u16, 61, 62, 146, 154] {
            let mut w = World::new();
            w.import_block(-1, 64, 0, 1 << 4).unwrap();
            w.import_block(-2, 64, 0, id << 4).unwrap();
            w.device_comparator_inputs.insert((-2, 64, 0), 6);
            assert_eq!(
                w.comparator_rear_input((-1, 64, 0), (0, 64, 0)),
                6,
                "container {id} must be readable through one opaque block"
            );
            w.import_block(-1, 64, 0, 20 << 4).unwrap();
            assert_eq!(
                w.comparator_rear_input((-1, 64, 0), (0, 64, 0)),
                0,
                "glass must not bridge container {id} analog input"
            );
        }
    }

    #[test]
    fn comparator_compare_and_subtract_modes_preserve_analog_strength() {
        // Every vanilla redstone strength must be handled without wrapping.
        for rear in 0..=15u8 {
            for side in 0..=15u8 {
                assert_eq!(
                    comparator_strength(rear, side, false),
                    if rear >= side { rear } else { 0 }
                );
                assert_eq!(
                    comparator_strength(rear, side, true),
                    rear.saturating_sub(side)
                );
            }
        }

        let path = std::env::temp_dir().join(format!(
            "ir1710-comparator-modes-{}.irw",
            std::process::id()
        ));
        let _ = fs::remove_file(&path);
        let mut w = World::new();
        // Facing east: rear is west, and the side input is south.
        // Use a pre-energized weighted pressure plate as a stable side input.
        // Unpowered dust decays, while daylight sensors are recalculated by
        // the day/night cycle; neither holds an arbitrary analog test value.
        w.update_and_save(&path, 0, 64, 0, (149 << 4) | 1).unwrap();
        // Weighted pressure plate supplies 14 (cake did not in Java 1.7.10).
        w.update_and_save(&path, -1, 64, 0, (148 << 4) | 14)
            .unwrap();
        w.update_and_save(&path, 0, 64, 1, (147 << 4) | 5).unwrap();
        for _ in 0..3 {
            w.block_tick(&path, 64).unwrap();
        }
        assert_eq!(w.comparator_outputs.get(&(0, 64, 0)), Some(&14));

        // Interacting with the comparator switches it to subtraction mode.
        assert_eq!(
            w.interact_device(&path, 0, 64, 0).unwrap(),
            vec![(0, 64, 0)]
        );
        for _ in 0..3 {
            w.block_tick(&path, 64).unwrap();
        }
        assert_eq!(w.comparator_outputs.get(&(0, 64, 0)), Some(&9));

        // Stronger side input must turn the comparator off in subtract mode.
        w.update_and_save(&path, 0, 64, 1, (147 << 4) | 15).unwrap();
        for _ in 0..3 {
            w.block_tick(&path, 64).unwrap();
        }
        // Zero-strength outputs may be omitted from the sparse output map.
        assert_eq!(
            w.comparator_outputs.get(&(0, 64, 0)).copied().unwrap_or(0),
            0
        );
        assert_eq!(w.get(0, 64, 0) >> 4, 149);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn cauldron_level_reaches_comparator_after_two_tick_delay() {
        let path = std::env::temp_dir().join(format!(
            "ir1710-comparator-cauldron-{}.irw",
            std::process::id()
        ));
        let _ = fs::remove_file(&path);
        let mut w = World::new();
        w.update_and_save(&path, 0, 64, 0, (149 << 4) | 1).unwrap();
        w.update_and_save(&path, -1, 64, 0, (118 << 4) | 3).unwrap();
        for _ in 0..3 {
            w.block_tick(&path, 64).unwrap();
        }
        assert_eq!(w.get(0, 64, 0) >> 4, 150);
        assert_eq!(w.comparator_outputs.get(&(0, 64, 0)), Some(&3));
        w.update_and_save(&path, -1, 64, 0, (118 << 4) | 1).unwrap();
        for _ in 0..3 {
            w.block_tick(&path, 64).unwrap();
        }
        assert_eq!(w.comparator_outputs.get(&(0, 64, 0)), Some(&1));
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn wooden_door_clicks_on_either_half_persist_and_resync_both_halves() {
        let path = std::env::temp_dir().join(format!(
            "ir1710-door-toggle-sync-{}.irw",
            std::process::id()
        ));
        let _ = fs::remove_file(&path);
        let mut world = World::new();
        assert!(world.place_door(&path, 0, 64, 0, 64, 0).unwrap());
        let closed_lower = world.get(0, 64, 0);
        let upper = world.get(0, 65, 0);
        assert_eq!(
            world.interact_device(&path, 0, 65, 0).unwrap(),
            vec![(0, 64, 0), (0, 65, 0)]
        );
        assert_eq!(world.get(0, 64, 0), closed_lower ^ 4);
        assert_eq!(world.get(0, 65, 0), upper);
        assert_eq!(World::load(&path).unwrap().get(0, 64, 0), closed_lower ^ 4);
        assert_eq!(
            world.interact_device(&path, 0, 64, 0).unwrap(),
            vec![(0, 64, 0), (0, 65, 0)]
        );
        assert_eq!(world.get(0, 64, 0), closed_lower);
        assert_eq!(World::load(&path).unwrap().get(0, 64, 0), closed_lower);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn door_hinge_uses_adjacent_walls_and_neighboring_doors() {
        let path =
            std::env::temp_dir().join(format!("ir1710-door-hinge-{}.irw", std::process::id()));
        let _ = fs::remove_file(&path);
        let mut world = World::new();
        // Facing 0 has side cells at z=-1 and z=+1. A solid wall
        // on the right selects top-half hinge bit 0.
        world.import_block(0, 64, 1, 1 << 4).unwrap();
        world.import_block(0, 65, 1, 1 << 4).unwrap();
        assert!(world.place_door(&path, 0, 64, 0, 64, 0).unwrap());
        assert_eq!(world.get(0, 65, 0) & 9, 9);
        assert_eq!(World::load(&path).unwrap().get(0, 65, 0) & 9, 9);
        fs::remove_file(&path).unwrap();

        let mut paired = World::new();
        assert!(paired.place_door(&path, 0, 64, -1, 64, 0).unwrap());
        assert!(paired.place_door(&path, 0, 64, 0, 64, 0).unwrap());
        assert_eq!(paired.get(0, 65, 0) & 9, 9);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn piston_breaks_fragile_natural_blocks_instead_of_translating_them() {
        // These blocks have the vanilla destroy reaction, even when some
        // (leaves and cocoa) were previously classified as immovable.
        for id in [18u16, 30, 51, 81, 111, 127] {
            assert!(piston_breakable(id << 4), "block {id} must break on push");
            for preceding_stone in [false, true] {
                let mut world = World::new();
                let piston = (33 << 4) | 5; // East-facing normal piston.
                world.import_block(-2, 64, 0, (69 << 4) | 8).unwrap();
                world.import_block(-1, 64, 0, piston).unwrap();
                if preceding_stone {
                    world.import_block(0, 64, 0, 1 << 4).unwrap();
                }
                let target_x = if preceding_stone { 1 } else { 0 };
                world.import_block(target_x, 64, 0, id << 4).unwrap();

                let mut changes = BTreeMap::new();
                world.push_piston(-1, 64, 0, piston, &mut changes);
                assert_eq!(changes.get(&(-1, 64, 0)), Some(&(piston | 8)));
                assert_eq!(changes.get(&(0, 64, 0)), Some(&((34 << 4) | 5)));
                if preceding_stone {
                    assert_eq!(changes.get(&(1, 64, 0)), Some(&(1 << 4)));
                }
                assert!(
                    !changes.values().any(|state| state >> 4 == id),
                    "block {id} must not be translated"
                );
            }

            // A sticky piston must leave fragile blocks behind on retract.
            let mut world = World::new();
            let piston = (29 << 4) | 13;
            world.import_block(0, 64, 0, piston).unwrap();
            world.import_block(1, 64, 0, (34 << 4) | 5).unwrap();
            world.import_block(2, 64, 0, id << 4).unwrap();
            let mut changes = BTreeMap::new();
            world.push_piston(0, 64, 0, piston, &mut changes);
            assert_eq!(changes.get(&(0, 64, 0)), Some(&((29 << 4) | 5)));
            assert_eq!(changes.get(&(1, 64, 0)), Some(&0));
            assert!(!changes.contains_key(&(2, 64, 0)));
        }
    }

    #[test]
    fn piston_rejects_registered_tile_entities_and_keeps_solid_blocks_movable() {
        for id in [
            23, 25, 52, 54, 61, 62, 84, 116, 117, 130, 137, 138, 140, 144, 146, 151, 154, 158,
        ] {
            assert!(!movable(id << 4), "tile entity block {id} must not move");
        }
        assert!(movable(1 << 4));
        assert!(movable(5 << 4));
    }

    #[test]
    fn retracted_pistons_are_pushable_but_extended_ones_are_not() {
        for id in [29u16, 33] {
            let retracted = (id << 4) | 2;
            assert!(movable(retracted));
            assert!(!movable(retracted | 8));
            let mut world = World::new();
            let drive = (33 << 4) | 5;
            world.import_block(-2, 64, 0, (69 << 4) | 8).unwrap();
            world.import_block(-1, 64, 0, drive).unwrap();
            world.import_block(0, 64, 0, retracted).unwrap();
            let mut changes = BTreeMap::new();
            world.push_piston(-1, 64, 0, drive, &mut changes);
            assert_eq!(changes.get(&(1, 64, 0)), Some(&retracted));
            assert_eq!(changes.get(&(0, 64, 0)), Some(&((34 << 4) | 5)));
        }
    }

    #[test]
    fn sticky_piston_head_has_correct_legacy_metadata() {
        let mut world = World::new();
        let sticky = (29 << 4) | 5;
        world.import_block(-1, 64, 0, (69 << 4) | 8).unwrap();
        world.import_block(0, 64, 0, sticky).unwrap();
        let mut changes = BTreeMap::new();
        world.push_piston(0, 64, 0, sticky, &mut changes);
        assert_eq!(changes.get(&(1, 64, 0)), Some(&((34 << 4) | 13)));
    }

    #[test]
    fn power_only_in_front_of_piston_does_not_activate_it() {
        let mut world = World::new();
        let piston = (33 << 4) | 5;
        world.import_block(0, 64, 0, piston).unwrap();
        world.import_block(1, 64, 0, 152 << 4).unwrap();
        let mut changes = BTreeMap::new();
        world.push_piston(0, 64, 0, piston, &mut changes);
        assert!(changes.is_empty());
    }

    #[test]
    fn piston_defers_when_another_device_claimed_its_write_set() {
        let mut world = World::new();
        let piston = (33 << 4) | 5;
        world.import_block(-1, 64, 0, (69 << 4) | 8).unwrap();
        world.import_block(0, 64, 0, piston).unwrap();
        world.import_block(1, 64, 0, 1 << 4).unwrap();
        world.import_block(2, 64, 0, 2 << 4).unwrap();

        for claimed in [(0, 64, 0), (1, 64, 0), (2, 64, 0), (3, 64, 0)] {
            let mut changes = BTreeMap::from([((claimed.0, claimed.1 as u8, claimed.2), 5 << 4)]);
            world.push_piston(0, 64, 0, piston, &mut changes);
            assert_eq!(changes.len(), 1, "piston overwrote staged cell {claimed:?}");
        }
    }

    #[test]
    fn sticky_piston_retraction_defers_when_far_block_is_already_staged() {
        let mut world = World::new();
        let piston = (29 << 4) | 13;
        world.import_block(0, 64, 0, piston).unwrap();
        world.import_block(1, 64, 0, (34 << 4) | 13).unwrap();
        world.import_block(2, 64, 0, 1 << 4).unwrap();
        let mut changes = BTreeMap::from([((2, 64u8, 0), 0)]);
        world.push_piston(0, 64, 0, piston, &mut changes);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes.get(&(2, 64, 0)), Some(&0));
    }

    #[test]
    fn orphan_piston_head_is_removed_after_base_is_destroyed() {
        let path = std::env::temp_dir().join(format!(
            "ir1710-piston-orphan-head-{}.irw",
            std::process::id()
        ));
        let _ = fs::remove_file(&path);
        let mut world = World::new();
        world
            .update_and_save(&path, 0, 64, 0, (33 << 4) | 13)
            .unwrap();
        world
            .update_and_save(&path, 1, 64, 0, (34 << 4) | 5)
            .unwrap();
        world.update_and_save(&path, 0, 64, 0, 0).unwrap();
        world.block_tick(&path, 64).unwrap();
        assert_eq!(world.get(1, 64, 0), 0);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn sticky_fast_pulse_does_not_pull_a_still_extending_block() {
        let path = std::env::temp_dir().join(format!(
            "ir1710-piston-fast-pulse-{}.irw",
            std::process::id()
        ));
        let _ = fs::remove_file(&path);
        let mut world = World::new();
        world
            .update_and_save(&path, 0, 64, 0, (29 << 4) | 5)
            .unwrap();
        world.update_and_save(&path, 1, 64, 0, 1 << 4).unwrap();
        world
            .update_and_save(&path, -1, 64, 0, (69 << 4) | 13)
            .unwrap();
        world.block_tick(&path, 64).unwrap();
        assert!(world.piston_extending_at(2, 64, 0, 5));
        assert_eq!(world.get(2, 64, 0), 1 << 4);
        // Switch power off before the moving piston completes its animation.
        world
            .update_and_save(&path, -1, 64, 0, (69 << 4) | 5)
            .unwrap();
        world.block_tick(&path, 64).unwrap();
        assert_eq!(world.get(0, 64, 0), (29 << 4) | 5);
        assert_eq!(world.get(1, 64, 0), 0);
        assert_eq!(world.get(2, 64, 0), 1 << 4);
        for _ in 0..3 {
            world.block_tick(&path, 64).unwrap();
        }
        assert!(!world.piston_extending_at(2, 64, 0, 5));
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn sticky_piston_pulls_normally_after_extension_has_settled() {
        let path = std::env::temp_dir().join(format!(
            "ir1710-piston-slow-pulse-{}.irw",
            std::process::id()
        ));
        let _ = fs::remove_file(&path);
        let mut world = World::new();
        world
            .update_and_save(&path, 0, 64, 0, (29 << 4) | 5)
            .unwrap();
        world.update_and_save(&path, 1, 64, 0, 1 << 4).unwrap();
        world
            .update_and_save(&path, -1, 64, 0, (69 << 4) | 13)
            .unwrap();
        world.block_tick(&path, 64).unwrap();
        for _ in 0..3 {
            world.block_tick(&path, 64).unwrap();
        }
        world
            .update_and_save(&path, -1, 64, 0, (69 << 4) | 5)
            .unwrap();
        world.block_tick(&path, 64).unwrap();
        assert_eq!(world.get(0, 64, 0), (29 << 4) | 5);
        assert_eq!(world.get(1, 64, 0), 1 << 4);
        assert_eq!(world.get(2, 64, 0), 0);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn downwards_piston_cannot_push_into_world_bottom() {
        let mut world = World::new();
        let piston = 33 << 4;
        world.import_block(0, 1, 0, piston).unwrap();
        world.import_block(-1, 1, 0, (69 << 4) | 8).unwrap();
        let mut changes = BTreeMap::new();
        world.push_piston(0, 1, 0, piston, &mut changes);
        assert!(changes.is_empty());
    }

    #[test]
    fn piston_does_not_move_portals_or_end_portal_frames() {
        for id in [90u16, 119, 120] {
            let mut world = World::new();
            world.import_block(-2, 64, 0, (69 << 4) | 8).unwrap();
            world.import_block(-1, 64, 0, (33 << 4) | 5).unwrap();
            world.import_block(0, 64, 0, id << 4).unwrap();

            assert!(!movable(id << 4), "portal block {id} must not move");
            let mut changes = BTreeMap::new();
            world.push_piston(-1, 64, 0, (33 << 4) | 5, &mut changes);
            assert!(
                changes.is_empty(),
                "piston must not overwrite or displace portal block {id}"
            );
        }
    }

    #[test]
    fn piston_does_not_push_moving_piston_blocks() {
        // ID 36 is the transient moving-piston block, not an ordinary solid.
        // It must not be displaced or overwritten by another piston.
        for piston_id in [29u16, 33] {
            let mut world = World::new();
            world.import_block(-2, 64, 0, (69 << 4) | 8).unwrap();
            world.import_block(-1, 64, 0, (piston_id << 4) | 5).unwrap();
            world.import_block(0, 64, 0, 36 << 4).unwrap();

            assert!(!movable(36 << 4));
            let mut changes = BTreeMap::new();
            world.push_piston(-1, 64, 0, (piston_id << 4) | 5, &mut changes);
            assert!(
                changes.is_empty(),
                "piston {piston_id} must not push a moving piston block"
            );
        }
    }

    #[test]
    fn piston_retraction_does_not_erase_a_foreign_facing_head() {
        for piston_id in [29u16, 33] {
            let mut world = World::new();
            let piston = (piston_id << 4) | 13;
            world.import_block(0, 64, 0, piston).unwrap();
            // The adjacent head belongs to a different orientation.
            world.import_block(1, 64, 0, (34 << 4) | 2).unwrap();
            world.import_block(2, 64, 0, 1 << 4).unwrap();

            let mut changes = BTreeMap::new();
            world.push_piston(0, 64, 0, piston, &mut changes);
            assert_eq!(changes.len(), 1);
            assert_eq!(changes.get(&(0, 64, 0)), Some(&((piston_id << 4) | 5)));
            assert!(!changes.contains_key(&(1, 64, 0)));
            assert!(!changes.contains_key(&(2, 64, 0)));
        }
    }

    #[test]
    fn sticky_piston_retraction_still_pulls_through_matching_head() {
        let mut world = World::new();
        let piston = (29 << 4) | 13;
        world.import_block(0, 64, 0, piston).unwrap();
        world.import_block(1, 64, 0, (34 << 4) | 5).unwrap();
        world.import_block(2, 64, 0, 1 << 4).unwrap();

        let mut changes = BTreeMap::new();
        world.push_piston(0, 64, 0, piston, &mut changes);
        assert_eq!(changes.get(&(0, 64, 0)), Some(&((29 << 4) | 5)));
        assert_eq!(changes.get(&(1, 64, 0)), Some(&(1 << 4)));
        assert_eq!(changes.get(&(2, 64, 0)), Some(&0));
    }

    #[test]
    fn piston_displaces_liquids_without_moving_them_as_solid_blocks() {
        for liquid_id in [8u16, 9, 10, 11] {
            for blocks_before_liquid in [0, 1] {
                let mut world = World::new();
                let piston = (33 << 4) | 5; // Facing east.
                world.import_block(-2, 64, 0, (69 << 4) | 8).unwrap();
                world.import_block(-1, 64, 0, piston).unwrap();
                if blocks_before_liquid == 1 {
                    world.import_block(0, 64, 0, 1 << 4).unwrap();
                }
                world
                    .import_block(blocks_before_liquid, 64, 0, liquid_id << 4)
                    .unwrap();

                let mut changes = BTreeMap::new();
                world.push_piston(-1, 64, 0, piston, &mut changes);
                assert_eq!(changes.get(&(-1, 64, 0)), Some(&(piston | 8)));
                assert_eq!(changes.get(&(0, 64, 0)), Some(&((34 << 4) | 5)));
                if blocks_before_liquid == 1 {
                    assert_eq!(changes.get(&(1, 64, 0)), Some(&(1 << 4)));
                } else {
                    assert!(!changes.contains_key(&(1, 64, 0)));
                }
                assert!(
                    !changes.values().any(|block| block >> 4 == liquid_id),
                    "piston must displace liquid {liquid_id}, not push it"
                );
            }
        }
    }

    #[test]
    fn piston_replaces_torches_instead_of_pushing_them() {
        for torch_id in [50u16, 75, 76] {
            for blocks_before_torch in [0, 1] {
                let mut world = World::new();
                let piston = (33 << 4) | 5; // Facing east.
                world.import_block(-2, 64, 0, (69 << 4) | 8).unwrap();
                world.import_block(-1, 64, 0, piston).unwrap();
                if blocks_before_torch == 1 {
                    world.import_block(0, 64, 0, 1 << 4).unwrap();
                }
                world
                    .import_block(blocks_before_torch, 64, 0, torch_id << 4)
                    .unwrap();

                let mut changes = BTreeMap::new();
                world.push_piston(-1, 64, 0, piston, &mut changes);
                assert_eq!(changes.get(&(-1, 64, 0)), Some(&(piston | 8)));
                assert_eq!(changes.get(&(0, 64, 0)), Some(&((34 << 4) | 5)));
                if blocks_before_torch == 1 {
                    assert_eq!(changes.get(&(1, 64, 0)), Some(&(1 << 4)));
                } else {
                    assert!(!changes.contains_key(&(1, 64, 0)));
                }
                assert!(
                    !changes.values().any(|block| block >> 4 == torch_id),
                    "piston must not move torch {torch_id}"
                );
            }
        }
    }

    #[test]
    fn sticky_piston_does_not_pull_a_torch() {
        for torch_id in [50u16, 75, 76] {
            let mut world = World::new();
            let piston = (29 << 4) | 13;
            world.import_block(0, 64, 0, piston).unwrap();
            world.import_block(1, 64, 0, (34 << 4) | 5).unwrap();
            world.import_block(2, 64, 0, torch_id << 4).unwrap();

            let mut changes = BTreeMap::new();
            world.push_piston(0, 64, 0, piston, &mut changes);
            assert_eq!(changes.get(&(0, 64, 0)), Some(&((29 << 4) | 5)));
            assert_eq!(changes.get(&(1, 64, 0)), Some(&0));
            assert!(!changes.contains_key(&(2, 64, 0)));
        }
    }

    #[test]
    fn piston_breaks_rails_and_redstone_wire_instead_of_moving_them() {
        // Powered, detector, ordinary and activator rails, plus dust, are
        // fragile piston-destroy blocks in vanilla 1.7.10.
        for fragile_id in [27u16, 28, 55, 66, 157] {
            for blocks_before_fragile in [0, 1] {
                let mut world = World::new();
                let piston = (33 << 4) | 5; // Facing east.
                world.import_block(-2, 64, 0, (69 << 4) | 8).unwrap();
                world.import_block(-1, 64, 0, piston).unwrap();
                if blocks_before_fragile == 1 {
                    world.import_block(0, 64, 0, 1 << 4).unwrap();
                }
                world
                    .import_block(blocks_before_fragile, 64, 0, fragile_id << 4)
                    .unwrap();

                assert!(piston_breakable(fragile_id << 4));
                let mut changes = BTreeMap::new();
                world.push_piston(-1, 64, 0, piston, &mut changes);
                assert_eq!(changes.get(&(-1, 64, 0)), Some(&(piston | 8)));
                assert_eq!(changes.get(&(0, 64, 0)), Some(&((34 << 4) | 5)));
                if blocks_before_fragile == 1 {
                    assert_eq!(changes.get(&(1, 64, 0)), Some(&(1 << 4)));
                } else {
                    assert!(!changes.contains_key(&(1, 64, 0)));
                }
                assert!(
                    !changes.values().any(|block| block >> 4 == fragile_id),
                    "piston must not translate fragile block {fragile_id}"
                );
            }
        }
    }

    #[test]
    fn sticky_piston_does_not_pull_rails_or_redstone_wire() {
        for fragile_id in [27u16, 28, 55, 66, 157] {
            let mut world = World::new();
            let piston = (29 << 4) | 13;
            world.import_block(0, 64, 0, piston).unwrap();
            world.import_block(1, 64, 0, (34 << 4) | 5).unwrap();
            world.import_block(2, 64, 0, fragile_id << 4).unwrap();

            let mut changes = BTreeMap::new();
            world.push_piston(0, 64, 0, piston, &mut changes);
            assert_eq!(changes.get(&(0, 64, 0)), Some(&((29 << 4) | 5)));
            assert_eq!(changes.get(&(1, 64, 0)), Some(&0));
            assert!(
                !changes.contains_key(&(2, 64, 0)),
                "sticky piston must not pull fragile block {fragile_id}"
            );
        }
    }

    #[test]
    fn pistons_destroy_fragile_plants_instead_of_translating_them() {
        // Vanilla 1.7.10 uproots these non-solid plants and coverings when
        // a piston extends; a sticky piston must not pull them back.
        // Drops are intentionally out of scope for this regression.
        for fragile_id in [
            6u16, 31, 32, 37, 38, 39, 40, 59, 78, 83, 104, 105, 106, 115, 141, 142, 171, 175,
        ] {
            assert!(piston_breakable(fragile_id << 4));
            for solids_ahead in [0, 1] {
                let mut world = World::new();
                let piston = (33 << 4) | 5; // East-facing normal piston.
                world.import_block(-2, 64, 0, (69 << 4) | 8).unwrap();
                world.import_block(-1, 64, 0, piston).unwrap();
                if solids_ahead == 1 {
                    world.import_block(0, 64, 0, 1 << 4).unwrap();
                }
                world
                    .import_block(solids_ahead, 64, 0, fragile_id << 4)
                    .unwrap();
                let mut changes = BTreeMap::new();
                world.push_piston(-1, 64, 0, piston, &mut changes);
                assert_eq!(changes.get(&(-1, 64, 0)), Some(&(piston | 8)));
                assert_eq!(changes.get(&(0, 64, 0)), Some(&((34 << 4) | 5)));
                if solids_ahead == 1 {
                    assert_eq!(changes.get(&(1, 64, 0)), Some(&(1 << 4)));
                }
                assert!(
                    !changes.values().any(|block| block >> 4 == fragile_id),
                    "piston must not translate plant {fragile_id}"
                );
            }

            let mut world = World::new();
            let sticky = (29 << 4) | 13; // Extended sticky piston, east.
            world.import_block(0, 64, 0, sticky).unwrap();
            world.import_block(1, 64, 0, (34 << 4) | 5).unwrap();
            world.import_block(2, 64, 0, fragile_id << 4).unwrap();
            let mut changes = BTreeMap::new();
            world.push_piston(0, 64, 0, sticky, &mut changes);
            assert_eq!(changes.get(&(0, 64, 0)), Some(&((29 << 4) | 5)));
            assert_eq!(changes.get(&(1, 64, 0)), Some(&0));
            assert!(
                !changes.contains_key(&(2, 64, 0)),
                "sticky piston must not pull plant {fragile_id}"
            );
        }
    }

    #[test]
    fn pistons_destroy_surface_redstone_devices_instead_of_moving_them() {
        // These attached redstone blocks are destroyed by a piston push in
        // vanilla 1.7.10. Their item drops are produced by
        // World::tick_drop_for_change, not by this map-building path.
        for fragile_id in [69u16, 70, 72, 77, 93, 94, 143, 147, 148, 149, 150] {
            assert!(piston_breakable(fragile_id << 4));
            for blocks_before_fragile in [0, 1] {
                let mut world = World::new();
                let piston = (33 << 4) | 5; // East-facing piston.
                world.import_block(-2, 64, 0, (69 << 4) | 8).unwrap();
                world.import_block(-1, 64, 0, piston).unwrap();
                if blocks_before_fragile == 1 {
                    world.import_block(0, 64, 0, 1 << 4).unwrap();
                }
                world
                    .import_block(blocks_before_fragile, 64, 0, fragile_id << 4)
                    .unwrap();

                let mut changes = BTreeMap::new();
                world.push_piston(-1, 64, 0, piston, &mut changes);
                assert_eq!(changes.get(&(-1, 64, 0)), Some(&(piston | 8)));
                assert_eq!(changes.get(&(0, 64, 0)), Some(&((34 << 4) | 5)));
                if blocks_before_fragile == 1 {
                    assert_eq!(changes.get(&(1, 64, 0)), Some(&(1 << 4)));
                } else {
                    assert!(!changes.contains_key(&(1, 64, 0)));
                }
                assert!(
                    !changes.values().any(|block| block >> 4 == fragile_id),
                    "piston must not translate redstone component {fragile_id}"
                );
            }

            let mut world = World::new();
            let piston = (29 << 4) | 13; // Extended sticky piston, east.
            world.import_block(0, 64, 0, piston).unwrap();
            world.import_block(1, 64, 0, (34 << 4) | 5).unwrap();
            world.import_block(2, 64, 0, fragile_id << 4).unwrap();
            let mut changes = BTreeMap::new();
            world.push_piston(0, 64, 0, piston, &mut changes);
            assert_eq!(changes.get(&(0, 64, 0)), Some(&((29 << 4) | 5)));
            assert_eq!(changes.get(&(1, 64, 0)), Some(&0));
            assert!(
                !changes.contains_key(&(2, 64, 0)),
                "sticky piston must not pull redstone component {fragile_id}"
            );
        }
    }

    #[test]
    fn pistons_destroy_attached_signs_ladders_tripwire_and_cakes() {
        // Attached and fragile blocks break instead of translating with a
        // piston. Their items are produced by World::tick_drop_for_change
        // (evaluated pre-tick), matching what a hand harvest would yield.
        for fragile_id in [63u16, 65, 68, 92, 131, 132] {
            assert!(piston_breakable(fragile_id << 4));
            for solids_ahead in [0, 1] {
                let mut world = World::new();
                let piston = (33 << 4) | 5; // Facing east.
                world.import_block(-2, 64, 0, (69 << 4) | 8).unwrap();
                world.import_block(-1, 64, 0, piston).unwrap();
                if solids_ahead == 1 {
                    world.import_block(0, 64, 0, 1 << 4).unwrap();
                }
                world
                    .import_block(solids_ahead, 64, 0, fragile_id << 4)
                    .unwrap();
                let mut changes = BTreeMap::new();
                world.push_piston(-1, 64, 0, piston, &mut changes);
                assert_eq!(changes.get(&(-1, 64, 0)), Some(&(piston | 8)));
                assert_eq!(changes.get(&(0, 64, 0)), Some(&((34 << 4) | 5)));
                if solids_ahead == 1 {
                    assert_eq!(changes.get(&(1, 64, 0)), Some(&(1 << 4)));
                }
                assert!(
                    !changes.values().any(|block| block >> 4 == fragile_id),
                    "piston must not translate attached block {fragile_id}"
                );
            }

            let mut world = World::new();
            let sticky = (29 << 4) | 13;
            world.import_block(0, 64, 0, sticky).unwrap();
            world.import_block(1, 64, 0, (34 << 4) | 5).unwrap();
            world.import_block(2, 64, 0, fragile_id << 4).unwrap();
            let mut changes = BTreeMap::new();
            world.push_piston(0, 64, 0, sticky, &mut changes);
            assert_eq!(changes.get(&(0, 64, 0)), Some(&((29 << 4) | 5)));
            assert_eq!(changes.get(&(1, 64, 0)), Some(&0));
            assert!(
                !changes.contains_key(&(2, 64, 0)),
                "sticky piston must not pull attached block {fragile_id}"
            );
        }
    }

    #[test]
    fn invalid_piston_facing_never_pushes_or_retracts_blocks() {
        for piston_id in [29u16, 33] {
            for orientation in [6u16, 7] {
                for extended in [false, true] {
                    for powered in [false, true] {
                        let mut world = World::new();
                        let extended_bit = if extended { 8 } else { 0 };
                        let piston = (piston_id << 4) | orientation | extended_bit;
                        world.import_block(0, 64, 0, piston).unwrap();
                        world.import_block(1, 64, 0, 1 << 4).unwrap();
                        if powered {
                            world.import_block(-1, 64, 0, (69 << 4) | 8).unwrap();
                        }

                        let mut changes = BTreeMap::new();
                        world.push_piston(0, 64, 0, piston, &mut changes);
                        assert!(
                            changes.is_empty(),
                            "piston {piston_id} with invalid facing {orientation} must not act"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn piston_pushes_exactly_twelve_not_thirteen_solid_blocks() {
        for number in [12, 13] {
            // Do not pre-delete a PID-named file: tests must never erase a
            // pre-existing user world or collide with parallel test runs.
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let scratch = std::env::temp_dir().join(format!(
                "ir1710-add053-piston-cap-{}-{number}-{nanos}",
                std::process::id()
            ));
            fs::create_dir(&scratch).unwrap();
            let path = scratch.join("isolated.irw");

            let mut w = World::new();
            w.update_and_save(&path, -2, 64, 0, (69 << 4) | 13).unwrap();
            w.update_and_save(&path, -1, 64, 0, (33 << 4) | 5).unwrap();
            for x in 0..number {
                w.update_and_save(&path, x, 64, 0, 1 << 4).unwrap();
            }
            for _ in 0..4 {
                w.block_tick(&path, 64).unwrap();
            }
            let saved = World::load(&path).unwrap();
            if number == 12 {
                assert_eq!(w.get(-1, 64, 0), (33 << 4) | 13);
                assert_eq!(w.get(0, 64, 0) >> 4, 34);
                // Every original stone moved by exactly one block; none
                // vanished or appeared outside the intended write set.
                for x in 1..=12 {
                    assert_eq!(w.get(x, 64, 0), 1 << 4);
                }
                assert_eq!(w.get(13, 64, 0), 0);
            } else {
                assert_eq!(w.get(-1, 64, 0), (33 << 4) | 5);
                assert_eq!(w.get(13, 64, 0), 0);
                for x in 0..13 {
                    assert_eq!(w.get(x, 64, 0), 1 << 4);
                }
            }
            for x in -2..=13 {
                assert_eq!(saved.get(x, 64, 0), w.get(x, 64, 0));
            }

            // Power removal must retract the base without losing the
            // translated stones. An ordinary piston does not pull them.
            w.update_and_save(&path, -2, 64, 0, (69 << 4) | 5).unwrap();
            for _ in 0..6 {
                w.block_tick(&path, 64).unwrap();
            }
            assert_eq!(w.get(-1, 64, 0), (33 << 4) | 5);
            if number == 12 {
                assert_eq!(w.get(0, 64, 0), 0);
                for x in 1..=12 {
                    assert_eq!(w.get(x, 64, 0), 1 << 4);
                }
            }
            let final_world = World::load(&path).unwrap();
            for x in -2..=13 {
                assert_eq!(final_world.get(x, 64, 0), w.get(x, 64, 0));
            }
            fs::remove_dir_all(scratch).unwrap();
        }
    }
}

#[cfg(test)]
mod reg169_detector_signal_regressions {
    use super::*;

    /// REG-169 / #805: a nearby detector rail powers an aligned
    /// booster rail and releases it when the detector turns off. Persist
    /// both transitions and reconstruct the final state after restart.
    #[test]
    fn detector_signal_drives_adjacent_powered_rail_and_releases_on_unpower() {
        // Exclusive fixture directory: never delete or overwrite an existing world.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let scratch =
            std::env::temp_dir().join(format!("ir1710-reg169-{}-{nanos}", std::process::id()));
        std::fs::create_dir(&scratch).unwrap();
        let path = scratch.join("isolated.irw");
        let mut world = World::new();
        // Both rails run east-west. The detector's 0x8 active flag is
        // normally driven by Minecarts::occupied_detector_rails (#927).
        world
            .update_and_save(&path, 0, 64, 0, (28 << 4) | 9)
            .unwrap();
        world
            .update_and_save(&path, 1, 64, 0, (27 << 4) | 1)
            .unwrap();
        for _ in 0..4 {
            world.block_tick(&path, 64).unwrap();
        }
        assert_eq!(world.get(1, 64, 0), (27 << 4) | 9);
        assert_eq!(World::load(&path).unwrap().get(1, 64, 0), (27 << 4) | 9);

        world
            .update_and_save(&path, 0, 64, 0, (28 << 4) | 1)
            .unwrap();
        for _ in 0..4 {
            world.block_tick(&path, 64).unwrap();
        }
        assert_eq!(world.get(1, 64, 0), (27 << 4) | 1);
        let mut restored = World::load(&path).unwrap();
        for _ in 0..4 {
            restored.block_tick(&path, 64).unwrap();
        }
        assert_eq!(restored.get(1, 64, 0), (27 << 4) | 1);
        std::fs::remove_dir_all(scratch).unwrap();
    }

    #[test]
    fn powered_detector_rail_weakly_powers_faces_and_strongly_powers_support() {
        let mut world = World::new();
        // Shape 1: east-west, metadata bit 3 marks the detector as active.
        world.import_block(0, 64, 0, (28 << 4) | 9).unwrap();
        for neighbor in [
            (-1, 64, 0),
            (1, 64, 0),
            (0, 64, -1),
            (0, 64, 1),
            (0, 63, 0),
            (0, 65, 0),
        ] {
            assert_eq!(world.signal_into((0, 64, 0), neighbor), 15);
        }
        assert_eq!(world.strong_signal_into((0, 64, 0), (0, 63, 0)), 15);
        assert_eq!(world.strong_signal_into((0, 64, 0), (1, 64, 0)), 0);
        assert_eq!(world.signal_into((0, 64, 0), (0, 64, 2)), 0);

        world.import_block(0, 64, 0, (28 << 4) | 1).unwrap();
        assert_eq!(world.signal_into((0, 64, 0), (1, 64, 0)), 0);
        assert_eq!(world.strong_signal_into((0, 64, 0), (0, 63, 0)), 0);
    }
}

#[cfg(test)]
mod connected_rail_regressions {
    use super::rails_connected;

    #[test]
    fn perpendicular_tracks_do_not_power_each_other() {
        assert!(!rails_connected((0, 64, 0), 0, (1, 64, 0), 1));
    }

    #[test]
    fn straight_tracks_connect_bidirectionally() {
        assert!(rails_connected((0, 64, 0), 1, (1, 64, 0), 1));
        assert!(rails_connected((1, 64, 0), 1, (0, 64, 0), 1));
    }

    #[test]
    fn rising_track_connects_to_upper_track() {
        assert!(rails_connected((0, 64, 0), 2, (1, 65, 0), 1));
    }
}

/// Golden behaviour tests for the Java 1.7.10 redstone engine. Each test
/// pins one wiki-documented parity rule with absolute block states, tick
/// windows or signal levels; regressions in `wake_block_updates`,
/// `device_changes` or the circuit evaluator fail here loudly.
#[cfg(test)]
mod redstone_golden_1710 {
    use super::*;

    fn scratch(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("ir1710-golden-{}-{}.irw", name, std::process::id()))
    }

    /// Wiki: dispensers and droppers share piston quasi-connectivity —
    /// anything that would activate the space above also fires them, while
    /// this geometry keeps every direct-adjacency path powered-off.
    #[test]
    fn dispensers_and_droppers_are_quasi_connected_from_the_space_above() {
        for id in [23u16, 158] {
            let path = scratch(&format!("qc-{id}"));
            let _ = std::fs::remove_file(&path);
            let mut world = World::new();
            world.update_and_save(&path, 0, 63, 0, 1 << 4).unwrap();
            world.update_and_save(&path, 1, 63, 0, 1 << 4).unwrap();
            world.update_and_save(&path, 1, 64, 0, 1 << 4).unwrap();
            world.update_and_save(&path, 0, 64, 0, id << 4).unwrap();
            // Diagonal torch: adjacent to the space above the mechanism,
            // never adjacent to the mechanism itself.
            world
                .update_and_save(&path, 1, 65, 0, (76 << 4) | 5)
                .unwrap();
            let mut fired = false;
            for _ in 0..8 {
                world.block_tick(&path, 64).unwrap();
                if world.get(0, 64, 0) == (id << 4) | 8 {
                    fired = true;
                    break;
                }
            }
            assert!(fired, "{id} must fire via quasi-connectivity");
            // Removing the quasi source must retract the trigger bit.
            world.update_and_save(&path, 1, 65, 0, 0).unwrap();
            let mut cleared = false;
            for _ in 0..8 {
                world.block_tick(&path, 64).unwrap();
                if world.get(0, 64, 0) == id << 4 {
                    cleared = true;
                    break;
                }
            }
            assert!(cleared, "{id} trigger bit must clear");
            std::fs::remove_file(path).unwrap();
        }
    }

    /// Wiki: dust decays one strength per block and dies after fifteen.
    #[test]
    fn dust_line_decays_one_level_per_block_and_dies_after_fifteen() {
        let path = scratch("decay");
        let _ = std::fs::remove_file(&path);
        let mut world = World::new();
        for x in 0..=17 {
            world.import_block(x, 64, 0, 1 << 4).unwrap();
        }
        for x in 1..=16 {
            world.import_block(x, 65, 0, 55 << 4).unwrap();
        }
        // The torch is the last durable change, seeding the pending circuit.
        world
            .update_and_save(&path, 0, 65, 0, (76 << 4) | 5)
            .unwrap();
        for _ in 0..80 {
            world.block_tick(&path, 64).unwrap();
        }
        for (x, level) in [(1u16, 15u16), (8, 8), (15, 1)] {
            assert_eq!(
                world.get(i32::from(x), 65, 0),
                (55 << 4) | level,
                "dust at x={x}"
            );
        }
        assert_eq!(
            world.get(16, 65, 0),
            55 << 4,
            "sixteenth dust from the torch stays dark"
        );
        std::fs::remove_file(path).unwrap();
    }

    /// Wiki: a redstone torch inverts with one redstone tick (two game
    /// ticks) of delay, in both directions.
    #[test]
    fn redstone_torch_inverts_after_two_game_ticks() {
        let path = scratch("torch-delay");
        let _ = std::fs::remove_file(&path);
        let mut world = World::new();
        world.import_block(0, 64, 0, 1 << 4).unwrap();
        world.import_block(1, 64, 0, 1 << 4).unwrap();
        world.import_block(0, 65, 0, (76 << 4) | 5).unwrap();
        world.import_block(1, 65, 0, (55 << 4) | 15).unwrap();
        // Strongly powering the torch's support must drop the torch two
        // game ticks later.
        world.update_and_save(&path, 0, 63, 0, 152 << 4).unwrap();
        world.block_tick(&path, 64).unwrap();
        world.block_tick(&path, 64).unwrap();
        assert_eq!(world.get(0, 65, 0) >> 4, 76, "torch holds during delay");
        world.block_tick(&path, 64).unwrap();
        assert_eq!(world.get(0, 65, 0) >> 4, 75, "torch drops on tick three");
        for _ in 0..3 {
            world.block_tick(&path, 64).unwrap();
        }
        assert_eq!(world.get(1, 65, 0), 55 << 4, "output dust drops");
        // Removing the power relights the torch after the same two ticks.
        world.update_and_save(&path, 0, 63, 0, 0).unwrap();
        for _ in 0..4 {
            world.block_tick(&path, 64).unwrap();
            if world.get(0, 65, 0) >> 4 == 76 {
                break;
            }
        }
        assert_eq!(world.get(0, 65, 0) >> 4, 76, "torch relights");
        for _ in 0..3 {
            world.block_tick(&path, 64).unwrap();
        }
        assert_eq!(world.get(1, 65, 0), (55 << 4) | 15);
        std::fs::remove_file(path).unwrap();
    }

    /// Wiki: each repeater delay step adds one redstone tick (two game
    /// ticks) on top of the previous setting.
    #[test]
    fn repeater_delay_steps_in_two_game_ticks() {
        let mut flip = [0u64; 5];
        for setting in 1u16..=4 {
            let path = scratch(&format!("repeater-{setting}"));
            let _ = std::fs::remove_file(&path);
            let mut world = World::new();
            world.import_block(0, 64, 0, 1 << 4).unwrap();
            world.import_block(2, 64, 0, 1 << 4).unwrap();
            world.import_block(2, 65, 0, 55 << 4).unwrap();
            // Repeater facing east with the tested delay.
            world
                .import_block(1, 65, 0, (93 << 4) | 1 | ((setting - 1) << 2))
                .unwrap();
            world.import_block(0, 65, 0, (76 << 4) | 5).unwrap();
            // The support stone under the repeater is the only wake source.
            world.update_and_save(&path, 1, 64, 0, 1 << 4).unwrap();
            for tick in 1..=24u64 {
                world.block_tick(&path, 64).unwrap();
                if world.get(2, 65, 0) & 15 != 0 {
                    flip[usize::from(setting)] = tick;
                    break;
                }
            }
            assert_ne!(flip[usize::from(setting)], 0, "setting {setting}");
            std::fs::remove_file(path).unwrap();
        }
        for setting in 2..=4 {
            assert_eq!(
                flip[setting] - flip[setting - 1],
                2,
                "one delay step must equal one redstone tick"
            );
        }
    }

    /// Wiki: comparators resolve two game ticks late, carry the container
    /// strength unchanged in compare mode, and subtract the side strength.
    #[test]
    fn comparator_carries_container_strength_and_subtracts_side() {
        let path = scratch("comparator");
        let _ = std::fs::remove_file(&path);
        let mut world = World::new();
        world.import_block(4, 64, 0, 1 << 4).unwrap();
        world.import_block(4, 65, 0, 54 << 4).unwrap(); // chest behind
        world.import_block(6, 64, 0, 1 << 4).unwrap();
        world.import_block(6, 65, 0, 55 << 4).unwrap(); // front dust
        world
            .update_and_save(&path, 5, 65, 0, 149 << 4 | 1)
            .unwrap(); // facing east
        world.set_device_comparator_inputs([((4, 65, 0), 12u8)].into_iter().collect());
        world.block_tick(&path, 64).unwrap();
        world.block_tick(&path, 64).unwrap();
        assert_eq!(world.get(5, 65, 0) >> 4, 149, "comparator holds delay");
        for _ in 0..4 {
            world.block_tick(&path, 64).unwrap();
        }
        assert_eq!(world.get(5, 65, 0) >> 4, 150);
        assert_eq!(world.comparator_outputs[&(5, 65, 0)], 12);
        // Side line: a redstone block eight blocks away delivers level 8
        // to the side input at (5, 65, 1). Every dust sits on stone so the
        // support sweep keeps the circuit intact.
        for z in 1..=9 {
            world.import_block(5, 64, z, 1 << 4).unwrap();
        }
        for z in 1..=8 {
            world.import_block(5, 65, z, 55 << 4).unwrap();
        }
        world.update_and_save(&path, 5, 65, 9, 152 << 4).unwrap();
        for _ in 0..24 {
            world.block_tick(&path, 64).unwrap();
        }
        assert_eq!(world.get(5, 65, 1), (55 << 4) | 8, "side strength 8");
        assert_eq!(
            world.comparator_outputs[&(5, 65, 0)],
            12,
            "compare mode keeps the stronger rear input"
        );
        // Toggle to subtract mode: 12 - 8 = 4.
        world.interact_device(&path, 5, 65, 0).unwrap();
        for _ in 0..8 {
            world.block_tick(&path, 64).unwrap();
        }
        assert_eq!(world.comparator_outputs[&(5, 65, 0)], 4);
        assert_eq!(world.get(6, 65, 0), (55 << 4) | 4);
        std::fs::remove_file(path).unwrap();
    }

    /// Dust circuits must cross chunk borders (x = 16 and x = -16) without
    /// any special casing: the wake path is coordinate-agnostic.
    #[test]
    fn dust_lines_cross_chunk_boundaries() {
        for (sign, z) in [(1, 0), (-1, 6)] {
            let path = scratch(&format!("chunk-{sign}"));
            let _ = std::fs::remove_file(&path);
            let mut world = World::new();
            for x in 13..=19 {
                world.import_block(sign * x, 64, z, 1 << 4).unwrap();
            }
            for x in 15..=19 {
                world.import_block(sign * x, 65, z, 55 << 4).unwrap();
            }
            world
                .update_and_save(&path, sign * 14, 65, z, (76 << 4) | 5)
                .unwrap();
            for _ in 0..60 {
                world.block_tick(&path, 64).unwrap();
            }
            for (x, level) in [(15u16, 15u16), (16, 14), (18, 12)] {
                assert_eq!(
                    world.get(sign * i32::from(x), 65, z),
                    (55 << 4) | level,
                    "sign {sign} dust at |x|={x}"
                );
            }
            std::fs::remove_file(path).unwrap();
        }
    }

    /// Wiki: stone buttons stay on for 20 game ticks, wooden for 30.
    #[test]
    fn buttons_release_after_twenty_and_thirty_game_ticks() {
        for (id, duration) in [(77u16, 20usize), (143, 30)] {
            let path = scratch(&format!("button-{id}"));
            let _ = std::fs::remove_file(&path);
            let mut world = World::new();
            world.update_and_save(&path, 0, 64, 0, 1 << 4).unwrap();
            world.update_and_save(&path, 0, 65, 0, id << 4).unwrap();
            world.interact_device(&path, 0, 65, 0).unwrap();
            assert_eq!(world.get(0, 65, 0), (id << 4) | 8);
            for _ in 0..duration - 1 {
                world.block_tick(&path, 64).unwrap();
            }
            assert_eq!(
                world.get(0, 65, 0) & 8,
                8,
                "id {id} still pressed at tick {}",
                duration - 1
            );
            for _ in 0..2 {
                world.block_tick(&path, 64).unwrap();
            }
            assert_eq!(
                world.get(0, 65, 0),
                id << 4,
                "id {id} must release at tick {duration}"
            );
            std::fs::remove_file(path).unwrap();
        }
    }

    /// Wiki: a block of redstone powers every adjacent dust at strength 15,
    /// and the line beyond decays normally.
    #[test]
    fn redstone_block_powers_dust_on_every_face() {
        let path = scratch("rs-block");
        let _ = std::fs::remove_file(&path);
        let mut world = World::new();
        for (x, z) in [(1, 0), (-1, 0), (0, 1), (0, -1), (2, 0)] {
            world.import_block(x, 63, z, 1 << 4).unwrap();
            world.import_block(x, 64, z, 55 << 4).unwrap();
        }
        world.import_block(0, 63, 0, 1 << 4).unwrap();
        world.update_and_save(&path, 0, 64, 0, 152 << 4).unwrap();
        for _ in 0..12 {
            world.block_tick(&path, 64).unwrap();
        }
        for (x, z) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
            assert_eq!(world.get(x, 64, z), (55 << 4) | 15, "dust at ({x},0)");
        }
        assert_eq!(world.get(2, 64, 0), (55 << 4) | 14);
        std::fs::remove_file(path).unwrap();
    }

    /// X-2 parity: wire polls the face directly above it. A redstone block
    /// suspended over the wire energizes it at 15, and a pressed button
    /// above the wire does the same (wiki: a button powers adjacent dust,
    /// including the block beneath it).
    #[test]
    fn dust_energizes_from_a_source_directly_above() {
        let path = scratch("above-source");
        let _ = std::fs::remove_file(&path);
        let mut world = World::new();
        world.import_block(0, 63, 0, 1 << 4).unwrap();
        world.import_block(0, 64, 0, 55 << 4).unwrap();
        world.update_and_save(&path, 0, 65, 0, 152 << 4).unwrap();
        for _ in 0..8 {
            world.block_tick(&path, 64).unwrap();
        }
        assert_eq!(world.get(0, 64, 0), (55 << 4) | 15, "source above");

        // Wall button directly above the wire.
        world.update_and_save(&path, 0, 65, 0, 0).unwrap();
        world.import_block(0, 62, 0, 1 << 4).unwrap();
        world.import_block(0, 63, 0, 55 << 4).unwrap();
        world.import_block(1, 64, 0, 1 << 4).unwrap();
        world
            .update_and_save(&path, 0, 64, 0, (77 << 4) | 2)
            .unwrap();
        world.interact_device(&path, 0, 64, 0).unwrap();
        for _ in 0..4 {
            world.block_tick(&path, 64).unwrap();
        }
        assert_eq!(world.get(0, 63, 0), (55 << 4) | 15, "button above wire");
        // The press releases after 20 game ticks and the wire drops.
        for _ in 0..18 {
            world.block_tick(&path, 64).unwrap();
        }
        assert_eq!(world.get(0, 63, 0), 55 << 4, "wire drops with the button");
        std::fs::remove_file(path).unwrap();
    }

    /// X-1 parity: the wake topology follows the legacy per-class update
    /// reach. A metadata flip of a reach-1 component stops at its own face;
    /// wire/torch/repeater/comparator flips notify two blocks away; buttons
    /// additionally notify the neighbourhood of their attachment block.
    /// Placement and removal always take the `updateNearbyBlocks` reach.
    #[test]
    fn wake_reach_follows_legacy_update_classes() {
        let path = scratch("wake-reach");
        let _ = std::fs::remove_file(&path);
        let mut world = World::new();
        for x in -2..=4 {
            world.import_block(x, 63, 0, 1 << 4).unwrap();
        }
        for x in 1..=4 {
            world.import_block(x, 64, 0, 55 << 4).unwrap();
        }
        // Fence gate (107) beside the wire run.
        world.import_block(0, 64, 0, 107 << 4).unwrap();

        // --- reach-1 metadata flip: only the adjacent wire wakes.
        world.pending_circuit.clear();
        world.pending_devices.clear();
        world
            .update_and_save(&path, 0, 64, 0, (107 << 4) | 1)
            .unwrap();
        assert!(
            world.pending_circuit.contains(&(1, 64, 0)),
            "face neighbour wakes"
        );
        assert!(
            !world.pending_circuit.contains(&(2, 64, 0)),
            "taxicab-2 stays asleep"
        );
        assert!(
            !world.pending_circuit.contains(&(3, 64, 0)),
            "taxicab-3 stays asleep"
        );

        // --- wire metadata flip: two-block reach, three is out.
        world.pending_circuit.clear();
        world.pending_devices.clear();
        world
            .update_and_save(&path, 1, 64, 0, (55 << 4) | 7)
            .unwrap();
        assert!(world.pending_circuit.contains(&(2, 64, 0)));
        assert!(
            world.pending_circuit.contains(&(3, 64, 0)),
            "wire notifies up to two blocks away"
        );
        assert!(
            !world.pending_circuit.contains(&(4, 64, 0)),
            "three blocks away receives no update"
        );

        // --- attachment class: a button wakes the neighbourhood of its
        // support block, not merely its own faces.
        world.update_and_save(&path, 1, 64, 0, 1 << 4).unwrap();
        for x in -1..=1 {
            world.import_block(x, 63, 1, 1 << 4).unwrap();
        }
        world.import_block(1, 64, 1, 55 << 4).unwrap(); // beside the support
        world.import_block(-1, 64, 1, 55 << 4).unwrap(); // far from everything
        world.import_block(0, 64, 1, 55 << 4).unwrap(); // beside the button
        world.update_and_save(&path, 0, 64, 0, 0).unwrap();
        world
            .update_and_save(&path, 0, 64, 0, (77 << 4) | 2)
            .unwrap(); // button facing +X into the support
        world.pending_circuit.clear();
        world.pending_devices.clear();
        world
            .update_and_save(&path, 0, 64, 0, (77 << 4) | 2 | 8)
            .unwrap(); // press
        assert!(
            world.pending_circuit.contains(&(1, 64, 1)),
            "support neighbourhood wakes with the button"
        );
        assert!(!world.pending_circuit.contains(&(-1, 64, 1)));

        // --- placement/removal override: the gate flip above proves a
        // same-ID flip is reach-1; replacing the gate with stone reaches
        // two blocks even though the neighbours see a plain block.
        world.pending_circuit.clear();
        world.pending_devices.clear();
        world.update_and_save(&path, 0, 64, 0, 1 << 4).unwrap(); // gate -> stone
        assert!(
            world.pending_circuit.contains(&(2, 64, 0)),
            "a different-ID replacement runs updateNearbyBlocks"
        );
        world.pending_circuit.clear();
        world.pending_devices.clear();
        world.update_and_save(&path, 0, 64, 0, 0).unwrap(); // removal
        assert!(
            world.pending_circuit.contains(&(2, 64, 0)),
            "removal runs updateNearbyBlocks"
        );
        std::fs::remove_file(path).unwrap();
    }
}
