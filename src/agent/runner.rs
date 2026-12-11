//! Root runner (contract 1.77.0, reworked in 2.0.0). `api exec --target KEY -- ARGS`
//! runs a root-owned program for the attested caller: one regex per argument (whole-argument
//! match), cleared environment, own process group with a timeout, a rate limit per calling
//! session and target. The table is root's (`<root>/runner/targets.json`); absent ⇒
//! `RUNNER_UNPREPARED`.
use crate::paths::Paths;
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    os::{fd::AsRawFd as _, unix::fs::MetadataExt},
    path::PathBuf,
};

#[derive(Deserialize)]
struct Target {
    path: PathBuf,
    /// One regex per positional argument (the count must match); `ci` takes its own tokens.
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    /// `<sha256>  <relative path>` lines; the tree is `tree-<sha256 of this file>`. Optional
    /// only when `path` and every ancestor are root-owned and not group/other-writable.
    #[serde(default)]
    manifest: Option<PathBuf>,
    #[serde(default)]
    timeout_s: Option<u64>,
    #[serde(default)]
    per_hour: Option<u32>,
    /// Fields of the retired gates: an entry still carrying one is refused, not opened to all.
    #[serde(default)]
    lead_only: Option<Value>,
    #[serde(default)]
    allow: Option<Value>,
    #[serde(flatten)]
    ci: Ci,
}
fn load<T: serde::de::DeserializeOwned>(paths: &Paths, name: &str, key: &str) -> Result<T> {
    let all: BTreeMap<String, Value> = super::read_root_json(&paths.root.join("runner").join(name))
        .context("RUNNER_UNPREPARED")?;
    let v = all
        .get(key)
        .with_context(|| format!("RUNNER_REFUSED: unknown target {key}"))?;
    serde_json::from_value(v.clone()).context("RUNNER_UNPREPARED: bad table entry")
}
/// Each argument matches its pattern as a whole (`^(?:re)$`, whatever anchors it has); `ci`
/// takes `<sha>` or `receipt <run> <sha>`, tokens of `[A-Za-z0-9_.:@=,+-]`.
fn check_args(t: &Target, key: &str, args: &[String]) -> Result<()> {
    let patterns: Vec<&str> = match key {
        "ci" => vec![r"[A-Za-z0-9_.:@=,+-]{1,128}"; args.len()],
        _ => t.args.iter().map(String::as_str).collect(),
    };
    ensure!(
        patterns.len() == args.len(),
        "RUNNER_REFUSED: {key} takes {} arguments",
        patterns.len()
    );
    for (a, re) in args.iter().zip(patterns) {
        let re = regex::Regex::new(&format!("^(?:{re})$"))
            .map_err(|_| anyhow::anyhow!("RUNNER_UNPREPARED: bad argument pattern"))?;
        ensure!(re.is_match(a), "RUNNER_REFUSED: argument {a:?}");
    }
    Ok(())
}
/// `path` is a regular file, and it and every ancestor directory are root-owned and not
/// group/other-writable, with no symlink anywhere (the stand-in for a pinned manifest).
fn root_owned_chain(path: &std::path::Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt as _;
    let bad = || {
        anyhow::anyhow!(
            "RUNNER_UNPREPARED: {} is not a root-owned path",
            path.display()
        )
    };
    ensure!(path.is_absolute(), "RUNNER_UNPREPARED: relative program");
    let mut at = PathBuf::new();
    let total = path.components().count();
    for (i, part) in path.components().enumerate() {
        at.push(part);
        let m = std::fs::symlink_metadata(&at).map_err(|_| bad())?;
        let typed = if i + 1 == total {
            m.is_file()
        } else {
            m.is_dir()
        };
        ensure!(typed && m.uid() == 0 && m.mode() & 0o022 == 0, bad());
    }
    Ok(())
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
    ensure!(
        t.lead_only.is_none() && t.allow.is_none(),
        "RUNNER_UNPREPARED: {key} carries lead_only or allow (retired); use args"
    );
    let caller = super::caller(paths, None, None)?;
    let session = caller["session"]
        .as_str()
        .context("FORBIDDEN_FOR_ROLE: unknown caller")?;
    check_args(&t, key, args)?;
    match &t.manifest {
        Some(m) => verify_tree(m, &t.path)?,
        None => root_owned_chain(&t.path)?,
    }
    rate_limit(paths, session, key, t.per_hour.unwrap_or(30))?;
    if key == "ci" {
        return ci(paths, &t, args);
    }
    let name = crate::catalog::find(paths, session)?.name;
    use std::os::unix::process::CommandExt as _;
    let mut command = std::process::Command::new(&t.path);
    command
        .args(args)
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .envs(&t.env)
        .env("GATED_RUN_OWNER_SESSION", session)
        .env("GATED_RUN_OWNER_NAME", name)
        .env(
            "GATED_RUN_STATE_DIR",
            paths.root.join("runner").join("state"),
        )
        .current_dir("/")
        .stdin(std::process::Stdio::null())
        .process_group(0);
    crate::background::no_inherited_fds(&mut command);
    let mut child = command.spawn().context("RUNNER_UNPREPARED: target")?;
    let deadline = std::time::Instant::now()
        + std::time::Duration::from_secs(t.timeout_s.unwrap_or(60).clamp(1, 600));
    // The group dies with the run, however it ended: no root grandchild is left behind.
    let kill_group = |child: &std::process::Child| {
        // SAFETY: kill of the child's own process group (it leads it).
        unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
    };
    let waited = match crate::proc::identity::Pidfd::open(child.id()) {
        Ok(fd) => super::io::wait_ready(fd.as_raw_fd(), libc::POLLIN, deadline),
        Err(e) => {
            kill_group(&child);
            let _ = child.wait();
            bail!("RUNNER_REFUSED: {key} could not be supervised: {e}");
        }
    };
    kill_group(&child);
    let status = child.wait()?;
    ensure!(waited.is_ok(), "RUNNER_TIMEOUT: {key} ran past its timeout");
    Ok(json!({"target":key,"status":status.code()}))
}
/// At most `per_hour` runs of `key` per calling session in any hour (`runner/state`).
fn rate_limit(paths: &Paths, session: &str, key: &str, per_hour: u32) -> Result<()> {
    let dir = paths.root.join("runner").join("state");
    crate::paths::private_dir(&dir)?;
    let file = dir.join(format!(
        "rate-{}.json",
        &crate::generation::hex(format!("{session}\0{key}"))[..24]
    ));
    crate::record::edit(&file, |runs: &mut Vec<i64>| {
        let now = crate::timing::now();
        runs.retain(|at| now - at < 3600);
        ensure!(
            runs.len() < per_hour as usize,
            "RUNNER_RATE_LIMITED: {key} ran {per_hour} times in the last hour for this session (retry later)"
        );
        runs.push(now);
        Ok(())
    })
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
        // Publication scope: only history of the source's main at the pin leaves the mirror.
        let roots = |c: &str| -> Result<std::collections::BTreeSet<String>> {
            let out = git(&m, &["rev-list", "--max-parents=0", c], None, &[])?;
            Ok(out.lines().map(str::to_owned).collect())
        };
        ensure!(
            roots(cand)?.is_subset(&roots(&ci.pin)?)
                && git(&m, &["merge-base", cand, &ci.pin], None, &[]).is_ok(),
            "RUNNER_REFUSED: {cand} does not descend from {} at the pin",
            ci.source
        );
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
            // One attempt: its metadata and its jobs, every page bound to the run and attempt.
            let id: u64 = run.parse().context("RUNNER_REFUSED: run id")?;
            let attempt = api("")?["run_attempt"]
                .as_u64()
                .context("CI_RECEIPT_REFUSED: no run attempt")?;
            let at = format!("/attempts/{attempt}");
            let r = api(&at)?;
            let mut jobs = vec![];
            for page in 1.. {
                let p = api(&format!("{at}/jobs?per_page=100&page={page}"))?;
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
            let mut ids = std::collections::BTreeSet::new();
            ensure!(
                jobs.iter()
                    .all(|j| j["id"].as_u64().is_some_and(|i| ids.insert(i))),
                "CI_RECEIPT_REFUSED: job ids missing or repeated"
            );
            let hosted = |j: &Value| {
                j["conclusion"] == "success"
                    && j["run_id"] == id
                    && j["run_attempt"] == attempt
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
                r["id"] == id
                    && r["run_attempt"] == attempt
                    && r["head_sha"] == commit.as_str()
                    && r["head_branch"] == format!("ci-{cand}").as_str()
                    && r["path"] == ci.workflow.as_str()
                    && r["event"] == "push"
                    && r["status"] == "completed"
                    && r["conclusion"] == "success"
                    && !jobs.is_empty()
                    && jobs.iter().all(hosted),
                "CI_RECEIPT_REFUSED: run {run} is not a hosted, successful run of {commit}, composed now from {cand}"
            );
            Ok(
                json!({"ci":"receipt","run":run,"attempt":attempt,"sha":cand,"commit":commit,"jobs":jobs.len()}),
            )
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
    // Raw records (`<mode> <type> <oid>\t<name>`, names in any bytes): the name is all after
    // the first tab, and only the exact name `.github` is replaced.
    let records = |tree: &str| -> Result<Vec<Vec<u8>>> {
        let out = git_raw(m, &["ls-tree", "-z", tree], None, &[])?;
        Ok(out
            .split(|b| *b == 0)
            .filter(|r| !r.is_empty())
            .map(<[u8]>::to_vec)
            .collect())
    };
    let github = |r: &[u8]| r.splitn(2, |b| *b == b'\t').nth(1) == Some(b".github".as_slice());
    let kept: Vec<Vec<u8>> = records(&format!("{cand}^{{tree}}"))?
        .into_iter()
        .filter(|r| !github(r))
        .collect();
    let mut input = vec![];
    for r in kept.iter().map(Vec::as_slice).chain([entry.as_bytes()]) {
        input.extend_from_slice(r);
        input.push(0);
    }
    let tree = git(m, &["mktree", "-z"], Some(&input), &[])?;
    // Byte for byte: the composed tree is the candidate's other entries and the pinned one.
    let (pinned, rest): (Vec<_>, Vec<_>) = records(&tree)?.into_iter().partition(|r| github(r));
    ensure!(
        rest == kept && pinned == [entry.as_bytes()],
        "RUNNER_REFUSED: the composed tree differs from the candidate outside .github"
    );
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
/// Git output as text (object ids, refs, the workflow): refused unless UTF-8.
fn git(
    m: &std::path::Path,
    args: &[&str],
    input: Option<&[u8]>,
    env: &[(&str, &str)],
) -> Result<String> {
    let out = String::from_utf8(git_raw(m, args, input, env)?)
        .context("RUNNER_UNPREPARED: git output is not text")?;
    Ok(out.trim_end_matches('\n').to_owned())
}
/// Git in the root-owned bare mirror: no hooks, no fsmonitor, no user or system config.
fn git_raw(
    m: &std::path::Path,
    args: &[&str],
    input: Option<&[u8]>,
    env: &[(&str, &str)],
) -> Result<Vec<u8>> {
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
    Ok(out.stdout)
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
