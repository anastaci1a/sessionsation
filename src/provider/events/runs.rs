//! SR-1 (contract 1.75.0): the certified session run table at the roster cut.
//!
//! [`fold`] turns one roster observation (a full `api state`) into run rows and one gap
//! list, in the same `with_state` as the journal. Time is CLOCK_BOOTTIME plus a per-boot
//! offset; a drift over [`STEP`] re-anchors it behind a `clock_step` gap. A run ends only on
//! /proc proof (or a held release, a replacement, a reassignment or a reboot); hooks and stop
//! results never end one. Closed rows and gaps go to `registry/runs.jsonl` (an epoch header,
//! then one line each, with the `obs` that closed it) before the journal and the state;
//! [`view`] reads them at a cut.
use super::{Event, State, event};
use crate::{
    paths::{Paths, atomic_write},
    provider::ProviderId,
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{BufRead, Write},
    path::{Path, PathBuf},
};

/// Observation spacing that still counts as continuous coverage, and the witness window.
pub const M: i64 = 60;
const RETAIN_SECONDS: i64 = 30 * 86_400;
const MAX_LINES: usize = 20_000;
const KEEP_LINES: usize = 15_000;
const PER_SID_GAPS: usize = 64;
/// At most this many `--session` values.
pub const MAX_SESSIONS: usize = 256;
/// Wall-clock drift (seconds) past which the offset is re-anchored.
const STEP: f64 = 2.0;

/// One running roster row with a process identity.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Process {
    pub session_id: String,
    pub provider: ProviderId,
    pub conversation_id: String,
    pub account_id: String,
    pub pid: u32,
    /// /proc start in clock ticks since boot; with `pid` the process identity.
    pub process_start: u64,
    /// The row's `active_since` (wall seconds).
    #[serde(default)]
    pub active_since: Option<i64>,
    /// The provider-side owner (a shared Codex app-server: pid, /proc start).
    #[serde(default)]
    pub server: Option<(u32, u64)>,
    #[serde(default)]
    pub attached: bool,
}
impl Process {
    /// The process of a public session row (`id`, `conversation_id`, `account_id`,
    /// `active_since`, `attachment`); None without an identity (pid or start 0).
    pub fn of(row: &Value, provider: ProviderId, pid: u32, process_start: u64) -> Option<Self> {
        let row = json!({"session_id":row["id"],"conversation_id":row["conversation_id"],
            "account_id":row["account_id"],"provider":provider,"pid":pid,"process_start":process_start,
            "active_since":row["active_since"],"attached":row["attachment"].is_object()});
        serde_json::from_value(row)
            .ok()
            .filter(|p: &Self| p.pid > 0 && p.process_start > 0)
    }
}

/// A provider-side owner's read for one account (only Codex has one: the shared app-server).
#[derive(Clone, Debug, Default)]
pub struct Owner {
    /// The server that answered the control socket (peer credentials).
    pub server: Option<(u32, u64)>,
    /// A timeout, failed handshake or RPC error: `held` is unknown.
    pub failed: bool,
    /// Selected loaded conversations → still working (`!confirmed_quiescent`).
    pub busy: BTreeMap<String, bool>,
}

