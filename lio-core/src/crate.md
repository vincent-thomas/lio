Zero-dependency, OS-independent `#![no_std]` asynchronous I/O engine and state-machine core.

`lio-core` owns `lio`'s driver, slab, timer wheel, linear-`Cx` state-machine model, concurrency and batching combinators, [`IoBackend`](backend::IoBackend) contract, and syscall-shaped [`api`] operations without depending on an operating system, `std`, atomics, or `alloc::alloc::Global`. Integrations with Rust's `alloc` crate (`Vec`, `Box`, `String`, `CString`) are gated behind the default-enabled `alloc` feature.

Every dynamic allocation inside `lio-core` routes explicitly through [`alloc::AllocHandle`] (for example via [`alloc::StaticAlloc`]). Root operations start unbound ([`Io<M>`]) and must be bound to an explicit [`Lio`] driver with [`.with_lio(&lio)`](Io::with_lio) before launching via [`.when_done`](Io::when_done), [`.send_local`](Io::send_local), [`.send_with`](Io::send_with), or `.await`.

```rust
use std::alloc::System;
use lio_core::alloc::StaticAlloc;
use lio_core::api;
use lio_core::backend::Checked;
use lio_core::backend::testing::ScriptedBackend;
use lio_core::{Lio, LioConfig};

static ALLOC: StaticAlloc<System> = StaticAlloc::new(System);

let alloc = ALLOC.handle();
let backend = ScriptedBackend::auto_in(Ok(0), alloc.clone());

let lio = Lio::new_with_config(
  Checked::new(backend),
  LioConfig::with_capacity(16),
  alloc,
)
.unwrap();

let rx = api::nop().with_lio(&lio).send_local();
rx.recv().unwrap().unwrap();
```
