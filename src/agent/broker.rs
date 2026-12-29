//! The agent socket (contract 1.77.0). An agent CLI never opens the data root: it sends its
//! argv and stdio descriptors (`SCM_RIGHTS`) to `<runtime>/agent/socket/control.sock`: a
//! dedicated root 0711 dir holding only that socket, bound read-only into each sandbox (its
//! 0700 parents stay private). The supervisor admits only the agent uid, resolves the caller's
//! session from `attest.json` (kernel pid and start, never the environment), checks the verb
//! against a closed allowlist scoped to that session, then runs the same CLI as a root child
//! with those descriptors, recorded as that session's `forward` before it may run.
use super::Attest;
use crate::{api::Command as C, paths::Paths};
use anyhow::{Context, Result, bail, ensure};
use clap::Parser;
use std::{
    io::{BufRead as _, Write as _},
    os::fd::{AsRawFd, OwnedFd},
    path::PathBuf,
};

pub fn dir(paths: &Paths) -> PathBuf {
    paths.runtime.join("agent").join("socket")
}
/// Forwards running at once; a further caller waits.
const CONCURRENT: usize = 8;
pub fn socket(paths: &Paths) -> PathBuf {
    dir(paths).join("control.sock")
}

/// `sessionsation api …` as the agent parses it.
#[derive(Parser)]
#[command(no_binary_name = true)]
struct Forwarded {
    #[command(subcommand)]
    api: Api,
}
#[derive(clap::Subcommand)]
enum Api {
    Api {
        #[command(subcommand)]
        command: C,
    },
}
/// The closed allowlist: reads of the caller's own session, sends (to itself or its Space's lead,
/// checked at the send), its own `compact --when-idle` and `restart`, and caller.
/// Everything else (launch, accounts, global flags, other sessions) is `FORBIDDEN_FOR_ROLE`.
pub fn admit(argv: &[String], session: &str) -> Result<()> {
    let Ok(Forwarded {
        api: Api::Api { command },
    }) = Forwarded::try_parse_from(argv)
    else {
        bail!("FORBIDDEN_FOR_ROLE: not an allowed api command");
    };
    let own = |s: &str| s == session;
    let ok = match &command {
        C::Capabilities | C::Version | C::Send | C::Caller { .. } => true,
        C::State { watch, cached, .. } => !watch && *cached,
        C::Observe { session, .. } | C::Answer { session, .. } | C::Restart { session, .. } => {
            own(session)
        }
        C::Session {
            session: Some(s),
            action: None,
            ..
        } => own(s),
        C::Session {
            action:
                Some(crate::api::SessionAction::Compact {
                    session,
                    when_idle: true,
                    ..
                }),
            ..
        } => own(session),
        C::Events {
            session: Some(s),
            wait,
            ..
        } => own(s) && *wait == 0,
        _ => false,
    };
    ensure!(ok, "FORBIDDEN_FOR_ROLE: not allowed for an agent session");
    Ok(())
}

