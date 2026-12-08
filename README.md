# lio

`lio` is a low-level I/O project centered on explicit control.

The main crate exposes syscall-shaped, non-blocking operations without imposing
an executor or runtime model. Instead of hiding submission and completion behind
a framework, `lio` lets the caller decide how work is driven, how completions
are consumed, and which backend is used underneath.

This repository contains:

- `lio-core`: the zero-dependency, OS-independent `#![no_std]` bookkeeping and state-machine core
- `lio-backends`: platform `IoBackend` implementations (`IoUring`, `Poller`, `Iocp`, `Wasi`) over `lio-core`
- `lio`: the main cross-platform I/O crate (`std` extensions, C FFI, and re-exported `lio-backends` over `lio-core`)
- `lio-uring`: the Linux `io_uring` backend crate
- `lio-wasi`: the WASI (`wasm32-wasip3`) backend crate
- `lio-tls`: TLS support built on `lio`
- `lio-dns`: DNS resolution built on `lio`
- `lio-test`: shared backend contract tests and test helpers
- `xtask`: workspace automation and CI task runner (`cargo xtask`)

The project is still evolving, but the direction is stable: stay low-level,
preserve explicit ownership and control, and keep the abstraction close to the
operating system.

## Documentation

- API docs: [docs.rs/lio](https://docs.rs/lio)
- Crate: [crates.io/crates/lio](https://crates.io/crates/lio)

## License

MIT.
