//! One-pass `api session launch` (contract 1.49.0): start a Codex or Claude session with an
//! exact model and effort, verify both from the session itself, then deliver the brief, and
//! report all of it in ONE record keyed by the request id.
//!
//! The terminal, provider start, name reservation and uncertainty handling are exactly
//! `api launch`'s ([`crate::launch::admit`]); the launch request carries only fields older
//! binaries know (`model`, `reasoning_effort`), so receipts stay readable after a rollback.
//! The brief, its delivery and the verification live only in this journal
//! (`operations/session-launches/<request_id>.json`, the brief bytes in `<request_id>.brief`,
//! mode 0600, removed once the record is terminal).
//!
//! The brief is held by Sessionsation until the model (and effort, when requested) is
//! verified, so a session on the wrong model never receives it: Claude through an ordinary
//! terminal-input send, Codex as an ordinary public send. Claude's initial-prompt delivery
//! (`--brief-delivery initial-prompt`) is an explicit opt-in: it is faster, but the brief is
//! handed to Claude before the model can be verified. Codex accepts the same flag (1.61.0) and
//! treats it as `first_turn` (still held until the model is verified); the record says so.
use crate::{
    launch,
    paths::{Paths, lock_file, private_dir},
    provider::{
        AccountRef,
        ops::{self, ModelGrammar},
    },
    record::Journal,
    session_model::{self, Observed},
};
use anyhow::{Context, Result, ensure};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    io::Read,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

pub const DEFAULT_DEADLINE: i64 = 300;
pub const MIN_DEADLINE: i64 = 30;
pub const MAX_DEADLINE: i64 = 1800;
pub const MAX_WAIT: u64 = 1800;
const MAX_BRIEF_ATTEMPTS: u32 = 5;
const RETRY_SECONDS: i64 = 5;
/// A one-pass launch's admit-by, from its record's creation.
const ADMIT_GRACE_SECONDS: i64 = 120;
pub const CLAUDE_INITIAL_MAX: usize = 32768;
pub const CLAUDE_HELD_MAX: usize = 8192;
pub const CODEX_MAX: usize = 16384;

