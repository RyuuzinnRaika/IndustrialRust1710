//! Default overworld surface pass, ported from the 1.7.10 client jar.
//!
//! This is the second generator stage: `aqz.RandomLevelSource.a(int, int,
//! aji[], byte[], ahu[])` applied on top of the terrain fill
//! ([`super::terrain::terrain_shape`]). For each of the 256 columns the jar
//! reads a biome instance from the chunk biome grid, reads the ground
//! depth noise from the generator's `m` simplex field (`SimplexOctaves`,
//! 4 octaves, amplitude 0.5), and runs the biome's surface method:
//!
//! * `ahu.b` — the generic base pass (bedrock lottery, soil band, water or
//!   ice fill, sand-to-sandstone streaks),
//! * `aid` — extreme-hills variant (gravel/stone overrides, three variants),
//! * `aiw` — cold-shore variant (coarse dirt meta 2 / dirt meta 1),
//! * `ait` — savanna-edge variant,
//! * `aiv` — swamp (extra water/lily scan, then the base pass),
//! * `ail` — mesa plateau (lazy band table, plateau fill, hardened clay
//!   bands),
//! * `ain` — mutant biome: delegates to the wrapped parent instance.
//!
//! The port is byte-exact against the official jar (see the goldens) but is
//! deliberately not wired into the IRW4 generation path yet.
//!
//! Jar layout note: every surface method indexes the chunk array as
//! `((z & 15) * 16 + (x & 15)) * 256 + y` and the entry loop indexes the
//! biome grid and depth noise as `[j + i * 16]` with `x = cx * 16 + i`,
//! `z = cz * 16 + j`. Those expressions are copied verbatim from the
//! bytecode, including the axis permutation, because the goldens hash the
//! raw jar array bytes; `terrain_shape` and `chunk_biome_grid` already
//! return the raw jar arrays bit-for-bit.

use super::genlayer::chunk_biome_grid;
use super::noise::{JavaRandom, NotchOctaves, SimplexOctaves};
use super::terrain;

// Block ids actually written by the surface pass (jar `ajn` constants).
const AIR: u8 = 0;
const STONE: u8 = 1;
const GRASS: u8 = 2;
const DIRT: u8 = 3;
const BEDROCK: u8 = 7;
const WATER: u8 = 9;
const SAND: u8 = 12;
const GRAVEL: u8 = 13;
const SANDSTONE: u8 = 24;
const ICE: u8 = 79;
const WATER_LILY: u8 = 111;
const HARDENED_CLAY: u8 = 159;
const STAINED_CLAY: u8 = 172;

/// Which jar surface method a biome instance runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Behavior {
    /// `ahu.b` only (`ahu` itself and the transparent `aio` wrapper).
    Base,
    /// `aid`: variant flag `aH` (0, 1 or 2) read by the override.
    Mountain(u8),
    /// `aiw`: variant flag `aH` (0, 1 or 2) read by the override.
    Shores(u8),
    /// `ait` (declared directly, so the `aD` parent field is never used).
    SavannaEdge,
    /// `aiv`: air scan then the base pass.
    Swamp,
    /// `ail`: `aH` plateau fill switch and `aI` grass cap switch.
    Mesa { pillars: bool, grass_cap: bool },
    /// `ain`: run the wrapped parent biome instead.
    Parent(u8),
}

/// The per-instance fields the surface methods read (`ai`, `aj`, `ak`, `ao`).
#[derive(Clone, Copy, Debug)]
struct Surface {
    top: u8,
    top_meta: u8,
    filler: u8,
    temperature_bits: u32,
    behavior: Behavior,
}

/// The `ahu.ai` top block id of one biome entry, as consulted by the
/// grass-restore branch of the jar cave and ravine passes (docs/76).
pub(crate) fn biome_top_block(id: u8) -> u8 {
    surface_of(id).top
}

