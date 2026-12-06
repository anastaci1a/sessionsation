//! Emulated leaves (plain directories that the kernel would remove with the cgroup): the
//! identity, journal and replay rules of 1.78.0 closure. The kernel behaviour (kill,
//! `populated`, membership, removal) is the host-gated tests' job.
use super::*;

fn setup() -> (tempfile::TempDir, Paths, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::new(Some(tmp.path().join("state"))).unwrap();
    let root = tmp.path().join("cgroup");
    fs::create_dir_all(&root).unwrap();
    (tmp, paths, root)
}
fn me() -> (u32, u64) {
    let pid = std::process::id();
    (pid, process_info(pid).unwrap().start_time)
}
fn events(leaf: &Path, populated: u8) {
    fs::write(
        leaf.join("cgroup.events"),
        format!("populated {populated}\nfrozen 0\n"),
    )
    .unwrap();
}
fn launch(paths: &Paths) -> Launch {
    crate::record::load(&record(paths, "s1", me()).unwrap()).unwrap()
}

#[tokio::test]
async fn a_launch_records_and_joins_its_leaf_and_a_stop_proves_exactly_it_closed() {
    let (_t, paths, root) = setup();
    enter_at(&root, &paths, "s1", None, true).unwrap();
    let leaf = leaf_of(&root, "s1", me());
    assert_eq!(fs::read_to_string(leaf.join("cgroup.procs")).unwrap(), "0");
    assert_eq!(launch(&paths).scope, "leaf");
    // The stop of this launch binds to it before signalling (the target is this process).
    let bound = bind(&paths, "s1", Some(me()));
    assert_eq!(bound, Some(me()));
    events(&leaf, 0);
    let reap = reap_at(&root, &paths, "s1", bound).await;
    assert_eq!(
        (reap["state"].as_str(), reap["boundary"].as_str()),
        (Some("closed"), Some("sandbox")),
        "{reap}"
    );
    assert_eq!(
        reap["generation"],
        json!({"pid":me().0,"process_start":me().1})
    );
    assert_eq!(fs::read_to_string(leaf.join("cgroup.kill")).unwrap(), "1");
    assert_eq!(launch(&paths).closed, Some(reap.clone()));
    // Replay after the proof (removal is the kernel's; here the emulated leaf stays empty).
    assert_eq!(reap_at(&root, &paths, "s1", bound).await, reap);
}

#[tokio::test]
async fn another_generation_or_a_leftover_leaf_never_proves_the_target_closed() {
    let (_t, paths, root) = setup();
    enter_at(&root, &paths, "s1", None, false).unwrap();
    let leaf = leaf_of(&root, "s1", me());
    events(&leaf, 0);
    // A stop of another (live) process of the session is not bound to this launch.
    assert_eq!(
        bind(&paths, "s1", Some((1, process_info(1).unwrap().start_time))),
        None
    );
    let reap = reap_at(&root, &paths, "s1", None).await;
    assert_eq!(reap["reason"], "REAP_UNBOUND", "{reap}");
    assert_eq!(
        fs::read_to_string(leaf.join("cgroup.kill")).ok(),
        None,
        "nothing was killed"
    );
    // The target's leaf is missing; a leftover leaf of another generation does not stand in.
    fs::remove_dir_all(&leaf).unwrap();
    let leftover = leaf_of(&root, "s1", (1, 1));
    fs::create_dir_all(&leftover).unwrap();
    events(&leftover, 0);
    let reap = reap_at(&root, &paths, "s1", Some(me())).await;
    assert_eq!(
        (reap["state"].as_str(), reap["reason"].as_str()),
        (Some("failed"), Some("REAP_UNPROVEN"))
    );
    assert!(fs::read_to_string(leftover.join("cgroup.kill")).is_err());
}

