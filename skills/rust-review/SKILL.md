---
name: rust-review
description: Review Rust changes against Agent IX Rust style, repository conventions, behavior, test evidence, safety and concurrency, wire contracts, resource bounds, and required gates. Load rust-style for every Rust review, including repositories with local idioms; use when code-review dispatches on Rust.
---

# Rust Review

If this plugin is not initialized or an Agent IX command fails, read [the dev-tools setup guide](https://github.com/agent-ix/dev-tools/blob/main/setup.md) for its prerequisites and local diagnosis.

This is the Rust lane of `code-review`, and it shares that skill's scope: the
change and what it directly touches. Python `pytest` and `mocker` checks do not
translate into Rust findings. Load [rust-style](../rust-style/SKILL.md) for
every Rust review and read its references relevant to the changed code. Then
read the repository's `AGENTS.md`, `CLAUDE.md`, Rust skill, `CONTRIBUTING.md`,
`clippy.toml`, `deny.toml`, `rustfmt.toml`, and root `Cargo.toml` lints where
they exist. Specific repository conventions outrank the published defaults.
An existing implementation that violates a documented rule does not make the
rule stale. Enforce it unless a newer explicit project authority supersedes
it; report conflicting authorities when their intended precedence is unclear.
When reporting a deviation, cite the repository or Agent IX rule it breaks.

## Review sequence

1. Record the changed crates and files, repository conventions, and CI
   workflow diff. Check whether the change narrows a gate before drawing
   conclusions from a green suite.
2. Check alignment, then apply the core checks below, opening the linked
   `rust-style` references for the parts of the change they cover. Inspect
   callers and tests needed to establish behavior.
   For changes to shared Rust interfaces, use
   [semantic navigation](references/semantic-navigation.md) when it helps locate
   consumers, implementations, and tests.
3. Find concrete failure scenarios: malformed or untrusted input reaching a
   panic; a new enum variant silently mapped to a wrong value; a duplicate
   source of truth drifting; a test whose assertion cannot fail or execute;
   a blocking or lost task; a wire or persistence conversion changing data.
4. Read the PR's recorded gate results as `code-review` describes under
   Recorded checks. Classify each finding using the severities below, then
   write the review artifact as `code-review`'s Output section requires.

## Change impact and requirement trace

For Agent IX repositories, apply the exact requirements in the session's
`AGENTS.md` instructions under **Requirement tags and changing untagged code**
and **Dependency version moves** (on Codex, `~/.codex/AGENTS.md`). Use those
sections as the shared authority; do not copy or paraphrase their procedure in
this skill.

When requirement specs and a trace library apply, check the changed functions'
criterion links, new tests' trace tags, related code examined, and the PR's list
of criteria and tests. For a dependency version move, check the old and new
revisions, changed files and public items, local references, focused tests, and
the PR's comparison of those results.

## Alignment

The PR lists the counterparts the change must agree with: the meaning of
values, outcomes and refusals, types and format, versions, ordering and limits.
"None" says what was searched. Check that list and look for a counterpart it
misses, and for each, whether a shared definition or a test that would fail on
drift keeps the two in agreement. Reading both sides and finding no difference
is reported as that, not as proof.

Look for these counterparts: the same decision made elsewhere (another route,
backend or input form, replay, or a hand-written copy of a loop or match); the
producer of the input and the consumer of the output; the checker; the
requirement and its upstream spec; stored or wire data written by other
versions; other repositories in the same dependency graph; and user-facing
commands and docs.

A counterpart that disagrees, with a wrong result reachable, is High. A
counterpart with nothing that would catch drift is Medium.

**One rule, one definition** is the case where the counterpart is the same
decision. Producer code that decides a result (verdict, outcome, refusal,
cause, classification, bound or combination) calls one shared function; a
second copy is a finding. A checker is written separately on purpose: calling
the producer's decision code is a finding, and its answers are compared with
the producer's by a test with hand-derived expected values, including the
empty, undefined, limit-reached and boundary cases.

Shared types, boundaries, requirement tags and dependency version moves are
also cases of alignment. Their checks are the sections that own them; do not
repeat them here.

## Core review checks

- **API and docs:** For changed public items, check intended consumers,
  visibility, documented behavior, and tests. An API needs no caller within
  its defining crate, but public exposure without a justified use or contract
  is a finding. Compare doc comments with implementation: a promise the code
  does not fulfill, such as a comment claiming typed classification while the
  code derives a kind from message text, is a separate finding. Apply
  [API design](../rust-style/references/api-design.md).
- **Shared types:** For every new or changed type that crosses a boundary,
  apply [shared interface types](../rust-style/references/api-design.md#shared-interface-types)
  and check the PR's record of what was searched. A duplicate type or a
  hand-written mirror struct is Medium; High when the two copies already
  disagree and a wrong result is reachable.
- **Implementation:** Find unfinished behavior, no-op trait methods, placeholder
  returns, debug output, and `todo!()` or `unimplemented!()` on a live path. A
  `TODO` comment is a finding when work required by this change remains undone;
  a tracked future task alone is not. When a new variant, field, or rule
  requires hand-editing several sites, name the missed edit that would survive
  compilation and tests. Apply [implementation](../rust-style/references/implementation.md).
- **Tests:** Ask which source change would make each assertion fail. Flag
  tautological assertions, guarded assertions that may never run, tests that
  replace the unit under test, missing trace tags where the repository
  requires them, and tests that rely on an unavailable service without a
  defined lane. Apply [testing](../rust-style/references/testing.md).
- **Safety and lifecycle:** Trace caller-controlled input to panics, unsafe
  operations, unbounded work, shared state, cancellation, and shutdown. Check
  that a spawned task's failure is observed where it matters. Apply
  [safety and concurrency](../rust-style/references/safety-concurrency.md).
- **Boundaries:** Check error distinctions, deserialization, wire versions,
  paths, secret-bearing types, IPC shapes, and narrowing conversions through
  to the value actually stored or sent. Apply [wire and persistence](../rust-style/references/wire-and-persistence.md).
- **Tokio when used:** Check blocking work on async workers, runtime re-entry,
  locks held across `.await`, and sync-over-async bridges. Apply
  [Tokio](../rust-style/references/tokio.md).

## Findings and severity

- High: a broadly consequential wrong result, reachable serious failure, or
  weakened required gate. A catch-all codec arm that exports an unknown
  variant as another valid value belongs here; describe the input and wrong
  result. `high` is the shared `SpecReview` artifact's ceiling, even when the
  impact would be described as critical in prose.
- Medium or Low: a narrower defect or a violation of a documented Agent IX
  or repository rule, graded by consequence and reachability. Working code
  that violates an Agent IX or repository convention is a finding; passing
  tests do not erase it. Generic idiom that Clippy or rustfmt would catch is
  not a finding.
- A reviewer's preference without an applicable rule or concrete concern is
  not a finding. If useful, put it in the notes line; do not treat the
  availability of another idiom as a defect.

## Narrowed gates

Diff CI workflow files before reviewing code. Removing a lane, narrowing
one (`--all-features` replacing a `--no-default-features` lane), adding
`continue-on-error`, dropping a matrix entry, or adding a lint allowance,
weakened lint level or advisory waiver weakens the gate even when the
remaining suite is green. Report that independently at the severity of the
coverage removed and compare it with the change's requirements.

The Rust gates a PR should record are `cargo fmt --check`, `cargo clippy` with
`-D warnings` over the touched crates and targets, the focused tests, and
`cargo deny check` when `deny.toml` exists. When you run one, use the
repository's scripts when they exist, and do not pipe test output through
`tail` or `head` in a way that loses the test process exit code.

## Output

Report as `code-review`'s Output section describes: `high` and `medium`
findings in the table, most severe first, each with `file:line` and the
violated rule or concrete failure scenario; `low` observations in the notes
line. When run as `code-review`'s Rust lane, fold findings into that skill's
one `SpecReview` artifact under its `SR-NNN` id; do not create a second
artifact or id for the same analysis. Separate `gap-analysis` or `spec-review`
analyses still have their own artifacts and ids. When run standalone, follow
that Output section in full, including dispositions after a fix round.
