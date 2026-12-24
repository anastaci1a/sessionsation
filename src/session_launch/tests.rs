use super::*;

// The journal functions these tests were written against, now `Journal` methods.
fn read(paths: &Paths, id: &str) -> Result<Record> {
    Record::read(paths, id)
}
fn save(paths: &Paths, r: &Record) -> Result<()> {
    r.write(paths)
}
fn list(paths: &Paths) -> Result<Vec<Record>> {
    Record::list(paths)
}
fn file(paths: &Paths, id: &str) -> Result<PathBuf> {
    Record::file(paths, id)
}
fn journal_lock(paths: &Paths) -> Result<Option<fs::File>> {
    Record::lock(paths)
}

#[test]
fn brief_rules_follow_the_delivery() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(Some(dir.path().join("root"))).unwrap();
    assert!(check_brief(b"", "first_turn", &paths).is_err());
    assert!(check_brief(b"a\0b", "first_turn", &paths).is_err());
    assert!(check_brief(&[0xff, 0xfe], "first_turn", &paths).is_err());
    check_brief(b"do the thing", "first_turn", &paths).unwrap();
    assert!(
        check_brief(&vec![b'a'; CODEX_MAX + 1], "first_turn", &paths)
            .unwrap_err()
            .to_string()
            .starts_with("INPUT_TOO_LARGE")
    );
    assert!(check_brief(b"/model x", "initial_prompt", &paths).is_err());
    check_brief(b"plain brief", "initial_prompt", &paths).unwrap();
    assert!(
        check_brief(&vec![b'a'; CLAUDE_HELD_MAX + 1], "held", &paths)
            .unwrap_err()
            .to_string()
            .starts_with("TERMINAL_TEXT_TOO_LONG")
    );
    assert!(check_brief(b"a\tb", "held", &paths).is_err());
}

fn args(dir: &Path) -> Args {
    Args {
        space: "w1".into(),
        create_space: false,
        name: "n".into(),
        account: "claude:a".into(),
        model: "claude-fable-5-2".into(),
        effort: Some("high".into()),
        brief_file: dir.join("brief"),
        when_ready: false,
        initial_prompt: false,
        directory: Some(dir.to_path_buf()),
        create_directory: false,
        run_as: None,
        writable: vec![],
        permissions: None,
        herdr_session: Some("default".into()),
        herdr_socket: Some(dir.join("herdr.sock")),
        request_id: None,
        deadline: None,
        wait: None,
        dry_run: false,
    }
}

#[test]
fn request_carries_exact_model_and_a_confirmed_directory() {
    let dir = tempfile::tempdir().unwrap();
    let a = args(dir.path());
    let id = "33333333-3333-4333-8333-333333333333";
    let r = request(&a, id).unwrap();
    assert_eq!(r.model.as_deref(), Some("claude-fable-5-2"));
    assert_eq!(r.reasoning_effort.as_deref(), Some("high"));
    assert!(r.directory.confirmed_existing && r.directory.create.is_empty());
    assert_eq!(r.space, launch::Space::Existing { id: "w1".into() });
    assert!(r.run_as.is_none() && r.writable.is_empty());
    let mut tagged = args(dir.path());
    tagged.run_as = Some("agent".into());
    tagged.writable = vec![dir.path().join("inbox.txt")];
    let r = request(&tagged, id).unwrap();
    assert_eq!(r.run_as.as_deref(), Some("agent"));
    assert_eq!(r.writable, [dir.path().join("inbox.txt")]);
    let mut missing = args(dir.path());
    missing.directory = Some(dir.path().join("x/y"));
    assert!(
        request(&missing, id)
            .unwrap_err()
            .to_string()
            .starts_with("DIRECTORY_CONFIRMATION_REQUIRED")
    );
    missing.create_directory = true;
    let r = request(&missing, id).unwrap();
    assert_eq!(
        r.directory.create,
        [dir.path().join("x"), dir.path().join("x/y")]
    );
    assert!(!r.directory.confirmed_existing);
}

