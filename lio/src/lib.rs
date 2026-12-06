#![cfg_attr(all(not(feature = "std"), not(test)), no_std)]
#![allow(private_bounds, private_interfaces)]
#![deny(
  clippy::unnecessary_safety_comment,
  clippy::unsafe_removed_from_name,
  clippy::unnecessary_safety_doc,
  clippy::not_unsafe_ptr_arg_deref,
  clippy::undocumented_unsafe_blocks,
  clippy::unwrap_used,
  clippy::expect_used,
  clippy::too_many_lines
)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![doc = include_str!("crate.md")]

extern crate alloc as alloc_crate;
extern crate self as lio;

#[macro_use]
mod macros;

pub mod alloc;
pub mod api;
pub mod backend;
pub mod buf;
pub mod chain;
mod driver;
mod error;
#[cfg(feature = "unstable_ffi")]
pub mod ffi;
#[cfg(feature = "high")]
pub mod fs;
mod handle;
pub mod io;
pub mod model;
#[cfg(feature = "high")]
pub mod net;
pub(crate) mod slab;
pub mod sync;
pub mod time;

pub use buf::{BufResult, IoBuf, IoBufMut};
pub use driver::{Full, Lio, LioConfig};
#[cfg(feature = "std")]
pub use driver::{GlobalLioGuard, install_global, uninstall_global};
pub use error::{Error, ErrorKind, Reason, Result};
pub use handle::{
  AsDirHandle, AsHandle, DirHandle, FromHandle, Handle, IntoHandle,
  SharedHandle,
};
pub use model::io::{Io, IoStream, LocalReceiver, Sender, Task};
#[cfg(feature = "std")]
pub use model::io::{Receiver, StreamReceiver};
