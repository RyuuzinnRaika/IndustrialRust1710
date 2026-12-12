//! 1.7.10 biome registry facts shared by the BiomeEdge, Hills and Shore
//! layers: biome classes, oceanic membership, snow enablement, temperature
//! categories and the vanilla `biomesEqualOrMesaPlateau` comparison.
//!
//! These helpers mirror the default 1.7.10 registry as shipped by Mojang.
//! The base table (`biome_class`) covers IDs 0..=39; the full
//! `registry_class` also covers the mutated variants (129..=134, 140, 149,
//! 151, 155..=158, 160..=167), which the Hills and RareBiome `+128` mirrors
//! write into the downstream layers. Semantics were verified against the
//! official 1.7.10 server bytecode and reflective registry probes; nothing
//! here is wired into the persisted IRW4 generator.

/// Biome classes the 1.7.10 layers distinguish through `isEqualTo`, which
/// compares the concrete `BiomeGenBase` subclass rather than the ID.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum BiomeClass {
    Ocean,
    Plains,
    Desert,
    Hills,
    Forest,
    Taiga,
    Swamp,
    River,
    Hell,
    Sky,
    Snow,
    Mushroom,
    Beach,
    Jungle,
    StoneBeach,
    Savanna,
    Mesa,
}

use BiomeClass::*;

/// Class of a registered biome, or `None` for an unregistered ID. In 1.7.10
/// Birch Forest variants share `BiomeGenForest` and Mega/Cold Taiga variants
/// share `BiomeGenTaiga`, which the edge and hill rules rely on.
pub(super) fn biome_class(id: i32) -> Option<BiomeClass> {
    let class = match id {
        0 | 10 | 24 => Ocean,
        1 => Plains,
        2 | 17 => Desert,
        3 | 20 | 34 => Hills,
        4 | 18 | 27 | 28 | 29 => Forest,
        5 | 19 | 30 | 31 | 32 | 33 => Taiga,
        6 => Swamp,
        7 | 11 => River,
        8 => Hell,
        9 => Sky,
        12 | 13 => Snow,
        14 | 15 => Mushroom,
        16 | 26 => Beach,
        21..=23 => Jungle,
        25 => StoneBeach,
        35 | 36 => Savanna,
        37..=39 => Mesa,
        _ => return None,
    };
    Some(class)
}

/// Exact `getBiome(id).getBiomeClass()` groups of the 1.7.10 jar registry,
/// including the mutated variants. A reflective probe of the official jar
/// (`axn.a(II)` = `isSameBiomeClass`) shows every mutated biome answers with
/// its *base* biome class, e.g. Mutated Mesa 165 is Mesa class and Mutated
/// Jungle 151 is `BiomeGenJungle`. `GenLayerShore`'s class checks and
/// `isSameBiomeClass` see these IDs because the Hills/RareBiome `+128`
/// mirrors feed them into the downstream zooms.
pub(super) fn registry_class(id: i32) -> Option<BiomeClass> {
    let class = match id {
        0 | 10 | 24 => Ocean,
        1 | 129 => Plains,
        2 | 17 | 130 => Desert,
        3 | 20 | 34 | 131 | 162 => Hills,
        4 | 18 | 27 | 28 | 29 | 132 | 155 | 156 | 157 => Forest,
        5 | 19 | 30 | 31 | 32 | 33 | 133 | 158 | 160 | 161 => Taiga,
        6 | 134 => Swamp,
        7 | 11 => River,
        8 => Hell,
        9 => Sky,
        12 | 13 | 140 => Snow,
        14 | 15 => Mushroom,
        16 | 26 => Beach,
        21..=23 | 149 | 151 => Jungle,
        25 => StoneBeach,
        35 | 36 | 163 | 164 => Savanna,
        37..=39 | 165 | 166 | 167 => Mesa,
        _ => return None,
    };
    Some(class)
}

/// `GenLayer.isBiomeOceanic`: Ocean, Deep Ocean and Frozen Ocean.
pub(super) fn is_biome_oceanic(id: i32) -> bool {
    matches!(id, 0 | 24 | 10)
}

/// Biomes whose `getEnableSnow()` flag is set in the 1.7.10 registry
/// (reflective jar probe of `ahu.j()`: includes Mutated Ice Plains 140 and
/// Mutated Cold Taiga 158).
pub(super) fn enables_snow(id: i32) -> bool {
    matches!(id, 10 | 11 | 12 | 13 | 26 | 30 | 31 | 140 | 158)
}

/// Whether `BiomeGenBase.getBiome(id)` yields a non-null biome, which is what
/// the Hills `+128` probes and `canBiomesBeNeighbors` null checks observe.
/// IDs outside the 256-slot table log "out of bounds" and resolve to Ocean.
pub(super) fn biome_present(id: i32) -> bool {
    if (0..=255).contains(&id) {
        biome_class(id).is_some()
    } else {
        true
    }
}

/// IDs whose `getBiomeGenById` table slot is non-null in the 1.7.10 jar,
/// base biomes plus the mutated variants (captured reflectively from the
/// official registry: 129..=134, 140, 149, 151, 155..=158, 160..=167).
/// This is what the Hills `getBiome(id + 128)` probes test for.
pub(super) fn biome_registered(id: i32) -> bool {
    matches!(
        id,
        0..=39 | 129..=134 | 140 | 149 | 151 | 155..=158 | 160..=167
    )
}

