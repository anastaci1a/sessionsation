//! Public machine interface. The inherited CLI and native conversation IDs are
//! implementation details; consumers use stable catalog IDs and generations.
use crate::background::SpawnReaped as _;
use crate::record::Journal as _;
use crate::{
    account_deletion, account_rename, accounts, auto_recover, catalog, claude_switch, config,
    daemon, disk_space, external, inline, launch, layout, messaging,
    paths::Paths,
    provider::{
        self, AccountRef, ProviderId, claude, native,
        ops::{self, Reader, StopMethod},
    },
    questions, reset_credit, resume, session_launch, store, turn_notify,
};
use anyhow::{Context, Result, bail, ensure};
use clap::Subcommand;
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    time::Duration,
};

pub const VERSION: u32 = 1;
/// Contract semantic version: MAJOR breaking, MINOR additive (= `contract_revision`), PATCH fixes.
pub const CONTRACT_MAJOR: u32 = VERSION;
pub const CONTRACT_MINOR: u32 = 81;
pub const CONTRACT_PATCH: u32 = 11;
pub const CONTRACT_VERSION: &str = "1.81.11";

/// Accept `--api-version` MAJOR, MAJOR.MINOR or MAJOR.MINOR.PATCH when MAJOR matches.
pub fn parse_api_version(text: &str) -> Result<u32, String> {
    let parts: Vec<&str> = text.split('.').collect();
    if parts.len() > 3
        || parts
            .iter()
            .any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err(format!(
            "invalid API version {text:?}; expected MAJOR[.MINOR[.PATCH]]"
        ));
    }
    let major: u32 = parts[0]
        .parse()
        .map_err(|_| format!("invalid API version {text:?}"))?;
    if major != CONTRACT_MAJOR {
        return Err(format!(
            "unsupported API major version {major}; this build serves contract major {CONTRACT_MAJOR} ({CONTRACT_VERSION})"
        ));
    }
    Ok(major)
}

#[derive(Clone, Copy, Debug, Default, clap::ValueEnum)]
pub enum ArchiveFilter {
    #[default]
    Active,
    Archived,
    All,
}

pub fn version() -> Result<Value> {
    let executable = std::env::current_exe()?;
    Ok(
        json!({"package":"sessionsation","package_version":env!("CARGO_PKG_VERSION"),"commit":env!("SESSIONSATION_BUILD_COMMIT"),"api_version":VERSION,"contract_revision":CONTRACT_MINOR,"contract_version":CONTRACT_VERSION,"executable":{"path":executable,"sha256":crate::generation::hex(std::fs::read(&executable)?)}}),
    )
}
/// `api version` with the data root (contract 1.54.0): the spelling requested
/// and the canonical root it resolved to (they differ under an active root alias).
pub fn version_for(paths: &Paths) -> Result<Value> {
    let mut v = version()?;
    v["requested_root"] = json!(crate::alias::requested_root(&paths.root));
    v["root"] = json!(paths.root);
    Ok(v)
}

/// Every operation row of `api operations` (also the `root migrate` P4 check).
pub fn operations_list(paths: &Paths) -> Result<Vec<Value>> {
    let mut ops = external::jobs(paths)?
        .into_iter()
        .filter(|j| j.non_steering)
        .map(|j| operation(paths, j))
        .collect::<Result<Vec<_>>>()?;
    ops.extend(account_deletion::list(paths)?.into_iter().map(|r| json!(r)));
    ops.extend(
        account_rename::Record::list(paths)?
            .iter()
            .map(account_rename::public),
    );
    let credits = reset_credit::Record::list(paths)?;
    ops.extend(credits.iter().map(reset_credit::public));
    ops.extend(claude_switch::operations(paths)?);
    ops.extend(auto_recover::operations(paths)?);
    ops.extend(external::archiving::operations(paths)?);
    ops.extend(external::retire::operations(
        paths,
        &external::jobs(paths)?,
    )?);
    ops.extend(external::spaces::operations(paths)?);
    ops.extend(inline::operations(paths)?);
    ops.extend(messaging::compaction::operations(paths)?);
    ops.extend(messaging::model_change::operations(paths)?);
    ops.extend(session_launch::operations(paths)?);
    // Contract 1.54.0: per-session root re-keys in flight.
    ops.extend(crate::root_migrate::operations(paths));
    Ok(ops)
}

// Parsed once per process; boxing the one-pass launch flags would only add noise.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
pub enum Command {
    Capabilities,
    /// Batch host-scoped placement; no per-session host lookup required.
    Placements,
    /// Discover the exact executable and contract without contacting a provider.
    Version,
    /// Free space on the data root's filesystem against the `min_free_disk_mb` floor (read-only).
    DiskSpace,
    Archives,
    Archive {
        #[command(flatten)]
        target: external::archiving::Target,
    },
    RestoreSession {
        #[command(flatten)]
        target: external::archiving::Target,
    },
    DeleteSession {
        #[command(flatten)]
        target: external::archiving::Target,
    },
    Launch {
        #[command(subcommand)]
        command: launch::Command,
    },
    ResumeLaunch {
        #[command(subcommand)]
        command: resume::Command,
    },
    Account {
        #[command(subcommand)]
        command: AccountCommand,
    },
    /// Return an opaque argv plan for a terminal client to exec.
    Launcher {
        #[command(subcommand)]
        command: Launcher,
    },
    State {
        #[arg(long)]
        watch: bool,
        #[arg(long, value_enum, default_value_t=ArchiveFilter::Active)]
        archive_filter: ArchiveFilter,
        /// Serve the last reconciled snapshot without transcript scans or process probes.
        #[arg(long)]
        cached: bool,
        #[arg(long, default_value_t=2, value_parser=clap::value_parser!(u64).range(1..=3600))]
        interval: u64,
    },
    /// Resolve public session details against its current catalog generation,
    /// or run a session action (`session add-to-herdr ...`).
    #[command(args_conflicts_with_subcommands = true)]
    Session {
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        expected_generation: Option<String>,
        #[command(subcommand)]
        action: Option<SessionAction>,
    },
    /// Resolve a current runtime attachment without provider or session discovery.
    Attachment {
        #[arg(long)]
        session: String,
        #[arg(long)]
        expected_generation: String,
    },
    /// Bounded read-only native readiness; never sends input or starts a process.
    Observe {
        #[arg(long)]
        session: String,
        #[arg(long)]
        expected_generation: String,
        /// Contract 1.63.0: also return the N most recent turns (default 10, at most 50).
        #[arg(long, num_args = 0..=1, default_missing_value = "10", value_name = "N")]
        history: Option<usize>,
    },
    /// Bounded batch readiness from stdin; optional cached-only reads never contact a provider.
    Observations,
    /// Read public assistant snapshots for an exact turn from a versioned stdin request.
    Checkpoints,
    /// Read the latest native turn identity/status; no sending permission required.
    TurnTarget {
        #[arg(long)]
        session: String,
        #[arg(long)]
        expected_generation: String,
    },
    /// Resolve the active turn for explicit in-turn steering; never sends input.
    SteerTarget {
        #[arg(long)]
        session: String,
        #[arg(long)]
        expected_generation: String,
    },
    /// Read a target/host request from stdin and validate an exited-process recovery plan.
    RecoveryPlan,
    /// Reconcile an interrupted recovery without launching or delivering input.
    RecoveryReconcile {
        message: String,
    },
    Rename {
        #[arg(long)]
        session: String,
        #[arg(long)]
        expected_generation: String,
        #[arg(long)]
        name: String,
    },
    Switch {
        #[arg(long)]
        session: String,
        #[arg(long)]
        expected_generation: String,
        #[arg(long)]
        to: String,
        #[arg(long)]
        accept_risks: bool,
    },
    /// Per-session Auto Start (1.43.0, revised 1.44.0): start a session after a host boot or a crash; works on stopped sessions too.
    AutoStart {
        #[arg(long, required_unless_present = "all", conflicts_with = "all")]
        session: Option<String>,
        #[arg(long, required_unless_present = "all", conflicts_with = "all")]
        expected_generation: Option<String>,
        /// disabled | start (resume only) | start_prompt (resume, then send the prompt).
        #[arg(long)]
        mode: String,
        /// Prompt for start_prompt (default: a notice naming the restart time).
        #[arg(long)]
        prompt: Option<String>,
        /// Operator bulk admin: apply to every session (only `--mode disabled`).
        #[arg(long)]
        all: bool,
    },
    /// Deprecated (1.43.0, use auto-start): per-session auto-recover; --enable is start_prompt.
    AutoRecover {
        #[arg(long)]
        session: String,
        #[arg(long)]
        expected_generation: String,
        #[arg(long, conflicts_with = "disable")]
        enable: bool,
        #[arg(long)]
        disable: bool,
        /// Prompt sent after the session is resumed (default: a notice naming the restart time).
        #[arg(long, requires = "enable")]
        prompt: Option<String>,
    },
    /// Per-session turn-end notification (opt-in): journal an event, optionally message a session.
    TurnNotify {
        #[arg(long)]
        session: String,
        #[arg(long)]
        expected_generation: String,
        #[arg(long, conflicts_with = "disable")]
        enable: bool,
        #[arg(long)]
        disable: bool,
        /// Another Codex session (id) that also receives a queued message per event.
        #[arg(long, requires = "enable")]
        notify_session: Option<String>,
    },
    /// Ask a live Claude session for one native notice when it next goes idle or exits.
    IdleNotify {
        #[arg(long)]
        session: String,
        #[arg(long)]
        expected_generation: String,
        /// Another session (id) that also receives a queued message for the notice.
        #[arg(long)]
        notify_session: Option<String>,
    },
    /// Usage windows of every account with age, source and the one meter shape (1.62.0).
    Usage {
        /// Only this account, e.g. claude:main (default: every account).
        #[arg(long)]
        account: Option<String>,
        /// Never contact a provider: report what is recorded.
        #[arg(long)]
        cached: bool,
    },
    /// Turn-end events of notifying sessions after a cursor; --wait blocks for the next one.
    TurnEvents {
        #[arg(long, default_value_t = 0)]
        after: u64,
        #[arg(long, default_value_t = 0)]
        wait: u64,
    },
    /// Session events of every provider in one shape after a cursor (1.64.0); --wait blocks for
    /// the next one, `gap` says when events after the cursor were already dropped.
    Events {
        #[arg(long, default_value_t = 0)]
        after: u64,
        #[arg(long, default_value_t = 0)]
        wait: u64,
        /// Only this session (id).
        #[arg(long)]
        session: Option<String>,
        /// Only this kind (turn_started, turn_completed, subagent_started, ...).
        #[arg(long)]
        kind: Option<String>,
        /// At most this many events (default 500, at most 2000).
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Hook health per account and session (1.64.0); `hooks install` installs or repairs them.
    Hooks {
        #[command(subcommand)]
        action: Option<HooksAction>,
        /// Only this account, e.g. claude:main.
        #[arg(long)]
        account: Option<String>,
    },
    /// Preview or request a generation-checked directory change or project-folder move.
    Relocate {
        #[arg(long)]
        session: String,
        #[arg(long)]
        expected_generation: String,
        #[arg(long)]
        to: std::path::PathBuf,
        #[arg(long)]
        move_files: bool,
        #[arg(long)]
        dry_run: bool,
    },
    Restart {
        #[arg(long)]
        session: String,
        #[arg(long)]
        expected_generation: String,
        #[arg(long)]
        accept_risks: bool,
    },
    Stop {
        #[arg(long)]
        session: String,
        #[arg(long)]
        expected_generation: String,
        /// Keep the session's HERDR pane open after it stops (default: close it once the stop is verified).
        #[arg(long)]
        keep_pane: bool,
        /// After the stop (or an already-stopped result), also set the session's Auto Start to disabled (1.59.0).
        #[arg(long)]
        disable_auto_start: bool,
        /// Wait for the stop to finish (1.61.0). Claude and Antigravity stops are already synchronous.
        #[arg(long)]
        wait: bool,
        #[arg(long)]
        interrupt: bool,
        /// Cancel the session's own still-queued input first and list it (1.69.3).
        #[arg(long)]
        discard_queued: bool,
        /// The retirement this stop belongs to: one stop per (retirement, predecessor) (1.78.0).
        #[arg(long)]
        retirement: Option<String>,
        /// The failed stop this one succeeds (requires --retirement; 1.78.0).
        #[arg(long, requires = "retirement")]
        succeeds: Option<String>,
    },
    Resume {
        #[arg(long)]
        session: String,
        #[arg(long)]
        expected_generation: String,
        #[arg(long)]
        herdr_session: String,
        /// Open in a new tab of this existing Space instead of a new Space.
        #[arg(long)]
        #[arg(long, conflicts_with_all = ["new_space", "create_space"])]
        space: Option<String>,
        /// Create a new Space with this label (exclusive with `--space`); an
        /// existing Space with this label is reused.
        #[arg(long, conflicts_with_all = ["space", "create_space"])]
        new_space: Option<String>,
        /// Create the Space named by a `<space>:<name>` `--name`; refused when it
        /// exists (1.48.0). Without any placement the session reopens in its stored Space.
        #[arg(long, conflicts_with_all = ["space", "new_space"])]
        create_space: bool,
        /// Tab and catalog name: bare or `<space>:<name>` (default: the current name).
        #[arg(long)]
        name: Option<String>,
    },
    /// Read existing Spaces from this session's own HERDR host, or from the named
    /// HERDR server (`--herdr-session`) for a session that is not in HERDR yet.
    Spaces {
        #[arg(long)]
        session: String,
        #[arg(long)]
        expected_generation: String,
        #[arg(long)]
        herdr_session: Option<String>,
        #[arg(long, requires = "herdr_session")]
        herdr_socket: Option<std::path::PathBuf>,
    },
    /// Move only the selected terminal into a new tab in an existing Space.
    MoveSpace {
        #[command(flatten)]
        target: external::spaces::Target,
    },
    Operations,
    Respond {
        operation: String,
        #[arg(long)]
        sequence: u64,
        #[arg(value_parser=["yes","no"])]
        answer: String,
    },
    CancelOperation {
        operation: String,
    },
    Recover {
        operation: String,
    },
    /// Operator-only: abandon an uncertain or stuck resume-launch or an uncertain new launch (terminal; sends nothing).
    AbandonOperation {
        #[arg(long)]
        operation: String,
        #[arg(long)]
        confirm: String,
    },
    /// Sessionsation-hosted Claude sessions (stream-json worker, viewer, permission prompts).
    Hosted {
        #[command(subcommand)]
        command: provider::claude::hosted::Command,
    },
    /// Answer an agent's pending question (`pending_questions` in state); answers
    /// JSON from --answers or stdin. Idempotent; an attempted answer is never resent.
    Answer {
        #[arg(long)]
        session: String,
        #[arg(long)]
        expected_generation: String,
        #[arg(long)]
        request_id: String,
        /// `{"<question id>":{"option_ids":["o1"],"text":"..."}}`; read from stdin when absent.
        #[arg(long)]
        answers: Option<String>,
    },
    /// Contract 1.77.0: who is calling, from the kernel (uid, pid, start) and `attest.json`.
    Caller {
        #[arg(long)]
        pid: Option<u32>,
        #[arg(long)]
        start: Option<u64>,
    },
    /// Contract 1.77.0 (root): which session is the lead of a policy Space (routing target).
    LeadRebind {
        #[arg(long)]
        space: String,
        #[arg(long)]
        session: String,
    },
    /// Read a versioned Submit/Queue/Resume/explicit Steer request from stdin.
    Send,
    Receipt {
        message: String,
    },
    Cancel {
        message: String,
    },
}

#[derive(Subcommand)]
pub enum HooksAction {
    /// Install the hooks Sessionsation needs (idempotent; user hooks are kept).
    Install {
        /// Only this account, e.g. claude:main (default: every account).
        #[arg(long)]
        account: Option<String>,
    },
}
#[derive(Subcommand)]
pub enum SessionAction {
    /// Open a running session that has no HERDR terminal in a new tab of an
    /// existing Space (Claude background sessions via `claude attach`).
    AddToHerdr {
        #[arg(long)]
        session: String,
        #[arg(long)]
        expected_generation: String,
        /// HERDR server name.
        #[arg(long)]
        herdr_session: String,
        #[arg(long)]
        herdr_socket: Option<std::path::PathBuf>,
        /// Existing Space (workspace) id from `api spaces`.
        #[arg(
            long,
            conflicts_with_all = ["new_space", "create_space"],
            required_unless_present_any = ["new_space", "create_space"]
        )]
        space: Option<String>,
        /// Label of a Space to create (exclusive with `--space`).
        #[arg(
            long,
            conflicts_with_all = ["space", "create_space"],
            required_unless_present_any = ["space", "create_space"]
        )]
        new_space: Option<String>,
        /// Create the Space named by a `<space>:<name>` `--name`; refused when it exists (1.48.0).
        #[arg(long, conflicts_with_all = ["space", "new_space"])]
        create_space: bool,
        /// Tab name, bare or `<space>:<name>`; defaults to the current session name.
        #[arg(long)]
        name: Option<String>,
    },
    /// Resolve `--session` (id, `<space>:<name>` or bare name) to its public row
    /// without side effects (1.48.0). `AMBIGUOUS_SESSION` when a name matches several.
    Resolve {
        #[arg(long)]
        session: String,
        #[arg(long)]
        expected_generation: Option<String>,
    },
    /// Set (or `--clear`) the stored Space of a session without a live HERDR
    /// terminal; catalog only (1.48.0). A live HERDR session moves with `move-space`.
    SetSpace {
        #[arg(long)]
        session: String,
        #[arg(long)]
        expected_generation: String,
        #[arg(long, conflicts_with = "clear", required_unless_present = "clear")]
        space: Option<String>,
        #[arg(long)]
        clear: bool,
    },
    /// Restore stable session identity (merged ids, continuation lineage) that
    /// the identity record holds but the catalog lost, then reconcile. Idempotent;
    /// never deletes, recreates or renames an entry.
    RepairIdentity,
    /// Queue a compaction for the next idle point: Codex over its app-server, before any held input
    /// (1.47.0); Claude by typing /compact into its terminal (1.64.0).
    Compact {
        #[arg(long)]
        session: String,
        #[arg(long)]
        expected_generation: String,
        /// Start only when the thread has no active turn and an empty native queue (required).
        #[arg(long, required = true)]
        when_idle: bool,
        /// Unix time after which a not yet started compaction expires (default: one hour).
        #[arg(long)]
        expires_at: Option<i64>,
        /// Idempotency/operation id (a UUID); generated when omitted.
        #[arg(long)]
        operation: Option<String>,
    },
    /// Status of a queued compaction, by operation id or by session (the latest one).
    CompactStatus {
        #[arg(long, required_unless_present = "session", conflicts_with = "session")]
        operation: Option<String>,
        #[arg(long)]
        session: Option<String>,
    },
    /// Cancel a compaction that has not started; held input is released.
    CompactCancel {
        #[arg(long)]
        operation: String,
    },
    /// Change the model (exact id, required) and effort of a running Codex or Claude session at
    /// its next idle point, verified from the session itself (1.49.0).
    SetModel {
        #[arg(long)]
        session: String,
        #[arg(long)]
        expected_generation: String,
        /// Exact model id (e.g. claude-fable-5-2, gpt-6-astra); aliases are refused.
        #[arg(long)]
        model: String,
        /// Effort applied after the model; omitted re-applies the effort in force before.
        #[arg(long)]
        effort: Option<String>,
        /// Wait for an idle point up to --expires-at (default one hour) instead of 60 seconds.
        #[arg(long)]
        when_idle: bool,
        #[arg(long, requires = "when_idle")]
        expires_at: Option<i64>,
        /// Idempotency/operation id (a UUID); generated when omitted.
        #[arg(long)]
        operation: Option<String>,
        /// Block until the change ends, at most this many seconds (default 90, 0 with --when-idle;
        /// max 600). Not confirmed by then: MODEL_NOT_CONFIRMED with the record.
        #[arg(long)]
        wait: Option<u64>,
    },
    /// Status of a model change, by operation id or by session (the latest one).
    SetModelStatus {
        #[arg(long, required_unless_present = "session", conflicts_with = "session")]
        operation: Option<String>,
        #[arg(long)]
        session: Option<String>,
    },
    /// Cancel a model change that has not started applying.
    SetModelCancel {
        #[arg(long)]
        operation: String,
    },
    /// One pass: start a Codex or Claude session with an exact model and effort, verify both,
    /// then deliver the brief; one record keyed by the request id (1.49.0).
    Launch {
        /// Existing Space id or label (with --create-space: the label of a new Space).
        #[arg(long)]
        space: String,
        #[arg(long)]
        create_space: bool,
        /// Session name, bare or <space>:<name>.
        #[arg(long)]
        name: String,
        /// provider:name, e.g. claude:work.
        #[arg(long)]
        account: String,
        /// Exact model id (required): an unspecified start would take the account default, which
        /// a Claude /model or /effort in any session of that account changes.
        #[arg(long)]
        model: String,
        #[arg(long)]
        effort: Option<String>,
        /// The brief (a regular file, or - for stdin).
        #[arg(long)]
        brief_file: std::path::PathBuf,
        /// Hold the brief until the model and effort are verified (the default; explicit form).
        #[arg(long)]
        when_ready: bool,
        /// Claude: `held` (default) or `initial-prompt` (opt-in: handed to Claude at start, before the
        /// model can be verified). Codex: `initial-prompt` is accepted and delivered as its
        /// `first_turn` (1.61.0).
        #[arg(long, value_parser = ["held", "initial-prompt"])]
        brief_delivery: Option<String>,
        /// Working directory (default: the current directory).
        #[arg(long)]
        directory: Option<std::path::PathBuf>,
        #[arg(long)]
        create_directory: bool,
        /// Run this session sandboxed as the configured agent user (any account).
        #[arg(long)]
        run_as: Option<String>,
        /// 1.79.0: an extra writable path (repeatable; the directory is implied).
        #[arg(long, requires = "run_as")]
        writable: Vec<std::path::PathBuf>,
        #[arg(long)]
        permissions: Option<config::LaunchPermissions>,
        #[arg(long)]
        herdr_session: Option<String>,
        #[arg(long)]
        herdr_socket: Option<std::path::PathBuf>,
        #[arg(long)]
        request_id: Option<String>,
        /// Seconds from admission to a delivered brief (default 300, 30..1800).
        #[arg(long)]
        deadline: Option<i64>,
        /// Block until complete or failed, at most this many seconds (default 0, max 1800).
        #[arg(long)]
        wait: Option<u64>,
        #[arg(long)]
        dry_run: bool,
    },
    /// Status of a one-pass launch.
    LaunchStatus {
        #[arg(long)]
        request_id: String,
    },
}

#[derive(Subcommand)]
pub enum Launcher {
    New {
        #[arg(long)]
        account: String,
        /// Claude: a Sessionsation-hosted (stream-json) session; the pane shows its viewer.
        #[arg(long)]
        hosted: bool,
        /// With --hosted: account (default) | default | acceptEdits | plan | bypassPermissions.
        #[arg(long, requires = "hosted")]
        permission_mode: Option<String>,
    },
    Resume {
        #[arg(long)]
        session: String,
        #[arg(long)]
        expected_generation: String,
        /// Claude: host the stopped conversation (stream-json) with a viewer instead of the TUI.
        #[arg(long)]
        hosted: bool,
        #[arg(long, requires = "hosted")]
        permission_mode: Option<String>,
    },
    Shell,
}

/// Resolve a native-provider (Claude or Gemini) catalog session and observe it
/// against its account home.
pub(crate) fn native_selected(
    paths: &Paths,
    id: &str,
    generation: &str,
) -> Result<(catalog::Session, claude::Observation)> {
    let s = catalog::resolve(paths, id, generation)?;
    let provider = native::of(&s.provider).context(ops::UNSUPPORTED)?;
    let account = native::account(paths, provider, &s.account)?;
    let observation = native::observed(paths, provider, &account.home, &s);
    Ok((s, observation))
}

/// The human `resume` gate: only the unfinished-history warning can be confirmed.
fn ensure_resumable_in_terminal(
    block_reason: Option<&str>,
    confirm_unfinished: bool,
) -> Result<()> {
    match block_reason {
        None => Ok(()),
        Some("unfinished") => {
            ensure!(
                confirm_unfinished,
                "UNFINISHED_HISTORY_CONFIRMATION_REQUIRED"
            );
            Ok(())
        }
        Some(_) => anyhow::bail!("SESSION_STATE_UNVERIFIED"),
    }
}

pub async fn resume_current(
    paths: &Paths,
    id: &str,
    generation: &str,
    confirm_unfinished: bool,
    name: Option<&str>,
) -> Result<()> {
    // Contract 1.48.0: inside a HERDR pane the session resumes into the pane's Space.
    let pane_space = inline::pane_space();
    let name = name
        .map(|n| inline::bare_name(n, pane_space.as_deref()))
        .transpose()?;
    let native = catalog::resolve(paths, id, generation)
        .ok()
        .and_then(|s| native::of(&s.provider));
    // Everything that can be refused is refused before the journal is written.
    let (s, cwd) = if native.is_some() {
        let (s, observation) = native_selected(paths, id, generation)?;
        // Contract 1.66.2: only the resume-launch that admitted it without history starts
        // such a session again; every other resume keeps refusing it.
        if inline::fresh_start_owned(paths, &s.id) {
            native::ensure_fresh_start(&s, &observation)?;
        } else {
            native::ensure_resumable(&s, &observation)?;
        }
        messaging::headless::ensure_idle(paths, &s.conversation_id)?;
        (s, std::env::current_dir()?)
    } else {
        let (s, source) = selected(paths, id, generation).await?;
        ensure!(
            source.inactive && s.attachment.is_none(),
            "SESSION_ALREADY_RUNNING"
        );
        crate::lifecycle::ensure_available(paths, &s.conversation_id, None)?;
        ensure_resumable_in_terminal(source.block_reason.as_deref(), confirm_unfinished)?;
        ensure!(
            !matches!(s.account.as_str(), "external" | "unknown"),
            "ACCOUNT_UNAVAILABLE"
        );
        (s, std::env::current_dir()?)
    };
    let destination = pane_space.clone().or_else(|| s.space.clone());
    let wanted = name.unwrap_or(&s.name);
    if wanted != s.name || !catalog::same_space(destination.as_deref(), s.space.as_deref()) {
        ensure!(
            !catalog::space_taken(paths, destination.as_deref(), wanted, &s.id)?,
            "SESSION_NAME_EXISTS: \"{wanted}\" is already used in this Space"
        );
    }
    let request = inline::begin_resume(paths, &s, wanted, confirm_unfinished, &cwd)?;
    let result = async {
        let s = named(paths, s, generation, name, pane_space.as_deref())?;
        inline::renamed(paths, &request, &s);
        if name.is_some() {
            inline::label_tab(&s.name);
        }
        match native {
            Some(_) => native::exec_resume_session(paths, id, &s.generation()).await,
            None => {
                external::run_account_resume_requested(
                    paths,
                    &s.account,
                    &s.conversation_id,
                    (id, &s.generation()),
                    &request,
                    None,
                )
                .await
            }
        }
    }
    .await;
    if let Err(error) = &result {
        inline::fail_resume(paths, &request, error);
    }
    result
}

fn hosted_flags(argv: &mut Vec<String>, hosted: bool, permission_mode: Option<String>) {
    if hosted {
        argv.push("--hosted".into());
        if let Some(mode) = permission_mode {
            argv.extend(["--permission-mode".into(), mode]);
        }
    }
}

