use super::*;
#[test]
fn queue_reason_names_the_real_peer_blocker() {
    // Terminal available, live steering on, socket unlinked.
    let unlinked: Result<(), String> = Err(claude::peer::SOCKET_UNLINKED.into());
    let r = queue_blocked_reason(true, &unlinked).unwrap();
    assert!(r.starts_with("PEER_SOCKET_UNLINKED"), "{r}");
    assert!(!r.contains("enable live steering"), "{r}");
    let off: Result<(), String> = Err(claude::peer::DISABLED.into());
    let r = queue_blocked_reason(true, &off).unwrap();
    assert!(
        r.starts_with("TERMINAL_QUEUE_UNSUPPORTED") && r.contains("enable live steering"),
        "{r}"
    );
    let r = queue_blocked_reason(false, &off).unwrap();
    assert!(r.starts_with("LIVE_STEERING_DISABLED"), "{r}");
    assert_eq!(queue_blocked_reason(true, &Ok(())), None);
}
#[test]
fn peer_failures_keep_their_own_code_and_ok() {
    let e = anyhow::anyhow!(claude::peer::SOCKET_UNLINKED);
    assert!(peer_endpoint_reason(&e).starts_with("PEER_SOCKET_UNLINKED"));
    let e = anyhow::anyhow!("PERMISSION_DENIED");
    assert_eq!(peer_endpoint_reason(&e), "PERMISSION_DENIED");
    let e = anyhow::anyhow!("socket is stale");
    assert_eq!(
        peer_endpoint_reason(&e),
        "PEER_ENDPOINT_UNAVAILABLE: socket is stale"
    );
    assert_eq!(
        terminal_unavailable("TERMINAL_INPUT_DISABLED").to_string(),
        terminal::DISABLED
    );
}
#[test]
fn hosted_rows_point_stop_at_the_hosted_api_and_explain_add_to_herdr() {
    let mut v = json!({"capabilities":{"stop":false,"add_to_herdr":false},"capability_reasons":{
        "stop":"no verified Claude process lifecycle control","add_to_herdr":"INTERACTIVE_ELSEWHERE: x"}});
    apply_hosted_reasons(&mut v, false);
    assert!(
        v["capability_reasons"]["stop"]
            .as_str()
            .unwrap()
            .starts_with("no verified")
    );
    apply_hosted_reasons(&mut v, true);
    assert!(
        v["capability_reasons"]["stop"]
            .as_str()
            .unwrap()
            .contains("api hosted stop")
    );
    assert!(
        v["capability_reasons"]["restart"]
            .as_str()
            .unwrap()
            .starts_with("HOSTED_SESSION")
    );
    assert!(
        v["capability_reasons"]["add_to_herdr"]
            .as_str()
            .unwrap()
            .starts_with("HOSTED_SESSION")
    );
    assert_eq!(v["capabilities"]["add_to_herdr"], false);
}
#[test]
fn transcript_scan_needs_the_anchor_and_stops_at_the_next_input() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("t.jsonl");
    let id = "22222222-2222-4222-8222-222222222222";
    let lines = [
        json!({"type":"assistant","message":{"content":[{"type":"text","text":"before"}]}}),
        json!({"type":"user","isMeta":true,"origin":{"msg_id":id},"message":{"content":"peer text"}}),
        json!({"type":"assistant","message":{"content":[{"type":"text","text":"one"},{"type":"tool_use","name":"Bash"}]}}),
        json!({"type":"user","message":{"content":[{"type":"tool_result","content":"x"}]}}),
        json!({"type":"assistant","message":{"content":[{"type":"text","text":"two"}]}}),
        json!({"type":"user","message":{"content":"next input"}}),
        json!({"type":"assistant","message":{"content":[{"type":"text","text":"after"}]}}),
    ];
    let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
    fs::write(&p, &text).unwrap();
    let s = scan(&p, 0, id).unwrap();
    assert!(s.anchor_found && s.turn_ended);
    assert_eq!(s.reply, ["one", "two"]);
    // Anchor absent: nothing is attributed.
    let s = scan(&p, 0, "33333333-3333-4333-8333-333333333333").unwrap();
    assert_eq!(s, Scan::default());
    // An unfinished turn is not ended; an assistant record naming the id is no anchor.
    fs::write(
        &p,
        format!(
            "{}\n{}\n{}\n",
            json!({"type":"assistant","message":{"content":[{"type":"text","text":id}]}}),
            lines[1],
            lines[2]
        ),
    )
    .unwrap();
    let s = scan(&p, 0, id).unwrap();
    assert!(s.anchor_found && !s.turn_ended);
    assert_eq!(s.reply, ["one"]);
}
#[test]
fn requests_accept_only_claude_steering_options() {
    let base = json!({"api_version":1,"message_id":uuid::Uuid::new_v4().to_string(),"mode":"steer",
        "session_id":uuid::Uuid::new_v4().to_string(),"expected_generation":"a".repeat(64),"text":"x","expires_at":1});
    let ok: Request = serde_json::from_value(base.clone()).unwrap();
    assert!(shape(&ok).is_ok());
    let mut v = base.clone();
    v["steering"] = json!({"version":1,"interrupt":true});
    assert!(shape(&serde_json::from_value(v.clone()).unwrap()).is_ok());
    v["mode"] = json!("queue");
    assert!(shape(&serde_json::from_value(v).unwrap()).is_err());
    let mut codex = base.clone();
    codex["steering"] = json!({"version":1,"expected_turn_id":"t"});
    assert!(serde_json::from_value::<Request>(codex).is_err());
    assert_eq!(priority("steer"), "next");
    assert_eq!(priority("submit"), "next");
    assert_eq!(priority("queue"), "later");
}

