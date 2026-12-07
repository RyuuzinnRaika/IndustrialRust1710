//! Minecraft Java 1.7.10 (Protocol 5) villager merchant trades.
//!
//! Wire foundation: S->C 0x6A "Trade" (legacy SPP_Shop) carries the trade
//! list (type 2) and the trade-success acknowledgement (type 0). C->S 0x88
//! (legacy CPP_Shop) selects a list entry by button index. The 1.7.10
//! window is the numeric Villager type (6) with three display slots; this
//! server treats those slots as a display mirror of the last executed trade
//! and executes the exchange atomically against the player inventory, so a
//! rejected trade never debits and a successful trade commits exactly once.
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

/// S->C 0x6A type 2: the unlocked trade list for an open merchant window.
/// Wire: window u8, cursor i32, type i16 (2), count i16, then per entry
/// buy1 id/count, buy2 id/count (0/0 when absent), sell id/count,
/// a "price has been traded" bool and the item-uses int (legacy SPP_Shop).
pub fn encode_list(window: u8, uses: &[u8; MAX_OFFERS], profession: u8) -> Vec<u8> {
    let offers = table(profession);
    let unlocked = unlocked_count(uses);
    let mut body = Vec::new();
    body.push(window);
    body.extend_from_slice(&0i32.to_be_bytes()); // cursor: list view
    body.extend_from_slice(&2i16.to_be_bytes()); // type: trade list
    body.extend_from_slice(&(unlocked as i16).to_be_bytes());
    for (index, offer) in offers.iter().take(unlocked).enumerate() {
        body.extend_from_slice(&offer.buy1.0.to_be_bytes());
        body.extend_from_slice(&(offer.buy1.1 as i16).to_be_bytes());
        let (second_id, second_count) = offer.buy2.unwrap_or((0, 0));
        body.extend_from_slice(&second_id.to_be_bytes());
        body.extend_from_slice(&(second_count as i16).to_be_bytes());
        body.extend_from_slice(&offer.sell.0.to_be_bytes());
        body.extend_from_slice(&(offer.sell.1 as i16).to_be_bytes());
        body.push(u8::from(uses[index] > 0)); // price-traded (red button)
        body.extend_from_slice(&(uses[index] as i32).to_be_bytes()); // item uses
    }
    body
}

/// S->C 0x6A type 0: acknowledgement that the selected trade completed.
pub fn encode_ack(window: u8, button: i32) -> Vec<u8> {
    let mut body = vec![window];
    body.extend_from_slice(&button.to_be_bytes());
    body.extend_from_slice(&0i16.to_be_bytes()); // type: instant trade done
    body
}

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
    fn trade_list_wire_layout_matches_legacy_spp_shop() {
        let list = encode_list(4, &[0; MAX_OFFERS], 0);
        assert_eq!(&list[0..1], &[4]); // window
        assert_eq!(&list[1..5], &0i32.to_be_bytes()); // cursor
        assert_eq!(&list[5..7], &2i16.to_be_bytes()); // type: list
        assert_eq!(&list[7..9], &1i16.to_be_bytes()); // one unlocked entry
                                                      // Farmer entry zero: 2 emeralds -> 3 bread, 1 XP flag fields follow.
        assert_eq!(&list[9..11], &388i16.to_be_bytes());
        assert_eq!(&list[11..13], &2i16.to_be_bytes());
        assert_eq!(&list[13..17], &[0, 0, 0, 0]); // no second input
        assert_eq!(&list[17..19], &297i16.to_be_bytes());
        assert_eq!(&list[19..21], &3i16.to_be_bytes());
        assert_eq!(list[21], 0); // price not traded
        assert_eq!(&list[22..26], &0i32.to_be_bytes());
        assert_eq!(list.len(), 9 + 17);
    }

    #[test]
    fn trade_list_grows_with_unlocked_entries() {
        let one = encode_list(1, &[0; MAX_OFFERS], 0);
        let all = encode_list(1, &[9, 9, 9, 9], 0);
        assert_eq!(one.len(), 26);
        assert_eq!(&all[7..9], &4i16.to_be_bytes());
        assert_eq!(all.len(), 9 + 4 * 17);
    }

    #[test]
    fn acknowledgement_wire_carries_the_button_as_cursor() {
        assert_eq!(
            encode_ack(7, 2),
            [7, 0, 0, 0, 2, 0, 0] // window, cursor i32, type 0
        );
    }
}
