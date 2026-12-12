//! Full Minecraft Java 1.7.10 DEFAULT-world GenLayer chain.
//!
//! This mirrors `axn.a(long, WorldType)` from the official Mojang 1.7.10
//! server jar bytecode: every layer keeps its vanilla salt and the exact
//! graph order (Island … DeepOcean, biome side with two zoom stages and
//! BiomeEdge, Hills with its rare-biome roll, the four zoom stages with
//! AddIsland(3) after the first and Shore(1000) after the second, Smooth,
//! then RiverMix, with VoronoiZoom(10) on top).
//!
//! Vanilla `initWorldGenSeed` recurses through each layer's *first* parent
//! field, and `GenLayerRiverMix` additionally overrides it to seed both of
//! its parents (verified by reflecting `axn.b`/`axn.c` on the official jar:
//! every layer is seeded except the two RiverInit zoom stages under
//! `GenLayerHills`, which does not override). `GenLayerRng::new(0, 0)`
//! reproduces the unseeded zero state exactly; everything else takes the
//! world seed.
//!
//! The live IRW4 generator and persisted chunks are deliberately unchanged.
use std::rc::Rc;

use super::add_island::add_island_map;
use super::add_mushroom_island::add_mushroom_island_map;
use super::add_snow::add_snow_map;
use super::biome::{biome_map, BiomeLayer, BiomeWorldType};
use super::biome_edge::biome_edge_map;
use super::deep_ocean::deep_ocean_map;
use super::edge::{edge_map, EdgeMode};
use super::hills::hills_map;
use super::island_zoom::{fuzzy_zoom_map, island_map, zoom_map};
use super::rare_biome::rare_biome_map;
use super::remove_too_much_ocean::remove_too_much_ocean_map;
use super::river::{river_init_map, river_map};
use super::river_mix::river_mix_map;
use super::shore::shore_map;
use super::smooth::{smooth_map, SmoothLayer};
use super::voronoi::voronoi_zoom_map;

type LayerFn = dyn Fn(i32, i32, usize, usize) -> Vec<i32>;

/// Wrap a shared parent layer so it can be reused by several consumers.
fn shared<F: Fn(i32, i32, usize, usize) -> Vec<i32> + 'static>(f: F) -> Rc<LayerFn> {
    Rc::new(f)
}

/// Island … DeepOcean trunk at zoom scale 16 (bytecode locals 4 up to
/// `DeepOcean(4)`; `magnify(1000, ·, 0)` is a no-op and omitted).
fn trunk_layer(world_seed: i64) -> Rc<LayerFn> {
    // GenLayerIsland keeps its constructor argument (1) as the internal
    // salt; the world seed overwrites the layer's world-seed field when
    // the factory seeds the graph, so this must be the world seed.
    let island =
        shared(move |x: i32, z: i32, w: usize, h: usize| island_map(world_seed, x, z, w, h));
    let p = Rc::clone(&island);
    let fuzzy = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
        fuzzy_zoom_map(world_seed, 2000, x, z, w, h, |a, b, c, d| p(a, b, c, d))
    });
    let p = Rc::clone(&fuzzy);
    let l = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
        add_island_map(world_seed, 1, x, z, w, h, |a, b, c, d| p(a, b, c, d))
    });
    let p = Rc::clone(&l);
    let l = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
        zoom_map(world_seed, 2001, x, z, w, h, |a, b, c, d| p(a, b, c, d))
    });
    let p = Rc::clone(&l);
    let l = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
        add_island_map(world_seed, 2, x, z, w, h, |a, b, c, d| p(a, b, c, d))
    });
    let p = Rc::clone(&l);
    let l = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
        add_island_map(world_seed, 50, x, z, w, h, |a, b, c, d| p(a, b, c, d))
    });
    let p = Rc::clone(&l);
    let l = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
        add_island_map(world_seed, 70, x, z, w, h, |a, b, c, d| p(a, b, c, d))
    });
    let p = Rc::clone(&l);
    let l = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
        remove_too_much_ocean_map(world_seed, x, z, w, h, |a, b, c, d| p(a, b, c, d))
    });
    let p = Rc::clone(&l);
    let l = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
        add_snow_map(world_seed, 2, x, z, w, h, |a, b, c, d| p(a, b, c, d))
    });
    let p = Rc::clone(&l);
    let l = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
        add_island_map(world_seed, 3, x, z, w, h, |a, b, c, d| p(a, b, c, d))
    });
    let p = Rc::clone(&l);
    let l = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
        edge_map(
            world_seed,
            2,
            EdgeMode::CoolWarm,
            (x, z, w, h),
            |a, b, c, d| p(a, b, c, d),
        )
    });
    let p = Rc::clone(&l);
    let l = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
        edge_map(
            world_seed,
            2,
            EdgeMode::HeatIce,
            (x, z, w, h),
            |a, b, c, d| p(a, b, c, d),
        )
    });
    let p = Rc::clone(&l);
    let l = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
        edge_map(
            world_seed,
            3,
            EdgeMode::Special,
            (x, z, w, h),
            |a, b, c, d| p(a, b, c, d),
        )
    });
    let p = Rc::clone(&l);
    let l = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
        zoom_map(world_seed, 2002, x, z, w, h, |a, b, c, d| p(a, b, c, d))
    });
    let p = Rc::clone(&l);
    let l = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
        zoom_map(world_seed, 2003, x, z, w, h, |a, b, c, d| p(a, b, c, d))
    });
    let p = Rc::clone(&l);
    let l = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
        add_island_map(world_seed, 4, x, z, w, h, |a, b, c, d| p(a, b, c, d))
    });
    let p = Rc::clone(&l);
    let l = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
        add_mushroom_island_map(world_seed, 5, x, z, w, h, |a, b, c, d| p(a, b, c, d))
    });
    let p = Rc::clone(&l);
    Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
        deep_ocean_map(x, z, w, h, |a, b, c, d| p(a, b, c, d))
    })
}

