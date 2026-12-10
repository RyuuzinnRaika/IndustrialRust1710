//! Opt-in J92 maintenance supervisor: stop, verify, snapshot, restart.
//!
//! Rust replacement for `tools/maintenance_supervisor.py` (migration debt
//! issue #635). Only manages the server process it launches; it never
//! attempts a hot copy and never force-kills a possibly dirty world. The
//! offline restore drill stays an external verification program
//! (`tools/verify_backup_restore.py`), which this supervisor invokes as a
//! subprocess exactly like the Python original invoked it through
//! `sys.executable`; the supervisor logic itself is Rust.
use std::collections::BTreeSet;
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

/// Must match the Rust `backup_rotation::MARKER` exactly. Only the native
/// offline rotator can create a marked generation; unrelated folders
/// survive.
const BACKUP_MARKER: &[u8] = b"IndustrialRust1710 verified offline backup v1\n";
const MARKER_NAME: &str = ".industrial1710-backup";
const FORBIDDEN_SERVER_ARGS: [&str; 5] = [
    "--world",
    "--backup-rotate",
    "--backup-world",
    "--verify-world",
    "--prepare-anvil-copy",
];

/// Snapshot direct entries without following links or trusting markers.
fn backup_names(root: &Path) -> io::Result<BTreeSet<String>> {
    match fs::symlink_metadata(root) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err(io::Error::other("backup root must be a real directory")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(error) => return Err(error),
    }
    let mut names = BTreeSet::new();
    for entry in fs::read_dir(root)? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if name.starts_with("backup-") {
            names.insert(name);
        }
    }
    Ok(names)
}

/// Only count owned, marked, direct-child backup directories.
fn owned_generations(root: &Path) -> io::Result<Vec<PathBuf>> {
    match fs::symlink_metadata(root) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err(io::Error::other("backup root must be a real directory")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    }
    let mut owned = Vec::new();
    for entry in fs::read_dir(root)? {
        let path = entry?.path();
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
        if !matches!(&name, Some(name) if name.starts_with("backup-")) {
            continue;
        }
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => continue,
            // A vanished entry races with the listing; anything else is fatal.
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        }
        let marker = path.join(MARKER_NAME);
        match fs::symlink_metadata(&marker) {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => continue,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        }
        if fs::read(&marker)? == BACKUP_MARKER {
            owned.push(path);
        }
    }
    owned.sort();
    Ok(owned)
}

/// Recheck immediately before deleting. Never follow a replaced link.
fn remove_marked_generation(old: &Path) -> io::Result<()> {
    let marker = old.join(MARKER_NAME);
    let still_owned = fs::symlink_metadata(old).is_ok_and(|meta| meta.is_dir())
        && fs::symlink_metadata(&marker).is_ok_and(|meta| meta.is_file());
    if !still_owned {
        return Err(io::Error::other(
            "backup changed during retention; refusing removal",
        ));
    }
    if fs::read(&marker)? != BACKUP_MARKER {
        return Err(io::Error::other(
            "backup ownership changed; refusing removal",
        ));
    }
    fs::remove_dir_all(old)
}

/// Only prune after an isolated restore drill has completed successfully.
fn prune_verified_backups(root: &Path, keep: usize, new: &Path) -> io::Result<()> {
    let owned = owned_generations(root)?;
    if !owned.iter().any(|path| path == new) {
        return Err(io::Error::other(
            "verified new backup disappeared before retention",
        ));
    }
    // Always keep the newly proven restorable generation, even if the
    // system clock moved backwards so its filename sorts before older
    // snapshots.
    let deletable: Vec<&PathBuf> = owned.iter().filter(|path| path.as_path() != new).collect();
    for old in deletable.into_iter().take(owned.len().saturating_sub(keep)) {
        remove_marked_generation(old)?;
    }
    Ok(())
}

