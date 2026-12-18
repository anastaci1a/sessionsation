//! Account-aware Codex lifecycle, independent of terminal placement.
use crate::background::SpawnReaped as _;
pub(crate) use crate::terminal::{shell_quote, tmux};
use crate::{
    config::LaunchPermissions,
    daemon,
    paths::{Paths, atomic_write, prepared_dir, private_dir, validate_name},
    proc::identity::{Pidfd, Stat as ProcessInfo, alive, gone, stat as process_info},
    provider::claude::stop::Stopped,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    os::unix::{ffi::OsStrExt, fs::OpenOptionsExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Instance {
    /// Presentation-only tmux row; never accepted by Codex lifecycle workers.
    #[serde(default)]
    pub tmux_only: bool,
    #[serde(default)]
    pub tmux_dead: bool,
    #[serde(default)]
    pub display_name: String,
    /// Unix milliseconds; explicit opens, with tmux attachment time as migration fallback.
    #[serde(default)]
    pub last_accessed: Option<i64>,
    #[serde(default)]
    pub archived: bool,
    #[serde(default)]
    pub inactive: bool,
    #[serde(default)]
    pub account: String,
    /// Signed-in enrolled nickname, independent of CODEX_HOME provenance.
    #[serde(default)]
    pub display_account: Option<String>,
    #[serde(default)]
    pub block_reason: Option<String>,
    #[serde(default)]
    pub activity: Activity,
    /// Content-free turn facts behind the public `live_activity` row field.
    #[serde(default)]
    pub turn_facts: Option<crate::live_activity::TurnFacts>,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub shared_server: bool,
    /// Contract 1.71.3: the shared app-server serving this conversation (pid, /proc start time),
    /// from the control socket's peer credentials; observed, never persisted.
    #[serde(skip)]
    pub server: Option<(u32, u64)>,
    #[serde(default)]
    pub move_id: Option<String>,
    pub pane: String,
    pub tmux_session: String,
    pub pid: u32,
    #[serde(default)]
    pub start_time: u64,
    pub cwd: String,
    pub thread_id: String,
    pub rollout: PathBuf,
    pub home: PathBuf,
    pub binary: String,
    pub resume_options: Vec<String>,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Activity {
    Idle,
    Busy,
    #[default]
    Unknown,
    Inactive,
}
impl Instance {
    pub fn needs_prefix(&self) -> bool {
        !self.tmux_only
            && !self.inactive
            && !self.pane.starts_with("herdr/")
            && !self.tmux_session.starts_with("codex-")
    }
    pub fn key(&self) -> String {
        if self.tmux_only {
            return format!("tmux:{}", self.pane);
        }
        if self.archived {
            use sha2::{Digest, Sha256};
            let home = format!(
                "{:x}",
                Sha256::digest(self.home.as_os_str().as_encoded_bytes())
            );
            return format!("archive:{}:{}", &home[..16], self.thread_id);
        }
        if self.inactive {
            format!("thread:{}", self.thread_id)
        } else {
            format!("pane:{}", self.pane)
        }
    }
    /// The row's key, or the exact thread id after `thread:`.
    pub fn matches_key(&self, key: &str) -> bool {
        self.key() == key || key.strip_prefix("thread:") == Some(self.thread_id.as_str())
    }
}
pub fn activity_detail(activity: Activity) -> &'static str {
    match activity {
        Activity::Idle => "Codex is idle. Select an account to move this conversation.",
        Activity::Busy => {
            "Codex is working. Moving requires sending a pause request, then waits for the turn and background work to stop."
        }
        Activity::Unknown => {
            "Checking activity. You can queue a move; the source stays running until its state is verified."
        }
        Activity::Inactive => "Saved conversation. Moving opens it in a new tmux session.",
    }
}
pub fn reason_detail(reason: Option<&str>) -> &'static str {
    match reason {
        Some("unknown") => {
            "The saved working directory is missing. Restore that directory before resuming this conversation."
        }
        Some("busy") => {
            "Another process still has this history open. The move waits for that writer to release it."
        }
        Some("unfinished") => {
            "The saved turn did not finish normally. You can resume its recorded history after acknowledging that pending work may need review."
        }
        Some("diverged") => {
            "The accounts contain different histories for this conversation. The switcher will preserve both copies rather than overwrite newer work."
        }
        Some("moving") => {
            "A move is already queued for this conversation. Select it to see its progress."
        }
        _ => "Saved conversation. Moving opens it in a new tmux session.",
    }
}
pub(crate) fn rollout_turn_facts(path: &Path) -> Option<crate::live_activity::TurnFacts> {
    let tail = tail_window(File::open(path).ok()?)?;
    let events: Vec<Value> = BufReader::new(&tail[..])
        .lines()
        .map_while(Result::ok)
        .filter_map(|line| serde_json::from_str(&line).ok())
        .collect();
    Some(crate::live_activity::facts_from_events(&events))
}
fn rollout_activity(path: &Path) -> Activity {
    let Ok(file) = File::open(path) else {
        return Activity::Unknown;
    };
    activity_from_tail(file)
}
const ACTIVITY_TAIL_BYTES: u64 = 64 * 1024;
/// The last `ACTIVITY_TAIL_BYTES` of a rollout without a leading partial record.
/// `None` when the window has no complete record boundary or cannot be read.
fn tail_window(mut reader: impl Read + Seek) -> Option<Vec<u8>> {
    let length = reader.seek(SeekFrom::End(0)).ok()?;
    let start = length.saturating_sub(ACTIVITY_TAIL_BYTES);
    reader.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    reader
        .take(ACTIVITY_TAIL_BYTES)
        .read_to_end(&mut bytes)
        .ok()?;
    // The window may start inside JSON or a UTF-8 sequence. Discard that first
    // partial record; with no record boundary stay unknown rather than trusting
    // an old idle event outside the bounded window.
    if start > 0 {
        let end = bytes.iter().position(|b| *b == b'\n')?;
        bytes.drain(..=end);
    }
    Some(bytes)
}
fn activity_from_tail(reader: impl Read + Seek) -> Activity {
    let Some(tail) = tail_window(reader) else {
        return Activity::Unknown;
    };
    let mut activity = Activity::Unknown;
    for line in BufReader::new(&tail[..]).lines() {
        let Ok(value) = line
            .map_err(anyhow::Error::from)
            .and_then(|line| Ok(serde_json::from_str::<Value>(&line)?))
        else {
            activity = Activity::Unknown;
            continue;
        };
        match rollout_scan::turn_edge(&value) {
            Some("task_started") => activity = Activity::Busy,
            Some(_) => activity = Activity::Idle,
            None => {}
        }
    }
    activity
}

/// Add live server state without starting another app-server or loading threads.
pub async fn discover(paths: &Paths) -> Result<Vec<Instance>> {
    discover_mode(paths, true, false).await
}
pub async fn live_sessions(paths: &Paths) -> Result<Vec<Instance>> {
    discover_mode(paths, false, false).await
}
pub(crate) async fn discover_catalog(paths: &Paths) -> Result<Vec<Instance>> {
    discover_mode(paths, true, true).await
}
async fn discover_mode(
    paths: &Paths,
    include_inactive: bool,
    include_archived: bool,
) -> Result<Vec<Instance>> {
    let mut result = match inventory_complete(paths, include_inactive, false, include_archived) {
        Ok(items) => items,
        Err(error) => {
            let mut live = instances()?;
            let state = crate::store::load_state_snapshot(paths).ok();
            for i in &mut live {
                i.account = account_for_home(paths, &i.home);
                i.display_account =
                    display_account_for_home(paths, &i.home, &i.account, state.as_ref());
                i.warnings
                    .push(format!("Saved-history discovery is incomplete: {error}"));
            }
            live
        }
    };
    if include_archived {
        // Public inventory is not a readiness check. Bound optional native
        // enrichment across every account and saved writer, retaining the
        // positively discovered process/history facts if a provider is slow.
        if tokio::time::timeout(
            crate::timing::budget(std::time::Duration::from_secs(5)),
            enrich_native(paths, &mut result),
        )
        .await
        .is_err()
        {
            for source in &mut result {
                source.warnings.push("Native inventory enrichment exceeded its 5-second budget; process/history discovery is retained. Use observe for evidenced readiness.".into());
            }
        }
    } else {
        enrich_native(paths, &mut result).await;
    }
    let live: std::collections::BTreeSet<_> = result
        .iter()
        .filter(|i| !i.inactive)
        .map(|i| i.thread_id.clone())
        .collect();
    result.retain(|i| !i.inactive || !live.contains(&i.thread_id));
    catalog::decorate(paths, &mut result)?;
    if include_inactive {
        for pending in deletion::pending(paths)? {
            if !result.iter().any(|s| s.thread_id == pending.thread_id) {
                result.push(pending);
            }
        }
    }
    access::sort(paths, &mut result)?;
    Ok(result)
}

fn warn_native(result: &mut [Instance], home: &Path, error: &anyhow::Error) {
    for source in result
        .iter_mut()
        .filter(|s| !s.inactive && crate::alias::same_path(&s.home, home))
    {
        source.warnings.push(format!("Native inventory metadata was not observed: {error:#}. Process/history discovery is retained; this read sent no input."));
    }
}

/// The app-server thread of the pane `result[index]` in `home`: its exact
/// thread id, else the one top-level thread whose cwd equals the pane's (when no
/// other pane of that home has the same cwd), with its rollout under
/// `<home>/sessions`. Root alias: a long-lived app-server reports the old
/// spelling of its home, rollout and cwd, so all three compare through the alias.
pub(crate) fn match_app_server_thread<'a>(
    result: &[Instance],
    index: usize,
    home: &Path,
    threads: &'a [Value],
) -> Option<(&'a Value, String, PathBuf)> {
    let source = &result[index];
    let exact = threads
        .iter()
        .find(|t| t["id"].as_str() == Some(source.thread_id.as_str()));
    let matched = if exact.is_some() {
        exact
    } else if source.thread_id.is_empty() {
        let same_panes = result
            .iter()
            .filter(|p| {
                !p.inactive
                    && crate::alias::same_path(&p.home, home)
                    && crate::alias::same_str(&p.cwd, &source.cwd)
            })
            .count();
        let matches: Vec<_> = threads
            .iter()
            .filter(|t| {
                t["cwd"]
                    .as_str()
                    .is_some_and(|c| crate::alias::same_str(c, &source.cwd))
                    && t["parentThreadId"].is_null()
            })
            .collect();
        (same_panes == 1 && matches.len() == 1).then(|| matches[0])
    } else {
        None
    }?;
    let id = matched["id"]
        .as_str()
        .filter(|id| uuid::Uuid::parse_str(id).is_ok())?
        .to_owned();
    let path = matched["path"]
        .as_str()
        .map(PathBuf::from)
        .or_else(|| rollout_by_thread(home, &id).ok().flatten())
        .filter(|p| crate::alias::starts_with(p, &home.join("sessions")))?;
    Some((matched, id, path))
}

async fn enrich_native(paths: &Paths, result: &mut [Instance]) {
    let homes: std::collections::BTreeSet<_> = result
        .iter()
        .filter(|i| !i.inactive)
        .map(|i| i.home.clone())
        .collect();
    for home in homes {
        let mut control = match crate::control::Control::connect(&home).await {
            Ok(control) => control,
            Err(error) => {
                warn_native(result, &home, &error);
                continue;
            }
        };
        let candidates: Vec<_> = result
            .iter()
            .filter(|i| !i.inactive && crate::alias::same_path(&i.home, &home))
            .collect();
        let selected = candidates
            .iter()
            .all(|i| !i.thread_id.is_empty())
            .then(|| candidates.iter().map(|i| i.thread_id.clone()).collect());
        let server = control.server();
        let threads = match control.loaded_matching(selected.as_ref()).await {
            Ok(threads) => {
                // Contract 1.49.0: the loaded threads carry their model and effort.
                crate::session_model::record_codex_threads(paths, &threads);
                threads
            }
            Err(error) => {
                warn_native(result, &home, &error);
                continue;
            }
        };
        for index in 0..result.len() {
            if result[index].inactive || !crate::alias::same_path(&result[index].home, &home) {
                continue;
            }
            let Some((thread, id, path)) = match_app_server_thread(result, index, &home, &threads)
            else {
                continue;
            };
            let id = id.as_str();
            let source = &mut result[index];
            if source.thread_id.is_empty() {
                source.warnings.push("The server conversation was matched by its unique working directory. Check the conversation ID and directory before confirming the move.".into());
            }
            source.thread_id = id.into();
            source.rollout = path;
            source.shared_server = true;
            source.server = server;
            if let Some(cwd) = thread["cwd"].as_str() {
                source.cwd = cwd.into();
            }
            let state = control.state_of(id, thread.clone()).await;
            source.activity = match state["status"]["type"].as_str() {
                Some("idle") => Activity::Idle,
                Some("active") => Activity::Busy,
                Some("systemError") if crate::control::confirmed_quiescent(&state, false) => {
                    Activity::Idle
                }
                _ => Activity::Unknown,
            };
            let mut facts = source.turn_facts.clone().unwrap_or_default();
            crate::live_activity::overlay_thread(
                &mut facts,
                &state["status"],
                state["turns"].as_array().and_then(|t| t.last()),
            );
            source.turn_facts = Some(facts);
            if source.move_id.is_none() {
                source.detail = if state["status"]["type"] == "systemError"
                    && source.activity == Activity::Idle
                {
                    "Codex's last turn failed and ended. Moving is available; no more work will be sent to this account."
                } else {
                    activity_detail(source.activity)
                }
                .into();
            }
        }
    }
    // An app-server may retain an idle history writer after its terminal exits.
    // The normal saved-resume worker can unload it safely; a writable descriptor
    // alone must not make that recovery permanently inaccessible in the UI.
    for source in result
        .iter_mut()
        .filter(|s| s.inactive && s.block_reason.as_deref() == Some("busy"))
    {
        if let Ok(mut control) = crate::control::Control::connect(&source.home).await
            && let Ok(thread) = control.thread_for_state(&source.thread_id).await
            && thread["id"] == source.thread_id
            && thread["path"]
                .as_str()
                .is_some_and(|p| crate::alias::same_path(Path::new(p), &source.rollout))
            && crate::control::confirmed_quiescent(&thread, false)
        {
            source.shared_server = true;
            source.block_reason = Some("unfinished".into());
            source.detail = "The terminal exited but its idle provider still holds the saved history. Explicit resume can reattach it or safely transfer it to another account; unfinished work needs review.".into();
        }
    }
}