#[test]
fn a_stop_binds_its_own_launch_and_never_the_newest_one() {
    let (_t, paths, _root) = setup();
    for id in [(11, 11), (12, 12)] {
        let launch = Launch {
            pid: id.0,
            start: id.1,
            scope: "leaf".into(),
            tagged: false,
            closed: None,
        };
        crate::record::store(&record(&paths, "s1", id).unwrap(), &launch).unwrap();
    }
    // Both leaders exited: the first launch's stop binds the first, never the newest.
    assert_eq!(bind(&paths, "s1", Some((11, 11))), Some((11, 11)));
    assert_eq!(bind(&paths, "s1", None), None);
    assert_eq!(
        bind(&paths, "s1", Some((13, 13))),
        None,
        "unknown to every record: unbound"
    );
    assert_eq!(
        bind(&paths, "s2", Some((13, 13))),
        Some((13, 13)),
        "no records: before 1.78"
    );
}

#[test]
fn a_failed_reap_error_carries_the_retirement_echo() {
    let request = crate::external::retire::StopRequest {
        id: "stop-1".into(),
        echo: json!({"id":"R","op":"stop-1"}),
        launch: None,
        reconcile: false,
    };
    let failed = reap_value("failed", Some("STOP_REAP_TIMEOUT"), None);
    let error = crate::external::STOP_REQUEST
        .sync_scope(request, || checked("stop-1", failed))
        .unwrap_err();
    let n = error
        .downcast_ref::<crate::session_model::NotConfirmed>()
        .unwrap();
    assert_eq!(n.code, "STOP_REAP_TIMEOUT");
    assert_eq!(
        (
            n.operation["id"].as_str(),
            n.operation["retirement"]["id"].as_str()
        ),
        (Some("stop-1"), Some("R"))
    );
    assert_eq!(n.operation["reap"]["reason"], "STOP_REAP_TIMEOUT");
}

#[tokio::test]
async fn a_still_populated_leaf_fails_bound_and_replays_check_the_proof_first() {
    let (_t, paths, root) = setup();
    enter_at(&root, &paths, "s1", None, false).unwrap();
    let leaf = leaf_of(&root, "s1", me());
    events(&leaf, 1);
    let reap = reap_at(&root, &paths, "s1", Some(me())).await;
    assert_eq!(
        (reap["state"].as_str(), reap["reason"].as_str()),
        (Some("failed"), Some("STOP_REAP_TIMEOUT"))
    );
    assert!(
        launch(&paths).closed.is_none(),
        "no proof without populated 0"
    );
    events(&leaf, 0);
    let proof = reap_at(&root, &paths, "s1", Some(me())).await;
    assert_eq!(
        (proof["state"].as_str(), proof["boundary"].as_str()),
        (Some("closed"), Some("root_payload"))
    );
    // The cut between proof and removal: a repopulated leaf is never certified.
    events(&leaf, 1);
    assert_eq!(
        reap_at(&root, &paths, "s1", Some(me())).await["reason"],
        "REAP_REPOPULATED"
    );
    events(&leaf, 0);
    assert_eq!(reap_at(&root, &paths, "s1", Some(me())).await, proof);
}

