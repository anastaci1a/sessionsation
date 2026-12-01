//! Account-independent compressed conversation archives and explicit public jobs.
//! Native deletion is used only after a verified, recoverable export exists.
use super::*;
use crate::catalog::Session;
use sha2::{Digest, Sha256};
pub mod native;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Archive,
    Restore,
    Delete,
}
impl Kind {
    fn label(self) -> &'static str {
        match self {
            Self::Archive => "archive_session",
            Self::Restore => "restore_session",
            Self::Delete => "delete_session",
        }
    }
}
#[derive(clap::Args)]
pub struct Target {
    #[arg(long)]
    pub session: String,
    #[arg(long)]
    pub expected_generation: String,
    #[arg(long)]
    pub request_id: String,
    #[arg(long)]
    pub confirm: String,
    /// Contract 1.55.0: after queueing, wait until the operation is complete or failed.
    #[arg(long)]
    pub wait: bool,
}
#[derive(Clone, Serialize, Deserialize)]
struct Operation {
    id: String,
    kind: Kind,
    session: Session,
    expected_generation: String,
    phase: String,
    detail: String,
    created_at: i64,
    updated_at: i64,
    source: Option<Instance>,
    #[serde(default)]
    worker_pid: Option<u32>,
    #[serde(default)]
    worker_start: Option<u64>,
    /// Contract 1.63.0: an archive (or its restore) of a session that never had a conversation.
    #[serde(default)]
    nothing_to_archive: bool,
    /// Contract 1.73.3: when the supervisor started the one automatic worker retry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    respawned_at: Option<i64>,
    /// Contract 1.73.8: the generation before a dead-process detach (a delete drops the entry).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    detached_from: Option<String>,
}
impl Operation {
    fn public(&self) -> Value {
        json!({"id":self.id,"kind":self.kind.label(),"session_id":self.session.id,"phase":self.phase,"detail":self.detail,"created_at":self.created_at,"updated_at":self.updated_at,"can_cancel":false,"can_recover":false,"can_respond":false,"nothing_to_archive":self.nothing_to_archive})
    }
}
#[derive(Clone, Serialize, Deserialize)]
struct Blob {
    home: Option<PathBuf>,
    original: PathBuf,
    relative: Option<PathBuf>,
    blob: String,
    bytes: u64,
    digest: String,
    compressed_digest: String,
}
#[derive(Clone, Serialize, Deserialize)]
struct Archive {
    version: u32,
    session: Session,
    source: Instance,
    state: String,
    archived_at: i64,
    bundle: String,
    blobs: Vec<Blob>,
    thread_ids: std::collections::BTreeSet<String>,
    facts: Value,
}
fn root(paths: &Paths) -> Result<PathBuf> {
    let p = paths.root.join(crate::layout::ARCHIVED_SESSIONS);
    private_dir(&p)?;
    Ok(p)
}
fn slot(paths: &Paths, id: &str) -> Result<PathBuf> {
    uuid::Uuid::parse_str(id)?;
    let p = root(paths)?.join(id);
    private_dir(&p)?;
    Ok(p)
}
fn manifest(paths: &Paths, id: &str) -> Result<PathBuf> {
    Ok(slot(paths, id)?.join("manifest.json"))
}
fn load(paths: &Paths, id: &str) -> Result<Archive> {
    let a: Archive = serde_json::from_slice(&fs::read(manifest(paths, id)?)?)?;
    ensure!(a.version == 1 && a.session.id == id, "INVALID_ARCHIVE");
    uuid::Uuid::parse_str(&a.bundle)?;
    Ok(a)
}
fn save(paths: &Paths, a: &Archive) -> Result<()> {
    atomic_write(&manifest(paths, &a.session.id)?, &serde_json::to_vec(a)?)
}
fn ops_root(paths: &Paths) -> Result<PathBuf> {
    let p = paths.root.join(crate::layout::CONVERSATION_OPERATIONS);
    private_dir(&p)?;
    Ok(p)
}
fn op_path(paths: &Paths, id: &str) -> Result<PathBuf> {
    uuid::Uuid::parse_str(id)?;
    Ok(ops_root(paths)?.join(format!("{id}.json")))
}
fn op_load(paths: &Paths, id: &str) -> Result<Operation> {
    Ok(serde_json::from_slice(&fs::read(op_path(paths, id)?)?)?)
}
fn op_save(paths: &Paths, o: &Operation) -> Result<()> {
    atomic_write(&op_path(paths, &o.id)?, &serde_json::to_vec(o)?)
}
fn phase(paths: &Paths, o: &mut Operation, p: &str, text: &str) -> Result<()> {
    o.phase = p.into();
    o.detail = text.into();
    o.updated_at = daemon::now();
    op_save(paths, o)
}
fn optional(paths: &Paths, id: &str) -> Result<Option<Archive>> {
    let p = manifest(paths, id)?;
    if p.exists() {
        Ok(Some(load(paths, id)?))
    } else {
        Ok(None)
    }
}
const RETRY_FAILED: &str = "Worker did not start after one automatic retry; nothing was changed.";
fn effective(o: &Operation) -> Value {
    let mut v = o.public();
    // 1.73.3: a workerless queued record reports its stored phase; only the sweep fails it.
    if unstarted(o) {
        return v;
    } else if !matches!(o.phase.as_str(), "complete" | "failed")
        && daemon::now() - o.updated_at > 10
        && o.worker_pid.zip(o.worker_start).is_none_or(|(pid, ticks)| {
            process_info(pid).map_or(true, |p| {
                p.start_time != ticks || matches!(p.state, 'Z' | 'X')
            })
        })
    {
        v["phase"] = json!("failed");
        v["detail"] = json!(
            "Worker exited without a final receipt. Do not replay automatically; inspect original history and any prepared archive."
        );
    }
    v
}
pub fn operations(paths: &Paths) -> Result<Vec<Value>> {
    let mut out = vec![];
    for e in crate::paths::journal_paths(&ops_root(paths)?)? {
        if e.is_file() {
            let o: Operation = serde_json::from_slice(&fs::read(e)?)?;
            out.push(effective(&o));
        }
    }
    Ok(out)
}
/// A confirmed job retains discovery provenance even without an enrolled account
/// or the initiating viewer's CODEX_HOME in the background worker environment.
pub(super) fn source_homes(paths: &Paths) -> Result<Vec<PathBuf>> {
    let mut homes = Vec::new();
    for e in crate::paths::journal_paths(&ops_root(paths)?)? {
        if e.is_file() {
            let o: Operation = serde_json::from_slice(&fs::read(e)?)?;
            if let Some(source) = o.source {
                homes.push(source.home);
            }
        }
    }
    Ok(homes)
}
fn all(paths: &Paths) -> Result<Vec<Archive>> {
    let mut out = vec![];
    for e in fs::read_dir(root(paths)?)? {
        let e = e?;
        if e.file_type()?.is_dir() {
            let Some(id) = e.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if uuid::Uuid::parse_str(&id).is_ok() && e.path().join("manifest.json").is_file() {
                out.push(load(paths, &id)?);
            }
        }
    }
    Ok(out)
}
/// Content-free authoritative archive facts, including restored/deleted manifests.
pub fn metadata(paths: &Paths) -> Result<std::collections::BTreeMap<String, Value>> {
    let mut out: std::collections::BTreeMap<String, Value> = all(paths)?.into_iter().map(|a| (a.session.id, json!({"kind":"managed","state":a.state,"archived":!matches!(a.state.as_str(),"restored"|"deleted"),"archived_at":a.archived_at,"source":"managed_manifest"}))).collect();
    out.extend(native::metadata(paths)?);
    Ok(out)
}
/// Whether a session is archived (or deleted) by either archive implementation.
pub fn is_archived(paths: &Paths, id: &str) -> Result<bool> {
    Ok(hidden(paths)?.contains(id) || native::is_archived(paths, id)?)
}
pub fn hidden(paths: &Paths) -> Result<std::collections::BTreeSet<String>> {
    Ok(all(paths)?
        .into_iter()
        .filter(|a| a.state != "restored")
        .map(|a| a.session.id)
        .collect())
}
pub fn restored_homes(paths: &Paths) -> Result<Vec<(String, PathBuf)>> {
    let storage = root(paths)?;
    Ok(all(paths)?
        .into_iter()
        .filter(|a| {
            matches!(a.state.as_str(), "restored" | "prepared")
                && storage.join(&a.session.id).join("home").is_dir()
        })
        .map(|a| {
            (
                a.session.account,
                storage.clone().join(a.session.id).join("home"),
            )
        })
        .collect())
}
pub(super) fn file_only_home(paths: &Paths, home: &Path) -> Result<bool> {
    let storage = root(paths)?;
    if !all(paths)?.iter().any(|a| {
        a.state != "deleted"
            && crate::layout::same_home(&storage.join(&a.session.id).join("home"), home)
    }) {
        return Ok(false);
    }
    if crate::control::available(home) {
        return Ok(false);
    }
    ensure!(!home_has_processes(home, false)?, "HISTORY_HOME_IN_USE");
    ensure!(
        !fs::read_dir(home)?.filter_map(Result::ok).any(|e| e
            .file_name()
            .to_string_lossy()
            .starts_with("state")
            && e.path().extension().is_some_and(|e| e == "sqlite")),
        "HISTORY_SERVER_REQUIRED"
    );
    Ok(true)
}
pub fn list(paths: &Paths) -> Result<Value> {
    let catalog = crate::catalog::list(paths)?;
    let storage = root(paths)?;
    let mut items: Vec<Value> = all(paths)?.into_iter().filter(|a|a.state!="restored"&&a.state!="deleted").map(|a| {
        let session=catalog.iter().find(|s|s.id==a.session.id).unwrap_or(&a.session);
        let compressed_bytes = a.blobs.iter().try_fold(0_u64, |sum, b| {
            let metadata = fs::symlink_metadata(storage.join(&session.id).join("bundles").join(&a.bundle).join(&b.blob)).ok()?;
            (metadata.is_file() && !metadata.file_type().is_symlink()).then_some(())?;
            sum.checked_add(metadata.len())
        });
        json!({"id":session.id,"name":session.name,"provider":session.provider,"conversation_id":session.conversation_id,"account_id":format!("codex:{}",session.account),"generation":session.generation(),"availability":"archived","state":a.state,"archived_at":a.archived_at,"conversation_created_at":a.facts["conversation_created_at"],"history_file_bytes":a.blobs.iter().map(|b|b.bytes).sum::<u64>(),"compressed_bytes":compressed_bytes,"capabilities":{"restore":true,"delete":true}})
    }).collect();
    items.extend(native::list(paths)?);
    Ok(json!(items))
}
pub async fn start(paths: &Paths, kind: Kind, t: Target) -> Result<Value> {
    ensure!(t.confirm == t.session, "CONFIRMATION_REQUIRED");
    op_path(paths, &t.request_id)?;
    let admission = crate::paths::lock_file(&ops_root(paths)?.join("admission.lock"))?;
    admission.lock_exclusive()?;
    if op_path(paths, &t.request_id)?.exists() {
        let o = op_load(paths, &t.request_id)?;
        ensure!(
            o.session.id == t.session
                && o.kind == kind
                && (o.expected_generation == t.expected_generation
                    // 1.73.7 (archive), 1.73.8 (delete, whose entry goes): a repeat of a
                    // request accepted from before a dead-process detach
                    || matches!(kind, Kind::Archive | Kind::Delete)
                        && o.detached_from.clone().or_else(|| {
                            let to = &o.expected_generation;
                            crate::catalog::detached_from(paths, &o.session.id, to)
                        }) == Some(t.expected_generation.clone())),
            "REQUEST_ID_CONFLICT"
        );
        return Ok(o.public());
    }
    let native_target = crate::catalog::find(paths, &t.session)
        .ok()
        .filter(|s| crate::provider::native::of(&s.provider).is_some());
    let archived =
        optional(paths, &t.session)?.is_some_and(|a| a.state != "restored" && a.state != "deleted");
    // Contract 1.70.1: repeats succeed; no generation applies (as for stop of an archived session).
    // Only a settled state answers a repeat; in-progress states take the normal path.
    let pending = operations(paths)?.iter().any(|o| {
        o["session_id"] == t.session && !matches!(o["phase"].as_str(), Some("complete" | "failed"))
    });
    let repeat = match (&native_target, kind) {
        _ if pending => None,
        (Some(s), Kind::Archive | Kind::Restore) => {
            native::settled(paths, s)?.map(|a| (s.clone(), a))
        }
        (None, Kind::Archive | Kind::Restore) => match optional(paths, &t.session)? {
            Some(a) if a.state == "archived" => Some((a.session, true)),
            Some(a) if a.state != "restored" => None,
            _ => crate::catalog::find(paths, &t.session)
                .ok()
                .map(|s| (s, false)),
        },
        _ => None,
    };
    if let Some((session, is_archived)) = repeat.filter(|(_, a)| *a == (kind == Kind::Archive)) {
        let (flag, detail) = if is_archived {
            ("already_archived", "Already archived; nothing to do.")
        } else {
            ("already_active", "Already active; nothing to do.")
        };
        let mut v = Operation {
            id: t.request_id,
            kind,
            session,
            source: None,
            expected_generation: t.expected_generation,
            phase: "complete".into(),
            detail: detail.into(),
            created_at: daemon::now(),
            updated_at: daemon::now(),
            worker_pid: None,
            worker_start: None,
            nothing_to_archive: false,
            respawned_at: None,
            detached_from: None,
        }
        .public();
        v[flag] = json!(true);
        return Ok(v);
    }
    let (session, source) = if native_target.is_some() {
        let s = crate::catalog::resolve(paths, &t.session, &t.expected_generation)?;
        native::admit(paths, kind, &s)?;
        (s, None)
    } else if archived {
        ensure!(kind != Kind::Archive, "SESSION_ALREADY_ARCHIVED");
        (
            crate::catalog::resolve(paths, &t.session, &t.expected_generation)?,
            None,
        )
    } else {
        ensure!(kind != Kind::Restore, "SESSION_NOT_ARCHIVED");
        let (s, i) = crate::api::selected(paths, &t.session, &t.expected_generation).await?;
        // 1.73.12: a job holding the session is named, as other lifecycle refusals do.
        let held = i.move_id.as_ref().map(|id| {
            load_job(paths, id).map_or_else(|_| format!("operation {id}"), |j| j.blocker().detail())
        });
        let held = held.map_or(String::new(), |h| format!(": {h}"));
        ensure!(i.inactive && held.is_empty(), "SESSION_ACTIVE{held}");
        (s, Some(i))
    };
    ensure!(
        crate::provider::ops::supervised(&session.provider) || native_target.is_some(),
        "PROVIDER_UNSUPPORTED"
    );
    let admitted = crate::lifecycle::admit(paths, &session.conversation_id, Some(&t.request_id));
    if admitted.is_err() {
        let p = paths.clone(); // 1.73.3: a refusal may be a workerless queued record
        let _ = tokio::task::spawn_blocking(move || start_stalled(&p)).await;
    }
    let _admission = admitted?;
    crate::lifecycle::ensure_no_handoff(paths, &session.conversation_id, Some(&t.request_id))?;
    ensure!(
        !operations(paths)?
            .iter()
            .any(|o| o["session_id"] == t.session
                && !matches!(o["phase"].as_str(), Some("complete" | "failed"))),
        "OPERATION_BUSY"
    );
    let o = Operation {
        id: t.request_id,
        kind,
        session,
        source,
        detached_from: crate::catalog::detached_from(paths, &t.session, &t.expected_generation),
        expected_generation: t.expected_generation,
        phase: "queued".into(),
        detail: "Confirmed; waiting for conversation checks.".into(),
        created_at: daemon::now(),
        updated_at: daemon::now(),
        worker_pid: None,
        worker_start: None,
        nothing_to_archive: false,
        respawned_at: None,
    };
    op_save(paths, &o)?;
    launch(paths, &o)?;
    Ok(o.public())
}
/// Starts `o`'s worker; failing to build or spawn it leaves the record failed (1.73.3).
fn launch(paths: &Paths, o: &Operation) -> Result<()> {
    launch_with(paths, o, |log| {
        let args = ["conversation-worker", o.id.as_str()];
        crate::background::self_worker(paths, log, &args)?.spawn_reaped()?;
        Ok(())
    })
}
fn launch_with(
    paths: &Paths,
    o: &Operation,
    spawn: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    let spawned = spawn(&op_path(paths, &o.id)?.with_extension("worker.log"));
    if let Err(e) = &spawned {
        // Under the lock, and only while no worker recorded itself: never over a running one.
        if let Some((_lock, mut o)) = locked(paths, &o.id).filter(|(_, o)| unstarted(o)) {
            phase(
                paths,
                &mut o,
                "failed",
                &format!("Worker did not start: {e}"),
            )?;
        }
    }
    spawned
}
fn unstarted(o: &Operation) -> bool {
    o.phase == "queued" && o.worker_pid.is_none()
}
/// The record read under its free `.lock` (None: a worker holds it, or it cannot be read).
fn locked(paths: &Paths, id: &str) -> Option<(File, Operation)> {
    let lock = crate::paths::lock_file(&op_path(paths, id).ok()?.with_extension("lock")).ok()?;
    crate::paths::try_lock_brief(&lock).ok()?;
    Some((lock, op_load(paths, id).ok()?))
}
/// Contract 1.73.3 (supervisor sweep): a `queued` operation whose worker never recorded itself,
/// past the 10 s start grace and with its `.lock` free, gets one more worker (`respawned_at`
/// saved first, so a crash loop cannot repeat it); still unrecorded after that, it fails.
pub fn start_stalled(paths: &Paths) -> Result<()> {
    start_stalled_with(paths, launch)
}
fn start_stalled_with(
    paths: &Paths,
    launch: impl Fn(&Paths, &Operation) -> Result<()>,
) -> Result<()> {
    let stalled = |o: &Operation| unstarted(o) && daemon::now() - o.updated_at > 10;
    for e in crate::paths::journal_paths(&ops_root(paths)?)? {
        let id = e.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
        if !op_load(paths, id).is_ok_and(|o| stalled(&o)) {
            continue;
        }
        let Some((lock, mut o)) = locked(paths, id).filter(|(_, o)| stalled(o)) else {
            continue; // A worker holds it, or it just started.
        };
        if o.respawned_at.is_some() {
            let _ = phase(paths, &mut o, "failed", RETRY_FAILED);
            continue;
        }
        o.respawned_at = Some(daemon::now());
        let retry = "Worker did not start; starting it once more.";
        if phase(paths, &mut o, "queued", retry).is_ok() {
            drop(lock);
            let _ = launch(paths, &o);
        }
    }
    Ok(())
}
/// Contract 1.73.3: operator abandon of a conversation operation whose recorded worker is
/// provably gone (its `.lock` free): `failed`, nothing replayed, the session admits again.
pub fn abandon(paths: &Paths, id: &str, confirm: &str) -> Result<Value> {
    ensure!(id == confirm, "CONFIRMATION_MISMATCH");
    let (_lock, mut o) = locked(paths, id).context("OPERATION_WORKER_ACTIVE")?;
    ensure!(
        !matches!(o.phase.as_str(), "complete" | "failed"),
        "OPERATION_ALREADY_TERMINAL"
    );
    let worker = o
        .worker_pid
        .zip(o.worker_start)
        .context("OPERATION_NOT_STUCK")?;
    ensure!(
        crate::proc::identity::gone(worker.0, worker.1),
        "OPERATION_WORKER_ACTIVE"
    );
    let detail = "Abandoned by the operator: worker gone; original history or the prepared archive is retained for review";
    phase(paths, &mut o, "failed", detail)?;
    Ok(o.public())
}
pub fn exists(paths: &Paths, id: &str) -> bool {
    op_path(paths, id).is_ok_and(|p| p.is_file())
}
fn digest(p: &Path) -> Result<String> {
    let mut f = crate::layout::open_nofollow(p)?;
    ensure!(f.metadata()?.is_file(), "ARCHIVE_NOT_REGULAR");
    let mut hash = Sha256::new();
    let mut buf = [0; 65536];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(format!("{:x}", hash.finalize()))
}
fn gzip(input: &Path, output: &Path, decode: bool) -> Result<()> {
    ensure!(
        !fs::symlink_metadata(input)?.file_type().is_symlink(),
        "ARCHIVE_SYMLINK"
    );
    let input = crate::layout::open_nofollow(input)?;
    let out = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(output)?;
    let mut cmd = Command::new("gzip");
    cmd.args(if decode {
        vec!["-d", "-c"]
    } else {
        vec!["-n", "-c"]
    });
    let result = cmd
        .stdin(input)
        .stdout(out.try_clone()?)
        .stderr(Stdio::piped())
        .output()?;
    ensure!(
        result.status.success(),
        "GZIP_FAILED: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    out.sync_all()?;
    Ok(())
}
fn safe_relative(p: &Path) -> bool {
    !p.as_os_str().is_empty()
        && p.components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
        && (p.starts_with("sessions") || p.starts_with("archived_sessions"))
}
fn bundle(paths: &Paths, a: &Archive) -> Result<PathBuf> {
    let base = slot(paths, &a.session.id)?.join("bundles");
    private_dir(&base)?;
    let dir = base.join(&a.bundle);
    private_dir(&dir)?;
    Ok(dir)
}
/// Contract 1.55.0: the exclusive account lock for a worker. It waits (bounded by
/// `SESSIONSATION_ACCOUNT_WAIT_MS`, default 120 s) for another account operation or a launch
/// instead of failing permanently, and says so in the operation while it waits; nothing is
/// changed before the lock is held.
async fn account_lock(
    paths: &Paths,
    o: &mut Operation,
    provider: crate::provider::ProviderId,
    account: &str,
) -> Result<File> {
    crate::accounts::operation_lock_waiting(paths, provider, account, || {
        let _ = phase(paths, o, WAITING_PHASE, WAITING_DETAIL);
    })
    .await
}
const WAITING_PHASE: &str = "waiting_for_account";
const WAITING_DETAIL: &str = "waiting for another account operation to finish (ACCOUNT_BUSY wait)";
async fn archive(paths: &Paths, o: &mut Operation) -> Result<()> {
    let source = o.source.clone().context("MISSING_SOURCE")?;
    let _account = account_lock(
        paths,
        o,
        crate::provider::ProviderId::Codex,
        &source.account,
    )
    .await?;
    crate::catalog::resolve(paths, &o.session.id, &o.expected_generation)?;
    phase(
        paths,
        o,
        "checking_history",
        "Checking inactive copies and preserving full history proofs.",
    )?;
    let plan = deletion::preview(paths, &source.key()).await?;
    ensure!(!plan.copies.is_empty(), "HISTORY_NOT_FOUND");
    let primary = plan
        .copies
        .iter()
        .filter(|c| {
            c.home
                .as_ref()
                .is_some_and(|h| crate::alias::same_path(h, &source.home))
        })
        .map(|c| c.path.clone())
        .collect::<Vec<_>>();
    ensure!(
        primary
            .iter()
            .any(|p| crate::alias::same_path(p, &source.rollout)),
        "SOURCE_HISTORY_CHANGED"
    );
    let mut a = Archive {
        version: 1,
        session: o.session.clone(),
        source: source.clone(),
        state: "preparing".into(),
        archived_at: daemon::now(),
        bundle: o.id.clone(),
        blobs: vec![],
        thread_ids: plan.thread_ids.clone(),
        facts: history_file_details(&source.rollout),
    };
    ensure!(
        optional(paths, &o.session.id)?.is_none_or(|a| a.state == "restored"),
        "ARCHIVE_NEEDS_REVIEW"
    );
    let dir = bundle(paths, &a)?;
    let home = dir.join("home");
    private_dir(&home)?;
    history::preserve_selected_history(&source.home, &home, &primary).await?;
    phase(
        paths,
        o,
        "compressing_history",
        "Compressing verified history into sessionsation-managed Archived Sessions.",
    )?;
    for (index, copy) in plan.copies.iter().enumerate() {
        ensure!(
            digest(&copy.path)? == copy.digest && !rollout_still_open(&copy.path)?,
            "HISTORY_CHANGED"
        );
        let name = format!("{index}.jsonl.gz");
        let dest = dir.join(&name);
        gzip(&copy.path, &dest, false)?;
        ensure!(digest(&copy.path)? == copy.digest, "HISTORY_CHANGED");
        let relative = copy
            .home
            .as_ref()
            .and_then(|h| crate::alias::strip_prefix(&copy.path, h));
        ensure!(
            relative.as_ref().is_none_or(|p| safe_relative(p)),
            "INVALID_HISTORY_PATH"
        );
        a.blobs.push(Blob {
            home: copy.home.clone(),
            original: copy.path.clone(),
            relative,
            blob: name,
            bytes: fs::metadata(&copy.path)?.len(),
            digest: copy.digest.clone(),
            compressed_digest: digest(&dest)?,
        });
    }
    a.state = "prepared".into();
    save(paths, &a)?;
    phase(
        paths,
        o,
        "moving_history",
        "Verified compressed archive saved; clearing original native history without touching project files.",
    )?;
    crate::catalog::resolve(paths, &o.session.id, &o.expected_generation)?;
    deletion::delete_history(paths, &source.key(), &source.thread_id, &plan.revision).await?;
    a.state = "archived".into();
    a.session = crate::catalog::invalidate(paths, &o.session.id, &o.expected_generation)?;
    save(paths, &a)?;
    phase(
        paths,
        o,
        "complete",
        "Conversation compressed and moved to Archived Sessions. Restore preserves its identity and history.",
    )
}
/// Restore must resume where the session was when archived (its effective
/// directory, including a completed relocation), whatever happened to the
/// per-thread location record meanwhile. A missing directory is left alone.
fn keep_location(paths: &Paths, a: &Archive) -> Result<()> {
    // Contract 1.54.0: a Codex archive made before the root re-key restores to
    // the alias spelling of its working directory.
    let mapped = crate::alias::logical(Path::new(&a.source.cwd));
    let cwd = if mapped.is_dir() {
        mapped.as_path()
    } else {
        Path::new(&a.source.cwd)
    };
    if cwd.is_absolute()
        && cwd.is_dir()
        && relocation::saved_location(paths, &a.source.thread_id).as_deref()
            != Some(&*cwd.to_string_lossy())
    // raw-path: an exact record of what is saved
    {
        relocation::save_location(paths, &a.source.thread_id, cwd)?;
    }
    Ok(())
}
async fn restore_quiescent(paths: &Paths, a: &Archive) -> Result<()> {
    deletion::inactive(paths, &a.source, &a.thread_ids).await?;
    let mut homes: std::collections::BTreeSet<_> =
        a.blobs.iter().filter_map(|b| b.home.clone()).collect();
    homes.insert(a.source.home.clone());
    homes.insert(slot(paths, &a.session.id)?.join("home"));
    for home in homes {
        if crate::control::available(&home) {
            let mut control = crate::control::Control::connect(&home).await?;
            ensure!(
                !control
                    .loaded()
                    .await?
                    .iter()
                    .any(|t| t["id"].as_str().is_some_and(|id| a.thread_ids.contains(id))),
                "HISTORY_THREAD_LOADED"
            );
        } else {
            ensure!(!home_has_processes(&home, false)?, "HISTORY_HOME_IN_USE");
        }
    }
    Ok(())
}
async fn restore(paths: &Paths, o: &mut Operation) -> Result<()> {
    let mut a = load(paths, &o.session.id)?;
    ensure!(
        a.state != "deleted" && a.state != "restored",
        "SESSION_NOT_ARCHIVED"
    );
    let _locks = a
        .thread_ids
        .iter()
        .map(|id| catalog::operation_lock(paths, id))
        .collect::<Result<Vec<_>>>()?;
    crate::catalog::resolve(paths, &o.session.id, &o.expected_generation)?;
    restore_quiescent(paths, &a).await?;
    for b in &a.blobs {
        if b.original.exists() {
            ensure!(
                digest(&b.original)? == b.digest && !rollout_still_open(&b.original)?,
                "RESTORE_CONFLICT"
            );
        }
    }
    phase(
        paths,
        o,
        "restoring_history",
        "Verifying compressed data and restoring history into sessionsation-managed storage.",
    )?;
    let home = slot(paths, &o.session.id)?.join("home");
    private_dir(&home)?;
    let dir = bundle(paths, &a)?;
    for b in a.blobs.iter().filter(|b| {
        b.home
            .as_ref()
            .is_some_and(|h| crate::alias::same_path(h, &a.source.home))
    }) {
        ensure!(
            Path::new(&b.blob).components().count() == 1,
            "INVALID_ARCHIVE_BLOB"
        );
        let relative = b
            .relative
            .as_ref()
            .filter(|p| safe_relative(p))
            .context("INVALID_HISTORY_PATH")?;
        ensure!(
            digest(&dir.join(&b.blob))? == b.compressed_digest,
            "ARCHIVE_CHANGED"
        );
        let dest = home.join(relative);
        let parent = dest.parent().context("INVALID_HISTORY_PATH")?;
        let mut cursor = home.clone();
        for component in relative.parent().unwrap().components() {
            cursor.push(component);
            private_dir(&cursor)?;
        }
        private_dir(parent)?;
        if dest.exists() {
            ensure!(digest(&dest)? == b.digest, "RESTORE_CONFLICT");
            continue;
        }
        let temp = dest.with_extension(format!("restore-{}", o.id));
        gzip(&dir.join(&b.blob), &temp, true)?;
        ensure!(
            fs::metadata(&temp)?.len() == b.bytes && digest(&temp)? == b.digest,
            "ARCHIVE_CORRUPT"
        );
        fs::rename(&temp, &dest)?;
    }
    atomic_write(
        &home.parent().unwrap().join("history-checks.json"),
        &fs::read(dir.join("history-checks.json"))?,
    )?;
    history::verify_preserved_history(&home)?;
    restore_quiescent(paths, &a).await?;
    crate::catalog::resolve(paths, &o.session.id, &o.expected_generation)?;
    for thread in &a.thread_ids {
        catalog::restore_archived(paths, thread, &home)?;
    }
    keep_location(paths, &a)?;
    a.state = "restored".into();
    a.session = crate::catalog::invalidate(paths, &o.session.id, &o.expected_generation)?;
    save(paths, &a)?;
    phase(
        paths,
        o,
        "complete",
        "Conversation restored as saved history. Start Session chooses an account and terminal; Restore never starts an agent.",
    )
}
async fn delete(paths: &Paths, o: &mut Operation) -> Result<()> {
    let prior = optional(paths, &o.session.id)?;
    let source = o
        .source
        .clone()
        .or_else(|| prior.as_ref().map(|a| a.source.clone()))
        .context("MISSING_SOURCE")?;
    let _account = account_lock(
        paths,
        o,
        crate::provider::ProviderId::Codex,
        &source.account,
    )
    .await?;
    crate::catalog::resolve(paths, &o.session.id, &o.expected_generation)?;
    phase(
        paths,
        o,
        "deleting_history",
        "Deleting this conversation's local native history and archive copies; project files and credentials are unchanged.",
    )?;
    let plan = deletion::preview(paths, &source.key()).await?;
    let current = crate::catalog::resolve(paths, &o.session.id, &o.expected_generation)?;
    deletion::delete_history(paths, &source.key(), &source.thread_id, &plan.revision).await?;
    // The entry goes with the conversation; the record keeps ids only.
    let mut session = crate::catalog::remove(paths, &current)?;
    session.name.clear();
    session.directory = None;
    session.attachment = None;
    let mut source = source;
    deletion::redact_source(&mut source);
    deletion::forget(paths, &plan.thread_ids, &source.thread_id)?;
    let dir = slot(paths, &session.id)?;
    // The directory belongs solely to this backend session. Refuse symlinks.
    fn validate(p: &Path) -> Result<()> {
        let m = fs::symlink_metadata(p)?;
        ensure!(!m.file_type().is_symlink(), "ARCHIVE_SYMLINK");
        if m.is_dir() {
            for e in fs::read_dir(p)? {
                validate(&e?.path())?;
            }
        }
        Ok(())
    }
    validate(&dir)?;
    fs::remove_dir_all(&dir)?;
    private_dir(&dir)?;
    save(
        paths,
        &Archive {
            version: 1,
            session,
            source,
            state: "deleted".into(),
            archived_at: daemon::now(),
            bundle: o.id.clone(),
            blobs: vec![],
            thread_ids: plan.thread_ids,
            facts: Value::Null,
        },
    )?;
    phase(
        paths,
        o,
        "complete",
        "Conversation and its local saved/archive history deleted. Project files, account credentials and upstream accounts are unchanged.",
    )
}
pub async fn worker(paths: &Paths, id: &str) -> Result<()> {
    let lock = crate::paths::lock_file(&op_path(paths, id)?.with_extension("lock"))?;
    lock.try_lock_exclusive()?;
    let mut o = op_load(paths, id)?;
    if !unstarted(&o) {
        return Ok(());
    } // Never automatically replay an uncertain native mutation.
    o.worker_pid = Some(std::process::id());
    o.worker_start = Some(process_info(std::process::id())?.start_time);
    op_save(paths, &o)?;
    let result = match o.kind {
        _ if crate::provider::native::of(&o.session.provider).is_some() => {
            native::run(paths, &mut o).await
        }
        Kind::Archive => archive(paths, &mut o).await,
        Kind::Restore => restore(paths, &mut o).await,
        Kind::Delete => delete(paths, &mut o).await,
    };
    if let Err(e) = result {
        phase(
            paths,
            &mut o,
            "failed",
            &format!(
                "{e:#}. No automatic retry; original history or the prepared archive is retained for review."
            ),
        )?;
    }
    // The job is done: leave the cached snapshots showing its result (1.45.1).
    crate::api::refresh_snapshots(paths).await;
    Ok(())
}

#[cfg(test)]
mod tests;

/// Contract 1.55.0: how long `--wait` polls a queued operation (seconds; tests shorten it
/// with `SESSIONSATION_OPERATION_WAIT_MS`).
pub const OPERATION_WAIT: std::time::Duration = std::time::Duration::from_secs(300);

fn operation_wait() -> std::time::Duration {
    std::env::var("SESSIONSATION_OPERATION_WAIT_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(OPERATION_WAIT, std::time::Duration::from_millis)
}

/// `--wait`: poll the queued operation until it is terminal. Complete returns the final
/// record; failed is `OPERATION_FAILED` (message = the operation's detail; retryable when
/// it is `ACCOUNT_BUSY`); no end inside the bound is `OPERATION_TIMEOUT` (retryable).
pub async fn wait_for(paths: &Paths, queued: Value) -> Result<Value> {
    wait_within(paths, queued, operation_wait()).await
}

async fn wait_within(paths: &Paths, queued: Value, bound: std::time::Duration) -> Result<Value> {
    wait_polled(queued, bound, |id| {
        Ok(operations(paths)?.into_iter().find(|o| o["id"] == id))
    })
    .await
}

/// Contract 1.61.0: the same `--wait` for an operation another owner journals (a Codex stop
/// job): `poll` returns the operation's current record, `None` while it is not listed.
pub async fn wait_job(
    queued: Value,
    poll: impl Fn(&str) -> Result<Option<Value>>,
) -> Result<Value> {
    wait_polled(queued, operation_wait(), poll).await
}

async fn wait_polled(
    queued: Value,
    bound: std::time::Duration,
    poll: impl Fn(&str) -> Result<Option<Value>>,
) -> Result<Value> {
    let id = queued["id"]
        .as_str()
        .context("MISSING_OPERATION")?
        .to_owned();
    let started = std::time::Instant::now();
    let mut delay = std::time::Duration::from_millis(50);
    loop {
        let current = poll(&id)?.unwrap_or_else(|| queued.clone());
        match current["phase"].as_str() {
            Some("complete") => return Ok(current),
            Some("failed" | "cancelled") => {
                return Err(crate::session_model::NotConfirmed {
                    code: "OPERATION_FAILED",
                    message: current["detail"].as_str().unwrap_or_default().to_owned(),
                    operation: current,
                }
                .into());
            }
            _ => {}
        }
        let left = bound.saturating_sub(started.elapsed());
        if left.is_zero() {
            return Err(crate::session_model::NotConfirmed {
                code: "OPERATION_TIMEOUT",
                message: format!(
                    "operation {id} is {} after {}s; poll `api operations`",
                    current["phase"].as_str().unwrap_or("unknown"),
                    bound.as_secs()
                ),
                operation: current,
            }
            .into());
        }
        tokio::time::sleep(delay.min(left)).await;
        delay = (delay * 2).min(std::time::Duration::from_secs(1));
    }
}