#[tokio::test]
async fn admission_refuses_aliases_and_bad_combinations_before_any_file() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(Some(dir.path().join("root"))).unwrap();
    fs::write(dir.path().join("brief"), "brief").unwrap();
    let mut a = args(dir.path());
    a.model = "fable".into();
    let e = launch(&paths, a).await.unwrap_err().to_string();
    assert!(e.starts_with("INVALID_MODEL"), "{e}");
    let mut a = args(dir.path());
    a.when_ready = true;
    a.initial_prompt = true;
    assert!(
        launch(&paths, a)
            .await
            .unwrap_err()
            .to_string()
            .starts_with("INVALID_ARGUMENT")
    );
    let mut a = args(dir.path());
    a.account = "gemini:g".into();
    assert!(
        launch(&paths, a)
            .await
            .unwrap_err()
            .to_string()
            .starts_with("UNSUPPORTED_PROVIDER_OPERATION")
    );
    let mut a = args(dir.path());
    a.deadline = Some(5);
    assert!(
        launch(&paths, a)
            .await
            .unwrap_err()
            .to_string()
            .starts_with("INVALID_ARGUMENT")
    );
    let mut a = args(dir.path());
    a.request_id = Some("not-a-uuid".into());
    assert!(
        launch(&paths, a)
            .await
            .unwrap_err()
            .to_string()
            .starts_with("INVALID_REQUEST_ID")
    );
    assert!(
        !dir.path()
            .join("root")
            .join(crate::layout::SESSION_LAUNCHES)
            .exists()
    );
}

fn sending(paths: &Paths, deadline_in: i64) -> (String, String) {
    let id = uuid::Uuid::new_v4().to_string();
    let mid = uuid::Uuid::new_v4().to_string();
    let dir = tempfile::tempdir().unwrap();
    let now = crate::daemon::now();
    let r = Record {
        schema_version: 1,
        id: id.clone(),
        request: request(&args(dir.path()), &id).unwrap(),
        provider: "codex".into(),
        brief: Brief {
            delivery: "first_turn".into(),
            requested_delivery: None,
            state: "sending".into(),
            sha256: "x".into(),
            bytes: 5,
            attempts: 1,
            message_id: Some(mid.clone()),
            message_ids: vec![mid.clone()],
            receipt_state: None,
            reason: None,
            next_attempt_at: 0,
        },
        model_requested: "gpt-6".into(),
        effort_requested: None,
        observed: None,
        model_confirmed: true,
        effort_confirmed: false,
        phase: "delivering_brief".into(),
        reason: None,
        detail: None,
        session_id: Some("s".into()),
        conversation_id: Some("c".into()),
        created_at: now,
        updated_at: now,
        deadline_at: now + deadline_in,
    };
    save(paths, &r).unwrap();
    fs::write(brief_file(paths, &id).unwrap(), "brief").unwrap();
    (id, mid)
}

#[test]
fn a_brief_is_resent_only_when_provably_nothing_was_written() {
    for s in ["rejected", "failed", "expired", "cancelled"] {
        assert!(resend_allowed(
            s,
            Some(&json!({"state":s,"facts":{"written":false}}))
        ));
        assert!(!resend_allowed(
            s,
            Some(&json!({"state":s,"facts":{"written":true}}))
        ));
        assert!(!resend_allowed(
            s,
            Some(&json!({"state":s,"facts":{"accepted_native":true}}))
        ));
    }
    assert!(resend_allowed("not_found", None));
    for s in [
        "pending_local",
        "dispatching",
        "delivery_unknown",
        "unknown",
    ] {
        assert!(!resend_allowed(s, Some(&json!({"state":s}))));
    }
}

#[tokio::test]
async fn an_unreadable_receipt_is_read_again_never_resent() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(Some(dir.path().join("root"))).unwrap();
    let (id, mid) = sending(&paths, 300);
    // The ledger cannot be opened: the read fails for a reason other than "not found".
    fs::create_dir_all(&paths.root).unwrap();
    fs::write(paths.root.join("messaging"), "not a directory").unwrap();
    advance(&paths, &id).await;
    let r = read(&paths, &id).unwrap();
    assert_eq!(r.brief.message_id.as_deref(), Some(mid.as_str()));
    assert_eq!((r.brief.state.as_str(), r.brief.attempts), ("sending", 1));
    assert_eq!(r.brief.message_ids.len(), 1, "no second send");
    assert_eq!(r.phase, "delivering_brief");
}

#[tokio::test]
async fn a_receipt_that_does_not_exist_allows_one_new_attempt() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(Some(dir.path().join("root"))).unwrap();
    let (id, _) = sending(&paths, 300);
    advance(&paths, &id).await;
    let r = read(&paths, &id).unwrap();
    assert_eq!(r.brief.message_id, None);
    assert_eq!(r.brief.state, "held");
    assert_eq!(r.brief.receipt_state.as_deref(), Some("not_found"));
    assert!(r.brief.next_attempt_at > 0);
}

