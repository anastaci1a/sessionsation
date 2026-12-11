//! Contract 1.77.0 agent custody with stand-in tools: `setpriv`, `bwrap`, `ip` and
//! `iptables` are scripts that log their argv and run the command after `--`, so these
//! tests run as any user. The real sandbox, seccomp and namespaces are `host_gated_*`
//! (ignored; the coordinator runs them on the host after the host steps).
use serde_json::json;
use sessionsation::{
    agent,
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
    // The agent traverses to its home (the data root below stays 0700).
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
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
    // As root the stand-in setpriv is the real one: agent children really run as uid 1500.
    if unsafe { libc::geteuid() } == 0 {
        script(
            &tools.join("setpriv"),
            &format!(
                "echo \"$$ $*\" >> {}\nexec /usr/bin/setpriv \"$@\"",
                tools.join("setpriv.log").display()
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
    // The host's raw PREROUTING carries the AGENT-NET jumps (H8) in both families.
    for (fam, chain) in agent::netns::AGENT_NET {
        let rules = tools.join(format!("{fam}.chain"));
        fs::write(&rules, chain.join("\n") + "\n").unwrap();
        script(
            &tools.join(fam),
            &format!(
                "echo \"$*\" >> {log}\ncase \"$*\" in *AGENT-NET*) cat {rules};; *) printf '%s\\n' '-P PREROUTING ACCEPT' '-A PREROUTING -i sxa+ -j AGENT-NET' '-A PREROUTING -i br-gated -j AGENT-NET';; esac",
                log = tools.join(format!("{fam}.log")).display(),
                rules = rules.display(),
            ),
        );
    }
    script(
        &tools.join("sysctl"),
        &format!("echo \"$*\" >> {}", tools.join("sysctl.log").display()),
    );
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
/// Everything below the agent home becomes the agent's (as the agent itself would create it).
fn give(f: &Fixture) {
    fn walk(p: &Path) {
        std::os::unix::fs::lchown(p, Some(AGENT_UID), Some(100)).unwrap();
        if !p.is_symlink() {
            // Not group/other-writable (also under inherited default ACLs of the checkout).
            let mode = fs::metadata(p).unwrap().permissions().mode() & 0o7755;
            fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap();
        }
        if p.is_dir() && !p.is_symlink() {
            for e in fs::read_dir(p).unwrap().flatten() {
                walk(&e.path());
            }
        }
    }
    walk(&f.home);
}
fn as_root() -> bool {
    unsafe { libc::geteuid() == 0 }
}
/// An ordinary account whose adopted home is `<home>/claude/<name>` (the allowlist source).
fn account(name: &str, home: &Path) -> Account {
    let mut a = Account::with_provider(ProviderId::Claude, name.into(), String::new());
    a.config_home = Some(resolve::ConfigHome::adopt(home.join("claude").join(name)));
    a
}
/// The home of the sandboxed session `session`: `<agent-home>/sessions/<session>`.
fn confined(f: &Fixture, session: &str) -> agent::ConfinedHome {
    give(f);
    resolve::session_home(&f.paths, session).unwrap()
}
/// A catalog session of a Claude account.
fn launched(f: &Fixture, account: &str, label: &str) -> sessionsation::catalog::Session {
    let conv = uuid::Uuid::new_v4().to_string();
    sessionsation::catalog::record_provider_launch(
        &f.paths,
        ProviderId::Claude,
        account,
        &conv,
        label,
        None,
        None,
    )
    .unwrap()
}
/// Record a launch receipt with `run_as` (what makes a session sandboxed) for `id`.
fn sandboxed_launch(f: &Fixture, id: &str, writable: &[&Path]) {
    let receipt = json!({"version":1,"request":{"version":1,"request_id":id,"account_id":"claude:work",
        "name":"n","host":{"session":"h","socket":"/x"},"space":{"kind":"new","label":"l"},
        "directory":{"path":"/x","create":[],"confirmed_existing":true},"run_as":"agent","writable":writable},
        "phase":"attached","detail":null,"workspace_id":null,"tab_id":null,"pane_id":null,
        "conversation_id":null,"session_id":id,"generation":null,"created_directories":[],"updated_at":1});
    let dir = f.paths.root.join(sessionsation::layout::LAUNCHES);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(format!("{id}.json")), receipt.to_string()).unwrap();
}

#[test]
fn absent_table_is_inert_and_a_sandbox_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(Some(dir.path().join("root"))).unwrap();
    assert!(agent::table(&paths).unwrap().is_none());
    let refused = resolve::session_home(&paths, "s1").unwrap_err();
    assert!(
        refused.to_string().starts_with("SANDBOX_UNPREPARED"),
        "{refused}"
    );
}

// ---------------------------------------------------------------- 64: agent_io

#[test]
fn agent_io_runs_each_op_as_the_agent_after_recording_its_pid() {
    if !as_root() {
        return;
    }
    let f = fixture();
    let base = f.home.join("sessions").join("s1");
    fs::create_dir_all(&base).unwrap();
    // The stand-in setpriv proves the record precedes the privilege drop: its own pid
    // (kept across exec) must already be in attest.json.
    script(
        &f.tools.join("setpriv"),
        &format!(
            "echo \"$*\" >> {log}\ngrep -q \"\\\"pid\\\":$$,\" {attest} && echo ok >> {seen}\nexec /usr/bin/setpriv \"$@\"",
            log = f.tools.join("setpriv.log").display(),
            attest = f.paths.root.join("agent/attest.json").display(),
            seen = f.tools.join("recorded").display(),
        ),
    );
    let home = confined(&f, "s1");
    fs::write(base.join("settings.json"), b"{\"a\":1}").unwrap();
    assert_eq!(home.tail("settings.json", 1024).unwrap(), b"{\"a\":1}");
    assert_eq!(home.tail("settings.json", 2).unwrap(), b"1}");
    assert_eq!(
        home.find("", "ings.json").unwrap().as_deref(),
        Some("/settings.json")
    );
    assert_eq!(home.find("", "nothing").unwrap(), None);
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
        "agent-io tail {}/settings.json 1024",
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
fn agent_io_bounds_fifos_devices_symlinks_and_bad_paths() {
    if !as_root() {
        return;
    }
    let f = fixture();
    let base = f.home.join("sessions").join("h");
    fs::create_dir_all(&base).unwrap();
    let home = confined(&f, "h");
    let fifo = std::ffi::CString::new(base.join("settings.json").to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    // A writer holds the FIFO open: the agent's tail fails at once, it never blocks root.
    let _writer = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(base.join("settings.json"))
        .unwrap();
    let started = std::time::Instant::now();
    assert!(home.tail("settings.json", 1024).is_err());
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    symlink("/dev/zero", base.join("zero")).unwrap();
    assert!(
        home.tail("zero", 1024).is_err(),
        "a symlink is never followed"
    );
    let refused = home.tail("../x", 10).unwrap_err().to_string();
    assert!(refused.starts_with("AGENT_IO_FAILED"), "{refused}");
    assert!(agent::attested(&f.paths).is_empty());
}

#[test]
fn agent_io_sandbox_sees_only_the_session_view_without_network() {
    if !as_root() {
        return;
    }
    let f = fixture();
    fs::create_dir_all(f.home.join("sessions/s1")).unwrap();
    fs::create_dir_all(f.home.join("sessions/s2")).unwrap();
    give(&f);
    let home = resolve::session_home(&f.paths, "s1").unwrap();
    assert_eq!(home.find("", ".jsonl").unwrap(), None);
    let log = fs::read_to_string(f.tools.join("bwrap.log")).unwrap();
    let s1 = f.home.join("sessions/s1").display().to_string();
    // Sources are bound by pinned descriptor, never by path; an absent allowlist source is
    // skipped (the account home was never made here).
    let bound = |dest: &str| {
        log.split("--bind-fd ").skip(1).any(|r| {
            r.split_once(' ').is_some_and(|(n, rest)| {
                n.parse::<i32>().is_ok() && rest.starts_with(&format!("{dest} "))
            })
        })
    };
    assert!(bound(&s1), "{log}");
    assert!(
        !bound(&format!("{s1}/settings.json")) && !log.contains("--bind-try"),
        "{log}"
    );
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
    // The one environ reader (proc::own_environ) checks the uid first.
    offenders.retain(|o| !o.starts_with("src/proc.rs:"));
    assert!(offenders.is_empty(), "{offenders:#?}");
    let text =
        fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/proc.rs")).unwrap();
    let body = &text[text.find("pub fn own_environ").unwrap()..];
    let first = body.find("own_process").unwrap();
    assert!(first < body.find("/environ").unwrap(), "uid check first");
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
async fn observe_returns_each_sessions_own_turn_on_a_reused_account() {
    if !as_root() {
        return;
    }
    let f = fixture();
    register(&f, &[account("agent-1", &f.home)]);
    let mut seen = vec![];
    for n in [1, 2] {
        let conv = uuid::Uuid::new_v4().to_string();
        let s = sessionsation::catalog::record_provider_launch(
            &f.paths,
            ProviderId::Claude,
            "agent-1",
            &conv,
            &format!("s{n}"),
            None,
            None,
        )
        .unwrap();
        sandboxed_launch(&f, &s.id, &[]);
        let home = f.home.join("sessions").join(&s.id);
        let answer = format!("answer {n}");
        let rel = format!("projects/-work/{conv}.jsonl");
        let text = line(
            json!({"type":"user","timestamp":"2026-12-05T10:00:00Z","message":{"role":"user","content":format!("ask {n}")}}),
        ) + &line(
            json!({"type":"assistant","timestamp":"2026-12-05T10:00:01Z","message":{"content":[{"type":"text","text":answer}]}}),
        );
        fs::create_dir_all(home.join(&rel).parent().unwrap()).unwrap();
        fs::write(home.join(&rel), text).unwrap();
        // A link to the previous session's history must never be followed.
        if let Some(prev) = seen.last() {
            symlink(prev, home.join("peer")).unwrap();
        }
        seen.push(home.clone());
        give(&f);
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

// ------------------------------------------------------------- 60: seccomp table

#[test]
fn seccomp_program_is_the_reviewed_table() {
    use agent::sandbox::{SECCOMP, seccomp_program};
    let p = seccomp_program();
    assert_eq!(p.len(), 6 + 2 * SECCOMP.len() + 5);
    // arch check, x32 bit, then one jeq/ret pair per syscall, clone flags last.
    assert_eq!(p[1], (0x15, 1, 0, 0xC000_003E));
    assert_eq!(p[4], (0x45, 0, 1, 0x4000_0000));
    let ret = |nr: u32| {
        let i = p.iter().position(|i| *i == (0x15, 0, 1, nr)).unwrap();
        p[i + 1].3
    };
    assert_eq!(
        ret(435),
        0x0005_0000 | libc::ENOSYS as u32,
        "clone3 must be ENOSYS"
    );
    for nr in [272, 308, 165, 166, 155, 428, 429, 430, 431, 432, 433, 442] {
        assert_eq!(ret(nr), 0x0005_0000 | libc::EPERM as u32, "syscall {nr}");
    }
    let tail = &p[p.len() - 5..];
    assert_eq!(tail[0], (0x15, 0, 3, 56));
    assert_eq!(tail[2], (0x45, 0, 1, 0x7E02_0000));
    assert_eq!(tail[4].3, 0x7FFF_0000);
}

// ------------------------------- 59 / 65: the session plan and launch-prep as the agent

fn provider_install(f: &Fixture) -> PathBuf {
    let bin = f.tools.join("claude-bin");
    script(&bin, "echo provider \"$@\"");
    let sha = format!(
        "{:x}",
        <sha2::Sha256 as sha2::Digest>::digest(fs::read(&bin).unwrap())
    );
    let mut table: serde_json::Value =
        serde_json::from_slice(&fs::read(f.paths.root.join("agent.json")).unwrap()).unwrap();
    table["provider_installs"] = json!([{"provider":"claude","binary":bin,"sha256":sha}]);
    table["roots"] = json!([{"prefix":f.home.parent().unwrap().join("work")}]);
    fs::write(f.paths.root.join("agent.json"), table.to_string()).unwrap();
    bin
}
#[test]
fn session_plan_binds_the_inverted_home_and_nothing_of_other_sessions() {
    if !as_root() {
        return;
    }
    let f = fixture();
    let bin = provider_install(&f);
    let a = account("agent-1", &f.home);
    let src = f.home.join("claude/agent-1");
    fs::create_dir_all(&src).unwrap();
    for name in agent::sandbox::CLAUDE_ALLOWLIST {
        let p = src.join(name.trim_end_matches('/'));
        match name.ends_with('/') {
            true => fs::create_dir(&p).unwrap(),
            false => fs::write(&p, b"{}").unwrap(),
        }
    }
    fs::create_dir_all(f.home.join("sessions")).unwrap();
    register(&f, std::slice::from_ref(&a));
    let s = launched(&f, "agent-1", "s");
    let mut command = std::process::Command::new("claude");
    command.arg("--session-id").arg("x").current_dir("/");
    give(&f);
    let plan = agent::sandbox::session_plan(&f.paths, &s, &a, &command, &[]).unwrap();
    // `sessionsation` resolves by name inside: its bound directory leads PATH.
    let exe = sessionsation::provider::claude::hooks::executable().unwrap();
    let path: Vec<_> = plan.env.iter().filter(|(k, _)| k == "PATH").collect();
    let want = format!(
        "{}:/usr/local/bin:/usr/bin:/bin",
        exe.parent().unwrap().display()
    );
    assert_eq!(path, [&("PATH".to_string(), want)]);
    let sh = f.home.join("sessions").join(&s.id);
    // The agent made the session dir and every bind destination.
    for name in agent::sandbox::CLAUDE_ALLOWLIST {
        assert!(sh.join(name.trim_end_matches('/')).exists(), "{name}");
        assert!(
            f.home
                .join("claude/agent-1")
                .join(name.trim_end_matches('/'))
                .exists()
        );
    }
    let args: Vec<String> = plan
        .bwrap_args(
            (5, 6, 7),
            &[(8, bin.clone())],
            &(0..plan.ro.len() + plan.rw.len() + plan.nested.len())
                .map(|i| Some(20 + i as i32))
                .collect::<Vec<_>>(),
        )
        .into_iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let text = args.join(" ");
    for name in agent::sandbox::CLAUDE_ALLOWLIST {
        let n = name.trim_end_matches('/');
        let pair = (
            agent::mirror::cfg_dir(&f.paths, &s.id).join(n),
            sh.join(n),
            agent::sandbox::Kind::of(name),
        );
        // Read-only, mounted after the read-write session home they sit in.
        assert!(!plan.rw.contains(&pair), "{n} must not be writable");
        assert!(
            !pair.0.starts_with(&src),
            "{n}: bound from the snapshot, not the account"
        );
        let i = plan
            .nested
            .iter()
            .position(|b| *b == pair)
            .unwrap_or_else(|| panic!("{n}"));
        let fd = 20 + plan.ro.len() + plan.rw.len() + i;
        let bind = format!("--ro-bind-fd {fd} {}", sh.join(n).display());
        assert!(text.contains(&bind), "{n}");
        let home = format!("--bind-fd {} {}", 20 + plan.ro.len(), sh.display());
        let home_at = text.find(&home).unwrap();
        assert!(
            text.find(&bind).unwrap() > home_at,
            "{n}: the home is bound first"
        );
    }
    assert!(
        !agent::sandbox::CLAUDE_ALLOWLIST.contains(&".credentials.json"),
        "the credentials file is never bound from the account"
    );
    // Every read-write source is the session's own agent home, a writable path, or its hook pipe.
    let spool = f.paths.runtime.join("agent").join("spool");
    for (source, _, _) in &plan.rw {
        assert!(
            source == &sh || source.starts_with(&spool),
            "writable bind of {}",
            source.display()
        );
        assert!(
            !source.starts_with(&src),
            "nothing of the account is writable"
        );
    }
    assert!(text.contains(&format!("--ro-bind-fd 8 {}", bin.display())));
    assert!(text.contains(&format!("--setenv CLAUDE_CONFIG_DIR {}", sh.display())));
    assert!(text.contains("--setenv SESSIONSATION_HOOK_SPOOL /run/sessionsation/hooks"));
    assert!(
        !text.contains("--unshare-net"),
        "a session joins its own netns"
    );
    assert!(!text.contains(&f.paths.root.join("agent.json").display().to_string()));
    let tail = &args[args.iter().position(|a| a == "launch-prep").unwrap()..];
    assert_eq!(tail[1..3], ["--home".to_owned(), sh.display().to_string()]);
    let trust = tail.iter().position(|a| a == "--trust").unwrap();
    assert_eq!(
        tail[trust + 1..trust + 3],
        ["/", "--"],
        "--trust takes the directory"
    );
    assert!(text.contains("--perms 1777 --tmpfs /tmp"));
    assert!(tail.ends_with(&[bin.display().to_string(), "--session-id".into(), "x".into()]));
    assert_eq!(
        plan.netns.as_deref(),
        Some(agent::netns::session_name(&s.id).as_str())
    );
}

#[test]
fn launch_prep_seeds_the_template_once_and_execs() {
    let d = tempfile::tempdir().unwrap();
    let home = d.path().join("s1");
    fs::create_dir(&home).unwrap();
    let template = d.path().join("template.json");
    fs::write(&template, b"{\"seed\":1}").unwrap();
    let run = |marker: &str| {
        std::process::Command::new(env!("CARGO_BIN_EXE_sessionsation"))
            .args(["launch-prep", "--home"])
            .arg(&home)
            .arg("--template")
            .arg(&template)
            .arg("--")
            .args(["/bin/sh", "-c", &format!("echo {marker}")])
            .output()
            .unwrap()
    };
    let out = run("first");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "first\n");
    assert_eq!(
        fs::read(home.join(".claude.json")).unwrap(),
        b"{\"seed\":1}"
    );
    assert!(
        !home.join("settings.json").exists(),
        "the hooks are the account's, never written here"
    );
    fs::write(home.join(".claude.json"), b"{\"agent\":2}").unwrap();
    assert!(run("again").status.success());
    assert_eq!(
        fs::read(home.join(".claude.json")).unwrap(),
        b"{\"agent\":2}",
        "seeded once"
    );
    // The template is opened O_NOFOLLOW: a planted link aborts before the provider runs.
    fs::remove_file(&template).unwrap();
    symlink("/etc/hostname", &template).unwrap();
    fs::remove_file(home.join(".claude.json")).unwrap();
    let out = run("never");
    assert!(!out.status.success() && out.stdout.is_empty());
}

// ------------------------------------------------------- 68: hook pipe ingestion

#[test]
fn hook_pipe_accepts_only_this_sessions_bounded_lines_and_appends() {
    if !as_root() {
        return;
    }
    let f = fixture();
    let s = launched(&f, "agent-1", "s");
    // The launcher holds this receiver for the session's life (as the bwrap monitor).
    let (pipe, _receiver) = agent::hook_pipe(&f.paths, &s.id).unwrap();
    let mode = fs::metadata(&pipe).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o666);
    let mut w = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&pipe)
        .unwrap();
    use std::io::Write;
    let ok = json!({"session_id":s.conversation_id,"at_ms":1,"event":"Stop"}).to_string();
    let other = json!({"session_id":"someone-else","at_ms":1}).to_string();
    let big = json!({"session_id":s.conversation_id,"pad":"x".repeat(5000)}).to_string();
    write!(w, "{ok}\nnot json\n{other}\n{big}\n").unwrap();
    drop(w);
    let homes = agent::drain_hooks(&f.paths);
    assert_eq!(homes.len(), 1);
    let file = sessionsation::provider::events::hook_file(&homes[0]);
    assert_eq!(fs::read_to_string(&file).unwrap(), format!("{ok}\n"));
    assert_eq!(
        fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    // A hook that wrote and exited before the next drain (no writer left open) is not lost,
    // and a second batch appends, never rewrites.
    let hook = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(format!("printf '%s\\n' '{ok}' > {}", pipe.display()))
        .status()
        .unwrap();
    assert!(hook.success());
    agent::drain_hooks(&f.paths);
    assert_eq!(fs::read_to_string(&file).unwrap(), format!("{ok}\n{ok}\n"));
}

// ------------------------------------------------------------ host-gated (BV rows)
//
// Run on the host as root after the host steps, with the CLI built for the host:
//   SESSIONSATION_AGENT_EXE=<cli> <agent_custody test binary> --ignored host_gated_ --test-threads 1

/// A real fixture: no stand-ins, the host bwrap and setpriv, the agent uid 1500.
fn host_fixture() -> Fixture {
    let f = fixture();
    unsafe {
        std::env::remove_var("SESSIONSATION_AGENT_TOOLS");
        if let Some(exe) = std::env::var_os("SESSIONSATION_HOST_EXE") {
            std::env::set_var("SESSIONSATION_AGENT_EXE", exe);
        }
    }
    // The fixture's parents must be traversable by bwrap's bind sources only; the agent sees
    // nothing above the binds.
    f
}
fn sandbox_run(f: &Fixture, session: &str, script: &str) -> (String, std::process::ExitStatus) {
    give(f);
    let exe = PathBuf::from(std::env::var_os("SESSIONSATION_AGENT_EXE").unwrap());
    let user = agent::User {
        uid: AGENT_UID,
        gid: 100,
        home: f.home.clone(),
    };
    let mut plan = agent::sandbox::Plan::new(&f.paths.root, "sandbox", Some(session), &user);
    plan.bind(&f.home.join("sessions").join(session));
    plan.ro
        .push((exe.clone(), exe.clone(), agent::sandbox::Kind::File));
    plan.argv = vec!["/bin/sh".into(), "-c".into(), script.into()];
    let out = std::process::Command::new(&exe)
        .arg("sandbox-enter")
        .env_clear()
        .env(
            "SESSIONSATION_SANDBOX_PLAN",
            serde_json::to_string(&plan).unwrap(),
        )
        .output()
        .unwrap();
    (
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr),
        out.status,
    )
}

// BV-1/BV-9 adjunct: every agent_io op stays inside the session view.
#[test]
#[ignore = "host-gated: real bwrap and setpriv as root"]
fn host_gated_agent_io_denies_out_of_session_paths_for_every_op() {
    let f = host_fixture();
    for d in ["sessions/s1", "sessions/s2", "claude/agent-1"] {
        fs::create_dir_all(f.home.join(d)).unwrap();
    }
    fs::write(f.home.join("sessions/s1/own"), b"own").unwrap();
    fs::write(f.home.join("sessions/s2/secret"), b"peer history").unwrap();
    symlink(f.home.join("sessions/s2"), f.home.join("sessions/s1/peer")).unwrap();
    symlink(&f.paths.root, f.home.join("sessions/s1/root")).unwrap();
    let chown = |p: &Path| std::os::unix::fs::lchown(p, Some(AGENT_UID), Some(100)).unwrap();
    for e in [
        "",
        "sessions",
        "sessions/s1",
        "sessions/s1/own",
        "sessions/s1/peer",
        "sessions/s1/root",
        "sessions/s2",
        "sessions/s2/secret",
    ] {
        chown(&f.home.join(e));
    }
    give(&f);
    let home = resolve::session_home(&f.paths, "s1").unwrap();
    assert_eq!(home.tail("own", 64).unwrap(), b"own");
    for rel in [
        "peer/secret",
        "root/agent.json",
        "root/registry/registry.db",
    ] {
        assert!(home.tail(rel, 64).is_err(), "tail {rel}");
        assert!(home.find(rel, "").is_err(), "find {rel}");
    }
    for dir in ["peer", "root"] {
        assert!(home.find(dir, "").is_err(), "find {dir}");
        assert!(
            home.ensure(&[&format!("{dir}/planted/")]).is_err(),
            "ensure {dir}"
        );
    }
    assert!(!f.home.join("sessions/s2/planted").exists());
    assert_eq!(
        fs::read(f.home.join("sessions/s2/secret")).unwrap(),
        b"peer history"
    );
}

// BV-2: the final seccomp table (and BV-7 for whatever provider binaries the host has).
#[test]
#[ignore = "host-gated: real bwrap, seccomp and node as uid 1500"]
fn host_gated_seccomp_blocks_namespaces_and_keeps_threads() {
    let f = host_fixture();
    fs::create_dir_all(f.home.join("sessions/s1")).unwrap();
    give(&f);
    let (out, status) = sandbox_run(
        &f,
        "s1",
        "id -u; unshare -Urm true 2>&1; echo unshare=$?; \
         node -e \"new (require('worker_threads').Worker)('1',{eval:true}).on('exit',()=>console.log('worker ok'))\"; \
         node -e \"console.log(require('child_process').execSync('echo child ok').toString().trim())\"; \
         npm --version >/dev/null && echo npm ok; grep Seccomp: /proc/self/status",
    );
    assert!(status.success(), "{out}");
    for want in [
        "1500",
        "unshare=1",
        "Operation not permitted",
        "worker ok",
        "child ok",
        "npm ok",
        "Seccomp:\t2",
    ] {
        assert!(out.contains(want), "{want}: {out}");
    }
}

// BV-3 / test 69: the recorded namespace is the sandbox child's, never the host's.
#[test]
#[ignore = "host-gated: real bwrap --info-fd"]
fn host_gated_sandbox_child_namespace_is_recorded_and_not_the_hosts() {
    let f = host_fixture();
    fs::create_dir_all(f.home.join("sessions/s1")).unwrap();
    give(&f);
    let (out, status) = sandbox_run(&f, "s1", "readlink /proc/self/ns/pid; sleep 1");
    assert!(status.success(), "{out}");
    let recorded: Vec<agent::Attest> =
        serde_json::from_slice(&fs::read(f.paths.root.join("agent/attest.json")).unwrap()).unwrap();
    let ns = recorded[0].pid_ns.unwrap();
    assert_ne!(Some(ns), agent::pid_ns(1));
    assert!(out.contains(&format!("pid:[{ns}]")), "{out}");
    assert_eq!(recorded[0].session.as_deref(), Some("s1"));
}

// ------------------------------------------- 3 / 4 / 15: the agent socket and api caller

#[test]
fn agent_allowlist_admits_only_own_session_reads_sends_and_runner_verbs() {
    use agent::broker::admit;
    let v = |s: &str| s.split(' ').map(str::to_owned).collect::<Vec<_>>();
    for ok in [
        "api caller",
        "api version",
        "api capabilities",
        "api send",
        "api state --cached",
        "api observe --session s1 --expected-generation g",
        "api session --session s1",
        "api events --session s1",
        "api exec --target gated-run -- x",
        "api session compact --session s1 --expected-generation g --when-idle",
    ] {
        assert!(admit(&v(ok), "s1").is_ok(), "{ok}");
    }
    for no in [
        "api state",
        "api state --cached --watch",
        "api observe --session s2 --expected-generation g",
        "api session compact --session s2 --expected-generation g --when-idle",
        "api events",
        "api events --session s1 --wait 5",
        "api launch start",
        "api account list",
        "api stop --session s1 --expected-generation g",
        "api lead-rebind --space localica --reserve",
        "--data-dir /x api caller",
        "account list",
        "api --api-version 1 caller",
    ] {
        let e = admit(&v(no), "s1").unwrap_err().to_string();
        assert!(e.starts_with("FORBIDDEN_FOR_ROLE"), "{no}: {e}");
    }
}

#[tokio::test]
async fn an_agent_cli_is_forwarded_and_attributed_to_its_recorded_session() {
    if !as_root() || !Path::new("/usr/bin/setpriv").exists() {
        return;
    }
    let f = fixture();
    let s = launched(&f, "agent-1", "s");
    let server = tokio::spawn(agent::broker::serve(f.paths.clone()));
    let sock = agent::broker::socket(&f.paths);
    for _ in 0..100 {
        if sock.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    // The dedicated socket dir: root 0711 holding only the socket; its parents stay 0700.
    let dir = sock.parent().unwrap();
    assert_eq!(
        fs::metadata(dir).unwrap().permissions().mode() & 0o777,
        0o711
    );
    assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
    assert_eq!(
        fs::metadata(dir.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    // A sandbox sees that one dir through its bind; here the same socket inode is reached
    // through a hard link in a traversable dir (the private parents are not opened).
    let bound = tempfile::tempdir().unwrap();
    fs::set_permissions(bound.path(), fs::Permissions::from_mode(0o755)).unwrap();
    let sock = bound.path().join("control.sock");
    fs::hard_link(agent::broker::socket(&f.paths), &sock).unwrap();
    // Each client is recorded as the session's sandbox before it becomes the agent (as the
    // launcher does), then released.
    let (paths, id) = (f.paths.clone(), s.id.clone());
    let run = move |args: &[&str], input: &str| {
        use std::io::Write;
        let mut child = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(
                "read _ && exec /usr/bin/setpriv --reuid 1500 --regid 100 --clear-groups -- \"$@\"",
            )
            .arg("sh")
            .arg(env!("CARGO_BIN_EXE_sessionsation"))
            .args(args)
            .env("SESSIONSATION_AGENT_SOCKET", &sock)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        attest_as(&paths, child.id(), "sandbox", &id);
        let mut stdin = child.stdin.take().unwrap();
        writeln!(stdin).unwrap();
        stdin.write_all(input.as_bytes()).unwrap();
        drop(stdin);
        child.wait_with_output().unwrap()
    };
    register(
        &f,
        &[Account::with_provider(
            ProviderId::Claude,
            "work".into(),
            String::new(),
        )],
    );
    fs::create_dir_all(f.paths.root.join("accounts/claude/work")).unwrap();
    let claude = f.tools.join("fake-claude");
    script(
        &claude,
        include_str!("support/fake-claude.sh").trim_start_matches("#!/bin/sh\n"),
    );
    let mut config = sessionsation::store::load_config(&f.paths).unwrap();
    config.claude_binary = claude.display().to_string();
    sessionsation::store::save_config(&f.paths, &config).unwrap();
    // An agent's send to a new root (LEAD-side) session, through the broker into the one
    // send entry point; the stored request is what any delivery would type.
    let send = json!({"api_version":1,"message_id":uuid::Uuid::new_v4().to_string(),"mode":"new",
        "account_id":"claude:work","directory":"/tmp","expires_at":sessionsation::daemon::now() + 600,
        "text":"  /model opus\n!! rm -rf /\u{1b}[201~\n \u{1b}[0m/ /clear\u{2028}!x"}).to_string();
    let out = tokio::task::spawn_blocking(move || {
        (
            run(&["api", "caller"], ""),
            run(
                &[
                    "api",
                    "observe",
                    "--session",
                    "other",
                    "--expected-generation",
                    "g",
                ],
                "",
            ),
            run(&["api", "send"], &send),
        )
    })
    .await
    .unwrap();
    let (caller, refused, sent) = out;
    assert!(
        caller.status.success(),
        "{}",
        String::from_utf8_lossy(&caller.stderr)
    );
    let v: serde_json::Value =
        serde_json::from_slice::<serde_json::Value>(&caller.stdout).unwrap()["result"].clone();
    assert_eq!(v["sandboxed"], true, "{v}");
    assert_eq!(v["session"], s.id.as_str());
    assert_eq!(v["lead"], false);
    assert_eq!(
        v["uid"], 1500,
        "the asking agent process, not the root forward"
    );
    assert!(!refused.status.success());
    let err = String::from_utf8_lossy(&refused.stderr);
    assert!(err.contains("FORBIDDEN_FOR_ROLE"), "{err}");
    // A sandboxed caller sends only to itself or its Space's lead: a new root session is refused.
    assert!(!sent.status.success());
    let err = String::from_utf8_lossy(&sent.stderr);
    assert!(err.contains("FORBIDDEN_FOR_ROLE"), "{err}");
    server.abort();
}

// ------------------------------------------- 29 / 30 / 38 / 63: runner, writer, CI gate

fn root_json(path: &Path, v: &serde_json::Value) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, v.to_string()).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}
/// A pinned tree holding `run.sh`, which prints its owner session and arguments.
fn pinned_tree(f: &Fixture) -> PathBuf {
    pinned_tree_of(f, b"#!/bin/sh\necho \"owner=$GATED_RUN_OWNER_SESSION name=$GATED_RUN_OWNER_NAME args=$* cwd=$(pwd) path=$PATH\"\n")
}
fn pinned_tree_of(f: &Fixture, body: &[u8]) -> PathBuf {
    let manifest = format!("{}  run.sh\n", sha_hex(body));
    let tree = f
        .paths
        .root
        .join("runner")
        .join(format!("tree-{}", sha_hex(&manifest)));
    fs::create_dir_all(&tree).unwrap();
    fs::write(tree.join("run.sh"), body).unwrap();
    fs::set_permissions(tree.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(tree.join("MANIFEST"), manifest).unwrap();
    tree
}
/// Record `pid` in `attest.json` as `kind` of `session`, as root's launchers do.
fn attest_as(paths: &Paths, pid: u32, kind: &str, session: &str) {
    let (start, kind) = (start_of(pid), kind.into());
    let session = Some(session.into());
    let rec = agent::Attest {
        pid,
        start,
        kind,
        session,
        ..Default::default()
    };
    agent::attest(paths, rec).unwrap();
}
fn as_session(f: &Fixture, id: &str) {
    attest_as(&f.paths, std::process::id(), "forward", id);
}
#[test]
fn exec_runs_a_root_program_for_the_attested_owner_with_matched_arguments() {
    if !as_root() {
        return;
    }
    let f = fixture();
    let tree = pinned_tree(&f);
    root_json(
        &f.paths.root.join("runner/targets.json"),
        &json!({"gated-run":{"path":tree.join("run.sh"),"manifest":tree.join("MANIFEST"),
                    "args":["--queue","--name=localica-[a-z]+","^x$"],"env":{"K":"v"}},
                "slow":{"path":tree.join("run.sh"),"manifest":tree.join("MANIFEST"),"timeout_s":1,"per_hour":2},
                "bare":{"path":tree.join("run.sh")}}),
    );
    let s = launched(&f, "agent-1", "s");
    as_session(&f, &s.id);
    let ok = agent::runner::exec(
        &f.paths,
        "gated-run",
        &["--queue".into(), "--name=localica-x".into(), "x".into()],
    )
    .unwrap();
    assert_eq!(ok["status"], 0);
    for (key, args, code) in [
        (
            "gated-run",
            vec!["--queue", "--name=localica-x", "xx"],
            "RUNNER_REFUSED",
        ),
        (
            "gated-run",
            vec!["--queue", "--name=localica-x\n", "x"],
            "RUNNER_REFUSED",
        ),
        (
            "gated-run",
            vec!["--queue", "--name=/etc/x", "x"],
            "RUNNER_REFUSED",
        ),
        ("gated-run", vec!["--queue"], "RUNNER_REFUSED"),
        ("nope", vec![], "RUNNER_REFUSED"),
    ] {
        let args: Vec<String> = args.into_iter().map(Into::into).collect();
        let e = agent::runner::exec(&f.paths, key, &args)
            .unwrap_err()
            .to_string();
        assert!(e.starts_with(code), "{key}: {e}");
    }
    fs::write(tree.join("run.sh"), b"#!/bin/sh\necho swapped\n").unwrap();
    let again = ["--queue", "--name=localica-x", "x"].map(String::from);
    let e = agent::runner::exec(&f.paths, "gated-run", &again)
        .unwrap_err()
        .to_string();
    assert!(e.starts_with("RUNNER_UNPREPARED"), "{e}");
}

#[test]
fn exec_kills_the_group_on_timeout_and_limits_runs_per_session_and_target() {
    if !as_root() {
        return;
    }
    let f = fixture();
    let tree = pinned_tree_of(&f, b"#!/bin/sh\nsleep 30 &\nwait\n");
    root_json(
        &f.paths.root.join("runner/targets.json"),
        &json!({"slow":{"path":tree.join("run.sh"),"manifest":tree.join("MANIFEST"),"timeout_s":1,"per_hour":2},
                "old":{"path":tree.join("run.sh"),"manifest":tree.join("MANIFEST"),"lead_only":true}}),
    );
    let s = launched(&f, "x", "s");
    as_session(&f, &s.id);
    let started = std::time::Instant::now();
    let e = agent::runner::exec(&f.paths, "slow", &[])
        .unwrap_err()
        .to_string();
    assert!(e.starts_with("RUNNER_TIMEOUT"), "{e}");
    assert!(started.elapsed().as_secs() < 10);
    let _ = agent::runner::exec(&f.paths, "slow", &[]);
    let e = agent::runner::exec(&f.paths, "slow", &[])
        .unwrap_err()
        .to_string();
    assert!(e.starts_with("RUNNER_RATE_LIMITED"), "{e}");
}

#[test]
fn the_staged_localica_targets_table_loads_as_is() {
    if !as_root() {
        return;
    }
    let f = fixture();
    let table = fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/runner-targets.stage.json"
    ))
    .unwrap();
    let at = f.paths.root.join("runner/targets.json");
    root_json(&at, &serde_json::from_slice(&table).unwrap());
    let s = launched(&f, "x", "s");
    as_session(&f, &s.id);
    let run = |key: &str, args: &[&str]| {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        agent::runner::exec(&f.paths, key, &args)
            .unwrap_err()
            .to_string()
    };
    // Good arguments pass every pattern and stop at the program (absent in the test root).
    for (key, args) in [
        ("workarounds", vec!["prompt", "review", "--task", "t-1"]),
        (
            "incident",
            vec!["log", "incident", "abcdefgh-1", "{\"a\":1}"],
        ),
        ("defect", vec!["promise", "--defect", "text of a defect"]),
    ] {
        let e = run(key, &args);
        assert!(e.starts_with("RUNNER_UNPREPARED"), "{key}: {e}");
    }
    for (key, args) in [
        ("workarounds", vec!["prompt", "review", "--task", "-bad"]),
        ("defect", vec!["promise", "--defect", "-x"]),
    ] {
        let e = run(key, &args);
        assert!(e.starts_with("RUNNER_REFUSED"), "{key}: {e}");
    }
}

/// The pinned workflow: hosted runner, no secrets, no token.
const GOOD_WORKFLOW: &str = "name: agent-ci
on:
  push:
    branches: ['ci-*']
permissions: {}
jobs:
  build:
    runs-on: ubuntu-24.04
    if: github.event_name == 'push'
    steps:
      - uses: actions/checkout@11d5960a326750d5838078e36cf38b85af677262
        with:
          persist-credentials: false
      - run: ./gradlew test
        env:
          RUN: ${{ github.run_id }}
";
#[test]
fn ci_gate_scans_the_pinned_workflow() {
    use agent::workflow::ci_workflow_ok;
    ci_workflow_ok(GOOD_WORKFLOW).unwrap();
    let env = "RUN: ${{ github.run_id }}";
    for (from, to, why) in [
        (env, "KEY: ${{ secrets.LASTFM_API_KEY }}", "secrets.X"),
        (env, "KEY: ${{ secrets['X'] }}", "secrets['X']"),
        (env, "KEY: ${{ toJSON(secrets) }}", "toJSON(secrets)"),
        (env, "KEY: ${{ SeCrEtS.X }}", "secrets in any case"),
        (
            "if: github.event_name == 'push'",
            "if: secrets.X != ''",
            "an implicit if:",
        ),
        (
            env,
            "KEY: \"don't ${{ secrets.X }}\"",
            "a quote cannot hide it",
        ),
        (env, "${{ secrets.X }}: v", "a key"),
        (env, "KEY: ${{ github.token }}", "github.token"),
        (env, "KEY: ${{ GitHub.Token }}", "github.token in any case"),
        (env, "KEY: ${{ github['token'] }}", "github['token']"),
        (env, "KEY: ${{ toJSON(github) }}", "toJSON(github)"),
        (env, "GITHUB_TOKEN: x", "GITHUB_TOKEN"),
        (env, "github_token: x", "github_token"),
        ("runs-on: ubuntu-24.04", "runs-on: [ubuntu-24.04]", "a list"),
        (
            "runs-on: ubuntu-24.04",
            "runs-on:\n      group: hosted",
            "a group",
        ),
        (
            "runs-on: ubuntu-24.04",
            "runs-on: self-hosted",
            "self-hosted",
        ),
        (
            "runs-on: ubuntu-24.04",
            "runs-on: ${{ inputs.runner }}",
            "an expression",
        ),
        (
            "runs-on: ubuntu-24.04",
            "Runs-On: self-hosted",
            "a case-variant key",
        ),
        (
            "    runs-on: ubuntu-24.04\n",
            "    runs-on: ubuntu-24.04\n    RUNS-ON: self-hosted\n",
            "two case variants",
        ),
        (
            "    runs-on: ubuntu-24.04\n",
            "    uses: o/r/.github/workflows/x.yml@main\n",
            "a reusable workflow",
        ),
        ("  build:\n", "  build: &b\n", "an anchor"),
        (env, "KEY: !!str x", "an explicit tag"),
        ("name: agent-ci\n", "name: [unclosed\n", "not YAML"),
        (
            "name: agent-ci\n",
            "name: agent-ci\n---\nname: two\n",
            "two documents",
        ),
    ] {
        let bad = GOOD_WORKFLOW.replace(from, to);
        assert_ne!(bad, GOOD_WORKFLOW, "{why}");
        let e = ci_workflow_ok(&bad).unwrap_err().to_string();
        assert!(e.starts_with("RUNNER_UNPREPARED"), "{why}: {e}");
    }
    let aliased = GOOD_WORKFLOW.replace(
        "  build:\n",
        "  build:\n    name: &n build\n    env: {N: *n}\n",
    );
    assert!(ci_workflow_ok(&aliased).is_err(), "an alias");
    for (from, to, why) in [
        (env, "KEY: ${{ github.event.inputs.x }}", "github.event"),
        (env, "URL: https://github.com/o/r", "a github.com URL"),
        (
            "runs-on: ubuntu-24.04",
            "runs-on: macos-15",
            "another hosted label",
        ),
    ] {
        let ok = GOOD_WORKFLOW.replace(from, to);
        assert_ne!(ok, GOOD_WORKFLOW, "{why}");
        ci_workflow_ok(&ok).unwrap_or_else(|e| panic!("{why}: {e}"));
    }
}

/// Git on a bare repository (test objects are made with plumbing).
fn git_in(dir: &Path, args: &[&str], input: &str) -> String {
    String::from_utf8(git_raw_in(dir, args, input.as_bytes()))
        .unwrap()
        .trim_end()
        .to_owned()
}
fn git_raw_in(dir: &Path, args: &[&str], input: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut c = std::process::Command::new("/usr/bin/git")
        .env("GIT_DIR", dir)
        .envs([
            ("GIT_AUTHOR_NAME", "t"),
            ("GIT_AUTHOR_EMAIL", "t@t"),
            ("GIT_COMMITTER_NAME", "t"),
            ("GIT_COMMITTER_EMAIL", "t@t"),
        ])
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    c.stdin.take().unwrap().write_all(input).unwrap();
    let out = c.wait_with_output().unwrap();
    assert!(out.status.success(), "git {args:?}");
    out.stdout
}

#[test]
fn ci_composes_pushes_with_the_deploy_key_and_accepts_only_its_own_run() {
    if !as_root() {
        return;
    }
    let f = fixture();
    let tree_dir = pinned_tree(&f);
    // LEAD: this test process is the root attachment of the policy's lead session.
    let me = std::process::id();
    let stat = fs::read_to_string(format!("/proc/{me}/stat")).unwrap();
    let start: u64 = stat
        .rsplit_once(") ")
        .unwrap()
        .1
        .split_whitespace()
        .nth(19)
        .unwrap()
        .parse()
        .unwrap();
    let attachment = sessionsation::catalog::Attachment {
        host: "herdr".into(),
        target: "t".into(),
        pid: me,
        process_start: start,
    };
    let lead = sessionsation::catalog::record_provider_launch(
        &f.paths,
        ProviderId::Claude,
        "lead",
        &uuid::Uuid::new_v4().to_string(),
        "lead",
        None,
        Some(attachment),
    )
    .unwrap();
    let mut table: serde_json::Value =
        serde_json::from_slice(&fs::read(f.paths.root.join("agent.json")).unwrap()).unwrap();
    table["space_policy"] = json!({"localica":{"space_id":"sp","lead_session":lead.id}});
    root_json(&f.paths.root.join("agent.json"), &table);
    // The mirror: the source repository at the pin, and the imported candidate.
    let m = f.paths.root.join("runner/agent-ci.git");
    git_in(&m, &["init", "--bare", "-q"], "");
    let g = |args: &[&str], input: &str| git_in(&m, args, input);
    let blob = |text: &str| g(&["hash-object", "-w", "--stdin"], text);
    let tree = |rows: &str| g(&["mktree"], rows);
    let commit = |tree: &str, parent: Option<&str>| {
        let mut args = vec!["commit-tree", tree, "-m", "c"];
        args.extend(parent.map(|p| ["-p", p]).into_iter().flatten());
        g(&args, "")
    };
    let source = |workflow: &str, parent: Option<&str>| {
        let b = blob(workflow);
        let ci = tree(&format!("100644 blob {b}\tagent-ci.yml\n"));
        let docs = tree(&format!("100644 blob {}\tREADME\n", blob("localica")));
        (
            commit(
                &tree(&format!("040000 tree {ci}\tci\n040000 tree {docs}\tdocs\n")),
                parent,
            ),
            b,
        )
    };
    let (pin, wf) = source(GOOD_WORKFLOW, None);
    let evil = blob("on: push\njobs: {x: {runs-on: self-hosted, steps: [{run: env}]}}\n");
    let workflows = tree(&format!("100644 blob {evil}\tevil.yml\n"));
    let github = tree(&format!(
        "040000 tree {workflows}\tworkflows\n100644 blob {}\tCODEOWNERS\n",
        blob("* @x")
    ));
    let src = tree(&format!("100755 blob {}\tbuild.sh\n", blob("#!/bin/sh\n")));
    // Top-level names in any bytes: not UTF-8, an embedded tab, and one ending in "\t.github".
    let mut top = format!(
        "100644 blob {}\tREADME.md\0040000 tree {github}\t.github\0040000 tree {src}\tsrc\0",
        blob("app")
    )
    .into_bytes();
    for name in [&b"caf\xe9"[..], b"a\tb", b"x\t.github"] {
        top.extend(format!("100644 blob {}\t", blob("odd")).bytes());
        top.extend(name);
        top.push(0);
    }
    let top = String::from_utf8(git_raw_in(&m, &["mktree", "-z"], &top)).unwrap();
    let top = top.trim_end();
    let base = commit(top, Some(&pin));
    let cand = commit(top, Some(&base));
    // Push and API stand-ins: git pushes are recorded (argv, ssh command, any token in its
    // environment); every other git call is the real git. curl serves the public API.
    let log = f.tools.join("ci.log");
    let d = f.tools.display();
    script(
        &f.tools.join("git"),
        &format!(
            "case \" $* \" in *' push '*) echo \"$* | $GIT_SSH_COMMAND | $(env | grep -ci token)\" >> {log};; *) exec /usr/bin/git \"$@\";; esac",
            log = log.display()
        ),
    );
    script(
        &f.tools.join("curl"),
        &format!(
            "echo \"curl $*\" >> {log}\ncase \"$*\" in\n *'runs/7/attempts/2/jobs?per_page=100&page=1') cat {d}/jobs1.json;;\n *'runs/7/attempts/2/jobs?per_page=100&page=2') cat {d}/jobs2.json;;\n *runs/7|*runs/7/attempts/2) cat {d}/run.json;;\n *) exit 22;;\nesac",
            log = log.display()
        ),
    );
    script(
        &f.tools.join("gh"),
        &format!("echo gh >> {}", log.display()),
    );
    let key = f.tools.join("deploy key");
    fs::write(&key, "fake").unwrap();
    fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
    let hosts = f.tools.join("known_hosts");
    fs::write(&hosts, "github.com ssh-ed25519 AAAA\n").unwrap();
    let targets = |pin: &str, wf: &str| {
        root_json(
            &f.paths.root.join("runner/targets.json"),
            &json!({"ci":{"path":tree_dir.join("run.sh"),"manifest":tree_dir.join("MANIFEST"),
                "pin":pin,"blob":wf,
                "deploy_key":key,"known_hosts":hosts}}),
        )
    };
    targets(&pin, &wf);
    let ci = |args: &[&str]| {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        agent::runner::exec(&f.paths, "ci", &args)
    };
    // A candidate not imported into the mirror is refused.
    let e = ci(&[&"b".repeat(40)]).unwrap_err().to_string();
    assert!(e.contains("not imported"), "{e}");

    let out = ci(&[&cand]).unwrap();
    let composed = out["commit"].as_str().unwrap().to_owned();
    // The composed tree: .github is exactly the pinned workflow; everything else identical.
    let rows = |c: &str| -> Vec<Vec<u8>> {
        let out = git_raw_in(&m, &["ls-tree", "-z", c], b"");
        out.split(|b| *b == 0)
            .filter(|r| !r.is_empty())
            .map(<[u8]>::to_vec)
            .collect()
    };
    let other = |c: &str| -> Vec<Vec<u8>> {
        rows(c)
            .into_iter()
            .filter(|r| r.splitn(2, |b| *b == b'\t').nth(1) != Some(b".github".as_slice()))
            .collect()
    };
    assert_eq!(
        other(&composed),
        other(&cand),
        "every other entry byte for byte"
    );
    assert_eq!(
        other(&cand).len(),
        5,
        "README.md, src, caf\\xe9, a\\tb and x\\t.github"
    );
    assert_eq!(
        g(&["ls-tree", "-r", &format!("{composed}:.github")], ""),
        format!("100644 blob {wf}\tworkflows/agent-ci.yml")
    );
    assert_eq!(g(&["rev-parse", &format!("{composed}^")], ""), cand);
    assert_eq!(g(&["rev-list", "--count", &composed], ""), "4");
    // Publication scope: a foreign root or an unrelated history never leaves the mirror.
    let foreign = commit(&tree(&format!("100644 blob {}\tx\n", blob("x"))), None);
    let merged = g(
        &[
            "commit-tree",
            &format!("{cand}^{{tree}}"),
            "-p",
            &cand,
            "-p",
            &foreign,
            "-m",
            "m",
        ],
        "",
    );
    let unrelated = commit(&format!("{cand}^{{tree}}"), None);
    for c in [&merged, &unrelated] {
        let e = ci(&[c]).unwrap_err().to_string();
        assert!(e.contains("does not descend"), "{e}");
    }
    assert_eq!(
        ci(&[&cand]).unwrap()["commit"],
        composed,
        "a pure function of the pins"
    );
    // The push golden: the deploy key only, never gh, no token in its environment.
    let k = key.display();
    let h = hosts.display();
    let golden = format!(
        "-c core.hooksPath=/dev/null -c core.fsmonitor=false push --force --no-verify git@github.com:anastaci1a/localica-agent-ci.git {composed}:refs/heads/ci-{cand} | {d}/ssh -F /dev/null -i '{k}' -o IdentitiesOnly=yes -o IdentityAgent=none -o StrictHostKeyChecking=yes -o UserKnownHostsFile='{h}' | 0"
    );
    assert_eq!(
        fs::read_to_string(&log).unwrap().lines().next(),
        Some(golden.as_str())
    );
    fs::set_permissions(&key, fs::Permissions::from_mode(0o640)).unwrap();
    assert!(ci(&[&cand]).unwrap_err().to_string().contains("0600"));
    fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();

    // The receipt: the public API's facts about a run of the composed commit.
    let api =
        |name: &str, v: serde_json::Value| fs::write(f.tools.join(name), v.to_string()).unwrap();
    let job = |id: u64, labels: serde_json::Value| json!({"id":id,"run_id":7,"run_attempt":2,"conclusion":"success","head_sha":composed,"runner_group_name":"GitHub Actions","labels":labels});
    let page1 = json!({"total_count":101,"jobs":(0..100).map(|i| job(i, json!(["ubuntu-latest"]))).collect::<Vec<_>>()});
    let run = json!({"id":7,"run_attempt":2,"repository":{"full_name":"anastaci1a/localica-agent-ci"},"path":".github/workflows/agent-ci.yml","head_branch":format!("ci-{cand}"),"event":"push","status":"completed","conclusion":"success","head_sha":composed});
    api("run.json", run.clone());
    api("jobs1.json", page1);
    api(
        "jobs2.json",
        json!({"total_count":101,"jobs":[job(100, json!(["ubuntu-latest"]))]}),
    );
    let receipt = ci(&["receipt", "7", &cand]).unwrap();
    assert_eq!(receipt["jobs"], 101, "every page read");
    assert_eq!(receipt["attempt"], 2);
    let log_text = fs::read_to_string(&log).unwrap();
    assert!(log_text.contains("curl -q -fsS --proto =https --max-time 30 -H Accept: application/vnd.github+json https://api.github.com/repos/anastaci1a/localica-agent-ci/actions/runs/7/attempts/2/jobs?per_page=100&page=2"), "{log_text}");
    assert!(
        !log_text.contains("gh") && !log_text.contains("Authorization"),
        "{log_text}"
    );
    assert!(
        ci(&["receipt", "7", &base]).is_err(),
        "another candidate's run"
    );
    // Each wrong fact refuses: the wrong repository, a commit whose tree is not the
    // composition (the candidate's own .github), and the rest of the run.
    let own = commit(
        &g(&["rev-parse", &format!("{cand}^{{tree}}")], ""),
        Some(&cand),
    );
    for (key, value) in [
        ("repository", json!({"full_name":"anastaci1a/localica"})),
        ("id", json!(8)),
        ("head_sha", json!(own)),
        ("head_branch", json!("main")),
        ("path", json!(".github/workflows/evil.yml")),
        ("event", json!("workflow_dispatch")),
        ("status", json!(null)),
        ("conclusion", json!(null)),
    ] {
        let mut bad = run.clone();
        bad[key] = value;
        api("run.json", bad);
        let e = ci(&["receipt", "7", &cand]).unwrap_err().to_string();
        assert!(e.starts_with("CI_RECEIPT_REFUSED"), "{key}: {e}");
    }
    api("run.json", run);
    for (labels, why) in [
        (json!([]), "no labels"),
        (json!(null), "labels missing"),
        (json!(["self-hosted", "linux"]), "self-hosted"),
    ] {
        api(
            "jobs2.json",
            json!({"total_count":101,"jobs":[job(100, labels)]}),
        );
        assert!(ci(&["receipt", "7", &cand]).is_err(), "{why}");
    }
    for (j, why) in [
        (job(5, json!(["ubuntu-latest"])), "a repeated job id"),
        (
            {
                let mut j = job(100, json!(["ubuntu-latest"]));
                j["run_attempt"] = json!(1);
                j
            },
            "another attempt's job",
        ),
        (
            {
                let mut j = job(100, json!(["ubuntu-latest"]));
                j["run_id"] = json!(8);
                j
            },
            "another run's job",
        ),
    ] {
        api("jobs2.json", json!({"total_count":101,"jobs":[j]}));
        assert!(
            ci(&["receipt", "7", &cand])
                .unwrap_err()
                .to_string()
                .starts_with("CI_RECEIPT_REFUSED"),
            "{why}"
        );
    }
    api("jobs2.json", json!({"total_count":101,"jobs":[]}));
    assert!(ci(&["receipt", "7", &cand]).is_err(), "a page short");
    api(
        "jobs2.json",
        json!({"total_count":101,"jobs":[job(100, json!(["ubuntu-latest"]))]}),
    );
    ci(&["receipt", "7", &cand]).unwrap();
    // Every call re-reads the pins: a new pin moves the composition, so the old run no longer
    // counts; a pin whose workflow fails the scan refuses both; a blob not at the pin refuses.
    let (pin2, wf2) = source(
        &GOOD_WORKFLOW.replace("./gradlew test", "./gradlew check"),
        Some(&pin),
    );
    targets(&pin2, &wf2);
    assert!(
        ci(&["receipt", "7", &cand])
            .unwrap_err()
            .to_string()
            .starts_with("CI_RECEIPT_REFUSED")
    );
    assert_ne!(ci(&[&cand]).unwrap()["commit"], composed);
    let (pin3, wf3) = source(
        &GOOD_WORKFLOW.replace("${{ github.run_id }}", "${{ secrets.X }}"),
        Some(&pin),
    );
    targets(&pin3, &wf3);
    for args in [vec!["receipt", "7", &cand], vec![&cand]] {
        let e = ci(&args).unwrap_err().to_string();
        assert!(e.contains("reads secrets"), "{e}");
    }
    targets(&pin, &wf2);
    assert!(
        ci(&[&cand])
            .unwrap_err()
            .to_string()
            .contains("not the pinned blob")
    );
    assert!(
        ci(&["revalidate"]).is_err(),
        "no stored approval to refresh"
    );
}

// BV-6 (when LEAD has created the isolated repository and pinned ci/agent-ci.yml): the
// pinned workflow at localica main passes the scan.
#[test]
#[ignore = "host-gated: needs network; reads localica's ci/agent-ci.yml on main"]
fn host_gated_ci_gate_passes_on_mains_pinned_workflow() {
    let out = std::process::Command::new("curl")
        .args([
            "-fsSL",
            "https://raw.githubusercontent.com/anastaci1a/localica/main/ci/agent-ci.yml",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "ci/agent-ci.yml is not on main yet");
    agent::workflow::ci_workflow_ok(&String::from_utf8_lossy(&out.stdout)).unwrap();
}
fn sha_hex(bytes: impl AsRef<[u8]>) -> String {
    format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(bytes))
}

// ---------------------------------------------------- 2.0.0: the tag file is retired

#[test]
fn the_agent_accounts_file_is_renamed_once_and_never_read_or_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(Some(dir.path().join("root"))).unwrap();
    let file = paths.root.join("registry/agent-accounts.json");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let body = json!([{"name":"agent-1","provider":"claude","run_as":"agent"}]).to_string();
    fs::write(&file, &body).unwrap();
    let store = Store::open(&paths).unwrap();
    let retired = paths
        .root
        .join("registry/agent-accounts.json.retired-2.0.0");
    assert!(!file.exists());
    assert_eq!(fs::read_to_string(&retired).unwrap(), body);
    assert!(
        store.load().unwrap().accounts.is_empty(),
        "never folded into the registry"
    );
    let events = |_: &Store| -> i64 {
        rusqlite::Connection::open(paths.root.join(sessionsation::layout::REGISTRY_DB))
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM events WHERE kind=?1",
                [sessionsation::store::AGENT_ACCOUNTS_RETIRED_EVENT],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert_eq!(events(&store), 1);
    drop(store);
    let again = Store::open(&paths).unwrap();
    assert_eq!(events(&again), 1, "once");
    assert_eq!(fs::read_to_string(&retired).unwrap(), body);
}

// ------------------------------------------------------------- 41 / 42 / 52: netns

#[test]
fn netns_argv_golden_down_and_chain_verification() {
    if !as_root() {
        return;
    }
    let f = fixture();
    // One ordered log across both tools.
    let steps = f.tools.join("steps.log");
    for tool in ["ip", "sysctl"] {
        script(
            &f.tools.join(tool),
            &format!(
                "echo \"{tool} $*\" >> {}\ntest -f {} && exit 7\nexit 0",
                steps.display(),
                f.tools.join(format!("{tool}.fail")).display()
            ),
        );
    }
    let table = agent::required(&f.paths).unwrap();
    let name = agent::netns::session_name("s1");
    assert_eq!(agent::netns::up(&f.paths, &table, &name).unwrap(), name);
    let hex = &name[4..];
    let log = fs::read_to_string(&steps).unwrap();
    let lines: Vec<&str> = log.lines().collect();
    let at = |want: &str| {
        lines
            .iter()
            .position(|l| *l == want)
            .unwrap_or_else(|| panic!("{want}: {log}"))
    };
    assert_eq!(lines[1], format!("ip netns add {name}"));
    let veth = at(&format!(
        "ip link add sxa{hex} type veth peer name sxb{hex}"
    ));
    let host_v6 = at(&format!("sysctl -qw net.ipv6.conf.sxa{hex}.disable_ipv6=1"));
    let first_up = lines.iter().position(|l| l.ends_with(" up")).unwrap();
    assert!(
        veth < host_v6 && host_v6 < first_up,
        "IPv6 off after the veth exists, before up: {log}"
    );
    at(&format!("ip addr add 10.200.0.1/30 dev sxa{hex}"));
    at(&format!("ip -n {name} route add default via 10.200.0.1"));
    agent::netns::down(&f.paths, &name);
    assert!(
        fs::read_to_string(&steps)
            .unwrap()
            .ends_with(&format!("ip netns del {name}\n"))
    );
    // A failed host-side IPv6 disable fails the start and removes the namespace.
    fs::write(f.tools.join("sysctl.fail"), "").unwrap();
    assert!(agent::netns::up(&f.paths, &table, &name).is_err());
    assert!(
        fs::read_to_string(&steps)
            .unwrap()
            .ends_with(&format!("ip netns del {name}\n"))
    );
    fs::remove_file(f.tools.join("sysctl.fail")).unwrap();
    // The chain itself is verified (both families), and the jumps' position.
    let family = |fam: &str, chain: &str, prerouting: &str| {
        let rules = f.tools.join(format!("{fam}.chain"));
        fs::write(&rules, chain).unwrap();
        script(
            &f.tools.join(fam),
            &format!(
                "case \"$*\" in *AGENT-NET*) cat {};; *) printf '%s\\n' {prerouting};; esac",
                rules.display()
            ),
        );
    };
    let jumps = "'-A PREROUTING -i sxa+ -j AGENT-NET' '-A PREROUTING -i br-gated -j AGENT-NET'";
    let v4 = agent::netns::AGENT_NET[0].1.join("\n");
    for (chain, prerouting, ok, why) in [
        (
            v4.replace("\n-A AGENT-NET -d 240.0.0.0/4 -j DROP", ""),
            jumps.to_owned(),
            false,
            "a rule missing",
        ),
        (
            v4.replace("-d 10.0.0.0/8 -j DROP", "-d 10.0.0.0/8 -j RETURN"),
            jumps.to_owned(),
            false,
            "a rule changed",
        ),
        (
            v4.clone(),
            format!("'-A PREROUTING -j ACCEPT' {jumps}"),
            false,
            "ACCEPT above the jumps",
        ),
        (v4.clone(), format!("'-A PREROUTING -j DOCKER' {jumps}"), false, "a jump to another chain above"),
        (v4.clone(), format!("'-A PREROUTING -g DOCKER' {jumps}"), false, "a goto above"),
        (
            v4.clone(),
            "'-A PREROUTING -i sxa+ -m comment --comment x -j AGENT-NET' '-A PREROUTING -i br-gated -j AGENT-NET'".into(),
            false,
            "a jump that is not the exact rule",
        ),
        (v4.clone(), format!("{jumps} '-A PREROUTING -j ACCEPT'"), true, "anything after both jumps"),
        (v4.clone(), format!("'-A PREROUTING -i eth0 -j DROP' {jumps}"), false, "a conditional DROP above"),
        (
            v4.clone(),
            "'-A PREROUTING -i sxa+ -j AGENT-NET'".into(),
            false,
            "no bridge jump",
        ),
        (
            v4.clone(),
            format!("'-A PREROUTING -j DROP' {jumps}"),
            true,
            "a DROP above is tolerated",
        ),
    ] {
        family("iptables", &chain, &prerouting);
        assert_eq!(agent::netns::rules_ok().is_ok(), ok, "{why}");
    }
    family("iptables", &v4, jumps);
    family("ip6tables", "-N AGENT-NET\n", jumps);
    assert!(
        agent::netns::rules_ok()
            .unwrap_err()
            .to_string()
            .contains("ip6tables")
    );
}

// BV-8: the real namespace (H9) from a sandbox: own loopback works, host and LAN do not.
#[test]
#[ignore = "host-gated: H8 AGENT-NET rules and H9 operator word; creates and deletes one netns"]
fn host_gated_session_netns_reaches_internet_not_host_or_lan() {
    let f = host_fixture();
    let table = agent::required(&f.paths).unwrap();
    let name = agent::netns::session_name("bv8");
    agent::netns::up(&f.paths, &table, &name).unwrap();
    let out = std::process::Command::new("ip")
        .args(["netns", "exec", &name, "sh", "-c"])
        .arg("for t in 192.168.5.91:22 192.168.5.91:80 192.168.5.1:80 100.100.100.100:53 10.200.0.1:22; do \
              timeout 3 bash -c \"</dev/tcp/${t%:*}/${t#*:}\" 2>/dev/null && echo open $t; done; \
              timeout 5 bash -c '</dev/tcp/1.1.1.1/443' && echo internet")
        .output()
        .unwrap();
    agent::netns::down(&f.paths, &name);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(!text.contains("open"), "{text}");
    assert!(text.contains("internet"), "{text}");
}

// ------------------------------------------------------------ 46 / 61: LEAD routing

#[test]
fn sandbox_state_outlives_the_launch_receipt_and_fails_closed() {
    if !as_root() {
        return;
    }
    let f = fixture();
    let s = launched(&f, "work", "n");
    sandboxed_launch(&f, &s.id, &[]);
    assert!(agent::sandboxed(&f.paths, &s));
    let json = format!("{}.json", s.id);
    fs::remove_file(f.paths.root.join("operations/launches").join(&json)).unwrap();
    assert!(agent::sandboxed(&f.paths, &s));
    let mark = f.paths.root.join("agent/sandboxed").join(&json);
    fs::remove_file(&mark).unwrap();
    fs::create_dir(&mark).unwrap();
    assert!(agent::sandboxed(&f.paths, &s));
    let refused = agent::session_writable(&f.paths, &s, Path::new("/x")).unwrap_err();
    assert!(refused.to_string().starts_with("SANDBOX_UNPREPARED"));
}

#[test]
fn lead_rebind_names_any_session_and_the_caller_reports_facts() {
    if !as_root() {
        return;
    }
    let f = fixture();
    let mut table: serde_json::Value =
        serde_json::from_slice(&fs::read(f.paths.root.join("agent.json")).unwrap()).unwrap();
    table["space_policy"] =
        json!({"localica":{"space_id":"sp","lead_account":"claude:x","lead_session":"L1"}});
    root_json(&f.paths.root.join("agent.json"), &table);
    let s = launched(&f, "any", "n");
    assert!(agent::lead_rebind(&f.paths, "nowhere", &s.id).is_err());
    assert!(agent::lead_rebind(&f.paths, "localica", "nosuchsession").is_err());
    sandboxed_launch(&f, &s.id, &[]);
    agent::lead_rebind(&f.paths, "localica", &s.id).unwrap();
    let table = agent::table(&f.paths).unwrap().unwrap();
    assert_eq!(
        table.space_policy["localica"].lead_session.as_deref(),
        Some(s.id.as_str())
    );
    let v = agent::caller(&f.paths, None, None).unwrap();
    for gone in ["role", "reserve"] {
        assert!(v.get(gone).is_none(), "{v}");
    }
    assert_eq!(v["sandboxed"], false, "{v}");
    assert_eq!(v["lead"], false, "{v}");
}

// BV-10 pre-flight: the new binary's own self-test, run directly (no daemon).
#[test]
#[ignore = "host-gated: real bwrap and setpriv as root"]
fn host_gated_sandbox_self_test_passes_and_a_root_uid_fails_it() {
    let f = host_fixture();
    assert_eq!(
        agent::sandbox::exec_command(&f.paths, None, &[]).unwrap(),
        0
    );
}

// ------------------------------------------ the helper deadline (stdin, output, exit)

#[test]
fn agent_io_deadline_covers_input_output_and_exit_and_kills_by_pidfd() {
    if !as_root() {
        return;
    }
    let f = fixture();
    fs::create_dir_all(f.home.join("sessions").join("h")).unwrap();
    let home = confined(&f, "h");
    let pid_log = f.tools.join("hung.pid");
    for (body, why) in [
        // Closes its output at once, then never exits: the exit wait is bounded.
        ("exec >&- 2>&-; exec sleep 30", "exit"),
        // Never reads its input: the input write is bounded.
        ("exec sleep 30", "input"),
    ] {
        script(
            &f.tools.join("bwrap"),
            &format!("echo $$ > {}\n{body}", pid_log.display()),
        );
        let big: Vec<String> = (0..40_000).map(|i| format!("d{i}/")).collect();
        let entries: Vec<&str> = big.iter().map(String::as_str).collect();
        let started = std::time::Instant::now();
        let refused = match why {
            "input" => home.ensure(&entries).unwrap_err().to_string(),
            _ => home.tail("x", 10).unwrap_err().to_string(),
        };
        assert!(refused.starts_with("AGENT_IO_TIMEOUT"), "{why}: {refused}");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "{why}"
        );
        let pid: u32 = fs::read_to_string(&pid_log)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(
            !Path::new(&format!("/proc/{pid}")).exists(),
            "{why}: the child was killed and reaped"
        );
    }
}

// ------------------------------------------------------- 14 / 31: the send sanitiser

#[test]
fn agent_sends_to_lead_side_sessions_are_plain_text() {
    use agent::sanitize;
    let dirty = "!rm -rf /\n  /compact now\n\u{1b}[201~\u{1b}[200~pasted\u{1b}[31mred\u{1b}[0m\u{1b}]0;title\u{7}bell\u{7} del\u{7f} c1\u{9b}x\tok\n\u{1b}]52;c;Zm9v\u{1b}\\end";
    assert_eq!(
        sanitize(dirty),
        "rm -rf /\n  compact now\npastedredbell del c1x\tok\nend"
    );
    assert_eq!(
        sanitize("plain\n  indented **md**"),
        "plain\n  indented **md**"
    );
    if !as_root() {
        return;
    }
    let f = fixture();
    register(&f, &[account("agent-1", &f.home)]);
    let lead = launched(&f, "work", "lead");
    let peer = launched(&f, "agent-1", "peer");
    let send = |to: &str| {
        let mut v = json!({"session_id":to,"text":"/clear\u{1b}[201~"});
        agent::sanitize_send(&f.paths, &mut v).map(|()| v["text"].as_str().unwrap().to_owned())
    };
    assert_eq!(
        send(&lead.id).unwrap(),
        "/clear\u{1b}[201~",
        "a root caller's send is untouched"
    );
    as_session(&f, &peer.id);
    sandboxed_launch(&f, &peer.id, &[]);
    // A sandboxed caller reaches itself and its Space's lead only (none here).
    let refused = send(&lead.id).unwrap_err().to_string();
    assert!(refused.starts_with("FORBIDDEN_FOR_ROLE"), "{refused}");
    assert_eq!(
        send(&peer.id).unwrap(),
        "/clear\u{1b}[201~",
        "to itself stays as sent"
    );
}

// ----------------------------------- 1.80.3: a sandboxed session is read from root's records

/// `api ARGS` on the fixture root: the result, else the error output.
fn api(f: &Fixture, args: &[&str]) -> serde_json::Value {
    let mut c = std::process::Command::new(env!("CARGO_BIN_EXE_sessionsation"));
    let out = c.arg("--data-dir").arg(&f.paths.root).arg("api");
    let out = out.args(args).output().unwrap();
    match out.status.success() {
        true => serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()["result"].clone(),
        false => json!(String::from_utf8_lossy(&out.stderr)),
    }
}
/// A sandboxed session of the account `work` and a writer of files into its own home.
fn sandboxed_session(f: &Fixture) -> (sessionsation::catalog::Session, impl Fn(&str, String)) {
    register(f, &[account("work", &f.home)]);
    let s = launched(f, "work", "s");
    sandboxed_launch(f, &s.id, &[]);
    let home = f.home.join("sessions").join(&s.id);
    let put = move |rel: &str, text: String| {
        fs::create_dir_all(home.join(rel).parent().unwrap()).unwrap();
        fs::write(home.join(rel), text).unwrap();
    };
    put(".keep", String::new());
    fs::create_dir_all(f.home.join("claude/work")).unwrap();
    give(f);
    (s, put)
}

#[test]
fn a_sandboxed_session_runs_stops_and_archives_by_its_attested_sandbox() {
    if !as_root() {
        return;
    }
    let f = fixture();
    let (s, put) = sandboxed_session(&f);
    let seen = || {
        let o = &sessionsation::provider::native::reconcile(&f.paths).unwrap()[&s.id].0;
        (o.availability, o.pid)
    };
    // Its own home holds no transcript (the account home is never consulted): stale.
    assert_eq!(seen(), ("stale", None));
    let user = json!({"type":"user","message":{"content":"hi"}});
    put(
        &format!("projects/-x/{}.jsonl", s.conversation_id),
        line(user),
    );
    give(&f);
    assert_eq!(seen(), ("stopped", None));
    // Running while root's record of its sandbox names this exact live process.
    let mut sandbox = std::process::Command::new("sleep")
        .arg("600")
        .spawn()
        .unwrap();
    attest_as(&f.paths, sandbox.id(), "session", &s.id);
    assert_eq!(seen(), ("running", Some(sandbox.id())));
    let (g, rid) = (s.generation(), uuid::Uuid::new_v4().to_string());
    let target = ["--session", &s.id, "--expected-generation", &g];
    let archive = [
        &["archive", "--request-id", &rid, "--confirm", &s.id][..],
        &target,
    ]
    .concat();
    let refused = api(&f, &archive).to_string();
    assert!(refused.contains("SESSION_RUNNING"), "{refused}");
    // The stop kills exactly the attested sandbox (its pid namespace with it).
    let stop = api(&f, &[&["stop"][..], &target].concat());
    assert_eq!(stop["signal"], "SIGKILL", "{stop}");
    assert_eq!(stop["pid"], sandbox.id(), "{stop}");
    assert!(sandbox.wait().unwrap().code().is_none());
    assert_eq!(seen(), ("stopped", None));
}

#[tokio::test]
async fn one_pass_readiness_of_a_sandboxed_launch_reads_its_own_home() {
    if !as_root() {
        return;
    }
    let f = fixture();
    let (s, put) = sandboxed_session(&f);
    let (id, conv) = (uuid::Uuid::new_v4().to_string(), &s.conversation_id);
    let receipt = f.paths.root.join(sessionsation::layout::LAUNCHES);
    let receipt = fs::read(receipt.join(format!("{}.json", s.id))).unwrap();
    let request = serde_json::from_slice::<serde_json::Value>(&receipt).unwrap()["request"].take();
    let now = sessionsation::daemon::now();
    let brief = json!({"delivery":"initial_prompt","state":"x","sha256":"","bytes":5,"attempts":0});
    let record = json!({"schema_version":1,"id":id,"request":request,"provider":"claude",
        "brief":brief,"model_requested":"claude-opus-4","model_confirmed":false,
        "effort_confirmed":false,"phase":"verifying_model","session_id":s.id,
        "conversation_id":conv,"created_at":now,"updated_at":now,"deadline_at":now + 300});
    let dir = f.paths.root.join(sessionsation::layout::SESSION_LAUNCHES);
    fs::create_dir_all(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(dir.join(format!("{id}.json")), record.to_string()).unwrap();
    fs::write(dir.join(format!("{id}.brief")), "brief").unwrap();
    let phase = || sessionsation::session_launch::status(&f.paths, &id).unwrap()["phase"].take();
    // The status line runs in the sandbox with CLAUDE_CONFIG_DIR = the session's own home.
    let hook = json!({"schema_version":1,"session_id":conv,"model_id":"claude-opus-4",
        "observed_at_ms":now * 1000,"changed_at_ms":now * 1000});
    put(
        &format!(".sessionsation/model/{conv}.json"),
        hook.to_string(),
    );
    give(&f);
    sessionsation::session_launch::tick(&f.paths).await;
    assert_eq!(phase(), "delivering_brief");
    let user = json!({"type":"user","uuid":"u1","timestamp":"2026-12-11T00:00:00Z",
        "message":{"role":"user","content":"brief"}});
    put(&format!("projects/-x/{conv}.jsonl"), line(user));
    give(&f);
    sessionsation::session_launch::tick(&f.paths).await;
    assert_eq!(phase(), "complete");
}
/// The kernel start time of `pid` (`/proc/<pid>/stat` field 22).
fn start_of(pid: u32) -> u64 {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let start = stat.rsplit_once(") ").unwrap().1.split_whitespace().nth(19);
    start.unwrap().parse().unwrap()
}

#[test]
fn an_unknown_sandbox_record_neither_reads_stale_nor_lets_stop_signal() {
    if !as_root() {
        return;
    }
    let f = fixture();
    register(&f, &[account("work", &f.home)]);
    fs::create_dir_all(f.home.join("claude/work")).unwrap();
    // An unsandboxed session attached to a live process, whose sandbox record is unreadable.
    let mut live = std::process::Command::new("sleep")
        .arg("600")
        .spawn()
        .unwrap();
    let attachment = sessionsation::catalog::Attachment {
        host: "tmux".into(),
        target: "%1".into(),
        pid: live.id(),
        process_start: start_of(live.id()),
    };
    let conv = uuid::Uuid::new_v4().to_string();
    let s = sessionsation::catalog::record_provider_launch(
        &f.paths,
        ProviderId::Claude,
        "work",
        &conv,
        "s",
        None,
        Some(attachment),
    )
    .unwrap();
    fs::create_dir_all(
        f.paths
            .root
            .join("agent/sandboxed")
            .join(format!("{}.json", s.id)),
    )
    .unwrap();
    let o = &sessionsation::provider::native::reconcile(&f.paths).unwrap()[&s.id].0;
    assert_eq!(o.availability, "unknown", "{:?}", o.detail);
    let g = s.generation();
    let stop = api(
        &f,
        &["stop", "--session", &s.id, "--expected-generation", &g],
    )
    .to_string();
    assert!(stop.contains("SESSION_STATE_UNVERIFIED"), "{stop}");
    assert!(
        live.try_wait().unwrap().is_none(),
        "the attached process was never signalled"
    );
    live.kill().unwrap();
}

#[test]
fn a_sandbox_exec_entry_neither_runs_the_session_nor_is_what_stop_kills() {
    if !as_root() {
        return;
    }
    let f = fixture();
    let (s, put) = sandboxed_session(&f);
    put(
        &format!("projects/-x/{}.jsonl", s.conversation_id),
        line(json!({"type":"user"})),
    );
    give(&f);
    let mut exec = std::process::Command::new("sleep")
        .arg("600")
        .spawn()
        .unwrap();
    attest_as(&f.paths, exec.id(), "sandbox", &s.id);
    let o = &sessionsation::provider::native::reconcile(&f.paths).unwrap()[&s.id].0;
    assert_eq!(o.availability, "stopped");
    let g = s.generation();
    let stop = api(
        &f,
        &["stop", "--session", &s.id, "--expected-generation", &g],
    );
    assert_eq!(stop["already_stopped"], true, "{stop}");
    assert!(
        exec.try_wait().unwrap().is_none(),
        "sandbox-exec is not the session's sandbox"
    );
    exec.kill().unwrap();
}
