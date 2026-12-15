//! NEXT-168 / #1151: a restore candidate with a leftover IRW redo journal
//! must not be certified as safe or modified by offline world verification.
use serde_json::json;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("ir1710-next168-{}-{stamp}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn command(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_vanilla-server"));
    command.current_dir(root);
    command
}

fn success(output: Output) {
    assert!(
        output.status.success(),
        "CLI failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

fn snapshot(directory: &Path) -> BTreeMap<String, Vec<u8>> {
    fs::read_dir(directory)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            assert!(entry.file_type().unwrap().is_file());
            (
                entry.file_name().into_string().unwrap(),
                fs::read(entry.path()).unwrap(),
            )
        })
        .collect()
}

fn create_generation(root: &Path, block: u16) -> PathBuf {
    let mut bytes = b"IRW1".to_vec();
    bytes.extend(1u32.to_be_bytes());
    bytes.extend(0i32.to_be_bytes());
    bytes.push(64);
    bytes.extend(0i32.to_be_bytes());
    bytes.extend((block << 4).to_be_bytes());
    fs::write(root.join("source/flat.irw"), &bytes).unwrap();
    let backups = root.join("backups");
    let existing: Vec<_> = fs::read_dir(&backups)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    success(
        command(root)
            .args([
                "--world",
                "source/flat.irw",
                "--backup-rotate",
                "backups",
                "2",
            ])
            .output()
            .unwrap(),
    );
    let mut added = fs::read_dir(backups)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| !existing.contains(path));
    let generation = added.next().expect("new backup generation");
    assert!(added.next().is_none());
    assert_eq!(fs::read(generation.join("flat.irw")).unwrap(), bytes);
    assert!(generation.join(".industrial1710-backup").is_file());
    generation
}

#[test]
fn next168_offline_verify_never_replays_stale_journals_in_a_restored_generation() {
    let scratch = Scratch::new();
    let root = &scratch.0;
    fs::create_dir(root.join("source")).unwrap();
    fs::create_dir(root.join("backups")).unwrap();

    let first = create_generation(root, 1);
    let first_before = snapshot(&first);
    let second = create_generation(root, 4);
    let second_before = snapshot(&second);
    assert_ne!(first_before["flat.irw"], second_before["flat.irw"]);

    // A valid v1 redo record carrying an ordinary IRW snapshot from the
    // other generation, not just a malformed file the parser would reject.
    let old_world = &first_before["flat.irw"];
    let checksum = old_world.iter().fold(0xcbf29ce484222325u64, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
    });
    let journal = serde_json::to_vec(&json!({
        "version": 1,
        "files": [{ "relative": "flat.irw", "contents": old_world, "checksum": checksum }]
    }))
    .unwrap();

    let restored = root.join("restore-candidate");
    fs::create_dir(&restored).unwrap();
    for (name, contents) in &second_before {
        fs::write(restored.join(name), contents).unwrap();
    }
    let verify = || {
        command(root)
            .args(["--verify-world", "restore-candidate/flat.irw"])
            .output()
            .unwrap()
    };
    success(verify());
    assert_eq!(snapshot(&restored), second_before);

    // Test every redo location startup knows, including legacy container logs.
    for name in [
        "flat.pending-txn.json",
        "flat.chests.pending-txn.json",
        "flat.furnaces.pending-txn.json",
    ] {
        let stale = restored.join(name);
        fs::write(&stale, &journal).unwrap();
        let before = snapshot(&restored);
        let refused = verify();
        assert!(!refused.status.success(), "accepted stale {name}");
        assert!(
            String::from_utf8_lossy(&refused.stderr).contains("unfinished transaction journal"),
            "{name}: {}",
            String::from_utf8_lossy(&refused.stderr)
        );
        assert_eq!(snapshot(&restored), before, "verification modified {name}");
        // Only the test owns this disposable copy. Do not infer that deleting
        // a journal is a safe recovery procedure on a real save.
        fs::remove_file(stale).unwrap();
        success(verify());
        assert_eq!(snapshot(&restored), second_before);
    }

    assert_eq!(snapshot(&first), first_before);
    assert_eq!(snapshot(&second), second_before);
}

#[test]
fn startup_refuses_incomplete_container_journal_before_replaying_world_journal() {
    for container in ["chests", "furnaces"] {
        let scratch = Scratch::new();
        let root = &scratch.0;
        let dir = root.join("world");
        fs::create_dir(&dir).unwrap();
        fs::write(root.join("whitelist.json"), r#"[{"name":"RustTester"}]"#).unwrap();

        let world_bytes = |block: u16| {
            let mut bytes = b"IRW1".to_vec();
            bytes.extend(1u32.to_be_bytes());
            bytes.extend(0i32.to_be_bytes());
            bytes.push(64);
            bytes.extend(0i32.to_be_bytes());
            bytes.extend((block << 4).to_be_bytes());
            bytes
        };
        fs::write(dir.join("flat.irw"), world_bytes(1)).unwrap();
        let next = world_bytes(4);
        let checksum = next.iter().fold(0xcbf29ce484222325u64, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
        });
        let good = dir.join("flat.pending-txn.json");
        fs::write(
            &good,
            serde_json::to_vec(&json!({
                "version": 1,
                "files": [{"relative":"flat.irw", "contents":next, "checksum":checksum}]
            }))
            .unwrap(),
        )
        .unwrap();

        let incomplete = dir.join(format!("flat.{container}.pending-txn.json"));
        fs::write(&incomplete, b"{").unwrap();
        let before = snapshot(&dir);
        let mut child = command(root)
            .args([
                "--bind",
                "127.0.0.1:0",
                "--whitelist",
                "whitelist.json",
                "--world",
                "world/flat.irw",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("{container} incomplete journal did not stop startup");
            }
            thread::sleep(Duration::from_millis(20));
        }
        let output = child.wait_with_output().unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("corrupt transaction journal"));
        assert!(!String::from_utf8_lossy(&output.stdout).contains("listening on"));
        let mut after = snapshot(&dir);
        // The normal OS session lock is acquired before examining journals.
        // Opening that lock is not part of replaying a save participant.
        after.remove("session.lock");
        assert_eq!(
            after, before,
            "startup replayed before checking {container}"
        );
    }
}
