use super::*;
#[test]
fn pane_reused_defaults_false_and_is_omitted_while_false() {
    let fixtures: serde_json::Value =
        serde_json::from_str(include_str!("../../docs/contract/fixtures.json")).unwrap();
    let mut receipt: Receipt = serde_json::from_value(fixtures["launch_receipt"].clone()).unwrap();
    assert!(!receipt.pane_reused);
    assert!(
        serde_json::to_value(&receipt)
            .unwrap()
            .get("pane_reused")
            .is_none()
    );
    receipt.pane_reused = true;
    let stored = serde_json::to_value(&receipt).unwrap();
    assert_eq!(stored["pane_reused"], true);
    assert!(
        serde_json::from_value::<Receipt>(stored)
            .unwrap()
            .pane_reused
    );
}
#[test]
fn legacy_creation_time_stays_unknown_and_admission_time_is_immutable() {
    let fixtures: serde_json::Value =
        serde_json::from_str(include_str!("../../docs/contract/fixtures.json")).unwrap();
    let mut receipt: Receipt = serde_json::from_value(fixtures["launch_receipt"].clone()).unwrap();
    assert_eq!(receipt.created_at, None);
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::new(Some(tmp.path().join("data"))).unwrap();
    save(&paths, &mut receipt).unwrap();
    assert_eq!(
        status(&paths, &receipt.request.request_id)
            .unwrap()
            .created_at,
        None
    );
    receipt.created_at = Some(123);
    receipt.phase = "running".into();
    save(&paths, &mut receipt).unwrap();
    let loaded = status(&paths, &receipt.request.request_id).unwrap();
    assert_eq!(loaded.created_at, Some(123));
    assert!(loaded.updated_at > 123);
    let mut resume_value = fixtures["resume_receipt"].clone();
    resume_value["conversation_id"] = serde_json::json!("11111111-1111-4111-8111-111111111111");
    resume_value["generation"] = serde_json::json!("legacy-generation");
    let resume: crate::resume::Receipt = serde_json::from_value(resume_value).unwrap();
    assert_eq!(resume.created_at, None);
    let deletion: crate::account_deletion::Record =
        serde_json::from_value(fixtures["account_deletion"].clone()).unwrap();
    assert_eq!(deletion.created_at, None);
}
#[test]
fn directory_preview_does_not_create_and_rejects_late_collision() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("new");
    let d = Directory {
        path: p.clone(),
        create: vec![p.clone()],
        confirmed_existing: false,
    };
    directory_check(&d).unwrap();
    assert!(!p.exists());
    fs::create_dir(&p).unwrap();
    assert!(directory_check(&d).is_err());
    assert!(
        directory_check(&Directory {
            path: p.clone(),
            create: vec![],
            confirmed_existing: false
        })
        .is_err()
    );
    directory_check(&Directory {
        path: p,
        create: vec![],
        confirmed_existing: true,
    })
    .unwrap();
}
#[test]
fn session_limit_is_separate_from_directory_and_space_names() {
    for name in ["a".repeat(64), "界".repeat(64)] {
        validate_session_name(&name).unwrap();
    }
    for name in ["a".repeat(65), "界".repeat(65)] {
        assert!(validate_session_name(&name).is_err());
        validate_name(&name).unwrap();
    }
}
#[test]
fn hosted_launches_are_claude_only_with_a_known_permission_mode() {
    let fixtures: serde_json::Value =
        serde_json::from_str(include_str!("../../docs/contract/fixtures.json")).unwrap();
    let mut r: Request = serde_json::from_value(fixtures["launch_request"].clone()).unwrap();
    assert!(r.hosted.is_none(), "older requests stay valid");
    r.account_id = "claude:personal".into();
    r.hosted = Some(Hosted {
        permission_mode: Some("plan".into()),
    });
    shape(&r).unwrap();
    r.hosted = Some(Hosted {
        permission_mode: Some("yolo".into()),
    });
    assert!(shape(&r).is_err());
    r.hosted = Some(Hosted {
        permission_mode: None,
    });
    r.account_id = "codex:work".into();
    assert!(
        shape(&r)
            .unwrap_err()
            .to_string()
            .contains("UNSUPPORTED_PROVIDER_OPERATION")
    );
    let mut v = fixtures["launch_request"].clone();
    v["hosted"] = serde_json::json!({"permission_mode":"plan","extra":1});
    assert!(serde_json::from_value::<Request>(v).is_err());
}
#[test]
fn model_and_reasoning_effort_are_codex_only_validated_and_become_options() {
    let fixtures: serde_json::Value =
        serde_json::from_str(include_str!("../../docs/contract/fixtures.json")).unwrap();
    let mut r: Request = serde_json::from_value(fixtures["launch_request"].clone()).unwrap();
    assert!(
        r.model.is_none() && r.reasoning_effort.is_none(),
        "older requests stay valid"
    );
    r.account_id = "codex:work".into();
    r.model = Some("gpt-6-astra".into());
    r.reasoning_effort = Some("medium".into());
    shape(&r).unwrap();
    assert_eq!(
        model_options(r.model.as_deref(), r.reasoning_effort.as_deref()),
        [
            "-m",
            "gpt-6-astra",
            "-c",
            "model_reasoning_effort=\"medium\""
        ]
    );
    assert!(model_options(None, None).is_empty());
    for bad in ["", "-x", "a b", "a;b", "a\nb", "$(x)", &"m".repeat(101)] {
        r.model = Some(bad.into());
        assert!(
            shape(&r).unwrap_err().to_string().contains("INVALID_MODEL"),
            "{bad:?}"
        );
    }
    r.model = None;
    for bad in ["MEDIUM", "", "extreme", "medium\""] {
        r.reasoning_effort = Some(bad.into());
        assert!(
            shape(&r)
                .unwrap_err()
                .to_string()
                .contains("INVALID_REASONING_EFFORT"),
            "{bad:?}"
        );
    }
    r.reasoning_effort = Some("high".into());
    // Contract 1.49.0: Claude terminal launches take an exact id and a Claude effort.
    r.account_id = "claude:work".into();
    shape(&r).unwrap();
    r.model = Some("claude-fable-5-2".into());
    r.reasoning_effort = Some("max".into());
    shape(&r).unwrap();
    r.model = Some("fable".into());
    assert!(shape(&r).unwrap_err().to_string().contains("INVALID_MODEL"));
    r.model = Some("claude-fable-5-2".into());
    r.reasoning_effort = Some("minimal".into());
    assert!(
        shape(&r)
            .unwrap_err()
            .to_string()
            .contains("INVALID_REASONING_EFFORT")
    );
    r.reasoning_effort = Some("high".into());
    r.hosted = Some(Hosted {
        permission_mode: None,
    });
    assert!(
        shape(&r)
            .unwrap_err()
            .to_string()
            .contains("UNSUPPORTED_PROVIDER_OPERATION")
    );
    r.hosted = None;
    r.account_id = "gemini:g".into();
    assert!(
        shape(&r)
            .unwrap_err()
            .to_string()
            .contains("UNSUPPORTED_PROVIDER_OPERATION")
    );
    // A request with a model still reads as a 1.48-shaped request (same fields).
    r.account_id = "claude:work".into();
    let bytes = serde_json::to_value(&r).unwrap();
    assert_eq!(serde_json::from_value::<Request>(bytes).unwrap(), r);
    let mut v = fixtures["launch_request"].clone();
    v["model"] = serde_json::json!(5);
    assert!(serde_json::from_value::<Request>(v).is_err());
}
#[test]
fn request_id_and_name_cannot_be_paths() {
    assert!(validate_id("../x").is_err());
    for n in ["../x", ".", "..", " x", "x/y"] {
        assert!(validate_name(n).is_err());
    }
}
fn fixture(paths: &Paths, phase: &str) -> String {
    fixture_named(paths, phase, "stuck-name")
}
fn fixture_named(paths: &Paths, phase: &str, name: &str) -> String {
    let fixtures: serde_json::Value =
        serde_json::from_str(include_str!("../../docs/contract/fixtures.json")).unwrap();
    let mut r: Receipt = serde_json::from_value(fixtures["launch_receipt"].clone()).unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    r.request.request_id = id.clone();
    r.request.name = name.into();
    r.phase = phase.into();
    r.pane_id = None;
    save(paths, &mut r).unwrap();
    catalog::reserve_name(paths, None, name, &id).unwrap();
    id
}
#[test]
fn ack_timeout_while_still_dispatching_fails_and_releases_the_name() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::new(Some(tmp.path().join("data"))).unwrap();
    let id = fixture(&paths, "dispatching");
    let e = expire_ack(&paths, &id).unwrap_err().to_string();
    assert!(e.starts_with("LAUNCH_RUN_NEVER_STARTED"));
    let r = status(&paths, &id).unwrap();
    assert_eq!(r.phase, "failed");
    assert!(r.detail.unwrap().contains("LAUNCH_RUN_NEVER_STARTED"));
    catalog::reserve_name(&paths, None, "stuck-name", "other").unwrap();
}
#[test]
fn ack_timeout_after_launch_run_claimed_stays_uncertain() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::new(Some(tmp.path().join("data"))).unwrap();
    let id = fixture(&paths, "starting_provider");
    assert_eq!(
        expire_ack(&paths, &id).unwrap_err().to_string(),
        "LAUNCH_ACK_UNCERTAIN"
    );
    assert_eq!(status(&paths, &id).unwrap().phase, "starting_provider");
    assert!(catalog::reserve_name(&paths, None, "stuck-name", "other").is_err());
}
#[test]
fn a_pre_start_refusal_is_failed_but_a_possible_start_stays_uncertain() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::new(Some(tmp.path().join("data"))).unwrap();
    let error = anyhow::anyhow!("ACCOUNT_BUSY: an account operation held the lock for 120s");
    assert_eq!(
        failure_line(&error),
        "sessionsation launch failed: ACCOUNT_BUSY: an account operation held the lock for 120s"
    );
    let id = fixture_named(&paths, "starting_provider", "pre-start");
    note_account_wait(&paths, &id);
    assert_eq!(
        status(&paths, &id).unwrap().detail.as_deref(),
        Some(ACCOUNT_WAIT_DETAIL)
    );
    settle_run_failure(&paths, &id, &error, false).unwrap();
    let r = status(&paths, &id).unwrap();
    assert_eq!(r.phase, "failed");
    assert!(r.detail.unwrap().starts_with("ACCOUNT_BUSY"));
    // 1.73.1: a later failure report never turns a final phase back into `uncertain`.
    settle_run_failure(&paths, &id, &anyhow::anyhow!("late"), true).unwrap();
    assert_eq!(status(&paths, &id).unwrap().phase, "failed");
    catalog::reserve_name(&paths, None, "pre-start", "other").unwrap();
    let id = fixture_named(&paths, "starting_provider", "maybe-started");
    settle_run_failure(&paths, &id, &anyhow::anyhow!("lost reply"), true).unwrap();
    assert_eq!(status(&paths, &id).unwrap().phase, "uncertain");
    assert!(catalog::reserve_name(&paths, None, "maybe-started", "other").is_err());
}
#[tokio::test]
async fn run_refuses_after_the_ack_timeout() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::new(Some(tmp.path().join("data"))).unwrap();
    let id = fixture(&paths, "dispatching");
    let _ = expire_ack(&paths, &id);
    let e = run(&paths, &id).await.unwrap_err().to_string();
    assert_eq!(e, "LAUNCH_ALREADY_DISPATCHED");
    assert_eq!(status(&paths, &id).unwrap().phase, "failed");
}
#[tokio::test]
async fn abandon_uncertain_launch_releases_name_and_refuses_when_a_session_exists() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::new(Some(tmp.path().join("data"))).unwrap();
    let e = |r: Result<Value>| r.unwrap_err().to_string();
    let blocked = fixture_named(&paths, "uncertain", "blocked-name");
    catalog::complete_reserved(
        &paths,
        &blocked,
        None,
        "blocked-name",
        ProviderId::Codex,
        "fixture",
        "conv",
        None,
        None,
    )
    .unwrap();
    assert_eq!(
        e(abandon(&paths, &blocked, &blocked).await),
        "SESSION_EXISTS"
    );
    let fresh = fixture_named(&paths, "dispatching", "fresh-name");
    assert_eq!(
        e(abandon(&paths, &fresh, &fresh).await),
        "OPERATION_NOT_STUCK"
    );
    let id = fixture(&paths, "uncertain");
    assert_eq!(e(abandon(&paths, &id, "x").await), "CONFIRMATION_MISMATCH");
    let done = abandon(&paths, &id, &id).await.unwrap();
    assert_eq!(done["phase"], "abandoned");
    assert_eq!(done["abandoned_from"], "uncertain");
    assert_eq!(
        e(abandon(&paths, &id, &id).await),
        "OPERATION_ALREADY_TERMINAL"
    );
    catalog::reserve_name(&paths, None, "stuck-name", "other").unwrap();
}
/// Kept from S2 (adapted: hosted Claude is restored in 1.70.0): a receipt request with
/// `hosted` reads and keeps the field; the shape check takes it for Claude only.
#[test]
fn a_legacy_receipt_request_with_hosted_still_reads_and_a_new_one_is_accepted() {
    let fixtures: serde_json::Value =
        serde_json::from_str(include_str!("../../docs/contract/fixtures.json")).unwrap();
    let mut v = fixtures["launch_request"].clone();
    v["hosted"] = json!({"permission_mode": "default"});
    let r: Request = serde_json::from_value(v.clone()).unwrap();
    assert!(r.hosted.is_some());
    assert!(serde_json::to_string(&r).unwrap().contains("hosted"));
    if !r.account_id.starts_with("claude:") {
        let e = shape(&r).unwrap_err().to_string();
        assert!(e.contains("hosted sessions are Claude-only"), "{e}");
    }
    v["account_id"] = json!("claude:work");
    v["model"] = serde_json::Value::Null;
    v["reasoning_effort"] = serde_json::Value::Null;
    shape(&serde_json::from_value(v).unwrap()).unwrap();
}

