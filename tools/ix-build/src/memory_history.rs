// SPDX-License-Identifier: MIT
//! Bounded, identity-bound RSS history per class and per kind, independent of request pruning.

use crate::config::Config;
use crate::model::{Phase, Request};
use crate::sizing::{Kind, Run};
use ix_trace_rs::implements;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Separates a kind from the job count of its runs in a history key; class keys never contain it.
const JOBS: &str = "#j";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Observation {
    request_id: String,
    generation: u64,
    finished_at_ms: u64,
    phase: Phase,
    exit_code: Option<i32>,
    signal: Option<i32>,
    reason: Option<String>,
    per_job: u64,
}

impl Observation {
    fn matches(&self, request: &Request) -> bool {
        self.request_id == request.id.0
            && self.generation == request.worker_generation
            && request.ended_at_ms == Some(self.finished_at_ms)
            && self.phase == request.phase
            && self.exit_code == request.exit_code
            && self.signal == request.signal
            && self.reason == request.reason
    }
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
        self.push(request.class.clone(), request, peak, window);
    }

    /// Retain a run that shows what its kind needs: one that ended by itself, or one
    /// killed by its own cap, which needed at least that cap.
    #[implements("FR-017-AC-1", "FR-017-AC-2")]
    fn record_kind(&mut self, request: &Request, config: &Config) {
        let ended = request.stop.is_none() && request.exit_code.is_some();
        let peak = request.peak_rss_bytes.unwrap_or(0);
        let bytes = if crate::sizing::killed_by_own_cap(request) {
            peak.max(request.memory_cap_bytes.unwrap_or(0))
        } else if ended {
            peak
        } else {
            return;
        };
        self.push(
            format!(
                "{}{JOBS}{}",
                Kind::of(request).as_str(),
                request.memory_parallelism
            ),
            request,
            bytes,
            config.memory_rss_window_requests,
        );
        self.bound_kinds(config.memory_history_kinds);
    }

    fn push(&mut self, key: String, request: &Request, bytes: u64, window: usize) {
        let jobs = request.memory_parallelism;
        let Some(finished_at_ms) = request.ended_at_ms else {
            return;
        };
        if bytes == 0 || jobs == 0 || window == 0 || !request.phase.terminal() {
            return;
        }
        let samples = self.0.entry(key).or_default();
        if samples.iter().any(|sample| sample.matches(request)) {
            return;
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
        let excess = samples.len().saturating_sub(window);
        samples.drain(..excess);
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

    /// The most recent runs of a kind at any job count, newest first.
    pub(crate) fn runs(&self, kind: &Kind, window: usize) -> Vec<Run> {
        let prefix = format!("{}{JOBS}", kind.as_str());
        let mut runs: Vec<_> = self
            .0
            .range(prefix.clone()..)
            .map_while(|(key, samples)| Some((key.strip_prefix(&prefix)?, samples)))
            .filter_map(|(jobs, samples)| Some((jobs.parse::<u32>().ok()?, samples)))
            .flat_map(|(jobs, samples)| {
                samples.iter().map(move |sample| Run {
                    finished_at_ms: sample.finished_at_ms,
                    jobs,
                    bytes: sample.per_job.saturating_mul(u64::from(jobs)),
                    killed: sample.reason.as_deref() == Some("rss_cap"),
                })
            })
            .collect();
        runs.sort_by_key(|run| std::cmp::Reverse(run.finished_at_ms));
        runs.truncate(window);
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
