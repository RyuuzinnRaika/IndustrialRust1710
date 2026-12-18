//! Minecraft Java 1.7.10 (Protocol 5) villager merchant trades.
//!
//! Wire contract: S->C 0x3F custom payload "MC|TrList" carries the trade
//! list, and C->S 0x17 custom payload "MC|TrSel" selects a list entry by
//! index, exactly like vanilla 1.7.10 (the legacy CPP 0x6A/0x88 channels
//! this server previously used are removed). The window is the numeric
//! Villager type (6) with three slots: selection shows the buy stacks as
//! ghosts in slots 0/1 and the sell item in slot 2, and taking slot 2
//! through Click Window executes the exchange atomically against the
//! player inventory, so a rejected trade never debits and a successful
//! trade commits exactly once (the ghosts are display templates, never
//! real items, mirroring vanilla ContainerMerchant).
//!
//! Amounts are a fixed deterministic representative subset of the 1.7.10
//! per-profession trade pools (no per-open RNG, no price drift). Exact
//! vanilla randomised ranges and real-client acceptance are NOT_RUN and
//! tracked by #573; profession/uses/xp persistence closes #1131 and the
//! merchant-death race guard addresses #1091.
/// Offers per profession. Also the width of the persisted uses array.
pub const MAX_OFFERS: usize = 4;
/// Uses of an offer required before the next list entry unlocks.
/// Vanilla 1.7.10 unlocks at `uses >= maxUses / 2` with maxUses = 4.
pub const UNLOCK_AFTER: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TradeOffer {
    /// (item ID, count) taken from the player.
    pub buy1: (i16, u8),
    /// Optional second input, e.g. a second ingredient.
    pub buy2: Option<(i16, u8)>,
    /// (item ID, count) handed to the player.
    pub sell: (i16, u8),
    /// XP granted to both the player and the villager per completed trade.
    pub xp: u8,
}

// 1.7.10 numeric professions: 0 farmer, 1 librarian, 2 priest,
// 3 blacksmith, 4 butcher. Emerald (388) is the currency in every entry.
const FARMER: [TradeOffer; MAX_OFFERS] = [
    TradeOffer {
        buy1: (388, 2),
        buy2: None,
        sell: (297, 3), // bread
        xp: 1,
    },
    TradeOffer {
        buy1: (295, 20), // wheat
        buy2: None,
        sell: (388, 1),
        xp: 1,
    },
    TradeOffer {
        buy1: (391, 12), // carrot
        buy2: None,
        sell: (388, 1),
        xp: 1,
    },
    TradeOffer {
        buy1: (388, 3),
        buy2: None,
        sell: (320, 6), // cooked porkchop
        xp: 1,
    },
];
const LIBRARIAN: [TradeOffer; MAX_OFFERS] = [
    TradeOffer {
        buy1: (388, 2),
        buy2: None,
        sell: (340, 1), // book
        xp: 1,
    },
    TradeOffer {
        buy1: (339, 24), // paper
        buy2: None,
        sell: (388, 1),
        xp: 1,
    },
    TradeOffer {
        buy1: (388, 7),
        buy2: None,
        sell: (47, 1), // bookshelf
        xp: 2,
    },
    TradeOffer {
        buy1: (388, 9),
        buy2: None,
        sell: (345, 1), // compass
        xp: 2,
    },
];
const PRIEST: [TradeOffer; MAX_OFFERS] = [
    TradeOffer {
        buy1: (388, 1),
        buy2: None,
        sell: (384, 2), // experience bottle
        xp: 1,
    },
    TradeOffer {
        buy1: (372, 5), // nether wart
        buy2: None,
        sell: (388, 1),
        xp: 1,
    },
    TradeOffer {
        buy1: (348, 23), // glowstone dust
        buy2: None,
        sell: (388, 1),
        xp: 2,
    },
    TradeOffer {
        buy1: (388, 4),
        buy2: None,
        sell: (348, 1),
        xp: 1,
    },
];
const BLACKSMITH: [TradeOffer; MAX_OFFERS] = [
    TradeOffer {
        buy1: (388, 2),
        buy2: None,
        sell: (263, 6), // coal
        xp: 1,
    },
    TradeOffer {
        buy1: (265, 9), // iron ingot
        buy2: None,
        sell: (388, 1),
        xp: 1,
    },
    TradeOffer {
        buy1: (388, 8),
        buy2: None,
        sell: (305, 1), // iron boots
        xp: 2,
    },
    TradeOffer {
        buy1: (264, 1), // diamond
        buy2: None,
        sell: (388, 1),
        xp: 5,
    },
];
const BUTCHER: [TradeOffer; MAX_OFFERS] = [
    TradeOffer {
        buy1: (388, 3),
        buy2: None,
        sell: (320, 7), // cooked porkchop
        xp: 1,
    },
    TradeOffer {
        buy1: (319, 20), // raw porkchop
        buy2: None,
        sell: (388, 1),
        xp: 1,
    },
    TradeOffer {
        buy1: (363, 12), // raw beef
        buy2: None,
        sell: (388, 1),
        xp: 1,
    },
    TradeOffer {
        buy1: (388, 2),
        buy2: None,
        sell: (322, 4), // cooked beef
        xp: 1,
    },
];

