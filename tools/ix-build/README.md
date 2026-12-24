---
type: readme
---
# ix-build

ix-build queues shared-host builds and starts each command when its resource lease is admitted.

Refusals and abnormal completions report stable `IB_*` codes with the request,
policy limit, measurement and affected process in one stderr line. The same
diagnostic appears in status and the event ledger. Queue traces include rank,
resource blockers, per-state timing and requested/granted jobs and memory;
Prometheus counters and histograms summarize these by host and class. See the
[operator skill](../../skills/ix-build/SKILL.md) for the code catalog and
metric labels.

Lease-accounted memory-blocked heads permit fitting backfill through aging.
After `max_wait_ms` (default 20 minutes), the oldest eligible waiter
reserves capacity across all classes. Owner sharing and resource gates still apply.
Queued status includes the reservation countdown, required memory and free budget.
Linux reboot checks use the kernel boot UUID, macOS uses
`kern.boottime`, and timestamp-only fallback ignores jitter up to 120 seconds.

Shared cache reads and automatic main publication are separate policy choices.
Opt-in publication captures successful clean main builds in a private cache,
then uploads their artifacts to a configured filesystem remote. See
[automatic main cache publication](reference.md#automatic-main-cache-publication)
for configuration, source checks and outcomes.

## Store location and recovery

`ix-build` keeps one queue store at `~/.ix/ix-build/state/` and reads one policy
file, `~/.ix/ix-build/policy.json`. Environment variables use `IX_BUILD_*`;
diagnostics use `IB_*` codes. `--state` and `IX_BUILD_STATE` select another
store, but a path under the system temporary directory is refused: temporary
cleaners delete files that are read often and written rarely, which loses the
queue. The store has schema 4. Any other schema stops with `IB_STORE_VERSION`
and names the file.

Admission depends only on `state.json`. A missing, corrupt or gapped metrics
ledger is rebaselined at the current event, counted as
`ix_build_telemetry_dropped_total{cause="ledger_rebaselined"}`, warned once, and
admission continues.

If `state.json` cannot be used, `IB_STATE_UNAVAILABLE` or `IB_STORE_VERSION`
names the bad or missing files, the store path, and the recovery step: stop all
builds, then run `ix-build reset`. `reset` refuses and lists the pids while any
lease, worker or watchdog is alive. Otherwise it moves the queue members to
`archive/<UTC YYYYmmddTHHMMSSZ>/` next to the store directory (for the default
store, `~/.ix/ix-build/archive/`), leaves the empty store in place and prints the
archive path as JSON. The lock files, host namespace marker and policy audit
trail stay where they are. Reset refuses a directory that is not an ix-build
store, a store with an unfinished install journal, and a store whose locks are
held. `install-tools` never resets a store.

`status` reports the store in a `store` object (`path`, `available`,
`state_file_present`, `other_files`, `problem`). The metrics exporter publishes
`ix_build_store_available` (1 or 0) and
`ix_build_admission_refusals_total{code}` for `IB_STATE_UNAVAILABLE` and
`IB_STORE_VERSION`.
Prometheus metric families use the `ix_build_*` prefix. Shell startup files select
the Cargo shim.

## Install all host admission tools

From the repository root, install ix-build, the Cargo shim, and a measured
host policy with one command:

```sh
make install-tools ROLLOUT_OWNER=host-a:tools:rollout
```

The installer builds and copies the binary only when its bytes change. It
creates `~/.ix/ix-build/policy.json` from the host's core, memory, and
disk measurements, writes `~/.local/share/dev-tools/installed.json`, and adds
`~/.local/lib/ix-build/shims` ahead of the real Cargo path in shell startup
files. Re-running the command leaves identical files untouched. Start a new
shell after the first install.

The rollout owner is pinned in `~/.ix/ix-build/install.json`, together with
the source commit, artifact SHA256, install time and ownership transfers.
Installs are serialized and another owner is refused. Transfer explicitly with
`ix-build install-tools --owner <new> --transfer-from <recorded-owner>`.
`check-install` prints provenance and fails if the installed binary hash differs
from its recorded artifact. Source archives must be built with
`IX_BUILD_COMMIT=<full-sha> IX_BUILD_DIRTY=false` from a verified clean source
archive; Git builds embed their source HEAD and working-tree status.

Each owner may queue `ceil(maximum_units/4)` requests (minimum one), with a
positive `max_queued_per_owner` policy override. Extra submissions receive
`IB_REFUSED_QUEUE` with the limit and attempted count. Running and completed
requests do not consume queue slots. Status includes `queued_by_owner` and
the effective `max_queued_per_owner`.

Admission shares concurrent units across owners with waiting work.
Policy `owner_running_share` sets a positive share; the default is `ceil(capacity_units/active_owners)`.
An owner's first request can exceed its share. A waiting large request reserves space as running leases finish.
Among eligible owners, the least recently granted owner gets the next turn within a class.
Waiting requests are ordered by class priority, then the host's `first_project`, then owner turn, then arrival.
A request that waits long enough takes its turn whatever its class, so nothing starves.
One owner can use all available capacity when others have no queued work.
Status adds `running_by_owner` and `oldest_queued_seconds_by_owner`; request blockers include `owner_share`.
Metrics `ix_build_owner_running` and `ix_build_owner_queued` include zero values for active owners.

### Memory sizes

A caller names only the command and its ticket:

```sh
ix-build run --class point --ticket ABC-123 -- cargo test
```

ix-build sizes the request from the measured peaks of earlier runs of the same
kind: the same class, repository and command shape.
The shape includes Cargo's package and target selection, so `cargo test --workspace` and `cargo test -p parser` are different kinds.
The hard cap is the largest retained peak plus headroom. The reservation is a typical peak plus headroom.
After a kill by its own cap, the next run of the kind gets twice that cap, up to the maximum.
The killed cap stays in history as a peak, so small runs in between do not shrink the next size.
A kind with fewer than `memory_history_min_runs` runs gets the policy default for its class, capped at the maximum size.

The run's final result states the decision, and `status` reports the same facts in each request's `size`:

```text
result request=store-a:r42 state=succeeded class=point waited=4.0s waited_for=memory_budget:4.0s size_asked=none size_granted=3000000000 size_reserved=3000000000 size_peak=1000000000 size_basis=history size_runs=3 kind=point/sample/check
```

A memory kill adds `killed_by`: `own_cap`, `nested_scope`, `shared_limit` or `unknown`.
`size_basis` is `history`, `raised_after_kill`, `policy_default`, `policy_default_capped` or `request`.
The [size and order reference](reference.md#sizes-from-measured-history) lists the rules and policy keys.

A named size is optional and overrides history.
Use `ix-build run --memory 16GiB ... -- cargo test ...` for a total
per-request reservation and hard cap. `max_request_memory` defaults to half the
smaller of the configured budget and measured RAM minus `memory_reserve_bytes`.
The ceiling also applies to automatic hard caps; a positive policy override changes it.
Requests above that ceiling receive `IB_REFUSED_CLASS_CAP`. Absolute class
caps apply in both modes. `lease_accounted` requests also count against the
total reservation budget. `--memory` works with both
`lease_accounted` and `live_available` admission. In `lease_accounted`, it
counts against the reservation budget. In `live_available`, the hard cap is
bounded by the request and class ceilings, aggregate cap-sum limit, and
measured available-memory growth headroom. Explicit memory leaves class
defaults and job counts unchanged.
For a larger default per-job hard limit, configure `memory_per_job_by_class.<class>`.
The absolute `memory_cap_by_class.<class>` must also fit the requested limit.
In `live_available`, `memory_budget_bytes` is not a reservation-sum gate.
Status/events retain requested and granted memory and reservations. Status and
Prometheus expose `ix_build_active_memory_reserved_bytes` and `ix_build_active_memory_limit_bytes`,
summed by `{host,class,state}` (`queued` or `running`).

All lanes use the store and policy under `~/.ix/ix-build`, independent of
lane `IX_HOME`.
New policies select writable local build storage by device class: NVMe before
other SSDs, then HDDs. Equal classes prefer HOME; another disk needs at least
100 GB free. Read-only, removable and known network/temporary mounts are
excluded. Targets use `<mount>/ix-build-<uid>/targets`, or
`~/.ix/ix-build/targets` when HOME is the selected fallback.

Writable and read-only lanes use that same queue, owned by the user with mode
`0700`. Existing policy needs only read access. An absent policy is published
atomically once. Unwritable generated
target roots fall back to the store's `targets` directory. Explicit state and policy
paths remain authoritative. `status` reports `state_path`; `policy show` prints
the state and policy paths to stderr alongside policy JSON on stdout.

Jobs use a short per-owner `TMPDIR` under `disk_path`, outside Git worktrees.
Paths use `/tmp` when the build disk path is inside Git or too long for sockets.
The default directory is under 70 bytes. Caller `CARGO_TARGET_DIR` remains authoritative.
Set policy `tmpdir` to override the temporary directory; relative values resolve from the command cwd.
Temporary directories must be private and cannot be symlinks.

For a per-command override, put `env` inside the admitted command:

```sh
ix-build run --class point -- env TMPDIR=/tmp cargo test -j 4 -- --test-threads=4
```

Inside an admitted run, the Cargo shim executes real Cargo directly, without
state access or policy creation. It recognizes `IX_BUILD_LEASE=1`. The outer runner retains admission.

Check pinned versions of the installed tools with:

```sh
ix-build check-install
```

The install target runs the version check after setup. Its machine-readable
one-line results report `ok` or `mismatch` per tool and it exits 0 when every
minimum is met and every presence-only executable is available, 1 otherwise.
It also checks the live store reader version and reports differing running executable images by PID and version.
On macOS, pre-install process images are unverifiable and their versions are explicitly unavailable.
Presence-only tools are checked without invoking their help/version commands.
ix-board 0.12.4 meets a 0.12.3 minimum. Pins live in
[`tool-versions.json`](tool-versions.json).

Installation derives a new policy from local hardware:

- Capacity and maximum units equal detected logical cores; maximum load is twice that count.
- Memory reserve is 25% of total RAM, rounded down; the remainder is the lease budget.
- Cargo jobs are bounded by core count and budget divided by the default per-job reservation, with a minimum of one.
- Disk reserve is 10% of available space.

RAM detection uses the operating system through `sysinfo` (Linux memory information or macOS `sysctl`).
Edit `policy.json` or use `policy set` to override generated values.
Installation preserves an existing policy.

The generated `hold_ms` policy default is 5,400,000 ms (90 minutes). It is an
output or CPU inactivity interval, not a ceiling on total command duration.
When the deadline arrives, new captured stdout or stderr, or at least 1% of the
interval in accumulated CPU time (10 ms minimum) in the command process group,
causes ix-build to warn and extend the interval by `hold_ms`; no output or CPU
progress during an interval ends the command. Memory caps, admitted units and
supervision remain enforced.

## Run a command

```sh
ix-build run -- cargo test -p x
```

No owner, ticket, state, or config flags are required. Owner and ticket values
come from the environment or the current user, host, directory, and Git branch.
Use `--class must-fix`, `--class point`, `--class block`, or `--class periodic`;
the default class is `periodic`. Set `IX_BUILD_OWNER` or
`IX_BUILD_TICKET` to override the derived labels.

## Replace the retired build wrappers

Choose the entry point for your wrapper's work, then supply its owner, ticket, and command:

```sh
ix-build run --class point --owner <owner> --ticket <ticket> -- cargo build
ix-build run --class must-fix --owner <owner> --ticket <ticket> -- cargo build
ix-build run --class kani --owner <owner> --ticket <ticket> -- cargo kani
ix-build worktree-run --repository <repo> --slot <n> --ticket <ticket> -- cargo test
```

Use `ix-build status` and `ix-build metrics` to inspect controller state.

`worktree-run` serializes each repository slot, assigns it a stable owner, and
admits the command with the `arch-test` class. Kani uses a separate `kani`
class. Both classes are present in a generated host policy and metrics labels.
Build and test commands run on Linux and macOS. Windows is unsupported because
the process supervisor and signal handling use Unix APIs.

## Check a request

```sh
ix-build status
ix-build cancel REQUEST-ID
ix-build wait REQUEST-ID
```

`queued` means the request is accepted and waiting for capacity. Its command has
not started. `running` means the request holds a lease and its command has
started. Status includes the request id needed by `cancel`.

One elected scheduler handles admission and recovery for the store. Queued
workers read request notices without polling the state write lock. Status reads
an atomic snapshot and remains available while a writer holds that lock.
`wait` attaches to an existing request and returns its recorded exit status.
It preserves the request id and queue age.

Use `submit` when the caller should exit while the build continues. On Linux it
requires the installed store's verified host PID namespace; sandboxes and stores
without that verification must use `run`. A process group cannot survive the
destruction of its PID namespace. Submit reports success only after its worker
registers. An abandoned detached queued request ends with `supervision_lost`
after a ten-second startup grace, freeing its queue position and reservation.
Submit accepts the same
admission options as `run` and prints `request=<id>` after worker registration.
Wait for the result in the background, or configure a completion command; do
not poll `status`:

```sh
request_id=$(ix-build submit --class point -- cargo test -p package-name | sed 's/^request=//')
ix-build wait "$request_id" >build.log 2>&1 &
```

`submit --notify-command '<shell command>'` runs the configured command once
after completion. It receives the request id, terminal state, and exit code as
`$1`, `$2`, and `$3`. Without the flag, `IX_BUILD_NOTIFY_COMMAND` takes
precedence over the policy's optional `completion_notification_command`.
Notification failures do not change the build result. For example, configure
this command only after replacing the address with your own lead address:

```sh
ix-build submit --notify-command 'agent-msg send your-server:your-workspace:your-tab "Build $1: $2, exit $3"' -- cargo test -p package-name
```

In the default `lease_accounted` mode, Cargo leases reserve the resolved
parallelism times `memory_reserve_per_job_bytes` (default 3 GB) against the
host budget. Their enforced hard cap uses `memory_limit_per_job_bytes`
(default 8 GB) independently. Non-Cargo commands use requested units.
Reservations can be overridden per class with `memory_reserve_per_job_by_class`;
`memory_per_job_by_class` overrides hard limits. Generated policies reserve
1.25 GB per job for `block` and `must-fix`, and 0.75 GB for `point`.
A `-j2` point command reserves 1.5 GB under its 16 GB hard cap.
Admission never exceeds the sum of
reserved memory allowed by the measured budget.

Live admission charges running builds' unused expected peaks before admitting another build.
Expected peaks default to half the hard cap; memory-blocked heads allow bounded backfill.
By default, summed hard caps also fit the build budget.
See [growth accounting and aggregate confinement](reference.md#aggregate-build-memory-confinement) for limits, reserve behavior, and numeric queue reasons.

The installer validates the live store before atomic publication and preserves
the scheduler, running leases and queued requests. A store it cannot read is
refused before publication. See the [operator skill](../../skills/ix-build/SKILL.md)
for recovery and PID-namespace details.

If memory enforcement kills a command for exceeding its cap, status reports
`rss_cap`, including a scope whose `memory.events` reports `oom_kill`.
Status includes `memory_cap_bytes`; `run` prints the request id, reason, and
cap in bytes. The direct child's signal remains available as diagnostic data.
If watchdog or scope supervision disappears, the runner terminates the whole
command group before returning and records `supervision_lost`. It sends TERM
and escalates to SIGKILL after the configured grace period. Linux recovery uses
the kernel boot UUID to distinguish a reboot from boot-timestamp drift.
Host-side recovery drains provably extinct PID namespaces and retains live or unverifiable leases.
Use `recover --dry-run` to preview decisions and `recover --release <request-id> --reason <text>` for an authorized, audited operator release.
The fallback watchdog counts only the command tree:
Linux proportional anonymous memory (`Pss_Anon`), with conservative status RSS
fallbacks for unreadable processes, or macOS RSS. Its initial
sample logs each contributing PID and bytes; cap diagnostics name the metric,
measured bytes, and cap.
A required systemd scope that cannot start with
`on_missing_cgroup=refuse` reports `memory_cap_unavailable` and does not launch
the command. When `hold_ms` ends a command for lack of captured output,
status and `run` output report the inactivity limit. `run` forwards output
written before termination, and the request's `.stdout` and `.stderr` files in
the state directory remain available until normal pruning. Supervisor messages
are kept separately in `.worker.stdout` and `.worker.stderr` so they do not
count as command progress.
See [reference.md](reference.md) for policy fields, telemetry, recovery, and
host setup.

## Export build telemetry

[Scrape build telemetry](monitoring/README.md) installs a per-host textfile refresh,
Prometheus alert rules, and a Grafana dashboard. [Metric semantics](monitoring/metrics.md)
defines duration, memory, capacity, failure, identity, and host-policy series.

### Installation publication and policy edits

`install-tools` publishes the binary atomically under the admission and state
locks, which it takes with a 30-second deadline, leaving the scheduler and
running builds in place. Only the binary swap is journaled. If an installer dies
during the swap, the next `install-tools` restores the original binary before it
begins. During an explicit queue hold (`ix-build queue pause`), each queued
status row includes `queue_hold` with holder, reason and deadline. Running rows
have empty current blockers; `historical_blocked_reasons` retains queue history.

`status.policy_file` reports the policy path, hash and mtime.

Metrics installation merges existing unit/plist environments, including custom
keys and configured `IX_BUILD_KACHE`, and reports preserved settings. If absent,
`IX_BUILD_KACHE` defaults to the detected kache executable.

Policy writers (`set`, `init`) join the kernel lock queue
for `policy_writer_wait_ms` (default 10,000 ms; valid 1..=86,400,000). On
timeout, `policy writer is busy` names the lock, elapsed wait and available
Linux holder PID/command. Plain file edits with a backup remain supported.

### Long multi-command gates

Launch the entire gate inside one admission, for example
`ix-build run --class point --memory 24GB -- cargo xtask gate`.
The outer lease's `hold_ms` is an output or CPU inactivity interval for the whole gate.
Cargo queries (`metadata`,
`--version`, `locate-project`, `pkgid`, `tree`, `help`) pass through the PATH
shim with the caller's streams. Builds stream stdout and stderr while retaining
request logs. Inner `ix-build run` calls and shim builds inherit the outer
request identity and verify their membership in its live command tree.
They share its memory budget and process supervision. The outer hold deadline
also bounds nested commands. Retained
queued children linked to a parent are cancelled when that parent finishes.

## Central queue

One queue, a host agent on each machine, the caller unchanged (FR-018). Put a
shared token in `~/.ix/ix-build/queue-token` on every machine, then:

```sh
ix-build queue-server --listen 10.0.0.1:7420 --data ~/.ix/ix-build/queue   # once
ix-build host-agent --queue 10.0.0.1:7420 --host terra                      # on each host
export IX_BUILD_QUEUE=10.0.0.1:7420                                         # on callers
ix-build run --class point -- cargo test        # runs on whichever host has room
ix-build queue-status                           # jobs and hosts
ix-build queue-move 12                          # place a running job on another host
```

A job runs in the same directory path on its host and hosts without it decline.
The server listens on a private network address; the token is its only check.
