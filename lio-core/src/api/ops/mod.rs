//! Concrete [`OpModel`] and [`OpStream`] state types returned by [`crate::api`].

use alloc_crate::vec::Vec;
use core::ffi::CStr;
use core::net::SocketAddr;
use core::time::Duration;

use crate::alloc::AllocHandle;
use crate::api::{Pid, UnixAddr};
use crate::backend::sys::{
  CPath, CapFlags, Cqe, FileMode, FileStat, FileTimeUpdate, IntoPath, LinkKind,
  NetAddr, OpMask, OpenFlags, PathOrFd, ReadDirBuf, ReadFlags, RecvFlags,
  SendFlags, ShutdownHow, SockDomain, SockProto, SockType, SysOp, UnlinkKind,
  WriteFlags, is_supported_socket, is_valid_file_offset, is_valid_file_time,
};
use crate::buf::{
  BufResult, BufScratch, BufSliceMut, IoBuf, IoBufMut, IoBytesMut, RecvBuf,
};
use crate::chain::ChainOp;
use crate::driver::WeakDriver;
use crate::driver::ops::RacedCleanup;
use crate::error::{Error, ErrorKind, Reason, Result};
use crate::handle::{DirHandle, Handle, OpTarget};
use crate::model::{
  BuildCtx, Cx, FinishCtx, HandleMode, Io, IoStream, Leaf, MultiStep,
  MultiTicket, Next, OpModel, OpStream, Step, TimedDriverState,
  TimedStateInner, TimerTicket,
};
use crate::sync::IntoLeaf;
use crate::time::Instant;

mod state {
  use super::{
    AllocHandle, BuildCtx, CPath, CStr, Cqe, DirHandle, FileMode, FileStat,
    FileTimeUpdate, FinishCtx, Handle, IoBuf, IoBufMut, IoBytesMut, LinkKind,
    NetAddr, OpenFlags, ReadDirBuf, RecvFlags, Result, SendFlags, ShutdownHow,
    SockDomain, SockProto, SockType, SysOp, TargetSpec, UnlinkKind, Vec,
    WriteFlags,
  };

  pub struct CloseState {
    pub(super) handle: Option<Handle>,
  }

  pub struct SocketState {
    pub(super) domain: SockDomain,
    pub(super) ty: SockType,
    pub(super) proto: SockProto,
  }

  pub struct AcceptState {
    pub(super) listener: Handle,
    pub(super) peer: Option<NetAddr>,
  }

  pub struct AddrOpState {
    pub(super) socket: Handle,
    pub(super) addr: Result<NetAddr>,
  }

  pub struct ListenState {
    pub(super) socket: Handle,
    pub(super) backlog: i32,
  }

  pub struct ShutdownState {
    pub(super) socket: Handle,
    pub(super) how: ShutdownHow,
  }

  pub struct SockNameState {
    pub(super) socket: Handle,
    pub(super) peer: bool,
    pub(super) out: Option<NetAddr>,
  }

  pub struct RecvState<B: IoBufMut> {
    pub(super) socket: Handle,
    pub(super) buf: B,
    pub(super) scratch: Option<B::Scratch>,
    pub(super) flags: RecvFlags,
  }

  pub struct RecvFromState<B: IoBufMut> {
    pub(super) socket: Handle,
    pub(super) buf: B,
    pub(super) scratch: Option<B::Scratch>,
    pub(super) from: Option<NetAddr>,
    pub(super) flags: RecvFlags,
  }

  pub struct SendState<B: IoBuf> {
    pub(super) socket: Handle,
    pub(super) buf: B,
    pub(super) scratch: Option<B::Scratch>,
    pub(super) flags: SendFlags,
  }

  pub struct SendToState<B: IoBuf> {
    pub(super) socket: Handle,
    pub(super) buf: B,
    pub(super) scratch: Option<B::Scratch>,
    pub(super) to: Result<NetAddr>,
    pub(super) flags: SendFlags,
  }

  pub struct ReadState<B: IoBufMut> {
    pub(super) file: Handle,
    pub(super) buf: B,
    pub(super) scratch: Option<B::Scratch>,
    pub(super) offset: Option<u64>,
  }

  pub struct WriteState<B: IoBuf> {
    pub(super) file: Handle,
    pub(super) buf: B,
    pub(super) scratch: Option<B::Scratch>,
    pub(super) offset: Option<u64>,
    pub(super) flags: WriteFlags,
  }

  pub struct FsyncState {
    pub(super) file: Handle,
    pub(super) data_only: bool,
  }

  pub struct FtruncateState {
    pub(super) file: Handle,
    pub(super) len: u64,
  }

