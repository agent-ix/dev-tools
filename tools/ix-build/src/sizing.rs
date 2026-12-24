// SPDX-License-Identifier: MIT
//! Request sizes derived from the measured peaks of earlier runs of the same kind.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fmt;
use std::path::Path;

use ix_build::wire::{SizeBasis, SizeDecision};
use ix_trace_rs::implements;
use sha2::{Digest, Sha256};

use crate::config::{Config, MemoryAdmissionMode};
use crate::error::Result;
use crate::memory_history::MemoryHistory;
use crate::model::{MemoryMetric, Phase, Request, State, StopReason};

const NAMED: &str = "request.memory_bytes";
const MEASURED: &str = "history.measured_peak";
const RAISED: &str = "history.raised_after_kill";

/// Separates the maximum that applied from the default key it capped.
const CAPPED: &str = "[caps=";
/// A kill counts against the run's own cap from this share of the cap: the kernel can
/// refuse the last charge slightly below the limit.
const OWN_CAP_PERCENT: u64 = 99;
/// Longer shapes keep a digest instead of the full selection.
const MAX_SHAPE_BYTES: usize = 96;

/// Identity of repeated builds: priority class, repository and command shape.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct Kind(String);

impl Kind {
    #[implements("FR-017-AC-1")]
    pub(crate) fn new(class: &str, repo: &str, command: &[String]) -> Self {
        let repo = if repo.is_empty() { "other" } else { repo };
        Self(format!(
            "{class}/{}/{}",
            plain(repo),
            command_shape(command)
        ))
    }

    pub(crate) fn of(request: &Request) -> Self {
        Self::new(&request.class, &request.telemetry.repo, &request.command)
    }

    /// Every kind too rare to be exported on its own.
    pub(crate) fn folded() -> Self {
        Self("other/other/other".to_owned())
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    /// Class, repository and command shape.
    pub(crate) fn parts(&self) -> [&str; 3] {
        let mut parts = self.0.splitn(3, '/');
        std::array::from_fn(|_| parts.next().unwrap_or("other"))
    }
}

/// Replace every character that history keys and `key=value` output reserve.
fn plain(value: &str) -> String {
    let kept = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.');
    value
        .chars()
        .map(|c| if kept(c) { c } else { '_' })
        .collect()
}

/// The command behind any `env`, `timeout` and `nice` prefixes.
fn unwrapped(command: &[String]) -> &[String] {
    let mut rest = command;
    while let Some(prefix) = rest.first().and_then(|argument| base_name(argument)) {
        let skip = match prefix.as_str() {
            "env" => crate::runtime::env_prefix_length(rest),
            // `timeout [option]... duration command` and `nice [option]... command`.
            "timeout" | "nice" => {
                let mut index = 1;
                while let Some(option) = rest.get(index).filter(|a| a.starts_with('-')) {
                    let separate = matches!(
                        option.as_str(),
                        "-k" | "--kill-after" | "-s" | "--signal" | "-n" | "--adjustment"
                    );
                    index += 1 + usize::from(separate);
                }
                Some(index + usize::from(prefix == "timeout"))
            }
            _ => None,
        };
        match skip.filter(|skip| *skip > 0).and_then(|n| rest.get(n..)) {
            Some(inner) if !inner.is_empty() => rest = inner,
            _ => break,
        }
    }
    rest
}

fn base_name(argument: &str) -> Option<String> {
    Path::new(argument)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
}

/// Package and target selection of a Cargo command, sorted so argument order is ignored.
fn cargo_selection(arguments: &[String]) -> BTreeSet<String> {
    let mut selection = BTreeSet::new();
    let mut arguments = arguments.iter().take_while(|a| *a != "--");
    while let Some(argument) = arguments.next() {
        let (name, inline) = match argument.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => match argument.strip_prefix("-p").filter(|v| !v.is_empty()) {
                Some(package) => ("-p", Some(package)),
                None => (argument.as_str(), None),
            },
        };
        match name {
            "--workspace" | "--all" => {
                selection.insert("workspace".to_owned());
            }
            "--all-targets" | "--lib" | "--bins" | "--tests" | "--examples" | "--benches"
            | "--doc" => {
                selection.insert(name.trim_start_matches('-').to_owned());
            }
            "-p" | "--package" | "--exclude" | "--bin" | "--test" | "--example" | "--bench" => {
                let label = match name {
                    "-p" | "--package" => "p",
                    other => other.trim_start_matches('-'),
                };
                let value = inline.or_else(|| arguments.next().map(String::as_str));
                selection.insert(format!("{label}:{}", plain(value.unwrap_or_default())));
            }
            _ => {}
        }
    }
    selection
}

