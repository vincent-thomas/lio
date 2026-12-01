//! Fluent linked-operation chains (`cx.chain()`).
//!
//! A [`Chain`] describes a sequence of I/O operations that run in order and
//! return a single [`Ticket`](crate::model::Ticket) with a flat tuple of step
//! results.
//!
//! - On Linux `io_uring`, the chain lowers to linked SQEs (`IOSQE_IO_LINK` /
//!   `IOSQE_IO_HARDLINK` / `IORING_OP_LINK_TIMEOUT`) and installs newly created
//!   descriptors (`openat`, `accept`, `socket`) directly into ring-local fixed
//!   file slots without touching the POSIX file descriptor table.
//! - On other backends (macOS/BSD kqueue, Windows IOCP, WASI,
//!   [`ScriptedBackend`](crate::backend::testing::ScriptedBackend)), or when
//!   the ring has insufficient free slots, the chain transparently runs
//!   sequentially with identical cancel-on-error and hard-link semantics.
//!
//! # External vs chain-created descriptors
//!
//! - External descriptors are passed by reference (`&Resource`,
//!   `&DirectResource`, `&File`, `&TcpListener`, etc.).
//! - Descriptors created inside the chain (`openat`, `accept`, `socket`) are
//!   bound inside a closure as a move-only [`ChainFd`] token, borrowed as
//!   `&fd` for operations inside the chain, and consumed by value with
//!   [`.close(fd)`](Chain::close) or [`.keep(fd)`](Chain::keep).

use std::cell::Cell;
use std::ffi::CString;
use std::io;
use std::net::SocketAddr;
use std::ptr::NonNull;
use std::rc::Rc;
use std::time::Duration;

use crate::api::op::Completion;
use crate::api::resource::{
  AsDescriptor, Descriptor, DirectResource, Resource,
};
use crate::backend::SubmitHints;
use crate::backend::op::{
  FileMode, FileStat, MsgBuf, MsgBufMut, MsgRecv, MsgSend, Op, OpenFlags,
  RawBuf, RawBufMut, ReadFlags, RecvFlags, SendFlags, ShutdownHow, SockDomain,
  SockProto, SockType, SocketAddrBuf, StatTarget, UnlinkKind, WriteFlags,
  socket_addr_from_buf, socket_addr_into_buf,
};
use crate::driver::WeakLio;
use crate::model::{ChainPoll, Cx, Step, Ticket};
use crate::registration::Regions;
use crate::{BufResult, Initialized, IoBufMutVec, IoBufVec, IoSlicesMut};

// ============================================================================
// Flat tuple accumulation (0..=12 outputs)
// ============================================================================

/// Internal single-element accumulator unwrapped to `T` by [`ChainOutput`].
pub struct One<T>(pub(crate) T);

/// Appends one step's output to the flat output tuple of a [`Chain`].
pub trait TupleAppend<Item> {
  type Output;
  fn append(self, item: Item) -> Self::Output;
}

/// Converts a [`Chain`]'s internal output accumulator into its final user type.
pub trait ChainOutput {
  type Final;
  fn finish(self) -> Self::Final;
}

impl ChainOutput for () {
  type Final = ();
  #[inline]
  fn finish(self) -> Self::Final {}
}

impl<A> ChainOutput for One<A> {
  type Final = A;
  #[inline]
  fn finish(self) -> Self::Final {
    self.0
  }
}

impl<Item> TupleAppend<Item> for () {
  type Output = One<Item>;
  #[inline]
  fn append(self, item: Item) -> Self::Output {
    One(item)
  }
}

impl<A, Item> TupleAppend<Item> for One<A> {
  type Output = (A, Item);
  #[inline]
  fn append(self, item: Item) -> Self::Output {
    (self.0, item)
  }
}

macro_rules! impl_chain_tuples {
  ($(($($t:ident $i:tt),+)),+ $(,)?) => {
    $(
      impl<$($t),+> ChainOutput for ($($t,)+) {
        type Final = ($($t,)+);
        #[inline]
        fn finish(self) -> Self::Final {
          self
        }
      }
    )+
  };
}

macro_rules! impl_tuple_append {
  ($(($($t:ident $i:tt),+)),+ $(,)?) => {
    $(
      impl<$($t),+, Item> TupleAppend<Item> for ($($t,)+) {
        type Output = ($($t,)+ Item);
        #[inline]
        fn append(self, item: Item) -> Self::Output {
          ($(self.$i,)+ item)
        }
      }
    )+
  };
}

impl_chain_tuples!(
  (A 0, B 1),
  (A 0, B 1, C 2),
  (A 0, B 1, C 2, D 3),
  (A 0, B 1, C 2, D 3, E 4),
  (A 0, B 1, C 2, D 3, E 4, F 5),
  (A 0, B 1, C 2, D 3, E 4, F 5, G 6),
  (A 0, B 1, C 2, D 3, E 4, F 5, G 6, H 7),
  (A 0, B 1, C 2, D 3, E 4, F 5, G 6, H 7, I 8),
  (A 0, B 1, C 2, D 3, E 4, F 5, G 6, H 7, I 8, J 9),
  (A 0, B 1, C 2, D 3, E 4, F 5, G 6, H 7, I 8, J 9, K 10),
  (A 0, B 1, C 2, D 3, E 4, F 5, G 6, H 7, I 8, J 9, K 10, L 11),
);

impl_tuple_append!(
  (A 0, B 1),
  (A 0, B 1, C 2),
  (A 0, B 1, C 2, D 3),
  (A 0, B 1, C 2, D 3, E 4),
  (A 0, B 1, C 2, D 3, E 4, F 5),
  (A 0, B 1, C 2, D 3, E 4, F 5, G 6),
  (A 0, B 1, C 2, D 3, E 4, F 5, G 6, H 7),
  (A 0, B 1, C 2, D 3, E 4, F 5, G 6, H 7, I 8),
  (A 0, B 1, C 2, D 3, E 4, F 5, G 6, H 7, I 8, J 9),
  (A 0, B 1, C 2, D 3, E 4, F 5, G 6, H 7, I 8, J 9, K 10),
);

// ============================================================================
// ChainFd, ChainTarget, ChainClose
// ============================================================================

/// A move-only token representing a descriptor created inside a [`Chain`]
/// (`openat`, `accept`, or `socket`).
///
/// Borrow it as `&fd` for operations within the chain, then consume it by
/// value with [`Chain::close`] or [`Chain::keep`]. Using `&fd` after closing
/// or keeping it is a compile-time error. If a closure exits without closing
/// or keeping a `ChainFd`, the chain automatically appends a hard-linked close
/// so no descriptor or fixed-file slot can leak.
#[must_use = "consume a `ChainFd` with `.close(fd)` or `.keep(fd)`"]
pub struct ChainFd {
  id: u16,
}

/// Identifies either an external descriptor or a chain-created [`ChainFd`].
#[derive(Clone, Debug)]
pub enum TargetRef {
  External(Descriptor),
  Chain(u16),
}

/// Trait for descriptors that can be targeted by operations in a [`Chain`].
///
/// Implemented for all external [`AsDescriptor`] types (including [`Resource`],
/// [`DirectResource`], `File`, `TcpSocket`, `TcpListener`, etc.) as well as
/// chain-created [`ChainFd`]s.
pub trait ChainTarget {
  fn to_chain_target(&self) -> TargetRef;
}

impl<T: AsDescriptor + ?Sized> ChainTarget for T {
  #[inline]
  fn to_chain_target(&self) -> TargetRef {
    TargetRef::External(self.to_descriptor())
  }
}

impl ChainTarget for ChainFd {
  #[inline]
  fn to_chain_target(&self) -> TargetRef {
    TargetRef::Chain(self.id)
  }
}

impl ChainTarget for &ChainFd {
  #[inline]
  fn to_chain_target(&self) -> TargetRef {
    TargetRef::Chain(self.id)
  }
}

/// Internal close target accepted by [`Chain::close`].
pub enum CloseTarget {
  Chain(u16),
  Direct(DirectResource),
}

/// Trait for descriptors that can be consumed by [`Chain::close`].
pub trait ChainClose {
  fn into_close_target(self) -> CloseTarget;
}

impl ChainClose for ChainFd {
  #[inline]
  fn into_close_target(self) -> CloseTarget {
    CloseTarget::Chain(self.id)
  }
}

impl ChainClose for DirectResource {
  #[inline]
  fn into_close_target(self) -> CloseTarget {
    CloseTarget::Direct(self)
  }
}

// ============================================================================
// Fixed-file slot lifecycle & error helpers
// ============================================================================

#[derive(Clone, Copy, PartialEq, Eq)]
enum Disposition {
  Open,
  Closed,
  Kept,
}

/// Reference-counted guard for one fixed-file slot created inside a linked
/// `io_uring` chain.
///
/// Every in-flight SQE in the chain that references this slot holds an
/// `Rc<ChainSlotGuard>`, guaranteeing the slot is never closed or recycled
/// while any kernel request still references it.
#[doc(hidden)]
pub struct ChainSlotGuard {
  slot: u32,
  opened: Cell<bool>,
  handled: Cell<bool>,
  open_err: Cell<Option<i32>>,
  lio: WeakLio,
}

impl ChainSlotGuard {
  fn new(slot: u32, lio: WeakLio) -> Rc<Self> {
    Rc::new(Self {
      slot,
      opened: Cell::new(false),
      handled: Cell::new(false),
      open_err: Cell::new(None),
      lio,
    })
  }

  fn record_open(&self, done: &Completion) {
    if done.result() >= 0 {
      self.opened.set(true);
    } else {
      self.open_err.set(done.os_error().raw_os_error());
    }
  }

  fn open_error(&self) -> io::Error {
    match self.open_err.get() {
      Some(code) => io::Error::from_raw_os_error(code),
      None => cancelled_error(),
    }
  }
}

impl Drop for ChainSlotGuard {
  fn drop(&mut self) {
    if self.handled.get() {
      return;
    }
    if let Some(lio) = self.lio.upgrade() {
      if self.opened.get() {
        lio.close_fixed_slot(self.slot);
      } else {
        lio.release_fixed_slot(self.slot);
      }
    }
  }
}

#[inline]
fn cancelled_error() -> io::Error {
  #[cfg(unix)]
  {
    io::Error::from_raw_os_error(libc::ECANCELED)
  }
  #[cfg(not(unix))]
  {
    io::Error::new(io::ErrorKind::Interrupted, "operation cancelled")
  }
}

#[inline]
fn timed_out_error() -> io::Error {
  io::Error::new(io::ErrorKind::TimedOut, "operation timed out")
}

#[inline]
fn is_cancelled_err(err: &io::Error) -> bool {
  #[cfg(unix)]
  if err.raw_os_error() == Some(libc::ECANCELED) {
    return true;
  }
  #[cfg(windows)]
  // `ERROR_OPERATION_ABORTED` (995) from `CancelIoEx`.
  if err.raw_os_error() == Some(995) {
    return true;
  }
  err.kind() == io::ErrorKind::Interrupted
}

#[inline]
fn timeout_fired(res: &io::Result<()>) -> bool {
  match res {
    Ok(()) => true,
    Err(err) => {
      #[cfg(target_os = "linux")]
      if err.raw_os_error() == Some(libc::ETIME) {
        return true;
      }
      err.kind() == io::ErrorKind::TimedOut
    }
  }
}

#[inline]
fn held<T>(value: Option<T>) -> T {
  let Some(value) = value else {
    unreachable!("chain operation memory used twice");
  };
  value
}