async fn launcher(paths: &Paths, command: Launcher) -> Result<Value> {
    let mut argv = vec![
        provider::claude::hooks::executable()?
            .to_string_lossy()
            .into_owned(),
        "--data-dir".into(),
        paths.root.to_string_lossy().into_owned(),
    ];
    let mut cwd = None;
    match command {
        Launcher::New {
            account,
            hosted,
            permission_mode,
        } => {
            let account = account_ref(paths, &account)?;
            ops::require(
                !hosted || ops::facts(account.provider).hosted_sessions,
                ops::HOSTED_CLAUDE_ONLY,
            )?;
            let name = account.name.as_str();
            accounts::ensure_available(paths, account.provider, name)?;
            let status = daemon::call(paths, "status", json!({})).await?;
            ensure!(
                status["accounts"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|a| a["name"] == name
                        && a["provider"].as_str().unwrap_or("codex") == account.provider.as_str()
                        && a["enabled"] == true
                        && a["auth_required"] == false)),
                "ACCOUNT_UNAVAILABLE"
            );
            // Codex keeps its historical bare-name argv; others are qualified.
            let target = if ops::facts(account.provider).bare_name {
                name.to_owned()
            } else {
                account.id()
            };
            argv.extend(["run".into(), "--account".into(), target]);
            hosted_flags(&mut argv, hosted, permission_mode);
        }
        Launcher::Resume {
            session,
            expected_generation,
            hosted,
            permission_mode,
        } if catalog::resolve(paths, &session, &expected_generation)
            .is_ok_and(|s| native::of(&s.provider).is_some()) =>
        {
            let (s, observation) = native_selected(paths, &session, &expected_generation)?;
            native::ensure_resumable(&s, &observation)?;
            messaging::headless::ensure_idle(paths, &s.conversation_id)?;
            cwd = Some(native::resume_directory(&s, &observation)?);
            if hosted {
                ops::require(
                    ops::holds(&s.provider, |f| f.hosted_sessions),
                    ops::HOSTED_CLAUDE_ONLY,
                )?;
                argv.extend([
                    "run".into(),
                    "--account".into(),
                    format!("claude:{}", s.account),
                    "--thread".into(),
                    s.conversation_id.clone(),
                ]);
                hosted_flags(&mut argv, true, permission_mode);
            } else {
                argv.extend([
                    "resume".into(),
                    session,
                    "--expected-generation".into(),
                    expected_generation,
                ]);
            }
        }
        Launcher::Resume {
            session,
            expected_generation,
            hosted,
            ..
        } => {
            ops::require(!hosted, ops::HOSTED_CLAUDE_ONLY)?;
            let (_, source) = selected(paths, &session, &expected_generation).await?;
            ensure!(source.inactive, "SESSION_ALREADY_RUNNING");
            cwd = Some(source.cwd);
            argv.extend([
                "resume".into(),
                session,
                "--expected-generation".into(),
                expected_generation,
            ]);
        }
        Launcher::Shell => argv.push("shell".into()),
    }
    Ok(json!({"action":"exec","argv":argv,"cwd":cwd,"credentials_in_client":false}))
}

/// The recorded Codex session directory, which must still be an absolute directory.
pub(crate) fn resume_cwd(cwd: &str) -> Result<std::path::PathBuf> {
    let p = std::path::PathBuf::from(cwd);
    ensure!(
        p.is_absolute() && p.is_dir(),
        "SAVED_DIRECTORY_UNAVAILABLE: {cwd}"
    );
    Ok(p)
}

#[derive(Subcommand)]
pub enum AccountCommand {
    List {
        /// Only accounts of this provider.
        #[arg(long, value_enum)]
        platform: Option<ProviderId>,
    },
    /// Enroll `codex:<name>` or `claude:<name>`; names are unique across providers.
    Add {
        id: String,
        /// Claude only: adopt this existing CLAUDE_CONFIG_DIR in place (never copied).
        #[arg(long)]
        config_dir: Option<std::path::PathBuf>,
    },
    Login {
        id: String,
    },
    /// Sign out with the provider's own mechanism; refused while the account is in use.
    Logout {
        id: String,
    },
    /// Gemini: show or set the authentication mode. `--mode google` selects Login with
    /// Google (Workspace) and returns the login plan; `--mode api-key --key-stdin`
    /// reads `{"api_key":"..."}` from stdin, stores it privately and validates it.
    Auth {
        id: String,
        #[arg(long, value_name = "google|api-key")]
        mode: Option<String>,
        #[arg(long, requires = "mode")]
        key_stdin: bool,
    },
    /// Move an account to a 0-based position in the shared account order.
    Reorder {
        id: String,
        #[arg(long)]
        position: u32,
    },
    /// Claude: probe `claude auth status` now and update the account auth state.
    Refresh {
        id: String,
    },
    /// "Rename only": change just the display name (id, folder and home never change;
    /// allowed while sessions run).
    Rename {
        id: String,
        #[arg(long, conflicts_with = "clear")]
        display_name: Option<String>,
        #[arg(long)]
        clear: bool,
        /// The row's `generation`; refuses with STALE_TARGET when the account changed.
        #[arg(long)]
        expected_generation: Option<String>,
    },
    /// "Rename & update backend": rename the display name, the account folder and
    /// the account id (`codex:old` -> `codex:NEW`). Without NEW_NAME the backend is
    /// renamed to match the existing display name ("Update backend"). Refused while
    /// any session of the account runs; journaled, never replayed.
    RenameBackend {
        id: String,
        new_name: Option<String>,
        /// The row's `generation` (required).
        #[arg(long)]
        expected_generation: String,
        /// Idempotency/operation id (a UUID); generated when omitted.
        #[arg(long)]
        request_id: Option<String>,
    },
    /// Codex or Claude: spend one stored rate-limit reset credit (not reversible). Journaled;
    /// the request id is the idempotency key, so a retry with the same --request-id can
    /// never spend a second credit. Never retried automatically.
    ResetCredit {
        /// codex:NAME or claude:NAME (or pass --account).
        #[arg(required_unless_present = "account", conflicts_with = "account")]
        id: Option<String>,
        #[arg(long)]
        account: Option<String>,
        /// A specific credit to redeem; the backend picks the next one when omitted.
        #[arg(long)]
        credit_id: Option<String>,
        /// Idempotency key (a UUID); generated when omitted. Reuse it to retry.
        #[arg(long)]
        request_id: Option<String>,
        /// Claude: which reset to use when --credit-id is omitted: 5-hour, weekly, fable or full.
        #[arg(long)]
        kind: Option<String>,
    },
    /// Claude: switch an adopted account to its managed home (no files are moved).
    ManagedHome {
        id: String,
    },
    /// Codex: restart the account's shared app-server (refused while it serves conversations).
    RestartServer {
        id: String,
    },
    /// Claude: show, enable or disable live steering (peer messages) for this account.
    /// Gemini: show, set or remove experimental.modelSteering (restart sessions to apply).
    LiveSteering {
        id: String,
        #[arg(long, conflicts_with = "disable")]
        enable: bool,
        #[arg(long)]
        disable: bool,
    },
    /// Claude: show, skip or show-again the bypass-permissions (YOLO) startup warning.
    BypassWarning {
        id: String,
        #[arg(long, conflicts_with = "show")]
        skip: bool,
        #[arg(long)]
        show: bool,
    },
    Enable {
        id: String,
    },
    Disable {
        id: String,
    },
    Remove {
        id: String,
        #[arg(long, requires = "revision")]
        confirm: Option<String>,
        #[arg(long, requires = "confirm")]
        revision: Option<String>,
    },
    Delete {
        id: String,
        #[arg(long, requires = "request_id")]
        confirm: Option<String>,
        #[arg(long, requires = "confirm")]
        request_id: Option<String>,
    },
    Deletions {
        #[arg(long)]
        request_id: Option<String>,
    },
    Restore {
        id: String,
    },
    Usage {
        id: String,
        #[arg(long)]
        start: i64,
        #[arg(long)]
        end: i64,
        #[arg(long, default_value_t = 1800)]
        step: i64,
    },
    /// Read limits, or explicitly save both used-percentage limits via the owner.
    Limits {
        id: String,
        #[arg(long, requires = "weekly_used")]
        short_used: Option<f64>,
        #[arg(long, requires = "short_used")]
        weekly_used: Option<f64>,
    },
}
/// Parse a qualified id and, for an operation on an existing account, name the
/// provider that does hold the name when this one does not. Names are unique per
/// provider, so enrolling (`account add`) skips this check.
fn account_ref(paths: &Paths, id: &str) -> Result<AccountRef> {
    let account = AccountRef::parse(id)?;
    if paths.root.join(layout::REGISTRY_DB).exists()
        && let Ok(state) = store::load_state_snapshot(paths)
        && state.account(account.provider, &account.name).is_none()
        && let Some(other) = state.accounts_named(&account.name).first()
    {
        bail!(
            "ACCOUNT_PROVIDER_MISMATCH: {} is enrolled as {}:{}, not {}",
            account.name,
            other.provider,
            account.name,
            account.id()
        );
    }
    Ok(account)
}
/// One on-demand Codex meter read through the supervisor (contract 1.62.1). Never fails: a
/// supervisor that is not running, or too old to know the method, is the read's `reason`.
async fn codex_meter_read(paths: &Paths, name: &str) -> Value {
    match daemon::call(
        paths,
        "account/usage_read",
        json!({"name":name,"provider":"codex"}),
    )
    .await
    {
        Ok(v) => v,
        Err(e) => {
            json!({"attempted":false,"ok":false,"reason":format!("the supervisor could not read it: {e}")})
        }
    }
}
/// `api usage` (contract 1.62.0, SM8): one row per enrolled account of every provider, with
/// the legacy projection (`state`, `fresh`, `source`, `short`, `weekly`, ages) and the one
/// `meter` shape. A Claude meter older than [`claude::meter::CACHE_SECONDS`] is read from the
/// account's OAuth usage endpoint first (no session needed), unless `cached`; the read's
/// outcome is the row's `read` (null when none was attempted).
async fn usage_read(paths: &Paths, account: Option<&str>, cached: bool) -> Result<Value> {
    let want = account.map(|a| account_ref(paths, a)).transpose()?;
    let state = store::load_state_snapshot(paths)?;
    let config = store::load_config(paths)?;
    let selected: Vec<&crate::model::Account> = state
        .ordered()
        .into_iter()
        .filter(|a| {
            want.as_ref()
                .is_none_or(|w| w.name == a.name && w.provider == a.provider)
        })
        .collect();
    if let Some(w) = &want {
        ensure!(!selected.is_empty(), "ACCOUNT_NOT_FOUND: {}", w.id());
    }
    // Contract 1.62.1: Codex readings older than the cache period are read through the
    // supervisor now (it owns the app-server and decides whether a read is safe).
    let mut codex_reads = std::collections::HashMap::new();
    if !cached {
        for a in selected.iter().filter(|a| {
            ops::facts(a.provider).meter == Reader::Supervisor
                && a.enabled
                && a.deletion_id.is_none()
        }) {
            let read = codex_meter_read(paths, &a.name).await;
            codex_reads.insert(a.name.clone(), read);
        }
    }
    drop(selected);
    let state = if codex_reads.values().any(|r| r["ok"] == true) {
        store::load_state_snapshot(paths)?
    } else {
        state
    };
    let selected: Vec<&crate::model::Account> = state
        .ordered()
        .into_iter()
        .filter(|a| {
            want.as_ref()
                .is_none_or(|w| w.name == a.name && w.provider == a.provider)
        })
        .collect();
    // Claude reads run concurrently, each at most once per cache period.
    let mut reads = std::collections::HashMap::new();
    if !cached {
        let client = reset_credit::claude::client(paths)?;
        let mut tasks = tokio::task::JoinSet::new();
        for a in &selected {
            if ops::facts(a.provider).meter != Reader::OAuth
                || !a.enabled
                || a.deletion_id.is_some()
            {
                continue;
            }
            let home = provider::account_home(paths, a)?;
            let now = daemon::now();
            if claude::meter::newest_observation(&home, now)
                .is_some_and(|t| now - t < claude::meter::CACHE_SECONDS)
            {
                continue;
            }
            let (client, name) = (client.clone(), a.name.clone());
            tasks.spawn(async move {
                let id = format!("claude:{name}");
                let read =
                    claude::meter::read(&client, &home, &id, false, claude::meter::Renew::Allowed)
                        .await;
                (name, read)
            });
        }
        while let Some(done) = tasks.join_next().await {
            if let Ok((name, read)) = done {
                reads.insert(name, read);
            }
        }
    }
    let now = daemon::now();
    let mut rows = vec![];
    for a in selected {
        let (mut usage, fresh, usage_state) = daemon::account_usage(paths, a, &config, now);
        let mut meter = provider::usage_meter::of(a.provider, &usage, now, config.stale_seconds);
        if let Ok(home) = provider::account_home(paths, a) {
            provider::usage_meter::from_home(a.provider, &home, &mut meter);
        }
        if ops::facts(a.provider).meter == Reader::Supervisor && meter["fresh"] == false {
            let reason = codex_reads
                .get(&a.name)
                .and_then(|r| r["reason"].as_str().map(str::to_owned))
                .or_else(|| daemon::codex_stale_reason(paths, &a.name));
            daemon::explain_stale_meter(&mut meter, reason);
        }
        usage["meter"] = meter.clone();
        let age = |t: &Value| t.as_i64().map(|t| (now - t).max(0));
        let window = |key: &str| {
            let mut w = usage[key].clone();
            if w.is_object() {
                w["age_seconds"] =
                    json!(age(&w["observed_at"]).or_else(|| age(&usage["observed_at"])));
            }
            w
        };
        let id = format!("{}:{}", a.provider, a.name);
        let read = if ops::facts(a.provider).meter == Reader::OAuth {
            reads.remove(&a.name).unwrap_or(Value::Null)
        } else if ops::facts(a.provider).meter == Reader::Supervisor
            && codex_reads
                .get(&a.name)
                .is_some_and(|r| r["attempted"] == true || r["ok"] == false)
        {
            codex_reads.remove(&a.name).unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        rows.push(json!({"account":id,"account_id":id,"provider":a.provider,
            "supported":meter["supported"],"requires_session":meter["requires_session"],
            "state":usage_state,"fresh":fresh,"source":usage["source"],"semantics":usage["semantics"],
            "observed_at":usage["observed_at"],"age_seconds":age(&usage["observed_at"]),
            "claude_version":usage["claude_version"],
            "short":window("short"),"weekly":window("weekly"),"exhausted":usage["exhausted"],
            "meter":meter,"read":read}));
    }
    Ok(json!({"read_at":now,"accounts":rows}))
}
/// Whether an account row can be chosen for new work.
fn account_selectable(a: &Value, removed: bool) -> bool {
    !removed && a["deletion_id"].is_null() && a["enabled"] == true && a["auth_required"] == false
}
/// Apply the last observed Gemini authentication failure to an account row: a
/// recorded failure marks it `auth_failed` and in need of a login; once cleared (a
/// successful run or login, or newer credentials) a failure-only marking is lifted.
fn project_gemini_auth_failure(paths: &Paths, name: &str, a: &mut Value) {
    use provider::gemini::{auth_failure, auth_mode};
    let home = a["config_home"]
        .as_str()
        .filter(|h| !h.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| provider::native::default_home(paths, ProviderId::Gemini, name).ok());
    // Mode and key presence only (stat); the key itself is never read here.
    a["auth_mode"] = json!(home.as_deref().map(|h| auth_mode::mode(h).as_str()));
    a["api_key_present"] = json!(home.as_deref().map(auth_mode::key_present));
    let failure = home.and_then(|home| auth_failure::current(paths, name, &home));
    let fields = auth_failure::fields(failure.as_ref());
    for key in [
        "auth_failed",
        "auth_failure_reason",
        "auth_failure_observed_at",
    ] {
        a[key] = fields[key].clone();
    }
    if failure.is_some() {
        // Credentials exist but the provider rejected them: a login is needed.
        a["auth_required"] = json!(true);
        if a["auth_detail"].is_null() {
            a["auth_detail"] = json!("AUTH_FAILED");
        }
    } else if a["auth_detail"] == "AUTH_FAILED" {
        // The row was marked only for the failure, which no longer holds.
        a["auth_required"] = json!(false);
        a["auth_detail"] = Value::Null;
    }
}
/// Refresh the cheap, local Gemini auth-failure projection of a cached state's
/// accounts, so a failure recorded (or cleared) after the snapshot shows at once.
fn refresh_cached_accounts(paths: &Paths, value: &mut Value) {
    let Some(accounts) = value["accounts"].as_array_mut() else {
        return;
    };
    let stale_seconds = store::load_config(paths).map(|c| c.stale_seconds).ok();
    for a in accounts {
        if !a["provider"]
            .as_str()
            .is_some_and(|p| ops::holds(p, |f| f.auth_modes))
        {
            continue;
        }
        let Some(name) = a["name"].as_str().map(str::to_owned) else {
            continue;
        };
        if crate::paths::validate_name(&name).is_err() {
            continue;
        }
        project_gemini_auth_failure(paths, &name, a);
        let removed = a["membership"] == "removed";
        a["selectable"] = json!(account_selectable(a, removed));
        if let Some(stale) = stale_seconds {
            a["prefill"] = account_prefill(a, daemon::now(), stale);
        }
    }
}
pub fn project_accounts(paths: &Paths, accounts: Vec<Value>) -> Result<Vec<Value>> {
    let stale_seconds = store::load_config(paths).map_or(300, |c| c.stale_seconds);
    // One process-table scan serves every Codex row.
    let codex_instances = accounts
        .iter()
        .any(|a| ops::holds(a["provider"].as_str().unwrap_or("codex"), |f| f.supervised))
        .then(|| external::host_instances(paths).ok())
        .flatten();
    accounts
        .into_iter()
        .map(|mut a| {
            let name = &a["name"]
                .as_str()
                .context("INVALID_SUPERVISOR_RESPONSE")?
                .to_owned();
            let name = name.as_str();
            // A pre-provider supervisor could only report Codex accounts.
            let provider = ProviderId::parse(a["provider"].as_str().unwrap_or("codex"))?;
            let removed = accounts::removed(paths, provider, name)?;
            a["id"] = json!(format!("{provider}:{name}"));
            a["provider"] = json!(provider);
            a["provider_capabilities"] = json!(provider::capabilities(provider));
            a["membership"] = json!(if removed { "removed" } else { "enrolled" });
            // The account home as used now (contract 1.29.0): an adopted Claude
            // home, else the managed `accounts/<platform>/<name>`, or its legacy
            // path while the layout migration deferred that home (in use).
            let target = layout::target_home(&paths.root, provider, name);
            let home = a["config_home"]
                .as_str()
                .filter(|h| !h.is_empty())
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| layout::account_home(&paths.root, provider, name));
            let deferred = a["config_home"].as_str().is_none_or(str::is_empty) && home != target; // raw-path: both derive from paths.root (one spelling)
            a["home_deferred"] = json!(deferred);
            a["home"] = json!(home);
            project_rename_state(
                paths,
                provider,
                name,
                &home,
                codex_instances.as_deref(),
                &mut a,
            );
            if let Some(id) = a["deletion_id"].as_str() {
                a["deletion"] = json!(account_deletion::status(paths, id)?);
            }
            if ops::facts(provider).auth_modes {
                project_gemini_auth_failure(paths, name, &mut a);
            } else {
                a["auth_mode"] = Value::Null;
                a["api_key_present"] = Value::Null;
            }
            if ops::facts(provider).bypass_warning {
                if let Some(home) = a["config_home"]
                    .as_str()
                    .filter(|h| !h.is_empty())
                    .map(std::path::PathBuf::from)
                    .or_else(|| {
                        provider::native::default_home(paths, ProviderId::Claude, name).ok()
                    })
                {
                    let row = provider::claude::bypass::row(&home);
                    for key in [
                        "bypass_warning",
                        "bypass_warning_value",
                        "bypass_warning_setting",
                    ] {
                        a[key] = row[key].clone();
                    }
                }
            }
            // Contract 1.62.0 (SM8): an older supervisor sends no meter.
            provider::usage_meter::ensure(&mut a, daemon::now(), stale_seconds);
            a["selectable"] = json!(account_selectable(&a, removed));
            a["prefill"] =
                account_prefill(&a, daemon::now(), store::load_config(paths)?.stale_seconds);
            Ok(a)
        })
        .collect()
}

/// Contract 1.30.0 account-name fields: `folder_name` (the backend name that
/// names the folder and the id), `name_mismatch`, `running_sessions` and
/// `backend_rename` (whether "Rename & update backend" can run now, and why not).
fn project_rename_state(
    paths: &Paths,
    provider: ProviderId,
    name: &str,
    home: &std::path::Path,
    codex_instances: Option<&[external::Instance]>,
    a: &mut Value,
) {
    let mismatch = a["display_name"].as_str().is_some_and(|d| d != name);
    a["folder_name"] = json!(name);
    a["name_mismatch"] = json!(mismatch);
    if a["generation"].is_null() {
        a["generation"] = json!(account_rename::generation(
            provider.as_str(),
            name,
            a["display_name"].as_str(),
            a["config_home"].as_str().filter(|h| !h.is_empty()),
        ));
    }
    let running = if ops::facts(provider).supervised {
        codex_instances.map(|all| {
            all.iter()
                .filter(|i| layout::same_home(&i.home, home))
                .count()
        })
    } else if home.exists() {
        native::live_sessions(provider, home).ok().map(|l| l.len())
    } else {
        Some(0)
    };
    a["running_sessions"] = json!(running);
    let reason = if !a["deletion_id"].is_null() {
        Some("ACCOUNT_DELETION_IN_PROGRESS")
    } else if a["membership"] == "removed" {
        Some("ACCOUNT_REMOVED")
    } else if a["config_home"].as_str().is_some_and(|h| !h.is_empty()) {
        Some("ACCOUNT_HOME_ADOPTED")
    } else if account_rename::unresolved_for(paths, provider, name)
        .ok()
        .flatten()
        .is_some()
    {
        Some("ACCOUNT_RENAME_UNRESOLVED")
    } else if running != Some(0) {
        Some("ACCOUNT_SESSIONS_RUNNING")
    } else {
        None
    };
    a["backend_rename"] = json!({"available":reason.is_none(),"reason":reason,
        "update_backend":mismatch,"update_backend_target":a["display_name"]});
}
/// Show or set a Gemini account's authentication mode (`api account auth` and
/// `account auth`). Setting `api_key` with a key stores it (0600, atomic) and runs
/// one headless validation; `google` returns the login plan. The key is never
/// part of the result or of any error.
pub async fn gemini_auth(
    paths: &Paths,
    account: &AccountRef,
    mode: Option<&str>,
    key: Option<provider::gemini::auth_mode::ApiKey>,
) -> Result<Value> {
    use provider::gemini::{self, auth_failure, auth_mode};
    ops::require(
        ops::facts(account.provider).auth_modes,
        "authentication modes are a Gemini account setting",
    )?;
    let mode = mode.map(auth_mode::Mode::parse).transpose()?;
    ensure!(
        key.is_none() || mode == Some(auth_mode::Mode::ApiKey),
        "INVALID_ARGUMENT: --key-stdin is only valid with --mode api-key"
    );
    let enrolled = gemini::account(paths, &account.name)?;
    let home = enrolled.home.clone();
    let mut changed = false;
    let mut validation = Value::Null;
    if let Some(mode) = mode {
        accounts::ensure_available(paths, account.provider, &account.name)?;
        ensure!(
            home.is_dir(),
            "ACCOUNT_HOME_UNAVAILABLE: the Gemini home does not exist"
        );
        if let Some(key) = &key {
            auth_mode::store_key(&home, key)?;
            changed = true;
        }
        ensure!(
            mode != auth_mode::Mode::ApiKey || auth_mode::key_present(&home),
            "API_KEY_REQUIRED: no API key is stored for {}; pass one with --key-stdin",
            account.id()
        );
        changed |= auth_mode::set_mode(&home, mode)?;
        if changed {
            // A new key or mode starts with a clean slate; validation records afresh.
            auth_failure::clear(paths, &account.name);
        }
        if mode == auth_mode::Mode::ApiKey && changed {
            let config = store::load_config(paths)?;
            validation =
                messaging::headless::validate_gemini_key(paths, &config, &account.name, &home)
                    .await;
        }
    }
    // Let the supervisor observe the new state (auth_required) at once.
    let refreshed = account_call(paths, account, "account/refresh", json!({})).await?;
    let current = auth_mode::mode(&home);
    let failure = auth_failure::current(paths, &account.name, &home);
    let running = gemini::live_sessions(&home).map(|l| l.len()).unwrap_or(0);
    let mut value = json!({"account_id":account.id(),"provider":account.provider,
        "auth_mode":current.as_str(),"api_key_present":auth_mode::key_present(&home),
        "auth_required":refreshed["auth_required"].as_bool().unwrap_or(true) || failure.is_some(),
        "changed":changed,"running_sessions":running,
        "applies_to":"sessions_started_after_the_change"});
    let fields = auth_failure::fields(failure.as_ref());
    for key in [
        "auth_failed",
        "auth_failure_reason",
        "auth_failure_observed_at",
    ] {
        value[key] = fields[key].clone();
    }
    if mode == Some(auth_mode::Mode::ApiKey) {
        value["validation"] = validation;
    }
    if current == auth_mode::Mode::Google {
        value["login_required"] = json!(!gemini::auth_status(&home).logged_in);
        if mode.is_some() {
            value["login"] = login_plan(paths, account)?["login"].clone();
        }
    }
    Ok(value)
}

/// The ordered Gemini authentication choices for clients (`auth_modes`). Personal
/// "Login with Google" stays listed but unavailable: Google ended Gemini CLI
/// login for personal accounts (all tiers) on 2026-06-18; the same OAuth flow
/// still serves Workspace accounts.
pub fn gemini_auth_modes() -> Value {
    json!([
        {"id":"google_personal","mode":"google","label":"Google login","available":false,
         "reason":"retired by Google for personal accounts — use Antigravity, API key or Workspace"},
        {"id":"google_workspace","mode":"google","label":"Google Workspace login","available":true,"reason":null},
        {"id":"api_key","mode":"api_key","label":"API key","available":true,"reason":null,
         "input":"stdin_json","field":"api_key"}
    ])
}

/// Exec plan for an interactive provider login; no URL or credential passes
/// through the client.
pub fn login_plan(paths: &Paths, account: &AccountRef) -> Result<Value> {
    Ok(
        json!({"account_id":account.id(),"provider":account.provider,"login":{
        "action":"exec","interactive":true,"credentials_in_client":false,
        "argv":[provider::claude::hooks::executable()?.to_string_lossy(),"--data-dir",paths.root.to_string_lossy(),"account","login",account.id()]}}),
    )
}

