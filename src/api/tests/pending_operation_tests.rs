use super::super::*;

#[test]
fn pending_stops_are_listed_with_their_expiry_per_session() {
    let job = |id: &str, kind: &str, phase: &str, thread: &str| -> external::Job {
        serde_json::from_value(json!({"id":id,"kind":kind,"target":"","phase":phase,"detail":"",
            "created_at":100,"source":{"account":"a","pane":"%1","tmux_session":"t","pid":1,
            "cwd":"/","thread_id":thread,"rollout":"/r","home":"/h","binary":"b","resume_options":[]}}))
        .unwrap()
    };
    let jobs = vec![
        job("s", "terminate", "waiting_for_idle", "one"),
        job("m", "account", "queued", "one"),
        job("done", "terminate", "complete", "one"),
        job("other", "terminate", "waiting_for_idle", "two"),
    ];
    let listed = pending_operations(&jobs, "one", None);
    assert_eq!(listed.as_array().unwrap().len(), 2);
    assert_eq!(listed[0]["kind"], "stop");
    assert_eq!(listed[0]["phase"], "waiting_for_idle");
    assert_eq!(
        listed[0]["expires_at"],
        100 + external::TERMINATE_WAIT_SECONDS
    );
    assert_eq!(listed[1]["kind"], "switch");
    assert!(listed[1]["expires_at"].is_null());
    assert_eq!(pending_operations(&jobs, "none", None), json!([]));
}

/// 1.77.1 (review row 1): a queued pause journaled between the `jobs` read and the
/// journal scan is not listed: a handoff job's row comes from the `jobs` read alone.
#[test]
fn a_handoff_job_journaled_after_the_jobs_read_is_not_listed() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::new(Some(tmp.path().join("state"))).unwrap();
    let thread = uuid::Uuid::new_v4().to_string();
    let jobs: Vec<external::Job> = vec![]; // the jobs read, before the pause exists
    let dir = paths.root.join(layout::HANDOFF_JOBS);
    crate::paths::private_dir(&dir).unwrap();
    let pause = json!({"id":"p","kind":"pause","phase":"queued","source":{"thread_id":thread}});
    std::fs::write(dir.join("p.json"), pause.to_string()).unwrap();
    let blocking = crate::lifecycle::PendingIndex::scan(&paths)
        .get(&thread)
        .unwrap();
    assert_eq!(
        pending_operations(&jobs, &thread, blocking.as_ref()),
        json!([])
    );
    // Whatever the scan names for a handoff job, its phase never lists it.
    let handoff = |phase: &str| crate::lifecycle::Pending {
        id: "p".into(),
        kind: "pause",
        phase: phase.into(),
        answer: None,
        recover: false,
        handoff: true,
    };
    for phase in ["queued", "waiting_for_idle", "complete"] {
        let listed = pending_operations(&jobs, &thread, Some(&handoff(phase)));
        assert_eq!(listed, json!([]), "{phase}");
    }
    // A journal-only operation is listed while unsettled, never once settled.
    let journal = |phase: &str| crate::lifecycle::Pending {
        id: "r".into(),
        kind: "resume",
        phase: phase.into(),
        answer: None,
        recover: false,
        handoff: false,
    };
    let listed = pending_operations(&jobs, &thread, Some(&journal("uncertain")));
    assert_eq!(listed[0]["id"], "r");
    assert_eq!(listed[0]["unresolved"], true);
    assert_eq!(
        pending_operations(&jobs, &thread, Some(&journal("complete"))),
        json!([])
    );
}

/// 1.77.1 (review row 2): a snapshot written by 1.77.0 with a settled job's row is read
/// without it by `state --cached` and the disk-full fallback; a stalled row stays.
#[tokio::test]
async fn a_1_77_0_snapshot_row_of_a_settled_job_is_dropped_by_every_reader() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::new(Some(tmp.path().join("state"))).unwrap();
    let complete = json!({"id":"done","kind":"stop","phase":"complete","created_at":null,"expires_at":null,
        "unresolved":false,"question":null,"confirmation_seq":null,"resolve":null});
    let stalled = json!({"id":"stalled","kind":"stop","phase":"failed","created_at":1,"expires_at":null,
        "unresolved":true,"question":null,"confirmation_seq":null,"resolve":"api recover stalled"});
    let queued = json!({"id":"queued","kind":"pause","phase":"queued","created_at":1,"expires_at":null,
        "unresolved":false,"question":null,"confirmation_seq":null,"resolve":null});
    let snapshot = json!({"observed_at":daemon::now(),"accounts":[],"sessions":[
        {"id":"s1","pending_operations":[complete, stalled.clone(), queued.clone()]}]});
    write_snapshot(&paths, ArchiveFilter::Active, &snapshot); // unfiltered, as 1.77.0 wrote it
    let want = json!([stalled, queued]);
    let cached = state_cached(&paths, ArchiveFilter::Active).await.unwrap();
    assert_eq!(cached["snapshot"]["cached"], true, "{cached}");
    assert_eq!(cached["sessions"][0]["pending_operations"], want);
    let enospc = anyhow::Error::new(std::io::Error::from_raw_os_error(libc::ENOSPC));
    let served = serve_snapshot_when_disk_full(&paths, ArchiveFilter::Active, enospc).unwrap();
    assert_eq!(served["sessions"][0]["pending_operations"], want);
}
