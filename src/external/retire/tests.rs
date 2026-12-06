//! Contract 1.78.0 succession rules over the journal, with a table standing in for the jobs.
use super::*;
use std::collections::BTreeMap;

const S: (&str, &str) = ("s1", "g1");
type Ops = std::cell::RefCell<BTreeMap<String, Value>>;

fn setup() -> (tempfile::TempDir, Paths, Ops) {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::new(Some(tmp.path().join("state"))).unwrap();
    (tmp, paths, Ops::default())
}
/// An op as `lookup` reads it: a job of the table, else the record's settled result.
fn run(
    paths: &Paths,
    ops: &Ops,
    r: &str,
    p: Option<&str>,
    session: (&str, &str),
) -> Result<Admission> {
    admit(paths, r, p, session, None, |id| {
        Ok(ops.borrow().get(id).cloned().or(recorded(paths, id)?))
    })
}
fn stop(phase: &str, session: &str) -> Value {
    json!({"kind":"terminate","phase":phase,"source_session_id":session})
}
fn dispatched(a: Admission) -> StopRequest {
    match a {
        Admission::Dispatch(r) => r,
        Admission::Replay(v) => panic!("replayed {v}"),
    }
}
fn replayed(a: Admission) -> Value {
    match a {
        Admission::Replay(v) => v,
        Admission::Dispatch(r) => panic!("dispatched {}", r.id),
    }
}
fn records(paths: &Paths) -> usize {
    let dir = paths.root.join(crate::layout::STOP_RETIREMENTS);
    fs::read_dir(dir).map_or(0, |d| {
        d.flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("op-"))
            .count()
    })
}

#[test]
fn a_first_stop_is_journaled_before_dispatch_and_replays_by_its_one_id() {
    let (_t, paths, ops) = setup();
    let first = dispatched(run(&paths, &ops, "R", None, S).unwrap());
    assert_eq!(
        first.echo,
        json!({"id":"R","op":first.id,"succeeds":null,"session":"s1","generation":"g1"})
    );
    // Lost acknowledgement while still dispatching: the same id resumes, no second record.
    assert_eq!(
        dispatched(run(&paths, &ops, "R", None, S).unwrap()).id,
        first.id
    );
    assert_eq!(records(&paths), 1);
    settle(
        &paths,
        &first,
        Ok(&json!({"id":first.id,"phase":"complete","kind":"terminate"})),
    )
    .unwrap();
    let v = replayed(run(&paths, &ops, "R", None, S).unwrap());
    assert_eq!(
        (v["id"].as_str(), v["phase"].as_str()),
        (Some(first.id.as_str()), Some("complete"))
    );
    // The same retirement for another session or generation is refused.
    for other in [("s2", "g1"), ("s1", "g2")] {
        let e = run(&paths, &ops, "R", None, other)
            .err()
            .unwrap()
            .to_string();
        assert!(e.starts_with(MISMATCH), "{e}");
    }
}

#[test]
fn the_index_before_record_cut_resumes_dispatch_once_under_the_indexed_id() {
    let (_t, paths, ops) = setup();
    let first = dispatched(run(&paths, &ops, "R", None, S).unwrap());
    fs::remove_file(record_path(&paths, &first.id).unwrap()).unwrap(); // crash before the record
    let again = dispatched(run(&paths, &ops, "R", None, S).unwrap());
    assert_eq!(again.id, first.id);
    assert_eq!(records(&paths), 1);
    // Job-backed: once the job exists (same id) it is the op; no further dispatch.
    ops.borrow_mut()
        .insert(first.id.clone(), stop("waiting_for_idle", "s1"));
    assert_eq!(
        replayed(run(&paths, &ops, "R", None, S).unwrap())["phase"],
        "waiting_for_idle"
    );
    // Synchronous: a crash after the record (still dispatching) resumes the same id.
    let (_t2, paths2, ops2) = setup();
    let sync = dispatched(run(&paths2, &ops2, "R", None, S).unwrap());
    assert_eq!(
        dispatched(run(&paths2, &ops2, "R", None, S).unwrap()).id,
        sync.id
    );
}

