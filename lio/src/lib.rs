#![cfg_attr(all(not(feature = "std"), not(test)), no_std)]
#![cfg_attr(kani, feature(allocator_api))]
#![cfg_attr(
  test,
  allow(
    clippy::items_after_statements,
    clippy::option_if_let_else,
    clippy::significant_drop_in_scrutinee
  )
)]
#![allow(private_bounds, private_interfaces)]
#![forbid(clippy::unwrap_used, clippy::expect_used)]
#![deny(
  clippy::unnecessary_safety_comment,
  clippy::unsafe_removed_from_name,
  clippy::unnecessary_safety_doc,
  clippy::not_unsafe_ptr_arg_deref,
  clippy::undocumented_unsafe_blocks,
  clippy::too_many_lines
)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![doc = include_str!("crate.md")]

extern crate alloc as alloc_crate;
extern crate self as lio;

#[macro_use]
mod macros;

pub mod alloc;
pub mod backend;
pub mod chain;
mod driver;
mod error;
#[cfg(all(unix, feature = "unstable_ffi"))]
pub mod ffi;
pub mod fs;
mod handle;
mod handle_os;
pub mod io;
mod io_ext;
pub mod net;
mod path;

pub use lio_core::{api, buf, model, sync, time};

pub use driver::LioOsExt;
#[cfg(feature = "std")]
pub use driver::{
  GlobalLioGuard, IoGlobalExt, IoStreamGlobalExt, install_global,
  uninstall_global,
};
#[cfg(feature = "std")]
pub use error::{ErrorKindStdExt, ErrorStdExt};
#[cfg(feature = "std")]
pub use handle::{HandleSharedExt, SharedHandle};
#[cfg(all(
  feature = "backend_impls",
  any(unix, windows, target_os = "wasi")
))]
pub use handle_os::HandleOsExt;
#[cfg(feature = "std")]
pub use io_ext::{
  IoStdExt, IoStreamStdExt, MpscSender, Receiver, StreamReceiver, mpsc_sender,
};
pub use lio_core::{
  AsDirHandle, AsHandle, BufResult, DirHandle, Error, ErrorKind, FromHandle,
  Full, Handle, IntoHandle, Io, IoBuf, IoBufMut, IoStream, Lio, LioConfig,
  LocalReceiver, Reason, Result, SendHandle, Sender, Task, join, op_states,
  ready, ready_in_stream, ready_next, select, try_ok, try_ready,
};
#[cfg(feature = "std")]
pub use path::{CPathStdExt, OsPath, UnixAddrStdExt, path};
