//! The credentials mirror of a sandboxed Claude session (contract 1.80.0): the session's
//! `.credentials.json` links into a read-only directory bind of root's copy of the account
//! login (allowlisted fields, no refresh token). While a sandboxed session of an account runs,
//! the supervisor renews the token [`RENEW_AHEAD_MS`] early (Claude Code's lock and
//! compare-and-swap, in `oauth`) and keeps every mirror equal to the account file.
use crate::{
    paths::Paths,
    provider::claude::oauth::{self, Client, RENEW_AHEAD_MS},
};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

/// The mirror directory (root's session spool).
pub fn dir(paths: &Paths, session: &str) -> PathBuf {
    crate::agent::spool(paths).join(session).join("cred")
}

/// The live sandboxed Claude sessions (by their recorded sandbox) and the accounts they run on.
fn live(paths: &Paths) -> Vec<(String, crate::model::Account)> {
    let sandboxes = super::attested(paths)
        .into_iter()
        .filter(|a| matches!(a.kind.as_str(), super::SESSION_KIND | "sandbox"));
    sandboxes
        .filter_map(|a| {
            let id = a.session?;
            let session = crate::catalog::find(paths, &id).ok()?;
            let account = crate::provider::resolve::account_of(paths, &session).ok()?;
            crate::provider::resolve::sandbox_supported(account.provider).then_some((id, account))
        })
        .collect()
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
        if !renewed.insert(key.clone()) || backoff(&key, None) > 0 {
            continue;
        }
        match oauth::renew_ahead(client, &home, &key, RENEW_AHEAD_MS).await {
            Ok(_) => _ = backoff(&key, Some(true)),
            Err(e) => eprintln!(
                "credentials renewal of {key} (next try in {} s): {e:#}",
                backoff(&key, Some(false))
            ),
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
/// Per account: (next attempt at, failures); 15 s doubling to 5 min.
static BACKOFF: std::sync::Mutex<std::collections::BTreeMap<String, (i64, u32)>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());
/// `None`: seconds left to wait; `Some(ok)`: record the outcome.
fn backoff(key: &str, outcome: Option<bool>) -> i64 {
    let mut all = BACKOFF.lock().unwrap_or_else(|e| e.into_inner());
    let (at, fails) = all.get(key).copied().unwrap_or_default();
    let now = crate::timing::now();
    match outcome {
        None => (at - now).max(0),
        Some(true) => all.remove(key).map_or(0, |_| 0),
        Some(false) => {
            let delay = (15i64 << fails.min(5)).min(300);
            all.insert(key.to_owned(), (now + delay, fails + 1));
            delay
        }
    }
}

pub fn cfg_dir(paths: &Paths, session: &str) -> PathBuf {
    dir(paths, session).with_file_name("cfg")
}
/// Copy the account allowlist (nothing else) for the agent group before the sandbox starts.
pub fn snapshot_config(
    paths: &Paths,
    session: &str,
    account: &crate::model::Account,
    gid: u32,
) -> anyhow::Result<()> {
    let home = crate::provider::account_home(paths, account)?;
    snapshot(&home, &cfg_dir(paths, session), gid, 16 << 20)
}
fn snapshot(home: &Path, to: &Path, gid: u32, cap: u64) -> anyhow::Result<()> {
    let _ = std::fs::remove_dir_all(to);
    crate::agent::share_dir(to, gid)?;
    let mut share = crate::external::archiving::native::Share { gid, left: cap };
    for name in crate::agent::sandbox::CLAUDE_ALLOWLIST {
        let name = name.trim_end_matches('/');
        if let Ok(src) = crate::alias::canonical(&home.join(name)) {
            crate::external::archiving::native::copy_tree(&src, &to.join(name), Some(&mut share))?;
        }
    }
    Ok(())
}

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
