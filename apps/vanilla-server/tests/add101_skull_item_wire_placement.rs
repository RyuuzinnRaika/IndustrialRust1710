//! ADD-101 / #573: wire regression — the skull *item* (id 397) must place
//! the Skull *block* (id 144) and carry the held damage as SkullType.
//!
//! The protocol-5 acceptance matrix caught that the item->block placement
//! table had no 397 entry, so a real client right-clicking with any head
//! item placed nothing (the Block Change resync reported air) even though
//! the decoration store and tile packet were correct. This test drives the
//! full S08 path: creative give 397:2, use the block, and require both the
//! 0x23 placement at block id 144 and the 0x35 tile sync with SkullType 2.
//!
//! Real-client verification with an unmodified 1.7.10 client: NOT_RUN.

use std::io::{Read, Write};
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
    let mut out = Vec::new();
    legacy_protocol::write_string(text, &mut out).unwrap();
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
}

impl Client {
    fn connect(port: u16) -> Client {
        let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        Client {
            stream,
            buffer: Vec::new(),
            backlog: Vec::new(),
        }
    }

    fn send(&mut self, bytes: &[u8]) {
        self.stream.write_all(bytes).unwrap();
    }

    fn poll(&mut self) {
        let mut chunk = [0u8; 65536];
        match self.stream.read(&mut chunk) {
            Ok(n) if n > 0 => self.buffer.extend_from_slice(&chunk[..n]),
            _ => {}
        }
        loop {
            match try_parse_frame(&self.buffer) {
                Some((id, payload, used)) => {
                    self.buffer.drain(..used);
                    if id == 0x00 && payload.len() == 4 {
                        let echo = frame(0x00, &payload);
                        let _ = self.stream.write_all(&echo);
                    }
                    self.backlog.push((id, payload));
                }
                None => return,
            }
        }
    }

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

/// RAII guard so a panicking test still terminates its server child and
/// releases the executable handle; Drop is a no-op once stop() ran.
struct ServerGuard(Option<Child>);

impl ServerGuard {
    fn child(&mut self) -> &mut Child {
        self.0.as_mut().expect("server child already stopped")
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for ServerGuard {
    fn drop(&mut self) {
        self.stop();
    }
}

fn start_server(dir: &std::path::Path, port: u16) -> Child {
    let stderr = std::fs::File::create(dir.join("server-stderr.log")).unwrap();
    Command::new(env!("CARGO_BIN_EXE_vanilla-server"))
        .args(["--bind", &format!("127.0.0.1:{port}"), "--world"])
        .arg(dir.join("flat.irw"))
        .arg("--whitelist")
        .arg(dir.join("whitelist.json"))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr))
        .spawn()
        .unwrap()
}

fn spawn_server(tag: &str) -> (ServerGuard, std::path::PathBuf, u16) {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let dir = std::env::temp_dir().join(format!("ir1710-add101-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("whitelist.json"), r#"[{"name":"Skull101"}]"#).unwrap();
    (ServerGuard(Some(start_server(&dir, port))), dir, port)
}

fn wait_port(port: u16) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("server did not open port {port}");
}

fn join(port: u16, name: &str) -> (Client, (f64, f64, f64)) {
    let mut client = Client::connect(port);
    let mut handshake = varint(5);
    handshake.extend_from_slice(&mc_string("127.0.0.1"));
    handshake.extend_from_slice(&port.to_be_bytes());
    handshake.extend_from_slice(&varint(2));
    client.send(&frame(0, &handshake));
    client.send(&frame(0, &mc_string(name)));
    let pos = client
        .until(Duration::from_secs(10), |id, _| id == 0x08)
        .expect("join must deliver Position & Look");
    client.collect(Duration::from_millis(500));
    (client, (be_f64(&pos, 0), be_f64(&pos, 8), be_f64(&pos, 16)))
}

fn be_f64(data: &[u8], at: usize) -> f64 {
    f64::from_be_bytes(data[at..at + 8].try_into().unwrap())
}

/// True when a full-window 0x30 payload carries at least one stack of
/// the given item id. The server's window encoding is id i16, then for a
/// present stack count u8, damage i16 and raw (uncompressed) NBT ending
/// in TAG_End.
fn window_has(payload: &[u8], want: i16) -> bool {
    if payload.len() < 2 {
        return false;
    }
    let count = i16::from_be_bytes(payload[0..2].try_into().unwrap()) as usize;
    let mut o = 2;
    for _ in 0..count {
        if o + 2 > payload.len() {
            return false;
        }
        let eid = i16::from_be_bytes(payload[o..o + 2].try_into().unwrap());
        o += 2;
        if eid == want {
            return true;
        }
        if eid != 0 {
            o += 3; // count u8 + damage i16
            while o < payload.len() && payload[o] != 0 {
                o += 1;
            }
            o += 1; // TAG_End
        }
    }
    false
}

fn creative_give(client: &mut Client, slot: i16, id: i16, damage: i16) {
    let mut p = slot.to_be_bytes().to_vec();
    p.extend_from_slice(&id.to_be_bytes());
    p.push(1);
    p.extend_from_slice(&damage.to_be_bytes());
    p.push(0); // no NBT: single TAG_End byte
               // A rejection from the server arrives as a full window resync (0x30)
               // that never carries the requested item — fail fast with that reason
               // instead of waiting out the deadline on a silent stream.
    client.backlog.retain(|(id, _)| *id != 0x30);
    client.send(&frame(0x10, &p));
    let want = [0u8, (slot >> 8) as u8, slot as u8];
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(pos) = client
            .backlog
            .iter()
            .position(|(id, payload)| *id == 0x2f && payload.starts_with(&want))
        {
            client.backlog.remove(pos);
            return;
        }
        if client
            .backlog
            .iter()
            .any(|(pid, payload)| *pid == 0x30 && !window_has(payload, id))
        {
            panic!("server rejected creative give {id}:{damage} with a window resync");
        }
        if Instant::now() >= deadline {
            let mut seen = String::new();
            for (pid, payload) in client.backlog.iter().rev().take(25) {
                let head: String = payload.iter().take(6).map(|b| format!("{b:02x}")).collect();
                seen.push_str(&format!(" {pid:#04x}[{head}]"));
            }
            let buffered = client.buffer.len();
            panic!(
                "creative give must be confirmed by Set Slot; backlog({}):{seen} buffer_tail:{buffered}",
                client.backlog.len()
            );
        }
        client.poll();
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn place_on_top(client: &mut Client, x: i32, y: u8, z: i32, id: i16, damage: i16) {
    let mut p = x.to_be_bytes().to_vec();
    p.push(y);
    p.extend_from_slice(&z.to_be_bytes());
    p.push(1); // top face
    p.extend_from_slice(&id.to_be_bytes());
    p.push(1);
    p.extend_from_slice(&damage.to_be_bytes());
    p.push(0); // no NBT
    p.extend_from_slice(&[8, 8, 8]);
    client.send(&frame(0x08, &p));
}

fn block_change_at(client: &mut Client, x: i32, y: u8, z: i32) -> i32 {
    let payload = client
        .until(Duration::from_secs(5), |id, payload| {
            if id != 0x23 || payload.len() < 11 {
                return false;
            }
            let bx = i32::from_be_bytes(payload[0..4].try_into().unwrap());
            let by = payload[4];
            let bz = i32::from_be_bytes(payload[5..9].try_into().unwrap());
            bx == x && by == y && bz == z
        })
        .expect("a Block Change must arrive at the placement cell");
    read_varint(&payload[9..])
        .expect("block change carries a VarInt id")
        .0
}

/// Decompress the S35 generic NBT payload and locate the SkullType byte.
fn skull_type_at(client: &mut Client, x: i32, y: i16, z: i32) -> u8 {
    use flate2::read::GzDecoder;
    let payload = client
        .until(Duration::from_secs(5), |id, payload| {
            if id != 0x35 || payload.len() < 13 {
                return false;
            }
            let bx = i32::from_be_bytes(payload[0..4].try_into().unwrap());
            let by = i16::from_be_bytes(payload[4..6].try_into().unwrap());
            let bz = i32::from_be_bytes(payload[6..10].try_into().unwrap());
            bx == x && by == y && bz == z && payload[10] == 0
        })
        .expect("a Tile Entity sync must arrive at the skull");
    let length = i16::from_be_bytes(payload[11..13].try_into().unwrap()) as usize;
    let mut raw = Vec::new();
    GzDecoder::new(&payload[13..13 + length])
        .read_to_end(&mut raw)
        .expect("tile NBT must be valid gzip");
    // NBT field layout: tag byte, name length, name, *then* the payload.
    let marker: &[u8] = b"SkullType";
    let at = raw
        .windows(marker.len())
        .position(|w| w == marker)
        .expect("SkullType field must be present");
    raw[at + marker.len()]
}

#[test]
fn add101_skull_item_places_skull_block_with_held_type() {
    let (mut server, dir, port) = spawn_server("skull");
    wait_port(port);
    let (mut client, spawn) = join(port, "Skull101");
    let gx = spawn.0.floor() as i32;
    let gz = spawn.2.floor() as i32;

    // Zombie head (damage 2) placed on the flat surface at y=64.
    creative_give(&mut client, 36, 397, 2);
    place_on_top(&mut client, gx, 63, gz + 2, 397, 2);
    assert_eq!(
        block_change_at(&mut client, gx, 64, gz + 2),
        144,
        "skull item 397 must place Skull block 144, not air or a bogus id"
    );
    assert_eq!(
        skull_type_at(&mut client, gx, 64, gz + 2),
        2,
        "held damage 2 must survive as SkullType 2"
    );

    // A second placement with a different damage proves the type is taken
    // from the held item, not fixed to one constant. Damage 4 is the
    // wither skeleton head — still inside the 1.7.10 range 0..=4 that the
    // item validator accepts (damage 5+ is the 1.9 dragon head and is
    // correctly rejected by the server with a window resync).
    creative_give(&mut client, 36, 397, 4);
    place_on_top(&mut client, gx, 63, gz - 2, 397, 4);
    assert_eq!(
        block_change_at(&mut client, gx, 64, gz - 2),
        144,
        "second skull item must also place block 144"
    );
    assert_eq!(
        skull_type_at(&mut client, gx, 64, gz - 2),
        4,
        "held damage 4 must survive as SkullType 4"
    );

    drop(client);
    {
        let child = server.child();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(b"/stop\n").unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(status) = server.child().try_wait().unwrap() {
            assert!(status.success(), "server must stop cleanly: {status}");
            break;
        }
        assert!(Instant::now() < deadline, "server did not stop in time");
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = std::fs::remove_dir_all(&dir);
}
