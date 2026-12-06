//! Root runner and writer (contract 1.77.0). `api exec --target KEY -- ARGS` runs a script from
//! a manifest-pinned tree as root for the attested caller (`GATED_RUN_OWNER_SESSION`), with the
//! caller's descriptors; `api append --target KEY` appends one checked, stamped row to a root
//! table. Both tables are root's (`<root>/runner/{targets,append}.json`); absent ⇒
//! `RUNNER_UNPREPARED`. Arguments are tokens, never paths: no `/` is accepted.
use crate::paths::Paths;
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::BTreeMap, os::unix::fs::MetadataExt, path::PathBuf};

#[derive(Deserialize)]
struct Target {
    path: PathBuf,
    /// `<sha256>  <relative path>` lines; the tree is `tree-<sha256 of this file>`.
    manifest: PathBuf,
    #[serde(default)]
    lead_only: bool,
    /// Each argument equals one entry, or starts with one ending in `*`.
    #[serde(default)]
    allow: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(flatten)]
    ci: Ci,
}
#[derive(Deserialize)]
struct Table {
    file: PathBuf,
    #[serde(default)]
    jsonl: bool,
    max_bytes: usize,
    columns: usize,
    /// Allowed first-column values (kinds) and the column that must be the caller's name.
    kinds: Vec<String>,
    own_name: usize,
}
fn load<T: serde::de::DeserializeOwned>(paths: &Paths, name: &str, key: &str) -> Result<T> {
    let all: BTreeMap<String, Value> = super::read_root_json(&paths.root.join("runner").join(name))
        .context("RUNNER_UNPREPARED")?;
    let v = all
        .get(key)
        .with_context(|| format!("RUNNER_REFUSED: unknown target {key}"))?;
    serde_json::from_value(v.clone()).context("RUNNER_UNPREPARED: bad table entry")
}
/// A forwarded token: `[A-Za-z0-9_.:@=,+-]`, 1-128 characters, never a path.
pub fn token_ok(t: &str) -> bool {
    (1..=128).contains(&t.len())
        && t.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.:@=,+-".contains(&b))
}
fn allowed(allow: &[String], arg: &str) -> bool {
    token_ok(arg)
        && allow.iter().any(|a| match a.strip_suffix('*') {
            Some(prefix) => arg.starts_with(prefix),
            None => a == arg,
        })
}
/// Every file of the pinned tree still hashes as its manifest says, and `program` is one of
/// them (the file executed is a pinned one).
fn verify_tree(manifest: &std::path::Path, program: &std::path::Path) -> Result<()> {
    let mut listed = false;
    let text = std::fs::read_to_string(manifest).context("RUNNER_UNPREPARED: manifest")?;
    let dir = manifest.parent().context("RUNNER_UNPREPARED")?;
    let name = dir.file_name().unwrap_or_default().to_string_lossy();
    ensure!(
        name == format!("tree-{}", crate::generation::hex(&text)),
        "RUNNER_UNPREPARED: the tree is not the manifest's"
    );
    for line in text.lines().filter(|l| !l.is_empty()) {
        let (sha, rel) = line
            .split_once("  ")
            .context("RUNNER_UNPREPARED: manifest line")?;
        ensure!(!rel.contains(".."), "RUNNER_UNPREPARED: manifest path");
        let bytes = crate::layout::open_nofollow(dir.join(rel))
            .and_then(|mut f| {
                let mut b = vec![];
                std::io::Read::read_to_end(&mut f, &mut b).map(|_| b)
            })
            .context("RUNNER_UNPREPARED: tree file")?;
        ensure!(
            crate::generation::hex(&bytes) == sha,
            "RUNNER_UNPREPARED: {rel} changed"
        );
        // raw-path: both are spelled from the same manifest directory
        listed |= dir.join(rel) == program;
    }
    ensure!(
        listed,
        "RUNNER_UNPREPARED: the target is not in its pinned tree"
    );
    Ok(())
}

pub fn exec(paths: &Paths, key: &str, args: &[String]) -> Result<Value> {
    let t: Target = load(paths, "targets.json", key)?;
    let caller = super::caller(paths, None, None)?;
    ensure!(
        !t.lead_only || caller["lead"] == true,
        "FORBIDDEN_FOR_ROLE: {key} is LEAD's"
    );
    ensure!(
        caller["role"] != "unknown",
        "FORBIDDEN_FOR_ROLE: unknown caller"
    );
    for a in args {
        ensure!(allowed(&t.allow, a), "RUNNER_REFUSED: argument {a:?}");
    }
    verify_tree(&t.manifest, &t.path)?;
    if key == "ci" {
        return ci(paths, &t, args);
    }
    let status = std::process::Command::new(&t.path)
        .args(args)
        .env_clear()
        .envs(&t.env)
        .env(
            "GATED_RUN_OWNER_SESSION",
            caller["session"].as_str().unwrap_or(""),
        )
        .env(
            "GATED_RUN_STATE_DIR",
            paths.root.join("runner").join("state"),
        )
        .status()
        .context("RUNNER_UNPREPARED: target")?;
    Ok(json!({"target":key,"status":status.code()}))
}

