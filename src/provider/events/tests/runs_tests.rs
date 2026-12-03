//! SR-1 run events: the design's table tests over `observe`, with fake `sleep` processes and
//! injected boot id, CLOCK_BOOTTIME, wall time and control replies.
use super::*;
use crate::provider::events::runs::M;

/// Wall seconds at B = B0: t(B0 + b) = W + b.
const W: i64 = 1_800_000_000;
/// The injected CLOCK_BOOTTIME origin, far after any real process start (born long ago).
const B0: f64 = 1e9;
const ACCOUNT: &str = "codex:a";

/// A fresh root whose epoch began at the first observation (W + 100).
fn root() -> (tempfile::TempDir, Paths) {
    let (d, paths) = paths();
    with_state(&paths, |s, _| {
        s.runs.epoch_at = W + 100;
        Ok(())
    })
    .unwrap();
    (d, paths)
}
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
fn proc_as(sid: &str, provider: ProviderId, account: &str, f: &Fake) -> Process {
    let row = json!({"id":sid,"conversation_id":format!("c-{sid}"),"account_id":account});
    Process::of(&row, provider, f.pid, f.start).unwrap()
}
fn proc(sid: &str, f: &Fake) -> Process {
    proc_as(sid, ProviderId::Codex, ACCOUNT, f)
}
/// /proc start ticks of a process born at b (a fake identity: /proc proves it gone).
fn born(mut p: Process, b: i64) -> Process {
    let hz = crate::api::boot_clock().unwrap().1 as f64;
    p.process_start = ((B0 + b as f64) * hz) as u64;
    p
}
/// One observation at b on boot `boot-1` (wall W + b; proof instant b + 1).
fn at(b: i64, running: Vec<Process>) -> Observation {
    Observation {
        boot: Some("boot-1".into()),
        b: B0 + b as f64,
        wall: (W + b) as f64,
        now_b: Some(B0 + b as f64 + 1.0),
        running,
        ..Default::default()
    }
}
fn fold(paths: &Paths, o: Observation) -> Value {
    observe(paths, &[], o).unwrap().0
}
/// Journal events of `kind` (and of `sid` unless empty).
fn events(paths: &Paths, kind: &str, sid: &str) -> Vec<Event> {
    let all = read_all(paths)
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == kind);
    all.filter(|e| sid.is_empty() || e.session_id.as_deref() == Some(sid))
        .collect()
}
fn reasons(paths: &Paths, sid: &str) -> Vec<String> {
    let ended = events(paths, "run_ended", sid);
    ended
        .iter()
        .map(|e| e.detail["reason"].as_str().unwrap().into())
        .collect()
}
fn gaps(paths: &Paths) -> Vec<Value> {
    // One event per provider for a gap with a null provider: keep the first.
    let mut out: Vec<Value> = vec![];
    for e in events(paths, "run_gap", "") {
        if !out.contains(&e.detail) {
            out.push(e.detail);
        }
    }
    out
}
fn start_of(paths: &Paths, sid: &str) -> (i64, i64) {
    let d = &events(paths, "run_started", sid)[0].detail;
    (
        d["start"].as_i64().unwrap(),
        d["start_latest"].as_i64().unwrap(),
    )
}

#[test]
fn t1_the_epochs_first_observation_is_a_legacy_baseline() {
    let (_d, paths) = root();
    let (p, q) = (spawn(), spawn());
    // CODE-REVIEW-2 leftover: a baseline run starts no later than its process start.
    let s1 = born(proc("s1", &p), 90);
    let cut = fold(&paths, at(100, vec![s1.clone()]));
    assert_eq!(start_of(&paths, "s1"), (W + 90, W + 100));
    let e = &events(&paths, "run_started", "s1")[0];
    assert_eq!((e.at, e.source.as_str()), (W + 90, "supervisor"));
    assert_eq!(e.detail["boot_id"], "boot-1");
    assert_eq!(cut["epoch_at"], W + 100);
    // 1.73.11: the first observation only records; a later process is announced.
    assert!(events(&paths, "session_started", "").is_empty());
    fold(&paths, at(120, vec![s1, proc("s2", &q)]));
    let legacy = events(&paths, "session_started", "");
    assert_eq!(legacy.len(), 1);
    assert_eq!(legacy[0].session_id.as_deref(), Some("s2"));
    assert_eq!(legacy[0].detail["pid"], q.pid);
    kill(p);
    kill(q);
}