#[inline]
fn lend_writable<B: IoBufMutVec, R>(
  buf: &mut B,
  regions: &mut Regions<R>,
  mut region: impl FnMut(NonNull<u8>, usize) -> R,
) {
  let mut writable = IoSlicesMut::new();
  buf.bufs_mut(&mut writable);
  regions.lend(writable.into_iter().map(|lent| {
    let len = lent.len();
    region(NonNull::from(lent).cast(), len)
  }));
}

#[inline]
fn filled<B: IoBufMutVec, R>(
  mut buf: B,
  regions: &Regions<R>,
  done: &Completion,
  parts: impl Fn(&R) -> (*mut u8, usize),
) -> BufResult<usize, B> {
  let result = done.count().inspect(|&written| {
    let mut remaining = written;
    for (i, region) in regions.lent().iter().enumerate() {
      let (ptr, cap) = parts(region);
      buf.commit(i, Initialized::new(ptr, cap, remaining.min(cap)));
      remaining = remaining.saturating_sub(cap);
    }
  });
  (result, buf)
}

/// Resolves a [`TargetRef`] for a linked `io_uring` SQE, returning
/// `(guard_opt, external_opt, raw_fd, fixed_slot)`.
fn resolve_linked(
  target: &TargetRef,
  slots: &[Rc<ChainSlotGuard>],
) -> (Option<Rc<ChainSlotGuard>>, Option<Descriptor>, Resource, Option<u32>) {
  match target {
    TargetRef::Chain(id) => {
      let guard = Rc::clone(&slots[*id as usize]);
      let slot = guard.slot;
      (Some(guard), None, Resource::invalid(), Some(slot))
    }
    TargetRef::External(desc) => {
      let (fd, fixed) = desc.resource_for_op();
      (None, Some(desc.clone()), fd, fixed)
    }
  }
}

/// Resolves a [`TargetRef`] for sequential fallback execution.
fn resolve_seq(target: &TargetRef, fds: &[SeqFd]) -> Option<Descriptor> {
  match target {
    TargetRef::External(desc) => Some(desc.clone()),
    TargetRef::Chain(id) => match &fds[*id as usize] {
      SeqFd::Open(res) => Some(Descriptor::Os(res.clone())),
      _ => None,
    },
  }
}

/// Submits a `LinkTimeout` SQE on `io_uring` with outgoing link edge `link`.
fn submit_link_timeout(
  cx: &mut Cx<'_>,
  duration: Duration,
  link: crate::backend::LinkFlag,
) -> Ticket<io::Result<()>> {
  cx.submit(
    (duration, link),
    |(duration, link)| {
      action_io_hinted!(
        Op::LinkTimeout { duration: *duration },
        SubmitHints { link: *link, force_ring: true, ..SubmitHints::default() }
      )
    },
    |_, done| done.status(),
  )
}

// ============================================================================
// Sequential fallback context
// ============================================================================

enum SeqFd {
  Unopened,
  Open(Resource),
  Failed(Option<i32>),
  Consumed,
}

#[doc(hidden)]
pub struct SeqCtx {
  fds: Vec<SeqFd>,
  failed: bool,
}

impl SeqCtx {
  fn new(fd_count: usize) -> Self {
    let mut fds = Vec::with_capacity(fd_count);
    fds.resize_with(fd_count, || SeqFd::Unopened);
    Self { fds, failed: false }
  }
}

// ============================================================================
// Step trait & concrete steps
// ============================================================================

/// Internal trait implemented by each chain step (sealed).
#[doc(hidden)]
pub trait ChainStep: 'static {
  type Out: 'static;

  #[doc(hidden)]
  fn submit_linked(
    self,
    cx: &mut Cx<'_>,
    slots: &[Rc<ChainSlotGuard>],
    link: crate::backend::LinkFlag,
  ) -> Ticket<Self::Out>;

  #[doc(hidden)]
  fn start_seq(
    self,
    cx: &mut Cx<'_>,
    seq: &mut SeqCtx,
  ) -> Result<Ticket<Self::Out>, Self::Out>;

  #[doc(hidden)]
  fn cancelled(self) -> Self::Out;
  #[doc(hidden)]
  fn is_err(out: &Self::Out) -> bool;
  #[doc(hidden)]
  fn is_cancelled(out: &Self::Out) -> bool;
  #[doc(hidden)]
  fn apply_timeout(out: &mut Self::Out);
  #[doc(hidden)]
  fn is_creator_of(&self, _fd_id: u16) -> bool {
    false
  }

  /// Whether this step can run inside a native `io_uring` linked SQE chain
  /// with outgoing edge `link` and `has_next` successor.
  #[doc(hidden)]
  fn can_link_on_uring(
    &self,
    _link: crate::backend::LinkFlag,
    _has_next: bool,
  ) -> bool {
    true
  }
}

/// Helper for `io::Result<T>` error checks.
fn apply_timeout_result<T>(res: &mut io::Result<T>) {
  if let Err(err) = res
    && is_cancelled_err(err)
  {
    *res = Err(timed_out_error());
  }
}

// --- ReadStep ---------------------------------------------------------------

#[doc(hidden)]
pub struct ReadStep<B> {
  target: TargetRef,
  buf: B,
  offset: Option<u64>,
}

impl<B: IoBufMutVec> ChainStep for ReadStep<B> {
  type Out = BufResult<usize, B>;

  fn submit_linked(
    self,
    cx: &mut Cx<'_>,
    slots: &[Rc<ChainSlotGuard>],
    link: crate::backend::LinkFlag,
  ) -> Ticket<Self::Out> {
    let (guard, ext, fd, fixed) = resolve_linked(&self.target, slots);
    cx.submit_lending_direct(
      (guard, ext, fd, Some(self.buf), self.offset, fixed, link),
      |(_, _, fd, buf, offset, fixed, link),
       regions: &mut Regions<RawBufMut<'static>>| {
        lend_writable(held(buf.as_mut()), regions, |ptr, len| {
          // SAFETY: buffer lives in the pinned lending payload until completion.
          unsafe { RawBufMut::from_raw_parts(ptr.as_ptr(), len) }
        });
        // SAFETY: `fd` lives in the pinned lending payload until completion.
        let alias = unsafe { fd.alias() };
        action_lent_hinted!(
          Op::Read {
            fd: alias,
            iovecs: regions.as_ptr().cast(),
            iov_count: regions.count(),
            offset: *offset,
            flags: ReadFlags::empty(),
          },
          SubmitHints {
            fixed_fd: *fixed,
            link: *link,
            force_ring: true,
            ..SubmitHints::default()
          }
        )
      },
      |(_, _, _, buf, _, _, _), regions, done| {
        filled(held(buf.take()), regions, &done, |r| (r.ptr, r.len))
      },
    )
  }

  fn start_seq(
    self,
    cx: &mut Cx<'_>,
    seq: &mut SeqCtx,
  ) -> Result<Ticket<Self::Out>, Self::Out> {
    let Some(desc) = resolve_seq(&self.target, &seq.fds) else {
      return Err((Err(cancelled_error()), self.buf));
    };
    Ok(cx.read(desc, self.buf, self.offset))
  }

  fn cancelled(self) -> Self::Out {
    (Err(cancelled_error()), self.buf)
  }

  fn is_err(out: &Self::Out) -> bool {
    out.0.is_err()
  }

  fn is_cancelled(out: &Self::Out) -> bool {
    out.0.as_ref().is_err_and(is_cancelled_err)
  }

  fn apply_timeout(out: &mut Self::Out) {
    apply_timeout_result(&mut out.0);
  }
}

// --- WriteStep --------------------------------------------------------------

#[doc(hidden)]
pub struct WriteStep<B> {
  target: TargetRef,
  buf: B,
  offset: Option<u64>,
}

impl<B: IoBufVec + 'static> ChainStep for WriteStep<B> {
  type Out = BufResult<usize, B>;

  fn submit_linked(
    self,
    cx: &mut Cx<'_>,
    slots: &[Rc<ChainSlotGuard>],
    link: crate::backend::LinkFlag,
  ) -> Ticket<Self::Out> {
    let (guard, ext, fd, fixed) = resolve_linked(&self.target, slots);
    cx.submit_lending_direct(
      (guard, ext, fd, Some(self.buf), self.offset, fixed, link),
      |(_, _, fd, buf, offset, fixed, link),
       regions: &mut Regions<RawBuf<'static>>| {
        let b = held(buf.as_ref());
        regions.lend((0..b.buf_count()).map(|i| {
          let bytes = b.buf(i);
          // SAFETY: buffer lives in the pinned lending payload until completion.
          unsafe {
            RawBuf::from_raw_parts(bytes.as_ptr().cast_mut(), bytes.len())
          }
        }));
        // SAFETY: `fd` lives in the pinned lending payload until completion.
        let alias = unsafe { fd.alias() };
        action_lent_hinted!(
          Op::Write {
            fd: alias,
            iovecs: regions.as_ptr().cast(),
            iov_count: regions.count(),
            offset: *offset,
            flags: WriteFlags::empty(),
          },
          SubmitHints {
            fixed_fd: *fixed,
            link: *link,
            force_ring: true,
            ..SubmitHints::default()
          }
        )
      },
      |(_, _, _, buf, _, _, _), _, done| (done.count(), held(buf.take())),
    )
  }

  fn start_seq(
    self,
    cx: &mut Cx<'_>,
    seq: &mut SeqCtx,
  ) -> Result<Ticket<Self::Out>, Self::Out> {
    let Some(desc) = resolve_seq(&self.target, &seq.fds) else {
      return Err((Err(cancelled_error()), self.buf));
    };
    Ok(cx.write(desc, self.buf, self.offset))
  }

  fn cancelled(self) -> Self::Out {
    (Err(cancelled_error()), self.buf)
  }

  fn is_err(out: &Self::Out) -> bool {
    out.0.is_err()
  }

  fn is_cancelled(out: &Self::Out) -> bool {
    out.0.as_ref().is_err_and(is_cancelled_err)
  }

  fn apply_timeout(out: &mut Self::Out) {
    apply_timeout_result(&mut out.0);
  }
}

// --- RecvStep ---------------------------------------------------------------

#[doc(hidden)]
pub struct RecvStep<B> {
  target: TargetRef,
  buf: B,
  flags: RecvFlags,
}

impl<B: IoBufMutVec> ChainStep for RecvStep<B> {
  type Out = BufResult<usize, B>;

  fn submit_linked(
    self,
    cx: &mut Cx<'_>,
    slots: &[Rc<ChainSlotGuard>],
    link: crate::backend::LinkFlag,
  ) -> Ticket<Self::Out> {
    let (guard, ext, fd, fixed) = resolve_linked(&self.target, slots);
    cx.submit_lending_direct(
      (guard, ext, fd, Some(self.buf), self.flags, fixed, link),
      |(_, _, fd, buf, flags, fixed, link),
       regions: &mut Regions<MsgBufMut>| {
        lend_writable(held(buf.as_mut()), regions, |ptr, len| {
          // SAFETY: buffer lives in the pinned lending payload until completion.
          unsafe { MsgBufMut::from_raw_parts(ptr, len) }
        });
        let lent = regions.lent_or(|| {
          // SAFETY: zero-length region is never accessed.
          unsafe { MsgBufMut::from_raw_parts(NonNull::dangling(), 0) }
        });
        let msg = MsgRecv::new(lent);
        // SAFETY: `fd` lives in the pinned lending payload until completion.
        let alias = unsafe { fd.alias() };
        action_lent_hinted!(
          Op::Recv { fd: alias, msg, flags: *flags },
          SubmitHints {
            fixed_fd: *fixed,
            link: *link,
            force_ring: true,
            ..SubmitHints::default()
          }
        )
      },
      |(_, _, _, buf, _, _, _), regions, done| {
        filled(held(buf.take()), regions, &done, |r| (r.ptr.as_ptr(), r.len))
      },
    )
  }

