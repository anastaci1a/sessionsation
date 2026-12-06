//! Agent custody (contract 1.77.0). A tagged account (`run_as`) runs as the agent uid inside
//! a sandbox; root reaches its home only through [`io`] (READ-AS-AGENT), and every agent
//! process is recorded in `attest.json` before it runs. Inert while `<root>/agent.json` is
//! absent: no socket, no sandbox, untagged accounts unchanged.
pub mod broker;
pub mod io;
pub mod netns;
pub mod runner;
pub mod sandbox;
pub mod workflow;

use crate::paths::Paths;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io::Read as _,
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};

pub const TABLE: &str = "agent.json";
/// Tagged accounts live only here (root 600); `registry.db` never holds them, so a release
/// before 1.77 does not know they exist.
pub const AGENT_ACCOUNTS: &str = "registry/agent-accounts.json";
/// Root-owned `.claude.json` seed, bound read-only into each sandbox and copied by `launch-prep`.
pub const TEMPLATE: &str = "templates/claude-config.json";
const DEFAULT_HOME: &str = "/mnt/disk1/appdata/agent-home";

/// `<root>/agent.json` (root 600), the one custody table.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Table {
    pub agent_user: String,
    /// Fixed ids (else `getpwnam(agent_user)`).
    #[serde(default)]
    pub uid: Option<u32>,
    #[serde(default)]
    pub gid: Option<u32>,
    #[serde(default)]
    pub home: Option<PathBuf>,
    /// Writable-set prefixes a launch may name with `--writable`.
    #[serde(default)]
    pub roots: Vec<Root>,
    /// Required inputs, bound read-only; `masks` hide paths inside them (dir: tmpfs, file: /dev/null).
    #[serde(default)]
    pub inputs: Vec<PathBuf>,
    #[serde(default)]
    pub masks: Vec<PathBuf>,
    #[serde(default)]
    pub space_policy: BTreeMap<String, SpacePolicy>,
    #[serde(default)]
    pub provider_installs: Vec<Install>,
    /// Per-session network namespaces (host step H9); absent ⇒ tagged sessions refuse to start.
    #[serde(default)]
    pub netns: Option<netns::Config>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Root {
    pub prefix: PathBuf,
    #[serde(default)]
    pub file: bool,
    #[serde(default = "one")]
    pub max_depth: usize,
}
fn one() -> usize {
    1
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SpacePolicy {
    pub space_id: String,
    pub lead_account: String,
    #[serde(default)]
    pub lead_session: Option<String>,
    /// `lead-rebind --reserve`: the next root launch on `lead_account` here becomes LEAD
    /// (`reserved_by` names that launch's request until its session exists).
    #[serde(default)]
    pub reserved: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reserved_by: Option<String>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Install {
    pub provider: String,
    pub binary: PathBuf,
    pub sha256: String,
}

pub fn table(paths: &Paths) -> Result<Option<Table>> {
    let path = paths.root.join(TABLE);
    if std::fs::symlink_metadata(&path).is_err() {
        return Ok(None);
    }
    Ok(Some(read_root_json(&path).context("RUN_AS_UNPREPARED")?))
}
/// A root-owned 0600 JSON table (agent.json, runner tables), at most 1 MiB.
pub(crate) fn read_root_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let f = crate::layout::open_nofollow(path).with_context(|| path.display().to_string())?;
    let m = f.metadata()?;
    ensure!(
        m.is_file() && m.uid() == 0 && m.mode() & 0o077 == 0,
        "{} must be a root-owned 0600 file",
        path.display()
    );
    Ok(serde_json::from_reader(f.take(1 << 20))?)
}
pub fn required(paths: &Paths) -> Result<Table> {
    table(paths)?.context("RUN_AS_UNPREPARED: no agent.json")
}
/// The table and its checked agent principal.
pub fn principal(paths: &Paths) -> Result<(Table, User)> {
    let table = required(paths)?;
    let user = table.user()?;
    Ok((table, user))
}
fn store_table(paths: &Paths, table: &Table) -> Result<()> {
    crate::record::store_pretty(&paths.root.join(TABLE), table)
}

/// The agent principal.
#[derive(Clone, Debug, PartialEq)]
pub struct User {
    pub uid: u32,
    pub gid: u32,
    pub home: PathBuf,
}
impl Table {
    /// The pinned install of a provider.
    pub fn install(&self, provider: crate::provider::ProviderId) -> Result<&Install> {
        self.provider_installs
            .iter()
            .find(|i| i.provider == provider.as_str())
            .context("PROVIDER_INSTALL_UNLISTED")
    }
    /// Ids and home, checked: uid ≥ 1000, not in `docker`, agent-home owned by it, 0700.
    pub fn user(&self) -> Result<User> {
        let name = std::ffi::CString::new(self.agent_user.as_str())?;
        // SAFETY: getpwnam returns a static record or null; read before any other call.
        let pw = unsafe { libc::getpwnam(name.as_ptr()).as_ref() }.map(|p| (p.pw_uid, p.pw_gid));
        let (uid, gid) = match (self.uid, self.gid, pw) {
            (Some(u), Some(g), _) => (u, g),
            (_, _, Some(ids)) => ids,
            _ => bail!("RUN_AS_UNPREPARED: unknown agent user {}", self.agent_user),
        };
        ensure!(uid >= 1000, "RUN_AS_UNPREPARED: agent uid below 1000");
        let docker = std::ffi::CString::new("docker")?;
        // SAFETY: getgrnam returns a static record or null; gr_mem is a null-terminated list.
        if let Some(gr) = unsafe { libc::getgrnam(docker.as_ptr()).as_ref() } {
            ensure!(gr.gr_gid != gid, "RUN_AS_UNPREPARED: agent in group docker");
            let mut member = gr.gr_mem;
            while !member.is_null() && !unsafe { *member }.is_null() {
                ensure!(
                    unsafe { std::ffi::CStr::from_ptr(*member) }.to_bytes() != name.as_bytes(),
                    "RUN_AS_UNPREPARED: agent in group docker"
                );
                member = unsafe { member.add(1) };
            }
        }
        let home = self.home.clone().unwrap_or_else(|| DEFAULT_HOME.into());
        let m = std::fs::symlink_metadata(&home).context("RUN_AS_UNPREPARED: agent-home")?;
        ensure!(
            m.is_dir() && m.uid() == uid && m.permissions().mode() & 0o7777 == 0o700,
            "RUN_AS_UNPREPARED: agent-home must be an agent-owned 0700 directory"
        );
        Ok(User { uid, gid, home })
    }
}

/// An agent-home path as recorded: compared and displayed, never opened by root. Only this
/// module's children ([`io`], [`sandbox`]) turn it into a filesystem path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedPath(PathBuf);
impl RecordedPath {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self(path)
    }
    /// Either contains the other (the adoption overlap rule).
    pub fn overlaps(&self, other: &Path) -> bool {
        // raw-path: both sides are the canonical spelling the registry recorded
        self.0.starts_with(other) || other.starts_with(&self.0)
    }
    pub fn display(&self) -> String {
        self.0.display().to_string()
    }
    pub(in crate::agent) fn fs(&self) -> &Path {
        &self.0
    }
}
/// The home of a tagged account (`agent-home/claude/<name>`) or session
/// (`agent-home/sessions/<id>`): reachable only through [`io`].
#[derive(Clone, Debug)]
pub struct ConfinedHome {
    base: RecordedPath,
    user: User,
    paths: Paths,
    /// A session home: its id and the account allowlist bound into it.
    session: Option<String>,
    extra: Vec<sandbox::Bind>,
}
impl PartialEq for ConfinedHome {
    fn eq(&self, other: &Self) -> bool {
        (&self.base, &self.user) == (&other.base, &other.user)
    }
}
impl ConfinedHome {
    pub(crate) fn new(paths: &Paths, base: RecordedPath, user: User) -> Self {
        Self {
            base,
            user,
            paths: paths.clone(),
            session: None,
            extra: vec![],
        }
    }
    /// The home of a tagged session: `base` plus the account allowlist bound into it.
    pub(crate) fn session(mut self, id: &str, extra: Vec<sandbox::Bind>) -> Self {
        self.session = Some(id.to_owned());
        self.extra = extra;
        self
    }
    pub fn recorded_path(&self) -> &RecordedPath {
        &self.base
    }
    /// The last `cap` bytes of a file.
    pub fn tail(&self, rel: &str, cap: u64) -> Result<Vec<u8>> {
        io::call(self, io::Op::Tail, rel, cap, None)
    }
    /// The first file below `dir` whose name ends with `suffix` (relative to the home).
    pub fn find(&self, dir: &str, suffix: &str) -> Result<Option<String>> {
        let bytes = io::call(
            self,
            io::Op::Find,
            dir,
            io::DEFAULT_CAP,
            Some(suffix.as_bytes()),
        )?;
        let found = String::from_utf8_lossy(&bytes);
        Ok(found
            .split('\0')
            .find(|n| !n.is_empty())
            .map(|n| format!("{dir}/{n}")))
    }
    /// The newest at most `limit` bytes of a file from its first whole line, and whether that
    /// is the whole file (the shape of `session_meters::tail`).
    pub fn tail_lines(&self, rel: &str, limit: u64) -> Option<(String, bool)> {
        let bytes = self.tail(rel, limit + 1).ok()?;
        let cut = bytes.len() as u64 > limit;
        let text = String::from_utf8_lossy(&bytes[usize::from(cut)..]).into_owned();
        match cut {
            true => text
                .split_once('\n')
                .map(|(_, rest)| (rest.to_owned(), false)),
            false => Some((text, true)),
        }
    }
    /// Directories (`dir/`) and empty files created as the agent where missing.
    pub fn ensure(&self, entries: &[&str]) -> Result<()> {
        let list = entries.join("\0");
        io::call(self, io::Op::Ensure, "", 0, Some(list.as_bytes())).map(drop)
    }
}
/// What a home resolver returns: a root path for an untagged account, or the confined home.
#[derive(Clone, Debug, PartialEq)]
pub enum Home {
    Path(PathBuf),
    Confined(ConfinedHome),
}
impl Home {
    pub fn path(self) -> Result<PathBuf> {
        match self {
            Home::Path(p) => Ok(p),
            Home::Confined(c) => bail!(
                "TAGGED_HOME_CONFINED: {} is an agent home; root does not open it",
                c.base.display()
            ),
        }
    }
    pub fn confined(&self) -> Option<&ConfinedHome> {
        match self {
            Home::Confined(c) => Some(c),
            Home::Path(_) => None,
        }
    }
}

