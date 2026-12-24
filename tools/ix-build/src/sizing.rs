// SPDX-License-Identifier: MIT
//! Request sizes derived from the measured peaks of earlier runs of the same kind.

use std::fmt;

use ix_build::wire::{SizeBasis, SizeDecision};
use ix_trace_rs::implements;

use crate::config::{Config, MemoryAdmissionMode};
use crate::error::Result;
use crate::memory_history::MemoryHistory;
use crate::model::{Phase, Request, State};
use crate::telemetry::EventTelemetry;

const NAMED: &str = "request.memory_bytes";
const MEASURED: &str = "history.measured_peak";
const RAISED: &str = "history.raised_after_kill";

/// Identity of repeated builds: priority class, repository and command shape.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct Kind(String);

impl Kind {
    #[implements("FR-017-AC-1")]
    pub(crate) fn new(class: &str, telemetry: &EventTelemetry) -> Self {
        let part = |value: &str| {
            if value.is_empty() {
                "other".to_owned()
            } else {
                value.replace(['/', '#'], "_")
            }
        };
        Self(format!(
            "{class}/{}/{}",
            part(&telemetry.repo),
            part(&telemetry.subcommand)
        ))
    }

    pub(crate) fn of(request: &Request) -> Self {
        Self::new(&request.class, &request.telemetry)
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

/// Where a hard cap came from, stored as the request's `memory_limit_key`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Source {
    /// The caller named the size.
    Named,
    /// The host policy key that supplied the default.
    Policy(String),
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
}

/// True when this request's own cap ended it; a nested scope's kill says nothing about the cap.
#[implements("FR-017-AC-2")]
pub(crate) fn killed_by_own_cap(request: &Request) -> bool {
    let nested = request.lease_record.as_ref().is_some_and(|record| {
        record
            .oom_scope
            .as_ref()
            .is_some_and(|scope| Some(scope) != record.memory_scope.as_ref())
    });
    request.stop == Some(crate::model::StopReason::MemoryCap) && !nested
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

/// Size `jobs` parallel jobs of a kind from its retained runs, or `None` when the
/// policy default applies. `default_cap` is that default, when policy can grant it.
#[implements("FR-017-AC-1", "FR-017-AC-2", "FR-017-AC-3")]
pub(crate) fn measure(
    history: &MemoryHistory,
    config: &Config,
    class: &str,
    kind: &Kind,
    jobs: u32,
    default_cap: Option<u64>,
) -> Option<Measured> {
    let ceiling = ceiling(config, class);
    // A minimum above the retained window turns history sizing off.
    if ceiling == 0 || config.memory_history_min_runs > config.memory_rss_window_requests {
        return None;
    }
    let runs = history.runs(kind, config.memory_rss_window_requests);
    let killed = runs.iter().any(|run| run.killed);
    let enough = runs.len() >= config.memory_history_min_runs;
    if !enough && !killed {
        return None;
    }
    let jobs = u64::from(jobs.max(1));
    // More jobs never need less memory, so a run at this job count or above bounds
    // the request directly. Otherwise assume memory grows in step with the jobs.
    let covered = runs.iter().any(|run| u64::from(run.jobs) >= jobs);
    let demand = |run: &Run| {
        if covered {
            run.bytes
        } else {
            let ran = u64::from(run.jobs.max(1));
            let scaled = (u128::from(run.bytes) * u128::from(jobs)).div_ceil(u128::from(ran));
            u64::try_from(scaled).unwrap_or(u64::MAX)
        }
    };
    let headroom = 100 + u64::from(config.memory_history_headroom_percent);
    let raise = 100 + u64::from(config.memory_kill_raise_percent);
    let allowance = |run: &Run| {
        percent(
            demand(run),
            if run.killed {
                raise.max(headroom)
            } else {
                headroom
            },
        )
    };
    let largest = runs.iter().max_by_key(|run| allowance(run))?;
    let mut cap = allowance(largest).max(config.memory_history_min_bytes);
    if !enough {
        cap = cap.max(default_cap.unwrap_or(0));
    }
    let cap = cap.min(ceiling);
    let reservation = if runs.first().is_some_and(|newest| newest.killed) {
        cap
    } else {
        let mut demands: Vec<_> = runs.iter().map(demand).collect();
        demands.sort_unstable();
        let rank = demands
            .len()
            .saturating_mul(usize::try_from(config.memory_history_reserve_percentile).ok()?)
            .div_ceil(100);
        percent(*demands.get(rank.saturating_sub(1))?, headroom)
            .max(config.memory_history_min_bytes)
            .min(cap)
    };
    Some(Measured {
        cap,
        reservation,
        runs: u32::try_from(runs.len()).unwrap_or(u32::MAX),
        raised: largest.killed,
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