  fn start_seq(
    self,
    cx: &mut Cx<'_>,
    seq: &mut SeqCtx,
  ) -> Result<Ticket<Self::Out>, Self::Out> {
    let Some(desc) = resolve_seq(&self.target, &seq.fds) else {
      return Err((Err(cancelled_error()), self.buf));
    };
    Ok(cx.recv(desc, self.buf, self.flags))
  }

  fn cancelled(self) -> Self::Out {
    (Err(cancelled_error()), self.buf)
  }

  fn is_err(out: &Self::Out) -> bool {
    out.0.is_err()
  }

  fn is_cancelled(out: &Self::Out) -> bool {
    out.0.as_ref().is_err_and(is_cancelled_err)
  }

  fn apply_timeout(out: &mut Self::Out) {
    apply_timeout_result(&mut out.0);
  }
}

// --- SendStep ---------------------------------------------------------------

#[doc(hidden)]
pub struct SendStep<B> {
  target: TargetRef,
  buf: B,
  flags: SendFlags,
}

impl<B: IoBufVec + 'static> ChainStep for SendStep<B> {
  type Out = BufResult<usize, B>;

  fn submit_linked(
    self,
    cx: &mut Cx<'_>,
    slots: &[Rc<ChainSlotGuard>],
    link: crate::backend::LinkFlag,
  ) -> Ticket<Self::Out> {
    let (guard, ext, fd, fixed) = resolve_linked(&self.target, slots);
    cx.submit_lending_direct(
      (guard, ext, fd, Some(self.buf), self.flags, fixed, link),
      |(_, _, fd, buf, flags, fixed, link), regions: &mut Regions<MsgBuf>| {
        let b = held(buf.as_ref());
        regions.lend((0..b.buf_count()).map(|i| MsgBuf::from_slice(b.buf(i))));
        let lent = regions.lent_or(|| {
          // SAFETY: zero-length region is never accessed.
          unsafe { MsgBuf::from_raw_parts(NonNull::dangling(), 0) }
        });
        let msg = MsgSend::new(lent, None);
        // SAFETY: `fd` lives in the pinned lending payload until completion.
        let alias = unsafe { fd.alias() };
        action_lent_hinted!(
          Op::Send { fd: alias, msg, flags: *flags },
          SubmitHints {
            fixed_fd: *fixed,
            link: *link,
            force_ring: true,
            ..SubmitHints::default()
          }
        )
      },
      |(_, _, _, buf, _, _, _), _, done| (done.count(), held(buf.take())),
    )
  }

  fn start_seq(
    self,
    cx: &mut Cx<'_>,
    seq: &mut SeqCtx,
  ) -> Result<Ticket<Self::Out>, Self::Out> {
    let Some(desc) = resolve_seq(&self.target, &seq.fds) else {
      return Err((Err(cancelled_error()), self.buf));
    };
    Ok(cx.send(desc, self.buf, None, self.flags))
  }

  fn cancelled(self) -> Self::Out {
    (Err(cancelled_error()), self.buf)
  }

  fn is_err(out: &Self::Out) -> bool {
    out.0.is_err()
  }

  fn is_cancelled(out: &Self::Out) -> bool {
    out.0.as_ref().is_err_and(is_cancelled_err)
  }

  fn apply_timeout(out: &mut Self::Out) {
    apply_timeout_result(&mut out.0);
  }
}

// --- Status steps (Fsync, Ftruncate, Connect, Shutdown, UnlinkAt, MkdirAt, RenameAt) ---

#[doc(hidden)]
pub enum StatusOp {
  Fsync {
    target: TargetRef,
    data_only: bool,
  },
  Ftruncate {
    target: TargetRef,
    len: u64,
  },
  Connect {
    target: TargetRef,
    addr: SocketAddrBuf,
  },
  Shutdown {
    target: TargetRef,
    how: ShutdownHow,
  },
  UnlinkAt {
    dir: Resource,
    path: CString,
    kind: UnlinkKind,
  },
  MkdirAt {
    dir: Resource,
    path: CString,
    mode: FileMode,
  },
  RenameAt {
    old_dir: Resource,
    old_path: CString,
    new_dir: Resource,
    new_path: CString,
  },
}

impl ChainStep for StatusOp {
  type Out = io::Result<()>;

  fn submit_linked(
    self,
    cx: &mut Cx<'_>,
    slots: &[Rc<ChainSlotGuard>],
    link: crate::backend::LinkFlag,
  ) -> Ticket<Self::Out> {
    let (guard, ext, op, fixed) = match self {
      StatusOp::Fsync { target, data_only } => {
        let (g, e, fd, fixed) = resolve_linked(&target, slots);
        (g, e, Op::Fsync { fd, data_only }, fixed)
      }
      StatusOp::Ftruncate { target, len } => {
        let (g, e, fd, fixed) = resolve_linked(&target, slots);
        (g, e, Op::Ftruncate { fd, len }, fixed)
      }
      StatusOp::Connect { target, addr } => {
        let (g, e, fd, fixed) = resolve_linked(&target, slots);
        (g, e, Op::Connect { fd, addr }, fixed)
      }
      StatusOp::Shutdown { target, how } => {
        let (g, e, fd, fixed) = resolve_linked(&target, slots);
        (g, e, Op::Shutdown { fd, how }, fixed)
      }
      StatusOp::UnlinkAt { dir, path, kind } => {
        (None, None, Op::UnlinkAt { dir_fd: dir, path, kind }, None)
      }
      StatusOp::MkdirAt { dir, path, mode } => {
        (None, None, Op::MkdirAt { dir_fd: dir, path, mode }, None)
      }
      StatusOp::RenameAt { old_dir, old_path, new_dir, new_path } => (
        None,
        None,
        Op::RenameAt {
          old_dir_fd: old_dir,
          old_path,
          new_dir_fd: new_dir,
          new_path,
        },
        None,
      ),
    };
    cx.submit(
      (guard, ext, Some(op), fixed, link),
      |(_, _, op, fixed, link)| {
        action_io_hinted!(
          held(op.take()),
          SubmitHints {
            fixed_fd: *fixed,
            link: *link,
            force_ring: true,
            ..SubmitHints::default()
          }
        )
      },
      |_, done| done.status(),
    )
  }

  fn start_seq(
    self,
    cx: &mut Cx<'_>,
    seq: &mut SeqCtx,
  ) -> Result<Ticket<Self::Out>, Self::Out> {
    match self {
      StatusOp::Fsync { target, data_only } => {
        let Some(desc) = resolve_seq(&target, &seq.fds) else {
          return Err(Err(cancelled_error()));
        };
        Ok(cx.fsync(desc, data_only))
      }
      StatusOp::Ftruncate { target, len } => {
        let Some(desc) = resolve_seq(&target, &seq.fds) else {
          return Err(Err(cancelled_error()));
        };
        Ok(cx.ftruncate(desc, len))
      }
      StatusOp::Connect { target, addr } => {
        let Some(desc) = resolve_seq(&target, &seq.fds) else {
          return Err(Err(cancelled_error()));
        };
        Ok(cx.connect(desc, addr))
      }
      StatusOp::Shutdown { target, how } => {
        let Some(desc) = resolve_seq(&target, &seq.fds) else {
          return Err(Err(cancelled_error()));
        };
        Ok(cx.shutdown(desc, how))
      }
      StatusOp::UnlinkAt { dir, path, kind } => Ok(cx.submit_owned(
        Op::UnlinkAt { dir_fd: dir, path, kind },
        |op| action_io!(held(op.take())),
        |_, done| done.status(),
      )),
      StatusOp::MkdirAt { dir, path, mode } => Ok(cx.submit_owned(
        Op::MkdirAt { dir_fd: dir, path, mode },
        |op| action_io!(held(op.take())),
        |_, done| done.status(),
      )),
      StatusOp::RenameAt { old_dir, old_path, new_dir, new_path } => {
        Ok(cx.submit_owned(
          Op::RenameAt {
            old_dir_fd: old_dir,
            old_path,
            new_dir_fd: new_dir,
            new_path,
          },
          |op| action_io!(held(op.take())),
          |_, done| done.status(),
        ))
      }
    }
  }

  fn cancelled(self) -> Self::Out {
    Err(cancelled_error())
  }

  fn is_err(out: &Self::Out) -> bool {
    out.is_err()
  }

  fn is_cancelled(out: &Self::Out) -> bool {
    out.as_ref().is_err_and(is_cancelled_err)
  }

  fn apply_timeout(out: &mut Self::Out) {
    apply_timeout_result(out);
  }

  fn can_link_on_uring(
    &self,
    link: crate::backend::LinkFlag,
    has_next: bool,
  ) -> bool {
    // Linux 6.12's `io_uring/fs.c` (`io_unlinkat`, `io_mkdirat`, `io_renameat`)
    // does not set `REQ_F_FAIL` on error, so an outgoing soft link would fail
    // to cancel the successor. Fall back to sequential execution in that case
    // to preserve portable cancel-on-error semantics.
    !(has_next
      && matches!(link, crate::backend::LinkFlag::Soft)
      && matches!(
        self,
        StatusOp::UnlinkAt { .. }
          | StatusOp::MkdirAt { .. }
          | StatusOp::RenameAt { .. }
      ))
  }
}

// --- StatStep ---------------------------------------------------------------

#[doc(hidden)]
pub enum StatStep {
  Fd(TargetRef),
  Path { dir: Resource, path: CString, follow_symlinks: bool },
}

impl ChainStep for StatStep {
  type Out = io::Result<FileStat>;

  fn submit_linked(
    self,
    cx: &mut Cx<'_>,
    slots: &[Rc<ChainSlotGuard>],
    link: crate::backend::LinkFlag,
  ) -> Ticket<Self::Out> {
    let (guard, ext, target, fixed) = match self {
      StatStep::Fd(target) => {
        let (g, e, fd, fixed) = resolve_linked(&target, slots);
        (g, e, StatTarget::Fd { fd }, fixed)
      }
      StatStep::Path { dir, path, follow_symlinks } => (
        None,
        None,
        StatTarget::Path { dir_fd: dir, path, follow_symlinks },
        None,
      ),
    };
    cx.submit(
      (guard, ext, Some(target), FileStat::zeroed(), fixed, link),
      |(_, _, target, out, fixed, link)| {
        action_io_hinted!(
          Op::Stat { target: held(target.take()), out: NonNull::from(out) },
          SubmitHints {
            fixed_fd: *fixed,
            link: *link,
            force_ring: true,
            ..SubmitHints::default()
          }
        )
      },
      |(_, _, _, out, _, _), done| done.status().map(|()| *out),
    )
  }