async fn account(paths: &Paths, command: AccountCommand) -> Result<Value> {
    match command {
        AccountCommand::Delete {
            id,
            confirm,
            request_id,
        } => {
            let account = account_ref(paths, &id)?;
            if let (Some(confirm), Some(request)) = (confirm, request_id) {
                account_deletion::start(paths, account.provider, &account.name, &request, &confirm)
                    .await
            } else {
                account_deletion::preview(paths, account.provider, &account.name).await
            }
        }
        AccountCommand::Deletions { request_id } => {
            if let Some(id) = request_id {
                Ok(json!(account_deletion::status(paths, &id)?))
            } else {
                Ok(json!(account_deletion::list(paths)?))
            }
        }
        AccountCommand::Limits {
            id,
            short_used,
            weekly_used,
        } => {
            let account = account_ref(paths, &id)?;
            let name = account.name.as_str();
            accounts::ensure_available(paths, account.provider, name)?;
            if let (Some(short), Some(weekly)) = (short_used, weekly_used) {
                ops::require(
                    ops::facts(account.provider).meter != Reader::None,
                    "Gemini and Antigravity report no usage, so there is nothing to place limits on",
                )?;
                ensure!(
                    [short, weekly]
                        .iter()
                        .all(|n| n.is_finite() && (0. ..=100.).contains(n)),
                    "INVALID_ACCOUNT_LIMIT"
                );
                // Delegate to the existing single writer; never edit account files
                // or start/replace a supervisor just to save preferences.
                let value = daemon::call(
                    paths,
                    "account/thresholds",
                    json!({"name":name,"provider":account.provider,"short":short,"weekly":weekly}),
                )
                .await?;
                Ok(json!({"account_id":id,"limits":value["thresholds"],"saved":value["saved"]}))
            } else {
                // Contract 1.62.1: a Codex reading older than the cache period is read now.
                let codex_read = if ops::facts(account.provider).meter == Reader::Supervisor {
                    Some(codex_meter_read(paths, name).await)
                } else {
                    None
                };
                let status = daemon::call(paths, "status", json!({})).await?;
                let a = status["accounts"]
                    .as_array()
                    .and_then(|items| {
                        items.iter().find(|a| {
                            a["name"] == name
                                && a["provider"].as_str().unwrap_or("codex")
                                    == account.provider.as_str()
                        })
                    })
                    .context("ACCOUNT_NOT_FOUND")?;
                let mut usage = a["usage"].clone();
                let mut value = json!({"account_id":id,"limits":a["switch_thresholds"],"saved":false,
                    "usage_fresh":a["usage_fresh"],"usage_state":a["usage_state"]});
                if let Some(read) = codex_read {
                    value["meter_read"] = read;
                }
                // Contract 1.60.0: Claude limit resets are read on demand (cached 60 s).
                if ops::facts(account.provider).meter == Reader::OAuth && a["deletion_id"].is_null()
                {
                    let home = provider::claude::home(
                        paths,
                        name,
                        a["config_home"].as_str().map(std::path::Path::new),
                    )?;
                    let (credits, read) =
                        reset_credit::claude::limits_read(paths, name, &home).await;
                    usage["reset_credits"] = credits;
                    value["reset_credits_read"] = read;
                    // Contract 1.62.0 (SM8): the meter is read on demand too (no session
                    // needed; cached 60 s), then the row shows the current projection.
                    let now = daemon::now();
                    value["meter_read"] = if claude::meter::newest_observation(&home, now)
                        .is_some_and(|t| now - t < claude::meter::CACHE_SECONDS)
                    {
                        Value::Null
                    } else {
                        let client = reset_credit::claude::client(paths)?;
                        claude::meter::read(
                            &client,
                            &home,
                            &account.id(),
                            false,
                            claude::meter::Renew::Allowed,
                        )
                        .await
                    };
                    let now = daemon::now();
                    let (fresh_usage, fresh, usage_state) = claude::project_usage(&home, now);
                    let stale = store::load_config(paths).map_or(300, |c| c.stale_seconds);
                    usage = fresh_usage;
                    usage["meter"] =
                        provider::usage_meter::of(ProviderId::Claude, &usage, now, stale);
                    let meter = &mut usage["meter"];
                    provider::usage_meter::from_home(ProviderId::Claude, &home, meter);
                    value["usage_fresh"] = json!(fresh);
                    value["usage_state"] = json!(usage_state);
                }
                value["usage"] = usage;
                Ok(value)
            }
        }
        AccountCommand::List { platform } => {
            let v = daemon::call(paths, "status", json!({})).await?;
            Ok(json!(
                project_accounts(
                    paths,
                    v["accounts"]
                        .as_array()
                        .context("INVALID_SUPERVISOR_RESPONSE")?
                        .clone()
                )?
                .into_iter()
                .filter(|a| platform.is_none_or(|p| a["provider"] == p.as_str()))
                .collect::<Vec<_>>()
            ))
        }
        AccountCommand::Remove {
            id,
            confirm,
            revision,
        } => {
            let account = account_ref(paths, &id)?;
            if let (Some(confirm), Some(revision)) = (confirm, revision) {
                accounts::remove(paths, account.provider, &account.name, &revision, &confirm).await
            } else {
                accounts::preview_for(paths, account.provider, &account.name).await
            }
        }
        AccountCommand::Restore { id } => {
            let account = account_ref(paths, &id)?;
            accounts::restore(paths, account.provider, &account.name)
        }
        AccountCommand::Usage {
            id,
            start,
            end,
            step,
        } => {
            ensure!(
                start < end && (60..=86400).contains(&step),
                "INVALID_HISTORY_RANGE"
            );
            let account = account_ref(paths, &id)?;
            daemon::call(
                paths,
                "account/history",
                json!({"name":account.name,"provider":account.provider,"start":start,"end":end,"step":step}),
            )
            .await
        }
        AccountCommand::Add { id, config_dir } => {
            let account = AccountRef::parse(&id)?;
            crate::paths::validate_new_account_name(&account.name)?;
            ensure!(
                config_dir.is_none() || ops::facts(account.provider).adopts_config_dir,
                "INVALID_ARGUMENT: --config-dir is only supported for claude accounts"
            );
            accounts::ensure_available(paths, account.provider, &account.name)?;
            let extra = json!({"config_dir":config_dir});
            let mut value = account_call(paths, &account, "account/add", extra).await?;
            if native::is_native(account.provider) {
                // The same plan `account login` returns, so a client can go
                // straight into the interactive login when it is required.
                value["login"] = login_plan(paths, &account)?["login"].clone();
                value["login_required"] = json!(!value["auth"]["problem"].is_null());
            }
            Ok(value)
        }
        AccountCommand::Rename {
            id,
            display_name,
            clear,
            expected_generation,
        } => {
            ensure!(
                clear || display_name.is_some(),
                "INVALID_ARGUMENT: pass --display-name NAME or --clear"
            );
            let display_name = if clear { None } else { display_name };
            let extra =
                json!({"display_name":display_name,"expected_generation":expected_generation});
            id_call(paths, &id, "account/rename", extra).await
        }
        AccountCommand::RenameBackend {
            id,
            new_name,
            expected_generation,
            request_id,
        } => {
            let request_id = request_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            let extra = json!({"new_name":new_name,"expected_generation":expected_generation,"request_id":request_id});
            id_call(paths, &id, "account/rename-backend", extra).await
        }
        AccountCommand::ResetCredit {
            id,
            account,
            credit_id,
            request_id,
            kind,
        } => {
            let id = id
                .or(account)
                .context("INVALID_ARGUMENT: pass codex:NAME or claude:NAME")?;
            let account = account_ref(paths, &id)?;
            let credits = ops::facts(account.provider).reset_credits;
            ops::require(
                credits != Reader::None,
                format_args!(
                    "rate-limit reset credits are a Codex and Claude account feature; {} accounts have none",
                    account.provider
                ),
            )?;
            ensure!(
                kind.is_none() || credits == Reader::OAuth,
                "INVALID_ARGUMENT: --kind is for Claude accounts"
            );
            if credits == Reader::OAuth {
                let kind = kind
                    .as_deref()
                    .map(reset_credit::claude::parse_kind)
                    .transpose()?;
                let request_id = request_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                reset_credit::validate_request_id(&request_id)?;
                accounts::ensure_available(paths, account.provider, &account.name)?;
                return reset_credit::claude::command(
                    paths,
                    &account.name,
                    credit_id,
                    kind,
                    request_id,
                )
                .await;
            }
            if let Some(credit) = &credit_id {
                ensure!(
                    !credit.trim().is_empty() && credit.len() <= 256,
                    "INVALID_ARGUMENT: --credit-id must be 1-256 characters"
                );
            }
            let request_id = request_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            reset_credit::validate_request_id(&request_id)?;
            accounts::ensure_available(paths, account.provider, &account.name)?;
            let extra = json!({"credit_id":credit_id,"request_id":request_id});
            account_call(paths, &account, "account/reset-credit", extra)
                .await
                .map_err(supervisor_code)
        }
        AccountCommand::LiveSteering {
            id,
            enable,
            disable,
        } => {
            let enable = json!({"enable":switch(enable, disable)});
            id_call(paths, &id, "account/live-steering", enable).await
        }
        AccountCommand::BypassWarning { id, skip, show } => {
            let skip = json!({"skip":switch(skip, show)});
            id_call(paths, &id, "account/bypass-warning", skip).await
        }
        AccountCommand::Reorder { id, position } => {
            let account = account_ref(paths, &id)?;
            accounts::ensure_available(paths, account.provider, &account.name)?;
            let position = json!({"position":position});
            account_call(paths, &account, "account/reorder", position).await
        }
        AccountCommand::RestartServer { id } => restart_server(paths, &id).await,
        AccountCommand::Auth {
            id,
            mode,
            key_stdin,
        } => {
            let account = account_ref(paths, &id)?;
            let key = if key_stdin {
                let bytes = stdin_take(32769)?;
                ensure!(
                    bytes.len() <= 32768,
                    "INVALID_REQUEST: the stdin request is too large"
                );
                #[derive(serde::Deserialize)]
                #[serde(deny_unknown_fields)]
                struct KeyRequest {
                    api_key: String,
                }
                // Never echo serde's message: it can quote the input.
                let request: KeyRequest = serde_json::from_slice(&bytes).map_err(|_| {
                    anyhow::anyhow!(
                        "INVALID_REQUEST: stdin must be the JSON object {{\"api_key\":\"...\"}}"
                    )
                })?;
                Some(provider::gemini::auth_mode::ApiKey::new(&request.api_key)?)
            } else {
                None
            };
            gemini_auth(paths, &account, mode.as_deref(), key).await
        }
        AccountCommand::Login { id } if native::is_native(AccountRef::parse(&id)?.provider) => {
            let account = account_ref(paths, &id)?;
            native::account(paths, account.provider, &account.name)?;
            login_plan(paths, &account)
        }
        command => {
            let (method, id) = match command {
                AccountCommand::ManagedHome { id } => ("account/managed-home", id),
                AccountCommand::Refresh { id } => ("account/refresh", id),
                AccountCommand::Login { id } => ("account/login", id),
                AccountCommand::Logout { id } => ("account/logout", id),
                AccountCommand::Enable { id } => ("account/enable", id),
                AccountCommand::Disable { id } => ("account/disable", id),
                _ => unreachable!(),
            };
            let account = account_ref(paths, &id)?;
            accounts::ensure_available(paths, account.provider, &account.name)?;
            account_call(paths, &account, method, json!({})).await
        }
    }
}

/// `--on`/`--off` of a show-or-set flag pair: `Some(true)`, `Some(false)` or `None` (show).
pub fn switch(on: bool, off: bool) -> Option<bool> {
    if on {
        Some(true)
    } else if off {
        Some(false)
    } else {
        None
    }
}

/// The supervisor's own code (UNSUPPORTED_PROVIDER_OPERATION, ...), not REQUEST_FAILED.
fn supervisor_code(e: anyhow::Error) -> anyhow::Error {
    let text = e.to_string();
    anyhow::anyhow!("{}", text.strip_prefix("REQUEST_FAILED: ").unwrap_or(&text))
}

/// [`account_call`] on the account an `ID` argument names.
async fn id_call(paths: &Paths, id: &str, method: &str, extra: Value) -> Result<Value> {
    account_call(paths, &account_ref(paths, id)?, method, extra).await
}

/// The supervisor's refusal texts of `account/restart-server` and the codes they get here.
const RESTART_CODES: [(&str, &str); 4] = [
    ("poll in progress", "ACCOUNT_POLL_IN_PROGRESS"),
    ("still serving", "SESSION_OPERATION_IN_PROGRESS"),
    ("another Codex terminal", "ACCOUNT_BUSY"),
    ("legacy direct", "ACCOUNT_BUSY"),
];

/// `account restart-server` (1.72.3): the supervisor restart (retried while a poll runs), then the process.
async fn restart_server(paths: &Paths, id: &str) -> Result<Value> {
    let account = account_ref(paths, id)?;
    if !ops::facts(account.provider).supervised {
        return Err(provider::stop_shape::Unsupported(provider::NO_SERVER).into());
    }
    daemon::ensure_started(paths).await?;
    let params = json!({"name":account.name,"provider":account.provider});
    let restart = daemon::call_retry(paths, "account/restart-server", params).await;
    restart.map_err(|e| {
        let text = supervisor_code(e).to_string();
        let code = RESTART_CODES.iter().find(|(m, _)| text.contains(m));
        let code = code.map_or(String::new(), |(_, c)| format!("{c}: "));
        anyhow::anyhow!("{code}{text}")
    })?;
    let home = paths.account(&account.name)?;
    let server = crate::control::Control::connect(&home).await?.server();
    let (pid, process_start) = server.context("the restarted server's process is unknown")?;
    Ok(json!({"account_id":account.id(),"restarted":true,"pid":pid,"process_start":process_start}))
}

/// One supervisor call about an account (`name`, `provider` and the `extra` fields), after
/// starting the supervisor.
pub async fn account_call(
    paths: &Paths,
    account: &AccountRef,
    method: &str,
    extra: Value,
) -> Result<Value> {
    daemon::ensure_started(paths).await?;
    let mut params = json!({"name":account.name,"provider":account.provider});
    if let (Some(p), Value::Object(extra)) = (params.as_object_mut(), extra) {
        p.extend(extra);
    }
    daemon::call(paths, method, params).await
}

/// The Gemini provider entry of `api capabilities` (built apart: the whole document
/// exceeds the `json!` macro recursion limit).
fn gemini_provider() -> Value {
    json!({"id":"gemini","implemented":true,"enrollment":true,"adopt_config_dir":false,"login":"interactive_exec","usage":false,"usage_state":"unsupported","usage_source":crate::provider::gemini::USAGE_SOURCE,
        "new":true,"resume":true,"rename":true,"native_rename":false,"stop":false,
        "account_switch":false,"restart":false,"submit":true,"queue":true,
        "account_deletion":true,"account_removal":true,"account_rename":true,"account_refresh":true,"account_limits":false,"new_account_name_max":crate::paths::NEW_ACCOUNT_NAME_MAX,
        "headless_delivery":{"version":1,"command":"send","modes":["resume","new"],"semantics":"headless_print","requires_stopped_session":true,"timeout_seconds":{"default":crate::messaging::headless::DEFAULT_TIMEOUT_SECONDS,"max":crate::messaging::headless::MAX_TIMEOUT_SECONDS},"timeout_is_uncertain":true,"automatic_replay":false,"cancellation":false,"approval_mode":crate::messaging::headless::GEMINI_APPROVAL_MODE},
        "force_interrupt":false,"steer":true,"input_delivery":crate::messaging::claude_steer::gemini::input_delivery(),"cross_provider_conversion":false,
        "auth_modes":gemini_auth_modes(),"auth_command":{"since_revision":21,"command":"account auth","modes":["google","api_key"],"key_input":"stdin_json","validation_timeout_seconds":crate::messaging::headless::GEMINI_VALIDATION_SECONDS,"unsupported_modes":["vertex"]},
        "operations":crate::provider::capabilities(ProviderId::Gemini)})
}

/// The Antigravity provider entry of `api capabilities` (revision 24).
fn antigravity_provider() -> Value {
    json!({"id":"antigravity","implemented":true,"since_revision":24,"enrollment":true,"adopt_config_dir":false,"login":"interactive_exec","usage":false,"usage_state":"unsupported","usage_source":crate::provider::antigravity::USAGE_SOURCE,
        "new":true,"resume":true,"rename":true,"native_rename":false,"stop":true,
        "account_switch":false,"restart":false,"submit":true,"queue":true,
        "account_deletion":true,"account_removal":true,"account_rename":true,"account_refresh":true,"account_limits":false,"new_account_name_max":crate::paths::NEW_ACCOUNT_NAME_MAX,
        "headless_delivery":{"version":1,"command":"send","modes":["resume","new"],"semantics":"headless_print","requires_stopped_session":true,"timeout_seconds":{"default":crate::messaging::headless::DEFAULT_TIMEOUT_SECONDS,"max":crate::messaging::headless::MAX_TIMEOUT_SECONDS},"timeout_is_uncertain":true,"automatic_replay":false,"cancellation":false,"approval":"agy default (never --dangerously-skip-permissions)","print_timeout":true,"new_conversation":"empty conversation created first, without a prompt"},
        "force_interrupt":false,"steer":true,"input_delivery":crate::messaging::claude_steer::antigravity::input_delivery(),"cross_provider_conversion":false,
        "operations":crate::provider::capabilities(ProviderId::Antigravity)})
}

/// `capabilities.session_spaces` (contract 1.48.0). `session_names` is unchanged.
fn session_spaces_capability() -> Value {
    json!({"since_contract":"1.48.0","version":1,"id_format":"<space>:<name>","separator":":",
        "space_source":"herdr_workspace_label","row_fields":["space","name","canonical"],
        "unique_within_space":true,"case_insensitive":true,"host_shows":"bare_name",
        "target_forms":["id","canonical","bare"],"ambiguous_error":"AMBIGUOUS_SESSION",
        "name_exists_error":"SESSION_NAME_EXISTS","mismatch_error":"SPACE_MISMATCH",
        "create_space":{"flag":"--create-space","commands":["resume","session add-to-herdr","move-space"],
            "request_field":null,"exists_error":"WORKSPACE_NAME_EXISTS"},
        "rename_moves":false,"set_space":{"command":"session set-space","refused_live":"ALREADY_IN_HERDR"},
        "resolve":{"command":"session resolve"},"from_name":"canonical_when_fits_64",
        "from_component":{"since_contract":"1.50.0","version":1,"command":"send","request_field":"from_component",
            "env":crate::provider::claude::native_peer::COMPONENT_ENV,"field_wins_over_env":true,
            "pattern":"^[A-Za-z0-9][A-Za-z0-9._-]{0,39}$","invalid_field_error":"INVALID_ARGUMENT",
            "invalid_env":"ignored_with_stderr_warning","from_name":"<component>","from_mode":"prompting",
            "changed_in":{"contract":"1.51.0","from_name":"bare_component_was_sessionsation_prefixed"},
            "collision_fallback":"sessionsation:<component>",
            "collision_rule":{"compares":"session_names_all_spaces_and_sessionsation","case_insensitive":true,
                "checked_at":"admission","catalog_unreadable":"collision_fallback","refused":false,
                "env_collision":"stderr_warning"},
            "prefixed_fact":{"field":"from_component_prefixed","value":crate::caller_origin::COMPONENT_PREFIXED_COLLISION},
            "applies_when":"caller_not_a_managed_session","session_caller":"own_name_kept",
            "ignored_fact":{"field":"from_component_ignored","value":crate::caller_origin::COMPONENT_IGNORED_SESSION},
            "providers_enveloped":["claude"],"codex_text_unchanged":true},
        "backfill":"placement_then_auto_recover_then_null","generation_includes_space":false,
        "inactive_keeps_space":true,
        "resume_default":"stored_space_reused_or_recreated_with_its_label"})
}

