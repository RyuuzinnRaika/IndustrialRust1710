//! A basename-only --world must use the same durable shutdown as ./flat.irw.
use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("ir-basename-save-{}-{stamp}", std::process::id()));
        fs::create_dir(&root).unwrap();
        Self(root)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if thread::panicking() {
            eprintln!("retaining disposable fixture: {}", self.0.display());
        } else {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

fn run(root: &Path, world: &Path, commands: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_vanilla-server"))
        .current_dir(root)
        .args([
            "--bind",
            "127.0.0.1:0",
            "--whitelist",
            "whitelist.json",
            "--world",
        ])
        .arg(world)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let attempt = input.write_all(commands.as_bytes());
    drop(input);
    let deadline = Instant::now() + Duration::from_secs(15);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let output = child.wait_with_output().unwrap();
            panic!(
                "shutdown timed out: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        thread::sleep(Duration::from_millis(20));
    }
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "world {}: {attempt:?}: {}",
        world.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    attempt.unwrap();
    output
}

#[test]
fn basename_world_checkpoints_chest_and_restarts_via_equivalent_paths() {
    let fixture = Fixture::new();
    let root = &fixture.0;
    fs::write(root.join("whitelist.json"), r#"[{"name":"RustTester"}]"#).unwrap();

    let full_path = root.join("flat.irw");
    let setup = run(root, &full_path, "/setblock 2 70 2 stone\n/stop\n");
    assert!(String::from_utf8_lossy(&setup.stdout).contains("Block set at 2 70 2"));
    let mut slots = vec![Value::Null; 27];
    slots[0] = json!({"id":4,"count":5,"damage":0});
    let expected = json!({"version":1,"entries":{"2,70,2":slots},"generated_claimed":[]});
    // Seed noncanonical formatting in an otherwise valid sidecar. After
    // shutdown require the serialized checkpoint, not merely the file left
    // behind by the fixture or a successful block readback.
    let sidecar_path = root.join("flat.chests.json");
    let seed = serde_json::to_vec_pretty(&expected).unwrap();
    fs::write(&sidecar_path, &seed).unwrap();

    let first = run(
        root,
        Path::new("flat.irw"),
        "/setblock 3 70 2 stone\n/stop\n",
    );
    assert!(String::from_utf8_lossy(&first.stdout).contains("Server safely stopped;"));
    let checkpoint = fs::read(&sidecar_path).unwrap();
    assert_ne!(checkpoint, seed);
    assert_eq!(
        serde_json::from_slice::<Value>(&checkpoint).unwrap(),
        expected
    );
    assert!(!root.join("flat.pending-txn.json").exists());

    for world in [Path::new("./flat.irw"), &full_path] {
        let reopened = run(root, world, "/testforblock 3 70 2 stone\n/stop\n");
        assert!(String::from_utf8_lossy(&reopened.stdout)
            .contains("testforblock: matched stone at 3 70 2"));
        assert_eq!(fs::read(&sidecar_path).unwrap(), checkpoint);
    }
}
