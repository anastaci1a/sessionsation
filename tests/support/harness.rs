//! Setup every integration test crate repeats verbatim: the binary path, a SIGKILL-on-drop
//! daemon handle, the fake-provider install and the daemon start-and-wait loop.
//! Variants (other signals, extra env, other deadlines) stay in the file that needs them.
#![allow(dead_code)]
use serde_json::{Value, json};
use sessionsation::{daemon, paths::Paths};
use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    time::{Duration, Instant},
};

pub fn binary() -> &'static str {
    env!("CARGO_BIN_EXE_sessionsation")
}
pub struct Process(pub Child);
impl Drop for Process {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            unsafe {
                libc::kill(self.0.id() as i32, libc::SIGKILL);
            }
        }
        let _ = self.0.wait();
    }
}
pub fn kill(mut child: Child) {
    unsafe {
        libc::kill(child.id() as i32, libc::SIGKILL);
    }
    child.wait().unwrap();
}
pub fn install(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, body).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    path
}
pub fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}
pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}
pub fn spawn_daemon(paths: &Paths) -> Process {
    Process(
        Command::new(binary())
            .arg("--data-dir")
            .arg(&paths.root)
            .args(["daemon", "serve"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    )
}
pub async fn wait_daemon(paths: &Paths) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while daemon::call(paths, "status", json!({})).await.is_err() {
        assert!(Instant::now() < deadline, "supervisor did not start");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
pub async fn serve(paths: &Paths) -> Process {
    let daemon = spawn_daemon(paths);
    wait_daemon(paths).await;
    daemon
}
/// Asserts a command succeeded, showing only its stderr.
#[track_caller]
pub fn assert_ok(o: &Output) {
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
}
/// The `result` of a successful `api` run, showing only its stderr on failure.
#[track_caller]
pub fn api_result(args: &[&str], out: &Output) -> Value {
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice::<Value>(&out.stdout).unwrap()["result"].clone()
}