/// Serve the agent socket (only while `agent.json` exists).
pub async fn serve(paths: Paths) -> Result<()> {
    let (_, user) = super::principal(&paths)?;
    use std::os::unix::fs::PermissionsExt as _;
    let dir = dir(&paths);
    let _ = std::fs::remove_dir_all(&dir);
    crate::paths::private_dir(dir.parent().context("socket parent")?)?;
    std::fs::create_dir(&dir)?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o711))?;
    let listener = tokio::net::UnixListener::bind(socket(&paths))?;
    std::fs::set_permissions(socket(&paths), std::fs::Permissions::from_mode(0o666))?;
    let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(CONCURRENT));
    loop {
        let (stream, _) = listener.accept().await?;
        let Ok(cred) = stream.peer_cred() else {
            continue;
        };
        if cred.uid() != user.uid {
            continue;
        }
        // The caller's identity is taken at accept, before any read: pid, start and session.
        let pid = cred.pid().unwrap_or(0) as u32;
        let peer = crate::proc::identity::start_time(pid).ok().map(|start| {
            let session = super::attested_session(&paths, pid);
            (pid, start, session)
        });
        let (paths, stream) = (paths.clone(), stream.into_std()?);
        let slot = slots.clone().acquire_owned().await?;
        tokio::task::spawn_blocking(move || {
            let _slot = slot;
            let status = forward(&paths, &stream, peer).unwrap_or_else(|e| {
                eprintln!("{}", super::envelope(&e));
                1
            });
            let _ = (&stream).write_all(format!("{{\"status\":{status}}}\n").as_bytes());
        });
    }
}
type Peer = Option<(u32, u64, Option<String>)>;
fn forward(paths: &Paths, stream: &std::os::unix::net::UnixStream, peer: Peer) -> Result<i32> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(std::time::Duration::from_secs(10)))?;
    let mut buf = vec![0u8; 65536];
    let (n, fds) = super::recv_fds(stream.as_raw_fd(), &mut buf, 3)?;
    let mut argv: Vec<String> = serde_json::from_slice(&buf[..n])?;
    let [stdin, stdout, stderr]: [OwnedFd; 3] = fds
        .try_into()
        .map_err(|_| anyhow::anyhow!("BROKER_PROTOCOL: three descriptors"))?;
    // The caller was resolved at accept; it must still be the same process now.
    let (pid, start, session) = peer.context("FORBIDDEN_FOR_ROLE: unknown caller")?;
    let session = session
        .filter(|_| crate::proc::identity::same(pid, start))
        .context("FORBIDDEN_FOR_ROLE: unknown caller")?;
    if let Err(e) = admit(&argv, &session) {
        writeln!(std::fs::File::from(stderr), "{}", super::envelope(&e))?;
        return Ok(1);
    }
    // `caller` with no pid describes the agent process that asked, not this root forward.
    if let Ok(Forwarded {
        api:
            Api::Api {
                command:
                    C::Caller {
                        pid: None,
                        start: None,
                    },
            },
    }) = Forwarded::try_parse_from(&argv)
    {
        argv.extend([
            "--pid".into(),
            pid.to_string(),
            "--start".into(),
            start.to_string(),
        ]);
    }
    let exe = super::io::exe()?;
    let (gate_r, gate_w) = super::pipe("gate pipe")?;
    let mut child = std::process::Command::new(&exe);
    child
        .args(["exec-gate", "--"])
        .arg(&exe)
        .arg("--data-dir")
        .arg(&paths.root)
        .args(&argv)
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .current_dir("/")
        .stdin(std::fs::File::from(stdin))
        .stdout(std::fs::File::from(stdout))
        .stderr(std::fs::File::from(stderr));
    super::io::pass_test_env(&mut child);
    super::dup_into(&mut child, vec![(gate_r.as_raw_fd(), 3)]);
    let mut child = child.spawn()?;
    drop(gate_r);
    let start = crate::proc::identity::start_time(child.id())?;
    let recorded = Attest {
        pid: child.id(),
        start,
        kind: "forward".into(),
        session: Some(session),
        pid_ns: None,
    };
    if super::attest(paths, recorded).is_ok() {
        // SAFETY: one byte to the gate we own.
        unsafe { libc::write(gate_w.as_raw_fd(), b"g".as_ptr().cast(), 1) };
    }
    drop(gate_w);
    let status = child.wait()?;
    super::unattest(paths, child.id(), start);
    Ok(status.code().unwrap_or(1))
}

/// Client mode: a non-root CLI with `SESSIONSATION_AGENT_SOCKET` forwards argv and stdio (not `provider-hook`).
pub fn client(args: &[String]) -> Option<i32> {
    let socket = std::env::var_os("SESSIONSATION_AGENT_SOCKET")?;
    // SAFETY: geteuid has no failure mode.
    if unsafe { libc::geteuid() } == 0 || args.get(1).is_some_and(|a| a == "provider-hook") {
        return None;
    }
    let run = || -> Result<i32> {
        let stream = std::os::unix::net::UnixStream::connect(&socket)
            .context("BROKER_UNREACHABLE: the agent socket does not answer")?;
        let argv = serde_json::to_vec(&args[1..])?;
        super::send_fds(stream.as_raw_fd(), &argv, &[0, 1, 2])?;
        let mut line = String::new();
        std::io::BufReader::new(&stream).read_line(&mut line)?;
        let v: serde_json::Value = serde_json::from_str(&line).context("BROKER_UNREACHABLE")?;
        Ok(v["status"].as_i64().unwrap_or(1) as i32)
    };
    Some(run().unwrap_or_else(|e| {
        eprintln!("{}", super::envelope(&e));
        1
    }))
}
