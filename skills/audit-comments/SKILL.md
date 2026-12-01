---
name: audit-comments
description: Audit comments in a repository or bounded code section, remove tautologies and stale notes, convert decision records to ADRs, file issues for hack-enabling excuses, and add a ratcheting lint rule. Use when asked to audit or delete code comments.
---

# Audit Comments

If this plugin is not initialized or an Agent IX command fails, read the [dev-tools setup guide](https://github.com/agent-ix/dev-tools/blob/main/setup.md) for prerequisites and local diagnosis.

Audit the requested repository or explicitly bounded section. Do not treat comments in generated files, vendored code, fixtures, or public documentation as code comments unless the user includes them.

## Workflow

1. Establish scope from the request and repository instructions. Inventory comment syntax with language-aware tools where available; include inline, block, doc, and disabled-code comments. Exclude string literals and generated/vendor paths. Record the baseline count and estimated comment lines before editing.
2. Review each comment in context, including the code it describes and relevant history when needed. Classify it as:
   - **Tautology:** repeats behavior plainly visible in nearby code.
   - **Excuse:** rationalizes a workaround, shortcut, known defect, or incomplete implementation.
   - **Stale:** describes removed or changed behavior, symbols, versions, or locations.
   - **Decision record:** captures a non-obvious choice whose rationale matters to future changes.
   Leave comments outside these classes unchanged and record why they remain.
3. Delete tautological and stale comments. For each excuse, delete the comment and file or update a tracked issue describing the underlying implementation defect, evidence, and expected correction. Do not silently turn the comment into an issue without verifying that the issue exists.
4. Move decision records into the repository's existing ADR format and location. Preserve the rationale, alternatives, consequences, and relevant references; replace the code comment with a concise ADR link only when a link is needed to explain a non-obvious constraint at the use site. If no ADR convention exists, create `docs/adr/` with numbered records and the sections Context, Decision, and Consequences; do not introduce another format.
5. Add a comment lint rule for the requested scope and wire it into the repository's normal lint or CI path so new violations fail routine checks. Make it ratcheting: existing violations are baselined by stable file/line-independent identity or an equivalent mechanism, new comments fail, and each removed violation shrinks the baseline. Keep necessary syntax such as license headers, generated markers, safety contracts, and API documentation explicitly exempt only when repository policy requires them. Do not add blanket suppressions.
6. Run the linter on the target scope and verify that the baseline contains only reviewed legacy comments. Report the remaining count and the exact decrement path. Do not broaden scope without authorization.

## Estimate lines removed

Report two counts: comment-only lines deleted and total physical lines deleted, including removed inline comment text. Count from the diff or a repeatable language-aware inventory; do not estimate from raw grep hits. Exclude moved ADR text from “lines shed” and report it separately. If classification or syntax makes exact counting uncertain, give a range and explain the counting method.

## Output

Summarize the audited scope, counts by classification, comments removed, ADRs created or updated, issue identifiers for excuse comments, lint rule and baseline behavior, validation performed, and estimated lines shed. List ambiguous comments left for human judgment rather than guessing their intent.
