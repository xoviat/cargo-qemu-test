use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use libtest_mimic::Failed;
use serde_json::Value;

use crate::defmt::DefmtInfo;
use crate::elf::EmbeddedTest;

/// QEMU defaults for a target triple.
#[derive(Debug, Clone, Copy)]
pub struct QemuTarget {
    pub system: &'static str,
    pub machine: &'static str,
    pub cpu: Option<&'static str>,
}

/// Built-in QEMU selection for common embedded targets.
pub fn qemu_for_target(target: &str) -> Option<QemuTarget> {
    Some(match target {
        "thumbv6m-none-eabi" | "thumbv7m-none-eabi" | "thumbv7m-none-eabihf" => QemuTarget {
            system: "qemu-system-arm",
            machine: "mps2-an385",
            cpu: Some("cortex-m3"),
        },
        "thumbv7em-none-eabi" | "thumbv7em-none-eabihf" => QemuTarget {
            system: "qemu-system-arm",
            machine: "mps2-an386",
            cpu: Some("cortex-m4"),
        },
        "thumbv8m.base-none-eabi" | "thumbv8m.main-none-eabi" | "thumbv8m.main-none-eabihf" => {
            QemuTarget {
                system: "qemu-system-arm",
                machine: "mps2-an505",
                cpu: Some("cortex-m33"),
            }
        }
        "aarch64-unknown-none" | "aarch64-unknown-none-softfloat" => QemuTarget {
            system: "qemu-system-aarch64",
            machine: "virt",
            cpu: Some("cortex-a53"),
        },
        "riscv32imac-unknown-none-elf" | "riscv32imc-unknown-none-elf" => QemuTarget {
            system: "qemu-system-riscv32",
            machine: "virt",
            cpu: None,
        },
        "riscv64gc-unknown-none-elf" | "riscv64imac-unknown-none-elf" => QemuTarget {
            system: "qemu-system-riscv64",
            machine: "virt",
            cpu: None,
        },
        // Xtensa: requires the Espressif QEMU fork (esp-develop), patched for
        // OpenOCD-style semihosting -- see docs/installing-qemu.md#xtensa.
        "xtensa-esp32-none-elf" => QemuTarget {
            system: "qemu-system-xtensa",
            machine: "esp32",
            cpu: None,
        },
        "xtensa-esp32s2-none-elf" => QemuTarget {
            system: "qemu-system-xtensa",
            machine: "esp32s2",
            cpu: None,
        },
        "xtensa-esp32s3-none-elf" => QemuTarget {
            system: "qemu-system-xtensa",
            machine: "esp32s3",
            cpu: None,
        },
        _ => return None,
    })
}

/// Extra QEMU arguments implied by the machine defaults (must match the
/// generated linker scripts, e.g. RAM size).
pub fn default_board_args(target: &str) -> Vec<String> {
    if target.starts_with("riscv") {
        // Direct kernel boot: no OpenSBI, and 128 MiB to match the generated link script.
        vec!["-bios".into(), "none".into(), "-m".into(), "128M".into()]
    } else {
        Vec::new()
    }
}

/// Everything needed to launch QEMU for one test case.
#[derive(Debug, Clone)]
pub struct QemuOptions {
    pub binary: PathBuf,
    pub machine: String,
    pub cpu: Option<String>,
    pub board_args: Vec<String>,
    pub extra_args: Vec<String>,
    pub timeout: Duration,
    pub verbose: bool,
    /// Print the full captured output of passing tests (`--show-output`).
    pub show_output: bool,
}

fn parse_qemu_version(text: &str) -> Option<(u32, u32)> {
    let tail = text.split("version ").nth(1)?;
    let (maj, rest) = tail.split_once('.')?;
    let min: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    Some((maj.parse().ok()?, min.parse().ok()?))
}

/// Parse `<qemu-binary> --version` into `(major, minor)`.
fn qemu_version(binary: &Path) -> Option<(u32, u32)> {
    let out = std::process::Command::new(binary)
        .arg("--version")
        .output()
        .ok()?;
    parse_qemu_version(&String::from_utf8_lossy(&out.stdout))
}

/// Minimum `qemu-system-arm` for the TZ MPS2 boards (`mps2-an505`/`an519`/`an521`).
///
/// Older releases use a different SSE-200 memory map (the SSRAM banks moved in
/// QEMU 8.0) and are not supported; this matrix is verified against QEMU 8.2.x,
/// the version `apt install qemu-system-arm` provides on Ubuntu 24.04 /
/// GitHub Actions `ubuntu-latest`.
const MIN_MPS2TZ_QEMU: (u32, u32) = (8, 0);

// ---------------------------------------------------------------------------
// Monitor socket + QMP handshake (the mps2-an5 `-S` workaround, gh-10)
// ---------------------------------------------------------------------------

/// Maximum usable byte length of a unix-socket path on this platform: the
/// `sockaddr_un.sun_path` buffer minus its NUL terminator. Both QEMU's
/// `bind()` and our client must fit within it, so a path that fits here fits
/// on both ends of the connection.
#[cfg(windows)]
const SUN_PATH_MAX: usize = 107; // winsock `sun_path[108]`
#[cfg(any(target_os = "linux", target_os = "android"))]
const SUN_PATH_MAX: usize = 107; // Linux `sun_path[108]`
#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
const SUN_PATH_MAX: usize = 103; // macOS/BSD `sun_path[104]`

/// Total budget for connecting to QEMU's monitor and confirming the guest is
/// running. gh-10: the old code gave up after 5 × 150 ms and merely warned;
/// a handshake failure is now a hard error, so QEMU gets a realistic window
/// to create its socket (typically ~100 ms after `spawn`).
const HANDSHAKE_BUDGET: Duration = Duration::from_secs(3);

/// Poll interval while QEMU has not yet created its monitor socket.
const HANDSHAKE_POLL: Duration = Duration::from_millis(50);

/// Cap on a single QMP line (greetings and events are a few hundred bytes).
const MAX_QMP_LINE: usize = 64 * 1024;

/// QMP commands spoken by the handshake (shared with the fake-server tests).
const QMP_CAPABILITIES: &str = r#"{"execute":"qmp_capabilities"}"#;
const QMP_SYSTEM_RESET: &str = r#"{"execute":"system_reset"}"#;
const QMP_CONT: &str = r#"{"execute":"cont"}"#;
const QMP_QUERY_STATUS: &str = r#"{"execute":"query-status"}"#;