/// A tagged session's home and its transcript (Claude `projects/*/<id>.jsonl`, Codex
/// `sessions/**/rollout-*-<id>.jsonl`), found as the agent; None for an untagged session.
pub fn session_transcript(
    paths: &Paths,
    session: &crate::catalog::Session,
) -> Result<Option<(ConfinedHome, Option<String>)>> {
    use crate::provider::resolve;
    let Some(account) = resolve::confined_of(paths, session)? else {
        return Ok(None);
    };
    let home = resolve::session_home(paths, &session.id, &account)?;
    let glob = resolve::transcript_glob(account.provider, &session.conversation_id);
    let found = glob
        .map(|(dir, suffix)| home.find(dir, &suffix))
        .transpose()?;
    Ok(Some((home, found.flatten())))
}

/// Each `--writable` path (and the launch directory) must lie under a table root: canonical
/// `/mnt/disk1` spelling with no symlink component, at most `max_depth` below the prefix,
/// a directory (or the root's file), agent-owned, not group/other-writable.
pub fn validate_writable(table: &Table, user: &User, paths: &[PathBuf]) -> Result<()> {
    for path in paths {
        let refused = || format!("WRITABLE_REFUSED: {}", path.display());
        let root = table
            .roots
            .iter()
            .find(|r| {
                // raw-path: canonical /mnt/disk1 spelling is required (checked below, no symlink)
                path.strip_prefix(&r.prefix)
                    .is_ok_and(|rest| (1..=r.max_depth).contains(&rest.components().count()))
            })
            .with_context(refused)?;
        ensure!(
            // raw-path: the shfs spelling is refused outright, never aliased
            path.is_absolute() && !path.starts_with("/mnt/user"),
            refused()
        );
        let mut at = PathBuf::new();
        for part in path.components() {
            at.push(part);
            let m = std::fs::symlink_metadata(&at).with_context(refused)?;
            ensure!(!m.file_type().is_symlink(), refused());
        }
        let m = std::fs::symlink_metadata(path)?;
        ensure!(
            m.is_file() == root.file && m.uid() == user.uid && m.mode() & 0o022 == 0,
            refused()
        );
    }
    Ok(())
}

