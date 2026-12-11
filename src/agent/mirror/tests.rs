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
            kind: crate::agent::SESSION_KIND.into(),
            session: Some(session.id.clone()),
            ..Default::default()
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

#[tokio::test]
async fn the_mirror_has_no_refresh_token_and_follows_every_rotation() {
    let s = setup(true);
    s.fake.login(crate::timing::now_ms() + 3_600_000);
    let file = dir(&s.paths, &s.session).join(oauth::CREDENTIALS_FILE);
    tick(&s.paths, &s.fake.client, gid()).await;
    let first = mirror_of(&s);
    assert_eq!(first["claudeAiOauth"]["accessToken"], ACCESS);
    assert!(first["claudeAiOauth"].get("refreshToken").is_none());
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(first.get("mcpOAuth").is_none() && !text.contains("other-fixture"));
    assert_eq!(first["claudeAiOauth"]["subscriptionType"], "max");
    assert!(!text.contains(REFRESH));
    assert_eq!(std::fs::metadata(&file).unwrap().mode() & 0o777, 0o640);
    assert_eq!(
        std::fs::metadata(file.parent().unwrap()).unwrap().mode() & 0o777,
        0o750
    );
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
}

#[tokio::test]
async fn renewal_happens_only_with_a_live_sandboxed_session_and_reaches_the_mirror() {
    let soon = crate::timing::now_ms() + EXPIRY_SKEW_MS + 60_000;
    let idle = setup(false);
    idle.fake.login(soon);
    idle.fake.renewed();
    tick(&idle.paths, &idle.fake.client, gid()).await;
    assert_eq!(idle.fake.calls("token"), 0);
    assert!(!dir(&idle.paths, &idle.session).exists());
    assert_eq!(idle.fake.file()["claudeAiOauth"]["accessToken"], ACCESS);
    let live = setup(true);
    live.fake.login(soon);
    live.fake.renewed();
    tick(&live.paths, &live.fake.client, gid()).await;
    assert_eq!(live.fake.calls("token"), 1);
    assert_eq!(live.fake.file()["claudeAiOauth"]["accessToken"], NEW_ACCESS);
    let m = mirror_of(&live);
    assert_eq!(m["claudeAiOauth"]["accessToken"], NEW_ACCESS);
    assert!(m["claudeAiOauth"].get("refreshToken").is_none());
    tick(&live.paths, &live.fake.client, gid()).await;
    assert_eq!(live.fake.calls("token"), 1);
}

#[test]
fn the_config_snapshot_copies_only_the_allowlist_with_agent_group_modes() {
    use std::os::unix::fs::{MetadataExt, symlink};
    let tmp = tempfile::tempdir().unwrap();
    let (home, to, shared) = (
        tmp.path().join("home"),
        tmp.path().join("cfg"),
        tmp.path().join("shared"),
    );
    for d in [home.join("plugins"), home.join("projects"), shared.clone()] {
        std::fs::create_dir_all(d).unwrap();
    }
    symlink(&shared, home.join("commands")).unwrap();
    std::fs::write(shared.join("hook.sh"), "true").unwrap();
    for f in [
        "settings.json",
        ".credentials.json",
        ".claude.json",
        "plugins/p.json",
        "projects/t.jsonl",
    ] {
        std::fs::write(home.join(f), f).unwrap();
    }
    symlink("/etc/hostname", home.join("plugins/link")).unwrap();
    let fifo = std::ffi::CString::new(home.join("plugins/fifo").to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    snapshot(&home, &to, gid(), 1 << 20).unwrap();
    let m = |p: &str| std::fs::metadata(to.join(p)).unwrap();
    let modes = ["settings.json", "plugins", "commands"].map(|p| m(p).mode() & 0o777);
    assert_eq!(
        (modes, m("settings.json").gid()),
        ([0o640, 0o750, 0o750], gid())
    );
    assert_eq!(
        std::fs::read_to_string(to.join("commands/hook.sh")).unwrap(),
        "true"
    );
    assert!(to.join("plugins/p.json").exists());
    for absent in [
        ".credentials.json",
        ".claude.json",
        "projects",
        "plugins/link",
        "plugins/fifo",
        "statsig",
    ] {
        assert!(!to.join(absent).exists(), "{absent}");
    }
    snapshot(&home, &to, gid(), 13).unwrap();
    assert!(to.join("settings.json").exists() && !to.join("plugins/p.json").exists());
}