/// The fixed trade table for a numeric 1.7.10 profession (0..=4).
/// Unknown professions fall back to the farmer pool.
pub fn table(profession: u8) -> &'static [TradeOffer; MAX_OFFERS] {
    match profession {
        0 => &FARMER,
        1 => &LIBRARIAN,
        2 => &PRIEST,
        3 => &BLACKSMITH,
        4 => &BUTCHER,
        _ => &FARMER,
    }
}

/// Sequentially unlocked prefix length: entry i is visible once every
/// earlier entry has been used at least `UNLOCK_AFTER` times.
pub fn unlocked_count(uses: &[u8; MAX_OFFERS]) -> usize {
    let mut unlocked = 1;
    while unlocked < MAX_OFFERS && uses[unlocked - 1] >= UNLOCK_AFTER {
        unlocked += 1;
    }
    unlocked
}

/// Villager level 1..=5 from accumulated trading XP. 1.7.10 EntityVillager
/// levels up every 10 XP with a hard cap of 5. Never synced over the wire;
/// kept so restock-style mechanics (#573 follow-up) can derive the level.
#[allow(dead_code)]
pub fn villager_level(xp: u32) -> u8 {
    (1 + xp / 10).clamp(1, 5) as u8
}

/// One legacy ItemStack as written by vanilla 1.7.10 `ItemStack.writeToNBT`
/// on the wire: Short id, Byte count, Short damage, Short NBT length (-1
/// for the tag-free trade items). An absent stack is just Short -1.
fn write_stack(body: &mut Vec<u8>, item: Option<(i16, u8)>) {
    let Some((id, count)) = item else {
        body.extend_from_slice(&(-1i16).to_be_bytes());
        return;
    };
    body.extend_from_slice(&id.to_be_bytes());
    body.push(count);
    body.extend_from_slice(&0i16.to_be_bytes()); // damage
    body.extend_from_slice(&(-1i16).to_be_bytes()); // no NBT
}

/// S->C 0x3F custom payload `MC|TrList`, the vanilla 1.7.10 merchant list.
/// Body: String "MC|TrList" (the server's UTF-16BE string convention, as
/// every other wire string here), Short payload length, Int window id, then
/// per unlocked entry buy1, buy2 (Short -1 when absent), sell, a Byte the
/// client shows as "villager wants more" and the Int use counter; a final
/// Short -1 terminates the list. Replaces the legacy CPP 0x6A type 2 list.
pub fn encode_tr_list(window: u8, uses: &[u8; MAX_OFFERS], profession: u8) -> Vec<u8> {
    let offers = table(profession);
    let unlocked = unlocked_count(uses);
    let mut payload = Vec::new();
    payload.extend_from_slice(&i32::from(window).to_be_bytes());
    for (index, offer) in offers.iter().take(unlocked).enumerate() {
        write_stack(&mut payload, Some(offer.buy1));
        write_stack(&mut payload, offer.buy2);
        write_stack(&mut payload, Some(offer.sell));
        payload.push(0); // villager is not asking for a restock
        payload.extend_from_slice(&(uses[index] as i32).to_be_bytes());
    }
    payload.extend_from_slice(&(-1i16).to_be_bytes());
    let channel: Vec<u8> = TR_LIST_CHANNEL
        .encode_utf16()
        .flat_map(u16::to_be_bytes)
        .collect();
    let mut body = Vec::new();
    body.extend_from_slice(&(channel.len() as u16).to_be_bytes());
    body.extend_from_slice(&channel);
    body.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    body.extend_from_slice(&payload);
    body
}

