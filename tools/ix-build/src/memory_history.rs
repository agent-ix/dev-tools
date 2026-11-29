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
    #[serde(default)]
    confirmed: bool,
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
            confirmed: false,
        });
        let excess = samples.len().saturating_sub(window);
        samples.drain(..excess);
    }

    /// Sidecar publication precedes the canonical base: only its matching
    /// terminal outcome can confirm a newly learned sample.
    pub(crate) fn confirm(&mut self, requests: &[Request]) {
        for samples in self.0.values_mut() {
            samples.retain_mut(|sample| {
                sample.confirmed |= requests.iter().any(|request| sample.matches(request));
                sample.confirmed
            });
        }
    }

    pub(crate) fn confirm_all(&mut self) {
        for samples in self.0.values_mut() {
            for sample in samples {
                sample.confirmed = true;
            }
        }
    }

    /// Preserve the prior window until a pending completion is confirmed.
    pub(crate) fn merge(&mut self, current: &Self) {
        for (class, incoming) in &current.0 {
            let samples = self.0.entry(class.clone()).or_default();
            for sample in incoming {
                if let Some(existing) = samples.iter_mut().find(|old| {
                    old.request_id == sample.request_id
                        && old.generation == sample.generation
                        && old.finished_at_ms == sample.finished_at_ms
                        && old.phase == sample.phase
                        && old.exit_code == sample.exit_code
                        && old.signal == sample.signal
                        && old.reason == sample.reason
                }) {
                    existing.confirmed |= sample.confirmed;
                } else {
                    samples.push(sample.clone());
                }
            }
            // Recovery may complete a whole batch in one publication. Pending
            // samples must not evict the last confirmed window before commit.
            for confirmed in [true, false] {
                let mut excess = samples
                    .iter()
                    .filter(|sample| sample.confirmed == confirmed)
                    .count()
                    .saturating_sub(1000);
                samples.retain(|sample| {
                    if sample.confirmed == confirmed && excess > 0 {
                        excess -= 1;
                        false
                    } else {
                        true
                    }
                });
            }
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Trace: FR-005-AC-4
    #[test]
    fn a_batch_of_pending_completions_cannot_evict_the_confirmed_window_before_commit()
    -> crate::error::Result<()> {
        let observation = |n, confirmed| Observation {
            request_id: format!("fixture:r{n}"),
            generation: 1,
            finished_at_ms: n,
            phase: Phase::Succeeded,
            exit_code: Some(0),
            signal: None,
            reason: None,
            per_job: n,
            confirmed,
        };
        let mut history = MemoryHistory(BTreeMap::from([(
            "point".into(),
            (1..=1000).map(|n| observation(n, true)).collect(),
        )]));
        let before = serde_json::to_value(&history)?;
        let pending = MemoryHistory(BTreeMap::from([(
            "point".into(),
            vec![observation(1001, false), observation(1002, false)],
        )]));
        history.merge(&pending);
        assert_eq!(history.0["point"].len(), 1002);
        // Crash before publication: neither new terminal anchor is in the base.
        history.confirm(&[]);
        assert_eq!(serde_json::to_value(&history)?, before);
        Ok(())
    }
}