// ---------------------------------------------------------------- pinned journal (launches)

include!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/support/journal_pins.rs"
));

/// The oldest receipt layout still read: no `created_at`, `worker`, `permissions`, `model`,
/// `reasoning_effort`, `hosted`, `space_label`, `inline` or `pane_reused`.
fn oldest_launch_receipt() -> serde_json::Value {
    let fixtures: serde_json::Value =
        serde_json::from_str(include_str!("../../docs/contract/fixtures.json")).unwrap();
    fixtures["launch_receipt"].clone()
}
/// Today's receipt for the pins: every optional field the writer emits set.
fn pinned_launch_receipt(id: &str, phase: &str, created_at: i64) -> Receipt {
    let mut v = oldest_launch_receipt();
    v["request"]["request_id"] = json!(id);
    v["request"]["permissions"] = json!("default");
    v["request"]["model"] = json!("gpt-5");
    v["request"]["reasoning_effort"] = json!("high");
    v["phase"] = json!(phase);
    v["pane_id"] = json!("herdr/fixture/w1:p9");
    v["created_at"] = json!(created_at);
    v["updated_at"] = json!(PIN_AT);
    v["space_label"] = json!("Fixture");
    v["pane_reused"] = json!(true);
    v["worker"] = json!({"pid": 4242, "start": 99});
    serde_json::from_value(v).unwrap()
}