/// The custom payload channel name the vanilla merchant GUI listens on.
pub const TR_LIST_CHANNEL: &str = "MC|TrList";
/// The client->server selection channel sent when a trade row is clicked.
pub const TR_SEL_CHANNEL: &str = "MC|TrSel";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_profession_table_is_golden_and_valid() {
        for profession in 0..=4u8 {
            let offers = table(profession);
            assert_eq!(offers.len(), MAX_OFFERS);
            for offer in offers {
                // Every entry is a real emerald-economy exchange.
                assert!(offer.buy1.1 >= 1 && offer.sell.1 >= 1);
                assert!(offer.buy1.0 != offer.sell.0);
                assert!(offer.xp >= 1 && offer.xp <= 5);
            }
        }
        // Unknown profession indices clamp instead of panicking.
        assert_eq!(table(200), table(0));
    }

    #[test]
    fn unlocks_progress_sequentially_at_two_uses() {
        let mut uses = [0u8; MAX_OFFERS];
        assert_eq!(unlocked_count(&uses), 1);
        uses[0] = UNLOCK_AFTER - 1;
        assert_eq!(unlocked_count(&uses), 1);
        uses[0] = UNLOCK_AFTER;
        assert_eq!(unlocked_count(&uses), 2);
        uses[2] = 9; // a gap must not skip ahead
        assert_eq!(unlocked_count(&uses), 2);
        // Filling the gap then chains through the already-satisfied entry.
        uses[1] = UNLOCK_AFTER;
        assert_eq!(unlocked_count(&uses), 4);
    }

    #[test]
    fn villager_levels_follow_1710_thresholds() {
        assert_eq!(villager_level(0), 1);
        assert_eq!(villager_level(9), 1);
        assert_eq!(villager_level(10), 2);
        assert_eq!(villager_level(25), 3);
        assert_eq!(villager_level(40), 5);
        assert_eq!(villager_level(100_000), 5);
    }

    #[test]
    fn trade_list_wire_layout_matches_vanilla_mc_tr_list() {
        let list = encode_tr_list(4, &[0; MAX_OFFERS], 0);
        // Channel "MC|TrList" in the server's UTF-16BE string convention.
        assert_eq!(&list[0..2], &18u16.to_be_bytes());
        let utf16: Vec<u8> = "MC|TrList"
            .encode_utf16()
            .flat_map(u16::to_be_bytes)
            .collect();
        assert_eq!(&list[2..20], utf16.as_slice());
        // One unlocked entry: 4-byte window + 21-byte entry + Short -1.
        assert_eq!(&list[20..22], &27u16.to_be_bytes());
        assert_eq!(&list[22..26], &4i32.to_be_bytes()); // window id
                                                        // Farmer entry zero: 2 emeralds -> 3 bread.
        assert_eq!(&list[26..28], &388i16.to_be_bytes());
        assert_eq!(list[28], 2); // buy1 count is a byte
        assert_eq!(&list[29..33], &[0, 0, 0xFF, 0xFF]); // damage 0, no NBT
        assert_eq!(&list[33..35], &(-1i16).to_be_bytes()); // no second input
        assert_eq!(&list[35..37], &297i16.to_be_bytes());
        assert_eq!(list[37], 3);
        assert_eq!(&list[38..42], &[0, 0, 0xFF, 0xFF]);
        assert_eq!(list[42], 0); // villager is not asking for more
        assert_eq!(&list[43..47], &0i32.to_be_bytes()); // uses
        assert_eq!(&list[47..49], &(-1i16).to_be_bytes()); // list terminator
        assert_eq!(list.len(), 49);
    }

    #[test]
    fn trade_list_grows_with_unlocked_entries() {
        let one = encode_tr_list(1, &[0; MAX_OFFERS], 0);
        let all = encode_tr_list(1, &[9, 9, 9, 9], 0);
        assert_eq!(one.len(), 20 + 2 + 4 + 21 + 2);
        // Four entries: window + 4 * 21 + terminator.
        assert_eq!(&all[20..22], &90u16.to_be_bytes());
        assert_eq!(all.len(), 20 + 2 + 4 + 4 * 21 + 2);
        // The used first entry carries its persisted use count: same
        // 21-byte entry, uses Int at offset +17.
        assert_eq!(&all[22 + 4 + 17..22 + 4 + 21], &9i32.to_be_bytes());
    }
}