pub fn capabilities() -> Value {
    let mut value = json!({"api_version":VERSION,"package_version":env!("CARGO_PKG_VERSION"),"contract_revision":CONTRACT_MINOR,"version_discovery":true,"archive_filter":{"values":["active","archived","all"],"default":"active","unknown_retained":true},"providers":[
        {"id":"codex","implemented":true,"enrollment":true,"usage":true,
         "new":true,"resume":true,"account_switch":true,"restart":true,
         "submit":true,"queue":true,"delivery":"non_steering_native_queue",
         "account_deletion":true,"account_removal":true,"account_rename":true,"account_limits":true,"new_account_name_max":crate::paths::NEW_ACCOUNT_NAME_MAX,"purge":false,"force_interrupt":false,"steer":true,"cross_provider_conversion":false,"operations":crate::provider::capabilities(ProviderId::Codex)},
        {"id":"claude","implemented":true,"enrollment":true,"adopt_config_dir":true,"login":"interactive_exec","usage":true,"usage_source":claude::USAGE_SOURCE,
         "new":true,"resume":true,"rename":true,"native_rename":false,"stop":true,
         "account_switch":true,"restart":false,"submit":false,"queue":false,
         "account_deletion":true,"account_removal":true,"account_rename":true,"account_refresh":true,"account_limits":true,"new_account_name_max":crate::paths::NEW_ACCOUNT_NAME_MAX,"headless_delivery":{"version":1,"command":"send","modes":["resume","new"],"semantics":"headless_print","requires_stopped_session":true,"timeout_seconds":{"default":crate::messaging::headless::DEFAULT_TIMEOUT_SECONDS,"max":crate::messaging::headless::MAX_TIMEOUT_SECONDS},"timeout_is_uncertain":true,"automatic_replay":false,"cancellation":false},
         "force_interrupt":false,"steer":false,"cross_provider_conversion":false,
         "operations":crate::provider::capabilities(ProviderId::Claude)},
        gemini_provider(),
        antigravity_provider()
    ],"account_names":{"unique_across_providers":true,"id_format":"<provider>:<name>"},"attachment_lookup":{"version":1,"command":"attachment","discovery":false,"checks":["catalog_generation","pid_start_time"]},"relocation":{"version":1,"preview":true,"move_files":true,"non_steering":true},"launch":{"version":1,"validate":true,"start":true,"status":true,"list":true,"admission":{"commit":"receipt","orphan":"free_under_lock","expiry_s":crate::launch::EXPIRY_SECONDS,"expiry_gate":"first_start"}},"resume":{"version":1,"unfinished_confirmation":true,"directory_selection":true,"validate":true,"start":true,"status":true,"list":true},"hosts":["tmux","herdr"],"identity":"stable_backend_session_uuid",
    "mutations_require":"expected_generation","watch":"complete_ndjson_snapshots",
    "batch_observation":{"command":"observations","max_targets":64,"concurrency":8,"native_budget_seconds":5,"policies":["if_stale","refresh","cached_only"],"cache_hits_renew_evidence":false},
    "session_observation":{"command":"observe","native_timeout_seconds":5,"valid_for_seconds":5,"passive":true},
    "turn_observation":{"version":1,"command":"turn-target","includes_terminal_turns":true,"requires_sending_enabled":false,"sends_input":false,"starts_process":false,"association":"turn_only"},
    "steering":{"version":1,"automatic_compaction":"native_pending_until_continuation","dedicated_compact_turn":"native_rejects_without_injection","compaction_verified_profiles":["0.164.0","0.165.0","0.166.0"],"command":"send","mode":"steer","target_command":"steer-target","providers":["codex"],"requires_expected_turn_id":true,"requires_expected_runtime_generation":true,"requires_expected_generation":true,"acceptance_only":false,"reply_correlation":"after_steer_item","automatic_replay":false,"queue_fallback":false,"starts_process":false,"interrupts":false},"native_protocol":{"supported_versions":crate::messaging::NATIVE_PROFILES,"version_source":"initialize.userAgent","unknown_versions":"fail_closed"},"message_recovery":{"command":"send","mode":"resume","plan_command":"recovery-plan","reconcile_command":"recovery-reconcile","retained_live_attachment":true,"exited_process":true,"hosts":["herdr","tmux"],"explicit_only":true,"same_conversation":true,"launch_is_not_message_acceptance":true,"exact_item_idle_start":true,"ordinary_send_rejects_terminal_state":true,"start_ack_is_not_input_recorded":true,"owner_reservation_required":"message-recoveries"},
    "receipt_observation":{"poll_min_seconds":5,"public_correlation":true,"resumable_local_summary_scan":true,"native_budget_seconds":5,"max_turns":1000,"partial_match_is_not_delivery":true},
    "conversation_archive":{"version":1,"list":true,"archive":true,"restore":true,"delete":true,"compression":"gzip","storage":"sessionsation_data_root","account_wait":{"since_contract":"1.55.0","phase":"waiting_for_account","window_seconds":120},"wait":{"since_contract":"1.55.0","flag":"--wait","timeout_seconds":300,"errors":["OPERATION_FAILED","OPERATION_TIMEOUT","ACCOUNT_BUSY"]}},
    "placement":{"version":1,"command":"api placements","catalog_field":"placement","host_scoped":true,"last_known":true,"freshness_seconds":30},"space_move":{"version":1,"host":"herdr","existing_spaces":true,"preserves_process":true,"recovery":"read_only_reconciliation"},"checkpoints":{"version":1,"command":"api checkpoints","association":"turn_only","delivery_evidence":false,"page_size":50,"retained_events":256,"max_revisions":4096,"max_response_bytes":crate::messaging::checkpoints::MAX_RESPONSE_BYTES,"response_bytes_include":"json_envelope_and_newline","history_modes":["legacy","paginated"],"native_read_max_bytes":8388608,"legacy_turn_item_limit":8192},"session_names":{"version":1,"live_herdr_source":"host_tab_label","retained_when_unobserved":true,"host_labels_unique":false,"rename_updates_host":true},"session_details":true,"session_timing":true,"detach_stops_agent":false});
    for provider in value["providers"].as_array_mut().into_iter().flatten() {
        provider["account_logout"] = json!(
            provider["id"]
                .as_str()
                .and_then(ops::facts_of)
                .is_none_or(|f| f.lists_account_logout)
        );
        provider["session_name_max"] = json!(crate::model::SESSION_NAME_MAX);
        provider["account_display_name_max"] = json!(crate::paths::ACCOUNT_DISPLAY_NAME_MAX);
    }
    value["contract_version"] = json!(CONTRACT_VERSION);
    value["session_spaces"] = session_spaces_capability();
    value["state_cached"] = json!(true);
    // Revision 17: Claude and Gemini archive/restore/delete (moved native files).
    value["conversation_archive"]["providers"] =
        json!(["codex", "claude", "gemini", "antigravity"]);
    value["conversation_archive"]["native"] = json!({"version":1,"since_revision":17,"providers":["claude","gemini","antigravity"],
        "storage":"moved_native_files","compression":"none","restore_target":"original_account_home",
        "scope":"exact_conversation_ids_including_previous_conversation_ids","delete_removes_catalog_entry":true,
        "delete_removes_merged_aliases":true,"delete_staging":"deletions","dead_registry_entries_deleted":true,
        "credentials_touched":false,"session_capabilities":["archive","restore","delete"],
        "refusal_reasons":["SESSION_RUNNING","SESSION_HOSTED","SESSION_STATE_UNKNOWN","ACCOUNT_DELETED","HISTORY_UNAVAILABLE","HISTORY_IN_USE","HISTORY_SYMLINK","SESSION_ALREADY_ARCHIVED","SESSION_NOT_ARCHIVED","RESTORE_CONFLICT","ACCOUNT_HOME_CHANGED"]});
    // Revision 15: steer replies are attributed after the steer's own input item.
    value["steering"]["reply_observation"] = json!({"since_revision":15,"command":"receipt","native_method":"thread/turns/list","items_view":"full","scope":"steered_turn_only","anchor":"user_message_client_id","window":"until_next_user_input_or_turn_end","max_pages":8,"max_text_bytes":65536,"final_only_when_turn_completed":true});
    // Revision 18: bounded receipt stores with tombstoned retirement.
    let retention = config::Config::default();
    // Revision 32: journaled inline run/resume with --name.
    value["inline_launch"] = inline::capability();
    value["receipt_retention"] = json!({"since_revision":18,"capacity_per_store":10000,"default_terminal_retention_days":retention.receipt_retention_days,"default_unknown_horizon_days":retention.receipt_unknown_horizon_days,"age_from":"expires_at_or_last_update","horizon_state":"expired","horizon_reason":"outcome_unknown_at_retention_horizon","retired_ids":"tombstoned_never_reaccepted","retired_error":"RECEIPT_RETIRED","settings":["receipt_retention_days","receipt_unknown_horizon_days"],"recovery_journals_retained":true,
        "delivered_journal_states_retire_as_terminal":crate::messaging::DELIVERED_JOURNAL_STATES,
        "delivered_requires":{"since_contract":"1.52.0","phase":["written","complete"],"worker":"stopped",
            "native_accepted_excludes":"claude_peer_silent_transport_accept","tombstone_state":"real_state"},
        "config_error_reported":{"since_contract":"1.52.0","command":"retention run","fields":["config_error","policy"],"fallback":"built_in_defaults"}});
    // Revision 19: permission mode of newly started provider processes.
    value["launch_permissions"] = json!({"since_revision":19,"values":["yolo","default"],"built_in_default":crate::config::Config::default().launch_permissions.as_str(),"setting":"launch_permissions","request_field":"permissions","requests":["launch","resume-launch"],"cli_option":"--permissions","codex":{"yolo":{"approval_policy":"never","sandbox":"danger-full-access"}},"claude":{"yolo":"--dangerously-skip-permissions"},"gemini":{"yolo":"--approval-mode yolo"},"antigravity":{"yolo":"--dangerously-skip-permissions"},"applies_to":["new","resume","restart","account_switch","hosted"],"headless_delivery":"unchanged"});
    // Revision 20: folder trust pre-accepted for yolo Claude starts.
    value["claude_folder_trust"] = json!({"since_revision":20,"setting":"claude_pretrust_folders","built_in_default":crate::config::Config::default().claude_pretrust_folders,"applies_when":"launch_permissions_yolo","applies_to":["interactive","hosted"],"config_file":"CLAUDE_CONFIG_DIR/.claude.json","key":"projects.<directory>.hasTrustDialogAccepted","other_content":"preserved","symlink":"refused","credentials_read":false});
    // Revision 25: folder trust pre-accepted for yolo Antigravity starts.
    value["antigravity_folder_trust"] = json!({"since_revision":25,"setting":"antigravity_pretrust_folders","built_in_default":crate::config::Config::default().antigravity_pretrust_folders,"applies_when":"launch_permissions_yolo","applies_to":["interactive"],"config_file":"AGY_ACCOUNT_HOME/.gemini/antigravity-cli/settings.json","key":"trustedWorkspaces","match":"exact_directory","other_content":"preserved","symlink":"refused","credentials_read":false});
    // Revision 25: Antigravity stop, archive, restore and delete.
    value["antigravity_lifecycle"] = json!({"since_revision":25,"stop":{"method":"sigterm_exact_process","verified_by":["pid","process_start","command_line","account_home","conversation"],"wait_seconds":crate::provider::antigravity::STOP_SECONDS,"sigkill":false,"flushes_state":true,"errors":["SESSION_NOT_RUNNING","SESSION_STATE_UNVERIFIED","AMBIGUOUS_SESSION","STOP_TIMEOUT","STOP_UNAVAILABLE","STOP_FAILED"]},
        "archive":{"files":["conversations/<id>.db","conversations/<id>.db-wal","conversations/<id>.db-shm","brain/<id>/","annotations/<id>.pbtxt","presence/<id>.lock"],"index_row":"conversation_summaries.db row saved then removed in one SQLite transaction after a backup","delete_also_removes":["jetbox_summaries_proto.pb entry"],"unchanged":["history.jsonl","implicit/"],"match":"exact_conversation_id","refused_while":"a verified agy process (interactive or headless) holds the conversation"}});
    // Contract 1.59.0: Claude stop.
    value["claude_lifecycle"] = json!({"since_contract":"1.59.0","version":1,"stop":{"method":"sigterm_exact_process","verified_by":["registry_pid","process_start","account_home","conversation"],"signal_handle":"pidfd","wait_seconds":claude::stop::STOP_SECONDS,"sigkill":false,"busy_turn":"interrupted","result_field":"interrupted_turn","not_running":"already_stopped","archived":"already_stopped with archived:true","refused":{"background":ops::UNSUPPORTED,"hosted":"HOSTED_SESSION","unregistered":"SESSION_STATE_UNVERIFIED"},"errors":["SESSION_STATE_UNVERIFIED","AMBIGUOUS_SESSION","STOP_TIMEOUT","STOP_UNAVAILABLE","STOP_FAILED"],"retryable":["STOP_TIMEOUT"]},"restart":false});
    // Contract 1.61.0: `api stop --wait` for every provider.
    value["stop_wait"] = json!({"since_contract":"1.61.0","flag":"--wait","providers":{"codex":"polls the terminate job to its end","claude":"already synchronous","antigravity":"already synchronous"},"timeout_seconds":300,"timeout_env":"SESSIONSATION_OPERATION_WAIT_MS","errors":["OPERATION_FAILED","OPERATION_TIMEOUT"],"retryable":["OPERATION_TIMEOUT"],"disable_auto_start":"after the stop completed (with --wait)"});
    value["stop_interrupt"] = json!({"since_contract":"1.68.2","flag":"--interrupt","providers":{"codex":"turn/interrupt on the active turn, then the terminate job ends the session at idle","claude":"accepted; the stop always interrupts","antigravity":"accepted; the stop always interrupts"},"result_field":"interrupted_turn"});
    value["stop_discard_queued"] = json!({"since_contract":"1.69.3","flag":"--discard-queued","cancels":"the session's own pending_local, held and native_accepted public input, through api cancel","codex_native_items":"items no receipt names are deleted (thread/queue/delete) and reported","result_fields":["discarded_messages","not_discarded","discarded_native_items"],"on_error":"the same fields in error","without_flag":{"codex_queued_input":"QUEUED_INPUT before turn/interrupt with --interrupt, or when the last turn is interrupted (queue paused); otherwise the stop job is queued"}});
    // Contract 1.62.0: provider parity SM7 (session env var), SM8 (usage meter), SM3 (session meters).
    value["session_env"] = json!({"since_contract":"1.62.0","var":crate::provider::SESSION_ENV,
        "value":"the session id (api state sessions[].id), not the provider conversation id",
        "providers":["codex","claude","gemini","antigravity"],
        "launch_paths":["launch","session launch","resume","auto-start","auto-recover","restart","account switch","hosted","headless","add-to-herdr"],
        "codex":"the thread's tool shells (shell_environment_policy.set on thread/start and thread/resume) and the TUI",
        "inherited":"scrubbed: a child never carries its caller's id"});
    value["usage_meter"] = json!({"since_contract":"1.62.0","field":"accounts[].usage.meter","command":"usage","args":["--account","--cached"],
        "keys":["supported","requires_session","source","fresh","all_windows_fresh","observed_at","age_seconds","windows","reason","upstream_identity","last_read_error"],
        // Contract 1.73.10: the stored last read attempt when it failed.
        "last_read_error":{"since_contract":"1.73.10","shape":["code","message","attempted_at"],"null":"the last attempt succeeded, none is recorded, or the provider stores none","providers":["claude"],"reason_suffix":"; the last read failed: <message>","not_retryable":["AUTH_REQUIRED","USAGE_READ_FORBIDDEN"]},
        // Contract 1.73.6: a fingerprint of the upstream account, never the raw id.
        "upstream_identity":{"since_contract":"1.73.6","value":"lowercase hex sha256(\"<provider>:\" + upstream account id)","cached":"per file by mtime and size","state_cached":"as old as the snapshot (snapshot.fresh)","null":"the provider has no upstream account id here, or it is unreadable","meaning":{"codex":"the same user in the same ChatGPT account or workspace; without an id_token user claim, the same account_id (a whole Business/Team/Enterprise workspace)","claude":"the same Claude user account"},"sources":{"codex":"auth.json tokens.account_id + \":\" + the id_token payload https://api.openai.com/auth.chatgpt_user_id, else sub (unverified; account_id alone without one)","claude":".claude.json oauthAccount.accountUuid (the user account, not the organization)","gemini":null,"antigravity":null},"raw_id_returned":false},
        "windows":["five_hour","seven_day"],
        // Contract 1.67.0: each present window has its own freshness; meter.fresh is the newest reading's.
        "window_fields":{"since_contract":"1.67.0","per_window":["fresh","age_seconds"],"meter":["all_windows_fresh"],
            "rule":"fresh and age_seconds come from the window's own observed_at (same bound as meter.fresh; past its own reset is never fresh); all_windows_fresh is true when every present window is fresh; a null window stays null with its window_reasons entry","meter_fresh":"the newest reading"},
        "providers":{"codex":{"supported":true,"requires_session":false,"source":["app_server"]},
            // guard-allow(oauth): capability text names the usage path; the read goes through provider::claude::oauth
            "claude":{"supported":true,"requires_session":false,"source":["statusline","oauth"],"oauth_read":"GET /api/oauth/usage?cedar_ember=1&skip_spend=1","cache_seconds":claude::meter::CACHE_SECONDS,"background_refresh_seconds":claude::meter::REFRESH_SECONDS,"background_renews_token":false},
            "gemini":{"supported":false,"reason":crate::provider::usage_meter::GEMINI_REASON},
            "antigravity":{"supported":false,"reason":crate::provider::usage_meter::ANTIGRAVITY_REASON}},
        "never_lowers_within_reset_cycle":true,"same_cycle_seconds":claude::SAME_CYCLE_SECONDS,"credentials_returned":false,
        // Contract 1.65.0: every window names its reset cycle; a redeem starts a new one.
        "cycles":{"since_contract":"1.65.0","window_keys":["cycle","cycle_started_at","cycle_reason"],
            "reasons":crate::provider::usage_cycle::REASONS,"also_on":["usage.short","usage.weekly"],
            "rule":"within one cycle used_percent never goes down; a redeem starts a new cycle (even with the same resets_at) that the next OAuth reading closes even when lower, a statusline reading only when not lower; readings older than the cycle or the recorded one are kept out",
            "confirm_lower_seconds":crate::provider::usage_cycle::CONFIRM_SECONDS,
            "redeem_detected_by":{"claude":["reset_credit_outcome_reset","resets_left_fell","grant_gone","provider_lowered_confirmed"],"codex":["reset_credit_outcome_reset","available_fell","provider_lowered"]}},
        "reset_credits":{"field":"usage.reset_credits","keys":["fresh","age_seconds"],"refreshed_with_meter":true},
        // Contract 1.65.0: windows that start on first use, and why a window is null or old.
        "starts_on_first_use":{"field":"windows.*.starts_on_first_use","claude":["five_hour","seven_day"],"codex":[],
            "claude_rule":"the usage answer names the window with resets_at null and utilization 0 or null: the window has not started; shown as used_percent 0, resets_at null, cycle_reason natural",
            "codex_rule":"every window of account/rateLimits/read carries resetsAt (a reading without one is refused), so a Codex window never starts on first use"},
        "window_reasons":{"field":"usage.meter.window_reasons","non_null_when":["window null","window past its resets_at"]}});
    value["session_meters"] = json!({"since_contract":"1.62.0","fields":crate::provider::session_meters::FIELDS,
        "per_field":["<field>_source","<field>_observed_at","<field>_reason"],"extra":["context_tokens","context_window_size"],
        "sources":{"context_pct":{"claude":"statusline","codex":"rollout","gemini":null,"antigravity":null},
            "subagents_running":{"claude":"hook_events","codex":null,"gemini":null,"antigravity":null},
            "background_tasks":{"claude":null,"codex":null,"gemini":null,"antigravity":null}},
        // Contract 1.64.0: Claude subagents counted from SubagentStart/SubagentStop hook events.
        "subagents_running_since_contract":"1.64.0",
        "unknown":"null with <field>_reason, never a guess","cached_state":true});
    // Contract 1.63.0 (SM4, P1): observe and stop have one shape for every provider.
    value["observe_conversation"] = json!({"since_contract":"1.63.0","command":"observe","field":"conversation",
        "fields":crate::provider::conversation::FIELDS,"per_field":["<field>_source","<field>_reason"],
        "history":{"flag":"--history","default":crate::provider::conversation::DEFAULT_TURNS,"max":crate::provider::conversation::MAX_TURNS},
        "max_text_bytes":crate::provider::conversation::MAX_TEXT,"max_turn_text_bytes":crate::provider::conversation::MAX_TURN_TEXT,
        "tail_bytes":crate::provider::conversation::TAILS,
        "sources":{"codex":"rollout","claude":"transcript","antigravity":"transcript_log","gemini":null},
        "providers":{"codex":{"supported":true},"claude":{"supported":true},"antigravity":{"supported":true},
            "gemini":{"supported":false,"reason":crate::provider::conversation::GEMINI_UNSUPPORTED}},
        "batch":"api observations stays Codex-only"});
    // Contract 1.64.0 (SM5, SM6): session events and hook installation for every provider.
    value["session_events"] = provider::events::capability();
    value["hooks"] = provider::hooks::capability();
    value["stop_result"] = json!({"since_contract":"1.63.0","keys":crate::provider::stop_shape::KEYS,
        "both_session_ids_until":"1.64.0","unknown":"null",
        "providers":{"codex":{"supported":true},"claude":{"supported":true},"antigravity":{"supported":true},
            "gemini":{"supported":false,"reason":crate::provider::conversation::GEMINI_UNSUPPORTED}},
        "launch_exit":{"code":"PROVIDER_EXITED","window_seconds":crate::launch::LAUNCH_EXIT_WINDOW_SECONDS,"window_env":"SESSIONSATION_LAUNCH_EXIT_WINDOW_SECONDS"},
        "typing_guard":{"checked":["before_first_key","before_enter"],"codes":["TERMINAL_PROVIDER_EXITED","TERMINAL_PANE_IS_SHELL"]}});
    // Contract 1.64.0 (SM1): one live send request for every provider.
    value["send_request"] = provider::send::capability();
    // Revision 21: per-account Claude bypass-permissions warning.
    value["claude_bypass_warning"] = json!({"since_revision":22,"setting":"skipDangerousModePermissionPrompt","config_file":"CLAUDE_CONFIG_DIR/settings.json","command":"account bypass-warning claude:NAME [--skip|--show]","values":["skip","show"],"new_accounts_default":"skip","account_row_fields":["bypass_warning","bypass_warning_value","bypass_warning_setting"],"event":"account.bypass_warning_skipped|shown","other_keys":"preserved","symlink":"refused","credentials_read":false});
    // 1.27.0: default statusLine for new managed Claude homes.
    value["data_layout"] = json!({"since_contract":"1.29.0","version":crate::layout::VERSION,"directories":[layout::REGISTRY,layout::SESSIONS,layout::OPERATIONS,layout::MESSAGING,layout::CACHE,layout::LOGS,layout::ACCOUNTS],"account_home":"accounts/<platform>/<name>","account_fields":{"home":"the account home in use (adopted, managed, or a deferred legacy path)","home_deferred":"true while the layout migration left an in-use home at its legacy path"},"commands":["layout status","layout migrate --backup DIR [--dry-run]","layout rollback [--dry-run]"],"legacy_root":"LAYOUT_MIGRATION_REQUIRED","interrupted":"LAYOUT_MIGRATION_IN_PROGRESS"});
    value["retention"] = crate::retention::describe();
    // 1.30.0: per-provider account names, display/backend names and the backend rename.
    value["account_names"] = json!({"since_contract":"1.30.0","unique_across_providers":false,"unique_per_provider":true,"id_format":"<provider>:<name>","ambiguous_bare_name_error":"ACCOUNT_AMBIGUOUS",
        "row_fields":["folder_name","display_name","name_mismatch","running_sessions","generation","backend_rename"],
        "rename_only":{"command":"account rename","args":["id","--display-name|--clear","--expected-generation?"],"allowed_while_sessions_run":true,"changes":["display_name"]},
        "rename_backend":{"command":"account rename-backend","args":["id","new_name?","--expected-generation","--request-id?"],"update_backend_without_new_name":true,
            "refused_while_sessions_run":true,"journal":"operations/account-renames","phases":["admitted","moving_home","home_moved","registry_updated","complete","failed","uncertain","abandoned"],
            "replays":false,"recover":"recover","abandon":"abandon-operation","changes":["id","folder","registry","sessions","gemini_auth_failure","usage_history"],
            "unchanged":["receipts","digests","message_journals","operation_history"],"adopted_home":"ACCOUNT_HOME_ADOPTED",
            "errors":["ACCOUNT_SESSIONS_RUNNING","ACCOUNT_NAME_EXISTS","ACCOUNT_NAME_UNCHANGED","ACCOUNT_HOME_EXISTS","ACCOUNT_HOME_ADOPTED","ACCOUNT_REMOVED","ACCOUNT_RENAME_UNRESOLVED","ACCOUNT_DELETION_IN_PROGRESS","ACCOUNT_POLL_IN_PROGRESS","ACCOUNT_BUSY","STALE_TARGET","ACCOUNT_AMBIGUOUS","ACCOUNT_HOME_MOVE_FAILED","INVALID_ARGUMENT"]}});
    value["claude_default_statusline"] = json!({"since_contract":"1.27.0","setting":"claude_default_statusline_command","built_in_default":crate::config::Config::default().claude_default_statusline_command,"empty":"disabled","config_file":"CLAUDE_CONFIG_DIR/settings.json","key":"statusLine","value":{"type":"command","command":"<setting>"},"applies_to":"new_managed_homes_only","existing_key":"kept","other_keys":"preserved","symlink":"refused","credentials_read":false});
    // 1.28.0: operator abandon of uncertain/stuck resume-launch operations.
    value["abandon_operation"] = json!({"since_contract":"1.28.0","command":"abandon-operation","requires":["operation","confirm"],"applies_to":["resume_launch","launch","conversation"],"launch_phases":["uncertain"],"phases":["uncertain","stuck"],"terminal_phase":"abandoned","replays":false,"sends":false,"refused_while_session_process_live":true});
    value["account_reorder"] = json!(true);
    value["session_identity"] = json!({"version":1,"native_id_reattachment":true,"switched_process_released":true,"claude_registry_field":"sessionId","gemini_process_source":"cmdline_session_id_argument","antigravity_process_source":"open_presence_lock_or_conversation_argument","codex_thread_source":"open_rollout_or_resume_argv","claude_continuation_marker":"continued-in","claude_fork_marker":"forkedFrom","continuation_link":"automatic_same_account","previous_conversation_ids":true,"merged_alias_error":"SESSION_MERGED","persisted_identity_record":true,"repair_command":"session repair-identity"});
    value["add_to_herdr"] = json!({"version":1,"command":"session add-to-herdr","requires":["session","expected_generation","herdr_session"],"requires_one_of":["space","new_space"],"optional":["name","herdr_socket"],"spaces_command":"spaces --herdr-session","providers":["claude"],"unsupported":{"gemini":"NO_NATIVE_ATTACH","antigravity":"NO_NATIVE_ATTACH","codex":"CODEX_TERMINAL_NOT_MOVABLE"},"claude_mechanism":"claude_attach_background_session","starts_agent":false,"verified_attachment":true,"automatic_replay":false});
    // Revision 20: create a new Space by label on resume, add-to-HERDR and move.
    value["pane_reuse"] = crate::pane_reuse::capability();
    value["session_tmp"] = crate::provider::session_tmp_capability();
    // Contract 1.53.0: redeem a stored Codex rate-limit reset credit.
    value["account_reset_credit"] = reset_credit::capability();
    // Contract 1.54.0: root alias and re-key (`root status|migrate|rollback|finalize`).
    value["root_alias"] = crate::root_migrate::capability();
    value["new_space"] = json!({"since_revision":20,"version":1,"resume":true,"add_to_herdr":true,"move_space":true,"label_validation":"space_label","exists_error":"WORKSPACE_NAME_EXISTS"});
    value["resume_placement"] = json!({"version":1,"command":"resume","space":true,"name":true});
    value["auto_recover"] = auto_recover::capability();
    value["auto_start"] = auto_recover::capability_start();
    value["session_compact"] = messaging::compaction::capability();
    value["session_model"] = messaging::model_change::capability();
    value["stop_closes_pane"] = json!(true);
    value["stop_keep_pane"] = json!(true);
    // Contract 1.66.0: one resume-launch for every provider that can resume, the stable
    // answer for a session Sessionsation does not know, and launches that stay listed.
    let resumable: Vec<&str> = ProviderId::ALL
        .into_iter()
        .filter(|p| !matches!(ops::facts(*p).resume_launch, ops::ResumeLaunch::Refused(_)))
        .map(ProviderId::as_str)
        .collect();
    let refused: serde_json::Map<String, Value> = ProviderId::ALL
        .into_iter()
        .filter_map(|p| match ops::facts(p).resume_launch {
            ops::ResumeLaunch::Refused(reason) => Some((p.as_str().to_owned(), json!(reason))),
            _ => None,
        })
        .collect();
    let resume_launch = json!({"providers":resumable,"unsupported":refused,
        "running":"phase running with already_running:true; nothing is started","no_history":{"field":"resumed_from","value":crate::resume::NO_HISTORY,"providers":ProviderId::ALL.into_iter().filter(|p| ops::facts(*p).restart_without_history).map(ProviderId::as_str).collect::<Vec<_>>()},"account_change":ProviderId::ALL.into_iter().filter(|p| ops::facts(*p).resume_launch == ops::ResumeLaunch::Transfer).map(ProviderId::as_str).collect::<Vec<_>>()});
    let unknown_session = json!({"commands":["stop","archive"],
        "result":{"phase":"complete","not_found":true,"stop":"already_stopped:true","archive":"nothing_to_archive:true"},
        "launching":crate::launch::SESSION_LAUNCHING.split(':').next(),"pane":"the pane of Sessionsation's own launch of that id is closed as after a stop"});
    let launching = json!({"availability":"launching","field":"availability_reason",
        "reasons":crate::launch::availability_reasons()});
    value["session_lifecycle"] = json!({"since_contract":"1.66.0","resume_launch":resume_launch,
        "unknown_session":unknown_session,"launch_listing":launching,
        "archived_stop":"already_stopped:true, archived:true (any generation)","archive_repeat":"already_archived:true (any generation)","restore_active":"already_active:true (any generation)","pane_settle_seconds":external::hosting::PANE_SETTLE_SECONDS});
    value["caller_binding"] = json!({"since_contract":"1.71.3","field":"sessions[].caller_binding","shape":{"process":["pid","process_start"],"env":["name","value"]},
        "process_start":"/proc/<pid>/stat field 22","codex":{"process":"the shared app-server serving the conversation (socket peer), else the TUI","env":"CODEX_THREAD_ID = conversation_id"},
        "claude_gemini_antigravity":{"process":"the native process","env":null},"not_running":null,"reason_field":"caller_binding_reason","reasons":["NOT_RUNNING","APP_SERVER_UNKNOWN","PROCESS_UNKNOWN"],
        "verification":"the caller must find process among its ancestors by pid and process_start; when env is set its own environment must also carry name=value; env alone is never trusted","cached_state":true});
    value["stop_pane_close"] = json!({"since_revision":36,"default":"close","flag":"--keep-pane","providers":["codex","antigravity"],"herdr":"closes the exact recorded pane only after the stop is verified and only while nothing but its shell runs in it","tmux":"never closed (pane_closed:false, PANE_CLOSE_UNSUPPORTED)","reasons":["KEEP_PANE","NO_PANE","PANE_BUSY","PANE_MISSING","PANE_STATE_UNVERIFIED","PANE_CLOSE_FAILED","PANE_CLOSE_UNSUPPORTED","PANE_TARGET_INVALID"]});
    value["launch_model"] = json!({"since_revision":38,"request_fields":["model","reasoning_effort"],"requests":["launch"],"providers":["codex"],"reasoning_efforts":crate::launch::REASONING_EFFORTS,"errors":["INVALID_MODEL","INVALID_REASONING_EFFORT",ops::UNSUPPORTED],"model_not_checked_against_account":true});
    value["turn_notify"] = turn_notify::capability();
    value["claude_native_delivery"] = native_delivery_capability();
    value["claude_idle_notify"] = crate::claude_idle::capability();
    value["disk_space"] = json!({"since_contract":"1.41.0","command":"disk-space","config":"min_free_disk_mb","default_mb":crate::disk_space::DEFAULT_MIN_FREE_MB,"refusal":"INSUFFICIENT_DISK_SPACE","write_failure":"DISK_FULL","state_fallback":"cached_snapshot_with_warning"});
    value["shared_claude_state"] = crate::shared_state::capability();
    value["account_plan"] = json!({"since_contract":"1.46.7","field":"accounts[].plan","read_only":true,"secret":false,"null_when":"not_observed_or_provider_has_none",
        "shape":{"provider":"claude|codex|gemini|antigravity","raw":"provider value as reported","name":"human label or null","rate_limit_tier":"string or null","source":"auth_status|usage_snapshot","verified_at":"unix seconds of the observation"},
        "sources":{"claude":"auth_status","codex":"usage_snapshot"},"persisted":{"claude":"account registry (last auth status observation)","codex":"account registry usage snapshot"},
        "names":{"claude":{"pro":"Claude Pro"},"codex":{"free":"ChatGPT Free","plus":"ChatGPT Plus","pro":"ChatGPT Pro","team":"ChatGPT Team","business":"ChatGPT Business","enterprise":"ChatGPT Enterprise"},"unknown_raw":"name null, raw kept"},
        "gemini":null,"antigravity":null,"cached_state":true,"credentials_read":false});
    value["agent_custody"] = crate::agent::capability();
    value["usage_read"] = json!({"since_contract":"1.42.0","command":"usage","args":["--account","--cached"],"providers":["codex","claude","gemini","antigravity"],"all_providers_since_contract":"1.62.0","fields":["observed_at","age_seconds","short.observed_at","weekly.observed_at"],"windows_carried_until_own_reset":true,
        // Contract 1.65.0: after the reset, until a provider read shows the new cycle.
        "windows_after_own_reset":{"fresh":false,"reason":"window reset at <resets_at>; awaiting a post-reset read",
            "read_triggered":"once per recorded reset, at the supervisor's next tick (at most 60 s), with the meter's token rules",
            "then":"the provider read's new future resets_at, or 0% with resets_at null and starts_on_first_use:true for a window that has not started"}});
    value["live_activity"] = json!({"since_revision":37,"version":1,"field":"sessions[].live_activity","providers":["codex","claude","gemini","antigravity"],"claude_gemini_antigravity_since_contract":"1.42.0","states":["working","idle","turn_ended","blocked","error","unknown"],"native_sources":{"claude":["native_registry","transcript_tail"],"gemini":["transcript_tail"],"antigravity":["transcript_tail"]},"error_text":"provider turn-error text, bounded to 300 characters, only with state error","cached_state":true,"source":"app_server_thread_status_else_rollout_tail"});
    value["stop"] = json!({"succession":{"since_contract":"1.78.0","args":["--retirement","--succeeds"],"echo":"retirement","replayed":"api stop responses only",
        "errors":["STOP_SUCCESSION_MISMATCH","SESSION_OPERATION_IN_PROGRESS","STOP_OUTCOME_UNCERTAIN"],"bindings":["dispatched","imported"]},"reap":{"since_contract":"1.78.0","states":["closed","failed","unconfined"],
        "failed":["STOP_REAP_TIMEOUT","REAP_REPOPULATED","REAP_UNPROVEN","REAP_UNBOUND"],"unconfined":["PRE_1_78_LAUNCH","SHARED_SERVER","NO_CGROUP2"],
        "boundaries":["sandbox","root_payload"],"proves_closed":"state closed with boundary sandbox"}});
    value["pending_operations"] = json!({"since_revision":37,"field":"sessions[].pending_operations","kinds":["stop","pause","switch","restart"],"stop_wait_expiry_seconds":external::TERMINATE_WAIT_SECONDS});
    value["native_send_checks"] = json!({"since_revision":37,"version":1,"commands":["send"],"modes":["submit","queue"],"providers":["codex"],"readiness_wait_seconds":20,"consumption_wait_seconds":8,"unconsumed_input":"removed_and_failed:input_not_consumed","unproven_input":"delivery_unknown:consumption_unverified","failed_turn_accepts_input":true});
    value["codex_submit_diagnostics"] = json!({"since_contract":"1.58.0","version":1,
        "receipt":{"field":"facts.native_error","shape":["kind","message","at"],"kinds":["endpoint_unavailable","disconnected","timeout","native_rejected","malformed_response","native_frame_limit","unsafe_endpoint"],"message":"fixed bounded sentence per kind; never message text or provider output"},
        "never_reached":{"kind":"endpoint_unavailable","state":"rejected","facts_retryable":true,"note":"the connection could not be made, so nothing was sent; a held release stays pending_local"},
        "uncertain":{"state":"delivery_unknown","kinds":["disconnected","timeout","native_rejected","malformed_response","native_frame_limit"],"facts_retryable":false},
        "session_health":{"row_field":"input_delivery.health","providers":["codex"],"shape":["last_outcome","last_attempt_at","last_success_at","consecutive_failures","last_native_error"],"outcomes":["accepted","not_delivered","uncertain"],"source":"messaging/input-health/<conversation>.json","provider_calls":0}});
    if let Some(claude) = value["providers"].as_array_mut().and_then(|p| {
        p.iter_mut().find(|p| {
            p["id"]
                .as_str()
                .is_some_and(|id| ops::holds(id, |f| f.peer_input_delivery))
        })
    }) {
        for k in ["submit", "queue", "steer"] {
            claude[k] = json!(true);
        }
        claude["input_delivery"] = claude_input_delivery();
    }
    value["claude_input_delivery"] = claude_input_delivery();
    // Revision 17: Gemini submit/queue/steer as typed input into a HERDR pane.
    value["gemini_input_delivery"] = messaging::claude_steer::gemini::input_delivery();
    // Revision 24: Antigravity submit/queue/steer as typed input into a HERDR pane.
    value["antigravity_input_delivery"] = messaging::claude_steer::antigravity::input_delivery();
    value["questions"] = questions::capability();
    value
}

/// Revision 16: Claude submit/queue/steer (hosted stream-json or live peer messages).
fn claude_input_delivery() -> Value {
    use crate::{messaging::claude_steer, provider::claude::hosted};
    json!({"version":1,"since_revision":16,"modes":["submit","queue","steer"],"priority":{"submit":"next","queue":"later","steer":"next"},
        "steer":crate::messaging::claude_steer::steer_semantics(),
        "session_capability":"capabilities.submit|queue|steer with capability_reasons and input_delivery.semantics",
        "hosted":{"semantics":hosted::SEMANTICS,"command":"hosted","launch":["launch start hosted","launcher new --hosted","launcher resume --hosted","run --hosted"],
            "permission_modes":hosted::PERMISSION_MODES,"default_permission_mode":"account","implicit_bypass":false,"permission_prompts":"pending_until_answered",
            "interrupt":"steering.interrupt","correlation":"command_lifecycle_and_result_user_message_uuids","viewer":"view","take_over":"take-over"},
        "peer_message":{"semantics":claude_steer::PEER_SEMANTICS,"label":claude_steer::PEER_LABEL,"opt_in":"account live-steering --enable","setting":"crossSessionInbound","interrupt":false,
            "correlation":"transcript_anchor_by_message_id","reply_requires_anchor":true},
        "terminal_input":{"semantics":claude_steer::terminal::SEMANTICS,"since_revision":17,"label":claude_steer::terminal::LABEL,
            "modes":["submit","steer"],"eligibility":"tracked running session whose attachment is a verified HERDR pane (attachment.host herdr, exact pid/start; a bg session through its exact claude attach client, the pane's only foreground process)","operator_switch":"config terminal_input_enabled (default true; off: TERMINAL_INPUT_DISABLED)",
            "preference":"before peer_message for submit and steer","recorded_as":"user record when idle; queued_command with origin human mid-turn",
            "steer":claude_steer::terminal_steer_semantics(),
            "keys":{"text":"pane send-text (no bracketed paste)","newline":"ctrl+j","clear":["ctrl+k","ctrl+u"],"submit":"enter",
                "leave_views":{"transcript":"ctrl+o","help":"?"},"never":["esc","ctrl+c","ctrl+d","ctrl+l"]},
            "escaped_prefixes":["/","!","#","?"],"max_text_bytes":claude_steer::terminal::MAX_TEXT,
            "draft":"read from the screen, cleared, typed back unsubmitted and verified; refused when not exactly reconstructable",
            "correlation":"human_transcript_record_with_typed_text","reply_requires_anchor":true,
            "refusal_reasons":claude_steer::terminal::REASONS,"automatic_replay":false},
        "delivery_request":{"field":"delivery","values":["auto","hosted_stream_json","terminal_input","peer_message"],"default":"auto"},
        "preference":["hosted_stream_json","terminal_input","peer_message"],
        "states":["pending_local","held","native_accepted","execution_started","completed_with_reply","completed_without_reply","failed","interrupted","cancelled","refused","rejected","expired","delivery_unknown"],
        "completion_requires":"result_and_completed_lifecycle",
        "timeout_seconds":{"default":claude_steer::DEFAULT_TIMEOUT_SECONDS,"max":3600},"automatic_replay":false,"cancellation":"before_delivery_only"})
}

