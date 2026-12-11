use super::*;
use crate::provider::ProviderId;
use crate::{
    agent::Attest,
    model::Account,
    provider::claude::oauth::{
        EXPIRY_SKEW_MS,
        tests::{ACCESS, Fake, NEW_ACCESS, REFRESH},
    },
};
use std::os::unix::fs::MetadataExt;

struct Setup {
    fake: Fake,
    paths: Paths,
    session: String,
}
/// A registered Claude account on the fake's home, with one session; `live` records its sandbox.
fn setup(live: bool) -> Setup {
    let fake = Fake::new();
    let paths = Paths::new(Some(fake.tmp.path().join("root"))).unwrap();
    let mut account = Account::with_provider(ProviderId::Claude, "work".into(), String::new());
    account.config_home = Some(crate::provider::resolve::ConfigHome::adopt(
        fake.home.clone(),
    ));
    let mut store = crate::store::Store::open(&paths).unwrap();
    let mut state = store.load().unwrap();
    state.insert_account(account);
    store.save(&state, 1, "test", "").unwrap();
    let conv = uuid::Uuid::new_v4().to_string();
    let session = crate::catalog::record_provider_launch(
        &paths,
        ProviderId::Claude,
        "work",
        &conv,
        "s",
        None,
        None,
    )
    .unwrap();
    crate::paths::private_dir(dir(&paths, &session.id).parent().unwrap()).unwrap();
    if live {
        let (pid, start) = (
            std::process::id(),
            crate::proc::identity::start_time(std::process::id()).unwrap(),
        );
        let entry = Attest {
            pid,
            start,
            kind: "sandbox".into(),
            session: Some(session.id.clone()),
            pid_ns: None,
            container: None,
        };
        crate::agent::attest(&paths, entry).unwrap();
    }
    Setup {
        fake,
        paths,
        session: session.id,
    }
}
fn gid() -> u32 {
    unsafe { libc::getegid() }
}
fn mirror_of(s: &Setup) -> serde_json::Value {
    std::fs::read_to_string(dir(&s.paths, &s.session).join(oauth::CREDENTIALS_FILE))
        .unwrap()
        .parse()
        .unwrap()
}
fn soon() -> i64 {
    crate::timing::now_ms() + EXPIRY_SKEW_MS + 60_000
}

#[tokio::test]
async fn the_mirror_has_no_refresh_token_and_follows_every_rotation() {
    let s = setup(true);
    s.fake.login(crate::timing::now_ms() + 3_600_000);
    let file = dir(&s.paths, &s.session).join(oauth::CREDENTIALS_FILE);
    tick(&s.paths, &s.fake.client, gid()).await;
    let first = mirror_of(&s);
    assert_eq!(first["claudeAiOauth"]["accessToken"], ACCESS);
    assert!(first["claudeAiOauth"].get("refreshToken").is_none());
    assert!(first["mcpOAuth"].is_object(), "every other field stays");
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(!text.contains(REFRESH));
    assert_eq!(std::fs::metadata(&file).unwrap().mode() & 0o777, 0o640);
    assert_eq!(
        std::fs::metadata(file.parent().unwrap()).unwrap().mode() & 0o777,
        0o750
    );
    // A root CLI session rotates the account file; one pass later the mirror matches it
    // (replaced by rename, so no reader ever sees a partial file).
    let mut rotated = s.fake.file();
    rotated["claudeAiOauth"]["accessToken"] = serde_json::json!("x");
    rotated["claudeAiOauth"]["expiresAt"] = serde_json::json!(crate::timing::now_ms() + 7_200_000);
    std::fs::write(
        crate::provider::claude::oauth::credentials_path(&s.fake.home),
        rotated.to_string(),
    )
    .unwrap();
    tick(&s.paths, &s.fake.client, gid()).await;
    assert_eq!(mirror_of(&s)["claudeAiOauth"]["accessToken"], "x");
    assert_eq!(s.fake.calls("token"), 0, "a fresh token is not renewed");
    let again = std::fs::metadata(&file).unwrap().modified().unwrap();
    tick(&s.paths, &s.fake.client, gid()).await;
    assert_eq!(
        std::fs::metadata(&file).unwrap().modified().unwrap(),
        again,
        "unchanged: not rewritten"
    );
}

#[tokio::test]
async fn the_mirror_directory_is_never_a_link() {
    let s = setup(false);
    s.fake.login(crate::timing::now_ms() + 3_600_000);
    let target = s.fake.tmp.path().join("victim");
    std::fs::write(&target, "keep").unwrap();
    std::os::unix::fs::symlink(&target, dir(&s.paths, &s.session)).unwrap();
    assert!(sync(&s.paths, &s.session, &account_of(&s), gid()).is_err());
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
}
fn account_of(s: &Setup) -> Account {
    let session = crate::catalog::find(&s.paths, &s.session).unwrap();
    crate::provider::resolve::account_of(&s.paths, &session).unwrap()
}

#[tokio::test]
async fn renewal_happens_only_with_a_live_sandboxed_session_and_reaches_the_mirror() {
    // Not live: the token is due, nothing renews it and no mirror is written.
    let idle = setup(false);
    idle.fake.login(soon());
    idle.fake.renewed();
    tick(&idle.paths, &idle.fake.client, gid()).await;
    assert_eq!(idle.fake.calls("token"), 0);
    assert!(!dir(&idle.paths, &idle.session).exists());
    assert_eq!(idle.fake.file()["claudeAiOauth"]["accessToken"], ACCESS);
    // Live: renewed ahead of Claude's 300 s margin, under its lock, and mirrored.
    let live = setup(true);
    live.fake.login(soon());
    live.fake.renewed();
    tick(&live.paths, &live.fake.client, gid()).await;
    assert_eq!(live.fake.calls("token"), 1);
    assert_eq!(live.fake.file()["claudeAiOauth"]["accessToken"], NEW_ACCESS);
    let m = mirror_of(&live);
    assert_eq!(m["claudeAiOauth"]["accessToken"], NEW_ACCESS);
    assert!(m["claudeAiOauth"].get("refreshToken").is_none());
    // A token beyond the margin is left alone.
    tick(&live.paths, &live.fake.client, gid()).await;
    assert_eq!(live.fake.calls("token"), 1);
}
