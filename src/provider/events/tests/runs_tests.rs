//! SR-1 run table: the design's table tests (DESIGN.md §7 T1–T39, REVIEW-3 T39/T40), over
//! `observe` with fake `sleep` processes and injected boot id, CLOCK_BOOTTIME, wall time and
//! control replies.
use super::*;
use crate::provider::events::runs::M;

/// Wall seconds at B = 0 for the injected clock: t(B) = W + B.
const W: i64 = 1_800_000_000;
const ACCOUNT: &str = "codex:a";

struct Fake {
    child: std::process::Child,
    pid: u32,
    start: u64,
}
fn spawn() -> Fake {
    let child = std::process::Command::new("sleep")
        .arg("120")
        .spawn()
        .unwrap();
    let pid = child.id();
    let start = crate::external::process_start_time(pid).unwrap();
    Fake { child, pid, start }
}
fn kill(mut f: Fake) {
    f.child.kill().unwrap();
    f.child.wait().unwrap();
}
fn proc_as(
    sid: &str,
    provider: ProviderId,
    account: &str,
    f: &Fake,
    since: Option<i64>,
) -> Process {
    let row = json!({"id":sid,"conversation_id":format!("c-{sid}"),"account_id":account,"active_since":since});
    Process::of(&row, provider, f.pid, f.start).unwrap()
}
fn proc(sid: &str, f: &Fake) -> Process {
    proc_as(sid, ProviderId::Codex, ACCOUNT, f, None)
}
/// One observation at B = `b` on boot `boot-1` (wall = W + b; proof instant b + 1).
fn at(b: i64, running: Vec<Process>) -> Observation {
    Observation {
        boot: Some("boot-1".into()),
        b: b as f64,
        wall: (W + b) as f64,
        now_b: Some(b as f64 + 1.0),
        running,
        ..Default::default()
    }
}
fn fold(paths: &Paths, o: Observation) -> Folded {
    observe(paths, &[], o).unwrap()
}
fn view_at(paths: &Paths, f: &Folded, sessions: &[&str], since: Option<i64>) -> Value {
    let sessions: Vec<String> = sessions.iter().map(|s| s.to_string()).collect();
    let state = json!({"cut":f.cut,"snapshot":{},"sessions":[]});
    let q = RunQuery {
        sessions: &sessions,
        since,
    };
    runs_view(paths, &state, Some(f.open.clone()), &q).unwrap()
}
fn rows(v: &Value, sid: &str) -> Vec<Value> {
    let all = v["rows"].as_array().unwrap();
    all.iter()
        .filter(|r| r["session_id"] == sid)
        .cloned()
        .collect()
}
fn complete(v: &Value, sid: &str) -> bool {
    let c = v["completeness"].as_array().unwrap();
    c.iter().find(|c| c["session_id"] == sid).unwrap()["complete"] == true
}
fn gap_reasons(v: &Value) -> Vec<String> {
    let gaps = v["gaps"].as_array().unwrap();
    gaps.iter()
        .map(|g| g["reason"].as_str().unwrap().to_owned())
        .collect()
}
fn ended(v: &Value, sid: &str) -> Vec<String> {
    let rows = rows(v, sid);
    rows.iter()
        .filter_map(|r| r["end_reason"].as_str().map(str::to_owned))
        .collect()
}

#[test]
fn t1_a_process_running_at_the_first_observation_starts_there_behind_before_history() {
    let (_d, paths) = paths();
    let p = spawn();
    let f = fold(&paths, at(100, vec![proc("s1", &p)]));
    let v = view_at(&paths, &f, &["s1", "s2"], None);
    let r = &rows(&v, "s1")[0];
    assert_eq!(
        (r["start"].as_i64(), r["start_latest"].as_i64()),
        (Some(W + 100), Some(W + 100))
    );
    assert_eq!(v["history_from"], W + 100);
    assert!(gap_reasons(&v).contains(&"before_history".to_string()));
    // Its history before the first observation is unknown; a sid not running then is complete.
    assert!(!complete(&v, "s1") && complete(&v, "s2"), "{v}");
    // The journal has the run's start, from the supervisor, for every provider (here Codex).
    let e: Vec<_> = read_all(&paths)
        .into_iter()
        .filter(|e| e.kind == "session_started")
        .collect();
    assert_eq!(
        (e.len(), e[0].source.as_str(), e[0].at),
        (1, "supervisor", W + 100)
    );
    kill(p);
}

