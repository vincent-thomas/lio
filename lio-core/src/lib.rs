#![no_std]
#![cfg_attr(kani, feature(allocator_api))]
#![cfg_attr(verus_keep_ghost, feature(proc_macro_hygiene))]
#![cfg_attr(
  test,
  allow(
    clippy::items_after_statements,
    clippy::assert_is_empty,
    clippy::similar_names,
    clippy::option_if_let_else,
    clippy::redundant_pub_crate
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
#![doc = include_str!("crate.md")]

#[cfg(any(feature = "alloc", test))]
extern crate alloc as alloc_crate;
#[cfg(test)]
extern crate std;

#[macro_use]
mod macros;

#[cfg_attr(verus_keep_ghost, verifier::external)]
pub mod alloc;
pub mod api;
pub mod backend;
#[cfg_attr(verus_keep_ghost, verifier::external)]
pub mod buf;
#[cfg_attr(verus_keep_ghost, verifier::external)]
pub mod chain;
mod chain_state;
mod driver;
mod error;
mod handle;
pub mod model;
pub(crate) mod slab;
mod slab_state;
#[cfg_attr(verus_keep_ghost, verifier::external)]
pub mod sync;
mod sync_state;
pub mod time;
pub(crate) mod verus_vec;

pub use buf::{BufResult, IoBuf, IoBufMut};
pub use driver::{Full, Lio, LioConfig};
pub use error::{Error, ErrorKind, Reason, Result};
pub use handle::{
  AsDirHandle, AsHandle, DirHandle, FromHandle, Handle, IntoHandle, SendHandle,
};
pub use model::io::{Io, IoStream, LocalReceiver, Sender, Task};