/// The writable set of a tagged session: its launch request's `writable` plus the directory,
/// re-validated at every start (a resume has the recorded directory only).
pub fn session_writable(
    paths: &Paths,
    session: &crate::catalog::Session,
    cwd: &Path,
) -> Result<Vec<PathBuf>> {
    let (table, user) = principal(paths)?;
    let mut set = crate::launch::status(paths, &session.id)
        .map(|r| r.request.writable)
        .unwrap_or_default();
    set.push(cwd.to_path_buf());
    validate_writable(&table, &user, &set)?;
    Ok(set)
}

/// The session's hook pipe `<runtime>/agent/spool/<id>/hooks` (root, 0666 so a writer opens it
/// read-write and never blocks, in a 0700 dir): bound into that session's sandbox only, so the
/// line's session is the receiver's fact.
/// Returns the pipe and a receiver held open on it: while one is held, a line written by a
/// hook that has already exited stays in the pipe until a drain reads it.
pub fn hook_pipe(paths: &Paths, session: &str) -> Result<(PathBuf, std::fs::File)> {
    crate::paths::validate_name(session)?;
    let dir = paths.runtime.join("agent").join("spool").join(session);
    crate::paths::private_dir(&dir)?;
    let pipe = dir.join("hooks");
    if std::fs::symlink_metadata(&pipe).is_err() {
        let c = std::ffi::CString::new(pipe.as_os_str().as_encoded_bytes())?;
        // SAFETY: mkfifo with a valid path.
        ensure!(
            unsafe { libc::mkfifo(c.as_ptr(), 0o600) } == 0,
            "SANDBOX_FAILED: hook pipe"
        );
        std::fs::set_permissions(&pipe, std::fs::Permissions::from_mode(0o666))?;
    }
    let receiver = open_receiver(&pipe)?;
    Ok((pipe, receiver))
}
/// Root's read-write end of a hook pipe (never blocks, never a symlink, must be root's FIFO).
fn open_receiver(pipe: &Path) -> Result<std::fs::File> {
    use std::os::unix::fs::{FileTypeExt as _, OpenOptionsExt as _};
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(pipe)?;
    let m = f.metadata()?;
    ensure!(m.file_type().is_fifo() && m.uid() == 0, "not root's pipe");
    Ok(f)
}
/// The supervisor's receivers, held from the first drain for its lifetime.
static RECEIVERS: std::sync::Mutex<BTreeMap<PathBuf, std::fs::File>> =
    std::sync::Mutex::new(BTreeMap::new());

