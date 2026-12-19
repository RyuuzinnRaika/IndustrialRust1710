//! Track C4b/C4x: engine-owned entity envelopes inside this server's Anvil
//! snapshots (docs/63, docs/66, docs/68). Every exported entity compound is a valid
//! vanilla 1.7.10 `Entities` projection (class `id`, `Pos`, `Motion`,
//! `Rotation` and the class-specific fields) plus one `IRW1` String tag
//! carrying the exact engine state as JSON. External readers see an ordinary
//! entity; this server's importer trusts only the envelope payload, and
//! every compound without a valid envelope is refused - vanilla-world
//! import stays fail-closed exactly as before (the snapshot identity gate
//! already limits import to this exporter's own levels).
//!
//! The envelope embeds the store's own serialization of the entity (for a
//! ground drop: the exact `GroundItem` JSON the `.drops.json` sidecar uses),
//! so the round trip cannot drift from the persisted format, and item-NBT
//! handles travel as their byte payload and re-intern on load, matching the
//! sidecar's own cross-process behavior.
use crate::ground_items::GroundItem;
use crate::hanging::{Hanging, Kind};
use crate::minecarts::StoredCart;
use crate::vehicles::StoredBoat;
use crate::world::WORLD_LIMIT;
use std::collections::HashMap;
use std::io;