fn peer_record(id: &str, allowed: bool, written: bool) -> Record {
    serde_json::from_value(json!({"schema_version":1,"kind":"peer",
        "request":{"api_version":1,"message_id":id,"mode":"steer","session_id":"s","expected_generation":"g",
            "text":"hello","expires_at":i64::MAX,"origin":"agent","delivery":"native"},
        "session_id":"s","conversation_id":"c","account":"a","accepted_generation":"g","priority":"next",
        "host_epoch":null,"phase":"dispatching","state":"pending_local","reason":null,
        "facts":{"written":written,"lifecycle":[],"input_recorded":false,"folded":false,"shared_with_turn":false,
            "interrupt_requested":false,"peer_status":[],"idle_notice":null},
        "reply_text":"","reply_truncated":false,"result":null,
        "peer":{"pid":1,"process_start":1,"socket":"/x/1.sock","transcript":null,"anchor_offset":null,
            "notify_msg_id":"n","anchor_found":false,"turn_ended":false},
        "terminal":terminal::Terminal { target: "herdr/x".into(), pid: 1, delivered_text: "hello".into(), ..Default::default() },
        "fallback_allowed":allowed,"observation_error":null,"created_at":1,"updated_at":1,
        "dispatched_at":1,"started_at":null,"finished_at":null,"evidence_at":null}))
    .unwrap()
}