/// A verified-live HERDR attachment (set-space refuses these).
fn live_in_herdr(s: &catalog::Session) -> bool {
    s.attachment
        .as_ref()
        .is_some_and(|a| a.host == "herdr" && !a.ended())
}

/// Contract 1.48.0 row fields: `space` (always present, null when unscoped) and
/// `canonical` (`<space>:<name>`, null when unscoped or the label has a `:`).
fn scope_fields(value: &mut Value, s: &catalog::Session) {
    value["space"] = json!(s.space);
    value["canonical"] = json!(s.canonical());
}

fn public_session(s: catalog::Session) -> Value {
    let generation = s.generation();
    let account_id = format!("{}:{}", s.provider, s.account);
    let mut value = json!(s);
    scope_fields(&mut value, &s);
    value["account_id"] = json!(account_id);
    value["generation"] = json!(generation);
    value["name_source"] = json!(if value["attachment"]["host"] == "herdr" {
        "herdr_last_observed"
    } else {
        "catalog"
    });
    // Contract 1.49.0: observed model and effort (filled by session_model::annotate; outside
    // the generation hash).
    value["model"] = Value::Null;
    value
}

/// Contract 1.71.3: a running Codex row's top-level `pid`/`process_start` (its attachment, as
/// Claude rows carry their process) and `caller_binding`: the shared app-server that runs its
/// tool commands (or the TUI when it serves itself) plus `CODEX_THREAD_ID`.
fn codex_caller_binding(value: &mut Value, live: Option<&external::Instance>) {
    let attached = live.and(value["attachment"].as_object()).cloned();
    value["pid"] = attached.as_ref().map_or(Value::Null, |a| a["pid"].clone());
    value["process_start"] = attached
        .as_ref()
        .map_or(Value::Null, |a| a["process_start"].clone());
    let process = live.and_then(|s| {
        if s.shared_server {
            s.server
        } else {
            Some((s.pid, s.start_time))
        }
    });
    let env = json!({"name":"CODEX_THREAD_ID","value":value["conversation_id"]});
    caller_binding(
        value,
        process,
        env,
        live.is_some().then_some("APP_SERVER_UNKNOWN"),
    );
}
/// `caller_binding` and `caller_binding_reason` (contract 1.71.3); `reason` when running unbound.
fn caller_binding(
    value: &mut Value,
    process: Option<(u32, u64)>,
    env: Value,
    reason: Option<&str>,
) {
    value["caller_binding"] = process.map_or(
        Value::Null,
        |(pid, start)| json!({"process":{"pid":pid,"process_start":start},"env":env}),
    );
    value["caller_binding_reason"] = json!(match process {
        Some(_) => None,
        None => Some(reason.unwrap_or("NOT_RUNNING")),
    });
}

/// Native-provider (Claude or Gemini) session projection. Sessionsation metadata (`name`, `name_source`,
/// catalog `directory`) stays distinct from native facts (`native_*`, pid).
/// Availability is running/stopped/stale/unknown; never derived from a title.
fn native_public(
    provider: ProviderId,
    s: catalog::Session,
    observed: Option<&claude::Observation>,
    account_deleted: bool,
) -> Value {
    // A deleted account's conversations stay listed as preserved history.
    let availability = match observed {
        Some(o) => o.availability,
        None if account_deleted => "stopped",
        None => "unknown",
    };
    let running = availability == "running";
    let directory = observed
        .and_then(|o| o.directory.clone())
        .or_else(|| s.directory.clone());
    let attached = s.attachment.is_some();
    let conversation = s.conversation_id.clone();
    let (add_to_herdr, add_reason) = match observed {
        Some(o) if !account_deleted => native::add_to_herdr_capability(provider, &s, o),
        _ => (false, Some(claude::attach::NOT_RUNNING)),
    };
    // name_source follows the same attachment rule as Codex (public_session).
    let mut value = public_session(s);
    value["conversation_id_source"] = json!("native");
    value["availability"] = json!(availability);
    value["native_status"] = json!(observed.and_then(|o| o.native_status.clone()));
    value["native_name"] = json!(observed.and_then(|o| o.native_name.clone()));
    value["native"] = json!({"conversation_id":conversation,"status":value["native_status"],"name":value["native_name"],
        "kind":observed.and_then(|o| o.native_kind.clone()),"job_id":observed.and_then(|o| o.job_id.clone())});
    // Lineage evidence: `previous_conversation_ids` (continued-in markers, linked
    // into this entry) and a branch source that remains a separate conversation.
    value["previous_conversation_ids"] = json!(
        value["previous_conversation_ids"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    );
    value["forked_from_conversation_id"] = json!(observed.and_then(|o| o.forked_from.clone()));
    value["pid"] = json!(observed.and_then(|o| o.pid));
    value["process_start"] = json!(observed.and_then(|o| o.process_start));
    // Contract 1.71.3: tool commands run under the native process itself.
    let process = observed
        .filter(|_| running)
        .and_then(|o| o.pid.zip(o.process_start));
    caller_binding(
        &mut value,
        process,
        Value::Null,
        running.then_some("PROCESS_UNKNOWN"),
    );
    value["host_known"] = json!(attached);
    value["directory"] = json!(directory);
    value["conversation_created_at"] = json!(observed.and_then(|o| o.started_at.clone()));
    value["history_file_bytes"] = json!(observed.and_then(|o| o.transcript_bytes));
    value["discovery_warnings"] = json!(
        observed
            .and_then(|o| o.detail.clone())
            .into_iter()
            .collect::<Vec<_>>()
    );
    value["activity"] = Value::Null;
    value["last_accessed"] = json!(
        observed
            .and_then(|o| o.transcript.as_deref())
            .and_then(|t| provider::activity::last_accessed(provider, t))
    );
    value["active_since"] = json!(
        observed
            .filter(|o| o.availability == "running")
            .and_then(|o| o.active_since)
    );
    value["archive"] = json!({"kind":"none","archived":false,"state":"active","archived_at":null,"source":"provider_unsupported"});
    value["archived"] = json!(false);
    value["resume_block_reason"] = json!(match availability {
        "stopped" => None,
        "running" => Some("already_running"),
        "stale" => Some("history_unavailable"),
        _ => Some("unverified_history"),
    });
    let caps = provider::capabilities(provider);
    let usable_directory = directory
        .as_deref()
        .is_some_and(|d| std::path::Path::new(d).is_absolute() && std::path::Path::new(d).is_dir());
    let resumable = availability == "stopped" && usable_directory && !account_deleted;
    // Claude account switch: a stopped session, or a running interactive one in a recorded pane
    // (admission rechecks accounts, hosting and conflicts).
    let facts = ops::facts(provider);
    let switch_account = facts.native_account_switch
        && !account_deleted
        && (availability == "stopped"
            || (running
                && attached
                && observed
                    .is_some_and(|o| o.native_kind.as_deref().is_none_or(|k| k == "interactive"))));
    if account_deleted {
        value["resume_block_reason"] = json!("account_deleted");
        value["history_preserved"] = json!(true);
    }
    // Stop (Antigravity; Claude since 1.59.0): exactly while a verified process runs the conversation.
    let stop_reason = ops::ops(provider).native_stop_reason(running, observed, &caps);
    value["capabilities"] = json!({"rename":true,"native_rename":false,"resume":resumable,
        "focus":running && attached,"switch_account":switch_account,"restart":false,"stop":stop_reason.is_none(),"move_space":false,
        "change_directory":false,"move_project":false,"archive":false,"delete":false,
        "submit":false,"queue":false,"steer":false,"add_to_herdr":add_to_herdr});
    let resume_reason = if account_deleted {
        Some("ACCOUNT_DELETED")
    } else {
        (availability == "stopped" && !usable_directory).then_some("SAVED_DIRECTORY_UNAVAILABLE")
    };
    let switch_reason = if facts.native_account_switch {
        (!switch_account).then_some(if account_deleted {
            "ACCOUNT_DELETED"
        } else if running {
            "SESSION_PANE_UNKNOWN: a running session must be in a pane Sessionsation recorded"
        } else {
            "SESSION_STATE_UNVERIFIED"
        })
    } else {
        caps.account_switch.reason
    };
    value["capability_reasons"] = json!({"resume":resume_reason,"native_rename":caps.native_rename.reason,"switch_account":switch_reason,
        "restart":caps.restart.reason,"stop":caps.stop.reason,"move_space":caps.move_space.reason,
        "change_directory":caps.relocate.reason,"move_project":caps.relocate.reason,"archive":caps.archive.reason,
        "delete":caps.delete_session.reason,"submit":caps.submit.reason,"queue":caps.queue.reason,"steer":caps.steer.reason,"add_to_herdr":add_reason});
    value["capability_reasons"]["stop"] = json!(stop_reason);
    value
}

pub(crate) async fn inventory(paths: &Paths) -> Result<Vec<external::Instance>> {
    let items = external::discover_catalog(paths).await?;
    catalog::reconcile(paths, &items)?;
    catalog::names::refresh(paths, &items).await?;
    Ok(items)
}
/// The verified discovery source of a Codex session (read-only; no catalog write).
pub(crate) async fn codex_source(
    paths: &Paths,
    s: &catalog::Session,
) -> Result<Option<external::Instance>> {
    let items = external::discover_catalog(paths).await?;
    Ok(items.into_iter().find(|i| source_matches(s, i)))
}
pub(crate) fn source_matches(s: &catalog::Session, i: &external::Instance) -> bool {
    i.thread_id == s.conversation_id
        && i.account == s.account
        && s.attachment.as_ref().is_none_or(|a| {
            !i.inactive && a.target == i.pane && a.pid == i.pid && a.process_start == i.start_time
        })
}

pub(crate) fn attachment_started_at(now: i64, uptime: f64, ticks: u64, hz: i64) -> Option<i64> {
    if hz <= 0 || ticks == 0 || !uptime.is_finite() {
        return None;
    }
    let age = uptime - ticks as f64 / hz as f64;
    (age >= 0. && age <= now as f64).then(|| now - age.floor() as i64)
}
pub(crate) fn boot_clock() -> Option<(f64, i64)> {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // Linux's process-start ticks and CLOCK_BOOTTIME share the boot origin.
    let result = unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut time) };
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    (result == 0 && hz > 0).then_some((time.tv_sec as f64 + time.tv_nsec as f64 / 1e9, hz))
}

fn archive_info(
    s: &catalog::Session,
    source: Option<&external::Instance>,
    archives: &std::collections::BTreeMap<String, Value>,
) -> Value {
    archives.get(&s.id).cloned().unwrap_or_else(|| match source {
        Some(i) => { let archived=i.archived; json!({"kind":if archived {"provider"} else {"none"},"archived":archived,"state":if archived {"archived"} else {"active"},"archived_at":null,"source":"verified_history_location","provider_storage_archived":crate::alias::starts_with(&i.rollout, &i.home.join("archived_sessions"))}) },
        None => json!({"kind":"unknown","archived":null,"state":"unobserved","archived_at":null,"source":"catalog_only"}),
    })
}
pub async fn state(paths: &Paths) -> Result<Value> {
    state_filtered(paths, ArchiveFilter::Active).await
}
/// A snapshot older than this is reported `fresh:false`. The supervisor rebuilds the active snapshot every
/// [`SNAPSHOT_REFRESH_SECONDS`], so while it runs a cached state is fresh.
pub const SNAPSHOT_FRESH_SECONDS: i64 = 30;
/// Contract 1.62.1: the supervisor keeps the active snapshot this fresh (`state --cached` is at most about
/// this old while it runs).
pub const SNAPSHOT_REFRESH_SECONDS: u64 = 20;
static SNAPSHOT_REFRESHING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
/// Full builds started by [`refresh_snapshot_if_due`] in this process.
pub static SNAPSHOT_BUILDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
struct RefreshGuard;
impl Drop for RefreshGuard {
    fn drop(&mut self) {
        SNAPSHOT_REFRESHING.store(false, std::sync::atomic::Ordering::Release);
    }
}
/// Rebuild the active snapshot when it is older than the refresh period. At most one build runs at a
/// time in this process (a second caller returns false at once), and a snapshot another process wrote
/// within the period is left alone. True when a build ran and succeeded.
pub async fn refresh_snapshot_if_due(paths: &Paths) -> bool {
    use std::sync::atomic::Ordering;
    if SNAPSHOT_REFRESHING.swap(true, Ordering::AcqRel) {
        return false;
    }
    let _guard = RefreshGuard;
    let period = crate::timing::secs(SNAPSHOT_REFRESH_SECONDS)
        .as_secs_f64()
        .ceil() as i64;
    let at = read_snapshot(paths, ArchiveFilter::Active).and_then(|v| v["observed_at"].as_i64());
    if at.is_some_and(|at| (0..period).contains(&(daemon::now() - at))) {
        return false;
    }
    SNAPSHOT_BUILDS.fetch_add(1, Ordering::AcqRel);
    state_filtered(paths, ArchiveFilter::Active).await.is_ok()
}
/// The supervisor task that keeps `state --cached` fresh with no caller of full `state`.
pub async fn snapshot_monitor(paths: Paths) {
    let (mut reported, mut pass) = (Reported::new(), 0u32);
    loop {
        tokio::time::sleep(crate::timing::secs(SNAPSHOT_REFRESH_SECONDS)).await;
        let p = paths.clone(); // 1.73.3: start workerless queued conversation operations
        let _ = tokio::task::spawn_blocking(move || {
            let _ = external::archiving::start_stalled(&p);
            // 1.73.10: settles expired confirmations as declined; 1.73.13: workerless queued jobs
            external::sweep_jobs(&p)
        })
        .await;
        refresh_snapshot_if_due(&paths).await;
        // 1.81.4: every 15th pass (~5 min) re-reports all, as HERDR forgets reports on restart
        let (p, all) = (paths.clone(), pass % 15 == 0);
        reported = tokio::task::spawn_blocking(move || report_agents(&p, reported, all))
            .await
            .unwrap_or_default();
        pass = pass.wrapping_add(1);
    }
}
/// Session id -> (HERDR target, state, conversation) last reported to HERDR.
type Reported = std::collections::BTreeMap<String, [String; 3]>;
/// 1.81.4: HERDR detects an agent by its pane's foreground process, `bwrap` for a sandboxed
/// session: report each running one in a HERDR pane when its pane, state or conversation changes
/// (or `all`), release it when gone. Failures are logged only.
fn report_agents(paths: &Paths, mut reported: Reported, all: bool) -> Reported {
    let snapshot = read_snapshot(paths, ArchiveFilter::Active).unwrap_or_default();
    let live: Reported = (snapshot["sessions"].as_array().into_iter().flatten())
        .filter(|r| r["availability"] == "running" && r["attachment"]["host"] == "herdr")
        .filter_map(|r| {
            let id = r["id"].as_str()?;
            crate::agent::sandbox_of(paths, id).ok()??;
            let state = match r["live_activity"]["state"].as_str() {
                Some(s @ ("working" | "blocked")) => s,
                Some("idle" | "turn_ended" | "error") => "idle",
                _ => "unknown",
            };
            let (pane, conv) = (&r["attachment"]["target"], &r["conversation_id"]);
            let row = [pane.as_str()?.into(), state.into(), conv.as_str()?.into()];
            Some((id.to_owned(), row))
        })
        .collect();
    let call = |target: &str, verb: &str, flags: &[&str]| {
        let named = ["--source", "sessionsation", "--agent", "claude"];
        let args = |pane| [&["pane", verb, pane][..], &named, flags].concat();
        let sent = crate::terminal::target(target)
            .and_then(|(s, p)| crate::terminal::raw_at(s, &args(p), None));
        sent.map_err(|e| eprintln!("herdr {verb} {target}: {e:#}"))
            .is_ok()
    };
    for (id, [target, ..]) in reported.clone() {
        if live.get(&id).is_none_or(|l| l[0] != target) {
            call(&target, "release-agent", &[]);
            reported.remove(&id);
        }
    }
    for (id, want) in live {
        let flags = ["--state", &want[1], "--agent-session-id", &want[2]];
        if (all || reported.get(&id) != Some(&want)) && call(&want[0], "report-agent", &flags) {
            reported.insert(id, want);
        }
    }
    reported
}
fn snapshot_file(paths: &Paths, filter: ArchiveFilter) -> std::path::PathBuf {
    let name = match filter {
        ArchiveFilter::Active => "active",
        ArchiveFilter::Archived => "archived",
        ArchiveFilter::All => "all",
    };
    layout::state_snapshot(&paths.root, name)
}
/// Every full `state` leaves its result for `state --cached` (atomic replace;
/// best effort, never the catalog; 1.81.11: not fsynced, it is rebuilt on demand).
pub(crate) fn write_snapshot(paths: &Paths, filter: ArchiveFilter, value: &Value) {
    let bytes = serde_json::to_vec(value).unwrap_or_default();
    let _ = crate::paths::volatile_write(&snapshot_file(paths, filter), &bytes);
}
/// The last full result of `filter`, when one was written and still parses.
fn read_snapshot(paths: &Paths, filter: ArchiveFilter) -> Option<Value> {
    let mut snapshot = crate::record::load::<Value>(&snapshot_file(paths, filter))
        .filter(|v| v["observed_at"].is_i64() && v["sessions"].is_array())?;
    drop_settled_rows(&mut snapshot); // 1.77.1: every snapshot reader, older snapshots too
    Some(snapshot)
}
/// Non-cached `state`; when the refresh fails because the disk is full, the cached snapshot is
/// served with a warning instead of the I/O error (contract 1.41.0). Without a snapshot the
/// error stays (reported as `DISK_FULL`).
pub async fn state_or_cached(paths: &Paths, filter: ArchiveFilter) -> Result<Value> {
    match state_filtered(paths, filter).await {
        Err(error) => serve_snapshot_when_disk_full(paths, filter, error),
        ok => ok,
    }
}
/// The cached snapshot with a warning when `error` is a full disk and a snapshot exists;
/// otherwise the error itself.
fn serve_snapshot_when_disk_full(
    paths: &Paths,
    filter: ArchiveFilter,
    error: anyhow::Error,
) -> Result<Value> {
    if !disk_space::is_disk_full(&error) {
        return Err(error);
    }
    let Some(mut value) = read_snapshot(paths, filter) else {
        return Err(error);
    };
    let observed_at = value["observed_at"].as_i64().unwrap_or(0);
    value["snapshot"] =
        json!({"observed_at":observed_at,"fresh":false,"cached":true,"refresh_failed":"DISK_FULL"});
    value["warnings"] = json!([{"code":"STATE_REFRESH_FAILED_DISK_FULL","message":crate::disk_space::disk_full_message(&error)}]);
    value["capabilities"] = capabilities();
    refresh_cached_accounts(paths, &mut value);
    Ok(value)
}
/// Contract 1.56.0: `session resolve` carries `availability`, `activity`, `pid` and
/// `live_activity` from the last cached state snapshot (the source of `state --cached`), with
/// `snapshot.observed_at` and `age_seconds` so the caller knows how old the facts are. It reads
/// one local file: no provider contact, transcript scan, process probe or write. A session with
/// no snapshot row keeps the fields `null` and `snapshot: null`.
fn overlay_resolve_snapshot(paths: &Paths, row: &mut Value, now: i64) {
    let id = row["id"].as_str().unwrap_or_default().to_owned();
    let found = [ArchiveFilter::Active, ArchiveFilter::All]
        .into_iter()
        .filter_map(|filter| read_snapshot(paths, filter))
        .find_map(|snapshot| {
            let observed_at = snapshot["observed_at"].as_i64()?;
            let cached = snapshot["sessions"]
                .as_array()?
                .iter()
                .find(|s| s["id"] == id.as_str())?
                .clone();
            Some((observed_at, cached))
        });
    for key in ["availability", "activity", "pid", "live_activity"] {
        row[key] = Value::Null;
    }
    row["snapshot"] = Value::Null;
    let Some((observed_at, cached)) = found else {
        return;
    };
    for key in ["availability", "activity", "pid", "live_activity"] {
        row[key] = cached[key].clone();
    }
    row["snapshot"] = json!({"observed_at":observed_at,"age_seconds":(now - observed_at).max(0),
        "fresh":now - observed_at <= SNAPSHOT_FRESH_SECONDS,"cached":true,"source":"state_snapshot"});
}
/// `api state --cached`: the last full result with no catalog write, transcript
/// scan or process probe. Without a snapshot a full state is computed.
pub async fn state_cached(paths: &Paths, filter: ArchiveFilter) -> Result<Value> {
    let read = read_snapshot(paths, filter);
    let Some(mut value) = read else {
        return state_filtered(paths, filter).await;
    };
    let observed_at = value["observed_at"].as_i64().unwrap_or(0);
    value["snapshot"] = json!({"observed_at":observed_at,"fresh":daemon::now() - observed_at <= SNAPSHOT_FRESH_SECONDS,"cached":true});
    let status = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        daemon::call(paths, "status", json!({})),
    )
    .await
    .ok()
    .and_then(Result::ok);
    let stale = store::load_config(paths).map_or(300, |c| c.stale_seconds);
    overlay_codex_usage(&mut value, status.as_ref(), daemon::now(), stale);
    value["capabilities"] = capabilities();
    refresh_cached_accounts(paths, &mut value);
    // Model facts are local file reads: always current, even on a cached snapshot.
    if let Some(rows) = value["sessions"].as_array_mut() {
        crate::session_model::annotate(paths, rows);
    }
    Ok(value)
}
/// Codex usage in a cached snapshot is frozen at the last full `state`, which can be hours
/// old. Take the supervisor's current snapshot (a local read, no provider contact) when it
/// answers; otherwise judge the frozen value against now. Either way `observed_at` is never
/// reported ahead of `now` and `usage_fresh`/`usage_state` reflect the age.
fn overlay_codex_usage(value: &mut Value, status: Option<&Value>, now: i64, stale: u64) {
    let Some(accounts) = value["accounts"].as_array_mut() else {
        return;
    };
    // The supervisor-polled meter (Codex) is the one frozen in a cached snapshot.
    let polled = |v: &Value| {
        v["provider"]
            .as_str()
            .is_some_and(|p| ops::holds(p, |f| f.meter == Reader::Supervisor))
    };
    for a in accounts.iter_mut().filter(|a| polled(a)) {
        let live = status
            .and_then(|s| s["accounts"].as_array())
            .and_then(|l| l.iter().find(|l| l["name"] == a["name"] && polled(l)));
        if let Some(l) = live {
            for k in [
                "usage",
                "usage_fresh",
                "usage_state",
                "credit_fresh",
                "plan",
            ] {
                a[k] = l[k].clone();
            }
        } else if let Some(at) = a["usage"]["observed_at"].as_i64() {
            let fresh = at > 0 && at <= now && now - at < stale as i64;
            a["usage_fresh"] = json!(a["usage_fresh"] == true && fresh);
            if !fresh {
                a["usage_state"] = json!("stale");
            }
        }
        if let Some(at) = a["usage"]["observed_at"].as_i64().filter(|at| *at > now) {
            a["usage"]["observed_at"] = json!(now);
            a["usage"]["observed_at_clamped_from"] = json!(at);
            a["usage_fresh"] = json!(false);
        }
        // Contract 1.62.0: the meter follows the usage it was computed from.
        let upstream = a["usage"]["meter"]["upstream_identity"].clone(); // 1.73.6: kept
        if live.is_none() && a["usage"].is_object() {
            a["usage"]["meter"] = Value::Null;
        }
        provider::usage_meter::ensure(a, now, stale);
        if a["usage"]["meter"].is_object() {
            a["usage"]["meter"]["upstream_identity"] = upstream;
        }
    }
}
/// Queued session operations of one conversation that have not finished yet, so a
/// caller sees a stop that is still waiting for idle (and when it gives up).
/// `kind` is `stop`, `pause`, `switch` or `restart`; `expires_at` is null unless
/// the operation expires. 1.73.12: one waiting for an answer adds the question, its
/// `confirmation_seq` and the `resolve` command (all null otherwise). The journal-only
/// `blocking` operation (an unfinished or uncertain resume, auto-recover, switch, ...) is
/// listed too. 1.77.1: a handoff job's row comes from the `jobs` read alone (one revision),
/// and a settled blocker (a job whose worker is still exiting) is never listed.
fn pending_operations(
    jobs: &[external::Job],
    thread: &str,
    blocking: Option<&crate::lifecycle::Pending>,
) -> Value {
    let mut rows = jobs.iter()
            .filter(|j| (j.pending() || j.stalled) && j.source.thread_id == thread)
            .map(|j| {
                let p = j.blocker();
                let resolve = p.respond().or_else(|| p.recover.then(|| format!("api recover {}", j.id)));
                json!({"id":j.id,"kind":p.kind,"phase":j.phase,"created_at":j.created_at,"expires_at":j.expires_at(),
                "unresolved":p.recover,"question":p.answer.map(|_| &j.detail),"confirmation_seq":p.answer.map(|(seq, _)| seq),"resolve":resolve})
            })
            .collect::<Vec<_>>();
    if let Some(p) = blocking.filter(|p| !p.handoff && !external::job_settled(&p.phase)) {
        rows.push(json!({"id":p.id,"kind":p.kind,"phase":p.phase,
            "created_at":null,"expires_at":null,"unresolved":p.unresolved(),"question":null,"confirmation_seq":null,
            "resolve":p.unresolved().then(|| format!("api recover {0}, or api abandon-operation --operation {0} --confirm {0} (operator)", p.id))}));
    }
    json!(rows)
}
/// A cached snapshot's row from before 1.77.1 may list a settled job whose worker was exiting;
/// a settled row stays only when it needs recovery (`unresolved`, a stalled job).
fn drop_settled_rows(snapshot: &mut Value) {
    for session in snapshot["sessions"].as_array_mut().into_iter().flatten() {
        if let Some(rows) = session["pending_operations"].as_array_mut() {
            rows.retain(|r| {
                r["unresolved"] == true || !r["phase"].as_str().is_some_and(external::job_settled)
            });
        }
    }
}
pub async fn state_filtered(paths: &Paths, filter: ArchiveFilter) -> Result<Value> {
    let mut sample = provider::events::Observation::sample(); // SR-1: B and the boot at O
    let started = std::time::Instant::now();
    // Inventory and the supervisor's account status are independent reads.
    let inventory_task = async {
        let items = inventory(paths).await;
        (items, started.elapsed().as_millis())
    };
    let status_task = async {
        let status_started = std::time::Instant::now();
        let status = match tokio::time::timeout(
            Duration::from_secs(1),
            daemon::call(paths, "status", json!({})),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => Err(anyhow::anyhow!("Account status snapshot timed out")),
        };
        (status, status_started.elapsed().as_millis())
    };
    let ((items, inventory_ms), (status, account_status_ms)) =
        tokio::join!(inventory_task, status_task);
    let items = items?;
    let (status, source) = match status {
        Ok(v) => (v, "supervisor"),
        Err(_) if paths.root.join(layout::REGISTRY_DB).exists() => {
            let state = store::load_state_snapshot(paths)?;
            let config = store::load_config(paths)?;
            let v = daemon::status(paths, &state, &config, "unavailable");
            (v, "offline_snapshot")
        }
        Err(_) => (json!({"accounts":[]}), "uninitialized"),
    };
    let accounts = status["accounts"]
        .as_array()
        .context("INVALID_SUPERVISOR_RESPONSE")?
        .clone();
    let accounts = project_accounts(paths, accounts)?;
    let clock = boot_clock();
    let now = daemon::now();
    let (observed, failed) = native::reconcile_scopes(paths);
    failed.into_iter().for_each(|p| sample.fail(p, "")); // SR-1: a whole provider's scan
    let catalog_sessions = catalog::list(paths)?;
    let placements = catalog::placement::project(paths, &catalog_sessions)?;
    let archives = external::archiving::metadata(paths)?;
    let mut deleted_accounts = std::collections::HashMap::new();
    // Contract 1.64.0 (SM5): running sessions' turn facts, for the supervisor-observed events.
    let mut turns: Vec<provider::events::Turns> = vec![];
    let mut sessions=catalog_sessions.into_iter().filter(|s|archives.get(&s.id).is_none_or(|a|a["state"]!="deleted")).map(|s| {
        if let Some(provider) = native::of(&s.provider) {
            let id = s.id.clone();
            let deleted = !observed.contains_key(&id)
                && *deleted_accounts
                    .entry((provider, s.account.clone()))
                    .or_insert_with(|| native::deleted(paths, provider, &s.account).unwrap_or(false));
            let mut value = native_public(provider, s, observed.get(&id).map(|(o, _)| o), deleted);
            ops::ops(provider).add_session_input(paths, &mut value, observed.get(&id).map(|(_, h)| h.as_path()));
            external::archiving::native::apply_session(paths, provider, &mut value, observed.get(&id).map(|(_, h)| h.as_path()), archives.get(&id));
            let running = value["availability"] == "running";
            if running {
                // SR-1: the final row's identity; a hosted row's is its live provider child.
                let child = value["conversation_id"].as_str().filter(|_| value["hosted"].is_object()).and_then(|c| claude::hosted::live_child(paths, c));
                sample.see(&value, provider, child, None);
            }
            if observed.get(&id).and_then(|(o, _)| o.detail.as_deref()).is_some_and(|d| d.starts_with("PROBE_FAILED")) {
                sample.fail(provider, value["account_id"].as_str().unwrap_or_default());
            }
            let facts = ops::facts(provider);
            value["pending_questions"] = if facts.detects_questions && running {
                    let conversation = value["conversation_id"].as_str().unwrap_or_default().to_owned();
                    questions::to_values(questions::claude_pending(paths, &id, &conversation, observed.get(&id).map(|(_, h)| h.as_path())))
            } else {
                json!([])
            };
            if let Some(reason) = facts.questions_unsupported {
                value["pending_questions_unsupported_reason"] = json!(reason);
            }
            value["placement"] = placements["memberships"][id.as_str()].clone();
            if let Some((o, home)) = observed.get(&id) {
                if let Some(facts) = crate::native_activity::apply(paths, provider, home, &mut value, Some(o), now) {
                    turns.push(provider::events::Turns { session_id: id.clone(), provider, conversation_id: value["conversation_id"].as_str().unwrap_or_default().to_owned(), runtime: value["pid"].as_i64(), facts });
                }
            }
            return value;
        }
        let source=items.iter().find(|i|source_matches(&s,i));
        let known=!matches!(s.account.as_str(),"external"|"unknown");
        let resume_supported=ops::holds(&s.provider, |f| f.supervised);
        let attached=s.attachment.is_some();
        let archive = archive_info(&s, source, &archives);
        let archived=archive["archived"]==true;
        let mut value=public_session(s);
        value["placement"]=placements["memberships"][value["id"].as_str().unwrap_or("")].clone();
        value["archive"]=archive;
        value["archived"]=value["archive"]["archived"].clone();
        value["resume_block_reason"]=json!(if attached && source.is_none() {Some("host_unavailable")}else{resume_block_reason(resume_supported,source)});
        let running=source.is_some_and(|i|!i.inactive);
        let saved=source.is_some_and(|i|i.inactive && matches!(i.block_reason.as_deref(), None | Some("unfinished" | "unknown")) && i.move_id.is_none());
        value["availability"]=json!(if archived {"archived"}else if running {"running"}else if saved {"saved"}else{"unavailable"});
        let facts=source.map(|s|external::history_file_details(&s.rollout)).unwrap_or(Value::Null);
        value["directory"]=source.map(|s|json!(s.cwd)).unwrap_or(Value::Null);
        value["discovery_warnings"]=source.map(|s|json!(s.warnings)).unwrap_or(json!([]));
        value["conversation_created_at"]=facts["conversation_created_at"].clone();
        value["history_file_bytes"]=facts["history_file_bytes"].clone();
        value["activity"]=source.map(|s|json!(s.activity)).unwrap_or(Value::Null);
        value["live_activity"]=source.filter(|s|!s.inactive).map_or(Value::Null,|s|crate::live_activity::public(Some(&s.turn_facts.clone().unwrap_or_default()),now));
        codex_caller_binding(&mut value, source.filter(|_| running && !archived));
        if let Some(s) = source.filter(|s| !s.inactive) && let Some(facts) = s.turn_facts.clone() {
            turns.push(provider::events::Turns { session_id: value["id"].as_str().unwrap_or_default().to_owned(), provider: provider::ProviderId::Codex, conversation_id: value["conversation_id"].as_str().unwrap_or_default().to_owned(), runtime: Some(i64::from(s.pid)), facts });
        }
        // Contract 1.62.0 (SM3): the context share from a running rollout's newest token count.
        provider::session_meters::apply_codex(&mut value, source.map(|s| s.rollout.as_path()), source.is_some_and(|s| !s.inactive));
        value["pending_questions"]=match source.filter(|i|!i.inactive && !archived) {
            Some(i)=>questions::to_values(questions::codex_pending(paths,value["id"].as_str().unwrap_or_default(),&i.rollout)),
            None=>json!([]),
        };
        value["last_accessed"]=source.and_then(|s|s.last_accessed).map_or(Value::Null,|n|json!(n));
        value["active_since"]=json!(source.filter(|s|!s.inactive).and_then(|s|clock.and_then(|(uptime,hz)|attachment_started_at(now,uptime,s.start_time,hz))));
        if let Some(s) = source.filter(|s| !s.inactive) { sample.see(&value, provider::ProviderId::Codex, Some((s.pid, s.start_time)), s.server.filter(|_| s.shared_server)); }
        let unambiguous=items.iter().filter(|i|!i.inactive && i.thread_id==value["conversation_id"]).count()<=1;
        value["capabilities"]=json!({"rename":true,"move_space":running && unambiguous && source.is_some_and(|s|s.pane.starts_with("herdr/")),"resume":resume_supported && saved,"change_directory":known && running && unambiguous,"move_project":known && running && unambiguous,"switch_account":known && unambiguous && (running || saved),"restart":known && running && unambiguous,"stop":known && running && unambiguous,"archive":source.is_some_and(|i|i.inactive),"delete":source.is_some_and(|i|i.inactive)});
        let (_, add_reason) = claude::attach::codex_capability(running, source.is_some_and(|s|s.pane.starts_with("herdr/")));
        value["capabilities"]["add_to_herdr"]=json!(false);
        value["capability_reasons"]=json!({"add_to_herdr":add_reason});
        value["previous_conversation_ids"]=json!(value["previous_conversation_ids"].as_array().cloned().unwrap_or_default());
        if archived { value["capabilities"]=json!({"rename":false,"add_to_herdr":false,"change_directory":false,"move_project":false,"resume":false,"switch_account":false,"move_space":false,"restart":false,"stop":false,"archive":false,"delete":value["archive"]["kind"]=="managed","restore":value["archive"]["kind"]=="managed"}); }
        let ctx = CodexReasonContext { running, unambiguous, known, in_herdr: source.is_some_and(|s|s.pane.starts_with("herdr/")), resume_supported, archived };
        fill_codex_reasons(&mut value, &ctx);
        // Contract 1.58.0: submit health from the last outcomes (one tiny file; no provider call).
        value["input_delivery"] = json!({"health":crate::messaging::input_health::public(paths,value["conversation_id"].as_str().unwrap_or_default())});
        value
    }).filter(|s|match filter { ArchiveFilter::All=>true, ArchiveFilter::Archived=>s["archived"]==true, ArchiveFilter::Active=>s["archived"]!=true }).collect::<Vec<_>>();
    for account in external::host_probe_failures(paths, started) {
        sample.fail(provider::ProviderId::Codex, &account);
    }
    sample.owners =
        external::owners(paths, &provider::events::held_candidates(paths, &sample)).await;
    let runs = provider::events::observe(paths, &turns, sample);
    let jobs = external::jobs(paths).unwrap_or_default();
    // One pass over the operation journals answers every session (contract 1.57.0).
    let pending_index = (!sessions.is_empty()).then(|| crate::lifecycle::PendingIndex::scan(paths));
    for session in &mut sessions {
        let thread = session["conversation_id"]
            .as_str()
            .context("INVALID_CONVERSATION_ID")?;
        let blocking = match &pending_index {
            Some(index) => index.get(thread)?,
            None => None,
        };
        let pending = blocking.as_ref().map(|p| p.id.clone()).or_else(|| {
            items
                .iter()
                .find(|i| i.thread_id == thread)
                .and_then(|i| i.move_id.clone())
        });
        session["pending_operations"] = pending_operations(&jobs, thread, blocking.as_ref());
        if let Some(operation) = pending {
            session["pending_operation_id"] = json!(operation);
            let reason = blocking
                .as_ref()
                .map_or("SESSION_OPERATION_IN_PROGRESS", |p| p.code());
            for capability in [
                "resume",
                "switch_account",
                "move_space",
                "change_directory",
                "move_project",
                "restart",
                "stop",
                "archive",
                "delete",
            ] {
                session["capabilities"][capability] = json!(false);
                session["capability_reasons"][capability] = json!(reason);
            }
            session["resume_block_reason"] =
                json!(if blocking.as_ref().is_some_and(|p| p.unresolved()) {
                    "recovery_unresolved"
                } else {
                    "moving"
                });
        }
    }
    let settings = auto_recover::all(paths);
    let turn_settings = turn_notify::all(paths);
    crate::session_model::annotate(paths, &mut sessions);
    for session in &mut sessions {
        let setting = settings.get(session["id"].as_str().unwrap_or_default());
        let enabled = setting.is_some_and(|s| s.enabled);
        session["auto_recover"] = auto_recover::public(setting);
        session["auto_start"] = auto_recover::public_start(setting);
        session["turn_notify"] =
            turn_notify::public(turn_settings.get(session["id"].as_str().unwrap_or_default()));
        let reason = auto_recover::capability_reason(session, enabled).map(str::to_owned);
        session["capabilities"]["auto_recover"] = json!(reason.is_none());
        session["capability_reasons"]["auto_recover"] = json!(reason);
        session["capabilities"]["auto_start"] = json!(reason.is_none());
        session["capability_reasons"]["auto_start"] = json!(reason);
    }
    // Contract 1.66.0: availability reasons, and admitted launches not in the catalog yet.
    launch::annotate_availability(
        paths,
        &mut sessions,
        !matches!(filter, ArchiveFilter::Archived),
    );
    let observed_at = daemon::now();
    let mut value = json!({"observed_at":observed_at,"account_source":source,
        "accounts":accounts,"sessions":sessions,"hosts":placements["hosts"],
        "snapshot":{"observed_at":observed_at,"fresh":true,"cached":false},
        "timing":{"inventory_ms":inventory_ms,"account_status_ms":account_status_ms,"total_ms":started.elapsed().as_millis()},
        "capabilities":capabilities()});
    if let Ok((cut, stale)) = runs {
        value["cut"] = cut; // SR-1: the cut this roster was folded at
        if stale {
            value["cut_stale"] = json!(true);
        }
    }
    write_snapshot(paths, filter, &value);
    Ok(value)
}