#[test]
fn t2_t3_start_is_active_since_when_born_after_p_else_p() {
    let (_d, paths) = paths();
    fold(&paths, at(100, vec![]));
    let (a, b, c) = (spawn(), spawn(), spawn());
    let born = proc_as("born", ProviderId::Codex, ACCOUNT, &a, Some(W + 130));
    let spare = proc_as("spare", ProviderId::Claude, "claude:x", &b, None);
    let early = proc_as(
        "early",
        ProviderId::Antigravity,
        "antigravity:y",
        &c,
        Some(W + 50),
    );
    let f = fold(&paths, at(150, vec![born, spare, early]));
    let v = view_at(&paths, &f, &[], None);
    let se = |sid| {
        let r = &rows(&v, sid)[0];
        (
            r["start"].as_i64().unwrap(),
            r["start_latest"].as_i64().unwrap(),
        )
    };
    assert_eq!(se("born"), (W + 130, W + 130));
    assert_eq!(se("spare"), (W + 100, W + 150));
    assert_eq!(se("early"), (W + 100, W + 150));
    for p in [a, b, c] {
        kill(p);
    }
}

#[test]
fn t4_a_crash_ends_exited_at_the_proof_instant_for_every_provider() {
    for provider in [
        ProviderId::Claude,
        ProviderId::Codex,
        ProviderId::Antigravity,
        ProviderId::Gemini,
    ] {
        let (_d, paths) = paths();
        fold(&paths, at(100, vec![]));
        let p = spawn();
        let account = format!("{}:a", provider.as_str());
        fold(
            &paths,
            at(120, vec![proc_as("s1", provider, &account, &p, None)]),
        );
        kill(p);
        let f = fold(&paths, at(140, vec![]));
        let v = view_at(&paths, &f, &["s1"], None);
        let r = &rows(&v, "s1")[0];
        assert_eq!(r["end_reason"], "exited", "{provider:?}");
        assert_eq!(
            (r["end"].as_i64(), r["end_earliest"].as_i64()),
            (Some(W + 141), Some(W + 120))
        );
        let e = read_all(&paths);
        let end = e.iter().find(|e| e.kind == "session_ended").unwrap();
        assert_eq!(
            (end.provider.as_str(), end.at),
            (provider.as_str(), W + 141)
        );
        assert_eq!(end.detail["reason"], "exited");
    }
}

#[test]
fn t5_pid_reuse_exits_the_old_run_and_opens_a_new_row() {
    let (_d, paths) = paths();
    fold(&paths, at(100, vec![]));
    let p = spawn();
    // The old identity: the same pid with another /proc start (a reused pid).
    let mut old = proc("s1", &p);
    old.process_start = p.start - 1;
    fold(&paths, at(120, vec![old]));
    let f = fold(&paths, at(140, vec![proc("s2", &p)]));
    let v = view_at(&paths, &f, &[], None);
    assert_eq!(ended(&v, "s1"), ["exited"]);
    assert_eq!(rows(&v, "s2")[0]["end"], Value::Null);
    kill(p);
}

#[test]
fn t6_t7_a_new_process_or_account_on_the_same_sid_replaces_the_run() {
    let (_d, paths) = paths();
    fold(&paths, at(100, vec![]));
    let (p, q) = (spawn(), spawn());
    fold(&paths, at(120, vec![proc("s1", &p)]));
    fold(&paths, at(140, vec![proc("s1", &q)]));
    // T7: the same pid under another account.
    let f = fold(
        &paths,
        at(
            160,
            vec![proc_as("s1", ProviderId::Codex, "codex:b", &q, None)],
        ),
    );
    let v = view_at(&paths, &f, &[], None);
    let r = rows(&v, "s1");
    assert_eq!(r.len(), 3);
    assert_eq!(ended(&v, "s1"), ["replaced", "replaced"]);
    assert_eq!(r[2]["account_id"], "codex:b");
    assert_eq!(r[2]["end"], Value::Null);
    kill(p);
    kill(q);
}

