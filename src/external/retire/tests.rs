//! Contract 1.78.0 succession rules over the journal. A table stands in for handoff jobs, and
//! `Stops` counts provider invocations: a `Dispatch` admission is the only way to reach one.
use super::*;
use std::collections::BTreeMap;

type Table = std::cell::RefCell<BTreeMap<String, Value>>;
struct Stops {
    _tmp: tempfile::TempDir,
    paths: Paths,
    jobs: Table,
    invoked: std::cell::Cell<usize>,
}
const PID: (u32, u64) = (4242, 7); // the session's attached process
fn me() -> (u32, u64) {
    let pid = std::process::id();
    (pid, process_info(pid).unwrap().start_time)
}
/// Another live request (pid 1 always runs) and a request whose process is gone.
fn other() -> (u32, u64) {
    (1, process_info(1).unwrap().start_time)
}
fn gone() -> (u32, u64) {
    (me().0, me().1 + 1)
}
fn caller(owner: (u32, u64)) -> Caller<'static> {
    Caller {
        session: "s1",
        generation: "g1",
        attachment: Some(PID),
        owner,
        launch: Some(PID),
    }
}
impl Stops {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(Some(tmp.path().join("state"))).unwrap();
        Stops {
            _tmp: tmp,
            paths,
            jobs: Table::default(),
            invoked: 0.into(),
        }
    }
    fn admit(&self, r: &str, p: Option<&str>, caller: &Caller) -> Result<Admission> {
        admit(&self.paths, r, p, caller, |id| {
            Ok(self
                .jobs
                .borrow()
                .get(id)
                .cloned()
                .or(recorded(&self.paths, id)?))
        })
    }
    /// Admit and, on `Dispatch`, invoke the provider once (the caller's stop body).
    fn stop(&self, r: &str, p: Option<&str>, caller: &Caller) -> Result<Admission> {
        let admission = self.admit(r, p, caller)?;
        if matches!(admission, Admission::Dispatch(_)) {
            self.invoked.set(self.invoked.get() + 1);
        }
        Ok(admission)
    }
    fn job(&self, id: &str, phase: &str) {
        let job = json!({"kind":"terminate","phase":phase,"source_session_id":"s1","pid":PID.0,"process_start":PID.1});
        self.jobs.borrow_mut().insert(id.into(), job);
    }
    fn records(&self) -> usize {
        let dir = self.paths.root.join(crate::layout::STOP_RETIREMENTS);
        let names = fs::read_dir(dir).unwrap().flatten().map(|e| e.file_name());
        names
            .filter(|n| n.to_string_lossy().starts_with("op-"))
            .count()
    }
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
fn refused(a: Result<Admission>, code: &str) {
    let e = a.err().map(|e| e.to_string()).unwrap_or_default();
    assert!(e.starts_with(code), "expected {code}, got {e:?}");
}

#[test]
fn a_live_synchronous_request_and_a_replay_reach_the_provider_once() {
    let s = Stops::new();
    let first = dispatched(s.stop("R", None, &caller(me())).unwrap());
    let echo = json!({"id":"R","op":first.id,"succeeds":null,"binding":"dispatched","session":"s1","generation":"g1"});
    assert_eq!(first.echo, echo);
    // A lost acknowledgement while the first request still runs: in progress, no invocation.
    refused(
        s.stop("R", None, &caller(other())),
        "SESSION_OPERATION_IN_PROGRESS",
    );
    settle(
        &s.paths,
        &first,
        Ok(&json!({"phase":"complete","replayed":false})),
    )
    .unwrap();
    let v = replayed(s.stop("R", None, &caller(other())).unwrap());
    assert_eq!(
        (v["id"].as_str(), v["phase"].as_str()),
        (Some(first.id.as_str()), Some("complete"))
    );
    assert!(
        v.get("replayed").is_none(),
        "the stored op never carries a request's replayed"
    );
    assert_eq!((s.invoked.get(), s.records()), (1, 1));
    // The same retirement for another session or generation, or after a reattachment.
    let mut c = caller(other());
    c.generation = "g2";
    refused(s.stop("R", None, &c), MISMATCH);
    c.generation = "g1";
    c.attachment = Some((4243, 8));
    refused(s.stop("R", None, &c), MISMATCH);
}

