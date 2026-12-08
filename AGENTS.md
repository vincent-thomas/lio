# Project notes for lio

## Design philosophy

`lio-core` is **pure bookkeeping**. Its job is to track operations, manage buffers, route
completions, and provide type-safe abstractions — nothing more.

- **`lio-core` has zero dependencies, zero features, and zero OS/`std` coupling.** It is
  unconditionally `#![no_std]` (`core` + `extern crate alloc`), implements zero OS or
  `std` traits, uses zero `core::sync::atomic` primitives, and contains zero references to
  `alloc::alloc::Global` (`__rust_alloc` / `__rust_dealloc` / `__rust_realloc` must never
  appear in `liblio_core.rlib`).
- **All actual I/O** (syscalls, kernel submissions, polling) belongs in `lio-backends`
  (`lio-backends/src/`, re-exported as `lio::backend::impls` when `backend_impls` is
  enabled). The `IoBackend` trait and `SysOp` data types in `lio-core/src/backend/sys.rs`
  define the contract surface; they hold data, not platform code.
- **No `libc`**, no `windows-sys`, no `cfg(target_os)` or `cfg(unix)` conditional code
  shall appear in `lio-core`; `lio` itself carries no direct `lio-uring`, `lio-wasi`, or
  `windows-sys` dependency (and enables `libc` only under `unstable_ffi`).
- **Allocation** routes strictly through `AllocHandle` (`StaticAlloc<A>`, `AllocRc`,
  `AllocDeque`), allowing custom `core::alloc::Allocator` backends for drivers and
  operations; `lio::alloc::global()` lives in `lio`, never `lio-core`.

### Platform-specific code boundary

`lio-core` is completely OS-agnostic, and `lio` isolates OS and `std` bridges into
explicit extension traits and `backend/impls/`:

- `Handle`, `DirHandle`, and zero-alloc move-only `SendHandle` in `lio-core` store opaque
  `RawHandle` / `FixedSlot` values and trait-free close hooks (`RawCloseFn`). `lio` adds
  `Arc`-backed `SharedHandle` (`HandleSharedExt`) and `std` descriptor/handle conversions
  (`HandleOsExt`) backed by `lio_backends::raw`. On WASI the raw value is an id in the
  WASI backend's resource table, not an OS descriptor.
- `OsPath` (`lio::path`), `CPathStdExt`, `ErrorStdExt`, `LioOsExt`, `IoGlobalExt`, and
  `IoStdExt` (`MpscSender`) bridge `std` types in `lio` without adding OS or `std` trait
  impls to `lio-core`.
- Unit-test fixtures for OS backends live inside `lio-backends/src/` or `lio/tests/`.

New code must keep it that way: OS primitives and `std` bridges belong in `lio`, while
`lio-core` stays pure `#![no_std]` data and state machines.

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

- `mise run static` runs fast workspace-wide checks on Linux: `cargo fmt --check` (across workspace and `lio-wasi-host`), `scripts/check-asserts.sh` (no `debug_assert!`, no compound `assert!` in `lio-core/`, `lio-backends/`, `lio/`), and `cargo deny`.
- `mise run core` runs `lio-core` purity (`scripts/check-core.sh`: zero-dep/zero-feature/zero-OS purity, zero `__rust_alloc` / `__rust_dealloc` / `__rust_realloc` symbols, and `lio` `#![no_std]` feature isolation), `cargo doc -p lio-core`, and `lio-core` unit + doctests (PR-gated on `lio-core` changes).
- `mise run os` runs per-OS checks (`lio-backends`, `lio`, and `lio-uring` on Linux) across Linux, macOS, and Windows; `mise run workspace` runs Linux-only full-workspace check, `check-clean.sh`, clippy, rustdoc, and `lio-tls`/`lio-dns`/`lio-test` tests.
- `clippy::too_many_lines` is denied in `lio-core`, `lio-backends`, and `lio` at 70 (`clippy.toml`).

### Known gaps in existing code

- `rustfmt.toml` is still 2 spaces and 80 columns.
- Assertions: the core (`slab`, `alloc`, `driver`, `model`, `sync`, `chain`,
  timer wheel, `backend::checked`) has had an assertion pass; parts of the
  higher layers remain under two per function.
- `usize` is still used for some counts and lengths.
- The scripts in `scripts/` are shell.
- Not yet audited: options structs for arguments that can be mixed up,
  callbacks last, `index`/`count`/`size` naming, and splitting compound
  conditions outside assertions.

## Testing contract

- When changing `lio::backend::sys::SysOp` variants or semantic wrapper types, update
  the `lio-test` backend contract macro as well as `lio` unit/integration tests.
  `cargo test -p lio --lib` is not sufficient; run `mise run test` to compile
  integration tests and doctests that instantiate raw `SysOp` values.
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
  (lifecycle enumeration). Nightly (`.github/workflows/deep.yaml`) runs Miri
  and every cargo-mutants mutant of the files `.cargo/mutants.toml` lists
  (`mise run mutants`). A surviving mutant in a PR's diff fails CI
  (`mise run mutants -- --diff`): add a test that kills it.
