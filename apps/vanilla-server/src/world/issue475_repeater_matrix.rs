//! Non-locked, low-contention synthetic matrix; not live vanilla acceptance.
use super::*;
use std::collections::BTreeSet;
use std::fs;
use std::time::{SystemTime, UNIX_EPOCH};

#[test]
fn four_orientations_and_delays_follow_sampled_tick_matrix() {
    let temp = fs::canonicalize(std::env::temp_dir()).unwrap();
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = temp.join(format!("ir1710-i475-{}-{stamp}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let root = fs::canonicalize(root).unwrap();
    assert_eq!(root.parent(), Some(temp.as_path()));

    // Independent from the code under test: offsets are the output direction
    // derived from the local 1.7.10 client bytecode's rear input arrays.
    let directions = [(0, -1), (1, 0), (0, 1), (-1, 0)];
    // The same static reference maps settings 0..3 to [1,2,3,4] * 2.
    let game_tick_delays = [2_u64, 4, 6, 8];
    for (orientation, &(dx, dz)) in directions.iter().enumerate() {
        for (setting, &delay) in game_tick_delays.iter().enumerate() {
            let path = root.join(format!("case-{orientation}-{setting}.irw"));
            let mut world = World::new();
            let metadata = orientation as u16 | ((setting as u16) << 2);
            let repeater = (0, 80, 0);
            let rear = (-dx, 80, -dz);
            let front = (dx, 80, dz);
            let side_a = (-dz, 80, dx);
            let side_b = (dz, 80, -dx);
            world.import_block(0, 79, 0, 1 << 4).unwrap();
            world.import_block(0, 80, 0, (93 << 4) | metadata).unwrap();
            assert!(world.can_support(0, 80, 0, (93 << 4) | metadata));
            assert_eq!(world.get(rear.0, rear.1, rear.2), 0);
            assert_eq!(world.get(side_a.0, side_a.1, side_a.2), 0);
            assert_eq!(world.get(side_b.0, side_b.1, side_b.2), 0);
            assert!(!world.repeater_locked(0, 80, 0, metadata));
            assert_eq!(world.pending_devices, BTreeSet::from([(0, 80, 0)]));

            for (source, old_id, next_id) in [(152 << 4, 93_u16, 94_u16), (0, 94, 93)] {
                assert!(world
                    .update_and_save(&path, rear.0, rear.1, rear.2, source)
                    .unwrap());
                assert_eq!(world.power_into(rear, repeater), source != 0);
                assert!(!world.repeater_locked(0, 80, 0, metadata));
                assert_eq!(world.get(0, 80, 0), (old_id << 4) | metadata);

                // Source edit and first actual device scan are distinct.
                world.block_tick(&path, 64).unwrap();
                let sampled = world.fluid_phase;
                assert_eq!(
                    world.pending_repeaters.get(&(0, 80, 0)),
                    Some(&(sampled + delay, next_id == 94))
                );
                assert_eq!(world.get(0, 80, 0), (old_id << 4) | metadata);
                for _ in 1..delay {
                    world.block_tick(&path, 64).unwrap();
                    assert_eq!(
                        world.get(0, 80, 0),
                        (old_id << 4) | metadata,
                        "early transition direction={orientation} setting={setting}"
                    );
                }
                let changed = world.block_tick(&path, 64).unwrap();
                assert!(
                    changed.contains(&repeater),
                    "missing due transition direction={orientation} setting={setting}"
                );
                assert_eq!(world.get(0, 80, 0), (next_id << 4) | metadata);
                assert_eq!(
                    world.signal_into(repeater, front),
                    if next_id == 94 { 15 } else { 0 }
                );
                assert_eq!(world.signal_into(repeater, side_a), 0);
                assert_eq!(world.signal_into(repeater, side_b), 0);
                assert_eq!(
                    World::load(&path).unwrap().get(0, 80, 0),
                    (next_id << 4) | metadata
                );
            }
        }
    }
    // Keep the synthetic test directory; never delete an existing world.
}

/// NEXT-072 / #1055. Characterizes the native scheduler; not a Java timing oracle.
#[test]
fn side_lock_on_due_scan_suppresses_pending_repeater_output() {
    const POS: Position = (0, 80, 0);
    const META: u16 = 9; // east, 3 redstone ticks
    const DELAY: u64 = 6;
    let temp = fs::canonicalize(std::env::temp_dir()).unwrap();
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = temp.join(format!("ir1710-i1055-{}-{stamp}", std::process::id()));
    fs::create_dir(&root).unwrap();

    // Both output edges; for each, a matched unlocked control and two ways
    // to release the lock (still-requested and withdrawn rear input).
    for active in [false, true] {
        for release in [None, Some(false), Some(true)] {
            let path = root.join(format!("{active}-{release:?}.irw"));
            let mut world = World::new();
            for (x, y, z) in [(0, 79, 0), (0, 79, 1)] {
                world.import_block(x, y, z, 1 << 4).unwrap();
            }
            let old = ((if active { 94 } else { 93 }) << 4) | META;
            let next = ((if active { 93 } else { 94 }) << 4) | META;
            world.import_block(0, 80, 0, old).unwrap();
            let request = if active { 0 } else { 152 << 4 };
            let withdrawn = if active { 152 << 4 } else { 0 };
            // Saving a real block update makes the fixture persist both target
            // and input even when the requested rear state is already air.
            world.update_and_save(&path, -1, 80, 0, withdrawn).unwrap();
            world.update_and_save(&path, -1, 80, 0, request).unwrap();
            let output = |world: &World| world.signal_into((0, 80, 0), (1, 80, 0));
            let expect_old = |world: &World| {
                assert_eq!(world.get(0, 80, 0), old);
                assert_eq!(output(world), if active { 15 } else { 0 });
            };
            world.block_tick(&path, 64).unwrap();
            let due = world.fluid_phase + DELAY;
            assert_eq!(world.pending_repeaters.get(&POS), Some(&(due, !active)));
            assert_eq!(world.power_into((-1, 80, 0), (0, 80, 0)), !active);
            while world.fluid_phase + 1 < due {
                world.block_tick(&path, 64).unwrap();
                expect_old(&world);
            }
            let Some(withdraw) = release else {
                assert!(world.block_tick(&path, 64).unwrap().contains(&(0, 80, 0)));
                assert_eq!(world.fluid_phase, due);
                assert_eq!(world.get(0, 80, 0), next);
                assert_eq!(output(&world), if active { 0 } else { 15 });
                continue;
            };

            // Feed a north-facing powered side repeater before the old due
            // scan, and verify the source actually supplies lock power.
            world.update_and_save(&path, 0, 80, 2, 152 << 4).unwrap();
            world.update_and_save(&path, 0, 80, 1, 94 << 4).unwrap();
            assert!(world.repeater_locked(0, 80, 0, META));
            assert_eq!(world.pending_repeaters.get(&POS), Some(&(due, !active)));
            for expected_phase in due..=due + DELAY {
                assert!(!world.block_tick(&path, 64).unwrap().contains(&(0, 80, 0)));
                assert_eq!(world.fluid_phase, expected_phase);
                assert!(world.repeater_locked(0, 80, 0, META));
                assert!(!world.pending_repeaters.contains_key(&POS));
                expect_old(&world);
            }
            if withdraw {
                world.update_and_save(&path, -1, 80, 0, withdrawn).unwrap();
            }
            world.update_and_save(&path, 0, 80, 1, 0).unwrap();
            world.update_and_save(&path, 0, 80, 2, 0).unwrap();
            assert!(!world.repeater_locked(0, 80, 0, META));
            world.block_tick(&path, 64).unwrap();
            expect_old(&world);
            let next_due = world.fluid_phase + DELAY;
            if withdraw {
                for _ in 0..=DELAY {
                    assert!(!world.pending_repeaters.contains_key(&POS));
                    assert!(!world.block_tick(&path, 64).unwrap().contains(&(0, 80, 0)));
                    expect_old(&world);
                }
                assert!(!world.pending_repeaters.contains_key(&POS));
            } else {
                assert_eq!(
                    world.pending_repeaters.get(&POS),
                    Some(&(next_due, !active))
                );
                while world.fluid_phase + 1 < next_due {
                    world.block_tick(&path, 64).unwrap();
                    expect_old(&world);
                }
                assert!(world.block_tick(&path, 64).unwrap().contains(&(0, 80, 0)));
                assert_eq!(world.fluid_phase, next_due);
                assert_eq!(world.get(0, 80, 0), next);
                assert_eq!(output(&world), if active { 0 } else { 15 });
            }
        }
    }
    fs::remove_dir_all(root).unwrap();
}
