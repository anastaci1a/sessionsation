//! Contract 1.78.0: stop succession per retirement. `api stop --retirement R [--succeeds P]`
//! admits under R's lock: the index (`<R>.json`: session, generation, ops) names each stop of R,
//! and every stop of R has a record (`op-<id>.json`) written before it is dispatched, so a
//! lost acknowledgement or a crash at any cut replays or resumes the same id, never a second
//! stop. A Codex stop's handoff job (same id) is authoritative once it exists.
use super::*;

#[derive(Serialize, Deserialize)]
struct Index {
    session: String,
    generation: String,
    /// The process (pid, start) attached when R began; another one is a reattachment.
    attachment: Option<(u32, u64)>,
    ops: Vec<Entry>,
}
#[derive(Clone, Serialize, Deserialize)]
struct Entry {
    id: String,
    succeeds: Option<String>,
    /// A predecessor that entered R by its first `--succeeds` (it was not dispatched for R).
    #[serde(default)]
    bound: bool,
}
/// A stop record: `dispatching` until its request settles it with the result (or error).
#[derive(Serialize, Deserialize)]
struct Record {
    session: String,
    phase: String,
    retirement: Value,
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
const MISMATCH: &str = "STOP_SUCCESSION_MISMATCH";
fn dir(paths: &Paths) -> Result<PathBuf> {
    let dir = paths.root.join(crate::layout::STOP_RETIREMENTS);
    private_dir(&dir)?;
    Ok(dir)
}
fn record_path(paths: &Paths, id: &str) -> Result<PathBuf> {
    validate_name(id)?;
    Ok(dir(paths)?.join(format!("op-{id}.json")))
}
/// A deterministic stop id of (R, P): racing admissions agree on the one successor.
fn child_id(retirement: &str, succeeds: Option<&str>) -> String {
    let h = crate::generation::hex(format!("{retirement}\0{}", succeeds.unwrap_or_default()));
    format!("stop-{}", &h[..32])
}
fn settled_failed(phase: &str) -> bool {
    matches!(phase, "failed" | "cancelled" | "recovered")
}
/// Admit a retirement stop. `lookup` reads an op's current public value (a job, else its
/// record's settled result); None for an unknown op or a record still `dispatching`.
pub(crate) fn admit(
    paths: &Paths,
    retirement: &str,
    succeeds: Option<&str>,
    (session, generation): (&str, &str),
    attachment: Option<(u32, u64)>,
    lookup: impl Fn(&str) -> Result<Option<Value>>,
) -> Result<Admission> {
    validate_name(retirement)?;
    let index_path = dir(paths)?.join(format!("{retirement}.json"));
    let _lock =
        crate::paths::lock_existing_parent(&dir(paths)?.join(format!("{retirement}.lock")))?;
    let mut index = crate::record::load::<Index>(&index_path).unwrap_or(Index {
        session: session.into(),
        generation: generation.into(),
        attachment,
        ops: vec![],
    });
    let reattached = attachment.is_some_and(|a| index.attachment.is_some_and(|r| r != a));
    ensure!(
        index.session == session && index.generation == generation && !reattached,
        "{MISMATCH}: retirement {retirement} is bound to session {} at generation {} (process {:?})",
        index.session,
        index.generation,
        index.attachment
    );
    let echo = |id: &str, succeeds: Option<&str>| json!({"id":retirement,"op":id,"succeeds":succeeds,"session":session,"generation":generation});
    // Rule 1, child first: the op this request names, even after a later successor.
    if let Some(child) = index.ops.iter().find(|e| e.succeeds.as_deref() == succeeds) {
        let latest = index.ops.last().map(|e| e.id.clone());
        return Ok(match lookup(&child.id)? {
            Some(mut v) => {
                v["latest"] = json!(latest);
                Admission::Replay(v)
            }
            // The index-before-record cut, or a record still dispatching: resume that id.
            None => {
                let request = StopRequest {
                    id: child.id.clone(),
                    echo: echo(&child.id, child.succeeds.as_deref()),
                };
                dispatching(paths, &request, session)?;
                Admission::Dispatch(request)
            }
        });
    }
    if let Some(p) = succeeds {
        // Rule 2: `lookup` reads settled state (an expired stop question reads cancelled).
        let prior = lookup(p)?;
        let member = index.ops.iter().any(|e| e.id == p);
        if index.ops.is_empty() {
            let prior =
                prior.with_context(|| format!("{MISMATCH}: {p} is not a stop operation"))?;
            let phase = prior["phase"].as_str().unwrap_or_default();
            // Rule 3, first binding: a settled failed stop of this session, in no other R.
            let foreign = fs::read_dir(dir(paths)?)?.flatten().any(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                name.ends_with(".json")
                    && !name.starts_with("op-")
                    && crate::record::load::<Index>(&e.path())
                        .is_some_and(|i| i.ops.iter().any(|o| o.id == p))
            });
            ensure!(
                prior["kind"] == "terminate"
                    && prior["source_session_id"] == session
                    && settled_failed(phase)
                    && !foreign,
                "{MISMATCH}: {p} is not a failed stop of session {session} free to bind (kind {}, phase {phase})",
                prior["kind"]
            );
            index.ops.push(Entry {
                id: p.into(),
                succeeds: None,
                bound: true,
            });
        } else {
            // Rule 5 (amendment a): a successor names a member of R. A member that is not the
            // latest has a child, which rule 1 already returned: here P is the latest.
            ensure!(
                member,
                "{MISMATCH}: {p} is not a stop of retirement {retirement}"
            );
            // A member whose record is still dispatching is unsettled.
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
    index.ops.push(Entry {
        id: id.clone(),
        succeeds: succeeds.map(str::to_owned),
        bound: false,
    });
    crate::record::store(&index_path, &index)?; // the index before the record
    let request = StopRequest {
        echo: echo(&id, succeeds),
        id,
    };
    dispatching(paths, &request, session)?;
    Ok(Admission::Dispatch(request))
}
/// Write (or keep) the `dispatching` record of `request` before it is dispatched.
fn dispatching(paths: &Paths, request: &StopRequest, session: &str) -> Result<()> {
    let path = record_path(paths, &request.id)?;
    if crate::record::load::<Record>(&path).is_none() {
        let record = Record {
            session: session.into(),
            phase: "dispatching".into(),
            retirement: request.echo.clone(),
            result: Value::Null,
        };
        crate::record::store(&path, &record)?;
    }
    Ok(())
}
/// Settle a dispatched stop's record with its result, or with the error that ended it.
pub(crate) fn settle(
    paths: &Paths,
    request: &StopRequest,
    outcome: Result<&Value, String>,
) -> Result<()> {
    let path = record_path(paths, &request.id)?;
    let mut record = crate::record::load::<Record>(&path).context("stop record missing")?;
    (record.phase, record.result) = match outcome {
        Ok(v) => (v["phase"].as_str().unwrap_or("complete").into(), v.clone()),
        Err(e) => {
            let error = json!({"id":request.id,"kind":"terminate","phase":"failed","detail":e,"source_session_id":record.session,"retirement":request.echo});
            ("failed".into(), error)
        }
    };
    crate::record::store(&path, &record)
}
/// The settled result of a stop record (None while `dispatching`).
pub(crate) fn recorded(paths: &Paths, id: &str) -> Result<Option<Value>> {
    let record = crate::record::load::<Record>(&record_path(paths, id)?);
    Ok(record
        .filter(|r| r.phase != "dispatching")
        .map(|r| r.result))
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
