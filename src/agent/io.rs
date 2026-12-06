//! READ-AS-AGENT (contract 1.77.0): root never opens a path below an agent home in-process.
//! Each read, list, stat, write, unlink, truncate or connect runs in a short-lived child that
//! is recorded in `attest.json`, then becomes the agent (`setpriv`, no capabilities, cwd `/`,
//! empty environment) and opens the one absolute path with `O_NOFOLLOW|O_NONBLOCK`. The
//! kernel decides access as the agent; the parent bounds the bytes and the wall time.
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
        "setpriv" | "docker" => "/usr/bin",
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
    Read,
    /// The last `cap` bytes (transcript tails).
    Tail,
    List,
    Stat,
    Write,
    Unlink,
    Truncate,
    Connect,
    /// Relative paths below a directory (depth ≤ 4, no symlink followed) whose name ends
    /// with the suffix given on stdin.
    Find,
    /// Create missing `dir/` entries and empty files (NUL-separated on stdin).
    Ensure,
}
const OPS: [(Op, &str); 10] = [
    (Op::Find, "find"),
    (Op::Read, "read"),
    (Op::Tail, "tail"),
    (Op::List, "list"),
    (Op::Stat, "stat"),
    (Op::Write, "write"),
    (Op::Unlink, "unlink"),
    (Op::Truncate, "truncate"),
    (Op::Connect, "connect"),
    (Op::Ensure, "ensure"),
];
fn name(op: Op) -> &'static str {
    OPS.iter()
        .find(|(o, _)| *o == op)
        .map_or("read", |(_, n)| n)
}

pub struct Output {
    pub bytes: Vec<u8>,
    pub fd: Option<OwnedFd>,
}

/// The privilege drop every agent child gets (also used by the sandbox).
pub(crate) fn setpriv(user: &super::User) -> Vec<OsString> {
    let mut argv: Vec<OsString> = vec![tool("setpriv").into()];
    for a in [
        format!("--reuid={}", user.uid),
        format!("--regid={}", user.gid),
        "--clear-groups".into(),
        "--no-new-privs".into(),
        "--inh-caps=-all".into(),
        "--bounding-set=-all".into(),
        "--".into(),
    ] {
        argv.push(a.into());
    }
    argv
}