  fn start_seq(
    self,
    cx: &mut Cx<'_>,
    seq: &mut SeqCtx,
  ) -> Result<Ticket<Self::Out>, Self::Out> {
    let of = match self {
      StatStep::Fd(target) => {
        let Some(desc) = resolve_seq(&target, &seq.fds) else {
          return Err(Err(cancelled_error()));
        };
        let (fd, fixed) = desc.resource_for_op();
        if fixed.is_some() {
          return Err(Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "fstat is not supported on a ring-local direct descriptor",
          )));
        }
        crate::api::ops::StatOf::File(fd)
      }
      StatStep::Path { dir, path, follow_symlinks } => {
        crate::api::ops::StatOf::Path { dir, path, follow_symlinks }
      }
    };
    Ok(cx.stat(of))
  }

  fn cancelled(self) -> Self::Out {
    Err(cancelled_error())
  }

  fn is_err(out: &Self::Out) -> bool {
    out.is_err()
  }

  fn is_cancelled(out: &Self::Out) -> bool {
    out.as_ref().is_err_and(is_cancelled_err)
  }

  fn apply_timeout(out: &mut Self::Out) {
    apply_timeout_result(out);
  }

  fn can_link_on_uring(
    &self,
    link: crate::backend::LinkFlag,
    has_next: bool,
  ) -> bool {
    // `IORING_OP_STATX` does not support `IOSQE_FIXED_FILE` (rejects with
    // `EBADF`) and does not set `REQ_F_FAIL` on soft links on Linux 6.12.
    if has_next && matches!(link, crate::backend::LinkFlag::Soft) {
      return false;
    }
    match self {
      StatStep::Fd(TargetRef::Chain(_)) => false,
      StatStep::Fd(TargetRef::External(desc)) => {
        desc.resource_for_op().1.is_none()
      }
      StatStep::Path { .. } => true,
    }
  }
}

// --- Fd-creating steps (OpenAtStep, AcceptStep, SocketStep) -----------------

#[doc(hidden)]
pub struct OpenAtStep {
  fd_id: u16,
  dir: Resource,
  path: CString,
  flags: OpenFlags,
  mode: FileMode,
}

impl ChainStep for OpenAtStep {
  type Out = io::Result<()>;

  fn submit_linked(
    self,
    cx: &mut Cx<'_>,
    slots: &[Rc<ChainSlotGuard>],
    link: crate::backend::LinkFlag,
  ) -> Ticket<Self::Out> {
    let target_guard = Rc::clone(&slots[self.fd_id as usize]);
    let target_slot = target_guard.slot;
    let op = Op::OpenAt {
      dir_fd: self.dir,
      path: self.path,
      flags: self.flags,
      mode: self.mode,
    };
    cx.submit(
      (target_guard, Some(op), target_slot, link),
      |(_, op, target_slot, link)| {
        action_io_hinted!(
          held(op.take()),
          SubmitHints {
            target_slot: Some(*target_slot),
            link: *link,
            force_ring: true,
            ..SubmitHints::default()
          }
        )
      },
      |(target_guard, _, _, _), done| {
        target_guard.record_open(&done);
        done.status()
      },
    )
  }

  fn start_seq(
    self,
    _cx: &mut Cx<'_>,
    _seq: &mut SeqCtx,
  ) -> Result<Ticket<Self::Out>, Self::Out> {
    unreachable!("OpenAtStep uses dedicated seq node")
  }

  fn cancelled(self) -> Self::Out {
    Err(cancelled_error())
  }

  fn is_err(out: &Self::Out) -> bool {
    out.is_err()
  }

  fn is_cancelled(out: &Self::Out) -> bool {
    out.as_ref().is_err_and(is_cancelled_err)
  }

  fn apply_timeout(out: &mut Self::Out) {
    apply_timeout_result(out);
  }

  fn is_creator_of(&self, fd_id: u16) -> bool {
    self.fd_id == fd_id
  }
}

#[doc(hidden)]
pub struct AcceptStep {
  fd_id: u16,
  listener: TargetRef,
}

impl ChainStep for AcceptStep {
  type Out = io::Result<SocketAddr>;

  fn submit_linked(
    self,
    cx: &mut Cx<'_>,
    slots: &[Rc<ChainSlotGuard>],
    link: crate::backend::LinkFlag,
  ) -> Ticket<Self::Out> {
    let (l_guard, l_ext, fd, fixed_l) = resolve_linked(&self.listener, slots);
    let target_guard = Rc::clone(&slots[self.fd_id as usize]);
    let target_slot = target_guard.slot;
    cx.submit(
      (
        l_guard,
        l_ext,
        fd,
        target_guard,
        SocketAddrBuf::unspecified(),
        fixed_l,
        target_slot,
        link,
      ),
      |(_, _, fd, _, addr, fixed_l, target_slot, link)| {
        // SAFETY: `fd` lives in the pinned payload until completion.
        let alias = unsafe { fd.alias() };
        action_lent_hinted!(
          Op::Accept { fd: alias, addr: NonNull::from(addr) },
          SubmitHints {
            fixed_fd: *fixed_l,
            target_slot: Some(*target_slot),
            link: *link,
            force_ring: true,
            ..SubmitHints::default()
          }
        )
      },
      |(_, _, _, target_guard, addr, _, _, _), done| {
        target_guard.record_open(&done);
        done.status()?;
        socket_addr_from_buf(addr).map_err(|_| {
          io::Error::new(io::ErrorKind::Unsupported, "not an IP socket address")
        })
      },
    )
  }

  fn start_seq(
    self,
    _cx: &mut Cx<'_>,
    _seq: &mut SeqCtx,
  ) -> Result<Ticket<Self::Out>, Self::Out> {
    unreachable!("AcceptStep uses dedicated seq node")
  }

  fn cancelled(self) -> Self::Out {
    Err(cancelled_error())
  }

  fn is_err(out: &Self::Out) -> bool {
    out.is_err()
  }

  fn is_cancelled(out: &Self::Out) -> bool {
    out.as_ref().is_err_and(is_cancelled_err)
  }

  fn apply_timeout(out: &mut Self::Out) {
    apply_timeout_result(out);
  }

  fn is_creator_of(&self, fd_id: u16) -> bool {
    self.fd_id == fd_id
  }
}

#[doc(hidden)]
pub struct SocketStep {
  fd_id: u16,
  domain: SockDomain,
  ty: SockType,
  proto: SockProto,
}

impl ChainStep for SocketStep {
  type Out = io::Result<()>;

  fn submit_linked(
    self,
    cx: &mut Cx<'_>,
    slots: &[Rc<ChainSlotGuard>],
    link: crate::backend::LinkFlag,
  ) -> Ticket<Self::Out> {
    let target_guard = Rc::clone(&slots[self.fd_id as usize]);
    let target_slot = target_guard.slot;
    let op = Op::Socket { domain: self.domain, ty: self.ty, proto: self.proto };
    cx.submit(
      (target_guard, Some(op), target_slot, link),
      |(_, op, target_slot, link)| {
        action_io_hinted!(
          held(op.take()),
          SubmitHints {
            target_slot: Some(*target_slot),
            link: *link,
            force_ring: true,
            ..SubmitHints::default()
          }
        )
      },
      |(target_guard, _, _, _), done| {
        target_guard.record_open(&done);
        done.status()
      },
    )
  }

  fn start_seq(
    self,
    _cx: &mut Cx<'_>,
    _seq: &mut SeqCtx,
  ) -> Result<Ticket<Self::Out>, Self::Out> {
    unreachable!("SocketStep uses dedicated seq node")
  }

  fn cancelled(self) -> Self::Out {
    Err(cancelled_error())
  }

  fn is_err(out: &Self::Out) -> bool {
    out.is_err()
  }

  fn is_cancelled(out: &Self::Out) -> bool {
    out.as_ref().is_err_and(is_cancelled_err)
  }

  fn apply_timeout(out: &mut Self::Out) {
    apply_timeout_result(out);
  }

  fn is_creator_of(&self, fd_id: u16) -> bool {
    self.fd_id == fd_id
  }
}

// ============================================================================
// Recursive ChainNode / LinkedNode / SeqNode
// ============================================================================

#[doc(hidden)]
pub trait LinkedNode {
  type Out;
  #[doc(hidden)]
  fn poll_linked(&mut self, cx: &mut Cx<'_>) -> Step<Self::Out>;
}

#[doc(hidden)]
pub trait SeqNode {
  type Out;
  #[doc(hidden)]
  fn poll_seq(&mut self, cx: &mut Cx<'_>, seq: &mut SeqCtx) -> Step<Self::Out>;
}

#[doc(hidden)]
#[allow(private_interfaces)]
pub trait ChainNode: 'static {
  type Out: 'static;
  #[doc(hidden)]
  type Linked: LinkedNode<Out = Self::Out> + 'static;
  #[doc(hidden)]
  type Seq: SeqNode<Out = Self::Out> + 'static;

  #[doc(hidden)]
  fn sqe_count(&self) -> usize;

  #[doc(hidden)]
  fn can_link_on_uring(&self, has_next: bool) -> bool;

  #[doc(hidden)]
  fn submit_linked(
    self,
    cx: &mut Cx<'_>,
    slots: &[Rc<ChainSlotGuard>],
    has_next: bool,
  ) -> Self::Linked;

  #[doc(hidden)]
  fn into_seq(self, has_next: bool) -> Self::Seq;

  #[doc(hidden)]
  fn set_tail_link(&mut self, link: crate::backend::LinkFlag);
  #[doc(hidden)]
  fn set_tail_timeout(&mut self, duration: Duration);
  #[doc(hidden)]
  fn tail_is_creator(&self, fd_id: u16) -> bool;
}

// --- EmptyNode --------------------------------------------------------------

#[doc(hidden)]
pub struct EmptyNode;

impl LinkedNode for EmptyNode {
  type Out = ();
  #[inline]
  fn poll_linked(&mut self, _cx: &mut Cx<'_>) -> Step<()> {
    Step::Done(())
  }
}

impl SeqNode for EmptyNode {
  type Out = ();
  #[inline]
  fn poll_seq(&mut self, _cx: &mut Cx<'_>, _seq: &mut SeqCtx) -> Step<()> {
    Step::Done(())
  }
}

impl ChainNode for EmptyNode {
  type Out = ();
  type Linked = EmptyNode;
  type Seq = EmptyNode;

  #[inline]
  fn sqe_count(&self) -> usize {
    0
  }

  #[inline]
  fn can_link_on_uring(&self, _has_next: bool) -> bool {
    true
  }

  #[inline]
  fn submit_linked(
    self,
    _cx: &mut Cx<'_>,
    _slots: &[Rc<ChainSlotGuard>],
    _has_next: bool,
  ) -> Self::Linked {
    EmptyNode
  }

  #[inline]
  fn into_seq(self, _has_next: bool) -> Self::Seq {
    EmptyNode
  }