#[test]
fn one_successor_per_failed_predecessor_and_the_recorded_child_replays_first() {
    let (_t, paths, ops) = setup();
    let first = dispatched(run(&paths, &ops, "R", None, S).unwrap());
    let p1 = first.id.clone();
    // Unsettled: no successor.
    ops.borrow_mut()
        .insert(p1.clone(), stop("awaiting_background_approval", "s1"));
    let e = run(&paths, &ops, "R", Some(&p1), S)
        .err()
        .unwrap()
        .to_string();
    assert!(e.starts_with("SESSION_OPERATION_IN_PROGRESS"), "{e}");
    // Expired (the job reader settles it cancelled) or failed: exactly one successor.
    ops.borrow_mut().insert(p1.clone(), stop("cancelled", "s1"));
    let second = dispatched(run(&paths, &ops, "R", Some(&p1), S).unwrap());
    assert_eq!(
        dispatched(run(&paths, &ops, "R", Some(&p1), S).unwrap()).id,
        second.id
    );
    assert_eq!(second.echo["succeeds"], p1);
    ops.borrow_mut()
        .insert(second.id.clone(), stop("failed", "s1"));
    let third = dispatched(run(&paths, &ops, "R", Some(&second.id), S).unwrap());
    ops.borrow_mut()
        .insert(third.id.clone(), stop("complete", "s1"));
    // Child first, even after a later successor: P1's child is the second stop.
    let v = replayed(run(&paths, &ops, "R", Some(&p1), S).unwrap());
    assert_eq!(
        (v["phase"].as_str(), v["latest"].as_str()),
        (Some("failed"), Some(third.id.as_str()))
    );
    // The completed latest replays as already stopped when named as a predecessor.
    assert_eq!(
        replayed(run(&paths, &ops, "R", Some(&third.id), S).unwrap())["already_stopped"],
        true
    );
}

#[test]
fn a_saved_failed_stop_binds_a_fresh_retirement_and_nothing_else_does() {
    let (_t, paths, ops) = setup();
    let mut table = ops.borrow_mut();
    table.insert("saved".into(), stop("failed", "s1"));
    table.insert("running".into(), stop("waiting_for_idle", "s1"));
    table.insert("other-session".into(), stop("failed", "s2"));
    table.insert(
        "not-a-stop".into(),
        json!({"kind":"account","phase":"failed","source_session_id":"s1"}),
    );
    table.insert("complete".into(), stop("complete", "s1"));
    table.insert("other-retirement".into(), stop("failed", "s1"));
    drop(table);
    // `other-retirement` is already a member of R2.
    let r2 = dispatched(run(&paths, &ops, "R2", None, S).unwrap());
    let mut index: Index = crate::record::load(&dir(&paths).unwrap().join("R2.json")).unwrap();
    index.ops[0].id = "other-retirement".into();
    crate::record::store(&dir(&paths).unwrap().join("R2.json"), &index).unwrap();
    let before = records(&paths);
    for p in [
        "unknown",
        "running",
        "other-session",
        "not-a-stop",
        "complete",
        "other-retirement",
    ] {
        let e = run(&paths, &ops, "R", Some(p), S)
            .err()
            .unwrap()
            .to_string();
        assert!(e.starts_with(MISMATCH), "{p}: {e}");
    }
    assert_eq!(
        records(&paths),
        before,
        "a refused binding dispatches nothing"
    );
    assert!(!dir(&paths).unwrap().join("R.json").exists());
    let successor = dispatched(run(&paths, &ops, "R", Some("saved"), S).unwrap());
    assert_eq!(successor.id, child_id("R", Some("saved")));
    assert_ne!(successor.id, r2.id);
    // Bound: a later successor must name a member of R.
    ops.borrow_mut()
        .insert(successor.id.clone(), stop("failed", "s1"));
    let e = run(&paths, &ops, "R", Some("other-session"), S)
        .err()
        .unwrap()
        .to_string();
    assert!(e.starts_with(MISMATCH), "{e}");
}

#[test]
fn another_process_of_the_session_is_a_reattachment() {
    let (_t, paths, ops) = setup();
    let lookup = |id: &str| Ok(ops.borrow().get(id).cloned());
    let first = dispatched(admit(&paths, "R", None, S, Some((1, 10)), lookup).unwrap());
    // The same process, or none left (stopped): the same retirement.
    for current in [Some((1, 10)), None] {
        assert_eq!(
            dispatched(admit(&paths, "R", None, S, current, lookup).unwrap()).id,
            first.id
        );
    }
    let e = admit(&paths, "R", None, S, Some((2, 20)), lookup)
        .err()
        .unwrap()
        .to_string();
    assert!(e.starts_with(MISMATCH), "{e}");
}
