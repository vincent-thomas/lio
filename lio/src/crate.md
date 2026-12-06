Manually driven, `#![no_std]`-core asynchronous I/O engine.

`lio` separates **describing** I/O work from **driving** the kernel and **consuming** completions. [`Lio`] is a single-threaded, thread-per-core driver that owns an [`IoBackend`](backend::IoBackend) (`io_uring` on Linux, `kqueue` on macOS/BSD, `epoll` fallback, IOCP on Windows, WASI 0.3 on `wasm32-wasip3`), pre-allocated operation and task slabs, and a hierarchical timer wheel.

Nothing runs in the background: operations make progress only when you call [`Lio::try_run`], [`Lio::run`], or [`Lio::run_timeout`].

## Quick start

Every operation in [`api`], [`io`], [`fs`], and [`net`] returns an [`Io<M>`] (or [`IoStream<S>`]). Bind it to a driver explicitly with [`.with_lio(&lio)`](Io::with_lio) or scope-install a thread-local default with [`install_global`], then consume it in whichever style fits the caller:

- **`.await`** — implements [`IntoFuture`](core::future::IntoFuture) for any executor (or manual `poll` loop) without coupling to a specific async runtime.
- **[`.when_done(cb)`](Io::when_done)** — runs `cb(output)` on the driver thread and returns a [`Task`] handle (dropping [`Task`] detaches; [`Task::cancel`] cancels).
- **[`.send_local()`](Io::send_local) / [`.send()`](Io::send) / [`.send_with(tx)`](Io::send_with)** — delivers completion to a thread-local [`LocalReceiver`], a cross-thread [`Receiver`], or any custom [`Sender`].

```rust
use core::cell::Cell;
use core::time::Duration;
use std::rc::Rc;
use lio::{Lio, api};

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

1. **Unified `!Send` [`Handle`]:** Wraps either an OS descriptor (`fd` / `HANDLE`) or a driver-managed ring slot ([`FixedSlot`](handle::FixedSlot), such as `io_uring` `IOSQE_FIXED_FILE`) behind non-atomic reference counting in the driver's allocator. High-level types (`fs::File`, `net::TcpStream`, `net::UdpSocket`) use [`Handle`] transparently without separate `*_direct` APIs. Use [`DirHandle`] (`DirHandle::cwd()`) for `*at` path operations and [`SharedHandle`] (`Send`) to transfer an OS handle across threads.
2. **Move-in, move-back buffers:** Read and write operations take ownership of buffers implementing [`IoBuf`] or [`IoBufMut`] (`Vec<u8>`, `Box<[u8]>`, `[u8; N]`, [`Slice`](buf::Slice) / [`SliceMut`](buf::SliceMut), or tuples/arrays/`Vec`s of buffers for vectored I/O) and return `(Result<usize>, B)` ([`BufResult`]) when the kernel finishes touching the memory.

### State machines: [`OpModel`], linear [`Cx`], and [`op_states!`]

Every leaf syscall and multi-step workflow implements [`OpModel`]:

```rust,ignore
pub trait OpModel {
  type Item;
  fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Item>;
}
```

[`Cx<'a>`] is move-only (`!Copy`, `!Clone`). Polling a child either consumes `cx` into [`Step::Pending(Parked<'a>)`](Step::Pending) (proving at compile time that the caller registered at most one active waiter for this turn) or hands `cx` back inside [`Step::Done(value, cx)`](Step::Done) so the next step can run immediately in the same turn.

Sequential state machines use [`op_states!`] and [`ready!`] / [`try_ready!`], which rebind `cx` automatically and size the generated state enum to the largest single step rather than the sum of all steps:

```rust
use core::time::Duration;
use lio::{Lio, model::Sleep, op_states, ready};

op_states! {
  struct TwoSleeps(TwoSleepsState) -> u32 {
    fields {
      value: u32,
    }
    steps(me, cx) {
      First(op: Sleep) -> Second => {
        ready!(cx, op).unwrap();
        Sleep::new(Duration::ZERO)
      }
      Second(op: Sleep) => {
        ready!(cx, op).unwrap();
        me.value + 1
      }
    }
  }
}

