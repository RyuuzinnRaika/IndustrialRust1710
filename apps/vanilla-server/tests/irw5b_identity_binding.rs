//! IRW5-b (docs/73): the on-disk generator identity binding. A launch that
//! creates a world binds `<stem>.generator.json` create-only with exactly
//! `{"v":1,"generator":"irw4"}`; a stored world without one stays unbound
//! forever; forged, disagreeing or `vanilla` bindings refuse before this
//! launch writes anything (no session.lock, no admin JSON, no world bytes).

use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const BANNER: &str = "IndustrialRust1710: listening on ";
const EXACT_BINDING: &[u8] = b"{\"v\":1,\"generator\":\"irw4\"}";
const MINIMAL_WORLD: &[u8] = b"IRW1\0\0\0\0";

struct Fixture {
    root: PathBuf,
    child: Option<Child>,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "industrialrust-irw5b-{}-{now}-{tag}",
            std::process::id()
        ));
        fs::create_dir(&root).expect("unique scratch root");
        fs::write(root.join("whitelist.json"), r#"[{"name":"BindingTester"}]"#).unwrap();
        Self { root, child: None }
    }

    fn world(&self) -> PathBuf {
        self.root.join("world.irw")
    }

    fn sidecar(&self) -> PathBuf {
        self.world().with_extension("generator.json")
    }

    fn start(&mut self, extra: &[&str]) {
        let stdout = fs::File::create(self.root.join("stdout")).unwrap();
        let stderr = fs::File::create(self.root.join("stderr")).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_vanilla-server"));
        command
            .args(["--bind", "127.0.0.1:0"])
            .args(extra)
            .arg("--whitelist")
            .arg(self.root.join("whitelist.json"))
            .stdin(Stdio::piped())
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr));
        self.child = Some(command.spawn().expect("launch server"));
    }

    fn start_single(&mut self) {
        let mut args = vec!["--world"];
        let world = self.world();
        args.push(world.to_str().unwrap());
        self.start(&args);
    }

    fn ready(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let log = self.output("stdout");
            if log.lines().any(|line| line.starts_with(BANNER)) {
                return;
            }
            assert!(
                self.child.as_mut().unwrap().try_wait().unwrap().is_none()
                    && Instant::now() < deadline,
                "server never announced readiness; stderr={:?}",
                self.output("stderr")
            );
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
        let status = self.child.as_mut().unwrap().wait().expect("child exit");
        assert!(status.success(), "clean /stop must exit successfully");
    }

    fn output(&self, stream: &str) -> String {
        String::from_utf8_lossy(&fs::read(self.root.join(stream)).unwrap()).into_owned()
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
            eprintln!("IRW5-b fixture retained: {}", self.root.display());
        } else {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
}

fn snapshot(dir: &Path) -> BTreeSet<String> {
    fn walk(dir: &Path, prefix: &str, out: &mut BTreeSet<String>) {
        for entry in fs::read_dir(dir).expect("readable dir") {
            let entry = entry.expect("entry");
            let name = format!("{prefix}{}", entry.file_name().to_string_lossy());
            if entry.file_type().expect("type").is_dir() {
                walk(&entry.path(), &format!("{name}/"), out);
            } else {
                out.insert(name);
            }
        }
    }
    let mut out = BTreeSet::new();
    walk(dir, "", &mut out);
    out
}

fn refused(world: &Path, extra: &[&str], expected: &str) -> String {
    let before = snapshot(world.parent().unwrap());
    let before_bytes = fs::read(world).unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_vanilla-server"))
        .args(["--bind", "127.0.0.1:0", "--world"])
        .arg(world)
        .args(extra)
        .current_dir(world.parent().unwrap())
        .output()
        .expect("launch attempt");
    let stderr = String::from_utf8_lossy(&result.stderr).into_owned();
    assert!(
        !result.status.success(),
        "boot must refuse ({expected}); stderr={stderr}"
    );
    assert!(
        stderr.contains(expected),
        "refusal must cite {expected:?}; got: {stderr}"
    );
    assert_eq!(
        fs::read(world).unwrap(),
        before_bytes,
        "world bytes mutated"
    );
    assert!(
        !world.parent().unwrap().join("session.lock").exists(),
        "a refused boot must not touch the session lock"
    );
    assert_eq!(
        snapshot(world.parent().unwrap()),
        before,
        "a refused boot must not create, delete or alter any file"
    );
    stderr
}

#[test]
fn a_freshly_created_world_gets_the_exact_binding_and_restart_honors_it() {
    let mut fixture = Fixture::new("fresh");
    fixture.start_single();
    fixture.ready();
    fixture.stop();
    assert_eq!(fs::read(fixture.sidecar()).unwrap(), EXACT_BINDING);
    // Restart on the now-bound world: the binding must not block the normal
    // irw4 launch and must stay byte-identical (never rewritten).
    fixture.start_single();
    fixture.ready();
    fixture.stop();
    assert_eq!(fs::read(fixture.sidecar()).unwrap(), EXACT_BINDING);
}

#[test]
fn an_existing_unbound_world_never_gains_a_binding() {
    let mut fixture = Fixture::new("legacy");
    fs::write(fixture.world(), MINIMAL_WORLD).unwrap();
    fixture.start_single();
    fixture.ready();
    fixture.stop();
    assert!(
        !fixture.sidecar().exists(),
        "pre-binding worlds stay sidecar-free; the server must not repair them"
    );
}

