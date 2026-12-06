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

extern crate alloc as alloc_crate;
extern crate self as lio;

#[macro_use]
mod macros;

pub mod alloc;
pub mod api;
pub mod backend;
pub mod buf;
pub mod chain;
pub mod driver;
pub mod error;
#[cfg(feature = "unstable_ffi")]
pub mod ffi;
#[cfg(feature = "high")]
pub mod fs;
pub mod handle;
pub mod io;
pub mod model;
#[cfg(feature = "high")]
pub mod net;
pub(crate) mod slab;
pub mod sync;
pub mod time;

pub use backend::sys::{CPath, IntoPath, NetAddr};
pub use buf::{
  BufResult, BufScratch, BufSlice, BufSliceMut, InlineScratch, IoBuf, IoBufMut,
  IoBytes, IoBytesMut, RecvBuf, ScratchVec, Slice, SliceMut,
};
pub use chain::{
  Chain, ChainBuilder, ChainHandleOut, ChainOp, ChainOutcome, StepRun,
  StepRunOf, StepSpec, chain,
};
pub use driver::{Full, Lio, LioConfig};
#[cfg(feature = "std")]
pub use driver::{GlobalLioGuard, install_global, uninstall_global};
pub use error::{Error, ErrorKind, Reason, Result};
pub use handle::{
  AsDirHandle, AsHandle, DirHandle, FixedSlot, FromHandle, Handle, IntoHandle,
  OpTarget, RawCloseFn, RawHandle, SharedHandle,
};
pub use model::{
  Atomic, Cx, DefaultDriver, Interval, Io, IoFuture, IoStream, Items, Leaf,
  LocalReceiver, LocalWaker, Next, OpModel, OpStream, Parked, Sender, Sleep,
  Step, Task, Timed, Transition,
};
#[cfg(feature = "std")]
pub use model::{Receiver, StreamReceiver};
pub use sync::{
  Batch, Branch3, Branch4, Branch5, Branch6, Branch7, Branch8, Either, Group,
  IntoLeaf, Join, Select, SelectArm, StreamSelect, batch, join, select,
  select_stream,
};
pub use time::Instant;

#[inline]
pub const fn sleep(duration: core::time::Duration) -> Io<Sleep> {
  Io::new(Sleep::new(duration))
}

#[inline]
pub const fn interval(period: core::time::Duration) -> IoStream<Interval> {
  IoStream::new(Interval::new(period))
}
