//! Cross-release pins through the real binary (step T0 of the consolidation programme): every
//! argv a previous release writes, spawns or types (`<worker> <id>`, `launch-run`,
//! `resume-run`, `handoff-worker --job`, …) is accepted by today's binary, and what that
//! binary prints for a missing record, an unreadable record and a record left by a previous
//! release is pinned: exit code, stdout and the full stderr envelope as `main.rs` prints it.
//! Every run uses a disposable data root; nothing here starts a provider, a supervisor or a
//! HERDR pane (each case ends at the record read, before any of them).
//!
//! The transcript is `tests/fixtures/journal-kinds/cli.txt`, recorded with
//! `SESSIONSATION_GOLDEN_RECORD=1 cargo test --test cross_release` (never under CI). Only the
//! data root (`<root>`) is masked; every other byte is compared.
#![allow(
    clippy::disallowed_methods,
    reason = "integration tests are exempt from owned roles (src/guard.rs)"
)]
use sessionsation::paths::Paths;
use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

const ID: &str = "0f0f0f0f-0000-4000-8000-0000000000a1";
const GEN: &str = "g-0123456789abcdef";
const CORRUPT: &[u8] = b"{\"schema_version\":1,";

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/journal-kinds")
        .join(name)
}
fn recording() -> bool {
    let record = std::env::var_os("SESSIONSATION_GOLDEN_RECORD").is_some_and(|v| v == "1");
    assert!(
        !(record && std::env::var_os("CI").is_some()),
        "SESSIONSATION_GOLDEN_RECORD is set under CI: goldens are recorded by hand only"
    );
    record
}

struct Root {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    runtime: PathBuf,
}
impl Root {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = Paths::new(Some(tmp.path().join("state"))).unwrap().root;
        let runtime = tmp.path().join("runtime");
        std::fs::create_dir_all(&runtime).unwrap();
        Self {
            _tmp: tmp,
            root,
            runtime,
        }
    }
    fn put(&self, rel: &str, bytes: &[u8]) -> PathBuf {
        let path = self.root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, bytes).unwrap();
        path
    }
    /// One run of the binary with `--data-dir <root>`: exit code, stdout, stderr.
    fn run(&self, args: &[&str]) -> (i32, String, String) {
        let mut child = Command::new(env!("CARGO_BIN_EXE_sessionsation"))
            .arg("--data-dir")
            .arg(&self.root)
            .args(args)
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .env_remove("HERDR_ENV")
            .env_remove("HERDR_PANE_ID")
            .env_remove("SESSIONSATION_HERDR_SESSION")
            .env_remove("SESSIONSATION_SESSION_ID")
            .env_remove("SESSIONSATION_HOME")
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // Every case ends at a record read; a hang is a failure, not a wait.
        let deadline = Instant::now() + Duration::from_secs(60);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("{args:?} did not exit within 60 s");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let out = child.wait_with_output().unwrap();
        let mask = |b: &[u8]| {
            restamped(
                &String::from_utf8_lossy(b).replace(&self.root.display().to_string(), "<root>"),
            )
        };
        (
            out.status.code().unwrap_or(-1),
            mask(&out.stdout),
            mask(&out.stderr),
        )
    }
}

/// `"updated_at":<now>` for a stamp the run itself wrote (a reconciling status settles an old
/// receipt and stamps it); the pinned stamps of the fixtures (`1700000…`) stay as they are.
fn restamped(text: &str) -> String {
    let key = "\"updated_at\":";
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find(key) {
        let (head, tail) = rest.split_at(at + key.len());
        out.push_str(head);
        let digits = tail.bytes().take_while(u8::is_ascii_digit).count();
        let value = &tail[..digits];
        out.push_str(if value.len() == 10 && !value.starts_with("1700000") {
            "<now>"
        } else {
            value
        });
        rest = &tail[digits..];
    }
    out.push_str(rest);
    out
}

/// The transcript of one case: its title, the argv and what the binary printed.
fn case(out: &mut String, title: &str, root: &Root, args: &[&str]) -> (i32, String, String) {
    use std::fmt::Write;
    let (code, stdout, stderr) = root.run(args);
    let _ = write!(
        out,
        "### {title}\n$ sessionsation --data-dir <root> {}\nexit {code}\n--- stdout\n{stdout}--- stderr\n{stderr}\n",
        args.join(" ")
    );
    (code, stdout, stderr)
}

