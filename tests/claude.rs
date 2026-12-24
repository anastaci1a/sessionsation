//! Claude provider integration with a metadata-only fake (`support/fake-claude.sh`).
//! Disposable homes only; no provider network, credentials or model requests.
#![allow(
    clippy::disallowed_methods,
    reason = "integration tests are exempt from owned roles (src/guard.rs)"
)]
use serde_json::{Value, json};
use sessionsation::{daemon, paths::Paths};
use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    time::{Duration, Instant},
};

fn binary() -> &'static str {
    env!("CARGO_BIN_EXE_sessionsation")
}
struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            unsafe {
                libc::kill(self.0.id() as i32, libc::SIGKILL);
            }
        }
        let _ = self.0.wait();
    }
}
struct Fixture {
    _tmp: tempfile::TempDir,
    paths: Paths,
    project: PathBuf,
    _daemon: Process,
}
impl Fixture {
    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(binary());
        c.arg("--data-dir")
            .arg(&self.paths.root)
            .args(args)
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .env_remove("HERDR_ENV")
            .env_remove("CLAUDE_CONFIG_DIR")
            .stdin(Stdio::null());
        c
    }
    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }
    fn api(&self, args: &[&str]) -> Value {
        let mut all = vec!["api"];
        all.extend_from_slice(args);
        let out = self.run(&all);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["result"].clone()
    }
    fn api_error(&self, args: &[&str]) -> String {
        let mut all = vec!["api"];
        all.extend_from_slice(args);
        let out = self.run(&all);
        assert!(!out.status.success(), "{args:?} unexpectedly succeeded");
        String::from_utf8_lossy(&out.stderr).into_owned()
    }
    fn claude_sessions(&self) -> Vec<Value> {
        self.api(&["state"])["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| s["provider"] == "claude")
            .cloned()
            .collect()
    }
    fn session(&self, id: &str) -> Value {
        self.claude_sessions()
            .into_iter()
            .find(|s| s["id"] == id)
            .unwrap()
    }
    fn home(&self, name: &str) -> PathBuf {
        self.paths.root.join("accounts/claude").join(name)
    }
}
fn wait_for(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}
fn kill(mut child: Child) {
    unsafe {
        libc::kill(child.id() as i32, libc::SIGKILL);
    }
    child.wait().unwrap();
}