#[test]
fn t2_t3_start_is_the_process_start_when_born_after_p_else_p() {
    let (_d, paths) = root();
    fold(&paths, at(100, vec![]));
    let (a, b, c) = (spawn(), spawn(), spawn());
    let early = proc_as("early", ProviderId::Antigravity, "antigravity:y", &c);
    let running = vec![
        born(proc("born", &a), 130),
        proc_as("spare", ProviderId::Claude, "claude:x", &b),
        born(early, 50),
    ];
    fold(&paths, at(150, running));
    assert_eq!(start_of(&paths, "born"), (W + 130, W + 130));
    assert_eq!(start_of(&paths, "spare"), (W + 100, W + 150));
    assert_eq!(start_of(&paths, "early"), (W + 100, W + 150));
    // The legacy start is start_latest (/proc start when after P, else O).
    let legacy = |sid| events(&paths, "session_started", sid)[0].at;
    assert_eq!((legacy("born"), legacy("early")), (W + 130, W + 150));
    for p in [a, b, c] {
        kill(p);
    }
}

#[test]
fn the_legacy_start_keeps_the_1_73_11_instant_after_an_observer_gap() {
    let (_d, paths) = root();
    fold(&paths, at(100, vec![]));
    let p = spawn();
    // 200 s unobserved: the run starts at O, the legacy start stays the /proc start.
    fold(&paths, at(300, vec![born(proc("s1", &p), 250)]));
    assert_eq!(start_of(&paths, "s1"), (W + 250, W + 300));
    assert_eq!(events(&paths, "session_started", "s1")[0].at, W + 250);
    kill(p);
}

#[test]
fn t4_a_crash_ends_exited_at_the_proof_instant_and_claude_gets_no_supervisor_session_events() {
    for provider in ProviderId::ALL {
        let (_d, paths) = root();
        fold(&paths, at(100, vec![]));
        let p = spawn();
        let account = format!("{}:a", provider.as_str());
        fold(&paths, at(120, vec![proc_as("s1", provider, &account, &p)]));
        kill(p);
        fold(&paths, at(140, vec![]));
        let end = &events(&paths, "run_ended", "s1")[0];
        assert_eq!(
            (end.provider.as_str(), end.at),
            (provider.as_str(), W + 141)
        );
        assert_eq!(end.detail["reason"], "exited");
        assert_eq!(end.detail["end_earliest"], W + 120);
        assert_eq!(end.detail["start"], W + 100);
        // 1.73.11 session_* stay Codex and Antigravity only; Claude keeps its hooks alone.
        let legacy = events(&paths, "session_ended", "s1");
        let supervised = source(provider) == Some("supervisor");
        assert_eq!(legacy.len(), usize::from(supervised), "{provider:?}");
        if supervised {
            assert_eq!(
                (legacy[0].at, &legacy[0].detail["reason"]),
                (W + 141, &json!("exited"))
            );
            assert_eq!(legacy[0].detail["last_seen_at"], W + 120);
            assert_eq!(events(&paths, "session_started", "s1").len(), 1);
        }
    }
}

#[test]
fn t5_pid_reuse_exits_the_old_run_and_starts_a_new_one() {
    let (_d, paths) = root();
    fold(&paths, at(100, vec![]));
    let p = spawn();
    // The old identity: the same pid with another /proc start (a reused pid).
    let mut old = proc("s1", &p);
    old.process_start = p.start - 1;
    fold(&paths, at(120, vec![old]));
    fold(&paths, at(140, vec![proc("s2", &p)]));
    assert_eq!(reasons(&paths, "s1"), ["exited"]);
    assert_eq!(events(&paths, "run_started", "s2").len(), 1);
    kill(p);
}

#[test]
fn t6_t7_a_new_process_or_account_replaces_the_run_and_keeps_the_legacy_instant() {
    let (_d, paths) = root();
    fold(&paths, at(100, vec![]));
    let (p, q) = (spawn(), spawn());
    fold(&paths, at(120, vec![proc("s1", &p)]));
    fold(&paths, at(140, vec![born(proc("s1", &q), 135)]));
    // T7: the same pid under another account.
    let moved = proc_as("s1", ProviderId::Codex, "codex:b", &q);
    fold(&paths, at(160, vec![born(moved, 135)]));
    assert_eq!(reasons(&paths, "s1"), ["replaced", "replaced"]);
    let started = events(&paths, "run_started", "s1");
    assert_eq!(
        (started.len(), &started[2].detail["account_id"]),
        (3, &json!("codex:b"))
    );
    assert_eq!(events(&paths, "run_ended", "s1")[0].at, W + 141);
    // The legacy end is no later than the new start (1.73.11), the run end is the proof.
    let ends = events(&paths, "session_ended", "s1");
    assert_eq!(
        (ends[0].at, &ends[0].detail["reason"]),
        (W + 135, &json!("replaced"))
    );
    assert_eq!(events(&paths, "session_started", "s1")[1].at, W + 135);
    kill(p);
    kill(q);
}

