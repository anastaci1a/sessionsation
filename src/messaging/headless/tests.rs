use super::*;
#[test]
fn from_component_is_taken_out_and_validated() {
    let mut v = json!({"mode":"submit","from_component":"resource-guard"});
    assert_eq!(
        take_component(&mut v).unwrap().as_deref(),
        Some("resource-guard")
    );
    assert_eq!(v, json!({"mode":"submit"}), "typed requests never see it");
    let mut v = json!({"mode":"submit","from_component":null});
    assert_eq!(take_component(&mut v).unwrap(), None);
    assert_eq!(take_component(&mut json!({"mode":"submit"})).unwrap(), None);
    for bad in [
        json!("bad name"),
        json!(""),
        json!("-x"),
        json!("a".repeat(41)),
        json!(7),
    ] {
        let e = take_component(&mut json!({"from_component":bad}))
            .unwrap_err()
            .to_string();
        assert!(e.starts_with("INVALID_ARGUMENT: from_component"), "{e}");
    }
}
#[test]
fn print_args_never_carry_the_message_and_select_the_session_flag() {
    let id = "11111111-1111-4111-8111-111111111111";
    assert_eq!(
        print_args(ProviderId::Claude, Mode::Resume, id),
        ["-p", "--resume", id, "--output-format", "json"]
    );
    assert_eq!(
        print_args(ProviderId::Claude, Mode::New, id)[1],
        "--session-id"
    );
    let g = print_args(ProviderId::Gemini, Mode::Resume, id);
    assert_eq!(
        g,
        [
            "-p",
            "",
            "-o",
            "json",
            "--approval-mode",
            "default",
            "-r",
            id
        ]
    );
    assert!(!g.iter().any(|a| a == "yolo" || a == "--yolo" || a == "-y"));
    assert_eq!(
        print_args(ProviderId::Gemini, Mode::New, id)[6],
        "--session-id"
    );
}
#[test]
fn result_parsing_accepts_object_or_event_array_only() {
    let c = ProviderId::Claude;
    let o = parse(
        c,
        br#"{"type":"result","result":"hi","session_id":"s","is_error":false}"#,
        Some(0),
    )
    .unwrap();
    assert_eq!(o["result"], "hi");
    let a = parse(
        c,
        br#"[{"type":"system"},{"type":"result","result":"x","session_id":"s"}]"#,
        Some(0),
    )
    .unwrap();
    assert_eq!(a["result"], "x");
    assert!(parse(c, b"not json", Some(0)).is_none());
    assert!(parse(c, br#"{"type":"system"}"#, Some(0)).is_none());
    assert!(parse(c, b"[]", Some(0)).is_none());
    let g = ProviderId::Gemini;
    let ok = parse(
        g,
        br#"{"session_id":"s","response":"hi","stats":{"models":{}}}"#,
        Some(0),
    )
    .unwrap();
    assert_eq!(ok["result"], "hi");
    assert_eq!(ok["is_error"], false);
    let failed = parse(
        g,
        br#"{"session_id":"s","error":{"type":"FatalError","message":"x"}}"#,
        Some(1),
    )
    .unwrap();
    assert_eq!(failed["is_error"], true);
    assert_eq!(failed["subtype"], "FatalError");
    let exit = parse(g, br#"{"session_id":"s","response":"cut"}"#, Some(53)).unwrap();
    assert_eq!(exit["is_error"], true);
    assert_eq!(exit["subtype"], "exit_53");
    assert!(parse(g, b"[]", Some(0)).is_none());
    assert!(parse(g, br#"{"other":1}"#, Some(0)).is_none());
    assert!(parse(g, b"plain text", Some(0)).is_none());
}
#[test]
fn stale_worker_projection_is_never_success_and_never_replays() {
    let d = tempfile::tempdir().unwrap();
    let paths = Paths::new(Some(d.path().join("root"))).unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    let mut r = Record {
        schema_version: 1,
        provider: ProviderId::Claude,
        request: Request {
            api_version: 1,
            message_id: id.clone(),
            mode: Mode::Resume,
            session_id: Some(uuid::Uuid::new_v4().to_string()),
            expected_generation: Some("a".repeat(64)),
            account_id: None,
            directory: None,
            name: None,
            text: "private".into(),
            expires_at: 1,
            timeout_seconds: None,
            recovery: None,
            steering: None,
        },
        session_id: "s".into(),
        conversation_id: "c".into(),
        account: "a".into(),
        directory: "/".into(),
        accepted_generation: "g".into(),
        timeout_seconds: 1,
        phase: "executing".into(),
        state: "execution_started".into(),
        reason: None,
        reply: None,
        reported_session_id: None,
        created_at: 0,
        updated_at: 0,
        started_at: Some(0),
        finished_at: None,
    };
    save(&paths, &mut r).unwrap();
    let p = project(&paths, read(&paths, &id).unwrap()).unwrap();
    assert_eq!(p.state, "delivery_unknown");
    assert_eq!(
        read(&paths, &id).unwrap().phase,
        "executing",
        "projection only"
    );
    let v = receipt_value(&p);
    assert!(!v.to_string().contains("private"));
    assert_eq!(v["facts"]["reply_observed"], false);
    assert!(
        active_for_account(&paths, ProviderId::Claude, "a")
            .unwrap()
            .is_empty()
    );
    r.phase = "admitted".into();
    r.state = "pending_local".into();
    r.updated_at = 0;
    atomic_write(
        &file(&paths, &id).unwrap(),
        &serde_json::to_vec(&r).unwrap(),
    )
    .unwrap();
    assert_eq!(
        project(&paths, read(&paths, &id).unwrap()).unwrap().state,
        "rejected"
    );
}
mod gemini_auth_tests;
mod gemini_sign_in_refusal_tests;

// --------------------------------------------------- pinned journal (claude-deliveries, headless)

include!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/support/journal_pins.rs"
));

fn pinned_delivery(id: &str, created_at: i64) -> Record {
    Record {
        schema_version: 1,
        provider: ProviderId::Gemini,
        request: Request {
            api_version: 1,
            message_id: id.into(),
            mode: Mode::Resume,
            session_id: Some("0f0f0f0f-0000-4000-8000-0000000000b1".into()),
            expected_generation: Some("a".repeat(64)),
            account_id: Some("gemini:me".into()),
            directory: Some("/projects/x".into()),
            name: Some("x".into()),
            text: "fixture".into(),
            expires_at: 1_700_000_900,
            timeout_seconds: Some(60),
            recovery: None,
            steering: None,
        },
        session_id: "0f0f0f0f-0000-4000-8000-0000000000b1".into(),
        conversation_id: "0f0f0f0f-0000-4000-8000-0000000000c1".into(),
        account: "me".into(),
        directory: "/projects/x".into(),
        accepted_generation: "g".into(),
        timeout_seconds: 60,
        phase: "complete".into(),
        state: "replied".into(),
        reason: None,
        reply: Some(serde_json::json!({"text": "ok"})),
        reported_session_id: Some("0f0f0f0f-0000-4000-8000-0000000000c1".into()),
        created_at,
        updated_at: PIN_AT,
        started_at: Some(1_700_000_010),
        finished_at: Some(1_700_000_020),
    }
}

#[test]
fn headless_delivery_journal_is_pinned() {
    let (_tmp, paths) = pin_root();
    let root = paths.root.clone();
    let dir = root.join("messaging/claude-deliveries");
    let mut pins = Pins::default();
    crate::paths::private_dir(&dir).unwrap();
    let mut r = pinned_delivery(PIN_ID, 1_700_000_000);
    save(&paths, &mut r).unwrap();
    let written = fs::read(dir.join(format!("{PIN_ID}.json"))).unwrap();
    pins.fact("style", pin_style(&written));
    pinned("claude-deliveries.json", &unstamp(&written));
    fs::write(
        dir.join(format!("{PIN_ID}.json")),
        pinned_bytes("claude-deliveries.json"),
    )
    .unwrap();
    let mut old = read(&paths, PIN_ID).unwrap();
    assert_eq!(old.updated_at, PIN_AT);
    save(&paths, &mut old).unwrap();
    assert_eq!(
        unstamp(&fs::read(dir.join(format!("{PIN_ID}.json"))).unwrap()),
        pinned_bytes("claude-deliveries.json")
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
        worker_lock(&paths, PIN_ID)
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy(),
    );
    pins.fact("names after save", pin_names(&dir));
    pins.fact("invalid id", pin_err(&root, file(&paths, "../x")));
    pins.fact("missing", pin_err(&root, read(&paths, PIN_ID2)));
    pins.fact(
        "receipt of a missing record",
        pin_err(&root, receipt(&paths, PIN_ID2, false)),
    );
    fs::write(dir.join(format!("{PIN_ID3}.json")), PIN_CORRUPT).unwrap();
    pins.fact("corrupt", pin_err(&root, read(&paths, PIN_ID3)));
    fs::write(dir.join(format!("{PIN_ID3}.json")), b"{}").unwrap();
    pins.fact("wrong shape", pin_err(&root, read(&paths, PIN_ID3)));
    let mut v = serde_json::to_value(pinned_delivery(PIN_ID3, 1)).unwrap();
    v["schema_version"] = serde_json::json!(2);
    fs::write(
        dir.join(format!("{PIN_ID3}.json")),
        serde_json::to_vec(&v).unwrap(),
    )
    .unwrap();
    pins.fact("schema_version 2", pin_err(&root, read(&paths, PIN_ID3)));
    fs::remove_file(dir.join(format!("{PIN_ID3}.json"))).unwrap();
    // The oldest layout still read: no `provider` (written before Gemini: Claude).
    let mut oldest = serde_json::to_value(pinned_delivery(PIN_ID2, 2)).unwrap();
    oldest.as_object_mut().unwrap().remove("provider");
    fs::write(
        dir.join(format!("{PIN_ID2}.json")),
        serde_json::to_vec(&oldest).unwrap(),
    )
    .unwrap();
    pins.fact(
        "oldest layout",
        format!(
            "reads; provider {}",
            read(&paths, PIN_ID2).unwrap().provider.as_str()
        ),
    );
    // Listing: `all` is a plain `read_dir` (no sort) that fails on any unreadable record.
    let mut listed: Vec<String> = all(&paths)
        .unwrap()
        .iter()
        .map(|r| r.request.message_id[34..].to_owned())
        .collect();
    listed.sort();
    pins.fact("all (readable only; sorted here)", listed.join(","));
    pin_listing_noise(&dir);
    pins.fact(
        "all (with an unreadable record)",
        pin_err(&root, all(&paths)),
    );
    let (_other, empty) = pin_root();
    pins.fact(
        "all of a root without the directory",
        format!("{:?}", all(&empty).map(|l| l.len()).ok()),
    );
    pins.fact(
        "two workers (claude-delivery-worker try_lock, HEADLESS_WORKER_RUNNING)",
        pin_two_workers(&worker_lock(&paths, PIN_ID).unwrap()),
    );
    pins.finish("claude-deliveries.txt");
}
