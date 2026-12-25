//! Protocol 5 end-to-end tests written entirely in Rust.
//! Launches the native IndustrialRust1710 binary, never Java or Python.
use flate2::read::ZlibDecoder;
use legacy_protocol::{read_frame, read_varint, write_string, write_varint, Cursor};
use serde_json::{json, Value};
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_PACKETS: usize = 160;
// These end-to-end tests reserve ephemeral ports before spawning binaries.
// Serialize reservations and process lifetime to prevent cross-test port races.
static SERVER_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

// Inspect the actual server TCP payload, not the shared encoder, to detect
// 1.8+ strings/JSON titles accidentally sent to a 1.7.10 client.
fn assert_open_window_protocol5(body: &[u8], window_id: u8, kind: u8, title: &str, slots: u8) {
    // 1.7.10 title: varshort UTF-16BE byte count + units, not 1.8 VarInt UTF-8.
    let units: Vec<u8> = title.encode_utf16().flat_map(u16::to_be_bytes).collect();
    let mut expected = vec![window_id, kind];
    expected.extend_from_slice(&(units.len() as u16).to_be_bytes());
    expected.extend_from_slice(&units);
    expected.extend_from_slice(&[slots, 1]);
    assert_eq!(body, expected, "invalid 1.7.10 Open Window payload");
}
/// One seeded inventory: per slot, (index, item id, count).
type SeedStacks = Vec<(usize, i16, u8)>;
struct NativeServer {
    _exclusive_test_run: std::sync::MutexGuard<'static, ()>,
    process: Child,
    directory: PathBuf,
    stderr_path: PathBuf,
    port: u16,
    survival: bool,
}
impl NativeServer {
    fn start() -> Self {
        Self::start_with_mode(false)
    }
    fn start_with_mode(survival: bool) -> Self {
        Self::start_with_mode_and_items(survival, &[])
    }
    fn start_with_mode_and_items(survival: bool, items: &[(usize, i16)]) -> Self {
        Self::start_with_seed(survival, items, false)
    }
    fn start_with_mode_and_cow(survival: bool, items: &[(usize, i16)]) -> Self {
        Self::start_with_seed(survival, items, true)
    }
    fn start_with_seed(survival: bool, items: &[(usize, i16)], cow: bool) -> Self {
        let stacks: Vec<(&str, SeedStacks)> = if items.is_empty() {
            Vec::new()
        } else {
            vec![(
                "RustTester",
                items.iter().map(|&(slot, id)| (slot, id, 1u8)).collect(),
            )]
        };
        Self::start_with_stacks(survival, &stacks, cow)
    }
    /// Seed named players with explicit slot/id/count stacks. REG-153 uses
    /// this for nearly-full inventories (partial pickup) and for giving both
    /// competing players a defined starting state.
    fn start_with_stacks(survival: bool, stacks: &[(&str, SeedStacks)], cow: bool) -> Self {
        Self::start_with_fixture(survival, stacks, cow, |_| {})
    }
    fn start_with_fixture(
        survival: bool,
        stacks: &[(&str, SeedStacks)],
        cow: bool,
        seed_world: impl FnOnce(&Path),
    ) -> Self {
        let exclusive = SERVER_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "ir1710-rust-protocol5-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&directory).unwrap();
        let whitelist = json!([
            {"name":"RustTester"}, {"name":"Positioner"},
            {"name":"TwinAlpha"}, {"name":"TwinBeta"}, {"name":"ChunkScout"},
            {"name":"StatScout"},
            {"name":"Load0"}, {"name":"Load1"}, {"name":"Load2"}, {"name":"Load3"},
            {"name":"Load4"}, {"name":"Load5"}, {"name":"Load6"}, {"name":"Load7"},
            {"name":"Load8"}
        ]);
        fs::write(
            directory.join("whitelist.json"),
            serde_json::to_vec(&whitelist).unwrap(),
        )
        .unwrap();
        if !stacks.is_empty() {
            fs::create_dir_all(directory.join("players")).unwrap();
            for (who, seeded) in stacks {
                let mut slots = (0..45).map(|_| Value::Null).collect::<Vec<_>>();
                for &(slot, id, count) in seeded {
                    slots[slot] = json!({"id": id, "count": count, "damage": 0});
                }
                let inventory = json!({
                    "version": 1,
                    "selected": 0,
                    "slots": slots,
                    "cursor": null,
                    "workbench": [null, null, null, null, null, null, null, null, null],
                    "anvil_inputs": [null, null],
                    "enchant_input": null,
                    "ender_chest": [null, null, null, null, null, null, null, null, null,
                        null, null, null, null, null, null, null, null, null,
                        null, null, null, null, null, null, null, null, null],
                    "bed_spawn": null
                });
                let inventory_name = if survival {
                    format!("{}.survival.inventory.json", who.to_ascii_lowercase())
                } else {
                    format!("{}.inventory.json", who.to_ascii_lowercase())
                };
                fs::write(
                    directory.join("players").join(inventory_name),
                    serde_json::to_vec(&inventory).unwrap(),
                )
                .unwrap();
            }
        }
        if cow {
            let mobs = json!({
                "format": 1,
                "seed": null,
                "dimension": "Overworld",
                "state": {
                    "entities": {
                        "500000": {
                            "id": 500000,
                            "kind": "Cow",
                            "position": {"x": 0.5, "y": 65.0, "z": 0.5},
                            "health": 10,
                            "hit_tick": 0,
                            "far_from_player_ticks": 0,
                            "bite_tick": 0,
                            "fuse": 0,
                            "breed_tick": 0,
                            "love_until": 0,
                            "baby": false,
                            "age_ticks": 0,
                            "waypoint": null,
                            "sheared": false,
                            "next_egg_tick": 6000,
                            "profession": 0,
                            "size": 1,
                            "anger_until": 0,
                            "zombie_villager": false,
                            "can_break_wooden_doors": false,
                            "door_break_target": null,
                            "door_break_started": 0,
                            "saddled": false,
                            "tamed": false,
                            "tame_progress": 0,
                            "fence_anchor": null
                        }
                    },
                    "arrows": {},
                    "orbs": {},
                    "last_tick": 0,
                    "last_graze_tick": 0,
                    "spawner_next_tick": {},
                    "next_id": 500001,
                    "dragon_defeated": false,
                    "enabled": false,
                    "difficulty": 3
                }
            });
            fs::write(
                directory.join("flat.mobs.json"),
                serde_json::to_vec(&mobs).unwrap(),
            )
            .unwrap();
        }
        seed_world(&directory);
        let reservation = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = reservation.local_addr().unwrap().port();
        drop(reservation);
        let mut command = Command::new(env!("CARGO_BIN_EXE_vanilla-server"));
        command
            .args(["--bind", &format!("127.0.0.1:{port}")])
            .arg("--whitelist")
            .arg(directory.join("whitelist.json"))
            .arg("--world")
            .arg(directory.join("flat.irw"));
        if survival {
            command.arg("--survival");
        }
        // Keep child diagnostics when a real TCP test fails. The test
        // harness otherwise hides the reason a connection was closed.
        // Keep this file outside the world being verified and backed up.
        let stderr_path = directory.with_extension("server-stderr.log");
        let stderr_file = fs::File::create(&stderr_path).unwrap();
        let process = command
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr_file))
            .spawn()
            .unwrap();
        let mut server = Self {
            _exclusive_test_run: exclusive,
            process,
            directory,
            stderr_path,
            port,
            survival,
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if TcpStream::connect(("127.0.0.1", port)).is_ok() {
                break;
            }
            assert!(Instant::now() < deadline, "native server did not start");
            assert!(
                server.process.try_wait().unwrap().is_none(),
                "native server exited"
            );
            thread::sleep(Duration::from_millis(50));
        }
        server
    }
    #[track_caller]
    fn client(&self) -> TcpStream {
        let addr = SocketAddr::from(([127, 0, 0, 1], self.port));
        let socket = TcpStream::connect_timeout(&addr, Duration::from_secs(3)).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(8)))
            .unwrap();
        socket
            .set_write_timeout(Some(Duration::from_secs(8)))
            .unwrap();
        socket.set_nodelay(true).unwrap();
        socket
    }
    #[track_caller]
    fn status(&self) -> Value {
        let mut socket = self.client();
        socket.write_all(&handshake(self.port, 1)).unwrap();
        socket.write_all(&frame(0, &[])).unwrap();
        let (packet_id, body) = receive(&mut socket);
        assert_eq!(packet_id, 0);
        let mut cursor = Cursor::new(&body);
        let status = serde_json::from_str::<Value>(&cursor.read_string(65536).unwrap()).unwrap();
        cursor.finish().unwrap();
        status
    }
    #[track_caller]
    fn status_ping(&self, token: i64) -> Duration {
        let mut socket = self.client();
        socket.write_all(&handshake(self.port, 1)).unwrap();
        socket.write_all(&frame(0, &[])).unwrap();
        let (packet_id, body) = receive(&mut socket);
        assert_eq!(packet_id, 0, "missing Status Response before Ping");
        let mut cursor = Cursor::new(&body);
        let _: Value = serde_json::from_str(&cursor.read_string(65536).unwrap()).unwrap();
        cursor.finish().unwrap();

        let payload = token.to_be_bytes();
        let started = Instant::now();
        socket.write_all(&frame(1, &payload)).unwrap();
        let (packet_id, echoed) = receive(&mut socket);
        let elapsed = started.elapsed();
        assert_eq!(packet_id, 1, "missing Ping Response");
        assert_eq!(echoed, payload, "Ping Response must echo the exact token");
        elapsed
    }
    #[track_caller]
    fn wait_idle(&self) {
        let deadline = Instant::now() + Duration::from_secs(9);
        while self.status()["players"]["online"].as_u64() != Some(0) {
            assert!(Instant::now() < deadline, "server never released session");
            thread::sleep(Duration::from_millis(40));
        }
    }
    #[track_caller]
    fn connect(&self, name: &str) -> TcpStream {
        let mut socket = self.client();
        socket.write_all(&handshake(self.port, 2)).unwrap();
        socket.write_all(&frame(0, &mc_string(name))).unwrap();
        socket
    }
    #[track_caller]
    fn join(&self, name: &str) -> (TcpStream, i32, [f64; 3]) {
        let mut socket = self.connect(name);
        let (pid, body) = receive(&mut socket);
        assert_eq!(pid, 2, "login denied for {name}: {body:?}");
        let mut cursor = Cursor::new(&body);
        assert_eq!(cursor.read_string(40).unwrap().len(), 36);
        assert_eq!(cursor.read_string(16).unwrap(), name);
        cursor.finish().unwrap();
        let mut entity_id = None;
        let mut position = None;
        let mut chunks = 0;
        let mut inventory_seen = false;
        let mut hotbar_seen = false;
        for _ in 0..MAX_PACKETS {
            let (pid, payload) = receive(&mut socket);
            if pid == 1 {
                entity_id = Some(i32::from_be_bytes(payload[..4].try_into().unwrap()));
                assert_eq!(payload[4], u8::from(!self.survival));
            } else if pid == 0x21 {
                let sections = u16::from_be_bytes(payload[9..11].try_into().unwrap());
                assert_eq!(sections & 0x18, 0x18);
                let compressed = i32::from_be_bytes(payload[13..17].try_into().unwrap());
                assert!(compressed > 0);
                let end = 17 + compressed as usize;
                assert_eq!(end, payload.len());
                let mut decoded = Vec::new();
                ZlibDecoder::new(&payload[17..end])
                    .read_to_end(&mut decoded)
                    .unwrap();
                assert_eq!(decoded.len(), sections.count_ones() as usize * 10240 + 256);
                chunks += 1;
            } else if pid == 0x30 {
                assert_eq!(&payload[..3], &[0, 0, 45]);
                // Empty stacks take 2 bytes; populated stacks take
                // id/count/damage plus a self-delimiting NBT envelope.
                // This harness never tags items, so TAG_End (0x00) ends
                // every populated slot. After reconnect the saved Creative
                // hotbar must be restored.
                let mut offset = 3usize;
                for _ in 0..45 {
                    assert!(offset + 2 <= payload.len());
                    let item = i16::from_be_bytes(payload[offset..offset + 2].try_into().unwrap());
                    offset += 2;
                    if item != -1 {
                        offset += 3; // count + damage
                        assert!(offset < payload.len());
                        assert_eq!(payload[offset], 0, "harness items carry no NBT");
                        offset += 1;
                    }
                }
                assert_eq!(offset, payload.len());
                inventory_seen = true;
            } else if pid == 0x09 {
                assert_eq!(payload.len(), 1);
                assert!(payload[0] <= 8, "invalid selected hotbar index");
                hotbar_seen = true;
            } else if pid == 8 {
                position = Some(read_position(&payload));
                break;
            }
        }
        assert_eq!(chunks, 25, "initial viewport should contain 25 chunks");
        assert!(inventory_seen, "missing 1.7.10 Window Items");
        assert!(hotbar_seen, "missing selected hotbar packet");
        (
            socket,
            entity_id.expect("missing Join Game"),
            position.expect("missing position"),
        )
    }
}
impl NativeServer {
    fn stop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}
impl Drop for NativeServer {
    fn drop(&mut self) {
        let failed = thread::panicking();
        if failed {
            eprintln!(
                "retaining failed native server fixture: {}; stderr: {}",
                self.directory.display(),
                self.stderr_path.display()
            );
            // The client can observe EOF/reset just before the server logs
            // its failure. Give that report a bounded opportunity to arrive
            // before hard-killing the child, without requesting extra saves.
            let deadline = Instant::now() + Duration::from_millis(200);
            while Instant::now() < deadline {
                if !matches!(self.process.try_wait(), Ok(None)) {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
        let exit_status = if failed {
            self.process.try_wait().ok().flatten()
        } else {
            None
        };
        self.stop();
        if failed {
            // libtest prints captured diagnostics only for failing cases.
            // Keep the disposable world and full log for later inspection,
            // while printing only a bounded stderr tail here.
            let stderr = fs::read(&self.stderr_path).unwrap_or_default();
            let tail = stderr.len().saturating_sub(16 * 1024);
            eprintln!(
                "native server exit before cleanup: {exit_status:?}; stderr tail:\n{}",
                String::from_utf8_lossy(&stderr[tail..])
            );
            return;
        }
        let _ = fs::remove_dir_all(&self.directory);
        let _ = fs::remove_file(&self.stderr_path);
    }
}
fn vi(value: u32) -> Vec<u8> {
    let mut v = Vec::new();
    write_varint(value, &mut v);
    v
}
fn mc_string(value: &str) -> Vec<u8> {
    let mut result = Vec::new();
    write_string(value, &mut result).unwrap();
    result
}
fn frame(pid: u32, data: &[u8]) -> Vec<u8> {
    let mut packet = vi(pid);
    packet.extend_from_slice(data);
    let mut message = vi(packet.len() as u32);
    message.extend_from_slice(&packet);
    message
}
/// Decodes a 0x35 Update Tile Entity body for a beacon: position, the
/// vanilla 1.7.10 action byte 3 (the client only applies beacon NBT for
/// that action), then Short gzipped NBT exactly as TileEntityBeacon
/// readFromNBT consumes it: Primary, Secondary and Levels as Ints.
fn decode_beacon_tile(body: &[u8]) -> (i32, i16, i32, i32, i32, i32) {
    assert!(body.len() > 13, "0x35 beacon body must carry NBT");
    assert_eq!(body[10], 3, "beacon tile updates ride the 1.7.10 action 3");
    let x = i32::from_be_bytes(body[0..4].try_into().unwrap());
    let y = i16::from_be_bytes(body[4..6].try_into().unwrap());
    let z = i32::from_be_bytes(body[6..10].try_into().unwrap());
    let mut nbt = Vec::new();
    flate2::read::GzDecoder::new(&body[13..])
        .read_to_end(&mut nbt)
        .unwrap();
    let value: fastnbt::Value = fastnbt::from_bytes(&nbt).unwrap();
    let fastnbt::Value::Compound(fields) = value else {
        panic!("the beacon tile NBT root must be a compound");
    };
    let int = |key: &str| match fields.get(key) {
        Some(fastnbt::Value::Int(v)) => *v,
        other => panic!("beacon NBT must carry Int key {key}, got {other:?}"),
    };
    (x, y, z, int("Primary"), int("Secondary"), int("Levels"))
}
fn handshake(port: u16, state: u32) -> Vec<u8> {
    let mut payload = vi(5);
    payload.extend_from_slice(&mc_string("localhost"));
    payload.extend_from_slice(&port.to_be_bytes());
    payload.extend_from_slice(&vi(state));
    frame(0, &payload)
}
#[track_caller]
fn receive(socket: &mut TcpStream) -> (u32, Vec<u8>) {
    let packet = read_frame(socket).expect("read Protocol 5 frame");
    let mut raw = packet.as_slice();
    let pid = read_varint(&mut raw).expect("packet id");
    (pid, raw.to_vec())
}
fn read_position(packet: &[u8]) -> [f64; 3] {
    // S08 carries the client's posY; translate it back to server feet Y.
    [
        f64::from_be_bytes(packet[0..8].try_into().unwrap()),
        f64::from_be_bytes(packet[8..16].try_into().unwrap()) - f64::from(1.62_f32),
        f64::from_be_bytes(packet[16..24].try_into().unwrap()),
    ]
}

fn block_change_is(packet: &[u8], y: u8, block: u32) -> bool {
    if packet.len() < 11 || packet[4] != y {
        return false;
    }
    let mut rest = &packet[9..];
    matches!(read_varint(&mut rest), Ok(id) if id == block && rest.len() == 1)
}
/// Read a Play packet while acting like a live Protocol 5 client:
/// server KeepAlive requests must be acknowledged even during long E2E tests.
#[track_caller]
fn until_packet(socket: &mut TcpStream, id: u32, matches: impl Fn(&[u8]) -> bool) -> Vec<u8> {
    let caller = std::panic::Location::caller();
    let deadline = Instant::now() + Duration::from_secs(25);
    let mut seen = 0usize;
    for _ in 0..MAX_PACKETS {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for packet {id:#x} at {caller}; received {seen} packets"
        );
        let packet = read_frame(&mut *socket).unwrap_or_else(|error| {
            panic!("waiting for packet {id:#x} at {caller}, after {seen} packets: {error}")
        });
        let mut raw = packet.as_slice();
        let packet_id = read_varint(&mut raw).expect("valid Play packet ID");
        let body = raw.to_vec();
        seen += 1;
        if packet_id == 0 && body.len() == 4 {
            // S00 KeepAlive: the same signed 32-bit identifier is returned in C00.
            socket
                .write_all(&frame(0, &body))
                .expect("reply to KeepAlive");
        }
        if packet_id == id && matches(&body) {
            return body;
        }
    }
    panic!("expected packet {id:#x} at {caller} not received after {seen} packets");
}
/// Read one Play frame as (packet id, body), acknowledging KeepAlive. Used
/// where a single action produces several packets whose relative order the
/// test must not depend on.
#[track_caller]
fn pump(socket: &mut TcpStream) -> (u32, Vec<u8>) {
    let packet = read_frame(&mut *socket).expect("play frame");
    let mut raw = packet.as_slice();
    let packet_id = read_varint(&mut raw).expect("valid Play packet ID");
    let body = raw.to_vec();
    if packet_id == 0 && body.len() == 4 {
        socket
            .write_all(&frame(0, &body))
            .expect("reply to KeepAlive");
    }
    (packet_id, body)
}
fn await_file(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(6);
    while !path.is_file() {
        assert!(
            Instant::now() < deadline,
            "file not saved: {}",
            path.display()
        );
        thread::sleep(Duration::from_millis(40));
    }
}
#[track_caller]
fn send_position(s: &mut TcpStream, x: f64, y: f64, z: f64) {
    let mut data = Vec::new();
    // Vanilla Minecraft 1.7.10 C04PacketPlayerPosition: X, feet Y, stance, Z.
    // Do not copy the 1.8+ packet ordering into this 1.7.10 test client.
    for v in [x, y, y + 1.62, z] {
        data.extend_from_slice(&v.to_be_bytes());
    }
    data.push(1);
    s.write_all(&frame(4, &data)).unwrap();
}

#[track_caller]
fn send_position_and_look(s: &mut TcpStream, x: f64, y: f64, z: f64) {
    let mut data = Vec::new();
    // Vanilla 1.7.10 C06PacketPlayerPosLook: X, feet Y, stance, Z, yaw, pitch, onGround.
    for v in [x, y, y + 1.62, z] {
        data.extend_from_slice(&v.to_be_bytes());
    }
    data.extend_from_slice(&90.0_f32.to_be_bytes());
    data.extend_from_slice(&0.0_f32.to_be_bytes());
    data.push(1);
    s.write_all(&frame(6, &data)).unwrap();
}
#[track_caller]
fn send_fragments(s: &mut TcpStream, packet: &[u8], pieces: &[usize]) {
    let mut index = 0;
    for &count in pieces {
        s.write_all(&packet[index..index + count]).unwrap();
        index += count;
        thread::sleep(Duration::from_millis(120));
    }
    s.write_all(&packet[index..]).unwrap();
}

#[test]
fn add014_teleport_rejects_old_position_until_destination_ack() {
    let mut server = NativeServer::start();
    let (mut player, _, origin) = server.join("RustTester");
    server
        .process
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"/tp RustTester 4.5 65 0.5\n")
        .unwrap();

    let destination_packet = until_packet(&mut player, 0x08, |packet| {
        (read_position(packet)[0] - 4.5).abs() < 0.01
    });
    let destination = read_position(&destination_packet);
    assert!((destination[1] - 65.0).abs() < 0.01);

    // 1.7.10's queued C04 from the old view is not proof of arrival.
    // It must cause another authoritative S08 rather than moving the server
    // back to the old location. Pending world-action C07 is discarded.
    thread::sleep(Duration::from_millis(1100));
    send_position(&mut player, origin[0], origin[1], origin[2]);
    let repeated = until_packet(&mut player, 0x08, |packet| {
        (read_position(packet)[0] - 4.5).abs() < 0.01
    });
    assert!((read_position(&repeated)[0] - 4.5).abs() < 0.01);
    let mut dig = vec![0u8];
    dig.extend_from_slice(&0i32.to_be_bytes());
    dig.push(64);
    dig.extend_from_slice(&0i32.to_be_bytes());
    dig.push(1);
    player.write_all(&frame(7, &dig)).unwrap();

    // Only the destination C04 acknowledges S08. Ordinary position reports
    // after that must work; disconnect/reconnect reads the new saved location.
    send_position(&mut player, destination[0], destination[1], destination[2]);
    send_position(&mut player, 5.5, 65.0, 0.5);
    thread::sleep(Duration::from_millis(150));
    drop(player);
    server.wait_idle();
    let (reconnected, _, saved) = server.join("RustTester");
    assert!(
        (saved[0] - 5.5).abs() < 0.05,
        "reconnect restored {saved:?}"
    );
    drop(reconnected);
    server.wait_idle();
}

#[test]
fn f54_stop_drains_two_live_protocol5_players_and_persists_their_state() {
    let mut server = NativeServer::start();
    let (mut first, _, _) = server.join("TwinAlpha");
    let (mut second, _, _) = server.join("TwinBeta");
    assert_eq!(server.status()["players"]["online"], 2);

    // Exercise both player pipelines with live TCP commands before shutdown.
    // This item must reach the authoritative Creative inventory, not simply
    // be echoed from an untrusted client packet.
    let mut creative_stack = 36i16.to_be_bytes().to_vec();
    creative_stack.extend_from_slice(&1i16.to_be_bytes()); // stone
    creative_stack.push(4); // count
    creative_stack.extend_from_slice(&0i16.to_be_bytes()); // metadata
    creative_stack.push(0); // no NBT: single TAG_End byte // no NBT
    first.write_all(&frame(16, &creative_stack)).unwrap();
    until_packet(&mut first, 0x2f, |body| body.starts_with(&[0, 0, 36]));
    send_position(&mut first, 1.5, 65.0, 0.5);
    send_position(&mut second, -1.5, 65.0, 0.5);

    // Leave both sessions connected so /stop (not the client) must close them,
    // flush each player's NBT/inventory, and join all world workers.
    server
        .process
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"/stop\n")
        .unwrap();
    let first_reason = until_packet(&mut first, 0x40, |_| true);
    let second_reason = until_packet(&mut second, 0x40, |_| true);
    assert!(has_utf16(&first_reason, "Server shutting down"));
    assert!(has_utf16(&second_reason, "Server shutting down"));

    let deadline = Instant::now() + Duration::from_secs(25);
    let exit = loop {
        if let Some(exit) = server.process.try_wait().unwrap() {
            break exit;
        }
        assert!(Instant::now() < deadline, "/stop left workers running");
        thread::sleep(Duration::from_millis(50));
    };
    assert!(
        exit.success(),
        "server failed graceful two-client /stop: {exit}"
    );
    assert!(
        TcpStream::connect(("127.0.0.1", server.port)).is_err(),
        "shutdown should close the TCP listener"
    );
    for name in ["twinalpha", "twinbeta"] {
        let player = server.directory.join(format!("players/{name}.dat"));
        let inventory = server
            .directory
            .join(format!("players/{name}.inventory.json"));
        assert!(player.is_file(), "player NBT missing after /stop: {name}");
        assert!(inventory.is_file(), "inventory missing after /stop: {name}");
        assert!(fs::read(player).unwrap().starts_with(&[0x1f, 0x8b]));
    }
    let saved: Value = serde_json::from_slice(
        &fs::read(server.directory.join("players/twinalpha.inventory.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(saved["slots"][36]["id"], 1);
    assert_eq!(saved["slots"][36]["count"], 4);

    let verify = Command::new(env!("CARGO_BIN_EXE_vanilla-server"))
        .arg("--verify-world")
        .arg(server.directory.join("flat.irw"))
        .status()
        .unwrap();
    assert!(
        verify.success(),
        "world verification failed after two-client /stop"
    );
    drop(first);
    drop(second);
}

#[test]
fn console_gamemode_changes_live_protocol5_and_keeps_inventories_isolated() {
    let mut server = NativeServer::start_with_mode(true);
    let (mut client, _, _) = server.join("RustTester");
    server
        .process
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"/gamemode creative RustTester\n")
        .unwrap();
    let mode = until_packet(&mut client, 0x2b, |data| data == [3, 0x3f, 0x80, 0, 0]);
    assert_eq!(mode, [3, 0x3f, 0x80, 0, 0]);
    until_packet(&mut client, 0x30, |body| body.starts_with(&[0, 0, 45]));

    // Creative mode may mint a hotbar item, but the separate Survival
    // inventory must remain empty even after switching back in one session.
    let mut creative_stack = 36i16.to_be_bytes().to_vec();
    creative_stack.extend_from_slice(&1i16.to_be_bytes());
    creative_stack.push(10);
    creative_stack.extend_from_slice(&0i16.to_be_bytes());
    creative_stack.push(0); // no NBT: single TAG_End byte
    client.write_all(&frame(16, &creative_stack)).unwrap();
    until_packet(&mut client, 0x2f, |body| body.starts_with(&[0, 0, 36]));

    server
        .process
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"/gamemode survival RustTester\n")
        .unwrap();
    until_packet(&mut client, 0x2b, |data| data == [3, 0, 0, 0, 0]);
    let restored = until_packet(&mut client, 0x30, |body| body.starts_with(&[0, 0, 45]));
    assert_eq!(&restored[3 + 36 * 2..3 + 37 * 2], &(-1i16).to_be_bytes());
    assert_eq!(
        fs::read(server.directory.join("players/rusttester.gamemode")).unwrap(),
        b"0"
    );
    let creative_path = server.directory.join("players/rusttester.inventory.json");
    let saved: Value = serde_json::from_slice(&fs::read(creative_path).unwrap()).unwrap();
    assert_eq!(saved["slots"][36]["id"], 1);
    assert_eq!(saved["slots"][36]["count"], 10);

    server
        .process
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"/difficulty hard\n")
        .unwrap();
    let difficulty_path = server.directory.join("flat.difficulty");
    let deadline = Instant::now() + Duration::from_secs(8);
    while !difficulty_path.is_file() {
        assert!(
            Instant::now() < deadline,
            "difficulty command was not persisted"
        );
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(fs::read(difficulty_path).unwrap(), b"3");

    let mut second = server.connect("Positioner");
    assert_eq!(receive(&mut second).0, 2);
    let (id, joined) = receive(&mut second);
    assert_eq!(id, 1);
    assert_eq!(joined[6], 3, "new Join Game must contain Hard difficulty");
    drop(second);
    drop(client);
    server.wait_idle();
}

/// NEXT-010 / #993: disconnects during initial spawn determination must let
/// the in-flight chunk encodings die with that session's socket. Three
/// different mid-spawn aborts are performed (drop before any Play frame,
/// drop right after Join Game, close inside the chunk stream), and a
/// following login must still receive exactly one clean 25-chunk spawn
/// through the strict frame/zlib validator. Any byte of an old login's
/// generation leaking into the new stream would break the frame boundaries,
/// the chunk count, or the spawn ordering there.
#[test]
fn native_1710_aborted_spawn_generation_never_reaches_next_login() {
    let server = NativeServer::start();

    // Round 1: leave right after Handshake + LoginStart, before the client
    // reads any of the server's initial spawn output.
    drop(server.connect("Positioner"));
    server.wait_idle();

    // Round 2: read Login Success and Join Game, then drop mid-stream while
    // the encoder batch for this login is still running.
    let mut socket = server.connect("Positioner");
    assert_eq!(receive(&mut socket).0, 2, "login denied in round 2");
    assert_eq!(receive(&mut socket).0, 1, "missing Join Game in round 2");
    drop(socket);
    server.wait_idle();

    // Round 3: abort deep inside the chunk stream: half-read frames are
    // already buffered in the kernel socket, so the server takes its write
    // failure (and the peer's FIN) between chunk frames.
    let mut socket = server.connect("Positioner");
    assert_eq!(receive(&mut socket).0, 2, "login denied in round 3");
    let mut chunks = 0;
    while chunks < 3 {
        let (pid, _) = receive(&mut socket);
        if pid == 0x21 {
            chunks += 1;
        }
    }
    let _ = socket.shutdown(std::net::Shutdown::Write);
    drop(socket);
    server.wait_idle();

    // The clean login sees only its own generation: the strict join helper
    // validates Join Game, exactly 25 zlib-decoded chunks, Window Items,
    // the hotbar selection and the terminating position packet.
    let (mut client, _, position) = server.join("Positioner");
    assert_eq!(position, [0.5, 64.0, 0.5]);
    client.write_all(&frame(1, &mc_string("/list"))).unwrap();
    until_packet(&mut client, 2, |body| has_utf16(body, "Online (1)"));
    drop(client);
    server.wait_idle();
}

/// NEXT-016 / #999: send_chunk_batch submits SESSION_BATCH_LIMIT (8) encodes
/// per wave and drains them in wire order, so one 25-chunk spawn crosses the
/// batch boundary three times. Every frame must stay self-contained: its own
/// RFC 1950 zlib stream, declared size exactly matching the frame, and an
/// independent decode. The raw join stream is captured and every chunk frame
/// checked 窶・including the boundary frames right after wire indices 8, 16
/// and 24 窶・then a second login repeats the validation after the shared
/// encoder pipeline served one session to completion.
#[test]
fn native_1710_batch_boundary_chunk_frames_are_independent_zlib_streams() {
    fn capture_join_chunks(socket: &mut TcpStream) -> Vec<Vec<u8>> {
        let (pid, body) = receive(socket);
        assert_eq!(pid, 2, "login denied: {body:?}");
        let mut chunks = Vec::new();
        let mut joined = false;
        for _ in 0..MAX_PACKETS {
            let (pid, payload) = receive(socket);
            if pid == 1 {
                joined = true;
            } else if pid == 0x21 {
                assert!(joined, "chunk frame arrived before Join Game");
                chunks.push(payload);
            } else if pid == 8 {
                break;
            }
        }
        chunks
    }

    let server = NativeServer::start();
    let mut socket = server.connect("ChunkScout");
    let chunks = capture_join_chunks(&mut socket);
    // 25 chunks = three full waves of 8 submits plus a final wave of 1, so
    // the wire crosses the batch boundary after frames 8, 16 and 24.
    assert_eq!(chunks.len(), 25, "initial viewport must be 5x5 chunks");

    let mut coords = Vec::new();
    for (index, payload) in chunks.iter().enumerate() {
        assert!(payload.len() > 17, "chunk frame {index} is truncated");
        let declared = i32::from_be_bytes(payload[13..17].try_into().unwrap());
        assert!(declared > 0, "frame {index}: empty compressed payload");
        assert_eq!(
            17 + declared as usize,
            payload.len(),
            "frame {index}: trailing bytes after the zlib payload"
        );

        // A frame that restarted compression must open with a valid RFC 1950
        // header; continuation bytes from a stream that leaked across the
        // batch boundary would fail here or break the previous frame decode.
        let cmf = payload[17];
        let flg = payload[18];
        assert_eq!(cmf & 0x0f, 8, "frame {index}: payload is not deflate");
        assert_eq!(
            u16::from_be_bytes([cmf, flg]) % 31,
            0,
            "frame {index}: zlib header check failed"
        );
        assert_eq!(flg & 0x20, 0, "frame {index}: unexpected preset dictionary");

        let sections = u16::from_be_bytes(payload[9..11].try_into().unwrap());
        let mut decoded = Vec::new();
        ZlibDecoder::new(&payload[17..])
            .read_to_end(&mut decoded)
            .unwrap();
        assert_eq!(
            decoded.len(),
            sections.count_ones() as usize * 10_240 + 256,
            "frame {index}: independent decode size mismatch"
        );
        coords.push((
            i32::from_be_bytes(payload[0..4].try_into().unwrap()),
            i32::from_be_bytes(payload[4..8].try_into().unwrap()),
        ));
    }

    // Deterministic viewport for the loading screen: the player's own column
    // first, every frame inside the 5x5 window centred on it, none twice.
    assert_eq!(coords[0], (0, 0), "player column must be the first frame");
    let unique: std::collections::BTreeSet<(i32, i32)> = coords.into_iter().collect();
    assert_eq!(unique.len(), 25, "duplicate chunk coordinates on the wire");
    for (x, z) in &unique {
        assert!(
            (-2..=2).contains(x) && (-2..=2).contains(z),
            "frame outside the centred viewport: ({x}, {z})"
        );
    }
    drop(socket);
    server.wait_idle();

    // A second session through the same shared encoder pipeline: its spawn
    // passes the same strict per-frame validation inside join().
    let (mut second, _, position) = server.join("ChunkScout");
    assert_eq!(position, [0.5, 64.0, 0.5]);
    second.write_all(&frame(1, &mc_string("/list"))).unwrap();
    until_packet(&mut second, 2, |body| has_utf16(body, "Online (1)"));
    drop(second);
    server.wait_idle();
}

/// NEXT-020 / #1003: the server must persist a cumulative traffic profile
/// keyed only by direction and 1.7.10 packet id, plus fixed reject
/// categories. A real join with a canary chat line and one rejected login
/// run through the actual choke points; after a genuine /stop the
/// flat.packets.jsonl sidecar must show the observed chunk/chat/login ids
/// and the login reject count 窶・while the raw report text contains neither
/// the canary name, the chat text, nor the peer address.
#[test]
fn native_1710_packet_stats_report_is_anonymous_and_per_type() {
    let mut server = NativeServer::start();
    let (mut client, _, _) = server.join("StatScout");
    client
        .write_all(&frame(1, &mc_string("hello PacketCanary")))
        .unwrap();
    until_packet(&mut client, 2, |body| has_utf16(body, "PacketCanary"));
    drop(client);
    server.wait_idle();

    // A malformed name receives an explicit Login Disconnect and counts as
    // one rejected login.
    let mut rejected = server.connect("ab");
    assert_eq!(receive(&mut rejected).0, 0, "invalid name must be rejected");
    drop(rejected);
    server.wait_idle();

    server
        .process
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"/stop\n")
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(25);
    let exit = loop {
        if let Some(exit) = server.process.try_wait().unwrap() {
            break exit;
        }
        assert!(Instant::now() < deadline, "/stop left workers running");
        thread::sleep(Duration::from_millis(50));
    };
    assert!(exit.success(), "graceful /stop failed: {exit}");

    let path = server.directory.join("flat.packets.jsonl");
    let raw = fs::read_to_string(&path).expect("packet stats sidecar missing");
    let row: Value = serde_json::from_str(raw.trim_end()).expect("packet stats row is JSON");
    assert_eq!(row["kind"], "packet_stats");
    assert_eq!(row["schema_version"], 1);
    // Map Chunk was the bulk of this session's spawn.
    assert!(row["packets"]["33"]["outbound"]["frames"].as_u64().unwrap() >= 25);
    // The chat line and the two login starts are counted under their ids.
    assert!(row["packets"]["1"]["inbound"]["frames"].as_u64().unwrap() >= 1);
    assert!(row["packets"]["0"]["inbound"]["frames"].as_u64().unwrap() >= 3);
    assert!(row["packets"]["0"]["outbound"]["frames"].as_u64().unwrap() >= 1);
    assert!(row["rejects"]["login"].as_u64().unwrap() >= 1);
    assert_eq!(row["rejects"]["queue_overflow"], 0);

    // Anonymity: the report is counters only, byte-for-byte.
    for forbidden in [
        "StatScout",
        "stat scout",
        "PacketCanary",
        "hello",
        "127.0.0.1",
    ] {
        assert!(
            !raw.contains(forbidden),
            "packet stats report leaked personal data {forbidden:?}"
        );
    }
}

/// NEXT-018 / #1001: chunk congestion must never serialise the server.
/// Six logins spawn concurrently with sockets nobody ever reads (150
/// chunk encodes race the shared bounded compression queue and their
/// session threads block on the unread sockets), while two active
/// sessions keep talking: a chat line must reach the other active
/// player far inside the notification deadline and commands must keep
/// being answered 窶・every connection survives the storm.
#[test]
fn native_1710_chunk_congestion_never_starves_active_sessions() {
    let server = NativeServer::start();
    let (mut alice, _, _) = server.join("TwinAlpha");
    let (mut carol, _, _) = server.join("TwinBeta");

    // Six more spawns, then never read a single frame from them.
    let stalled: Vec<_> = (0..6)
        .map(|index| server.connect(&format!("Load{index}")))
        .collect();

    // Chat issued in the middle of the spawn storm must reach the other
    // active session on a notification-grade deadline, not a 25 s one.
    let started = Instant::now();
    alice
        .write_all(&frame(1, &mc_string("congestion probe")))
        .unwrap();
    until_packet(&mut carol, 2, |body| has_utf16(body, "congestion"));
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "chat took {:?} to fan out during the chunk storm",
        started.elapsed()
    );

