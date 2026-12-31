//! IRW5-c (docs/74): bit-exact port of the 1.7.10 default density terrain
//! shape, jar class `aqz` (RandomLevelSource): the density field builder
//! `a(int, int, int)` plus the 8x8x8-cell fill of `a(int, int, aji[])`,
//! restricted to the DEFAULT world type (the AMPLIFIED branch of the jar is
//! documented but not executed, because `--generator vanilla` worlds are
//! default type). Output cells: [`AIR`], [`STONE`] or [`WATER`]; sea level
//! 63 exactly as the jar hard-codes.
//!
//! Biome parameters (`ahu.am` height variation, `ahu.an` root height) and
//! every case hash in `terrain_goldens_1710.txt` come from the official
//! obfuscated client.jar through `tools/TerrainShapeOracle.java`. The
//! coarse 10x10 biome grid comes from the jar-verified GenLayer port
//! ([`super::genlayer::chunk_coarse_biomes`]).
//!
//! Deliberately NOT wired into chunk generation (IRW4 terrain unchanged);
//! consumed only by the golden tests below.

use super::genlayer::chunk_coarse_biomes;
use super::noise::{JavaRandom, NotchOctaves, SimplexOctaves};

/// Empty cell (jar: `null` in the block array).
pub(crate) const AIR: u8 = 0;
/// Stone (jar: `ajn.b`).
pub(crate) const STONE: u8 = 1;
/// Water (jar: `ajn.j`, density <= 0 below y 63).
pub(crate) const WATER: u8 = 2;

/// `ahu` table entries as raw IEEE-754 bits of (`am`, `an`), dumped by
/// `TerrainShapeOracle` from the jar's private static `ahu.aD`. Ids missing
/// from this table resolve to ocean, exactly like `ahu.d(int)`.
const BIOME_BITS: &[(i32, i32, i32)] = &[
    (0, -1_082_130_432, 1_036_831_949),
    (1, 1_040_187_392, 1_028_443_341),
    (2, 1_040_187_392, 1_028_443_341),
    (3, 1_065_353_216, 1_056_964_608),
    (4, 1_036_831_949, 1_045_220_557),
    (5, 1_045_220_557, 1_045_220_557),
    (6, -1_102_263_091, 1_036_831_949),
    (7, -1_090_519_040, 0),
    (8, 1_036_831_949, 1_045_220_557),
    (9, 1_036_831_949, 1_045_220_557),
    (10, -1_082_130_432, 1_036_831_949),
    (11, -1_090_519_040, 0),
    (12, 1_040_187_392, 1_028_443_341),
    (13, 1_055_286_886, 1_050_253_722),
    (14, 1_045_220_557, 1_050_253_722),
    (15, 0, 1_020_054_733),
    (16, 0, 1_020_054_733),
    (17, 1_055_286_886, 1_050_253_722),
    (18, 1_055_286_886, 1_050_253_722),
    (19, 1_055_286_886, 1_050_253_722),
    (20, 1_061_997_773, 1_050_253_722),
    (21, 1_036_831_949, 1_045_220_557),
    (22, 1_055_286_886, 1_050_253_722),
    (23, 1_036_831_949, 1_045_220_557),
    (24, -1_075_419_546, 1_036_831_949),
    (25, 1_036_831_949, 1_061_997_773),
    (26, 0, 1_020_054_733),
    (27, 1_036_831_949, 1_045_220_557),
    (28, 1_055_286_886, 1_050_253_722),
    (29, 1_036_831_949, 1_045_220_557),
    (30, 1_045_220_557, 1_045_220_557),
    (31, 1_055_286_886, 1_050_253_722),
    (32, 1_045_220_557, 1_045_220_557),
    (33, 1_055_286_886, 1_050_253_722),
    (34, 1_065_353_216, 1_056_964_608),
    (35, 1_040_187_392, 1_028_443_341),
    (36, 1_069_547_520, 1_020_054_733),
    (37, 1_036_831_949, 1_045_220_557),
    (38, 1_069_547_520, 1_020_054_733),
    (39, 1_069_547_520, 1_020_054_733),
    (129, 1_040_187_392, 1_028_443_341),
    (130, 1_046_898_278, 1_048_576_000),
    (131, 1_065_353_216, 1_056_964_608),
    (132, 1_036_831_949, 1_053_609_165),
    (133, 1_050_253_722, 1_053_609_165),
    (134, -1_110_651_699, 1_050_253_722),
    (140, 1_054_448_026, 1_055_286_887),
    (149, 1_045_220_557, 1_053_609_165),
    (151, 1_045_220_557, 1_053_609_165),
    (155, 1_045_220_557, 1_053_609_165),
    (156, 1_057_803_469, 1_056_964_608),
    (157, 1_045_220_557, 1_053_609_165),
    (158, 1_050_253_722, 1_053_609_165),
    (160, 1_045_220_557, 1_045_220_557),
    (161, 1_045_220_557, 1_045_220_557),
    (162, 1_065_353_216, 1_056_964_608),
    (163, 1_052_350_874, 1_067_240_653),
    (164, 1_065_772_646, 1_067_135_796),
    (165, 1_036_831_949, 1_045_220_557),
    (166, 1_055_286_886, 1_050_253_722),
    (167, 1_055_286_886, 1_050_253_722),
];

