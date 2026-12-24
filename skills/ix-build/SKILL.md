---
name: ix-build
description: Run or inspect shared-host build leases with ix-build. Use when coordinating Cargo builds, checking queued work, or diagnosing memory-cap outcomes.
---

# ix-build

Environment settings use `IX_BUILD_*`. The queue store is `~/.ix/ix-build/state/`
and the policy is `~/.ix/ix-build/policy.json`. See
[store location and recovery](https://github.com/agent-ix/ix-build/blob/main/README.md#store-location-and-recovery).

Use the installed `ix-build` command to submit and inspect builds. Do not write a private wrapper around it.

## Run a command

```sh
ix-build run -- cargo test -p package-name
```

Name only the command, its class and its ticket. Do not choose a memory size:
ix-build sizes the request from the measured peaks of earlier runs of the same
class, repository and command, and raises the next run after a memory-cap kill.
Cargo's package and target selection is part of the kind.
A command without history gets the host policy default. `--memory` is optional
and overrides history; use it only when a run needs a known size.
When it finishes, `run` prints one `result request=...` line that gives the waits by reason and
`size_asked`, `size_granted`, `size_reserved`, `size_peak` and `size_basis`.
`status` reports the same decision in each request's `size` object. See
[sizes from measured history](https://github.com/agent-ix/ix-build/blob/main/reference.md#sizes-from-measured-history).

Every lane of a user shares `~/.ix/ix-build/state` (owned, mode `0700`), regardless of lane `IX_HOME`. A `--state` or `IX_BUILD_STATE` path under the system temporary directory is refused. Policy is an editable file at `~/.ix/ix-build/policy.json`. Installation preserves existing operator edits. Edit JSON directly: each admission pass rereads and validates it, queued workers use new values, and running leases retain their grants. `policy set KEY VALUE` optionally validates and atomically writes one change with a backup and before/after output. Explicit state/config overrides remain available for isolated fixtures. `status` reports `state_path`; `policy show` prints effective paths to stderr. Nested Cargo calls pass directly to real Cargo without state access when `IX_BUILD_LEASE=1`.

New policy init ranks eligible writable local disks by device class: NVMe,
other SSD, HDD. Equal classes prefer HOME; secondary disks need100GB free.
Known read-only, removable, network and temporary mounts are excluded. Targets
use `<mount>/ix-build-<uid>/targets`, with `~/.ix/ix-build/targets` as
the HOME fallback; `disk_path` measures that selected filesystem. Existing
policies keep their hand-set paths. Jobs use a short per-owner `TMPDIR` under
`disk_path`, outside Git worktrees. Paths use `/tmp` when the build disk path is
inside Git or too long for sockets. The default path is under 70 bytes.
Policy `tmpdir` overrides it; relative values resolve from the command cwd.
Temporary directories must be private and cannot be symlinks. Caller targets remain authoritative.
For a per-command override, put `env` inside the admitted command:

```sh
ix-build run --class point -- env TMPDIR=/tmp cargo test -j 4 -- --test-threads=4
```

Choose `--class must-fix`, `--class point`, `--class block`, or `--class periodic`. `ix-build run` defaults to `periodic`; the Cargo shim defaults to `point`, and `IX_BUILD_CLASS` overrides it. Direct runs and the Cargo shim derive the owner from the user, host, and current worktree directory; `IX_BUILD_OWNER` overrides it. Ticket labels derive from the Git branch; `IX_BUILD_TICKET` overrides them. This gives each worktree its own Cargo target directory.

## Read request status

Policy `owner_running_share` bounds concurrent units while another owner waits.
The default is `ceil(capacity_units/active_owners)`; an owner's first request can exceed its share.
A large waiting request reserves capacity as leases finish. Waiting requests go by class priority, then the policy `first_project`, then the owner least recently granted, then arrival.
A request that waits long enough takes its turn whatever its class.
One owner can fill the host when nobody else waits.
Status exposes `running_by_owner`, `queued_by_owner`, `oldest_queued_seconds_by_owner`, and per-request `owner_share` blockers.
Metrics `ix_build_owner_running` and `ix_build_owner_queued` include both counts, including zero, for active owners.

For more memory, configure `memory_per_job_by_class.<class>` and its absolute `memory_cap_by_class.<class>` ceiling.
Explicit `run --memory 16GiB` works in both admission modes and respects `max_request_memory` and the class cap; `lease_accounted` also counts it against the total budget.

Cargo commands check `CARGO_HOME`, `git/`, and `registry/` for write access before launch.
`IB_CARGO_HOME_NOT_WRITABLE` identifies the cache path and failed resource.
For a sandboxed lane, create a writable task cache and pass it to the outer runner:

```sh
mkdir -p .task-cargo
CARGO_HOME="$PWD/.task-cargo" ix-build run --class point -- cargo test -j 4 -- --test-threads=4
```

Dependencies download again into a fresh cache. `CARGO_NET_OFFLINE=true` requires a prefetched cache.
Remove the task cache when its ticket finishes.

```sh
ix-build status
ix-build cancel REQUEST-ID
ix-build wait REQUEST-ID
```

`queued` means the request is accepted and waiting for admission. Its command has not started. `running` means it owns a lease and its command has started. Use the request id from status to cancel queued or running work.

`status` already emits JSON; it has no `--json` flag. Read `.requests[]`,
including retained terminal requests, and select `lifecycle_state` before
counting active work. Include `admitted`, which owns a lease before command start.
Each request has string `owner`, `request_id` and
`lifecycle_state`, numeric `queued_seconds`, and an array `current_blocked_reasons`.
Each blocked reason is an object with `reason`, `value`, `limit` and `seconds`;
extract `.reason` before joining text. `size` is an object with `kind`, `basis`
(`request`, `history`, `raised_after_kill`, `policy_default` or `policy_default_capped`), `source`, `runs`,
`asked_memory_bytes`, `granted_memory_bytes`, `reserved_memory_bytes` and
`peak_memory_bytes`. Status
 `current_blocked_reasons` is empty after admission. `historical_blocked_reasons` retains
accumulated queue evidence.

Count queued, admitted and running requests by owner:

```sh
ix-build status | jq '[.requests[] | select(.lifecycle_state == "queued" or .lifecycle_state == "admitted" or .lifecycle_state == "running")] | group_by(.owner) | map({owner: .[0].owner, count: length})'
```

Observed result, with owner anonymized:

```json
[{"owner":"user@host-a:work","count":1}]
```

Print queued owner, request id, state, wait seconds and reason names:

```sh
ix-build status | jq -r '.requests[] | select(.lifecycle_state == "queued") | [.owner, .request_id, .lifecycle_state, .queued_seconds, ([.current_blocked_reasons[].reason] | join(","))] | @tsv'
```

The observed queue was empty, so the second command printed no rows while the
owner count included one running request. `current_blocked_reasons` is `[]` when no
block is active. See [status JSON](https://github.com/agent-ix/ix-build/blob/main/reference.md#status-json)
for the captured object shape and field meanings.

One elected scheduler batches admissions every 250 ms and recovery every two
seconds. Queued workers and callers read notices, with a snapshot check at
least every two seconds. Status reads an atomic snapshot without taking the
state write lock. `wait` reattaches to an accepted request without enqueueing.

Use `ix-build submit` when the caller should exit while the durable supervisor
continues the build. It accepts the same admission options as `run` and prints
`request=<id>` after worker registration. On Linux, submit requires the installed
store's verified host PID namespace. Use `run` in a sandbox or when that
verification is unavailable: a detached process group still dies with its PID
namespace. Abandoned detached queued requests end with `supervision_lost` after
a ten-second startup grace, releasing their queue position and reservation.
Run `ix-build wait <id>` in the background or set
`--notify-command`; do not poll `status`. The notification shell command gets
the request id, terminal state, and exit code as `$1`, `$2`, and `$3`. The flag
overrides `IX_BUILD_NOTIFY_COMMAND`, which overrides the optional policy field
`completion_notification_command`. Notification failures never change the
build result. A user may configure, for example,
`agent-msg send your-server:your-workspace:your-tab "Build $1: $2, exit $3"`;
replace the placeholder with the intended lead address.

Run the installer while queued and running callers stay alive; it does
not cancel work or require an idle queue. It leaves the scheduler in charge.
Publication locks join the kernel wait queue with a 30-second deadline.
Never remove lock files or cancel callers to force installation.
A store the new binary cannot read is refused before publication.
See the [queue reference](https://github.com/agent-ix/ix-build/blob/main/reference.md#queue-coordination).

Nested Cargo inherits `IX_BUILD_REAL_CARGO` from the admitted outer runner.
Its success or failure passes directly to that command without state access,
additional supervision, or signalling the outer lease. Linux memory sampling
rechecks children that disappear during a procfs read. Zombies contribute zero;
unreadable live processes fall back to status anonymous RSS, then total RSS.
Only consecutive wholly unavailable tree samples exhaust `memory_sample_failure_limit`
(default 8); readable samples reset it.

The generated `hold_ms` default is 5,400,000 ms (90 minutes) without captured
stdout or stderr progress. At the deadline, new output warns and extends the
inactivity interval by `hold_ms`; without new output the command is terminated.
This is not a ceiling on total duration. `run` forwards output captured before
termination, and the request's `.stdout` and `.stderr` state files remain until
normal pruning. Supervisor messages use `.worker.stdout` and `.worker.stderr`
and do not count as command progress. Memory caps, admitted units and
supervision remain enforced.

Generated policies reserve `memory_reserve_per_job_bytes=3000000000` (3 GB)
per effective worker for admission, and enforce
`memory_limit_per_job_bytes=8000000000` (8 GB) per worker as a hard cap.
`memory_reserve_per_job_by_class` overrides reservations;
`memory_per_job_by_class` overrides hard limits. The sum of admitted
reservations must fit `memory_budget_bytes` (measured host RAM minus the host
reserve). Hard caps can sum above that budget while each command stays capped.
Generated class reservations use 1.25 GB/job for `block` and `must-fix`,
and 0.75 GB/job for `point`. Four jobs reserve 5 GB or 3 GB respectively;
hard limits keep the 8 GB/job fallback. Existing policies keep their values.

`rss_cap` means memory enforcement killed the command for exceeding its cap, including a cgroup scope whose `memory.events` reports `oom_kill`. Status includes `memory_cap_bytes`; `run` reports the request id, `rss_cap`, and cap in bytes. The observed child signal is retained as diagnostic data. `memory_cap_unavailable` means policy required memory enforcement that the launcher could not establish, so the command was not launched.

`supervision_lost` means the runner lost its watchdog, scope, or lease supervision. It terminates the whole command group with TERM and then SIGKILL after `termination_grace_ms` before returning. Linux recovery uses the kernel boot UUID so a drifting boot timestamp cannot expire a live lease.

`supervisor_lost` is recovery's label when its worker is absent/different and both owned groups are verified gone, without a recorded command outcome. PIDs are namespace-local. `install-tools` pins the host PID namespace and boot UUID once per boot. Host-side `recover` reclaims an extinct foreign namespace after checking its unique namespace init. Linux kills the namespace's members when that init exits. Readable `NSpid` fields distinguish host tasks and non-init members even when their namespace links require elevated permissions. An unreadable possible init retains the reservation with reason `foreign_pid_namespace_live_or_unverifiable`. Ordinary unprivileged host recovery needs no additional permission for host tasks' namespace links. Extinct running leases emit `IB_SUPERVISION_LOST` in their terminal event. Live namespaces retain their leases.

Use `ix-build recover --dry-run` to inspect foreign leases without writing state, policy or failure logs. For an uncertain lease, preview an explicit operator decision with `ix-build recover --dry-run --release <request-id> --reason "owner confirmed ended sandbox"`. Omit `--dry-run` only when authorized to release it. Release refuses observed live worker, watchdog or command evidence. It requires an expired hold or a provably dead owner worker. An accepted release sends no signals and records the operator UID, reason and prior stop in an `operator_release` event with `IB_SUPERVISION_LOST`.

The fallback watchdog counts only the launched command and its descendants, validated against the command's birth identity. Linux thread tasks are excluded so each address space is counted once. Linux uses summed `Pss_Anon` bytes from `/proc/<pid>/smaps_rollup`, proportionally accounting shared anonymous pages and excluding file/tmpfs mappings; unreadable Linux processes use conservative `status/RssAnon` or `status/VmRSS` fallbacks; macOS uses RSS. Exact per-process metrics are recorded in `lease_record.latest_memory_sample`, alongside the peak in `memory_sample`. Each lease logs one initial sample with contributing PIDs/bytes; the sample that crosses the cap is saved in `lease_record.memory_sample`. A cap diagnostic includes measured bytes, cap bytes, and metric. Cgroup OOM diagnostics use `memory.peak` when available.

Each refusal or abnormal completion prints one diagnostic line to the caller
and saves that same text as `message` in the event ledger and status JSON:

```text
ix-build: <CODE> request=<id> limit=<policy key>=<value> measured=<value> (<what>) killed=<pid/command>
```

| Code | Limit source and measurement |
|---|---|
| `IB_RSS_CAP` | `policy.memory_limit_per_job_bytes*parallelism` (or the class override); measured command-tree proportional anonymous memory or conservative RSS fallback on Linux, RSS on macOS |
| `IB_OOM_KILLED` | The same memory cap; the owned scope's `memory.events` counter or retained systemd `Result=oom-kill`. Reports sampled RSS and the actual counter, or counter unavailable with the Result source. `killed` names the owned scope when recorded. |
| `IB_HOLD_TIMEOUT` | `policy.hold_ms`; output or process CPU inactivity milliseconds |
| `IB_SUPERVISION_LOST` | Built-in `policy.supervision_required=true`; worker/watchdog evidence, or degraded supervision with observed exit 0 |
| `IB_REFUSED_MEMORY_BUDGET` | `policy.memory_budget_bytes`; requested admission reservation bytes |
| `IB_REFUSED_CLASS_CAP` | `policy.memory_cap_by_class.<class>`; requested lease bytes |
| `IB_REFUSED_QUEUE` | `policy.MAX_REQUESTS` or `policy.maximum_units`; retained requests or requested units |
| `IB_REFUSED_CAP_UNAVAILABLE` | `policy.on_missing_cgroup`; unavailable cap backend |
| `IB_CANCELLED` | Built-in `policy.run_permitted=true`; caller revoked permission |
| `IB_EXTERNAL_SIGNAL` | Built-in `policy.external_signals=none`; “terminated by signal N from outside ix-build” |
| `IB_COMMAND_EXIT` | Built-in `policy.success_exit_code=0`; actual command exit status |
| `IB_INVALID_REQUEST` | Built-in `policy.valid_request=true` or configured priority bound; rejected input |
| `IB_STATE_UNAVAILABLE` | Built-in `policy.state_access=read_write`; unavailable state/configuration |

Built-in rule names describe required behavior; they are not configurable
policy keys. An unavailable historical measurement is explicit. `killed`
identifies the process group or `not-started/command` for a refusal.
`ix-build error-codes` lists the enum. `code`, `limit_key`, `limit_value`,
`measured_value`, `measured_what` and `killed` are separate JSON fields.
When the worker can continue supervising after a watchdog glitch, it records
the real command exit status. A successful command stays successful and reports
that supervision was degraded. Linux reboot recovery uses the kernel boot UUID;
macOS uses `kern.boottime`. Timestamp-only fallback tolerates 120 seconds of
jitter, so small clock changes do not expire live leases.

Queued requests expose `memory_needed_bytes`, `memory_free_budget_bytes`,
`position`, `queue_depth_at_enqueue`, requested/granted jobs and memory,
per-state timestamps/durations, and `current_blocked_reasons` with observed
value, limit and seconds. Reasons can overlap. Lease-accounted memory-blocked
heads allow fitting backfill through the aging reservation until `max_wait_ms`.
Live-available backfill stops at `(maximum priority + 1) * aging_ms`, or
`max_wait_ms` when shorter. Must-fix precedes aged lower classes until
`max_wait_ms` (default 1,200,000 ms / 20 minutes). Then the oldest eligible
waiter reserves capacity across all classes, with backfill stopped. Owner
sharing and every resource gate still apply; running leases continue.
Status request `starvation_reservation_in_seconds` counts down to eligibility,
is zero when due, and is null outside the queue. Actual admission requires
older eligible waiters and resource blockers to clear.
Backfill never exceeds the memory budget.

`metrics` exports `ix_build_requests_total{host,class,outcome}`,
`ix_build_terminations_total{host,class,code}`,
`ix_build_queue_wait_seconds{host,class}` (histogram), and
`ix_build_blocked_seconds_total{host,class,reason}`. Status JSON's `metrics`
object carries the same families. Counts survive reopening and explicit
pruning. Owner gauges use owner labels; cumulative families exclude owner and request ids.

Existing `requested_memory_bytes`/`granted_memory_bytes` remain hard-cap
fields. Separate `requested_memory_reservation_bytes` and
`granted_memory_reservation_bytes` describe admission. `memory_needed_bytes`
is the reservation needed by a queued request. An event with `correction=true`
repairs a previously published outcome for the same attempt. Use its latest
snapshot; it does not increment counters a second time. Historical counters
retain the originally observed classification.

Use `ix-build policy show` to inspect effective values and their `provenance` (`default` or `configured`, plus the supplying key). Inherited per-class reservation/limit values and the automatic explicit-request ceiling are resolved in the output. `ix-build policy init` writes visible defaults only when absent and preserves existing policies; it has no overwrite flag. Every memory setting can be overridden by a file edit or `policy set` and is reread on admission; running grants remain fixed. Disk reserve accepts any nonnegative byte value through either edit path.

Memory admission uses PSI and paging activity. Linux memory `full avg60`
above `memory_pressure_full_avg60_max` (default 20%) blocks with
`psi_memory_full`; `some avg10` above `memory_pressure_some_avg10_max`
(default 20%) blocks with `psi_memory_some`. Combined `pswpin`/`pswpout`
activity above `swap_io_rate_max` (default 1024 kernel pages/second) blocks
with `swap_io_rate`. Its measurement window, `swap_io_window_ms`, defaults
to 10000 ms and accepts 1000 through 60000 ms. Equality passes.

Swap occupancy above `swap_used_fraction_max` (default 0.5) blocks with
`swap_used_fraction` only when available RAM is below
`memory_available_floor_bytes` (default 8000000000). Quiet high occupancy
admits and appears in `status.memory_pressure_warnings` as
`swap_occupied_quiet`. High occupancy waits with `swap_io_warming_up` while
the first activity window is collected. Missing paging interfaces skip
activity gating and warn with `swap_activity_unavailable` instead.
Warnings stay separate from request `current_blocked_reasons` and blocked-time metrics.

Set any threshold or window in `~/.ix/ix-build/policy.json` or with
`policy set`; each admission rereads the file. `policy show` includes each
effective value and its default/configured provenance. Existing policy
values are preserved. See [memory pressure](https://github.com/agent-ix/ix-build/blob/main/reference.md#memory-pressure-and-measured-reservations)
for window recovery and external sample fields.

Tool manifest versions are minimums: an installed version at or above the pin passes, with SemVer prerelease ordering and build metadata ignored. Entries without `version` require only an executable on PATH; `check-install` never runs their help/version commands. Missing executables fail.

An explicit `CARGO_TARGET_DIR` is preserved by `ix-build run` and the Cargo shim, is excluded from per-lease trimming, and is cleaned by worktree hygiene.

## Install and verify a host

`check-install` reads the live store header with its own reader and fails on any other schema.
It also lists differing running executable images with PID, version, and hash.
On macOS, a process predating installation has an unverifiable pre-swap image; its version is explicitly unavailable.
The command honors `--state` and `IX_BUILD_STATE`.

Installation preserves all existing metrics environment entries from the
unit or plist, reports what it preserved, and defaults `IX_BUILD_KACHE` to
a detected kache executable only when the setting is absent.

Invoke `ix-build install-tools --owner <recorded-owner>`.
Existing schedulers, queued workers and running leases continue. A store the
new binary cannot read fails before the swap, without holding the queue.
During an explicit queue hold, every queued status row includes
`queue_hold` with holder, reason and deadline. Running rows have empty
current blockers; `historical_blocked_reasons` retains prior waits.

Status includes the policy path and hash. No host policy values are chosen by
the installer.

## Recover a store admission cannot use

`IB_STATE_UNAVAILABLE` and `IB_STORE_VERSION` name the bad or missing files and
the store path. Stop all builds, then run `ix-build reset`: it refuses and lists
the pids while any lease, worker or watchdog is alive; otherwise it moves the
queue to `archive/<UTC YYYYmmddTHHMMSSZ>/` next to the store directory (default
`~/.ix/ix-build/archive/`) and prints the archive path; policy history and lock
files stay in place, and it refuses a directory that is not an ix-build store. Never delete store files by hand, and
`install-tools` never resets a store. A missing or corrupt metrics ledger never
refuses admission; it is rebaselined and counted in
`ix_build_telemetry_dropped_total{cause="ledger_rebaselined"}`. `status.store`
and the `ix_build_store_available` and `ix_build_admission_refusals_total{code}`
metrics report store health.

From the ix-build repository root, install the binary, measured policy, and
Cargo shim with `make install-tools ROLLOUT_OWNER=<stable-rollout-owner>`. The command puts the
shim ahead of real Cargo in the supported shell startup files. Start a new
shell after the first install. npm packages are installed with both
`--registry=https://registry.npmjs.org/` and
`--@agent-ix:registry=https://registry.npmjs.org/`, so a user or scope registry
setting cannot route Agent IX package installs through a different registry.
Run `ix-build check-install` to compare installed CLI pins against
`tool-versions.json` in the ix-build repository; its one-line `ok`/`mismatch` output
and exit status are suitable for ix-board cadence checks. This host manifest
does not pin Cargo or rustc; each repository owns its toolchain selection,
using `rust-toolchain` where configured. A `rust-version` value sets an MSRV
floor, not a host-wide toolchain pin.

Only the rollout owner pinned in `~/.ix/ix-build/install.json` may install.
Concurrent installs are rejected. The record stores source commit, artifact
SHA256, UTC install milliseconds and ownership-transfer history. Use
`ix-build install-tools --owner <new> --transfer-from <recorded-owner>` for
an explicit transfer. `check-install` prints these values and fails if a direct
binary write changed the installed artifact. Git builds embed HEAD; source
archives need `IX_BUILD_COMMIT=<full-sha> IX_BUILD_DIRTY=false` at build time
after verifying that the source archive is clean.

`max_queued_per_owner` is a positive policy override. The default is
`ceil(maximum_units/4)`, minimum one. Over-cap submissions get `IB_REFUSED_QUEUE`
with `limit=policy.max_queued_per_owner`, the attempted count, and the setting
to change. Only queued requests count. Status exports `queued_by_owner`
(owner-to-count map) and effective `max_queued_per_owner` (integer).

An abandoned launch with a proven-absent original client and no command members
ends `IB_SUPERVISION_LOST` within one watchdog poll, freeing its lease. Client
birth identities and PID namespaces are recorded separately from replaceable
workers. Live clients, live command members, foreign namespaces and uncertain
kernel group liveness retain capacity; a healthy command's exit remains authoritative.

`run --memory 16GiB` selects a total reservation and hard cap for that request,
without changing parallelism or class defaults. Sizes accept integer bytes or
KB/MB/GB and KiB/MiB/GiB. In `lease_accounted` mode the positive policy
`max_request_memory` ceiling defaults to half `memory_budget_bytes`;
oversized requests get `IB_REFUSED_CLASS_CAP` naming that key. Absolute
`memory_cap_by_class` and the host budget remain authoritative. Status/events
show requested/granted hard memory and reservation bytes; an explicit cap's
diagnostic limit source is `request.memory_bytes`. The status metrics and
Prometheus gauges `ix_build_active_memory_reserved_bytes` / `ix_build_active_memory_limit_bytes`
sum active sizes by `{host,class,state}`, where state is queued or running.

## Entry points for wrappers

Choose the entry point for your wrapper's work, then supply its owner, ticket, and command:

```sh
ix-build run --class point --owner <owner> --ticket <ticket> -- cargo build
ix-build run --class must-fix --owner <owner> --ticket <ticket> -- cargo build
ix-build run --class kani --owner <owner> --ticket <ticket> -- cargo kani
ix-build worktree-run --repository <repo> --slot <n> --ticket <ticket> -- cargo test
```

Use `ix-build status` and `ix-build metrics` to inspect controller state.

Installation measures local cores, RAM, and disk to write a new policy.
Capacity equals logical cores; the memory budget reserves 25% of total RAM.
Existing policy files are preserved. Host owners keep overrides in their local policy.
Windows is unsupported: the process supervisor uses Unix process and signal
APIs.

An installer that dies during the binary swap leaves a journal; the next
`install-tools` restores the original binary before it begins.

Policy `set` and `init` join the kernel lock queue
for `policy_writer_wait_ms` (default 10,000 ms; range 1..=86,400,000), using
a bounded blocking wait. A timeout says `policy writer is busy`, names the lock path and
elapsed wait, and reports the holder PID/command when Linux exposes it.
Plain policy file edits with a backup remain supported and are recorded in
the policy ledger on the next observed edit.
