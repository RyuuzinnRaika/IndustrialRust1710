//! TCP-level acceptance tests for ADD-001..010 (Protocol 5).
//! Unit tests cover byte decoding / bounded NBT; these drive a real server.
use legacy_protocol::{
    read_frame, read_varint, write_string, write_varint, BufferedFrameReader, Cursor,
};
use serde_json::{json, Value};
use std::fs;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static NEXT_SERVER_DIR_ID: AtomicU64 = AtomicU64::new(0);
// Serialize test-server startup so parallel tests do not overload readiness.
static SERVER_START_LOCK: Mutex<()> = Mutex::new(());

struct Server {
    child: Child,
    dir: PathBuf,
    port: u16,
    stderr_log: PathBuf,
}

impl Server {
    fn unique_dir(nonce: u128) -> PathBuf {
        let sequence = NEXT_SERVER_DIR_ID.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "industrialrust1710-p5-security-{}-{nonce}-{sequence}",
            std::process::id()
        ))
    }

    fn launch() -> Self {
        Self::launch_with_console(false)
    }

    fn launch_with_console(pipe_stdin: bool) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        // Parallel tests can observe the same clock tick on coarse-resolution
        // systems. Never let two server processes share a world/session.lock.
        let dir = Self::unique_dir(nonce);
        fs::create_dir(&dir).unwrap();
        fs::write(
            dir.join("whitelist.json"),
            serde_json::to_vec(&json!([
                {"name": "RustTester"},
                {"name": "LongName12345678"}
            ]))
            .unwrap(),
        )
        .unwrap();
        // Let the server own its port from the initial bind. Reserving a
        // listener with bind(:0), dropping it and then giving its port to the
        // child allows unrelated processes to steal that port (TOCTOU).
        let launch_guard = SERVER_START_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let stderr_log = dir.join("server.stderr.log");
        let stderr_file = fs::File::create(&stderr_log).unwrap();
        let stdout_file = stderr_file.try_clone().unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_vanilla-server"));
        command
            .args(["--bind", "127.0.0.1:0"])
            .arg("--whitelist")
            .arg(dir.join("whitelist.json"))
            .arg("--world")
            .arg(dir.join("security.irw"))
            .stdout(Stdio::from(stdout_file))
            .stderr(Stdio::from(stderr_file));
        if pipe_stdin {
            command.stdin(Stdio::piped());
        }
        let child = command.spawn().unwrap();
        let mut server = Self {
            child,
            dir,
            port: 0,
            stderr_log,
        };
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(status) = server.child.try_wait().unwrap() {
                panic!(
                    "test server exited before readiness: {status}\n{}",
                    server.diagnostics()
                );
            }
            // The server prints the actual OS-assigned port only after its
            // listener has bound successfully. Never infer it from a
            // preflight socket that has already been closed.
            let Some(port) = Self::parse_listening_port(&server.diagnostics()) else {
                assert!(
                    Instant::now() < deadline,
                    "test server never reported its bound port\n{}",
                    server.diagnostics()
                );
                thread::sleep(Duration::from_millis(40));
                continue;
            };
            server.port = port;
            let endpoint = SocketAddr::from(([127, 0, 0, 1], port));
            match TcpStream::connect_timeout(&endpoint, Duration::from_millis(500)) {
                Ok(socket) => match Self::probe_ready(port, socket) {
                    Ok(()) => break,
                    Err(error)
                        if Self::retryable_probe_error(&error) && Instant::now() < deadline =>
                    {
                        thread::sleep(Duration::from_millis(40));
                    }
                    Err(error) => panic!(
                        "test server failed Protocol 5 status readiness: {error}\n{}",
                        server.diagnostics()
                    ),
                },
                Err(_error) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(40));
                }
                Err(error) => panic!(
                    "test server failed to bind: {error}\n{}",
                    server.diagnostics()
                ),
            }
        }
        drop(launch_guard);
        server
    }

    fn diagnostics(&self) -> String {
        fs::read_to_string(&self.stderr_log)
            .unwrap_or_else(|error| format!("could not read server stderr: {error}"))
    }

    fn parse_listening_port(log: &str) -> Option<u16> {
        const PREFIX: &str = "IndustrialRust1710: listening on 127.0.0.1:";
        log.lines().find_map(|line| {
            let port = line.strip_prefix(PREFIX)?.split_whitespace().next()?;
            port.parse::<u16>().ok().filter(|port| *port != 0)
        })
    }

    // Retry only transport failures during startup. A malformed Status/Pong
    // must still fail immediately rather than masking a protocol regression.
    fn retryable_probe_error(error: &io::Error) -> bool {
        matches!(
            error.kind(),
            io::ErrorKind::ConnectionRefused
                | io::ErrorKind::ConnectionReset
                | io::ErrorKind::ConnectionAborted
                | io::ErrorKind::UnexpectedEof
                | io::ErrorKind::TimedOut
                | io::ErrorKind::WouldBlock
                | io::ErrorKind::BrokenPipe
        )
    }

    // TCP accept alone does not prove Protocol 5 readiness. Require a valid
    // Status Response and matching Ping/Pong before running login assertions.
    fn probe_ready(port: u16, mut socket: TcpStream) -> io::Result<()> {
        socket.set_read_timeout(Some(Duration::from_secs(2)))?;
        socket.set_write_timeout(Some(Duration::from_secs(2)))?;
        socket.write_all(&handshake(port, "localhost", 1))?;
        socket.write_all(&frame(0, &[]))?;

        let response = read_frame(&mut socket)?;
        let mut payload = response.as_slice();
        if read_varint(&mut payload)? != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "readiness probe expected a status response",
            ));
        }
        let mut cursor = Cursor::new(payload);
        let json_text = cursor
            .read_string(65536)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))?;
        let status: Value = serde_json::from_str(&json_text)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))?;
        cursor
            .finish()
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))?;
        if status["version"]["protocol"] != 5 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "readiness probe received an unexpected protocol version",
            ));
        }

        let ping = 0i64.to_be_bytes();
        socket.write_all(&frame(1, &ping))?;
        let pong = read_frame(&mut socket)?;
        let mut payload = pong.as_slice();
        if read_varint(&mut payload)? != 1 || payload != &ping[..] {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "readiness probe received an invalid status pong",
            ));
        }
        Ok(())
    }

    fn connect(&self) -> TcpStream {
        // An earlier negative-protocol connection may still be releasing its
        // per-IP permit. A refused TCP connection is not a protocol assertion;
        // retry briefly without accepting any invalid login or packet.
        let deadline = Instant::now() + Duration::from_secs(2);
        let s = loop {
            match TcpStream::connect(("127.0.0.1", self.port)) {
                Ok(socket) => break socket,
                Err(error)
                    if error.kind() == io::ErrorKind::ConnectionRefused
                        && Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(50));
                }
                Err(error) => panic!(
                    "test TCP server unavailable: {error}\n{}",
                    self.diagnostics()
                ),
            }
        };
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        s.set_write_timeout(Some(Duration::from_secs(3))).unwrap();
        s
    }

    fn status_online(&self) -> u64 {
        let mut s = self.connect();
        s.write_all(&handshake(self.port, "localhost", 1)).unwrap();
        s.write_all(&frame(0, &[])).unwrap();
        let (id, payload) = receive(&mut s);
        assert_eq!(id, 0);
        let mut c = Cursor::new(&payload);
        let value: Value = serde_json::from_str(&c.read_string(65536).unwrap()).unwrap();
        c.finish().unwrap();
        assert_eq!(value["version"]["protocol"], 5);
        let online = value["players"]["online"].as_u64().unwrap();

        // Finish the Status state before polling again. Abandoning the socket
        // after JSON leaves the server waiting for Ping/EOF and can overlap
        // with the per-IP admission budget during ADD011's parallel logins.
        let token = 0x1234_5678_1020_3040i64.to_be_bytes();
        s.write_all(&frame(1, &token)).unwrap();
        let (pong_id, echoed) = receive(&mut s);
        assert_eq!(pong_id, 1, "Status poll must finish with a Pong");
        assert_eq!(echoed, token, "Status poll must echo its own Ping token");
        online
    }

    fn login(&self, name: &str) -> TcpStream {
        let mut s = self.connect();
        s.write_all(&handshake(self.port, "localhost", 2)).unwrap();
        s.write_all(&frame(0, &mc_string(name))).unwrap();
        let (id, payload) = receive(&mut s);
        assert_eq!(id, 2, "login {name} rejected: {payload:?}");
        s
    }

    fn wait_online(&self, expected: u64) {
        let until = Instant::now() + Duration::from_secs(8);
        while self.status_online() != expected {
            assert!(
                Instant::now() < until,
                "online count never became {expected}"
            );
            thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if thread::panicking() {
            // Preserve diagnostics for panics outside explicit error handlers.
            // Print before cleanup; do not leave test world data behind.
            let mut stderr = io::stderr();
            let _ = writeln!(
                stderr,
                "Protocol 5 test server stderr (port {}):\n{}",
                self.port,
                self.diagnostics()
            );
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn server_temp_dirs_are_unique_when_clock_ticks_match() {
    use std::collections::HashSet;

    let threads: Vec<_> = (0..32)
        .map(|_| thread::spawn(|| Server::unique_dir(0)))
        .collect();
    let dirs: HashSet<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
    assert_eq!(dirs.len(), 32);
}

#[test]
fn server_bound_port_parser_rejects_incomplete_or_untrusted_logs() {
    let line = "IndustrialRust1710: listening on 127.0.0.1:42422 (1.7.10 vanilla, up to 8 players)";
    assert_eq!(Server::parse_listening_port(line), Some(42422));
    assert_eq!(
        Server::parse_listening_port(&format!("warning before startup\n{line}\nmore logs")),
        Some(42422)
    );
    for invalid in [
        "",
        "IndustrialRust1710: listening on 127.0.0.1:0 (invalid)",
        "IndustrialRust1710: listening on 127.0.0.1:xyz (invalid)",
        "IndustrialRust1710: listening on 0.0.0.0:42422 (wrong bind)",
    ] {
        assert_eq!(Server::parse_listening_port(invalid), None);
    }
}

#[test]
fn readiness_probe_retries_only_transient_transport_failures() {
    for kind in [
        io::ErrorKind::ConnectionRefused,
        io::ErrorKind::ConnectionReset,
        io::ErrorKind::ConnectionAborted,
        io::ErrorKind::UnexpectedEof,
        io::ErrorKind::TimedOut,
        io::ErrorKind::WouldBlock,
        io::ErrorKind::BrokenPipe,
    ] {
        let error = io::Error::from(kind);
        assert!(Server::retryable_probe_error(&error), "{kind:?}");
    }
    for kind in [io::ErrorKind::InvalidData, io::ErrorKind::PermissionDenied] {
        assert!(
            !Server::retryable_probe_error(&io::Error::from(kind)),
            "{kind:?}"
        );
    }
}

fn varint(v: u32) -> Vec<u8> {
    let mut b = Vec::new();
    write_varint(v, &mut b);
    b
}

fn mc_string(value: &str) -> Vec<u8> {
    let mut b = Vec::new();
    write_string(value, &mut b).unwrap();
    b
}

fn frame(id: u32, payload: &[u8]) -> Vec<u8> {
    let mut data = varint(id);
    data.extend_from_slice(payload);
    let mut output = varint(data.len() as u32);
    output.extend_from_slice(&data);
    output
}

fn handshake_version(port: u16, host: &str, next: u32, version: u32) -> Vec<u8> {
    let mut body = varint(version);
    body.extend_from_slice(&mc_string(host));
    body.extend_from_slice(&port.to_be_bytes());
    body.extend_from_slice(&varint(next));
    frame(0, &body)
}

fn handshake(port: u16, host: &str, next: u32) -> Vec<u8> {
    handshake_version(port, host, next, 5)
}

fn receive(stream: &mut TcpStream) -> (u32, Vec<u8>) {
    let packet = read_frame(stream).expect("TCP packet missing");
    let mut input = packet.as_slice();
    let id = read_varint(&mut input).unwrap();
    (id, input.to_vec())
}

fn must_close(mut socket: TcpStream) {
    // Read through any pending Login Disconnect / Join chunks; the remote
    // endpoint must close because the packet is malformed, not because this
    // test closed its own write half.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut bytes = [0; 65536];
    loop {
        match socket.read(&mut bytes) {
            Ok(0) => {
                // The child closes its socket before the worker's IP permit
                // drops. Give it time to finish before the next adversarial
                // handshake; security assertions remain unchanged.
                thread::sleep(Duration::from_millis(100));
                return;
            }
            Ok(_) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
                ) =>
            {
                thread::sleep(Duration::from_millis(100));
                return;
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) => {}
            Err(error) => panic!("unexpected socket error: {error}"),
        }
        assert!(
            Instant::now() < deadline,
            "server retained malformed TCP session"
        );
    }
}

fn bad_handshake(server: &Server, data: &[u8]) {
    let mut socket = server.connect();
    socket.write_all(data).unwrap();
    must_close(socket);
    assert_eq!(server.status_online(), 0);
}

fn bad_login(server: &Server, payload: &[u8]) {
    let mut socket = server.connect();
    socket
        .write_all(&handshake(server.port, "localhost", 2))
        .unwrap();
    socket.write_all(payload).unwrap();
    must_close(socket);
    assert_eq!(server.status_online(), 0);
}

#[test]
fn add005_state_machine_never_admits_out_of_order_packets() {
    let server = Server::launch();
    assert_eq!(server.status_online(), 0);

    // No packets (including valid Play IDs) are permitted before Handshake.
    bad_handshake(&server, &frame(4, &[0; 33]));
    bad_handshake(&server, &frame(1, &0i64.to_be_bytes()));
    // Only state 1 (Status) and state 2 (Login) exist after Handshake.
    for next in [0, 3, 99] {
        bad_handshake(&server, &handshake(server.port, "localhost", next));
    }

    // A Login Start is not a Status Request (which must have no body).
    let mut status = server.connect();
    status
        .write_all(&handshake(server.port, "localhost", 1))
        .unwrap();
    status
        .write_all(&frame(0, &mc_string("RustTester")))
        .unwrap();
    must_close(status);
    assert_eq!(server.status_online(), 0);

    // Once the Status Response was sent, this socket can only Ping/close.
    // It must not be upgraded to Login or Play by a subsequent packet.
    let mut status = server.connect();
    status
        .write_all(&handshake(server.port, "localhost", 1))
        .unwrap();
    status.write_all(&frame(0, &[])).unwrap();
    assert_eq!(receive(&mut status).0, 0);
    status
        .write_all(&frame(0, &mc_string("RustTester")))
        .unwrap();
    must_close(status);
    assert_eq!(server.status_online(), 0);

    // Valid Handshake->Login disallows Status Ping and any Play packet.
    bad_login(&server, &frame(1, &0i64.to_be_bytes()));
    bad_login(&server, &frame(4, &[0; 33]));

    // Pipelining a whitelisted-looking Play mutation behind an unapproved
    // identity must not create a session or enter the game dispatcher.
    let mut unauthenticated = server.connect();
    let mut pipelined = handshake(server.port, "localhost", 2);
    pipelined.extend_from_slice(&frame(0, &mc_string("NotAllowed")));
    pipelined.extend_from_slice(&frame(8, &[0; 15]));
    unauthenticated.write_all(&pipelined).unwrap();
    let (id, _) = receive(&mut unauthenticated);
    assert_eq!(id, 0, "unapproved identity must receive Login Disconnect");
    must_close(unauthenticated);
    assert_eq!(server.status_online(), 0);

    // The invalid sessions must not poison subsequent successful admission.
    let valid = server.login("RustTester");
    server.wait_online(1);
    drop(valid);
    server.wait_online(0);
}

#[test]
fn add005_duplicate_login_does_not_replace_active_play_session() {
    let server = Server::launch();
    let mut first = server.login("RustTester");
    server.wait_online(1);

    // One identity may have only one admitted Play session. A simultaneous
    // second Login receives a Login Disconnect, never Login Success.
    let mut duplicate = server.connect();
    duplicate
        .write_all(&handshake(server.port, "localhost", 2))
        .unwrap();
    duplicate
        .write_all(&frame(0, &mc_string("RustTester")))
        .unwrap();
    let (id, _) = receive(&mut duplicate);
    assert_eq!(id, 0, "duplicate login must not enter Play");
    must_close(duplicate);
    server.wait_online(1);

    // The original player must remain authenticated and connected.
    first.write_all(&frame(0, &0i32.to_be_bytes())).unwrap();
    server.wait_online(1);
    drop(first);
    server.wait_online(0);
}

#[test]
fn add011_two_simultaneous_tcp_logins_have_exactly_one_play_owner() {
    use std::sync::{Arc, Barrier};

    let server = Server::launch();
    let mut sockets = Vec::new();
    for _ in 0..2 {
        let mut stream = server.connect();
        stream
            .write_all(&handshake(server.port, "localhost", 2))
            .unwrap();
        sockets.push(stream);
    }
    let barrier = Arc::new(Barrier::new(2));
    let threads: Vec<_> = sockets
        .into_iter()
        .map(|mut socket| {
            let start = Arc::clone(&barrier);
            thread::spawn(move || -> io::Result<(u32, TcpStream)> {
                start.wait();
                socket.write_all(&frame(0, &mc_string("RustTester")))?;
                let packet = read_frame(&mut socket)?;
                let mut input = packet.as_slice();
                let packet_id = read_varint(&mut input)?;
                Ok((packet_id, socket))
            })
        })
        .collect();
    let mut results: Vec<_> = threads
        .into_iter()
        .map(|join| join.join().expect("simultaneous login worker panicked"))
        .collect::<io::Result<Vec<_>>>()
        .unwrap_or_else(|error| {
            panic!(
                "simultaneous login TCP receive failed: {error}\nserver stderr:\n{}",
                server.diagnostics()
            )
        });
    results.sort_by_key(|(packet_id, _)| *packet_id);
    assert_eq!(
        results
            .iter()
            .map(|(packet_id, _)| *packet_id)
            .collect::<Vec<_>>(),
        vec![0, 2],
        "one Login Disconnect and one Login Success are required",
    );

    let rejected = results.remove(0).1;
    must_close(rejected);
    let mut owner = results.remove(0).1;
    server.wait_online(1);
    // The losing connection cannot replace or kick the admitted session.
    owner.write_all(&frame(0, &0i32.to_be_bytes())).unwrap();
    server.wait_online(1);
    drop(owner);
    server.wait_online(0);

    // Only after the owner exits may the identity be admitted again.
    let replacement = server.login("RustTester");
    server.wait_online(1);
    drop(replacement);
    server.wait_online(0);
}

#[test]
fn add012_reconnect_never_allows_old_socket_to_overwrite_new_inventory_save() {
    let server = Server::launch();
    let inventory_path = server.dir.join("players/rusttester.inventory.json");

    let join_play = |socket: &mut TcpStream| {
        socket
            .set_read_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            assert!(Instant::now() < deadline, "server did not complete Join");
            if receive(socket).0 == 0x08 {
                return;
            }
        }
    };

    let write_slot = |socket: &mut TcpStream, id: i16, count: u8| {
        let mut item = 36i16.to_be_bytes().to_vec();
        item.extend_from_slice(&id.to_be_bytes());
        item.push(count);
        item.extend_from_slice(&0i16.to_be_bytes());
        item.push(0); // no NBT: single TAG_End byte
        socket.write_all(&frame(0x10, &item)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            assert!(
                Instant::now() < deadline,
                "Creative SetSlot not acknowledged"
            );
            let (packet_id, body) = receive(socket);
            if packet_id == 0x2f && body.starts_with(&[0, 0, 36]) {
                assert_eq!(&body[3..5], &id.to_be_bytes());
                assert_eq!(body[5], count);
                return;
            }
        }
    };

    let mut previous = server.login("RustTester");
    join_play(&mut previous);
    write_slot(&mut previous, 1, 3);
    let mut stale = previous.try_clone().unwrap();
    previous.shutdown(Shutdown::Both).unwrap();
    drop(previous);
    server.wait_online(0);

    let first: Value = serde_json::from_slice(&fs::read(&inventory_path).unwrap()).unwrap();
    assert_eq!(first["slots"][36]["id"], 1);
    assert_eq!(first["slots"][36]["count"], 3);

    let mut current = server.login("RustTester");
    join_play(&mut current);
    write_slot(&mut current, 4, 7);
    server.wait_online(1);

    // Even though the old TCP handle still exists locally, the socket has
    // been shut down and cannot enqueue a stale Creative inventory mutation.
    assert!(stale
        .write_all(&frame(0x10, &[0, 36, 0, 1, 64, 0, 0, 0]))
        .is_err());
    current.shutdown(Shutdown::Both).unwrap();
    drop(current);
    server.wait_online(0);

    let saved: Value = serde_json::from_slice(&fs::read(&inventory_path).unwrap()).unwrap();
    assert_eq!(saved["slots"][36]["id"], 4);
    assert_eq!(saved["slots"][36]["count"], 7);
}

#[test]
fn add004_protocol_version_and_255_character_hostname_boundaries() {
    let server = Server::launch();
    // Both sides of Protocol 5 must fail closed as a Login Disconnect,
    // without admitting a player or preventing a following valid login.
    for version in [4, 6] {
        let mut socket = server.connect();
        socket
            .write_all(&handshake_version(server.port, "localhost", 2, version))
            .unwrap();
        let (id, data) = receive(&mut socket);
        assert_eq!(id, 0, "wrong protocol must yield Login Disconnect");
        let mut reason = Cursor::new(&data);
        assert!(reason.read_string(512).unwrap().contains("1.7.10"));
        reason.finish().unwrap();
        must_close(socket);
        assert_eq!(server.status_online(), 0);
    }

    // The vanilla 255-character Handshake hostname limit is inclusive.
    let mut status = server.connect();
    status
        .write_all(&handshake(server.port, &"h".repeat(255), 1))
        .unwrap();
    status.write_all(&frame(0, &[])).unwrap();
    assert_eq!(receive(&mut status).0, 0);
    drop(status);

    // A valid 16-character Login name must still be admitted after all
    // invalid connections. The 17-character rejection is checked below.
    let valid_login = server.login("LongName12345678");
    server.wait_online(1);
    drop(valid_login);
    server.wait_online(0);
}

#[test]
fn malformed_and_fragmented_protocol5_connections_are_isolated() {
    let server = Server::launch();
    assert_eq!(server.status_online(), 0);

    // #425 ADD-001: 6-byte VarInt must not allocate a payload.
    bad_handshake(&server, &[0x80, 0x80, 0x80, 0x80, 0x80, 0x00]);
    // #426 ADD-002: zero, negative and over-limit framed payloads.
    bad_handshake(&server, &[0]);
    bad_handshake(&server, &[0xff, 0xff, 0xff, 0xff, 0x0f]);
    bad_handshake(&server, &[0x81, 0x80, 0x40]); // 1 MiB + 1 bytes

    // #427 ADD-003: invalid multibyte Login name is a connection error.
    bad_login(&server, &frame(0, &[2, 0xc3, 0x28]));
    // Truncated UTF-8 on the declared Login username payload.
    bad_login(&server, &frame(0, &[3, 0xe3, 0x81]));
    // #428 ADD-004: too-long host and too-long Login username.
    bad_handshake(&server, &handshake(server.port, &"h".repeat(256), 2));
    bad_login(&server, &frame(0, &mc_string(&"X".repeat(17))));

    // #429 ADD-005: a Play packet cannot run in Status or Login state.
    let mut status = server.connect();
    status
        .write_all(&handshake(server.port, "localhost", 1))
        .unwrap();
    status.write_all(&frame(4, &[0; 33])).unwrap();
    must_close(status);
    bad_login(&server, &frame(4, &[0; 33]));
    // #430 ADD-006: a modern compressed-style packet is not Protocol 5.
    let mut status = server.connect();
    status
        .write_all(&handshake(server.port, "localhost", 1))
        .unwrap();
    status.write_all(&frame(0, &[0])).unwrap(); // extra data-length field
    must_close(status);

    // #434 ADD-010: one-byte TCP writes and back-to-back frames both login.
    let mut split = server.connect();
    for byte in handshake(server.port, "localhost", 2) {
        split.write_all(&[byte]).unwrap();
    }
    for byte in frame(0, &mc_string("LongName12345678")) {
        split.write_all(&[byte]).unwrap();
    }
    assert_eq!(receive(&mut split).0, 2);
    server.wait_online(1);
    drop(split);
    server.wait_online(0);

    let mut coalesced = server.connect();
    let mut bytes = handshake(server.port, "localhost", 2);
    bytes.extend_from_slice(&frame(0, &mc_string("RustTester")));
    coalesced.write_all(&bytes).unwrap();
    assert_eq!(receive(&mut coalesced).0, 2);
    server.wait_online(1);
    drop(coalesced);
    server.wait_online(0);

    // #432 ADD-008: non-finite world coordinates and rotations are fatal.
    let mut invalid_position = server.login("RustTester");
    let mut pos = Vec::new();
    for n in [f64::NAN, 65.0, 64.0, 0.5] {
        pos.extend_from_slice(&n.to_be_bytes());
    }
    pos.push(1); // onGround
    invalid_position.write_all(&frame(4, &pos)).unwrap();
    must_close(invalid_position);
    server.wait_online(0);

    let mut invalid_look = server.login("RustTester");
    let mut look = f32::INFINITY.to_be_bytes().to_vec();
    look.extend_from_slice(&0.0f32.to_be_bytes());
    look.push(1); // onGround
    invalid_look.write_all(&frame(5, &look)).unwrap();
    must_close(invalid_look);
    server.wait_online(0);

    // #433 ADD-009: unsolicited nonzero challenge responses are forbidden.
    let mut replay = server.login("RustTester");
    replay
        .write_all(&frame(0, &0x12345678i32.to_be_bytes()))
        .unwrap();
    must_close(replay);
    server.wait_online(0);

    // Valid clients continue to authenticate and remain unaffected.
    let final_login = server.login("RustTester");
    server.wait_online(1);
    // Graceful TCP half-close allows server to retire this one session.
    final_login.shutdown(Shutdown::Both).unwrap();
    server.wait_online(0);
}

fn next198_must_close(mut socket: TcpStream, label: &str) {
    // A single blocking read must not outlive the overall deadline.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut buf = [0; 65536];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "{label}: connection did not close");
        socket
            .set_read_timeout(Some(remaining.min(Duration::from_millis(200))))
            .unwrap();
        match socket.read(&mut buf) {
            Ok(0) => return,
            Ok(_) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
                ) =>
            {
                return
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) => {}
            Err(error) => panic!("{label}: unexpected socket error: {error}"),
        }
    }
}