/// Fail closed: verify, rotate, restore-drill, then prune.
fn maintenance(
    server: &Path,
    world: &Path,
    backups: &Path,
    keep: usize,
    python: &Path,
    verifier: &Path,
) -> io::Result<()> {
    run_checked(
        server,
        &["--verify-world".to_owned(), world.display().to_string()],
    )?;
    let before = backup_names(backups)?;
    let prior = owned_generations(backups)?;
    // The native rotator prunes *before* an external restore drill. Grant
    // enough temporary capacity to protect every older generation until
    // the new snapshot has passed the drill. The native CLI caps
    // retention at 100.
    if prior.len() >= 100 {
        return Err(io::Error::other(
            "100 backup generations exist; manual archival is required",
        ));
    }
    let staging_keep = keep.max(prior.len() + 1);
    run_checked(
        server,
        &[
            "--world".to_owned(),
            world.display().to_string(),
            "--backup-rotate".to_owned(),
            backups.display().to_string(),
            staging_keep.to_string(),
        ],
    )?;
    let created: BTreeSet<String> = backup_names(backups)?
        .difference(&before)
        .cloned()
        .collect();
    if created.len() != 1 {
        return Err(io::Error::other(
            "cannot uniquely identify the new backup for restore drill",
        ));
    }
    let restored = backups.join(created.iter().next().expect("one created name"));
    let after = owned_generations(backups)?;
    let restored_owned = after.iter().any(|path| path == &restored);
    let prior_intact = prior.iter().all(|old| after.iter().any(|path| path == old));
    if !restored_owned || !prior_intact {
        return Err(io::Error::other(
            "new backup is unmarked or older generations changed",
        ));
    }
    // No older generation is removed if the world, backup, or restore
    // drill fails. Preserve unrelated unmarked directories during
    // retention.
    run_checked(
        python,
        &[
            verifier.display().to_string(),
            "--server".to_owned(),
            server.display().to_string(),
            "--backup".to_owned(),
            restored.display().to_string(),
        ],
    )?;
    prune_verified_backups(backups, keep, &restored)
}

fn run_checked(program: &Path, args: &[String]) -> io::Result<()> {
    let status = Command::new(program).args(args).status()?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "{:?} exited with status {:?}",
            program,
            status.code()
        )));
    }
    Ok(())
}

struct Supervisor {
    command: Vec<String>,
    server: PathBuf,
    world: PathBuf,
    backups: PathBuf,
    keep: usize,
    interval: Duration,
    stop_timeout: Duration,
    python: PathBuf,
    verifier: PathBuf,
    halt: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
}

impl Supervisor {
    /// The mutex is shared with the console-forwarding thread; a panicking
    /// thread must never wedge maintenance, so poisoning is recovered.
    fn slot(&self) -> MutexGuard<'_, Option<Child>> {
        self.child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn launch(&self) -> io::Result<()> {
        let child = Command::new(&self.command[0])
            .args(&self.command[1..])
            .stdin(Stdio::piped())
            .spawn()?;
        println!("[maintenance] started server PID {}", child.id());
        io::stdout().flush().ok();
        *self.slot() = Some(child);
        Ok(())
    }

    /// `Ok(None)` while running, `Ok(Some(status))` once exited.
    fn poll_exit(&self) -> io::Result<Option<std::process::ExitStatus>> {
        match self.slot().as_mut() {
            Some(child) => child.try_wait(),
            None => Ok(None),
        }
    }

