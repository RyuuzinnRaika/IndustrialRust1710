//! IRW5-a (docs/72): `--generator` is validated and gated before any world
//! byte is written. Only rejected startup paths run here; the accepted
//! default (irw4) is the boot flow every other suite already exercises.
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("industrialrust-irw5a-{}-{now}", std::process::id()));
        fs::create_dir(&root).expect("unique scratch root");
        Self(root)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("IRW5-a scratch retained: {}", self.0.display());
        } else {
            fs::remove_dir_all(&self.0).expect("remove only the isolated test directory");
        }
    }
}

#[test]
fn reserved_vanilla_generator_refuses_before_world_creation() {
    let root = Scratch::new();
    let world = root.0.join("reserved.irw");
    let result = Command::new(env!("CARGO_BIN_EXE_vanilla-server"))
        .args(["--bind", "127.0.0.1:0", "--world"])
        .arg(&world)
        .args(["--generator", "vanilla"])
        .current_dir(&root.0)
        .output()
        .expect("launch reserved generator");
    assert!(
        !result.status.success(),
        "vanilla must not boot while the terrain chain is unwired: {}",
        String::from_utf8_lossy(&result.stdout)
    );
    assert!(
        String::from_utf8_lossy(&result.stderr).contains("reserved for the IRW5 terrain chain"),
        "unexpected rejection cause: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(
        !world.exists(),
        "a refused identity must not create a world"
    );
    assert_eq!(
        fs::read_dir(&root.0).expect("scratch readable").count(),
        0,
        "a refused identity must not write any file"
    );
}

#[test]
fn unknown_generator_names_refuse_and_help_documents_the_grammar() {
    let root = Scratch::new();
    for (index, name) in ["irw5", "IRW4", "flat", "", "default"].iter().enumerate() {
        let world = root.0.join(format!("denied-{index}.irw"));
        let result = Command::new(env!("CARGO_BIN_EXE_vanilla-server"))
            .args(["--bind", "127.0.0.1:0", "--world"])
            .arg(&world)
            .args(["--generator", name])
            .current_dir(&root.0)
            .output()
            .expect("launch with unregistered generator name");
        assert!(!result.status.success(), "{name:?} must not parse");
        assert!(
            String::from_utf8_lossy(&result.stderr).contains("invalid --generator"),
            "unexpected rejection for {name:?}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(!world.exists(), "a rejected name must not create a world");
    }
    let help = Command::new(env!("CARGO_BIN_EXE_vanilla-server"))
        .arg("--help")
        .output()
        .expect("help");
    assert!(help.status.success());
    assert!(
        String::from_utf8_lossy(&help.stdout).contains("--generator irw4|vanilla"),
        "help must document the generator grammar"
    );
}
