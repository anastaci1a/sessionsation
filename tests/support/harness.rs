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
/// Run `f` holding the lock the fake HERDRs (`support/fake-herdr-*.py`) hold while they change
/// `<herdr>/tui.json`, so a test's write never races a fake call.
pub fn fake_herdr_locked<T>(herdr: &Path, f: impl FnOnce() -> T) -> T {
    use fs2::FileExt;
    let lock = std::fs::File::create(herdr.join("lock")).unwrap();
    lock.lock_exclusive().unwrap();
    f()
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
/// The kernel start time of live process `pid` (`/proc/<pid>/stat` field 22).
pub fn proc_start(pid: u32) -> u64 {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    stat.rsplit_once(") ")
        .unwrap()
        .1
        .split_whitespace()
        .nth(19)
        .unwrap()
        .parse()
        .unwrap()
}
/// Runs `cmd` with `body` on stdin and all three streams piped; returns its output.
pub fn pipe(cmd: &mut Command, body: &Value) -> Output {
    use std::io::Write;
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(body.to_string().as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}
/// The `result` of a send that must have been accepted.
#[track_caller]
pub fn accepted(out: &Output) -> Value {
    assert_ok(out);
    serde_json::from_slice::<Value>(&out.stdout).unwrap()["result"].clone()
}
/// The stderr of a send that must have been refused.
#[track_caller]
pub fn refused(body: &Value, out: &Output) -> String {
    assert!(!out.status.success(), "unexpectedly accepted {body}");
    String::from_utf8_lossy(&out.stderr).into_owned()
}