  pub struct OpenAtState {
    pub(super) dir: Result<DirHandle>,
    pub(super) path: Result<CPath>,
    pub(super) flags: Result<OpenFlags>,
    pub(super) mode: FileMode,
  }

  pub struct StatState {
    pub(super) target: TargetSpec,
    pub(super) out: FileStat,
  }

  pub struct ReadDirState {
    pub(super) dir: Handle,
    pub(super) buf: ReadDirBuf,
  }

  pub struct ReadlinkAtState<B: IoBytesMut> {
    pub(super) dir: Result<DirHandle>,
    pub(super) path: Result<CPath>,
    pub(super) buf: B,
  }

  pub struct GetCwdState<B: IoBytesMut> {
    pub(super) buf: B,
  }

  pub struct MkdirAtState {
    pub(super) dir: Result<DirHandle>,
    pub(super) path: Result<CPath>,
    pub(super) mode: FileMode,
  }

  pub struct UnlinkAtState {
    pub(super) dir: Result<DirHandle>,
    pub(super) path: Result<CPath>,
    pub(super) kind: UnlinkKind,
  }

  pub struct RenameAtState {
    pub(super) args: Result<(DirHandle, CPath, DirHandle, CPath)>,
  }

  pub struct LinkAtState {
    pub(super) args: Result<(DirHandle, CPath, DirHandle, CPath)>,
    pub(super) kind: LinkKind,
  }

  pub struct SetTimesState {
    pub(super) target: TargetSpec,
    pub(super) accessed: FileTimeUpdate,
    pub(super) modified: FileTimeUpdate,
  }

  pub struct FlatSpawnSpec {
    pub(super) bytes: Vec<u8, AllocHandle>,
    pub(super) arg_count: usize,
    pub(super) env_count: Option<usize>,
  }

  pub struct SpawnState {
    pub(super) spec: Result<FlatSpawnSpec>,
    pub(super) ptrs: Option<Vec<*const CStr, AllocHandle>>,
  }

  type MakeStateFn<Init, S> = fn(Init, AllocHandle) -> S;

  pub struct TargetInit<P> {
    pub(super) dir: Result<DirHandle>,
    pub(super) path: P,
    pub(super) follow_symlinks: bool,
  }

  pub enum LazyChainState<Init, S, Out> {
    Init {
      init: Init,
      make_state: MakeStateFn<Init, S>,
      build: for<'a> fn(&'a mut S, &BuildCtx<'a>) -> Result<SysOp<'a>>,
      finish: fn(Cqe, S, Option<Handle>, &FinishCtx<'_>) -> Out,
    },
    Active {
      state: S,
      build: for<'a> fn(&'a mut S, &BuildCtx<'a>) -> Result<SysOp<'a>>,
      finish: fn(Cqe, S, Option<Handle>, &FinishCtx<'_>) -> Out,
    },
    Empty,
  }
}

use state::{
  AcceptState, AddrOpState, CloseState, FlatSpawnSpec, FsyncState,
  FtruncateState, GetCwdState, LazyChainState, LinkAtState, ListenState,
  MkdirAtState, OpenAtState, ReadDirState, ReadState, ReadlinkAtState,
  RecvFromState, RecvState, RenameAtState, SendState, SendToState,
  SetTimesState, ShutdownState, SockNameState, SocketState, SpawnState,
  StatState, TargetInit, UnlinkAtState, WriteState,
};

macro_rules! impl_leaf_op {
  ($name:ident, $state:ty, $out:ty, $mask:expr) => {
    impl_leaf_op!(@vis pub, $name, $state, $out, $mask);
  };
  (@vis $vis:vis, $name:ident, $state:ty, $out:ty, $mask:expr) => {
    #[must_use = "an operation does nothing until it is run or polled"]
    $vis struct $name(Leaf<$state, $out>);

    impl OpModel for $name {
      type Item = $out;

      #[inline]
      fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Item> {
        self.0.poll(cx)
      }
    }

    impl crate::model::sealed::Sealed for $name {
      type Out = $out;

      #[inline]
      fn cancel_inner(&mut self) {
        self.0.cancel_inner();
      }

      #[inline]
      fn poll_timed<'a>(
        &mut self,
        cx: Cx<'a>,
        duration: Duration,
        timed: &mut TimedDriverState,
      ) -> Step<'a, Self::Out> {
        self.0.poll_timed_with_mask(cx, duration, timed, $mask)
      }
    }

    impl IntoLeaf for $name {
      type State = $state;
      type Out = $out;

