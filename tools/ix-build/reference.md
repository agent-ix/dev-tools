---
type: reference
---
# Host policy and telemetry

A host policy is a JSON document defining build admission and supervision limits.

## Architecture

The store owns durable requests, transition history, policy audit hashes and host
admission mode. The scheduler grants leases; workers and watchdogs retain process
ownership until verified exit. OS locks coordinate writers and elections; they
are not a substitute for persisted state.

```mermaid
stateDiagram-v2
    [*] --> Open
    Open --> Held: queue pause / failed install recovery
    Held --> Open: queue resume / completed install / rollback
    state Held {
        [*] --> Waiting
        Waiting --> Overdue: persisted deadline exceeded
    }
```

```mermaid
flowchart LR
    Check --> PublicationLocks --> SwapBackup --> Verify --> Unlock
    SwapBackup & Verify --> Rollback
    Rollback --> Unlock
```

Rules:

1. Held blocks grants and new supervisor launches. Requests retain identity,
   enqueue sequence and age; running work continues. `queue pause
   --alert-after-ms 900000` persists the hold, and `queue resume` releases it.
   Repeated pause/resume in the wrong mode returns `IB_INVALID_TRANSITION`.
2. `install-tools --owner OWNER` atomically replaces the binary while
   preserving the running scheduler and all leases. It takes the admission and
   state locks with a 30-second deadline. A store the new binary cannot read
   fails before the binary swap.
3. Rust stage types enforce Check → Lock → Swap → Verify → Commit. Only the
   binary swap is journaled: the original binary is backed up before replacement
   and restored if verification fails.
4. An installer that dies during the swap leaves its journal. The next
   `install-tools` restores the original binary before it begins. Hold age,
   bound and paused gauges drive `IxBuildQueueHoldOverdue` after one minute
   beyond the configured deadline.
5. Running images and queued workers retain their existing locks, identities
   and command environments. The scheduler keeps its election lock; subsequent
   launches use the newly published service binary.
6. `policy set KEY VALUE` validates the typed policy and cross-field constraints,
   including `max_bytes` requiring `target_root`. Disk reserve accepts any
   nonnegative byte value. It backs up the previous bytes and records the policy hash
   in `policy-ledger.json` and prints the field's before/after values.
   Plain file edits are supported; this command is an optional convenience.
7. Store schema 4 declares `min_reader_version: 4`. Readers check the header
   before decoding request payloads, and decoding rejects unknown fields. Any
   other schema, or an unknown field, returns `IB_STORE_VERSION` naming the
   file and the store, with the `ix-build reset` step.
8. Admission still enforces resource budgets and priority/FIFO rules. Recovery
   retains live or unverifiable leases; a hold never authorizes release.

Status and events carry a flat diagnostic (`code`, `message`, `limit_key`,
`limit_value`, `measured_value`, `measured_what`, `killed`) and queue trace.
The [ix-build skill](../../skills/ix-build/SKILL.md) lists the stable
error codes and metrics. `memory_needed_bytes` and `memory_free_budget_bytes`
in each status request explain memory-budget waits. Lease-accounted backfill
can use free budget until the head's hard `max_wait_ms` reservation.
After `max_wait_ms`, the oldest eligible waiter takes precedence across all classes.

## Status JSON

`ix-build status` emits a JSON object without a `--json` option. The envelope
includes `schema_version`, `store_id`, `host`, `observed_at_ms`, `state_path`, `store`,
`source_error`, capacity counters, `queue_hold`, `queued_by_owner`, `requests`,
`events`, `sample`, `metrics`, `next_event_sequence` and `pruned_events`.
`requests` includes retained terminal work as well as queued and running work.
`queued_by_owner` counts only queued requests; it excludes running work.
`running_by_owner` includes admitted leases, and `oldest_queued_seconds_by_owner` reports each owner's longest wait.
Request `current_blocked_reasons` includes `owner_share` alongside memory, load, and capacity blockers.
Owner gauges `ix_build_owner_running` and `ix_build_owner_queued` emit both values for every active owner.

These fields select and explain individual requests:

| Field | Type | Meaning |
|---|---|---|
| `owner` | string | Owning lane label |
| `request_id` | string | Durable store-qualified request identifier |
| `lifecycle_state` | string | queued, admitted, running, succeeded, failed, timed_out, cancelled or refused |
| `queued_seconds` | number | Accumulated queue wait in seconds |
| `current_blocked_reasons` | array of objects | Constraints under the current policy and host sample |
| `historical_blocked_reasons` | array of objects | Accumulated constraints and blocked durations |
| `queue_hold` | object or null | Queued request's hold: holder, reason, deadline |
| `size` | object or null | Memory size asked, granted and reserved, with its reason; null when policy cannot grant the size |
| `supervision_warning` | string or null | Supervision problem independent of the command result |

Each blocked-reason object has a string `reason` and numeric `seconds`,
`value` and `limit`. Empty arrays mean no recorded block.
In status, `current_blocked_reasons` is empty after admission. History remains in `historical_blocked_reasons` and event traces.
Current observations have `seconds: 0`, except holds, which report hold age.
`reason` is recomputed for queued work. Every held waiter includes `queue_hold`
and the hold's holder, reason and deadline in `queue_hold`.
An observed successful exit has no failure code or claimed kill, even when
`supervision_warning` records a supervision problem.

`size` has `kind` (`class/repository/command`), `basis`, `source`, `runs`,
`asked_memory_bytes`, `granted_memory_bytes`, `reserved_memory_bytes` and `peak_memory_bytes`.
A queued request reports the size it would be granted now; admission freezes it.
`source` is the policy key, `request.memory_bytes`, or the history used, such as `history.measured_peak[runs=12]`.