/// Surface state of one biome table entry, as dumped from the jar by
/// `tools/TerrainSurfaceOracle.java` (checked by
/// `surface_table_matches_jar`). Unknown ids fall back to the plains entry;
/// the GenLayer never emits them, so the default is unreachable in practice.
fn surface_of(id: u8) -> Surface {
    // Decimal temperature literals are `Float.floatToRawIntBits` of the jar
    // values, written exactly as the golden file records them.
    let base = |top: u8, top_meta: u8, filler: u8, t: i32| Surface {
        top,
        top_meta,
        filler,
        temperature_bits: t as u32,
        behavior: Behavior::Base,
    };
    match id {
        0 => base(2, 0, 3, 1056964608),
        1 => base(2, 0, 3, 1061997773),
        2 => base(12, 0, 12, 1073741824),
        3 => Surface {
            behavior: Behavior::Mountain(0),
            ..base(2, 0, 3, 1045220557)
        },
        4 => base(2, 0, 3, 1060320051),
        5 => Surface {
            behavior: Behavior::Shores(0),
            ..base(2, 0, 3, 1048576000)
        },
        6 => Surface {
            behavior: Behavior::Swamp,
            ..base(2, 0, 3, 1061997773)
        },
        7 => base(2, 0, 3, 1056964608),
        8 => base(2, 0, 3, 1073741824),
        9 => base(3, 0, 3, 1056964608),
        10..=13 => base(2, 0, 3, 0),
        14 | 15 => base(110, 0, 3, 1063675494),
        16 => base(12, 0, 12, 1061997773),
        17 => base(12, 0, 12, 1073741824),
        18 => base(2, 0, 3, 1060320051),
        19 => Surface {
            behavior: Behavior::Shores(0),
            ..base(2, 0, 3, 1048576000)
        },
        20 => Surface {
            behavior: Behavior::Mountain(1),
            ..base(2, 0, 3, 1045220557)
        },
        21..=23 => base(2, 0, 3, 1064514355),
        24 => base(2, 0, 3, 1056964608),
        25 => base(1, 0, 1, 1045220557),
        26 => base(12, 0, 12, 1028443341),
        27 | 28 => base(2, 0, 3, 1058642330),
        29 => base(2, 0, 3, 1060320051),
        30 | 31 => Surface {
            behavior: Behavior::Shores(0),
            ..base(2, 0, 3, -1090519040)
        },
        32 | 33 => Surface {
            behavior: Behavior::Shores(1),
            ..base(2, 0, 3, 1050253722)
        },
        34 => Surface {
            behavior: Behavior::Mountain(1),
            ..base(2, 0, 3, 1045220557)
        },
        35 => base(2, 0, 3, 1067030938),
        36 => base(2, 0, 3, 1065353216),
        37 | 39 => Surface {
            behavior: Behavior::Mesa {
                pillars: false,
                grass_cap: false,
            },
            ..base(12, 1, 159, 1073741824)
        },
        38 | 166 => Surface {
            behavior: Behavior::Mesa {
                pillars: false,
                grass_cap: true,
            },
            ..base(12, 1, 159, 1073741824)
        },
        129 => base(2, 0, 3, 1061997773),
        130 => Surface {
            behavior: Behavior::Parent(2),
            ..base(12, 0, 12, 1073741824)
        },
        131 => Surface {
            behavior: Behavior::Mountain(2),
            ..base(2, 0, 3, 1045220557)
        },
        132 => base(2, 0, 3, 1060320051),
        133 => Surface {
            behavior: Behavior::Parent(5),
            ..base(2, 0, 3, 1048576000)
        },
        134 => Surface {
            behavior: Behavior::Parent(6),
            ..base(2, 0, 3, 1061997773)
        },
        140 => base(80, 0, 3, 0),
        149 => Surface {
            behavior: Behavior::Parent(21),
            ..base(2, 0, 3, 1064514355)
        },
        151 => Surface {
            behavior: Behavior::Parent(23),
            ..base(2, 0, 3, 1064514355)
        },
        155 => Surface {
            behavior: Behavior::Parent(27),
            ..base(2, 0, 3, 1058642330)
        },
        156 => Surface {
            behavior: Behavior::Parent(28),
            ..base(2, 0, 3, 1058642330)
        },
        157 => Surface {
            behavior: Behavior::Parent(29),
            ..base(2, 0, 3, 1060320051)
        },
        158 => Surface {
            behavior: Behavior::Parent(30),
            ..base(2, 0, 3, -1090519040)
        },
        160 | 161 => Surface {
            behavior: Behavior::Shores(2),
            ..base(2, 0, 3, 1048576000)
        },
        162 => Surface {
            behavior: Behavior::Mountain(2),
            ..base(2, 0, 3, 1045220557)
        },
        163 => Surface {
            behavior: Behavior::SavannaEdge,
            ..base(2, 0, 3, 1066192077)
        },
        164 => Surface {
            behavior: Behavior::SavannaEdge,
            ..base(2, 0, 3, 1065353216)
        },
        165 => Surface {
            behavior: Behavior::Mesa {
                pillars: true,
                grass_cap: false,
            },
            ..base(12, 1, 159, 1073741824)
        },
        167 => Surface {
            behavior: Behavior::Mesa {
                pillars: false,
                grass_cap: false,
            },
            ..base(12, 1, 159, 1073741824)
        },
        _ => base(2, 0, 3, 1056964608),
    }
}