/// Versioned menu-facing snapshot. Discovery never starts a Codex turn.
pub async fn sessions_snapshot(paths: &Paths, include_inactive: bool) -> Result<Value> {
    let items = discover_mode(paths, include_inactive, false).await?;
    Ok(snapshot(items))
}
fn snapshot(items: Vec<Instance>) -> Value {
    let sessions = items
        .into_iter()
        .map(|i| {
            let mut value = serde_json::to_value(&i).expect("serializable instance");
            value["id"] = json!(i.key());
            value["kind"] = json!(if i.tmux_only { "tmux" } else { "codex" });
            value["needs_prefix"] = json!(i.needs_prefix());
            value["name"] = json!(catalog::label(&i));
            value["lifecycle"] = json!(if i.tmux_dead {
                "exited"
            } else if i.inactive {
                "inactive"
            } else {
                "live"
            });
            value["selectable"] = json!(true);
            value
        })
        .collect::<Vec<_>>();
    json!({"schema_version":1,"observed_at":daemon::now(),"sessions":sessions})
}
/// How long a queued stop (`terminate`) may wait for the session to become idle. An
/// interrupted client must not leave a stop that fires at some much later idle moment.
pub const TERMINATE_WAIT_SECONDS: i64 = 1800;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Job {
    /// Explicit new HERDR terminal for a saved-session transfer. Older jobs have none.
    #[serde(default)]
    pub resume_destination: Option<String>,
    /// Explicit saved-session destination; source.cwd remains the rollback location.
    #[serde(default)]
    pub resume_directory: Option<PathBuf>,
    #[serde(default)]
    pub non_steering: bool,
    pub id: String,
    #[serde(default = "default_job_kind")]
    pub kind: String,
    pub source: Instance,
    pub target: String,
    pub phase: String,
    pub detail: String,
    #[serde(default)]
    pub source_lease_released: bool,
    #[serde(default)]
    pub pause_approved: bool,
    #[serde(default)]
    pub risks_approved: bool,
    #[serde(default)]
    pub unfinished_history_confirmed: bool,
    #[serde(default)]
    pub pause_delivery: String,
    #[serde(default)]
    pub resume_after_move: bool,
    /// Written before delivery; an uncertain request must never be replayed.
    #[serde(default)]
    pub continuation_delivery: String,
    #[serde(default)]
    pub continuation_turn_id: Option<String>,
    /// Public summary evidence only; acceptance is not execution.
    #[serde(default)]
    pub continuation_observation: String,
    #[serde(default)]
    pub source_archived: bool,
    #[serde(default)]
    pub created_at: i64,
    /// Unix seconds after which a `terminate` still waiting for idle gives up
    /// without stopping anything; 0 on journals written before this field.
    #[serde(default)]
    pub expires_at: i64,
    #[serde(default)]
    pub confirmation_seq: u64,
    #[serde(default)]
    pub acknowledged_risks: Vec<String>,
    #[serde(default)]
    pub target_loaded: bool,
    #[serde(default)]
    pub steered_turns: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub relocation: Option<relocation::Relocation>,
    /// Saved before unloading, so recovery can unarchive every member without reopening it.
    #[serde(default)]
    pub termination_threads: Vec<String>,
    /// Content hashes only; private conversation text never enters the job journal.
    #[serde(default)]
    pub history_checks: Vec<history::HistoryCheck>,
    #[serde(default)]
    pub prepared_threads: Vec<String>,
    /// Explicit launch permissions of the queuing command; None uses the setting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permissions: Option<LaunchPermissions>,
    /// Terminate: close the recorded pane after the verified stop; the outcome is journaled.
    #[serde(default)]
    pub close_pane: bool,
    #[serde(default)]
    pub pane_closed: Option<bool>,
    #[serde(default)]
    pub pane_close_reason: Option<String>,
    /// 1.78.0: a terminate's generation reap (the public `reap` object).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reap: Option<Value>,
    /// 1.78.0: a retirement stop's launch, bound at the retirement's admission (an explicit
    /// `{"launch":null}` when unbound); the worker reaps only that launch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) retire_launch: Option<retire::Bound>,
    /// 1.78.0: the retirement this stop belongs to (`{id, succeeds, session, generation}`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retirement: Option<Value>,
    /// 1.73.12: the question (phase, text) an answer restarted this worker for; not journaled.
    #[serde(skip)]
    pub resumed: Option<(String, String)>,
    /// 1.73.13: read `failed` by [`jobs`] because its worker is gone; the journal is unfinished.
    #[serde(skip)]
    pub stalled: bool,
}
fn default_job_kind() -> String {
    "account".into()
}

