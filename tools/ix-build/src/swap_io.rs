// SPDX-License-Identifier: MIT
//! Bounded swap-activity windows shared by the scheduler and read-only status.

use crate::config::{Config, HostSample};
use crate::error::{Error, ErrorCode, Result};
use crate::store::Store;
use serde::{Deserialize, Serialize};
use std::path::Path;

const HISTORY_FILE: &str = "swap-io.json";

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Counters {
    pswpin: u64,
    pswpout: u64,
}

impl Counters {
    fn read(root: &Path) -> Result<Option<Self>> {
        let text = match std::fs::read_to_string(root.join("vmstat")) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let read = |key| {
            text.lines()
                .find_map(|line| {
                    let mut words = line.split_whitespace();
                    (words.next() == Some(key)).then(|| words.next()).flatten()
                })
                .and_then(|value| value.parse().ok())
                .ok_or_else(|| {
                    Error::new(ErrorCode::Configuration, "invalid swap activity telemetry")
                })
        };
        Ok(Some(Self {
            pswpin: read("pswpin")?,
            pswpout: read("pswpout")?,
        }))
    }
}

#[derive(Deserialize, Serialize)]
struct Window {
    boot_id: String,
    window_ms: u64,
    started_ms: u64,
    counters: Counters,
    rate: Option<f64>,
}

impl Window {
    /// Implements: FR-005-AC-4. Provenance: SWM-580.
    fn observe(
        &mut self,
        boot_id: &str,
        now: u64,
        window_ms: u64,
        counters: Counters,
    ) -> Option<f64> {
        let elapsed = now.saturating_sub(self.started_ms);
        let delta_in = counters.pswpin.checked_sub(self.counters.pswpin);
        let delta_out = counters.pswpout.checked_sub(self.counters.pswpout);
        if self.boot_id != boot_id
            || now < self.started_ms
            || delta_in.is_none()
            || delta_out.is_none()
        {
            *self = Self {
                boot_id: boot_id.into(),
                window_ms,
                started_ms: now,
                counters,
                rate: None,
            };
        } else if elapsed >= window_ms {
            if let (Some(input), Some(output)) = (delta_in, delta_out) {
                self.rate = Some((input as f64 + output as f64) * 1000.0 / elapsed as f64);
            }
            self.started_ms = now;
            self.counters = counters;
        }
        self.window_ms = window_ms;
        self.rate
    }
}

/// Implements: FR-005-AC-1, FR-005-AC-4, FR-015-AC-8. Provenance: SWM-502.
/// The scheduler calls this under its state transaction; status never writes.
pub(crate) fn sample(
    store: &Store,
    config: &Config,
    now: u64,
    clock: u64,
    publish: bool,
) -> Result<HostSample> {
    let mut sample = config.sample(now)?;
    supplement(
        store,
        &mut sample,
        Path::new("/proc"),
        crate::process::boot_id().as_deref(),
        clock,
        config.swap_io_window_ms,
        publish,
    )?;
    Ok(sample)
}