#[tokio::test]
async fn a_deadline_during_a_send_is_delivery_unknown_not_unsent() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(Some(dir.path().join("root"))).unwrap();
    let (id, _) = sending(&paths, -1);
    fs::create_dir_all(&paths.root).unwrap();
    fs::write(paths.root.join("messaging"), "not a directory").unwrap();
    advance(&paths, &id).await;
    let r = read(&paths, &id).unwrap();
    assert_eq!(
        (r.phase.as_str(), r.reason.as_deref()),
        ("failed", Some("ready_timeout"))
    );
    assert_eq!(r.brief.state, "delivery_unknown");
    assert_eq!(r.brief.reason.as_deref(), Some("brief_delivery_unknown"));
    // Provably unsent at the deadline: an ordinary timeout with the brief not sent.
    let dir2 = tempfile::tempdir().unwrap();
    let paths2 = Paths::new(Some(dir2.path().join("root"))).unwrap();
    let (id2, _) = sending(&paths2, -1);
    advance(&paths2, &id2).await;
    let r2 = read(&paths2, &id2).unwrap();
    assert_eq!(r2.reason.as_deref(), Some("ready_timeout"));
    assert_eq!(r2.brief.state, "not_sent");
}

#[tokio::test]
async fn an_admitted_record_waits_for_a_live_launcher() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(Some(dir.path().join("root"))).unwrap();
    let (id, _) = sending(&paths, 300);
    let mut r = read(&paths, &id).unwrap();
    r.phase = "admitted".into();
    r.created_at = crate::daemon::now() - 60;
    save(&paths, &r).unwrap();
    // A live launcher holds the admission lock: its admission is left to it.
    let launcher = crate::record::lock_exclusive(&Record::dir(&paths).join("admission.lock"));
    advance(&paths, &id).await;
    assert_eq!(read(&paths, &id).unwrap().phase, "admitted");
    // 1.81.10: it died; the admission is finished here and its refusal is the answer.
    drop(launcher);
    advance(&paths, &id).await;
    let mut r = read(&paths, &id).unwrap();
    assert_eq!(
        (r.phase.as_str(), r.reason.as_deref()),
        ("failed", Some("launch_failed"))
    );
    // 1.76.0: a receipt committed late (before admit-by) is seen under the lock: followed.
    let (id, _) = sending(&paths, 300);
    r.id = id.clone();
    r.phase = "admitted".into();
    save(&paths, &r).unwrap();
    commit(&paths, &id);
    advance(&paths, &id).await;
    assert_eq!(read(&paths, &id).unwrap().phase, "launching");
}
/// A launch receipt for `id`, as `admit` commits it.
fn commit(paths: &Paths, id: &str) {
    let fixtures: serde_json::Value =
        serde_json::from_str(include_str!("../../docs/contract/fixtures.json")).unwrap();
    let mut receipt: launch::Receipt =
        serde_json::from_value(fixtures["launch_receipt"].clone()).unwrap();
    receipt.request.request_id = id.to_owned();
    launch::save(paths, &mut receipt).unwrap();
}

/// Receipt 8 (contract 1.76.0): `admit` failing once its receipt is saved keeps the record and
/// brief; with no receipt, or another request's under the same id, the refusal removes both.
#[test]
fn a_refused_admission_keeps_a_committed_launch() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(Some(dir.path().join("root"))).unwrap();
    let kept =
        |id: &str| file(&paths, id).unwrap().exists() && brief_file(&paths, id).unwrap().exists();
    let refuse = |id: &str, code: &str| refused(&paths, id, anyhow::anyhow!("{code}"));
    let (id, _) = sending(&paths, 300);
    commit(&paths, &id);
    assert!(refuse(&id, "CATALOG_WRITE_FAILED").is_ok() && kept(&id));
    assert!(refuse(&id, "REQUEST_ID_CONFLICT").is_err() && !kept(&id));
    let (id, _) = sending(&paths, 300);
    assert!(refuse(&id, "SESSION_NAME_EXISTS").is_err() && !kept(&id));
}

// --------------------------------------------------------- pinned journal (session-launches)

include!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/support/journal_pins.rs"
));

/// The oldest record layout still read: a brief without `requested_delivery`, `message_ids`
/// and `next_attempt_at`.
fn oldest_session_launch(id: &str, phase: &str, created_at: i64) -> serde_json::Value {
    let fixtures: serde_json::Value =
        serde_json::from_str(include_str!("../../docs/contract/fixtures.json")).unwrap();
    let mut request = fixtures["launch_request"].clone();
    request["request_id"] = json!(id);
    json!({"schema_version":1,"id":id,"request":request,"provider":"codex",
        "brief":{"delivery":"first_turn","state":"pending","sha256":"ab","bytes":5,"attempts":0,
            "message_id":null,"receipt_state":null,"reason":null},
        "model_requested":"gpt-5","effort_requested":null,"observed":null,
        "model_confirmed":false,"effort_confirmed":false,"phase":phase,"reason":null,"detail":null,
        "session_id":null,"conversation_id":null,"created_at":created_at,"updated_at":PIN_AT,
        "deadline_at":1_700_000_600})
}

