// SPDX-License-Identifier: MIT
//! Bounded, identity-bound RSS history per class and per kind, independent of request pruning.

use crate::config::Config;
use crate::model::{Phase, Request};
use crate::sizing::{KillCause, Kind, Run, raised_cap};
use ix_trace_rs::implements;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Separates a kind from the job count of its runs in a history key; class keys never contain it.
const JOBS: &str = "#j";
/// `reason` of a run that exceeded its own cap.
const KILLED: &str = "rss_cap";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Observation {
    request_id: String,
    generation: u64,
    finished_at_ms: u64,
    /// How the run ended. For a killed run, whose peak is its cap: `Failed` until a run
    /// that started later finishes at the raised size, then `Succeeded`. ix-build 0.2.0
    /// refuses unknown fields, so the record states this here.
    phase: Phase,
    exit_code: Option<i32>,
    signal: Option<i32>,
    reason: Option<String>,
    per_job: u64,
}

impl Observation {
    fn killed(&self) -> bool {
        self.reason.as_deref() == Some(KILLED)
    }

    fn proven(&self) -> bool {
        self.killed() && self.phase == Phase::Succeeded
    }

    fn matches(&self, request: &Request) -> bool {
        self.request_id == request.id.0
            && self.generation == request.worker_generation
            && request.ended_at_ms == Some(self.finished_at_ms)
            && (self.killed() || self.phase == request.phase)
            && self.exit_code == request.exit_code
            && self.signal == request.signal
            && self.reason == request.reason
    }
}

fn peak_period_ms(config: &Config) -> u64 {
    u64::from(config.memory_history_peak_days).saturating_mul(24 * 60 * 60 * 1000)
}

/// Keep the newest `window` runs, and older runs of the period that peaked above every
/// later run. At most `window` older runs stay, the smallest going first.
#[implements("FR-017-AC-12")]
fn retain_peaks(samples: &mut Vec<Observation>, window: usize, period_ms: u64) {
    let newest = samples.last().map_or(0, |sample| sample.finished_at_ms);
    let mut largest_later = 0;
    let mut older = Vec::new();
    let mut recent = Vec::new();
    for (age, sample) in std::mem::take(samples).into_iter().rev().enumerate() {
        let peak = sample.per_job > largest_later;
        if peak {
            largest_later = sample.per_job;
        }
        if age < window {
            recent.push(sample);
        } else if peak && newest.saturating_sub(sample.finished_at_ms) <= period_ms {
            older.push(sample);
        }
    }
    let excess = older.len().saturating_sub(window);
    samples.extend(older.into_iter().skip(excess).rev());
    samples.extend(recent.into_iter().rev());
}

/// Rolling per-job peak RSS observations, oldest first within each key: a priority
/// class, or a kind together with the job count of its runs.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(transparent)]
pub(crate) struct MemoryHistory(BTreeMap<String, Vec<Observation>>);

impl MemoryHistory {
    /// Trace: FR-005-AC-4
    pub(crate) fn record(&mut self, request: &Request, config: &Config) {
        self.record_class(request, config.memory_rss_window_requests);
        self.record_kind(request, config);
    }

    fn record_class(&mut self, request: &Request, window: usize) {
        let Some(peak) = request.peak_rss_bytes else {
            return;
        };
        if let Some(samples) = self.push(request.class.clone(), request, peak) {
            let excess = samples.len().saturating_sub(window);
            samples.drain(..excess);
        }
    }

    /// Retain a run that shows what its kind needs: one that ended by itself, or one
    /// killed by its own cap, which needed at least that cap.
    #[implements("FR-017-AC-1", "FR-017-AC-2", "FR-017-AC-16")]
    fn record_kind(&mut self, request: &Request, config: &Config) {
        let ended = request.stop.is_none() && request.exit_code.is_some();
        let peak = request.peak_rss_bytes.unwrap_or(0);
        let bytes = if crate::sizing::kill_cause(request) == Some(KillCause::OwnCap) {
            peak.max(request.memory_cap_bytes.unwrap_or(0))
        } else if ended {
            peak
        } else {
            return;
        };
        let window = config.memory_rss_window_requests;
        let period_ms = peak_period_ms(config);
        if let Some(samples) = self.push(
            format!(
                "{}{JOBS}{}",
                Kind::of(request).as_str(),
                request.memory_parallelism
            ),
            request,
            bytes,
        ) {
            retain_peaks(samples, window, period_ms);
            if ended {
                self.prove_raised_sizes(request, config);
            }
        }
        self.bound_kinds(config.memory_history_kinds);
    }

