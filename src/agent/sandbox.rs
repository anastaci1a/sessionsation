//! The one agent launcher (contract 1.77.0). Root builds the whole mount set, then the
//! agent runs `setpriv` last: sessions, `agent_io` helpers and logins all enter here.
//! Entry: join the network namespace (or none), pivot `/` (bwrap's own `pivot_root` fails on
//! the initramfs root), then exec bwrap on an empty root with only the listed binds, a
//! seccomp filter from [`SECCOMP`] and `--info-fd`/`--block-fd`: a root helper records the
//! sandbox child's pid namespace in `attest.json` (refusing the host's) before the child
//! may run.
use super::{Attest, User, io::tool};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    ffi::{CString, OsString},
    io::{Read as _, Write as _},
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    path::{Path, PathBuf},
};

/// Read-only system trees every sandbox gets.
const SYSTEM: [&str; 7] = ["/usr", "/bin", "/sbin", "/lib", "/lib64", "/etc", "/opt"];
/// Bound from the account home into a session home; everything else is per session.
pub const CLAUDE_ALLOWLIST: [&str; 7] = [
    ".credentials.json", // guard-allow(oauth): the name of the file bound, never read
    "settings.json",
    "statsig/",
    "commands/",
    "agents/",
    "plugins/",
    "skills/",
];
pub const CODEX_ALLOWLIST: [&str; 2] = ["auth.json", "config.toml"];
/// Where a session's hook pipe appears inside its sandbox.
pub const HOOK_PIPE: &str = "/run/sessionsation/hooks";
const ENV_ALLOW: [&str; 6] = ["TERM", "COLORTERM", "LANG", "LC_ALL", "LC_CTYPE", "COLUMNS"];

