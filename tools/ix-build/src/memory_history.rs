// SPDX-License-Identifier: MIT
//! Bounded, identity-bound per-class RSS history independent of request pruning.

use crate::model::{Phase, Request};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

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

/// Rolling per-job peak RSS observations, oldest first within each class.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(transparent)]
pub(crate) struct MemoryHistory(BTreeMap<String, Vec<Observation>>);

impl MemoryHistory {
    /// Trace: FR-005-AC-4
    pub(crate) fn record(&mut self, request: &Request, window: usize) {
        let (Some(peak), Some(jobs), Some(finished_at_ms)) = (
            request.peak_rss_bytes,
            request.memory_parallelism,
            request.ended_at_ms,
        ) else {
            return;
        };
        if peak == 0 || jobs == 0 || window == 0 || !request.phase.terminal() {
            return;
        }
        let samples = self.0.entry(request.class.clone()).or_default();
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
            per_job: peak.div_ceil(u64::from(jobs)),
        });
        let excess = samples.len().saturating_sub(window);
        samples.drain(..excess);
    }

    pub(crate) fn per_job(&self, class: &str, policy: &crate::config::Config) -> u64 {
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
