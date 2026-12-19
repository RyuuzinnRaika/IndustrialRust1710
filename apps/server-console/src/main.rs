//! Cross-platform administrator console for the IndustrialRust1710 server.
//!
//! Rust replacement for the functional contract of `tools/ServerGui.cs`
//! (migration debt issue #635): launch the server binary as a child, merge
//! stdout/stderr into a bounded log view, track players from the server's
//! `joined:`/`left:` console lines, sample process stats, forward slash
//! commands to the server's stdin, and always shut the server down through
//! the graceful `/stop` path — the console never force-kills a child that
//! may be mid-save. The C# WinForms GUI and its STA PowerShell launcher
//! remain in the tree untouched until this console is accepted on real
//! hardware; nothing here deletes them.
//!
//! Presentation: a crossterm terminal UI on any TTY, plus a `--headless`
//! pipe mode (also used automatically when stdout is not a terminal) whose
//! semantics mirror the GUI's stream behaviour for scripted checks. The
//! C# log timestamps are wall-clock; without a date-time dependency this
//! console shows server uptime (`[h:mm:ss]`) instead — a documented,
//! cosmetic deviation.
use std::collections::{BTreeSet, VecDeque};
use std::io::{self, BufRead, BufReader, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Same bound as the WinForms pending queue: noisy output can never grow
/// the console without limit; oldest lines are dropped first.
const MAX_LOG_LINES: usize = 5_000;

fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// `^joined: ([A-Za-z0-9_]{1,16}) \(` — returns the player name. The C#
/// GUI used exactly this regex; it is re-implemented without a regex
/// dependency with the same acceptance semantics.
fn parse_join(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("joined: ")?;
    let name_end = rest
        .char_indices()
        .find(|(_, c)| !is_name_char(*c))
        .map(|(i, _)| i)
        .unwrap_or(rest.len());
    let name = &rest[..name_end];
    if name.is_empty() || name.len() > 16 {
        return None;
    }
    rest[name_end..].starts_with(" (").then_some(name)
}

/// `^left: ([A-Za-z0-9_]{1,16})\s*$` — returns the player name.
fn parse_left(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("left: ")?;
    let name_end = rest
        .char_indices()
        .find(|(_, c)| !is_name_char(*c))
        .map(|(i, _)| i)
        .unwrap_or(rest.len());
    let name = &rest[..name_end];
    if name.is_empty() || name.len() > 16 {
        return None;
    }
    rest[name_end..]
        .chars()
        .all(char::is_whitespace)
        .then_some(name)
}

/// True when the line reports a KeepAlive disconnect so the status line can
/// point the operator at the client log (C# parity, case-insensitive).
fn is_keepalive_timeout(line: &str) -> bool {
    line.to_ascii_lowercase()
        .contains("category=keepalive_timeout")
}

/// Vanilla-style console input: trim and add the leading slash when absent.
/// Compatible with the WinForms `NormalizeCommand` smoke cases used by
/// `.github/workflows/windows-gui.yml` (` list ` -> `/list`, `   ` -> ``).
fn normalize_command(raw: &str) -> String {
    let line = raw.trim();
    if line.is_empty() {
        return String::new();
    }
    if line.starts_with('/') {
        line.to_owned()
    } else {
        format!("/{line}")
    }
}

/// The typed `/stop` must take the same graceful path as the stop button,
/// exactly like the C# GUI intercepted it before touching stdin.
fn is_stop_command(normalized: &str) -> bool {
    normalized.eq_ignore_ascii_case("/stop")
}

/// Case-insensitive player set with case-insensitive ordering; the first
/// spelling seen is the display name (the C# GUI used an OrdinalIgnoreCase
/// HashSet plus an OrdinalIgnoreCase sort).
#[derive(Default)]
struct Players {
    entries: BTreeSet<(String, String)>,
}

impl Players {
    fn add(&mut self, name: &str) {
        let lower = name.to_ascii_lowercase();
        // The tuple key keeps the first display spelling, so deduplicate
        // against the lowercase key before inserting (a later re-join with
        // different capitalisation must not create a second entry).
        if !self.entries.iter().any(|(existing, _)| existing == &lower) {
            self.entries.insert((lower, name.to_owned()));
        }
    }
    fn remove(&mut self, name: &str) {
        let key = name.to_ascii_lowercase();
        self.entries.retain(|(lower, _)| lower != &key);
    }
    fn len(&self) -> usize {
        self.entries.len()
    }
    fn display_names(&self) -> Vec<&str> {
        self.entries
            .iter()
            .map(|(_, display)| display.as_str())
            .collect()
    }
    fn clear(&mut self) {
        self.entries.clear();
    }
}

/// The bounded console session: log ring, players, status text, and the
/// stop/exit state machine shared by the TUI and headless front-ends.
#[derive(Default)]
struct Session {
    lines: VecDeque<String>,
    players: Players,
    status: String,
    stopping: bool,
    exit_code: Option<i32>,
}

impl Session {
    /// Append one server/system line, updating players and status exactly
    /// where the C# GUI did. Returns whether the player list changed.
    fn push_line(&mut self, line: String) -> bool {
        let joined = parse_join(&line).map(str::to_owned);
        let left = if joined.is_none() {
            parse_left(&line).map(str::to_owned)
        } else {
            None
        };
        if let Some(name) = &joined {
            self.players.add(name);
        } else if let Some(name) = &left {
            self.players.remove(name);
        }
        if is_keepalive_timeout(&line) {
            self.status = "Client disconnected: KeepAlive timeout (check client log)".to_owned();
        } else if joined.is_some() {
            self.status = "Running (Minecraft Java 1.7.10)".to_owned();
        }
        if self.lines.len() >= MAX_LOG_LINES {
            self.lines.pop_front();
        }
        self.lines.push_back(line);
        joined.is_some() || left.is_some()
    }

    /// One graceful stop per session: the first request queues `/stop`,
    /// later requests are inert. Returns true on the accepted request.
    fn request_stop(&mut self) -> bool {
        if self.stopping || self.exit_code.is_some() {
            return false;
        }
        self.stopping = true;
        self.status = "Stopping gracefully (saving world)...".to_owned();
        self.lines.push_back("> /stop".to_owned());
        true
    }

    fn observe_exit(&mut self, code: i32) {
        if self.exit_code.is_some() {
            return;
        }
        self.exit_code = Some(code);
        self.players.clear();
        self.status = format!("Stopped (exit code {code})");
        self.lines
            .push_back(format!("Server process exited (code {code})."));
    }
}

/// Raw process counters from the platform sampler.
#[derive(Clone, Copy, Default)]
struct Metrics {
    cpu_busy: Duration,
    working_set: u64,
    threads: u32,
}

/// UI-facing stats: the sampler resolves the cumulative CPU time into the
/// same per-core percentage the C# GUI displayed.
#[derive(Clone, Copy, Default)]
struct Stats {
    working_set: u64,
    threads: u32,
    cpu_percent: f64,
}

/// The C# GUI draws a 160-sample working-set sparkline (docs/47 listed it
/// as the one unimplemented element); this is the text-mode equivalent:
/// a bounded ring of the latest samples rendered as 8-level blocks, scaled
/// between the window's own min and max.
const SPARK_CAPACITY: usize = 160;
const SPARK_BLOCKS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

#[derive(Default)]
struct Sparkline {
    samples: VecDeque<u64>,
}

impl Sparkline {
    fn push(&mut self, value: u64) {
        if self.samples.len() >= SPARK_CAPACITY {
            self.samples.pop_front();
        }
        self.samples.push_back(value);
    }

    /// Blocks for the latest `width` samples (a narrower window shows the
    /// most recent history), empty when nothing was sampled yet.
    fn render(&self, width: usize) -> String {
        if self.samples.is_empty() || width == 0 {
            return String::new();
        }
        let min = self.samples.iter().min().copied().unwrap_or(0);
        let max = self.samples.iter().max().copied().unwrap_or(0);
        let blocks: Vec<char> = self
            .samples
            .iter()
            .map(|&value| {
                if min == max {
                    return SPARK_BLOCKS[0];
                }
                let level = ((value - min) as u128 * 7 / (max - min) as u128) as usize;
                SPARK_BLOCKS[level.min(7)]
            })
            .collect();
        blocks.into_iter().rev().take(width).rev().collect()
    }
}

/// Per-core CPU percentage between two samples, clamped at zero — the C#
/// formula: busy ms / wall ms / cores * 100.
fn cpu_percent(prev_busy: Duration, prev_at: Instant, busy: Duration, at: Instant) -> f64 {
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1) as f64;
    let wall_ms = at.saturating_duration_since(prev_at).as_secs_f64() * 1_000.0;
    if wall_ms <= 0.0 {
        return 0.0;
    }
    let busy_ms = busy.saturating_sub(prev_busy).as_secs_f64() * 1_000.0;
    (busy_ms / wall_ms / cores * 100.0).max(0.0)
}

