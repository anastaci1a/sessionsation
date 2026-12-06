//! G-CI workflow policy (contract 1.77.0): the pinned workflow is parsed as YAML in a
//! restricted, fail-closed syntax, and every workflow of the repository is checked for a
//! trigger the candidate tag could fire. Anything this module cannot classify is refused.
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
const GITHUB_OK: [&str; 20] = [
    "sha",
    "ref",
    "ref_name",
    "ref_type",
    "event_name",
    "repository",
    "repository_owner",
    "run_id",
    "run_number",
    "run_attempt",
    "workflow",
    "job",
    "actor",
    "server_url",
    "api_url",
    "head_ref",
    "base_ref",
    "event",
    "action",
    "workspace",
];
/// The fail-closed schema: the keys each structural level may hold (free-form values such as
/// `with`, `env`, `on` and `strategy` are only lexed).
const TOP_KEYS: [&str; 8] = [
    "name",
    "run-name",
    "on",
    "permissions",
    "env",
    "defaults",
    "concurrency",
    "jobs",
];
const JOB_KEYS: [&str; 12] = [
    "runs-on",
    "steps",
    "if",
    "env",
    "needs",
    "strategy",
    "timeout-minutes",
    "defaults",
    "name",
    "outputs",
    "concurrency",
    "continue-on-error",
];
const STEP_KEYS: [&str; 11] = [
    "name",
    "id",
    "if",
    "uses",
    "with",
    "run",
    "env",
    "shell",
    "working-directory",
    "timeout-minutes",
    "continue-on-error",
];
/// Setup actions that cache through an input; the input is refused (and setup-gradle, which
/// caches by default, must disable it).
const CACHING: [&str; 3] = [
    "actions/setup-java",
    "actions/setup-node",
    "gradle/actions/setup-gradle",
];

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
/// What a string reads that a gated workflow may not: `secrets` (any case, any form),
/// `GITHUB_TOKEN`, or `github` other than `github.<allowed>`. Applied to every key and value
/// (an `if:` is an expression without `${{ }}`).
fn forbidden(text: &str) -> Option<String> {
    let t = tokens(text);
    t.iter().enumerate().find_map(|(i, tok)| {
        let Token::Ident(w) = tok else { return None };
        let w = w.to_ascii_lowercase();
        let allowed = match (t.get(i + 1), t.get(i + 2)) {
            (Some(Token::Dot), Some(Token::Ident(p))) => GITHUB_OK.contains(p),
            _ => false,
        };
        match w.as_str() {
            "secrets" | "github_token" => Some(w),
            "github" if !allowed => Some("github (other than an allowed property)".into()),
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

/// G-CI on the pinned workflow, a restricted syntax that refuses what it cannot classify:
/// - the schema: only the listed keys at the top, per job and per step (case-exact, so case
///   variants and confusables are unknown); no `container`, `services`, job `uses` or
///   `permissions`; a manual dispatch trigger; top-level `permissions: {}` exactly;
/// - each job on one literal hosted label; each `uses` an exact `path@<40 hex>` from `allow`;
/// - each checkout of the run's own head (`ref` absent or `${{ github.sha }}`, `repository`
///   absent or `${{ github.repository }}`) with `persist-credentials: false`;
/// - no cache input on the setup actions, and setup-gradle with `cache-disabled: true`;
/// - no string anywhere reading `secrets`, `GITHUB_TOKEN` or `github` beyond the allowed
///   properties, and no `<<` merge key.
///
/// Every failing check is named.
pub fn ci_workflow_ok(text: &str, allow: &[String]) -> Result<()> {
    let refuse = |why: String| anyhow::anyhow!("RUNNER_UNPREPARED: prototype workflow: {why}");
    let w = parse(text).map_err(|e| refuse(format!("{e:#}")))?;
    let mut bad = vec![];
    let unknown = |v: &Value, keys: &[&str], at: &str, bad: &mut Vec<String>| match v.as_object() {
        Some(m) => m
            .keys()
            .filter(|k| !keys.contains(&k.as_str()))
            .for_each(|k| bad.push(format!("{at} has an unknown key {k:?}"))),
        None => bad.push(format!("{at} is not a mapping")),
    };
    unknown(&w, &TOP_KEYS, "the workflow", &mut bad);
    if w["on"].get("workflow_dispatch").is_none() {
        bad.push("no workflow_dispatch".to_owned());
    }
    if w["permissions"] != json!({}) {
        bad.push("top-level permissions must be exactly {}".to_owned());
    }
    let jobs = w["jobs"].as_object().cloned().unwrap_or_default();
    if jobs.is_empty() {
        bad.push("no jobs".to_owned());
    }
    for (name, job) in &jobs {
        unknown(job, &JOB_KEYS, &format!("job {name}"), &mut bad);
        if !job["runs-on"]
            .as_str()
            .is_some_and(|l| HOSTED_LABELS.contains(&l))
        {
            bad.push(format!("job {name} not on one listed GitHub-hosted runner"));
        }
        for (i, step) in job["steps"].as_array().into_iter().flatten().enumerate() {
            let at = format!("job {name} step {}", i + 1);
            unknown(step, &STEP_KEYS, &at, &mut bad);
            let Some(uses) = step.get("uses") else {
                continue;
            };
            let pinned = uses.as_str().filter(|u| allow.iter().any(|a| a == u));
            let Some((action, _)) = pinned.and_then(|u| u.split_once('@')) else {
                bad.push(format!("{at} uses an unlisted or unpinned action {uses}"));
                continue;
            };
            let with = &step["with"];
            if action == "actions/checkout" {
                let exact = |v: &Value, want: &str| v.is_null() || v == want;
                if !exact(&with["ref"], "${{ github.sha }}")
                    || !exact(&with["repository"], "${{ github.repository }}")
                {
                    bad.push(format!("{at} checks out another ref"));
                }
                if with["persist-credentials"] != json!(false) {
                    bad.push(format!("{at} must set persist-credentials: false"));
                }
            }
            if CACHING.contains(&action) && !with["cache"].is_null() {
                bad.push(format!("{at} sets a cache input"));
            }
            if action == "gradle/actions/setup-gradle" && with["cache-disabled"] != json!(true) {
                bad.push(format!("{at} must set cache-disabled: true"));
            }
        }
    }
    let mut all = vec![];
    strings(&w, &mut all);
    for s in &all {
        if let Some(read) = forbidden(s) {
            bad.push(format!("the workflow reads {read}"));
        }
        if s == "<<" {
            bad.push("a YAML merge key".to_owned());
        }
    }
    let mut seen = std::collections::BTreeSet::new();
    bad.retain(|b| seen.insert(b.clone()));
    ensure!(bad.is_empty(), refuse(bad.join("; ")));
    Ok(())
}

// ------------------------------------------------------------------- the tag boundary

/// Whether any trigger of a workflow could start on the creation of the tag `tag`: a `create`
/// event, a `push` without a branch or tag filter, or tag filters that match (GitHub filter
/// patterns, in order, `!` negating; `tags-ignore` inverted). Unknown forms count as matching.
pub fn tag_could_trigger(workflow: &Value, tag: &str) -> Result<bool> {
    let on = &workflow["on"];
    let events: Vec<(&str, &Value)> = match on {
        Value::String(e) => vec![(e.as_str(), &Value::Null)],
        Value::Array(a) => a
            .iter()
            .map(|e| (e.as_str().unwrap_or("?"), &Value::Null))
            .collect(),
        Value::Object(m) => m.iter().map(|(k, v)| (k.as_str(), v)).collect(),
        _ => return Ok(true),
    };
    for (event, filter) in events {
        match event {
            "create" | "?" => return Ok(true),
            "push" => {}
            _ => continue,
        }
        let list = |k: &str| {
            filter
                .get(k)
                .map(|v| v.as_array().cloned().unwrap_or_default())
        };
        let (tags, ignore) = (list("tags"), list("tags-ignore"));
        let branches = filter.get("branches").or(filter.get("branches-ignore"));
        let fires = match (tags, ignore) {
            (None, None) => branches.is_none(),
            (Some(p), None) => matches_filter(&p, tag)?,
            (None, Some(p)) => !matches_filter(&p, tag)?,
            (Some(_), Some(_)) => true,
        };
        if fires {
            return Ok(true);
        }
    }
    Ok(false)
}
/// A filter list (in order, `!` negates the patterns after it) matches `name`.
fn matches_filter(patterns: &[Value], name: &str) -> Result<bool> {
    let mut matched = false;
    for p in patterns {
        let p = p
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("a non-text filter"))?;
        let (negated, p) = match p.strip_prefix('!') {
            Some(rest) => (true, rest),
            None => (false, p),
        };
        if glob(p, name)? {
            matched = !negated;
        }
    }
    Ok(matched)
}
/// GitHub filter glob: `*` (no `/`), `**` (anything), `?` and `+` (zero-or-one and
/// one-or-more of the preceding character), `[...]` (characters and `a-z` ranges). Any other
/// special character (an escape) cannot be evaluated and is an error.
fn glob(pattern: &str, name: &str) -> Result<bool> {
    #[derive(Clone)]
    enum Atom {
        Char(char),
        Class(Vec<(char, char)>),
        Star(bool),
    }
    let mut atoms: Vec<(Atom, char)> = vec![];
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        let atom = match c {
            '*' => Atom::Star(chars.next_if_eq(&'*').is_some()),
            '[' => {
                let mut set = vec![];
                loop {
                    match chars.next() {
                        Some(']') if !set.is_empty() => break,
                        Some(a) if chars.peek() == Some(&'-') => {
                            chars.next();
                            let b = chars.next().ok_or_else(|| anyhow::anyhow!("open range"))?;
                            set.push((a, b));
                        }
                        Some(a) => set.push((a, a)),
                        None => anyhow::bail!("open class"),
                    }
                }
                Atom::Class(set)
            }
            '?' | '+' => {
                let last = atoms
                    .pop()
                    .ok_or_else(|| anyhow::anyhow!("a leading {c}"))?;
                ensure!(last.1 == '1', "a doubled quantifier");
                atoms.push((last.0, c));
                continue;
            }
            '\\' => anyhow::bail!("an escape"),
            c => Atom::Char(c),
        };
        atoms.push((atom, '1'));
    }
    fn one(a: &Atom, c: char) -> bool {
        match a {
            Atom::Char(x) => *x == c,
            Atom::Class(set) => set.iter().any(|(a, b)| (*a..=*b).contains(&c)),
            Atom::Star(deep) => *deep || c != '/',
        }
    }
    fn go(atoms: &[(Atom, char)], name: &[char]) -> bool {
        let Some(((atom, q), rest)) = atoms.split_first() else {
            return name.is_empty();
        };
        let star = matches!(atom, Atom::Star(_));
        let (min, max) = match (star, *q) {
            (true, _) => (0, usize::MAX),
            (false, '?') => (0, 1),
            (false, '+') => (1, usize::MAX),
            _ => (1, 1),
        };
        let mut n = 0;
        loop {
            if n >= min && go(rest, &name[n..]) {
                return true;
            }
            if n >= max || n >= name.len() || !one(atom, name[n]) {
                return false;
            }
            n += 1;
        }
    }
    Ok(go(&atoms, &name.chars().collect::<Vec<_>>()))
}