/// Run `op` on `rel` below `home` as the agent, inside a sandbox that sees only that home
/// (and, for a session, its account allowlist), with no network and only its stdio; at most
/// `cap` bytes come back within [`TIMEOUT`]. A passed socket's peer must be the agent
/// inside the session's attested sandbox.
pub(crate) fn call(
    home: &ConfinedHome,
    op: Op,
    rel: &str,
    cap: u64,
    input: Option<&[u8]>,
) -> Result<Output> {
    ensure!(
        Path::new(rel)
            .components()
            .all(|c| matches!(c, Component::Normal(_))),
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
    plan.ro.push((exe.clone(), exe.clone()));
    plan.bind(home.base.fs());
    plan.rw.extend(home.extra.iter().cloned());
    plan.argv = vec![
        exe.clone(),
        "agent-io".into(),
        name(op).into(),
        path,
        cap.to_string().into(),
    ];
    let (stdout, ours) = if op == Op::Connect {
        let (a, b) = std::os::unix::net::UnixStream::pair()?;
        (Stdio::from(OwnedFd::from(a)), Some(b))
    } else {
        (Stdio::piped(), None)
    };
    let mut command = Command::new(&exe);
    command
        .arg("sandbox-enter")
        .env_clear()
        .env("SESSIONSATION_SANDBOX_PLAN", serde_json::to_string(&plan)?)
        .current_dir("/")
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(stdout)
        .stderr(Stdio::piped());
    pass_test_env(&mut command);
    crate::background::no_inherited_fds(&mut command);
    let mut child = command.spawn().context("AGENT_IO_FAILED: spawn")?;
    drop(command);
    let start = crate::proc::identity::start_time(child.id())?;
    let done = (|| -> Result<Output> {
        if let (Some(bytes), Some(mut stdin)) = (input, child.stdin.take()) {
            stdin.write_all(bytes)?;
        }
        let deadline = Instant::now() + crate::timing::scaled(TIMEOUT);
        let (bytes, fd) = match (ours, child.stdout.take()) {
            (Some(sock), _) => {
                wait_readable(sock.as_raw_fd(), deadline)?;
                let mut buf = [0u8; 1];
                let (_, mut fds) = super::recv_fds(sock.as_raw_fd(), &mut buf, 1)?;
                let fd = fds.pop().context("AGENT_IO_FAILED: no socket passed")?;
                verify_peer(home, &fd)?;
                (vec![], Some(fd))
            }
            (None, Some(out)) => (read_bounded(OwnedFd::from(out), cap, deadline)?, None),
            _ => bail!("AGENT_IO_FAILED: no output"),
        };
        let status = child.wait()?;
        let mut error = String::new();
        if let Some(mut e) = child.stderr.take() {
            let _ = e.by_ref().take(4096).read_to_string(&mut error);
        }
        ensure!(
            status.success(),
            "{}",
            error
                .lines()
                .last()
                .unwrap_or("AGENT_IO_FAILED: agent child failed")
        );
        Ok(Output { bytes, fd })
    })();
    if done.is_err() {
        // The launcher became the bwrap monitor; the agent dies with it.
        let _ = crate::proc::identity::signal_exact(child.id(), start, libc::SIGKILL);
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
/// The socket an agent passed back must be served by the agent uid from inside the
/// session's recorded sandbox (pid namespace), never by any other process.
fn verify_peer(home: &ConfinedHome, fd: &OwnedFd) -> Result<()> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: getsockopt into a correctly sized ucred.
    let got = unsafe {
        libc::getsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &mut len,
        )
    };
    ensure!(got == 0, "AGENT_IO_PEER: no peer credentials");
    let session = home
        .session
        .as_deref()
        .context("AGENT_IO_PEER: no session")?;
    ensure!(
        cred.uid == home.user.uid
            && super::attested(&home.paths).iter().any(|a| {
                a.kind == "sandbox"
                    && a.session.as_deref() == Some(session)
                    && a.pid_ns
                        .is_some_and(|ns| super::ns_within(cred.pid as u32, ns))
            }),
        "AGENT_IO_PEER: the socket is not served from session {session}'s sandbox"
    );
    Ok(())
}
fn wait_readable(fd: i32, deadline: Instant) -> Result<()> {
    let left = deadline.saturating_duration_since(Instant::now());
    let mut poll = libc::pollfd {
        fd,
        events: libc::POLLIN,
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
/// Read until EOF, failing past `cap` bytes or the deadline.
fn read_bounded(fd: OwnedFd, cap: u64, deadline: Instant) -> Result<Vec<u8>> {
    let mut file = std::fs::File::from(fd);
    let mut bytes = vec![];
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        wait_readable(file.as_raw_fd(), deadline)?;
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
    use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt};
    let op = OPS
        .iter()
        .find(|(_, n)| *n == op)
        .map(|(o, _)| *o)
        .context("AGENT_IO_FAILED: unknown op")?;
    let open = |write: bool, extra: i32| {
        std::fs::OpenOptions::new()
            .read(!write)
            .write(write)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | extra)
            .open(path)
    };
    let mut out = std::io::stdout().lock();
    match op {
        Op::Read | Op::Tail => {
            let mut file = open(false, 0)?;
            if op == Op::Tail {
                let len = file.metadata()?.len();
                std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(len.saturating_sub(cap)))?;
            }
            // Opened without blocking (a FIFO); reads block again, bounded by the parent.
            // SAFETY: fcntl on an owned descriptor.
            unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, 0) };
            std::io::copy(&mut file.take(cap + 1), &mut out)?;
        }
        Op::List => {
            let dir = open(false, libc::O_DIRECTORY)?;
            for entry in std::fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd()))? {
                out.write_all(entry?.file_name().as_encoded_bytes())?;
                out.write_all(b"\0")?;
            }
        }
        Op::Stat => {
            let m = std::fs::symlink_metadata(path)?;
            let t = m.file_type();
            let kind = if t.is_symlink() {
                "symlink"
            } else if t.is_dir() {
                "dir"
            } else if t.is_file() {
                "file"
            } else if t.is_fifo() {
                "fifo"
            } else {
                "other"
            };
            let stat =
                serde_json::json!({"type":kind,"size":m.len(),"mtime":m.mtime(),"uid":m.uid()});
            out.write_all(stat.to_string().as_bytes())?;
        }
        Op::Write => {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path)?;
            std::io::copy(&mut std::io::stdin().take(cap), &mut file)?;
        }
        Op::Unlink => std::fs::remove_file(path)?,
        Op::Truncate => open(true, 0)?.set_len(0)?,
        Op::Connect => {
            let sock = std::os::unix::net::UnixStream::connect(path)?;
            super::send_fds(1, b"s", &[sock.as_raw_fd()])?;
        }
        Op::Find => {
            let mut suffix = String::new();
            std::io::stdin().take(256).read_to_string(&mut suffix)?;
            let mut stack = vec![(path.to_path_buf(), 0)];
            while let Some((dir, depth)) = stack.pop() {
                for entry in std::fs::read_dir(&dir)?.flatten() {
                    let (p, t) = (entry.path(), entry.file_type()?);
                    if t.is_dir() && depth < 4 {
                        stack.push((p, depth + 1));
                    } else if t.is_file() && entry.file_name().to_string_lossy().ends_with(&suffix)
                    {
                        // raw-path: `p` was built by joining entries onto `path` (one spelling)
                        out.write_all(p.strip_prefix(path)?.as_os_str().as_encoded_bytes())?;
                        out.write_all(b"\0")?;
                    }
                }
            }
        }
        Op::Ensure => {
            let mut list = String::new();
            std::io::stdin()
                .take(DEFAULT_CAP)
                .read_to_string(&mut list)?;
            for entry in list.split('\0').filter(|e| !e.is_empty()) {
                ensure!(
                    Path::new(entry)
                        .components()
                        .all(|c| matches!(c, Component::Normal(_))),
                    "AGENT_IO_FAILED: bad entry"
                );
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