Waiting requests are ordered by class priority, first project, owner turn and arrival.
See [admission order](#admission-order).
Owner-share-blocked requests cannot reserve capacity against other owners.
After `(maximum priority + 1) * aging_ms`, eligible requests reserve capacity
in enqueue order before normal owner turns. Must-fix retains precedence until
`max_wait_ms` (default 1,200,000 ms, or 20 minutes).
At that threshold, the oldest eligible waiter reserves the next capacity across
all classes, and backfill stops. Owner sharing and every resource gate still apply.
The threshold bounds priority overtaking; admission waits for existing leases,
older eligible waiters, and resource blockers to clear. Running work continues.
`starvation_reservation_in_seconds` counts down to that threshold for each queued
request and is null outside the queue. Zero means the wait threshold has been reached.
Owner-share-blocked or capacity-infeasible requests cannot reserve against other owners.

The following projection was captured from `ix-build status` on ix-build
0.2.0, which exited 0. Owner and request identifiers are anonymized:

```json
{
  "owner": "user@host-a:work",
  "request_id": "store-a:r1181",
  "lifecycle_state": "succeeded",
  "queued_seconds": 5.678,
  "current_blocked_reasons": [],
  "historical_blocked_reasons": [{
    "reason": "memory_budget",
    "value": 60000000000.0,
    "limit": 51539607552.0,
    "seconds": 5.519
  }]
}
```

Count active requests per owner, excluding terminal history:

```sh
ix-build status | jq '[.requests[] | select(.lifecycle_state == "queued" or .lifecycle_state == "admitted" or .lifecycle_state == "running")] | group_by(.owner) | map({owner: .[0].owner, count: length})'
```

The captured snapshot returned `[{"owner":"user@host-a:work","count":1}]`.
Print the current queue, with reason names joined safely:

```sh
ix-build status | jq -r '.requests[] | select(.lifecycle_state == "queued") | [.owner, .request_id, .lifecycle_state, .queued_seconds, ([.current_blocked_reasons[].reason] | join(","))] | @tsv'
```

The captured snapshot had one running request and no queued requests, so the
queue command printed no rows. The columns are owner, request id, lifecycle
state, queued seconds, and comma-separated reason names. Preserve the status
command's exit code and inspect `source_error` before interpreting an empty
selection as an empty queue.

## Queue coordination

One short-lived scheduler owns `scheduler.lock` until the queue empties.
It batches admission every 250 ms and recovery every two seconds. Each worker
has a durable launch claim written before process creation and a lifetime lock.
The scheduler admits registered workers whose lifetime locks are held.
Queued workers and callers read notices, with an authoritative snapshot check
at least every two seconds. Notices and snapshots are reconstructible caches.
Status reads an atomic state/metrics snapshot without acquiring the write lock.

`ix-build wait REQUEST-ID` attaches to an accepted request. Running requests retain their workers.

Host-side recovery checks foreign namespace inits through readable `NSpid` fields and namespace links.
Host tasks with protected namespace links do not make this census incomplete.
An unreadable possible init preserves the lease; a provably extinct namespace produces a terminal `IB_SUPERVISION_LOST` event.

`ix-build recover --dry-run` previews foreign leases without modifying the store or generating policy or failure logs.
`recover --dry-run --release <request-id> --reason "owner confirmed ended sandbox"` previews an explicit operator release.
Omit `--dry-run` to apply that release after authorization.
Observed live worker, watchdog or command evidence refuses release, including after the hold deadline.
Release requires an expired hold or a provably dead owner worker.
The `operator_release` event records the operator UID, reason, prior stop and `IB_SUPERVISION_LOST`; release sends no signals.
During an install, keep queued callers, running commands and their callers
alive. Publication preserves their store and lock inodes. The installer
refuses a store it cannot read before replacement.

Nested Cargo uses the outer lease's `IX_BUILD_REAL_CARGO`, or PATH discovery,
without reading policy or state. A failed nested executable returns its own
status to the command. The outer runner owns outcome recording and cleanup.
Linux memory sampling rechecks a disappearing child's procfs state; zombies
contribute zero. Unreadable live processes use the [memory fallbacks](#command-tree-memory-fallbacks).

## Fields

Every policy field has a serde default; unknown fields are rejected. A small
policy can set only `host`, `capacity_units`, and `maximum_units`. `lease_accounted`
requires positive `memory_budget_bytes`, `memory_reserve_per_job_bytes` and
`memory_limit_per_job_bytes`. It reserves each request's resolved parallelism
times the reservation estimate; the separate hard limit controls enforcement.
non-Cargo commands use requested units. `memory_per_unit_bytes` and
`memory_reserve_bytes` are required only in `live_available` mode.
Relative filesystem paths resolve from the policy file's directory.
On first use, ix-build measures the host and writes a conservative policy.
Use `ix-build policy show` to print effective values with a `provenance` map.
Each provenance entry names its supplying key and source: `configured` for
values present in the file, or `default` for omitted settings.
Class reservations and limits include inherited per-job values. The automatic
`max_request_memory` ceiling is printed as its resolved budget fraction.
Generated defaults become configured values once written into the file.

`ix-build policy init` writes all defaults visibly into a new durable file.
An existing file is validated and preserved byte for byte, including operator
edits. Initialization has no overwrite flag.

Generated policies and the policy example reserve 1,250,000,000 bytes per job
for `block` and `must-fix`, and 750,000,000 bytes per job for `point`.
A four-job lease therefore reserves 5 GB, 5 GB, or 3 GB respectively.
Other classes use the 3 GB per-job fallback. The default hard limit is 8 GB per job.
Generated policies reduce per-job limits and reservations when half the build budget is smaller.
Generated Cargo jobs fit those hard limits within the default request ceiling.
New policies reserve one quarter of measured RAM, rounded down, and assign the remainder to `memory_budget_bytes`.
Capacity equals detected logical cores; maximum load is twice that count.
Host owners can override generated values in `policy.json` or with `policy set`.

Edit the policy JSON directly to change admission. Each admission pass reads
and validates the file again; queued requests use the new budget and class
values without restarting workers. Running leases keep their granted reservations
and hard limits. Invalid policy stops admission until corrected.
For an atomic write with a backup and before/after output, use:

```sh
ix-build policy set memory_budget_bytes 16000000000
ix-build policy set memory_reserve_per_job_by_class '{"block":1250000000,"must-fix":1250000000,"point":750000000}'
ix-build policy set memory_per_job_by_class '{"block":8000000000,"must-fix":8000000000,"point":8000000000}'
```

Each command validates the whole policy, writes a temporary file, and renames
it over the policy. A rejected value leaves the file unchanged.

All memory settings accept live JSON edits and `policy set`: admission mode,
budget, host reserve, per-unit charge, per-job reservation and limit, both
class override maps, class caps, explicit-request ceiling, and missing-cgroup action.
Fallbacks apply only when an override is absent; no separate byte ceiling is
hard-coded in admission or memory enforcement. Existing running grants stay fixed.

Measured defaults rank eligible writable local disks NVMe, SSD, HDD, using
device metadata and a small file-creation probe rather than throughput tests.
Ties prefer HOME; a secondary disk needs100GB available. Known network,
temporary, removable and read-only mounts are excluded. HOME is the fallback
when mount metadata is unavailable; on macOS an actual HOME write probe handles
APFS Data firmlinks beneath the sealed root mount. The selected base holds
`targets/` and is also `disk_path`, so admission measures the build filesystem.
Existing policies are not regenerated during installation.

Jobs use a short per-owner `TMPDIR` under `disk_path`, outside Git worktrees.
Paths use `/tmp` when the build disk path is inside Git or too long for sockets.
The default path is under 70 bytes. Policy `tmpdir` overrides it; relative paths resolve from command cwd.
Temporary directories must be private and cannot be symlinks. Caller targets remain authoritative.
Use `ix-build run --class point -- env TMPDIR=/tmp cargo test -j 4 -- --test-threads=4` for a per-command override.

`make install-tools ROLLOUT_OWNER=<owner>` builds and copies the ix-build executable only when it
changes, generates a measured policy on first install, installs the `cargo`
shim, and writes `~/.local/share/dev-tools/installed.json`. It places the shim
directory before `~/.local/bin` in `.profile`, `.bashrc`, and `.zshrc`.
`check-install` reads the live store header with its own reader and fails when the store requires a newer reader.
It lists differing running executable images by PID, version, and hash.
On macOS, pre-install processes have unverifiable images and explicitly unavailable versions.
State selection honors `--state` and `IX_BUILD_STATE`.

`ix-build check-install` compares the checked-in
[`tool-versions.json`](tool-versions.json) pins with each executable. Entries
with `version` run `--version` and require the reported SemVer to meet the
minimum pin. Newer versions pass; prereleases follow SemVer ordering and build
metadata is ignored. Entries without `version` require executable presence and
are never invoked. It prints one `ok` or `mismatch` line per tool and exits 1
when a tool is missing, version output is unavailable, or its version is older.
It also prints `~/.ix/ix-build/install.json` provenance and fails on an
installed binary hash mismatch. The record contains `schema_version: u32`,
`owner: string`, `source_commit: string` (full Git SHA), `artifact_sha256: string`,
`installed_at_ms: u64` (UTC Unix milliseconds), and
`transfers: [{from: string, to: string, at_ms: u64}]`. An exclusive install lock
rejects concurrent writers; only the recorded owner may install. An explicit
`install-tools --owner <new> --transfer-from <old>` records ownership transfer.
Git builds embed HEAD and working-tree status. Verified clean source archives
require `IX_BUILD_COMMIT=<full-sha> IX_BUILD_DIRTY=false`.

| Field | Meaning |
|---|---|
| `host` | Stable host label for requests and samples. |
| `capacity_units` | Currently enabled units; zero pauses admission. |
| `maximum_units` | Largest feasible request; temporary shrink preserves queue age. |
| `max_queued_per_owner` | Positive queue cap override; absent/null uses ceil(maximum_units/4), minimum one. Running and terminal records are excluded. |
| `owner_running_share` | Positive concurrent-unit share while another owner waits; absent/null uses ceil(capacity_units/active_owners). |
| `tmpdir` | Temporary directory override; relative paths resolve from command cwd. Absent/null uses a short per-owner directory outside Git. |
| `max_request_memory` | Upper bound for automatic and explicit hard caps. |
| `memory_expected_peak_percent` | Expected peak percentage of each hard cap in live admission; 1–100, default 50. |
| `memory_cap_overcommit_percent` | Maximum summed caps relative to the effective build budget in live admission; 100–200, default 100. |
| `memory_per_unit_bytes` | RAM budget charged per requested unit in `live_available` mode; optional in `lease_accounted` mode. |
| `memory_reserve_bytes` | RAM retained outside builds by live admission and the aggregate slice ceiling; defaults to one quarter of RAM. |
| `memory_admission` | `lease_accounted` (default) checks reservations against `memory_budget_bytes`; `live_available` checks measured available RAM. |
| `memory_budget_bytes` | Total memory available to concurrent leases in `lease_accounted` mode. |
| `memory_reserve_per_job_bytes` | Admission reservation per effective worker; default 3 GB. |
| `memory_limit_per_job_bytes` | Enforced hard cap per effective worker; default 8 GB. |
| `memory_reserve_per_job_by_class` | Optional per-class admission reservation overrides. |
| `memory_per_job_by_class` | Optional per-class per-job hard limits, bounded by the total class cap when configured. |
| `memory_cap_by_class` | Optional maximum total lease size for each named class. |
| `on_missing_cgroup` | `rss_watchdog` (default) enforces a configured cap with process-group RSS when a systemd scope is unavailable; `refuse` fails the lease without running the command. |
| `disk_reserve_bytes` | Minimum free bytes for admission. |
| `disk_path` | Directory selecting the measured filesystem. |
| `maximum_load` | New admission requires load strictly below this value. |
| `aging_ms` | Positive aging step; a request reserves its turn after `(maximum priority + 1)` steps. |
| `first_project` | Ticket team key or repository name whose requests go first within their class; absent/null ranks no project first. |
| `memory_history_headroom_percent` | Percent added to the largest measured peak for the hard cap; 0–1000, default 50. |
| `memory_history_reserve_headroom_percent` | Percent added to the measured peak that admission reserves; 0–1000, default 50. |
| `memory_history_reserve_percentile` | Percentile of measured peaks reserved for admission, before headroom; 1–100, default 50. |
| `memory_history_spread_limit` | Reserve from the largest peak when it exceeds this multiple of the percentile peak; 1–1000, default 3. |
| `memory_history_peak_days` | Days a peak larger than every later one stays retained after the window has passed it; 0–365, default 7. |
| `memory_history_min_runs` | Measured runs a kind needs before history sizes it; default 3. A value above `memory_rss_window_requests` turns history sizing off. |
| `memory_history_min_bytes` | Smallest cap and reservation computed from history; default 2 GB. |
| `memory_history_kinds` | Kinds retained, counted once per job count; 1–4096, default 256. |
| `memory_kill_raise_percent` | Percent added to a killed run's cap for the next run of its kind; 1–1000, default 100. |
| `max_wait_ms` | Positive cross-class reservation threshold; default 1,200,000 milliseconds. |
| `hold_ms` | Positive output or CPU inactivity interval. At its deadline, new captured stdout or stderr, or CPU time of at least 1% of the interval (10 ms minimum) in the command process group, warns and extends the interval by this value; without either kind of progress the command is terminated. It does not cap total duration. |
| `termination_grace_ms` | SIGTERM grace before forced cleanup. |
| `sample_file` | Host-agent sample path, or null for local measurements. |
| `cargo_build_jobs` | Optional maximum Cargo jobs at one active leased unit. At spawn, divide by the total active leased units and clamp to at least one. |
| `rust_test_threads` | Optional `RUST_TEST_THREADS` value set for each leased command. |
| `cargo_incremental` | Optional incremental compilation setting; true sets `CARGO_INCREMENTAL=1`, false sets it to `0`. |
| `target_root` | Root for generated owner/worktree targets; relative paths resolve from the policy file. |
| `max_bytes` | Size limit for generated targets; caller-supplied targets are excluded. |
| `priority_classes` | Mapping of `must-fix`, `point`, `block`, `periodic`, `arch-test`, and `kani` to numeric priorities. The largest value sets the accepted priority limit. |
| `real_cargo` | Optional Cargo executable path used when this binary is invoked with `argv[0]` basename `cargo`. Relative paths resolve from the policy file. |

Explicit command-line `-j`/`--jobs` and `--test-threads` values, and explicit
`CARGO_BUILD_JOBS` and `RUST_TEST_THREADS` environment values, take precedence
over policy defaults. Values above the configured policy maximum are clamped;
the request report records the effective values and clamp flags. Pressure
scaling applies only when the caller leaves `CARGO_BUILD_JOBS` unset. Active
leased units include the command being started. The formula is
`max(1, floor(configured_cargo_build_jobs / active_leased_units))`; for example,
a policy value of 8 with 3 active units sets `CARGO_BUILD_JOBS=2`.
When the caller has not set `CARGO_TARGET_DIR` and target lifecycle is enabled,
each owner/worktree pair receives one generated directory under `target_root`.
Its name is `<owner-key>-<worktree-hash>`, using the first 16 hexadecimal digits
of SHA-256 over the canonical Git toplevel path, or canonical cwd outside Git.
Subdirectories and symlink aliases of a worktree reuse its target for warm builds.
Separate worktrees use separate targets even with the same owner.
After a target's final active lease, cleanup removes it when its size exceeds `max_bytes`.
A caller-supplied `CARGO_TARGET_DIR` takes precedence
and is never trimmed by per-lease cleanup; worktree hygiene owns cleanup of a
worktree's `target/`. Symlink entries are skipped and never followed. Reaching
the bounded walk's entry limit marks a generated target oversized and removes
the whole directory.
`run --class NAME` looks up `NAME` in `priority_classes`; omitting class records
class `periodic` and uses its configured priority, or zero when absent. Metrics
use a `class` label with `must-fix`, `point`, `block`, `periodic`, `arch-test`,
or `kani`.

`worktree-run --repository NAME --slot N --ticket T -- COMMAND` waits for the
exclusive state-file lock for that repository slot, then submits an arch-test
job as owner `arch-test:NAME:slot-N`, class `arch-test`, and one resource unit.
Different slot numbers run concurrently. The Kani replacement is
`run --class kani -- ...`.

Scheduler commands and the PATH shim read policy from `--config`, then
`IX_BUILD_CONFIG`, then `~/.ix/ix-build/policy.json`.
State resolves from `--state`, then `IX_BUILD_STATE`, then
`~/.ix/ix-build/state`; the state directory is created mode `0700`.
A `--state` or `IX_BUILD_STATE` path under the system temporary directory is
refused, because temporary cleaners delete files that are read often and
written rarely.
Lane `IX_HOME` does not select host state or policy; generated targets default
to `~/.ix/ix-build/targets`.
Installation keeps a regular policy file at `~/.ix/ix-build/policy.json`,
preserving operator edits and creating measured defaults only when no policy
exists. Policy paths and disk/target directories
are configuration metadata rather than the random store identity.

Writable and read-only lanes of the same user share this physical queue.
The state directory must be owned by the effective user, mode `0700`, and a
directory rather than a symlink. Unsafe directories
cause an error; commands never bypass admission after a path failure.
An existing policy is read without opening it for write. If absent,
generated policy is published atomically once.
An unwritable target root uses `<store>/targets`; explicit `CARGO_TARGET_DIR`
remains authoritative. `status` includes `state_path`. `policy show` prints
effective state and policy paths to stderr, keeping stdout as policy JSON.
The persisted state file is `<state-directory>/state.json`.
The shim reads
`IX_BUILD_CLASS`, `IX_BUILD_OWNER`, and `IX_BUILD_TICKET`, defaulting
to `point`, `cargo-shim`, and `MANUAL`. A leased command receives
`IX_BUILD_LEASE=1`; when a shim invocation sees that marker, it execs
`real_cargo` directly to avoid queue recursion. This happens before state
resolution or policy initialization. Without an installed policy, the nested
shim discovers real Cargo on PATH, skipping itself.

In `lease_accounted` mode, admission requires the sum of active leases plus
the new request to be at most `memory_budget_bytes`; requests larger than the
whole budget fail at enqueue. The systemd `MemoryMax` and RSS fallback cap equal
the computed lease size. A zero live `memory_available_bytes` value does not
block the request. Linux starts capped commands as
`systemd-run --user --scope --quiet -p MemoryMax=<cap>
-p MemorySwapMax=0 -- <command>`. On macOS, where systemd-run is unavailable,
the watchdog samples process-group RSS and kills a group that exceeds its cap.
Cap-triggered termination is counted as `rss_cap`.
The request report records whether the selected enforcement was `systemd_scope`,
`rss_watchdog`, or `refused`.

Resource observations use available RAM, available filesystem bytes, and one-minute load.
An external sample includes exactly these fields:

```json
{
  "host": "your-build-host",
  "observed_at_ms": 1795120000000,
  "memory_available_bytes": 4294967296,
  "disk_available_bytes": 85899345920,
  "load_one": 1.0
}
```

The host must match the policy; stale or future samples block admission.

Status reports measured `memory_available_bytes` in both admission modes.

### Command-tree memory fallbacks

Linux measures each live process with `smaps_rollup/Pss_Anon`. If that value is
unreadable or missing, it uses `status/RssAnon`; older kernels without that field
use `status/VmRSS`. Anonymous RSS counts shared anonymous pages in full, and
VmRSS also includes resident file mappings, so these fallbacks are conservative.
`lease_record.latest_memory_sample` retains the latest readable sample alongside
the peak in `memory_sample`. Contributors name their individual metric (`pss_anon`,
`rss_anon`, or `rss`). The startup
probe uses the same fallback reader. Zombies and processes proven gone are skipped.

Readable members continue enforcing the cap even if another member is unavailable.
Only polls with no measurable live member count toward
`memory_sample_failure_limit` (positive integer, default 8). A successful sample,
including a measured zero, resets the counter. At the default 250 ms poll interval,
eight consecutive unavailable polls cause supervision loss. Diagnostics identify
the PID, attempted procfs paths, OS errno for failed reads, and missing or malformed
fields.

Local sampling reads RAM counters without enumerating host processes.
Lease-accounted admission uses reservations and the configured budget;
low available RAM does not add a memory-pressure admission gate.
Missing measurements remain unavailable.

## Read-only sampler

`sample` reads a separate strict JSON configuration and writes Prometheus text to the
required output path. It does not open scheduler state or inspect admission/build lock
paths. Source adapters may read process metadata, `/proc/<pid>/fdinfo`, and the
declared controller registry; target-directory measurements enumerate only the
explicitly configured directories. The sampler has no timer of its own; a host timer
invokes it at the desired interval.

The sampler configuration uses `schema_version`, `host`, optional `capacity_units`,
one typed `busy_source`, and optional `target_dirs`. Target entries have `repo` and
absolute `path` fields. Select the adapter by source behavior, independently of the host label:

- `macos_lockf_children`: configured lock paths whose lockf process has a child.
- `wrapper_fdinfo`: configured Bash wrapper lanes with a FLOCK WRITE record.
- `controller_wrappers_and_arch_locks`: controller jobs and configured wrapper locks, deduplicated by process group.
- `cargo_process_trees`: top-level Cargo build, test, or check process trees.

```json
{
  "schema_version": 1,
  "host": "host-a",
  "capacity_units": 2,
  "busy_source": {
    "kind": "wrapper_fdinfo",
    "proc_root": "/proc",
    "owner_uid": 1000,
    "wrapper_path": "/home/build/bin/build-wrapper.sh",
    "lane_paths": ["/tmp/build-lane-1.lock", "/tmp/build-lane-2.lock"]
  },
  "target_dirs": [{"repo": "example", "path": "/home/build/example/target"}]
}
```

Configure every lane explicitly; paths must be absolute and distinct. The wrapper
adapter filters by `owner_uid` and the configured Bash script before reading fdinfo.
Only a configured lane with a `FLOCK WRITE` record counts as busy.
The controller adapter takes `registry_path`, `arch_lock_prefix`,
`arch_wrapper_path`, and `wrapper_sources` containing wrapper paths and lane lists.
The arch prefix identifies repository lane paths. Configure it to match the wrapper's
lock naming convention. Process groups observed through multiple sources count once.
Set `capacity_units` only when the configured sources establish a total slot count.

The sampler emits `ix_build_units_used` when its busy source can be read and emits
`ix_build_units_capacity` when `capacity_units` is configured. Queue depth and build/test outcome
series are omitted because these sources cannot truthfully count them. Each explicitly
configured target directory produces `ix_build_target_dir_bytes{host,repo}`. If a
source cannot be read, its affected metric is omitted; `ix_build_probe_unavailable`
identifies the bounded probe name and a bounded diagnostic is written to stderr. The
sampler writes metrics from successful sources and returns success after the output
write; invalid configuration or output-write failures return an error. Process,
fdinfo, and target-directory enumeration have hard bounds;
reaching a bound makes the affected measurement unavailable.

## Transition events

`status` and ordinary `recover` emit a versioned JSON snapshot.
Recovery previews and explicit releases emit a `dry_run` flag and per-request `decisions` with actions and liveness evidence.
Each transition has stable store/event/request IDs, host, owner, ticket,
UTC time, resulting state, priority, units, capacity/free units, wait/hold durations, and reason.
Consumers deduplicate by event ID and retain their own history before pruning.
`pruned_events` counts removed transitions; `next_event_sequence` exposes missing history.
Durations within one boot use a monotonic clock; UTC timestamps support cross-source
correlation. Queue-wait histograms across a reboot add the pre-reboot age captured at
recovery to the monotonic wait after recovery.

Requests move from `queued` to `running`, then `succeeded`, `failed`, `timed_out`, or `cancelled`.
A queued request can become `cancelled` without running.
After supervisor loss, the authenticated watchdog continues timeout and cancellation enforcement.
The request remains suspect and occupied until command exit is verified.
Release requires a kernel process-group absence result, including after a supervisor crash.
An incomplete or empty process enumeration preserves occupancy until that independent check succeeds.
No new grant exceeds configured capacity; reduced capacity can report existing overcommit.

## Examples

List stable error codes independently from a host policy:

```sh
ix-build error-codes
ix-build error-codes state
```

Read a selected host:

```sh
ix-build --state ~/build-queue --config /path/to/host-policy.json status
```

## Errors

The CLI returns 2 for invalid input, unavailable state, or policy errors.
Diagnostics begin with a stable code:

| Code | Meaning |
|---|---|
| `configuration` | Invalid host policy or a missing required CLI option. |
| `io` | Filesystem, process, or operating-system operation failed. |
| `state` | Invalid, unsupported, oversized, or unsafe persisted state. |
| `request` | Unknown request or invalid requested resource bounds. |

A running command's nonzero result is preserved as its own outcome.

## Store recovery

`ix-build reset` recovers a store that admission cannot use, for example after
`IB_STATE_UNAVAILABLE` or `IB_STORE_VERSION`. It does not read the store, so it
works on a corrupt, partial or other-schema store. It refuses and lists the pids
while any `ix-build` process that may use that store is alive, including one whose
store cannot be determined. Otherwise it moves the queue members of the state
directory to `archive/<UTC YYYYmmddTHHMMSSZ>/` next to it, which is on the same
filesystem, so the move is a rename. The lock files, `host-namespace.json`,
`policy-ledger.json` and `policy-backup-*` stay in place. It prints
`{"archive": ..., "store": ...}`; `archive` is null when there was no queue.
Queued and running requests in the archived queue are not carried over. Reset
refuses a directory that is not an ix-build store, a store with an unfinished
`install-transaction.json`, and a store whose locks are held. `install-tools`
never runs it.

A missing, corrupt or gapped metrics ledger never refuses admission. The ledger
is rebaselined at the current event and the loss is counted in
`ix_build_telemetry_dropped_total{cause="ledger_rebaselined"}`.

`status.store` reports `path`, `available`, `state_file_present`, `other_files`
and `problem`. The exporter publishes `ix_build_store_available` and
`ix_build_admission_refusals_total{code}`.

## Prometheus metrics

`metrics` writes Prometheus text to standard output. `metrics --output PATH` publishes a complete textfile document atomically.
Collection reads atomic state snapshots without taking the scheduler write lock. A collector timeout or unavailable store preserves previous textfile samples and sets the export-error gauge.

`install-tools` discovers the running node_exporter's textfile directory and installs metric refresh and daily prune schedules.
`prune --exported-only` removes terminal requests covered by the last successful export checkpoint, preserving cumulative counters.

See [metric semantics](monitoring/metrics.md) for the family inventory, label bounds and duration clocks.
See [scrape build telemetry](monitoring/README.md) for host installation and monitoring configuration.

## Kache wrapper policy

Kache is selected per admitted request when its executable is present and answers `--version` successfully with a kache version.
The version subprocess has a 500 ms response deadline and a four KiB output limit. It starts outside the command-start transaction lock.
The health check does not compile, restart a daemon, or edit a kache or Cargo configuration file.

`cache.enabled` defaults to true. Set it to false to disable the wrapper on that host.
`cache.executable` optionally selects a binary relative to the policy file; otherwise discovery uses the configured telemetry executable or PATH.
A policy executable takes precedence over PATH for both wrapper selection and telemetry.
The executable is passed as an absolute `RUSTC_WRAPPER` value to the admitted command.
Disabled, missing, unhealthy, or changed-policy selections set an empty value, which also disables an inherited Cargo-config wrapper.
A skipped cache never refuses the command.

`cache.mode` defaults to local permission. Shared mode permits the already configured remote while retaining local fallback.
Local mode preserves the caller's existing KACHE_LOCAL_ONLY=true or1 value without replacing it.
They do not provision a remote endpoint. Existing jobs, test threads, memory leases, and target-directory limits remain unchanged.
The lease record stores `cache_wrapper` and `cache_wrapper_status` beside duration and memory evidence.
Old records default to an unrecorded decision. Cache observations remain host-level; activity sessions cannot be joined reliably to individual lease IDs.

## Automatic main cache publication

`cache.publish` selects post-build publication. Its default, `never`, keeps the
configured remote read-only. Set `cache.mode` to `shared` and `cache.publish` to
`auto_main` to publish eligible requests to an existing filesystem remote.

Add this cache object to the existing host policy. The publisher host name must
match that policy's `host` field.

```json
{
  "cache": {
    "mode": "shared",
    "publish": "auto_main",
    "publish_config": "kache-publish.toml",
    "main_ref": "refs/remotes/origin/main",
    "publisher_hosts": ["main-builder"],
    "push_timeout_secs": 60
  }
}
```

`publish_config` names a kache profile, relative to the host policy file.
The profile must use a filesystem remote with an absolute path. Provision and
mount that shared directory before enabling publication. A profile can contain:

```toml
[cache]
local_store = "/var/cache/kache-reader"
local_only = false

[cache.remote]
type = "filesystem"
path = "/mnt/shared/kache"
prefix = "linux"
```

Replace the paths with existing locations accessible to the build account.
Kache retains control of artifact keys, compression, storage format and backend I/O.

### Policy fields

`cache.publish` accepts `never` and `auto_main`. Shared mode alone enables reads.
`cache.main_ref` defaults to `refs/remotes/origin/main`; it must name an exact,
existing Git ref. Revision expressions such as `refs/remotes/origin/main~1` are
invalid. IX-build checks local Git evidence without fetching. Refresh the tracking
ref through the repository's normal fetch process.

`cache.publisher_hosts` defaults to an empty list, allowing every opted-in host.
A nonempty list permits publication only from matching configured host names.
`cache.push_timeout_secs` defaults to 60 and accepts values from 1 through 3600.
`cache.enabled=false` disables the wrapper and publication.

Explicit `KACHE_LOCAL_ONLY=1` or `true` keeps requests local. Explicit
`KACHE_REMOTE_READONLY=1` or `true` prevents publication. Explicit
`CARGO_INCREMENTAL=1` also prevents publication, including when a host policy
selects another effective incremental setting. Shared mode defaults incremental
to 0 when both caller and policy omit it.

### Source checks and timing

At submission, IX-build captures the repository root, HEAD, main ref, effective
Cargo manifest, governing workspace manifest and tracked-file metadata.
Both manifests must belong to the verified repository. A clean detached checkout
at the exact configured main commit is eligible. A branch name alone grants no
permission. Dirty tracked or untracked files prevent publication.

The captured identity and caller restrictions survive queueing and recovery.
IX-build repeats source checks before execution and after successful completion.
Missing or changed evidence skips publication. Shell commands, Cargo aliases and
ambiguous directory or config overrides remain read-only.

Eligible requests collect artifacts in a private store and runtime. Their compiler
daemon remains remote-readonly. After Cargo succeeds and source checks pass,
IX-build runs `kache sync --push` from a directory outside every Cargo manifest
ancestor. This includes captured compiled dependencies and workspace crates.
Concurrent readers retain separate cache runtimes. Failed, cancelled and
source-changed requests publish nothing.

Only artifacts captured by that request are candidates. An already-fresh Cargo
target can produce no new cache entries. Successful sync means completion; it
does not prove a nonzero upload. A failed partial push can leave valid main objects.

Source checks cover tracked metadata and Git's tracked/untracked status.
Ignored inputs, external dependencies and ambient compiler configuration need
normal build discipline. These checks establish local source eligibility;
kache's compiler keys determine artifact reuse.

### Outcomes and cleanup

Status reports `cache_publication` independently of the build exit code.
Its `status` is `pending`, `skipped`, `published` or `failed`; `reason` identifies
the decision. Source checks share a two-second work deadline. After probe-group
termination, descendant reaping has a one-second cleanup budget. Probe guardians
also clean up when the supervising parent exits or the lease is cancelled.
Probe output, managed profiles and optional helper plans have a one-MiB limit.
Larger accepted commands run directly with a `plan_too_large` skipped outcome.
Pushes use the smaller of the configured timeout
and remaining lease budget, with time reserved for cleanup.

Missing wrappers, invalid profiles and optional publication failures preserve the
underlying Cargo result. Clock failures skip optional publication. Ordinary
memory, cancellation and hold supervision still apply to the whole request.

Terminal cleanup stops the request's own daemon before removing its store.
Empty request endpoints are removed on early exits. Unconfirmed daemon shutdown
retains the store for later cleanup and reports `cleanup=pending` in stderr.

## Cache and target cleanup

Kache owns its content-addressed store and store garbage collection. IX-build does not delete cache entries or invoke kache clean.
The build-lane owner and minder own idle target cleanup after checking processes and active leases.
Point ix-build target limits at owner target directories, never the kache store.
Use kache's target cleanup only on idle targets; avoid simultaneous target cleanup by two owners.
Store garbage collection and target deletion reclaim different references to cloned files, so their reported byte totals must not be added as physical disk savings.

## Build provenance

`--version` includes the commit and dirty state captured at compilation. `ix_build_info` carries the same commit and dirty labels.
The build reads Git metadata or accepts `IX_BUILD_COMMIT` and `IX_BUILD_DIRTY` from the build environment.
Use a full commit SHA and true/false dirty value for release builds. Unavailable or invalid commit provenance becomes unknown and dirty=true.
The installed executable performs no Git call for provenance. Version-skew detection compares compiled commit, dirty state, and package version.

## Memory pressure and measured reservations

Admission checks live available RAM in both memory modes. The default
`memory_available_floor_bytes` is 8000000000 (8 GB). A sample below that
floor queues the request with `memory_available_floor`.

On Linux, `/proc/pressure/memory` supplies memory PSI stall percentages.
A request queues when `full avg60` exceeds
`memory_pressure_full_avg60_max` (default 20), or `some avg10` exceeds
`memory_pressure_some_avg10_max` (default 20). Their blocking reasons are
`psi_memory_full` and `psi_memory_some`.

Swap occupancy comes from `/proc/meminfo`; `swap_used_fraction_max` defaults
to 0.5. Occupancy above this threshold blocks with `swap_used_fraction` only
when available RAM is also below `memory_available_floor_bytes`. A host
without swap reports zero occupancy. Setting the occupancy threshold to 1
disables that combined gate; the independent RAM floor still applies.

Paging activity comes from the increase in `/proc/vmstat` counters `pswpin`
and `pswpout`. Their combined rate is measured in kernel pages per second.
`swap_io_rate_max` defaults to 1024 pages/second and accepts finite,
nonnegative values. `swap_io_window_ms` defaults to 10000 ms and accepts
1000 through 60000 ms. Completed, consecutive windows supply the rate;
equality passes each rate, occupancy, and PSI threshold. Active paging
above the rate limit blocks with `swap_io_rate`, regardless of occupancy.

The scheduler retains one window and its last completed rate in
`swap-io.json` under the shared state directory. Status reads this history
without writing it. Boot changes, counter decreases, and clock rollback
restart measurement. Window edits preserve the counters and start time.
A delayed sample computes the rate over the elapsed interval, including gaps
longer than the configured window.
High occupancy waits with `swap_io_warming_up` until the first window
completes. PSI and the available-memory floor continue to apply during
measurement. Queued requests retain their identity and expose active
signals in `current_blocked_reasons`, with observed values and limits.

Quiet high occupancy appears in `status.memory_pressure_warnings` as
`swap_occupied_quiet`, with occupancy as `value` and its threshold as `limit`.
Warnings never enter `current_blocked_reasons`, `historical_blocked_reasons` or accumulate blocked-time metrics.
If the paging interface is absent, high occupancy instead warns with
`swap_activity_unavailable`; the combined occupancy/RAM gate still applies.

Missing kernel PSI files skip those gates, including on macOS.
`status.memory_pressure_status` explains whether PSI was observed or skipped.
Malformed present telemetry blocks admission. External `sample_file` producers
can supply a `memory_pressure` object with `full_avg60`, `some_avg10`,
`swap_used_fraction`, and `swap_io_rate`. An externally supplied rate is
authoritative and must be finite and nonnegative. Missing readings are
supplemented from local kernel interfaces. `swap_io_window_pending` identifies
an incomplete local window. An absent interface skips its gate.

Each completed request contributes its observed peak command-tree RSS divided
by its granted jobs, rounded upward. Admission uses the nearest-rank p95
of recent per-job observations for the request's class, bounded below by
its configured reservation. `memory_rss_window_requests` defaults to 20
and accepts 1 through 1000. History survives request pruning and restarts.
PSI, swap activity and occupancy thresholds, both measurement windows, and the available-memory floor are
reread from policy for each admission decision. `policy show` lists their
values and default/configured provenance. Override each key in
`~/.ix/ix-build/policy.json`, or with `policy set`. Existing values are
preserved; new keys use defaults when omitted.
`status.memory_reserve_per_job_effective`
shows the resulting class reservations. Learning changes admission reservations;
per-job hard limits keep their configured values.

## Sizes from measured history

A request without `--memory` is sized from finished runs of its kind.
A kind is the priority class, the repository, and the command shape.
`env`, `timeout` and `nice` prefixes are skipped.

- A Cargo shape is the subcommand and its selection flags: `--workspace`, `-p`, `--exclude`, `--all-targets`, `--lib`, `--bins`, `--bin`, `--tests`, `--test`, `--examples`, `--example`, `--benches`, `--bench` and `--doc`. Their order is ignored. `cargo test -p parser --lib` has the shape `test+lib+p:parser`.
- Any other shape is the program name, such as `exec:bash`. All scripts started through one shell share a kind.

| Case | Hard cap | Reservation |
|---|---|---|
| At least `memory_history_min_runs` runs | Largest peak plus `memory_history_headroom_percent` | `memory_history_reserve_percentile` peak plus `memory_history_reserve_headroom_percent` |
| The largest retained peak exceeds `memory_history_spread_limit` times the percentile peak | Largest peak plus headroom | Largest peak plus headroom |
| A run was killed by its own cap | At least that cap plus `memory_kill_raise_percent`, up to the maximum size | The whole cap, until a later run finishes at the raised size |
| As above, with too few runs | Also at least the policy default | As above |
| Too few runs, none killed | Policy default for the class | Policy default |
| The policy default exceeds `max_request_memory` or the class cap | The smaller of those limits | Policy default, at most the hard cap |
| `--memory` given | The named size; refused above a maximum | The named size |

A kill by the run's own cap is recorded as a peak equal to that cap, because the run needed at least that much.
The kind's next size is therefore above the killed cap: twice it with the default raise of 100 percent.
Another kill at the raised cap raises the size again, until it reaches the maximum.
Small runs do not end the raise. It ends when the killed peak leaves history, by the same rules as any other peak.

If the raised size exceeds the maximum, a Cargo command also gets fewer jobs.
The job count returns, and the reservation follows the percentile and the spread limit again, once a run that started after the kill finishes at the raised size.
A run that started before the kill, or that named a smaller size, does not count.

History covers the last `memory_rss_window_requests` runs of the kind.
A larger peak that has left this window still sets the cap for `memory_history_peak_days`.
Cancelled, timed-out and otherwise stopped runs are not recorded, because their peaks are incomplete.

A kill counts against the run's own cap only when the measured peak is within 1% of that cap or above it.
Kills by a nested scope, by the limit all leases share, or without that evidence change neither the cap nor the reservation.
The final result names the cause in `killed_by`.

Peaks from runs with fewer jobs scale with the job count.
Until `memory_history_min_runs` runs finished with at least the requested jobs, the larger of the scaled and direct values applies.
A Cargo command whose measured size does not fit below the maximum gets fewer jobs, down to one.
It keeps its job count when enough runs already finished below the maximum with those jobs.

A derived size never exceeds `max_request_memory`, the class cap or, in `lease_accounted` mode, `memory_budget_bytes`.

In `live_available` mode a measured request is charged its reservation as expected growth.
The `memory_per_unit_bytes` estimate applies only to requests without history.
A request with a named size is charged `memory_expected_peak_percent` of that size instead.
With a low percentage, a small named size can therefore be admitted sooner than a measured one, because admission counts less memory than the run is likely to use.

History is part of the admission store and survives request pruning, restarts and `ix-build` upgrades.

### Hosts with mixed versions

An `ix-build` process refuses a policy file with a key it does not know.
`policy set` writes only the named key and the keys already in the file, so changing an older key is safe while older processes still run.
Set a `memory_history_*` key, `memory_kill_raise_percent` or `first_project` only after every running process on the host has the version that added it.
Remove those keys before going back to an older binary.
An older scheduler that is still running keeps refusing defaults above the maximum until it exits.

## Admission order

Waiting requests are ordered as follows:

1. Requests that waited `max_wait_ms`, oldest first.
2. `must-fix` requests, first project ahead of others.
3. Requests that waited `(maximum priority + 1) * aging_ms`, oldest first.
4. All others by `priority_classes` value, then `first_project`, then least recently granted owner, then arrival.

`first_project` matches the team key of the ticket (`ABC` in `ABC-123`) or the repository name, ignoring case.
Class order is strict until the aging reservation is due.

## Aggregate build memory confinement

Linux leases use a common user systemd slice for their durable state store.
The slice ceiling is the smaller of `memory_budget_bytes` and measured RAM minus
`memory_reserve_bytes`. An absent budget uses RAM minus the reserve.
Each lease's scope retains its
own `MemoryMax` and `MemorySwapMax=0`. Slice names include the store identity,
so an isolated state store cannot change a live store's ceiling.
The runner updates the slice budget before launching each scoped command.
`status` reports the slice name, budget, and enforcement status; each lease
records the slice limit applied when it started.

When user systemd scopes or the slice are unavailable, `on_missing_cgroup`
selects RSS watchdog enforcement or refusal. The lease's `memory_fallback_reason`
explains that the aggregate slice ceiling is unavailable. The watchdog retains
per-lease enforcement. On macOS it uses RSS; on Linux it uses anonymous PSS.

Already-started commands retain their allocations. Existing policies retain
their values, with the new keys defaulted.

### Live admission and build growth

Live admission reserves each running build's unused expected peak before admitting another build.
Expected peak is the hard cap multiplied by `memory_expected_peak_percent`, rounded up.
Unused headroom is expected peak minus the latest measured usage, clamped at zero.
Missing or failed measurements charge the entire expected peak.
Admission requires available RAM to cover that headroom, the candidate's expected peak,
and the larger of `memory_reserve_bytes` and `memory_available_floor_bytes`.
The existing per-unit reserve check also applies.

Summed running and candidate caps must fit the effective build budget multiplied by
`memory_cap_overcommit_percent`, rounded down. The cap-sum percentage defaults to 100;
expected peaks default to 50% of hard caps. This fallback allows concurrency before
builds grow; the independent cap-sum bound still covers every running build at its full cap.
An operator can raise the cap-sum percentage to permit growth beyond the build budget;
the enforced slice ceiling then provides the final aggregate limit.

The effective request ceiling also fits the cap-sum and growth gates on an idle host.
Automatic Cargo jobs shrink to fit that ceiling before admission.
Explicit total-memory requests above it are refused with requested and permitted bytes.
An impossible head is removed before selecting the next request.
Smaller requests can backfill behind memory-blocked heads in both admission modes.
Lease-accounted backfill continues through the aging reservation until `max_wait_ms`.
Live-available backfill stops at `(maximum priority + 1) * aging_ms`, or `max_wait_ms` when shorter.
Every backfill grant passes the same capacity, pressure, reserve, growth and cap-sum gates.

Queue reasons `memory_growth_headroom` and `memory_cap_sum` report required bytes as `value`
and available bytes or the cap-sum ceiling as `limit`. Equality passes.
An impossible request waiting behind another request reports `memory_request_invalid` with its refusal numbers.
For a growth blocker, the difference between `value` and `limit` is the additional available RAM needed.
For a cap-sum blocker, that difference is the running cap exposure that must finish before admission.
Reduce requested jobs or total memory to lower either requirement.
Pressure gates keep requests queued and report PSI or paging measurements while pressure persists.
Running builds keep their grants. Select `on_missing_cgroup=refuse` to require aggregate confinement;
with watchdog fallback, `memory_slice_status` and each affected lease explicitly report missing aggregate enforcement.

### Protecting other services

Host owners can add a systemd drop-in to a critical service to reserve memory
and reduce its preference for kernel OOM termination. For example:

```ini
[Service]
MemoryAccounting=yes
MemoryLow=256M
OOMScoreAdjust=-500
```

`MemoryLow` protects charged memory during cgroup reclaim, subject to ancestor
limits. `OOMScoreAdjust` changes the kernel's victim preference. Host owners
choose values for each service and apply the drop-in through their host
configuration. ix-build installs neither this snippet nor service changes.

Automatic Cargo jobs from `-j`/`--jobs`, `CARGO_BUILD_JOBS`, or policy defaults
are reduced to fit the effective per-request and class hard-cap ceilings.
The fitted count is frozen at grant and applied to Cargo arguments and its
worker environment, including nextest and test-thread limits. The caller sees
`jobs requested=N granted=M` with the effective ceiling when jobs are reduced.
A default that still exceeds the ceiling is capped at it, and `size_basis` reports `policy_default_capped`.
In `lease_accounted` mode its reservation is also at most `memory_budget_bytes`.
An explicit `--memory` remains a total reservation and cap independent of
per-job estimates. It is accepted in both admission modes. In
`live_available`, it is bounded by `max_request_memory`, class caps, aggregate
cap-sum, and measured available-memory growth headroom. In
`lease_accounted`, it is checked against the configured reservation budget.

Status includes `memory_admission`, `memory_budget_enforced`, and
`memory_budget_status`. In `live_available`, `memory_budget_bytes` and each
request's `memory_free_budget_bytes` are null: the reservation-sum budget is
not enforced. `memory_configured_budget_bytes` retains its configured value.
`memory_reserved_bytes` is the reservation sum;
`memory_hard_cap_sum_bytes` names the running hard-cap exposure separately.

`memory_current_usage_bytes` sums the latest valid watchdog observations,
which watchdogs collect at intervals. It is null if any running tree
has no valid observation. `memory_sampled_usage_bytes` gives the known partial
sum and `memory_unsampled_running` counts the missing trees. These fields
never substitute configured caps for unavailable measurements. Linux samples
use proportional anonymous memory where readable, with resident set size (RSS)
fallbacks; macOS uses RSS.

Status and metrics expose the effective request ceiling, cap-overcommit and
expected-peak percentages. The `ix_build_memory_admission_info` gauge and
memory policy gauges carry `memory_admission`. Reservation-budget used/total
gauges are emitted only in `lease_accounted`; the configured-budget gauge
and `ix_build_memory_budget_enforced` make the other mode explicit. Hard-cap,
measured-usage and unsampled-tree gauges mirror the status fields.

Live admission protects host memory with available-memory reserve and floor,
pressure stall information (PSI) and swap gates, unused expected-growth accounting, and a bounded hard-cap sum.
Expected peaks below 100% can permit growth beyond currently available memory;
overcommitted caps can also exceed the build budget. Aggregate kernel confinement protects the host
only when the reported slice is enforced; the RSS watchdog fallback enforces
individual caps and cannot promise aggregate confinement.

The same fitting applies to `env TMPDIR=/tmp cargo test -j 4 --
--test-threads=4`. The `env` prefix supports assignments, `-u`/`--unset`,
`-i`/`--ignore-environment`, and `--`. Frozen worker settings are applied after
caller assignments and unsets. For Cargo commands, unsupported prefix options
such as `env -S` are rejected explicitly. Arguments after a non-Cargo child are left to that
child's own parser.
