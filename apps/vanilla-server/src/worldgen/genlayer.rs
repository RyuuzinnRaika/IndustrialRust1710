//! Java Edition 1.7.10 GenLayer seed and coordinate RNG primitives.
//!
//! This is intentionally separate from IRW4's existing biome selection:
//! changing the seed algorithm of an existing IRW4 world would regenerate
//! untouched chunks differently after restart. A future versioned generator
//! can opt into these primitives without modifying saved IRW1–IRW4 worlds.
// Isolated A01 layers: not wired into IRW4 world creation.
#[allow(dead_code)]
mod add_island;
#[allow(dead_code)]
mod add_mushroom_island;
#[allow(dead_code)]
mod add_snow;
#[allow(dead_code)]
mod biome;
#[allow(dead_code)]
mod biome_edge;
#[allow(dead_code)]
mod biomes;
#[allow(dead_code)]
mod chain;
#[allow(dead_code)]
mod deep_ocean;
#[allow(dead_code)]
mod edge;
#[allow(dead_code)]
mod hills;
#[allow(dead_code)]
mod island_zoom;
#[allow(dead_code)]
mod rare_biome;
#[allow(dead_code)]
mod remove_too_much_ocean;
#[allow(dead_code)]
mod river;
#[allow(dead_code)]
mod river_mix;
#[allow(dead_code)]
mod shore;
#[allow(dead_code)]
mod smooth;
#[allow(dead_code)]
mod voronoi;

const MULTIPLIER: i64 = 6_364_136_223_846_793_005;
const ADDEND: i64 = 1_442_695_040_888_963_407;

/// Java `long` overflow semantics for GenLayer's nonlinear LCG.
fn advance(value: i64, salt: i64) -> i64 {
    value
        .wrapping_mul(value.wrapping_mul(MULTIPLIER).wrapping_add(ADDEND))
        .wrapping_add(salt)
}

/// Per-layer GenLayer RNG. The layer salt and world seed are signed Java longs.
#[derive(Clone, Copy, Debug)]
pub(super) struct GenLayerRng {
    world_seed: i64,
    chunk_seed: i64,
}

impl GenLayerRng {
    /// Matches GenLayer's three base-seed and three world-seed mixing rounds.
    pub(super) fn new(world_seed: i64, layer_salt: i64) -> Self {
        let mut base_seed = layer_salt;
        for _ in 0..3 {
            base_seed = advance(base_seed, layer_salt);
        }
        let mut mixed_world_seed = world_seed;
        for _ in 0..3 {
            mixed_world_seed = advance(mixed_world_seed, base_seed);
        }
        Self {
            world_seed: mixed_world_seed,
            chunk_seed: mixed_world_seed,
        }
    }

    /// Initialize coordinate-local state, including negative coordinates.
    /// Call for each new cell; traversal order never affects the output.
    pub(super) fn start_chunk(&mut self, x: i64, z: i64) {
        self.chunk_seed = self.world_seed;
        for salt in [x, z, x, z] {
            self.chunk_seed = advance(self.chunk_seed, salt);
        }
    }

    /// Java's signed right-shift, remainder and negative-remainder adjustment.
    pub(super) fn next_int(&mut self, bound: i32) -> i32 {
        assert!(bound > 0, "GenLayer bound must be positive");
        let mut result = ((self.chunk_seed >> 24) % i64::from(bound)) as i32;
        if result < 0 {
            result += bound;
        }
        self.chunk_seed = advance(self.chunk_seed, self.world_seed);
        result
    }
}

