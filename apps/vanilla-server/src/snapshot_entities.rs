//! Track C4b/C4x: engine-owned entity envelopes inside this server's Anvil
//! snapshots (docs/63, docs/66). Every exported entity compound is a valid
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
use crate::world::WORLD_LIMIT;
use std::collections::HashMap;
use std::io;

/// Envelope tag. Vanilla has no key of this name; foreign writers cannot
/// collide with it by accident.
const ENVELOPE_KEY: &str = "IRW1";
/// The one envelope format this server understands. Any other `v` belongs
/// to a newer exporter and is refused whole.
const ENVELOPE_VERSION: u8 = 1;
/// One envelope is bounded before parsing, like every other untrusted
/// snapshot structure in this crate.
const MAX_ENVELOPE_BYTES: u64 = 4096;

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

/// Read the shared `IRW1` envelope: compound shape, String payload, size
/// bound before parsing, and the exact envelope version. The returned kind
/// routes the payload to the class decoder that understands it; an unknown
/// kind is never half-imported.
fn envelope_of(value: &fastnbt::Value) -> io::Result<(&HashMap<String, fastnbt::Value>, String)> {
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
fn envelope_text(fields: &HashMap<String, fastnbt::Value>) -> io::Result<&str> {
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

/// One engine entity restored from this exporter's `Entities` envelope.
#[derive(Debug)]
pub(crate) enum SnapshotEntity {
    Drop(GroundItem),
    Hanging(Hanging),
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
                SnapshotEntity::Drop(_) => panic!("envelope kind misrouted"),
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
}
