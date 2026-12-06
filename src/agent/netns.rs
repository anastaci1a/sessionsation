//! Network namespaces for tagged sessions and account logins (host step H9). Each gets a veth
//! pair `sxa<8 hex>` (host) / `sxb<8 hex>` (inside) on a /30 of 10.200.0.0/16, created down,
//! IPv6 disabled on both ends, then up; its own loopback; NAT out by the host rules (H8).
//! Filtering is the host's `raw PREROUTING` chain `AGENT-NET` (both families), which is
//! checked here, never written: our jump must precede every ACCEPT/RETURN. Any failed `ip`
//! step fails closed.
use super::{Table, io::tool};
use crate::paths::Paths;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Config {}

pub fn session_name(id: &str) -> String {
    format!("ssn-{}", &crate::generation::hex(id)[..8])
}
pub fn account_name(key: &str) -> String {
    format!("ssn-acct-{}", &crate::generation::hex(key)[..8])
}
fn run(tool_name: &str, args: &[&str]) -> Result<String> {
    let out = std::process::Command::new(tool(tool_name))
        .args(args)
        .env_clear()
        .output()
        .with_context(|| format!("SANDBOX_FAILED: {tool_name}"))?;
    ensure!(
        out.status.success(),
        "SANDBOX_FAILED: {tool_name} {}: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}
/// Our `AGENT-NET` jump is in `raw PREROUTING` of both families for the veth prefix, with no
/// ACCEPT or RETURN above it (DROPs above are tolerated).
pub fn rules_ok() -> Result<()> {
    for family in ["iptables", "ip6tables"] {
        let rules = run(family, &["-t", "raw", "-S", "PREROUTING"])?;
        let mut jumped = false;
        for r in rules.lines().filter(|l| l.starts_with("-A PREROUTING")) {
            if r.contains("-i sxa+") && r.contains("-j AGENT-NET") {
                jumped = true;
                break;
            }
            ensure!(
                !(r.ends_with("-j ACCEPT") || r.ends_with("-j RETURN")),
                "RUN_AS_UNPREPARED: {family} raw PREROUTING accepts before AGENT-NET"
            );
        }
        ensure!(
            jumped,
            "RUN_AS_UNPREPARED: no {family} raw PREROUTING AGENT-NET jump (H8)"
        );
    }
    Ok(())
}
fn allocations(paths: &Paths) -> std::path::PathBuf {
    paths.root.join("agent").join("netns.json")
}
/// Create the namespace `name` (replacing a leftover of the same name) and return its name.
pub fn up(paths: &Paths, table: &Table, name: &str) -> Result<String> {
    ensure!(
        table.netns.is_some(),
        "RUN_AS_UNPREPARED: no per-session network (H9)"
    );
    rules_ok()?;
    let path = allocations(paths);
    let _lock = crate::record::lock_exclusive(&path.with_extension("lock"))?;
    let mut all: BTreeMap<String, (u16, i64)> = crate::record::load(&path).unwrap_or_default();
    all.remove(name);
    let k = (0..16384u16)
        .find(|k| !all.values().any(|(v, _)| v == k))
        .context("SANDBOX_FAILED: no free agent subnet")?;
    all.insert(name.to_owned(), (k, crate::timing::now()));
    crate::record::store(&path, &all)?;
    let _ = run("ip", &["netns", "del", name]);
    let hex = &name[name.len() - 8..];
    let (host, inside) = (format!("sxa{hex}"), format!("sxb{hex}"));
    let base = u32::from(k) * 4;
    let ip = |n: u32| format!("10.200.{}.{}", (base + n) >> 8, (base + n) & 255);
    let (gw, me) = (ip(1), ip(2));
    let ipv6 = |dev: &str| format!("net.ipv6.conf.{dev}.disable_ipv6=1");
    let sysctl = tool("sysctl").to_string_lossy().into_owned();
    let steps: [&[&str]; 13] = [
        &["netns", "add", name],
        &[
            "link", "add", &host, "type", "veth", "peer", "name", &inside,
        ],
        &["link", "set", &inside, "netns", name],
        &[
            "netns",
            "exec",
            name,
            &sysctl,
            "-qw",
            &ipv6("all"),
            &ipv6("default"),
            &ipv6(&inside),
        ],
        &[
            "netns",
            "exec",
            name,
            &sysctl,
            "-qw",
            "net.ipv6.conf.lo.disable_ipv6=1",
        ],
        &["addr", "add", &format!("{gw}/30"), "dev", &host],
        &[
            "-n",
            name,
            "addr",
            "add",
            &format!("{me}/30"),
            "dev",
            &inside,
        ],
        &["link", "set", &host, "up"],
        &["-n", name, "link", "set", &inside, "up"],
        &["-n", name, "link", "set", "lo", "up"],
        &["-n", name, "route", "add", "default", "via", &gw],
        &["-n", name, "link", "show", &inside],
        &["link", "show", &host],
    ];
    run("sysctl", &["-qw", &ipv6(&host)]).ok();
    for step in steps {
        if let Err(e) = run("ip", step) {
            down(paths, name);
            return Err(e);
        }
    }
    Ok(name.to_owned())
}
/// Delete the namespace (its veth pair goes with it) and free its subnet.
pub fn down(paths: &Paths, name: &str) {
    let _ = run("ip", &["netns", "del", name]);
    let path = allocations(paths);
    if let Ok(_lock) = crate::record::lock_exclusive(&path.with_extension("lock")) {
        let mut all: BTreeMap<String, (u16, i64)> = crate::record::load(&path).unwrap_or_default();
        if all.remove(name).is_some() {
            let _ = crate::record::store(&path, &all);
        }
    }
}
/// Supervisor pass: remove every namespace whose session sandbox no longer runs (and
/// leftovers in `/run/netns` from before a restart); one being set up (< 2 min) is kept.
pub fn reconcile(paths: &Paths) {
    let fresh = crate::timing::now() - 120;
    let live: Vec<String> = super::attested(paths)
        .into_iter()
        .filter(|a| a.kind == "sandbox")
        .filter_map(|a| a.session.map(|s| session_name(&s)))
        .collect();
    let allocated = crate::record::load::<BTreeMap<String, (u16, i64)>>(&allocations(paths))
        .unwrap_or_default();
    let young = |n: &String| allocated.get(n).is_some_and(|(_, at)| *at > fresh);
    let mut names: Vec<String> = allocated.keys().cloned().collect();
    if let Ok(entries) = std::fs::read_dir("/run/netns") {
        names.extend(
            entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned()),
        );
    }
    for name in names {
        if name.starts_with("ssn-")
            && !name.starts_with("ssn-acct-")
            && !live.contains(&name)
            && !young(&name)
        {
            down(paths, &name);
        }
    }
}