#[test]
fn t8_t26_a_switch_to_another_sid_reassigns_and_a_switch_back_reopens() {
    let (_d, paths) = paths();
    fold(&paths, at(100, vec![]));
    let p = spawn();
    fold(&paths, at(120, vec![proc("a", &p)]));
    fold(&paths, at(140, vec![proc("b", &p)]));
    let f = fold(&paths, at(160, vec![proc("a", &p)]));
    let v = view_at(&paths, &f, &[], None);
    let (a, b) = (rows(&v, "a"), rows(&v, "b"));
    assert_eq!((a.len(), b.len()), (2, 1));
    assert_eq!(ended(&v, "a"), ["reassigned"]);
    assert_eq!(ended(&v, "b"), ["reassigned"]);
    // The overlap of the old end and the new start is at most M.
    let overlap = a[0]["end"].as_i64().unwrap() - b[0]["start"].as_i64().unwrap();
    assert!((0..=M).contains(&overlap), "{overlap}");
    assert_eq!(a.iter().filter(|r| r["end"].is_null()).count(), 1);
    kill(p);
}

#[test]
fn t9_a_reboot_ends_at_the_new_boot_origin_and_opens_a_new_row() {
    let (_d, paths) = paths();
    fold(&paths, at(100, vec![]));
    let p = spawn();
    fold(&paths, at(120, vec![proc("s1", &p)]));
    // The new boot: B restarts at 5, wall 10 000 s later; the same pid/start/account.
    let mut o = at(5, vec![proc("s1", &p)]);
    (o.boot, o.wall) = (Some("boot-2".into()), (W + 10_005) as f64);
    let f = fold(&paths, o);
    let v = view_at(&paths, &f, &[], None);
    let r = rows(&v, "s1");
    assert_eq!(ended(&v, "s1"), ["reboot"]);
    assert_eq!(r[0]["end"], W + 10_000);
    assert_eq!(
        (r[1]["boot_id"].as_str(), r[1]["end"].is_null()),
        (Some("boot-2"), true)
    );
    kill(p);
}

#[test]
fn t10_t23_a_probe_failure_keeps_the_run_open_and_the_window_incomplete() {
    let (_d, paths) = paths();
    fold(&paths, at(100, vec![]));
    let p = spawn();
    fold(&paths, at(120, vec![proc("s1", &p)]));
    let mut o = at(140, vec![]);
    o.fail(ProviderId::Codex, ACCOUNT);
    let f = fold(&paths, o);
    let v = view_at(&paths, &f, &["s1"], None);
    assert_eq!(rows(&v, "s1")[0]["end"], Value::Null);
    assert_eq!(gap_reasons(&v), ["probe_failed"]);
    // Healed: the same identity seen at both bounding observations covers the gap for s1 (and
    // only s1); T23: s2, first seen at the heal, may have run inside it.
    let q = spawn();
    let f = fold(&paths, at(160, vec![proc("s1", &p), proc("s2", &q)]));
    let v = view_at(&paths, &f, &["s1", "s2"], None);
    assert!(complete(&v, "s1") && !complete(&v, "s2"), "{v}");
    assert_eq!(rows(&v, "s2")[0]["start"], W + 160);
    kill(p);
    kill(q);
}

#[test]
fn t11_t33_spaced_observations_are_observer_down_and_steady_ones_no_gap() {
    let (_d, paths) = paths();
    for b in (100..=200).step_by(20) {
        fold(&paths, at(b, vec![]));
    }
    let f = fold(&paths, at(220, vec![]));
    assert!(gap_reasons(&view_at(&paths, &f, &[], None)).is_empty());
    let f = fold(&paths, at(340, vec![]));
    let v = view_at(&paths, &f, &[], None);
    assert_eq!(gap_reasons(&v), ["observer_down"]);
    assert_eq!(
        (v["gaps"][0]["from"].as_i64(), v["gaps"][0]["to"].as_i64()),
        (Some(W + 220), Some(W + 340))
    );
}