    // Both active connections survive and stay responsive throughout.
    alice.write_all(&frame(1, &mc_string("/list"))).unwrap();
    until_packet(&mut alice, 2, |body| has_utf16(body, "Online ("));

    // Releasing the stalled sockets drains the server cleanly.
    drop(stalled);
    alice
        .write_all(&frame(1, &mc_string("after drain")))
        .unwrap();
    until_packet(&mut carol, 2, |body| has_utf16(body, "after drain"));
    drop(alice);
    drop(carol);
    server.wait_idle();
}

#[test]
fn native_1710_minecart_checkpoint_keeps_survival_session_and_movement_alive() {
    let server = NativeServer::start_with_mode(true);
    let (mut client, _, _) = server.join("Positioner");

    // The projectile worker performs its first 20-tick minecart checkpoint
    // with exactly ONE journal participant. Older builds rejected this with
    // "expected 2 to 4 transaction participants" and stopped that worker.
    // Exercise the real 20Hz worker and filesystem, not just journal::commit.
    let cart_file = server.directory.join("flat.minecarts.json");
    await_file(&cart_file);
    let snapshot: Value = serde_json::from_slice(&fs::read(&cart_file).unwrap()).unwrap();
    assert_eq!(snapshot["carts"], json!([]));
    assert_eq!(snapshot["next"], 0);

    // A checkpoint must not disrupt the live Protocol 5 session. Send actual
    // vanilla C04 data AFTER the checkpoint and verify persistence on relogin.
    send_position(&mut client, 1.5, 64.0, 0.5);
    client.write_all(&frame(1, &mc_string("/list"))).unwrap();
    until_packet(&mut client, 2, |body| has_utf16(body, "Online (1)"));
    drop(client);
    server.wait_idle();

    let (rejoined, _, saved) = server.join("Positioner");
    assert_eq!(
        saved[0], 1.5,
        "movement after the minecart checkpoint was lost"
    );
    assert_eq!(saved[2], 0.5);
    drop(rejoined);
    server.wait_idle();
}

#[test]
fn native_1710_c04_c06_decode_feet_y_before_stance() {
    let server = NativeServer::start();
    let (mut client, _, initial) = server.join("Positioner");
    // The default IRW flat surface is y=63, so the player's feet start at 64.
    assert_eq!(initial, [0.5, 64.0, 0.5]);

    // The unmodified 1.7.10 client writes [X, feet Y, stance, Z].
    // Assert C04 independently, so a broken C04 cannot be hidden by C06.
    send_position(&mut client, 1.5, 65.0, 0.5);
    client.write_all(&frame(1, &mc_string("/list"))).unwrap();
    until_packet(&mut client, 2, |body| has_utf16(body, "Online (1)"));
    drop(client);
    server.wait_idle();

    let (mut client, _, restored) = server.join("Positioner");
    assert_eq!(restored, [1.5, 65.0, 0.5], "C04 feet Y must be saved");
    // C06 adds rotation, but preserves the same vanilla coordinate order.
    send_position_and_look(&mut client, 2.5, 65.0, 0.5);
    client.write_all(&frame(1, &mc_string("/list"))).unwrap();
    until_packet(&mut client, 2, |body| has_utf16(body, "Online (1)"));
    drop(client);
    server.wait_idle();

    let (rejoined, _, restored) = server.join("Positioner");
    assert_eq!(restored, [2.5, 65.0, 0.5], "C06 feet Y must be saved");
    drop(rejoined);
    server.wait_idle();
}

#[test]
fn native_1710_survival_c04_c06_feet_y_precedes_stance() {
    let server = NativeServer::start_with_mode(true);
    let (mut client, _, _) = server.join("Positioner");

    // Collision checks must use the second wire double (feet Y), not
    // the third wire double (eye-height stance). Test C04 and C06 separately.
    send_position(&mut client, 1.5, 64.0, 0.5);
    client.write_all(&frame(1, &mc_string("/list"))).unwrap();
    until_packet(&mut client, 2, |body| has_utf16(body, "Online (1)"));
    drop(client);
    server.wait_idle();

    let (mut client, _, restored) = server.join("Positioner");
    assert_eq!(restored, [1.5, 64.0, 0.5], "Survival C04 feet Y");
    send_position_and_look(&mut client, 2.5, 64.0, 0.5);
    client.write_all(&frame(1, &mc_string("/list"))).unwrap();
    until_packet(&mut client, 2, |body| has_utf16(body, "Online (1)"));
    drop(client);
    server.wait_idle();

    let (rejoined, _, restored) = server.join("Positioner");
    assert_eq!(restored, [2.5, 64.0, 0.5], "Survival C06 feet Y");
    drop(rejoined);
    server.wait_idle();
}

#[test]
fn native_1710_protocol5_whitelist_movement_multiplayer_and_save_roundtrip() {
    let mut server = NativeServer::start();
    let status = server.status();
    assert_eq!(status["version"]["protocol"], 5);
    assert_eq!(status["players"]["max"], 8);
    assert_eq!(status["players"]["online"], 0);

    let mut denied = server.connect("NotAllowed");
    let (pid, body) = receive(&mut denied);
    assert_eq!(pid, 0);
    assert!(has_utf16(&body, "whitelist"));
    drop(denied);
    server.wait_idle();

    // A split VarInt / chat payload must survive multiple 50ms polls.
    let (mut client, _, pos) = server.join("RustTester");
    assert_eq!(pos, [0.5, 64.0, 0.5]);
    let list = frame(1, &mc_string("/list"));
    send_fragments(&mut client, &list, &[1, 1, 1, 2]);
    let response = until_packet(&mut client, 2, |body| has_utf16(body, "Online (1)"));
    assert!(has_utf16(&response, "RustTester"));
    send_fragments(&mut client, &frame(1, &mc_string("/help")), &[1, 2]);
    until_packet(&mut client, 2, |body| {
        has_utf16(body, "Commands page ") // paginated /help header from #524
    });

    // Dig a grass block. Placement is denied until the Creative action has
    // populated a server-owned hotbar slot.
    // Dig a grass block and place a cobblestone block through Protocol 5.
    let mut dig = vec![0u8];
    dig.extend_from_slice(&0i32.to_be_bytes());
    dig.push(63);
    dig.extend_from_slice(&0i32.to_be_bytes());
    dig.push(1);
    client.write_all(&frame(7, &dig)).unwrap();
    until_packet(&mut client, 0x23, |b| {
        b.len() >= 11
            && i32::from_be_bytes(b[..4].try_into().unwrap()) == 0
            && b[4] == 63
            && b[9] == 0
    });
    let mut place = Vec::new();
    place.extend_from_slice(&1i32.to_be_bytes());
    place.push(63);
    place.extend_from_slice(&0i32.to_be_bytes());
    place.push(1);
    place.extend_from_slice(&4i16.to_be_bytes());
    place.push(1);
    place.extend_from_slice(&0i16.to_be_bytes());
    place.push(0); // no NBT: single TAG_End byte
    place.extend_from_slice(&[8, 8, 8]);
    client.write_all(&frame(8, &place)).unwrap();
    until_packet(&mut client, 0x2f, |b| b == [0, 0, 36, 255, 255]);
    until_packet(&mut client, 0x23, |b| {
        b.len() >= 11
            && i32::from_be_bytes(b[..4].try_into().unwrap()) == 1
            && b[4] == 64
            && b[9] == 0
    });
    // Protocol5 C10 Creative Inventory Action: window 0, slot 36, item 4 x64.
    let mut creative = 36i16.to_be_bytes().to_vec();
    creative.extend_from_slice(&[0, 4, 64, 0, 0, 0]);
    client.write_all(&frame(0x10, &creative)).unwrap();
    until_packet(&mut client, 0x2f, |b| b == [0, 0, 36, 0, 4, 64, 0, 0, 0]);
    // Now the same client-held value is backed by the server's selected slot.
    client.write_all(&frame(8, &place)).unwrap();
    until_packet(&mut client, 0x23, |b| {
        b.len() >= 11
            && i32::from_be_bytes(b[..4].try_into().unwrap()) == 1
            && b[4] == 64
            && b[9] == 4
    });
    // Invalid hotbar indexes are not accepted. Valid selection of an empty
    // slot must not allow forged placement from the previous item.
    client.write_all(&frame(9, &1i16.to_be_bytes())).unwrap();
    client.write_all(&frame(8, &place)).unwrap();
    until_packet(&mut client, 0x2f, |b| b == [0, 0, 37, 255, 255]);
    drop(client);
    server.wait_idle();
    let persisted_inv = server.directory.join("players/rusttester.inventory.json");
    await_file(&persisted_inv);
    let saved_inv: Value = serde_json::from_slice(&fs::read(&persisted_inv).unwrap()).unwrap();
    assert_eq!(saved_inv["selected"], 1);
    assert_eq!(saved_inv["slots"][36]["id"], 4);
    // Rejoin: selected hotbar must remain unchanged.
    let (mut rejoined, _, _) = server.join("RustTester");
    rejoined.write_all(&frame(9, &0i16.to_be_bytes())).unwrap();
    drop(rejoined);
    server.wait_idle();
    let original_path = server.directory.join("flat.irw");
    await_file(&original_path);
    assert_eq!(&fs::read(&original_path).unwrap()[..4], b"IRW1");

    let (mut mover, _, _) = server.join("Positioner");
    send_position(&mut mover, 3.5, 65.0, 2.5);
    // Wait for a later packet response as a protocol-order barrier. Without
    // it this test can close TCP before the server has polled the final move.
    mover.write_all(&frame(1, &mc_string("/list"))).unwrap();
    let list = until_packet(&mut mover, 2, |body| has_utf16(body, "Online (1)"));
    assert!(has_utf16(&list, "Positioner"));
    drop(mover);
    server.wait_idle();
    await_file(&server.directory.join("players/positioner.dat"));
    let (mut mover, _, current) = server.join("Positioner");
    assert_eq!(current, [3.5, 65.0, 2.5]);
    send_position(&mut mover, 16384.5, 65.0, 2.5);
    until_packet(&mut mover, 8, |b| read_position(b) == current);
    drop(mover);
    server.wait_idle();

    // New peers are announced with 1.7.10 named-entity packets, not modern ones.
    let (mut alice, alice_id, _) = server.join("TwinAlpha");
    let (mut bob, bob_id, _) = server.join("TwinBeta");
    assert_ne!(alice_id, bob_id);
    assert_eq!(server.status()["players"]["online"], 2);
    until_packet(&mut alice, 0x0c, |_| true);
    until_packet(&mut bob, 0x0c, |_| true);
    send_position(&mut bob, 4.5, 65.0, 4.5);
    until_packet(&mut alice, 0x18, |b| {
        b.len() > 4 && i32::from_be_bytes(b[..4].try_into().unwrap()) == bob_id
    });
    alice
        .write_all(&frame(1, &mc_string("hello from Rust")))
        .unwrap();
    until_packet(&mut bob, 2, |b| has_utf16(b, "hello from Rust"));
    drop(alice);
    until_packet(&mut bob, 0x13, |b| {
        b.len() >= 5 && i32::from_be_bytes(b[1..5].try_into().unwrap()) == alice_id
    });
    drop(bob);
    server.wait_idle();

    let (mut scout, _, _) = server.join("ChunkScout");
    send_position(&mut scout, 55.5, 65.0, 0.5);
    let (mut loaded, mut unloaded) = (0, 0);
    for _ in 0..50 {
        let (id, data) = receive(&mut scout);
        if id == 0x21 {
            let mask = u16::from_be_bytes(data[9..11].try_into().unwrap());
            if mask == 0 {
                unloaded += 1;
            } else {
                loaded += 1;
            }
        }
        if loaded == 15 && unloaded == 15 {
            break;
        }
    }
    assert_eq!((loaded, unloaded), (15, 15));
    drop(scout);
    server.wait_idle();

    // Native Anvil export takes the same exclusive session.lock as the
    // running server. Stop the server before acquiring the offline snapshot.
    server.stop();
    // The native Anvil export and import must preserve every IRW1 byte.
    let before = fs::read(&original_path).unwrap();
    let source_dir = server.directory.join("snapshot");
    let restored = server.directory.join("restored.irw");
    let export = Command::new(env!("CARGO_BIN_EXE_vanilla-server"))
        .arg("--world")
        .arg(&original_path)
        .arg("--export-anvil")
        .arg(&source_dir)
        .output()
        .unwrap();
    assert!(
        export.status.success(),
        "Anvil export: {}",
        String::from_utf8_lossy(&export.stderr)
    );
    let import = Command::new(env!("CARGO_BIN_EXE_vanilla-server"))
        .arg("--world")
        .arg(&restored)
        .arg("--import-anvil")
        .arg(&source_dir)
        .output()
        .unwrap();
    assert!(
        import.status.success(),
        "Anvil import: {}",
        String::from_utf8_lossy(&import.stderr)
    );
    assert_eq!(fs::read(&restored).unwrap(), before);
    let retry = Command::new(env!("CARGO_BIN_EXE_vanilla-server"))
        .arg("--world")
        .arg(&restored)
        .arg("--import-anvil")
        .arg(&source_dir)
        .output()
        .unwrap();
    assert!(
        !retry.status.success(),
        "import overwrote an existing world"
    );
    assert!(
        String::from_utf8_lossy(&retry.stderr).contains("destination IRW1 already exists"),
        "Anvil retry failed for an unexpected reason: {}",
        String::from_utf8_lossy(&retry.stderr)
    );
    assert_eq!(
        fs::read(&restored).unwrap(),
        before,
        "rejected import changed the world"
    );
}

#[test]
fn protocol5_server_list_ping_echoes_latency_token_after_status_response() {
    let server = NativeServer::start();
    let elapsed = server.status_ping(0x0102_0304_0506_0708);
    assert!(
        elapsed < Duration::from_secs(3),
        "Ping Response took {elapsed:?}"
    );
}

#[test]
fn reg123_status_ping_keeps_signed_tokens_isolated_between_sessions() {
    let server = NativeServer::start();

    // Every payload is an opaque signed 64-bit token. Opening a new
    // connection must not reuse the token from the previous Status session.
    for token in [0_i64, 1, -1, i64::MIN, i64::MAX] {
        let elapsed = server.status_ping(token);
        assert!(
            elapsed < Duration::from_secs(5),
            "Status Ping for {token} took {elapsed:?}"
        );
    }

    // Both connections must be able to finish Status before either sends
    // Ping. This also catches a shared/global pending-token slot.
    let mut clients = [server.client(), server.client()];
    for client in &mut clients {
        client.write_all(&handshake(server.port, 1)).unwrap();
        client.write_all(&frame(0, &[])).unwrap();
        let (id, response) = receive(client);
        assert_eq!(id, 0);
        let mut cursor = Cursor::new(&response);
        let _: Value = serde_json::from_str(&cursor.read_string(65536).unwrap()).unwrap();
        cursor.finish().unwrap();
    }

    let first = i64::MIN + 0x12345;
    let second = i64::MAX - 0x23456;
    clients[0]
        .write_all(&frame(1, &first.to_be_bytes()))
        .unwrap();
    clients[1]
        .write_all(&frame(1, &second.to_be_bytes()))
        .unwrap();

    let (first_id, first_reply) = receive(&mut clients[0]);
    let (second_id, second_reply) = receive(&mut clients[1]);
    assert_eq!((first_id, first_reply), (1, first.to_be_bytes().to_vec()));
    assert_eq!(
        (second_id, second_reply),
        (1, second.to_be_bytes().to_vec())
    );

    // Status Ping accepts exactly packet id 1 with an eight-byte body.
    // Malformed lengths and wrong IDs must close the connection, not echo
    // or influence a valid session's pending token.
    for (packet_id, bad_payload) in [
        (1_u32, vec![]),
        (1, vec![0; 7]),
        (1, vec![0; 9]),
        (2, vec![0; 8]),
    ] {
        let mut bad_client = server.client();
        bad_client.write_all(&handshake(server.port, 1)).unwrap();
        bad_client.write_all(&frame(0, &[])).unwrap();
        assert_eq!(receive(&mut bad_client).0, 0);
        bad_client
            .write_all(&frame(packet_id, &bad_payload))
            .unwrap();
        let error = read_frame(&mut bad_client).unwrap_err();
        assert!(
            matches!(
                error.kind(),
                std::io::ErrorKind::UnexpectedEof
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
            ),
            "invalid Status Ping {packet_id} with {} bytes: {error}",
            bad_payload.len()
        );
    }
}

#[test]
fn survival_mining_requires_delay_and_inventory_pays_for_placements() {
    let server = NativeServer::start_with_mode(true);
    let (mut client, _, _) = server.join("RustTester");

    // No prior inventory and empty hotbar: Creative action must not mint items.
    let mut creative = 36i16.to_be_bytes().to_vec();
    creative.extend_from_slice(&[0, 4, 64, 0, 0, 0]);
    client.write_all(&frame(0x10, &creative)).unwrap();
    until_packet(&mut client, 0x30, |data| data.len() == 93);

    let mut dig = vec![0];
    dig.extend_from_slice(&0i32.to_be_bytes());
    dig.push(63);
    dig.extend_from_slice(&0i32.to_be_bytes());
    dig.push(1);
    let mut finish = dig.clone();
    finish[0] = 2;
    // A forged immediate completion without starting must be rejected.
    client.write_all(&frame(7, &finish)).unwrap();
    until_packet(&mut client, 0x23, |b| {
        b.len() >= 11 && b[4] == 63 && b[9] == 2
    });
    client.write_all(&frame(7, &dig)).unwrap();
    client.write_all(&frame(7, &finish)).unwrap();
    until_packet(&mut client, 0x23, |b| {
        b.len() >= 11 && b[4] == 63 && b[9] == 2
    });

    // Mine from within reach but outside the pickup radius. The drop must
    // exist on the ground before a player actually moves within pickup range.
    send_position(&mut client, 4.5, 64.0, 0.5);
    client.write_all(&frame(7, &dig)).unwrap();
    thread::sleep(Duration::from_millis(900));
    client.write_all(&frame(7, &finish)).unwrap();
    let spawn = until_packet(&mut client, 0x0e, |b| b.len() == 24 && b[5] == 2);
    let mut entity_bytes = spawn.as_slice();
    let drop_id = read_varint(&mut entity_bytes).unwrap() as i32;
    assert!(drop_id > 1_000_000_000);
    let metadata = until_packet(&mut client, 0x1c, |b| {
        b.len() >= 12 && b[..4] == drop_id.to_be_bytes()
    });
    assert_eq!(&metadata[4..], &[0xaa, 0, 3, 1, 0, 0, 0, 127]);
    until_packet(&mut client, 0x23, |b| {
        b.len() >= 11 && b[4] == 63 && b[9] == 0
    });
    let drop_path = server.directory.join("flat.drops.json");
    await_file(&drop_path);
    let drop_file: Value = serde_json::from_slice(&fs::read(&drop_path).unwrap()).unwrap();
    assert_eq!(drop_file["entries"].as_object().unwrap().len(), 1);

    // A late-joining player must also see this persistent item in the world.
    let (late, _, _) = server.join("TwinAlpha");
    drop(late);

    thread::sleep(Duration::from_millis(900));
    send_position(&mut client, 0.5, 65.0, 0.5);
    until_packet(&mut client, 0x2f, |b| b == [0, 0, 36, 0, 3, 1, 0, 0, 0]);
    until_packet(&mut client, 0x0d, |b| {
        b.len() == 8 && b[..4] == drop_id.to_be_bytes()
    });
    until_packet(&mut client, 0x13, |b| {
        b.len() == 5 && b[0] == 1 && b[1..] == drop_id.to_be_bytes()
    });
    let pickup_file: Value = serde_json::from_slice(&fs::read(&drop_path).unwrap()).unwrap();
    assert!(pickup_file["entries"].as_object().unwrap().is_empty());

    // Client claims more than it owns; the server permits one placed dirt but
    // consumes its own authoritative inventory count.
    let mut placed = vec![];
    placed.extend_from_slice(&1i32.to_be_bytes());
    placed.push(63);
    placed.extend_from_slice(&0i32.to_be_bytes());
    placed.push(1);
    placed.extend_from_slice(&3i16.to_be_bytes());
    placed.push(64);
    placed.extend_from_slice(&0i16.to_be_bytes());
    placed.push(0); // no NBT: single TAG_End byte
    placed.extend_from_slice(&[8, 8, 8]);
    client.write_all(&frame(8, &placed)).unwrap();
    // Successful placement sends the full server-owned inventory (S30),
    // because consuming a bucket can also return an empty bucket elsewhere.
    // The selected hotbar slot 36 must now be empty.
    until_packet(&mut client, 0x30, |b| {
        b.len() >= 77 && b[..3] == [0, 0, 45] && b[75..77] == [255, 255]
    });
    until_packet(&mut client, 0x23, |b| {
        b.len() >= 11 && b[4] == 64 && b[9] == 3
    });
    // Repeating the placement with an empty hotbar must be refused.
    placed[3] = 2; // still a valid, unedited target x=2
    client.write_all(&frame(8, &placed)).unwrap();
    until_packet(&mut client, 0x2f, |b| b == [0, 0, 36, 255, 255]);
    until_packet(&mut client, 0x23, |b| {
        b.len() >= 11 && b[4] == 64 && b[9] == 0
    });

    drop(client);
    server.wait_idle();
    let path = server
        .directory
        .join("players/rusttester.survival.inventory.json");
    await_file(&path);
    let value: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert!(value["slots"][36].is_null());
    // Old Creative inventory never becomes Survival inventory.
    assert!(!server
        .directory
        .join("players/rusttester.inventory.json")
        .exists());
    let (rejoined, _, _) = server.join("RustTester");
    drop(rejoined);
    server.wait_idle();
}

#[test]
fn native_click_window_is_authoritative_and_persists_carried_stack() {
    let server = NativeServer::start();
    let (mut client, _, _) = server.join("RustTester");

    // Create one Creative stack through the existing authoritative action.
    let mut creative = 36i16.to_be_bytes().to_vec();
    creative.extend_from_slice(&[0, 3, 5, 0, 0, 0]);
    client.write_all(&frame(0x10, &creative)).unwrap();
    until_packet(&mut client, 0x2f, |p| p == [0, 0, 36, 0, 3, 5, 0, 0, 0]);

    let click = |slot: i16, action: i16, button: i8, mode: i8, claimed: &[u8]| {
        let mut body = vec![0]; // window 0
        body.extend_from_slice(&slot.to_be_bytes());
        body.push(button as u8);
        body.extend_from_slice(&action.to_be_bytes());
        body.push(mode as u8);
        body.extend_from_slice(claimed);
        frame(0x0e, &body)
    };

    // Left click takes all five items; the clicked-item claim is ignored.
    client
        .write_all(&click(36, 7, 0, 0, &(-1i16).to_be_bytes()))
        .unwrap();
    until_packet(&mut client, 0x32, |p| p == [0, 0, 7, 1]);
    let items = until_packet(&mut client, 0x30, |_| true);
    assert_eq!(&items[3 + 36 * 2..3 + 36 * 2 + 2], &(-1i16).to_be_bytes());
    until_packet(&mut client, 0x2f, |p| {
        p == [255, 255, 255, 0, 3, 5, 0, 0, 0]
    });

    // Unsupported drag must fail even when the client claims a valuable item.
    let forged = [0, 57, 64, 0, 0, 0];
    client.write_all(&click(10, 8, 0, 5, &forged)).unwrap();
    until_packet(&mut client, 0x32, |p| p == [0, 0, 8, 0]);
    until_packet(&mut client, 0x30, |_| true);
    until_packet(&mut client, 0x2f, |p| {
        p == [255, 255, 255, 0, 3, 5, 0, 0, 0]
    });
    // Clientbound rejection acknowledgement (serverbound 0x0F).
    client.write_all(&frame(0x0f, &[0, 0, 8, 0])).unwrap();

    // Right click places exactly one item, preserving four in the cursor.
    client
        .write_all(&click(10, 9, 1, 0, &(-1i16).to_be_bytes()))
        .unwrap();
    until_packet(&mut client, 0x32, |p| p == [0, 0, 9, 1]);
    let items = until_packet(&mut client, 0x30, |_| true);
    assert_eq!(&items[3 + 10 * 2..3 + 10 * 2 + 6], &[0, 3, 1, 0, 0, 0]);
    until_packet(&mut client, 0x2f, |p| {
        p == [255, 255, 255, 0, 3, 4, 0, 0, 0]
    });
    drop(client);
    server.wait_idle();

    let saved = server.directory.join("players/rusttester.inventory.json");
    await_file(&saved);
    let value: Value = serde_json::from_slice(&fs::read(saved).unwrap()).unwrap();
    assert_eq!(value["slots"][10]["count"], 1);
    assert_eq!(value["cursor"]["count"], 4);
}