/// One roster observation (O).
#[derive(Clone, Debug, Default)]
pub struct Observation {
    pub boot: Option<String>,
    /// CLOCK_BOOTTIME and wall seconds when the roster collection began.
    pub b: f64,
    pub wall: f64,
    /// Tests: the proof instant's CLOCK_BOOTTIME (else sampled after the /proc checks).
    pub now_b: Option<f64>,
    pub running: Vec<Process>,
    /// Running rows without a process identity: (session, provider, account).
    pub unknown: Vec<(String, String, String)>,
    /// Scopes (provider, account) whose probe failed.
    pub failed: BTreeSet<(String, String)>,
    /// Account → its provider-side owner read.
    pub owners: BTreeMap<String, Owner>,
}
fn clock() -> (f64, f64) {
    let b = crate::api::boot_clock().map_or(0.0, |(b, _)| b);
    (b, crate::timing::now_ms() as f64 / 1000.0)
}
impl Observation {
    pub fn sample() -> Self {
        let (b, wall) = clock();
        let boot = crate::proc::identity::boot_id();
        Self {
            boot,
            b,
            wall,
            ..Default::default()
        }
    }
    /// One running roster row: its identity (`identity`, else the row's `pid` and
    /// `process_start`), or an `identity_unknown` sighting.
    pub fn see(
        &mut self,
        row: &Value,
        provider: ProviderId,
        identity: Option<(u32, u64)>,
        server: Option<(u32, u64)>,
    ) {
        let id = identity.or_else(|| {
            Some((
                u32::try_from(row["pid"].as_u64()?).ok()?,
                row["process_start"].as_u64()?,
            ))
        });
        match id.and_then(|(pid, start)| Process::of(row, provider, pid, start)) {
            Some(p) => self.running.push(Process { server, ..p }),
            None => self.unknown.push((
                row["id"].as_str().unwrap_or_default().into(),
                provider.as_str().into(),
                row["account_id"].as_str().unwrap_or_default().into(),
            )),
        }
    }
    /// A scope (provider, account) whose probe failed.
    pub fn fail(&mut self, provider: ProviderId, account_id: &str) {
        self.failed
            .insert((provider.as_str().into(), account_id.into()));
    }
}

/// One session run (incarnation). The true start is in [start, start_latest], the true end in
/// [end_earliest, end]; charging [start, end ?? now] never under-counts.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Run {
    pub session_id: String,
    pub provider: ProviderId,
    pub account_id: String,
    pub conversation_id: String,
    pub boot_id: String,
    pub pid: u32,
    pub process_start: u64,
    pub start: i64,
    pub start_latest: i64,
    pub end: Option<i64>,
    pub end_earliest: Option<i64>,
    pub end_reason: Option<String>,
    /// true | false | null (unknown: the owner could not be read).
    pub held: Option<bool>,
    pub idle_since: Option<i64>,
    pub start_obs: u64,
    pub end_obs: Option<u64>,
    /// The last observation that showed it running.
    pub last_seen: i64,
    /// The provider-side owner recorded while it ran (REVIEW-3 H1).
    pub server: Option<(u32, u64)>,
}
/// One gap; a null key means "all". `to` is null while it is open.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Gap {
    pub session_id: Option<String>,
    pub provider: Option<String>,
    pub account_id: Option<String>,
    pub from: i64,
    pub to: Option<i64>,
    pub reason: String,
    pub covered_by: Vec<String>,
    pub end_obs: Option<u64>,
}
impl Gap {
    fn new(sid: Option<&str>, scope: Option<(&str, &str)>, from: i64, reason: &str) -> Self {
        Self {
            session_id: sid.map(str::to_owned),
            provider: scope.map(|s| s.0.to_owned()).filter(|p| !p.is_empty()),
            account_id: scope.map(|s| s.1.to_owned()).filter(|a| !a.is_empty()),
            from,
            reason: reason.into(),
            ..Default::default()
        }
    }
    fn closed(mut self, to: i64) -> Self {
        self.to = Some(to.max(self.from));
        self
    }
    fn scope(&self) -> (String, String) {
        let s = |v: &Option<String>| v.clone().unwrap_or_default();
        (s(&self.provider), s(&self.account_id))
    }
    /// Whether this gap applies to `sid`, whose providers and accounts are given.
    fn applies(
        &self,
        sid: &str,
        providers: &BTreeSet<String>,
        accounts: &BTreeSet<String>,
    ) -> bool {
        !self.covered_by.iter().any(|c| c == sid)
            && self.session_id.as_deref().is_none_or(|s| s == sid)
            && self.provider.as_ref().is_none_or(|p| providers.contains(p))
            && self
                .account_id
                .as_ref()
                .is_none_or(|a| accounts.contains(a))
    }
    /// Endpoint-inclusive intersection with [since, until].
    fn hits(&self, since: i64, until: i64) -> bool {
        self.from <= until && self.to.is_none_or(|to| to >= since)
    }
}
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Line {
    Header { epoch: String },
    Run(Run),
    Gap(Gap),
}
impl Line {
    fn end(&self) -> (i64, u64) {
        match self {
            Line::Run(r) => (r.end.unwrap_or(i64::MAX), r.end_obs.unwrap_or(0)),
            Line::Gap(g) => (g.to.unwrap_or(i64::MAX), g.end_obs.unwrap_or(0)),
            Line::Header { .. } => (i64::MAX, 0),
        }
    }
}