      #[inline]
      fn into_leaf(self) -> Leaf<Self::State, Self::Out> {
        self.0
      }
    }

    impl ChainOp for $name {
      const MASK: OpMask = $mask;
    }
  };
}

macro_rules! impl_leaf_op_generic {
  ($name:ident < $B:ident : $bound:ident >, $state:ty, $out:ty, $mask:expr) => {
    impl_leaf_op_generic!(
      @base $name < $B : $bound >, $state, $out, $mask
    );

    impl<$B: $bound + 'static> ChainOp for $name<$B> {
      const MASK: OpMask = $mask;
    }
  };
  (
    $name:ident < $B:ident : $bound:ident >,
    $state:ty,
    $out:ty,
    $mask:expr,
    $check_ok:expr
  ) => {
    impl_leaf_op_generic!(
      @base $name < $B : $bound >, $state, $out, $mask
    );

    impl<$B: $bound + 'static> ChainOp for $name<$B> {
      const MASK: OpMask = $mask;

      #[inline]
      fn is_step_ok(out: &Self::Out) -> bool {
        ($check_ok)(out)
      }
    }
  };
  (@base $name:ident < $B:ident : $bound:ident >, $state:ty, $out:ty, $mask:expr) => {
    #[must_use = "an operation does nothing until it is run or polled"]
    pub struct $name<$B: $bound + 'static>(Leaf<$state, $out>);

    impl<$B: $bound + 'static> OpModel for $name<$B> {
      type Item = $out;

      #[inline]
      fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Item> {
        self.0.poll(cx)
      }
    }

    impl<$B: $bound + 'static> crate::model::sealed::Sealed for $name<$B> {
      type Out = $out;

      #[inline]
      fn cancel_inner(&mut self) {
        self.0.cancel_inner();
      }

      #[inline]
      fn poll_timed<'a>(
        &mut self,
        cx: Cx<'a>,
        duration: Duration,
        timed: &mut TimedDriverState,
      ) -> Step<'a, Self::Out> {
        self.0.poll_timed_with_mask(cx, duration, timed, $mask)
      }
    }

    impl<$B: $bound + 'static> IntoLeaf for $name<$B> {
      type State = $state;
      type Out = $out;

      #[inline]
      fn into_leaf(self) -> Leaf<Self::State, Self::Out> {
        self.0
      }
    }
  };
}

#[inline]
fn adopt_created_handle(
  raw: usize,
  fh: Option<Handle>,
  fctx: &FinishCtx<'_>,
) -> Handle {
  fh.map_or_else(
    || fctx.adopt_raw_handle(raw),
    |h| {
      h.mark_fixed_opened(true);
      h
    },
  )
}

#[inline]
fn finish_unit<S>(
  cqe: Cqe,
  _state: S,
  _fh: Option<Handle>,
  _fctx: &FinishCtx<'_>,
) -> Result<()> {
  cqe.result().map(|_| ())
}

impl_leaf_op!(Nop, (), Result<()>, OpMask::NOP);

impl Default for Nop {
  #[inline]
  fn default() -> Self {
    Self::new()
  }
}

#[must_use = "an operation does nothing until it is run or polled"]
pub struct Sleep {
  duration: Duration,
  ticket: Option<TimerTicket>,
  cancel_requested: bool,
}

impl Sleep {
  #[inline]
  pub(crate) const fn new(duration: Duration) -> Self {
    Self { duration, ticket: None, cancel_requested: false }
  }

  fn poll_with_duration<'a>(
    &mut self,
    mut cx: Cx<'a>,
    duration: Duration,
  ) -> Step<'a, Result<()>> {
    if self.ticket.is_none() {
      if self.cancel_requested {
        return Step::Done(Err(Error::cancelled()), cx);
      }
      let Some(ticket) = cx.sleep(duration) else {
        return Step::Pending(cx.park());
      };
      self.ticket = Some(ticket);
    }
    let Some(ticket) = &mut self.ticket else { unreachable!() };
    ticket.poll(cx)
  }
}

impl OpModel for Sleep {
  type Item = Result<()>;

  fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Self::Item> {
    self.poll_with_duration(cx, self.duration)
  }
}

impl crate::model::sealed::Sealed for Sleep {
  type Out = Result<()>;

  fn cancel_inner(&mut self) {
    self.cancel_requested = true;
    if let Some(t) = &mut self.ticket {
      t.cancel();
    }
  }