const TERMINAL: &[&str] = &["complete", "failed", "cancelled"];

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Brief {
    /// `held` (Claude, default), `initial_prompt` (Claude, opt-in) or `first_turn` (Codex)
    delivery: String,
    /// Contract 1.61.0: the delivery the caller asked for when it differs from `delivery`
    /// (Codex `initial-prompt` runs as `first_turn`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    requested_delivery: Option<String>,
    /// pending | held | handed_to_provider | sending | delivered | not_sent | delivery_unknown
    state: String,
    sha256: String,
    bytes: usize,
    attempts: u32,
    message_id: Option<String>,
    #[serde(default)]
    message_ids: Vec<String>,
    receipt_state: Option<String>,
    reason: Option<String>,
    #[serde(default)]
    next_attempt_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Record {
    schema_version: u32,
    id: String,
    /// The request as given (before Space and name normalization), for idempotency.
    request: launch::Request,
    provider: String,
    brief: Brief,
    model_requested: String,
    effort_requested: Option<String>,
    observed: Option<Observed>,
    model_confirmed: bool,
    effort_confirmed: bool,
    /// admitted | launching | verifying_model | delivering_brief | complete | failed | cancelled
    phase: String,
    reason: Option<String>,
    detail: Option<String>,
    session_id: Option<String>,
    conversation_id: Option<String>,
    created_at: i64,
    updated_at: i64,
    deadline_at: i64,
}
impl Record {
    fn terminal(&self) -> bool {
        TERMINAL.contains(&self.phase.as_str())
    }
}

crate::record::journal!(
    Record,
    SESSION_LAUNCHES,
    LOCK = Some(crate::layout::SESSION_LAUNCHES_LOCK),
    STAMP_ON_SAVE = false;
    fn check_id(id: &str) -> Result<()> {
        uuid::Uuid::parse_str(id).context("INVALID_REQUEST_ID")?;
        Ok(())
    }
);
fn brief_file(paths: &Paths, id: &str) -> Result<PathBuf> {
    Ok(Record::file(paths, id)?.with_extension("brief"))
}
pub fn exists(paths: &Paths, id: &str) -> bool {
    Record::exists(paths, id)
}
/// [`Journal::change`] with an infallible edit.
fn update(paths: &Paths, id: &str, edit: impl FnOnce(&mut Record) -> bool) -> Result<Record> {
    Record::change(paths, id, |r| Ok(edit(r)))
}
/// 1.76.0: under the record lock, `admitted` becomes `launching` once the launch receipt (the
/// commit) exists, so `admitted` always means no receipt and nothing claimed.
fn promote(paths: &Paths, id: &str) -> Result<Record> {
    let receipt = launch::location(paths, id)?;
    Record::change(paths, id, |r| {
        let committed = r.phase == "admitted" && receipt.try_exists()?;
        if committed {
            r.phase = "launching".into();
        }
        Ok(committed)
    })
}
/// `admit` failed. Nothing committed (no receipt) or another request's receipt: the refusal
/// is the answer, and the record and brief go. A launch this call committed keeps both (1.76.0).
fn refused(paths: &Paths, id: &str, e: anyhow::Error) -> Result<()> {
    let conflict = e.to_string().starts_with("REQUEST_ID_CONFLICT");
    if conflict || !launch::location(paths, id)?.try_exists()? {
        let _ = fs::remove_file(brief_file(paths, id)?);
        let _ = fs::remove_file(Record::file(paths, id)?);
        return Err(e);
    }
    Ok(())
}
/// 1.76.0: `admit`'s `(admit_by, expires_at)` for a record.
fn bounds(r: &Record) -> Option<(i64, i64)> {
    let expires = r.deadline_at.min(r.created_at + launch::EXPIRY_SECONDS);
    Some((r.created_at + ADMIT_GRACE_SECONDS, expires))
}
fn end(paths: &Paths, id: &str, phase: &str, reason: &str, detail: Option<String>) {
    let _ = update(paths, id, |r| {
        if r.terminal() {
            return false;
        }
        r.phase = phase.into();
        r.reason = Some(reason.into());
        if detail.is_some() {
            r.detail = detail;
        }
        if matches!(r.brief.state.as_str(), "pending" | "held") {
            r.brief.state = "not_sent".into();
        }
        true
    });
    if let Ok(f) = brief_file(paths, id) {
        let _ = fs::remove_file(f);
    }
}

fn public(paths: &Paths, r: &Record) -> Value {
    let promoted = promote(paths, &r.id).ok();
    let r = promoted.as_ref().unwrap_or(r);
    let session = r
        .session_id
        .as_deref()
        .and_then(|id| crate::catalog::find(paths, id).ok());
    let receipt = launch::status(paths, &r.id).ok();
    let observed = r.observed.as_ref();
    json!({"id":r.id,"kind":"session_launch","request_id":r.id,"phase":r.phase,"terminal":r.terminal(),
        "reason":r.reason,"detail":r.detail,"provider":r.provider,"account_id":r.request.account_id,
        "session_id":r.session_id,"provider_conversation_id":r.conversation_id,
        "generation":session.as_ref().map(|s| s.generation()),
        "space":session.as_ref().and_then(|s| s.space.clone()),
        "name":session.as_ref().map(|s| s.name.clone()),
        "launch":receipt.as_ref().map(|x| json!({"phase":x.phase,"detail":x.detail,"workspace_id":x.workspace_id,"tab_id":x.tab_id,"pane_id":x.pane_id})),
        "model":{"requested":r.model_requested,"applied":observed.map(|o| o.model.clone()),"confirmed":r.model_confirmed,
            "source":observed.map(|o| o.source.clone()),"observed_at":observed.map(|o| o.observed_at)},
        "effort":{"requested":r.effort_requested,"applied":observed.and_then(|o| o.effort.clone()),"confirmed":r.effort_confirmed},
        "brief":{"delivery":r.brief.delivery,"requested_delivery":r.brief.requested_delivery,"state":r.brief.state,"sha256":r.brief.sha256,"bytes":r.brief.bytes,
            "attempts":r.brief.attempts,"message_id":r.brief.message_id,"message_ids":r.brief.message_ids,
            "receipt_state":r.brief.receipt_state,"reason":r.brief.reason},
        "created_at":r.created_at,"updated_at":r.updated_at,"deadline_at":r.deadline_at,
        "can_cancel":!r.terminal() && matches!(r.brief.state.as_str(),"pending"|"held"),
        "can_respond":false,"can_recover":false})
}

pub struct Args {
    pub space: String,
    pub create_space: bool,
    pub name: String,
    pub account: String,
    pub model: String,
    pub effort: Option<String>,
    pub brief_file: PathBuf,
    pub when_ready: bool,
    pub initial_prompt: bool,
    pub directory: Option<PathBuf>,
    pub create_directory: bool,
    pub run_as: Option<String>,
    pub writable: Vec<PathBuf>,
    pub permissions: Option<crate::config::LaunchPermissions>,
    pub herdr_session: Option<String>,
    pub herdr_socket: Option<PathBuf>,
    pub request_id: Option<String>,
    pub deadline: Option<i64>,
    pub wait: Option<u64>,
    pub dry_run: bool,
}

fn read_brief(path: &Path) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    if path == Path::new("-") {
        std::io::stdin().take(65537).read_to_end(&mut bytes)?;
    } else {
        let meta = fs::metadata(path).context("INVALID_ARGUMENT: --brief-file is not readable")?;
        ensure!(
            meta.is_file(),
            "INVALID_ARGUMENT: --brief-file is not a regular file"
        );
        fs::File::open(path)?.take(65537).read_to_end(&mut bytes)?;
    }
    ensure!(bytes.len() <= 65536, "INPUT_TOO_LARGE");
    Ok(bytes)
}