/// `ahu.b(ahb, Random, aji[], byte[], int, int, double)`: the generic
/// surface pass with explicit top/filler fields (the jar re-reads the
/// possibly mutated `ai`/`aj`/`ak` fields mid-loop, so the caller passes
/// the post-override values, matching `this.ai` after `aid`/`aiw`/`ait`).
#[allow(clippy::too_many_arguments)]
fn base_surface(
    rnd: &mut JavaRandom,
    blocks: &mut [u8; 65_536],
    metas: &mut [u8; 65_536],
    x: i32,
    z: i32,
    depth: f64,
    top_id: u8,
    meta_init: u8,
    filler_id: u8,
    temperature_bits: u32,
) {
    let mut top: Option<u8> = Some(top_id);
    let mut top_meta: u8 = meta_init;
    let mut filler = filler_id;
    let mut streak: i32 = -1;
    let depth_mod = (depth / 3.0 + 3.0 + rnd.next_double() * 0.25) as i32;
    let temperature = f32::from_bits(temperature_bits);
    let base = ((z & 15) * 16 + (x & 15)) as usize * 256;
    for y in (0..=255).rev() {
        let idx = base + y as usize;
        // Bedrock lottery first, and `nextInt(5)` is consumed even when the
        // cell was already overwritten (jar order, bytecode 100-119).
        if y <= rnd.next_int_bounded(5) {
            blocks[idx] = BEDROCK;
            continue;
        }
        let block = blocks[idx];
        if block == AIR {
            streak = -1;
            continue;
        }
        if block != STONE {
            continue;
        }
        if streak == -1 {
            if depth_mod <= 0 {
                top = None;
                top_meta = 0;
                filler = STONE;
            } else if (59..=64).contains(&y) {
                // Jar re-reads the fields: `top=ai; topMeta=(byte)(aj&255);
                // filler=ak`.
                top = Some(top_id);
                top_meta = meta_init;
                filler = filler_id;
            }
            // `ahu.a(III)F` reduces to the plain instance temperature here:
            // the altitude term only applies above y 64.
            if y < 63 && top.is_none_or(|t| t == AIR) {
                if temperature < 0.15 {
                    top = Some(ICE);
                } else {
                    top = Some(WATER);
                }
                top_meta = 0;
            }
            streak = depth_mod;
            if y >= 62 {
                blocks[idx] = top.unwrap_or(AIR);
                metas[idx] = top_meta;
            } else if y < 56 - depth_mod {
                top = None;
                filler = STONE;
                blocks[idx] = GRAVEL;
            } else {
                blocks[idx] = filler;
            }
        } else if streak > 0 {
            streak -= 1;
            blocks[idx] = filler;
            if streak == 0 && filler == SAND {
                streak = rnd.next_int_bounded(4) + (y - 63).max(0);
                filler = SANDSTONE;
            }
        }
    }
}

/// `aiv.a()`: the swamp air scan. The scan walks down from y 255 while the
/// column is solid; on the first air cell it fills water only at exactly
/// y 62 (unreachable from the terrain fill, which leaves y 62 solid, but
/// ported literally) and lily on top for `d < 0.12`. Consumes no randoms.
fn swamp_scan(perlin: &SimplexOctaves, blocks: &mut [u8; 65_536], x: i32, z: i32) {
    let d = perlin.point(f64::from(x) * 0.25, f64::from(z) * 0.25);
    if d > 0.0 {
        let base = ((z & 15) * 16 + (x & 15)) as usize * 256;
        let mut y = 255i32;
        while y >= 0 {
            let idx = base + y as usize;
            if blocks[idx] != AIR {
                y -= 1;
                continue;
            }
            if y == 62 {
                blocks[idx] = WATER;
                if d < 0.12 {
                    blocks[idx + 1] = WATER_LILY;
                }
            }
            break;
        }
    }
}

/// The lazy `ail` state: band table `aC` plus the three simplex fields
/// `aG` (band warp), `aE`/`aF` (plateau shape), all derived deterministically
/// from the world seed (fresh-JVM case, `aD == 0`).
struct Mesa {
    band_table: [u8; 64],
    band_perlin: SimplexOctaves,
    plateau_depth: SimplexOctaves,
    plateau_cap: SimplexOctaves,
}