/// The run table's part of the events state.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Runs {
    pub(super) epoch: String,
    obs: u64,
    observed_at: i64,
    last_b: f64,
    last_boot_id: Option<String>,
    offset: f64,
    /// Base time of the previous good observation.
    last_t: Option<i64>,
    last_closed_obs: u64,
    history_from: i64,
    retained_from: i64,
    sid_retained: BTreeMap<String, i64>,
    sid_gaps: BTreeMap<String, Vec<i64>>,
    lines: usize,
    oldest_end: Option<i64>,
    pub(super) open: Vec<Run>,
    gaps: Vec<Gap>,
    /// Claude hook starts to witness: (session, wall seconds).
    witness: Vec<(String, i64)>,
    /// The last closed run (start, end) per session, for the witness window.
    recent: BTreeMap<String, (i64, i64)>,
}
impl Runs {
    /// A Claude `session_started` hook (source other than `compact`) to witness (step 7).
    pub(super) fn witness(&mut self, sid: &str, at: i64) {
        if self.witness.len() < 1024 {
            self.witness.push((sid.into(), at));
        }
    }
    /// Step 6: a turn start clears, and a completion sets, the open run's `idle_since`.
    pub(super) fn idle(&mut self, e: &Event) {
        let set = match e.kind.as_str() {
            "turn_started" => None,
            "turn_completed" => Some(e.at),
            _ => return,
        };
        for run in self
            .open
            .iter_mut()
            .filter(|r| e.session_id.as_deref() == Some(r.session_id.as_str()))
        {
            run.idle_since = set;
        }
    }
    /// Remove and return the gaps `f` selects.
    fn drain_gaps(&mut self, f: impl Fn(&Gap) -> bool) -> Vec<Gap> {
        let (out, kept) = std::mem::take(&mut self.gaps).into_iter().partition(f);
        self.gaps = kept;
        out
    }
    fn open_gap(&mut self, gap: Gap) {
        let same = |g: &Gap| {
            g.reason == gap.reason
                && g.session_id == gap.session_id
                && g.provider == gap.provider
                && g.account_id == gap.account_id
        };
        if !self.gaps.iter().any(same) {
            self.gaps.push(gap);
        }
    }
    fn close(&mut self, mut run: Run, end: i64, reason: &str, fresh: &mut Vec<Event>) -> Line {
        run.end = Some(end.max(run.start));
        run.end_earliest = Some(run.last_seen.max(run.start));
        run.end_reason = Some(reason.into());
        run.end_obs = Some(self.obs);
        self.recent.insert(run.session_id.clone(), (run.start, end));
        fresh.push(boundary(&run, "session_ended"));
        Line::Run(run)
    }
}

fn boundary(run: &Run, kind: &str) -> Event {
    let mut detail = json!({"account_id":run.account_id,"pid":run.pid,
        "process_start":run.process_start,"started_at":run.start});
    let at = match &run.end_reason {
        Some(reason) => {
            detail["last_seen_at"] = json!(run.end_earliest);
            detail["reason"] = json!(reason);
            run.end.unwrap_or(run.start)
        }
        None => run.start,
    };
    let (id, c) = (
        Some(run.session_id.clone()),
        Some(run.conversation_id.as_str()),
    );
    event(run.provider, id, c, kind, at, "supervisor", detail)
}

fn held(run: &Run, owners: &BTreeMap<String, Owner>) -> Option<bool> {
    let o = owners.get(&run.account_id);
    if o.is_some_and(|o| o.failed) {
        return None;
    }
    if let Some(busy) = o.and_then(|o| o.busy.get(&run.conversation_id)) {
        return Some(*busy);
    }
    // Not loaded, or no server, is a fact about whatever answers the socket: it frees the run
    // only when the run's own server is gone or is the one that answered (REVIEW-3 H1).
    let answered = o.and_then(|o| o.server);
    run.server
        .is_none_or(|(pid, start)| {
            answered == Some((pid, start))
                || crate::external::attachment_definitely_gone(pid, start)
        })
        .then_some(false)
}