/// Hook lines of one tagged session: at most this much per line (one atomic pipe write) and
/// this much accepted but not yet ingested.
const HOOK_LINE_MAX: usize = 4096;
const HOOK_PENDING_MAX: u64 = 1 << 20;
/// Move each tagged session's hook lines from its pipe into a root-only journal: the session
/// is the pipe's (the receiver's fact), a line naming another conversation or over the line
/// cap is dropped, and nothing is accepted past the pending cap. An agent can only add lines;
/// accepted records are root's. Returns the journal homes the existing hook ingest reads.
pub fn drain_hooks(paths: &Paths) -> Vec<PathBuf> {
    let spool = paths.runtime.join("agent").join("spool");
    let Ok(entries) = std::fs::read_dir(&spool) else {
        return vec![];
    };
    let sessions = crate::catalog::list(paths).unwrap_or_default();
    let mut homes = vec![];
    for e in entries.flatten() {
        let id = e.file_name().to_string_lossy().into_owned();
        let Some(s) = sessions.iter().find(|s| s.id == id) else {
            continue;
        };
        let home = paths.root.join("agent").join("hooks").join(&id);
        if let Err(e) = drain_one(&e.path().join("hooks"), &s.conversation_id, &home) {
            eprintln!("hook pipe of {id}: {e:#}");
        }
        homes.push(home);
    }
    homes
}
fn drain_one(pipe: &Path, conversation: &str, home: &Path) -> Result<()> {
    use std::io::Read as _;
    let mut held = RECEIVERS
        .lock()
        .map_err(|_| anyhow::anyhow!("hook receivers"))?;
    let f = match held.entry(pipe.to_path_buf()) {
        std::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
        std::collections::btree_map::Entry::Vacant(v) => v.insert(open_receiver(pipe)?),
    };
    let mut bytes = vec![];
    let mut buf = [0u8; 65536];
    while (bytes.len() as u64) < HOOK_PENDING_MAX {
        match f.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => bytes.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(e) => return Err(e.into()),
        }
    }
    if bytes.is_empty() {
        return Ok(());
    }
    let file = crate::provider::events::hook_file(home);
    crate::paths::private_dir(file.parent().context("hook dir")?)?;
    let _lock = crate::record::lock_exclusive(&crate::provider::events::hook_lock(home))?;
    let mut room = HOOK_PENDING_MAX.saturating_sub(std::fs::metadata(&file).map_or(0, |m| m.len()));
    let mut out = vec![];
    for line in bytes
        .split(|b| *b == b'\n')
        .filter(|l| !l.is_empty() && l.len() <= HOOK_LINE_MAX)
    {
        let ours =
            serde_json::from_slice::<Value>(line).is_ok_and(|v| v["session_id"] == conversation);
        if ours && room > line.len() as u64 {
            out.extend_from_slice(&[line, b"\n"].concat());
            room -= line.len() as u64 + 1;
        }
    }
    crate::record::append(&file, &out)
}

/// `account add --run-as`: a dedicated agent account whose home is exactly
/// `<agent-home>/<provider>/<name>` (never `accounts/`, so no shared-store link can apply),
/// created as the agent; it starts logged out.
pub fn enroll(
    paths: &Paths,
    provider: crate::provider::ProviderId,
    name: &str,
    dir: Option<&Path>,
    run_as: &str,
) -> Result<crate::model::Account> {
    let (table, user) = principal(paths)?;
    ensure!(
        run_as == table.agent_user,
        "RUN_AS_MISMATCH: the agent user is {}",
        table.agent_user
    );
    crate::paths::validate_name(name)?;
    let home = user.home.join(provider.as_str()).join(name);
    ensure!(
        dir == Some(home.as_path()),
        "INVALID_CONFIG_DIR: an agent account's --config-dir is {}",
        home.display()
    );
    let base = ConfinedHome::new(paths, RecordedPath::new(user.home.clone()), user);
    base.ensure(&[&format!("{provider}/"), &format!("{provider}/{name}/")])?;
    let mut a = crate::model::Account::with_provider(provider, name.into(), String::new());
    a.config_home = Some(crate::provider::resolve::ConfigHome::adopt(home));
    a.run_as = Some(run_as.into());
    a.auth_required = true;
    Ok(a)
}

/// `account login` of a tagged account: the provider's own login, as the agent, in a sandbox
/// of that account's home joined to an account-level network namespace (never the host's),
/// torn down afterwards. False for an untagged account.
pub fn login(paths: &Paths, id: &crate::provider::AccountRef) -> Result<bool> {
    use crate::provider::resolve;
    let Some(account) = resolve::confined_account(paths, id.provider, &id.name)? else {
        return Ok(false);
    };
    let (table, user) = principal(paths)?;
    let home = resolve::home(paths, &account)?;
    let home = home.confined().context("RUN_AS_UNPREPARED")?;
    let install = table.install(id.provider)?;
    let ns = netns::account_name(&account.key());
    let mut plan = sandbox::Plan::new(&paths.root, "login", None, &user);
    plan.bind(home.base.fs());
    plan.pinned
        .push((install.binary.clone(), install.sha256.clone()));
    plan.netns = Some(netns::up(paths, &table, &ns)?);
    let var = resolve::home_var(id.provider);
    plan.env
        .push((var.into(), home.base.fs().display().to_string()));
    plan.cwd = home.base.fs().to_path_buf();
    plan.argv = vec![install.binary.clone()];
    plan.argv.extend(
        crate::provider::resolve::login_args(id.provider)
            .iter()
            .map(PathBuf::from),
    );
    let status = plan.command().and_then(|mut c| Ok(c.status()?));
    netns::down(paths, &ns);
    ensure!(
        status?.success(),
        "LOGIN_FAILED: the provider login did not finish"
    );
    Ok(true)
}