impl Mesa {
    /// `ail.a(long)`: fills the band table with 16, then writes five random
    /// groups in this exact `nextInt`/`nextBoolean` order, then builds the
    /// plateau perlins from a fixed `Random(0)` (jar stamps `aD` and skips
    /// all of it when the seed is unchanged; a fresh port always takes the
    /// initialize branch).
    fn new(seed: i64) -> Mesa {
        let mut rnd = JavaRandom::new(seed);
        let band_perlin = SimplexOctaves::new(&mut rnd, 1);
        let mut band_table = [16u8; 64];

        // Group 1 (terracotta white 1): sparse single cells.
        let mut i = 0i32;
        while i < 64 {
            i = i.wrapping_add(rnd.next_int_bounded(5)).wrapping_add(1);
            if i < 64 {
                band_table[i as usize] = 1;
            }
            i += 1;
        }
        // Group 2 (orange 4), runs of nextInt(3)+1.
        let count = rnd.next_int_bounded(4) + 2;
        for _ in 0..count {
            let len = rnd.next_int_bounded(3) + 1;
            let start = rnd.next_int_bounded(64);
            let mut t = 0i32;
            while start + t < 64 && t < len {
                band_table[(start + t) as usize] = 4;
                t += 1;
            }
        }
        // Group 3 (red 12), runs of nextInt(3)+2.
        let count = rnd.next_int_bounded(4) + 2;
        for _ in 0..count {
            let len = rnd.next_int_bounded(3) + 2;
            let start = rnd.next_int_bounded(64);
            let mut t = 0i32;
            while start + t < 64 && t < len {
                band_table[(start + t) as usize] = 12;
                t += 1;
            }
        }
        // Group 4 (dark grey 14), runs of nextInt(3)+1.
        let count = rnd.next_int_bounded(4) + 2;
        for _ in 0..count {
            let len = rnd.next_int_bounded(3) + 1;
            let start = rnd.next_int_bounded(64);
            let mut t = 0i32;
            while start + t < 64 && t < len {
                band_table[(start + t) as usize] = 14;
                t += 1;
            }
        }
        // Group 5 (band gaps 0 with black 8 neighbours). The run length is
        // the constant 1; each boolean is drawn only when its index guard
        // passes (Java short-circuit).
        let count = rnd.next_int_bounded(3) + 3;
        let mut start = 0i32;
        for _ in 0..count {
            start = start.wrapping_add(rnd.next_int_bounded(16)).wrapping_add(4);
            // Inner run is the constant length 1, entered only when the
            // jar's `start + t < 64` bound holds.
            if start < 64 {
                band_table[start as usize] = 0;
                if start - 1 > 0 && rnd.next_boolean() {
                    band_table[(start - 1) as usize] = 8;
                }
                if start + 1 < 63 && rnd.next_boolean() {
                    band_table[(start + 1) as usize] = 8;
                }
            }
        }

        let mut rnd = JavaRandom::new(0);
        let plateau_depth = SimplexOctaves::new(&mut rnd, 4);
        let plateau_cap = SimplexOctaves::new(&mut rnd, 1);
        Mesa {
            band_table,
            band_perlin,
            plateau_depth,
            plateau_cap,
        }
    }

    /// `ail.d(int, int, int)`: warped band index. The `z` argument is unused
    /// by the jar (`Math.round(noise(x/512, x/512) * 2)`).
    fn band(&self, x: i32, y: i32) -> u8 {
        let k = (self
            .band_perlin
            .point(f64::from(x) / 512.0, f64::from(x) / 512.0)
            * 2.0
            + 0.5)
            .floor() as i32;
        self.band_table[((y + k + 64) % 64) as usize]
    }

