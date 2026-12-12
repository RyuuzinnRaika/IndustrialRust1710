//! Strict and bounded importer for snapshots created by this server's Anvil
//! exporter. Arbitrary Minecraft/Forge worlds are *not* supported: importing
//! them as sparse flat worlds could silently destroy terrain or tile entities.
//! All bytes are validated before a new IRW1 save can be published.
use crate::world::{self, World};
use fastnbt::ByteArray;
use flate2::{read::GzDecoder, read::ZlibDecoder};
use serde::Deserialize;
use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Read};
use std::path::Path;

const MAX_REGION_BYTES: u64 = 32 * 1024 * 1024;
const MAX_CHUNK_NBT: u64 = 2 * 1024 * 1024;
const MAX_LEVEL_DAT: u64 = 1024 * 1024;
const MAX_CHUNKS: usize = 256;
const MAX_REGIONS: usize = 256;

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}
fn wrap(err: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, err.to_string())
}

#[derive(Deserialize)]
struct SnapshotLevel {
    #[serde(rename = "Data")]
    data: SnapshotInfo,
}
#[derive(Deserialize)]
struct SnapshotInfo {
    #[serde(rename = "LevelName")]
    name: String,
    #[serde(rename = "generatorName")]
    generator: String,
    #[serde(rename = "version")]
    version: i32,
}
#[derive(Deserialize)]
struct ChunkRoot {
    #[serde(rename = "Level")]
    level: ChunkLevel,
}
#[derive(Deserialize)]
struct ChunkLevel {
    #[serde(rename = "xPos")]
    x: i32,
    #[serde(rename = "zPos")]
    z: i32,
    #[serde(rename = "Sections")]
    sections: Vec<ChunkSection>,
    #[serde(rename = "Entities", default)]
    entities: Vec<fastnbt::Value>,
    #[serde(rename = "TileEntities", default)]
    tile_entities: Vec<fastnbt::Value>,
    #[serde(rename = "TileTicks", default)]
    tile_ticks: Vec<fastnbt::Value>,
}
#[derive(Deserialize)]
struct ChunkSection {
    #[serde(rename = "Y")]
    y: i8,
    #[serde(rename = "Blocks")]
    blocks: ByteArray,
    #[serde(rename = "Data")]
    metadata: ByteArray,
    #[serde(rename = "Add", default)]
    add: Option<ByteArray>,
}

fn bounded_read(path: &Path, max: u64) -> io::Result<Vec<u8>> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.file_type().is_file() || meta.len() > max {
        return Err(invalid("Anvil input file type or size is not supported"));
    }
    let raw = fs::read(path)?;
    if raw.len() as u64 > max {
        return Err(invalid("Anvil input grew beyond its permitted size"));
    }
    Ok(raw)
}
fn bounded_decompress<R: Read>(decoder: R, max: u64) -> io::Result<Vec<u8>> {
    let mut decoded = Vec::new();
    decoder.take(max + 1).read_to_end(&mut decoded)?;
    if decoded.len() as u64 > max {
        return Err(invalid("NBT decompression limit exceeded"));
    }
    Ok(decoded)
}
fn snapshot_marker(source: &Path) -> io::Result<()> {
    let _ = crate::level_dat::read_level_file(&source.join("level.dat"))?;
    let level = bounded_read(&source.join("level.dat"), MAX_LEVEL_DAT)?;
    let bytes = bounded_decompress(GzDecoder::new(&level[..]), MAX_LEVEL_DAT)?;
    // Iterative nesting/length bound before fastnbt's recursive decoder.
    crate::legacy_nbt::bounded_nbt(&bytes)?;
    let root: SnapshotLevel = fastnbt::from_bytes(&bytes).map_err(wrap)?;
    if root.data.name != "IndustrialRust1710 Export"
        || root.data.generator != "flat"
        || root.data.version != 19133
    {
        return Err(invalid("not an IndustrialRust1710 flat Anvil export"));
    }
    Ok(())
}

fn region_coords(name: &str) -> io::Result<(i32, i32)> {
    let fields: Vec<_> = name.split('.').collect();
    if fields.len() != 4 || fields[0] != "r" || fields[3] != "mca" {
        return Err(invalid("unsupported region filename"));
    }
    let x = fields[1]
        .parse::<i32>()
        .map_err(|_| invalid("invalid region x"))?;
    let z = fields[2]
        .parse::<i32>()
        .map_err(|_| invalid("invalid region z"))?;
    // A region is 32 chunks across. Imported blocks must lie within the
    // server's bounded sparse world.
    let region_limit = world::WORLD_LIMIT / 16 / 32;
    if !(-region_limit..region_limit).contains(&x) || !(-region_limit..region_limit).contains(&z) {
        return Err(invalid("region outside bounded flat world"));
    }
    Ok((x, z))
}

