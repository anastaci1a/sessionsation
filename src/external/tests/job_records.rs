//! Handoff and Space-move journals written by the 1.72.0 base (shrink-C3) load and re-save
//! byte for byte, so old records stay readable and 1.71.3 reads what this code writes.
use super::super::*;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/handoff-jobs");

/// Move, account switch, restart, terminate, relocation and pause journals in several phases.
#[test]
fn base_handoff_journals_resave_byte_for_byte() {
    let d = tempfile::tempdir().unwrap();
    let paths = Paths::new(Some(d.path().join("state"))).unwrap();
    let mut all: Vec<_> = fs::read_dir(FIXTURES)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            !p.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("space-move")
        })
        .collect();
    all.sort();
    assert_eq!(all.len(), 12);
    let mut kinds = std::collections::BTreeSet::new();
    for path in &all {
        let bytes = fs::read(path).unwrap();
        let job: Job = serde_json::from_slice(&bytes).unwrap();
        kinds.insert(format!("{}:{}", job.kind, job.relocation.is_some()));
        save_job(&paths, &job).unwrap();
        let saved = fs::read(job_path(&paths, &job.id).unwrap()).unwrap();
        assert_eq!(saved, bytes, "{}", path.display());
        // The listing parses it back unchanged (settled phases; the rest are long past the
        // start grace, so only their phase and detail are inferred).
        let listed = jobs(&paths).unwrap().into_iter().next().unwrap();
        let mut original = job.clone();
        if original.pending() {
            assert_eq!(listed.phase, "failed", "{}", path.display());
            original.phase = listed.phase.clone();
            original.detail = listed.detail.clone();
        }
        let listed = serde_json::to_vec_pretty(&listed).unwrap();
        assert_eq!(listed, serde_json::to_vec_pretty(&original).unwrap());
        fs::remove_file(job_path(&paths, &job.id).unwrap()).unwrap();
    }
    assert_eq!(
        kinds.into_iter().collect::<Vec<_>>(),
        [
            "account:false",
            "directory:true",
            "pause:false",
            "restart:true",
            "terminate:false"
        ]
    );
}

/// A journal from before `kind` and most optional fields loads with the base defaults.
#[test]
fn a_legacy_handoff_journal_loads_with_the_base_defaults() {
    let d = tempfile::tempdir().unwrap();
    let paths = Paths::new(Some(d.path().join("state"))).unwrap();
    let legacy = json!({"id":"l1","source":{"pane":"%3","tmux_session":"s","pid":7,"cwd":"/w",
        "thread_id":"t","rollout":"/r.jsonl","home":"/h","binary":"codex","resume_options":[]},
        "target":"work","phase":"failed","detail":"The move worker stopped."});
    let job: Job = serde_json::from_value(legacy).unwrap();
    save_job(&paths, &job).unwrap();
    let expected = fs::read(Path::new(FIXTURES).join("legacy-move.json")).unwrap();
    assert_eq!(fs::read(job_path(&paths, "l1").unwrap()).unwrap(), expected);
}

fn queued(paths: &Paths, id: &str, kind: &str, created_at: i64) {
    let mut job: Job = serde_json::from_slice(
        &fs::read(Path::new(FIXTURES).join("account-switch-queued.json")).unwrap(),
    )
    .unwrap();
    job.id = id.into();
    job.kind = kind.into();
    job.created_at = created_at;
    save_job(paths, &job).unwrap();
}

/// One worker per job: a held `<id>.worker-lock` refuses a second worker and a recover, and
/// a free lock still never replays a job that already left `queued`.
#[tokio::test]
async fn a_handoff_job_has_one_worker_at_a_time() {
    let d = tempfile::tempdir().unwrap();
    let paths = Paths::new(Some(d.path().join("state"))).unwrap();
    for kind in ["account", "terminate", "pause", "restart", "directory"] {
        let id = format!("one-{kind}");
        queued(&paths, &id, kind, daemon::now() - 60);
        let lock =
            crate::paths::lock_file(&jobs_dir(&paths).unwrap().join(format!("{id}.worker-lock")))
                .unwrap();
        lock.lock_exclusive().unwrap();
        let second = movement::worker(&paths, &id).await.unwrap_err();
        assert_eq!(second.to_string(), "this move already has a worker");
        let recover = movement::recover(&paths, &id).await.unwrap_err();
        assert_eq!(
            recover.to_string(),
            "the move worker is still reconciling this job; retry when it stops"
        );
        FileExt::unlock(&lock).unwrap();
        let mut started = load(&paths, &id);
        started.phase = "waiting_for_idle".into();
        save_job(&paths, &started).unwrap();
        let replay = movement::worker(&paths, &id).await.unwrap_err();
        assert!(
            replay
                .to_string()
                .starts_with("this job has already started"),
            "{replay}"
        );
        assert_eq!(load(&paths, &id).phase, "waiting_for_idle");
    }
}
fn load(paths: &Paths, id: &str) -> Job {
    serde_json::from_slice(&fs::read(job_path(paths, id).unwrap()).unwrap()).unwrap()
}