/// `ahu.d(int)`: table lookup with ocean fallback for unknown ids.
fn biome_params(id: i32) -> (f32, f32) {
    for &(bid, am, an) in BIOME_BITS {
        if bid == id {
            return (f32::from_bits(am as u32), f32::from_bits(an as u32));
        }
    }
    let (_, am, an) = BIOME_BITS[0]; // ocean
    (f32::from_bits(am as u32), f32::from_bits(an as u32))
}

/// `qh.b(double, double, double)`: linear interpolation with the parameter
/// hard-clamped outside `[0, 1]`.
fn qh_b(a: f64, b: f64, p: f64) -> f64 {
    if p < 0.0 {
        a
    } else if p > 1.0 {
        b
    } else {
        a + (b - a) * p
    }
}

/// `qh.c(float)`: `(float) Math.sqrt(double)`.
fn qh_c(x: f32) -> f32 {
    f64::from(x).sqrt() as f32
}

/// The jar `aqz` constructor field `r`: `10 / sqrt(dx^2 + dz^2 + 0.2)` on a
/// 5x5 offset grid, index `(dx + 2) + (dz + 2) * 5`.
fn constructor_weights() -> [f32; 25] {
    let mut r = [0.0_f32; 25];
    for dx in -2..=2 {
        for dz in -2..=2 {
            let value = (dx * dx + dz * dz) as f32 + 0.2_f32;
            r[usize::try_from(dx + 2).unwrap() + usize::try_from(dz + 2).unwrap() * 5] =
                10.0_f32 / qh_c(value);
        }
    }
    r
}

