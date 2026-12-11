//! The credentials mirror of a sandboxed Claude session (contract 1.80.0): the session's
//! `.credentials.json` links into a read-only directory bind of root's copy of the account
//! login (allowlisted fields, no refresh token). While a sandboxed session of an account runs,
//! the supervisor renews the token [`RENEW_AHEAD_MS`] early (Claude Code's lock and
//! compare-and-swap, in `oauth`) and keeps every mirror equal to the account file.
use crate::{
    paths::Paths,
    provider::claude::oauth::{self, Client, RENEW_AHEAD_MS},
};
use std::{collections::BTreeSet, path::PathBuf};

/// `<runtime>/agent/spool/<session>/cred`: the mirror directory, beside the hook pipe in root's
/// 0700 session directory.
pub fn dir(paths: &Paths, session: &str) -> PathBuf {
    let spool = paths.runtime.join("agent").join("spool");
    spool.join(session).join("cred")
}

/// The live sandboxed Claude sessions (by their recorded sandbox) and the accounts they run on.
fn live(paths: &Paths) -> Vec<(String, crate::model::Account)> {
    let mut out = vec![];
    for a in super::attested(paths)
        .into_iter()
        .filter(|a| a.kind == "sandbox")
    {
        let Some(id) = a.session else { continue };
        let Ok(session) = crate::catalog::find(paths, &id) else {
            continue;
        };
        if let Ok(account) = crate::provider::resolve::account_of(paths, &session)
            && crate::provider::resolve::sandbox_supported(account.provider)
        {
            out.push((id, account));
        }
    }
    out
}

/// One pass: renew each account that has a live sandboxed session, then bring every mirror
/// up to date. Nothing happens for an account without one (usage reads never renew).
pub async fn tick(paths: &Paths, client: &Client, gid: u32) {
    let live = live(paths);
    let mut renewed = BTreeSet::new();
    for (_, account) in &live {
        let Ok(home) = crate::provider::account_home(paths, account) else {
            continue;
        };
        let key = account.key();
        if !renewed.insert(key.clone()) || !due(&key) {
            continue;
        }
        match oauth::renew_ahead(client, &home, &key, RENEW_AHEAD_MS).await {
            Ok(_) => drop(retry(&key, true)),
            Err(e) => {
                eprintln!(
                    "credentials renewal of {key} (next try in {} s): {e:#}",
                    retry(&key, false)
                );
            }
        }
    }
    for (id, account) in &live {
        // An account with no login has nothing to mirror: not an error to repeat.
        if let Err(e) = sync(paths, id, account, gid)
            && !format!("{e:#}").contains("no Claude login")
        {
            eprintln!("credentials mirror of {id}: {e:#}");
        }
    }
}
/// Renewal retry state per account: (next attempt at, failures). 15 s doubling to 5 min.
static BACKOFF: std::sync::Mutex<std::collections::BTreeMap<String, (i64, u32)>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());
fn due(key: &str) -> bool {
    let all = BACKOFF.lock().unwrap_or_else(|e| e.into_inner());
    all.get(key)
        .is_none_or(|(at, _)| crate::timing::now() >= *at)
}
/// Record an outcome; returns the delay (seconds) until the next try after a failure.
fn retry(key: &str, ok: bool) -> i64 {
    let mut all = BACKOFF.lock().unwrap_or_else(|e| e.into_inner());
    if ok {
        all.remove(key);
        return 0;
    }
    let fails = all.get(key).map_or(0, |(_, n)| *n);
    let delay = (15i64 << fails.min(5)).min(300);
    all.insert(key.to_owned(), (crate::timing::now() + delay, fails + 1));
    delay
}

/// Write the session's mirror from the account's file (false: it already matched).
pub fn sync(
    paths: &Paths,
    session: &str,
    account: &crate::model::Account,
    gid: u32,
) -> anyhow::Result<bool> {
    let home = crate::provider::account_home(paths, account)?;
    oauth::sync_mirror(&home, &dir(paths, session), gid)
}

#[cfg(test)]
mod tests;