#[test]
fn native_protocol5_crafting_inventory_and_workbench_gui_roundtrip() {
    let server = NativeServer::start();
    let (mut client, _, _) = server.join("RustTester");
    let creative = |slot: i16, id: i16, amount: u8| {
        let mut payload = slot.to_be_bytes().to_vec();
        payload.extend_from_slice(&id.to_be_bytes());
        payload.push(amount);
        payload.extend_from_slice(&0i16.to_be_bytes());
        payload.push(0); // no NBT: single TAG_End byte
        frame(0x10, &payload)
    };
    let click = |client: &mut TcpStream, window: u8, slot: i16, action: i16, button: i8| {
        let mut payload = vec![window];
        payload.extend_from_slice(&slot.to_be_bytes());
        payload.push(button as u8);
        payload.extend_from_slice(&action.to_be_bytes());
        payload.push(0); // normal click
        payload.extend_from_slice(&(-1i16).to_be_bytes()); // empty client claim
        client.write_all(&frame(0x0e, &payload)).unwrap();
        until_packet(client, 0x32, |p| {
            p == [window, action.to_be_bytes()[0], action.to_be_bytes()[1], 1]
        });
        let items = until_packet(client, 0x30, |p| p[0] == window);
        until_packet(client, 0x2f, |p| p.starts_with(&[255, 255, 255]));
        items
    };
    client.write_all(&creative(36, 17, 1)).unwrap();
    until_packet(&mut client, 0x2f, |p| p.starts_with(&[0, 0, 36]));
    click(&mut client, 0, 36, 1, 0);
    let grid = click(&mut client, 0, 1, 2, 0);
    assert_eq!(&grid[3..9], &[0, 5, 4, 0, 0, 0]); // four planks
    click(&mut client, 0, 0, 3, 0); // consume the log
    for (slot, action) in (1..=4).zip(4..=7) {
        click(&mut client, 0, slot, action, 1);
    }
    let table = click(&mut client, 0, 0, 8, 0);
    assert_eq!(&table[3..5], &(-1i16).to_be_bytes()); // ingredients spent
    click(&mut client, 0, 36, 9, 0); // hold crafted table in hotbar

    // Place the crafting table atop the default grass and open its 3x3 GUI.
    // Two cells off the spawn column: #1351 rejects a solid block placed
    // inside the placer's own cell (vanilla self-overlap).
    let mut place = 2i32.to_be_bytes().to_vec();
    place.push(63);
    place.extend_from_slice(&0i32.to_be_bytes());
    place.push(1); // top face
    place.extend_from_slice(&58i16.to_be_bytes());
    place.push(1);
    place.extend_from_slice(&0i16.to_be_bytes());
    place.push(0); // no NBT: single TAG_End byte
    place.extend_from_slice(&[8, 8, 8]);
    client.write_all(&frame(8, &place)).unwrap();
    until_packet(&mut client, 0x23, |p| {
        p.len() >= 11 && p[4] == 64 && p[9] == 58
    });
    let mut use_table = 2i32.to_be_bytes().to_vec();
    use_table.push(64);
    use_table.extend_from_slice(&0i32.to_be_bytes());
    use_table.push(1);
    use_table.extend_from_slice(&(-1i16).to_be_bytes());
    use_table.extend_from_slice(&[8, 8, 8]);
    client.write_all(&frame(8, &use_table)).unwrap();
    let opened = until_packet(&mut client, 0x2d, |p| p.first() == Some(&1));
    assert_open_window_protocol5(&opened, 1, 1, "Crafting", 0);
    until_packet(&mut client, 0x30, |p| p.starts_with(&[1, 0, 46]));
    until_packet(&mut client, 0x2f, |p| p.starts_with(&[255, 255, 255]));

    // Server-owned 3x3 recipe for a wooden pickaxe: three planks and two sticks.
    client.write_all(&creative(36, 5, 3)).unwrap();
    until_packet(&mut client, 0x2f, |p| p.starts_with(&[0, 0, 36]));
    client.write_all(&creative(37, 280, 2)).unwrap();
    until_packet(&mut client, 0x2f, |p| p.starts_with(&[0, 0, 37]));
    let mut action = 10i16;
    let mut do_click = |slot: i16, button: i8| {
        let result = click(&mut client, 1, slot, action, button);
        action += 1;
        result
    };
    do_click(37, 0); // planks: 3
    do_click(1, 1);
    do_click(2, 1);
    do_click(3, 1);
    do_click(38, 0); // sticks: 2
    do_click(5, 1);
    let items = do_click(8, 1);
    assert_eq!(&items[3..9], &[1, 14, 1, 0, 0, 0]); // wooden pickaxe ID 270
    let crafted = do_click(0, 0);
    assert_eq!(&crafted[3..5], &(-1i16).to_be_bytes()); // recipe consumed
    client.write_all(&frame(13, &[1])).unwrap();
    drop(client);
    server.wait_idle();
    let save = server.directory.join("players/rusttester.inventory.json");
    await_file(&save);
    let saved: Value = serde_json::from_slice(&fs::read(save).unwrap()).unwrap();
    assert_eq!(saved["cursor"]["id"], 270);
    assert!(saved["workbench"]
        .as_array()
        .unwrap()
        .iter()
        .all(Value::is_null));
}

#[test]
fn native_single_chest_shared_storage_and_protocol5_gui() {
    let server = NativeServer::start();
    let (mut alice, _, _) = server.join("RustTester");

    // Authoritative Creative chest placement on the default flat grass,
    // two cells off the spawn column (#1351 vanilla self-overlap reject).
    let creative = |slot: i16, id: i16, count: u8| {
        let mut p = slot.to_be_bytes().to_vec();
        p.extend_from_slice(&id.to_be_bytes());
        p.push(count);
        p.extend_from_slice(&0i16.to_be_bytes());
        p.push(0); // no NBT: single TAG_End byte
        frame(0x10, &p)
    };
    alice.write_all(&creative(36, 54, 1)).unwrap();
    until_packet(&mut alice, 0x2f, |p| p.starts_with(&[0, 0, 36]));
    let mut place = 2i32.to_be_bytes().to_vec();
    place.push(63);
    place.extend_from_slice(&0i32.to_be_bytes());
    place.push(1);
    place.extend_from_slice(&54i16.to_be_bytes());
    place.push(1);
    place.extend_from_slice(&0i16.to_be_bytes());
    place.push(0); // no NBT: single TAG_End byte
    place.extend_from_slice(&[8, 8, 8]);
    alice.write_all(&frame(8, &place)).unwrap();
    until_packet(&mut alice, 0x23, |p| {
        p.len() >= 11 && p[4] == 64 && p[9] == 54
    });

    let mut open = 2i32.to_be_bytes().to_vec();
    open.push(64);
    open.extend_from_slice(&0i32.to_be_bytes());
    open.push(1);
    open.extend_from_slice(&(-1i16).to_be_bytes());
    open.extend_from_slice(&[8, 8, 8]);
    alice.write_all(&frame(8, &open)).unwrap();
    let opened = until_packet(&mut alice, 0x2d, |p| p.first() == Some(&1));
    assert_open_window_protocol5(&opened, 1, 0, "Chest", 27);
    until_packet(&mut alice, 0x30, |p| p.starts_with(&[1, 0, 63]));
    until_packet(&mut alice, 0x2f, |p| p.starts_with(&[255, 255, 255]));

    let click = |client: &mut TcpStream, window: u8, slot: i16, action: i16, mode: i8| {
        let mut p = vec![window];
        p.extend_from_slice(&slot.to_be_bytes());
        p.push(0); // left click
        p.extend_from_slice(&action.to_be_bytes());
        p.push(mode as u8);
        p.extend_from_slice(&(-1i16).to_be_bytes()); // untrusted claim
        client.write_all(&frame(0x0e, &p)).unwrap();
        until_packet(client, 0x32, |b| {
            b == [window, action.to_be_bytes()[0], action.to_be_bytes()[1], 1]
        });
        let items = until_packet(client, 0x30, |b| b.first() == Some(&window));
        until_packet(client, 0x2f, |b| b.starts_with(&[255, 255, 255]));
        items
    };
    // Player hotbar slot 37 maps to chest window slot 55.
    alice.write_all(&creative(37, 4, 5)).unwrap();
    until_packet(&mut alice, 0x2f, |p| p.starts_with(&[0, 0, 37]));
    click(&mut alice, 1, 55, 1, 0);
    let contents = click(&mut alice, 1, 0, 2, 0);
    assert_eq!(&contents[3..9], &[0, 4, 5, 0, 0, 0]);

    let stored = server.directory.join("flat.chests.json");
    await_file(&stored);
    let snapshot: Value = serde_json::from_slice(&fs::read(&stored).unwrap()).unwrap();
    assert_eq!(snapshot["entries"]["2,64,0"][0]["count"], 5);

    let (mut bob, _, _) = server.join("TwinAlpha");
    bob.write_all(&frame(8, &open)).unwrap();
    let second = until_packet(&mut bob, 0x2d, |p| p.first() == Some(&1));
    assert_open_window_protocol5(&second, 1, 0, "Chest", 27);
    let second_items = until_packet(&mut bob, 0x30, |p| p.starts_with(&[1, 0, 63]));
    assert_eq!(&second_items[3..9], &[0, 4, 5, 0, 0, 0]);
    until_packet(&mut bob, 0x2f, |p| p.starts_with(&[255, 255, 255]));

    // A shift click transfers one stack, no duplication.
    let moved = click(&mut bob, 1, 0, 1, 1);
    assert_eq!(&moved[3..5], &(-1i16).to_be_bytes());
    let alice_updated = until_packet(&mut alice, 0x30, |p| p.starts_with(&[1, 0, 63]));
    assert_eq!(&alice_updated[3..5], &(-1i16).to_be_bytes());

    bob.write_all(&frame(13, &[1])).unwrap();
    alice.write_all(&frame(13, &[1])).unwrap();
    drop(bob);
    drop(alice);
    server.wait_idle();
    let empty: Value = serde_json::from_slice(&fs::read(stored).unwrap()).unwrap();
    assert!(empty["entries"].as_object().unwrap().is_empty());
}

#[test]
fn native_open_window_packets_cover_other_interactive_gui_blocks() {
    // Exercise each real GUI packet on a single native server connection.
    // Restarting the server and streaming 25 chunks per case made this test
    // unnecessarily slow. Clear the empty block after each case to preserve
    // the original fresh-placement precondition without restarting.
    let server = NativeServer::start();
    let (mut player, _, _) = server.join("RustTester");
    let cases = [
        (23i16, 3u8, "Dispenser", 9u8),
        (158, 10, "Dropper", 9),
        (117, 5, "Brewing Stand", 4),
        (154, 9, "Hopper", 5),
        (116, 4, "Enchant", 0),
        (145, 8, "Repair & Name", 0),
        (146, 0, "Chest", 27),
    ];
    for (index, (block, kind, title, slots)) in cases.into_iter().enumerate() {
        let window_id = u8::try_from(index + 1).unwrap();
        let mut held = 36i16.to_be_bytes().to_vec();
        held.extend_from_slice(&block.to_be_bytes());
        held.push(1);
        held.extend_from_slice(&0i16.to_be_bytes());
        held.push(0); // no NBT: single TAG_End byte
        player.write_all(&frame(0x10, &held)).unwrap();
        let item_id = block.to_be_bytes();
        until_packet(&mut player, 0x2f, |p| {
            p.starts_with(&[0, 0, 36, item_id[0], item_id[1]])
        });

        let mut place = 2i32.to_be_bytes().to_vec();
        place.push(63);
        place.extend_from_slice(&0i32.to_be_bytes());
        place.push(1);
        place.extend_from_slice(&block.to_be_bytes());
        place.push(1);
        place.extend_from_slice(&0i16.to_be_bytes());
        place.push(0); // no NBT: single TAG_End byte
        place.extend_from_slice(&[8, 8, 8]);
        player.write_all(&frame(8, &place)).unwrap();
        until_packet(&mut player, 0x23, |p| p.len() >= 11 && p[4] == 64);

        let mut open = 2i32.to_be_bytes().to_vec();
        open.push(64);
        open.extend_from_slice(&0i32.to_be_bytes());
        open.push(1);
        open.extend_from_slice(&(-1i16).to_be_bytes());
        open.extend_from_slice(&[8, 8, 8]);
        player.write_all(&frame(8, &open)).unwrap();
        let opened = until_packet(&mut player, 0x2d, |p| p.first() == Some(&window_id));
        assert_open_window_protocol5(&opened, window_id, kind, title, slots);
        player.write_all(&frame(13, &[window_id])).unwrap();

        // A Creative Start Dig removes the now-empty GUI block instantly.
        // Verify the real server reports air before exercising the next case.
        let mut dig = vec![0u8];
        dig.extend_from_slice(&2i32.to_be_bytes());
        dig.push(64);
        dig.extend_from_slice(&0i32.to_be_bytes());
        dig.push(1);
        player.write_all(&frame(7, &dig)).unwrap();
        until_packet(&mut player, 0x23, |p| {
            p.len() == 11 && p[4] == 64 && p[9] == 0 && p[10] == 0
        });
    }
}

/// REG-131 / #767: the real Protocol 5 C0E transaction must swap a
/// chest stack with the selected hotbar key and persist both files atomically.
/// This uses a unique temporary world and the compiled Rust server binary.
#[test]
fn reg131_protocol5_chest_number_key_swaps_and_survives_reconnect() {
    let server = NativeServer::start();
    let (mut client, _, _) = server.join("RustTester");

    let creative = |slot: i16, id: i16, count: u8| {
        let mut payload = slot.to_be_bytes().to_vec();
        payload.extend_from_slice(&id.to_be_bytes());
        payload.push(count);
        payload.extend_from_slice(&0i16.to_be_bytes());
        payload.push(0); // no NBT: single TAG_End byte
        frame(0x10, &payload)
    };
    let click = |stream: &mut TcpStream, slot: i16, button: i8, mode: i8, action: i16| {
        let mut payload = vec![1u8];
        payload.extend_from_slice(&slot.to_be_bytes());
        payload.push(button as u8);
        payload.extend_from_slice(&action.to_be_bytes());
        payload.push(mode as u8);
        payload.extend_from_slice(&(-1i16).to_be_bytes());
        stream.write_all(&frame(0x0e, &payload)).unwrap();
        let acknowledged = until_packet(stream, 0x32, |b| {
            b.len() == 4 && b[0] == 1 && b[1..3] == action.to_be_bytes()
        });
        let items = until_packet(stream, 0x30, |b| b.starts_with(&[1, 0, 63]));
        until_packet(stream, 0x2f, |b| b.starts_with(&[255, 255, 255]));
        (acknowledged[3] == 1, items)
    };

    client.write_all(&creative(36, 54, 1)).unwrap();
    until_packet(&mut client, 0x2f, |b| b.starts_with(&[0, 0, 36]));
    let mut place = 2i32.to_be_bytes().to_vec();
    place.push(63);
    place.extend_from_slice(&0i32.to_be_bytes());
    place.push(1);
    place.extend_from_slice(&54i16.to_be_bytes());
    place.push(1);
    place.extend_from_slice(&0i16.to_be_bytes());
    place.push(0); // no NBT: single TAG_End byte
    place.extend_from_slice(&[8, 8, 8]);
    client.write_all(&frame(8, &place)).unwrap();
    until_packet(&mut client, 0x23, |b| {
        b.len() >= 11 && b[4] == 64 && b[9] == 54
    });

    // Hotbar 0 has 3 planks; hotbar 1 has 2 logs. First move the logs
    // into chest slot 0, then swap it with hotbar 0 using number key 1.
    client.write_all(&creative(36, 5, 3)).unwrap();
    until_packet(&mut client, 0x2f, |b| b.starts_with(&[0, 0, 36]));
    client.write_all(&creative(37, 17, 2)).unwrap();
    until_packet(&mut client, 0x2f, |b| b.starts_with(&[0, 0, 37]));

    let mut open = 2i32.to_be_bytes().to_vec();
    open.push(64);
    open.extend_from_slice(&0i32.to_be_bytes());
    open.push(1);
    open.extend_from_slice(&(-1i16).to_be_bytes());
    open.extend_from_slice(&[8, 8, 8]);
    client.write_all(&frame(8, &open)).unwrap();
    let opened = until_packet(&mut client, 0x2d, |b| b.first() == Some(&1));
    assert_open_window_protocol5(&opened, 1, 0, "Chest", 27);
    until_packet(&mut client, 0x30, |b| b.starts_with(&[1, 0, 63]));
    until_packet(&mut client, 0x2f, |b| b.starts_with(&[255, 255, 255]));

    assert!(click(&mut client, 55, 0, 0, 1).0);
    let (_, stocked) = click(&mut client, 0, 0, 0, 2);
    assert_eq!(&stocked[3..9], &[0, 17, 2, 0, 0, 0]);
    let (accepted, swapped) = click(&mut client, 0, 0, 2, 3);
    assert!(accepted, "C0E mode-2 chest-origin hotbar exchange rejected");
    assert_eq!(&swapped[3..9], &[0, 5, 3, 0, 0, 0]);

    let inventory_path = server.directory.join("players/rusttester.inventory.json");
    let chest_path = server.directory.join("flat.chests.json");
    await_file(&inventory_path);
    await_file(&chest_path);
    let inv: Value = serde_json::from_slice(&fs::read(&inventory_path).unwrap()).unwrap();
    let storage: Value = serde_json::from_slice(&fs::read(&chest_path).unwrap()).unwrap();
    assert_eq!(inv["slots"][36]["id"], 17);
    assert_eq!(inv["slots"][36]["count"], 2);
    assert!(inv["slots"][37].is_null());
    assert_eq!(storage["entries"]["2,64,0"][0]["id"], 5);
    assert_eq!(storage["entries"]["2,64,0"][0]["count"], 3);

    let (accepted_bad, _) = click(&mut client, 63, 0, 2, 4);
    assert!(
        !accepted_bad,
        "slot just outside chest window must be refused"
    );
    client.write_all(&frame(13, &[1])).unwrap();
    drop(client);
    server.wait_idle();
    let (rejoined, _, _) = server.join("RustTester");
    drop(rejoined);
    server.wait_idle();
    let final_inventory: Value =
        serde_json::from_slice(&fs::read(&inventory_path).unwrap()).unwrap();
    let final_chest: Value = serde_json::from_slice(&fs::read(&chest_path).unwrap()).unwrap();
    assert_eq!(final_inventory["slots"][36]["id"], 17);
    assert_eq!(final_chest["entries"]["2,64,0"][0]["id"], 5);
}

#[test]
fn native_ender_chest_is_personal_and_survives_reopening_over_tcp() {
    let server = NativeServer::start();
    let (mut alice, _, _) = server.join("RustTester");
    let creative = |slot: i16, id: i16, count: u8| {
        let mut p = slot.to_be_bytes().to_vec();
        p.extend_from_slice(&id.to_be_bytes());
        p.push(count);
        p.extend_from_slice(&0i16.to_be_bytes());
        p.push(0); // no NBT: single TAG_End byte
        frame(0x10, &p)
    };
    alice.write_all(&creative(36, 130, 1)).unwrap();
    until_packet(&mut alice, 0x2f, |p| p.starts_with(&[0, 0, 36]));
    let mut placement = 2i32.to_be_bytes().to_vec();
    placement.push(63);
    placement.extend_from_slice(&0i32.to_be_bytes());
    placement.push(1);
    placement.extend_from_slice(&130i16.to_be_bytes());
    placement.push(1);
    placement.extend_from_slice(&0i16.to_be_bytes());
    placement.push(0); // no NBT: single TAG_End byte
    placement.extend_from_slice(&[8, 8, 8]);
    alice.write_all(&frame(8, &placement)).unwrap();
    until_packet(&mut alice, 0x23, |p| p.len() >= 11 && p[4] == 64);

    let mut open = 2i32.to_be_bytes().to_vec();
    open.push(64);
    open.extend_from_slice(&0i32.to_be_bytes());
    open.push(1);
    open.extend_from_slice(&(-1i16).to_be_bytes());
    open.extend_from_slice(&[8, 8, 8]);
    alice.write_all(&frame(8, &open)).unwrap();
    let gui = until_packet(&mut alice, 0x2d, |p| p.first() == Some(&1));
    assert_open_window_protocol5(&gui, 1, 0, "Ender Chest", 27);
    until_packet(&mut alice, 0x30, |p| p.starts_with(&[1, 0, 63]));
    until_packet(&mut alice, 0x2f, |p| p.starts_with(&[255, 255, 255]));

    alice.write_all(&creative(37, 4, 5)).unwrap();
    until_packet(&mut alice, 0x2f, |p| p.starts_with(&[0, 0, 37]));
    for (slot, action) in [(55i16, 1i16), (0, 2)] {
        let mut data = vec![1];
        data.extend_from_slice(&slot.to_be_bytes());
        data.push(0);
        data.extend_from_slice(&action.to_be_bytes());
        data.push(0);
        data.extend_from_slice(&(-1i16).to_be_bytes());
        alice.write_all(&frame(0x0e, &data)).unwrap();
        until_packet(&mut alice, 0x32, |p| p == [1, 0, action as u8, 1]);
        until_packet(&mut alice, 0x30, |p| p.starts_with(&[1, 0, 63]));
        until_packet(&mut alice, 0x2f, |p| p.starts_with(&[255, 255, 255]));
    }
    let save = server.directory.join("players/rusttester.inventory.json");
    await_file(&save);
    let snapshot: Value = serde_json::from_slice(&fs::read(&save).unwrap()).unwrap();
    assert_eq!(snapshot["ender_chest"][0]["id"], 4);
    assert_eq!(snapshot["ender_chest"][0]["count"], 5);

    alice.write_all(&frame(13, &[1])).unwrap();
    until_packet(&mut alice, 0x30, |p| p.starts_with(&[0, 0, 45]));
    alice.write_all(&frame(8, &open)).unwrap();
    let next = until_packet(&mut alice, 0x2d, |p| p.first() == Some(&2));
    assert_open_window_protocol5(&next, 2, 0, "Ender Chest", 27);
    let items = until_packet(&mut alice, 0x30, |p| p.starts_with(&[2, 0, 63]));
    assert_eq!(&items[3..9], &[0, 4, 5, 0, 0, 0]);
    drop(alice);
    server.wait_idle();
}

#[test]
fn next096_two_fresh_ender_windows_keep_private_storage_after_restart() {
    let names = ["RustTester", "TwinAlpha"];
    let seeded = [(names[0], vec![(36, 4, 5)]), (names[1], vec![(36, 5, 3)])];
    let save_name = |name: &str| format!("players/{}.survival.inventory.json", name.to_lowercase());
    let mut server = NativeServer::start_with_fixture(true, &seeded, false, |directory| {
        let mut world = b"IRW1".to_vec();
        world.extend_from_slice(&1u32.to_be_bytes());
        world.extend_from_slice(&2i32.to_be_bytes());
        world.push(64);
        world.extend_from_slice(&0i32.to_be_bytes());
        world.extend_from_slice(&((130u16 << 4) | 2).to_be_bytes());
        fs::write(directory.join("flat.irw"), world).unwrap();
        // Saved inventory before first enrollment has no Ender Chest field.
        for name in names {
            let path = directory.join(save_name(name));
            let bytes = fs::read(&path).unwrap();
            let mut inventory: Value = serde_json::from_slice(&bytes).unwrap();
            inventory
                .as_object_mut()
                .unwrap()
                .remove("ender_chest")
                .unwrap();
            fs::write(path, serde_json::to_vec(&inventory).unwrap()).unwrap();
        }
    });
    let window_items = |client: &mut TcpStream, window| {
        until_packet(client, 0x30, |p| p.starts_with(&[window, 0, 63]))
    };
    let open = |client: &mut TcpStream, window| {
        client
            .write_all(&frame(
                8,
                &[0, 0, 0, 2, 64, 0, 0, 0, 0, 1, 255, 255, 8, 8, 8],
            ))
            .unwrap();
        let opened = until_packet(client, 0x2d, |p| p.first() == Some(&window));
        assert_open_window_protocol5(&opened, window, 0, "Ender Chest", 27);
        window_items(client, window)
    };
    let close = |client: &mut TcpStream, window| {
        client.write_all(&frame(0x0d, &[window])).unwrap();
        until_packet(client, 0x30, |p| p.starts_with(&[0, 0, 45]));
    };
    let insert = |client: &mut TcpStream, id, count| {
        // Shift-click one real hotbar stack into this player's open chest.
        let payload = [1, 0, 54, 0, 0, 1, 1, 0, id, count, 0, 0, 0];
        client.write_all(&frame(0x0e, &payload)).unwrap();
        let ack = until_packet(client, 0x32, |p| p.starts_with(&[1, 0, 1]));
        assert_eq!(ack, [1, 0, 1, 1]);
    };
    let assert_stock = |items: &[u8], id, count| {
        assert_eq!(&items[3..9], &[0, id, count, 0, 0, 0]);
        assert_eq!(
            &items[9..],
            &[255; 62 * 2],
            "all remaining slots, including moved hotbar, are empty"
        );
    };
    let (mut alice, _, _) = server.join(names[0]);
    let (mut bob, _, _) = server.join(names[1]);
    for (client, id, count) in [(&mut alice, 4, 5), (&mut bob, 5, 3)] {
        let first = open(client, 1);
        assert_eq!(&first[3..111], &[255; 54 * 2]);
        assert_eq!(&first[111..117], &[0, id, count, 0, 0, 0]);
    }
    for (client, id, count) in [(&mut alice, 4, 5), (&mut bob, 5, 3)] {
        insert(client, id, count);
        assert_stock(&window_items(client, 1), id, count);
    }
    for (client, id, count) in [(&mut alice, 4, 5), (&mut bob, 5, 3)] {
        close(client, 1);
        assert_stock(&open(client, 2), id, count);
    }

    drop(alice);
    drop(bob);
    server.wait_idle();
    server
        .process
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"/stop\n")
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        if let Some(status) = server.process.try_wait().unwrap() {
            assert!(status.success());
            break;
        }
        assert!(Instant::now() < deadline, "clean stop did not finish");
        thread::sleep(Duration::from_millis(25));
    }
    for (name, id, count) in [(names[0], 4, 5), (names[1], 5, 3)] {
        let raw = fs::read(server.directory.join(save_name(name))).unwrap();
        let value: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(
            value["ender_chest"][0],
            json!({"id": id, "count": count, "damage": 0})
        );
        assert!(value["ender_chest"].as_array().unwrap()[1..]
            .iter()
            .all(Value::is_null));
        assert!(value["slots"][36].is_null());
    }

    let (child, port) = restart_in(&server.directory, true);
    server.process = child;
    server.port = port;
    let (mut alice, _, _) = server.join(names[0]);
    let (mut bob, _, _) = server.join(names[1]);
    assert_stock(&open(&mut alice, 1), 4, 5);
    assert_stock(&open(&mut bob, 1), 5, 3);
    drop(alice);
    drop(bob);
    server.wait_idle();
}

#[test]
fn add056_furnace_comparator_tracks_reserve_fuel_during_one_burn() {
    let item = |id: i16, count: u8| json!({"id": id, "count": count, "damage": 0});
    let fixed = json!([item(15, 12), null, item(265, 1)]);
    let stocked = json!([item(15, 12), item(263, 1), item(265, 1)]);
    let server = NativeServer::start_with_fixture(
        true,
        &[("RustTester", vec![(36, 263, 1)])],
        false,
        |directory| {
            // Lit furnace -> east-facing comparator -> one dust on flat ground.
            // Thirteen items across three 64-capacity slots give strength one;
            // a fourteenth crosses the threshold for strength two.
            let mut world = b"IRW1".to_vec();
            world.extend_from_slice(&3u32.to_be_bytes());
            for (x, raw) in [(2i32, (62u16 << 4) | 2), (3, (149 << 4) | 1), (4, 55 << 4)] {
                world.extend_from_slice(&x.to_be_bytes());
                world.push(64);
                world.extend_from_slice(&0i32.to_be_bytes());
                world.extend_from_slice(&raw.to_be_bytes());
            }
            fs::write(directory.join("flat.irw"), world).unwrap();
            fs::write(
                directory.join("flat.furnaces.json"),
                serde_json::to_vec(&json!({
                    "version": 1,
                    "entries": {"2,64,0": {
                        "slots": fixed, "cook": 10, "burn_left": 400, "burn_total": 1600
                    }}
                }))
                .unwrap(),
            )
            .unwrap();
        },
    );
    let saved_slots = || {
        let raw = fs::read(server.directory.join("flat.furnaces.json")).unwrap();
        let document: Value = serde_json::from_slice(&raw).unwrap();
        document["entries"]["2,64,0"]["slots"].clone()
    };
    let dust_power = || {
        let raw = fs::read(server.directory.join("flat.irw")).unwrap();
        let dust = raw[8..]
            .chunks_exact(11)
            .find(|entry| entry[..9] == [0, 0, 0, 4, 64, 0, 0, 0, 0])
            .expect("seeded output dust");
        let block = u16::from_be_bytes([dust[9], dust[10]]);
        assert_eq!(block >> 4, 55);
        (block & 15) as u8
    };
    let (mut client, _, _) = server.join("RustTester");
    client
        .write_all(&frame(
            8,
            &[0, 0, 0, 2, 64, 0, 0, 0, 0, 1, 255, 255, 8, 8, 8],
        ))
        .unwrap();
    let opened = until_packet(&mut client, 0x2d, |p| p.get(1) == Some(&2));
    let window = opened[0];
    assert_open_window_protocol5(&opened, window, 2, "Furnace", 3);
    let mut cook = Vec::new();
    let mut burn = Vec::new();
    let mut observe = |body: &[u8]| {
        if body.len() == 5 && body[0] == window {
            let value = i16::from_be_bytes([body[3], body[4]]);
            match u16::from_be_bytes([body[1], body[2]]) {
                0 => cook.push(value),
                1 => burn.push(value),
                2 => assert_eq!(value, 1600),
                _ => {}
            }
        }
        cook.len()
    };
    let output_change = |body: &[u8]| {
        if !body.starts_with(&[0, 0, 0, 4, 64, 0, 0, 0, 0]) {
            return None;
        }
        assert!(block_change_is(body, 64, 55));
        body.last().copied()
    };
    let mut initial_cook_samples = 0;
    for _ in 0..MAX_PACKETS {
        let (id, body) = receive(&mut client);
        match id {
            0 if body.len() == 4 => client.write_all(&frame(0, &body)).unwrap(),
            0x31 => initial_cook_samples = observe(&body),
            0x23 => {
                if let Some(power) = output_change(&body) {
                    assert_eq!(power, 1, "output changed with fixed slots");
                }
            }
            0x40 => panic!("client disconnected during furnace warm-up: {body:?}"),
            _ => {}
        }
        if initial_cook_samples >= 4 {
            break;
        }
    }
    assert_eq!(initial_cook_samples, 4, "expected live cook progress");
    assert_eq!(saved_slots(), fixed);
    assert_eq!(
        dust_power(),
        1,
        "cooking with fixed slots must not increase power"
    );

    for (action, slot, expected_slots, expected_power) in
        [(7u8, 30i16, &stocked, 2), (8, 1, &fixed, 1)]
    {
        let mut click = vec![window];
        click.extend_from_slice(&slot.to_be_bytes());
        click.extend_from_slice(&[0, 0, action, 1]); // left shift-click, action number
        click.extend_from_slice(&[1, 7, 1, 0, 0, 0]); // one coal, no item tag
        client.write_all(&frame(0x0e, &click)).unwrap();

        let mut accepted = false;
        let mut changed = false;
        for _ in 0..MAX_PACKETS {
            let (id, body) = receive(&mut client);
            match id {
                0 if body.len() == 4 => client.write_all(&frame(0, &body)).unwrap(),
                0x31 => {
                    observe(&body);
                }
                0x32 if body.starts_with(&[window, 0, action]) => {
                    assert_eq!(body, [window, 0, action, 1]);
                    accepted = true;
                }
                0x23 => {
                    if let Some(power) = output_change(&body) {
                        assert_eq!(power, expected_power);
                        changed = true;
                    }
                }
                0x40 => panic!("client disconnected during furnace update: {body:?}"),
                _ => {}
            }
            if accepted && changed {
                break;
            }
        }
        assert!(
            accepted && changed,
            "no committed dust update for action {action}"
        );
        assert_eq!(&saved_slots(), expected_slots);
        assert_eq!(dust_power(), expected_power);
    }
    assert!(
        cook[3] > cook[0],
        "the furnace must cook while its slots are fixed"
    );
    assert!(cook.iter().all(|value| (10..200).contains(value)));
    assert!(!burn.is_empty(), "expected live burn-progress packets");
    assert!(burn.iter().all(|value| (1..=400).contains(value)));
    assert!(burn.windows(2).all(|pair| pair[0] >= pair[1]));
    drop(client);
    server.wait_idle();
}