#[tokio::test]
async fn launch_receipt_journal_is_pinned() {
    let (_tmp, paths) = pin_root();
    let root = paths.root.clone();
    let dir = root.join("operations/launches");
    let mut pins = Pins::default();
    // Bytes: today's writer, then the pinned bytes read back and written again unchanged.
    let mut r = pinned_launch_receipt(PIN_ID, "dispatching", 1_700_000_000);
    save(&paths, &mut r).unwrap();
    let written = fs::read(dir.join(format!("{PIN_ID}.json"))).unwrap();
    pins.fact("style", pin_style(&written));
    pinned("launches.json", &unstamp(&written));
    fs::write(
        dir.join(format!("{PIN_ID}.json")),
        pinned_bytes("launches.json"),
    )
    .unwrap();
    let mut old = status(&paths, PIN_ID).unwrap();
    assert_eq!(old.updated_at, PIN_AT);
    save(&paths, &mut old).unwrap();
    assert_eq!(
        unstamp(&fs::read(dir.join(format!("{PIN_ID}.json"))).unwrap()),
        pinned_bytes("launches.json")
    );
    pins.fact(
        "file",
        location(&paths, PIN_ID)
            .unwrap()
            .strip_prefix(&root)
            .unwrap()
            .display(),
    );
    pins.fact(
        "worker lock",
        location(&paths, PIN_ID)
            .unwrap()
            .with_extension("worker.lock")
            .file_name()
            .unwrap()
            .to_string_lossy(),
    );
    drop(lock(&paths).unwrap());
    pins.fact("names after save and admission lock", pin_names(&dir));
    pins.fact("invalid id", pin_err(&root, location(&paths, "../x")));
    pins.fact("missing", pin_err(&root, status(&paths, PIN_ID2)));
    fs::write(dir.join(format!("{PIN_ID3}.json")), PIN_CORRUPT).unwrap();
    pins.fact("corrupt", pin_err(&root, status(&paths, PIN_ID3)));
    fs::write(dir.join(format!("{PIN_ID3}.json")), b"{}").unwrap();
    pins.fact("wrong shape", pin_err(&root, status(&paths, PIN_ID3)));
    fs::remove_file(dir.join(format!("{PIN_ID3}.json"))).unwrap();
    // The oldest layout still read.
    let mut oldest = oldest_launch_receipt();
    oldest["request"]["request_id"] = json!(PIN_ID2);
    fs::write(
        dir.join(format!("{PIN_ID2}.json")),
        serde_json::to_vec_pretty(&oldest).unwrap(),
    )
    .unwrap();
    let o = status(&paths, PIN_ID2).unwrap();
    pins.fact(
        "oldest layout",
        format!(
            "reads; created_at {:?} worker {:?} permissions {:?} pane_reused {}",
            o.created_at,
            o.worker.map(|w| w.pid),
            o.request.permissions,
            o.pane_reused
        ),
    );
    fs::remove_file(dir.join(format!("{PIN_ID2}.json"))).unwrap();
    // Listing: `api launch list` (strict, newest `updated_at` first) and the projection
    // `receipts` (unreadable skipped, directory order).
    let mut a = pinned_launch_receipt(PIN_ID, "running", 2);
    save(&paths, &mut a).unwrap();
    let mut b = pinned_launch_receipt(PIN_ID2, "failed", 1);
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
    let ids = |v: serde_json::Value| {
        v.as_array()
            .unwrap()
            .iter()
            .map(|r| r["request"]["request_id"].as_str().unwrap()[34..].to_owned())
            .collect::<Vec<_>>()
            .join(",")
    };
    pins.fact(
        "list (readable only)",
        ids(api(&paths, Command::List).await.unwrap()),
    );
    pin_listing_noise(&dir);
    pins.fact(
        "list (with an unreadable record)",
        pin_err(&root, api(&paths, Command::List).await),
    );
    let mut projected: Vec<String> = receipts(&paths)
        .iter()
        .map(|r| r.request.request_id[34..].to_owned())
        .collect();
    projected.sort();
    pins.fact("receipts projection (sorted here)", projected.join(","));
    pins.fact(
        "two workers (launch-worker blocks on lock_exclusive)",
        pin_two_workers(
            &location(&paths, PIN_ID)
                .unwrap()
                .with_extension("worker.lock"),
        ),
    );
    pins.finish("launches.txt");
}

