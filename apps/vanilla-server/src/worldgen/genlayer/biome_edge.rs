//! Isolated Minecraft Java 1.7.10 GenLayerBiomeEdge transitions.
//!
//! Not wired into IRW4: existing saved worlds must keep their ungenerated
//! chunk results. The rule order and the class-equality neighbour checks were
//! verified against the official 1.7.10 server bytecode:
//! 1. Hills-class cell (`biomesEqualOrMesaPlateau(k, 3)`) whose neighbours all
//!    `canBiomesBeNeighbors` keeps itself, else becomes Extreme Hills Edge
//!    (20) — unreachable because Extreme Hills is MEDIUM, see `biomes`
//!    module.
//! 2. Mesa Plateau F (38) with a non-plateau neighbour becomes Mesa (37).
//! 3. Mesa Plateau (39) with a non-plateau neighbour becomes Mesa (37).
//! 4. Mega Taiga (32) with a neighbour outside the Taiga class becomes
//!    Taiga (5).
//! 5. Desert (2) next to Ice Plains (12) becomes Extreme Hills+ (34).
//! 6. Swampland (6) next to Desert/Cold Taiga/Ice Plains becomes Plains (1);
//!    next to Jungle (21) it becomes Jungle Edge (23).
use super::biomes::{biomes_equal_or_mesa_plateau, can_biomes_be_neighbors};
use super::GenLayerRng;