fn next198_read_log(server: &Server) -> String {
    fs::read_to_string(&server.stderr_log).expect("failed to read test server diagnostics")
}

fn next198_receive_until(
    socket: &mut TcpStream,
    reader: &mut BufferedFrameReader,
    deadline: Instant,
    label: &str,
) -> (u32, Vec<u8>) {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "{label}: frame deadline exceeded");
        socket
            .set_read_timeout(Some(remaining.min(Duration::from_millis(200))))
            .unwrap();
        match reader.poll(socket) {
            Ok(Some(frame)) => {
                let mut input = frame.as_slice();
                let id = read_varint(&mut input).expect("invalid server packet ID");
                return (id, input.to_vec());
            }
            Ok(None) => {}
            Err(error) => panic!("{label}: server frame read failed: {error}"),
        }
    }
}

fn next198_wait_for_reject(server: &Server, before: &str, reason: &str, label: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let log = next198_read_log(server);
        let appended = log
            .strip_prefix(before)
            .expect("server diagnostic log was replaced");
        if appended
            .lines()
            .any(|line| line.contains("category=invalid_packet_or_state") && line.contains(reason))
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{label}: expected reject {reason:?} missing\n{appended}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn next198_wait_for_play_processing(socket: &mut TcpStream, label: &str) {
    let mut reader = BufferedFrameReader::new();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if next198_receive_until(socket, &mut reader, deadline, label).0 == 0x08 {
            break;
        }
    }
    // Confirm that the Play dispatcher processes valid packets after Join;
    // seeing S08 alone does not establish that it is accepting Play input.
    socket.write_all(&frame(0, &0i32.to_be_bytes())).unwrap();
    socket.write_all(&frame(1, &mc_string("/list"))).unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let (id, body) = next198_receive_until(socket, &mut reader, deadline, label);
        if id == 0x02 && has_utf16(&body, "Online (1)") {
            break;
        }
    }
}

