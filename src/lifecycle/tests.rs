use super::*;
use fs2::FileExt;
use serde_json::json;
#[test]
fn failed_handoff_keeps_reservation_until_recovery_worker_exits() {
    let d = tempfile::tempdir().unwrap();
    let p = Paths::new(Some(d.path().join("state"))).unwrap();
    let thread = uuid::Uuid::new_v4().to_string();
    private_dir(&p.root.join(crate::layout::HANDOFF_JOBS)).unwrap();
    fs::write(
        p.root.join(crate::layout::HANDOFF_JOBS).join("move.json"),
        serde_json::to_vec(&json!({"id":"move","source":{"thread_id":thread},"phase":"failed"}))
            .unwrap(),
    )
    .unwrap();
    let lock = lock_file(
        &p.root
            .join(crate::layout::HANDOFF_JOBS)
            .join("move.worker-lock"),
    )
    .unwrap();
    lock.lock_exclusive().unwrap();
    assert_eq!(pending(&p, &thread, None).unwrap().as_deref(), Some("move"));
    assert!(admit(&p, &thread, None).is_err());
    assert!(admit(&p, &thread, Some("move")).is_ok());
    drop(lock);
    assert!(admit(&p, &thread, None).is_ok());
}
#[test]
fn competing_operations_reject_pending_and_uncertain_resumes_but_allow_original_handoff() {
    let d = tempfile::tempdir().unwrap();
    let p = Paths::new(Some(d.path().join("state"))).unwrap();
    let thread = uuid::Uuid::new_v4().to_string();
    private_dir(&p.root.join(crate::layout::RESUMPTIONS)).unwrap();
    for phase in [
        "admitted",
        "preparing",
        "creating_terminal",
        "dispatching",
        "transferring",
        "uncertain",
    ] {
        fs::write(p.root.join(crate::layout::RESUMPTIONS).join("original.json"), serde_json::to_vec(&json!({"conversation_id":thread,"request":{"request_id":"original"},"phase":phase})).unwrap()).unwrap();
        assert!(admit(&p, &thread, Some("competing")).is_err(), "{phase}");
        let original = admit(&p, &thread, Some("original")).unwrap();
        assert!(
            admit(&p, &thread, Some("original")).is_err(),
            "simultaneous admission must lock"
        );
        drop(original);
    }
    fs::write(p.root.join(crate::layout::RESUMPTIONS).join("original.json"), serde_json::to_vec(&json!({"conversation_id":thread,"request":{"request_id":"original"},"phase":"running"})).unwrap()).unwrap();
    assert!(admit(&p, &thread, None).is_ok());
    private_dir(&p.root.join(crate::layout::CONVERSATION_OPERATIONS)).unwrap();
    fs::write(
        p.root
            .join(crate::layout::CONVERSATION_OPERATIONS)
            .join("archive.json"),
        serde_json::to_vec(
            &json!({"id":"archive","session":{"conversation_id":thread},"phase":"queued"}),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(admit(&p, &thread, None).is_err());
    private_dir(&p.root.join(crate::layout::HANDOFF_JOBS)).unwrap();
    fs::write(
        p.root.join(crate::layout::HANDOFF_JOBS).join("move.json"),
        serde_json::to_vec(
            &json!({"id":"move","source":{"thread_id":thread},"phase":"launching_target"}),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(ensure_no_handoff(&p, &thread, None).is_err());
    assert!(ensure_no_handoff(&p, &thread, Some("move")).is_ok());
}
/// A journal entry parsed once and served from memory answers like a fresh read, and a
/// rewrite, removal or corruption of the file is seen on the next pass.
#[test]
fn cached_journal_entries_follow_the_files() {
    let d = tempfile::tempdir().unwrap();
    let p = Paths::new(Some(d.path().join("state"))).unwrap();
    let (a, b) = (
        uuid::Uuid::new_v4().to_string(),
        uuid::Uuid::new_v4().to_string(),
    );
    let dir = p.root.join(crate::layout::CONVERSATION_OPERATIONS);
    private_dir(&dir).unwrap();
    let put = |name: &str, id: &str, thread: &str, phase: &str| {
        fs::write(
            dir.join(name),
            serde_json::to_vec(
                &json!({"id":id,"session":{"conversation_id":thread},"phase":phase,"noise":[1,2,3]}),
            )
            .unwrap(),
        )
        .unwrap();
    };
    let answer = |thread: &str| {
        let cached = (
            pending_detail(&p, thread, None),
            PendingIndex::scan(&p).get(thread),
        );
        crate::file_cache::trust_fresh_stamps(false);
        let fresh = (
            pending_detail(&p, thread, None),
            PendingIndex::scan(&p).get(thread),
        );
        crate::file_cache::trust_fresh_stamps(true);
        let text = |r: Result<Option<Pending>>| r.map_err(|e| format!("{e:#}"));
        assert_eq!(text(cached.0), text(fresh.0), "{thread}");
        assert_eq!(text(cached.1), text(fresh.1), "{thread}");
        pending_detail(&p, thread, None).map_err(|e| format!("{e:#}"))
    };
    crate::file_cache::trust_fresh_stamps(true);
    put("x.json", "x", &a, "queued");
    put("y.json", "y", &b, "complete");
    for _ in 0..2 {
        assert_eq!(answer(&a).unwrap().unwrap().id, "x");
        assert!(answer(&b).unwrap().is_none());
    }
    // Rewritten in place (different size): no longer blocks.
    put("x.json", "x", &a, "cancelled");
    assert!(answer(&a).unwrap().is_none());
    // Another operation appears for the same conversation.
    put("z.json", "z", &a, "queued");
    assert_eq!(answer(&a).unwrap().unwrap().id, "z");
    // Removed.
    fs::remove_file(dir.join("z.json")).unwrap();
    assert!(answer(&a).unwrap().is_none());
    // Corrupted: blocks with the parse error, like a fresh read.
    fs::write(dir.join("y.json"), b"{").unwrap();
    assert!(answer(&b).is_err());
    crate::file_cache::trust_fresh_stamps(false);
}
/// One pass over the journals answers every conversation exactly as a scan per
/// conversation does, including which ones an unreadable journal blocks.
#[test]
fn the_batch_index_answers_like_a_scan_per_conversation() {
    let d = tempfile::tempdir().unwrap();
    let p = Paths::new(Some(d.path().join("state"))).unwrap();
    let ids: Vec<String> = (0..6).map(|_| uuid::Uuid::new_v4().to_string()).collect();
    let write = |dir: &str, name: &str, v: Value| {
        private_dir(&p.root.join(dir)).unwrap();
        fs::write(p.root.join(dir).join(name), serde_json::to_vec(&v).unwrap()).unwrap();
    };
    let compare = |p: &Paths| {
        let index = PendingIndex::scan(p);
        for id in ids.iter().map(String::as_str).chain(["unknown-thread"]) {
            let one = pending_detail(p, id, None).map_err(|e| format!("{e:#}"));
            let batch = index.get(id).map_err(|e| format!("{e:#}"));
            assert_eq!(one, batch, "{id}");
        }
    };
    compare(&p);
    write(
        crate::layout::RESUMPTIONS,
        "a.json",
        json!({"conversation_id":ids[0],"request":{"request_id":"a"},"phase":"uncertain"}),
    );
    write(
        crate::layout::CONVERSATION_OPERATIONS,
        "b.json",
        json!({"id":"b","session":{"conversation_id":ids[1]},"phase":"queued"}),
    );
    write(
        crate::layout::CONVERSATION_OPERATIONS,
        "c.json",
        json!({"id":"c","session":{"conversation_id":ids[1]},"phase":"queued"}),
    );
    write(
        crate::layout::CONVERSATION_OPERATIONS,
        "d.json",
        json!({"id":"d","session":{"conversation_id":ids[2]},"phase":"complete"}),
    );
    write(
        crate::layout::HANDOFF_JOBS,
        "e.json",
        json!({"id":"e","source":{"thread_id":ids[3]},"phase":"failed"}),
    );
    write(
        crate::layout::HANDOFF_JOBS,
        "f.json",
        json!({"source":{"thread_id":ids[4]},"phase":"failed"}),
    );
    write(
        crate::layout::SPACE_MOVES,
        "g.json",
        json!({"conversation_id":ids[5],"phase":"moving"}),
    );
    compare(&p);
    assert_eq!(
        PendingIndex::scan(&p).get(&ids[1]).unwrap().unwrap().id,
        "b"
    );
    // An unreadable journal blocks only what no earlier entry settled.
    fs::write(
        p.root
            .join(crate::layout::CONVERSATION_OPERATIONS)
            .join("bad.json"),
        b"{",
    )
    .unwrap();
    compare(&p);
    let index = PendingIndex::scan(&p);
    assert!(index.get(&ids[0]).unwrap().is_some());
    assert!(index.get(&ids[2]).is_err());
    assert!(index.get("unknown-thread").is_err());
}

// ------------------------------------------- handoff predicates of `judge`, pinned verbatim

/// A handoff job naming `thread` in `phase`, written as `operations/handoff-jobs/move.json`.
fn handoff(p: &Paths, thread: &str, phase: &str) -> std::path::PathBuf {
    let dir = p.root.join("operations/handoff-jobs");
    private_dir(&dir).unwrap();
    let entry = dir.join("move.json");
    fs::write(
        &entry,
        serde_json::to_vec(&json!({"id":"move","source":{"thread_id":thread},"phase":phase}))
            .unwrap(),
    )
    .unwrap();
    entry
}
/// `pending_detail` and the batch `PendingIndex` answer alike; both as text.
fn both(p: &Paths, thread: &str, own: Option<&str>) -> (String, String) {
    let show = |r: Result<Option<Pending>>| match r {
        Ok(Some(p)) => format!("pending {} {} {}", p.id, p.kind, p.phase),
        Ok(None) => "none".into(),
        Err(e) => format!("error {e:#}").replace(&p.root.display().to_string(), "<root>"),
    };
    let detail = show(pending_detail(p, thread, own));
    let index = if own.is_none() {
        show(PendingIndex::scan(p).get(thread))
    } else {
        detail.clone()
    };
    (detail, index)
}

#[test]
fn a_settled_foreign_handoff_with_a_live_worker_is_pending() {
    for phase in ["complete", "failed", "cancelled", "recovered"] {
        let d = tempfile::tempdir().unwrap();
        let p = Paths::new(Some(d.path().join("state"))).unwrap();
        let thread = uuid::Uuid::new_v4().to_string();
        let entry = handoff(&p, &thread, phase);
        // No worker lock at all, and a free one: settled, nothing blocks.
        assert_eq!(both(&p, &thread, None), ("none".into(), "none".into()));
        let lock = lock_file(&entry.with_extension("worker-lock")).unwrap();
        assert_eq!(both(&p, &thread, None), ("none".into(), "none".into()));
        // Held: the worker is still running, so the job is pending (kind `move`).
        lock.lock_exclusive().unwrap();
        let want = format!("pending move move {phase}");
        assert_eq!(both(&p, &thread, None), (want.clone(), want), "{phase}");
        assert_eq!(
            pending_detail(&p, &thread, None)
                .unwrap()
                .unwrap()
                .message(),
            format!(
                "SESSION_OPERATION_IN_PROGRESS: operation move (move, phase {phase}); retry when it finishes"
            )
        );
        drop(lock);
        assert_eq!(both(&p, &thread, None), ("none".into(), "none".into()));
    }
}

#[test]
fn a_held_handoff_lock_blocks_admission_but_not_its_own_job() {
    let d = tempfile::tempdir().unwrap();
    let p = Paths::new(Some(d.path().join("state"))).unwrap();
    let thread = uuid::Uuid::new_v4().to_string();
    let entry = handoff(&p, &thread, "complete");
    let lock = lock_file(&entry.with_extension("worker-lock")).unwrap();
    lock.lock_exclusive().unwrap();
    assert_eq!(
        format!("{:#}", admit(&p, &thread, None).unwrap_err()),
        "SESSION_OPERATION_IN_PROGRESS: operation move (move, phase complete); retry when it finishes"
    );
    // Own id: the job's own continuation is never blocked by itself.
    assert_eq!(
        both(&p, &thread, Some("move")),
        ("none".into(), "none".into())
    );
    assert!(admit(&p, &thread, Some("move")).is_ok());
}

#[test]
fn a_handoff_probe_error_is_propagated() {
    let d = tempfile::tempdir().unwrap();
    let p = Paths::new(Some(d.path().join("state"))).unwrap();
    let thread = uuid::Uuid::new_v4().to_string();
    let entry = handoff(&p, &thread, "failed");
    // A worker lock that cannot be opened for writing: the probe fails, and so does admission.
    fs::create_dir(entry.with_extension("worker-lock")).unwrap();
    let (detail, index) = both(&p, &thread, None);
    assert_eq!(detail, "error Is a directory (os error 21)");
    assert_eq!(index, detail);
    assert_eq!(
        format!("{:#}", admit(&p, &thread, None).unwrap_err()),
        "Is a directory (os error 21)"
    );
    // The own id is decided before the probe.
    assert_eq!(
        both(&p, &thread, Some("move")),
        ("none".into(), "none".into())
    );
}

#[test]
fn the_handoff_worker_lock_suffix_is_dash_worker_lock() {
    let d = tempfile::tempdir().unwrap();
    let p = Paths::new(Some(d.path().join("state"))).unwrap();
    let thread = uuid::Uuid::new_v4().to_string();
    let entry = handoff(&p, &thread, "complete");
    // `move.worker.lock` (the suffix other journals use) is not the handoff worker's lock.
    let other = lock_file(&entry.with_extension("worker.lock")).unwrap();
    other.lock_exclusive().unwrap();
    assert_eq!(both(&p, &thread, None), ("none".into(), "none".into()));
    let lock = lock_file(&p.root.join("operations/handoff-jobs/move.worker-lock")).unwrap();
    lock.lock_exclusive().unwrap();
    assert_eq!(
        both(&p, &thread, None),
        (
            "pending move move complete".into(),
            "pending move move complete".into()
        )
    );
}

#[test]
fn an_unsettled_foreign_handoff_is_left_to_ensure_no_handoff() {
    let d = tempfile::tempdir().unwrap();
    let p = Paths::new(Some(d.path().join("state"))).unwrap();
    let thread = uuid::Uuid::new_v4().to_string();
    handoff(&p, &thread, "launching_target");
    // `judge` does not block on an unsettled handoff (the enqueue path dedups it) ...
    assert_eq!(both(&p, &thread, None), ("none".into(), "none".into()));
    // ... `ensure_no_handoff` does, except for the job itself.
    assert_eq!(
        format!("{:#}", ensure_no_handoff(&p, &thread, None).unwrap_err()),
        "SESSION_OPERATION_IN_PROGRESS: operation move (move, phase launching_target); retry when it finishes"
    );
    assert!(ensure_no_handoff(&p, &thread, Some("move")).is_ok());
}
/// Contract 1.73.12: a stop waiting for an answer is named by every lifecycle refusal on
/// its conversation, with the command that answers it and its expiry; the code is unchanged.
#[test]
fn a_stop_awaiting_an_answer_is_named_with_how_to_answer_it() {
    let d = tempfile::tempdir().unwrap();
    let p = Paths::new(Some(d.path().join("state"))).unwrap();
    let thread = uuid::Uuid::new_v4().to_string();
    let jobs = p.root.join(crate::layout::HANDOFF_JOBS);
    private_dir(&jobs).unwrap();
    let mut job: Value = serde_json::from_str(include_str!(
        "../../tests/fixtures/handoff-jobs/terminate-waiting.json"
    ))
    .unwrap();
    let (id, at) = ("5f04abed-baab-48b1-9c53-80fff2dbb685", 4_000_000_000_i64);
    job["id"] = json!(id);
    job["phase"] = json!("awaiting_background_approval");
    (job["confirmation_seq"], job["expires_at"]) = (json!(1), json!(at));
    job["source"]["thread_id"] = json!(thread);
    fs::write(jobs.join(format!("{id}.json")), job.to_string()).unwrap();
    let named = format!(
        "SESSION_OPERATION_IN_PROGRESS: operation {id} (stop, phase awaiting_background_approval); it waits for an answer: api respond {id} yes|no --sequence 1 before expires_at {at} (unix seconds; unanswered, it settles as declined)"
    );
    let text = |r: Result<()>| format!("{:#}", r.unwrap_err());
    assert_eq!(text(ensure_no_handoff(&p, &thread, None)), named);
    // The admission lock held by a concurrent admission still names the journaled job ...
    let root = p.root.join(crate::layout::LIFECYCLE_ADMISSION);
    let held = admit(&p, &thread, None).unwrap();
    assert_eq!(text(admit(&p, &thread, None).map(drop)), named);
    // ... and says so when nothing is journaled yet.
    fs::remove_file(jobs.join(format!("{id}.json"))).unwrap();
    let busy = text(admit(&p, &thread, None).map(drop));
    assert!(
        busy.starts_with("SESSION_OPERATION_IN_PROGRESS: another admission"),
        "{busy}"
    );
    assert!(busy.contains("cannot be named"), "{busy}");
    drop(held);
    assert!(root.join(format!("{thread}.lock")).exists());
    assert!(admit(&p, &thread, None).is_ok());
}

#[test]
fn a_settled_stop_names_its_public_kind_while_its_worker_exits() {
    let d = tempfile::tempdir().unwrap();
    let p = Paths::new(Some(d.path().join("state"))).unwrap();
    let thread = uuid::Uuid::new_v4().to_string();
    let entry = handoff(&p, &thread, "failed");
    let mut job: Value = serde_json::from_slice(&fs::read(&entry).unwrap()).unwrap();
    job["kind"] = json!("terminate");
    fs::write(&entry, job.to_string()).unwrap();
    let lock = lock_file(&entry.with_extension("worker-lock")).unwrap();
    lock.lock_exclusive().unwrap();
    // 1.76.2: a terminate job is a `stop`, as in `pending_operations`, never `move`.
    let want = "SESSION_OPERATION_IN_PROGRESS: operation move (stop, phase failed); retry when it finishes";
    assert_eq!(format!("{:#}", admit(&p, &thread, None).unwrap_err()), want);
    drop(lock);
    assert!(admit(&p, &thread, None).is_ok());
}

#[test]
fn a_failed_stop_whose_worker_is_exiting_admits_the_next_stop() {
    let d = tempfile::tempdir().unwrap();
    let p = Paths::new(Some(d.path().join("state"))).unwrap();
    let thread = uuid::Uuid::new_v4().to_string();
    let entry = handoff(&p, &thread, "failed");
    let lock = lock_file(&entry.with_extension("worker-lock")).unwrap();
    lock.lock_exclusive().unwrap();
    // 1.76.2: the failed job's worker is still refreshing snapshots; it exits shortly.
    let exiting = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        drop(lock);
    });
    assert!(admit(&p, &thread, None).is_ok());
    exiting.join().unwrap();
}