pub fn append(paths: &Paths, key: &str) -> Result<Value> {
    use std::io::{Read as _, Write as _};
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
    let t: Table = load(paths, "append.json", key)
        .map_err(|e| anyhow::anyhow!("APPEND_UNKNOWN_TARGET: {e:#}"))?;
    let caller = super::caller(paths, None, None)?;
    let session = caller["session"]
        .as_str()
        .context("APPEND_REFUSED: no session")?;
    let name = crate::catalog::find(paths, session)?.name;
    let mut row = String::new();
    std::io::stdin()
        .take(t.max_bytes as u64 + 2)
        .read_to_string(&mut row)?;
    let row = row.strip_suffix('\n').unwrap_or(&row);
    ensure!(row.len() <= t.max_bytes, "APPEND_REFUSED: row too long");
    let bad = |c: char| (c.is_control() && c != '\t') || matches!(c, '\u{2028}' | '\u{2029}');
    ensure!(!row.chars().any(bad), "APPEND_REFUSED: control characters");
    let cols: Vec<String> = match t.jsonl {
        true => serde_json::from_str(row).context("APPEND_REFUSED: not a JSON array")?,
        false => row.split('\t').map(str::to_owned).collect(),
    };
    ensure!(
        cols.len() == t.columns,
        "APPEND_REFUSED: {} columns",
        t.columns
    );
    ensure!(t.kinds.contains(&cols[0]), "APPEND_REFUSED: kind");
    ensure!(
        cols.get(t.own_name) == Some(&name),
        "APPEND_REFUSED: own_name"
    );
    let mut all = cols;
    all.extend([
        session.to_owned(),
        caller["uid"].to_string(),
        crate::timing::now().to_string(),
    ]);
    let line = match t.jsonl {
        true => serde_json::to_string(&all)?,
        false => all.join("\t"),
    };
    let m = std::fs::symlink_metadata(&t.file).context("APPEND_REFUSED: table file")?;
    ensure!(
        m.is_file() && m.uid() == 0,
        "APPEND_REFUSED: not a root file"
    );
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&t.file)?;
    fs2::FileExt::lock_exclusive(&f)?;
    f.write_all(format!("{line}\n").as_bytes())?;
    Ok(json!({"appended":true,"target":key}))
}

// --------------------------------------------------------------------------- CI gate