pub(crate) async fn selected(
    paths: &Paths,
    id: &str,
    generation: &str,
) -> Result<(catalog::Session, external::Instance)> {
    let items = inventory(paths).await?;
    let session = catalog::resolve(paths, id, generation)?;
    ops::require_bare(ops::holds(&session.provider, |f| f.supervised))?;
    ensure!(
        items
            .iter()
            .filter(|i| !i.inactive && i.thread_id == session.conversation_id)
            .count()
            <= 1,
        "AMBIGUOUS_SESSION"
    );
    let i = items
        .into_iter()
        .find(|i| source_matches(&session, i))
        .context("SESSION_UNAVAILABLE")?;
    ensure!(
        !i.archived && !external::archiving::hidden(paths)?.contains(id),
        "SESSION_ARCHIVED"
    );
    Ok((session, i))
}

/// Public reason for an unavailable resume; observations are rechecked at launch.
pub(crate) struct CodexReasonContext {
    pub running: bool,
    pub unambiguous: bool,
    pub known: bool,
    pub in_herdr: bool,
    pub resume_supported: bool,
    pub archived: bool,
}

/// Gives every false Codex capability a stable reason code (existing reasons are kept).
pub(crate) fn fill_codex_reasons(value: &mut Value, c: &CodexReasonContext) {
    let caps = value["capabilities"].clone();
    for key in [
        "move_space",
        "resume",
        "change_directory",
        "move_project",
        "switch_account",
        "restart",
        "stop",
        "archive",
        "delete",
        "restore",
        "rename",
    ] {
        if caps[key] != json!(false) || !value["capability_reasons"][key].is_null() {
            continue;
        }
        let reason = if c.archived {
            "SESSION_ARCHIVED"
        } else {
            match key {
                "resume" if !c.resume_supported => ops::UNSUPPORTED,
                "resume" if c.running => "SESSION_ALREADY_RUNNING",
                "resume" => "HISTORY_UNAVAILABLE",
                "archive" | "delete" if c.running => "SESSION_RUNNING_STOP_FIRST",
                "archive" | "delete" => "HISTORY_UNAVAILABLE",
                "restore" => "NOT_ARCHIVED",
                "rename" => "RENAME_UNAVAILABLE",
                _ if !c.known => "ACCOUNT_UNKNOWN",
                _ if !c.running => "SESSION_NOT_RUNNING",
                _ if !c.unambiguous => "AMBIGUOUS_SESSION",
                "move_space" if !c.in_herdr => "NOT_IN_HERDR",
                _ => "UNAVAILABLE",
            }
        };
        value["capability_reasons"][key] = json!(reason);
    }
}

fn resume_block_reason(
    supported: bool,
    source: Option<&external::Instance>,
) -> Option<&'static str> {
    if !supported {
        return Some("unsupported_provider");
    }
    let Some(source) = source else {
        return Some("history_unavailable");
    };
    if source.archived {
        return Some("archived");
    }
    if !source.inactive {
        return Some("already_running");
    }
    if source.move_id.is_some() {
        return Some("moving");
    }
    match source.block_reason.as_deref() {
        None => None,
        Some("unknown") => Some("missing_directory"),
        Some("busy") => Some("history_busy"),
        Some("unfinished") => Some("unfinished_history"),
        Some("diverged") => Some("conflicting_history"),
        Some("moving") => Some("moving"),
        Some(_) => Some("unverified_history"),
    }
}

pub fn attachment(paths: &Paths, id: &str, generation: &str) -> Result<Value> {
    let session = catalog::resolve(paths, id, generation)?;
    let runtime = session.attachment.as_ref().context("SESSION_NOT_ATTACHED: This session has no live terminal. Refresh the session list; Focus never starts an agent.")?;
    ensure!(
        external::attachment_is_live(runtime.pid, runtime.process_start).unwrap_or(false),
        "SESSION_ATTACHMENT_UNAVAILABLE: The original process is no longer verified. Refresh the session list; Focus never starts an agent."
    );
    let mut value = public_session(session);
    value["observed_at"] = json!(daemon::now());
    value["availability"] = json!("running");
    value["scope"] = json!("catalog_generation_and_process_identity");
    value["starts_process"] = json!(false);
    value["sends_input"] = json!(false);
    Ok(value)
}

/// `api session repair-identity`: restore what the identity record holds, link
/// verified continuations, and report ids that other on-disk evidence names but
/// no catalog entry or alias resolves (never invented, never recreated).
pub fn repair_identity(paths: &Paths) -> Result<Value> {
    let before = catalog::aliases(paths)?;
    let healed = catalog::repair_identity(paths)?;
    native::reconcile(paths)?;
    let after = catalog::aliases(paths)?;
    let sessions = catalog::list(paths)?;
    let merged: Vec<Value> = after
        .iter()
        .filter(|(alias, _)| !before.contains_key(*alias))
        .map(|(alias, into)| json!({"id":alias,"merged_into":into}))
        .collect();
    let mut unresolved: Vec<String> = catalog::placement::evidence_ids(paths)?
        .into_iter()
        .filter(|id| !after.contains_key(id) && !sessions.iter().any(|s| s.id == *id))
        .collect();
    unresolved.sort();
    unresolved.dedup();
    Ok(json!({
        "restored_aliases": healed.restored_aliases,
        "restored_lineage": healed.restored_lineage,
        "restored_spaces": healed.restored_spaces,
        "merged": merged,
        "aliases": after.len(),
        "lineages": sessions.iter().filter(|s| !s.previous_conversation_ids.is_empty()).count(),
        "unresolved_ids": unresolved,
        "unresolved_reason": "no catalog entry, alias or identity record names these ids; they are not recreated",
    }))
}

pub async fn session_details(paths: &Paths, id: &str, generation: &str) -> Result<Value> {
    let items = inventory(paths).await?;
    let observed = native::reconcile(paths).unwrap_or_default();
    let session = catalog::resolve(paths, id, generation)?;
    if let Some(provider) = native::of(&session.provider) {
        let placement =
            catalog::placement::project(paths, std::slice::from_ref(&session))?["memberships"]
                [&session.id]
                .clone();
        let account_id = format!("{}:{}", session.provider, session.account);
        let deleted = !observed.contains_key(id)
            && native::deleted(paths, provider, &session.account).unwrap_or(false);
        let mut value = native_public(provider, session, observed.get(id).map(|(o, _)| o), deleted);
        ops::ops(provider).add_session_input(
            paths,
            &mut value,
            observed.get(id).map(|(_, h)| h.as_path()),
        );
        external::archiving::native::apply_session(
            paths,
            provider,
            &mut value,
            observed.get(id).map(|(_, h)| h.as_path()),
            external::archiving::metadata(paths)?.get(id),
        );
        value["placement"] = placement;
        value["account_id"] = json!(account_id);
        value["original_host"] = Value::Null;
        return Ok(value);
    }
    let source = items.iter().find(|i| source_matches(&session, i));
    let directory = source.map(|s| s.cwd.clone());
    let reason = if session.attachment.is_some() && source.is_none() {
        Some("host_unavailable")
    } else {
        resume_block_reason(ops::holds(&session.provider, |f| f.supervised), source)
    };
    let archive = archive_info(&session, source, &external::archiving::metadata(paths)?);
    let archived = archive["archived"] == true;
    let placement =
        catalog::placement::project(paths, std::slice::from_ref(&session))?["memberships"]
            [&session.id]
            .clone();
    let mut value = public_session(session);
    value["placement"] = placement;
    value["archived"] = archive["archived"].clone();
    value["archive"] = archive;
    value["directory"] = json!(directory);
    value["resume_block_reason"] = json!(if archived { Some("archived") } else { reason });
    let facts = source
        .map(|s| external::history_file_details(&s.rollout))
        .unwrap_or(Value::Null);
    value["conversation_created_at"] = facts["conversation_created_at"].clone();
    value["history_file_bytes"] = facts["history_file_bytes"].clone();
    value["availability"] = if archived {
        json!("archived")
    } else {
        json!(
            source
                .map(|s| if s.inactive { "saved" } else { "running" })
                .unwrap_or("unavailable")
        )
    };
    // Persisted launch receipts supply positive location provenance. Never guess
    // the original Space from a display name, current focus or a missing pane.
    let latest = external::spaces::receipt_location(paths, id)?;
    value["original_host"] = if let Some((epoch, location)) = latest {
        external::spaces::follow_location(paths, id, location, Some(&epoch))?
    } else {
        external::spaces::last_location(paths, id)?
    };
    Ok(value)
}

/// At most `limit` bytes of stdin.
pub(crate) fn stdin_take(limit: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    std::io::stdin().take(limit).read_to_end(&mut bytes)?;
    Ok(bytes)
}
/// A stdin request of at most 32 KiB (`INPUT_TOO_LARGE`).
fn stdin_request() -> Result<Vec<u8>> {
    let bytes = stdin_take(32769)?;
    ensure!(bytes.len() <= 32768, "INPUT_TOO_LARGE");
    Ok(bytes)
}
/// A versioned JSON stdin request (`INPUT_TOO_LARGE`, `INVALID_REQUEST`).
fn stdin_json<T: serde::de::DeserializeOwned>() -> Result<T> {
    serde_json::from_slice(&stdin_request()?).context("INVALID_REQUEST")
}

pub fn print(result: Value) -> Result<()> {
    let mut out = std::io::stdout().lock();
    serde_json::to_writer(
        &mut out,
        &json!({"api_version":VERSION,"ok":true,"result":result}),
    )?;
    writeln!(out)?;
    out.flush()?;
    Ok(())
}

/// The multi-step mutating operations that need free space on the data root's filesystem
/// (they journal, copy or relaunch and can leave a half-done result when the disk fills up).
fn space_hungry(command: &Command) -> Option<&'static str> {
    Some(match command {
        Command::Archive { .. } => "archive",
        Command::RestoreSession { .. } => "restore",
        Command::DeleteSession { .. } => "delete",
        Command::Switch { .. } => "switch",
        Command::Restart { .. } => "restart",
        Command::Resume { .. } => "resume",
        Command::Relocate { dry_run: false, .. } => "relocate",
        Command::MoveSpace { .. } => "move",
        Command::Launch {
            command: launch::Command::Start,
        } => "launch",
        Command::Session {
            action: Some(SessionAction::Launch { dry_run: false, .. }),
            ..
        } => "session launch",
        Command::ResumeLaunch {
            command: resume::Command::Start,
        } => "resume",
        Command::Account {
            command: AccountCommand::Delete { .. },
        } => "account delete",
        _ => return None,
    })
}

/// Contract 1.48.0: every `--session` (and `--notify-session`) accepts a session id,
/// `<space>:<name>` or a bare name. A name resolves to its id here
/// (`AMBIGUOUS_SESSION` when several rows match); an id, a merged id or a target
/// that matches nothing is passed on unchanged, so every command keeps its own
/// refusals (`SESSION_NOT_FOUND`, `SESSION_MERGED`, ...). JSON request ids stay ids.
fn resolve_session_args(paths: &Paths, command: &mut Command) -> Result<()> {
    let mut targets: Vec<&mut String> = vec![];
    match command {
        Command::Archive { target }
        | Command::RestoreSession { target }
        | Command::DeleteSession { target } => targets.push(&mut target.session),
        Command::MoveSpace { target } => targets.push(&mut target.session),
        Command::Session {
            session, action, ..
        } => {
            targets.extend(session.as_mut());
            match action {
                Some(
                    SessionAction::AddToHerdr { session, .. }
                    | SessionAction::Compact { session, .. }
                    | SessionAction::SetModel { session, .. }
                    | SessionAction::SetSpace { session, .. },
                ) => targets.push(session),
                Some(
                    SessionAction::CompactStatus { session, .. }
                    | SessionAction::SetModelStatus { session, .. },
                ) => targets.extend(session.as_mut()),
                _ => {}
            }
        }
        Command::AutoStart { session, .. } => targets.extend(session.as_mut()),
        Command::TurnNotify {
            session,
            notify_session,
            ..
        }
        | Command::IdleNotify {
            session,
            notify_session,
            ..
        } => {
            targets.push(session);
            targets.extend(notify_session.as_mut());
        }
        Command::Attachment { session, .. }
        | Command::Observe { session, .. }
        | Command::TurnTarget { session, .. }
        | Command::SteerTarget { session, .. }
        | Command::Rename { session, .. }
        | Command::Switch { session, .. }
        | Command::AutoRecover { session, .. }
        | Command::Relocate { session, .. }
        | Command::Restart { session, .. }
        | Command::Stop { session, .. }
        | Command::Resume { session, .. }
        | Command::Spaces { session, .. }
        | Command::Answer { session, .. } => targets.push(session),
        Command::Launcher {
            command: Launcher::Resume { session, .. },
        } => targets.push(session),
        _ => {}
    }
    for target in targets {
        resolve_session_arg(paths, target)?;
    }
    Ok(())
}
/// One `--session` value (see [`resolve_session_args`]).
pub(crate) fn resolve_session_arg(paths: &Paths, target: &mut String) -> Result<()> {
    if uuid::Uuid::parse_str(target).is_ok() {
        return Ok(());
    }
    match catalog::resolve_target(paths, target) {
        Ok(s) => *target = s.id,
        Err(e) if format!("{e:#}").starts_with("AMBIGUOUS_SESSION") => return Err(e),
        Err(_) => {}
    }
    Ok(())
}