#[test]
fn forged_bindings_refuse_before_any_write() {
    for payload in [
        b"{\"v\":2,\"generator\":\"irw4\"}" as &[u8],
        b"{\"v\":1,\"generator\":\"irw5\"}",
        b"{\"v\":1,\"generator\":\"irw4\",\"extra\":true}",
        b"not json",
        b"",
    ] {
        let fixture = Fixture::new("forged");
        fs::write(fixture.world(), MINIMAL_WORLD).unwrap();
        fs::write(fixture.sidecar(), payload).unwrap();
        refused(
            &fixture.world(),
            &["--whitelist", "whitelist.json"],
            "docs/73",
        );
        assert_eq!(fs::read(fixture.sidecar()).unwrap(), payload);
    }
    // Oversized sidecars are forged too (refused before content parsing).
    let fixture = Fixture::new("oversize");
    fs::write(fixture.world(), MINIMAL_WORLD).unwrap();
    fs::write(fixture.sidecar(), vec![b' '; 5_000]).unwrap();
    refused(
        &fixture.world(),
        &["--whitelist", "whitelist.json"],
        "docs/73",
    );
}

#[test]
fn a_bound_vanilla_refuses_even_without_a_generator_flag() {
    let fixture = Fixture::new("vanilla-bound");
    fs::write(fixture.world(), MINIMAL_WORLD).unwrap();
    fs::write(fixture.sidecar(), b"{\"v\":1,\"generator\":\"vanilla\"}").unwrap();
    // No flag: the bound identity names a chain this build cannot generate.
    refused(
        &fixture.world(),
        &["--whitelist", "whitelist.json"],
        "docs/72",
    );
    // With --generator irw4 the file disagrees: never rebind, refuse (73).
    refused(
        &fixture.world(),
        &["--whitelist", "whitelist.json", "--generator", "irw4"],
        "mismatch",
    );
    assert_eq!(
        fs::read(fixture.sidecar()).unwrap(),
        b"{\"v\":1,\"generator\":\"vanilla\"}"
    );
}

#[test]
fn a_flag_may_not_rebind_a_world_bound_to_irw4() {
    let fixture = Fixture::new("flag-clash");
    fs::write(fixture.world(), MINIMAL_WORLD).unwrap();
    fs::write(fixture.sidecar(), EXACT_BINDING).unwrap();
    // --generator vanilla dies at the IRW5-a gate before anything else.
    refused(
        &fixture.world(),
        &["--whitelist", "whitelist.json", "--generator", "vanilla"],
        "reserved for the IRW5 terrain chain",
    );
}

#[test]
fn a_first_dimension_root_launch_binds_all_three_dimensions() {
    let mut fixture = Fixture::new("dimensions");
    let dims = fixture.root.join("dims");
    fs::create_dir(&dims).unwrap();
    let before = snapshot(&dims);
    assert!(before.is_empty());
    let dims_text = dims.to_str().unwrap().to_owned();
    fixture.start(&[
        "--survival",
        "--expanded-seed",
        "7",
        "--dimension-root",
        &dims_text,
    ]);
    fixture.ready();
    fixture.stop();
    for (dimension_file, sidecar_file) in [
        (dims.join("overworld.irw"), "overworld.generator.json"),
        (
            dims.join("DIM-1").join("nether.irw"),
            "nether.generator.json",
        ),
        (dims.join("DIM1").join("end.irw"), "end.generator.json"),
    ] {
        assert!(
            dimension_file.is_file(),
            "{} missing",
            dimension_file.display()
        );
        let bound = dimension_file.with_file_name(sidecar_file);
        let bytes = fs::read(&bound).unwrap_or_else(|error| {
            panic!(
                "read {}: {error}; dims tree: {:?}",
                bound.display(),
                snapshot(&dims)
            )
        });
        assert_eq!(
            bytes, EXACT_BINDING,
            "every dimension world created by this launch must be bound"
        );
    }
}

#[test]
fn verify_world_catches_a_forged_identity_and_accepts_the_rest() {
    let fixture = Fixture::new("verify");
    let world = fixture.root.join("flat.irw");
    fs::write(&world, MINIMAL_WORLD).unwrap();
    let verify = |expect_ok: bool, expected: &str| {
        let result = Command::new(env!("CARGO_BIN_EXE_vanilla-server"))
            .args(["--verify-world", "flat.irw"])
            .current_dir(&fixture.root)
            .output()
            .expect("verify-world");
        let stderr = String::from_utf8_lossy(&result.stderr).into_owned();
        assert_eq!(
            result.status.success(),
            expect_ok,
            "verify must {expected}; stderr={stderr}"
        );
        stderr
    };
    // Absent binding: the normal, accepted pre-IRW5-b state.
    verify(true, "accept an unbound world");
    fs::write(
        world.with_extension("generator.json"),
        b"{\"v\":2,\"generator\":\"irw4\"}",
    )
    .unwrap();
    let stderr = verify(false, "refuse a forged binding");
    assert!(
        stderr.contains("docs/73"),
        "must cite the contract: {stderr}"
    );
    fs::write(
        world.with_extension("generator.json"),
        b"{\"v\":1,\"generator\":\"vanilla\"}",
    )
    .unwrap();
    let stderr = verify(false, "refuse a vanilla binding");
    assert!(
        stderr.contains("docs/72"),
        "must cite the contract: {stderr}"
    );
    fs::write(world.with_extension("generator.json"), EXACT_BINDING).unwrap();
    verify(true, "accept an exact irw4 binding");
}
