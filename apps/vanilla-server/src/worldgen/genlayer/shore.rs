//! Isolated Minecraft Java 1.7.10 GenLayerShore (the "beach" layer).
//!
//! Not wired into IRW4. Branch order, helper semantics and the class checks
//! (`BiomeGenJungle`, `instanceof BiomeGenMesa`, `getEnableSnow`) were read
//! from the official 1.7.10 server bytecode; this differs from later
//! versions (e.g. Mesa Plateau 39 is *not* rimmed to desert here, and swamp
//! never becomes a beach). The layer draws no random numbers; the per-cell
//! `initChunkSeed` call is reproduced for fidelity.
use super::biomes::{biome_registered, enables_snow, is_biome_oceanic};
use super::GenLayerRng;

/// Shore's jungle test `getBiome(id).getBiomeClass() == BiomeGenJungle`.
/// A reflective jar probe shows the class check also passes for Mutated
/// Jungle Edge (149) and Mutated Jungle (151).
fn is_jungle_class(v: i32) -> bool {
    matches!(v, 21 | 22 | 23 | 149 | 151)
}

/// Shore `c()`: jungle class, River, Frozen River or any oceanic biome.
fn jungle_neighbour(v: i32) -> bool {
    is_jungle_class(v) || matches!(v, 4 | 5) || is_biome_oceanic(v)
}

/// Shore `d()`: `getBiome(id) instanceof BiomeGenMesa`. Jar probe: covers
/// Mesa, Mesa Plateau, Mesa Plateau F *and* the mutated mesas 165..=167.
fn is_mesa(v: i32) -> bool {
    matches!(v, 37 | 38 | 39 | 165 | 166 | 167)
}

/// `setBiomeEdgeIfNecessary`: an oceanic cell keeps itself; otherwise the
/// beach id is written when any neighbour is oceanic, else the cell stays.
fn set_beach(k: i32, beach: i32, neighbours: [i32; 4]) -> i32 {
    if is_biome_oceanic(k) {
        k
    } else if neighbours.iter().any(|&n| is_biome_oceanic(n)) {
        beach
    } else {
        k
    }
}