/// Per-process counter so parallel tests never share a socket path.
static NEXT_SOCKET_SEQ: AtomicU64 = AtomicU64::new(0);

/// Byte length `p` will have inside `sockaddr_un.sun_path`.
fn path_bytes(p: &Path) -> usize {
    p.as_os_str().as_encoded_bytes().len()
}

/// Deterministic FNV-1a of `(pid, seq)` — the basis of shortened socket
/// names that stay unique per test even when the readable name does not fit.
fn socket_name_hash(pid: u32, seq: u64) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in pid.to_le_bytes().iter().chain(seq.to_le_bytes().iter()) {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Candidate socket file names for one test, most readable first and then
/// progressively shorter (gh-10: a deep temp dir — e.g. macOS `$TMPDIR` or a
/// Windows redirected temp — shortens the *filename*, it does not move the
/// socket out of the temp dir).
fn socket_name_candidates(pid: u32, seq: u64) -> Vec<String> {
    let h = format!("{:016x}", socket_name_hash(pid, seq));
    let mut names = vec![
        format!("cqtest-{pid}-{seq}.sock"),
        format!("cq{pid:x}-{seq:x}"),
    ];
    // Truncated hex tails: shorter each step, still unique enough per
    // (pid, seq) — used only in dirs too deep for the names above.
    for width in [16usize, 12, 10, 8, 6] {
        names.push(format!("c{}", &h[..width]));
    }
    names
}

/// The first candidate whose full path fits `dir` under [`SUN_PATH_MAX`].
fn socket_path_in(dir: &Path, pid: u32, seq: u64) -> Option<PathBuf> {
    socket_name_candidates(pid, seq)
        .into_iter()
        .map(|name| dir.join(name))
        .find(|p| path_bytes(p) <= SUN_PATH_MAX)
}

/// The cargo target directory (for the deep-temp-dir fallback):
/// `CARGO_TARGET_DIR` if set, else `cargo metadata`'s `target_directory`
/// (cached; only consulted when the temp dir does not fit), else `<cwd>/target`.
fn cargo_target_dir() -> Option<PathBuf> {
    if let Some(v) = std::env::var_os("CARGO_TARGET_DIR") {
        let p = PathBuf::from(v);
        return Some(if p.is_absolute() {
            p
        } else {
            std::env::current_dir().ok()?.join(p)
        });
    }
    static CACHE: OnceLock<Option<PathBuf>> = OnceLock::new();
    CACHE
        .get_or_init(|| {
            cargo_metadata::MetadataCommand::new()
                .no_deps()
                .exec()
                .ok()
                .map(|m| m.target_directory.into_std_path_buf())
        })
        .clone()
}

/// Where the QEMU monitor socket for one test goes (gh-10): the OS temp dir
/// with a readable name, the same dir with a shortened name if the readable
/// one does not fit the platform's `sun_path`, then — only if even the
/// shortest name fails — the cargo target dir.
fn monitor_socket_path() -> Result<PathBuf, Failed> {
    let pid = std::process::id();
    let seq = NEXT_SOCKET_SEQ.fetch_add(1, Ordering::Relaxed);
    let temp = std::env::temp_dir();
    if let Some(p) = socket_path_in(&temp, pid, seq) {
        return Ok(p);
    }
    // The temp dir is too deep even for the shortest name: fall back to the
    // cargo target dir (gh-10).
    let mut dirs = vec![temp];
    if let Some(t) = cargo_target_dir() {
        dirs.push(t);
    }
    socket_path_in_dirs(&dirs, pid, seq).ok_or_else(|| {
        Failed::from(format!(
            "no room for the QEMU monitor socket: {} are all deeper than this platform's {SUN_PATH_MAX}-byte sun_path limit allows; set TMPDIR/TEMP or CARGO_TARGET_DIR to a shorter directory",
            dirs.iter()
                .map(|d| format!("`{}`", d.display()))
                .collect::<Vec<_>>()
                .join(" and ")
        ))
    })
}

/// First path that fits, trying `dirs` in order (temp dir first, then the
/// cargo target dir fallback).
fn socket_path_in_dirs(dirs: &[PathBuf], pid: u32, seq: u64) -> Option<PathBuf> {
    dirs.iter().find_map(|d| socket_path_in(d, pid, seq))
}

/// Removes the monitor socket file when the run ends (best-effort; the name
/// is unique per test, so a leftover can never collide).
struct SocketFile(PathBuf);

impl Drop for SocketFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// `-qmp unix:<path>,server,nowait` as a single argv element (OsString: the
/// path may be non-UTF-8 on Unix).
fn qmp_unix_arg(path: &Path) -> OsString {
    let mut s = OsString::from("unix:");
    s.push(path);
    s.push(",server,nowait");
    s
}

/// The stream type behind the monitor socket: std's `UnixStream` on Unix,
/// the `uds_windows` lookalike over winsock `AF_UNIX` on Windows (std's own
/// `UnixStream` is still an unstable feature there).
#[cfg(unix)]
type MonitorStream = std::os::unix::net::UnixStream;
#[cfg(windows)]
type MonitorStream = uds_windows::UnixStream;

/// One QMP conversation over the monitor socket: newline-delimited JSON,
/// greeting and unsolicited events skipped, `return`/`error` = a reply.
struct QmpConn {
    stream: MonitorStream,
    buf: Vec<u8>,
}

impl QmpConn {
    fn connect(path: &Path) -> io::Result<Self> {
        let stream = MonitorStream::connect(path)?;
        stream.set_read_timeout(Some(Duration::from_millis(500)))?;
        stream.set_write_timeout(Some(Duration::from_secs(1)))?;
        Ok(Self {
            stream,
            buf: Vec::new(),
        })
    }

    fn send(&mut self, cmd: &str) -> Result<(), String> {
        self.stream
            .write_all(cmd.as_bytes())
            .map_err(|e| format!("write {cmd}: {e}"))?;
        self.stream
            .write_all(b"\n")
            .map_err(|e| format!("write {cmd}: {e}"))?;
        self.stream.flush().map_err(|e| format!("flush {cmd}: {e}"))
    }

    /// Read lines until QMP answers with `return`/`error`, skipping the
    /// greeting and unsolicited events (gh-10: no more scraping the HMP
    /// banner/echo for a substring within a 64-byte window).
    fn recv_reply(&mut self, deadline: Instant) -> Result<Value, String> {
        loop {
            if let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = self.buf.drain(..=pos).collect();
                let text = String::from_utf8_lossy(&line[..pos]);
                let text = text.trim();
                if !text.is_empty() {
                    let v: Value = serde_json::from_str(text)
                        .map_err(|e| format!("non-JSON monitor reply {text:?}: {e}"))?;
                    if v.get("return").is_some() || v.get("error").is_some() {
                        return Ok(v);
                    }
                }
                continue;
            }
            if self.buf.len() > MAX_QMP_LINE {
                return Err(format!("monitor reply exceeded {MAX_QMP_LINE} bytes"));
            }
            if Instant::now() >= deadline {
                return Err("timed out waiting for monitor reply".into());
            }
            let mut chunk = [0u8; 4096];
            match self.stream.read(&mut chunk) {
                Ok(0) => return Err("monitor connection closed by qemu".into()),
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::Interrupted
                    ) =>
                {
                    continue;
                }
                Err(e) => return Err(format!("read monitor reply: {e}")),
            }
        }
    }

    /// Send `cmd` and wait for its reply, mapping a QMP `error` reply to `Err`.
    fn call(&mut self, cmd: &str, deadline: Instant) -> Result<Value, String> {
        self.send(cmd)?;
        let v = self.recv_reply(deadline)?;
        expect_qmp_return(cmd, &v)?;
        Ok(v)
    }
}

