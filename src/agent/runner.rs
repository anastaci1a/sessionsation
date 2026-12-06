//! Root runner and writer (contract 1.77.0). `api exec --target KEY -- ARGS` runs a script from
//! a manifest-pinned tree as root for the attested caller (`GATED_RUN_OWNER_SESSION`), with the
//! caller's descriptors; `api append --target KEY` appends one checked, stamped row to a root
//! table. Both tables are root's (`<root>/runner/{targets,append}.json`); absent ⇒
//! `RUNNER_UNPREPARED`. Arguments are tokens, never paths: no `/` is accepted.
use crate::paths::Paths;
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::PathBuf};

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
    /// `ci` only: `owner/repo` and the workflow path on `main`.
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    workflow: Option<String>,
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
/// Every file of the pinned tree still hashes as its manifest says.
fn verify_tree(manifest: &std::path::Path) -> Result<()> {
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
    }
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
    verify_tree(&t.manifest)?;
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

/// `ci` (LEAD only): `revalidate` checks the trusted workflow on `main` and records its blob;
/// `<sha>` dispatches it for that candidate (refused unless the blob is still the one
/// validated); `receipt <run id> <sha>` accepts only a hosted, successful run of that exact
/// workflow blob for that candidate.
fn ci(paths: &Paths, t: &Target, args: &[String]) -> Result<Value> {
    let repo = t.repo.as_deref().context("RUNNER_UNPREPARED: ci repo")?;
    let wf = t
        .workflow
        .as_deref()
        .context("RUNNER_UNPREPARED: ci workflow")?;
    let pin = paths.root.join("runner").join("ci-gate.json");
    let fetch = |r: &str| -> Result<(String, String)> {
        let v: Value =
            serde_json::from_str(&gh(&[&format!("repos/{repo}/contents/{wf}?ref={r}")])?)?;
        let text = base64(v["content"].as_str().unwrap_or_default())?;
        Ok((v["sha"].as_str().unwrap_or_default().to_owned(), text))
    };
    let recorded =
        crate::record::load::<Value>(&pin).and_then(|v| v["blob"].as_str().map(str::to_owned));
    let sha_ok = |s: &str| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit());
    match args {
        [cmd] if cmd == "revalidate" => {
            let (blob, text) = fetch("main")?;
            ci_workflow_ok(&text)?;
            crate::record::store(&pin, &json!({"blob":blob,"at":crate::timing::now()}))?;
            Ok(json!({"ci":"validated","blob":blob}))
        }
        [sha] if sha_ok(sha) => {
            let (blob, _) = fetch("main")?;
            ensure!(
                recorded.as_deref() == Some(blob.as_str()),
                "RUNNER_UNPREPARED: the workflow on main changed or was never validated (api exec --target ci -- revalidate)"
            );
            gh(&[
                "-X",
                "POST",
                &format!(
                    "repos/{repo}/actions/workflows/{}/dispatches",
                    wf.rsplit('/').next().unwrap_or(wf)
                ),
                "-f",
                "ref=main",
                "-f",
                &format!("inputs[sha]={sha}"),
                "-f",
                "inputs[runner]=hosted",
            ])?;
            Ok(json!({"ci":"dispatched","sha":sha,"blob":blob}))
        }
        [cmd, run, sha]
            if cmd == "receipt" && sha_ok(sha) && run.bytes().all(|b| b.is_ascii_digit()) =>
        {
            let r: Value =
                serde_json::from_str(&gh(&[&format!("repos/{repo}/actions/runs/{run}")])?)?;
            let jobs: Value =
                serde_json::from_str(&gh(&[&format!("repos/{repo}/actions/runs/{run}/jobs")])?)?;
            let head = r["head_sha"].as_str().unwrap_or_default();
            let (blob, _) = fetch(head)?;
            let hosted = jobs["jobs"].as_array().is_some_and(|j| {
                !j.is_empty()
                    && j.iter().all(|j| {
                        !j["labels"]
                            .as_array()
                            .is_some_and(|l| l.iter().any(|l| l == "self-hosted"))
                    })
            });
            ensure!(
                r["path"] == wf
                    && r["head_branch"] == "main"
                    && r["event"] == "workflow_dispatch"
                    && r["conclusion"] == "success"
                    && r["display_title"]
                        .as_str()
                        .is_some_and(|t| t.contains(sha.as_str()))
                    && recorded.as_deref() == Some(blob.as_str())
                    && hosted,
                "CI_RECEIPT_REFUSED: run {run} is not a hosted, successful run of the validated workflow for {sha}"
            );
            Ok(json!({"ci":"receipt","run":run,"sha":sha,"blob":blob}))
        }
        _ => bail!("RUNNER_REFUSED: ci revalidate | <sha> | receipt <run> <sha>"),
    }
}
/// G-CI: the workflow binds every check and receipt to the dispatched candidate.
pub fn ci_workflow_ok(text: &str) -> Result<()> {
    let lines: Vec<&str> = text.lines().collect();
    let refuse = |why: &str| anyhow::anyhow!("RUNNER_UNPREPARED: prototype workflow: {why}");
    ensure!(
        text.contains("workflow_dispatch:") && lines.iter().any(|l| l.trim() == "sha:"),
        refuse("no inputs.sha")
    );
    ensure!(
        !text.contains("github.sha"),
        refuse("github.sha used (the dispatch sha, not the candidate)")
    );
    for (i, l) in lines.iter().enumerate() {
        let near = lines[i..(i + 6).min(lines.len())].join("\n");
        if l.contains("actions/checkout") && !near.contains("ref: ${{ inputs.sha }}") {
            return Err(refuse(&format!(
                "checkout without inputs.sha at line {}",
                i + 1
            )));
        }
        if l.contains("runs-on:") && l.contains("self-hosted") && !l.contains("inputs.runner") {
            return Err(refuse(&format!(
                "self-hosted runner not chosen by inputs.runner at line {}",
                i + 1
            )));
        }
        if l.contains("secrets.") && !l.contains("inputs.sha == ''") {
            return Err(refuse(&format!(
                "secret not withheld for a candidate run at line {}",
                i + 1
            )));
        }
    }
    ensure!(
        lines.iter().any(|l| l.starts_with("permissions:")) && !text.contains(": write"),
        refuse("permissions must be read-only")
    );
    Ok(())
}
fn gh(args: &[&str]) -> Result<String> {
    let out = std::process::Command::new(super::io::tool("gh"))
        .arg("api")
        .args(args)
        .output()
        .context("RUNNER_UNPREPARED: gh")?;
    ensure!(
        out.status.success(),
        "RUNNER_UNPREPARED: gh api {}",
        args.join(" ")
    );
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}
fn base64(text: &str) -> Result<String> {
    let mut bits = 0u32;
    let (mut n, mut out) = (0, vec![]);
    for c in text
        .bytes()
        .filter(|c| !c.is_ascii_whitespace() && *c != b'=')
    {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => bail!("RUNNER_UNPREPARED: bad base64"),
        };
        bits = (bits << 6) | u32::from(v);
        n += 6;
        if n >= 8 {
            n -= 8;
            out.push((bits >> n) as u8);
        }
    }
    Ok(String::from_utf8(out)?)
}