/// The `ci` target's pins (custody-ci-repo-0825). The trusted workflow is `source_path` at
/// the commit `pin` of `source`, blob `blob`; it runs at `workflow` in the isolated `repo`
/// (no secrets, no self-hosted runners, no consumers). Key, known hosts and mirror default to
/// `<root>/runner/agent-ci-{deploy,known_hosts,.git}`.
#[derive(Deserialize)]
#[serde(default)]
struct Ci {
    repo: String,
    source: String,
    pin: String,
    source_path: String,
    blob: String,
    workflow: String,
    mirror: Option<PathBuf>,
    deploy_key: Option<PathBuf>,
    known_hosts: Option<PathBuf>,
}
impl Default for Ci {
    fn default() -> Self {
        Self {
            repo: "anastaci1a/localica-agent-ci".into(),
            source: "anastaci1a/localica".into(),
            pin: String::new(),
            source_path: "ci/agent-ci.yml".into(),
            blob: String::new(),
            workflow: ".github/workflows/agent-ci.yml".into(),
            mirror: None,
            deploy_key: None,
            known_hosts: None,
        }
    }
}
/// `ci` (LEAD only). `<sha>` pushes the composed commit (see `compose`) to the isolated
/// repository as branch `ci-<sha>` with the deploy key; the push starts the run. `receipt
/// <run id> <sha>` accepts only the public API's facts: that run in the isolated repository at
/// exactly the commit composed now (so its parent is the candidate and its tree the candidate's
/// with the pinned `.github`), on the pinned path, completed successfully, every job (all
/// pages) successful on a GitHub-hosted runner. Both re-read and re-check the pins every call;
/// nothing is approved once and kept. The candidate must already be in the mirror.
fn ci(paths: &Paths, t: &Target, args: &[String]) -> Result<Value> {
    let ci = &t.ci;
    let dir = paths.root.join("runner");
    let m = ci
        .mirror
        .clone()
        .unwrap_or_else(|| dir.join("agent-ci.git"));
    let hex = |s: &str| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit());
    let composed = |cand: &str| -> Result<(String, String)> {
        ensure!(
            hex(&ci.pin) && hex(&ci.blob),
            "RUNNER_UNPREPARED: ci pin and blob"
        );
        git(
            &m,
            &["cat-file", "-e", &format!("{cand}^{{commit}}")],
            None,
            &[],
        )
        .context("RUNNER_UNPREPARED: the candidate is not imported into the CI mirror")?;
        let pin = format!("{}^{{commit}}", ci.pin);
        if git(&m, &["cat-file", "-e", &pin], None, &[]).is_err() {
            let source = format!("https://github.com/{}", ci.source);
            git(&m, &["fetch", "--no-tags", &source, &ci.pin], None, &[])?;
        }
        let at = git(
            &m,
            &["rev-parse", &format!("{}:{}", ci.pin, ci.source_path)],
            None,
            &[],
        )?;
        ensure!(
            at == ci.blob,
            "RUNNER_UNPREPARED: {} at the pin is not the pinned blob",
            ci.source_path
        );
        super::workflow::ci_workflow_ok(&git(&m, &["cat-file", "blob", &ci.blob], None, &[])?)?;
        compose(&m, ci, cand)
    };
    match args {
        [cand] if hex(cand) => {
            let (tree, commit) = composed(cand)?;
            let key = ci
                .deploy_key
                .clone()
                .unwrap_or_else(|| dir.join("agent-ci-deploy"));
            let hosts = ci
                .known_hosts
                .clone()
                .unwrap_or_else(|| dir.join("agent-ci-known_hosts"));
            let meta = std::fs::metadata(&key).context("RUNNER_UNPREPARED: ci deploy key")?;
            ensure!(
                meta.uid() == 0 && meta.mode() & 0o077 == 0 && hosts.is_file(),
                "RUNNER_UNPREPARED: the deploy key must be root's (0600), with known hosts"
            );
            let quote = |p: &std::path::Path| {
                p.to_str()
                    .filter(|s| !s.contains('\''))
                    .map(|s| format!("'{s}'"))
                    .context("RUNNER_UNPREPARED: ci key paths")
            };
            let ssh = format!(
                "{} -F /dev/null -i {} -o IdentitiesOnly=yes -o IdentityAgent=none -o StrictHostKeyChecking=yes -o UserKnownHostsFile={}",
                super::io::tool("ssh").display(),
                quote(&key)?,
                quote(&hosts)?
            );
            let remote = format!("git@github.com:{}.git", ci.repo);
            let refspec = format!("{commit}:refs/heads/ci-{cand}");
            let push = ["push", "--force", "--no-verify", &remote, &refspec];
            git(&m, &push, None, &[("GIT_SSH_COMMAND", &ssh)])?;
            Ok(
                json!({"ci":"pushed","repo":ci.repo,"ref":format!("ci-{cand}"),"commit":commit,"tree":tree}),
            )
        }
        [cmd, run, cand]
            if cmd == "receipt" && hex(cand) && run.bytes().all(|b| b.is_ascii_digit()) =>
        {
            let (_, commit) = composed(cand)?;
            let api =
                |path: &str| public_json(&format!("repos/{}/actions/runs/{run}{path}", ci.repo));
            let r = api("")?;
            let mut jobs = vec![];
            for page in 1.. {
                let p = api(&format!("/jobs?per_page=100&page={page}"))?;
                let (total, got) = (
                    p["total_count"].as_u64(),
                    p["jobs"].as_array().cloned().unwrap_or_default(),
                );
                let done =
                    got.is_empty() || total.is_none_or(|t| jobs.len() + got.len() >= t as usize);
                jobs.extend(got);
                if done {
                    ensure!(
                        total == Some(jobs.len() as u64),
                        "CI_RECEIPT_REFUSED: incomplete job list"
                    );
                    break;
                }
            }
            let hosted = |j: &Value| {
                j["conclusion"] == "success"
                    && j["head_sha"] == commit.as_str()
                    && j["runner_group_name"] == "GitHub Actions"
                    && j["labels"].as_array().is_some_and(|l| {
                        !l.is_empty() && l.iter().all(|l| l.is_string() && l != "self-hosted")
                    })
            };
            ensure!(
                r["repository"]["full_name"] == ci.repo.as_str(),
                "CI_RECEIPT_REFUSED: run {run} is not in {}",
                ci.repo
            );
            ensure!(
                r["head_sha"] == commit.as_str()
                    && r["head_branch"] == format!("ci-{cand}").as_str()
                    && r["path"] == ci.workflow.as_str()
                    && r["event"] == "push"
                    && r["status"] == "completed"
                    && r["conclusion"] == "success"
                    && !jobs.is_empty()
                    && jobs.iter().all(hosted),
                "CI_RECEIPT_REFUSED: run {run} is not a hosted, successful run of {commit}, composed now from {cand}"
            );
            Ok(json!({"ci":"receipt","run":run,"sha":cand,"commit":commit,"jobs":jobs.len()}))
        }
        _ => bail!("RUNNER_REFUSED: ci <sha> | receipt <run> <sha>"),
    }
}
/// The commit CI runs: the candidate's tree with `.github` replaced by the pinned workflow
/// alone (at `workflow`), parent the candidate, a fixed identity and date: a pure function of
/// the candidate and the pins, which a receipt recomputes.
fn compose(m: &std::path::Path, ci: &Ci, cand: &str) -> Result<(String, String)> {
    let mut parts: Vec<&str> = ci.workflow.split('/').collect();
    ensure!(
        parts.len() > 1 && parts[0] == ".github" && !parts.contains(&""),
        "RUNNER_UNPREPARED: ci workflow outside .github"
    );
    let mut entry = format!(
        "100644 blob {}\t{}",
        ci.blob,
        parts.pop().unwrap_or_default()
    );
    while let Some(dir) = parts.pop() {
        let tree = git(
            m,
            &["mktree", "-z"],
            Some(format!("{entry}\0").as_bytes()),
            &[],
        )?;
        entry = format!("040000 tree {tree}\t{dir}");
    }
    let top = git(
        m,
        &["ls-tree", "-z", &format!("{cand}^{{tree}}")],
        None,
        &[],
    )?;
    let mut rows: Vec<&str> = top
        .split('\0')
        .filter(|r| !r.is_empty() && !r.ends_with("\t.github"))
        .collect();
    rows.push(&entry);
    let rows = rows.join("\0") + "\0";
    let tree = git(m, &["mktree", "-z"], Some(rows.as_bytes()), &[])?;
    let who = ["AUTHOR", "COMMITTER"].map(|r| {
        [
            (format!("GIT_{r}_NAME"), "sessionsation ci"),
            (format!("GIT_{r}_EMAIL"), "ci@sessionsation.invalid"),
            (format!("GIT_{r}_DATE"), "@0 +0000"),
        ]
    });
    let who: Vec<(&str, &str)> = who
        .iter()
        .flatten()
        .map(|(k, v)| (k.as_str(), *v))
        .collect();
    let message = format!("ci {cand}");
    let commit = git(
        m,
        &["commit-tree", &tree, "-p", cand, "-m", &message],
        None,
        &who,
    )?;
    Ok((tree, commit))
}
/// Git in the root-owned bare mirror: no hooks, no fsmonitor, no user or system config.
fn git(
    m: &std::path::Path,
    args: &[&str],
    input: Option<&[u8]>,
    env: &[(&str, &str)],
) -> Result<String> {
    use std::{io::Write, process::Stdio};
    let mut child = std::process::Command::new(super::io::tool("git"))
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", m)
        .env("GIT_DIR", m)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .envs(env.iter().copied())
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
        ])
        .args(args)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("RUNNER_UNPREPARED: git")?;
    if let (Some(input), Some(mut stdin)) = (input, child.stdin.take()) {
        stdin.write_all(input)?;
    }
    let out = child.wait_with_output()?;
    ensure!(
        out.status.success(),
        "RUNNER_UNPREPARED: git {}: {}",
        args[0],
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&out.stdout)
        .trim_end_matches('\n')
        .to_owned())
}
/// The GitHub API without credentials: receipts read public facts only.
fn public_json(path: &str) -> Result<Value> {
    let out = std::process::Command::new(super::io::tool("curl"))
        .env_clear()
        .args(["-q", "-fsS", "--proto", "=https", "--max-time", "30"])
        .args(["-H", "Accept: application/vnd.github+json"])
        .arg(format!("https://api.github.com/{path}"))
        .output()
        .context("RUNNER_UNPREPARED: curl")?;
    ensure!(out.status.success(), "RUNNER_UNPREPARED: GET {path}");
    Ok(serde_json::from_slice(&out.stdout)?)
}