#[test]
fn an_unsent_native_request_becomes_terminal_input_exactly_once() {
    let d = tempfile::tempdir().unwrap();
    let paths = Paths::new(Some(d.path().join("root"))).unwrap();
    private_dir(&dir(&paths)).unwrap();
    let (a, b, c) = (
        uuid::Uuid::new_v4().to_string(),
        uuid::Uuid::new_v4().to_string(),
        uuid::Uuid::new_v4().to_string(),
    );
    for (id, allowed, written) in [(&a, true, false), (&b, true, true), (&c, false, false)] {
        save(&paths, &mut peer_record(id, allowed, written)).unwrap();
    }
    // Connection never opened: converted, not yet complete, native evidence gone.
    assert!(fall_back_to_terminal(&paths, &a, "PEER_SOCKET_UNREACHABLE", "delivery").unwrap());
    let r = read(&paths, &a).unwrap();
    assert_eq!(
        (r.kind.as_str(), r.phase.as_str()),
        ("terminal", "admitted")
    );
    assert!(r.peer.is_none());
    assert_eq!(r.fallback.unwrap()["reason"], "PEER_SOCKET_UNREACHABLE");
    // Converting again is a no-op (the record is no longer a peer record).
    assert!(!fall_back_to_terminal(&paths, &a, "x", "delivery").unwrap());
    // A byte was written, or no fallback was prepared: never converted.
    assert!(!fall_back_to_terminal(&paths, &b, "PEER_WRITE_FAILED", "delivery").unwrap());
    assert!(!fall_back_to_terminal(&paths, &c, "PEER_SOCKET_UNREACHABLE", "delivery").unwrap());
    for id in [&b, &c] {
        let r = read(&paths, id).unwrap();
        assert_eq!(r.kind, "peer");
        assert!(r.fallback.is_none());
    }
}

// ------------------------------------------------------------- pinned journal (claude-steer)

include!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/support/journal_pins.rs"
));

fn pinned_steer_record(id: &str) -> Record {
    let mut r = peer_record(id, true, true);
    r.created_at = 1_700_000_000;
    r.updated_at = PIN_AT;
    r.dispatched_at = Some(1_700_000_010);
    r.provider = Some("gemini".into());
    r.origin_resolved = Some("agent".into());
    r.origin_source = Some("explicit".into());
    r.redispatched_at = vec![1_700_000_020];
    r.held_at = Some(1_700_000_005);
    r
}

