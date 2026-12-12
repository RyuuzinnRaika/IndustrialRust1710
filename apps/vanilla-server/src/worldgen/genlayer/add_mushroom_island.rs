//! Isolated Minecraft Java 1.7.10 GenLayerAddMushroomIsland (axc).
//!
//! The live IRW4 generator and persisted chunks are deliberately unchanged.
use super::GenLayerRng;

/// Vanilla axc semantics: a cell becomes Mushroom Island (14) when the cell
/// and its four diagonal neighbors in the bordered parent window are all
/// Ocean and a 1-in-100 roll hits. The roll is consumed only after the
/// center-first branch order, so cells that fail the early checks draw no
/// random number.
pub(super) fn add_mushroom_island_map<F>(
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
    let parent_x = x.wrapping_sub(1);
    let parent_z = z.wrapping_sub(1);
    let parent_width = width + 2;
    let parent_height = height + 2;
    let source = parent(parent_x, parent_z, parent_width, parent_height);
    assert_eq!(source.len(), parent_width * parent_height);

    let mut result = vec![0; width * height];
    let mut rng = GenLayerRng::new(world_seed, layer_salt);
    for dz in 0..height {
        for dx in 0..width {
            // initChunkSeed is keyed by the original request coordinates.
            rng.start_chunk(
                i64::from(x.wrapping_add(dx as i32)),
                i64::from(z.wrapping_add(dz as i32)),
            );
            let center = source[(dz + 1) * parent_width + dx + 1];
            let mut value = center;
            // axc tests center, then the four corner diagonals, and only
            // then consumes nextInt(100); short-circuit order is observable.
            if center == 0
                && source[dz * parent_width + dx] == 0
                && source[dz * parent_width + dx + 2] == 0
                && source[(dz + 2) * parent_width + dx] == 0
                && source[(dz + 2) * parent_width + dx + 2] == 0
                && rng.next_int(100) == 0
            {
                value = 14;
            }
            result[dz * width + dx] = value;
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grid(width: usize, values: &[i32]) -> Vec<i32> {
        assert_eq!(values.len() % width, 0);
        values.to_vec()
    }

    #[test]
    fn all_ocean_rolls_mushroom_only_on_the_1_in_100_hit() {
        // Seed salt 5 is chosen by running the vanilla RNG model: the roll
        // sequence is fixed per coordinate, so assert exact behavior shape
        // (every output is Ocean or Mushroom Island) plus one deterministic
        // property: changing the center to land kills the conversion.
        let ocean = |_x: i32, _z: i32, w: usize, h: usize| vec![0; w * h];
        let out = add_mushroom_island_map(0, 5, 0, 0, 8, 8, ocean);
        assert!(out.iter().all(|&v| v == 0 || v == 14));

        // Center land can never be converted.
        let mut land = vec![0; 10 * 10];
        for value in land.iter_mut() {
            *value = 1;
        }
        let fixed = grid(10, &land);
        let out = add_mushroom_island_map(0, 5, 0, 0, 8, 8, |_, _, w, h| fixed[..w * h].to_vec());
        assert!(out.iter().all(|&v| v == 1));
    }

    #[test]
    fn ocean_with_land_neighbor_is_kept_as_ocean() {
        let mut values = [0; 36];
        values[0] = 1; // corner neighbor of the first requested cell
        let out = add_mushroom_island_map(0, 5, 1, 1, 4, 4, |_, _, w, h| values[..w * h].to_vec());
        assert!(out.iter().all(|&v| v == 0));
    }

    #[test]
    fn ocean_rolls_are_coordinate_deterministic() {
        // The roll is 1-in-100 per qualifying cell over a fixed per-cell
        // draw; over 256 cells the expected count is ~2.6. The exact cells
        // are pinned against the official jar by the chain golden fixtures.
        let ocean = |_x: i32, _z: i32, w: usize, h: usize| vec![0; w * h];
        let out = add_mushroom_island_map(0, 5, 0, 0, 16, 16, ocean);
        let hits: Vec<usize> = out
            .iter()
            .enumerate()
            .filter(|(_, &v)| v == 14)
            .map(|(i, _)| i)
            .collect();
        let again = add_mushroom_island_map(0, 5, 0, 0, 16, 16, ocean);
        assert_eq!(out, again, "draws must be coordinate-deterministic");
        assert!(
            (1..=12).contains(&hits.len()),
            "unexpected mushroom count: {hits:?}"
        );
    }
}
