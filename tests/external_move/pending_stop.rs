//! Contract 1.73.12: a stop waiting for an answer is named, listed and joined.
use super::*;

fn run(f: &Fixture, args: &[&str]) -> (bool, Value) {
    let o = Command::new(binary())
        .env("TMUX", format!("{},1,0", f.socket))
        .env("SESSIONSATION_OPERATION_WAIT_MS", "1500")
        .arg("--data-dir")
        .arg(&f.paths.root)
        .arg("api")
        .args(args)
        .output()
        .unwrap();
    let text = if o.stdout.is_empty() {
        &o.stderr
    } else {
        &o.stdout
    };
    let v = serde_json::from_slice(text)
        .unwrap_or_else(|e| panic!("{args:?}: {e}: {}", String::from_utf8_lossy(text)));
    (o.status.success(), v)
}

fn session(f: &Fixture) -> Value {
    f.invoke(&["api", "state"])["result"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["conversation_id"] == ID)
        .unwrap()
        .clone()
}

/// The live incident of 1.73.12: a stop asks whether to end a background terminal, and the
/// caller does not answer. State lists the question; a repeated stop answers that job; the
/// refusals of other lifecycle operations name it and how to answer it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn codex_stop_awaiting_background_approval_is_named_listed_and_joined() {
    let f = Fixture::new().await;
    f.live(ID, false);
    f.a.lock().unwrap().background = true;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let call = |verb: &str, extra: &[&str]| {
        let s = session(&f);
        let (id, g) = (s["id"].as_str().unwrap(), s["generation"].as_str().unwrap());
        let args = [verb, "--session", id, "--expected-generation", g];
        run(&f, &[&args[..], extra].concat())
    };
    let (ok, first) = call("stop", &[]);
    assert!(ok, "{first}");
    let id = first["result"]["id"].as_str().unwrap().to_owned();
    let asked = f.wait(&id, "awaiting_background_approval").await;
    let (question, at) = (&asked["detail"], &asked["expires_at"]);
    let respond = format!("api respond {id} yes|no --sequence 1");
    let named = format!(
        "SESSION_OPERATION_IN_PROGRESS: operation {id} (stop, phase awaiting_background_approval); it waits for an answer: {respond} before expires_at {at} (unix seconds; unanswered, it settles as declined)"
    );
    // State, live and cached, lists the job with its question and how to answer it.
    let listed = json!([{"id":id,"kind":"stop","phase":"awaiting_background_approval",
        "created_at":asked["created_at"],"expires_at":at,"unresolved":false,"question":question,
        "confirmation_seq":1,"resolve":respond}]);
    assert_eq!(session(&f)["pending_operations"], listed);
    let cached = f.invoke(&["api", "state", "--cached"])["result"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["conversation_id"] == ID)
        .unwrap()["pending_operations"]
        .clone();
    assert_eq!(cached, listed);
    // A repeated stop answers the same job; with --wait (which no wait can finish) at once,
    // with the code, the named message and the job.
    let (ok, again) = call("stop", &[]);
    assert!(ok, "{again}");
    assert_eq!(again["result"]["id"], id.as_str());
    assert_eq!(again["result"]["phase"], "awaiting_background_approval");
    assert_eq!(&again["result"]["detail"], question);
    assert_eq!(again["result"]["confirmation_seq"], 1);
    let lead = [
        "--interrupt",
        "--wait",
        "--disable-auto-start",
        "--discard-queued",
    ];
    for extra in [&["--wait"][..], &lead[..]] {
        let (ok, v) = call("stop", extra);
        assert!(!ok, "{v}");
        assert_eq!(v["error"]["code"], "SESSION_OPERATION_IN_PROGRESS", "{v}");
        assert_eq!(v["error"]["message"], named.as_str(), "{v}");
        assert_eq!(v["error"]["operation"]["id"], id.as_str(), "{v}");
        assert_eq!(&v["error"]["operation"]["detail"], question, "{v}");
    }
    // Other lifecycle operations keep their codes and name the job.
    let (ok, v) = call("restart", &[]);
    assert!(!ok, "{v}");
    assert_eq!(v["error"]["code"], "SESSION_OPERATION_IN_PROGRESS", "{v}");
    let message = v["error"]["message"].as_str().unwrap();
    assert!(
        message.starts_with(&format!("{named}; it is a different request")),
        "{v}"
    );
    let s = session(&f);
    let confirm = [
        "--request-id",
        "abababab-abab-4bab-8bab-abababababab",
        "--confirm",
    ];
    let (ok, v) = call(
        "archive",
        &[&confirm[..], &[s["id"].as_str().unwrap()]].concat(),
    );
    assert!(!ok, "{v}");
    assert_eq!(v["error"]["code"], "SESSION_ACTIVE", "{v}");
    let detail = named.trim_start_matches("SESSION_OPERATION_IN_PROGRESS: ");
    assert_eq!(
        v["error"]["message"],
        format!("SESSION_ACTIVE: {detail}"),
        "{v}"
    );
    f.invoke(&["move-response", &id, "no", "--sequence", "1"]);
    f.wait(&id, "cancelled").await;
    assert_eq!(session(&f)["pending_operations"], json!([]));
}