#[cfg(windows)]
fn sample_metrics(pid: u32) -> Option<Metrics> {
    windows_metrics::sample(pid)
}

#[cfg(target_os = "linux")]
fn sample_metrics(pid: u32) -> Option<Metrics> {
    linux_metrics::sample(pid)
}

#[cfg(not(any(windows, target_os = "linux")))]
fn sample_metrics(_pid: u32) -> Option<Metrics> {
    None
}

#[cfg(windows)]
mod windows_metrics {
    //! Hand-rolled kernel32 sampling: process CPU time, working set and
    //! thread count. The signatures mirror the documented Win32 ABI and
    //! every opened handle is closed on all paths.
    use super::Metrics;
    use std::time::Duration;

    type Handle = *mut core::ffi::c_void;
    const INVALID_HANDLE_VALUE: Handle = -1isize as Handle;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const TH32CS_SNAPTHREAD: u32 = 0x0000_0004;

    #[repr(C)]
    struct Filetime {
        low: u32,
        high: u32,
    }

    #[repr(C)]
    #[allow(dead_code)] // Layout must match the Win32 ABI; not all fields are read.
    struct ProcessMemoryCounters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        page_file_usage: usize,
        peak_page_file_usage: usize,
        write_operation_count: u32,
    }

    #[repr(C)]
    #[allow(dead_code)] // Layout must match the Win32 ABI; not all fields are read.
    struct ThreadEntry32 {
        dw_size: u32,
        cnt_usage: u32,
        th32_thread_id: u32,
        th32_owner_process_id: u32,
        tpc_start: i64,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32) -> Handle;
        fn CloseHandle(handle: Handle) -> i32;
        fn GetProcessTimes(
            process: Handle,
            creation_time: *mut Filetime,
            exit_time: *mut Filetime,
            kernel_time: *mut Filetime,
            user_time: *mut Filetime,
        ) -> i32;
        fn K32GetProcessMemoryInfo(
            process: Handle,
            counters: *mut ProcessMemoryCounters,
            cb: u32,
        ) -> i32;
        fn CreateToolhelp32Snapshot(flags: u32, process_id: u32) -> Handle;
        fn Thread32First(snapshot: Handle, entry: *mut ThreadEntry32) -> i32;
        fn Thread32Next(snapshot: Handle, entry: *mut ThreadEntry32) -> i32;
    }

    fn to_u64(value: &Filetime) -> u64 {
        (u64::from(value.high) << 32) | u64::from(value.low)
    }

    fn count_threads(pid: u32) -> u32 {
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
            if snapshot == INVALID_HANDLE_VALUE {
                return 0;
            }
            let mut entry = ThreadEntry32 {
                dw_size: std::mem::size_of::<ThreadEntry32>() as u32,
                cnt_usage: 0,
                th32_thread_id: 0,
                th32_owner_process_id: 0,
                tpc_start: 0,
            };
            let mut count = 0u32;
            if Thread32First(snapshot, &mut entry) != 0 {
                loop {
                    if entry.th32_owner_process_id == pid {
                        count += 1;
                    }
                    if Thread32Next(snapshot, &mut entry) == 0 {
                        break;
                    }
                }
            }
            CloseHandle(snapshot);
            count
        }
    }

    pub fn sample(pid: u32) -> Option<Metrics> {
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                return None;
            }
            let mut creation = Filetime { low: 0, high: 0 };
            let mut exit = Filetime { low: 0, high: 0 };
            let mut kernel = Filetime { low: 0, high: 0 };
            let mut user = Filetime { low: 0, high: 0 };
            let times_ok =
                GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) != 0;
            let mut counters = ProcessMemoryCounters {
                cb: std::mem::size_of::<ProcessMemoryCounters>() as u32,
                page_fault_count: 0,
                peak_working_set_size: 0,
                working_set_size: 0,
                quota_peak_paged_pool_usage: 0,
                quota_paged_pool_usage: 0,
                page_file_usage: 0,
                peak_page_file_usage: 0,
                write_operation_count: 0,
            };
            let memory_ok = K32GetProcessMemoryInfo(handle, &mut counters, counters.cb) != 0;
            CloseHandle(handle);
            if !times_ok {
                return None;
            }
            // FILETIME ticks are 100 ns.
            let busy_100ns = to_u64(&kernel) + to_u64(&user);
            Some(Metrics {
                cpu_busy: Duration::from_nanos(busy_100ns.saturating_mul(100)),
                working_set: if memory_ok {
                    counters.working_set_size as u64
                } else {
                    0
                },
                threads: count_threads(pid),
            })
        }
    }
}

