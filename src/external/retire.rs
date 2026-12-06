//! Contract 1.78.0: stop succession per retirement. `api stop --retirement R [--succeeds P]`
//! admits under the one succession lock every retirement takes. R's index (`<R>.json`:
//! session, generation, process, ops) names each stop of R; `claims/<id>` (created exclusively)
//! names the one retirement that owns a stop; every stop of R has a record (`op-<id>.json`)
//! written before dispatch and claimed by exactly one live request, so a lost acknowledgement or
//! a crash at any cut replays or resumes the same id and never reaches the provider twice.
use super::*;

#[derive(Serialize, Deserialize)]
struct Index {
    session: String,
    generation: String,
    /// The process (pid, start) attached when R began (None: none ran).
    attachment: Option<(u32, u64)>,
    /// The launch (pid, start) R stops, bound at its first admission; every stop of R reaps it.
    launch: Option<(u32, u64)>,
    ops: Vec<Entry>,
}
#[derive(Serialize, Deserialize)]
struct Entry {
    id: String,
    succeeds: Option<String>,
}
/// A stop record: `dispatching` until settled with the result (or error). `owner` is the live
/// request (pid, start) that claimed its dispatch; only that request reaches the provider.
#[derive(Serialize, Deserialize)]
struct Record {
    session: String,
    phase: String,
    retirement: Value,
    #[serde(default)]
    owner: Option<(u32, u64)>,
    #[serde(default)]
    result: Value,
}
/// A retirement's bound launch as a queued job carries it (`launch: None` is unbound).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Bound {
    pub launch: Option<(u32, u64)>,
}
/// The stop this request dispatches: its id and the retirement echo every response carries.
#[derive(Clone)]
pub(crate) struct StopRequest {
    pub id: String,
    pub echo: Value,
    /// The launch R stops (see `Index::launch`).
    pub launch: Option<(u32, u64)>,
    /// The provider may already have this stop (`dispatched_uncertain`, its claimant gone):
    /// reconcile the effect, never call the provider again.
    pub reconcile: bool,
}
pub(crate) enum Admission {
    /// An op of R this request names: its current state (`replayed` is added by the caller).
    Replay(Value),
    Dispatch(StopRequest),
}
/// The admitting request and the session it targets.
pub(crate) struct Caller<'a> {
    pub session: &'a str,
    pub generation: &'a str,
    /// The session's attached process now (None: none runs).
    pub attachment: Option<(u32, u64)>,
    /// This request's own process (pid, start): the dispatch owner.
    pub owner: (u32, u64),
    /// The launch the attached process belongs to (`reap::bind`), bound into a new R.
    pub launch: Option<(u32, u64)>,
}
const MISMATCH: &str = "STOP_SUCCESSION_MISMATCH";
fn dir(paths: &Paths) -> Result<PathBuf> {
    let dir = paths.root.join(crate::layout::STOP_RETIREMENTS);
    private_dir(&dir.join("claims"))?;
    Ok(dir)
}
fn record_path(paths: &Paths, id: &str) -> Result<PathBuf> {
    validate_name(id)?;
    Ok(dir(paths)?.join(format!("op-{id}.json")))
}
/// A deterministic stop id of (R, P): every admission agrees on the one successor.
fn child_id(retirement: &str, succeeds: Option<&str>) -> String {
    let h = crate::generation::hex(format!("{retirement}\0{}", succeeds.unwrap_or_default()));
    format!("stop-{}", &h[..32])
}
fn settled_failed(phase: &str) -> bool {
    matches!(phase, "failed" | "cancelled" | "recovered")
}
/// Claim stop `id` for `retirement` (under the succession lock): the complete claim is written
/// to a temporary file and linked into place, so a claim is never published empty; one stop has
/// one retirement for good. A claim without its final newline (an interrupted older writer) is
/// recovered as unowned. Ok(false) when another retirement owns it.
fn claim(paths: &Paths, retirement: &str, id: &str) -> Result<bool> {
    validate_name(id)?;
    let claims = dir(paths)?.join("claims");
    let path = claims.join(id);
    if let Ok(owner) = fs::read_to_string(&path) {
        // An older writer stored the owner without the final newline: it is complete when
        // that retirement's index names the stop, else (empty, cut) it is recovered.
        let indexed = || {
            let index = dir(paths).ok()?.join(format!("{owner}.json"));
            crate::record::load::<Index>(&index).map(|i| i.ops.iter().any(|e| e.id == id))
        };
        if let Some(owner) = owner.strip_suffix('\n') {
            return Ok(owner == retirement);
        }
        if validate_name(&owner).is_ok() && indexed() == Some(true) {
            return Ok(owner == retirement);
        }
    }
    let tmp = claims.join(format!(".{id}.{}", std::process::id()));
    crate::paths::atomic_write(&tmp, format!("{retirement}\n").as_bytes())?;
    fs::rename(&tmp, &path)?; // replaces only an incomplete claim (complete ones returned above)
    Ok(true)
}
/// Admit a retirement stop. `lookup` reads an op's current public value (its handoff job,
/// else its record's settled result); None for an unknown op or a record still `dispatching`.
pub(crate) fn admit(
    paths: &Paths,
    retirement: &str,
    succeeds: Option<&str>,
    caller: &Caller,
    lookup: impl Fn(&str) -> Result<Option<Value>>,
) -> Result<Admission> {
    validate_name(retirement)?;
    let _lock = crate::paths::lock_existing_parent(&dir(paths)?.join("succession.lock"))?;
    let index_path = dir(paths)?.join(format!("{retirement}.json"));
    let mut index = crate::record::load::<Index>(&index_path).unwrap_or(Index {
        session: caller.session.into(),
        generation: caller.generation.into(),
        attachment: caller.attachment,
        launch: caller.launch,
        ops: vec![],
    });
    // Another process attached since R began is a later generation, never this retirement's.
    let reattached = caller.attachment.is_some() && caller.attachment != index.attachment;
    ensure!(
        index.session == caller.session && index.generation == caller.generation && !reattached,
        "{MISMATCH}: retirement {retirement} is bound to session {} at generation {} (process {:?})",
        index.session,
        index.generation,
        index.attachment
    );
    // The binding: `dispatched` for a stop R made, `imported` for a predecessor R bound.
    let echo = |id: &str, succeeds: Option<&str>| {
        let binding = ["imported", "dispatched"][usize::from(id == child_id(retirement, succeeds))];
        json!({"id":retirement,"op":id,"succeeds":succeeds,"binding":binding,"session":caller.session,"generation":caller.generation})
    };
    let launch = index.launch;
    let request = |id: &str, succeeds: Option<&str>| StopRequest {
        id: id.into(),
        echo: echo(id, succeeds),
        launch,
        reconcile: false,
    };
    // Rule 1, child first: the op this request names, even after a later successor.
    if let Some(child) = index.ops.iter().find(|e| e.succeeds.as_deref() == succeeds) {
        let request = request(&child.id, child.succeeds.as_deref());
        return match lookup(&child.id)? {
            Some(mut v) => {
                v["latest"] = json!(index.ops.last().map(|e| &e.id));
                (v["id"], v["retirement"]) = (json!(request.id), request.echo);
                Ok(Admission::Replay(v))
            }
            // The index-before-record cut, or a record whose claimant is gone: resume that id.
            None => dispatch(paths, request, caller),
        };
    }
    if let Some(p) = succeeds {
        // Rule 2: `lookup` reads settled state (an expired stop question reads cancelled).
        let prior = lookup(p)?;
        if index.ops.is_empty() {
            // Rule 3, first binding: a failed stop of this session's attached process, which no
            // retirement owns yet; the exclusive claim makes this one its only owner.
            let prior =
                prior.with_context(|| format!("{MISMATCH}: {p} is not a stop operation"))?;
            let phase = prior["phase"].as_str().unwrap_or_default();
            let process = prior["pid"].as_u64().zip(prior["process_start"].as_u64());
            let same_generation =
                process.is_some_and(|(pid, start)| caller.attachment == Some((pid as u32, start)));
            ensure!(
                prior["kind"] == "terminate"
                    && prior["source_session_id"] == caller.session
                    && settled_failed(phase)
                    && same_generation
                    && claim(paths, retirement, p)?,
                "{MISMATCH}: {p} is not a failed stop of this generation of session {} free to bind (kind {}, phase {phase})",
                caller.session,
                prior["kind"]
            );
            index.ops.push(Entry {
                id: p.into(),
                succeeds: None,
            });
        } else {
            // Rule 5 (amendment a): a successor names a member of R. A member that is not the
            // latest has a child, which rule 1 already returned: here P is the latest.
            ensure!(
                index.ops.iter().any(|e| e.id == p),
                "{MISMATCH}: {p} is not a stop of retirement {retirement}"
            );
            let prior = prior.unwrap_or_else(|| json!({"phase":"dispatching"}));
            let phase = prior["phase"].as_str().unwrap_or_default().to_owned();
            if phase == "complete" {
                let mut v = prior;
                v["already_stopped"] = json!(true);
                let entry = index.ops.iter().find(|e| e.id == p);
                v["retirement"] = echo(p, entry.and_then(|e| e.succeeds.as_deref()));
                return Ok(Admission::Replay(v));
            }
            ensure!(
                settled_failed(&phase),
                "SESSION_OPERATION_IN_PROGRESS: operation {p} (stop, phase {phase}); retry when it finishes"
            );
        }
    }
    // Rule 4 (no ops, no predecessor) or rule 6 (one successor of a settled failed P).
    let id = child_id(retirement, succeeds);
    ensure!(
        claim(paths, retirement, &id)?,
        "{MISMATCH}: {id} belongs to another retirement"
    );
    index.ops.push(Entry {
        id: id.clone(),
        succeeds: succeeds.map(str::to_owned),
    });
    crate::record::store(&index_path, &index)?; // the index before the record
    dispatch(paths, request(&id, succeeds), caller)
}
/// Claim `request`'s dispatch for this caller under the succession lock: write its record
/// (or take over one whose claimant is gone); a live claimant's stop is in progress.
fn dispatch(paths: &Paths, mut request: StopRequest, caller: &Caller) -> Result<Admission> {
    let path = record_path(paths, &request.id)?;
    let record = match crate::record::load::<Record>(&path) {
        Some(record) => {
            let owner = record
                .owner
                .filter(|&(pid, start)| alive(pid, start) && (pid, start) != caller.owner);
            ensure!(
                owner.is_none(),
                "SESSION_OPERATION_IN_PROGRESS: operation {} (stop, phase dispatching) is being dispatched by process {owner:?}; retry when it finishes",
                request.id
            );
            request.reconcile = record.phase == UNCERTAIN;
            Record {
                owner: Some(caller.owner),
                ..record
            }
        }
        None => Record {
            session: caller.session.into(),
            phase: "dispatching".into(),
            retirement: request.echo.clone(),
            owner: Some(caller.owner),
            result: Value::Null,
        },
    };
    crate::record::store(&path, &record)?;
    Ok(Admission::Dispatch(request))
}
/// Settle a dispatched stop's record with its result, or with the error that ended it.
pub(crate) fn settle(
    paths: &Paths,
    request: &StopRequest,
    outcome: Result<&Value, (String, Option<Value>)>,
) -> Result<()> {
    let path = record_path(paths, &request.id)?;
    let mut record = crate::record::load::<Record>(&path).context("stop record missing")?;
    let mut result = match outcome {
        Ok(v) => v.clone(),
        // A structured failure (a failed reap) keeps its `error.operation` fields.
        Err((detail, operation)) => {
            let mut v = operation
                .filter(Value::is_object)
                .unwrap_or_else(|| json!({}));
            v["kind"] = json!("terminate");
            (v["phase"], v["detail"]) = (json!("failed"), json!(detail));
            v["source_session_id"] = json!(record.session);
            v
        }
    };
    if let Some(map) = result.as_object_mut() {
        map.remove("replayed"); // request-specific, never part of the op
    }
    result["id"] = json!(request.id);
    result["retirement"] = request.echo.clone();
    record.phase = result["phase"].as_str().unwrap_or("complete").into();
    (record.result, record.owner) = (result, None);
    crate::record::store(&path, &record)
}
/// The settled result of a stop record (None while it is unsettled).
pub(crate) fn recorded(paths: &Paths, id: &str) -> Result<Option<Value>> {
    let record = crate::record::load::<Record>(&record_path(paths, id)?);
    let settled = record.filter(|r| !matches!(r.phase.as_str(), "dispatching" | UNCERTAIN));
    Ok(settled.map(|r| r.result))
}
const UNCERTAIN: &str = "dispatched_uncertain";
/// Right before a synchronous stop calls its provider: durably mark the record
/// `dispatched_uncertain`, so a claimant that dies after the call is never followed by a
/// second call. A reconciling request refuses the call: the stop's effect is observed instead.
pub(crate) fn provider_call(paths: &Paths) -> Result<()> {
    let Ok(request) = STOP_REQUEST.try_with(Clone::clone) else {
        return Ok(());
    };
    ensure!(
        !request.reconcile,
        "STOP_OUTCOME_UNCERTAIN: stop {} may already have reached the provider and its process still runs; nothing was sent again; retry once it exits",
        request.id
    );
    let path = record_path(paths, &request.id)?;
    let mut record = crate::record::load::<Record>(&path).context("stop record missing")?;
    record.phase = UNCERTAIN.into();
    crate::record::store(&path, &record)
}
/// The launch a retirement stop reaps (None outside a retirement).
pub(crate) fn launch() -> Option<Option<(u32, u64)>> {
    STOP_REQUEST.try_with(|r| r.launch).ok()
}
/// `v` with the indexed echo of the retirement stop this request runs (its id and binding).
pub(crate) fn echoed(mut v: Value) -> Value {
    if let Ok(request) = STOP_REQUEST.try_with(Clone::clone) {
        (v["id"], v["retirement"]) = (json!(request.id), request.echo);
    }
    v
}
/// The public id of the stop this request runs: the admitted id of a retirement stop.
pub(crate) fn public_id() -> String {
    STOP_REQUEST
        .try_with(|r| r.id.clone())
        .unwrap_or_else(|_| uuid::Uuid::new_v4().to_string())
}
/// Settled stop records with no handoff job (synchronous stops and Codex stops that found
/// nothing to queue), for `api operations`.
pub(crate) fn operations(paths: &Paths, jobs: &[Job]) -> Result<Vec<Value>> {
    let mut ops = vec![];
    for e in fs::read_dir(dir(paths)?)?.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if let Some(id) = name
            .strip_prefix("op-")
            .and_then(|n| n.strip_suffix(".json"))
            && !jobs.iter().any(|j| j.id == id)
            && let Some(v) = recorded(paths, id)?
        {
            ops.push(v);
        }
    }
    Ok(ops)
}

#[cfg(test)]
mod tests;
