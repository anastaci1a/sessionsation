//! Contract 1.78.0: a session generation is a cgroup v2 leaf. The launcher joins
//! `<root>/sessionsation/<session>/<pid>-<start>` right before it execs the provider, so
//! every descendant (fork, setsid, chdir, reparenting to init) is a member. A stop kills
//! the session's leaves, waits for `populated 0`, records that bound proof in the session's
//! launch record and only then removes the leaves: a missing leaf alone never reads closed.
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
    /// The bound closure proof, written before the leaves are removed.
    #[serde(default)]
    closed: Option<Value>,
}
const CGROUP2_SUPER_MAGIC: i64 = 0x6367_7270;
/// The cgroup v2 mount (`SESSIONSATION_CGROUP_ROOT` names a test-owned subtree or an emulated
/// directory for tests).
fn root() -> PathBuf {
    std::env::var_os("SESSIONSATION_CGROUP_ROOT")
        .map_or_else(|| "/sys/fs/cgroup".into(), PathBuf::from)
}
fn session_dir(root: &Path, session: &str) -> PathBuf {
    root.join("sessionsation").join(session)
}
fn record(paths: &Paths, session: &str) -> Result<PathBuf> {
    validate_name(session)?;
    let dir = paths.root.join(crate::layout::GENERATIONS);
    private_dir(&dir)?;
    Ok(dir.join(format!("{session}.json")))
}
/// The launcher, right before its provider `exec`: join a fresh leaf (unless `unconfined`
/// names why this launch has none) and record the generation. Best effort: a launch never
/// fails here; without a record a stop reports `unconfined` (`PRE_1_78_LAUNCH`), never closed.
pub(crate) fn enter(paths: &Paths, session: &str, unconfined: Option<&str>, tagged: bool) {
    enter_at(&root(), paths, session, unconfined, tagged);
}
fn enter_at(root: &Path, paths: &Paths, session: &str, unconfined: Option<&str>, tagged: bool) {
    let pid = std::process::id();
    let Ok(start) = process_info(pid).map(|i| i.start_time) else {
        return;
    };
    let join = || -> Result<()> {
        let leaf = session_dir(root, session).join(format!("{pid}-{start}"));
        fs::create_dir_all(leaf.parent().context("leaf parent")?)?;
        if let Err(e) = fs::create_dir(&leaf) {
            ensure!(e.kind() == std::io::ErrorKind::AlreadyExists, "{e}");
        }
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
    let _ = record(paths, session).and_then(|path| crate::record::store(&path, &launch));
}
fn reap_value(state: &str, reason: Option<&str>, leaf: Option<&Path>) -> Value {
    json!({"state":state,"reason":reason,"leaf":leaf,"observed_at":null,"boundary":null})
}
/// `populated` of a leaf's `cgroup.events`; None when unreadable.
fn populated(leaf: &Path) -> Option<bool> {
    let events = fs::read_to_string(leaf.join("cgroup.events")).ok()?;
    events
        .lines()
        .find_map(|l| l.strip_prefix("populated "))
        .map(|v| v.trim() != "0")
}
fn remove(root: &Path, leaf: &Path) -> std::io::Result<()> {
    let c = std::ffi::CString::new(root.as_os_str().as_encoded_bytes()).unwrap_or_default();
    let mut s: libc::statfs = unsafe { std::mem::zeroed() };
    let cgroupfs =
        unsafe { libc::statfs(c.as_ptr(), &mut s) == 0 } && s.f_type as i64 == CGROUP2_SUPER_MAGIC;
    if cgroupfs {
        fs::remove_dir(leaf) // a cgroup's interface files go with it
    } else {
        fs::remove_dir_all(leaf) // an emulated (test) leaf is plain files
    }
}
/// The stop's reap of every leaf of `session` (no new generation starts while its stop is
/// unsettled: admission refuses launches and resumes meanwhile). The result is the public
/// `reap` object: `closed` (proof journaled, then leaves removed), `failed` (with `reason`)
/// or `unconfined`. A replay after a crash reads the journaled proof first.
pub(crate) async fn reap(paths: &Paths, session: &str) -> Value {
    reap_at(&root(), paths, session).await
}
async fn reap_at(root: &Path, paths: &Paths, session: &str) -> Value {
    let path = match record(paths, session) {
        Ok(path) => path,
        Err(_) => return reap_value("failed", Some("REAP_UNPROVEN"), None),
    };
    let Some(mut launch) = crate::record::load::<Launch>(&path) else {
        return reap_value("unconfined", Some("PRE_1_78_LAUNCH"), None);
    };
    if let Some(reason) = launch.scope.strip_prefix("unconfined:") {
        return reap_value("unconfined", Some(reason), None);
    }
    let dir = session_dir(root, session);
    let leaves: Vec<PathBuf> = fs::read_dir(&dir)
        .map(|entries| {
            let dirs = entries.flatten().filter(|e| e.path().is_dir());
            dirs.map(|e| e.path()).collect()
        })
        .unwrap_or_default();
    if let Some(proof) = launch.closed.clone() {
        // Replay between proof and removal: a leaf may only be removed while still empty.
        for leaf in &leaves {
            if populated(leaf) != Some(false) {
                return reap_value("failed", Some("REAP_REPOPULATED"), Some(leaf));
            }
            let _ = remove(root, leaf);
        }
        let _ = fs::remove_dir(&dir);
        return proof;
    }
    if leaves.is_empty() {
        return reap_value("failed", Some("REAP_UNPROVEN"), Some(&dir));
    }
    for leaf in &leaves {
        let _ = fs::write(leaf.join("cgroup.kill"), "1");
    }
    let until = std::time::Instant::now() + crate::timing::budget(Duration::from_secs(10));
    while let Some(busy) = leaves.iter().find(|l| populated(l) != Some(false)) {
        if std::time::Instant::now() >= until {
            let mut v = reap_value("failed", Some("STOP_REAP_TIMEOUT"), Some(busy));
            v["procs"] = json!(
                fs::read_to_string(busy.join("cgroup.procs")).map_or(0, |p| p.lines().count())
            );
            return v;
        }
        tokio::time::sleep(crate::timing::scaled(Duration::from_millis(50))).await;
    }
    let boundary = ["root_payload", "sandbox"][usize::from(launch.tagged)];
    let proof = json!({"state":"closed","reason":null,"leaf":dir,"observed_at":daemon::now(),"boundary":boundary});
    launch.closed = Some(proof.clone());
    if crate::record::store(&path, &launch).is_err() {
        return reap_value("failed", Some("REAP_UNPROVEN"), Some(&dir));
    }
    for leaf in &leaves {
        let _ = remove(root, leaf);
    }
    let _ = fs::remove_dir(&dir);
    proof
}
/// A reap as a stop step: a failed reap fails the stop with its code (the leaves stay, so a
/// successor stop repeats the kill).
pub(crate) fn checked(reap: Value) -> Result<Value> {
    if reap["state"] == "failed" {
        bail!(
            "{}: the session's generation could not be proven closed ({}); its leaf is kept for a successor stop",
            reap["reason"].as_str().unwrap_or("REAP_UNPROVEN"),
            reap["leaf"]
        );
    }
    Ok(reap)
}

#[cfg(test)]
mod tests;