#[test]
fn native_furnace_protocol5_gui_fuel_and_20tps_smelting() {
    let server = NativeServer::start();
    let (mut alice, _, _) = server.join("RustTester");
    let creative = |slot: i16, id: i16, count: u8| {
        let mut bytes = slot.to_be_bytes().to_vec();
        bytes.extend_from_slice(&id.to_be_bytes());
        bytes.push(count);
        bytes.extend_from_slice(&0i16.to_be_bytes());
        bytes.push(0); // no NBT: single TAG_End byte
        frame(0x10, &bytes)
    };
    // Place an unlit furnace above the grass at the origin.
    alice.write_all(&creative(36, 61, 1)).unwrap();
    until_packet(&mut alice, 0x2f, |p| p.starts_with(&[0, 0, 36]));
    let mut place = 2i32.to_be_bytes().to_vec();
    place.push(63);
    place.extend_from_slice(&0i32.to_be_bytes());
    place.push(1);
    place.extend_from_slice(&61i16.to_be_bytes());
    place.push(1);
    place.extend_from_slice(&0i16.to_be_bytes());
    place.push(0); // no NBT: single TAG_End byte
    place.extend_from_slice(&[8, 8, 8]);
    alice.write_all(&frame(8, &place)).unwrap();
    until_packet(&mut alice, 0x23, |p| {
        p.len() >= 11 && p[4] == 64 && p[9] == 61
    });
    let mut open = 2i32.to_be_bytes().to_vec();
    open.push(64);
    open.extend_from_slice(&0i32.to_be_bytes());
    open.push(1);
    open.extend_from_slice(&(-1i16).to_be_bytes());
    open.extend_from_slice(&[8, 8, 8]);
    alice.write_all(&frame(8, &open)).unwrap();
    let opened = until_packet(&mut alice, 0x2d, |p| p.first() == Some(&1));
    // 1.7.10 Open Window: id, numeric type 2, varshort UTF-16BE title,
    // slots, title flag.
    let mut expected_open = vec![1, 2];
    expected_open.extend_from_slice(&14u16.to_be_bytes());
    expected_open.extend_from_slice(
        &"Furnace"
            .encode_utf16()
            .flat_map(u16::to_be_bytes)
            .collect::<Vec<u8>>(),
    );
    expected_open.extend_from_slice(&[3, 1]);
    assert_eq!(opened, expected_open);
    until_packet(&mut alice, 0x30, |p| p.starts_with(&[1, 0, 39]));
    for property in 0..3u8 {
        until_packet(&mut alice, 0x31, |p| {
            p.len() == 5 && p[0] == 1 && p[2] == property
        });
    }
    until_packet(&mut alice, 0x2f, |p| p.starts_with(&[255, 255, 255]));
    alice.write_all(&creative(37, 15, 1)).unwrap();
    until_packet(&mut alice, 0x2f, |p| p.starts_with(&[0, 0, 37]));
    alice.write_all(&creative(38, 263, 1)).unwrap();
    until_packet(&mut alice, 0x2f, |p| p.starts_with(&[0, 0, 38]));

    let shift = |client: &mut TcpStream, slot: i16, action: i16| {
        let mut data = vec![1];
        data.extend_from_slice(&slot.to_be_bytes());
        data.push(0);
        data.extend_from_slice(&action.to_be_bytes());
        data.push(1); // shift-click
        data.extend_from_slice(&(-1i16).to_be_bytes());
        client.write_all(&frame(0x0e, &data)).unwrap();
        until_packet(client, 0x32, |p| {
            p == [1, action.to_be_bytes()[0], action.to_be_bytes()[1], 1]
        });
    };
    shift(&mut alice, 31, 1); // input from hotbar 37
    until_packet(&mut alice, 0x30, |p| p.starts_with(&[1, 0, 39]));
    // Some properties may be queued before the cursor Set Slot packet.
    until_packet(&mut alice, 0x2f, |p| p.starts_with(&[255, 255, 255]));
    shift(&mut alice, 32, 2); // coal from hotbar 38
    until_packet(&mut alice, 0x30, |p| p.starts_with(&[1, 0, 39]));
    until_packet(&mut alice, 0x2f, |p| p.starts_with(&[255, 255, 255]));

    let saved_path = server.directory.join("flat.furnaces.json");
    await_file(&saved_path);
    let deadline = Instant::now() + Duration::from_secs(16);
    let completed = loop {
        let document: Value = serde_json::from_slice(&fs::read(&saved_path).unwrap()).unwrap();
        let furnace = &document["entries"]["2,64,0"];
        if furnace["slots"][2]["id"] == 265 {
            break furnace.clone();
        }
        assert!(
            Instant::now() < deadline,
            "200-tick iron smelting did not finish"
        );
        thread::sleep(Duration::from_millis(70));
    };
    assert!(
        completed["slots"][0].is_null(),
        "one ore should be consumed"
    );
    assert!(
        completed["slots"][1].is_null(),
        "one coal should be consumed"
    );
    assert_eq!(completed["slots"][2]["count"], 1);
    assert_eq!(completed["burn_total"], 1600);
    assert!(completed["burn_left"].as_u64().unwrap() > 0);
    // A second viewer gets the existing result and current progress properties.
    let (mut bob, _, _) = server.join("TwinAlpha");
    bob.write_all(&frame(8, &open)).unwrap();
    let second_window = until_packet(&mut bob, 0x2d, |p| p.first() == Some(&1));
    assert_open_window_protocol5(&second_window, 1, 2, "Furnace", 3);
    let items = until_packet(&mut bob, 0x30, |p| p.starts_with(&[1, 0, 39]));
    assert!(items.windows(6).any(|s| s == [1, 9, 1, 0, 0, 0]));
    for property in 0..3u8 {
        until_packet(&mut bob, 0x31, |p| {
            p.len() == 5 && p[0] == 1 && p[2] == property
        });
    }
    until_packet(&mut bob, 0x2f, |p| p.starts_with(&[255, 255, 255]));
    shift(&mut bob, 2, 3); // extract output through authoritative transaction
    until_packet(&mut bob, 0x30, |p| p.starts_with(&[1, 0, 39]));
    until_packet(&mut bob, 0x2f, |p| p.starts_with(&[255, 255, 255]));
    drop(bob);
    drop(alice);
    server.wait_idle();
    let updated: Value = serde_json::from_slice(&fs::read(saved_path).unwrap()).unwrap();
    assert!(updated["entries"]["2,64,0"]["slots"][2].is_null());
    let inv = server.directory.join("players/twinalpha.inventory.json");
    await_file(&inv);
    let value: Value = serde_json::from_slice(&fs::read(inv).unwrap()).unwrap();
    assert!(value["slots"]
        .as_array()
        .unwrap()
        .iter()
        .any(|entry| entry["id"] == 265));
}

#[test]
fn survival_instant_torch_mining_needs_only_start_packet() {
    let server = NativeServer::start_with_mode_and_items(true, &[(36, 50)]);
    let (mut client, _, _) = server.join("RustTester");

    // Place a torch with a genuine server-owned hotbar stack, then mine
    // it using only C07 Start. Vanilla 1.7.10 sends no Finish for instabreak.
    let mut place = 0i32.to_be_bytes().to_vec();
    place.push(63);
    place.extend_from_slice(&0i32.to_be_bytes());
    place.push(1);
    place.extend_from_slice(&50i16.to_be_bytes());
    place.push(1);
    place.extend_from_slice(&0i16.to_be_bytes());
    place.push(0); // no NBT: single TAG_End byte
    place.extend_from_slice(&[8, 8, 8]);
    client.write_all(&frame(8, &place)).unwrap();
    until_packet(&mut client, 0x23, |p| {
        p.len() >= 11 && p[4] == 64 && p[9] == 50
    });

    let mut dig = vec![0u8];
    dig.extend_from_slice(&0i32.to_be_bytes());
    dig.push(64);
    dig.extend_from_slice(&0i32.to_be_bytes());
    dig.push(1);
    client.write_all(&frame(7, &dig)).unwrap();
    until_packet(&mut client, 0x23, |p| {
        p.len() >= 11 && p[4] == 64 && p[9] == 0
    });
}

#[test]
fn creative_can_break_flat_bedrock_at_y60_with_one_start_packet() {
    let server = NativeServer::start();
    let (mut client, _, _) = server.join("RustTester");
    // The flat world's y=60 layer is bedrock. Creative may break it;
    // rejecting all y<=60 created apparently random mining failures.
    let mut dig = vec![0u8];
    dig.extend_from_slice(&0i32.to_be_bytes());
    dig.push(60);
    dig.extend_from_slice(&0i32.to_be_bytes());
    dig.push(1);
    client.write_all(&frame(7, &dig)).unwrap();
    until_packet(&mut client, 0x23, |p| {
        p.len() >= 11 && p[4] == 60 && p[9] == 0
    });
}

#[test]
fn survival_decorative_mining_drops_blocks_and_clears_tile_state() {
    // Mine via C07 after real C08 placement; test both ordinary decorative
    // blocks and the item->block IDs of signs and flowerpots.
    for (held_block, placed_block, drop_id) in [
        (25_i16, 25_i16, 25_i16), // note block
        (323, 63, 323),           // standing sign
        (84, 84, 84),             // jukebox
        (390, 140, 390),          // flower pot
    ] {
        let server = NativeServer::start_with_mode_and_items(
            true,
            &[(36, held_block), (37, 286)], // golden axe
        );
        let (mut client, _, _) = server.join("RustTester");
        // Move before placing a solid block at the spawn position. Moving out
        // afterwards crosses that block and correctly triggers a correction.
        send_position(&mut client, 4.5, 64.0, 0.5);
        let mut place = 0i32.to_be_bytes().to_vec();
        place.push(63);
        place.extend_from_slice(&0i32.to_be_bytes());
        place.push(1);
        place.extend_from_slice(&held_block.to_be_bytes());
        place.push(1);
        place.extend_from_slice(&0i16.to_be_bytes());
        place.push(0); // no NBT: single TAG_End byte
        place.extend_from_slice(&[8, 8, 8]);
        client.write_all(&frame(8, &place)).unwrap();
        until_packet(&mut client, 0x23, |p| {
            block_change_is(p, 64, placed_block as u32)
        });
        client.write_all(&frame(9, &1i16.to_be_bytes())).unwrap();
        let mut start = vec![0u8];
        start.extend_from_slice(&0i32.to_be_bytes());
        start.push(64);
        start.extend_from_slice(&0i32.to_be_bytes());
        start.push(1);
        let mut finish = start.clone();
        finish[0] = 2;
        client.write_all(&frame(7, &start)).unwrap();
        thread::sleep(Duration::from_millis(950));
        client.write_all(&frame(7, &finish)).unwrap();
        until_packet(&mut client, 0x23, |p| {
            p.len() == 11 && p[4] == 64 && p[9] == 0
        });
        let sidecar = server.directory.join("flat.decorations.json");
        let drops_path = server.directory.join("flat.drops.json");
        await_file(&sidecar);
        await_file(&drops_path);
        let state: Value = serde_json::from_slice(&fs::read(&sidecar).unwrap()).unwrap();
        for field in ["signs", "notes", "records", "pots"] {
            assert!(
                state[field].as_object().unwrap().is_empty(),
                "orphaned {field} after mining block {placed_block}",
            );
        }
        let ground: Value = serde_json::from_slice(&fs::read(drops_path).unwrap()).unwrap();
        let entities = ground["entries"].as_object().unwrap();
        assert_eq!(entities.len(), 1, "block {placed_block} must drop once");
        assert_eq!(entities.values().next().unwrap()["stack"]["id"], drop_id);
        drop(client);
        server.wait_idle();
    }
}

#[test]
fn survival_unsupported_drop_falls_under_gravity_and_is_collected() {
    // REG-151 / #856: a drop left above a freshly dug hole is unsupported
    // and must fall under the 20TPS server-owned gravity, land on the new
    // surface, be persisted in the ground sidecar before its packet is
    // announced, and stay collectable afterwards.
    let server = NativeServer::start_with_mode_and_items(true, &[(36, 273i16)]);
    let (mut client, _, spawn) = server.join("RustTester");
    assert_eq!(spawn, [0.5, 64.0, 0.5]);
    send_position(&mut client, 4.5, 64.0, 0.5);

    // Dig the grass at (0,63,0) with a diamond shovel. Its dirt drop
    // spawns at 63.5 on top of the remaining dirt, so it rests.
    let mut grass = vec![0u8];
    grass.extend_from_slice(&0i32.to_be_bytes());
    grass.push(63);
    grass.extend_from_slice(&0i32.to_be_bytes());
    grass.push(1);
    let mut grass_done = grass.clone();
    grass_done[0] = 2;
    client.write_all(&frame(7, &grass)).unwrap();
    thread::sleep(Duration::from_millis(1200));
    client.write_all(&frame(7, &grass_done)).unwrap();
    let mut saw_grass_air = false;
    let mut saw_spawn_63 = false;
    let deadline = Instant::now() + Duration::from_secs(25);
    while (!saw_grass_air || !saw_spawn_63) && Instant::now() < deadline {
        let (pid, body) = pump(&mut client);
        saw_grass_air |= pid == 0x23 && body.len() == 11 && body[4] == 63 && body[9] == 0;
        saw_spawn_63 |= pid == 0x0e
            && body.len() >= 24
            && body[5] == 2
            && i32::from_be_bytes(body[10..14].try_into().unwrap()) == 2032;
    }
    assert!(
        saw_grass_air && saw_spawn_63,
        "mined grass must clear the block (0x23) and spawn a drop at 63.5 (0x0e)"
    );

    // Dig the dirt under the drop: the drop loses its support at 62.5.
    let mut soil = vec![0u8];
    soil.extend_from_slice(&0i32.to_be_bytes());
    soil.push(62);
    soil.extend_from_slice(&0i32.to_be_bytes());
    soil.push(1);
    let mut soil_done = soil.clone();
    soil_done[0] = 2;
    client.write_all(&frame(7, &soil)).unwrap();
    thread::sleep(Duration::from_millis(1200));
    client.write_all(&frame(7, &soil_done)).unwrap();
    let mut saw_soil_air = false;
    let mut saw_land_62 = false;
    let mut saw_merge_destroy = false;
    let deadline = Instant::now() + Duration::from_secs(25);
    while (!saw_soil_air || !saw_land_62 || !saw_merge_destroy) && Instant::now() < deadline {
        let (pid, body) = pump(&mut client);
        saw_soil_air |= pid == 0x23 && body.len() == 11 && body[4] == 62 && body[9] == 0;
        saw_land_62 |= pid == 0x28
            && body.len() == 19
            && i32::from_be_bytes(body[9..13].try_into().unwrap()) == 2000;
        // Destroy entity (0x13): the two identical resting dirt stacks merge.
        saw_merge_destroy |= pid == 0x13 && body.len() == 5;
    }
    // The unsupported 63.5 drop falls to the new floor centre, 62.5 (2000).
    assert!(
        saw_soil_air && saw_land_62,
        "clearing the support (0x23) must be followed by a gravity teleport to 62.5 (0x28)"
    );
    // The sidecar already holds the two landed drops merged into one
    // 2-dirt entity in the shared cell at the persisted landing height.
    let drops_path = server.directory.join("flat.drops.json");
    await_file(&drops_path);
    let ground: Value = serde_json::from_slice(&fs::read(&drops_path).unwrap()).unwrap();
    let entities = ground["entries"].as_object().unwrap();
    assert_eq!(
        entities.len(),
        1,
        "identical dirt drops in one cell merge into a single entity"
    );
    assert!(
        saw_merge_destroy,
        "the absorbed entity's destroy packet (0x13) is announced"
    );
    for entry in entities.values() {
        assert_eq!(entry["stack"]["id"], 3, "grass and dirt drop as dirt");
        assert_eq!(entry["stack"]["count"].as_i64().unwrap(), 2);
        assert_eq!(entry["position"][1].as_i64().unwrap(), 2000);
    }

    // Walking within pickup range collects an entity (delay has elapsed).
    send_position(&mut client, 1.5, 64.0, 0.5);
    until_packet(&mut client, 0x0d, |_| true);

    drop(client);
    server.wait_idle();
}

/// Restart a fresh native server over the same isolated test directory.
/// REG-188 uses this to prove a saved session reloads byte-identical.
fn restart_in(directory: &Path, survival: bool) -> (Child, u16) {
    let reservation = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = reservation.local_addr().unwrap().port();
    drop(reservation);
    let mut command = Command::new(env!("CARGO_BIN_EXE_vanilla-server"));
    if survival {
        command.arg("--survival");
    }
    let child = command
        .args(["--bind", &format!("127.0.0.1:{port}")])
        .arg("--whitelist")
        .arg(directory.join("whitelist.json"))
        .arg("--world")
        .arg(directory.join("flat.irw"))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            break;
        }
        assert!(Instant::now() < deadline, "restarted server did not start");
        thread::sleep(Duration::from_millis(50));
    }
    (child, port)
}
/// Send a Protocol 5 start-dig (action 0) and finished (action 2) pair for
/// one block with a short break time in between.
fn dig_block(socket: &mut TcpStream, x: i32, y: i32, z: i32) {
    let mut dig = vec![0u8];
    dig.extend_from_slice(&x.to_be_bytes());
    dig.push(y as u8);
    dig.extend_from_slice(&z.to_be_bytes());
    dig.push(1); // face: top
    socket.write_all(&frame(7, &dig)).unwrap();
    thread::sleep(Duration::from_millis(1200));
    dig[0] = 2; // finished digging
    socket.write_all(&frame(7, &dig)).unwrap();
}

#[test]
fn negative_position_survives_logout_restart_and_rejoin() {
    // REG-188 / #824: a Creative session parked at negative X/Z must keep
    // its exact position and inventory across a genuine /stop + restart.
    // The native S08 eye-height offset (+1.62) is undone by read_position,
    // so the assertion compares true server feet coordinates.
    let mut server = NativeServer::start();
    let (mut client, _, spawn) = server.join("Positioner");
    assert_eq!(spawn, [0.5, 64.0, 0.5]);
    server
        .process
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"/give Positioner 1 8\n")
        .unwrap();
    let inventory_path = server.directory.join("players/positioner.inventory.json");
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if fs::read(&inventory_path).is_ok_and(|raw| {
            serde_json::from_slice::<Value>(&raw)
                .map(|inv| {
                    inv["slots"]
                        .as_array()
                        .map(|slots| {
                            slots
                                .iter()
                                .filter(|s| s["id"].as_i64() == Some(1))
                                .map(|s| s["count"].as_u64().unwrap_or(0))
                                .sum::<u64>()
                                == 8
                        })
                        .unwrap_or(false)
                })
                .unwrap_or(false)
        }) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "granted items never reached the inventory sidecar"
        );
        thread::sleep(Duration::from_millis(50));
    }

    // Park at a deep negative corner, then log out cleanly.
    send_position(&mut client, -16.0, 64.0, -16.0);
    thread::sleep(Duration::from_millis(1200));
    server
        .process
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"/stop\n")
        .unwrap();
    until_packet(&mut client, 0x40, |_| true);
    drop(client);
    let deadline = Instant::now() + Duration::from_secs(25);
    loop {
        if let Some(exit) = server.process.try_wait().unwrap() {
            assert!(exit.success(), "graceful /stop failed: {exit}");
            break;
        }
        assert!(Instant::now() < deadline, "/stop left workers running");
        thread::sleep(Duration::from_millis(50));
    }

    // A genuine restart of the same isolated world restores the exact
    // negative position and the untouched eight items.
    let (child, port) = restart_in(&server.directory, false);
    server.process = child;
    server.port = port;
    let (rejoined, _, restored) = server.join("Positioner");
    assert!(
        (restored[0] + 16.0).abs() < 1e-6 && (restored[2] + 16.0).abs() < 1e-6,
        "restart lost the negative corner: {restored:?}"
    );
    assert!(
        (restored[1] - 64.0).abs() < 1e-6,
        "restart changed the saved feet height: {restored:?}"
    );
    let reloaded: Value = serde_json::from_slice(&fs::read(&inventory_path).unwrap()).unwrap();
    let total = reloaded["slots"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|slot| slot["id"].as_i64() == Some(1))
        .map(|slot| slot["count"].as_u64().unwrap_or(0))
        .sum::<u64>();
    assert_eq!(total, 8, "restart changed the player's ItemStack count");
    drop(rejoined);
}

#[test]
fn survival_partial_pickup_keeps_remainder_on_the_same_entity() {
    // REG-153 / #856: a nearly-full inventory must accept only the items
    // that fit, keep the merged ground entity alive with a DataWatcher
    // count re-announcement (no 0x0d/0x13), and persist both the shrunk
    // remainder and the grown inventory slot durably.
    let mut seed = vec![(36usize, 273i16, 1u8), (37, 3, 63u8)];
    seed.extend((38..45).map(|slot| (slot, 3i16, 64u8)));
    seed.extend((9..36).map(|slot| (slot, 3i16, 64u8)));
    let server = NativeServer::start_with_stacks(true, &[("RustTester", seed)], false);
    let (mut client, _, spawn) = server.join("RustTester");
    assert_eq!(spawn, [0.5, 64.0, 0.5]);
    // Outside pickup range while the two drops merge in the (0,62,0) cell.
    send_position(&mut client, 4.5, 64.0, 0.5);
    dig_block(&mut client, 0, 63, 0);
    dig_block(&mut client, 0, 62, 0);
    let mut saw_land_62 = false;
    let mut saw_merge_destroy = false;
    let deadline = Instant::now() + Duration::from_secs(25);
    while (!saw_land_62 || !saw_merge_destroy) && Instant::now() < deadline {
        let (pid, body) = pump(&mut client);
        saw_land_62 |= pid == 0x28
            && body.len() == 19
            && i32::from_be_bytes(body[9..13].try_into().unwrap()) == 2000;
        saw_merge_destroy |= pid == 0x13 && body.len() == 5;
    }
    assert!(
        saw_land_62 && saw_merge_destroy,
        "the two dirt drops must merge into one resting entity"
    );

    // One dirt fits slot 37 (63 -> 64). The surviving count-1 entity is
    // re-announced by 0x1c metadata and must never be collected/destroyed.
    send_position(&mut client, 1.5, 64.0, 0.5);
    let mut saw_collect = false;
    let mut saw_remainder_update = false;
    let deadline = Instant::now() + Duration::from_secs(25);
    while !saw_remainder_update && Instant::now() < deadline {
        let (pid, body) = pump(&mut client);
        saw_collect |= pid == 0x0d;
        saw_remainder_update |=
            pid == 0x1c && body.len() == 12 && body[5..7] == [0, 3] && body[7] == 1;
    }
    assert!(
        saw_remainder_update,
        "a partial pickup re-announces the surviving stack via 0x1c"
    );
    assert!(
        !saw_collect,
        "a surviving ground entity is never announced as collected (0x0d)"
    );

    // Both sides of the transfer were journaled before the packet: the
    // inventory holds a full 64-dirt slot and the sidecar one 1-dirt drop.
    let inventory: Value = serde_json::from_slice(
        &fs::read(
            server
                .directory
                .join("players/rusttester.survival.inventory.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(inventory["slots"][37]["id"], 3);
    assert_eq!(inventory["slots"][37]["count"].as_i64().unwrap(), 64);
    let drops_path = server.directory.join("flat.drops.json");
    await_file(&drops_path);
    let ground: Value = serde_json::from_slice(&fs::read(&drops_path).unwrap()).unwrap();
    let entities = ground["entries"].as_object().unwrap();
    assert_eq!(entities.len(), 1, "the remainder stays one ground entity");
    for entry in entities.values() {
        assert_eq!(entry["stack"]["id"], 3);
        assert_eq!(
            entry["stack"]["count"].as_i64().unwrap(),
            1,
            "exactly the non-fitting item remains on the ground"
        );
        assert_eq!(entry["position"][1].as_i64().unwrap(), 2000);
    }
    drop(client);
    server.wait_idle();
}

#[test]
fn two_players_competing_for_one_drop_are_credited_exactly_once() {
    // REG-153 / #856: both twins wait inside pickup range of one drop.
    // Whichever session polls first must claim it; after a graceful /stop
    // the dirt must be accounted for exactly once across both persisted
    // inventories, and the sidecar must be empty.
    let shovel = vec![(36usize, 273i16, 1u8)];
    let mut server = NativeServer::start_with_stacks(
        true,
        &[("TwinAlpha", shovel.clone()), ("TwinBeta", shovel)],
        false,
    );
    let (mut alpha, _, alpha_spawn) = server.join("TwinAlpha");
    let (mut beta, _, beta_spawn) = server.join("TwinBeta");
    assert_eq!(alpha_spawn, [0.5, 64.0, 0.5]);
    assert_eq!(beta_spawn, [0.5, 64.0, 0.5]);

    // TwinAlpha digs the grass under its feet: the single dirt drop lands
    // inside both players' pickup ranges and both sessions compete for it.
    dig_block(&mut alpha, 0, 63, 0);

    // Let the pickup loop run to completion before shutting down: the
    // sidecar empties once exactly one session has committed the transfer.
    let drops_path = server.directory.join("flat.drops.json");
    await_file(&drops_path);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let ground: Value = serde_json::from_slice(&fs::read(&drops_path).unwrap()).unwrap();
        if ground["entries"].as_object().unwrap().is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "neither twin collected the contested drop"
        );
        thread::sleep(Duration::from_millis(100));
    }

    // Graceful shutdown flushes both sessions and the sidecar durably.
    server
        .process
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"/stop\n")
        .unwrap();
    until_packet(&mut alpha, 0x40, |_| true);
    until_packet(&mut beta, 0x40, |_| true);
    let deadline = Instant::now() + Duration::from_secs(25);
    let exit = loop {
        if let Some(exit) = server.process.try_wait().unwrap() {
            break exit;
        }
        assert!(Instant::now() < deadline, "/stop left workers running");
        thread::sleep(Duration::from_millis(50));
    };
    assert!(
        exit.success(),
        "server failed graceful two-client /stop: {exit}"
    );

    let mut credited = 0u64;
    let mut holders = 0usize;
    for name in ["twinalpha", "twinbeta"] {
        let inventory: Value = serde_json::from_slice(
            &fs::read(
                server
                    .directory
                    .join(format!("players/{name}.survival.inventory.json")),
            )
            .unwrap(),
        )
        .unwrap();
        let slots = inventory["slots"].as_array().unwrap();
        let dirt = slots
            .iter()
            .filter(|slot| slot["id"].as_i64() == Some(3))
            .map(|slot| slot["count"].as_u64().unwrap())
            .sum::<u64>();
        credited += dirt;
        holders += usize::from(dirt > 0);
    }
    assert_eq!(credited, 1, "the drop is credited exactly once overall");
    assert_eq!(holders, 1, "exactly one of the two players holds the dirt");
    let ground: Value =
        serde_json::from_slice(&fs::read(server.directory.join("flat.drops.json")).unwrap())
            .unwrap();
    assert_eq!(
        ground["entries"].as_object().unwrap().len(),
        0,
        "the contested drop left the ground store"
    );
    drop(alpha);
    drop(beta);
}

#[test]
fn rejoin_resyncs_ground_items_and_allows_pickup() {
    // REG-153 / #856: a drop that outlives a disconnect must be re-sent to
    // the rejoining client under its original entity id, remain collectable,
    // and leave the sidecar on pickup.
    let server = NativeServer::start_with_mode_and_items(true, &[(36, 273i16)]);
    let (mut client, _, _) = server.join("RustTester");
    // Stay outside pickup range so the drop must survive the disconnect.
    send_position(&mut client, 4.5, 64.0, 0.5);
    dig_block(&mut client, 0, 63, 0);

    let spawn_body = until_packet(&mut client, 0x0e, |body| {
        body.len() >= 24
            && body[5] == 2
            && i32::from_be_bytes(body[10..14].try_into().unwrap()) == 2032
    });
    let drop_id = read_varint(&mut &spawn_body[..]).expect("dropped-item spawn id") as i32;

    // Disconnect before anything can collect the drop.
    drop(client);
    thread::sleep(Duration::from_millis(400));
    let drops_path = server.directory.join("flat.drops.json");
    await_file(&drops_path);
    let ground: Value = serde_json::from_slice(&fs::read(&drops_path).unwrap()).unwrap();
    assert_eq!(
        ground["entries"].as_object().unwrap().len(),
        1,
        "the drop survives the disconnect"
    );

    // The join sync re-streams the world-owned entity with the same id.
    let (mut rejoined, _, _) = server.join("RustTester");
    let respawned = until_packet(&mut rejoined, 0x0e, |body| {
        body.len() >= 24
            && body[5] == 2
            && i32::from_be_bytes(body[10..14].try_into().unwrap()) == 2032
    });
    let respawned_id = read_varint(&mut &respawned[..]).expect("respawned ground id") as i32;
    assert_eq!(
        respawned_id, drop_id,
        "the rejoin re-sends the same ground entity id"
    );

    // Walking into range collects it: 0x0d carries the original id and the
    // committed sidecar becomes empty.
    send_position(&mut rejoined, 1.5, 64.0, 0.5);
    let collected = until_packet(&mut rejoined, 0x0d, |_| true);
    assert_eq!(
        i32::from_be_bytes(collected[0..4].try_into().unwrap()),
        drop_id,
        "the collected packet names the original entity"
    );
    let ground: Value = serde_json::from_slice(&fs::read(&drops_path).unwrap()).unwrap();
    assert_eq!(
        ground["entries"].as_object().unwrap().len(),
        0,
        "the sidecar empties after the pickup commits"
    );
    drop(rejoined);
    server.wait_idle();
}

#[test]
fn survival_container_break_uses_durable_world_and_ground_drop() {
    // The empty-container path must journal its block drop as well.
    // Brewing stand item 379 is placed as block 117 (1.7.10).
    for (block, tool, expected_drop) in [
        (54_i16, 286_i16, 54_i16), // chest, gold axe
        (61, 285, 61),             // furnace, gold pickaxe
        (154, 285, 154),           // hopper, gold pickaxe
        (23, 285, 23),             // dispenser
        (158, 285, 158),           // dropper
        (379, 285, 379),           // brewing stand item -> block 117
    ] {
        eprintln!("survival container mining scenario: block={block}, tool={tool}");
        let server = NativeServer::start_with_mode_and_items(true, &[(36, block), (37, tool)]);
        let (mut client, _, _) = server.join("RustTester");
        // Stay within reach but outside pickup range, and move before the
        // container occupies the spawn position and blocks the swept path.
        send_position(&mut client, 4.5, 64.0, 0.5);
        let placed_block = if block == 379 { 117 } else { block };
        let mut place = 0i32.to_be_bytes().to_vec();
        place.push(63);
        place.extend_from_slice(&0i32.to_be_bytes());
        place.push(1);
        place.extend_from_slice(&block.to_be_bytes());
        place.push(1);
        place.extend_from_slice(&0i16.to_be_bytes());
        place.push(0); // no NBT: single TAG_End byte
        place.extend_from_slice(&[8, 8, 8]);
        client.write_all(&frame(8, &place)).unwrap();
        until_packet(&mut client, 0x23, |p| {
            block_change_is(p, 64, placed_block as u32)
        });
        client.write_all(&frame(9, &1i16.to_be_bytes())).unwrap();
        let mut start = vec![0u8];
        start.extend_from_slice(&0i32.to_be_bytes());
        start.push(64);
        start.extend_from_slice(&0i32.to_be_bytes());
        start.push(1);
        let mut finish = start.clone();
        finish[0] = 2;
        client.write_all(&frame(7, &start)).unwrap();
        thread::sleep(Duration::from_millis(950));
        client.write_all(&frame(7, &finish)).unwrap();
        until_packet(&mut client, 0x23, |p| {
            p.len() == 11 && p[4] == 64 && p[9] == 0
        });
        let drops_file = server.directory.join("flat.drops.json");
        await_file(&drops_file);
        let saved: Value = serde_json::from_slice(&fs::read(drops_file).unwrap()).unwrap();
        let entities = saved["entries"].as_object().unwrap();
        assert_eq!(entities.len(), 1, "block {block} must drop once");
        assert_eq!(
            entities.values().next().unwrap()["stack"]["id"],
            expected_drop
        );
        drop(client);
        server.wait_idle();
    }
}