/// Mixed-version handshake, launch side: a receipt a previous release wrote (the pinned bytes)
/// is read by today's `launch-run` path, which refuses it for the right reason and leaves the
/// bytes untouched; today's writer reproduces the pinned bytes (the comparison above).
#[tokio::test]
async fn a_previous_release_launch_receipt_is_read_by_todays_runner() {
    let (_tmp, paths) = pin_root();
    let file = paths
        .root
        .join(format!("operations/launches/{PIN_ID}.json"));
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let old = pinned_bytes("launches.json");
    fs::write(&file, &old).unwrap();
    // Phase `dispatching`, but this is not the recorded pane: refused before any provider.
    let e = run(&paths, PIN_ID).await.unwrap_err();
    assert_eq!(format!("{e:#}"), "HOST_WRONG_PANE");
    assert_eq!(fs::read(&file).unwrap(), old);
    // A receipt that is no longer dispatching: the runner's own refusal.
    let mut v: serde_json::Value = serde_json::from_slice(&old).unwrap();
    v["phase"] = json!("running");
    fs::write(&file, serde_json::to_vec_pretty(&v).unwrap()).unwrap();
    let e = run(&paths, PIN_ID).await.unwrap_err();
    assert_eq!(format!("{e:#}"), "LAUNCH_ALREADY_DISPATCHED");
    assert_eq!(
        failure_line(&e),
        "sessionsation launch failed: LAUNCH_ALREADY_DISPATCHED"
    );
}