  fn set_tail_link(&mut self, _link: crate::backend::LinkFlag) {}
  fn set_tail_timeout(&mut self, _duration: Duration) {}
  fn tail_is_creator(&self, _fd_id: u16) -> bool {
    false
  }
}

// --- StepNode<Prev, S> (general I/O step) -----------------------------------

#[doc(hidden)]
pub struct StepNode<Prev, S> {
  prev: Prev,
  step: S,
  link: crate::backend::LinkFlag,
  timeout: Option<Duration>,
}

#[doc(hidden)]
pub struct StepLinked<P: LinkedNode, S: ChainStep> {
  prev: P,
  prev_out: Option<P::Out>,
  ticket: Option<Ticket<S::Out>>,
  step_out: Option<S::Out>,
  timeout_ticket: Option<Ticket<io::Result<()>>>,
  timeout_out: Option<io::Result<()>>,
}

impl<P, S> LinkedNode for StepLinked<P, S>
where
  P: LinkedNode,
  S: ChainStep,
  P::Out: TupleAppend<S::Out>,
{
  type Out = <P::Out as TupleAppend<S::Out>>::Output;

  fn poll_linked(&mut self, cx: &mut Cx<'_>) -> Step<Self::Out> {
    if self.prev_out.is_none()
      && let Step::Done(out) = self.prev.poll_linked(cx)
    {
      self.prev_out = Some(out);
    }
    if self.step_out.is_none()
      && let Some(ticket) = self.ticket.as_mut()
      && let Step::Done(out) = ticket.poll(cx)
    {
      self.step_out = Some(out);
      self.ticket = None;
    }
    if self.timeout_out.is_none()
      && let Some(ticket) = self.timeout_ticket.as_mut()
      && let Step::Done(out) = ticket.poll(cx)
    {
      self.timeout_out = Some(out);
      self.timeout_ticket = None;
    }
    if self.prev_out.is_none()
      || self.step_out.is_none()
      || self.timeout_ticket.is_some()
    {
      return Step::Pending;
    }
    let prev = held(self.prev_out.take());
    let mut out = held(self.step_out.take());
    if let Some(t_res) = self.timeout_out.take()
      && timeout_fired(&t_res)
    {
      S::apply_timeout(&mut out);
    }
    Step::Done(prev.append(out))
  }
}

enum StepSeqPhase<S: ChainStep> {
  Idle(Option<S>),
  Running {
    ticket: Ticket<S::Out>,
    sleep: Option<Ticket<io::Result<()>>>,
    timed_out: bool,
  },
  Done,
}

#[doc(hidden)]
pub struct StepSeq<P: SeqNode, S: ChainStep> {
  prev: P,
  prev_out: Option<P::Out>,
  phase: StepSeqPhase<S>,
  link: crate::backend::LinkFlag,
  timeout: Option<Duration>,
  has_next: bool,
}

impl<P, S> SeqNode for StepSeq<P, S>
where
  P: SeqNode,
  S: ChainStep,
  P::Out: TupleAppend<S::Out>,
{
  type Out = <P::Out as TupleAppend<S::Out>>::Output;

  fn poll_seq(&mut self, cx: &mut Cx<'_>, seq: &mut SeqCtx) -> Step<Self::Out> {
    if self.prev_out.is_none() {
      match self.prev.poll_seq(cx, seq) {
        Step::Done(out) => self.prev_out = Some(out),
        Step::Pending => return Step::Pending,
      }
    }
    loop {
      match &mut self.phase {
        StepSeqPhase::Idle(step) => {
          let step = held(step.take());
          if seq.failed {
            self.phase = StepSeqPhase::Done;
            return Step::Done(
              held(self.prev_out.take()).append(step.cancelled()),
            );
          }
          match step.start_seq(cx, seq) {
            Ok(ticket) => {
              let sleep = self.timeout.map(|d| cx.sleep(d));
              self.phase =
                StepSeqPhase::Running { ticket, sleep, timed_out: false };
            }
            Err(out) => {
              if S::is_err(&out)
                && self.has_next
                && matches!(self.link, crate::backend::LinkFlag::Soft)
              {
                seq.failed = true;
              }
              self.phase = StepSeqPhase::Done;
              return Step::Done(held(self.prev_out.take()).append(out));
            }
          }
        }
        StepSeqPhase::Running { ticket, sleep, timed_out } => {
          if let Step::Done(mut out) = ticket.poll(cx) {
            if *timed_out && S::is_cancelled(&out) {
              S::apply_timeout(&mut out);
            }
            if S::is_err(&out)
              && self.has_next
              && matches!(self.link, crate::backend::LinkFlag::Soft)
            {
              seq.failed = true;
            }
            self.phase = StepSeqPhase::Done;
            return Step::Done(held(self.prev_out.take()).append(out));
          }
          if !*timed_out
            && let Some(s) = sleep.as_mut()
            && let Step::Done(_) = s.poll(cx)
          {
            *timed_out = true;
            *sleep = None;
            ticket.cancel_in_flight(cx);
          }
          return Step::Pending;
        }
        StepSeqPhase::Done => panic!("chain seq polled after completion"),
      }
    }
  }
}

impl<Prev, S> ChainNode for StepNode<Prev, S>
where
  Prev: ChainNode,
  S: ChainStep,
  Prev::Out: TupleAppend<S::Out>,
  <Prev::Out as TupleAppend<S::Out>>::Output: 'static,
{
  type Out = <Prev::Out as TupleAppend<S::Out>>::Output;
  type Linked = StepLinked<Prev::Linked, S>;
  type Seq = StepSeq<Prev::Seq, S>;

  fn sqe_count(&self) -> usize {
    self.prev.sqe_count() + 1 + usize::from(self.timeout.is_some())
  }

  fn can_link_on_uring(&self, has_next: bool) -> bool {
    self.prev.can_link_on_uring(true)
      && self.step.can_link_on_uring(self.link, has_next)
  }

  fn submit_linked(
    self,
    cx: &mut Cx<'_>,
    slots: &[Rc<ChainSlotGuard>],
    has_next: bool,
  ) -> Self::Linked {
    let prev = self.prev.submit_linked(cx, slots, true);
    let edge =
      if has_next { self.link } else { crate::backend::LinkFlag::None };
    let (ticket, timeout_ticket) = match self.timeout {
      Some(dur) => {
        let t =
          self.step.submit_linked(cx, slots, crate::backend::LinkFlag::Soft);
        let tt = submit_link_timeout(cx, dur, edge);
        (t, Some(tt))
      }
      None => (self.step.submit_linked(cx, slots, edge), None),
    };
    StepLinked {
      prev,
      prev_out: None,
      ticket: Some(ticket),
      step_out: None,
      timeout_ticket,
      timeout_out: None,
    }
  }

  fn into_seq(self, has_next: bool) -> Self::Seq {
    StepSeq {
      prev: self.prev.into_seq(true),
      prev_out: None,
      phase: StepSeqPhase::Idle(Some(self.step)),
      link: self.link,
      timeout: self.timeout,
      has_next,
    }
  }

  fn set_tail_link(&mut self, link: crate::backend::LinkFlag) {
    self.link = link;
  }

  fn set_tail_timeout(&mut self, duration: Duration) {
    self.timeout = Some(duration);
  }

  fn tail_is_creator(&self, fd_id: u16) -> bool {
    self.step.is_creator_of(fd_id)
  }
}

// --- Fd-creating sequential wrapper nodes (OpenAt, Accept, Socket) ----------

#[doc(hidden)]
#[allow(private_interfaces)]
pub trait CreateStep: ChainStep {
  type SeqTicketOut: 'static;
  fn fd_id(&self) -> u16;
  fn start_create_seq(
    self,
    cx: &mut Cx<'_>,
    seq: &mut SeqCtx,
  ) -> Result<Ticket<Self::SeqTicketOut>, Self::Out>;
  fn finish_create_seq(
    fd_id: u16,
    out: Self::SeqTicketOut,
    timed_out: bool,
    seq: &mut SeqCtx,
  ) -> Self::Out;
}

impl CreateStep for OpenAtStep {
  type SeqTicketOut = io::Result<Resource>;

  fn fd_id(&self) -> u16 {
    self.fd_id
  }

  fn start_create_seq(
    self,
    cx: &mut Cx<'_>,
    _seq: &mut SeqCtx,
  ) -> Result<Ticket<Self::SeqTicketOut>, Self::Out> {
    Ok(cx.openat(self.dir, self.path, self.flags, self.mode))
  }

  fn finish_create_seq(
    fd_id: u16,
    mut out: Self::SeqTicketOut,
    timed_out: bool,
    seq: &mut SeqCtx,
  ) -> Self::Out {
    if timed_out {
      apply_timeout_result(&mut out);
    }
    match out {
      Ok(res) => {
        seq.fds[fd_id as usize] = SeqFd::Open(res);
        Ok(())
      }
      Err(err) => {
        seq.fds[fd_id as usize] = SeqFd::Failed(err.raw_os_error());
        Err(err)
      }
    }
  }
}

impl CreateStep for AcceptStep {
  type SeqTicketOut = io::Result<(Resource, SocketAddr)>;

  fn fd_id(&self) -> u16 {
    self.fd_id
  }

  fn start_create_seq(
    self,
    cx: &mut Cx<'_>,
    seq: &mut SeqCtx,
  ) -> Result<Ticket<Self::SeqTicketOut>, Self::Out> {
    let Some(listener) = resolve_seq(&self.listener, &seq.fds) else {
      seq.fds[self.fd_id as usize] = SeqFd::Failed(None);
      return Err(Err(cancelled_error()));
    };
    Ok(cx.accept(listener))
  }

  fn finish_create_seq(
    fd_id: u16,
    mut out: Self::SeqTicketOut,
    timed_out: bool,
    seq: &mut SeqCtx,
  ) -> Self::Out {
    if timed_out {
      apply_timeout_result(&mut out);
    }
    match out {
      Ok((res, addr)) => {
        seq.fds[fd_id as usize] = SeqFd::Open(res);
        Ok(addr)
      }
      Err(err) => {
        seq.fds[fd_id as usize] = SeqFd::Failed(err.raw_os_error());
        Err(err)
      }
    }
  }
}

impl CreateStep for SocketStep {
  type SeqTicketOut = io::Result<Resource>;

  fn fd_id(&self) -> u16 {
    self.fd_id
  }

  fn start_create_seq(
    self,
    cx: &mut Cx<'_>,
    _seq: &mut SeqCtx,
  ) -> Result<Ticket<Self::SeqTicketOut>, Self::Out> {
    Ok(cx.socket(self.domain, self.ty, self.proto))
  }

