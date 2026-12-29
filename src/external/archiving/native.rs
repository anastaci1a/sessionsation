//! Archive, restore and delete for native-provider (Claude, Gemini, Antigravity) sessions.
//!
//! The provider owns its config home, so these jobs move only exact-id files of
//! one catalog entry's conversations (its current conversation and every
//! `previous_conversation_ids` lineage member): Claude's
//! `projects/<dir>/<id>.jsonl` transcript, its `projects/<dir>/<id>/` subagent and
//! tool-result sidecar directory, `file-history/<id>/`, `session-env/<id>/` and
//! `todos/<id>-agent-*.json`; Gemini's `.gemini/tmp/<slug>/chats/session-*.jsonl`
//! files whose header names the id. Credentials (`.credentials.json`,
//! `sessions/*.key`, OAuth files) are never read or touched.
//!
//! Archive moves those files into `<root>/archived-sessions/<session>/native/<op>/`
//! (rename, or copy-verify-remove across file systems) and records a `native.json`
//! manifest with each original path and content digest; the provider no longer
//! lists or resumes the conversation. Restore moves them back to the same paths
//! of the same account home. Delete stages the files (and dead
//! `sessions/<pid>.json` registry entries naming the conversation) under
//! `<root>/deletions/native-<op>/` with a `plan.json` journal, removes the
//! catalog entry and its merged aliases, then removes the staged files.
use super::*;
use crate::agent::ConfinedHome;
use crate::provider::{
    ProviderId, antigravity, claude, gemini, native,
    ops::{self, ArchiveLayout},
};
use std::collections::BTreeSet;
use std::os::unix::fs::DirBuilderExt;

/// One moved path: a regular file or a directory tree without symlinks.
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Entry {
    original: PathBuf,
    /// Relative to the operation's bundle directory.
    stored: String,
    dir: bool,
    bytes: u64,
    digest: String,
}
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Manifest {
    version: u32,
    session: Session,
    provider: String,
    home: PathBuf,
    /// archiving | archived | restoring | restored | deleted
    state: String,
    archived_at: i64,
    bundle: String,
    conversation_ids: Vec<String>,
    entries: Vec<Entry>,
    /// Contract 1.63.0: the session never had a conversation (no history file): the archive
    /// only hides the catalog entry, and restore only shows it again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    nothing_to_archive: bool,
    /// Contract 1.81.12: a sandboxed session's entries, relative to its own home, held in the
    /// one `confined.pack` blob (the single entry); `Some([])`: its home was checked, none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    confined: Option<Vec<String>>,
    /// Contract 1.81.15: the entries held in `state.pack` (a sweep's; later archives use `confined`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kept: Option<Vec<String>>,
    /// Contract 1.81.15: the home holds no KEEP or regenerable entry any more.
    #[serde(default)]
    swept: bool,
    /// Contract 1.81.15: entry names of the home on no list, left in place.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    unlisted: Vec<String>,
}
const MANIFEST: &str = "native.json";
const CONFINED_BLOB: &str = "confined.pack";
const STATE_BLOB: &str = "state.pack";
impl Manifest {
    fn new(session: Session, p: ProviderId, home: PathBuf, state: &str, o: &Operation) -> Self {
        Self {
            version: 1,
            conversation_ids: conversations(&session),
            session,
            provider: p.as_str().into(),
            home,
            state: state.into(),
            archived_at: daemon::now(),
            bundle: o.id.clone(),
            entries: vec![],
            nothing_to_archive: false,
            confined: None,
            kept: None,
            swept: false,
            unlisted: vec![],
        }
    }
}