    /// `ail.a(ahb, Random, aji[], byte[], int, int, double)`: mesa column.
    /// The jar has no `topMeta` variable; every hardened-clay write carries
    /// its own literal metadata and the y 62..=66+depthMod placement uses
    /// the (possibly variant-overridden) `ai`/`aj` fields.
    #[allow(clippy::too_many_arguments)]
    fn column(
        &self,
        rnd: &mut JavaRandom,
        blocks: &mut [u8; 65_536],
        metas: &mut [u8; 65_536],
        x: i32,
        z: i32,
        depth: f64,
        pillars: bool,
        grass_cap: bool,
        top_id: u8,
        top_meta: u8,
        filler_id: u8,
    ) {
        let mut extra = 0.0f64;
        if pillars {
            let v11 = (x & !15).wrapping_add(z & 15);
            let v12 = (z & !15).wrapping_add(x & 15);
            let mut d13 = depth.abs();
            let d14 = self
                .plateau_depth
                .point(f64::from(v11) * 0.25, f64::from(v12) * 0.25);
            if d14 < d13 {
                d13 = d14;
            }
            if d13 > 0.0 {
                let d17 = self
                    .plateau_cap
                    .point(
                        f64::from(v11) * 0.001_953_125,
                        f64::from(v12) * 0.001_953_125,
                    )
                    .abs();
                let mut e = d13 * d13 * 2.5;
                let cap = (d17 * 50.0).ceil() + 14.0;
                if e > cap {
                    e = cap;
                }
                extra = e + 64.0;
            }
        }

        let mut top: Option<u8> = Some(HARDENED_CLAY);
        let mut filler = filler_id;
        let depth_mod = (depth / 3.0 + 3.0 + rnd.next_double() * 0.25) as i32;
        let var17 = (depth / 3.0 * std::f64::consts::PI).cos() > 0.0;
        let mut streak: i32 = -1;
        let mut band_flag = false;
        let base = ((z & 15) * 16 + (x & 15)) as usize * 256;
        for y in (0..=255).rev() {
            let idx = base + y as usize;
            if blocks[idx] == AIR && y < extra as i32 {
                blocks[idx] = STONE;
            }
            if y <= rnd.next_int_bounded(5) {
                blocks[idx] = BEDROCK;
                continue;
            }
            let block = blocks[idx];
            if block == AIR {
                streak = -1;
                continue;
            }
            if block != STONE {
                continue;
            }
            if streak == -1 {
                band_flag = false;
                if depth_mod <= 0 {
                    top = None;
                    filler = STONE;
                } else if (59..=64).contains(&y) {
                    top = Some(HARDENED_CLAY);
                    filler = filler_id;
                }
                if y < 63 && top.is_none_or(|t| t == AIR) {
                    top = Some(WATER);
                }
                streak = depth_mod + (y - 63).max(0);
                if y >= 62 {
                    if grass_cap && y > 86 + depth_mod * 2 {
                        if var17 {
                            blocks[idx] = DIRT;
                            metas[idx] = 1;
                        } else {
                            blocks[idx] = GRASS;
                        }
                    } else if y > 66 + depth_mod {
                        let mut v24: i32 = 16;
                        if !(64..=127).contains(&y) {
                            v24 = 1;
                        } else if !var17 {
                            v24 = i32::from(self.band(x, y));
                        }
                        if v24 < 16 {
                            blocks[idx] = HARDENED_CLAY;
                            metas[idx] = v24 as u8;
                        } else {
                            blocks[idx] = STAINED_CLAY;
                        }
                    } else {
                        blocks[idx] = top_id;
                        metas[idx] = top_meta;
                        band_flag = true;
                    }
                } else {
                    blocks[idx] = filler;
                    if filler == HARDENED_CLAY {
                        metas[idx] = 1;
                    }
                }
            } else if streak > 0 {
                streak -= 1;
                if band_flag {
                    blocks[idx] = HARDENED_CLAY;
                    metas[idx] = 1;
                } else {
                    let v24 = i32::from(self.band(x, y));
                    if v24 < 16 {
                        blocks[idx] = HARDENED_CLAY;
                        metas[idx] = v24 as u8;
                    } else {
                        blocks[idx] = STAINED_CLAY;
                    }
                }
            }
        }
    }
}

/// Surface pass for one 16x256x16 chunk: terrain fill (with the
/// `terrain::WATER` sentinel remapped to the real water id 9), then the jar
/// entry loop over the biome grid. Returns the block ids and metadata in
/// the raw jar array layout.
pub(crate) fn surface_pass(seed: i64, chunk_x: i32, chunk_z: i32) -> ([u8; 65_536], [u8; 65_536]) {
    let mut blocks = terrain::terrain_shape(seed, chunk_x, chunk_z);
    for cell in &mut blocks {
        if *cell == terrain::WATER {
            *cell = WATER;
        }
    }
    let mut metas = [0u8; 65_536];
    let grid = chunk_biome_grid(seed, chunk_x, chunk_z);

    // The surface depth noise field `m` is the fourth generator of the aqz
    // constructor chain; the three preceding notch fields must be built
    // first because they consume the seeded Random in order.
    let mut ctor_rng = JavaRandom::new(seed);
    let _depth_noise_j = NotchOctaves::new(&mut ctor_rng, 16);
    let _depth_noise_k = NotchOctaves::new(&mut ctor_rng, 16);
    let _depth_noise_l = NotchOctaves::new(&mut ctor_rng, 8);
    let depth_noise = SimplexOctaves::new(&mut ctor_rng, 4);
    let mut noise = Vec::new();
    depth_noise.populate_default(
        &mut noise,
        f64::from(chunk_x.wrapping_mul(16)),
        f64::from(chunk_z.wrapping_mul(16)),
        16,
        16,
        0.0625,
        0.0625,
        1.0,
    );

    // `aqz.d(int, int)` seeds once per chunk; every column consumes from it
    // in the entry loop order below.
    let mut rnd = JavaRandom::new(
        i64::from(chunk_x)
            .wrapping_mul(341_873_128_712)
            .wrapping_add(i64::from(chunk_z).wrapping_mul(132_897_987_541)),
    );
    // `aiv.ad` static perlin: `awl(new Random(2345), 1)`.
    let swamp_perlin = SimplexOctaves::new(&mut JavaRandom::new(2345), 1);
    let mesa = Mesa::new(seed);

    for i in 0..16usize {
        for j in 0..16usize {
            let x = chunk_x.wrapping_mul(16).wrapping_add(i as i32);
            let z = chunk_z.wrapping_mul(16).wrapping_add(j as i32);
            let depth = noise[j + i * 16];
            apply_column(
                &mesa,
                &swamp_perlin,
                &mut rnd,
                &mut blocks,
                &mut metas,
                grid[j + i * 16],
                x,
                z,
                depth,
            );
        }
    }
    (blocks, metas)
}