#[test]
fn next198_existing_malformed_frame_seeds_are_isolated_in_each_protocol_state() {
    // These are existing hand-authored decoder regression seeds, not inputs
    // claimed to be found by a coverage-guided fuzzing campaign. Replay the
    // exact bytes at each session boundary through the actual server.
    let seeds: &[(&str, &[u8], Option<&str>)] = &[
        (
            "zero_length",
            include_bytes!("../../../fuzz/corpus/protocol5_frames/zero_length"),
            Some("invalid frame size"),
        ),
        (
            "excess_varint",
            include_bytes!("../../../fuzz/corpus/protocol5_frames/excess_varint"),
            Some("invalid fifth VarInt byte"),
        ),
        (
            "invalid_fifth_byte",
            include_bytes!("../../../fuzz/corpus/protocol5_frames/invalid_fifth_byte"),
            Some("invalid fifth VarInt byte"),
        ),
        (
            "oversize_frame_header",
            include_bytes!("../../../fuzz/corpus/protocol5_frames/oversize_frame_header"),
            Some("invalid frame size"),
        ),
        // This seed needs EOF, otherwise it is a legal partial frame and the
        // server must wait for the remainder.
        (
            "truncated_frame",
            include_bytes!("../../../fuzz/corpus/protocol5_frames/truncated_frame"),
            None,
        ),
    ];
    assert_eq!(seeds[0].1, &[0x00]);
    assert_eq!(seeds[1].1, &[0x80, 0x80, 0x80, 0x80, 0x80, 0x00]);
    assert_eq!(seeds[2].1, &[0x80, 0x80, 0x80, 0x80, 0x10]);
    assert_eq!(seeds[3].1, &[0xff, 0xff, 0xff, 0xff, 0x0f]);
    assert_eq!(seeds[4].1, &[0x81, 0x01, 0x01]);
    for state in [
        "handshake",
        "status",
        "status_after_response",
        "login",
        "play",
    ] {
        // Each server sees four logged invalid frames, below the per-process
        // diagnostic budget. The fifth case observes EOF only.
        let mut server = Server::launch();
        assert_eq!(server.status_online(), 0);
        let valid = server.login("RustTester");
        server.wait_online(1);
        drop(valid);
        server.wait_online(0);
        let control_log = next198_read_log(&server);
        assert!(
            !control_log.contains("category=invalid_packet_or_state"),
            "{state}: valid baseline produced an invalid-packet diagnostic\n{control_log}"
        );
        for &(label, bytes, reason) in seeds {
            let started = Instant::now();
            let mut socket = match state {
                "play" => {
                    let mut socket = server.login("RustTester");
                    next198_wait_for_play_processing(&mut socket, label);
                    socket
                }
                _ => {
                    let mut socket = server.connect();
                    if state != "handshake" {
                        let next = if state == "login" { 2 } else { 1 };
                        socket
                            .write_all(&handshake(server.port, "localhost", next))
                            .unwrap();
                    }
                    if state == "status_after_response" {
                        socket.write_all(&frame(0, &[])).unwrap();
                        let mut reader = BufferedFrameReader::new();
                        let deadline = Instant::now() + Duration::from_secs(5);
                        assert_eq!(
                            next198_receive_until(&mut socket, &mut reader, deadline, label).0,
                            0,
                            "{state}/{label}"
                        );
                    }
                    socket
                }
            };
            let before = next198_read_log(&server);
            socket.write_all(bytes).unwrap();
            if reason.is_none() {
                socket.shutdown(Shutdown::Write).unwrap();
            }
            next198_must_close(socket, label);
            if let Some(reason) = reason {
                // status() maps all non-EOF/non-timeout ping failures to its
                // own diagnostic instead of preserving the decoder message.
                let expected = if state == "status_after_response" {
                    "bad status ping"
                } else {
                    reason
                };
                next198_wait_for_reject(&server, &before, expected, label);
                eprintln!("{state}/{label}: invalid diagnostic {expected:?} observed");
            } else {
                eprintln!("{state}/{label}: close after write-half EOF observed (no reject reason asserted)");
            }
            if state == "play" {
                server.wait_online(0);
            }
            assert_eq!(
                server.status_online(),
                0,
                "{state}/{label}: server unavailable"
            );
            assert!(
                server.child.try_wait().unwrap().is_none(),
                "{state}/{label}: server exited"
            );
            let log = next198_read_log(&server);
            assert!(
                !log.contains("panicked at"),
                "{state}/{label}: worker panicked\n{log}"
            );
            if state == "play" {
                eprintln!("{state}/{label}: elapsed {:?}", started.elapsed());
            }
        }
        // Admission still works after every state-specific sweep.
        let valid = server.login("RustTester");
        server.wait_online(1);
        drop(valid);
        server.wait_online(0);
    }
}