#[derive(Clone, Copy, Default)]
pub struct MoveOptions {
    pub pause: bool,
    pub accept_risks: bool,
    /// Terminate only: close the session's HERDR pane once the stop is verified.
    pub close_pane: bool,
}
impl MoveOptions {
    pub fn new(pause: bool, accept_risks: bool, close_pane: bool) -> Self {
        Self {
            pause,
            accept_risks,
            close_pane,
        }
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Binding {
    pid: u32,
    start_time: u64,
    home: PathBuf,
    thread: String,
}
fn binding_path(paths: &Paths, pane: &str) -> Result<PathBuf> {
    let name = pane.strip_prefix('%').context("invalid tmux pane ID")?;
    ensure!(
        name.bytes().all(|b| b.is_ascii_digit()) && !name.is_empty(),
        "invalid tmux pane ID"
    );
    Ok(prepared_dir(paths.root.join(crate::layout::MANAGED_PANES))?.join(format!("{name}.json")))
}
fn bind_pane(paths: &Paths, pane: &str, pid: u32, home: &Path, thread: &str) -> Result<()> {
    let binding = Binding {
        pid,
        start_time: process_info(pid)?.start_time,
        home: home.to_path_buf(),
        thread: thread.into(),
    };
    if pane.starts_with("herdr/") {
        return hosting::bind(paths, pane, binding);
    }
    crate::record::store(&binding_path(paths, pane)?, &binding)?;
    let name = tmux(&["display-message", "-p", "-t", pane, "#{session_name}"])?;
    catalog::remember_name(paths, thread, &name)
}

fn rollout_for(pid: u32) -> Result<Option<(String, PathBuf, PathBuf)>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(format!("/proc/{pid}/fd"))? {
        let entry = entry?;
        let Ok(path) = fs::read_link(entry.path()) else {
            continue;
        };
        let Some(parent) = path.parent() else {
            continue;
        };
        if !path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("rollout-") && n.ends_with(".jsonl"))
        {
            continue;
        }
        let Some(sessions) = path
            .ancestors()
            .find(|p| p.file_name().is_some_and(|n| n == "sessions"))
        else {
            continue;
        };
        ensure!(parent.starts_with(sessions), "rollout outside sessions");
        let home = sessions
            .parent()
            .context("invalid Codex home")?
            .to_path_buf();
        let meta = session_meta(&path)?;
        let id = meta["id"]
            .as_str()
            .context("rollout has no thread ID")?
            .to_owned();
        if !meta["source"].is_object() {
            found.push((id, path, home));
        }
    }
    found.sort();
    found.dedup();
    Ok((found.len() == 1).then(|| found.remove(0)))
}
/// This process's own Codex home (`CODEX_HOME`, else `~/.codex`), when it canonicalizes.
fn own_home() -> Option<PathBuf> {
    let home = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".codex")))?;
    crate::alias::canonical(&home).ok()
}
/// The (alias-aware canonical) `CODEX_HOME` a Codex process runs with.
pub fn process_home(pid: u32) -> Result<PathBuf> {
    // Contract 1.77.0: an agent process's environment is agent-controlled; never a home.
    let raw = crate::proc::own_environ(pid)?;
    let vars = raw.split(|b| *b == 0);
    let home = vars.clone().find_map(|v| v.strip_prefix(b"CODEX_HOME="));
    let path = match home {
        Some(value) => PathBuf::from(std::ffi::OsStr::from_bytes(value)),
        None => {
            let user_home = vars
                .clone()
                .find_map(|v| v.strip_prefix(b"HOME="))
                .context("Codex process has no home")?;
            PathBuf::from(std::ffi::OsStr::from_bytes(user_home)).join(".codex")
        }
    };
    ensure!(path.is_absolute(), "Codex home is not absolute");
    // Root alias: an app-server started with the old CODEX_HOME spelling is this home.
    Ok(crate::alias::canonical(&path)?)
}
fn resumed_thread(pid: u32) -> Result<Option<String>> {
    Ok(parse_launch(&process_args(pid)?).thread)
}
pub(crate) fn rollout_by_thread(home: &Path, thread: &str) -> Result<Option<PathBuf>> {
    let mut files = Vec::new();
    collect_rollouts(&home.join("sessions"), &mut files)?;
    let mut matches = files.into_iter().filter(|path| {
        path.file_name()
            .is_some_and(|name| name.to_string_lossy().contains(thread))
            && session_meta(path).is_ok_and(|m| m["id"] == thread)
    });
    let first = matches.next();
    ensure!(
        matches.next().is_none(),
        "ambiguous rollout for resumed thread"
    );
    Ok(first)
}
fn process_args(pid: u32) -> Result<Vec<String>> {
    let raw = fs::read(format!("/proc/{pid}/cmdline"))?;
    let args: Vec<String> = raw
        .split(|b| *b == 0)
        .filter(|b| !b.is_empty())
        .map(|b| String::from_utf8(b.to_vec()))
        .collect::<std::result::Result<_, _>>()?;
    Ok(args)
}
#[derive(Default)]
struct Launch {
    binary: String,
    options: Vec<String>,
    thread: Option<String>,
    omitted: bool,
    cwd: Option<String>,
    prompt: Vec<String>,
}
fn parse_launch(args: &[String]) -> Launch {
    let mut launch = Launch {
        binary: args.first().cloned().unwrap_or_else(|| "codex".into()),
        ..Launch::default()
    };
    let mut options = Vec::new();
    let mut i = 1;
    let mut resume = false;
    while i < args.len() {
        let (flag, inline) = args[i]
            .split_once('=')
            .map_or((args[i].as_str(), None), |(a, b)| (a, Some(b)));
        if flag == "resume" {
            resume = true;
            i += 1;
            continue;
        }
        if resume && uuid::Uuid::parse_str(flag).is_ok() {
            launch.thread = Some(flag.into());
            i += 1;
            continue;
        }
        if matches!(flag, "--last" | "--all" | "--include-non-interactive") {
            i += 1;
            continue;
        }
        if flag == "--remote" {
            i += if inline.is_some() { 1 } else { 2 };
            continue;
        }
        if [
            "--dangerously-bypass-approvals-and-sandbox",
            "--yolo",
            "--dangerously-bypass-hook-trust",
            "--oss",
            "--full-auto",
            "--approve-for-me",
            "--no-alt-screen",
            "--no-daemon",
            "--search",
        ]
        .contains(&flag)
        {
            options.push(
                if flag == "--yolo" {
                    "--dangerously-bypass-approvals-and-sandbox"
                } else {
                    flag
                }
                .to_owned(),
            );
            i += 1;
        } else if [
            "-m",
            "--model",
            "-s",
            "--sandbox",
            "-a",
            "--ask-for-approval",
            "-p",
            "--profile",
            "-c",
            "--config",
            "--enable",
            "--disable",
            "--add-dir",
            "--local-provider",
            "-C",
            "--cd",
        ]
        .contains(&flag)
        {
            let value = inline.or_else(|| args.get(i + 1).map(String::as_str));
            if let Some(value) = value {
                if matches!(flag, "-C" | "--cd") {
                    launch.cwd = Some(value.to_owned());
                } else {
                    options.extend([flag.to_owned(), value.to_owned()]);
                }
            } else {
                launch.omitted = true;
            }
            i += if inline.is_some() { 1 } else { 2 };
        } else {
            // Initial prompts are already in the history. Unknown switches need
            // acknowledgement, but must not hide a live session from the chooser.
            launch.omitted |= flag.starts_with('-');
            if !flag.starts_with('-') {
                launch.prompt.push(args[i].clone());
            }
            i += 1;
        }
    }
    launch.options = options;
    launch
}
/// Read-only native file facts; never substitute mtime for conversation creation.
pub(crate) fn history_file_details(path: &Path) -> Value {
    let meta = session_meta(path).ok();
    json!({"conversation_created_at":meta.as_ref().and_then(|m|m["timestamp"].as_str()),
        "history_file_bytes":fs::metadata(path).ok().filter(|m|m.is_file()).map(|m|m.len())})
}
pub(crate) fn session_meta(path: &Path) -> Result<Value> {
    let file = File::open(path)?;
    let mut line = String::new();
    BufReader::new(file).read_line(&mut line)?;
    let value: Value = serde_json::from_str(&line)?;
    ensure!(value["type"] == "session_meta", "rollout metadata missing");
    Ok(value["payload"].clone())
}
pub fn instances() -> Result<Vec<Instance>> {
    let text = tmux(&[
        "list-panes",
        "-a",
        "-F",
        "#{session_name}\t#{pane_id}\t#{pane_pid}\t#{pane_current_command}\t#{pane_current_path}\t#{pane_dead}",
    ])?;
    let mut result = Vec::new();
    for row in text.lines() {
        let fields: Vec<_> = row.split('\t').collect();
        if fields.len() != 6
            || fields[3] != crate::provider::codex::PROCESS_NAME
            || fields[5] != "0"
        {
            continue;
        }
        let Ok(pane_pid) = fields[2].parse::<u32>() else {
            continue;
        };
        let is_codex = |pid| {
            process_args(pid).is_ok_and(|args| {
                args.first().is_some_and(|a| {
                    Path::new(a)
                        .file_name()
                        .is_some_and(|n| n == crate::provider::codex::PROCESS_NAME)
                }) && !args.iter().any(|a| a == "app-server")
            })
        };
        let pid = if is_codex(pane_pid) {
            pane_pid
        } else {
            child_processes(pane_pid)
                .unwrap_or_default()
                .into_iter()
                .find(|p| is_codex(p.pid))
                .map_or(pane_pid, |p| p.pid)
        };
        let Ok(info) = process_info(pid) else {
            continue;
        };
        // Contract 1.77.0: an agent-uid Codex is a sandboxed session's, served by its own home.
        if !crate::proc::own_process(pid) {
            continue;
        }
        let mut reason: Option<String> = None;
        let home = process_home(pid).unwrap_or_default();
        let discovered = rollout_for(pid).ok().flatten().or_else(|| {
            let thread = resumed_thread(pid).ok().flatten()?;
            let rollout = rollout_by_thread(&home, &thread).ok().flatten()?;
            Some((thread, rollout, home.clone()))
        });
        let (mut thread_id, rollout, home) = match discovered {
            Some(found) => found,
            None => {
                reason = Some("unknown".into());
                (String::new(), PathBuf::new(), home)
            }
        };
        let launch = process_args(pid)
            .map(|args| parse_launch(&args))
            .unwrap_or_default();
        if thread_id.is_empty() {
            thread_id = launch.thread.clone().unwrap_or_default();
        }
        let mut warnings = Vec::new();
        if pid != pane_pid {
            warnings.push("Codex runs inside a shell wrapper. After Codex stops, that wrapper will be replaced to resume the conversation in the same pane.".into());
        }
        if launch.omitted {
            warnings.push("Some original launch switches are not supported on resume and will be omitted. Recorded permissions and conversation history are retained.".into());
        }
        let turn_facts = rollout_turn_facts(&rollout);
        let activity = rollout_activity(&rollout);
        let mut cwd = fs::read_link(format!("/proc/{pid}/cwd"))
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| fields[4].to_owned());
        if let Some(dir) = &launch.cwd {
            // raw-path: the process's own view of its cwd (a stored observation)
            cwd = fs::canonicalize(Path::new(&cwd).join(dir))
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| dir.clone());
        }
        result.push(Instance {
            activity,
            turn_facts,
            detail: if reason.is_some() { "Identifying the conversation in this pane. You can queue a move while identification completes.".into() } else { activity_detail(activity).into() },
            warnings,
            pane: fields[1].into(),
            tmux_session: fields[0].into(),
            pid,
            start_time: info.start_time,
            cwd,
            thread_id,
            rollout,
            home,
            binary: launch.binary,
            resume_options: launch.options,
            ..Default::default()
        });
    }
    result.sort_by(|a, b| {
        a.tmux_session
            .cmp(&b.tmux_session)
            .then(a.pane.cmp(&b.pane))
    });
    Ok(result)
}
pub fn host_instances(paths: &Paths) -> Result<Vec<Instance>> {
    let mut result = instances()?;
    result.extend(hosting::instances(paths)?);
    Ok(result)
}
pub(crate) fn home_has_processes(home: &Path, clients_only: bool) -> Result<bool> {
    for e in fs::read_dir("/proc")? {
        let e = e?;
        let Some(pid) = crate::proc::entry_pid(&e) else {
            continue;
        };
        if clients_only
            && process_args(pid).is_ok_and(|args| args.iter().any(|a| a == "app-server"))
        {
            continue;
        }
        if process_info(pid).is_ok_and(|i| !matches!(i.state, 'Z' | 'X'))
            && process_home(pid).is_ok_and(|h| crate::layout::same_home(&h, home))
        {
            return Ok(true);
        }
    }
    Ok(false)
}
pub fn all_instances(paths: &Paths) -> Result<Vec<Instance>> {
    inventory_complete(paths, true, false, false)
}
fn inventory_complete(
    paths: &Paths,
    include_inactive: bool,
    archived: bool,
    include_archived: bool,
) -> Result<Vec<Instance>> {
    let mut result = host_instances(paths)?;
    let state = crate::store::load_state_snapshot(paths).ok();
    for instance in &mut result {
        if instance.thread_id.is_empty() {
            if let Ok(binding) = binding_path(paths, &instance.pane)
                .and_then(|p| Ok(serde_json::from_slice::<Binding>(&fs::read(p)?)?))
            {
                if binding.pid == instance.pid
                    && binding.start_time == instance.start_time
                    && crate::layout::same_home(&binding.home, &instance.home)
                {
                    instance.thread_id = binding.thread.clone();
                    if let Some(path) = rollout_by_thread(&instance.home, &binding.thread)? {
                        instance.rollout = path;
                    }
                }
            }
        }
        instance.account = account_for_home(paths, &instance.home);
        instance.display_account =
            display_account_for_home(paths, &instance.home, &instance.account, state.as_ref());
    }
    if !include_inactive {
        mark_queued(paths, &mut result, archived)?;
        return Ok(result);
    }
    let open_histories = open_rollouts()?;
    // Completeness is decided after duplicate copies are reduced to the one
    // surviving copy per thread, from a bounded tail (see rollout_scan).
    let mut pending_completeness = std::collections::BTreeSet::new();
    let mut scans = rollout_scan::ScanCache::load(paths);
    let live: std::collections::BTreeSet<_> = result.iter().map(|i| i.thread_id.clone()).collect();
    let config = crate::store::load_config(paths)?;
    let mut homes: std::collections::BTreeSet<PathBuf> =
        result.iter().map(|i| i.home.clone()).collect();
    homes.extend(own_home());
    for job in jobs(paths)? {
        homes.insert(crate::layout::resolve_path(&job.source.home));
    }
    homes.extend(
        archiving::source_homes(paths)?
            .into_iter()
            .map(|h| crate::layout::resolve_path(&h)),
    );
    for (_, home) in crate::layout::codex_homes(&paths.root) {
        homes.insert(crate::alias::canonical(&home)?);
    }
    let preserved = preserved_homes(paths)?;
    homes.extend(preserved.iter().map(|(_, h)| h.clone()));
    if archived {
        result.clear();
    }
    let live_count = result.len();
    for home in homes {
        let account = account_for_home(paths, &home);
        let display_account = display_account_for_home(paths, &home, &account, state.as_ref());
        let mut files = Vec::new();
        collect_rollouts(
            &home.join(if archived {
                "archived_sessions"
            } else {
                "sessions"
            }),
            &mut files,
        )?;
        if !archived
            && (include_archived
                || preserved
                    .iter()
                    .any(|(_, h)| crate::alias::same_path(h, &home)))
        {
            collect_rollouts(&home.join("archived_sessions"), &mut files)?;
        }
        for rollout in files {
            let Ok(meta) = session_meta(&rollout) else {
                continue;
            };
            let Some(thread_id) = meta["id"].as_str() else {
                continue;
            };
            if uuid::Uuid::parse_str(thread_id).is_err() {
                continue;
            }
            if meta["source"].is_object() || (!archived && live.contains(thread_id)) {
                continue;
            }
            let relocated = relocation::saved_location(paths, thread_id);
            let cwd = relocated
                .as_deref()
                .unwrap_or_else(|| meta["cwd"].as_str().unwrap_or_default());
            // raw-path: open_rollouts holds the kernel and the logical spelling of each fd
            let block_reason = if open_histories.contains(&rollout) {
                Some("busy".into())
            } else if !Path::new(cwd).is_dir() {
                Some("unknown".into())
            } else {
                pending_completeness.insert(rollout.clone());
                None
            };
            result.push(Instance {
                archived: archived
                    || (include_archived
                        && !preserved
                            .iter()
                            .any(|(_, h)| crate::alias::same_path(h, &home))
                        && crate::alias::starts_with(&rollout, &home.join("archived_sessions"))),
                inactive: true,
                account: account.clone(),
                display_account: display_account.clone(),
                activity: Activity::Inactive,
                detail: reason_detail(block_reason.as_deref()).into(),
                block_reason,
                cwd: cwd.into(),
                thread_id: thread_id.into(),
                rollout,
                home: home.clone(),
                binary: config.codex_binary.clone(),
                ..Default::default()
            });
        }
    }
    let inactive = result.split_off(live_count);
    let mut latest: std::collections::BTreeMap<String, Instance> =
        std::collections::BTreeMap::new();
    for candidate in inactive {
        if !catalog::current_copy(paths, &candidate)? {
            continue;
        }
        let key = if archived {
            candidate.key()
        } else {
            candidate.thread_id.clone()
        };
        match latest.entry(key) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(candidate);
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                let previous = entry.get();
                if include_archived && previous.archived != candidate.archived {
                    if !candidate.archived {
                        entry.insert(candidate);
                    }
                    continue;
                }
                // Sizes first, then a streamed (and cached) prefix comparison:
                // the same decisions as comparing whole files in memory.
                let (new_len, old_len, prefix) =
                    scans.prefix(&candidate.rollout, &previous.rollout)?;
                let same = prefix && new_len == old_len;
                let new_extends_old = prefix && new_len > old_len;
                let old_extends_new = prefix && old_len >= new_len;
                let newer_copy = same
                    && fs::metadata(&candidate.rollout)?.modified()?
                        > fs::metadata(&previous.rollout)?.modified()?;
                if new_extends_old || newer_copy {
                    let mut replacement = candidate;
                    if previous.block_reason.as_deref() == Some("diverged") {
                        replacement.block_reason = Some("diverged".into());
                    }
                    entry.insert(replacement);
                } else if !old_extends_new {
                    entry.get_mut().block_reason = Some("diverged".into());
                }
            }
        }
    }
    for mut survivor in latest.into_values() {
        if survivor.block_reason.is_none()
            // raw-path: a set of rollouts from this same scan
            && pending_completeness.contains(&survivor.rollout)
            && !scans.complete(&survivor.rollout).unwrap_or(false)
        {
            survivor.block_reason = Some("unfinished".into());
            survivor.detail = reason_detail(survivor.block_reason.as_deref()).into();
        }
        result.push(survivor);
    }
    scans.save();
    result.sort_by(|a, b| {
        a.inactive
            .cmp(&b.inactive)
            .then(a.tmux_session.cmp(&b.tmux_session))
            .then(a.thread_id.cmp(&b.thread_id))
    });
    mark_queued(paths, &mut result, archived)?;
    Ok(result)
}
/// Annotate rows with the first conflicting job; saved rows without one get their detail.
fn mark_queued(paths: &Paths, result: &mut [Instance], archived: bool) -> Result<()> {
    let queued = jobs(paths)?;
    for instance in result {
        if let Some(job) = queued
            .iter()
            .find(|job| job_conflicts_with_source(paths, job, instance))
        {
            instance.move_id = Some(job.id.clone());
            instance.detail = job.detail.clone();
            if instance.inactive {
                instance.block_reason = Some("moving".into());
            }
        } else if instance.inactive {
            instance.detail = if archived {
                "Archived conversation retained on its original home. Open restores it without sending a prompt. If a newer copy is live, open that copy instead.".into()
            } else {
                reason_detail(instance.block_reason.as_deref()).into()
            };
        }
    }
    Ok(())
}
fn preserved_homes(paths: &Paths) -> Result<Vec<(String, PathBuf)>> {
    let mut homes = crate::account_deletion::preserved_homes(paths)?;
    homes.extend(archiving::restored_homes(paths)?);
    for (_, home) in &mut homes {
        *home = crate::layout::resolve_path(home);
    }
    Ok(homes)
}
pub(crate) fn account_for_home(paths: &Paths, home: &Path) -> String {
    let Ok(home) = crate::alias::canonical(home) else {
        return "unknown".into();
    };
    if let Ok(homes) = preserved_homes(paths)
        && let Some((name, _)) = homes
            .into_iter()
            .find(|(_, h)| crate::alias::same_path(h, &home))
    {
        return name;
    }
    for (name, candidate) in crate::layout::codex_homes(&paths.root) {
        if crate::alias::canonical(&candidate).is_ok_and(|candidate| candidate == home) {
            return name;
        }
    }
    "external".into()
}
fn display_account_for_home(
    paths: &Paths,
    home: &Path,
    account: &str,
    state: Option<&crate::model::State>,
) -> Option<String> {
    if account != "external" && account != "unknown" {
        return Some(account.to_owned());
    }
    if account != "external" {
        return None;
    }
    let identity = crate::identity::read_identity(home).ok()?;
    let mut matches = state?.accounts.values().filter(|candidate| {
        crate::provider::ops::facts(candidate.provider).supervised
            && !candidate.identity.is_empty()
            && candidate.identity == identity
            && paths
                .account(&candidate.name)
                .ok()
                .and_then(|enrolled_home| crate::identity::read_identity(&enrolled_home).ok())
                .is_some_and(|current| current == identity)
    });
    let nickname = matches.next()?.name.clone();
    matches.next().is_none().then_some(nickname)
}
fn collect_rollouts(dir: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        ensure!(!ty.is_symlink(), "symlink in rollout tree");
        if ty.is_dir() {
            collect_rollouts(&entry.path(), files)?;
        } else if entry.path().extension().is_some_and(|x| x == "jsonl") {
            files.push(entry.path());
        }
    }
    Ok(())
}
pub async fn run_account(paths: &Paths, account: &str, options: &[String]) -> Result<()> {
    run_account_thread(paths, account, None, options).await
}
/// The `--remote` URI of the Codex control socket in `home`.
fn control_uri(home: &Path) -> String {
    let socket = home.join("app-server-control/app-server-control.sock");
    format!("unix://{}", socket.display())
}
/// A control connection to `home` when `forced` or its socket exists; errors propagate.
async fn connect_available(home: &Path, forced: bool) -> Result<Option<crate::control::Control>> {
    if !(forced || crate::control::available(home)) {
        return Ok(None);
    }
    crate::control::Control::connect(home).await.map(Some)
}
/// A Codex request whose only parameter is `threadId`.
async fn thread_request(
    control: &mut crate::control::Control,
    method: &str,
    id: &str,
) -> Result<Value> {
    control.request(method, json!({"threadId":id})).await
}
/// Public queues need a same-name supervised, enabled account with `auth_required` false.
async fn require_account(paths: &Paths, name: &str) -> Result<()> {
    let status = daemon::call(paths, "status", json!({})).await?;
    ensure!(
        status["accounts"]
            .as_array()
            .is_some_and(|accounts| accounts.iter().any(|a| a["name"] == name
                && crate::provider::ops::supervised(a["provider"].as_str().unwrap_or("codex"))
                && a["enabled"] == true
                && a["auth_required"] == false)),
        "ACCOUNT_UNAVAILABLE"
    );
    Ok(())
}
pub async fn account_control(paths: &Paths, account: &str) -> Result<crate::control::Control> {
    crate::accounts::ensure_available(paths, crate::provider::ProviderId::Codex, account)?;
    match daemon::call_retry(paths, "account/prepare", json!({"name":account})).await {
        Ok(_) => crate::control::Control::connect(&paths.account(account)?).await,
        Err(error) if error.to_string().contains("poll in progress") => {
            bail!("account metadata poll is still finishing; retry shortly")
        }
        Err(error) => Err(error),
    }
}
pub async fn run_account_thread(
    paths: &Paths,
    account: &str,
    thread: Option<&str>,
    options: &[String],
) -> Result<()> {
    run_account_thread_guarded(paths, account, thread, options, None).await
}
pub async fn run_account_thread_guarded(
    paths: &Paths,
    account: &str,
    thread: Option<&str>,
    options: &[String],
    expected: Option<(&str, &str)>,
) -> Result<()> {
    run_account_thread_inner(
        paths,
        account,
        thread,
        options,
        expected,
        LaunchIntent::Standard,
    )
    .await
}
pub async fn run_account_new_named(
    paths: &Paths,
    account: &str,
    request: &str,
    name: &str,
) -> Result<()> {
    run_account_new_named_options(paths, account, request, name, &[]).await
}
pub async fn run_account_new_named_options(
    paths: &Paths,
    account: &str,
    request: &str,
    name: &str,
    options: &[String],
) -> Result<()> {
    run_account_thread_inner(
        paths,
        account,
        None,
        options,
        None,
        LaunchIntent::Creation(request, name),
    )
    .await
}
/// Start time of a process, for pid reuse checks.
pub(crate) use crate::proc::identity::start_time as process_start;
pub(crate) async fn run_account_resume_requested(
    paths: &Paths,
    account: &str,
    thread: &str,
    expected: (&str, &str),
    request: &str,
    directory: Option<&Path>,
) -> Result<()> {
    let options = directory
        .map(|d| vec!["-C".into(), d.to_string_lossy().into_owned()])
        .unwrap_or_default();
    run_account_thread_inner(
        paths,
        account,
        Some(thread),
        &options,
        Some(expected),
        LaunchIntent::Resume(request),
    )
    .await
}
pub(crate) use relocation::save_location as save_resume_directory;
enum LaunchIntent<'a> {
    Standard,
    Creation(&'a str, &'a str),
    Resume(&'a str),
    Recovery(&'a str),
}

pub(crate) async fn run_account_message_recovery(
    paths: &Paths,
    account: &str,
    thread: &str,
    expected: (&str, &str),
    request: &str,
) -> Result<()> {
    run_account_thread_inner(
        paths,
        account,
        Some(thread),
        &[],
        Some(expected),
        LaunchIntent::Recovery(request),
    )
    .await
}
pub(crate) use self::{
    recorded_permissions as recovery_permissions, rollout_by_thread as recovery_rollout,
};
pub(crate) fn reconcile_recovery_stop_intent(
    paths: &Paths,
    id: &str,
    expected: &str,
) -> Result<bool> {
    catalog::clear_stop_intent_if_matches(paths, id, Some(expected))
}
async fn run_account_thread_inner(
    paths: &Paths,
    account: &str,
    thread: Option<&str>,
    options: &[String],
    expected: Option<(&str, &str)>,
    intent: LaunchIntent<'_>,
) -> Result<()> {
    let creation = match intent {
        LaunchIntent::Creation(r, n) => Some((r, n)),
        _ => None,
    };
    let resumption = match intent {
        LaunchIntent::Resume(r) => Some(r),
        _ => None,
    };
    let recovery = match intent {
        LaunchIntent::Recovery(r) => Some(r),
        _ => None,
    };
    let material = recovery
        .map(|id| crate::messaging::recovery::launch_material(paths, id))
        .transpose()?;
    let options = material.as_ref().map_or(options, |(_, o)| o.as_slice());
    validate_name(account)?;
    // Contract 1.49.1: wait (bounded) for an account operation such as an archive; the
    // launch record says why while it waits. Nothing is started before this succeeds.
    let mut waited = false;
    let _account_operation =
        crate::accounts::launch_lock(paths, crate::provider::ProviderId::Codex, account, || {
            if let Some((request, _)) = creation {
                waited = true;
                crate::launch::note_account_wait(paths, request);
            }
        })
        .await?;
    if let (true, Some((request, _))) = (waited, creation) {
        crate::launch::clear_account_wait(paths, request);
    }
    crate::accounts::ensure_available(paths, crate::provider::ProviderId::Codex, account)?;
    if recovery.is_none() {
        daemon::ensure_started(paths).await?;
    }
    let status = daemon::call(paths, "status", json!({})).await?;
    ensure!(
        status["accounts"]
            .as_array()
            .is_some_and(|a| a.iter().any(|a| a["name"] == account
                && crate::provider::ops::supervised(a["provider"].as_str().unwrap_or("codex"))
                && a["enabled"] == true)),
        "account is not enrolled or is disabled"
    );
    let home = paths.account(account)?;
    let mut config = crate::store::load_config(paths)?;
    if let Some((exe, _)) = &material {
        config.codex_binary = exe.to_string_lossy().into_owned();
    }
    let mut cwd = std::env::current_dir()?;
    let mut args = vec![config.codex_binary.clone()];
    args.extend_from_slice(options);
    let launch = parse_launch(&args);
    ensure!(
        !launch.omitted,
        "unsupported launch option; use run --account NAME -- [Codex options] or --thread UUID for an exact resume"
    );
    if let Some(dir) = &launch.cwd {
        cwd =
            crate::alias::canonical(&cwd.join(dir)).context("working directory is unavailable")?;
    }
    ensure!(cwd.is_dir(), "working directory is not a directory");
    let requested = thread.or(launch.thread.as_deref());
    let _admission = requested
        .map(|id| crate::lifecycle::admit(paths, id, resumption.or(recovery)))
        .transpose()?;
    let _conversation_lock = requested
        .map(|id| conversation_lock(paths, id))
        .transpose()?;
    if let Some(id) = requested {
        ensure!(
            uuid::Uuid::parse_str(id).is_ok(),
            "--thread requires an exact conversation UUID"
        );
    }
    if let Some((id, generation)) = expected {
        crate::catalog::reconcile(paths, &discover(paths).await?)?;
        let selected = crate::catalog::resolve(paths, id, generation)?;
        ensure!(
            selected.account == account
                && Some(selected.conversation_id.as_str()) == requested
                && selected.attachment.is_none(),
            "STALE_TARGET"
        );
    }
    let mut control = if recovery.is_some() {
        crate::control::Control::connect(&home).await?
    } else {
        account_control(paths, account).await?
    };
    // Choose permissions before allocating the native thread: a loaded thread
    // can retain its creation profile despite later remote TUI/resume options.
    // Launch permissions (config `launch_permissions` or an explicit
    // `--permissions`) apply to every start; explicit Codex options below win.
    let mode = config.effective_launch_permissions();
    let mut params = json!({"cwd":cwd});
    set_permissions(&mut params, start_permissions(mode, None));
    if let Some(id) = requested {
        let saved = control.thread_for_state(id).await?;
        ensure!(
            crate::control::confirmed_quiescent(&saved, true),
            "the conversation is still working; open its existing terminal instead"
        );
        if launch.cwd.is_none() {
            cwd = PathBuf::from(
                relocation::saved_location(paths, id)
                    .or_else(|| saved["cwd"].as_str().map(str::to_owned))
                    .context("saved working directory is unavailable")?,
            );
            ensure!(cwd.is_dir(), "saved working directory is unavailable");
            params["cwd"] = json!(cwd);
        }
        let recorded = rollout_by_thread(&home, id)?
            .as_deref()
            .and_then(recorded_permissions);
        if recovery.is_some() {
            // Message recovery restores the conversation exactly as it was.
            ensure!(recorded.is_some(), "RECOVERY_PERMISSIONS_MISSING");
            set_permissions(&mut params, recorded);
        } else {
            set_permissions(&mut params, start_permissions(mode, recorded));
        }
    }
    if requested.is_none() {
        params["historyMode"] = json!("legacy");
    }
    if launch
        .options
        .iter()
        .any(|s| matches!(s.as_str(), "--full-auto" | "--approve-for-me"))
    {
        params["approvalPolicy"] = json!("on-request");
        params["sandbox"] = json!("workspace-write");
        if launch.options.iter().any(|s| s == "--approve-for-me") {
            params["approvalsReviewer"] = json!("auto_review");
        }
    }
    if let Some((approval, sandbox)) = launch_permissions(&launch.options) {
        params["approvalPolicy"] = json!(approval);
        params["sandbox"] = json!(sandbox);
    }
    if let Some(id) = requested {
        params["threadId"] = json!(id);
        params["excludeTurns"] = json!(true);
    }
    for pair in launch.options.windows(2) {
        if matches!(pair[0].as_str(), "-m" | "--model") {
            params["model"] = json!(pair[1]);
        }
        if matches!(pair[0].as_str(), "-a" | "--ask-for-approval") {
            params["approvalPolicy"] = json!(pair[1]);
        }
        if matches!(pair[0].as_str(), "-s" | "--sandbox") {
            params["sandbox"] = json!(pair[1]);
        }
        if matches!(pair[0].as_str(), "-c" | "--config") {
            if let Some((key, value)) = pair[1].split_once('=') {
                match key.trim() {
                    "approval_policy" => {
                        params["approvalPolicy"] = json!(value.trim().trim_matches('"'))
                    }
                    "sandbox_mode" => params["sandbox"] = json!(value.trim().trim_matches('"')),
                    "model_reasoning_effort" => {
                        params["config"] =
                            json!({"model_reasoning_effort": value.trim().trim_matches('"')})
                    }
                    _ => {}
                }
            }
        }
    }
    // Contract 1.62.0 (SM7): the session id is chosen before the thread exists (an admitted
    // launch is its request id; a known conversation keeps its entry's id).
    let session_id = match (creation, requested) {
        (Some((request, _)), _) => request.to_owned(),
        (None, Some(thread)) => {
            crate::catalog::id_for_conversation(paths, crate::provider::ProviderId::Codex, thread)
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string())
        }
        (None, None) => uuid::Uuid::new_v4().to_string(),
    };
    set_thread_session_env(&mut params, &session_id);
    // First provider mutation (a lost reply may still have started a thread): from here a
    // failed launch is `uncertain`, before it a certain `failed` (contract 1.49.1).
    crate::launch::provider_may_start();
    let response = if requested.is_some() {
        control.resume_with_permissions(params.clone()).await?
    } else {
        control.start_with_permissions(params.clone()).await?
    };
    let id = response["thread"]["id"]
        .as_str()
        .context("Codex returned no conversation identity")?;
    if recovery.is_some() {
        ensure!(Some(id) == requested, "RECOVERY_CONVERSATION_ID_CHANGED");
    }
    if requested.is_none() {
        let name = default_new_name(&cwd)?;
        let name = if let Some((_, selected_name)) = creation {
            selected_name
        } else if name.is_empty() {
            "Codex session"
        } else {
            &name
        };
        // thread/start only allocates an in-memory thread. Native name/set
        // materializes its rollout, making a zero-turn conversation resumable.
        // Never submit a dummy turn or manufacture history to force persistence.
        control
            .request_timeout(
                "thread/name/set",
                json!({"threadId":id,"name":name}),
                Duration::from_secs(120),
            )
            .await
            .context("could not save the new conversation before opening Codex")?;
        params.as_object_mut().unwrap().remove("historyMode");
        params["threadId"] = json!(id);
        params["excludeTurns"] = json!(true);
        control
            .resume_with_permissions(params)
            .await
            .context("the new conversation was saved but Codex could not reopen it")?;
    }
    access::record(paths, id)?;
    let mut attachment = None;
    if let Ok(pane) = std::env::var("TMUX_PANE") {
        bind_pane(paths, &pane, std::process::id(), &home, id)?;
        attachment = Some(crate::catalog::Attachment {
            host: "tmux".into(),
            target: pane,
            pid: std::process::id(),
            process_start: process_info(std::process::id())?.start_time,
        });
    } else if std::env::var("HERDR_ENV").as_deref() == Ok("1") {
        let session = crate::terminal::herdr_session_from(|k| std::env::var(k).ok())
            .context("HERDR session unknown")?;
        let pane = std::env::var("HERDR_PANE_ID")?;
        let key = spaces::caller_target(paths, &session, &pane, std::process::id())?;
        bind_pane(paths, &key, std::process::id(), &home, id)?;
        attachment = Some(crate::catalog::Attachment {
            host: "herdr".into(),
            target: key,
            pid: std::process::id(),
            process_start: process_info(std::process::id())?.start_time,
        });
    }
    if requested.is_some() && recovery.is_none() {
        catalog::set_stop_intent(paths, id, None)?;
    }
    if let Some((request, _)) = creation {
        crate::launch::attached(paths, request, id, attachment)?;
    } else {
        let recorded = crate::catalog::record_provider_launch_as(
            paths,
            crate::provider::ProviderId::Codex,
            account,
            id,
            cwd.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("session"),
            None,
            attachment,
            Some(&session_id),
        )?;
        if let Some(request) = resumption {
            crate::resume::attached(paths, request, &recorded)?;
        }
        if let Some(request) = recovery {
            crate::messaging::recovery::attached(paths, request, &recorded)?;
        }
    }
    let name = home.file_name().unwrap_or_default().to_string_lossy();
    let tmp = crate::provider::session_tmp_env(paths, crate::provider::ProviderId::Codex, &name)?;
    // 1.78.0: tools run in the shared account server, outside any leaf of this session.
    reap::enter(paths, &session_id, Some("SHARED_SERVER"), false)?;
    let error = Command::new(&config.codex_binary)
        .args(["resume", id, "--remote"])
        .arg(control_uri(&home))
        .args(remote_tui_options(&launch.options))
        .args(&launch.prompt)
        .current_dir(&cwd)
        .env("CODEX_HOME", home)
        .env_remove("OPENAI_API_KEY")
        .env_remove("CODEX_API_KEY")
        .env_remove("CODEX_ACCESS_TOKEN")
        .env(crate::provider::SESSION_ENV, &session_id)
        .envs(tmp)
        .exec();
    Err(error).context("could not launch Codex")
}
fn jobs_dir(paths: &Paths) -> Result<PathBuf> {
    prepared_dir(paths.root.join(crate::layout::HANDOFF_JOBS))
}
fn job_path(paths: &Paths, id: &str) -> Result<PathBuf> {
    validate_name(id)?;
    Ok(jobs_dir(paths)?.join(format!("{id}.json")))
}
fn save_job(paths: &Paths, job: &Job) -> Result<()> {
    atomic_write(&job_path(paths, &job.id)?, &serde_json::to_vec_pretty(job)?)
}
pub(crate) fn load_job(paths: &Paths, id: &str) -> Result<Job> {
    Ok(serde_json::from_slice(&fs::read(job_path(paths, id)?)?)?)
}
/// The admitted journal marked failed: its worker never ran.
fn fail_queued(paths: &Paths, job: &Job, detail: &str) -> Result<()> {
    let mut failed = job.clone();
    (failed.phase, failed.detail) = ("failed".into(), detail.into());
    save_job(paths, &failed)
}
/// `<id>.worker-lock`: held by the job's one worker, and by recover while it runs.
fn worker_lock(paths: &Paths, id: &str) -> Result<File> {
    validate_name(id)?;
    crate::paths::lock_file(&jobs_dir(paths)?.join(format!("{id}.worker-lock")))
}
/// The phases that end a handoff job.
pub(crate) fn job_settled(phase: &str) -> bool {
    matches!(phase, "complete" | "failed" | "cancelled" | "recovered")
}
/// A job kind as `pending_operations` and refusals name it.
pub(crate) fn public_kind(kind: &str) -> &'static str {
    match kind {
        "terminate" => "stop",
        "account" => "switch",
        "pause" => "pause",
        "restart" => "restart",
        "directory" => "directory",
        _ => "move",
    }
}
/// Parsed job records by file version (see [`crate::file_cache`]); the worker-liveness
/// inference below is applied to a copy on every call, never cached.
static JOB_RECORDS: crate::file_cache::FileCache<Job> = crate::file_cache::FileCache::new();
pub fn jobs(paths: &Paths) -> Result<Vec<Job>> {
    use crate::file_cache::LoadError;
    let mut result = Vec::new();
    let directory = jobs_dir(paths)?;
    let entries = crate::paths::journal_paths(&directory)?;
    JOB_RECORDS.retain_dir(&directory, &entries.iter().map(|e| e.as_path()).collect());
    for entry in entries {
        if entry.extension().is_some_and(|x| x == "json") {
            let loaded = match JOB_RECORDS.load(&entry, |b| serde_json::from_slice::<Job>(b)) {
                Ok(job) => Some((*job).clone()),
                Err(LoadError::Io(e)) => return Err(e.into()),
                Err(LoadError::Parse(_)) => None,
            };
            if let Some(job) = loaded {
                result.push(observed(paths, job));
            }
        }
    }
    result.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| b.id.cmp(&a.id))
    });
    Ok(result)
}
/// A job as every reader sees it: an expired confirmation settles declined, and one whose
/// worker is gone past the start grace reads `failed` (`stalled`; never written here).
fn observed(paths: &Paths, mut job: Job) -> Job {
    if job.confirmation_expired() {
        settle_expired(paths, &mut job);
    }
    if job.worker_stopped() {
        job.stalled = true;
        job.phase = "failed".into();
        job.detail = "The move worker stopped. The original history is preserved; requeue a running session or use recover for a stopped pane.".into();
    }
    job
}
/// 1.73.13: job `id` as [`jobs`] reads it, for a refusal naming it.
pub(crate) fn observed_job(paths: &Paths, id: &str) -> Result<Job> {
    Ok(observed(paths, load_job(paths, id)?))
}
/// 1.73.13: what a `queued` job left without a worker ends as: nothing was stopped or changed.
const NOT_STARTED: &str = "The handoff worker stopped before the job started; nothing was stopped or changed. Request it again if it is still wanted.";
/// Some worker took (or [`start_again`] marked) the job's `<id>.worker-lock`.
fn worker_started(paths: &Paths, id: &str) -> bool {
    jobs_dir(paths).is_ok_and(|d| d.join(format!("{id}.worker-lock")).exists())
}
/// A `queued` job that no worker runs and none ever took (its enqueuer or worker died first).
fn unstarted(paths: &Paths, job: &Job) -> bool {
    job.phase == "queued" && !worker_started(paths, &job.id) && !handoff_worker_alive(&job.id)
}
/// 1.73.13: one more worker for an [`unstarted`] job; creating its worker lock marks the try.
fn start_again(paths: &Paths, id: &str) -> Result<()> {
    worker_lock(paths, id)?;
    spawn_worker(paths, id)
}
/// 1.73.13 (supervisor sweep, as 1.73.3 for conversation operations): a `queued` job whose
/// worker is gone past the start grace gets one more worker if none ever took it, it is the
/// newest such job of its conversation, no other job holds the conversation and it is
/// [`Job::startable`]; otherwise it fails as its worker would have (one that changed something
/// or whose source pane died is left to recover). Only then is `queue.lock` tried; a busy lock
/// skips the tick.
pub fn sweep_jobs(paths: &Paths) -> Result<()> {
    sweep_jobs_with(paths, start_again)
}
fn sweep_jobs_with(paths: &Paths, start: impl Fn(&Paths, &str) -> Result<()>) -> Result<()> {
    if !jobs(paths)?.iter().any(|j| j.stalled) {
        return Ok(());
    }
    let queue = crate::paths::lock_file(&jobs_dir(paths)?.join("queue.lock"))?;
    if crate::paths::try_lock_brief(&queue).is_err() {
        return Ok(());
    }
    let listed = jobs(paths)?; // newest first
    let mut handled = std::collections::HashSet::new();
    for job in listed.iter().filter(|j| j.stalled) {
        let Ok(raw) = load_job(paths, &job.id) else {
            continue;
        };
        // A conversation, or the pane of a job with no conversation id.
        let key = |j: &Job| {
            (
                j.source.thread_id.clone(),
                j.source.thread_id.is_empty().then(|| j.source.pane.clone()),
            )
        };
        let newest = raw.phase != "queued" || handled.insert(key(&raw));
        let other = listed
            .iter()
            .any(|o| o.id != raw.id && o.pending() && key(o) == key(&raw));
        let fresh = unstarted(paths, &raw);
        if fresh && newest && !other && raw.startable() {
            let _ = start(paths, &raw.id);
        } else if raw.phase == "queued" && (fresh || !raw.worker_recovers(paths)) {
            settle_job(paths, &mut raw.clone(), "failed", NOT_STARTED, |j| {
                j.phase == "queued"
            });
        }
    }
    Ok(())
}
/// What a declined confirmation (`api respond ID no`) leaves as the job's detail.
pub(crate) const DECLINED: &str = "confirmation declined; source history retained";
/// Contract 1.73.10: an expired confirmation without a worker is journaled declined, the source
/// left running. A live worker declines it itself on its next tick (`movement::tick`); a job its
/// worker would recover (side effects or a dead source pane) is left to the failed/recover path.
fn settle_expired(paths: &Paths, job: &mut Job) {
    settle_declined(paths, job, DECLINED, Job::confirmation_expired);
}
/// What a cancel leaves as the job's detail.
pub(crate) const CANCELLED: &str = "move cancelled; source history retained";
/// 1.73.12: a stop asking with no worker left is settled here by a no or a cancel (`settle`);
/// a yes, or one its worker would recover, starts a worker that takes it (`movement::worker`).
/// 1.73.13: a cancel of any other job no worker runs settles it here too, unless it changed
/// something that recover must undo.
fn unattended(paths: &Paths, job: &Job, settle: Option<&str>) -> Result<()> {
    if !job.pending() || handoff_worker_alive(&job.id) {
        return Ok(());
    }
    if !job.awaits_answer() {
        let Some(detail) = settle else {
            return Ok(());
        };
        undoes_nothing(job)?;
        let phase = &job.phase;
        settle_job(paths, &mut job.clone(), "cancelled", detail, |j| {
            &j.phase == phase
        });
        return Ok(());
    }
    if let Some(detail) = settle {
        let asked = |j: &Job| j.phase == job.phase && j.confirmation_seq == job.confirmation_seq;
        settle_declined(paths, &mut job.clone(), detail, asked);
    }
    if load_job(paths, &job.id)?.awaits_answer() {
        spawn_worker(paths, &job.id)?;
    }
    Ok(())
}
/// 1.73.13: a job no worker runs that changed something only recover may settle (a no or a
/// cancel is refused); inside the start grace its worker may still be starting.
fn undoes_nothing(job: &Job) -> Result<()> {
    let idle = job.pending() && !job.awaits_answer() && !handoff_worker_alive(&job.id);
    let wait = if job.past_start_grace() {
        ""
    } else {
        "wait 10 s, then "
    };
    let (id, kind, phase) = (&job.id, job.blocker().kind, &job.phase);
    ensure!(
        !idle || !job.needs_rollback(),
        "SESSION_OPERATION_IN_PROGRESS: operation {id} ({kind}, phase {phase}) changed something recover must undo: {wait}api recover {id}"
    );
    Ok(())
}
/// [`settle_expired`] (as `detail`) once `due` holds for the journaled job under its free worker
/// lock; 1.73.12: also a no or a cancel that no worker is left to read ([`unattended`]).
fn settle_declined(paths: &Paths, job: &mut Job, detail: &str, due: impl Fn(&Job) -> bool) {
    if !job.worker_recovers(paths) {
        settle_job(paths, job, "cancelled", detail, due);
    }
}
/// Journals `job` as `phase` with `detail` once `due` holds for it under its free worker lock
/// (never over a live worker); a settled stop releases its own gate while its source runs.
fn settle_job(paths: &Paths, job: &mut Job, phase: &str, detail: &str, due: impl Fn(&Job) -> bool) {
    if handoff_worker_alive(&job.id) {
        return;
    }
    let Ok(lock) = worker_lock(paths, &job.id) else {
        return;
    };
    if lock.try_lock_exclusive().is_err() || !load_job(paths, &job.id).is_ok_and(|j| due(&j)) {
        return;
    }
    (job.phase, job.detail) = (phase.into(), detail.into());
    if save_job(paths, job).is_ok() && source_still_running(job) {
        let thread = &job.source.thread_id;
        let _ = catalog::clear_stop_intent_if_matches(paths, thread, Some(&job.id));
    }
}
pub fn destination_tui_may_be_active(paths: &Paths, account: &str) -> bool {
    jobs(paths).map_or(true, |jobs| {
        jobs.iter().any(|job| {
            job.target == account
                && matches!(job.phase.as_str(), "launching_target" | "running_on_target")
                && pane_state(paths, &job.source.pane).map_or(true, |(dead, _)| !dead)
        })
    })
}
pub fn inactive_source_only_lease(paths: &Paths, account: &str) -> bool {
    let Ok(home) = account_home(paths, account) else {
        return false;
    };
    let Ok(live) = instances() else {
        return false;
    };
    jobs(paths).is_ok_and(|jobs| {
        jobs.iter().any(|job| {
            if !job.source.inactive
                || job.source_lease_released
                || job.phase != "running_on_target"
                || job.target == account
                || crate::alias::canonical(&job.source.home).ok().as_ref() != Some(&home)
            {
                return false;
            }
            let Ok(target) = account_home(paths, &job.target) else {
                return false;
            };
            handoff_worker_alive(&job.id)
                && live.iter().any(|instance| {
                    instance.pane == job.source.pane
                        && crate::alias::canonical(&instance.home).ok().as_ref() == Some(&target)
                })
        })
    })
}
/// The canonical home of enrolled account `name`.
fn account_home(paths: &Paths, name: &str) -> Result<PathBuf> {
    Ok(crate::alias::canonical(&paths.account(name)?)?)
}
pub(crate) fn handoff_worker_alive(id: &str) -> bool {
    let Ok(entries) = fs::read_dir("/proc") else {
        return false;
    };
    entries
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .bytes()
                .all(|b| b.is_ascii_digit())
        })
        .any(|entry| {
            let Ok(raw) = fs::read(entry.path().join("cmdline")) else {
                return false;
            };
            let args: Vec<_> = raw.split(|b| *b == 0).collect();
            args.iter().any(|arg| *arg == b"handoff-worker")
                && args
                    .windows(2)
                    .any(|pair| pair[0] == b"--job" && pair[1] == id.as_bytes())
        })
}
pub fn is_current_account(paths: &Paths, source: &Instance, name: &str) -> bool {
    match (
        crate::alias::canonical(&source.home),
        account_home(paths, name),
    ) {
        (Ok(source), Ok(account)) => source == account,
        _ => false,
    }
}
fn job_conflicts_with_source(paths: &Paths, job: &Job, source: &Instance) -> bool {
    let same = (!source.inactive && !job.source.inactive && job.source.pane == source.pane)
        || (!source.thread_id.is_empty() && job.source.thread_id == source.thread_id);
    if !same || !(job.pending() || job.stalled) {
        return false;
    }
    if job.phase == "running_on_target" && !source.inactive && job.source.pane == source.pane {
        if let (Ok(target), Ok(current)) = (
            account_home(paths, &job.target),
            crate::alias::canonical(&source.home),
        ) {
            if target == current {
                return false;
            }
        }
    }
    true
}
pub async fn queue(paths: &Paths, pane: &str, target: &str) -> Result<Job> {
    queue_selected(paths, Some(pane), None, target).await
}
pub async fn queue_selected(
    paths: &Paths,
    pane: Option<&str>,
    thread: Option<&str>,
    target: &str,
) -> Result<Job> {
    queue_move(paths, pane, thread, target, MoveOptions::default()).await
}
/// The one conversation `--pane` (live) or `--thread` (saved) selects.
async fn select(
    paths: &Paths,
    pane: Option<&str>,
    thread: Option<&str>,
    include_inactive: bool,
    missing: &'static str,
) -> Result<Instance> {
    ensure!(
        pane.is_some() != thread.is_some(),
        "specify exactly one of --pane or --thread"
    );
    discover_mode(paths, include_inactive, false)
        .await?
        .into_iter()
        .find(|i| {
            pane.is_some_and(|p| !i.inactive && i.pane == p)
                || thread.is_some_and(|t| i.inactive && i.thread_id == t)
        })
        .context(missing)
}
pub async fn queue_move(
    paths: &Paths,
    pane: Option<&str>,
    thread: Option<&str>,
    target: &str,
    options: MoveOptions,
) -> Result<Job> {
    validate_name(target)?;
    let missing = "selected Codex conversation is no longer available";
    let source = select(paths, pane, thread, thread.is_some(), missing).await?;
    ensure!(
        crate::alias::canonical(&source.home)? != account_home(paths, target)?,
        "conversation is already using that account home"
    );
    let status = daemon::call(paths, "status", json!({})).await?;
    supervised_account(&status, target).context("unknown destination account")?;
    enqueue(paths, source, target, options, None, "account")
}
/// The supervised (Codex-like) account `name` of a daemon `status` reply.
fn supervised_account<'a>(status: &'a Value, name: &str) -> Option<&'a Value> {
    let supervised = |a: &&Value| {
        a["name"] == name
            && crate::provider::ops::supervised(a["provider"].as_str().unwrap_or("codex"))
    };
    status["accounts"].as_array()?.iter().find(supervised)
}

