//! A05 (IRW5-c3, docs/76): jar-verified 1.7.10 overworld cave and ravine
//! passes (`aqw.MapGenCaves` / `aqs.MapGenRavine` as driven by
//! `aqz.RandomLevelSource`). Not wired into IRW4 generation; unit-tested
//! against goldens produced by `tools/TerrainCaveOracle.java` running the
//! jar's own `aqz` fill + surface + cave + ravine sequence.
//!
//! The passes mutate a real-block-id chunk array (`surface_pass` output) in
//! place. All float arithmetic follows the jar bytecode literally (f32
//! drift chain, `qh` sine-table lookups, double accumulation order), so the
//! carving is bit-exact, not an approximation.
#![allow(
    clippy::approx_constant,
    clippy::neg_cmp_op_on_partial_ord,
    reason = "jar bytecode uses the f32 literal 3.1415927f and the NaN-exposing \
              `!(a <= b)` gate form verbatim; both are load-bearing for bit-exactness"
)]

use std::sync::OnceLock;

use super::genlayer::chunk_biome_grid;
use super::noise::JavaRandom;
use super::surface::biome_top_block;

// Block ids used by the two passes (jar `ajn` constants).
const AIR: u8 = 0;
const STONE: u8 = 1;
const GRASS: u8 = 2;
const DIRT: u8 = 3;
const FLOWING_WATER: u8 = 8;
const WATER: u8 = 9;
const FLOWING_LAVA: u8 = 10;
const LAVA: u8 = 11;

/// `qh.a`, the jar's 65536-entry sine table:
/// `(float) Math.sin(i * PI * 2 / 65536)`. `sintable_matches_jar` checks all
/// entries against the bits dumped from the jar.
fn sine_table() -> &'static [f32; 65_536] {
    static TABLE: OnceLock<[f32; 65_536]> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut table = [0_f32; 65_536];
        for (i, cell) in table.iter_mut().enumerate() {
            *cell = (i as f64 * std::f64::consts::PI * 2.0 / 65_536.0).sin() as f32;
        }
        table
    })
}

/// `qh.a(float)`: `SIN[(int)(f * 10430.378f) & 65535]`. The `f32 as i32`
/// cast saturates and maps NaN to zero exactly like the JVM `f2i`.
fn qh_sin(f: f32) -> f32 {
    sine_table()[(f * 10_430.378_f32) as i32 as usize & 0xFFFF]
}

/// `qh.b(float)`: the same table at a quarter-turn offset, added after the
/// scale multiply exactly as the bytecode does.
fn qh_cos(f: f32) -> f32 {
    sine_table()[((f * 10_430.378_f32) + 16_384.0_f32) as i32 as usize & 0xFFFF]
}

/// `qh.c(double)`: floor toward negative infinity with the saturating
/// Java `d2i` cast (NaN becomes zero).
fn floor_int(value: f64) -> i32 {
    let mut result = value as i32;
    if (result as f64) > value {
        result = result.wrapping_sub(1);
    }
    result
}

/// The cave pass: `aqz` field `t` (`aqw`) over a surfaced chunk. `seed` is
/// the world seed (`ahb.H()`); writes stay inside this chunk because the
/// jar clamps the carve box to `[0,16)` locals.
pub(crate) fn cave_pass(seed: i64, chunk_x: i32, chunk_z: i32, blocks: &mut [u8; 65_536]) {
    let grid = chunk_biome_grid(seed, chunk_x, chunk_z);
    // `aqx.a`: `this.b.setSeed(world.H())`, then two longs scramble the
    // neighbor-column seeds.
    let mut rand = JavaRandom::new(seed);
    let l1 = rand.next_long();
    let l2 = rand.next_long();
    // The `for (int l = x - 8; !(l > x + 8); l++)` bounds wrap at the
    // extremes, which skips the whole neighbor sweep there while still
    // consuming the two longs above.
    let start_x = chunk_x.wrapping_sub(8);
    let end_x = chunk_x.wrapping_add(8);
    let start_z = chunk_z.wrapping_sub(8);
    let end_z = chunk_z.wrapping_add(8);
    let mut nx = start_x;
    while nx <= end_x {
        let mut nz = start_z;
        while nz <= end_z {
            let j = i64::from(nx).wrapping_mul(l1);
            let k = i64::from(nz).wrapping_mul(l2);
            let mut neighbor_rand = JavaRandom::new(j ^ k ^ seed);
            cave_driver(&mut neighbor_rand, nx, nz, chunk_x, chunk_z, blocks, &grid);
            nz = nz.wrapping_add(1);
        }
        nx = nx.wrapping_add(1);
    }
}