#[test]
fn next198_status_request_seed_is_valid_in_status_but_rejected_in_play() {
    // This exact two-byte seed is a complete valid Status Request, but in Play
    // the same packet id is KeepAlive and lacks its required four-byte body.
    // It is an existing hand-authored seed, not a fuzzer-discovered crash.
    let request = include_bytes!("../../../fuzz/corpus/protocol5_frames/valid_status_request");
    assert_eq!(request, &[0x01, 0x00]);
    let mut server = Server::launch();
    let mut status = server.connect();
    status
        .write_all(&handshake(server.port, "localhost", 1))
        .unwrap();
    status.write_all(request).unwrap();
    let mut status_reader = BufferedFrameReader::new();
    let (id, payload) = next198_receive_until(
        &mut status,
        &mut status_reader,
        Instant::now() + Duration::from_secs(5),
        "Status response",
    );
    assert_eq!(id, 0);
    let mut cursor = Cursor::new(&payload);
    let response: Value = serde_json::from_str(&cursor.read_string(65536).unwrap()).unwrap();
    cursor.finish().unwrap();
    assert_eq!(response["version"]["protocol"], 5);
    let token = 0x1234_5678_1020_3040i64.to_be_bytes();
    status.write_all(&frame(1, &token)).unwrap();
    assert_eq!(
        next198_receive_until(
            &mut status,
            &mut status_reader,
            Instant::now() + Duration::from_secs(5),
            "Status pong"
        ),
        (1, token.to_vec())
    );
    drop(status);

    let mut play = server.login("RustTester");
    next198_wait_for_play_processing(&mut play, "status seed in Play");
    let before = next198_read_log(&server);
    play.write_all(request).unwrap();
    next198_must_close(play, "status seed in Play");
    next198_wait_for_reject(&server, &before, "short packet", "status seed in Play");
    server.wait_online(0);
    assert_eq!(server.status_online(), 0);
    assert!(server.child.try_wait().unwrap().is_none(), "server exited");
    let log = next198_read_log(&server);
    assert!(!log.contains("panicked at"), "worker panicked\n{log}");
    let valid = server.login("RustTester");
    server.wait_online(1);
    drop(valid);
    server.wait_online(0);
}

