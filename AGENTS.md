# Project notes for lio

## Design philosophy

`lio` is **pure bookkeeping**. Its job is to track operations, manage buffers, route
completions, and provide type-safe abstractions — nothing more.

- **All actual I/O** (syscalls, kernel submissions, polling) belongs in `IoBackend`
  implementations (`backend/impls/`). The `IoBackend` trait and `Op` data types in
  `backend/op.rs` define the contract surface; they hold data, not platform code.
- **No `libc`**, no `windows-sys`, no `cfg(target_os)` conditional code shall appear
  outside of a backend implementation crate. The main `lio` crate must be
  platform-independent.
- **Allocation** (future goal) should follow the same pattern — outsourced to a
  pluggable allocator interface.

### Remaining platform-specific code in the main crate

No `libc`/`windows-sys` calls remain outside `backend/` (the backend
implementations plus `backend::native` and `backend::sockaddr`, the OS
primitives they share) and the `unstable_ffi` C interface. What is left is
inherent or confined:

- `Resource` implements the std raw descriptor/handle traits per platform
  (`AsRawFd`/`FromRawFd`, `AsRawHandle`/`FromRawHandle`). On WASI the raw
  value is an id in the WASI backend's resource table, not a descriptor.
- Lossless `OsString` <-> byte conversions use `std::os::unix::ffi` under
  `cfg(unix)`.
- Unit-test fixtures may create real descriptors with `libc`.

New code must keep it that way: OS primitives belong in `backend/`, and the
contract (`backend::op`) stays pure data.

## Panics

- No `debug_assert!`: CI rejects it, since it is compiled out of release
  builds. Use `assert!`.
- Library code denies `clippy::unwrap_used` and `clippy::expect_used`
  (`clippy.toml` exempts test code), so every panic is spelled as one and
  reads as intentional. Return an error or restructure where you can. Where a
  panic is deliberate, write it out with `let ... else`:
  `unreachable!` for a broken internal invariant, `panic!` for caller misuse
  (document it under `# Panics`). Don't silence the lints with `#[allow]` or
  `#[expect]`.

## Tiger Style

`lio` follows a subset of TigerBeetle's Tiger Style. Read
[docs/TIGER_STYLE.md](docs/TIGER_STYLE.md) before writing code here: it is
the original, unedited, copied from TigerBeetle at commit
`0aeb306561365e21b97775c729bfc439f6c16d72` under the Apache License 2.0
([docs/TIGER_STYLE.LICENSE](docs/TIGER_STYLE.LICENSE)). Do not edit it;
where lio departs from it, this section says so. CI enforces what it can;
the rest is for review.

- **Functions stay under 70 lines.** `clippy::too_many_lines` is denied in
  `lio` with the threshold at 70 (`clippy.toml`). Split long functions by
  pushing `if`s up and `for`s down: the parent keeps the branching and the
  state changes; helpers do branch-free work and return what they computed.
  A helper that serves one function is named after it
  (`submit` -> `submit_read`).
- **Assert, and assert often.** Arguments, return values, preconditions,
  postconditions and invariants. Pair them: check a property where it is
  written and again where it is read. Assert the negative space too (a stale
  key does not resolve). Assertions are for programmer errors only; anything
  the OS, the user or a peer can cause is a handled error. Keep them O(1) on
  hot paths. Relations between constants go in `const _: () = assert!(..);`.
- **One condition per assertion.** `assert!(a); assert!(b);`, never
  `assert!(a && b)` or `assert!(a || b)`: a failure must say which half
  broke. Write an implication as `if a { assert!(b) }`.
  `scripts/no-compound-assert.sh` (`mise run no-compound-assert`) rejects
  compound assertions in `lio/`.
- **Every loop is bounded.** Where a real bound exists (a capacity, a queue
  depth, the number of states in a state machine), iterate to it and treat
  running past it as `unreachable!`. Where the bound is outside lio (the
  kernel, the caller, the length of a file), say so in a comment and, where
  it means something, assert that each pass makes progress. Never invent a
  cap that a legitimate workload could hit.
- **Qualifiers go last in names**, most significant first: `IOV_COUNT_MAX`,
  `FILE_OFFSET_MAX`, `deadline_ms`, not `MAX_IOV_COUNT`. No new
  abbreviations: `count`, `index`, `length`, `source`, `target`.

Not adopted, deliberately: Tiger's formatting (rustfmt stays at 2 spaces and
80 columns), replacing `usize` (Rust indexes with it), static allocation
(allocation is to become a pluggable interface instead, see above), zero
dependencies, and scripts in the project's own language.

## Testing contract

- When changing `lio::backend::op::Op` fields or semantic wrapper types, update the
  `lio-test` backend contract macro as well as `lio` unit/integration tests.
  `cargo test -p lio --lib` is not sufficient; run `mise run test` to compile
  integration tests and doctests that instantiate raw `Op` values.
- Core bookkeeping is tested without I/O through `lio::backend::testing`
  (`ScriptedBackend`, `Checked`). Tests that need a real backend are marked
  `#[cfg_attr(miri, ignore = "needs a real backend")]`; `mise run miri`
  (`scripts/test-miri.sh`) runs the rest under Miri. That run is nightly
  (`.github/workflows/deep.yaml`).
- WASI: `mise run wasi` runs what builds for `wasm32-wasip3` under wasmtime
  (`scripts/test-wasi.sh`): the library tests, the integration tests that do
  not build fixtures from std descriptors, and the WASI examples. The
  `lio-wasi` examples do their I/O through `lio-wasi` alone: no `std::io`
  (so no `println!`; use `examples/common`) and no direct `wasip3` use. The
  script rejects either. The WASI backend's own tests are in
  `backend/impls/wasi/tests.rs`; the shared contract macro cannot run there,
  because a WASI resource is not a descriptor std can make or inspect. That target does not unwind, so a test
  that catches a panic carries
  `#[cfg_attr(not(panic = "unwind"), ignore = "catches a panic")]`.
  It has no threads either: a test that spawns one, or blocks waiting to
  be woken, carries
  `#[cfg_attr(target_family = "wasm", ignore = "blocks a thread")]`.
- Search sizes: `PROPTEST_CASES` (model tests) and `LIO_LIFECYCLE_DEPTH`
  (lifecycle enumeration). CI runs them small on PRs (`mise run test`) and
  large nightly (`mise run search` in `.github/workflows/deep.yaml`), along
  with every cargo-mutants mutant of the files `.cargo/mutants.toml` lists
  (`mise run mutants`). A surviving mutant in a PR's diff fails CI
  (`mise run mutants-diff`): add a test that kills it.
