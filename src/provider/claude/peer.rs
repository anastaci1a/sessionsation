//! Claude Code cross-session messaging ("peer messages") for live interactive
//! sessions, and the per-account opt-in that lets them accept such messages.
//!
//! A running session publishes `messagingSocketPath`/`peerProtocol` in its
//! registry entry (`<home>/sessions/<pid>.json`). Sessionsation reads only those
//! fields (never `*.key` files). Inbound acceptance is the account setting
//! `crossSessionInbound`; Sessionsation sets it to `accept` only when the
//! operator enables live steering for that account and removes it again on
//! disable, preserving every other key.
use super::Live;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Map, Value};
use std::{
    fs,
    os::unix::fs::FileTypeExt,
    path::{Path, PathBuf},
};

pub const SETTING: &str = "crossSessionInbound";
pub const ACCEPT: &str = "accept";
pub const PROTOCOL: u64 = 1;
pub const DISABLED: &str = "LIVE_STEERING_DISABLED: inbound peer messages are not accepted by this Claude account; enable with `sessionsation account live-steering claude:<name> --enable`";
pub const NO_ENDPOINT: &str = "PEER_ENDPOINT_UNAVAILABLE: the live Claude session publishes no usable messaging socket (peer protocol 1)";
pub const SOCKET_UNLINKED: &str = "PEER_SOCKET_UNLINKED: the session's messaging socket file was removed (e.g. by elogind removing /run/user/<uid>); resume or restart the session to rebind";

pub fn settings_file(home: &Path) -> PathBuf {
    home.join("settings.json")
}

pub(crate) fn read_settings(home: &Path) -> Result<Option<Map<String, Value>>> {
    read_object(&settings_file(home), "valid JSON")
}
/// A settings file's JSON object (None: no file; blank: empty); `SETTINGS_INVALID` names what
/// it is not (`expected`). Every provider's settings are read this way.
pub(crate) fn read_object(path: &Path, expected: &str) -> Result<Option<Map<String, Value>>> {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).context("SETTINGS_UNREADABLE"),
    };
    ensure!(bytes.len() <= 1024 * 1024, "SETTINGS_TOO_LARGE");
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(Some(Map::new()));
    }
    let invalid = || format!("SETTINGS_INVALID: settings.json is not {expected}");
    match serde_json::from_slice::<Value>(&bytes).with_context(invalid)? {
        Value::Object(map) => Ok(Some(map)),
        _ => bail!("SETTINGS_INVALID: settings.json is not a JSON object"),
    }
}

/// The current value of `crossSessionInbound` (None when absent/unreadable).
pub fn inbound(home: &Path) -> Option<String> {
    read_settings(home)
        .ok()
        .flatten()
        .and_then(|m| m.get(SETTING).and_then(Value::as_str).map(str::to_owned))
}
pub fn enabled(home: &Path) -> bool {
    inbound(home).as_deref() == Some(ACCEPT)
}

/// Outcome of an explicit enable/disable.
#[derive(Debug, PartialEq)]
pub struct Toggle {
    pub changed: bool,
    pub previous: Option<String>,
    pub current: Option<String>,
}

/// Enable sets `crossSessionInbound: "accept"`; disable removes it only when it
/// is `accept` (an operator's own `hold`/`refuse` is left untouched). Every
/// other key is preserved; the file is replaced atomically with its mode kept.
pub fn set(home: &Path, enable: bool) -> Result<Toggle> {
    ensure!(home.is_dir(), "ACCOUNT_HOME_UNAVAILABLE");
    let existing = read_settings(home)?;
    let previous = existing.as_ref().and_then(|m| m.get(SETTING)).map(|v| {
        v.as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| v.to_string())
    });
    let mut map = existing.clone().unwrap_or_default();
    if enable {
        if previous.as_deref() == Some(ACCEPT) {
            return Ok(Toggle {
                changed: false,
                current: previous.clone(),
                previous,
            });
        }
        map.insert(SETTING.into(), Value::String(ACCEPT.into()));
    } else {
        if previous.as_deref() != Some(ACCEPT) {
            return Ok(Toggle {
                changed: false,
                current: previous.clone(),
                previous,
            });
        }
        map.remove(SETTING);
    }
    let mut bytes = serde_json::to_vec_pretty(&Value::Object(map))?;
    bytes.push(b'\n');
    replace(&settings_file(home), &bytes, None)?;
    Ok(Toggle {
        changed: true,
        previous,
        current: enable.then(|| ACCEPT.to_owned()),
    })
}

