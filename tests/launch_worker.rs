#![allow(
    clippy::disallowed_methods,
    reason = "integration tests are exempt from owned roles (src/guard.rs)"
)]
//! Contract 1.68.1: the detached `launch-worker` and the receipt reconcile that judges it.
use fs2::FileExt;
use serde_json::{Value, json};
use std::{
    io::{BufRead, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

fn binary() -> &'static str {
    env!("CARGO_BIN_EXE_sessionsation")
}
fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}
struct Fixture {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    id: String,
}
impl Fixture {
    /// An `admitted` receipt as `api launch start` journals it before spawning the worker.
    /// The account does not exist, so a worker that runs ends it `failed` in validation.
    fn admitted(edit: impl FnOnce(&mut Value)) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("state");
        sessionsation::paths::Paths::new(Some(root.clone())).unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        let project = tmp.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let mut receipt = json!({"version":1,"request":{"version":1,"request_id":id,
            "account_id":"codex:absent","name":"probe","host":{"session":"fixture",
            "socket":tmp.path().join("host.sock")},"space":{"kind":"existing","id":"w1"},
            "directory":{"path":project,"create":[],"confirmed_existing":true}},
            "phase":"admitted","detail":null,"workspace_id":null,"tab_id":null,"pane_id":null,
            "conversation_id":null,"session_id":null,"generation":null,"created_directories":[],
            "created_at":now(),"updated_at":now()});
        edit(&mut receipt);
        let f = Self {
            _tmp: tmp,
            root,
            id,
        };
        std::fs::create_dir_all(f.file("json").parent().unwrap()).unwrap();
        std::fs::write(f.file("json"), receipt.to_string()).unwrap();
        f
    }
    fn file(&self, extension: &str) -> PathBuf {
        self.root
            .join(sessionsation::layout::LAUNCHES)
            .join(format!("{}.{extension}", self.id))
    }
    fn receipt(&self) -> Value {
        serde_json::from_slice(&std::fs::read(self.file("json")).unwrap()).unwrap()
    }
    /// `api launch status`: the reconcile every client poll runs.
    fn status(&self) -> Value {
        let (ok, v) = cli(
            self,
            &["api", "launch", "status", "--request-id", &self.id],
            None,
        );
        assert!(ok, "{v}");
        v["result"].clone()
    }
    fn wait_phase(&self, done: impl Fn(&str) -> bool) -> Value {
        let until = Instant::now() + Duration::from_secs(30);
        loop {
            let r = self.receipt();
            if done(r["phase"].as_str().unwrap()) {
                return r;
            }
            assert!(Instant::now() < until, "{r}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}
fn start_time(pid: u32) -> u64 {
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
fn wait_exit(child: &mut std::process::Child) -> std::process::ExitStatus {
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        assert!(Instant::now() < until, "the worker did not finish");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A status probe (`worker_stopped`) takes the worker lock for an instant. A worker that
/// starts in that instant waits for it instead of exiting with `EWOULDBLOCK`, so the probe
/// can never turn a live launch into "Worker exited before terminal handoff".
#[test]
fn a_status_probe_holding_the_lock_cannot_make_the_worker_fail() {
    let f = Fixture::admitted(|_| {});
    let probe = sessionsation::paths::lock_file(&f.file("worker.lock")).unwrap();
    probe.lock_exclusive().unwrap();
    let mut worker = Command::new(binary())
        .arg("--data-dir")
        .arg(&f.root)
        .args(["launch-worker", &f.id])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(400));
    let early = worker.try_wait().unwrap();
    probe.unlock().unwrap();
    let status = wait_exit(&mut worker);
    assert!(
        early.is_none(),
        "the worker gave up while a probe held its lock"
    );
    assert!(status.success(), "{status}");
    let r = f.receipt();
    assert_eq!(r["phase"], "failed", "{r}");
    let detail = r["detail"].as_str().unwrap();
    assert!(!detail.contains("Worker exited"), "{detail}");
}

/// A recorded worker that is still running but has not taken its lock yet (a loaded host)
/// is starting, not dead: more than 10 s after admission the launch stays `admitted`.
#[test]
fn a_slow_starting_worker_is_not_marked_failed() {
    let mut slow = Command::new("sleep").arg("30").spawn().unwrap();
    let (pid, start) = (slow.id(), start_time(slow.id()));
    let f = Fixture::admitted(|r| {
        r["created_at"] = json!(now() - 30);
        r["updated_at"] = json!(now() - 30);
        r["worker"] = json!({"pid":pid,"start":start});
    });
    let r = f.status();
    let _ = slow.kill();
    let _ = slow.wait();
    assert_eq!(r["phase"], "admitted", "{r}");
    assert_eq!(r["detail"], Value::Null, "{r}");
    // Once that exact process is gone the old rule applies again.
    assert_eq!(f.status()["phase"], "failed");
}

/// The live defect (6eaa7f8b, contract 1.67.1): the client's `timeout(1)` killed the
/// process group of `session launch` after it journaled the `admitted` receipt but before
/// its worker left that group, so no worker ever ran and the status poll 12 s later
/// reported "Worker exited before terminal handoff". Nothing was done in that state, so
/// the reconcile dispatches it once more and the worker's own outcome is reported.
#[test]
fn an_admitted_launch_whose_spawner_died_is_dispatched_once_more() {
    let f = Fixture::admitted(|r| r["updated_at"] = json!(now() - 12));
    let r = f.status();
    assert_eq!(r["phase"], "admitted", "{r}");
    assert!(r["worker"]["pid"].as_u64().is_some(), "{r}");
    let r = f.wait_phase(|p| p == "failed");
    let detail = r["detail"].as_str().unwrap();
    assert!(!detail.contains("Worker exited"), "{detail}");
    assert!(f.file("worker.lock").exists());
    assert!(f.file("worker.log").exists());
}

/// A worker that dies before its lock leaves its error in `<id>.worker.log`; a launch whose
/// recorded worker died that way is not dispatched again but fails.
#[test]
fn a_launch_worker_that_dies_early_leaves_its_stderr_in_the_log() {
    let f = Fixture::admitted(|r| r["updated_at"] = json!(now() - 12));
    // The worker opens its lock with O_NOFOLLOW: a symlink makes it fail before the lock.
    std::os::unix::fs::symlink(f.root.join("elsewhere"), f.file("worker.lock")).unwrap();
    let r = f.status();
    let worker = r["worker"].clone();
    assert_eq!(r["phase"], "admitted", "{r}");
    let until = Instant::now() + Duration::from_secs(30);
    let log = loop {
        let log = std::fs::read_to_string(f.file("worker.log")).unwrap_or_default();
        if log.contains("\"ok\":false") {
            break log;
        }
        assert!(
            Instant::now() < until,
            "no worker error in the log: {log:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(log.contains("symbolic links"), "{log}");
    assert!(log.contains(" started by "), "{log}");
    let mut r = f.receipt();
    r["updated_at"] = json!(now() - 12);
    std::fs::write(f.file("json"), r.to_string()).unwrap();
    let r = f.status();
    assert_eq!(r["phase"], "failed", "{r}");
    assert_eq!(r["worker"], worker, "dispatched more than once: {r}");
    assert!(Path::new(&f.file("worker.log")).exists());
}

// ------------------------------------------- contract 1.73.1: a dead uncertain launch settles

/// An `uncertain` receipt holding the name `probe` in Space `fixture`, its worker `worker`.
fn uncertain(worker: Option<(u32, u64)>) -> Fixture {
    let f = Fixture::admitted(|r| {
        r["phase"] = json!("uncertain");
        r["detail"] = json!("LAUNCH_ACK_UNCERTAIN");
        r["space_label"] = json!("fixture");
        if let Some((pid, start)) = worker {
            r["worker"] = json!({"pid":pid,"start":start});
        }
    });
    let paths = sessionsation::paths::Paths::new(Some(f.root.clone())).unwrap();
    sessionsation::catalog::reserve_name(&paths, Some("fixture"), "probe", &f.id).unwrap();
    f
}
/// A worker identity (pid, start time) whose process has exited.
fn dead_worker() -> (u32, u64) {
    let mut child = Command::new("true").spawn().unwrap();
    let identity = (child.id(), start_time(child.id()));
    child.wait().unwrap();
    identity
}
/// A scripted HERDR that lists Space `fixture` (w1), logs every call to `herdr.log` and refuses
/// everything else, so a dispatch is counted (`tab create`) and goes no further. With `SLOW`
/// set, its second call sleeps 6 s.
const HERDR: &str = r#"#!/bin/sh
d=$(dirname "$0")
echo "$1 $2" >> "$d/herdr.log"
if [ -n "$SLOW" ]; then n=$(($(cat "$d/slow" 2>/dev/null || echo 0) + 1)); echo $n > "$d/slow"; [ $n = 2 ] && sleep 6; fi
[ "$1 $2" = 'workspace list' ] || exit 42
printf '%s\n' '{"result":{"workspaces":[{"workspace_id":"w1","label":"fixture"}]}}'
"#;
/// Install [`HERDR`] and its socket next to the fixture's root.
fn host(f: &Fixture) {
    let dir = f.root.parent().unwrap();
    let _host = std::os::unix::net::UnixListener::bind(dir.join("host.sock"));
    let script = dir.join("herdr");
    std::fs::write(&script, HERDR).unwrap();
    std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
}
/// `sessionsation --data-dir ROOT ARGS` with [`HERDR`] first on PATH, `body` on stdin and `env`.
fn spawn(f: &Fixture, args: &[&str], body: Option<&Value>, env: &[(&str, &str)]) -> Child {
    let dir = f.root.parent().unwrap();
    let path = format!("{}:{}", dir.display(), std::env::var("PATH").unwrap());
    let mut child = Command::new(binary())
        .arg("--data-dir")
        .arg(&f.root)
        .args(args)
        .env("PATH", path)
        .envs(env.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    if let Some(body) = body {
        stdin.write_all(body.to_string().as_bytes()).unwrap();
    }
    child
}
/// Success and the envelope: stdout, or the error envelope (the last JSON line of stderr).
fn finish(child: Child) -> (bool, Value) {
    let out = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    let envelope = if out.status.success() {
        serde_json::from_slice(&out.stdout).unwrap_or_default()
    } else {
        let last = stderr
            .lines()
            .rev()
            .find_map(|l| serde_json::from_str(l).ok());
        last.unwrap_or_else(|| json!(stderr))
    };
    (out.status.success(), envelope)
}
fn cli(f: &Fixture, args: &[&str], body: Option<&Value>) -> (bool, Value) {
    finish(spawn(f, args, body, &[]))
}
/// `api launch start` of `request` against [`HERDR`].
fn start(f: &Fixture, request: &Value) -> (bool, String) {
    host(f);
    let (ok, v) = cli(f, &["api", "launch", "start"], Some(request));
    (ok, v.to_string())
}
/// The same request under a new request id: a retry of the launch with the same name.
fn retry(f: &Fixture) -> Value {
    let mut request = f.receipt()["request"].clone();
    request["request_id"] = json!(uuid::Uuid::new_v4().to_string());
    request
}

/// The live defect (2026-11-26): a launch went `uncertain`, its worker died and nothing ever
/// ran the session. The reconcile (`launch status`, the supervisor) settles it and frees the
/// name; the admission path is `a_retry_is_admitted_over_a_dead_uncertain_launch_…` (gemini).
#[test]
fn a_dead_uncertain_launch_settles_on_the_reconcile_and_frees_its_name() {
    let f = uncertain(Some(dead_worker()));
    let r = f.status();
    assert_eq!(r["phase"], "failed", "{r}");
    assert!(
        r["detail"]
            .as_str()
            .unwrap()
            .starts_with("settled: launch worker gone, no session was bound"),
        "{r}"
    );
    let paths = sessionsation::paths::Paths::new(Some(f.root.clone())).unwrap();
    sessionsation::catalog::reserve_name(&paths, Some("fixture"), "probe", "retry").unwrap();
    assert_eq!(f.status()["phase"], "failed");
}

/// The live defect (2026-12-03): the admitting process was killed after reserving the name
/// and before saving its receipt, so the session launch ended "never admitted" and a retry of
/// the name was refused. Admission frees a reservation that no receipt holds.
#[test]
fn a_reservation_no_receipt_holds_is_freed_by_the_next_admission() {
    let f = Fixture::admitted(|r| r["space_label"] = json!("fixture"));
    let paths = sessionsation::paths::Paths::new(Some(f.root.clone())).unwrap();
    let orphan = uuid::Uuid::new_v4().to_string();
    sessionsation::catalog::reserve_name(&paths, Some("fixture"), "probe", &orphan).unwrap();
    let (ok, text) = start(&f, &retry(&f));
    // The fixture account is absent: validation goes past the name and refuses the account.
    assert!(!ok && !text.contains("SESSION_NAME_EXISTS"), "{text}");
    sessionsation::catalog::reserve_name(&paths, Some("fixture"), "probe", "retry").unwrap();
}

/// Anything less certain keeps the name: no recorded worker, or a live process carrying the
/// session id (a provider's session env, or a `launch-run` argument). The refusal names the
/// uncertain launch and its abandon.
#[test]
fn a_live_or_unknown_uncertain_launch_still_refuses_the_name() {
    let refused = |f: &Fixture| {
        let (ok, text) = start(f, &retry(f));
        assert!(!ok && text.contains("SESSION_NAME_EXISTS"), "{text}");
        assert!(
            text.contains(&format!("held by the uncertain launch {}", f.id)),
            "{text}"
        );
        assert!(
            text.contains(&format!(
                "api abandon-operation --operation {0} --confirm {0}",
                f.id
            )),
            "{text}"
        );
        assert_eq!(f.receipt()["phase"], "uncertain");
    };
    refused(&uncertain(None));
    let f = uncertain(Some(dead_worker()));
    let env = sessionsation::provider::SESSION_ENV;
    let mut provider = Command::new("sleep")
        .arg("30")
        .env(env, &f.id)
        .spawn()
        .unwrap();
    let mut launch_run = Command::new("sh")
        .args(["-c", "sleep 30; :", "launch-run", &f.id])
        .spawn()
        .unwrap();
    refused(&f);
    let _ = provider.kill();
    let _ = provider.wait();
    refused(&f);
    let _ = launch_run.kill();
    let _ = launch_run.wait();
    assert_eq!(f.status()["phase"], "failed");
}

/// A retry with the request id of the uncertain record is the same request: never a new
/// worker. 1.76.0: it answers as `launch status` does, so this provably dead one settles.
#[test]
fn a_retry_with_the_same_request_id_stays_idempotent() {
    let f = uncertain(Some(dead_worker()));
    let before = f.receipt();
    let (ok, text) = start(&f, &before["request"]);
    assert!(ok && text.contains("settled: launch worker gone"), "{text}");
    let after = f.receipt();
    assert_eq!(after["phase"], "failed", "{after}");
    assert_eq!(after["worker"], before["worker"]);
    assert_eq!(dispatches(&f), 0);
}

// ------------------------------------------------ contract 1.76.0: atomic, resumable admission

/// A supervisor that reports `codex:absent` usable, so validation passes and admission commits.
fn supervisor(f: &Fixture) {
    let paths = sessionsation::paths::Paths::new(Some(f.root.clone())).unwrap();
    let listener = std::os::unix::net::UnixListener::bind(paths.control()).unwrap();
    let status = r#"{"id":1,"result":{"accounts":[{"name":"absent","provider":"codex","enabled":true,"auth_required":false}]}}"#;
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let _ = std::io::BufReader::new(&stream).read_line(&mut String::new());
            let _ = (&stream).write_all(format!("{status}\n").as_bytes());
        }
    });
}
/// A fixture with no receipt yet (its request returned), [`HERDR`] and the [`supervisor`].
fn uncommitted() -> (Fixture, Value) {
    let f = Fixture::admitted(|_| {});
    let request = f.receipt()["request"].clone();
    std::fs::remove_file(f.file("json")).unwrap();
    host(&f);
    supervisor(&f);
    (f, request)
}
fn paths(f: &Fixture) -> sessionsation::paths::Paths {
    sessionsation::paths::Paths::new(Some(f.root.clone())).unwrap()
}
/// `id` reserves `fixture:probe`, as a starter killed right after its reservation leaves it.
fn reserve(f: &Fixture, id: &str) {
    sessionsation::catalog::reserve_name(&paths(f), Some("fixture"), "probe", id).unwrap();
}
/// Whether `fixture:probe` is free (checked by reserving it for a moment).
fn name_free(f: &Fixture) -> bool {
    let free = sessionsation::catalog::reserve_name(&paths(f), Some("fixture"), "probe", "x");
    sessionsation::catalog::release_reservation(&paths(f), "x").unwrap();
    free.is_ok()
}
/// Terminals opened for the fixture (`tab create` calls): one per dispatch.
fn dispatches(f: &Fixture) -> usize {
    let log = std::fs::read_to_string(f.root.parent().unwrap().join("herdr.log"));
    log.unwrap_or_default()
        .lines()
        .filter(|l| *l == "tab create")
        .count()
}
/// The launch's worker ran out ([`HERDR`] refuses the terminal): `uncertain`, or `failed`.
fn settled(f: &Fixture) -> Value {
    f.wait_phase(|p| matches!(p, "uncertain" | "failed"))
}
fn edit(file: &Path, change: impl FnOnce(&mut Value)) {
    let mut v: Value = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
    change(&mut v);
    std::fs::write(file, v.to_string()).unwrap();
}
fn record(f: &Fixture) -> PathBuf {
    f.root
        .join(format!("operations/session-launches/{}.json", f.id))
}
/// `api session launch` of `fixture:probe` with the fixture's request id.
fn session_launch(f: &Fixture, extra: &[&str]) -> (bool, Value) {
    let dir = f.root.parent().unwrap();
    std::fs::write(dir.join("brief.txt"), "hello").unwrap();
    let path = |p: &str| dir.join(p).to_str().unwrap().to_owned();
    let (brief, project, socket) = (path("brief.txt"), path("project"), path("host.sock"));
    let mut args = vec![
        "api", "session", "launch", "--space", "w1", "--name", "probe",
    ];
    args.extend([
        "--account",
        "codex:absent",
        "--model",
        "gpt-5",
        "--brief-file",
        &brief,
    ]);
    args.extend(["--directory", &project, "--herdr-session", "fixture"]);
    args.extend(["--herdr-socket", &socket, "--request-id", &f.id]);
    args.extend(extra);
    cli(f, &args, None)
}
fn code(v: &Value) -> &str {
    v["error"]["code"].as_str().unwrap_or_default()
}

/// Receipt 1: killed between the reservation and the receipt. Nothing was committed: status
/// finds nothing, validate and dry-run go past the name, a replay admits and dispatches
/// once; past its admit-by a replay is `LAUNCH_EXPIRED` and reserves nothing.
#[test]
fn a_crash_before_the_commit_claims_nothing_and_a_replay_admits_once() {
    let (f, request) = uncommitted();
    reserve(&f, &f.id);
    let (ok, e) = cli(
        &f,
        &["api", "launch", "status", "--request-id", &f.id],
        None,
    );
    assert!(!ok && code(&e) == "LAUNCH_NOT_FOUND", "{e}");
    let (ok, v) = cli(&f, &["api", "launch", "validate"], Some(&request));
    assert!(ok && v["result"]["valid"] == true, "{v}");
    reserve(&f, &f.id);
    let (ok, v) = session_launch(&f, &["--dry-run"]);
    assert!(ok && v["result"]["valid"] == true, "{v}");
    reserve(&f, &f.id);
    let (ok, v) = cli(&f, &["api", "launch", "start"], Some(&request));
    assert!(ok && v["result"]["expires_at"].is_i64(), "{v}");
    settled(&f);
    assert_eq!(dispatches(&f), 1);

    // `session launch` killed before its commit, replayed after its admit-by (120 s).
    let (f, _) = uncommitted();
    let (ok, v) = session_launch(&f, &[]);
    assert!(ok, "{v}");
    settled(&f);
    std::fs::remove_file(f.file("json")).unwrap();
    reserve(&f, &f.id);
    edit(&record(&f), |r| {
        r["phase"] = json!("admitted");
        r["created_at"] = json!(now() - 200);
    });
    let (ok, e) = session_launch(&f, &[]);
    assert!(!ok && code(&e) == "LAUNCH_EXPIRED", "{e}");
    assert!(!f.file("json").exists() && name_free(&f));
}

/// Receipt 2: killed after the receipt, before the worker and the record's promotion.
/// `launch-status` reads `launching`; status, replay and the record's own follow-up together
/// dispatch it exactly once more.
#[test]
fn a_crash_after_the_commit_is_pending_and_dispatched_once_more() {
    let (f, _) = uncommitted();
    let (ok, v) = session_launch(&f, &[]);
    assert!(ok, "{v}");
    settled(&f);
    edit(&f.file("json"), |r| {
        r["phase"] = json!("admitted");
        r["detail"] = Value::Null;
        r["worker"] = Value::Null;
        r["updated_at"] = json!(now() - 12);
    });
    edit(&record(&f), |r| r["phase"] = json!("admitted"));
    std::fs::remove_file(f.root.parent().unwrap().join("herdr.log")).unwrap();
    let (ok, v) = cli(
        &f,
        &["api", "session", "launch-status", "--request-id", &f.id],
        None,
    );
    assert!(ok && v["result"]["phase"] == "launching", "{v}");
    assert!(f.status()["worker"]["pid"].is_u64());
    let request = f.receipt()["request"].clone();
    assert!(cli(&f, &["api", "launch", "start"], Some(&request)).0);
    f.status();
    session_launch(&f, &["--wait", "2"]);
    settled(&f);
    assert_eq!(dispatches(&f), 1);
}

/// Receipt 3: one request id started three times at once is one commit and one worker claim;
/// different input under that id is `REQUEST_ID_CONFLICT` for start and validate.
#[test]
fn concurrent_starts_of_one_request_dispatch_once() {
    let (f, request) = uncommitted();
    let starts: Vec<Child> = (0..3)
        .map(|_| spawn(&f, &["api", "launch", "start"], Some(&request), &[]))
        .collect();
    for child in starts {
        let (ok, v) = finish(child);
        assert!(ok, "{v}");
    }
    settled(&f);
    let (ok, e) = cli(&f, &["launch-worker", &f.id], None);
    assert!(
        !ok && e.to_string().contains("LAUNCH_ALREADY_DISPATCHED"),
        "{e}"
    );
    assert_eq!(dispatches(&f), 1);
    let mut other = request.clone();
    other["name"] = json!("other");
    for verb in ["start", "validate"] {
        let (ok, e) = cli(&f, &["api", "launch", verb], Some(&other));
        assert!(!ok && code(&e) == "REQUEST_ID_CONFLICT", "{verb}: {e}");
    }
}

/// Receipt 4: two requests race for one name. One commits; the other's `SESSION_NAME_EXISTS`
/// names the launch that holds it.
#[test]
fn a_foreign_race_for_one_name_commits_once_and_names_the_owner() {
    let (f, request) = uncommitted();
    let mut rival = request.clone();
    let rival_id = uuid::Uuid::new_v4().to_string();
    rival["request_id"] = json!(rival_id);
    let a = spawn(&f, &["api", "launch", "start"], Some(&request), &[]);
    let b = spawn(&f, &["api", "launch", "start"], Some(&rival), &[]);
    let ((a_ok, a), (b_ok, b)) = (finish(a), finish(b));
    assert!(a_ok != b_ok, "{a} {b}");
    let (winner, loser) = if a_ok { (&f.id, b) } else { (&rival_id, a) };
    assert_eq!(code(&loser), "SESSION_NAME_EXISTS", "{loser}");
    let message = loser["error"]["message"].as_str().unwrap();
    assert!(
        message.contains(&format!("held by launch {winner}")),
        "{message}"
    );
}

/// Receipt 5: a reservation a crashed (older) starter left. Start treats it as free; rename,
/// which never takes the admission lock, keeps refusing it until a lock observer frees it.
#[test]
fn an_orphan_is_free_for_admission_and_refused_to_rename_until_freed() {
    let (f, request) = uncommitted();
    let p = paths(&f);
    let session = uuid::Uuid::new_v4().to_string();
    sessionsation::catalog::reserve_name(&p, Some("fixture"), "other", &session).unwrap();
    let s = sessionsation::catalog::complete_reserved(
        &p,
        &session,
        Some("fixture"),
        "other",
        sessionsation::provider::ProviderId::Codex,
        "absent",
        "conversation",
        None,
        None,
    )
    .unwrap();
    let orphan = uuid::Uuid::new_v4().to_string();
    reserve(&f, &orphan);
    let e = sessionsation::catalog::rename(&p, &s.id, &s.generation(), "probe").unwrap_err();
    assert!(format!("{e:#}").starts_with("SESSION_NAME_EXISTS"), "{e:#}");
    let (ok, v) = cli(&f, &["api", "launch", "validate"], Some(&request));
    assert!(ok, "{v}");
    sessionsation::catalog::rename(&p, &s.id, &s.generation(), "probe").unwrap();
    let e = sessionsation::catalog::check_name(&p, Some("fixture"), "probe", "x").unwrap_err();
    assert!(
        format!("{e:#}").contains(&format!("used by session {}", s.id)),
        "{e:#}"
    );
    let mut renamed = sessionsation::catalog::find(&p, &s.id).unwrap();
    renamed = sessionsation::catalog::rename(&p, &s.id, &renamed.generation(), "other").unwrap();
    assert_eq!(renamed.name, "other");
    reserve(&f, &orphan);
    let (ok, v) = cli(&f, &["api", "launch", "start"], Some(&request));
    assert!(ok, "{v}");
    settled(&f);
}

/// Receipt 6: expiry bounds the first start only. Expired before its worker claimed it: the
/// worker settles `failed`/`LAUNCH_EXPIRED`, creates nothing and frees the name, and a replay
/// returns that. Expired after a start: nothing changes, the name stays held. `session launch
/// --deadline 1800` expires 600 s after its record.
#[test]
fn expiry_stops_a_first_start_only() {
    let expired = |f: &Fixture| {
        let r = f.receipt();
        assert_eq!(r["phase"], "failed", "{r}");
        assert!(
            r["detail"].as_str().unwrap().starts_with("LAUNCH_EXPIRED"),
            "{r}"
        );
        assert!(name_free(f) && dispatches(f) == 0);
        r
    };
    // Gate (a) at the worker's claim; gate (b) after a validation that outlived the expiry.
    for (expires_in, slow) in [(-1, ""), (2, "1")] {
        let f = Fixture::admitted(|r| {
            let project = PathBuf::from(r["request"]["directory"]["path"].as_str().unwrap());
            let target = project.with_file_name("new");
            r["request"]["directory"] =
                json!({"path":target,"create":[target],"confirmed_existing":false});
            r["space_label"] = json!("fixture");
            r["expires_at"] = json!(now() + expires_in);
        });
        let target = f.root.parent().unwrap().join("new");
        host(&f);
        supervisor(&f);
        std::fs::write(f.root.parent().unwrap().join("slow"), "1").unwrap();
        reserve(&f, &f.id);
        assert!(
            finish(spawn(
                &f,
                &["launch-worker", &f.id],
                None,
                &[("SLOW", slow)]
            ))
            .0
        );
        let r = expired(&f);
        assert!(!target.exists());
        let (ok, v) = cli(&f, &["api", "launch", "start"], Some(&r["request"]));
        assert!(ok && v["result"]["phase"] == "failed", "{v}");
    }
    // The reconcile settles an expired `admitted` receipt: by `expires_at`, by the legacy
    // `created_at` + 600, and with neither.
    for (key, value) in [("expires_at", now() - 1), ("created_at", now() - 601)] {
        let f = Fixture::admitted(|r| r[key] = json!(value));
        reserve(&f, &f.id);
        f.status();
        expired(&f);
    }
    let f = Fixture::admitted(|r| r["created_at"] = Value::Null);
    reserve(&f, &f.id);
    f.status();
    expired(&f);

    for phase in ["dispatching", "uncertain"] {
        let f = Fixture::admitted(|r| {
            r["phase"] = json!(phase);
            r["space_label"] = json!("fixture");
            r["expires_at"] = json!(now() - 1);
        });
        reserve(&f, &f.id);
        assert_eq!(f.status()["phase"], phase);
        assert!(!name_free(&f));
    }

    let (f, _) = uncommitted();
    assert!(session_launch(&f, &["--deadline", "1800"]).0);
    let created = serde_json::from_slice::<Value>(&std::fs::read(record(&f)).unwrap()).unwrap();
    let expires = f.receipt()["expires_at"].as_i64().unwrap();
    assert_eq!(expires, created["created_at"].as_i64().unwrap() + 600);
    settled(&f);
}

/// Receipt 7: for a launch whose session is cataloged (id = request id), start and validate
/// both answer with the existing receipt (validate no longer `SESSION_NAME_EXISTS`).
#[test]
fn validate_and_start_agree_on_a_cataloged_request() {
    let f = Fixture::admitted(|r| {
        r["phase"] = json!("running");
        r["session_id"] = r["request"]["request_id"].clone();
        r["space_label"] = json!("fixture");
    });
    let request = f.receipt()["request"].clone();
    host(&f);
    reserve(&f, &f.id);
    sessionsation::catalog::complete_reserved(
        &paths(&f),
        &f.id,
        Some("fixture"),
        "probe",
        sessionsation::provider::ProviderId::Codex,
        "absent",
        "conversation",
        None,
        None,
    )
    .unwrap();
    let (ok, v) = cli(&f, &["api", "launch", "start"], Some(&request));
    assert!(ok && v["result"]["phase"] == "running", "{v}");
    let (ok, v) = cli(&f, &["api", "launch", "validate"], Some(&request));
    assert!(ok && v["result"]["valid"] == true, "{v}");
    assert_eq!(v["result"]["existing"]["session_id"], f.id.as_str());
    assert_eq!(dispatches(&f), 0);
}

/// Receipt 10: validate holds the admission lock only for its synchronous section, so a
/// start is admitted while a validate waits on a slow host call.
#[test]
fn a_start_is_admitted_while_a_validate_waits_on_the_host() {
    let (f, request) = uncommitted();
    let mut probe = request.clone();
    probe["request_id"] = json!(uuid::Uuid::new_v4().to_string());
    probe["name"] = json!("other");
    let mut validate = spawn(
        &f,
        &["api", "launch", "validate"],
        Some(&probe),
        &[("SLOW", "1")],
    );
    let slow = f.root.parent().unwrap().join("slow");
    let until = Instant::now() + Duration::from_secs(20);
    while !std::fs::read_to_string(&slow).is_ok_and(|n| n.trim() == "2") {
        assert!(
            Instant::now() < until,
            "validate never reached its host call"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let (ok, v) = cli(&f, &["api", "launch", "start"], Some(&request));
    assert!(ok, "{v}");
    assert!(
        validate.try_wait().unwrap().is_none(),
        "the start waited for validate"
    );
    let (ok, v) = finish(validate);
    assert!(ok && v["result"]["valid"] == true, "{v}");
    settled(&f);
}
