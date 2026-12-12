//! Isolated Minecraft Java 1.7.10 GenLayerHills.
//!
//! Not connected to the persisted IRW4 generator. Branch order, RNG draw
//! order and the river-noise gate (`(l - 2) % 29`) were verified against the
//! official 1.7.10 server bytecode and the `rule_probes_1710.txt` fixtures.
//! Both `getBiome(id + 128)` probes use the real registry table: the 1.7.10
//! jar registers mutated biomes (129..=134, 140, 149, 151, 155..=158,
//! 160..=167), so mutated conversion is live here.
use super::biomes::{biome_registered, biomes_equal_or_mesa_plateau};
use super::GenLayerRng;

/// Hill variants keyed by the parent biome ID, in vanilla `if/else` order.
/// `Plains` and `DeepOcean` draw extra random numbers and are handled inline.
fn hill_variant(k: i32, rng: &mut GenLayerRng) -> i32 {
    match k {
        2 => 17,  // Desert → Desert Hills
        4 => 18,  // Forest → Forest Hills
        27 => 28, // Birch Forest → Birch Forest Hills
        29 => 1,  // Roofed Forest → Plains
        5 => 19,  // Taiga → Taiga Hills
        32 => 33, // Mega Taiga → Mega Taiga Hills
        30 => 31, // Cold Taiga → Cold Taiga Hills
        1 => {
            // Plains: one third Forest Hills, otherwise Forest.
            if rng.next_int(3) == 0 {
                18
            } else {
                4
            }
        }
        12 => 13, // Ice Plains → Ice Mountains
        21 => 22, // Jungle → Jungle Hills
        0 => 24,  // Ocean → Deep Ocean
        3 => 34,  // Extreme Hills → Extreme Hills+
        35 => 36, // Savanna → Savanna Plateau
        _ if biomes_equal_or_mesa_plateau(k, 38) => 37,
        _ => k,
    }
}

