---
type: master-requirements
name: ix-build
org: agent-ix
component_type: rust-cli
implementation_language: rust
tags:
  - build-admission
  - process-supervision
depends_on: []
standards_alignment:
  - iso-iec-ieee-29148
---
# Master Requirements Specification
## ix-build

## 1. Purpose

This specification defines observable requirements for ix-build, the shared
host build admission and process supervision CLI.

## 2. Scope

### 2.1 In Scope

- Request admission and supervision behavior exposed by the ix-build CLI.
- Durable evidence emitted by ix-build commands for operators and automation.

### 2.2 Out of Scope

- The policy values each host chooses for admission and priority.
- A cluster broker or distributed scheduler.
- The measurement protocol or acceptance criteria of individual benchmark
  requests.

## 3. System Overview

ix-build admits work on shared hosts and supervises the admitted command tree.
Its intended users are developers and automation that need bounded, auditable
build execution.

## 4. Requirements Architecture

Functional requirements are discrete files under `functional/`. Their
acceptance criteria define observable behavior and link to focused tests.

## 5. Requirements Index

| ID | Title |
|----|-------|
| [FR-016](./functional/FR-016-sequential-probe-batches.md) | Run sequential fresh-process probe batches under one admission |
| [FR-017](./functional/FR-017-measured-size-and-priority.md) | Size requests from measured peaks and order them by priority class |

## 6. References

- `tools/ix-build/README.md` documents the existing admission and supervision
  command contract.
