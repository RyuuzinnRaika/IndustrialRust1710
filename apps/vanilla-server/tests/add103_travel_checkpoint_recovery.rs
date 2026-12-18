//! ADD-103 / A10 case 8: the durable travel checkpoint consumed at login.
//!
//! Portal travel and cross-dimension death respawn write an intent file
//! (`<dimension-root>/travel/<player>.dat.json`) before committing the
//! player save and clear it after the destination re-sync. A crash in that
//! window must never double-forward: the next login consumes the checkpoint
//! against player.dat — committed intents are finalized, stale or corrupt
//! ones are discarded — and always resumes from player.dat alone.
//!
//! Real-client verification with an unmodified 1.7.10 client: NOT_RUN.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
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

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }
}

fn be_f64(data: &[u8], at: usize) -> f64 {
    f64::from_be_bytes(data[at..at + 8].try_into().unwrap())
}

struct World {
    dir: PathBuf,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// One multiworld (A10) deployment directory tree: `<dir>/dims` is the
/// dimension root holding `DIM-1`, `DIM1`, `players/` and `travel/`.
fn scratch(tag: &str, name: &str) -> World {
    let dir = std::env::temp_dir().join(format!(
        "ir1710-add103-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("whitelist.json"),
        format!(r#"[{{"name":"{name}"}}]"#),
    )
    .unwrap();
    World { dir }
}

fn boot(world: &World, port: u16) -> Child {
    let stderr = std::fs::File::create(world.dir.join("server-stderr.log")).unwrap();
    Command::new(env!("CARGO_BIN_EXE_vanilla-server"))
        .args([
            "--bind",
            &format!("127.0.0.1:{port}"),
            "--survival",
            "--expanded-seed",
            "42",
            "--dimension-root",
        ])
        .arg(world.dir.join("dims"))
        .args(["--dimension", "overworld", "--whitelist"])
        .arg(world.dir.join("whitelist.json"))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr))
        .spawn()
        .unwrap()
}

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.local_addr().unwrap().port()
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

fn stop(mut server: Child) {
    {
        let stdin = server.stdin.as_mut().unwrap();
        stdin.write_all(b"/stop\n").unwrap();
        stdin.flush().unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(status) = server.try_wait().unwrap() {
            assert!(status.success(), "server must stop cleanly: {status}");
            return;
        }
        assert!(Instant::now() < deadline, "server did not stop in time");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn login(port: u16, name: &str) -> Client {
    let mut client = Client::connect(port);
    let mut handshake = varint(5);
    handshake.extend_from_slice(&mc_string("127.0.0.1"));
    handshake.extend_from_slice(&port.to_be_bytes());
    handshake.extend_from_slice(&varint(2));
    client.send(&frame(0, &handshake));
    client.send(&frame(0, &mc_string(name)));
    client
}

/// Rejoin helper (same retry shape as ADD-025: a dropped session mid
/// chunk-stream can hold the identity lease for a while).
fn join_retry(port: u16, name: &str, stage: &str) -> (Client, (f64, f64, f64), i8) {
    for attempt in 0..10 {
        let mut client = login(port, name);
        match client.until(Duration::from_secs(6), |id, _| id == 0x01) {
            Some(join_game) => {
                let dimension = join_game[5] as i8;
                let pos = client
                    .until(Duration::from_secs(10), |id, _| id == 0x08)
                    .unwrap_or_else(|| panic!("{stage}: join must deliver Position & Look"));
                client.collect(Duration::from_millis(400));
                return (
                    client,
                    (be_f64(&pos, 0), be_f64(&pos, 8), be_f64(&pos, 16)),
                    dimension,
                );
            }
            None => {
                println!("{stage}: join attempt {attempt} held; retrying");
                drop(client);
                std::thread::sleep(Duration::from_secs(2));
            }
        }
    }
    panic!("{stage}: join never delivered Join Game after retries");
}

fn await_file(path: &Path, stage: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if path.is_file() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("{stage}: {} never appeared", path.display());
}

fn stale_checkpoint(destination: &str, x: f64, y: f64, z: f64) -> String {
    // Exact TravelCheckpoint v1 shape (deny_unknown_fields): the same JSON
    // the server's begin_travel writes.
    format!(
        r#"{{"version":1,"destination":{{"dimension":"{destination}","x":{x},"y":{y},"z":{z}}}}}"#
    )
}

/// Case 8 (stale intent): a checkpoint toward the Nether while player.dat
/// still says the Overworld must be discarded at login — never replayed as
/// a transfer — and consumed so it cannot fire again later.
#[test]
fn add103_stale_travel_checkpoint_never_double_forwards() {
    let world = scratch("stale", "Stale103");
    let port = free_port();
    let server = boot(&world, port);
    wait_port(port);

    let (client, spawn, dim) = join_retry(port, "Stale103", "first join");
    assert_eq!(dim, 0, "first login starts in the Overworld");
    drop(client);
    std::thread::sleep(Duration::from_millis(800));
    let save = world.dir.join("dims/players/stale103.dat");
    await_file(&save, "first disconnect must persist player.dat");

    // A crash left an intent toward the Nether, but the commit never landed
    // (player.dat is still Overworld): pre-seed exactly that on disk.
    let checkpoint = world.dir.join("dims/travel/stale103.dat.json");
    std::fs::create_dir_all(checkpoint.parent().unwrap()).unwrap();
    std::fs::write(&checkpoint, stale_checkpoint("Nether", 0.5, 64.0, 0.5)).unwrap();

    let (_rejoin, pos, dim) = join_retry(port, "Stale103", "rejoin after stale intent");
    assert_eq!(
        dim, 0,
        "a stale intent must not move the player out of the saved dimension"
    );
    assert!(
        (pos.1 - spawn.1).abs() < 48.0 && (pos.0 - spawn.0).abs() < 48.0,
        "resume position must stay at the saved Overworld site, got {pos:?} vs spawn {spawn:?}"
    );
    assert!(
        !checkpoint.exists(),
        "the consumed intent must never survive to fire again"
    );

    stop(server);
}

/// Case 8 (untrusted bytes): a corrupt checkpoint must be removed without
/// blocking or altering the login, and without ever being trusted.
#[test]
fn add103_corrupt_travel_checkpoint_is_removed_and_login_continues() {
    let world = scratch("corrupt", "Corrupt103");
    let port = free_port();
    let server = boot(&world, port);
    wait_port(port);

    let (client, _, dim) = join_retry(port, "Corrupt103", "first join");
    assert_eq!(dim, 0);
    drop(client);
    std::thread::sleep(Duration::from_millis(800));
    await_file(
        &world.dir.join("dims/players/corrupt103.dat"),
        "first disconnect must persist player.dat",
    );

    let checkpoint = world.dir.join("dims/travel/corrupt103.dat.json");
    std::fs::create_dir_all(checkpoint.parent().unwrap()).unwrap();
    std::fs::write(&checkpoint, b"{ not json at all").unwrap();

    let (_rejoin, _, dim) = join_retry(port, "Corrupt103", "rejoin with corrupt intent");
    assert_eq!(dim, 0, "untrusted bytes must never decide the dimension");
    assert!(!checkpoint.exists(), "untrusted bytes must be removed");

    stop(server);
}

/// Case 8 (committed intent): kill -9 immediately after the End transfer
/// sends Respawn. The player.dat commit happened before the packet, so the
/// restart must resume exactly once in The End — never re-teleporting from
/// a checkpoint — and leave no intent behind.
#[test]
fn add103_crash_after_portal_commit_resumes_once_in_the_end() {
    let world = scratch("crash", "Crash103");
    let mut port = free_port();
    let mut server = boot(&world, port);
    wait_port(port);
    let (mut client, spawn, dim) = join_retry(port, "Crash103", "first join");
    assert_eq!(dim, 0);
    {
        let stdin = server.stdin.as_mut().unwrap();
        stdin.write_all(b"/gamemode creative Crash103\n").unwrap();
        stdin.flush().unwrap();
    }
    client
        .until(Duration::from_secs(5), |id, payload| {
            id == 0x2b && payload.first() == Some(&3)
        })
        .expect("gamemode change to creative must be delivered");
    let cx = spawn.0.floor() as i32;
    let cz = spawn.2.floor() as i32;

    // Surface probe (ADD-025 shape): two stacked stones confirm a solid cell.
    move_to(&mut client, cx as f64 + 2.5, 66.0, cz as f64 + 0.5);
    client.collect(Duration::from_millis(300));
    creative_set(&mut client, 36, 1, 64);
    let mut ground_top = None;
    for y in (48..=72).rev() {
        client.backlog.clear();
        use_block(&mut client, cx, y as u8, cz, Some((1, 1)));
        if block_change_within(
            &mut client,
            cx,
            (y + 1) as u8,
            cz,
            1,
            Duration::from_millis(900),
        )
        .is_none()
        {
            continue;
        }
        use_block(&mut client, cx, (y + 1) as u8, cz, Some((1, 1)));
        if block_change_within(
            &mut client,
            cx,
            (y + 2) as u8,
            cz,
            1,
            Duration::from_secs(5),
        )
        .is_some()
        {
            ground_top = Some(y);
            break;
        }
    }
    let ground_top = ground_top.expect("surface probe must find solid ground");
    let plat = ground_top + 4;
    move_to(
        &mut client,
        cx as f64 + 2.5,
        (ground_top + 1) as f64,
        cz as f64 + 0.5,
    );
    client.collect(Duration::from_millis(300));
    for y in (ground_top + 2)..plat {
        let mut landed = false;
        for _ in 0..2 {
            use_block(&mut client, cx, y as u8, cz, Some((1, 1)));
            if block_change_within(
                &mut client,
                cx,
                (y + 1) as u8,
                cz,
                1,
                Duration::from_secs(10),
            )
            .is_some()
            {
                landed = true;
                break;
            }
        }
        assert!(landed, "platform column must land at y={}", y + 1);
    }
    {
        let mut placed: Vec<(i32, i32)> = vec![(cx, cz)];
        let mut queue: Vec<(i32, i32)> = vec![(cx, cz)];
        while let Some((px, pz)) = queue.pop() {
            for (dx, dz, face) in [(1, 0, 5u8), (-1, 0, 4), (0, 1, 3), (0, -1, 2)] {
                let (tx, tz) = (px + dx, pz + dz);
                if (tx - cx).abs() > 2 || (tz - cz).abs() > 2 || placed.contains(&(tx, tz)) {
                    continue;
                }
                place_at(&mut client, px, plat as u8, pz, face, Some((1, 1)));
                block_change(&mut client, tx, plat as u8, tz, 1)
                    .unwrap_or_else(|| panic!("platform cell ({tx},{tz}) must land"));
                placed.push((tx, tz));
                queue.push((tx, tz));
            }
        }
        assert_eq!(placed.len(), 25);
    }
    move_to(
        &mut client,
        cx as f64 + 0.5,
        (plat + 1) as f64,
        cz as f64 + 0.5,
    );
    client.collect(Duration::from_millis(300));
    creative_set(&mut client, 36, 120, 12);
    let frame_y = plat + 1;
    let mut ring: Vec<(i32, i32)> = Vec::new();
    for dx in -2i32..=2 {
        for dz in -2i32..=2 {
            if (dx.abs() == 2 || dz.abs() == 2) && !(dx.abs() == 2 && dz.abs() == 2) {
                ring.push((cx + dx, cz + dz));
            }
        }
    }
    assert_eq!(ring.len(), 12);
    for &(fx, fz) in &ring {
        use_block(&mut client, fx, plat as u8, fz, Some((120, 1)));
        block_change(&mut client, fx, frame_y as u8, fz, 120)
            .expect("frame placement must produce a Block Change");
    }
    creative_set(&mut client, 38, 381, 12);
    held_change(&mut client, 2);
    for &(fx, fz) in &ring[..11] {
        use_block(&mut client, fx, frame_y as u8, fz, Some((381, 1)));
        block_change(&mut client, fx, frame_y as u8, fz, 120)
            .expect("eye insertion must produce a Block Change");
    }
    // Complete the ring from outside, then step into the portal.
    move_to(
        &mut client,
        cx as f64 + 0.5,
        (plat + 1) as f64,
        cz as f64 + 3.5,
    );
    client.collect(Duration::from_millis(300));
    let (fx, fz) = ring[11];
    use_block(&mut client, fx, frame_y as u8, fz, Some((381, 1)));
    client
        .until(Duration::from_secs(8), |id, payload| {
            id == 0x23 && payload.len() >= 11 && payload[9] == 119
        })
        .expect("the completed ring must fill with End Portal blocks");
    move_to(
        &mut client,
        cx as f64 + 0.5,
        (plat + 1) as f64,
        cz as f64 + 0.5,
    );
    client
        .until(Duration::from_secs(8), |id, _| id == 0x07)
        .expect("stepping into an End portal must transfer (Respawn)");

    // Crash now: the player.dat commit already happened (it precedes 0x07),
    // the destination re-sync may still be in flight. TerminateProcess is
    // the closest reproducible equivalent of power loss for this process.
    server.kill().unwrap();
    server.wait().unwrap();
    let checkpoint = world.dir.join("dims/travel/crash103.dat.json");
    println!(
        "after kill -9: intent file present = {}",
        checkpoint.is_file()
    );

    // Restart on the same root and rejoin: exactly one resume, in The End,
    // and no intent file may survive the login.
    port = free_port();
    let server = boot(&world, port);
    wait_port(port);
    let (_rejoin, pos, dim) = join_retry(port, "Crash103", "rejoin after crash");
    assert_eq!(
        dim, 1,
        "a committed transfer must resume in The End, exactly once"
    );
    assert!(
        pos.1 > 2.0 && pos.1 < 254.0,
        "the End resume must be inside the world, got {pos:?}"
    );
    assert!(
        !checkpoint.exists(),
        "the committed intent must be consumed by the resume login"
    );
    drop(_rejoin);
    stop(server);
}

fn creative_set(client: &mut Client, slot: i16, id: i16, count: u8) {
    let mut p = slot.to_be_bytes().to_vec();
    p.extend_from_slice(&id.to_be_bytes());
    p.push(count);
    p.extend_from_slice(&0i16.to_be_bytes());
    p.push(0); // no NBT: single TAG_End byte
    client.send(&frame(0x10, &p));
    let want = [0u8, (slot >> 8) as u8, slot as u8];
    client
        .until(Duration::from_secs(5), |id, payload| {
            id == 0x2f && payload.starts_with(&want)
        })
        .expect("creative set must be confirmed by Set Slot");
}

fn use_block(client: &mut Client, x: i32, y: u8, z: i32, item: Option<(i16, u8)>) {
    place_at(client, x, y, z, 1, item);
}

fn place_at(client: &mut Client, x: i32, y: u8, z: i32, face: u8, item: Option<(i16, u8)>) {
    let mut p = x.to_be_bytes().to_vec();
    p.push(y);
    p.extend_from_slice(&z.to_be_bytes());
    p.push(face);
    match item {
        Some((id, count)) => {
            p.extend_from_slice(&id.to_be_bytes());
            p.push(count);
            p.extend_from_slice(&0i16.to_be_bytes());
            p.push(0); // no NBT: single TAG_End byte
        }
        None => p.extend_from_slice(&(-1i16).to_be_bytes()),
    }
    p.extend_from_slice(&[8, 8, 8]);
    client.send(&frame(0x08, &p));
}

fn move_to(client: &mut Client, x: f64, feet_y: f64, z: f64) {
    let mut p = x.to_be_bytes().to_vec();
    p.extend_from_slice(&feet_y.to_be_bytes());
    p.extend_from_slice(&(feet_y + 1.62).to_be_bytes());
    p.extend_from_slice(&z.to_be_bytes());
    p.extend_from_slice(&0f32.to_be_bytes());
    p.extend_from_slice(&0f32.to_be_bytes());
    p.push(1);
    client.send(&frame(0x06, &p));
}

fn held_change(client: &mut Client, hotbar_index: i16) {
    client.send(&frame(0x09, &hotbar_index.to_be_bytes()));
}

fn block_change(client: &mut Client, x: i32, y: u8, z: i32, want_id: u8) -> Option<Vec<u8>> {
    block_change_within(client, x, y, z, want_id, Duration::from_secs(5))
}

fn block_change_within(
    client: &mut Client,
    x: i32,
    y: u8,
    z: i32,
    want_id: u8,
    timeout: Duration,
) -> Option<Vec<u8>> {
    client.until(timeout, |id, payload| {
        id == 0x23
            && payload.len() >= 11
            && i32::from_be_bytes(payload[0..4].try_into().unwrap()) == x
            && payload[4] == y
            && i32::from_be_bytes(payload[5..9].try_into().unwrap()) == z
            && payload[9] == want_id
    })
}