/// The dead-worker settle rule: an unfinished job whose worker is gone reads as failed only
/// after the 10 s start grace, and only then may recover take it; a young one stays as it is.
#[tokio::test]
async fn an_unfinished_job_settles_only_after_its_worker_died_and_the_grace() {
    let d = tempfile::tempdir().unwrap();
    let paths = Paths::new(Some(d.path().join("state"))).unwrap();
    for kind in ["account", "terminate", "pause"] {
        let (young, old) = (format!("young-{kind}"), format!("old-{kind}"));
        queued(&paths, &young, kind, daemon::now());
        queued(&paths, &old, kind, daemon::now() - 11);
        let listed = jobs(&paths).unwrap();
        let phase = |id: &str| listed.iter().find(|j| j.id == id).unwrap().phase.clone();
        assert_eq!(phase(&young), "queued");
        assert_eq!(phase(&old), "failed");
        assert_eq!(
            load(&paths, &old).phase,
            "queued",
            "the inference is never written"
        );
        let refused = movement::recover(&paths, &young).await.unwrap_err();
        assert!(
            refused
                .to_string()
                .starts_with("only failed or interrupted"),
            "{refused}"
        );
    }
    // A settled pause recovers without touching any session.
    let pause = movement::recover(&paths, "old-pause").await.unwrap();
    assert_eq!(pause.phase, "recovered");
}

/// Relocation's recover takes no start grace: a young directory change whose worker is gone is
/// accepted at once (a young account switch is still refused).
#[tokio::test]
async fn a_young_relocation_with_a_dead_worker_is_recovered_without_the_grace() {
    let d = tempfile::tempdir().unwrap();
    let paths = Paths::new(Some(d.path().join("state"))).unwrap();
    let mut job: Job = serde_json::from_slice(
        &fs::read(Path::new(FIXTURES).join("relocation-copying.json")).unwrap(),
    )
    .unwrap();
    job.id = "young-directory".into();
    job.phase = "waiting_for_idle".into();
    job.created_at = daemon::now();
    job.source_archived = false;
    (job.source.inactive, job.source.pane) = (true, String::new());
    let r = job.relocation.as_mut().unwrap();
    (r.move_files, r.state) = (false, "prepared".into());
    save_job(&paths, &job).unwrap();
    let recovered = movement::recover(&paths, &job.id).await.unwrap();
    assert_eq!(recovered.phase, "recovered");
    assert_eq!(recovered.relocation.unwrap().state, "rolled_back");
    queued(&paths, "young-account", "account", daemon::now());
    let refused = movement::recover(&paths, "young-account")
        .await
        .unwrap_err();
    assert!(
        refused
            .to_string()
            .starts_with("only failed or interrupted"),
        "{refused}"
    );
}

/// 1.73.13 sweep: a `queued` job whose worker took its lock and is gone fails as that worker
/// would have; a young job and one past `queued` are left alone (the latter is recover's).
#[test]
fn the_sweep_fails_a_queued_job_its_worker_left() {
    let d = tempfile::tempdir().unwrap();
    let paths = Paths::new(Some(d.path().join("state"))).unwrap();
    let old = daemon::now() - 60;
    for (id, at) in [("left", old), ("young", daemon::now()), ("waiting", old)] {
        queued(&paths, id, "terminate", at);
    }
    for id in ["left", "waiting"] {
        worker_lock(&paths, id).unwrap();
    }
    let mut waiting = load(&paths, "waiting");
    waiting.phase = "waiting_for_idle".into();
    save_job(&paths, &waiting).unwrap();
    sweep_jobs(&paths).unwrap();
    let left = load(&paths, "left");
    assert_eq!(
        (left.phase.as_str(), left.detail.as_str()),
        ("failed", NOT_STARTED)
    );
    assert_eq!(load(&paths, "young").phase, "queued");
    assert_eq!(load(&paths, "waiting").phase, "waiting_for_idle");
}