/// Apply the vanilla shore rules over a one-cell-halo parent map.
pub(super) fn shore_map<F>(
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
    let stride = width.checked_add(2).expect("Shore width overflow");
    let parent_height = height.checked_add(2).expect("Shore height overflow");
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
            let neighbours = [
                source[center - stride],
                source[center + 1],
                source[center - 1],
                source[center + stride],
            ];

            let out = if k == 14 {
                // Mushroom Island shore when touching open ocean (only id 0,
                // not deep ocean or frozen ocean).
                if neighbours.contains(&0) {
                    15
                } else {
                    k
                }
            } else if is_jungle_class(k) {
                // Bytecode order: any neighbour leaving the jungle/forest/
                // oceanic set rims the cell to Jungle Edge; a fully enclosed
                // jungle touching open ocean becomes a plain beach instead.
                if !neighbours.iter().all(|&n| jungle_neighbour(n)) {
                    23 // Jungle Edge
                } else if neighbours.iter().any(|&n| is_biome_oceanic(n)) {
                    16 // Beach
                } else {
                    k
                }
            } else if k == 3 || k == 34 || k == 20 {
                set_beach(k, 25, neighbours) // Stone Beach
            } else if biome_registered(k) && enables_snow(k) {
                set_beach(k, 26, neighbours) // Cold Beach
            } else if k == 37 || k == 38 {
                // Mesa / Mesa Plateau F: keep when touching ocean or fully
                // surrounded by Mesa-class cells (mutated mesas count),
                // otherwise erode to desert. Mesa Plateau (39) and the
                // mutated mesas as *centre* are deliberately not here.
                if neighbours.iter().any(|&n| is_biome_oceanic(n))
                    || neighbours.iter().all(|&n| is_mesa(n))
                {
                    k
                } else {
                    2
                }
            } else if k == 0 || k == 24 || k == 7 || k == 6 {
                k
            } else if neighbours.iter().any(|&n| is_biome_oceanic(n)) {
                16 // Beach for every other land biome touching the ocean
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

    fn grid_parent(
        default: i32,
        cells: &[(i32, i32, i32)],
    ) -> impl Fn(i32, i32, usize, usize) -> Vec<i32> {
        let cells: Vec<(i32, i32, i32)> = cells.to_vec();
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

    fn at(out: &[i32], width: usize, x: i32, z: i32) -> i32 {
        out[(z as usize) * width + x as usize]
    }

    #[test]
    fn mushroom_island_touching_ocean_becomes_mushroom_shore() {
        let parent = grid_parent(14, &[(0, -1, 0)]);
        let out = shore_map(0, 1000, 0, 0, 1, 1, parent);
        assert_eq!(out[0], 15);
        let parent = grid_parent(14, &[]);
        let out = shore_map(0, 1000, 0, 0, 1, 1, parent);
        assert_eq!(out[0], 14);
    }

    #[test]
    fn jungle_rims_to_jungle_edge_when_a_neighbour_leaves_the_set() {
        // 21 inside a pure jungle neighbourhood stays jungle (all cells are
        // jungle-neighbours and none is oceanic).
        let parent = grid_parent(22, &[(0, 0, 21)]);
        let out = shore_map(0, 1000, 0, 0, 1, 1, parent);
        assert_eq!(out[0], 21);
        // A plains neighbour breaks the enclosure → jungle edge.
        let parent = grid_parent(22, &[(0, 0, 21), (1, 0, 1)]);
        let out = shore_map(0, 1000, 0, 0, 1, 1, parent);
        assert_eq!(out[0], 23);
        // Ocean counts as a jungle neighbour but still yields a beach.
        let parent = grid_parent(22, &[(0, 0, 21), (0, 1, 0)]);
        let out = shore_map(0, 1000, 0, 0, 1, 1, parent);
        assert_eq!(out[0], 16);
    }

    #[test]
    fn hills_and_snowy_biomes_get_their_beach_types() {
        let parent = grid_parent(3, &[(0, 0, 3), (0, -1, 0)]);
        let out = shore_map(0, 1000, 0, 0, 1, 1, parent);
        assert_eq!(at(&out, 1, 0, 0), 25);
        let parent = grid_parent(12, &[(0, 0, 12), (0, 1, 24)]);
        let out = shore_map(0, 1000, 0, 0, 1, 1, parent);
        assert_eq!(out[0], 26);
        // No ocean contact → unchanged.
        let parent = grid_parent(3, &[(0, 0, 3)]);
        let out = shore_map(0, 1000, 0, 0, 1, 1, parent);
        assert_eq!(out[0], 3);
    }

    #[test]
    fn mesa_erodes_next_to_land_but_plateau_39_does_not() {
        let parent = grid_parent(38, &[(0, 0, 38), (0, -1, 1)]);
        let out = shore_map(0, 1000, 0, 0, 1, 1, parent);
        assert_eq!(out[0], 2);
        // 39 falls through to the generic branch: never rewritten by shore.
        let parent = grid_parent(39, &[(0, 0, 39), (0, -1, 1)]);
        let out = shore_map(0, 1000, 0, 0, 1, 1, parent);
        assert_eq!(out[0], 39);
        // Mesa fully surrounded by Mesa class cells (incl. 39) keeps itself.
        let parent = grid_parent(37, &[(0, 0, 37), (0, -1, 39)]);
        let out = shore_map(0, 1000, 0, 0, 1, 1, parent);
        assert_eq!(out[0], 37);
        // Mesa touching ocean stays mesa (generic branch keeps oceanic ids).
        let parent = grid_parent(37, &[(0, 0, 37), (0, -1, 0)]);
        let out = shore_map(0, 1000, 0, 0, 1, 1, parent);
        assert_eq!(out[0], 37);
    }

    #[test]
    fn water_and_swamp_never_become_beaches() {
        for id in [0, 24, 7, 6] {
            let parent = grid_parent(id, &[(0, 0, id), (0, -1, id)]);
            let out = shore_map(0, 1000, 0, 0, 1, 1, parent);
            assert_eq!(out[0], id, "id={id}");
        }
    }

    #[test]
    fn unregistered_mirrors_can_still_pick_up_beaches() {
        // 129 (unregistered) touching ocean falls into the generic branch.
        let parent = grid_parent(129, &[(0, 0, 129), (0, -1, 0)]);
        let out = shore_map(0, 1000, 0, 0, 1, 1, parent);
        assert_eq!(out[0], 16);
        let parent = grid_parent(129, &[(0, 0, 129)]);
        let out = shore_map(0, 1000, 0, 0, 1, 1, parent);
        assert_eq!(out[0], 129);
    }

    #[test]
    fn mutated_classes_participate_as_the_jar_registry() {
        // A Mesa cell ringed by Mesa-class cells including Mutated Mesa 165
        // keeps itself; the jar's `instanceof BiomeGenMesa` counts it.
        let parent = grid_parent(
            37,
            &[
                (0, 0, 37),
                (0, -1, 165),
                (0, 1, 166),
                (-1, 0, 39),
                (1, 0, 38),
            ],
        );
        let out = shore_map(0, 1000, 0, 0, 1, 1, parent);
        assert_eq!(out[0], 37);
        // A single non-Mesa neighbour still erodes to desert.
        let parent = grid_parent(
            37,
            &[
                (0, 0, 37),
                (0, -1, 165),
                (0, 1, 166),
                (-1, 0, 39),
                (1, 0, 1),
            ],
        );
        let out = shore_map(0, 1000, 0, 0, 1, 1, parent);
        assert_eq!(out[0], 2);
        // Mutated Jungle (151) shares BiomeGenJungle, so it rims to Jungle
        // Edge exactly like its base biome.
        let parent = grid_parent(151, &[(0, 0, 151), (1, 0, 1)]);
        let out = shore_map(0, 1000, 0, 0, 1, 1, parent);
        assert_eq!(out[0], 23);
        // Mutated Cold Taiga (140) has enableSnow and gets a Cold Beach.
        let parent = grid_parent(140, &[(0, 0, 140), (0, -1, 0)]);
        let out = shore_map(0, 1000, 0, 0, 1, 1, parent);
        assert_eq!(out[0], 26);
        // Mutated Mesa 165 as centre is *not* on the literal 37/38 branch:
        // inland it keeps itself, on the coast it becomes a plain beach.
        let parent = grid_parent(165, &[(0, 0, 165), (0, -1, 1)]);
        let out = shore_map(0, 1000, 0, 0, 1, 1, parent);
        assert_eq!(out[0], 165);
        let parent = grid_parent(165, &[(0, 0, 165), (0, -1, 0)]);
        let out = shore_map(0, 1000, 0, 0, 1, 1, parent);
        assert_eq!(out[0], 16);
    }

    #[test]
    fn split_queries_match_single_query() {
        let parent = |x: i32, z: i32, w: usize, h: usize| -> Vec<i32> {
            let mut out = Vec::with_capacity(w * h);
            for dz in 0..h {
                for dx in 0..w {
                    let px = x.wrapping_add(dx as i32);
                    let pz = z.wrapping_add(dz as i32);
                    out.push((px.wrapping_mul(31) + pz.wrapping_mul(17)).rem_euclid(41));
                }
            }
            out
        };
        let whole = shore_map(-3, 1000, -9, -11, 8, 8, parent);
        for dz in 0..4 {
            for dx in 0..4 {
                let part = shore_map(-3, 1000, -9 + dx * 2, -11 + dz * 2, 2, 2, parent);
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