/// Brief rules per delivery (checked before anything is created).
fn check_brief(bytes: &[u8], delivery: &str, paths: &Paths) -> Result<String> {
    let text = String::from_utf8(bytes.to_vec())
        .map_err(|_| anyhow::anyhow!("INVALID_ARGUMENT: the brief is not UTF-8"))?;
    ensure!(
        !text.trim().is_empty() && !text.contains('\0'),
        "INVALID_ARGUMENT: the brief is empty or contains NUL"
    );
    match delivery {
        "initial_prompt" => {
            ensure!(text.len() <= CLAUDE_INITIAL_MAX, "INPUT_TOO_LARGE");
            ensure!(
                !text.trim_start().starts_with(['/', '!', '#']),
                "INVALID_ARGUMENT: an initial prompt starting with / ! or # would run as a command"
            );
        }
        "held" => {
            ensure!(
                crate::messaging::claude_steer::terminal::enabled(paths),
                "{}",
                crate::messaging::claude_steer::terminal::DISABLED
            );
            ensure!(text.len() <= CLAUDE_HELD_MAX, "TERMINAL_TEXT_TOO_LONG");
            crate::messaging::claude_steer::terminal::deliverable(&text)?;
        }
        _ => ensure!(text.len() <= CODEX_MAX, "INPUT_TOO_LARGE"),
    }
    Ok(text)
}

use crate::generation::hex as sha;

/// Build the launch request from the flags (no I/O beyond the directory check).
fn request(args: &Args, id: &str) -> Result<launch::Request> {
    let socket = args
        .herdr_socket
        .clone()
        .or_else(|| std::env::var_os("HERDR_SOCKET_PATH").map(PathBuf::from))
        .context("INVALID_ARGUMENT: --herdr-socket is required outside a HERDR pane")?;
    let session = args
        .herdr_session
        .clone()
        .or_else(|| crate::terminal::herdr_session_from(|k| std::env::var(k).ok()))
        .context("INVALID_ARGUMENT: --herdr-session is required outside a HERDR pane")?;
    let wanted = match &args.directory {
        Some(d) => d.clone(),
        None => std::env::current_dir()?,
    };
    ensure!(wanted.is_absolute(), "INVALID_DIRECTORY");
    let directory = if wanted.is_dir() {
        launch::Directory {
            // Contract 1.54.0: a new directory takes the alias spelling.
            path: crate::alias::canonical(&wanted)?,
            create: vec![],
            confirmed_existing: true,
        }
    } else {
        ensure!(
            args.create_directory,
            "DIRECTORY_CONFIRMATION_REQUIRED: the directory does not exist (add --create-directory)"
        );
        // Missing components from the first missing one down to the target.
        let mut create = vec![];
        let mut p = wanted.as_path();
        while !p.exists() {
            create.push(p.to_path_buf());
            p = p.parent().context("INVALID_DIRECTORY")?;
        }
        create.reverse();
        launch::Directory {
            path: wanted.clone(),
            create,
            confirmed_existing: false,
        }
    };
    Ok(launch::Request {
        version: 1,
        request_id: id.to_owned(),
        account_id: args.account.clone(),
        name: args.name.clone(),
        host: launch::Host { session, socket },
        space: if args.create_space {
            launch::Space::New {
                label: args.space.clone(),
            }
        } else {
            launch::Space::Existing {
                id: args.space.clone(),
            }
        },
        directory,
        hosted: None,
        permissions: args.permissions,
        model: Some(args.model.clone()),
        reasoning_effort: args.effort.clone(),
        run_as: args.run_as.clone(),
        writable: args.writable.clone(),
    })
}