/// Java `getTempCategory()` buckets. The 1.7.10 enum declares four constants
/// (`OCEAN, COLD, MEDIUM, WARM`); membership was read from the official
/// registry at runtime, so this is the exact partition, not a temperature
/// float recomputation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TempCategory {
    Ocean,
    Cold,
    Medium,
    Warm,
}

fn temp_category(id: i32) -> Option<TempCategory> {
    if !biome_present(id) {
        return None;
    }
    Some(if matches!(id, 0 | 10 | 24) {
        TempCategory::Ocean
    } else if matches!(id, 11 | 12 | 13 | 26 | 30 | 31) {
        TempCategory::Cold
    } else if matches!(id, 2 | 8 | 17 | 35 | 36 | 37 | 38 | 39) {
        TempCategory::Warm
    } else {
        // 1, 3, 4, 5, 6, 7, 9, 14, 15, 16, 18, 19, 20, 21, 22, 23, 25,
        // 27, 28, 29, 32, 33, 34
        TempCategory::Medium
    })
}

/// `GenLayer.biomesEqualOrMesaPlateau`. The Mesa-plateau short-circuit makes
/// this asymmetric: plateaus equal each other, but a plain Mesa (37) is not
/// "equal" to a plateau through that branch; it matches via class equality
/// when 37 is the first argument only. The short-circuit tests the literal
/// IDs 38/39 only — Mutated Mesa 165 as the *first* argument instead joins
/// the Mesa class group (jar `axn.a(II)` probe: `165~38` true, `38~165`
/// false).
pub(super) fn biomes_equal_or_mesa_plateau(a: i32, b: i32) -> bool {
    if a == b {
        return true;
    }
    if a == 38 || a == 39 {
        return b == 38 || b == 39;
    }
    match (registry_class(a), registry_class(b)) {
        (Some(class_a), Some(class_b)) => class_a == class_b,
        _ => false,
    }
}

/// `GenLayerBiomeEdge.canBiomesBeNeighbors`. With the Extreme Hills target
/// (temperature 0.2 = MEDIUM) this only fails on unregistered neighbours, so
/// the rule that would emit Extreme Hills Edge (20) is dead in 1.7.10; the
/// full category logic is kept for auditability.
pub(super) fn can_biomes_be_neighbors(neighbor: i32, target: i32) -> bool {
    if biomes_equal_or_mesa_plateau(neighbor, target) {
        return true;
    }
    match (temp_category(neighbor), temp_category(target)) {
        (Some(a), Some(b)) => a == b || a == TempCategory::Medium || b == TempCategory::Medium,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mesa_plateau_comparison_is_asymmetric_as_in_java() {
        assert!(biomes_equal_or_mesa_plateau(38, 39));
        assert!(biomes_equal_or_mesa_plateau(39, 38));
        // a = 39 is a plateau, and 37 is not one.
        assert!(!biomes_equal_or_mesa_plateau(39, 37));
        // a = 37 is not a plateau, so class equality (Mesa) applies.
        assert!(biomes_equal_or_mesa_plateau(37, 38));
        assert!(!biomes_equal_or_mesa_plateau(38, 37));
    }

    #[test]
    fn class_equality_groups_match_the_1_7_10_registry() {
        // Birch variants are BiomeGenForest; Taiga variants share BiomeGenTaiga.
        assert!(biomes_equal_or_mesa_plateau(27, 4));
        assert!(biomes_equal_or_mesa_plateau(30, 32));
        assert!(!biomes_equal_or_mesa_plateau(4, 5));
        // Mutated variants answer with their base biome class (verified
        // against the official jar's `axn.a(II)` for every registered pair).
        assert!(biomes_equal_or_mesa_plateau(129, 1));
        assert!(biomes_equal_or_mesa_plateau(37, 165));
        assert!(biomes_equal_or_mesa_plateau(165, 38));
        assert!(biomes_equal_or_mesa_plateau(21, 151));
        assert!(biomes_equal_or_mesa_plateau(5, 158));
        // The 38/39 short-circuit stays literal, so 38 does not equal the
        // mutated mesas (asymmetric with `165~38` above).
        assert!(!biomes_equal_or_mesa_plateau(38, 165));
        assert!(!biomes_equal_or_mesa_plateau(2, 129));
    }

    #[test]
    fn extreme_hills_edge_rule_is_dead_for_registered_neighbours() {
        for id in 0..=39 {
            assert_eq!(can_biomes_be_neighbors(id, 3), biome_present(id), "id={id}");
        }
        // Unregistered slots fail exactly as the Java null check does.
        assert!(!can_biomes_be_neighbors(40, 3));
        assert!(!can_biomes_be_neighbors(129, 3));
    }

    #[test]
    fn unregistered_mirrors_are_absent_and_out_of_range_falls_back_to_ocean() {
        assert!(!biome_present(129));
        assert!(!biome_present(255));
        assert!(biome_present(256 + 1));
    }
}
