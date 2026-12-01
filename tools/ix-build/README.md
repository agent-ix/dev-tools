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

## Transition from locked-build

`install-tools` installs `ix-build` and a temporary
`~/.local/bin/locked-build` symlink to it. Keep that symlink until all lanes
confirm the migration; remove it afterwards.

Existing `/tmp/locked-build-<uid>` and `~/.ix/locked-build` namespaces
stay in place. Installation publishes the corresponding `ix-build` paths as
aliases to those exact directories. This preserves open lock inodes, queued
and running lease paths, policy history and the event ledger. Before
installation, the new binary selects the existing namespace automatically.
Conflicting old and new stores cause an error; neither is overwritten.
Fresh hosts create only the new paths. The initial rename can run with active
leases, queued work and legacy callers. Aliases share the existing store and
lock; installation keeps the legacy directory in place. Host policy becomes
a durable regular file under `~/.ix/ix-build/policy.json`; the old shared policy
path aliases that file for surviving callers. Policy edits affect subsequent
admissions while running leases retain their recorded limits. During this
transition and on ordinary compatible upgrades, `--drain` waits only for short publication locks. It takes
no queue hold and leaves the running scheduler in charge. Conflicting stores
and unsafe aliases still cause refusal.

New writers keep shared state readable by legacy callers. Additional metadata
and telemetry use separate durable files; the legacy metrics ledger stays in
place. New telemetry starts at the recorded migration boundary. Events pruned
by a legacy writer before new telemetry observes them produce an explicit
`legacy_pruned_history` count. Installation rollback restores commands without
rewinding completed work or its telemetry. Compatible upgrades retain the
running scheduler and leases.

Environment variables use `IX_BUILD_*`; `LOCKED_BUILD_*` variables are ignored.
Existing state and policy paths containing `locked-build` remain supported,
including requests persisted by earlier binaries. New diagnostics emit `IB_*`;
legacy `LB_*` codes remain readable in existing status and ledger data.
Prometheus metric families keep the `ix_build_*` prefix. Installation retires
the previous monitoring units and renames their collector file, preventing
duplicate producers. Shell startup files select the new Cargo shim.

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
Among eligible owners, the least recently granted owner gets the next turn; must-fix work retains priority.
One owner can use all available capacity when others have no queued work.
Status adds `running_by_owner` and `oldest_queued_seconds_by_owner`; request blockers include `owner_share`.
Metrics `ix_build_owner_running` and `ix_build_owner_queued` include zero values for active owners.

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
`--memory` is accepted in both admission modes. In `live_available`, the
request remains bounded by `max_request_memory`, class caps, aggregate
cap-sum, and available-memory growth checks. `memory_budget_bytes` is not a
reservation-sum gate in that mode.
Status/events retain requested and granted memory and reservations. Status and
Prometheus expose `ix_build_active_memory_reserved_bytes` and `ix_build_active_memory_limit_bytes`,
summed by `{host,class,state}` (`queued` or `running`).

All lanes use `/tmp/ix-build-<uid>` and its `policy.json`, independent of
lane `IX_HOME`. `~/.ix/ix-build/state` and `policy.json` are host aliases.
New policies select writable local build storage by device class: NVMe before
other SSDs, then HDDs. Equal classes prefer HOME; another disk needs at least
100 GB free. Read-only, removable and known network/temporary mounts are
excluded. Targets use `<mount>/ix-build-<uid>/targets`, or
`~/.ix/ix-build/targets` when HOME is the selected fallback. Existing host
policies retain their paths. Installation moves an existing policy from
`~/.config/ix-build/policy.json`, preserving host settings. Conflicting
legacy and host policies stop installation and leave both files intact.

Writable and read-only lanes use that same queue, owned by the user with mode
`0700`. If IX home is read-only, the runner uses the queue directly without
creating the symlink. A conflicting existing state path stops the command.
Existing canonical policy needs only read access. An absent policy is published
atomically once in the shared directory. Unwritable generated
target roots fall back to its `targets` directory. Explicit state and policy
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
state access or policy creation. It recognizes `IX_BUILD_LEASE=1` and the
legacy runner's nonempty `CARGO_TARGET_DIR` plus equal, positive
`CARGO_BUILD_JOBS` and `RUST_TEST_THREADS`. The outer runner retains admission.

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
Live legacy workers retain their existing behavior. Submit accepts the same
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
the scheduler, running leases and queued requests. An incompatible store is
refused before publication. It preserves a backup of the old combined policy
when migrating to separate reservation and hard-limit settings. See the [operator skill](../../skills/ix-build/SKILL.md)
for migration and PID-namespace recovery details.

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

### Installation publication and policy reconciliation

Compatible `install-tools` upgrades publish atomically under short admission
and state locks, leaving the scheduler and running builds in place.
Preflight runs before these locks. `--drain` retains its spelling for existing
callers and selects a bounded publication wait.
The wait is at most 30 seconds, shortened by `--drain-timeout-ms` and
`install_drain_timeout_ms`. Incompatible stores fail before publication.
During an explicit queue hold, each queued status row includes `queue_hold`
with holder, reason and deadline. Running rows have empty current blockers;
`historical_blocked_reasons` retains queue history.

A divergent runtime policy and durable policy cause refusal with paths,
SHA256 hashes, modification times, newer file and differing keys. Preview
`ix-build policy adopt-runtime` (or `--dry-run`). After choosing runtime
values, use `ix-build policy adopt-runtime --apply`. Both originals are backed
up beside their files. Runtime values are copied into the durable policy,
with relative paths resolved. The runtime path then becomes a symlink.
Use `--state <runtime-directory> --config <durable-policy>` for explicit roots.
`status.policy_file` reports the effective path, link target, hash and mtime.

Metrics installation merges existing unit/plist environments, including custom
keys and configured `IX_BUILD_KACHE`, and reports preserved settings. If absent,
`IX_BUILD_KACHE` defaults to the detected kache executable. No host policy edits
are needed for an upgrade.

If an installer dies during a binary swap, its transaction journal keeps
admission fenced even after the drain deadline. Use `ix-build queue resume`
to restore that interrupted transaction before admitting new work.

Policy writers (`set`, `init`, `adopt-runtime --apply`) join the kernel lock queue
for `policy_writer_wait_ms` (default 10,000 ms; valid 1..=86,400,000). The
bounded blocking wait shares one budget across adoption's two locks. On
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