#[test]
fn claude_steer_journal_is_pinned() {
    let (_tmp, paths) = pin_root();
    let root = paths.root.clone();
    let dir = root.join("messaging/claude-steer");
    let mut pins = Pins::default();
    private_dir(&dir).unwrap();
    let mut r = pinned_steer_record(PIN_ID);
    save(&paths, &mut r).unwrap();
    let written = fs::read(dir.join(format!("{PIN_ID}.json"))).unwrap();
    pins.fact("style", pin_style(&written));
    pinned("claude-steer.json", &unstamp(&written));
    fs::write(
        dir.join(format!("{PIN_ID}.json")),
        pinned_bytes("claude-steer.json"),
    )
    .unwrap();
    let mut old = read(&paths, PIN_ID).unwrap();
    assert_eq!(old.updated_at, PIN_AT);
    save(&paths, &mut old).unwrap();
    assert_eq!(
        unstamp(&fs::read(dir.join(format!("{PIN_ID}.json"))).unwrap()),
        pinned_bytes("claude-steer.json")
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
    drop(records_lock(&paths).unwrap());
    drop(pane_lock(&paths, "herdr/default/w1:p2").unwrap());
    pins.fact(
        "names after save, records lock and a pane lock",
        pin_names(&dir),
    );
    pins.fact("invalid id", pin_err(&root, file(&paths, "../x")));
    pins.fact("missing", pin_err(&root, read(&paths, PIN_ID2)));
    fs::write(dir.join(format!("{PIN_ID3}.json")), PIN_CORRUPT).unwrap();
    pins.fact("corrupt", pin_err(&root, read(&paths, PIN_ID3)));
    fs::write(dir.join(format!("{PIN_ID3}.json")), b"{}").unwrap();
    pins.fact("wrong shape", pin_err(&root, read(&paths, PIN_ID3)));
    let mut v = serde_json::to_value(pinned_steer_record(PIN_ID3)).unwrap();
    v["schema_version"] = json!(2);
    fs::write(
        dir.join(format!("{PIN_ID3}.json")),
        serde_json::to_vec(&v).unwrap(),
    )
    .unwrap();
    pins.fact("schema_version 2", pin_err(&root, read(&paths, PIN_ID3)));
    fs::remove_file(dir.join(format!("{PIN_ID3}.json"))).unwrap();
    // The oldest layout still read: none of the optional later fields.
    let mut oldest = serde_json::to_value(peer_record(PIN_ID2, false, false)).unwrap();
    for key in ["terminal", "fallback_allowed"] {
        oldest.as_object_mut().unwrap().remove(key);
    }
    for key in ["silent_accept", "result_seen", "turn_interrupted"] {
        oldest["facts"].as_object_mut().unwrap().remove(key);
    }
    fs::write(
        dir.join(format!("{PIN_ID2}.json")),
        serde_json::to_vec(&oldest).unwrap(),
    )
    .unwrap();
    let o = read(&paths, PIN_ID2).unwrap();
    pins.fact(
        "oldest layout",
        format!(
            "reads; terminal {} fallback_allowed {} provider {:?} origin {:?} sender {} plan {}",
            o.terminal.is_some(),
            o.fallback_allowed,
            o.provider,
            o.origin_resolved,
            o.sender.is_some(),
            o.plan.is_some()
        ),
    );
    // Listing: `all` is a plain `read_dir` (no sort; directory order), unreadable records
    // skipped, nothing on a directory error.
    pin_listing_noise(&dir);
    let mut listed: Vec<String> = all(&paths)
        .iter()
        .map(|r| r.request.message_id[34..].to_owned())
        .collect();
    listed.sort();
    pins.fact(
        "all (with an unreadable record; sorted here)",
        listed.join(","),
    );
    let (_other, empty) = pin_root();
    pins.fact("all of a root without the directory", all(&empty).len());
    fs::create_dir_all(empty.root.join("messaging")).unwrap();
    fs::write(
        empty.root.join("messaging/claude-steer"),
        b"not a directory",
    )
    .unwrap();
    pins.fact("all when the directory is a file", all(&empty).len());
    pins.fact(
        "two workers (every claude-steer worker uses try_lock and exits Ok when held)",
        pin_two_workers(&worker_lock(&paths, PIN_ID).unwrap()),
    );
    pins.finish("claude-steer.txt");
}

/// SR-1 T34: a hosted row's process is the host's child, with or without a registry pid; a
/// starting host has none (the run table opens an identity_unknown gap).
#[test]
fn t34_a_hosted_row_carries_the_child_identity() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths {
        root: dir.path().join("state"),
        runtime: dir.path().join("run"),
    };
    let c = "11111111-2222-4333-8444-555555555555";
    let host_dir = paths.root.join(crate::layout::CLAUDE_HOSTED).join(c);
    std::fs::create_dir_all(&host_dir).unwrap();
    let mut child = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let (pid, start) = (
        child.id(),
        crate::external::process_start_time(child.id()).unwrap(),
    );
    let now = crate::daemon::now();
    let host = |state: &str, child: Option<(u32, u64)>| {
        json!({"schema_version":1,"conversation_id":c,"session_id":"h1","account":"x","directory":"/",
            "origin":"new","permission_mode":"default","effective_permission_mode":null,"epoch":1,
            "state":state,"reason":null,"worker_pid":null,"worker_start":null,
            "child_pid":child.map(|c| c.0),"child_start":child.map(|c| c.1),"busy":false,
            "pending_permissions":[],"created_at":now,"updated_at":now,"started_at":now,"stopped_at":null})
    };
    let row = |registry: Value| {
        let mut v = json!({"conversation_id":c,"availability":"running","pid":registry,
            "process_start":registry,"active_since":null,"capabilities":{},"capability_reasons":{}});
        apply_session_input(&paths, &mut v, None);
        (v["pid"].clone(), v["process_start"].clone())
    };
    crate::record::store(
        &host_dir.join("host.json"),
        &host("running", Some((pid, start))),
    )
    .unwrap();
    for registry in [Value::Null, json!(4242)] {
        assert_eq!(row(registry), (json!(pid), json!(start)));
    }
    crate::record::store(&host_dir.join("host.json"), &host("starting", None)).unwrap();
    assert_eq!(row(json!(4242)), (Value::Null, Value::Null));
    child.kill().unwrap();
    child.wait().unwrap();
}