/// Biome(200) → magnify(1000, ·, 2) → BiomeEdge(1000), seeded side.
fn biome_side(world_seed: i64, trunk: &Rc<LayerFn>) -> Rc<LayerFn> {
    let t = Rc::clone(trunk);
    let biome = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
        biome_map(
            BiomeLayer::new(world_seed, 200, BiomeWorldType::Default),
            x,
            z,
            w,
            h,
            |a, b, c, d| t(a, b, c, d),
        )
    });
    let p = Rc::clone(&biome);
    let z0 = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
        zoom_map(world_seed, 1000, x, z, w, h, |a, b, c, d| p(a, b, c, d))
    });
    let p = Rc::clone(&z0);
    let z1 = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
        zoom_map(world_seed, 1001, x, z, w, h, |a, b, c, d| p(a, b, c, d))
    });
    let p = Rc::clone(&z1);
    Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
        biome_edge_map(world_seed, 1000, x, z, w, h, |a, b, c, d| p(a, b, c, d))
    })
}

/// RiverInit(100) on the trunk. RiverMix overrides `initWorldGenSeed` to
/// seed *both* of its parents, so RiverInit — reachable through the river
/// side — receives the world seed (its `c` state = advance^3(seed, b)).
/// Only the Hills river probe (the two zooms above it, below the
/// non-overriding GenLayerHills) stays at the zero state.
fn river_init_side(world_seed: i64, trunk: &Rc<LayerFn>) -> Rc<LayerFn> {
    let t = Rc::clone(trunk);
    Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
        river_init_map(world_seed, 100, x, z, w, h, |a, b, c, d| t(a, b, c, d))
    })
}

/// The RiverMix river side: magnify(1000, ·, 2) then magnify(1000, ·, 4)
/// (six zoom stages, salts 1000, 1001, 1000, 1001, 1002, 1003), River(1),
/// and Smooth(1000). RiverMix's overridden seeding gives every one of them
/// the world seed (verified by reflecting `c` on the official jar).
fn river_side(world_seed: i64, trunk: &Rc<LayerFn>) -> Rc<LayerFn> {
    let init = river_init_side(world_seed, trunk);
    let mut current: Rc<LayerFn> = init;
    for salt in [1000_i64, 1001, 1000, 1001, 1002, 1003] {
        let p = Rc::clone(&current);
        current = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            zoom_map(world_seed, salt, x, z, w, h, |a, b, c, d| p(a, b, c, d))
        });
    }
    let p = Rc::clone(&current);
    let river = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
        river_map(x, z, w, h, |a, b, c, d| p(a, b, c, d))
    });
    let p = Rc::clone(&river);
    Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
        smooth_map(
            SmoothLayer::new(world_seed, 1000),
            x,
            z,
            w,
            h,
            |a, b, c, d| p(a, b, c, d),
        )
    })
}