/// Dispatch for one column, after the `ain` parent walk.
#[allow(clippy::too_many_arguments, clippy::manual_range_contains)]
fn apply_column(
    mesa: &Mesa,
    swamp_perlin: &SimplexOctaves,
    rnd: &mut JavaRandom,
    blocks: &mut [u8; 65_536],
    metas: &mut [u8; 65_536],
    biome_id: u8,
    x: i32,
    z: i32,
    depth: f64,
) {
    let mut surf = surface_of(biome_id);
    // `ain.a` calls the parent instance's virtual `a()`, so both the
    // behavior and the surface fields come from the parent entry. The
    // golden table has no mutant-of-mutant, the guard is belt and braces.
    for _ in 0..3 {
        match surf.behavior {
            Behavior::Parent(p) => surf = surface_of(p),
            _ => break,
        }
    }
    match surf.behavior {
        Behavior::Base => base_surface(
            rnd,
            blocks,
            metas,
            x,
            z,
            depth,
            surf.top,
            surf.top_meta,
            surf.filler,
            surf.temperature_bits,
        ),
        Behavior::Swamp => {
            swamp_scan(swamp_perlin, blocks, x, z);
            base_surface(
                rnd,
                blocks,
                metas,
                x,
                z,
                depth,
                surf.top,
                surf.top_meta,
                surf.filler,
                surf.temperature_bits,
            );
        }
        Behavior::Mountain(variant) => {
            // `aid`: fields mutated before `b()`, so the reload points use
            // the overridden values.
            let (top, top_meta, filler) = if variant == 2 && (depth < -1.0 || depth > 2.0) {
                (GRAVEL, 0, GRAVEL)
            } else if depth > 1.0 && variant != 1 {
                (STONE, 0, STONE)
            } else {
                (GRASS, 0, DIRT)
            };
            base_surface(
                rnd,
                blocks,
                metas,
                x,
                z,
                depth,
                top,
                top_meta,
                filler,
                surf.temperature_bits,
            );
        }
        Behavior::Shores(variant) => {
            // `aiw`: variant 0 leaves the table fields untouched.
            let (top, top_meta, filler) = if variant == 1 || variant == 2 {
                if depth > 1.75 {
                    (DIRT, 1, DIRT)
                } else if depth > -0.95 {
                    (DIRT, 2, DIRT)
                } else {
                    (GRASS, 0, DIRT)
                }
            } else {
                (surf.top, surf.top_meta, surf.filler)
            };
            base_surface(
                rnd,
                blocks,
                metas,
                x,
                z,
                depth,
                top,
                top_meta,
                filler,
                surf.temperature_bits,
            );
        }
        Behavior::SavannaEdge => {
            // `ait`: same mutated-fields-before-`b()` shape.
            let (top, top_meta, filler) = if depth > 1.75 {
                (STONE, 0, STONE)
            } else if depth > -0.5 {
                (DIRT, 1, DIRT)
            } else {
                (GRASS, 0, DIRT)
            };
            base_surface(
                rnd,
                blocks,
                metas,
                x,
                z,
                depth,
                top,
                top_meta,
                filler,
                surf.temperature_bits,
            );
        }
        Behavior::Mesa { pillars, grass_cap } => mesa.column(
            rnd,
            blocks,
            metas,
            x,
            z,
            depth,
            pillars,
            grass_cap,
            surf.top,
            surf.top_meta,
            surf.filler,
        ),
        // Resolved by the parent walk above (no mutant-of-mutant exists).
        Behavior::Parent(_) => unreachable!("ain parent walk must resolve"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOLDEN: &str = include_str!("surface_goldens_1710.txt");

    fn interleaved_md5(blocks: &[u8; 65_536], metas: &[u8; 65_536]) -> String {
        let mut buf = [0u8; 131_072];
        for (i, (b, m)) in blocks.iter().zip(metas.iter()).enumerate() {
            buf[2 * i] = *b;
            buf[2 * i + 1] = *m;
        }
        format!("{:x}", md5::compute(buf))
    }

    /// Behavior names as the golden records them (declaring class of the
    /// 7-arg surface method).
    fn behavior_name(b: Behavior) -> &'static str {
        match b {
            Behavior::Base => "ahu-or-aio",
            Behavior::Mountain(_) => "aid",
            Behavior::Shores(_) => "aiw",
            Behavior::SavannaEdge => "ait",
            Behavior::Swamp => "aiv",
            Behavior::Mesa { .. } => "ail",
            Behavior::Parent(_) => "ain",
        }
    }

    #[test]
    fn surface_table_matches_jar() {
        let mut checked = 0_usize;
        let mut lines = GOLDEN.lines().peekable();
        while let Some(line) = lines.next() {
            let mut it = line.split_whitespace();
            if it.next() != Some("BIOME") {
                continue;
            }
            let id: u8 = it.next().unwrap().parse().unwrap();
            let _decl = it.next().unwrap(); // instance class (unused)
            let surface_decl = it.next().unwrap();
            let ai: u8 = it.next().unwrap().parse().unwrap();
            let aj: u8 = it.next().unwrap().parse().unwrap();
            let ak: u8 = it.next().unwrap().parse().unwrap();
            let ao: i32 = it.next().unwrap().parse().unwrap();
            let s = surface_of(id);
            assert_eq!(s.top, ai, "top for biome {id}");
            assert_eq!(s.top_meta, aj, "top meta for biome {id}");
            assert_eq!(s.filler, ak, "filler for biome {id}");
            assert_eq!(s.temperature_bits, ao as u32, "temperature for biome {id}");
            let expected = match surface_decl {
                "ahu" | "aio" => "ahu-or-aio",
                other => other,
            };
            assert_eq!(
                behavior_name(s.behavior),
                expected,
                "behavior for biome {id} (decl {surface_decl})"
            );
            // Flag lines follow for aid/aiw/ail; parent lines for ain.
            while let Some(next) = lines.peek() {
                let mut nit = next.split_whitespace();
                match nit.next() {
                    Some("BIOME-PARENT") => {
                        let line_id: u8 = nit.next().unwrap().parse().unwrap();
                        let pid: u8 = nit.next().unwrap().parse().unwrap();
                        assert_eq!(line_id, id);
                        // `ait` stores an `aD` parent too but overrides the
                        // surface method, so only `ain` dispatches to it.
                        if surface_decl == "ain" {
                            assert_eq!(s.behavior, Behavior::Parent(pid), "parent for biome {id}");
                        }
                        lines.next();
                    }
                    Some("BIOME-FLAGS") => {
                        let line_id: u8 = nit.next().unwrap().parse().unwrap();
                        let kind = nit.next().unwrap();
                        let v1: u8 = nit.next().unwrap().parse().unwrap();
                        let v2: Option<u8> = nit.next().map(|v| v.parse().unwrap());
                        assert_eq!(line_id, id);
                        match (kind, s.behavior) {
                            ("aid", Behavior::Mountain(v)) => assert_eq!(v, v1, "aid flag {id}"),
                            ("aiw", Behavior::Shores(v)) => assert_eq!(v, v1, "aiw flag {id}"),
                            ("ail", Behavior::Mesa { pillars, grass_cap }) => {
                                assert_eq!(pillars, v1 != 0, "ail aH {id}");
                                assert_eq!(grass_cap, v2.unwrap() != 0, "ail aI {id}");
                            }
                            other => panic!("unexpected flags {other:?} for biome {id}"),
                        }
                        lines.next();
                    }
                    _ => break,
                }
            }
            checked += 1;
        }
        assert_eq!(checked, 61, "biome table entries in the golden");
    }

    #[test]
    fn surface_md5_matches_jar() {
        let mut cases = 0_usize;
        for line in GOLDEN.lines() {
            let mut it = line.split_whitespace();
            if it.next() != Some("SURFACE") {
                continue;
            }
            let seed: i64 = it.next().unwrap().parse().unwrap();
            let cx: i32 = it.next().unwrap().parse().unwrap();
            let cz: i32 = it.next().unwrap().parse().unwrap();
            let want = it.next().unwrap();
            let (blocks, metas) = surface_pass(seed, cx, cz);
            assert_eq!(
                interleaved_md5(&blocks, &metas),
                want,
                "surface md5 mismatch seed={seed} chunk={cx},{cz}"
            );
            cases += 1;
        }
        assert_eq!(cases, 60, "surface cases in the golden");
    }

    #[test]
    fn surface_ids_match_jar() {
        for line in GOLDEN.lines() {
            let mut it = line.split_whitespace();
            if it.next() != Some("SURFACE-IDS") {
                continue;
            }
            let seed: i64 = it.next().unwrap().parse().unwrap();
            let cx: i32 = it.next().unwrap().parse().unwrap();
            let cz: i32 = it.next().unwrap().parse().unwrap();
            let want = it.collect::<Vec<&str>>().join(" ");
            let (blocks, metas) = surface_pass(seed, cx, cz);
            // The golden uses a Java TreeSet<String>, i.e. lexicographic
            // order; a Rust BTreeSet<String> sorts identically.
            let got: std::collections::BTreeSet<String> = blocks
                .iter()
                .zip(metas.iter())
                .map(|(b, m)| format!("{b}.{m}"))
                .collect();
            assert_eq!(
                got.into_iter().collect::<Vec<String>>().join(" "),
                want,
                "ids mismatch seed={seed} chunk={cx},{cz}"
            );
        }
    }

    #[test]
    fn surface_biomes_match_jar() {
        for line in GOLDEN.lines() {
            let mut it = line.split_whitespace();
            if it.next() != Some("SURFACE-BIOMES") {
                continue;
            }
            let seed: i64 = it.next().unwrap().parse().unwrap();
            let cx: i32 = it.next().unwrap().parse().unwrap();
            let cz: i32 = it.next().unwrap().parse().unwrap();
            let want = it.collect::<Vec<&str>>().join(" ");
            let grid = chunk_biome_grid(seed, cx, cz);
            let got: std::collections::BTreeSet<u8> = grid.iter().copied().collect();
            assert_eq!(
                got.iter()
                    .map(|b| b.to_string())
                    .collect::<Vec<String>>()
                    .join(" "),
                want,
                "biomes mismatch seed={seed} chunk={cx},{cz}"
            );
        }
    }

    #[test]
    fn surface_rle_matches_jar() {
        let mut cases = 0_usize;
        for line in GOLDEN.lines() {
            let mut it = line.split_whitespace();
            if it.next() != Some("SURFACE-RLE") {
                continue;
            }
            let seed: i64 = it.next().unwrap().parse().unwrap();
            let cx: i32 = it.next().unwrap().parse().unwrap();
            let cz: i32 = it.next().unwrap().parse().unwrap();
            let want: Vec<&str> = it.collect();
            let (blocks, metas) = surface_pass(seed, cx, cz);
            let mut runs: Vec<String> = Vec::new();
            let mut i = 0usize;
            while i < 65_536 {
                let pair = (blocks[i], metas[i]);
                let mut j = i;
                while j < 65_536 && blocks[j] == pair.0 && metas[j] == pair.1 {
                    j += 1;
                }
                runs.push(format!("{}.{}*{}", pair.0, pair.1, j - i));
                i = j;
            }
            assert_eq!(
                runs.join(" "),
                want.join(" "),
                "rle mismatch seed={seed} chunk={cx},{cz}"
            );
            cases += 1;
        }
        assert_eq!(cases, 3, "rle cases in the golden");
    }

    #[test]
    fn golden_coverage_is_self_consistent() {
        let covered: Vec<&str> = GOLDEN
            .lines()
            .find(|l| l.starts_with("COVERED-BIOMES"))
            .unwrap()
            .split_whitespace()
            .skip(1)
            .collect();
        let mut seen = std::collections::BTreeSet::new();
        for line in GOLDEN.lines() {
            if line.starts_with("SURFACE-BIOMES") {
                seen.extend(line.split_whitespace().skip(4).map(str::to_string));
            }
        }
        for id in &covered {
            assert!(seen.contains(*id), "covered biome {id} never appears");
        }
        // The rare overrides (mesa pillars id 165, mutant-of-shores 133) are
        // only meaningful if they are actually exercised.
        assert!(seen.contains("165") && seen.contains("133"));
    }
}
