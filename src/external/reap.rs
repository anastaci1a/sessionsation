//! Contract 1.78.0: a session generation is a cgroup v2 leaf. The launcher records its
//! generation (session, pid, start) and joins `<root>/sessionsation/<session>/<pid>-<start>`
//! before it execs the provider, so every descendant (fork, setsid, chdir, reparenting to
//! init) is a member. A stop binds to that one launch identity before it signals, then kills
//! exactly that leaf, waits for `populated 0`, records the bound proof in the launch record and
//! only then removes the leaf: a missing leaf alone never reads closed.
use super::*;

/// The newest generation's launch record (`operations/generations/<session>.json`).
#[derive(Serialize, Deserialize)]
struct Launch {
    pid: u32,
    start: u64,
    /// `leaf`, or `unconfined:<reason>` for a launch known to have none.
    scope: String,
    /// Tagged: the payload runs as the agent in bwrap without `/sys` (boundary `sandbox`).
    tagged: bool,
    /// The bound closure proof, written before the leaf is removed.
    #[serde(default)]
    closed: Option<Value>,
}
const MOUNT: &str = "/sys/fs/cgroup";
/// The cgroup v2 mount, or a test-owned subtree (`SESSIONSATION_CGROUP_ROOT`).
fn root() -> PathBuf {
    std::env::var_os("SESSIONSATION_CGROUP_ROOT").map_or_else(|| MOUNT.into(), PathBuf::from)
}
fn leaf_of(root: &Path, session: &str, (pid, start): (u32, u64)) -> PathBuf {
    root.join("sessionsation")
        .join(session)
        .join(format!("{pid}-{start}"))
}
/// One record per launch: `operations/generations/<session>/<pid>-<start>.json`.
fn record(paths: &Paths, session: &str, (pid, start): (u32, u64)) -> Result<PathBuf> {
    validate_name(session)?;
    let dir = paths.root.join(crate::layout::GENERATIONS).join(session);
    private_dir(&dir)?;
    Ok(dir.join(format!("{pid}-{start}.json")))
}
/// The launcher, right before its provider `exec`: record the generation, then join its
/// leaf (unless `unconfined` names why it has none). A record that cannot be written fails
/// the launch; a leaf that cannot be made is recorded as `unconfined:NO_CGROUP2`.
pub(crate) fn enter(
    paths: &Paths,
    session: &str,
    unconfined: Option<&str>,
    tagged: bool,
) -> Result<()> {
    enter_at(&root(), paths, session, unconfined, tagged)
}
fn enter_at(
    root: &Path,
    paths: &Paths,
    session: &str,
    unconfined: Option<&str>,
    tagged: bool,
) -> Result<()> {
    let pid = std::process::id();
    let start = process_info(pid)?.start_time;
    let leaf = leaf_of(root, session, (pid, start));
    let join = || -> Result<()> {
        fs::create_dir_all(&leaf)?;
        Ok(fs::write(leaf.join("cgroup.procs"), "0")?)
    };
    let scope = match unconfined {
        Some(reason) => format!("unconfined:{reason}"),
        None if join().is_ok() => "leaf".into(),
        None => "unconfined:NO_CGROUP2".into(),
    };
    let launch = Launch {
        pid,
        start,
        scope,
        tagged,
        closed: None,
    };
    let path = record(paths, session, (pid, start))?;
    crate::record::store(&path, &launch).context("GENERATION_UNRECORDED")
}
/// The launch a stop of `target` (the attached process) ends, decided before it signals:
/// the target's own launch record, or (a tagged payload) the recorded launch whose leaf the
/// target is a live member of. Never another launch: a target known to no record is a launch
/// before 1.78 when the session has no records at all, else unbound (None).
pub(crate) fn bind(paths: &Paths, session: &str, target: Option<(u32, u64)>) -> Option<(u32, u64)> {
    let (pid, start) = target?;
    let recorded = |id| record(paths, session, id).is_ok_and(|p| p.exists());
    if recorded((pid, start)) {
        return target;
    }
    let mount = root().join("sessionsation").join(session);
    let cgroup = fs::read_to_string(format!("/proc/{pid}/cgroup")).ok();
    let leaf = cgroup.and_then(|c| {
        let path = c.trim().strip_prefix("0::")?.to_owned();
        let name = Path::new(MOUNT).join(path.trim_start_matches('/'));
        let (p, s) = name.strip_prefix(&mount).ok()?.to_str()?.split_once('-')?;
        Some((p.parse().ok()?, s.parse().ok()?))
    });
    if let Some(launch) = leaf.filter(|l| alive(pid, start) && recorded(*l)) {
        return Some(launch);
    }
    let any = fs::read_dir(paths.root.join(crate::layout::GENERATIONS).join(session));
    any.map_or(true, |mut d| d.next().is_none())
        .then_some((pid, start))
}
fn reap_value(state: &str, reason: Option<&str>, leaf: Option<&Path>) -> Value {
    json!({"state":state,"reason":reason,"leaf":leaf,"observed_at":null,"boundary":null})
}
/// `populated` of a leaf's `cgroup.events`; None when unreadable.
fn populated(leaf: &Path) -> Option<bool> {
    let events = fs::read_to_string(leaf.join("cgroup.events")).ok()?;
    let value = events.lines().find_map(|l| l.strip_prefix("populated "))?;
    Some(value.trim() != "0")
}
/// The stop's reap of the `bound` generation of `session` (see [`bind`]): the public `reap`
/// object, `closed` (proof journaled, then the leaf removed), `failed` (`reason`) or
/// `unconfined`. A replay after a crash reads the journaled proof first.
pub(crate) async fn reap(paths: &Paths, session: &str, bound: Option<(u32, u64)>) -> Value {
    let reaped = reap_at(&root(), paths, session, bound).await;
    crate::agent::drain_hooks(paths); // its last hook lines reach the journal before the pipe goes
    crate::agent::drop_spool(paths, session); // Contract 1.81.15: the ended session's spool
    reaped
}
async fn reap_at(root: &Path, paths: &Paths, session: &str, bound: Option<(u32, u64)>) -> Value {
    let Some(bound) = bound else {
        return reap_value("failed", Some("REAP_UNBOUND"), None); // which launch is unknown
    };
    let Some(path) = record(paths, session, bound).ok() else {
        return reap_value("failed", Some("REAP_UNPROVEN"), None);
    };
    let Some(mut launch) = crate::record::load::<Launch>(&path) else {
        return reap_value("unconfined", Some("PRE_1_78_LAUNCH"), None);
    };
    let leaf = leaf_of(root, session, bound);
    if let Some(reason) = launch.scope.strip_prefix("unconfined:") {
        return reap_value("unconfined", Some(reason), None);
    }
    if let Some(proof) = launch.closed.clone() {
        // Replay between proof and removal: the leaf may only be removed while still empty.
        if leaf.exists() && populated(&leaf) != Some(false) {
            return reap_value("failed", Some("REAP_REPOPULATED"), Some(&leaf));
        }
        let _ = fs::remove_dir(&leaf);
        return proof;
    }
    if !leaf.exists() {
        return reap_value("failed", Some("REAP_UNPROVEN"), Some(&leaf));
    }
    let _ = fs::write(leaf.join("cgroup.kill"), "1");
    let until = std::time::Instant::now() + crate::timing::budget(Duration::from_secs(10));
    while populated(&leaf) != Some(false) {
        if std::time::Instant::now() >= until {
            let mut v = reap_value("failed", Some("STOP_REAP_TIMEOUT"), Some(&leaf));
            let procs = fs::read_to_string(leaf.join("cgroup.procs")).unwrap_or_default();
            v["procs"] = json!(procs.lines().count());
            return v;
        }
        tokio::time::sleep(crate::timing::scaled(Duration::from_millis(50))).await;
    }
    let boundary = ["root_payload", "sandbox"][usize::from(launch.tagged)];
    let proof = json!({"state":"closed","reason":null,"leaf":leaf,"observed_at":daemon::now(),
        "boundary":boundary,"generation":{"pid":launch.pid,"process_start":launch.start}});
    launch.closed = Some(proof.clone());
    if crate::record::store(&path, &launch).is_err() {
        return reap_value("failed", Some("REAP_UNPROVEN"), Some(&leaf));
    }
    let _ = fs::remove_dir(&leaf);
    proof
}
/// A reap as a stop step: a failed reap fails the stop with its code and keeps the structured
/// `reap` in `error.operation` (the leaf stays, so a successor stop repeats the kill).
pub(crate) fn checked(id: &str, reap: Value) -> Result<Value> {
    let code = match reap["reason"].as_str() {
        // Unbound: nothing proven and nothing killed; reported, never a stop failure.
        _ if reap["state"] != "failed" || reap["reason"] == "REAP_UNBOUND" => return Ok(reap),
        Some("STOP_REAP_TIMEOUT") => "STOP_REAP_TIMEOUT",
        Some("REAP_REPOPULATED") => "REAP_REPOPULATED",
        _ => "REAP_UNPROVEN",
    };
    Err(crate::session_model::NotConfirmed {
        code,
        message: format!(
            "the stopped generation could not be proven closed ({})",
            reap["leaf"]
        ),
        operation: super::retire::echoed(
            json!({"id":id,"kind":"terminate","phase":"failed","reap":reap}),
        ),
    }
    .into())
}

#[cfg(test)]
mod tests;