fn decode_chunk(world: &mut World, nbt: &[u8], cx: i32, cz: i32) -> io::Result<()> {
    // Shared Minecraft 1.7.10 legacy NBT validation before the strict,
    // self-export-only IRW import conversion below.
    let _ = crate::legacy_nbt::parse_chunk(nbt, cx, cz)?;
    let root: ChunkRoot = fastnbt::from_bytes(nbt).map_err(wrap)?;
    let chunk = root.level;
    if (chunk.x, chunk.z) != (cx, cz) {
        return Err(invalid(
            "Anvil chunk NBT coordinates do not match region header",
        ));
    }
    if !chunk.entities.is_empty() || !chunk.tile_entities.is_empty() || !chunk.tile_ticks.is_empty()
    {
        return Err(invalid(
            "entities, tile entities or scheduled ticks cannot be imported",
        ));
    }
    if chunk.sections.len() > 16 {
        return Err(invalid("too many Anvil sections"));
    }
    let mut section_ys = BTreeSet::new();
    for section in chunk.sections {
        let sy = i32::from(section.y);
        if !(0..16).contains(&sy) || !section_ys.insert(sy) {
            return Err(invalid("duplicate or invalid Anvil section Y"));
        }
        if section.blocks.len() != 4096 || section.metadata.len() != 2048 || section.add.is_some() {
            return Err(invalid(
                "unsupported Anvil block arrays or Add high-ID tags",
            ));
        }
        for (idx, &raw_id) in section.blocks.iter().enumerate() {
            let id = (raw_id as u8) as u16;
            let nibble = section.metadata[idx / 2] as u8;
            let meta = if idx & 1 == 0 {
                nibble & 15
            } else {
                nibble >> 4
            };
            if (id == 0 && meta != 0) || (id != 0 && !world::is_placeable(id)) {
                return Err(invalid(
                    "unsupported block ID or metadata in Anvil snapshot",
                ));
            }
            let y = sy * 16 + (idx / 256) as i32;
            let z = cz * 16 + ((idx / 16) % 16) as i32;
            let x = cx * 16 + (idx % 16) as i32;
            let block = (id << 4) | u16::from(meta);
            world.import_block(x, y, z, block)?;
        }
    }
    // This world assumes bedrock/dirt/grass at 60..63. Without section 3,
    // "missing blocks" would be mistaken for its flat baseline.
    if !section_ys.contains(&3) {
        return Err(invalid(
            "Anvil chunk is missing the mandatory flat ground section",
        ));
    }
    Ok(())
}

/// Read a region's location table and bounded zlib chunk bodies, rejecting
/// overlapping sectors, forged NBT coordinates and decompression bombs.
fn read_region(
    world: &mut World,
    path: &Path,
    rx: i32,
    rz: i32,
    total: &mut usize,
) -> io::Result<()> {
    let raw = bounded_read(path, MAX_REGION_BYTES)?;
    if raw.len() < 8192 || raw.len() % 4096 != 0 {
        return Err(invalid("invalid Anvil region sector alignment"));
    }
    let sectors = raw.len() / 4096;
    let mut used = vec![false; sectors];
    used[0] = true;
    used[1] = true;
    for z in 0..32usize {
        for x in 0..32usize {
            let entry = (z * 32 + x) * 4;
            let offset = ((raw[entry] as usize) << 16)
                | ((raw[entry + 1] as usize) << 8)
                | raw[entry + 2] as usize;
            let count = raw[entry + 3] as usize;
            if offset == 0 && count == 0 {
                continue;
            }
            if offset < 2 || count == 0 || offset.checked_add(count).is_none_or(|end| end > sectors)
            {
                return Err(invalid("invalid Anvil location table offset"));
            }
            for sector in &mut used[offset..offset + count] {
                if *sector {
                    return Err(invalid("overlapping Anvil chunk sectors"));
                }
                *sector = true;
            }
            *total += 1;
            if *total > MAX_CHUNKS {
                return Err(invalid("Anvil import exceeds 256-column limit"));
            }
            let begin = offset * 4096;
            let compressed_size =
                u32::from_be_bytes(raw[begin..begin + 4].try_into().unwrap()) as usize;
            if compressed_size < 2 || compressed_size + 4 > count * 4096 || raw[begin + 4] != 2 {
                return Err(invalid("unsupported Anvil chunk length or compression"));
            }
            let body = &raw[begin + 5..begin + 4 + compressed_size];
            let nbt = bounded_decompress(ZlibDecoder::new(body), MAX_CHUNK_NBT)?;
            let cx = rx * 32 + x as i32;
            let cz = rz * 32 + z as i32;
            decode_chunk(world, &nbt, cx, cz)?;
        }
    }
    Ok(())
}

