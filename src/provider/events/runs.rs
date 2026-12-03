//! SR-1 (contract 1.75.0): session runs as events at the roster cut. [`fold`] turns one roster
//! observation into `run_started`, `run_ended` and `run_gap` events. Time is CLOCK_BOOTTIME plus
//! a per-boot offset, re-anchored behind a `clock_step` gap; only process proof ends a run.
use super::{Event, State, event, source};
use crate::provider::ProviderId;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Observation spacing that still counts as continuous coverage.
pub const M: i64 = 60;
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
    /// The provider-side owner (a shared Codex app-server: pid, /proc start).
    #[serde(default)]
    pub server: Option<(u32, u64)>,
    #[serde(default)]
    pub attached: bool,
}
impl Process {
    /// The process of a public session row; None without an identity (pid or start 0).
    pub fn of(row: &Value, provider: ProviderId, pid: u32, process_start: u64) -> Option<Self> {
        let row = json!({"session_id":row["id"],"conversation_id":row["conversation_id"],
            "account_id":row["account_id"],"provider":provider,"pid":pid,"process_start":process_start,
            "attached":row["attachment"].is_object()});
        serde_json::from_value(row)
            .ok()
            .filter(|p: &Self| p.pid > 0 && p.process_start > 0)
    }
}

/// A provider-side owner's read for one account (only Codex has one: the shared app-server).
#[derive(Clone, Debug, Default)]
pub struct Owner {
    pub server: Option<(u32, u64)>,
    /// An error or no answer in time: `held` is unknown.
    pub failed: bool,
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
    /// Scopes (provider, account; "" = every account) whose probe failed.
    pub failed: BTreeSet<(String, String)>,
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
        let shown = || Some((row["pid"].as_u64()? as u32, row["process_start"].as_u64()?));
        let id = identity.or_else(shown);
        match id.and_then(|(pid, start)| Process::of(row, provider, pid, start)) {
            Some(p) => self.running.push(Process { server, ..p }),
            None => {
                let s = |k: &str| row[k].as_str().unwrap_or_default().to_owned();
                let provider = provider.as_str().into();
                self.unknown.push((s("id"), provider, s("account_id")));
            }
        }
    }
    /// A scope whose probe failed (`account_id` "": the whole provider).
    pub fn fail(&mut self, provider: ProviderId, account_id: &str) {
        self.failed
            .insert((provider.as_str().into(), account_id.into()));
    }
}

/// One open run (incarnation); its true start is in [start, start_latest].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct Run {
    pub(super) p: Process,
    boot_id: String,
    start: i64,
    start_latest: i64,
    /// true | false | null (unknown: the owner could not be read).
    held: Option<bool>,
    last_seen: i64,
    /// The first /proc proof that it is gone (the legacy `exited` instant while held).
    gone_at: Option<i64>,
    started_at: Option<i64>,
    legacy: i64,
}
/// One gap; a null key means "all". `to` is null while it is open.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct Gap {
    session_id: Option<String>,
    provider: Option<String>,
    account_id: Option<String>,
    from: i64,
    to: Option<i64>,
    reason: String,
    covered_by: Vec<String>,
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
}

/// The run fold's part of the events state, with the journal's epoch and trim record.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Runs {
    epoch: String,
    pub(super) epoch_at: i64,
    pub(super) oldest_at: i64,
    pub(super) dropped_through: u64,
    pub(super) dropped_run_at: Option<i64>,
    observed_at: i64,
    last_b: f64,
    last_boot_id: Option<String>,
    offset: f64,
    /// Base time of the previous good observation.
    last_t: Option<i64>,
    pub(super) open: Vec<Run>,
    gaps: Vec<Gap>,
}
impl Runs {
    /// A missing or unparsable events state (an empty epoch) starts a new epoch.
    pub(super) fn mint(&mut self) {
        if self.epoch.is_empty() {
            self.epoch = uuid::Uuid::new_v4().to_string();
            self.epoch_at = crate::daemon::now();
        }
    }
    fn drain_gaps(&mut self, f: impl Fn(&Gap) -> bool) -> Vec<Gap> {
        let (out, kept) = std::mem::take(&mut self.gaps).into_iter().partition(f);
        self.gaps = kept;
        out
    }
    fn open_gap(&mut self, gap: Gap) {
        let key = |g: &Gap| (g.reason.clone(), g.session_id.clone(), g.scope());
        if !self.gaps.iter().any(|g| key(g) == key(&gap)) {
            self.gaps.push(gap);
        }
    }
}

