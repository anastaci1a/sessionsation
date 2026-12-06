//! Contract 1.77.0 agent custody with stand-in tools: `setpriv`, `bwrap`, `ip` and
//! `iptables` are scripts that log their argv and run the command after `--`, so these
//! tests run as any user. The real sandbox, seccomp and namespaces are `host_gated_*`
//! (ignored; the coordinator runs them on the host after the host steps).
use serde_json::json;
use sessionsation::{
    agent::{self, Home},
    model::Account,
    paths::Paths,
    provider::{ProviderId, resolve},
    store::Store,
};
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
};

const AGENT_UID: u32 = 1500;

struct Fixture {
    _serial: std::sync::MutexGuard<'static, ()>,
    _dir: tempfile::TempDir,
    paths: Paths,
    home: PathBuf,
    tools: PathBuf,
}
fn script(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}
/// A data root with `agent.json`, an agent home and stand-in tools. The stand-ins log
/// their argv (one line, NUL-free) to `<tools>/<name>.log` and exec what follows `--`.
/// The stand-ins are named by process-wide variables, so fixtures run one at a time.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
fn fixture() -> Fixture {
    let serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(Some(dir.path().join("root"))).unwrap();
    let home = dir.path().join("agent-home");
    fs::create_dir(&home).unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    let tools = dir.path().join("tools");
    fs::create_dir(&tools).unwrap();
    for tool in ["setpriv", "bwrap", "ip", "iptables", "ip6tables", "docker"] {
        script(
            &tools.join(tool),
            &format!(
                "echo \"$$ $*\" >> {log}\ntest -f {fail} && exit 7\nwhile [ $# -gt 0 ] && [ \"$1\" != -- ]; do shift; done\n[ $# -gt 0 ] && shift && exec \"$@\"\nexit 0",
                log = tools.join(format!("{tool}.log")).display(),
                fail = tools.join(format!("{tool}.fail")).display(),
            ),
        );
    }
    let table = json!({"agent_user":"agent","uid":AGENT_UID,"gid":100,"home":home,"netns":{}});
    fs::write(paths.root.join("agent.json"), table.to_string()).unwrap();
    fs::set_permissions(
        paths.root.join("agent.json"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    // The checks want an agent-owned home; as root the fixture hands it to the agent uid,
    // otherwise the table names the running uid.
    if unsafe { libc::geteuid() } == 0 {
        std::os::unix::fs::chown(&home, Some(AGENT_UID), Some(100)).unwrap();
    } else {
        let uid = unsafe { libc::geteuid() };
        let table =
            json!({"agent_user":"agent","uid":1000.max(uid),"gid":100,"home":home,"netns":{}});
        fs::write(paths.root.join("agent.json"), table.to_string()).unwrap();
    }
    unsafe {
        std::env::set_var("SESSIONSATION_AGENT_TOOLS", &tools);
        std::env::set_var(
            "SESSIONSATION_AGENT_EXE",
            env!("CARGO_BIN_EXE_sessionsation"),
        );
    }
    // The stand-in bwrap answers --info-fd with its own pid and waits on --block-fd.
    script(
        &tools.join("bwrap"),
        &format!(
            "echo \"$$ $*\" >> {log}\nwhile [ $# -gt 0 ] && [ \"$1\" != -- ]; do\n case \"$1\" in --info-fd) eval \"printf '{{\\\"child-pid\\\": %s}}' $$ >&$2\";; --block-fd) eval \"head -c1 <&$2 >/dev/null\";; esac; shift\ndone\nshift\nexec \"$@\"",
            log = tools.join("bwrap.log").display()
        ),
    );
    Fixture {
        _serial: serial,
        _dir: dir,
        paths,
        home,
        tools,
    }
}
fn as_root() -> bool {
    unsafe { libc::geteuid() == 0 }
}
fn tagged(name: &str, home: &Path) -> Account {
    let mut a = Account::with_provider(ProviderId::Claude, name.into(), String::new());
    a.config_home = Some(resolve::ConfigHome::adopt(home.join("claude").join(name)));
    a.run_as = Some("agent".into());
    a
}
fn confined(f: &Fixture, rel: &str) -> agent::ConfinedHome {
    let mut a = tagged("agent-1", &f.home);
    a.config_home = Some(resolve::ConfigHome::adopt(f.home.join(rel)));
    match resolve::home(&f.paths, &a).unwrap() {
        Home::Confined(c) => {
            assert_eq!(
                c.recorded_path().display(),
                f.home.join(rel).display().to_string()
            );
            c
        }
        Home::Path(p) => panic!("tagged account resolved to a root path {p:?}"),
    }
}

// ------------------------------------------------------------ 57: resolvers and the type

#[test]
fn tagged_accounts_resolve_confined_and_never_to_a_root_path() {
    if !as_root() {
        return;
    }
    let f = fixture();
    let a = tagged("agent-1", &f.home);
    let home = resolve::home(&f.paths, &a).unwrap();
    assert!(home.confined().is_some());
    let refused = home.path().unwrap_err().to_string();
    assert!(refused.starts_with("TAGGED_HOME_CONFINED"), "{refused}");
    let refused = sessionsation::provider::account_home(&f.paths, &a).unwrap_err();
    assert!(refused.to_string().starts_with("TAGGED_HOME_CONFINED"));
    assert!(resolve::adopted(&a).is_err());
    let plain = Account::with_provider(ProviderId::Claude, "work".into(), String::new());
    assert!(matches!(
        resolve::home(&f.paths, &plain).unwrap(),
        Home::Path(_)
    ));
    assert!(
        resolve::recorded(&a)
            .unwrap()
            .overlaps(&f.home.join("claude"))
    );
}

#[test]
fn absent_table_is_inert_and_a_tagged_account_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(Some(dir.path().join("root"))).unwrap();
    assert!(agent::table(&paths).unwrap().is_none());
    let a = tagged("agent-1", dir.path());
    let refused = resolve::home(&paths, &a).unwrap_err().to_string();
    assert!(refused.starts_with("RUN_AS_UNPREPARED"), "{refused}");
}

// ------------------------------------------------- 67: api state lists, never reads

#[test]
fn status_lists_tagged_accounts_apart_with_no_file_derived_field() {
    if !as_root() {
        return;
    }
    let f = fixture();
    let mut store = Store::open(&f.paths).unwrap();
    let mut state = store.load().unwrap();
    state.insert_account(tagged("agent-1", &f.home));
    state.insert_account(Account::with_provider(
        ProviderId::Claude,
        "work".into(),
        String::new(),
    ));
    store.save(&state, 1, "test", "").unwrap();
    let config = sessionsation::store::load_config(&f.paths).unwrap();
    let status = sessionsation::daemon::status(&f.paths, &state, &config, "x");
    let names: Vec<_> = status["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["name"].clone())
        .collect();
    assert_eq!(names, vec![json!("work")]);
    let row = &status["confined_accounts"][0];
    assert_eq!(row["confined"], true);
    assert_eq!(row["id"], "claude:agent-1");
    for field in ["config_home", "usage", "home", "bypass_warning", "plan"] {
        assert!(row.get(field).is_none(), "{field} leaked: {row}");
    }
    let enrolled = sessionsation::provider::claude::enrolled(&f.paths).unwrap();
    assert_eq!(
        enrolled.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
        ["work"]
    );
}

// ---------------------------------------------------------------- 64: agent_io

#[test]
fn agent_io_runs_each_op_as_the_agent_after_recording_its_pid() {
    if !as_root() {
        return;
    }
    let f = fixture();
    let base = f.home.join("claude").join("agent-1");
    fs::create_dir_all(&base).unwrap();
    // The stand-in setpriv proves the record precedes the privilege drop: its own pid
    // (kept across exec) must already be in attest.json.
    script(
        &f.tools.join("setpriv"),
        &format!(
            "echo \"$*\" >> {log}\ngrep -q \"\\\"pid\\\":$$,\" {attest} && echo ok >> {seen}\nwhile [ \"$1\" != -- ]; do shift; done\nshift\nexec \"$@\"",
            log = f.tools.join("setpriv.log").display(),
            attest = f.paths.root.join("agent/attest.json").display(),
            seen = f.tools.join("recorded").display(),
        ),
    );
    let home = confined(&f, "claude/agent-1");
    fs::write(base.join("settings.json"), b"{\"a\":1}").unwrap();
    assert_eq!(home.read("settings.json", 1024).unwrap(), b"{\"a\":1}");
    let mut names = home.list("").unwrap();
    names.sort();
    assert_eq!(names, ["settings.json"]);
    assert_eq!(home.stat("settings.json").unwrap()["type"], "file");
    home.write("new.json", b"x").unwrap();
    assert_eq!(fs::read(base.join("new.json")).unwrap(), b"x");
    home.truncate("new.json").unwrap();
    assert_eq!(fs::read(base.join("new.json")).unwrap(), b"");
    home.unlink("new.json").unwrap();
    assert!(!base.join("new.json").exists());
    home.ensure(&["projects/", ".credentials.json"]).unwrap();
    assert!(base.join("projects").is_dir() && base.join(".credentials.json").is_file());
    let log = fs::read_to_string(f.tools.join("setpriv.log")).unwrap();
    let first = log.lines().next().unwrap();
    assert!(
        first.starts_with(&format!(
            "--reuid={AGENT_UID} --regid=100 --clear-groups --no-new-privs --inh-caps=-all --bounding-set=-all -- "
        )),
        "{first}"
    );
    assert!(first.ends_with(&format!(
        "agent-io read {}/settings.json 1024",
        base.display()
    )));
    assert_eq!(
        fs::read_to_string(f.tools.join("recorded"))
            .unwrap()
            .lines()
            .count(),
        log.lines().count()
    );
    assert!(
        agent::attested(&f.paths).is_empty(),
        "records are removed after exit"
    );
}

#[test]
fn agent_io_bounds_fifos_devices_symlinks_and_oversize_reads() {
    if !as_root() {
        return;
    }
    let f = fixture();
    let base = f.home.join("h");
    fs::create_dir_all(&base).unwrap();
    let home = confined(&f, "h");
    let fifo = std::ffi::CString::new(base.join("settings.json").to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    // A writer holds the FIFO open, so the agent's read blocks until the deadline.
    let _writer = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(base.join("settings.json"))
        .unwrap();
    let started = std::time::Instant::now();
    let refused = home.read("settings.json", 1024).unwrap_err().to_string();
    assert!(refused.starts_with("AGENT_IO_TIMEOUT"), "{refused}");
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    symlink("/dev/zero", base.join("zero")).unwrap();
    assert!(
        home.read("zero", 1024).is_err(),
        "a symlink is never followed"
    );
    fs::write(base.join("big"), vec![b'x'; 4096]).unwrap();
    let refused = home.read("big", 1024).unwrap_err().to_string();
    assert!(refused.starts_with("AGENT_IO_CAP"), "{refused}");
    assert!(home.read("../x", 10).is_err());
    assert!(agent::attested(&f.paths).is_empty());
}

#[test]
fn agent_io_connect_refuses_a_socket_not_served_from_the_sessions_sandbox() {
    if !as_root() {
        return;
    }
    let f = fixture();
    let a = tagged("agent-1", &f.home);
    fs::create_dir_all(f.home.join("claude/agent-1")).unwrap();
    let session = f.home.join("sessions/s1");
    fs::create_dir_all(&session).unwrap();
    // A root listener stands in for a socket some other process planted.
    let _listener = std::os::unix::net::UnixListener::bind(session.join("control.sock")).unwrap();
    let home = resolve::session_home(&f.paths, "s1", &a).unwrap();
    let refused = home.connect("control.sock").unwrap_err().to_string();
    assert!(refused.starts_with("AGENT_IO_PEER"), "{refused}");
}

#[test]
fn agent_io_sandbox_sees_only_the_session_view_without_network() {
    if !as_root() {
        return;
    }
    let f = fixture();
    let a = tagged("agent-1", &f.home);
    fs::create_dir_all(f.home.join("sessions/s1")).unwrap();
    fs::create_dir_all(f.home.join("sessions/s2")).unwrap();
    let home = resolve::session_home(&f.paths, "s1", &a).unwrap();
    assert!(home.list("").unwrap().is_empty());
    let log = fs::read_to_string(f.tools.join("bwrap.log")).unwrap();
    let s1 = f.home.join("sessions/s1").display().to_string();
    assert!(log.contains(&format!("--bind-try {s1} {s1}")), "{log}");
    assert!(log.contains(&format!(
        "--bind-try {} {s1}/settings.json",
        f.home.join("claude/agent-1/settings.json").display()
    )));
    assert!(
        !log.contains("sessions/s2"),
        "another session is never bound"
    );
    assert!(
        !log.contains(&f.paths.root.display().to_string()),
        "the data root is never bound"
    );
    for flag in [
        "--unshare-net",
        "--unshare-pid",
        "--die-with-parent",
        "--clearenv",
        "--seccomp",
        "--info-fd",
        "--block-fd",
    ] {
        assert!(log.contains(flag), "{flag}: {log}");
    }
    let rec = agent::attested(&f.paths);
    assert!(rec.is_empty() || rec.iter().all(|r| r.kind == "agent_io"));
}

// ------------------------------------------------- 56: source rules (READ-AS-AGENT)

fn sources() -> Vec<(PathBuf, String)> {
    fn walk(dir: &Path, out: &mut Vec<(PathBuf, String)>) {
        for e in fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            if p.is_dir() {
                if name != "tests" && name != "guard" {
                    walk(&p, out);
                }
            } else if name.ends_with(".rs") && !name.starts_with("tests") {
                out.push((p.clone(), fs::read_to_string(&p).unwrap()));
            }
        }
    }
    let mut out = vec![];
    walk(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut out);
    out
}
#[test]
fn source_root_never_opens_agent_paths_in_process() {
    let allowed = ["src/agent.rs", "src/agent/", "src/provider/resolve.rs"];
    let mut offenders = vec![];
    for (path, text) in sources() {
        let rel = path
            .strip_prefix(env!("CARGO_MANIFEST_DIR"))
            .unwrap()
            .to_string_lossy()
            .into_owned();
        if allowed.iter().any(|a| rel.starts_with(a)) {
            continue;
        }
        for (n, line) in text.lines().enumerate() {
            // The adopted path of a ConfigHome, the inside of a RecordedPath, agent-home
            // literals, and homes taken from another process's environment.
            let bad = line.contains("agent-home")
                || line.contains("RecordedPath(")
                || line.contains("ConfigHome(")
                || line.contains(".config_home.as_deref()")
                || (line.contains("/environ") && !line.trim_start().starts_with("//"));
            if bad {
                offenders.push(format!("{rel}:{}: {}", n + 1, line.trim()));
            }
        }
    }
    // Every environ reader checks the uid first (proc::own_process).
    offenders.retain(|o| !o.contains("fs::read(format!(\"/proc/{pid}/environ\"))"));
    assert!(offenders.is_empty(), "{offenders:#?}");
    for (file, reader) in [
        ("src/external.rs", "pub fn process_home"),
        ("src/provider/claude.rs", "pub(crate) fn environ"),
        ("src/caller_origin.rs", "fn proc_codex_thread"),
        ("src/external/hosting.rs", "fn process_socket"),
    ] {
        let text = fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(file)).unwrap();
        let body = &text[text.find(reader).unwrap()..];
        let first = body.find("own_process").unwrap();
        assert!(
            first < body.find("/environ").unwrap(),
            "{file}: uid check first"
        );
    }
}

// ---------------------- 44 / BV-5: observe reads its own session's turn, as the agent

fn register(f: &Fixture, accounts: &[Account]) {
    let mut store = Store::open(&f.paths).unwrap();
    let mut state = store.load().unwrap();
    for a in accounts {
        state.insert_account(a.clone());
    }
    store.save(&state, 1, "test", "").unwrap();
}
fn line(v: serde_json::Value) -> String {
    v.to_string() + "\n"
}
#[tokio::test]
async fn observe_returns_each_sessions_own_turn_on_a_reused_account_for_both_providers() {
    if !as_root() {
        return;
    }
    let f = fixture();
    let claude = tagged("agent-1", &f.home);
    let mut codex = Account::with_provider(ProviderId::Codex, "agent-1".into(), String::new());
    codex.config_home = Some(resolve::ConfigHome::adopt(f.home.join("codex/agent-1")));
    codex.run_as = Some("agent".into());
    register(&f, &[claude, codex]);
    let mut seen = vec![];
    for (provider, n) in [
        (ProviderId::Claude, 1),
        (ProviderId::Claude, 2),
        (ProviderId::Codex, 3),
        (ProviderId::Codex, 4),
    ] {
        let conv = uuid::Uuid::new_v4().to_string();
        let s = sessionsation::catalog::record_provider_launch(
            &f.paths,
            provider,
            "agent-1",
            &conv,
            &format!("s{n}"),
            None,
            None,
        )
        .unwrap();
        let home = f.home.join("sessions").join(&s.id);
        let answer = format!("answer {n}");
        let (rel, text) = match provider {
            ProviderId::Claude => (
                format!("projects/-work/{conv}.jsonl"),
                line(
                    json!({"type":"user","timestamp":"2026-12-05T10:00:00Z","message":{"role":"user","content":format!("ask {n}")}}),
                ) + &line(
                    json!({"type":"assistant","timestamp":"2026-12-05T10:00:01Z","message":{"content":[{"type":"text","text":answer}]}}),
                ),
            ),
            _ => (
                format!("sessions/2026/12/05/rollout-2026-12-05T10-00-00-{conv}.jsonl"),
                line(
                    json!({"timestamp":"2026-12-05T10:00:00Z","type":"event_msg","payload":{"type":"user_message","message":format!("ask {n}")}}),
                ) + &line(
                    json!({"timestamp":"2026-12-05T10:00:01Z","type":"event_msg","payload":{"type":"agent_message","message":answer}}),
                ),
            ),
        };
        fs::create_dir_all(home.join(&rel).parent().unwrap()).unwrap();
        fs::write(home.join(&rel), text).unwrap();
        // A link to the previous session's history must never be followed.
        if let Some(prev) = seen.last() {
            symlink(prev, home.join("peer")).unwrap();
        }
        seen.push(home.clone());
        let v =
            sessionsation::messaging::observe_command(&f.paths, &s.id, &s.generation(), Some(5))
                .await
                .unwrap();
        assert_eq!(v["conversation"]["last_reply"]["text"], answer, "{v}");
        assert_eq!(
            v["conversation"]["last_instruction"]["text"],
            format!("ask {n}")
        );
    }
}
