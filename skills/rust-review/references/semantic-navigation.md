# Rust navigation with rust-analyzer

Use semantic navigation when the scope of a Rust change depends on which
definition a name resolves to or which code uses a shared interface. It is
especially useful for public API changes, shared traits and types, and
migrations across crates. For a local edit with clear callers, read the code
and use text search as needed.

Open the owning Cargo workspace at the revision under inspection in a client
that exposes rust-analyzer LSP navigation. Use the features and target relevant
to the change. In the assigned implementation or review worktree, use its
current branch.

- **Go to Definition** to resolve imports, re-exports, and ambiguous names.
- **Find References** to locate direct consumers and test uses of the resolved
  symbol.
- **Go to Implementation** to find implementations of a changed trait or type.
  Use incoming calls in the call hierarchy, where available, to trace relevant
  entry points.

Read the relevant paths to establish what each consumer does. If the results
affect a ticket split, sequencing decision, or review conclusion, record the
revision, relevant features and target, and the affected symbols, paths, and
focused checks in the existing plan, brief, or review.

Results cover the loaded project configuration. Check downstream repositories,
inactive feature paths, and string-based, wire, or persistence consumers
separately when relevant. If indexing is incomplete or the client lacks LSP
navigation, use text search, manifests, and source inspection. Qualify claims
about generated code when build scripts or macro expansion are unavailable.
Use the repository's focused checks to verify behavior.

On shared hosts, disable automatic checks before opening the workspace. Build
scripts and procedural macro builds can launch Cargo independently of
automatic checks. Disable those features for navigation unless their Cargo work
is admitted through the host's [ix-build policy](../../ix-build/SKILL.md).

See the upstream [feature guide](https://rust-analyzer.github.io/book/features.html)
and [configuration reference](https://rust-analyzer.github.io/book/configuration.html).