/// The fold's result: the cut, the open rows and gaps (what a snapshot stores), and whether the
/// observation was stale (folded nothing).
pub struct Folded {
    pub cut: Value,
    pub open: Value,
    pub stale: bool,
}
fn cut(paths: &Paths, s: &State, fresh: &[Event], stale: bool) -> Folded {
    let r = &s.runs;
    let seq = s.latest_seq.max(super::last_seq(paths)) + fresh.len() as u64;
    Folded {
        cut: json!({"epoch":r.epoch,"seq":seq,"obs":r.obs,"observed_at":r.observed_at}),
        open: json!({"rows":r.open,"gaps":r.gaps,"history_from":r.history_from,
            "retained_from":r.retained_from,"sid_retained":r.sid_retained}),
        stale,
    }
}

/// Fold one roster observation into the run table (design §3, steps 1–9).
pub(super) fn fold(
    paths: &Paths,
    s: &mut State,
    mut obs: Observation,
    fresh: &mut Vec<Event>,
) -> Result<Folded> {
    // Two rows can show one process (duplicate catalog rows): the attached, else the first.
    obs.running.sort_by_key(|p| !p.attached);
    let mut claimed = BTreeSet::new();
    obs.running
        .retain(|p| claimed.insert((p.conversation_id.clone(), p.pid, p.process_start)));
    let r = &mut s.runs;
    sync_file(paths, r)?;
    let first = r.history_from == 0;
    let same = obs.boot.is_some() && r.last_boot_id == obs.boot;
    if same && obs.b < r.last_b {
        return Ok(cut(paths, s, fresh, true));
    }
    r.obs += 1;
    let Some(boot) = obs.boot.clone() else {
        // N5: an unreadable boot id fails every scope and folds nothing else.
        r.observed_at = obs.wall as i64;
        let from = r.last_t.unwrap_or(r.observed_at);
        r.open_gap(Gap::new(None, None, from, "probe_failed"));
        return Ok(cut(paths, s, fresh, false));
    };
    let mut closed = vec![];
    if !same {
        // A new boot (or epoch): every open run ended no later than the new boot's B = 0.
        let offset = obs.wall - obs.b;
        for run in std::mem::take(&mut r.open) {
            closed.push(r.close(run, offset as i64, "reboot", fresh));
        }
        r.offset = offset;
        r.last_boot_id = Some(boot.clone());
    } else if (obs.wall - obs.b - r.offset).abs() > STEP {
        let (old, new) = ((obs.b + r.offset) as i64, obs.wall as i64);
        r.offset = obs.wall - obs.b;
        let step = Gap::new(None, None, old.min(new), "clock_step");
        closed.push(Line::Gap(step.closed(old.max(new))));
    }
    r.last_b = obs.b;
    let offset = r.offset;
    let t = |b: f64| (b + offset).floor() as i64;
    let at = t(obs.b);
    // Wall instants (active_since, hooks) enter the base through the same offset.
    let drift = (obs.wall - obs.b - offset).round() as i64;
    r.observed_at = at;
    if first {
        r.history_from = at;
    }
    // Step 2: coverage per scope.
    let mut closing = vec![];
    if let Some(p) = r.last_t.filter(|p| at - p > M) {
        closing.push(Gap::new(None, None, p, "observer_down").closed(at));
    }
    let mut failed = obs.failed.clone();
    for (account, _) in obs.owners.iter().filter(|(_, o)| o.failed) {
        let provider = account.split(':').next().unwrap_or_default();
        failed.insert((provider.into(), account.clone()));
    }
    let scope_gap = |g: &Gap| g.reason == "probe_failed" && g.session_id.is_none();
    let failing: BTreeSet<_> = r
        .gaps
        .iter()
        .filter(|g| scope_gap(g))
        .map(Gap::scope)
        .collect();
    let prev = r.last_t.filter(|p| at - p <= M).map(|p| p.min(at));
    let good = |scope: (String, String)| {
        prev.filter(|_| !failing.contains(&scope) && !failed.contains(&scope))
    };
    let last = r.last_t.unwrap_or(at);
    let healed = r.drain_gaps(|g| scope_gap(g) && !failed.contains(&g.scope()));
    closing.extend(healed.into_iter().map(|g| g.closed(at)));
    for (provider, account) in &failed {
        r.open_gap(Gap::new(
            None,
            Some((provider, account)),
            last,
            "probe_failed",
        ));
    }
    let shows = |p: &Process, run: &Run| {
        (p.pid, p.process_start, &p.account_id) == (run.pid, run.process_start, &run.account_id)
    };
    // Step 8 (REVIEW-3 #3): a closing gap is covered for a run seen running at both bounding
    // observations (before any end); a held run never qualifies.
    for g in &mut closing {
        for run in &r.open {
            let one = |v: &str| BTreeSet::from([v.to_owned()]);
            if run.last_seen == g.from
                && run.held == Some(false)
                && obs
                    .running
                    .iter()
                    .any(|p| p.session_id == run.session_id && shows(p, run))
                && g.applies(
                    &run.session_id,
                    &one(run.provider.as_str()),
                    &one(&run.account_id),
                )
            {
                g.covered_by.push(run.session_id.clone());
            }
        }
    }
    // Step 5: ends, decided before the proof instant is taken.
    let mut ending = vec![];
    for (i, run) in r.open.iter_mut().enumerate() {
        let reason = match obs.running.iter().find(|p| p.session_id == run.session_id) {
            Some(p) if shows(p, run) => {
                (run.last_seen, run.held, run.server) = (at, Some(false), p.server);
                continue;
            }
            Some(_) => "replaced",
            None if obs
                .running
                .iter()
                .any(|p| (p.pid, p.process_start) == (run.pid, run.process_start)) =>
            {
                "reassigned"
            }
            None if crate::external::attachment_definitely_gone(run.pid, run.process_start) => {
                match held(run, &obs.owners) {
                    Some(false) if run.held != Some(false) => "released",
                    Some(false) => "exited",
                    unknown_or_held => {
                        run.held = unknown_or_held;
                        continue;
                    }
                }
            }
            None => continue,
        };
        ending.push((i, reason));
    }
    let now = t(obs.now_b.unwrap_or_else(|| clock().0));
    for (i, reason) in ending.into_iter().rev() {
        let run = r.open.remove(i);
        closed.push(r.close(run, now, reason, fresh));
    }
    // Step 3: starts.
    for p in &obs.running {
        if r.open.iter().any(|run| run.session_id == p.session_id) {
            continue;
        }
        let since = p.active_since.map(|a| (a - drift).min(at));
        let (mut start, mut start_latest) = match (
            good((p.provider.as_str().into(), p.account_id.clone())),
            since,
        ) {
            (Some(prev), Some(a)) if a > prev => (a, a),
            (Some(prev), _) => (prev, at),
            (None, _) => (at, at),
        };
        // N4 (REVIEW-3 #2): a run after its sid's identity_unknown gap starts no later than
        // the gap's previous good observation or its process start, and covers the gap.
        let unknown = |g: &Gap| {
            g.reason == "identity_unknown" && g.session_id.as_deref() == Some(&p.session_id)
        };
        for mut g in r.drain_gaps(unknown) {
            start = start.min(g.from).min(since.unwrap_or(start));
            g.covered_by.push(p.session_id.clone());
            closing.push(g.closed(at));
        }
        if first {
            (start, start_latest) = (at, at);
            let before = Gap::new(
                Some(&p.session_id),
                None,
                since.unwrap_or(at),
                "before_history",
            );
            closing.push(before.closed(at));
        }
        let run = Run {
            session_id: p.session_id.clone(),
            provider: p.provider,
            account_id: p.account_id.clone(),
            conversation_id: p.conversation_id.clone(),
            boot_id: boot.clone(),
            pid: p.pid,
            process_start: p.process_start,
            start,
            start_latest,
            end: None,
            end_earliest: None,
            end_reason: None,
            held: Some(false),
            idle_since: None,
            start_obs: r.obs,
            end_obs: None,
            last_seen: at,
            server: p.server,
        };
        fresh.push(boundary(&run, "session_started"));
        r.open.push(run);
    }
    // Step 4: a running row without an identity opens its sid's identity_unknown gap (from the
    // scope's previous good observation); one whose sid no longer shows that closes uncovered.
    for (sid, provider, account) in &obs.unknown {
        let from = good((provider.clone(), account.clone())).unwrap_or(at);
        let scope = Some((provider.as_str(), account.as_str()));
        r.open_gap(Gap::new(
            Some(sid.as_str()),
            scope,
            from,
            "identity_unknown",
        ));
    }
    let stopped = |g: &Gap| {
        g.reason == "identity_unknown"
            && !obs
                .unknown
                .iter()
                .any(|u| g.session_id.as_ref() == Some(&u.0))
    };
    closing.extend(r.drain_gaps(stopped).into_iter().map(|g| g.closed(at)));
    // Step 7: a hook start no run covers within ±M is an `unobserved_start` gap.
    let (due, waiting): (Vec<_>, Vec<_>) = std::mem::take(&mut r.witness)
        .into_iter()
        .partition(|(_, t)| at >= t - drift + M);
    r.witness = waiting;
    for (sid, t) in due {
        let (lo, hi) = (t - drift - M, t - drift + M);
        let open = r
            .open
            .iter()
            .any(|run| run.session_id == sid && run.start <= hi);
        let recent = r
            .recent
            .get(&sid)
            .is_some_and(|(s, e)| *s <= hi && *e >= lo);
        if !open && !recent {
            let scope = Some((ProviderId::Claude.as_str(), ""));
            closing.push(Gap::new(Some(&sid), scope, lo, "unobserved_start").closed(hi));
        }
    }
    r.recent.retain(|_, (_, end)| at - *end < 10 * M);
    closed.extend(closing.into_iter().map(Line::Gap));
    r.last_t = Some(at);
    append(paths, r, closed, at)?;
    Ok(cut(paths, s, fresh, false))
}

