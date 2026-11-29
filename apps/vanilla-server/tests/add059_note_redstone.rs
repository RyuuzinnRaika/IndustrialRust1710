//! ADD-059: redstone switching must deliver the same note action as tuning.
#[path = "support/packet_client.rs"]
mod packet_client;

use legacy_protocol::{read_varint, write_frame, write_string, write_varint};
use packet_client::BufferedClient;
use std::fs::{self, File};
use std::io::Write;
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

type Pos = (i32, u8, i32);
const NOTE: Pos = (2, 64, 0);
const LEVER: Pos = (2, 64, 1);
const REPEATER: Pos = (2, 64, 2);

struct Server {
    child: Child,
    dir: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if !thread::panicking() {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

impl Server {
    fn start() -> (Self, u16) {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("ir1710-add059-{}-{stamp}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let edits: [(Pos, u16); 6] = [
            ((2, 63, 0), 5 << 4),
            ((2, 63, 1), 1 << 4),
            ((2, 63, 2), 1 << 4),
            (NOTE, 25 << 4),
            (LEVER, (69 << 4) | 5),
            (REPEATER, (93 << 4) | 2),
        ];
        let world = dir.join("fixture.irw");
        let mut bytes = b"IRW1".to_vec();
        bytes.extend_from_slice(&(edits.len() as u32).to_be_bytes());
        for ((x, y, z), block) in edits {
            bytes.extend_from_slice(&x.to_be_bytes());
            bytes.push(y);
            bytes.extend_from_slice(&z.to_be_bytes());
            bytes.extend_from_slice(&block.to_be_bytes());
        }
        fs::write(&world, bytes).unwrap();
        let allow = dir.join("allow.json");
        fs::write(&allow, r#"[{"name":"NoteActor"},{"name":"NoteWatcher"}]"#).unwrap();
        let log_path = dir.join("server.log");
        let log = File::create(&log_path).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_vanilla-server"))
            .args([
                "--bind",
                "127.0.0.1:0",
                "--survival",
                "--spawn-protection",
                "0",
                "--world",
            ])
            .arg(world)
            .arg("--whitelist")
            .arg(allow)
            .stdin(Stdio::piped())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        let mut server = Self { child, dir };
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let log = fs::read_to_string(&log_path).unwrap();
            assert!(server.child.try_wait().unwrap().is_none(), "{log}");
            if let Some(port) = log.lines().find_map(|line| {
                let (port, _) = line
                    .strip_prefix("IndustrialRust1710: listening on 127.0.0.1:")?
                    .split_once(' ')?;
                port.parse::<u16>().ok().filter(|x| *x != 0)
            }) {
                return (server, port);
            }
            assert!(Instant::now() < deadline, "no listener: {log}");
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn stop(&mut self) {
        self.child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(b"/stop\n")
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(exit) = self.child.try_wait().unwrap() {
                assert!(exit.success());
                return;
            }
            assert!(Instant::now() < deadline, "shutdown timed out");
            thread::sleep(Duration::from_millis(25));
        }
    }
}

fn send(client: &mut BufferedClient, id: u32, body: &[u8]) {
    let mut frame = Vec::new();
    write_varint(id, &mut frame);
    frame.extend_from_slice(body);
    write_frame(&mut **client, &frame).unwrap();
}

fn join(port: u16, name: &str) -> BufferedClient {
    let tcp = TcpStream::connect(("127.0.0.1", port)).unwrap();
    tcp.set_read_timeout(Some(Duration::from_millis(75)))
        .unwrap();
    tcp.set_write_timeout(Some(Duration::from_secs(4))).unwrap();
    let mut client = BufferedClient::new(tcp);
    let mut handshake = vec![5];
    write_string("localhost", &mut handshake).unwrap();
    handshake.extend_from_slice(&port.to_be_bytes());
    handshake.push(2);
    send(&mut client, 0, &handshake);
    let mut start = Vec::new();
    write_string(name, &mut start).unwrap();
    send(&mut client, 0, &start);
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut in_play = false;
    while Instant::now() < deadline {
        if let Some((id, body)) = client.poll_packet().unwrap() {
            if !in_play {
                assert_eq!(id, 2, "expected Login Success");
                in_play = true;
            } else if id == 8 && body.len() == 33 {
                return client;
            }
        }
    }
    panic!("{name}: no initial position");
}

fn click(client: &mut BufferedClient, (x, y, z): Pos) {
    let mut body = Vec::new();
    body.extend_from_slice(&x.to_be_bytes());
    body.push(y);
    body.extend_from_slice(&z.to_be_bytes());
    body.extend([1, 255, 255, 8, 8, 8]); // top, empty slot, center of face
    send(client, 8, &body);
}

#[derive(Debug, Default)]
struct Observations {
    notes: Vec<(u8, u8, u32)>,
    changes: Vec<(Pos, u32, u8)>,
}

fn observe(client: &mut BufferedClient) -> Observations {
    let mut result = Observations::default();
    let deadline = Instant::now() + Duration::from_millis(850);
    while Instant::now() < deadline {
        let Some((id, body)) = client.poll_packet().unwrap() else {
            continue;
        };
        match id {
            0 if body.len() == 4 => send(client, 0, &body),
            0x40 => panic!("observer disconnected unexpectedly"),
            0x24 => {
                assert!(body.len() >= 13, "short S24");
                let x = i32::from_be_bytes(body[..4].try_into().unwrap());
                let y = i16::from_be_bytes(body[4..6].try_into().unwrap());
                let z = i32::from_be_bytes(body[6..10].try_into().unwrap());
                if (x, y, z) == (NOTE.0, i16::from(NOTE.1), NOTE.2) {
                    let mut block = &body[12..];
                    let block_id = read_varint(&mut block).unwrap();
                    assert!(block.is_empty(), "trailing S24 data");
                    result.notes.push((body[10], body[11], block_id));
                }
            }
            0x23 => {
                assert!(body.len() >= 11, "short S23");
                let x = i32::from_be_bytes(body[..4].try_into().unwrap());
                let z = i32::from_be_bytes(body[5..9].try_into().unwrap());
                let pos = (x, body[4], z);
                if matches!(pos, LEVER | REPEATER) {
                    let mut tail = &body[9..];
                    let block_id = read_varint(&mut tail).unwrap();
                    assert_eq!(
                        tail.len(),
                        1,
                        "expected exactly S23 metadata after block ID"
                    );
                    result.changes.push((pos, block_id, tail[0]));
                }
            }
            _ => {}
        }
    }
    result
}

#[test]
fn add059_observer_receives_one_note_per_rising_edge_without_retuning() {
    let (mut server, port) = Server::start();
    let mut actor = join(port, "NoteActor");
    let mut watcher = join(port, "NoteWatcher");
    assert!(observe(&mut watcher).notes.is_empty());
    click(&mut actor, NOTE);
    let control = observe(&mut watcher);
    // Compare instrument selection with live clicking; this is not a Java
    // material oracle. The click must occur once, tune to pitch 1 and be S24 for ID 25.
    assert_eq!(control.notes.len(), 1, "{control:?}");
    let (instrument, pitch, block_id) = control.notes[0];
    assert!(instrument <= 4);
    assert_eq!((pitch, block_id), (1, 25));
    for (phase, toggle, powered) in [
        ("rise", true, true),
        ("held", false, true),
        ("fall", true, false),
        ("repower", true, true),
    ] {
        if toggle {
            click(&mut actor, LEVER);
        }
        let observed = observe(&mut watcher);
        if toggle {
            assert!(
                observed
                    .changes
                    .contains(&(LEVER, 69, if powered { 13 } else { 5 })),
                "{phase}: {observed:?}"
            );
            // The same lever demonstrably powered a real scheduled device.
            assert!(
                observed
                    .changes
                    .contains(&(REPEATER, if powered { 94 } else { 93 }, 2)),
                "{phase}: {observed:?}"
            );
        }
        if toggle && powered {
            assert_eq!(observed.notes, control.notes, "{phase}: {observed:?}");
        } else {
            assert!(observed.notes.is_empty(), "{phase}: {observed:?}");
        }
    }
    click(&mut actor, NOTE);
    assert_eq!(observe(&mut watcher).notes, [(instrument, 2, 25)]);
    drop(actor);
    drop(watcher);
    server.stop();
}
