//! ADD-100 / #525: a startup banner is emitted only for a loaded world
//! and bound listener. A real Protocol 5 Status and Ping on that exact
//! child-owned endpoint confirm it is usable, not merely a TCP socket.

use legacy_protocol::{read_frame, read_varint, write_frame, write_string, write_varint};
use std::fs;
use std::io::Write;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

const BANNER: &str = "IndustrialRust1710: listening on ";

struct Fixture {
    root: PathBuf,
    child: Option<Child>,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let root =
            std::env::temp_dir().join(format!("ir1710-readiness-{}-{tag}", std::process::id()));
        fs::create_dir(&root).unwrap();
        fs::write(root.join("world.irw"), b"IRW1\0\0\0\0").unwrap();
        fs::write(root.join("whitelist.json"), r#"[{"name":"ReadyTester"}]"#).unwrap();
        Self { root, child: None }
    }

    fn start(&mut self, address: SocketAddr) {
        let stdout = fs::File::create(self.root.join("stdout")).unwrap();
        let stderr = fs::File::create(self.root.join("stderr")).unwrap();
        self.child = Some(
            Command::new(env!("CARGO_BIN_EXE_vanilla-server"))
                .args(["--bind", &address.to_string(), "--world"])
                .arg(self.root.join("world.irw"))
                .arg("--whitelist")
                .arg(self.root.join("whitelist.json"))
                .stdin(Stdio::piped())
                .stdout(Stdio::from(stdout))
                .stderr(Stdio::from(stderr))
                .spawn()
                .unwrap(),
        );
    }

    fn exit(&mut self) -> ExitStatus {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(code) = self.child.as_mut().unwrap().try_wait().unwrap() {
                return code;
            }
            assert!(Instant::now() < deadline, "child did not exit");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn stop(&mut self) {
        self.child
            .as_mut()
            .unwrap()
            .stdin
            .take()
            .unwrap()
            .write_all(b"/stop\n")
            .unwrap();
        assert!(self.exit().success());
    }

    fn output(&self, stream: &str) -> String {
        String::from_utf8_lossy(&fs::read(self.root.join(stream)).unwrap()).into_owned()
    }

    fn ready(&mut self) -> SocketAddr {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let log = self.output("stdout");
            if let Some(addr) = log.lines().find_map(|line| {
                line.strip_prefix(BANNER)?
                    .split_once(' ')?
                    .0
                    .parse::<SocketAddr>()
                    .ok()
            }) {
                assert!(addr.ip().is_loopback() && addr.port() != 0);
                return addr;
            }
            assert!(
                self.child.as_mut().unwrap().try_wait().unwrap().is_none()
                    && Instant::now() < deadline,
                "no bound listener reported; stdout={log:?}; stderr={:?}",
                self.output("stderr")
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            if child.try_wait().ok().flatten().is_none() {
                let _ = child.kill();
            }
            let _ = child.wait();
        }
        if std::thread::panicking() {
            eprintln!("retained readiness fixture: {}", self.root.display());
        } else {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
}

#[test]
fn add100_reported_listener_answers_status_and_ping() {
    let mut fixture = Fixture::new("ready");
    fixture.start(SocketAddr::from(([127, 0, 0, 1], 0)));
    let address = fixture.ready();
    let mut connection = TcpStream::connect_timeout(&address, Duration::from_secs(3)).unwrap();
    let timeout = Some(Duration::from_secs(3));
    connection.set_read_timeout(timeout).unwrap();
    connection.set_write_timeout(timeout).unwrap();

    let mut handshake = vec![0];
    write_varint(5, &mut handshake);
    write_string("127.0.0.1", &mut handshake).unwrap();
    handshake.extend_from_slice(&address.port().to_be_bytes());
    write_varint(1, &mut handshake);
    write_frame(&mut connection, &handshake).unwrap();
    write_frame(&mut connection, &[0]).unwrap();
    let response = read_frame(&mut connection).unwrap();
    let mut payload = response.as_slice();
    assert_eq!(read_varint(&mut payload).unwrap(), 0);
    // Status JSON is a 1.7.10 string: varshort UTF-16BE byte count + units.
    let mut cursor = legacy_protocol::Cursor::new(payload);
    let text = cursor.read_string(65536).expect("status JSON string");
    cursor.finish().expect("status frame has no trailer");
    let status: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(status["version"]["protocol"], 5);
    assert_eq!(status["players"]["online"], 0);

    let token = 525i64.to_be_bytes();
    let mut ping = vec![1];
    ping.extend_from_slice(&token);
    write_frame(&mut connection, &ping).unwrap();
    assert_eq!(read_frame(&mut connection).unwrap(), ping);
    drop(connection);
    fixture.stop();
}

#[test]
fn add100_failed_storage_load_or_bind_never_announces_ready() {
    let mut malformed = Fixture::new("bad-storage");
    // Brewers load late, after the valid IRW itself, but before the bind.
    let brewer = malformed.root.join("world.brewers.json");
    fs::write(&brewer, b"not json").unwrap();
    malformed.start(SocketAddr::from(([127, 0, 0, 1], 0)));
    assert!(!malformed.exit().success());
    assert!(!malformed.output("stdout").contains(BANNER));
    assert!(malformed.output("stderr").contains("brewer JSON"));
    assert_eq!(fs::read(brewer).unwrap(), b"not json");

    // Keep the socket held for the full attempt: no probe-then-release race.
    let occupied = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let mut blocked = Fixture::new("busy-port");
    blocked.start(occupied.local_addr().unwrap());
    assert!(!blocked.exit().success());
    assert!(!blocked.output("stdout").contains(BANNER));
    assert!(
        !blocked.output("stderr").is_empty(),
        "startup failure must be visible to a script"
    );
}
