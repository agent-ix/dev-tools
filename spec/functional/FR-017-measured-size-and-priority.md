---
id: FR-017
title: "Size requests from measured peaks and order them by priority class"
type: FR
relationships: []
---
# FR-017: Size requests from measured peaks and order them by priority class

## Description

When a request names no memory size, ix-build SHALL derive its admission
reservation and hard cap from the measured memory peaks of earlier runs of the
same kind, and SHALL order waiting requests by priority class before owner
fairness, so that a caller can submit a build by naming only the command and
its ticket.

## Inputs

- The request's class, repository, command shape, resolved job count and
  optional named memory size.
- The peak resident memory and outcome of each finished run, retained in the
  existing admission store.
- Host policy: headroom, reservation percentile, minimum runs, minimum size,
  raise after a kill, number of retained kinds, class priorities, first
  project, default sizes and maximum sizes.

## Outputs

- The hard cap and reservation applied to the request.
- A size decision in status and in the final result: size asked, size granted,
  size reserved, kind, basis and number of measured runs.
- Metrics that compare reservations with measured peaks by kind and report
  waits by priority class.

## Behavior

- A kind SHALL be the combination of priority class, repository and command
  shape. The command shape is the Cargo subcommand, or the program name of any
  other command, after `env`, `timeout` and `nice` prefixes.
- A kind with at least the policy's minimum number of measured runs SHALL
  receive a hard cap of its largest retained peak plus the policy headroom, and
  a reservation of its policy percentile peak plus the same headroom.
- If every retained run of a kind used fewer jobs than the request, then
  ix-build SHALL scale each peak by the ratio of the job counts.
- If a run is killed for exceeding its own memory cap, then the next size of
  that kind SHALL be at least the killed run's cap plus the policy raise,
  including when the kind has fewer than the minimum number of runs.
- If a request's kind has no usable history, then ix-build SHALL apply the
  host policy's default size for its class.
- A derived size SHALL NOT exceed the request maximum, the class cap or, in
  `lease_accounted` mode, the memory budget.
- When a request names a memory size, ix-build SHALL use that size unchanged
  or refuse it when it exceeds a policy maximum.
- In `live_available` mode, ix-build SHALL charge a measured request its
  reservation as expected growth in place of the per-unit memory estimate.
- Waiting requests SHALL be ordered by class priority, then by membership of
  the host's first project, then by the least recently granted owner, then by
  arrival. `must-fix` requests skip the owner turn.
- A request belongs to the first project when its ticket's team key or its
  repository equals the policy value `first_project`, ignoring case.
- The aging reservation and the maximum wait SHALL keep precedence over class
  and first project, so that every eligible request is eventually admitted.

## Constraints

| ID | Constraint | Type | Validation |
|----|------------|------|------------|
| FR-017-CON-1 | Sizing history SHALL be kept in the existing admission store, in a format that ix-build 0.2.0 reads | Compatibility | Test |
| FR-017-CON-2 | Headroom, percentile, minimum runs, minimum size, raise, retained kinds, class priorities and first project SHALL be host policy values | Operational | Test |

## Acceptance Criteria

| ID | Criteria | Verification |
|----|----------|--------------|
| FR-017-AC-1 | A request without a named size whose kind has enough measured runs is granted a cap and reservation computed from those runs and the policy headroom, bounded by the policy maximum | Test |
| FR-017-AC-2 | After a run is killed for exceeding its own cap, the next unnamed request of that kind receives a larger cap; a kill inside a nested scope raises nothing | Test |
| FR-017-AC-3 | A request whose kind has no usable history receives the host policy default | Test |
| FR-017-AC-4 | A named size is applied unchanged, and a named size above the policy maximum is refused | Test |
| FR-017-AC-5 | Waiting requests are admitted by class priority, then first project, then owner turn, then arrival | Test |
| FR-017-AC-6 | A waiting request of a lower class outside the first project is admitted ahead of newer higher-ranked requests once its aging reservation or maximum wait is due | Test |
| FR-017-AC-7 | Status and the final result report the wait reasons and the size asked, granted and reserved with its basis and run count | Test |
| FR-017-AC-8 | Metrics expose reserved and measured peak bytes per kind and queue waits by priority class | Test |
| FR-017-AC-9 | Replaying a recorded distribution admits more requests at once with measured sizes than with flat 16 GB sizes on a 66 GB host, and no recorded peak exceeds the cap derived from its kind's records | Test |

## Dependencies

- **Upstream**: [FR-016](./FR-016-sequential-probe-batches.md) runs inside one
  admitted request and is sized as that request.
- **Downstream**: None.
