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

/// `ci` (LEAD only): `revalidate` checks the trusted workflow on `main` and records its blob.
/// `<sha>` dispatches it at the tag `ci-<sha>` (created at the candidate, never moved) while
/// the workflow there and on main is the recorded blob. `receipt <run id> <sha>` accepts only
/// the GitHub API's own facts: that run at exactly `sha`, the recorded workflow path and blob,
/// completed successfully, every job (all pages) successful on a GitHub-hosted runner. A missing
/// field refuses. Read-only permissions and withheld secrets are properties of the pinned blob.
fn ci(paths: &Paths, t: &Target, args: &[String]) -> Result<Value> {
    let repo = t.repo.as_deref().context("RUNNER_UNPREPARED: ci repo")?;
    let wf = t
        .workflow
        .as_deref()
        .context("RUNNER_UNPREPARED: ci workflow")?;
    let pin = paths.root.join("runner").join("ci-gate.json");
    let fetch = |r: &str| -> Result<(String, String)> {
        let v = gh_json(&format!("repos/{repo}/contents/{wf}?ref={r}"))?;
        let text = base64(v["content"].as_str().unwrap_or_default())?;
        Ok((v["sha"].as_str().unwrap_or_default().to_owned(), text))
    };
    let recorded =
        crate::record::load::<Value>(&pin).and_then(|v| v["blob"].as_str().map(str::to_owned));
    let pinned =
        |r: &str| Ok::<_, anyhow::Error>(recorded.is_some() && Some(fetch(r)?.0) == recorded);
    let sha_ok = |s: &str| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit());
    match args {
        [cmd] if cmd == "revalidate" => {
            let (blob, text) = fetch("main")?;
            ci_workflow_ok(&text)?;
            crate::record::store(&pin, &json!({"blob":blob,"at":crate::timing::now()}))?;
            Ok(json!({"ci":"validated","blob":blob}))
        }
        [sha] if sha_ok(sha) => {
            ensure!(
                pinned("main")? && pinned(sha)?,
                "RUNNER_UNPREPARED: the workflow on main changed or was never validated (api exec --target ci -- revalidate)"
            );
            // The run's ref is the tag naming the candidate, created at it once and never moved:
            // the workflow checks out its own head, which the receipt then reads from the API.
            let tag = format!("ci-{sha}");
            let at = |t: &str| gh_json(&format!("repos/{repo}/git/ref/tags/{t}")).ok();
            if at(&tag).is_none() {
                let (r, s) = (format!("ref=refs/tags/{tag}"), format!("sha={sha}"));
                gh(&[
                    "-X",
                    "POST",
                    &format!("repos/{repo}/git/refs"),
                    "-f",
                    &r,
                    "-f",
                    &s,
                ])?;
            }
            ensure!(
                at(&tag).is_some_and(|t| t["object"]["sha"] == sha.as_str()),
                "RUNNER_REFUSED: tag {tag} does not name {sha}"
            );
            let id = wf.rsplit('/').next().unwrap_or(wf);
            let path = format!("repos/{repo}/actions/workflows/{id}/dispatches");
            gh(&["-X", "POST", &path, "-f", &format!("ref={tag}")])?;
            Ok(json!({"ci":"dispatched","ref":tag,"sha":sha,"blob":recorded}))
        }
        [cmd, run, sha]
            if cmd == "receipt" && sha_ok(sha) && run.bytes().all(|b| b.is_ascii_digit()) =>
        {
            let r = gh_json(&format!("repos/{repo}/actions/runs/{run}"))?;
            let mut jobs = vec![];
            for page in 1.. {
                let p = gh_json(&format!(
                    "repos/{repo}/actions/runs/{run}/jobs?per_page=100&page={page}"
                ))?;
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
                    && j["head_sha"] == sha.as_str()
                    && j["runner_group_name"] == "GitHub Actions"
                    && j["labels"].as_array().is_some_and(|l| {
                        !l.is_empty() && l.iter().all(|l| l.is_string() && l != "self-hosted")
                    })
            };
            ensure!(
                r["head_sha"] == sha.as_str()
                    && r["head_branch"] == format!("ci-{sha}").as_str()
                    && r["path"] == wf
                    && r["event"] == "workflow_dispatch"
                    && r["status"] == "completed"
                    && r["conclusion"] == "success"
                    && pinned(sha)?
                    && !jobs.is_empty()
                    && jobs.iter().all(hosted),
                "CI_RECEIPT_REFUSED: run {run} is not a hosted, successful run of the validated workflow at {sha}"
            );
            Ok(json!({"ci":"receipt","run":run,"sha":sha,"blob":recorded,"jobs":jobs.len()}))
        }
        _ => bail!("RUNNER_REFUSED: ci revalidate | <sha> | receipt <run> <sha>"),
    }
}
/// The GitHub-hosted runner labels a gated workflow may name (a literal `runs-on`, never an
/// expression or a list that could select a self-hosted runner).
pub const HOSTED_LABELS: [&str; 22] = [
    "ubuntu-latest",
    "ubuntu-24.04",
    "ubuntu-22.04",
    "ubuntu-24.04-arm",
    "ubuntu-22.04-arm",
    "windows-latest",
    "windows-2025",
    "windows-2022",
    "windows-11-arm",
    "macos-latest",
    "macos-15",
    "macos-14",
    "macos-13",
    "macos-15-intel",
    "macos-latest-large",
    "macos-15-large",
    "macos-14-large",
    "macos-13-large",
    "macos-latest-xlarge",
    "macos-15-xlarge",
    "macos-14-xlarge",
    "macos-13-xlarge",
];
/// The context paths an expression reads (`${{ … }}` bodies; string literals skipped, index
/// syntax `a['b']` read as `a.b`), e.g. `secrets.KEY`, `github.token`.
fn expression_refs(text: &str) -> Vec<String> {
    let mut refs = vec![];
    for body in text
        .split("${{")
        .skip(1)
        .filter_map(|r| r.split_once("}}").map(|(b, _)| b))
    {
        let (mut path, mut last, mut quoted) = (String::new(), ' ', None::<String>);
        let flush = |path: &mut String, refs: &mut Vec<String>| {
            if !path.is_empty() {
                refs.push(std::mem::take(path));
            }
        };
        for c in body.chars() {
            match (&mut quoted, c) {
                (Some(q), '\'') => {
                    // A literal right after `[` is an index: `a['b']` is `a.b`.
                    if last == '[' && !path.is_empty() {
                        path.push('.');
                        path.push_str(q);
                    }
                    quoted = None;
                }
                (Some(q), c) => q.push(c),
                (None, '\'') => quoted = Some(String::new()),
                (None, c) if c.is_ascii_alphanumeric() || c == '_' || c == '-' => {
                    if last == '.'
                        || path.is_empty()
                        || last.is_ascii_alphanumeric()
                        || last == '_'
                        || last == '-'
                    {
                        path.push(c);
                    } else {
                        flush(&mut path, &mut refs);
                        path.push(c);
                    }
                }
                (None, '.') if !path.is_empty() => path.push('.'),
                (None, '[' | ']') => {}
                (None, _) => flush(&mut path, &mut refs),
            }
            if quoted.is_none() && !c.is_whitespace() {
                last = c;
            }
        }
        flush(&mut path, &mut refs);
    }
    refs
}
/// G-CI, checked on the parsed workflow (YAML): a manual dispatch trigger; read-only
/// permissions at the top and in every job; every job on a listed GitHub-hosted runner; every
/// checkout of the run's own head (no `ref` but `${{ github.sha }}`, no `repository`); no
/// expression reading the `secrets` context or `github.token`. The tested HEAD is then the
/// run's `head_sha`, which the receipt reads. Every failing check is named.
pub fn ci_workflow_ok(text: &str) -> Result<()> {
    let refuse = |why: String| anyhow::anyhow!("RUNNER_UNPREPARED: prototype workflow: {why}");
    let docs = yaml_rust2::YamlLoader::load_from_str(text)
        .map_err(|e| refuse(format!("not YAML: {e}")))?;
    let [doc] = docs.as_slice() else {
        return Err(refuse("not one YAML document".into()));
    };
    let w = json(doc);
    let read_only = |p: &Value| match p {
        Value::String(s) => s == "read-all",
        Value::Object(m) => m.values().all(|v| v == "read" || v == "none"),
        _ => false,
    };
    let mut bad = vec![];
    if w["on"].get("workflow_dispatch").is_none() {
        bad.push("no workflow_dispatch".to_owned());
    }
    if !read_only(&w["permissions"]) {
        bad.push("permissions must be read-only".to_owned());
    }
    let jobs = w["jobs"].as_object().cloned().unwrap_or_default();
    if jobs.is_empty() {
        bad.push("no jobs".to_owned());
    }
    for (name, job) in &jobs {
        if !job["runs-on"]
            .as_str()
            .is_some_and(|l| HOSTED_LABELS.contains(&l))
        {
            bad.push(format!("job {name} not on a listed GitHub-hosted runner"));
        }
        if !job.get("permissions").is_none_or(read_only) {
            bad.push(format!("job {name} permissions must be read-only"));
        }
        let own = |r: &Value| {
            r.is_null()
                || r.as_str()
                    .is_some_and(|r| r.split_whitespace().collect::<String>() == "${{github.sha}}")
        };
        for step in job["steps"].as_array().into_iter().flatten() {
            let checkout = step["uses"]
                .as_str()
                .is_some_and(|u| u.starts_with("actions/checkout@"));
            if checkout && !(own(&step["with"]["ref"]) && step["with"]["repository"].is_null()) {
                bad.push(format!("job {name} checks out another ref"));
            }
        }
        if let Some(r) = forbidden(&job.to_string()) {
            bad.push(format!("job {name} reads {r}"));
        }
    }
    let rest = w
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(k, _)| *k != "jobs");
    if let Some(r) = rest.filter_map(|(_, v)| forbidden(&v.to_string())).next() {
        bad.push(format!("the workflow reads {r}"));
    }
    bad.dedup();
    ensure!(bad.is_empty(), refuse(bad.join("; ")));
    Ok(())
}
/// The first `secrets` or `github.token` read by an expression in `text`.
fn forbidden(text: &str) -> Option<String> {
    expression_refs(text).into_iter().find(|r| {
        r == "secrets"
            || r.starts_with("secrets.")
            || r == "github.token"
            || r.starts_with("github.token.")
    })
}
/// The parsed YAML as JSON values (keys as text), for the structural checks.
fn json(y: &yaml_rust2::Yaml) -> Value {
    use yaml_rust2::Yaml;
    match y {
        Yaml::Hash(h) => Value::Object(
            h.iter()
                .map(|(k, v)| {
                    (
                        k.as_str().map_or_else(|| format!("{k:?}"), str::to_owned),
                        json(v),
                    )
                })
                .collect(),
        ),
        Yaml::Array(a) => Value::Array(a.iter().map(json).collect()),
        Yaml::String(s) | Yaml::Real(s) => json!(s),
        Yaml::Integer(i) => json!(i),
        Yaml::Boolean(b) => json!(b),
        _ => Value::Null,
    }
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
/// GitHub's `content`: standard base64 with line breaks and padding skipped.
fn base64(text: &str) -> Result<String> {
    let symbols = text
        .bytes()
        .filter(|c| !c.is_ascii_whitespace() && *c != b'=');
    let bytes =
        crate::identity::decode_base64(symbols, *b"+/").context("RUNNER_UNPREPARED: bad base64")?;
    Ok(String::from_utf8(bytes)?)
}
fn gh_json(path: &str) -> Result<Value> {
    Ok(serde_json::from_str(&gh(&[path])?)?)
}