pub async fn launch(paths: &Paths, args: Args) -> Result<Value> {
    let id = args
        .request_id
        .clone()
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    ensure!(
        uuid::Uuid::parse_str(&id).is_ok_and(|u| u.to_string() == id),
        "INVALID_REQUEST_ID"
    );
    let account = AccountRef::parse(&args.account)?;
    let facts = ops::facts(account.provider);
    ops::require(
        facts.model != ModelGrammar::None,
        "session launch supports codex and claude accounts",
    )?;
    session_model::validate(account.provider, &args.model, args.effort.as_deref())?;
    let delivery = if facts.held_brief && args.initial_prompt {
        ensure!(
            !args.when_ready,
            "INVALID_ARGUMENT: --when-ready and --brief-delivery initial-prompt exclude each other"
        );
        "initial_prompt"
    } else if facts.held_brief {
        "held"
    } else {
        "first_turn"
    };
    // Contract 1.61.0: Codex accepts `initial-prompt` and delivers it as its `first_turn`.
    let requested =
        (facts.model == ModelGrammar::Codex && args.initial_prompt).then_some("initial_prompt");
    let deadline = args.deadline.unwrap_or(DEFAULT_DEADLINE);
    ensure!(
        (MIN_DEADLINE..=MAX_DEADLINE).contains(&deadline),
        "INVALID_ARGUMENT: --deadline must be {MIN_DEADLINE}..{MAX_DEADLINE} seconds"
    );
    let wait = args.wait.unwrap_or(0);
    ensure!(
        wait <= MAX_WAIT,
        "INVALID_ARGUMENT: --wait is at most {MAX_WAIT} seconds"
    );
    let bytes = read_brief(&args.brief_file)?;
    check_brief(&bytes, delivery, paths)?;
    let digest = sha(&bytes);
    let request = request(&args, &id)?;
    if args.dry_run {
        let mut v = launch::admit(paths, request, None).await?;
        v["brief"] = json!({"delivery":delivery,"requested_delivery":requested,"bytes":bytes.len(),"sha256":digest});
        v["model"] = json!({"requested":args.model});
        v["effort"] = json!({"requested":args.effort});
        return Ok(v);
    }
    {
        let _admission = crate::record::lock_exclusive(&Record::dir(paths).join("admission.lock"))?;
        if exists(paths, &id) {
            let r = Record::read(paths, &id)?;
            ensure!(
                r.request == request && r.brief.sha256 == digest,
                "REQUEST_ID_CONFLICT"
            );
            // A record admitted by a launcher that died before `launch::admit` wrote its receipt
            // is retried here; `admit` is idempotent under its lock and location check.
            if r.phase == "admitted" && !launch::location(paths, &id)?.try_exists()? {
                launch::admit(paths, request, bounds(&r)).await?;
            }
            let mut v = public(paths, &promote(paths, &id)?);
            v["existing"] = json!(true);
            return finish_wait(paths, &id, v, wait).await;
        }
        let now = crate::daemon::now();
        let r = Record {
            schema_version: 1,
            id: id.clone(),
            request: request.clone(),
            provider: account.provider.as_str().to_owned(),
            brief: Brief {
                delivery: delivery.into(),
                requested_delivery: requested.map(str::to_owned),
                state: if delivery == "initial_prompt" {
                    "pending"
                } else {
                    "held"
                }
                .into(),
                sha256: digest,
                bytes: bytes.len(),
                attempts: 0,
                message_id: None,
                message_ids: vec![],
                receipt_state: None,
                reason: None,
                next_attempt_at: 0,
            },
            model_requested: args.model.clone(),
            effort_requested: args.effort.clone(),
            observed: None,
            model_confirmed: false,
            effort_confirmed: false,
            phase: "admitted".into(),
            reason: None,
            detail: None,
            session_id: None,
            conversation_id: None,
            created_at: now,
            updated_at: now,
            deadline_at: now + deadline,
        };
        private_dir(&Record::dir(paths))?;
        let brief = brief_file(paths, &id)?;
        fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&brief)
            .and_then(|mut f| std::io::Write::write_all(&mut f, &bytes))?;
        r.write(paths)?;
        if let Err(e) = launch::admit(paths, request, bounds(&r)).await {
            refused(paths, &id, e)?;
        }
    }
    let mut v = public(paths, &promote(paths, &id)?);
    v["existing"] = json!(false);
    finish_wait(paths, &id, v, wait).await
}