/// Receipt 11 (contract 1.76.0): a reader from before 1.76.0 parses a 1.76.0 receipt.
/// `expires_at` is a top-level receipt field, whose struct never denied unknown fields, and
/// never part of the frozen `Request`, which does.
#[test]
fn a_pre_1_76_reader_parses_a_1_76_receipt() {
    #[derive(Deserialize)]
    struct Pre176 {
        request: Request,
        phase: String,
        created_at: Option<i64>,
    }
    let mut r = pinned_launch_receipt(PIN_ID, "admitted", 1);
    r.expires_at = Some(601);
    let mut v = serde_json::to_value(&r).unwrap();
    assert_eq!(
        (v["expires_at"].as_i64(), v["request"].get("expires_at")),
        (Some(601), None)
    );
    let old: Pre176 = serde_json::from_value(v.clone()).unwrap();
    assert_eq!((old.phase.as_str(), old.created_at), ("admitted", Some(1)));
    assert_eq!(old.request, r.request);
    v["a_later_field"] = json!(true);
    assert_eq!(
        serde_json::from_value::<Receipt>(v).unwrap().expires_at,
        Some(601)
    );
}
/// Gate (c) (contract 1.76.0): reaching `creating_terminal` expired settles `failed` with
/// `LAUNCH_EXPIRED` in the same save and frees the name.
#[test]
fn the_terminal_gate_settles_an_expired_launch_and_frees_its_name() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::new(Some(tmp.path().join("data"))).unwrap();
    let id = fixture_named(&paths, "preparing", "gated");
    let r = change(&paths, &id, |r| {
        r.expires_at = Some(1);
        r.phase = "creating_terminal".into();
        r.gate(&paths, "creating_terminal")
    })
    .unwrap();
    assert_eq!(status(&paths, &id).unwrap().phase, "failed");
    assert!(r.detail.unwrap().starts_with("LAUNCH_EXPIRED"));
    catalog::reserve_name(&paths, None, "gated", "other").unwrap();
}