#[test]
fn t8_t26_a_switch_to_another_sid_reassigns_and_a_switch_back_reopens() {
    let (_d, paths) = root();
    fold(&paths, at(100, vec![]));
    let p = spawn();
    fold(&paths, at(120, vec![proc("a", &p)]));
    fold(&paths, at(140, vec![proc("b", &p)]));
    fold(&paths, at(160, vec![proc("a", &p)]));
    assert_eq!(reasons(&paths, "a"), ["reassigned"]);
    assert_eq!(reasons(&paths, "b"), ["reassigned"]);
    assert_eq!(events(&paths, "run_started", "a").len(), 2);
    // The overlap of the old end and the new start is at most M; legacy maps it to replaced.
    let overlap = events(&paths, "run_ended", "a")[0].at - start_of(&paths, "b").0;
    assert!((0..=M).contains(&overlap), "{overlap}");
    assert_eq!(
        events(&paths, "session_ended", "a")[0].detail["reason"],
        "replaced"
    );
    kill(p);
}

#[test]
fn t9_a_reboot_ends_at_the_new_boot_origin_and_starts_a_new_run() {
    let (_d, paths) = root();
    fold(&paths, at(100, vec![]));
    let p = spawn();
    fold(&paths, at(120, vec![proc("s1", &p)]));
    // The new boot: B restarts at 5, wall 10 000 s later; the same pid/start/account.
    let mut o = at(5, vec![proc("s1", &p)]);
    (o.boot, o.b, o.wall) = (Some("boot-2".into()), 5.0, (W + 10_005) as f64);
    fold(&paths, o);
    assert_eq!(reasons(&paths, "s1"), ["reboot"]);
    assert_eq!(events(&paths, "run_ended", "s1")[0].at, W + 10_000);
    let started = events(&paths, "run_started", "s1");
    assert_eq!(started[1].detail["boot_id"], "boot-2");
    // The legacy end is the observation (1.73.11 "exited: the observation"), not the origin.
    let legacy = &events(&paths, "session_ended", "s1")[0];
    assert_eq!(
        (legacy.at, &legacy.detail["reason"]),
        (W + 10_005, &json!("exited"))
    );
    kill(p);
}

#[test]
fn a_reboot_end_is_never_before_last_seen_and_its_legacy_end_is_the_observation() {
    let (_d, paths) = root();
    fold(&paths, at(100, vec![]));
    let p = spawn();
    fold(&paths, at(120, vec![proc("s1", &p)]));
    kill(p);
    // The new boot's first fold runs before NTP: the wall clock is behind the last fold.
    let mut o = at(5, vec![]);
    (o.boot, o.b, o.wall, o.now_b) = (Some("boot-2".into()), 5.0, (W + 50) as f64, Some(6.0));
    fold(&paths, o);
    let end = &events(&paths, "run_ended", "s1")[0];
    assert_eq!((end.at, &end.detail["reason"]), (W + 120, &json!("reboot")));
    assert_eq!(end.detail["end_earliest"], W + 120);
    assert_eq!(events(&paths, "session_ended", "s1")[0].at, W + 51);
}

