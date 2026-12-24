---
id: FR-018
title: "Central build queue with a host agent on each machine"
type: FR
relationships: []
---
# FR-018: Central build queue with a host agent on each machine

## Description

ix-build SHALL offer one central queue. A caller submits a build with the same
`ix-build run` command line as before and the build runs on whichever host has
room. Placement reads the free memory and units that each host agent reports and
the class priority of the request. Each host still admits, sizes and supervises
the command itself (FR-017), so a host is a worker known by this contract and a
cloud machine is one more worker.

## Inputs

- `IX_BUILD_QUEUE` (`host:port`) on the caller, or `--queue`.
- A shared token file, `IX_BUILD_QUEUE_TOKEN_FILE` or `~/.ix/ix-build/queue-token`.
- The caller's class, units, named memory, working directory, command, and its
  `CARGO_*`, `RUST*` and `IX_BUILD_*` settings other than host-local paths.
- Each host's policy: maximum units, memory reserve, class priorities and
  default sizes.

## Outputs

- The command's output on the caller's own stdout and stderr, and its exit code.
- `request=<id> queue=<address>` and `ix-build: placed on <host>` on stderr.
- `queue-status`: all jobs with state, host, class, priority and declining hosts,
  and the hosts seen with their last reported room.

## Behavior

- The queue server SHALL refuse every request that does not carry the token.
- A host agent SHALL claim only when it has a free unit. It reports free units
  (policy maximum less units it runs) and free memory (available memory less the
  policy reserve less the estimates of jobs it started in the last minute).
- The queue SHALL give a claiming host the highest priority waiting job that fits
  that host, oldest first. A job that does not fit is skipped, so smaller work
  fills the gap. A job that no host fits waits.
- A host agent SHALL decline a job whose working directory does not exist on it.
  The queue SHALL NOT offer that job to that host again.
- A host agent SHALL run a claimed job as a local `ix-build run`, so local
  admission, sizing and supervision apply, and SHALL send its output as it is
  produced.
- A running job whose host stays silent for 60 seconds SHALL return to the queue, or end as cancelled if it was being cancelled. The queue SHALL accept output and the result of a job only from the host the job is placed on, and a host told so SHALL stop the job.
- `cancel` (and an interrupt of the caller) SHALL stop the job on its host.
- `queue-move <id>` SHALL stop a running job on its host and place it again on
  another host. A command that is to be moved MUST resume from state it keeps
  outside the host. An agent session is a long-running command submitted like
  any build; it is placed and moved by the same rules.
- The queue SHALL keep its jobs, without their output, in a record in its data
  directory, keep at most 16 MiB of output per job and keep the
  last 200 finished jobs.
- The token file SHALL be readable only by its owner; otherwise it is refused.
- A host agent that cannot read its policy SHALL keep the last one it read.
- A scheduler that cannot take a host sample SHALL write the cause to its stderr
  and, after five cycles, give up the election, so a scheduler in a working
  environment takes over (SWM-1037).
- The metrics and prune units SHALL carry no state or policy path, so they use the
  host's own, and the installer SHALL rewrite them on upgrade. When the exporter
  cannot run at all, `metrics --output` SHALL leave `ix_build_export_error 1` in
  the textfile in place of old data.

## Constraints

| ID | Constraint | Type | Validation |
|----|------------|------|------------|
| FR-018-CON-1 | The queue server holds no command and runs none | Architecture | Test |
| FR-018-CON-2 | The token is shared by all callers and hosts; the server SHOULD listen on a private network address | Security | Review |
| FR-018-CON-3 | Source is not moved: a job runs in the same directory path on its host. Hosts without it decline | Operational | Test |

## Acceptance Criteria

| ID | Criteria | Verification |
|----|----------|--------------|
| FR-018-AC-1 | Two concurrent builds with two one-unit hosts run on different hosts, and each caller gets its command's output and exit code | Test |
| FR-018-AC-2 | A request with a wrong token is refused | Test |
| FR-018-AC-3 | A host receives the highest priority job that fits; a job too large for its free memory or units is skipped | Test |
| FR-018-AC-4 | A job declined by a host is not offered to it again and goes to another host | Test |
| FR-018-AC-5 | A running job whose host stops answering returns to the queue | Test |
| FR-018-AC-6 | Cancelling a queued job ends it; cancelling a running job is delivered to its host | Test |
| FR-018-AC-7 | A moved job is stopped, leaves its host and is placed on another host | Test |
| FR-018-AC-8 | The metrics and prune units contain no state or policy path | Test |
| FR-018-AC-9 | A missing state directory, explicit or the host default, leaves an export error in the textfile in place of old data | Test |
| FR-018-AC-10 | Output and the result of a job are refused from a host the job is no longer placed on | Test |
| FR-018-AC-11 | A token file readable by others is refused | Test |
| FR-018-AC-12 | A scheduler that cannot take a host sample gives up its election after five cycles | Inspection |

## Dependencies

- **Upstream**: [FR-017](./FR-017-measured-size-and-priority.md) sizes and orders
  the job on the host that runs it.
- **Downstream**: None.

## Shared build cache (SWM-1031)

kache already reads and writes a shared filesystem, S3 or GCS object stores and
OCI registries. A host-to-host pull needs no new code in ix-build: it is one of
those remotes configured in each host's kache.

Measured on terra, `ix-build` binary, `cargo build -j 4`, fresh target
directory, 2026-12-23: cold (kache off) 28.8 s, warm (kache on, populated) 6.5 s.
About 5.7 s of each run is ix-build admission and startup, so the compile itself
went from about 23 s to under 1 s. terra's local kache holds 1.7 GB. At 2.5 Gb/s
(about 300 MB/s) a pull of that whole store takes about 6 s. A remote is worth
configuring when a cold build takes longer than that; the next step is to run the
same two builds with each remote kind on titan and terra and keep the fastest.
