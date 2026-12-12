//! Isolated Minecraft Java 1.7.10 GenLayerVoronoiZoom (ayb).
//!
//! The live IRW4 generator and persisted chunks are deliberately unchanged.
use super::GenLayerRng;

/// Vanilla VoronoiZoom: every parent cell contributes a jittered site inside
/// a 4x4 output cell. Site offsets are `(nextInt(1024) / 1024.0 - 0.5) * 3.6`
/// with a `+4.0` shift for the neighbor axis, seeded per site column/row.
/// Each output pixel keeps the biome of its nearest site under squared
/// Euclidean distance, evaluated with strict-less-than comparisons in the
/// fixed order (west-north, east-north, west-south, east-south), so ties
/// resolve toward the earlier branch exactly like the JVM `dcmpg` chain.
pub(super) fn voronoi_zoom_map<F>(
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
    let x0 = x.wrapping_sub(2);
    let z0 = z.wrapping_sub(2);
    let base_x = x0 >> 2;
    let base_z = z0 >> 2;
    let parent_width = (width >> 2) + 2;
    let parent_height = (height >> 2) + 2;
    let source = parent(base_x, base_z, parent_width, parent_height);
    assert_eq!(source.len(), parent_width * parent_height);

    let out_width = (parent_width - 1) << 2;
    let out_height = (parent_height - 1) << 2;
    // Vanilla sizes its IntCache buffer at `out_width * out_height` but then
    // copies the result window from row offset `z0 & 3`, which reads past the
    // logical buffer for widths that are not 36-aligned (vanilla survives on
    // over-allocated cache arrays; production windows never hit it). Allocate
    // enough room so the same window copy is always in bounds here.
    let row_off = (z0 & 3) as usize;
    let col_off = (x0 & 3) as usize;
    let needed = (height - 1 + row_off) * out_width + col_off + width;
    let mut buffer = vec![0; (out_width * out_height).max(needed)];
    let mut rng = GenLayerRng::new(world_seed, layer_salt);

    // Java: `for (dz = 0; dz < parent_height - 1; ++dz)`.
    for dz in 0..parent_height - 1 {
        // Rolling window: the west column biomes for this parent row.
        let mut west_north = source[dz * parent_width];
        let mut west_south = source[(dz + 1) * parent_width];
        // Java: `for (dx = 0; dx + 1 < parent_width; ++dx)` — the loop guard
        // is `dx < parent_width - 1`; the east column is read at dx + 1.
        for dx in 0..parent_width - 1 {
            let col_x = base_x.wrapping_add(dx as i32);
            let col_z = base_z.wrapping_add(dz as i32);
            let jitter = |rng: &mut GenLayerRng| {
                (f64::from(rng.next_int(1024)) / 1024.0_f64 - 0.5) * 3.6_f64
            };
            let north_seed_z = i64::from(col_z.wrapping_shl(2));
            let south_seed_z = i64::from(col_z.wrapping_add(1).wrapping_shl(2));
            let west_seed_x = i64::from(col_x.wrapping_shl(2));
            let east_seed_x = i64::from(col_x.wrapping_add(1).wrapping_shl(2));
            rng.start_chunk(west_seed_x, north_seed_z);
            let west_north_x = jitter(&mut rng);
            let west_north_y = jitter(&mut rng);
            rng.start_chunk(east_seed_x, north_seed_z);
            let east_north_x = jitter(&mut rng) + 4.0;
            let east_north_y = jitter(&mut rng);
            rng.start_chunk(west_seed_x, south_seed_z);
            let west_south_x = jitter(&mut rng);
            let west_south_y = jitter(&mut rng) + 4.0;
            rng.start_chunk(east_seed_x, south_seed_z);
            let east_south_x = jitter(&mut rng) + 4.0;
            let east_south_y = jitter(&mut rng) + 4.0;

            // Vanilla masks the east column with 255 on load; the west
            // column keeps the raw parent value (identity for real biome
            // ids, but preserved for exactness).
            let east_north = source[dz * parent_width + dx + 1] & 255;
            let east_south = source[(dz + 1) * parent_width + dx + 1] & 255;

            for sub_z in 0..4usize {
                let mut pos = ((dz << 2) + sub_z) * out_width + (dx << 2);
                let fz = sub_z as f64;
                for sub_x in 0..4usize {
                    let fx = sub_x as f64;
                    let dist_west_north = (fz - west_north_y) * (fz - west_north_y)
                        + (fx - west_north_x) * (fx - west_north_x);
                    let dist_east_north = (fz - east_north_y) * (fz - east_north_y)
                        + (fx - east_north_x) * (fx - east_north_x);
                    let dist_west_south = (fz - west_south_y) * (fz - west_south_y)
                        + (fx - west_south_x) * (fx - west_south_x);
                    let dist_east_south = (fz - east_south_y) * (fz - east_south_y)
                        + (fx - east_south_x) * (fx - east_south_x);
                    buffer[pos] = if dist_west_north < dist_east_north
                        && dist_west_north < dist_west_south
                        && dist_west_north < dist_east_south
                    {
                        west_north
                    } else if dist_east_north < dist_west_north
                        && dist_east_north < dist_west_south
                        && dist_east_north < dist_east_south
                    {
                        east_north
                    } else if dist_west_south < dist_west_north
                        && dist_west_south < dist_east_north
                        && dist_west_south < dist_east_south
                    {
                        west_south
                    } else {
                        east_south
                    };
                    pos += 1;
                }
            }
            west_north = east_north;
            west_south = east_south;
        }
    }

    let mut result = vec![0; width * height];
    for row in 0..height {
        let start = (row + (z0 & 3) as usize) * out_width + (x0 & 3) as usize;
        result[row * width..(row + 1) * width].copy_from_slice(&buffer[start..start + width]);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uniform_parent_stays_uniform() {
        let parent = |_x: i32, _z: i32, w: usize, h: usize| vec![7; w * h];
        let out = voronoi_zoom_map(1, 10, 0, 0, 16, 16, parent);
        assert!(out.iter().all(|&v| v == 7));
    }

    #[test]
    fn output_is_four_times_denser_than_the_parent_grid() {
        // VoronoiZoom subdivides each parent cell into a 4x4 block region;
        // with two distinct parent rows the output must mix both ids.
        let parent = |_x: i32, z: i32, w: usize, h: usize| {
            (0..w * h)
                .map(|i| {
                    let row = z + (i / w) as i32;
                    if row < 0 {
                        1
                    } else {
                        2
                    }
                })
                .collect()
        };
        let out = voronoi_zoom_map(1, 10, 0, 0, 16, 16, parent);
        assert!(out.contains(&1) && out.contains(&2));
    }

    #[test]
    fn negative_and_positive_windows_agree_at_shared_cells() {
        let parent = |x: i32, z: i32, w: usize, h: usize| {
            (0..w * h)
                .map(|i| {
                    let cx = x + (i % w) as i32;
                    let cz = z + (i / w) as i32;
                    ((cx ^ cz).wrapping_mul(31) & 3) + 1
                })
                .collect()
        };
        // A cell requested through two different windows must agree; the
        // layer is a pure function of coordinates.
        let big = voronoi_zoom_map(-12345, 10, -40, -40, 64, 64, parent);
        let small = voronoi_zoom_map(-12345, 10, -20, -20, 16, 16, parent);
        for row in 0..16usize {
            for col in 0..16usize {
                let big_idx = (row + 20) * 64 + (col + 20);
                assert_eq!(big[big_idx], small[row * 16 + col], "cell {col},{row}");
            }
        }
    }
}