/// Retry the intent against fresh discovery; old consent and process IDs never carry over.
pub async fn retry(paths: &Paths, id: &str) -> Result<Job> {
    let job = jobs(paths)?
        .into_iter()
        .find(|j| j.id == id)
        .context("job not found")?;
    ensure!(
        matches!(job.phase.as_str(), "failed" | "cancelled" | "recovered"),
        "only stopped jobs can be retried"
    );
    ensure!(
        !handoff_worker_alive(id),
        "the job is still finishing recovery; retry shortly"
    );
    if job.needs_rollback() || job.stalled {
        recover(paths, id).await?;
    }
    let source = discover(paths).await?.into_iter().find(|s| s.thread_id == job.source.thread_id && crate::layout::same_home(&s.home, &job.source.home)).context("The original session is no longer in its original home. Open Sessions to choose its current copy.")?;
    let pane = (!source.inactive).then_some(source.pane.as_str());
    let thread = source.inactive.then_some(source.thread_id.as_str());
    let options = MoveOptions::default();
    match job.kind.as_str() {
        "account" => queue_move(paths, pane, thread, &job.target, options).await,
        "directory" => {
            let r = job.relocation.context("missing directory change details")?;
            relocation::queue(paths, pane, thread, &r.to, r.move_files, options).await
        }
        "restart" => {
            relocation::queue_restart(
                paths,
                pane.context("session is saved; open it from Sessions first")?,
                options,
            )
            .await
        }
        "pause" => {
            session_control::queue_pause(
                paths,
                pane.context("session is already stopped")?,
                options,
            )
            .await
        }
        "terminate" => {
            session_control::queue_termination(
                paths,
                pane.context("session is already stopped")?,
                options,
            )
            .await
        }
        _ => bail!("unknown job type; choose an action from Sessions"),
    }
}
fn enqueue(
    paths: &Paths,
    source: Instance,
    target: &str,
    options: MoveOptions,
    relocation: Option<relocation::Relocation>,
    kind: &str,
) -> Result<Job> {
    enqueue_with_id(
        paths,
        source,
        target,
        options,
        relocation,
        kind,
        EnqueuePolicy::default(),
    )
}

