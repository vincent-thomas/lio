#![allow(private_bounds)]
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

extern crate self as lio;

#[macro_use]
mod macros;

#[cfg(feature = "unstable_ffi")]
pub mod ffi;

pub mod alloc;
pub mod buf;
pub mod chain;
#[cfg(feature = "high")]
pub mod fs;
pub mod io;
pub mod model;
#[cfg(feature = "high")]
pub mod net;
pub mod time;

pub use buf::{
  BufResult, Initialized, IoBuf, IoBufMut, IoBufMutVec, IoBufVec, IoSlicesMut,
  RecvBuf,
};

mod registration;
mod slab;

pub mod backend;

pub mod api;

#[path = "lio.rs"]
mod driver;
pub use driver::{GlobalLioGuard, Lio, install_global, uninstall_global};