/// The Mix layer (returned as slots 0 and 2 by the vanilla factory).
fn mix_layer(world_seed: i64) -> Rc<LayerFn> {
    let trunk = trunk_layer(world_seed);

    // Hills: parent a = BiomeEdge side (seeded), parent b = RiverInit
    // magnified by 2. GenLayerHills does not override initWorldGenSeed,
    // so those two zoom stages keep the zero generator state while the
    // shared RiverInit below them is seeded via the RiverMix river side.
    let biomes = biome_side(world_seed, &trunk);
    let init = river_init_side(world_seed, &trunk);
    let mut probe: Rc<LayerFn> = init;
    for _ in 0..2 {
        let p = Rc::clone(&probe);
        probe = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            zoom_map(0, 0, x, z, w, h, |a, b, c, d| p(a, b, c, d))
        });
    }
    let b = Rc::clone(&biomes);
    let r = Rc::clone(&probe);
    let hills = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
        hills_map(
            world_seed,
            1000,
            x,
            z,
            w,
            h,
            |a, c, d, e| b(a, c, d, e),
            |a, c, d, e| r(a, c, d, e),
        )
    });

    // RareBiome(1001) wraps the Hills output before the zoom loop.
    let p = Rc::clone(&hills);
    let rare = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
        rare_biome_map(world_seed, 1001, x, z, w, h, |a, b, c, d| p(a, b, c, d))
    });

    // for (k = 0; k < i; ++k): Zoom(1000+k); AddIsland(3) after k == 0;
    // Shore(1000) after k == 1 (1.7.10 has no `|| i == 1` extra shore).
    let mut current: Rc<LayerFn> = rare;
    for k in 0..4usize {
        let salt = 1000_i64 + k as i64;
        let p = Rc::clone(&current);
        current = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            zoom_map(world_seed, salt, x, z, w, h, |a, b, c, d| p(a, b, c, d))
        });
        if k == 0 {
            let p = Rc::clone(&current);
            current = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
                add_island_map(world_seed, 3, x, z, w, h, |a, b, c, d| p(a, b, c, d))
            });
        }
        if k == 1 {
            let p = Rc::clone(&current);
            current = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
                shore_map(world_seed, 1000, x, z, w, h, |a, b, c, d| p(a, b, c, d))
            });
        }
    }
    let p = Rc::clone(&current);
    let biome_smooth = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
        smooth_map(
            SmoothLayer::new(world_seed, 1000),
            x,
            z,
            w,
            h,
            |a, b, c, d| p(a, b, c, d),
        )
    });

    let rivers = river_side(world_seed, &trunk);
    let biome_side_ref = Rc::clone(&biome_smooth);
    let river_ref = Rc::clone(&rivers);
    Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
        river_mix_map(
            x,
            z,
            w,
            h,
            |a, b, c, d| biome_side_ref(a, b, c, d),
            |a, b, c, d| river_ref(a, b, c, d),
        )
    })
}

/// Vanilla output slot 0: the 1-cell-per-4x4 Mix layer (biome at scale 256
/// is slot 1; this slot is the coarse biome map at scale 1024 per cell).
pub(super) fn default_biomes(
    world_seed: i64,
    x: i32,
    z: i32,
    width: usize,
    height: usize,
) -> Vec<i32> {
    mix_layer(world_seed)(x, z, width, height)
}