/// Everything a sandbox is: built by root, carried to `sandbox-enter` as JSON.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    pub root: PathBuf,
    /// `sandbox` (a session), `agent_io` or `login`: the attest kind.
    pub kind: String,
    pub session: Option<String>,
    pub uid: u32,
    pub gid: u32,
    /// `(source, destination)` read-write and read-only binds, in order.
    pub rw: Vec<(PathBuf, PathBuf)>,
    pub ro: Vec<(PathBuf, PathBuf)>,
    /// Hidden inside a bound input (a directory gets a tmpfs, a file `/dev/null`).
    pub masks: Vec<PathBuf>,
    /// `/run/netns/<name>` to join; None: no network at all (`--unshare-net`).
    pub netns: Option<String>,
    /// Pinned provider files: `(path, sha256)`, bound by the verified descriptor.
    pub pinned: Vec<(PathBuf, String)>,
    pub env: Vec<(String, String)>,
    pub cwd: PathBuf,
    pub argv: Vec<PathBuf>,
}
impl Plan {
    /// A plan for `user` with the system trees; the caller adds binds and the command.
    pub fn new(root: &Path, kind: &str, session: Option<&str>, user: &User) -> Self {
        let mut env: Vec<(String, String)> = ENV_ALLOW
            .iter()
            .filter_map(|k| Some((k.to_string(), std::env::var(k).ok()?)))
            .collect();
        env.push(("PATH".into(), "/usr/local/bin:/usr/bin:/bin".into()));
        env.push(("HOME".into(), user.home.display().to_string()));
        Self {
            root: root.to_path_buf(),
            kind: kind.into(),
            session: session.map(str::to_owned),
            uid: user.uid,
            gid: user.gid,
            env,
            cwd: "/".into(),
            ..Self::default()
        }
    }
    pub fn bind(&mut self, path: &Path) {
        self.rw.push((path.to_path_buf(), path.to_path_buf()));
    }
    /// The bwrap argv (after the program name); `fds` are (seccomp, info, block).
    pub fn bwrap_args(
        &self,
        fds: (RawFd, RawFd, RawFd),
        pinned: &[(RawFd, PathBuf)],
    ) -> Vec<OsString> {
        let mut a: Vec<OsString> = vec![];
        let mut push = |items: &[&dyn AsRef<std::ffi::OsStr>]| {
            a.extend(items.iter().map(|i| i.as_ref().to_os_string()))
        };
        push(&[
            &"--unshare-pid",
            &"--unshare-ipc",
            &"--unshare-uts",
            &"--die-with-parent",
        ]);
        if self.netns.is_none() {
            push(&[&"--unshare-net"]);
        }
        for dir in SYSTEM {
            push(&[&"--ro-bind-try", &dir, &dir]);
        }
        push(&[
            &"--tmpfs",
            &"/etc/libvirt",
            &"--proc",
            &"/proc",
            &"--dev",
            &"/dev",
        ]);
        push(&[&"--tmpfs", &"/tmp", &"--tmpfs", &"/run"]);
        let mut made: BTreeSet<PathBuf> = SYSTEM.iter().map(PathBuf::from).collect();
        made.extend(["/tmp", "/run", "/proc", "/dev"].map(PathBuf::from));
        let mut parents = |dest: &Path, a: &mut Vec<OsString>| {
            for anc in dest
                .ancestors()
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .skip(1)
            {
                if anc != dest && made.insert(anc.to_path_buf()) {
                    a.extend(["--perms", "0755", "--dir"].map(OsString::from));
                    a.push(anc.into());
                }
            }
        };
        for (fd, dest) in pinned {
            parents(dest, &mut a);
            a.extend(["--ro-bind-fd".into(), fd.to_string().into(), dest.into()]);
        }
        for (kind, list) in [("--ro-bind-try", &self.ro), ("--bind-try", &self.rw)] {
            for (src, dest) in list {
                parents(dest, &mut a);
                a.extend([kind.into(), src.into(), dest.into()]);
            }
        }
        for mask in &self.masks {
            let file = self.ro.iter().any(|(s, _)| s == mask) || mask.extension().is_some();
            let (how, what) = if file {
                ("--ro-bind", "/dev/null")
            } else {
                ("--tmpfs", "")
            };
            a.push(how.into());
            if !what.is_empty() {
                a.push(what.into());
            }
            a.push(mask.into());
        }
        a.extend([
            "--chdir".into(),
            self.cwd.clone().into(),
            "--clearenv".into(),
        ]);
        for (k, v) in &self.env {
            a.extend(["--setenv".into(), k.into(), v.into()]);
        }
        for (flag, fd) in [
            ("--seccomp", fds.0),
            ("--info-fd", fds.1),
            ("--block-fd", fds.2),
        ] {
            a.extend([flag.into(), fd.to_string().into()]);
        }
        a.push("--".into());
        let user = User {
            uid: self.uid,
            gid: self.gid,
            home: PathBuf::new(),
        };
        a.extend(super::io::setpriv(&user));
        a.extend(self.argv.iter().map(OsString::from));
        a
    }
}

// --------------------------------------------------------------------- seccomp

