// SPDX-License-Identifier: MIT
//! Reclaimable macOS memory from kernel page counts reported by vm_stat.

use crate::error::{Error, ErrorCode, Result};

/// Implements: FR-005-AC-1. Provenance: SWM-529.
pub(crate) fn parse_vm_stat(text: &str) -> Result<u64> {
    let invalid = || Error::new(ErrorCode::Configuration, "invalid vm_stat memory telemetry");
    let mut lines = text.lines();
    let page_size = lines
        .next()
        .and_then(|header| header.strip_prefix("Mach Virtual Memory Statistics: (page size of "))
        .and_then(|tail| tail.strip_suffix(" bytes)"))
        .and_then(|size| size.parse::<u64>().ok())
        .filter(|size| *size > 0)
        .ok_or_else(invalid)?;
    let mut counts = [None; 4];
    for line in lines {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let index = match key {
            "Pages free" => 0,
            "Pages inactive" => 1,
            "Pages speculative" => 2,
            "Pages purgeable" => 3,
            _ => continue,
        };
        if counts[index].is_some() {
            return Err(invalid());
        }
        counts[index] = Some(
            value
                .trim()
                .strip_suffix('.')
                .ok_or_else(invalid)?
                .parse::<u64>()
                .map_err(|_| invalid())?,
        );
    }
    let pages = counts.into_iter().try_fold(0_u64, |total, count| {
        total
            .checked_add(count.ok_or_else(invalid)?)
            .ok_or_else(invalid)
    })?;
    pages.checked_mul(page_size).ok_or_else(invalid)
}

#[cfg(test)]
mod tests {
    use super::*;
    const RECLAIMABLE_PAGES: &str = "Mach Virtual Memory Statistics: (page size of 16384 bytes)\nPages free: 12207.\nPages active: 1000000.\nPages inactive: 1220703.\nPages speculative: 0.\nPages wired down: 300000.\nPages purgeable: 6104.\nPages occupied by compressor: 1000000.\n";

    /// Trace: FR-005-AC-1. Provenance: SWM-529.
    #[test]
    fn vm_stat_counts_reclaimable_pages_using_kernel_page_size() -> Result<()> {
        // Incident fixture: 0.2 GB free + 20 GB inactive + 0.1 GB purgeable.
        assert_eq!(parse_vm_stat(RECLAIMABLE_PAGES)?, 20_300_005_376);
        let speculative =
            RECLAIMABLE_PAGES.replace("Pages speculative: 0.", "Pages speculative: 123.");
        assert_eq!(parse_vm_stat(&speculative)?, 20_300_005_376 + 123 * 16384);
        let small_pages = speculative.replace("16384 bytes", "4096 bytes");
        assert_eq!(parse_vm_stat(&small_pages)?, (1_239_014 + 123) * 4096);
        Ok(())
    }

    /// Trace: FR-005-AC-1. Provenance: SWM-529.
    #[test]
    fn vm_stat_missing_malformed_and_overflowing_readings_are_errors() {
        for text in [
            String::new(),
            RECLAIMABLE_PAGES.replace("16384 bytes", "0 bytes"),
            RECLAIMABLE_PAGES.replace("Pages inactive: 1220703.\n", ""),
            RECLAIMABLE_PAGES.replace("1220703.", "unreadable"),
            RECLAIMABLE_PAGES.replace("1220703.", "18446744073709551615."),
            RECLAIMABLE_PAGES.replace("16384 bytes", "18446744073709551615 bytes"),
            format!("{RECLAIMABLE_PAGES}Pages free: 1.\n"),
        ] {
            assert!(parse_vm_stat(&text).is_err(), "accepted {text:?}");
        }
        assert_eq!(
            parse_vm_stat(
                &RECLAIMABLE_PAGES
                    .replace("12207.", "0.")
                    .replace("1220703.", "0.")
                    .replace("6104.", "0.")
            )
            .ok(),
            Some(0)
        );
    }
}