/// The ravine pass: `aqz` field `y` (`aqs`), same neighbor sweep.
pub(crate) fn ravine_pass(seed: i64, chunk_x: i32, chunk_z: i32, blocks: &mut [u8; 65_536]) {
    let grid = chunk_biome_grid(seed, chunk_x, chunk_z);
    let mut rand = JavaRandom::new(seed);
    let l1 = rand.next_long();
    let l2 = rand.next_long();
    let start_x = chunk_x.wrapping_sub(8);
    let end_x = chunk_x.wrapping_add(8);
    let start_z = chunk_z.wrapping_sub(8);
    let end_z = chunk_z.wrapping_add(8);
    let mut nx = start_x;
    while nx <= end_x {
        let mut nz = start_z;
        while nz <= end_z {
            let j = i64::from(nx).wrapping_mul(l1);
            let k = i64::from(nz).wrapping_mul(l2);
            let mut neighbor_rand = JavaRandom::new(j ^ k ^ seed);
            ravine_driver(&mut neighbor_rand, nx, nz, chunk_x, chunk_z, blocks, &grid);
            nz = nz.wrapping_add(1);
        }
        nx = nx.wrapping_add(1);
    }
}

/// `aqw.a(ahb, int, int, int, int, aji[])`: per neighbor column,
/// `nextInt(nextInt(nextInt(15)+1)+1)` tunnels gated by `nextInt(7)`, each
/// start possibly opening one room first.
#[allow(clippy::too_many_arguments)]
fn cave_driver(
    rand: &mut JavaRandom,
    from_x: i32,
    from_z: i32,
    target_x: i32,
    target_z: i32,
    blocks: &mut [u8; 65_536],
    grid: &[u8; 256],
) {
    let inner = rand.next_int_bounded(15);
    let middle = rand.next_int_bounded(inner + 1);
    let mut count = rand.next_int_bounded(middle + 1);
    if rand.next_int_bounded(7) != 0 {
        count = 0;
    }
    for _ in 0..count {
        let start_x = f64::from(
            from_x
                .wrapping_mul(16)
                .wrapping_add(rand.next_int_bounded(16)),
        );
        let depth = rand.next_int_bounded(120);
        let start_y = f64::from(rand.next_int_bounded(depth + 8));
        let start_z = f64::from(
            from_z
                .wrapping_mul(16)
                .wrapping_add(rand.next_int_bounded(16)),
        );
        let mut tunnels = 1;
        if rand.next_int_bounded(4) == 0 {
            // `aqw.a(JII[Laji;DDD)` room: random size, no direction,
            // step/length -1, half height scale.
            let room_seed = rand.next_long();
            let room_size = 1.0_f32 + rand.next_float() * 6.0;
            cave_tunnel(
                room_seed, target_x, target_z, blocks, start_x, start_y, start_z, room_size,
                0.0_f32, 0.0_f32, -1, -1, 0.5, grid,
            );
            tunnels += rand.next_int_bounded(4);
        }
        for _ in 0..tunnels {
            let yaw = rand.next_float() * 3.141_592_7_f32 * 2.0;
            let pitch = (rand.next_float() - 0.5) * 2.0 / 8.0;
            let mut size = rand.next_float() * 2.0 + rand.next_float();
            if rand.next_int_bounded(10) == 0 {
                size *= rand.next_float() * rand.next_float() * 3.0 + 1.0;
            }
            let tunnel_seed = rand.next_long();
            cave_tunnel(
                tunnel_seed,
                target_x,
                target_z,
                blocks,
                start_x,
                start_y,
                start_z,
                size,
                yaw,
                pitch,
                0,
                0,
                1.0,
                grid,
            );
        }
    }
}