/// Apply the vanilla biome-edge rules to a one-cell-halo parent map. The
/// layer consumes no random numbers; `world_seed`/`salt` only reproduce the
/// per-cell `initChunkSeed` call which is observable through nothing else.
pub(super) fn biome_edge_map<F>(
    world_seed: i64,
    layer_salt: i64,
    x: i32,
    z: i32,
    width: usize,
    height: usize,
    parent: F,
) -> Vec<i32>
where
    F: Fn(i32, i32, usize, usize) -> Vec<i32>,
{
    if width == 0 || height == 0 {
        return Vec::new();
    }
    let stride = width.checked_add(2).expect("BiomeEdge width overflow");
    let parent_height = height.checked_add(2).expect("BiomeEdge height overflow");
    let source = parent(x.wrapping_sub(1), z.wrapping_sub(1), stride, parent_height);
    assert_eq!(source.len(), stride * parent_height);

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
            let north = source[center - stride];
            let east = source[center + 1];
            let west = source[center - 1];
            let south = source[center + stride];

            let out = if biomes_equal_or_mesa_plateau(k, 3) {
                // replaceBiomeEdgeIfNecessary(3 → 20).
                if [north, east, west, south]
                    .iter()
                    .all(|&v| can_biomes_be_neighbors(v, 3))
                {
                    k
                } else {
                    20
                }
            } else if k == 38 || k == 39 {
                // replaceBiomeEdge(k → 37) guarded by plateau equality.
                if [north, east, west, south]
                    .iter()
                    .all(|&v| biomes_equal_or_mesa_plateau(v, k))
                {
                    k
                } else {
                    37
                }
            } else if k == 32 {
                if [north, east, west, south]
                    .iter()
                    .all(|&v| biomes_equal_or_mesa_plateau(v, 32))
                {
                    k
                } else {
                    5
                }
            } else if k == 2 {
                if [north, east, west, south].contains(&12) {
                    34
                } else {
                    k
                }
            } else if k == 6 {
                if [north, east, west, south]
                    .iter()
                    .any(|&v| v == 2 || v == 30 || v == 12)
                {
                    1
                } else if [north, east, west, south].contains(&21) {
                    23
                } else {
                    k
                }
            } else {
                k
            };
            result.push(out);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Parent sampler filling every cell with `default` except the listed
    /// coordinates.
    fn grid_parent(
        default: i32,
        cells: &'static [(i32, i32, i32)],
    ) -> impl Fn(i32, i32, usize, usize) -> Vec<i32> {
        move |x, z, w, h| {
            let mut out = Vec::with_capacity(w * h);
            for dz in 0..h {
                for dx in 0..w {
                    let px = x.wrapping_add(dx as i32);
                    let pz = z.wrapping_add(dz as i32);
                    out.push(
                        cells
                            .iter()
                            .find(|(gx, gz, _)| *gx == px && *gz == pz)
                            .map_or(default, |(_, _, v)| *v),
                    );
                }
            }
            out
        }
    }

    #[test]
    fn mesa_plateau_f_next_to_foreign_biome_becomes_mesa() {
        // A plateau(38) sea with a single plains intruder: the intruder is
        // registered (Plains) so rules 1-4 do not apply to it; the 38 cell
        // touching it rims to 37, others stay.
        let parent = grid_parent(38, &[(0, 0, 1)]);
        let out = biome_edge_map(0, 1000, 0, 0, 3, 1, parent);
        assert_eq!(out[0], 1);
        assert_eq!(out[1], 37);
        assert_eq!(out[2], 38);
    }

    #[test]
    fn mesa_plateau_and_mesa_are_plateau_equal_to_plateau_f() {
        // 37 (mesa) is class-equal to 38, and 39 is plateau-equal, so neither
        // the 38 cells nor the 37/39 intruders rim: rules 2/3 only rewrite 38
        // and 39 cells and all neighbour checks hold.
        let parent = grid_parent(38, &[(1, 0, 37), (2, 0, 39)]);
        let out = biome_edge_map(0, 1000, 0, 0, 3, 1, parent);
        assert_eq!(out, vec![38, 37, 39]);
    }

    #[test]
    fn mega_taiga_next_to_forest_becomes_taiga_but_not_next_to_cold_taiga() {
        // Cold Taiga (30) is BiomeGenTaiga, so class equality keeps 32;
        // Forest (4) is not, so the mega taiga cell turns into taiga (5).
        let parent = grid_parent(30, &[(0, 0, 32), (1, 0, 30), (3, 0, 32), (4, 0, 4)]);
        let out = biome_edge_map(7, 1000, 0, 0, 5, 1, parent);
        assert_eq!(out[0], 32);
        assert_eq!(out[3], 5);
    }

    #[test]
    fn desert_and_swamp_rules_use_direct_id_neighbours() {
        let parent = grid_parent(1, &[(0, 0, 2), (1, 0, 12), (2, 2, 6), (3, 2, 21)]);
        let out = biome_edge_map(7, 1000, 0, 0, 4, 3, parent);
        assert_eq!(out[0], 34);
        assert_eq!(out[2 * 4 + 2], 23);
    }

    #[test]
    fn swamp_next_to_desert_cold_taiga_or_ice_plains_becomes_plains() {
        let parent = grid_parent(6, &[(1, 0, 30)]);
        let out = biome_edge_map(7, 1000, 0, 0, 3, 1, parent);
        assert_eq!(out, vec![1, 30, 1]);
    }

    #[test]
    fn extreme_hills_edge_rule_only_fires_for_unregistered_neighbours() {
        // With the default registry every registered biome is MEDIUM-compatible
        // with Extreme Hills (rule target 3 is MEDIUM), so 20 can only appear
        // from unregistered neighbours such as the RareBiome raw 129.
        let parent = grid_parent(3, &[(1, 0, 129)]);
        let out = biome_edge_map(7, 1000, 0, 0, 2, 1, parent);
        assert_eq!(out[0], 20);
        let parent2 = grid_parent(3, &[(0, -1, 0), (1, 2, 12)]);
        let out2 = biome_edge_map(7, 1000, 0, 0, 2, 2, parent2);
        assert_eq!(out2, vec![3, 3, 3, 3]);
    }

    #[test]
    fn split_queries_match_single_query() {
        let parent = |x: i32, z: i32, w: usize, h: usize| -> Vec<i32> {
            let mut out = Vec::with_capacity(w * h);
            for dz in 0..h {
                for dx in 0..w {
                    let px = x.wrapping_add(dx as i32);
                    let pz = z.wrapping_add(dz as i32);
                    out.push((px.wrapping_mul(31) + pz.wrapping_mul(17)) & 7);
                }
            }
            out
        };
        let whole = biome_edge_map(-3, 1000, -9, -11, 8, 8, parent);
        for dz in 0..4 {
            for dx in 0..4 {
                let part = biome_edge_map(-3, 1000, -9 + dx * 2, -11 + dz * 2, 2, 2, parent);
                for py in 0..2 {
                    for px in 0..2 {
                        assert_eq!(
                            part[py * 2 + px],
                            whole[((dz as usize) * 2 + py) * 8 + (dx as usize) * 2 + px]
                        );
                    }
                }
            }
        }
    }
}
