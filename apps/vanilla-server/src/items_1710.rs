//! Vanilla Minecraft Java 1.7.10 inventory item identity and numeric metadata.
//!
//! Block IDs and item IDs are different registries. Deliberately reject 1.8+
//! additions and arbitrary positive 12-bit IDs; this is a vanilla-only server.
//! This does not yet implement per-item NBT (display/enchant/attributes).
//! Unknown/modded items must not be silently rewritten as vanilla stacks.

/// The IDs registered for vanilla 1.7.10 block items, regular items, horse
/// items and music discs. ID 0 represents air and never forms a nonempty Stack.
pub fn exists(id: i16) -> bool {
    matches!(id, 1..=164 | 170..=175 | 256..=408 | 417..=422 | 2256..=2267)
}

/// Item count cap, not the default inventory slot size. All tools, armor,
/// buckets containing fluids, potion bottles and unique books are unstackable.
pub fn max_count(id: i16) -> u8 {
    match id {
        323 | 325 | 332 | 344 | 368 | 387 => 16,
        256..=259
        | 261
        | 267..=279
        | 282..=286
        | 290..=294
        | 298..=317
        | 326..=329
        | 333
        | 335
        | 342
        | 343
        | 346
        | 354
        | 355
        | 359
        | 373
        | 386
        | 398
        | 403
        | 407
        | 408
        | 417..=419
        | 422
        | 2256..=2267 => 1,
        _ => 64,
    }
}

/// The pre-1.8 enchanting table only accepts items with standard enchantment
/// rules, plus books. Repairable items such as shears and flint-and-steel
/// require an anvil or an enchanted book, not table enchanting.
pub fn enchantable_in_table(id: i16) -> bool {
    matches!(
        id,
        340 | 261 | 346 | 256..=258 | 267..=279 | 283..=286
            | 290..=294 | 298..=317
    )
}

/// Vanilla material-specific damage limits. A fully worn item may arrive from
/// creative or disk, but live wear logic is responsible for breaking it.
pub fn max_durability(id: i16) -> Option<i16> {
    match id {
        256..=258 | 267 | 292 => Some(250), // iron
        259 | 346 => Some(64),              // flint & steel, fishing rod
        261 => Some(384),                   // bow
        268..=271 | 290 => Some(59),        // wood
        272..=275 | 291 => Some(131),       // stone
        276..=279 | 293 => Some(1561),      // diamond
        283..=286 | 294 => Some(32),        // gold
        298 => Some(55),                    // leather helmet
        299 => Some(80),
        300 => Some(75),
        301 => Some(65),
        302 | 306 => Some(165), // chain/iron helmet
        303 | 307 => Some(240), // chain/iron chestplate
        304 | 308 => Some(225), // chain/iron leggings
        305 | 309 => Some(195), // chain/iron boots
        310 => Some(363),       // diamond armor
        311 => Some(528),
        312 => Some(495),
        313 => Some(429),
        314 => Some(77), // golden armor
        315 => Some(112),
        316 => Some(105),
        317 => Some(91),
        359 => Some(238), // shears
        398 => Some(25),  // carrot on a stick
        _ => None,
    }
}

/// Item metadata is *not* synonymous with durability. Special metadata values
/// such as splash potion bitflags and spawn-egg entity IDs must survive intact.
pub fn valid_damage(id: i16, damage: i16) -> bool {
    if damage < 0 {
        return false;
    }
    if id <= 175 {
        return damage <= 15; // block variant/direction bits
    }
    if let Some(max) = max_durability(id) {
        return damage <= max;
    }
    match id {
        263 | 322 | 350 => damage <= 1, // charcoal, golden apple, cooked fish
        349 => damage <= 3,             // raw fish variants
        351 => damage <= 15,            // dye / ink variants
        358 | 373 | 383 => true,        // filled map, potion bitflags, spawn eggs
        386 | 387 => true,              // private book-NBT reference in internal Stack.damage
        397 => damage <= 4,             // heads, including player head
        _ => damage == 0,
    }
}

/// Single source of truth for loading from disk, creative inventory claims and
/// inventory transfers. Checked before a Stack can be persisted or broadcast.
pub fn valid_stack(id: i16, count: u8, damage: i16) -> bool {
    exists(id) && (1..=max_count(id)).contains(&count) && valid_damage(id, damage)
}

