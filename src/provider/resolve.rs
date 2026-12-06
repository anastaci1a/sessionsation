//! The one account-home resolver (contract 1.77.0). A tagged account's adopted home is held
//! as [`ConfigHome`], whose path only this module reads: it becomes a [`Home::Confined`]
//! (reachable through `agent::io` alone), never a root path. Untagged accounts resolve as
//! before.
use super::{ProviderId, antigravity, claude, codex, gemini};
use crate::{
    agent::{self, ConfinedHome, Home, RecordedPath},
    model::Account,
    paths::Paths,
};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// An adopted provider configuration home (`account add --config-dir`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ConfigHome(PathBuf);
impl ConfigHome {
    pub fn adopt(path: PathBuf) -> Self {
        Self(path)
    }
}

/// The adopted home of an untagged account (None: managed home); a tagged one is refused.
pub fn adopted(a: &Account) -> Result<Option<&Path>> {
    if a.run_as.is_some() {
        bail!("TAGGED_HOME_CONFINED: {} is an agent account", a.key());
    }
    Ok(a.config_home.as_ref().map(|c| c.0.as_path()))
}
/// The recorded home of a tagged account, for comparison only (adoption overlap).
pub fn recorded(a: &Account) -> Option<RecordedPath> {
    a_home(a).ok().map(|c| RecordedPath::new(c.0.clone()))
}

pub fn home(paths: &Paths, a: &Account) -> Result<Home> {
    if a.run_as.is_some() {
        let base = recorded(a).context("RUN_AS_UNPREPARED: agent account without a home")?;
        let user = agent::principal(paths)?.1;
        return Ok(Home::Confined(ConfinedHome::new(paths, base, user)));
    }
    Ok(Home::Path(match a.provider {
        ProviderId::Codex => codex::home(paths, &a.name)?,
        ProviderId::Claude => claude::home(paths, &a.name, adopted(a)?)?,
        ProviderId::Gemini => gemini::home(paths, &a.name)?,
        ProviderId::Antigravity => antigravity::home(paths, &a.name)?,
    }))
}

/// A tagged session's own home `agent-home/sessions/<id>` (its `CLAUDE_CONFIG_DIR` or
/// `CODEX_HOME`, where its transcripts live), with the account allowlist bound into it.
pub fn session_home(paths: &Paths, session: &str, account: &Account) -> Result<ConfinedHome> {
    crate::paths::validate_name(session)?;
    let user = agent::principal(paths)?.1;
    let base = user.home.join("sessions").join(session);
    let account_home = &a_home(account)?.0;
    let extra = allowlist(account.provider)
        .iter()
        .map(|n| {
            let kind = agent::sandbox::Kind::of(n);
            let n = n.trim_end_matches('/');
            (account_home.join(n), base.join(n), kind)
        })
        .collect();
    Ok(ConfinedHome::new(paths, RecordedPath::new(base), user).session(session, extra))
}
/// The tagged account `provider:name` from the registry; None when untagged or absent.
pub fn confined_account(
    paths: &Paths,
    provider: ProviderId,
    name: &str,
) -> Result<Option<Account>> {
    if !paths.root.join(crate::layout::REGISTRY_DB).exists() {
        return Ok(None);
    }
    let state = crate::store::load_state_snapshot(paths)?;
    Ok(state
        .account(provider, name)
        .filter(|a| a.run_as.is_some())
        .cloned())
}
/// The tagged account of a catalog session; None when untagged.
pub fn confined_of(paths: &Paths, s: &crate::catalog::Session) -> Result<Option<Account>> {
    confined_account(paths, ProviderId::parse(&s.provider)?, &s.account)
}
fn a_home(a: &Account) -> Result<&ConfigHome> {
    a.run_as
        .as_ref()
        .and(a.config_home.as_ref())
        .context("RUN_AS_UNPREPARED: not an agent account")
}
/// Where a session home keeps a conversation's transcript: `(dir, file-name suffix)`.
pub fn transcript_glob(provider: ProviderId, conversation: &str) -> Option<(&'static str, String)> {
    match provider {
        ProviderId::Claude => Some(("projects", format!("{conversation}.jsonl"))),
        ProviderId::Codex => Some(("sessions", format!("-{conversation}.jsonl"))),
        _ => None,
    }
}
/// The provider's own interactive login (device code / pasted code; no local callback).
pub fn login_args(provider: ProviderId) -> &'static [&'static str] {
    match provider {
        ProviderId::Codex => &["login", "--device-auth"],
        _ => &["auth", "login", "--claudeai"],
    }
}
/// The variable naming the provider's config home.
pub fn home_var(provider: ProviderId) -> &'static str {
    match provider {
        ProviderId::Codex => "CODEX_HOME",
        _ => "CLAUDE_CONFIG_DIR",
    }
}
/// Tagged sessions in this release: Claude terminal sessions (`.claude.json` seed, hooks).
pub fn tagged_sessions(provider: ProviderId) -> bool {
    provider == ProviderId::Claude
}
/// The per-account names a session shares with its account.
pub fn allowlist(provider: ProviderId) -> &'static [&'static str] {
    match provider {
        ProviderId::Codex => &agent::sandbox::CODEX_ALLOWLIST,
        _ => &agent::sandbox::CLAUDE_ALLOWLIST,
    }
}