/// Map a QMP reply to `Err` when it is an `error` object.
fn expect_qmp_return(cmd: &str, v: &Value) -> Result<(), String> {
    match v.get("error") {
        Some(err) => Err(format!(
            "qmp {cmd}: {}",
            err.get("desc")
                .and_then(|d| d.as_str())
                .unwrap_or("error reply")
        )),
        None => Ok(()),
    }
}

/// `query-status` → the `status` string (`"running"`, `"paused"`, ...).
fn qmp_query_status(conn: &mut QmpConn, deadline: Instant) -> Result<String, String> {
    let v = conn.call(QMP_QUERY_STATUS, deadline)?;
    v.get("return")
        .and_then(|r| r.get("status"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("query-status reply has no status field: {v}"))
}

/// One connect-and-drive attempt. `reset_sent` is handshake-wide: only the
/// first successful connection may `system_reset` (gh-10: a retry must never
/// reset a guest that is already running its test).
fn qmp_attempt(path: &Path, reset_sent: &mut bool, deadline: Instant) -> Result<(), String> {
    let mut conn = QmpConn::connect(path).map_err(|e| format!("connect: {e}"))?;
    conn.call(QMP_CAPABILITIES, deadline)?;
    if !*reset_sent {
        conn.send(QMP_SYSTEM_RESET)?;
        // The reset is on the wire the moment the write succeeds — record it
        // before waiting for the reply so a lost reply can never double-reset.
        *reset_sent = true;
        let v = conn.recv_reply(deadline)?;
        expect_qmp_return(QMP_SYSTEM_RESET, &v)?;
    }
    let mut status = qmp_query_status(&mut conn, deadline)?;
    if status != "running" {
        conn.call(QMP_CONT, deadline)?;
        status = qmp_query_status(&mut conn, deadline)?;
    }
    if status == "running" {
        Ok(())
    } else {
        Err(format!("vm status is {status:?} after cont"))
    }
}

/// Outcome of the monitor handshake.
#[derive(Debug)]
enum Handshake {
    /// QMP confirmed the guest is running.
    Confirmed,
    /// QEMU exited while the handshake was running; its status decides the
    /// test (a fast semihosting exit outruns the verification).
    Exited(ExitStatus),
    /// No running guest could be confirmed while QEMU stayed alive.
    Failed(String),
}

/// Drive QMP until the guest is confirmed running: connect retries (QEMU
/// creates the socket a moment after `spawn`), one `system_reset` ever,
/// `cont` whenever `query-status` says the guest is not running. Polls
/// `qemu_exited` so a QEMU that dies during the handshake ends it at once
/// instead of burning the budget.
fn qmp_handshake(
    path: &Path,
    mut qemu_exited: impl FnMut() -> Option<ExitStatus>,
    budget: Duration,
    verbose: bool,
) -> Handshake {
    let deadline = Instant::now() + budget;
    let mut reset_sent = false;
    let mut last_err = "never connected".to_string();
    loop {
        if let Some(status) = qemu_exited() {
            return Handshake::Exited(status);
        }
        if Instant::now() >= deadline {
            return Handshake::Failed(format!(
                "no running guest confirmed within {:.1}s (last error: {last_err})",
                budget.as_secs_f32()
            ));
        }
        match qmp_attempt(path, &mut reset_sent, deadline) {
            Ok(()) => return Handshake::Confirmed,
            Err(e) => {
                if verbose {
                    eprintln!("qtest: monitor handshake attempt: {e}");
                }
                last_err = e;
                std::thread::sleep(HANDSHAKE_POLL);
            }
        }
    }
}

/// Run one embedded-test test case in a fresh QEMU instance.
///
/// One QEMU boot equals one device reset: QEMU answers the firmware's semihosting
/// `SYS_GET_CMDLINE` with `run_addr <entrypoint>`, the firmware runs the test and
/// reports the outcome via `SYS_EXIT(_EXTENDED)`, which QEMU forwards as its own
/// process exit code (0 = success, non-zero = failure/abort).
///
/// Returns the outcome — failure messages carry their output tail embedded,
/// exactly as before — together with the raw captured console output, which
/// [`run_one_test`] renders in full for passing tests under `--show-output`
/// (gh-18).
pub fn run_test_in_qemu(
    opts: &QemuOptions,
    kernel: &Path,
    entrypoint: u64,
    defmt: Option<&DefmtInfo>,
) -> (Result<(), Failed>, Vec<u8>) {
    if opts.machine.starts_with("mps2-an5") {
        let ver = qemu_version(&opts.binary).unwrap_or((0, 0));
        if ver < MIN_MPS2TZ_QEMU {
            return (
                Err(format!(
                    "{} is too old for {} (found {}.{}, need >= {}.{}): the SSE-200 memory map differs before QEMU 8.0. Install qemu-system-arm >= 8.0 (see README: `apt install qemu-system-arm` on Ubuntu 24.04 / GitHub Actions `ubuntu-latest`).",
                    opts.binary.display(),
                    opts.machine,
                    ver.0,
                    ver.1,
                    MIN_MPS2TZ_QEMU.0,
                    MIN_MPS2TZ_QEMU.1,
                )
                .into()),
                Vec::new(),
            );
        }
    }
    let mut cmd = Command::new(&opts.binary);
    cmd.arg("-M").arg(&opts.machine);
    if let Some(cpu) = &opts.cpu {
        cmd.arg("-cpu").arg(cpu);
    }
    cmd.args(&opts.board_args);
    cmd.arg("-semihosting-config")
        .arg(format!(
            "enable=on,target=native,arg=run_addr,arg={entrypoint}"
        ))
        .arg("-nographic")
        .arg("-kernel")
        .arg(kernel)
        .args(&opts.extra_args);

    // QEMU <= 7.x mps2-tz machines latch the initial SP/PC before -kernel is
    // loaded ("Loaded reset SP 0x0 PC 0x0 from vector table"), so the CPU
    // starts executing zeroed memory and lockups. Work around: start halted
    // (-S) and drive a QMP monitor over a unix socket with system_reset
    // (re-latches SP/PC from the now-loaded vector table) followed by cont.
    // The socket lives in the OS temp dir with a per-test unique name
    // (shortened to fit the platform's sun_path — see `monitor_socket_path`);
    // QMP's JSON replies replace the old HMP `info status` scrape, whose
    // banner/echo parsing produced the false "connection refused" warnings on
    // every mps2-an5 test (gh-10).
    let tz_reset = opts.machine.starts_with("mps2-an5");
    let mon_path = if tz_reset {
        let path = match monitor_socket_path() {
            Ok(path) => path,
            Err(failed) => return (Err(failed), Vec::new()),
        };
        // A crashed earlier run can leave its socket file behind; QEMU cannot
        // bind over an existing file.
        let _ = std::fs::remove_file(&path);
        cmd.arg("-S").arg("-qmp").arg(qmp_unix_arg(&path));
        Some(path)
    } else {
        None
    };
    // Remove the socket file when this run ends (best-effort; QEMU may have
    // already removed it on exit).
    let _socket_file = mon_path.as_ref().map(|p| SocketFile(p.clone()));

    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if opts.verbose {
        eprintln!("qtest: `{cmd:?}`");
    }

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            return (
                Err(Failed::from(format!(
                    "failed to spawn `{}`: {e}. Is QEMU installed? Use --qemu <path> if it is not in PATH.",
                    opts.binary.display()
                ))),
                Vec::new(),
            );
        }
    };

    // Capture QEMU's stdio (serial + semihosting console) so it cannot deadlock,
    // and show the tail of it whenever a test fails. The readers start before
    // the monitor handshake: once `cont` is sent the guest prints immediately,
    // and a full pipe would block QEMU (and with it the handshake).
    let output = Arc::new(Mutex::new(Vec::<u8>::new()));
    let streams: Vec<Box<dyn std::io::Read + Send>> = vec![
        Box::new(child.stdout.take().expect("stdout is piped")),
        Box::new(child.stderr.take().expect("stderr is piped")),
    ];
    for stream in streams {
        let sink = Arc::clone(&output);
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            let mut reader = stream;
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => sink.lock().unwrap().extend_from_slice(&buf[..n]),
                }
            }
        });
    }

    // Confirm the guest is actually running before waiting on it (gh-10): a
    // failed handshake kills QEMU and fails the test with the handshake error
    // plus QEMU's output tail — never a warning, never a silent halt that
    // shows up later as a 60s timeout. A QEMU that exits during the handshake
    // hands its status to the normal evaluation below (a fast semihosting
    // exit finishes the test before we can verify it).
    let mut early_status: Option<ExitStatus> = None;
    if let Some(path) = &mon_path {
        let outcome = qmp_handshake(
            path,
            || child.try_wait().ok().flatten(),
            HANDSHAKE_BUDGET,
            opts.verbose,
        );
        match outcome {
            Handshake::Confirmed => {
                if opts.verbose {
                    eprintln!("qtest: monitor handshake ok (guest running)");
                }
            }
            Handshake::Exited(status) => early_status = Some(status),
            Handshake::Failed(msg) => {
                let _ = child.kill();
                let _ = child.wait();
                // Let the reader threads drain QEMU's stderr before snapshotting.
                std::thread::sleep(Duration::from_millis(20));
                let output = output.lock().unwrap().clone();
                return (
                    Err(Failed::from(format!(
                        "monitor handshake failed: {msg}{}",
                        output_report(&output, defmt)
                    ))),
                    output,
                );
            }
        }
    }

    // Wait for QEMU to finish — unless the handshake already saw it exit
    // (fast semihosting exit), in which case that status decides the test.
    let status = match early_status {
        Some(status) => status,
        None => {
            let start = Instant::now();
            loop {
                match child.try_wait() {
                    Ok(Some(status)) => break status,
                    Ok(None) => {
                        if start.elapsed() > opts.timeout {
                            let _ = child.kill();
                            let _ = child.wait();
                            let output = output.lock().unwrap().clone();
                            return (
                                Err(Failed::from(format!(
                                    "timed out after {}s (adjust with --timeout){}",
                                    opts.timeout.as_secs(),
                                    output_report(&output, defmt)
                                ))),
                                output,
                            );
                        }
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    Err(e) => {
                        let _ = child.kill();
                        let output = output.lock().unwrap().clone();
                        return (
                            Err(Failed::from(format!("error waiting for qemu: {e}"))),
                            output,
                        );
                    }
                }
            }
        }
    };

    // Give the reader threads a moment to flush.
    std::thread::sleep(Duration::from_millis(20));
    let output = output.lock().unwrap().clone();

    match status.code() {
        Some(0) => (Ok(()), output),
        Some(code) => (
            Err(Failed::from(format!(
                "firmware exited with status {code}{}",
                output_report(&output, defmt)
            ))),
            output,
        ),
        None => (
            Err(Failed::from(
                "qemu terminated by signal (guest crashed at boot -- check vector table, target and machine setup)",
            )),
            output,
        ),
    }
}