#[test]
fn both_cuts_resume_one_invocation_under_the_indexed_id_for_both_backends() {
    for job_backed in [true, false] {
        // Cut 1: the index names the child, its record is missing (crash between them).
        let s = Stops::new();
        let first = dispatched(s.stop("R", None, &caller(gone())).unwrap());
        s.invoked.set(0); // that request crashed before reaching the provider
        fs::remove_file(record_path(&s.paths, &first.id).unwrap()).unwrap();
        // Cut 2 is the same request's record left claimed by a process that is gone.
        for cut in ["index-before-record", "claimed-by-gone"] {
            if cut == "claimed-by-gone" {
                let path = record_path(&s.paths, &first.id).unwrap();
                let mut record: Record = crate::record::load(&path).unwrap();
                record.owner = Some(gone());
                crate::record::store(&path, &record).unwrap();
                s.invoked.set(0);
            }
            let again = dispatched(s.stop("R", None, &caller(me())).unwrap());
            assert_eq!(again.id, first.id, "{cut}");
            refused(
                s.stop("R", None, &caller(other())),
                "SESSION_OPERATION_IN_PROGRESS",
            );
            assert_eq!(s.invoked.get(), 1, "{cut}: exactly one provider invocation");
            assert_eq!(s.records(), 1, "{cut}");
        }
        // Settle: the job exists (job-backed) or the synchronous record is settled.
        if job_backed {
            s.job(&first.id, "complete");
        } else {
            settle(&s.paths, &first, Ok(&json!({"phase":"complete"}))).unwrap();
        }
        assert_eq!(
            replayed(s.stop("R", None, &caller(other())).unwrap())["phase"],
            "complete"
        );
        assert_eq!(s.invoked.get(), 1);
    }
}

#[test]
fn one_successor_per_failed_predecessor_and_the_recorded_child_replays_first() {
    let s = Stops::new();
    let p1 = dispatched(s.stop("R", None, &caller(me())).unwrap()).id;
    s.job(&p1, "awaiting_background_approval");
    refused(
        s.stop("R", Some(&p1), &caller(me())),
        "SESSION_OPERATION_IN_PROGRESS",
    );
    // Expired (the job reader settles it cancelled) or failed: exactly one successor.
    s.job(&p1, "cancelled");
    let second = dispatched(s.stop("R", Some(&p1), &caller(me())).unwrap());
    assert_eq!(second.echo["succeeds"], p1);
    s.job(&second.id, "failed");
    let third = dispatched(s.stop("R", Some(&second.id), &caller(me())).unwrap());
    s.job(&third.id, "complete");
    // Child first, even after a later successor: P1's child is the second stop.
    let v = replayed(s.stop("R", Some(&p1), &caller(me())).unwrap());
    assert_eq!(
        (v["phase"].as_str(), v["latest"].as_str()),
        (Some("failed"), Some(third.id.as_str()))
    );
    assert_eq!(
        replayed(s.stop("R", Some(&third.id), &caller(me())).unwrap())["already_stopped"],
        true
    );
    // A later predecessor must be a member of R.
    s.job("outsider", "failed");
    refused(s.stop("R", Some("outsider"), &caller(me())), MISMATCH);
    assert_eq!(s.invoked.get(), 3);
}

#[test]
fn a_failed_stop_of_this_generation_binds_one_retirement_and_nothing_else_binds() {
    let s = Stops::new();
    s.job("saved", "failed");
    s.job("running", "waiting_for_idle");
    s.job("complete", "complete");
    let mut table = s.jobs.borrow_mut();
    let failed = |session: &str, kind: &str, pid: u32| json!({"kind":kind,"phase":"failed","source_session_id":session,"pid":pid,"process_start":PID.1});
    table.insert("other-session".into(), failed("s2", "terminate", PID.0));
    table.insert("not-a-stop".into(), failed("s1", "account", PID.0));
    table.insert(
        "other-generation".into(),
        failed("s1", "terminate", PID.0 + 1),
    );
    drop(table);
    // A failed stop of R2 (an indexed member, record prefix `op-`) belongs to R2 for good.
    let r2 = dispatched(s.stop("R2", None, &caller(me())).unwrap());
    s.job(&r2.id, "failed");
    let refused_ids = [
        "unknown",
        "running",
        "complete",
        "other-session",
        "not-a-stop",
        "other-generation",
        &r2.id,
    ];
    for p in refused_ids {
        refused(s.stop("R", Some(p), &caller(me())), MISMATCH);
    }
    assert_eq!(
        (s.invoked.get(), s.records()),
        (1, 1),
        "a refused binding dispatches nothing"
    );
    let successor = dispatched(s.stop("R", Some("saved"), &caller(me())).unwrap());
    assert_eq!(successor.id, child_id("R", Some("saved")));
    // Bound for good: R3 cannot take it, even once R settles.
    refused(s.stop("R3", Some("saved"), &caller(me())), MISMATCH);
}