    fn stop(&self) -> io::Result<()> {
        {
            let mut guard = self.slot();
            let Some(child) = guard.as_mut() else {
                return Err(io::Error::other(
                    "server stopped unexpectedly; backup aborted",
                ));
            };
            if child.try_wait()?.is_some() {
                return Err(io::Error::other(
                    "server stopped unexpectedly; backup aborted",
                ));
            }
            let Some(stdin) = child.stdin.as_mut() else {
                return Err(io::Error::other("server console is unavailable"));
            };
            stdin.write_all(b"/stop\n")?;
            stdin.flush()?;
        }
        let deadline = Instant::now() + self.stop_timeout;
        loop {
            let status = {
                let mut guard = self.slot();
                let Some(child) = guard.as_mut() else {
                    return Err(io::Error::other("server vanished during /stop"));
                };
                child.try_wait()?
            };
            match status {
                Some(status) => {
                    *self.slot() = None;
                    if !status.success() {
                        return Err(io::Error::other(format!(
                            "server /stop exited with status {:?}",
                            status.code()
                        )));
                    }
                    println!("[maintenance] server stopped cleanly");
                    io::stdout().flush().ok();
                    return Ok(());
                }
                None => {
                    if Instant::now() >= deadline {
                        // Do not force-kill or snapshot a possibly dirty
                        // world.
                        return Err(io::Error::other("graceful /stop timed out; backup aborted"));
                    }
                    thread::sleep(Duration::from_millis(50));
                }
            }
        }
    }

    fn run(&self) -> i32 {
        match self.run_inner() {
            Ok(code) => code,
            Err(error) => {
                // Never restart after a failed verification, stop, or
                // backup.
                eprintln!("[maintenance] FAILED CLOSED: {error}");
                1
            }
        }
    }

    fn run_inner(&self) -> io::Result<i32> {
        let console_owner =
            Supervisor::console_handle(Arc::clone(&self.child), Arc::clone(&self.halt));
        thread::spawn(console_owner);
        self.launch()?;
        let mut next_backup = Instant::now() + self.interval;
        while !self.halt.load(Ordering::SeqCst) {
            if let Some(status) = self.poll_exit()? {
                // Intentional console /stop is a terminal operation, not
                // a restart.
                println!("[maintenance] server exited; supervisor terminating");
                io::stdout().flush().ok();
                // On Unix a child terminated by a signal has no exit code;
                // do not report that abnormal exit as a successful shutdown.
                return Ok(status.code().unwrap_or(1));
            }
            let remaining = next_backup.saturating_duration_since(Instant::now());
            if remaining > Duration::ZERO {
                // Chunked wait keeps shutdown latency bounded without
                // platform event plumbing.
                let chunk = remaining.min(Duration::from_secs(1));
                let until = Instant::now() + chunk;
                while Instant::now() < until && !self.halt.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(100));
                }
                continue;
            }
            self.stop()?;
            println!("[maintenance] validating, rotating and restore-drilling offline world");
            io::stdout().flush().ok();
            maintenance(
                &self.server,
                &self.world,
                &self.backups,
                self.keep,
                &self.python,
                &self.verifier,
            )?;
            self.launch()?;
            next_backup = Instant::now() + self.interval;
        }
        // External SIGINT/SIGTERM requests graceful shutdown without
        // backup.
        if self.poll_exit()?.is_none() {
            self.stop()?;
        }
        Ok(0)
    }

    fn console_handle(
        child: Arc<Mutex<Option<Child>>>,
        halt: Arc<AtomicBool>,
    ) -> impl FnOnce() + Send + 'static {
        move || {
            let stdin = io::stdin();
            for line in stdin.lock().lines() {
                if halt.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(line) = line else { break };
                let mut guard = child
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let Some(child) = guard.as_mut() else {
                    continue;
                };
                if child.try_wait().ok().flatten().is_some() {
                    continue;
                }
                let Some(stdin) = child.stdin.as_mut() else {
                    continue;
                };
                // A dead console is not fatal; the main loop watches the
                // exit.
                let _ = stdin
                    .write_all(line.as_bytes())
                    .and_then(|()| stdin.write_all(b"\n"))
                    .and_then(|()| stdin.flush());
            }
        }
    }
}

/// Lexically collapse `.`/`..` and anchor to the current directory,
/// mirroring `Path.resolve(strict=False)` for paths that may not exist.
fn lexical_absolute(path: &Path) -> io::Result<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env_current_dir()?.join(path)
    };
    let mut out = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    Ok(out)
}

fn env_current_dir() -> io::Result<PathBuf> {
    std::env::current_dir()
}