const ARCH_X86_64: u32 = 0xC000_003E;
const X32_BIT: u32 = 0x4000_0000;
/// CLONE_NEWNS|NEWCGROUP|NEWUTS|NEWIPC|NEWUSER|NEWPID|NEWNET.
const CLONE_NEW_ANY: u32 = 0x7E02_0000;
const EPERM: u32 = 0x0005_0000 | libc::EPERM as u32;
const ENOSYS: u32 = 0x0005_0000 | libc::ENOSYS as u32;
const KILL: u32 = 0x8000_0000;
const ALLOW: u32 = 0x7FFF_0000;
/// x86_64 numbers: `clone3` answers ENOSYS (glibc then falls back to `clone`, whose flags
/// are checked); namespace and mount syscalls answer EPERM.
pub const SECCOMP: [(u32, u32); 13] = [
    (435, ENOSYS), // clone3
    (272, EPERM),  // unshare
    (308, EPERM),  // setns
    (165, EPERM),  // mount
    (166, EPERM),  // umount2
    (155, EPERM),  // pivot_root
    (428, EPERM),  // open_tree
    (429, EPERM),  // move_mount
    (430, EPERM),  // fsopen
    (431, EPERM),  // fsconfig
    (432, EPERM),  // fsmount
    (433, EPERM),  // fspick
    (442, EPERM),  // mount_setattr
];
/// The classic-BPF program, as `(code, jt, jf, k)`.
pub fn seccomp_program() -> Vec<(u16, u8, u8, u32)> {
    const LD: u16 = 0x20; // BPF_LD|BPF_W|BPF_ABS
    const JEQ: u16 = 0x15; // BPF_JMP|BPF_JEQ|BPF_K
    const JSET: u16 = 0x45; // BPF_JMP|BPF_JSET|BPF_K
    const RET: u16 = 0x06; // BPF_RET|BPF_K
    let mut p = vec![
        (LD, 0, 0, 4),
        (JEQ, 1, 0, ARCH_X86_64),
        (RET, 0, 0, KILL),
        (LD, 0, 0, 0),
        (JSET, 0, 1, X32_BIT),
        (RET, 0, 0, KILL),
    ];
    for (nr, action) in SECCOMP {
        p.extend([(JEQ, 0, 1, nr), (RET, 0, 0, action)]);
    }
    // clone: refuse any namespace flag in arg0 (low word at offset 16).
    p.extend([
        (JEQ, 0, 3, 56),
        (LD, 0, 0, 16),
        (JSET, 0, 1, CLONE_NEW_ANY),
        (RET, 0, 0, EPERM),
        (RET, 0, 0, ALLOW),
    ]);
    p
}
fn seccomp_memfd() -> Result<OwnedFd> {
    let name = CString::new("seccomp")?;
    // SAFETY: memfd_create returns a new descriptor (inheritable: bwrap reads it).
    let fd = unsafe { libc::memfd_create(name.as_ptr(), 0) };
    ensure!(fd >= 0, "SANDBOX_FAILED: memfd");
    // SAFETY: a new descriptor owned here.
    let mut file = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    let mut bytes = vec![];
    for (code, jt, jf, k) in seccomp_program() {
        bytes.extend(code.to_ne_bytes());
        bytes.extend([jt, jf]);
        bytes.extend(k.to_ne_bytes());
    }
    file.write_all(&bytes)?;
    std::io::Seek::rewind(&mut file)?;
    Ok(file.into())
}

// ----------------------------------------------------------------------- enter

/// Stand-in tools (tests) skip the pivot and the host-namespace refusal; the real bwrap
/// cannot start without the pivot on this host, so the shortcut never runs a sandbox.
fn stand_ins() -> bool {
    std::env::var_os("SESSIONSATION_AGENT_TOOLS").is_some()
}
fn pipe() -> Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    // SAFETY: pipe2 fills two new descriptors.
    ensure!(
        unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } == 0,
        "SANDBOX_FAILED: pipe"
    );
    // SAFETY: both new and owned here.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}
fn inheritable(fd: &OwnedFd) {
    // SAFETY: clears FD_CLOEXEC on an owned descriptor.
    unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, 0) };
}
/// Open, check and hash a pinned provider file; the returned descriptor is what gets bound.
fn pin(path: &Path, sha256: &str) -> Result<OwnedFd> {
    use sha2::Digest as _;
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| format!("RUN_AS_UNPREPARED: provider {}", path.display()))?;
    let m = file.metadata()?;
    ensure!(
        m.is_file() && m.uid() == 0 && m.mode() & 0o022 == 0,
        "RUN_AS_UNPREPARED: provider {} must be a root-owned file without group/other write",
        path.display()
    );
    let mut hasher = sha2::Sha256::new();
    let mut via = std::fs::File::open(format!("/proc/self/fd/{}", file.as_raw_fd()))?;
    std::io::copy(&mut via, &mut hasher)?;
    ensure!(
        format!("{:x}", hasher.finalize()) == sha256,
        "RUN_AS_UNPREPARED: provider {} does not match its pinned sha256",
        path.display()
    );
    let fd = OwnedFd::from(file);
    inheritable(&fd);
    Ok(fd)
}

