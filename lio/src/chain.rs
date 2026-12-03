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

use std::ffi::CString;
use std::io;
use std::net::SocketAddr;
use std::ptr::NonNull;
use std::time::Duration;

use crate::alloc::AllocHandle;
use crate::api::op::ChainOp;
use crate::api::ops::{
  filled, held, lend_msg_recv, lend_msg_send, lend_readable, lend_writable,
};
use crate::api::resource::{
  AsDescriptor, Descriptor, DirectResource, Resource,
};
use crate::backend::op::{
  FileMode, FileStat, MsgBuf, MsgBufMut, Op, OpFd, OpTag, OpenFlags, RawBuf,
  RawBufMut, ReadFlags, RecvFlags, SendFlags, ShutdownHow, SockDomain,
  SockProto, SockType, SocketAddrBuf, StatTarget, UnlinkKind, WriteFlags,
  socket_addr_from_buf, socket_addr_into_buf,
};
use crate::backend::{ChainEdge, ChainStepDesc, LinkFlag};
use crate::model::{ChainPoll, Cx, Step, Ticket};
use crate::registration::Regions;
use crate::{BufResult, IoBufMutVec, IoBufVec};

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

const MAX_CHAIN_FDS: usize = 12;
const MAX_CHAIN_STEPS: usize = 32;
const SEQ_INLINE_FDS: usize = 4;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Disposition {
  Open,
  Closed,
  Kept,
}

struct FdDispositions {
  items: [Disposition; MAX_CHAIN_FDS],
  len: u8,
}

impl FdDispositions {
  #[inline]
  const fn new() -> Self {
    Self { items: [Disposition::Open; MAX_CHAIN_FDS], len: 0 }
  }

  #[inline]
  fn len(&self) -> usize {
    usize::from(self.len)
  }

  #[inline]
  fn push(&mut self, disp: Disposition) -> u16 {
    let idx = usize::from(self.len);
    assert!(idx < MAX_CHAIN_FDS);
    self.items[idx] = disp;
    self.len += 1;
    idx as u16
  }

  #[inline]
  fn transition(&mut self, id: u16, expected: Disposition, next: Disposition) {
    let idx = usize::from(id);
    assert!(idx < usize::from(self.len));
    assert!(self.items[idx] == expected);
    self.items[idx] = next;
  }
}

impl std::ops::Index<usize> for FdDispositions {
  type Output = Disposition;

  #[inline]
  fn index(&self, index: usize) -> &Self::Output {
    assert!(index < usize::from(self.len));
    &self.items[index]
  }
}

#[doc(hidden)]
pub struct ChainSlots {
  items: [Option<DirectResource>; MAX_CHAIN_FDS],
  len: u8,
}

impl ChainSlots {
  #[inline]
  fn new() -> Self {
    Self { items: [const { None }; MAX_CHAIN_FDS], len: 0 }
  }

  #[inline]
  fn push(&mut self, direct: DirectResource) {
    let idx = usize::from(self.len);
    assert!(idx < MAX_CHAIN_FDS);
    assert!(direct.is_direct());
    self.items[idx] = Some(direct);
    self.len += 1;
  }

  #[inline]
  fn get(&self, id: u16) -> &DirectResource {
    let idx = usize::from(id);
    assert!(idx < usize::from(self.len));
    let Some(slot) = self.items[idx].as_ref() else {
      unreachable!("chain fixed slot missing");
    };
    slot
  }
}

#[inline]
fn cancelled_error() -> io::Error {
  io::Error::new(io::ErrorKind::Interrupted, "operation cancelled")
}

#[inline]
fn timed_out_error() -> io::Error {
  io::Error::new(io::ErrorKind::TimedOut, "operation timed out")
}

#[inline]
fn replace_result_err<T>(res: &mut io::Result<T>, err: io::Error) {
  if res.is_err() {
    *res = Err(err);
  }
}

#[inline]
fn total_buf_len<B: IoBufVec>(buf: &B) -> usize {
  let count = buf.buf_count().min(crate::buf::IOV_COUNT_MAX);
  let mut total = 0usize;
  for i in 0..count {
    total = total.saturating_add(buf.buf(i).len());
  }
  total
}

#[inline]
fn is_short_or_err<B: IoBufVec>(out: &BufResult<usize, B>) -> bool {
  match out.0 {
    Ok(written) => written < total_buf_len(&out.1),
    Err(_) => true,
  }
}

fn resolve_linked_desc(target: &TargetRef, slots: &ChainSlots) -> Descriptor {
  match target {
    TargetRef::Chain(id) => Descriptor::Direct(slots.get(*id).clone()),
    TargetRef::External(desc) => desc.clone(),
  }
}

fn target_uses_direct(target: &TargetRef) -> bool {
  match target {
    TargetRef::Chain(_) => true,
    TargetRef::External(Descriptor::Direct(d)) => d.is_direct(),
    TargetRef::External(Descriptor::Os(_)) => false,
  }
}