async fn fixture() -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let install = |name: &str, body: &str| {
        let path = tmp.path().join(name);
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        path
    };
    let claude = install("fake-claude", include_str!("support/fake-claude.sh"));
    let codex = install("fake-codex", include_str!("support/fake-codex.sh"));
    let paths = Paths::new(Some(tmp.path().join("state"))).unwrap();
    let config = sessionsation::config::Config {
        codex_binary: codex.to_str().unwrap().into(),
        claude_binary: claude.to_str().unwrap().into(),
        ..Default::default()
    };
    sessionsation::store::save_config(&paths, &config).unwrap();
    let daemon = Process(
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
    let deadline = Instant::now() + Duration::from_secs(10);
    while daemon::call(&paths, "status", json!({})).await.is_err() {
        assert!(
            Instant::now() < deadline,
            "fixture supervisor did not start"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let project = tmp.path().join("project");
    std::fs::create_dir(&project).unwrap();
    let project = std::fs::canonicalize(project).unwrap();
    Fixture {
        _tmp: tmp,
        paths,
        project,
        _daemon: daemon,
    }
}
fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enrollment_requires_a_platform_and_names_are_unique_per_provider() {
    let f = fixture().await;
    // --platform is required and invalid values list the choices; no Codex default.
    let missing = f.run(&["account", "add", "work"]);
    assert_eq!(missing.status.code(), Some(2));
    let text = String::from_utf8_lossy(&missing.stderr);
    assert!(
        text.contains("--platform") && text.contains("codex|claude|gemini"),
        "{text}"
    );
    let invalid = f.run(&["account", "add", "--platform", "gpt", "work"]);
    assert_eq!(invalid.status.code(), Some(2));
    let text = String::from_utf8_lossy(&invalid.stderr);
    assert!(
        text.contains("codex") && text.contains("claude") && text.contains("gemini"),
        "{text}"
    );
    assert!(!f.paths.root.join("accounts/codex/work").exists());

    let add = f.run(&["account", "add", "--platform", "claude", "personal"]);
    assert!(
        add.status.success(),
        "{}",
        String::from_utf8_lossy(&add.stderr)
    );
    let home = f.home("personal");
    assert_eq!(
        std::fs::metadata(&home).unwrap().permissions().mode() & 0o777,
        0o700
    );
    let add = f.run(&["account", "add", "--platform", "codex", "work"]);
    assert!(
        add.status.success(),
        "{}",
        String::from_utf8_lossy(&add.stderr)
    );
    // Names are unique per provider: another provider may reuse a name, the
    // same provider may not, and the error names the existing owner.
    let other = f.run(&["account", "add", "--platform", "codex", "personal"]);
    assert!(
        other.status.success(),
        "{}",
        String::from_utf8_lossy(&other.stderr)
    );
    assert!(f.paths.root.join("accounts/codex/personal").exists());
    let clash = f.run(&["account", "add", "--platform", "codex", "personal"]);
    let text = String::from_utf8_lossy(&clash.stderr);
    assert!(!clash.status.success());
    assert!(
        text.contains("ACCOUNT_NAME_EXISTS") && text.contains("codex:personal"),
        "{text}"
    );
    let text = f.api_error(&["account", "add", "codex:work"]);
    assert!(text.contains("ACCOUNT_NAME_EXISTS"), "{text}");
    // API ids must be qualified and must match the enrolled provider.
    assert!(
        f.api_error(&["account", "add", "other"])
            .contains("ACCOUNT_PROVIDER_REQUIRED")
    );
    let text = f.api_error(&["account", "disable", "claude:work"]);
    assert!(
        text.contains("ACCOUNT_PROVIDER_MISMATCH") && text.contains("codex:work"),
        "{text}"
    );
    let preview = f.api(&["account", "remove", "claude:personal"]);
    assert_eq!(preview["account_id"], "claude:personal");
    assert!(
        f.api_error(&["account", "remove", "gemini:personal"])
            .contains("ACCOUNT_PROVIDER_MISMATCH")
    );
    assert!(
        f.api_error(&["account", "add", "codex:x", "--config-dir", "/tmp"])
            .contains("INVALID_ARGUMENT")
    );

    // Adoption validates the directory and never copies it.
    let relative = f.run(&[
        "account",
        "add",
        "--platform",
        "claude",
        "--config-dir",
        "relative",
        "a1",
    ]);
    assert!(String::from_utf8_lossy(&relative.stderr).contains("INVALID_CONFIG_DIR"));
    let inside = f.paths.root.join("accounts/codex/work");
    let nested = f.run(&[
        "account",
        "add",
        "--platform",
        "claude",
        "--config-dir",
        inside.to_str().unwrap(),
        "a2",
    ]);
    assert!(String::from_utf8_lossy(&nested.stderr).contains("INVALID_CONFIG_DIR"));
    let shared = f.run(&[
        "account",
        "add",
        "--platform",
        "claude",
        "--config-dir",
        home.to_str().unwrap(),
        "a3",
    ]);
    assert!(!shared.status.success());
    let adopted = f._tmp.path().join("existing-claude");
    std::fs::create_dir(&adopted).unwrap();
    std::fs::write(adopted.join("marker"), b"kept").unwrap();
    let adopt = f.run(&[
        "account",
        "add",
        "--platform",
        "claude",
        "--config-dir",
        adopted.to_str().unwrap(),
        "adopted",
    ]);
    assert!(
        adopt.status.success(),
        "{}",
        String::from_utf8_lossy(&adopt.stderr)
    );
    assert!(!f.home("adopted").exists(), "adopted homes are not copied");
    assert_eq!(read(&adopted.join("marker")), "kept");
    let reuse = f.run(&[
        "account",
        "add",
        "--platform",
        "claude",
        "--config-dir",
        adopted.to_str().unwrap(),
        "again",
    ]);
    assert!(String::from_utf8_lossy(&reuse.stderr).contains("CONFIG_DIR_IN_USE"));

    // Unified listing with provider, filter and qualified ids.
    let all = f.api(&["account", "list"]);
    let ids: Vec<_> = all
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].as_str().unwrap().to_owned())
        .collect();
    assert!(
        ids.contains(&"claude:personal".into())
            && ids.contains(&"codex:work".into())
            && ids.contains(&"claude:adopted".into()),
        "{ids:?}"
    );
    let claude_only = f.api(&["account", "list", "--platform", "claude"]);
    assert!(
        claude_only
            .as_array()
            .unwrap()
            .iter()
            .all(|a| a["provider"] == "claude")
    );
    let adopted_row = claude_only
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "adopted")
        .unwrap()
        .clone();
    assert_eq!(
        adopted_row["config_home"],
        json!(std::fs::canonicalize(&adopted).unwrap())
    );
    let table = f.run(&["account", "list"]);
    let table = String::from_utf8_lossy(&table.stdout);
    assert!(
        table.contains("PROVIDER") && table.contains("claude") && table.contains("codex"),
        "{table}"
    );
    assert!(
        !all.to_string().contains("example.invalid"),
        "auth identity must not be exposed"
    );

    // Interactive login runs the official subscription login with the account env.
    let login = f.run(&["account", "login", "claude:adopted"]);
    assert!(
        login.status.success(),
        "{}",
        String::from_utf8_lossy(&login.stderr)
    );
    assert_eq!(
        read(&adopted.join("fake-login-args")).trim(),
        "auth login --claudeai"
    );
    let plan = f.api(&["account", "login", "claude:adopted"]);
    assert_eq!(plan["login"]["action"], "exec");
    assert!(
        plan["login"]["argv"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a == "claude:adopted")
    );
    let caps = f.api(&["capabilities"]);
    let claude = caps["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "claude")
        .unwrap()
        .clone();
    assert_eq!(claude["implemented"], true);
    // Revision 16: supported per session (hosted, or live with live steering enabled).
    assert_eq!(claude["operations"]["submit"]["supported"], true);
    assert_eq!(claude["input_delivery"]["hosted"]["implicit_bypass"], false);
    assert_eq!(caps["providers"][0]["steer"], true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_sessions_launch_track_live_identity_rename_and_resume() {
    let f = fixture().await;
    assert!(
        f.run(&["account", "add", "--platform", "claude", "personal"])
            .status
            .success()
    );
    let home = f.home("personal");
    wait_for("auth status poll", || {
        f.api(&["account", "list"])[0]["auth_required"] == false
    });
    let launcher = f.api(&["launcher", "new", "--account", "claude:personal"]);
    let argv: Vec<_> = launcher["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect();
    assert!(
        argv.ends_with(&["run".into(), "--account".into(), "claude:personal".into()]),
        "{argv:?}"
    );

    // Wrong auth modes are refused before any session is recorded.
    for (mode, code) in [
        ("api_key", "WRONG_AUTH_MODE"),
        ("bedrock", "WRONG_AUTH_MODE"),
        ("logged_out", "AUTH_REQUIRED"),
    ] {
        std::fs::write(home.join("fake-auth-mode"), mode).unwrap();
        let out = f
            .command(&["run", "--account", "claude:personal"])
            .current_dir(&f.project)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && text.contains(code),
            "{mode}: {text}"
        );
        assert!(!text.contains("example.invalid"));
    }
    assert!(f.claude_sessions().is_empty());
    std::fs::remove_file(home.join("fake-auth-mode")).unwrap();

    // Revision 20: a yolo start pre-accepts Claude's folder trust in .claude.json.
    std::fs::write(home.join(".claude.json"), "{\"numStartups\": 3}").unwrap();
    // New launch: ambient API credentials are stripped; native id is recorded first.
    let child = f
        .command(&["run", "--account", "personal"])
        .current_dir(&f.project)
        .env("ANTHROPIC_API_KEY", "sk-test-must-not-reach-claude")
        .env("ANTHROPIC_BASE_URL", "https://example.invalid")
        .spawn()
        .unwrap();
    wait_for("fake claude launch", || {
        home.join("fake-launch-new").exists()
            && std::fs::read_dir(home.join("sessions")).is_ok_and(|d| d.count() >= 2)
    });
    let config: Value =
        serde_json::from_slice(&std::fs::read(home.join(".claude.json")).unwrap()).unwrap();
    let trusted = std::fs::canonicalize(&f.project).unwrap();
    assert_eq!(config["numStartups"], 3, "{config}");
    assert_eq!(
        config["projects"][trusted.to_str().unwrap()]["hasTrustDialogAccepted"],
        true,
        "{config}"
    );
    let launch = read(&home.join("fake-launch-new"));
    assert!(
        launch.contains("api_key=\n") && launch.contains("base_url=\n"),
        "{launch}"
    );
    // Launch permissions default to yolo: bypass flag plus the root sandbox opt-in.
    assert!(
        launch.contains("bypass=1\n") && launch.contains("is_sandbox=1\n"),
        "{launch}"
    );
    assert!(launch.contains("autoupdater=1"), "{launch}");
    assert!(
        launch.contains(&format!("config_dir={}", home.display())),
        "{launch}"
    );
    assert!(
        launch.contains(&format!("cwd={}", f.project.display())),
        "{launch}"
    );
    let native = launch
        .lines()
        .find_map(|l| l.strip_prefix("session="))
        .unwrap()
        .to_owned();
    uuid::Uuid::parse_str(&native).unwrap();
    let sessions = f.claude_sessions();
    assert_eq!(
        sessions.len(),
        1,
        "launch and transcript discovery are one session"
    );
    let s = &sessions[0];
    assert_eq!(s["conversation_id"], native);
    assert_eq!(s["conversation_id_source"], "native");
    assert_eq!(s["account_id"], "claude:personal");
    assert_eq!(s["availability"], "running");
    assert_eq!(s["native_status"], "busy");
    assert_eq!(s["native_name"], s["name"]);
    assert_eq!(s["pid"], child.id());
    // Contract 1.71.3: tool commands run under the native process; no env binding.
    assert_eq!(
        s["caller_binding"],
        json!({"process":{"pid":child.id(),"process_start":s["process_start"]},"env":null})
    );
    assert!(s["process_start"].as_u64().is_some());
    assert_eq!(s["caller_binding_reason"], Value::Null);
    assert_eq!(s["directory"], json!(f.project));
    assert_eq!(s["capabilities"]["resume"], false);
    assert_eq!(s["capabilities"]["submit"], false);
    assert!(
        s["capability_reasons"]["steer"]
            .as_str()
            .unwrap()
            .starts_with("LIVE_STEERING_DISABLED")
    );
    assert!(
        s["capability_reasons"]["switch_account"]
            .as_str()
            .unwrap()
            .starts_with("SESSION_PANE_UNKNOWN")
    );
    assert!(
        !f.api(&["state"])
            .to_string()
            .contains("fixture prompt text"),
        "transcript text must never surface"
    );
    let id = s["id"].as_str().unwrap().to_owned();
    let details = f.api(&[
        "session",
        "--session",
        &id,
        "--expected-generation",
        s["generation"].as_str().unwrap(),
    ]);
    assert_eq!(details["provider"], "claude");
    assert_eq!(details["availability"], "running");

    // Live sessions are not resumed again.
    let generation = s["generation"].as_str().unwrap().to_owned();
    let out = f.run(&["resume", &id, "--expected-generation", &generation]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("SESSION_ALREADY_RUNNING"));
    assert!(
        f.api_error(&[
            "launcher",
            "resume",
            "--session",
            &id,
            "--expected-generation",
            &generation
        ])
        .contains("SESSION_ALREADY_RUNNING")
    );
    // Contract 1.59.0: a verified live process can be stopped (see the stop_* tests).
    assert_eq!(f.session(&id)["capabilities"]["stop"], true);
    kill(child);

    // Exited process with a leftover registry entry: stopped, not live.
    let s = f.session(&id);
    assert_eq!(s["availability"], "stopped");
    assert_eq!(s["caller_binding"], Value::Null);
    assert_eq!(s["caller_binding_reason"], "NOT_RUNNING");
    assert_eq!(s["capabilities"]["resume"], true);
    // Without a usable saved directory, resume is declared unavailable up front.
    let away = f.project.with_extension("away");
    std::fs::rename(&f.project, &away).unwrap();
    let gone = f.session(&id);
    std::fs::rename(&away, &f.project).unwrap();
    assert_eq!(gone["capabilities"]["resume"], false);
    assert_eq!(
        gone["capability_reasons"]["resume"],
        "SAVED_DIRECTORY_UNAVAILABLE"
    );
    assert!(s["pid"].is_null());

    // Catalog rename: identity unchanged, label persisted, generation checked.
    let generation = s["generation"].as_str().unwrap().to_owned();
    let renamed = f.api(&[
        "rename",
        "--session",
        &id,
        "--expected-generation",
        &generation,
        "--name",
        "relabeled",
    ]);
    assert_eq!(renamed["name"], "relabeled");
    assert_eq!(
        renamed["name_source"], "catalog",
        "detached sessions keep the catalog label"
    );
    assert_eq!(renamed["native_rename"]["supported"], false);
    assert!(
        f.api_error(&[
            "rename",
            "--session",
            &id,
            "--expected-generation",
            &generation,
            "--name",
            "again"
        ])
        .contains("STALE_TARGET")
    );
    let s = f.session(&id);
    assert_eq!(s["name"], "relabeled");
    assert_eq!(s["conversation_id"], native);
    assert_eq!(s["account_id"], "claude:personal");
    let catalog = read(
        &f.paths
            .root
            .join(sessionsation::layout::SESSION_CATALOG)
            .join("catalog.json"),
    );
    assert!(
        catalog.contains("relabeled"),
        "rename persists in the catalog file"
    );

    // Launcher plan resumes in the recorded directory; exec resumes with the canonical
    // `<space>:<name>` as Claude's own title.
    let scoped = f.api(&[
        "session",
        "set-space",
        "--session",
        &id,
        "--expected-generation",
        s["generation"].as_str().unwrap(),
        "--space",
        "Main",
    ]);
    assert_eq!(scoped["canonical"], "Main:relabeled");
    let generation = scoped["generation"].as_str().unwrap().to_owned();
    let plan = f.api(&[
        "launcher",
        "resume",
        "--session",
        &id,
        "--expected-generation",
        &generation,
    ]);
    assert_eq!(plan["cwd"], json!(f.project));
    // An explicit `--permissions default` resume starts Claude without bypass.
    // ... and leaves folder trust alone.
    std::fs::write(home.join(".claude.json"), "{\"numStartups\": 4}").unwrap();
    let child = f
        .command(&[
            "resume",
            &id,
            "--expected-generation",
            &generation,
            "--permissions",
            "default",
        ])
        .current_dir("/")
        .spawn()
        .unwrap();
    wait_for("fake claude resume", || {
        home.join("fake-launch-resume").exists()
    });
    let resume = read(&home.join("fake-launch-resume"));
    assert!(resume.contains(&format!("session={native}")), "{resume}");
    assert!(
        resume.contains("bypass=\n") && resume.contains("is_sandbox=\n"),
        "{resume}"
    );
    assert!(resume.contains("name=Main:relabeled\n"), "{resume}");
    assert_eq!(
        std::fs::read_to_string(home.join(".claude.json")).unwrap(),
        "{\"numStartups\": 4}"
    );
    assert!(
        resume.contains(&format!("cwd={}", f.project.display())),
        "{resume}"
    );
    wait_for("resumed session live", || {
        f.session(&id)["availability"] == "running"
    });
    kill(child);

    // Missing transcript: stale, and resume refuses.
    let transcript = std::fs::read_dir(home.join("projects"))
        .unwrap()
        .flatten()
        .map(|d| d.path().join(format!("{native}.jsonl")))
        .find(|p| p.exists())
        .unwrap();
    std::fs::remove_file(transcript).unwrap();
    let s = f.session(&id);
    assert_eq!(s["availability"], "stale");
    let out = f.run(&[
        "resume",
        &id,
        "--expected-generation",
        s["generation"].as_str().unwrap(),
    ]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("SESSION_STALE"));
    assert_eq!(f.session(&id)["name"], "relabeled");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn statusline_usage_is_recorded_chained_and_projected_without_zero_fill() {
    let f = fixture().await;
    assert!(
        f.run(&["account", "add", "--platform", "claude", "personal"])
            .status
            .success()
    );
    let home = f.home("personal");
    let account = |f: &Fixture| f.api(&["account", "list", "--platform", "claude"])[0].clone();
    let before = account(&f);
    assert_eq!(before["usage_fresh"], false);
    assert_eq!(before["usage_state"], "missing");
    assert!(before["usage"]["short"].is_null() && before["usage"]["weekly"].is_null());
    std::fs::write(
        home.join("settings.json"),
        json!({"statusLine":{"type":"command","command":"cat >/dev/null; printf chained-line"}})
            .to_string(),
    )
    .unwrap();
    let now = daemon::now();
    let hook = |input: Value, record_only: bool| {
        let mut args = vec!["provider-hook", "claude-statusline"];
        if record_only {
            args.push("--record-only");
        }
        let mut child = Command::new(binary())
            .args(&args)
            .env("CLAUDE_CONFIG_DIR", &home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::Write;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.to_string().as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    };
    let out = hook(
        json!({"session_id":"s","version":"2.1.312","rate_limits":{"five_hour":{"used_percentage":12.5,"resets_at":now+3600},"seven_day":{"used_percentage":40,"resets_at":now+86400}}}),
        false,
    );
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "chained-line");
    let a = account(&f);
    assert_eq!(a["usage_fresh"], true);
    assert_eq!(a["usage"]["short"]["used_percent"], 12.5);
    assert_eq!(a["usage"]["short"]["duration_minutes"], 300);
    assert_eq!(a["usage"]["weekly"]["duration_minutes"], 10080);
    assert_eq!(a["usage"]["source"], "claude-code-statusline");
    let out = hook(
        json!({"rate_limits":{"seven_day":{"used_percentage":41,"resets_at":now+86400}}}),
        true,
    );
    assert!(out.stdout.is_empty(), "--record-only does not chain");
    let a = account(&f);
    // The payload lacked five_hour: the recorded window is carried to its own reset,
    // with its own observed_at (never zero-filled).
    assert_eq!(a["usage_state"], "fresh");
    assert_eq!(a["usage"]["short"]["used_percent"], 12.5);
    assert!(a["usage"]["short"]["observed_at"].as_i64().is_some());
    assert_eq!(a["usage"]["weekly"]["used_percent"], 41.0);
    // `api usage` reads the same projection with ages and the source.
    let u = f.api(&["usage", "--account", "claude:personal"]);
    let row = &u["accounts"][0];
    assert_eq!(row["account"], "claude:personal");
    assert_eq!(row["source"], "claude-code-statusline");
    assert!(row["age_seconds"].as_i64().is_some());
    assert_eq!(row["short"]["used_percent"], 12.5);
    assert!(row["short"]["age_seconds"].as_i64().unwrap() >= 0);
    assert!(row["weekly"]["age_seconds"].as_i64().is_some());
    // Broken input never fails the statusline.
    let mut child = Command::new(binary())
        .args(["provider-hook", "claude-statusline"])
        .env("CLAUDE_CONFIG_DIR", &home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write;
    child.stdin.take().unwrap().write_all(b"not json").unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "chained-line");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn managed_home_prepopulated_by_an_operator_is_registered_without_clobbering() {
    let f = fixture().await;
    let prepare = |name: &str, mode: u32| {
        let home = f.home(name);
        std::fs::create_dir_all(home.join("projects")).unwrap();
        std::fs::write(home.join("settings.json"), b"{\"theme\":\"kept\"}").unwrap();
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(mode)).unwrap();
        home
    };
    let migrated = prepare("migrated", 0o700);
    let out = f.run(&["account", "add", "--platform", "claude", "migrated"]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        text.contains("registered existing") && text.contains("Auth: logged in"),
        "{text}"
    );
    assert!(!text.contains("example.invalid"));
    assert_eq!(
        read(&migrated.join("settings.json")),
        "{\"theme\":\"kept\"}"
    );
    assert!(migrated.join("projects").is_dir());
    let row = f.api(&["account", "list", "--platform", "claude"])[0].clone();
    assert_eq!(row["id"], "claude:migrated");
    assert!(
        row["config_home"].is_null(),
        "managed layout, not an adoption"
    );
    assert_eq!(row["auth_required"], false);

    // A home that is not private is refused and left exactly as it was.
    let loose = prepare("loose", 0o755);
    let out = f.run(&["account", "add", "--platform", "claude", "loose"]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("UNSAFE_ACCOUNT_HOME"));
    assert_eq!(
        std::fs::metadata(&loose).unwrap().permissions().mode() & 0o777,
        0o755
    );
    assert_eq!(read(&loose.join("settings.json")), "{\"theme\":\"kept\"}");
    assert_eq!(f.api(&["account", "list"]).as_array().unwrap().len(), 1);

    // The API reports the existing home's auth state (logged out here).
    let pending = prepare("pending", 0o700);
    std::fs::write(pending.join("fake-auth-mode"), "logged_out").unwrap();
    let added = f.api(&["account", "add", "claude:pending"]);
    assert_eq!(added["existing_home"], true);
    assert_eq!(added["auth"]["problem"], "AUTH_REQUIRED");
    assert_eq!(added["login"]["action"], "exec");
    assert_eq!(read(&pending.join("settings.json")), "{\"theme\":\"kept\"}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn adopted_home_switches_to_the_managed_home_only_when_every_precondition_holds() {
    let f = fixture().await;
    let adopted = f._tmp.path().join("adopted");
    std::fs::create_dir(&adopted).unwrap();
    std::fs::write(adopted.join("settings.json"), b"{\"theme\":\"kept\"}").unwrap();
    let add = f.run(&[
        "account",
        "add",
        "--platform",
        "claude",
        "--config-dir",
        adopted.to_str().unwrap(),
        "moved",
    ]);
    assert!(
        add.status.success(),
        "{}",
        String::from_utf8_lossy(&add.stderr)
    );
    let row = || f.api(&["account", "list", "--platform", "claude"])[0].clone();
    assert!(!row()["config_home"].is_null());
    let events = || -> Vec<String> {
        let db = rusqlite::Connection::open(f.paths.root.join(sessionsation::layout::REGISTRY_DB))
            .unwrap();
        db.prepare("SELECT entity FROM events WHERE kind='account.claude_home_relocated'")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };

    // A codex account is refused with the provider error.
    let add = f.run(&["account", "add", "--platform", "codex", "cx"]);
    assert!(
        add.status.success(),
        "{}",
        String::from_utf8_lossy(&add.stderr)
    );
    let codex = f.api_error(&["account", "managed-home", "codex:cx"]);
    assert!(codex.contains("UNSUPPORTED_PROVIDER_OPERATION"), "{codex}");
    let mismatch = f.api_error(&["account", "managed-home", "codex:moved"]);
    assert!(mismatch.contains("ACCOUNT_PROVIDER_MISMATCH"), "{mismatch}");

    // Missing managed dir.
    let managed = f.home("moved");
    let err = f.api_error(&["account", "managed-home", "claude:moved"]);
    assert!(err.contains("ACCOUNT_HOME_UNAVAILABLE"), "{err}");
    assert!(!managed.exists(), "never created");

    // Unsafe managed dir (group-readable), left unchanged.
    std::fs::create_dir_all(&managed).unwrap();
    std::fs::set_permissions(&managed, std::fs::Permissions::from_mode(0o755)).unwrap();
    let err = f.api_error(&["account", "managed-home", "claude:moved"]);
    assert!(err.contains("UNSAFE_ACCOUNT_HOME"), "{err}");
    assert_eq!(
        std::fs::metadata(&managed).unwrap().permissions().mode() & 0o777,
        0o755
    );
    std::fs::set_permissions(&managed, std::fs::Permissions::from_mode(0o700)).unwrap();

    // A symlinked managed dir is refused.
    let real = f._tmp.path().join("real");
    std::fs::create_dir(&real).unwrap();
    std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::remove_dir(&managed).unwrap();
    std::os::unix::fs::symlink(&real, &managed).unwrap();
    let err = f.api_error(&["account", "managed-home", "claude:moved"]);
    assert!(err.contains("UNSAFE_ACCOUNT_HOME"), "{err}");
    std::fs::remove_file(&managed).unwrap();
    std::fs::create_dir(&managed).unwrap();
    std::fs::set_permissions(&managed, std::fs::Permissions::from_mode(0o700)).unwrap();

    // Logged-out managed home, then another identity.
    std::fs::write(managed.join("fake-auth-mode"), "logged_out").unwrap();
    let err = f.api_error(&["account", "managed-home", "claude:moved"]);
    assert!(err.contains("AUTH_REQUIRED"), "{err}");
    std::fs::write(managed.join("fake-auth-mode"), "api_key").unwrap();
    let err = f.api_error(&["account", "managed-home", "claude:moved"]);
    assert!(err.contains("WRONG_AUTH_MODE"), "{err}");
    std::fs::write(managed.join("fake-auth-mode"), "subscription").unwrap();
    std::fs::write(managed.join("fake-identity"), "someone-else").unwrap();
    let err = f.api_error(&["account", "managed-home", "claude:moved"]);
    assert!(err.contains("AUTH_IDENTITY_MISMATCH"), "{err}");
    assert!(!err.contains("example.invalid") && !err.contains("someone-else"));
    // A non-Claude process that merely inherited CLAUDE_CONFIG_DIR (e.g. a provider
    // server started from a Claude shell) does not trip the in-use check: the switch
    // proceeds to (and is refused by) the identity check instead.
    let bystander = Command::new("sleep")
        .arg("60")
        .env("CLAUDE_CONFIG_DIR", &managed)
        .spawn()
        .unwrap();
    let err = f.api_error(&["account", "managed-home", "claude:moved"]);
    kill(bystander);
    assert!(err.contains("AUTH_IDENTITY_MISMATCH"), "{err}");
    std::fs::remove_file(managed.join("fake-identity")).unwrap();

    // ...but a process started as the configured Claude command does.
    let holder = Command::new("bash")
        .arg("-c")
        .arg("exec -a \"$0\" sleep 60")
        .arg(f._tmp.path().join("fake-claude"))
        .env("CLAUDE_CONFIG_DIR", &managed)
        .spawn()
        .unwrap();
    let holder_cmdline = format!("/proc/{}/cmdline", holder.id());
    let fake_path = f._tmp.path().join("fake-claude");
    wait_for("holder exec as the Claude command", || {
        std::fs::read(&holder_cmdline).is_ok_and(|c| {
            c.split(|b| *b == 0).next() == Some(fake_path.as_os_str().as_encoded_bytes())
        })
    });
    let err = f.api_error(&["account", "managed-home", "claude:moved"]);
    kill(holder);
    assert!(err.contains("ACCOUNT_IN_USE"), "{err}");
    // So does a verified live Claude session on the adopted home.
    let fake = f._tmp.path().join("fake-claude");
    let live = Command::new(&fake)
        .args(["--session-id", "5b0f4b9e-6f1b-4c36-9d0a-1b6f3a1d2c11"])
        .env("CLAUDE_CONFIG_DIR", &adopted)
        .current_dir(&f.project)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    wait_for("live registry entry", || {
        std::fs::read_dir(adopted.join("sessions")).is_ok_and(|d| {
            d.flatten()
                .any(|e| e.file_name().to_string_lossy().ends_with(".json"))
        })
    });
    let err = f.api_error(&["account", "managed-home", "claude:moved"]);
    kill(live);
    // The fake's orphaned `sleep 1` child still carries the environment until it
    // exits; wait for that rather than a fixed delay (slow under load).
    wait_for("orphaned child to release the adopted home", || {
        !std::fs::read_dir("/proc").unwrap().flatten().any(|e| {
            std::fs::read(e.path().join("environ")).is_ok_and(|env| {
                let mut want = b"CLAUDE_CONFIG_DIR=".to_vec();
                want.extend_from_slice(adopted.as_os_str().as_encoded_bytes());
                env.split(|b| *b == 0).any(|v| v == want.as_slice())
            })
        })
    });
    assert!(err.contains("ACCOUNT_IN_USE"), "{err}");
    assert!(events().is_empty());
    assert!(
        !row()["config_home"].is_null(),
        "nothing changed on refusal"
    );

    // Success through the human CLI; id, name and catalog are unchanged.
    let sessions_before = f.claude_sessions();
    let out = f.run(&["account", "managed-home", "moved"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("\"relocated\": true") && !text.contains("example.invalid"),
        "{text}"
    );
    let r = row();
    assert_eq!(r["id"], "claude:moved");
    assert!(r["config_home"].is_null());
    assert_eq!(f.claude_sessions().len(), sessions_before.len());
    assert_eq!(events(), vec!["moved".to_owned()]);
    assert_eq!(read(&adopted.join("settings.json")), "{\"theme\":\"kept\"}");

    // Idempotent via the API: no second event.
    let again = f.api(&["account", "managed-home", "claude:moved"]);
    assert_eq!(again["already_managed"], true);
    assert_eq!(again["note"], "ALREADY_MANAGED");
    assert_eq!(events().len(), 1);
}

// ------------------------------------------------- lifecycle, login, headless

fn now() -> i64 {
    daemon::now()
}
impl Fixture {
    fn add_logged_in(&self, name: &str) {
        let out = self.run(&["account", "add", "--platform", "claude", name]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let id = format!("claude:{name}");
        wait_for("auth status poll", || {
            self.api(&["account", "list"])
                .as_array()
                .unwrap()
                .iter()
                .any(|a| a["id"] == id.as_str() && a["auth_required"] == false)
        });
    }
    /// A stopped session discovered from a transcript in the account home.
    fn stopped_session(&self, account: &str) -> (String, String) {
        let native = uuid::Uuid::new_v4().to_string();
        let slug = self.project.to_string_lossy().replace('/', "-");
        let dir = self.home(account).join("projects").join(slug);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(format!("{native}.jsonl")),
            format!(
                "{}\n",
                json!({"type":"user","sessionId":native,"cwd":self.project,"timestamp":"2026-01-01T00:00:00Z"})
            ),
        )
        .unwrap();
        let s = self
            .claude_sessions()
            .into_iter()
            .find(|s| s["conversation_id"] == native.as_str())
            .unwrap();
        assert_eq!(s["availability"], "stopped");
        (s["id"].as_str().unwrap().to_owned(), native)
    }
    fn send(&self, body: &Value) -> Output {
        let mut child = self
            .command(&["api", "send"])
            .env("ANTHROPIC_API_KEY", "sk-test-must-not-reach-claude")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::Write;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(body.to_string().as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }
    fn send_ok(&self, body: &Value) -> Value {
        let out = self.send(body);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["result"].clone()
    }
    fn send_err(&self, body: &Value) -> String {
        let out = self.send(body);
        assert!(!out.status.success(), "unexpectedly accepted {body}");
        String::from_utf8_lossy(&out.stderr).into_owned()
    }
    fn settled(&self, message: &str) -> Value {
        let mut last = Value::Null;
        wait_for("headless receipt", || {
            last = self.api(&["receipt", message]);
            !matches!(
                last["state"].as_str(),
                Some("pending_local" | "execution_started")
            )
        });
        last
    }
    fn deletion(&self, id: &str) -> Value {
        let mut last = Value::Null;
        wait_for("deletion worker", || {
            last = self.api(&["account", "deletions", "--request-id", id]);
            matches!(last["phase"].as_str(), Some("complete" | "failed"))
        });
        // The worker must have released its lock before another action starts.
        let lock = self
            .paths
            .root
            .join(sessionsation::layout::ACCOUNT_DELETIONS)
            .join(format!("{id}.worker.lock"));
        wait_for("worker exit", || {
            let f = std::fs::OpenOptions::new().write(true).open(&lock);
            f.is_err() || fs2::FileExt::try_lock_exclusive(&f.unwrap()).is_ok()
        });
        last
    }
}
fn resume_body(id: &str, session: &Value, text: &str) -> Value {
    json!({"api_version":1,"message_id":id,"mode":"resume","session_id":session["id"],
        "expected_generation":session["generation"],"text":text,"expires_at":now()+600})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn headless_resume_and_new_deliver_once_with_durable_receipts() {
    let f = fixture().await;
    f.add_logged_in("personal");
    let home = f.home("personal");
    let (id, native) = f.stopped_session("personal");
    let session = f.session(&id);

    // Success: stopped session, account environment, recorded directory, stdin message.
    let m1 = uuid::Uuid::new_v4().to_string();
    let body = resume_body(&m1, &session, "hello world");
    let first = f.send_ok(&body);
    assert_eq!(first["provider"], "claude");
    assert_eq!(first["delivery_semantics"], "headless_print");
    let r = f.settled(&m1);
    assert_eq!(r["state"], "completed_with_reply", "{r}");
    assert_eq!(r["reply"]["text"], "fake reply to: hello world");
    assert_eq!(r["reply"]["session_id"], native.as_str());
    assert_eq!(r["reply"]["num_turns"], 1);
    assert_eq!(r["reply"]["usage"]["output_tokens"], 4);
    assert_eq!(r["correlation"]["matched"], true);
    assert_eq!(r["facts"]["reply_observed"], true);
    assert_eq!(r["session_id"], id.as_str());
    assert_eq!(r["provider_conversation_id"], native.as_str());
    let launch = read(&home.join("fake-print-resume"));
    assert!(launch.contains(&format!("session={native}")), "{launch}");
    assert!(
        launch.contains(&format!("cwd={}", f.project.display())),
        "{launch}"
    );
    assert!(launch.contains("message=hello world"), "{launch}");
    assert!(
        launch.contains("api_key=\n") && launch.contains("autoupdater=1"),
        "{launch}"
    );
    assert!(
        launch.contains(&format!("config_dir={}", home.display())),
        "{launch}"
    );
    assert_eq!(read(&home.join("fake-print-count")).trim(), "1");
    // Contract 1.73.2: the headless run gets the account's temp directory.
    let d = f.paths.root.join("tmp/claude/personal");
    let d = d.display();
    assert!(
        launch.contains(&format!("tmp={d},{d},{d},{d}\n")),
        "{launch}"
    );

    // Idempotent retry returns the same receipt without executing again.
    let again = f.send_ok(&body);
    assert_eq!(again["state"], "completed_with_reply");
    assert_eq!(again["reply"], r["reply"]);
    assert_eq!(read(&home.join("fake-print-count")).trim(), "1");
    let mut changed = body.clone();
    changed["text"] = json!("different");
    assert!(f.send_err(&changed).contains("MESSAGE_ID_CONFLICT"));

    // Auth gate before admission: nothing journaled or executed.
    std::fs::write(home.join("fake-auth-mode"), "logged_out").unwrap();
    let session = f.session(&id);
    let refused = uuid::Uuid::new_v4().to_string();
    let err = f.send_err(&resume_body(&refused, &session, "x"));
    assert!(err.contains("AUTH_REQUIRED"), "{err}");
    std::fs::remove_file(home.join("fake-auth-mode")).unwrap();
    assert!(
        f.api_error(&["receipt", &refused])
            .contains("receipt_not_found")
    );

    // Session-id mismatch is never success.
    std::fs::write(
        home.join("fake-print-session"),
        uuid::Uuid::new_v4().to_string(),
    )
    .unwrap();
    let mismatch = uuid::Uuid::new_v4().to_string();
    assert!(
        f.run(&["config", "set", "session_tmp_root", "none"])
            .status
            .success()
    );
    f.send_ok(&resume_body(&mismatch, &f.session(&id), "mismatch"));
    let r = f.settled(&mismatch);
    std::fs::remove_file(home.join("fake-print-session")).unwrap();
    let launch = read(&home.join("fake-print-resume"));
    assert!(
        launch.contains("tmp=,,,\n"),
        "\"none\" sets nothing: {launch}"
    );
    assert_eq!(r["state"], "delivery_unknown", "{r}");
    assert_eq!(r["reason"], "SESSION_ID_MISMATCH");
    assert_eq!(r["correlation"]["matched"], false);
    assert!(r["reply"].is_null());
    assert_eq!(r["facts"]["reply_observed"], false);

    // Timeout: uncertain, recorded once, never replayed.
    std::fs::write(home.join("fake-print-sleep"), "30").unwrap();
    let slow = uuid::Uuid::new_v4().to_string();
    let mut body = resume_body(&slow, &f.session(&id), "slow");
    body["timeout_seconds"] = json!(1);
    f.send_ok(&body);
    let r = f.settled(&slow);
    std::fs::remove_file(home.join("fake-print-sleep")).unwrap();
    assert_eq!(r["state"], "delivery_unknown", "{r}");
    assert_eq!(r["reason"], "EXECUTION_TIMEOUT");
    assert_eq!(r["execution"]["automatic_replay"], false);
    let count = read(&home.join("fake-print-count"));
    let retry = f.send_ok(&body);
    assert_eq!(retry["state"], "delivery_unknown");
    assert_eq!(read(&home.join("fake-print-count")), count, "no replay");

    // Stale (transcript missing) and live sessions are refused before admission.
    let (stale, stale_native) = f.stopped_session("personal");
    let transcript = std::fs::read_dir(home.join("projects"))
        .unwrap()
        .flatten()
        .map(|d| d.path().join(format!("{stale_native}.jsonl")))
        .find(|p| p.exists())
        .unwrap();
    std::fs::remove_file(transcript).unwrap();
    let s = f.session(&stale);
    assert_eq!(s["availability"], "stale");
    let err = f.send_err(&resume_body(&uuid::Uuid::new_v4().to_string(), &s, "x"));
    assert!(err.contains("SESSION_STALE"), "{err}");
    let live_native = uuid::Uuid::new_v4().to_string();
    let live = Command::new(f._tmp.path().join("fake-claude"))
        .args(["--session-id", &live_native])
        .env("CLAUDE_CONFIG_DIR", &home)
        .current_dir(&f.project)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let mut live_session = Value::Null;
    wait_for("live session", || {
        live_session = f
            .claude_sessions()
            .into_iter()
            .find(|s| s["conversation_id"] == live_native.as_str())
            .unwrap_or(Value::Null);
        live_session["availability"] == "running"
    });
    let err = f.send_err(&resume_body(
        &uuid::Uuid::new_v4().to_string(),
        &live_session,
        "x",
    ));
    kill(live);
    assert!(err.contains("SESSION_ALREADY_RUNNING"), "{err}");

    // Submit to a stopped session is refused with a reason (revision 16: hosted or live only).
    let mut submit = resume_body(&uuid::Uuid::new_v4().to_string(), &f.session(&id), "x");
    submit["mode"] = json!("submit");
    let err = f.send_err(&submit);
    assert!(
        !err.contains("UNSUPPORTED_PROVIDER_OPERATION") && err.contains("SESSION_NOT_RUNNING"),
        "{err}"
    );

    // New conversation: catalog entry first, pre-assigned --session-id.
    let created = uuid::Uuid::new_v4().to_string();
    let new = json!({"api_version":1,"message_id":created,"mode":"new","account_id":"claude:personal",
        "directory":f.project,"name":"dm-new","text":"start here","expires_at":now()+600});
    let admitted = f.send_ok(&new);
    let catalog_id = admitted["session_id"].as_str().unwrap().to_owned();
    let conversation = admitted["provider_conversation_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let r = f.settled(&created);
    assert_eq!(r["state"], "completed_with_reply", "{r}");
    assert_eq!(r["execution"]["new_conversation"], true);
    assert_eq!(r["reply"]["session_id"], conversation.as_str());
    let launched = read(&home.join("fake-print-new"));
    assert!(
        launched.contains(&format!("session={conversation}")),
        "{launched}"
    );
    let s = f.session(&catalog_id);
    assert_eq!(s["name"], "dm-new");
    assert_eq!(s["conversation_id"], conversation.as_str());
    assert_eq!(s["availability"], "stopped");
    let mut bad = new.clone();
    bad["message_id"] = json!(uuid::Uuid::new_v4().to_string());
    bad["directory"] = json!("relative");
    assert!(f.send_err(&bad).contains("SAVED_DIRECTORY_UNAVAILABLE"));
    assert!(f.api(&["state"]).to_string().find("start here").is_none());

    // Codex contract unchanged: unknown sessions and receipts keep their errors.
    let codex = json!({"api_version":1,"message_id":uuid::Uuid::new_v4().to_string(),"mode":"submit",
        "session_id":uuid::Uuid::new_v4().to_string(),"expected_generation":"a".repeat(64),"text":"x","expires_at":now()+600});
    assert!(f.send_err(&codex).contains("SESSION_NOT_FOUND"));
    assert!(
        f.api_error(&["receipt", &uuid::Uuid::new_v4().to_string()])
            .contains("receipt_not_found")
    );
    let mut reuse = codex.clone();
    reuse["message_id"] = json!(m1);
    assert!(f.send_err(&reuse).contains("MESSAGE_ID_CONFLICT"));
    let caps = f.api(&["capabilities"]);
    let claude = caps["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "claude")
        .unwrap()
        .clone();
    assert_eq!(claude["operations"]["headless_delivery"]["supported"], true);
    assert_eq!(claude["headless_delivery"]["automatic_replay"], false);
    assert_eq!(
        caps["providers"][0]["operations"]["headless_delivery"]["supported"],
        false
    );
    assert_eq!(caps["contract_revision"], 81);
    assert_eq!(caps["receipt_retention"]["since_revision"], 18);
    assert_eq!(caps["launch_permissions"]["since_revision"], 19);
    assert_eq!(caps["launch_permissions"]["built_in_default"], "yolo");
    assert_eq!(caps["launch_permissions"]["request_field"], "permissions");
    assert_eq!(
        caps["receipt_retention"]["retired_error"],
        "RECEIPT_RETIRED"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fresh_claude_home_returns_the_login_plan_and_refresh_observes_login() {
    let f = fixture().await;
    std::fs::create_dir_all(f.paths.root.join("accounts/claude")).unwrap();
    std::fs::set_permissions(
        f.paths.root.join("accounts/claude"),
        std::fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    std::fs::write(
        f.paths.root.join("accounts/claude/fake-default-auth"),
        "logged_out",
    )
    .unwrap();
    let added = f.api(&["account", "add", "claude:fresh"]);
    assert_eq!(added["existing_home"], false);
    assert_eq!(added["auth"]["problem"], "AUTH_REQUIRED");
    assert_eq!(added["login_required"], true);
    let plan = f.api(&["account", "login", "claude:fresh"]);
    assert_eq!(
        added["login"], plan["login"],
        "add returns the login command's plan"
    );
    assert_eq!(plan["login"]["credentials_in_client"], false);
    let refreshed = f.api(&["account", "refresh", "claude:fresh"]);
    assert_eq!(refreshed["auth_required"], true);
    assert_eq!(refreshed["auth_detail"], "AUTH_REQUIRED");
    // Execute the plan's argv: the official login, account env, keys stripped.
    let argv: Vec<String> = plan["login"]["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect();
    let out = Command::new(&argv[0])
        .args(&argv[1..])
        .env("ANTHROPIC_API_KEY", "sk-test-must-not-reach-claude")
        .env_remove("CLAUDE_CONFIG_DIR")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let home = f.home("fresh");
    assert_eq!(
        read(&home.join("fake-login-args")).trim(),
        "auth login --claudeai"
    );
    let env = read(&home.join("fake-login-env"));
    assert!(
        env.contains("api_key=\n") && env.contains("autoupdater=1"),
        "{env}"
    );
    assert!(
        env.contains(&format!("config_dir={}", home.display())),
        "{env}"
    );
    let refreshed = f.api(&["account", "refresh", "claude:fresh"]);
    assert_eq!(refreshed["auth_required"], false, "{refreshed}");
    assert_eq!(refreshed["auth_mode"]["auth_method"], "claude.ai");
    assert!(!refreshed.to_string().contains("example.invalid"));
    let row = f.api(&["account", "list", "--platform", "claude"])[0].clone();
    assert_eq!(row["auth_required"], false);
    assert_eq!(row["selectable"], true);
    // A logged-in home reports no required login; Codex refresh is explicit.
    std::fs::remove_file(f.paths.root.join("accounts/claude/fake-default-auth")).unwrap();
    let ready = f.api(&["account", "add", "claude:ready"]);
    assert_eq!(ready["login_required"], false);
    assert_eq!(ready["login"]["action"], "exec");
    // The human command without a terminal prints and does not start a login.
    std::fs::write(
        f.paths.root.join("accounts/claude/fake-default-auth"),
        "logged_out",
    )
    .unwrap();
    let out = f.run(&["account", "add", "--platform", "claude", "quiet"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("account login claude:quiet"));
    assert!(!f.home("quiet").join("fake-login-args").exists());
    let add = f.run(&["account", "add", "--platform", "codex", "cx"]);
    assert!(add.status.success());
    assert!(
        f.api_error(&["account", "refresh", "codex:cx"])
            .contains("UNSUPPORTED_PROVIDER_OPERATION")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_membership_removal_and_local_deletion_match_codex_semantics() {
    let f = fixture().await;
    f.add_logged_in("gone");
    let home = f.home("gone");
    let (id, native) = f.stopped_session("gone");
    std::fs::write(home.join("history.jsonl"), b"{}\n").unwrap();
    std::fs::create_dir_all(home.join("todos")).unwrap();
    std::fs::write(home.join(".credentials.json"), b"synthetic fixture").unwrap();

    // Membership removal: reversible, hidden from selection, data untouched.
    let preview = f.api(&["account", "remove", "claude:gone"]);
    assert_eq!(preview["can_remove"], true, "{preview}");
    assert_eq!(preview["effects"]["delete_history"], false);
    let revision = preview["revision"].as_str().unwrap().to_owned();
    assert!(
        f.api_error(&[
            "account",
            "remove",
            "claude:gone",
            "--confirm",
            "codex:gone",
            "--revision",
            &revision
        ])
        .contains("CONFIRMATION_REQUIRED")
    );
    let removed = f.api(&[
        "account",
        "remove",
        "claude:gone",
        "--confirm",
        "claude:gone",
        "--revision",
        &revision,
    ]);
    assert_eq!(removed["removed"], true);
    let row = f.api(&["account", "list"])[0].clone();
    assert_eq!(row["membership"], "removed");
    assert_eq!(row["selectable"], false);
    assert!(
        f.api_error(&["launcher", "new", "--account", "claude:gone"])
            .contains("ACCOUNT_REMOVED")
    );
    let s = f.session(&id);
    let err = f.send_err(&resume_body(&uuid::Uuid::new_v4().to_string(), &s, "x"));
    assert!(err.contains("ACCOUNT_REMOVED"), "{err}");
    assert!(home.join(".credentials.json").exists());
    let restored = f.api(&["account", "restore", "claude:gone"]);
    assert_eq!(restored["restored"], true);
    assert_eq!(f.api(&["account", "list"])[0]["selectable"], true);
    assert!(
        f.api_error(&["account", "restore", "claude:gone"])
            .contains("ACCOUNT_NOT_REMOVED")
    );

    // Deletion refuses while a verified live Claude session uses the home.
    let live = Command::new(f._tmp.path().join("fake-claude"))
        .args(["--session-id", &uuid::Uuid::new_v4().to_string()])
        .env("CLAUDE_CONFIG_DIR", &home)
        .current_dir(&f.project)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    wait_for("live registry", || {
        f.claude_sessions()
            .iter()
            .any(|s| s["availability"] == "running")
    });
    let preview = f.api(&["account", "delete", "claude:gone"]);
    assert_eq!(preview["home_disposition"], "deleted");
    assert_eq!(preview["deletes_local_credentials"], true);
    let request = uuid::Uuid::new_v4().to_string();
    f.api(&[
        "account",
        "delete",
        "claude:gone",
        "--confirm",
        "claude:gone",
        "--request-id",
        &request,
    ]);
    let failed = f.deletion(&request);
    kill(live);
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(failed["phase"], "failed", "{failed}");
    assert!(
        failed["detail"]
            .as_str()
            .unwrap()
            .contains("ACCOUNT_HAS_RUNNING"),
        "{failed}"
    );
    assert_eq!(failed["can_recover"], true);
    assert!(home.join(".credentials.json").exists());
    assert_eq!(f.api(&["account", "list"]).as_array().unwrap().len(), 1);

    // Explicit recovery continues the original request.
    f.api(&["recover", &request]);
    let done = f.deletion(&request);
    assert_eq!(done["phase"], "complete", "{done}");
    assert_eq!(done["home_disposition"], "deleted");
    assert_eq!(done["history_preserved"], true);
    assert!(!home.exists(), "managed home and credentials removed");
    let vault = f
        .paths
        .root
        .join(sessionsation::layout::PRESERVED_CONVERSATIONS)
        .join(&request)
        .join("home");
    assert!(vault.join("history.jsonl").is_file());
    assert!(vault.join("todos").is_dir());
    assert!(
        std::fs::read_dir(vault.join("projects"))
            .unwrap()
            .flatten()
            .any(|d| d.path().join(format!("{native}.jsonl")).is_file())
    );
    assert!(!vault.join(".credentials.json").exists());
    assert!(f.api(&["account", "list"]).as_array().unwrap().is_empty());
    let s = f.session(&id);
    assert_eq!(s["availability"], "stopped");
    assert_eq!(s["resume_block_reason"], "account_deleted");
    assert_eq!(s["capabilities"]["resume"], false);
    assert_eq!(s["capability_reasons"]["resume"], "ACCOUNT_DELETED");
    let out = f.run(&[
        "resume",
        &id,
        "--expected-generation",
        s["generation"].as_str().unwrap(),
    ]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("ACCOUNT_DELETED"));
    let err = f.send_err(&resume_body(&uuid::Uuid::new_v4().to_string(), &s, "x"));
    assert!(err.contains("ACCOUNT_DELETED"), "{err}");

    // Adopted directory: only the record goes; the directory is left in place.
    let adopted = f._tmp.path().join("adopted-claude");
    std::fs::create_dir(&adopted).unwrap();
    std::fs::write(adopted.join(".credentials.json"), b"synthetic fixture").unwrap();
    std::fs::create_dir_all(adopted.join("projects/-x")).unwrap();
    std::fs::write(adopted.join("projects/-x/marker"), b"kept").unwrap();
    let out = f.run(&[
        "account",
        "add",
        "--platform",
        "claude",
        "--config-dir",
        adopted.to_str().unwrap(),
        "ext",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let preview = f.api(&["account", "delete", "claude:ext"]);
    assert_eq!(preview["home_disposition"], "left_in_place");
    assert_eq!(preview["deletes_local_credentials"], false);
    let request = uuid::Uuid::new_v4().to_string();
    f.api(&[
        "account",
        "delete",
        "claude:ext",
        "--confirm",
        "claude:ext",
        "--request-id",
        &request,
    ]);
    let done = f.deletion(&request);
    assert_eq!(done["phase"], "complete", "{done}");
    assert_eq!(done["home_disposition"], "left_in_place");
    assert!(done["detail"].as_str().unwrap().contains("left in place"));
    assert_eq!(
        read(&adopted.join(".credentials.json")),
        "synthetic fixture"
    );
    assert_eq!(read(&adopted.join("projects/-x/marker")), "kept");
    assert!(
        !f.paths
            .root
            .join(sessionsation::layout::PRESERVED_CONVERSATIONS)
            .join(&request)
            .exists()
    );
    assert!(f.api(&["account", "list"]).as_array().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn display_names_rename_any_provider_without_changing_identity() {
    let f = fixture().await;
    f.add_logged_in("personal");
    assert!(
        f.run(&["account", "add", "--platform", "codex", "work"])
            .status
            .success()
    );
    let row = |id: &str| {
        f.api(&["account", "list"])
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["id"] == id)
            .unwrap()
            .clone()
    };
    let codex_before = row("codex:work");
    let renamed = f.api(&[
        "account",
        "rename",
        "codex:work",
        "--display-name",
        "Office",
    ]);
    assert_eq!(renamed["display_name"], "Office");
    assert_eq!(renamed["account_id"], "codex:work");
    let out = f.run(&["account", "rename", "claude:personal", "Home-Max"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let codex = row("codex:work");
    assert_eq!(codex["display_name"], "Office");
    assert_eq!(codex["name"], "work");
    assert_eq!(codex["config_home"], codex_before["config_home"]);
    assert!(f.paths.root.join("accounts/codex/work").is_dir());
    assert_eq!(row("claude:personal")["display_name"], "Home-Max");
    assert!(f.home("personal").is_dir());
    // Display names collide with a name or display name of the same provider only.
    assert!(
        f.run(&["account", "add", "--platform", "codex", "second"])
            .status
            .success()
    );
    for display in ["Office", "work"] {
        let err = f.api_error(&[
            "account",
            "rename",
            "codex:second",
            "--display-name",
            display,
        ]);
        assert!(err.contains("ACCOUNT_DISPLAY_NAME_EXISTS"), "{err}");
    }
    assert!(
        f.api_error(&[
            "account",
            "rename",
            "codex:work",
            "--display-name",
            &"x".repeat(65)
        ])
        .contains("INVALID_DISPLAY_NAME")
    );
    assert!(
        f.api_error(&["account", "rename", "codex:work", "--display-name", "a b"])
            .contains("INVALID_DISPLAY_NAME")
    );
    let clash = f.run(&["account", "add", "--platform", "codex", "Office"]);
    assert!(String::from_utf8_lossy(&clash.stderr).contains("ACCOUNT_NAME_EXISTS"));
    // Human list shows `display (name)`; lookup by unambiguous display name.
    let table = String::from_utf8_lossy(&f.run(&["account", "list"]).stdout).into_owned();
    assert!(
        table.contains("Office (work)") && table.contains("Home-Max (personal)"),
        "{table}"
    );
    let out = f.run(&["account", "disable", "Office"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(row("codex:work")["enabled"], false);
    // Persisted through the supervisor (single writer), with an event.
    let db =
        rusqlite::Connection::open(f.paths.root.join(sessionsation::layout::REGISTRY_DB)).unwrap();
    let events: i64 = db
        .query_row(
            "SELECT count(*) FROM events WHERE kind='account.renamed'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(events, 2);
    let state = sessionsation::store::load_state_snapshot(&f.paths).unwrap();
    assert_eq!(
        state.accounts["work"].display_name.as_deref(),
        Some("Office")
    );
    // Reset with --clear (API) or an empty value.
    let cleared = f.api(&["account", "rename", "codex:work", "--clear"]);
    assert!(cleared["display_name"].is_null());
    let cleared = f.api(&["account", "rename", "claude:personal", "--display-name", ""]);
    assert!(cleared["display_name"].is_null());
    assert!(row("claude:personal")["display_name"].is_null());
    let caps = f.api(&["capabilities"]);
    for p in caps["providers"].as_array().unwrap() {
        assert_eq!(p["account_rename"], true);
    }
}

fn proc_start(pid: u32) -> u64 {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    stat.rsplit_once(") ")
        .unwrap()
        .1
        .split_whitespace()
        .nth(19)
        .unwrap()
        .parse()
        .unwrap()
}
/// A transcript with metadata only (and a private message the API must never echo).
fn transcript(home: &Path, cwd: &Path, id: &str) -> PathBuf {
    let dir = home
        .join("projects")
        .join(cwd.to_string_lossy().replace('/', "-"));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{id}.jsonl"));
    std::fs::write(
        &path,
        format!(
            "{}\n",
            json!({"type":"user","sessionId":id,"cwd":cwd,"timestamp":"2026-01-01T00:00:00.000Z","message":{"content":"private prompt"}})
        ),
    )
    .unwrap();
    path
}
fn append(path: &Path, record: Value) {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
    writeln!(file, "{record}").unwrap();
}
fn registry(home: &Path, pid: u32, session: &str, cwd: &Path, kind: &str, job: Option<&str>) {
    std::fs::create_dir_all(home.join("sessions")).unwrap();
    let mut entry = json!({"pid":pid,"sessionId":session,"cwd":cwd,"procStart":proc_start(pid).to_string(),
        "kind":kind,"status":"idle","version":"2.1.312"});
    if let Some(job) = job {
        entry["jobId"] = json!(job);
    }
    std::fs::write(
        home.join("sessions").join(format!("{pid}.json")),
        entry.to_string(),
    )
    .unwrap();
}
fn by_conversation(f: &Fixture, id: &str) -> Value {
    f.claude_sessions()
        .into_iter()
        .find(|s| s["conversation_id"] == id)
        .unwrap_or_else(|| panic!("no session for {id}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_identity_follows_switches_continuations_and_killed_processes() {
    let f = fixture().await;
    assert!(
        f.run(&["account", "add", "--platform", "claude", "personal"])
            .status
            .success()
    );
    let home = f.home("personal");
    wait_for("auth status poll", || {
        f.api(&["account", "list"])[0]["auth_required"] == false
    });
    let other = uuid::Uuid::new_v4().to_string();
    transcript(&home, &f.project, &other);
    // A terminal-attached launch (tmux pane recorded before exec).
    let child = f
        .command(&["run", "--account", "claude:personal"])
        .current_dir(&f.project)
        .env("TMUX_PANE", "%42")
        .spawn()
        .unwrap();
    let pid = child.id();
    wait_for("fake claude launch", || {
        home.join("sessions").join(format!("{pid}.json")).exists()
    });
    let first = read(&home.join("fake-launch-new"))
        .lines()
        .find_map(|l| l.strip_prefix("session="))
        .unwrap()
        .to_owned();
    let a = by_conversation(&f, &first);
    assert_eq!(a["availability"], "running");
    assert_eq!(a["attachment"]["target"], "%42");
    assert_eq!(by_conversation(&f, &other)["availability"], "stopped");

    // The same process switches to the other conversation in its terminal (the
    // registry `sessionId` changes): the existing entry is re-attached and the
    // entry it left is released to stopped. Never two entries for one process.
    let registry_file = home.join("sessions").join(format!("{pid}.json"));
    let mut entry: Value = serde_json::from_str(&read(&registry_file)).unwrap();
    entry["sessionId"] = json!(other);
    std::fs::write(&registry_file, entry.to_string()).unwrap();
    let sessions = f.claude_sessions();
    assert_eq!(sessions.len(), 2, "no duplicate entry is created");
    let b = by_conversation(&f, &other);
    assert_eq!(b["availability"], "running");
    assert_eq!(b["pid"], pid);
    assert_eq!(b["attachment"]["target"], "%42");
    assert_eq!(b["attachment"]["pid"], pid);
    let a = by_conversation(&f, &first);
    assert_eq!(a["availability"], "stopped");
    assert!(a["attachment"].is_null(), "{a}");
    assert_eq!(a["capabilities"]["resume"], true);
    assert_eq!(
        f.claude_sessions()
            .iter()
            .filter(|s| s["attachment"]["pid"] == pid)
            .count(),
        1
    );

    // Outage: the process is killed. Its registry file is left behind (plus an
    // unreadable leftover of another killed process). The supervisor's snapshot
    // refresh may notice the death at any moment and clear the dead attachment,
    // which changes the generation, so the test resumes as a real caller does:
    // wait until the session resolves as stopped, re-read its generation, and on
    // STALE_TARGET re-resolve and retry once.
    let pre_outage = b["generation"].as_str().unwrap().to_owned();
    kill(child);
    let mut dead = Command::new("sleep").arg("30").spawn().unwrap();
    let dead_pid = dead.id();
    dead.kill().unwrap();
    dead.wait().unwrap();
    let leftover = home.join("sessions").join(format!("{dead_pid}.json"));
    std::fs::write(&leftover, b"{truncated").unwrap();
    std::fs::set_permissions(&leftover, std::fs::Permissions::from_mode(0o000)).unwrap();
    let id = b["id"].as_str().unwrap().to_owned();
    wait_for("stopped after the kill", || {
        by_conversation(&f, &other)["availability"] == "stopped"
    });
    // The same entry, now stopped and resumable; the killed process's
    // attachment no longer counts, and clearing it changed the generation.
    let stopped = by_conversation(&f, &other);
    assert_eq!(stopped["id"], id);
    assert!(stopped["attachment"].is_null(), "{stopped}");
    assert_eq!(stopped["capabilities"]["resume"], true);
    assert_ne!(stopped["generation"], pre_outage.as_str());
    let launched = || read(&home.join("fake-launch-resume")).contains(&format!("session={other}"));
    let resume = |attempt: u32| {
        let generation = by_conversation(&f, &other)["generation"]
            .as_str()
            .unwrap()
            .to_owned();
        let errors = home.join(format!("resume-{attempt}.stderr"));
        let child = f
            .command(&["resume", &id, "--expected-generation", &generation])
            .current_dir("/")
            .stderr(std::fs::File::create(&errors).unwrap())
            .spawn()
            .unwrap();
        (child, errors)
    };
    let (mut resumed, errors) = resume(1);
    wait_for("resume after a killed process", || {
        launched() || resumed.try_wait().unwrap().is_some()
    });
    if !launched() {
        // Exited without launching: only a generation that moved on in between
        // is retried, once, with a freshly resolved generation.
        let stderr = read(&errors);
        assert!(stderr.contains("STALE_TARGET"), "resume failed: {stderr}");
        let (retry, errors) = resume(2);
        resumed = retry;
        wait_for("resume retried after STALE_TARGET", || {
            launched() || resumed.try_wait().unwrap().is_some()
        });
        assert!(launched(), "resume retry failed: {}", read(&errors));
    }
    wait_for("resumed live", || {
        by_conversation(&f, &other)["availability"] == "running"
    });
    kill(resumed);
    let b = by_conversation(&f, &other);
    assert_eq!(b["availability"], "stopped");
    assert!(b["attachment"].is_null());
    assert_eq!(b["capabilities"]["resume"], true);

    // Background hand-off: Claude Code continues the conversation under a new
    // session id and appends a `continued-in` record to the old transcript.
    // Before the marker exists both are listed; afterwards the continuation
    // inherits the original entry (stable id, name, account) and the duplicate
    // is merged.
    let renamed = f.api(&[
        "rename",
        "--session",
        &id,
        "--expected-generation",
        b["generation"].as_str().unwrap(),
        "--name",
        "sessionstuffs",
    ]);
    assert_eq!(renamed["name"], "sessionstuffs");
    let next = uuid::Uuid::new_v4().to_string();
    transcript(&home, &f.project, &next);
    let duplicate = by_conversation(&f, &next);
    assert_ne!(duplicate["id"], id);
    let old_path = std::fs::read_dir(home.join("projects"))
        .unwrap()
        .flatten()
        .map(|d| d.path().join(format!("{other}.jsonl")))
        .find(|p| p.exists())
        .unwrap();
    append(
        &old_path,
        json!({"type":"continued-in","timestamp":"2026-10-28T00:00:00Z","sessionId":other,"continuedInSessionId":next}),
    );
    let sessions = f.claude_sessions();
    assert_eq!(sessions.len(), 2, "{sessions:?}");
    let lineage = by_conversation(&f, &next);
    assert_eq!(lineage["id"], id);
    assert_eq!(lineage["name"], "sessionstuffs");
    assert_eq!(lineage["account_id"], "claude:personal");
    assert_eq!(lineage["previous_conversation_ids"], json!([other]));
    assert!(!sessions.iter().any(|s| s["conversation_id"] == other));
    assert!(
        f.api_error(&[
            "session",
            "--session",
            duplicate["id"].as_str().unwrap(),
            "--expected-generation",
            duplicate["generation"].as_str().unwrap()
        ])
        .contains("SESSION_MERGED")
    );
    assert!(!f.api(&["state"]).to_string().contains("private prompt"));
    let caps = f.api(&["capabilities"]);
    assert_eq!(caps["contract_revision"], 81);
    assert_eq!(
        caps["session_identity"]["claude_continuation_marker"],
        "continued-in"
    );
}

/// Live regression (12-16): `/clear` in a tracked process starts a new conversation in
/// the same process (the registry `sessionId` of the recorded PID and start changes to
/// an id no entry knows). The entry follows it as lineage: same id and account, the
/// old conversation in `previous_conversation_ids`, still running, and no separate row
/// even though the shared projects directory lists the new transcript under another
/// account first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clear_in_a_tracked_process_continues_the_same_session() {
    let f = fixture().await;
    f.add_logged_in("first");
    f.add_logged_in("work");
    let shared = f.paths.root.join("shared-projects");
    std::fs::create_dir_all(&shared).unwrap();
    for name in ["first", "work"] {
        let projects = f.home(name).join("projects");
        let _ = std::fs::remove_dir(&projects);
        std::os::unix::fs::symlink(&shared, &projects).unwrap();
    }
    let home = f.home("work");
    let child = f
        .command(&["run", "--account", "claude:work"])
        .current_dir(&f.project)
        .env("TMUX_PANE", "%7")
        .spawn()
        .unwrap();
    let pid = child.id();
    let registry_file = home.join("sessions").join(format!("{pid}.json"));
    wait_for("fake claude launch", || registry_file.exists());
    let old = read(&home.join("fake-launch-new"))
        .lines()
        .find_map(|l| l.strip_prefix("session="))
        .unwrap()
        .to_owned();
    let before = by_conversation(&f, &old);
    assert_eq!(before["availability"], "running");
    assert_eq!(before["account_id"], "claude:work");

    let new = uuid::Uuid::new_v4().to_string();
    let mut entry: Value = serde_json::from_str(&read(&registry_file)).unwrap();
    entry["sessionId"] = json!(new);
    std::fs::write(&registry_file, entry.to_string()).unwrap();
    transcript(&home, &f.project, &new);

    let sessions = f.claude_sessions();
    assert_eq!(
        sessions.len(),
        1,
        "no separate discovered row: {sessions:?}"
    );
    let after = by_conversation(&f, &new);
    assert_eq!(after["id"], before["id"]);
    assert_eq!(after["account_id"], "claude:work");
    assert_eq!(after["previous_conversation_ids"], json!([old]));
    assert_eq!(after["availability"], "running", "{after}");
    assert_eq!(after["pid"], pid);
    assert_eq!(after["attachment"]["target"], "%7");
    // Stable across later observations.
    let again = f.claude_sessions();
    assert_eq!(again.len(), 1, "{again:?}");
    assert_eq!(again[0]["id"], before["id"]);
    assert_eq!(again[0]["conversation_id"], new.as_str());

    // A branch (`forkedFrom`) the process switches to stays a separate conversation:
    // its own entry takes the process and the lineage entry is released.
    let branch = uuid::Uuid::new_v4().to_string();
    let path = transcript(&home, &f.project, &branch);
    std::fs::write(
        &path,
        format!(
            "{}\n",
            json!({"type":"user","sessionId":branch,"cwd":f.project,"timestamp":"2026-01-02T00:00:00.000Z","forkedFrom":{"sessionId":new}})
        ),
    )
    .unwrap();
    entry["sessionId"] = json!(branch);
    std::fs::write(&registry_file, entry.to_string()).unwrap();
    let forked = by_conversation(&f, &branch);
    assert_ne!(forked["id"], before["id"]);
    assert_eq!(forked["account_id"], "claude:work", "{forked}");
    assert_eq!(forked["availability"], "running", "{forked}");
    assert_eq!(forked["forked_from_conversation_id"], new.as_str());
    let left = by_conversation(&f, &new);
    assert_eq!(left["id"], before["id"]);
    assert_eq!(left["availability"], "stopped");
    kill(child);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn add_to_herdr_attaches_background_sessions_only_and_never_duplicates() {
    let f = fixture().await;
    let tmp = f.paths.root.parent().unwrap().to_path_buf();
    let bin = tmp.join("fake-bin");
    std::fs::create_dir_all(&bin).unwrap();
    let herdr = bin.join("herdr");
    std::fs::write(&herdr, include_str!("support/fake-herdr.sh")).unwrap();
    std::fs::set_permissions(&herdr, std::fs::Permissions::from_mode(0o700)).unwrap();
    let state = tmp.join("herdr-state");
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let hosted = |args: &[&str]| {
        let mut all = vec!["api"];
        all.extend_from_slice(args);
        f.command(&all)
            .env("PATH", &path)
            .env("FAKE_HERDR_DIR", &state)
            .output()
            .unwrap()
    };
    let ok = |args: &[&str]| {
        let out = hosted(args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["result"].clone()
    };
    let err = |args: &[&str]| {
        let out = hosted(args);
        assert!(!out.status.success(), "{args:?} unexpectedly succeeded");
        String::from_utf8_lossy(&out.stderr).into_owned()
    };
    let calls = || read(&state.join("calls"));
    assert!(
        f.run(&["account", "add", "--platform", "claude", "personal"])
            .status
            .success()
    );
    let home = f.home("personal");
    wait_for("auth status poll", || {
        f.api(&["account", "list"])[0]["auth_required"] == false
    });

    // A background-daemon session: a live process registered with kind "bg".
    let bg = uuid::Uuid::new_v4().to_string();
    transcript(&home, &f.project, &bg);
    let agent = Process(
        Command::new("sleep")
            .arg("600")
            .env("CLAUDE_CONFIG_DIR", &home)
            .spawn()
            .unwrap(),
    );
    let agent_pid = agent.0.id();
    wait_for("agent exec", || {
        read(Path::new(&format!("/proc/{agent_pid}/cmdline"))).starts_with("sleep")
    });
    registry(&home, agent_pid, &bg, &f.project, "bg", Some(&bg[..8]));
    // An interactive session in another terminal.
    let interactive = f
        .command(&["run", "--account", "claude:personal"])
        .current_dir(&f.project)
        .spawn()
        .unwrap();
    wait_for("interactive launch", || {
        home.join("fake-launch-new").exists()
    });
    let other = read(&home.join("fake-launch-new"))
        .lines()
        .find_map(|l| l.strip_prefix("session="))
        .unwrap()
        .to_owned();
    wait_for("interactive live", || {
        ok(&["state"])["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["conversation_id"] == other && s["availability"] == "running")
    });
    let find = |id: &str| -> Value {
        ok(&["state"])["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["conversation_id"] == id)
            .unwrap()
            .clone()
    };
    let s = find(&bg);
    assert_eq!(s["availability"], "running");
    assert_eq!(s["native"]["kind"], "bg");
    assert_eq!(s["capabilities"]["add_to_herdr"], true, "{s}");
    let i = find(&other);
    assert_eq!(i["capabilities"]["add_to_herdr"], false);
    assert!(
        i["capability_reasons"]["add_to_herdr"]
            .as_str()
            .unwrap()
            .starts_with("INTERACTIVE_ELSEWHERE")
    );
    let e = err(&[
        "session",
        "add-to-herdr",
        "--session",
        i["id"].as_str().unwrap(),
        "--expected-generation",
        i["generation"].as_str().unwrap(),
        "--herdr-session",
        "fixture",
        "--space",
        "w1",
    ]);
    assert!(e.contains("INTERACTIVE_ELSEWHERE"), "{e}");
    assert!(!calls().contains("tab create"), "refusal creates nothing");

    // Spaces of the chosen HERDR server for a session not in HERDR yet.
    let spaces = ok(&[
        "spaces",
        "--session",
        s["id"].as_str().unwrap(),
        "--expected-generation",
        s["generation"].as_str().unwrap(),
        "--herdr-session",
        "fixture",
    ]);
    assert_eq!(spaces["spaces"][0]["id"], "w1");
    assert!(spaces["current_space_id"].is_null());

    let added = ok(&[
        "session",
        "add-to-herdr",
        "--session",
        s["id"].as_str().unwrap(),
        "--expected-generation",
        s["generation"].as_str().unwrap(),
        "--herdr-session",
        "fixture",
        "--space",
        "w1",
        "--name",
        "bg-view",
    ]);
    assert_eq!(added["state"], "attached", "{added}");
    assert_eq!(added["target"], "herdr/fixture/w1:p2");
    assert_eq!(added["starts_agent"], false);
    assert_eq!(read(&state.join("label-w1:p2")).trim(), "bg-view");
    let attach = read(&home.join("fake-attach"));
    assert!(attach.contains(&format!("attach={}", &bg[..8])), "{attach}");
    // Contract 1.62.0 (SM7).
    assert!(
        attach.contains(&format!("session_env={}\n", s["id"].as_str().unwrap())),
        "{attach}"
    );
    assert!(attach.contains(&format!("config_dir={}", home.display())));
    // Contract 1.73.2: `claude attach` gets the account's temp directory.
    let d = f.paths.root.join("tmp/claude/personal");
    let d = d.display();
    assert!(
        attach.contains(&format!("tmp={d},{d},{d},{d}\n")),
        "{attach}"
    );
    let client: u32 = read(&state.join("pid-w1:p2")).trim().parse().unwrap();
    assert_eq!(added["attachment"]["pid"], client);
    let after = find(&bg);
    assert_eq!(after["id"], s["id"], "same catalog entry");
    assert_eq!(after["name"], "bg-view");
    assert_eq!(after["pid"], agent_pid, "the agent process is unchanged");
    assert_eq!(after["attachment"]["host"], "herdr");
    assert_eq!(after["attachment"]["pid"], client);
    assert_eq!(after["capabilities"]["add_to_herdr"], false);
    assert!(
        after["capability_reasons"]["add_to_herdr"]
            .as_str()
            .unwrap()
            .starts_with("ALREADY_IN_HERDR")
    );
    // Never a second client or tab for a live session.
    let e = err(&[
        "session",
        "add-to-herdr",
        "--session",
        s["id"].as_str().unwrap(),
        "--expected-generation",
        after["generation"].as_str().unwrap(),
        "--herdr-session",
        "fixture",
        "--space",
        "w1",
    ]);
    assert!(e.contains("ALREADY_IN_HERDR"), "{e}");
    assert_eq!(calls().matches("tab create").count(), 1);
    assert_eq!(
        ok(&["state"])["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|x| x["conversation_id"] == bg)
            .count(),
        1
    );

    // New Space: refused for a label that exists or alongside --space, creates
    // nothing; with a fresh label the new Space's own shell pane hosts the viewer.
    unsafe {
        libc::kill(client as i32, libc::SIGKILL);
    }
    wait_for("viewer gone", || {
        find(&bg)["capabilities"]["add_to_herdr"] == true
    });
    let again = find(&bg);
    let base = |extra: &[&str]| -> Vec<String> {
        let mut v: Vec<String> = [
            "session",
            "add-to-herdr",
            "--session",
            again["id"].as_str().unwrap(),
            "--expected-generation",
            again["generation"].as_str().unwrap(),
            "--herdr-session",
            "fixture",
        ]
        .map(String::from)
        .into();
        v.extend(extra.iter().map(|s| s.to_string()));
        v
    };
    let run = |extra: &[&str]| {
        let v = base(extra);
        let refs: Vec<&str> = v.iter().map(String::as_str).collect();
        hosted(&refs)
    };
    assert!(!run(&["--new-space", "X", "--space", "w1"]).status.success());
    assert!(!run(&[]).status.success());
    assert!(!run(&["--new-space", "bad/label"]).status.success());
    assert!(!run(&["--new-space", " Padded"]).status.success());
    assert!(
        !calls().contains("workspace create"),
        "refusals create nothing"
    );
    std::fs::remove_file(home.join("fake-attach")).unwrap();
    assert!(
        f.run(&["config", "set", "session_tmp_root", "none"])
            .status
            .success()
    );
    let fresh = run(&["--new-space", "Fresh Space", "--name", "new-view"]);
    wait_for("second attach", || home.join("fake-attach").exists());
    wait_for("attach env", || {
        read(&home.join("fake-attach")).contains("tmp=")
    });
    assert!(
        read(&home.join("fake-attach")).contains("tmp=,,,\n"),
        "\"none\" sets nothing"
    );
    assert!(
        fresh.status.success(),
        "{}",
        String::from_utf8_lossy(&fresh.stderr)
    );
    let fresh: Value = serde_json::from_slice(&fresh.stdout).unwrap();
    let fresh = &fresh["result"];
    assert_eq!(fresh["state"], "attached", "{fresh}");
    assert_eq!(fresh["space_id"], "w9");
    assert_eq!(fresh["target"], "herdr/fixture/w9:p1");
    assert_eq!(calls().matches("workspace create").count(), 1);
    assert!(calls().contains("--label Fresh Space"), "{}", calls());
    assert_eq!(
        calls().matches("tab create").count(),
        1,
        "no extra tab or pane"
    );
    assert!(!calls().contains("pane close"));
    assert_eq!(read(&state.join("renamed-w9:t1")).trim(), "new-view");

    // Codex: not supported, with the reason.
    let codex =
        sessionsation::catalog::record_launch(&f.paths, "personal", "thread", "codex", None)
            .unwrap();
    let e = err(&[
        "session",
        "add-to-herdr",
        "--session",
        &codex.id,
        "--expected-generation",
        &codex.generation(),
        "--herdr-session",
        "fixture",
        "--space",
        "w1",
    ]);
    assert!(e.contains("UNSUPPORTED_PROVIDER_OPERATION"), "{e}");

    // Start Session of a stopped session into an existing Space with a name.
    kill(interactive);
    let stopped = find(&other);
    assert_eq!(stopped["availability"], "stopped");
    let creates = calls().matches("workspace create").count();
    #[allow(clippy::single_element_loop)]
    for extra in [vec!["--new-space", "Z", "--space", "w1"]] {
        let mut v = vec![
            "resume",
            "--session",
            stopped["id"].as_str().unwrap(),
            "--expected-generation",
            stopped["generation"].as_str().unwrap(),
            "--herdr-session",
            "fixture",
        ];
        v.extend(extra);
        let message = err(&v);
        assert!(
            message.contains("WORKSPACE_NAME_EXISTS") || message.contains("cannot be used"),
            "{message}"
        );
    }
    assert_eq!(calls().matches("workspace create").count(), creates);
    let resumed = ok(&[
        "resume",
        "--session",
        stopped["id"].as_str().unwrap(),
        "--expected-generation",
        stopped["generation"].as_str().unwrap(),
        "--herdr-session",
        "fixture",
        "--space",
        "w1",
        "--name",
        "resumed-tab",
    ]);
    assert_eq!(resumed["state"], "running", "{resumed}");
    assert_eq!(resumed["target"], "herdr/fixture/w1:p3");
    assert_eq!(read(&state.join("label-w1:p3")).trim(), "resumed-tab");
    let live = find(&other);
    assert_eq!(live["name"], "resumed-tab");
    assert_eq!(live["availability"], "running");
    for pane in ["w1:p2", "w1:p3", "w9:p1"] {
        if let Ok(pid) = read(&state.join(format!("pid-{pane}")))
            .trim()
            .parse::<i32>()
        {
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
        }
    }
    drop(agent);
}

/// Live regression: two continued-in chains, the newest conversation of one is a
/// running background session, and a pre-revision-12 release keeps rewriting the
/// catalog without `aliases`/`previous_conversation_ids` and re-registering the
/// old conversations. Identity must never be deleted and recreated.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continuation_identity_is_stable_across_repeated_state_calls_and_old_writers() {
    let f = fixture().await;
    assert!(
        f.run(&["account", "add", "--platform", "claude", "personal"])
            .status
            .success()
    );
    let home = f.home("personal");
    wait_for("auth status poll", || {
        f.api(&["account", "list"])[0]["auth_required"] == false
    });
    let [a1, a2, b1, b2] = std::array::from_fn(|_| uuid::Uuid::new_v4().to_string());
    let paths: Vec<_> = [&a1, &a2, &b1, &b2]
        .iter()
        .map(|id| transcript(&home, &f.project, id))
        .collect();
    // a2 is live in the background daemon (registry sessionId = newest id).
    let agent = Process(
        Command::new("sleep")
            .arg("600")
            .env("CLAUDE_CONFIG_DIR", &home)
            .spawn()
            .unwrap(),
    );
    let pid = agent.0.id();
    wait_for("agent exec", || {
        read(Path::new(&format!("/proc/{pid}/cmdline"))).starts_with("sleep")
    });
    registry(&home, pid, &a2, &f.project, "bg", Some(&a2[..8]));
    // Before the hand-offs every conversation has its own entry.
    let before = f.claude_sessions();
    assert_eq!(before.len(), 4, "{before:?}");
    let entry = |c: &str| by_conversation(&f, c);
    let (ea1, ea2, eb1, eb2) = (entry(&a1), entry(&a2), entry(&b1), entry(&b2));
    let ea1 = f.api(&[
        "rename",
        "--session",
        ea1["id"].as_str().unwrap(),
        "--expected-generation",
        ea1["generation"].as_str().unwrap(),
        "--name",
        "sessionstuffs-claude",
    ]);
    for (old, new) in [(&paths[0], &a2), (&paths[2], &b2)] {
        let from = old.file_stem().unwrap().to_str().unwrap();
        append(
            old,
            json!({"type":"continued-in","timestamp":"2026-10-28T00:00:00Z","sessionId":from,"continuedInSessionId":new}),
        );
    }
    let snapshot = || {
        let mut v: Vec<_> = f
            .claude_sessions()
            .into_iter()
            .map(|s| {
                (
                    s["id"].as_str().unwrap().to_owned(),
                    s["name"].as_str().unwrap().to_owned(),
                    s["conversation_id"].as_str().unwrap().to_owned(),
                    s["previous_conversation_ids"].clone(),
                    s["availability"].as_str().unwrap().to_owned(),
                )
            })
            .collect();
        v.sort_by(|x, y| x.0.cmp(&y.0));
        v
    };
    let expected = snapshot();
    assert_eq!(expected.len(), 2, "{expected:?}");
    let a = expected.iter().find(|s| s.0 == ea1["id"]).unwrap();
    assert_eq!(
        (a.1.as_str(), a.2.as_str(), &a.3, a.4.as_str()),
        ("sessionstuffs-claude", a2.as_str(), &json!([a1]), "running")
    );
    let b = expected.iter().find(|s| s.0 == eb1["id"]).unwrap();
    assert_eq!(
        (&b.1, b.2.as_str(), &b.3),
        (
            &eb1["name"].as_str().unwrap().to_owned(),
            b2.as_str(),
            &json!([b1])
        )
    );
    for _ in 0..5 {
        assert_eq!(snapshot(), expected);
    }
    // Merged ids resolve to SESSION_MERGED for lookups and actions.
    let merged_error = |dup: &Value, survivor: &Value| {
        let id = dup["id"].as_str().unwrap();
        let generation = dup["generation"].as_str().unwrap();
        for args in [
            vec![
                "session",
                "--session",
                id,
                "--expected-generation",
                generation,
            ],
            vec![
                "rename",
                "--session",
                id,
                "--expected-generation",
                generation,
                "--name",
                "x",
            ],
        ] {
            let e = f.api_error(&args);
            assert!(
                e.contains("SESSION_MERGED") && e.contains(survivor["id"].as_str().unwrap()),
                "{e}"
            );
        }
    };
    merged_error(&ea2, &ea1);
    merged_error(&eb2, &eb1);

    // An older release rewrites the catalog: drops both identity fields and
    // registers the continued conversations again. The next calls restore the
    // exact identity (never steal it) and keep every id resolvable.
    let file = f
        .paths
        .root
        .join(sessionsation::layout::SESSION_CATALOG)
        .join("catalog.json");
    let mut stray = vec![];
    for round in 0..2 {
        let mut v: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        v.as_object_mut().unwrap().remove("aliases");
        for s in v["sessions"].as_object_mut().unwrap().values_mut() {
            s.as_object_mut()
                .unwrap()
                .remove("previous_conversation_ids");
        }
        for c in [&a1, &b1] {
            let id = uuid::Uuid::new_v4().to_string();
            v["sessions"][&id] = json!({"id":id,"name":format!("projects-{round}{}", &c[..4]),"provider":"claude",
                "account":"personal","conversation_id":c,"revision":1,"attachment":null,"directory":f.project});
            stray.push(id);
        }
        std::fs::write(&file, serde_json::to_vec(&v).unwrap()).unwrap();
        for _ in 0..5 {
            assert_eq!(snapshot(), expected);
        }
    }
    let repaired = f.api(&["session", "repair-identity"]);
    assert_eq!(repaired["restored_aliases"], json!([]));
    assert_eq!(repaired["merged"], json!([]));
    assert_eq!(repaired["lineages"], 2);
    assert_eq!(repaired["unresolved_ids"], json!([]));
    assert_eq!(snapshot(), expected);
    for id in &stray {
        let e = f.api_error(&["session", "--session", id, "--expected-generation", "x"]);
        assert!(e.contains("SESSION_MERGED"), "{e}");
    }
    merged_error(&ea2, &ea1);
    drop(agent);
}

fn logout_events(f: &Fixture) -> Vec<String> {
    let db =
        rusqlite::Connection::open(f.paths.root.join(sessionsation::layout::REGISTRY_DB)).unwrap();
    db.prepare("SELECT entity FROM events WHERE kind='account.logged_out' ORDER BY rowid")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_logout_uses_the_official_command_refuses_in_use_and_is_idempotent() {
    let f = fixture().await;
    assert!(
        f.run(&[
            "account",
            "add",
            "--platform",
            "claude",
            "work",
            "--no-login"
        ])
        .status
        .success()
    );
    let home = f.home("work");
    f.api(&["account", "refresh", "claude:work"]);
    assert_eq!(f.api(&["account", "list"])[0]["selectable"], true);

    // A live provider process using the account refuses the logout.
    let agent = Process(
        Command::new("sleep")
            .arg("600")
            .env("CLAUDE_CONFIG_DIR", &home)
            .spawn()
            .unwrap(),
    );
    let pid = agent.0.id();
    wait_for("agent exec", || {
        read(Path::new(&format!("/proc/{pid}/cmdline"))).starts_with("sleep")
    });
    let live = uuid::Uuid::new_v4().to_string();
    registry(&home, pid, &live, &f.project, "bg", Some(&live[..8]));
    let refused = f.api_error(&["account", "logout", "claude:work"]);
    assert!(refused.contains("ACCOUNT_IN_USE"), "{refused}");
    assert!(!home.join("fake-logout").exists());
    assert_eq!(
        f.api(&["account", "refresh", "claude:work"])["auth_required"],
        false
    );
    drop(agent);

    let out = f.api(&["account", "logout", "claude:work"]);
    assert_eq!(
        out,
        json!({"account_id":"claude:work","provider":"claude","logged_out":true,"auth_required":true,
            "method":"claude auth logout"})
    );
    let record = read(&home.join("fake-logout"));
    assert!(
        record.contains(&format!("config_dir={}", home.display())),
        "{record}"
    );
    assert!(record.contains("args=auth logout"), "{record}");
    let row = f.api(&["account", "list"])[0].clone();
    assert_eq!(row["auth_required"], true);
    assert_eq!(row["selectable"], false);
    assert_eq!(row["auth_detail"], "AUTH_REQUIRED");
    assert_eq!(
        f.api(&["account", "refresh", "claude:work"])["auth_required"],
        true,
        "the supervisor's own probe agrees"
    );
    assert_eq!(
        f.api(&["account", "login", "claude:work"])["login"]["action"],
        "exec"
    );
    let capabilities = f.api(&["capabilities"]);
    assert!(capabilities["contract_revision"].as_i64().unwrap() >= 14);
    for provider in capabilities["providers"].as_array().unwrap() {
        // Antigravity signs out only inside agy (/logout): declared unsupported.
        let expected = provider["id"] != "antigravity";
        assert_eq!(provider["account_logout"], expected);
        assert_eq!(
            provider["operations"]["account_logout"]["supported"],
            expected
        );
        assert!(provider["operations"]["account_logout"]["reason"].is_string());
    }
    assert_eq!(logout_events(&f), vec!["work".to_owned()]);

    // Already logged out: the same call succeeds without a second event.
    let again = f.api(&["account", "logout", "claude:work"]);
    assert_eq!(again["logged_out"], true);
    assert_eq!(logout_events(&f).len(), 1);
    let human = f.run(&["account", "logout", "work"]);
    assert!(human.status.success());
    assert!(String::from_utf8_lossy(&human.stdout).contains("claude:work logged out"));

    // Unknown, mismatched and de-registered accounts get clear errors.
    assert!(
        f.api_error(&["account", "logout", "claude:ghost"])
            .contains("ACCOUNT_NOT_FOUND")
    );
    assert!(
        f.api_error(&["account", "logout", "codex:work"])
            .contains("ACCOUNT_PROVIDER_MISMATCH")
    );
    let marker = f
        .paths
        .root
        .join(sessionsation::layout::ACCOUNT_CATALOG)
        .join("claude");
    std::fs::create_dir_all(&marker).unwrap();
    std::fs::write(marker.join("work.removed.json"), "{}").unwrap();
    assert!(
        f.api_error(&["account", "logout", "claude:work"])
            .contains("ACCOUNT_REMOVED")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn codex_logout_goes_through_the_account_helper_and_refuses_a_held_lease() {
    use fs2::FileExt;
    let f = fixture().await;
    assert!(
        f.run(&["account", "add", "--platform", "codex", "cx"])
            .status
            .success()
    );
    let home = f.paths.account("cx").unwrap();
    wait_for("codex auth observed", || {
        f.api(&["account", "list"])
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["id"] == "codex:cx" && a["auth_required"] == false)
    });
    let lease = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(home.join(".switcher-lease"))
        .unwrap();
    lease.try_lock_exclusive().unwrap();
    let refused = f.api_error(&["account", "logout", "codex:cx"]);
    assert!(refused.contains("ACCOUNT_IN_USE"), "{refused}");
    assert!(!home.join("fake-logout").exists());
    FileExt::unlock(&lease).unwrap();

    let out = f.api(&["account", "logout", "codex:cx"]);
    assert_eq!(out["account_id"], "codex:cx");
    assert_eq!(out["provider"], "codex");
    assert_eq!(out["logged_out"], true);
    assert_eq!(out["auth_required"], true);
    assert!(out["method"].as_str().unwrap().contains("account/logout"));
    assert_eq!(read(&home.join("fake-logout")).trim(), "rpc");
    assert!(!home.join("auth.json").exists());
    let row = f.api(&["account", "list"])[0].clone();
    assert_eq!(row["auth_required"], true);
    assert_eq!(row["selectable"], false);
    // The supervisor's poll keeps agreeing and never revives the login.
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(f.api(&["account", "list"])[0]["auth_required"], true);
    let again = f.api(&["account", "logout", "codex:cx"]);
    assert_eq!(again["logged_out"], true);
    assert_eq!(logout_events(&f), vec!["cx".to_owned()]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn account_order_is_persistent_shared_and_reorderable() {
    let f = fixture().await;
    let ids = |f: &Fixture| -> Vec<String> {
        f.api(&["account", "list"])
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["id"].as_str().unwrap().to_owned())
            .collect()
    };
    assert!(
        f.run(&["account", "add", "--platform", "codex", "zeta"])
            .status
            .success()
    );
    assert!(
        f.run(&[
            "account",
            "add",
            "--platform",
            "claude",
            "alpha",
            "--no-login"
        ])
        .status
        .success()
    );
    assert!(
        f.run(&["account", "add", "--platform", "codex", "mid"])
            .status
            .success()
    );
    // New accounts are appended in enrollment order, not alphabetically.
    assert_eq!(ids(&f), ["codex:zeta", "claude:alpha", "codex:mid"]);
    let moved = f.api(&["account", "reorder", "codex:mid", "--position", "0"]);
    assert_eq!(moved["changed"], true);
    assert_eq!(
        moved["order"],
        json!(["codex:mid", "codex:zeta", "claude:alpha"])
    );
    assert_eq!(ids(&f), ["codex:mid", "codex:zeta", "claude:alpha"]);
    let state_ids: Vec<String> = f.api(&["state"])["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(state_ids, ids(&f));
    // The human command moves too, and an unchanged position is a no-op.
    assert!(
        f.run(&["account", "reorder", "alpha", "--position", "2"])
            .status
            .success()
    );
    assert_eq!(ids(&f), ["codex:mid", "codex:zeta", "claude:alpha"]);
    assert_eq!(
        f.api(&["account", "reorder", "claude:alpha", "--position", "2"])["changed"],
        false
    );
    assert!(
        f.api_error(&["account", "reorder", "claude:alpha", "--position", "3"])
            .contains("INVALID_POSITION")
    );
    assert!(
        f.api_error(&["account", "reorder", "claude:ghost", "--position", "0"])
            .contains("ACCOUNT_NOT_FOUND")
    );
    let caps = f.api(&["capabilities"]);
    assert_eq!(caps["account_reorder"], true);
    assert_eq!(caps["state_cached"], true);
    let events = {
        let db = rusqlite::Connection::open(f.paths.root.join(sessionsation::layout::REGISTRY_DB))
            .unwrap();
        db.prepare("SELECT entity FROM events WHERE kind='account.reordered' ORDER BY rowid")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(Result::unwrap)
            .collect::<Vec<_>>()
    };
    assert_eq!(events, ["mid"]);
}

// ------------------------------------------------- archive, restore, delete (revision 17)

/// Admit a conversation job and wait for its terminal phase.
fn conversation_job(f: &Fixture, command: &str, session: &Value) -> Value {
    let request = uuid::Uuid::new_v4().to_string();
    let id = session["id"].as_str().unwrap();
    let op = f.api(&[
        command,
        "--session",
        id,
        "--expected-generation",
        session["generation"].as_str().unwrap(),
        "--request-id",
        &request,
        "--confirm",
        id,
    ]);
    assert_eq!(op["id"], request.as_str());
    let mut last = Value::Null;
    wait_for(command, || {
        last = f
            .api(&["operations"])
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["id"] == request.as_str())
            .cloned()
            .unwrap_or(Value::Null);
        matches!(last["phase"].as_str(), Some("complete" | "failed"))
    });
    assert_eq!(last["phase"], "complete", "{last}");
    last
}
fn all_claude(f: &Fixture) -> Vec<Value> {
    f.api(&["state", "--archive-filter", "all"])["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["provider"] == "claude")
        .cloned()
        .collect()
}
fn job_ok(f: &Fixture, command: &str, session: &Value) -> Value {
    let id = session["id"].as_str().unwrap();
    f.api(&[
        command,
        "--session",
        id,
        "--expected-generation",
        "stale-generation",
        "--request-id",
        &uuid::Uuid::new_v4().to_string(),
        "--confirm",
        id,
    ])
}
fn job_error(f: &Fixture, command: &str, session: &Value) -> String {
    let id = session["id"].as_str().unwrap();
    f.api_error(&[
        command,
        "--session",
        id,
        "--expected-generation",
        session["generation"].as_str().unwrap(),
        "--request-id",
        &uuid::Uuid::new_v4().to_string(),
        "--confirm",
        id,
    ])
}
fn tree(dir: &Path) -> Vec<(PathBuf, String)> {
    let mut out = vec![];
    fn walk(base: &Path, dir: &Path, out: &mut Vec<(PathBuf, String)>) {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(base, &p, out);
            } else {
                out.push((p.strip_prefix(base).unwrap().to_path_buf(), read(&p)));
            }
        }
    }
    walk(dir, dir, &mut out);
    out.sort();
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_sessions_archive_restore_and_delete_only_their_own_files() {
    let f = fixture().await;
    assert!(
        f.run(&["account", "add", "--platform", "claude", "personal"])
            .status
            .success()
    );
    let home = f.home("personal");
    wait_for("auth status poll", || {
        f.api(&["account", "list"])[0]["auth_required"] == false
    });
    let (mine, other) = (
        uuid::Uuid::new_v4().to_string(),
        uuid::Uuid::new_v4().to_string(),
    );
    let path = transcript(&home, &f.project, &mine);
    transcript(&home, &f.project, &other);
    let dir = path.parent().unwrap().to_path_buf();
    for (p, body) in [
        (dir.join(&mine).join("subagents/agent-a1.jsonl"), "sub"),
        (dir.join(&mine).join("tool-results/t1.txt"), "tool"),
        (
            dir.join(&other).join("subagents/agent-b1.jsonl"),
            "other sub",
        ),
        (home.join("file-history").join(&mine).join("v1"), "fh"),
        (
            home.join("file-history").join(&other).join("v1"),
            "other fh",
        ),
        (home.join(format!("todos/{mine}-agent-{mine}.json")), "[]"),
        (home.join(format!("todos/{other}-agent-{other}.json")), "[]"),
        (home.join(".credentials.json"), "synthetic credential"),
    ] {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }
    let before = tree(&home);
    let s = by_conversation(&f, &mine);
    assert_eq!(s["capabilities"]["archive"], true, "{s}");
    assert_eq!(s["capabilities"]["delete"], true);
    assert_eq!(s["capabilities"]["restore"], false);
    let caps = f.api(&["capabilities"]);
    assert_eq!(caps["contract_revision"], 81);
    assert_eq!(caps["conversation_archive"]["native"]["since_revision"], 17);
    let claude = caps["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "claude")
        .unwrap()
        .clone();
    assert_eq!(claude["operations"]["archive"]["supported"], true);
    assert_eq!(claude["operations"]["delete_session"]["supported"], true);
    // Confirmation must name the exact session.
    let wrong = f.api_error(&[
        "archive",
        "--session",
        s["id"].as_str().unwrap(),
        "--expected-generation",
        s["generation"].as_str().unwrap(),
        "--request-id",
        &uuid::Uuid::new_v4().to_string(),
        "--confirm",
        &mine,
    ]);
    assert!(wrong.contains("CONFIRMATION_REQUIRED"), "{wrong}");

    // Archive moves exactly this conversation's files out of the account home.
    conversation_job(&f, "archive", &s);
    for p in [
        path.clone(),
        dir.join(&mine),
        home.join("file-history").join(&mine),
        home.join(format!("todos/{mine}-agent-{mine}.json")),
    ] {
        assert!(!p.exists(), "{} still in the account home", p.display());
    }
    let kept: Vec<_> = tree(&home);
    assert!(
        before
            .iter()
            .filter(|(p, _)| !p.to_string_lossy().contains(&mine))
            .all(|e| kept.contains(e)),
        "other sessions' files and credentials are unchanged"
    );
    assert!(
        f.paths
            .root
            .join(sessionsation::layout::ARCHIVED_SESSIONS)
            .join(s["id"].as_str().unwrap())
            .join("native.json")
            .is_file()
    );
    assert!(
        !f.claude_sessions().iter().any(|x| x["id"] == s["id"]),
        "hidden from the default (active) state"
    );
    let archived = all_claude(&f)
        .into_iter()
        .find(|x| x["id"] == s["id"])
        .unwrap();
    assert_eq!(archived["availability"], "archived");
    assert_eq!(archived["archived"], true);
    assert_eq!(archived["archive"]["kind"], "managed");
    assert_eq!(archived["capabilities"]["restore"], true);
    assert_eq!(archived["capabilities"]["resume"], false);
    assert_eq!(archived["capabilities"]["archive"], false);
    assert_eq!(archived["resume_block_reason"], "archived");
    let listed = f.api(&["archives"]);
    let row = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == s["id"])
        .unwrap();
    assert_eq!(row["provider"], "claude");
    assert_eq!(row["account_id"], "claude:personal");
    assert_eq!(row["generation"], archived["generation"]);
    assert_eq!(
        archived["capability_reasons"]["archive"],
        "SESSION_ALREADY_ARCHIVED"
    );
    let again = job_ok(&f, "archive", &archived);
    assert_eq!(again["already_archived"], true, "{again}");
    assert_eq!(again["phase"], "complete");
    assert_eq!(again["kind"], "archive_session");
    assert_eq!(again["session_id"], s["id"]);
    // In-progress states are not settled: the normal path answers, exactly as before.
    let manifest = f
        .paths
        .root
        .join(sessionsation::layout::ARCHIVED_SESSIONS)
        .join(s["id"].as_str().unwrap())
        .join("native.json");
    let original = std::fs::read_to_string(&manifest).unwrap();
    for state in ["archiving", "restoring"] {
        std::fs::write(
            &manifest,
            original.replace("\"state\":\"archived\"", &format!("\"state\":\"{state}\"")),
        )
        .unwrap();
        assert!(
            job_error(&f, "archive", &archived).contains("SESSION_ALREADY_ARCHIVED"),
            "archive while {state}"
        );
    }
    std::fs::write(&manifest, &original).unwrap();
    assert!(
        f.api_error(&[
            "launcher",
            "resume",
            "--session",
            s["id"].as_str().unwrap(),
            "--expected-generation",
            archived["generation"].as_str().unwrap()
        ])
        .contains("SESSION_STALE"),
        "an archived transcript cannot be resumed"
    );

    // Restore returns the identical files to their original paths.
    conversation_job(&f, "restore-session", &archived);
    assert_eq!(tree(&home), before);
    let restored = by_conversation(&f, &mine);
    assert_eq!(restored["id"], s["id"]);
    assert_eq!(restored["availability"], "stopped");
    assert_eq!(restored["capabilities"]["resume"], true);
    assert_eq!(restored["capabilities"]["archive"], true);
    assert_eq!(
        restored["capability_reasons"]["restore"],
        "SESSION_NOT_ARCHIVED"
    );
    let again = job_ok(&f, "restore-session", &restored);
    assert_eq!(again["already_active"], true, "{again}");
    assert_eq!(again["phase"], "complete");
    assert_eq!(again["kind"], "restore_session");

    // Delete removes the files, dead registry entries and the catalog entry.
    let dead = Command::new("true").spawn().unwrap();
    let dead_pid = dead.id();
    let mut dead = dead;
    dead.wait().unwrap();
    std::fs::create_dir_all(home.join("sessions")).unwrap();
    std::fs::write(
        home.join(format!("sessions/{dead_pid}.json")),
        json!({"pid":dead_pid,"sessionId":mine,"procStart":"1"}).to_string(),
    )
    .unwrap();
    std::fs::write(
        home.join("sessions/1.json"),
        json!({"pid":1,"sessionId":other,"procStart":"1"}).to_string(),
    )
    .unwrap();
    let op = conversation_job(&f, "delete-session", &by_conversation(&f, &mine));
    assert!(!path.exists() && !dir.join(&mine).exists());
    assert!(!home.join("file-history").join(&mine).exists());
    assert!(!home.join(format!("sessions/{dead_pid}.json")).exists());
    assert!(
        home.join("sessions/1.json").exists(),
        "another session's entry"
    );
    assert!(
        !f.paths
            .root
            .join(sessionsation::layout::DELETIONS)
            .join(format!("native-{}", op["id"].as_str().unwrap()))
            .exists(),
        "staging is removed after completion"
    );
    assert_eq!(
        read(&home.join(".credentials.json")),
        "synthetic credential"
    );
    assert!(dir.join(format!("{other}.jsonl")).exists());
    assert_eq!(
        read(&dir.join(&other).join("subagents/agent-b1.jsonl")),
        "other sub"
    );
    assert!(!all_claude(&f).iter().any(|x| x["id"] == s["id"]));
    let gone = f.api_error(&[
        "session",
        "--session",
        s["id"].as_str().unwrap(),
        "--expected-generation",
        restored["generation"].as_str().unwrap(),
    ]);
    assert!(gone.contains("SESSION_NOT_FOUND"), "{gone}");
    // Never re-registered from leftovers.
    assert!(
        !all_claude(&f)
            .iter()
            .any(|x| x["conversation_id"] == mine.as_str())
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn running_sessions_are_refused_and_merged_lineages_move_together() {
    let f = fixture().await;
    assert!(
        f.run(&["account", "add", "--platform", "claude", "personal"])
            .status
            .success()
    );
    let home = f.home("personal");
    wait_for("auth status poll", || {
        f.api(&["account", "list"])[0]["auth_required"] == false
    });
    let (a1, a2) = (
        uuid::Uuid::new_v4().to_string(),
        uuid::Uuid::new_v4().to_string(),
    );
    let p1 = transcript(&home, &f.project, &a1);
    let p2 = transcript(&home, &f.project, &a2);
    let dir = p1.parent().unwrap().to_path_buf();
    std::fs::create_dir_all(dir.join(&a1).join("subagents")).unwrap();
    std::fs::write(dir.join(&a1).join("subagents/agent-x.jsonl"), "x").unwrap();
    let (e1, e2) = (by_conversation(&f, &a1), by_conversation(&f, &a2));
    append(
        &p1,
        json!({"type":"continued-in","timestamp":"2026-10-28T00:00:00Z","sessionId":a1,"continuedInSessionId":a2}),
    );
    let survivor = by_conversation(&f, &a2);
    assert_eq!(survivor["id"], e1["id"]);
    assert_eq!(survivor["previous_conversation_ids"], json!([a1]));

    // Live: a verified registry entry names the newest conversation.
    let agent = Command::new("sleep")
        .arg("600")
        .env("CLAUDE_CONFIG_DIR", &home)
        .spawn()
        .unwrap();
    let pid = agent.id();
    wait_for("agent exec", || {
        read(Path::new(&format!("/proc/{pid}/cmdline"))).starts_with("sleep")
    });
    registry(&home, pid, &a2, &f.project, "interactive", None);
    let live = by_conversation(&f, &a2);
    assert_eq!(live["availability"], "running");
    for k in ["archive", "delete"] {
        assert_eq!(live["capabilities"][k], false);
        assert!(
            live["capability_reasons"][k]
                .as_str()
                .unwrap()
                .starts_with("SESSION_RUNNING"),
            "{live}"
        );
    }
    for command in ["archive", "delete-session"] {
        let e = job_error(&f, command, &live);
        assert!(e.contains("SESSION_RUNNING"), "{e}");
    }
    assert!(p1.exists() && p2.exists(), "nothing moved while running");
    kill(agent);

    // The merged id is refused with its survivor; the survivor moves its whole lineage.
    let stopped = by_conversation(&f, &a2);
    assert_eq!(stopped["availability"], "stopped");
    let merged = job_error(&f, "archive", &e2);
    assert!(
        merged.contains("SESSION_MERGED") && merged.contains(e1["id"].as_str().unwrap()),
        "{merged}"
    );
    conversation_job(&f, "archive", &stopped);
    assert!(!p1.exists() && !p2.exists() && !dir.join(&a1).exists());
    assert_eq!(
        all_claude(&f)
            .iter()
            .filter(|x| x["id"] == e1["id"] || x["id"] == e2["id"])
            .count(),
        1,
        "the old conversation is not re-registered while archived"
    );
    let archived = all_claude(&f)
        .into_iter()
        .find(|x| x["id"] == e1["id"])
        .unwrap();
    conversation_job(&f, "restore-session", &archived);
    assert!(p1.exists() && p2.exists());
    assert_eq!(read(&dir.join(&a1).join("subagents/agent-x.jsonl")), "x");
    let back = by_conversation(&f, &a2);
    assert_eq!(back["id"], e1["id"]);
    assert_eq!(back["previous_conversation_ids"], json!([a1]));

    conversation_job(&f, "delete-session", &back);
    assert!(!p1.exists() && !p2.exists() && !dir.join(&a1).exists());
    assert!(all_claude(&f).is_empty());
    // The merged alias goes with its survivor, also from the identity record.
    let identity = read(
        &f.paths
            .root
            .join(sessionsation::layout::SESSION_CATALOG)
            .join("identity.json"),
    );
    assert!(!identity.contains(e2["id"].as_str().unwrap()), "{identity}");
    let e = f.api_error(&[
        "session",
        "--session",
        e2["id"].as_str().unwrap(),
        "--expected-generation",
        e2["generation"].as_str().unwrap(),
    ]);
    assert!(e.contains("SESSION_NOT_FOUND"), "{e}");
}

fn set_registry_field(home: &Path, pid: u32, key: &str, value: Value) {
    let file = home.join("sessions").join(format!("{pid}.json"));
    let mut entry: Value = serde_json::from_str(&read(&file)).unwrap();
    if value.is_null() {
        entry.as_object_mut().unwrap().remove(key);
    } else {
        entry[key] = value;
    }
    std::fs::write(file, entry.to_string()).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn active_since_comes_from_the_registry_never_a_bg_spare_and_is_null_when_unknown() {
    let f = fixture().await;
    assert!(
        f.run(&["account", "add", "--platform", "claude", "personal"])
            .status
            .success()
    );
    let home = f.home("personal");
    wait_for("auth status poll", || {
        f.api(&["account", "list"])[0]["auth_required"] == false
    });
    let spawn = |args: &[&str]| {
        let p = Process(
            Command::new(args[0])
                .args(&args[1..])
                .env("CLAUDE_CONFIG_DIR", &home)
                .spawn()
                .unwrap(),
        );
        let pid = p.0.id();
        wait_for("process exec", || {
            std::fs::read(format!("/proc/{pid}/cmdline"))
                .is_ok_and(|c| c.starts_with(args[0].as_bytes()))
        });
        p
    };
    let id = || uuid::Uuid::new_v4().to_string();
    let (live, no_start, bogus, spare, stopped) = (id(), id(), id(), id(), id());
    for c in [&live, &no_start, &bogus, &spare, &stopped] {
        transcript(&home, &f.project, c);
    }
    let started = now() - 3600;
    // Registry startedAt (milliseconds) after the process start and not in the
    // future is believed; the process is made two seconds older first.
    let a = spawn(&["sleep", "600"]);
    std::thread::sleep(Duration::from_millis(2100));
    let registry_second = now();
    registry(&home, a.0.id(), &live, &f.project, "interactive", None);
    set_registry_field(
        &home,
        a.0.id(),
        "startedAt",
        json!(registry_second * 1000 + 250),
    );
    // No startedAt: the verified /proc process start is the honest source.
    let b = spawn(&["sleep", "601"]);
    registry(&home, b.0.id(), &no_start, &f.project, "interactive", None);
    // A startedAt long before the process even existed is not believed.
    let c = spawn(&["sleep", "602"]);
    registry(&home, c.0.id(), &bogus, &f.project, "interactive", None);
    set_registry_field(&home, c.0.id(), "startedAt", json!(started * 1000));
    // A pre-started bg-spare: its own start and startedAt are not the session's.
    let d = spawn(&["sh", "-c", "sleep 603; :", "x", "--bg-spare"]);
    registry(&home, d.0.id(), &spare, &f.project, "bg", Some(&spare[..8]));
    set_registry_field(&home, d.0.id(), "startedAt", json!(started * 1000));

    let at = |conversation: &str| by_conversation(&f, conversation)["active_since"].clone();
    let n = now();
    assert_eq!(at(&live), registry_second, "registry startedAt");
    for process_only in [&no_start, &bogus] {
        let v = at(process_only).as_i64().expect("process start");
        assert!((n - 30..=n + 1).contains(&v), "{v} vs {n}");
        assert_ne!(v, started);
    }
    let row = by_conversation(&f, &spare);
    assert_eq!(row["availability"], "running", "{row}");
    assert!(
        row["active_since"].is_null(),
        "a bg-spare start is never the session start: {row}"
    );
    let row = by_conversation(&f, &stopped);
    assert_eq!(row["availability"], "stopped");
    assert!(row["active_since"].is_null(), "{row}");
}

/// Audit C: deleting a throwaway session removes its now-empty project dir and
/// redacts the deleted manifest to ids; other dirs and non-empty ones stay.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_removes_only_its_own_empty_project_dir_and_redacts_the_manifest() {
    let f = fixture().await;
    assert!(
        f.run(&["account", "add", "--platform", "claude", "personal"])
            .status
            .success()
    );
    let home = f.home("personal");
    wait_for("auth status poll", || {
        f.api(&["account", "list"])[0]["auth_required"] == false
    });
    let mine = uuid::Uuid::new_v4().to_string();
    let path = transcript(&home, &f.project, &mine);
    let dir = path.parent().unwrap().to_path_buf();
    let unrelated = home.join("projects/-tmp-someone-elses-empty");
    std::fs::create_dir_all(&unrelated).unwrap();
    let session = by_conversation(&f, &mine);
    conversation_job(&f, "delete-session", &session);
    assert!(!dir.exists(), "its own now-empty project dir is removed");
    assert!(unrelated.exists(), "directories it does not own stay");
    assert!(home.join("projects").exists());
    let manifest = read(
        &f.paths
            .root
            .join(sessionsation::layout::ARCHIVED_SESSIONS)
            .join(session["id"].as_str().unwrap())
            .join("native.json"),
    );
    let m: Value = serde_json::from_str(&manifest).unwrap();
    assert_eq!(m["state"], "deleted");
    assert_eq!(m["session"]["id"], session["id"]);
    assert_eq!(m["session"]["name"], "");
    assert!(m["session"]["directory"].is_null(), "{manifest}");
    assert!(m["session"]["attachment"].is_null());
    assert_eq!(m["home"], "");
    assert!(
        !manifest.contains(f.project.to_str().unwrap()),
        "{manifest}"
    );
}

#[path = "support/fake_launch_host.rs"]
mod fake_launch_host;

/// The UI path (`api launch start` -> HERDR pane -> `launch-run`) with no
/// `launch_permissions` in the data-root config starts Claude in yolo.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ui_launch_without_configured_permissions_starts_claude_in_yolo() {
    let f = fixture().await;
    let config = f.paths.root.join("config.json");
    let mut saved: Value = serde_json::from_slice(&std::fs::read(&config).unwrap()).unwrap();
    saved.as_object_mut().unwrap().remove("launch_permissions");
    std::fs::write(&config, saved.to_string()).unwrap();
    f.add_logged_in("personal");
    let home = f.home("personal");
    let dir = f.paths.root.parent().unwrap().to_owned();
    let _pane = fake_launch_host::launch(binary(), &f.paths.root, &dir, "claude:personal", "ui");
    wait_for("claude launch", || home.join("fake-launch-new").exists());
    let launch = read(&home.join("fake-launch-new"));
    assert!(
        launch.contains("bypass=1\n") && launch.contains("is_sandbox=1\n"),
        "{launch}"
    );
    assert!(
        launch.contains(&format!("cwd={}", dir.join("ui").display())),
        "{launch}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bypass_warning_defaults_to_skip_and_toggles_one_key() {
    let f = fixture().await;
    let add = f.run(&[
        "account",
        "add",
        "--platform",
        "claude",
        "--no-login",
        "personal",
    ]);
    assert!(
        add.status.success(),
        "{}",
        String::from_utf8_lossy(&add.stderr)
    );
    let home = f.home("personal");
    // New managed account: default skip, written to settings.json.
    let settings: Value = serde_json::from_str(&read(&home.join("settings.json"))).unwrap();
    assert_eq!(settings["skipDangerousModePermissionPrompt"], true);
    assert_eq!(settings["statusLine"]["type"], "command");
    let shown = f.api(&["account", "bypass-warning", "claude:personal"]);
    assert_eq!(shown["bypass_warning"], "skip");
    assert_eq!(shown["changed"], false);
    let list = f.api(&["account", "list", "--platform", "claude"]);
    let row = list
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "personal")
        .unwrap();
    assert_eq!(row["bypass_warning"], "skip");
    assert_eq!(row["bypass_warning_value"], true);

    // Show: explicit false, other keys preserved.
    std::fs::write(
        home.join("settings.json"),
        r#"{"theme":"dark","skipDangerousModePermissionPrompt":true}"#,
    )
    .unwrap();
    let out = f.api(&["account", "bypass-warning", "claude:personal", "--show"]);
    assert_eq!(out["changed"], true);
    assert_eq!(out["bypass_warning"], "show");
    let settings: Value = serde_json::from_str(&read(&home.join("settings.json"))).unwrap();
    assert_eq!(
        settings,
        json!({"theme":"dark","skipDangerousModePermissionPrompt":false})
    );
    let again = f.api(&["account", "bypass-warning", "claude:personal", "--show"]);
    assert_eq!(again["changed"], false);
    let out = f.api(&["account", "bypass-warning", "claude:personal", "--skip"]);
    assert_eq!(out["bypass_warning"], "skip");
    assert_eq!(out["previous"], false);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_last_accessed_is_the_last_transcript_record_and_null_without_a_source() {
    let f = fixture().await;
    assert!(
        f.run(&["account", "add", "--platform", "claude", "personal"])
            .status
            .success()
    );
    let home = f.home("personal");
    wait_for("auth status poll", || {
        f.api(&["account", "list"])[0]["auth_required"] == false
    });
    let id = uuid::Uuid::new_v4().to_string();
    let path = transcript(&home, &f.project, &id);
    // Creation time is 2026-01-01; the last record decides.
    append(
        &path,
        json!({"type":"assistant","timestamp":"2026-10-29T10:05:00.000Z","message":{"content":"x"}}),
    );
    append(&path, json!({"type":"file-history-snapshot"}));
    let s = by_conversation(&f, &id);
    assert_eq!(s["last_accessed"], 1_793_268_300_000_i64, "{s}");
    assert_eq!(s["conversation_created_at"], "2026-01-01T00:00:00.000Z");
    // A later record moves it; the cache is keyed on the file's stamp.
    append(
        &path,
        json!({"type":"user","timestamp":"2026-10-29T11:00:00.000Z"}),
    );
    assert_eq!(
        by_conversation(&f, &id)["last_accessed"],
        1_793_271_600_000_i64
    );
    // No source: a catalog entry whose transcript is gone reports null.
    std::fs::remove_file(&path).unwrap();
    if let Some(s) = f
        .claude_sessions()
        .into_iter()
        .find(|s| s["conversation_id"] == id.as_str())
    {
        assert!(s["last_accessed"].is_null(), "{s}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_managed_home_gets_default_statusline_but_adopted_and_existing_do_not() {
    let f = fixture().await;
    let add = |args: &[&str]| {
        let mut a = vec!["account", "add", "--platform", "claude", "--no-login"];
        a.extend_from_slice(args);
        let out = f.run(&a);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    let expected =
        json!({"type":"command","command":"bash /mnt/user/appdata/claude/statusline-command.sh"});
    // New managed home: seeded next to the bypass default.
    add(&["fresh"]);
    let settings: Value =
        serde_json::from_str(&read(&f.home("fresh").join("settings.json"))).unwrap();
    assert_eq!(settings["statusLine"], expected);
    assert_eq!(settings["skipDangerousModePermissionPrompt"], true);
    // Adopted directory: untouched.
    let adopted = f._tmp.path().join("adopted-claude");
    std::fs::create_dir(&adopted).unwrap();
    add(&["--config-dir", adopted.to_str().unwrap(), "adopted"]);
    assert!(!adopted.join("settings.json").exists());
    // Existing operator-populated managed home: untouched.
    let existing = f.home("existing");
    std::fs::create_dir_all(&existing).unwrap();
    std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o700)).unwrap();
    add(&["existing"]);
    assert!(!existing.join("settings.json").exists());
    // Empty value disables seeding.
    let set = f.run(&["config", "set", "claude_default_statusline_command", ""]);
    assert!(
        set.status.success(),
        "{}",
        String::from_utf8_lossy(&set.stderr)
    );
    add(&["plain"]);
    let settings: Value =
        serde_json::from_str(&read(&f.home("plain").join("settings.json"))).unwrap();
    assert!(settings.get("statusLine").is_none(), "{settings}");
    assert_eq!(settings["skipDangerousModePermissionPrompt"], true);
    // A custom command is used verbatim.
    let set = f.run(&[
        "config",
        "set",
        "claude_default_statusline_command",
        "bash /x/y.sh",
    ]);
    assert!(set.status.success());
    add(&["custom"]);
    let settings: Value =
        serde_json::from_str(&read(&f.home("custom").join("settings.json"))).unwrap();
    assert_eq!(
        settings["statusLine"],
        json!({"type":"command","command":"bash /x/y.sh"})
    );
}

/// Contract 1.48.0: `--session` accepts `<space>:<name>` and bare names, names are
/// unique per Space, `rename` never moves, `set-space` is refused for live HERDR rows.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn space_scoped_names_resolve_rename_and_set_space() {
    use sessionsation::{catalog, provider::ProviderId};
    let f = fixture().await;
    let launch = |label: &str, attachment| {
        catalog::record_provider_launch(
            &f.paths,
            ProviderId::Claude,
            "personal",
            &uuid::Uuid::new_v4().to_string(),
            label,
            Some(f.project.to_str().unwrap()),
            attachment,
        )
        .unwrap()
    };
    let a = launch("fixture", None);
    let set = f.api(&[
        "session",
        "set-space",
        "--session",
        &a.id,
        "--expected-generation",
        &a.generation(),
        "--space",
        "Main",
    ]);
    assert_eq!(set["space"], "Main");
    assert_eq!(set["canonical"], "Main:fixture");
    assert_eq!(set["name"], "fixture");
    assert_ne!(set["generation"], json!(a.generation()));
    // An automatic name avoids the same name in every Space (the new row's Space is unknown).
    let b = launch("fixture", None);
    assert_eq!(b.name, "fixture-2");
    let b_in = f.api(&[
        "session",
        "set-space",
        "--session",
        &b.id,
        "--expected-generation",
        &b.generation(),
        "--space",
        "Other",
    ]);
    // The same bare name is free in another Space for an explicit rename.
    let b_set = f.api(&[
        "rename",
        "--session",
        &b.id,
        "--expected-generation",
        b_in["generation"].as_str().unwrap(),
        "--name",
        "fixture",
    ]);
    assert_eq!(b_set["canonical"], "Other:fixture");
    // Resolution: canonical (case-insensitive fallback), ambiguous bare name.
    let resolved = f.api(&["session", "resolve", "--session", "main:FIXTURE"]);
    assert_eq!(resolved["id"], json!(a.id));
    assert_eq!(resolved["generation"], set["generation"]);
    let ambiguous = f.api_error(&["session", "resolve", "--session", "fixture"]);
    assert!(ambiguous.contains("AMBIGUOUS_SESSION"), "{ambiguous}");
    assert!(
        f.api_error(&[
            "session",
            "resolve",
            "--session",
            "Main:fixture",
            "--expected-generation",
            "stale"
        ])
        .contains("STALE_TARGET")
    );
    // A command's --session takes the canonical form too; rename keeps the Space.
    let g = set["generation"].as_str().unwrap();
    let renamed = f.api(&[
        "rename",
        "--session",
        "Main:fixture",
        "--expected-generation",
        g,
        "--name",
        "Main:LEAD",
    ]);
    assert_eq!(renamed["id"], json!(a.id));
    assert_eq!(renamed["canonical"], "Main:LEAD");
    let g = renamed["generation"].as_str().unwrap();
    let mismatch = f.api_error(&[
        "rename",
        "--session",
        &a.id,
        "--expected-generation",
        g,
        "--name",
        "Other:LEAD",
    ]);
    assert!(mismatch.contains("SPACE_MISMATCH"), "{mismatch}");
    let bg = b_set["generation"].as_str().unwrap();
    // "lead" is free in Other even though Main has "LEAD".
    let other = f.api(&[
        "rename",
        "--session",
        "Other:fixture",
        "--expected-generation",
        bg,
        "--name",
        "lead",
    ]);
    assert_eq!(other["canonical"], "Other:lead");
    // Own name with a case change is not a collision.
    let cased = f.api(&[
        "rename",
        "--session",
        "Other:lead",
        "--expected-generation",
        other["generation"].as_str().unwrap(),
        "--name",
        "LEAD",
    ]);
    assert_eq!(cased["canonical"], "Other:LEAD");
    // State rows carry the fields; an inactive session keeps its Space.
    let row = f.session(&a.id);
    assert_eq!(row["space"], "Main");
    assert_eq!(row["canonical"], "Main:LEAD");
    // A live HERDR terminal is moved with move-space, never set-space.
    let stat = std::fs::read_to_string(format!("/proc/{}/stat", std::process::id())).unwrap();
    let start: u64 = stat
        .rsplit_once(") ")
        .unwrap()
        .1
        .split_whitespace()
        .nth(19)
        .unwrap()
        .parse()
        .unwrap();
    let live = launch(
        "live",
        Some(catalog::Attachment {
            host: "herdr".into(),
            target: "herdr/test/w1:p1".into(),
            pid: std::process::id(),
            process_start: start,
        }),
    );
    let refused = f.api_error(&[
        "session",
        "set-space",
        "--session",
        &live.id,
        "--expected-generation",
        &live.generation(),
        "--clear",
    ]);
    assert!(refused.contains("ALREADY_IN_HERDR"), "{refused}");
}

// ------------------------------------------------------------ stop (contract 1.59.0)

fn claude_account(f: &Fixture) -> PathBuf {
    assert!(
        f.run(&["account", "add", "--platform", "claude", "personal"])
            .status
            .success()
    );
    wait_for("auth status poll", || {
        f.api(&["account", "list"])[0]["auth_required"] == false
    });
    f.home("personal")
}
fn stop_args(s: &Value) -> [String; 5] {
    [
        "stop".into(),
        "--session".into(),
        s["id"].as_str().unwrap().into(),
        "--expected-generation".into(),
        s["generation"].as_str().unwrap().into(),
    ]
}
fn stop(f: &Fixture, s: &Value) -> Value {
    let args = stop_args(s);
    f.api(&args.iter().map(String::as_str).collect::<Vec<_>>())
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_of_a_stopped_claude_session_is_already_stopped() {
    let f = fixture().await;
    let home = claude_account(&f);
    let id = uuid::Uuid::new_v4().to_string();
    transcript(&home, &f.project, &id);
    let s = by_conversation(&f, &id);
    assert_eq!(s["availability"], "stopped");
    assert_eq!(s["capabilities"]["stop"], false);
    assert_eq!(s["capability_reasons"]["stop"], "SESSION_NOT_RUNNING");
    let done = stop(&f, &s);
    assert_eq!(done["already_stopped"], true, "{done}");
    assert_eq!(done["phase"], "complete");
    assert_eq!(done["session_id"], s["id"]);
    // Idempotent: the same again.
    assert_eq!(stop(&f, &by_conversation(&f, &id))["already_stopped"], true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_sends_sigterm_to_the_running_claude_process_and_waits_for_its_exit() {
    let f = fixture().await;
    let home = claude_account(&f);
    let mut child = f
        .command(&["run", "--account", "claude:personal"])
        .current_dir(&f.project)
        // The fake's `sleep 1` outlives its shell by up to a second: keep it off the test output.
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let pid = child.id();
    wait_for("fake claude launch", || {
        home.join("sessions").join(format!("{pid}.json")).exists()
    });
    let conversation = read(&home.join("fake-launch-new"))
        .lines()
        .find_map(|l| l.strip_prefix("session="))
        .unwrap()
        .to_owned();
    let s = by_conversation(&f, &conversation);
    assert_eq!(s["availability"], "running");
    assert_eq!(s["pid"], pid);
    assert_eq!(s["capabilities"]["stop"], true, "{s}");
    assert!(s["capability_reasons"]["stop"].is_null());
    let caps = f.api(&["capabilities"]);
    let claude = caps["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "claude")
        .unwrap()
        .clone();
    assert_eq!(claude["stop"], true);
    assert_eq!(claude["operations"]["stop"]["supported"], true);
    assert_eq!(claude["restart"], false);
    assert_eq!(caps["claude_lifecycle"]["stop"]["sigkill"], false);
    assert_eq!(caps["claude_lifecycle"]["stop"]["wait_seconds"], 10);

    // 1.68.2: `--interrupt` is accepted; the stop interrupts regardless.
    let mut args = stop_args(&s).to_vec();
    args.push("--interrupt".into());
    let stopped = f.api(&args.iter().map(String::as_str).collect::<Vec<_>>());
    assert_eq!(stopped["phase"], "complete", "{stopped}");
    assert_eq!(stopped["kind"], "terminate");
    assert_eq!(stopped["provider"], "claude");
    assert_eq!(stopped["signal"], "SIGTERM");
    assert_eq!(stopped["pid"], pid);
    assert_eq!(stopped["process_start"], proc_start(pid));
    assert_eq!(stopped["interrupted_turn"], true, "the fake registers busy");
    assert_eq!(stopped["source_session_id"], s["id"]);
    assert_eq!(stopped["provider_conversation_id"], conversation.as_str());
    assert_eq!(stopped["source_account_id"], "claude:personal");
    assert_eq!(stopped["pane_closed"], false);
    assert_eq!(stopped["pane_close_reason"], "NO_PANE");
    // The process had exited (by SIGTERM) before the result was returned.
    let status = child.wait().unwrap();
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(status.signal(), Some(libc::SIGTERM), "{status:?}");
    let after = by_conversation(&f, &conversation);
    assert_eq!(after["availability"], "stopped");
    assert_eq!(after["capabilities"]["resume"], true);
    assert_eq!(stop(&f, &after)["already_stopped"], true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_never_signals_a_pid_whose_process_start_does_not_match() {
    let f = fixture().await;
    let home = claude_account(&f);
    let id = uuid::Uuid::new_v4().to_string();
    transcript(&home, &f.project, &id);
    // A process of this config home whose registry entry has another start time
    // (what a reused pid looks like).
    let mut other = Process(
        Command::new("sleep")
            .arg("120")
            .env("CLAUDE_CONFIG_DIR", &home)
            .spawn()
            .unwrap(),
    );
    let pid = other.0.id();
    std::fs::create_dir_all(home.join("sessions")).unwrap();
    std::fs::write(
        home.join("sessions").join(format!("{pid}.json")),
        json!({"pid":pid,"sessionId":id,"cwd":f.project,"procStart":(proc_start(pid) + 1).to_string(),
            "kind":"interactive","status":"idle"})
        .to_string(),
    )
    .unwrap();
    let s = by_conversation(&f, &id);
    assert_eq!(s["availability"], "stopped", "{s}");
    assert_eq!(s["capabilities"]["stop"], false);
    let done = stop(&f, &s);
    assert_eq!(done["already_stopped"], true, "{done}");
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        other.0.try_wait().unwrap().is_none(),
        "the mismatched process was not signalled"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_of_an_archived_claude_session_answers_already_stopped() {
    let f = fixture().await;
    let home = claude_account(&f);
    let id = uuid::Uuid::new_v4().to_string();
    transcript(&home, &f.project, &id);
    let s = by_conversation(&f, &id);
    conversation_job(&f, "archive", &s);
    let archived = all_claude(&f)
        .into_iter()
        .find(|x| x["id"] == s["id"])
        .unwrap();
    assert_eq!(archived["archived"], true, "{archived}");
    // Contract 1.66.2: was SESSION_ARCHIVED.
    let done = stop(&f, &archived);
    assert_eq!(done["already_stopped"], true, "{done}");
    assert_eq!(done["archived"], true, "{done}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_holding_the_generation_before_a_dead_process_detach_is_already_stopped() {
    // Contract 1.73.4 (defect 27588).
    let f = fixture().await;
    let home = claude_account(&f);
    let id = uuid::Uuid::new_v4().to_string();
    transcript(&home, &f.project, &id);
    let mut agent = Process(
        Command::new("sleep")
            .arg("600")
            .env("CLAUDE_CONFIG_DIR", &home)
            .spawn()
            .unwrap(),
    );
    let pid = agent.0.id();
    wait_for("agent exec", || {
        read(Path::new(&format!("/proc/{pid}/cmdline"))).starts_with("sleep")
    });
    registry(&home, pid, &id, &f.project, "interactive", None);
    let s = by_conversation(&f, &id);
    assert_eq!(s["availability"], "running", "{s}");
    // The process is hosted in a pane (what a HERDR launch records).
    let entry = sessionsation::catalog::find(&f.paths, s["id"].as_str().unwrap()).unwrap();
    let pane = sessionsation::catalog::Attachment {
        host: "herdr".into(),
        target: "herdr/fixture/w1:p9".into(),
        pid,
        process_start: proc_start(pid),
    };
    sessionsation::catalog::observe_provider_sessions(&f.paths, vec![(entry, Some(pane), None)])
        .unwrap();
    let g1 = by_conversation(&f, &id);
    assert_eq!(g1["attachment"]["pid"], pid, "{g1}");
    // The agent exits; the next sync detaches it (a new generation).
    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    agent.0.wait().unwrap();
    let g2 = by_conversation(&f, &id);
    assert!(g2["attachment"].is_null(), "{g2}");
    assert_ne!(g1["generation"], g2["generation"]);
    let mut stale = g1.clone();
    stale["generation"] = json!("0".repeat(64));
    let e = f.api_error(
        &stop_args(&stale)
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
    );
    assert!(e.contains("STALE_TARGET"), "{e}");
    // A process resumed since (not in a pane: the generation stays) is never signalled.
    let mut resumed = Process(
        Command::new("sleep")
            .arg("600")
            .env("CLAUDE_CONFIG_DIR", &home)
            .spawn()
            .unwrap(),
    );
    let p2 = resumed.0.id();
    wait_for("resumed exec", || {
        read(Path::new(&format!("/proc/{p2}/cmdline"))).starts_with("sleep")
    });
    registry(&home, p2, &id, &f.project, "interactive", None);
    let live = by_conversation(&f, &id);
    assert_eq!(live["availability"], "running", "{live}");
    assert_eq!(live["generation"], g2["generation"]);
    let e = f.api_error(
        &stop_args(&g1)
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
    );
    assert!(e.contains("STALE_TARGET"), "{e}");
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        resumed.0.try_wait().unwrap().is_none(),
        "the resumed process was not signalled"
    );
    unsafe { libc::kill(p2 as i32, libc::SIGKILL) };
    resumed.0.wait().unwrap();
    assert_eq!(by_conversation(&f, &id)["generation"], g2["generation"]);
    let done = stop(&f, &g1);
    assert_eq!(done["already_stopped"], true, "{done}");
    assert_eq!(done, stop(&f, &g2));
    // Any other change since makes the old generation stale again.
    let renamed = f.api(&[
        "rename",
        "--session",
        g2["id"].as_str().unwrap(),
        "--expected-generation",
        g2["generation"].as_str().unwrap(),
        "--name",
        "renamed",
    ]);
    assert_eq!(renamed["name"], "renamed", "{renamed}");
    let e = f.api_error(
        &stop_args(&g1)
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
    );
    assert!(e.contains("STALE_TARGET"), "{e}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn archive_holding_the_generation_before_a_dead_process_detach_archives() {
    // Contract 1.73.7 (defect 17499).
    let f = fixture().await;
    let home = claude_account(&f);
    let sleeper = || {
        let p = Process(
            Command::new("sleep")
                .arg("600")
                .env("CLAUDE_CONFIG_DIR", &home)
                .spawn()
                .unwrap(),
        );
        let pid = p.0.id();
        wait_for("sleep exec", || {
            read(Path::new(&format!("/proc/{pid}/cmdline"))).starts_with("sleep")
        });
        p
    };
    // A conversation whose pane process exited: its generations before and after the detach.
    let detached = |id: &str| {
        transcript(&home, &f.project, id);
        let mut agent = sleeper();
        let pid = agent.0.id();
        registry(&home, pid, id, &f.project, "interactive", None);
        let entry =
            sessionsation::catalog::find(&f.paths, by_conversation(&f, id)["id"].as_str().unwrap())
                .unwrap();
        let pane = sessionsation::catalog::Attachment {
            host: "herdr".into(),
            target: "herdr/fixture/w1:p9".into(),
            pid,
            process_start: proc_start(pid),
        };
        sessionsation::catalog::observe_provider_sessions(
            &f.paths,
            vec![(entry, Some(pane), None)],
        )
        .unwrap();
        let g1 = by_conversation(&f, id);
        assert_eq!(g1["attachment"]["pid"], pid, "{g1}");
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        agent.0.wait().unwrap();
        let g2 = by_conversation(&f, id);
        assert!(g2["attachment"].is_null(), "{g2}");
        assert_ne!(g1["generation"], g2["generation"]);
        (g1, g2)
    };
    let archive_args = |s: &Value, generation: &Value, request: &str| -> Vec<String> {
        let id = s["id"].as_str().unwrap();
        let generation = generation.as_str().unwrap();
        [
            "archive",
            "--session",
            id,
            "--expected-generation",
            generation,
        ]
        .into_iter()
        .chain(["--request-id", request, "--confirm", id, "--wait"])
        .map(String::from)
        .collect()
    };
    let archive = |s: &Value, generation: &Value, request: &str| {
        let args = archive_args(s, generation, request);
        f.api(&args.iter().map(String::as_str).collect::<Vec<_>>())
    };
    let stale = |s: &Value, generation: &Value| {
        let args = archive_args(s, generation, &uuid::Uuid::new_v4().to_string());
        let e = f.api_error(&args.iter().map(String::as_str).collect::<Vec<_>>());
        assert!(e.contains("STALE_TARGET"), "{e}");
        assert_eq!(f.api(&["archives"]), json!([]), "nothing was archived");
    };
    // Any other change since (a rename) makes the old generation stale.
    let (g1, g2) = detached(&uuid::Uuid::new_v4().to_string());
    stale(&g1, &json!("0".repeat(64)));
    let renamed = f.api(&[
        "rename",
        "--session",
        g2["id"].as_str().unwrap(),
        "--expected-generation",
        g2["generation"].as_str().unwrap(),
        "--name",
        "renamed",
    ]);
    assert_eq!(renamed["name"], "renamed", "{renamed}");
    stale(&g1, &g1["generation"]);
    // A process resumed since (not in a pane: the generation stays) is never archived from.
    let id = uuid::Uuid::new_v4().to_string();
    let (g1, g2) = detached(&id);
    let mut resumed = sleeper();
    let p2 = resumed.0.id();
    registry(&home, p2, &id, &f.project, "interactive", None);
    let live = by_conversation(&f, &id);
    assert_eq!(live["availability"], "running", "{live}");
    assert_eq!(live["generation"], g2["generation"]);
    stale(&g1, &g1["generation"]);
    assert!(resumed.0.try_wait().unwrap().is_none(), "not signalled");
    unsafe { libc::kill(p2 as i32, libc::SIGKILL) };
    resumed.0.wait().unwrap();
    assert_eq!(by_conversation(&f, &id)["generation"], g2["generation"]);
    // Only the dead process changed it: the archive of the current generation.
    let rid = uuid::Uuid::new_v4().to_string();
    let done = archive(&g1, &g1["generation"], &rid);
    assert_eq!(done["phase"], "complete", "{done}");
    assert_eq!(done["kind"], "archive_session", "{done}");
    assert_eq!(done["session_id"], g2["id"], "{done}");
    assert_eq!(f.api(&["archives"])[0]["id"], g2["id"]);
    // A repeat of that request is that operation (not REQUEST_ID_CONFLICT).
    let again = archive(&g1, &g1["generation"], &rid);
    assert_eq!(again["id"], rid.as_str(), "{again}");
    assert_eq!(again["phase"], "complete", "{again}");
    // A new request: the already_archived answer, as with the current generation.
    let mut answers = [&g1, &g2].map(|s| {
        let v = archive(
            &g2,
            &s["generation"],
            "4c4c4c4c-4c4c-44c4-84c4-4c4c4c4c4c4c",
        );
        assert_eq!(v["already_archived"], true, "{v}");
        v
    });
    for a in &mut answers {
        a["created_at"] = Value::Null;
        a["updated_at"] = Value::Null;
    }
    assert_eq!(answers[0], answers[1]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_holding_the_generation_before_a_dead_process_detach_deletes() {
    // Contract 1.73.8.
    let f = fixture().await;
    let home = claude_account(&f);
    let sleeper = || {
        let p = Process(
            Command::new("sleep")
                .arg("600")
                .env("CLAUDE_CONFIG_DIR", &home)
                .spawn()
                .unwrap(),
        );
        let pid = p.0.id();
        wait_for("sleep exec", || {
            read(Path::new(&format!("/proc/{pid}/cmdline"))).starts_with("sleep")
        });
        p
    };
    // A conversation whose pane process exited: its file, generations before and after the detach.
    let detached = |id: &str| {
        let file = transcript(&home, &f.project, id);
        let mut agent = sleeper();
        let pid = agent.0.id();
        registry(&home, pid, id, &f.project, "interactive", None);
        let entry =
            sessionsation::catalog::find(&f.paths, by_conversation(&f, id)["id"].as_str().unwrap())
                .unwrap();
        let pane = sessionsation::catalog::Attachment {
            host: "herdr".into(),
            target: "herdr/fixture/w1:p9".into(),
            pid,
            process_start: proc_start(pid),
        };
        sessionsation::catalog::observe_provider_sessions(
            &f.paths,
            vec![(entry, Some(pane), None)],
        )
        .unwrap();
        let g1 = by_conversation(&f, id);
        assert_eq!(g1["attachment"]["pid"], pid, "{g1}");
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        agent.0.wait().unwrap();
        let g2 = by_conversation(&f, id);
        assert!(g2["attachment"].is_null(), "{g2}");
        assert_ne!(g1["generation"], g2["generation"]);
        (file, g1, g2)
    };
    let delete_args = |s: &Value, generation: &Value, request: &str, confirm: &str| {
        let id = s["id"].as_str().unwrap();
        let generation = generation.as_str().unwrap();
        ["delete-session", "--session", id, "--expected-generation"]
            .into_iter()
            .chain([
                generation,
                "--request-id",
                request,
                "--confirm",
                confirm,
                "--wait",
            ])
            .map(String::from)
            .collect::<Vec<_>>()
    };
    let delete = |s: &Value, generation: &Value, request: &str| {
        let args = delete_args(s, generation, request, s["id"].as_str().unwrap());
        f.api(&args.iter().map(String::as_str).collect::<Vec<_>>())
    };
    // Refused with `code`; nothing was deleted.
    let refused = |file: &Path, s: &Value, generation: &Value, confirm: &str, code: &str| {
        let request = uuid::Uuid::new_v4().to_string();
        let args = delete_args(s, generation, &request, confirm);
        let e = f.api_error(&args.iter().map(String::as_str).collect::<Vec<_>>());
        assert!(e.contains(code), "{e}");
        assert!(file.exists(), "nothing was deleted");
        assert!(f.claude_sessions().iter().any(|c| c["id"] == s["id"]));
    };
    // Any other change since (a rename) makes the old generation stale.
    let (file, g1, g2) = detached(&uuid::Uuid::new_v4().to_string());
    let id = g2["id"].as_str().unwrap();
    refused(&file, &g1, &json!("0".repeat(64)), id, "STALE_TARGET");
    let g2_generation = g2["generation"].as_str().unwrap();
    let rename = [
        "rename",
        "--session",
        id,
        "--expected-generation",
        g2_generation,
    ];
    let renamed = f.api(&[&rename[..], &["--name", "renamed"]].concat());
    assert_eq!(renamed["name"], "renamed", "{renamed}");
    refused(&file, &g1, &g1["generation"], id, "STALE_TARGET");
    // A process resumed since (not in a pane: the generation stays) is never deleted from.
    let conversation = uuid::Uuid::new_v4().to_string();
    let (file, g1, g2) = detached(&conversation);
    let id = g2["id"].as_str().unwrap();
    let mut resumed = sleeper();
    let p2 = resumed.0.id();
    registry(&home, p2, &conversation, &f.project, "interactive", None);
    let live = by_conversation(&f, &conversation);
    assert_eq!(live["availability"], "running", "{live}");
    assert_eq!(live["generation"], g2["generation"]);
    refused(&file, &g1, &g1["generation"], id, "STALE_TARGET");
    refused(&file, &g1, &g1["generation"], "wrong", "STALE_TARGET");
    refused(
        &file,
        &g2,
        &g2["generation"],
        "wrong",
        "CONFIRMATION_REQUIRED",
    );
    assert!(resumed.0.try_wait().unwrap().is_none(), "not signalled");
    unsafe { libc::kill(p2 as i32, libc::SIGKILL) };
    resumed.0.wait().unwrap();
    assert_eq!(
        by_conversation(&f, &conversation)["generation"],
        g2["generation"]
    );
    // The same confirmation is required as with the current generation.
    for s in [&g1, &g2] {
        refused(
            &file,
            &g1,
            &s["generation"],
            "wrong",
            "CONFIRMATION_REQUIRED",
        );
    }
    // Only the dead process changed it: the delete of the current generation.
    let rid = uuid::Uuid::new_v4().to_string();
    let done = delete(&g1, &g1["generation"], &rid);
    assert_eq!(done["phase"], "complete", "{done}");
    assert_eq!(done["kind"], "delete_session", "{done}");
    assert_eq!(done["session_id"], g2["id"], "{done}");
    assert!(!file.exists(), "the conversation was deleted");
    assert!(!f.claude_sessions().iter().any(|c| c["id"] == g2["id"]));
    // A repeat of that request is that operation (not REQUEST_ID_CONFLICT).
    for s in [&g1, &g2] {
        let again = delete(&g1, &s["generation"], &rid);
        assert_eq!(again["id"], rid.as_str(), "{again}");
        assert_eq!(again["phase"], "complete", "{again}");
    }
    // A new request: the same answer as with the current generation.
    let answers = [&g1, &g2].map(|s| {
        let request = uuid::Uuid::new_v4().to_string();
        let args = delete_args(&g1, &s["generation"], &request, id);
        let e = f.api_error(&args.iter().map(String::as_str).collect::<Vec<_>>());
        serde_json::from_str::<Value>(e.trim()).map_or(json!(e), |v| v["error"]["code"].clone())
    });
    assert_eq!(answers[0], answers[1]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_rows_carry_context_and_task_meters_with_sources_or_reasons() {
    // Contract 1.62.0 (SM3).
    let f = fixture().await;
    f.add_logged_in("personal");
    let home = f.home("personal");
    let (id, native) = f.stopped_session("personal");
    let fields = ["context_pct", "subagents_running", "background_tasks"];
    // Nothing reported yet: null with a reason, never a guess.
    let s = f.session(&id);
    for field in fields {
        assert!(s[field].is_null(), "{s}");
        assert!(s[format!("{field}_source")].is_null());
        assert!(s[format!("{field}_observed_at")].is_null());
        assert!(s[format!("{field}_reason")].is_string(), "{field}: {s}");
    }
    // Claude Code's status-line payload carries the conversation's context window.
    let mut child = Command::new(binary())
        .args(["provider-hook", "claude-statusline", "--record-only"])
        .env("CLAUDE_CONFIG_DIR", &home)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let payload = json!({"session_id":native,"version":"2.1.314","model":{"id":"claude-fable-5-2"},
        "context_window":{"total_input_tokens":84000,"total_output_tokens":900,"context_window_size":200000,
            "current_usage":{"input_tokens":4000,"output_tokens":900,"cache_creation_input_tokens":0,"cache_read_input_tokens":80000},
            "used_percentage":42,"remaining_percentage":58}});
    use std::io::Write;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.to_string().as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success());
    let started = std::time::Instant::now();
    let cached = f.api(&["state", "--cached"]);
    let elapsed = started.elapsed();
    let full = f.api(&["state"]);
    for state in [&cached, &full] {
        let s = state["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"] == id.as_str())
            .unwrap();
        assert_eq!(s["context_pct"], 42.0, "{s}");
        assert_eq!(s["context_pct_source"], "statusline");
        assert!(s["context_pct_observed_at"].as_i64().unwrap() >= now() - 60);
        assert!(s["context_pct_reason"].is_null());
        assert_eq!(s["context_tokens"], 84000);
        assert_eq!(s["context_window_size"], 200000);
        assert!(s["subagents_running"].is_null());
        assert!(s["subagents_running_reason"].is_string());
        assert!(s["background_tasks_reason"].is_string());
    }
    eprintln!("state --cached with session meters took {elapsed:?}");
    let caps = f.api(&["capabilities"]);
    assert_eq!(caps["session_meters"]["since_contract"], "1.62.0");
    assert_eq!(caps["session_env"]["var"], "SESSIONSATION_SESSION_ID");
    assert_eq!(
        caps["usage_meter"]["providers"]["claude"]["requires_session"],
        false
    );
}

// -------------------------------- contract 1.63.0: observe parity (SM4), one stop shape (P1)

#[path = "support/parity_keys.rs"]
mod parity_keys;

fn observe(f: &Fixture, s: &Value, history: bool) -> Value {
    let mut args = vec![
        "observe",
        "--session",
        s["id"].as_str().unwrap(),
        "--expected-generation",
        s["generation"].as_str().unwrap(),
    ];
    if history {
        args.push("--history");
    }
    f.api(&args)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn observe_reports_the_last_reply_instruction_compaction_and_turns_of_a_claude_session() {
    let f = fixture().await;
    let home = claude_account(&f);
    let id = uuid::Uuid::new_v4().to_string();
    // "private prompt" at 2026-01-01T00:00:00Z (1767225600).
    let path = transcript(&home, &f.project, &id);
    let at = |s: &str| format!("2026-01-01T00:0{s}.000Z");
    append(
        &path,
        json!({"type":"assistant","timestamp":at("0:05"),"message":{"content":[{"type":"text","text":"first reply"},{"type":"tool_use","name":"Bash"}]}}),
    );
    append(
        &path,
        json!({"type":"user","timestamp":at("0:06"),"message":{"content":[{"type":"tool_result","content":"TOOL OUTPUT"}]}}),
    );
    append(
        &path,
        json!({"type":"system","subtype":"compact_boundary","timestamp":at("1:00")}),
    );
    append(
        &path,
        json!({"type":"user","isCompactSummary":true,"timestamp":at("1:01"),"message":{"content":"SUMMARY"}}),
    );
    append(
        &path,
        json!({"type":"user","timestamp":at("2:00"),"message":{"content":"second ask"}}),
    );
    append(
        &path,
        json!({"type":"assistant","timestamp":at("2:05"),"message":{"content":[{"type":"text","text":"second reply"}]}}),
    );
    let s = by_conversation(&f, &id);
    let o = observe(&f, &s, true);
    assert_eq!(o["provider"], "claude", "{o}");
    assert_eq!(o["session_id"], s["id"]);
    assert_eq!(o["state"], "disconnected");
    assert_eq!(o["process_state"], "unattached");
    parity_keys::assert_conversation_shape(&o);
    let c = &o["conversation"];
    assert_eq!(c["supported"], true);
    assert_eq!(c["last_reply"]["text"], "second reply", "{c}");
    assert_eq!(c["last_reply"]["at"], 1_767_225_725);
    assert_eq!(c["last_reply_source"], "transcript");
    assert_eq!(c["last_instruction"]["text"], "second ask");
    assert_eq!(c["compacted_at"], 1_767_225_660);
    let turns = c["recent_turns"].as_array().unwrap();
    assert_eq!(turns.len(), 2, "{c}");
    assert_eq!(turns[0]["instruction"]["text"], "private prompt");
    assert_eq!(turns[0]["reply"]["text"], "first reply");
    assert!(!c.to_string().contains("TOOL OUTPUT") && !c.to_string().contains("SUMMARY"));
    // Without --history the turns are not read; the other fields are.
    let plain = observe(&f, &s, false);
    parity_keys::assert_conversation_shape(&plain);
    assert!(plain["conversation"]["recent_turns"].is_null());
    assert!(
        plain["conversation"]["recent_turns_reason"]
            .as_str()
            .unwrap()
            .starts_with("history_not_requested")
    );
    assert_eq!(plain["conversation"]["last_reply"]["text"], "second reply");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_result_keys_are_identical_per_provider_for_claude() {
    let f = fixture().await;
    let home = claude_account(&f);
    let child = f
        .command(&["run", "--account", "claude:personal"])
        .current_dir(&f.project)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let pid = child.id();
    wait_for("fake claude launch", || {
        home.join("sessions").join(format!("{pid}.json")).exists()
    });
    let conversation = read(&home.join("fake-launch-new"))
        .lines()
        .find_map(|l| l.strip_prefix("session="))
        .unwrap()
        .to_owned();
    let s = by_conversation(&f, &conversation);
    let id = s["id"].as_str().unwrap().to_owned();
    let stopped = stop(&f, &s);
    parity_keys::assert_stop_shape(&stopped, &id, "claude");
    assert_eq!(stopped["already_stopped"], false);
    assert_eq!(stopped["pid"], pid);
    assert_eq!(stopped["signal"], "SIGTERM");
    assert!(stopped["auto_start"].is_null(), "{stopped}");
    kill(child);
    let again = stop(&f, &by_conversation(&f, &conversation));
    parity_keys::assert_stop_shape(&again, &id, "claude");
    assert_eq!(again["already_stopped"], true);
    assert_eq!(again["phase"], "complete");
    assert!(
        again["pid"].is_null() && again["signal"].is_null(),
        "{again}"
    );
    assert_eq!(again["interrupted_turn"], false);
    assert_eq!(again["kind"], "terminate");
    assert_eq!(again["provider_conversation_id"], conversation.as_str());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hooks_install_idempotently_keep_user_hooks_and_events_come_out_in_one_shape() {
    let f = fixture().await;
    assert!(
        f.run(&["account", "add", "--platform", "claude", "personal"])
            .status
            .success()
    );
    let home = f.home("personal");
    let settings = home.join("settings.json");
    std::fs::write(
        &settings,
        json!({"model":"opus","hooks":{"Stop":[{"hooks":[{"type":"command","command":"notify-send done"}]}]}})
            .to_string(),
    )
    .unwrap();
    let row = |v: &Value| {
        v["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["account_id"] == "claude:personal")
            .unwrap()
            .clone()
    };
    let before = row(&f.api(&["hooks"]));
    assert_eq!(before["installed"], false);
    assert_eq!(before["missing_events"].as_array().unwrap().len(), 10);
    assert_eq!(before["user_hooks"], 1);
    let first = row(&f.api(&["hooks", "install", "--account", "claude:personal"]));
    assert_eq!(
        (first["changed"].as_bool(), first["installed"].as_bool()),
        (Some(true), Some(true))
    );
    let bytes = std::fs::read(&settings).unwrap();
    let second = row(&f.api(&["hooks", "install"]));
    assert_eq!(
        (
            second["changed"].as_bool(),
            second["already_installed"].as_bool()
        ),
        (Some(false), Some(true))
    );
    assert_eq!(
        std::fs::read(&settings).unwrap(),
        bytes,
        "an installed file is not rewritten"
    );
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["model"], "opus");
    assert_eq!(
        v["hooks"]["Stop"][0]["hooks"][0]["command"],
        "notify-send done"
    );
    let ours = v["hooks"]["Stop"][1]["hooks"][0]["command"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        ours.contains("provider-hook claude-event") && ours.ends_with("|| true"),
        "{ours}"
    );
    assert_eq!(second["user_hooks"], 1);

    // The installed command records content-free lines; the hook prints nothing.
    let conversation = uuid::Uuid::new_v4().to_string();
    let hook = |payload: Value| {
        let mut child = Command::new(binary())
            .args(["provider-hook", "claude-event"])
            .env("CLAUDE_CONFIG_DIR", &home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::Write;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.to_string().as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success() && out.stdout.is_empty());
    };
    hook(json!({"hook_event_name":"SessionStart","session_id":conversation,"source":"startup"}));
    hook(
        json!({"hook_event_name":"UserPromptSubmit","session_id":conversation,"prompt":"private prompt"}),
    );
    hook(
        json!({"hook_event_name":"SubagentStart","session_id":conversation,"agent_id":"a1","agent_type":"Explore"}),
    );
    hook(json!({"hook_event_name":"PostCompact","session_id":conversation,"trigger":"manual"}));
    // Contract 1.81.11: with the supervisor up, its monitor ingests the hook lines (a reader no longer does).
    let deadline = Instant::now() + Duration::from_secs(15);
    let all = loop {
        let all = f.api(&["events", "--after", "0"]);
        if all["events"].as_array().unwrap().len() >= 4 || Instant::now() > deadline {
            break all;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let events: Vec<&Value> = all["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["provider_conversation_id"] == conversation.as_str())
        .collect();
    let kinds: Vec<&str> = events.iter().map(|e| e["kind"].as_str().unwrap()).collect();
    assert_eq!(
        kinds,
        [
            "session_started",
            "turn_started",
            "subagent_started",
            "compacted"
        ]
    );
    for e in &events {
        let mut keys: Vec<&String> = e.as_object().unwrap().keys().collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "at",
                "detail",
                "kind",
                "provider",
                "provider_conversation_id",
                "seq",
                "session_id",
                "source"
            ]
        );
        assert_eq!(
            (e["provider"].as_str(), e["source"].as_str()),
            (Some("claude"), Some("hook"))
        );
    }
    assert!(!all.to_string().contains("private prompt"));
    assert_eq!(all["gap"], false);
    let cursor = all["cursor"].as_u64().unwrap();
    let after = f.api(&["events", "--after", &cursor.to_string()]);
    assert!(after["events"].as_array().unwrap().is_empty());
    assert_eq!(after["cursor"].as_u64(), Some(cursor));
    let only = f.api(&["events", "--kind", "subagent_started"]);
    assert!(
        only["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["kind"] == "subagent_started")
    );
    // Per-session hook health.
    let health = f.api(&["hooks"]);
    let s = health["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["provider_conversation_id"] == conversation.as_str())
        .unwrap();
    assert_eq!(s["subagents_running"], 1);
    assert!(row(&health)["last_event_at"].is_i64());
    let caps = f.api(&["capabilities"]);
    assert_eq!(caps["session_events"]["since_contract"], "1.64.0");
    assert_eq!(caps["hooks"]["providers"]["gemini"]["supported"], false);
}

// ---------------------------------------------------------- contract 1.66.0 lifecycle

/// A fake HERDR (`support/fake-herdr.sh`) for commands of this fixture: its `PATH`, state
/// directory and a listening host socket (resume-launch checks the socket type).
struct FakeHerdr {
    path: String,
    state: PathBuf,
    socket: PathBuf,
    _listener: std::os::unix::net::UnixListener,
}
impl FakeHerdr {
    fn new(f: &Fixture) -> Self {
        let tmp = f.paths.root.parent().unwrap().to_path_buf();
        let bin = tmp.join("fake-bin");
        std::fs::create_dir_all(&bin).unwrap();
        let herdr = bin.join("herdr");
        std::fs::write(&herdr, include_str!("support/fake-herdr.sh")).unwrap();
        std::fs::set_permissions(&herdr, std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = tmp.join("host.sock");
        Self {
            path: format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
            state: tmp.join("herdr-state"),
            _listener: std::os::unix::net::UnixListener::bind(&socket).unwrap(),
            socket,
        }
    }
    fn run(&self, f: &Fixture, args: &[&str], body: Option<&Value>) -> (bool, Value) {
        use std::io::Write;
        let mut all = vec!["api"];
        all.extend_from_slice(args);
        let mut child = f
            .command(&all)
            .env("PATH", &self.path)
            .env("FAKE_HERDR_DIR", &self.state)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        if let Some(body) = body {
            stdin.write_all(body.to_string().as_bytes()).unwrap();
        }
        drop(stdin);
        let out = child.wait_with_output().unwrap();
        let text = if out.stdout.is_empty() {
            &out.stderr
        } else {
            &out.stdout
        };
        let v: Value = serde_json::from_slice(text)
            .unwrap_or_else(|e| panic!("{args:?}: {e}: {}", String::from_utf8_lossy(text)));
        (out.status.success(), v)
    }
    fn ok(&self, f: &Fixture, args: &[&str], body: Option<&Value>) -> Value {
        let (ok, v) = self.run(f, args, body);
        assert!(ok, "{args:?}: {v}");
        v["result"].clone()
    }
    fn calls(&self) -> String {
        read(&self.state.join("calls"))
    }
    /// Kill the provider processes the fake started in its panes (recorded pids only).
    fn kill_panes(&self) {
        for entry in std::fs::read_dir(&self.state)
            .into_iter()
            .flatten()
            .flatten()
        {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("pid-")
                && let Ok(pid) = read(&entry.path()).trim().parse::<i32>()
            {
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
        }
    }
}

/// A launch receipt of `account` in `phase` for request `id`, run in HERDR pane `w1:p2` of
/// the server `fixture`, as `api launch start` and its worker leave it.
fn launch_receipt(f: &Fixture, id: &str, account: &str, phase: &str, attached: Option<&str>) {
    let fixtures: Value =
        serde_json::from_str(include_str!("../docs/contract/fixtures.json")).unwrap();
    let mut r = fixtures["launch_receipt"].clone();
    r["request"]["request_id"] = json!(id);
    r["request"]["account_id"] = json!(account);
    r["request"]["name"] = json!("guard-worker");
    r["request"]["directory"]["path"] = json!(f.project);
    r["phase"] = json!(phase);
    r["workspace_id"] = json!("w1");
    r["tab_id"] = json!("w1:t2");
    r["pane_id"] = json!("w1:p2");
    if let Some(conversation) = attached {
        r["session_id"] = json!(id);
        r["conversation_id"] = json!(conversation);
    }
    r["created_at"] = json!(daemon::now());
    r["updated_at"] = json!(daemon::now());
    let dir = f.paths.root.join(sessionsation::layout::LAUNCHES);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(format!("{id}.json")), r.to_string()).unwrap();
}

/// Reproduction of the 11-24 vanish: a session launched into a HERDR pane whose Claude process
/// then exited on its own (SessionEnd `prompt_input_exit`, no stop). Before 1.66.0 its row
/// gave no reason, `stop` answered `already_stopped` but left the pane as a bare shell, and
/// once the guard had renamed (and archived) it, its retire by the earlier name answered
/// `SESSION_NOT_FOUND`, so the retire could never finish.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_launched_session_whose_provider_exited_is_listed_its_pane_closed_and_its_retire_ends() {
    let f = fixture().await;
    let home = claude_account(&f);
    let h = FakeHerdr::new(&f);
    let id = uuid::Uuid::new_v4().to_string();
    let conversation = uuid::Uuid::new_v4().to_string();
    launch_receipt(&f, &id, "claude:personal", "running", Some(&conversation));
    sessionsation::catalog::reserve_name(&f.paths, None, "guard-worker", &id).unwrap();
    sessionsation::catalog::complete_reserved(
        &f.paths,
        &id,
        None,
        "guard-worker",
        sessionsation::provider::ProviderId::Claude,
        "personal",
        &conversation,
        f.project.to_str(),
        None,
    )
    .unwrap();
    // The conversation was written, then the process ended: the pane holds its shell.
    transcript(&home, &f.project, &conversation);
    let s = f.session(&id);
    assert_eq!(s["availability"], "stopped", "{s}");
    assert_eq!(s["availability_reason"], "PROVIDER_EXITED", "{s}");

    // Stop: nothing runs, and the pane Sessionsation launched it in is closed.
    let args = stop_args(&s);
    let done = h.ok(
        &f,
        &args.iter().map(String::as_str).collect::<Vec<_>>(),
        None,
    );
    assert_eq!(done["already_stopped"], true, "{done}");
    assert_eq!(done["pane_closed"], true, "{done}");
    assert!(done["pane_close_reason"].is_null(), "{done}");
    assert!(h.calls().contains("pane close w1:p2"), "{}", h.calls());

    // The guard renames the old session to free its name; a retire by the earlier name
    // then names nothing Sessionsation knows: one stable terminal answer for stop and archive.
    let renamed = f.api(&[
        "rename",
        "--session",
        &id,
        "--expected-generation",
        f.session(&id)["generation"].as_str().unwrap(),
        "--name",
        "guard-worker-old",
    ]);
    assert_eq!(renamed["name"], "guard-worker-old");
    let gone = h.ok(
        &f,
        &[
            "stop",
            "--session",
            "guard-worker",
            "--expected-generation",
            "x",
        ],
        None,
    );
    assert_eq!(gone["not_found"], true, "{gone}");
    assert_eq!(gone["already_stopped"], true, "{gone}");
    assert_eq!(gone["phase"], "complete", "{gone}");
    let archived = h.ok(
        &f,
        &[
            "archive",
            "--session",
            "guard-worker",
            "--expected-generation",
            "x",
            "--request-id",
            &uuid::Uuid::new_v4().to_string(),
            "--confirm",
            "guard-worker",
        ],
        None,
    );
    assert_eq!(archived["not_found"], true, "{archived}");
    assert_eq!(archived["phase"], "complete", "{archived}");
    assert_eq!(archived["nothing_to_archive"], true, "{archived}");
}

/// A launch admitted but not attached yet (no catalog entry) is listed as `launching`, stop and
/// archive of it are `SESSION_LAUNCHING` (retryable); once it failed with no session, stop and
/// archive of its id are the stable `not_found` answer and its pane is closed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_launch_stays_listed_until_it_settles_and_unknown_sessions_get_one_terminal_answer() {
    let f = fixture().await;
    claude_account(&f);
    let h = FakeHerdr::new(&f);
    let id = uuid::Uuid::new_v4().to_string();
    launch_receipt(&f, &id, "claude:personal", "dispatching", None);
    let row = f.api(&["state"])["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == id.as_str())
        .cloned()
        .unwrap_or_else(|| panic!("the admitted launch {id} is not listed"));
    assert_eq!(row["availability"], "launching", "{row}");
    assert_eq!(
        row["availability_reason"], "LAUNCHING: dispatching",
        "{row}"
    );
    assert_eq!(row["provider"], "claude");
    assert_eq!(row["account_id"], "claude:personal");
    assert_eq!(row["name"], "guard-worker");
    assert_eq!(row["launch"]["pane"], "herdr/fixture/w1:p2", "{row}");
    assert_eq!(row["capabilities"]["stop"], false);
    assert_eq!(row["capability_reasons"]["stop"], "SESSION_LAUNCHING");
    let (ok, refused) = h.run(
        &f,
        &["stop", "--session", &id, "--expected-generation", "x"],
        None,
    );
    assert!(!ok, "{refused}");
    assert_eq!(refused["error"]["code"], "SESSION_LAUNCHING", "{refused}");
    assert!(!h.calls().contains("pane close"), "{}", h.calls());

    // The launch failed before any session existed: its id is unknown, the pane is closed.
    launch_receipt(&f, &id, "claude:personal", "failed", None);
    assert!(
        !f.api(&["state"])["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["id"] == id.as_str())
    );
    let stopped = h.ok(
        &f,
        &["stop", "--session", &id, "--expected-generation", "x"],
        None,
    );
    for key in sessionsation::provider::stop_shape::KEYS {
        assert!(
            stopped.get(key).is_some(),
            "stop result lacks {key}: {stopped}"
        );
    }
    assert_eq!(stopped["not_found"], true, "{stopped}");
    assert_eq!(stopped["already_stopped"], true);
    assert_eq!(stopped["session_id"], id.as_str());
    assert_eq!(stopped["pane_closed"], true, "{stopped}");
    assert!(h.calls().contains("pane close w1:p2"));
    // Idempotent, and an id that was never launched: the same answer, no pane.
    let again = h.ok(
        &f,
        &["stop", "--session", &id, "--expected-generation", "x"],
        None,
    );
    assert_eq!(again["not_found"], true);
    assert_eq!(again["pane_closed"], false);
    assert_eq!(again["pane_close_reason"], "PANE_MISSING", "{again}");
    let never = uuid::Uuid::new_v4().to_string();
    let none = h.ok(
        &f,
        &["stop", "--session", &never, "--expected-generation", "x"],
        None,
    );
    assert_eq!(none["not_found"], true);
    assert_eq!(none["pane_close_reason"], "NO_PANE", "{none}");
    let archive = |confirm: &str| {
        h.run(
            &f,
            &[
                "archive",
                "--session",
                &never,
                "--expected-generation",
                "x",
                "--request-id",
                &uuid::Uuid::new_v4().to_string(),
                "--confirm",
                confirm,
            ],
            None,
        )
    };
    let (ok, refused) = archive("other");
    assert!(!ok, "{refused}");
    assert_eq!(refused["error"]["code"], "CONFIRMATION_REQUIRED");
    let (ok, archived) = archive(&never);
    assert!(ok, "{archived}");
    assert_eq!(archived["result"]["not_found"], true, "{archived}");
    assert_eq!(archived["result"]["kind"], "archive");
    let caps = f.api(&["capabilities"]);
    assert_eq!(caps["session_lifecycle"]["since_contract"], "1.66.0");
}

/// Contract 1.66.0: `api resume-launch` resumes a stopped Claude session with the same
/// request and receipt as Codex (here into pane w1:p2 of the fake HERDR), a resume of a
/// running session is `already_running` and starts nothing, and Gemini is refused with why.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resume_launch_resumes_claude_like_codex_and_a_running_session_is_already_running() {
    let f = fixture().await;
    let home = claude_account(&f);
    let h = FakeHerdr::new(&f);
    let conversation = uuid::Uuid::new_v4().to_string();
    transcript(&home, &f.project, &conversation);
    let s = by_conversation(&f, &conversation);
    assert_eq!(s["availability"], "stopped");
    let request = |s: &Value, name: &str| {
        json!({"version":1,"request_id":uuid::Uuid::new_v4().to_string(),"session_id":s["id"],
            "expected_generation":s["generation"],"account_id":"claude:personal","name":name,
            "host":{"session":"fixture","socket":h.socket},"space":{"kind":"existing","id":"w1"}})
    };
    let body = request(&s, "resumed");
    let valid = h.ok(&f, &["resume-launch", "validate"], Some(&body));
    assert_eq!(valid["valid"], true, "{valid}");
    assert_eq!(valid["directory"], json!(f.project));
    let started = h.ok(&f, &["resume-launch", "start"], Some(&body));
    assert_eq!(
        started["request"]["request_id"], body["request_id"],
        "{started}"
    );
    assert_eq!(started["conversation_id"], conversation.as_str());
    let request_id = body["request_id"].as_str().unwrap();
    let mut receipt = Value::Null;
    wait_for("resume-launch running", || {
        receipt = h.ok(
            &f,
            &["resume-launch", "status", "--request-id", request_id],
            None,
        );
        matches!(
            receipt["phase"].as_str(),
            Some("running" | "failed" | "uncertain")
        )
    });
    assert_eq!(
        receipt["phase"],
        "running",
        "{receipt}; pane: {}",
        read(&h.state.join("run-w1:p2.err"))
    );
    assert_eq!(receipt["pane_id"], "w1:p2", "{receipt}");
    assert!(receipt.get("already_running").is_none(), "{receipt}");
    let resume = read(&home.join("fake-launch-resume"));
    assert!(
        resume.contains(&format!("session={conversation}")),
        "{resume}"
    );
    let live = f.session(s["id"].as_str().unwrap());
    assert_eq!(live["availability"], "running", "{live}");
    assert_eq!(live["name"], "resumed");
    // The same request again is the same receipt.
    let again = h.ok(&f, &["resume-launch", "start"], Some(&body));
    assert_eq!(again["phase"], "running");
    assert_eq!(again["request"], started["request"]);

    // Resume of the running session: already_running, nothing typed or opened.
    let tabs = h.calls().matches("tab create").count();
    let runs = h.calls().matches("pane run").count();
    let running = request(&live, "resumed");
    let v = h.ok(&f, &["resume-launch", "validate"], Some(&running));
    assert_eq!(v["already_running"], true, "{v}");
    let answer = h.ok(&f, &["resume-launch", "start"], Some(&running));
    assert_eq!(answer["phase"], "running", "{answer}");
    assert_eq!(answer["already_running"], true, "{answer}");
    assert_eq!(answer["request"]["session_id"], live["id"]);
    let status = h.ok(
        &f,
        &[
            "resume-launch",
            "status",
            "--request-id",
            running["request_id"].as_str().unwrap(),
        ],
        None,
    );
    assert_eq!(status["already_running"], true, "{status}");
    assert_eq!(h.calls().matches("tab create").count(), tabs);
    assert_eq!(h.calls().matches("pane run").count(), runs);

    // Gemini: refused with the reason.
    let mut gemini = request(&live, "g");
    gemini["account_id"] = json!("gemini:g");
    let (ok, refused) = h.run(&f, &["resume-launch", "start"], Some(&gemini));
    assert!(!ok, "{refused}");
    assert_eq!(refused["error"]["code"], "UNSUPPORTED_PROVIDER_OPERATION");
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Gemini CLI no longer supports individual accounts"),
        "{refused}"
    );
    let caps = f.api(&["capabilities"]);
    assert_eq!(
        caps["session_lifecycle"]["resume_launch"]["providers"],
        json!(["codex", "claude", "antigravity"])
    );
    h.kill_panes();
}

// ------------------------------------------------------------ contract 1.66.2 edges

/// A session Sessionsation launched into pane w1:p2 whose Claude process ended before the
/// first turn: a catalog entry and Claude's `session-env` directory, but no transcript.
fn unprompted(f: &Fixture, home: &Path) -> (String, String) {
    let id = uuid::Uuid::new_v4().to_string();
    let conversation = uuid::Uuid::new_v4().to_string();
    launch_receipt(f, &id, "claude:personal", "running", Some(&conversation));
    let name = format!("unprompted-{}", &id[..8]);
    sessionsation::catalog::reserve_name(&f.paths, None, &name, &id).unwrap();
    sessionsation::catalog::complete_reserved(
        &f.paths,
        &id,
        None,
        &name,
        sessionsation::provider::ProviderId::Claude,
        "personal",
        &conversation,
        f.project.to_str(),
        None,
    )
    .unwrap();
    std::fs::create_dir_all(home.join("session-env").join(&conversation)).unwrap();
    (id, conversation)
}
fn resume_request(h: &FakeHerdr, s: &Value, name: &str) -> Value {
    json!({"version":1,"request_id":uuid::Uuid::new_v4().to_string(),"session_id":s["id"],
        "expected_generation":s["generation"],"account_id":"claude:personal","name":name,
        "host":{"session":"fixture","socket":h.socket},"space":{"kind":"existing","id":"w1"}})
}
fn resume_until_settled(f: &Fixture, h: &FakeHerdr, body: &Value) -> Value {
    h.ok(f, &["resume-launch", "start"], Some(body));
    let id = body["request_id"].as_str().unwrap();
    let mut receipt = Value::Null;
    wait_for("resume-launch settled", || {
        receipt = h.ok(f, &["resume-launch", "status", "--request-id", id], None);
        matches!(
            receipt["phase"].as_str(),
            Some("running" | "failed" | "uncertain")
        )
    });
    receipt
}
fn archive_wait(f: &Fixture, h: &FakeHerdr, s: &Value) -> Value {
    let id = s["id"].as_str().unwrap();
    h.ok(
        f,
        &[
            "archive",
            "--session",
            id,
            "--expected-generation",
            s["generation"].as_str().unwrap(),
            "--request-id",
            &uuid::Uuid::new_v4().to_string(),
            "--confirm",
            id,
            "--wait",
        ],
        None,
    )
}

/// Contract 1.66.2: a session stopped before its first turn has no transcript to resume;
/// `resume-launch` starts Claude again under the same conversation id on its own account
/// and directory, and says so (`resumed_from:"no_history"`). Before: `SESSION_STALE`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resume_launch_starts_a_session_without_history_again_under_its_id() {
    let f = fixture().await;
    let home = claude_account(&f);
    let h = FakeHerdr::new(&f);
    let (id, conversation) = unprompted(&f, &home);
    let s = f.session(&id);
    assert_eq!(s["availability"], "stale", "{s}");
    // Every other resume still refuses a session without history: only resume-launch starts
    // it again, and only through its own receipt.
    let (ok, refused) = h.run(
        &f,
        &[
            "resume",
            "--session",
            &id,
            "--expected-generation",
            s["generation"].as_str().unwrap(),
            "--herdr-session",
            "fixture",
        ],
        None,
    );
    assert!(!ok, "{refused}");
    assert_eq!(refused["error"]["code"], "SESSION_STALE", "{refused}");
    let body = resume_request(&h, &s, "again");
    let valid = h.ok(&f, &["resume-launch", "validate"], Some(&body));
    assert_eq!(valid["resumed_from"], "no_history", "{valid}");
    let receipt = resume_until_settled(&f, &h, &body);
    assert_eq!(
        receipt["phase"],
        "running",
        "{receipt}; pane: {}",
        read(&h.state.join("run-w1:p2.err"))
    );
    assert_eq!(receipt["resumed_from"], "no_history", "{receipt}");
    assert!(
        receipt["detail"]
            .as_str()
            .unwrap()
            .contains("fresh conversation"),
        "{receipt}"
    );
    let started = read(&home.join("fake-launch-new"));
    assert!(
        started.contains(&format!("session={conversation}")),
        "{started}"
    );
    assert!(
        started.contains(&format!("cwd={}", f.project.display())),
        "{started}"
    );
    let live = f.session(&id);
    assert_eq!(live["availability"], "running", "{live}");
    assert_eq!(live["conversation_id"], conversation.as_str());
    assert_eq!(live["account_id"], "claude:personal");
    h.kill_panes();
}

/// Contract 1.66.2: archive of a Claude session without a transcript completes with
/// `nothing_to_archive:true` even though Claude left side files; they move with it.
/// Before: `HISTORY_NOT_FOUND`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_without_history_archives_with_nothing_to_archive() {
    let f = fixture().await;
    let home = claude_account(&f);
    let h = FakeHerdr::new(&f);
    let (id, conversation) = unprompted(&f, &home);
    let done = archive_wait(&f, &h, &f.session(&id));
    assert_eq!(done["phase"], "complete", "{done}");
    assert_eq!(done["nothing_to_archive"], true, "{done}");
    assert!(!home.join("session-env").join(&conversation).exists());
    assert!(!f.claude_sessions().iter().any(|s| s["id"] == id.as_str()));
}

/// Contract 1.66.2: a stop right after a resume-launch closes the resume pane even while the
/// stopped provider's wrapper is still the pane's foreground for a moment. Before: PANE_BUSY.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_after_resume_launch_closes_the_resume_pane() {
    let f = fixture().await;
    let home = claude_account(&f);
    let h = FakeHerdr::new(&f);
    let conversation = uuid::Uuid::new_v4().to_string();
    transcript(&home, &f.project, &conversation);
    let s = by_conversation(&f, &conversation);
    let receipt = resume_until_settled(&f, &h, &resume_request(&h, &s, "resumed"));
    assert_eq!(receipt["phase"], "running", "{receipt}");
    assert_eq!(receipt["pane_id"], "w1:p2");
    let live = by_conversation(&f, &conversation);
    assert_eq!(live["availability"], "running", "{live}");
    // The wrapper lingers in the pane for 400 ms after the provider exits.
    let busy = h.state.join("busy-w1:p2");
    std::fs::write(&busy, "").unwrap();
    let lingering = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(400));
        std::fs::remove_file(busy).unwrap();
    });
    let args = stop_args(&live);
    let done = h.ok(
        &f,
        &args.iter().map(String::as_str).collect::<Vec<_>>(),
        None,
    );
    lingering.join().unwrap();
    assert_eq!(done["phase"], "complete", "{done}");
    assert_eq!(done["pane_closed"], true, "{done}");
    assert!(done["pane_close_reason"].is_null(), "{done}");
    assert!(h.calls().contains("pane close w1:p2"), "{}", h.calls());
    h.kill_panes();
}

/// Contract 1.66.2: stop of an archived session is ok, `already_stopped:true` with
/// `archived:true`, with the generation from before the archive (before: `STALE_TARGET`) and
/// with the current one (before: `SESSION_ARCHIVED`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_of_an_archived_session_is_already_stopped() {
    let f = fixture().await;
    let home = claude_account(&f);
    let h = FakeHerdr::new(&f);
    let conversation = uuid::Uuid::new_v4().to_string();
    transcript(&home, &f.project, &conversation);
    let before = by_conversation(&f, &conversation);
    let id = before["id"].as_str().unwrap().to_owned();
    let done = archive_wait(&f, &h, &before);
    assert_eq!(done["phase"], "complete", "{done}");
    let all = f.api(&["state", "--archive-filter", "all"]);
    let current = all["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == id.as_str())
        .unwrap()
        .clone();
    assert_ne!(current["generation"], before["generation"]);
    for generation in [&before["generation"], &current["generation"]] {
        let stopped = h.ok(
            &f,
            &[
                "stop",
                "--session",
                &id,
                "--expected-generation",
                generation.as_str().unwrap(),
            ],
            None,
        );
        for key in sessionsation::provider::stop_shape::KEYS {
            assert!(
                stopped.get(key).is_some(),
                "stop result lacks {key}: {stopped}"
            );
        }
        assert_eq!(stopped["already_stopped"], true, "{stopped}");
        assert_eq!(stopped["archived"], true, "{stopped}");
        assert_eq!(stopped["phase"], "complete");
        assert_eq!(stopped["session_id"], id.as_str());
    }
}

/// 1.78.0, host-gated (root, a writable cgroup2 mount, `SESSIONSATION_HOST_CGROUP=1`): the public
/// stop of one Claude generation reaps exactly that generation's leaf, descendants included,
/// and spares a process in another generation's leaf of the same session. Every cgroup is in
/// a test-owned subtree and every process is the test's own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "host-gated: root and a writable cgroup2 mount; SESSIONSATION_HOST_CGROUP=1"]
async fn host_gated_public_stop_reaps_its_generation_and_spares_another() {
    assert_eq!(
        std::env::var("SESSIONSATION_HOST_CGROUP").as_deref(),
        Ok("1")
    );
    let root = PathBuf::from(format!(
        "/sys/fs/cgroup/sessionsation-host-test-claude-{}",
        std::process::id()
    ));
    std::fs::create_dir(&root).unwrap();
    let f = fixture().await;
    let home = claude_account(&f);
    let mut child = f
        .command(&["run", "--account", "claude:personal"])
        .env("SESSIONSATION_CGROUP_ROOT", &root)
        .current_dir(&f.project)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let pid = child.id();
    wait_for("fake claude launch", || {
        home.join("sessions").join(format!("{pid}.json")).exists()
    });
    let conversation = read(&home.join("fake-launch-new"))
        .lines()
        .find_map(|l| l.strip_prefix("session="))
        .unwrap()
        .to_owned();
    let s = by_conversation(&f, &conversation);
    let session = root.join("sessionsation").join(s["id"].as_str().unwrap());
    let leaf = session.join(format!("{pid}-{}", proc_start(pid)));
    let procs = std::fs::read_to_string(leaf.join("cgroup.procs")).unwrap();
    assert!(procs.lines().any(|l| l == pid.to_string()), "{procs}");
    // Another generation's leaf of the same session, holding a test-owned sentinel.
    let other = session.join("1-1");
    std::fs::create_dir(&other).unwrap();
    let join = format!(
        "echo $$ > {}/cgroup.procs && exec sleep 600",
        other.display()
    );
    let mut sentinel = Command::new("sh").args(["-c", &join]).spawn().unwrap();
    wait_for("sentinel joined", || {
        std::fs::read_to_string(other.join("cgroup.procs"))
            .is_ok_and(|p| p.lines().any(|l| l == sentinel.id().to_string()))
    });
    let args = stop_args(&s);
    let mut all = vec!["api"];
    all.extend(args.iter().map(String::as_str));
    let out = f
        .command(&all)
        .env("SESSIONSATION_CGROUP_ROOT", &root)
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let reap = &v["result"]["reap"];
    assert_eq!(reap["state"], "closed", "{v}");
    assert_eq!(reap["boundary"], "root_payload", "{v}");
    assert_eq!(reap["generation"]["pid"], pid, "{v}");
    assert!(!leaf.exists(), "the stopped generation's leaf is removed");
    child.wait().unwrap();
    assert!(
        sentinel.try_wait().unwrap().is_none(),
        "the other generation was spared"
    );
    sentinel.kill().unwrap();
    sentinel.wait().unwrap();
    for dir in [&other, &session, &root.join("sessionsation"), &root] {
        std::fs::remove_dir(dir).unwrap();
    }
}

/// 1.78.0: a retirement stop whose request dies after the provider received its SIGTERM and
/// before settlement is never sent again: a replay reconciles the effect (uncertain while the
/// process still runs, then stopped). The fake counts SIGTERMs at the provider boundary.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_retirement_stop_whose_request_dies_after_the_signal_is_never_sent_again() {
    let f = fixture().await;
    let home = claude_account(&f);
    std::fs::write(home.join("fake-term-delay"), "3").unwrap();
    let mut child = f
        .command(&["run", "--account", "claude:personal"])
        .current_dir(&f.project)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let pid = child.id();
    wait_for("fake claude launch", || {
        home.join("sessions").join(format!("{pid}.json")).exists()
    });
    let conversation = read(&home.join("fake-launch-new"))
        .lines()
        .find_map(|l| l.strip_prefix("session="))
        .unwrap()
        .to_owned();
    let s = by_conversation(&f, &conversation);
    let mut args = vec!["api".to_owned()];
    args.extend(stop_args(&s));
    args.extend(["--retirement".into(), "R".into()]);
    let argv: Vec<&str> = args.iter().map(String::as_str).collect();
    let calls = || read(&home.join("fake-term-count")).lines().count();
    let mut owner = f
        .command(&argv)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_for("the provider received the stop", || calls() == 1);
    owner.kill().unwrap(); // the request dies before it settles
    owner.wait().unwrap();
    let uncertain = f.run(&argv);
    let text = String::from_utf8_lossy(&uncertain.stderr);
    assert!(
        !uncertain.status.success() && text.contains("STOP_OUTCOME_UNCERTAIN"),
        "{text}"
    );
    child.wait().unwrap(); // the provider's own exit, after its delay
    let out = f.run(&argv);
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["result"]["phase"], "complete", "{v}");
    assert_eq!(v["result"]["retirement"]["id"], "R", "{v}");
    let replay: Value = serde_json::from_slice(&f.run(&argv).stdout).unwrap();
    assert_eq!(
        (&replay["result"]["id"], &replay["result"]["replayed"]),
        (&v["result"]["id"], &json!(true))
    );
    assert_eq!(calls(), 1, "exactly one provider call across the cut");
}
