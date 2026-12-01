# Sequential probe batches

`probe-batch` runs a manifest of one to 30 precompiled commands sequentially
inside one verified, live ix-build admission. Each entry launches a new process
in the outer admitted command's process group. The runner preserves the
manifest's argv, working directory, environment overrides, and order; it does
not submit nested requests or compile the probe commands.

Use the command as the admitted command under one `run` request:

```sh
ix-build run --class point --ticket SWM-649 -- ix-build probe-batch \
  --manifest probes.json \
  --output probe-results-2026-11-30
```

The output directory must not exist. The batch runner creates it with mode
`0700` and records the outer `IX_BUILD_REQUEST_ID`. Every child inherits the
outer ix-build environment unchanged. Manifest environment keys may add or
override ordinary variables, but keys beginning with `IX_BUILD_` are rejected
so probes cannot change their admission identity or supervision settings.

## Manifest

The manifest is UTF-8 JSON, at most 1 MiB, with this schema:

```json
{
  "schema_version": 1,
  "probes": [
    {
      "round": "round-1",
      "variant": "A",
      "argv": ["/absolute/path/to/prebuilt-probe", "--mode", "fast"],
      "cwd": "/path/to/working/directory",
      "env": {"PROBE_LABEL": "fast"}
    },
    {
      "round": "round-1",
      "variant": "B",
      "argv": ["/absolute/path/to/prebuilt-probe", "--mode", "safe"],
      "cwd": "/path/to/working/directory",
      "env": {"PROBE_LABEL": "safe"}
    }
  ]
}
```

`schema_version` must be `1`; `probes` must contain 1–30 entries. `round` and
`variant` must be nonempty strings. Each argv must contain an executable, each
cwd must already be a directory, and environment keys must be valid and must
not use the reserved `IX_BUILD_` prefix. Relative `cwd` paths are resolved from
the batch runner's current directory.

## Record contract

The runner creates `batch.json` and one stream pair per ordinal:

```text
batch.json
probe-001.stdout
probe-001.stderr
probe-002.stdout
probe-002.stderr
...
```

`batch.json` is atomically replaced after row transitions and has this shape:

```json
{
  "schema_version": 1,
  "request_id": "<outer IX_BUILD_REQUEST_ID>",
  "status": "succeeded",
  "probes": [
    {
      "ordinal": 1,
      "round": "round-1",
      "variant": "A",
      "argv": ["/path/to/probe", "--mode", "fast"],
      "cwd": "/path/to/working/directory",
      "env_keys": ["PROBE_LABEL"],
      "status": "succeeded",
      "stdout": "probe-001.stdout",
      "stderr": "probe-001.stderr",
      "started_at": "2026-11-30T12:00:00.123Z",
      "ended_at": "2026-11-30T12:00:01.456Z",
      "load_before": {"one": 1.0, "five": 0.9, "fifteen": 0.8},
      "load_after": {"one": 1.1, "five": 0.9, "fifteen": 0.8},
      "exit_code": 0,
      "signal": null,
      "interruption_signal": null,
      "error": null
    }
  ]
}
```

Timestamps are UTC RFC 3339 with millisecond precision. Load fields are the
host's 1, 5, and 15 minute system load averages sampled immediately before and
after each process. `env_keys` lists override names; values are intentionally
not copied into the record. The stream files contain only that child's stdout
and stderr.

Rows transition through `not_started`, `starting`, `running`, then one of
`succeeded`, `failed`, or `interrupted`. If ix-build or the batch runner is
forcibly killed, the last durable `starting` or `running` row is evidence of an
incomplete probe. Completed rows remain in `batch.json`; later rows remain
`not_started`. The runner stops at the first nonzero exit, spawn/wait failure,
or signal. It never retries, skips past a failed result, or chooses a subset.
The command exits 0 only when all rows succeed; otherwise it exits 1, while
keeping the record and streams for inspection. Validation errors exit nonzero
before creating the output directory.

If a probe's direct process exits while processes it started remain in the
admitted command group, the runner waits for them to exit, records the probe as
`failed`, stops the batch, and leaves the next row `not_started`. This prevents
background work from overlapping a later measurement while keeping cleanup
under the outer lease, including its hard-stop path. The outer ix-build request
retains the full process tree and its existing units, memory cap, and hold
deadline. An allowed 30-probe batch is not promised to fit every deadline.