/// The block a held stack turns into when the player right-clicks a block
/// face (C08), per the vanilla 1.7.10 placement classes. `None` means vanilla
/// places *nothing* for that stack: tools, food, materials, buckets, string,
/// entity riders (minecart 328 / boat 333), paintings 321, item frames 389,
/// spawn eggs, discs, and any id with no vanilla placement class. Callers
/// must refuse the placement and resync the target cell with the
/// authoritative block change — never place the raw item id.
///
/// The same-id branch mirrors vanilla's automatic `ItemBlock` registration:
/// every one of the 197 Java Edition 1.7.10 blocks carries an item form under
/// its own id (`/give` proves it for each of them), so a held block item
/// places itself. What this server's engine actually hosts is still gated by
/// `world::is_placeable` (plus the furnace 61 and command block 137 special
/// paths), so ids like fire 51 or burning furnace 62 resync instead of being
/// written — stricter than `/give`, unchanged from this server's history.
///
/// `face` follows the protocol 5 C08 convention: 0 = bottom, 1 = top,
/// 2 = -Z, 3 = +Z, 4 = -X, 5 = +X. Only the sign class reads it.
pub fn placement_block(item: i16, damage: i16, face: i8) -> Option<u16> {
    match item {
        // ItemSeeds / ItemSeedFood: crops need their farmland (support rules
        // live in World::can_support, which answers with the air resync).
        295 => Some(59),  // wheat seeds -> crops
        361 => Some(104), // pumpkin seeds
        362 => Some(105), // melon seeds
        391 => Some(141), // carrot
        392 => Some(142), // potato
        // ItemSign: top face -> standing sign, side face -> wall sign.
        323 => match face {
            1 => Some(63),
            2..=5 => Some(68),
            _ => None,
        },
        324 => Some(64), // ItemDoor wooden
        330 => Some(71), // ItemDoor iron
        326 => Some(8),  // water bucket -> flowing water (vanilla waterMoving)
        327 => Some(10), // lava bucket -> this server's flowing lava id; the
        // documented fluid-engine deviation in docs/57 is
        // kept (vanilla ItemBucket uses still lava 11).
        331 => Some(55),                 // ItemRedStone dust -> wire
        338 => Some(83),                 // ItemReed sugar cane
        351 if damage == 3 => Some(127), // ItemDye special value: cocoa beans
        354 => Some(92),                 // ItemCake
        355 => Some(26),                 // ItemBed
        356 => Some(93),                 // ItemRepeater
        372 => Some(115),                // Nether wart
        379 => Some(117),                // brewing stand item (the 1.4..1.12 item id)
        390 => Some(140),                // ItemFlowerPot
        397 => Some(144),                // ItemSkull; SkullType rides the damage value
        401 => Some(131),                // tripwire hook item; this server's own craft and
        // break paths carry id 131, which places through
        // the identity branch below.
        404 => Some(149), // ItemComparator
        // Automatic ItemBlock: a block item places its own block.
        1..=197 => Some(item as u16),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enchanting_table_accepts_only_vanilla_enchantable_items() {
        for id in [340, 261, 346, 256, 276, 314, 317] {
            assert!(enchantable_in_table(id), "expected table-compatible: {id}");
        }
        for id in [0, 264, 259, 359, 403, 373, 1] {
            assert!(
                !enchantable_in_table(id),
                "unexpected table-compatible: {id}"
            );
        }
    }
    #[test]
    fn vanilla_id_bounds_reject_unregistered_and_modern_items() {
        for id in [1, 5, 164, 170, 175, 256, 373, 408, 417, 422, 2256, 2267] {
            assert!(exists(id), "missing vanilla id {id}");
        }
        for id in [
            -1, 0, 165, 166, 167, 168, 169, 176, 255, 409, 416, 423, 2255, 2268, 4095,
        ] {
            assert!(!exists(id), "non-1.7.10 item accepted: {id}");
        }
    }

    #[test]
    fn placement_table_maps_every_vanilla_item_class_whose_block_differs() {
        // One entry per vanilla placement class whose item id differs from
        // the block it writes (docs/58 ledger; the wire matrix ADD-102 pins
        // the same values over C08).
        for (item, damage, face, block) in [
            (295, 0, 1, 59u16),
            (361, 0, 1, 104),
            (362, 0, 1, 105),
            (391, 0, 1, 141),
            (392, 0, 1, 142),
            (323, 0, 1, 63), // sign on the top face -> standing sign
            (323, 0, 2, 68), // sign on any side face -> wall sign
            (323, 0, 5, 68),
            (324, 0, 1, 64),
            (330, 0, 1, 71),
            (326, 0, 1, 8),
            (327, 0, 1, 10), // documented fluid-engine deviation (docs/57)
            (331, 0, 1, 55),
            (338, 0, 1, 83),
            (351, 3, 3, 127), // cocoa beans on a log side
            (354, 0, 1, 92),
            (355, 0, 1, 26),
            (356, 0, 1, 93),
            (372, 0, 1, 115),
            (379, 0, 1, 117), // brewing stand item, the 1.4..1.12 id
            (390, 0, 1, 140),
            (397, 2, 1, 144), // skull damage = SkullType, placement-neutral
            (401, 0, 3, 131), // tripwire hook onto a wall face
            (404, 0, 1, 149),
        ] {
            assert_eq!(
                placement_block(item, damage, face),
                Some(block),
                "item {item}:{damage} on face {face} must place {block}"
            );
        }
    }

    #[test]
    fn every_1710_block_item_places_its_own_block_id() {
        // Vanilla registers an ItemBlock for every block; the server's
        // engine gate (world::is_placeable) still refuses the subset it does
        // not host, so the table itself answers for all 197 block ids.
        for id in 1..=197i16 {
            assert_eq!(placement_block(id, 0, 1), Some(id as u16), "id {id}");
        }
    }

    #[test]
    fn non_block_items_are_strictly_refused_placements() {
        // The former raw `stack.id as u16` fallback is gone: tools, food,
        // materials, entity riders, thrown items and discs must map to None
        // so the C08 path resyncs the cell instead of writing the item id.
        for item in [
            0, -1, 256, 261, 264, 265, 276, 280, 287, 288, 289, 296, 297, 300, 320, 321, 322, 325,
            328, 329, 332, 333, 334, 335, 336, 337, 339, 340, 344, 345, 346, 347, 348, 349, 350,
            352, 353, 357, 358, 359, 360, 363, 364, 365, 366, 367, 368, 369, 370, 371, 373, 374,
            375, 376, 377, 378, 380, 381, 382, 383, 384, 385, 386, 387, 388, 389, 393, 394, 395,
            396, 398, 399, 400, 402, 403, 405, 406, 407, 408, 417, 418, 419, 420, 421, 422, 2256,
            2267, 4095,
        ] {
            assert_eq!(
                placement_block(item, 0, 1),
                None,
                "item {item} has no 1.7.10 placement class"
            );
        }
    }

    #[test]
    fn sign_bottom_face_and_plain_dye_never_place() {
        // ItemSign on the bottom face places nothing in vanilla, and only
        // cocoa's dye value 3 has a placement class.
        assert_eq!(placement_block(323, 0, 0), None);
        assert_eq!(placement_block(323, 0, -1), None);
        for dye in 0..=15i16 {
            let expected = if dye == 3 { Some(127u16) } else { None };
            assert_eq!(
                placement_block(351, dye, 3),
                expected,
                "dye {dye} must place only as cocoa at value 3"
            );
        }
    }

    #[test]
    fn stack_limits_prevent_merging_unstackable_items() {
        for id in [
            259, 261, 282, 310, 326, 328, 343, 355, 359, 373, 398, 403, 419, 422, 2256,
        ] {
            assert_eq!(max_count(id), 1, "must not stack: {id}");
            assert!(!valid_stack(id, 2, 0));
        }
        for id in [323, 325, 332, 344, 368] {
            assert_eq!(max_count(id), 16);
            assert!(valid_stack(id, 16, 0));
            assert!(!valid_stack(id, 17, 0));
        }
        // Audit #1321 cross-check against minecraft-data 1.7 items.json:
        // ender_eye (381) is a 64-stack (the old table capped it at 16),
        // written_book (387) stacks to 16 (the old table capped it at 1),
        // and filled_map (358) is a plain 64-stack (the old table capped
        // it at 1). Command-block minecart (422) and every other cart stay 1.
        assert_eq!(max_count(381), 64, "ender_eye must stack to 64");
        assert!(valid_stack(381, 64, 0));
        assert!(!valid_stack(381, 65, 0));
        assert_eq!(max_count(368), 16, "ender_pearl stays 16");
        assert_eq!(max_count(387), 16, "written_book stacks to 16");
        assert!(!valid_stack(387, 17, 0));
        assert_eq!(max_count(358), 64, "filled_map is not unstackable");
        assert_eq!(max_count(422), 1);
        assert_eq!(max_count(264), 64);
        assert!(!valid_stack(264, 0, 0));
        assert!(!valid_stack(264, 65, 0));
    }

    #[test]
    fn distinguish_variant_damage_and_durability() {
        for (id, damage) in [
            (35, 15),
            (263, 1),
            (349, 3),
            (351, 15),
            (373, 0x4000 | 8194),
            (383, 120),
            (397, 3),
            (310, 363),
            (276, 1561),
            (358, 2048),
        ] {
            assert!(valid_stack(id, 1, damage), "{id}:{damage}");
        }
        for (id, damage) in [
            (35, 16),
            (264, 1),
            (350, 2),
            (349, 4),
            (351, 16),
            (397, 5),
            (310, 364),
            (276, 1562),
            (373, -1),
        ] {
            assert!(!valid_stack(id, 1, damage), "{id}:{damage}");
        }
    }
}