  fn poll_timed<'a>(
    &mut self,
    cx: Cx<'a>,
    duration: Duration,
    timed: &mut TimedDriverState,
  ) -> Step<'a, Result<()>> {
    if matches!(timed.0, TimedStateInner::Init { cancel_requested: true }) {
      self.cancel_inner();
    }
    let decision = crate::model::timed_state::decide_sleep_poll_timed(
      self.duration.as_nanos(),
      duration.as_nanos(),
      self.ticket.is_some(),
    );
    if decision.map_ok_to_timed_out {
      match self.poll_with_duration(cx, duration) {
        Step::Pending(p) => Step::Pending(p),
        Step::Done(Ok(()), cx) => Step::Done(Err(Error::timed_out()), cx),
        Step::Done(Err(e), cx) => Step::Done(Err(e), cx),
      }
    } else {
      self.poll(cx)
    }
  }
}

#[must_use = "a stream does nothing until it is started or polled"]
pub struct Interval {
  period: Duration,
  active: Option<TimerTicket>,
}

impl Interval {
  #[inline]
  pub(crate) const fn new(period: Duration) -> Self {
    Self { period, active: None }
  }

  #[inline]
  pub const fn period(&self) -> Duration {
    self.period
  }
}

impl OpStream for Interval {
  type Item = Result<Instant>;

  fn poll_next<'a>(&mut self, mut cx: Cx<'a>) -> Next<'a, Self::Item> {
    if self.active.is_none() {
      let Some(ticket) = cx.sleep(self.period) else {
        return Next::Pending(cx.park());
      };
      self.active = Some(ticket);
    }
    let Some(ticket) = &mut self.active else { unreachable!() };
    match ticket.poll(cx) {
      Step::Pending(p) => Next::Pending(p),
      Step::Done(Ok(()), cx) => {
        self.active = None;
        let now = cx.now();
        Next::Item(Ok(now), cx)
      }
      Step::Done(Err(_), cx) => {
        self.active = None;
        Next::End(cx)
      }
    }
  }
}

impl Nop {
  #[inline]
  pub(crate) fn new() -> Self {
    Self(Leaf::new((), |(), _| Ok(SysOp::Nop), finish_unit, HandleMode::None))
  }
}

impl_leaf_op!(Close, CloseState, Result<()>, OpMask::CLOSE_FIXED);

impl Close {
  pub(crate) fn new(handle: Handle) -> Self {
    Self(Leaf::new(
      CloseState { handle: Some(handle) },
      build_close,
      finish_close,
      HandleMode::None,
    ))
  }
}

fn build_close<'a>(
  s: &'a mut CloseState,
  bctx: &BuildCtx<'a>,
) -> Result<SysOp<'a>> {
  let Some(h) = s.handle.as_ref() else {
    return Ok(SysOp::Nop);
  };
  match bctx.check_target(h)? {
    OpTarget::Fixed(slot) => {
      bctx.set_raced_cleanup(
        crate::driver::ops::RacedCleanup::MarkClosedInRing(h.clone()),
      );
      Ok(SysOp::CloseFixed { slot })
    }
    OpTarget::Os(_) => Ok(SysOp::Nop),
  }
}

fn finish_close(
  cqe: Cqe,
  mut s: CloseState,
  _fh: Option<Handle>,
  _fctx: &FinishCtx<'_>,
) -> Result<()> {
  if let Some(h) = s.handle.take()
    && cqe.result().is_ok()
  {
    h.mark_closed_in_ring();
  }
  cqe.result().map(|_| ())
}

fn finish_created<S>(
  cqe: Cqe,
  _state: S,
  fh: Option<Handle>,
  fctx: &FinishCtx<'_>,
) -> Result<Handle> {
  cqe.result().map(|raw| adopt_created_handle(raw, fh, fctx))
}

fn finish_buf_mut<B: IoBufMut>(cqe: Cqe, mut buf: B) -> BufResult<usize, B> {
  if let Ok(n) = cqe.result() {
    let init = n.min(buf.total_capacity());
    // SAFETY: backend reported `n` sequential bytes initialized in `buf`.
    unsafe { buf.set_init(init) };
  }
  (cqe.result(), buf)
}

fn finish_bytes_mut<B: IoBytesMut>(
  cqe: Cqe,
  mut buf: B,
) -> BufResult<usize, B> {
  if let Ok(n) = cqe.result() {
    let init = n.min(buf.capacity());
    // SAFETY: backend reported `n` bytes written into `buf`.
    unsafe { buf.set_init(init) };
  }
  (cqe.result(), buf)
}

mod fs;
mod lazy;
mod multi;
#[allow(clippy::redundant_pub_crate)]
mod net;

#[cfg(test)]
mod tests;

pub use fs::*;
pub use multi::*;
pub use net::*;
