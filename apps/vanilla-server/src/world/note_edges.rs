//! Bounded runtime-only sampling of powered note blocks after a world tick.
use super::{Position, World};
use std::ops::Bound::{Excluded, Unbounded};

impl World {
    /// Return audible rising edges with their current supporting block IDs.
    /// Initial samples (load or placement) establish a baseline, not an event.
    /// A covered note still advances the latch, so uncovering a held signal
    /// doesn't play. Power state and scan progress are never saved to IRW.
    pub fn audible_note_edges(&mut self, budget: usize) -> Vec<((i32, i32, i32), u16)> {
        let count = budget.min(self.note_power.len());
        if count == 0 {
            return Vec::new();
        }
        // A cursor avoids a full scan/offset skip and gives every indexed
        // note a turn, even when its predecessor has been removed.
        let positions: Vec<Position> = if let Some(last) = self.note_scan_cursor {
            self.note_power
                .range((Excluded(last), Unbounded))
                .map(|(&position, _)| position)
                .chain(self.note_power.keys().copied())
                .take(count)
                .collect()
        } else {
            self.note_power.keys().copied().take(count).collect()
        };
        self.note_scan_cursor = positions.last().copied();
        let mut sounds = Vec::new();
        for position @ (x, y, z) in positions {
            let y = i32::from(y);
            let powered = self.powered_near(x, y, z);
            let prior = self.note_power.get_mut(&position).unwrap();
            let rose = prior.replace(powered) == Some(false) && powered;
            if rose && self.get(x, y + 1, z) == 0 {
                sounds.push(((x, y, z), self.get(x, y - 1, z) >> 4));
            }
        }
        sounds
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn note_edges_are_covered_rearm_and_forget_removed_blocks() {
        let mut world = World::new();
        world.import_block(0, 80, 0, 25 << 4).unwrap();
        world.import_block(0, 79, 0, 5 << 4).unwrap();
        // A covered rising edge sets the latch without making a note.
        assert!(world.audible_note_edges(1).is_empty());
        world.import_block(0, 81, 0, 1 << 4).unwrap();
        world.import_block(1, 80, 0, 152 << 4).unwrap();
        assert!(world.audible_note_edges(1).is_empty());
        world.import_block(0, 81, 0, 0).unwrap();
        assert!(world.audible_note_edges(1).is_empty());
        world.import_block(1, 80, 0, 0).unwrap();
        assert!(world.audible_note_edges(1).is_empty());
        world.import_block(1, 80, 0, 152 << 4).unwrap();
        assert_eq!(world.audible_note_edges(1), [((0, 80, 0), 5)]);
        assert!(world.audible_note_edges(1).is_empty());
        world.import_block(0, 80, 0, 0).unwrap();
        assert!(world.note_power.is_empty());
        world.import_block(0, 80, 0, 25 << 4).unwrap();
        assert!(world.audible_note_edges(1).is_empty());
    }

    #[test]
    fn saved_power_establishes_a_quiet_baseline_on_reload() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("ir1710-note-reload-{}-{nonce}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let file = dir.join("world.irw");
        let mut world = World::new();
        world.import_block(0, 80, 0, 25 << 4).unwrap();
        world.import_block(1, 80, 0, 152 << 4).unwrap();
        world.save_new(&file).unwrap();

        let mut loaded = World::load(&file).unwrap();
        assert_eq!(loaded.note_power.get(&(0, 80, 0)), Some(&None));
        assert!(loaded.audible_note_edges(1).is_empty());
        assert_eq!(loaded.note_power.get(&(0, 80, 0)), Some(&Some(true)));
        loaded.import_block(1, 80, 0, 0).unwrap();
        assert!(loaded.audible_note_edges(1).is_empty());
        loaded.import_block(1, 80, 0, 152 << 4).unwrap();
        assert_eq!(loaded.audible_note_edges(1), [((0, 80, 0), 0)]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn note_sampling_budget_wraps_after_a_removed_cursor() {
        let mut world = World::new();
        for x in [0, 8, 16] {
            world.import_block(x, 80, 0, 25 << 4).unwrap();
        }
        assert!(world.audible_note_edges(3).is_empty());
        for x in [0, 8, 16] {
            world.import_block(x + 1, 80, 0, 152 << 4).unwrap();
        }
        assert_eq!(world.audible_note_edges(1), [((0, 80, 0), 0)]);
        world.import_block(0, 80, 0, 0).unwrap();
        assert_eq!(world.audible_note_edges(1), [((8, 80, 0), 0)]);
        assert_eq!(world.audible_note_edges(1), [((16, 80, 0), 0)]);
        assert!(world.audible_note_edges(1).is_empty());
    }
}