#[tokio::test]
async fn unconfined_is_only_a_recorded_launch_and_an_unrecorded_launch_fails() {
    let (_t, paths, root) = setup();
    let reap = reap_at(&root, &paths, "s1", Some((5, 5))).await; // no launch record: before 1.78
    assert_eq!(
        (reap["state"].as_str(), reap["reason"].as_str()),
        (Some("unconfined"), Some("PRE_1_78_LAUNCH"))
    );
    enter_at(&root, &paths, "s1", Some("SHARED_SERVER"), false).unwrap();
    let reap = reap_at(&root, &paths, "s1", Some(me())).await;
    assert_eq!(
        (reap["state"].as_str(), reap["reason"].as_str()),
        (Some("unconfined"), Some("SHARED_SERVER"))
    );
    let file = root.join("not-a-dir");
    fs::write(&file, "").unwrap();
    enter_at(&file, &paths, "s1", None, false).unwrap();
    assert_eq!(launch(&paths).scope, "unconfined:NO_CGROUP2");
    // The record must exist before exec: a launch that cannot write it fails.
    let blocked = paths.root.join(crate::layout::GENERATIONS);
    fs::remove_dir_all(&blocked).unwrap();
    fs::write(&blocked, "").unwrap();
    assert!(enter_at(&root, &paths, "s1", None, false).is_err());
}
// Host-gated (1.78.0 H1-H6): the real kernel, as root, with SESSIONSATION_HOST_CGROUP=1. Every
// cgroup is under a test-owned subtree `<mount>/sessionsation-host-test-<pid>` and every
// process is the test's own; nothing else on the host is read or written.
struct Host {
    root: PathBuf,
    _tmp: tempfile::TempDir,
    paths: Paths,
    children: Vec<std::process::Child>,
}
impl Host {
    fn new() -> Self {
        assert_eq!(
            std::env::var("SESSIONSATION_HOST_CGROUP").as_deref(),
            Ok("1"),
            "host-gated: set SESSIONSATION_HOST_CGROUP=1"
        );
        assert_eq!(unsafe { libc::geteuid() }, 0, "host-gated: needs root");
        let root = PathBuf::from(format!(
            "/sys/fs/cgroup/sessionsation-host-test-{}",
            std::process::id()
        ));
        fs::create_dir(&root).expect("host-gated: a writable cgroup2 mount at /sys/fs/cgroup");
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(Some(tmp.path().join("state"))).unwrap();
        Host {
            root,
            _tmp: tmp,
            paths,
            children: vec![],
        }
    }
    /// A test-owned process that first joins `cgroup` (created under the test root), then runs `script`.
    fn spawn(&mut self, cgroup: &str, script: &str) -> u32 {
        let dir = self.root.join(cgroup);
        fs::create_dir_all(&dir).unwrap();
        let joined = self
            ._tmp
            .path()
            .join(format!("joined-{}", self.children.len()));
        let join = format!(
            "echo $$ > {}/cgroup.procs && touch {} && exec sh -c '{script}'",
            dir.display(),
            joined.display()
        );
        let child = std::process::Command::new("sh")
            .args(["-c", &join])
            .spawn()
            .unwrap();
        let pid = child.id();
        self.children.push(child);
        let until = std::time::Instant::now() + Duration::from_secs(5);
        while !joined.exists() {
            assert!(
                std::time::Instant::now() < until,
                "{cgroup}: the process did not join"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        pid
    }
    /// The generation record of `session`, as a launch would write it for its leaf.
    fn launched(&self, session: &str, leaf: &str, tagged: bool, scope: &str) {
        let (pid, start) = leaf.split_once('-').unwrap();
        let launch = Launch {
            pid: pid.parse().unwrap(),
            start: start.parse().unwrap(),
            scope: scope.into(),
            tagged,
            closed: None,
        };
        let id = (launch.pid, launch.start);
        crate::record::store(&record(&self.paths, session, id).unwrap(), &launch).unwrap();
    }
    fn members(&self, cgroup: &str) -> Vec<u32> {
        let procs =
            fs::read_to_string(self.root.join(cgroup).join("cgroup.procs")).unwrap_or_default();
        procs.lines().filter_map(|l| l.parse().ok()).collect()
    }
    /// The named sentinels: sibling and protected sessions, herdr, elogind and docker stand-ins.
    fn sentinels(&mut self) -> Vec<(&'static str, u32)> {
        let names = [
            ("sibling session", "sessionsation/sibling/1-1"),
            ("protected session", "sessionsation/protected/1-1"),
            ("herdr", "herdr-stand-in"),
            ("elogind", "elogind-stand-in"),
            ("docker", "docker-stand-in"),
        ];
        names
            .into_iter()
            .map(|(name, cg)| (name, self.spawn(cg, "sleep 600")))
            .collect()
    }
}
fn alive(pid: u32) -> bool {
    crate::proc::identity::stat(pid).is_ok_and(|s| s.state != 'Z')
}
impl Drop for Host {
    fn drop(&mut self) {
        for child in &mut self.children {
            let _ = child.kill();
            let _ = child.wait();
        }
        // Children first: rmdir of every test-owned cgroup, deepest paths first.
        let mut dirs = vec![];
        let mut stack = vec![self.root.clone()];
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(&d)
                .into_iter()
                .flatten()
                .flatten()
                .filter(|e| e.path().is_dir())
            {
                stack.push(e.path());
            }
            dirs.push(d);
        }
        for d in dirs.iter().rev() {
            let _ = fs::write(d.join("cgroup.kill"), "1");
            for _ in 0..100 {
                if fs::remove_dir(d).is_ok() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

/// H1: a root payload that forks, double-forks, setsids and chdirs leaves orphans at ppid 1;
/// the reap kills every one of them and no sentinel.
#[tokio::test]
#[ignore = "host-gated: root and a writable cgroup2 mount; SESSIONSATION_HOST_CGROUP=1"]
async fn host_gated_reap_kills_every_descendant_and_no_sentinel() {
    let mut h = Host::new();
    let sentinels = h.sentinels();
    let payload = "(setsid sh -c \"cd /; sleep 600\" &); (sh -c \"sleep 600 &\" &); sleep 600 & exec sleep 600";
    h.spawn("sessionsation/s1/7-7", payload);
    std::thread::sleep(Duration::from_millis(300));
    let members = h.members("sessionsation/s1/7-7");
    assert!(members.len() >= 4, "{members:?}");
    h.launched("s1", "7-7", false, "leaf");
    let reap = reap_at(&h.root, &h.paths, "s1", Some((7, 7))).await;
    assert_eq!(
        (reap["state"].as_str(), reap["boundary"].as_str()),
        (Some("closed"), Some("root_payload")),
        "{reap}"
    );
    assert!(members.iter().all(|p| !alive(*p)), "survivors: {members:?}");
    assert!(!h.root.join("sessionsation/s1/7-7").exists());
    for (name, pid) in sentinels {
        assert!(alive(pid), "{name} sentinel {pid} was killed");
    }
}

/// H2: a tagged payload in its own pid namespace (the bwrap stand-in): the namespace init,
/// its members and the monitor outside it are all reaped; boundary `sandbox`.
#[tokio::test]
#[ignore = "host-gated: root and a writable cgroup2 mount; SESSIONSATION_HOST_CGROUP=1"]
async fn host_gated_tagged_namespace_is_reaped_whole() {
    let mut h = Host::new();
    let sentinels = h.sentinels();
    h.spawn(
        "sessionsation/s2/8-8",
        "unshare --pid --fork sh -c \"sleep 600 & setsid sleep 600 & wait\"",
    );
    std::thread::sleep(Duration::from_millis(300));
    let members = h.members("sessionsation/s2/8-8");
    assert!(members.len() >= 4, "{members:?}");
    h.launched("s2", "8-8", true, "leaf");
    let reap = reap_at(&h.root, &h.paths, "s2", Some((8, 8))).await;
    assert_eq!(
        (reap["state"].as_str(), reap["boundary"].as_str()),
        (Some("closed"), Some("sandbox")),
        "{reap}"
    );
    assert!(members.iter().all(|p| !alive(*p)), "survivors: {members:?}");
    for (name, pid) in sentinels {
        assert!(alive(pid), "{name} sentinel {pid} was killed");
    }
}

/// H3: the documented limit. A root payload can migrate itself out of its leaf; it is then
/// outside the proof and survives, which is why `root_payload` never proves closure.
#[tokio::test]
#[ignore = "host-gated: root and a writable cgroup2 mount; SESSIONSATION_HOST_CGROUP=1"]
async fn host_gated_a_root_payload_can_leave_its_leaf_and_is_reported_root_payload() {
    let mut h = Host::new();
    let out = h.root.join("escaped");
    fs::create_dir_all(&out).unwrap();
    let escape = format!(
        "sh -c \"echo \\$\\$ > {}/cgroup.procs; exec sleep 600\" & exec sleep 600",
        out.display()
    );
    h.spawn("sessionsation/s3/9-9", &escape);
    std::thread::sleep(Duration::from_millis(300));
    let escaped = h.members("escaped");
    assert_eq!(escaped.len(), 1, "{escaped:?}");
    h.launched("s3", "9-9", false, "leaf");
    let reap = reap_at(&h.root, &h.paths, "s3", Some((9, 9))).await;
    assert_eq!(
        (reap["state"].as_str(), reap["boundary"].as_str()),
        (Some("closed"), Some("root_payload")),
        "{reap}"
    );
    assert!(alive(escaped[0]), "the escaped process is outside the leaf");
    let _ = fs::write(out.join("cgroup.kill"), "1");
}

/// H5: a stale generation (its main process exited, children still running) is reaped.
/// H6: an unconfined launch's processes are never touched.
#[tokio::test]
#[ignore = "host-gated: root and a writable cgroup2 mount; SESSIONSATION_HOST_CGROUP=1"]
async fn host_gated_a_stale_generation_is_reaped_and_an_unconfined_one_untouched() {
    let mut h = Host::new();
    h.spawn("sessionsation/s5/5-5", "(setsid sleep 600 &); exit 0");
    std::thread::sleep(Duration::from_millis(300));
    let orphans = h.members("sessionsation/s5/5-5");
    assert_eq!(orphans.len(), 1, "{orphans:?}");
    h.launched("s5", "5-5", false, "leaf");
    assert_eq!(
        reap_at(&h.root, &h.paths, "s5", Some((5, 5))).await["state"],
        "closed"
    );
    assert!(!alive(orphans[0]));
    let untouched = h.spawn("sessionsation/s6/6-6", "sleep 600");
    h.launched("s6", "6-6", false, "unconfined:SHARED_SERVER");
    let reap = reap_at(&h.root, &h.paths, "s6", Some((6, 6))).await;
    assert_eq!(
        (reap["state"].as_str(), reap["reason"].as_str()),
        (Some("unconfined"), Some("SHARED_SERVER"))
    );
    assert!(alive(untouched));
}

/// Two generations of one session: the stop of the recorded one kills exactly its leaf; a
/// process in the other generation's leaf (the sentinel) survives.
#[tokio::test]
#[ignore = "host-gated: root and a writable cgroup2 mount; SESSIONSATION_HOST_CGROUP=1"]
async fn host_gated_a_stop_kills_only_its_own_generation_of_the_session() {
    let mut h = Host::new();
    let other_generation = h.spawn("sessionsation/s7/11-11", "sleep 600");
    let target = h.spawn(
        "sessionsation/s7/10-10",
        "(setsid sleep 600 &); exec sleep 600",
    );
    std::thread::sleep(Duration::from_millis(200));
    let members = h.members("sessionsation/s7/10-10");
    h.launched("s7", "10-10", false, "leaf");
    let reap = reap_at(&h.root, &h.paths, "s7", Some((10, 10))).await;
    assert_eq!(reap["state"], "closed", "{reap}");
    assert!(members.iter().all(|p| !alive(*p)) && !alive(target));
    assert!(
        alive(other_generation),
        "the other generation's process was killed"
    );
    assert!(h.root.join("sessionsation/s7/11-11").exists());
}

/// Two launches of one session, both leaders exited, both with surviving descendants: the
/// stop of the first reaps only its leaf; the second's descendants survive.
#[tokio::test]
#[ignore = "host-gated: root and a writable cgroup2 mount; SESSIONSATION_HOST_CGROUP=1"]
async fn host_gated_retiring_the_first_of_two_exited_launches_reaps_only_it() {
    let mut h = Host::new();
    h.spawn("sessionsation/s8/30-30", "(setsid sleep 600 &); exit 0");
    h.spawn("sessionsation/s8/31-31", "(setsid sleep 600 &); exit 0");
    std::thread::sleep(Duration::from_millis(300));
    let (first, second) = (
        h.members("sessionsation/s8/30-30"),
        h.members("sessionsation/s8/31-31"),
    );
    assert_eq!((first.len(), second.len()), (1, 1), "{first:?} {second:?}");
    h.launched("s8", "30-30", false, "leaf");
    h.launched("s8", "31-31", false, "leaf"); // the newest launch record
    let bound = bind(&h.paths, "s8", Some((30, 30)));
    assert_eq!(bound, Some((30, 30)));
    assert_eq!(
        reap_at(&h.root, &h.paths, "s8", bound).await["state"],
        "closed"
    );
    assert!(!alive(first[0]), "the first launch's descendant was reaped");
    assert!(alive(second[0]), "the second launch's descendant survives");
}
