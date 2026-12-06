use crate::{
    config::Config,
    model::State,
    paths::{Paths, lock_file},
};
use anyhow::{Context, Result};
use fs2::FileExt;
use rusqlite::{Connection, OpenFlags, params};
use serde_json::Value;
use std::fs::File;

pub struct Store {
    pub(crate) db: Connection,
    root: std::path::PathBuf,
    _lock: File,
}
impl Store {
    /// Only the daemon writes the registry. The lock also protects stale-socket cleanup.
    pub fn open(paths: &Paths) -> Result<Self> {
        let lock = lock_file(&paths.root.join("daemon.lock"))?;
        lock.try_lock_exclusive()
            .context("another supervisor owns this data directory")?;
        crate::paths::private_dir(&paths.root.join(crate::layout::REGISTRY))?;
        let db = Connection::open(paths.root.join(crate::layout::REGISTRY_DB))?;
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;
            CREATE TABLE IF NOT EXISTS schema_version(version INTEGER NOT NULL);
            INSERT INTO schema_version SELECT 1 WHERE NOT EXISTS(SELECT 1 FROM schema_version);
            CREATE TABLE IF NOT EXISTS state(id INTEGER PRIMARY KEY CHECK(id=1), json TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS events(seq INTEGER PRIMARY KEY, at INTEGER NOT NULL, kind TEXT NOT NULL, entity TEXT NOT NULL);")?;
        let version: i64 = db.query_row("SELECT version FROM schema_version", [], |r| r.get(0))?;
        anyhow::ensure!(version == 1, "unsupported registry version {version}");
        crate::usage_history::initialize(&db)?;
        Ok(Self {
            db,
            root: paths.root.clone(),
            _lock: lock,
        })
    }
    /// Load the registry, applying and persisting (once, with one event per
    /// account) the legacy provider migration.
    pub fn load(&self) -> Result<State> {
        let json: Result<String, _> =
            self.db
                .query_row("SELECT json FROM state WHERE id=1", [], |r| r.get(0));
        let mut value: Value = match json {
            Ok(s) => serde_json::from_str(&s)?,
            Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(State::default()),
            Err(e) => return Err(e.into()),
        };
        let migrated = migrate_legacy_codex_provider(&mut value);
        let rekeyed = migrate_account_keys(&mut value);
        let mut state: State = serde_json::from_value(value)?;
        if !migrated.is_empty() || !rekeyed.is_empty() {
            let tx = self.db.unchecked_transaction()?;
            tx.execute(
                "UPDATE state SET json=?1 WHERE id=1",
                [serde_json::to_string(&state)?],
            )?;
            let now = crate::daemon::now();
            for name in &migrated {
                tx.execute(
                    "INSERT INTO events(at,kind,entity) VALUES(?1,?2,?3)",
                    params![now, LEGACY_CODEX_PROVIDER_EVENT, name],
                )?;
            }
            for name in &rekeyed {
                tx.execute(
                    "INSERT INTO events(at,kind,entity) VALUES(?1,?2,?3)",
                    params![now, ACCOUNT_KEY_EVENT, name],
                )?;
            }
            tx.commit()?;
        }
        merge_agent_accounts(&self.root, &mut state)?;
        Ok(state)
    }
    /// Contract 1.77.0: tagged accounts are written to `agent-accounts.json` (first) and never
    /// to `registry.db`, so a release before 1.77 does not know they exist.
    pub fn save(&mut self, state: &State, now: i64, kind: &str, entity: &str) -> Result<()> {
        let mut value = serde_json::to_value(state)?;
        let mut tagged = vec![];
        if let Some(accounts) = value["accounts"].as_object_mut() {
            accounts.retain(|_, a| match a["run_as"].is_null() {
                true => true,
                false => {
                    tagged.push(a.clone());
                    false
                }
            });
        }
        let file = self.root.join(crate::agent::AGENT_ACCOUNTS);
        if !tagged.is_empty() || file.exists() {
            crate::record::store(&file, &tagged)?;
        }
        let tx = self.db.transaction()?;
        tx.execute(
            "INSERT INTO state VALUES(1,?1) ON CONFLICT(id) DO UPDATE SET json=excluded.json",
            [value.to_string()],
        )?;
        tx.execute(
            "INSERT INTO events(at,kind,entity) VALUES(?1,?2,?3)",
            params![now, kind, entity],
        )?;
        tx.commit()?;
        Ok(())
    }
}
/// Read-only snapshot; a legacy registry is migrated in memory only (the
/// supervisor, as the single writer, persists the migration).
pub fn load_state_snapshot(paths: &Paths) -> Result<State> {
    let db = Connection::open_with_flags(
        paths.root.join(crate::layout::REGISTRY_DB),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let json: String = db.query_row("SELECT json FROM state WHERE id=1", [], |r| r.get(0))?;
    let mut value: Value = serde_json::from_str(&json)?;
    migrate_legacy_codex_provider(&mut value);
    migrate_account_keys(&mut value);
    let mut state = serde_json::from_value(value)?;
    merge_agent_accounts(&paths.root, &mut state)?;
    Ok(state)
}
/// Merge the tagged accounts; a name in both registries is refused (never guessed).
fn merge_agent_accounts(root: &std::path::Path, state: &mut State) -> Result<()> {
    let file = root.join(crate::agent::AGENT_ACCOUNTS);
    if !file.exists() {
        return Ok(());
    }
    let tagged: Vec<crate::model::Account> = crate::agent::read_root_json(&file)?;
    for a in tagged {
        anyhow::ensure!(
            a.run_as.is_some() && !state.accounts.contains_key(&a.key()),
            "ACCOUNT_NAME_COLLISION: {} is in both registries",
            a.key()
        );
        state.insert_account(a);
    }
    Ok(())
}

pub const LEGACY_CODEX_PROVIDER_EVENT: &str = "account.provider_migrated_legacy_codex";
/// Registries written before providers existed could enroll only Codex
/// (`account add` always started a Codex device login), so an account record
/// without `provider` is a Codex account. This is the only place that
/// assigns a provider to a legacy record; names are never used to infer it.
/// Returns the migrated account names; idempotent.
pub fn migrate_legacy_codex_provider(state: &mut Value) -> Vec<String> {
    let mut migrated = vec![];
    if let Some(accounts) = state.get_mut("accounts").and_then(Value::as_object_mut) {
        for (name, account) in accounts.iter_mut() {
            if let Some(record) = account.as_object_mut()
                && !record.contains_key("provider")
            {
                record.insert("provider".into(), Value::String("codex".into()));
                migrated.push(name.clone());
            }
        }
    }
    migrated
}
pub fn load_config(paths: &Paths) -> Result<Config> {
    let path = paths.root.join("config.json");
    let mut config: Config = if path.exists() {
        serde_json::from_slice(&std::fs::read(path)?)?
    } else {
        Config::default()
    };
    // Older configurations could expire a reading before the next routine
    // poll. Migrate that interval in memory so existing installs still load.
    if config.stale_seconds < config.idle_poll_seconds.saturating_add(90) {
        config.stale_seconds = config.idle_poll_seconds.saturating_add(90);
    }
    config.validate()?;
    Ok(config)
}
pub fn save_config(paths: &Paths, config: &Config) -> Result<()> {
    config.validate()?;
    crate::record::store_pretty(&paths.root.join("config.json"), config)
}

pub const ACCOUNT_KEY_EVENT: &str = "account.key_migrated_per_provider";
/// Account names are unique per provider (contract 1.30.0): a non-Codex record
/// is keyed `<provider>:<name>` so it can coexist with a Codex account of the
/// same name. Registries written before that keyed every record by bare name.
/// Returns the migrated record names; idempotent.
pub fn migrate_account_keys(state: &mut Value) -> Vec<String> {
    let mut migrated = vec![];
    if let Some(accounts) = state.get_mut("accounts").and_then(Value::as_object_mut) {
        let moves: Vec<(String, String)> = accounts
            .iter()
            .filter_map(|(key, record)| {
                let provider = record.get("provider")?.as_str()?;
                let name = record.get("name")?.as_str()?;
                let want = if crate::provider::ops::holds(provider, |f| f.bare_name) {
                    name.to_owned()
                } else {
                    format!("{provider}:{name}")
                };
                (want != *key).then(|| (key.clone(), want))
            })
            .collect();
        for (old, new) in moves {
            if accounts.contains_key(&new) {
                continue;
            }
            if let Some(record) = accounts.remove(&old) {
                accounts.insert(new.clone(), record);
                migrated.push(new);
            }
        }
    }
    migrated
}