/// Atomic same-directory replacement keeping the file's mode (0600 when new) and owner; a symlink
/// is refused. `share` (a group id): 0640 in that group, set before the rename.
pub(crate) fn replace(path: &Path, bytes: &[u8], share: Option<u32>) -> Result<()> {
    use std::{
        io::Write,
        os::unix::fs::{MetadataExt as _, PermissionsExt},
    };
    let old = fs::symlink_metadata(path).ok();
    if old.as_ref().is_some_and(|m| m.file_type().is_symlink()) {
        bail!(
            "SETTINGS_IS_SYMLINK: {} is a symlink; edit it manually",
            path.display()
        )
    }
    let mode = match share {
        Some(_) => 0o640,
        None => old
            .as_ref()
            .map_or(0o600, |m| m.permissions().mode() & 0o777),
    };
    let parent = path.parent().context("missing parent")?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.as_file()
        .set_permissions(fs::Permissions::from_mode(mode))?;
    let owner = old.as_ref().map(|m| (m.uid(), m.gid()));
    let done = std::os::unix::fs::fchown(
        tmp.as_file(),
        owner.map(|o| o.0),
        share.or(owner.map(|o| o.1)),
    );
    if share.is_some() {
        done?;
    }
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    fs::File::open(parent)?.sync_all()?;
    Ok(())
}

/// The distinct reason for a registry socket path whose file is gone. Read-only:
/// notes whether the pid still holds a listening unix socket for that path.
fn unlinked_reason(pid: u32, socket: &Path) -> String {
    if still_listening(Path::new("/proc"), pid, socket) {
        format!("{SOCKET_UNLINKED} (the process still listens on the unlinked socket)")
    } else {
        SOCKET_UNLINKED.to_string()
    }
}

fn still_listening(proc: &Path, pid: u32, socket: &Path) -> bool {
    let Ok(table) = fs::read_to_string(proc.join("net/unix")) else {
        return false;
    };
    let want = socket.to_string_lossy();
    let inodes: Vec<&str> = table
        .lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            (f.len() >= 8 && f[7] == want).then_some(f[6])
        })
        .collect();
    let Ok(fds) = fs::read_dir(proc.join(pid.to_string()).join("fd")) else {
        return false;
    };
    fds.flatten().any(|e| {
        fs::read_link(e.path()).is_ok_and(|t| {
            t.to_string_lossy()
                .strip_prefix("socket:[")
                .and_then(|s| s.strip_suffix(']'))
                .is_some_and(|i| inodes.contains(&i))
        })
    })
}

/// The verified messaging endpoint of one live session.
#[derive(Clone, Debug, PartialEq)]
pub struct Endpoint {
    pub pid: u32,
    pub process_start: u64,
    pub session_id: String,
    pub socket: PathBuf,
}

/// Re-read the live session's registry entry and return its messaging socket.
/// The entry must still describe the same verified process and session.
pub fn endpoint(home: &Path, live: &Live) -> Result<Endpoint> {
    let path = home.join("sessions").join(format!("{}.json", live.pid));
    let bytes = super::read_registry(&path).context("PEER_ENDPOINT_UNAVAILABLE")?;
    let v: Value = serde_json::from_slice(&bytes).context("PEER_ENDPOINT_UNAVAILABLE")?;
    let recorded = super::recorded_start(&v);
    ensure!(
        v["pid"].as_u64() == Some(live.pid as u64)
            && v["sessionId"].as_str() == Some(live.session_id.as_str())
            && recorded == Some(live.process_start)
            && crate::proc::identity::alive(live.pid, live.process_start),
        "STALE_TARGET: the live Claude process changed"
    );
    ensure!(
        v["peerProtocol"].as_u64() == Some(PROTOCOL),
        "{NO_ENDPOINT}"
    );
    let socket = v["messagingSocketPath"]
        .as_str()
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .context(NO_ENDPOINT)?;
    match fs::symlink_metadata(&socket) {
        Ok(m) if m.file_type().is_socket() => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            bail!("{}", unlinked_reason(live.pid, &socket))
        }
        _ => bail!("{NO_ENDPOINT}"),
    }
    Ok(Endpoint {
        pid: live.pid,
        process_start: live.process_start,
        session_id: live.session_id.clone(),
        socket,
    })
}

#[cfg(test)]
mod tests;
