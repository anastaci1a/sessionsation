use super::super::*;
use crate::provider::ProviderId;

fn state() -> State {
    let mut s = State::default();
    s.insert_account(Account::new("work".into(), String::new()));
    s.insert_account(Account::with_provider(
        ProviderId::Claude,
        "work".into(),
        String::new(),
    ));
    s.insert_account(Account::with_provider(
        ProviderId::Gemini,
        "solo".into(),
        String::new(),
    ));
    s
}
#[test]
fn the_same_name_coexists_under_two_providers() {
    let s = state();
    assert_eq!(s.accounts.len(), 3);
    assert!(s.accounts.contains_key("work"), "Codex keeps its bare key");
    assert!(s.accounts.contains_key("claude:work"));
    assert_eq!(
        s.account(ProviderId::Codex, "work").unwrap().provider,
        ProviderId::Codex
    );
    assert_eq!(
        s.account(ProviderId::Claude, "work").unwrap().provider,
        ProviderId::Claude
    );
    assert!(s.account(ProviderId::Gemini, "work").is_none());
}
#[test]
fn bare_names_resolve_only_while_unambiguous() {
    let s = state();
    assert_eq!(
        s.resolve_account("solo", None).unwrap().provider,
        ProviderId::Gemini
    );
    let e = s.resolve_account("work", None).unwrap_err().to_string();
    assert!(e.starts_with("ACCOUNT_AMBIGUOUS"), "{e}");
    assert!(e.contains("codex:work") && e.contains("claude:work"), "{e}");
    assert_eq!(
        s.resolve_account("work", Some(ProviderId::Claude))
            .unwrap()
            .provider,
        ProviderId::Claude
    );
    let e = s
        .resolve_account("solo", Some(ProviderId::Codex))
        .unwrap_err()
        .to_string();
    assert!(e.starts_with("ACCOUNT_PROVIDER_MISMATCH"), "{e}");
    let e = s.resolve_account("nobody", None).unwrap_err().to_string();
    assert!(e.starts_with("ACCOUNT_NOT_FOUND"), "{e}");
}
#[test]
fn ordering_and_reordering_use_unique_keys() {
    let mut s = state();
    assert_eq!(s.normalize_order().len(), 3);
    let before: Vec<_> = s.ordered().iter().map(|a| a.key()).collect();
    assert!(s.reorder("claude:work", 2));
    assert_eq!(s.ordered()[2].key(), "claude:work");
    assert_eq!(s.ordered().len(), before.len());
}
#[test]
fn legacy_registries_are_rekeyed_once_per_provider() {
    let mut value = serde_json::json!({"accounts":{
        "work":{"name":"work","provider":"codex"},
        "home":{"name":"home","provider":"claude"},
        "g":{"name":"g","provider":"gemini"}}});
    let mut moved = crate::store::migrate_account_keys(&mut value);
    moved.sort();
    assert_eq!(moved, ["claude:home", "gemini:g"]);
    let keys: Vec<_> = value["accounts"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    assert_eq!(keys, ["claude:home", "gemini:g", "work"]);
    assert!(crate::store::migrate_account_keys(&mut value).is_empty());
}
/// A registry naming a provider this binary does not know (`foo`): the key rule never guesses.
/// A record already keyed `<provider>:<name>` is left exactly as it is; a bare-name key of an
/// unknown provider is not a bare-name provider, so it is re-keyed to `foo:<name>` like every
/// non-Codex record; a record without `provider` or `name` is never touched.
#[test]
fn an_unknown_provider_survives_account_key_migration() {
    let original = serde_json::json!({"accounts":{
        "foo:x":{"name":"x","provider":"foo","home":"/homes/x","extra":{"kept":true}},
        "work":{"name":"work","provider":"codex"},
        "noprovider":{"name":"noprovider"}}});
    let mut value = original.clone();
    assert!(crate::store::migrate_account_keys(&mut value).is_empty());
    assert_eq!(value, original);
    assert_eq!(
        serde_json::to_string(&value).unwrap(),
        serde_json::to_string(&original).unwrap()
    );
    let mut bare = serde_json::json!({"accounts":{"y":{"name":"y","provider":"foo"}}});
    assert_eq!(crate::store::migrate_account_keys(&mut bare), ["foo:y"]);
    assert_eq!(
        bare,
        serde_json::json!({"accounts":{"foo:y":{"name":"y","provider":"foo"}}})
    );
    // A bare key whose prefixed key is taken stays where it is.
    let mut taken = serde_json::json!({"accounts":{
        "y":{"name":"y","provider":"foo","n":1},"foo:y":{"name":"y","provider":"foo","n":2}}});
    let before = taken.clone();
    assert!(crate::store::migrate_account_keys(&mut taken).is_empty());
    assert_eq!(taken, before);
}