/// Convert ONLY snapshots previously generated with --export-anvil.
/// The destination is created only after the whole input validates. Existing
/// paths are never overwritten, regardless of validation outcome.
pub fn import(source: &Path, destination: &Path) -> io::Result<(usize, usize)> {
    if destination.exists() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "destination IRW1 already exists",
        ));
    }
    if !source.is_dir() {
        return Err(invalid("Anvil source must be a directory"));
    }
    snapshot_marker(source)?;
    let mut regions = Vec::new();
    for entry in fs::read_dir(source.join("region"))? {
        let entry = entry?;
        let filename = entry.file_name();
        let name = filename.to_string_lossy();
        if !name.ends_with(".mca") {
            continue;
        }
        let (x, z) = region_coords(&name)?;
        regions.push((x, z, entry.path()));
        if regions.len() > MAX_REGIONS {
            return Err(invalid("too many Anvil region files"));
        }
    }
    if regions.is_empty() {
        return Err(invalid("Anvil snapshot contains no region files"));
    }
    regions.sort_by_key(|(x, z, _)| (*x, *z));
    // Different region filenames can decode to the same coordinates
    // (for example, r.0.0.mca and r.00.0.mca). Reject both before
    // changing even the in-memory world: otherwise the second file can
    // silently overwrite chunks from the first.
    for pair in regions.windows(2) {
        let (x, z, _) = &pair[0];
        if (*x, *z) == (pair[1].0, pair[1].1) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("duplicate Anvil region coordinates ({x}, {z})"),
            ));
        }
    }
    let mut world = World::new();
    let mut chunks = 0usize;
    for (x, z, file) in regions {
        read_region(&mut world, &file, x, z, &mut chunks)?;
    }
    // Prevent declaring an empty or partial source to be an imported world.
    if chunks < 25 {
        return Err(invalid("Anvil snapshot has fewer than 25 spawn columns"));
    }
    let edited = world.edited_chunks().len();
    world.save_new(destination)?;
    Ok((chunks, edited))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::anvil_export::export;

    /// ADD-097 / #522: an Anvil snapshot declaring a version this reader
    /// cannot certify (anything but the exact 1.7.10 DataVersion 19133)
    /// must abort the import BEFORE publishing anything, must never
    /// create or overwrite the target IRW (not even the `*.importing`
    /// staging file), and must not move a single snapshot byte. The
    /// IRW-side equivalent is `unsupported_world_versions_fail_closed_
    /// without_touching_original_bytes` plus the corrupt-fixture matrix.
    #[test]
    fn unknown_anvil_version_refuses_import_without_publishing_or_writes() {
        use crate::level_dat::{LevelData, LevelRoot};
        use flate2::{write::GzEncoder, Compression};
        use std::io::Write;
        let root = std::env::temp_dir().join(format!(
            "ir1710-anvil-import-version-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let snap = root.join("snapshot");
        export(&World::new(), &snap).unwrap();

        // Fault injection: rewrite the snapshot's OWN level.dat to declare
        // a future Anvil DataVersion the reader has no compatibility proof
        // for. Everything else in the snapshot stays byte-identical, so
        // only the version gate can reject it.
        let unsupported = LevelRoot {
            data: LevelData {
                format_version: 19_134,
                name: "IndustrialRust1710 Export".into(),
                seed: 0,
                spawn_x: 0,
                spawn_y: 64,
                spawn_z: 0,
                spawn_protection: crate::server_config::DEFAULT_SPAWN_PROTECTION,
                time: 0,
                day_time: None,
                game_type: None,
                generator: Some("flat".into()),
                raining: None,
                thundering: None,
                rain_time: None,
                thunder_time: None,
                game_rules: None,
                extra: Default::default(),
            },
            extra: Default::default(),
        };
        let encoded = fastnbt::to_bytes(&unsupported).unwrap();
        let gzipped = {
            let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
            encoder.write_all(&encoded).unwrap();
            encoder.finish().unwrap()
        };
        fs::write(snap.join("level.dat"), &gzipped).unwrap();
        // Baseline fingerprint AFTER injection (#495 lesson) so only
        // importer-caused changes are caught.
        let level_before = fs::read(snap.join("level.dat")).unwrap();
        let region_before = fs::read(snap.join("region/r.0.0.mca")).unwrap();

        let dest = root.join("recovered.irw");
        let error = match import(&snap, &dest) {
            Ok(imported) => panic!("unsupported Anvil version imported {imported:?}"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
        assert!(
            !dest.exists(),
            "a refused import must not publish a target IRW"
        );
        assert!(
            !root.join("recovered.importing").exists(),
            "a refused import must not even leave a staging file"
        );
        assert_eq!(
            fs::read(snap.join("level.dat")).unwrap(),
            level_before,
            "a refused import must not rewrite the snapshot level.dat"
        );
        assert_eq!(
            fs::read(snap.join("region/r.0.0.mca")).unwrap(),
            region_before,
            "a refused import must not touch snapshot regions"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn roundtrip_and_no_overwrite() {
        let root = std::env::temp_dir().join(format!("ir1710-anvil-import-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let src = root.join("source.irw");
        let mut world = World::new();
        for (x, y, z, b) in [
            (-49, 145, 19, (4 << 4) | 2),
            (0, 63, 0, 0),
            (60, 78, -42, 5 << 4),
            // A valid 1.7.10 trapped chest must survive the strict self-export roundtrip.
            (1, 64, 1, (146 << 4) | 3),
            // Track C: the 141-160 window blocks newly admitted to the
            // registry must round-trip through export and re-import intact.
            (2, 64, 1, (144 << 4) | 2),
            (3, 64, 1, 152 << 4),
            (4, 64, 1, 153 << 4),
            (5, 64, 1, (160 << 4) | 6),
        ] {
            world.update_and_save(&src, x, y, z, b).unwrap();
        }
        let source_bytes = fs::read(&src).unwrap();
        let snap = root.join("snapshot");
        assert_eq!(export(&world, &snap).unwrap(), 27);
        let target = root.join("recovered.irw");
        assert_eq!(import(&snap, &target).unwrap(), (27, 3));
        assert_eq!(fs::read(&target).unwrap(), source_bytes);
        assert_eq!(World::load(&target).unwrap().get(1, 64, 1), (146 << 4) | 3);
        let recovered = World::load(&target).unwrap();
        assert_eq!(recovered.get(2, 64, 1), (144 << 4) | 2);
        assert_eq!(recovered.get(3, 64, 1), 152 << 4);
        assert_eq!(recovered.get(4, 64, 1), 153 << 4);
        assert_eq!(recovered.get(5, 64, 1), (160 << 4) | 6);
        assert_eq!(fs::read(&src).unwrap(), source_bytes);
        assert!(import(&snap, &target).is_err());
        assert_eq!(fs::read(&target).unwrap(), source_bytes);
        fs::remove_dir_all(root).unwrap();
    }

    /// NEXT-166 / #1149: distinct, parseable region filenames can refer
    /// to the same 32x32 chunk-coordinate range. Reject such aliases before
    /// importing any data, without publishing even a staging destination.
    #[test]
    fn duplicate_anvil_region_coordinates_abort_without_mutating_source() {
        let root = std::env::temp_dir().join(format!(
            "ir1710-anvil-duplicate-region-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let snap = root.join("snapshot");
        export(&World::new(), &snap).unwrap();
        let original = snap.join("region/r.0.0.mca");
        let alias = snap.join("region/r.00.0.mca");
        fs::copy(&original, &alias).unwrap();
        let original_bytes = fs::read(&original).unwrap();
        let alias_bytes = fs::read(&alias).unwrap();
        let level_bytes = fs::read(snap.join("level.dat")).unwrap();
        let destination = root.join("recovered.irw");

        let err = import(&snap, &destination).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
        assert!(
            err.to_string()
                .contains("duplicate Anvil region coordinates (0, 0)"),
            "{err}"
        );
        assert!(!destination.exists());
        assert!(!destination.with_extension("importing").exists());
        assert_eq!(fs::read(&original).unwrap(), original_bytes);
        assert_eq!(fs::read(&alias).unwrap(), alias_bytes);
        assert_eq!(fs::read(snap.join("level.dat")).unwrap(), level_bytes);

        // The same input becomes importable after the duplicate alias is
        // removed. The canonical source and its other regions stay intact.
        fs::remove_file(alias).unwrap();
        assert!(import(&snap, &destination).is_ok());
        assert!(destination.exists());
        assert_eq!(fs::read(&original).unwrap(), original_bytes);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn invalid_region_must_not_create_target() {
        let root = std::env::temp_dir().join(format!("ir1710-anvil-tamper-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let snap = root.join("snapshot");
        export(&World::new(), &snap).unwrap();
        let region = snap.join("region/r.0.0.mca");
        let mut content = fs::read(&region).unwrap();
        content[0] = 255; // Offset points beyond region's end.
        fs::write(&region, content).unwrap();
        let dest = root.join("recovered.irw");
        assert!(import(&snap, &dest).is_err());
        assert!(!dest.exists());
        fs::remove_dir_all(root).unwrap();
    }

    /// ADD-070 / #495: source immutability across failed migrations. An
    /// incomplete input, an unwritable destination (capacity modelled by an
    /// occupied target) and an interrupted publish (a leftover
    /// `*.importing` staging file) must each abort while every snapshot byte
    /// stays identical, and the migration must stay retryable once the
    /// operator has cleared the cause.
    #[test]
    fn failed_migrations_keep_the_source_intact_and_retriable() {
        fn fingerprint_tree(root: &Path) -> u64 {
            let mut files = Vec::new();
            let mut stack = vec![root.to_path_buf()];
            while let Some(dir) = stack.pop() {
                for entry in fs::read_dir(&dir).unwrap() {
                    let entry = entry.unwrap();
                    let path = entry.path();
                    if path.is_dir() {
                        stack.push(path);
                    } else {
                        files.push(path);
                    }
                }
            }
            files.sort();
            let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
            for path in files {
                for byte in path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .as_bytes()
                {
                    hash = (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3);
                }
                for byte in fs::read(&path).unwrap() {
                    hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
                }
            }
            hash
        }
        let root = std::env::temp_dir().join(format!(
            "ir1710-anvil-import-immutable-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let snap = root.join("snapshot");
        export(&World::new(), &snap).unwrap();
        let baseline = fingerprint_tree(&snap);

        // (1) Incomplete input: a region truncated mid-write aborts the
        // migration and moves no snapshot byte. The baseline is taken
        // *after* the injection so only importer-caused changes are caught.
        let region = snap.join("region/r.0.0.mca");
        let original = fs::read(&region).unwrap();
        fs::write(&region, &original[..4096]).unwrap();
        let hostile = fingerprint_tree(&snap);
        let first = root.join("first.irw");
        assert!(import(&snap, &first).is_err());
        assert!(!first.exists());
        assert_eq!(
            fingerprint_tree(&snap),
            hostile,
            "the truncated input must stay exactly as delivered"
        );
        fs::write(&region, &original).unwrap();
        assert!(import(&snap, &first).is_ok(), "repaired input must import");
        // The importer publishes only the destination: even a successful
        // migration leaves the snapshot fingerprint at its exported value.
        assert_eq!(fingerprint_tree(&snap), baseline);

        // (2) Capacity shortage modelled by an occupied destination: the
        // import refuses the target without touching it or the snapshot.
        let blocked = root.join("blocked.irw");
        fs::write(&blocked, b"not-an-irw-file").unwrap();
        assert!(import(&snap, &blocked).is_err());
        assert_eq!(fs::read(&blocked).unwrap(), b"not-an-irw-file");
        assert_eq!(fingerprint_tree(&snap), baseline);

        // (3) Crash mid-migration: an interrupted save_new leaves exactly
        // one *.importing staging file and never the final target. The next
        // import must refuse to overwrite that staging file; after the
        // operator clears it the retry completes and the world loads.
        let third = root.join("third.irw");
        let staging = third.with_extension("importing");
        fs::write(&staging, b"partial-publish").unwrap();
        assert!(import(&snap, &third).is_err());
        assert!(staging.exists(), "an import must never overwrite staging");
        assert!(!third.exists());
        assert_eq!(fingerprint_tree(&snap), baseline);
        fs::remove_file(&staging).unwrap();
        assert!(import(&snap, &third).is_ok());
        assert_eq!(World::load(&third).unwrap().get(1, 64, 1), 0);
        fs::remove_dir_all(root).unwrap();
    }
}