/// Every hidden worker and runner, given the id of a record that does not exist.
fn missing_records(out: &mut String) {
    let workers = [
        "account-delete-worker",
        "conversation-worker",
        "claude-switch-worker",
        "root-rekey-worker",
        "launch-worker",
        "launch-run",
        "resume-worker",
        "space-move-worker",
        "resume-run",
        "message-recovery-worker",
        "message-recovery-run",
        "claude-delivery-worker",
        "claude-host-worker",
        "claude-peer-worker",
        "claude-idle-worker",
        "claude-terminal-worker",
        "gemini-terminal-worker",
        "antigravity-terminal-worker",
        "model-change-worker",
    ];
    for worker in workers {
        let root = Root::new();
        let (code, _, stderr) = case(out, "missing record", &root, &[worker, ID]);
        // Never an argument-parse refusal: today's binary accepts the argv.
        assert_ne!(code, 2, "{worker}: {stderr}");
        assert!(!stderr.contains("INVALID_ARGUMENT"), "{worker}: {stderr}");
    }
    let root = Root::new();
    let (code, _, stderr) = case(
        out,
        "missing record",
        &root,
        &["handoff-worker", "--job", ID],
    );
    assert_ne!(code, 2, "handoff-worker: {stderr}");
    // The same with the kind's directory present (a root where the kind has run before).
    for (worker, dir) in [
        ("account-delete-worker", "operations/account-deletions"),
        ("conversation-worker", "operations/conversation-operations"),
        ("claude-switch-worker", "operations/claude-switches"),
        ("root-rekey-worker", "operations/root-migrations"),
        ("launch-worker", "operations/launches"),
        ("launch-run", "operations/launches"),
        ("resume-worker", "operations/resumptions"),
        ("space-move-worker", "operations/space-moves"),
        ("resume-run", "operations/resumptions"),
        ("message-recovery-worker", "operations/message-recoveries"),
        ("message-recovery-run", "operations/message-recoveries"),
        ("claude-delivery-worker", "messaging/claude-deliveries"),
        ("claude-host-worker", "sessions/hosted"),
        ("claude-peer-worker", "messaging/claude-steer"),
        ("claude-idle-worker", "operations/claude-idle-notify"),
        ("claude-terminal-worker", "messaging/claude-steer"),
        ("gemini-terminal-worker", "messaging/claude-steer"),
        ("antigravity-terminal-worker", "messaging/claude-steer"),
        ("model-change-worker", "operations/model-changes"),
    ] {
        let root = Root::new();
        std::fs::create_dir_all(root.root.join(dir)).unwrap();
        case(
            out,
            &format!("missing record, {dir} present"),
            &root,
            &[worker, ID],
        );
    }
    let root = Root::new();
    std::fs::create_dir_all(root.root.join("operations/handoff-jobs")).unwrap();
    case(
        out,
        "missing record, operations/handoff-jobs present",
        &root,
        &["handoff-worker", "--job", ID],
    );
    let root = Root::new();
    for args in [
        &["api", "launch", "status", "--request-id", ID][..],
        &["api", "resume-launch", "status", "--request-id", ID],
        &["api", "session", "launch-status", "--request-id", ID],
        &["api", "recover", ID],
        &[
            "api",
            "abandon-operation",
            "--operation",
            ID,
            "--confirm",
            ID,
        ],
        &["api", "recovery-reconcile", ID],
    ] {
        case(out, "missing record", &root, args);
    }
}

/// One unreadable record per kind, read through its worker and its `api` readers.
fn corrupt_records(out: &mut String) {
    let kinds: [(&str, &str, &[&[&str]]); 11] = [
        (
            "launches",
            "operations/launches",
            &[
                &["launch-worker", ID],
                &["launch-run", ID],
                &["api", "launch", "status", "--request-id", ID],
                &["api", "launch", "list"],
                &[
                    "api",
                    "abandon-operation",
                    "--operation",
                    ID,
                    "--confirm",
                    ID,
                ],
            ],
        ),
        (
            "resumptions",
            "operations/resumptions",
            &[
                &["resume-worker", ID],
                &["resume-run", ID],
                &["api", "resume-launch", "status", "--request-id", ID],
                &["api", "resume-launch", "list"],
            ],
        ),
        (
            "claude-switches",
            "operations/claude-switches",
            &[
                &["claude-switch-worker", ID],
                &["api", "recover", ID],
                &[
                    "api",
                    "abandon-operation",
                    "--operation",
                    ID,
                    "--confirm",
                    ID,
                ],
            ],
        ),
        (
            "session-launches",
            "operations/session-launches",
            &[&["api", "session", "launch-status", "--request-id", ID]],
        ),
        ("root-migrations (run)", "operations/root-migrations", &[]),
        (
            "claude-steer",
            "messaging/claude-steer",
            &[
                &["claude-peer-worker", ID],
                &["claude-terminal-worker", ID],
                &["gemini-terminal-worker", ID],
                &["antigravity-terminal-worker", ID],
                &["api", "receipt", ID],
            ],
        ),
        (
            "claude-deliveries",
            "messaging/claude-deliveries",
            &[&["claude-delivery-worker", ID], &["api", "receipt", ID]],
        ),
        (
            "message-recoveries",
            "operations/message-recoveries",
            &[
                &["message-recovery-worker", ID],
                &["message-recovery-run", ID],
                &["api", "recovery-reconcile", ID],
            ],
        ),
        (
            "auto-recoveries",
            "operations/auto-recoveries",
            &[
                &["api", "recover", ID],
                &[
                    "api",
                    "abandon-operation",
                    "--operation",
                    ID,
                    "--confirm",
                    ID,
                ],
            ],
        ),
        (
            "account-renames",
            "operations/account-renames",
            &[&[
                "api",
                "abandon-operation",
                "--operation",
                ID,
                "--confirm",
                ID,
            ]],
        ),
        (
            "account-reset-credits",
            "operations/account-reset-credits",
            &[],
        ),
    ];
    for (kind, dir, runs) in kinds {
        for args in runs.iter().copied().chain([&["api", "operations"][..]]) {
            let root = Root::new();
            root.put(&format!("{dir}/{ID}.json"), CORRUPT);
            case(out, &format!("unreadable {kind} record"), &root, args);
        }
    }
    // A root re-key session record (`session-<id>.json`, read by `root-rekey-worker`).
    let root = Root::new();
    root.put(
        &format!("operations/root-migrations/session-{ID}.json"),
        CORRUPT,
    );
    case(
        out,
        "unreadable root re-key session record",
        &root,
        &["root-rekey-worker", ID],
    );
}