// ------------------------------------------------------------------ attestation registry

/// One recorded agent process: a sandbox child (with its pid namespace), a forward, an
/// `agent_io` child or a runner container. Written before the process may run as the agent.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Attest {
    pub pid: u32,
    pub start: u64,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid_ns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
}
fn attest_path(paths: &Paths) -> PathBuf {
    paths.root.join("agent").join("attest.json")
}
fn attest_edit(paths: &Paths, edit: impl FnOnce(&mut Vec<Attest>)) -> Result<()> {
    crate::record::edit(&attest_path(paths), |all: &mut Vec<Attest>| {
        all.retain(|a| a.kind == "runner" || crate::proc::identity::same(a.pid, a.start));
        edit(all);
        Ok(())
    })
}
pub fn attest(paths: &Paths, entry: Attest) -> Result<()> {
    attest_edit(paths, |all| all.push(entry))
}
pub fn unattest(paths: &Paths, pid: u32, start: u64) {
    let _ = attest_edit(paths, |all| {
        all.retain(|a| (a.pid, a.start) != (pid, start))
    });
}
pub fn attested(paths: &Paths) -> Vec<Attest> {
    crate::record::load::<Vec<Attest>>(&attest_path(paths))
        .unwrap_or_default()
        .into_iter()
        .filter(|a| a.kind == "runner" || crate::proc::identity::alive(a.pid, a.start))
        .collect()
}
/// The session a recorded agent process (or one of its ancestors) belongs to.
pub fn attested_session(paths: &Paths, pid: u32) -> Option<String> {
    let all = attested(paths);
    let mut at = pid;
    for _ in 0..64 {
        let stat = crate::proc::identity::stat(at).ok()?;
        let exact = all
            .iter()
            .find(|a| (a.pid, a.start) == (at, stat.start_time));
        let nested = || {
            all.iter()
                .find(|a| a.pid_ns.is_some_and(|n| ns_within(at, n)))
        };
        if let Some(a) = exact.or_else(nested) {
            return a.session.clone();
        }
        at = stat.parent;
    }
    None
}

/// The inode of a process's pid namespace.
pub fn pid_ns(pid: u32) -> Option<u64> {
    std::fs::metadata(format!("/proc/{pid}/ns/pid"))
        .ok()
        .map(|m| m.ino())
}
/// The pid namespace of `pid` is `ancestor` or nested below it (an `NS_GET_PARENT` walk,
/// so a nested `unshare` inside a sandbox stays inside it).
pub(crate) fn ns_within(pid: u32, ancestor: u64) -> bool {
    const NS_GET_PARENT: libc::c_ulong = 0xb702;
    let Ok(file) = std::fs::File::open(format!("/proc/{pid}/ns/pid")) else {
        return false;
    };
    let mut fd = OwnedFd::from(file);
    for _ in 0..32 {
        // SAFETY: fstat into a zeroed struct on an owned descriptor.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
            return false;
        }
        if st.st_ino == ancestor {
            return true;
        }
        // SAFETY: an ioctl on an owned namespace fd; returns a new fd or -1.
        let parent = unsafe { libc::ioctl(fd.as_raw_fd(), NS_GET_PARENT) };
        if parent < 0 {
            return false;
        }
        // SAFETY: the kernel returned a new descriptor nobody else owns.
        fd = unsafe { OwnedFd::from_raw_fd(parent) };
    }
    false
}

/// `api caller [--pid P --start T]`: role from the uid (an agent forward is `agent` whatever
/// its uid), session from `attest.json` or the catalog ancestry; `lead` only for uid 0 by
/// ancestry on a policy's exact `lead_session`.
pub fn caller(paths: &Paths, pid: Option<u32>, start: Option<u64>) -> Result<Value> {
    let pid = pid.unwrap_or_else(std::process::id);
    let stat = crate::proc::identity::stat(pid).context("PID_MISMATCH: no such process")?;
    ensure!(
        start.is_none_or(|s| s == stat.start_time),
        "PID_MISMATCH: process {pid} started at {}",
        stat.start_time
    );
    let status = std::fs::read_to_string(format!("/proc/{pid}/status"))?;
    let uid: u32 = status
        .lines()
        .find_map(|l| l.strip_prefix("Uid:"))
        .and_then(|u| u.split_whitespace().next()?.parse().ok())
        .context("unreadable uid")?;
    let agent_uid = table(paths)?.and_then(|t| t.user().ok()).map(|u| u.uid);
    let sessions = crate::catalog::list(paths)?;
    let attested = attested_session(paths, pid);
    let (role, via) = match (attested.is_some(), uid) {
        (true, _) => ("agent", "attest"),
        (false, 0) => ("root", "ancestry"),
        (false, u) if Some(u) == agent_uid => ("agent", "none"),
        _ => ("unknown", "none"),
    };
    let session = match role {
        "agent" => attested.clone(),
        "root" => crate::caller_origin::session_of(paths, &sessions, pid).map(|s| s.id.clone()),
        _ => None,
    };
    let lead = role == "root"
        && table(paths)?.is_some_and(|t| {
            t.space_policy
                .values()
                .any(|p| p.lead_session.is_some() && p.lead_session == session)
        });
    Ok(
        json!({"uid":uid,"pid":pid,"process_start":stat.start_time,"role":role,"session":session,
        "via":session.as_ref().map(|_| via),"lead":lead}),
    )
}