#[test]
fn t10_t23_a_probe_failure_keeps_the_run_open_and_its_gap_uncovered() {
    let (_d, paths) = root();
    fold(&paths, at(100, vec![]));
    let p = spawn();
    fold(&paths, at(120, vec![proc("s1", &p)]));
    let mut o = at(140, vec![]);
    o.fail(ProviderId::Codex, ACCOUNT);
    let cut = fold(&paths, o);
    assert!(events(&paths, "run_ended", "s1").is_empty());
    assert!(gaps(&paths).is_empty(), "an open gap has no event yet");
    // CODE-REVIEW-2 item 1: but the cut shows it open.
    let open = &cut["open_gaps"];
    assert_eq!(
        (open[0]["reason"].as_str(), &open[0]["account_id"]),
        (Some("probe_failed"), &json!(ACCOUNT))
    );
    assert_eq!(
        (&open[0]["from"], &open[0]["to"]),
        (&json!(W + 120), &Value::Null)
    );
    // Healed: one run_gap for the scope; no cover (a restart or failure leaves its gap).
    let q = spawn();
    let cut = fold(
        &paths,
        at(160, vec![proc("s1", &p), born(proc("s2", &q), 150)]),
    );
    assert_eq!(cut["open_gaps"], json!([]));
    let g = events(&paths, "run_gap", "");
    assert_eq!(
        (g.len(), g[0].provider.as_str(), g[0].at),
        (1, "codex", W + 160)
    );
    assert_eq!(
        g[0].detail,
        json!({"session_id":null,"provider":"codex","account_id":ACCOUNT,"from":W + 120,
            "to":W + 160,"reason":"probe_failed","covered_by":[]})
    );
    // T23: s2, first seen at the heal, starts at its process start (the gap says it may have run
    // inside).
    assert_eq!(start_of(&paths, "s2"), (W + 150, W + 160));
    kill(p);
    kill(q);
}

#[test]
fn a_provider_wide_probe_failure_is_a_failed_scope() {
    let (_d, paths) = root();
    fold(&paths, at(100, vec![]));
    let mut o = at(120, vec![]);
    o.fail(ProviderId::Antigravity, "");
    fold(&paths, o);
    fold(&paths, at(140, vec![]));
    let g = events(&paths, "run_gap", "");
    assert_eq!((g.len(), g[0].provider.as_str()), (1, "antigravity"));
    assert_eq!(
        (&g[0].detail["account_id"], &g[0].detail["reason"]),
        (&Value::Null, &json!("probe_failed"))
    );
}

#[test]
fn t11_t33_spaced_observations_are_observer_down_once_per_provider() {
    let (_d, paths) = root();
    for b in (100..=220).step_by(20) {
        fold(&paths, at(b, vec![]));
    }
    assert!(gaps(&paths).is_empty());
    fold(&paths, at(340, vec![]));
    let g = gaps(&paths);
    assert_eq!((g.len(), &g[0]["reason"]), (1, &json!("observer_down")));
    assert_eq!(
        (g[0]["from"].as_i64(), g[0]["to"].as_i64()),
        (Some(W + 220), Some(W + 340))
    );
    let providers: Vec<_> = events(&paths, "run_gap", "")
        .into_iter()
        .map(|e| e.provider)
        .collect();
    assert_eq!(providers, ["codex", "claude", "gemini", "antigravity"]);
    // A first fold long after the epoch began has the same gap.
    let (_d, paths) = root();
    fold(&paths, at(300, vec![]));
    assert_eq!(gaps(&paths)[0]["from"], W + 100);
}

#[test]
fn t13_t37_identity_unknown_then_running_covers_the_launch_gap() {
    let (_d, paths) = root();
    fold(&paths, at(100, vec![])); // P0
    let p = spawn();
    // The host is starting: running without an identity.
    let row = json!({"id":"h1","conversation_id":"c-h1","account_id":"claude:x"});
    let mut o = at(120, vec![]);
    o.see(&row, ProviderId::Claude, None, None);
    fold(&paths, o);
    let child = born(proc_as("h1", ProviderId::Claude, "claude:x", &p), 110);
    fold(&paths, at(140, vec![child]));
    let g = gaps(&paths);
    assert_eq!(
        (&g[0]["reason"], g[0]["from"].as_i64(), &g[0]["covered_by"]),
        (&json!("identity_unknown"), Some(W + 100), &json!(["h1"]))
    );
    assert!(start_of(&paths, "h1").0 <= W + 100);
    kill(p);
}

#[test]
fn t14_t15_t20_two_tuis_are_two_runs_and_duplicate_rows_one() {
    let (_d, paths) = root();
    fold(&paths, at(100, vec![]));
    let (p, q) = (spawn(), spawn());
    let mut a = proc("a", &p);
    let mut b = proc("b", &q);
    (a.server, b.server) = (Some((1, 2)), Some((1, 2)));
    // A duplicate catalog row of a's conversation: the attached row owns the process.
    let mut dup = proc("dup", &p);
    (dup.conversation_id, dup.attached) = (a.conversation_id.clone(), true);
    fold(&paths, at(120, vec![a, b, dup]));
    let started = events(&paths, "run_started", "");
    let sids: Vec<_> = started
        .iter()
        .map(|e| e.session_id.clone().unwrap())
        .collect();
    assert_eq!(sids.len(), 2);
    assert!(sids.contains(&"dup".into()) && sids.contains(&"b".into()));
    assert_eq!(
        events(&paths, "run_started", "b")[0].detail["server"],
        json!([1, 2])
    );
    kill(p);
    kill(q);
}