fn manifest_path(paths: &Paths, id: &str) -> Result<PathBuf> {
    Ok(slot(paths, id)?.join(MANIFEST))
}
pub(super) fn load(paths: &Paths, id: &str) -> Result<Option<Manifest>> {
    let p = manifest_path(paths, id)?;
    match fs::read(&p) {
        Ok(bytes) => {
            let m: Manifest = serde_json::from_slice(&bytes)?;
            ensure!(m.version == 1 && m.session.id == id, "INVALID_ARCHIVE");
            uuid::Uuid::parse_str(&m.bundle)?;
            Ok(Some(m))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}
fn save(paths: &Paths, m: &Manifest) -> Result<()> {
    crate::record::store(&manifest_path(paths, &m.session.id)?, m)
}
pub(super) fn is_archived(paths: &Paths, id: &str) -> Result<bool> {
    Ok(load(paths, id)?.is_some_and(|m| archived_state(&m.state)))
}
fn archived_state(state: &str) -> bool {
    matches!(state, "archiving" | "archived" | "restoring")
}
fn all(paths: &Paths) -> Result<Vec<Manifest>> {
    let mut out = vec![];
    for e in fs::read_dir(root(paths)?)? {
        let e = e?;
        let Some(id) = e.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if uuid::Uuid::parse_str(&id).is_ok() && e.path().join(MANIFEST).is_file() {
            out.extend(load(paths, &id)?);
        }
    }
    Ok(out)
}
pub(super) fn metadata(paths: &Paths) -> Result<std::collections::BTreeMap<String, Value>> {
    Ok(all(paths)?
        .into_iter()
        .map(|m| {
            (
                m.session.id.clone(),
                json!({"kind":"managed","state":m.state,"archived":archived_state(&m.state),"archived_at":m.archived_at,"source":"managed_manifest","storage":"moved_native_files"}),
            )
        })
        .collect())
}
pub(super) fn list(paths: &Paths) -> Result<Vec<Value>> {
    let catalog = crate::catalog::list(paths)?;
    Ok(all(paths)?
        .into_iter()
        .filter(|m| archived_state(&m.state))
        .map(|m| {
            let session = catalog.iter().find(|s| s.id == m.session.id).unwrap_or(&m.session);
            json!({"id":session.id,"name":session.name,"provider":session.provider,"conversation_id":session.conversation_id,
                "previous_conversation_ids":session.previous_conversation_ids,
                "account_id":format!("{}:{}",session.provider,session.account),"generation":session.generation(),"availability":"archived",
                "state":if m.state == "archived" {"archived"} else {"prepared"},"archived_at":m.archived_at,"conversation_created_at":null,
                "history_file_bytes":m.entries.iter().map(|e|e.bytes).sum::<u64>(),"compressed_bytes":null,"compression":"none",
                "storage":"moved_native_files","capabilities":{"restore":true,"delete":true}})
        })
        .collect())
}

/// Every conversation of one entry, oldest first.
fn conversations(s: &Session) -> Vec<String> {
    let mut ids = s.previous_conversation_ids.clone();
    ids.push(s.conversation_id.clone());
    ids
}
fn home_of(paths: &Paths, provider: ProviderId, account: &str) -> Result<PathBuf> {
    Ok(native::account(paths, provider, account)?.home)
}

/// Why this conversation may not be archived, restored or deleted now: a live
/// provider process names it, or a Sessionsation-hosted worker owns it.
fn activity(
    paths: &Paths,
    provider: ProviderId,
    home: Option<&Path>,
    ids: &[String],
) -> Result<Option<String>> {
    if ops::facts(provider).hosted_sessions {
        for id in ids {
            if claude::hosted::live(paths, id) {
                return Ok(Some(format!(
                    "SESSION_HOSTED: a Sessionsation-hosted worker runs conversation {id}; stop it first"
                )));
            }
        }
    }
    // 1.80.3: a session sandbox runs it (an unreadable `attest.json` is SESSION_STATE_UNKNOWN).
    for a in crate::agent::attested_all(paths)? {
        let s = a.session.filter(|_| a.kind == crate::agent::SESSION_KIND);
        let s = s.and_then(|id| crate::catalog::find(paths, &id).ok());
        if s.is_some_and(|s| ids.contains(&s.conversation_id)) {
            return Ok(Some(format!(
                "SESSION_RUNNING: sandbox {} runs it; end it first",
                a.pid
            )));
        }
    }
    if let Some(home) = home {
        let live = native::live_sessions(provider, home).map_err(|e| {
            anyhow::anyhow!("SESSION_STATE_UNKNOWN: live process probe failed: {e}")
        })?;
        if let Some(l) = live.iter().find(|l| ids.contains(&l.session_id)) {
            return Ok(Some(format!(
                "SESSION_RUNNING: {} process {} runs conversation {}; end it first",
                native::title(provider),
                l.pid,
                l.session_id
            )));
        }
        if ops::facts(provider).archive == ArchiveLayout::AgyIndex {
            // Headless (-p) runs are not live sessions but still hold the conversation.
            for id in ids {
                if let Some(pid) = antigravity::conversation_in_use(home, id) {
                    return Ok(Some(format!(
                        "SESSION_RUNNING: Antigravity process {pid} runs conversation {id}; end it first"
                    )));
                }
            }
        }
    }
    Ok(None)
}
fn ensure_quiet(
    paths: &Paths,
    provider: ProviderId,
    home: Option<&Path>,
    ids: &[String],
) -> Result<()> {
    if let Some(reason) = activity(paths, provider, home, ids)? {
        bail!(reason);
    }
    Ok(())
}

/// Sessions-row capability projection (state and details).
pub fn apply_session(
    paths: &Paths,
    provider: ProviderId,
    value: &mut Value,
    home: Option<&Path>,
    archive: Option<&Value>,
) {
    if let Some(a) = archive.filter(|a| a["archived"] == true) {
        value["archive"] = a.clone();
        value["archived"] = json!(true);
        value["availability"] = json!("archived");
        value["resume_block_reason"] = json!("archived");
        if let Some(caps) = value["capabilities"].as_object_mut() {
            for v in caps.values_mut() {
                *v = json!(false);
            }
        }
        value["capabilities"]["restore"] = json!(true);
        value["capabilities"]["delete"] = json!(true);
        value["capability_reasons"]["archive"] = json!("SESSION_ALREADY_ARCHIVED");
        value["capability_reasons"]["resume"] = json!("SESSION_ARCHIVED: restore it first");
        value["capability_reasons"]["restore"] = Value::Null;
        value["capability_reasons"]["delete"] = Value::Null;
        for k in ["submit", "queue", "steer"] {
            value["capability_reasons"][k] = json!("SESSION_ARCHIVED: restore it first");
        }
        if value["input_delivery"].is_object() {
            value["input_delivery"]["semantics"] = Value::Null;
        }
        return;
    }
    let ids: Vec<String> = value["previous_conversation_ids"]
        .as_array()
        .into_iter()
        .flatten()
        .chain(std::iter::once(&value["conversation_id"]))
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();
    let availability = value["availability"]
        .as_str()
        .unwrap_or("unknown")
        .to_owned();
    let hosted = value["hosted"].is_object()
        && !matches!(
            value["hosted"]["state"].as_str(),
            Some("stopped" | "failed")
        );
    // Archive and delete are refused for the same reason.
    let reason: Option<String> = if value["resume_block_reason"] == "account_deleted"
        || home.is_none()
    {
        Some("ACCOUNT_DELETED: the account home is gone; its history is not managed here".into())
    } else if hosted {
        let r =
            "SESSION_HOSTED: a Sessionsation-hosted worker runs this conversation; stop it first";
        Some(r.into())
    } else if availability == "running" {
        Some("SESSION_RUNNING: the provider process runs this conversation; end it first".into())
    } else if availability == "unknown" {
        Some("SESSION_STATE_UNKNOWN: the live process probe failed".into())
    } else {
        activity(paths, provider, None, &ids[..ids.len().saturating_sub(1)])
            .unwrap_or_else(|e| Some(e.to_string()))
    };
    value["capabilities"]["archive"] = json!(reason.is_none());
    value["capabilities"]["delete"] = json!(reason.is_none());
    value["capabilities"]["restore"] = json!(false);
    value["capability_reasons"]["archive"] = json!(reason);
    value["capability_reasons"]["delete"] = json!(reason);
    value["capability_reasons"]["restore"] = json!("SESSION_NOT_ARCHIVED");
}

/// Settled archive state of a native session: `Some(true)` archived, `Some(false)` active,
/// `None` while an archive or restore is in progress.
pub(super) fn settled(paths: &Paths, s: &Session) -> Result<Option<bool>> {
    Ok(match load(paths, &s.id)?.map(|m| m.state) {
        None => Some(false),
        Some(m) if m == "restored" => Some(false),
        Some(m) if m == "archived" => Some(true),
        Some(_) => None,
    })
}

/// Admission checks before a job is journaled (rechecked by the worker).
pub(super) fn admit(paths: &Paths, kind: Kind, s: &Session) -> Result<()> {
    let provider = native::of(&s.provider).context(ops::UNSUPPORTED)?;
    let archived = load(paths, &s.id)?.is_some_and(|m| archived_state(&m.state));
    match kind {
        Kind::Archive => ensure!(!archived, "SESSION_ALREADY_ARCHIVED"),
        Kind::Restore => ensure!(archived, "SESSION_NOT_ARCHIVED"),
        Kind::Delete => {}
    }
    let home = match home_of(paths, provider, &s.account) {
        Ok(home) => Some(home),
        Err(_) if archived && kind == Kind::Delete => None,
        Err(e) => return Err(e),
    };
    ensure_quiet(paths, provider, home.as_deref(), &conversations(s))
}

// ------------------------------------------------------------ file handling

pub(crate) fn reject_symlink(p: &Path) -> Result<fs::Metadata> {
    let m = fs::symlink_metadata(p)?;
    ensure!(
        !m.file_type().is_symlink(),
        "HISTORY_SYMLINK: {} is a symlink; nothing was moved",
        p.display()
    );
    ensure!(
        m.is_file() || m.is_dir(),
        "HISTORY_NOT_REGULAR: {}",
        p.display()
    );
    Ok(m)
}
/// (bytes, digest) of a regular file or a symlink-free directory tree.
pub(crate) fn tree_digest(p: &Path) -> Result<(u64, String)> {
    let m = reject_symlink(p)?;
    if m.is_file() {
        return Ok((m.len(), digest(p)?));
    }
    let mut hash = Sha256::new();
    let mut bytes = 0;
    let mut children: Vec<_> = fs::read_dir(p)?.collect::<std::io::Result<Vec<_>>>()?;
    children.sort_by_key(|e| e.file_name());
    for c in children {
        let (n, d) = tree_digest(&c.path())?;
        bytes += n;
        hash.update(c.file_name().as_bytes());
        hash.update([0]);
        hash.update(d.as_bytes());
        hash.update([u8::from(c.file_type()?.is_dir())]);
    }
    Ok((bytes, format!("{:x}", hash.finalize())))
}
/// Snapshot for group `gid` (dirs 0750, files 0640): links and special files skipped, `left` bytes at most.
pub(crate) struct Share {
    pub gid: u32,
    pub left: u64,
}
pub(crate) fn copy_tree(src: &Path, dst: &Path, mut share: Option<&mut Share>) -> Result<()> {
    let m = match share {
        Some(_) => fs::symlink_metadata(src)?,
        None => reject_symlink(src)?,
    };
    if m.is_dir() {
        std::fs::DirBuilder::new().mode(0o700).create(dst)?;
        for c in fs::read_dir(src)? {
            let c = c?;
            copy_tree(&c.path(), &dst.join(c.file_name()), share.as_deref_mut())?;
        }
        return share.map_or(Ok(()), |s| crate::agent::grant(dst, s.gid, 0o750));
    }
    if let Some(s) = share.as_deref_mut() {
        if !m.is_file() || m.len() > s.left {
            if m.is_file() && std::mem::take(&mut s.left) != 0 {
                eprintln!("config snapshot over its size cap");
            }
            return Ok(());
        }
        s.left -= m.len();
    }
    let mut input = crate::layout::open_nofollow(src)?;
    let mut out = crate::layout::create_private(dst)?;
    std::io::copy(&mut input, &mut out)?;
    out.sync_all()?;
    share.map_or(Ok(()), |s| crate::agent::grant(dst, s.gid, 0o640))
}
pub(crate) fn remove_tree(p: &Path) -> Result<()> {
    if reject_symlink(p)?.is_dir() {
        tree_digest(p)?; // refuses any nested symlink before removing
        fs::remove_dir_all(p)?;
    } else {
        fs::remove_file(p)?;
    }
    Ok(())
}
/// Create missing ancestors (0700) without re-permissioning existing ones.
pub(crate) fn ensure_parent(p: &Path) -> Result<()> {
    let parent = p.parent().context("INVALID_HISTORY_PATH")?;
    if !parent.exists() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    // The only symlinked parent ever accepted is an account-home link to the
    // shared Claude store (`file-history`, `todos`, `session-env`, `projects`).
    ensure!(
        !fs::symlink_metadata(parent)?.file_type().is_symlink()
            || crate::shared_state::trusted_link(parent),
        "HISTORY_SYMLINK: {}",
        parent.display()
    );
    Ok(())
}
/// Move one verified entry; the destination must not exist. Across file systems
/// the copy is verified before the source is removed.
fn move_entry(src: &Path, dst: &Path, expected: &str) -> Result<()> {
    ensure!(
        fs::symlink_metadata(dst).is_err(),
        "RESTORE_CONFLICT: {} already exists",
        dst.display()
    );
    ensure!(tree_digest(src)?.1 == expected, "HISTORY_CHANGED");
    ensure_parent(dst)?;
    match fs::rename(src, dst) {
        Ok(()) => {}
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
            copy_tree(src, dst, None)?;
            ensure!(tree_digest(dst)?.1 == expected, "HISTORY_COPY_MISMATCH");
            remove_tree(src)?;
        }
        Err(e) => return Err(e.into()),
    }
    ensure!(tree_digest(dst)?.1 == expected, "HISTORY_CHANGED");
    Ok(())
}

/// Exact-id native files of these conversations in one account home.
pub(crate) fn collect(provider: ProviderId, home: &Path, ids: &[String]) -> Result<Vec<PathBuf>> {
    let mut out = BTreeSet::new();
    let mut add = |p: PathBuf| -> Result<()> {
        if fs::symlink_metadata(&p).is_ok() {
            reject_symlink(&p)?;
            out.insert(p);
        }
        Ok(())
    };
    for id in ids {
        uuid::Uuid::parse_str(id)?;
        match ops::facts(provider).archive {
            ArchiveLayout::GeminiChats => {
                for p in gemini::chat_paths(home, id) {
                    add(p)?;
                }
            }
            ArchiveLayout::AgyIndex => {
                for p in antigravity::conversation_files(home, id) {
                    add(p)?;
                }
            }
            _ => {
                if let Ok(dirs) = fs::read_dir(home.join("projects")) {
                    for d in dirs.flatten() {
                        if !d.file_type().is_ok_and(|t| t.is_dir()) {
                            continue;
                        }
                        add(d.path().join(format!("{id}.jsonl")))?;
                        add(d.path().join(id))?;
                    }
                }
                add(home.join("file-history").join(id))?;
                add(home.join("session-env").join(id))?;
                if let Ok(todos) = fs::read_dir(home.join("todos")) {
                    let prefix = format!("{id}-agent-");
                    for t in todos.flatten() {
                        let name = t.file_name();
                        let name = name.to_string_lossy();
                        if name.starts_with(&prefix) && name.ends_with(".json") {
                            add(t.path())?;
                        }
                    }
                }
            }
        }
    }
    // Every path must stay inside the account home.
    for p in &out {
        // raw-path: every path was built from `home` above (one spelling)
        ensure!(p.starts_with(home), "INVALID_HISTORY_PATH");
    }
    Ok(out.into_iter().collect())
}
/// (dir, bytes, digest) of a collected path that no writer holds open.
pub(crate) fn snapshot(p: &Path) -> Result<(bool, u64, String)> {
    not_open(p)?;
    let (bytes, digest) = tree_digest(p)?;
    Ok((fs::symlink_metadata(p)?.is_dir(), bytes, digest))
}
pub(crate) fn not_open(p: &Path) -> Result<()> {
    let open = if fs::symlink_metadata(p)?.is_dir() {
        false
    } else {
        rollout_still_open(p)?
    };
    ensure!(
        !open,
        "HISTORY_IN_USE: {} has a writer; end it first",
        p.display()
    );
    Ok(())
}
fn bundle_dir(paths: &Paths, m: &Manifest) -> Result<PathBuf> {
    prepared_dir(slot(paths, &m.session.id)?.join("native").join(&m.bundle))
}

// ------------------------------------------------- sandboxed sessions' homes

/// Contract 1.81.12: a sandboxed session's own home (`CLAUDE_CONFIG_DIR`), where its files live
/// and where root never opens a path in process: every access below is an agent-io op.
fn confined_of(paths: &Paths, s: &Session) -> Result<Option<ConfinedHome>> {
    let confined = crate::agent::sandboxed(paths, s);
    confined
        .then(|| crate::provider::resolve::session_home(paths, &s.id))
        .transpose()
}
/// The exact-id entries `collect` finds for Claude, as the agent lists them in the session home.
fn confined_entries(c: &ConfinedHome, ids: &[String]) -> Result<Vec<String>> {
    let needles: Vec<&str> = ids.iter().map(String::as_str).collect();
    let mut out = BTreeSet::new();
    for (dir, depth) in [
        ("projects", 2),
        ("file-history", 1),
        ("session-env", 1),
        ("todos", 1),
    ] {
        for rel in c.list(dir, depth, &needles)? {
            let parts: Vec<&str> = rel.split('/').collect();
            let exact = ids.iter().any(|id| match parts[..] {
                ["projects", _, n] => n == id || n == format!("{id}.jsonl"),
                ["todos", n] => n.starts_with(&format!("{id}-agent-")) && n.ends_with(".json"),
                ["file-history" | "session-env", n] => n == id,
                _ => false,
            });
            if exact {
                out.insert(rel);
            }
        }
    }
    Ok(out.into_iter().collect())
}
fn has_transcript(rels: &[String], conversation: &str) -> bool {
    let name = format!("/{conversation}.jsonl");
    rels.iter()
        .any(|r| r.starts_with("projects/") && r.ends_with(&name))
}
/// Contract 1.81.15: KEEP is packed with the archive and restored; REGENERABLE and the
/// `.sessionsation/.tmp*` temps are removed once the pack verifies, then the PRUNE directories
/// (and `projects/<p>`) if empty. Every unlisted entry (`sessions/`, the credentials link,
/// settings, the allowlist mount points, anything else) stays; its name is recorded.
const KEEP: &str = "history.jsonl .claude.json .sessionsation/model";
const REGENERABLE: &str = "cache backups shell-snapshots telemetry .npm .cache/claude-cli-nodejs \
    .local/share/applications/claude-code-url-handler.desktop .last-cleanup \
    .sessionsation/usage.json .sessionsation/usage-cycles.json .sessionsation/usage.lock";
const PRUNE: &str = "projects session-env file-history todos .cache .local/share/applications \
    .local/share .local";
fn names(list: &'static str) -> impl Iterator<Item = String> {
    list.split_whitespace().map(String::from)
}
/// `sessions/` and the allowlist's mount points: never removed, not even by delete.
fn mounted(name: &str) -> bool {
    let allow = crate::agent::sandbox::CLAUDE_ALLOWLIST;
    name == "sessions" || allow.iter().any(|n| n.trim_end_matches('/') == name)
}

/// The KEEP entries the home holds, and its entry names on no list.
fn survey(c: &ConfinedHome) -> Result<(Vec<String>, Vec<String>)> {
    let found = [c.list("", 1, &[])?, c.list(".sessionsation", 1, &[])?].concat();
    let on = |n: &str, l| names(l).any(|p| p == n || p.starts_with(&format!("{n}/")));
    let listed = |n: &str| {
        [KEEP, REGENERABLE, PRUNE].into_iter().any(|l| on(n, l))
            || mounted(n)
            || n.starts_with(".sessionsation/.tmp")
    };
    let (keep, rest): (Vec<_>, Vec<_>) = found
        .into_iter()
        .partition(|n| names(KEEP).any(|k| k == *n));
    Ok((keep, rest.into_iter().filter(|n| !listed(n)).collect()))
}
/// Pack `blob` (name, entries) into the bundle as one stored entry (sha256 of the stream).
fn stash(c: &ConfinedHome, m: &mut Manifest, blob: (&str, &[String]), dir: &Path) -> Result<()> {
    let (name, rels) = blob;
    if rels.is_empty() {
        return Ok(());
    }
    let stream = c.pack(rels)?;
    let path = dir.join(name);
    let _ = fs::remove_file(&path); // the stale blob of an interrupted try (our own bundle)
    let mut file = crate::layout::create_private(&path)?;
    std::io::Write::write_all(&mut file, &stream)?;
    file.sync_all()?;
    let (bytes, digest) = sha256_of(&stream[..])?;
    let (original, stored) = (m.home.join(name), name.into());
    m.entries.push(Entry {
        original,
        stored,
        dir: false,
        bytes,
        digest,
    });
    Ok(())
}
/// Once the saved blobs verify, remove the stored and regenerable entries, then empty directories.
fn release(c: &ConfinedHome, m: &Manifest, dir: &Path) -> Result<()> {
    for e in &m.entries {
        let ok = digest(&dir.join(&e.stored))? == e.digest;
        ensure!(ok, "HISTORY_COPY_MISMATCH");
    }
    let stored = m.confined.iter().chain(&m.kept).flatten().cloned();
    let mut gone: Vec<String> = stored.chain(names(REGENERABLE)).collect();
    gone.extend(c.list(".sessionsation", 1, &[".tmp"])?);
    c.remove(&gone)?;
    let mut empty: Vec<String> = vec![];
    for d in c.list("projects", 1, &[])?.into_iter().chain(names(PRUNE)) {
        // A listing that fails (a file, say) is not empty.
        let none = c
            .list(&d, 1, &[])
            .is_ok_and(|l| l.iter().all(|x| empty.contains(x)));
        if none {
            empty.push(d);
        }
    }
    c.remove(&empty)
}
/// `p` with the entry prefix `from` replaced by `to`.
fn rebase(p: &str, from: &str, to: &str) -> Option<String> {
    let rest = p.strip_prefix(from)?;
    (rest.is_empty() || rest.starts_with('/')).then(|| format!("{to}{rest}"))
}

/// Contract 1.81.15 (sweep): per call, one archived manifest not `swept` (an archive of 1.81.12-14)
/// gets its KEEP entries packed into `state.pack` (`kept` saved first), the blob verified, then
/// the KEEP and regenerable entries removed and `swept` saved; a crash resumes from the saved
/// state. The operator's `sweep` file beside the slots names a session id or `all`; absent, no
/// record runs.
pub(super) fn sweep(paths: &Paths) -> Result<()> {
    // A manifest that fails waits for the next supervisor start; the rest of the queue goes on.
    static FAILED: std::sync::Mutex<BTreeSet<String>> = std::sync::Mutex::new(BTreeSet::new());
    let go = fs::read_to_string(root(paths)?.join("sweep")).unwrap_or_default();
    let due = |m: &Manifest| {
        m.state == "archived"
            && !m.swept
            && native::of(&m.provider)
                .is_some_and(|p| ops::facts(p).archive == ArchiveLayout::ClaudeProjects)
    };
    for listed in all(paths)? {
        let id = &listed.session.id;
        if !due(&listed)
            || ![id.as_str(), "all"].contains(&go.trim())
            || !crate::agent::sandboxed(paths, &listed.session)
            || FAILED.lock().is_ok_and(|f| f.contains(id))
        {
            continue;
        }
        match sweep_one(paths, id, due) {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(e) => {
                FAILED.lock().map(|mut f| f.insert(id.clone())).ok();
                return Err(e.context(format!("{id}: skipped until the supervisor restarts")));
            }
        }
    }
    Ok(())
}
/// One manifest of [`sweep`] under its account lock; true when it did agent work.
fn sweep_one(paths: &Paths, id: &str, due: impl Fn(&Manifest) -> bool) -> Result<bool> {
    let Some(m) = load(paths, id)? else {
        return Ok(false);
    };
    let provider = native::of(&m.provider).context(ops::UNSUPPORTED)?;
    let Ok(_lock) = crate::accounts::operation_lock(paths, provider, &m.session.account) else {
        return Ok(false); // a worker or launch of the account runs; the next tick
    };
    let mut m = load(paths, id)?.filter(due).context("INVALID_ARCHIVE")?;
    let home = home_of(paths, provider, &m.session.account)?;
    if ensure_quiet(paths, provider, Some(&home), &m.conversation_ids).is_err() {
        return Ok(false);
    }
    let c = crate::provider::resolve::session_home(paths, id)?;
    let dir = bundle_dir(paths, &m)?;
    if m.kept.is_none() {
        let (keep, unlisted) = survey(&c)?;
        stash(&c, &mut m, (STATE_BLOB, &keep), &dir)?;
        (m.kept, m.unlisted) = (Some(keep), unlisted);
        save(paths, &m)?;
    }
    release(&c, &m, &dir)?;
    m.swept = true;
    save(paths, &m)?;
    Ok(true)
}

// ------------------------------------------------------------------- jobs

pub(super) async fn run(paths: &Paths, o: &mut Operation) -> Result<()> {
    let provider = native::of(&o.session.provider).context(ops::UNSUPPORTED)?;
    let _account = super::account_lock(paths, o, provider, &o.session.account.clone()).await?;
    match o.kind {
        Kind::Archive => archive(paths, provider, o),
        Kind::Restore => restore(paths, provider, o),
        Kind::Delete => delete(paths, provider, o),
    }
}

fn archive(paths: &Paths, provider: ProviderId, o: &mut Operation) -> Result<()> {
    let s = crate::catalog::resolve(paths, &o.session.id, &o.expected_generation)?;
    ensure!(
        load(paths, &s.id)?.is_none_or(|m| !archived_state(&m.state)),
        "SESSION_ALREADY_ARCHIVED"
    );
    let home = home_of(paths, provider, &s.account)?;
    let ids = conversations(&s);
    phase(
        paths,
        o,
        "checking_history",
        "Checking that no process or hosted worker runs this conversation.",
    )?;
    ensure_quiet(paths, provider, Some(&home), &ids)?;
    // Contract 1.81.12: a sandboxed session's files are in its own home, found as the agent.
    let confined = confined_of(paths, &s)?;
    let (files, rels) = match &confined {
        Some(c) => (vec![], confined_entries(c, &ids)?),
        None => (collect(provider, &home, &ids)?, vec![]),
    };
    let surveyed = confined.as_ref().map(survey).transpose()?;
    // Contract 1.63.0: a session that never had a conversation has nothing to move; it is
    // archived (hidden) all the same. Files without the transcript stay refused, except
    // for Claude (1.66.2): a session stopped before its first turn has side files
    // (`session-env`) but no transcript; those are moved and restored like any entry.
    let transcript = confined.as_ref().map_or_else(
        || native::find_transcript(provider, &home, &s.conversation_id).is_some(),
        |_| has_transcript(&rels, &s.conversation_id),
    );
    let side_files_only = ops::facts(provider).archive == ArchiveLayout::ClaudeProjects;
    let nothing = !transcript && (files.is_empty() && rels.is_empty() || side_files_only);
    ensure!(transcript || nothing, "HISTORY_NOT_FOUND");
    let mut m = Manifest::new(s.clone(), provider, home.clone(), "archiving", o);
    m.nothing_to_archive = nothing;
    m.swept = true;
    if let Some((keep, unlisted)) = surveyed {
        m.confined = Some(rels.into_iter().chain(keep).collect());
        m.unlisted = unlisted;
    }
    for (i, p) in files.iter().enumerate() {
        let (dir, bytes, digest) = snapshot(p)?;
        let (original, stored) = (p.clone(), i.to_string());
        m.entries.push(Entry {
            original,
            stored,
            dir,
            bytes,
            digest,
        });
    }
    let dir = bundle_dir(paths, &m)?;
    if let Some(c) = &confined {
        let rels = m.confined.clone().unwrap_or_default();
        stash(c, &mut m, (CONFINED_BLOB, &rels), &dir)?;
    }
    // The manifest names both locations before anything moves.
    save(paths, &m)?;
    phase(
        paths,
        o,
        "moving_history",
        "Moving the conversation's files into sessionsation-managed Archived Sessions.",
    )?;
    ensure_quiet(paths, provider, Some(&home), &ids)?;
    if ops::facts(provider).archive == ArchiveLayout::AgyIndex && !m.nothing_to_archive {
        detach_agy_rows(&home, &dir, &ids)?;
    }
    if let Some(c) = &confined {
        release(c, &m, &dir)?;
    }
    for e in m.entries.iter().filter(|_| confined.is_none()) {
        not_open(&e.original)?;
        move_entry(&e.original, &dir.join(&e.stored), &e.digest)?;
    }
    m.state = "archived".into();
    m.session = crate::catalog::invalidate(paths, &s.id, &o.expected_generation)?;
    save(paths, &m)?;
    if m.nothing_to_archive {
        o.nothing_to_archive = true;
        return phase(
            paths,
            o,
            "complete",
            "Nothing to archive: the session never had a conversation (no history file). The entry is hidden like an archived session; restore shows it again.",
        );
    }
    phase(
        paths,
        o,
        "complete",
        "Conversation files moved to Archived Sessions; the provider no longer lists or resumes it. Restore moves them back unchanged.",
    )
}

fn restore(paths: &Paths, provider: ProviderId, o: &mut Operation) -> Result<()> {
    let mut m = load(paths, &o.session.id)?.context("SESSION_NOT_ARCHIVED")?;
    ensure!(archived_state(&m.state), "SESSION_NOT_ARCHIVED");
    let s = crate::catalog::resolve(paths, &o.session.id, &o.expected_generation)?;
    let home = home_of(paths, provider, &s.account)?;
    ensure!(
        crate::layout::same_home(&home, &m.home),
        "ACCOUNT_HOME_CHANGED: the account home differs from the archived original; nothing was restored"
    );
    phase(
        paths,
        o,
        "checking_history",
        "Checking original locations and that no process runs this conversation.",
    )?;
    ensure_quiet(paths, provider, Some(&home), &m.conversation_ids)?;
    let dir = bundle_dir(paths, &m)?;
    // Contract 1.54.0: re-key at restore. The manifest is read through the root
    // alias, and a Claude entry under the project key of the archived directory
    // is restored under the key of the session's current directory.
    let targets: Vec<PathBuf> = m
        .entries
        .iter()
        .map(|e| restore_target(&m, &s, &home, &e.original))
        .collect::<Result<_>>()?;
    // Contract 1.81.12: a sandboxed session's entries are stored blobs (`confined.pack`, 1.81.15:
    // `state.pack`) unpacked into its own home, re-keyed like `targets` (old path, current path).
    let (held, kept) = (m.confined.clone(), m.kept.clone());
    let confined = (held.iter().chain(&kept).any(|r| !r.is_empty()))
        .then(|| crate::provider::resolve::session_home(paths, &s.id))
        .transpose()?;
    let blobs: Vec<(Entry, Vec<(String, String)>)> = m
        .entries
        .iter()
        .filter(|_| confined.is_some())
        .map(|e| {
            let rels = if e.stored == STATE_BLOB { &kept } else { &held };
            let moves = rels.iter().flatten().map(|rel| {
                let t = restore_target(&m, &s, &home, &m.home.join(rel))?;
                // raw-path: `t` is `home` or `m.home` joined with the entry path (restore_target)
                let now = t.strip_prefix(&home).or_else(|_| t.strip_prefix(&m.home))?;
                Ok((rel.clone(), now.to_string_lossy().into_owned()))
            });
            Ok((e.clone(), moves.collect::<Result<_>>()?))
        })
        .collect::<Result<_>>()?;
    for (e, _) in &blobs {
        // Blob gone: the unpack completed before a crash (the blob goes last).
        let blob = dir.join(&e.stored);
        let kept = fs::symlink_metadata(&blob).is_ok();
        ensure!(
            if kept {
                digest(&blob)? == e.digest
            } else {
                m.state == "restoring"
            },
            "ARCHIVE_CORRUPT: {} is missing or changed",
            e.stored
        );
    }
    for (e, target) in m
        .entries
        .iter()
        .zip(&targets)
        .filter(|_| confined.is_none())
    {
        ensure!(
            crate::alias::starts_with(&e.original, &m.home),
            "INVALID_HISTORY_PATH"
        );
        ensure!(
            Path::new(&e.stored).components().count() == 1,
            "INVALID_ARCHIVE_BLOB"
        );
        let stored = dir.join(&e.stored);
        let original = fs::symlink_metadata(target).is_ok();
        let kept = fs::symlink_metadata(&stored).is_ok();
        match (original, kept) {
            // Interrupted archive/restore: this entry is already in place.
            (true, false) => ensure!(tree_digest(target)?.1 == e.digest, "RESTORE_CONFLICT"),
            (true, true) => bail!("RESTORE_CONFLICT: {} exists again", target.display()),
            (false, true) => ensure!(tree_digest(&stored)?.1 == e.digest, "ARCHIVE_CHANGED"),
            (false, false) => bail!("ARCHIVE_CORRUPT: {} is missing", e.stored),
        }
    }
    m.state = "restoring".into();
    save(paths, &m)?;
    phase(
        paths,
        o,
        "restoring_history",
        "Moving the conversation's files back to their original account-home paths.",
    )?;
    for (e, target) in m
        .entries
        .iter()
        .zip(&targets)
        .filter(|_| confined.is_none())
    {
        let stored = dir.join(&e.stored);
        if fs::symlink_metadata(&stored).is_ok() {
            move_entry(&stored, target, &e.digest)?;
        }
    }
    for (e, moves) in &blobs {
        let c = confined.as_ref().context("INVALID_ARCHIVE")?;
        let blob = dir.join(&e.stored);
        if fs::symlink_metadata(&blob).is_ok() {
            let bytes = crate::layout::read_capped(&blob, crate::agent::io::BULK_CAP + 1)?;
            ensure!(sha256_of(&bytes[..])?.1 == e.digest, "ARCHIVE_CHANGED");
            let rekey = |p: &str| {
                let hit = moves.iter().find_map(|(from, to)| rebase(p, from, to));
                hit.context("INVALID_ARCHIVE_BLOB")
            };
            let stream = crate::agent::io::rewrite(&bytes, rekey)?;
            let now: Vec<String> = moves.iter().map(|(_, to)| to.clone()).collect();
            // A crash after the unpack left the entries in place: identical is done, else a conflict.
            match c.pack(&now) {
                Ok(have) if have == stream => {}
                Ok(_) => bail!("RESTORE_CONFLICT: the entries exist again with other content"),
                Err(_) => c.unpack(&stream)?,
            }
            fs::remove_file(&blob)?;
        }
    }
    if ops::facts(provider).archive == ArchiveLayout::AgyIndex && !m.nothing_to_archive {
        reattach_agy_rows(&home, &dir, &m.conversation_ids)?;
    }
    o.nothing_to_archive = m.nothing_to_archive;
    let _ = fs::remove_dir(&dir);
    m.state = "restored".into();
    m.session = crate::catalog::invalidate(paths, &s.id, &o.expected_generation)?;
    save(paths, &m)?;
    phase(
        paths,
        o,
        "complete",
        "Conversation restored to its account home as saved history; Restore never starts an agent.",
    )
}

/// Where an archived entry is restored (contract 1.54.0): its original path
/// relative to the archived home, below the current home; a Claude
/// `projects/<K>/...` entry with `K = key(archived directory)` moves to
/// `projects/<K'>/...` with `K' = key(current directory)`. Any other entry is
/// restored unchanged.
fn restore_target(
    m: &Manifest,
    current: &Session,
    home: &Path,
    original: &Path,
) -> Result<PathBuf> {
    let old_home = crate::alias::logical(&m.home);
    let logical = crate::alias::logical(original);
    let rel = logical
        // raw-path: both sides are logical forms (two lines above)
        .strip_prefix(&old_home)
        .map_err(|_| anyhow::anyhow!("INVALID_HISTORY_PATH"))?;
    let key = crate::root_migrate::keys::key;
    let mut parts: Vec<std::ffi::OsString> =
        rel.components().map(|c| c.as_os_str().to_owned()).collect();
    let unchanged = parts.clone();
    if ops::holds(&m.provider, |f| f.archive == ArchiveLayout::ClaudeProjects)
        && parts.len() >= 3
        && parts[0] == "projects"
        && let (Some(was), Some(now)) =
            (m.session.directory.as_deref(), current.directory.as_deref())
        && parts[1].to_str() == Some(key(was).as_str())
        && key(was) != key(now)
    {
        parts[1] = key(now).into();
    }
    if parts == unchanged && logical.as_path() == original {
        // raw-path: no alias and no key change: exactly the recorded original
        return Ok(original.to_path_buf());
    }
    Ok(parts.iter().fold(home.to_path_buf(), |p, c| p.join(c)))
}

#[derive(Serialize, Deserialize)]
struct Staged {
    original: PathBuf,
    staged: String,
}

fn delete(paths: &Paths, provider: ProviderId, o: &mut Operation) -> Result<()> {
    let prior = load(paths, &o.session.id)?;
    let archived = prior.as_ref().is_some_and(|m| archived_state(&m.state));
    let s = crate::catalog::resolve(paths, &o.session.id, &o.expected_generation)?;
    let home = match home_of(paths, provider, &s.account) {
        Ok(home) => Some(home),
        Err(_) if archived => None,
        Err(e) => return Err(e),
    };
    let ids = conversations(&s);
    phase(
        paths,
        o,
        "checking_history",
        "Checking that no process or hosted worker runs this conversation.",
    )?;
    ensure_quiet(paths, provider, home.as_deref(), &ids)?;
    // (current location, original path) of every file of this entry.
    let mut sources: Vec<(PathBuf, PathBuf)> = vec![];
    if let Some(m) = prior.as_ref().filter(|_| archived) {
        let dir = slot(paths, &m.session.id)?.join("native").join(&m.bundle);
        for e in &m.entries {
            let stored = dir.join(&e.stored);
            if fs::symlink_metadata(&stored).is_ok() {
                sources.push((stored, e.original.clone()));
            }
        }
    }
    if let Some(home) = &home {
        for p in collect(provider, home, &ids)? {
            not_open(&p)?;
            sources.push((p.clone(), p));
        }
        if ops::facts(provider).archive == ArchiveLayout::ClaudeProjects {
            for p in claude::dead_registry_entries(home, &ids)? {
                sources.push((p.clone(), p));
            }
        }
    }
    let staging = paths
        .root
        .join(crate::layout::DELETIONS)
        .join(format!("native-{}", o.id));
    private_dir(&staging.join("files"))?;
    let staged: Vec<Staged> = sources
        .iter()
        .enumerate()
        .map(|(i, (_, original))| Staged {
            original: original.clone(),
            staged: i.to_string(),
        })
        .collect();
    crate::record::store(
        &staging.join("plan.json"),
        &json!({"version":1,"operation":o.id,"session":s,"provider":provider.as_str(),"conversation_ids":ids,"files":staged}),
    )?;
    phase(
        paths,
        o,
        "deleting_history",
        "Staging this conversation's files for deletion; project files and credentials are unchanged.",
    )?;
    if let Some(home) = home
        .as_deref()
        .filter(|_| ops::facts(provider).archive == ArchiveLayout::AgyIndex)
    {
        let backup = staging.join("index-backup.db");
        antigravity::index::backup(home, &backup)?;
        for id in &ids {
            antigravity::index::delete_row(home, id)?;
            // agy's own picker delete also drops the conversation from its summary cache.
            antigravity::index::remove_cached_summary(home, id)?;
        }
    }
    for ((current, _), st) in sources.iter().zip(&staged) {
        let digest = tree_digest(current)?.1;
        move_entry(current, &staging.join("files").join(&st.staged), &digest)?;
    }
    if let Some(home) = home
        .as_deref()
        .filter(|_| ops::facts(provider).archive == ArchiveLayout::ClaudeProjects)
    {
        for (_, original) in &sources {
            remove_empty_project_dir(home, original, s.directory.as_deref());
        }
    }
    // Contract 1.81.15: its own home goes too, but `sessions/` and the allowlist mount points.
    if let Some(c) = confined_of(paths, &s)? {
        let rest = c.list("", 1, &[])?.into_iter().filter(|n| !mounted(n));
        c.remove(&rest.collect::<Vec<_>>())?;
    }
    let removed = redacted(crate::catalog::remove(paths, &s)?);
    // A deleted manifest keeps ids only: no name, directory or home path.
    let mut deleted = Manifest::new(removed, provider, PathBuf::new(), "deleted", o);
    deleted.conversation_ids = ids;
    save(paths, &deleted)?;
    let native_dir = slot(paths, &o.session.id)?.join("native");
    if native_dir.exists() {
        remove_tree(&native_dir)?;
    }
    remove_tree(&staging)?;
    phase(
        paths,
        o,
        "complete",
        "Conversation, its sidecar files and its catalog entry deleted. Project files, account credentials and upstream accounts are unchanged.",
    )
}

/// agy lists conversations from its `conversation_summaries.db`. Before the
/// files move, back the index up and save then remove the row of each exact id
/// (one SQLite transaction each), so agy never lists a conversation whose files
/// are gone.
fn detach_agy_rows(home: &Path, dir: &Path, ids: &[String]) -> Result<()> {
    antigravity::index::backup(home, &dir.join(AGY_BACKUP))?;
    for id in ids {
        if antigravity::index::save_row(home, id, &dir.join(agy_row_file(id)))? {
            antigravity::index::delete_row(home, id)?;
        }
    }
    Ok(())
}
/// Restore the saved rows after the files are back, then drop the helper files.
fn reattach_agy_rows(home: &Path, dir: &Path, ids: &[String]) -> Result<()> {
    for id in ids {
        let saved = dir.join(agy_row_file(id));
        if saved.is_file() {
            antigravity::index::restore_row(home, id, &saved)?;
            fs::remove_file(&saved)?;
        }
    }
    let _ = fs::remove_file(dir.join(AGY_BACKUP));
    Ok(())
}
const AGY_BACKUP: &str = "index-backup.db";
fn agy_row_file(id: &str) -> String {
    format!("index-row-{id}.db")
}

/// What a deleted manifest keeps: the ids that stop a replayed or stale
/// request (`id`, provider, account, conversation ids, revision) and nothing
/// that names the user's work (name, directory, pane attachment).
pub(super) fn redacted(mut s: Session) -> Session {
    s.name = String::new();
    s.directory = None;
    s.attachment = None;
    s
}

/// Claude keeps a conversation in `<home>/projects/<encoded cwd>/`. After the
/// conversation's files are staged away, remove that directory only if it is
/// the direct project directory of the deleted file (and, when the entry
/// recorded a directory, the one that directory encodes to) and it is empty.
/// `remove_dir` (rmdir) fails on a non-empty directory, so no other file is
/// ever touched; symlinks are never followed or removed.
fn remove_empty_project_dir(home: &Path, original: &Path, directory: Option<&str>) {
    let Some(dir) = original.parent() else {
        return;
    };
    if dir.parent() != Some(home.join("projects").as_path()) {
        return;
    }
    let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    if let Some(cwd) = directory
        && crate::root_migrate::keys::key(cwd) != name
        && cwd.replace('/', "-") != name
    {
        return;
    }
    if fs::symlink_metadata(dir).is_ok_and(|m| m.file_type().is_dir()) {
        let _ = fs::remove_dir(dir);
    }
}

#[cfg(test)]
mod tests;
