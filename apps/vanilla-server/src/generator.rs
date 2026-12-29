//! IRW5-a: the opt-in generator identity (docs/72), and IRW5-b: the on-disk
//! identity binding sidecar (docs/73).
//!
//! Every IRW1-4 world has always generated with the IRW4 feature generator,
//! which is explicitly *not* Mojang's 1.7.10 terrain algorithm (the
//! [`crate::worldgen`] module note). The CLI `--generator` flag names which
//! generator owns a launch, so the jar-verified terrain chain (the unwired
//! [`crate::worldgen::genlayer`] biome graph and [`crate::worldgen::noise`]
//! foundation, docs/64 A01/A02) can later be selected deliberately instead
//! of silently replacing saved-world generation.
//!
//! In this build both foundations exist but nothing consumes them, so the
//! `vanilla` identity is parsed, validated and then refused fail-closed:
//! booting it here would relabel IRW4 terrain as vanilla terrain, which is
//! exactly the contract lie the envelope system refuses elsewhere.
use serde::Deserialize;
use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};

/// Generator identities the `--generator` grammar accepts. Only
/// [`GeneratorId::Irw4`] can boot; [`GeneratorId::Vanilla`] is reserved for
/// the IRW5 terrain chain and refuses until that chain lands (docs/72).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GeneratorId {
    /// The shipped IRW4 deterministic feature generator (current behavior,
    /// the identity of every stored IRW1-4 world).
    Irw4,
    /// Reserved for the jar-verified 1.7.10 terrain chain: GenLayer biomes
    /// plus the bit-exact noise foundation, unwired in this build.
    Vanilla,
}

impl GeneratorId {
    /// Strict grammar: exact lowercase names, no aliases and no case
    /// folding. A misspelling must refuse, never silently fall back to the
    /// default identity.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "irw4" => Some(Self::Irw4),
            "vanilla" => Some(Self::Vanilla),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Irw4 => "irw4",
            Self::Vanilla => "vanilla",
        }
    }

    /// A launch proceeds only when this build can actually generate what the
    /// identity names. IRW4 is the whole current product; `vanilla` refuses
    /// rather than producing IRW4 terrain under a vanilla label.
    pub fn boot_allowed(self) -> io::Result<()> {
        match self {
            Self::Irw4 => Ok(()),
            Self::Vanilla => Err(io::Error::new(
                ErrorKind::Unsupported,
                format!(
                    "generator '{}' is reserved for the IRW5 terrain chain (docs/72): \
                     the jar-verified GenLayer and noise foundations are not wired into \
                     chunk generation in this build; refusing to relabel IRW4 terrain",
                    self.as_str()
                ),
            )),
        }
    }
}

/// IRW5-b (docs/73): the on-disk identity binding is a sibling sidecar of
/// the world file, following the `.mobs.json` family convention: a world at
/// `<dir>/<stem>.irw` binds its identity at `<dir>/<stem>.generator.json`.
pub const IDENTITY_SIDECAR_SUFFIX: &str = "generator.json";

/// The only bytes this build ever writes into a sidecar. No trailing
/// newline: a byte-for-byte comparison against this constant is the whole
/// write contract.
pub const IRW4_SIDECAR_BYTES: &[u8] = b"{\"v\":1,\"generator\":\"irw4\"}";

/// Anything bigger is not a binding but a forged or corrupt file.
const MAX_SIDECAR_BYTES: u64 = 4_096;

pub fn identity_sidecar_path(world_file: &Path) -> PathBuf {
    world_file.with_extension(IDENTITY_SIDECAR_SUFFIX)
}