fn target_valid_for_linked(target: &TargetRef, lio: &crate::Lio) -> bool {
  match target {
    TargetRef::Chain(_) => true,
    TargetRef::External(desc) => desc.validate_for(lio).is_ok(),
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

fn submit_link_timeout(
  cx: &mut Cx<'_>,
  duration: Duration,
  link: LinkFlag,
) -> Ticket<io::Result<()>> {
  cx.submit_chain(
    (duration, link),
    |(duration, link)| ChainOp::LinkTimeout(*duration, *link),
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

enum SeqFds {
  Inline { items: [SeqFd; SEQ_INLINE_FDS], len: u8 },
  Heap(Vec<SeqFd, AllocHandle>),
}

impl SeqFds {
  fn new_in(fd_count: usize, alloc: AllocHandle) -> Self {
    if fd_count <= SEQ_INLINE_FDS {
      Self::Inline {
        items: [const { SeqFd::Unopened }; SEQ_INLINE_FDS],
        len: fd_count as u8,
      }
    } else {
      let mut fds = Vec::with_capacity_in(fd_count, alloc);
      fds.resize_with(fd_count, || SeqFd::Unopened);
      Self::Heap(fds)
    }
  }
}

impl std::ops::Deref for SeqFds {
  type Target = [SeqFd];

  #[inline]
  fn deref(&self) -> &[SeqFd] {
    match self {
      Self::Inline { items, len } => &items[..usize::from(*len)],
      Self::Heap(vec) => vec.as_slice(),
    }
  }
}

impl std::ops::DerefMut for SeqFds {
  #[inline]
  fn deref_mut(&mut self) -> &mut [SeqFd] {
    match self {
      Self::Inline { items, len } => &mut items[..usize::from(*len)],
      Self::Heap(vec) => vec.as_mut_slice(),
    }
  }
}

#[doc(hidden)]
pub struct SeqCtx {
  fds: SeqFds,
  failed: bool,
}

impl SeqCtx {
  fn new_in(fd_count: usize, alloc: AllocHandle) -> Self {
    Self { fds: SeqFds::new_in(fd_count, alloc), failed: false }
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
    slots: &ChainSlots,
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
  fn breaks_soft_link(out: &Self::Out) -> bool;
  #[doc(hidden)]
  fn replace_err(out: &mut Self::Out, err: io::Error);
  #[doc(hidden)]
  fn is_creator_of(&self, _fd_id: u16) -> bool {
    false
  }

  #[doc(hidden)]
  fn step_desc(
    &self,
    lio: &crate::Lio,
    link: LinkFlag,
    has_timeout: bool,
  ) -> Option<ChainStepDesc>;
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
    slots: &ChainSlots,
    link: LinkFlag,
  ) -> Ticket<Self::Out> {
    let desc = resolve_linked_desc(&self.target, slots);
    cx.submit_chain_lending(
      (desc, Some(self.buf), self.offset, link),
      |(desc, buf, offset, link), regions: &mut Regions<RawBufMut<'static>>| {
        lend_writable(held(buf.as_mut()), regions, |ptr, len| {
          // SAFETY: buffer lives in the pinned lending payload until completion.
          unsafe { RawBufMut::from_raw_parts(ptr.as_ptr(), len) }
        });
        // SAFETY: `desc` was validated for this driver and stays pinned until
        // completion; `borrowed_lent!` prevents dropping OS aliases.
        let fd = unsafe { desc.alias_op_fd() };
        ChainOp::Io(
          borrowed_lent!(Op::Read {
            fd,
            iovecs: regions.as_ptr().cast(),
            iov_count: regions.count(),
            offset: *offset,
            flags: ReadFlags::empty(),
          }),
          ChainEdge { link: *link, target_slot: None },
        )
      },
      |(_, buf, _, _), regions, done| {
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

  fn breaks_soft_link(out: &Self::Out) -> bool {
    out.0.is_err()
  }

  fn replace_err(out: &mut Self::Out, err: io::Error) {
    replace_result_err(&mut out.0, err);
  }

  fn step_desc(
    &self,
    lio: &crate::Lio,
    link: LinkFlag,
    has_timeout: bool,
  ) -> Option<ChainStepDesc> {
    if !target_valid_for_linked(&self.target, lio) {
      return None;
    }
    Some(ChainStepDesc {
      op: OpTag::Read,
      link,
      uses_direct: target_uses_direct(&self.target),
      creates_direct: false,
      has_timeout,
    })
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
    slots: &ChainSlots,
    link: LinkFlag,
  ) -> Ticket<Self::Out> {
    let desc = resolve_linked_desc(&self.target, slots);
    cx.submit_chain_lending(
      (desc, Some(self.buf), self.offset, link),
      |(desc, buf, offset, link), regions: &mut Regions<RawBuf<'static>>| {
        lend_readable(held(buf.as_ref()), regions, |ptr, len| {
          // SAFETY: buffer lives in the pinned lending payload until completion.
          unsafe { RawBuf::from_raw_parts(ptr.cast_mut(), len) }
        });
        // SAFETY: `desc` was validated for this driver and stays pinned until
        // completion; `borrowed_lent!` prevents dropping OS aliases.
        let fd = unsafe { desc.alias_op_fd() };
        ChainOp::Io(
          borrowed_lent!(Op::Write {
            fd,
            iovecs: regions.as_ptr().cast(),
            iov_count: regions.count(),
            offset: *offset,
            flags: WriteFlags::empty(),
          }),
          ChainEdge { link: *link, target_slot: None },
        )
      },
      |(_, buf, _, _), _, done| (done.count(), held(buf.take())),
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

  fn breaks_soft_link(out: &Self::Out) -> bool {
    is_short_or_err(out)
  }

  fn replace_err(out: &mut Self::Out, err: io::Error) {
    replace_result_err(&mut out.0, err);
  }

  fn step_desc(
    &self,
    lio: &crate::Lio,
    link: LinkFlag,
    has_timeout: bool,
  ) -> Option<ChainStepDesc> {
    if !target_valid_for_linked(&self.target, lio) {
      return None;
    }
    Some(ChainStepDesc {
      op: OpTag::Write,
      link,
      uses_direct: target_uses_direct(&self.target),
      creates_direct: false,
      has_timeout,
    })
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
    slots: &ChainSlots,
    link: LinkFlag,
  ) -> Ticket<Self::Out> {
    let desc = resolve_linked_desc(&self.target, slots);
    cx.submit_chain_lending(
      (desc, Some(self.buf), self.flags, link),
      |(desc, buf, flags, link), regions: &mut Regions<MsgBufMut>| {
        let msg = lend_msg_recv(held(buf.as_mut()), regions, None);
        // SAFETY: `desc` was validated for this driver and stays pinned until
        // completion; `borrowed_lent!` prevents dropping OS aliases.
        let fd = unsafe { desc.alias_op_fd() };
        ChainOp::Io(
          borrowed_lent!(Op::Recv { fd, msg, flags: *flags }),
          ChainEdge { link: *link, target_slot: None },
        )
      },
      |(_, buf, _, _), regions, done| {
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

  fn breaks_soft_link(out: &Self::Out) -> bool {
    out.0.is_err()
  }

  fn replace_err(out: &mut Self::Out, err: io::Error) {
    replace_result_err(&mut out.0, err);
  }

  fn step_desc(
    &self,
    lio: &crate::Lio,
    link: LinkFlag,
    has_timeout: bool,
  ) -> Option<ChainStepDesc> {
    if !target_valid_for_linked(&self.target, lio) {
      return None;
    }
    Some(ChainStepDesc {
      op: OpTag::Recv,
      link,
      uses_direct: target_uses_direct(&self.target),
      creates_direct: false,
      has_timeout,
    })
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
    slots: &ChainSlots,
    link: LinkFlag,
  ) -> Ticket<Self::Out> {
    let desc = resolve_linked_desc(&self.target, slots);
    cx.submit_chain_lending(
      (desc, Some(self.buf), self.flags, link),
      |(desc, buf, flags, link), regions: &mut Regions<MsgBuf>| {
        let msg = lend_msg_send(held(buf.as_ref()), regions, None);
        // SAFETY: `desc` was validated for this driver and stays pinned until
        // completion; `borrowed_lent!` prevents dropping OS aliases.
        let fd = unsafe { desc.alias_op_fd() };
        ChainOp::Io(
          borrowed_lent!(Op::Send { fd, msg, flags: *flags }),
          ChainEdge { link: *link, target_slot: None },
        )
      },
      |(_, buf, _, _), _, done| (done.count(), held(buf.take())),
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

  fn breaks_soft_link(out: &Self::Out) -> bool {
    is_short_or_err(out)
  }

  fn replace_err(out: &mut Self::Out, err: io::Error) {
    replace_result_err(&mut out.0, err);
  }

  fn step_desc(
    &self,
    lio: &crate::Lio,
    link: LinkFlag,
    has_timeout: bool,
  ) -> Option<ChainStepDesc> {
    if !target_valid_for_linked(&self.target, lio) {
      return None;
    }
    Some(ChainStepDesc {
      op: OpTag::Send,
      link,
      uses_direct: target_uses_direct(&self.target),
      creates_direct: false,
      has_timeout,
    })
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
  Bind {
    target: TargetRef,
    addr: SocketAddrBuf,
  },
  Listen {
    target: TargetRef,
    backlog: i32,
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

fn resolve_linked_fd(
  target: &TargetRef,
  slots: &ChainSlots,
  lio: &crate::Lio,
) -> (Option<Descriptor>, OpFd) {
  let d = resolve_linked_desc(target, slots);
  let fd = d
    .owned_op_fd(lio)
    .unwrap_or_else(|_| unreachable!("validated before submit_linked"));
  (Some(d), fd)
}

impl ChainStep for StatusOp {
  type Out = io::Result<()>;

  fn submit_linked(
    self,
    cx: &mut Cx<'_>,
    slots: &ChainSlots,
    link: LinkFlag,
  ) -> Ticket<Self::Out> {
    let lio = cx.lio();
    let (desc, op) = match self {
      StatusOp::Fsync { target, data_only } => {
        let (d, fd) = resolve_linked_fd(&target, slots, lio);
        (d, Op::Fsync { fd, data_only })
      }
      StatusOp::Ftruncate { target, len } => {
        let (d, fd) = resolve_linked_fd(&target, slots, lio);
        (d, Op::Ftruncate { fd, len })
      }
      StatusOp::Connect { target, addr } => {
        let (d, fd) = resolve_linked_fd(&target, slots, lio);
        (d, Op::Connect { fd, addr })
      }
      StatusOp::Bind { target, addr } => {
        let (d, fd) = resolve_linked_fd(&target, slots, lio);
        (d, Op::Bind { fd, addr })
      }
      StatusOp::Listen { target, backlog } => {
        let (d, fd) = resolve_linked_fd(&target, slots, lio);
        (d, Op::Listen { fd, backlog })
      }
      StatusOp::Shutdown { target, how } => {
        let (d, fd) = resolve_linked_fd(&target, slots, lio);
        (d, Op::Shutdown { fd, how })
      }
      StatusOp::UnlinkAt { dir, path, kind } => {
        (None, Op::UnlinkAt { dir_fd: dir, path, kind })
      }
      StatusOp::MkdirAt { dir, path, mode } => {
        (None, Op::MkdirAt { dir_fd: dir, path, mode })
      }
      StatusOp::RenameAt { old_dir, old_path, new_dir, new_path } => (
        None,
        Op::RenameAt {
          old_dir_fd: old_dir,
          old_path,
          new_dir_fd: new_dir,
          new_path,
        },
      ),
    };
    cx.submit_chain(
      (desc, Some(op), link),
      |(_, op, link)| {
        ChainOp::Io(
          borrowed_op!(held(op.take())),
          ChainEdge { link: *link, target_slot: None },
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
      StatusOp::Bind { target, addr } => {
        let Some(desc) = resolve_seq(&target, &seq.fds) else {
          return Err(Err(cancelled_error()));
        };
        Ok(cx.bind(desc, addr))
      }
      StatusOp::Listen { target, backlog } => {
        let Some(desc) = resolve_seq(&target, &seq.fds) else {
          return Err(Err(cancelled_error()));
        };
        Ok(cx.listen(desc, backlog))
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

  fn breaks_soft_link(out: &Self::Out) -> bool {
    out.is_err()
  }

  fn replace_err(out: &mut Self::Out, err: io::Error) {
    replace_result_err(out, err);
  }

  fn step_desc(
    &self,
    lio: &crate::Lio,
    link: LinkFlag,
    has_timeout: bool,
  ) -> Option<ChainStepDesc> {
    let (op, target) = match self {
      StatusOp::Fsync { target, .. } => (OpTag::Fsync, Some(target)),
      StatusOp::Ftruncate { target, .. } => (OpTag::Ftruncate, Some(target)),
      StatusOp::Connect { target, .. } => (OpTag::Connect, Some(target)),
      StatusOp::Bind { target, .. } => (OpTag::Bind, Some(target)),
      StatusOp::Listen { target, .. } => (OpTag::Listen, Some(target)),
      StatusOp::Shutdown { target, .. } => (OpTag::Shutdown, Some(target)),
      StatusOp::UnlinkAt { .. } => (OpTag::UnlinkAt, None),
      StatusOp::MkdirAt { .. } => (OpTag::MkdirAt, None),
      StatusOp::RenameAt { .. } => (OpTag::RenameAt, None),
    };
    if let Some(target) = target
      && !target_valid_for_linked(target, lio)
    {
      return None;
    }
    Some(ChainStepDesc {
      op,
      link,
      uses_direct: target.is_some_and(target_uses_direct),
      creates_direct: false,
      has_timeout,
    })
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
    slots: &ChainSlots,
    link: LinkFlag,
  ) -> Ticket<Self::Out> {
    let (desc, target) = match self {
      StatStep::Fd(target) => {
        let d = resolve_linked_desc(&target, slots);
        let Some(fd) = d.owned_op_fd(cx.lio()).ok().and_then(OpFd::into_os)
        else {
          unreachable!("StatStep only runs linked on OS descriptors");
        };
        (Some(d), StatTarget::Fd { fd })
      }
      StatStep::Path { dir, path, follow_symlinks } => {
        (None, StatTarget::Path { dir_fd: dir, path, follow_symlinks })
      }
    };
    cx.submit_chain(
      (desc, Some(target), FileStat::zeroed(), link),
      |(_, target, out, link)| {
        ChainOp::Io(
          borrowed_op!(Op::Stat {
            target: held(target.take()),
            out: NonNull::from(out),
          }),
          ChainEdge { link: *link, target_slot: None },
        )
      },
      |(_, _, out, _), done| done.status().map(|()| *out),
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
        let fd = match desc.owned_op_fd(cx.lio()) {
          Ok(OpFd::Os(fd)) => fd,
          Ok(OpFd::Direct(_)) => {
            return Err(Err(io::Error::new(
              io::ErrorKind::Unsupported,
              "fstat is not supported on a ring-local direct descriptor",
            )));
          }
          Err(err) => return Err(Err(err)),
        };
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

  fn breaks_soft_link(out: &Self::Out) -> bool {
    out.is_err()
  }

  fn replace_err(out: &mut Self::Out, err: io::Error) {
    replace_result_err(out, err);
  }

  fn step_desc(
    &self,
    lio: &crate::Lio,
    link: LinkFlag,
    has_timeout: bool,
  ) -> Option<ChainStepDesc> {
    let uses_direct = match self {
      StatStep::Fd(target) => {
        if !target_valid_for_linked(target, lio) {
          return None;
        }
        target_uses_direct(target)
      }
      StatStep::Path { .. } => false,
    };
    if uses_direct {
      return None;
    }
    Some(ChainStepDesc {
      op: OpTag::Stat,
      link,
      uses_direct: false,
      creates_direct: false,
      has_timeout,
    })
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
    slots: &ChainSlots,
    link: LinkFlag,
  ) -> Ticket<Self::Out> {
    let target_direct = slots.get(self.fd_id).clone();
    let target_slot = target_direct.fixed_slot();
    let op = Op::OpenAt {
      dir_fd: self.dir,
      path: self.path,
      flags: self.flags,
      mode: self.mode,
    };
    cx.submit_chain(
      (target_direct, Some(op), target_slot, link),
      |(_, op, target_slot, link)| {
        ChainOp::Io(
          borrowed_op!(held(op.take())),
          ChainEdge { link: *link, target_slot: *target_slot },
        )
      },
      |(target_direct, _, _, _), done| {
        target_direct.record_chain_open(&done);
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

  fn breaks_soft_link(out: &Self::Out) -> bool {
    out.is_err()
  }

  fn replace_err(out: &mut Self::Out, err: io::Error) {
    replace_result_err(out, err);
  }

  fn is_creator_of(&self, fd_id: u16) -> bool {
    self.fd_id == fd_id
  }

  fn step_desc(
    &self,
    _lio: &crate::Lio,
    link: LinkFlag,
    has_timeout: bool,
  ) -> Option<ChainStepDesc> {
    Some(ChainStepDesc {
      op: OpTag::OpenAt,
      link,
      uses_direct: false,
      creates_direct: true,
      has_timeout,
    })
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
    slots: &ChainSlots,
    link: LinkFlag,
  ) -> Ticket<Self::Out> {
    let l_desc = resolve_linked_desc(&self.listener, slots);
    let target_direct = slots.get(self.fd_id).clone();
    let target_slot = target_direct.fixed_slot();
    cx.submit_chain(
      (l_desc, target_direct, SocketAddrBuf::unspecified(), target_slot, link),
      |(l_desc, _, addr, target_slot, link)| {
        // SAFETY: `l_desc` was validated for this driver and stays pinned until
        // completion; `borrowed_lent!` prevents dropping OS aliases.
        let fd = unsafe { l_desc.alias_op_fd() };
        ChainOp::Io(
          borrowed_lent!(Op::Accept { fd, addr: NonNull::from(addr) }),
          ChainEdge { link: *link, target_slot: *target_slot },
        )
      },
      |(_, target_direct, addr, _, _), done| {
        target_direct.record_chain_open(&done);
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

  fn breaks_soft_link(out: &Self::Out) -> bool {
    out.is_err()
  }

  fn replace_err(out: &mut Self::Out, err: io::Error) {
    replace_result_err(out, err);
  }

  fn is_creator_of(&self, fd_id: u16) -> bool {
    self.fd_id == fd_id
  }

  fn step_desc(
    &self,
    lio: &crate::Lio,
    link: LinkFlag,
    has_timeout: bool,
  ) -> Option<ChainStepDesc> {
    if !target_valid_for_linked(&self.listener, lio) {
      return None;
    }
    Some(ChainStepDesc {
      op: OpTag::Accept,
      link,
      uses_direct: target_uses_direct(&self.listener),
      creates_direct: true,
      has_timeout,
    })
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
    slots: &ChainSlots,
    link: LinkFlag,
  ) -> Ticket<Self::Out> {
    let target_direct = slots.get(self.fd_id).clone();
    let target_slot = target_direct.fixed_slot();
    let op = Op::Socket { domain: self.domain, ty: self.ty, proto: self.proto };
    cx.submit_chain(
      (target_direct, Some(op), target_slot, link),
      |(_, op, target_slot, link)| {
        ChainOp::Io(
          borrowed_op!(held(op.take())),
          ChainEdge { link: *link, target_slot: *target_slot },
        )
      },
      |(target_direct, _, _, _), done| {
        target_direct.record_chain_open(&done);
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

  fn breaks_soft_link(out: &Self::Out) -> bool {
    out.is_err()
  }

  fn replace_err(out: &mut Self::Out, err: io::Error) {
    replace_result_err(out, err);
  }

  fn is_creator_of(&self, fd_id: u16) -> bool {
    self.fd_id == fd_id
  }

  fn step_desc(
    &self,
    _lio: &crate::Lio,
    link: LinkFlag,
    has_timeout: bool,
  ) -> Option<ChainStepDesc> {
    Some(ChainStepDesc {
      op: OpTag::Socket,
      link,
      uses_direct: false,
      creates_direct: true,
      has_timeout,
    })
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
  fn op_count(&self) -> usize;

  #[doc(hidden)]
  fn collect_descs(
    &self,
    lio: &crate::Lio,
    has_next: bool,
    out: &mut [ChainStepDesc; MAX_CHAIN_STEPS],
    len: &mut usize,
  ) -> bool;

  #[doc(hidden)]
  fn submit_linked(
    self,
    cx: &mut Cx<'_>,
    slots: &ChainSlots,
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
  fn op_count(&self) -> usize {
    0
  }

  #[inline]
  fn collect_descs(
    &self,
    _lio: &crate::Lio,
    _has_next: bool,
    _out: &mut [ChainStepDesc; MAX_CHAIN_STEPS],
    _len: &mut usize,
  ) -> bool {
    true
  }

  #[inline]
  fn submit_linked(
    self,
    _cx: &mut Cx<'_>,
    _slots: &ChainSlots,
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
  step_cancelled: bool,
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
      && let Step::Done((out, cancelled)) = ticket.poll_with_cancelled(cx)
    {
      self.step_out = Some(out);
      self.step_cancelled = cancelled;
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
    assert!(self.timeout_ticket.is_none());
    let prev = held(self.prev_out.take());
    let mut out = held(self.step_out.take());
    let timed_out = self.timeout_out.take().is_some_and(|t_res| t_res.is_ok());
    if self.step_cancelled {
      let err = if timed_out { timed_out_error() } else { cancelled_error() };
      S::replace_err(&mut out, err);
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
    for _ in 0..2 {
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
              if S::breaks_soft_link(&out)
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
          if let Step::Done((mut out, cancelled)) =
            ticket.poll_with_cancelled(cx)
          {
            if cancelled {
              let err =
                if *timed_out { timed_out_error() } else { cancelled_error() };
              S::replace_err(&mut out, err);
            }
            if S::breaks_soft_link(&out)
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
    unreachable!("StepSeq::poll_seq runs at most Idle -> Running")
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

  fn op_count(&self) -> usize {
    self.prev.op_count() + 1 + usize::from(self.timeout.is_some())
  }

  fn collect_descs(
    &self,
    lio: &crate::Lio,
    has_next: bool,
    out: &mut [ChainStepDesc; MAX_CHAIN_STEPS],
    len: &mut usize,
  ) -> bool {
    if !self.prev.collect_descs(lio, true, out, len) {
      return false;
    }
    let edge = if has_next { self.link } else { LinkFlag::None };
    let Some(desc) = self.step.step_desc(lio, edge, self.timeout.is_some())
    else {
      return false;
    };
    if *len >= MAX_CHAIN_STEPS {
      return false;
    }
    out[*len] = desc;
    *len += 1;
    true
  }

  fn submit_linked(
    self,
    cx: &mut Cx<'_>,
    slots: &ChainSlots,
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
      step_cancelled: false,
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
    cancelled: bool,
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
    cancelled: bool,
    timed_out: bool,
    seq: &mut SeqCtx,
  ) -> Self::Out {
    assert!(matches!(seq.fds[fd_id as usize], SeqFd::Unopened));
    if cancelled {
      let err = if timed_out { timed_out_error() } else { cancelled_error() };
      replace_result_err(&mut out, err);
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
    cancelled: bool,
    timed_out: bool,
    seq: &mut SeqCtx,
  ) -> Self::Out {
    assert!(matches!(seq.fds[fd_id as usize], SeqFd::Unopened));
    if cancelled {
      let err = if timed_out { timed_out_error() } else { cancelled_error() };
      replace_result_err(&mut out, err);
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
    cancelled: bool,
    timed_out: bool,
    seq: &mut SeqCtx,
  ) -> Self::Out {
    assert!(matches!(seq.fds[fd_id as usize], SeqFd::Unopened));
    if cancelled {
      let err = if timed_out { timed_out_error() } else { cancelled_error() };
      replace_result_err(&mut out, err);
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
    for _ in 0..2 {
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
              if S::breaks_soft_link(&out)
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
          if let Step::Done((raw, cancelled)) = ticket.poll_with_cancelled(cx) {
            let out =
              S::finish_create_seq(*fd_id, raw, cancelled, *timed_out, seq);
            if S::breaks_soft_link(&out)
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
    unreachable!("CreateSeq::poll_seq runs at most Idle -> Running")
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

  fn op_count(&self) -> usize {
    self.prev.op_count() + 1 + usize::from(self.timeout.is_some())
  }

  fn collect_descs(
    &self,
    lio: &crate::Lio,
    has_next: bool,
    out: &mut [ChainStepDesc; MAX_CHAIN_STEPS],
    len: &mut usize,
  ) -> bool {
    if !self.prev.collect_descs(lio, true, out, len) {
      return false;
    }
    let edge = if has_next { self.link } else { LinkFlag::None };
    let Some(desc) = self.step.step_desc(lio, edge, self.timeout.is_some())
    else {
      return false;
    };
    if *len >= MAX_CHAIN_STEPS {
      return false;
    }
    out[*len] = desc;
    *len += 1;
    true
  }

  fn submit_linked(
    self,
    cx: &mut Cx<'_>,
    slots: &ChainSlots,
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
      step_cancelled: false,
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
  slots: &ChainSlots,
  edge: LinkFlag,
) -> Ticket<io::Result<()>> {
  match target {
    CloseTarget::Chain(id) => {
      let direct = slots.get(id).clone();
      let Some(slot) = direct.fixed_slot() else {
        unreachable!("chain close target must be fixed slot");
      };
      cx.submit_chain(
        (direct, slot, edge),
        |(_, slot, edge)| ChainOp::CloseDirect(*slot, *edge),
        |(direct, _, _), done| {
          direct.finish_chain_close(&done);
          done.status()
        },
      )
    }
    CloseTarget::Direct(res) => {
      let slot_opt = match res.take_fixed_for_close_on(cx.lio()) {
        Ok(slot_opt) => slot_opt,
        Err(err) => return cx.refused(move || Err(err)),
      };
      if let Some((slot, weak_lio)) = slot_opt {
        cx.submit_chain(
          (slot, weak_lio, edge),
          |(slot, _, edge)| ChainOp::CloseDirect(*slot, *edge),
          |(slot, weak_lio, _), done| {
            if let Some(lio) = weak_lio.upgrade() {
              lio.release_fixed_slot(*slot);
            }
            done.status()
          },
        )
      } else {
        cx.submit_chain(
          edge,
          |edge| {
            ChainOp::Io(
              borrowed_op!(Op::Nop),
              ChainEdge { link: *edge, target_slot: None },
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

  fn op_count(&self) -> usize {
    self.prev.op_count() + usize::from(self.active)
  }

  fn collect_descs(
    &self,
    lio: &crate::Lio,
    has_next: bool,
    out: &mut [ChainStepDesc; MAX_CHAIN_STEPS],
    len: &mut usize,
  ) -> bool {
    if !self.prev.collect_descs(
      lio,
      if self.active { true } else { has_next },
      out,
      len,
    ) {
      return false;
    }
    if !self.active {
      return true;
    }
    if let CloseTarget::Direct(res) = &self.target
      && res.fixed_slot_for(lio).is_err()
    {
      return false;
    }
    if *len >= MAX_CHAIN_STEPS {
      return false;
    }
    let edge = if has_next { self.link } else { LinkFlag::None };
    out[*len] = ChainStepDesc {
      op: OpTag::Nop,
      link: edge,
      uses_direct: true,
      creates_direct: false,
      has_timeout: false,
    };
    *len += 1;
    true
  }

  fn submit_linked(
    self,
    cx: &mut Cx<'_>,
    slots: &ChainSlots,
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
  direct: Option<DirectResource>,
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
    let direct = held(self.direct.take());
    Step::Done(prev_out.append(direct.into_kept()))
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

  fn op_count(&self) -> usize {
    self.prev.op_count()
  }

  fn collect_descs(
    &self,
    lio: &crate::Lio,
    has_next: bool,
    out: &mut [ChainStepDesc; MAX_CHAIN_STEPS],
    len: &mut usize,
  ) -> bool {
    self.prev.collect_descs(lio, has_next, out, len)
  }

  fn submit_linked(
    self,
    cx: &mut Cx<'_>,
    slots: &ChainSlots,
    has_next: bool,
  ) -> Self::Linked {
    let direct = slots.get(self.fd_id).clone();
    let prev = self.prev.submit_linked(cx, slots, has_next);
    KeepLinked { prev, direct: Some(direct) }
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
  fds: FdDispositions,
}

impl<'a> Cx<'a> {
  /// Starts building a linked chain of I/O operations.
  ///
  /// Call operations on the returned builder and finish with
  /// [`.submit()`](Chain::submit) to get a single [`Ticket`] yielding
  /// the flat tuple of step results.
  #[inline]
  pub fn chain<'b>(&'b mut self) -> Chain<'b, 'a, EmptyNode> {
    Chain { cx: self, node: EmptyNode, fds: FdDispositions::new() }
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

  /// Binds socket `fd` to `addr`.
  #[inline]
  pub fn bind(
    self,
    fd: &impl ChainTarget,
    addr: SocketAddr,
  ) -> Chain<'b, 'a, StepNode<N, StatusOp>>
  where
    N::Out: TupleAppend<io::Result<()>>,
    <N::Out as TupleAppend<io::Result<()>>>::Output: 'static,
  {
    self.push_step(StatusOp::Bind {
      target: fd.to_chain_target(),
      addr: socket_addr_into_buf(addr),
    })
  }

  /// Marks socket `fd` as listening with `backlog`.
  #[inline]
  pub fn listen(
    self,
    fd: &impl ChainTarget,
    backlog: i32,
  ) -> Chain<'b, 'a, StepNode<N, StatusOp>>
  where
    N::Out: TupleAppend<io::Result<()>>,
    <N::Out as TupleAppend<io::Result<()>>>::Output: 'static,
  {
    self.push_step(StatusOp::Listen { target: fd.to_chain_target(), backlog })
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
    let fd_id = self.fds.push(Disposition::Open);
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
      after.fds.transition(fd_id, Disposition::Open, Disposition::Closed);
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
    let fd_id = self.fds.push(Disposition::Open);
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
      after.fds.transition(fd_id, Disposition::Open, Disposition::Closed);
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
    let fd_id = self.fds.push(Disposition::Open);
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
      after.fds.transition(fd_id, Disposition::Open, Disposition::Closed);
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
        self.fds.transition(*id, Disposition::Open, Disposition::Closed);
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
    self.fds.transition(fd.id, Disposition::Open, Disposition::Kept);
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
    let op_count = self.node.op_count();
    let fd_count = self.fds.len();

    let mut descs = [ChainStepDesc {
      op: OpTag::Nop,
      link: LinkFlag::None,
      uses_direct: false,
      creates_direct: false,
      has_timeout: false,
    }; MAX_CHAIN_STEPS];
    let mut desc_len = 0usize;

    let can_prepare = op_count > 0
      && op_count <= MAX_CHAIN_STEPS
      && (fd_count == 0 || self.cx.lio().supports_direct_fds())
      && self.cx.lio().has_free_slots(op_count)
      && self.node.collect_descs(
        self.cx.lio(),
        false,
        &mut descs,
        &mut desc_len,
      );

    if can_prepare {
      let mut slots = ChainSlots::new();
      let mut all_alloc = true;
      if fd_count > 0 {
        let weak_lio = self.cx.lio().downgrade();
        for _ in 0..fd_count {
          if let Some(slot) = self.cx.lio().alloc_fixed_slot() {
            slots
              .push(DirectResource::pending_chain_slot(slot, weak_lio.clone()));
          } else {
            all_alloc = false;
            break;
          }
        }
      }
      if all_alloc && self.cx.lio().prepare_chain(&descs[..desc_len]) {
        struct ChainAbortGuard<'a> {
          lio: &'a crate::Lio,
          armed: bool,
        }
        impl Drop for ChainAbortGuard<'_> {
          fn drop(&mut self) {
            if self.armed {
              self.lio.abort_chain();
            }
          }
        }
        let mut guard = ChainAbortGuard { lio: self.cx.lio(), armed: true };
        let linked = self.node.submit_linked(self.cx, &slots, false);
        guard.armed = false;
        return Ticket::from_chain(
          self.cx.lio(),
          LinkedRunner { node: linked },
        );
      }
      drop(slots);
    }

    let seq = self.node.into_seq(false);
    let mut runner = SeqRunner {
      node: seq,
      seq: SeqCtx::new_in(fd_count, self.cx.lio().alloc_handle()),
    };
    match runner.poll_chain(self.cx) {
      Step::Done(out) => Ticket::done(out),
      Step::Pending => Ticket::from_chain(self.cx.lio(), runner),
    }
  }
}

#[cfg(test)]
mod tests {
  use std::cell::RefCell;
  use std::io;
  use std::rc::Rc;

  use crate::Lio;
  use crate::api;
  use crate::api::resource::Resource;
  use crate::backend::op::Op;
  use crate::backend::testing::{Checked, ScriptedBackend};
  use crate::model::{Cx, OpModel, Step, Ticket};

  struct ChainModel<F, T> {
    start: Option<F>,
    ticket: Option<Ticket<T>>,
  }

  impl<F, T> ChainModel<F, T>
  where
    F: FnOnce(&mut Cx<'_>) -> Ticket<T>,
  {
    fn new(start: F) -> Self {
      Self { start: Some(start), ticket: None }
    }
  }

  impl<F, T> OpModel for ChainModel<F, T>
  where
    F: FnOnce(&mut Cx<'_>) -> Ticket<T>,
  {
    type Item = T;

    fn poll(&mut self, cx: &mut Cx<'_>) -> Step<Self::Item> {
      if let Some(start) = self.start.take() {
        self.ticket = Some(start(cx));
      }
      self.ticket.as_mut().unwrap().poll(cx)
    }
  }

  fn scripted() -> (ScriptedBackend, Lio) {
    let backend = ScriptedBackend::new();
    let lio = Lio::new_with_backend(Checked::new(backend.clone()), 8).unwrap();
    (backend, lio)
  }

  fn spawn_chain<F, T>(lio: &Lio, start: F) -> Rc<RefCell<Option<T>>>
  where
    F: FnOnce(&mut Cx<'_>) -> Ticket<T> + 'static,
    T: 'static,
  {
    let out = Rc::new(RefCell::new(None));
    let slot = Rc::clone(&out);
    let _task = api::run(ChainModel::new(start))
      .with_lio(lio)
      .when_done(move |item| *slot.borrow_mut() = Some(item));
    out
  }

  fn complete_next(backend: &ScriptedBackend, lio: &Lio, result: isize) -> Op {
    lio.try_run().unwrap();
    let in_flight = backend.in_flight();
    assert_eq!(in_flight.len(), 1);
    let id = in_flight[0];
    let op = backend.op(id).unwrap();
    backend.complete(id, result);
    lio.try_run().unwrap();
    lio.try_run().unwrap();
    op
  }

  #[test]
  fn short_send_cancels_soft_linked_recv() {
    let (backend, lio) = scripted();
    let sock = Resource::stdin();
    let out = spawn_chain(&lio, move |cx| {
      cx.chain()
        .send(&sock, b"hello world".to_vec(), None)
        .recv(&sock, Vec::<u8>::with_capacity(16), None)
        .submit()
    });

    assert!(matches!(complete_next(&backend, &lio, 5), Op::Send { .. }));
    assert_eq!(backend.pushed().len(), 1);
    assert!(backend.in_flight().is_empty());

    let ((send_res, sbuf), (recv_res, rbuf)) = out.borrow_mut().take().unwrap();
    assert_eq!(send_res.unwrap(), 5);
    assert_eq!(sbuf, b"hello world");
    assert_eq!(recv_res.unwrap_err().kind(), io::ErrorKind::Interrupted);
    assert!(rbuf.is_empty());
  }

  #[test]
  fn short_send_hard_link_still_runs_recv() {
    let (backend, lio) = scripted();
    let sock = Resource::stdin();
    let out = spawn_chain(&lio, move |cx| {
      cx.chain()
        .send(&sock, b"hello world".to_vec(), None)
        .always()
        .recv(&sock, Vec::<u8>::with_capacity(16), None)
        .submit()
    });

    assert!(matches!(complete_next(&backend, &lio, 5), Op::Send { .. }));
    assert!(matches!(complete_next(&backend, &lio, 4), Op::Recv { .. }));
    assert_eq!(backend.pushed().len(), 2);

    let ((send_res, _), (recv_res, rbuf)) = out.borrow_mut().take().unwrap();
    assert_eq!(send_res.unwrap(), 5);
    assert_eq!(recv_res.unwrap(), 4);
    assert_eq!(rbuf.len(), 4);
  }

  #[test]
  fn full_send_runs_soft_linked_recv() {
    let (backend, lio) = scripted();
    let sock = Resource::stdin();
    let out = spawn_chain(&lio, move |cx| {
      cx.chain()
        .send(&sock, b"hello".to_vec(), None)
        .recv(&sock, Vec::<u8>::with_capacity(16), None)
        .submit()
    });

    assert!(matches!(complete_next(&backend, &lio, 5), Op::Send { .. }));
    assert!(matches!(complete_next(&backend, &lio, 3), Op::Recv { .. }));

    let ((send_res, _), (recv_res, rbuf)) = out.borrow_mut().take().unwrap();
    assert_eq!(send_res.unwrap(), 5);
    assert_eq!(recv_res.unwrap(), 3);
    assert_eq!(rbuf.len(), 3);
  }

  #[test]
  fn short_write_cancels_soft_linked_step_and_hard_link_runs() {
    let (backend, lio) = scripted();
    let file = Resource::stdout();
    let out = spawn_chain(&lio, move |cx| {
      cx.chain()
        .write(&file, b"abcdef".to_vec())
        .write(&file, b"gh".to_vec())
        .submit()
    });

    assert!(matches!(complete_next(&backend, &lio, 3), Op::Write { .. }));
    assert_eq!(backend.pushed().len(), 1);
    let ((w1, _), (w2, _)) = out.borrow_mut().take().unwrap();
    assert_eq!(w1.unwrap(), 3);
    assert_eq!(w2.unwrap_err().kind(), io::ErrorKind::Interrupted);

    let (backend, lio) = scripted();
    let file = Resource::stdout();
    let out = spawn_chain(&lio, move |cx| {
      cx.chain()
        .write(&file, b"abcdef".to_vec())
        .always()
        .write(&file, b"gh".to_vec())
        .submit()
    });

    assert!(matches!(complete_next(&backend, &lio, 3), Op::Write { .. }));
    assert!(matches!(complete_next(&backend, &lio, 2), Op::Write { .. }));
    let ((w1, _), (w2, _)) = out.borrow_mut().take().unwrap();
    assert_eq!(w1.unwrap(), 3);
    assert_eq!(w2.unwrap(), 2);
  }

  #[test]
  fn short_vectored_write_breaks_soft_link_until_all_buffers_written() {
    let (backend, lio) = scripted();
    let file = Resource::stdout();
    let out = spawn_chain(&lio, move |cx| {
      cx.chain()
        .write(&file, [b"ab".to_vec(), b"cdef".to_vec()])
        .write(&file, b"gh".to_vec())
        .submit()
    });

    assert!(matches!(complete_next(&backend, &lio, 2), Op::Write { .. }));
    assert_eq!(backend.pushed().len(), 1);
    let ((w1, _), (w2, _)) = out.borrow_mut().take().unwrap();
    assert_eq!(w1.unwrap(), 2);
    assert_eq!(w2.unwrap_err().kind(), io::ErrorKind::Interrupted);

    let (backend, lio) = scripted();
    let file = Resource::stdout();
    let out = spawn_chain(&lio, move |cx| {
      cx.chain()
        .write(&file, [b"ab".to_vec(), b"cdef".to_vec()])
        .write(&file, b"gh".to_vec())
        .submit()
    });

    assert!(matches!(complete_next(&backend, &lio, 6), Op::Write { .. }));
    assert!(matches!(complete_next(&backend, &lio, 2), Op::Write { .. }));
    let ((w1, _), (w2, _)) = out.borrow_mut().take().unwrap();
    assert_eq!(w1.unwrap(), 6);
    assert_eq!(w2.unwrap(), 2);
  }

  #[test]
  fn create_keep_and_unclosed_auto_close_work_in_seq_mode() {
    use std::ffi::CString;

    let (backend, lio) = scripted();
    let dir = Resource::cwd();
    let path = CString::new("a.txt").unwrap();
    let out = spawn_chain(&lio, move |cx| {
      cx.chain()
        .openat(
          &dir,
          path,
          crate::api::OpenFlags::READ,
          crate::api::FileMode::empty(),
          |f, c| c.read(&f, Vec::<u8>::with_capacity(8)).keep(f),
        )
        .submit()
    });

    assert!(matches!(complete_next(&backend, &lio, 11), Op::OpenAt { .. }));
    assert!(matches!(complete_next(&backend, &lio, 4), Op::Read { .. }));
    let (open_res, (read_res, rbuf), kept) = out.borrow_mut().take().unwrap();
    open_res.unwrap();
    assert_eq!(read_res.unwrap(), 4);
    assert_eq!(rbuf.len(), 4);
    let direct = kept.unwrap();
    assert!(!direct.is_direct());
    assert!(direct.as_os_resource().is_some());

    let (backend, lio) = scripted();
    let dir = Resource::cwd();
    let path = CString::new("b.txt").unwrap();
    let out = spawn_chain(&lio, move |cx| {
      cx.chain()
        .openat(
          &dir,
          path,
          crate::api::OpenFlags::READ,
          crate::api::FileMode::empty(),
          |f, c| c.read(&f, Vec::<u8>::with_capacity(8)),
        )
        .submit()
    });

    assert!(matches!(complete_next(&backend, &lio, 12), Op::OpenAt { .. }));
    assert!(matches!(complete_next(&backend, &lio, 2), Op::Read { .. }));
    let (open_res, (read_res, rbuf)) = out.borrow_mut().take().unwrap();
    open_res.unwrap();
    assert_eq!(read_res.unwrap(), 2);
    assert_eq!(rbuf.len(), 2);
  }

  #[test]
  fn step_timeout_cancels_in_flight_op_and_reports_timed_out() {
    use std::time::Duration;

    let (backend, lio) = scripted();
    lio.pause_time();
    let sock = Resource::stdin();
    let out = spawn_chain(&lio, move |cx| {
      cx.chain()
        .recv(&sock, Vec::<u8>::with_capacity(8), None)
        .timeout(Duration::from_millis(10))
        .write(&sock, b"after".to_vec())
        .submit()
    });

    lio.try_run().unwrap();
    assert_eq!(backend.in_flight().len(), 1);
    let id = backend.in_flight()[0];
    lio.advance_time_by_ticks(20);
    lio.try_run().unwrap();
    assert!(backend.cancelled().contains(&id));
    lio.run_timeout(Duration::from_millis(1)).unwrap();
    lio.try_run().unwrap();

    let ((recv_res, _), (write_res, _)) = out.borrow_mut().take().unwrap();
    assert_eq!(recv_res.unwrap_err().kind(), io::ErrorKind::TimedOut);
    assert_eq!(write_res.unwrap_err().kind(), io::ErrorKind::Interrupted);
  }

  #[test]
  fn dropping_pending_chain_task_cancels_in_flight_step() {
    let (backend, lio) = scripted();
    let sock = Resource::stdin();
    let task = api::run(ChainModel::new(move |cx| {
      cx.chain()
        .recv(&sock, Vec::<u8>::with_capacity(8), None)
        .write(&sock, b"x".to_vec())
        .submit()
    }))
    .with_lio(&lio)
    .when_done(|_| {});

    lio.try_run().unwrap();
    let id = backend.in_flight()[0];
    task.cancel();
    lio.try_run().unwrap();
    assert!(backend.cancelled().contains(&id));
    lio.run_timeout(std::time::Duration::from_millis(1)).unwrap();
    lio.try_run().unwrap();
    assert!(backend.in_flight().is_empty());
  }

  #[test]
  fn linked_chain_submits_all_steps_with_edges_direct_slot_and_auto_close() {
    use crate::backend::LinkFlag;
    use crate::backend::op::OpFd;
    use std::ffi::CString;

    let backend = ScriptedBackend::new().with_direct_fds(4).with_chains();
    let lio = Lio::new_with_backend(Checked::new(backend.clone()), 16).unwrap();
    let dir = Resource::cwd();
    let path = CString::new("linked.txt").unwrap();
    let out = spawn_chain(&lio, move |cx| {
      cx.chain()
        .openat(
          &dir,
          path,
          crate::api::OpenFlags::READ,
          crate::api::FileMode::empty(),
          |f, c| c.read(&f, Vec::<u8>::with_capacity(8)),
        )
        .submit()
    });

    lio.try_run().unwrap();
    let in_flight = backend.in_flight();
    assert_eq!(in_flight.len(), 3);
    let edges = backend.chain_edges();
    assert_eq!(edges.len(), 3);
    assert_eq!(edges[0].1.link, LinkFlag::Soft);
    assert!(edges[0].1.target_slot.is_some());
    assert_eq!(edges[1].1.link, LinkFlag::Hard);
    assert_eq!(edges[2].1.link, LinkFlag::None);
    assert_eq!(backend.scheduled_closes().len(), 1);
    let slot = edges[0].1.target_slot.unwrap();
    assert!(matches!(
      backend.op(in_flight[1]),
      Some(Op::Read { fd: OpFd::Direct(s), .. }) if s == slot
    ));

    backend.complete(in_flight[0], 0);
    backend.complete(in_flight[1], 5);
    backend.complete(in_flight[2], 0);
    lio.try_run().unwrap();

    let (open_res, (read_res, buf)) = out.borrow_mut().take().unwrap();
    open_res.unwrap();
    assert_eq!(read_res.unwrap(), 5);
    assert_eq!(buf.len(), 5);
  }

  #[test]
  fn cross_driver_direct_resource_is_rejected_without_touching_backend() {
    let b1 = ScriptedBackend::new().with_direct_fds(4).with_chains();
    let lio1 = Lio::new_with_backend(Checked::new(b1.clone()), 8).unwrap();
    let b2 = ScriptedBackend::new().with_direct_fds(4).with_chains();
    let lio2 = Lio::new_with_backend(Checked::new(b2.clone()), 8).unwrap();

    // SAFETY: synthetic fixed slot owned by `lio1` for cross-driver test.
    let slot = unsafe { crate::backend::op::FixedSlot::from_raw(0) };
    let foreign = crate::api::resource::DirectResource::from_fixed_slot(
      slot,
      lio1.downgrade(),
    );
    let out = spawn_chain(&lio2, move |cx| {
      cx.chain().read(&foreign, Vec::<u8>::with_capacity(4)).submit()
    });

    lio2.try_run().unwrap();
    let in_flight = b2.in_flight();
    assert_eq!(in_flight.len(), 1);
    assert!(matches!(b2.op(in_flight[0]), Some(Op::Nop)));
    b2.complete(in_flight[0], 0);
    lio2.try_run().unwrap();
    let (res, _) = out.borrow_mut().take().unwrap();
    assert_eq!(res.unwrap_err().kind(), io::ErrorKind::InvalidInput);
  }

  #[test]
  fn collect_descs_records_all_step_types_and_counts() {
    let backend = ScriptedBackend::new().with_direct_fds(4).with_chains();
    let lio = Lio::new_with_backend(Checked::new(backend.clone()), 16).unwrap();
    let os = Resource::stdin();
    let dir = Resource::cwd();
    let path = std::ffi::CString::new("a").unwrap();
    let addr: std::net::SocketAddr = "127.0.0.1:8080".parse().unwrap();

    let out = spawn_chain(&lio, move |cx| {
      cx.chain()
        .openat(
          &dir,
          path,
          crate::api::OpenFlags::READ,
          crate::api::FileMode::empty(),
          |f, c| {
            c.write(&f, vec![1u8; 2])
              .recv(&os, Vec::<u8>::with_capacity(2), None)
              .send(&f, vec![2u8; 2], None)
              .fsync(&os)
              .fstat(&os)
              .accept(&f, |conn, c2| c2.keep(conn))
          },
        )
        .connect(&os, addr)
        .submit()
    });

    lio.try_run().unwrap();
    let prepared = backend.prepared_descs();
    assert_eq!(prepared.len(), 1);
    let descs = &prepared[0];
    assert_eq!(descs.len(), 9);
    assert!(descs[0].creates_direct);
    assert!(descs[1].uses_direct);
    assert!(!descs[2].uses_direct);
    assert!(descs[3].uses_direct);
    assert!(!descs[4].uses_direct);
    assert!(!descs[5].uses_direct);
    assert!(descs[6].uses_direct);
    assert!(descs[7].uses_direct);
    assert!(!descs[8].uses_direct);

    for id in backend.in_flight() {
      backend.complete(id, 0);
    }
    lio.try_run().unwrap();
    assert!(out.borrow().is_some());
  }

  #[test]
  fn linked_and_seq_report_identical_cancelled_error_kind_on_soft_link_failure()
  {
    let linked_backend = ScriptedBackend::new().with_chains();
    let linked_lio =
      Lio::new_with_backend(Checked::new(linked_backend.clone()), 8).unwrap();
    let sock = Resource::stdin();
    let linked_out = spawn_chain(&linked_lio, move |cx| {
      cx.chain()
        .send(&sock, b"hello".to_vec(), None)
        .recv(&sock, Vec::<u8>::with_capacity(8), None)
        .submit()
    });
    linked_lio.try_run().unwrap();
    let ids = linked_backend.in_flight();
    assert_eq!(ids.len(), 2);
    linked_backend.complete(ids[0], -(libc::EPIPE as isize));
    linked_backend.complete_cancelled(ids[1]);
    linked_lio.try_run().unwrap();
    let ((l_send, _), (l_recv, _)) = linked_out.borrow_mut().take().unwrap();

    let (seq_backend, seq_lio) = scripted();
    let sock = Resource::stdin();
    let seq_out = spawn_chain(&seq_lio, move |cx| {
      cx.chain()
        .send(&sock, b"hello".to_vec(), None)
        .recv(&sock, Vec::<u8>::with_capacity(8), None)
        .submit()
    });
    complete_next(&seq_backend, &seq_lio, -(libc::EPIPE as isize));
    let ((s_send, _), (s_recv, _)) = seq_out.borrow_mut().take().unwrap();

    assert_eq!(l_send.unwrap_err().kind(), s_send.unwrap_err().kind());
    assert_eq!(l_recv.unwrap_err().kind(), io::ErrorKind::Interrupted);
    assert_eq!(s_recv.unwrap_err().kind(), io::ErrorKind::Interrupted);
  }

  #[test]
  fn linked_and_seq_report_identical_timeout_and_downstream_cancelled_kinds() {
    use std::time::Duration;

    let linked_backend = ScriptedBackend::new().with_chains();
    let linked_lio =
      Lio::new_with_backend(Checked::new(linked_backend.clone()), 8).unwrap();
    let sock = Resource::stdin();
    let linked_out = spawn_chain(&linked_lio, move |cx| {
      cx.chain()
        .recv(&sock, Vec::<u8>::with_capacity(8), None)
        .timeout(Duration::from_millis(10))
        .write(&sock, b"after".to_vec())
        .submit()
    });
    linked_lio.try_run().unwrap();
    let ids = linked_backend.in_flight();
    assert_eq!(ids.len(), 3);
    linked_backend.complete_cancelled(ids[0]);
    linked_backend.complete(ids[1], 0);
    linked_backend.complete_cancelled(ids[2]);
    linked_lio.try_run().unwrap();
    let ((l_recv, _), (l_write, _)) = linked_out.borrow_mut().take().unwrap();

    let (_seq_backend, seq_lio) = scripted();
    seq_lio.pause_time();
    let sock = Resource::stdin();
    let seq_out = spawn_chain(&seq_lio, move |cx| {
      cx.chain()
        .recv(&sock, Vec::<u8>::with_capacity(8), None)
        .timeout(Duration::from_millis(10))
        .write(&sock, b"after".to_vec())
        .submit()
    });
    seq_lio.try_run().unwrap();
    seq_lio.advance_time_by_ticks(20);
    seq_lio.try_run().unwrap();
    seq_lio.run_timeout(Duration::from_millis(1)).unwrap();
    seq_lio.try_run().unwrap();
    let ((s_recv, _), (s_write, _)) = seq_out.borrow_mut().take().unwrap();

    assert_eq!(l_recv.unwrap_err().kind(), io::ErrorKind::TimedOut);
    assert_eq!(s_recv.unwrap_err().kind(), io::ErrorKind::TimedOut);
    assert_eq!(l_write.unwrap_err().kind(), io::ErrorKind::Interrupted);
    assert_eq!(s_write.unwrap_err().kind(), io::ErrorKind::Interrupted);
  }

  #[test]
  fn chain_bind_and_listen_run_linked_and_cancel_on_bind_error() {
    use crate::backend::op::{OpFd, SockDomain, SockProto, SockType};
    use std::net::SocketAddr;

    let addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();
    let backend = ScriptedBackend::new().with_direct_fds(4).with_chains();
    let lio = Lio::new_with_backend(Checked::new(backend.clone()), 16).unwrap();
    let out = spawn_chain(&lio, move |cx| {
      cx.chain()
        .socket(
          SockDomain::IPV4,
          SockType::STREAM,
          SockProto::TCP,
          move |s, c| c.bind(&s, addr).listen(&s, 64).close(s),
        )
        .submit()
    });
    lio.try_run().unwrap();
    let ids = backend.in_flight();
    assert_eq!(ids.len(), 4);
    assert!(matches!(backend.op(ids[0]), Some(Op::Socket { .. })));
    assert!(matches!(
      backend.op(ids[1]),
      Some(Op::Bind { fd: OpFd::Direct(_), .. })
    ));
    assert!(matches!(
      backend.op(ids[2]),
      Some(Op::Listen { fd: OpFd::Direct(_), backlog: 64 })
    ));
    backend.complete(ids[0], 0);
    backend.complete(ids[1], 0);
    backend.complete(ids[2], 0);
    backend.complete(ids[3], 0);
    lio.try_run().unwrap();
    let (s_res, b_res, l_res) = out.borrow_mut().take().unwrap();
    s_res.unwrap();
    b_res.unwrap();
    l_res.unwrap();

    let (seq_backend, seq_lio) = scripted();
    let seq_out = spawn_chain(&seq_lio, move |cx| {
      cx.chain()
        .socket(
          SockDomain::IPV4,
          SockType::STREAM,
          SockProto::TCP,
          move |s, c| c.bind(&s, addr).listen(&s, 64).close(s),
        )
        .submit()
    });
    assert!(matches!(
      complete_next(&seq_backend, &seq_lio, 42),
      Op::Socket { .. }
    ));
    assert!(matches!(
      complete_next(&seq_backend, &seq_lio, -(libc::EADDRINUSE as isize)),
      Op::Bind { .. }
    ));
    assert_eq!(seq_backend.pushed().len(), 2);
    let (s_res, b_res, l_res) = seq_out.borrow_mut().take().unwrap();
    s_res.unwrap();
    assert_eq!(b_res.unwrap_err().raw_os_error(), Some(libc::EADDRINUSE));
    assert_eq!(l_res.unwrap_err().kind(), io::ErrorKind::Interrupted);
  }
}