/// The Python guard: `backups == world.parent`, backups inside the world
/// parent, or the world parent inside backups.
fn trees_overlap(world_parent: &Path, backups: &Path) -> bool {
    backups == world_parent
        || backups.starts_with(world_parent)
        || world_parent.starts_with(backups)
}

fn validate_limits(keep: i64, every_hours: f64, stop_timeout: f64) -> io::Result<()> {
    if !(1..=100).contains(&keep) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--keep must be 1..100",
        ));
    }
    if !(1.0..=(24.0 * 30.0)).contains(&every_hours) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--every-hours must be 1..720",
        ));
    }
    if !(5.0..=600.0).contains(&stop_timeout) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--stop-timeout must be 5..600",
        ));
    }
    Ok(())
}

fn reject_forbidden(extra: &[String]) -> io::Result<()> {
    for argument in extra {
        if FORBIDDEN_SERVER_ARGS.contains(&argument.as_str()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "duplicate world or offline operation in server arguments",
            ));
        }
    }
    Ok(())
}

fn build_command(server: &Path, world: &Path, extra: &[String]) -> Vec<String> {
    let mut command = vec![
        server.display().to_string(),
        "--world".to_owned(),
        world.display().to_string(),
    ];
    command.extend(extra.iter().cloned());
    command
}

fn parse_args() -> io::Result<Supervisor> {
    let mut server = None;
    let mut world = None;
    let mut backups = None;
    let mut keep = 7i64;
    let mut every_hours = 24.0f64;
    let mut stop_timeout = 60.0f64;
    let mut verifier = None;
    let mut extra: Vec<String> = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        fn value(flag: &str, args: &mut std::iter::Skip<std::env::Args>) -> io::Result<String> {
            args.next().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, format!("{flag} needs a value"))
            })
        }
        match arg.as_str() {
            "--" => {
                extra.extend(args);
                break;
            }
            "--server" => server = Some(PathBuf::from(value("--server", &mut args)?)),
            "--world" => world = Some(PathBuf::from(value("--world", &mut args)?)),
            "--backups" => backups = Some(PathBuf::from(value("--backups", &mut args)?)),
            "--verifier" => verifier = Some(PathBuf::from(value("--verifier", &mut args)?)),
            "--keep" => {
                keep = value("--keep", &mut args)?.parse().map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "--keep needs an integer")
                })?
            }
            "--every-hours" => {
                every_hours = value("--every-hours", &mut args)?.parse().map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "--every-hours needs a number")
                })?
            }
            "--stop-timeout" => {
                stop_timeout = value("--stop-timeout", &mut args)?.parse().map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "--stop-timeout needs a number")
                })?
            }
            other => {
                // argparse REMAINDER: the first non-flag token starts the
                // verbatim server-argument tail.
                if !other.starts_with('-') {
                    extra.push(other.to_owned());
                    extra.extend(args);
                    break;
                }
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("unknown argument: {other}"),
                ));
            }
        }
    }
    let server = server
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "--server is required"))?;
    let world =
        world.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "--world is required"))?;
    let backups = backups
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "--backups is required"))?;
    validate_limits(keep, every_hours, stop_timeout)?;
    let server = server.canonicalize().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "--server is not a regular file",
        )
    })?;
    if !fs::metadata(&server).is_ok_and(|meta| meta.is_file()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--server is not a regular file",
        ));
    }
    let world = lexical_absolute(&world)?;
    let backups = lexical_absolute(&backups)?;
    let world_parent = world.parent().map(Path::to_path_buf).unwrap_or_default();
    if trees_overlap(&world_parent, &backups) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "backup tree must not overlap the world tree",
        ));
    }
    reject_forbidden(&extra)?;
    // The restore drill stays an external verification program.
    let verifier =
        verifier.unwrap_or_else(|| PathBuf::from("tools").join("verify_backup_restore.py"));
    let python = PathBuf::from(std::env::var("PYTHON").unwrap_or_else(|_| "python".to_owned()));
    Ok(Supervisor {
        command: build_command(&server, &world, &extra),
        server,
        world,
        backups,
        keep: keep as usize,
        interval: Duration::from_secs_f64(every_hours * 3600.0),
        stop_timeout: Duration::from_secs_f64(stop_timeout),
        python,
        verifier,
        halt: Arc::new(AtomicBool::new(false)),
        child: Arc::new(Mutex::new(None)),
    })
}

