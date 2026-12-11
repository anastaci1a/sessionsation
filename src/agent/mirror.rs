//! The credentials mirror of a sandboxed Claude session (contract 2.0.0). The session's
//! `.credentials.json` links into a read-only directory bind of root's copy of the account login without
//! its refresh token, kept in the session's root-only spool directory: the agent can read
//! the access token, never rotate or write the login. While a sandboxed session of an
//! account runs, the supervisor renews the token [`RENEW_AHEAD_MS`] before it expires
//! (Claude Code's lock and compare-and-swap, in `oauth`) and keeps every mirror equal to the
//! account file, whoever rotated it.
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
        if renewed.insert(account.key())
            && let Err(e) = oauth::renew_ahead(client, &home, &account.key(), RENEW_AHEAD_MS).await
        {
            eprintln!("credentials renewal of {}: {e:#}", account.key());
        }
    }
    for (id, account) in &live {
        if let Err(e) = sync(paths, id, account, gid) {
            eprintln!("credentials mirror of {id}: {e:#}");
        }
    }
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
