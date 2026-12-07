Manually driven, `#![no_std]`-core asynchronous I/O engine.

`lio` separates **describing** I/O work from **driving** the kernel and **consuming** completions. [`Lio`] is a single-threaded, thread-per-core driver that owns an [`IoBackend`](backend::IoBackend) (`io_uring` on Linux, `kqueue` on macOS/BSD, `epoll` fallback, IOCP on Windows, WASI 0.3 on `wasm32-wasip3`), pre-allocated operation and task slabs, and a hierarchical timer wheel.

Nothing runs in the background: operations make progress only when you call [`Lio::try_run`], [`Lio::run`], or [`Lio::run_timeout`].

## Quick start

Every operation in [`api`], [`io`], [`fs`], and [`net`] returns an unbound [`Io<M>`] (or [`IoStream<S>`]). Bind it to a driver explicitly with [`.with_lio(&lio)`](Io::with_lio) — or install a thread-local driver with [`install_global`] and call [`.on_global()`](IoGlobalExt::on_global) — then consume it in whichever style fits the caller:

- **`.await`** — implements [`IntoFuture`](core::future::IntoFuture) for any executor (or manual `poll` loop) without coupling to a specific async runtime.
- **[`.when_done(cb)`](Io::when_done)** — runs `cb(output)` on the driver thread and returns a [`Task`] handle (dropping [`Task`] detaches; [`Task::cancel`] cancels).
- **[`.send_local()`](Io::send_local) / [`.send()`](IoStdExt::send) / [`.send_with(tx)`](Io::send_with)** — delivers completion to a thread-local [`LocalReceiver`], a cross-thread [`Receiver`], or any custom [`Sender`].

```rust
use core::cell::Cell;
use core::time::Duration;
use std::rc::Rc;
use lio::{Lio, LioOsExt, api};

let lio = Lio::new(64).unwrap();
let done = Rc::new(Cell::new(false));
let flag = done.clone();

let _task = api::nop()
  .with_lio(&lio)
  .when_done(move |res| {
    res.unwrap();
    flag.set(true);
  });

while !done.get() {
  lio.run_timeout(Duration::from_millis(10)).unwrap();
}
```

## Core concepts

### Ownership: [`Handle`] and [`IoBuf`] / [`IoBufMut`]

Two ownership rules keep in-flight kernel DMA safe even when operations are cancelled or dropped mid-flight:

1. **Unified `!Send` [`Handle`]:** Wraps either an OS descriptor (`fd` / `HANDLE`) or a driver-managed ring slot ([`FixedSlot`](backend::FixedSlot), such as `io_uring` `IOSQE_FIXED_FILE`) behind non-atomic reference counting in the driver's allocator. High-level types (`fs::File`, `net::TcpStream`, `net::UdpSocket`) use [`Handle`] transparently without separate `*_direct` APIs. Use [`DirHandle`] (`DirHandle::cwd()`) for `*at` path operations, [`SendHandle`] (`Send`, zero-alloc move-only) or [`SharedHandle`] (`Arc`-backed `Clone + Send`) to transfer an OS handle across threads, and [`HandleOsExt`] to bridge `std` descriptors and handles.
2. **Move-in, move-back buffers:** Read and write operations take ownership of buffers implementing [`IoBuf`] or [`IoBufMut`] (`Vec<u8>`, `Box<[u8]>`, `[u8; N]`, [`Slice`](buf::Slice) / [`SliceMut`](buf::SliceMut), or tuples/arrays/`Vec`s of buffers for vectored I/O) and return `(Result<usize>, B)` ([`BufResult`]) when the kernel finishes touching the memory.

### State machines: [`OpModel`](model::OpModel), linear [`Cx`](model::Cx), and [`op_states!`]

Every leaf syscall and multi-step workflow implements [`OpModel`](model::OpModel):

```rust,ignore
pub trait OpModel {
  type Item;
  fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Item>;
}
```

[`Cx<'a>`](model::Cx) is move-only (`!Copy`, `!Clone`). Polling a child either consumes `cx` into [`Step::Pending(Parked<'a>)`](model::Step::Pending) (proving at compile time that the caller registered at most one active waiter for this turn) or hands `cx` back inside [`Step::Done(value, cx)`](model::Step::Done) so the next step can run immediately in the same turn.

Sequential state machines use [`op_states!`] and [`ready!`] / [`try_ready!`], which rebind `cx` automatically and size the generated state enum to the largest single step rather than the sum of all steps:

```rust
use core::time::Duration;
use lio::{Io, Lio, LioOsExt, api::{self, ops::Sleep}, op_states, ready};

op_states! {
  struct TwoSleeps(TwoSleepsState) -> u32 {
    fields {
      value: u32,
    }
    steps(me, cx) {
      First(op: Io<Sleep>) -> Second => {
        ready!(cx, op).unwrap();
        api::sleep(Duration::ZERO)
      }
      Second(op: Io<Sleep>) => {
        ready!(cx, op).unwrap();
        me.value + 1
      }
    }
  }
}

let lio = Lio::new(16).unwrap();
let rx = Io::new(TwoSleeps::from_parts(
  TwoSleepsState::First(api::sleep(Duration::ZERO)),
  41,
))
.with_lio(&lio)
.send_local();

assert_eq!(rx.recv().unwrap(), 42);
```

### Concurrency, batching, and atomic cancellation

- **[`sync::join`] / [`join!`]:** Polls `2..=8` models concurrently and drives **all** arms to completion so no arm's partial progress or owned buffer is silently discarded.
- **[`sync::select`] / [`select!`] / [`sync::select_stream`]:** Polls `2..=8` `&mut Option<M>` arms in one turn, clears the winning slot to `None`, and leaves losing arms intact in their `Option` slots for the next turn or explicit cancellation.
- **[`sync::Group`]:** Dynamic `0..N` concurrent child models as an [`OpStream`](model::OpStream) with $O(1)$ intrusive wakeup per completion and structured cancellation of remaining children on drop.
- **[`sync::batch`] & [`chain::chain`]:** [`sync::batch`] submits independent leaf operations in a single backend batch; [`chain::chain`] links dependent operations (`IOSQE_IO_LINK` / `IOSQE_IO_HARDLINK` + ring-local fixed descriptors via [`ChainGlobalExt::with_handle`](chain::ChainGlobalExt::with_handle) on `io_uring`, with transparent sequential fallback elsewhere).
- **Atomic timeouts and cancellation ([`model::Atomic`]):** `.timeout(dur)` and `.cancel()` exist **only** on single-syscall [`Atomic`](model::Atomic) leaves (and `.step_timeout(dur)` per step on [`chain::chain`]), never on arbitrary multi-step state machines. Calling `.cancel()` requests kernel cancellation while keeping the operation's slot alive so the next poll still returns `(Err(Cancelled) | Ok(n), buf)` with the buffer and any raced bytes intact.

## Crate layout and feature flags

`lio` re-exports [`lio_core`] and [`lio_backends`] (as [`backend::impls`]), adding [`alloc::global`], [`LioOsExt`], [`install_global`] / [`IoGlobalExt`], [`HandleOsExt`], [`SharedHandle`], [`ErrorStdExt`], [`OsPath`] / [`path`], [`IoStdExt`] / [`MpscSender`], and the `unstable_ffi` C ABI. Root items (`lio::*`) cover the driver, handles, execution & completion wrappers, buffer traits, and [`Error`] / [`Result`]. Everything else lives in a single canonical module:

| Module | Purpose | Feature |
|---|---|---|
| [`api`] | Syscall-shaped leaf operations (`read_at`, `write_at`, `openat`, `send`, `recv`, `local_addr`, `sleep`, …) and [`api::ops`] models | Core |
| [`io`] | Multi-step byte-stream helpers (`read_exact`, `write_all`, `copy`) | Core |
| [`fs`] | [`fs::File`], [`fs::OpenOptions`], [`fs::ReadDir`], `read_to_string` ([`fs::AllocString`]), `write`, `remove_dir_all` | `high` (always present in `lio-core`) |
| [`net`] | [`net::Socket`], [`net::TcpListener`], [`net::TcpStream`], [`net::UdpSocket`], [`net::UnixStream`] | `high` (always present in `lio-core`) |
| [`sync`] | [`sync::join`], [`sync::select`], [`sync::Group`], [`sync::batch`] | Core |
| [`chain`] | [`chain::chain`], [`chain::ChainBuilder`], linked SQEs & sequential fallback | Core |
| [`buf`] | [`IoBuf`], [`IoBufMut`], [`buf::IoBytes`], [`buf::Slice`], [`buf::SliceMut`], [`buf::RecvBuf`] | Core |
| [`model`] | [`model::OpModel`], [`model::OpStream`], [`model::Cx`], [`model::Step`], [`model::Next`], [`model::Atomic`] | Core |
| [`time`] | Monotonic [`time::Instant`] and simulated-time controls ([`time::pause`], [`time::resume`], [`time::advance`]) | Core |
| [`backend`] | [`backend::IoBackend`], [`backend::Checked`], [`backend::SysOp`], OS [`backend::impls`] | Core (`impls` requires `backend_impls`, default) |
| [`alloc`] | [`alloc::AllocHandle`] and [`alloc::StaticAlloc`] over `core::alloc::Allocator` (plus [`alloc::global`] under `std`) | Core |
| `ffi` | C ABI (`lio_t`) | `unstable_ffi` |

Depend directly on `lio-core` (or disable `lio`'s default features with `default-features = false`) for a pure `#![no_std]` build with zero OS dependencies and zero global-allocator references.