fn main() {
    let supervisor = match parse_args() {
        Ok(supervisor) => supervisor,
        Err(error) => {
            eprintln!("maintenance-supervisor: {error}");
            std::process::exit(2);
        }
    };
    let halt = Arc::clone(&supervisor.halt);
    if ctrlc::set_handler(move || halt.store(true, Ordering::SeqCst)).is_err() {
        eprintln!("maintenance-supervisor: could not install the interrupt handler");
        std::process::exit(2);
    }
    std::process::exit(supervisor.run());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
            let path = std::env::temp_dir()
                .join(format!("ir-maint-{tag}-{}-{unique}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("scratch directory");
            Scratch(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn marked(root: &Path, name: &str) -> PathBuf {
        let dir = root.join(name);
        fs::create_dir_all(&dir).expect("marked backup");
        fs::write(dir.join(MARKER_NAME), BACKUP_MARKER).expect("marker");
        dir
    }

    #[test]
    fn backup_names_requires_real_directory_and_filters_prefixes() {
        let missing = Scratch::new("names-missing");
        let gone = missing.0.join("absent");
        assert!(backup_names(&gone).unwrap().is_empty());
        let root = Scratch::new("names");
        fs::create_dir_all(root.0.join("backup-1")).unwrap();
        fs::create_dir_all(root.0.join("backup-2")).unwrap();
        fs::create_dir_all(root.0.join("manual-copy")).unwrap();
        fs::write(root.0.join("backup-note.txt"), b"x").unwrap();
        let names = backup_names(&root.0).unwrap();
        assert_eq!(names.len(), 3, "every backup-prefixed entry counts");
        assert!(names.contains("backup-1") && names.contains("backup-2"));
        assert!(names.contains("backup-note.txt"));
        // A regular file as the backup root is refused, like the Python lstat.
        let file_root = root.0.join("backup-note.txt");
        assert!(backup_names(&file_root).is_err());
    }

    #[test]
    fn owned_generations_requires_exact_marker_and_sorts() {
        let root = Scratch::new("owned");
        let good = marked(&root.0, "backup-b");
        let forged = root.0.join("backup-forged");
        fs::create_dir_all(&forged).unwrap();
        fs::write(forged.join(MARKER_NAME), b"forged").unwrap();
        let unmarked = root.0.join("backup-unmarked");
        fs::create_dir_all(&unmarked).unwrap();
        let marker_dir = root.0.join("backup-markerdir");
        fs::create_dir_all(marker_dir.join(MARKER_NAME)).unwrap();
        let unrelated = marked(&root.0, "manual-archive");
        let mut expected = vec![good.clone()];
        expected.sort();
        assert_eq!(owned_generations(&root.0).unwrap(), expected);
        assert!(!owned_generations(&root.0).unwrap().contains(&unrelated));
        let early = marked(&root.0, "backup-a");
        let mut both = vec![early, good];
        both.sort();
        assert_eq!(owned_generations(&root.0).unwrap(), both);
    }

    #[test]
    fn prune_keeps_new_generation_even_when_sorting_first() {
        let root = Scratch::new("prune-order");
        let old_one = marked(&root.0, "backup-z1");
        let old_two = marked(&root.0, "backup-z2");
        let new = marked(&root.0, "backup-a-new");
        prune_verified_backups(&root.0, 2, &new).expect("prune");
        // owned was 3, keep 2: the oldest deletable entry goes first.
        assert!(!old_one.exists(), "oldest deletable generation removed");
        assert!(old_two.exists() && new.exists());
    }

    #[test]
    fn prune_errors_when_verified_backup_vanished() {
        let root = Scratch::new("prune-gone");
        marked(&root.0, "backup-1");
        let vanished = root.0.join("backup-missing");
        let error =
            prune_verified_backups(&root.0, 1, &vanished).expect_err("verified backup must exist");
        assert!(error.to_string().contains("disappeared before retention"));
    }

    #[test]
    fn deletion_recheck_refuses_forged_or_replaced_generations() {
        let root = Scratch::new("remove-recheck");
        let forged = marked(&root.0, "backup-forged");
        fs::write(forged.join(MARKER_NAME), b"taken over").unwrap();
        let error = remove_marked_generation(&forged).expect_err("forged marker must abort");
        assert!(error.to_string().contains("ownership changed"));
        assert!(forged.exists());
        let markerless = root.0.join("backup-markerless");
        fs::create_dir_all(&markerless).unwrap();
        let error = remove_marked_generation(&markerless).expect_err("missing marker must abort");
        assert!(error.to_string().contains("changed during retention"));
        let replaced = root.0.join("backup-swapped");
        fs::create_dir_all(&replaced).unwrap();
        fs::remove_dir(&replaced).unwrap();
        // The path is now a file, so the directory recheck must abort.
        fs::write(&replaced, b"now a file").unwrap();
        let error = remove_marked_generation(&replaced).expect_err("file must abort");
        assert!(error.to_string().contains("changed during retention"));
        let good = marked(&root.0, "backup-good");
        remove_marked_generation(&good).expect("owned generation removable");
        assert!(!good.exists());
    }

    #[test]
    fn prune_only_manages_generations_owned_at_listing_time() {
        // The Python original re-lists owned generations at the start of
        // retention, so a generation whose marker was already forged is
        // never touched — and never counted against --keep either.
        let root = Scratch::new("prune-pre-forged");
        let forged = marked(&root.0, "backup-1");
        fs::write(forged.join(MARKER_NAME), b"taken over").unwrap();
        let old = marked(&root.0, "backup-2");
        let new = marked(&root.0, "backup-3");
        prune_verified_backups(&root.0, 1, &new).expect("two owned, keep one");
        assert!(forged.exists(), "unowned directory is preserved");
        assert!(!old.exists(), "oldest owned generation is pruned");
        assert!(new.exists());
    }

    #[test]
    fn prune_preserves_unmarked_and_forged_neighbours() {
        let root = Scratch::new("prune-neighbours");
        let unmarked = root.0.join("backup-unmarked");
        fs::create_dir_all(unmarked.join("contents")).unwrap();
        let forged = root.0.join("backup-forged");
        fs::create_dir_all(&forged).unwrap();
        fs::write(forged.join(MARKER_NAME), b"different").unwrap();
        let new = marked(&root.0, "backup-new");
        prune_verified_backups(&root.0, 1, &new).expect("only marked generations are managed");
        assert!(unmarked.exists() && forged.exists() && new.exists());
    }

    #[test]
    fn validate_limits_matches_python_bounds() {
        assert!(validate_limits(0, 24.0, 60.0).is_err());
        assert!(validate_limits(101, 24.0, 60.0).is_err());
        assert!(validate_limits(7, 0.5, 60.0).is_err());
        assert!(validate_limits(7, 721.0, 60.0).is_err());
        assert!(validate_limits(7, 24.0, 4.0).is_err());
        assert!(validate_limits(7, 24.0, 601.0).is_err());
        assert!(validate_limits(1, 1.0, 5.0).is_ok());
        assert!(validate_limits(100, 720.0, 600.0).is_ok());
    }

    #[test]
    fn trees_overlap_covers_parent_child_and_identity() {
        let parent = Path::new("D:/data");
        assert!(trees_overlap(parent, parent));
        assert!(trees_overlap(parent, &parent.join("backups")));
        assert!(trees_overlap(&parent.join("backups"), parent));
        assert!(!trees_overlap(parent, Path::new("E:/elsewhere")));
    }

    #[test]
    fn reject_forbidden_flags_each_offline_argument() {
        for flag in FORBIDDEN_SERVER_ARGS {
            let extra = vec!["--survival".to_owned(), flag.to_owned()];
            assert!(reject_forbidden(&extra).is_err(), "{flag} must be rejected");
        }
        assert!(reject_forbidden(&["--survival".to_owned(), "--bind".to_owned()]).is_ok());
    }

    #[test]
    fn build_command_places_world_then_extra_tail() {
        let extra = vec![
            "--survival".to_owned(),
            "--bind".to_owned(),
            "127.0.0.1:1".to_owned(),
        ];
        let command = build_command(
            Path::new("server.exe"),
            Path::new("D:/data/world.irw"),
            &extra,
        );
        assert_eq!(
            command,
            vec![
                "server.exe".to_owned(),
                "--world".to_owned(),
                "D:/data/world.irw".to_owned(),
                "--survival".to_owned(),
                "--bind".to_owned(),
                "127.0.0.1:1".to_owned(),
            ]
        );
    }

    #[test]
    fn lexical_absolute_collapses_dot_segments() {
        let cwd = env_current_dir().unwrap();
        let messy = cwd.join("one").join("two").join("..").join("three");
        assert_eq!(
            lexical_absolute(&messy).unwrap(),
            cwd.join("one").join("three")
        );
        assert_eq!(lexical_absolute(Path::new(".")).unwrap(), cwd);
    }

    #[test]
    fn maintenance_fails_closed_when_server_missing() {
        let scratch = Scratch::new("maintenance-missing");
        let error = maintenance(
            Path::new("definitely-not-a-real-server-binary"),
            &scratch.0.join("world.irw"),
            &scratch.0.join("backups"),
            7,
            Path::new("python"),
            &scratch.0.join("verify_backup_restore.py"),
        )
        .expect_err("a missing server binary must abort maintenance");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[cfg(windows)]
    fn lifecycle_supervisor(command: Vec<String>) -> Supervisor {
        Supervisor {
            command,
            server: PathBuf::from("unused"),
            world: PathBuf::from("unused-world"),
            backups: PathBuf::from("unused-backups"),
            keep: 7,
            interval: Duration::from_secs(3600),
            stop_timeout: Duration::from_secs(20),
            python: PathBuf::from("python"),
            verifier: PathBuf::from("verify_backup_restore.py"),
            halt: Arc::new(AtomicBool::new(false)),
            child: Arc::new(Mutex::new(None)),
        }
    }

    #[cfg(windows)]
    #[test]
    fn launch_then_graceful_console_stop_releases_the_slot() {
        // `cmd /C pause` waits for input on its piped stdin, like the
        // server console waiting for commands; /stop input completes it.
        let supervisor =
            lifecycle_supervisor(vec!["cmd".to_owned(), "/C".to_owned(), "pause".to_owned()]);
        supervisor.launch().expect("launch");
        assert!(supervisor.slot().is_some());
        assert!(supervisor.poll_exit().unwrap().is_none());
        supervisor.stop().expect("graceful stop");
        assert!(supervisor.slot().is_none());
    }

    #[cfg(windows)]
    #[test]
    fn stop_after_an_unexpected_exit_fails_closed() {
        let supervisor = lifecycle_supervisor(vec![
            "cmd".to_owned(),
            "/C".to_owned(),
            "exit".to_owned(),
            "/B".to_owned(),
            "3".to_owned(),
        ]);
        supervisor.launch().expect("launch");
        let deadline = Instant::now() + Duration::from_secs(20);
        while supervisor.poll_exit().unwrap().is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(50));
        }
        let error = supervisor
            .stop()
            .expect_err("a dead server must abort the backup path");
        assert!(error.to_string().contains("stopped unexpectedly"));
    }
}