/// `--wait N`: drive and poll the record until it ends or N seconds passed. A non-`complete`
/// end is an error envelope carrying the record.
async fn finish_wait(paths: &Paths, id: &str, first: Value, wait: u64) -> Result<Value> {
    if wait == 0 {
        return Ok(first);
    }
    let until = std::time::Instant::now() + std::time::Duration::from_secs(wait);
    loop {
        advance(paths, id).await;
        let r = Record::read(paths, id)?;
        if r.terminal() || std::time::Instant::now() >= until {
            let mut v = public(paths, &r);
            v["existing"] = first["existing"].clone();
            if r.phase == "complete" {
                return Ok(v);
            }
            let reason = r
                .reason
                .clone()
                .unwrap_or_else(|| "not finished within --wait".into());
            let code = match reason.as_str() {
                "model_not_confirmed" | "effort_not_confirmed" | "effort_unsupported" => {
                    "MODEL_NOT_CONFIRMED"
                }
                "launch_failed" => "PROVIDER_LAUNCH_FAILED",
                "launch_uncertain" => "LAUNCH_ACK_UNCERTAIN",
                _ => "PROMPT_NOT_DELIVERED",
            };
            return Err(session_model::NotConfirmed {
                code,
                message: format!("session launch {} is {}: {reason}", r.id, r.phase),
                operation: v,
            }
            .into());
        }
        tokio::time::sleep(crate::timing::scaled(std::time::Duration::from_millis(500))).await;
    }
}

pub fn status(paths: &Paths, id: &str) -> Result<Value> {
    Ok(public(paths, &Record::read(paths, id)?))
}

/// Cancel while the brief has not been handed over; a started session keeps running.
pub fn cancel(paths: &Paths, id: &str) -> Result<Value> {
    let r = Record::read(paths, id)?;
    if r.phase == "cancelled" {
        return Ok(public(paths, &r));
    }
    ensure!(!r.terminal(), "OPERATION_ALREADY_TERMINAL");
    let r = update(paths, id, |r| {
        if r.terminal() || !matches!(r.brief.state.as_str(), "pending" | "held") {
            return false;
        }
        r.phase = "cancelled".into();
        r.reason = Some("cancelled".into());
        r.brief.state = "not_sent".into();
        true
    })?;
    ensure!(
        r.phase == "cancelled",
        "OPERATION_WORKER_ACTIVE: the brief is already being delivered"
    );
    if let Ok(f) = brief_file(paths, id) {
        let _ = fs::remove_file(f);
    }
    let mut v = public(paths, &r);
    v["cancellation_requested"] = json!(true);
    Ok(v)
}

pub fn operations(paths: &Paths) -> Result<Vec<Value>> {
    let now = crate::daemon::now();
    Ok(Record::list(paths)?
        .iter()
        .filter(|r| !r.terminal() || now - r.updated_at < 3600)
        .map(|r| public(paths, r))
        .collect())
}

/// For `launch-run` (Claude, initial-prompt delivery only): the brief to pass as Claude's
/// positional prompt, journaled as handed over first. None for every other launch.
pub fn initial_prompt(paths: &Paths, id: &str) -> Result<Option<String>> {
    if !exists(paths, id) {
        return Ok(None);
    }
    let r = Record::read(paths, id)?;
    if r.brief.delivery != "initial_prompt" || r.terminal() {
        return Ok(None);
    }
    let text = fs::read_to_string(brief_file(paths, id)?)?;
    update(paths, id, |r| {
        r.brief.state = "handed_to_provider".into();
        true
    })?;
    Ok(Some(text))
}

/// Daemon pass (run by the model monitor) over pending one-pass launches.
pub async fn tick(paths: &Paths) {
    let Ok(all) = Record::list(paths) else { return };
    for r in all.iter().filter(|r| !r.terminal()) {
        advance(paths, &r.id).await;
    }
}

