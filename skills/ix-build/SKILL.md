---
name: ix-build
description: Run Cargo builds and agent sessions through ix-build and its central build queue. Use before running cargo test, check, clippy, nextest or build, when a build is queued or slow, to move or cancel a queued job, or to read a build's outcome code.
---

# ix-build

Run builds with the installed `ix-build`. Do not write a wrapper, retry loop or
script around it.

## Run a command

```sh
ix-build run --ticket ABC-123 --class point -- cargo test -p package-name -j 4 -- --test-threads=4
```

- `--ticket`: always pass your ticket. Without it ix-build takes one from the
  branch name, else records `-` ("no ticket"). The `cargo` shim reads only
  `IX_BUILD_TICKET` and records `MANUAL` without it.
- `--class`: `must-fix`, `point`, `block` or `periodic` (the default, lowest).
  `IX_BUILD_CLASS` sets it for the shim.
- Leave `--memory` out. ix-build sizes a run from earlier runs of the same
  command.

The command line is the same as without the queue. The queue picks the host, the
output and exit code come back to you, and stderr shows `request=<id>
queue=<address>` and then `placed on <host>`. A queued run carries your commit
plus your uncommitted and untracked files to a separate checkout on that host.
Git-ignored files stay behind, and of your environment only `CARGO_*`, `RUST*`
and `IX_BUILD_*` settings go, without host paths.

## What stays on your host

By default `cargo test`, `check`, `clippy`, `nextest` and `kani` are queued (also
behind `env NAME=value`), and so is every `run --interactive` session. These run on
your own host while `IX_BUILD_QUEUE` is unset. Setting it, to any address, queues
every run and ignores this list:

- every other command (`cargo build`, `fmt`, `install`, `run`, `doc`, other
  programs). A plain `cargo build` stays local because it leaves its artifacts on
  the host that ran it
- `--fix`, `--no-run`, `--message-format`, `--timings`, `nextest archive` and
  other flags that write files for you
- `DATABASE_URL`, `INSTA_UPDATE`, `INSTA_FORCE_PASS`, `TRYBUILD`,
  `UPDATE_EXPECT` or `IX_BUILD_PASS_ENV` set
- a source that cannot travel: a commit not yet pushed, a directory outside Git,
  no `origin` remote, submodules, a manifest that refers outside the repository,
  or uncommitted changes that are too large or not UTF-8

Push your commit to let another host take the run. `CARGO_TARGET_DIR` applies
only to a run that stays in your directory. A queued run builds in the host's own
target directory and leaves no build output in your tree.

Credential variables are removed from every run. To pass one, name it:
`IX_BUILD_PASS_ENV=GITHUB_TOKEN ix-build run ... -- <command>`.

## Wait for the result

Run `ix-build run` once, in the background if your tool call can time out, and
wait for it to exit. Do not poll, and do not submit the same build again while it
waits. Interrupting `run` cancels the job, and a killed `run` is cancelled after
about 90 seconds.

## Look at and steer the queue

```sh
ix-build queue-status          # JSON: jobs (id, state, host, ticket, class) and hosts
ix-build queue-move <id>       # stop a running job and place it on another host
ix-build queue-cancel <id>     # cancel a queued or running job
```

`<id>` is the number in `request=<id> queue=...`. `queue-cancel` works on any
owner's job, so cancel only your own. A job that stays on its host cannot be
moved.

Runs that were not queued are in this host's own list: `ix-build status` (JSON),
`ix-build cancel <request-id>`, `ix-build wait <request-id>`. `ix-build submit`
always runs on this host and returns at once; pass `--notify-command` to hear
when it ends.

## Agent sessions

On a host with a queue token a session is queued by default; `IX_BUILD_QUEUE=off`
keeps it on your host, and `IX_BUILD_QUEUE=<address>` names another queue. A
connected host reaches the queue at `127.0.0.1:7420`.

```sh
ix-build run --interactive --ticket ABC-123 -- claude
ix-build run --interactive --here --ticket ABC-123 -- claude
```

The first is placed like a build and works in the placed host's checkout. What it
leaves there is saved as a patch, and the session output names the file and host.
`--here` keeps it in your directory on your host. Use `--here` for `claude
--continue` or anything else that resumes state held only on your host.

## Outcomes

`run` exits with the command's exit code, or 130 if the job was cancelled. A
refusal or abnormal end prints `ix-build: <CODE> ...` with the limit and the
measured value. `ix-build error-codes` lists the codes.

| Code | Meaning and action |
|---|---|
| `IB_COMMAND_EXIT` | Your command failed. Read its output. |
| `IB_RSS_CAP`, `IB_OOM_KILLED` | Memory cap. Run again: a next run on that host is sized higher. |
| `IB_HOLD_TIMEOUT` | No output or CPU progress for the hold time. Find the hang. |
| `IB_CANCELLED`, `IB_EXTERNAL_SIGNAL` | Cancelled or signalled. |
| `IB_SUPERVISION_LOST` | ix-build lost track of the run. Run it again. |
| `IB_REFUSED_*`, `IB_INVALID_REQUEST` | Not started. The message names the limit or input to change. |
| `IB_CARGO_HOME_NOT_WRITABLE` | Set `CARGO_HOME` to a writable directory for the run. |
| `IB_STATE_UNAVAILABLE`, `IB_STORE_VERSION`, `IB_POLICY_MODIFIED`, `IB_INVALID_TRANSITION`, `IB_TARGET_UNAVAILABLE`, `IB_REFUSED_CAP_UNAVAILABLE` | Host setup or store problem. Report it. |

## Queue trouble

If the queue does not accept a job, `run` says so and runs it on your host. If
the queue itself is broken (jobs stuck with free hosts, or `run` failing to reach
it), report it and prefix the run with `IX_BUILD_QUEUE=off`. Use that for queue
trouble only.

## Reference

In [agent-ix/ix-build](https://github.com/agent-ix/ix-build):

- [README: central queue](https://github.com/agent-ix/ix-build/blob/main/README.md#central-queue)
  and [credentials](https://github.com/agent-ix/ix-build/blob/main/README.md#credentials-in-the-build-environment)
- [README: install](https://github.com/agent-ix/ix-build/blob/main/README.md#install-all-host-admission-tools)
  and [store location and recovery](https://github.com/agent-ix/ix-build/blob/main/README.md#store-location-and-recovery)
- [reference](https://github.com/agent-ix/ix-build/blob/main/reference.md): host
  policy, status JSON, admission order, memory and telemetry
