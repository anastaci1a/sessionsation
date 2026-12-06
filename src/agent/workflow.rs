//! G-CI defense in depth (contract 1.77.0): agent CI runs in an isolated repository, which is
//! the boundary; the pinned workflow is still parsed as YAML and scanned. Anything this module
//! cannot classify is refused.
use anyhow::{Result, ensure};
use serde_json::{Value, json};
/// The GitHub-hosted runner labels a gated job may name (one literal `runs-on`, never an
/// expression, a list, a group or labels that could route to a self-hosted runner).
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
/// The `github` properties a gated workflow may read; any other (`github.token`, an index,
/// bare `github`) is refused.
#[derive(Debug, PartialEq)]
enum Token<'a> {
    Ident(&'a str),
    Dot,
    Other,
}
/// The expression lexer over any workflow text: identifiers (`[A-Za-z0-9_-]`), `.` and
/// everything else. Quotes are tokens, never spans, so no string can hide an identifier.
fn tokens(text: &str) -> Vec<Token<'_>> {
    let ident = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    let mut out = vec![];
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let len = match c {
            c if ident(c) => rest.find(|c| !ident(c)).unwrap_or(rest.len()),
            _ => c.len_utf8(),
        };
        out.push(match c {
            c if ident(c) => Token::Ident(&rest[..len]),
            '.' => Token::Dot,
            _ => Token::Other,
        });
        rest = &rest[len..];
    }
    out
}
/// What a string reads that the pinned workflow may not: `secrets` or `GITHUB_TOKEN` (any
/// case, any form), or `github` other than `github.<property>` with a property other than
/// `token` (so `github['token']` and `toJSON(github)` are refused). Applied to every key
/// and value (an `if:` is an expression without `${{ }}`).
fn forbidden(text: &str) -> Option<String> {
    let t = tokens(text);
    t.iter().enumerate().find_map(|(i, tok)| {
        let Token::Ident(w) = tok else { return None };
        let w = w.to_ascii_lowercase();
        match (w.as_str(), t.get(i + 1), t.get(i + 2)) {
            ("secrets" | "github_token", _, _) => Some(w),
            ("github", Some(Token::Dot), Some(Token::Ident(p)))
                if !p.eq_ignore_ascii_case("token") =>
            {
                None
            }
            ("github", _, _) => Some("the github token or context".into()),
            _ => None,
        }
    })
}
/// Every string of a parsed document: keys and values at any depth.
fn strings(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::String(s) => out.push(s.clone()),
        Value::Array(a) => a.iter().for_each(|v| strings(v, out)),
        Value::Object(m) => m.iter().for_each(|(k, v)| {
            out.push(k.clone());
            strings(v, out);
        }),
        _ => {}
    }
}
/// Parse one YAML document with no anchor, alias or explicit tag (parser parity: those can
/// make what GitHub reads differ from what a reviewer reads), as JSON values.
pub fn parse(text: &str) -> Result<Value> {
    use yaml_rust2::parser::{Event, EventReceiver, Parser};
    struct Plain(bool);
    impl EventReceiver for Plain {
        fn on_event(&mut self, ev: Event) {
            let marked = match ev {
                Event::Alias(_) => true,
                Event::Scalar(_, _, anchor, tag)
                | Event::SequenceStart(anchor, tag)
                | Event::MappingStart(anchor, tag) => anchor != 0 || tag.is_some(),
                _ => false,
            };
            self.0 &= !marked;
        }
    }
    let mut plain = Plain(true);
    let parsed = Parser::new_from_str(text).load(&mut plain, true);
    ensure!(parsed.is_ok(), "not YAML: {parsed:?}");
    ensure!(plain.0, "a YAML anchor, alias or tag");
    let docs = yaml_rust2::YamlLoader::load_from_str(text)
        .map_err(|e| anyhow::anyhow!("not YAML: {e}"))?;
    let [doc] = docs.as_slice() else {
        anyhow::bail!("not one YAML document");
    };
    Ok(json(doc))
}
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

/// G-CI on the pinned workflow: one YAML document without anchor, alias or tag; every job on
/// one listed GitHub-hosted runner (`runs-on` matched in any case, exactly once); no string
/// reading `secrets`, `GITHUB_TOKEN` or the token of `github`, in any case. Every failing
/// check is named.
pub fn ci_workflow_ok(text: &str) -> Result<()> {
    let refuse = |why: String| anyhow::anyhow!("RUNNER_UNPREPARED: pinned workflow: {why}");
    let w = parse(text).map_err(|e| refuse(format!("{e:#}")))?;
    let mut bad = vec![];
    let jobs = w["jobs"].as_object().cloned().unwrap_or_default();
    if jobs.is_empty() {
        bad.push("no jobs".to_owned());
    }
    for (name, job) in &jobs {
        let runs: Vec<&Value> = job
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(k, _)| k.eq_ignore_ascii_case("runs-on"))
            .map(|(_, v)| v)
            .collect();
        if !matches!(runs.as_slice(), [Value::String(l)] if HOSTED_LABELS.contains(&l.as_str())) {
            bad.push(format!("job {name} not on one listed GitHub-hosted runner"));
        }
    }
    let mut all = vec![];
    strings(&w, &mut all);
    for s in &all {
        if let Some(read) = forbidden(s) {
            bad.push(format!("the workflow reads {read}"));
        }
    }
    let mut seen = std::collections::BTreeSet::new();
    bad.retain(|b| seen.insert(b.clone()));
    ensure!(bad.is_empty(), refuse(bad.join("; ")));
    Ok(())
}