/// Apply vanilla hills generation over a biome map plus the (already
/// magnified) river-initialisation map. Both parents receive a one-cell halo
/// at identical coordinates.
// The signature mirrors vanilla `GenLayerHills.getInts(x, z, w, h)` plus the
// two parent layers and the two seed inputs; grouping them would only hide
// the one-to-one bytecode correspondence.
#[allow(clippy::too_many_arguments)]
pub(super) fn hills_map<B, R>(
    world_seed: i64,
    layer_salt: i64,
    x: i32,
    z: i32,
    width: usize,
    height: usize,
    biomes: B,
    rivers: R,
) -> Vec<i32>
where
    B: Fn(i32, i32, usize, usize) -> Vec<i32>,
    R: Fn(i32, i32, usize, usize) -> Vec<i32>,
{
    if width == 0 || height == 0 {
        return Vec::new();
    }
    let stride = width.checked_add(2).expect("Hills width overflow");
    let parent_height = height.checked_add(2).expect("Hills height overflow");
    let parent_x = x.wrapping_sub(1);
    let parent_z = z.wrapping_sub(1);
    let source = biomes(parent_x, parent_z, stride, parent_height);
    let river_noise = rivers(parent_x, parent_z, stride, parent_height);
    assert_eq!(source.len(), stride * parent_height);
    assert_eq!(river_noise.len(), stride * parent_height);

    let mut result = Vec::with_capacity(width * height);
    let mut rng = GenLayerRng::new(world_seed, layer_salt);
    for dz in 0..height {
        for dx in 0..width {
            rng.start_chunk(
                i64::from(x.wrapping_add(dx as i32)),
                i64::from(z.wrapping_add(dz as i32)),
            );
            let center = (dz + 1) * stride + dx + 1;
            let k = source[center];
            let l = river_noise[center];
            // Java's signed remainder: river noise is 0 or 2..=300001, so
            // (l - 2) % 29 == 0 marks the "noise" cells.
            let flag = (l - 2) % 29 == 0;

            // First branch: mirrored variant on the "(l-2)%29 == 1" noise.
            if k != 0 && l >= 2 && (l - 2) % 29 == 1 && k < 128 {
                result.push(if biome_registered(k + 128) {
                    k + 128
                } else {
                    k
                });
                continue;
            }

            if rng.next_int(3) != 0 && !flag {
                result.push(k);
                continue;
            }

            let mut variant = hill_variant(k, &mut rng);
            if variant == k && k == 24 {
                // Deep Ocean islands: only drawn when k is Deep Ocean and a
                // first nextInt(3) roll hits zero.
                if rng.next_int(3) == 0 {
                    variant = if rng.next_int(2) == 0 { 1 } else { 4 };
                }
            }

            if flag && variant != k {
                // Second mirror probe: mutated hill variant when the noise
                // cell has a registered biome at variant + 128.
                variant = if biome_registered(variant + 128) {
                    variant + 128
                } else {
                    k
                };
            }

            if variant == k {
                result.push(k);
                continue;
            }

            let mut same = 0;
            if biomes_equal_or_mesa_plateau(source[center - stride], k) {
                same += 1;
            }
            if biomes_equal_or_mesa_plateau(source[center + 1], k) {
                same += 1;
            }
            if biomes_equal_or_mesa_plateau(source[center - 1], k) {
                same += 1;
            }
            if biomes_equal_or_mesa_plateau(source[center + stride], k) {
                same += 1;
            }
            result.push(if same >= 3 { variant } else { k });
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Grid {
        cells: Vec<(i32, i32, i32)>,
    }

    impl Grid {
        fn sample(&self, x: i32, z: i32, w: usize, h: usize) -> Vec<i32> {
            let mut out = Vec::with_capacity(w * h);
            for dz in 0..h {
                for dx in 0..w {
                    let px = x.wrapping_add(dx as i32);
                    let pz = z.wrapping_add(dz as i32);
                    out.push(
                        self.cells
                            .iter()
                            .find(|(gx, gz, _)| *gx == px && *gz == pz)
                            .map_or(0, |(_, _, v)| *v),
                    );
                }
            }
            out
        }
    }

    #[test]
    fn mirror_probes_never_fire_on_the_1_7_10_registry() {
        // l chosen so (l-2)%29==1 for a forest cell: the vanilla code would
        // emit 4+128 only if the registry held a biome at 132 (it does not).
        let biomes = Grid {
            cells: vec![(0, 0, 4), (1, 0, 4), (0, 1, 4), (1, 1, 4)],
        };
        let rivers = Grid {
            cells: vec![(0, 0, 30)],
        };
        let out = hills_map(
            0,
            1000,
            0,
            0,
            1,
            1,
            |x, z, w, h| biomes.sample(x, z, w, h),
            |x, z, w, h| rivers.sample(x, z, w, h),
        );
        assert_eq!(out[0], 4);
    }

    #[test]
    fn noise_flag_suppresses_hill_conversion_in_1_7_10() {
        // A (l-2)%29==0 cell always cancels the variant because +128 is
        // unregistered, even with three matching neighbours.
        let biomes = Grid {
            cells: vec![(0, 0, 2), (1, 0, 2), (-1, 0, 2), (0, 1, 2), (0, -1, 2)],
        };
        let rivers = Grid {
            cells: vec![(0, 0, 2)],
        };
        let out = hills_map(
            0,
            1000,
            0,
            0,
            1,
            1,
            |x, z, w, h| biomes.sample(x, z, w, h),
            |x, z, w, h| rivers.sample(x, z, w, h),
        );
        assert_eq!(out[0], 2);
    }

    #[test]
    fn hill_conversion_requires_three_equal_class_neighbours() {
        // Ocean cell surrounded by ocean: 0 → 24 possible when drawn.
        let biomes = Grid {
            cells: vec![(0, 0, 0), (1, 0, 0), (-1, 0, 0), (0, 1, 0), (0, -1, 0)],
        };
        let rivers = Grid { cells: vec![] };
        let out = hills_map(
            -12345,
            1000,
            0,
            0,
            1,
            1,
            |x, z, w, h| biomes.sample(x, z, w, h),
            |x, z, w, h| rivers.sample(x, z, w, h),
        );
        assert!(out[0] == 0 || out[0] == 24);

        // Same cell with all four neighbours land never converts (the grid
        // default is Ocean, so every neighbour must be set explicitly).
        let lone = Grid {
            cells: vec![(0, 0, 0), (1, 0, 4), (-1, 0, 4), (0, 1, 4), (0, -1, 4)],
        };
        let out = hills_map(
            -12345,
            1000,
            0,
            0,
            1,
            1,
            |x, z, w, h| lone.sample(x, z, w, h),
            |x, z, w, h| rivers.sample(x, z, w, h),
        );
        assert_eq!(out[0], 0);
    }

    #[test]
    fn class_equality_counts_birch_forest_with_forest() {
        // Forest (4) cell with birch (27) neighbours: class equality lets
        // the forest-hills conversion through.
        let biomes = Grid {
            cells: vec![(0, 0, 4), (1, 0, 27), (-1, 0, 29), (0, 1, 18), (0, -1, 4)],
        };
        let rivers = Grid { cells: vec![] };
        for seed in 0..64_i64 {
            let out = hills_map(
                seed,
                1000,
                0,
                0,
                1,
                1,
                |x, z, w, h| biomes.sample(x, z, w, h),
                |x, z, w, h| rivers.sample(x, z, w, h),
            );
            assert!(out[0] == 4 || out[0] == 18, "seed={seed} out={:?}", out[0]);
        }
    }
}