#[test]
fn t16_a_lost_or_corrupt_state_starts_a_new_epoch_never_an_empty_one() {
    let (_d, paths) = root();
    let e1 = fold(&paths, at(100, vec![]))["epoch"].clone();
    assert!(e1.as_str().is_some_and(|e| !e.is_empty()));
    assert_eq!(fold(&paths, at(120, vec![]))["epoch"], e1);
    fs::remove_file(state_file(&paths)).unwrap();
    let e2 = fold(&paths, at(140, vec![]))["epoch"].clone();
    assert_ne!(e1, e2);
    // A corrupt state is quarantined and starts over.
    fs::write(state_file(&paths), "{not json").unwrap();
    let e3 = fold(&paths, at(160, vec![]))["epoch"].clone();
    assert!(e3 != e2 && e3.as_str().is_some_and(|e| !e.is_empty()));
    let corrupt = fs::read_dir(paths.root.join("registry")).unwrap().flatten();
    assert!(
        corrupt
            .into_iter()
            .any(|e| e.file_name().to_string_lossy().contains("corrupt-"))
    );
}

#[tokio::test]
async fn api_events_never_returns_an_empty_epoch() {
    let (_d, paths) = paths();
    let q = || Query {
        after: 0,
        wait: 0,
        session: None,
        kind: None,
        limit: None,
    };
    let first = read(&paths, q()).await.unwrap();
    let epoch = first["cut"]["epoch"].clone();
    assert!(epoch.as_str().is_some_and(|e| !e.is_empty()), "{first}");
    assert_eq!(first["cut"]["oldest"], Value::Null);
    assert_eq!(first["cut"]["dropped"], Value::Null);
    // Minted once and kept; a fold reports the same cut fields.
    assert_eq!(read(&paths, q()).await.unwrap()["cut"]["epoch"], epoch);
    assert_eq!(
        observe(&paths, &[], Observation::sample()).unwrap().0["epoch"],
        epoch
    );
    // A corrupt state is never served as an empty epoch either.
    fs::write(state_file(&paths), "{not json").unwrap();
    let again = read(&paths, q()).await.unwrap()["cut"]["epoch"].clone();
    assert!(again != epoch && again.as_str().is_some_and(|e| !e.is_empty()));
}

#[test]
fn a_trim_saves_the_state_before_rewriting_the_journal() {
    let (_d, paths) = root();
    let p = spawn();
    fold(&paths, at(100, vec![proc("s1", &p)]));
    kill(p);
    fold(&paths, at(120, vec![])); // run_ended at W + 121
    let hook = event(
        ProviderId::Claude,
        None,
        None,
        "session_started",
        W + 5,
        "hook",
        json!({}),
    );
    let filler = event(
        ProviderId::Codex,
        None,
        None,
        "idle",
        W,
        "supervisor",
        json!({}),
    );
    with_state(&paths, |_, fresh| {
        fresh.push(hook);
        fresh.extend(std::iter::repeat_n(filler, KEEP));
        Ok(())
    })
    .unwrap();
    let before = fs::read(journal(&paths)).unwrap();
    // A crash right after the trim's state write: the journal is still the old one.
    let mut state = load(&paths);
    let kept = trim(&paths, &mut state).unwrap();
    assert_eq!(fs::read(journal(&paths)).unwrap(), before);
    let saved = load(&paths);
    let cut = runs::cut(&saved);
    let first = read_all(&paths).unwrap()[0].seq;
    assert_eq!(
        cut["oldest"]["seq"],
        first + 3 + 1,
        "the newest KEEP events stay"
    );
    assert_eq!(cut["dropped"]["through_seq"], first + 3);
    // The newest trimmed run_ended, run_gap or hook session_started.
    assert_eq!(cut["dropped"]["run_at"], W + 121);
    assert_eq!(kept.lines().count(), KEEP);
    // Through append: the trim keeps the dropped record and the journal follows it.
    atomic_write(&journal(&paths), &before).unwrap();
    let filler = event(
        ProviderId::Codex,
        None,
        None,
        "idle",
        W,
        "supervisor",
        json!({}),
    );
    let more = MAX_EVENTS - KEEP + 1;
    with_state(&paths, |_, fresh| {
        fresh.extend(std::iter::repeat_n(filler, more));
        Ok(())
    })
    .unwrap();
    let cut = runs::cut(&load(&paths));
    assert_eq!(cut["oldest"]["seq"], read_all(&paths).unwrap()[0].seq);
    assert_eq!(cut["dropped"]["run_at"], W + 121);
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
    observe(&paths, &[], o).unwrap();
    let end = &events(&paths, "run_ended", "s1")[0];
    assert_eq!(end.detail["reason"], "exited");
    assert!(end.at >= died - 1, "{} vs {died}", end.at);
    assert!(end.detail["end_earliest"].as_i64() <= Some(end.at));
}