/// The sweep with its starts recorded instead of spawned.
fn sweep(paths: &Paths) -> Vec<String> {
    let started = std::sync::Mutex::new(Vec::new());
    sweep_jobs_with(paths, |_, id| {
        started.lock().unwrap().push(id.to_owned());
        Ok(())
    })
    .unwrap();
    started.into_inner().unwrap()
}
fn failed_not_started(paths: &Paths, id: &str) {
    let job = load(paths, id);
    assert_eq!(
        (job.phase.as_str(), job.detail.as_str()),
        ("failed", NOT_STARTED),
        "{id}"
    );
}

/// One start per conversation per sweep, the newest; an older one, one beside another pending
/// job, and one too old (120 s) or past its stop `expires_at` fail without a start.
#[test]
fn the_sweep_starts_only_the_newest_young_unstarted_job_alone_on_its_conversation() {
    let now = daemon::now();
    let d = tempfile::tempdir().unwrap();
    let paths = Paths::new(Some(d.path().join("state"))).unwrap();
    queued(&paths, "older", "terminate", now - 40);
    queued(&paths, "newer", "terminate", now - 20);
    assert_eq!(sweep(&paths), ["newer"]);
    failed_not_started(&paths, "older");
    assert_eq!(load(&paths, "newer").phase, "queued");

    let d = tempfile::tempdir().unwrap();
    let paths = Paths::new(Some(d.path().join("state"))).unwrap();
    queued(&paths, "pending", "terminate", now);
    queued(&paths, "beside", "terminate", now - 30);
    assert!(sweep(&paths).is_empty());
    failed_not_started(&paths, "beside");
    assert_eq!(load(&paths, "pending").phase, "queued");

    for (kind, created, expires) in [("account", now - 200, 0), ("terminate", now - 60, now - 1)] {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::new(Some(d.path().join("state"))).unwrap();
        queued(&paths, "late", kind, created);
        let mut job = load(&paths, "late");
        job.expires_at = expires;
        save_job(&paths, &job).unwrap();
        assert!(sweep(&paths).is_empty(), "{kind}");
        failed_not_started(&paths, "late");
    }
}