#[test]
fn survival_bed_head_mining_removes_both_halves_and_drops_one_bed() {
    let server = NativeServer::start_with_mode_and_items(true, &[(36, 355)]);
    let (mut client, _, _) = server.join("RustTester");
    // Place a two-block bed on y63 grass. Vanilla ItemBed#onItemUse maps
    // yaw=0 to horizontal facing 0 (south): the head sits at z=+1.
    let mut place = 0i32.to_be_bytes().to_vec();
    place.push(63);
    place.extend_from_slice(&0i32.to_be_bytes());
    place.push(1);
    place.extend_from_slice(&355i16.to_be_bytes());
    place.push(1);
    place.extend_from_slice(&0i16.to_be_bytes());
    place.push(0); // no NBT: single TAG_End byte
    place.extend_from_slice(&[8, 8, 8]);
    client.write_all(&frame(8, &place)).unwrap();
    until_packet(&mut client, 0x23, |p| {
        p.len() == 11 && p[4] == 64 && p[9] == 26
    });
    until_packet(&mut client, 0x23, |p| {
        p.len() == 11
            && p[4] == 64
            && i32::from_be_bytes(p[5..9].try_into().unwrap()) == 1
            && p[9] == 26
    });

    // Destroy the HEAD, not the foot. Its own drop is None, but the intact
    // foot contributes exactly one bed item to the shared ground pool.
    let mut start = vec![0u8];
    start.extend_from_slice(&0i32.to_be_bytes());
    start.push(64);
    start.extend_from_slice(&1i32.to_be_bytes());
    start.push(1);
    let mut finish = start.clone();
    finish[0] = 2;
    client.write_all(&frame(7, &start)).unwrap();
    thread::sleep(Duration::from_millis(450));
    client.write_all(&frame(7, &finish)).unwrap();
    until_packet(&mut client, 0x23, |p| {
        p.len() == 11
            && p[4] == 64
            && i32::from_be_bytes(p[5..9].try_into().unwrap()) == 1
            && p[9] == 0
    });
    until_packet(&mut client, 0x23, |p| {
        p.len() == 11
            && p[4] == 64
            && i32::from_be_bytes(p[5..9].try_into().unwrap()) == 0
            && p[9] == 0
    });
    let drop_path = server.directory.join("flat.drops.json");
    await_file(&drop_path);
    let ground: Value = serde_json::from_slice(&fs::read(drop_path).unwrap()).unwrap();
    let entries = ground["entries"].as_object().unwrap();
    assert_eq!(
        entries.len(),
        1,
        "one intact bed must create only one item entity"
    );
    assert_eq!(entries.values().next().unwrap()["stack"]["id"], 355);
}

#[test]
fn survival_upper_door_mining_removes_lower_half_and_drops_one_door() {
    let server = NativeServer::start_with_mode_and_items(true, &[(36, 324), (37, 286)]);
    let (mut client, _, _) = server.join("RustTester");
    let mut place = 0i32.to_be_bytes().to_vec();
    place.push(63);
    place.extend_from_slice(&0i32.to_be_bytes());
    place.push(1);
    place.extend_from_slice(&324i16.to_be_bytes());
    place.push(1);
    place.extend_from_slice(&0i16.to_be_bytes());
    place.push(0); // no NBT: single TAG_End byte
    place.extend_from_slice(&[8, 8, 8]);
    client.write_all(&frame(8, &place)).unwrap();
    until_packet(&mut client, 0x23, |p| {
        p.len() == 11 && p[4] == 64 && p[9] == 64
    });
    until_packet(&mut client, 0x23, |p| {
        p.len() == 11 && p[4] == 65 && p[9] == 64
    });

    // Switch from consumed door item to a gold axe: 1.7.10 wooden-door
    // hardness requires ~400 ms, not a bare-hand 4.5 second wait.
    client.write_all(&frame(9, &1i16.to_be_bytes())).unwrap();
    let mut start = vec![0u8];
    start.extend_from_slice(&0i32.to_be_bytes());
    start.push(65);
    start.extend_from_slice(&0i32.to_be_bytes());
    start.push(1);
    let mut finish = start.clone();
    finish[0] = 2;
    client.write_all(&frame(7, &start)).unwrap();
    thread::sleep(Duration::from_millis(650));
    client.write_all(&frame(7, &finish)).unwrap();
    until_packet(&mut client, 0x23, |p| {
        p.len() == 11 && p[4] == 65 && p[9] == 0
    });
    until_packet(&mut client, 0x23, |p| {
        p.len() == 11 && p[4] == 64 && p[9] == 0
    });
    let drop_path = server.directory.join("flat.drops.json");
    await_file(&drop_path);
    let ground: Value = serde_json::from_slice(&fs::read(drop_path).unwrap()).unwrap();
    let entries = ground["entries"].as_object().unwrap();
    assert_eq!(
        entries.len(),
        1,
        "one wooden door must create one item entity"
    );
    assert_eq!(entries.values().next().unwrap()["stack"]["id"], 324);
}

#[test]
fn survival_shovel_mining_wears_out_last_use_and_persists_dirt_drop() {
    let server = NativeServer::start_with_mode(true);
    let player_inventory = server
        .directory
        .join("players/rusttester.survival.inventory.json");
    fs::create_dir_all(player_inventory.parent().unwrap()).unwrap();
    let mut slots = vec![Value::Null; 45];
    slots[36] = json!({"id":273,"count":1,"damage":130}); // stone shovel, last use
    fs::write(
        &player_inventory,
        serde_json::to_vec(&json!({
            "version":1,
            "selected":0,
            "slots":slots,
            "cursor":null,
            "workbench":vec![Value::Null;9]
        }))
        .unwrap(),
    )
    .unwrap();
    let (mut client, _, _) = server.join("RustTester");
    send_position(&mut client, 4.5, 64.0, 0.5);
    let mut start = vec![0]; // begin digging
    start.extend_from_slice(&0i32.to_be_bytes());
    start.push(63);
    start.extend_from_slice(&0i32.to_be_bytes());
    start.push(1);
    let mut finish = start.clone();
    finish[0] = 2;
    // Abnormally fast client must not mine even with a tool.
    client.write_all(&frame(7, &start)).unwrap();
    client.write_all(&frame(7, &finish)).unwrap();
    until_packet(&mut client, 0x23, |p| {
        p.len() >= 11 && p[4] == 63 && p[9] == 2
    });
    // The stone shovel saves time vs bare-hand 750ms, and breaks on its last use.
    client.write_all(&frame(7, &start)).unwrap();
    thread::sleep(Duration::from_millis(350));
    client.write_all(&frame(7, &finish)).unwrap();
    until_packet(&mut client, 0x2f, |p| p == [0, 0, 36, 255, 255]);
    let metadata = until_packet(&mut client, 0x1c, |p| {
        p.len() >= 12 && p[4] == 0xaa && p[5..7] == [0, 3]
    });
    assert_eq!(&metadata[4..], &[0xaa, 0, 3, 1, 0, 0, 0, 127]);
    until_packet(&mut client, 0x23, |p| {
        p.len() >= 11 && p[4] == 63 && p[9] == 0
    });
    drop(client);
    server.wait_idle();
    let data: Value = serde_json::from_slice(&fs::read(player_inventory).unwrap()).unwrap();
    assert!(
        data["slots"][36].is_null(),
        "the shovel must break at durability 131"
    );
    let drops: Value =
        serde_json::from_slice(&fs::read(server.directory.join("flat.drops.json")).unwrap())
            .unwrap();
    assert_eq!(drops["entries"].as_object().unwrap().len(), 1);
}

/// Observe the slot update and both packets announcing one thrown dirt entity.
/// Keep candidates until all three arrive: slot, spawn and metadata are
/// distinct messages, and waiting for one must not discard another.
fn observe_thrown_dirt(
    client: &mut TcpStream,
    expected_slot: &[u8],
    expected_count: u8,
    previous_id: Option<i32>,
) -> i32 {
    let deadline = Instant::now() + Duration::from_secs(25);
    let mut slot_seen = false;
    let mut spawn_ids = Vec::new();
    let mut metadata_ids = Vec::new();
    for _ in 0..MAX_PACKETS {
        assert!(Instant::now() < deadline, "timed out observing thrown dirt");
        let (id, body) = pump(client);
        if id == 0x2f && body == expected_slot {
            slot_seen = true;
        } else if id == 0x0e {
            let mut object = body.as_slice();
            if let Ok(entity) = read_varint(&mut object) {
                if let Ok(entity) = i32::try_from(entity) {
                    if object.len() == 19
                        && object[0] == 2
                        && object[1..13]
                            == [
                                0, 0, 0, 16, // X = 0.5
                                0, 0, 8, 16, // Y = 64.5
                                0, 0, 0, 16, // Z = 0.5
                            ]
                        && entity > 1_000_000_000
                        && Some(entity) != previous_id
                    {
                        spawn_ids.push(entity);
                    }
                }
            }
        } else if id == 0x1c
            && body.len() == 12
            && body[4..] == [0xaa, 0, 3, expected_count, 0, 0, 0, 127]
        {
            metadata_ids.push(i32::from_be_bytes(body[..4].try_into().unwrap()));
        }
        if slot_seen {
            if let Some(entity) = spawn_ids
                .iter()
                .find(|entity| metadata_ids.contains(entity))
            {
                return *entity;
            }
        }
    }
    panic!("missing slot update, object spawn, or matching dirt metadata");
}

#[test]
fn native_protocol5_survival_q_and_ctrl_q_drop_authoritative_stacks() {
    // Independent full-server cases avoid assuming that a previous throw has
    // not already been picked up. The same-session 1-then-11 sequence has a
    // separate controlled session test; this test exercises the normal server.
    for (action, drop_count, expected_slot) in [
        (4u8, 1u8, &[0, 0, 36, 0, 3, 11, 0, 0, 0][..]),
        (3u8, 12u8, &[0, 0, 36, 255, 255][..]),
    ] {
        check_normal_server_throw(action, drop_count, expected_slot);
    }
}

fn check_normal_server_throw(action: u8, drop_count: u8, expected_slot: &[u8]) {
    let mut server =
        NativeServer::start_with_stacks(true, &[("RustTester", vec![(36, 3, 12)])], false);
    let path = server
        .directory
        .join("players/rusttester.survival.inventory.json");
    let (mut client, _, spawn) = server.join("RustTester");
    assert_eq!(spawn, [0.5, 64.0, 0.5]);
    let mut packet = vec![action];
    packet.extend_from_slice(&0i32.to_be_bytes());
    packet.push(0);
    packet.extend_from_slice(&0i32.to_be_bytes());
    packet.push(255);
    client.write_all(&frame(7, &packet)).unwrap();
    let entity_id = observe_thrown_dirt(&mut client, expected_slot, drop_count, None);

    // The ground worker may merge or pick up items until the server exits.
    // Read neither save until /stop has completed and all workers have joined.
    server
        .process
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"/stop\n")
        .unwrap();
    let reason = until_packet(&mut client, 0x40, |_| true);
    assert!(has_utf16(&reason, "Server shutting down"));
    let deadline = Instant::now() + Duration::from_secs(25);
    let exit = loop {
        if let Some(exit) = server.process.try_wait().unwrap() {
            break exit;
        }
        assert!(Instant::now() < deadline, "server did not stop");
        thread::sleep(Duration::from_millis(50));
    };
    assert!(exit.success(), "server failed graceful stop: {exit}");
    let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let slots = saved["slots"].as_array().unwrap();
    assert_eq!(slots.len(), 45);
    assert!(slots
        .iter()
        .enumerate()
        .all(|(i, slot)| i == 36 || slot.is_null()));
    let inventory_count = if slots[36].is_null() {
        0
    } else {
        assert_eq!(slots[36]["id"], 3);
        assert_eq!(slots[36]["damage"], 0);
        assert!(slots[36]["nbt"].is_null());
        slots[36]["count"].as_u64().unwrap()
    };
    let drops: Value =
        serde_json::from_slice(&fs::read(server.directory.join("flat.drops.json")).unwrap())
            .unwrap();
    assert_eq!(drops["next_id"].as_i64(), Some(i64::from(entity_id)));
    let entries = drops["entries"].as_object().unwrap();
    assert!(entries.len() <= 1);
    let mut ground_count = 0;
    for (key, entry) in entries {
        let id = key.parse::<i32>().unwrap();
        assert_eq!(id, entity_id);
        assert_eq!(entry["id"].as_i64(), Some(i64::from(id)));
        assert_eq!(entry["position"], json!([16, 2064, 16]));
        assert_eq!(entry["stack"]["id"], 3);
        assert_eq!(entry["stack"]["damage"], 0);
        assert!(entry["stack"]["nbt"].is_null());
        ground_count = entry["stack"]["count"].as_u64().unwrap();
    }
    assert!(
        (inventory_count == u64::from(12 - drop_count) && ground_count == u64::from(drop_count))
            || (inventory_count == 12 && ground_count == 0),
        "unexpected inventory/ground transition: {inventory_count}/{ground_count}"
    );
}

#[test]
fn vanilla_client_position_correction_accounts_for_eye_offset() {
    let server = NativeServer::start_with_mode(true);
    let mut client = server.connect("RustTester");
    let (login_id, _) = receive(&mut client);
    assert_eq!(login_id, 2);
    let initial = until_packet(&mut client, 0x08, |packet| packet.len() == 33);
    let wire_y = f64::from_be_bytes(initial[8..16].try_into().unwrap());
    let offset = f64::from(1.62_f32);
    assert_eq!(wire_y, 64.0 + offset, "clientbound Y is the client posY");

    // The vanilla client subtracts its float yOffset to obtain bounding-box
    // feet Y, then sends that feet Y back in C04/C06.
    let client_feet_y = wire_y - offset;
    assert_eq!(client_feet_y, 64.0);
    send_position(&mut client, 0.7, 64.0, 0.5);
    send_position(&mut client, 0.7, 60.0, 0.5);
    let correction = until_packet(&mut client, 0x08, |packet| {
        f64::from_be_bytes(packet[0..8].try_into().unwrap()) == 0.7
    });
    let corrected_y = f64::from_be_bytes(correction[8..16].try_into().unwrap());
    assert_eq!(corrected_y, 64.0 + offset);
}

#[test]
fn movement_and_collision_corrections_preserve_the_players_view() {
    let server = NativeServer::start_with_mode(true);
    let (mut client, _, _) = server.join("RustTester");
    send_position(&mut client, 0.7, 64.0, 0.5);

    let mut look = Vec::new();
    look.extend_from_slice(&135.0_f32.to_be_bytes());
    look.extend_from_slice(&(-22.5_f32).to_be_bytes());
    look.push(1);
    client.write_all(&frame(5, &look)).unwrap();
    send_position(&mut client, 0.7, 60.0, 0.5);

    let correction = until_packet(&mut client, 0x08, |packet| {
        read_position(packet) == [0.7, 64.0, 0.5]
    });
    assert_eq!(
        f32::from_be_bytes(correction[24..28].try_into().unwrap()),
        135.0
    );
    assert_eq!(
        f32::from_be_bytes(correction[28..32].try_into().unwrap()),
        -22.5
    );

    // A queued position from the old view cannot bypass the correction ACK,
    // even when less than 1/4 block from the authoritative location.
    send_position(&mut client, 0.9, 64.0, 0.5);
    // Vanilla 1.7.10 sends a C04/C06 at the corrected feet location.
    send_position(&mut client, 0.7, 64.0, 0.5);
    // Movement is accepted again only after that ACK.
    send_position(&mut client, 0.9, 64.0, 0.5);
    send_position(&mut client, 0.9, 60.0, 0.5);
    let correction = until_packet(&mut client, 0x08, |packet| {
        read_position(packet) == [0.9, 64.0, 0.5]
    });
    assert_eq!(
        f32::from_be_bytes(correction[24..28].try_into().unwrap()),
        135.0
    );
    assert_eq!(
        f32::from_be_bytes(correction[28..32].try_into().unwrap()),
        -22.5
    );

    // C06 carries position and look in the same packet; rejected movement
    // must keep the newly reported view as well.
    send_position(&mut client, 0.9, 64.0, 0.5);
    send_position_and_look(&mut client, 0.9, 60.0, 0.5);
    let correction = until_packet(&mut client, 0x08, |packet| {
        read_position(packet) == [0.9, 64.0, 0.5]
    });
    assert_eq!(
        f32::from_be_bytes(correction[24..28].try_into().unwrap()),
        90.0
    );
    assert_eq!(
        f32::from_be_bytes(correction[28..32].try_into().unwrap()),
        0.0
    );
}

#[test]
fn pending_position_correction_restores_mined_block_on_client() {
    let server = NativeServer::start_with_mode(true);
    let (mut client, _, _) = server.join("RustTester");
    send_position(&mut client, 0.7, 64.0, 0.5);
    send_position(&mut client, 0.7, 60.0, 0.5);
    until_packet(&mut client, 0x08, |packet| {
        read_position(packet) == [0.7, 64.0, 0.5]
    });
    // While S08 is pending, even an instant dig attempt must be denied.
    // Explicit S23 state prevents the client keeping a ghost hole.
    let mut dig = vec![0u8];
    dig.extend_from_slice(&0i32.to_be_bytes());
    dig.push(63);
    dig.extend_from_slice(&0i32.to_be_bytes());
    dig.push(1);
    client.write_all(&frame(7, &dig)).unwrap();
    until_packet(&mut client, 0x23, |p| {
        p.len() >= 11 && p[4] == 63 && p[9] == 2
    });
}

#[test]
fn collision_correction_rejects_queued_nearby_client_movement_until_ack() {
    let server = NativeServer::start_with_mode(true);
    let (mut client, _, _) = server.join("RustTester");
    send_position(&mut client, 0.7, 64.0, 0.5);
    send_position(&mut client, 0.7, 60.0, 0.5);
    until_packet(&mut client, 0x08, |packet| {
        read_position(packet) == [0.7, 64.0, 0.5]
    });

    // The 0.2-block stale position previously satisfied the excessively
    // lenient 0.25-block gate. Only the exact corrected point may ACK.
    send_position(&mut client, 0.9, 64.0, 0.5);
    send_position(&mut client, 0.7, 64.0, 0.5);
    drop(client);
    server.wait_idle();
    let (rejoined, _, saved) = server.join("RustTester");
    assert_eq!(saved, [0.7, 64.0, 0.5]);
    drop(rejoined);
    server.wait_idle();
}

#[test]
fn native_survival_collision_damage_death_respawn_and_health_persistence() {
    let server = NativeServer::start_with_mode(true);
    let (mut client, _, spawn) = server.join("RustTester");
    assert_eq!(spawn, [0.5, 64.0, 0.5]);

    // Position inside bedrock at y=60 must be rejected by the server.
    send_position(&mut client, 0.5, 60.0, 0.5);
    until_packet(&mut client, 0x08, |packet| read_position(packet) == spawn);
    send_position(&mut client, spawn[0], spawn[1], spawn[2]); // S08 ACK

    // Falling eight blocks to the y=64 grass surface costs five health.
    send_position(&mut client, 0.5, 72.0, 0.5);
    send_position(&mut client, 0.5, 64.0, 0.5);
    let damage = until_packet(&mut client, 0x06, |packet| {
        packet.len() == 10 && f32::from_be_bytes(packet[0..4].try_into().unwrap()) == 15.0
    });
    assert_eq!(&damage[4..6], &20i16.to_be_bytes());

    // The same surface is still supported; repeated packets cannot damage twice.
    send_position(&mut client, 0.5, 64.0, 0.5);
    drop(client);
    server.wait_idle();
    let (mut rejoined, _, position) = server.join("RustTester");
    assert_eq!(position, [0.5, 64.0, 0.5]);

    // Further fall damage is lethal and causes a 0-health update.
    send_position(&mut rejoined, 0.5, 90.0, 0.5);
    send_position(&mut rejoined, 0.5, 64.0, 0.5);
    until_packet(&mut rejoined, 0x06, |packet| {
        packet.len() == 10 && packet[0..4] == 0f32.to_be_bytes()
    });
    // Protocol 5 C16: Perform Respawn, one-byte command.
    rejoined.write_all(&frame(22, &[0])).unwrap();
    until_packet(&mut rejoined, 0x07, |packet| {
        packet.len() >= 6 && packet[0..4] == 0i32.to_be_bytes()
    });
    until_packet(&mut rejoined, 0x06, |packet| {
        packet.len() == 10 && packet[0..4] == 20f32.to_be_bytes()
    });
    until_packet(&mut rejoined, 0x08, |packet| read_position(packet) == spawn);
    drop(rejoined);
    server.wait_idle();
    let (final_session, _, position) = server.join("RustTester");
    // The default world spawn is now already supported at feet Y=64.
    // Reconnection must not place the player below the floor or high in the air.
    assert_eq!([position[0], position[2]], [0.5, 0.5]);
    assert!(
        (64.0..=65.0).contains(&position[1]),
        "respawn Y={}",
        position[1]
    );
    drop(final_session);
}

#[test]
fn native_protocol5_gravity_sand_falls_after_support_is_mined() {
    let server = NativeServer::start();
    let (mut client, _, _) = server.join("RustTester");
    // Creative C10 grants one sand stack to selected hotbar slot 36.
    let mut creative = 36i16.to_be_bytes().to_vec();
    creative.extend_from_slice(&[0, 12, 64, 0, 0, 0]);
    client.write_all(&frame(0x10, &creative)).unwrap();
    until_packet(&mut client, 0x2f, |b| b == [0, 0, 36, 0, 12, 64, 0, 0, 0]);

    // Place sand above grass (y64) two cells off the spawn column (#1351
    // vanilla self-overlap reject). Supported sand should remain stationary.
    let mut place = Vec::new();
    place.extend_from_slice(&2i32.to_be_bytes());
    place.push(63);
    place.extend_from_slice(&0i32.to_be_bytes());
    place.push(1);
    place.extend_from_slice(&12i16.to_be_bytes());
    place.push(64);
    place.extend_from_slice(&0i16.to_be_bytes());
    place.push(0); // no NBT: single TAG_End byte
    place.extend_from_slice(&[8, 8, 8]);
    client.write_all(&frame(8, &place)).unwrap();
    until_packet(&mut client, 0x23, |b| {
        b.len() == 11 && b[4] == 64 && b[9] == 12
    });

    // Removing the grass wakes sand one block above it. The world tick,
    // not the client, moves it downward and sends both block updates.
    let mut dig = vec![0u8];
    dig.extend_from_slice(&2i32.to_be_bytes());
    dig.push(63);
    dig.extend_from_slice(&0i32.to_be_bytes());
    dig.push(1);
    client.write_all(&frame(7, &dig)).unwrap();
    until_packet(&mut client, 0x23, |b| {
        b.len() == 11 && b[4] == 64 && b[9] == 0
    });
    until_packet(&mut client, 0x23, |b| {
        b.len() == 11 && b[4] == 63 && b[9] == 12
    });
    let snapshot = fs::read(server.directory.join("flat.irw")).unwrap();
    assert_eq!(&snapshot[..4], b"IRW1");
    assert_eq!(snapshot.len() - 8, 11); // the fallen sand replaces the dug grass
    drop(client);
    server.wait_idle();
}

#[test]
fn native_protocol5_airborne_player_gets_20tps_gravity_after_client_silence() {
    let server = NativeServer::start_with_mode(true);
    let (mut client, _, _) = server.join("RustTester");

    // Report a valid airborne position then stop transmitting movement.
    // Server owns the fall from the sixth silent tick onwards.
    send_position(&mut client, 0.5, 70.0, 0.5);
    let dropped = until_packet(&mut client, 0x08, |packet| {
        let position = read_position(packet);
        position[0] == 0.5 && position[1] < 70.0 && position[1] >= 64.0
    });
    assert!(read_position(&dropped)[1] < 70.0);
    let hurt = until_packet(&mut client, 0x06, |packet| {
        packet.len() == 10 && packet[0..4] == 17f32.to_be_bytes()
    });
    assert_eq!(hurt.len(), 10);
    drop(client);
    server.wait_idle();

    let (rejoined, _, position) = server.join("RustTester");
    assert_eq!(position, [0.5, 64.0, 0.5]);
    drop(rejoined);
    server.wait_idle();
}

#[test]
fn native_survival_food_hunger_health_and_death_drops_roundtrip() {
    let server = NativeServer::start_with_mode(true);
    // Seed a native 1.7.10-compatible NBT player with partial hunger.
    // The server must load these values without trusting client-held food.
    #[derive(serde::Serialize)]
    struct SeedPlayer {
        #[serde(rename = "Pos")]
        pos: Vec<f64>,
        #[serde(rename = "Health")]
        health: f32,
        #[serde(rename = "foodLevel")]
        food: i32,
        #[serde(rename = "foodSaturationLevel")]
        saturation: f32,
    }
    let player_file = server.directory.join("players/rusttester.dat");
    fs::create_dir_all(player_file.parent().unwrap()).unwrap();
    let encoded = fastnbt::to_bytes(&SeedPlayer {
        pos: vec![0.5, 64.0, 0.5],
        health: 10.0,
        food: 10,
        saturation: 0.0,
    })
    .unwrap();
    let mut compressed = flate2::write::GzEncoder::new(
        fs::File::create(&player_file).unwrap(),
        flate2::Compression::default(),
    );
    compressed.write_all(&encoded).unwrap();
    compressed.finish().unwrap();

    let inventory_file = server
        .directory
        .join("players/rusttester.survival.inventory.json");
    let mut slots = vec![Value::Null; 45];
    slots[36] = json!({"id":260,"count":2,"damage":0});
    slots[37] = json!({"id":1,"count":9,"damage":0});
    fs::write(
        &inventory_file,
        serde_json::to_vec(&json!({
            "version":1, "selected":0, "slots":slots, "cursor":null,
            "workbench":vec![Value::Null;9]
        }))
        .unwrap(),
    )
    .unwrap();

    let (mut client, _, start) = server.join("RustTester");
    assert_eq!(start, [0.5, 64.0, 0.5]);
    // Invalid forged item use is ignored without any inventory credit.
    let mut use_item = (-1i32).to_be_bytes().to_vec();
    use_item.push(255);
    use_item.extend_from_slice(&(-1i32).to_be_bytes());
    use_item.push(255);
    use_item.extend_from_slice(&1i16.to_be_bytes());
    use_item.push(2);
    use_item.extend_from_slice(&0i16.to_be_bytes());
    use_item.push(0); // no NBT: single TAG_End byte
    use_item.extend_from_slice(&[8, 8, 8]);
    client.write_all(&frame(8, &use_item)).unwrap();

    // Authentic apple (260) with 2 items starts 32 tick food use.
    use_item[10] = 1; // first byte of 260i16 = 1, second is 4
    use_item[11] = 4;
    client.write_all(&frame(8, &use_item)).unwrap();
    until_packet(&mut client, 0x2f, |packet| {
        packet.len() == 9
            && packet[..3] == [0, 0, 36]
            && packet[3..5] == 260i16.to_be_bytes()
            && packet[5] == 1
    });
    until_packet(&mut client, 0x06, |packet| {
        packet.len() == 10
            && packet[..4] == 10f32.to_be_bytes()
            && packet[4..6] == 14i16.to_be_bytes()
    });

    // Death must drop the remaining apple and stone and clear source inventory.
    send_position(&mut client, 0.5, 90.0, 0.5);
    send_position(&mut client, 0.5, 64.0, 0.5);
    until_packet(&mut client, 0x06, |packet| {
        packet.len() == 10 && packet[..4] == 0f32.to_be_bytes()
    });
    let drops_file = server.directory.join("flat.drops.json");
    await_file(&drops_file);
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        let value: Value = serde_json::from_slice(&fs::read(&drops_file).unwrap()).unwrap();
        if value["entries"].as_object().unwrap().len() == 2 {
            let counts: Vec<u64> = value["entries"]
                .as_object()
                .unwrap()
                .values()
                .map(|v| v["stack"]["count"].as_u64().unwrap())
                .collect();
            assert!(counts.contains(&1));
            assert!(counts.contains(&9));
            break;
        }
        assert!(Instant::now() < deadline, "death drops never persisted");
        thread::sleep(Duration::from_millis(50));
    }
    let inv: Value = serde_json::from_slice(&fs::read(&inventory_file).unwrap()).unwrap();
    assert!(inv["slots"][36].is_null());
    assert!(inv["slots"][37].is_null());

    client.write_all(&frame(22, &[0])).unwrap();
    until_packet(&mut client, 0x07, |_| true);
    until_packet(&mut client, 0x06, |packet| {
        packet.len() == 10
            && packet[..4] == 20f32.to_be_bytes()
            && packet[4..6] == 20i16.to_be_bytes()
    });
    drop(client);
    server.wait_idle();
    let (rejoined, _, _) = server.join("RustTester");
    drop(rejoined);
    server.wait_idle();
}

#[test]
fn native_protocol5_light_refresh_restreams_a_chunk_after_torch_placement() {
    let server = NativeServer::start();
    let (mut client, _, _) = server.join("RustTester");

    // A server-owned Creative hotbar slot holds a torch.
    let mut creative = 36i16.to_be_bytes().to_vec();
    creative.extend_from_slice(&50i16.to_be_bytes());
    creative.push(1);
    creative.extend_from_slice(&0i16.to_be_bytes());
    creative.push(0); // no NBT: single TAG_End byte
    client.write_all(&frame(0x10, &creative)).unwrap();
    until_packet(&mut client, 0x2f, |body| {
        body.len() == 9 && body[3..5] == 50i16.to_be_bytes()
    });

    let mut place = 0i32.to_be_bytes().to_vec();
    place.push(63); // place above the flat world's grass
    place.extend_from_slice(&0i32.to_be_bytes());
    place.push(1);
    place.extend_from_slice(&50i16.to_be_bytes());
    place.push(1);
    place.extend_from_slice(&0i16.to_be_bytes());
    place.push(0); // no NBT: single TAG_End byte
    place.extend_from_slice(&[8, 8, 8]);
    client.write_all(&frame(8, &place)).unwrap();
    until_packet(&mut client, 0x23, |body| {
        body.len() == 11
            && body[0..4] == 0i32.to_be_bytes()
            && body[4] == 64
            && body[5..9] == 0i32.to_be_bytes()
            && body[9] == 50
    });

    // Relighting requires an actual Protocol 5 map-chunk payload rather than
    // a block-change packet alone. Decode the 1.7.10 Block Light nibble.
    until_packet(&mut client, 0x21, |body| {
        if body.len() < 17 || body[0..4] != 0i32.to_be_bytes() || body[4..8] != 0i32.to_be_bytes() {
            return false;
        }
        let mask = u16::from_be_bytes(body[9..11].try_into().unwrap());
        if mask & (1 << 4) == 0 {
            return false;
        }
        let compressed_len = i32::from_be_bytes(body[13..17].try_into().unwrap());
        if compressed_len <= 0 || body.len() != 17 + compressed_len as usize {
            return false;
        }
        let mut chunk = Vec::new();
        ZlibDecoder::new(&body[17..])
            .read_to_end(&mut chunk)
            .unwrap();
        let sections = mask.count_ones() as usize;
        let section_index = (mask & 0xF).count_ones() as usize;
        let light_offset = 4096 * sections + 2048 * sections + 2048 * section_index;
        chunk[light_offset] & 0xF == 14
    });
    drop(client);
    server.wait_idle();
}

#[test]
fn native_protocol5_water_spreads_and_lever_powers_redstone_wire() {
    let server = NativeServer::start();
    let (mut client, _, _) = server.join("RustTester");
    let mut place = |id: i16, x: i32| {
        let mut creative = 36i16.to_be_bytes().to_vec();
        creative.extend_from_slice(&id.to_be_bytes());
        creative.push(1);
        creative.extend_from_slice(&0i16.to_be_bytes());
        creative.push(0); // no NBT: single TAG_End byte
        client.write_all(&frame(0x10, &creative)).unwrap();
        until_packet(&mut client, 0x2f, |body| {
            body.len() == 9 && body[3..5] == id.to_be_bytes()
        });
        let mut packet = x.to_be_bytes().to_vec();
        packet.push(63);
        packet.extend_from_slice(&0i32.to_be_bytes());
        packet.push(1);
        packet.extend_from_slice(&id.to_be_bytes());
        packet.push(1);
        packet.extend_from_slice(&0i16.to_be_bytes());
        packet.push(0); // no NBT: single TAG_End byte
        packet.extend_from_slice(&[8, 8, 8]);
        client.write_all(&frame(8, &packet)).unwrap();
        until_packet(&mut client, 0x23, |body| {
            body.len() == 11
                && body[0..4] == x.to_be_bytes()
                && body[4] == 64
                && body[9] == if id == 331 { 55 } else { id as u8 }
        });
    };
    place(69, -4); // lever
    place(331, -3); // redstone dust item -> wire block55
    place(8, 5); // source water supported by grass
    until_packet(&mut client, 0x23, |body| {
        body.len() == 11
            && body[0..4] == 6i32.to_be_bytes()
            && body[4] == 64
            && body[9] == 8
            && body[10] >= 1
    });
    // Right click the lever to turn on the 15-strength redstone source.
    let mut click = (-4i32).to_be_bytes().to_vec();
    click.push(64);
    click.extend_from_slice(&0i32.to_be_bytes());
    click.push(1);
    click.extend_from_slice(&(-1i16).to_be_bytes()); // empty held snapshot
    click.extend_from_slice(&[8, 8, 8]);
    client.write_all(&frame(8, &click)).unwrap();
    until_packet(&mut client, 0x23, |body| {
        body.len() == 11
            && body[0..4] == (-4i32).to_be_bytes()
            && body[4] == 64
            && body[9] == 69
            && body[10] & 8 != 0
    });
    until_packet(&mut client, 0x23, |body| {
        body.len() == 11
            && body[0..4] == (-3i32).to_be_bytes()
            && body[4] == 64
            && body[9] == 55
            && body[10] == 15
    });
    drop(client);
    server.wait_idle();
}