/// Asks the background-terminal question of a new stop, then ends its worker and moves the
/// job past the 10 s start grace: the live case of 1.73.12 (a question with no worker).
async fn orphaned_question(f: &Fixture) -> (String, PathBuf) {
    f.live(ID, false);
    f.a.lock().unwrap().background = true;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let s = session(f);
    let (sid, g) = (s["id"].as_str().unwrap(), s["generation"].as_str().unwrap());
    let (ok, first) = run(f, &["stop", "--session", sid, "--expected-generation", g]);
    assert!(ok, "{first}");
    let id = first["result"]["id"].as_str().unwrap().to_owned();
    f.wait(&id, "awaiting_background_approval").await;
    let path = kill_worker(f, &id).await;
    let mut job: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    job["created_at"] = json!(job["created_at"].as_i64().unwrap() - 30);
    fs::write(&path, job.to_string()).unwrap();
    (id, path)
}

/// Ends the job's handoff worker and returns the job's journal path.
async fn kill_worker(f: &Fixture, id: &str) -> PathBuf {
    let worker = fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .find(|e| {
            fs::read(e.path().join("cmdline")).is_ok_and(|c| {
                let c = String::from_utf8_lossy(&c);
                c.contains("handoff-worker") && c.contains(id)
            })
        })
        .map(|e| e.file_name().to_string_lossy().parse::<i32>().unwrap())
        .expect("the stop's worker");
    unsafe { libc::kill(worker, libc::SIGKILL) };
    let until = Instant::now() + Duration::from_secs(10);
    while fs::read(format!("/proc/{worker}/cmdline")).is_ok_and(|c| !c.is_empty()) {
        assert!(Instant::now() < until, "the worker did not exit");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    f.paths
        .root
        .join(sessionsation::layout::HANDOFF_JOBS)
        .join(format!("{id}.json"))
}

/// The live incident of 1.73.13: a stop journaled `queued` whose worker never started (no
/// `<id>.worker-lock`), `age` seconds old. Its question is gone, so a new worker ends the session.
async fn unstarted_stop(f: &Fixture, age: i64) -> (String, PathBuf) {
    let (id, path) = orphaned_question(f).await;
    // Lock first: a queued job with a worker lock and no worker is one the sweep fails.
    fs::remove_file(path.with_extension("worker-lock")).unwrap();
    f.a.lock().unwrap().background = false;
    let mut job: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    job["phase"] = json!("queued");
    job["detail"] = json!("Verifying the selected conversation before handoff.");
    job["confirmation_seq"] = json!(0);
    job["created_at"] = json!(daemon::now() - age);
    fs::write(&path, job.to_string()).unwrap();
    (id, path)
}

fn phase(path: &Path) -> Value {
    serde_json::from_slice::<Value>(&fs::read(path).unwrap()).unwrap()["phase"].clone()
}

/// Rapid repeat stops join the stop whose worker never started and start it: one job, which
/// ends the session (1.73.12 joined it and left it queued for ever).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rapid_repeat_stops_start_the_stop_whose_worker_never_started() {
    let f = Fixture::new().await;
    let (id, _) = unstarted_stop(&f, 0).await;
    for _ in 0..2 {
        let s = session(&f);
        let (sid, g) = (s["id"].as_str().unwrap(), s["generation"].as_str().unwrap());
        let (ok, again) = run(&f, &["stop", "--session", sid, "--expected-generation", g]);
        assert!(ok, "{again}");
        // Joined, or (once that job ended the session) already stopped: never a second job.
        let r = &again["result"];
        assert!(
            r["id"] == id.as_str() || r["already_stopped"] == true,
            "{again}"
        );
    }
    f.wait(&id, "complete").await;
    let jobs = f.paths.root.join(sessionsation::layout::HANDOFF_JOBS);
    let count = fs::read_dir(&jobs)
        .unwrap()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .count();
    assert_eq!(count, 1);
    assert_eq!(session(&f)["pending_operations"], json!([]));
}

