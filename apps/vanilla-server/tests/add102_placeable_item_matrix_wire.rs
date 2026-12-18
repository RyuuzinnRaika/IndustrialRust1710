//! ADD-102 / #573: wire E2E matrix for placeable items.
//!
//! Every expectation below comes from the Java 1.7.10 spec (protocol 5):
//! item->block conversions follow the 1.7.10 item registry (numeric ids
//! from the canonical 1.7.10 id table, e.g. minecraft-data 1.7.10),
//! support rules follow Block#canPlaceBlockAt/Block#canPlaceBlockOnSide,
//! and rejections must produce the same visible air resync the placement
//! path emits. Expected values are never generated from the Rust code.
//!
//! The acceptance matrix found the real client path broken twice (skull
//! item 397 had no block mapping and beds 355 had no mapping at all; the
//! iron door item is 330 per minecraft-data 1.7.10 — 427 is a 1.8+ id and
//! the 1.7.10 validator rejects it, as this test also requires). This
//! test locks every item whose *item id differs from its block id*, plus
//! representative same-id items and the spec-mandated rejects (seeds on
//! grass, Nether wart on anything but soul sand).
//!
//! Placement is the strict 1.7.10 registry (the docs/57 tightening): the
//! old string 287 -> tripwire 132 mapping is gone and asserted rejected
//! below, and the 9add38ab 407 -> 131 mapping is corrected out of it too:
//! 407 is the TNT minecart and 401 the firework rocket in 1.7.10, so the
//! hook places only as its own ItemBlock 131 (docs/58 records the
//! misidentification). Raw block-item ids keep placing themselves exactly
//! like the vanilla ItemBlock representation (/give 117 places a brewing
//! stand block; the dedicated item 379 does the same).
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