#[cfg(target_os = "linux")]
mod linux_metrics {
    //! /proc sampling: utime+stime (fields 14+15, USER_HZ ticks), threads
    //! (field 20) and RSS in pages from statm. USER_HZ is 100 on every
    //! mainstream Linux build, which is the supported Linux target here.
    use super::Metrics;
    use std::fs;
    use std::time::Duration;

    pub fn sample(pid: u32) -> Option<Metrics> {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let (ticks, threads) = super::parse_proc_stat(&stat)?;
        let working_set = fs::read_to_string(format!("/proc/{pid}/statm"))
            .ok()
            .and_then(|statm| {
                statm
                    .split_whitespace()
                    .nth(1)?
                    .parse::<u64>()
                    .ok()
                    .map(|pages| pages * 4096)
            })
            .unwrap_or(0);
        Some(Metrics {
            cpu_busy: Duration::from_millis(ticks * 10),
            working_set,
            threads,
        })
    }
}

/// Parse `(utime+stime ticks, thread count)` from a /proc/<pid>/stat body.
/// The comm field can contain spaces and parentheses, so the fields are
/// taken after the last ')'. Exposed for unit tests on every platform.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_proc_stat(stat: &str) -> Option<(u64, u32)> {
    let tail = stat.rsplit_once(')')?.1;
    let fields: Vec<&str> = tail.split_whitespace().collect();
    // stat field n (1-based) == fields[n - 3]: utime=14, stime=15, threads=20.
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    let threads: u32 = fields.get(17)?.parse().ok()?;
    Some((utime + stime, threads))
}