let lio = Lio::new(16).unwrap();
let rx = lio::Io::new(TwoSleeps::from_parts(
  TwoSleepsState::First(Sleep::new(Duration::ZERO)),
  41,
))
.with_lio(&lio)
.send_local();

assert_eq!(rx.recv().unwrap(), 42);
```

### Concurrency, batching, and atomic cancellation

- **[`join()`]:** Polls `2..=8` models concurrently and drives **all** arms to completion so no arm's partial progress or owned buffer is silently discarded.
- **[`select()`] / [`select_stream`]:** Polls `2..=8` `&mut Option<M>` arms in one turn, clears the winning slot to `None`, and leaves losing arms intact in their `Option` slots for the next turn or explicit cancellation.
- **[`Group`]:** Dynamic `0..N` concurrent child models as an [`OpStream`] with $O(1)$ intrusive wakeup per completion and structured cancellation of remaining children on drop.
- **[`batch`] & [`chain()`]:** [`batch`] submits independent leaf operations in a single backend batch; [`chain()`] links dependent operations (`IOSQE_IO_LINK` / `IOSQE_IO_HARDLINK` + ring-local fixed descriptors via [`ChainBuilder::with_handle`](chain::ChainBuilder::with_handle) on `io_uring`, with transparent sequential fallback elsewhere).
- **Atomic timeouts and cancellation ([`Atomic`]):** `.timeout(dur)` and `.cancel()` exist **only** on single-syscall [`Atomic`] leaves (and `.step_timeout(dur)` per step on [`chain()`]), never on arbitrary multi-step state machines. Calling `.cancel()` requests kernel cancellation while keeping the operation's slot alive so the next poll still returns `(Err(Cancelled) | Ok(n), buf)` with the buffer and any raced bytes intact.

## Modules and feature flags

| Module | Purpose | Feature |
|---|---|---|
| [`driver`] | [`Lio`], [`LioConfig`], bounded capacity (`Full`), global driver installation | Core (`install_global` requires `std`) |
| [`handle`] | [`Handle`], [`DirHandle`], [`SharedHandle`], raw/fixed descriptor types | Core |
| [`model`] | [`OpModel`], [`OpStream`], [`Cx`], [`Io`], [`IoStream`], [`Task`], [`Atomic`] | Core |
| [`buf`] | [`IoBuf`], [`IoBufMut`], vectored [`BufScratch`](buf::BufScratch), [`Slice`](buf::Slice) / [`SliceMut`](buf::SliceMut) | Core |
| [`sync`] | [`join()`], [`select()`], [`Group`], [`batch`] | Core |
| [`chain`](mod@chain) | [`chain()`], [`ChainBuilder`](chain::ChainBuilder), linked SQEs & sequential fallback | Core |
| [`api`] | Syscall-shaped leaf operations (`read_at`, `write_at`, `openat`, `send`, `recv`, …) | Core |
| [`io`] | Stream helpers (`read_exact`, `write_all`, `copy`) | Core |
| [`fs`] | [`fs::File`], [`fs::OpenOptions`], [`fs::ReadDir`], `read_to_string`, `write`, `remove_dir_all` | `high` (default) |
| [`net`] | [`net::Socket`], [`net::TcpListener`], [`net::TcpStream`], [`net::UdpSocket`] | `high` (default) |
| [`backend`] | [`IoBackend`](backend::IoBackend), [`Checked`](backend::Checked), [`ScriptedBackend`](backend::testing::ScriptedBackend), OS [`impls`](backend::impls) | Core (`impls` requires `backend_impls`, default) |
| [`alloc`] | [`AllocHandle`](alloc::AllocHandle) and bump [`Arena`](alloc::Arena) over `core::alloc::Allocator` | Core |
| [`error`] / [`time`] | 8-byte `Copy + Eq` [`Error`] and monotonic [`Instant`] | Core |
| `ffi` | C ABI (`lio_t`) | `unstable_ffi` |

Disable default features (`default-features = false`) for a pure `#![no_std]` + `alloc` build against custom [`IoBackend`](backend::IoBackend) and `Allocator` implementations.