/// Density values `q` (825 = 5x5x33, index `(x5 * 5 + z5) * 33 + y5`) for
/// one chunk, mirroring the private density builder `aqz.a(int, int, int)`.
/// `am`/`an` are the coarse 10x10 biome parameters (`z * 10 + x`).
fn density_field(
    seed: i64,
    chunk_x: i32,
    chunk_z: i32,
    am: &[f32; 100],
    an: &[f32; 100],
) -> [f64; 825] {
    // Constructor RNG order: j(16), k(16), l(8), m=simplex(4), a(10),
    // b(16), c(8). m/a/c are only used by jar features/caves, but must
    // still be constructed so b lands on the right RNG state.
    let mut rng = JavaRandom::new(seed);
    let j = NotchOctaves::new(&mut rng, 16);
    let k = NotchOctaves::new(&mut rng, 16);
    let l = NotchOctaves::new(&mut rng, 8);
    let _m = SimplexOctaves::new(&mut rng, 4);
    let _a = NotchOctaves::new(&mut rng, 10);
    let b = NotchOctaves::new(&mut rng, 16);
    let _c = NotchOctaves::new(&mut rng, 8);

    let x0 = chunk_x.wrapping_mul(4);
    let z0 = chunk_z.wrapping_mul(4);
    let mut g = [0.0_f64; 25];
    b.generate_flat_into(&mut g, x0, z0, 5, 5, 200.0, 200.0);
    let mut d = [0.0_f64; 825];
    l.generate_into(
        &mut d,
        x0,
        0,
        z0,
        5,
        33,
        5,
        8.555_150_000_000_001,
        4.277_575_000_000_001,
        8.555_150_000_000_001,
    );
    let mut e = [0.0_f64; 825];
    j.generate_into(&mut e, x0, 0, z0, 5, 33, 5, 684.412, 684.412, 684.412);
    let mut f = [0.0_f64; 825];
    k.generate_into(&mut f, x0, 0, z0, 5, 33, 5, 684.412, 684.412, 684.412);

    let r = constructor_weights();
    let mut q = [0.0_f64; 825];
    let mut gi = 0_usize;
    let mut qi = 0_usize;
    for x5 in 0..5usize {
        for z5 in 0..5usize {
            let center = (x5 + 2) + (z5 + 2) * 10;
            let mut sum_an = 0.0_f32;
            let mut sum_am = 0.0_f32;
            let mut sum_w = 0.0_f32;
            for dx in -2..=2isize {
                for dz in -2..=2isize {
                    let bx = i32::try_from(x5 as isize + dx + 2).unwrap();
                    let bz = i32::try_from(z5 as isize + dz + 2).unwrap();
                    let bi = usize::try_from(bx + bz * 10).unwrap();
                    let b_am = am[bi];
                    let b_an = an[bi];
                    // Jar AMPLIFIED branch (world type `ahm.e`) is not
                    // reachable here: default worlds only.
                    let mut w = r
                        [usize::try_from(dx + 2).unwrap() + usize::try_from(dz + 2).unwrap() * 5]
                        / (b_am + 2.0_f32);
                    if b_am > am[center] {
                        w /= 2.0_f32;
                    }
                    sum_an += b_an * w;
                    sum_am += b_am * w;
                    sum_w += w;
                }
            }
            let height = sum_an / sum_w * 0.9_f32 + 0.1_f32;
            let variation = (sum_am / sum_w * 4.0_f32 - 1.0_f32) / 8.0_f32;

            let mut curve = g[gi] / 8000.0;
            gi += 1;
            if curve < 0.0 {
                curve = -curve * 0.3;
            }
            curve = curve * 3.0 - 2.0;
            if curve < 0.0 {
                curve /= 2.0;
                if curve < -1.0 {
                    curve = -1.0;
                }
                curve /= 1.4;
                curve /= 2.0;
            } else {
                if curve > 1.0 {
                    curve = 1.0;
                }
                curve /= 8.0;
            }
            let mut height_like = f64::from(variation) + curve * 0.2;
            height_like = height_like * 8.5 / 8.0;
            let offset = 8.5 + height_like * 4.0;
            let height_d = f64::from(height);

            for y in 0..33 {
                let mut depth = f64::from(y) - offset;
                depth = depth * 12.0 * 128.0 / 256.0;
                depth /= height_d;
                if depth < 0.0 {
                    depth *= 4.0;
                }
                let mut density =
                    qh_b(e[qi] / 512.0, f[qi] / 512.0, (d[qi] / 10.0 + 1.0) / 2.0) - depth;
                if y > 29 {
                    let t = f64::from((y - 29) as f32 / 3.0_f32);
                    density = (1.0 - t) * density + (-10.0) * t;
                }
                q[qi] = density;
                qi += 1;
            }
        }
    }
    q
}