/// `path` locked exclusively, unless another holder has it now.
fn try_lock(path: &Path) -> Option<fs::File> {
    let lock = lock_file(path).ok()?;
    lock.try_lock_exclusive().ok().map(|()| lock)
}
async fn advance(paths: &Paths, id: &str) {
    let Ok(file) = Record::file(paths, id) else {
        return;
    };
    let Some(_advancing) = try_lock(&file.with_extension("advance.lock")) else {
        return;
    };
    let Ok(r) = Record::read(paths, id) else {
        return;
    };
    if r.terminal() {
        if let Ok(f) = brief_file(paths, id) {
            let _ = fs::remove_file(f);
        }
        return;
    }
    let now = crate::daemon::now();
    if now >= r.deadline_at {
        if r.brief.state == "sending" {
            // A send is in flight: one last read; never reported as not sent.
            if r.phase == "delivering_brief" {
                deliver(paths, &r).await;
                match Record::read(paths, id) {
                    Ok(x) if x.terminal() => return,
                    // The read proved nothing was written: an ordinary timeout.
                    Ok(x) if x.brief.state != "sending" => {
                        return end(paths, id, "failed", "ready_timeout", None);
                    }
                    _ => {}
                }
            }
            let _ = update(paths, id, |x| {
                x.brief.state = "delivery_unknown".into();
                x.brief.reason = Some("brief_delivery_unknown".into());
                true
            });
            return end(paths, id, "failed", "ready_timeout", None);
        }
        let reason = match r.phase.as_str() {
            "launching" if r.reason.as_deref() == Some("launch_uncertain") => "launch_uncertain",
            _ => "ready_timeout",
        };
        return end(paths, id, "failed", reason, None);
    }
    match r.phase.as_str() {
        // 1.81.10: no receipt and a free admission lock: the launcher died (its caller's time
        // limit), so its admission is finished here as a retry would. `admit` sees, under its
        // lock, any commit that came first, and refuses from its admit-by on.
        "admitted" => {
            if let Some(_admitting) = try_lock(&Record::dir(paths).join("admission.lock"))
                && promote(paths, id).is_ok_and(|x| x.phase == "admitted")
                && let Err(e) = launch::admit(paths, r.request.clone(), bounds(&r)).await
                && !launch::location(paths, id).is_ok_and(|f| f.exists())
            {
                return end(paths, id, "failed", "launch_failed", Some(format!("{e:#}")));
            }
            drop(promote(paths, id));
        }
        "launching" => follow_launch(paths, &r),
        // Contract 1.63.0: the provider exited before the brief was sent; nothing is typed
        // into the shell left in its terminal.
        "verifying_model" | "delivering_brief"
            if r.brief.message_id.is_none()
                && r.session_id
                    .as_deref()
                    .and_then(|s| crate::catalog::find(paths, s).ok())
                    .is_some_and(|s| launch::provider_exited(&s)) =>
        {
            end(
                paths,
                id,
                "failed",
                "provider_exited",
                Some(launch::PROVIDER_EXITED.into()),
            )
        }
        "verifying_model" => verify(paths, &r).await,
        "delivering_brief" => deliver(paths, &r).await,
        _ => {}
    }
}

fn follow_launch(paths: &Paths, r: &Record) {
    let Ok(receipt) = launch::reconcile_status(paths, &r.id) else {
        return;
    };
    match receipt.phase.as_str() {
        "failed" | "abandoned" => end(paths, &r.id, "failed", "launch_failed", receipt.detail),
        "uncertain" => {
            let _ = update(paths, &r.id, |x| {
                let changed = x.reason.as_deref() != Some("launch_uncertain");
                x.reason = Some("launch_uncertain".into());
                x.detail = receipt.detail.clone();
                changed
            });
        }
        "attached" | "running" if receipt.session_id.is_some() => {
            let _ = update(paths, &r.id, |x| {
                if x.phase != "launching" {
                    return false;
                }
                x.phase = "verifying_model".into();
                x.reason = None;
                x.detail = None;
                x.session_id = receipt.session_id.clone();
                x.conversation_id = receipt.conversation_id.clone();
                true
            });
        }
        _ => {}
    }
}

fn claude_home(paths: &Paths, r: &Record) -> Option<PathBuf> {
    let account = AccountRef::parse(&r.request.account_id).ok()?;
    crate::provider::claude::account(paths, &account.name)
        .ok()
        .map(|a| a.home)
}
/// 1.80.3: a sandboxed session's file below its own home read as the agent (None: its transcript,
/// to the transcript cap). None: not sandboxed; `Some(None)`: unreadable or an unknown state.
fn sandboxed_file(paths: &Paths, r: &Record, file: Option<&Path>) -> Option<Option<Vec<u8>>> {
    let s = crate::catalog::find(paths, r.session_id.as_deref()?).ok()?;
    let (home, found) = match crate::agent::session_transcript(paths, &s) {
        Ok(None) => return None,
        Ok(Some(found)) => found,
        Err(_) => return Some(None),
    };
    let rel = file.map(|f| f.display().to_string()).or(found);
    Some(rel.and_then(|rel| home.tail(&rel, crate::agent::io::TRANSCRIPT_CAP).ok()))
}

