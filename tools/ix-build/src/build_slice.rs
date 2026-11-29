// SPDX-License-Identifier: MIT
//! One aggregate memory ceiling for all build scopes in the user manager.

/// Each durable store owns one slice; isolated stores cannot alter live ceilings.
pub(crate) fn name(store_id: &str) -> String {
    format!("ixbuild{store_id}.slice")
}

/// Start the implicit slice, then apply its live aggregate budget before launch.
/// The caller serializes setup with admission state changes.
/// Trace: FR-005-AC-4
pub(crate) fn ensure(slice: &str, budget: u64, mut run: impl FnMut(&[String]) -> bool) -> bool {
    if budget == 0 {
        return false;
    }
    run(&["--user".into(), "start".into(), slice.into()])
        && run(&[
            "--user".into(),
            "set-property".into(),
            "--runtime".into(),
            slice.into(),
            "MemoryAccounting=yes".into(),
            format!("MemoryMax={budget}"),
        ])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Trace: FR-005-AC-4
    #[test]
    fn aggregate_budget_is_updated_on_each_launch_and_failures_never_authorize_a_scope() {
        let mut calls = Vec::new();
        for budget in [52000, 42000] {
            assert!(ensure("ixbuildfixture.slice", budget, |args| {
                calls.push(args.to_vec());
                true
            }));
        }
        assert_eq!(calls[0], ["--user", "start", "ixbuildfixture.slice"]);
        assert_eq!(
            calls[1],
            [
                "--user",
                "set-property",
                "--runtime",
                "ixbuildfixture.slice",
                "MemoryAccounting=yes",
                "MemoryMax=52000"
            ]
        );
        assert_eq!(calls[3][5], "MemoryMax=42000");
        let mut count = 0;
        assert!(!ensure("ixbuildfixture.slice", 100, |_| {
            count += 1;
            false
        }));
        assert_eq!(count, 1);
        assert!(!ensure("ixbuildfixture.slice", 100, |args| args
            .get(1)
            .is_some_and(|s| s == "start")));
        assert!(!ensure("ixbuildfixture.slice", 0, |_| panic!(
            "zero budget must not start a slice"
        )));
    }
}
