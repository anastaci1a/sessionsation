//! The one account-home resolver: where an account's provider configuration lives, and the
//! home a sandboxed session gets of it.
use super::{ProviderId, antigravity, claude, codex, gemini};
use crate::{
    agent::{self, ConfinedHome, RecordedPath},
    model::Account,
    paths::Paths,
};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::Path;

/// An adopted provider configuration home (`account add --config-dir`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ConfigHome(std::path::PathBuf);
impl ConfigHome {
    pub fn adopt(path: std::path::PathBuf) -> Self {
        Self(path)
    }
}

/// The adopted home of an account (None: managed home).
pub fn adopted(a: &Account) -> Option<&Path> {
    a.config_home.as_ref().map(|c| c.0.as_path())
}

/// Where the provider's isolated configuration and credentials live.
pub fn home(paths: &Paths, a: &Account) -> Result<std::path::PathBuf> {
    match a.provider {
        ProviderId::Codex => codex::home(paths, &a.name),
        ProviderId::Claude => claude::home(paths, &a.name, adopted(a)),
        ProviderId::Gemini => gemini::home(paths, &a.name),
        ProviderId::Antigravity => antigravity::home(paths, &a.name),
    }
}

/// A sandboxed session's own home `agent-home/sessions/<id>` (its `CLAUDE_CONFIG_DIR` or
/// `CODEX_HOME`, where its transcripts live), with the account allowlist bound into it.
pub fn session_home(paths: &Paths, session: &str, account: &Account) -> Result<ConfinedHome> {
    crate::paths::validate_name(session)?;
    let user = agent::principal(paths)?.1;
    let base = user.home.join("sessions").join(session);
    let account_home = home(paths, account)?;
    let extra = allowlist(account.provider)
        .iter()
        .map(|n| {
            let kind = agent::sandbox::Kind::of(n);
            let n = n.trim_end_matches('/');
            // The account's `commands/` and `agents/` are links into the shared store: the bind
            // source is the real target (the pin refuses links).
            let source = account_home.join(n);
            let source = crate::alias::canonical(&source).unwrap_or(source);
            (source, base.join(n), kind)
        })
        .collect();
    Ok(ConfinedHome::new(paths, RecordedPath::new(base), user).session(session, extra))
}
/// The account a catalog session runs on.
pub fn account_of(paths: &Paths, s: &crate::catalog::Session) -> Result<Account> {
    let provider = ProviderId::parse(&s.provider)?;
    crate::store::load_state_snapshot(paths)?
        .account(provider, &s.account)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("ACCOUNT_NOT_FOUND"))
}
/// Where a session home keeps a conversation's transcript: `(dir, file-name suffix)`.
pub fn transcript_glob(provider: ProviderId, conversation: &str) -> Option<(&'static str, String)> {
    match provider {
        ProviderId::Claude => Some(("projects", format!("{conversation}.jsonl"))),
        ProviderId::Codex => Some(("sessions", format!("-{conversation}.jsonl"))),
        _ => None,
    }
}
/// Sandboxed sessions in this release: Claude terminal sessions (`.claude.json` seed, hooks).
pub fn sandbox_supported(provider: ProviderId) -> bool {
    provider == ProviderId::Claude
}
/// The per-account names a session shares with its account.
pub fn allowlist(provider: ProviderId) -> &'static [&'static str] {
    match provider {
        ProviderId::Codex => &agent::sandbox::CODEX_ALLOWLIST,
        _ => &agent::sandbox::CLAUDE_ALLOWLIST,
    }
}