/// Cargo subcommand with its selection, such as `test+lib+p:name`, or `exec:<program>`.
#[implements("FR-017-AC-1")]
fn command_shape(command: &[String]) -> String {
    let command = unwrapped(command);
    let arguments: Vec<OsString> = command.iter().map(Into::into).collect();
    let shape = if let Some(subcommand) = crate::sample::cargo_subcommand(&arguments, "cargo") {
        let start = command.iter().position(|argument| argument == subcommand);
        let rest = start
            .and_then(|index| command.get(index + 1..))
            .unwrap_or_default();
        std::iter::once(plain(subcommand))
            .chain(cargo_selection(rest))
            .collect::<Vec<_>>()
            .join("+")
    } else {
        match command.first().and_then(|argument| base_name(argument)) {
            Some(program) => format!("exec:{}", plain(&program)),
            None => "other".to_owned(),
        }
    };
    if shape.len() <= MAX_SHAPE_BYTES {
        return shape;
    }
    let digest = Sha256::digest(shape.as_bytes());
    let digest: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    let base = shape.split('+').next().unwrap_or("other");
    format!("{}+{digest}", base.get(..32).unwrap_or(base))
}

/// Where a hard cap came from, stored as the request's `memory_limit_key`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Source {
    /// The caller named the size.
    Named,
    /// The host policy key that supplied the default.
    Policy(String),
    /// The default behind `default` exceeded the maximum in `limit`, which applies instead.
    Capped { limit: String, default: String },
    /// Measured peaks of `runs` earlier runs; `raised` when a memory kill set the size.
    Measured { runs: u32, raised: bool },
}

impl Source {
    /// Decode a stored key; anything that is not a request or history key is a policy key.
    pub(crate) fn parse(key: &str) -> Self {
        let measured = |prefix: &str| {
            key.strip_prefix(prefix)?
                .strip_prefix("[runs=")?
                .strip_suffix(']')?
                .parse::<u32>()
                .ok()
        };
        if key == NAMED {
            Self::Named
        } else if let Some(runs) = measured(MEASURED) {
            Self::Measured {
                runs,
                raised: false,
            }
        } else if let Some(runs) = measured(RAISED) {
            Self::Measured { runs, raised: true }
        } else if let Some((limit, default)) =
            key.strip_suffix(']').and_then(|key| key.split_once(CAPPED))
        {
            Self::Capped {
                limit: limit.to_owned(),
                default: default.to_owned(),
            }
        } else {
            Self::Policy(key.to_owned())
        }
    }

    fn of(request: &Request) -> Option<Self> {
        request.memory_limit_key.as_deref().map(Self::parse)
    }
}

impl fmt::Display for Source {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Named => out.write_str(NAMED),
            Self::Policy(key) => out.write_str(key),
            Self::Capped { limit, default } => write!(out, "{limit}{CAPPED}{default}]"),
            Self::Measured { runs, raised } => {
                let key = if *raised { RAISED } else { MEASURED };
                write!(out, "{key}[runs={runs}]")
            }
        }
    }
}

/// Hard cap and expected use computed from history.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Measured {
    pub cap: u64,
    pub reservation: u64,
    pub runs: u32,
    pub raised: bool,
    /// Job count the size covers; below the requested count when that would not fit.
    pub jobs: u32,
}

impl Measured {
    pub(crate) fn source(self) -> Source {
        Source::Measured {
            runs: self.runs,
            raised: self.raised,
        }
    }
}

/// One retained run of a kind: total bytes at its own job count.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Run {
    pub finished_at_ms: u64,
    pub jobs: u32,
    /// Peak bytes, or at least the cap when the run was killed for exceeding it.
    pub bytes: u64,
    pub killed: bool,
    /// Within the policy window; older runs are retained only as the largest peaks.
    pub recent: bool,
}

/// What a memory kill ran into.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum KillCause {
    OwnCap,
    NestedScope,
    /// The limit shared by all leases, or the host.
    SharedLimit,
    Unknown,
}

impl KillCause {
    const fn as_str(self) -> &'static str {
        match self {
            Self::OwnCap => "own_cap",
            Self::NestedScope => "nested_scope",
            Self::SharedLimit => "shared_limit",
            Self::Unknown => "unknown",
        }
    }
}