#[test]
fn t12_t31_a_hook_start_no_run_covers_is_an_unobserved_start() {
    let (_d, paths) = paths();
    fold(&paths, at(100, vec![]));
    let p = spawn();
    fold(&paths, at(110, vec![proc("open", &p)]));
    with_state(&paths, |s, _| {
        s.runs.witness("lost", W + 110);
        s.runs.witness("open", W + 110); // T31: a resume during a run
        Ok(())
    })
    .unwrap();
    // Not due before t + M.
    fold(&paths, at(160, vec![proc("open", &p)]));
    let f = fold(&paths, at(175, vec![proc("open", &p)]));
    let v = view_at(&paths, &f, &[], None);
    let lost: Vec<_> = v["gaps"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|g| g["session_id"] == "lost")
        .collect();
    assert_eq!(lost.len(), 1);
    assert_eq!(
        (
            lost[0]["reason"].as_str(),
            lost[0]["from"].as_i64(),
            lost[0]["to"].as_i64()
        ),
        (Some("unobserved_start"), Some(W + 50), Some(W + 170))
    );
    assert!(complete(&v, "open"));
    kill(p);
}

#[test]
fn t13_t37_identity_unknown_then_running_covers_the_launch_gap() {
    let (_d, paths) = paths();
    fold(&paths, at(100, vec![])); // P0
    let p = spawn();
    // The host is starting: running without an identity (the process was born at 110).
    let row = json!({"id":"h1","conversation_id":"c-h1","account_id":"claude:x"});
    let mut o = at(120, vec![]);
    o.see(&row, ProviderId::Claude, None, None);
    let f = fold(&paths, o);
    assert_eq!(
        gap_reasons(&view_at(&paths, &f, &[], None)),
        ["identity_unknown"]
    );
    let child = proc_as("h1", ProviderId::Claude, "claude:x", &p, Some(W + 110));
    let f = fold(&paths, at(140, vec![child]));
    let v = view_at(&paths, &f, &["h1"], None);
    let r = &rows(&v, "h1")[0];
    let gap = &view_at(&paths, &f, &[], None)["gaps"][0];
    assert_eq!(
        (gap["from"].as_i64(), gap["covered_by"].clone()),
        (Some(W + 100), json!(["h1"]))
    );
    assert!(r["start"].as_i64().unwrap() <= W + 100);
    assert!(complete(&v, "h1"), "{v}");
    kill(p);
}

