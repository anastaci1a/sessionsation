//! SR-1: `api state` carries the cut of the fold that consumed its roster; `--runs` reads the
//! same table live, cached and from the DISK_FULL fallback.
use super::super::*;

#[tokio::test]
async fn live_and_cached_state_at_one_cut_carry_the_same_run_table() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::new(Some(tmp.path().join("state"))).unwrap();
    let sessions = vec!["s1".to_string()];
    let q = provider::events::RunQuery {
        sessions: &sessions,
        since: None,
    };
    let full = state_filtered(&paths, ArchiveFilter::Active).await.unwrap();
    assert!(full["cut"]["epoch"].is_string() && full["cut"]["obs"].as_u64() >= Some(1));
    // Without --runs the snapshot-only open runs never reach the output.
    let plain = state_runs(&paths, full.clone(), None).unwrap();
    assert!(plain.get("runs_open").is_none() && plain.get("runs").is_none());
    let live = state_runs(&paths, full, Some(&q)).unwrap();
    let runs = &live["runs"];
    assert_eq!(
        (runs["fresh"].clone(), runs["cut"].clone()),
        (json!(true), live["cut"].clone())
    );
    assert_eq!(runs["completeness"][0]["session_id"], "s1");
    assert_eq!(runs["completeness"][0]["complete"], true, "{runs}");
    let cached = state_cached(&paths, ArchiveFilter::Active).await.unwrap();
    let cached = state_runs(&paths, cached, Some(&q)).unwrap();
    assert_eq!(cached["cut"], live["cut"]);
    assert_eq!(
        serde_json::to_vec(&cached["runs"]).unwrap(),
        serde_json::to_vec(runs).unwrap()
    );
    // The DISK_FULL fallback serves the snapshot's table as not fresh.
    let error = anyhow::Error::new(std::io::Error::from_raw_os_error(libc::ENOSPC));
    let served = serve_snapshot_when_disk_full(&paths, ArchiveFilter::Active, error).unwrap();
    assert_eq!(
        state_runs(&paths, served, Some(&q)).unwrap()["runs"]["fresh"],
        false
    );
    // A snapshot from before the run table has no open rows to read.
    write_snapshot(
        &paths,
        ArchiveFilter::Active,
        &json!({"observed_at":daemon::now(),"sessions":[]}),
    );
    let old = state_cached(&paths, ArchiveFilter::Active).await.unwrap();
    let e = state_runs(&paths, old, Some(&q)).unwrap_err().to_string();
    assert!(e.starts_with("RUNS_UNAVAILABLE"), "{e}");
}