/// CLI: `server-console --server <exe> [--headless] -- [server args...]`.
/// Server arguments are forwarded verbatim as a vector — the C# launcher
/// needed hand-written quoting because PowerShell 5.1 joined them into one
/// command line; `std::process` does not.
struct Config {
    server: PathBuf,
    headless: bool,
    server_args: Vec<String>,
}

const USAGE: &str = "usage: server-console --server <exe> [--headless] -- [server args...]";

fn parse_args(argv: impl IntoIterator<Item = String>) -> Result<Config, String> {
    let mut server: Option<PathBuf> = None;
    let mut headless = false;
    let mut server_args: Vec<String> = Vec::new();
    let mut argv = argv.into_iter();
    while let Some(arg) = argv.next() {
        match arg.as_str() {
            "--" => {
                server_args.extend(argv);
                break;
            }
            "--server" => {
                let value = argv.next().ok_or("--server needs a value")?;
                server = Some(PathBuf::from(value));
            }
            "--headless" => headless = true,
            other => return Err(format!("unknown argument {other}\n{USAGE}")),
        }
    }
    let server = server.ok_or(USAGE)?;
    Ok(Config {
        server,
        headless: headless || !io::stdout().is_terminal(),
        server_args,
    })
}

/// Shared plumbing for both front-ends: the child process, its stdin, the
/// bounded pending-output queue and the latest sampled stats.
struct Engine {
    child: Mutex<Child>,
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    queue: Arc<Mutex<VecDeque<String>>>,
    stats: Arc<Mutex<Option<Stats>>>,
    spark: Arc<Mutex<Sparkline>>,
    stop_signal: Arc<AtomicBool>,
}

fn queue_line(queue: &Arc<Mutex<VecDeque<String>>>, line: String) {
    let mut pending = queue.lock().expect("queue mutex");
    if pending.len() >= MAX_LOG_LINES {
        pending.pop_front();
    }
    pending.push_back(line);
}

/// Consume one pipe as lines into the bounded queue until EOF.
fn pump_stream(stream: impl BufRead + Send + 'static, queue: Arc<Mutex<VecDeque<String>>>) {
    thread::spawn(move || {
        for line in stream.lines() {
            let Ok(line) = line else { break };
            queue_line(&queue, line);
        }
    });
}

impl Engine {
    fn start(server: &Path, args: &[String]) -> io::Result<Engine> {
        let mut child = Command::new(server)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stdin = Arc::new(Mutex::new(child.stdin.take()));
        let queue = Arc::new(Mutex::new(VecDeque::new()));
        let stdout: ChildStdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("stdout pipe missing"))?;
        let stderr: ChildStderr = child
            .stderr
            .take()
            .ok_or_else(|| io::Error::other("stderr pipe missing"))?;
        pump_stream(BufReader::new(stdout), Arc::clone(&queue));
        pump_stream(BufReader::new(stderr), Arc::clone(&queue));
        let pid = child.id();
        let stats = Arc::new(Mutex::new(None));
        let spark = Arc::new(Mutex::new(Sparkline::default()));
        {
            let stats = Arc::clone(&stats);
            let spark = Arc::clone(&spark);
            thread::spawn(move || {
                let mut previous: Option<(Duration, Instant)> = None;
                loop {
                    thread::sleep(Duration::from_millis(1_000));
                    let Some(metrics) = sample_metrics(pid) else {
                        // Child gone (or platform without a sampler): the
                        // main loop notices the exit via try_wait.
                        continue;
                    };
                    let now = Instant::now();
                    let cpu_percent = previous
                        .map(|(busy, at)| cpu_percent(busy, at, metrics.cpu_busy, now))
                        .unwrap_or(0.0);
                    previous = Some((metrics.cpu_busy, now));
                    *stats.lock().expect("stats mutex") = Some(Stats {
                        working_set: metrics.working_set,
                        threads: metrics.threads,
                        cpu_percent,
                    });
                    spark.lock().expect("spark mutex").push(metrics.working_set);
                }
            });
        }
        Ok(Engine {
            child: Mutex::new(child),
            stdin,
            queue,
            stats,
            spark,
            stop_signal: Arc::new(AtomicBool::new(false)),
        })
    }

    fn send_command(&self, line: &str) -> io::Result<()> {
        let mut guard = self.stdin.lock().expect("stdin mutex");
        let stdin = guard
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "server stdin is closed"))?;
        writeln!(stdin, "{line}")?;
        stdin.flush()
    }

    fn poll_exit(&self) -> io::Result<Option<i32>> {
        self.child
            .lock()
            .expect("child mutex")
            .try_wait()
            .map(|status| status.map(|done| done.code().unwrap_or(1)))
    }
}

/// Move pending server output into the session.
fn drain_queue(engine: &Engine, session: &mut Session) {
    loop {
        let line = {
            let mut pending = engine.queue.lock().expect("queue mutex");
            pending.pop_front()
        };
        let Some(line) = line else { break };
        session.push_line(line);
    }
}