/// Strictly read the identity bound to `world_file` (docs/73).
///
/// * sidecar absent => `Ok(None)`: worlds stored before IRW5-b stay IRW4
///   forever, and this function never creates the file for them;
/// * sidecar present => it must be exactly the `{"v":1,"generator":"<name>"}`
///   object: a symlink, a non-regular or oversized file, invalid JSON, a
///   missing or extra field, an unknown `v`, an unknown generator name, or a
///   disagreement with `requested` (the CLI `--generator`, if any) all refuse.
///
/// A `vanilla` binding refuses through [`GeneratorId::boot_allowed`] even
/// when no `--generator` was passed: this build cannot generate what that
/// file claims, so it refuses instead of relabeling IRW4 terrain.
pub fn bound_identity(
    world_file: &Path,
    requested: Option<GeneratorId>,
) -> io::Result<Option<GeneratorId>> {
    let sidecar = identity_sidecar_path(world_file);
    let meta = match fs::symlink_metadata(&sidecar) {
        Ok(meta) => meta,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !meta.is_file() || meta.len() > MAX_SIDECAR_BYTES {
        return Err(identity_error(
            &sidecar,
            "must be a regular file of at most 4 KiB",
        ));
    }
    let content = fs::read(&sidecar)?;
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Binding {
        v: i64,
        generator: String,
    }
    let parsed: Binding = serde_json::from_slice(&content).map_err(|_| {
        identity_error(
            &sidecar,
            "is not exactly one {\"v\":1,\"generator\":\"...\"} object",
        )
    })?;
    if parsed.v != 1 {
        return Err(identity_error(
            &sidecar,
            &format!("carries unsupported binding version {}", parsed.v),
        ));
    }
    let bound = GeneratorId::parse(&parsed.generator)
        .ok_or_else(|| identity_error(&sidecar, "names an unknown generator"))?;
    if let Some(requested) = requested {
        if requested != bound {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                format!(
                    "generator identity mismatch: --generator {} disagrees with the {} \
                     binding in {}; a stored world is never rebound (docs/73)",
                    requested.as_str(),
                    bound.as_str(),
                    sidecar.display()
                ),
            ));
        }
    }
    bound.boot_allowed()?;
    Ok(Some(bound))
}

/// Bind a brand-new world to IRW4 (docs/73). Create-only: called only where
/// the launch has just created the world file itself, so a fresh sidecar is
/// always truthful. An existing sidecar is never rewritten or "repaired"; it
/// must already be a valid `irw4` binding, or the launch refuses.
pub fn bind_new_world(world_file: &Path) -> io::Result<()> {
    let sidecar = identity_sidecar_path(world_file);
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&sidecar)
    {
        Ok(mut file) => {
            file.write_all(IRW4_SIDECAR_BYTES)?;
            file.sync_all()
        }
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            bound_identity(world_file, Some(GeneratorId::Irw4)).map(|_| ())
        }
        Err(error) => Err(error),
    }
}

