use super::*;
fn receipt_for(paths: &Paths, session: &str, conversation: &str, phase: &str, age: i64) -> String {
    let id = uuid::Uuid::new_v4().to_string();
    let now = daemon::now();
    let r: Receipt = serde_json::from_value(json!({
        "version":1,
        "request":{"version":1,"request_id":id,"session_id":session,"expected_generation":"g",
            "account_id":"codex:fixture","name":"Name","host":{"session":"fixture","socket":"/tmp/socket"},
            "space":{"kind":"existing","id":"w1"}},
        "directory":"/tmp","previous_name":"Name","conversation_id":conversation,"generation":"g",
        "phase":phase,"detail":"RESUME_ACK_UNCERTAIN","workspace_id":null,"tab_id":null,
        "pane_id":null,"operation_id":null,"created_at":now - age,"updated_at":now - age
    }))
    .unwrap();
    private_dir(&paths.root.join(crate::layout::RESUMPTIONS)).unwrap();
    fs::write(file(paths, &id).unwrap(), serde_json::to_vec(&r).unwrap()).unwrap();
    id
}
#[tokio::test]
async fn abandon_releases_uncertain_reservation_without_sending_anything() {
    let tmp = tempfile::tempdir().unwrap();
    let p = Paths::new(Some(tmp.path().join("state"))).unwrap();
    let session = uuid::Uuid::new_v4().to_string();
    let id = receipt_for(&p, &session, "conv-1", "uncertain", 0);
    assert!(
        crate::lifecycle::pending(&p, "conv-1", None)
            .unwrap()
            .is_some()
    );
    let e = |r: Result<Value>| r.unwrap_err().to_string();
    assert_eq!(e(abandon(&p, &id, "other").await), "CONFIRMATION_MISMATCH");
    let done = abandon(&p, &id, &id).await.unwrap();
    assert_eq!(done["phase"], "abandoned");
    assert_eq!(done["abandoned_from"], "uncertain");
    assert!(
        done["detail"]
            .as_str()
            .unwrap()
            .contains("nothing was sent")
    );
    assert!(
        crate::lifecycle::pending(&p, "conv-1", None)
            .unwrap()
            .is_none()
    );
    // Terminal and never revived by status().
    assert_eq!(status(&p, &id).await.unwrap().phase, "abandoned");
    assert_eq!(e(abandon(&p, &id, &id).await), "OPERATION_ALREADY_TERMINAL");
}
#[tokio::test]
async fn abandon_refuses_fresh_in_flight_operations_and_active_workers() {
    let tmp = tempfile::tempdir().unwrap();
    let p = Paths::new(Some(tmp.path().join("state"))).unwrap();
    let session = uuid::Uuid::new_v4().to_string();
    let fresh = receipt_for(&p, &session, "conv-2", "dispatching", 0);
    assert_eq!(
        abandon(&p, &fresh, &fresh).await.unwrap_err().to_string(),
        "OPERATION_NOT_STUCK"
    );
    let stuck = receipt_for(&p, &session, "conv-2", "dispatching", 60);
    let lock = lock_file(&file(&p, &stuck).unwrap().with_extension("worker.lock")).unwrap();
    lock.try_lock_exclusive().unwrap();
    assert_eq!(
        abandon(&p, &stuck, &stuck).await.unwrap_err().to_string(),
        "OPERATION_WORKER_ACTIVE"
    );
    drop(lock);
    assert_eq!(
        abandon(&p, &stuck, &stuck).await.unwrap()["abandoned_from"],
        "dispatching"
    );
}
#[tokio::test]
async fn abandon_refuses_while_the_session_process_is_live() {
    let tmp = tempfile::tempdir().unwrap();
    let p = Paths::new(Some(tmp.path().join("state"))).unwrap();
    let stat = fs::read_to_string("/proc/self/stat").unwrap();
    let start: u64 = stat
        .rsplit_once(')')
        .unwrap()
        .1
        .split_whitespace()
        .nth(19)
        .unwrap()
        .parse()
        .unwrap();
    let live = catalog::record_launch(
        &p,
        "fixture",
        "conv-3",
        "live",
        Some(catalog::Attachment {
            host: "h".into(),
            target: "t".into(),
            pid: std::process::id(),
            process_start: start,
        }),
    )
    .unwrap();
    let id = receipt_for(&p, &live.id, "conv-3", "uncertain", 0);
    assert_eq!(
        abandon(&p, &id, &id).await.unwrap_err().to_string(),
        "SESSION_PROCESS_LIVE"
    );
    assert_eq!(read(&p, &id).unwrap().phase, "uncertain");
    // A different recorded process start time means that process is gone.
    catalog::record_launch(
        &p,
        "fixture",
        "conv-3",
        "live",
        Some(catalog::Attachment {
            host: "h".into(),
            target: "t".into(),
            pid: std::process::id(),
            process_start: start + 1,
        }),
    )
    .unwrap();
    // With the attachment gone the live scan still runs and finds no provider.
    let r = abandon(&p, &id, &id).await;
    assert!(
        r.is_ok()
            || r.unwrap_err()
                .to_string()
                .contains("SESSION_STATE_UNVERIFIED")
    );
}
#[test]
fn unfinished_consent_never_bypasses_other_history_gates() {
    let mut source: external::Instance = serde_json::from_value(json!({
        "inactive":true,"pane":"","tmux_session":"","pid":0,"cwd":"/tmp",
        "thread_id":"fixture","rollout":"/tmp/history","home":"/tmp/home",
        "binary":"codex","resume_options":[],"block_reason":"unfinished"
    }))
    .unwrap();
    assert!(
        validate_saved_history(&source, false)
            .unwrap_err()
            .to_string()
            .contains("UNFINISHED_HISTORY_CONFIRMATION_REQUIRED")
    );
    assert!(validate_saved_history(&source, true).is_ok());
    for reason in ["busy", "unknown", "diverged", "moving", "future"] {
        source.block_reason = Some(reason.into());
        assert!(validate_saved_history(&source, true).is_err());
    }
    source.block_reason = Some("unfinished".into());
    source.move_id = Some("operation".into());
    assert!(validate_saved_history(&source, true).is_err());
    source.move_id = None;
    source.inactive = false;
    assert!(validate_saved_history(&source, true).is_err());
}
#[test]
fn directory_override_preserves_writer_and_unfinished_history_guards() {
    let tmp = tempfile::tempdir().unwrap();
    let rollout = tmp.path().join("history.jsonl");
    fs::write(
        &rollout,
        "{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\"}}\n",
    )
    .unwrap();
    let source: external::Instance = serde_json::from_value(json!({"inactive":true,"pane":"","tmux_session":"","pid":0,"cwd":tmp.path().join("missing"),"thread_id":"fixture","rollout":rollout,"home":tmp.path(),"binary":"codex","resume_options":[],"block_reason":"unknown"})).unwrap();
    let mut r: Request = serde_json::from_value(json!({"version":1,"request_id":uuid::Uuid::new_v4(),"session_id":uuid::Uuid::new_v4(),"expected_generation":"g","account_id":"codex:fixture","name":"Name","host":{"session":"fixture","socket":"/tmp/socket"},"space":{"kind":"existing","id":"w1"},"directory":{"path":tmp.path(),"create":[],"confirmed_existing":true}})).unwrap();
    assert!(validate_resume_history(&source, &r).is_ok());
    let writer = fs::OpenOptions::new().append(true).open(&rollout).unwrap();
    assert!(validate_resume_history(&source, &r).is_err());
    drop(writer);
    fs::write(
        &rollout,
        "{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\"}}\n",
    )
    .unwrap();
    assert!(
        validate_resume_history(&source, &r)
            .unwrap_err()
            .to_string()
            .contains("UNFINISHED_HISTORY_CONFIRMATION_REQUIRED")
    );
    r.confirm_unfinished = true;
    assert!(validate_resume_history(&source, &r).is_ok());
    r.directory = None;
    assert!(validate_resume_history(&source, &r).is_err());
}
#[test]
fn legacy_resume_receipt_preserves_saved_directory_and_request_identity() {
    let request = json!({"version":1,"request_id":uuid::Uuid::new_v4(),"session_id":uuid::Uuid::new_v4(),"expected_generation":"g","account_id":"codex:fixture","name":"Name","host":{"session":"fixture","socket":"/tmp/socket"},"space":{"kind":"existing","id":"w1"}});
    let receipt: Receipt = serde_json::from_value(json!({"version":1,"request":request,"directory":"/original","previous_name":"Old","conversation_id":"thread","generation":"g","phase":"running","updated_at":1})).unwrap();
    assert_eq!(saved_directory(&receipt), std::path::Path::new("/original"));
    assert!(receipt.created_directories.is_empty());
    // Contract 1.52.0: pane_reused defaults to false and is omitted while false.
    assert!(!receipt.pane_reused);
    let mut stored = serde_json::to_value(&receipt).unwrap();
    assert!(stored.get("pane_reused").is_none());
    let mut reused = receipt.clone();
    reused.pane_reused = true;
    assert_eq!(serde_json::to_value(&reused).unwrap()["pane_reused"], true);
    stored["pane_reused"] = json!(true);
    assert!(
        serde_json::from_value::<Receipt>(stored)
            .unwrap()
            .pane_reused
    );
    assert_eq!(
        serde_json::to_value(&receipt.request).unwrap()["directory"],
        Value::Null
    );
}
#[test]
fn request_directory_is_explicit_and_unknown_provider_is_rejected() {
    let mut value = json!({"version":1,"request_id":uuid::Uuid::new_v4(),"session_id":uuid::Uuid::new_v4(),"expected_generation":"g","account_id":"codex:fixture","name":"Name","host":{"session":"fixture","socket":"/tmp/socket"},"space":{"kind":"existing","id":"w1"}});
    assert!(shape(&serde_json::from_value(value.clone()).unwrap()).is_ok());
    for name in ["x".repeat(64), "界".repeat(64)] {
        value["name"] = json!(name);
        assert!(shape(&serde_json::from_value(value.clone()).unwrap()).is_ok());
    }
    for name in ["x".repeat(65), "界".repeat(65)] {
        value["name"] = json!(name);
        assert!(shape(&serde_json::from_value(value.clone()).unwrap()).is_err());
    }
    value["name"] = json!("Name");
    value["directory"] = json!("/different");
    assert!(serde_json::from_value::<Request>(value.clone()).is_err());
    value["directory"] = json!({"path":"/different","create":[],"confirmed_existing":true});
    assert!(shape(&serde_json::from_value(value.clone()).unwrap()).is_ok());
    value.as_object_mut().unwrap().remove("directory");
    // Contract 1.66.0: Claude resumes natively; Gemini is refused.
    value["account_id"] = json!("claude:fixture");
    assert!(shape(&serde_json::from_value(value.clone()).unwrap()).is_ok());
    value["account_id"] = json!("gemini:fixture");
    assert!(shape(&serde_json::from_value(value).unwrap()).is_err());
}