#[test]
fn next198_status_after_response_counts_invalid_frames_but_not_idle() {
    // Each process sees one invalid frame or a silent idle control, never
    // both. Shutdown flushes the server's existing malformed-frame counter.
    // An idle WouldBlock mapped to "bad status ping" cannot increase it.
    // Attribution assumes no third party sends malformed traffic to the
    // fresh loopback listener while this test owns its ephemeral port.
    let cases: &[(&str, Option<&[u8]>)] = &[
        (
            "zero_length",
            Some(include_bytes!(
                "../../../fuzz/corpus/protocol5_frames/zero_length"
            )),
        ),
        (
            "excess_varint",
            Some(include_bytes!(
                "../../../fuzz/corpus/protocol5_frames/excess_varint"
            )),
        ),
        (
            "invalid_fifth_byte",
            Some(include_bytes!(
                "../../../fuzz/corpus/protocol5_frames/invalid_fifth_byte"
            )),
        ),
        (
            "oversize_frame_header",
            Some(include_bytes!(
                "../../../fuzz/corpus/protocol5_frames/oversize_frame_header"
            )),
        ),
        ("idle", None),
    ];
    for &(label, invalid) in cases {
        let mut server = Server::launch_with_console(true);
        let mut status = server.connect();
        status
            .write_all(&handshake(server.port, "localhost", 1))
            .unwrap();
        status.write_all(&frame(0, &[])).unwrap();
        let mut reader = BufferedFrameReader::new();
        let (id, body) = next198_receive_until(
            &mut status,
            &mut reader,
            Instant::now() + Duration::from_secs(5),
            label,
        );
        assert_eq!(id, 0, "{label}: expected Status response");
        let mut cursor = Cursor::new(&body);
        let response: Value = serde_json::from_str(&cursor.read_string(65536).unwrap()).unwrap();
        cursor.finish().unwrap();
        assert_eq!(response["version"]["protocol"], 5);
        if let Some(invalid) = invalid {
            status.write_all(invalid).unwrap();
        }
        next198_must_close(status, label);
        assert!(
            server.child.try_wait().unwrap().is_none(),
            "{label}: server exited"
        );
        server
            .child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(b"/stop\n")
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(25);
        let exit = loop {
            if let Some(exit) = server.child.try_wait().unwrap() {
                break exit;
            }
            assert!(
                Instant::now() < deadline,
                "{label}: graceful stop timed out"
            );
            thread::sleep(Duration::from_millis(20));
        };
        assert!(exit.success(), "{label}: graceful stop failed: {exit}");
        let path = server.dir.join("security.packets.jsonl");
        let raw = fs::read_to_string(path).expect("packet stats missing");
        let row: Value = serde_json::from_str(raw.trim_end()).expect("invalid packet stats JSON");
        let count = row["rejects"]["malformed_frame"]
            .as_u64()
            .expect("malformed-frame count missing");
        assert_eq!(
            count,
            if invalid.is_some() { 1 } else { 0 },
            "{label}: incorrect malformed-frame count"
        );
        let log = next198_read_log(&server);
        assert!(
            !log.contains("panicked at"),
            "{label}: worker panicked\n{log}"
        );
        eprintln!("status_after_response/{label}: malformed_frame={count}");
    }
}