    /// Mark the killed runs of a kind whose raised size this finished run had, if it
    /// started after them.
    #[implements("FR-017-AC-16")]
    fn prove_raised_sizes(&mut self, request: &Request, config: &Config) {
        let (Some(started), Some(cap)) = (request.started_at_ms, request.memory_cap_bytes) else {
            return;
        };
        let prefix = format!("{}{JOBS}", Kind::of(request).as_str());
        for (key, samples) in self.0.range_mut(prefix.clone()..) {
            let Some(jobs) = key.strip_prefix(&prefix) else {
                break;
            };
            let jobs = jobs.parse::<u64>().unwrap_or(1);
            for sample in samples.iter_mut().filter(|sample| sample.killed()) {
                let raised =
                    raised_cap(config, &request.class, sample.per_job.saturating_mul(jobs));
                if started >= sample.finished_at_ms && cap >= raised {
                    sample.phase = Phase::Succeeded;
                }
            }
        }
    }

    /// Append one run and return the key's runs for trimming; `None` when it is not usable.
    fn push(
        &mut self,
        key: String,
        request: &Request,
        bytes: u64,
    ) -> Option<&mut Vec<Observation>> {
        let jobs = request.memory_parallelism;
        let finished_at_ms = request.ended_at_ms?;
        if bytes == 0 || jobs == 0 || !request.phase.terminal() {
            return None;
        }
        let samples = self.0.entry(key).or_default();
        if samples.iter().any(|sample| sample.matches(request)) {
            return None;
        }
        samples.push(Observation {
            request_id: request.id.0.clone(),
            generation: request.worker_generation,
            finished_at_ms,
            phase: request.phase,
            exit_code: request.exit_code,
            signal: request.signal,
            reason: request.reason.clone(),
            per_job: bytes.div_ceil(u64::from(jobs)),
        });
        Some(samples)
    }

    /// Forget the kinds that ran longest ago once more than `limit` are retained.
    fn bound_kinds(&mut self, limit: usize) {
        let mut kinds: Vec<_> = self
            .0
            .iter()
            .filter(|(key, _)| key.contains(JOBS))
            .map(|(key, samples)| (samples.last().map_or(0, |s| s.finished_at_ms), key.clone()))
            .collect();
        kinds.sort_unstable();
        for (_, key) in kinds.iter().take(kinds.len().saturating_sub(limit)) {
            self.0.remove(key);
        }
    }

    /// Runs of a kind at any job count, newest first: the recent window, and older
    /// runs inside the peak retention period.
    #[implements("FR-017-AC-1", "FR-017-AC-12")]
    pub(crate) fn runs(&self, kind: &Kind, config: &Config) -> Vec<Run> {
        let prefix = format!("{}{JOBS}", kind.as_str());
        let mut runs: Vec<_> = self
            .0
            .range(prefix.clone()..)
            .map_while(|(key, samples)| Some((key.strip_prefix(&prefix)?, samples)))
            .filter_map(|(jobs, samples)| Some((jobs.parse::<u32>().ok()?, samples)))
            .flat_map(|(jobs, samples)| {
                samples.iter().rev().map(move |sample| Run {
                    finished_at_ms: sample.finished_at_ms,
                    jobs,
                    bytes: sample.per_job.saturating_mul(u64::from(jobs)),
                    killed: sample.killed(),
                    proven: sample.proven(),
                    recent: false,
                })
            })
            .collect();
        runs.sort_by_key(|run| std::cmp::Reverse(run.finished_at_ms));
        let newest = runs.first().map_or(0, |run| run.finished_at_ms);
        for run in runs.iter_mut().take(config.memory_rss_window_requests) {
            run.recent = true;
        }
        let period_ms = peak_period_ms(config);
        runs.retain(|run| run.recent || newest.saturating_sub(run.finished_at_ms) <= period_ms);
        runs
    }

    pub(crate) fn per_job(&self, class: &str, policy: &Config) -> u64 {
        let floor = policy
            .memory_reserve_per_job_by_class
            .get(class)
            .copied()
            .unwrap_or(policy.memory_reserve_per_job_bytes);
        let Some(samples) = self.0.get(class) else {
            return floor;
        };
        let mut recent: Vec<_> = samples
            .iter()
            .rev()
            .take(policy.memory_rss_window_requests)
            .map(|sample| sample.per_job)
            .collect();
        recent.sort_unstable();
        let rank = recent.len().saturating_mul(95).div_ceil(100);
        recent
            .get(rank.saturating_sub(1))
            .copied()
            .unwrap_or(0)
            .max(floor)
    }
}
