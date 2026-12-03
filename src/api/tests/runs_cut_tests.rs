//! SR-1: a full `api state` carries the cut of the fold that consumed its roster, the same
//! cut `api events` returns beside its cursor.
use super::super::*;

#[tokio::test]
async fn state_and_events_return_one_cut() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::new(Some(tmp.path().join("state"))).unwrap();
    let full = state_filtered(&paths, ArchiveFilter::Active).await.unwrap();
    let cut = &full["cut"];
    assert!(
        cut["epoch"].as_str().is_some_and(|e| !e.is_empty()),
        "{full}"
    );
    assert!(full.get("cut_stale").is_none() && full.get("runs_open").is_none());
    let q = provider::events::Query {
        after: 0,
        wait: 0,
        session: None,
        kind: None,
        limit: None,
    };
    let events = provider::events::read(&paths, q).await.unwrap();
    assert_eq!(&events["cut"], cut);
    // The cached snapshot serves the cut it was folded at.
    let cached = state_cached(&paths, ArchiveFilter::Active).await.unwrap();
    assert_eq!(&cached["cut"], cut);
}