/// Full default-world density terrain shape for one chunk: the jar
/// `aqz.a(int, int, aji[])` entry point, index `(x << 12) | (z << 8) | y`.
#[allow(unused_assignments)] // the jar's final-iteration interpolant increments are dead too
pub(crate) fn terrain_shape(seed: i64, chunk_x: i32, chunk_z: i32) -> [u8; 65_536] {
    let coarse = chunk_coarse_biomes(seed, chunk_x, chunk_z);
    let mut am = [0.0_f32; 100];
    let mut an = [0.0_f32; 100];
    for (i, &id) in coarse.iter().enumerate() {
        let (a, n) = biome_params(id);
        am[i] = a;
        an[i] = n;
    }
    let q = density_field(seed, chunk_x, chunk_z, &am, &an);

    let mut blocks = [AIR; 65_536];
    for x5 in 0..4 {
        let row_a = x5 * 5;
        let row_b = (x5 + 1) * 5;
        for z5 in 0..4 {
            let i_00 = (row_a + z5) * 33;
            let i_10 = (row_a + z5 + 1) * 33;
            let i_01 = (row_b + z5) * 33;
            let i_11 = (row_b + z5 + 1) * 33;
            for y5 in 0..32 {
                let mut d00 = q[i_00 + y5];
                let mut d10 = q[i_10 + y5];
                let mut d01 = q[i_01 + y5];
                let mut d11 = q[i_11 + y5];
                let s00 = (q[i_00 + y5 + 1] - d00) * 0.125;
                let s10 = (q[i_10 + y5 + 1] - d10) * 0.125;
                let s01 = (q[i_01 + y5 + 1] - d01) * 0.125;
                let s11 = (q[i_11 + y5 + 1] - d11) * 0.125;
                for ky in 0..8 {
                    let y = y5 * 8 + ky;
                    let mut v_a = d00;
                    let mut v_b = d10;
                    let step_a = (d01 - d00) * 0.25;
                    let step_b = (d11 - d10) * 0.25;
                    for kx in 0..4 {
                        // `((kx + x5*4) << 12) | ((z5*4) << 8) | y` minus
                        // the 256 pre-decrement of the jar fill loop.
                        let mut idx = (((kx + x5 * 4) << 12) | ((z5 * 4) << 8) | y) as isize - 256;
                        // Repeated addition exactly as the jar: the first
                        // cell value is `(v_a - step) + step`, recomputed.
                        let mut value = v_a;
                        let step = (v_b - v_a) * 0.25;
                        value -= step;
                        for _kz in 0..4 {
                            value += step;
                            idx += 256;
                            blocks[idx as usize] = if value > 0.0 {
                                STONE
                            } else if y < 63 {
                                WATER
                            } else {
                                AIR
                            };
                        }
                        v_a += step_a;
                        v_b += step_b;
                    }
                    // The jar advances the four corner interpolants at the
                    // end of each ky iteration; that is the y interpolation.
                    d00 += s00;
                    d10 += s10;
                    d01 += s01;
                    d11 += s11;
                }
            }
        }
    }
    blocks
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOLDEN: &str = include_str!("terrain_goldens_1710.txt");

    fn classify(blocks: &[u8; 65_536]) -> String {
        blocks
            .iter()
            .map(|&c| match c {
                STONE => 'S',
                WATER => 'W',
                _ => '.',
            })
            .collect()
    }

    fn rle(s: &str) -> String {
        let mut out = String::new();
        let mut chars = s.chars();
        if let Some(first) = chars.next() {
            let mut cur = first;
            let mut run = 1_usize;
            for c in chars {
                if c == cur {
                    run += 1;
                } else {
                    if !out.is_empty() {
                        out.push(' ');
                    }
                    out.push(cur);
                    out.push('*');
                    out.push_str(&run.to_string());
                    cur = c;
                    run = 1;
                }
            }
            if !out.is_empty() {
                out.push(' ');
            }
            out.push(cur);
            out.push('*');
            out.push_str(&run.to_string());
        }
        out
    }

    #[test]
    fn biome_table_matches_jar_dump() {
        let mut dumped = 0_usize;
        for line in GOLDEN.lines() {
            let mut it = line.split_whitespace();
            if it.next() != Some("BIOME") {
                continue;
            }
            let id: i32 = it.next().unwrap().parse().unwrap();
            let am: i32 = it.next().unwrap().parse().unwrap();
            let an: i32 = it.next().unwrap().parse().unwrap();
            let (got_am, got_an) = biome_params(id);
            assert_eq!(
                (got_am.to_bits() as i32, got_an.to_bits() as i32),
                (am, an),
                "biome {id} parameter bits differ from the jar dump"
            );
            dumped += 1;
        }
        assert_eq!(dumped, BIOME_BITS.len());
    }

    #[test]
    fn terrain_md5_matches_jar() {
        let mut cases = 0_usize;
        for line in GOLDEN.lines() {
            let mut it = line.split_whitespace();
            if it.next() != Some("MD5") {
                continue;
            }
            let seed: i64 = it.next().unwrap().parse().unwrap();
            let cx: i32 = it.next().unwrap().parse().unwrap();
            let cz: i32 = it.next().unwrap().parse().unwrap();
            let want = it.next().unwrap();
            let got = md5::compute(classify(&terrain_shape(seed, cx, cz)).as_bytes());
            assert_eq!(
                format!("{got:x}"),
                want,
                "md5 mismatch for seed={seed} chunk={cx},{cz}"
            );
            cases += 1;
        }
        assert_eq!(cases, 48);
    }

    #[test]
    fn terrain_rle_matches_jar() {
        let mut cases = 0_usize;
        for line in GOLDEN.lines() {
            let mut it = line.split_whitespace();
            if it.next() != Some("RLE") {
                continue;
            }
            let seed: i64 = it.next().unwrap().parse().unwrap();
            let cx: i32 = it.next().unwrap().parse().unwrap();
            let cz: i32 = it.next().unwrap().parse().unwrap();
            let want: String = it.collect::<Vec<_>>().join(" ");
            let got = rle(&classify(&terrain_shape(seed, cx, cz)));
            assert_eq!(got, want, "rle mismatch for seed={seed} chunk={cx},{cz}");
            cases += 1;
        }
        assert_eq!(cases, 3);
    }
}