pub async fn queue_automatic(
    paths: &Paths,
    pane: &str,
    thread: &str,
    from: &str,
    target: &str,
    id: &str,
) -> Result<Job> {
    uuid::Uuid::parse_str(id)?;
    validate_name(target)?;
    let source = discover_mode(paths, false, false)
        .await?
        .into_iter()
        .find(|s| {
            !s.inactive
                && s.pane == pane
                && s.thread_id == thread
                && s.account == from
                && s.shared_server
        })
        .context("automatic move source changed; review before retrying")?;
    // 1.73.12: the refusal names the job that holds the conversation.
    if let Some(held) = jobs(paths)?
        .into_iter()
        .find(|job| job_conflicts_with_source(paths, job, &source))
    {
        bail!("{}", held.blocker().message());
    }
    enqueue_with_id(
        paths,
        source,
        target,
        MoveOptions::new(true, false, false),
        None,
        if target == from { "pause" } else { "account" },
        EnqueuePolicy {
            automatic_id: Some(id),
            non_steering: false,
            ..Default::default()
        },
    )
}

#[derive(Default)]
struct EnqueuePolicy<'a> {
    automatic_id: Option<&'a str>,
    non_steering: bool,
    resume_destination: Option<&'a str>,
    resume_directory: Option<&'a Path>,
    expected: Option<(&'a str, &'a str)>,
    unfinished_history_confirmed: bool,
    join_only: bool,
}