#[test]
fn vanilla_1710_terrain_loading_keepalives_preserve_challenge_validation() {
    let server = Server::launch();
    let mut socket = server.login("RustTester");
    server.wait_online(1);

    // GuiDownloadTerrain in vanilla 1.7.10 sends new C00PacketKeepAlive()
    // (the default ID 0), even before receiving any S00 challenge.
    // These packets are not a heartbeat reply and must not disconnect.
    for _ in 0..3 {
        socket.write_all(&frame(0, &0i32.to_be_bytes())).unwrap();
        server.wait_online(1);
    }

    // Wait for a real server-issued challenge (about 10 seconds); drain
    // normal Play packets while reading from the same Protocol 5 TCP stream.
    socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let challenge = loop {
        assert!(Instant::now() < deadline, "no server KeepAlive challenge");
        let (id, payload) = receive(&mut socket);
        if id == 0 {
            break payload;
        }
    };
    assert_eq!(challenge.len(), 4);
    assert_ne!(challenge, 0i32.to_be_bytes());

    // The loading screen may continue sending ID 0 after a challenge.
    // Only an exact matching reply can acknowledge the challenge.
    socket.write_all(&frame(0, &0i32.to_be_bytes())).unwrap();
    socket.write_all(&frame(0, &challenge)).unwrap();
    server.wait_online(1);

    // A second answer to the same challenge is a replay and is rejected.
    socket.write_all(&frame(0, &challenge)).unwrap();
    must_close(socket);
    server.wait_online(0);
}