/// IRW5-b (docs/73): the pure 1.7.10 per-chunk biome array for one chunk,
/// exactly 256 bytes with index `z * 16 + x`, one biome id per block column,
/// taken from the jar-verified fine layer (`chain::default_biomes_fine`,
/// the goldens_1710 VOR rows). Pure: no disk, no caches, no global state.
///
/// Deliberately NOT wired into chunk generation in IRW5-b: `--generator
/// vanilla` still refuses to boot (docs/72), and IRW4 terrain is unchanged.
/// Wiring this in is the IRW5-c decision, made through the identity binding.
#[allow(dead_code)] // consumed by generator.rs unit tests now; by IRW5-c later.
pub(crate) fn chunk_biome_grid(world_seed: i64, chunk_x: i32, chunk_z: i32) -> [u8; 256] {
    let fine = chain::default_biomes_fine(
        world_seed,
        chunk_x.wrapping_mul(16),
        chunk_z.wrapping_mul(16),
        16,
        16,
    );
    let mut grid = [0_u8; 256];
    for (cell, id) in grid.iter_mut().zip(fine) {
        debug_assert!(
            (0..=255).contains(&id),
            "1.7.10 biome id out of byte range: {id}"
        );
        *cell = id as u8;
    }
    grid
}

/// IRW5-c (docs/74): the coarse 10x10 biome array the jar uses for density
/// terrain, exactly as `WorldChunkManager.getBiomesForGeneration` asks its
/// mix layer (`chain::default_biomes`) for `(chunkX * 4 - 2, chunkZ * 4 - 2)`
/// with size 10x10, row-major `z * 10 + x`. Pure; deliberately not wired into
/// chunk generation, consumed by `terrain.rs` and its goldens only.
#[allow(dead_code)]
pub(crate) fn chunk_coarse_biomes(world_seed: i64, chunk_x: i32, chunk_z: i32) -> [i32; 100] {
    let ids = chain::default_biomes(
        world_seed,
        chunk_x.wrapping_mul(4).wrapping_sub(2),
        chunk_z.wrapping_mul(4).wrapping_sub(2),
        10,
        10,
    );
    let mut grid = [0_i32; 100];
    for (cell, id) in grid.iter_mut().zip(ids) {
        *cell = id;
    }
    grid
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_java_long_oracle_for_negative_coordinates_and_overflow() {
        // Independent Java 21 oracle using GenLayer's Java-long arithmetic
        // and 1.7.10 seed-mixing order. These are RNG fixtures, NOT complete
        // Minecraft 1.7.10 biome-map golden vectors.
        let cases: [(i64, i64, i64, i64, i64, [i32; 5]); 4] = [
            (0, 1, 0, 0, 2_669_708_687_513_693_904, [3, 6, 5, 1, 6]),
            (42, 1, -1, -1, 4_791_677_271_619_916_615, [3, 3, 5, 6, 0]),
            (
                -12_345,
                2000,
                -16,
                31,
                -4_508_102_529_938_613_745,
                [1, 6, 1, 5, 4],
            ),
            (
                i64::MAX,
                -1,
                17,
                -32,
                -9_023_192_072_942_061_398,
                [2, 4, 7, 5, 4],
            ),
        ];
        for (world, salt, x, z, expected_chunk_seed, expected_rolls) in cases {
            let mut rng = GenLayerRng::new(world, salt);
            rng.start_chunk(x, z);
            assert_eq!(rng.chunk_seed, expected_chunk_seed);
            let rolls = std::array::from_fn(|_| rng.next_int(10));
            assert_eq!(rolls, expected_rolls);
        }
    }

    #[test]
    fn independent_of_cell_visit_order_and_clone() {
        let mut forward = GenLayerRng::new(42, 2000);
        let mut backward = forward;
        let cells = [(-17, -16), (-16, -17), (-1, 0), (0, -1), (15, 16), (16, 15)];
        let sample = |rng: &mut GenLayerRng, x, z| {
            rng.start_chunk(x, z);
            (rng.next_int(1024), rng.next_int(3))
        };
        let first: Vec<_> = cells
            .iter()
            .map(|&(x, z)| sample(&mut forward, x, z))
            .collect();
        for (index, &(x, z)) in cells.iter().enumerate().rev() {
            assert_eq!(sample(&mut backward, x, z), first[index]);
        }
        forward.start_chunk(-1, 0);
        let mut replay = forward;
        assert_eq!(forward.next_int(1), 0);
        assert_eq!(replay.next_int(1), 0);
        assert_eq!(forward.next_int(10), replay.next_int(10));
    }

    #[test]
    #[should_panic(expected = "GenLayer bound must be positive")]
    fn rejects_zero_bound() {
        GenLayerRng::new(0, 1).next_int(0);
    }
}
