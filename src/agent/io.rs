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
    /// Contract 1.81.12: entries (files and directories) at most N levels below the path whose
    /// name starts with one of the needles (stdin: the digit N, then NUL-separated needles; none:
    /// every name, 1.81.15); a match is not entered, a missing path is no match.
    List,
    /// The pack stream ([`records`]) of the entries named on stdin (NUL-separated).
    Pack,
    /// Remove the entries named on stdin (NUL-separated); a missing one is fine (a retry).
    Remove,
    /// Create the records of a pack stream on stdin below the path, never over anything.
    Unpack,
}
const OPS: [(Op, &str); 7] = [
    (Op::Find, "find"),
    (Op::Tail, "tail"),
    (Op::Ensure, "ensure"),
    (Op::List, "list"),
    (Op::Pack, "pack"),
    (Op::Remove, "remove"),
    (Op::Unpack, "unpack"),
];
/// Contract 1.81.12: bulk ops (`pack`, `remove`, `unpack`) move up to this many bytes within
/// [`BULK_TIME`] (sandboxed transcripts are about 10 MB).
pub const BULK_CAP: u64 = 256 << 20;
pub const BULK_TIME: Duration = TIMEOUT.saturating_mul(24);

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
    call_within(home, op, rel, cap, input, TIMEOUT)
}
/// [`call`] with its own wall-time bound (the bulk ops).
fn call_within(
    home: &ConfinedHome,
    op: Op,
    rel: &str,
    cap: u64,
    input: Option<&[u8]>,
    timeout: Duration,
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
    let deadline = Instant::now() + timeout;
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

impl ConfinedHome {
    /// Contract 1.81.12: `dir/<rel>` of every entry up to `depth` levels below `dir` whose name
    /// starts with a needle (every entry without needles; a missing `dir` has none).
    pub(crate) fn list(&self, dir: &str, depth: u8, needles: &[&str]) -> Result<Vec<String>> {
        let input = format!("{depth}{}", needles.join("\0"));
        let found = call(self, Op::List, dir, DEFAULT_CAP, Some(input.as_bytes()))?;
        let found = String::from_utf8_lossy(&found);
        let names = found.split('\0').filter(|n| !n.is_empty());
        let slash = if dir.is_empty() { "" } else { "/" };
        Ok(names.map(|n| format!("{dir}{slash}{n}")).collect())
    }
    /// A bulk op on the home itself: `input` in, at most [`BULK_CAP`] bytes out.
    fn bulk(&self, op: Op, input: &[u8]) -> Result<Vec<u8>> {
        ensure!(
            input.len() as u64 <= BULK_CAP,
            "AGENT_IO_CAP: input too large"
        );
        call_within(self, op, "", BULK_CAP, Some(input), BULK_TIME)
    }
    /// The pack stream of these entries (files, or directories with everything below them).
    pub(crate) fn pack(&self, entries: &[String]) -> Result<Vec<u8>> {
        self.bulk(Op::Pack, entries.join("\0").as_bytes())
    }
    /// Remove these entries as the agent (idempotent).
    pub(crate) fn remove(&self, entries: &[String]) -> Result<()> {
        self.bulk(Op::Remove, entries.join("\0").as_bytes())
            .map(drop)
    }
    /// Create a pack stream's records below the home; an existing target is `RESTORE_CONFLICT`.
    pub(crate) fn unpack(&self, stream: &[u8]) -> Result<()> {
        self.bulk(Op::Unpack, stream).map(drop)
    }
}

/// The pack stream: records back to back to EOF, each `b'f'|b'd'`, u32 LE path length, the plain
/// relative path, u32 LE mode (0700 or 0600), u64 LE length (0 for a directory) and that many content bytes.
/// An entry is walked depth first, children by name; a symlink or special file is an error.
pub(crate) struct Rec {
    pub dir: bool,
    pub rel: String,
    pub mode: u32,
    pub len: u64,
}
impl Rec {
    pub(crate) fn head(&self) -> Vec<u8> {
        let mut h = vec![[b'f', b'd'][usize::from(self.dir)]];
        h.extend((self.rel.len() as u32).to_le_bytes());
        h.extend(self.rel.as_bytes());
        h.extend(self.mode.to_le_bytes());
        h.extend(self.len.to_le_bytes());
        h
    }
}
/// Each record of a stream with its content reader (what `each` leaves unread is skipped).
pub(crate) fn records(
    mut r: impl std::io::Read,
    mut each: impl FnMut(Rec, &mut dyn std::io::Read) -> Result<()>,
) -> Result<()> {
    loop {
        let mut kind = [0u8; 1];
        if r.read(&mut kind)? == 0 {
            return Ok(());
        }
        let mut n = [0u8; 4];
        r.read_exact(&mut n)?;
        let mut rel = vec![0u8; u32::from_le_bytes(n) as usize];
        ensure!(
            rel.len() <= 4096 && matches!(kind[0], b'f' | b'd'),
            "AGENT_IO_FAILED: pack stream is malformed"
        );
        r.read_exact(&mut rel)?;
        let (mut mode, mut len) = ([0u8; 4], [0u8; 8]);
        r.read_exact(&mut mode)?;
        r.read_exact(&mut len)?;
        let rec = Rec {
            dir: kind[0] == b'd',
            rel: String::from_utf8(rel).context("AGENT_IO_FAILED: pack path is not UTF-8")?,
            mode: u32::from_le_bytes(mode),
            len: u64::from_le_bytes(len),
        };
        ensure!(
            !rec.rel.is_empty() && plain(&rec.rel),
            "AGENT_IO_FAILED: pack stream has a bad path"
        );
        let mut body = (&mut r).take(rec.len);
        each(rec, &mut body)?;
        std::io::copy(&mut body, &mut std::io::sink())?;
        ensure!(
            body.limit() == 0,
            "AGENT_IO_FAILED: pack stream is truncated"
        );
    }
}
/// `stream` with each record path replaced by `map(path)` (a re-keyed restore).
pub(crate) fn rewrite(stream: &[u8], map: impl Fn(&str) -> Result<String>) -> Result<Vec<u8>> {
    let mut out = vec![];
    records(stream, |mut rec, body| {
        rec.rel = map(&rec.rel)?;
        out.extend(rec.head());
        std::io::copy(body, &mut out)?;
        Ok(())
    })?;
    Ok(out)
}
/// The pack records of `rel` below `root`, opened with `O_NOFOLLOW`, links refused.
fn pack_into(root: &Path, rel: &str, out: &mut impl std::io::Write) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let path = root.join(rel);
    let m = std::fs::symlink_metadata(&path)?;
    ensure!(
        !m.file_type().is_symlink(),
        "HISTORY_SYMLINK: {rel} is a symlink; nothing was moved"
    );
    let mut rec = Rec {
        dir: m.is_dir(),
        rel: rel.into(),
        // Only what unpack creates: 0700 for a directory or an executable, else 0600.
        mode: if m.is_dir() || m.mode() & 0o100 != 0 {
            0o700
        } else {
            0o600
        },
        len: 0,
    };
    if rec.dir {
        out.write_all(&rec.head())?;
        let mut names = std::fs::read_dir(&path)?
            .map(|e| e.map(|e| e.file_name()))
            .collect::<std::io::Result<Vec<_>>>()?;
        names.sort();
        for n in names {
            let n = n.to_str().context("AGENT_IO_FAILED: name is not UTF-8")?;
            pack_into(root, &format!("{rel}/{n}"), out)?;
        }
        return Ok(());
    }
    // Opened without blocking so a FIFO fails the type check instead of hanging.
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)?;
    let meta = file.metadata()?;
    ensure!(meta.is_file(), "HISTORY_NOT_REGULAR: {rel}");
    rec.len = meta.len();
    out.write_all(&rec.head())?;
    let copied = std::io::copy(&mut file.take(rec.len), out)?;
    ensure!(
        copied == rec.len,
        "HISTORY_CHANGED: {rel} shrank while packed"
    );
    Ok(())
}
/// Create each record below `root` (missing parents and dirs 0700, files 0600 or 0700), never over
/// an existing path and never through a link.
fn unpack_into(root: &Path, input: impl std::io::Read) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let conflict = |e: std::io::Error, rel: &str| match e.kind() {
        std::io::ErrorKind::AlreadyExists => {
            anyhow::anyhow!("RESTORE_CONFLICT: {rel} already exists")
        }
        _ => e.into(),
    };
    records(input, |rec, body| {
        let mut at = root.to_path_buf();
        let parents = Path::new(&rec.rel).parent().into_iter();
        for part in parents.flat_map(Path::components) {
            at.push(part);
            match std::fs::DirBuilder::new().mode(0o700).create(&at) {
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => ensure!(
                    std::fs::symlink_metadata(&at)?.is_dir(),
                    "AGENT_IO_FAILED: {} is not a directory",
                    at.display()
                ),
                made => made?,
            }
        }
        let target = root.join(&rec.rel);
        if rec.dir {
            let made = std::fs::DirBuilder::new().mode(0o700).create(&target);
            return made.map_err(|e| conflict(e, &rec.rel));
        }
        let mode = if rec.mode & 0o100 != 0 { 0o700 } else { 0o600 };
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&target)
            .map_err(|e| conflict(e, &rec.rel))?;
        std::io::copy(body, &mut file)?;
        Ok(())
    })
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
        Op::List => {
            std::io::stdin()
                .take(DEFAULT_CAP)
                .read_to_string(&mut input)?;
            let (depth, needles) = input.split_at(1.min(input.len()));
            let depth: u8 = depth.parse().context("AGENT_IO_FAILED: bad depth")?;
            let needles: Vec<&str> = needles.split('\0').filter(|n| !n.is_empty()).collect();
            let mut stack = vec![(path.to_path_buf(), 1)];
            while let Some((dir, level)) = stack.pop() {
                let entries = match std::fs::read_dir(&dir) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    other => other?,
                };
                for entry in entries.flatten() {
                    let (p, name) = (entry.path(), entry.file_name());
                    if needles.is_empty()
                        || needles
                            .iter()
                            .any(|n| name.to_string_lossy().starts_with(n))
                    {
                        // raw-path: `p` was built by joining entries onto `path` (one spelling)
                        out.write_all(p.strip_prefix(path)?.as_os_str().as_encoded_bytes())?;
                        out.write_all(b"\0")?;
                    } else if entry.file_type()?.is_dir() && level < depth {
                        stack.push((p, level + 1));
                    }
                }
            }
        }
        Op::Unpack => unpack_into(path, std::io::stdin().take(cap))?,
        Op::Ensure | Op::Pack | Op::Remove => {
            std::io::stdin()
                .take(DEFAULT_CAP)
                .read_to_string(&mut input)?;
            for entry in input.split('\0').filter(|e| !e.is_empty()) {
                ensure!(plain(entry), "AGENT_IO_FAILED: bad entry");
                let target = path.join(entry.trim_end_matches('/'));
                let made = match op {
                    Op::Pack => {
                        pack_into(path, entry, &mut out)?;
                        continue;
                    }
                    // Never follows a link: a symlink entry is unlinked, a tree removed below it.
                    Op::Remove => match std::fs::symlink_metadata(&target) {
                        Ok(m) if m.is_dir() => std::fs::remove_dir_all(&target),
                        Ok(_) => std::fs::remove_file(&target),
                        Err(e) => Err(e),
                    },
                    _ if entry.ends_with('/') => {
                        std::fs::DirBuilder::new().mode(0o700).create(&target)
                    }
                    _ => crate::layout::create_private(&target).map(drop),
                };
                match made {
                    Err(e) if op == Op::Remove && e.kind() == std::io::ErrorKind::NotFound => {}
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

#[cfg(test)]
mod tests;