fn enqueue_with_id(
    paths: &Paths,
    source: Instance,
    target: &str,
    options: MoveOptions,
    relocation: Option<relocation::Relocation>,
    kind: &str,
    policy: EnqueuePolicy<'_>,
) -> Result<Job> {
    let automatic_id = policy.automatic_id;
    // 1.78.0: a retirement stop has its admitted id and never joins another job.
    let requested = STOP_REQUEST
        .try_with(Clone::clone)
        .ok()
        .filter(|_| kind == "terminate");
    let _queue_lock = crate::paths::lock_existing_parent(&jobs_dir(paths)?.join("queue.lock"))?;
    let _admission = if source.thread_id.is_empty() {
        None
    } else {
        Some(crate::lifecycle::admit(
            paths,
            &source.thread_id,
            automatic_id,
        )?)
    };
    if !matches!(kind, "terminate" | "pause") {
        crate::accounts::ensure_available(paths, crate::provider::ProviderId::Codex, target)?;
    }
    if let Some((id, generation)) = policy.expected {
        let selected = crate::catalog::resolve(paths, id, generation)?;
        ensure!(
            crate::api::source_matches(&selected, &source)
                && (source.inactive == selected.attachment.is_none()),
            "STALE_TARGET"
        );
    }
    let same_request = |existing: &Job| {
        let same_relocation = match (&existing.relocation, &relocation) {
            (None, None) => true,
            (Some(a), Some(b)) => {
                a.from == b.from
                    && a.to == b.to
                    && a.move_files == b.move_files
                    && a.restart == b.restart
            }
            _ => false,
        };
        existing.kind == kind && existing.target == target && same_relocation
    };
    while let Some(existing) = jobs(paths)?
        .into_iter()
        .find(|j| job_conflicts_with_source(paths, j, &source))
    {
        let held = existing.blocker();
        let raw = load_job(paths, &existing.id)?;
        // 1.73.13: no job is left queued without a worker. A repeat joins one none ever took (if
        // still startable) and starts it; another whose worker is gone fails as that worker
        // would have, unless recover must undo its changes (no new job beside those).
        let fresh = unstarted(paths, &raw);
        ensure!(
            requested.is_none() || existing.stalled,
            "{}",
            held.message()
        );
        let joins = automatic_id.is_none() && same_request(&raw) && raw.startable();
        if fresh && joins && (!policy.non_steering || raw.non_steering) {
            start_again(paths, &raw.id)?;
            return Ok(raw);
        }
        if existing.stalled {
            let detail = if fresh { NOT_STARTED } else { &existing.detail };
            if fresh || !raw.needs_rollback() {
                settle_job(paths, &mut raw.clone(), "failed", detail, |j| {
                    j.phase == raw.phase
                });
            }
            ensure!(!policy.join_only, "SESSION_STATE_UNVERIFIED"); // as 1.73.9
            ensure!(!load_job(paths, &raw.id)?.pending(), "{}", held.message());
            continue;
        }
        ensure!(automatic_id.is_none(), "{}", held.message());
        ensure!(
            !policy.non_steering || existing.non_steering,
            "OPERATION_POLICY_CONFLICT: {}",
            held.detail()
        );
        ensure!(
            same_request(&existing),
            "{}; it is a different request: cancel it before choosing another destination",
            held.message()
        );
        return Ok(existing);
    }
    // Contract 1.73.9: a saved switch whose holding job settled joins only (never queues).
    ensure!(!policy.join_only, "SESSION_STATE_UNVERIFIED");
    let thread = Some(&source.thread_id).filter(|id| !id.is_empty());
    let _conversation_lock = thread.map(|id| conversation_lock(paths, id)).transpose()?;
    if !source.inactive && !matches!(kind, "terminate" | "pause") {
        hosting::retain(&source.pane, true)?;
    }
    if let Some(id) = automatic_id.or(requested.as_ref().map(|r| r.id.as_str())) {
        ensure!(
            !job_path(paths, id)?.exists(),
            "automatic job already journaled; do not replay"
        );
    }
    let records_stop = matches!(kind, "pause" | "terminate")
        && automatic_id.is_none()
        && !source.thread_id.is_empty();
    // Every other field starts empty (the journal's serde defaults).
    let job = Job {
        resume_destination: policy.resume_destination.map(str::to_owned),
        resume_directory: policy.resume_directory.map(Path::to_path_buf),
        non_steering: policy.non_steering,
        id: requested
            .as_ref()
            .map(|r| r.id.clone())
            .or(automatic_id.map(str::to_owned))
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
        retire_launch: requested
            .as_ref()
            .map(|r| retire::Bound { launch: r.launch }),
        retirement: requested.map(|r| r.echo),
        kind: kind.into(),
        resume_after_move: !policy.non_steering
            && kind == "account"
            && !source.inactive
            && source.activity == Activity::Busy,
        source,
        target: target.into(),
        phase: "queued".into(),
        detail: "Verifying the selected conversation before handoff.".into(),
        pause_approved: options.pause,
        risks_approved: options.accept_risks,
        unfinished_history_confirmed: policy.unfinished_history_confirmed,
        created_at: daemon::now(),
        expires_at: if kind == "terminate" {
            daemon::now() + TERMINATE_WAIT_SECONDS
        } else {
            0
        },
        relocation,
        permissions: crate::config::launch_permissions_override(),
        close_pane: kind == "terminate" && options.close_pane,
        ..Default::default()
    };
    save_job(paths, &job)?;
    // Persist provenance before publishing its permission gate. Admission
    // locks plus the queued journal block delivery across this boundary.
    if records_stop
        && let Err(error) =
            catalog::set_stop_intent(paths, &job.source.thread_id, Some(job.id.clone()))
    {
        let unrecorded = "Stop intent could not be recorded; no provider action was attempted.";
        fail_queued(paths, &job, unrecorded)?;
        return Err(error);
    }
    if let Err(error) = spawn_worker(paths, &job.id) {
        fail_queued(paths, &job, "handoff worker could not start")?;
        return Err(error);
    }
    Ok(job)
}
/// Start the detached handoff worker of job `id`.
fn spawn_worker(paths: &Paths, id: &str) -> Result<()> {
    let log = OpenOptions::new()
        .append(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open({
            private_dir(&paths.root.join(crate::layout::LOGS))?;
            paths.root.join(crate::layout::HANDOFF_LOG)
        })?;
    crate::background::no_inherited_fds(&mut Command::new(crate::self_executable::path()?))
        .arg("--data-dir")
        .arg(&paths.root)
        .args(["handoff-worker", "--job", id])
        .current_dir(&paths.root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log)
        .process_group(0)
        .spawn_reaped()
        .context("could not launch handoff worker from the running switcher executable")?;
    Ok(())
}
fn pane_state(paths: &Paths, pane: &str) -> Result<(bool, u32)> {
    if pane.starts_with("herdr/") {
        return hosting::state(paths, pane);
    }
    let output = tmux(&[
        "display-message",
        "-p",
        "-t",
        pane,
        "#{pane_dead}\t#{pane_pid}",
    ])?;
    let parts: Vec<_> = output.split('\t').collect();
    ensure!(parts.len() == 2, "invalid tmux pane state");
    Ok((parts[0] == "1", parts[1].parse()?))
}
/// SR-1 held read (REVIEW-3 #1, #5): per Codex account in `wanted`, the server answering its
/// control socket and whether each selected loaded conversation still works. No socket file or
/// a refused connection is "no server" (left out); an error, or not finishing within the 5 s
/// budget, fails it.
pub(crate) async fn owners(
    paths: &Paths,
    wanted: &BTreeMap<String, BTreeSet<String>>,
) -> BTreeMap<String, crate::provider::events::Owner> {
    use crate::provider::events::Owner;
    use std::io::ErrorKind::{ConnectionRefused, NotFound};
    let find = |name: &str| wanted.get_key_value(&format!("codex:{name}"));
    let homes = crate::layout::codex_homes(&paths.root).into_iter();
    let homes: Vec<_> = homes.filter_map(|(n, h)| Some((find(&n)?, h))).collect();
    let failed = Owner {
        failed: true,
        ..Default::default()
    };
    let unread = homes
        .iter()
        .map(|((a, _), _)| ((*a).clone(), failed.clone()));
    let mut out: BTreeMap<_, _> = unread.collect();
    let read = async {
        for ((account, selected), home) in &homes {
            let mut control = match crate::control::Control::connect(home).await {
                Err(e)
                    if e.downcast_ref::<std::io::Error>()
                        .is_some_and(|e| matches!(e.kind(), ConnectionRefused | NotFound)) =>
                {
                    out.remove(*account);
                    continue;
                }
                Err(_) => continue,
                Ok(control) => control,
            };
            let Ok(threads) = control.loaded_matching(Some(selected)).await else {
                continue;
            };
            let mut owner = Owner {
                server: control.server(),
                ..Default::default()
            };
            for thread in threads {
                let id = thread["id"].as_str().unwrap_or_default().to_owned();
                let state = control.state_of(&id, thread).await;
                let quiet = crate::control::confirmed_quiescent(&state, true);
                owner.busy.insert(id, !quiet);
            }
            out.insert((*account).clone(), owner);
        }
    };
    let budget = crate::timing::budget(Duration::from_secs(5));
    let _ = tokio::time::timeout(budget, read).await;
    out
}
#[cfg(test)]
pub(crate) use crate::proc::identity::start_time as process_start_time;
pub(crate) use hosting::probe_failures as host_probe_failures;
pub(crate) fn attachment_definitely_gone(pid: u32, start: u64) -> bool {
    match process_info(pid) {
        Ok(info) => info.start_time != start || matches!(info.state, 'Z' | 'X'),
        Err(error) => error
            .downcast_ref::<std::io::Error>()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound),
    }
}
/// Wait up to `wait` for the signalled process to exit, else fail with `timeout` (never killed here).
pub(crate) fn wait_exit(id: (u32, u64), wait: Duration, timeout: String) -> Result<Stopped> {
    let ((pid, start), deadline) = (id, std::time::Instant::now() + wait);
    while !gone(pid, start) {
        ensure!(std::time::Instant::now() < deadline, "{timeout}");
        std::thread::sleep(Duration::from_millis(100));
    }
    let process_start = start;
    Ok(Stopped {
        pid,
        process_start,
        was_busy: false,
    })
}
pub(crate) fn attachment_is_live(pid: u32, start: u64) -> Result<bool> {
    let info = process_info(pid)?;
    Ok(info.start_time == start && !matches!(info.state, 'Z' | 'X'))
}
fn child_processes(pid: u32) -> Result<Vec<ProcessInfo>> {
    let mut processes = Vec::new();
    for entry in fs::read_dir("/proc")? {
        let entry = entry?;
        let Some(number) = crate::proc::entry_pid(&entry) else {
            continue;
        };
        if let Ok(info) = process_info(number) {
            if info.state != 'Z' {
                processes.push(info);
            }
        }
    }
    let mut found = Vec::new();
    let mut frontier = vec![pid];
    while let Some(parent) = frontier.pop() {
        for info in processes.iter().filter(|info| info.parent == parent) {
            if !found
                .iter()
                .any(|child: &ProcessInfo| child.pid == info.pid)
            {
                found.push(*info);
                frontier.push(info.pid);
            }
        }
    }
    Ok(found)
}
fn stop_exact_process(info: ProcessInfo) -> Result<()> {
    if process_info(info.pid).is_ok_and(|current| current.state == 'Z') {
        return Ok(());
    }
    ensure!(
        process_info(info.pid)?.start_time == info.start_time,
        "process identity changed before stop"
    );
    // pidfd binds the signal to the verified process, even if its numeric PID is reused.
    let fd = Pidfd::open(info.pid).map_err(|e| anyhow!("cannot open process handle: {e}"))?;
    ensure!(
        process_info(info.pid)?.start_time == info.start_time,
        "process identity changed before signal"
    );
    if let Err(error) = fd.signal(libc::SIGTERM) {
        ensure!(
            error.raw_os_error() == Some(libc::ESRCH),
            "cannot stop process: {error}"
        );
    }
    Ok(())
}
async fn wait_stopped(info: ProcessInfo) -> Result<()> {
    for _ in 0..50 {
        if process_info(info.pid).map_or(true, |current| {
            current.start_time != info.start_time || current.state == 'Z'
        }) {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    bail!("process did not stop after SIGTERM; no forced kill was sent")
}
pub fn respond_move(paths: &Paths, id: &str, approve: bool) -> Result<()> {
    respond_move_sequence(paths, id, approve, None)
}
pub fn respond_move_sequence(
    paths: &Paths,
    id: &str,
    approve: bool,
    sequence: Option<u64>,
) -> Result<()> {
    let job = load_job(paths, id)?;
    ensure!(
        job.phase.starts_with("awaiting_"),
        "this move is not waiting for confirmation"
    );
    ensure!(
        !job.confirmation_expired(), // 1.73.10: it settles as declined
        "this move is not waiting for confirmation: its confirmation expired and was declined"
    );
    ensure!(
        sequence.is_none_or(|s| s == job.confirmation_seq),
        "the confirmation changed; refresh the move before answering"
    );
    if !approve {
        undoes_nothing(&job)?; // 1.73.13: refused before the answer is written
    }
    crate::record::store(
        &jobs_dir(paths)?.join(format!("{id}.response")),
        &json!({"phase":job.phase,"sequence":job.confirmation_seq,"approve":approve}),
    )?;
    unattended(paths, &job, (!approve).then_some(DECLINED))
}
impl Job {
    /// When a stop waiting for idle gives up; `None` for other kinds and undated journals.
    pub fn expires_at(&self) -> Option<i64> {
        if self.kind != "terminate" || self.created_at <= 0 {
            return None;
        }
        Some(if self.expires_at > 0 {
            self.expires_at
        } else {
            self.created_at + TERMINATE_WAIT_SECONDS
        })
    }
    /// Contract 1.73.10: waiting for a confirmation past its `expires_at` (stops only).
    pub(crate) fn confirmation_expired(&self) -> bool {
        self.phase.starts_with("awaiting_")
            && self.expires_at().is_some_and(|at| daemon::now() > at)
    }
    /// Not yet finished: queued, waiting, confirming or running.
    pub fn pending(&self) -> bool {
        !job_settled(&self.phase)
    }
    /// 1.73.12: this job as the blocker a refusal or `pending_operations` names (public kind).
    pub(crate) fn blocker(&self) -> crate::lifecycle::Pending {
        let kind = public_kind(&self.kind);
        // Only a question someone can still answer: a stop before expiry, else a live worker.
        let asks = match self.expires_at() {
            Some(_) => self.awaits_answer(),
            None => self.phase.starts_with("awaiting_") && handoff_worker_alive(&self.id),
        };
        let answer = asks.then(|| (self.confirmation_seq, self.expires_at()));
        let (id, phase) = (self.id.clone(), self.phase.clone());
        crate::lifecycle::Pending {
            id,
            kind,
            phase,
            answer,
            recover: self.stalled || self.worker_stopped(),
            handoff: true,
        }
    }
    /// 1.73.13: young enough to start late: at most 120 s old and, for a stop, before `expires_at`.
    pub(crate) fn startable(&self) -> bool {
        let now = daemon::now();
        now - self.created_at <= 120 && self.expires_at().is_none_or(|at| now <= at)
    }
    /// Past the 10 s start grace of its worker (the dead-worker settle rule).
    pub(crate) fn past_start_grace(&self) -> bool {
        daemon::now() - self.created_at > 10
    }
    /// Unfinished, past the start grace, and no handoff worker runs it: `jobs` reads it as
    /// failed and recover may take it. 1.73.12: never a stop waiting for its answer.
    pub(crate) fn worker_stopped(&self) -> bool {
        self.pending()
            && !self.awaits_answer()
            && self.past_start_grace()
            && !handoff_worker_alive(&self.id)
    }
    /// 1.73.12: a stop asking a question before its `expires_at`: pending with or without a
    /// worker, since its answer drives it (`respond_move_sequence`) and expiry declines it.
    pub(crate) fn awaits_answer(&self) -> bool {
        self.phase.starts_with("awaiting_")
            && self.expires_at().is_some()
            && !self.confirmation_expired()
    }
    /// After a failed or cancelled worker: recover runs (a side effect to undo, or the source
    /// pane is dead).
    pub(crate) fn worker_recovers(&self, paths: &Paths) -> bool {
        self.needs_rollback()
            || (!self.source.inactive
                && pane_state(paths, &self.source.pane).is_ok_and(|(dead, _)| dead))
    }
    /// A side effect recover must undo before a retry (or after a failed worker).
    fn needs_rollback(&self) -> bool {
        self.source_archived
            || self.target_loaded
            || !self.prepared_threads.is_empty()
            || self
                .relocation
                .as_ref()
                .is_some_and(|r| r.state != "prepared" && self.phase != "recovered")
    }
    /// Recover's admission: failed, or (unless `graceless`, as relocation's own) unfinished
    /// past the start grace with its worker gone.
    fn ensure_recoverable(&self, graceless: bool, what: &str) -> Result<()> {
        ensure!(
            self.phase == "failed"
                || if graceless {
                    !handoff_worker_alive(&self.id) && self.pending()
                } else {
                    self.worker_stopped()
                },
            "only failed or interrupted {what} need recovery"
        );
        Ok(())
    }
}
pub fn cancel_move(paths: &Paths, id: &str) -> Result<()> {
    validate_name(id)?;
    let _lock = crate::paths::lock_existing_parent(
        &jobs_dir(paths)?.join(format!("{id}.transition-lock")),
    )?;
    let job = load_job(paths, id)?;
    ensure!(
        can_cancel_move(&job),
        "the move has already crossed the restart boundary; wait for completion or use recover if it fails"
    );
    undoes_nothing(&job)?; // 1.73.13: refused before any cancel request is written
    atomic_write(&jobs_dir(paths)?.join(format!("{id}.cancel")), b"cancel")?;
    unattended(paths, &job, Some(CANCELLED)) // 1.73.12: a stop asking with no worker left
}
pub(crate) fn can_cancel_move(job: &Job) -> bool {
    !job_settled(&job.phase)
        && !matches!(
            job.phase.as_str(),
            "stopping_source"
                | "verifying"
                | "verified"
                | "launching_target"
                | "relocating_files"
                | "running_on_target"
        )
}
pub fn respond_background(paths: &Paths, id: &str, approve: bool) -> Result<()> {
    let job = load_job(paths, id)?;
    ensure!(
        job.phase == "awaiting_background_approval",
        "move is not awaiting background-process approval"
    );
    respond_move(paths, id, approve)
}
pub(crate) use rollout_scan::complete as complete_rollout;
pub(crate) fn rollout_still_open(path: &Path) -> Result<bool> {
    let open = open_rollouts()?;
    // `/proc/*/fd` shows the resolved path (through the account-home `projects`
    // link and the root alias), so compare every form of `path`.
    let forms = [
        Some(path.to_path_buf()),
        Some(crate::alias::logical(path)),
        Some(crate::layout::resolve_path(path)),
        fs::canonicalize(path).ok(), // raw-path: the kernel's own spelling
    ];
    Ok(forms.iter().flatten().any(|f| open.contains(f)))
}
fn open_rollouts() -> Result<std::collections::BTreeSet<PathBuf>> {
    let mut found = std::collections::BTreeSet::new();
    for process in fs::read_dir("/proc")? {
        let process = process?;
        if !process
            .file_name()
            .as_encoded_bytes()
            .iter()
            .all(u8::is_ascii_digit)
        {
            continue;
        }
        let Ok(entries) = fs::read_dir(process.path().join("fd")) else {
            continue;
        };
        for entry in entries.flatten() {
            if let Ok(link) = fs::read_link(entry.path()) {
                if link.extension().is_some_and(|ext| ext == "jsonl") {
                    // Discovery and previews read the same histories concurrently.
                    // A reader is not evidence of an active conversation writer.
                    // Unknown access flags remain conservative; a descriptor closed
                    // since the listing (no fdinfo) holds nothing open.
                    let info = process.path().join("fdinfo").join(entry.file_name());
                    if fs::read_to_string(info)
                        .ok()
                        .is_none_or(|s| descriptor_writable(&s) == Some(false))
                    {
                        continue;
                    }
                    // Root alias: a writer that opened the file by the old spelling.
                    found.insert(crate::alias::logical(&link));
                    found.insert(link);
                }
            }
        }
    }
    Ok(found)
}
fn descriptor_writable(info: &str) -> Option<bool> {
    let flags = info.lines().find_map(|line| line.strip_prefix("flags:"))?;
    let flags = u32::from_str_radix(flags.trim(), 8).ok()?;
    Some(flags & 3 != 0)
}
fn descendants(home: &Path, root: &str) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    collect_rollouts(&home.join("sessions"), &mut files)?;
    // A deleted account's private vault retains archived conversations too.
    // Its fingerprints are revalidated before transfer; no provider owner or
    // credentials are recreated in the vault.
    if home
        .parent()
        .is_some_and(|p| p.join("history-checks.json").is_file())
    {
        collect_rollouts(&home.join("archived_sessions"), &mut files)?;
    }
    let mut ids = std::collections::BTreeSet::from([root.to_owned()]);
    let mut selected = Vec::new();
    loop {
        let before = ids.len();
        for path in &files {
            let Ok(meta) = session_meta(path) else {
                continue;
            };
            let Some(id) = meta["id"].as_str() else {
                continue;
            };
            let source = &meta["source"];
            if ids.contains(id)
                || (source.is_object()
                    && ids.iter().any(|parent| source.to_string().contains(parent)))
            {
                ids.insert(id.into());
                // raw-path: de-duplication within one scan
                if !selected.contains(path) {
                    selected.push(path.clone());
                }
            }
        }
        if ids.len() == before {
            break;
        }
    }
    ensure!(
        selected
            .iter()
            .any(|p| session_meta(p).is_ok_and(|m| m["id"] == root)), // raw-path: a thread id
        "root rollout not found"
    );
    Ok(selected)
}

pub async fn queue_snapshot(
    paths: &Paths,
    source: Instance,
    target: &str,
    options: MoveOptions,
    kind: &str,
) -> Result<Job> {
    // Contract 1.73.5: a saved session's account switch is the saved move (rehome only).
    ensure!(
        (kind == "account" || !source.inactive) && !source.thread_id.is_empty(),
        "SESSION_NOT_RUNNING"
    );
    let owner = source.account.clone();
    let target = if kind == "account" { target } else { &owner };
    validate_name(target)?;
    if kind == "terminate" {
        session_control::disable_autostart(paths, &source).await?;
    } else {
        require_account(paths, target).await?;
    }
    if kind == "account" {
        ensure!(source.account != target, "ACCOUNT_ALREADY_SELECTED");
    }
    let plan = if kind == "restart" {
        Some(relocation::restart_plan(paths, &source)?)
    } else {
        None
    };
    ensure!(
        matches!(kind, "account" | "restart" | "terminate"),
        "UNSUPPORTED_OPERATION"
    );
    let join_only = source.inactive && source.move_id.is_some();
    enqueue_with_id(
        paths,
        source,
        target,
        options,
        plan,
        kind,
        EnqueuePolicy {
            non_steering: true,
            join_only,
            ..Default::default()
        },
    )
}

/// Transfer saved history using the existing non-steering worker into a newly
/// created, explicitly owned HERDR pane. The journal precedes all provider writes.
pub(crate) struct ResumeDestination<'a> {
    pub pane: &'a str,
    pub directory: Option<&'a Path>,
}
pub(crate) async fn queue_saved_resume(
    paths: &Paths,
    source: Instance,
    target: &str,
    destination: ResumeDestination<'_>,
    expected: (&str, &str),
    request: &str,
    unfinished_history_confirmed: bool,
) -> Result<Job> {
    let ResumeDestination { pane, directory } = destination;
    ensure!(
        source.inactive && !source.thread_id.is_empty(),
        "SESSION_ALREADY_RUNNING"
    );
    crate::terminal::target(pane)?;
    ensure!(hosting::state(paths, pane)?.0, "NEW_TERMINAL_NOT_READY");
    enqueue_with_id(
        paths,
        source,
        target,
        MoveOptions::default(),
        None,
        "account",
        EnqueuePolicy {
            automatic_id: Some(request),
            non_steering: true,
            resume_destination: Some(pane),
            resume_directory: directory,
            expected: Some(expected),
            unfinished_history_confirmed,
            join_only: false,
        },
    )
}