/// `aqs.a(ahb, int, int, int, int, aji[])`: 2% chance of one ravine tunnel
/// (the `b < 1` loop), `heightScale` 3.0 and doubled size.
#[allow(clippy::too_many_arguments)]
fn ravine_driver(
    rand: &mut JavaRandom,
    from_x: i32,
    from_z: i32,
    target_x: i32,
    target_z: i32,
    blocks: &mut [u8; 65_536],
    grid: &[u8; 256],
) {
    if rand.next_int_bounded(50) != 0 {
        return;
    }
    let start_x = f64::from(
        from_x
            .wrapping_mul(16)
            .wrapping_add(rand.next_int_bounded(16)),
    );
    let depth = rand.next_int_bounded(40);
    let start_y = f64::from(rand.next_int_bounded(depth + 8) + 20);
    let start_z = f64::from(
        from_z
            .wrapping_mul(16)
            .wrapping_add(rand.next_int_bounded(16)),
    );
    let yaw = rand.next_float() * 3.141_592_7_f32 * 2.0;
    let pitch = (rand.next_float() - 0.5) * 2.0 / 8.0;
    let size = (rand.next_float() * 2.0 + rand.next_float()) * 2.0;
    let tunnel_seed = rand.next_long();
    ravine_tunnel(
        tunnel_seed,
        target_x,
        target_z,
        blocks,
        start_x,
        start_y,
        start_z,
        size,
        yaw,
        pitch,
        0,
        0,
        3.0,
        grid,
    );
}