fn spawn_server(tag: &str) -> (ChildGuard, std::path::PathBuf, u16) {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let dir = std::env::temp_dir().join(format!("ir1710-add102-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("whitelist.json"), r#"[{"name":"Placer102"}]"#).unwrap();
    let stderr = std::fs::File::create(dir.join("server-stderr.log")).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_vanilla-server"))
        .args(["--bind", &format!("127.0.0.1:{port}"), "--world"])
        .arg(dir.join("flat.irw"))
        .arg("--whitelist")
        .arg(dir.join("whitelist.json"))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr))
        .spawn()
        .unwrap();
    (ChildGuard(Some(child)), dir, port)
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

fn console(child: &mut Child, command: &str) {
    child
        .stdin
        .as_mut()
        .expect("console pipe")
        .write_all(format!("{command}\n").as_bytes())
        .unwrap();
}

fn join(port: u16, name: &str) -> (Client, (f64, f64, f64), f32) {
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
    let x = f64::from_be_bytes(pos[0..8].try_into().unwrap());
    let y = f64::from_be_bytes(pos[8..16].try_into().unwrap());
    let z = f64::from_be_bytes(pos[16..24].try_into().unwrap());
    let yaw = f32::from_be_bytes(pos[24..28].try_into().unwrap());
    (client, (x, y, z), yaw)
}

/// True when a full-window 0x30 payload carries at least one stack of
/// the given item id (id i16, then count u8 + damage i16 + raw NBT
/// ending in TAG_End for present stacks).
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
    p.push(0);
    // Stale join-time window syncs would mask the rejection check.
    client.backlog.retain(|(pid, _)| *pid != 0x30);
    client.send(&frame(0x10, &p));
    let want = [0u8, (slot >> 8) as u8, slot as u8];
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(pos) = client
            .backlog
            .iter()
            .position(|(pid, payload)| *pid == 0x2f && payload.starts_with(&want))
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
        assert!(
            Instant::now() < deadline,
            "creative give {id}:{damage} -> slot {slot} not acknowledged"
        );
        client.poll();
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// C08 with an item snapshot; `face` 1 = the top face of the clicked cell.
fn use_block(client: &mut Client, x: i32, y: u8, z: i32, face: u8, item: Option<(i16, i16)>) {
    let mut p = x.to_be_bytes().to_vec();
    p.push(y);
    p.extend_from_slice(&z.to_be_bytes());
    p.push(face);
    match item {
        Some((id, damage)) => {
            p.extend_from_slice(&id.to_be_bytes());
            p.push(1);
            p.extend_from_slice(&damage.to_be_bytes());
            p.push(0);
        }
        None => p.extend_from_slice(&(-1i16).to_be_bytes()),
    }
    p.extend_from_slice(&[8, 8, 8]);
    client.send(&frame(0x08, &p));
}

/// Wait for the 0x23 at a cell; return (block id, metadata byte).
fn block_at(client: &mut Client, x: i32, y: u8, z: i32, timeout: Duration) -> Option<(i32, u8)> {
    let payload = client.until(timeout, |id, payload| {
        if id != 0x23 || payload.len() < 11 {
            return false;
        }
        i32::from_be_bytes(payload[0..4].try_into().unwrap()) == x
            && payload[4] == y
            && i32::from_be_bytes(payload[5..9].try_into().unwrap()) == z
    })?;
    let (id, used) = read_varint(&payload[9..]).expect("block change carries a VarInt id");
    Some((id, payload[9 + used]))
}

/// RAII safety net: a panicking test still kills and reaps its server
/// child so a leaked process cannot hold the executable or port. Drop is
/// a harmless no-op once stop() already reaped the child.
struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn child(&mut self) -> &mut Child {
        self.0.as_mut().expect("server child already stopped")
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn stop(server: &mut ChildGuard, dir: &std::path::Path) {
    console(server.child(), "/stop");
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(status) = server.child().try_wait().unwrap() {
            assert!(status.success(), "server must stop cleanly: {status}");
            break;
        }
        assert!(Instant::now() < deadline, "server did not stop in time");
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn add102_placeable_item_matrix_over_the_wire() {
    let (mut server, dir, port) = spawn_server("matrix");
    wait_port(port);
    let (mut client, spawn, yaw) = join(port, "Placer102");
    let gx = spawn.0.floor() as i32;
    let gz = spawn.2.floor() as i32;

    // 1.7.10 ItemBed/BlockBed head offset derived from the horizontal
    // facing the placing player looks toward.
    let facing = (((yaw as f64).rem_euclid(360.0) / 90.0).round() as u16) & 3;
    let (bx, bz) = match facing & 3 {
        0 => (0, 1),
        1 => (-1, 0),
        2 => (0, -1),
        _ => (1, 0),
    };

    // (item id, item damage, expected placed block id) — every *different*
    // item/block pair in the 1.7.10 registry this server claims to place.
    // The buckets are deliberately absent: the 20 TPS fluid tick spreads a
    // placed fluid into neighbours, so they get isolated corners below.
    let different: Vec<(i16, i16, i32)> = vec![
        (331, 0, 55),  // redstone dust -> redstone wire
        (356, 0, 93),  // repeater
        (404, 0, 149), // comparator
        (379, 0, 117), // brewing stand item
        (354, 0, 92),  // cake
        (390, 0, 140), // flower pot
        (397, 2, 144), // skull item (zombie)
        (323, 0, 63),  // sign on the top face -> standing sign
    ];
    // Representative same-id placements (item id == block id in 1.7.10).
    let same: Vec<i16> = vec![4, 49, 54, 61, 130, 116, 145, 23, 158, 154, 138];

    let mut cells = std::collections::VecDeque::new();
    'fill: for dz in (-3i32)..=3 {
        for dx in (-6i32..=6).step_by(2) {
            cells.push_back((gx + dx, gz + dz));
            if cells.len() >= 40 {
                break 'fill;
            }
        }
    }

    for (item, damage, expect) in different {
        let (cx, cz) = cells.pop_front().expect("grid");
        creative_give(&mut client, 36, item, damage);
        use_block(&mut client, cx, 63, cz, 1, Some((item, damage)));
        let (id, _meta) = block_at(&mut client, cx, 64, cz, Duration::from_secs(5))
            .unwrap_or_else(|| panic!("no Block Change for item {item} at ({cx},64,{cz})"));
        assert_eq!(
            id, expect,
            "item {item} must place block {expect} per the 1.7.10 registry, saw {id}"
        );
    }
    for item in same {
        let (cx, cz) = cells.pop_front().expect("grid");
        creative_give(&mut client, 36, item, 0);
        use_block(&mut client, cx, 63, cz, 1, Some((item, 0)));
        let (id, _meta) = block_at(&mut client, cx, 64, cz, Duration::from_secs(5))
            .unwrap_or_else(|| panic!("no Block Change for block item {item} at ({cx},64,{cz})"));
        assert_eq!(id, item as i32, "same-id item {item} must place itself");
    }

    // Wall sign (323, side face -> block 68): a stone base at (gx+6, 64,
    // gz+3), its east face clicked, sign lands at (gx+7, 64, gz+3) — the
    // click point stays within reach of spawn.
    let sx = gx + 6;
    let sz = gz + 3;
    creative_give(&mut client, 36, 4, 0);
    use_block(&mut client, sx, 63, sz, 1, Some((4, 0)));
    assert_eq!(
        block_at(&mut client, sx, 64, sz, Duration::from_secs(5))
            .unwrap()
            .0,
        4
    );
    creative_give(&mut client, 36, 323, 0);
    use_block(&mut client, sx, 64, sz, 5, Some((323, 0))); // east face
    let (id, _meta) = block_at(&mut client, sx + 1, 64, sz, Duration::from_secs(5))
        .expect("wall sign must produce a Block Change");
    assert_eq!(id, 68, "sign placed on a side face must become block 68");

    // Wooden door item 324: two cells, upper half carries bit 0x8.
    let (dx0, dz0) = cells.pop_front().expect("grid");
    creative_give(&mut client, 36, 324, 0);
    use_block(&mut client, dx0, 63, dz0, 1, Some((324, 0)));
    assert_eq!(
        block_at(&mut client, dx0, 64, dz0, Duration::from_secs(5))
            .unwrap()
            .0,
        64,
        "item 324 must place the wooden door lower half"
    );
    let (up_id, up_meta) = block_at(&mut client, dx0, 65, dz0, Duration::from_secs(5))
        .expect("the door upper half must be synced");
    assert_eq!(up_id, 64);
    assert_eq!(up_meta & 8, 8, "door upper half must carry the 0x8 bit");

    // Iron door item 330 (minecraft-data 1.7.10 iron_door; 427 is the
    // 1.8+ item and the 1.7.10 validator must reject it): two cells, block 71.
    let (dx1, dz1) = cells.pop_front().expect("grid");
    creative_give(&mut client, 36, 330, 0);
    use_block(&mut client, dx1, 63, dz1, 1, Some((330, 0)));
    assert_eq!(
        block_at(&mut client, dx1, 64, dz1, Duration::from_secs(5))
            .unwrap()
            .0,
        71,
        "1.7.10 iron door item 330 must place block 71"
    );
    let (up_id, up_meta) = block_at(&mut client, dx1, 65, dz1, Duration::from_secs(5))
        .expect("the iron door upper half must be synced");
    assert_eq!(up_id, 71);
    assert_eq!(up_meta & 8, 8);

    // Bed item 355: foot on the clicked cell, head one cell along the
    // facing, head half carries 0x8 (BlockBed part bit). The dz=+4 row is
    // fully outside the popped assert grid (cap 40 reaches dz=+2 at most)
    // in every facing, so the head extension can never occupy a later
    // assert cell.
    let (bx0, bz0) = (gx + 2, gz + 4);
    creative_give(&mut client, 36, 355, 0);
    use_block(&mut client, bx0, 63, bz0, 1, Some((355, 0)));
    assert_eq!(
        block_at(&mut client, bx0, 64, bz0, Duration::from_secs(5))
            .unwrap()
            .0,
        26,
        "bed item 355 must place block 26"
    );
    let (head_id, head_meta) =
        block_at(&mut client, bx0 + bx, 64, bz0 + bz, Duration::from_secs(5))
            .expect("the bed head half must be synced");
    assert_eq!(head_id, 26);
    assert_eq!(head_meta & 8, 8, "bed head must carry the 0x8 part bit");

    // Tripwire hook item 131 places the tripwire source block 131 on a
    // clicked wall face (vanilla ItemBlock semantics: the hook's item id
    // IS its block id, so it places through the raw-id branch). 407 is
    // the TNT minecart, not the hook — see the reject list below and
    // docs/58. The string line 132 has no item at all - see the 287
    // reject below. The dz=+4 row is outside the popped assert grid in
    // every direction.
    let hx = gx - 4;
    let hz = gz + 4;
    creative_give(&mut client, 36, 4, 0);
    use_block(&mut client, hx, 63, hz, 1, Some((4, 0)));
    assert_eq!(
        block_at(&mut client, hx, 64, hz, Duration::from_secs(5))
            .unwrap()
            .0,
        4
    );
    creative_give(&mut client, 36, 131, 0);
    use_block(&mut client, hx, 64, hz, 5, Some((131, 0))); // east face
    let (id, meta) = block_at(&mut client, hx + 1, 64, hz, Duration::from_secs(5))
        .expect("the tripwire hook must produce a Block Change");
    assert_eq!(id, 131, "tripwire hook item 131 must place block 131");
    assert_eq!(meta & 3, 3, "a hook on the east face carries meta 3");

    // Spec-mandated rejects on plain grass: seeds (wheat 295, pumpkin 361,
    // melon 362), carrot 391 and potato 392 only plant on farmland, and
    // Nether wart 372 only on soul sand. The placement path must answer
    // with an air resync (id 0), never mint the block.
    for item in [295i16, 361, 362, 391, 392, 372] {
        let (cx, cz) = cells.pop_front().expect("grid");
        creative_give(&mut client, 36, item, 0);
        use_block(&mut client, cx, 63, cz, 1, Some((item, 0)));
        let (id, _meta) = block_at(&mut client, cx, 64, cz, Duration::from_secs(5))
            .unwrap_or_else(|| panic!("rejected placement of {item} must still resync the cell"));
        assert_eq!(
            id, 0,
            "item {item} must not place on grass per 1.7.10 support rules, saw {id}"
        );
    }

    // Non-block items never place by raw id: the old string 287 -> tripwire
    // 132 mapping is gone, and tools, materials, spawn eggs or food must
    // answer with the visible air resync instead of minting stack.id as a
    // block (vanilla has no ItemBlock for these ids). 407 (TNT minecart)
    // and 401 (firework rocket) belong here too: 9add38ab briefly mapped
    // 407 to the hook, but neither is a block item (docs/58).
    for item in [287i16, 280, 256, 319, 322, 344, 407, 401] {
        let (cx, cz) = cells.pop_front().expect("grid");
        creative_give(&mut client, 36, item, 0);
        use_block(&mut client, cx, 63, cz, 1, Some((item, 0)));
        let (id, _meta) = block_at(&mut client, cx, 64, cz, Duration::from_secs(5))
            .unwrap_or_else(|| panic!("rejected placement of {item} must still resync the cell"));
        assert_eq!(
            id, 0,
            "item {item} is not a 1.7.10 block item and must not place, saw {id}"
        );
    }

    // Buckets run LAST: the bounded fluid tick (water one cell per tick)
    // would otherwise spread a placed fluid into a still-pending assert
    // cell. The two cells sit in the unused dz=+3 row, 12 apart, inside
    // the 8-block reach. Lava is committed as id 10 — this server's
    // flowing lava representation; vanilla ItemBucket uses 11. Documented
    // deviation (docs/57): the fluid engine models flowing lava as 10.
    creative_give(&mut client, 36, 326, 0);
    use_block(&mut client, gx - 6, 63, gz + 3, 1, Some((326, 0)));
    let (id, _meta) = block_at(&mut client, gx - 6, 64, gz + 3, Duration::from_secs(5))
        .expect("water bucket must produce a Block Change");
    assert_eq!(id, 8, "water bucket places flowing water 8");
    creative_give(&mut client, 36, 327, 0);
    use_block(&mut client, gx + 4, 63, gz + 3, 1, Some((327, 0)));
    let (id, _meta) = block_at(&mut client, gx + 4, 64, gz + 3, Duration::from_secs(5))
        .expect("lava bucket must produce a Block Change");
    assert_eq!(id, 10, "lava bucket places this server's lava fluid 10");

    stop(&mut server, &dir);
}

/// Find the first slot holding `want_id` in a Window Items payload.
/// The test only gives plain, NBT-less stacks, so the tail walk can be
/// strict about the single TAG_End byte.
fn slot_count(items: &[u8], want_id: i16) -> Option<u8> {
    let count = i16::from_be_bytes([items[1], items[2]]) as usize;
    let mut pos = 3;
    for _ in 0..count {
        let id = i16::from_be_bytes([items[pos], items[pos + 1]]);
        pos += 2;
        if id == -1 {
            continue;
        }
        let c = items[pos];
        pos += 1;
        pos += 2; // damage
        assert_eq!(items[pos], 0, "test stacks carry no NBT tail");
        pos += 1;
        if id == want_id {
            return Some(c);
        }
    }
    None
}

#[test]
fn add102_survival_placement_consumes_exactly_one_item() {
    let (mut server, dir, port) = spawn_survival("consume");
    wait_port(port);
    let (mut client, spawn, _yaw) = join(port, "Placer102");
    let gx = spawn.0.floor() as i32;
    let gz = spawn.2.floor() as i32;
    let (cx, cz) = (gx + 2, gz + 2);

    client.backlog.retain(|(id, _)| *id != 0x30);
    console(server.child(), "/give Placer102 stone 1");
    // Match the resync by content: the join-time window sync is stale.
    client
        .until(Duration::from_secs(5), |id, payload| {
            id == 0x30 && slot_count(payload, 1) == Some(1)
        })
        .expect("console /give must resync the inventory with the stone");

    use_block(&mut client, cx, 63, cz, 1, Some((1, 0)));
    let (id, _meta) = block_at(&mut client, cx, 64, cz, Duration::from_secs(5))
        .expect("survival placement must produce a Block Change");
    assert_eq!(id, 1, "stone 1 must place block 1");
    client
        .until(Duration::from_secs(5), |id, payload| {
            id == 0x30 && slot_count(payload, 1).is_none()
        })
        .expect("a consumed placement must resync the inventory without the stone");

    stop(&mut server, &dir);
}

fn spawn_survival(tag: &str) -> (ChildGuard, std::path::PathBuf, u16) {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let dir = std::env::temp_dir().join(format!("ir1710-add102-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("whitelist.json"), r#"[{"name":"Placer102"}]"#).unwrap();
    let stderr = std::fs::File::create(dir.join("server-stderr.log")).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_vanilla-server"))
        .args([
            "--bind",
            &format!("127.0.0.1:{port}"),
            "--survival",
            "--world",
        ])
        .arg(dir.join("flat.irw"))
        .arg("--whitelist")
        .arg(dir.join("whitelist.json"))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr))
        .spawn()
        .unwrap();
    (ChildGuard(Some(child)), dir, port)
}
