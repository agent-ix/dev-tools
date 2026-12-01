---
id: FR-016
title: "Run sequential fresh-process probe batches under one admission"
type: FR
relationships: []
---
# FR-016: Run sequential fresh-process probe batches under one admission

## Description

When an operator invokes a probe batch within one admitted ix-build command,
ix-build SHALL execute no more than 30 declared probes as fresh processes in
manifest order and associate each result with the outer request and its
round/variant identity.

## Inputs

- A batch manifest containing one to 30 probe commands and their round/variant
  identities.
- The outer ix-build request identity inherited by the admitted command.
- A new output directory for the batch record and per-probe artifacts.

## Outputs

- A batch record containing the outer request identity and one explicit status
  row per declared probe.
- Separate stdout and stderr artifacts for every started probe.

## Behavior

- The batch runner SHALL start each declared probe as a distinct process.
- The batch runner SHALL wait for that process to exit before starting the
  next probe.
- Each probe SHALL inherit the verified outer command's process group so the
  outer lease retains responsibility for cleanup, including hard-stop cleanup.
- If a probe leaves new live processes in that group after its direct command
  exits, the batch runner SHALL wait until those processes exit and mark that
  probe failed.
- While processes left by a probe remain in the admitted command group, the
  batch runner SHALL NOT start the next probe.
- The batch runner SHALL record each probe's ordinal, round/variant identity,
  start and end timestamps, exit code or terminating signal, and system load
  average immediately before and after the probe.
- The batch runner SHALL preserve partial records and mark failed, interrupted,
  and not-started probes explicitly; those rows SHALL NOT be reported as
  successful measurements.
- The batch runner SHALL NOT silently rerun a probe or discard a failed or
  incomplete row.
- The batch runner SHALL keep all probe processes within the outer ix-build
  command tree so normal supervision and cleanup apply.

## Constraints

| ID | Constraint | Type | Validation |
|----|------------|------|------------|
| FR-016-CON-1 | A batch SHALL contain between 1 and 30 probes inclusive | Resource | Test |
| FR-016-CON-2 | If probe batch duration is unknown, then the batch runner SHALL NOT claim that the batch will finish before the hold deadline | Operational | Inspection |

## Acceptance Criteria

| ID | Criteria | Verification |
|----|----------|--------------|
| FR-016-AC-1 | A valid batch starts each probe in manifest order as a distinct process, waits for each to finish and for any remaining work in the admitted command group to exit before starting the next, and records the outer request ID and round/variant for every row | Test |
| FR-016-AC-2 | Each started probe has separate stdout/stderr artifacts and a row with timestamps, exit code or signal, and load averages sampled before and after execution | Test |
| FR-016-AC-3 | Invalid batch sizes are rejected before a probe starts, and an existing output destination is not overwritten | Test |
| FR-016-AC-4 | A failing or interrupted batch preserves explicit rows for completed, failed, interrupted, and not-started probes; none is silently retried or reported as a successful measurement | Test |
| FR-016-AC-5 | The batch command remains inside a verified live outer admitted process tree and does not start children when request environment variables are forged | Test |

## Dependencies

- **Upstream**: The existing ix-build `run` command provides the one outer
  admission and request identity.
- **Downstream**: None. The batch record is consumed by the caller's existing
  measurement workflow.