/// A slow worker that is alive (its `handoff-worker --job ID` argv is visible, no lock yet) is
/// left alone: the sweep neither starts nor fails it, a repeat joins it without a second worker
/// and a cancel is left for it to read.
#[tokio::test]
async fn a_slow_live_worker_is_left_alone_by_the_sweep_the_enqueue_and_cancel() {
    let d = tempfile::tempdir().unwrap();
    let paths = Paths::new(Some(d.path().join("state"))).unwrap();
    queued(&paths, "slow", "terminate", daemon::now() - 30);
    let mut worker = std::process::Command::new("sh")
        .args(["-c", "read x", "handoff-worker", "--job", "slow"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let lock = jobs_dir(&paths).unwrap().join("slow.worker-lock");
    assert!(sweep(&paths).is_empty());
    assert_eq!(load(&paths, "slow").phase, "queued");
    let job = load(&paths, "slow");
    let opts = MoveOptions::default();
    let policy = EnqueuePolicy::default();
    let joined = enqueue_with_id(
        &paths,
        job.source,
        &job.target,
        opts,
        None,
        "terminate",
        policy,
    );
    assert_eq!(joined.unwrap().id, "slow");
    assert!(!lock.exists(), "no second worker was started");
    cancel_move(&paths, "slow").unwrap();
    assert!(lock.with_extension("cancel").exists());
    assert_eq!(load(&paths, "slow").phase, "queued");
    worker.kill().unwrap();
    worker.wait().unwrap();
}

/// A job whose worker died past `queued` (`waiting_for_idle`): a request on its conversation
/// fails it as the worker would have; a saved switch's join-only request still answers
/// SESSION_STATE_UNVERIFIED (1.73.9); one that changed something is named for recover, and a
/// cancel of it is refused before any cancel request is written (inside the grace: wait).
#[test]
fn a_dead_worker_past_queued_is_failed_or_named_for_recover() {
    let now = daemon::now();
    let setup = |id: &str, created: i64, archived: bool| {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::new(Some(d.path().join("state"))).unwrap();
        queued(&paths, id, "terminate", created);
        let mut job = load(&paths, id);
        (job.phase, job.source_archived) = ("waiting_for_idle".into(), archived);
        save_job(&paths, &job).unwrap();
        worker_lock(&paths, id).unwrap();
        (d, paths, job)
    };
    let enqueue = |paths: &Paths, job: &Job, join_only: bool| {
        let policy = EnqueuePolicy {
            join_only,
            ..Default::default()
        };
        let (opts, source) = (MoveOptions::default(), job.source.clone());
        let r = enqueue_with_id(paths, source, &job.target, opts, None, "terminate", policy);
        format!("{:#}", r.unwrap_err())
    };
    let (_d, paths, job) = setup("dead", now - 60, false);
    assert_eq!(enqueue(&paths, &job, true), "SESSION_STATE_UNVERIFIED");
    assert_eq!(load(&paths, "dead").phase, "failed");

    let (_d, paths, job) = setup("archived", now - 60, true);
    let refused = enqueue(&paths, &job, false);
    assert!(
        refused.ends_with("its worker is gone: api recover archived"),
        "{refused}"
    );
    assert_eq!(load(&paths, "archived").phase, "waiting_for_idle");
    let refused = format!("{:#}", cancel_move(&paths, "archived").unwrap_err());
    assert!(
        refused.ends_with("recover must undo: api recover archived"),
        "{refused}"
    );
    let cancel = jobs_dir(&paths).unwrap().join("archived.cancel");
    assert!(!cancel.exists());

    let (_d, paths, _) = setup("young", now, true);
    let refused = format!("{:#}", cancel_move(&paths, "young").unwrap_err());
    assert!(
        refused.ends_with("wait 10 s, then api recover young"),
        "{refused}"
    );
}

/// `api respond ID no` to a non-stop job no worker runs settles it as declined at once.
#[test]
fn a_no_to_a_workerless_move_question_settles_it_declined() {
    let d = tempfile::tempdir().unwrap();
    let paths = Paths::new(Some(d.path().join("state"))).unwrap();
    queued(&paths, "ask", "account", daemon::now() - 60);
    let mut job = load(&paths, "ask");
    (job.phase, job.confirmation_seq) = ("awaiting_risk_approval".into(), 1);
    save_job(&paths, &job).unwrap();
    respond_move_sequence(&paths, "ask", false, Some(1)).unwrap();
    let job = load(&paths, "ask");
    assert_eq!(
        (job.phase.as_str(), job.detail.as_str()),
        ("cancelled", DECLINED)
    );
}

/// A no to a workerless question whose job recover must undo is refused before `.response`.
#[test]
fn a_no_to_a_job_recover_must_undo_writes_no_response() {
    let d = tempfile::tempdir().unwrap();
    let paths = Paths::new(Some(d.path().join("state"))).unwrap();
    queued(&paths, "ask", "account", daemon::now() - 60);
    let mut job = load(&paths, "ask");
    (job.phase, job.confirmation_seq) = ("awaiting_risk_approval".into(), 1);
    job.source_archived = true;
    save_job(&paths, &job).unwrap();
    let refused = format!(
        "{:#}",
        respond_move_sequence(&paths, "ask", false, Some(1)).unwrap_err()
    );
    assert!(refused.ends_with("api recover ask"), "{refused}");
    assert!(!jobs_dir(&paths).unwrap().join("ask.response").exists());
    assert_eq!(load(&paths, "ask").phase, "awaiting_risk_approval");
}

/// Jobs without a conversation id are told apart by pane; a busy `queue.lock` skips the tick.
#[test]
fn the_sweep_keys_by_pane_without_a_conversation_and_skips_a_busy_queue_lock() {
    let d = tempfile::tempdir().unwrap();
    let paths = Paths::new(Some(d.path().join("state"))).unwrap();
    for (id, pane) in [("a", "%1"), ("b", "%2")] {
        queued(&paths, id, "terminate", daemon::now() - 20);
        let mut job = load(&paths, id);
        (job.source.thread_id, job.source.pane) = (String::new(), pane.into());
        save_job(&paths, &job).unwrap();
    }
    let queue = jobs_dir(&paths).unwrap().join("queue.lock");
    let held = crate::paths::lock_existing_parent(&queue).unwrap();
    assert!(sweep(&paths).is_empty(), "a busy queue.lock skips the tick");
    assert_eq!(load(&paths, "a").phase, "queued");
    drop(held);
    let mut started = sweep(&paths);
    started.sort();
    assert_eq!(started, ["a", "b"]);
}

/// A queued job's worker outlasts a brief probe of its lock (it then runs, here failing).
#[tokio::test]
async fn a_worker_retries_past_a_brief_probe_of_its_lock() {
    let d = tempfile::tempdir().unwrap();
    let paths = Paths::new(Some(d.path().join("state"))).unwrap();
    queued(&paths, "probed", "pause", daemon::now());
    let probe = worker_lock(&paths, "probed").unwrap();
    probe.try_lock_exclusive().unwrap();
    let release = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(200));
        drop(probe);
    });
    let ran = movement::worker(&paths, "probed").await;
    release.join().unwrap();
    let error = format!("{:#}", ran.unwrap_err());
    assert!(!error.contains("already has a worker"), "{error}");
    assert_ne!(load(&paths, "probed").phase, "queued");
}
