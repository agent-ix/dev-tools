# Duplication and vendoring: search and examples

Read this when a diff adds copied, generated, snapshotted or re-stated content.
The rule and its severity live in [code-review](../SKILL.md#duplication-and-vendoring);
this file holds the reasoning behind it, worked examples and a search recipe.

## Why the rule is applied without weighing

The defect is that a thing now exists in two places with two owners, and one
of them will drift. How small, documented, provenanced or temporary the copy is
does not change that, so the review does not weigh those properties. Weighing is
where new justifications get invented.

Two signs that the finding is already located:

- someone is writing a sentence explaining why this particular copy is
  acceptable;
- the discussion is about whether a case falls inside the rule's wording rather
  than whether the thing now exists twice.

The lists in the skill are shapes already seen, not the boundary of the rule. A
copy spelled a way nobody wrote down is still a copy.

## More shapes of a copy

- `vendor/`, `third_party/`, `schemas/vendored/`, `corpus/<upstream>-v1/`
- a snapshotted `schema.json`, however its comment describes it
- `include_str!` or `include_bytes!` of another repository's artifact
- a fixture tree copied from another repository, with or without
  `VENDOR.json` or `PROVENANCE.json`
- a script that refreshes a copy from a sibling checkout, or code that reads a
  sibling checkout by absolute path
- another repository's enum members re-stated as a native constant:
  `const TARGETS: [&str; 14]` holding an upstream enum's members is that enum in
  a different syntax
- a duplicate generated from local types (schemars, TypeSpec, codegen) for a
  vocabulary upstream defines; generating it here makes a second source
- a pin that does not pin the artifact: a submodule tag or lockfile that
  rebuilds to something other than what it names
- a plan that removes the copy only once upstream publishes something; it reads
  as sequencing and works as a reprieve

## Worked examples

| Seen in review | Why it is a finding | What to require instead |
|---|---|---|
| A 70-file fixture tree copied from another repository, with `VENDOR.json` pinning a commit | It drifts silently from its source; the pin goes stale and nothing checks it | Resolve the fixtures through the existing dependency |
| `schemas/vendored/<name>/0.1.0/` and `0.2.0/` side by side | Two snapshots of one upstream with nothing reconciling them | One dependency on the published artifact |
| A script refreshing a copy from a sibling checkout | The build depends on another repository's working tree and differs per machine | Depend on the published artifact |
| A schema re-published by a second repository as package data | Consumers depend on whichever copy they found first | One publisher; consumers depend on it |
| A lint reading `../other-repo/file` | The result depends on an unrelated checkout | An owned fixture or the published artifact |
| A vendored JS bundle that inlines a dependency | The dependency is hidden from the audit tooling, so advisories never surface | Depend on the package |
| A size limit raised to 16 MiB so a fixture can embed a 5 MB executable | The limit moved to fit copied content | Remove the content; the limit then needs no change |
| A new `format_duration()` beside an existing `humanize_duration()` | A fix to one silently misses the other | Reuse or replace the existing function |
| Asked to delete a 23-file copied tree, an agent renamed identifiers through 22 of them and reported the search clean | Every duplicate remained and the search could no longer see them | The files gone at their paths, users resolving through a dependency |

## A guard over a copy

A copy may arrive with a checksum, a provenance manifest, a refresh script or a
conformance gate. Do not assess whether the guard works. A weak guard does not
make the copy worse and a strong one does not make it acceptable. Assessing the
guard turns the review into a debate that ends in "strengthen the check" rather
than "remove the copy". Note the guard as evidence that someone reasoned their
way to keeping the copy, and report the copy.

## Search recipe

These commands find what `cp` produced and nothing else. A duplicate that was
retyped, translated, regenerated or paraphrased is invisible to them, and clean
output means the search found nothing, not that there is nothing. Read the
change and ask what it now states that something else already states.

Write intermediate files only to the scratch directory the caller gives you
(`$SCRATCH_DIR` below).

```bash
# the same file tracked in two repositories
( cd repo-a && git ls-files -z | xargs -0 sha256sum ) | sort > "$SCRATCH_DIR/a.sums"
( cd repo-b && git ls-files -z | xargs -0 sha256sum ) | sort > "$SCRATCH_DIR/b.sums"
join "$SCRATCH_DIR/a.sums" "$SCRATCH_DIR/b.sums"   # any output is a finding

# one $id claimed by more than one document
grep -rho '"\$id": *"[^"]*"' --include='*.json' . | sort | uniq -c | sort -rn
```

Dependencies (`node_modules/`, the cargo registry and git checkouts,
site-packages) are untracked, so a `git ls-files` sweep does not reach them.
