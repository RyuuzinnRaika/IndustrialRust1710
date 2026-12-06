//! ADD-035 / #459: a double chest's merged window order must not
//! depend on which half was placed first or which half is clicked:
//! halves are normalized by coordinate. Reversed build order,
//! deposits into both halves, and a disconnect/reconnect must
//! leave both halves' contents and counts exactly as deposited,
//! in the window and in the persisted per-half store.
//!
//! A separate Survival test mines each populated half in turn and verifies
//! that just that half's contents and one chest drop are produced, while
//! the survivor keeps its local slot through reconnect and clean shutdown.
//!
//! Real-client verification with an unmodified 1.7.10 client: NOT_RUN.

use serde_json::Value;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn varint(value: i32) -> Vec<u8> {
    let mut out = Vec::new();
    let mut v = value as u32;
    loop {
        let mut byte = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if v == 0 {
            return out;
        }
    }
}

fn mc_string(text: &str) -> Vec<u8> {
    let mut out = varint(text.len() as i32);
    out.extend_from_slice(text.as_bytes());
    out
}

fn frame(id: i32, payload: &[u8]) -> Vec<u8> {
    let mut body = varint(id);
    body.extend_from_slice(payload);
    let mut out = varint(body.len() as i32);
    out.extend_from_slice(&body);
    out
}

fn read_varint(data: &[u8]) -> Option<(i32, usize)> {
    let mut value: i64 = 0;
    let mut shift = 0;
    for (i, &byte) in data.iter().enumerate() {
        value |= ((byte & 0x7f) as i64) << shift;
        if byte & 0x80 == 0 {
            return Some((value as i32, i + 1));
        }
        shift += 7;
        if shift > 35 {
            return None;
        }
    }
    None
}

fn try_parse_frame(data: &[u8]) -> Option<(i32, Vec<u8>, usize)> {
    let (len, n1) = read_varint(data)?;
    if len < 0 || data.len() < n1 + len as usize {
        return None;
    }
    let body = &data[n1..n1 + len as usize];
    let (id, n2) = read_varint(body)?;
    Some((id, body[n2..].to_vec(), n1 + len as usize))
}

struct Client {
    stream: TcpStream,
    buffer: Vec<u8>,
    backlog: Vec<(i32, Vec<u8>)>,
    awaiting_login: bool,
}

impl Client {
    #[track_caller]
    fn connect(port: u16) -> Client {
        let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        Client {
            stream,
            buffer: Vec::new(),
            backlog: Vec::new(),
            awaiting_login: false,
        }
    }

    #[track_caller]
    fn send(&mut self, bytes: &[u8]) {
        self.stream.write_all(bytes).unwrap();
    }

