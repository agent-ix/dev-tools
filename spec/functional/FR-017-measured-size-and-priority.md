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
- Host policy: headroom on the cap and on the reservation, reservation
  percentile, spread limit, minimum runs, minimum size, peak retention period,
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
  shape, read after any `env`, `timeout` and `nice` prefixes.
- The command shape of a Cargo command SHALL be its subcommand with its package
  and target selection: `--workspace`, `-p`, `--exclude`, `--all-targets`,
  `--lib`, `--bins`, `--bin`, `--tests`, `--test`, `--examples`, `--example`,
  `--benches`, `--bench` and `--doc`, in any order. The command shape of any
  other command SHALL be its program name.
- A kind SHALL be sized from history once it has the policy's minimum number of
  recent runs. Recent runs are the newest runs of the kind, up to the policy
  window.
- The hard cap SHALL be the largest retained peak plus the policy headroom. The
  largest peak SHALL stay retained for the policy retention period, even after
  smaller runs have filled the window.
- The reservation SHALL be the policy percentile of the recent peaks plus the
  reservation headroom. If the largest retained peak exceeds that percentile by
  more than the policy spread limit, then ix-build SHALL reserve from the
  largest peak instead.
- Until the policy's minimum number of runs finished with at least the requested jobs,
  ix-build SHALL scale the peaks of runs with fewer jobs by the ratio of the
  job counts, and SHALL use the larger of the scaled and the direct values.
- When ix-build sets a command's job count, it SHALL NOT grant a job count
  whose measured size exceeds the maximum size, unless the minimum number of
  runs has finished under that maximum with at least that many jobs. It SHALL
  grant the largest smaller count that fits, and at least one job.
- A kill by a run's own memory cap SHALL be recorded in the history of its kind as
  a peak equal to the killed cap. That peak SHALL be retained and dropped by the
  same rules as a measured peak. Smaller runs that finish later SHALL NOT remove it
  earlier.
- For the peak of a killed run, ix-build SHALL use the policy raise in place of the
  headroom when the raise is larger. The next hard cap of the kind is then above the
  killed cap, unless that cap was already the maximum size. The default raise is 100
  percent, because a kill shows only that the run needed more than its cap, and
  doubling reaches any size in few reruns. A further kill at the raised cap records
  that higher peak, so the size steps up again until it reaches the maximum size.
- A kind with a kill by its own cap SHALL be sized from history even when it has
  fewer than the minimum number of runs. Its hard cap is then at least the policy
  default for the class.
- The raised size of a killed run is its cap plus the raise, bounded by the maximum
  size. Until a run of the kind that started after the kill finishes at the raised
  size, ix-build SHALL reserve the whole hard cap, and SHALL grant fewer jobs when
  the raised size in proportion to the job count exceeds the maximum size.
- Once such a run finishes, the killed peak SHALL no longer reduce the job count, and
  the reservation SHALL follow the percentile and the spread limit, with the killed
  peak counted as a peak. A run that started before the kill, or that ran with a
  smaller named size, SHALL change neither.
- A history record holds no start time and no cap, and ix-build 0.2.0 refuses unknown
  record fields. The `phase` of a killed run's record, whose `reason` is `rss_cap`,
  SHALL therefore state whether the raised size has been proven: `failed` until such
  a run finishes, `succeeded` afterwards. It SHALL NOT change the hard cap.
- A kill SHALL count as a kill by the run's own cap only when the measured peak
  is within one percent of that cap or above it. A kill inside a nested scope, a
  kill by the limit shared by all leases, and a kill whose cause is not known
  SHALL raise nothing and SHALL NOT change the reservation, and the final result
  SHALL name that cause.
- If a request's kind has no usable history, then ix-build SHALL apply the
  host policy's default size for its class.
- If that default exceeds the request maximum or the class cap, then ix-build
  SHALL apply the smaller of those two limits as the hard cap, and SHALL NOT
  refuse the request for its default size. In `lease_accounted` mode, the
  default reservation SHALL NOT exceed that hard cap or the memory budget.
  Status and the final result SHALL state that the default was capped.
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
- `policy set` SHALL write only the named key and the keys already present in the
  policy file, because an older ix-build process refuses a policy with a key it
  does not know.
- The aging reservation and the maximum wait SHALL keep precedence over class
  and first project, so that every eligible request is eventually admitted.

## Constraints

| ID | Constraint | Type | Validation |
|----|------------|------|------------|
| FR-017-CON-1 | Sizing history SHALL be kept in the existing admission store, in a format that ix-build 0.2.0 reads | Compatibility | Test |
| FR-017-CON-2 | Both headrooms, percentile, spread limit, minimum runs, minimum size, retention period, raise, retained kinds, class priorities and first project SHALL be host policy values | Operational | Test |

## Acceptance Criteria

| ID | Criteria | Verification |
|----|----------|--------------|
| FR-017-AC-1 | A request without a named size whose kind has enough measured runs is granted a cap and reservation computed from those runs and the policy headroom, bounded by the policy maximum and the class cap, and live admission charges that reservation for the request and for running leases | Test |
| FR-017-AC-2 | After a kill by its own cap, the next unnamed request of that kind receives a cap raised above the killed cap by the policy raise, with the whole cap reserved, also when smaller runs of the kind finished in between; repeated kills step the cap up to the maximum and no further; a kill by a nested scope, by the shared limit or of unknown cause changes neither the cap nor the reservation and is named in the final result | Test |
| FR-017-AC-3 | A request whose kind has no usable history receives the host policy default | Test |
| FR-017-AC-4 | A named size is applied unchanged, and a named size above the policy maximum is refused | Test |
| FR-017-AC-5 | Waiting requests are admitted by class priority, then first project, then owner turn, then arrival | Test |
| FR-017-AC-6 | A waiting request of a lower class outside the first project is admitted ahead of newer higher-ranked requests once its aging reservation or maximum wait is due | Test |
| FR-017-AC-7 | Status and the final result report the wait reasons and the size asked, granted and reserved with its basis and run count | Test |
| FR-017-AC-8 | Metrics expose reserved and measured peak bytes per kind and queue waits by priority class | Test |
| FR-017-AC-9 | Replaying recorded leases in order, each sized only from earlier ones and rerun after a kill, kills no lease more than twice and at most 2% of leases at all; the same leases queued on a 66 GB host admit more at once than with flat 16 GB sizes | Test |
| FR-017-AC-10 | A measured request whose size at the requested jobs exceeds the maximum is granted fewer jobs that fit | Test |
| FR-017-AC-11 | A kind whose largest retained peak exceeds the spread limit reserves from its largest peak | Test |
| FR-017-AC-12 | A large peak still sets the cap after smaller runs fill the window, until its retention period ends | Test |
| FR-017-AC-13 | Fewer than the minimum number of runs at the requested jobs do not replace the scaled estimate | Test |
| FR-017-AC-14 | `policy set` adds no key other than the one named | Test |
| FR-017-AC-15 | A request without history whose class default exceeds a policy maximum is sized at that maximum, admitted or queued like any other, and reported as capped | Test |
| FR-017-AC-16 | A killed cap stays in history as a peak: after two kills and 100 small runs the kind is still sized one step above the last killed cap, and the raise ends when retention drops that peak. A job count reduced after a kill is restored once a run that started after the kill finishes at the raised size, and not by a run that started before the kill or ran with a smaller named size | Test |

## Dependencies

- **Upstream**: [FR-016](./FR-016-sequential-probe-batches.md) runs inside one
  admitted request and is sized as that request.
- **Downstream**: None.