/// Envelope tag. Vanilla has no key of this name; foreign writers cannot
/// collide with it by accident.
const ENVELOPE_KEY: &str = "IRW1";
/// The one envelope format this server understands. Any other `v` belongs
/// to a newer exporter and is refused whole.
pub(crate) const ENVELOPE_VERSION: u8 = 1;
/// One envelope is bounded before parsing, like every other untrusted
/// snapshot structure in this crate.
pub(crate) const MAX_ENVELOPE_BYTES: u64 = 4096;

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct DropEnvelope {
    v: u8,
    k: String,
    g: GroundItem,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct HangEnvelope {
    v: u8,
    k: String,
    h: Hanging,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct BoatEnvelope {
    v: u8,
    k: String,
    b: StoredBoat,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CartEnvelope {
    v: u8,
    k: String,
    c: StoredCart,
}

/// Read the shared `IRW1` envelope: compound shape, String payload, size
/// bound before parsing, and the exact envelope version. The returned kind
/// routes the payload to the class decoder that understands it; an unknown
/// kind is never half-imported.
pub(crate) fn envelope_of(
    value: &fastnbt::Value,
) -> io::Result<(&HashMap<String, fastnbt::Value>, String)> {
    let fastnbt::Value::Compound(fields) = value else {
        return Err(invalid("snapshot entity must be a compound"));
    };
    let Some(fastnbt::Value::String(payload)) = fields.get(ENVELOPE_KEY) else {
        return Err(invalid(
            "entities without the IRW1 snapshot envelope are not imported",
        ));
    };
    if payload.len() as u64 > MAX_ENVELOPE_BYTES {
        return Err(invalid("snapshot entity envelope oversized"));
    }
    #[derive(serde::Deserialize)]
    struct Probe {
        v: u8,
        k: String,
    }
    let probe: Probe =
        serde_json::from_str(payload).map_err(|_| invalid("invalid snapshot entity envelope"))?;
    if probe.v != ENVELOPE_VERSION {
        return Err(invalid("unknown snapshot entity envelope"));
    }
    Ok((fields, probe.k))
}

/// Payload text of an already-probed envelope.
pub(crate) fn envelope_text(fields: &HashMap<String, fastnbt::Value>) -> io::Result<&str> {
    match fields.get(ENVELOPE_KEY) {
        Some(fastnbt::Value::String(payload)) => Ok(payload),
        _ => Err(invalid(
            "entities without the IRW1 snapshot envelope are not imported",
        )),
    }
}

/// Vanilla 1.7.10 dropped-item projection of one engine ground item, with
/// the exact engine state in the `IRW1` envelope.
pub(crate) fn encode_drop(item: &GroundItem) -> io::Result<fastnbt::Value> {
    let envelope = DropEnvelope {
        v: ENVELOPE_VERSION,
        k: "drop".to_string(),
        g: item.clone(),
    };
    let payload = serde_json::to_vec(&envelope)
        .map_err(|_| invalid("snapshot drop envelope serialization failed"))?;
    if payload.len() as u64 > MAX_ENVELOPE_BYTES {
        return Err(invalid("snapshot drop envelope oversized"));
    }
    let text = String::from_utf8(payload).map_err(|_| invalid("envelope must be UTF-8"))?;
    let slot = HashMap::from([
        ("id".to_string(), fastnbt::Value::Short(item.stack.id)),
        (
            "Count".to_string(),
            fastnbt::Value::Byte(item.stack.count as i8),
        ),
        (
            "Damage".to_string(),
            fastnbt::Value::Short(item.stack.damage),
        ),
    ]);
    let doubles = |position: &[i32; 3]| {
        fastnbt::Value::List(
            position
                .iter()
                .map(|&coordinate| fastnbt::Value::Double(f64::from(coordinate) / 32.0))
                .collect(),
        )
    };
    let compound = HashMap::from([
        ("id".to_string(), fastnbt::Value::String("Item".to_string())),
        ("Pos".to_string(), doubles(&item.position)),
        (
            "Motion".to_string(),
            fastnbt::Value::List(vec![
                fastnbt::Value::Double(0.0),
                fastnbt::Value::Double(0.0),
                fastnbt::Value::Double(0.0),
            ]),
        ),
        (
            "Rotation".to_string(),
            fastnbt::Value::List(vec![fastnbt::Value::Float(0.0), fastnbt::Value::Float(0.0)]),
        ),
        ("Item".to_string(), fastnbt::Value::Compound(slot)),
        (ENVELOPE_KEY.to_string(), fastnbt::Value::String(text)),
    ]);
    Ok(fastnbt::Value::Compound(compound))
}

/// Decode one snapshot entity back into engine state. Every check fails
/// closed: an entity that is not an envelope we wrote, disagrees with its
/// own vanilla projection, or falls outside the engine's persisted bounds
/// refuses the whole import.
pub(crate) fn decode_drop(chunk: (i32, i32), value: &fastnbt::Value) -> io::Result<GroundItem> {
    let (fields, kind) = envelope_of(value)?;
    if kind != "drop" {
        return Err(invalid("snapshot entity is not a ground drop"));
    }
    let payload = envelope_text(fields)?;
    let envelope: DropEnvelope =
        serde_json::from_str(payload).map_err(|_| invalid("invalid snapshot entity envelope"))?;
    if envelope.v != ENVELOPE_VERSION || envelope.k != "drop" {
        // Unknown envelope kinds belong to a newer exporter: refuse rather
        // than half-import a format this server does not understand.
        return Err(invalid("unknown snapshot entity envelope"));
    }
    let item = envelope.g;
    // Mirror of the store's own `GroundItem::valid` contract (the sidecar
    // loader runs the identical checks; this one just runs earlier, before
    // anything is published).
    if item.id <= 1_000_000_000 || !item.stack.is_valid() {
        return Err(invalid("snapshot drop identity or stack invalid"));
    }
    let block = [
        item.position[0].div_euclid(32),
        item.position[1].div_euclid(32),
        item.position[2].div_euclid(32),
    ];
    if !(-WORLD_LIMIT..WORLD_LIMIT).contains(&block[0])
        || !(0..=255).contains(&block[1])
        || !(-WORLD_LIMIT..WORLD_LIMIT).contains(&block[2])
    {
        return Err(invalid("snapshot drop position outside the world"));
    }
    if (block[0].div_euclid(16), block[2].div_euclid(16)) != chunk {
        return Err(invalid("snapshot drop outside its chunk column"));
    }
    // The vanilla projection must agree with the payload: a tampered
    // snapshot can never render a different stack than the one restored.
    if !matches!(fields.get("id"), Some(fastnbt::Value::String(kind)) if kind == "Item") {
        return Err(invalid("snapshot drop class disagrees with its envelope"));
    }
    let coordinates = match fields.get("Pos") {
        Some(fastnbt::Value::List(entries)) if entries.len() == 3 => entries,
        _ => return Err(invalid("snapshot drop Pos must hold three doubles")),
    };
    for (index, coordinate) in coordinates.iter().enumerate() {
        let fastnbt::Value::Double(seen) = coordinate else {
            return Err(invalid("snapshot drop Pos entries must be doubles"));
        };
        let exact = f64::from(item.position[index]) / 32.0;
        if (*seen - exact).abs() > 0.05 {
            return Err(invalid("snapshot drop Pos disagrees with its envelope"));
        }
    }
    let Some(fastnbt::Value::Compound(slot)) = fields.get("Item") else {
        return Err(invalid("snapshot drop Item slot missing"));
    };
    let slot_matches = matches!(slot.get("id"), Some(fastnbt::Value::Short(id)) if *id == item.stack.id)
        && matches!(slot.get("Count"), Some(fastnbt::Value::Byte(count)) if u8::try_from(*count) == Ok(item.stack.count))
        && matches!(slot.get("Damage"), Some(fastnbt::Value::Short(damage)) if *damage == item.stack.damage);
    if !slot_matches {
        return Err(invalid(
            "snapshot drop Item slot disagrees with its envelope",
        ));
    }
    Ok(item)
}

/// Vanilla 1.7.10 `Painting` or `ItemFrame` projection of one persisted
/// hanging entity, with the exact engine row in the `IRW1` envelope. `Pos`
/// is the center of the engine's anchor cell (the air cell the entity
/// occupies in front of its supporting wall); `Direction` is the vanilla
/// hanging direction int. Item-stack NBT rides only in the envelope, the
/// same documented projection choice as the dropped-item slot (docs/63).
pub(crate) fn encode_hanging(entity: &Hanging) -> io::Result<fastnbt::Value> {
    let envelope = HangEnvelope {
        v: ENVELOPE_VERSION,
        k: "hang".to_string(),
        h: entity.clone(),
    };
    let payload = serde_json::to_vec(&envelope)
        .map_err(|_| invalid("snapshot hanging envelope serialization failed"))?;
    if payload.len() as u64 > MAX_ENVELOPE_BYTES {
        return Err(invalid("snapshot hanging envelope oversized"));
    }
    let text = String::from_utf8(payload).map_err(|_| invalid("envelope must be UTF-8"))?;
    let at = entity.anchor();
    let center = fastnbt::Value::List(
        [at[0], at[1], at[2]]
            .into_iter()
            .map(|coordinate| fastnbt::Value::Double(f64::from(coordinate) + 0.5))
            .collect(),
    );
    let mut compound = HashMap::from([
        (
            "id".to_string(),
            fastnbt::Value::String(
                match entity.kind() {
                    Kind::Frame { .. } => "ItemFrame",
                    Kind::Painting { .. } => "Painting",
                }
                .to_string(),
            ),
        ),
        ("Pos".to_string(), center),
        (
            "Motion".to_string(),
            fastnbt::Value::List(vec![
                fastnbt::Value::Double(0.0),
                fastnbt::Value::Double(0.0),
                fastnbt::Value::Double(0.0),
            ]),
        ),
        (
            "Rotation".to_string(),
            fastnbt::Value::List(vec![fastnbt::Value::Float(0.0), fastnbt::Value::Float(0.0)]),
        ),
        (
            "Direction".to_string(),
            fastnbt::Value::Int(entity.direction()),
        ),
        (ENVELOPE_KEY.to_string(), fastnbt::Value::String(text)),
    ]);
    match entity.kind() {
        Kind::Painting { title, .. } => {
            compound.insert("Motive".to_string(), fastnbt::Value::String(title.clone()));
        }
        Kind::Frame { item, rotation } => {
            // Vanilla EntityItemFrame always writes the Item compound; an
            // empty frame carries an empty one.
            let slot = match item {
                None => HashMap::new(),
                Some(stack) => HashMap::from([
                    ("id".to_string(), fastnbt::Value::Short(stack.id)),
                    ("Count".to_string(), fastnbt::Value::Byte(stack.count as i8)),
                    ("Damage".to_string(), fastnbt::Value::Short(stack.damage)),
                ]),
            };
            compound.insert("Item".to_string(), fastnbt::Value::Compound(slot));
            compound.insert(
                "ItemRotation".to_string(),
                fastnbt::Value::Int(i32::from(*rotation)),
            );
        }
    }
    Ok(fastnbt::Value::Compound(compound))
}

/// Decode one snapshot hanging back into the exact store row. Fail-closed
/// on every divergence between envelope and vanilla projection, exactly
/// like [`decode_drop`]; the entity additionally must satisfy the hanging
/// store's own contract and live in the chunk column that stores it.
pub(crate) fn decode_hanging(chunk: (i32, i32), value: &fastnbt::Value) -> io::Result<Hanging> {
    let (fields, kind) = envelope_of(value)?;
    if kind != "hang" {
        return Err(invalid("snapshot entity is not a hanging entity"));
    }
    let payload = envelope_text(fields)?;
    let envelope: HangEnvelope =
        serde_json::from_str(payload).map_err(|_| invalid("invalid snapshot entity envelope"))?;
    if envelope.v != ENVELOPE_VERSION || envelope.k != "hang" {
        return Err(invalid("unknown snapshot entity envelope"));
    }
    let entity = envelope.h;
    // The store's own row contract (ids, faces, bounds, motifs, frame
    // items) runs before anything is kept.
    if !entity.valid() {
        return Err(invalid("snapshot hanging identity invalid"));
    }
    let at = entity.anchor();
    if (at[0].div_euclid(16), at[2].div_euclid(16)) != chunk {
        return Err(invalid("snapshot hanging outside its chunk column"));
    }
    // The vanilla projection must agree with the payload: a tampered
    // snapshot can never render a different entity than the one restored.
    let expected_class = match entity.kind() {
        Kind::Frame { .. } => "ItemFrame",
        Kind::Painting { .. } => "Painting",
    };
    if !matches!(fields.get("id"), Some(fastnbt::Value::String(class)) if class == expected_class) {
        return Err(invalid(
            "snapshot hanging class disagrees with its envelope",
        ));
    }
    let coordinates = match fields.get("Pos") {
        Some(fastnbt::Value::List(entries)) if entries.len() == 3 => entries,
        _ => return Err(invalid("snapshot hanging Pos must hold three doubles")),
    };
    for (index, coordinate) in coordinates.iter().enumerate() {
        let fastnbt::Value::Double(seen) = coordinate else {
            return Err(invalid("snapshot hanging Pos entries must be doubles"));
        };
        let exact = f64::from(at[index]) + 0.5;
        if (*seen - exact).abs() > 0.05 {
            return Err(invalid("snapshot hanging Pos disagrees with its envelope"));
        }
    }
    if !matches!(fields.get("Direction"), Some(fastnbt::Value::Int(seen)) if *seen == entity.direction())
    {
        return Err(invalid(
            "snapshot hanging Direction disagrees with its envelope",
        ));
    }
    match entity.kind() {
        Kind::Painting { title, .. } => {
            if !matches!(fields.get("Motive"), Some(fastnbt::Value::String(motive)) if motive == title)
            {
                return Err(invalid(
                    "snapshot painting Motive disagrees with its envelope",
                ));
            }
        }
        Kind::Frame { item, rotation } => {
            if !matches!(fields.get("ItemRotation"), Some(fastnbt::Value::Int(seen)) if *seen == i32::from(*rotation))
            {
                return Err(invalid(
                    "snapshot frame ItemRotation disagrees with its envelope",
                ));
            }
            let Some(fastnbt::Value::Compound(slot)) = fields.get("Item") else {
                return Err(invalid("snapshot frame Item slot missing"));
            };
            let slot_matches = match item {
                None => slot.is_empty(),
                Some(stack) => {
                    matches!(slot.get("id"), Some(fastnbt::Value::Short(id)) if *id == stack.id)
                        && matches!(slot.get("Count"), Some(fastnbt::Value::Byte(count)) if u8::try_from(*count) == Ok(stack.count))
                        && matches!(slot.get("Damage"), Some(fastnbt::Value::Short(damage)) if *damage == stack.damage)
                }
            };
            if !slot_matches {
                return Err(invalid(
                    "snapshot frame Item slot disagrees with its envelope",
                ));
            }
        }
    }
    Ok(entity)
}

/// Vanilla 1.7.10 `Boat` projection of one persisted boat, with the exact
/// engine row in the `IRW1` envelope (docs/68). `Pos` is the stored float
/// position, `Motion` the stored x/z drift and `Rotation` the stored yaw,
/// so the vanilla compound renders the same vessel the engine restores.
pub(crate) fn encode_boat(row: &StoredBoat) -> io::Result<fastnbt::Value> {
    let envelope = BoatEnvelope {
        v: ENVELOPE_VERSION,
        k: "boat".to_string(),
        b: row.clone(),
    };
    let payload = serde_json::to_vec(&envelope)
        .map_err(|_| invalid("snapshot boat envelope serialization failed"))?;
    if payload.len() as u64 > MAX_ENVELOPE_BYTES {
        return Err(invalid("snapshot boat envelope oversized"));
    }
    let text = String::from_utf8(payload).map_err(|_| invalid("envelope must be UTF-8"))?;
    let doubles = |values: [f64; 3]| {
        fastnbt::Value::List(values.into_iter().map(fastnbt::Value::Double).collect())
    };
    let compound = HashMap::from([
        ("id".to_string(), fastnbt::Value::String("Boat".to_string())),
        (
            "Pos".to_string(),
            doubles([row.position.x, row.position.y, row.position.z]),
        ),
        (
            "Motion".to_string(),
            doubles([row.velocity[0], 0.0, row.velocity[1]]),
        ),
        (
            "Rotation".to_string(),
            fastnbt::Value::List(vec![
                fastnbt::Value::Float(row.heading),
                fastnbt::Value::Float(0.0),
            ]),
        ),
        (ENVELOPE_KEY.to_string(), fastnbt::Value::String(text)),
    ]);
    Ok(fastnbt::Value::Compound(compound))
}

/// Decode one snapshot boat back into the exact store row. Fail-closed on
/// every divergence between envelope and vanilla projection, exactly like
/// [`decode_drop`]: the registry's own row contract, the chunk column, the
/// class label and all three projected lists must agree before the row is
/// kept.
pub(crate) fn decode_boat(chunk: (i32, i32), value: &fastnbt::Value) -> io::Result<StoredBoat> {
    let (fields, kind) = envelope_of(value)?;
    if kind != "boat" {
        return Err(invalid("snapshot entity is not a boat"));
    }
    let payload = envelope_text(fields)?;
    let envelope: BoatEnvelope =
        serde_json::from_str(payload).map_err(|_| invalid("invalid snapshot entity envelope"))?;
    if envelope.v != ENVELOPE_VERSION || envelope.k != "boat" {
        return Err(invalid("unknown snapshot entity envelope"));
    }
    let row = envelope.b;
    // The store's own row contract (id floor, bounded position/velocity,
    // heading inside 0..360) runs before anything is kept.
    if !row.valid() {
        return Err(invalid("snapshot boat identity invalid"));
    }
    let at = (
        (row.position.x.floor() as i32).div_euclid(16),
        (row.position.z.floor() as i32).div_euclid(16),
    );
    if at != chunk {
        return Err(invalid("snapshot boat outside its chunk column"));
    }
    // The vanilla projection must agree with the payload: a tampered
    // snapshot can never render a different vessel than the one restored.
    if !matches!(fields.get("id"), Some(fastnbt::Value::String(class)) if class == "Boat") {
        return Err(invalid("snapshot boat class disagrees with its envelope"));
    }
    let coordinates = match fields.get("Pos") {
        Some(fastnbt::Value::List(entries)) if entries.len() == 3 => entries,
        _ => return Err(invalid("snapshot boat Pos must hold three doubles")),
    };
    for (index, coordinate) in coordinates.iter().enumerate() {
        let fastnbt::Value::Double(seen) = coordinate else {
            return Err(invalid("snapshot boat Pos entries must be doubles"));
        };
        let exact = [row.position.x, row.position.y, row.position.z][index];
        if (*seen - exact).abs() > 0.05 {
            return Err(invalid("snapshot boat Pos disagrees with its envelope"));
        }
    }
    let expected_motion = [row.velocity[0], 0.0, row.velocity[1]];
    let motion = match fields.get("Motion") {
        Some(fastnbt::Value::List(entries)) if entries.len() == 3 => entries,
        _ => return Err(invalid("snapshot boat Motion must hold three doubles")),
    };
    for (index, entry) in motion.iter().enumerate() {
        let fastnbt::Value::Double(seen) = entry else {
            return Err(invalid("snapshot boat Motion entries must be doubles"));
        };
        if (*seen - expected_motion[index]).abs() > 0.05 {
            return Err(invalid("snapshot boat Motion disagrees with its envelope"));
        }
    }
    let rotation = match fields.get("Rotation") {
        Some(fastnbt::Value::List(entries)) if entries.len() == 2 => entries,
        _ => return Err(invalid("snapshot boat Rotation must hold two floats")),
    };
    for (index, entry) in rotation.iter().enumerate() {
        let fastnbt::Value::Float(seen) = entry else {
            return Err(invalid("snapshot boat Rotation entries must be floats"));
        };
        let exact = if index == 0 {
            f64::from(row.heading)
        } else {
            0.0
        };
        if (f64::from(*seen) - exact).abs() > 0.05 {
            return Err(invalid(
                "snapshot boat Rotation disagrees with its envelope",
            ));
        }
    }
    Ok(row)
}

/// Vanilla 1.7.10 `MinecartRideable` / `MinecartChest` projection of one
/// persisted cart, with the exact engine row in the `IRW1` envelope
/// (docs/68). `Motion` carries the stored speed along the cart's rail axis,
/// so the vanilla compound drifts the way the engine will move it. The
/// chest cart's 27-slot container rides only in the envelope bytes - the
/// same documented projection choice as item stacks on drops and frames
/// (docs/63, docs/66).
pub(crate) fn encode_minecart(row: &StoredCart) -> io::Result<fastnbt::Value> {
    let envelope = CartEnvelope {
        v: ENVELOPE_VERSION,
        k: "cart".to_string(),
        c: row.clone(),
    };
    let payload = serde_json::to_vec(&envelope)
        .map_err(|_| invalid("snapshot minecart envelope serialization failed"))?;
    if payload.len() as u64 > MAX_ENVELOPE_BYTES {
        return Err(invalid("snapshot minecart envelope oversized"));
    }
    let text = String::from_utf8(payload).map_err(|_| invalid("envelope must be UTF-8"))?;
    let along = row.speed * f64::from(row.direction);
    let motion = if row.east_west {
        [along, 0.0, 0.0]
    } else {
        [0.0, 0.0, along]
    };
    let compound = HashMap::from([
        (
            "id".to_string(),
            fastnbt::Value::String(
                if row.chest {
                    "MinecartChest"
                } else {
                    "MinecartRideable"
                }
                .to_string(),
            ),
        ),
        (
            "Pos".to_string(),
            fastnbt::Value::List(
                [row.position.x, row.position.y, row.position.z]
                    .into_iter()
                    .map(fastnbt::Value::Double)
                    .collect(),
            ),
        ),
        (
            "Motion".to_string(),
            fastnbt::Value::List(motion.into_iter().map(fastnbt::Value::Double).collect()),
        ),
        (
            "Rotation".to_string(),
            fastnbt::Value::List(vec![fastnbt::Value::Float(0.0), fastnbt::Value::Float(0.0)]),
        ),
        (ENVELOPE_KEY.to_string(), fastnbt::Value::String(text)),
    ]);
    Ok(fastnbt::Value::Compound(compound))
}

/// Decode one snapshot minecart back into the exact store row, including
/// the chest cart's container (which travels in the envelope). Fail-closed
/// on every divergence, exactly like [`decode_boat`].
pub(crate) fn decode_minecart(chunk: (i32, i32), value: &fastnbt::Value) -> io::Result<StoredCart> {
    let (fields, kind) = envelope_of(value)?;
    if kind != "cart" {
        return Err(invalid("snapshot entity is not a minecart"));
    }
    let payload = envelope_text(fields)?;
    let envelope: CartEnvelope =
        serde_json::from_str(payload).map_err(|_| invalid("invalid snapshot entity envelope"))?;
    if envelope.v != ENVELOPE_VERSION || envelope.k != "cart" {
        return Err(invalid("unknown snapshot entity envelope"));
    }
    let row = envelope.c;
    // The store's own row contract (id floor, bounded position/speed,
    // -1|1 direction, chest container shape, valid stacks) runs first.
    if !row.valid() {
        return Err(invalid("snapshot minecart identity invalid"));
    }
    let at = (
        (row.position.x.floor() as i32).div_euclid(16),
        (row.position.z.floor() as i32).div_euclid(16),
    );
    if at != chunk {
        return Err(invalid("snapshot minecart outside its chunk column"));
    }
    let expected_class = if row.chest {
        "MinecartChest"
    } else {
        "MinecartRideable"
    };
    if !matches!(fields.get("id"), Some(fastnbt::Value::String(class)) if class == expected_class) {
        return Err(invalid(
            "snapshot minecart class disagrees with its envelope",
        ));
    }
    let coordinates = match fields.get("Pos") {
        Some(fastnbt::Value::List(entries)) if entries.len() == 3 => entries,
        _ => return Err(invalid("snapshot minecart Pos must hold three doubles")),
    };
    for (index, coordinate) in coordinates.iter().enumerate() {
        let fastnbt::Value::Double(seen) = coordinate else {
            return Err(invalid("snapshot minecart Pos entries must be doubles"));
        };
        let exact = [row.position.x, row.position.y, row.position.z][index];
        if (*seen - exact).abs() > 0.05 {
            return Err(invalid("snapshot minecart Pos disagrees with its envelope"));
        }
    }
    let along = row.speed * f64::from(row.direction);
    let expected_motion = if row.east_west {
        [along, 0.0, 0.0]
    } else {
        [0.0, 0.0, along]
    };
    let motion = match fields.get("Motion") {
        Some(fastnbt::Value::List(entries)) if entries.len() == 3 => entries,
        _ => return Err(invalid("snapshot minecart Motion must hold three doubles")),
    };
    for (index, entry) in motion.iter().enumerate() {
        let fastnbt::Value::Double(seen) = entry else {
            return Err(invalid("snapshot minecart Motion entries must be doubles"));
        };
        if (*seen - expected_motion[index]).abs() > 0.05 {
            return Err(invalid(
                "snapshot minecart Motion disagrees with its envelope",
            ));
        }
    }
    let rotation = match fields.get("Rotation") {
        Some(fastnbt::Value::List(entries)) if entries.len() == 2 => entries,
        _ => return Err(invalid("snapshot minecart Rotation must hold two floats")),
    };
    for entry in rotation {
        let fastnbt::Value::Float(seen) = entry else {
            return Err(invalid("snapshot minecart Rotation entries must be floats"));
        };
        if f64::from(*seen).abs() > 0.05 {
            return Err(invalid(
                "snapshot minecart Rotation disagrees with its envelope",
            ));
        }
    }
    Ok(row)
}

/// Vanilla 1.7.10 `LivingEntity`-shaped projection of one persisted Mob
/// (docs/69): the `EntityList` class label (`EntityHorse`, `VillagerGolem`,
/// `LavaSlime`, `WitherBoss`, …), the stored position, a zero `Motion` and
/// `Rotation` — the persisted row carries no motion, exactly like a freshly
/// summoned idle Mob — plus the stored `Health`. The full engine row rides
/// only in the envelope bytes; encode/decode validation lives in
/// [`crate::mobs`] because `Mob` and the row contract are private there.
pub(crate) fn encode_mob(row: &crate::mobs::MobExportRow) -> io::Result<fastnbt::Value> {
    if row.envelope.len() as u64 > MAX_ENVELOPE_BYTES {
        return Err(invalid("snapshot mob envelope oversized"));
    }
    let compound = HashMap::from([
        (
            "id".to_string(),
            fastnbt::Value::String(row.class.to_string()),
        ),
        (
            "Pos".to_string(),
            fastnbt::Value::List(
                [row.position.x, row.position.y, row.position.z]
                    .into_iter()
                    .map(fastnbt::Value::Double)
                    .collect(),
            ),
        ),
        (
            "Motion".to_string(),
            fastnbt::Value::List(vec![
                fastnbt::Value::Double(0.0),
                fastnbt::Value::Double(0.0),
                fastnbt::Value::Double(0.0),
            ]),
        ),
        (
            "Rotation".to_string(),
            fastnbt::Value::List(vec![fastnbt::Value::Float(0.0), fastnbt::Value::Float(0.0)]),
        ),
        (
            "Health".to_string(),
            fastnbt::Value::Float(f32::from(row.health)),
        ),
        (
            ENVELOPE_KEY.to_string(),
            fastnbt::Value::String(row.envelope.clone()),
        ),
    ]);
    Ok(fastnbt::Value::Compound(compound))
}

/// Vanilla 1.7.10 `Arrow` projection (docs/71): the stored position, the
/// stored velocity verbatim as `Motion` (arrows are the one snapshot class
/// whose persisted row includes flight state), the zero `Rotation` the
/// engine stores (vanilla derives heading from motion), and the exact store
/// row as envelope JSON. Encode lives here with the other projections; the
/// contract re-checks live in [`crate::mobs::decode_snapshot_arrow`].
pub(crate) fn encode_arrow(row: &crate::mobs::ArrowExportRow) -> io::Result<fastnbt::Value> {
    if row.envelope.len() as u64 > MAX_ENVELOPE_BYTES {
        return Err(invalid("snapshot arrow envelope oversized"));
    }
    let compound = HashMap::from([
        (
            "id".to_string(),
            fastnbt::Value::String(row.class.to_string()),
        ),
        (
            "Pos".to_string(),
            fastnbt::Value::List(
                [row.position.x, row.position.y, row.position.z]
                    .into_iter()
                    .map(fastnbt::Value::Double)
                    .collect(),
            ),
        ),
        (
            "Motion".to_string(),
            fastnbt::Value::List(
                row.velocity
                    .into_iter()
                    .map(fastnbt::Value::Double)
                    .collect(),
            ),
        ),
        (
            "Rotation".to_string(),
            fastnbt::Value::List(vec![fastnbt::Value::Float(0.0), fastnbt::Value::Float(0.0)]),
        ),
        (
            ENVELOPE_KEY.to_string(),
            fastnbt::Value::String(row.envelope.clone()),
        ),
    ]);
    Ok(fastnbt::Value::Compound(compound))
}

/// Vanilla 1.7.10 `XPOrb` projection (docs/71): stored position, zero
/// `Motion`/`Rotation` and the amount as the 1.7.10 Short `Value` verified
/// against the decompiled `EntityXPOrb` (`setShort("Value", …)`). The u64
/// despawn age rides only in the envelope, like a Mob's AI timers.
pub(crate) fn encode_orb(row: &crate::mobs::OrbExportRow) -> io::Result<fastnbt::Value> {
    if row.envelope.len() as u64 > MAX_ENVELOPE_BYTES {
        return Err(invalid("snapshot orb envelope oversized"));
    }
    let compound = HashMap::from([
        (
            "id".to_string(),
            fastnbt::Value::String(crate::mobs::XPORB_NBT_ID.to_string()),
        ),
        (
            "Pos".to_string(),
            fastnbt::Value::List(
                [row.position.x, row.position.y, row.position.z]
                    .into_iter()
                    .map(fastnbt::Value::Double)
                    .collect(),
            ),
        ),
        (
            "Motion".to_string(),
            fastnbt::Value::List(vec![
                fastnbt::Value::Double(0.0),
                fastnbt::Value::Double(0.0),
                fastnbt::Value::Double(0.0),
            ]),
        ),
        (
            "Rotation".to_string(),
            fastnbt::Value::List(vec![fastnbt::Value::Float(0.0), fastnbt::Value::Float(0.0)]),
        ),
        (
            "Value".to_string(),
            fastnbt::Value::Short(row.amount as i16),
        ),
        (
            ENVELOPE_KEY.to_string(),
            fastnbt::Value::String(row.envelope.clone()),
        ),
    ]);
    Ok(fastnbt::Value::Compound(compound))
}

/// One engine entity restored from this exporter's `Entities` envelope.
/// The Mob row is boxed: a full `Mob` (trades, horse pack, owner UUID) is
/// far larger than the other rows and must not inflate every decode.
#[derive(Debug)]
pub(crate) enum SnapshotEntity {
    Drop(GroundItem),
    Hanging(Hanging),
    Boat(StoredBoat),
    Minecart(StoredCart),
    Mob(Box<crate::mobs::ImportedMob>),
    Arrow(crate::mobs::ImportedArrow),
    Orb(crate::mobs::ImportedOrb),
}

/// Route one snapshot entity to the decoder for its envelope kind. Every
/// compound without our envelope, and every envelope kind this server does
/// not implement yet, refuses the whole import - foreign entity absorption
/// stays explicitly fail-closed.
pub(crate) fn decode_entity(
    chunk: (i32, i32),
    value: &fastnbt::Value,
) -> io::Result<SnapshotEntity> {
    let (_, kind) = envelope_of(value)?;
    match kind.as_str() {
        "drop" => Ok(SnapshotEntity::Drop(decode_drop(chunk, value)?)),
        "hang" => Ok(SnapshotEntity::Hanging(decode_hanging(chunk, value)?)),
        "boat" => Ok(SnapshotEntity::Boat(decode_boat(chunk, value)?)),
        "cart" => Ok(SnapshotEntity::Minecart(decode_minecart(chunk, value)?)),
        "mob" => Ok(SnapshotEntity::Mob(Box::new(
            crate::mobs::decode_snapshot_mob(chunk, value)?,
        ))),
        "arrow" => Ok(SnapshotEntity::Arrow(crate::mobs::decode_snapshot_arrow(
            chunk, value,
        )?)),
        "orb" => Ok(SnapshotEntity::Orb(crate::mobs::decode_snapshot_orb(
            chunk, value,
        )?)),
        _ => Err(invalid("unknown snapshot entity envelope kind")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> GroundItem {
        GroundItem {
            id: 1_000_000_007,
            position: [3 * 32 + 16, 64 * 32 + 8, -2 * 32 + 20],
            stack: crate::inventory::Stack {
                id: 280,
                count: 12,
                damage: 0,
                nbt: None,
            },
        }
    }

    #[test]
    fn drop_envelope_roundtrips_exactly() {
        let item = sample();
        let encoded = encode_drop(&item).unwrap();
        let chunk = (
            item.position[0].div_euclid(32).div_euclid(16),
            item.position[2].div_euclid(32).div_euclid(16),
        );
        let decoded = decode_drop(chunk, &encoded).unwrap();
        assert_eq!(
            decoded, item,
            "the envelope must restore the exact store row"
        );
    }

    #[test]
    fn entities_without_the_envelope_are_refused() {
        // A vanilla-shaped dropped-item compound (no IRW1) must never import:
        // vanilla-world entity absorption stays explicitly fail-closed.
        let vanilla = HashMap::from([
            ("id".to_string(), fastnbt::Value::String("Item".to_string())),
            (
                "Pos".to_string(),
                fastnbt::Value::List(vec![
                    fastnbt::Value::Double(3.5),
                    fastnbt::Value::Double(64.25),
                    fastnbt::Value::Double(-1.375),
                ]),
            ),
            ("Age".to_string(), fastnbt::Value::Short(12)),
        ]);
        let value = fastnbt::Value::Compound(vanilla);
        let error = decode_drop((0, 0), &value).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        // The dispatcher refuses them the same way.
        let error = decode_entity((0, 0), &value).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn forged_envelopes_fail_closed() {
        let item = sample();
        let chunk = (
            item.position[0].div_euclid(32).div_euclid(16),
            item.position[2].div_euclid(32).div_euclid(16),
        );
        let valid = encode_drop(&item).unwrap();
        let fastnbt::Value::Compound(fields) = &valid else {
            unreachable!()
        };
        let rebuild = |overrides: Vec<(String, fastnbt::Value)>| {
            let mut copy = fields.clone();
            for (key, value) in overrides {
                copy.insert(key, value);
            }
            fastnbt::Value::Compound(copy)
        };
        // Unknown envelope version or kind is a format this server cannot
        // understand: refuse instead of half-importing.
        let v2 = DropEnvelope {
            v: 2,
            k: "drop".to_string(),
            g: item.clone(),
        };
        assert!(decode_drop(
            chunk,
            &rebuild(vec![(
                ENVELOPE_KEY.to_string(),
                fastnbt::Value::String(serde_json::to_string(&v2).unwrap()),
            )])
        )
        .is_err());
        let other = DropEnvelope {
            v: 1,
            k: "mob".to_string(),
            g: item.clone(),
        };
        assert!(decode_drop(
            chunk,
            &rebuild(vec![(
                ENVELOPE_KEY.to_string(),
                fastnbt::Value::String(serde_json::to_string(&other).unwrap()),
            )])
        )
        .is_err());
        // The dispatcher shares the same unknown-kind gate.
        assert!(decode_entity(
            chunk,
            &rebuild(vec![(
                ENVELOPE_KEY.to_string(),
                fastnbt::Value::String(serde_json::to_string(&other).unwrap()),
            )])
        )
        .is_err());
        // Payload entries outside the store contract are refused.
        let mut weak_stack = item.clone();
        weak_stack.stack.count = 0;
        let weak = DropEnvelope {
            v: 1,
            k: "drop".to_string(),
            g: weak_stack,
        };
        assert!(decode_drop(
            chunk,
            &rebuild(vec![(
                ENVELOPE_KEY.to_string(),
                fastnbt::Value::String(serde_json::to_string(&weak).unwrap()),
            )])
        )
        .is_err());
        // A vanilla projection tampered away from the payload is refused:
        // the class label, the position and the slot must all agree.
        assert!(decode_drop(
            chunk,
            &rebuild(vec![(
                "id".to_string(),
                fastnbt::Value::String("XPOrb".to_string()),
            )])
        )
        .is_err());
        assert!(decode_drop(
            chunk,
            &rebuild(vec![(
                "Pos".to_string(),
                fastnbt::Value::List(vec![
                    fastnbt::Value::Double(9_000.0),
                    fastnbt::Value::Double(64.0),
                    fastnbt::Value::Double(9_000.0),
                ]),
            )])
        )
        .is_err());
        let tampered_slot = HashMap::from([
            ("id".to_string(), fastnbt::Value::Short(46)),
            ("Count".to_string(), fastnbt::Value::Byte(64)),
            ("Damage".to_string(), fastnbt::Value::Short(0)),
        ]);
        assert!(decode_drop(
            chunk,
            &rebuild(vec![(
                "Item".to_string(),
                fastnbt::Value::Compound(tampered_slot),
            )])
        )
        .is_err());
        // The entity must live in the chunk column it was stored under.
        assert!(decode_drop((chunk.0 + 1, chunk.1), &valid).is_err());
        // Oversized payloads are refused before parsing.
        let huge = rebuild(vec![(
            ENVELOPE_KEY.to_string(),
            fastnbt::Value::String("x".repeat(5_000)),
        )]);
        assert!(decode_drop(chunk, &huge).is_err());
    }

    /// A wall at (-2, 64, 5) with face 2 (north): the anchor air cell sits
    /// at (-2, 64, 4), in chunk column (-1, 0). The frame stands on a
    /// cobblestone wall at (3, 64, 20) with face 3 (south).
    fn hanging_samples() -> Vec<Hanging> {
        use crate::hanging::Hangings;
        let mut world = crate::world::World::new();
        world.import_block(-2, 64, 5, 1 << 4).unwrap();
        world.import_block(3, 64, 20, 4 << 4).unwrap();
        let (state, painting) = Hangings::default()
            .stage_place(&world, (-2, 64, 5), 2, 321)
            .unwrap()
            .unwrap();
        let (state, frame) = state
            .stage_place(&world, (3, 64, 20), 3, 389)
            .unwrap()
            .unwrap();
        let (state, _debit, _packet) = state
            .stage_frame_use(
                frame.id,
                Some(crate::inventory::Stack {
                    id: 276,
                    count: 1,
                    damage: 3,
                    nbt: None,
                }),
            )
            .unwrap()
            .unwrap();
        let filled = state.get(frame.id).unwrap().clone();
        vec![painting, filled]
    }

    fn chunk_of(entity: &Hanging) -> (i32, i32) {
        let at = entity.anchor();
        (at[0].div_euclid(16), at[2].div_euclid(16))
    }

    #[test]
    fn hanging_envelopes_roundtrip_exactly() {
        for entity in hanging_samples() {
            let encoded = encode_hanging(&entity).unwrap();
            let decoded = decode_hanging(chunk_of(&entity), &encoded).unwrap();
            assert_eq!(
                decoded, entity,
                "the envelope must restore the exact store row"
            );
            // And the dispatcher routes it to the hanging variant.
            match decode_entity(chunk_of(&entity), &encoded).unwrap() {
                SnapshotEntity::Hanging(routed) => assert_eq!(routed, entity),
                other => panic!("envelope kind misrouted: {other:?}"),
            }
        }
    }

    #[test]
    fn vanilla_hangings_without_the_envelope_are_refused() {
        // A real vanilla 1.7.10 painting compound: correct keys, no IRW1.
        let vanilla = HashMap::from([
            (
                "id".to_string(),
                fastnbt::Value::String("Painting".to_string()),
            ),
            (
                "Pos".to_string(),
                fastnbt::Value::List(vec![
                    fastnbt::Value::Double(-1.5),
                    fastnbt::Value::Double(64.5),
                    fastnbt::Value::Double(4.5),
                ]),
            ),
            ("Direction".to_string(), fastnbt::Value::Int(2)),
            (
                "Motive".to_string(),
                fastnbt::Value::String("Graham".to_string()),
            ),
        ]);
        let value = fastnbt::Value::Compound(vanilla);
        assert!(decode_hanging((-1, 0), &value).is_err());
        assert!(decode_entity((-1, 0), &value).is_err());
    }

    #[test]
    fn forged_hanging_projections_fail_closed() {
        for entity in hanging_samples() {
            let chunk = chunk_of(&entity);
            let valid = encode_hanging(&entity).unwrap();
            let fastnbt::Value::Compound(fields) = &valid else {
                unreachable!()
            };
            let rebuild = |overrides: Vec<(&str, fastnbt::Value)>| {
                let mut copy = fields.clone();
                for (key, value) in overrides {
                    copy.insert(key.to_string(), value);
                }
                fastnbt::Value::Compound(copy)
            };
            // Class label swapped against the envelope kind.
            let swapped = match entity.kind() {
                Kind::Frame { .. } => "Painting",
                Kind::Painting { .. } => "ItemFrame",
            };
            assert!(
                decode_hanging(
                    chunk,
                    &rebuild(vec![("id", fastnbt::Value::String(swapped.to_owned()))])
                )
                .is_err(),
                "{swapped} label must not match this envelope"
            );
            // Direction tampered away from the stored face.
            assert!(decode_hanging(
                chunk,
                &rebuild(vec![(
                    "Direction",
                    fastnbt::Value::Int((entity.direction() + 1) % 4),
                )])
            )
            .is_err());
            // Pos drifted a whole block off the anchor cell.
            assert!(decode_hanging(
                chunk,
                &rebuild(vec![(
                    "Pos",
                    fastnbt::Value::List(vec![
                        fastnbt::Value::Double(f64::from(entity.anchor()[0]) + 1.5),
                        fastnbt::Value::Double(f64::from(entity.anchor()[1]) + 0.5),
                        fastnbt::Value::Double(f64::from(entity.anchor()[2]) + 0.5),
                    ]),
                )])
            )
            .is_err());
            // The entity must live in the chunk column it was stored under.
            assert!(decode_hanging((chunk.0 + 1, chunk.1), &valid).is_err());
            // Class-specific fields must agree with the payload too.
            match entity.kind() {
                Kind::Frame { .. } => {
                    let Some(fastnbt::Value::Int(rotation)) = fields.get("ItemRotation") else {
                        panic!("encoded frame carries ItemRotation")
                    };
                    assert!(decode_hanging(
                        chunk,
                        &rebuild(vec![(
                            "ItemRotation",
                            fastnbt::Value::Int((rotation + 1) % 8),
                        )])
                    )
                    .is_err());
                    let tampered = HashMap::from([
                        ("id".to_string(), fastnbt::Value::Short(9999)),
                        ("Count".to_string(), fastnbt::Value::Byte(1)),
                        ("Damage".to_string(), fastnbt::Value::Short(0)),
                    ]);
                    assert!(decode_hanging(
                        chunk,
                        &rebuild(vec![("Item", fastnbt::Value::Compound(tampered))])
                    )
                    .is_err());
                    assert!(decode_hanging(
                        chunk,
                        &rebuild(vec![("Item", fastnbt::Value::Int(3))])
                    )
                    .is_err());
                }
                Kind::Painting { .. } => {
                    assert!(decode_hanging(
                        chunk,
                        &rebuild(vec![(
                            "Motive",
                            fastnbt::Value::String("Graham".to_owned()),
                        )])
                    )
                    .is_err());
                    assert!(decode_hanging(
                        chunk,
                        &rebuild(vec![("Motive", fastnbt::Value::Int(2))])
                    )
                    .is_err());
                }
            }
        }
    }

    /// Rewrite the `IRW1` JSON payload of one encoded entity.
    fn reforge(
        entity_value: &fastnbt::Value,
        patch: impl Fn(&mut serde_json::Value),
    ) -> fastnbt::Value {
        let fastnbt::Value::Compound(fields) = entity_value else {
            unreachable!()
        };
        let mut copy = fields.clone();
        let Some(fastnbt::Value::String(payload)) = fields.get(ENVELOPE_KEY) else {
            unreachable!()
        };
        let mut json: serde_json::Value = serde_json::from_str(payload).unwrap();
        patch(&mut json);
        copy.insert(
            ENVELOPE_KEY.to_string(),
            fastnbt::Value::String(serde_json::to_string(&json).unwrap()),
        );
        fastnbt::Value::Compound(copy)
    }

    #[test]
    fn forged_hanging_envelope_payloads_fail_closed() {
        for entity in hanging_samples() {
            let chunk = chunk_of(&entity);
            let valid = encode_hanging(&entity).unwrap();
            // An id below the store's entity-id floor breaks its contract.
            let low = reforge(&valid, |json| {
                json["h"]["id"] = serde_json::Value::from(1_599_999_999_i64);
            });
            assert!(decode_hanging(chunk, &low).is_err());
            // A face byte outside the four mounting directions.
            let face = reforge(&valid, |json| {
                json["h"]["face"] = serde_json::Value::from(7);
            });
            assert!(decode_hanging(chunk, &face).is_err());
            // A frame payload rotating outside 0..=7.
            let spin = reforge(&valid, |json| {
                json["h"]["kind"]["rotation"] = serde_json::Value::from(9);
            });
            if matches!(entity.kind(), Kind::Frame { .. }) {
                assert!(decode_hanging(chunk, &spin).is_err());
            }
        }
        // A painting payload naming a motif outside the 1.7.10 table (1.8+
        // art or pure forgery) never imports.
        let painting = hanging_samples()
            .into_iter()
            .find(|entity| matches!(entity.kind(), Kind::Painting { .. }))
            .unwrap();
        let forged = reforge(&encode_hanging(&painting).unwrap(), |json| {
            json["h"]["kind"]["title"] = serde_json::Value::from("Backplant")
        });
        assert!(decode_hanging(chunk_of(&painting), &forged).is_err());
    }

    /// Track C4x (docs/68): the rows are parsed from the stores' own
    /// persisted JSON contract, proving the envelope carries exactly the
    /// `.boats.json` / `.minecarts.json` bytes: a drifting boat, a rideable
    /// cart moving along the east-west axis and a chest cart carrying two
    /// stacks inside its full 27-slot container.
    fn boat_sample() -> StoredBoat {
        serde_json::from_str(
            r#"{"id":1400000,"position":{"x":2.5,"y":64.45,"z":1.5},"velocity":[0.12,-0.3],"heading":123.5}"#,
        )
        .unwrap()
    }

    fn cart_samples() -> Vec<(StoredCart, &'static str)> {
        let rideable: StoredCart = serde_json::from_str(
            r#"{"id":1500000,"position":{"x":0.5,"y":65.5,"z":0.5},"speed":0.25,"direction":-1,"east_west":true,"chest":false,"contents":[]}"#,
        )
        .unwrap();
        let mut chest = String::from(
            r#"{"id":1500001,"position":{"x":4.5,"y":65.5,"z":0.5},"speed":0.0,"direction":1,"east_west":false,"chest":true,"contents":["#,
        );
        for slot in 0..27 {
            if slot > 0 {
                chest.push(',');
            }
            match slot {
                0 => chest.push_str(r#"{"id":267,"count":1,"damage":0}"#),
                26 => chest.push_str(r#"{"id":331,"count":64,"damage":0}"#),
                _ => chest.push_str("null"),
            }
        }
        chest.push_str("]}");
        let chest: StoredCart = serde_json::from_str(&chest).unwrap();
        vec![(rideable, "MinecartRideable"), (chest, "MinecartChest")]
    }

    #[test]
    fn vehicle_envelopes_roundtrip_exactly() {
        let boat = boat_sample();
        let encoded = encode_boat(&boat).unwrap();
        assert_eq!(
            decode_boat((0, 0), &encoded).unwrap(),
            boat,
            "the envelope must restore the exact store row"
        );
        match decode_entity((0, 0), &encoded).unwrap() {
            SnapshotEntity::Boat(routed) => assert_eq!(routed, boat),
            other => panic!("envelope kind misrouted: {other:?}"),
        }
        for (cart, class) in cart_samples() {
            let encoded = encode_minecart(&cart).unwrap();
            assert_eq!(
                decode_minecart((0, 0), &encoded).unwrap(),
                cart,
                "the {class} envelope must restore the exact store row, contents included"
            );
            match decode_entity((0, 0), &encoded).unwrap() {
                SnapshotEntity::Minecart(routed) => assert_eq!(routed, cart),
                other => panic!("envelope kind misrouted: {other:?}"),
            }
        }
    }

    #[test]
    fn vanilla_vehicles_without_the_envelope_are_refused() {
        // A real vanilla 1.7.10 Boat compound: correct keys, no IRW1. This
        // is exactly what a foreign world carries; it must never import.
        let boat = HashMap::from([
            ("id".to_string(), fastnbt::Value::String("Boat".to_string())),
            (
                "Pos".to_string(),
                fastnbt::Value::List(vec![
                    fastnbt::Value::Double(2.5),
                    fastnbt::Value::Double(64.45),
                    fastnbt::Value::Double(1.5),
                ]),
            ),
            (
                "Motion".to_string(),
                fastnbt::Value::List(vec![
                    fastnbt::Value::Double(0.12),
                    fastnbt::Value::Double(0.0),
                    fastnbt::Value::Double(-0.3),
                ]),
            ),
            (
                "Rotation".to_string(),
                fastnbt::Value::List(vec![
                    fastnbt::Value::Float(123.5),
                    fastnbt::Value::Float(0.0),
                ]),
            ),
        ]);
        let value = fastnbt::Value::Compound(boat);
        assert!(decode_boat((0, 0), &value).is_err());
        assert!(decode_entity((0, 0), &value).is_err());
        // And both minecart classes the store projects.
        for class in ["MinecartRideable", "MinecartChest"] {
            let cart = HashMap::from([
                ("id".to_string(), fastnbt::Value::String(class.to_string())),
                (
                    "Pos".to_string(),
                    fastnbt::Value::List(vec![
                        fastnbt::Value::Double(0.5),
                        fastnbt::Value::Double(65.5),
                        fastnbt::Value::Double(0.5),
                    ]),
                ),
                (
                    "Rotation".to_string(),
                    fastnbt::Value::List(vec![
                        fastnbt::Value::Float(0.0),
                        fastnbt::Value::Float(0.0),
                    ]),
                ),
            ]);
            let value = fastnbt::Value::Compound(cart);
            assert!(decode_minecart((0, 0), &value).is_err(), "{class}");
            assert!(decode_entity((0, 0), &value).is_err(), "{class}");
        }
    }

    #[test]
    fn forged_vehicle_projections_fail_closed() {
        let doubles = |values: [f64; 3]| {
            fastnbt::Value::List(values.into_iter().map(fastnbt::Value::Double).collect())
        };
        let boat = boat_sample();
        let valid = encode_boat(&boat).unwrap();
        let fastnbt::Value::Compound(fields) = &valid else {
            unreachable!()
        };
        let rebuild = |overrides: Vec<(&str, fastnbt::Value)>| {
            let mut copy = fields.clone();
            for (key, value) in overrides {
                copy.insert(key.to_string(), value);
            }
            fastnbt::Value::Compound(copy)
        };
        // Class label swapped against another engine class.
        assert!(decode_boat(
            (0, 0),
            &rebuild(vec![(
                "id",
                fastnbt::Value::String("MinecartRideable".to_owned()),
            )])
        )
        .is_err());
        // Pos drifted sixty-four blocks across the map.
        assert!(decode_boat((0, 0), &rebuild(vec![("Pos", doubles([66.5, 64.45, 1.5]))])).is_err());
        // Motion wiped the stored drift.
        assert!(decode_boat((0, 0), &rebuild(vec![("Motion", doubles([0.0, 0.0, 0.0]))])).is_err());
        // Motion typed as Ints is a typed lie, not a rounding difference.
        assert!(decode_boat(
            (0, 0),
            &rebuild(vec![(
                "Motion",
                fastnbt::Value::List(vec![
                    fastnbt::Value::Int(0),
                    fastnbt::Value::Int(0),
                    fastnbt::Value::Int(0),
                ]),
            )])
        )
        .is_err());
        // Rotation drifted away from the stored heading.
        assert!(decode_boat(
            (0, 0),
            &rebuild(vec![(
                "Rotation",
                fastnbt::Value::List(vec![
                    fastnbt::Value::Float(44.0),
                    fastnbt::Value::Float(0.0),
                ]),
            )])
        )
        .is_err());
        // The entity must live in the chunk column it was stored under.
        assert!(decode_boat((1, 0), &valid).is_err());
        // Oversized payloads are refused before parsing.
        let huge = rebuild(vec![(
            ENVELOPE_KEY,
            fastnbt::Value::String("x".repeat(5_000)),
        )]);
        assert!(decode_boat((0, 0), &huge).is_err());

        for (cart, class) in cart_samples() {
            let valid = encode_minecart(&cart).unwrap();
            let fastnbt::Value::Compound(fields) = &valid else {
                unreachable!()
            };
            let rebuild = |overrides: Vec<(&str, fastnbt::Value)>| {
                let mut copy = fields.clone();
                for (key, value) in overrides {
                    copy.insert(key.to_string(), value);
                }
                fastnbt::Value::Compound(copy)
            };
            let swapped = if class == "MinecartChest" {
                "MinecartRideable"
            } else {
                "MinecartChest"
            };
            assert!(
                decode_minecart(
                    (0, 0),
                    &rebuild(vec![("id", fastnbt::Value::String(swapped.to_owned()))])
                )
                .is_err(),
                "{swapped} label must not match this envelope"
            );
            assert!(decode_minecart(
                (0, 0),
                &rebuild(vec![("Pos", doubles([9_000.5, 65.5, 0.5]))])
            )
            .is_err());
            // Motion that disagrees with the rail axis (the stored along-axis
            // velocity is -0.25 or 0, so this constant is always forged).
            assert!(
                decode_minecart((0, 0), &rebuild(vec![("Motion", doubles([0.5, 0.0, 0.5]))]))
                    .is_err()
            );
            // Carts carry no heading: a non-zero Rotation is forged.
            assert!(decode_minecart(
                (0, 0),
                &rebuild(vec![(
                    "Rotation",
                    fastnbt::Value::List(vec![
                        fastnbt::Value::Float(90.0),
                        fastnbt::Value::Float(0.0),
                    ]),
                )])
            )
            .is_err());
            assert!(decode_minecart((1, 0), &valid).is_err());
            let huge = rebuild(vec![(
                ENVELOPE_KEY,
                fastnbt::Value::String("x".repeat(5_000)),
            )]);
            assert!(decode_minecart((0, 0), &huge).is_err());
        }
    }

    #[test]
    fn forged_vehicle_envelope_payloads_fail_closed() {
        // Boat payload: id below the registry floor, velocity beyond the
        // physics cap, heading outside the 0..360 row contract.
        let boat = boat_sample();
        let valid = encode_boat(&boat).unwrap();
        let low = reforge(&valid, |json| {
            json["b"]["id"] = serde_json::Value::from(1_399_999_i64);
        });
        assert!(decode_boat((0, 0), &low).is_err());
        let fast = reforge(&valid, |json| {
            json["b"]["velocity"][0] = serde_json::Value::from(9.0_f64);
        });
        assert!(decode_boat((0, 0), &fast).is_err());
        let spun = reforge(&valid, |json| {
            json["b"]["heading"] = serde_json::Value::from(400.0_f64);
        });
        assert!(decode_boat((0, 0), &spun).is_err());
        // A newer envelope version never half-imports, decoder or dispatcher.
        let future = reforge(&valid, |json| json["v"] = serde_json::Value::from(2));
        assert!(decode_boat((0, 0), &future).is_err());
        assert!(decode_entity((0, 0), &future).is_err());
        // Payload routed under another kind: decode_boat refuses, and the
        // dispatcher's own decoder then fails the shape check.
        let crossed = reforge(&valid, |json| {
            json["k"] = serde_json::Value::from("cart");
        });
        assert!(decode_boat((0, 0), &crossed).is_err());
        assert!(decode_entity((0, 0), &crossed).is_err());

        let mut carts = cart_samples();
        let rideable = carts.remove(0).0;
        let chest = carts.pop().expect("chest cart sample").0;
        let cart = encode_minecart(&rideable).unwrap();
        // A direction byte outside -1|1 breaks the row contract.
        let turned = reforge(&cart, |json| {
            json["c"]["direction"] = serde_json::Value::from(3);
        });
        assert!(decode_minecart((0, 0), &turned).is_err());
        // Speed beyond the physics cap.
        let runaway = reforge(&cart, |json| {
            json["c"]["speed"] = serde_json::Value::from(99.0_f64);
        });
        assert!(decode_minecart((0, 0), &runaway).is_err());
        // A rideable cart may never smuggle a container...
        let smuggled = reforge(&cart, |json| {
            json["c"]["contents"] = serde_json::json!([{ "id": 267, "count": 1, "damage": 0 }]);
        });
        assert!(decode_minecart((0, 0), &smuggled).is_err());
        // ...and an id below the minecart floor (inside the boat range)
        // violates the store contract.
        let low = reforge(&cart, |json| {
            json["c"]["id"] = serde_json::Value::from(1_499_999_i64);
        });
        assert!(decode_minecart((0, 0), &low).is_err());
        // A chest cart must keep exactly one full container of valid stacks.
        let chest_value = encode_minecart(&chest).unwrap();
        let emptied = reforge(&chest_value, |json| {
            json["c"]["contents"] = serde_json::json!([])
        });
        assert!(decode_minecart((0, 0), &emptied).is_err());
        let zero = reforge(&chest_value, |json| {
            json["c"]["contents"][26]["count"] = serde_json::Value::from(0);
        });
        assert!(decode_minecart((0, 0), &zero).is_err());
    }

    /// Track C4x-3 (docs/69): one live-backed Mob store with real summons.
    /// `load_or_new` on a missing file yields the fresh store starting at
    /// BASE_ID, so ids and every default match a production world.
    fn mob_store() -> (crate::world::World, crate::mobs::Mobs, std::path::PathBuf) {
        let world = crate::world::World::new();
        let path = std::env::temp_dir().join(format!(
            "ir1710-snapshot-mobs-{}-{:?}.mobs.json",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_file(&path);
        let mobs = crate::mobs::Mobs::load_or_new(&world, true, 2, &path).unwrap();
        (world, mobs, path)
    }

    fn mob_spot(x: f64, y: f64, z: f64) -> crate::player::PlayerPosition {
        crate::player::PlayerPosition { x, y, z }
    }

    /// Summon the six-species spread the docs/69 matrix needs: plain cow,
    /// named zombie, tamed chested donkey, profession-pinned villager,
    /// splitting slime and the 300-HP Wither boss.
    fn mob_samples(
        world: &crate::world::World,
        mobs: &mut crate::mobs::Mobs,
    ) -> Vec<crate::mobs::MobExportRow> {
        use crate::mobs::SummonOptions;
        mobs.summon_command(
            world,
            "Cow",
            mob_spot(0.5, 90.0, 0.5),
            &SummonOptions::default(),
        )
        .unwrap();
        mobs.summon_command(
            world,
            "Zombie",
            mob_spot(10.5, 90.0, 2.5),
            &SummonOptions {
                custom_name: Some("RustTester".to_string()),
                name_visible: true,
                ..SummonOptions::default()
            },
        )
        .unwrap();
        mobs.summon_command(
            world,
            "EntityHorse",
            mob_spot(20.5, 90.0, 4.5),
            &SummonOptions {
                tamed: true,
                variant: 1,
                chested: true,
                ..SummonOptions::default()
            },
        )
        .unwrap();
        mobs.summon_command(
            world,
            "Villager",
            mob_spot(30.5, 90.0, 6.5),
            &SummonOptions {
                profession: Some(4),
                ..SummonOptions::default()
            },
        )
        .unwrap();
        mobs.summon_command(
            world,
            "Slime",
            mob_spot(40.5, 90.0, 8.5),
            &SummonOptions::default(),
        )
        .unwrap();
        mobs.summon_command(
            world,
            "WitherBoss",
            mob_spot(50.5, 110.0, 10.5),
            &SummonOptions::default(),
        )
        .unwrap();
        mobs.export_entity_rows().unwrap()
    }

    fn chunk_of_mob(row: &crate::mobs::MobExportRow) -> (i32, i32) {
        (
            (row.position.x.floor() as i32).div_euclid(16),
            (row.position.z.floor() as i32).div_euclid(16),
        )
    }

    /// Patch one projected field of an encoded entity (or delete it with
    /// `None`), leaving the envelope untouched — the projection-lie axis.
    fn reproject(
        entity_value: &fastnbt::Value,
        edits: &[(&str, Option<fastnbt::Value>)],
    ) -> fastnbt::Value {
        let fastnbt::Value::Compound(fields) = entity_value else {
            unreachable!()
        };
        let mut copy = fields.clone();
        for (key, replacement) in edits {
            match replacement {
                Some(value) => {
                    copy.insert((*key).to_string(), value.clone());
                }
                None => {
                    copy.remove(*key);
                }
            }
        }
        fastnbt::Value::Compound(copy)
    }

    /// Rewrite the envelope payload and keep the vanilla projection in
    /// agreement with the FORGED row, so the refusal must come from the
    /// store contract itself — the typed-lie axis of docs/68.
    fn repayload_mob(
        row: &crate::mobs::MobExportRow,
        patch: impl Fn(&mut serde_json::Value),
    ) -> fastnbt::Value {
        let mut json: serde_json::Value = serde_json::from_str(&row.envelope).unwrap();
        patch(&mut json);
        let health = json["m"]["health"]
            .as_i64()
            .unwrap_or(i64::from(row.health));
        let x = json["m"]["position"]["x"]
            .as_f64()
            .unwrap_or(row.position.x);
        let y = json["m"]["position"]["y"]
            .as_f64()
            .unwrap_or(row.position.y);
        let z = json["m"]["position"]["z"]
            .as_f64()
            .unwrap_or(row.position.z);
        fastnbt::Value::Compound(HashMap::from([
            (
                "id".to_string(),
                fastnbt::Value::String(row.class.to_string()),
            ),
            (
                "Pos".to_string(),
                fastnbt::Value::List(vec![
                    fastnbt::Value::Double(x),
                    fastnbt::Value::Double(y),
                    fastnbt::Value::Double(z),
                ]),
            ),
            (
                "Motion".to_string(),
                fastnbt::Value::List(vec![
                    fastnbt::Value::Double(0.0),
                    fastnbt::Value::Double(0.0),
                    fastnbt::Value::Double(0.0),
                ]),
            ),
            (
                "Rotation".to_string(),
                fastnbt::Value::List(vec![fastnbt::Value::Float(0.0), fastnbt::Value::Float(0.0)]),
            ),
            ("Health".to_string(), fastnbt::Value::Float(health as f32)),
            (
                ENVELOPE_KEY.to_string(),
                fastnbt::Value::String(serde_json::to_string(&json).unwrap()),
            ),
        ]))
    }

    #[test]
    fn mob_envelopes_roundtrip_exactly() {
        let (world, mut mobs, path) = mob_store();
        let rows = mob_samples(&world, &mut mobs);
        assert_eq!(rows.len(), 6);
        // The class labels are the Java 1.7.10 EntityList names, not the
        // protocol death names: docs/62 §2.2 machine-checked set.
        let classes: Vec<&str> = rows.iter().map(|row| row.class).collect();
        assert_eq!(
            classes,
            vec![
                "Cow",
                "Zombie",
                "EntityHorse",
                "Villager",
                "Slime",
                "WitherBoss"
            ]
        );
        let mut decoded = Vec::new();
        for row in &rows {
            let encoded = encode_mob(row).unwrap();
            decoded.push(crate::mobs::decode_snapshot_mob(chunk_of_mob(row), &encoded).unwrap());
        }
        let mut target = crate::mobs::Mobs::default();
        let first = decoded[0].id();
        assert_eq!(first, 500_000, "a fresh store summons at the BASE_ID floor");
        assert_eq!(target.adopt_imported(&decoded).unwrap(), 6);
        let rows2 = target.export_entity_rows().unwrap();
        assert_eq!(rows2.len(), 6);
        for (before, after) in rows.iter().zip(rows2.iter()) {
            assert_eq!(
                before.envelope, after.envelope,
                "the adopted row must re-serialize byte-identically (custom name, \
                 horse pack, profession, boss health included)"
            );
        }
        // next_id advanced past the highest imported id: a live spawn on the
        // adopted store gets a fresh id, never an imported row's.
        let second_path = std::env::temp_dir().join(format!(
            "ir1710-snapshot-mobs-adopt-{}-{:?}.mobs.json",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_file(&second_path);
        let mut target = crate::mobs::Mobs::load_or_new(&world, true, 2, &second_path).unwrap();
        target.adopt_imported(&decoded).unwrap();
        target
            .summon_command(
                &world,
                "Ocelot",
                mob_spot(60.5, 90.0, 12.5),
                &crate::mobs::SummonOptions::default(),
            )
            .unwrap();
        let fresh = target.export_entity_rows().unwrap().pop().unwrap();
        let fresh_id: serde_json::Value = serde_json::from_str(&fresh.envelope).unwrap();
        assert_eq!(
            fresh_id["m"]["id"].as_i64().unwrap(),
            500_006,
            "the live spawn must land above the imported block of ids"
        );
        std::fs::remove_file(&path).unwrap();
        std::fs::remove_file(&second_path).unwrap();
    }

    #[test]
    fn vanilla_mobs_without_the_envelope_are_refused() {
        // A real 1.7.10 Zombie compound (EntityList id, living-entity keys,
        // no IRW1) is exactly what a foreign world carries.
        for class in ["Zombie", "Villager", "EntityHorse"] {
            let vanilla = fastnbt::Value::Compound(HashMap::from([
                ("id".to_string(), fastnbt::Value::String(class.to_string())),
                (
                    "Pos".to_string(),
                    fastnbt::Value::List(vec![
                        fastnbt::Value::Double(3.5),
                        fastnbt::Value::Double(90.0),
                        fastnbt::Value::Double(1.5),
                    ]),
                ),
                (
                    "Motion".to_string(),
                    fastnbt::Value::List(vec![
                        fastnbt::Value::Double(0.0),
                        fastnbt::Value::Double(0.0),
                        fastnbt::Value::Double(0.0),
                    ]),
                ),
                (
                    "Rotation".to_string(),
                    fastnbt::Value::List(vec![
                        fastnbt::Value::Float(0.0),
                        fastnbt::Value::Float(0.0),
                    ]),
                ),
                ("Health".to_string(), fastnbt::Value::Float(20.0)),
            ]));
            let err = decode_entity((0, 0), &vanilla).unwrap_err();
            assert!(err.to_string().contains("IRW1"), "{err}");
            let err = crate::mobs::decode_snapshot_mob((0, 0), &vanilla).unwrap_err();
            assert!(err.to_string().contains("IRW1"), "{err}");
        }
    }

    #[test]
    fn forged_mob_projections_fail_closed() {
        let (world, mut mobs, path) = mob_store();
        let rows = mob_samples(&world, &mut mobs);
        let cow = &rows[0];
        let valid = encode_mob(cow).unwrap();
        // Class label swapped: a Skeleton projection cannot carry a Cow row.
        let swapped = reproject(
            &valid,
            &[("id", Some(fastnbt::Value::String("Skeleton".to_string())))],
        );
        let err = crate::mobs::decode_snapshot_mob(chunk_of_mob(cow), &swapped).unwrap_err();
        assert!(err.to_string().contains("class disagrees"), "{err}");
        // Pos drifted 64 blocks away from the stored position.
        let drifted = reproject(
            &valid,
            &[(
                "Pos",
                Some(fastnbt::Value::List(vec![
                    fastnbt::Value::Double(cow.position.x + 64.0),
                    fastnbt::Value::Double(cow.position.y),
                    fastnbt::Value::Double(cow.position.z),
                ])),
            )],
        );
        assert!(crate::mobs::decode_snapshot_mob(chunk_of_mob(cow), &drifted).is_err());
        // Motion typed as Int instead of Double, and Motion erased entirely.
        let typed = reproject(
            &valid,
            &[(
                "Motion",
                Some(fastnbt::Value::List(vec![
                    fastnbt::Value::Int(0),
                    fastnbt::Value::Int(0),
                    fastnbt::Value::Int(0),
                ])),
            )],
        );
        let err = crate::mobs::decode_snapshot_mob(chunk_of_mob(cow), &typed).unwrap_err();
        assert!(err.to_string().contains("doubles"), "{err}");
        let erased = reproject(&valid, &[("Motion", None)]);
        assert!(crate::mobs::decode_snapshot_mob(chunk_of_mob(cow), &erased).is_err());
        // Rotation yaw 180 against the stored zero heading.
        let spun = reproject(
            &valid,
            &[(
                "Rotation",
                Some(fastnbt::Value::List(vec![
                    fastnbt::Value::Float(180.0),
                    fastnbt::Value::Float(0.0),
                ])),
            )],
        );
        let err = crate::mobs::decode_snapshot_mob(chunk_of_mob(cow), &spun).unwrap_err();
        assert!(err.to_string().contains("Rotation disagrees"), "{err}");
        // Health tampered to 1.0, and Health typed as Short: the projection
        // must show the stored health, nothing else.
        let wounded = reproject(&valid, &[("Health", Some(fastnbt::Value::Float(1.0)))]);
        let err = crate::mobs::decode_snapshot_mob(chunk_of_mob(cow), &wounded).unwrap_err();
        assert!(err.to_string().contains("Health disagrees"), "{err}");
        let typed = reproject(&valid, &[("Health", Some(fastnbt::Value::Short(10)))]);
        assert!(crate::mobs::decode_snapshot_mob(chunk_of_mob(cow), &typed).is_err());
        // Decoding under the wrong chunk column refuses even a self-consistent
        // compound.
        assert!(crate::mobs::decode_snapshot_mob((5, 5), &valid).is_err());
        // Oversized envelope payload (bound is checked before parsing).
        let bloated = reproject(
            &valid,
            &[(ENVELOPE_KEY, Some(fastnbt::Value::String("x".repeat(5000))))],
        );
        let err = crate::mobs::decode_snapshot_mob(chunk_of_mob(cow), &bloated).unwrap_err();
        assert!(err.to_string().contains("oversized"), "{err}");
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn forged_mob_envelope_payloads_fail_closed() {
        let (world, mut mobs, path) = mob_store();
        let rows = mob_samples(&world, &mut mobs);
        let cow = &rows[0];
        let zombie = &rows[1];
        let slime = &rows[4];
        // Id outside the shared Protocol 5 mob space (below BASE_ID, and the
        // 1_000_000 ceiling the store's next_id headroom requires).
        for id in [499_999_i64, 1_000_000_i64] {
            let forged = repayload_mob(cow, |json| {
                json["m"]["id"] = serde_json::Value::from(id);
            });
            let err = crate::mobs::decode_snapshot_mob(chunk_of_mob(cow), &forged).unwrap_err();
            assert!(err.to_string().contains("mob id space"), "{err}");
        }
        // Dead and over-ceiling health pass the Health cross-check (the
        // projection was rebuilt from the forged row) but break the contract.
        for health in [0_i64, 301_i64] {
            let forged = repayload_mob(cow, |json| {
                json["m"]["health"] = serde_json::Value::from(health);
            });
            let err = crate::mobs::decode_snapshot_mob(chunk_of_mob(cow), &forged).unwrap_err();
            assert!(err.to_string().contains("identity invalid"), "{err}");
        }
        // A saddle smuggled onto a cow (only pig and horse are saddlable here).
        let forged = repayload_mob(cow, |json| {
            json["m"]["saddled"] = serde_json::Value::from(true);
        });
        assert!(crate::mobs::decode_snapshot_mob(chunk_of_mob(cow), &forged).is_err());
        // Tame progress outside vanilla's 0..=20 window.
        let forged = repayload_mob(cow, |json| {
            json["m"]["tame_progress"] = serde_json::Value::from(21u8);
        });
        assert!(crate::mobs::decode_snapshot_mob(chunk_of_mob(cow), &forged).is_err());
        // A splitting cube with size 3 (only 1, 2 and 4 exist).
        let forged = repayload_mob(slime, |json| {
            json["m"]["size"] = serde_json::Value::from(3u8);
        });
        assert!(crate::mobs::decode_snapshot_mob(chunk_of_mob(slime), &forged).is_err());
        // A fence anchor on a hostile mob.
        let forged = repayload_mob(zombie, |json| {
            json["m"]["fence_anchor"] = serde_json::json!([1, 60, 1]);
        });
        assert!(crate::mobs::decode_snapshot_mob(chunk_of_mob(zombie), &forged).is_err());
        // Kind crossover: a Skeleton payload behind the Cow class label — the
        // projection agrees with nothing a hostile Skeleton would show.
        let forged = repayload_mob(cow, |json| {
            json["m"]["kind"] = serde_json::Value::from("Skeleton");
        });
        let err = crate::mobs::decode_snapshot_mob(chunk_of_mob(cow), &forged).unwrap_err();
        assert!(err.to_string().contains("class disagrees"), "{err}");
        // Envelope version and kind forgeries.
        let future = reforge(&encode_mob(cow).unwrap(), |json| {
            json["v"] = serde_json::Value::from(2u8);
        });
        let err = crate::mobs::decode_snapshot_mob(chunk_of_mob(cow), &future).unwrap_err();
        assert!(
            err.to_string().contains("unknown snapshot entity envelope"),
            "{err}"
        );
        let crossed = reforge(&encode_mob(cow).unwrap(), |json| {
            json["k"] = serde_json::Value::from("dog");
        });
        let err = decode_entity(chunk_of_mob(cow), &crossed).unwrap_err();
        assert!(
            err.to_string()
                .contains("unknown snapshot entity envelope kind"),
            "{err}"
        );
        // An unknown payload key never rides along (deny_unknown_fields).
        let smuggled = reforge(&encode_mob(cow).unwrap(), |json| {
            json["x"] = serde_json::Value::from(1u8);
        });
        assert!(crate::mobs::decode_snapshot_mob(chunk_of_mob(cow), &smuggled).is_err());
        std::fs::remove_file(&path).unwrap();
    }

    /// docs/71: the shared dispatcher routes the two C4x-4 envelope kinds to
    /// their decoders, and vanilla-shaped Arrow / XPOrb compounds — the real
    /// jar field sets, the orb carrying the Short `Value`/`Age`/`Health` the
    /// decompiled `EntityXPOrb` writes — stay fail-closed without an envelope.
    #[test]
    fn c4x4_kinds_dispatch_and_foreign_projectiles_refuse() {
        let row = crate::mobs::test_arrow_export_row(500_200, 3.5, 90.0, 4.5, [0.4, -0.1, 0.2]);
        assert_eq!(row.class, "Arrow");
        let encoded = encode_arrow(&row).unwrap();
        assert!(matches!(
            decode_entity((0, 0), &encoded).unwrap(),
            SnapshotEntity::Arrow(_)
        ));
        let mut crossed_row =
            crate::mobs::test_arrow_export_row(500_201, 4.5, 90.0, 4.5, [0.7, 0.0, 0.0]);
        crossed_row.class = "Fireball";
        // A `Fireball` label cannot smuggle an Arrow-payload row (kind
        // crossover refuses; the honest per-kind labels and their
        // round-trips are pinned inside mobs.rs, where the enum lives).
        let crossed = encode_arrow(&crossed_row).unwrap();
        let err = crate::mobs::decode_snapshot_arrow((0, 0), &crossed).unwrap_err();
        assert!(err.to_string().contains("class disagrees"), "{err}");

        let row = crate::mobs::test_orb_export_row(500_300, 3.5, 90.0, 4.5, 120, 40);
        let encoded = encode_orb(&row).unwrap();
        assert!(matches!(
            decode_entity((0, 0), &encoded).unwrap(),
            SnapshotEntity::Orb(_)
        ));
        // The projection really writes the jar's Short `Value` (a Long- or
        // Int-typed amount is not what 1.7.10 writes, and decode refuses it
        // — see the mobs-side matrix; here just pin the encoder's type).
        let fastnbt::Value::Compound(fields) = &encoded else {
            panic!("encoder must produce a compound")
        };
        assert!(matches!(
            fields.get("Value"),
            Some(fastnbt::Value::Short(120))
        ));

        let vanilla_arrow = fastnbt::Value::Compound(HashMap::from([
            (
                "id".to_string(),
                fastnbt::Value::String("Arrow".to_string()),
            ),
            (
                "Pos".to_string(),
                fastnbt::Value::List(vec![
                    fastnbt::Value::Double(3.5),
                    fastnbt::Value::Double(90.0),
                    fastnbt::Value::Double(1.5),
                ]),
            ),
            (
                "Motion".to_string(),
                fastnbt::Value::List(vec![
                    fastnbt::Value::Double(0.4),
                    fastnbt::Value::Double(-0.1),
                    fastnbt::Value::Double(0.2),
                ]),
            ),
            (
                "Rotation".to_string(),
                fastnbt::Value::List(vec![fastnbt::Value::Float(0.0), fastnbt::Value::Float(0.0)]),
            ),
            ("damage".to_string(), fastnbt::Value::Float(2.0)),
        ]));
        let err = decode_entity((0, 0), &vanilla_arrow).unwrap_err();
        assert!(err.to_string().contains("IRW1"), "{err}");
        let vanilla_orb = fastnbt::Value::Compound(HashMap::from([
            (
                "id".to_string(),
                fastnbt::Value::String("XPOrb".to_string()),
            ),
            (
                "Pos".to_string(),
                fastnbt::Value::List(vec![
                    fastnbt::Value::Double(3.5),
                    fastnbt::Value::Double(90.0),
                    fastnbt::Value::Double(1.5),
                ]),
            ),
            (
                "Motion".to_string(),
                fastnbt::Value::List(vec![
                    fastnbt::Value::Double(0.0),
                    fastnbt::Value::Double(0.0),
                    fastnbt::Value::Double(0.0),
                ]),
            ),
            (
                "Rotation".to_string(),
                fastnbt::Value::List(vec![fastnbt::Value::Float(0.0), fastnbt::Value::Float(0.0)]),
            ),
            ("Value".to_string(), fastnbt::Value::Short(5)),
            ("Age".to_string(), fastnbt::Value::Short(12)),
            ("Health".to_string(), fastnbt::Value::Short(1)),
        ]));
        let err = decode_entity((0, 0), &vanilla_orb).unwrap_err();
        assert!(err.to_string().contains("IRW1"), "{err}");
    }
}