async fn verify(paths: &Paths, r: &Record) {
    let Some(conversation) = r.conversation_id.clone() else {
        return;
    };
    let observed = if ops::holds(&r.provider, |f| f.statusline_record) {
        // The first status-line record of the brand-new conversation proves the TUI mounted
        // (folder trust accepted) and carries the resolved model and effort.
        let hook = session_model::hook_file(Path::new(""), &conversation);
        match hook.and_then(|h| sandboxed_file(paths, r, Some(&h))) {
            Some(b) => b.and_then(|b| serde_json::from_slice::<session_model::HookRecord>(&b).ok()),
            None => {
                claude_home(paths, r).and_then(|h| session_model::hook_record(&h, &conversation))
            }
        }
        .as_ref()
        .and_then(Observed::from_hook)
    } else {
        crate::messaging::model_change::codex_settings(paths, &conversation)
            .await
            .unwrap_or_default()
    };
    let Some(o) = observed else {
        let _ = update(paths, &r.id, |x| {
            let changed = x.reason.as_deref() != Some("waiting_for_session");
            x.reason = Some("waiting_for_session".into());
            changed
        });
        return;
    };
    let _ = session_model::store(paths, &conversation, o.clone());
    let model_ok = session_model::same_model(&o.model, &r.model_requested);
    let effort_ok = match (&r.effort_requested, &o.effort) {
        (None, _) => true,
        (Some(want), Some(got)) => session_model::same(want, got),
        (Some(_), None) => false,
    };
    let reason = if !model_ok {
        Some("model_not_confirmed")
    } else if !effort_ok && o.effort.is_none() {
        Some("effort_unsupported")
    } else if !effort_ok {
        Some("effort_not_confirmed")
    } else {
        None
    };
    let _ = update(paths, &r.id, |x| {
        x.observed = Some(o.clone());
        x.model_confirmed = model_ok;
        x.effort_confirmed = effort_ok && x.effort_requested.is_some();
        if reason.is_none() {
            x.phase = "delivering_brief".into();
            x.reason = None;
        }
        true
    });
    if let Some(reason) = reason {
        // The session keeps running; a held brief is never sent to the wrong model.
        end(paths, &r.id, "failed", reason, None);
    }
}

async fn deliver(paths: &Paths, r: &Record) {
    let now = crate::daemon::now();
    let Some(conversation) = r.conversation_id.clone() else {
        return;
    };
    if r.brief.delivery == "initial_prompt" {
        let brief = fs::read_to_string(brief_file(paths, &r.id).unwrap_or_default()).ok();
        let found = match sandboxed_file(paths, r, None) {
            Some(t) => t.zip(brief).and_then(|(t, text)| {
                let lines = std::io::BufRead::split(std::io::Cursor::new(t), b'\n');
                crate::messaging::claude_steer::terminal::find_in(lines, text.trim(), 0).ok()
            }),
            None => claude_home(paths, r)
                .and_then(|h| crate::provider::claude::find_transcript(&h, &conversation))
                .zip(brief)
                .and_then(|(t, text)| {
                    crate::messaging::claude_steer::terminal::find(&t, 0, text.trim(), 0).ok()
                }),
        }
        .is_some_and(|f| f.uuid.is_some());
        if found {
            let _ = update(paths, &r.id, |x| {
                x.brief.state = "delivered".into();
                x.phase = "complete".into();
                x.reason = Some("completed".into());
                true
            });
            if let Ok(f) = brief_file(paths, &r.id) {
                let _ = fs::remove_file(f);
            }
        }
        return;
    }
    if let Some(mid) = &r.brief.message_id {
        let receipt = crate::messaging::receipt_public(paths, mid, false).await;
        let (state, accepted) = match &receipt {
            Ok(v) => (
                v["state"].as_str().unwrap_or("unknown").to_owned(),
                v["facts"]["accepted_native"] == true,
            ),
            // Only a receipt that provably does not exist means the send never happened.
            // Any other read error is unknown: read again later, never resend.
            Err(e) if not_found(e) => ("not_found".to_owned(), false),
            Err(_) => return,
        };
        if accepted {
            let _ = update(paths, &r.id, |x| {
                x.brief.state = "delivered".into();
                x.brief.receipt_state = Some(state.clone());
                x.phase = "complete".into();
                x.reason = Some("completed".into());
                true
            });
            if let Ok(f) = brief_file(paths, &r.id) {
                let _ = fs::remove_file(f);
            }
            return;
        }
        match state.as_str() {
            "delivery_unknown" => {
                let _ = update(paths, &r.id, |x| {
                    x.brief.state = "delivery_unknown".into();
                    x.brief.receipt_state = Some(state.clone());
                    true
                });
                return end(paths, &r.id, "failed", "brief_delivery_unknown", None);
            }
            // Resent only when nothing was written to the session (a pre-submit refusal or a
            // send that never created its receipt): the brief goes out at most once.
            s if resend_allowed(s, receipt.as_ref().ok()) => {
                let reason = receipt
                    .as_ref()
                    .ok()
                    .and_then(|v| v["reason"].as_str().map(str::to_owned))
                    .or_else(|| receipt.as_ref().err().map(|e| e.to_string()));
                if r.brief.attempts >= MAX_BRIEF_ATTEMPTS {
                    let _ = update(paths, &r.id, |x| {
                        x.brief.receipt_state = Some(state.clone());
                        x.brief.reason = reason.clone();
                        true
                    });
                    return end(paths, &r.id, "failed", "brief_not_delivered", reason);
                }
                let _ = update(paths, &r.id, |x| {
                    x.brief.message_id = None;
                    x.brief.state = "held".into();
                    x.brief.receipt_state = Some(state.clone());
                    x.brief.reason = reason.clone();
                    x.brief.next_attempt_at = now + RETRY_SECONDS;
                    true
                });
            }
            _ => {
                let _ = update(paths, &r.id, |x| {
                    let changed = x.brief.receipt_state.as_deref() != Some(state.as_str());
                    x.brief.receipt_state = Some(state.clone());
                    changed
                });
            }
        }
        return;
    }
    if now < r.brief.next_attempt_at {
        return;
    }
    let Ok(text) = fs::read_to_string(brief_file(paths, &r.id).unwrap_or_default()) else {
        return end(
            paths,
            &r.id,
            "failed",
            "brief_not_delivered",
            Some("the brief file is gone".into()),
        );
    };
    let Some(session_id) = r.session_id.clone() else {
        return;
    };
    let Ok(session) = crate::catalog::find(paths, &session_id) else {
        return;
    };
    // Journal the new message id before the send: never two sends for one id.
    let mid = uuid::Uuid::new_v4().to_string();
    let Ok(_) = update(paths, &r.id, |x| {
        x.brief.message_id = Some(mid.clone());
        x.brief.message_ids.push(mid.clone());
        x.brief.attempts += 1;
        x.brief.state = "sending".into();
        true
    }) else {
        return;
    };
    let mut send = json!({"api_version":1,"message_id":mid,"session_id":session.id,
        "expected_generation":session.generation(),"text":text,"expires_at":r.deadline_at,"origin":"operator"});
    if ops::holds(&r.provider, |f| f.held_brief) {
        send["mode"] = json!("submit");
        send["delivery"] = json!("terminal_input");
    } else {
        send["mode"] = json!("submit");
        send["if_busy"] = json!("queue");
    }
    if let Err(e) = crate::messaging::headless::dispatch(paths, send.to_string().as_bytes()).await {
        let _ = update(paths, &r.id, |x| {
            x.brief.reason = Some(e.to_string().chars().take(300).collect());
            true
        });
    }
}