#[test]
fn session_launch_journal_is_pinned() {
    let (_tmp, paths) = pin_root();
    let root = paths.root.clone();
    let dir = root.join("operations/session-launches");
    let mut pins = Pins::default();
    let mut v = oldest_session_launch(PIN_ID, "delivering_brief", 1_700_000_000);
    v["brief"]["requested_delivery"] = json!("initial_prompt");
    v["brief"]["message_ids"] = json!(["0f0f0f0f-0000-4000-8000-0000000000d1"]);
    v["brief"]["next_attempt_at"] = json!(1_700_000_050);
    v["observed"] = json!({"model":"gpt-5","effort":"high","observed_at":1_700_000_040,"source":"codex_thread"});
    let r: Record = serde_json::from_value(v).unwrap();
    save(&paths, &r).unwrap();
    let written = fs::read(dir.join(format!("{PIN_ID}.json"))).unwrap();
    pins.fact("style", pin_style(&written));
    pins.fact(
        "save stamps updated_at",
        serde_json::from_slice::<serde_json::Value>(&written).unwrap()["updated_at"] != PIN_AT,
    );
    pinned("session-launches.json", &written);
    fs::write(
        dir.join(format!("{PIN_ID}.json")),
        pinned_bytes("session-launches.json"),
    )
    .unwrap();
    let old = read(&paths, PIN_ID).unwrap();
    save(&paths, &old).unwrap();
    assert_eq!(
        fs::read(dir.join(format!("{PIN_ID}.json"))).unwrap(),
        pinned_bytes("session-launches.json")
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
        "brief sidecar",
        brief_file(&paths, PIN_ID)
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy(),
    );
    drop(journal_lock(&paths).unwrap());
    // `update` stamps and saves under `journal.lock`.
    let updated = update(&paths, PIN_ID, |r| {
        r.detail = Some("x".into());
        true
    })
    .unwrap();
    pins.fact("update stamps updated_at", updated.updated_at != PIN_AT);
    pins.fact("names after save and journal lock", pin_names(&dir));
    pins.fact("invalid id", pin_err(&root, file(&paths, "../x")));
    pins.fact("missing", pin_err(&root, read(&paths, PIN_ID2)));
    fs::write(dir.join(format!("{PIN_ID3}.json")), PIN_CORRUPT).unwrap();
    pins.fact("corrupt", pin_err(&root, read(&paths, PIN_ID3)));
    fs::write(dir.join(format!("{PIN_ID3}.json")), b"{}").unwrap();
    pins.fact("wrong shape", pin_err(&root, read(&paths, PIN_ID3)));
    pins.fact(
        "status of a wrong-shape record",
        pin_err(&root, status(&paths, PIN_ID3)),
    );
    fs::remove_file(dir.join(format!("{PIN_ID3}.json"))).unwrap();
    fs::write(
        dir.join(format!("{PIN_ID2}.json")),
        serde_json::to_vec_pretty(&oldest_session_launch(PIN_ID2, "complete", 1)).unwrap(),
    )
    .unwrap();
    let o = read(&paths, PIN_ID2).unwrap();
    pins.fact(
        "oldest layout",
        format!(
            "reads; requested_delivery {:?} message_ids {:?} next_attempt_at {}",
            o.brief.requested_delivery, o.brief.message_ids, o.brief.next_attempt_at
        ),
    );
    // Listing: unreadable records skipped, `(created_at, id)` ascending.
    let mut a: Record =
        serde_json::from_value(oldest_session_launch(PIN_ID, "complete", 2)).unwrap();
    a.updated_at = PIN_AT;
    save(&paths, &a).unwrap();
    pin_listing_noise(&dir);
    pins.fact(
        "list (with an unreadable record)",
        list(&paths)
            .unwrap()
            .iter()
            .map(|r| r.id[34..].to_owned())
            .collect::<Vec<_>>()
            .join(","),
    );
    pins.fact(
        "two writers (journal.lock, blocking lock_exclusive)",
        pin_two_workers(&dir.join("journal.lock")),
    );
    pins.finish("session-launches.txt");
}