/// Forward one normalized command unless a graceful stop is already in
/// flight; mirrors the C# SendCurrentCommand/SendCommand gating.
fn submit(engine: &Engine, session: &mut Session, raw: &str) {
    let normalized = normalize_command(raw);
    if normalized.is_empty() {
        return;
    }
    if is_stop_command(&normalized) {
        if session.request_stop() {
            let _ = engine.send_command("/stop");
        }
        return;
    }
    if session.stopping {
        return;
    }
    match engine.send_command(&normalized) {
        Ok(()) => {
            session.push_line(format!("> {normalized}"));
        }
        Err(error) => {
            session.push_line(format!("ERROR: Cannot send command: {error}"));
        }
    }
}

fn main() -> io::Result<()> {
    let config = parse_args(std::env::args().skip(1)).map_err(|message| {
        eprintln!("{message}");
        io::Error::new(io::ErrorKind::InvalidInput, message)
    })?;
    let engine = Engine::start(&config.server, &config.server_args).map_err(|error| {
        eprintln!("ERROR: Could not start server: {error}");
        error
    })?;
    let stop_signal = Arc::clone(&engine.stop_signal);
    let _ = ctrlc::set_handler(move || {
        stop_signal.store(true, Ordering::SeqCst);
    });
    let mut session = Session {
        status: "Running (Minecraft Java 1.7.10)".to_owned(),
        ..Session::default()
    };
    let code = if config.headless {
        run_headless(&engine, &mut session)?
    } else {
        run_tui(&engine, &mut session)?
    };
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}