/// The supervisor sweep starts a stop whose worker never started once it is past the grace.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_starts_a_stop_whose_worker_never_started() {
    let f = Fixture::new().await;
    let (id, _) = unstarted_stop(&f, 30).await;
    // `moves` reads the job only; the daemon's sweep starts its worker.
    f.wait(&id, "complete").await;
}

/// `api cancel-operation` settles a queued stop no worker runs at once (1.73.12 only wrote a
/// cancel request that nothing read).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_queued_stop_without_a_worker_is_cancelled_at_once() {
    let f = Fixture::new().await;
    let (id, path) = unstarted_stop(&f, 0).await;
    let (ok, v) = run(&f, &["cancel-operation", &id]);
    assert!(ok, "{v}");
    let job: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(job["phase"], "cancelled", "{job}");
    assert_eq!(job["detail"], "move cancelled; source history retained");
    assert_eq!(session(&f)["pending_operations"], json!([]));
    assert_eq!(session(&f)["availability"], "running");
}

/// A queued stop whose worker died, on a session that exited meanwhile: `state` (live and
/// cached) lists the job admission refuses for, unresolved with `api recover ID`; the archive
/// refusal names it with the same command; recover settles it and the archive runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_whose_worker_died_is_listed_and_named_alike_until_recovered() {
    let f = Fixture::new().await;
    let (id, path) = orphaned_question(&f).await;
    f.a.lock().unwrap().threads.get_mut(ID).unwrap()["historyMode"] = json!("paginated");
    let mut job: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let pane = job["source"]["pane"].as_str().unwrap().to_owned();
    let pane = pane.as_str();
    tmux(
        &f.socket,
        &["set-option", "-p", "-t", pane, "remain-on-exit", "on"],
    );
    unsafe { libc::kill(job["source"]["pid"].as_i64().unwrap() as i32, libc::SIGKILL) };
    let until = Instant::now() + Duration::from_secs(10);
    while tmux(
        &f.socket,
        &["display-message", "-p", "-t", pane, "#{pane_dead}"],
    ) != "1"
    {
        assert!(Instant::now() < until, "the source pane did not die");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // Only now (the pane is dead) queued: the sweep fails one whose source still runs.
    job["phase"] = json!("queued");
    fs::write(&path, job.to_string()).unwrap();
    let resolve = format!("api recover {id}");
    let listed = json!([{"id":id,"kind":"stop","phase":"failed","created_at":job["created_at"],
        "expires_at":job["expires_at"],"unresolved":true,"question":null,"confirmation_seq":null,
        "resolve":resolve}]);
    let s = session(&f);
    assert_eq!(s["pending_operations"], listed, "{s}");
    let cached = f.invoke(&["api", "state", "--cached"])["result"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["conversation_id"] == ID)
        .unwrap()["pending_operations"]
        .clone();
    assert_eq!(cached, listed);
    let archive = |s: &Value, request: &str| {
        let sid = s["id"].as_str().unwrap();
        let g = s["generation"].as_str().unwrap();
        let args = ["archive", "--session", sid, "--expected-generation", g];
        run(
            &f,
            &[&args[..], &["--request-id", request, "--confirm", sid]].concat(),
        )
    };
    let (ok, v) = archive(&s, "acacacac-acac-4cac-8cac-acacacacacac");
    assert!(!ok, "{v}");
    let named = format!("operation {id} (stop, phase failed); its worker is gone: {resolve}");
    assert!(
        v["error"]["message"].as_str().unwrap().ends_with(&named),
        "{v}"
    );
    assert_eq!(
        phase(&path),
        "queued",
        "the sweep leaves a dead source pane to recover"
    );
    let (ok, v) = run(&f, &["recover", &id]);
    assert!(ok, "{v}");
    assert_eq!(phase(&path), "complete");
    let s = session(&f);
    assert_eq!(s["pending_operations"], json!([]), "{s}");
    let (ok, v) = archive(&s, "adadadad-adad-4dad-8dad-adadadadadad");
    assert!(ok, "{v}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_question_without_a_worker_stays_listed_joined_and_answerable() {
    let f = Fixture::new().await;
    let (id, _) = orphaned_question(&f).await;
    let listed = session(&f)["pending_operations"].clone();
    assert_eq!(listed[0]["id"], id.as_str(), "{listed}");
    assert_eq!(
        listed[0]["phase"], "awaiting_background_approval",
        "{listed}"
    );
    assert_eq!(listed[0]["confirmation_seq"], 1, "{listed}");
    let respond = format!("api respond {id} yes|no --sequence 1");
    assert_eq!(listed[0]["resolve"], respond.as_str(), "{listed}");
    assert!(
        listed[0]["question"]
            .as_str()
            .unwrap()
            .contains("background terminal")
    );
    let s = session(&f);
    let (sid, g) = (s["id"].as_str().unwrap(), s["generation"].as_str().unwrap());
    let (ok, again) = run(&f, &["stop", "--session", sid, "--expected-generation", g]);
    assert!(ok, "{again}");
    assert_eq!(
        again["result"]["id"],
        id.as_str(),
        "joined, not a second job: {again}"
    );
    let jobs = f.paths.root.join(sessionsation::layout::HANDOFF_JOBS);
    let count = fs::read_dir(&jobs)
        .unwrap()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .count();
    assert_eq!(count, 1);
    // The live sequence: the answer starts a worker that takes it and ends the session.
    let (ok, v) = run(&f, &["respond", &id, "yes", "--sequence", "1"]);
    assert!(ok, "{v}");
    // Another worker for the job (as a second answer may start) exits on the lock, harmlessly.
    let second = command(&f.paths.root, &f.socket, &["handoff-worker", "--job", &id]);
    assert!(!second.status.success());
    f.wait(&id, "complete").await;
    assert!(!f.a.lock().unwrap().background);
    assert_eq!(session(&f)["pending_operations"], json!([]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_question_without_a_worker_is_declined_by_no() {
    let f = Fixture::new().await;
    let (id, _) = orphaned_question(&f).await;
    let (ok, v) = run(&f, &["respond", &id, "no", "--sequence", "1"]);
    assert!(ok, "{v}");
    let job = f.wait(&id, "cancelled").await;
    assert_eq!(
        job["detail"],
        "confirmation declined; source history retained"
    );
    assert!(
        f.a.lock().unwrap().background,
        "declining leaves the source running"
    );
}

/// 1.73.10 still holds without a worker: past `expires_at` the question settles as declined.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_expired_stop_question_without_a_worker_settles_declined() {
    let f = Fixture::new().await;
    let (id, path) = orphaned_question(&f).await;
    let mut raw: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    raw["expires_at"] = json!(daemon::now() - 1);
    fs::write(&path, raw.to_string()).unwrap();
    let job = f.wait(&id, "cancelled").await;
    assert_eq!(
        job["detail"],
        "confirmation declined; source history retained"
    );
    assert_eq!(session(&f)["pending_operations"], json!([]));
}

/// `api cancel-operation` settles a stop question no worker reads at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_question_without_a_worker_is_cancelled_at_once() {
    let f = Fixture::new().await;
    let (id, _) = orphaned_question(&f).await;
    let (ok, v) = run(&f, &["cancel-operation", &id]);
    assert!(ok, "{v}");
    let job = f.wait(&id, "cancelled").await;
    assert_eq!(job["detail"], "move cancelled; source history retained");
    assert!(f.a.lock().unwrap().background, "the source keeps running");
}

/// A no to a stop question whose source pane died: the worker it starts records the decline
/// (it is not left awaiting until expiry).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_no_with_a_dead_source_pane_is_recorded_by_a_worker() {
    let f = Fixture::new().await;
    let (id, path) = orphaned_question(&f).await;
    let job: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let pane = job["source"]["pane"].as_str().unwrap();
    tmux(
        &f.socket,
        &["set-option", "-p", "-t", pane, "remain-on-exit", "on"],
    );
    unsafe { libc::kill(job["source"]["pid"].as_i64().unwrap() as i32, libc::SIGKILL) };
    let until = Instant::now() + Duration::from_secs(10);
    while tmux(
        &f.socket,
        &["display-message", "-p", "-t", pane, "#{pane_dead}"],
    ) != "1"
    {
        assert!(Instant::now() < until, "the source pane did not die");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let (ok, v) = run(&f, &["respond", &id, "no", "--sequence", "1"]);
    assert!(ok, "{v}");
    let job = f.wait(&id, "cancelled").await;
    let detail = job["detail"].as_str().unwrap();
    assert!(detail.starts_with("confirmation declined"), "{job}");
}
