use super::super::*;

fn job(kind: &str, phase: &str, created_at: i64, thread: &str) -> Job {
    serde_json::from_value(json!({
        "id": "stop-1", "kind": kind, "target": "", "phase": phase, "detail": "",
        "created_at": created_at,
        "source": {"account":"personal","pane":"%1","tmux_session":"fixture","pid":1,
            "cwd":"/fixture","thread_id":thread,"rollout":"/fixture/rollout",
            "home":"/fixture","binary":"fake","resume_options":[]}
    }))
    .unwrap()
}

#[test]
fn a_cancelled_or_failed_stop_job_does_not_leave_a_stale_gate_on_a_live_session() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths {
        root: dir.path().join("state"),
        runtime: dir.path().join("runtime"),
    };
    let thread = uuid::Uuid::new_v4().to_string();
    let me = std::process::id();
    let start = process_info(me).unwrap().start_time;
    let gate = |phase: &str, pid: u32, start_time: u64, thread_id: &str| {
        let mut j = job("terminate", phase, daemon::now(), thread_id);
        j.id = uuid::Uuid::new_v4().to_string();
        j.source.pid = pid;
        j.source.start_time = start_time;
        save_job(&paths, &j).unwrap();
        super::super::catalog::set_stop_intent(&paths, &thread, Some(j.id.clone())).unwrap();
        j.id
    };
    let stop = |id: &str| {
        super::super::messaging_stop_intent(&paths, &thread)
            .unwrap()
            .as_deref()
            == Some(id)
    };
    // A finished stop keeps its gate: the session really was stopped.
    let done = gate("complete", me, start, &thread);
    assert!(stop(&done));
    // Cancelled, but the process it was going to stop is still the same one: stale.
    gate("cancelled", me, start, &thread);
    assert!(
        super::super::messaging_stop_intent(&paths, &thread)
            .unwrap()
            .is_none()
    );
    assert!(
        super::super::catalog::stop_intent(&paths, &thread)
            .unwrap()
            .is_none(),
        "healed in the catalog"
    );
    gate("failed", me, start, &thread);
    assert!(
        super::super::messaging_stop_intent(&paths, &thread)
            .unwrap()
            .is_none()
    );
    // The process is gone or was replaced (other start time): the gate stands.
    let replaced = gate("cancelled", me, start + 1, &thread);
    assert!(stop(&replaced));
    // A job that names another conversation never heals this one.
    let other = gate("cancelled", me, start, &uuid::Uuid::new_v4().to_string());
    assert!(stop(&other));
}

#[tokio::test]
async fn a_stop_waiting_for_idle_expires_and_releases_its_stop_gate() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths {
        root: dir.path().join("state"),
        runtime: dir.path().join("runtime"),
    };
    let thread = uuid::Uuid::new_v4().to_string();
    let now = daemon::now();
    // A stop whose client was interrupted: the worker still waits for idle.
    let old = job(
        "terminate",
        "waiting_for_idle",
        now - TERMINATE_WAIT_SECONDS - 5,
        &thread,
    );
    assert_eq!(old.expires_at(), Some(now - 5));
    super::super::catalog::set_stop_intent(&paths, &thread, Some("stop-1".into())).unwrap();
    let error = tick(&paths, &old).await.unwrap_err().to_string();
    assert!(error.contains("expired") && error.contains("nothing was stopped"));
    // Its stop gate went with it, so sends are not refused for a stop that never ran.
    assert!(
        super::super::catalog::stop_intent(&paths, &thread)
            .unwrap()
            .is_none()
    );

    // A newer stop's gate is never released by an older request's expiry.
    super::super::catalog::set_stop_intent(&paths, &thread, Some("stop-2".into())).unwrap();
    assert!(tick(&paths, &old).await.is_err());
    assert_eq!(
        super::super::catalog::stop_intent(&paths, &thread)
            .unwrap()
            .as_deref(),
        Some("stop-2")
    );

    // Within the window, other kinds and non-waiting phases keep going.
    for waiting in [
        job("terminate", "waiting_for_idle", now, &thread),
        job(
            "account",
            "waiting_for_idle",
            now - 10 * TERMINATE_WAIT_SECONDS,
            &thread,
        ),
        job(
            "terminate",
            "stopping_source",
            now - 10 * TERMINATE_WAIT_SECONDS,
            &thread,
        ),
    ] {
        tick(&paths, &waiting).await.unwrap();
    }
    // A journal that predates `expires_at` gets the default window from its creation.
    let mut explicit = job("terminate", "waiting_for_idle", now, &thread);
    explicit.expires_at = now + 7;
    assert_eq!(explicit.expires_at(), Some(now + 7));
}

