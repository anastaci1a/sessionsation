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
        "created_at":asked["created_at"],"expires_at":at,"question":question,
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
