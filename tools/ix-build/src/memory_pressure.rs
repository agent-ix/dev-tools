// SPDX-License-Identifier: MIT
//! Linux memory stall and swap observations used by admission.

use crate::error::{Error, ErrorCode, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Pressure readings; absence means the kernel interface is unavailable.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct MemoryPressure {
    /// Memory PSI full avg60, in percent.
    pub full_avg60: Option<f64>,
    /// Memory PSI some avg10, in percent.
    pub some_avg10: Option<f64>,
    /// Used swap divided by total swap; zero when swap is disabled.
    pub swap_used_fraction: Option<f64>,
    /// Combined swap-in/out kernel pages per second; absent until a window completes.
    #[serde(default)]
    pub swap_io_rate: Option<f64>,
    /// A readable paging source is collecting its first complete window.
    #[serde(default)]
    pub swap_io_window_pending: bool,
}

impl MemoryPressure {
    pub(crate) fn complete(&self) -> bool {
        self.full_avg60.is_some() && self.some_avg10.is_some() && self.swap_used_fraction.is_some()
    }

    pub(crate) fn supplement(&mut self, local: Self) {
        self.full_avg60 = self.full_avg60.or(local.full_avg60);
        self.some_avg10 = self.some_avg10.or(local.some_avg10);
        self.swap_used_fraction = self.swap_used_fraction.or(local.swap_used_fraction);
        self.swap_io_rate = self.swap_io_rate.or(local.swap_io_rate);
    }

    pub(crate) fn status(sample: Option<&Self>) -> &'static str {
        match sample {
            Some(s) if s.full_avg60.is_some() && s.some_avg10.is_some() => "available",
            Some(_) => "skipped: kernel memory PSI interface absent from sample",
            None => "unavailable: host sample failed; admission blocked",
        }
    }

    pub(crate) fn read(root: &Path) -> Result<Self> {
        let pressure = match std::fs::read_to_string(root.join("pressure/memory")) {
            Ok(text) => Some(text),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        let meminfo = match std::fs::read_to_string(root.join("meminfo")) {
            Ok(text) => Some(text),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        Self::parse(pressure.as_deref(), meminfo.as_deref())
    }

    fn parse(pressure: Option<&str>, meminfo: Option<&str>) -> Result<Self> {
        let invalid = || {
            Error::new(
                ErrorCode::Configuration,
                "invalid memory pressure telemetry",
            )
        };
        let mut result = Self::default();
        if let Some(text) = pressure {
            let read = |kind: &str, key: &str| -> Result<f64> {
                let value = text
                    .lines()
                    .find_map(|line| {
                        let mut words = line.split_whitespace();
                        (words.next() == Some(kind))
                            .then(|| words.find_map(|word| word.strip_prefix(key)))
                            .flatten()
                    })
                    .ok_or_else(invalid)?
                    .parse::<f64>()
                    .map_err(|_| invalid())?;
                if !value.is_finite() || !(0.0..=100.0).contains(&value) {
                    return Err(invalid());
                }
                Ok(value)
            };
            result.full_avg60 = Some(read("full", "avg60=")?);
            result.some_avg10 = Some(read("some", "avg10=")?);
        }
        if let Some(text) = meminfo {
            let read = |key: &str| -> Result<u64> {
                text.lines()
                    .find_map(|line| line.strip_prefix(key))
                    .and_then(|tail| tail.split_whitespace().next())
                    .ok_or_else(invalid)?
                    .parse()
                    .map_err(|_| invalid())
            };
            let total = read("SwapTotal:")?;
            let free = read("SwapFree:")?;
            if free > total {
                return Err(invalid());
            }
            result.swap_used_fraction = Some(if total == 0 {
                0.0
            } else {
                (total - free) as f64 / total as f64
            });
        }
        Ok(result)
    }

    /// Implements: FR-005-AC-1, FR-005-AC-4. Provenance: SWM-502.
    pub(crate) fn block_reason(
        &self,
        policy: &crate::config::Config,
        available: impl Into<Option<u64>>,
    ) -> Option<&'static str> {
        self.checks(policy, available)
            .into_iter()
            .find(|(_, value, limit)| {
                value.is_some_and(|value| !value.is_finite() || value > *limit)
            })
            .map(|(reason, _, _)| reason)
    }

    pub(crate) fn valid(&self) -> bool {
        [
            (self.full_avg60, 100.0),
            (self.some_avg10, 100.0),
            (self.swap_used_fraction, 1.0),
        ]
        .into_iter()
        .all(|(value, max)| {
            value.is_none_or(|value| value.is_finite() && (0.0..=max).contains(&value))
        }) && self
            .swap_io_rate
            .is_none_or(|value| value.is_finite() && value >= 0.0)
    }

    /// Implements: FR-005-AC-4. Provenance: SWM-529.
    fn checks(
        &self,
        policy: &crate::config::Config,
        available: impl Into<Option<u64>>,
    ) -> [(&'static str, Option<f64>, f64); 5] {
        [
            (
                "psi_memory_full",
                self.full_avg60,
                policy.memory_pressure_full_avg60_max,
            ),
            (
                "psi_memory_some",
                self.some_avg10,
                policy.memory_pressure_some_avg10_max,
            ),
            (
                "swap_used_fraction",
                self.swap_used_fraction.filter(|_| {
                    available
                        .into()
                        .is_some_and(|bytes| bytes < policy.memory_available_floor_bytes)
                }),
                policy.swap_used_fraction_max,
            ),
            ("swap_io_rate", self.swap_io_rate, policy.swap_io_rate_max),
            (
                "swap_io_warming_up",
                (self.swap_io_window_pending
                    && self
                        .swap_used_fraction
                        .is_some_and(|v| v > policy.swap_used_fraction_max))
                .then_some(1.0),
                0.0,
            ),
        ]
    }

    /// Implements: FR-005-AC-4.
    pub(crate) fn blockers(
        &self,
        policy: &crate::config::Config,
        available: impl Into<Option<u64>>,
    ) -> Vec<ix_build::wire::BlockObservation> {
        self.checks(policy, available)
            .into_iter()
            .filter_map(|(reason, value, limit)| {
                value
                    .filter(|value| !value.is_finite() || *value > limit)
                    .map(|value| ix_build::wire::BlockObservation {
                        reason: reason.into(),
                        value,
                        limit,
                        seconds: 0.0,
                    })
            })
            .collect()
    }

    /// Implements: FR-015-AC-8. Provenance: SWM-502.
    pub(crate) fn warnings(
        &self,
        policy: &crate::config::Config,
        available: impl Into<Option<u64>>,
    ) -> Vec<ix_build::wire::BlockObservation> {
        let Some(value) = self
            .swap_used_fraction
            .filter(|value| *value > policy.swap_used_fraction_max)
        else {
            return Vec::new();
        };
        if !self.blockers(policy, available).is_empty() {
            return Vec::new();
        }
        vec![ix_build::wire::BlockObservation {
            reason: if self.swap_io_rate.is_some() {
                "swap_occupied_quiet"
            } else {
                "swap_activity_unavailable"
            }
            .into(),
            value,
            limit: policy.swap_used_fraction_max,
            seconds: 0.0,
        }]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Trace: FR-005-AC-1, FR-005-AC-4, FR-015-AC-8. Provenance: SWM-502.
    #[test]
    fn swap_missing_activity_warns_and_occupancy_limit_can_disable_the_combined_gate() {
        let mut policy = crate::config::Config::default();
        let mut observed = MemoryPressure {
            full_avg60: Some(0.0),
            some_avg10: Some(0.0),
            swap_used_fraction: Some(1.0),
            ..MemoryPressure::default()
        };
        assert!(observed.blockers(&policy, u64::MAX).is_empty());
        assert_eq!(
            observed.warnings(&policy, u64::MAX)[0].reason,
            "swap_activity_unavailable"
        );
        assert_eq!(
            observed.block_reason(&policy, 0),
            Some("swap_used_fraction")
        );
        policy.swap_used_fraction_max = 1.0;
        assert!(observed.blockers(&policy, 0).is_empty());
        assert!(observed.warnings(&policy, u64::MAX).is_empty());
        for invalid in [f64::NAN, f64::INFINITY, -0.1] {
            observed.swap_io_rate = Some(invalid);
            assert!(!observed.valid());
        }
    }

    /// Trace: FR-005-AC-1, FR-005-AC-4
    #[test]
    fn pressure_fixtures_accept_equality_and_block_strictly_above_live_thresholds() -> Result<()> {
        let root = tempfile::tempdir()?;
        std::fs::create_dir(root.path().join("pressure"))?;
        std::fs::write(
            root.path().join("pressure/memory"),
            "some avg10=20.00 avg60=65.00 avg300=4.00 total=1\nfull avg10=10.00 avg60=20.00 avg300=2.00 total=1\n",
        )?;
        std::fs::write(
            root.path().join("meminfo"),
            "SwapTotal: 1000 kB\nSwapFree: 500 kB\n",
        )?;
        let observed = MemoryPressure::read(root.path())?;
        assert_eq!(observed.full_avg60, Some(20.0));
        assert_eq!(observed.some_avg10, Some(20.0));
        assert_eq!(observed.swap_used_fraction, Some(0.5));
        let mut policy = crate::config::Config::default();
        assert!(observed.blockers(&policy, 0).is_empty());
        policy.memory_pressure_full_avg60_max = 19.99;
        policy.memory_pressure_some_avg10_max = 19.99;
        policy.swap_used_fraction_max = 0.49;
        assert_eq!(
            observed
                .blockers(&policy, 0)
                .iter()
                .map(|b| b.reason.as_str())
                .collect::<Vec<_>>(),
            ["psi_memory_full", "psi_memory_some", "swap_used_fraction"]
        );
        policy.memory_pressure_full_avg60_max = 21.0;
        policy.memory_pressure_some_avg10_max = 21.0;
        policy.swap_used_fraction_max = 0.51;
        assert!(observed.blockers(&policy, 0).is_empty());
        Ok(())
    }

    /// Trace: FR-005-AC-1
    #[test]
    fn absent_psi_skips_pressure_but_preserves_swap_and_rejects_malformed_present_data()
    -> Result<()> {
        let root = tempfile::tempdir()?;
        let absent = MemoryPressure::read(root.path())?;
        assert!(absent.full_avg60.is_none());
        assert!(absent.some_avg10.is_none());
        assert!(absent.swap_used_fraction.is_none());
        std::fs::write(
            root.path().join("meminfo"),
            "SwapTotal: 0 kB\nSwapFree: 0 kB\n",
        )?;
        assert_eq!(
            MemoryPressure::read(root.path())?.swap_used_fraction,
            Some(0.0)
        );
        for fixture in [
            "some avg10=NaN\nfull avg60=0",
            "some avg10=0",
            "some avg10=101\nfull avg60=0",
        ] {
            assert!(MemoryPressure::parse(Some(fixture), None).is_err());
        }
        assert!(MemoryPressure::parse(None, Some("SwapTotal: 10\nSwapFree: 11")).is_err());
        Ok(())
    }
}