/// Contract 1.73.10: a stop left awaiting a confirmation past `expires_at` settles as a decline,
/// in its worker (tick) and on a read or the supervisor sweep (both `jobs`); never approved.
#[tokio::test]
async fn an_expired_confirmation_settles_as_declined_and_never_signals_the_source() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths {
        root: dir.path().join("state"),
        runtime: dir.path().join("runtime"),
    };
    let mut source = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let start = process_info(source.id()).unwrap().start_time;
    let now = daemon::now();
    let thread = uuid::Uuid::new_v4().to_string();
    let awaiting = |phase: &str, created_at: i64| {
        let mut j = job("terminate", phase, created_at, &thread);
        (j.id, j.expires_at, j.confirmation_seq) =
            (uuid::Uuid::new_v4().to_string(), created_at + 1800, 1);
        (j.source.pid, j.source.start_time) = (source.id(), start);
        j
    };
    // The worker's own wait declines it on its next tick, for every awaiting_* phase.
    for phase in [
        "awaiting_background_approval",
        "awaiting_pause_confirmation",
        "awaiting_risk_confirmation",
    ] {
        let error = tick(&paths, &awaiting(phase, now - 1801))
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), DECLINED);
        tick(&paths, &awaiting(phase, now - 1799)).await.unwrap();
    }
    // Moves without a deadline keep waiting for an answer.
    let mut account = awaiting("awaiting_risk_confirmation", now - 10 * 1800);
    account.kind = "account".into();
    tick(&paths, &account).await.unwrap();

    // A yes read after expiry is a decline; before it, an approval.
    let expired = awaiting("awaiting_background_approval", now - 1801);
    let fresh = awaiting("awaiting_background_approval", now);
    let yes = json!({"phase":"awaiting_background_approval","sequence":1,"approve":true});
    let late = answered(&expired, "awaiting_background_approval", &yes).unwrap();
    assert_eq!(late.unwrap_err().to_string(), DECLINED);
    answered(&fresh, "awaiting_background_approval", &yes)
        .unwrap()
        .unwrap();
    assert!(answered(&fresh, "awaiting_pause_confirmation", &yes).is_none());
    // `api respond` refuses an expired confirmation, so no late yes is recorded.
    save_job(&paths, &expired).unwrap();
    save_job(&paths, &fresh).unwrap();
    let refused = respond_move_sequence(&paths, &expired.id, true, Some(1)).unwrap_err();
    assert!(
        refused
            .to_string()
            .starts_with("this move is not waiting for confirmation")
    );
    assert!(
        !jobs_dir(&paths)
            .unwrap()
            .join(format!("{}.response", expired.id))
            .exists()
    );
    // 1.73.12: with no worker to read it, a no settles the question declined at once.
    respond_move_sequence(&paths, &fresh.id, false, Some(1)).unwrap();
    assert_eq!(load_job(&paths, &fresh.id).unwrap().detail, DECLINED);
    let fresh = awaiting("awaiting_background_approval", now);
    save_job(&paths, &fresh).unwrap();

    // Without a worker, a read journals the decline and frees the session.
    super::super::catalog::set_stop_intent(&paths, &thread, Some(expired.id.clone())).unwrap();
    let read = jobs(&paths).unwrap();
    let find = |id: &str| read.iter().find(|j| j.id == id).unwrap().clone();
    let (settled, waiting) = (find(&expired.id), find(&fresh.id));
    assert_eq!(
        (settled.phase.as_str(), settled.detail.as_str()),
        ("cancelled", DECLINED)
    );
    assert!(!settled.pending() && !settled.pause_approved && !settled.risks_approved);
    let journal = load_job(&paths, &expired.id).unwrap();
    assert_eq!(
        (journal.phase.as_str(), journal.detail.as_str()),
        ("cancelled", DECLINED)
    );
    assert!(
        super::super::catalog::stop_intent(&paths, &thread)
            .unwrap()
            .is_none()
    );
    // A confirmation still within its window is untouched.
    assert_eq!(waiting.phase, "awaiting_background_approval");
    let journal = load_job(&paths, &fresh.id).unwrap();
    assert_eq!(
        (journal.phase, journal.confirmation_seq),
        (fresh.phase.clone(), 1)
    );
    // The source was never signalled.
    assert!(source.try_wait().unwrap().is_none());
    assert!(source_still_running(&settled));
    source.kill().unwrap();
    source.wait().unwrap();
}

/// 1.73.12: a worker an answer restarted takes it only for the same question (phase and
/// text); a changed question drops the old answer and is asked afresh as the next sequence.
#[tokio::test]
async fn a_restarted_worker_reuses_an_answer_only_for_the_same_question() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths {
        root: dir.path().join("state"),
        runtime: dir.path().join("runtime"),
    };
    let (now, thread) = (daemon::now(), uuid::Uuid::new_v4().to_string());
    let kind = "awaiting_background_approval";
    let mut j = job("terminate", kind, now, &thread);
    (j.expires_at, j.confirmation_seq) = (now + 1800, 1);
    save_job(&paths, &j).unwrap();
    let response = jobs_dir(&paths).unwrap().join("stop-1.response");
    let yes = json!({"phase":kind,"sequence":1,"approve":true}).to_string();
    fs::write(&response, &yes).unwrap();
    j.resumed = Some((kind.into(), "2 terminals?".into()));
    confirm(&paths, &mut j, kind, "2 terminals?").await.unwrap();
    assert_eq!(j.confirmation_seq, 1);
    fs::write(&response, &yes).unwrap();
    j.resumed = Some((kind.into(), "2 terminals?".into()));
    let changed = confirm(&paths, &mut j, kind, "5 terminals?");
    let waited = tokio::time::timeout(Duration::from_millis(300), changed).await;
    assert!(
        waited.is_err(),
        "the changed question waits for its own answer"
    );
    let journal = load_job(&paths, "stop-1").unwrap();
    assert_eq!(
        (journal.confirmation_seq, journal.detail.as_str()),
        (2, "5 terminals?")
    );
    assert!(!response.exists());
}
