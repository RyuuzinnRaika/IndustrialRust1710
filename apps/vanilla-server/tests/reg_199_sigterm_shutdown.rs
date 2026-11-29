//! REG-199 / #835: POSIX SIGTERM must use the same durable drain as /stop.
//! Only disposable worlds and loopback sockets are used. Not a deterministic
//! journal mid-rename fault injection; journal crash recovery is tested separately.
#![cfg(target_os = "linux")]

use legacy_protocol::{read_frame, read_varint, write_string, write_varint};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct Server {
    process: Child,
    stdout: PathBuf,
    stderr: PathBuf,
}

impl Server {
    fn launch(world: &Path, whitelist: &Path, scratch: &Path, name: &str) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_vanilla-server"));
        command
            .args(["--bind", "127.0.0.1:0", "--world"])
            .arg(world)
            .arg("--whitelist")
            .arg(whitelist);
        Self::spawn(command, scratch, name)
    }

    fn spawn(mut command: Command, scratch: &Path, name: &str) -> Self {
        let stdout = scratch.join(format!("{name}.stdout.log"));
        let stderr = scratch.join(format!("{name}.stderr.log"));
        let process = command
            .stdin(Stdio::piped())
            .stdout(Stdio::from(File::create(&stdout).unwrap()))
            .stderr(Stdio::from(File::create(&stderr).unwrap()))
            .spawn()
            .unwrap();
        Self {
            process,
            stdout,
            stderr,
        }
    }

    fn command(&mut self, text: &str) {
        self.process
            .stdin
            .as_mut()
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
    }

    fn wait_for_log(&mut self, needle: &str) {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let contents = fs::read_to_string(&self.stdout).unwrap_or_default();
            if contents.contains(needle) {
                return;
            }
            if let Some(status) = self.process.try_wait().unwrap() {
                let errors = fs::read_to_string(&self.stderr).unwrap_or_default();
                panic!("server exited before {needle:?}: {status}; stderr: {errors}");
            }
            assert!(
                Instant::now() < deadline,
                "server never printed {needle:?}; logs: {} and {}",
                self.stdout.display(),
                self.stderr.display()
            );
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn wait_for_exit(&mut self) -> ExitStatus {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(status) = self.process.try_wait().unwrap() {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "server did not finish shutdown; logs: {} and {}",
                self.stdout.display(),
                self.stderr.display()
            );
            thread::sleep(Duration::from_millis(25));
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if self.process.try_wait().ok().flatten().is_none() {
            let _ = self.process.kill();
            let _ = self.process.wait();
        }
    }
}

fn send_sigterm(pid: u32) -> io::Result<()> {
    let status = Command::new("kill")
        .arg("-TERM")
        .arg(pid.to_string())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!("kill -TERM failed: {status}")))
    }
}