  fn finish_create_seq(
    fd_id: u16,
    mut out: Self::SeqTicketOut,
    timed_out: bool,
    seq: &mut SeqCtx,
  ) -> Self::Out {
    if timed_out {
      apply_timeout_result(&mut out);
    }
    match out {
      Ok(res) => {
        seq.fds[fd_id as usize] = SeqFd::Open(res);
        Ok(())
      }
      Err(err) => {
        seq.fds[fd_id as usize] = SeqFd::Failed(err.raw_os_error());
        Err(err)
      }
    }
  }
}

#[doc(hidden)]
pub struct CreateNode<Prev, S> {
  prev: Prev,
  step: S,
  link: crate::backend::LinkFlag,
  timeout: Option<Duration>,
}

enum CreateSeqPhase<S: CreateStep> {
  Idle(Option<S>),
  Running {
    fd_id: u16,
    ticket: Ticket<S::SeqTicketOut>,
    sleep: Option<Ticket<io::Result<()>>>,
    timed_out: bool,
  },
  Done,
}

#[doc(hidden)]
pub struct CreateSeq<P: SeqNode, S: CreateStep> {
  prev: P,
  prev_out: Option<P::Out>,
  phase: CreateSeqPhase<S>,
  link: crate::backend::LinkFlag,
  timeout: Option<Duration>,
  has_next: bool,
}

impl<P, S> SeqNode for CreateSeq<P, S>
where
  P: SeqNode,
  S: CreateStep,
  P::Out: TupleAppend<S::Out>,
{
  type Out = <P::Out as TupleAppend<S::Out>>::Output;

  fn poll_seq(&mut self, cx: &mut Cx<'_>, seq: &mut SeqCtx) -> Step<Self::Out> {
    if self.prev_out.is_none() {
      match self.prev.poll_seq(cx, seq) {
        Step::Done(out) => self.prev_out = Some(out),
        Step::Pending => return Step::Pending,
      }
    }
    loop {
      match &mut self.phase {
        CreateSeqPhase::Idle(step) => {
          let step = held(step.take());
          let fd_id = step.fd_id();
          if seq.failed {
            seq.fds[fd_id as usize] = SeqFd::Failed(None);
            self.phase = CreateSeqPhase::Done;
            return Step::Done(
              held(self.prev_out.take()).append(step.cancelled()),
            );
          }
          match step.start_create_seq(cx, seq) {
            Ok(ticket) => {
              let sleep = self.timeout.map(|d| cx.sleep(d));
              self.phase = CreateSeqPhase::Running {
                fd_id,
                ticket,
                sleep,
                timed_out: false,
              };
            }
            Err(out) => {
              if S::is_err(&out)
                && self.has_next
                && matches!(self.link, crate::backend::LinkFlag::Soft)
              {
                seq.failed = true;
              }
              self.phase = CreateSeqPhase::Done;
              return Step::Done(held(self.prev_out.take()).append(out));
            }
          }
        }
        CreateSeqPhase::Running { fd_id, ticket, sleep, timed_out } => {
          if let Step::Done(raw_out) = ticket.poll(cx) {
            let out = S::finish_create_seq(*fd_id, raw_out, *timed_out, seq);
            if S::is_err(&out)
              && self.has_next
              && matches!(self.link, crate::backend::LinkFlag::Soft)
            {
              seq.failed = true;
            }
            self.phase = CreateSeqPhase::Done;
            return Step::Done(held(self.prev_out.take()).append(out));
          }
          if !*timed_out
            && let Some(s) = sleep.as_mut()
            && let Step::Done(_) = s.poll(cx)
          {
            *timed_out = true;
            *sleep = None;
            ticket.cancel_in_flight(cx);
          }
          return Step::Pending;
        }
        CreateSeqPhase::Done => panic!("chain seq polled after completion"),
      }
    }
  }
}

impl<Prev, S> ChainNode for CreateNode<Prev, S>
where
  Prev: ChainNode,
  S: CreateStep,
  Prev::Out: TupleAppend<S::Out>,
  <Prev::Out as TupleAppend<S::Out>>::Output: 'static,
{
  type Out = <Prev::Out as TupleAppend<S::Out>>::Output;
  type Linked = StepLinked<Prev::Linked, S>;
  type Seq = CreateSeq<Prev::Seq, S>;

  fn sqe_count(&self) -> usize {
    self.prev.sqe_count() + 1 + usize::from(self.timeout.is_some())
  }

  fn can_link_on_uring(&self, has_next: bool) -> bool {
    self.prev.can_link_on_uring(true)
      && self.step.can_link_on_uring(self.link, has_next)
  }

  fn submit_linked(
    self,
    cx: &mut Cx<'_>,
    slots: &[Rc<ChainSlotGuard>],
    has_next: bool,
  ) -> Self::Linked {
    let prev = self.prev.submit_linked(cx, slots, true);
    let edge =
      if has_next { self.link } else { crate::backend::LinkFlag::None };
    let (ticket, timeout_ticket) = match self.timeout {
      Some(dur) => {
        let t =
          self.step.submit_linked(cx, slots, crate::backend::LinkFlag::Soft);
        let tt = submit_link_timeout(cx, dur, edge);
        (t, Some(tt))
      }
      None => (self.step.submit_linked(cx, slots, edge), None),
    };
    StepLinked {
      prev,
      prev_out: None,
      ticket: Some(ticket),
      step_out: None,
      timeout_ticket,
      timeout_out: None,
    }
  }

  fn into_seq(self, has_next: bool) -> Self::Seq {
    CreateSeq {
      prev: self.prev.into_seq(true),
      prev_out: None,
      phase: CreateSeqPhase::Idle(Some(self.step)),
      link: self.link,
      timeout: self.timeout,
      has_next,
    }
  }

  fn set_tail_link(&mut self, link: crate::backend::LinkFlag) {
    self.link = link;
  }

  fn set_tail_timeout(&mut self, duration: Duration) {
    self.timeout = Some(duration);
  }

  fn tail_is_creator(&self, fd_id: u16) -> bool {
    self.step.is_creator_of(fd_id)
  }
}

// --- CloseNode<Prev> (adds NO output element) -------------------------------

#[doc(hidden)]
pub struct CloseNode<Prev> {
  prev: Prev,
  target: CloseTarget,
  /// When `false`, this node is a no-op auto-close placeholder because the user
  /// already called `.close(fd)` or `.keep(fd)`.
  active: bool,
  link: crate::backend::LinkFlag,
}

#[doc(hidden)]
pub struct CloseLinked<P: LinkedNode> {
  prev: P,
  prev_out: Option<P::Out>,
  close_ticket: Option<Ticket<io::Result<()>>>,
}

impl<P: LinkedNode> LinkedNode for CloseLinked<P> {
  type Out = P::Out;

  fn poll_linked(&mut self, cx: &mut Cx<'_>) -> Step<Self::Out> {
    if self.prev_out.is_none()
      && let Step::Done(out) = self.prev.poll_linked(cx)
    {
      self.prev_out = Some(out);
    }
    if let Some(ticket) = self.close_ticket.as_mut()
      && let Step::Done(_) = ticket.poll(cx)
    {
      self.close_ticket = None;
    }
    if self.prev_out.is_none() || self.close_ticket.is_some() {
      return Step::Pending;
    }
    Step::Done(held(self.prev_out.take()))
  }
}

#[doc(hidden)]
pub struct CloseSeq<P> {
  prev: P,
  target: Option<CloseTarget>,
  active: bool,
}

impl<P: SeqNode> SeqNode for CloseSeq<P> {
  type Out = P::Out;

  fn poll_seq(&mut self, cx: &mut Cx<'_>, seq: &mut SeqCtx) -> Step<Self::Out> {
    let out = match self.prev.poll_seq(cx, seq) {
      Step::Done(out) => out,
      Step::Pending => return Step::Pending,
    };
    if self.active
      && !seq.failed
      && let Some(target) = self.target.take()
    {
      match target {
        CloseTarget::Chain(id) => {
          seq.fds[id as usize] = SeqFd::Consumed;
        }
        CloseTarget::Direct(res) => {
          drop(res);
        }
      }
    }
    Step::Done(out)
  }
}

fn submit_close_target_linked(
  cx: &mut Cx<'_>,
  target: CloseTarget,
  slots: &[Rc<ChainSlotGuard>],
  edge: crate::backend::LinkFlag,
) -> Ticket<io::Result<()>> {
  match target {
    CloseTarget::Chain(id) => {
      let guard = Rc::clone(&slots[id as usize]);
      let slot = guard.slot;
      cx.submit(
        (guard, slot, edge),
        |(_, slot, edge)| {
          action_io_hinted!(
            Op::CloseDirect { slot: *slot },
            SubmitHints {
              link: *edge,
              force_ring: true,
              ..SubmitHints::default()
            }
          )
        },
        |(guard, slot, _), done| {
          if done.result() >= 0 || !guard.opened.get() {
            guard.handled.set(true);
            if let Some(lio) = guard.lio.upgrade() {
              lio.release_fixed_slot(*slot);
            }
          }
          done.status()
        },
      )
    }
    CloseTarget::Direct(res) => {
      if let Some((slot, weak_lio)) = res.take_fixed_for_close() {
        cx.submit(
          (slot, weak_lio, edge),
          |(slot, _, edge)| {
            action_io_hinted!(
              Op::CloseDirect { slot: *slot },
              SubmitHints {
                link: *edge,
                force_ring: true,
                ..SubmitHints::default()
              }
            )
          },
          |(slot, weak_lio, _), done| {
            if let Some(lio) = weak_lio.upgrade() {
              lio.release_fixed_slot(*slot);
            }
            done.status()
          },
        )
      } else {
        cx.submit(
          edge,
          |edge| {
            action_io_hinted!(
              Op::Nop,
              SubmitHints {
                link: *edge,
                force_ring: true,
                ..SubmitHints::default()
              }
            )
          },
          |_, done| done.status(),
        )
      }
    }
  }
}

impl<Prev: ChainNode> ChainNode for CloseNode<Prev> {
  type Out = Prev::Out;
  type Linked = CloseLinked<Prev::Linked>;
  type Seq = CloseSeq<Prev::Seq>;

  fn sqe_count(&self) -> usize {
    self.prev.sqe_count() + usize::from(self.active)
  }

  fn can_link_on_uring(&self, has_next: bool) -> bool {
    self.prev.can_link_on_uring(if self.active { true } else { has_next })
  }

  fn submit_linked(
    self,
    cx: &mut Cx<'_>,
    slots: &[Rc<ChainSlotGuard>],
    has_next: bool,
  ) -> Self::Linked {
    if !self.active {
      return CloseLinked {
        prev: self.prev.submit_linked(cx, slots, has_next),
        prev_out: None,
        close_ticket: None,
      };
    }
    let prev = self.prev.submit_linked(cx, slots, true);
    let edge =
      if has_next { self.link } else { crate::backend::LinkFlag::None };
    let close_ticket = submit_close_target_linked(cx, self.target, slots, edge);
    CloseLinked { prev, prev_out: None, close_ticket: Some(close_ticket) }
  }

  fn into_seq(self, has_next: bool) -> Self::Seq {
    CloseSeq {
      prev: self.prev.into_seq(if self.active { true } else { has_next }),
      target: Some(self.target),
      active: self.active,
    }
  }

  fn set_tail_link(&mut self, link: crate::backend::LinkFlag) {
    if self.active {
      self.link = link;
    } else {
      self.prev.set_tail_link(link);
    }
  }

  fn set_tail_timeout(&mut self, duration: Duration) {
    if !self.active {
      self.prev.set_tail_timeout(duration);
    }
  }

