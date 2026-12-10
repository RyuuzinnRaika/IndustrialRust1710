//! Conservative startup guard for known multiworld redo locations.
//!
//! This does not serialize live writers or prevent external path replacement.
//! Multiple records, including independent ones, require operator review.
use crate::chests::Chests;
use crate::dimensions::{Dimension, DimensionManager};
use crate::furnaces::Furnaces;
use std::collections::BTreeSet;
use std::fs::{self, Metadata};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message)
}

#[cfg(windows)]
fn is_reparse(metadata: &Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn is_reparse(_: &Metadata) -> bool {
    false
}

fn require_real_directory_with(
    path: &Path,
    inspect: impl FnOnce(&Path) -> io::Result<Metadata>,
) -> io::Result<()> {
    match inspect(path) {
        Ok(metadata) if metadata.is_dir() && !is_reparse(&metadata) => Ok(()),
        Ok(_) => Err(invalid(
            "multiworld journal ancestor is not a real directory",
        )),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn require_real_directory(path: &Path) -> io::Result<()> {
    require_real_directory_with(path, |candidate| fs::symlink_metadata(candidate))
}

/// Inspect the root, its ancestors and both dimension directories before the
/// session marker is opened, and again after acquiring the session lock.
pub(crate) fn validate_directories(root: &Path) -> io::Result<()> {
    crate::server_config::reject_parent_traversal(root)?;
    for path in root.ancestors().filter(|path| !path.as_os_str().is_empty()) {
        require_real_directory(path)?;
    }
    for name in ["DIM-1", "DIM1"] {
        require_real_directory(&root.join(name))?;
    }
    Ok(())
}

fn journal_names(world: &Path) -> [PathBuf; 3] {
    [
        world.with_extension("pending-txn.json"),
        Chests::location(world).with_extension("pending-txn.json"),
        Furnaces::location(world).with_extension("pending-txn.json"),
    ]
}

fn candidate_paths(root: &Path) -> BTreeSet<PathBuf> {
    let manager = DimensionManager::new(root, 0);
    let mut all = BTreeSet::from([root.join("dimensions.pending-txn.json")]);
    for dimension in [Dimension::Overworld, Dimension::Nether, Dimension::End] {
        all.extend(journal_names(&manager.path(dimension)));
    }
    all
}

fn present_with(
    path: &Path,
    inspect: impl FnOnce(&Path) -> io::Result<Metadata>,
) -> io::Result<bool> {
    match inspect(path) {
        Ok(metadata) if metadata.is_file() && !is_reparse(&metadata) => Ok(true),
        Ok(_) => Err(invalid("pending journal is not a regular file")),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Run after session.lock acquisition and before *any* startup replay. A lone
/// journal outside the current recovery set is refused rather than ignored.
pub(crate) fn check(root: &Path, selected_world: &Path) -> io::Result<()> {
    validate_directories(root)?;
    let dimensions_journal = root.join("dimensions.pending-txn.json");
    let mut supported = BTreeSet::from([dimensions_journal]);
    supported.extend(journal_names(selected_world));
    let mut found = Vec::new();
    for path in candidate_paths(root) {
        if present_with(&path, |candidate| fs::symlink_metadata(candidate))? {
            found.push(path);
        }
    }
    if found.len() > 1 {
        return Err(invalid("multiple pending journals require manual recovery"));
    }
    if found.first().is_some_and(|path| !supported.contains(path)) {
        return Err(invalid(
            "unselected dimension pending journal requires manual recovery",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("ir-preflight-{}-{stamp}", std::process::id()));
        fs::create_dir(&root).unwrap();
        fs::create_dir(root.join("DIM-1")).unwrap();
        fs::create_dir(root.join("DIM1")).unwrap();
        root
    }

    #[test]
    fn metadata_permission_error_is_not_treated_as_absence() {
        let error = present_with(Path::new("ignored"), |_| {
            Err(io::Error::new(ErrorKind::PermissionDenied, "injected"))
        })
        .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::PermissionDenied);
        let parent_error = require_real_directory_with(Path::new("ignored"), |_| {
            Err(io::Error::new(ErrorKind::PermissionDenied, "injected"))
        })
        .unwrap_err();
        assert_eq!(parent_error.kind(), ErrorKind::PermissionDenied);
        assert!(!present_with(Path::new("ignored"), |_| Err(ErrorKind::NotFound.into())).unwrap());
    }

    #[test]
    fn ten_locations_include_all_dimensions_and_legacy_names() {
        let root = fixture();
        let paths = candidate_paths(&root);
        assert_eq!(paths.len(), 10);
        for world in ["overworld", "DIM-1/nether", "DIM1/end"] {
            for suffix in [
                "pending-txn.json",
                "chests.pending-txn.json",
                "furnaces.pending-txn.json",
            ] {
                assert!(paths.contains(&root.join(format!("{world}.{suffix}"))));
            }
        }
        assert!(paths.contains(&root.join("dimensions.pending-txn.json")));
    }

    #[test]
    fn multiple_or_unselected_records_stop_without_touching_bytes() {
        let root = fixture();
        let selected = root.join("overworld.irw");
        check(&root, &selected).unwrap();
        let selected_journal = root.join("overworld.pending-txn.json");
        let end_journal = root.join("DIM1/end.chests.pending-txn.json");
        fs::write(&selected_journal, b"selected").unwrap();
        check(&root, &selected).unwrap();
        fs::write(&end_journal, b"other").unwrap();
        assert!(check(&root, &selected).is_err());
        assert_eq!(fs::read(&selected_journal).unwrap(), b"selected");
        assert_eq!(fs::read(&end_journal).unwrap(), b"other");
        fs::remove_file(&selected_journal).unwrap(); // This test created it.
        assert!(check(&root, &selected).is_err());
        assert_eq!(fs::read(&end_journal).unwrap(), b"other");
    }

    #[test]
    fn non_file_candidate_stops_without_replay() {
        let root = fixture();
        let pending = root.join("overworld.pending-txn.json");
        fs::create_dir(&pending).unwrap();
        assert!(check(&root, &root.join("overworld.irw")).is_err());
        assert!(pending.is_dir());
    }

    #[test]
    fn dimensions_redo_is_allowed_and_replayed_before_world_load() {
        use crate::dimensions::DimensionWorlds;
        use crate::world::World;
        let root = fixture();
        let manager = DimensionManager::new(&root, 42);
        for dimension in [Dimension::Overworld, Dimension::Nether, Dimension::End] {
            World::expanded(42, dimension)
                .save_new(&manager.path(dimension))
                .unwrap();
        }
        let mut next = World::expanded(42, Dimension::End);
        next.import_block(2, 200, 0, 1 << 4).unwrap();
        let bytes = next.encoded().unwrap();
        let checksum = bytes.iter().fold(0xcbf29ce484222325u64, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
        });
        let redo = serde_json::json!({"version": 1, "files": [{
            "relative": "DIM1/end.irw", "contents": bytes, "checksum": checksum
        }]});
        let journal = root.join("dimensions.pending-txn.json");
        fs::write(&journal, serde_json::to_vec(&redo).unwrap()).unwrap();
        check(&root, &manager.path(Dimension::Overworld)).unwrap();
        let worlds = DimensionWorlds::load_all(manager).unwrap();
        assert_eq!(
            worlds
                .world_ref(Dimension::End)
                .lock()
                .unwrap()
                .get(2, 200, 0),
            1 << 4
        );
        assert!(!journal.exists());
    }

    #[test]
    fn corrupt_single_selected_record_still_fails_closed() {
        let root = fixture();
        let pending = root.join("overworld.pending-txn.json");
        fs::write(&pending, b"not a valid record").unwrap();
        check(&root, &root.join("overworld.irw")).unwrap();
        assert!(crate::journal::recover(&pending).is_err());
        assert_eq!(fs::read(&pending).unwrap(), b"not a valid record");
    }

    #[cfg(unix)]
    #[test]
    fn symlink_candidate_is_refused() {
        use std::os::unix::fs::symlink;
        let root = fixture();
        let link = root.join("overworld.pending-txn.json");
        symlink(root.join("missing"), &link).unwrap();
        assert!(check(&root, &root.join("overworld.irw")).is_err());
        assert!(fs::symlink_metadata(link).unwrap().file_type().is_symlink());
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires Windows symbolic-link creation privilege"]
    fn symlink_candidate_is_refused() {
        use std::os::windows::fs::symlink_file;
        let root = fixture();
        let target = root.join("outside-sentinel");
        fs::write(&target, b"unchanged").unwrap();
        let link = root.join("overworld.pending-txn.json");
        symlink_file(&target, &link)
            .expect("symlink creation requires developer mode or privilege");
        assert!(check(&root, &root.join("overworld.irw")).is_err());
        assert_eq!(fs::read(target).unwrap(), b"unchanged");
    }

    #[cfg(windows)]
    #[test]
    fn junction_candidate_is_refused() {
        use std::process::{Command, Stdio};
        let root = fixture();
        let outside = root.join("outside");
        fs::create_dir(&outside).unwrap();
        let sentinel = outside.join("sentinel");
        fs::write(&sentinel, b"unchanged").unwrap();
        let script = "New-Item -ItemType Junction -Path $env:IR_PREFLIGHT_LINK -Target $env:IR_PREFLIGHT_TARGET | Out-Null";
        let status = Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .env("IR_PREFLIGHT_LINK", root.join("overworld.pending-txn.json"))
            .env("IR_PREFLIGHT_TARGET", &outside)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(
            status.success(),
            "failed to create isolated junction fixture"
        );
        assert!(check(&root, &root.join("overworld.irw")).is_err());
        assert_eq!(fs::read(sentinel).unwrap(), b"unchanged");
    }

    #[cfg(windows)]
    #[test]
    fn junction_parent_is_refused_before_reading_targets() {
        use std::process::{Command, Stdio};
        let root = fixture();
        let outside = root.join("outside");
        fs::create_dir(&outside).unwrap();
        let sentinel = outside.join("end.pending-txn.json");
        fs::write(&sentinel, b"unchanged").unwrap();
        let link = root.join("DIM1");
        fs::remove_dir(&link).unwrap(); // Empty directory created by this fixture.
        let script = "New-Item -ItemType Junction -Path $env:IR_PREFLIGHT_LINK -Target $env:IR_PREFLIGHT_TARGET | Out-Null";
        let status = Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .env("IR_PREFLIGHT_LINK", &link)
            .env("IR_PREFLIGHT_TARGET", &outside)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(
            status.success(),
            "failed to create isolated junction fixture"
        );
        assert!(check(&root, &root.join("overworld.irw")).is_err());
        assert_eq!(fs::read(sentinel).unwrap(), b"unchanged");
    }
}