#[test]
fn two_retirements_claiming_one_predecessor_concurrently_leave_one_owner() {
    let s = Stops::new();
    s.job("saved", "failed");
    let jobs = s.jobs.borrow().clone();
    let paths = s.paths.clone();
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let racers: Vec<_> = ["RA", "RB"]
        .into_iter()
        .map(|r| {
            let (paths, jobs, barrier) = (paths.clone(), jobs.clone(), barrier.clone());
            std::thread::spawn(move || {
                barrier.wait();
                let lookup = |id: &str| Ok(jobs.get(id).cloned().or(recorded(&paths, id)?));
                admit(&paths, r, Some("saved"), &caller(me()), lookup)
                    .map(|a| matches!(a, Admission::Dispatch(_)))
            })
        })
        .collect();
    let results: Vec<_> = racers.into_iter().map(|t| t.join().unwrap()).collect();
    let won = results.iter().filter(|r| matches!(r, Ok(true))).count();
    let lost = results
        .iter()
        .filter(|r| {
            r.as_ref()
                .is_err_and(|e| e.to_string().starts_with(MISMATCH))
        })
        .count();
    assert_eq!((won, lost), (1, 1), "{results:?}");
}

#[test]
fn a_claim_cut_between_create_and_write_is_recovered_not_owned() {
    let s = Stops::new();
    s.job("saved", "failed");
    let claims = s
        .paths
        .root
        .join(crate::layout::STOP_RETIREMENTS)
        .join("claims");
    fs::create_dir_all(&claims).unwrap();
    for leftover in ["", "R"] {
        // An older writer created the claim and died before (or while) writing it.
        fs::write(claims.join("saved"), leftover).unwrap();
        assert!(
            claim(&s.paths, "R", "saved").unwrap(),
            "{leftover:?} is recovered"
        );
        assert_eq!(fs::read_to_string(claims.join("saved")).unwrap(), "R\n");
    }
    assert!(
        !claim(&s.paths, "R2", "saved").unwrap(),
        "a complete claim has one owner"
    );
    let names: Vec<_> = fs::read_dir(&claims)
        .unwrap()
        .flatten()
        .map(|e| e.file_name())
        .collect();
    assert_eq!(names.len(), 1, "no temporary claim is left: {names:?}");
}

#[test]
fn an_uncertain_dispatch_is_reconciled_never_sent_again() {
    let s = Stops::new();
    let first = dispatched(s.stop("R", None, &caller(me())).unwrap());
    // The provider may have the stop: marked before the call, then the claimant dies.
    STOP_REQUEST
        .sync_scope(first.clone(), || provider_call(&s.paths))
        .unwrap();
    let path = record_path(&s.paths, &first.id).unwrap();
    let mut record: Record = crate::record::load(&path).unwrap();
    assert_eq!(record.phase, UNCERTAIN);
    record.owner = Some(gone());
    crate::record::store(&path, &record).unwrap();
    let again = dispatched(s.admit("R", None, &caller(me())).unwrap());
    assert!(again.reconcile && again.id == first.id);
    let call = STOP_REQUEST.sync_scope(again, || provider_call(&s.paths));
    assert!(
        call.unwrap_err()
            .to_string()
            .starts_with("STOP_OUTCOME_UNCERTAIN")
    );
}

#[test]
fn replaying_an_imported_predecessor_carries_the_indexed_echo() {
    let s = Stops::new();
    s.job("saved", "failed");
    let successor = dispatched(s.stop("R", Some("saved"), &caller(me())).unwrap());
    assert_eq!(successor.echo["binding"], "dispatched");
    let v = replayed(s.stop("R", None, &caller(me())).unwrap()); // R's first entry: the import
    let echo = json!({"id":"R","op":"saved","succeeds":null,"binding":"imported","session":"s1","generation":"g1"});
    assert_eq!(
        (v["id"].as_str(), &v["retirement"]),
        (Some("saved"), &echo),
        "{v}"
    );
}

#[test]
fn a_complete_legacy_claim_keeps_its_owner_against_a_competitor() {
    let s = Stops::new();
    let first = dispatched(s.stop("R1", None, &caller(me())).unwrap());
    s.job(&first.id, "failed");
    // The older writer stored the complete owner without a final newline.
    let claims = s
        .paths
        .root
        .join(crate::layout::STOP_RETIREMENTS)
        .join("claims");
    fs::write(claims.join(&first.id), "R1").unwrap();
    refused(s.stop("R2", Some(&first.id), &caller(me())), MISMATCH);
    assert!(!claim(&s.paths, "R2", &first.id).unwrap());
    assert!(
        claim(&s.paths, "R1", &first.id).unwrap(),
        "its owner keeps it"
    );
    assert_eq!(fs::read_to_string(claims.join(&first.id)).unwrap(), "R1");
}