  fn tail_is_creator(&self, fd_id: u16) -> bool {
    if self.active { false } else { self.prev.tail_is_creator(fd_id) }
  }
}

// --- KeepNode<Prev> (promotes ChainFd -> io::Result<DirectResource>) --------

#[doc(hidden)]
pub struct KeepNode<Prev> {
  prev: Prev,
  fd_id: u16,
}

#[doc(hidden)]
pub struct KeepLinked<P> {
  prev: P,
  guard: Option<Rc<ChainSlotGuard>>,
}

impl<P> LinkedNode for KeepLinked<P>
where
  P: LinkedNode,
  P::Out: TupleAppend<io::Result<DirectResource>>,
{
  type Out = <P::Out as TupleAppend<io::Result<DirectResource>>>::Output;

  fn poll_linked(&mut self, cx: &mut Cx<'_>) -> Step<Self::Out> {
    let prev_out = match self.prev.poll_linked(cx) {
      Step::Done(out) => out,
      Step::Pending => return Step::Pending,
    };
    let guard = held(self.guard.take());
    let kept = if guard.opened.get() {
      guard.handled.set(true);
      Ok(DirectResource::from_fixed_slot(guard.slot, guard.lio.clone()))
    } else {
      Err(guard.open_error())
    };
    Step::Done(prev_out.append(kept))
  }
}

#[doc(hidden)]
pub struct KeepSeq<P> {
  prev: P,
  fd_id: u16,
}

impl<P> SeqNode for KeepSeq<P>
where
  P: SeqNode,
  P::Out: TupleAppend<io::Result<DirectResource>>,
{
  type Out = <P::Out as TupleAppend<io::Result<DirectResource>>>::Output;

  fn poll_seq(&mut self, cx: &mut Cx<'_>, seq: &mut SeqCtx) -> Step<Self::Out> {
    let prev_out = match self.prev.poll_seq(cx, seq) {
      Step::Done(out) => out,
      Step::Pending => return Step::Pending,
    };
    let slot =
      std::mem::replace(&mut seq.fds[self.fd_id as usize], SeqFd::Consumed);
    let kept = match slot {
      SeqFd::Open(res) => Ok(DirectResource::from_os(res)),
      SeqFd::Failed(Some(code)) => Err(io::Error::from_raw_os_error(code)),
      SeqFd::Failed(None) | SeqFd::Unopened | SeqFd::Consumed => {
        Err(cancelled_error())
      }
    };
    Step::Done(prev_out.append(kept))
  }
}

impl<Prev> ChainNode for KeepNode<Prev>
where
  Prev: ChainNode,
  Prev::Out: TupleAppend<io::Result<DirectResource>>,
  <Prev::Out as TupleAppend<io::Result<DirectResource>>>::Output: 'static,
{
  type Out = <Prev::Out as TupleAppend<io::Result<DirectResource>>>::Output;
  type Linked = KeepLinked<Prev::Linked>;
  type Seq = KeepSeq<Prev::Seq>;

  fn sqe_count(&self) -> usize {
    self.prev.sqe_count()
  }

  fn can_link_on_uring(&self, has_next: bool) -> bool {
    self.prev.can_link_on_uring(has_next)
  }

  fn submit_linked(
    self,
    cx: &mut Cx<'_>,
    slots: &[Rc<ChainSlotGuard>],
    has_next: bool,
  ) -> Self::Linked {
    let guard = Rc::clone(&slots[self.fd_id as usize]);
    let prev = self.prev.submit_linked(cx, slots, has_next);
    KeepLinked { prev, guard: Some(guard) }
  }

  fn into_seq(self, has_next: bool) -> Self::Seq {
    KeepSeq { prev: self.prev.into_seq(has_next), fd_id: self.fd_id }
  }

  fn set_tail_link(&mut self, link: crate::backend::LinkFlag) {
    self.prev.set_tail_link(link);
  }

  fn set_tail_timeout(&mut self, duration: Duration) {
    self.prev.set_tail_timeout(duration);
  }

  fn tail_is_creator(&self, fd_id: u16) -> bool {
    self.prev.tail_is_creator(fd_id)
  }
}

// ============================================================================
// Top-level runners (LinkedRunner / SeqRunner) -> ChainPoll<Out::Final>
// ============================================================================

struct LinkedRunner<L> {
  node: L,
  _slots: Vec<Rc<ChainSlotGuard>>,
}

impl<L> ChainPoll<<L::Out as ChainOutput>::Final> for LinkedRunner<L>
where
  L: LinkedNode,
  L::Out: ChainOutput,
{
  fn poll_chain(
    &mut self,
    cx: &mut Cx<'_>,
  ) -> Step<<L::Out as ChainOutput>::Final> {
    match self.node.poll_linked(cx) {
      Step::Done(out) => Step::Done(out.finish()),
      Step::Pending => Step::Pending,
    }
  }
}

struct SeqRunner<S> {
  node: S,
  seq: SeqCtx,
}

impl<S> ChainPoll<<S::Out as ChainOutput>::Final> for SeqRunner<S>
where
  S: SeqNode,
  S::Out: ChainOutput,
{
  fn poll_chain(
    &mut self,
    cx: &mut Cx<'_>,
  ) -> Step<<S::Out as ChainOutput>::Final> {
    match self.node.poll_seq(cx, &mut self.seq) {
      Step::Done(out) => Step::Done(out.finish()),
      Step::Pending => Step::Pending,
    }
  }
}

// ============================================================================
// Public fluent builder: Chain<'b, 'a, N>
// ============================================================================

/// Fluent builder for a linked chain of I/O operations, started via
/// [`Cx::chain`](crate::model::Cx::chain).
#[must_use = "a chain does nothing until `.submit()` is called"]
pub struct Chain<'b, 'a, N> {
  cx: &'b mut Cx<'a>,
  node: N,
  fds: Vec<Disposition>,
}

impl<'a> Cx<'a> {
  /// Starts building a linked chain of I/O operations.
  ///
  /// Call operations on the returned builder and finish with
  /// [`.submit()`](Chain::submit) to get a single [`Ticket`] yielding
  /// the flat tuple of step results.
  #[inline]
  pub fn chain<'b>(&'b mut self) -> Chain<'b, 'a, EmptyNode> {
    Chain { cx: self, node: EmptyNode, fds: Vec::new() }
  }
}

impl<'b, 'a, N: ChainNode> Chain<'b, 'a, N> {
  fn push_step<S>(self, step: S) -> Chain<'b, 'a, StepNode<N, S>>
  where
    S: ChainStep,
    N::Out: TupleAppend<S::Out>,
    <N::Out as TupleAppend<S::Out>>::Output: 'static,
  {
    Chain {
      cx: self.cx,
      node: StepNode {
        prev: self.node,
        step,
        link: crate::backend::LinkFlag::Soft,
        timeout: None,
      },
      fds: self.fds,
    }
  }

  /// Marks the immediately preceding operation as hard-linked
  /// (`IOSQE_IO_HARDLINK`): the next operation in the chain runs even if the
  /// preceding operation fails.
  #[inline]
  pub fn always(mut self) -> Self {
    self.node.set_tail_link(crate::backend::LinkFlag::Hard);
    self
  }

  /// Attaches a relative timeout (`IORING_OP_LINK_TIMEOUT` on `io_uring`,
  /// timer race on fallback) to the immediately preceding operation.
  ///
  /// Adds no extra element to the output tuple; if the timeout fires first,
  /// the preceding operation completes with [`io::ErrorKind::TimedOut`].
  #[inline]
  pub fn timeout(mut self, duration: Duration) -> Self {
    self.node.set_tail_timeout(duration);
    self
  }

  /// Reads at `offset` into `buf`.
  #[inline]
  pub fn read_at<B: IoBufMutVec>(
    self,
    fd: &impl ChainTarget,
    buf: B,
    offset: u64,
  ) -> Chain<'b, 'a, StepNode<N, ReadStep<B>>>
  where
    N::Out: TupleAppend<BufResult<usize, B>>,
    <N::Out as TupleAppend<BufResult<usize, B>>>::Output: 'static,
  {
    self.push_step(ReadStep {
      target: fd.to_chain_target(),
      buf,
      offset: Some(offset),
    })
  }

  /// Reads from the current file position into `buf`.
  #[inline]
  pub fn read<B: IoBufMutVec>(
    self,
    fd: &impl ChainTarget,
    buf: B,
  ) -> Chain<'b, 'a, StepNode<N, ReadStep<B>>>
  where
    N::Out: TupleAppend<BufResult<usize, B>>,
    <N::Out as TupleAppend<BufResult<usize, B>>>::Output: 'static,
  {
    self.push_step(ReadStep { target: fd.to_chain_target(), buf, offset: None })
  }