/// Positive post-exec observation, supporting native binaries and packaged wrappers.
pub(crate) fn new_launch_observed(
    paths: &Paths,
    session: &crate::catalog::Session,
) -> Result<bool> {
    let Some(a) = &session.attachment else {
        return Ok(false);
    };
    let process = process_info(a.pid)?;
    if process.start_time != a.process_start || matches!(process.state, 'Z' | 'X') {
        return Ok(false);
    }
    let args = fs::read(format!("/proc/{}/cmdline", a.pid))?
        .split(|b| *b == 0)
        .filter(|a| !a.is_empty())
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect::<Vec<_>>();
    let socket = control_uri(&paths.account(&session.account)?);
    Ok(args.windows(4).any(|a| {
        a == [
            "resume",
            session.conversation_id.as_str(),
            "--remote",
            socket.as_str(),
        ]
    }))
}

pub mod access;
pub mod autostart;
pub mod catalog;
pub mod deletion;
mod history;
pub(crate) use history::preserve_history_checks;
pub(crate) use history::verify_preserved_history;
pub mod archiving;
pub mod hosting;
mod movement;
pub mod opening;
pub(crate) mod reap;
pub mod relocation;
pub(crate) mod retire;
mod rollout_scan;
pub mod session_control;
pub mod spaces;
pub mod tmux_inventory;
pub use movement::{recover, worker};

pub(crate) fn recorded_permissions(rollout: &Path) -> Option<(String, String)> {
    let file = File::open(rollout).ok()?;
    let mut latest = None;
    for line in BufReader::new(file).lines() {
        let Ok(line) = line else { break };
        let Ok(event) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if event["type"] != "turn_context" {
            continue;
        }
        let payload = &event["payload"];
        let approval = payload["approval_policy"].as_str();
        let sandbox = payload["sandbox_policy"]["type"].as_str();
        latest = valid_permissions(approval, sandbox);
    }
    latest
}
/// A complete pair of known approval and sandbox values.
fn valid_permissions(approval: Option<&str>, sandbox: Option<&str>) -> Option<(String, String)> {
    match (approval?, sandbox?) {
        (
            a @ ("never" | "on-request" | "untrusted"),
            s @ ("read-only" | "workspace-write" | "danger-full-access"),
        ) => Some((a.to_owned(), s.to_owned())),
        _ => None,
    }
}

/// Codex full access: approval `never` and sandbox `danger-full-access`.
fn yolo_permissions() -> (String, String) {
    ("never".into(), "danger-full-access".into())
}
/// Codex approval/sandbox for a process start with launch permissions `mode`:
/// `yolo` grants full access; `default` keeps `saved` (a conversation's recorded
/// or original permissions), and None leaves Codex's own configuration in charge.
pub(crate) fn start_permissions(
    mode: LaunchPermissions,
    saved: Option<(String, String)>,
) -> Option<(String, String)> {
    match mode {
        LaunchPermissions::Yolo => Some(yolo_permissions()),
        LaunchPermissions::Default => saved,
    }
}
/// Write (or, for None, omit) `approvalPolicy`/`sandbox` in thread/start or
/// thread/resume parameters.
pub(crate) fn set_permissions(params: &mut Value, permissions: Option<(String, String)>) {
    match permissions {
        Some((approval, sandbox)) => {
            params["approvalPolicy"] = json!(approval);
            params["sandbox"] = json!(sandbox);
        }
        None => {
            if let Some(object) = params.as_object_mut() {
                object.remove("approvalPolicy");
                object.remove("sandbox");
            }
        }
    }
}