#[test]
fn sigterm_drains_console_save_then_restarts_without_losing_world_edit() {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let scratch = std::env::temp_dir().join(format!(
        "ir1710-reg199-sigterm-{}-{stamp}",
        std::process::id()
    ));
    // Never reuse or delete a pre-existing world on test startup.
    fs::create_dir(&scratch).unwrap();
    let world = scratch.join("flat.irw");
    let whitelist = scratch.join("whitelist.json");
    fs::write(&whitelist, r#"[{"name":"RustTester"}]"#).unwrap();

    let mut first = Server::launch(&world, &whitelist, &scratch, "sigterm");
    first.wait_for_log("listening on");
    // The live console intentionally keeps stdin open and blocked after this
    // command, so SIGTERM must not deadlock while joining the console worker.
    first.command("/setblock 2 70 2 stone\n");
    first.wait_for_log("Block set at 2 70 2");
    send_sigterm(first.process.id()).unwrap();
    let status = first.wait_for_exit();
    assert!(
        status.success(),
        "SIGTERM must drain and exit successfully; stderr: {}",
        fs::read_to_string(&first.stderr).unwrap_or_default()
    );
    assert!(
        fs::read_to_string(&first.stdout)
            .unwrap()
            .contains("Server safely stopped;"),
        "SIGTERM did not reach durable shutdown"
    );
    drop(first);
    assert!(world.is_file(), "the persisted IRW world is missing");
    assert!(
        matches!(
            fs::symlink_metadata(scratch.join("flat.pending-txn.json")),
            Err(error) if error.kind() == io::ErrorKind::NotFound
        ),
        "pending redo must have been resolved before clean exit"
    );

    let mut second = Server::launch(&world, &whitelist, &scratch, "restarted");
    second.wait_for_log("listening on");
    second.command("/testforblock 2 70 2 stone\n");
    second.wait_for_log("testforblock: matched stone at 2 70 2");
    second.command("/stop\n");
    assert!(second.wait_for_exit().success(), "restart /stop failed");
    drop(second);
    fs::remove_dir_all(scratch).unwrap();
}

/// The wrapper expects a release binary at a fixed relative path. Use a copy
/// of Cargo's test-built server there; this checks launcher behavior without
/// running Cargo recursively or touching the real installation.
struct LauncherFixture(PathBuf);

impl LauncherFixture {
    fn new() -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "ir1710-add082-launcher-{}-{stamp}",
            std::process::id()
        ));
        fs::create_dir(&root).unwrap();
        let fixture = Self(root);
        fs::write(
            fixture.0.join("run-ubuntu.sh"),
            include_bytes!("../../../run-ubuntu.sh"),
        )
        .unwrap();
        fs::create_dir_all(fixture.0.join("target/release")).unwrap();
        fs::create_dir(fixture.0.join("world")).unwrap();
        fs::copy(env!("CARGO_BIN_EXE_vanilla-server"), fixture.binary()).unwrap();
        fixture
    }

    fn binary(&self) -> PathBuf {
        self.0.join("target/release/vanilla-server")
    }

    fn command(&self) -> Command {
        let mut command = Command::new("bash");
        command.arg(self.0.join("run-ubuntu.sh"));
        command
    }

    fn start(&self, label: &str) -> Server {
        let mut command = self.command();
        command.args(["--bind", "127.0.0.1:0"]); // exercise the default world/flat.irw path
        Server::spawn(command, &self.0, label)
    }
}