  /// Writes `buf` at `offset`.
  #[inline]
  pub fn write_at<B: IoBufVec + 'static>(
    self,
    fd: &impl ChainTarget,
    buf: B,
    offset: u64,
  ) -> Chain<'b, 'a, StepNode<N, WriteStep<B>>>
  where
    N::Out: TupleAppend<BufResult<usize, B>>,
    <N::Out as TupleAppend<BufResult<usize, B>>>::Output: 'static,
  {
    self.push_step(WriteStep {
      target: fd.to_chain_target(),
      buf,
      offset: Some(offset),
    })
  }

  /// Writes `buf` at the current file position.
  #[inline]
  pub fn write<B: IoBufVec + 'static>(
    self,
    fd: &impl ChainTarget,
    buf: B,
  ) -> Chain<'b, 'a, StepNode<N, WriteStep<B>>>
  where
    N::Out: TupleAppend<BufResult<usize, B>>,
    <N::Out as TupleAppend<BufResult<usize, B>>>::Output: 'static,
  {
    self.push_step(WriteStep {
      target: fd.to_chain_target(),
      buf,
      offset: None,
    })
  }

  /// Synchronizes `fd` to durable storage (`fsync`).
  #[inline]
  pub fn fsync(
    self,
    fd: &impl ChainTarget,
  ) -> Chain<'b, 'a, StepNode<N, StatusOp>>
  where
    N::Out: TupleAppend<io::Result<()>>,
    <N::Out as TupleAppend<io::Result<()>>>::Output: 'static,
  {
    self.push_step(StatusOp::Fsync {
      target: fd.to_chain_target(),
      data_only: false,
    })
  }

  /// Synchronizes `fd`'s data to durable storage (`fdatasync`).
  #[inline]
  pub fn fdatasync(
    self,
    fd: &impl ChainTarget,
  ) -> Chain<'b, 'a, StepNode<N, StatusOp>>
  where
    N::Out: TupleAppend<io::Result<()>>,
    <N::Out as TupleAppend<io::Result<()>>>::Output: 'static,
  {
    self.push_step(StatusOp::Fsync {
      target: fd.to_chain_target(),
      data_only: true,
    })
  }

  /// Resizes `fd` to `len` bytes.
  #[inline]
  pub fn ftruncate(
    self,
    fd: &impl ChainTarget,
    len: u64,
  ) -> Chain<'b, 'a, StepNode<N, StatusOp>>
  where
    N::Out: TupleAppend<io::Result<()>>,
    <N::Out as TupleAppend<io::Result<()>>>::Output: 'static,
  {
    self.push_step(StatusOp::Ftruncate { target: fd.to_chain_target(), len })
  }

  /// Receives from socket `fd` into `buf`.
  #[inline]
  pub fn recv<B: IoBufMutVec>(
    self,
    fd: &impl ChainTarget,
    buf: B,
    flags: Option<RecvFlags>,
  ) -> Chain<'b, 'a, StepNode<N, RecvStep<B>>>
  where
    N::Out: TupleAppend<BufResult<usize, B>>,
    <N::Out as TupleAppend<BufResult<usize, B>>>::Output: 'static,
  {
    self.push_step(RecvStep {
      target: fd.to_chain_target(),
      buf,
      flags: flags.unwrap_or(RecvFlags::empty()),
    })
  }

  /// Sends `buf` on socket `fd`.
  #[inline]
  pub fn send<B: IoBufVec + 'static>(
    self,
    fd: &impl ChainTarget,
    buf: B,
    flags: Option<SendFlags>,
  ) -> Chain<'b, 'a, StepNode<N, SendStep<B>>>
  where
    N::Out: TupleAppend<BufResult<usize, B>>,
    <N::Out as TupleAppend<BufResult<usize, B>>>::Output: 'static,
  {
    self.push_step(SendStep {
      target: fd.to_chain_target(),
      buf,
      flags: flags.unwrap_or(SendFlags::empty()),
    })
  }

  /// Connects socket `fd` to `addr`.
  #[inline]
  pub fn connect(
    self,
    fd: &impl ChainTarget,
    addr: SocketAddr,
  ) -> Chain<'b, 'a, StepNode<N, StatusOp>>
  where
    N::Out: TupleAppend<io::Result<()>>,
    <N::Out as TupleAppend<io::Result<()>>>::Output: 'static,
  {
    self.push_step(StatusOp::Connect {
      target: fd.to_chain_target(),
      addr: socket_addr_into_buf(addr),
    })
  }

  /// Shuts down part or all of socket `fd`.
  #[inline]
  pub fn shutdown(
    self,
    fd: &impl ChainTarget,
    how: ShutdownHow,
  ) -> Chain<'b, 'a, StepNode<N, StatusOp>>
  where
    N::Out: TupleAppend<io::Result<()>>,
    <N::Out as TupleAppend<io::Result<()>>>::Output: 'static,
  {
    self.push_step(StatusOp::Shutdown { target: fd.to_chain_target(), how })
  }

  /// Reads metadata of open descriptor `fd`.
  #[inline]
  pub fn fstat(
    self,
    fd: &impl ChainTarget,
  ) -> Chain<'b, 'a, StepNode<N, StatStep>>
  where
    N::Out: TupleAppend<io::Result<FileStat>>,
    <N::Out as TupleAppend<io::Result<FileStat>>>::Output: 'static,
  {
    self.push_step(StatStep::Fd(fd.to_chain_target()))
  }

  /// Reads metadata of `path` relative to directory `dir`.
  #[inline]
  pub fn statat(
    self,
    dir: &impl crate::api::resource::AsResource,
    path: CString,
    follow_symlinks: bool,
  ) -> Chain<'b, 'a, StepNode<N, StatStep>>
  where
    N::Out: TupleAppend<io::Result<FileStat>>,
    <N::Out as TupleAppend<io::Result<FileStat>>>::Output: 'static,
  {
    self.push_step(StatStep::Path {
      dir: dir.as_resource().clone(),
      path,
      follow_symlinks,
    })
  }

  /// Removes `path` relative to directory `dir`.
  #[inline]
  pub fn unlinkat(
    self,
    dir: &impl crate::api::resource::AsResource,
    path: CString,
    kind: UnlinkKind,
  ) -> Chain<'b, 'a, StepNode<N, StatusOp>>
  where
    N::Out: TupleAppend<io::Result<()>>,
    <N::Out as TupleAppend<io::Result<()>>>::Output: 'static,
  {
    self.push_step(StatusOp::UnlinkAt {
      dir: dir.as_resource().clone(),
      path,
      kind,
    })
  }

  /// Creates directory `path` relative to `dir`.
  #[inline]
  pub fn mkdirat(
    self,
    dir: &impl crate::api::resource::AsResource,
    path: CString,
    mode: FileMode,
  ) -> Chain<'b, 'a, StepNode<N, StatusOp>>
  where
    N::Out: TupleAppend<io::Result<()>>,
    <N::Out as TupleAppend<io::Result<()>>>::Output: 'static,
  {
    self.push_step(StatusOp::MkdirAt {
      dir: dir.as_resource().clone(),
      path,
      mode,
    })
  }

  /// Renames `old_path` relative to `old_dir` to `new_path` relative to `new_dir`.
  #[inline]
  pub fn renameat(
    self,
    old_dir: &impl crate::api::resource::AsResource,
    old_path: CString,
    new_dir: &impl crate::api::resource::AsResource,
    new_path: CString,
  ) -> Chain<'b, 'a, StepNode<N, StatusOp>>
  where
    N::Out: TupleAppend<io::Result<()>>,
    <N::Out as TupleAppend<io::Result<()>>>::Output: 'static,
  {
    self.push_step(StatusOp::RenameAt {
      old_dir: old_dir.as_resource().clone(),
      old_path,
      new_dir: new_dir.as_resource().clone(),
      new_path,
    })
  }

  /// Opens `path` relative to `dir` into a direct fixed-file slot (or OS fd on
  /// fallback) and passes a move-only [`ChainFd`] into `body`.
  ///
  /// Appends `io::Result<()>` for the open followed by any outputs added inside
  /// `body`. If `body` neither closes nor keeps the `ChainFd`, a hard-linked
  /// close is automatically appended.
  pub fn openat<N2, F>(
    mut self,
    dir: &impl crate::api::resource::AsResource,
    path: CString,
    flags: OpenFlags,
    mode: FileMode,
    body: F,
  ) -> Chain<'b, 'a, CloseNode<N2>>
  where
    N::Out: TupleAppend<io::Result<()>>,
    <N::Out as TupleAppend<io::Result<()>>>::Output: 'static,
    N2: ChainNode,
    F: FnOnce(
      ChainFd,
      Chain<'b, 'a, CreateNode<N, OpenAtStep>>,
    ) -> Chain<'b, 'a, N2>,
  {
    let fd_id = self.fds.len() as u16;
    self.fds.push(Disposition::Open);
    let inner = Chain {
      cx: self.cx,
      node: CreateNode {
        prev: self.node,
        step: OpenAtStep {
          fd_id,
          dir: dir.as_resource().clone(),
          path,
          flags,
          mode,
        },
        link: crate::backend::LinkFlag::Soft,
        timeout: None,
      },
      fds: self.fds,
    };
    let mut after = body(ChainFd { id: fd_id }, inner);
    let auto_close = after.fds[fd_id as usize] == Disposition::Open;
    if auto_close {
      after.fds[fd_id as usize] = Disposition::Closed;
      if !after.node.tail_is_creator(fd_id) {
        after.node.set_tail_link(crate::backend::LinkFlag::Hard);
      }
    }
    Chain {
      cx: after.cx,
      node: CloseNode {
        prev: after.node,
        target: CloseTarget::Chain(fd_id),
        active: auto_close,
        link: crate::backend::LinkFlag::Soft,
      },
      fds: after.fds,
    }
  }

  /// Accepts a connection from `listener` into a direct fixed-file slot (or OS
  /// fd on fallback) and passes a move-only [`ChainFd`] into `body`.
  ///
  /// Appends `io::Result<SocketAddr>` for the peer address followed by any
  /// outputs added inside `body`.
  pub fn accept<N2, F>(
    mut self,
    listener: &impl ChainTarget,
    body: F,
  ) -> Chain<'b, 'a, CloseNode<N2>>
  where
    N::Out: TupleAppend<io::Result<SocketAddr>>,
    <N::Out as TupleAppend<io::Result<SocketAddr>>>::Output: 'static,
    N2: ChainNode,
    F: FnOnce(
      ChainFd,
      Chain<'b, 'a, CreateNode<N, AcceptStep>>,
    ) -> Chain<'b, 'a, N2>,
  {
    let fd_id = self.fds.len() as u16;
    self.fds.push(Disposition::Open);
    let inner = Chain {
      cx: self.cx,
      node: CreateNode {
        prev: self.node,
        step: AcceptStep { fd_id, listener: listener.to_chain_target() },
        link: crate::backend::LinkFlag::Soft,
        timeout: None,
      },
      fds: self.fds,
    };
    let mut after = body(ChainFd { id: fd_id }, inner);
    let auto_close = after.fds[fd_id as usize] == Disposition::Open;
    if auto_close {
      after.fds[fd_id as usize] = Disposition::Closed;
      if !after.node.tail_is_creator(fd_id) {
        after.node.set_tail_link(crate::backend::LinkFlag::Hard);
      }
    }
    Chain {
      cx: after.cx,
      node: CloseNode {
        prev: after.node,
        target: CloseTarget::Chain(fd_id),
        active: auto_close,
        link: crate::backend::LinkFlag::Soft,
      },
      fds: after.fds,
    }
  }

  /// Creates a socket into a direct fixed-file slot (or OS fd on fallback) and
  /// passes a move-only [`ChainFd`] into `body`.
  ///
  /// Appends `io::Result<()>` for socket creation followed by any outputs added
  /// inside `body`.
  pub fn socket<N2, F>(
    mut self,
    domain: SockDomain,
    ty: SockType,
    proto: SockProto,
    body: F,
  ) -> Chain<'b, 'a, CloseNode<N2>>
  where
    N::Out: TupleAppend<io::Result<()>>,
    <N::Out as TupleAppend<io::Result<()>>>::Output: 'static,
    N2: ChainNode,
    F: FnOnce(
      ChainFd,
      Chain<'b, 'a, CreateNode<N, SocketStep>>,
    ) -> Chain<'b, 'a, N2>,
  {
    let fd_id = self.fds.len() as u16;
    self.fds.push(Disposition::Open);
    let inner = Chain {
      cx: self.cx,
      node: CreateNode {
        prev: self.node,
        step: SocketStep { fd_id, domain, ty, proto },
        link: crate::backend::LinkFlag::Soft,
        timeout: None,
      },
      fds: self.fds,
    };
    let mut after = body(ChainFd { id: fd_id }, inner);
    let auto_close = after.fds[fd_id as usize] == Disposition::Open;
    if auto_close {
      after.fds[fd_id as usize] = Disposition::Closed;
      if !after.node.tail_is_creator(fd_id) {
        after.node.set_tail_link(crate::backend::LinkFlag::Hard);
      }
    }
    Chain {
      cx: after.cx,
      node: CloseNode {
        prev: after.node,
        target: CloseTarget::Chain(fd_id),
        active: auto_close,
        link: crate::backend::LinkFlag::Soft,
      },
      fds: after.fds,
    }
  }

  /// Closes a [`ChainFd`] (or an owned [`DirectResource`]) as part of the
  /// chain.
  ///
  /// Adds no extra element to the output tuple. When closing a [`ChainFd`]
  /// after one or more operations on it, the immediately preceding operation
  /// is automatically hard-linked (`IOSQE_IO_HARDLINK`) so that errors (such as
  /// `EISDIR` on a read) still close the descriptor cleanly.
  pub fn close(mut self, fd: impl ChainClose) -> Chain<'b, 'a, CloseNode<N>> {
    let target = fd.into_close_target();
    match &target {
      CloseTarget::Chain(id) => {
        self.fds[*id as usize] = Disposition::Closed;
        if !self.node.tail_is_creator(*id) {
          self.node.set_tail_link(crate::backend::LinkFlag::Hard);
        }
      }
      CloseTarget::Direct(_) => {}
    }
    Chain {
      cx: self.cx,
      node: CloseNode {
        prev: self.node,
        target,
        active: true,
        link: crate::backend::LinkFlag::Soft,
      },
      fds: self.fds,
    }
  }

  /// Keeps a chain-created [`ChainFd`] open after the chain completes,
  /// promoting it to a [`DirectResource`] appended to the output tuple.
  pub fn keep(mut self, fd: ChainFd) -> Chain<'b, 'a, KeepNode<N>>
  where
    N::Out: TupleAppend<io::Result<DirectResource>>,
    <N::Out as TupleAppend<io::Result<DirectResource>>>::Output: 'static,
  {
    self.fds[fd.id as usize] = Disposition::Kept;
    Chain {
      cx: self.cx,
      node: KeepNode { prev: self.node, fd_id: fd.id },
      fds: self.fds,
    }
  }

  /// Submits the chain and returns a single [`Ticket`] yielding the flat tuple
  /// of step results.
  pub fn submit(self) -> Ticket<<N::Out as ChainOutput>::Final>
  where
    N::Out: ChainOutput,
  {
    let sqe_count = self.node.sqe_count();
    let fd_count = self.fds.len();

    let can_link = sqe_count > 0
      && self.node.can_link_on_uring(false)
      && self.cx.lio().supports_chains()
      && (fd_count == 0 || self.cx.lio().supports_direct_fds())
      && self.cx.lio().has_free_slots(sqe_count)
      && self.cx.lio().reserve_sqes(sqe_count);

    if can_link {
      let weak_lio = self.cx.lio().downgrade();
      let mut slots = Vec::with_capacity(fd_count);
      let mut all_alloc = true;
      for _ in 0..fd_count {
        if let Some(slot) = self.cx.lio().alloc_fixed_slot() {
          slots.push(ChainSlotGuard::new(slot, weak_lio.clone()));
        } else {
          all_alloc = false;
          break;
        }
      }
      if all_alloc {
        let linked = self.node.submit_linked(self.cx, &slots, false);
        return Ticket::from_chain(Box::new(LinkedRunner {
          node: linked,
          _slots: slots,
        }));
      }
      // Drop partially allocated guards -> releases fixed slots cleanly.
      drop(slots);
    }

    // Portable sequential fallback (also handles empty chains cleanly).
    let seq = self.node.into_seq(false);
    let mut runner = SeqRunner { node: seq, seq: SeqCtx::new(fd_count) };
    // Start the first step immediately so the model is woken on completion.
    match runner.poll_chain(self.cx) {
      Step::Done(out) => Ticket::done(out),
      Step::Pending => Ticket::from_chain(Box::new(runner)),
    }
  }
}