#[test]
fn t24_t24b_a_backward_clock_step_never_inverts_or_hides_a_run() {
    let (_d, paths) = root();
    fold(&paths, at(100, vec![]));
    let p = spawn();
    fold(&paths, at(120, vec![proc("long", &p)]));
    // The wall clock steps back 300 s; a run is born and ends inside the step.
    let q = spawn();
    let mut o = at(140, vec![proc("long", &p), born(proc("brief", &q), 130)]);
    o.wall -= 300.0;
    fold(&paths, o);
    let step = gaps(&paths);
    assert_eq!(step[0]["reason"], "clock_step");
    kill(q);
    let mut o = at(160, vec![proc("long", &p)]);
    o.wall -= 300.0;
    fold(&paths, o);
    for e in events(&paths, "run_started", "")
        .iter()
        .chain(&events(&paths, "run_ended", ""))
    {
        assert!(
            e.detail["start"].as_i64() <= e.detail["start_latest"].as_i64(),
            "{e:?}"
        );
        assert!(e.at >= e.detail["start"].as_i64().unwrap(), "{e:?}");
    }
    // Charged at least its 20 s, or a gap overlaps it.
    let (start, _) = start_of(&paths, "brief");
    let end = events(&paths, "run_ended", "brief")[0].at;
    assert!(end - start >= 20 || step[0]["to"].as_i64() >= Some(start));
    kill(p);
}

#[test]
fn process_start_ticks_go_through_the_time_base() {
    let (_d, paths) = root();
    fold(&paths, at(100, vec![]));
    let p = spawn();
    // The wall clock drifts 1.9 s (under the re-anchor step) while B is exact: the process start
    // maps through B and the offset, so its start never passes start_latest.
    let mut o = at(140, vec![born(proc("s1", &p), 139)]);
    o.wall += 1.9;
    fold(&paths, o);
    assert_eq!(start_of(&paths, "s1"), (W + 139, W + 139));
    let mut o = at(160, vec![born(proc("s2", &p), 159)]);
    o.wall -= 1.9;
    fold(&paths, o);
    assert_eq!(start_of(&paths, "s2"), (W + 159, W + 159));
    assert!(gaps(&paths).is_empty());
    kill(p);
}

#[test]
fn t27_an_older_observation_on_the_same_boot_folds_nothing() {
    let (_d, paths) = root();
    let a = fold(&paths, at(100, vec![]));
    let p = spawn();
    let (cut, stale) = observe(&paths, &[], at(90, vec![proc("s1", &p)])).unwrap();
    assert!(stale);
    assert_eq!(cut, a);
    assert!(events(&paths, "run_started", "").is_empty());
    kill(p);
}

