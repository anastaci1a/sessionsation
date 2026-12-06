//! Network namespaces for tagged sessions and account logins (host step H9). Each gets a veth
//! pair `sxa<8 hex>` (host) / `sxb<8 hex>` (inside) on a /30 of 10.200.0.0/16, created down,
//! IPv6 disabled on both ends, then up; its own loopback; NAT out by the host rules (H8).
//! Filtering is the host's `raw` chain `AGENT-NET` (both families), checked here against the
//! exact expected rules, never written; PREROUTING must jump to it before any ACCEPT/RETURN.
//! Any failed step fails closed.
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
/// The exact `raw AGENT-NET` chain (host step H8) per family, as `-S` prints it: DNS to the
/// LAN resolver, then every non-unicast, private, link-local, multicast and reserved
/// destination dropped (IPv4); everything dropped (IPv6).
pub const AGENT_NET: [(&str, &[&str]); 2] = [
    (
        "iptables",
        &[
            "-N AGENT-NET",
            "-A AGENT-NET -d 192.168.5.1/32 -p udp -m udp --dport 53 -j RETURN",
            "-A AGENT-NET -d 192.168.5.1/32 -p tcp -m tcp --dport 53 -j RETURN",
            "-A AGENT-NET -m addrtype ! --dst-type UNICAST -j DROP",
            "-A AGENT-NET -d 0.0.0.0/8 -j DROP",
            "-A AGENT-NET -d 10.0.0.0/8 -j DROP",
            "-A AGENT-NET -d 172.16.0.0/12 -j DROP",
            "-A AGENT-NET -d 192.168.0.0/16 -j DROP",
            "-A AGENT-NET -d 100.64.0.0/10 -j DROP",
            "-A AGENT-NET -d 169.254.0.0/16 -j DROP",
            "-A AGENT-NET -d 224.0.0.0/4 -j DROP",
            "-A AGENT-NET -d 240.0.0.0/4 -j DROP",
        ],
    ),
    ("ip6tables", &["-N AGENT-NET", "-A AGENT-NET -j DROP"]),
];
/// In both families the chain is exactly [`AGENT_NET`], and `raw PREROUTING` holds the two
/// exact jumps to it (session veths, gated bridge) before any rule but `-A PREROUTING -j DROP`.
pub fn rules_ok() -> Result<()> {
    for (family, chain) in AGENT_NET {
        let rules = run(family, &["-t", "raw", "-S", "AGENT-NET"])?;
        let words = |l: &str| l.split_whitespace().collect::<Vec<_>>().join(" ");
        let found: Vec<String> = rules.lines().map(words).filter(|l| !l.is_empty()).collect();
        ensure!(
            found == chain.iter().map(|l| words(l)).collect::<Vec<_>>(),
            "RUN_AS_UNPREPARED: {family} raw AGENT-NET is not the expected chain (H8)"
        );
        // Before both exact ingress jumps, PREROUTING may only hold the unconditional
        // `-A PREROUTING -j DROP`: any other rule (a match, a verdict, a jump or a goto) is an
        // unverified control transfer.
        let mut want: Vec<String> = ["-i sxa+", "-i br-gated"]
            .map(|i| format!("-A PREROUTING {i} -j AGENT-NET"))
            .to_vec();
        let rules = run(family, &["-t", "raw", "-S", "PREROUTING"])?;
        for r in rules
            .lines()
            .map(words)
            .filter(|r| r.starts_with("-A PREROUTING"))
        {
            if want.is_empty() {
                break;
            }
            match want.iter().position(|w| *w == r) {
                Some(i) => drop(want.remove(i)),
                None => ensure!(
                    r == "-A PREROUTING -j DROP",
                    "RUN_AS_UNPREPARED: {family} raw PREROUTING transfers control before AGENT-NET: {r}"
                ),
            }
        }
        ensure!(
            want.is_empty(),
            "RUN_AS_UNPREPARED: no {family} raw PREROUTING AGENT-NET jump (H8)"
        );
    }
    Ok(())
}
/// A live namespace of this name (`sandbox-exec` joins a running session's, never recreates it).
pub fn exists(name: &str) -> bool {
    std::path::Path::new("/run/netns").join(name).exists()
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
    let k = crate::record::edit(
        &allocations(paths),
        |all: &mut BTreeMap<String, (u16, i64)>| {
            all.remove(name);
            let k = (0..16384u16)
                .find(|k| !all.values().any(|(v, _)| v == k))
                .context("SANDBOX_FAILED: no free agent subnet")?;
            all.insert(name.to_owned(), (k, crate::timing::now()));
            Ok(k)
        },
    )?;
    let _ = run("ip", &["netns", "del", name]);
    let hex = &name[name.len() - 8..];
    let (host, inside) = (format!("sxa{hex}"), format!("sxb{hex}"));
    let base = u32::from(k) * 4;
    let ip = |n: u32| format!("10.200.{}.{}", (base + n) >> 8, (base + n) & 255);
    let (gw, me) = (ip(1), ip(2));
    let ipv6 = |dev: &str| format!("net.ipv6.conf.{dev}.disable_ipv6=1");
    // IPv6 goes off on both ends after the veth exists and before any link is up.
    const STEPS: [&str; 14] = [
        "ip netns add {ns}",
        "ip link add {host} type veth peer name {in}",
        "sysctl -qw {v6:host}",
        "ip link set {in} netns {ns}",
        "ip netns exec {ns} {sysctl} -qw {v6:all} {v6:default} {v6:in}",
        "ip netns exec {ns} {sysctl} -qw net.ipv6.conf.lo.disable_ipv6=1",
        "ip addr add {gw}/30 dev {host}",
        "ip -n {ns} addr add {me}/30 dev {in}",
        "ip link set {host} up",
        "ip -n {ns} link set {in} up",
        "ip -n {ns} link set lo up",
        "ip -n {ns} route add default via {gw}",
        "ip -n {ns} link show {in}",
        "ip link show {host}",
    ];
    let vars = [
        ("{ns}", name.to_owned()),
        ("{host}", host.clone()),
        ("{in}", inside.clone()),
        ("{gw}", gw),
        ("{me}", me),
        ("{sysctl}", tool("sysctl").to_string_lossy().into_owned()),
        ("{v6:all}", ipv6("all")),
        ("{v6:default}", ipv6("default")),
        ("{v6:in}", ipv6(&inside)),
        ("{v6:host}", ipv6(&host)),
    ];
    for step in STEPS {
        // Substituted per token, so a tool path with spaces stays one argument.
        let sub = |t: &str| vars.iter().fold(t.to_owned(), |t, (k, v)| t.replace(k, v));
        let argv: Vec<String> = step.split(' ').map(sub).collect();
        let (tool_name, args) = argv.split_first().context("step")?;
        if let Err(e) = run(
            tool_name,
            &args.iter().map(String::as_str).collect::<Vec<_>>(),
        ) {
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