fn runs_file(paths: &Paths) -> PathBuf {
    paths.root.join(crate::layout::RUNS)
}
fn parse(line: &str) -> Option<Line> {
    serde_json::from_str(line).ok()
}
fn read_lines(file: &Path) -> Vec<Line> {
    fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .filter_map(parse)
        .collect()
}
fn header(epoch: &str) -> Result<String> {
    let epoch = epoch.into();
    Ok(serde_json::to_string(&Line::Header { epoch })? + "\n")
}

/// Load-time checks of runs.jsonl against the state: adopt lines a crash left beyond the state,
/// or start a new epoch when the file is behind it, from another epoch, or gone.
fn sync_file(paths: &Paths, r: &mut Runs) -> Result<()> {
    let file = runs_file(paths);
    let first = match fs::File::open(&file) {
        Ok(f) => {
            let mut line = String::new();
            std::io::BufReader::new(f).read_line(&mut line)?;
            match parse(&line) {
                Some(Line::Header { epoch }) => Some(epoch),
                _ => None,
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    // A torn last line is ignored: the newest whole line carries the file's max `end_obs`.
    let max = super::super::session_meters::tail(&file, 64 * 1024)
        .and_then(|(text, _)| text.lines().rev().find_map(parse))
        .map_or(0, |l| l.end().1);
    let same = first.as_deref() == Some(r.epoch.as_str()) && !r.epoch.is_empty();
    if !same && (first.is_some() || r.last_closed_obs > 0 || r.epoch.is_empty())
        || max < r.last_closed_obs
    {
        *r = Runs {
            epoch: uuid::Uuid::new_v4().to_string(),
            obs: r.obs,
            ..Default::default()
        };
        return atomic_write(&file, header(&r.epoch)?.as_bytes());
    }
    if !same {
        return atomic_write(&file, header(&r.epoch)?.as_bytes());
    }
    if max > r.last_closed_obs {
        let after = Some(r.last_closed_obs);
        for line in read_lines(&file) {
            match line {
                Line::Run(x) if x.end_obs > after => r.open.retain(|o| {
                    (&o.session_id, o.pid, o.process_start, &o.account_id)
                        != (&x.session_id, x.pid, x.process_start, &x.account_id)
                }),
                Line::Gap(x) if x.end_obs > after => r.gaps.retain(|o| {
                    (&o.session_id, o.scope(), &o.reason, o.from)
                        != (&x.session_id, x.scope(), &x.reason, x.from)
                }),
                _ => {}
            }
        }
        (r.last_closed_obs, r.obs) = (max, r.obs.max(max));
    }
    Ok(())
}

/// Append closed rows and gaps (before the journal and the state), counting per-sid gaps and
/// trimming past [`MAX_LINES`] or [`RETAIN_SECONDS`].
fn append(paths: &Paths, r: &mut Runs, mut closed: Vec<Line>, now: i64) -> Result<()> {
    if closed.is_empty() {
        return Ok(());
    }
    let mut text = String::new();
    for line in &mut closed {
        if let Line::Gap(g) = line {
            g.end_obs = Some(r.obs);
        }
        if let Line::Gap(Gap {
            session_id: Some(sid),
            to: Some(to),
            ..
        }) = &*line
        {
            let ends = r.sid_gaps.entry(sid.clone()).or_default();
            ends.push(*to);
            if ends.len() > PER_SID_GAPS {
                let oldest = ends.remove(0);
                let floor = r.sid_retained.entry(sid.clone()).or_insert(oldest);
                *floor = (*floor).max(oldest);
            }
        }
        let end = line.end().0;
        r.oldest_end = Some(r.oldest_end.map_or(end, |o| o.min(end)));
        text.push_str(&serde_json::to_string(line)?);
        text.push('\n');
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(runs_file(paths))?;
    file.write_all(text.as_bytes())?;
    r.lines += closed.len();
    r.last_closed_obs = r.obs;
    if r.lines <= MAX_LINES && r.oldest_end.is_none_or(|o| o >= now - RETAIN_SECONDS) {
        return Ok(());
    }
    // The trim keeps the newest line (the file's max `end_obs`) and raises `retained_from`.
    let lines: Vec<Line> = read_lines(&runs_file(paths))
        .into_iter()
        .filter(|l| !matches!(l, Line::Header { .. }))
        .collect();
    let from = lines.len().saturating_sub(KEEP_LINES);
    let (mut out, mut kept) = (header(&r.epoch)?, 0);
    r.oldest_end = None;
    for (i, line) in lines.iter().enumerate() {
        let end = line.end().0;
        if i + 1 == lines.len() || (i >= from && end >= now - RETAIN_SECONDS) {
            out.push_str(&serde_json::to_string(line)?);
            out.push('\n');
            kept += 1;
            r.oldest_end = Some(r.oldest_end.map_or(end, |o| o.min(end)));
        } else {
            r.retained_from = r.retained_from.max(end);
        }
    }
    r.lines = kept;
    atomic_write(&runs_file(paths), out.as_bytes())
}

/// `api state --runs` filters.
pub struct RunQuery<'a> {
    pub sessions: &'a [String],
    pub since: Option<i64>,
}

/// `api state --runs`: the rows and gaps at `state`'s cut (open ones from `open`, the fold's or
/// the snapshot's; closed ones from runs.jsonl with `end_obs <= cut.obs`) and per-sid
/// completeness (design §4).
pub fn view(paths: &Paths, state: &Value, open: Option<Value>, q: &RunQuery) -> Result<Value> {
    let open = open
        .filter(Value::is_object)
        .context("RUNS_UNAVAILABLE: the run table could not be folded or read")?;
    let cut = &state["cut"];
    let (obs, observed_at) = (
        cut["obs"].as_u64().unwrap_or(0),
        cut["observed_at"].as_i64().unwrap_or(0),
    );
    let lines = read_lines(&runs_file(paths));
    let fresh = state["snapshot"]["refresh_failed"].is_null()
        && matches!(lines.first(), Some(Line::Header { epoch }) if cut["epoch"] == epoch.as_str());
    let mut rows: Vec<Run> = serde_json::from_value(open["rows"].clone())?;
    let mut gaps: Vec<Gap> = serde_json::from_value(open["gaps"].clone())?;
    for line in lines.into_iter().filter(|_| fresh) {
        match line {
            Line::Run(x) if x.end_obs <= Some(obs) => rows.push(x),
            Line::Gap(x) if x.end_obs <= Some(obs) => gaps.push(x),
            _ => {}
        }
    }
    let int = |k: &str| open[k].as_i64().unwrap_or(0);
    let (history_from, retained_from) = (int("history_from"), int("retained_from"));
    let since = q.since.unwrap_or(history_from);
    rows.retain(|r| r.end.is_none_or(|e| e >= since));
    gaps.retain(|g| g.to.is_none_or(|to| to >= since));
    let mut sids: BTreeSet<String> = q.sessions.iter().cloned().collect();
    if sids.is_empty() {
        sids = rows.iter().map(|r| r.session_id.clone()).collect();
    }
    // A sid's providers and accounts: its rows in the window plus its catalog row.
    let mut keys: BTreeMap<String, (BTreeSet<String>, BTreeSet<String>)> = BTreeMap::new();
    let catalog = state["sessions"].as_array().into_iter().flatten();
    let rows_keys = rows
        .iter()
        .map(|r| [&r.session_id, r.provider.as_str(), &r.account_id]);
    for [sid, provider, account] in catalog
        .map(|v| {
            [&v["id"], &v["provider"], &v["account_id"]].map(|x| x.as_str().unwrap_or_default())
        })
        .chain(rows_keys)
        .filter(|[sid, ..]| sids.contains(*sid))
    {
        let k = keys.entry(sid.into()).or_default();
        k.0.insert(provider.into());
        k.1.insert(account.into());
    }
    let none = Default::default();
    let applies = |g: &Gap, sid: &str| {
        let (p, a) = keys.get(sid).unwrap_or(&none);
        g.applies(sid, p, a)
    };
    let completeness: Vec<Value> = sids.iter().map(|sid| {
        let own = open["sid_retained"][sid].as_i64();
        let floor = retained_from.max(own.unwrap_or(0));
        let mut hit: Vec<Gap> = gaps.iter().filter(|g| applies(g, sid) && g.hits(since, observed_at)).cloned().collect();
        let synthetic = [(history_from, "before_history"), (floor, "retention")];
        for (bound, reason) in synthetic.into_iter().filter(|(b, _)| since < *b) {
            hit.push(Gap::new(Some(sid.as_str()), None, since, reason).closed(bound));
        }
        if since > observed_at {
            hit.push(Gap::new(Some(sid.as_str()), None, observed_at, "clock_ahead").closed(since));
        }
        json!({"session_id":sid,"since":since,"complete":hit.is_empty(),"retained_from":own,"gaps":hit})
    }).collect();
    if !q.sessions.is_empty() {
        rows.retain(|r| sids.contains(&r.session_id));
        gaps.retain(|g| sids.iter().any(|sid| applies(g, sid)));
    }
    rows.sort_by(|a, b| (a.start, &a.session_id).cmp(&(b.start, &b.session_id)));
    Ok(
        json!({"cut":cut,"fresh":fresh,"history_from":history_from,"retained_from":retained_from,
        "resolution_seconds":M,"gaps":gaps,"rows":rows,"completeness":completeness}),
    )
}

pub fn capability() -> Value {
    json!({"command":"state","args":["--runs","--session","--since"],"cut":["epoch","seq","obs","observed_at"],
        "identity":["boot_id","pid","process_start","account_id"],
        "row_keys":["session_id","provider","account_id","conversation_id","boot_id","pid","process_start","start","start_latest",
            "end","end_earliest","end_reason","held","idle_since","start_obs","end_obs","last_seen","server"],
        "gap_keys":["session_id","provider","account_id","from","to","reason","covered_by","end_obs"],
        "end_rule":"process proof or a held release only; hooks and stop results never end a run",
        "end_reasons":["exited","replaced","reassigned","reboot","released"],
        "gap_reasons":["before_history","retention","observer_down","probe_failed","clock_step","identity_unknown","unobserved_start","clock_ahead"],
        "time_base":"BOOTTIME plus per-boot offset; re-anchored with a clock_step gap","resolution_seconds":M,
        "held":"true, false or null (unknown)","max_sessions":MAX_SESSIONS,"journal":crate::layout::RUNS,
        "retention":{"days":RETAIN_SECONDS / 86_400,"max_rows":MAX_LINES,"per_sid_gaps":PER_SID_GAPS,
            "consequence":"a window older than retained_from is never complete"},
        "providers":{"claude":{"supported":true,"idle":true,"witness":"hooks","held":false},
            "codex":{"supported":true,"idle":true,"witness":null,"held":true,"held_bound":"unbounded while control is unreachable"},
            "antigravity":{"supported":true,"idle":true,"witness":null,"held":false},
            "gemini":{"supported":true,"idle":false,"witness":null,"held":false}}})
}