/// Decode captured console output into printable lines: decoded defmt log
/// lines when the firmware uses defmt (the bytes on the semihosting console
/// are encoded frames), otherwise the raw text as-is. Shared by the failure
/// tail ([`output_report`]) and `--show-output` ([`render_show_output`]).
fn decode_lines(output: &[u8], defmt: Option<&DefmtInfo>) -> Vec<String> {
    match defmt {
        Some(info) => info.decode_output(output),
        None => String::from_utf8_lossy(output)
            .lines()
            .map(str::to_owned)
            .collect(),
    }
}

/// Render the captured QEMU output shown when a test fails: decoded defmt log
/// lines when the firmware uses defmt, otherwise the raw text tail.
fn output_report(output: &[u8], defmt: Option<&DefmtInfo>) -> String {
    const MAX_LINES: usize = 20;
    const MAX_BYTES: usize = 4000;
    // Defmt frames must not be cut mid-stream, so they decode over the whole
    // buffer; plain text only needs the tail.
    let window = match defmt {
        Some(_) => output,
        None => &output[output.len().saturating_sub(MAX_BYTES)..],
    };
    let lines = decode_lines(window, defmt);
    let tail = if lines.len() > MAX_LINES {
        &lines[lines.len() - MAX_LINES..]
    } else {
        &lines[..]
    };
    if tail.is_empty() {
        String::new()
    } else {
        format!(
            "\n--- qemu output (tail) ---\n{}\n--- end ---",
            tail.join("\n")
        )
    }
}