// ------------------------------------------------------------- pinned journal (resumptions)

include!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/support/journal_pins.rs"
));

/// The oldest receipt layout still read (the contract fixture: no `created_at`,
/// `created_directories`, `saved_directory`, `inline`, `pane_reused`, `already_running`,
/// `resumed_from`, `abandoned_*`; request without `directory`, `confirm_unfinished`,
/// `permissions`), with the two ids it needs.
fn oldest_resume_receipt(id: &str) -> serde_json::Value {
    let fixtures: serde_json::Value =
        serde_json::from_str(include_str!("../../docs/contract/fixtures.json")).unwrap();
    let mut v = fixtures["resume_receipt"].clone();
    v["request"]["request_id"] = json!(id);
    v["conversation_id"] = json!("11111111-1111-4111-8111-111111111111");
    v["generation"] = json!("legacy-generation");
    v
}
fn pinned_resume_receipt(id: &str, phase: &str, updated_at: i64) -> Receipt {
    let mut v = oldest_resume_receipt(id);
    v["request"]["permissions"] = json!("yolo");
    v["request"]["confirm_unfinished"] = json!(true);
    v["phase"] = json!(phase);
    v["pane_id"] = json!("herdr/fixture/w1:p9");
    v["created_at"] = json!(1_700_000_000);
    v["updated_at"] = json!(updated_at);
    v["created_directories"] = json!(["/projects/example/new"]);
    v["pane_reused"] = json!(true);
    v["resumed_from"] = json!(NO_HISTORY);
    serde_json::from_value(v).unwrap()
}

