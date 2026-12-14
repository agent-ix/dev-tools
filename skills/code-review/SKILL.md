---
name: code-review
description: Review code for Agent-IX Golden Path compliance, focusing on test style, mock boundaries, implementation gaps, and code-test alignment. Dispatches by language — Python inline, Rust via `rust-review`, React via `review-react`.
---

# Code Review

If this plugin is not initialized or an Agent IX command fails, read [the dev-tools setup guide](https://github.com/agent-ix/dev-tools/blob/main/setup.md) for its prerequisites and local diagnosis.

Review the change and what it directly touches: the diff, callers of changed
functions, the sibling route or other code making the same decision, and the
acceptance criteria the change implements. Widen to the surrounding module or
repository only for an architectural change, and say in the Summary why. The
goal is to report defects in this change, not to audit the repository.

## Language Dispatch (do this first)

Detect what the changed code is and run the matching lane. Transliterating a
check written for one language into another produces false findings that bury
the real ones.

| Detected | Lane |
|---|---|
| `Cargo.toml` / `.rs` files in the change | invoke `rust-review` for those files; it replaces Completeness and Edge Case & Logic Review for Rust |
| `package.json` with `react` | additionally run the React lane below |
| `pyproject.toml` / `setup.py` / `.py` files | apply `writing-tests-python` to the changed tests (test classes, docstrings, `mocker`, mocks only at external edges, no mocked database), plus the sections below |

Language-independent sections — **Duplication and Vendoring**, **Integrity**, **Spec-Code Faithfulness**,
**Code-Test Alignment**, **Gap Analysis**, **Output** — always apply. Read
"docstring" as "doc comment". Tests bind to acceptance criteria by criterion id through
the tag forms quire declares:

- a `Trace: FR-XXX-AC-N, …` line — a docstring or `#` comment line in Python, a `//`
  comment or JSDoc line in TS/React, `///` in Rust
- the Rust `#[trace("FR-XXX-AC-N")]` attribute
- the Python `@pytest.mark.trace("FR-XXX-AC-N")` marker
- the TS `trace("FR-XXX-AC-N")` marker

Ids in a `Criteria:` list, a Description, or a `Tracing:` line bind nothing. Only test,
bench and fuzz functions bind; a tag on a Storybook story or other non-test code is
documentation only.

A mixed repo runs several lanes; scope each to the files it applies to.

Also load the repo's own conventions before judging style: `CLAUDE.md`,
`AGENTS.md`, and any `.claude/skills/*` describing the language's idioms in
this codebase. A documented repo idiom outranks this skill.

## Applicable assurance context

Before applying the ordinary rubric, look under the reviewed repository's `spec/` tree
for an `AssuranceProfile` whose stated scope applies to the changed code or behavior.
Do not create a profile and do not apply an unrelated one. If no applicable profile
exists, continue with the ordinary review below unchanged.

When a profile applies, read
[references/assurance-context.md](references/assurance-context.md). Use that context to
focus the existing checks and findings; it is not a second checklist. Name the profile
in the review artifact, and state explicitly when selected architecture, impact, measurement, exception, independence, structural-gap, or
producer-reliance evidence is unavailable. The durable artifact MUST contain an exact
`## Assurance Context` heading whenever a profile applies; discussing the profile only in
the summary, findings, or chat does not satisfy this requirement.

## Recorded checks

The coder runs the targeted checks and records them in the PR. Read those
results instead of re-running formatters, linters, tests or dependency audits.
Run a check yourself only where the PR records none for the changed code, or
where the diff touches CI workflow, lint or formatter configuration; then run
the focused form (the changed packages, named test filters), not the whole
suite. A missing or failed recorded check is a finding.

## Duplication and Vendoring

Each thing has one home, and everything else depends on it. Ask of every change:
does this repository now hold a second statement of something defined
elsewhere? If yes, it is a finding, because two owners drift. Retyping,
translating, reformatting, renaming, regenerating from local types, taking only
part of it, or paraphrasing a spec into new prose leaves the same two places to
edit. The forms below are examples, not the boundary of the rule.

- a vendored tree, snapshotted schema, or fixture tree copied from another
  repository, with or without a provenance manifest
- `include_str!` / `include_bytes!` of another repository's artifact, code that
  reads a sibling checkout by path, or a script that refreshes a copy from one
- another repository's requirement, type, constant or enum members re-stated in
  this repository's spec or code, including as generated output
- a checksum, provenance record or drift gate watching a copy; the guard's
  quality is not assessed, the copy is the finding
- a size limit raised to fit copied content
- inside this repository: a new helper, constant, regex, error string, type or
  test fixture that duplicates an existing one. Say what you searched for and
  where, so the author sees the existing one.

Handling:

- A copy of another repository's code, spec, schema or data is `high`. Size,
  provenance, visibility and a stated expiry do not lower it.
- Duplication inside one repository is graded by what drift would cause: `high`
  when the copies already disagree and a wrong result is reachable, `medium`
  when a fix to one would silently miss the other, otherwise a note.
- A copy is resolved only when the file is gone and its users resolve through a
  dependency. Reworking a copy in place (renaming its identifiers, reformatting
  it) is reported above the original, because it hides the duplicate.
- A gate that existed only to watch a removed copy goes with it; the PR says so.
  Deleting the gate while keeping the copy is a finding.
- An unreachable source (private, unpublished) is a blocker to raise, not a
  licence to copy. An exception needs the repository owner's explicit approval,
  an expiry condition and a ticket; a reviewer never grants one.

When the diff adds copied, generated or snapshotted content, read
[references/duplication.md](references/duplication.md) for worked examples and
a search recipe.

## Unasked-for Ceremony and File Tracking

We have git. Report at `high` severity any change that adds:

- a relocation map, old-path/new-path ledger, or id-set snapshot over files in the repo
- a script or check that re-derives what `git diff -M` or `git log --follow` already shows
- a manifest, digest, provenance record, or pin over repo files that no running code reads
- an ID-block ledger, a gate, or a check that the task did not ask for

## Completeness

In the changed code and tests, look for:

- `TODO`, `FIXME` or `XXX` marking work this change requires; a tracked future task alone is not a finding
- placeholder bodies or returns on a live path (`pass`, hardcoded dummies, "not implemented")
- tests with no assertion, assertions that cannot fail (only `is not None`, a type check, truthiness), or a mock of the unit under test
- skip markers without a tracked issue or spec reference

## Integrity

1. coverage: do not lower coverage thresholds
2. warnings: do not hide or suppress warnings
3. pragma: do not use pragma to hide coverage of functional code

## Spec-Code Faithfulness

For each acceptance criterion the change implements or alters:

1. Find the code that implements it. A stub, a missing route the criterion
   names, or behavior the criterion describes with no corresponding logic is a
   finding.
2. Find the test that traces to it: run `quire matrix --strict` in the reviewed
   repo (quire-cli 0.34.0 or later). The matrix is computed from criteria and
   trace tags, so an untagged criterion is the gap; do not check hand-written
   matrix rows or Status markers, and do not ask the author to add them.
   `--strict` exits non-zero when a criterion is `untagged`, when it is
   `tagged-by-ignored-test`, or when the spec has zero criteria (FR-026 §G).
3. A test that mocks the exact thing the criterion verifies, or asserts only
   existence or type where the criterion requires behavior, is a finding.

## Code-Test Alignment

For each changed test, compare its docstring Criteria with its assertions and
its Assumptions with its setup, and check that default values in changed code
have a test.

| Pattern | Example | Fix |
|---------|---------|-----|
| Weak assertion | `assert result is not None` when criteria says "Returns X" | Assert exact value |
| Partial criteria | Criteria lists 3 items but only 2 assertions exist | Add missing assertion |
| Untested defaults | Code has default like `actor_type="user"` with no test | Add dedicated test |
| Stubbed source | Test mocks a stub module — both mock and source are hollow | Implement source first, then write real test |

## Edge Case & Logic Review

Look for reachable failures in the changed code on untrusted input, state,
configuration and resource bounds, and describe the input that reaches each.

## Rust (Conditional)

Detect Rust via a `Cargo.toml` at the repo or workspace root, or `.rs` files in
the reviewed change. If detected, invoke `rust-review` over the changed crates
and fold its findings into the Output section below.

## React Components (Conditional)

Detect React projects via:
- `spec/spec.md` has `component-type: react-component`, OR
- `package.json` has `react` in dependencies/devDependencies

If detected:

1. invoke `review-react`
2. execute its Unit Test trace checks
3. execute its Storybook trace checks
4. include results in the findings

## Gap Analysis

Run `quoin:gap-analysis` only when the change adds or alters acceptance
criteria, or the caller asks for it. Otherwise the Spec-Code Faithfulness
section covers the criteria the change implements. State whether gap analysis
ran and what evidence was unavailable. Do not invoke the deprecated
`implementation-gap-analysis` skill.

## Output

Write the findings to a `SpecReview` at the scratch path the caller gives
(standalone with no path given: `reviews/YY-MM-DD-<slug>.md`). This is not
optional and it is not a summary in the chat: a review that leaves no artifact
leaves nothing behind. Review records live on the tracker ticket, not in the
PR: never commit the review file into the branch under review. When the review
is for a tracked ticket, the `dev-team` `reviewer` role posts this same
artifact's findings (and, later, dispositions) to the ticket with a
machine-readable marker — use it for that posting step rather than inventing
another format.

Use the installed Quoin `SpecReview` schema and template when available.
Do not invent a second review format and call it validated.

### Fetch the template, then author

Run this from the reviewed repository:

```
quoin write . --types SpecReview
```

If `quoin write` is unavailable, use an installed Quoin `SpecReview` template if one
is accessible. Otherwise report that schema validation is unavailable; do not
claim a quire-validated artifact.

### Frontmatter

Allocate the id before writing the frontmatter — never paste `SR-001` as a
literal. Check every existing `SR-` id in the repo, including quoted ones
(`id: "SR-014"`, which a naive unquoted grep misses), and use the next unused
one. If this PR's ticket already has an `SR-` file from an earlier run of this
review (a retry), reuse that file's id instead of allocating a new one:

```bash
grep -rhoE '^id:[[:space:]]*"?SR-[0-9]+"?' --include=*.md . | grep -oE '[0-9]+' | sort -n | tail -1
```

The result plus one is the id (`SR-004`, not `SR-4`), whatever number that is
in this repo today. This check-then-write isn't atomic across parallel
branches — two reviews starting at once can compute the same "next" id.
Don't build a cross-branch lock for that; accept the rare collision and let
later mining key on `(repo, file path)` rather than assuming the id alone is
globally unique.

```yaml
---
id: SR-NNN                  # ^[A-Z]{2,4}-[0-9]+$ — the next unused id, from the check above
title: "Code review — <component> <scope>"
type: SpecReview
analysis: code-review       # requires spec-artifacts-process >= the release adding it
scope: "<repo>; src/, tests/"   # every file/artifact examined, not only the ones with findings
review_set: subset
---
```

### Body

`## Summary` and `## Findings` are required and validated; the rest are extra.

```markdown
## Summary

<1–2 sentences: what was reviewed and the headline result.>

## Verdict

**PASS | CONDITIONAL | FAIL** — <one line justifying the gate>.

Notes: <optional, one line: low observations, not findings>

## Assurance Context

<!-- Include only when an AssuranceProfile applies. Name the profile,
context examined, unavailable context, and active exceptions. -->

## Findings

| ID      | Severity | Summary                                                   | Refs                  |
| ------- | -------- | --------------------------------------------------------- | --------------------- |
| FND-001 | high     | Test suite leaks 178 temp directories per run              | tests/conftest.py:41  |
| FND-002 | high     | Package root read from `process.cwd()`, not module origin  | src/paths.ts:18       |
| FND-003 | medium   | `try/catch` falls through when nothing is thrown           | tests/write.test.ts:92 |
```

A code-review finding usually has a file and a line — put them in `Refs` as
`path:line`. Report `high` and `medium` findings in the table. A `low`
observation goes in the one `Notes:` line under the verdict, not in the table.

### Findings table contract (validated)

- Headers EXACTLY: `ID | Severity | Summary | Refs`.
- `ID` matches `^FND-\d+$`; **at least one row**.
- `Severity` ∈ `low | medium | high`.
- The schema requires a non-empty table, so a review with zero real findings
  still needs one row. There is no `info` severity in the enum above `low`, so
  use `low` and say what the row actually is in its own text:
  `FND-001 | low | No findings (placeholder) | -`. The `(placeholder)` tag
  matters — it's how later mining tells this row apart from a real low-severity
  finding and drops it. There is **only ever one of it per document**. A clean
  method or category does not get its own placeholder row ("no gaps in
  Completeness" is prose in that section, not a table row); the single
  document-level row covers the case where nothing anywhere qualifies. The
  "no gaps" conclusion itself belongs in `## Verdict`, not in this table.

### Dispositions — never overwrite a finding to close it

Every finding eventually needs an explicit outcome: `fixed`, `rejected: <reason>`
(concretely why it is not a defect — a rejection with no reason is not a disposition), `deferred: <reason>` (a
follow-up ticket id, or why it's out of scope for this change), or
`accepted-no-change` (a real finding the team decided, with a stated reason, to
ship without changing — distinct from `rejected`, which means it was never a
defect). Record that outcome in a separate `## Dispositions` section — `FND | outcome | reason`
— appended once the fix round lands. **Never edit the original `## Findings`
row to add or imply the outcome.** The finding's wording is the record of what
was found; the disposition is a separate, later fact about what happened to it.

### Verdict rule

- **FAIL** — any `high` finding. A copy of another repository's content is
  recorded as `high`; the table has no `critical` level, so `high` is the ceiling.
- **CONDITIONAL** — any `medium` finding and no `high`.
- **PASS** — the single `No findings (placeholder)` row; `low` notes do not
  change the verdict.

### Validate before reporting

```
quire validate --scope <project_root> "<path to the review file>"
```

Fix any validation error — frontmatter pattern, the `analysis` enum, findings
headers/ids/severity — before saying the review is done. Then tell the user the
artifact path and the verdict.

When an AssuranceProfile applied, perform one final artifact check before reporting:

1. the exact `## Assurance Context` heading is present;
2. it names the profile id and path;
3. it states unavailable or stale selected context and active exceptions, including
   explicit `none` statements where applicable.

A review that used assurance context while omitting any of these disclosures is
incomplete even when `quire validate` passes.

Assurance observations contribute a finding only after the reviewer relates them
to the changed behavior and profile; a tool exit status, metric value, or
missing optional artifact does not choose severity by itself.
