//! Emulated leaves (plain directories): the journal and replay rules of 1.78.0 closure. The
//! kernel behaviour (kill, `populated`, membership) is the host-gated tests' job.
use super::*;

fn setup() -> (tempfile::TempDir, Paths, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::new(Some(tmp.path().join("state"))).unwrap();
    let root = tmp.path().join("cgroup");
    fs::create_dir_all(&root).unwrap();
    (tmp, paths, root)
}
fn leaf(root: &Path) -> PathBuf {
    let dir = session_dir(root, "s1");
    let leaves = fs::read_dir(&dir).unwrap().flatten().map(|e| e.path());
    leaves.into_iter().next().unwrap()
}
fn events(leaf: &Path, populated: u8) {
    fs::write(
        leaf.join("cgroup.events"),
        format!("populated {populated}\nfrozen 0\n"),
    )
    .unwrap();
}
fn launch(paths: &Paths) -> Launch {
    crate::record::load(&record(paths, "s1").unwrap()).unwrap()
}

#[tokio::test]
async fn a_launch_joins_a_leaf_and_a_stop_proves_it_closed_before_removing_it() {
    let (_t, paths, root) = setup();
    enter_at(&root, &paths, "s1", None, true);
    let leaf = leaf(&root);
    assert_eq!(fs::read_to_string(leaf.join("cgroup.procs")).unwrap(), "0");
    assert_eq!(launch(&paths).scope, "leaf");
    events(&leaf, 0);
    let reap = reap_at(&root, &paths, "s1").await;
    assert_eq!(reap["state"], "closed", "{reap}");
    assert_eq!(reap["boundary"], "sandbox");
    assert_eq!(fs::read_to_string(leaf.join("cgroup.kill")).ok(), None); // removed with it
    assert!(!leaf.exists());
    assert_eq!(launch(&paths).closed, Some(reap.clone()));
    // Replay after removal (the cut between rmdir and `verified`): the journaled proof.
    assert_eq!(reap_at(&root, &paths, "s1").await, reap);
}

#[tokio::test]
async fn a_still_populated_leaf_fails_bound_and_is_kept_for_a_successor() {
    let (_t, paths, root) = setup();
    enter_at(&root, &paths, "s1", None, false);
    let leaf = leaf(&root);
    events(&leaf, 1);
    let reap = reap_at(&root, &paths, "s1").await;
    assert_eq!(reap["state"], "failed", "{reap}");
    assert_eq!(reap["reason"], "STOP_REAP_TIMEOUT");
    assert_eq!(fs::read_to_string(leaf.join("cgroup.kill")).unwrap(), "1");
    assert!(leaf.exists() && launch(&paths).closed.is_none());
    // A successor repeats the kill and closes it once it empties.
    events(&leaf, 0);
    let reap = reap_at(&root, &paths, "s1").await;
    assert_eq!(
        (reap["state"].as_str(), reap["boundary"].as_str()),
        (Some("closed"), Some("root_payload"))
    );
}

#[tokio::test]
async fn replay_between_proof_and_removal_removes_only_an_empty_leaf() {
    let (_t, paths, root) = setup();
    enter_at(&root, &paths, "s1", None, false);
    let leaf = leaf(&root);
    let proof = json!({"state":"closed","reason":null,"leaf":"x","observed_at":1,"boundary":"root_payload"});
    let mut l = launch(&paths);
    l.closed = Some(proof.clone());
    crate::record::store(&record(&paths, "s1").unwrap(), &l).unwrap(); // crash after the proof
    events(&leaf, 1);
    let reap = reap_at(&root, &paths, "s1").await;
    assert_eq!(reap["reason"], "REAP_REPOPULATED", "{reap}");
    assert!(leaf.exists());
    events(&leaf, 0);
    assert_eq!(reap_at(&root, &paths, "s1").await, proof);
    assert!(!leaf.exists());
}

#[tokio::test]
async fn a_missing_leaf_never_reads_closed_and_unconfined_is_only_a_known_launch() {
    let (_t, paths, root) = setup();
    let reap = reap_at(&root, &paths, "s1").await; // no launch record: before 1.78
    assert_eq!(
        (reap["state"].as_str(), reap["reason"].as_str()),
        (Some("unconfined"), Some("PRE_1_78_LAUNCH"))
    );
    enter_at(&root, &paths, "s1", None, false);
    fs::remove_dir_all(leaf(&root)).unwrap(); // lost without a proof
    let reap = reap_at(&root, &paths, "s1").await;
    assert_eq!(
        (reap["state"].as_str(), reap["reason"].as_str()),
        (Some("failed"), Some("REAP_UNPROVEN"))
    );
    enter_at(&root, &paths, "s1", Some("SHARED_SERVER"), false);
    let reap = reap_at(&root, &paths, "s1").await;
    assert_eq!(
        (reap["state"].as_str(), reap["reason"].as_str()),
        (Some("unconfined"), Some("SHARED_SERVER"))
    );
    // A root where no leaf can be made: the launch records why.
    let file = root.join("not-a-dir");
    fs::write(&file, "").unwrap();
    enter_at(&file, &paths, "s1", None, false);
    assert_eq!(launch(&paths).scope, "unconfined:NO_CGROUP2");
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
        crate::record::store(&record(&self.paths, session).unwrap(), &launch).unwrap();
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
    let reap = reap_at(&h.root, &h.paths, "s1").await;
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
    let reap = reap_at(&h.root, &h.paths, "s2").await;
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
    let reap = reap_at(&h.root, &h.paths, "s3").await;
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
    assert_eq!(reap_at(&h.root, &h.paths, "s5").await["state"], "closed");
    assert!(!alive(orphans[0]));
    let untouched = h.spawn("sessionsation/s6/6-6", "sleep 600");
    h.launched("s6", "6-6", false, "unconfined:SHARED_SERVER");
    let reap = reap_at(&h.root, &h.paths, "s6").await;
    assert_eq!(
        (reap["state"].as_str(), reap["reason"].as_str()),
        (Some("unconfined"), Some("SHARED_SERVER"))
    );
    assert!(alive(untouched));
}