/// `capabilities.agent_custody` (contract 1.77.0).
pub fn capability() -> Value {
    json!({"since_contract":"1.77.0","table":TABLE,"registry":AGENT_ACCOUNTS,"account_field":"run_as",
        "launch_fields":["run_as","writable"],"launch_providers":["claude"],
        "commands":["caller","exec","append","lead-rebind","sandbox-exec","account add --run-as","account login"],
        "read_model":"read_as_agent","agent_io":{"caps":{"default":io::DEFAULT_CAP,"transcript":io::TRANSCRIPT_CAP},
            "timeout_s":io::TIMEOUT.as_secs(),"in_session_sandbox":true,"network":false},
        "tagged_state_fields":"confined_only","session_home":"inverted","per_account_allowlist":{"claude":sandbox::CLAUDE_ALLOWLIST,"codex":sandbox::CODEX_ALLOWLIST},
        "login_network":"account_netns","network":"per_session_netns+raw_prerouting",
        "seccomp":{"clone3":"ENOSYS","namespaces":"EPERM","mount_family":"EPERM"},
        "hook_ingest":{"transport":"per_session_pipe","line_max":HOOK_LINE_MAX,"pending_max":HOOK_PENDING_MAX},
        "broker":{"socket":"<runtime>/agent/socket/control.sock","env":"SESSIONSATION_AGENT_SOCKET","fd_passing":true,
            "allowed":["capabilities","version","state --cached","caller","send","exec","append","observe (own)","session (own)","events (own, no wait)","answer (own)"]},
        "lead_rebind":["session","reserve"],"ci_gate":["yaml_workflow","fail_closed_schema","dispatch_tag","tag_boundary","own_head_checkout","no_persisted_credentials","empty_permissions","pinned_actions","hosted_labels","no_caches","no_secret_or_token_expressions","blob_pinned","receipt"],
        "errors":["RUN_AS_UNPREPARED","RUN_AS_MISMATCH","RUN_AS_REQUIRED","RUN_AS_UNSUPPORTED","WRITABLE_REFUSED","SANDBOX_FAILED",
            "TAGGED_HOME_CONFINED","AGENT_IO_TIMEOUT","AGENT_IO_CAP","FORBIDDEN_FOR_ROLE","BROKER_UNREACHABLE","PID_MISMATCH",
            "RUNNER_UNPREPARED","RUNNER_REFUSED","APPEND_UNKNOWN_TARGET","APPEND_REFUSED","CI_RECEIPT_REFUSED","PROVIDER_INSTALL_UNLISTED",
            "ACCOUNT_NAME_COLLISION","LEAD_REBIND_REFUSED"]})
}