/// E50: real TCP admission and reconnection regression, not a Java GUI test
/// and not a substitute for a sustained, measured 8-player soak run.
#[test]
fn native_protocol5_eight_player_admission_full_and_reconnect() {
    let server = NativeServer::start();
    let mut players = Vec::new();
    for index in 0..8 {
        let name = format!("Load{index}");
        let (socket, entity_id, position) = server.join(&name);
        assert_eq!(position, [0.5, 64.0, 0.5]);
        assert!(entity_id > 0);
        players.push((socket, entity_id));
    }
    assert_eq!(server.status()["players"]["online"], 8);
    assert_eq!(server.status()["players"]["max"], 8);

    // A ninth *whitelisted* login must be rejected by the player-capacity
    // gate, not by the whitelist. The first packet remains a Login Disconnect.
    let mut ninth = server.connect("Load8");
    let (packet_id, response) = receive(&mut ninth);
    assert_eq!(packet_id, 0, "ninth player must not enter Play state");
    assert!(
        has_utf16(&response, "Server is full"),
        "ninth player was rejected for the wrong reason: {response:?}"
    );
    drop(ninth);
    assert_eq!(server.status()["players"]["online"], 8);

    // The disconnect frees capacity without restarting and entity IDs must
    // never be reused while the other seven sessions are still connected.
    let (last, old_id) = players.pop().unwrap();
    drop(last);
    let deadline = Instant::now() + Duration::from_secs(8);
    while server.status()["players"]["online"] != 7 {
        assert!(
            Instant::now() < deadline,
            "disconnected player stayed in hub"
        );
        thread::sleep(Duration::from_millis(40));
    }
    let (rejoined, new_id, position) = server.join("Load7");
    assert_eq!(position, [0.5, 64.0, 0.5]);
    assert!(new_id > old_id, "entity ID reused after reconnection");
    players.push((rejoined, new_id));
    assert_eq!(server.status()["players"]["online"], 8);

    // Drop every remaining connection: the status view must converge to zero.
    drop(players);
    server.wait_idle();
}

#[test]
fn vanilla_1710_fixed_width_entity_packets_do_not_drop_the_session() {
    let server = NativeServer::start();
    let (mut client, player_entity_id, _) = server.join("RustTester");

    // Protocol 5 / Java 1.7.10 C0B: Int entity ID, Byte action, Int jump boost.
    let mut sprint = player_entity_id.to_be_bytes().to_vec();
    sprint.push(3); // start sprinting
    sprint.extend_from_slice(&0i32.to_be_bytes());
    client.write_all(&frame(0x0b, &sprint)).unwrap();

    // C02: 4-byte entity ID + 1-byte action.
    let mut attack = i32::MAX.to_be_bytes().to_vec();
    attack.push(1);
    client.write_all(&frame(0x02, &attack)).unwrap();

    // C02 action 2 has an interaction point (three extra floats).
    let mut interact_at = i32::MAX.to_be_bytes().to_vec();
    interact_at.push(2);
    interact_at.extend_from_slice(&0.5f32.to_be_bytes());
    interact_at.extend_from_slice(&0.5f32.to_be_bytes());
    interact_at.extend_from_slice(&0.5f32.to_be_bytes());
    client.write_all(&frame(0x02, &interact_at)).unwrap();

    // The old VarInt parser disconnected with "unexpected packet bytes".
    thread::sleep(Duration::from_millis(350));
    assert_eq!(
        server.status()["players"]["online"].as_u64(),
        Some(1),
        "valid Minecraft 1.7.10 entity packets must not disconnect the player"
    );
    drop(client);
    server.wait_idle();
}

#[test]
fn minecart_dismount_is_safe_in_both_modes_and_restart_preserves_position_inventory() {
    let mut server = NativeServer::start();
    let (mut client, player_id, _) = server.join("RustTester");

    let creative_slot = |id: i16| {
        let mut payload = 36i16.to_be_bytes().to_vec();
        payload.extend_from_slice(&id.to_be_bytes());
        payload.push(1);
        payload.extend_from_slice(&0i16.to_be_bytes());
        payload.push(0); // no NBT: single TAG_End byte
        frame(0x10, &payload)
    };
    let place = |x: i32, y: u8, id: i16| {
        let mut payload = x.to_be_bytes().to_vec();
        payload.push(y);
        payload.extend_from_slice(&0i32.to_be_bytes());
        payload.push(1); // top face
        payload.extend_from_slice(&id.to_be_bytes());
        payload.push(1);
        payload.extend_from_slice(&0i16.to_be_bytes());
        payload.push(0); // no NBT: single TAG_End byte
        payload.extend_from_slice(&[8, 8, 8]);
        frame(0x08, &payload)
    };
    let is_cart_spawn = |body: &[u8]| {
        let mut remaining = body;
        read_varint(&mut remaining).is_ok() && remaining.first() == Some(&10)
    };

    // Both the rail and the cart must be present in the server-owned hotbar.
    client.write_all(&creative_slot(66)).unwrap();
    until_packet(&mut client, 0x2f, |body| {
        body.len() == 9 && body[3..5] == 66i16.to_be_bytes()
    });
    client.write_all(&place(2, 63, 66)).unwrap();
    until_packet(&mut client, 0x23, |body| {
        body.len() == 11
            && body[0..4] == 2i32.to_be_bytes()
            && body[4] == 64
            && body[5..9] == 0i32.to_be_bytes()
            && body[9] == 66
    });
    client.write_all(&creative_slot(328)).unwrap();
    until_packet(&mut client, 0x2f, |body| {
        body.len() == 9 && body[3..5] == 328i16.to_be_bytes()
    });

    // A forged client slot snapshot must not authorize a cart placement.
    client.write_all(&place(2, 64, 329)).unwrap();
    client.write_all(&frame(1, &mc_string("/list"))).unwrap();
    let mut barrier_seen = false;
    for _ in 0..MAX_PACKETS {
        let (id, body) = receive(&mut client);
        if id == 0 && body.len() == 4 {
            client.write_all(&frame(0, &body)).unwrap();
        }
        assert!(
            id != 0x0e || !is_cart_spawn(&body),
            "forged held-item snapshot spawned a minecart"
        );
        if id == 2 && has_utf16(&body, "Online (1)") {
            barrier_seen = true;
            break;
        }
    }
    assert!(barrier_seen, "server did not process the forged placement");
    let cart_path = server.directory.join("flat.minecarts.json");
    if cart_path.is_file() {
        let saved: Value = serde_json::from_slice(&fs::read(&cart_path).unwrap()).unwrap();
        assert_eq!(saved["carts"].as_array().unwrap().len(), 0);
    }

    client.write_all(&place(2, 64, 328)).unwrap();
    let spawned = until_packet(&mut client, 0x0e, is_cart_spawn);
    let mut spawn_body = spawned.as_slice();
    let cart_id = i32::try_from(read_varint(&mut spawn_body).unwrap()).unwrap();
    assert_eq!(spawn_body[0], 10); // Spawn Object: rideable minecart
    let mut interact = cart_id.to_be_bytes().to_vec();
    interact.push(0); // C02 Interact
    client.write_all(&frame(0x02, &interact)).unwrap();
    until_packet(&mut client, 0x1b, |body| {
        body.len() == 9
            && body[0..4] == player_id.to_be_bytes()
            && body[4..8] == cart_id.to_be_bytes()
            && body[8] == 0
    });

    // Creative dismount must move the feet onto the supported ground beside
    // the cart and send a server-authoritative position correction.
    let mut steer_vehicle = vec![0; 10];
    steer_vehicle[9] = 1; // dismount
    client.write_all(&frame(0x0c, &steer_vehicle)).unwrap();
    let detached = until_packet(&mut client, 0x1b, |body| {
        body.len() == 9
            && body[0..4] == player_id.to_be_bytes()
            && body[4..8] == (-1i32).to_be_bytes()
            && body[8] == 0
    });
    assert_eq!(detached[4..8], (-1i32).to_be_bytes());
    let corrected = until_packet(&mut client, 0x08, |body| body.len() == 33);
    let creative_position = read_position(&corrected);
    assert_eq!(creative_position[1], 64.0);
    assert!((creative_position[0] - 2.5).hypot(creative_position[2] - 0.5) >= 0.85);
    // A real 1.7.10 client acknowledges S08 with C04 before interacting.
    // Do not remount from the obsolete pre-dismount client position.
    send_position(
        &mut client,
        creative_position[0],
        creative_position[1],
        creative_position[2],
    );

    // Remount, switch modes through the live server command, then exercise the
    // identical authoritative dismount path in Survival.
    client.write_all(&frame(0x02, &interact)).unwrap();
    until_packet(&mut client, 0x1b, |body| {
        body.len() == 9
            && body[0..4] == player_id.to_be_bytes()
            && body[4..8] == cart_id.to_be_bytes()
            && body[8] == 0
    });
    server
        .process
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"/gamemode survival RustTester\n")
        .unwrap();
    assert_eq!(
        until_packet(&mut client, 0x2b, |body| body == [3, 0, 0, 0, 0]),
        [3, 0, 0, 0, 0]
    );
    server.survival = true;
    client.write_all(&frame(0x0c, &steer_vehicle)).unwrap();
    let detached = until_packet(&mut client, 0x1b, |body| {
        body.len() == 9
            && body[0..4] == player_id.to_be_bytes()
            && body[4..8] == (-1i32).to_be_bytes()
            && body[8] == 0
    });
    assert_eq!(detached[4..8], (-1i32).to_be_bytes());
    let corrected = until_packet(&mut client, 0x08, |body| body.len() == 33);
    let survival_position = read_position(&corrected);
    assert_eq!(survival_position[1], 64.0);
    assert!((survival_position[0] - 2.5).hypot(survival_position[2] - 0.5) >= 0.85);

    // Acknowledged placement must already be durable, and Creative must not
    // consume the single cart in the authoritative inventory.
    await_file(&cart_path);
    let saved: Value = serde_json::from_slice(&fs::read(&cart_path).unwrap()).unwrap();
    assert_eq!(saved["carts"].as_array().unwrap().len(), 1);
    assert_eq!(saved["carts"][0]["id"].as_i64(), Some(i64::from(cart_id)));
    let inventory_path = server.directory.join("players/rusttester.inventory.json");
    let saved: Value = serde_json::from_slice(&fs::read(&inventory_path).unwrap()).unwrap();
    assert_eq!(saved["slots"][36]["id"], 328);
    assert_eq!(saved["slots"][36]["count"], 1);

    server
        .process
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"/stop\n")
        .unwrap();
    until_packet(&mut client, 0x40, |_| true);
    let deadline = Instant::now() + Duration::from_secs(25);
    loop {
        if let Some(status) = server.process.try_wait().unwrap() {
            assert!(
                status.success(),
                "server failed graceful shutdown: {status}"
            );
            break;
        }
        assert!(Instant::now() < deadline, "server did not stop");
        thread::sleep(Duration::from_millis(50));
    }
    drop(client);

    // Restart the same world and ensure the same cart appears without a stale
    // rider, so a newly admitted player can mount it again.
    server.process = Command::new(env!("CARGO_BIN_EXE_vanilla-server"))
        .args(["--bind", &format!("127.0.0.1:{}", server.port)])
        .arg("--whitelist")
        .arg(server.directory.join("whitelist.json"))
        .arg("--world")
        .arg(server.directory.join("flat.irw"))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if TcpStream::connect(("127.0.0.1", server.port)).is_ok() {
            break;
        }
        assert!(Instant::now() < deadline, "native server did not restart");
        assert!(server.process.try_wait().unwrap().is_none());
        thread::sleep(Duration::from_millis(50));
    }
    let (mut rejoined, new_player_id, rejoined_position) = server.join("RustTester");
    assert_eq!(rejoined_position, survival_position);
    let restored = until_packet(&mut rejoined, 0x0e, is_cart_spawn);
    let mut restored_body = restored.as_slice();
    assert_eq!(read_varint(&mut restored_body).unwrap(), cart_id as u32);
    rejoined.write_all(&frame(0x02, &interact)).unwrap();
    until_packet(&mut rejoined, 0x1b, |body| {
        body.len() == 9
            && body[0..4] == new_player_id.to_be_bytes()
            && body[4..8] == cart_id.to_be_bytes()
            && body[8] == 0
    });
    let saved: Value = serde_json::from_slice(&fs::read(&inventory_path).unwrap()).unwrap();
    assert_eq!(saved["slots"][36]["id"], 328);
    assert_eq!(saved["slots"][36]["count"], 1);
    drop(rejoined);
    server.wait_idle();
}

#[test]
fn native_villager_merchant_window_trades_unlock_persist_and_reject_after_death() {
    let mut server = NativeServer::start();
    let (mut client, _, _) = server.join("RustTester");
    let console = |server: &mut NativeServer, command: &str| {
        let stdin = server.process.stdin.as_mut().unwrap();
        stdin.write_all(command.as_bytes()).unwrap();
        stdin.flush().unwrap();
    };
    // No trade payout may arrive for the next window of time: the MC|TrList
    // custom payload and the XP packet are only ever sent by an executed
    // trade, so their absence is a complete negative check for a rejected
    // selection or a take on a dead or unreachable merchant.
    let expect_no_trade_packet = |client: &mut TcpStream| {
        client
            .set_read_timeout(Some(Duration::from_millis(400)))
            .ok();
        let deadline = Instant::now() + Duration::from_millis(900);
        while Instant::now() < deadline {
            match read_frame(&mut *client) {
                Ok(packet) => {
                    let mut raw = packet.as_slice();
                    let pid = read_varint(&mut raw).expect("packet id");
                    let body = raw.to_vec();
                    if pid == 0 && body.len() == 4 {
                        client.write_all(&frame(0, &body)).unwrap();
                    }
                    assert!(
                        pid != 0x3f && pid != 0x1f,
                        "rejected merchant trade paid out"
                    );
                }
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        || error.kind() == std::io::ErrorKind::TimedOut =>
                {
                    break;
                }
                Err(error) => panic!("unexpected error: {error}"),
            }
        }
        client.set_read_timeout(None).ok();
    };

    // NoAI: the merchant must not wander out of trading and attack reach
    // while the scripted session opens windows and teleports.
    // Profession:0 (farmer): vanilla EntityVillager randomises the profession
    // per spawn unless the NBT tag pins it, and every scripted trade below
    // (emeralds -> bread) is the farmer table, so the summon must pin it.
    console(
        &mut server,
        "/summon Villager 2.5 65 0.5 {NoAI:1,Profession:0}\n",
    );
    // Spawn Mob (0x0F): varint entity ID, then the u8 type; 120 = Villager.
    let spawn = until_packet(&mut client, 0x0f, |p| {
        let mut raw = p;
        match read_varint(&mut raw) {
            Ok(_) => raw.first() == Some(&120),
            Err(_) => false,
        }
    });
    let villager = {
        let mut raw = spawn.as_slice();
        read_varint(&mut raw).unwrap() as i32
    };

    // Right-click opens the numeric Villager window (type 6, three slots)
    // and the trade list arrives as the 0x3F custom payload MC|TrList.
    let mut interact = villager.to_be_bytes().to_vec();
    interact.push(0);
    client.write_all(&frame(2, &interact)).unwrap();
    let opened = until_packet(&mut client, 0x2d, |p| p.len() >= 13 && p[1] == 6);
    let window = opened[0];
    assert_eq!(
        &opened[2..21],
        &[
            0, 16, // varshort byte length
            0, b'V', 0, b'i', 0, b'l', 0, b'l', 0, b'a', 0, b'g', 0, b'e', 0, b'r', 3,
        ][..]
    );
    // The 0x3F payload carries the channel as the server's UTF-16BE string.
    const TR_LIST16: [u8; 18] = [
        0, b'M', 0, b'C', 0, b'|', 0, b'T', 0, b'r', 0, b'L', 0, b'i', 0, b's', 0, b't',
    ];
    let list = until_packet(&mut client, 0x3f, |p| {
        p.len() >= 49 && p[2..20] == TR_LIST16
    });
    assert_eq!(&list[0..2], &18u16.to_be_bytes());
    assert_eq!(&list[2..20], &TR_LIST16);
    // One unlocked entry: Int window + one 21-byte entry + Short -1.
    assert_eq!(&list[20..22], &27u16.to_be_bytes());
    assert_eq!(&list[22..26], &u32::from(window).to_be_bytes());
    assert_eq!(&list[26..28], &388i16.to_be_bytes()); // farmer entry zero buys emeralds
    assert_eq!(list[28], 2);
    assert_eq!(&list[33..35], &(-1i16).to_be_bytes()); // no second input
    assert_eq!(&list[35..37], &297i16.to_be_bytes()); // pays out bread
    assert_eq!(list[37], 3);
    assert_eq!(&list[47..49], &(-1i16).to_be_bytes()); // list terminator

    // Currency and sword: creative inventory actions on hotbar slots.
    let mut grant = (36i16).to_be_bytes().to_vec();
    grant.extend_from_slice(&388i16.to_be_bytes());
    grant.push(64);
    grant.extend_from_slice(&0i16.to_be_bytes());
    grant.push(0);
    client.write_all(&frame(0x10, &grant)).unwrap();
    until_packet(&mut client, 0x2f, |p| p.starts_with(&[0, 0, 36]));
    let mut grant_sword = (37i16).to_be_bytes().to_vec();
    grant_sword.extend_from_slice(&276i16.to_be_bytes());
    grant_sword.push(1);
    grant_sword.extend_from_slice(&0i16.to_be_bytes());
    grant_sword.push(0);
    client.write_all(&frame(0x10, &grant_sword)).unwrap();
    until_packet(&mut client, 0x2f, |p| p.starts_with(&[0, 0, 37]));

    // C17 MC|TrSel selects a row; the ghost buy stacks land in the display
    // slots and only taking slot 2 through Click Window executes the trade.
    let select = |client: &mut TcpStream, index: i32| {
        let mut sel = mc_string("MC|TrSel");
        sel.extend_from_slice(&4i16.to_be_bytes());
        sel.extend_from_slice(&index.to_be_bytes());
        client.write_all(&frame(23, &sel)).unwrap();
    };
    let take = |client: &mut TcpStream, window: u8| {
        let mut click = vec![window];
        click.extend_from_slice(&2i16.to_be_bytes()); // result slot
        click.push(0); // button
        click.extend_from_slice(&0i16.to_be_bytes()); // action
        click.push(0); // normal click
        click.extend_from_slice(&(-1i16).to_be_bytes()); // empty claim
        client.write_all(&frame(0x0e, &click)).unwrap();
    };

    // Selection alone debits nothing: no XP, just the ghost mirror of
    // two emeralds and three bread in the merchant window slots.
    select(&mut client, 0);
    until_packet(&mut client, 0x30, |p| {
        p[0] == window
            && p.windows(6).any(|entry| entry == [1, 132, 2, 0, 0, 0])
            && p.windows(6).any(|entry| entry == [1, 41, 3, 0, 0, 0])
    });

    // Entry zero: taking the result commits two emeralds for three bread,
    // grants XP and rides the fresh use count back on a new MC|TrList.
    // The merchant window mirror also carries the 36 player slots.
    take(&mut client, window);
    // Branch wire order is XP, fresh MC|TrList, then the router's
    // 0x32/0x30/0x2f click response; consume them in that order.
    until_packet(&mut client, 0x1f, |p| p.len() == 8); // XP update
    let relisted = until_packet(&mut client, 0x3f, |p| {
        p.len() >= 20 && p[2..20] == TR_LIST16
    });
    assert_eq!(&relisted[43..47], &1i32.to_be_bytes()); // entry zero uses
    until_packet(&mut client, 0x32, |p| p[0] == window && p[3] == 1);
    until_packet(&mut client, 0x30, |p| {
        p[0] == window
            && p.windows(6).any(|entry| entry == [1, 132, 62, 0, 0, 0])
            && p.windows(6).any(|entry| entry == [1, 41, 3, 0, 0, 0])
    });

    // A second take on the still-selected row (vanilla keeps the row and
    // its ghosts until re-selection) merges into one bread stack - 58
    // emeralds, 3+3 bread - and satisfies the unlock threshold of two uses,
    // so the re-sent list already carries the freshly unlocked entry two.
    take(&mut client, window);
    until_packet(&mut client, 0x1f, |p| p.len() == 8);
    let relist2 = until_packet(&mut client, 0x3f, |p| {
        p.len() >= 20 && p[2..20] == TR_LIST16
    });
    // Two unlocked entries: Int window + 2 * 21-byte entries + Short -1.
    assert_eq!(&relist2[20..22], &48u16.to_be_bytes());
    assert_eq!(&relist2[43..47], &2i32.to_be_bytes());
    until_packet(&mut client, 0x32, |p| p[0] == window && p[3] == 1);
    until_packet(&mut client, 0x30, |p| {
        p[0] == window
            && p.windows(6).any(|entry| entry == [1, 132, 60, 0, 0, 0])
            && p.windows(6).any(|entry| entry == [1, 41, 6, 0, 0, 0])
    });

    // The history survives in the entity snapshot (#1131).
    let store = server.directory.join("flat.mobs.json");
    await_file(&store);
    let snapshot: Value = serde_json::from_slice(&fs::read(&store).unwrap()).unwrap();
    let entry = &snapshot["state"]["entities"][&villager.to_string()];
    assert_eq!(entry["trade_uses"][0], 2);
    assert_eq!(entry["trade_xp"], 2);

    // Reopen after close: entry one is unlocked and the recorded uses of
    // entry zero are visible on the wire.
    client.write_all(&frame(13, &[window])).unwrap();
    until_packet(&mut client, 0x30, |p| p[0] == 0);
    client.write_all(&frame(2, &interact)).unwrap();
    let reopened = until_packet(&mut client, 0x2d, |p| p.len() >= 13 && p[1] == 6);
    let window2 = reopened[0];
    let list2 = until_packet(&mut client, 0x3f, |p| {
        p.len() == 22 + 4 + 2 * 21 + 2 && p[2..20] == TR_LIST16
    });
    assert_eq!(&list2[22..26], &u32::from(window2).to_be_bytes());
    assert_eq!(&list2[20..22], &48u16.to_be_bytes()); // two unlocked entries
    assert_eq!(&list2[43..47], &[0, 0, 0, 2]); // persisted use count

    // #1091 race part one: a merchant out of reach must reject the trade.
    console(&mut server, "/tp RustTester 40.5 65 0.5\n");
    let moved = until_packet(&mut client, 0x08, |p| {
        (read_position(p)[0] - 40.5).abs() < 0.01
    });
    let at = read_position(&moved);
    send_position(&mut client, at[0], at[1], at[2]);
    select(&mut client, 1);
    take(&mut client, window2);
    expect_no_trade_packet(&mut client);

    // #1091 race part two: kill the merchant, then retry. A dead villager
    // can neither debit the player nor ack anything.
    console(&mut server, "/tp RustTester 0.5 64 0.5\n");
    let moved = until_packet(&mut client, 0x08, |p| {
        (read_position(p)[0] - 0.5).abs() < 0.01
    });
    let at = read_position(&moved);
    send_position(&mut client, at[0], at[1], at[2]);
    client.write_all(&frame(9, &1i16.to_be_bytes())).unwrap(); // hold sword
    let mut attack = villager.to_be_bytes().to_vec();
    attack.push(1);
    for _ in 0..4 {
        client.write_all(&frame(2, &attack)).unwrap();
        thread::sleep(Duration::from_millis(600));
    }
    until_packet(&mut client, 0x13, |p| {
        p.len() == 5 && p[1..5] == villager.to_be_bytes()
    });
    select(&mut client, 0);
    take(&mut client, window2);
    expect_no_trade_packet(&mut client);

    drop(client);
    server.wait_idle();
}

#[test]
fn native_1710_horse_inventory_opens_equips_shares_and_never_dupes() {
    let mut server =
        NativeServer::start_with_mode_and_items(true, &[(36, 329), (37, 54), (38, 276)]);
    let (mut client, player_id, _) = server.join("RustTester");
    let console = |server: &mut NativeServer, command: &str| {
        let stdin = server.process.stdin.as_mut().unwrap();
        stdin.write_all(command.as_bytes()).unwrap();
        stdin.flush().unwrap();
    };
    let summon_horse = |server: &mut NativeServer, client: &mut TcpStream, data_tag: &str| -> i32 {
        console(server, &format!("/summon Horse 2.5 65 0.5 {data_tag}\n"));
        let spawn = until_packet(client, 0x0f, |p| {
            let mut raw = p;
            match read_varint(&mut raw) {
                Ok(_) => raw.first() == Some(&100),
                Err(_) => false,
            }
        });
        let mut raw = spawn.as_slice();
        read_varint(&mut raw).unwrap() as i32
    };
    let interact = |client: &mut TcpStream, target: i32| {
        let mut payload = target.to_be_bytes().to_vec();
        payload.push(0); // Interact
        client.write_all(&frame(2, &payload)).unwrap();
    };
    let select_slot = |client: &mut TcpStream, slot: i16| {
        client.write_all(&frame(9, &slot.to_be_bytes())).unwrap();
    };
    let click = |client: &mut TcpStream, window: u8, slot: i16, mode: u8| {
        let mut payload = vec![window];
        payload.extend_from_slice(&slot.to_be_bytes());
        payload.push(0); // left button
        payload.extend_from_slice(&1i16.to_be_bytes()); // action
        payload.push(mode);
        payload.extend_from_slice(&(-1i16).to_be_bytes()); // empty claim
        client.write_all(&frame(0x0e, &payload)).unwrap();
    };
    // Positional read of one 0x30 window item: empty slots are 0xFFFF,
    // filled ones are id/count/damage plus the one-byte TAG_End here.
    let slot_at = |body: &[u8], index: usize| -> Option<(i16, u8)> {
        let count = i16::from_be_bytes([body[1], body[2]]) as usize;
        let mut offset = 3;
        for slot in 0..count {
            if body[offset] == 0xFF && body[offset + 1] == 0xFF {
                offset += 2;
            } else {
                let id = i16::from_be_bytes([body[offset], body[offset + 1]]);
                let qty = body[offset + 2];
                if slot == index {
                    return Some((id, qty));
                }
                offset += 6;
            }
        }
        None
    };

    // --- Part 1: the ridden-horse GUI (C0B action 4) -----------------------
    // A tamed horse from the curated {Tamed:1} tag: DW16 already carries the
    // tamed bit and DW19 the (zero) variant before any player touches it.
    let horse = summon_horse(&mut server, &mut client, "{Tamed:1}");

    // Survival right-click with the seeded saddle equips it: one 0x1C with
    // the flags int tamed(2) | saddled(4).
    select_slot(&mut client, 0);
    interact(&mut client, horse);
    until_packet(&mut client, 0x1c, |p| {
        p.len() == 10
            && p[0..4] == horse.to_be_bytes()
            && p[4] == ((2 << 5) | 16)
            && p[5..9] == [0, 0, 0, 6]
    });

    // Empty hand mounts it: the shared Attach Entities (0x1B) mechanism.
    select_slot(&mut client, 3);
    interact(&mut client, horse);
    until_packet(&mut client, 0x1b, |body| {
        body.len() == 9
            && body[0..4] == player_id.to_be_bytes()
            && body[4..8] == horse.to_be_bytes()
            && body[8] == 0
    });

    // The vanilla "inventory while riding" key press opens window type 11
    // with the horse entity ID as a trailing big-endian Int.
    let mut ride_inventory = player_id.to_be_bytes().to_vec();
    ride_inventory.push(4); // C0B action 4
    ride_inventory.extend_from_slice(&0i32.to_be_bytes());
    client.write_all(&frame(11, &ride_inventory)).unwrap();
    // [win, kind 11, varshort 10, "Horse" UTF-16BE, slots 2, flag 1, int] = 20.
    let opened = until_packet(&mut client, 0x2d, |p| p.len() == 20 && p[1] == 11);
    let window = opened[0];
    assert_eq!(
        &opened[2..16],
        &[0, 10, 0, b'H', 0, b'o', 0, b'r', 0, b's', 0, b'e', 2, 1][..],
        "type 11 title 'Horse' and the 2-slot unchested storage length"
    );
    assert_eq!(&opened[16..20], &horse.to_be_bytes());
    let items = until_packet(&mut client, 0x30, |p| p[0] == window);
    assert_eq!(&items[1..3], &(2u16 + 36).to_be_bytes());
    assert!(items.windows(6).any(|e| e == [1, 73, 1, 0, 0, 0])); // saddle 329

    // Click the saddle out of slot 0: accepted, storage empties, cursor
    // carries the saddle (0x2F: 0xFF header then the slot encoding), and
    // the flag drops off the wire state.
    click(&mut client, window, 0, 0);
    until_packet(&mut client, 0x32, |body| body[0] == window && body[3] == 1);
    until_packet(&mut client, 0x2f, |p| {
        p.len() == 9 && p[0..3] == [255, 255, 255] && p[3..5] == 329i16.to_be_bytes()
    });
    until_packet(&mut client, 0x1c, |p| {
        p.len() == 10 && p[0..4] == horse.to_be_bytes() && p[5..9] == [0, 0, 0, 2]
    });

    // Click it back: slot 0 fills again and the flag returns.
    click(&mut client, window, 0, 0);
    until_packet(&mut client, 0x32, |body| body[0] == window && body[3] == 1);
    until_packet(&mut client, 0x30, |p| {
        p[0] == window && p.windows(6).any(|e| e == [1, 73, 1, 0, 0, 0])
    });
    until_packet(&mut client, 0x1c, |p| {
        p.len() == 10 && p[0..4] == horse.to_be_bytes() && p[5..9] == [0, 0, 0, 6]
    });

    // The stored snapshot is the single truth for both flag and slot.
    let store = server.directory.join("flat.mobs.json");
    await_file(&store);
    let snapshot: Value = serde_json::from_slice(&fs::read(&store).unwrap()).unwrap();
    let entry = &snapshot["state"]["entities"][&horse.to_string()];
    assert_eq!(entry["saddled"], true);
    assert_eq!(entry["pack"]["saddle"]["id"], 329);

    // --- Part 2: chested donkey GUI shared by two sessions -----------------
    let donkey = summon_horse(&mut server, &mut client, "{Tamed:1,Variant:1}");

    // The chest item attaches the 15-slot region: flags gain bit 7.
    select_slot(&mut client, 1);
    interact(&mut client, donkey);
    until_packet(&mut client, 0x1c, |p| {
        p.len() == 10 && p[0..4] == donkey.to_be_bytes() && p[5..9] == [0, 0, 0, 0x82]
    });

    // A chested donkey can never be ridden, so its empty-hand right-click
    // opens the 17-slot window for the first viewer.
    select_slot(&mut client, 3);
    interact(&mut client, donkey);
    // [win, kind 11, varshort 10, "Horse" UTF-16BE, slots 17, flag 1, int] = 20.
    let opened2 = until_packet(&mut client, 0x2d, |p| p.len() == 20 && p[1] == 11);
    let window2 = opened2[0];
    assert_eq!(opened2[14], 17, "chested storage length");
    assert_eq!(&opened2[16..20], &donkey.to_be_bytes());
    until_packet(&mut client, 0x30, |p| {
        p[0] == window2 && p[1..3] == (17u16 + 36).to_be_bytes()
    });

    // Two clicks (pickup, place) move the seeded sword into chest slot 0 of
    // the window: storage slot 2 plus hotbar source 17 + 27 + 2.
    click(&mut client, window2, 46, 0);
    until_packet(&mut client, 0x32, |body| body[0] == window2 && body[3] == 1);
    click(&mut client, window2, 2, 0);
    until_packet(&mut client, 0x32, |body| body[0] == window2 && body[3] == 1);
    until_packet(&mut client, 0x30, |p| {
        p[0] == window2 && slot_at(p, 2) == Some((276, 1))
    });

    // A second session opens the same donkey and immediately sees the sword
    // (late openers read the shared store, never a cached copy).
    let (mut peer, _, _) = server.join("TwinBeta");
    interact(&mut peer, donkey);
    let opened3 = until_packet(&mut peer, 0x2d, |p| p.len() == 20 && p[1] == 11);
    let window3 = opened3[0];
    until_packet(&mut peer, 0x30, |p| {
        p[0] == window3 && slot_at(p, 2) == Some((276, 1))
    });

    // The peer shift-clicks the sword out of storage slot 2 into their own
    // inventory: accepted once, the authoritative storage empties, and the
    // sword appears in the peer's main inventory (window slot 17).
    click(&mut peer, window3, 2, 1);
    until_packet(&mut peer, 0x32, |body| body[0] == window3 && body[3] == 1);
    until_packet(&mut peer, 0x30, |p| {
        p[0] == window3 && slot_at(p, 2).is_none() && slot_at(p, 17) == Some((276, 1))
    });

    // The first viewer is never left on a stale grid: the periodic change
    // detection pushes the emptied storage without any click from them.
    until_packet(&mut client, 0x30, |p| {
        p[0] == window2 && slot_at(p, 2).is_none()
    });

    // Durability: the donkey snapshot no longer stores the sword, and the
    // chest region survives as fifteen explicit entries.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(text) = fs::read_to_string(&store) {
            let value: Value = serde_json::from_str(&text).unwrap();
            let stored = &value["state"]["entities"][&donkey.to_string()];
            if stored["pack"]["chest"]
                .as_array()
                .is_some_and(|rows| rows[0].is_null())
                && stored["pack"]["has_chest"] == true
            {
                break;
            }
        }
        assert!(Instant::now() < deadline, "donkey chest never persisted");
        thread::sleep(Duration::from_millis(50));
    }

    drop(client);
    drop(peer);
    server.wait_idle();
}