#[test]
fn t14_t15_t20_two_tuis_are_two_rows_and_duplicate_rows_one() {
    let (_d, paths) = paths();
    fold(&paths, at(100, vec![]));
    let (p, q) = (spawn(), spawn());
    let mut a = proc("a", &p);
    let mut b = proc("b", &q);
    (a.server, b.server) = (Some((1, 2)), Some((1, 2)));
    // A duplicate catalog row of a's conversation: the attached row owns the process.
    let mut dup = proc("dup", &p);
    (dup.conversation_id, dup.attached) = (a.conversation_id.clone(), true);
    let running = vec![a, b, dup];
    let f = fold(&paths, at(120, running.clone()));
    let v = view_at(&paths, &f, &[], None);
    let sids: Vec<_> = v["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["session_id"].clone())
        .collect();
    assert_eq!(sids.len(), 2);
    assert!(sids.contains(&json!("dup")) && sids.contains(&json!("b")));
    // T20: at the cut, every shown identity has exactly one open run with that identity.
    for p in running.iter().filter(|p| p.session_id != "a") {
        let r = rows(&v, &p.session_id);
        assert_eq!((r.len(), r[0]["pid"].as_u64()), (1, Some(p.pid as u64)));
    }
    kill(p);
    kill(q);
}

#[test]
fn t16_a_lost_state_or_a_truncated_file_starts_a_new_epoch() {
    let (_d, paths) = paths();
    let e1 = fold(&paths, at(100, vec![])).cut["epoch"].clone();
    assert_eq!(fold(&paths, at(120, vec![])).cut["epoch"], e1);
    fs::remove_file(state_file(&paths)).unwrap();
    let e2 = fold(&paths, at(140, vec![])).cut["epoch"].clone();
    assert_ne!(e1, e2);
    // A closed line, then the file loses it.
    let p = spawn();
    fold(&paths, at(160, vec![proc("s1", &p)]));
    kill(p);
    fold(&paths, at(180, vec![]));
    let file = paths.root.join(crate::layout::RUNS);
    let text = fs::read_to_string(&file).unwrap();
    fs::write(&file, text.lines().next().unwrap().to_owned() + "\n").unwrap();
    let f = fold(&paths, at(200, vec![]));
    assert_ne!(f.cut["epoch"], e2);
    assert_eq!(f.open["history_from"], W + 200);
    // A corrupt state is quarantined and starts over.
    fs::write(state_file(&paths), "{not json").unwrap();
    let e4 = fold(&paths, at(220, vec![])).cut["epoch"].clone();
    assert_ne!(e4, f.cut["epoch"]);
    let corrupt = fs::read_dir(paths.root.join("registry")).unwrap().flatten();
    assert!(
        corrupt
            .into_iter()
            .any(|e| e.file_name().to_string_lossy().contains("corrupt-"))
    );
}

#[test]
fn t17_t29_an_age_trim_raises_retained_from_and_keeps_the_epoch() {
    let (_d, paths) = paths();
    fold(&paths, at(100, vec![]));
    let p = spawn();
    fold(&paths, at(120, vec![proc("s1", &p)]));
    kill(p);
    let epoch = fold(&paths, at(140, vec![])).cut["epoch"].clone();
    // 31 days later the closed row is past retention.
    let later = 140 + 31 * 86_400;
    let f = fold(&paths, at(later, vec![]));
    assert_eq!(f.cut["epoch"], epoch);
    assert!(f.open["retained_from"].as_i64().unwrap() >= W + 141);
    let v = view_at(&paths, &f, &["s1"], Some(W + 100));
    assert!(rows(&v, "s1").is_empty());
    let c = &v["completeness"][0];
    assert_eq!(c["complete"], false);
    assert!(
        c["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g["reason"] == "retention")
    );
    // T29: the next fold after the trim stays in the same epoch.
    assert_eq!(fold(&paths, at(later + 20, vec![])).cut["epoch"], epoch);
}

#[test]
fn t18_turn_events_set_then_clear_idle_since() {
    let (_d, paths) = paths();
    fold(&paths, at(100, vec![]));
    let p = spawn();
    fold(&paths, at(120, vec![proc("s1", &p)]));
    let turn = |kind: &str| {
        with_state(&paths, |_, fresh| {
            let e = event(
                ProviderId::Codex,
                Some("s1".into()),
                Some("c-s1"),
                kind,
                W + 125,
                "supervisor",
                json!({}),
            );
            fresh.push(e);
            Ok(())
        })
        .unwrap();
        fold(&paths, at(130, vec![proc("s1", &p)])).open["rows"][0]["idle_since"].clone()
    };
    assert_eq!(turn("turn_completed"), W + 125);
    assert_eq!(turn("turn_started"), Value::Null);
    kill(p);
}

#[test]
fn t19_t32_an_equal_cut_reads_identically_and_obs_moves_with_every_fold() {
    let (_d, paths) = paths();
    fold(&paths, at(100, vec![]));
    let p = spawn();
    fold(&paths, at(120, vec![proc("s1", &p)]));
    let f = fold(&paths, at(140, vec![proc("s1", &p)]));
    let live = view_at(&paths, &f, &["s1"], None);
    // The cached path reads the snapshot's stored cut and open rows.
    let stored: Value = serde_json::from_slice(
        &serde_json::to_vec(&json!({"cut":f.cut,"runs_open":f.open})).unwrap(),
    )
    .unwrap();
    let cached = Folded {
        cut: stored["cut"].clone(),
        open: stored["runs_open"].clone(),
        stale: false,
    };
    // A later fold closes the run: the old cut still shows it open.
    kill(p);
    fold(&paths, at(160, vec![]));
    let again = view_at(&paths, &cached, &["s1"], None);
    assert_eq!(
        serde_json::to_vec(&live).unwrap(),
        serde_json::to_vec(&again).unwrap()
    );
    // T32: a gap with no event keeps seq and still moves obs.
    let a = fold(&paths, at(170, vec![]));
    let b = fold(&paths, at(400, vec![]));
    assert_eq!(a.cut["seq"], b.cut["seq"]);
    assert_ne!(a.cut["obs"], b.cut["obs"]);
}

#[test]
fn t22_an_exit_during_collection_ends_no_earlier_than_its_proof() {
    let (_d, paths) = paths();
    let mut o = Observation::sample();
    observe(&paths, &[], o.clone()).unwrap();
    let p = spawn();
    o = Observation::sample();
    o.running = vec![proc("s1", &p)];
    observe(&paths, &[], o).unwrap();
    // Collected while running; it exits before the next fold proves it gone.
    let o = Observation::sample();
    kill(p);
    let died = crate::daemon::now();
    let f = observe(&paths, &[], o).unwrap();
    let v = view_at(&paths, &f, &["s1"], Some(0));
    let r = &rows(&v, "s1")[0];
    assert_eq!(r["end_reason"], "exited");
    assert!(r["end"].as_i64().unwrap() >= died - 1, "{r} vs {died}");
    assert!(r["end_earliest"].as_i64() <= r["end"].as_i64());
}

#[test]
fn t24_t24b_a_backward_clock_step_never_inverts_or_hides_a_run() {
    let (_d, paths) = paths();
    fold(&paths, at(100, vec![]));
    let p = spawn();
    fold(&paths, at(120, vec![proc("long", &p)]));
    // The wall clock steps back 300 s; a run is born and ends inside the step.
    let q = spawn();
    let mut o = at(
        140,
        vec![
            proc("long", &p),
            proc_as("brief", ProviderId::Codex, ACCOUNT, &q, Some(W + 130 - 300)),
        ],
    );
    o.wall -= 300.0;
    let f = fold(&paths, o);
    assert!(gap_reasons(&view_at(&paths, &f, &[], None)).contains(&"clock_step".to_string()));
    kill(q);
    let mut o = at(160, vec![proc("long", &p)]);
    o.wall -= 300.0;
    let f = fold(&paths, o);
    let v = view_at(&paths, &f, &[], Some(0));
    for r in v["rows"].as_array().unwrap() {
        assert!(r["start"].as_i64() <= r["start_latest"].as_i64(), "{r}");
        assert!(
            r["end"].is_null() || r["end"].as_i64() >= r["start"].as_i64(),
            "{r}"
        );
    }
    let brief = &rows(&v, "brief")[0];
    let charged = brief["end"].as_i64().unwrap() - brief["start"].as_i64().unwrap();
    let since = brief["start"].as_i64().unwrap();
    assert!(charged >= 20 || !complete(&view_at(&paths, &f, &["brief"], Some(since)), "brief"));
    kill(p);
}

#[test]
fn t25_more_than_64_gaps_raise_the_sids_retained_from() {
    let (_d, paths) = paths();
    fold(&paths, at(100, vec![]));
    let row = json!({"id":"s1","conversation_id":"c-s1","account_id":ACCOUNT});
    let mut b = 100;
    for _ in 0..65 {
        b += 10;
        let mut o = at(b, vec![]);
        o.see(&row, ProviderId::Codex, None, None);
        fold(&paths, o);
        b += 10;
        fold(&paths, at(b, vec![]));
    }
    let f = fold(&paths, at(b + 10, vec![]));
    let own = f.open["sid_retained"]["s1"].as_i64().unwrap();
    assert!(own > W + 100);
    let v = view_at(&paths, &f, &["s1"], Some(W + 100));
    assert_eq!(v["completeness"][0]["retained_from"], own);
    assert!(complete(
        &view_at(&paths, &f, &["s1"], Some(W + b + 5)),
        "s1"
    ));
}

#[test]
fn t27_an_older_observation_on_the_same_boot_folds_nothing() {
    let (_d, paths) = paths();
    let a = fold(&paths, at(100, vec![]));
    let p = spawn();
    let f = fold(&paths, at(90, vec![proc("s1", &p)]));
    assert!(f.stale);
    assert_eq!(f.cut, a.cut);
    assert_eq!(f.open["rows"], json!([]));
    kill(p);
}

#[test]
fn t28_lines_a_crash_left_beyond_the_state_are_adopted_once() {
    let (_d, paths) = paths();
    fold(&paths, at(100, vec![]));
    let p = spawn();
    fold(&paths, at(120, vec![proc("s1", &p)]));
    let before = fs::read(state_file(&paths)).unwrap();
    kill(p);
    let epoch = fold(&paths, at(140, vec![])).cut["epoch"].clone();
    // The state write after the runs.jsonl append was lost.
    fs::write(state_file(&paths), &before).unwrap();
    let f = fold(&paths, at(160, vec![]));
    assert_eq!(f.cut["epoch"], epoch);
    assert_eq!(f.open["rows"], json!([]));
    let v = view_at(&paths, &f, &["s1"], None);
    assert_eq!(ended(&v, "s1"), ["exited"]);
}

#[test]
fn t30_an_unreadable_events_state_writes_nothing_and_runs_are_unavailable() {
    let (_d, paths) = paths();
    fs::create_dir_all(state_file(&paths)).unwrap();
    assert!(observe(&paths, &[], at(100, vec![])).is_err());
    assert!(!paths.root.join(crate::layout::RUNS).exists());
    let state = json!({"cut":null,"snapshot":{},"sessions":[]});
    let q = RunQuery {
        sessions: &[],
        since: None,
    };
    let e = runs_view(&paths, &state, None, &q).unwrap_err();
    assert!(e.to_string().starts_with("RUNS_UNAVAILABLE"), "{e}");
}

/// A Codex run whose TUI is gone, recorded on server `server`.
fn held_fixture(paths: &Paths, server: Option<(u32, u64)>) -> Fake {
    fold(paths, at(100, vec![]));
    let tui = spawn();
    let mut p = proc("s1", &tui);
    p.server = server;
    fold(paths, at(120, vec![p]));
    tui
}
fn held_fold(paths: &Paths, b: i64, owner: Option<Owner>) -> Value {
    let mut o = at(b, vec![]);
    o.owners.extend(owner.map(|o| (ACCOUNT.to_string(), o)));
    let f = fold(paths, o);
    view_at(paths, &f, &["s1"], Some(0))
}

#[test]
fn t35_t36_a_working_server_thread_holds_the_run_until_released() {
    let (_d, paths) = paths();
    let server = spawn();
    let s = (server.pid, server.start);
    kill(held_fixture(&paths, Some(s)));
    let busy = |b| Owner {
        server: Some(s),
        busy: [("c-s1".to_string(), b)].into(),
        ..Default::default()
    };
    let v = held_fold(&paths, 140, Some(busy(true)));
    assert_eq!(
        (
            rows(&v, "s1")[0]["held"].clone(),
            rows(&v, "s1")[0]["end"].clone()
        ),
        (json!(true), Value::Null)
    );
    // A timeout or RPC error: unknown, still open, and the scope is incomplete.
    let failed = Owner {
        failed: true,
        ..Default::default()
    };
    let v = held_fold(&paths, 160, Some(failed));
    assert_eq!(rows(&v, "s1")[0]["held"], Value::Null);
    assert!(
        v["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g["reason"] == "probe_failed" && g["account_id"] == ACCOUNT)
    );
    let v = held_fold(&paths, 180, Some(busy(false)));
    assert_eq!(ended(&v, "s1"), ["released"]);
    kill(server);
}

#[test]
fn t38_t39b_no_server_frees_only_a_run_whose_own_server_is_gone_or_answered() {
    // T38: no socket (or refused) and the recorded server gone: exited.
    let (_d, paths) = paths();
    let gone = spawn();
    let g = (gone.pid, gone.start);
    kill(gone);
    kill(held_fixture(&paths, Some(g)));
    assert_eq!(ended(&held_fold(&paths, 140, None), "s1"), ["exited"]);
    // REVIEW-3 T39: another live server answers the socket while S1 still runs the turn.
    let (_d, paths) = super::paths();
    let (s1, s2) = (spawn(), spawn());
    kill(held_fixture(&paths, Some((s1.pid, s1.start))));
    let other = Owner {
        server: Some((s2.pid, s2.start)),
        ..Default::default()
    };
    let v = held_fold(&paths, 140, Some(other));
    assert_eq!(
        (
            rows(&v, "s1")[0]["end"].clone(),
            rows(&v, "s1")[0]["held"].clone()
        ),
        (Value::Null, Value::Null)
    );
    // The run's own server answering "not loaded" frees it.
    let own = Owner {
        server: Some((s1.pid, s1.start)),
        ..Default::default()
    };
    assert_eq!(
        ended(&held_fold(&paths, 160, Some(own)), "s1"),
        ["released"]
    );
    kill(s1);
    kill(s2);
}

#[test]
fn t39_an_unreadable_boot_id_fails_every_scope_and_ends_nothing() {
    let (_d, paths) = paths();
    fold(&paths, at(100, vec![]));
    let p = spawn();
    fold(&paths, at(120, vec![proc("s1", &p)]));
    kill(p);
    let mut o = at(140, vec![]);
    o.boot = None;
    let f = fold(&paths, o);
    let v = view_at(&paths, &f, &["s1"], None);
    assert_eq!(rows(&v, "s1")[0]["end"], Value::Null);
    let g = &v["gaps"][0];
    assert_eq!(
        (
            g["reason"].as_str(),
            g["provider"].clone(),
            g["account_id"].clone()
        ),
        (Some("probe_failed"), Value::Null, Value::Null)
    );
    assert!(!complete(&v, "s1"));
}

#[test]
fn t40_a_process_that_dies_inside_a_gap_never_covers_it() {
    let (_d, paths) = paths();
    fold(&paths, at(100, vec![]));
    let (p, q) = (spawn(), spawn());
    fold(&paths, at(120, vec![proc("dies", &p), proc("lives", &q)]));
    // Ten minutes unobserved: "dies" exits inside (another of its processes could have run
    // and ended there unseen); "lives" is the same identity at both bounding observations.
    kill(p);
    let f = fold(&paths, at(720, vec![proc("lives", &q)]));
    let v = view_at(&paths, &f, &["dies", "lives"], None);
    assert_eq!(ended(&v, "dies"), ["exited"]);
    assert!(!complete(&v, "dies"));
    assert!(complete(&v, "lives"), "{v}");
    kill(q);
}

#[tokio::test]
async fn t35_t38_the_held_read_classifies_control_replies() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let (_d, paths) = paths();
    let homes: Vec<_> = ["absent", "refused", "silent", "live"]
        .iter()
        .map(|name| {
            let home = paths
                .root
                .join(crate::layout::ACCOUNTS)
                .join("codex")
                .join(name);
            fs::create_dir_all(home.join("app-server-control")).unwrap();
            home.join("app-server-control/app-server-control.sock")
        })
        .collect();
    drop(std::os::unix::net::UnixListener::bind(&homes[1]).unwrap()); // refused: a stale file
    let silent = tokio::net::UnixListener::bind(&homes[2]).unwrap();
    let live = tokio::net::UnixListener::bind(&homes[3]).unwrap();
    let hold = tokio::spawn(async move {
        let _kept = silent.accept().await;
        tokio::time::sleep(Duration::from_secs(30)).await;
    });
    let server = tokio::spawn(async move {
        let (stream, _) = live.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let r: Value = serde_json::from_str(&text).unwrap();
            let result = match r["method"].as_str().unwrap() {
                "initialized" => continue,
                "initialize" => json!({"userAgent":"fixture"}),
                "thread/loaded/list" => json!({"data":["busy","idle","other"],"nextCursor":null}),
                "thread/read" if r["params"]["threadId"] == "busy" => {
                    json!({"thread":{"id":"busy","status":{"type":"active","activeFlags":[]}}})
                }
                "thread/read" => {
                    json!({"thread":{"id":r["params"]["threadId"],"status":{"type":"idle"}}})
                }
                m => panic!("unexpected {m}"),
            };
            ws.send(Message::Text(
                json!({"id":r["id"],"result":result}).to_string().into(),
            ))
            .await
            .unwrap();
        }
    });
    let want = |c: &[&str]| c.iter().map(|s| s.to_string()).collect::<BTreeSet<_>>();
    let wanted: BTreeMap<String, BTreeSet<String>> = ["absent", "refused", "silent", "live"]
        .iter()
        .map(|n| (format!("codex:{n}"), want(&["busy", "idle", "gone"])))
        .collect();
    fs::remove_file(&homes[0]).ok();
    let owners = crate::external::owners(&paths, &wanted).await;
    // No socket file or a refused connection: no server (left out).
    assert!(!owners.contains_key("codex:absent") && !owners.contains_key("codex:refused"));
    assert!(owners["codex:silent"].failed);
    let live = &owners["codex:live"];
    assert!(!live.failed && live.server.is_some());
    // Only the selected conversations are read; unloaded ones are absent.
    assert_eq!(
        live.busy,
        [("busy".to_string(), true), ("idle".to_string(), false)].into()
    );
    hold.abort();
    server.abort();
}