/// `aqw.a(JII[Laji;DDDFFFIID)`: the carving walk. `p_x`/`p_z` are the
/// target chunk coordinates (the walk culls and boxes against the target
/// chunk center while the start may lie in a neighbor column).
#[allow(clippy::too_many_arguments)]
fn cave_tunnel(
    seed: i64,
    p_x: i32,
    p_z: i32,
    blocks: &mut [u8; 65_536],
    mut x: f64,
    mut y: f64,
    mut z: f64,
    size: f32,
    mut yaw: f32,
    mut pitch: f32,
    mut step: i32,
    mut length: i32,
    height_scale: f64,
    grid: &[u8; 256],
) {
    let center_x = f64::from(p_x.wrapping_mul(16).wrapping_add(8));
    let center_z = f64::from(p_z.wrapping_mul(16).wrapping_add(8));
    let mut yaw_drift = 0.0_f32;
    let mut pitch_drift = 0.0_f32;
    let mut rand = JavaRandom::new(seed);
    if length <= 0 {
        let span = 8 * 16 - 16;
        length = span - rand.next_int_bounded(span / 4);
    }
    let mut flag = 0;
    if step == -1 {
        step = length / 2;
        flag = 1;
    }
    let branch_at = rand.next_int_bounded(length / 2) + length / 4;
    let solid = rand.next_int_bounded(6) == 0;

    while step < length {
        let radius =
            1.5 + f64::from(qh_sin(step as f32 * 3.141_592_7_f32 / length as f32) * size * 1.0);
        let radius_y = radius * height_scale;
        let cos_pitch = qh_cos(pitch);
        let sin_pitch = qh_sin(pitch);
        x += f64::from(qh_cos(yaw) * cos_pitch);
        y += f64::from(sin_pitch);
        z += f64::from(qh_sin(yaw) * cos_pitch);
        if solid {
            pitch *= 0.92;
        } else {
            pitch *= 0.7;
        }
        pitch += pitch_drift * 0.1;
        yaw += yaw_drift * 0.1;
        pitch_drift *= 0.9;
        yaw_drift *= 0.75;
        pitch_drift += (rand.next_float() - rand.next_float()) * rand.next_float() * 2.0;
        yaw_drift += (rand.next_float() - rand.next_float()) * rand.next_float() * 4.0;

        if flag == 0 && step == branch_at && size > 1.0 && length > 0 {
            let child_seed_a = rand.next_long();
            let child_size_a = rand.next_float() * 0.5 + 0.5;
            cave_tunnel(
                child_seed_a,
                p_x,
                p_z,
                blocks,
                x,
                y,
                z,
                child_size_a,
                yaw - 1.570_796_4_f32,
                pitch / 3.0,
                step,
                length,
                1.0,
                grid,
            );
            let child_seed_b = rand.next_long();
            let child_size_b = rand.next_float() * 0.5 + 0.5;
            cave_tunnel(
                child_seed_b,
                p_x,
                p_z,
                blocks,
                x,
                y,
                z,
                child_size_b,
                yaw + 1.570_796_4_f32,
                pitch / 3.0,
                step,
                length,
                1.0,
                grid,
            );
            return;
        }
        if flag == 0 && rand.next_int_bounded(4) == 0 {
            step += 1;
            continue;
        }

        let d_x = x - center_x;
        let d_z = z - center_z;
        let remaining = f64::from(length - step);
        let reach = f64::from(size + 2.0 + 16.0);
        if d_x * d_x + d_z * d_z - remaining * remaining > reach * reach {
            return;
        }
        if x < center_x - 16.0 - 2.0 * radius
            || z < center_z - 16.0 - 2.0 * radius
            || x > center_x + 16.0 + 2.0 * radius
            || z > center_z + 16.0 + 2.0 * radius
        {
            step += 1;
            continue;
        }

        let mut min_x = floor_int(x - radius)
            .wrapping_sub(p_x.wrapping_mul(16))
            .wrapping_sub(1);
        let mut max_x = floor_int(x + radius)
            .wrapping_sub(p_x.wrapping_mul(16))
            .wrapping_add(1);
        let mut min_y = floor_int(y - radius_y) - 1;
        let mut max_y = floor_int(y + radius_y) + 1;
        let mut min_z = floor_int(z - radius)
            .wrapping_sub(p_z.wrapping_mul(16))
            .wrapping_sub(1);
        let mut max_z = floor_int(z + radius)
            .wrapping_sub(p_z.wrapping_mul(16))
            .wrapping_add(1);
        if min_x < 0 {
            min_x = 0;
        }
        if max_x > 16 {
            max_x = 16;
        }
        if min_y < 1 {
            min_y = 1;
        }
        if max_y > 248 {
            max_y = 248;
        }
        if min_z < 0 {
            min_z = 0;
        }
        if max_z > 16 {
            max_z = 16;
        }

        if water_in_box(blocks, min_x, max_x, min_y, max_y, min_z, max_z) {
            step += 1;
            continue;
        }

        let mut lx = min_x;
        while lx < max_x {
            let d_fx = (f64::from(lx.wrapping_add(p_x.wrapping_mul(16))) + 0.5 - x) / radius;
            let mut lz = min_z;
            while lz < max_z {
                let d_fz = (f64::from(lz.wrapping_add(p_z.wrapping_mul(16))) + 0.5 - z) / radius;
                let mut idx = ((lx * 16 + lz) * 256 + max_y) as usize;
                let mut grass = false;
                if d_fx * d_fx + d_fz * d_fz < 1.0 {
                    let mut carve_y = max_y - 1;
                    while carve_y >= min_y {
                        let d_fy = (f64::from(carve_y) + 0.5 - y) / radius_y;
                        if !(d_fy <= -0.7) && d_fx * d_fx + d_fy * d_fy + d_fz * d_fz < 1.0 {
                            let id = blocks[idx];
                            if id == GRASS {
                                grass = true;
                            }
                            if id == STONE || id == DIRT || id == GRASS {
                                if carve_y < 10 {
                                    blocks[idx] = LAVA;
                                } else {
                                    blocks[idx] = AIR;
                                    if grass && blocks[idx - 1] == DIRT {
                                        let biome = grid[(lx * 16 + lz) as usize];
                                        blocks[idx - 1] = biome_top_block(biome);
                                    }
                                }
                            }
                        }
                        carve_y -= 1;
                        idx -= 1;
                    }
                }
                lz += 1;
            }
            lx += 1;
        }
        // The jar exits the walk after one full carve box when the
        // mid-start flag is set.
        if flag != 0 {
            return;
        }
        step += 1;
    }
}

