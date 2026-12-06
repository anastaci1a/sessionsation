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
/// The stop this request dispatches: its id and the retirement echo every response carries.
#[derive(Clone)]
pub(crate) struct StopRequest {
    pub id: String,
    pub echo: Value,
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
/// Claim stop `id` for `retirement`: the claim file is created exclusively, so one stop has
/// one retirement for good. Ok(false) when another retirement owns it.
fn claim(paths: &Paths, retirement: &str, id: &str) -> Result<bool> {
    validate_name(id)?;
    let path = dir(paths)?.join("claims").join(id);
    match OpenOptions::new().write(true).create_new(true).open(&path) {
        Ok(mut file) => {
            std::io::Write::write_all(&mut file, retirement.as_bytes())?;
            file.sync_all()?;
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            Ok(fs::read_to_string(&path)? == retirement)
        }
        Err(e) => Err(e.into()),
    }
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
    let echo = |id: &str, succeeds: Option<&str>| json!({"id":retirement,"op":id,"succeeds":succeeds,"session":caller.session,"generation":caller.generation});
    // Rule 1, child first: the op this request names, even after a later successor.
    if let Some(child) = index.ops.iter().find(|e| e.succeeds.as_deref() == succeeds) {
        let request = StopRequest {
            id: child.id.clone(),
            echo: echo(&child.id, child.succeeds.as_deref()),
        };
        return match lookup(&child.id)? {
            Some(mut v) => {
                v["latest"] = json!(index.ops.last().map(|e| &e.id));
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
    let request = StopRequest {
        echo: echo(&id, succeeds),
        id,
    };
    dispatch(paths, request, caller)
}
/// Claim `request`'s dispatch for this caller under the succession lock: write its record
/// (or take over one whose claimant is gone); a live claimant's stop is in progress.
fn dispatch(paths: &Paths, request: StopRequest, caller: &Caller) -> Result<Admission> {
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
/// The settled result of a stop record (None while `dispatching`).
pub(crate) fn recorded(paths: &Paths, id: &str) -> Result<Option<Value>> {
    let record = crate::record::load::<Record>(&record_path(paths, id)?);
    Ok(record
        .filter(|r| r.phase != "dispatching")
        .map(|r| r.result))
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