/// 1.7.10 EntityFireball.attackEntityFrom over the live wire: a melee
/// swing at an incoming Ghast fireball bats it back along the attacker's
/// look vector, and the deflected shot keeps flying as the same entity.
#[test]
fn native_1710_ghast_fireball_reflect_flies_back_to_its_ghast() {
    let mut server = NativeServer::start_with_mode(true);
    let (mut client, _, _) = server.join("RustTester");
    let console = |server: &mut NativeServer, command: &str| {
        let stdin = server.process.stdin.as_mut().unwrap();
        stdin.write_all(command.as_bytes()).unwrap();
        stdin.flush().unwrap();
    };
    // PositionAndLook (id 6): feet (0, 64, 0), stance 64.62, yaw -90
    // pitch 0 — the exact +x look toward the Ghast the reflection must
    // adopt.
    let mut look = Vec::new();
    for value in [0.0f64, 64.0, 64.62, 0.0] {
        look.extend_from_slice(&value.to_be_bytes());
    }
    look.extend_from_slice(&(-90.0f32).to_be_bytes());
    look.extend_from_slice(&0.0f32.to_be_bytes());
    look.push(1);
    client.write_all(&frame(6, &look)).unwrap();
    console(&mut server, "/summon Ghast 8.5 68 0.5\n");
    until_packet(&mut client, 0x0f, |p| {
        let mut raw = p;
        match read_varint(&mut raw) {
            Ok(_) => raw.first() == Some(&56),
            Err(_) => false,
        }
    });
    // Spawn Object 0x0e [varint id][type 63][...]: the fireball launch.
    let spawn = until_packet(&mut client, 0x0e, |p| {
        let mut raw = p;
        match read_varint(&mut raw) {
            Ok(_) => raw.first() == Some(&63),
            Err(_) => false,
        }
    });
    let mut raw = spawn.as_slice();
    let fireball = read_varint(&mut raw).unwrap() as i32;
    // Entity Teleport 0x18 carries a big-endian i32 id and 1/32 fixed
    // coordinates. Watch the shot approach, bat it mid-flight, then
    // require the very next steps to move away along +x.
    let mut previous: Option<f64> = None;
    let mut reflected = false;
    let mut reversal = false;
    let deadline = Instant::now() + Duration::from_secs(25);
    while !reversal {
        assert!(Instant::now() < deadline, "fireball never reversed");
        let packet = read_frame(&mut client).expect("stream alive");
        let mut body = packet.as_slice();
        let id = read_varint(&mut body).expect("packet id");
        if id == 0 && body.len() == 4 {
            client.write_all(&frame(0, body)).unwrap();
            continue;
        }
        if id != 0x18 || body.len() < 16 {
            continue;
        }
        if i32::from_be_bytes([body[0], body[1], body[2], body[3]]) != fireball {
            continue;
        }
        let x = i32::from_be_bytes([body[4], body[5], body[6], body[7]]) as f64 / 32.0;
        let y = i32::from_be_bytes([body[8], body[9], body[10], body[11]]) as f64 / 32.0;
        let z = i32::from_be_bytes([body[12], body[13], body[14], body[15]]) as f64 / 32.0;
        if let Some(last) = previous {
            if x - last > 0.15 {
                reversal = true;
            }
        }
        previous = Some(x);
        if !reflected && x.hypot(y - 65.62).hypot(z) < 5.5 {
            // NetHandlerPlayServer reach (6 blocks from the eyes): bat
            // the shot back exactly along the yaw -90 pitch 0 look.
            let mut attack = fireball.to_be_bytes().to_vec();
            attack.push(1); // Attack
            client.write_all(&frame(2, &attack)).unwrap();
            reflected = true;
        }
    }
    assert!(reflected, "the swing must have been sent");
    drop(client);
    server.wait_idle();
}

/// The 1.7.10 boss EntityList names (EnderDragon 63, WitherBoss 64) reach
/// the wire as Spawn Mob types, and the summoned Wither starts firing
/// Wither Skulls (Spawn Object type 66) at the nearby player — proving the
/// engine-tested boss AI actually runs for a command summon.
#[test]
fn native_1710_command_summon_bosses_spawn_and_wither_fires_skulls() {
    let mut server = NativeServer::start_with_mode(true);
    let (mut client, _, _) = server.join("RustTester");
    let console = |server: &mut NativeServer, command: &str| {
        let stdin = server.process.stdin.as_mut().unwrap();
        stdin.write_all(command.as_bytes()).unwrap();
        stdin.flush().unwrap();
    };
    console(&mut server, "/summon EnderDragon 8.5 78 0.5\n");
    console(&mut server, "/summon WitherBoss 8.5 68 0.5\n");
    for type_id in [63u8, 64] {
        until_packet(&mut client, 0x0f, |p| {
            let mut raw = p;
            match read_varint(&mut raw) {
                Ok(_) => raw.first() == Some(&type_id),
                Err(_) => false,
            }
        });
    }
    // Spawn Object 0x0e [varint id][type 66]: the Wither's first skull.
    until_packet(&mut client, 0x0e, |p| {
        let mut raw = p;
        match read_varint(&mut raw) {
            Ok(_) => raw.first() == Some(&66),
            Err(_) => false,
        }
    });
    drop(client);
    server.wait_idle();
}

/// `/effect` uses the vanilla 1.7.10 ids (minecraft-data data/pc/1.7
/// effects.json: Slowness is 2, Weakness is 18) and relays the raw id on
/// the 0x1D PotionEffect wire. The pre-fix alias map sent 18 for
/// "slowness" and refused 2 outright.
#[test]
fn native_1710_effect_command_relays_the_vanilla_effect_ids() {
    let mut server = NativeServer::start_with_mode(true);
    let (mut client, _, _) = server.join("RustTester");
    let console = |server: &mut NativeServer, command: &str| {
        let stdin = server.process.stdin.as_mut().unwrap();
        stdin.write_all(command.as_bytes()).unwrap();
        stdin.flush().unwrap();
    };
    for effect_id in [2u8, 18] {
        console(&mut server, &format!("/effect RustTester {effect_id} 30\n"));
        until_packet(&mut client, 0x1d, |b| b.len() == 8 && b[4] == effect_id);
    }
    drop(client);
    server.wait_idle();
}

#[test]
fn chest_minecart_opens_container_keeps_contents_and_drops_on_break() {
    let mut server = NativeServer::start();
    let (mut client, _, _) = server.join("RustTester");

    let creative_slot = |id: i16| {
        let mut payload = 36i16.to_be_bytes().to_vec();
        payload.extend_from_slice(&id.to_be_bytes());
        payload.push(1);
        payload.extend_from_slice(&0i16.to_be_bytes());
        payload.push(0); // no NBT: single TAG_End byte
        frame(0x10, &payload)
    };
    let place = |x: i32, y: u8, id: i16| {
        let mut payload = x.to_be_bytes().to_vec();
        payload.push(y);
        payload.extend_from_slice(&0i32.to_be_bytes());
        payload.push(1); // top face
        payload.extend_from_slice(&id.to_be_bytes());
        payload.push(1);
        payload.extend_from_slice(&0i16.to_be_bytes());
        payload.push(0); // no NBT: single TAG_End byte
        payload.extend_from_slice(&[8, 8, 8]);
        frame(0x08, &payload)
    };
    let is_cart_spawn = |body: &[u8]| {
        let mut remaining = body;
        read_varint(&mut remaining).is_ok() && remaining.first() == Some(&10)
    };
    let is_item_spawn = |body: &[u8]| {
        let mut remaining = body;
        read_varint(&mut remaining).is_ok() && remaining.first() == Some(&2)
    };

    // Rail, then the chest minecart item 342 on top of it.
    client.write_all(&creative_slot(66)).unwrap();
    until_packet(&mut client, 0x2f, |body| {
        body.len() == 9 && body[3..5] == 66i16.to_be_bytes()
    });
    client.write_all(&place(2, 63, 66)).unwrap();
    until_packet(&mut client, 0x23, |body| {
        body.len() == 11 && body[0..4] == 2i32.to_be_bytes() && body[9] == 66
    });
    client.write_all(&creative_slot(342)).unwrap();
    until_packet(&mut client, 0x2f, |body| {
        body.len() == 9 && body[3..5] == 342i16.to_be_bytes()
    });
    client.write_all(&place(2, 64, 342)).unwrap();
    let spawned = until_packet(&mut client, 0x0e, is_cart_spawn);
    let mut spawn_body = spawned.as_slice();
    let cart_id = i32::try_from(read_varint(&mut spawn_body).unwrap()).unwrap();
    assert_eq!(spawn_body[0], 10); // Spawn Object: minecart
    assert_eq!(
        spawn_body[spawn_body.len() - 1],
        1,
        "the spawn data int must announce the chest subtype"
    );

    // Protocol 5 object spawn carries no DataWatcher, so the server must
    // follow with Entity Metadata 0x1C setting CartType byte 17 to 1; the
    // client renders the chest from it.
    until_packet(&mut client, 0x1c, |body| {
        body.len() == 7 && body[0..4] == cart_id.to_be_bytes() && body[4..] == [17, 1, 0x7f]
    });

    // Right-click opens a 27-slot Chest window (0x2D, kind 0) instead of
    // attaching a rider: no 0x1B may precede the window.
    let mut interact = cart_id.to_be_bytes().to_vec();
    interact.push(0);
    client.write_all(&frame(0x02, &interact)).unwrap();
    let mut window_id = 0u8;
    for _ in 0..MAX_PACKETS {
        let (id, body) = receive(&mut client);
        if id == 0 && body.len() == 4 {
            client.write_all(&frame(0, &body)).unwrap();
        }
        assert!(id != 0x1b, "a chest minecart must never accept a rider");
        if id == 0x2d && body.len() >= 2 && body[1] == 0 {
            window_id = body[0];
            break;
        }
    }
    assert_ne!(window_id, 0, "server never opened the cart window");
    until_packet(&mut client, 0x30, |body| body[0] == window_id);

    // Shift-click the hotbar diamond into the container. In a 27-slot
    // chest window the hotbar begins at window slot 27 + 27 = 54.
    client.write_all(&creative_slot(264)).unwrap();
    until_packet(&mut client, 0x2f, |body| {
        body.len() == 9 && body[3..5] == 264i16.to_be_bytes()
    });
    let mut payload = vec![window_id];
    payload.extend_from_slice(&54i16.to_be_bytes());
    payload.push(0); // left button
    payload.extend_from_slice(&1i16.to_be_bytes()); // action
    payload.push(1); // mode 1: shift
    payload.extend_from_slice(&(-1i16).to_be_bytes()); // empty claim
    client.write_all(&frame(0x0e, &payload)).unwrap();
    until_packet(&mut client, 0x32, |body| {
        body[0] == window_id && body[3] == 1
    });
    until_packet(&mut client, 0x30, |body| body[0] == window_id);

    // The container is durable: the sidecar carries the chest flag and the
    // diamond in slot 0 (save-before-publish).
    let cart_path = server.directory.join("flat.minecarts.json");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(saved) = fs::read_to_string(&cart_path) {
            let value: Value = serde_json::from_str(&saved).unwrap();
            if value["carts"][0]["contents"][0]["id"].as_i64() == Some(264) {
                assert_eq!(value["carts"][0]["chest"], true);
                assert_eq!(value["carts"][0]["contents"][0]["count"], 1);
                break;
            }
        }
        assert!(Instant::now() < deadline, "cart contents never persisted");
        thread::sleep(Duration::from_millis(50));
    }

    // Survival, then attack the cart: destroy plus cart item + contents.
    server
        .process
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"/gamemode survival RustTester\n")
        .unwrap();
    until_packet(&mut client, 0x2b, |body| body == [3, 0, 0, 0, 0]);
    server.survival = true;
    let mut attack = cart_id.to_be_bytes().to_vec();
    attack.push(1); // Interact: attack
    client.write_all(&frame(0x02, &attack)).unwrap();
    until_packet(&mut client, 0x13, |body| {
        body.len() == 5 && body[0] == 1 && body[1..] == cart_id.to_be_bytes()
    });
    let mut dropped = 0;
    let deadline = Instant::now() + Duration::from_secs(10);
    while dropped < 2 {
        let (id, body) = receive(&mut client);
        if id == 0 && body.len() == 4 {
            client.write_all(&frame(0, &body)).unwrap();
        }
        if id == 0x0e && is_item_spawn(&body) {
            dropped += 1;
        }
        assert!(Instant::now() < deadline, "break never spawned the drops");
    }

    server
        .process
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"/stop\n")
        .unwrap();
    until_packet(&mut client, 0x40, |_| true);
    let deadline = Instant::now() + Duration::from_secs(25);
    loop {
        if let Some(status) = server.process.try_wait().unwrap() {
            assert!(status.success(), "server failed graceful shutdown");
            break;
        }
        assert!(Instant::now() < deadline, "server did not stop");
        thread::sleep(Duration::from_millis(50));
    }
    drop(client);

    // The cart is gone, and both stacks survive exactly once: either still
    // on the ground (drops.json) or collected into the player inventory.
    let saved: Value = serde_json::from_slice(&fs::read(&cart_path).unwrap()).unwrap();
    assert_eq!(saved["carts"].as_array().unwrap().len(), 0);
    let mut yielded: Vec<i64> = Vec::new();
    let drops_path = server.directory.join("flat.drops.json");
    if let Ok(bytes) = fs::read(&drops_path) {
        let ground: Value = serde_json::from_slice(&bytes).unwrap();
        if let Some(entries) = ground["entries"].as_object() {
            yielded.extend(entries.values().filter_map(|e| e["stack"]["id"].as_i64()));
        }
    }
    let inventory_path = server.directory.join("players/rusttester.inventory.json");
    let inventory: Value = serde_json::from_slice(&fs::read(&inventory_path).unwrap()).unwrap();
    yielded.extend(
        inventory["slots"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|slot| slot["id"].as_i64()),
    );
    yielded.retain(|id| *id == 342 || *id == 264);
    yielded.sort_unstable();
    assert_eq!(
        yielded,
        vec![264, 342],
        "break must yield cart + contents once"
    );
}

#[test]
fn creative_boat_placement_keeps_item_and_restores_boat_after_restart() {
    let mut server = NativeServer::start();
    let (mut client, _, _) = server.join("RustTester");
    let creative_slot = |id: i16| {
        let mut payload = 36i16.to_be_bytes().to_vec();
        payload.extend_from_slice(&id.to_be_bytes());
        payload.push(1);
        payload.extend_from_slice(&0i16.to_be_bytes());
        payload.push(0); // no NBT: single TAG_End byte
        frame(0x10, &payload)
    };
    let place = |x: i32, y: u8, id: i16| {
        let mut payload = x.to_be_bytes().to_vec();
        payload.push(y);
        payload.extend_from_slice(&0i32.to_be_bytes());
        payload.push(1); // top face
        payload.extend_from_slice(&id.to_be_bytes());
        payload.push(1);
        payload.extend_from_slice(&0i16.to_be_bytes());
        payload.push(0); // no NBT: single TAG_End byte
        payload.extend_from_slice(&[8, 8, 8]);
        frame(0x08, &payload)
    };
    let is_boat_spawn = |body: &[u8]| {
        let mut remaining = body;
        read_varint(&mut remaining).is_ok() && remaining.first() == Some(&1)
    };

    client.write_all(&creative_slot(326)).unwrap();
    until_packet(&mut client, 0x2f, |body| {
        body.len() == 9 && body[3..5] == 326i16.to_be_bytes()
    });
    client.write_all(&place(2, 63, 326)).unwrap();
    until_packet(&mut client, 0x23, |body| {
        body.len() == 11
            && body[0..4] == 2i32.to_be_bytes()
            && body[4] == 64
            && body[5..9] == 0i32.to_be_bytes()
            && body[9] == 8
    });

    client.write_all(&creative_slot(333)).unwrap();
    until_packet(&mut client, 0x2f, |body| {
        body.len() == 9 && body[3..5] == 333i16.to_be_bytes()
    });
    client.write_all(&place(2, 64, 333)).unwrap();
    let spawned = until_packet(&mut client, 0x0e, is_boat_spawn);
    let mut spawn_body = spawned.as_slice();
    let boat_id = i32::try_from(read_varint(&mut spawn_body).unwrap()).unwrap();
    assert_eq!(spawn_body[0], 1, "Spawn Object must identify a boat");

    let boat_path = server.directory.join("flat.boats.json");
    await_file(&boat_path);
    let saved: Value = serde_json::from_slice(&fs::read(&boat_path).unwrap()).unwrap();
    assert_eq!(saved["boats"].as_array().unwrap().len(), 1);
    assert_eq!(saved["boats"][0]["id"].as_i64(), Some(i64::from(boat_id)));

    server
        .process
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"/stop\n")
        .unwrap();
    until_packet(&mut client, 0x40, |_| true);
    let deadline = Instant::now() + Duration::from_secs(25);
    loop {
        if let Some(status) = server.process.try_wait().unwrap() {
            assert!(
                status.success(),
                "server failed graceful shutdown: {status}"
            );
            break;
        }
        assert!(Instant::now() < deadline, "server did not stop");
        thread::sleep(Duration::from_millis(50));
    }
    let inventory_path = server.directory.join("players/rusttester.inventory.json");
    let inventory: Value = serde_json::from_slice(&fs::read(&inventory_path).unwrap()).unwrap();
    assert_eq!(inventory["slots"][36]["id"], 333);
    assert_eq!(inventory["slots"][36]["count"], 1);
    drop(client);

    server.process = Command::new(env!("CARGO_BIN_EXE_vanilla-server"))
        .args(["--bind", &format!("127.0.0.1:{}", server.port)])
        .arg("--whitelist")
        .arg(server.directory.join("whitelist.json"))
        .arg("--world")
        .arg(server.directory.join("flat.irw"))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if TcpStream::connect(("127.0.0.1", server.port)).is_ok() {
            break;
        }
        assert!(Instant::now() < deadline, "native server did not restart");
        assert!(server.process.try_wait().unwrap().is_none());
        thread::sleep(Duration::from_millis(50));
    }
    let (mut rejoined, _, _) = server.join("RustTester");
    let restored = until_packet(&mut rejoined, 0x0e, is_boat_spawn);
    let mut restored_body = restored.as_slice();
    assert_eq!(read_varint(&mut restored_body).unwrap(), boat_id as u32);
    assert_eq!(restored_body[0], 1);
    let mut attack = boat_id.to_be_bytes().to_vec();
    attack.push(1);
    rejoined.write_all(&frame(0x02, &attack)).unwrap();
    until_packet(&mut rejoined, 0x13, |body| {
        body.len() == 5 && body[0] == 1 && body[1..] == boat_id.to_be_bytes()
    });
    drop(rejoined);
    server.wait_idle();
    let saved: Value = serde_json::from_slice(&fs::read(&boat_path).unwrap()).unwrap();
    assert!(saved["boats"].as_array().unwrap().is_empty());
    let saved: Value =
        serde_json::from_slice(&fs::read(server.directory.join("flat.drops.json")).unwrap())
            .unwrap();
    assert!(saved["entries"].as_object().unwrap().is_empty());
}

