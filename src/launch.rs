//! Durable new-session admission. No message receipts or supervisor ownership here.
use crate::background::SpawnReaped as _;
use crate::{
    catalog, daemon,
    paths::{Paths, atomic_write, lock_file, private_dir},
    provider::{
        AccountRef, ProviderId,
        ops::{self, ModelGrammar},
    },
};
use anyhow::{Context, Result, bail, ensure};
use clap::Subcommand;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::FileTypeExt,
    path::{Component, Path, PathBuf},
    process::Stdio,
    time::Duration,
};

#[derive(Subcommand)]
pub enum Command {
    /// List retained receipts without starting or retrying a launch.
    List,
    /// Validate a JSON creation request from stdin without creating resources.
    Validate,
    /// Admit a JSON creation request exactly once; reconcile using status.
    Start,
    Status {
        #[arg(long)]
        request_id: String,
    },
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Host {
    pub session: String,
    pub socket: PathBuf,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Space {
    Existing { id: String },
    New { label: String },
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Directory {
    pub path: PathBuf,
    pub create: Vec<PathBuf>,
    pub confirmed_existing: bool,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub version: u32,
    pub request_id: String,
    pub account_id: String,
    pub name: String,
    pub host: Host,
    pub space: Space,
    pub directory: Directory,
    /// Revision 16, Claude only: start a Sessionsation-hosted session whose pane shows the viewer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hosted: Option<Hosted>,
    /// Revision 19: launch permissions for this start (`yolo` | `default`);
    /// omitted uses the `launch_permissions` setting. A hosted `permission_mode` wins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permissions: Option<crate::config::LaunchPermissions>,
    /// Revision 38, Codex only: model for this session (e.g. `gpt-6-astra`), overriding the account default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Revision 38, Codex only: reasoning effort for this session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    /// Contract 1.77.0: the principal of a tagged account (`agent`) and the paths the
    /// sandboxed session may write besides its own home (the directory must be one).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_as: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub writable: Vec<PathBuf>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hosted {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Receipt {
    pub version: u32,
    pub request: Request,
    pub phase: String,
    pub detail: Option<String>,
    pub workspace_id: Option<String>,
    pub tab_id: Option<String>,
    pub pane_id: Option<String>,
    pub conversation_id: Option<String>,
    pub session_id: Option<String>,
    pub generation: Option<String>,
    pub created_directories: Vec<PathBuf>,
    /// Immutable admission time; absent for legacy receipts whose creation is unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<i64>,
    pub updated_at: i64,
    /// Contract 1.32: set when the launch was typed into an existing terminal
    /// (`sessionsation run`) instead of dispatched to a HERDR host.
    /// Contract 1.48.0: label of the Space the session is admitted into (the
    /// new row's `space`); absent for unscoped launches and older receipts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inline: Option<crate::inline::Info>,
    /// Contract 1.52.0: the launch runs in an existing idle pane (a same-named tab)
    /// instead of a new tab; `detail` says which. Omitted when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pane_reused: bool,
    /// Contract 1.68.1: the spawned `launch-worker` (pid, start time); absent before 1.68.1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<crate::background::Worker>,
    /// Contract 1.76.0: no first start at or after this time; written once, at the commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
}
fn validate_id(id: &str) -> Result<()> {
    ensure!(uuid::Uuid::parse_str(id).is_ok(), "INVALID_REQUEST_ID");
    Ok(())
}
fn folder(path: &Path) -> bool {
    path.is_absolute()
        && !path
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
}
/// Reasoning efforts accepted in a launch request.
pub const REASONING_EFFORTS: [&str; 6] = ["none", "minimal", "low", "medium", "high", "xhigh"];
/// A model name as Codex accepts it, without anything a shell or option parser could read.
pub fn validate_model(model: &str) -> Result<()> {
    ensure!(
        !model.is_empty()
            && model.len() <= 100
            && !model.starts_with('-')
            && model
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':' | '/')),
        "INVALID_MODEL"
    );
    Ok(())
}
/// Codex options for a launch request's model and reasoning-effort overrides.
pub fn model_options(model: Option<&str>, effort: Option<&str>) -> Vec<String> {
    let mut options = Vec::new();
    if let Some(model) = model {
        options.extend(["-m".to_owned(), model.to_owned()]);
    }
    if let Some(effort) = effort {
        options.extend([
            "-c".to_owned(),
            format!("model_reasoning_effort=\"{effort}\""),
        ]);
    }
    options
}
pub fn validate_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 256
            && name.trim() == name
            && !name.chars().any(char::is_control)
            && !name.contains('/')
            && name != "."
            && name != "..",
        "INVALID_SESSION_NAME"
    );
    Ok(())
}
/// User-assigned session names count Unicode scalar values, not UTF-8 bytes.
pub fn validate_session_name(name: &str) -> Result<()> {
    validate_name(name)?;
    ensure!(
        name.chars().count() <= crate::model::SESSION_NAME_MAX,
        "INVALID_SESSION_NAME"
    );
    Ok(())
}
fn shape(r: &Request) -> Result<()> {
    ensure!(r.version == 1, "UNSUPPORTED_LAUNCH_VERSION");
    validate_id(&r.request_id)?;
    catalog::parse_name(&r.name)?;
    crate::paths::validate_name(&r.host.session)?;
    AccountRef::parse(&r.account_id)?;
    ensure!(r.host.socket.is_absolute(), "INVALID_HOST_SOCKET");
    if let Some(h) = &r.hosted {
        ops::require(
            ops::facts(AccountRef::parse(&r.account_id)?.provider).hosted_sessions,
            ops::HOSTED_CLAUDE_ONLY,
        )?;
        ensure!(
            h.permission_mode
                .as_deref()
                .is_none_or(|m| crate::provider::claude::hosted::PERMISSION_MODES.contains(&m)),
            "INVALID_PERMISSION_MODE"
        );
    }
    if r.model.is_some() || r.reasoning_effort.is_some() {
        // Contract 1.49.0: Claude (terminal) launches take an exact model id and effort too.
        let model = ops::facts(AccountRef::parse(&r.account_id)?.provider).model;
        ops::require(
            match model {
                ModelGrammar::Codex => true,
                ModelGrammar::Claude => r.hosted.is_none(),
                ModelGrammar::None => false,
            },
            "model and reasoning_effort are for Codex and Claude terminal launches",
        )?;
        if model == ModelGrammar::Claude {
            if let Some(model) = &r.model {
                crate::session_model::validate_claude_model(model)?;
            }
            if let Some(effort) = &r.reasoning_effort {
                ensure!(
                    crate::session_model::CLAUDE_EFFORTS.contains(&effort.as_str()),
                    "INVALID_REASONING_EFFORT"
                );
            }
        }
    }
    if let Some(model) = &r.model {
        validate_model(model)?;
    }
    if let Some(effort) = &r.reasoning_effort
        && ops::facts(AccountRef::parse(&r.account_id)?.provider).model == ModelGrammar::Codex
    {
        ensure!(
            REASONING_EFFORTS.contains(&effort.as_str()),
            "INVALID_REASONING_EFFORT"
        );
    }
    if let Space::New { label } = &r.space {
        validate_name(label)?;
    }
    directory_shape(&r.directory)
}
pub(crate) fn directory_shape(directory: &Directory) -> Result<()> {
    ensure!(
        folder(&directory.path) && directory.create.len() <= 32,
        "INVALID_DIRECTORY"
    );
    let mut previous: Option<&Path> = None;
    for p in &directory.create {
        ensure!(
            // raw-path: shape check inside one request (one spelling)
            folder(p) && directory.path.starts_with(p),
            "INVALID_DIRECTORY_PLAN"
        );
        if let Some(parent) = previous {
            ensure!(p.parent() == Some(parent), "INVALID_DIRECTORY_PLAN");
        }
        previous = Some(p);
    }
    if let Some(last) = previous {
        // raw-path: shape check inside one request (one spelling)
        ensure!(last == directory.path, "INVALID_DIRECTORY_PLAN");
    }
    Ok(())
}
/// Contract 1.54.0 (D12): with an active root alias a new request's directory is
/// rewritten to the alias spelling once, so Sessionsation never creates an old
/// project key again. Stored directories of existing sessions are never changed.
pub(crate) fn normalize_directory(d: &mut Directory) {
    if !crate::alias::active() {
        return;
    }
    d.path = crate::alias::logical(&d.path);
    for p in &mut d.create {
        *p = crate::alias::logical(p);
    }
}
pub(crate) fn directory_check(d: &Directory) -> Result<()> {
    if d.create.is_empty() {
        ensure!(
            d.confirmed_existing && d.path.is_dir(),
            "DIRECTORY_CONFIRMATION_REQUIRED"
        );
        ensure!(
            crate::alias::canonical(&d.path)? == crate::alias::logical(&d.path),
            "DIRECTORY_CHANGED"
        );
    } else {
        ensure!(!d.confirmed_existing, "INVALID_DIRECTORY_PLAN");
        let parent = d.create[0].parent().context("INVALID_DIRECTORY_PLAN")?;
        ensure!(
            parent.is_dir() && crate::alias::canonical(parent)? == crate::alias::logical(parent),
            "DIRECTORY_PARENT_CHANGED"
        );
        for p in &d.create {
            ensure!(
                fs::symlink_metadata(p).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound),
                "DIRECTORY_ALREADY_EXISTS"
            );
        }
    }
    Ok(())
}
pub(crate) fn create_directories(
    d: &Directory,
    mut record: impl FnMut(&Path) -> Result<()>,
) -> Result<()> {
    for p in &d.create {
        let parent = p.parent().context("INVALID_DIRECTORY_PLAN")?;
        ensure!(
            crate::alias::canonical(parent)? == crate::alias::logical(parent),
            "DIRECTORY_PARENT_CHANGED"
        );
        fs::create_dir(p).context("DIRECTORY_CREATE_FAILED")?;
        record(p)?;
    }
    Ok(())
}
pub(crate) fn location(paths: &Paths, id: &str) -> Result<PathBuf> {
    validate_id(id)?;
    Ok(paths
        .root
        .join(format!("{}/{id}.json", crate::layout::LAUNCHES)))
}
pub(crate) fn lock(paths: &Paths) -> Result<fs::File> {
    let dir = paths.root.join(crate::layout::LAUNCHES);
    private_dir(&dir)?;
    let f = lock_file(&dir.join("admission.lock"))?;
    f.lock_exclusive()?;
    Ok(f)
}
pub(crate) fn save(paths: &Paths, r: &mut Receipt) -> Result<()> {
    r.updated_at = daemon::now();
    let file = location(paths, &r.request.request_id)?;
    atomic_write(&file, &serde_json::to_vec_pretty(r)?)
}
pub fn status(paths: &Paths, id: &str) -> Result<Receipt> {
    let file = location(paths, id)?;
    ensure!(file.is_file(), "LAUNCH_NOT_FOUND");
    Ok(serde_json::from_slice(&fs::read(file)?)?)
}
pub(crate) fn reconcile_status(paths: &Paths, id: &str) -> Result<Receipt> {
    let r = status(paths, id)?;
    if r.inline.is_some() {
        crate::inline::settle_launch(paths, &r.request.request_id)?;
        return status(paths, id);
    }
    let now = daemon::now();
    // 1.76.0: never started and expired. The worker's claim runs under the same lock: one wins.
    if r.phase == "admitted" && r.expiry().is_none_or(|at| now >= at) {
        return change(paths, id, |c| c.gate(paths, &r.phase));
    }
    if now - r.updated_at > 10
        && r.worker
            .is_none_or(|w| crate::proc::identity::gone(w.pid, w.start))
        && let Some((phase, detail)) = crate::background::interrupted_launch(&r.phase)
        && worker_stopped(paths, id)?
    {
        // 1.68.1: a running recorded worker is only slow. `admitted` with none recorded: its
        // starter was killed before the worker ran (nothing was done); dispatch it once more.
        let redo = r.phase == "admitted" && r.worker.is_none();
        return change(paths, id, |current| {
            if current.phase == r.phase && current.updated_at == r.updated_at {
                if redo && spawn_worker(paths, current) {
                    return Ok(());
                }
                current.settle(paths, phase == "failed", detail.into())?;
            }
            Ok(())
        });
    }
    if provably_dead(paths, &r) {
        return change(paths, id, |c| {
            if c.phase == "uncertain" && c.updated_at == r.updated_at {
                c.settle(paths, true, SETTLED_DEAD.into())?;
            }
            Ok(())
        });
    }
    if !matches!(r.phase.as_str(), "attached" | "uncertain") {
        return Ok(r);
    }
    let session = catalog::list(paths)?.into_iter().find(|s| {
        s.id == id
            && r.session_id.as_deref() == Some(s.id.as_str())
            && r.conversation_id.as_deref() == Some(s.conversation_id.as_str())
            && r.generation.as_deref() == Some(s.generation().as_str())
            && r.request.account_id == format!("{}:{}", s.provider, s.account)
    });
    // Contract 1.63.0: the exact recorded provider process (pid + start time) exited before
    // it was ever observed running: the launch failed, the pane holds a shell.
    if session.as_ref().is_some_and(provider_exited) {
        return change(paths, id, |current| {
            if matches!(current.phase.as_str(), "attached" | "uncertain")
                && current.generation == r.generation
            {
                current.settle(paths, true, PROVIDER_EXITED.into())?;
            }
            Ok(())
        });
    }
    if !session.as_ref().is_some_and(|s| launch_observed(paths, s)) {
        return Ok(r);
    }
    // Positive observation only: never resend a host/provider command or refocus
    // a viewer. Generation is checked again while holding the admission lock.
    change(paths, id, |current| {
        if matches!(current.phase.as_str(), "attached" | "uncertain")
            && current.generation == r.generation
        {
            current.phase = "running".into();
            current.detail = Some("Exact provider process observed; no launch replay".into());
        }
        Ok(())
    })
}
/// No `launch-worker` holds the launch's worker lock.
fn worker_stopped(paths: &Paths, id: &str) -> Result<bool> {
    crate::background::worker_stopped(&location(paths, id)?.with_extension("worker.lock"))
}
/// Contract 1.73.1: the detail of an `uncertain` launch settled because it is provably dead.
pub const SETTLED_DEAD: &str = "settled: launch worker gone, no session was bound (a provider conversation may have been allocated with no turn); no live process carries the session id, the name is released. Nothing was started or sent by this step";
/// Contract 1.73.1: `uncertain`, and provably dead: the recorded worker (pid and start time) is
/// gone with its lock free, no conversation or catalog entry was bound, and no other live
/// process carries the request id. Anything unknown (no worker recorded, unreadable) is not.
fn provably_dead(paths: &Paths, r: &Receipt) -> bool {
    let id = &r.request.request_id;
    r.phase == "uncertain"
        && r.inline.is_none()
        && r.conversation_id.is_none()
        && r.session_id.is_none()
        && r.worker
            .is_some_and(|w| crate::proc::identity::gone(w.pid, w.start))
        && worker_stopped(paths, id).unwrap_or(false)
        && catalog::list(paths).is_ok_and(|l| !l.iter().any(|s| s.id == *id))
        && crate::proc::carries_session(id) == Some(false)
}
impl Receipt {
    /// Every launch failure ends here: `failed` frees the reserved name, `uncertain` keeps it.
    pub(crate) fn settle(&mut self, paths: &Paths, failed: bool, detail: String) -> Result<()> {
        if failed {
            catalog::release_reservation(paths, &self.request.request_id)?;
        }
        self.phase = if failed { "failed" } else { "uncertain" }.into();
        self.detail = Some(detail);
        Ok(())
    }
    /// 1.76.0: `expires_at`, else (an older writer) `created_at` + 600; with neither, expired.
    fn expiry(&self) -> Option<i64> {
        self.expires_at
            .or(self.created_at.map(|c| c + EXPIRY_SECONDS))
    }
    /// 1.76.0, the gate before a first start: still `phase` and expired settles `failed` with
    /// `LAUNCH_EXPIRED` (the name is freed) and reads Ok, so the caller's save persists it.
    fn gate(&mut self, paths: &Paths, phase: &str) -> Result<()> {
        if self.phase == phase && self.expiry().is_none_or(|at| daemon::now() >= at) {
            self.settle(paths, true, LAUNCH_EXPIRED.into())?;
        }
        Ok(())
    }
}
/// Contract 1.76.0: a launch not started this long after its commit never starts.
pub const EXPIRY_SECONDS: i64 = 600;
pub const LAUNCH_EXPIRED: &str = "LAUNCH_EXPIRED: the launch expired before it started; nothing was started and its name is not held";
/// Free reservations of `name` no receipt holds. Callers hold [`lock`], under which every
/// reserver saves its receipt before letting go: such a holder was killed or failed to save.
pub(crate) fn free_orphans(paths: &Paths, space: Option<&str>, name: &str) -> Result<()> {
    for held in catalog::reservation_holders(paths, space, name) {
        if location(paths, &held).is_ok_and(|f| f.try_exists().is_ok_and(|e| !e)) {
            catalog::release_reservation(paths, &held)?;
        }
    }
    Ok(())
}
pub(crate) fn change(
    paths: &Paths,
    id: &str,
    f: impl FnOnce(&mut Receipt) -> Result<()>,
) -> Result<Receipt> {
    let _lock = lock(paths)?;
    let mut r = status(paths, id)?;
    f(&mut r)?;
    save(paths, &mut r)?;
    Ok(r)
}
/// Resolve a requested Space with the visible-name fallback: an id that no longer exists
/// (HERDR or array restart) is found by its name, and a new-Space name that exists is
/// that Space. Unresolvable requests are left for validation to refuse.
pub(crate) fn normalize_space(list: &[Value], space: &Space) -> Space {
    match space {
        Space::Existing { id } => crate::external::hosting::resolve_space(list, id)
            .map_or_else(|| space.clone(), |id| Space::Existing { id }),
        Space::New { label } => crate::external::hosting::resolve_space(list, label)
            .map_or_else(|| space.clone(), |id| Space::Existing { id }),
    }
}
/// Normalize the requested Space (see [`normalize_space`]) and return the label the
/// session will live in: an existing Space's HERDR label, or the new Space's label.
/// None when an existing id is unknown (validation refuses it).
pub(crate) async fn resolve_space(host: &Host, space: &mut Space) -> Result<Option<String>> {
    let spaces = host_call(host, &["workspace", "list"]).await?;
    let list = spaces["workspaces"].as_array().context("HOST_PROTOCOL")?;
    *space = normalize_space(list, space);
    Ok(space_label(list, space))
}
/// The label of `space` in a HERDR `workspace list`.
pub(crate) fn space_label(list: &[Value], space: &Space) -> Option<String> {
    match space {
        Space::Existing { id } => list
            .iter()
            .find(|w| w["workspace_id"] == id.as_str())
            .and_then(|w| w["label"].as_str().map(str::to_owned)),
        Space::New { label } => Some(label.clone()),
    }
}
/// Contract 1.48.0: a canonical `<space>:<name>` must name the requested Space
/// (`SPACE_MISMATCH`); the request then carries the bare name, so every later step
/// (tab label, reservation, provider `--name`) and older readers see a bare name.
pub(crate) fn bare_request_name(name: &mut String, label: Option<&str>, known: bool) -> Result<()> {
    let parsed = catalog::parse_name(name)?;
    if known {
        catalog::scope::ensure_agrees(parsed, label, "pick that Space or use a bare name")?;
    }
    *name = parsed.name.to_owned();
    Ok(())
}
pub async fn host_call(host: &Host, args: &[&str]) -> Result<Value> {
    ensure!(
        fs::metadata(&host.socket)?.file_type().is_socket(),
        "HOST_SOCKET_UNAVAILABLE"
    );
    let mut command = tokio::process::Command::new("herdr");
    command
        .args(args)
        .env("HERDR_SOCKET_PATH", &host.socket)
        .env("HERDR_SESSION", &host.session)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(15), command.output())
        .await
        .context("HOST_RESPONSE_UNCERTAIN")??;
    ensure!(
        output.status.success(),
        "HOST_REJECTED: {}",
        String::from_utf8_lossy(&output.stderr)
            .chars()
            .take(300)
            .collect::<String>()
    );
    if output.stdout.is_empty() && args.starts_with(&["pane", "run"]) {
        return Ok(json!({"admitted":true}));
    }
    ensure!(
        output.stdout.len() <= 8 * 1024 * 1024,
        "HOST_RESPONSE_TOO_LARGE"
    );
    let body: Value = serde_json::from_slice(&output.stdout).context("HOST_PROTOCOL")?;
    ensure!(body.get("error").is_none(), "HOST_REJECTED");
    Ok(body.get("result").unwrap_or(&body).clone())
}
async fn validate(paths: &Paths, r: &Request, label: Option<&str>) -> Result<()> {
    shape(r)?;
    directory_check(&r.directory)?;
    catalog::check_name(paths, label, &r.name, &r.request_id).map_err(|e| {
        let mut held = catalog::reservation_holders(paths, label, &r.name).into_iter();
        match held.find(|id| status(paths, id).is_ok_and(|x| x.phase == "uncertain")) {
            Some(id) => anyhow::anyhow!("{e:#}; held by the uncertain launch {id}, which may have started a session (api abandon-operation --operation {id} --confirm {id} once nothing runs)"),
            None => e,
        }
    })?;
    let account = AccountRef::parse(&r.account_id)?;
    crate::accounts::ensure_available(paths, account.provider, &account.name)?;
    let state = daemon::call(paths, "status", json!({})).await?;
    let row = |key: &str| {
        state[key].as_array().and_then(|a| {
            a.iter()
                .find(|a| {
                    a["name"] == account.name.as_str()
                        && a["provider"].as_str().unwrap_or("codex") == account.provider.as_str()
                })
                .cloned()
        })
    };
    // Contract 1.77.0: a tagged account launches only tagged (and the reverse), sandboxed.
    match (&r.run_as, row("confined_accounts")) {
        (None, None) => ensure!(
            row("accounts").is_some_and(|a| a["enabled"] == true && a["auth_required"] == false),
            "ACCOUNT_UNAVAILABLE"
        ),
        (Some(who), Some(a)) => {
            ensure!(a["run_as"] == who.as_str(), "RUN_AS_MISMATCH");
            ensure!(a["enabled"] == true, "ACCOUNT_UNAVAILABLE");
            ops::require(
                r.hosted.is_none() && crate::provider::resolve::tagged_sessions(account.provider),
                "RUN_AS_UNSUPPORTED: tagged sessions are Claude terminal sessions in this release",
            )?;
            let table = crate::agent::required(paths)?;
            let mut writable = r.writable.clone();
            writable.push(r.directory.path.clone());
            crate::agent::validate_writable(&table, &table.user()?, &writable)?;
            crate::agent::ensure_clean(paths, None)?;
        }
        _ => bail!("RUN_AS_MISMATCH: run_as must match the account's tag"),
    }
    if let (None, Space::Existing { id }) = (&r.run_as, &r.space) {
        crate::agent::admit_untagged(paths, Some(id), &r.account_id, None, &r.request_id)?;
    }
    let spaces = host_call(&r.host, &["workspace", "list"]).await?;
    let spaces = spaces["workspaces"].as_array().context("HOST_PROTOCOL")?;
    match &r.space {
        Space::Existing { id } => ensure!(
            spaces.iter().any(|w| w["workspace_id"] == *id),
            "WORKSPACE_NOT_FOUND"
        ),
        Space::New { label } => ensure!(
            !spaces.iter().any(|w| w["label"] == *label),
            "WORKSPACE_NAME_EXISTS"
        ),
    }
    Ok(())
}
pub async fn api(paths: &Paths, command: Command) -> Result<Value> {
    if matches!(command, Command::List) {
        let mut records = Vec::new();
        for id in receipt_ids(paths)? {
            records.push(reconcile_status(paths, &id)?);
        }
        records.sort_by_key(|r| std::cmp::Reverse(r.updated_at));
        return Ok(json!(records));
    }
    if let Command::Status { request_id } = command {
        return Ok(serde_json::to_value(reconcile_status(paths, &request_id)?)?);
    }
    let bytes = crate::api::stdin_take(65537)?;
    ensure!(bytes.len() <= 65536, "REQUEST_TOO_LARGE");
    let r: Request = serde_json::from_slice(&bytes).context("INVALID_LAUNCH_REQUEST")?;
    let at = daemon::now() + EXPIRY_SECONDS;
    let by = (!matches!(command, Command::Validate)).then_some((at, at));
    admit(paths, r, by).await
}
/// Admit a parsed request by `(admit_by, expires_at)` (1.76.0; the receipt save commits), or with
/// None only validate it: the `api launch start` path, shared by the one-pass `session launch`
/// (contract 1.49.0). Returns the receipt, or `{"valid":true,...}` when validating.
pub(crate) async fn admit(paths: &Paths, mut r: Request, by: Option<(i64, i64)>) -> Result<Value> {
    normalize_directory(&mut r.directory);
    shape(&r)?;
    let label = resolve_space(&r.host, &mut r.space).await?;
    let known = label.is_some();
    bare_request_name(&mut r.name, label.as_deref(), known)?;
    // 1.73.1: a provably dead uncertain launch holding the name settles first (before the lock).
    for held in catalog::reservation_holders(paths, label.as_deref(), &r.name) {
        if held != r.request_id {
            let _ = reconcile_status(paths, &held);
        }
    }
    // The same request is never dispatched twice, even after a timeout.
    let lock = lock(paths)?;
    if location(paths, &r.request_id)?.try_exists()? {
        let existing = status(paths, &r.request_id)?;
        ensure!(existing.request == r, "REQUEST_ID_CONFLICT");
        drop(lock);
        let existing = serde_json::to_value(reconcile_status(paths, &r.request_id)?)?;
        let valid = json!({"valid":true,"request_id":r.request_id,"existing":existing});
        return Ok(if by.is_none() { valid } else { existing });
    }
    free_orphans(paths, label.as_deref(), &r.name)?;
    let Some((admit_by, expires_at)) = by else {
        drop(lock);
        validate(paths, &r, label.as_deref()).await?;
        return Ok(json!({"valid":true,"request_id":r.request_id}));
    };
    ensure!(daemon::now() < admit_by, "{LAUNCH_EXPIRED}");
    validate(paths, &r, label.as_deref()).await?;
    catalog::reserve_name(paths, label.as_deref(), &r.name, &r.request_id)?;
    let mut receipt = Receipt {
        version: 1,
        request: r,
        phase: "admitted".into(),
        detail: None,
        workspace_id: None,
        tab_id: None,
        pane_id: None,
        conversation_id: None,
        session_id: None,
        generation: None,
        created_directories: Vec::new(),
        created_at: Some(daemon::now()),
        updated_at: daemon::now(),
        inline: None,
        space_label: label,
        pane_reused: false,
        worker: None,
        expires_at: Some(expires_at),
    };
    save(paths, &mut receipt)?;
    if !spawn_worker(paths, &mut receipt) {
        let detail = "Worker could not start; no resources created";
        receipt.settle(paths, true, detail.into())?;
    }
    save(paths, &mut receipt)?;
    Ok(serde_json::to_value(receipt)?)
}
/// Start `launch-worker` (stderr: `<id>.worker.log`) and record it. Callers hold [`lock`].
fn spawn_worker(paths: &Paths, r: &mut Receipt) -> bool {
    let id = &r.request.request_id;
    let log = format!("{}/{id}.worker.log", crate::layout::LAUNCHES);
    let w = crate::background::self_worker(paths, &paths.root.join(log), &["launch-worker", id]);
    r.worker = w.and_then(|mut w| w.spawn_reaped()).ok();
    r.worker.is_some()
}
pub async fn worker(paths: &Paths, id: &str) -> Result<()> {
    // Owns only a new-launch request, never a provider supervisor; waits out a probe (1.68.1).
    let _worker = {
        let f = lock_file(&location(paths, id)?.with_extension("worker.lock"))?;
        f.lock_exclusive()?;
        f
    };
    let receipt = change(paths, id, |r| {
        ensure!(r.phase == "admitted", "LAUNCH_ALREADY_DISPATCHED");
        r.phase = "preparing".into();
        r.gate(paths, "preparing")
    })?;
    if receipt.phase != "preparing" {
        return Ok(());
    }
    if let Err(error) = prepare(paths, &receipt).await {
        change(paths, id, |r| {
            if !matches!(r.phase.as_str(), "running" | "complete" | "failed") {
                r.settle(paths, r.phase == "preparing", format!("{error:#}"))?;
            }
            Ok(())
        })?;
    }
    crate::api::refresh_active_snapshot(paths).await;
    Ok(())
}
async fn prepare(paths: &Paths, receipt: &Receipt) -> Result<()> {
    let r = &receipt.request;
    let id = &r.request_id;
    validate(paths, r, receipt.space_label.as_deref()).await?;
    if change(paths, id, |r| r.gate(paths, "preparing"))?.phase != "preparing" {
        return Ok(());
    }
    create_directories(&r.directory, |p| {
        change(paths, id, |r| {
            r.created_directories.push(p.to_path_buf());
            Ok(())
        })?;
        Ok(())
    })?;
    // Record uncertainty before the first external mutation: a lost reply is not rejection.
    let creating = change(paths, id, |r| {
        r.phase = "creating_terminal".into();
        r.gate(paths, "creating_terminal")
    })?;
    if creating.phase == "failed" {
        return Ok(());
    }
    // Contract 1.52.0: a same-named idle tab in the Space before a new one.
    let terminal = open_terminal(
        paths,
        &r.host,
        &r.space,
        &r.directory.path,
        &r.name,
        None,
        id,
    )
    .await?;
    let record = |t: &Terminal| {
        change(paths, id, |r| {
            r.workspace_id = Some(t.workspace.clone());
            r.tab_id = Some(t.tab.clone());
            r.pane_id = Some(t.pane.clone());
            r.pane_reused = t.reused.is_some();
            r.detail = t.reused.as_ref().map(|x| x.detail().to_owned());
            Ok(())
        })
    };
    record(&terminal)?;
    if matches!(r.space, Space::New { .. }) {
        host_call(&r.host, &["tab", "rename", &terminal.tab, &r.name]).await?;
    }
    // Wait for the chosen shell only (a new tab, or an idle pane picked for reuse).
    let ready = |pane: String| async move {
        for _ in 0..50 {
            let info = host_call(&r.host, &["pane", "process-info", "--pane", &pane]).await?;
            let i = &info["process_info"];
            if i["foreground_processes"].as_array().is_some_and(|p| {
                p.len() == 1
                    && p[0]["pid"] == i["shell_pid"]
                    && matches!(p[0]["name"].as_str(), Some("bash" | "sh" | "zsh" | "fish"))
            }) {
                return Ok(pane);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        anyhow::bail!("NEW_TERMINAL_NOT_READY")
    };
    // A reused pane was just seen idle; the re-check below is right before typing.
    let mut pane = terminal.pane.clone();
    if terminal.reused.is_none() {
        pane = ready(pane).await?;
    }
    // Re-checked right before typing: a reused pane that stopped being an idle shell
    // is left alone and a new tab opened instead.
    if let Some(fresh) = recheck(&r.host, &r.space, &r.directory.path, &r.name, &terminal).await? {
        record(&fresh)?;
        pane = ready(fresh.pane.clone()).await?;
    }
    let quote = crate::terminal::shell_quote;
    let exe = crate::provider::claude::hooks::executable()?;
    let command = format!(
        "cd -- {} && SESSIONSATION_HERDR_SESSION={} SESSIONSATION_LAUNCHER_BYPASS=1 {} --data-dir {} launch-run {}",
        quote(r.directory.path.to_str().unwrap()),
        quote(&r.host.session),
        quote(exe.to_str().context("INVALID_EXECUTABLE")?),
        quote(paths.root.to_str().context("INVALID_DATA_ROOT")?),
        quote(id)
    );
    change(paths, id, |r| {
        r.phase = "dispatching".into();
        Ok(())
    })?;
    host_call(&r.host, &["pane", "run", &pane, &command]).await?;
    // launch-run confirms exact pane identity before touching a provider.
    // Contract 1.49.1: time launch-run spends waiting for an account operation (bounded
    // by its own lock wait) does not use up the ack budget.
    let waiting_cap = u32::try_from(crate::accounts::launch_lock_wait().as_millis() / 100)
        .unwrap_or(u32::MAX)
        .saturating_add(300);
    let (mut ticks, mut waiting_ticks) = (0, 0);
    while ticks < ACK_WAIT_TICKS {
        let status = status(paths, id)?;
        if status.detail.as_deref() == Some(ACCOUNT_WAIT_DETAIL) && waiting_ticks < waiting_cap {
            waiting_ticks += 1;
        } else {
            ticks += 1;
        }
        if status.phase == "running" {
            return watch_launch_window(paths, id).await;
        }
        if status.phase == "attached" {
            let session = catalog::list(paths)?.into_iter().find(|s| s.id == *id);
            if session.as_ref().is_some_and(provider_exited) {
                change(paths, id, |r| {
                    if r.phase == "attached" {
                        r.phase = "failed".into();
                        r.detail = Some(PROVIDER_EXITED.into());
                    }
                    Ok(())
                })?;
                return Ok(());
            }
            if !session.as_ref().is_some_and(|s| launch_observed(paths, s)) {
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
            change(paths, id, |r| {
                r.phase = "running".into();
                Ok(())
            })?;
            return watch_launch_window(paths, id).await;
        }
        ensure!(status.phase != "failed", "PROVIDER_LAUNCH_FAILED");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    expire_ack(paths, id)
}
/// Contract 1.63.0: a launch whose provider process exits within this window after it was
/// first observed running failed (`PROVIDER_EXITED`) instead of staying `running`.
/// `SESSIONSATION_LAUNCH_EXIT_WINDOW_SECONDS` overrides it (`0` turns the watch off).
pub const LAUNCH_EXIT_WINDOW_SECONDS: u64 = 15;
/// The detail (and error code) of a launch whose provider process exited early.
pub const PROVIDER_EXITED: &str = "PROVIDER_EXITED: the provider process exited right after it started (for example after a folder-trust prompt); the terminal now holds a shell, not the provider. Nothing is typed into it; start the session again";
fn exit_window() -> Duration {
    let seconds = std::env::var("SESSIONSATION_LAUNCH_EXIT_WINDOW_SECONDS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(LAUNCH_EXIT_WINDOW_SECONDS);
    if seconds == 0 {
        return Duration::ZERO;
    }
    crate::timing::budget(Duration::from_secs(seconds))
}
/// The session's exact recorded provider process (pid and start time) is gone.
pub(crate) fn provider_exited(s: &catalog::Session) -> bool {
    s.attachment
        .as_ref()
        .is_some_and(|a| crate::external::attachment_definitely_gone(a.pid, a.process_start))
}
/// After `running`: watch the exact provider process for the launch window. An exit turns the
/// receipt `failed` with `PROVIDER_EXITED` (the session entry stays, as a stopped session).
async fn watch_launch_window(paths: &Paths, id: &str) -> Result<()> {
    let deadline = std::time::Instant::now() + exit_window();
    while std::time::Instant::now() < deadline {
        let session = catalog::list(paths)?.into_iter().find(|s| s.id == *id);
        if session.as_ref().is_some_and(provider_exited) {
            change(paths, id, |r| {
                if r.phase == "running" {
                    r.phase = "failed".into();
                    r.detail = Some(PROVIDER_EXITED.into());
                }
                Ok(())
            })?;
            return Ok(());
        }
        tokio::time::sleep(crate::timing::scaled(Duration::from_millis(250))).await;
    }
    Ok(())
}
/// Wait (100 ms ticks) for launch-run to acknowledge: 120 s, tolerant of a loaded host.
const ACK_WAIT_TICKS: u32 = 1200;
const NEVER_STARTED: &str = "LAUNCH_RUN_NEVER_STARTED: provider was not started";
/// The ack wait ran out, decided atomically against `run()`'s claim. While the phase is still
/// `dispatching`, launch-run never claimed it and (it requires `dispatching`) can never start
/// the provider: certain failure, name released. Otherwise the outcome stays uncertain.
fn expire_ack(paths: &Paths, id: &str) -> Result<()> {
    let mut never_started = false;
    change(paths, id, |r| {
        if r.phase == "dispatching" {
            r.settle(paths, true, NEVER_STARTED.into())?;
            never_started = true;
        }
        Ok(())
    })?;
    if never_started {
        anyhow::bail!("{NEVER_STARTED}");
    }
    anyhow::bail!("LAUNCH_ACK_UNCERTAIN")
}
/// Detail of a launch waiting in `starting_provider` for an account operation (1.49.1).
pub const ACCOUNT_WAIT_DETAIL: &str = "waiting for an account operation (such as an archive) to finish; nothing has been started (ACCOUNT_BUSY wait)";

/// Record why the launch is waiting (best effort; never fails the launch).
pub(crate) fn note_account_wait(paths: &Paths, id: &str) {
    let _ = change(paths, id, |r| {
        if r.phase == "starting_provider" {
            r.detail = Some(ACCOUNT_WAIT_DETAIL.into());
        }
        Ok(())
    });
}
pub(crate) fn clear_account_wait(paths: &Paths, id: &str) {
    let _ = change(paths, id, |r| {
        if r.detail.as_deref() == Some(ACCOUNT_WAIT_DETAIL) {
            r.detail = None;
        }
        Ok(())
    });
}

tokio::task_local! {
    /// Within `launch-run`: whether the provider path has reached its first external
    /// mutation (true) or proved it is still before it (false).
    static PROVIDER_MAY_START: std::cell::Cell<bool>;
}
/// Called by a provider path right before its first external mutation.
pub(crate) fn provider_may_start() {
    let _ = PROVIDER_MAY_START.try_with(|c| c.set(true));
}

/// The one stderr line launch-run prints before exiting non-zero.
pub fn failure_line(error: &anyhow::Error) -> String {
    format!("sessionsation launch failed: {error:#}")
}

/// A launch-run failure. Before any provider mutation it is certain: `failed`, name
/// released. Once a provider start may have happened it stays `uncertain`.
fn settle_run_failure(
    paths: &Paths,
    id: &str,
    error: &anyhow::Error,
    may_have_started: bool,
) -> Result<()> {
    change(paths, id, |r| {
        if matches!(
            r.phase.as_str(),
            "running" | "complete" | "failed" | "abandoned"
        ) {
            return Ok(());
        }
        let failed = !may_have_started && r.phase == "starting_provider" && r.session_id.is_none();
        r.settle(paths, failed, format!("{error:#}"))
    })?;
    Ok(())
}

pub async fn run(paths: &Paths, id: &str) -> Result<()> {
    let receipt = change(paths, id, |r| {
        if r.phase != "dispatching" {
            eprintln!(
                "sessionsation: launch {id} is in phase '{}', not 'dispatching'; the provider was NOT started by this command (LAUNCH_ALREADY_DISPATCHED)",
                r.phase
            );
        }
        ensure!(r.phase == "dispatching", "LAUNCH_ALREADY_DISPATCHED");
        crate::resume::ensure_host_pane(r.pane_id.as_ref(), &r.request.host.session)?;
        r.phase = "starting_provider".into();
        Ok(())
    })?;
    if let Some(mode) = receipt.request.permissions {
        crate::config::override_launch_permissions(mode);
    }
    let account = match AccountRef::parse(&receipt.request.account_id) {
        Ok(account) => account,
        Err(error) => {
            settle_run_failure(paths, id, &error, false)?;
            return Err(error);
        }
    };
    // Codex marks its first provider mutation (`provider_may_start`); other providers
    // do not, so any failure of theirs stays `uncertain` as before.
    let marks_start = ops::facts(account.provider).supervised;
    let started = std::cell::Cell::new(!marks_start);
    let (result, started) = PROVIDER_MAY_START
        .scope(started, async {
            let result = start_provider(paths, id, &receipt, account).await;
            (result, PROVIDER_MAY_START.with(|c| c.get()))
        })
        .await;
    if let Err(error) = result {
        settle_run_failure(paths, id, &error, started)?;
        return Err(error);
    }
    Ok(())
}
async fn start_provider(
    paths: &Paths,
    id: &str,
    receipt: &Receipt,
    account: AccountRef,
) -> Result<()> {
    let options = model_options(
        receipt.request.model.as_deref(),
        receipt.request.reasoning_effort.as_deref(),
    );
    crate::provider::dispatch::start_new(
        paths,
        account.provider,
        &account.name,
        id,
        &receipt.request.name,
        &options,
        receipt
            .request
            .hosted
            .as_ref()
            .map(|h| h.permission_mode.clone()),
    )
    .await
}
pub fn attached(
    paths: &Paths,
    id: &str,
    conversation: &str,
    attachment: Option<catalog::Attachment>,
) -> Result<catalog::Session> {
    let receipt = status(paths, id)?;
    let account = AccountRef::parse(&receipt.request.account_id)?;
    // Native providers resume by directory; Codex keeps its directory out of the catalog.
    let directory = crate::provider::native::is_native(account.provider)
        .then(|| receipt.request.directory.path.to_str())
        .flatten();
    let session = catalog::complete_reserved(
        paths,
        id,
        receipt.space_label.as_deref(),
        &receipt.request.name,
        account.provider,
        &account.name,
        conversation,
        directory,
        attachment,
    )?;
    change(paths, id, |r| {
        r.phase = "attached".into();
        r.conversation_id = Some(conversation.into());
        r.session_id = Some(session.id.clone());
        r.generation = Some(session.generation());
        Ok(())
    })?;
    // Contract 1.77.0: a launch that consumed a `lead-rebind --reserve` becomes LEAD.
    crate::agent::bind_reserved(paths, id, &session.id)?;
    Ok(session)
}
/// Operator abandon of a launch left `uncertain` whose worker has stopped (terminal; starts and
/// sends nothing). Refused while a catalog session with the request id exists or the launch's
/// pane still hosts anything but an idle shell. Releases the reserved name.
pub async fn abandon(paths: &Paths, id: &str, confirm: &str) -> Result<Value> {
    ensure!(id == confirm, "CONFIRMATION_MISMATCH");
    let r = status(paths, id)?;
    crate::resume::ensure_unsettled(&r.phase)?;
    ensure!(r.phase == "uncertain", "OPERATION_NOT_STUCK");
    ensure!(worker_stopped(paths, id)?, "OPERATION_WORKER_ACTIVE");
    ensure!(
        !catalog::list(paths)?.iter().any(|s| s.id == id),
        "SESSION_EXISTS"
    );
    if let Some(pane) = &r.pane_id {
        match host_call(&r.request.host, &["pane", "process-info", "--pane", pane]).await {
            Ok(info) => {
                let i = &info["process_info"];
                let idle = i["foreground_processes"].as_array().is_some_and(|p| {
                    p.is_empty()
                        || (p.len() == 1
                            && p[0]["pid"] == i["shell_pid"]
                            && matches!(
                                p[0]["name"].as_str(),
                                Some("bash" | "sh" | "zsh" | "fish")
                            ))
                });
                ensure!(idle, "SESSION_PROCESS_LIVE");
            }
            Err(e) => {
                let m = format!("{e:#}").to_lowercase();
                ensure!(
                    m.contains("not found") || m.contains("no such"),
                    "SESSION_STATE_UNVERIFIED"
                );
            }
        }
    }
    let done = change(paths, id, |c| {
        ensure!(c.phase == "uncertain", "OPERATION_NOT_STUCK");
        let detail =
            "Abandoned by the operator from 'uncertain'. Nothing was started or sent by this step.";
        c.settle(paths, true, detail.into())?;
        c.phase = "abandoned".into();
        Ok(())
    })?;
    let mut v = serde_json::to_value(done)?;
    v["abandoned_from"] = json!("uncertain");
    Ok(v)
}
/// Positive provider-specific evidence that the recorded process runs the session.
pub(crate) fn launch_observed(paths: &Paths, s: &catalog::Session) -> bool {
    match ProviderId::parse(&s.provider) {
        Ok(p) if ops::facts(p).supervised => {
            crate::external::new_launch_observed(paths, s).unwrap_or(false)
        }
        Ok(_) => crate::provider::native::launch_observed(s),
        Err(_) => false,
    }
}

// ------------------------------------------------- admitted sessions (contract 1.66.0)

/// Launch phases in which the session may still start: the catalog has no entry for it yet
/// (or, `uncertain`, whether a provider started is unknown).
const PENDING: [&str; 6] = [
    "admitted",
    "preparing",
    "creating_terminal",
    "dispatching",
    "starting_provider",
    "uncertain",
];
/// `availability_reason` of a launching row; the launch phase follows the colon.
pub const LAUNCHING: &str = "LAUNCHING";
use crate::messaging::claude_steer::typing::code;
/// The `availability_reason` codes: launching, running without a conversation, and a
/// launched session whose provider process is no longer running.
pub(crate) fn availability_reasons() -> [&'static str; 3] {
    [
        LAUNCHING,
        code(crate::provider::claude::NO_CONVERSATION_YET),
        code(PROVIDER_EXITED),
    ]
}
/// The refusal for an operation on a session whose launch has not settled (retryable).
pub const SESSION_LAUNCHING: &str = "SESSION_LAUNCHING: the launch of this session has not finished; retry after api launch status shows running or failed";

/// The request ids of the retained launch receipts, in journal order.
fn receipt_ids(paths: &Paths) -> Result<Vec<String>> {
    let dir = paths.root.join(crate::layout::LAUNCHES);
    if !dir.is_dir() {
        return Ok(vec![]);
    }
    Ok(crate::paths::journal_paths(&dir)?
        .into_iter()
        .filter(|entry| entry.is_file())
        .filter_map(|entry| Some(entry.file_stem()?.to_str()?.to_owned()))
        .filter(|id| uuid::Uuid::parse_str(id).is_ok())
        .collect())
}
/// Every readable launch receipt (unreadable ones are skipped; this is a projection).
fn receipts(paths: &Paths) -> Vec<Receipt> {
    receipt_ids(paths)
        .unwrap_or_default()
        .iter()
        .filter_map(|id| status(paths, id).ok())
        .collect()
}
/// The catalog session id a receipt admitted (the request id, also before attach).
fn admitted_id(r: &Receipt) -> &str {
    r.session_id.as_deref().unwrap_or(&r.request.request_id)
}
/// A launch of `id` that has not settled and has no catalog entry yet, if any.
pub(crate) fn pending(paths: &Paths, id: &str) -> Option<Receipt> {
    let r = status(paths, id).ok()?;
    (PENDING.contains(&r.phase.as_str()) && catalog::find(paths, id).is_err()).then_some(r)
}
/// The HERDR pane Sessionsation's own launch of session `id` ran in (`herdr/<server>/<pane>`).
pub(crate) fn launched_pane(paths: &Paths, id: &str) -> Option<String> {
    let r = status(paths, id).ok()?;
    if r.inline.is_some() || admitted_id(&r) != id {
        return None;
    }
    crate::terminal::herdr_target(&r.request.host.session, r.pane_id.as_deref()?).ok()
}

/// Contract 1.66.0: a session admitted by a launch never disappears from `state`. Every row
/// gets `availability_reason` (`NO_CONVERSATION_YET`, `PROVIDER_EXITED`, `LAUNCHING: <phase>`
/// or null), and with `include_launching` a launch with no catalog entry yet is listed as
/// `availability:"launching"` until it settles.
pub(crate) fn annotate_availability(paths: &Paths, rows: &mut Vec<Value>, include_launching: bool) {
    let all = receipts(paths);
    let launched: std::collections::BTreeSet<&str> = all
        .iter()
        .filter(|r| r.inline.is_none() && r.pane_id.is_some())
        .map(admitted_id)
        .collect();
    for row in rows.iter_mut() {
        let id = row["id"].as_str().unwrap_or_default();
        let no_conversation = row["discovery_warnings"].as_array().is_some_and(|w| {
            w.iter().any(|w| {
                w.as_str().is_some_and(|w| {
                    w.starts_with(code(crate::provider::claude::NO_CONVERSATION_YET))
                })
            })
        });
        let reason = match row["availability"].as_str().unwrap_or_default() {
            "running" if no_conversation => {
                Some(code(crate::provider::claude::NO_CONVERSATION_YET))
            }
            "stopped" | "stale" | "saved" | "unavailable" if launched.contains(id) => {
                Some(code(PROVIDER_EXITED))
            }
            _ => None,
        };
        row["availability_reason"] = json!(reason);
    }
    if !include_launching {
        return;
    }
    for r in all.iter().filter(|r| PENDING.contains(&r.phase.as_str())) {
        let id = admitted_id(r);
        if rows.iter().any(|row| row["id"] == id) || catalog::find(paths, id).is_ok() {
            continue;
        }
        rows.push(launching_row(r));
    }
}
/// The `state` row of a launch that has no catalog entry yet. Nothing can be done to it but
/// wait: every capability is false with `SESSION_LAUNCHING`.
fn launching_row(r: &Receipt) -> Value {
    let account = AccountRef::parse(&r.request.account_id).ok();
    let provider = account.as_ref().map(|a| a.provider.as_str());
    let account = account.as_ref().map(|a| a.name.clone());
    let canonical = r
        .space_label
        .as_deref()
        .filter(|s| !s.contains(':'))
        .map(|s| format!("{s}:{}", r.request.name));
    let keys = [
        "rename",
        "move_space",
        "resume",
        "change_directory",
        "move_project",
        "switch_account",
        "restart",
        "stop",
        "archive",
        "delete",
        "add_to_herdr",
        "auto_recover",
        "auto_start",
    ];
    let capabilities: serde_json::Map<String, Value> =
        keys.iter().map(|k| ((*k).into(), json!(false))).collect();
    let reasons: serde_json::Map<String, Value> = keys
        .iter()
        .map(|k| ((*k).into(), json!(code(SESSION_LAUNCHING))))
        .collect();
    let host = |pane: &str| crate::terminal::herdr_target(&r.request.host.session, pane).ok();
    json!({"id":r.request.request_id,"name":r.request.name,"space":r.space_label,"canonical":canonical,
        "provider":provider,"account":account,"account_id":r.request.account_id,
        "conversation_id":r.conversation_id,"revision":1,"generation":null,"attachment":null,
        "availability":"launching","availability_reason":format!("{LAUNCHING}: {}",r.phase),
        "archived":false,"directory":r.request.directory.path,"model":null,
        "pending_questions":[],"pending_operations":[],"discovery_warnings":[],
        "launch":{"request_id":r.request.request_id,"phase":r.phase,"detail":r.detail,
            "pane":r.pane_id.as_deref().and_then(host),"created_at":r.created_at,"updated_at":r.updated_at},
        "capabilities":capabilities,"capability_reasons":reasons})
}

/// The terminal a start or resume runs in: a new tab (or new Space's shell), or an idle
/// pane picked for reuse (contract 1.52.0).
pub(crate) struct Terminal {
    pub pane: String,
    pub tab: String,
    pub workspace: String,
    pub reused: Option<crate::pane_reuse::Reuse>,
}
pub(crate) fn herdr(host: &Host) -> crate::pane_reuse::Herdr<'_> {
    crate::pane_reuse::Herdr {
        session: &host.session,
        socket: Some(&host.socket),
    }
}
/// An idle pane in an existing Space (see `pane_reuse`: the resumed `session`'s recorded
/// pane, then a same-named single-pane tab), claimed for `owner`; else a new terminal.
pub(crate) async fn open_terminal(
    paths: &Paths,
    host: &Host,
    space: &Space,
    directory: &Path,
    name: &str,
    session: Option<&str>,
    owner: &str,
) -> Result<Terminal> {
    if let Space::Existing { id } = space
        && let Some(reuse) = crate::pane_reuse::find(paths, &herdr(host), id, name, session, owner)
        && let Some(tab) = reuse.tab.clone()
    {
        crate::pane_reuse::label(&herdr(host), &reuse, name);
        return Ok(Terminal {
            pane: reuse.pane.clone(),
            tab,
            workspace: reuse.workspace.clone(),
            reused: Some(reuse),
        });
    }
    new_terminal(host, space, directory, name).await
}
pub(crate) async fn new_terminal(
    host: &Host,
    space: &Space,
    directory: &Path,
    name: &str,
) -> Result<Terminal> {
    let created = create_terminal(host, space, directory, name).await?;
    let text = |v: &Value, code: &'static str| v.as_str().map(str::to_owned).context(code);
    let pane = text(&created["root_pane"]["pane_id"], "HOST_PANE_ID_MISSING")?;
    let tab = text(&created["tab"]["tab_id"], "HOST_TAB_ID_MISSING")?;
    let workspace =
        text(&created["tab"]["workspace_id"], "HOST_WORKSPACE_ID_MISSING").or_else(|_| {
            text(
                &created["workspace"]["workspace_id"],
                "HOST_WORKSPACE_ID_MISSING",
            )
        })?;
    if let Space::Existing { id } = space {
        ensure!(*id == workspace, "HOST_WRONG_WORKSPACE");
    }
    Ok(Terminal {
        pane,
        tab,
        workspace,
        reused: None,
    })
}
/// Right before typing: a reused pane that is no longer an idle shell (the same test as
/// at selection) is left alone and replaced by a new terminal. `None`: keep `terminal`.
pub(crate) async fn recheck(
    host: &Host,
    space: &Space,
    directory: &Path,
    name: &str,
    terminal: &Terminal,
) -> Result<Option<Terminal>> {
    if terminal.reused.is_none() || crate::pane_reuse::pane_idle(&herdr(host), &terminal.pane) {
        return Ok(None);
    }
    Ok(Some(new_terminal(host, space, directory, name).await?))
}

pub(crate) async fn create_terminal(
    host: &Host,
    space: &Space,
    directory: &Path,
    name: &str,
) -> Result<Value> {
    let env = "SESSIONSATION_LAUNCHER_BYPASS=1";
    let created = match space {
        Space::Existing { id: workspace } => {
            host_call(
                host,
                &[
                    "tab",
                    "create",
                    "--workspace",
                    workspace,
                    "--cwd",
                    directory.to_str().context("INVALID_DIRECTORY")?,
                    "--label",
                    name,
                    "--env",
                    env,
                    "--no-focus",
                ],
            )
            .await?
        }
        Space::New { label } => {
            host_call(
                host,
                &[
                    "workspace",
                    "create",
                    "--cwd",
                    directory.to_str().context("INVALID_DIRECTORY")?,
                    "--label",
                    label,
                    "--env",
                    env,
                    "--no-focus",
                ],
            )
            .await?
        }
    };
    Ok(created)
}

#[cfg(test)]
mod tests;