/// The brief may be sent again under a new id only when the attempt provably wrote nothing:
/// a pre-submit refusal, or a receipt that does not exist.
fn resend_allowed(state: &str, receipt: Option<&Value>) -> bool {
    matches!(
        state,
        "rejected" | "failed" | "expired" | "cancelled" | "not_found"
    ) && receipt
        .is_none_or(|v| v["facts"]["written"] != true && v["facts"]["accepted_native"] != true)
}
fn not_found(e: &anyhow::Error) -> bool {
    e.downcast_ref::<crate::messaging::Fault>()
        .is_some_and(|f| f.0 == "receipt_not_found")
}

/// `api capabilities.session_model.launch`.
pub fn capability() -> Value {
    json!({"command":"session launch","status":"session launch-status","cancel_operation":"cancel-operation",
        "idempotent":"request_id","request_providers":["codex","claude"],"model_required":true,
        "brief":{"default":"held until the model (and requested effort) is verified",
            "claude":{"default":"held","opt_in":"initial_prompt","max_bytes":{"initial_prompt":CLAUDE_INITIAL_MAX,"held":CLAUDE_HELD_MAX}},
            "codex":{"delivery":"first_turn","accepts":["first_turn","initial_prompt"],"initial_prompt":"delivered as first_turn (record brief.delivery first_turn, brief.requested_delivery initial_prompt)","max_bytes":CODEX_MAX},
            "gemini":{"launch":ops::UNSUPPORTED},"antigravity":{"launch":ops::UNSUPPORTED},
            "states":["pending","held","handed_to_provider","sending","delivered","not_sent","delivery_unknown"],
            "retries":MAX_BRIEF_ATTEMPTS,"retry_seconds":RETRY_SECONDS},
        "when_ready":"hold the brief until the model is verified (the default; explicit flag accepted)",
        "wait":{"flag":"--wait","default":0,"max":MAX_WAIT,"blocks_until":"complete or failed"},
        "deadline":{"default":DEFAULT_DEADLINE,"min":MIN_DEADLINE,"max":MAX_DEADLINE},
        "phases":["admitted","launching","verifying_model","delivering_brief","complete","failed","cancelled"],
        "errors":["MODEL_NOT_CONFIRMED","PROMPT_NOT_DELIVERED","PROVIDER_LAUNCH_FAILED","LAUNCH_ACK_UNCERTAIN"],
        "journal":crate::layout::SESSION_LAUNCHES})
}

#[cfg(test)]
mod tests;