/// Pipe mode: server lines go to stdout with an uptime prefix, commands are
/// read from stdin lines. Used automatically when stdout is not a terminal
/// and by scripted acceptance checks; identical stop semantics.
fn run_headless(engine: &Engine, session: &mut Session) -> io::Result<i32> {
    let (tx, rx): (Sender<String>, Receiver<String>) = mpsc::channel();
    thread::spawn(move || {
        for line in io::stdin().lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let started = Instant::now();
    let mut printed = 0usize;
    loop {
        drain_queue(engine, session);
        if engine.stop_signal.load(Ordering::SeqCst) && session.request_stop() {
            let _ = engine.send_command("/stop");
        }
        while let Ok(line) = rx.try_recv() {
            submit(engine, session, &line);
        }
        printed = print_new_lines(session, started, printed)?;
        if let Some(code) = engine.poll_exit()? {
            session.observe_exit(code);
            drain_queue(engine, session);
            print_new_lines(session, started, printed)?;
            return Ok(code);
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn print_new_lines(session: &Session, started: Instant, printed: usize) -> io::Result<usize> {
    let stdout = io::stdout();
    let mut out = stdout.lock();
    // The ring can drop old lines under flood; clamp so a shift never
    // re-prints or skips.
    let start = printed.min(session.lines.len());
    for line in session.lines.iter().skip(start) {
        writeln!(out, "[{}] {line}", elapsed_hhmmss(started.elapsed()))?;
    }
    out.flush()?;
    Ok(session.lines.len())
}

fn elapsed_hhmmss(elapsed: Duration) -> String {
    let total = elapsed.as_secs();
    format!(
        "{:02}:{:02}:{:02}",
        total / 3600,
        (total / 60) % 60,
        total % 60
    )
}

/// The interactive front-end: alternate screen + raw mode, restored on
/// every exit path. All exits route through the graceful `/stop` request
/// exactly like the WinForms window close.
fn run_tui(engine: &Engine, session: &mut Session) -> io::Result<i32> {
    use crossterm::execute;
    use crossterm::terminal::{
        disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
    };

    enable_raw_mode().map_err(|error| io::Error::other(format!("raw mode: {error}")))?;
    let mut screen = io::stdout();
    execute!(screen, EnterAlternateScreen)
        .map_err(|error| io::Error::other(format!("alternate screen: {error}")))?;
    let result = tui_loop(engine, session, &mut screen);
    let cleanup = execute!(screen, LeaveAlternateScreen).and_then(|_| disable_raw_mode());
    if cleanup.is_err() {
        eprintln!("WARNING: terminal restore failed; run `reset` if the shell looks broken");
    }
    result
}

fn tui_loop(engine: &Engine, session: &mut Session, screen: &mut impl Write) -> io::Result<i32> {
    use crossterm::event::{self, Event, KeyCode, KeyEventKind};

    let started = Instant::now();
    let mut input = String::new();
    let mut scrollback = 0usize;
    loop {
        drain_queue(engine, session);
        if let Some(code) = engine.poll_exit()? {
            session.observe_exit(code);
        }
        if engine.stop_signal.load(Ordering::SeqCst) && session.request_stop() {
            let _ = engine.send_command("/stop");
        }
        let stats = *engine.stats.lock().expect("stats mutex");
        render(
            screen,
            session,
            stats,
            &engine.spark,
            started,
            &input,
            scrollback,
        )?;
        if session.exit_code.is_some() {
            // Server finished: only a quit key leaves, exit code propagates.
            if let Ok(Event::Key(key)) = event::read() {
                if key.kind == KeyEventKind::Press
                    && matches!(key.code, KeyCode::Char('q') | KeyCode::Esc)
                {
                    return Ok(session.exit_code.unwrap_or(1));
                }
            }
            continue;
        }
        if !event::poll(Duration::from_millis(120)).unwrap_or(false) {
            continue;
        }
        let Ok(event) = event::read() else { continue };
        let Event::Key(key) = event else { continue };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        if handle_key(engine, session, key, &mut input, &mut scrollback) {
            // Ctrl+Q during an in-flight graceful stop: the child saves on
            // its own, so leaving the console is safe.
            return Ok(session.exit_code.unwrap_or(0));
        }
    }
}

/// Returns true when the console should quit (only valid while a graceful
/// stop is already in flight).
fn handle_key(
    engine: &Engine,
    session: &mut Session,
    key: crossterm::event::KeyEvent,
    input: &mut String,
    scrollback: &mut usize,
) -> bool {
    use crossterm::event::{KeyCode, KeyModifiers};

    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Enter => {
            let raw = std::mem::take(input);
            submit(engine, session, &raw);
        }
        KeyCode::Backspace => {
            input.pop();
        }
        // Ctrl+C mirrors closing the window: graceful stop only.
        KeyCode::Char('c') if ctrl => {
            if session.request_stop() {
                let _ = engine.send_command("/stop");
            }
        }
        // Ctrl+Q leaves only once a graceful stop is already in flight.
        KeyCode::Char('q') if ctrl && session.stopping => return true,
        KeyCode::Char(c) if !ctrl => input.push(c),
        KeyCode::PageUp => *scrollback = scrollback.saturating_add(10),
        KeyCode::PageDown => *scrollback = scrollback.saturating_sub(10),
        KeyCode::End => *scrollback = 0,
        _ => {}
    }
    false
}

/// Build the whole frame into one write to minimise flicker: header,
/// left pane (stats/players) | right pane (log tail), status and input.
fn render(
    screen: &mut impl Write,
    session: &Session,
    stats: Option<Stats>,
    spark: &Arc<Mutex<Sparkline>>,
    started: Instant,
    input: &str,
    scrollback: usize,
) -> io::Result<()> {
    use crossterm::terminal::size;

    let (cols, rows) = size().unwrap_or((80, 24));
    let cols = usize::from(cols).max(40);
    let rows = usize::from(rows).max(12);
    let left_width = (cols / 3).clamp(20, 34);
    let right_width = cols - left_width - 3;

    let graph = spark.lock().expect("spark mutex").render(left_width);
    let stats_lines = match stats {
        Some(stats) => {
            let mut lines = vec![
                "Stats".to_owned(),
                format!("Memory: {} MiB", stats.working_set / (1024 * 1024)),
            ];
            if !graph.is_empty() {
                lines.push(graph);
            }
            lines.extend(
                [
                    format!("Threads: {}", stats.threads),
                    format!("CPU: {:.1}% (all cores)", stats.cpu_percent),
                    "Avg tick: not available".to_owned(),
                    format!("Players: {}/8", session.players.len()),
                ]
                .map(String::from),
            );
            lines
        }
        None => vec![
            "Stats".to_owned(),
            "Memory: waiting for server".to_owned(),
            "Threads: -".to_owned(),
            "CPU: -".to_owned(),
            "Avg tick: not available".to_owned(),
            format!("Players: {}/8", session.players.len()),
        ],
    };
    let names = session.players.display_names();
    let mut left_pane: Vec<String> = stats_lines;
    left_pane.push(String::new());
    left_pane.push("Players".to_owned());
    for name in names {
        left_pane.push(format!("  {name}"));
    }

    // Log window: the tail above the current scrollback position.
    let body_rows = rows - 3;
    let end = session.lines.len().saturating_sub(scrollback);
    let first = end.saturating_sub(body_rows);
    let visible: Vec<&str> = session
        .lines
        .iter()
        .skip(first)
        .take(body_rows)
        .map(String::as_str)
        .collect();

    let mut frame = String::with_capacity(cols * rows * 2 + 64);
    frame.push_str("\x1b[?25l\x1b[H\x1b[2J");
    frame.push_str(&fit(
        &format!(
            "Minecraft server - IndustrialRust1710 (1.7.10)   uptime {}",
            elapsed_hhmmss(started.elapsed())
        ),
        cols,
    ));
    frame.push_str("\r\n");
    for row in 0..body_rows {
        let left_text = left_pane.get(row).map(String::as_str).unwrap_or("");
        let right_text = visible.get(row).copied().unwrap_or("");
        frame.push_str(&fit(left_text, left_width));
        frame.push_str(" | ");
        frame.push_str(&fit(right_text, right_width));
        frame.push_str("\r\n");
    }
    let status_owned;
    let status: &str = if let Some(code) = session.exit_code {
        status_owned = format!("Stopped (exit code {code}). Press q to quit.");
        &status_owned
    } else if session.stopping {
        "Stopping gracefully (saving world)... Ctrl+C re-sends stop, Ctrl+Q quits"
    } else {
        &session.status
    };
    frame.push_str(&fit(status, cols));
    frame.push_str("\r\n");
    frame.push_str(&fit(&format!("> {input}"), cols));
    frame.push_str("\x1b[?25h");
    screen.write_all(frame.as_bytes())?;
    screen.flush()
}

/// Fixed-width cell: ANSI escape sequences and stray control bytes are
/// stripped (never trust the pipe), tabs become spaces, and the *visible*
/// text is padded/truncated to exactly `width` display columns.
fn fit(text: &str, width: usize) -> String {
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if out.chars().count() >= width {
            break;
        }
        if c == '\u{1b}' {
            // Drop the whole sequence, not just the lead byte, so the
            // `[0m` tail of a colour code never reaches the screen.
            if chars.next_if_eq(&'[').is_some() {
                for c in chars.by_ref() {
                    if c.is_ascii_alphabetic() || c == '~' {
                        break;
                    }
                }
            } else {
                chars.next();
            }
            continue;
        }
        if c == '\t' {
            out.push(' ');
        } else if !c.is_control() {
            out.push(c);
        }
    }
    while out.chars().count() < width {
        out.push(' ');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_matches_the_winforms_smoke_cases() {
        assert_eq!(normalize_command(" list "), "/list");
        assert_eq!(normalize_command("/save"), "/save");
        assert_eq!(normalize_command(" stop "), "/stop");
        assert_eq!(normalize_command("   "), "");
    }

    #[test]
    fn stop_detection_is_case_insensitive() {
        assert!(is_stop_command("/stop"));
        assert!(is_stop_command("/STOP"));
        assert!(!is_stop_command("/stopsay"));
        assert!(!is_stop_command("/list"));
    }

    #[test]
    fn join_and_left_follow_the_csharp_regex_shape() {
        assert_eq!(
            parse_join("joined: RustTester (127.0.0.1:5000)"),
            Some("RustTester")
        );
        assert_eq!(parse_join("joined: a ("), Some("a"));
        assert_eq!(parse_join("joined:  x ("), None); // name must start first
        assert_eq!(parse_join("joined:  ("), None);
        assert_eq!(parse_join("joined: seventeenchars12345 ("), None); // > 16
        assert_eq!(parse_join("joined: x-1 ("), None); // dash is not a name char
        assert_eq!(parse_join("nope"), None);
        assert_eq!(parse_left("left: RustTester"), Some("RustTester"));
        assert_eq!(parse_left("left: RustTester   "), Some("RustTester"));
        assert_eq!(parse_left("left: RustTester lag"), None);
        assert_eq!(parse_left("joined: no"), None);
    }

    #[test]
    fn keepalive_status_is_case_insensitive() {
        assert!(is_keepalive_timeout("kick category=KeepAlive_Timeout id=2"));
        assert!(!is_keepalive_timeout("plain chat line"));
    }

    #[test]
    fn players_are_deduplicated_case_insensitively_and_sorted() {
        let mut players = Players::default();
        players.add("Zara");
        players.add("alan");
        players.add("ALAN");
        assert_eq!(players.display_names(), vec!["alan", "Zara"]);
        players.remove("AlAn");
        assert_eq!(players.display_names(), vec!["Zara"]);
        players.clear();
        assert_eq!(players.len(), 0);
    }

    #[test]
    fn session_tracks_players_and_bounded_log() {
        let mut session = Session::default();
        assert!(session.push_line("joined: Betsy (1/1)".to_owned()));
        assert_eq!(session.players.len(), 1);
        assert!(!session.push_line("chat".to_owned()));
        for i in 0..(MAX_LOG_LINES + 25) {
            session.push_line(format!("line {i}"));
        }
        assert_eq!(session.lines.len(), MAX_LOG_LINES);
        assert_eq!(
            session.lines.back().unwrap(),
            &format!("line {}", MAX_LOG_LINES + 24)
        );
        assert_eq!(session.lines.front().unwrap(), "line 25");
        assert!(session.push_line("left: Betsy".to_owned()));
        assert_eq!(session.players.len(), 0);
    }

    #[test]
    fn graceful_stop_is_requested_once_and_never_after_exit() {
        let mut session = Session::default();
        assert!(session.request_stop());
        assert!(!session.request_stop());
        assert!(session.stopping);
        session.observe_exit(3);
        assert!(!session.request_stop());
        assert_eq!(session.exit_code, Some(3));
        // observe_exit is idempotent and clears players.
        session.observe_exit(7);
        assert_eq!(session.exit_code, Some(3));
        assert_eq!(session.players.len(), 0);
    }

    #[test]
    fn args_require_the_server_and_forward_the_rest() {
        let config = parse_args(
            [
                "--server",
                "bin\\server.exe",
                "--headless",
                "--",
                "--whitelist",
                "wl.json",
                "x y",
            ]
            .map(str::to_owned),
        )
        .unwrap();
        assert_eq!(config.server.to_str().unwrap(), "bin\\server.exe");
        assert!(config.headless);
        assert_eq!(config.server_args, vec!["--whitelist", "wl.json", "x y"]);
        assert!(parse_args(["--headless".to_owned()]).is_err());
        assert!(parse_args(["--nope".to_owned()]).is_err());
        assert!(parse_args(["--server".to_owned()]).is_err());
    }

    #[test]
    fn cpu_percentage_is_per_core_and_never_negative() {
        let now = Instant::now();
        // Busy for the whole 200 ms wall window on every core measured.
        let window = Duration::from_millis(200);
        let busy = Duration::from_millis(200);
        let percent = cpu_percent(Duration::ZERO, now, busy, now + window);
        let cores = std::thread::available_parallelism().unwrap().get() as f64;
        let expected = 100.0 / cores; // 200ms busy over a 200ms wall window
        assert!(
            (percent - expected).abs() < 0.01,
            "got {percent}, expected {expected}"
        );
        // Clock going backwards clamps to zero.
        assert_eq!(
            cpu_percent(
                Duration::from_secs(5),
                now,
                Duration::from_secs(1),
                now + Duration::from_secs(1)
            ),
            0.0
        );
        assert_eq!(
            cpu_percent(Duration::ZERO, now, Duration::from_secs(1), now),
            0.0
        );
    }

    #[test]
    fn proc_stat_parse_handles_parenthesized_comm() {
        // Real /proc/<pid>/stat layout: comm may contain spaces.
        let line = "42 (weird name) S 1 42 42 0 -1 4194304 100 0 0 0 1234 567 0 0 20 0 12 0 999";
        let (ticks, threads) = parse_proc_stat(line).unwrap();
        assert_eq!(ticks, 1234 + 567);
        assert_eq!(threads, 12);
        assert!(parse_proc_stat("no parens").is_none());
    }

    #[test]
    fn elapsed_clock_formats_padded() {
        assert_eq!(elapsed_hhmmss(Duration::from_secs(0)), "00:00:00");
        assert_eq!(elapsed_hhmmss(Duration::from_secs(3_725)), "01:02:05");
    }

    #[test]
    fn fit_pads_and_strips_escape_sequences_entirely() {
        assert_eq!(fit("ab", 5), "ab   ");
        // ESC and the whole `[0m` tail vanish; visible text is padded.
        assert_eq!(fit("a\tb\x1b[0mcd", 6), "a bcd ");
        assert_eq!(fit("123456789", 4), "1234");
    }

    #[test]
    fn render_writes_a_bounded_frame_and_never_panics_on_small_terms() {
        let mut session = Session::default();
        session.push_line("joined: Betsy (1/1)".to_owned());
        for i in 0..40 {
            session.push_line(format!("log {i}"));
        }
        let mut out: Vec<u8> = Vec::new();
        render(
            &mut out,
            &session,
            Some(Stats::default()),
            &Arc::new(Mutex::new(Sparkline::default())),
            Instant::now(),
            "say hi",
            7,
        )
        .unwrap();
        let frame = String::from_utf8(out).unwrap();
        assert!(frame.contains("Betsy"));
        assert!(!frame.contains("\t"));
        // Every rendered row respects the 40-column minimum width.
        for row in frame
            .strip_prefix("\x1b[?25l\x1b[H\x1b[2J")
            .unwrap()
            .split("\r\n")
        {
            if row.is_empty() {
                continue;
            }
            let body: String = row.chars().take_while(|c| *c != '\x1b').collect();
            assert!(body.chars().count() >= 40, "row too short: {body:?}");
        }
    }

    #[test]
    fn sparkline_ring_keeps_only_the_latest_160_samples() {
        let mut spark = Sparkline::default();
        assert_eq!(spark.render(40), "");
        for value in 1..=200_u64 {
            spark.push(value * 1_024);
        }
        let graph = spark.render(200);
        assert_eq!(graph.chars().count(), SPARK_CAPACITY);
        // Oldest surviving sample is the minimum, newest the maximum.
        assert!(graph.starts_with(SPARK_BLOCKS[0]));
        assert!(graph.ends_with(SPARK_BLOCKS[7]));
    }

    #[test]
    fn sparkline_scales_between_the_windows_own_min_and_max() {
        let mut spark = Sparkline::default();
        for value in [100_u64, 150, 200] {
            spark.push(value);
        }
        assert_eq!(spark.render(10), "▁▄█");
        // A flat window draws the baseline block everywhere.
        let mut flat = Sparkline::default();
        for _ in 0..3 {
            flat.push(77);
        }
        assert_eq!(flat.render(10), "▁▁▁");
    }

    #[test]
    fn sparkline_narrow_windows_show_the_most_recent_history() {
        let mut spark = Sparkline::default();
        for value in [200_u64, 100, 150, 200] {
            spark.push(value);
        }
        assert_eq!(spark.render(2), "▄█");
        assert_eq!(spark.render(4), "█▁▄█");
    }

    #[test]
    fn frame_draws_the_working_set_graph_once_samples_exist() {
        let session = Session::default();
        let spark = Arc::new(Mutex::new(Sparkline::default()));
        for value in [10_u64, 20, 15] {
            spark.lock().unwrap().push(value * 1_048_576);
        }
        let mut out: Vec<u8> = Vec::new();
        render(
            &mut out,
            &session,
            Some(Stats::default()),
            &spark,
            Instant::now(),
            "",
            0,
        )
        .unwrap();
        let frame = String::from_utf8(out).unwrap();
        assert!(frame.contains("▁"), "graph missing from frame");
    }
}