impl Drop for LauncherFixture {
    fn drop(&mut self) {
        if thread::panicking() {
            eprintln!("retaining test logs in {}", self.0.display());
        } else {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

fn send_frame(stream: &mut TcpStream, id: u32, body: &[u8]) {
    let mut payload = Vec::new();
    write_varint(id, &mut payload);
    payload.extend_from_slice(body);
    let mut frame = Vec::new();
    write_varint(u32::try_from(payload.len()).unwrap(), &mut frame);
    frame.extend_from_slice(&payload);
    stream.write_all(&frame).unwrap();
}

fn receive_frame(stream: &mut TcpStream) -> (u32, Vec<u8>) {
    let payload = read_frame(stream).unwrap();
    let mut body = payload.as_slice();
    let id = read_varint(&mut body).unwrap();
    (id, body.to_vec())
}

fn wait_packet(stream: &mut TcpStream, expected: u32) -> Vec<u8> {
    for _ in 0..256 {
        let (id, body) = receive_frame(stream);
        if id == expected {
            return body;
        }
    }
    panic!("expected Protocol 5 packet {expected:#x}");
}

#[test]
fn add082_ubuntu_launcher_sigterm_disconnects_and_restores_world() {
    let fixture = LauncherFixture::new();
    fs::write(
        fixture.0.join("whitelist.json"),
        r#"[{"name":"RustTester"}]"#,
    )
    .unwrap();
    let mut server = fixture.start("launcher-sigterm");
    server.wait_for_log("listening on ");
    let output = fs::read_to_string(&server.stdout).unwrap();
    let address: SocketAddr = output
        .lines()
        .find_map(|line| {
            let (_, address) = line.split_once("listening on ")?;
            address.split_whitespace().next()?.parse().ok()
        })
        .expect("missing concrete listener address");
    assert!(address.ip().is_loopback() && address.port() != 0);
    assert_eq!(
        fs::read_link(format!("/proc/{}/exe", server.process.id())).unwrap(),
        fixture.binary().canonicalize().unwrap(),
        "launcher PID must belong to the server before SIGTERM",
    );

    let mut player = TcpStream::connect_timeout(&address, Duration::from_secs(3)).unwrap();
    player
        .set_read_timeout(Some(Duration::from_secs(8)))
        .unwrap();
    player
        .set_write_timeout(Some(Duration::from_secs(8)))
        .unwrap();
    let mut handshake = Vec::new();
    write_varint(5, &mut handshake);
    write_string("localhost", &mut handshake).unwrap();
    handshake.extend_from_slice(&address.port().to_be_bytes());
    write_varint(2, &mut handshake);
    send_frame(&mut player, 0, &handshake);
    let mut login = Vec::new();
    write_string("RustTester", &mut login).unwrap();
    send_frame(&mut player, 0, &login);
    assert_eq!(receive_frame(&mut player).0, 2, "Login Success");
    wait_packet(&mut player, 0x01); // Join Game
    wait_packet(&mut player, 0x08); // Player Position And Look

    server.command("/setblock 2 70 2 stone\n");
    server.wait_for_log("Block set at 2 70 2");
    send_sigterm(server.process.id()).unwrap();
    let disconnect = wait_packet(&mut player, 0x40);
    assert!(String::from_utf8_lossy(&disconnect).contains("Server shutting down"));
    assert_eq!(player.read(&mut [0u8]).unwrap(), 0, "expected EOF");
    assert_eq!(
        server.wait_for_exit().code(),
        Some(0),
        "shutdown stderr: {}",
        fs::read_to_string(&server.stderr).unwrap_or_default(),
    );
    assert!(fs::read_to_string(&server.stdout)
        .unwrap()
        .contains("Server safely stopped;"));
    assert!(fixture.0.join("world/flat.irw").is_file());
    assert!(fixture.0.join("world/players/rusttester.dat").is_file());
    assert!(
        matches!(fs::symlink_metadata(fixture.0.join("world/flat.pending-txn.json")),
        Err(err) if err.kind() == io::ErrorKind::NotFound)
    );

    let mut second = fixture.start("launcher-restarted");
    second.wait_for_log("listening on ");
    second.command("/testforblock 2 70 2 stone\n");
    second.wait_for_log("testforblock: matched stone at 2 70 2");
    second.command("/stop\n");
    assert_eq!(second.wait_for_exit().code(), Some(0));
}

#[test]
fn add082_ubuntu_launcher_propagates_binary_failure_status() {
    let fixture = LauncherFixture::new();
    let mut preflight = Server::spawn(fixture.command(), &fixture.0, "launcher-preflight");
    assert_eq!(preflight.wait_for_exit().code(), Some(1));
    assert!(fs::read_to_string(&preflight.stderr)
        .unwrap()
        .contains("Missing/invalid whitelist.json"));

    let whitelist = fixture.0.join("whitelist.json");
    fs::write(&whitelist, r#"[{"name":"RustTester"}]"#).unwrap();
    let args = ["--bind", "not-an-address", "--world", "flat.irw"];
    let mut direct = Command::new(fixture.binary());
    direct
        .current_dir(&fixture.0)
        .arg("--whitelist")
        .arg(whitelist)
        .args(args);
    let mut direct = Server::spawn(direct, &fixture.0, "direct-invalid-bind");
    let mut wrapped = fixture.command();
    wrapped.args(args);
    let mut wrapped = Server::spawn(wrapped, &fixture.0, "launcher-invalid-bind");
    let direct_code = direct
        .wait_for_exit()
        .code()
        .expect("expected ordinary failure");
    assert_ne!(direct_code, 0);
    assert_eq!(wrapped.wait_for_exit().code(), Some(direct_code));
    assert!(fs::read_to_string(&wrapped.stdout)
        .unwrap()
        .contains("Starting IndustrialRust1710"));
    assert_eq!(
        fs::read(&direct.stderr).unwrap(),
        fs::read(&wrapped.stderr).unwrap()
    );
}