#[test]
fn t30_an_unreadable_events_state_writes_nothing() {
    let (_d, paths) = paths();
    fs::create_dir_all(state_file(&paths)).unwrap();
    assert!(observe(&paths, &[], at(100, vec![])).is_err());
    assert!(!journal(&paths).exists());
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
fn held_fold(paths: &Paths, b: i64, owner: Option<Owner>) {
    let mut o = at(b, vec![]);
    o.owners.extend(owner.map(|o| (ACCOUNT.to_string(), o)));
    fold(paths, o);
}
fn owner(server: (u32, u64), busy: Option<bool>) -> Owner {
    Owner {
        server: Some(server),
        busy: busy.map(|b| ("c-s1".to_string(), b)).into_iter().collect(),
        ..Default::default()
    }
}

#[test]
fn t35_t36_a_working_server_thread_holds_the_run_until_released() {
    let (_d, paths) = root();
    let server = spawn();
    let s = (server.pid, server.start);
    kill(held_fixture(&paths, Some(s)));
    held_fold(&paths, 140, Some(owner(s, Some(true))));
    assert!(events(&paths, "run_ended", "s1").is_empty());
    // A timeout or RPC error: unknown, still open, and the scope fails.
    let failed = Owner {
        failed: true,
        ..Default::default()
    };
    held_fold(&paths, 160, Some(failed));
    assert!(events(&paths, "run_ended", "s1").is_empty());
    held_fold(&paths, 180, Some(owner(s, Some(false))));
    assert_eq!(reasons(&paths, "s1"), ["released"]);
    let g = gaps(&paths);
    assert!(
        g.iter()
            .any(|g| g["reason"] == "probe_failed" && g["account_id"] == ACCOUNT)
    );
    // The legacy end keeps the first /proc proof (140 + 1), the run end the release.
    let legacy = &events(&paths, "session_ended", "s1")[0];
    assert_eq!(
        (legacy.at, &legacy.detail["reason"]),
        (W + 141, &json!("exited"))
    );
    assert_eq!(events(&paths, "run_ended", "s1")[0].at, W + 181);
    kill(server);
}

#[test]
fn t38_t39b_no_server_frees_only_a_run_whose_own_server_is_gone_or_answered() {
    // T38: no socket (or refused) and the recorded server gone: exited.
    let (_d, paths) = root();
    let gone = spawn();
    let g = (gone.pid, gone.start);
    kill(gone);
    kill(held_fixture(&paths, Some(g)));
    held_fold(&paths, 140, None);
    assert_eq!(reasons(&paths, "s1"), ["exited"]);
    // REVIEW-3 T39: another live server answers the socket while S1 still runs the turn.
    let (_d, paths) = root();
    let (s1, s2) = (spawn(), spawn());
    let own = (s1.pid, s1.start);
    kill(held_fixture(&paths, Some(own)));
    held_fold(&paths, 140, Some(owner((s2.pid, s2.start), None)));
    assert!(events(&paths, "run_ended", "s1").is_empty());
    // CODE-REVIEW-1 7b: the unknown hold failed the (codex, account) scope (closed when known).
    held_fold(&paths, 160, Some(owner(own, Some(true))));
    let g = gaps(&paths);
    assert!(
        g.iter()
            .any(|g| g["reason"] == "probe_failed" && g["account_id"] == ACCOUNT)
    );
    // 7a: S2 idle on the conversation is no answer for S1's turn either.
    held_fold(&paths, 180, Some(owner((s2.pid, s2.start), Some(false))));
    assert!(events(&paths, "run_ended", "s1").is_empty());
    // The run's own server answering "not loaded" frees it.
    held_fold(&paths, 200, Some(owner(own, None)));
    assert_eq!(reasons(&paths, "s1"), ["released"]);
    kill(s1);
    kill(s2);
}

#[test]
fn t39_an_unreadable_boot_id_fails_every_scope_and_ends_nothing() {
    let (_d, paths) = root();
    fold(&paths, at(100, vec![]));
    let p = spawn();
    fold(&paths, at(120, vec![proc("s1", &p)]));
    kill(p);
    let mut o = at(140, vec![]);
    o.boot = None;
    fold(&paths, o);
    assert!(events(&paths, "run_ended", "s1").is_empty());
    fold(&paths, at(150, vec![]));
    assert_eq!(reasons(&paths, "s1"), ["exited"]);
    let g = gaps(&paths);
    assert_eq!(
        (&g[0]["reason"], &g[0]["provider"], &g[0]["account_id"]),
        (&json!("probe_failed"), &Value::Null, &Value::Null)
    );
}

#[test]
fn t40_a_restart_gap_stays_uncovered_even_for_a_run_seen_on_both_sides() {
    let (_d, paths) = root();
    fold(&paths, at(100, vec![]));
    let (p, q) = (spawn(), spawn());
    fold(&paths, at(120, vec![proc("dies", &p), proc("lives", &q)]));
    // Ten minutes unobserved (a daemon restart): "dies" exits inside; "lives" is the same
    // identity at both bounding observations, but no gap is covered across a restart.
    kill(p);
    fold(&paths, at(720, vec![proc("lives", &q)]));
    assert_eq!(reasons(&paths, "dies"), ["exited"]);
    assert!(events(&paths, "run_ended", "lives").is_empty());
    let g = gaps(&paths);
    assert_eq!(
        (&g[0]["reason"], &g[0]["covered_by"]),
        (&json!("observer_down"), &json!([]))
    );
    kill(q);
}

/// Codex homes with control sockets under `paths`, by account name.
fn control_homes(paths: &Paths, names: &[&str]) -> Vec<PathBuf> {
    let codex = paths.root.join(crate::layout::ACCOUNTS).join("codex");
    let socket = |n: &str| {
        let dir = codex.join(n).join("app-server-control");
        fs::create_dir_all(&dir).unwrap();
        dir.join("app-server-control.sock")
    };
    names.iter().map(|n| socket(n)).collect()
}
fn wanted(names: &[&str]) -> BTreeMap<String, BTreeSet<String>> {
    let want = BTreeSet::from(["busy", "idle", "gone"].map(String::from));
    names
        .iter()
        .map(|n| (format!("codex:{n}"), want.clone()))
        .collect()
}

#[tokio::test]
async fn t35_t38_the_held_read_classifies_control_replies() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let (_d, paths) = paths();
    let names = ["absent", "refused", "silent", "live"];
    let homes = control_homes(&paths, &names);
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
    let owners = crate::external::owners(&paths, &wanted(&names)).await;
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

#[tokio::test]
async fn the_held_read_has_an_overall_deadline_and_unfinished_accounts_fail() {
    let (_d, paths) = paths();
    // Three hung servers (2 s handshake timeout each) before a fourth account.
    let names = ["a1", "a2", "a3", "b"];
    let homes = control_homes(&paths, &names);
    let listeners: Vec<_> = homes
        .iter()
        .map(|h| tokio::net::UnixListener::bind(h).unwrap())
        .collect();
    let hold = tokio::spawn(async move {
        let mut kept = vec![];
        for l in &listeners {
            kept.push(l.accept().await);
        }
        tokio::time::sleep(Duration::from_secs(30)).await;
    });
    let started = std::time::Instant::now();
    let owners = crate::external::owners(&paths, &wanted(&names)).await;
    assert!(
        started.elapsed() < Duration::from_millis(5_900),
        "{:?}",
        started.elapsed()
    );
    assert!(
        names.iter().all(|n| owners[&format!("codex:{n}")].failed),
        "{owners:?}"
    );
    hold.abort();
}

#[test]
fn an_unknown_oldest_at_is_null_not_zero() {
    let (_d, paths) = root();
    fold(&paths, at(100, vec![]));
    let filler = event(
        ProviderId::Codex,
        None,
        None,
        "idle",
        W,
        "supervisor",
        json!({}),
    );
    with_state(&paths, |_, fresh| {
        fresh.push(filler);
        Ok(())
    })
    .unwrap();
    with_state(&paths, |s, _| {
        s.runs.oldest_at = 0; // a journal from before 1.75.0
        Ok(())
    })
    .unwrap();
    let cut = runs::cut(&load(&paths));
    assert!(cut["oldest"]["seq"].is_u64());
    assert_eq!(cut["oldest"]["at"], Value::Null);
}

#[tokio::test]
async fn a_journal_read_error_never_reads_as_empty_history() {
    let (_d, paths) = root();
    let filler = event(
        ProviderId::Codex,
        None,
        None,
        "idle",
        W,
        "supervisor",
        json!({}),
    );
    let fill = |n: usize| {
        with_state(&paths, |_, fresh| {
            fresh.extend(std::iter::repeat_n(filler.clone(), n));
            Ok(())
        })
    };
    fill(MAX_EVENTS).unwrap();
    // A torn multibyte write: invalid UTF-8 in the journal.
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(journal(&paths))
        .unwrap();
    file.write_all(b"\xff\n").unwrap();
    let before = fs::metadata(journal(&paths)).unwrap().len();
    // The trim fails closed: no rewrite and no state saying the history was kept.
    assert!(fill(1).is_err());
    assert!(
        fs::metadata(journal(&paths)).unwrap().len() > before,
        "never rewritten"
    );
    assert_eq!(runs::cut(&load(&paths))["dropped"], Value::Null);
    let q = Query {
        after: 0,
        wait: 0,
        session: None,
        kind: None,
        limit: None,
    };
    assert!(
        read(&paths, q).await.is_err(),
        "api events errors instead of skipping"
    );
}