/// A run's `run_started`, or with `end` its `run_ended`; for the providers the supervisor has
/// bounded since 1.73.11 also its `session_*` at `legacy` (None: the epoch's unannounced baseline).
fn boundary(run: &Run, end: Option<(i64, &str)>, legacy: Option<i64>, fresh: &mut Vec<Event>) {
    let p = &run.p;
    let mut detail = json!({"account_id":p.account_id,"boot_id":run.boot_id,"pid":p.pid,
        "process_start":p.process_start,"start":run.start,"start_latest":run.start_latest,"server":p.server});
    let mut old = json!({"account_id":p.account_id,"pid":p.pid,
        "process_start":p.process_start,"started_at":run.started_at});
    let (kind, at) = match end {
        Some((end, reason)) => {
            detail["end_earliest"] = json!(run.last_seen.max(run.start));
            detail["reason"] = json!(reason);
            old["last_seen_at"] = json!(run.last_seen);
            let replaced = matches!(reason, "replaced" | "reassigned");
            old["reason"] = json!(if replaced { "replaced" } else { "exited" });
            ("ended", end.max(run.start))
        }
        None => ("started", run.start),
    };
    let (id, c) = (Some(p.session_id.clone()), Some(p.conversation_id.as_str()));
    let e = |kind: String, at, d| event(p.provider, id.clone(), c, &kind, at, "supervisor", d);
    fresh.push(e(format!("run_{kind}"), at, detail));
    if let Some(at) = legacy.filter(|_| source(p.provider) == Some("supervisor")) {
        fresh.push(e(format!("session_{kind}"), at, old));
    }
}

/// A closed gap's `run_gap`, once per provider it applies to.
fn gap_events(g: &Gap, fresh: &mut Vec<Event>) {
    for p in ProviderId::ALL {
        if g.provider.as_deref().is_none_or(|q| q == p.as_str()) {
            let (id, at) = (g.session_id.clone(), g.to.unwrap_or(g.from));
            fresh.push(event(p, id, None, "run_gap", at, "supervisor", json!(g)));
        }
    }
}

/// A gone run's hold (None: unknown). Busy keeps it; not busy, not loaded or no server frees it
/// only from the run's own server or once that server is gone (REVIEW-3 H1).
fn held(run: &Run, owners: &BTreeMap<String, Owner>) -> Option<bool> {
    let o = owners.get(&run.p.account_id).cloned().unwrap_or_default();
    let own = run.p.server.is_none_or(|(pid, start)| {
        o.server == Some((pid, start)) || crate::external::attachment_definitely_gone(pid, start)
    });
    match o.busy.get(&run.p.conversation_id) {
        _ if o.failed => None,
        Some(true) => Some(true),
        _ => own.then_some(false),
    }
}

/// The cut: the epoch, the journal's last seq and retained history, and the last fold's time.
pub(super) fn cut(s: &State) -> Value {
    let r = &s.runs;
    let oldest = (s.oldest_seq > 0).then(|| json!({"seq":s.oldest_seq,"at":r.oldest_at}));
    let dropped = (r.dropped_through > 0)
        .then(|| json!({"through_seq":r.dropped_through,"run_at":r.dropped_run_at}));
    json!({"epoch":r.epoch,"epoch_at":r.epoch_at,"seq":s.latest_seq,"oldest":oldest,
        "dropped":dropped,"observed_at":r.observed_at})
}

