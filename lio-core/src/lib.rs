#![no_std]
#![cfg_attr(feature = "anneal", feature(allocator_api))]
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
#![cfg_attr(not(feature = "anneal"), doc = include_str!("crate.md"))]

extern crate alloc as alloc_crate;
#[cfg(test)]
extern crate std;

#[macro_use]
mod macros;

pub mod alloc;
pub mod api;
pub mod backend;
pub mod buf;
pub mod chain;
mod driver;
mod error;
pub mod fs;
mod handle;
pub mod io;
pub mod model;
pub mod net;
pub(crate) mod slab;
pub mod sync;
pub mod time;

pub use buf::{BufResult, IoBuf, IoBufMut};
pub use driver::{Full, Lio, LioConfig};
pub use error::{Error, ErrorKind, Reason, Result};
pub use handle::{
  AsDirHandle, AsHandle, DirHandle, FromHandle, Handle, IntoHandle, SendHandle,
};
pub use model::io::{Io, IoStream, LocalReceiver, Sender, Task};
