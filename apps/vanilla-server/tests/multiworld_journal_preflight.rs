//! Isolated real-startup regression for ambiguous multiworld journals.
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn fixture_world(path: &Path, dimension: i8) {
    // A fresh IRW4 identity with no edited blocks.
    let mut data = b"IRW4".to_vec();
    data.extend_from_slice(&42u64.to_be_bytes());
    data.push(dimension as u8);
    data.extend_from_slice(&0u32.to_be_bytes());
    fs::write(path, data).unwrap();
}

fn fixture_redo(relative: &str, contents: &[u8]) -> Vec<u8> {
    let checksum = contents.iter().fold(0xcbf29ce484222325u64, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
    });
    serde_json::to_vec(&serde_json::json!({
        "version": 1,
        "files": [{"relative": relative, "contents": contents, "checksum": checksum}]
    }))
    .unwrap()
}

struct ReapChild(Child);

impl Drop for ReapChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn single_world_still_starts_and_stops_without_multiworld_preflight() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "ir-preflight-single-{}-{nonce}",
        std::process::id()
    ));
    fs::create_dir(&root).unwrap();
    fs::write(root.join("whitelist.json"), b"[]").unwrap();
    let stderr_path = root.join("server.stderr.log");
    let stderr = File::create(&stderr_path).unwrap();
    let mut child = ReapChild(
        Command::new(env!("CARGO_BIN_EXE_vanilla-server"))
            .args(["--bind", "127.0.0.1:0", "--world"])
            .arg(root.join("single.irw"))
            .arg("--whitelist")
            .arg(root.join("whitelist.json"))
            .current_dir(&root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(stderr))
            .spawn()
            .unwrap(),
    );
    let stdout = child.0.stdout.take().unwrap();
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut sender = Some(tx);
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if line.contains("listening on ") {
                if let Some(sender) = sender.take() {
                    let _ = sender.send(());
                }
            }
        }
    });
    assert!(
        rx.recv_timeout(Duration::from_secs(30)).is_ok(),
        "single-world listener not ready; fixture {}",
        root.display()
    );
    child.0.stdin.take().unwrap().write_all(b"/stop\n").unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "single-world server did not stop"
        );
        std::thread::sleep(Duration::from_millis(25));
    };
    assert!(
        status.success(),
        "single-world shutdown failed: {}",
        fs::read_to_string(stderr_path).unwrap()
    );
    assert!(root.join("single.irw").is_file());
}

#[test]
fn overlapping_pending_journals_fail_before_any_startup_replay() {
    assert_overlapping_journals_fail_closed(None, "overworld");
}

#[test]
fn overlapping_journals_record_existing_session_marker_update() {
    assert_overlapping_journals_fail_closed(Some([0; 8]), "overworld");
}

#[test]
fn overlap_is_refused_when_starting_nether_or_end() {
    for selected in ["nether", "end"] {
        assert_overlapping_journals_fail_closed(None, selected);
    }
}

