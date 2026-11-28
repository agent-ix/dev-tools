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

Memory-blocked heads permit fitting backfill until their bounded aging
reservation. Must-fix requests precede aged lower classes; admission never
overcommits the memory budget. Queued status includes required memory and free
budget. Linux reboot checks use the kernel boot UUID, macOS uses
`kern.boottime`, and timestamp-only fallback ignores jitter up to 120 seconds.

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
transition, `--drain` waits only for short publication locks. It takes
no queue hold and leaves the running scheduler in charge. Conflicting stores
and unsafe aliases still cause refusal.

New writers keep shared state readable by legacy callers. Additional metadata
and telemetry use separate durable files; the legacy metrics ledger stays in
place. New telemetry starts at the recorded migration boundary. Events pruned
by a legacy writer before new telemetry observes them produce an explicit
`legacy_pruned_history` count. Installation rollback restores commands without
rewinding completed work or its telemetry. Upgrades outside this compatibility
mode retain the usual lease drain.

Environment variables use `IX_BUILD_*`; every legacy `LOCKED_BUILD_*` runtime
setting remains a fallback during transition. The new spelling wins, and each
legacy spelling used emits one warning line on stderr (without its value). New diagnostics emit `IB_*`;
legacy `LB_*` codes remain readable in existing status and ledger data.
Prometheus metric families keep the `ix_build_*` prefix. Installation retires
the previous monitoring units and renames their collector file, preventing
duplicate producers. Shell startup files select the new Cargo shim.

## Cargo profile and build diagnostics

`install-tools` maintains `[profile.dev] split-debuginfo = "unpacked"` on Linux.
Other platforms keep their existing Cargo profile. Override the declaration in
`~/.ix/ix-build/cargo-profile.json`:

```json
{"linux":{"dev":{"split-debuginfo":"packed"}}}
```

Accepted values are `off`, `packed`, `unpacked`, or `null` to disable maintenance.
`policy show` includes the declaration and its default/configured provenance.

Installation changes only the managed key in `~/.cargo/config.toml`, preserving
comments, other profile settings, and target/cache paths. Cargo's legacy
`~/.cargo/config` takes precedence when present and receives the update instead.
A changed existing file is backed up as `~/.cargo/config.ix-build.bak`.
Writes use a temporary sibling and atomic rename. Equal values leave the file
and backup untouched. Symlinked configs require an explicit user edit.

`CARGO_PROFILE_DEV_SPLIT_DEBUGINFO` skips installation of the managed key.
During builds, Cargo environment variables, repository `.cargo` configuration,
and Cargo `--config` retain their normal precedence. Repository toolchain pins
remain in effect. Profile settings in Cargo configuration override manifest
profiles, as described in the [Cargo reference](https://doc.rust-lang.org/cargo/reference/config.html#profile).

Run diagnostics from the build's working directory with the same environment:

```sh
ix-build doctor-build
ix-build doctor-build --cargo-config 'profile.dev.split-debuginfo="off"'
```

Repeat `--cargo-config` for each Cargo `--config` assignment or file in build order.
The JSON report includes the declared profile, effective dev overrides, and their sources.
It reports rustc version, host triple, active toolchain, and repository pin.
Version probes cover the linker driver, glibc, GCC, and binutils.
The maintained setting includes Cargo's platform default when absent.
Unavailable version probes have `available: false`; other profile fields list
explicit overrides. Rust flags are reported; effective linker flags take precedence over Cargo target
linker selection. Unsupported config includes and cfg-selected linkers or rustflags
produce a configuration error before reporting effective values.

Exit status is 0 when the effective managed profile matches the declaration,
1 for profile drift, and 2 for configuration or I/O errors. Disabled maintenance
and other platforms have no declared profile to drift from. Diagnostics are
read-only; native versions and toolchain comparisons are facts for comparison.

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

Use `ix-build run --memory 16GiB ... -- cargo test ...` for a total
per-request reservation and hard cap. `max_request_memory` defaults to half
`memory_budget_bytes`; a positive policy override may set a different ceiling.
Requests above that ceiling receive `IB_REFUSED_CLASS_CAP`. Absolute class
caps and the total admission budget still apply. This option requires
`lease_accounted` mode and leaves class defaults and job counts unchanged.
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

Each leased job with an effective target gets `TMPDIR=<target>/.tmp` on the
same target path. Explicit relative or absolute `CARGO_TARGET_DIR` remains
authoritative; relative paths resolve from the command's working directory.
A `.tmp` symlink is refused. For a sandbox that cannot write the host's shared
target, select a writable target inside its worktree on the build disk.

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

The generated `hold_ms` policy default is 5,400,000 ms (90 minutes), the
ceiling for any command. Tune `hold_ms` in the host policy for each host.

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

Drain queued and running leases before this upgrade. Old binaries reject the
new strict fields; `install-tools` refuses an active queue and preserves a
backup of the old combined policy when migrating to separate reservation and
hard-limit settings. See the [operator skill](../../skills/ix-build/SKILL.md)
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
Linux proportional anonymous memory (`Pss_Anon`) or macOS RSS. Its initial
sample logs each contributing PID and bytes; cap diagnostics name the metric,
measured bytes, and cap.
A required systemd scope that cannot start with
`on_missing_cgroup=refuse` reports `memory_cap_unavailable` and does not launch
the command. When `hold_ms` ends a command, status and `run` output report the
configured limit and identify policy `hold_ms` as the setting to change.
See [reference.md](reference.md) for policy fields, telemetry, recovery, and
host setup.

## Export build telemetry

[Scrape build telemetry](monitoring/README.md) installs a per-host textfile refresh,
Prometheus alert rules, and a Grafana dashboard. [Metric semantics](monitoring/metrics.md)
defines duration, memory, capacity, failure, identity, and host-policy series.
