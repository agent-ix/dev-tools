// SPDX-License-Identifier: MIT
//! Memory policy provenance regression tests.
#[cfg(test)]
mod tests {
    use crate::error::Result;
    use crate::policy::show;

    /// Trace: FR-011-AC-7, FR-005-AC-4
    #[test]
    fn new_keys_report_defaults_and_configured_values_without_rewriting_policy() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("policy.json");
        let source = br#"{"host":"fixture","capacity_units":1,"maximum_units":1,"memory_pressure_full_avg60_max":12.5,"memory_rss_window_requests":7}"#;
        std::fs::write(&path, source)?;
        let value = serde_json::to_value(show(&path)?)?;
        for (key, expected, origin) in [
            (
                "memory_pressure_full_avg60_max",
                serde_json::json!(12.5),
                "configured",
            ),
            (
                "memory_pressure_some_avg10_max",
                serde_json::json!(20.0),
                "default",
            ),
            ("swap_used_fraction_max", serde_json::json!(0.5), "default"),
            (
                "memory_available_floor_bytes",
                serde_json::json!(8_000_000_000_u64),
                "default",
            ),
            (
                "memory_rss_window_requests",
                serde_json::json!(7),
                "configured",
            ),
        ] {
            assert_eq!(value[key], expected);
            assert_eq!(value["provenance"][key]["source"], origin);
            assert_eq!(value["provenance"][key]["key"], key);
        }
        assert_eq!(std::fs::read(&path)?, source);
        Ok(())
    }
}
