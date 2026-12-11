//! READ-AS-AGENT (contract 1.77.0): root never opens a path below an agent home in-process.
//! Each tail, find or ensure runs in a short-lived sandbox of that home only (recorded in
//! `attest.json`, no network, stdio only) as the agent (`setpriv`, no capabilities, empty
//! environment), opening its path with `O_NOFOLLOW`. The kernel decides access as the agent;
//! the parent bounds the bytes and the wall time.
use super::ConfinedHome;
use anyhow::{Context, Result, bail, ensure};
use std::{
    ffi::OsString,
    io::{Read as _, Write as _},
    os::fd::{AsRawFd, OwnedFd},
    path::{Component, Path},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

pub const DEFAULT_CAP: u64 = 1 << 20;
pub const TRANSCRIPT_CAP: u64 = 16 << 20;
pub const TIMEOUT: Duration = Duration::from_secs(5);
/// `setpriv` (`SESSIONSATION_AGENT_TOOLS` names a directory of stand-ins, for tests).
pub fn tool(name: &str) -> std::path::PathBuf {
    let dir = match name {
        "bwrap" => "/usr/local/bin",
        "setpriv" | "docker" | "git" | "curl" | "ssh" => "/usr/bin",
        "sysctl" => "/sbin",
        _ => "/usr/sbin",
    };
    let dir = std::env::var_os("SESSIONSATION_AGENT_TOOLS").unwrap_or_else(|| dir.into());
    Path::new(&dir).join(name)
}

/// This executable as the agent runs it (`SESSIONSATION_AGENT_EXE` names the CLI binary
/// when the caller is a test harness).
pub fn exe() -> Result<std::path::PathBuf> {
    match std::env::var_os("SESSIONSATION_AGENT_EXE") {
        Some(exe) => Ok(exe.into()),
        None => Ok(std::env::current_exe()?),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    /// The last `cap` bytes (transcript tails).
    Tail,
    /// Relative paths below a directory (depth ≤ 4, no symlink followed) whose name ends
    /// with the suffix given on stdin.
    Find,
    /// Create missing `dir/` entries and empty files (NUL-separated on stdin).
    Ensure,
}
const OPS: [(Op, &str); 3] = [
    (Op::Find, "find"),
    (Op::Tail, "tail"),
    (Op::Ensure, "ensure"),
];

/// The privilege drop every agent child gets (also used by the sandbox).
pub(crate) fn setpriv(uid: u32, gid: u32) -> Vec<OsString> {
    let (uid, gid) = (format!("--reuid={uid}"), format!("--regid={gid}"));
    let flags = [
        "--clear-groups",
        "--no-new-privs",
        "--inh-caps=-all",
        "--bounding-set=-all",
    ];
    let mut argv: Vec<OsString> = vec![tool("setpriv").into(), uid.into(), gid.into()];
    argv.extend(flags.iter().chain(&["--"]).map(OsString::from));
    argv
}
/// A relative path of normal components only.
pub(crate) fn plain(rel: &str) -> bool {
    Path::new(rel)
        .components()
        .all(|c| matches!(c, Component::Normal(_)))
}

/// Run `op` on `rel` below `home` as the agent, inside a sandbox that sees only that home
/// (and, for a session, its account allowlist), with no network and only its stdio; at most
/// `cap` bytes come back within [`TIMEOUT`].
pub(crate) fn call(
    home: &ConfinedHome,
    op: Op,
    rel: &str,
    cap: u64,
    input: Option<&[u8]>,
) -> Result<Vec<u8>> {
    ensure!(
        plain(rel),
        "AGENT_IO_FAILED: {rel:?} is not a plain relative path"
    );
    let path = home.base.fs().join(rel);
    let exe = exe()?;
    let mut plan = super::sandbox::Plan::new(
        &home.paths.root,
        "agent_io",
        home.session.as_deref(),
        &home.user,
    );
    plan.ro
        .push((exe.clone(), exe.clone(), super::sandbox::Kind::File));
    plan.home(home);
    let name = OPS
        .iter()
        .find(|(o, _)| *o == op)
        .map_or("tail", |(_, n)| n);
    plan.argv = vec![
        exe,
        "agent-io".into(),
        name.into(),
        path,
        cap.to_string().into(),
    ];
    let mut command = plan.command()?;
    command
        .current_dir("/")
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::background::no_inherited_fds(&mut command);
    let mut child = command.spawn().context("AGENT_IO_FAILED: spawn")?;
    drop(command);
    // One deadline covers the input, the output, the error text and the exit; past it the
    // child is killed through its pidfd (never a reused pid) and the call fails.
    let pidfd = match crate::proc::identity::Pidfd::open(child.id()) {
        Ok(fd) => fd,
        Err(e) => {
            // Still our unreaped child, so its pid cannot have been reused.
            let _ = child.kill();
            let _ = child.wait();
            bail!("AGENT_IO_FAILED: pidfd: {e}");
        }
    };
    let deadline = Instant::now() + crate::timing::budget(TIMEOUT);
    let done = (|| -> Result<Vec<u8>> {
        if let (Some(bytes), Some(stdin)) = (input, child.stdin.take()) {
            write_bounded(OwnedFd::from(stdin), bytes, deadline)?;
        }
        let out = child.stdout.take().context("AGENT_IO_FAILED: no output")?;
        let bytes = read_bounded(OwnedFd::from(out), cap, deadline)?;
        let err = child
            .stderr
            .take()
            .context("AGENT_IO_FAILED: no error output")?;
        let error = String::from_utf8_lossy(&read_bounded(OwnedFd::from(err), 64 << 10, deadline)?)
            .into_owned();
        wait_ready(pidfd.as_raw_fd(), libc::POLLIN, deadline)?;
        let status = child.wait()?;
        ensure!(
            status.success(),
            "{}",
            // A failed sandbox start shows its first `SANDBOX_FAILED` line, others their last.
            error
                .lines()
                .find(|l| l.starts_with("SANDBOX_FAILED"))
                .or_else(|| error.lines().last())
                .unwrap_or("AGENT_IO_FAILED: agent child failed")
        );
        Ok(bytes)
    })();
    if done.is_err() {
        // The launcher became the bwrap monitor; the agent dies with it.
        let _ = pidfd.signal(libc::SIGKILL);
        let _ = child.wait();
    }
    done
}
/// Stand-in tools and binary of a test harness reach the launcher; nothing else does.
pub(crate) fn pass_test_env(command: &mut Command) {
    for k in ["SESSIONSATION_AGENT_TOOLS", "SESSIONSATION_AGENT_EXE"] {
        if let Some(v) = std::env::var_os(k) {
            command.env(k, v);
        }
    }
}
pub(crate) fn wait_ready(fd: i32, events: libc::c_short, deadline: Instant) -> Result<()> {
    let left = deadline.saturating_duration_since(Instant::now());
    ensure!(
        !left.is_zero(),
        "AGENT_IO_TIMEOUT: the agent read did not finish in time"
    );
    let mut poll = libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    // SAFETY: poll on one valid descriptor.
    let n = unsafe { libc::poll(&mut poll, 1, left.as_millis().min(i32::MAX as u128) as i32) };
    ensure!(
        n > 0,
        "AGENT_IO_TIMEOUT: the agent read did not finish in time"
    );
    Ok(())
}
/// Write all of `bytes` without blocking past the deadline.
fn write_bounded(fd: OwnedFd, mut bytes: &[u8], deadline: Instant) -> Result<()> {
    // SAFETY: fcntl on an owned descriptor.
    let set = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) };
    ensure!(set == 0, "AGENT_IO_FAILED: descriptor setup");
    let mut file = std::fs::File::from(fd);
    while !bytes.is_empty() {
        wait_ready(file.as_raw_fd(), libc::POLLOUT, deadline)?;
        match file.write(bytes) {
            Ok(n) => bytes = &bytes[n..],
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}
/// Read until EOF, failing past `cap` bytes or the deadline.
fn read_bounded(fd: OwnedFd, cap: u64, deadline: Instant) -> Result<Vec<u8>> {
    let mut file = std::fs::File::from(fd);
    let mut bytes = vec![];
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        wait_ready(file.as_raw_fd(), libc::POLLIN, deadline)?;
        let n = file.read(&mut buf)?;
        if n == 0 {
            return Ok(bytes);
        }
        bytes.extend_from_slice(&buf[..n]);
        ensure!(
            bytes.len() as u64 <= cap,
            "AGENT_IO_CAP: more than {cap} bytes"
        );
    }
}

/// The `agent-io OP PATH CAP` child, already the agent: one operation, output on stdout.
pub fn child(op: &str, path: &Path, cap: u64) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let op = OPS
        .iter()
        .find(|(_, n)| *n == op)
        .map(|(o, _)| *o)
        .context("AGENT_IO_FAILED: unknown op")?;
    let mut out = std::io::stdout().lock();
    let mut input = String::new();
    match op {
        Op::Tail => {
            let mut file = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path)?;
            let len = file.metadata()?.len();
            std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(len.saturating_sub(cap)))?;
            // Opened without blocking (a FIFO); reads block again, bounded by the parent.
            // SAFETY: fcntl on an owned descriptor.
            let set = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, 0) };
            ensure!(set == 0, "AGENT_IO_FAILED: descriptor setup");
            std::io::copy(&mut file.take(cap + 1), &mut out)?;
        }
        Op::Find => {
            std::io::stdin().take(256).read_to_string(&mut input)?;
            // A leading `?`: the caller opted in to a missing top-level directory being no match.
            let opted = input.strip_prefix('?');
            if opted.is_some() && !path.exists() {
                return Ok(());
            }
            let suffix = opted.unwrap_or(&input);
            let mut stack = vec![(path.to_path_buf(), 0)];
            while let Some((dir, depth)) = stack.pop() {
                for entry in std::fs::read_dir(&dir)?.flatten() {
                    let (p, t) = (entry.path(), entry.file_type()?);
                    if t.is_dir() && depth < 4 {
                        stack.push((p, depth + 1));
                    } else if t.is_file() && entry.file_name().to_string_lossy().ends_with(suffix) {
                        // raw-path: `p` was built by joining entries onto `path` (one spelling)
                        out.write_all(p.strip_prefix(path)?.as_os_str().as_encoded_bytes())?;
                        out.write_all(b"\0")?;
                    }
                }
            }
        }
        Op::Ensure => {
            std::io::stdin()
                .take(DEFAULT_CAP)
                .read_to_string(&mut input)?;
            for entry in input.split('\0').filter(|e| !e.is_empty()) {
                ensure!(plain(entry), "AGENT_IO_FAILED: bad entry");
                let target = path.join(entry.trim_end_matches('/'));
                let made = if entry.ends_with('/') {
                    std::fs::DirBuilder::new().mode(0o700).create(&target)
                } else {
                    crate::layout::create_private(&target).map(drop)
                };
                match made {
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        let m = std::fs::symlink_metadata(&target)?;
                        ensure!(
                            !m.file_type().is_symlink() && m.is_dir() == entry.ends_with('/'),
                            "AGENT_IO_FAILED: {entry} has the wrong type"
                        );
                    }
                    other => other?,
                }
            }
        }
    }
    Ok(())
}