fn assert_overlapping_journals_fail_closed(initial_marker: Option<[u8; 8]>, selected: &str) {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root =
        std::env::temp_dir().join(format!("ir-beacon-overlap-{}-{nonce}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let dims = root.join("dims");
    fs::create_dir(&dims).unwrap();
    fs::create_dir(dims.join("DIM-1")).unwrap();
    fs::create_dir(dims.join("DIM1")).unwrap();
    fixture_world(&dims.join("overworld.irw"), 0);
    fixture_world(&dims.join("DIM-1/nether.irw"), -1);
    fixture_world(&dims.join("DIM1/end.irw"), 1);
    fs::write(root.join("whitelist.json"), b"[]").unwrap();

    let sidecar = dims.join("DIM1/end.beacons.json");
    let root_journal = dims.join("overworld.pending-txn.json");
    let end_journal = dims.join("DIM1/end.pending-txn.json");
    let before =
        br#"{"version":1,"entries":{"2,70,0":{"primary":3,"secondary":0,"payment":null}}}"#;
    let root_value =
        br#"{"version":1,"entries":{"2,70,0":{"primary":1,"secondary":0,"payment":null}}}"#;
    let end_value =
        br#"{"version":1,"entries":{"2,70,0":{"primary":8,"secondary":0,"payment":null}}}"#;
    let root_redo = fixture_redo("DIM1/end.beacons.json", root_value);
    let end_redo = fixture_redo("end.beacons.json", end_value);
    fs::write(&sidecar, before).unwrap();
    fs::write(&root_journal, &root_redo).unwrap();
    fs::write(&end_journal, &end_redo).unwrap();
    let session_marker = dims.join("session.lock");
    if let Some(marker) = initial_marker {
        fs::write(&session_marker, marker).unwrap();
    } else {
        assert!(
            !session_marker.exists(),
            "fresh fixture must not have a marker"
        );
    }

    let stderr_path = root.join("server.stderr.log");
    let stderr = File::create(&stderr_path).unwrap();
    let mut child = ReapChild(
        Command::new(env!("CARGO_BIN_EXE_vanilla-server"))
            .args([
                "--bind",
                "127.0.0.1:0",
                "--survival",
                "--expanded-seed",
                "42",
                "--dimension-root",
            ])
            .arg(&dims)
            .args(["--dimension", selected, "--whitelist"])
            .arg(root.join("whitelist.json"))
            .current_dir(&root)
            .stdout(Stdio::piped())
            .stderr(Stdio::from(stderr))
            .spawn()
            .unwrap(),
    );
    let stdout = child.0.stdout.take().unwrap();
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if line.contains("listening on ") {
                let _ = tx.send(());
                break;
            }
        }
    });
    let deadline = Instant::now() + Duration::from_secs(30);
    let (listened, exited) = loop {
        if rx.try_recv().is_ok() {
            break (true, None);
        }
        if let Some(status) = child.0.try_wait().unwrap() {
            break (false, Some(status));
        }
        if Instant::now() >= deadline {
            break (false, None);
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    // Always reap only the child created by this test before assertions.
    if exited.is_none() {
        let _ = child.0.kill();
        let _ = child.0.wait();
    }
    let marker = fs::read(&session_marker).expect("startup acquired its own session marker");
    eprintln!(
        "fixture {}: session.lock initially {} and is now {} bytes",
        root.display(),
        if initial_marker.is_some() {
            "present"
        } else {
            "absent"
        },
        marker.len()
    );
    assert_eq!(marker.len(), 8, "the expected session marker was created");
    if let Some(previous) = initial_marker {
        assert_ne!(marker, previous, "session marker timestamp was refreshed");
    }
    assert_eq!(
        fs::read(&sidecar).unwrap(),
        before,
        "sidecar changed; fixture {}",
        root.display()
    );
    assert_eq!(
        fs::read(&root_journal).unwrap(),
        root_redo,
        "root redo changed"
    );
    assert_eq!(
        fs::read(&end_journal).unwrap(),
        end_redo,
        "End redo changed"
    );
    assert!(!listened, "listener opened for ambiguous redo records");
    let status = exited.expect("server neither rejected nor opened a listener before timeout");
    assert!(!status.success(), "server accepted ambiguous redo records");
    let error = fs::read_to_string(stderr_path).unwrap();
    assert!(
        error.contains("journal")
            && (error.contains("overlap")
                || error.contains("ambiguous")
                || error.contains("multiple")),
        "startup failed for an unrelated reason: {error}"
    );
}

#[cfg(windows)]
#[test]
fn startup_refuses_dimension_junction_before_session_marker() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "ir-preflight-junction-{}-{nonce}",
        std::process::id()
    ));
    fs::create_dir(&root).unwrap();
    let dims = root.join("dims");
    let outside = root.join("outside");
    fs::create_dir(&dims).unwrap();
    fs::create_dir(dims.join("DIM-1")).unwrap();
    fs::create_dir(&outside).unwrap();
    let sentinel = outside.join("end.pending-txn.json");
    fs::write(&sentinel, b"outside-unchanged").unwrap();
    fs::write(root.join("whitelist.json"), b"[]").unwrap();
    let script = "New-Item -ItemType Junction -Path $env:IR_PREFLIGHT_LINK -Target $env:IR_PREFLIGHT_TARGET | Out-Null";
    let status = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .env("IR_PREFLIGHT_LINK", dims.join("DIM1"))
        .env("IR_PREFLIGHT_TARGET", &outside)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(
        status.success(),
        "failed to create isolated junction fixture"
    );

    let stderr_path = root.join("server.stderr.log");
    let stderr = File::create(&stderr_path).unwrap();
    let mut child = ReapChild(
        Command::new(env!("CARGO_BIN_EXE_vanilla-server"))
            .args([
                "--bind",
                "127.0.0.1:0",
                "--survival",
                "--expanded-seed",
                "42",
                "--dimension-root",
            ])
            .arg(&dims)
            .args(["--dimension", "overworld", "--whitelist"])
            .arg(root.join("whitelist.json"))
            .current_dir(&root)
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr))
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    let result = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() >= deadline {
            break None;
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    if result.is_none() {
        let _ = child.0.kill();
        let _ = child.0.wait();
    }
    assert_eq!(fs::read(&sentinel).unwrap(), b"outside-unchanged");
    assert!(
        !dims.join("session.lock").exists(),
        "refusal should precede session marker acquisition"
    );
    let result = result.expect("child did not reject the junction before timeout");
    assert!(!result.success());
    assert!(fs::read_to_string(stderr_path)
        .unwrap()
        .contains("multiworld journal ancestor"));
}