/// Mixed-version handshakes, launch and resume separately: the receipt a previous release
/// wrote (the pinned writer bytes) read by today's runner, status and listing.
fn previous_release_receipts(out: &mut String) {
    for (kind, dir, runner, status) in [
        (
            "launches",
            "operations/launches",
            "launch-run",
            &["api", "launch", "status", "--request-id", ID][..],
        ),
        (
            "resumptions",
            "operations/resumptions",
            "resume-run",
            &["api", "resume-launch", "status", "--request-id", ID],
        ),
    ] {
        let old = std::fs::read(fixture(&format!("{kind}.json"))).unwrap();
        let root = Root::new();
        let file = root.put(&format!("{dir}/{ID}.json"), &old);
        // Phase `dispatching` in another pane: refused before any provider starts.
        let (code, _, _) = case(
            out,
            &format!("previous release {kind} receipt, runner"),
            &root,
            &[runner, ID],
        );
        assert_eq!(code, 1);
        assert_eq!(std::fs::read(&file).unwrap(), old, "{kind}: rewritten");
        case(
            out,
            &format!("previous release {kind} receipt, status"),
            &root,
            status,
        );
    }
}

/// Two workers on one record: the second, started while the first holds the worker lock.
fn busy_workers(out: &mut String) {
    use fs2::FileExt;
    for (worker, lock) in [
        ("resume-worker", "operations/resumptions"),
        ("message-recovery-worker", "operations/message-recoveries"),
        ("claude-delivery-worker", "messaging/claude-deliveries"),
        ("claude-peer-worker", "messaging/claude-steer"),
        ("claude-terminal-worker", "messaging/claude-steer"),
        ("account-delete-worker", "operations/account-deletions"),
    ] {
        let root = Root::new();
        let held = root.put(&format!("{lock}/{ID}.worker.lock"), b"");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&held)
            .unwrap();
        file.lock_exclusive().unwrap();
        case(
            out,
            "worker lock held by another worker",
            &root,
            &[worker, ID],
        );
        drop(file);
    }
    let root = Root::new();
    let held = root.put(&format!("operations/handoff-jobs/{ID}.worker-lock"), b"");
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&held)
        .unwrap();
    file.lock_exclusive().unwrap();
    case(
        out,
        "worker lock held by another worker",
        &root,
        &["handoff-worker", "--job", ID],
    );
}

#[test]
fn previous_release_argv_and_records_through_the_binary() {
    let mut out = String::new();
    missing_records(&mut out);
    corrupt_records(&mut out);
    previous_release_receipts(&mut out);
    busy_workers(&mut out);
    // Typed and persisted forms that carry more than an id.
    let root = Root::new();
    case(
        &mut out,
        "pane-typed resume of a missing session",
        &root,
        &["resume", ID, "--expected-generation", GEN],
    );
    case(
        &mut out,
        "pane-typed resume with permissions and unfinished consent (root re-key)",
        &root,
        &[
            "--permissions",
            "yolo",
            "resume",
            ID,
            "--expected-generation",
            GEN,
            "--confirm-unfinished",
        ],
    );
    case(
        &mut out,
        "pane-typed claude-attach of a missing session",
        &root,
        &["claude-attach", ID, "--expected-generation", GEN],
    );
    let path = fixture("cli.txt");
    if recording() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &out).unwrap();
        return;
    }
    let expected =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    if expected != out {
        let at = expected
            .lines()
            .zip(out.lines())
            .position(|(a, b)| a != b)
            .unwrap_or(expected.lines().count().min(out.lines().count()));
        panic!(
            "{} changed at line {}:\n--- pinned\n{}\n--- now\n{}",
            path.display(),
            at + 1,
            expected
                .lines()
                .skip(at.saturating_sub(3))
                .take(8)
                .collect::<Vec<_>>()
                .join("\n"),
            out.lines()
                .skip(at.saturating_sub(3))
                .take(8)
                .collect::<Vec<_>>()
                .join("\n")
        );
    }
}