#[test]
fn survival_boat_consumes_item_and_drops_boat_when_broken() {
    let server = NativeServer::start_with_mode_and_items(true, &[(36, 326), (37, 333)]);
    let (mut client, _, _) = server.join("RustTester");
    let place = |x: i32, y: u8, id: i16| {
        let mut payload = x.to_be_bytes().to_vec();
        payload.push(y);
        payload.extend_from_slice(&0i32.to_be_bytes());
        payload.push(1); // top face
        payload.extend_from_slice(&id.to_be_bytes());
        payload.push(1);
        payload.extend_from_slice(&0i16.to_be_bytes());
        payload.push(0); // no NBT: single TAG_End byte
        payload.extend_from_slice(&[8, 8, 8]);
        frame(0x08, &payload)
    };
    client.write_all(&place(2, 63, 326)).unwrap();
    until_packet(&mut client, 0x23, |body| {
        body.len() == 11
            && body[0..4] == 2i32.to_be_bytes()
            && body[4] == 64
            && body[5..9] == 0i32.to_be_bytes()
            && body[9] == 8
    });
    client.write_all(&frame(0x09, &1i16.to_be_bytes())).unwrap();
    client.write_all(&place(2, 64, 333)).unwrap();
    let spawned = until_packet(&mut client, 0x0e, |body| {
        let mut remaining = body;
        read_varint(&mut remaining).is_ok() && remaining.first() == Some(&1)
    });
    let mut spawn_body = spawned.as_slice();
    let boat_id = i32::try_from(read_varint(&mut spawn_body).unwrap()).unwrap();
    assert_eq!(spawn_body[0], 1);
    let inventory: Value = serde_json::from_slice(
        &fs::read(
            server
                .directory
                .join("players/rusttester.survival.inventory.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(
        inventory["slots"][37].is_null(),
        "Survival boat was consumed"
    );

    let mut attack = boat_id.to_be_bytes().to_vec();
    attack.push(1);
    client.write_all(&frame(0x02, &attack)).unwrap();
    until_packet(&mut client, 0x13, |body| {
        body.len() == 5 && body[0] == 1 && body[1..] == boat_id.to_be_bytes()
    });
    let dropped = until_packet(&mut client, 0x0e, |body| {
        let mut remaining = body;
        read_varint(&mut remaining).is_ok() && remaining.first() == Some(&2)
    });
    assert!(
        dropped.len() >= 20,
        "boat item drop spawn packet is complete"
    );
    drop(client);
    server.wait_idle();
    let inventory: Value = serde_json::from_slice(
        &fs::read(
            server
                .directory
                .join("players/rusttester.survival.inventory.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(
        inventory["slots"][37].is_null(),
        "Survival boat was consumed"
    );
    let drops: Value =
        serde_json::from_slice(&fs::read(server.directory.join("flat.drops.json")).unwrap())
            .unwrap();
    let entries = drops["entries"].as_object().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries.values().next().unwrap()["stack"]["id"], 333);
}

#[test]
fn survival_zombie_attack_returns_hurt_status_and_reduces_health() {
    let mut server = NativeServer::start_with_mode(true);
    let (mut client, _, _) = server.join("RustTester");
    writeln!(
        server.process.stdin.as_mut().unwrap(),
        "/summon Zombie 0.5 65 2.5"
    )
    .unwrap();
    let spawn = until_packet(&mut client, 0x0f, |body| {
        let mut remaining = body;
        read_varint(&mut remaining).is_ok() && remaining.first() == Some(&54)
    });
    let mut remaining = spawn.as_slice();
    let id = i32::try_from(read_varint(&mut remaining).unwrap()).unwrap();
    let mut attack = id.to_be_bytes().to_vec();
    attack.push(1);
    client.write_all(&frame(0x02, &attack)).unwrap();
    until_packet(&mut client, 0x1a, |body| {
        body.len() == 5 && body[..4] == id.to_be_bytes() && body[4] == 2
    });
    until_packet(&mut client, 0x1c, |body| {
        body.len() == 10
            && body[..4] == id.to_be_bytes()
            && body[4] == ((3 << 5) | 6)
            && body[5..9] == 19.0f32.to_be_bytes()
    });
}

#[test]
fn creative_mob_feed_and_attack_keep_items_and_award_kill_rewards() {
    let server = NativeServer::start_with_mode_and_cow(false, &[(36, 296), (37, 267)]);
    let (mut client, _, _) = server.join("RustTester");
    let cow = until_packet(&mut client, 0x0f, |body| {
        let mut remaining = body;
        read_varint(&mut remaining).is_ok() && remaining.first() == Some(&92)
    });
    let mut cow_body = cow.as_slice();
    let cow_id = i32::try_from(read_varint(&mut cow_body).unwrap()).unwrap();
    assert_eq!(cow_id, 500_000);

    let mut interact = cow_id.to_be_bytes().to_vec();
    interact.push(0);
    client.write_all(&frame(0x02, &interact)).unwrap();
    until_packet(&mut client, 0x1a, |body| {
        body.len() == 5 && body[..4] == cow_id.to_be_bytes() && body[4] == 18
    });

    client.write_all(&frame(0x09, &1i16.to_be_bytes())).unwrap();
    let mut attack = cow_id.to_be_bytes().to_vec();
    attack.push(1);
    client.write_all(&frame(0x02, &attack)).unwrap();
    until_packet(&mut client, 0x1c, |body| {
        body.len() == 10
            && body[..4] == cow_id.to_be_bytes()
            && body[4] == ((3 << 5) | 6)
            && body[5..9] == 4.0f32.to_be_bytes()
    });
    // The Mob cooldown is measured in server ticks (10), not wall time.
    // Under a slow runner 550ms need not advance ten ticks. Wait until two
    // distinct 20-tick server time updates have been observed.
    let first_time = until_packet(&mut client, 0x03, |body| body.len() == 16);
    let first_tick = i64::from_be_bytes(first_time[..8].try_into().unwrap());
    until_packet(&mut client, 0x03, |body| {
        body.len() == 16
            && i64::from_be_bytes(body[..8].try_into().unwrap()) >= first_tick.saturating_add(20)
    });
    client.write_all(&frame(0x02, &attack)).unwrap();

    // The orb, item and death status can arrive in any order. Consume all of
    // them without discarding packets needed by the next assertion.
    let deadline = Instant::now() + Duration::from_secs(25);
    let mut saw_xp = false;
    let mut saw_item_drop = false;
    let mut saw_death = false;
    for _ in 0..MAX_PACKETS {
        if saw_xp && saw_item_drop && saw_death {
            break;
        }
        assert!(Instant::now() < deadline, "cow death packets timed out");
        let (packet_id, body) = receive(&mut client);
        match packet_id {
            0 if body.len() == 4 => client.write_all(&frame(0, &body)).unwrap(),
            0x11 => {
                let mut payload = body.as_slice();
                read_varint(&mut payload).unwrap();
                assert_eq!(payload.len(), 14, "invalid Protocol 5 XP orb payload");
                assert_eq!(i16::from_be_bytes(payload[12..14].try_into().unwrap()), 2);
                assert!(!saw_xp, "duplicate XP orb for one cow kill");
                saw_xp = true;
            }
            0x0e => {
                let mut payload = body.as_slice();
                if read_varint(&mut payload).is_ok() && payload.first() == Some(&2) {
                    // Beef and leather may each spawn their own item entity.
                    assert!(body.len() >= 20, "incomplete cow item spawn");
                    saw_item_drop = true;
                }
            }
            0x1a if body.len() == 5 && body[..4] == cow_id.to_be_bytes() && body[4] == 3 => {
                assert!(!saw_death, "duplicate cow death status");
                saw_death = true;
            }
            _ => {}
        }
    }
    assert!(saw_xp, "missing player-kill XP orb");
    assert!(saw_item_drop, "missing cow item drop");
    assert!(saw_death, "missing cow death status");
    drop(client);
    server.wait_idle();

    let inventory: Value = serde_json::from_slice(
        &fs::read(server.directory.join("players/rusttester.inventory.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(inventory["slots"][36]["id"], 296);
    assert_eq!(inventory["slots"][36]["count"], 1);
    assert_eq!(inventory["slots"][37]["id"], 267);
    assert_eq!(inventory["slots"][37]["damage"], 0);
    let drops: Value =
        serde_json::from_slice(&fs::read(server.directory.join("flat.drops.json")).unwrap())
            .unwrap();
    // A killed adult cow may drop beef *and* a separate leather stack.
    // Do not hide duplicate beef or unrelated drops behind a total count.
    let entries = drops["entries"].as_object().unwrap();
    let mut beef = 0;
    let mut leather = 0;
    for entry in entries.values() {
        let stack = &entry["stack"];
        let count = stack["count"].as_u64().unwrap();
        match stack["id"].as_i64() {
            Some(363) => {
                beef += 1;
                assert!((1..=3).contains(&count), "cow beef count out of range");
            }
            Some(334) => {
                leather += 1;
                assert!((1..=2).contains(&count), "cow leather count out of range");
            }
            other => panic!("unexpected cow death drop: {other:?}"),
        }
    }
    assert_eq!(beef, 1, "cow must drop beef exactly once");
    assert!(leather <= 1, "cow must not duplicate leather stacks");
    let mobs: Value =
        serde_json::from_slice(&fs::read(server.directory.join("flat.mobs.json")).unwrap())
            .unwrap();
    assert!(mobs["state"]["last_tick"].as_u64().unwrap() > 0);
}

#[test]
fn survival_mob_feed_consumes_food_and_attack_wears_sword() {
    let server = NativeServer::start_with_mode_and_cow(true, &[(36, 296), (37, 267)]);
    let (mut client, _, _) = server.join("RustTester");
    let cow = until_packet(&mut client, 0x0f, |body| {
        let mut remaining = body;
        read_varint(&mut remaining).is_ok() && remaining.first() == Some(&92)
    });
    let mut cow_body = cow.as_slice();
    let cow_id = i32::try_from(read_varint(&mut cow_body).unwrap()).unwrap();
    assert_eq!(cow_id, 500_000);

    let mut interact = cow_id.to_be_bytes().to_vec();
    interact.push(0);
    client.write_all(&frame(0x02, &interact)).unwrap();
    until_packet(&mut client, 0x1a, |body| {
        body.len() == 5 && body[..4] == cow_id.to_be_bytes() && body[4] == 18
    });
    let inventory_path = server
        .directory
        .join("players/rusttester.survival.inventory.json");
    let inventory: Value = serde_json::from_slice(&fs::read(&inventory_path).unwrap()).unwrap();
    assert!(
        inventory["slots"][36].is_null(),
        "Survival feed consumed wheat"
    );

    client.write_all(&frame(0x09, &1i16.to_be_bytes())).unwrap();
    let mut attack = cow_id.to_be_bytes().to_vec();
    attack.push(1);
    client.write_all(&frame(0x02, &attack)).unwrap();
    until_packet(&mut client, 0x1c, |body| {
        body.len() == 10
            && body[..4] == cow_id.to_be_bytes()
            && body[4] == ((3 << 5) | 6)
            && body[5..9] == 4.0f32.to_be_bytes()
    });
    let inventory: Value = serde_json::from_slice(&fs::read(&inventory_path).unwrap()).unwrap();
    assert_eq!(inventory["slots"][37]["damage"], 1);
    drop(client);
    server.wait_idle();
    let (mut rejoined, _, _) = server.join("RustTester");
    let restored_cow = until_packet(&mut rejoined, 0x0f, |body| {
        let mut remaining = body;
        read_varint(&mut remaining).is_ok() && remaining.first() == Some(&92)
    });
    let mut restored_body = restored_cow.as_slice();
    assert_eq!(read_varint(&mut restored_body).unwrap(), 500_000);
    drop(rejoined);
    server.wait_idle();
}
#[test]
fn tab_complete_protocol5_returns_public_commands_and_online_player_names() {
    let server = NativeServer::start();
    let (mut player, _, _) = server.join("RustTester");
    // Vanilla 1.7.10 C14 contains exactly one String, no Brigadier request ID.
    let read_completions = |socket: &mut TcpStream, query: &str| -> Vec<String> {
        socket.write_all(&frame(0x14, &mc_string(query))).unwrap();
        let payload = until_packet(socket, 0x3a, |_| true);
        let mut cursor = Cursor::new(&payload);
        let count = cursor.read_varint().unwrap();
        assert!((0..=32).contains(&count));
        let completions = (0..count)
            .map(|_| cursor.read_string(64).unwrap().to_owned())
            .collect::<Vec<_>>();
        cursor.finish().unwrap();
        completions
    };
    assert_eq!(read_completions(&mut player, "/te"), vec!["/tell"]);
    assert!(read_completions(&mut player, "/gi").is_empty());
    assert!(read_completions(&mut player, "/op").is_empty());
    assert!(read_completions(&mut player, "/help ").is_empty());
    assert_eq!(
        read_completions(&mut player, "/tell Rus"),
        vec!["RustTester"]
    );
    assert_eq!(
        read_completions(&mut player, "/msg Pos"),
        Vec::<String>::new()
    );
    // A second player appears in the real Hub names list.
    let (other, _, _) = server.join("Positioner");
    assert_eq!(
        read_completions(&mut player, "/msg Pos"),
        vec!["Positioner"]
    );
    drop(other);
    drop(player);
}

/// Replays only sanitized, bounded, Protocol 5 inputs derived from an
/// unmodified 1.7.10 capture. Never log full packets or a user's PCAP.
#[derive(Default)]
struct PacketReplayDiagnostics {
    lines: Vec<String>,
    corrections: Vec<[f64; 3]>,
    player_health: Vec<f32>,
    zombie_health: Vec<f32>,
    zombie_hurt: bool,
    zombie_velocity: bool,
}

impl PacketReplayDiagnostics {
    fn push(&mut self, value: String) {
        // Keep failed-test output readable even when the server is chatty.
        if self.lines.len() < 96 {
            self.lines.push(value);
        }
    }

    fn summary(&self) -> String {
        self.lines.join("\n")
    }

    fn observe(&mut self, id: u32, body: &[u8], zombie: Option<i32>) {
        match id {
            0x08 if body.len() == 33 => {
                let position = read_position(body);
                self.corrections.push(position);
                self.push(format!(
                    "S08 position correction: x={:.5}, feet_y={:.9}, z={:.5}",
                    position[0], position[1], position[2]
                ));
            }
            0x06 if body.len() == 10 => {
                let health = f32::from_be_bytes(body[..4].try_into().unwrap());
                self.player_health.push(health);
                self.push(format!("S06 player HP={health:.1}"));
            }
            0x1a if body.len() == 5 && zombie.is_some_and(|z| body[..4] == z.to_be_bytes()) => {
                self.zombie_hurt |= body[4] == 2;
                self.push(format!("S1A zombie status={}", body[4]));
            }
            0x1c if body.len() == 10
                && zombie.is_some_and(|z| body[..4] == z.to_be_bytes())
                && body[4] == 0x66 =>
            {
                let health = f32::from_be_bytes(body[5..9].try_into().unwrap());
                self.zombie_health.push(health);
                self.push(format!("S1C zombie HP={health:.1}"));
            }
            0x12 if body.len() == 10 && zombie.is_some_and(|z| body[..4] == z.to_be_bytes()) => {
                self.zombie_velocity = true;
                let vx = i16::from_be_bytes(body[4..6].try_into().unwrap());
                let vy = i16::from_be_bytes(body[6..8].try_into().unwrap());
                let vz = i16::from_be_bytes(body[8..10].try_into().unwrap());
                self.push(format!("S12 zombie velocity: ({vx}, {vy}, {vz}) / 8000"));
            }
            0x03 => {} // Periodic world time; not part of the replay's result.
            _ => self.push(format!("S{id:02X} length={}", body.len())),
        }
    }
}

/// A real TCP packet received from the local test server. Keepalive responses
/// must be emitted while observing its asynchronous movement/combat packets.
fn replay_receive(
    socket: &mut TcpStream,
    diagnostics: &mut PacketReplayDiagnostics,
    zombie: Option<i32>,
) -> (u32, Vec<u8>) {
    let wire = read_frame(&mut *socket).unwrap_or_else(|error| {
        panic!(
            "Protocol 5 replay TCP read failed: {error}\n{}",
            diagnostics.summary()
        )
    });
    let mut payload = wire.as_slice();
    let id = read_varint(&mut payload).unwrap_or_else(|error| {
        panic!(
            "Protocol 5 replay invalid packet ID: {error}\n{}",
            diagnostics.summary()
        )
    });
    diagnostics.observe(id, payload, zombie);
    if id == 0 && payload.len() == 4 {
        socket
            .write_all(&frame(0, payload))
            .expect("acknowledge server KeepAlive during packet replay");
    }
    (id, payload.to_vec())
}

fn replay_c04(
    socket: &mut TcpStream,
    feet_y: f64,
    on_ground: bool,
    diagnostics: &mut PacketReplayDiagnostics,
    step: usize,
) {
    let mut data = Vec::with_capacity(33);
    // 1.7.10 C04 is X, feetY, stance, Z, onGround (not the 1.8+ order).
    for value in [0.5, feet_y, feet_y + 1.62, 0.5] {
        data.extend_from_slice(&value.to_be_bytes());
    }
    data.push(u8::from(on_ground));
    socket.write_all(&frame(4, &data)).unwrap();
    diagnostics.push(format!(
        "C04 jump step={step:02} feet_y={feet_y:.9} onGround={on_ground}"
    ));
}

/// Reproduce a short client-predicted 20TPS jump using the anonymized feet-Y
/// trace. Observe the *actual server response*, including any rubber-banding,
/// damage, and the position recovered through a fresh TCP login.
#[test]
fn protocol5_replay_jump_trace_reports_server_position_and_health() {
    let server = NativeServer::start_with_mode(true);
    let (mut client, _, spawn) = server.join("Positioner");
    assert_eq!(spawn, [0.5, 64.0, 0.5]);
    let mut log = PacketReplayDiagnostics::default();
    log.push("EXPECT: no S08 correction, no S06 damage, saved feet Y=64.0".to_owned());

    let feet_y = [
        64.419999986887,
        64.753199980521,
        65.001335979112,
        65.166109260938,
        65.249187078745,
        65.249187078745,
        65.170787077219,
        65.015555072702,
        64.785027703789,
        64.480710876332,
        64.104080378093,
        64.0,
    ];
    for (index, y) in feet_y.into_iter().enumerate() {
        let landed = index + 1 == feet_y.len();
        replay_c04(&mut client, y, landed, &mut log, index + 1);
        thread::sleep(Duration::from_millis(50));
    }

    // A chat response is an ordered barrier: it is processed after the C04
    // packets on this TCP stream. Also record all earlier server packets.
    client.write_all(&frame(1, &mc_string("/list"))).unwrap();
    log.push("C01 /list: wait for server barrier".to_owned());
    let mut barrier_observed = false;
    for _ in 0..MAX_PACKETS {
        let (id, body) = replay_receive(&mut client, &mut log, None);
        if id == 2 && has_utf16(&body, "Online (1)") {
            barrier_observed = true;
            break;
        }
    }
    assert!(barrier_observed, "missing chat barrier:\n{}", log.summary());

    drop(client);
    server.wait_idle();
    let (rejoined, _, saved) = server.join("Positioner");
    log.push(format!(
        "RELOGIN saved feet=({:.5}, {:.9}, {:.5})",
        saved[0], saved[1], saved[2]
    ));
    eprintln!("PROTOCOL5_JUMP_REPLAY\n{}", log.summary());
    assert!(
        log.corrections.is_empty(),
        "unexpected S08 rubber-banding:\n{}",
        log.summary()
    );
    assert!(
        log.player_health.iter().all(|&hp| hp >= 20.0),
        "normal jump damaged player:\n{}",
        log.summary()
    );
    assert_eq!(
        saved,
        [0.5, 64.0, 0.5],
        "lost jump landing:\n{}",
        log.summary()
    );
    drop(rejoined);
    server.wait_idle();
}

/// Send an authentic Protocol 5 C02 Use Entity attack to the live Rust
/// server, and report all observed S1A/S1C/S12 effects with expected values.
#[test]
fn protocol5_replay_zombie_attack_reports_status_health_velocity() {
    let mut server = NativeServer::start_with_mode(true);
    let (mut client, _, _) = server.join("RustTester");
    let mut log = PacketReplayDiagnostics::default();

    writeln!(
        server.process.stdin.as_mut().unwrap(),
        "/summon Zombie 0.5 65 2.5"
    )
    .unwrap();
    let spawned = until_packet(&mut client, 0x0f, |body| {
        let mut remaining = body;
        read_varint(&mut remaining).is_ok() && remaining.first() == Some(&54)
    });
    let mut remaining = spawned.as_slice();
    let zombie_id = i32::try_from(read_varint(&mut remaining).unwrap()).unwrap();
    log.push("SETUP S0F: spawned synthetic zombie in disposable world".to_owned());

    let mut input = zombie_id.to_be_bytes().to_vec();
    input.push(1);
    client.write_all(&frame(0x02, &input)).unwrap();
    log.push(format!(
        "C02 attack: entity={zombie_id}, action=1; EXPECT S1A=2, S1C HP=19, S12 velocity"
    ));

    for _ in 0..MAX_PACKETS {
        let _ = replay_receive(&mut client, &mut log, Some(zombie_id));
        if log.zombie_hurt && log.zombie_health.contains(&19.0) && log.zombie_velocity {
            break;
        }
    }
    eprintln!("PROTOCOL5_ZOMBIE_REPLAY\n{}", log.summary());
    assert!(
        log.zombie_hurt,
        "missing zombie hurt status:\n{}",
        log.summary()
    );
    assert!(
        log.zombie_health.contains(&19.0),
        "missing 19 HP zombie metadata:\n{}",
        log.summary()
    );
    assert!(
        log.zombie_velocity,
        "missing zombie knockback velocity:\n{}",
        log.summary()
    );
}

#[test]
fn survival_cobweb_fall_resets_fall_damage_like_legacy() {
    // REG-154 / #744: a cobweb (legacy block 30) has no collision, is
    // not a floor, and 窶・exactly like 1.7.10 BlockWeb 窶・a fall that ends
    // inside a web must never accumulate fall damage. The control fall
    // (26 blocks onto bare ground) is lethal in the death/respawn test
    // above; the identical descent that lands INSIDE the web must leave
    // health untouched and produce no correction.
    let server = NativeServer::start_with_mode_and_items(true, &[(36, 30_i16)]);
    let (mut client, _, spawn) = server.join("RustTester");
    assert_eq!(spawn, [0.5, 64.0, 0.5]);

    // Stand clear, then C08-place the seeded cobweb on the grass at
    // (0,63,0) face 1, which fills (0,64,0) 窶・the spawn column.
    send_position(&mut client, 4.5, 64.0, 0.5);
    let mut place = 0i32.to_be_bytes().to_vec();
    place.push(63);
    place.extend_from_slice(&0i32.to_be_bytes());
    place.push(1);
    place.extend_from_slice(&30i16.to_be_bytes());
    place.push(1);
    place.extend_from_slice(&0i16.to_be_bytes());
    place.push(0); // no NBT: single TAG_End byte
    place.extend_from_slice(&[8, 8, 8]);
    client.write_all(&frame(8, &place)).unwrap();
    until_packet(&mut client, 0x23, |p| block_change_is(p, 64, 30));

    // Walk back onto the web (no correction: webs never collide), then
    // descend 26 blocks the way a web-slowed client reports it: a long
    // air claim, a web-sinking claim, then the floor.
    send_position(&mut client, 0.5, 64.0, 0.5);
    send_position(&mut client, 0.5, 90.0, 0.5);
    send_position(&mut client, 0.5, 66.0, 0.5);
    send_position(&mut client, 0.5, 64.2, 0.5); // feet cell (0,64,0): in web
    send_position(&mut client, 0.5, 64.0, 0.5); // lands with the tracker reset

    // Neither a damage/health packet nor a position correction may
    // follow: the web reset the fall distance like 1.7.10 does.
    client
        .set_read_timeout(Some(Duration::from_millis(400)))
        .ok();
    let deadline = Instant::now() + Duration::from_millis(1200);
    while Instant::now() < deadline {
        match read_frame(&mut client) {
            Ok(packet) => {
                let mut raw = packet.as_slice();
                let pid = read_varint(&mut raw).expect("packet id");
                let body = raw.to_vec();
                if pid == 0 && body.len() == 4 {
                    client.write_all(&frame(0, &body)).unwrap();
                }
                assert!(
                    pid != 0x06 || f32::from_be_bytes(body[..4].try_into().unwrap()) >= 20.0,
                    "cobweb landing must not damage the player: {:?}",
                    body
                );
                assert!(pid != 0x08, "web descent must not be corrected: {body:?}");
            }
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock
                    || error.kind() == std::io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(error) => panic!("socket error: {error}"),
        }
    }
    drop(client);
    server.wait_idle();
}

#[test]
fn native_beacon_protocol5_gui_payment_selection_and_reconnect() {
    // Creative covers the server-owned Beacon GUI: window type 7 with one
    // payment slot, the 0x35 action-3 selection update, the level-4-only resistance
    // gate, durable payment/selection sidecar writes and a second session
    // reopening the very same tile. Activation itself is survival-only and
    // is covered by the dedicated survival test below.
    let server = NativeServer::start();
    let (mut alice, _, _) = server.join("RustTester");

    let creative = |slot: i16, id: i16, count: u8| {
        let mut p = slot.to_be_bytes().to_vec();
        p.extend_from_slice(&id.to_be_bytes());
        p.push(count);
        p.extend_from_slice(&0i16.to_be_bytes());
        p.push(0); // no NBT: single TAG_End byte
        frame(0x10, &p)
    };
    let give = |client: &mut TcpStream, slot: i16, id: i16, count: u8| {
        client.write_all(&creative(slot, id, count)).unwrap();
        // Set Slot body: window u8 (0 = player inventory), slot i16, item.
        until_packet(client, 0x2f, move |b| {
            b.len() == 9
                && b[0] == 0
                && b[1..3] == slot.to_be_bytes()
                && b[3..5] == id.to_be_bytes()
        });
    };
    // Place against the top face of (x, against_y, z); the block lands one
    // level above the face.
    let place_at = |client: &mut TcpStream, x: i32, against_y: u8, z: i32, id: i16| {
        let mut p = x.to_be_bytes().to_vec();
        p.push(against_y);
        p.extend_from_slice(&z.to_be_bytes());
        p.push(1);
        p.extend_from_slice(&id.to_be_bytes());
        p.push(1);
        p.extend_from_slice(&0i16.to_be_bytes());
        p.push(0); // no NBT: single TAG_End byte
        p.extend_from_slice(&[8, 8, 8]);
        client.write_all(&frame(8, &p)).unwrap();
        until_packet(client, 0x23, |b| {
            block_change_is(b, against_y + 1, id as u32)
        });
    };

    give(&mut alice, 36, 42, 9);
    give(&mut alice, 37, 138, 1);
    // One complete 3x3 iron layer two cells off the spawn column, beacon on
    // top: the documented bounded pyramid rule yields exactly level 1.
    for x in 1..=3 {
        for z in -1..=1 {
            place_at(&mut alice, x, 63, z, 42);
        }
    }
    // Placement is checked against the held slot: switch to the beacon.
    alice.write_all(&frame(9, &1i16.to_be_bytes())).unwrap();
    place_at(&mut alice, 2, 64, 0, 138);

    let mut open = 2i32.to_be_bytes().to_vec();
    open.push(65);
    open.extend_from_slice(&0i32.to_be_bytes());
    open.push(1);
    open.extend_from_slice(&(-1i16).to_be_bytes());
    open.extend_from_slice(&[8, 8, 8]);
    alice.write_all(&frame(8, &open)).unwrap();
    let opened = until_packet(&mut alice, 0x2d, |p| p.first() == Some(&1));
    assert_open_window_protocol5(&opened, 1, 7, "Beacon", 1);
    let items = until_packet(&mut alice, 0x30, |p| p.starts_with(&[1, 0, 37]));
    assert_eq!(&items[3..5], &(-1i16).to_be_bytes(), "payment starts empty");
    assert_eq!(
        decode_beacon_tile(&until_packet(&mut alice, 0x35, |p| p.len() > 13 && p[10] == 3)),
        (2, 65, 0, 0, 0, 1)
    );
    until_packet(&mut alice, 0x2f, |p| p.starts_with(&[255, 255, 255]));

    let click = |client: &mut TcpStream, window: u8, slot: i16, action: i16, mode: i8| {
        let mut p = vec![window];
        p.extend_from_slice(&slot.to_be_bytes());
        p.push(0); // left click
        p.extend_from_slice(&action.to_be_bytes());
        p.push(mode as u8);
        p.extend_from_slice(&(-1i16).to_be_bytes()); // untrusted claim
        client.write_all(&frame(0x0e, &p)).unwrap();
        until_packet(client, 0x32, |b| {
            b == [window, action.to_be_bytes()[0], action.to_be_bytes()[1], 1]
        });
        let items = until_packet(client, 0x30, |b| b.first() == Some(&window));
        until_packet(client, 0x2f, |b| b.starts_with(&[255, 255, 255]));
        items
    };
    // Diamond in hotbar inventory slot 38 maps to one-slot window slot 30.
    give(&mut alice, 38, 264, 1);
    click(&mut alice, 1, 30, 1, 0);
    let paid = click(&mut alice, 1, 0, 2, 0);
    assert_eq!(
        &paid[3..9],
        &[1, 8, 1, 0, 0, 0],
        "payment slot holds the diamond"
    );

    let stored = server.directory.join("flat.beacons.json");
    await_file(&stored);
    let snapshot: Value = serde_json::from_slice(&fs::read(&stored).unwrap()).unwrap();
    assert_eq!(snapshot["entries"]["2,65,0"]["payment"]["id"], 264);

    // C17 MC|Beacon (Int primary, Int secondary, the window implicit like
    // vanilla) stores the confirmed selection and is answered by the
    // authoritative 0x35 action-3 tile update.
    let mut select = mc_string("MC|Beacon");
    select.extend_from_slice(&8i16.to_be_bytes());
    select.extend_from_slice(&1i32.to_be_bytes()); // Speed
    select.extend_from_slice(&3i32.to_be_bytes()); // Haste
    alice.write_all(&frame(23, &select)).unwrap();
    assert_eq!(
        decode_beacon_tile(&until_packet(&mut alice, 0x35, |p| p.len() > 13 && p[10] == 3)),
        (2, 65, 0, 1, 3, 1)
    );

    // Resistance (9) on a level-1 pyramid is refused and the stored pair is
    // echoed back unchanged on a fresh tile update.
    let mut gated = mc_string("MC|Beacon");
    gated.extend_from_slice(&8i16.to_be_bytes());
    gated.extend_from_slice(&9i32.to_be_bytes());
    gated.extend_from_slice(&0i32.to_be_bytes());
    alice.write_all(&frame(23, &gated)).unwrap();
    assert_eq!(
        decode_beacon_tile(&until_packet(&mut alice, 0x35, |p| p.len() > 13 && p[10] == 3)),
        (2, 65, 0, 1, 3, 1)
    );
    let kept: Value = serde_json::from_slice(&fs::read(&stored).unwrap()).unwrap();
    assert_eq!(kept["entries"]["2,65,0"]["primary"], 1);
    assert_eq!(kept["entries"]["2,65,0"]["secondary"], 3);

    // A second session reopens the same beacon: payment and selection are
    // world state, not session state.
    let (mut bob, _, _) = server.join("TwinAlpha");
    bob.write_all(&frame(8, &open)).unwrap();
    let second = until_packet(&mut bob, 0x2d, |p| p.first() == Some(&1));
    assert_open_window_protocol5(&second, 1, 7, "Beacon", 1);
    let second_items = until_packet(&mut bob, 0x30, |p| p.starts_with(&[1, 0, 37]));
    assert_eq!(&second_items[3..9], &[1, 8, 1, 0, 0, 0]);
    assert_eq!(
        decode_beacon_tile(&until_packet(&mut bob, 0x35, |p| p.len() > 13 && p[10] == 3)),
        (2, 65, 0, 1, 3, 1)
    );

    bob.write_all(&frame(13, &[1])).unwrap();
    alice.write_all(&frame(13, &[1])).unwrap();
    drop(bob);
    drop(alice);
    server.wait_idle();
}

#[test]
fn survival_beacon_activates_once_consuming_payment_and_break_clears_sidecar() {
    // Survival proves the whole loop: pay, select, wait for the 20TPS beacon
    // tick to consume the payment exactly once and grant Speed I (level-1
    // pyramid), then mine the beacon away and prove its sidecar entry is
    // journal-deleted with the block so no orphan record survives.
    let server = NativeServer::start_with_stacks(
        true,
        &[(
            "RustTester",
            vec![
                (36usize, 42i16, 9u8), // iron blocks for one pyramid layer
                (37, 138, 1),          // the beacon itself
                (38, 264, 1),          // one diamond payment
                (39, 285, 1),          // gold pickaxe for the 3.0s break
            ],
        )],
        false,
    );
    let (mut client, _, _) = server.join("RustTester");

    let place_at = |client: &mut TcpStream, x: i32, against_y: u8, z: i32, id: i16| {
        let mut p = x.to_be_bytes().to_vec();
        p.push(against_y);
        p.extend_from_slice(&z.to_be_bytes());
        p.push(1);
        p.extend_from_slice(&id.to_be_bytes());
        p.push(1);
        p.extend_from_slice(&0i16.to_be_bytes());
        p.push(0); // no NBT: single TAG_End byte
        p.extend_from_slice(&[8, 8, 8]);
        client.write_all(&frame(8, &p)).unwrap();
        until_packet(client, 0x23, |b| {
            block_change_is(b, against_y + 1, id as u32)
        });
    };
    for x in 1..=3 {
        for z in -1..=1 {
            place_at(&mut client, x, 63, z, 42);
        }
    }
    // Switch to hotbar slot 37 (the beacon) before its placement.
    client.write_all(&frame(9, &1i16.to_be_bytes())).unwrap();
    place_at(&mut client, 2, 64, 0, 138);

    let mut open = 2i32.to_be_bytes().to_vec();
    open.push(65);
    open.extend_from_slice(&0i32.to_be_bytes());
    open.push(1);
    open.extend_from_slice(&(-1i16).to_be_bytes());
    open.extend_from_slice(&[8, 8, 8]);
    client.write_all(&frame(8, &open)).unwrap();
    let opened = until_packet(&mut client, 0x2d, |p| p.first() == Some(&1));
    assert_open_window_protocol5(&opened, 1, 7, "Beacon", 1);

    let click = |client: &mut TcpStream, window: u8, slot: i16, action: i16, mode: i8| {
        let mut p = vec![window];
        p.extend_from_slice(&slot.to_be_bytes());
        p.push(0); // left click
        p.extend_from_slice(&action.to_be_bytes());
        p.push(mode as u8);
        p.extend_from_slice(&(-1i16).to_be_bytes()); // untrusted claim
        client.write_all(&frame(0x0e, &p)).unwrap();
        until_packet(client, 0x32, |b| {
            b == [window, action.to_be_bytes()[0], action.to_be_bytes()[1], 1]
        });
        until_packet(client, 0x30, |b| b.first() == Some(&window));
        until_packet(client, 0x2f, |b| b.starts_with(&[255, 255, 255]));
    };
    // Diamond in inventory slot 38 maps to one-slot window slot 30.
    click(&mut client, 1, 30, 1, 0);
    click(&mut client, 1, 0, 2, 0);

    let mut select = mc_string("MC|Beacon");
    select.extend_from_slice(&8i16.to_be_bytes());
    select.extend_from_slice(&1i32.to_be_bytes()); // Speed
    select.extend_from_slice(&0i32.to_be_bytes());
    client.write_all(&frame(23, &select)).unwrap();
    assert_eq!(
        decode_beacon_tile(&until_packet(&mut client, 0x35, |p| p.len() > 13 && p[10] == 3)),
        (2, 65, 0, 1, 0, 1)
    );

    // The session beacon tick grants Speed with amplifier level-1 = 0.
    until_packet(&mut client, 0x1d, |b| {
        b.len() == 8 && b[4] == 1 && b[5] == 0
    });

    // The payment is consumed exactly once: the sidecar keeps the selection
    // but drops the item.
    let stored = server.directory.join("flat.beacons.json");
    await_file(&stored);
    let spent_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let spent: Value = serde_json::from_slice(&fs::read(&stored).unwrap()).unwrap();
        let entry = &spent["entries"]["2,65,0"];
        if entry["payment"].is_null() && entry["primary"] == 1 {
            break;
        }
        assert!(
            Instant::now() < spent_deadline,
            "activation must consume the stored payment: {spent}"
        );
        thread::sleep(Duration::from_millis(50));
    }

    // Mining the beacon (gold pickaxe on the documented 3.0 hardness rule)
    // journal-deletes the tile together with the world edit.
    client.write_all(&frame(9, &3i16.to_be_bytes())).unwrap();
    let mut dig = vec![0u8];
    dig.extend_from_slice(&2i32.to_be_bytes());
    dig.push(65);
    dig.extend_from_slice(&0i32.to_be_bytes());
    dig.push(1);
    let mut finish = dig.clone();
    finish[0] = 2;
    client.write_all(&frame(7, &dig)).unwrap();
    thread::sleep(Duration::from_millis(1300));
    client.write_all(&frame(7, &finish)).unwrap();
    until_packet(&mut client, 0x23, |b| {
        b.len() == 11 && b[4] == 65 && b[9] == 0
    });
    let cleared_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let saved: Value = serde_json::from_slice(&fs::read(&stored).unwrap()).unwrap();
        if saved["entries"].as_object().unwrap().is_empty() {
            break;
        }
        assert!(
            Instant::now() < cleared_deadline,
            "breaking the beacon must delete its sidecar entry: {saved}"
        );
        thread::sleep(Duration::from_millis(50));
    }

    client.write_all(&frame(13, &[1])).unwrap();
    drop(client);
    server.wait_idle();
}

/// Does the frame body contain the given text as UTF-16BE units (1.7.10 wire strings)?
// ==== A1/A3: command block (block 137) permission boundaries =================================
// This server grants operator authority only to a Mojang-session-verified UUID
// (online mode), and the online login path fail-closes without a session
// server, so no raw TCP client here can be an operator (same documented
// constraint as audit1318_spawn_protection_square.rs). The op-2 happy path
// (creative GUI open, MC|AdvCdm save, redstone execution) is pinned in the
// unit/world suites (src/command_blocks.rs, src/world.rs and game_rules);
// here it is NOT_RUN. Raw TCP CAN prove the security boundary: an offline
// username must never place a command block or persist a command into one.

#[test]
fn next_a13_offline_player_cannot_place_a_command_block() {
    // Slot 36 is hotbar index 0, the held slot of the seeded inventory.
    let server = NativeServer::start_with_mode_and_items(false, &[(36, 137)]);
    let (mut socket, _, position) = server.join("RustTester");
    let x = position[0].floor() as i32 + 3;
    let y = position[1].floor() as i32 - 1;
    let z = position[2].floor() as i32;
    let mut place = Vec::new();
    place.extend_from_slice(&x.to_be_bytes());
    place.push(y as u8);
    place.extend_from_slice(&z.to_be_bytes());
    place.push(1); // face: top of the clicked block
                   // The held-item snapshot is untrusted but must be a valid envelope.
    place.extend_from_slice(&137i16.to_be_bytes());
    place.push(1); // count
    place.extend_from_slice(&0i16.to_be_bytes()); // damage
    place.push(0); // NBT: single TAG_End byte
    place.extend_from_slice(&[8, 8, 8]); // cursor
    socket.write_all(&frame(8, &place)).unwrap();
    until_packet(&mut socket, 2, |b| {
        has_utf16(b, "permission to place a command block")
    });
    // The server answers with the authoritative unchanged cell, never 137.
    until_packet(&mut socket, 0x23, |b| {
        b.len() >= 11
            && i32::from_be_bytes(b[..4].try_into().unwrap()) == x
            && b[4] == (y + 1) as u8
            && i32::from_be_bytes(b[5..9].try_into().unwrap()) == z
            && !block_change_is(b, (y + 1) as u8, 137)
    });
    drop(socket);
    server.wait_idle();
    assert!(
        !server.directory.join("flat.command-blocks.json").exists(),
        "a refused placement must never create command block storage"
    );
}

#[test]
fn next_a13_offline_player_cannot_save_a_command_block() {
    let server = NativeServer::start();
    let (mut socket, _, position) = server.join("RustTester");
    // A perfectly well-formed MC|AdvCdm save (mode 0 block + PacketBuffer
    // string + TrackOutput byte) still requires verified operator level >= 2.
    let x = position[0].floor() as i32;
    let y = position[1].floor() as i32;
    let z = position[2].floor() as i32;
    let command = "time set 6000";
    let mut payload = vec![0u8];
    payload.extend_from_slice(&x.to_be_bytes());
    payload.extend_from_slice(&y.to_be_bytes());
    payload.extend_from_slice(&z.to_be_bytes());
    payload.extend_from_slice(&(command.len() as u16).to_be_bytes());
    payload.extend_from_slice(command.as_bytes());
    payload.push(1);
    let mut body = mc_string("MC|AdvCdm");
    body.extend_from_slice(&(payload.len() as i16).to_be_bytes());
    body.extend_from_slice(&payload);
    socket.write_all(&frame(23, &body)).unwrap();
    until_packet(&mut socket, 2, |b| {
        has_utf16(b, "permission to edit this command block")
    });
    // The refusal must not disturb the session: chat still round-trips.
    socket
        .write_all(&frame(1, &mc_string("A13STILLALIVE")))
        .unwrap();
    until_packet(&mut socket, 2, |b| has_utf16(b, "A13STILLALIVE"));
    drop(socket);
    server.wait_idle();
    assert!(
        !server.directory.join("flat.command-blocks.json").exists(),
        "a refused MC|AdvCdm save must never create command block storage"
    );
}

#[test]
fn native_1710_toggledownfall_and_thunder_lightning_bolt() {
    let mut server = NativeServer::start_with_fixture(false, &[], false, |directory| {
        // Seed an IRW3 Overworld so natural_seed() enables deterministic storm strikes.
        let mut world = b"IRW3".to_vec();
        world.extend_from_slice(&42u64.to_be_bytes());
        world.extend_from_slice(&0u32.to_be_bytes());
        fs::write(directory.join("flat.irw"), world).unwrap();
    });
    let (mut client, _, _) = server.join("RustTester");
    let console = |server: &mut NativeServer, command: &str| {
        let stdin = server.process.stdin.as_mut().unwrap();
        stdin.write_all(command.as_bytes()).unwrap();
        stdin.flush().unwrap();
    };
    console(&mut server, "/weather thunder\n");
    until_packet(&mut client, 0x2b, |b| b == [8, 0x3f, 0x80, 0, 0]);
    until_packet(&mut client, 0x2c, |b| {
        // 0x2C Spawn Global Entity: Int id (negative range) + Byte type 1
        // + the x/y/z triple at 1/32 block (x/z are cell centres so they
        // are congruent to 16, y is an integer surface height so 0).
        let coord = |i: usize| i32::from_be_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        b.len() == 17
            && b[4] == 1
            && coord(0) < 0
            && coord(5).rem_euclid(32) == 16
            && coord(9).rem_euclid(32) == 0
            && coord(13).rem_euclid(32) == 16
    });
    console(&mut server, "/toggledownfall\n");
    until_packet(&mut client, 0x2b, |b| b == [2, 0, 0, 0, 0]);
    console(&mut server, "/toggledownfall\n");
    until_packet(&mut client, 0x2b, |b| b == [1, 0, 0, 0, 0]);
    drop(client);
    server.wait_idle();
}

fn has_utf16(body: &[u8], marker: &str) -> bool {
    let needle: Vec<u8> = marker.encode_utf16().flat_map(u16::to_be_bytes).collect();
    body.windows(needle.len()).any(|w| w == needle)
}