fn identity_error(sidecar: &Path, reason: &str) -> io::Error {
    io::Error::new(
        ErrorKind::InvalidData,
        format!(
            "generator identity sidecar {} {}: forged or corrupt bindings refuse (docs/73)",
            sidecar.display(),
            reason
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generator_grammar_accepts_only_the_two_registered_names() {
        assert_eq!(GeneratorId::parse("irw4"), Some(GeneratorId::Irw4));
        assert_eq!(GeneratorId::parse("vanilla"), Some(GeneratorId::Vanilla));
        // No aliases, no case folding, no blank, no future names: a typo or
        // an unwired identity must refuse, not default to IRW4.
        for rejected in [
            "",
            " ",
            "irw4 ",
            " irw4",
            "IRW4",
            "Irw4",
            "vanilla ",
            "Vanilla",
            " VANILLA",
            "irw5",
            "irw1",
            "flat",
            "default",
            "DEFAULT",
            "minecraft",
            "largeBiomes",
        ] {
            assert_eq!(GeneratorId::parse(rejected), None, "{rejected:?}");
        }
        for id in [GeneratorId::Irw4, GeneratorId::Vanilla] {
            assert_eq!(GeneratorId::parse(id.as_str()), Some(id));
        }
    }

    #[test]
    fn vanilla_identity_boots_fail_closed_until_the_terrain_chain_lands() {
        GeneratorId::Irw4
            .boot_allowed()
            .expect("irw4 is the shipped generator");
        let error = GeneratorId::Vanilla
            .boot_allowed()
            .expect_err("vanilla must not boot while unwired");
        assert_eq!(error.kind(), ErrorKind::Unsupported);
        let message = error.to_string();
        assert!(
            message.contains("docs/72") && message.contains("relabel"),
            "{message}"
        );
    }

    struct Scratch {
        root: PathBuf,
    }

    impl Scratch {
        fn new(tag: &str) -> Self {
            static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let root = std::env::temp_dir().join(format!(
                "ir1710-irw5b-{}-{}-{tag}",
                std::process::id(),
                SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            fs::create_dir_all(&root).expect("scratch dir");
            Self { root }
        }

        fn world(&self) -> PathBuf {
            let file = self.root.join("world.irw");
            fs::write(&file, b"IRW1\0\0\0\0").expect("world file");
            file
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            if std::thread::panicking() {
                eprintln!("retained irw5b scratch: {}", self.root.display());
            } else {
                let _ = fs::remove_dir_all(&self.root);
            }
        }
    }

    #[test]
    fn sidecar_path_follows_the_sibling_extension_family() {
        assert_eq!(
            identity_sidecar_path(Path::new("saves/world.irw")),
            PathBuf::from("saves/world.generator.json")
        );
        assert_eq!(
            identity_sidecar_path(Path::new("worlds/DIM-1/nether.irw")),
            PathBuf::from("worlds/DIM-1/nether.generator.json")
        );
    }

    #[test]
    fn binding_a_new_world_writes_exactly_the_irw4_bytes() {
        let scratch = Scratch::new("bind");
        let world = scratch.world();
        bind_new_world(&world).expect("first bind");
        let sidecar = identity_sidecar_path(&world);
        assert_eq!(fs::read(&sidecar).unwrap(), IRW4_SIDECAR_BYTES);
        assert_eq!(IRW4_SIDECAR_BYTES, b"{\"v\":1,\"generator\":\"irw4\"}");
        assert_eq!(
            bound_identity(&world, None).unwrap(),
            Some(GeneratorId::Irw4)
        );
        assert_eq!(
            bound_identity(&world, Some(GeneratorId::Irw4)).unwrap(),
            Some(GeneratorId::Irw4)
        );
        // Re-binding (a resumed launch that re-runs its create step) must
        // neither rewrite nor widen what the existing file says.
        bind_new_world(&world).expect("re-bind of a valid binding");
        assert_eq!(fs::read(&sidecar).unwrap(), IRW4_SIDECAR_BYTES);
        let mismatch = bound_identity(&world, Some(GeneratorId::Vanilla))
            .expect_err("a flag may not rebind a stored world");
        assert_eq!(mismatch.kind(), ErrorKind::PermissionDenied);
        assert!(mismatch.to_string().contains("mismatch"), "{mismatch}");
    }

    #[test]
    fn absent_sidecar_means_irw4_and_reading_never_creates_it() {
        let scratch = Scratch::new("absent");
        let world = scratch.world();
        assert_eq!(bound_identity(&world, None).unwrap(), None);
        assert_eq!(
            bound_identity(&world, Some(GeneratorId::Irw4)).unwrap(),
            None
        );
        assert!(
            !identity_sidecar_path(&world).exists(),
            "an existing pre-IRW5-b world must never gain a sidecar by being read"
        );
    }

    #[test]
    fn forged_or_malformed_bindings_refuse_and_are_never_rewritten() {
        let forged: [&[u8]; 12] = [
            b"",
            b"not json",
            b"{\"v\":1,\"generator\":\"irw4\"} trailing",
            b"{\"v\":2,\"generator\":\"irw4\"}",
            b"{\"v\":0,\"generator\":\"irw4\"}",
            b"{\"v\":\"1\",\"generator\":\"irw4\"}",
            b"{\"v\":1.5,\"generator\":\"irw4\"}",
            b"{\"v\":1}",
            b"{\"generator\":\"irw4\"}",
            b"{\"v\":1,\"generator\":\"irw4\",\"extra\":true}",
            b"{\"v\":1,\"generator\":\"IRW4\"}",
            b"{\"v\":1,\"generator\":\"irw4 \"}",
        ];
        for payload in forged {
            let scratch = Scratch::new("forged");
            let world = scratch.world();
            let sidecar = identity_sidecar_path(&world);
            fs::write(&sidecar, payload).unwrap();
            let read =
                bound_identity(&world, None).expect_err("forged binding must refuse the boot");
            assert!(
                read.to_string().contains("docs/73"),
                "refusal must cite the contract: {read}"
            );
            // A create-only bind must refuse too, and must not repair it.
            let bind =
                bind_new_world(&world).expect_err("bind must not overwrite a forged binding");
            assert!(bind.to_string().contains("docs/73"), "{bind}");
            assert_eq!(fs::read(&sidecar).unwrap(), payload, "{payload:?}");
        }
        // Oversized is a forgery too, checked before the content is parsed.
        let scratch = Scratch::new("oversize");
        let world = scratch.world();
        let sidecar = identity_sidecar_path(&world);
        fs::write(&sidecar, vec![b' '; MAX_SIDECAR_BYTES as usize + 1]).unwrap();
        assert!(bound_identity(&world, None).is_err());
    }

    #[test]
    fn a_bound_vanilla_refuses_even_without_a_flag() {
        let scratch = Scratch::new("vanilla-bound");
        let world = scratch.world();
        let sidecar = identity_sidecar_path(&world);
        fs::write(&sidecar, b"{\"v\":1,\"generator\":\"vanilla\"}").unwrap();
        // No --generator at all: this build cannot honor the claim (docs/72).
        let unflagged = bound_identity(&world, None).expect_err("vanilla must refuse");
        assert_eq!(unflagged.kind(), ErrorKind::Unsupported);
        assert!(unflagged.to_string().contains("docs/72"), "{unflagged}");
        // With --generator irw4 the file disagrees: never rebind, refuse.
        let flagged = bound_identity(&world, Some(GeneratorId::Irw4))
            .expect_err("a mismatched binding must refuse");
        assert!(flagged.to_string().contains("mismatch"), "{flagged}");
        assert_eq!(
            fs::read(&sidecar).unwrap(),
            b"{\"v\":1,\"generator\":\"vanilla\"}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_sidecar_is_a_forgery_not_a_binding() {
        let scratch = Scratch::new("symlink");
        let world = scratch.world();
        fs::write(scratch.root.join("decoy.json"), IRW4_SIDECAR_BYTES).unwrap();
        std::os::unix::fs::symlink(
            scratch.root.join("decoy.json"),
            identity_sidecar_path(&world),
        )
        .unwrap();
        assert!(bound_identity(&world, None).is_err());
    }

    const GOLDENS: &str = include_str!("worldgen/genlayer/goldens_1710.txt");

    fn golden_vor(seed: i64, x: i32, z: i32) -> (usize, usize, Vec<i32>) {
        for line in GOLDENS.lines().filter(|l| l.starts_with("VOR ")) {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f[1].parse::<i64>() == Ok(seed)
                && f[2].parse::<i32>() == Ok(x)
                && f[3].parse::<i32>() == Ok(z)
            {
                let w: usize = f[4].parse().expect("w");
                let h: usize = f[5].parse().expect("h");
                // Same handling as chain.rs: tolerate the harness' empty and
                // stale tail entries, keep only the w*h real answers.
                let values: Vec<i32> = f[6]
                    .split(',')
                    .filter(|v| !v.is_empty())
                    .take(w * h)
                    .map(|v| v.parse().expect("value"))
                    .collect();
                return (w, h, values);
            }
        }
        panic!("no VOR golden for seed={seed} region=({x},{z})");
    }

    fn golden_seeds() -> Vec<i64> {
        let mut seeds: Vec<i64> = GOLDENS
            .lines()
            .filter(|l| l.starts_with("VOR "))
            .map(|l| {
                l.split_whitespace()
                    .nth(1)
                    .expect("seed")
                    .parse()
                    .expect("seed")
            })
            .collect();
        seeds.sort_unstable();
        seeds.dedup();
        seeds
    }

    #[test]
    fn chunk_biome_grids_match_the_jar_goldens_for_every_golden_seed() {
        assert!(golden_seeds().len() >= 9, "expected the full golden set");
        for seed in golden_seeds() {
            // The 32x32 VOR region at (0,0) tiles chunks (0..1, 0..1).
            let (w, h, region) = golden_vor(seed, 0, 0);
            assert_eq!((w, h), (32, 32));
            for (cx, cz) in [(0usize, 0usize), (1, 0), (0, 1), (1, 1)] {
                let grid = crate::worldgen::genlayer::chunk_biome_grid(seed, cx as i32, cz as i32);
                for dz in 0..16 {
                    for dx in 0..16 {
                        let want = region[(cz * 16 + dz) * 32 + (cx * 16 + dx)];
                        assert_eq!(
                            i32::from(grid[dz * 16 + dx]),
                            want,
                            "seed {seed} chunk ({cx},{cz}) column ({dx},{dz})"
                        );
                    }
                }
            }
            // The 16x16 VOR region at (i32::MIN, i32::MIN) is exactly one
            // chunk: this pins chunk (-134217728,-134217728), the negative
            // corner where chunk*16 must wrap as Java ints do.
            let (w, h, corner) = golden_vor(seed, i32::MIN, i32::MIN);
            assert_eq!((w, h), (16, 16));
            let grid =
                crate::worldgen::genlayer::chunk_biome_grid(seed, -134_217_728, -134_217_728);
            for i in 0..256 {
                assert_eq!(
                    i32::from(grid[i]),
                    corner[i],
                    "seed {seed} i32::MIN-corner chunk cell {i}"
                );
            }
        }
    }

    #[test]
    fn chunk_biome_grid_agrees_with_an_overlapping_golden_window() {
        // Chunk (0,0) also sits inside the VOR region (-15,-15,32,32); the
        // same pure function must answer identically from either window.
        for seed in golden_seeds() {
            let (w, h, region) = golden_vor(seed, -15, -15);
            assert_eq!((w, h), (32, 32));
            let grid = crate::worldgen::genlayer::chunk_biome_grid(seed, 0, 0);
            for dz in 0..16 {
                for dx in 0..16 {
                    let want = region[(dz + 15) * 32 + (dx + 15)];
                    assert_eq!(
                        i32::from(grid[dz * 16 + dx]),
                        want,
                        "seed {seed} chunk (0,0) column ({dx},{dz})"
                    );
                }
            }
        }
    }
}