#[test]
fn keepalive_challenge_allows_full_response_timeout() {
    let server = Server::launch();
    let mut socket = server.login("RustTester");
    server.wait_online(1);
    socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let challenge = loop {
        assert!(Instant::now() < deadline, "no server KeepAlive challenge");
        let (id, payload) = receive(&mut socket);
        if id == 0 {
            break payload;
        }
    };

    // Keep ordinary player traffic flowing while delaying the answer. A
    // challenge sent ten seconds after the last pong must still have the full
    // 40-second reply window; the previous check expired after ~30 s.
    for _ in 0..32 {
        socket.write_all(&frame(3, &[1])).unwrap();
        thread::sleep(Duration::from_secs(1));
    }
    assert_eq!(server.status_online(), 1, "challenge expired too early");
    socket.write_all(&frame(0, &challenge)).unwrap();

    // A new challenge proves the late response was actually accepted, rather
    // than merely leaving the session open until the original timeout.
    let next_deadline = Instant::now() + Duration::from_secs(15);
    let next_challenge = loop {
        assert!(
            Instant::now() < next_deadline,
            "late reply was not accepted"
        );
        let (id, payload) = receive(&mut socket);
        if id == 0 {
            break payload;
        }
    };
    assert_ne!(next_challenge, challenge);
    socket.write_all(&frame(0, &next_challenge)).unwrap();
    assert_eq!(server.status_online(), 1);
}

/// Does the frame body contain the given text as UTF-16BE units (1.7.10 wire strings)?
fn has_utf16(body: &[u8], marker: &str) -> bool {
    let needle: Vec<u8> = marker.encode_utf16().flat_map(u16::to_be_bytes).collect();
    body.windows(needle.len()).any(|w| w == needle)
}
