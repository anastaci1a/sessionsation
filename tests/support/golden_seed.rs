//! Fixture root the two provider goldens (`cli_golden`, `provider_ops_golden`) share: the
//! four fake providers behind a started daemon, one seeded conversation per provider, and
//! the explicit `SESSIONSATION_GOLDEN_RECORD` switch (also used by `cross_release`). What each
//! file does with the fixture (running the CLI, normalizing, comparing) stays in the file.
//! Needs `mod harness` at the including crate root.
#![allow(dead_code)]
use crate::harness::{Process, install, serve};
use serde_json::json;
use sessionsation::paths::Paths;
use std::path::PathBuf;

pub const IDS: [&str; 4] = [
    "0a0a0a0a-0000-4000-8000-00000000c0de",
    "0b0b0b0b-0000-4000-8000-0000000c1a0d",
    "0c0c0c0c-0000-4000-8000-00000000003e",
    "0d0d0d0d-0000-4000-8000-000000000a9e",
];

pub struct Fixture {
    pub tmp: tempfile::TempDir,
    pub paths: Paths,
    pub project: PathBuf,
    pub _daemon: Process,
}

impl Fixture {
    pub fn home(&self, provider: &str) -> PathBuf {
        self.paths.root.join("accounts").join(provider).join("g")
    }
}

pub async fn fixture() -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let codex = install(tmp.path(), "fake-codex", include_str!("fake-codex.sh"));
    let claude = install(tmp.path(), "fake-claude", include_str!("fake-claude.sh"));
    let gemini = install(tmp.path(), "gemini.js", include_str!("fake-gemini.sh"));
    let agy = install(tmp.path(), "agy", include_str!("fake-agy.sh"));
    let paths = Paths::new(Some(tmp.path().join("state"))).unwrap();
    let config = sessionsation::config::Config {
        codex_binary: codex.to_str().unwrap().into(),
        claude_binary: claude.to_str().unwrap().into(),
        gemini_binary: gemini.to_str().unwrap().into(),
        antigravity_binary: agy.to_str().unwrap().into(),
        ..Default::default()
    };
    sessionsation::store::save_config(&paths, &config).unwrap();
    let daemon = serve(&paths).await;
    let project = tmp.path().join("project");
    std::fs::create_dir(&project).unwrap();
    let project = std::fs::canonicalize(project).unwrap();
    Fixture {
        tmp,
        paths,
        project,
        _daemon: daemon,
    }
}

/// One stopped conversation per provider, in each provider's own on-disk format.
pub fn seed(f: &Fixture) {
    let cwd = &f.project;
    // Codex rollout.
    let p = f
        .home("codex")
        .join(format!("sessions/2026/10/09/rollout-{}.jsonl", IDS[0]));
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(
        &p,
        format!(
            "{}\n{}\n",
            json!({"type":"session_meta","payload":{"id":IDS[0],"cwd":cwd,"source":"cli"}}),
            json!({"type":"event_msg","payload":{"type":"task_complete"}})
        ),
    )
    .unwrap();
    // Claude transcript.
    let dir = f
        .home("claude")
        .join("projects")
        .join(cwd.to_string_lossy().replace('/', "-"));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(format!("{}.jsonl", IDS[1])),
        format!(
            "{}\n",
            json!({"type":"user","sessionId":IDS[1],"cwd":cwd,"timestamp":"2026-01-01T00:00:00.000Z","message":{"content":"x"}})
        ),
    )
    .unwrap();
    // Gemini chat.
    let slug = cwd
        .to_string_lossy()
        .trim_start_matches('/')
        .replace('/', "-");
    let home = f.home("gemini");
    let dir = home.join(".gemini/tmp").join(&slug).join("chats");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(format!("session-2026-01-01T00-00-{}.jsonl", &IDS[2][..8])),
        format!(
            "{}\n{}\n",
            json!({"sessionId":IDS[2],"projectHash":"fixture","startTime":"2026-01-01T00:00:00.000Z","lastUpdated":"2026-01-01T00:00:00.000Z"}),
            json!({"type":"user","content":"x"})
        ),
    )
    .unwrap();
    std::fs::write(
        home.join(".gemini/projects.json"),
        json!({"projects":{cwd.to_string_lossy():slug}}).to_string(),
    )
    .unwrap();
    // Antigravity index row + conversation database.
    let state = f.home("antigravity").join(".gemini/antigravity-cli");
    std::fs::create_dir_all(state.join("conversations")).unwrap();
    let db = rusqlite::Connection::open(state.join("conversation_summaries.db")).unwrap();
    db.execute_batch("CREATE TABLE conversation_summaries (conversation_id text, title text NOT NULL DEFAULT '', step_count integer NOT NULL DEFAULT 0, last_modified_time datetime NOT NULL, workspace_uris text NOT NULL, PRIMARY KEY (conversation_id));").unwrap();
    db.execute(
        "INSERT INTO conversation_summaries (conversation_id, step_count, last_modified_time, workspace_uris) VALUES (?1, 3, '2026-01-01 00:00:00+00:00', ?2)",
        rusqlite::params![IDS[3], format!("[\"file://{}\"]", cwd.display())],
    )
    .unwrap();
    drop(db);
    std::fs::write(
        state.join("conversations").join(format!("{}.db", IDS[3])),
        "x",
    )
    .unwrap();
}

/// Recording is explicit: `SESSIONSATION_GOLDEN_RECORD=1`, and never under CI.
pub fn recording() -> bool {
    let record = std::env::var_os("SESSIONSATION_GOLDEN_RECORD").is_some_and(|v| v == "1");
    assert!(
        !(record && std::env::var_os("CI").is_some()),
        "SESSIONSATION_GOLDEN_RECORD is set under CI: goldens are recorded by hand only"
    );
    record
}