/// Contract 1.69.3: a stop that failed after `--discard-queued` still reports what it discarded
/// (the error carries `discarded_messages`, `not_discarded` and `discarded_native_items`).
#[derive(Debug)]
pub struct Discarded {
    pub value: Value,
    pub top: String,
    pub full: String,
}
impl std::fmt::Display for Discarded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.top)
    }
}
pub async fn run(paths: &Paths, command: Command) -> Result<()> {
    let mut discarded = None;
    match (run_command(paths, command, &mut discarded).await, discarded) {
        (Err(e), Some(value)) => {
            let (top, full) = (e.to_string(), format!("{e:#}"));
            Err(e.context(Discarded { value, top, full }))
        }
        (out, _) => out,
    }
}
async fn run_command(paths: &Paths, command: Command, discarded: &mut Option<Value>) -> Result<()> {
    let mut command = command;
    resolve_session_args(paths, &mut command)?;
    // Contract 1.78.0: a retirement stop is admitted (replayed, resumed or new) before dispatch.
    let Command::Stop {
        session,
        expected_generation,
        retirement: Some(retirement),
        succeeds,
        ..
    } = &command
    else {
        return run_resolved(paths, command, discarded).await;
    };
    let lookup = |id: &str| stop_lookup(paths, id);
    let current = catalog::find(paths, session)?;
    let me = std::process::id();
    let attachment = current
        .attachment
        .as_ref()
        .map(|a| (a.pid, a.process_start));
    let caller = external::retire::Caller {
        session,
        generation: expected_generation,
        attachment,
        owner: (me, external::process_start(me)?),
        launch: external::reap::bind(paths, session, attachment),
    };
    match external::retire::admit(paths, retirement, succeeds.as_deref(), &caller, lookup)? {
        external::retire::Admission::Replay(mut v) => {
            v["replayed"] = json!(true);
            print(v)
        }
        external::retire::Admission::Dispatch(request) => {
            // A successor: R holds the first generation, which a failed stop may have changed
            // while the same process (or none) is attached; it targets the current one.
            let mut command = command;
            if let Command::Stop {
                expected_generation,
                ..
            } = &mut command
                && !request.echo["succeeds"].is_null()
            {
                *expected_generation = current.generation();
            }
            let run = run_resolved(paths, command, discarded);
            let out = external::STOP_REQUEST.scope(request.clone(), run).await;
            if let Err(e) = &out {
                // An uncertain outcome stays unsettled: a later request reconciles it.
                let operation = e.downcast_ref::<crate::session_model::NotConfirmed>();
                let failure = (format!("{e:#}"), operation.map(|n| n.operation.clone()));
                if !failure.0.starts_with("STOP_OUTCOME_UNCERTAIN") {
                    external::retire::settle(paths, &request, Err(failure))?;
                }
            }
            out
        }
    }
}
/// A retirement stop's current public value: its handoff job, else its settled record.
fn stop_lookup(paths: &Paths, id: &str) -> Result<Option<Value>> {
    match external::jobs(paths)?.into_iter().find(|j| j.id == id) {
        Some(job) => Ok(Some(operation(paths, job)?)),
        None => external::retire::recorded(paths, id),
    }
}
async fn run_resolved(
    paths: &Paths,
    command: Command,
    discarded: &mut Option<Value>,
) -> Result<()> {
    use external::archiving::Kind;
    let mut command = command;
    let via_detach = detached_target(paths, &mut command).await?;
    if let Some(operation) = space_hungry(&command) {
        disk_space::preflight(paths, operation)?;
    }
    note_deliberate_action(paths, &command);
    let lifecycle = lifecycle_subject(paths, &command);
    // Contract 1.59.0: `api stop --disable-auto-start` (any provider) disables Auto Start once
    // the stop returned without an error, through the `api auto-start --mode disabled` owner.
    let disable_auto_start_of = match &command {
        Command::Stop {
            session,
            expected_generation,
            disable_auto_start: true,
            ..
        } if !unknown_session(paths, session) => {
            // Contract 1.66.2: an archived session is already stopped whatever its generation.
            Some(match archived_session(paths, session) {
                Some(s) => s,
                None => catalog::resolve(paths, session, expected_generation)?,
            })
        }
        _ => None,
    };
    // Contract 1.69.3: `stop --discard-queued` cancels the session's own queued input first.
    if let Command::Stop {
        session,
        expected_generation,
        discard_queued: true,
        ..
    } = &command
    {
        *discarded =
            Some(json!({"discarded_messages":[],"not_discarded":[],"discarded_native_items":[]}));
        if let Ok(s) = catalog::resolve(paths, session, expected_generation) {
            let discard = messaging::discard_queued(paths, &s.conversation_id);
            let scope = external::STOP_DISCARD.scope(s.conversation_id.clone(), discard);
            *discarded = Some(scope.await?);
        }
    }
    let mut result = match command {
        Command::ResumeLaunch { command } => resume::api(paths, command).await?,
        Command::Session {
            action: Some(action),
            ..
        } => session_action(paths, action).await?,
        Command::Session {
            session,
            expected_generation,
            action: None,
        } => {
            let mut details = session_details(
                paths,
                session
                    .as_deref()
                    .context("INVALID_ARGUMENT: --session is required")?,
                expected_generation
                    .as_deref()
                    .context("INVALID_ARGUMENT: --expected-generation is required")?,
            )
            .await?;
            crate::session_model::annotate(paths, std::slice::from_mut(&mut details));
            details
        }
        Command::Attachment {
            session,
            expected_generation,
        } => attachment(paths, &session, &expected_generation)?,
        Command::Capabilities => capabilities(),
        Command::Caller { pid, start } => crate::agent::caller(paths, pid, start)?,
        Command::LeadRebind { space, session } => {
            crate::agent::lead_rebind(paths, &space, &session)?
        }
        Command::Placements => {
            inventory(paths).await?;
            catalog::placement::project(paths, &catalog::list(paths)?)?
        }
        Command::Version => version_for(paths)?,
        Command::DiskSpace => disk_space::report(paths),
        Command::Archives => external::archiving::list(paths)?,
        Command::Archive { target } if unknown_session(paths, &target.session) => {
            archive_unknown(paths, &target).await?
        }
        Command::Archive { target } => queue_and_wait(paths, Kind::Archive, target).await?,
        Command::RestoreSession { target } => queue_and_wait(paths, Kind::Restore, target).await?,
        Command::DeleteSession { target } => queue_and_wait(paths, Kind::Delete, target).await?,
        Command::Launch { command } => launch::api(paths, command).await?,
        Command::Account { command } => account(paths, command).await?,
        Command::Launcher { command } => launcher(paths, command).await?,
        Command::Hosted { command } => provider::claude::hosted::api(paths, command).await?,
        Command::Observe {
            session,
            expected_generation,
            history,
        } => messaging::observe_command(paths, &session, &expected_generation, history).await?,
        Command::State {
            watch,
            interval,
            archive_filter,
            cached,
        } => loop {
            print(if cached {
                state_cached(paths, archive_filter).await?
            } else {
                state_or_cached(paths, archive_filter).await?
            })?;
            if !watch {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_secs(interval)).await;
        },
        Command::RecoveryReconcile { message } => {
            messaging::recovery::reconcile_recovery(paths, &message).await?
        }
        Command::RecoveryPlan => messaging::recovery::plan(paths, stdin_json()?).await?,
        Command::TurnTarget {
            session,
            expected_generation,
        } => messaging::checkpoints::target(paths, &session, &expected_generation).await?,
        Command::SteerTarget {
            session,
            expected_generation,
        } => messaging::steering_target(paths, &session, &expected_generation).await?,
        Command::Answer {
            session,
            expected_generation,
            request_id,
            answers,
        } => {
            let raw = match answers {
                Some(raw) => raw,
                None => String::from_utf8(stdin_take(16 * 1024 + 1)?).context("INVALID_ANSWERS")?,
            };
            questions::answer(
                paths,
                questions::AnswerRequest {
                    session,
                    expected_generation,
                    request_id,
                    answers: questions::parse_answers(&raw)?,
                },
            )
            .await?
        }
        Command::Checkpoints => messaging::checkpoints::read(paths, stdin_json()?).await?,
        Command::Observations => messaging::observations(paths, stdin_json()?).await?,
        Command::Rename {
            session,
            expected_generation,
            name,
        } => {
            inventory(paths).await?;
            let native =
                native::of(&catalog::resolve(paths, &session, &expected_generation)?.provider);
            // The same path for every provider: a HERDR-attached session renames its tab
            // (name_source herdr_last_observed); otherwise the catalog label.
            // Claude applies the label as --name on the next launch/resume; Gemini has no native title.
            let (renamed, pane_label) =
                catalog::names::rename_reported(paths, &session, &expected_generation, &name)
                    .await?;
            let mut value = public_session(renamed);
            value["pane_label"] = json!(pane_label);
            if let Some(provider) = native {
                value["native_rename"] =
                    json!({"supported":false,"reason":native::label_only(provider)});
            }
            value
        }
        Command::TurnNotify {
            session,
            expected_generation,
            enable,
            disable,
            notify_session,
        } => {
            ensure!(
                enable != disable,
                "INVALID_ARGUMENT: pass exactly one of --enable or --disable"
            );
            turn_notify::set(
                paths,
                &session,
                &expected_generation,
                enable,
                notify_session,
            )?
        }
        Command::IdleNotify {
            session,
            expected_generation,
            notify_session,
        } => {
            crate::claude_idle::start(paths, &session, &expected_generation, notify_session).await?
        }
        Command::Usage { account, cached } => usage_read(paths, account.as_deref(), cached).await?,
        Command::TurnEvents { after, wait } => turn_notify::events(paths, after, wait).await?,
        Command::Events {
            after,
            wait,
            session,
            kind,
            limit,
        } => {
            provider::events::read(
                paths,
                provider::events::Query {
                    after,
                    wait,
                    session: session.as_deref(),
                    kind: kind.as_deref(),
                    limit,
                },
            )
            .await?
        }
        Command::Hooks { action, account } => match action {
            Some(HooksAction::Install { account: one }) => {
                provider::hooks::report(paths, one.or(account).as_deref(), true)?
            }
            None => provider::hooks::report(paths, account.as_deref(), false)?,
        },
        Command::AutoStart {
            session,
            expected_generation,
            mode,
            prompt,
            all,
        } => {
            let mode = auto_recover::Mode::parse(&mode)?;
            if all {
                ensure!(
                    mode == auto_recover::Mode::Disabled && prompt.is_none(),
                    "INVALID_ARGUMENT: --all only supports --mode disabled"
                );
                auto_recover::disable_all(paths)?
            } else {
                let (Some(session), Some(expected_generation)) = (session, expected_generation)
                else {
                    bail!("INVALID_ARGUMENT: --session and --expected-generation are required")
                };
                auto_recover::set_mode(paths, &session, &expected_generation, mode, prompt).await?
            }
        }
        Command::AutoRecover {
            session,
            expected_generation,
            enable,
            disable,
            prompt,
        } => {
            ensure!(
                enable != disable,
                "INVALID_ARGUMENT: pass exactly one of --enable or --disable"
            );
            auto_recover::set(paths, &session, &expected_generation, enable, prompt).await?
        }
        Command::Switch {
            session,
            expected_generation,
            to,
            accept_risks,
        } if catalog::resolve(paths, &session, &expected_generation)
            .is_ok_and(|s| ops::holds(&s.provider, |f| f.native_account_switch)) =>
        {
            claude_switch::start(paths, &session, &expected_generation, &to, accept_risks).await?
        }
        Command::Switch {
            session,
            expected_generation,
            to,
            accept_risks,
        } => {
            let (_, source) = selected(paths, &session, &expected_generation).await?;
            let target = ops::supervised_name(&to).context("ACCOUNT_PROVIDER_REQUIRED")?;
            // Contract 1.73.9: a saved source another job holds answers as a running switch does,
            // joining only (a repeat answers its job, 1.73.5); other unverifiable states stay.
            let saved = source.inactive;
            let held = saved
                && source.move_id.as_ref().is_some_and(|id| {
                    external::jobs(paths)
                        .is_ok_and(|j| j.iter().any(|j| &j.id == id && j.pending()))
                });
            // A stopped session is only re-homed (never started).
            ensure!(
                held || !saved
                    || (source.move_id.is_none()
                        && matches!(source.block_reason.as_deref(), None | Some("unfinished"))),
                "SESSION_STATE_UNVERIFIED"
            );
            let job = external::queue_snapshot(
                paths,
                source,
                target,
                external::MoveOptions::new(false, accept_risks, false),
                "account",
            )
            .await?;
            // A pending saved resume is never the switch's own job (1.73.5).
            ensure!(
                !saved || job.resume_destination.is_none(),
                "SESSION_OPERATION_IN_PROGRESS: a saved resume is already queued for this conversation ({})",
                job.id
            );
            operation(paths, job)?
        }
        Command::Relocate {
            session,
            expected_generation,
            to,
            move_files,
            dry_run,
        } => {
            let (_, source) = selected(paths, &session, &expected_generation).await?;
            if dry_run {
                external::relocation::preview_snapshot(paths, &source, &to, move_files).await?
            } else {
                operation(
                    paths,
                    external::relocation::queue_public(
                        paths,
                        source,
                        &to,
                        move_files,
                        (&session, &expected_generation),
                    )
                    .await?,
                )?
            }
        }
        Command::Restart {
            session,
            expected_generation,
            accept_risks,
        } => {
            let (_, source) = selected(paths, &session, &expected_generation).await?;
            ensure!(!source.inactive, "SESSION_NOT_RUNNING");
            operation(
                paths,
                external::queue_snapshot(
                    paths,
                    source,
                    "",
                    external::MoveOptions::new(false, accept_risks, false),
                    "restart",
                )
                .await?,
            )?
        }
        // Contract 1.66.0: a session Sessionsation does not know ends a retire, never blocks it.
        Command::Stop {
            session, keep_pane, ..
        } if unknown_session(paths, &session) => stop_unknown(paths, &session, keep_pane).await?,
        // Contract 1.66.2: an archived session is already stopped (`archived:true`), whatever
        // generation the caller holds (the archive changed it); a retire never stalls on it.
        Command::Stop {
            session, keep_pane, ..
        } if archived_session(paths, &session).is_some() => {
            let s = archived_session(paths, &session).context("SESSION_NOT_FOUND")?;
            already_stopped(paths, &s, keep_pane).await?
        }
        // Contract 1.73.4: a detached generation never signals (see `detached_target`).
        Command::Stop {
            session, keep_pane, ..
        } if via_detach => {
            already_stopped(paths, &catalog::find(paths, &session)?, keep_pane).await?
        }
        // Contract 1.63.0: Gemini CLI cannot run sessions for individual accounts any more.
        Command::Stop {
            session,
            expected_generation,
            ..
        } if catalog::resolve(paths, &session, &expected_generation)
            .is_ok_and(|s| provider::stop_shape::unsupported(&s.provider).is_some()) =>
        {
            let s = catalog::resolve(paths, &session, &expected_generation)?;
            let reason = provider::stop_shape::unsupported(&s.provider).unwrap_or_default();
            return Err(provider::stop_shape::Unsupported(reason).into());
        }
        Command::Stop {
            session,
            expected_generation,
            keep_pane,
            ..
        } if catalog::resolve(paths, &session, &expected_generation).is_ok_and(|s| {
            ops::holds(&s.provider, |f| f.stop == StopMethod::AntigravityProcess)
        }) =>
        {
            stop_antigravity(paths, &session, &expected_generation, keep_pane).await?
        }
        Command::Stop {
            session,
            expected_generation,
            keep_pane,
            ..
        } if catalog::resolve(paths, &session, &expected_generation)
            .is_ok_and(|s| ops::holds(&s.provider, |f| f.stop == StopMethod::ClaudeProcess)) =>
        {
            stop_claude(paths, &session, &expected_generation, keep_pane).await?
        }
        Command::Stop {
            session,
            expected_generation,
            keep_pane,
            wait,
            interrupt,
            ..
        } => {
            // Idempotent (1.55.0): `Err(session)` is an existing session with no process.
            let found = match selected(paths, &session, &expected_generation).await {
                Ok((s, source)) if source.inactive => Err(s),
                Ok((s, source)) => Ok((s, source)),
                Err(e) if unavailable(&e) => {
                    Err(catalog::resolve(paths, &session, &expected_generation)?)
                }
                // Contract 1.73.4: this inventory's own sync just detached the exited Codex process.
                Err(e) if format!("{e:#}").starts_with("STALE_TARGET") => Err(
                    catalog::dead_detached(paths, &session, &expected_generation)
                        .filter(|s| ops::holds(&s.provider, |f| f.supervised))
                        .ok_or(e)?,
                ),
                Err(e) => return Err(e),
            };
            match found {
                Err(s) => already_stopped(paths, &s, keep_pane).await?,
                Ok((s, source)) => {
                    let (pid, start) = (source.pid, source.start_time);
                    let interrupted = source.shared_server
                        && if discarded.is_some() {
                            // 1.71.2: only a discarding stop's cancels pass a pending stop
                            // (see STOP_DISCARD).
                            let thread = source.thread_id.clone();
                            let preflight =
                                stop_preflight(paths, &source, interrupt, discarded.as_mut());
                            external::STOP_DISCARD.scope(thread, preflight).await?
                        } else {
                            stop_preflight(paths, &source, interrupt, None).await?
                        };
                    let options = external::MoveOptions::new(false, false, !keep_pane);
                    let job =
                        external::queue_snapshot(paths, source, "", options, "terminate").await?;
                    // 1.73.12: a new stop is `queued`, so one waiting for an answer is the
                    // earlier stop this one joined; no wait finishes it: name it at once.
                    let held = job.blocker();
                    let queued = operation(paths, job)?;
                    if wait && held.answer.is_some() {
                        return Err(crate::session_model::NotConfirmed {
                            code: "SESSION_OPERATION_IN_PROGRESS",
                            message: held.detail(),
                            operation: queued,
                        }
                        .into());
                    }
                    let mut v = if wait {
                        // Contract 1.61.0: the same wait owner as archive.
                        external::archiving::wait_job(queued, |id| {
                            external::jobs(paths)?
                                .into_iter()
                                .find(|j| j.id == id)
                                .map(|j| operation(paths, j))
                                .transpose()
                        })
                        .await?
                    } else {
                        queued
                    };
                    // Contract 1.63.0: the shared stop keys. The job signals the exact
                    // verified process with SIGTERM once it is idle.
                    v["pid"] = json!(pid);
                    v["interrupted_turn"] = json!(interrupted);
                    v["process_start"] = json!(start);
                    v["signal"] = json!((v["phase"] == "complete").then_some("SIGTERM"));
                    provider::stop_shape::shape(v, &s)
                }
            }
        }
        Command::Resume {
            session,
            expected_generation,
            herdr_session,
            space,
            new_space,
            name,
            create_space,
        } => {
            let (account, s, directory) = if catalog::resolve(paths, &session, &expected_generation)
                .is_ok_and(|s| native::of(&s.provider).is_some())
            {
                let (s, observation) = native_selected(paths, &session, &expected_generation)?;
                native::ensure_resumable(&s, &observation)?;
                messaging::headless::ensure_idle(paths, &s.conversation_id)?;
                let directory =
                    std::path::PathBuf::from(native::resume_directory(&s, &observation)?);
                (format!("{}:{}", s.provider, s.account), s, directory)
            } else {
                let (s, source) = selected(paths, &session, &expected_generation).await?;
                ensure!(
                    source.inactive && s.attachment.is_none(),
                    "SESSION_ALREADY_RUNNING"
                );
                crate::lifecycle::ensure_available(paths, &s.conversation_id, None)?;
                ensure!(source.block_reason.is_none(), "SESSION_STATE_UNVERIFIED");
                ensure!(
                    !matches!(s.account.as_str(), "external" | "unknown"),
                    "ACCOUNT_UNAVAILABLE"
                );
                (s.account.clone(), s, resume_cwd(&source.cwd)?)
            };
            let target = ResumeTarget {
                space: space.as_deref(),
                new_space: new_space.as_deref(),
                create_space,
                name: name.as_deref(),
                owner: None,
            };
            let (generation, host) = (&expected_generation, &herdr_session);
            resume_into(paths, s, generation, host, &account, target, &directory).await?
        }
        Command::Spaces {
            session,
            expected_generation,
            herdr_session: Some(herdr_session),
            herdr_socket,
        } => external::spaces::host_list(
            paths,
            &session,
            &expected_generation,
            &herdr_session,
            herdr_socket.as_deref(),
        )?,
        Command::Spaces {
            session,
            expected_generation,
            ..
        } => external::spaces::list(paths, &session, &expected_generation).await?,
        Command::MoveSpace { target } => external::spaces::start(paths, target).await?,
        Command::Operations => json!(operations_list(paths)?),
        Command::Respond {
            operation: id,
            sequence,
            answer,
        } => {
            managed_operation(paths, &id)?;
            external::respond_move_sequence(paths, &id, answer == "yes", Some(sequence))?;
            json!({"id":id,"response_recorded":true})
        }
        Command::AbandonOperation { operation, confirm } => {
            if auto_recover::Record::exists(paths, &operation) {
                auto_recover::abandon(paths, &operation, &confirm)?
            } else if claude_switch::exists(paths, &operation) {
                claude_switch::abandon(paths, &operation, &confirm)?
            } else if account_rename::Record::exists(paths, &operation) {
                account_rename::abandon(paths, &operation, &confirm)?
            } else if external::archiving::exists(paths, &operation) {
                external::archiving::abandon(paths, &operation, &confirm)?
            } else if launch::status(paths, &operation).is_ok() {
                launch::abandon(paths, &operation, &confirm).await?
            } else {
                resume::abandon(paths, &operation, &confirm).await?
            }
        }
        Command::CancelOperation { operation: id } if messaging::compaction::exists(paths, &id) => {
            messaging::compaction::cancel(paths, &id).await?
        }
        Command::CancelOperation { operation: id }
            if messaging::model_change::exists(paths, &id) =>
        {
            messaging::model_change::cancel(paths, &id).await?
        }
        Command::CancelOperation { operation: id } if session_launch::exists(paths, &id) => {
            session_launch::cancel(paths, &id)?
        }
        Command::CancelOperation { operation: id } => {
            managed_operation(paths, &id)?;
            external::cancel_move(paths, &id)?;
            json!({"id":id,"cancellation_requested":true})
        }
        Command::Recover { operation: id } if auto_recover::Record::exists(paths, &id) => {
            auto_recover::recover(paths, &id).await?
        }
        Command::Recover { operation: id } if claude_switch::exists(paths, &id) => {
            claude_switch::recover(paths, &id).await?
        }
        Command::Recover { operation: id } if external::spaces::exists(paths, &id) => {
            external::spaces::recover(paths, &id)?
        }
        Command::Recover { operation: id } if account_rename::Record::exists(paths, &id) => {
            daemon::ensure_started(paths).await?;
            daemon::call(
                paths,
                "account/rename-backend/recover",
                json!({"request_id":id}),
            )
            .await?
        }
        Command::Recover { operation: id } if account_deletion::status(paths, &id).is_ok() => {
            account_deletion::recover(paths, &id)?
        }
        Command::Recover { operation: id } => {
            managed_operation(paths, &id)?;
            operation(paths, external::recover(paths, &id).await?)?
        }
        Command::Send => {
            let bytes = stdin_request()?;
            let env_component = std::env::var(provider::claude::native_peer::COMPONENT_ENV).ok();
            messaging::headless::dispatch_as(paths, &bytes, env_component).await?
        }
        Command::Receipt { message } => messaging::receipt_public(paths, &message, false).await?,
        Command::Cancel { message } => messaging::receipt_public(paths, &message, true).await?,
    };
    if let Some(Value::Object(map)) = discarded.as_ref() {
        for (k, v) in map {
            result[k] = v.clone();
        }
    }
    if let Some(s) = disable_auto_start_of {
        result["auto_start"] = auto_recover::disable(paths, &s)?["auto_start"].take();
    }
    if let Some(subject) = lifecycle {
        // A lifecycle operation changes the generation: the next `state --cached` and the
        // generation guard of the next send must see it at once, not after the next full
        // state. Best effort; the operation itself already succeeded.
        if let Some(id) = &subject {
            patch_snapshot_generation(paths, id);
        }
        // Only the Active snapshot (1.46.6): a full three-scan refresh made every lifecycle call
        // cost minutes on a large archive. A named session is refreshed in line so `state
        // --cached` shows its new availability at once; start/move requests (no subject) are
        // finished by their detached worker, which refreshes Active itself.
        if subject.is_some() {
            refresh_active_snapshot(paths).await;
        } else {
            refresh_active_snapshot_detached(paths);
        }
        if let Some(id) = subject
            && result.is_object()
            && result.get("generation").is_none()
            && let Ok(s) = catalog::find(paths, &id)
        {
            result["generation"] = json!(s.generation());
        }
    }
    if let Ok(request) = external::STOP_REQUEST.try_with(Clone::clone) {
        external::retire::settle(paths, &request, Ok(&result))?;
        (result["id"], result["retirement"]) = (json!(request.id), request.echo.clone());
        result["replayed"] = json!(false);
    }
    print(result)
}

/// `api session <action>`.
async fn session_action(paths: &Paths, action: SessionAction) -> Result<Value> {
    Ok(match action {
        SessionAction::AddToHerdr {
            session,
            expected_generation,
            herdr_session,
            herdr_socket,
            space,
            new_space,
            create_space,
            name,
        } => {
            if let Ok(s) = catalog::resolve(paths, &session, &expected_generation)
                && let Some(reason) =
                    ops::facts_of(&s.provider).and_then(|f| f.herdr_attach_refusal)
            {
                return Err(ops::unsupported(reason));
            }
            claude::attach::add_to_herdr(
                paths,
                claude::attach::Request {
                    session: &session,
                    expected_generation: &expected_generation,
                    herdr_session: &herdr_session,
                    herdr_socket: herdr_socket.as_deref(),
                    space: space.as_deref(),
                    new_space: new_space.as_deref(),
                    create_space,
                    name: name.as_deref(),
                },
            )
            .await?
        }
        SessionAction::RepairIdentity => repair_identity(paths)?,
        SessionAction::Resolve {
            session,
            expected_generation,
        } => {
            let s = catalog::resolve_target(paths, &session)?;
            if let Some(generation) = &expected_generation {
                ensure!(s.generation() == *generation, "STALE_TARGET");
            }
            let mut row = public_session(s);
            crate::session_model::annotate(paths, std::slice::from_mut(&mut row));
            overlay_resolve_snapshot(paths, &mut row, daemon::now());
            row
        }
        SessionAction::SetSpace {
            session,
            expected_generation,
            space,
            clear,
        } => {
            let s = catalog::resolve(paths, &session, &expected_generation)?;
            ensure!(
                !live_in_herdr(&s),
                "ALREADY_IN_HERDR: the session runs in a HERDR terminal; use `api move-space`"
            );
            let space = if clear { None } else { space.as_deref() };
            public_session(catalog::set_space(
                paths,
                &s.id,
                &expected_generation,
                space,
            )?)
        }
        SessionAction::Compact {
            session,
            expected_generation,
            when_idle,
            expires_at,
            operation,
        } => {
            ensure!(when_idle, "INVALID_REQUEST: --when-idle is required");
            messaging::compaction::request(
                paths,
                messaging::compaction::Request {
                    session: &session,
                    expected_generation: &expected_generation,
                    expires_at,
                    operation: operation.as_deref(),
                },
            )?
        }
        SessionAction::CompactStatus { operation, session } => {
            messaging::compaction::status(paths, operation.as_deref(), session.as_deref()).await?
        }
        SessionAction::CompactCancel { operation } => {
            messaging::compaction::cancel(paths, &operation).await?
        }
        SessionAction::SetModel {
            session,
            expected_generation,
            model,
            effort,
            when_idle,
            expires_at,
            operation,
            wait,
        } => {
            use messaging::model_change as mc;
            let wait = wait.unwrap_or(if when_idle { 0 } else { mc::DEFAULT_WAIT_NOW });
            ensure!(
                wait <= mc::MAX_WAIT_SECONDS,
                "INVALID_ARGUMENT: --wait is at most {} seconds",
                mc::MAX_WAIT_SECONDS
            );
            let v = mc::request_waiting(
                paths,
                mc::Request {
                    session: &session,
                    expected_generation: &expected_generation,
                    model: &model,
                    effort: effort.as_deref(),
                    when_idle,
                    expires_at,
                    operation: operation.as_deref(),
                },
                wait,
            )
            .await?;
            if wait > 0 {
                mc::wait(paths, v["id"].as_str().unwrap_or_default(), wait).await?
            } else {
                v
            }
        }
        SessionAction::SetModelStatus { operation, session } => {
            messaging::model_change::status(paths, operation.as_deref(), session.as_deref()).await?
        }
        SessionAction::SetModelCancel { operation } => {
            messaging::model_change::cancel(paths, &operation).await?
        }
        SessionAction::Launch {
            space,
            create_space,
            name,
            account,
            model,
            effort,
            brief_file,
            when_ready,
            brief_delivery,
            directory,
            create_directory,
            run_as,
            writable,
            permissions,
            herdr_session,
            herdr_socket,
            request_id,
            deadline,
            wait,
            dry_run,
        } => {
            session_launch::launch(
                paths,
                session_launch::Args {
                    space,
                    create_space,
                    name,
                    account,
                    model,
                    effort,
                    brief_file,
                    when_ready,
                    initial_prompt: brief_delivery.as_deref() == Some("initial-prompt"),
                    directory,
                    create_directory,
                    run_as,
                    writable,
                    permissions,
                    herdr_session,
                    herdr_socket,
                    request_id,
                    deadline,
                    wait,
                    dry_run,
                },
            )
            .await?
        }
        SessionAction::LaunchStatus { request_id } => session_launch::status(paths, &request_id)?,
    })
}

/// Commands that start, stop, move or switch a session. `Some(Some(id))` names the session
/// whose new generation joins the result.
fn lifecycle_subject(paths: &Paths, command: &Command) -> Option<Option<String>> {
    match command {
        Command::Resume { session, .. }
        | Command::Stop { session, .. }
        | Command::Restart { session, .. }
        | Command::Switch { session, .. } => Some(catalog::find(paths, session).ok().map(|s| s.id)),
        // Status, list and validate only read receipts: no lifecycle refresh (1.46.6).
        Command::Launch {
            command:
                launch::Command::List | launch::Command::Validate | launch::Command::Status { .. },
        }
        | Command::ResumeLaunch {
            command:
                resume::Command::List | resume::Command::Validate | resume::Command::Status { .. },
        } => None,
        Command::MoveSpace { .. } | Command::ResumeLaunch { .. } | Command::Launch { .. } => {
            Some(None)
        }
        _ => None,
    }
}

/// Put the catalog's current generation of one session into every cached snapshot at once
/// (no provider probe), so `state --cached` never returns the generation from before a
/// lifecycle operation.
pub(crate) fn patch_snapshot_generation(paths: &Paths, id: &str) {
    let Ok(session) = catalog::find(paths, id) else {
        return;
    };
    for filter in [
        ArchiveFilter::Active,
        ArchiveFilter::Archived,
        ArchiveFilter::All,
    ] {
        let Some(mut value) = read_snapshot(paths, filter) else {
            continue;
        };
        let mut changed = false;
        for s in value["sessions"].as_array_mut().into_iter().flatten() {
            if s["id"] == id {
                s["generation"] = json!(session.generation());
                changed = true;
            }
        }
        if changed {
            write_snapshot(paths, filter, &value);
        }
    }
}

/// Rewrite only the Active cached snapshot (one scan). Workers that start, resume, switch or
/// move a session use this: none of them changes archive membership.
pub async fn refresh_active_snapshot(paths: &Paths) {
    let _ = state_filtered(paths, ArchiveFilter::Active).await;
}

/// Refresh the Active snapshot in a detached `snapshot-refresh` process so the caller never
/// waits for the scan. Best effort.
pub(crate) fn refresh_active_snapshot_detached(paths: &Paths) {
    let log = paths
        .root
        .join(format!("{}/snapshot-refresh.log", layout::LOGS));
    if let Ok(mut worker) = crate::background::self_worker(paths, &log, &["snapshot-refresh"]) {
        let _ = worker.spawn_reaped();
    }
}

/// Rewrite every cached state snapshot (Active, Archived, All) from the current catalog.
/// Three full scans: only for operations that can change archive membership.
pub(crate) async fn refresh_snapshots(paths: &Paths) {
    for filter in [
        ArchiveFilter::Active,
        ArchiveFilter::Archived,
        ArchiveFilter::All,
    ] {
        let _ = state_filtered(paths, filter).await;
    }
}

/// Apply an optional Start Session name before launch (generation-checked).
/// Where `api resume` opens a session: the new tab (in the given Space, or a new
/// Space) carries the session's current name, already updated by `--name`. Live
/// HERDR session names follow the tab label, so a tab left with the default label
/// would rename the session.
/// A deliberate stop only marks the session (Auto Start keeps its mode, 1.44.0); archive or
/// delete disables it; a restart or
/// account switch suppresses it until the session is live again. Only requests that name
/// a current generation count, so a stale call never changes the setting.
fn note_deliberate_action(paths: &Paths, command: &Command) {
    let resolve =
        |session: &str, generation: &str| catalog::resolve(paths, session, generation).ok();
    match command {
        Command::Stop {
            session,
            expected_generation,
            ..
        } => {
            if let Some(s) = resolve(session, expected_generation) {
                auto_recover::explicit_stop(paths, &s.id);
            }
        }
        Command::Archive { target } | Command::DeleteSession { target } => {
            if let Some(s) = resolve(&target.session, &target.expected_generation) {
                auto_recover::retire(paths, &s.id);
            }
        }
        Command::Switch {
            session,
            expected_generation,
            ..
        }
        | Command::Restart {
            session,
            expected_generation,
            ..
        } => {
            if let Some(s) = resolve(session, expected_generation) {
                auto_recover::suppress(paths, &s.id);
            }
        }
        _ => {}
    }
}