/// Enter the sandbox described by `plan` in this process (never returns on success).
pub fn enter(plan: &Plan) -> Result<std::convert::Infallible> {
    use std::os::unix::process::CommandExt as _;
    let seccomp = seccomp_memfd()?;
    let pinned: Vec<(OwnedFd, PathBuf)> = plan
        .pinned
        .iter()
        .map(|(p, sha)| Ok((pin(p, sha)?, p.clone())))
        .collect::<Result<_>>()?;
    let (info_r, info_w) = pipe()?;
    let (block_r, block_w) = pipe()?;
    let (ir, bw) = (info_r.as_raw_fd(), block_w.as_raw_fd());
    let mut helper = std::process::Command::new(super::io::exe()?);
    helper
        .arg("sandbox-attest")
        .arg(&plan.root)
        .arg(&plan.kind)
        .arg(plan.session.as_deref().unwrap_or("-"))
        .arg(std::process::id().to_string())
        .env_clear()
        .stdin(std::process::Stdio::null());
    super::io::pass_test_env(&mut helper);
    // SAFETY: dup2 only; the helper gets the info read end as 3 and the block write end as 4.
    unsafe {
        helper.pre_exec(move || {
            if libc::dup2(ir, 3) < 0 || libc::dup2(bw, 4) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    // Not waited for: after the exec below, bwrap is its parent.
    drop(helper.spawn().context("SANDBOX_FAILED: attest helper")?);
    drop((info_r, block_w));
    for fd in [&seccomp, &info_w, &block_r] {
        inheritable(fd);
    }
    let fds = (seccomp.as_raw_fd(), info_w.as_raw_fd(), block_r.as_raw_fd());
    let pinned_raw: Vec<_> = pinned
        .iter()
        .map(|(f, p)| (f.as_raw_fd(), p.clone()))
        .collect();
    let args = plan.bwrap_args(fds, &pinned_raw);
    if !stand_ins() {
        if let Some(ns) = &plan.netns {
            let f = std::fs::File::open(Path::new("/run/netns").join(ns))
                .context("SANDBOX_FAILED: network namespace")?;
            // SAFETY: setns on an owned namespace fd.
            ensure!(
                unsafe { libc::setns(f.as_raw_fd(), libc::CLONE_NEWNET) } == 0,
                "SANDBOX_FAILED: setns"
            );
        }
        pivot()?;
    }
    // SAFETY: umask has no failure mode.
    unsafe { libc::umask(0o022) };
    let error = std::process::Command::new(tool("bwrap"))
        .args(args)
        .env_clear()
        .exec();
    bail!("SANDBOX_FAILED: bwrap: {error}")
}
/// `unshare -m`, private propagation, rbind `/` onto an empty dir, move it over `/`, chroot.
/// The empty dir is made on a tmpfs over `/tmp` in the new namespace: nothing on the host.
fn pivot() -> Result<()> {
    let c = |p: &str| CString::new(p);
    let (root, tmp, dir, dot) = (c("/")?, c("/tmp")?, c("/tmp/sbx")?, c(".")?);
    let none = std::ptr::null::<libc::c_char>();
    // SAFETY: each call takes valid C strings or null; every failure aborts before exec.
    unsafe {
        ensure!(
            libc::unshare(libc::CLONE_NEWNS) == 0,
            "SANDBOX_FAILED: unshare"
        );
        ensure!(
            libc::mount(
                none,
                root.as_ptr(),
                none,
                libc::MS_PRIVATE | libc::MS_REC,
                std::ptr::null()
            ) == 0,
            "SANDBOX_FAILED: private"
        );
        ensure!(
            libc::mount(
                c("tmpfs")?.as_ptr(),
                tmp.as_ptr(),
                c("tmpfs")?.as_ptr(),
                0,
                std::ptr::null()
            ) == 0
                && libc::mkdir(dir.as_ptr(), 0o700) == 0,
            "SANDBOX_FAILED: pivot dir"
        );
        ensure!(
            libc::mount(
                root.as_ptr(),
                dir.as_ptr(),
                none,
                libc::MS_BIND | libc::MS_REC,
                std::ptr::null()
            ) == 0,
            "SANDBOX_FAILED: rbind"
        );
        ensure!(libc::chdir(dir.as_ptr()) == 0, "SANDBOX_FAILED: chdir");
        ensure!(
            libc::mount(
                dot.as_ptr(),
                root.as_ptr(),
                none,
                libc::MS_MOVE,
                std::ptr::null()
            ) == 0,
            "SANDBOX_FAILED: move"
        );
        ensure!(libc::chroot(dot.as_ptr()) == 0, "SANDBOX_FAILED: chroot");
        ensure!(libc::chdir(root.as_ptr()) == 0, "SANDBOX_FAILED: chdir /");
    }
    Ok(())
}

/// `sandbox-attest ROOT KIND SESSION MONITOR`: read the child pid from bwrap's info fd (3),
/// refuse the host pid namespace, record, then release bwrap's block fd (4). On any failure
/// the monitor (the exec'd launcher, recorded by pid and start) is killed and nothing runs.
pub fn attest_helper(args: &[String]) -> Result<()> {
    let [root, kind, session, monitor] = args else {
        bail!("usage");
    };
    let monitor: u32 = monitor.parse()?;
    let monitor_start = crate::proc::identity::start_time(monitor)?;
    let done = (|| -> Result<()> {
        // SAFETY: fd 3 was handed to this process by the launcher.
        let mut info = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(3) });
        let mut text = String::new();
        let mut buf = [0u8; 512];
        while !text.contains('}') {
            let n = info.read(&mut buf)?;
            ensure!(n > 0, "SANDBOX_FAILED: no sandbox info");
            text.push_str(&String::from_utf8_lossy(&buf[..n]));
        }
        let v: serde_json::Value = serde_json::from_str(text.trim())?;
        let pid = v["child-pid"]
            .as_u64()
            .context("SANDBOX_FAILED: child-pid")? as u32;
        let ns = super::pid_ns(pid).context("SANDBOX_FAILED: child pid namespace")?;
        ensure!(
            stand_ins() || Some(ns) != super::pid_ns(1),
            "SANDBOX_FAILED: the sandbox child is in the host pid namespace"
        );
        let paths = crate::paths::Paths {
            root: root.into(),
            runtime: PathBuf::new(),
        };
        super::attest(
            &paths,
            Attest {
                pid,
                start: crate::proc::identity::start_time(pid)?,
                kind: kind.clone(),
                session: (session != "-").then(|| session.clone()),
                pid_ns: Some(ns),
                container: None,
            },
        )?;
        // SAFETY: fd 4 was handed to this process by the launcher.
        let mut block = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(4) });
        block.write_all(b"g")?;
        Ok(())
    })();
    if done.is_err() {
        let _ = crate::proc::identity::signal_exact(monitor, monitor_start, libc::SIGKILL);
    }
    done
}