fn launch_permissions(options: &[String]) -> Option<(String, String)> {
    if options
        .iter()
        .any(|s| s == "--dangerously-bypass-approvals-and-sandbox")
    {
        return Some(("never".into(), "danger-full-access".into()));
    }
    let mut approval = None;
    let mut sandbox = None;
    for pair in options.windows(2) {
        match pair[0].as_str() {
            "-a" | "--ask-for-approval" => approval = Some(pair[1].clone()),
            "-s" | "--sandbox" => sandbox = Some(pair[1].clone()),
            "-c" | "--config" if pair[1].starts_with("approval_policy=") => {
                approval = Some(pair[1]["approval_policy=".len()..].trim_matches('"').into());
            }
            "-c" | "--config" if pair[1].starts_with("sandbox_mode=") => {
                sandbox = Some(pair[1]["sandbox_mode=".len()..].trim_matches('"').into());
            }
            _ => {}
        }
    }
    valid_permissions(approval.as_deref(), sandbox.as_deref())
}

fn without_permission_options(options: &[String]) -> Vec<String> {
    let mut result = Vec::new();
    let mut i = 0;
    while i < options.len() {
        let flag = options[i].as_str();
        if matches!(
            flag,
            "--dangerously-bypass-approvals-and-sandbox" | "--full-auto" | "--approve-for-me"
        ) {
            i += 1;
        } else if matches!(flag, "-a" | "--ask-for-approval" | "-s" | "--sandbox")
            || (matches!(flag, "-c" | "--config")
                && options.get(i + 1).is_some_and(|value| {
                    value.split_once('=').is_some_and(|(key, _)| {
                        matches!(key.trim(), "approval_policy" | "sandbox_mode")
                    })
                }))
        {
            i += 2;
        } else {
            result.push(options[i].clone());
            i += 1;
        }
    }
    result
}

fn remote_tui_options(options: &[String]) -> Vec<String> {
    without_permission_options(options)
        .into_iter()
        .filter(|s| s != "--no-daemon")
        .collect()
}

/// Contract 1.62.0 (SM7): a Codex thread's tool commands are children of the account's
/// app-server, not of the TUI, so the session id is set in the thread's own shell
/// environment (`shell_environment_policy.set`, a per-thread config override of
/// `thread/start` and `thread/resume`). An already loaded thread keeps the value it was
/// loaded with.
pub(crate) fn set_thread_session_env(params: &mut Value, session_id: &str) {
    if !params["config"].is_object() {
        params["config"] = json!({});
    }
    params["config"][format!(
        "shell_environment_policy.set.{}",
        crate::provider::SESSION_ENV
    )] = json!(session_id);
}
/// [`set_thread_session_env`] for a conversation that has a catalog entry.
pub(crate) fn set_known_thread_session_env(paths: &Paths, params: &mut Value, thread: &str) {
    if let Some(id) =
        crate::catalog::id_for_conversation(paths, crate::provider::ProviderId::Codex, thread)
    {
        set_thread_session_env(params, &id);
    }
}
pub(crate) fn with_tmp_env(paths: &Paths, home: &Path, command: String) -> Result<String> {
    let name = home.file_name().unwrap_or_default().to_string_lossy();
    let words: String =
        crate::provider::session_tmp_env(paths, crate::provider::ProviderId::Codex, &name)?
            .iter()
            .map(|(n, d)| format!(" {n}={}", shell_quote(&d.to_string_lossy())))
            .collect();
    Ok(command.replacen(" CODEX_HOME=", &format!("{words} CODEX_HOME="), 1))
}
/// The session id in a Codex pane command's `env` prefix (`exec env -u ... CODEX_HOME=...`),
/// for a conversation that has a catalog entry (contract 1.62.0).
pub(crate) fn with_session_env(paths: &Paths, thread: &str, command: String) -> String {
    match crate::catalog::id_for_conversation(paths, crate::provider::ProviderId::Codex, thread) {
        Some(id) => command.replacen(
            " CODEX_HOME=",
            &format!(
                " {} CODEX_HOME=",
                crate::provider::session_env_assignment(&id)
            ),
            1,
        ),
        None => command,
    }
}

fn resume_shell(
    home: &Path,
    binary: &str,
    options: &[String],
    thread: &str,
    rollout: &Path,
    mode: LaunchPermissions,
) -> String {
    let saved = recorded_permissions(rollout).or_else(|| launch_permissions(options));
    let mut options = without_permission_options(options);
    if let Some((approval, sandbox)) = start_permissions(mode, saved) {
        options.extend([
            "--ask-for-approval".into(),
            approval,
            "--sandbox".into(),
            sandbox,
        ]);
    }
    exec_resume(home, binary, &options, thread)
}
/// `exec env` resuming `thread` on `home` with `options`, without inherited API credentials.
fn exec_resume(home: &Path, binary: &str, options: &[String], thread: &str) -> String {
    let options = options
        .iter()
        .map(|s| shell_quote(s))
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "exec env -u OPENAI_API_KEY -u CODEX_API_KEY -u CODEX_ACCESS_TOKEN CODEX_HOME={} {} resume {} {}",
        shell_quote(&home.to_string_lossy()),
        shell_quote(binary),
        options,
        shell_quote(thread)
    )
}

/// Minimal switcher-owned messaging inventory. No account credentials or rollout reads.
/// Legacy unmanaged panes must be adopted by normal switcher workflows first.
pub(crate) fn messaging_bindings(paths: &Paths) -> Result<Vec<(String, PathBuf, u32, u64)>> {
    let mut result = messaging_recorded_bindings(paths)?;
    for i in hosting::instances(paths)? {
        if catalog::messaging_owner(paths, &i.thread_id, &i.home)? {
            result.push((i.thread_id, i.home, i.pid, i.start_time));
        }
    }
    result.sort();
    result.dedup();
    Ok(result)
}

/// Kernel-validated launcher records only; no terminal host RPC or history traversal.
pub(crate) fn messaging_recorded_bindings(
    paths: &Paths,
) -> Result<Vec<(String, PathBuf, u32, u64)>> {
    let mut result = Vec::new();
    for name in [crate::layout::MANAGED_PANES, crate::layout::HERDR_PANES] {
        let dir = paths.root.join(name);
        if !dir.exists() {
            continue;
        }
        for entry in crate::paths::json_entries(&dir)? {
            let entry = entry?;
            let value: Value = serde_json::from_slice(&fs::read(entry.path())?)?;
            let binding: Binding = serde_json::from_value(if name == crate::layout::HERDR_PANES {
                value["binding"].clone()
            } else {
                value
            })?;
            if uuid::Uuid::parse_str(&binding.thread).is_err() {
                continue;
            }
            if !alive(binding.pid, binding.start_time) {
                continue;
            }
            if !catalog::messaging_owner(paths, &binding.thread, &binding.home)? {
                continue;
            }
            result.push((
                binding.thread,
                binding.home,
                binding.pid,
                binding.start_time,
            ));
        }
    }
    result.sort();
    result.dedup();
    Ok(result)
}

tokio::task_local! {
    /// Contract 1.71.2: the conversation whose `api stop --discard-queued` runs in this task;
    /// set only around that stop's discard.
    pub(crate) static STOP_DISCARD: String;
    /// Contract 1.78.0: the retirement stop this request dispatches (its id and echo).
    pub(crate) static STOP_REQUEST: retire::StopRequest;
}

/// Same lock order as enqueue_with_id. Hold both across the actual native mutation.
pub(crate) fn messaging_lock(
    paths: &Paths,
    id: &str,
) -> std::result::Result<(File, File), &'static str> {
    let discarding = STOP_DISCARD.try_with(|c| c == id).unwrap_or(false);
    let dir = jobs_dir(paths).map_err(|_| "local_io_error")?;
    let queue = crate::paths::lock_file(&dir.join("queue.lock")).map_err(|_| "local_io_error")?;
    queue.try_lock_exclusive().map_err(|_| "operation_busy")?;
    let conversation = catalog::operation_lock(paths, id).map_err(|_| "operation_busy")?;
    catalog::ensure_available(paths, id).map_err(|_| "unavailable")?;
    // Read persisted phases, not jobs()'s inferred worker failure: uncertainty blocks input.
    for entry in fs::read_dir(dir).map_err(|_| "local_io_error")? {
        let entry = entry.map_err(|_| "local_io_error")?;
        if entry.path().extension().is_some_and(|s| s == "json") {
            let bytes = fs::read(entry.path()).map_err(|_| "local_io_error")?;
            let job: Job = serde_json::from_slice(&bytes).map_err(|_| "migration_state_unknown")?;
            if job.source.thread_id != id {
                continue;
            }
            let running =
                !crate::background::worker_stopped(&entry.path().with_extension("worker-lock"))
                    .map_err(|_| "migration_state_unknown")?;
            let open = job.pending();
            // 1.69.3: a running stop is busy (retryable); MIGRATING is for real moves. A stop
            // whose worker died before any side effect (still waiting for idle, nothing
            // archived) is settled after 10 s, as `api operations` infers; one that died later
            // is uncertain and needs `recover`.
            let stop = job.kind == "terminate";
            let unstarted = matches!(
                job.phase.as_str(),
                "queued" | "waiting_for_idle" | "waiting_for_pause"
            ) && !job.source_archived;
            let young = daemon::now() - job.created_at <= 10;
            // 1.71.2: the discard of a new stop of this session passes a pending stop that has
            // not begun stopping (no `stopping_source`, nothing archived; its worker may
            // already have paused the goal or ended background terminals); the new stop then
            // joins that job. Safe only because the worker's idle wait refuses while the native
            // queue has items (external/movement.rs, wait_idle's `thread/queue/list` check): it
            // cannot archive between a cancel's phase check and its `thread/queue/delete`.
            // Keep that check.
            if stop && unstarted && discarding {
                continue;
            }
            if stop && (running || open && unstarted && young || job.awaits_answer()) {
                return Err("operation_busy");
            }
            if running || open && !(stop && unstarted) {
                return Err(if stop {
                    "migration_state_unknown"
                } else {
                    "migrating"
                });
            }
        }
    }
    Ok((queue, conversation))
}

/// Messaging labels use only the existing catalog and enrolled home mapping.
/// Never use credential-derived identity matching for external homes.
pub(crate) fn messaging_labels(
    paths: &Paths,
    id: &str,
    home: Option<&Path>,
) -> Result<(Option<String>, Option<String>)> {
    let name = catalog::saved_name(paths, id)?;
    let account = home
        .map(|h| account_for_home(paths, h))
        .filter(|a| a != "external" && a != "unknown" && crate::paths::validate_name(a).is_ok());
    Ok((name, account))
}

pub(crate) fn messaging_stop_intent(paths: &Paths, id: &str) -> Result<Option<String>> {
    let Some(stop) = catalog::stop_intent(paths, id)? else {
        return Ok(None);
    };
    if stale_stop_intent(paths, id, &stop) {
        let _ = catalog::clear_stop_intent_if_matches(paths, id, Some(&stop));
        return Ok(None);
    }
    Ok(Some(stop))
}

/// A stop intent whose job was cancelled or failed while the stopped process it named is
/// still the same live process: nothing was stopped, so the gate is stale (contract 1.40.1).
fn stale_stop_intent(paths: &Paths, id: &str, stop: &str) -> bool {
    let Ok(job) = load_job(paths, stop) else {
        return false;
    };
    job.source.thread_id == id
        && matches!(job.phase.as_str(), "cancelled" | "failed")
        && source_still_running(&job)
}
/// The exact process the job was going to stop is still alive.
pub(crate) fn source_still_running(job: &Job) -> bool {
    !job.source.inactive && job.source.pid != 0 && alive(job.source.pid, job.source.start_time)
}
pub(crate) fn messaging_clear_stop_intent(paths: &Paths, id: &str) -> Result<()> {
    catalog::set_stop_intent(paths, id, None)
}
pub(crate) fn messaging_inventory(paths: &Paths) -> Result<Vec<String>> {
    let mut ids = catalog::messaging_inventory(paths)?;
    for directory in [crate::layout::MANAGED_PANES, crate::layout::HERDR_PANES] {
        let dir = paths.root.join(directory);
        if !dir.exists() {
            continue;
        }
        for entry in crate::paths::json_entries(&dir)? {
            let entry = entry?;
            ensure!(entry.metadata()?.len() <= 65536, "invalid binding");
            let record: Value = serde_json::from_slice(&fs::read(entry.path())?)?;
            let binding: Binding =
                serde_json::from_value(record.get("binding").unwrap_or(&record).clone())?;
            if uuid::Uuid::parse_str(&binding.thread).is_ok()
                && catalog::messaging_owner(paths, &binding.thread, &binding.home)?
            {
                ids.push(binding.thread);
            }
            ensure!(ids.len() <= 1024, "discovery limit");
        }
    }

    ids.sort();
    ids.dedup();
    ensure!(ids.len() <= 256, "discovery limit");
    Ok(ids)
}

/// The verified terminal hosting the current process, recorded before a
/// provider is exec'd in place (exec keeps PID and start time). Provider-neutral:
/// unlike Codex launches, no account-home binding is written.
pub(crate) fn current_attachment(paths: &Paths) -> Result<Option<crate::catalog::Attachment>> {
    let pid = std::process::id();
    let start = process_info(pid)?.start_time;
    if let Ok(pane) = std::env::var("TMUX_PANE") {
        return Ok(Some(crate::catalog::Attachment {
            host: "tmux".into(),
            target: pane,
            pid,
            process_start: start,
        }));
    }
    if std::env::var("HERDR_ENV").as_deref() == Ok("1")
        && let (Some(session), Ok(pane)) = (
            crate::terminal::herdr_session_from(|k| std::env::var(k).ok()),
            std::env::var("HERDR_PANE_ID"),
        )
    {
        return Ok(Some(crate::catalog::Attachment {
            host: "herdr".into(),
            target: spaces::caller_target(paths, &session, &pane, pid)?,
            pid,
            process_start: start,
        }));
    }
    Ok(None)
}
/// Exclusive per-conversation open lock plus the deletion guard.
pub(crate) fn conversation_lock(paths: &Paths, id: &str) -> Result<File> {
    let lock = catalog::operation_lock(paths, id)?;
    catalog::ensure_available(paths, id)?;
    Ok(lock)
}

/// Label of a new Codex session when none is given: the tmux session, else the directory.
pub(crate) fn default_new_name(cwd: &Path) -> Result<String> {
    Ok(if let Ok(pane) = std::env::var("TMUX_PANE") {
        let name = tmux(&["display-message", "-p", "-t", &pane, "#{session_name}"])?;
        name.strip_prefix("codex-").unwrap_or(&name).to_owned()
    } else {
        cwd.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("Codex session")
            .to_owned()
    })
}
#[cfg(test)]
mod tests;
#[cfg(test)]
use tests::copy_rollout;