/// Where `api resume` opens a session (contract 1.48.0).
struct ResumeTarget<'a> {
    space: Option<&'a str>,
    new_space: Option<&'a str>,
    create_space: bool,
    name: Option<&'a str>,
    /// The `api resume-launch` request typing the resume (contract 1.66.0).
    owner: Option<&'a str>,
}
/// The resolved destination: an existing Space id or a Space to create, and the
/// label the session will live in.
#[derive(Debug, PartialEq)]
struct Destination {
    space: Option<String>,
    new_space: Option<String>,
    label: String,
}
/// Destination order: `--space`, `--new-space` (1.45 reuse), `--create-space`
/// (the canonical name's Space, which must not exist), else the session's stored
/// Space (an existing Space with that label, or a new Space with exactly that
/// label when it no longer exists), else a canonical name's Space, else a new
/// Space labelled `sessionsation` (unchanged default). A canonical `--name` must
/// agree with the destination (`SPACE_MISMATCH`).
fn resume_destination(
    list: impl FnOnce() -> Result<Vec<Value>>,
    target: &ResumeTarget<'_>,
    stored: Option<&str>,
) -> Result<(Destination, Option<String>)> {
    let parsed = target.name.map(catalog::parse_name).transpose()?;
    let part = parsed.and_then(|p| p.space);
    ensure!(
        !target.create_space || part.is_some(),
        "INVALID_ARGUMENT: --create-space takes the new Space's label from a <space>:<name> --name"
    );
    let needs_list = target.space.is_some()
        || target.new_space.is_some()
        || target.create_space
        || stored.is_some()
        || part.is_some();
    let list = if needs_list { list()? } else { vec![] };
    let label_of = |id: &str| {
        list.iter()
            .find(|w| w["workspace_id"] == id)
            .and_then(|w| w["label"].as_str())
            .unwrap_or(id)
            .to_owned()
    };
    let existing = |id: String| Destination {
        label: label_of(&id),
        space: Some(id),
        new_space: None,
    };
    let fresh = |label: &str| Destination {
        space: None,
        new_space: Some(label.to_owned()),
        label: label.to_owned(),
    };
    let resolve = |w: &str| external::hosting::resolve_space(&list, w);
    let destination = if let Some(wanted) = target.space {
        existing(resolve(wanted).context("SPACE_NOT_FOUND")?)
    } else if let Some(label) = target.new_space {
        crate::paths::validate_space_label(label)?;
        resolve(label).map_or_else(|| fresh(label), existing)
    } else if target.create_space {
        let label = part.expect("checked");
        crate::paths::validate_space_label(label)?;
        ensure!(
            !list.iter().any(|w| w["label"]
                .as_str()
                .is_some_and(|l| catalog::scope::fold(l) == catalog::scope::fold(label))),
            "WORKSPACE_NAME_EXISTS"
        );
        fresh(label)
    } else if let Some(stored) = stored {
        // An inactive session keeps its Space: reopen it, or recreate a Space
        // with exactly that label.
        let folded = catalog::scope::fold(stored);
        list.iter()
            .find(|w| w["label"] == stored)
            .or_else(|| {
                list.iter().find(|w| {
                    w["label"]
                        .as_str()
                        .is_some_and(|l| catalog::scope::fold(l) == folded)
                })
            })
            .and_then(|w| w["workspace_id"].as_str().map(str::to_owned))
            .map_or_else(|| fresh(stored), existing)
    } else if let Some(part) = part {
        existing(resolve(part).context("SPACE_NOT_FOUND")?)
    } else {
        fresh("sessionsation")
    };
    if let Some(p) = parsed {
        catalog::scope::ensure_agrees(
            p,
            Some(&destination.label),
            "pass a matching --space or a bare --name",
        )?;
    }
    Ok((destination, parsed.map(|p| p.name.to_owned())))
}
fn resume_placement<'a>(
    space: Option<&'a str>,
    new_space: Option<&'a str>,
    s: &'a catalog::Session,
) -> external::hosting::Placement<'a> {
    external::hosting::Placement {
        space,
        new_space,
        label: Some(s.name.as_str()).filter(|n| !n.trim().is_empty()),
        strict: true,
        owner: None,
    }
}
/// `api resume` into HERDR: resolve the destination, apply the name (unique in
/// the destination Space), launch, and record the Space on a verified start.
#[allow(clippy::too_many_arguments)]
async fn resume_into(
    paths: &Paths,
    s: catalog::Session,
    expected_generation: &str,
    herdr_session: &str,
    account: &str,
    target: ResumeTarget<'_>,
    directory: impl AsRef<std::path::Path>,
) -> Result<Value> {
    let (destination, name) = resume_destination(
        || {
            let spaces = crate::terminal::call(herdr_session, &["workspace", "list"])?;
            Ok(spaces["workspaces"]
                .as_array()
                .context("INVALID_HOST_SPACES")?
                .clone())
        },
        &target,
        s.space.as_deref(),
    )?;
    let s = resume_named(
        paths,
        s,
        expected_generation,
        name.as_deref(),
        &destination.label,
    )?;
    std::env::set_current_dir(directory)?;
    let result = external::hosting::launch_placed(
        paths,
        herdr_session,
        account,
        Some(&s.conversation_id),
        (&s.id, &s.generation()),
        external::hosting::Placement {
            owner: target.owner,
            ..resume_placement(
                destination.space.as_deref(),
                destination.new_space.as_deref(),
                &s,
            )
        },
    )
    .await?;
    // The pane is confirmed running: recording the Space is best effort.
    catalog::record_space_best_effort(paths, &s.id, &destination.label, "launch");
    Ok(result)
}
/// Contract 1.66.0: `api resume-launch` of a provider that resumes natively runs the
/// `api resume --herdr-session` path with the request's server, Space and name.
pub(crate) async fn resume_launch_native(paths: &Paths, r: &resume::Request) -> Result<Value> {
    let (s, observation) = native_selected(paths, &r.session_id, &r.expected_generation)?;
    // Contract 1.66.2: no history: started again under the same id (`resumed_from`).
    if native::without_history(&s, &observation) {
        native::ensure_fresh_start(&s, &observation)?;
    } else {
        native::ensure_resumable(&s, &observation)?;
    }
    messaging::headless::ensure_idle(paths, &s.conversation_id)?;
    let directory = native::resume_directory(&s, &observation)?;
    let account = format!("{}:{}", s.provider, s.account);
    let (space, new_space) = match &r.space {
        launch::Space::Existing { id } => (Some(id.as_str()), None),
        launch::Space::New { label } => (None, Some(label.as_str())),
    };
    let target = ResumeTarget {
        space,
        new_space,
        create_space: false,
        name: Some(&r.name),
        owner: Some(&r.request_id),
    };
    let generation = r.expected_generation.clone();
    resume_into(
        paths,
        s,
        &generation,
        &r.host.session,
        &account,
        target,
        &directory,
    )
    .await
}
/// Apply a resume's `--name`, unique only in the destination Space (not the old
/// one); the Space itself is recorded after a verified start.
fn resume_named(
    paths: &Paths,
    s: catalog::Session,
    generation: &str,
    name: Option<&str>,
    destination: &str,
) -> Result<catalog::Session> {
    let wanted = name.unwrap_or(&s.name);
    ensure!(
        !catalog::space_taken(paths, Some(destination), wanted, &s.id)?,
        "SESSION_NAME_EXISTS: \"{wanted}\" is already used in this Space"
    );
    if wanted == s.name {
        return Ok(s);
    }
    catalog::rename_checked(
        paths,
        &s.id,
        generation,
        wanted,
        None,
        Some(destination),
        "launch",
    )
}
/// Apply an optional (bare) name and the destination Space before a resume
/// (generation-checked, unique in the destination Space).
fn named(
    paths: &Paths,
    s: catalog::Session,
    generation: &str,
    name: Option<&str>,
    space: Option<&str>,
) -> Result<catalog::Session> {
    let wanted = name.unwrap_or(&s.name);
    let moved = space.is_some_and(|sp| s.space.as_deref() != Some(sp));
    if wanted == s.name && !moved {
        return Ok(s);
    }
    catalog::rename_in_space(paths, &s.id, generation, wanted, space, "launch")
}

/// Stop one running Antigravity session: SIGTERM to its exact verified agy
/// process (see `provider::antigravity::stop`). Synchronous: the result is
/// final, with `phase:"complete"` only after the process exited.
async fn stop_antigravity(
    paths: &Paths,
    id: &str,
    generation: &str,
    keep_pane: bool,
) -> Result<Value> {
    let (s, observation) = native_selected(paths, id, generation)?;
    if observation.availability != "running" {
        return already_stopped(paths, &s, keep_pane).await;
    }
    let account = native::account(paths, ProviderId::Antigravity, &s.account)?;
    let _lock = crate::external::conversation_lock(paths, &s.conversation_id)?;
    let (home, conversation) = (account.home.clone(), s.conversation_id.clone());
    let target = observation.pid.zip(observation.process_start);
    let launch = external::retire::launch();
    let bound = launch.unwrap_or_else(|| external::reap::bind(paths, &s.id, target));
    external::retire::provider_call(paths)?;
    let stopped = tokio::task::spawn_blocking(move || {
        provider::antigravity::stop(
            &home,
            &conversation,
            std::time::Duration::from_secs(provider::antigravity::STOP_SECONDS),
        )
    })
    .await??;
    // The stop is verified (process gone by exact identity) only now; a failed stop returned above.
    let id = external::retire::public_id();
    let reap = external::reap::checked(&id, external::reap::reap(paths, &s.id, bound).await)?;
    let target = observation
        .attachment
        .as_ref()
        .or(s.attachment.as_ref())
        .map(|a| a.target.clone());
    let (pane_closed, pane_close_reason) = close_stopped_pane(paths, keep_pane, target).await?;
    Ok(provider::stop_shape::shape(
        json!({"id":id,"source_session_id":s.id,"kind":"terminate","phase":"complete",
        "detail":"Antigravity received SIGTERM, flushed its conversation and exited; the session is saved and can be resumed.",
        "pane_closed":pane_closed,"pane_close_reason":pane_close_reason,
        "provider":"antigravity","signal":"SIGTERM","pid":stopped.pid,"process_start":stopped.process_start,
        "provider_conversation_id":stopped.conversation_id,"source_account_id":format!("antigravity:{}",s.account),"reap":reap}),
        &s,
    ))
}

/// Close the stopped session's recorded pane (unless `keep_pane`), after the stop is verified.
async fn close_stopped_pane(
    paths: &Paths,
    keep_pane: bool,
    target: Option<String>,
) -> Result<(bool, Option<String>)> {
    if keep_pane {
        return Ok((false, Some("KEEP_PANE".to_owned())));
    }
    match target {
        Some(target) => {
            let paths = paths.clone();
            Ok(tokio::task::spawn_blocking(move || {
                external::hosting::close_pane_after_stop(&paths, &target)
            })
            .await?)
        }
        None => Ok((false, Some("NO_PANE".to_owned()))),
    }
}

const CLAUDE_STOPPED: &str = "Claude Code received SIGTERM and exited; its transcript is saved and the session can be resumed.";
const SANDBOX_STOPPED: &str = "The session's sandbox received SIGKILL and ended with Claude Code; its transcript is saved and the session can be resumed.";
/// Stop one running interactive Claude session (contract 1.59.0): SIGTERM to the exact
/// process Claude Code's registry names as the holder, re-verified by pid and start time
/// (see `provider::claude::stop`). Synchronous like the Antigravity stop: `phase:"complete"`
/// only after the process exited. No process: the idempotent `already_stopped` result.
async fn stop_claude(paths: &Paths, id: &str, generation: &str, keep_pane: bool) -> Result<Value> {
    let s = catalog::resolve(paths, id, generation)?;
    ensure!(
        !external::archiving::is_archived(paths, &s.id)?,
        "SESSION_ARCHIVED"
    );
    ensure!(
        !claude::hosted::live(paths, &s.conversation_id),
        "{}",
        messaging::claude_steer::HOSTED_STOP
    );
    let (s, observation) = native_selected(paths, id, generation)?;
    match observation.availability {
        "running" => {}
        "stopped" | "stale" => return already_stopped(paths, &s, keep_pane).await,
        _ => bail!(
            "SESSION_STATE_UNVERIFIED: the Claude session state could not be observed; nothing was signalled"
        ),
    }
    let expected = observation
        .pid
        .zip(observation.process_start)
        .context(claude::stop::NOT_REGISTERED)?;
    let account = native::account(paths, ProviderId::Claude, &s.account)?;
    let _lock = crate::external::conversation_lock(paths, &s.conversation_id)?;
    let (home, conversation) = (account.home.clone(), s.conversation_id.clone());
    let launch = external::retire::launch();
    let bound = launch.unwrap_or_else(|| external::reap::bind(paths, &s.id, Some(expected)));
    external::retire::provider_call(paths)?;
    // Contract 1.80.3: only the session's own attested sandbox, observed as this exact process,
    // is stopped as a sandbox; anything else takes the registry-verified SIGTERM stop.
    let sandboxed = crate::agent::sandbox_of(paths, &s.id)? == Some(expected);
    let stopped = tokio::task::spawn_blocking(move || {
        let wait = std::time::Duration::from_secs(claude::stop::STOP_SECONDS);
        match sandboxed {
            true => crate::agent::stop_sandbox(expected, wait),
            false => claude::stop::stop(&home, &conversation, expected, wait),
        }
    })
    .await?;
    let stopped = match stopped {
        Ok(stopped) => stopped,
        // It exited between the observation and the stop: nothing left to stop.
        Err(e) if e.to_string().starts_with("SESSION_NOT_RUNNING") => {
            return already_stopped(paths, &s, keep_pane).await;
        }
        Err(e) => return Err(e),
    };
    let id = external::retire::public_id();
    let reap = external::reap::checked(&id, external::reap::reap(paths, &s.id, bound).await)?;
    let target = observation
        .attachment
        .as_ref()
        .or(s.attachment.as_ref())
        .map(|a| a.target.clone());
    let (pane_closed, pane_close_reason) = close_stopped_pane(paths, keep_pane, target).await?;
    Ok(provider::stop_shape::shape(
        json!({"id":id,"source_session_id":s.id,"kind":"terminate","phase":"complete",
        "detail":([CLAUDE_STOPPED, SANDBOX_STOPPED][usize::from(sandboxed)]),
        "pane_closed":pane_closed,"pane_close_reason":pane_close_reason,
        "provider":"claude","signal":(["SIGTERM","SIGKILL"][usize::from(sandboxed)]),"pid":stopped.pid,"process_start":stopped.process_start,
        "interrupted_turn":stopped.was_busy,
        "provider_conversation_id":s.conversation_id,"source_account_id":format!("claude:{}",s.account),"reap":reap}),
        &s,
    ))
}

/// Queue a conversation operation; with `--wait` (contract 1.55.0) poll it to its end.
async fn queue_and_wait(
    paths: &Paths,
    kind: external::archiving::Kind,
    target: external::archiving::Target,
) -> Result<Value> {
    let wait = target.wait;
    let queued = external::archiving::start(paths, kind, target).await?;
    if wait {
        external::archiving::wait_for(paths, queued).await
    } else {
        Ok(queued)
    }
}

/// Contract 1.73.4 (stop), 1.73.7 (archive), 1.73.8 (delete): whether this command holds the
/// generation from right before a dead-process detach while nothing runs the conversation (it
/// then carries the current generation; only a stop answers true); a running process keeps the
/// STALE_TARGET refusal of the held generation.
async fn detached_target(paths: &Paths, command: &mut Command) -> Result<bool> {
    let (session, expected_generation, stop) = match command {
        Command::Stop {
            session,
            expected_generation,
            ..
        } => (&*session, expected_generation, true),
        Command::Archive { target } | Command::DeleteSession { target } => {
            (&target.session, &mut target.expected_generation, false)
        }
        _ => return Ok(false),
    };
    let Some(s) = catalog::dead_detached(paths, session, expected_generation) else {
        return Ok(false);
    };
    // No stop at all (Gemini): exactly the refusal of the current generation.
    if stop && provider::stop_shape::unsupported(&s.provider).is_some() {
        *expected_generation = s.generation();
        return Ok(false);
    }
    let idle = if ops::holds(&s.provider, |f| f.supervised) {
        match selected(paths, &s.id, &s.generation()).await {
            Ok((_, source)) => source.inactive,
            Err(e) => unavailable(&e),
        }
    } else {
        !claude::hosted::live(paths, &s.conversation_id)
            && native_selected(paths, &s.id, &s.generation())
                .is_ok_and(|(_, o)| matches!(o.availability, "stopped" | "stale"))
    };
    if !idle {
        catalog::resolve(paths, session, expected_generation)?;
        return Ok(false);
    }
    *expected_generation = s.generation();
    Ok(stop)
}
fn unavailable(e: &anyhow::Error) -> bool {
    format!("{e:#}").starts_with("SESSION_UNAVAILABLE")
}

/// Idempotent stop (contract 1.55.0): the session exists, is not archived and has no
/// running process, so there is nothing to stop. Contract 1.66.0: the pane Sessionsation
/// launched it in (or its recorded pane) is closed like after a verified stop, under the
/// same rules (`--keep-pane`, only an idle shell).
async fn already_stopped(paths: &Paths, s: &catalog::Session, keep_pane: bool) -> Result<Value> {
    // Contract 1.66.2: archived is already stopped too (was `SESSION_ARCHIVED`).
    let archived = external::archiving::is_archived(paths, &s.id)?;
    // The pane of the newest resume-launch, else of the launch, else a recorded pane whose
    // process is gone.
    let pane = resume::resumed_pane(paths, &s.id)
        .or_else(|| launch::launched_pane(paths, &s.id))
        .or_else(|| {
            s.attachment
                .as_ref()
                .filter(|a| a.ended())
                .map(|a| a.target.clone())
        });
    // 1.78.0: what the stopped generation left behind is reaped too.
    let target = s.attachment.as_ref().map(|a| (a.pid, a.process_start));
    let launch = external::retire::launch();
    let bound = launch.unwrap_or_else(|| external::reap::bind(paths, &s.id, target));
    let id = external::retire::public_id();
    let reap = external::reap::checked(&id, external::reap::reap(paths, &s.id, bound).await)?;
    let (pane_closed, pane_close_reason) = close_stopped_pane(paths, keep_pane, pane).await?;
    let mut v = json!({"session_id":s.id,"already_stopped":true,"phase":"complete",
        "pane_closed":pane_closed,"pane_close_reason":pane_close_reason,"reap":reap});
    if archived {
        v["archived"] = json!(true);
        v["detail"] = json!("The session is archived; nothing of it runs and nothing was stopped.");
    }
    Ok(provider::stop_shape::shape(v, s))
}
/// Contract 1.66.2: the catalog session `target` names, when it is archived.
fn archived_session(paths: &Paths, target: &str) -> Option<catalog::Session> {
    catalog::find(paths, target)
        .ok()
        .filter(|s| external::archiving::is_archived(paths, &s.id).unwrap_or(false))
}

/// Contract 1.66.0: the target names no catalog session and no merged id.
fn unknown_session(paths: &Paths, target: &str) -> bool {
    catalog::find(paths, target).is_err_and(|e| e.to_string().starts_with("SESSION_NOT_FOUND"))
}
/// The detail of the answer for a session Sessionsation does not know.
const NOT_FOUND_DETAIL: &str = "Sessionsation knows no session with this id; nothing of it runs here and nothing was stopped or archived.";
/// Contract 1.66.0: stop of a session Sessionsation does not know is the idempotent
/// `already_stopped` answer with `not_found:true` (nothing of it runs here); the pane its own
/// launch of that id ran in is closed as after a stop. An unsettled launch is
/// `SESSION_LAUNCHING` (retryable) instead.
async fn stop_unknown(paths: &Paths, id: &str, keep_pane: bool) -> Result<Value> {
    ensure!(
        launch::pending(paths, id).is_none(),
        "{}",
        launch::SESSION_LAUNCHING
    );
    let pane = launch::launched_pane(paths, id);
    let (pane_closed, pane_close_reason) = close_stopped_pane(paths, keep_pane, pane).await?;
    let mut v = json!({"kind":"terminate","session_id":id,"source_session_id":id,"phase":"complete",
        "detail":NOT_FOUND_DETAIL,"already_stopped":true,"not_found":true,"interrupted_turn":false,
        "pane_closed":pane_closed,"pane_close_reason":pane_close_reason});
    for k in provider::stop_shape::KEYS {
        if v.get(k).is_none() {
            v[k] = Value::Null;
        }
    }
    Ok(v)
}
/// Contract 1.66.0: archive of a session Sessionsation does not know: complete, with
/// `not_found:true` and `nothing_to_archive:true`; the confirmation is still required. The
/// pane its own launch of that id ran in is closed as after a stop.
async fn archive_unknown(paths: &Paths, t: &external::archiving::Target) -> Result<Value> {
    ensure!(t.confirm == t.session, "CONFIRMATION_REQUIRED");
    ensure!(
        launch::pending(paths, &t.session).is_none(),
        "{}",
        launch::SESSION_LAUNCHING
    );
    let pane = launch::launched_pane(paths, &t.session);
    let (pane_closed, pane_close_reason) = close_stopped_pane(paths, false, pane).await?;
    Ok(
        json!({"id":t.request_id,"kind":"archive","session_id":t.session,"phase":"complete",
        "detail":NOT_FOUND_DETAIL,"not_found":true,"nothing_to_archive":true,"can_cancel":false,
        "can_recover":false,"can_respond":false,"pane_closed":pane_closed,"pane_close_reason":pane_close_reason}),
    )
}

/// Contract 1.68.2: `api stop --interrupt` interrupts the running Codex turn; the stop ends at idle.
/// Contract 1.69.3: Codex never starts queued input after an interrupted turn. So queued input
/// refuses `--interrupt` here, before turn/interrupt (and before any job), as it does a plain
/// stop whose last turn is already interrupted (its queue is paused). A plain stop otherwise
/// needs no connection here (Codex drains the queue at idle). `--discard-queued` first deletes
/// the native items no receipt names.
async fn stop_preflight(
    paths: &Paths,
    s: &external::Instance,
    interrupt: bool,
    discard: Option<&mut Value>,
) -> Result<bool> {
    let plain = !interrupt && discard.is_none();
    let checked = async {
        let mut c = crate::control::Control::connect(&s.home).await?;
        let list = json!({"threadId":s.thread_id,"limit":100});
        if let Some(d) = discard {
            let q = c.request("thread/queue/list", list.clone()).await?;
            let items = q["data"].as_array().cloned().unwrap_or_default();
            let mut out = vec![];
            for item in messaging::discard_items(paths, &items, d).await {
                let done = c
                    .request("thread/queue/delete", json!({"threadId":s.thread_id,"queuedSubmissionId":item["id"]}))
                    .await;
                out.push(json!({"queued_submission_id":item["id"],"client_user_message_id":item["clientUserMessageId"],
                    "deleted":done.ok().map(|v| v["deleted"] == true)}));
            }
            d["discarded_native_items"] = json!(out);
        }
        let q = c.request("thread/queue/list", list).await?;
        let t = if interrupt { c.thread(&s.thread_id, true).await? } else { Value::Null };
        // A plain stop reads only the bounded latest-turn summary, and only with input queued.
        let last = if interrupt || q["data"].as_array().is_none_or(Vec::is_empty) {
            Value::Null
        } else {
            let summary = json!({"threadId":s.thread_id,"itemsView":"summary","sortDirection":"desc","limit":1});
            c.request("thread/turns/list", summary).await?
        };
        anyhow::Ok((c, q, t, last))
    }
    .await;
    let (mut c, q, t, last) = match checked {
        Err(_) if plain => return Ok(false),
        other => other?,
    };
    let turns = t["turns"].as_array().cloned().unwrap_or_default();
    let paused = last["data"][0]["status"] == "interrupted";
    let ids: Vec<&Value> = q["data"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|i| &i["clientUserMessageId"])
        .collect();
    ensure!(
        ids.is_empty() || !(interrupt || paused),
        "QUEUED_INPUT: queued input {} would be stranded (Codex never starts queued input after an interrupted turn); run api cancel on it or stop with --discard-queued",
        json!(ids)
    );
    let turn = turns.iter().rfind(|t| t["status"] == "inProgress");
    if let Some(turn) = turn.filter(|_| interrupt) {
        c.request(
            "turn/interrupt",
            json!({"threadId":s.thread_id,"turnId":turn["id"]}),
        )
        .await?;
        return Ok(true);
    }
    Ok(false)
}
fn operation(paths: &Paths, j: external::Job) -> Result<Value> {
    let id = catalog::list(paths)?
        .into_iter()
        .find(|s| {
            ops::holds(&s.provider, |f| f.supervised) && s.conversation_id == j.source.thread_id
        })
        .map(|s| s.id);
    Ok(
        json!({"id":j.id,"source_session_id":id,"kind":j.kind,"phase":j.phase,"detail":j.detail,
        "confirmation_seq":j.confirmation_seq,"source_account_id":format!("codex:{}",j.source.account),
        "target_account_id":format!("codex:{}",j.target),"provider_conversation_id":j.source.thread_id,
        "created_at":j.created_at,
        "can_cancel":external::can_cancel_move(&j),
        "can_recover": crate::background::worker_stopped(&paths.root.join(layout::HANDOFF_JOBS).join(format!("{}.worker-lock", j.id)))? && (j.phase == "failed" || j.worker_stopped()),
        "can_respond":j.phase.starts_with("awaiting_"),
        "non_steering":j.non_steering,
        "pane_closed":j.pane_closed.unwrap_or(false),"pane_close_reason":j.pane_close_reason,
        "reap":j.reap,"retirement":j.retirement,"pid":j.source.pid,"process_start":j.source.start_time}),
    )
}
fn managed_operation(paths: &Paths, id: &str) -> Result<external::Job> {
    let job = external::jobs(paths)?
        .into_iter()
        .find(|j| j.id == id)
        .context("OPERATION_NOT_FOUND")?;
    ensure!(job.non_steering, "OPERATION_NOT_MANAGED");
    Ok(job)
}

/// Conservative preference policy, separate from permission to explicitly launch.
pub fn account_prefill(a: &Value, now: i64, stale_seconds: u64) -> Value {
    let usage = &a["usage"];
    let mut until = usage["observed_at"]
        .as_i64()
        .unwrap_or(0)
        .saturating_add(stale_seconds as i64)
        .min(now + 5);
    let mut reason = if a["selectable"] != true {
        Some("ACCOUNT_UNAVAILABLE")
    } else if a["usage_fresh"] != true {
        Some("USAGE_STALE")
    } else {
        None
    };
    if a["switch_thresholds"]["needs_plan_review"] != false {
        reason = Some("LIMITS_UNVERIFIED");
    }
    for (window, limit) in [("short", "short_percent"), ("weekly", "weekly_percent")] {
        if !usage[window].is_null() {
            until = until.min(usage[window]["resets_at"].as_i64().unwrap_or(0));
            if !usage[window]["used_percent"]
                .as_f64()
                .zip(a["switch_thresholds"][limit].as_f64())
                .is_some_and(|(used, ceiling)| used.is_finite() && used < ceiling)
            {
                reason = Some("LIMIT_REACHED");
            }
        }
    }
    if usage["exhausted"] == true
        || usage["ordinary_usage_allowed"] == false
        || usage["spend_control_reached"] == true
    {
        reason = Some("ALLOWANCE_UNAVAILABLE");
    }
    if until <= now {
        reason = Some("USAGE_STALE");
    }
    json!({"eligible":reason.is_none(),"reason":reason,"observed_at":now,"valid_until":until})
}
#[cfg(test)]
mod tests;

/// Contract 1.40.0: agent-originated sends reach live Claude sessions through
/// Claude Code's cross-session messaging (`delivery:"native"`, `origin:"agent"`).
fn native_delivery_capability() -> Value {
    use provider::claude::native_peer as peer;
    json!({"since_contract":"1.40.0","version":1,"providers":["claude"],
        "request_fields":{"origin":["operator","agent"],"delivery":["auto","native","peer_message","terminal_input","hosted_stream_json"]},
        "selection":{"operator_auto":"terminal_input_before_peer_message","agent_auto":"native_then_terminal_input",
            "native":"native_then_terminal_input","peer_message":"native_only"},
        "fallback":{"to":"terminal_input","only_before_any_byte_was_written":true,"never_both":true,"receipt_field":"native_fallback",
            "modes":["submit","steer"],"queue_and_interrupt":"native_only"},
        "protocol":{"peer_protocol":peer::PEER_PROTOCOL,"msg_v":peer::MSG_V,"verified_versions":peer::VERIFIED_VERSIONS,
            "max_frame_bytes":peer::MAX_FRAME_BYTES,"status_window_seconds":peer::STATUS_WINDOW.as_secs(),
            "reply_socket":"receiver_socket_directory_named_pid_dash_8hex","auth_line":"not_needed_on_linux_tokens_never_read"},
        "launch":{"setting":"crossSessionInbound","value":"accept","via":"--settings","kept_when_account_sets":["hold","refuse"]},
        "receipt":{"states":["native_accepted","held","refused","expired","delivery_unknown","rejected"],
            "evidence":["transcript_anchor","peer_status_delivered","transport_accepted_silent"],
            "silent_accept_is_not_proof_of_reading":true},
        "idle_notice":"claude_idle_notify",
        "origin_detection":{"since_contract":"1.41.0","when":"origin_omitted","agent_if":"caller_process_tree_contains_a_live_session_attachment","receipt_field":"origin_source","values":["explicit","detected","default"]}})
}
