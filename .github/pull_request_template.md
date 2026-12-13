<!--
PR Setup Guide (for humans and agents)

- Title: imperative, concise, scoped to the touched crate or subsystem
  (e.g. `lio-core: Fix timer wheel wrap-around`, `lio-uring: Support ...`).
- Scope: keep each PR to one logical change. Link issues in `Why` (`Fixes #123`).
- Checks: run the relevant local checks before opening — e.g. `cargo xtask static`
  and `cargo xtask core` for `lio-core`, or `cargo xtask ci` (see `AGENTS.md`).
- Review: paths in `.github/CODEOWNERS` (`.github/`, `xtask/`, `scripts/`,
  `lio-test/`, `Cargo.toml`, etc.) require human review.
- Writing: optimize for a human reviewer reading cold. Lead with **what** changed
  and **why**; keep **how** short (design choices and trade-offs, not a diff
  walkthrough). Remove these HTML comments when submitting via tooling.
-->

## What

<!--
1–3 sentences stating what this PR changes in plain terms.
Focus on behavior, public API, invariants, or user/caller-visible effects.
Do not list every modified file or narrate the diff.
-->

## Why

<!--
Explain the problem, motivation, or goal behind this change.
Include root cause for bug fixes, constraints or invariants being upheld,
and issue links (e.g. `Fixes #123`, `Part of #456`).
-->

## How

<!--
Brief overview of the approach (a few sentences or short bullets at most).
Highlight key design decisions, trade-offs, or non-obvious invariants a reviewer
should scrutinize. Skip mechanical details the diff already shows.
-->

## Test Plan

<!--
List only what was actually run and what it proved (commands, outcomes, or
targeted tests/proofs). Note anything intentionally left to CI.
For example:
- `cargo xtask static`
- `cargo xtask core`
-->
