# Project notes for lio

## Design philosophy

`lio` is **pure bookkeeping**. Its job is to track operations, manage buffers, route
completions, and provide type-safe abstractions — nothing more.

- **All actual I/O** (syscalls, kernel submissions, polling) belongs in `IoBackend`
  implementations (`backend/impls/`). The core `IoBackend` trait stays minimal
  (6 lifecycle methods: `init`/`init_in`, `resource_close`, `attempt`, `start`,
  `cancel`, `wait`) plus opt-in capability sub-traits (`DirectFdBackend`,
  `ChainBackend`, `MultishotBackend`, `BufRingBackend`). `Op` in
  `backend/op.rs` is pure cross-platform data carrying `OpFd` (`Os(Resource)` or
  opaque `Direct(FixedSlot)`) on descriptor-target ops and zero backend-specific
  variants.
- **Explicit backend configuration:** `IoUringConfig::new()` and
  `PollerConfig::new()` default to non-blocking, non-spinning execution.
  Workload-tuned modes (`IoUringConfig::throughput()`,
  `PollerConfig::low_latency()`) are opt-in.
- **No `libc`**, no `windows-sys`, no `cfg(target_os)` conditional code shall appear
  outside of a backend implementation crate. The main `lio` crate must be
  platform-independent.
- **Pluggable allocation:** core driver bookkeeping, arenas (`lio::alloc::Arena`),
  and backend tables route through Rust's `std::alloc::Allocator` via
  `Lio::with_allocator` / `Lio::new_with_allocator`.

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

`lio` follows TigerBeetle's Tiger Style, all of it:
[docs/TIGER_STYLE.md](docs/TIGER_STYLE.md). Read it before writing code
here. It is the original, unedited, copied from TigerBeetle at commit
`0aeb306561365e21b97775c729bfc439f6c16d72` under the Apache License 2.0
([docs/TIGER_STYLE.LICENSE](docs/TIGER_STYLE.LICENSE)); do not edit it.

The only parts that do not apply are the ones about Zig itself, listed
below. Everything else binds new and changed code, read in Rust terms.
Existing code that falls short is brought up to it as it is touched; the
known gaps are listed at the end.

### Does not apply (Zig only)

- The Zig toolchain: `zig fmt`, `zig build`, and writing scripts in Zig.
  Read them as `cargo fmt`, `cargo`, and scripts in Rust.
- Zig syntax in the examples: `@This()` at the end of a struct's types,
  `defer` placement, `@prefetch`, `!T` and `?T`.
- Acronym capitalization (`VSRState`): Rust's naming lints want
  `VsrState`, and the compiler wins.

### In Rust terms

- **Assertions:** `assert!`, `assert_eq!`, `assert_ne!`, never
  `debug_assert!`. Compile-time assertions are
  `const _: () = assert!(..);`. One condition per assertion; an
  implication is `if a { assert!(b) }`. Assertions are for programmer
  errors; anything the OS, a caller or a peer can cause is a handled
  error. Keep them O(1) on hot paths.
- **Function length:** at most 70 lines. Split by pushing `if`s up and
  `for`s down; name a helper that serves one function after it
  (`submit` -> `submit_read`).
- **Bounded loops:** iterate to a real bound (a capacity, a queue depth,
  the number of states) and treat running past it as `unreachable!`.
  Where the bound is outside lio (the kernel, the caller, a file's
  length), say so in a comment and assert progress where it means
  something. Never invent a cap a legitimate workload could hit.
- **Explicitly sized types:** `u32`/`u64` for counts, sizes, offsets and
  ids that are stored or passed around. `usize` only where Rust demands it
  (indexing, slice lengths), converted at that boundary.
- **Static allocation:** allocate at startup, sized by explicit limits
  (the driver's capacity); nothing allocates per operation after that.
  The pluggable allocator (see Design philosophy) is how lio gets there.
- **Passing large values:** a value over 16 bytes that is not meant to
  be copied is passed as `&T`.
- **Division:** show intent: `assert_eq!(a % b, 0)` before an exact
  division, `/` for floor, `div_ceil` for ceiling.
- **Dependencies:** none new. `libc` and `windows-sys` are the OS
  interface, as Zig's std is for TigerBeetle.
- **Scripts:** in Rust, not shell.
- **Formatting:** 4-space indent, 100 columns, through `rustfmt.toml`.

### Enforced by CI

- `clippy::too_many_lines` is denied in `lio` at 70 (`clippy.toml`).
- `scripts/no-compound-assert.sh` (`mise run no-compound-assert`) rejects
  `assert!(a && b)` and `assert!(a || b)` in `lio/`.
- `scripts/no-debug-assert.sh` rejects `debug_assert!`.

### Known gaps in existing code

- `rustfmt.toml` is still 2 spaces and 80 columns.
- Assertions: the core (slot pool, op table, store, registration, timer
  wheel, driver, api layer) has had an assertion pass; the rest of the
  crate is well under two per function.
- `usize` is used for counts and lengths throughout.
- Some high-level operations still allocate after startup.
- The scripts in `scripts/` are shell.
- Not yet audited: options structs for arguments that can be mixed up,
  callbacks last, `index`/`count`/`size` naming, comment style, and
  splitting compound conditions outside assertions.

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