/// `aqs.a(JII[Laji;DDDFFFIID)`: the ravine walk. Same shape as
/// `cave_tunnel` plus the per-y width table, tighter drift, and flowing
/// lava below y 10.
#[allow(clippy::too_many_arguments)]
fn ravine_tunnel(
    seed: i64,
    p_x: i32,
    p_z: i32,
    blocks: &mut [u8; 65_536],
    mut x: f64,
    mut y: f64,
    mut z: f64,
    size: f32,
    mut yaw: f32,
    mut pitch: f32,
    mut step: i32,
    mut length: i32,
    height_scale: f64,
    grid: &[u8; 256],
) {
    let center_x = f64::from(p_x.wrapping_mul(16).wrapping_add(8));
    let center_z = f64::from(p_z.wrapping_mul(16).wrapping_add(8));
    let mut yaw_drift = 0.0_f32;
    let mut pitch_drift = 0.0_f32;
    let mut rand = JavaRandom::new(seed);
    if length <= 0 {
        let span = 8 * 16 - 16;
        length = span - rand.next_int_bounded(span / 4);
    }
    let mut flag = 0;
    if step == -1 {
        step = length / 2;
        flag = 1;
    }
    // The width table is regenerated by every walk from its own stream.
    let mut widths = [1.0_f32; 256];
    let mut width = 1.0_f32;
    for (i, cell) in widths.iter_mut().enumerate() {
        if i == 0 || rand.next_int_bounded(3) == 0 {
            width = 1.0_f32 + rand.next_float() * rand.next_float() * 1.0;
        }
        *cell = width * width;
    }

    while step < length {
        let mut radius =
            1.5 + f64::from(qh_sin(step as f32 * 3.141_592_7_f32 / length as f32) * size * 1.0);
        let mut radius_y = radius * height_scale;
        radius *= f64::from(rand.next_float()) * 0.25 + 0.75;
        radius_y *= f64::from(rand.next_float()) * 0.25 + 0.75;
        let cos_pitch = qh_cos(pitch);
        let sin_pitch = qh_sin(pitch);
        x += f64::from(qh_cos(yaw) * cos_pitch);
        y += f64::from(sin_pitch);
        z += f64::from(qh_sin(yaw) * cos_pitch);
        pitch *= 0.7;
        pitch += pitch_drift * 0.05;
        yaw += yaw_drift * 0.05;
        pitch_drift *= 0.8;
        yaw_drift *= 0.5;
        pitch_drift += (rand.next_float() - rand.next_float()) * rand.next_float() * 2.0;
        yaw_drift += (rand.next_float() - rand.next_float()) * rand.next_float() * 4.0;

        if flag == 0 && rand.next_int_bounded(4) == 0 {
            step += 1;
            continue;
        }

        let d_x = x - center_x;
        let d_z = z - center_z;
        let remaining = f64::from(length - step);
        let reach = f64::from(size + 2.0 + 16.0);
        if d_x * d_x + d_z * d_z - remaining * remaining > reach * reach {
            return;
        }
        if x < center_x - 16.0 - 2.0 * radius
            || z < center_z - 16.0 - 2.0 * radius
            || x > center_x + 16.0 + 2.0 * radius
            || z > center_z + 16.0 + 2.0 * radius
        {
            step += 1;
            continue;
        }

        let mut min_x = floor_int(x - radius)
            .wrapping_sub(p_x.wrapping_mul(16))
            .wrapping_sub(1);
        let mut max_x = floor_int(x + radius)
            .wrapping_sub(p_x.wrapping_mul(16))
            .wrapping_add(1);
        let mut min_y = floor_int(y - radius_y) - 1;
        let mut max_y = floor_int(y + radius_y) + 1;
        let mut min_z = floor_int(z - radius)
            .wrapping_sub(p_z.wrapping_mul(16))
            .wrapping_sub(1);
        let mut max_z = floor_int(z + radius)
            .wrapping_sub(p_z.wrapping_mul(16))
            .wrapping_add(1);
        if min_x < 0 {
            min_x = 0;
        }
        if max_x > 16 {
            max_x = 16;
        }
        if min_y < 1 {
            min_y = 1;
        }
        if max_y > 248 {
            max_y = 248;
        }
        if min_z < 0 {
            min_z = 0;
        }
        if max_z > 16 {
            max_z = 16;
        }

        if water_in_box(blocks, min_x, max_x, min_y, max_y, min_z, max_z) {
            step += 1;
            continue;
        }

        let mut lx = min_x;
        while lx < max_x {
            let d_fx = (f64::from(lx.wrapping_add(p_x.wrapping_mul(16))) + 0.5 - x) / radius;
            let mut lz = min_z;
            while lz < max_z {
                let d_fz = (f64::from(lz.wrapping_add(p_z.wrapping_mul(16))) + 0.5 - z) / radius;
                let mut idx = ((lx * 16 + lz) * 256 + max_y) as usize;
                let mut grass = false;
                if d_fx * d_fx + d_fz * d_fz < 1.0 {
                    let mut carve_y = max_y - 1;
                    while carve_y >= min_y {
                        let d_fy = (f64::from(carve_y) + 0.5 - y) / radius_y;
                        if (d_fx * d_fx + d_fz * d_fz) * f64::from(widths[carve_y as usize])
                            + d_fy * d_fy / 6.0
                            < 1.0
                        {
                            let id = blocks[idx];
                            if id == GRASS {
                                grass = true;
                            }
                            if id == STONE || id == DIRT || id == GRASS {
                                if carve_y < 10 {
                                    blocks[idx] = FLOWING_LAVA;
                                } else {
                                    blocks[idx] = AIR;
                                    if grass && blocks[idx - 1] == DIRT {
                                        let biome = grid[(lx * 16 + lz) as usize];
                                        blocks[idx - 1] = biome_top_block(biome);
                                    }
                                }
                            }
                        }
                        carve_y -= 1;
                        idx -= 1;
                    }
                }
                lz += 1;
            }
            lx += 1;
        }
        if flag != 0 {
            return;
        }
        step += 1;
    }
}

