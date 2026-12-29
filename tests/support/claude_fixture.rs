//! The Claude fake-provider fixture shared by claude, inline_launch and claude_switch: a
//! disposable state root with the fake Claude and Codex binaries and a running daemon. What a
//! file needs differently (its own helpers) stays in that file's `impl Fixture`.
#![allow(dead_code)]
use crate::harness::{Process, api_result, binary, install, serve};
use serde_json::Value;
use sessionsation::paths::Paths;
use std::{
    path::PathBuf,
    process::{Command, Output, Stdio},
};

pub struct Fixture {
    pub _tmp: tempfile::TempDir,
    pub paths: Paths,
    pub project: PathBuf,
    pub _daemon: Process,
}
impl Fixture {
    pub fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(binary());
        c.arg("--data-dir")
            .arg(&self.paths.root)
            .args(args)
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .env_remove("HERDR_ENV")
            .env_remove("CLAUDE_CONFIG_DIR")
            .stdin(Stdio::null());
        c
    }
    pub fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }
    pub fn api(&self, args: &[&str]) -> Value {
        let mut all = vec!["api"];
        all.extend_from_slice(args);
        api_result(args, &self.run(&all))
    }
    pub fn api_error(&self, args: &[&str]) -> String {
        let mut all = vec!["api"];
        all.extend_from_slice(args);
        let out = self.run(&all);
        assert!(!out.status.success(), "{args:?} unexpectedly succeeded");
        String::from_utf8_lossy(&out.stderr).into_owned()
    }
    pub fn claude_sessions(&self) -> Vec<Value> {
        self.api(&["state"])["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| s["provider"] == "claude")
            .cloned()
            .collect()
    }
    pub fn session(&self, id: &str) -> Value {
        self.claude_sessions()
            .into_iter()
            .find(|s| s["id"] == id)
            .unwrap()
    }
    pub fn home(&self, name: &str) -> PathBuf {
        self.paths.root.join("accounts/claude").join(name)
    }
}

pub async fn fixture() -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let claude = install(tmp.path(), "fake-claude", include_str!("fake-claude.sh"));
    let codex = install(tmp.path(), "fake-codex", include_str!("fake-codex.sh"));
    let paths = Paths::new(Some(tmp.path().join("state"))).unwrap();
    let config = sessionsation::config::Config {
        codex_binary: codex.to_str().unwrap().into(),
        claude_binary: claude.to_str().unwrap().into(),
        ..Default::default()
    };
    sessionsation::store::save_config(&paths, &config).unwrap();
    let daemon = serve(&paths).await;
    let project = tmp.path().join("project");
    std::fs::create_dir(&project).unwrap();
    let project = std::fs::canonicalize(project).unwrap();
    Fixture {
        _tmp: tmp,
        paths,
        project,
        _daemon: daemon,
    }
}