/// The agent→LEAD send sanitiser. When this process forwards an agent's `send` and the target
/// is not a tagged (agent) session, the text keeps no escape sequence (CSI/OSC/single, which
/// covers the bracketed-paste markers), no C0 but newline and tab, no DEL or C1, and no line
/// starts with `!` or `/` (shell and slash commands). The sender line is composed by
/// sessionsation from the attested session, never taken from the body.
pub fn sanitize_send(paths: &Paths, request: &mut Value) {
    if attested_session(paths, std::process::id()).is_none() {
        return;
    }
    let target = request["session_id"]
        .as_str()
        .and_then(|s| crate::catalog::find(paths, s).ok());
    let agent_target = target.is_some_and(|s| {
        crate::provider::resolve::confined_of(paths, &s).is_ok_and(|a| a.is_some())
    });
    if let (false, Some(text)) = (agent_target, request["text"].as_str()) {
        request["text"] = json!(sanitize(text));
    }
}
/// Repeated until stable, so the output holds the invariant: no line, after its leading
/// whitespace, starts with `!` or `/`, and no control or escape is left.
pub fn sanitize(text: &str) -> String {
    let mut text = text.to_owned();
    loop {
        let next = sanitize_once(&text);
        if next == text {
            return next;
        }
        text = next;
    }
}
fn sanitize_once(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.next() {
                // CSI (incl. ESC[200~ / ESC[201~): parameters up to a final byte @..~.
                Some('[') => while chars.next().is_some_and(|c| !('@'..='~').contains(&c)) {},
                // OSC / DCS / PM / APC / SOS: up to BEL or ST.
                Some(']' | 'P' | '^' | '_' | 'X') => {
                    while let Some(c) = chars.next() {
                        if c == '\u{7}' || (c == '\u{1b}' && chars.next_if_eq(&'\\').is_some()) {
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\n' | '\u{2028}' | '\u{2029}' => out.push('\n'),
            '\t' => out.push(c),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    let marker = |c: char| c == '!' || c == '/' || c.is_whitespace();
    out.split('\n')
        .map(|l| {
            let body = l.trim_start();
            format!(
                "{}{}",
                &l[..l.len() - body.len()],
                body.trim_start_matches(marker)
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The error line of a refused agent request (the shape of the CLI's error envelope).
pub(crate) fn envelope(e: &anyhow::Error) -> Value {
    let text = format!("{e:#}");
    let code = text
        .split(':')
        .next()
        .filter(|c| !c.is_empty() && c.bytes().all(|b| b.is_ascii_uppercase() || b == b'_'))
        .unwrap_or("INTERNAL_ERROR");
    json!({"api_version":1,"ok":false,"error":{"code":code,"message":text,"retryable":false}})
}

// ------------------------------------------------------------------- LEAD admission

/// Admission of an untagged launch, resume or recovery into a policy Space: only
/// `lead_account` and (resume/recovery) the exact `lead_session`; a fresh launch only by
/// consuming a `lead-rebind --reserve` (journaled). Callers here are root by construction:
/// the agent socket never forwards a launch.
pub fn admit_untagged(
    paths: &Paths,
    space_id: Option<&str>,
    account: &str,
    resume_of: Option<&str>,
    request_id: &str,
) -> Result<()> {
    let Some(mut table) = table(paths)? else {
        return Ok(());
    };
    let Some((label, policy)) = table
        .space_policy
        .iter_mut()
        .find(|(_, p)| Some(p.space_id.as_str()) == space_id)
    else {
        return Ok(());
    };
    ensure!(
        policy.lead_account == account,
        "RUN_AS_REQUIRED: only {} runs untagged in space {label}",
        policy.lead_account
    );
    match resume_of {
        Some(session) => ensure!(
            policy.lead_session.as_deref() == Some(session),
            "RUN_AS_REQUIRED: only the LEAD session resumes untagged in space {label}"
        ),
        None => {
            ensure!(
                policy.reserved
                    && policy
                        .reserved_by
                        .as_deref()
                        .is_none_or(|r| r == request_id),
                "RUN_AS_REQUIRED: a fresh untagged launch in space {label} needs api lead-rebind --reserve"
            );
            policy.reserved_by = Some(request_id.to_owned());
            store_table(paths, &table)?;
        }
    }
    Ok(())
}
/// The launch that consumed a reservation now has its session: it becomes LEAD.
pub fn bind_reserved(paths: &Paths, request_id: &str, session: &str) -> Result<()> {
    let Some(mut table) = table(paths)? else {
        return Ok(());
    };
    for (label, p) in table.space_policy.iter_mut() {
        if p.reserved_by.as_deref() == Some(request_id) {
            (p.reserved, p.reserved_by) = (false, None);
            p.lead_session = Some(session.to_owned());
            journal(
                paths,
                json!({"kind":"lead.rebound","space":label,"session":session,"via":"reserve"}),
            )?;
            return store_table(paths, &table);
        }
    }
    Ok(())
}
/// `api lead-rebind --space LABEL (--session ID | --reserve)` (root only).
/// `session` is the id of a live or stopped catalog session.
pub fn lead_rebind(paths: &Paths, label: &str, session: Option<&str>) -> Result<Value> {
    let session = match session {
        Some(id) => {
            let s = crate::catalog::find(paths, id)?;
            let tagged = crate::provider::resolve::confined_of(paths, &s)?.is_some();
            Some((s.id, format!("{}:{}", s.provider, s.account), tagged))
        }
        None => None,
    };
    let mut table = required(paths)?;
    let policy = table
        .space_policy
        .get_mut(label)
        .with_context(|| format!("LEAD_REBIND_REFUSED: no policy for space {label}"))?;
    let entry = match session {
        Some((id, account, tagged)) => {
            ensure!(
                account == policy.lead_account && !tagged,
                "LEAD_REBIND_REFUSED: the session must be an untagged session on {}",
                policy.lead_account
            );
            policy.lead_session = Some(id.clone());
            json!({"kind":"lead.rebound","space":label,"session":id,"via":"session"})
        }
        None => {
            (policy.reserved, policy.reserved_by) = (true, None);
            json!({"kind":"lead.rebound","space":label,"session":null,"via":"reserve"})
        }
    };
    store_table(paths, &table)?;
    journal(paths, entry.clone())?;
    Ok(entry)
}
fn journal(paths: &Paths, mut entry: Value) -> Result<()> {
    entry["at"] = json!(crate::timing::now());
    let path = paths.root.join("agent").join("journal.jsonl");
    crate::record::append(&path, format!("{entry}\n").as_bytes())
}

// --------------------------------------------------------------------- fd passing

/// A CLOEXEC pipe `(read, write)`; `what` is the refusal if the kernel gives none.
pub(crate) fn pipe(what: &str) -> Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    // SAFETY: pipe2 fills two new descriptors.
    ensure!(
        unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } == 0,
        "{what}"
    );
    // SAFETY: both new and owned here.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}
/// Each `(from, to)` becomes the child's descriptor `to` right before exec.
pub(crate) fn dup_into(command: &mut std::process::Command, pairs: Vec<(RawFd, RawFd)>) {
    use std::os::unix::process::CommandExt as _;
    // SAFETY: dup2 is async-signal-safe; the pairs were moved in, nothing allocates.
    unsafe {
        command.pre_exec(
            move || match pairs.iter().all(|(f, t)| libc::dup2(*f, *t) >= 0) {
                true => Ok(()),
                false => Err(std::io::Error::last_os_error()),
            },
        );
    }
}

/// One `sendmsg` carrying `data` and `fds` (SCM_RIGHTS).
pub(crate) fn send_fds(sock: RawFd, data: &[u8], fds: &[RawFd]) -> std::io::Result<()> {
    let mut iov = libc::iovec {
        iov_base: data.as_ptr() as *mut _,
        iov_len: data.len(),
    };
    let bytes = std::mem::size_of_val(fds);
    // SAFETY: CMSG_SPACE/LEN are pure size computations.
    let mut control = vec![0u8; unsafe { libc::CMSG_SPACE(bytes as u32) } as usize];
    // SAFETY: a zeroed msghdr is valid; fields are set below.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    if !fds.is_empty() {
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = control.len() as _;
        // SAFETY: the control buffer holds exactly one header of CMSG_SPACE(bytes).
        unsafe {
            let c = libc::CMSG_FIRSTHDR(&msg);
            (*c).cmsg_level = libc::SOL_SOCKET;
            (*c).cmsg_type = libc::SCM_RIGHTS;
            (*c).cmsg_len = libc::CMSG_LEN(bytes as u32) as _;
            std::ptr::copy_nonoverlapping(fds.as_ptr(), libc::CMSG_DATA(c).cast(), fds.len());
        }
    }
    // SAFETY: msg points at live buffers for the duration of the call.
    if unsafe { libc::sendmsg(sock, &msg, libc::MSG_NOSIGNAL) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}
/// One `recvmsg`: bytes read into `buf` and at most `max` received descriptors (CLOEXEC).
pub(crate) fn recv_fds(
    sock: RawFd,
    buf: &mut [u8],
    max: usize,
) -> std::io::Result<(usize, Vec<OwnedFd>)> {
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: buf.len(),
    };
    let space = std::mem::size_of::<RawFd>() * max;
    // SAFETY: a pure size computation.
    let mut control = vec![0u8; unsafe { libc::CMSG_SPACE(space as u32) } as usize];
    // SAFETY: a zeroed msghdr is valid; fields are set below.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr().cast();
    msg.msg_controllen = control.len() as _;
    // SAFETY: msg points at live buffers for the duration of the call.
    let n = unsafe { libc::recvmsg(sock, &mut msg, libc::MSG_CMSG_CLOEXEC) };
    if n < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut fds = vec![];
    // SAFETY: walking the control buffer the kernel filled, header by header.
    unsafe {
        let mut c = libc::CMSG_FIRSTHDR(&msg);
        while !c.is_null() {
            if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                let count = ((*c).cmsg_len as usize - libc::CMSG_LEN(0) as usize)
                    / std::mem::size_of::<RawFd>();
                let data = libc::CMSG_DATA(c).cast::<RawFd>();
                for i in 0..count {
                    fds.push(OwnedFd::from_raw_fd(*data.add(i)));
                }
            }
            c = libc::CMSG_NXTHDR(&msg, c);
        }
    }
    Ok((n as usize, fds))
}

/// The entry points that never open a data root: `exec-gate`, `agent-io` (as the agent),
/// `launch-prep` (as the agent, in the sandbox) and the agent CLI's client mode.
pub fn early(args: &[String]) {
    let rest = args.get(2..).unwrap_or_default();
    let code = match args.get(1).map(String::as_str) {
        Some("exec-gate") => exec_gate(rest.strip_prefix(&["--".to_owned()][..]).unwrap_or(rest)),
        Some("agent-io") => match rest {
            [op, path, cap] => report(io::child(op, Path::new(path), cap.parse().unwrap_or(0))),
            _ => 2,
        },
        Some("launch-prep") => report(sandbox::launch_prep(rest)),
        Some("sandbox-attest") => report(sandbox::attest_helper(rest)),
        Some("sandbox-enter") => {
            let plan = std::env::var("SESSIONSATION_SANDBOX_PLAN").unwrap_or_default();
            report(
                serde_json::from_str(&plan)
                    .map_err(anyhow::Error::from)
                    .and_then(|p| sandbox::enter(&p).map(drop)),
            )
        }
        _ => match broker::client(args) {
            Some(code) => code,
            None => return,
        },
    };
    std::process::exit(code)
}
fn report(result: Result<()>) -> i32 {
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("AGENT_IO_FAILED: {e:#}");
            1
        }
    }
}
/// `exec-gate -- PROGRAM ARGS…`: wait for one byte on fd 3 (the parent records this pid
/// first), then exec. EOF without the byte means the parent refused: exit 1.
pub fn exec_gate(argv: &[String]) -> ! {
    use std::os::unix::process::CommandExt as _;
    let mut byte = [0u8; 1];
    // SAFETY: a plain read and close of the inherited gate descriptor.
    let n = unsafe { libc::read(3, byte.as_mut_ptr().cast(), 1) };
    unsafe { libc::close(3) };
    if n != 1 || argv.is_empty() {
        std::process::exit(1);
    }
    let error = std::process::Command::new(&argv[0]).args(&argv[1..]).exec();
    eprintln!("exec-gate: {error}");
    std::process::exit(126)
}