    #[track_caller]
    fn poll(&mut self) {
        let mut chunk = [0u8; 65536];
        match self.stream.read(&mut chunk) {
            Ok(0) => panic!(
                "server closed test connection (awaiting_login={}, buffered_bytes={})",
                self.awaiting_login,
                self.buffer.len()
            ),
            Ok(n) => self.buffer.extend_from_slice(&chunk[..n]),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) => {}
            Err(error) => panic!("reading test connection failed: {error}"),
        }
        loop {
            match try_parse_frame(&self.buffer) {
                Some((id, payload, used)) => {
                    self.buffer.drain(..used);
                    if self.awaiting_login {
                        match id {
                            0x00 => panic!("LoginDisconnect: {}", packet_string(&payload)),
                            0x02 => self.awaiting_login = false,
                            _ => {}
                        }
                    } else if id == 0x40 {
                        panic!("PlayDisconnect: {}", packet_string(&payload));
                    }
                    if id == 0x00 && payload.len() == 4 {
                        // KeepAlive echo.
                        let echo = frame(0x00, &payload);
                        self.stream.write_all(&echo).unwrap();
                    }
                    self.backlog.push((id, payload));
                }
                None => return,
            }
        }
    }

    /// Wait for a packet matching `pred`, consuming the backlog.
    #[track_caller]
    fn until(
        &mut self,
        timeout: Duration,
        mut pred: impl FnMut(i32, &[u8]) -> bool,
    ) -> Option<Vec<u8>> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(pos) = self
                .backlog
                .iter()
                .position(|(id, payload)| pred(*id, payload))
            {
                return Some(self.backlog.remove(pos).1);
            }
            if Instant::now() >= deadline {
                return None;
            }
            self.poll();
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn collect(&mut self, dur: Duration) {
        let deadline = Instant::now() + dur;
        while Instant::now() < deadline {
            self.poll();
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

fn be_f64(data: &[u8], at: usize) -> f64 {
    f64::from_be_bytes(data[at..at + 8].try_into().unwrap())
}

fn packet_string(payload: &[u8]) -> &str {
    let (length, prefix) = read_varint(payload).expect("packet must contain a string length");
    let length = usize::try_from(length).expect("packet string length must be nonnegative");
    assert_eq!(payload.len() - prefix, length, "packet string length");
    std::str::from_utf8(&payload[prefix..]).expect("packet string must be UTF-8")
}

struct TestServer {
    child: Child,
    directory: std::path::PathBuf,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
        if std::thread::panicking() {
            eprintln!(
                "retaining failed ADD-035 fixture and server-stderr.log: {}",
                self.directory.display()
            );
        } else {
            let _ = std::fs::remove_dir_all(&self.directory);
        }
    }
}

fn spawn_server(
    tag: &str,
    prepare: impl FnOnce(&std::path::Path),
    survival: bool,
) -> (TestServer, std::path::PathBuf, u16) {
    let dir = std::env::temp_dir().join(format!("ir1710-add035-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("whitelist.json"), r#"[{"name":"Keeper035"}]"#).unwrap();
    prepare(&dir);
    let log = dir.join("server-stdout.log");
    let stdout = std::fs::File::create(&log).unwrap();
    let stderr = std::fs::File::create(dir.join("server-stderr.log")).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_vanilla-server"));
    command
        .args(["--bind", "127.0.0.1:0", "--world"])
        .arg(dir.join("flat.irw"))
        .arg("--whitelist")
        .arg(dir.join("whitelist.json"))
        .stdin(Stdio::piped())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr));
    if survival {
        command.args(["--survival", "--spawn-protection", "0"]);
    }
    let mut server = TestServer {
        child: command.spawn().unwrap(),
        directory: dir.clone(),
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let output = std::fs::read_to_string(&log).unwrap();
        if let Some(port) = output.lines().find_map(|line| {
            line.strip_prefix("IndustrialRust1710: listening on 127.0.0.1:")?
                .split_once(' ')?
                .0
                .parse::<u16>()
                .ok()
                .filter(|&port| port != 0)
        }) {
            return (server, dir, port);
        }
        assert!(
            server.child.try_wait().unwrap().is_none() && Instant::now() < deadline,
            "server did not report the bound port: {output}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

impl TestServer {
    fn stop(&mut self) {
        self.child
            .stdin
            .take()
            .unwrap()
            .write_all(b"/stop\n")
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "server must stop cleanly: {status}");
                return;
            }
            assert!(Instant::now() < deadline, "server did not stop in time");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn handshake(port: u16, next_state: i32) -> Vec<u8> {
    let mut handshake = varint(5);
    handshake.extend_from_slice(&mc_string("127.0.0.1"));
    handshake.extend_from_slice(&port.to_be_bytes());
    handshake.extend_from_slice(&varint(next_state));
    frame(0, &handshake)
}

#[track_caller]
fn login(port: u16, name: &str) -> Client {
    let mut client = Client::connect(port);
    client.awaiting_login = true;
    client.send(&handshake(port, 2));
    client.send(&frame(0, &mc_string(name)));
    client
}

fn online_players(port: u16) -> u64 {
    let mut status = Client::connect(port);
    status.send(&handshake(port, 1));
    status.send(&frame(0, &[]));
    let response = status
        .until(Duration::from_secs(5), |id, _| id == 0)
        .expect("status must return population");
    let status_json: Value = serde_json::from_str(packet_string(&response)).unwrap();
    let online = status_json["players"]["online"]
        .as_u64()
        .expect("status must report a nonnegative player count");
    // Complete the Status exchange, rather than leaving a probe waiting for
    // Ping or TCP EOF while the next login needs a pending-connection slot.
    let token = 35i64.to_be_bytes();
    status.send(&frame(1, &token));
    status
        .until(Duration::from_secs(5), |id, payload| {
            id == 1 && payload == token
        })
        .expect("status Ping must echo its token");
    online
}

fn wait_logged_out(port: u16) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if online_players(port) == 0 {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "previous player admission was not released"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Join and return (client, spawn position).
#[track_caller]
fn join(port: u16, name: &str) -> (Client, (f64, f64, f64)) {
    let mut client = login(port, name);
    let pos = client
        .until(Duration::from_secs(10), |id, _| id == 0x08)
        .expect("join must deliver Position & Look");
    client.collect(Duration::from_millis(500));
    (client, (be_f64(&pos, 0), be_f64(&pos, 8), be_f64(&pos, 16)))
}

fn creative_set(client: &mut Client, slot: i16, id: i16, count: u8) {
    let mut p = slot.to_be_bytes().to_vec();
    p.extend_from_slice(&id.to_be_bytes());
    p.push(count);
    p.extend_from_slice(&0i16.to_be_bytes());
    p.extend_from_slice(&(-1i16).to_be_bytes());
    client.send(&frame(0x10, &p));
    let want = [0u8, (slot >> 8) as u8, slot as u8];
    client
        .until(Duration::from_secs(5), |id, payload| {
            id == 0x2f && payload.starts_with(&want)
        })
        .expect("creative set must be confirmed by Set Slot");
}

fn use_block(client: &mut Client, x: i32, y: u8, z: i32, item: Option<(i16, u8)>) {
    let mut p = x.to_be_bytes().to_vec();
    p.push(y);
    p.extend_from_slice(&z.to_be_bytes());
    p.push(1); // top face
    match item {
        Some((id, count)) => {
            p.extend_from_slice(&id.to_be_bytes());
            p.push(count);
            p.extend_from_slice(&0i16.to_be_bytes());
            p.extend_from_slice(&(-1i16).to_be_bytes());
        }
        None => p.extend_from_slice(&(-1i16).to_be_bytes()),
    }
    p.extend_from_slice(&[8, 8, 8]);
    client.send(&frame(0x08, &p));
}

/// Window click; returns the Window Items payload that follows.
fn click(client: &mut Client, window: u8, slot: i16, action: i16) -> Vec<u8> {
    let mut p = vec![window];
    p.extend_from_slice(&slot.to_be_bytes());
    p.push(0); // left button
    p.extend_from_slice(&action.to_be_bytes());
    p.push(0); // mode: normal click
    p.extend_from_slice(&(-1i16).to_be_bytes());
    client.send(&frame(0x0e, &p));
    let want = [window, action.to_be_bytes()[0], action.to_be_bytes()[1], 1];
    client
        .until(Duration::from_secs(5), |id, payload| {
            id == 0x32 && payload == want
        })
        .expect("click must be confirmed as accepted");
    client
        .until(Duration::from_secs(5), |id, payload| {
            id == 0x30 && payload.first() == Some(&window)
        })
        .expect("click must be followed by Window Items")
}

fn parse_window_slots(payload: &[u8]) -> Vec<(i16, u8)> {
    let mut slots = Vec::new();
    if payload.len() < 3 {
        return slots;
    }
    let count = i16::from_be_bytes([payload[1], payload[2]]) as usize;
    let mut at = 3;
    for _ in 0..count {
        if at + 2 > payload.len() {
            break;
        }
        let id = i16::from_be_bytes([payload[at], payload[at + 1]]);
        at += 2;
        if id == -1 {
            slots.push((-1, 0));
            continue;
        }
        if at + 3 > payload.len() {
            break;
        }
        let n = payload[at];
        at += 3; // count + damage
        if at + 2 > payload.len() {
            break;
        }
        let nbt = i16::from_be_bytes([payload[at], payload[at + 1]]);
        at += 2;
        if nbt > 0 {
            at += nbt as usize;
        }
        slots.push((id, n));
    }
    slots
}

fn close_window(client: &mut Client, window: u8) {
    client.send(&frame(0x0d, &[window]));
}

#[test]
fn add035_double_chest_order_survives_reconnect() {
    let (mut server, dir, port) = spawn_server("double-chest", |_| {}, false);
    let (mut client, spawn) = join(port, "Keeper035");
    let gx = spawn.0.floor() as i32;
    let gz = spawn.2.floor() as i32;

    // Reversed build order: EAST half first, then WEST half. The pair sits
    // two cells off the spawn column: #1351 rejects a solid block inside
    // the placer's own cell (vanilla self-overlap).
    creative_set(&mut client, 36, 54, 2);
    use_block(&mut client, gx + 3, 63, gz, Some((54, 1)));
    client
        .until(Duration::from_secs(5), |id, payload| {
            id == 0x23 && payload.len() >= 11 && payload[9] == 54
        })
        .expect("east chest half must be placed");
    use_block(&mut client, gx + 2, 63, gz, Some((54, 1)));
    client
        .until(Duration::from_secs(5), |id, payload| {
            id == 0x23 && payload.len() >= 11 && payload[9] == 54
        })
        .expect("west chest half must be placed");

    // Open via the WEST half: the merged window must have 54 chest
    // slots (90 with the player section).
    use_block(&mut client, gx + 2, 64, gz, None);
    client
        .until(Duration::from_secs(5), |id, payload| {
            id == 0x2d && payload.first() == Some(&1)
        })
        .expect("double chest must open window 1");
    let items = client
        .until(Duration::from_secs(5), |id, payload| {
            id == 0x30 && payload.first() == Some(&1)
        })
        .expect("double chest window items");
    assert_eq!(parse_window_slots(&items).len(), 90);

    // Deposit cobble x10 into window slot 0 (first normalized half)
    // and stone x7 into window slot 27 (second half).
    creative_set(&mut client, 37, 4, 10);
    let _ = click(&mut client, 1, 82, 1);
    let _ = click(&mut client, 1, 0, 2);
    creative_set(&mut client, 38, 1, 7);
    let _ = click(&mut client, 1, 83, 3);
    client.backlog.clear();
    let items = click(&mut client, 1, 27, 4);
    let slots = parse_window_slots(&items);
    assert_eq!(slots[0], (4, 10), "first half holds the cobble");
    assert_eq!(slots[27], (1, 7), "second half holds the stone");
    close_window(&mut client, 1);
    drop(client);
    // Dropping TCP begins asynchronous player saves and Hub cleanup. Wait
    // for the prior admission to leave before reusing the same identity.
    wait_logged_out(port);

    // Reconnect and open via the EAST half: same order, same counts.
    let (mut client2, _) = join(port, "Keeper035");
    use_block(&mut client2, gx + 3, 64, gz, None);
    client2
        .until(Duration::from_secs(5), |id, payload| {
            id == 0x2d && payload.first() == Some(&1)
        })
        .expect("double chest must reopen after reconnect");
    let items = client2
        .until(Duration::from_secs(5), |id, payload| {
            id == 0x30 && payload.first() == Some(&1)
        })
        .expect("reopened window items");
    let slots = parse_window_slots(&items);
    assert_eq!(slots.len(), 90);
    assert_eq!(slots[0], (4, 10), "order is stable across reconnect");
    assert_eq!(slots[27], (1, 7));
    close_window(&mut client2, 1);
    drop(client2);

    // Each half persists its normalized share independently: after a
    // clean stop, the chest store must key the cobble under the west
    // half's coordinates and the stone under the east half's.
    server.stop();
    let store: Value =
        serde_json::from_slice(&std::fs::read(dir.join("flat.chests.json")).unwrap()).unwrap();
    let west = &store["entries"][&format!("{},64,{gz}", gx + 2)];
    let east = &store["entries"][&format!("{},64,{gz}", gx + 3)];
    assert_eq!(west[0]["id"].as_i64(), Some(4));
    assert_eq!(west[0]["count"].as_i64(), Some(10));
    assert_eq!(east[0]["id"].as_i64(), Some(1));
    assert_eq!(east[0]["count"].as_i64(), Some(7));
}

fn json_read(path: &std::path::Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

#[test]
fn add035_breaking_either_populated_half_keeps_the_other_local_slots_and_exact_drops() {
    use serde_json::json;
    // Mine from the default spawn, outside pickup range but within reach.
    let halves = [(3i32, 64u8, 0i32), (4, 64, 0)];
    let names = ["3,64,0", "4,64,0"];
    let contents = [(4i16, 10u8), (1, 7)];
    let slot = 8;
    let stacks = contents.map(|(id, count)| json!({"id": id, "count": count, "damage": 0}));
    let rows = stacks.map(|stack| {
        let mut row = vec![Value::Null; 27];
        row[slot] = stack;
        row
    });

    for broken in 0..2 {
        let survived = 1 - broken;
        let (mut server, dir, port) = spawn_server(
            if broken == 0 {
                "mine-west"
            } else {
                "mine-east"
            },
            |dir| {
                let mut world = b"IRW1".to_vec();
                world.extend_from_slice(&2u32.to_be_bytes());
                for (x, y, z) in halves {
                    world.extend_from_slice(&x.to_be_bytes());
                    world.push(y);
                    world.extend_from_slice(&z.to_be_bytes());
                    world.extend_from_slice(&((54u16 << 4) | 2).to_be_bytes());
                }
                std::fs::write(dir.join("flat.irw"), world).unwrap();
                std::fs::write(
                    dir.join("flat.chests.json"),
                    json!({"version": 1, "entries": { (names[0]): rows[0], (names[1]): rows[1] }})
                        .to_string(),
                )
                .unwrap();
                let mut inventory = vec![Value::Null; 45];
                inventory[36] = json!({"id": 279, "count": 1, "damage": 0});
                std::fs::create_dir(dir.join("players")).unwrap();
                std::fs::write(
                    dir.join("players/keeper035.survival.inventory.json"),
                    json!({"version": 1, "selected": 0, "slots": inventory}).to_string(),
                )
                .unwrap();
            },
            true,
        );

        let (x, y, z) = halves[broken];
        let (mut client, spawn) = join(port, "Keeper035");
        assert_eq!(spawn.0, 0.5);
        use_block(&mut client, x, y, z, None);
        let items = client
            .until(Duration::from_secs(5), |id, p| {
                id == 0x30 && p.first() == Some(&1)
            })
            .expect("populated double chest must open");
        let merged = parse_window_slots(&items);
        assert_eq!(merged.len(), 90);
        assert_eq!(merged[slot], contents[0]);
        assert_eq!(merged[27 + slot], contents[1]);
        close_window(&mut client, 1);

        let mut dig = vec![0u8];
        dig.extend_from_slice(&x.to_be_bytes());
        dig.push(y);
        dig.extend_from_slice(&z.to_be_bytes());
        dig.push(1);
        client.send(&frame(0x07, &dig));
        client.collect(Duration::from_millis(1550));
        dig[0] = 2;
        client.send(&frame(0x07, &dig));
        client
            .until(Duration::from_secs(5), |id, p| {
                id == 0x23 && p.len() == 11 && p[..9] == dig[1..10] && p[9] == 0
            })
            .expect("normal Survival mining must remove the selected half");

        let drop_path = dir.join("flat.drops.json");
        let ground = json_read(&drop_path);
        let entities = ground["entries"].as_object().unwrap();
        let mut sums = std::collections::BTreeMap::new();
        for e in entities.values() {
            assert_eq!(e["stack"]["damage"], 0);
            let id = e["stack"]["id"].as_i64().unwrap();
            *sums.entry(id).or_insert(0) += e["stack"]["count"].as_u64().unwrap();
        }
        assert_eq!(
            sums,
            [
                (54, 1),
                (i64::from(contents[broken].0), u64::from(contents[broken].1))
            ]
            .into()
        );
        drop(client);
        wait_logged_out(port);
        let (mut client, _) = join(port, "Keeper035");
        let (x, y, z) = halves[survived];
        use_block(&mut client, x, y, z, None);
        let items = client
            .until(Duration::from_secs(5), |id, p| {
                id == 0x30 && p.first() == Some(&1)
            })
            .expect("surviving half must reopen as a single chest");
        let items = parse_window_slots(&items);
        assert_eq!(items.len(), 63);
        let mut expected = vec![(-1, 0); 27];
        expected[slot] = contents[survived];
        assert_eq!(items[..27], expected);
        close_window(&mut client, 1);
        drop(client);
        server.stop();

        let after = json_read(&drop_path);
        let after = after["entries"].as_object().unwrap();
        assert!(entities.keys().eq(after.keys()), "drop identities changed");
        for (id, before) in entities {
            assert_eq!(after[id]["stack"], before["stack"]);
        }
        let chests = json_read(&dir.join("flat.chests.json"));
        assert_eq!(
            chests["entries"],
            json!({ (names[survived]): rows[survived] })
        );
        // The removed coordinate is ordinary default air and need not
        // occupy a record in the edit-only IRW1 save.
        let bytes = std::fs::read(dir.join("flat.irw")).unwrap();
        assert_eq!(&bytes[..4], b"IRW1");
        let count = u32::from_be_bytes(bytes[4..8].try_into().unwrap()) as usize;
        assert_eq!(bytes.len(), 8 + count * 11);
        let mut blocks = [0; 2];
        for edit in bytes[8..].chunks_exact(11) {
            let at = (
                i32::from_be_bytes(edit[..4].try_into().unwrap()),
                edit[4],
                i32::from_be_bytes(edit[5..9].try_into().unwrap()),
            );
            if let Some(idx) = halves.iter().position(|p| *p == at) {
                blocks[idx] = u16::from_be_bytes(edit[9..11].try_into().unwrap()) >> 4;
            }
        }
        assert_eq!((blocks[broken], blocks[survived]), (0, 54));
    }
}
