//! Track C4b: engine-owned entity envelopes inside this server's Anvil
//! snapshots (docs/63). Every exported entity compound is a valid vanilla
//! 1.7.10 `Entities` projection (class `id`, `Pos`, `Motion`, `Rotation` and
//! the class-specific fields) plus one `IRW1` String tag carrying the exact
//! engine state as JSON. External readers see an ordinary entity; this
//! server's importer trusts only the envelope payload, and every compound
//! without a valid envelope is refused  Evanilla-world import stays
//! fail-closed exactly as before (the snapshot identity gate already limits
//! import to this exporter's own levels).
//!
//! The envelope embeds the store's own serialization of the entity (for a
//! ground drop: the exact `GroundItem` JSON the `.drops.json` sidecar uses),
//! so the round trip cannot drift from the persisted format, and item-NBT
//! handles travel as their byte payload and re-intern on load, matching the
//! sidecar's own cross-process behavior.
use crate::ground_items::GroundItem;
use crate::world::WORLD_LIMIT;
use std::collections::HashMap;
use std::io;

/// Envelope tag. Vanilla has no key of this name; foreign writers cannot
/// collide with it by accident.
const ENVELOPE_KEY: &str = "IRW1";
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

/// Vanilla 1.7.10 dropped-item projection of one engine ground item, with
/// the exact engine state in the `IRW1` envelope.
pub(crate) fn encode_drop(item: &GroundItem) -> io::Result<fastnbt::Value> {
    let envelope = DropEnvelope {
        v: 1,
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
    let envelope: DropEnvelope =
        serde_json::from_str(payload).map_err(|_| invalid("invalid snapshot entity envelope"))?;
    if envelope.v != 1 || envelope.k != "drop" {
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
        let error = decode_drop((0, 0), &fastnbt::Value::Compound(vanilla)).unwrap_err();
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
}