/// Attribute a memory kill from the peak measured against the request's own cap.
#[implements("FR-017-AC-2")]
pub(crate) fn kill_cause(request: &Request) -> Option<KillCause> {
    if request.stop != Some(StopReason::MemoryCap) {
        return None;
    }
    let record = request.lease_record.as_ref();
    let nested = record.is_some_and(|record| {
        record
            .oom_scope
            .as_ref()
            .is_some_and(|scope| Some(scope) != record.memory_scope.as_ref())
    });
    if nested {
        return Some(KillCause::NestedScope);
    }
    let sample = record.and_then(|record| record.memory_sample.as_ref());
    let peak = request
        .peak_rss_bytes
        .max(sample.map(|sample| sample.bytes))
        .unwrap_or(0);
    let reached = request
        .memory_cap_bytes
        .is_some_and(|cap| u128::from(peak) * 100 >= u128::from(cap) * u128::from(OWN_CAP_PERCENT));
    Some(if reached {
        KillCause::OwnCap
    } else if sample.is_some_and(|sample| sample.metric == MemoryMetric::CgroupMemoryPeak) {
        // The kernel's own peak for the scope stayed below the scope's limit.
        KillCause::SharedLimit
    } else {
        KillCause::Unknown
    })
}

fn percent(bytes: u64, percent: u64) -> u64 {
    let scaled = (u128::from(bytes) * u128::from(percent)).div_ceil(100);
    u64::try_from(scaled).unwrap_or(u64::MAX)
}

/// Largest size policy lets history grant to a request of this class.
fn ceiling(config: &Config, class: &str) -> u64 {
    let class_cap = config
        .memory_cap_by_class
        .get(class)
        .copied()
        .unwrap_or(u64::MAX);
    let budget = match config.memory_admission {
        MemoryAdmissionMode::LeaseAccounted => config.memory_budget_bytes.unwrap_or(0),
        MemoryAdmissionMode::LiveAvailable => u64::MAX,
    };
    config
        .request_memory_cap()
        .unwrap_or(0)
        .min(class_cap)
        .min(budget)
}

/// `bytes` measured with `from` jobs, in proportion to `to` jobs.
fn proportional(bytes: u64, from: u32, to: u32) -> u64 {
    let scaled = (u128::from(bytes) * u128::from(to.max(1))).div_ceil(u128::from(from.max(1)));
    u64::try_from(scaled).unwrap_or(u64::MAX)
}

/// Retained runs that decide a kind's size, with the policy percentages applied to them.
struct Evidence {
    /// Finished runs, and the kills no later run has answered, newest first.
    runs: Vec<Run>,
    unanswered_kills: usize,
    /// Leading `runs` that finished after the kind's last kill.
    since_kill: usize,
    min_runs: usize,
    headroom: u64,
    raise: u64,
}

impl Evidence {
    /// `runs` are newest first. A kill is answered once a later run finished with a peak
    /// at or above the killed cap; that peak then speaks for the kind.
    #[implements("FR-017-AC-2")]
    fn new(runs: Vec<Run>, config: &Config) -> Self {
        let since_kill = runs.iter().take_while(|run| !run.killed).count();
        let mut largest_later = 0;
        let runs: Vec<_> = runs
            .into_iter()
            .filter(|run| {
                if run.killed {
                    return run.bytes > largest_later;
                }
                largest_later = largest_later.max(run.bytes);
                true
            })
            .collect();
        let headroom = 100 + u64::from(config.memory_history_headroom_percent);
        Self {
            unanswered_kills: runs.iter().filter(|run| run.killed).count(),
            since_kill,
            min_runs: config.memory_history_min_runs,
            headroom,
            raise: headroom.max(100 + u64::from(config.memory_kill_raise_percent)),
            runs,
        }
    }

    /// Enough runs with at least `jobs` finished since the last kill to size the kind
    /// from finished runs again.
    #[implements("FR-017-AC-16")]
    fn recovered(&self, jobs: u32) -> bool {
        let clean = self.runs.iter().take(self.since_kill);
        clean.filter(|run| run.jobs >= jobs).count() >= self.min_runs
    }

    fn forget_kills(&mut self) {
        self.runs.retain(|run| !run.killed);
        self.unanswered_kills = 0;
    }

    /// Jobs to grant: the largest count up to the requested one that fits, if ix-build
    /// sets the count, and at least one.
    fn jobs(&self, demand: &Demand<'_>, ceiling: u64) -> u32 {
        let requested = demand.jobs.max(1);
        if !demand.adjustable {
            return requested;
        }
        let mut counts = (1..=requested).rev();
        counts.find(|n| self.fits(*n, ceiling)).unwrap_or(1)
    }