// ---------------------------------------------------------------------------
// --show-output: full output of passing tests (gh-18)
// ---------------------------------------------------------------------------

/// Process-wide lock held while one `--show-output` block is written, so
/// tests running in parallel can never interleave their blocks.
static SHOW_OUTPUT_LOCK: Mutex<()> = Mutex::new(());

/// Render the full captured output of a passing test for `--show-output`:
/// every line (no tail truncation), decoded through the same plain-text/defmt
/// path as [`output_report`], framed with the test name so parallel blocks
/// stay attributable.
fn render_show_output(name: &str, output: &[u8], defmt: Option<&DefmtInfo>) -> String {
    let lines = decode_lines(output, defmt);
    format!(
        "--- qemu output ({name}) ---\n{}\n--- end ---",
        lines.join("\n")
    )
}

/// Write one complete `--show-output` block to `out`: render first, then
/// write it in a single critical section guarded by [`SHOW_OUTPUT_LOCK`].
fn write_show_output_block(
    out: &mut impl Write,
    name: &str,
    output: &[u8],
    defmt: Option<&DefmtInfo>,
) {
    if output.is_empty() {
        return;
    }
    let block = render_show_output(name, output, defmt);
    let _guard = SHOW_OUTPUT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _ = out.write_all(block.as_bytes());
    // Trailing newline: the next libtest result line starts on its own line.
    let _ = out.write_all(b"\n");
    let _ = out.flush();
}

/// Print the full captured output of one passing test (`--show-output`).
/// Nothing is printed when the guest produced no output at all.
fn emit_show_output(name: &str, output: &[u8], defmt: Option<&DefmtInfo>) {
    let stdout = io::stdout();
    write_show_output_block(&mut stdout.lock(), name, output, defmt);
}

/// Whether `--show-output` should print this run's full captured output.
///
/// A real failure carries its output tail inside its error message (shown
/// exactly once — never duplicated, gh-18); passes and should_panic passes
/// surface their output nowhere else, so they qualify. The `Err` of a
/// should_panic test is discarded by [`run_one_test`], so printing its block
/// cannot duplicate anything either.
fn should_show_output(outcome: &Result<(), Failed>, should_panic: bool) -> bool {
    outcome.is_ok() || should_panic
}