/// The shared pre-carve water scan: any still or flowing water found in
/// the column scan aborts carving for this walk step. Edge columns scan
/// every y from `max_y + 1` down; interior columns jump straight to
/// `min_y - 1` after their first cell, exactly as the jar does.
fn water_in_box(
    blocks: &[u8; 65_536],
    min_x: i32,
    max_x: i32,
    min_y: i32,
    max_y: i32,
    min_z: i32,
    max_z: i32,
) -> bool {
    let mut lx = min_x;
    while lx < max_x {
        let mut lz = min_z;
        while lz < max_z {
            let mut scan_y = max_y + 1;
            loop {
                if scan_y < min_y - 1 {
                    break;
                }
                let id = blocks[((lx * 16 + lz) * 256 + scan_y) as usize];
                if id == WATER || id == FLOWING_WATER {
                    return true;
                }
                if scan_y == min_y - 1 {
                    break;
                }
                let on_edge = lx == min_x || lx == max_x - 1 || lz == min_z || lz == max_z - 1;
                scan_y = if on_edge { scan_y - 1 } else { min_y - 1 };
            }
            lz += 1;
        }
        lx += 1;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worldgen::surface::surface_pass;

    const GOLDEN: &str = include_str!("caves_goldens_1710.txt");

    fn interleaved_md5(blocks: &[u8; 65_536], metas: &[u8; 65_536]) -> String {
        let mut buf = [0_u8; 131_072];
        for (i, (b, m)) in blocks.iter().zip(metas.iter()).enumerate() {
            buf[2 * i] = *b;
            buf[2 * i + 1] = *m;
        }
        format!("{:x}", md5::compute(buf))
    }

    /// The oracle's `diff(a, b, lava)` cell counts.
    fn diff(a: &[u8; 65_536], b: &[u8; 65_536], lava: u8) -> (u32, u32, u32) {
        let (mut air, mut lava_count, mut top) = (0_u32, 0_u32, 0_u32);
        for (x, y) in a.iter().zip(b.iter()) {
            if x == y {
                continue;
            }
            if *y == AIR {
                air += 1;
            } else if *y == lava {
                lava_count += 1;
            } else if *x == DIRT {
                top += 1;
            }
        }
        (air, lava_count, top)
    }

    fn diff_cells(a: &[u8; 65_536], b: &[u8; 65_536]) -> u32 {
        u32::try_from(a.iter().zip(b.iter()).filter(|(x, y)| x != y).count()).unwrap()
    }

    #[test]
    fn sintable_matches_jar() {
        let line = GOLDEN
            .lines()
            .find(|l| l.starts_with("SINTABLE "))
            .expect("SINTABLE line");
        let computed: String = sine_table()
            .iter()
            .map(|v| format!("{:08x}", v.to_bits()))
            .collect();
        assert_eq!(&line["SINTABLE ".len()..], computed);
    }

    #[test]
    fn cave_ravine_md5_matches_jar() {
        let mut cases = 0_usize;
        let mut expected: std::collections::HashMap<(i64, i32, i32), (String, String)> =
            std::collections::HashMap::new();
        for line in GOLDEN.lines() {
            let mut it = line.split_whitespace();
            let (Some(tag), Some(seed), Some(cx), Some(cz), Some(md5)) =
                (it.next(), it.next(), it.next(), it.next(), it.next())
            else {
                continue;
            };
            if tag != "CAVE" && tag != "RAVINE" {
                continue;
            }
            let key = (
                seed.parse().unwrap(),
                cx.parse().unwrap(),
                cz.parse().unwrap(),
            );
            let entry = expected
                .entry(key)
                .or_insert_with(|| (String::new(), String::new()));
            if tag == "CAVE" {
                entry.0 = md5.to_string();
            } else {
                entry.1 = md5.to_string();
            }
        }
        for ((seed, cx, cz), (cave_md5, ravine_md5)) in &expected {
            let (mut blocks, metas) = surface_pass(*seed, *cx, *cz);
            cave_pass(*seed, *cx, *cz, &mut blocks);
            assert_eq!(
                interleaved_md5(&blocks, &metas),
                *cave_md5,
                "cave md5 seed={seed} chunk={cx},{cz}"
            );
            ravine_pass(*seed, *cx, *cz, &mut blocks);
            assert_eq!(
                interleaved_md5(&blocks, &metas),
                *ravine_md5,
                "ravine md5 seed={seed} chunk={cx},{cz}"
            );
            cases += 1;
        }
        assert_eq!(cases, 76, "cases in the golden");
    }

    #[test]
    fn cave_meta_counts_match_jar() {
        let mut cases = 0_usize;
        for line in GOLDEN.lines() {
            let mut it = line.split_whitespace();
            if it.next() != Some("CAVEMETA") {
                continue;
            }
            let seed: i64 = it.next().unwrap().parse().unwrap();
            let cx: i32 = it.next().unwrap().parse().unwrap();
            let cz: i32 = it.next().unwrap().parse().unwrap();
            let mut want = [0_u64; 9];
            for cell in &mut want {
                *cell = it.next().unwrap().parse().unwrap();
            }

            let (base_blocks, _metas) = surface_pass(seed, cx, cz);
            let mut blocks = base_blocks;
            cave_pass(seed, cx, cz, &mut blocks);
            let after_caves = blocks;
            ravine_pass(seed, cx, cz, &mut blocks);

            let cave = diff(&base_blocks, &after_caves, LAVA);
            let ravine = diff(&after_caves, &blocks, FLOWING_LAVA);

            let mut no_water = base_blocks;
            let mut water_cells = 0_u64;
            for cell in &mut no_water {
                if *cell == WATER || *cell == FLOWING_WATER {
                    water_cells += 1;
                    *cell = STONE;
                }
            }
            let mut no_water_caves = no_water;
            cave_pass(seed, cx, cz, &mut no_water_caves);
            let mut no_water_ravines = no_water_caves;
            ravine_pass(seed, cx, cz, &mut no_water_ravines);

            let abort_cave = u64::from(diff_cells(&after_caves, &no_water_caves));
            let abort_ravine = u64::from(diff_cells(&blocks, &no_water_ravines));

            let got = [
                u64::from(cave.0),
                u64::from(cave.1),
                u64::from(cave.2),
                u64::from(ravine.0),
                u64::from(ravine.1),
                u64::from(ravine.2),
                water_cells,
                abort_cave,
                abort_ravine,
            ];
            assert_eq!(got, want, "CAVEMETA seed={seed} chunk={cx},{cz}");
            cases += 1;
        }
        assert_eq!(cases, 76, "CAVEMETA lines");
    }

    #[test]
    fn summary_features_present_in_golden() {
        let line = GOLDEN
            .lines()
            .find(|l| l.starts_with("SUMMARY "))
            .expect("SUMMARY line");
        let values: Vec<u64> = line
            .split_whitespace()
            .skip(1)
            .map(|v| v.parse().unwrap())
            .collect();
        let labels = [
            "caveAir",
            "caveLava",
            "caveTop",
            "ravineAir",
            "ravineLava",
            "ravineTop",
            "casesRavine",
            "casesAbort",
        ];
        assert_eq!(values.len(), labels.len());
        for (label, value) in labels.iter().zip(&values) {
            assert!(*value > 0, "golden feature {label} must be exercised");
        }
    }
}