/// Vanilla output slot 1: VoronoiZoom(10) over the Mix layer (the layer the
/// world actually samples biomes from, 4x finer than `default_biomes`).
pub(super) fn default_biomes_fine(
    world_seed: i64,
    x: i32,
    z: i32,
    width: usize,
    height: usize,
) -> Vec<i32> {
    let mix = mix_layer(world_seed);
    let m = Rc::clone(&mix);
    let vor = move |x: i32, z: i32, w: usize, h: usize| {
        voronoi_zoom_map(world_seed, 10, x, z, w, h, |a, b, c, d| m(a, b, c, d))
    };
    vor(x, z, width, height)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fixtures captured from the official Mojang 1.7.10 server.jar
    /// (sha1 952438ac4e01b4d115c5fc38f891710c4941df29) by invoking
    /// `axn.a(long, WorldType)` reflectively: 9 seeds (including negatives
    /// and long extremes) x 5 regions (including i32 boundaries and the
    /// negative quadrant) x Mix and Voronoi layers.
    const GOLDEN_1710: &str = include_str!("goldens_1710.txt");

    fn parse_line(line: &str) -> (&str, i64, i32, i32, usize, usize, Vec<i32>) {
        let mut it = line.split_whitespace();
        let kind = it.next().expect("kind");
        let seed: i64 = it.next().expect("seed").parse().expect("seed int");
        let x: i32 = it.next().expect("x").parse().expect("x int");
        let z: i32 = it.next().expect("z").parse().expect("z int");
        let w: usize = it.next().expect("w").parse().expect("w int");
        let h: usize = it.next().expect("h").parse().expect("h int");
        let values: Vec<i32> = it
            .next()
            .expect("values")
            .split(',')
            .filter(|s| !s.is_empty())
            .map(|s| s.parse().expect("value int"))
            .collect();
        // The Java harness printed the whole IntCache-backed array, which
        // can carry stale tail entries beyond width*height; only the first
        // width*height values are the layer's real answer.
        assert!(values.len() >= w * h, "{kind} {seed} short golden");
        (kind, seed, x, z, w, h, values[..w * h].to_vec())
    }

    /// Debug aid: dumps each stage region (0,0,16,16) in the stage's own
    /// frame with the same tags as the Java StageProbe. Run with --nocapture.
    #[test]
    fn stage_dump_matches_java_stage_probe() {
        // Default: seed-0 origin dump (the committed stages_java.txt fixture).
        // `GAP_STAGES="seed,x,z"` switches to bisection mode: every stage is
        // dumped as an 8x8 grid at the coordinates the true chain reads for
        // that stage's scale (island = 2^10 mix cells ... mix = 2^0).
        let gap = std::env::var("GAP_STAGES").ok();
        let (ws, bx, bz, wsize): (i64, i32, i32, usize) = match &gap {
            Some(spec) => {
                let f: Vec<i64> = spec
                    .split(',')
                    .map(|v| v.trim().parse().expect("GAP_STAGES=seed,x,z[,w]"))
                    .collect();
                let wsize = f.get(3).copied().unwrap_or(8) as usize;
                (f[0], f[1] as i32, f[2] as i32, wsize)
            }
            None => (0, 0, 0, 16),
        };
        let exact = gap.as_deref().is_some_and(|s| s.split(',').count() >= 4);
        fn stage_shift(name: &str) -> u32 {
            match name {
                "T1_island" => 10,
                "T2_fuzzy2000" | "T3_addisland1" => 9,
                "T4_zoom2001" | "T5_addisland2" | "T6_addisland50" | "T7_addisland70"
                | "T8_rmtmo2" | "T9_addsnow2" | "T10_addisland3" | "T11_edge2a" | "T12_edge2b"
                | "T13_edge3c" => 8,
                "T14_zoom2002" => 7,
                "T15_zoom2003"
                | "T16_addisland4"
                | "T17_amushroom5"
                | "T18_trunk_deepocean"
                | "B1_biome200"
                | "RI_riverinit100" => 6,
                "B2_zoom1000" | "RIz1_zoom" | "RV1_zoom" => 5,
                "B3_zoom1001" | "B4_biomeedge" | "H_hills1000" | "R_rare1001" | "RIz2_zoom"
                | "RV2_zoom" => 4,
                "Z0_zoom1000" | "Z0a_addisland3" | "RV3_zoom" => 3,
                "Z1_zoom1001" | "Z1a_shore1000" | "RV4_zoom" => 2,
                "Z2_zoom1002" | "RV5_zoom" => 1,
                _ => 0,
            }
        }
        let dump_layer = |lines: &mut Vec<String>, name: &str, layer: &LayerFn| {
            let s = stage_shift(name);
            // Bisection mode widens every window by one halo ring so the
            // inputs the downstream layers actually read are covered too.
            let g = if gap.is_some() && !exact {
                layer((bx >> s) - 1, (bz >> s) - 1, 10, 10)
            } else {
                layer(bx >> s, bz >> s, wsize, wsize)
            };
            let mut line = String::from(name);
            line.push(':');
            line.push_str(
                &g.iter()
                    .map(|v| v.to_string())
                    .collect::<Vec<_>>()
                    .join(","),
            );
            lines.push(line);
        };
        let mut lines: Vec<String> = Vec::new();

        let island = shared(move |x: i32, z: i32, w: usize, h: usize| island_map(ws, x, z, w, h));
        dump_layer(&mut lines, "T1_island", &*island);
        let p = Rc::clone(&island);
        let t2 = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            fuzzy_zoom_map(ws, 2000, x, z, w, h, |a, b, c, d| p(a, b, c, d))
        });
        dump_layer(&mut lines, "T2_fuzzy2000", &*t2);
        let p = Rc::clone(&t2);
        let t3 = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            add_island_map(ws, 1, x, z, w, h, |a, b, c, d| p(a, b, c, d))
        });
        dump_layer(&mut lines, "T3_addisland1", &*t3);
        let p = Rc::clone(&t3);
        let t4 = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            zoom_map(ws, 2001, x, z, w, h, |a, b, c, d| p(a, b, c, d))
        });
        dump_layer(&mut lines, "T4_zoom2001", &*t4);
        let p = Rc::clone(&t4);
        let t5 = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            add_island_map(ws, 2, x, z, w, h, |a, b, c, d| p(a, b, c, d))
        });
        dump_layer(&mut lines, "T5_addisland2", &*t5);
        let p = Rc::clone(&t5);
        let t6 = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            add_island_map(ws, 50, x, z, w, h, |a, b, c, d| p(a, b, c, d))
        });
        dump_layer(&mut lines, "T6_addisland50", &*t6);
        let p = Rc::clone(&t6);
        let t7 = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            add_island_map(ws, 70, x, z, w, h, |a, b, c, d| p(a, b, c, d))
        });
        dump_layer(&mut lines, "T7_addisland70", &*t7);
        let p = Rc::clone(&t7);
        let t8 = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            remove_too_much_ocean_map(ws, x, z, w, h, |a, b, c, d| p(a, b, c, d))
        });
        dump_layer(&mut lines, "T8_rmtmo2", &*t8);
        let p = Rc::clone(&t8);
        let t9 = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            add_snow_map(ws, 2, x, z, w, h, |a, b, c, d| p(a, b, c, d))
        });
        dump_layer(&mut lines, "T9_addsnow2", &*t9);
        let p = Rc::clone(&t9);
        let t10 = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            add_island_map(ws, 3, x, z, w, h, |a, b, c, d| p(a, b, c, d))
        });
        dump_layer(&mut lines, "T10_addisland3", &*t10);
        let p = Rc::clone(&t10);
        let t11 = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            edge_map(ws, 2, EdgeMode::CoolWarm, (x, z, w, h), |a, b, c, d| {
                p(a, b, c, d)
            })
        });
        dump_layer(&mut lines, "T11_edge2a", &*t11);
        let p = Rc::clone(&t11);
        let t12 = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            edge_map(ws, 2, EdgeMode::HeatIce, (x, z, w, h), |a, b, c, d| {
                p(a, b, c, d)
            })
        });
        dump_layer(&mut lines, "T12_edge2b", &*t12);
        let p = Rc::clone(&t12);
        let t13 = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            edge_map(ws, 3, EdgeMode::Special, (x, z, w, h), |a, b, c, d| {
                p(a, b, c, d)
            })
        });
        dump_layer(&mut lines, "T13_edge3c", &*t13);
        let p = Rc::clone(&t13);
        let t14 = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            zoom_map(ws, 2002, x, z, w, h, |a, b, c, d| p(a, b, c, d))
        });
        dump_layer(&mut lines, "T14_zoom2002", &*t14);
        let p = Rc::clone(&t14);
        let t15 = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            zoom_map(ws, 2003, x, z, w, h, |a, b, c, d| p(a, b, c, d))
        });
        dump_layer(&mut lines, "T15_zoom2003", &*t15);
        let p = Rc::clone(&t15);
        let t16 = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            add_island_map(ws, 4, x, z, w, h, |a, b, c, d| p(a, b, c, d))
        });
        dump_layer(&mut lines, "T16_addisland4", &*t16);
        let p = Rc::clone(&t16);
        let t17 = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            add_mushroom_island_map(ws, 5, x, z, w, h, |a, b, c, d| p(a, b, c, d))
        });
        dump_layer(&mut lines, "T17_amushroom5", &*t17);
        let p = Rc::clone(&t17);
        let trunk = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            deep_ocean_map(x, z, w, h, |a, b, c, d| p(a, b, c, d))
        });
        dump_layer(&mut lines, "T18_trunk_deepocean", &*trunk);

        let t = Rc::clone(&trunk);
        let b1 = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            biome_map(
                BiomeLayer::new(ws, 200, BiomeWorldType::Default),
                x,
                z,
                w,
                h,
                |a, b, c, d| t(a, b, c, d),
            )
        });
        dump_layer(&mut lines, "B1_biome200", &*b1);
        let p = Rc::clone(&b1);
        let b2 = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            zoom_map(ws, 1000, x, z, w, h, |a, b, c, d| p(a, b, c, d))
        });
        dump_layer(&mut lines, "B2_zoom1000", &*b2);
        let p = Rc::clone(&b2);
        let b3 = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            zoom_map(ws, 1001, x, z, w, h, |a, b, c, d| p(a, b, c, d))
        });
        dump_layer(&mut lines, "B3_zoom1001", &*b3);
        let p = Rc::clone(&b3);
        let biome_side = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            biome_edge_map(ws, 1000, x, z, w, h, |a, b, c, d| p(a, b, c, d))
        });
        dump_layer(&mut lines, "B4_biomeedge", &*biome_side);

        let t = Rc::clone(&trunk);
        let river_init = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            river_init_map(ws, 100, x, z, w, h, |a, b, c, d| t(a, b, c, d))
        });
        dump_layer(&mut lines, "RI_riverinit100", &*river_init);
        let p = Rc::clone(&river_init);
        let rz1 = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            zoom_map(0, 0, x, z, w, h, |a, b, c, d| p(a, b, c, d))
        });
        dump_layer(&mut lines, "RIz1_zoom", &*rz1);
        let p = Rc::clone(&rz1);
        let rz2 = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            zoom_map(0, 0, x, z, w, h, |a, b, c, d| p(a, b, c, d))
        });
        dump_layer(&mut lines, "RIz2_zoom", &*rz2);

        let b = Rc::clone(&biome_side);
        let r = Rc::clone(&rz2);
        let hills = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            hills_map(
                ws,
                1000,
                x,
                z,
                w,
                h,
                |a, c, d, e| b(a, c, d, e),
                |a, c, d, e| r(a, c, d, e),
            )
        });
        dump_layer(&mut lines, "H_hills1000", &*hills);
        let p = Rc::clone(&hills);
        let rare = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            rare_biome_map(ws, 1001, x, z, w, h, |a, b, c, d| p(a, b, c, d))
        });
        dump_layer(&mut lines, "R_rare1001", &*rare);
        let p = Rc::clone(&rare);
        let z0 = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            zoom_map(ws, 1000, x, z, w, h, |a, b, c, d| p(a, b, c, d))
        });
        dump_layer(&mut lines, "Z0_zoom1000", &*z0);
        let p = Rc::clone(&z0);
        let z0a = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            add_island_map(ws, 3, x, z, w, h, |a, b, c, d| p(a, b, c, d))
        });
        dump_layer(&mut lines, "Z0a_addisland3", &*z0a);
        let p = Rc::clone(&z0a);
        let z1 = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            zoom_map(ws, 1001, x, z, w, h, |a, b, c, d| p(a, b, c, d))
        });
        dump_layer(&mut lines, "Z1_zoom1001", &*z1);
        let p = Rc::clone(&z1);
        let z1a = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            shore_map(ws, 1000, x, z, w, h, |a, b, c, d| p(a, b, c, d))
        });
        dump_layer(&mut lines, "Z1a_shore1000", &*z1a);
        let p = Rc::clone(&z1a);
        let z2 = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            zoom_map(ws, 1002, x, z, w, h, |a, b, c, d| p(a, b, c, d))
        });
        dump_layer(&mut lines, "Z2_zoom1002", &*z2);
        let p = Rc::clone(&z2);
        let z3 = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            zoom_map(ws, 1003, x, z, w, h, |a, b, c, d| p(a, b, c, d))
        });
        dump_layer(&mut lines, "Z3_zoom1003", &*z3);
        let p = Rc::clone(&z3);
        let biome_smooth = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            smooth_map(SmoothLayer::new(ws, 1000), x, z, w, h, |a, b, c, d| {
                p(a, b, c, d)
            })
        });
        dump_layer(&mut lines, "S_smooth1000", &*biome_smooth);

        let p = Rc::clone(&river_init);
        let rv1 = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            zoom_map(ws, 1000, x, z, w, h, |a, b, c, d| p(a, b, c, d))
        });
        dump_layer(&mut lines, "RV1_zoom", &*rv1);
        let p = Rc::clone(&rv1);
        let rv2 = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            zoom_map(ws, 1001, x, z, w, h, |a, b, c, d| p(a, b, c, d))
        });
        dump_layer(&mut lines, "RV2_zoom", &*rv2);
        let p = Rc::clone(&rv2);
        let rv3 = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            zoom_map(ws, 1000, x, z, w, h, |a, b, c, d| p(a, b, c, d))
        });
        dump_layer(&mut lines, "RV3_zoom", &*rv3);
        let p = Rc::clone(&rv3);
        let rv4 = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            zoom_map(ws, 1001, x, z, w, h, |a, b, c, d| p(a, b, c, d))
        });
        dump_layer(&mut lines, "RV4_zoom", &*rv4);
        let p = Rc::clone(&rv4);
        let rv5 = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            zoom_map(ws, 1002, x, z, w, h, |a, b, c, d| p(a, b, c, d))
        });
        dump_layer(&mut lines, "RV5_zoom", &*rv5);
        let p = Rc::clone(&rv5);
        let rv6 = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            zoom_map(ws, 1003, x, z, w, h, |a, b, c, d| p(a, b, c, d))
        });
        dump_layer(&mut lines, "RV_zoomed", &*rv6);
        let p = Rc::clone(&rv6);
        let rv_river = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            river_map(x, z, w, h, |a, b, c, d| p(a, b, c, d))
        });
        dump_layer(&mut lines, "RV_river1", &*rv_river);
        let p = Rc::clone(&rv_river);
        let rv_smooth = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            smooth_map(SmoothLayer::new(ws, 1000), x, z, w, h, |a, b, c, d| {
                p(a, b, c, d)
            })
        });
        dump_layer(&mut lines, "RV_smooth1000", &*rv_smooth);

        let biome_ref = Rc::clone(&biome_smooth);
        let river_ref = Rc::clone(&rv_smooth);
        let mix = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            river_mix_map(
                x,
                z,
                w,
                h,
                |a, b, c, d| biome_ref(a, b, c, d),
                |a, b, c, d| river_ref(a, b, c, d),
            )
        });
        dump_layer(&mut lines, "RM_mix", &*mix);
        let m = Rc::clone(&mix);
        let vor = Rc::new(move |x: i32, z: i32, w: usize, h: usize| {
            voronoi_zoom_map(ws, 10, x, z, w, h, |a, b, c, d| m(a, b, c, d))
        });
        dump_layer(&mut lines, "V_vor10", &*vor);

        for line in &lines {
            println!("{line}");
        }
    }

    /// Rule-table probe captured from the official jar: the real
    /// BiomeEdge/Shore/Hills/RareBiome classes driven over synthetic 5x5
    /// neighbourhoods (cardinal-pair sweeps plus random contexts) through
    /// a fake axn parent. One line per case:
    /// `LAYER;world_seed;cell_x;cell_z;out;biome_grid(;river_grid)`.
    const RULE_PROBE_1710: &str = include_str!("rule_probes_1710.txt");

    struct FakeGrid {
        cx: i32,
        cz: i32,
        vals: [i32; 25],
    }

    impl FakeGrid {
        fn sample(&self, x: i32, z: i32, w: usize, h: usize) -> Vec<i32> {
            let mut out = Vec::with_capacity(w * h);
            for dz in 0..h {
                for dx in 0..w {
                    let gx = x.wrapping_add(dx as i32).wrapping_sub(self.cx);
                    let gz = z.wrapping_add(dz as i32).wrapping_sub(self.cz);
                    out.push(if (-2..=2).contains(&gx) && (-2..=2).contains(&gz) {
                        self.vals[((gz + 2) as usize) * 5 + (gx + 2) as usize]
                    } else {
                        0
                    });
                }
            }
            out
        }
    }

    fn parse_grid(text: &str) -> [i32; 25] {
        let mut vals = [0_i32; 25];
        for (i, part) in text.split(',').enumerate() {
            vals[i] = part.parse().expect("grid value");
        }
        vals
    }

    #[test]
    fn rule_layers_match_official_jar_rule_probe() {
        let mut counts = [0_u32; 4];
        for line in RULE_PROBE_1710.lines().filter(|l| !l.trim().is_empty()) {
            let fields: Vec<&str> = line.split(';').collect();
            let (ws, cx, cz, want) = (
                fields[1].parse::<i64>().expect("ws"),
                fields[2].parse::<i32>().expect("cx"),
                fields[3].parse::<i32>().expect("cz"),
                fields[4].parse::<i32>().expect("out"),
            );
            let bg = FakeGrid {
                cx,
                cz,
                vals: parse_grid(fields[5]),
            };
            let got = match fields[0] {
                "AXE" => {
                    counts[0] += 1;
                    biome_edge_map(ws, 1000, cx, cz, 1, 1, |x, z, w, h| bg.sample(x, z, w, h))[0]
                }
                "AXW" => {
                    counts[1] += 1;
                    shore_map(ws, 1000, cx, cz, 1, 1, |x, z, w, h| bg.sample(x, z, w, h))[0]
                }
                "AXR" => {
                    counts[2] += 1;
                    let rg = FakeGrid {
                        cx,
                        cz,
                        vals: parse_grid(fields[6]),
                    };
                    hills_map(
                        ws,
                        1000,
                        cx,
                        cz,
                        1,
                        1,
                        |x, z, w, h| bg.sample(x, z, w, h),
                        |x, z, w, h| rg.sample(x, z, w, h),
                    )[0]
                }
                "AXQ" => {
                    counts[3] += 1;
                    rare_biome_map(ws, 1001, cx, cz, 1, 1, |x, z, w, h| bg.sample(x, z, w, h))[0]
                }
                other => panic!("unknown rule probe layer {other}"),
            };
            assert_eq!(got, want, "rule probe mismatch: {line}");
        }
        assert_eq!(counts, [6362, 6362, 6362, 6362]);
    }

    #[test]
    fn vanilla_chain_goldens_match_official_jar() {
        let mut checked = 0;
        for line in GOLDEN_1710.lines().filter(|l| !l.trim().is_empty()) {
            let (kind, seed, x, z, w, h, expected) = parse_line(line);
            assert_eq!(expected.len(), w * h, "{kind} {seed} {x} {z}");
            let got = match kind {
                "MIX" => default_biomes(seed, x, z, w, h),
                "VOR" => default_biomes_fine(seed, x, z, w, h),
                other => panic!("unknown golden kind {other}"),
            };
            let mismatch = got
                .iter()
                .zip(&expected)
                .position(|(a, b)| a != b)
                .unwrap_or(usize::MAX);
            assert!(
                got == expected,
                "{kind} seed={seed} region=({x},{z},{w},{h}) first mismatch at cell \
                 {mismatch}: got {} expected {}",
                got.get(mismatch).copied().unwrap_or(i32::MIN),
                expected.get(mismatch).copied().unwrap_or(i32::MIN),
            );
            checked += 1;
        }
        assert_eq!(checked, 90, "all 90 golden regions must run");
    }

    /// Debug aid: prints VOR/MIX/PW grids in the GapProbe oracle format for
    /// the `GAP_DUMP=seed,x,z,w,h` environment variable. Ignored by default.
    #[test]
    #[ignore = "manual bisection aid; run with GAP_DUMP set and --nocapture"]
    fn gap_dump_matches_probe_format() {
        let spec = std::env::var("GAP_DUMP").expect("set GAP_DUMP=seed,x,z,w,h");
        let f: Vec<i64> = spec.split(',').map(|s| s.parse().expect("int")).collect();
        let (seed, x, z) = (f[0], f[1] as i32, f[2] as i32);
        let (w, h) = (f[3] as usize, f[4] as usize);
        let bx = (x - 2) >> 2;
        let bz = (z - 2) >> 2;
        let k = (w >> 2) + 2;
        let l = (h >> 2) + 2;
        println!("WINDOW:{bx},{bz},{k},{l}");
        for (name, got) in [
            ("VOR", default_biomes_fine(seed, x, z, w, h)),
            ("MIX", default_biomes(seed, x, z, w, h)),
            ("PW", default_biomes(seed, bx, bz, k, l)),
        ] {
            println!(
                "{name}:{}",
                got.iter().map(i32::to_string).collect::<Vec<_>>().join(",")
            );
        }
    }
}
