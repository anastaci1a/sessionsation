#![allow(
    clippy::disallowed_methods,
    reason = "integration tests are exempt from owned roles (src/guard.rs)"
)]
use serde_json::Value;
use std::{
    process::{Command, Stdio},
    time::Duration,
};

fn binary() -> &'static str {
    env!("CARGO_BIN_EXE_sessionsation")
}
#[test]
fn reserved_launcher_is_honestly_gated_and_does_not_start_daemon() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("state");
    sessionsation::paths::Paths::new(Some(root.clone())).unwrap();
    let out = Command::new(binary())
        .args(["--data-dir"])
        .arg(&root)
        .args(["run", "--", "--dangerously-bypass-approvals-and-sandbox"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("NATIVE_HANDOFF_UNVERIFIED"));
    assert!(!root.join(sessionsation::layout::REGISTRY_DB).exists());
}
#[test]
fn offline_status_is_machine_readable_without_starting_daemon() {
    let tmp = tempfile::tempdir().unwrap();
    sessionsation::paths::Paths::new(Some(tmp.path().join("state"))).unwrap();
    let out = Command::new(binary())
        .arg("--data-dir")
        .arg(tmp.path().join("state"))
        .args(["status", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["schema_version"], 1);
    assert_eq!(v["daemon"]["running"], false);
    assert_eq!(v["capabilities"]["managed_launch"], false);
}
#[test]
fn missing_data_root_fails_closed_and_only_setup_creates_it() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("stale-root");
    for args in [
        &["status", "--json"][..],
        &["api", "state"],
        &["account", "list"],
    ] {
        let out = Command::new(binary())
            .arg("--data-dir")
            .arg(&root)
            .args(args)
            .output()
            .unwrap();
        assert!(!out.status.success());
        let text = String::from_utf8_lossy(&out.stderr);
        assert!(
            text.contains("DATA_ROOT_MISSING") && text.contains("sessionsation setup"),
            "{text}"
        );
        assert!(!root.exists(), "{args:?} must not create a shadow root");
    }
    // Explicit setup creates it (systemd mode writes a unit instead of starting a daemon).
    let out = Command::new(binary())
        .arg("--data-dir")
        .arg(&root)
        .args(["setup", "--systemd"])
        .env("HOME", tmp.path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(root.join("config.json").is_file());
    let unit = std::fs::read_to_string(
        tmp.path()
            .join(".config/systemd/user/sessionsation.service"),
    )
    .unwrap();
    assert!(unit.contains("Description=Sessionsation"));
    let out = Command::new(binary())
        .arg("--data-dir")
        .arg(&root)
        .args(["status", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
}
struct Process(std::process::Child);
impl Drop for Process {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            unsafe {
                libc::kill(self.0.id() as i32, libc::SIGTERM);
            }
        }
        let _ = self.0.wait();
    }
}

#[tokio::test]
async fn enrollment_monitoring_and_duplicate_identity_use_isolated_homes() {
    use serde_json::json;
    use sessionsation::{daemon, paths::Paths};
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let fake = tmp.path().join("fake-codex");
    std::fs::write(&fake, include_str!("support/fake-codex.sh")).unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o700)).unwrap();
    let paths = Paths::new(Some(tmp.path().join("state"))).unwrap();
    let config = sessionsation::config::Config {
        codex_binary: fake.to_str().unwrap().into(),
        ..Default::default()
    };
    sessionsation::store::save_config(&paths, &config).unwrap();
    let mut _server = Process(
        Command::new(binary())
            .arg("--data-dir")
            .arg(&paths.root)
            .args(["daemon", "serve"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if daemon::call(&paths, "status", json!({})).await.is_ok() {
            break;
        }
        assert!(
            _server.0.try_wait().unwrap().is_none(),
            "fixture supervisor exited before readiness"
        );
        assert!(
            std::time::Instant::now() < deadline,
            "fixture supervisor did not become ready"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        daemon::call(
            &paths,
            "account/add",
            json!({"name":"abcdefghijklmnopqrstuvwxyz12345"})
        )
        .await
        .unwrap_err()
        .to_string()
        .contains("ACCOUNT_NAME_TOO_LONG")
    );
    assert!(
        !paths
            .account("abcdefghijklmnopqrstuvwxyz12345")
            .unwrap()
            .exists()
    );
    let login = daemon::call(&paths, "account/add", json!({"name":"first"}))
        .await
        .unwrap();
    assert_eq!(login["login"]["userCode"], "TEST-ONLY");
    assert!(
        daemon::call(&paths, "account/add", json!({"name":"first"}))
            .await
            .unwrap_err()
            .to_string()
            .contains("already exists")
    );
    let mut observed = false;
    for _ in 0..100 {
        let v = daemon::call(&paths, "status", json!({})).await.unwrap();
        if v["accounts"][0]["usage_fresh"] == true {
            assert_eq!(v["accounts"][0]["usage"]["weekly"]["used_percent"], 42.);
            assert!(!v.to_string().contains("test-shared-identity"));
            observed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(observed, "account polling did not populate usage");
    assert!(paths.root.join("accounts/codex/first/auth.json").exists());
    let api = |args: &[&str]| {
        let out = Command::new(binary())
            .arg("--data-dir")
            .arg(&paths.root)
            .arg("api")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["result"].clone()
    };
    let saved = api(&[
        "account",
        "limits",
        "codex:first",
        "--short-used",
        "80",
        "--weekly-used",
        "90",
    ]);
    assert_eq!(saved["saved"], true);
    assert_eq!(saved["limits"]["short_percent"], 80.);
    assert_eq!(
        api(&["account", "limits", "codex:first"])["limits"],
        saved["limits"]
    );
    assert_eq!(
        daemon::call(&paths, "status", json!({})).await.unwrap()["automatic_switch_preferences"],
        json!({})
    );
    daemon::call(
        &paths,
        "account/add",
        json!({"name":"abcdefghijklmnopqrstuvwx"}),
    )
    .await
    .unwrap();
    let mut rejected = false;
    for _ in 0..100 {
        let v = daemon::call(&paths, "status", json!({})).await.unwrap();
        if v["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["name"] == "abcdefghijklmnopqrstuvwx" && a["enabled"] == false)
        {
            rejected = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(
        rejected,
        "duplicate account identity must not create another capacity pool"
    );
    let max_name = "abcdefghijklmnopqrstuvwxyz1234";
    let login = daemon::call(&paths, "account/add", json!({"name":max_name}))
        .await
        .unwrap();
    assert_eq!(login["login"]["userCode"], "TEST-ONLY");
    assert!(paths.account(max_name).unwrap().is_dir());
    assert!(
        daemon::call(&paths, "session/run", json!({}))
            .await
            .unwrap_err()
            .to_string()
            .contains("NATIVE_HANDOFF_UNVERIFIED")
    );
}
#[test]
fn public_account_creation_limit_and_invalid_limits_have_no_owner_side_effects() {
    let tmp = tempfile::tempdir().unwrap();
    for (args, code) in [
        (
            vec![
                "attachment",
                "--session",
                "missing",
                "--expected-generation",
                "old",
            ],
            "SESSION_NOT_FOUND",
        ),
        (
            vec!["account", "add", "codex:abcdefghijklmnopqrstuvwxyz12345"],
            "ACCOUNT_NAME_TOO_LONG",
        ),
        (
            vec![
                "account",
                "limits",
                "codex:old-long-account",
                "--short-used",
                "101",
                "--weekly-used",
                "90",
            ],
            "INVALID_ACCOUNT_LIMIT",
        ),
    ] {
        let out = Command::new(binary())
            .arg("--data-dir")
            .arg(tmp.path())
            .arg("api")
            .args(args)
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains(code));
        assert!(!tmp.path().join(sessionsation::layout::REGISTRY_DB).exists());
    }
}
/// Contract 1.66.3: the supervisor serves before the Codex version probe answers. A
/// `codex --version` that hangs (cold binary, stuck wrapper) once held the cutover's
/// control socket for 9.8 s; its 10 s give-up is real time, never compressed.
#[test]
fn supervisor_serves_while_the_codex_version_probe_hangs() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    let codex = tmp.path().join("slow-codex");
    let marker = tmp.path().join("probed");
    std::fs::write(
        &codex,
        format!("#!/bin/sh\n: > '{}'\nexec sleep 30\n", marker.display()),
    )
    .unwrap();
    std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o755)).unwrap();
    let paths = sessionsation::paths::Paths::new(Some(root.clone())).unwrap();
    let c = sessionsation::config::Config {
        codex_binary: codex.display().to_string(),
        ..Default::default()
    };
    sessionsation::store::save_config(&paths, &c).unwrap();
    let started = std::time::Instant::now();
    let mut server = Process(
        Command::new(binary())
            .arg("--data-dir")
            .arg(&root)
            .args(["daemon", "serve"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let status = || {
        let out = Command::new(binary())
            .arg("--data-dir")
            .arg(&root)
            .args(["status", "--json"])
            .output()
            .unwrap();
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let v = loop {
        let v = status();
        if v["daemon"]["running"] == true {
            break v;
        }
        assert!(server.0.try_wait().unwrap().is_none(), "supervisor exited");
        assert!(
            started.elapsed() < Duration::from_secs(6),
            "supervisor did not serve while `codex --version` hung"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    let ready = started.elapsed();
    assert!(marker.exists(), "the version probe never ran");
    assert!(
        ready < Duration::from_secs(3),
        "supervisor took {ready:?} to serve"
    );
    assert_eq!(v["codex_version"], "unavailable");
    let stopped = Command::new(binary())
        .arg("--data-dir")
        .arg(&root)
        .args(["daemon", "stop"])
        .output()
        .unwrap();
    assert!(stopped.status.success());
    let asked = std::time::Instant::now();
    while server.0.try_wait().unwrap().is_none() {
        assert!(
            asked.elapsed() < Duration::from_secs(2),
            "supervisor did not exit within 2 s of the stop acknowledgement"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}
#[test]
fn daemon_configuration_singleton_and_status_contract() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("state with spaces");
    let paths = sessionsation::paths::Paths::new(Some(root.clone())).unwrap();
    let c = sessionsation::config::Config {
        codex_binary: "/bin/false".into(),
        ..Default::default()
    };
    sessionsation::store::save_config(&paths, &c).unwrap();
    let mut server = Process(
        Command::new(binary())
            .arg("--data-dir")
            .arg(&root)
            .args(["daemon", "serve"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let mut ready = false;
    for _ in 0..100 {
        let out = Command::new(binary())
            .arg("--data-dir")
            .arg(&root)
            .args(["status", "--json"])
            .output()
            .unwrap();
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        if v["daemon"]["running"] == true {
            ready = true;
            assert_eq!(v["capabilities"]["automatic_switching"], false);
            break;
        }
        assert!(server.0.try_wait().unwrap().is_none());
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(ready);
    let second = Command::new(binary())
        .arg("--data-dir")
        .arg(&root)
        .args(["daemon", "serve"])
        .output()
        .unwrap();
    assert!(!second.status.success());
    let changed = Command::new(binary())
        .arg("--data-dir")
        .arg(&root)
        .args(["config", "set", "balance_increment", "7"])
        .output()
        .unwrap();
    assert!(
        changed.status.success(),
        "{}",
        String::from_utf8_lossy(&changed.stderr)
    );
    let invalid = Command::new(binary())
        .arg("--data-dir")
        .arg(&root)
        .args(["config", "set", "weekly_ceiling", "101"])
        .output()
        .unwrap();
    assert!(!invalid.status.success());
    let settings = Command::new(binary())
        .arg("--data-dir")
        .arg(&root)
        .args(["config", "get"])
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&settings.stdout).unwrap();
    assert_eq!(v["balance_increment"], 7.);
    assert_eq!(v["weekly_ceiling"], 90.);
    let stopped = Command::new(binary())
        .arg("--data-dir")
        .arg(&root)
        .args(["daemon", "stop"])
        .output()
        .unwrap();
    assert!(
        stopped.status.success(),
        "{}",
        String::from_utf8_lossy(&stopped.stderr)
    );
    let v: Value = serde_json::from_slice(&stopped.stdout).unwrap();
    assert_eq!(v["stopping"], true);
    for _ in 0..100 {
        if server.0.try_wait().unwrap().is_some() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("daemon failed to exit after acknowledging stop");
}

#[test]
fn public_state_watch_flushes_complete_snapshots_and_stops_independently() {
    use std::io::{BufRead, BufReader};
    let dir = tempfile::tempdir().unwrap();
    let mut watcher = Process(
        Command::new(binary())
            .arg("--data-dir")
            .arg(dir.path())
            .args(["api", "state", "--watch", "--interval", "1"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut reader = BufReader::new(watcher.0.stdout.take().unwrap());
    for _ in 0..2 {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let value: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["api_version"], 1);
        assert_eq!(value["ok"], true);
        assert!(value["result"]["accounts"].is_array());
        assert!(value["result"]["sessions"].is_array());
    }
    drop(watcher);
    assert!(!dir.path().join(sessionsation::layout::REGISTRY_DB).exists());
}

#[test]
fn optional_service_setup_preserves_original_switcher_service() {
    let dir = tempfile::tempdir().unwrap();
    let services = dir.path().join(".config/systemd/user");
    std::fs::create_dir_all(&services).unwrap();
    let original = services.join("codex-switcher.service");
    std::fs::write(&original, "original service").unwrap();
    let result = Command::new(binary())
        .env("HOME", dir.path())
        .arg("--data-dir")
        .arg(dir.path().join("private-state"))
        .args(["setup", "--systemd"])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(original).unwrap(),
        "original service"
    );
    assert!(services.join("sessionsation.service").is_file());
    assert!(!dir.path().join("private-state/registry.db").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn account_delete_is_async_preserves_conversations_and_removes_only_disposable_credentials() {
    use serde_json::json;
    use sessionsation::{catalog, daemon, paths::Paths};
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };
    // Set only to an owned fixture directory to exercise Unraid/FUSE semantics.
    let tmp = if let Some(root) = std::env::var_os("SESSIONSATION_DELETION_TEST_ROOT") {
        fs::create_dir_all(&root).unwrap();
        tempfile::tempdir_in(root).unwrap()
    } else {
        tempfile::tempdir().unwrap()
    };
    let fake = tmp.path().join("fake-codex");
    fs::write(&fake, include_str!("support/fake-codex.sh")).unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o700)).unwrap();
    let paths = Paths::new(Some(tmp.path().join("state"))).unwrap();
    sessionsation::store::save_config(
        &paths,
        &sessionsation::config::Config {
            codex_binary: fake.to_string_lossy().into(),
            ..Default::default()
        },
    )
    .unwrap();
    let mut owner = Process(
        Command::new(binary())
            .arg("--data-dir")
            .arg(&paths.root)
            .args(["daemon", "serve"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let readiness_deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if daemon::call(&paths, "status", json!({})).await.is_ok() {
            break;
        }
        assert!(
            owner.0.try_wait().unwrap().is_none(),
            "disposable account owner exited before readiness"
        );
        assert!(
            std::time::Instant::now() < readiness_deadline,
            "disposable account owner did not become ready"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    daemon::call(&paths, "account/add", json!({"name":"disposable"}))
        .await
        .unwrap();
    let home = paths.account("disposable").unwrap();
    fs::create_dir_all(home.join("sessions")).unwrap();
    fs::create_dir_all(home.join("archived_sessions")).unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    let archived = uuid::Uuid::new_v4().to_string();
    let history = |id: &str| {
        format!(
            "{}\n{}\n",
            json!({"type":"session_meta","payload":{"id":id,"cwd":tmp.path(),"source":"cli"}}),
            json!({"type":"event_msg","payload":{"type":"task_complete"}})
        )
    };
    fs::write(
        home.join(format!("sessions/rollout-{id}.jsonl")),
        history(&id),
    )
    .unwrap();
    fs::write(
        home.join(format!("archived_sessions/rollout-{archived}.jsonl")),
        history(&archived),
    )
    .unwrap();
    fs::write(
        home.join("state_5.sqlite"),
        b"native paginated history fixture",
    )
    .unwrap();
    let saved = catalog::record_launch(&paths, "disposable", &id, "RetainedName", None).unwrap();
    // A preview must not traverse even an unsafe history subtree. No mutation occurs.
    let outside = tmp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    symlink(&outside, home.join("sessions/unsafe")).unwrap();
    let preview = sessionsation::account_deletion::preview(
        &paths,
        sessionsation::provider::ProviderId::Codex,
        "disposable",
    )
    .await
    .unwrap();
    assert_eq!(preview["file_scanning"], false);
    assert_eq!(preview["can_delete"], true);
    fs::remove_file(home.join("sessions/unsafe")).unwrap();
    let run = |args: &[&str]| {
        Command::new(binary())
            .arg("--data-dir")
            .arg(&paths.root)
            .arg("api")
            .args(args)
            .output()
            .unwrap()
    };
    // Even an unhosted process in this home blocks deletion, before owner changes.
    let active = Process(
        Command::new("sleep")
            .arg("30")
            .env("CODEX_HOME", &home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let blocked = uuid::Uuid::new_v4().to_string();
    assert!(
        run(&[
            "account",
            "delete",
            "codex:disposable",
            "--request-id",
            &blocked,
            "--confirm",
            "codex:disposable"
        ])
        .status
        .success()
    );
    for _ in 0..200 {
        if sessionsation::account_deletion::status(&paths, &blocked)
            .unwrap()
            .phase
            == "failed"
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let stopped = sessionsation::account_deletion::status(&paths, &blocked).unwrap();
    assert_eq!(stopped.phase, "failed");
    assert!(stopped.detail.contains("ACCOUNT_HAS_RUNNING_PROCESSES"));
    assert!(home.join("auth.json").exists());
    let account = daemon::call(&paths, "status", json!({})).await.unwrap();
    assert!(account["accounts"][0]["deletion_id"].is_null());
    drop(active);
    // A crashed worker can leave a nonterminal phase. Recovery is explicit and
    // cannot race a still-running worker holding its durable request lock.
    let file = paths
        .root
        .join(sessionsation::layout::ACCOUNT_DELETIONS)
        .join(format!("{blocked}.json"));
    let mut interrupted: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    interrupted["phase"] = json!("checking_active");
    fs::write(&file, serde_json::to_vec(&interrupted).unwrap()).unwrap();
    let guard = sessionsation::paths::lock_file(&file.with_extension("worker.lock")).unwrap();
    fs2::FileExt::lock_exclusive(&guard).unwrap();
    let refused = run(&["recover", &blocked]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("ACCOUNT_DELETION_WORKER_RUNNING"));
    drop(guard);
    assert!(run(&["recover", &blocked]).status.success());
    // The original request remains the only admission; no second delete is sent.
    let request = blocked;
    let started = std::time::Instant::now();
    let out = run(&[
        "account",
        "delete",
        "codex:disposable",
        "--request-id",
        &request,
        "--confirm",
        "codex:disposable",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(
        run(&[
            "account",
            "delete",
            "codex:disposable",
            "--request-id",
            &request,
            "--confirm",
            "codex:disposable"
        ])
        .status
        .success()
    );
    let until = std::time::Instant::now() + Duration::from_secs(15);
    let receipt = loop {
        let r = sessionsation::account_deletion::status(&paths, &request).unwrap();
        if r.phase == "complete" {
            break r;
        }
        assert_ne!(r.phase, "failed", "{}", r.detail);
        assert!(
            std::time::Instant::now() < until,
            "{}: {}",
            r.phase,
            r.detail
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    };
    assert!(!home.exists());
    assert!(!receipt.history_home.join("auth.json").exists());
    assert!(receipt.history_home.join("state_5.sqlite").exists());
    assert_eq!(
        fs::read_to_string(
            receipt
                .history_home
                .join(format!("sessions/rollout-{id}.jsonl"))
        )
        .unwrap(),
        history(&id)
    );
    let owner = daemon::call(&paths, "status", json!({})).await.unwrap();
    assert!(owner["accounts"].as_array().unwrap().is_empty());
    let out = run(&["state"]);
    assert!(out.status.success());
    let state: Value = serde_json::from_slice(&out.stdout).unwrap();
    let sessions = state["result"]["sessions"].as_array().unwrap();
    let kept = sessions.iter().find(|s| s["id"] == saved.id).unwrap();
    assert_eq!(kept["name"], "RetainedName");
    assert_eq!(kept["availability"], "saved");
    assert!(sessions.iter().any(|s| s["conversation_id"] == archived));
    assert!(
        run(&[
            "account",
            "delete",
            "codex:disposable",
            "--request-id",
            &request,
            "--confirm",
            "codex:disposable"
        ])
        .status
        .success()
    );
    assert!(
        !fs::read_to_string(
            paths
                .root
                .join(sessionsation::layout::ACCOUNT_DELETIONS)
                .join(format!("{request}.json"))
        )
        .unwrap()
        .contains("test-shared-identity")
    );
}

fn api_error(root: &std::path::Path, args: &[&str]) -> Value {
    let out = Command::new(binary())
        .arg("--data-dir")
        .arg(root)
        .arg("api")
        .args(args)
        .output()
        .unwrap();
    assert!(!out.status.success(), "unexpectedly succeeded: {args:?}");
    serde_json::from_slice(&out.stderr).unwrap()
}

/// Contract 1.41.0: multi-step mutating operations refuse up front when the data root's filesystem
/// is below `min_free_disk_mb`, before changing anything, and say how much is free and needed.
#[test]
fn mutating_operations_refuse_up_front_without_enough_free_disk() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("state");
    sessionsation::paths::Paths::new(Some(root.clone())).unwrap();
    // An absurd floor: no real filesystem has it free.
    std::fs::write(
        root.join("config.json"),
        serde_json::json!({"min_free_disk_mb": 1_000_000_000_000u64}).to_string(),
    )
    .unwrap();
    let report = Command::new(binary())
        .arg("--data-dir")
        .arg(&root)
        .args(["api", "disk-space"])
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&report.stdout).unwrap();
    assert_eq!(v["result"]["ok"], false, "{v}");
    assert!(v["result"]["free_bytes"].as_u64().unwrap() > 0);
    for (operation, args) in [
        (
            "archive",
            vec![
                "archive",
                "--session",
                "x",
                "--expected-generation",
                "y",
                "--request-id",
                "r",
                "--confirm",
                "c",
            ],
        ),
        (
            "delete",
            vec![
                "delete-session",
                "--session",
                "x",
                "--expected-generation",
                "y",
                "--request-id",
                "r",
                "--confirm",
                "c",
            ],
        ),
        (
            "switch",
            vec![
                "switch",
                "--session",
                "x",
                "--expected-generation",
                "y",
                "--to",
                "codex:b",
            ],
        ),
        (
            "restart",
            vec!["restart", "--session", "x", "--expected-generation", "y"],
        ),
    ] {
        let e = api_error(&root, &args);
        assert_eq!(
            e["error"]["code"], "INSUFFICIENT_DISK_SPACE",
            "{operation}: {e}"
        );
        assert_eq!(e["error"]["operation"], operation);
        assert!(
            e["error"]["free_bytes"].as_u64().unwrap()
                < e["error"]["needed_bytes"].as_u64().unwrap()
        );
        assert_eq!(e["error"]["retryable"], false);
    }
    // Zero turns the check off: the operation then fails for its own reason.
    std::fs::write(root.join("config.json"), r#"{"min_free_disk_mb":0}"#).unwrap();
    let e = api_error(
        &root,
        &[
            "archive",
            "--session",
            "x",
            "--expected-generation",
            "y",
            "--request-id",
            "r",
            "--confirm",
            "c",
        ],
    );
    assert_ne!(e["error"]["code"], "INSUFFICIENT_DISK_SPACE", "{e}");
    // Reads are never blocked.
    std::fs::write(
        root.join("config.json"),
        serde_json::json!({"min_free_disk_mb": 1_000_000_000_000u64}).to_string(),
    )
    .unwrap();
    let ok = Command::new(binary())
        .arg("--data-dir")
        .arg(&root)
        .args(["api", "state", "--cached"])
        .output()
        .unwrap();
    assert!(
        ok.status.success(),
        "{}",
        String::from_utf8_lossy(&ok.stderr)
    );
}

/// Contract 1.67.1: a supervisor autostarted by a client running under `flock` does not keep
/// that client's lock for its own lifetime.
#[test]
fn an_autostarted_supervisor_does_not_hold_the_clients_flock() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("state");
    let paths = sessionsation::paths::Paths::new(Some(root.clone())).unwrap();
    let c = sessionsation::config::Config {
        codex_binary: "/bin/false".into(),
        ..Default::default()
    };
    sessionsation::store::save_config(&paths, &c).unwrap();
    let lock = tmp.path().join("lock");
    let run = |args: &[&str]| {
        Command::new("flock")
            .arg(&lock)
            .arg(binary())
            .arg("--data-dir")
            .arg(&root)
            .args(args)
            .output()
            .unwrap()
    };
    let started = run(&["daemon", "start"]);
    let running = || {
        let out = Command::new(binary())
            .arg("--data-dir")
            .arg(&root)
            .args(["status", "--json"])
            .output()
            .unwrap();
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["daemon"]["running"] == true
    };
    let (running_after, free) = (
        running(),
        Command::new("flock")
            .args(["-n"])
            .arg(&lock)
            .arg("true")
            .status()
            .unwrap()
            .success(),
    );
    let _ = Command::new(binary())
        .arg("--data-dir")
        .arg(&root)
        .args(["daemon", "stop"])
        .output();
    assert!(
        started.status.success(),
        "{}",
        String::from_utf8_lossy(&started.stderr)
    );
    assert!(running_after, "the client did not autostart the supervisor");
    assert!(free, "the supervisor still holds the client's flock");
}

/// Contract 1.75.0 (SR-1): `api state --runs` returns the run table at the result's cut; its
/// filters need `--runs` and at most 256 sessions.
#[test]
fn state_runs_reads_the_run_table_and_refuses_filters_without_it() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("state");
    sessionsation::paths::Paths::new(Some(root.clone())).unwrap();
    for args in [
        &["state", "--session", "s1"][..],
        &["state", "--since", "1"],
    ] {
        let e = api_error(&root, args);
        assert_eq!(e["error"]["code"], "INVALID_ARGUMENT", "{e}");
    }
    let mut many = vec!["state", "--runs"];
    many.extend(std::iter::repeat_n(["--session", "s"], 257).flatten());
    assert_eq!(api_error(&root, &many)["error"]["code"], "INVALID_ARGUMENT");
    let out = Command::new(binary())
        .arg("--data-dir")
        .arg(&root)
        .args(["api", "state", "--runs", "--session", "s1"])
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let runs = &v["result"]["runs"];
    assert_eq!(runs["cut"], v["result"]["cut"], "{v}");
    assert_eq!(runs["completeness"][0]["session_id"], "s1");
    assert!(v["result"].get("runs_open").is_none());
}