    /// Enough runs used at least `jobs` to bound that count directly.
    #[implements("FR-017-AC-13")]
    fn covers(&self, jobs: u32) -> bool {
        self.runs.iter().filter(|run| run.jobs >= jobs).count() >= self.min_runs
    }

    /// Bytes a run predicts for `jobs`. A run with at least as many jobs is a direct
    /// bound; one with fewer is scaled up until enough runs cover `jobs`.
    fn demand(&self, run: &Run, jobs: u32) -> u64 {
        if run.jobs >= jobs || self.covers(jobs) {
            run.bytes
        } else {
            proportional(run.bytes, run.jobs, jobs)
        }
    }

    fn allowance(&self, run: &Run, bytes: u64) -> u64 {
        percent(
            bytes,
            if run.killed {
                self.raise
            } else {
                self.headroom
            },
        )
    }

    fn cap(&self, jobs: u32) -> u64 {
        let sizes = self.runs.iter();
        sizes
            .map(|run| self.allowance(run, self.demand(run, jobs)))
            .max()
            .unwrap_or(0)
    }

    /// Whether `jobs` can run below `ceiling`: enough runs already did, or the size in
    /// proportion to the job count fits.
    #[implements("FR-017-AC-10")]
    fn fits(&self, jobs: u32, ceiling: u64) -> bool {
        let proven = self.unanswered_kills == 0
            && self.covers(jobs)
            && self.runs.iter().all(|run| run.bytes <= ceiling);
        proven
            || self.runs.iter().all(|run| {
                let bytes = if run.jobs > jobs {
                    proportional(run.bytes, run.jobs, jobs)
                } else {
                    self.demand(run, jobs)
                };
                self.allowance(run, bytes) <= ceiling
            })
    }

    /// Nearest-rank percentile of the recent peaks. Runs scaled up from fewer jobs also
    /// stand on their own, so a few small direct runs cannot pull the value down.
    fn typical(&self, jobs: u32, percentile: u32) -> u64 {
        let rank = |mut demands: Vec<u64>| {
            demands.sort_unstable();
            let rank = demands
                .len()
                .saturating_mul(usize::try_from(percentile).unwrap_or(100))
                .div_ceil(100);
            demands.get(rank.saturating_sub(1)).copied().unwrap_or(0)
        };
        let recent = || self.runs.iter().filter(|run| run.recent);
        let all = rank(recent().map(|run| self.demand(run, jobs)).collect());
        if self.covers(jobs) {
            return all;
        }
        let fewer = recent().filter(|run| run.jobs < jobs);
        all.max(rank(fewer.map(|run| self.demand(run, jobs)).collect()))
    }

    fn largest(&self, jobs: u32) -> u64 {
        let demands = self.runs.iter().map(|run| self.demand(run, jobs));
        demands.max().unwrap_or(0)
    }
}

/// What a request asks of its kind's history.
pub(crate) struct Demand<'a> {
    pub class: &'a str,
    pub kind: Kind,
    pub jobs: u32,
    /// ix-build sets the command's job count, so it can grant fewer.
    pub adjustable: bool,
    /// The policy default cap at these jobs, when policy can grant it.
    pub default_cap: Option<u64>,
}

/// Size a request from its kind's retained runs, or `None` when the policy default applies.
#[implements(
    "FR-017-AC-1",
    "FR-017-AC-2",
    "FR-017-AC-3",
    "FR-017-AC-10",
    "FR-017-AC-11",
    "FR-017-AC-16"
)]
pub(crate) fn measure(
    history: &MemoryHistory,
    config: &Config,
    demand: &Demand<'_>,
) -> Option<Measured> {
    let ceiling = ceiling(config, demand.class);
    // A minimum above the retained window turns history sizing off.
    if ceiling == 0 || config.memory_history_min_runs > config.memory_rss_window_requests {
        return None;
    }
    let mut evidence = Evidence::new(history.runs(&demand.kind, config), config);
    let mut jobs = evidence.jobs(demand, ceiling);
    if evidence.unanswered_kills > 0 && evidence.recovered(jobs) {
        evidence.forget_kills();
        jobs = evidence.jobs(demand, ceiling);
    }
    let recent = evidence.runs.iter().filter(|run| run.recent).count();
    let kills = evidence.unanswered_kills;
    if recent < config.memory_history_min_runs && kills == 0 {
        return None;
    }
    let mut cap = evidence.cap(jobs).max(config.memory_history_min_bytes);
    if kills > 0 {
        cap = cap.max(demand.default_cap.unwrap_or(ceiling));
    }
    if kills > 1 {
        cap = ceiling;
    }
    let cap = cap.min(ceiling);
    let reservation = if kills > 0 {
        cap
    } else {
        let typical = evidence.typical(jobs, config.memory_history_reserve_percentile);
        let largest = evidence.largest(jobs);
        let spread = u128::from(typical) * u128::from(config.memory_history_spread_limit);
        let expected = if u128::from(largest) > spread {
            largest
        } else {
            typical
        };
        percent(
            expected,
            100 + u64::from(config.memory_history_reserve_headroom_percent),
        )
        .max(config.memory_history_min_bytes)
        .min(cap)
    };
    Some(Measured {
        cap,
        reservation,
        runs: u32::try_from(evidence.runs.len()).unwrap_or(u32::MAX),
        raised: kills > 0,
        jobs,
    })
}