#[tokio::test]
async fn resume_receipt_journal_is_pinned() {
    let (_tmp, paths) = pin_root();
    let root = paths.root.clone();
    let dir = root.join("operations/resumptions");
    let mut pins = Pins::default();
    private_dir(&dir).unwrap();
    let mut r = pinned_resume_receipt(PIN_ID, "dispatching", PIN_AT);
    save(&paths, &mut r).unwrap();
    let written = fs::read(dir.join(format!("{PIN_ID}.json"))).unwrap();
    pins.fact("style", pin_style(&written));
    pinned("resumptions.json", &unstamp(&written));
    fs::write(
        dir.join(format!("{PIN_ID}.json")),
        pinned_bytes("resumptions.json"),
    )
    .unwrap();
    let mut old = read(&paths, PIN_ID).unwrap();
    assert_eq!(old.updated_at, PIN_AT);
    save(&paths, &mut old).unwrap();
    assert_eq!(
        unstamp(&fs::read(dir.join(format!("{PIN_ID}.json"))).unwrap()),
        pinned_bytes("resumptions.json")
    );
    pins.fact(
        "file",
        file(&paths, PIN_ID)
            .unwrap()
            .strip_prefix(&root)
            .unwrap()
            .display(),
    );
    pins.fact(
        "worker lock",
        file(&paths, PIN_ID)
            .unwrap()
            .with_extension("worker.lock")
            .file_name()
            .unwrap()
            .to_string_lossy(),
    );
    drop(lock(&paths).unwrap());
    pins.fact("names after save and admission lock", pin_names(&dir));
    pins.fact("invalid id", pin_err(&root, file(&paths, "../x")));
    pins.fact("missing", pin_err(&root, read(&paths, PIN_ID2)));
    fs::write(dir.join(format!("{PIN_ID3}.json")), PIN_CORRUPT).unwrap();
    pins.fact("corrupt", pin_err(&root, read(&paths, PIN_ID3)));
    fs::write(dir.join(format!("{PIN_ID3}.json")), b"{}").unwrap();
    pins.fact("wrong shape", pin_err(&root, read(&paths, PIN_ID3)));
    fs::remove_file(dir.join(format!("{PIN_ID3}.json"))).unwrap();
    fs::write(
        dir.join(format!("{PIN_ID2}.json")),
        serde_json::to_vec_pretty(&oldest_resume_receipt(PIN_ID2)).unwrap(),
    )
    .unwrap();
    let o = read(&paths, PIN_ID2).unwrap();
    pins.fact(
        "oldest layout",
        format!(
            "reads; created_at {:?} directory {} saved_directory {:?} permissions {:?} confirm_unfinished {}",
            o.created_at,
            o.directory.display(),
            o.saved_directory,
            o.request.permissions,
            o.request.confirm_unfinished
        ),
    );
    fs::remove_file(dir.join(format!("{PIN_ID2}.json"))).unwrap();
    // Listing: `records` is strict and newest `updated_at` first.
    let mut a = pinned_resume_receipt(PIN_ID, "running", 1);
    save(&paths, &mut a).unwrap();
    let mut b = pinned_resume_receipt(PIN_ID2, "failed", 1);
    save(&paths, &mut b).unwrap();
    // `save` stamps now: give the two distinct, reversed stamps by hand.
    for (id, at) in [(PIN_ID, 10), (PIN_ID2, 20)] {
        let mut v: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.join(format!("{id}.json"))).unwrap()).unwrap();
        v["updated_at"] = json!(at);
        fs::write(
            dir.join(format!("{id}.json")),
            serde_json::to_vec_pretty(&v).unwrap(),
        )
        .unwrap();
    }
    let ids = |l: Vec<Receipt>| {
        l.iter()
            .map(|r| r.request.request_id[34..].to_owned())
            .collect::<Vec<_>>()
            .join(",")
    };
    pins.fact("records (readable only)", ids(records(&paths).unwrap()));
    pin_listing_noise(&dir);
    pins.fact(
        "records (with an unreadable record)",
        pin_err(&root, records(&paths)),
    );
    pins.fact(
        "two workers (resume-worker uses try_lock)",
        pin_two_workers(&file(&paths, PIN_ID).unwrap().with_extension("worker.lock")),
    );
    pins.finish("resumptions.txt");
}

/// Mixed-version handshake, resume side: a receipt a previous release wrote (the pinned bytes)
/// is read by today's `resume-run` path, which refuses it for the right reason and leaves the
/// bytes untouched; today's writer reproduces the pinned bytes (the comparison above).
#[tokio::test]
async fn a_previous_release_resume_receipt_is_read_by_todays_runner() {
    let (_tmp, paths) = pin_root();
    let path = paths
        .root
        .join(format!("operations/resumptions/{PIN_ID}.json"));
    private_dir(path.parent().unwrap()).unwrap();
    let old = pinned_bytes("resumptions.json");
    fs::write(&path, &old).unwrap();
    let e = run(&paths, PIN_ID).await.unwrap_err();
    assert_eq!(format!("{e:#}"), "HOST_WRONG_PANE");
    assert_eq!(fs::read(&path).unwrap(), old);
    let mut v: serde_json::Value = serde_json::from_slice(&old).unwrap();
    v["phase"] = json!("running");
    fs::write(&path, serde_json::to_vec_pretty(&v).unwrap()).unwrap();
    let e = run(&paths, PIN_ID).await.unwrap_err();
    assert_eq!(format!("{e:#}"), "RESUME_ALREADY_DISPATCHED");
}