/// Run a single test case. A fresh QEMU instance acts as a device reset; the
/// firmware's semihosting exit code decides the outcome. `should_panic` is
/// inverted here because libtest-mimic 0.8 leaves it to the runner.
///
/// With `--show-output` (gh-18) the full captured console output of a passing
/// test is printed under [`SHOW_OUTPUT_LOCK`]; failing tests keep showing
/// only the tail embedded in their message.
pub fn run_one_test(
    opts: &QemuOptions,
    kernel: &Path,
    test: &EmbeddedTest,
    defmt: Option<&DefmtInfo>,
) -> Result<(), libtest_mimic::Failed> {
    let (outcome, output) = run_test_in_qemu(opts, kernel, test.entrypoint, defmt);
    if opts.show_output && should_show_output(&outcome, test.should_panic) {
        emit_show_output(&test.name, &output, defmt);
    }
    if test.should_panic {
        match outcome {
            Ok(()) => Err(libtest_mimic::Failed::from(
                "test was expected to panic but exited successfully",
            )),
            Err(_) => Ok(()),
        }
    } else {
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    #[test]
    fn qemu_version_parses() {
        // format: "QEMU emulator version 8.2.2 (Debian 1:8.2.2+dfsg-0ubuntu1)"
        assert_eq!(
            parse_qemu_version("QEMU emulator version 8.2.2 (Debian ...)"),
            Some((8, 2))
        );
        assert_eq!(
            parse_qemu_version("QEMU emulator version 9.0.0"),
            Some((9, 0))
        );
        assert_eq!(parse_qemu_version("no version here"), None);
    }

    #[test]
    fn xtensa_targets_use_espressif_qemu() {
        for (triple, machine) in [
            ("xtensa-esp32-none-elf", "esp32"),
            ("xtensa-esp32s2-none-elf", "esp32s2"),
            ("xtensa-esp32s3-none-elf", "esp32s3"),
        ] {
            let t = qemu_for_target(triple).unwrap_or_else(|| panic!("{triple}"));
            assert_eq!(t.system, "qemu-system-xtensa");
            assert_eq!(t.machine, machine);
            assert_eq!(t.cpu, None);
        }
    }

    #[test]
    fn arm_targets_still_resolve() {
        let t = qemu_for_target("thumbv7em-none-eabihf").unwrap();
        assert_eq!(t.system, "qemu-system-arm");
        assert_eq!(t.machine, "mps2-an386");

        // thumbv8m triples contain dots; both profiles share the an505/M33 board.
        for triple in ["thumbv8m.base-none-eabi", "thumbv8m.main-none-eabihf"] {
            let t = qemu_for_target(triple).unwrap();
            assert_eq!(t.system, "qemu-system-arm");
            assert_eq!(t.machine, "mps2-an505");
            assert_eq!(t.cpu, Some("cortex-m33"));
        }
    }

    #[test]
    fn unknown_target_returns_none() {
        assert!(qemu_for_target("bpf-unknown-none").is_none());
    }

    #[test]
    fn xtensa_needs_no_board_args() {
        assert!(default_board_args("xtensa-esp32-none-elf").is_empty());
        assert_eq!(
            default_board_args("riscv32imc-unknown-none-elf"),
            ["-bios", "none", "-m", "128M"]
        );
    }

    // ---- monitor socket path (gh-10) -------------------------------------

    #[test]
    fn socket_path_uses_readable_name_when_it_fits() {
        let dir = Path::new("/tmp");
        let p = socket_path_in(dir, 12345, 7).expect("fits in a shallow dir");
        assert_eq!(
            p.file_name().unwrap().to_string_lossy(),
            "cqtest-12345-7.sock"
        );
        assert!(path_bytes(&p) <= SUN_PATH_MAX);
    }

    #[test]
    fn socket_path_shortens_filename_in_deep_dir() {
        // Room for ~9 bytes: the readable name (19) does not fit, the
        // compact `cq<pid>-<seq>` (8) does — the filename shortens, the
        // directory stays the temp dir (gh-10).
        let dir_s = format!("/{}", "d".repeat(SUN_PATH_MAX - 11));
        let dir = Path::new(&dir_s);
        assert_eq!(dir_s.len(), SUN_PATH_MAX - 10);
        let p = socket_path_in(dir, 12345, 7).expect("compact name fits");
        assert!(path_bytes(&p) <= SUN_PATH_MAX, "{p:?}");
        assert!(p.starts_with(dir));
        assert_ne!(
            p.file_name().unwrap().to_string_lossy(),
            "cqtest-12345-7.sock"
        );

        // Tighter still (~7 bytes): only the hashed tail of the ladder fits.
        let tight_s = format!("/{}", "d".repeat(SUN_PATH_MAX - 9));
        let tight = Path::new(&tight_s);
        let p = socket_path_in(tight, 12345, 7).expect("hashed name fits");
        assert!(path_bytes(&p) <= SUN_PATH_MAX, "{p:?}");
        let name = p.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with('c') && name.len() <= 7, "{name}");
    }

    #[test]
    fn socket_paths_are_unique_and_deterministic() {
        let a = socket_path_in(Path::new("/tmp"), 1234, 0);
        let b = socket_path_in(Path::new("/tmp"), 1234, 1);
        assert_ne!(a, b, "different tests must not share a socket");
        assert_eq!(
            a,
            socket_path_in(Path::new("/tmp"), 1234, 0),
            "same inputs derive the same path"
        );
    }

    #[test]
    fn socket_path_falls_back_to_the_target_dir_when_tmpdir_is_full() {
        // A dir where even a one-byte name cannot fit: deeper than the cap.
        let too_deep = PathBuf::from(format!("/{}", "d".repeat(SUN_PATH_MAX)));
        assert!(socket_path_in(&too_deep, 1, 0).is_none());

        let target = PathBuf::from("/target");
        let p = socket_path_in_dirs(&[too_deep.clone(), target.clone()], 1, 0)
            .expect("target dir fits");
        assert!(p.starts_with(&target), "{p:?}");

        // Nothing fits → None, which `monitor_socket_path` turns into an
        // actionable error rather than a broken QEMU command line.
        assert!(socket_path_in_dirs(&[too_deep.clone(), too_deep], 1, 0).is_none());
    }

    #[test]
    fn monitor_socket_path_fits_this_machine() {
        let p = match monitor_socket_path() {
            Ok(p) => p,
            Err(_) => panic!("monitor_socket_path should fit in the temp or target dir"),
        };
        assert!(path_bytes(&p) <= SUN_PATH_MAX, "{p:?}");
        assert!(p.starts_with(std::env::temp_dir()), "{p:?}");
    }

    #[test]
    fn qmp_unix_arg_is_one_option() {
        assert_eq!(
            qmp_unix_arg(Path::new("/tmp/x.sock")),
            OsString::from("unix:/tmp/x.sock,server,nowait")
        );
    }

    // ---- --show-output (gh-18) ------------------------------------------

    #[test]
    fn show_output_renders_full_output_while_the_failure_tail_stays_capped() {
        let output: String = (0..50).map(|i| format!("line {i}\n")).collect();
        let block = render_show_output("tests::quiet", output.as_bytes(), None);
        assert!(
            block.starts_with("--- qemu output (tests::quiet) ---"),
            "{block}"
        );
        assert!(block.ends_with("--- end ---"), "{block}");
        assert!(block.contains("line 0"), "head must survive: {block}");
        assert!(block.contains("line 49"), "{block}");

        // The failure tail keeps its 20-line cap: default behavior unchanged.
        let tail = output_report(output.as_bytes(), None);
        assert!(!tail.contains("line 0"), "tail must stay capped: {tail}");
        assert!(tail.contains("line 49"), "{tail}");
    }

    #[test]
    fn show_output_decodes_defmt_for_passing_tests() {
        use crate::defmt::fixtures::{frame, synthetic_table};
        let info = synthetic_table();
        let mut bytes = frame(2, &[7]); // INFO  qtest canary 7
        bytes.extend_from_slice(b"plain semihosting line\n");
        let block = render_show_output("passing", &bytes, Some(&info));
        assert!(block.contains("qtest canary 7"), "{block}");
        assert!(block.contains("plain semihosting line"), "{block}");
        assert!(
            block.starts_with("--- qemu output (passing) ---"),
            "{block}"
        );
    }

    #[test]
    fn failure_output_is_never_shown_twice() {
        let failed: Result<(), Failed> = Err(Failed::from("boom".to_string()));
        let passed: Result<(), Failed> = Ok(());
        // A real failure's tail rides inside the error message: no block.
        assert!(!should_show_output(&failed, false));
        // A should_panic pass discards its Failed (tail included), so the
        // block is the only place its output appears.
        assert!(should_show_output(&failed, true));
        // Plain passes and a should_panic test that did not panic surface
        // their output nowhere else.
        assert!(should_show_output(&passed, false));
        assert!(should_show_output(&passed, true));
    }

    #[test]
    fn show_output_prints_nothing_when_the_guest_said_nothing() {
        let mut buf = Vec::new();
        write_show_output_block(&mut buf, "quiet", b"", None);
        assert!(buf.is_empty(), "{}", String::from_utf8_lossy(&buf));
    }

    /// A sink that accepts only part of each `write`, so `write_all` loops —
    /// the exact window in which unguarded concurrent blocks would tear.
    struct TearingSink(Arc<Mutex<Vec<u8>>>);

    impl Write for TearingSink {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let n = (buf.len() / 2).max(1).min(buf.len());
            self.0.lock().unwrap().extend_from_slice(&buf[..n]);
            Ok(n)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn parallel_show_output_blocks_stay_intact() {
        const THREADS: usize = 8;
        const EACH: usize = 40;
        let sink = Arc::new(Mutex::new(Vec::new()));
        let writers: Vec<_> = (0..THREADS)
            .map(|t| {
                let sink = Arc::clone(&sink);
                std::thread::spawn(move || {
                    let mut out = TearingSink(sink);
                    for _ in 0..EACH {
                        write_show_output_block(
                            &mut out,
                            &format!("test_{t}"),
                            format!("payload {t}\n").as_bytes(),
                            None,
                        );
                    }
                })
            })
            .collect();
        for writer in writers {
            writer.join().expect("writer thread");
        }
        let text = String::from_utf8(sink.lock().unwrap().clone()).expect("utf8");
        for t in 0..THREADS {
            let block = format!("--- qemu output (test_{t}) ---\npayload {t}\n--- end ---");
            assert_eq!(
                text.matches(&block).count(),
                EACH,
                "torn or missing blocks in:\n{text}"
            );
        }
    }

    // ---- QMP handshake against a scripted fake server (gh-10) ------------

    #[cfg(unix)]
    type TestListener = std::os::unix::net::UnixListener;
    #[cfg(windows)]
    type TestListener = uds_windows::UnixListener;

    const FAKE_GREETING: &str = r#"{"QMP":{"version":{"qemu":{"major":9,"minor":0,"micro":0},"package":"fake"},"capabilities":[]}}"#;
    const REPLY_OK: &str = r#"{"return":{}}"#;
    const REPLY_RUNNING: &str = r#"{"return":{"status":"running","running":true}}"#;
    const REPLY_PAUSED: &str = r#"{"return":{"status":"paused","running":false}}"#;
    const REPLY_ERROR: &str = r#"{"error":{"class":"GenericError","desc":"negotiation refused"}}"#;
    const REPLY_RESET_EVENT: &str =
        r#"{"event":"RESET","data":{},"timestamp":{"seconds":0,"nanoseconds":0}}"#;

    /// Spawn a scripted QMP server on `path`. `respond(connection_index, cmd)`
    /// returns the reply line to send (may contain embedded newlines, e.g. an
    /// event before the reply), or `None` to drop the connection without
    /// answering. Returns a stop flag and the handle yielding every command
    /// line received across all connections.
    fn spawn_fake_qmp(
        path: &Path,
        mut respond: impl FnMut(usize, &str) -> Option<String> + Send + 'static,
    ) -> (Arc<AtomicBool>, std::thread::JoinHandle<Vec<String>>) {
        let _ = std::fs::remove_file(path);
        let listener = TestListener::bind(path).expect("bind fake QMP socket");
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            let mut received = Vec::new();
            let mut conn_idx = 0usize;
            while !stop2.load(Ordering::SeqCst) {
                let (mut stream, _) = match listener.accept() {
                    Ok(x) => x,
                    Err(_) => break,
                };
                if stop2.load(Ordering::SeqCst) {
                    break;
                }
                let _ = stream.write_all(FAKE_GREETING.as_bytes());
                let _ = stream.write_all(b"\n");
                let mut buf: Vec<u8> = Vec::new();
                let mut chunk = [0u8; 512];
                'conn: loop {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break 'conn,
                        Ok(n) => {
                            buf.extend_from_slice(&chunk[..n]);
                            while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                                let line: Vec<u8> = buf.drain(..=pos).collect();
                                let cmd = String::from_utf8_lossy(&line[..pos]).trim().to_string();
                                received.push(cmd.clone());
                                match respond(conn_idx, &cmd) {
                                    Some(reply) => {
                                        if stream.write_all(reply.as_bytes()).is_err() {
                                            break 'conn;
                                        }
                                        let _ = stream.write_all(b"\n");
                                        let _ = stream.flush();
                                    }
                                    None => break 'conn,
                                }
                            }
                        }
                    }
                }
                conn_idx += 1;
            }
            received
        });
        (stop, handle)
    }

    /// Stop a fake server: set the flag, then dial once to wake a blocked
    /// `accept`, then collect every command it received.
    fn stop_fake_qmp(
        stop: &AtomicBool,
        path: &Path,
        handle: std::thread::JoinHandle<Vec<String>>,
    ) -> Vec<String> {
        stop.store(true, Ordering::SeqCst);
        let _ = MonitorStream::connect(path); // wake a blocked accept
        handle.join().expect("fake QMP thread")
    }

    #[test]
    fn handshake_confirms_running_and_resets_exactly_once() {
        let path = match monitor_socket_path() {
            Ok(p) => p,
            Err(_) => panic!("socket path"),
        };
        let running = Arc::new(AtomicBool::new(false));
        let conts = Arc::new(AtomicUsize::new(0));
        let (stop, handle) = spawn_fake_qmp(&path, {
            let running = Arc::clone(&running);
            let conts = Arc::clone(&conts);
            move |_idx, cmd| match cmd {
                QMP_CAPABILITIES => Some(REPLY_OK.to_string()),
                QMP_SYSTEM_RESET => Some(format!("{REPLY_RESET_EVENT}\n{REPLY_OK}")),
                QMP_QUERY_STATUS => Some(if running.load(Ordering::SeqCst) {
                    REPLY_RUNNING.to_string()
                } else {
                    REPLY_PAUSED.to_string()
                }),
                QMP_CONT => {
                    conts.fetch_add(1, Ordering::SeqCst);
                    running.store(true, Ordering::SeqCst);
                    Some(REPLY_OK.to_string())
                }
                _ => None,
            }
        });

        let out = qmp_handshake(&path, || None, Duration::from_secs(5), false);
        let received = stop_fake_qmp(&stop, &path, handle);
        let _ = std::fs::remove_file(&path);

        assert!(matches!(out, Handshake::Confirmed), "{out:?}");
        assert_eq!(
            received,
            vec![
                QMP_CAPABILITIES.to_string(),
                QMP_SYSTEM_RESET.to_string(),
                QMP_QUERY_STATUS.to_string(),
                QMP_CONT.to_string(),
                QMP_QUERY_STATUS.to_string(),
            ],
            "unexpected command sequence"
        );
        assert_eq!(conts.load(Ordering::SeqCst), 1);
    }

    /// The gh-10 regression: a retry after a dropped connection must never
    /// send `system_reset` again — only the first connection resets.
    #[test]
    fn handshake_never_resets_a_guest_after_a_dropped_connection() {
        let path = match monitor_socket_path() {
            Ok(p) => p,
            Err(_) => panic!("socket path"),
        };
        let resets = Arc::new(AtomicUsize::new(0));
        let (stop, handle) = spawn_fake_qmp(&path, {
            let resets = Arc::clone(&resets);
            move |idx, cmd| match cmd {
                QMP_CAPABILITIES => Some(REPLY_OK.to_string()),
                QMP_SYSTEM_RESET => {
                    resets.fetch_add(1, Ordering::SeqCst);
                    Some(REPLY_OK.to_string())
                }
                // First connection: drop it right after the reset, while the
                // client waits for the status reply.
                QMP_QUERY_STATUS if idx == 0 => None,
                // Second connection: the guest is already running — no cont
                // needed, and absolutely no second reset.
                QMP_QUERY_STATUS => Some(REPLY_RUNNING.to_string()),
                _ => Some(REPLY_OK.to_string()),
            }
        });

        let out = qmp_handshake(&path, || None, Duration::from_secs(5), false);
        let received = stop_fake_qmp(&stop, &path, handle);
        let _ = std::fs::remove_file(&path);

        assert!(matches!(out, Handshake::Confirmed), "{out:?}");
        assert_eq!(
            received,
            vec![
                QMP_CAPABILITIES.to_string(),
                QMP_SYSTEM_RESET.to_string(),
                QMP_QUERY_STATUS.to_string(),
                QMP_CAPABILITIES.to_string(),
                QMP_QUERY_STATUS.to_string(),
            ]
        );
        assert_eq!(
            resets.load(Ordering::SeqCst),
            1,
            "system_reset must be sent exactly once across reconnects"
        );
    }

    #[test]
    fn handshake_fails_loudly_when_the_monitor_never_appears() {
        let path = match monitor_socket_path() {
            Ok(p) => p,
            Err(_) => panic!("socket path"),
        };
        let _ = std::fs::remove_file(&path); // nobody ever binds it
        let out = qmp_handshake(&path, || None, Duration::from_millis(300), false);
        match out {
            Handshake::Failed(msg) => {
                assert!(msg.contains("connect"), "{msg}");
                assert!(msg.contains("0.3s"), "{msg}");
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn handshake_reports_qemu_exit_without_burning_the_budget() {
        let st = test_exit_status(3);
        let start = Instant::now();
        let out = qmp_handshake(
            Path::new("/nonexistent"),
            || Some(st.clone()),
            Duration::from_secs(30),
            false,
        );
        assert!(start.elapsed() < Duration::from_secs(5), "exited early");
        match out {
            Handshake::Exited(s) => assert_eq!(s.code(), Some(3)),
            other => panic!("expected Exited, got {other:?}"),
        }
    }

    #[test]
    fn handshake_surfaces_qmp_error_replies() {
        let path = match monitor_socket_path() {
            Ok(p) => p,
            Err(_) => panic!("socket path"),
        };
        let (stop, handle) = spawn_fake_qmp(&path, |_idx, cmd| match cmd {
            QMP_CAPABILITIES => Some(REPLY_ERROR.to_string()),
            _ => Some(REPLY_OK.to_string()),
        });
        let out = qmp_handshake(&path, || None, Duration::from_millis(400), false);
        let received = stop_fake_qmp(&stop, &path, handle);
        let _ = std::fs::remove_file(&path);

        assert!(!received.is_empty());
        assert!(received.iter().all(|c| c == QMP_CAPABILITIES));
        match out {
            Handshake::Failed(msg) => assert!(msg.contains("negotiation refused"), "{msg}"),
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    /// An `ExitStatus` with the given exit code, for the `qemu_exited` seam.
    #[cfg(unix)]
    fn test_exit_status(code: i32) -> ExitStatus {
        use std::os::unix::process::ExitStatusExt;
        ExitStatus::from_raw(code << 8)
    }
    #[cfg(windows)]
    fn test_exit_status(code: i32) -> ExitStatus {
        use std::os::windows::process::ExitStatusExt;
        ExitStatus::from_raw(code as u32)
    }

    // ---- end-to-end against the real QEMU --------------------------------

    /// Full handshake against a real `qemu-system-arm` + mps2-an505. Skipped
    /// gracefully where QEMU is absent or older than the mps2-tz floor (the
    /// host-tests CI matrix installs no QEMU).
    #[test]
    fn real_qemu_handshake_confirms_running() {
        let Some(target) = qemu_for_target("thumbv8m.main-none-eabihf") else {
            return;
        };
        let bin = Path::new(target.system);
        let Some((maj, min)) = qemu_version(bin) else {
            eprintln!(
                "skipping real-QEMU handshake: `{}` not on PATH",
                target.system
            );
            return;
        };
        if (maj, min) < MIN_MPS2TZ_QEMU {
            eprintln!(
                "skipping real-QEMU handshake: qemu {maj}.{min} < {}.{}",
                MIN_MPS2TZ_QEMU.0, MIN_MPS2TZ_QEMU.1
            );
            return;
        }

        let path = match monitor_socket_path() {
            Ok(p) => p,
            Err(_) => panic!("socket path"),
        };
        let _ = std::fs::remove_file(&path);

        let outcome = {
            let _guard = SocketFile(path.clone());
            let mut cmd = Command::new(bin);
            cmd.arg("-M").arg(target.machine);
            if let Some(cpu) = target.cpu {
                cmd.arg("-cpu").arg(cpu);
            }
            cmd.arg("-S")
                .arg("-nographic")
                .arg("-qmp")
                .arg(qmp_unix_arg(&path))
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let mut child = cmd.spawn().expect("spawn qemu-system-arm");
            let outcome = qmp_handshake(
                &path,
                || child.try_wait().ok().flatten(),
                Duration::from_secs(10),
                false,
            );
            let _ = child.kill();
            let _ = child.wait();
            outcome
        };
        // The SocketFile guard removed the socket file when it dropped.
        assert!(!path.exists(), "socket file left behind: {path:?}");
        assert!(matches!(outcome, Handshake::Confirmed), "{outcome:?}");
    }
}