fn supplement(
    store: &Store,
    sample: &mut HostSample,
    root: &Path,
    boot_id: Option<&str>,
    clock: u64,
    window_ms: u64,
    publish: bool,
) -> Result<()> {
    if sample.memory_pressure.swap_io_rate.is_some() {
        return Ok(());
    }
    let (Some(counters), Some(boot_id)) = (Counters::read(root)?, boot_id) else {
        return Ok(());
    };
    let mut window = store
        .read_member::<Window>(HISTORY_FILE, 4096)?
        .unwrap_or_else(|| Window {
            boot_id: boot_id.into(),
            window_ms,
            started_ms: clock,
            counters: counters.clone(),
            rate: None,
        });
    sample.memory_pressure.swap_io_rate = window.observe(boot_id, clock, window_ms, counters);
    sample.memory_pressure.swap_io_window_pending = sample.memory_pressure.swap_io_rate.is_none();
    if publish {
        store.write_atomic(HISTORY_FILE, &serde_json::to_vec(&window)?)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory_pressure::MemoryPressure;

    /// Trace: FR-005-AC-4. Provenance: SWM-580.
    #[test]
    fn swap_windows_resolve_after_long_gaps_and_policy_window_changes() {
        let mut window = Window {
            boot_id: "boot".into(),
            window_ms: 10_000,
            started_ms: 0,
            counters: Counters {
                pswpin: 100,
                pswpout: 200,
            },
            rate: None,
        };
        // Writers with different policy snapshots must not restart warm-up.
        assert_eq!(
            window.observe(
                "boot",
                5_000,
                20_000,
                Counters {
                    pswpin: 100,
                    pswpout: 200
                }
            ),
            None
        );
        assert_eq!(window.started_ms, 0);
        // Titan's 18 pages over a delayed 25s observation is quiet, not pending.
        assert_eq!(
            window.observe(
                "boot",
                25_000,
                10_000,
                Counters {
                    pswpin: 109,
                    pswpout: 209
                }
            ),
            Some(0.72)
        );
        assert_eq!(
            window.observe(
                "boot",
                95_000,
                10_000,
                Counters {
                    pswpin: 109,
                    pswpout: 209
                }
            ),
            Some(0.0)
        );
        // A delayed window still detects real pressure and never fabricates zero.
        assert_eq!(
            window.observe(
                "boot",
                120_000,
                20_000,
                Counters {
                    pswpin: 50_109,
                    pswpout: 209
                }
            ),
            Some(2000.0)
        );
    }

    /// Trace: FR-005-AC-1, FR-005-AC-4, FR-015-AC-8. Provenance: SWM-502.
    #[test]
    fn swap_windows_use_proc_fixtures_and_survive_read_only_status_and_reopen() -> Result<()> {
        let root = tempfile::tempdir()?;
        let config = Config {
            host: "fixture".into(),
            disk_path: root.path().into(),
            ..Config::default()
        };
        let policy = root.path().join("policy.json");
        std::fs::write(&policy, serde_json::to_vec(&config)?)?;
        let store = Store::open(&root.path().join("state"), &policy)?;
        std::fs::create_dir(root.path().join("pressure"))?;
        std::fs::write(
            root.path().join("pressure/memory"),
            "some avg10=0 avg60=0\nfull avg10=0 avg60=0\n",
        )?;
        std::fs::write(
            root.path().join("meminfo"),
            "SwapTotal: 1000 kB\nSwapFree: 0 kB\n",
        )?;
        let mut sample = HostSample {
            host: config.host.clone(),
            observed_at_ms: 100,
            memory_available_bytes: Some(config.memory_available_floor_bytes),
            memory_available_error: None,
            disk_available_bytes: u64::MAX,
            load_one: 0.0,
            memory_pressure: MemoryPressure::read(root.path())?,
        };
        std::fs::write(
            root.path().join("vmstat"),
            "pswpin 100000\npswpout 200000\n",
        )?;
        supplement(
            &store,
            &mut sample,
            root.path(),
            Some("boot-a"),
            0,
            10_000,
            true,
        )?;
        assert_eq!(sample.memory_pressure.swap_io_rate, None);
        assert_eq!(
            sample.block_reason(&config, 100, 0, 1),
            Some("swap_io_warming_up")
        );
        supplement(
            &store,
            &mut sample,
            root.path(),
            Some("boot-a"),
            10_000,
            10_000,
            true,
        )?;
        assert_eq!(sample.memory_pressure.swap_io_rate, Some(0.0));
        assert_eq!(sample.block_reason(&config, 100, 0, 1), None);
        assert_eq!(
            sample
                .memory_pressure
                .warnings(&config, sample.memory_available_bytes)[0]
                .reason,
            "swap_occupied_quiet"
        );
        let before = std::fs::read(store.path.join(HISTORY_FILE))?;
        let reopened = Store::open(&store.path, &policy)?;
        sample.memory_pressure.swap_io_rate = None;
        supplement(
            &reopened,
            &mut sample,
            root.path(),
            Some("boot-a"),
            10_250,
            10_000,
            false,
        )?;
        assert_eq!(sample.memory_pressure.swap_io_rate, Some(0.0));
        assert_eq!(std::fs::read(store.path.join(HISTORY_FILE))?, before);
        std::fs::write(
            root.path().join("vmstat"),
            "pswpin 110000\npswpout 210000\n",
        )?;
        sample.memory_pressure.swap_io_rate = None;
        supplement(
            &store,
            &mut sample,
            root.path(),
            Some("boot-a"),
            20_000,
            10_000,
            true,
        )?;
        assert_eq!(sample.memory_pressure.swap_io_rate, Some(2000.0));
        assert_eq!(
            sample.block_reason(&config, 100, 0, 1),
            Some("swap_io_rate")
        );
        std::fs::write(root.path().join("vmstat"), "pswpin invalid\npswpout 0\n")?;
        assert!(Counters::read(root.path()).is_err());
        std::fs::write(root.path().join("vmstat"), "pswpin 0\n")?;
        assert!(Counters::read(root.path()).is_err());
        std::fs::remove_file(root.path().join("vmstat"))?;
        assert!(Counters::read(root.path())?.is_none());
        Ok(())
    }

    /// Trace: FR-005-AC-1, FR-005-AC-4. Provenance: SWM-502.
    #[test]
    fn swap_windows_reset_on_boot_clock_and_counter_changes() {
        for (boot, now, window_ms, input, output) in [
            ("new-boot", 11_000, 10_000, 100, 200),
            ("boot", 999, 10_000, 100, 200),
            ("boot", 11_000, 10_000, 99, 200),
            ("boot", 11_000, 10_000, 100, 199),
        ] {
            let mut window = Window {
                boot_id: "boot".into(),
                window_ms: 10_000,
                started_ms: 1000,
                counters: Counters {
                    pswpin: 100,
                    pswpout: 200,
                },
                rate: Some(50.0),
            };
            assert_eq!(
                window.observe(
                    boot,
                    now,
                    window_ms,
                    Counters {
                        pswpin: input,
                        pswpout: output
                    }
                ),
                None
            );
            assert_eq!(window.started_ms, now);
        }
    }
}