/// Memory expected at the peak of an admitted lease: its measured reservation, or
/// the policy share of the cap when nothing was measured.
pub(crate) fn expected_peak(request: &Request, config: &Config, cap: u64) -> u64 {
    match (Source::of(request), request.memory_reservation_bytes) {
        (Some(Source::Measured { .. }), Some(reservation)) => reservation.min(cap),
        _ => config.expected_memory_peak(cap),
    }
}

/// Report the size asked, granted and reserved, with the reason for it. A queued
/// request reports the size it would be granted now.
#[implements("FR-017-AC-7")]
pub(crate) fn decision(
    state: &State,
    request: &Request,
    config: &Config,
) -> Result<Option<SizeDecision>> {
    let (cap, reservation, source) = if request.phase == Phase::Queued {
        let active = state.used().saturating_add(request.units);
        let allocation = crate::runtime::allocation(state, request, config, active)?;
        (
            Some(allocation.cap),
            allocation.reservation,
            Some(allocation.source),
        )
    } else {
        (
            request.memory_cap_bytes,
            request.memory_reservation_bytes,
            Source::of(request),
        )
    };
    let Some(source) = source else {
        return Ok(None);
    };
    let (basis, runs) = match &source {
        Source::Named => (SizeBasis::Request, 0),
        Source::Policy(_) => (SizeBasis::PolicyDefault, 0),
        Source::Capped { .. } => (SizeBasis::PolicyDefaultCapped, 0),
        Source::Measured { runs, raised: true } => (SizeBasis::RaisedAfterKill, *runs),
        Source::Measured { runs, .. } => (SizeBasis::History, *runs),
    };
    Ok(Some(SizeDecision {
        kind: Kind::of(request).as_str().to_owned(),
        basis,
        source: source.to_string(),
        runs,
        asked_memory_bytes: (source == Source::Named)
            .then_some(request.memory_cap_bytes)
            .flatten(),
        granted_memory_bytes: cap,
        reserved_memory_bytes: reservation.or(cap),
        peak_memory_bytes: request.peak_rss_bytes,
    }))
}

/// One caller line: outcome, what the request waited for, and why it got its size.
#[implements("FR-017-AC-7")]
pub(crate) fn result_line(
    state: &State,
    request: &Request,
    config: &Config,
    clock: u64,
) -> Result<String> {
    let trace = request.trace_snapshot(clock);
    let mut waits: Vec<_> = trace
        .blocked_reasons
        .iter()
        .filter(|block| block.seconds > 0.0)
        .collect();
    waits.sort_by(|a, b| b.seconds.total_cmp(&a.seconds));
    let waited_for = if waits.is_empty() {
        "none".to_owned()
    } else {
        waits
            .iter()
            .map(|block| format!("{}:{:.1}s", block.reason, block.seconds))
            .collect::<Vec<_>>()
            .join(",")
    };
    let mut line = format!(
        "result request={} state={} class={} waited={:.1}s waited_for={waited_for}",
        request.id.0, trace.lifecycle_state, request.class, trace.queued_seconds
    );
    if let Some(cause) = kill_cause(request) {
        line.push_str(&format!(" killed_by={}", cause.as_str()));
    }
    if let Some(size) = decision(state, request, config)? {
        let bytes = |value: Option<u64>, absent: &str| {
            value.map_or_else(|| absent.to_owned(), |bytes| bytes.to_string())
        };
        line.push_str(&format!(
            " size_asked={} size_granted={} size_reserved={} size_peak={} size_basis={} size_runs={} kind={}",
            bytes(size.asked_memory_bytes, "none"),
            bytes(size.granted_memory_bytes, "unlimited"),
            bytes(size.reserved_memory_bytes, "none"),
            bytes(size.peak_memory_bytes, "unmeasured"),
            size.basis.as_str(),
            size.runs,
            size.kind,
        ));
    }
    Ok(line)
}