/// `launch-prep --home H [--template T] [--hooks CMD] [--trust DIR] -- PROVIDER ARGV…`, run
/// as the agent inside the sandbox: seed `.claude.json` from the root-owned template
/// (`O_NOFOLLOW|O_EXCL`), install the hooks into `settings.json`, pre-trust the folder, then
/// exec the provider. Root writes nothing into an agent home at launch.
pub fn launch_prep(args: &[String]) -> Result<()> {
    use std::os::unix::process::CommandExt as _;
    let split = args.iter().position(|a| a == "--").context("usage")?;
    let (opts, argv) = (&args[..split], &args[split + 1..]);
    let get = |k: &str| {
        opts.iter()
            .position(|o| o == k)
            .and_then(|i| opts.get(i + 1))
    };
    let home = PathBuf::from(get("--home").context("--home")?);
    if let Some(template) = get("--template") {
        let mut seed = vec![];
        crate::layout::open_nofollow(template)?
            .take(1 << 20)
            .read_to_end(&mut seed)?;
        match crate::layout::create_private(home.join(".claude.json")) {
            Ok(mut f) => f.write_all(&seed)?,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
    }
    if let Some(hooks) = get("--hooks") {
        crate::provider::claude::hooks::install(&home, hooks)?;
    }
    if let Some(dir) = get("--trust") {
        crate::provider::claude::trust::pretrust_before_start(&home, Path::new(dir));
    }
    let (program, rest) = argv.split_first().context("no provider argv")?;
    Err(std::process::Command::new(program).args(rest).exec().into())
}

/// A tagged session's sandbox: its own home with the account allowlist bound in, the writable
/// set, the table's read-only inputs, its hook pipe, the agent socket, the pinned provider
/// binary; `command` is the provider command as built for root (args, env, directory).
pub fn session_plan(
    paths: &crate::paths::Paths,
    session: &crate::catalog::Session,
    account: &crate::model::Account,
    command: &std::process::Command,
    writable: &[PathBuf],
) -> Result<Plan> {
    use crate::provider::resolve;
    let table = super::required(paths)?;
    let user = table.user()?;
    let id = &session.id;
    let allow = resolve::allowlist(account.provider);
    // The agent creates its session dir and every bind destination (never root, never bwrap).
    let sessions = super::ConfinedHome::new(
        paths,
        super::RecordedPath::new(user.home.join("sessions")),
        user.clone(),
    );
    let mut entries = vec![format!("{id}/")];
    entries.extend(allow.iter().map(|n| format!("{id}/{n}")));
    sessions.ensure(&entries.iter().map(String::as_str).collect::<Vec<_>>())?;
    if let Some(home) = resolve::home(paths, account)?.confined() {
        home.ensure(allow)?;
    }
    let home = resolve::session_home(paths, id, account)?;
    let install = table
        .provider_installs
        .iter()
        .find(|i| i.provider == account.provider.as_str())
        .context("PROVIDER_INSTALL_UNLISTED")?;
    let mut plan = Plan::new(&paths.root, "sandbox", Some(id), &user);
    plan.bind(home.base.fs());
    plan.rw.extend(home.extra.iter().cloned());
    for w in writable {
        plan.bind(w);
    }
    plan.ro
        .extend(table.inputs.iter().map(|p| (p.clone(), p.clone())));
    plan.masks = table.masks.clone();
    let exe = super::io::exe()?;
    plan.ro.push((exe.clone(), exe.clone()));
    plan.rw
        .push((super::hook_pipe(paths, id)?, HOOK_PIPE.into()));
    plan.ro
        .push((super::broker::dir(paths), super::broker::dir(paths)));
    plan.pinned
        .push((install.binary.clone(), install.sha256.clone()));
    plan.netns = Some(super::netns::up(
        paths,
        &table,
        &super::netns::session_name(id),
    )?);
    let sh = home.base.fs().to_path_buf();
    plan.env.retain(|(k, _)| k != "HOME");
    for (k, v) in command.get_envs() {
        if let (Some(v), Some(k)) = (v, k.to_str()) {
            plan.env.push((k.into(), v.to_string_lossy().into_owned()));
        }
    }
    for k in ["CLAUDE_CONFIG_DIR", "CODEX_HOME", "HOME"] {
        plan.env.retain(|(n, _)| n != k);
        plan.env.push((k.into(), sh.display().to_string()));
    }
    plan.env
        .retain(|(k, _)| !["TMPDIR", "TMP", "TEMP", "CLAUDE_CODE_TMPDIR"].contains(&k.as_str()));
    plan.env.extend([
        (
            "SESSIONSATION_AGENT_SOCKET".into(),
            super::broker::socket(paths).display().to_string(),
        ),
        ("SESSIONSATION_HOOK_SPOOL".into(), HOOK_PIPE.into()),
    ]);
    plan.cwd = command
        .get_current_dir()
        .context("no directory")?
        .to_path_buf();
    let mut argv: Vec<PathBuf> = vec![exe.clone(), "launch-prep".into(), "--home".into(), sh];
    if resolve::tagged_sessions(account.provider) {
        let template = paths.root.join(super::TEMPLATE);
        plan.ro.push((template, TEMPLATE_IN.into()));
        let hooks = crate::provider::claude::hooks::command(&exe);
        argv.extend(["--template", TEMPLATE_IN, "--hooks", &hooks, "--trust"].map(PathBuf::from));
        argv.push(plan.cwd.clone());
    }
    argv.push("--".into());
    argv.push(install.binary.clone());
    argv.extend(command.get_args().map(PathBuf::from));
    plan.argv = argv;
    Ok(plan)
}
/// Where the root-owned `.claude.json` template appears in a sandbox.
const TEMPLATE_IN: &str = "/run/sessionsation/claude-config.json";

/// `sandbox-exec --session ID -- CMD…` (root; the gated suite runner): CMD as the agent in a
/// fresh sandbox of that tagged session's home and writable set, on the session's network;
/// inherited descriptors (the suite lease) stay open. `--self-test` (cutover pre-flight): the
/// new binary proves the launcher, the agent uid and the seccomp filter on this host.
pub fn exec_command(
    paths: &crate::paths::Paths,
    session: Option<&str>,
    argv: &[String],
) -> Result<i32> {
    let table = super::required(paths)?;
    let user = table.user()?;
    let mut plan = Plan::new(&paths.root, "sandbox", session, &user);
    match session {
        Some(id) => {
            let s = crate::catalog::find(paths, id)?;
            let provider = crate::provider::ProviderId::parse(&s.provider)?;
            let account = crate::provider::resolve::confined_account(paths, provider, &s.account)?
                .context("RUN_AS_REQUIRED: not a tagged session")?;
            let home = crate::provider::resolve::session_home(paths, id, &account)?;
            plan.bind(home.base.fs());
            plan.rw.extend(home.extra.iter().cloned());
            let directory = s
                .directory
                .as_deref()
                .map(PathBuf::from)
                .unwrap_or_default();
            for w in super::session_writable(paths, &s, &directory)? {
                plan.bind(&w);
            }
            plan.ro
                .extend(table.inputs.iter().map(|p| (p.clone(), p.clone())));
            plan.masks = table.masks.clone();
            plan.netns = Some(super::netns::up(
                paths,
                &table,
                &super::netns::session_name(id),
            )?);
            plan.cwd = directory;
            plan.argv = argv.iter().map(PathBuf::from).collect();
        }
        None => {
            ensure!(argv.is_empty(), "usage: sandbox-exec --self-test");
            let check = format!(
                "test \"$(id -u)\" = {} && ! unshare -Urm true 2>/dev/null && grep -q 'Seccomp:.*2' /proc/self/status",
                user.uid
            );
            plan.argv = ["/bin/sh", "-c", &check]
                .iter()
                .map(PathBuf::from)
                .collect();
        }
    }
    let mut command = std::process::Command::new(super::io::exe()?);
    command
        .arg("sandbox-enter")
        .env_clear()
        .env("SESSIONSATION_SANDBOX_PLAN", serde_json::to_string(&plan)?);
    super::io::pass_test_env(&mut command);
    Ok(command.status()?.code().unwrap_or(1))
}