/// Fold one roster observation into run events; true when it was stale (an older B on the same
/// boot) and folded nothing.
pub(super) fn fold(r: &mut Runs, mut obs: Observation, fresh: &mut Vec<Event>) -> bool {
    // Two rows can show one process (duplicate catalog rows): the attached, else the first.
    obs.running.sort_by_key(|p| !p.attached);
    let mut claimed = BTreeSet::new();
    obs.running
        .retain(|p| claimed.insert((p.conversation_id.clone(), p.pid, p.process_start)));
    let same = obs.boot.is_some() && r.last_boot_id == obs.boot;
    if same && obs.b < r.last_b {
        return true;
    }
    let Some(boot) = obs.boot.clone() else {
        // An unreadable boot id fails every scope and folds nothing else.
        r.observed_at = obs.wall as i64;
        let from = r.last_t.unwrap_or(r.observed_at);
        r.open_gap(Gap::new(None, None, from, "probe_failed"));
        return false;
    };
    let (mut closed, mut closing) = (vec![], vec![]);
    let anchor = obs.wall - obs.b;
    let step = (anchor - r.offset).abs() > STEP;
    if !same {
        // A new boot: every open run ended no later than its origin.
        for run in std::mem::take(&mut r.open) {
            closed.push((run, anchor as i64, "reboot"));
        }
    } else if step {
        let (old, new) = ((obs.b + r.offset) as i64, obs.wall as i64);
        closing.push(Gap::new(None, None, old.min(new), "clock_step").closed(old.max(new)));
    }
    r.offset = if !same || step { anchor } else { r.offset };
    (r.last_b, r.last_boot_id) = (obs.b, obs.boot.clone());
    let offset = r.offset;
    let t = |b: f64| (b + offset).floor() as i64;
    let at = t(obs.b);
    r.observed_at = at;
    // Ends, decided before the proof instant is taken. A gone run stays open while held, and an
    // unknown hold fails its scope.
    let shows = |p: &Process, run: &Run| {
        (p.pid, p.process_start, &p.account_id)
            == (run.p.pid, run.p.process_start, &run.p.account_id)
    };
    let mut failed = obs.failed.clone();
    let mut ending = vec![];
    for (i, run) in r.open.iter_mut().enumerate() {
        let (pid, start) = (run.p.pid, run.p.process_start);
        let row = obs
            .running
            .iter()
            .find(|p| p.session_id == run.p.session_id);
        let moved = obs
            .running
            .iter()
            .any(|p| (p.pid, p.process_start) == (pid, start));
        let reason = match row {
            Some(p) if shows(p, run) => {
                (run.last_seen, run.held, run.p.server) = (at, Some(false), p.server);
                continue;
            }
            Some(_) => Some("replaced"),
            None if moved => Some("reassigned"),
            None if crate::external::attachment_definitely_gone(pid, start) => {
                match held(run, &obs.owners) {
                    Some(false) if run.held != Some(false) => Some("released"),
                    Some(false) => Some("exited"),
                    hold => {
                        let scope = (run.p.provider.as_str().into(), run.p.account_id.clone());
                        failed.extend(Some(scope).filter(|_| hold.is_none()));
                        run.held = hold;
                        None
                    }
                }
            }
            None => continue,
        };
        ending.push((i, reason));
    }
    let now = t(obs.now_b.unwrap_or_else(|| clock().0));
    for (i, reason) in ending.into_iter().rev() {
        r.open[i].gone_at.get_or_insert(now);
        if let Some(reason) = reason {
            closed.push((r.open.remove(i), now, reason));
        }
    }
    // Coverage per scope: observations over M apart (or after the epoch began) and failing
    // probes are gaps.
    let observed = r.last_t.unwrap_or(r.epoch_at);
    if at - observed > M {
        closing.push(Gap::new(None, None, observed, "observer_down").closed(at));
    }
    let scope_gap = |g: &Gap| g.reason == "probe_failed" && g.session_id.is_none();
    let failing = r.gaps.iter().filter(|g| scope_gap(g));
    let failing: BTreeSet<_> = failing.map(Gap::scope).collect();
    let prev = r.last_t.filter(|p| at - p <= M).map(|p| p.min(at));
    let good = |scope| prev.filter(|_| !failing.contains(&scope) && !failed.contains(&scope));
    let last = r.last_t.unwrap_or(at);
    let healed = r.drain_gaps(|g| scope_gap(g) && !failed.contains(&g.scope()));
    closing.extend(healed.into_iter().map(|g| g.closed(at)));
    for (provider, account) in &failed {
        let scope = Some((provider.as_str(), account.as_str()));
        r.open_gap(Gap::new(None, scope, last, "probe_failed"));
    }
    // Starts: the process start (through the same time base) when born after the scope's
    // previous good observation, else that observation; without one, this observation.
    let hz = crate::api::boot_clock().map_or(100.0, |(_, hz)| hz as f64);
    let mut started = vec![];
    for p in &obs.running {
        if r.open.iter().any(|run| run.p.session_id == p.session_id) {
            continue;
        }
        let born = t(p.process_start as f64 / hz).min(at);
        let scope = (p.provider.as_str().into(), p.account_id.clone());
        let (mut start, start_latest) = match good(scope) {
            Some(prev) if born > prev => (born, born),
            Some(prev) => (prev, at),
            None => (at, at),
        };
        // N4: a run after its sid's identity_unknown gap starts no later than the gap or its
        // process start, and covers the gap.
        let unknown = |g: &Gap| {
            g.reason == "identity_unknown" && g.session_id.as_deref() == Some(&p.session_id)
        };
        for mut g in r.drain_gaps(unknown) {
            start = start.min(g.from).min(born);
            g.covered_by.push(p.session_id.clone());
            closing.push(g.closed(at));
        }
        // 1.73.11: the legacy start is the process start when after the previous observation, so
        // a replaced run's legacy end (no later than it) keeps its instant too.
        let after = r.last_t.is_some_and(|p| born > p);
        let legacy = if after { born } else { at };
        started.push(Run {
            p: p.clone(),
            boot_id: boot.clone(),
            start,
            start_latest,
            held: Some(false),
            last_seen: at,
            gone_at: None,
            started_at: super::super::claude::process_started_at(p.process_start),
            legacy,
        });
    }
    // A running row without an identity opens its sid's identity_unknown gap (from the scope's
    // previous good observation); one whose sid no longer shows that closes uncovered.
    for (sid, provider, account) in &obs.unknown {
        let from = good((provider.clone(), account.clone())).unwrap_or(at);
        let scope = Some((provider.as_str(), account.as_str()));
        r.open_gap(Gap::new(Some(sid), scope, from, "identity_unknown"));
    }
    let stopped = |g: &Gap| {
        let unknown = |u: &(String, String, String)| g.session_id.as_ref() == Some(&u.0);
        g.reason == "identity_unknown" && !obs.unknown.iter().any(unknown)
    };
    closing.extend(r.drain_gaps(stopped).into_iter().map(|g| g.closed(at)));
    for (run, end, reason) in &closed {
        let next = started.iter().find(|n| n.p.session_id == run.p.session_id);
        let legacy = next.map_or(run.gone_at.unwrap_or(*end), |n| n.legacy.min(*end));
        boundary(run, Some((*end, reason)), Some(legacy), fresh);
    }
    let baseline = r.last_t.is_none();
    for run in &started {
        boundary(run, None, Some(run.legacy).filter(|_| !baseline), fresh);
    }
    closing.iter().for_each(|g| gap_events(g, fresh));
    r.open.extend(started);
    r.last_t = Some(at);
    false
}

pub(super) fn capability() -> Value {
    json!({"since_contract":"1.75.0","kinds":["run_started","run_ended","run_gap"],"providers":ProviderId::ALL,"source":"supervisor",
        "identity":["boot_id","pid","process_start","account_id"],"started_keys":["account_id","boot_id","pid","process_start","start","start_latest","server"],
        "ended_adds":["end_earliest","reason"],"end_reasons":["exited","replaced","reassigned","reboot","released"],"resolution_seconds":M,
        "gap_keys":["session_id","provider","account_id","from","to","reason","covered_by"],"gap_reasons":["observer_down","probe_failed","clock_step","identity_unknown"],
        "cut":["epoch","epoch_at","seq","oldest","dropped","observed_at"],"dropped_run_at_kinds":["run_ended","run_gap","session_started (hook)"]})
}
