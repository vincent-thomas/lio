//! Concrete [`OpModel`] and [`OpStream`] state types returned by [`crate::api`].

use alloc_crate::vec::Vec;
use core::ffi::CStr;
use core::net::SocketAddr;
use core::time::Duration;

use crate::alloc::AllocHandle;
use crate::api::{Pid, UnixAddr};
use crate::backend::sys::{
  CPath, CapFlags, Cqe, FileMode, FileStat, FileTimeUpdate, LinkKind, NetAddr,
  OpMask, OpenFlags, PathOrFd, ReadDirBuf, ReadFlags, RecvFlags, SendFlags,
  ShutdownHow, SockDomain, SockProto, SockType, SpawnSpec, SysOp, UnlinkKind,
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
  use super::*;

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
    pub(super) flags: ReadFlags,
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
    pub(super) old_dir: Result<DirHandle>,
    pub(super) old_path: Result<CPath>,
    pub(super) new_dir: Result<DirHandle>,
    pub(super) new_path: Result<CPath>,
  }

  pub struct LinkAtState {
    pub(super) source_dir: Result<DirHandle>,
    pub(super) source_path: Result<CPath>,
    pub(super) new_dir: Result<DirHandle>,
    pub(super) new_path: Result<CPath>,
    pub(super) kind: LinkKind,
  }

  pub struct SetTimesState {
    pub(super) target: TargetSpec,
    pub(super) accessed: FileTimeUpdate,
    pub(super) modified: FileTimeUpdate,
  }

  pub struct SpawnState {
    pub(super) spec: Result<SpawnSpec>,
    pub(super) args_ptrs: Vec<&'static CStr, AllocHandle>,
    pub(super) env_ptrs: Vec<&'static CStr, AllocHandle>,
  }
}

use state::*;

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
        self.0.poll_timed(cx, duration, timed)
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
      @base $name < $B : $bound >, $state, $out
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
      @base $name < $B : $bound >, $state, $out
    );

    impl<$B: $bound + 'static> ChainOp for $name<$B> {
      const MASK: OpMask = $mask;

      #[inline]
      fn is_step_ok(out: &Self::Out) -> bool {
        ($check_ok)(out)
      }
    }
  };
  (@base $name:ident < $B:ident : $bound:ident >, $state:ty, $out:ty) => {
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
        self.0.poll_timed(cx, duration, timed)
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
  match fh {
    Some(h) => {
      h.mark_fixed_opened(true);
      h
    }
    None => fctx.adopt_raw_handle(raw),
  }
}

#[inline]
fn finish_unit<S>(
  cqe: Cqe,
  _state: S,
  _fh: Option<Handle>,
  _fctx: &FinishCtx<'_>,
) -> Result<()> {
  cqe.result.map(|_| ())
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
}

impl OpModel for Sleep {
  type Item = Result<()>;

  fn poll<'a>(&mut self, mut cx: Cx<'a>) -> Step<'a, Self::Item> {
    if self.ticket.is_none() {
      if self.cancel_requested {
        return Step::Done(Err(Error::cancelled()), cx);
      }
      let Some(ticket) = cx.sleep(self.duration) else {
        return Step::Pending(cx.park());
      };
      self.ticket = Some(ticket);
    }
    let Some(ticket) = &mut self.ticket else { unreachable!() };
    ticket.poll(cx)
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
    if let TimedStateInner::Init { cancel_requested: true } = timed.0 {
      self.cancel_inner();
    }
    if duration < self.duration {
      if self.ticket.is_none() {
        self.duration = duration;
      }
      match self.poll(cx) {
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
    OpTarget::Fixed(slot) => Ok(SysOp::CloseFixed { slot }),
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
    && cqe.result.is_ok()
  {
    h.mark_closed_in_ring();
  }
  cqe.result.map(|_| ())
}

impl_leaf_op!(Socket, SocketState, Result<Handle>, OpMask::SOCKET);

impl Socket {
  pub(crate) fn new(
    domain: SockDomain,
    ty: SockType,
    proto: SockProto,
  ) -> Self {
    Self(Leaf::new(
      SocketState { domain, ty, proto },
      build_socket,
      finish_created,
      HandleMode::CreateAutoFixed,
    ))
  }

  #[inline]
  pub fn os_handle(mut self) -> Self {
    self.0.set_handle_mode(HandleMode::CreateOs);
    self
  }
}

impl<D> Io<Socket, D> {
  #[inline]
  pub fn os_handle(mut self) -> Self {
    self.model_mut().0.set_handle_mode(HandleMode::CreateOs);
    self
  }
}

fn build_socket<'a>(
  s: &'a mut SocketState,
  _bctx: &BuildCtx<'a>,
) -> Result<SysOp<'a>> {
  if !is_supported_socket(s.domain, s.ty, s.proto) {
    return Err(Error::new(ErrorKind::InvalidInput));
  }
  Ok(SysOp::Socket { domain: s.domain, ty: s.ty, proto: s.proto })
}

fn finish_created<S>(
  cqe: Cqe,
  _state: S,
  fh: Option<Handle>,
  fctx: &FinishCtx<'_>,
) -> Result<Handle> {
  cqe.result.map(|raw| adopt_created_handle(raw, fh, fctx))
}

fn build_accept<'a>(
  s: &'a mut AcceptState,
  bctx: &BuildCtx<'a>,
) -> Result<SysOp<'a>> {
  let fd = bctx.check_target(&s.listener)?;
  s.peer = None;
  Ok(SysOp::Accept {
    fd,
    peer: Some(crate::backend::sys::OutMut::new(&mut s.peer)),
  })
}

impl_leaf_op!(
  @vis pub(crate),
  AcceptAddr,
  AcceptState,
  Result<(Handle, Option<NetAddr>)>,
  OpMask::ACCEPT
);

impl AcceptAddr {
  pub(crate) fn new(listener: Handle) -> Self {
    Self(Leaf::new(
      AcceptState { listener, peer: None },
      build_accept,
      |cqe, s, fh, fctx| {
        cqe.result.map(|raw| (adopt_created_handle(raw, fh, fctx), s.peer))
      },
      HandleMode::CreateAutoFixed,
    ))
  }

  #[inline]
  pub fn os_handle(mut self) -> Self {
    self.0.set_handle_mode(HandleMode::CreateOs);
    self
  }
}

impl_leaf_op!(
  Accept,
  AcceptState,
  Result<(Handle, SocketAddr)>,
  OpMask::ACCEPT
);

impl Accept {
  pub(crate) fn new(listener: Handle) -> Self {
    Self(Leaf::new(
      AcceptState { listener, peer: None },
      build_accept,
      finish_accept_ip,
      HandleMode::CreateAutoFixed,
    ))
  }

  #[inline]
  pub fn os_handle(mut self) -> Self {
    self.0.set_handle_mode(HandleMode::CreateOs);
    self
  }
}

impl<D> Io<Accept, D> {
  #[inline]
  pub fn os_handle(mut self) -> Self {
    self.model_mut().0.set_handle_mode(HandleMode::CreateOs);
    self
  }
}

fn finish_accept_ip(
  cqe: Cqe,
  s: AcceptState,
  fh: Option<Handle>,
  fctx: &FinishCtx<'_>,
) -> Result<(Handle, SocketAddr)> {
  let raw = cqe.result?;
  let handle = adopt_created_handle(raw, fh, fctx);
  match s.peer.and_then(NetAddr::to_socket_addr) {
    Some(addr) => Ok((handle, addr)),
    None => {
      Err(Error::with_reason(ErrorKind::Unsupported, Reason::InvalidAddress))
    }
  }
}

impl_leaf_op!(
  AcceptUnix,
  AcceptState,
  Result<(Handle, UnixAddr)>,
  OpMask::ACCEPT
);

impl AcceptUnix {
  pub(crate) fn new(listener: Handle) -> Self {
    Self(Leaf::new(
      AcceptState { listener, peer: None },
      build_accept,
      finish_accept_unix,
      HandleMode::CreateAutoFixed,
    ))
  }

  #[inline]
  pub fn os_handle(mut self) -> Self {
    self.0.set_handle_mode(HandleMode::CreateOs);
    self
  }
}

impl<D> Io<AcceptUnix, D> {
  #[inline]
  pub fn os_handle(mut self) -> Self {
    self.model_mut().0.set_handle_mode(HandleMode::CreateOs);
    self
  }
}

fn finish_accept_unix(
  cqe: Cqe,
  s: AcceptState,
  fh: Option<Handle>,
  fctx: &FinishCtx<'_>,
) -> Result<(Handle, UnixAddr)> {
  let raw = cqe.result?;
  let handle = adopt_created_handle(raw, fh, fctx);
  UnixAddr::from_net_addr(s.peer).map(|peer| (handle, peer))
}

impl_leaf_op!(Connect, AddrOpState, Result<()>, OpMask::CONNECT);

impl Connect {
  pub(crate) fn new(socket: Handle, addr: Result<NetAddr>) -> Self {
    Self(Leaf::new(
      AddrOpState { socket, addr },
      |s, bctx| {
        let fd = bctx.check_target(&s.socket)?;
        Ok(SysOp::Connect { fd, addr: s.addr? })
      },
      finish_unit,
      HandleMode::None,
    ))
  }
}

impl_leaf_op!(Bind, AddrOpState, Result<()>, OpMask::BIND);

impl Bind {
  pub(crate) fn new(socket: Handle, addr: Result<NetAddr>) -> Self {
    Self(Leaf::new(
      AddrOpState { socket, addr },
      |s, bctx| {
        let fd = bctx.check_target(&s.socket)?;
        Ok(SysOp::Bind { fd, addr: s.addr? })
      },
      finish_unit,
      HandleMode::None,
    ))
  }
}

impl_leaf_op!(Listen, ListenState, Result<()>, OpMask::LISTEN);

impl Listen {
  pub(crate) fn new(socket: Handle, backlog: i32) -> Self {
    Self(Leaf::new(
      ListenState { socket, backlog },
      |s, bctx| {
        let fd = bctx.check_target(&s.socket)?;
        Ok(SysOp::Listen { fd, backlog: s.backlog })
      },
      finish_unit,
      HandleMode::None,
    ))
  }
}

impl_leaf_op!(Shutdown, ShutdownState, Result<()>, OpMask::SHUTDOWN);

impl Shutdown {
  pub(crate) fn new(socket: Handle, how: ShutdownHow) -> Self {
    Self(Leaf::new(
      ShutdownState { socket, how },
      |s, bctx| {
        let fd = bctx.check_target(&s.socket)?;
        Ok(SysOp::Shutdown { fd, how: s.how })
      },
      finish_unit,
      HandleMode::None,
    ))
  }
}

fn build_recv<'a, B: IoBufMut>(
  s: &'a mut RecvState<B>,
  bctx: &BuildCtx<'a>,
) -> Result<SysOp<'a>> {
  let fd = bctx.check_target(&s.socket)?;
  let alloc = bctx.alloc();
  let scratch = s.scratch.get_or_insert_with(|| B::Scratch::new_in(alloc));
  let bufs = s.buf.fill_slices_mut(scratch);
  Ok(SysOp::Recv { fd, bufs, from: None, flags: s.flags })
}

impl_leaf_op_generic!(
  Recv<B: IoBufMut>,
  RecvState<B>,
  BufResult<usize, B>,
  OpMask::RECV
);

impl<B: IoBufMut + 'static> Recv<B> {
  pub(crate) fn new(socket: Handle, buf: B, flags: RecvFlags) -> Self {
    Self(Leaf::new(
      RecvState { socket, buf, scratch: None, flags },
      build_recv,
      finish_recv,
      HandleMode::None,
    ))
  }
}

fn finish_recv<B: IoBufMut>(
  cqe: Cqe,
  mut s: RecvState<B>,
  _fh: Option<Handle>,
  _fctx: &FinishCtx<'_>,
) -> BufResult<usize, B> {
  if let Ok(n) = cqe.result {
    let init = n.min(s.buf.total_capacity());
    // SAFETY: backend reported `n` sequential bytes initialized in `s.buf`.
    unsafe { s.buf.set_init(init) };
  }
  (cqe.result, s.buf)
}

fn build_recv_from<'a, B: IoBufMut>(
  s: &'a mut RecvFromState<B>,
  bctx: &BuildCtx<'a>,
) -> Result<SysOp<'a>> {
  let fd = bctx.check_target(&s.socket)?;
  let alloc = bctx.alloc();
  let scratch = s.scratch.get_or_insert_with(|| B::Scratch::new_in(alloc));
  let bufs = s.buf.fill_slices_mut(scratch);
  s.from = None;
  let from = Some(crate::backend::sys::OutMut::new(&mut s.from));
  Ok(SysOp::Recv { fd, bufs, from, flags: s.flags })
}

impl_leaf_op_generic!(
  RecvFrom<B: IoBufMut>,
  RecvFromState<B>,
  (Result<usize>, B, Option<SocketAddr>),
  OpMask::RECV
);

impl<B: IoBufMut + 'static> RecvFrom<B> {
  pub(crate) fn new(socket: Handle, buf: B, flags: RecvFlags) -> Self {
    Self(Leaf::new(
      RecvFromState { socket, buf, scratch: None, from: None, flags },
      build_recv_from,
      finish_recv_from,
      HandleMode::None,
    ))
  }
}

fn finish_recv_from<B: IoBufMut>(
  cqe: Cqe,
  mut s: RecvFromState<B>,
  _fh: Option<Handle>,
  _fctx: &FinishCtx<'_>,
) -> (Result<usize>, B, Option<SocketAddr>) {
  if let Ok(n) = cqe.result {
    let init = n.min(s.buf.total_capacity());
    // SAFETY: backend reported `n` sequential bytes initialized in `s.buf`.
    unsafe { s.buf.set_init(init) };
  }
  let from = if cqe.result.is_ok() {
    s.from.and_then(NetAddr::to_socket_addr)
  } else {
    None
  };
  (cqe.result, s.buf, from)
}

impl_leaf_op_generic!(
  Send<B: IoBuf>,
  SendState<B>,
  BufResult<usize, B>,
  OpMask::SEND,
  is_full_write::<B>
);

impl<B: IoBuf + 'static> Send<B> {
  pub(crate) fn new(socket: Handle, buf: B, flags: SendFlags) -> Self {
    Self(Leaf::new(
      SendState { socket, buf, scratch: None, flags },
      build_send,
      |cqe, s, _, _| (cqe.result, s.buf),
      HandleMode::None,
    ))
  }
}

fn build_send<'a, B: IoBuf>(
  s: &'a mut SendState<B>,
  bctx: &BuildCtx<'a>,
) -> Result<SysOp<'a>> {
  let fd = bctx.check_target(&s.socket)?;
  let alloc = bctx.alloc();
  let scratch = s.scratch.get_or_insert_with(|| B::Scratch::new_in(alloc));
  let bufs = s.buf.fill_slices(scratch);
  Ok(SysOp::Send { fd, bufs, to: None, flags: s.flags })
}

impl_leaf_op_generic!(
  SendTo<B: IoBuf>,
  SendToState<B>,
  BufResult<usize, B>,
  OpMask::SEND,
  is_full_write::<B>
);

impl<B: IoBuf + 'static> SendTo<B> {
  pub(crate) fn new(
    socket: Handle,
    buf: B,
    to: Result<NetAddr>,
    flags: SendFlags,
  ) -> Self {
    Self(Leaf::new(
      SendToState { socket, buf, scratch: None, to, flags },
      build_send_to,
      |cqe, s, _, _| (cqe.result, s.buf),
      HandleMode::None,
    ))
  }
}

fn build_send_to<'a, B: IoBuf>(
  s: &'a mut SendToState<B>,
  bctx: &BuildCtx<'a>,
) -> Result<SysOp<'a>> {
  let fd = bctx.check_target(&s.socket)?;
  let to = Some(s.to?);
  let alloc = bctx.alloc();
  let scratch = s.scratch.get_or_insert_with(|| B::Scratch::new_in(alloc));
  let bufs = s.buf.fill_slices(scratch);
  Ok(SysOp::Send { fd, bufs, to, flags: s.flags })
}

impl_leaf_op_generic!(
  Read<B: IoBufMut>,
  ReadState<B>,
  BufResult<usize, B>,
  OpMask::READ
);

impl<B: IoBufMut + 'static> Read<B> {
  pub(crate) fn new(file: Handle, buf: B, offset: Option<u64>) -> Self {
    Self(Leaf::new(
      ReadState { file, buf, scratch: None, offset, flags: ReadFlags::empty() },
      build_read,
      finish_read,
      HandleMode::None,
    ))
  }
}

fn build_read<'a, B: IoBufMut>(
  s: &'a mut ReadState<B>,
  bctx: &BuildCtx<'a>,
) -> Result<SysOp<'a>> {
  if !is_valid_file_offset(s.offset) {
    return Err(Error::with_reason(
      ErrorKind::InvalidInput,
      Reason::OffsetOverflow,
    ));
  }
  let fd = bctx.check_target(&s.file)?;
  let alloc = bctx.alloc();
  let scratch = s.scratch.get_or_insert_with(|| B::Scratch::new_in(alloc));
  let bufs = s.buf.fill_slices_mut(scratch);
  Ok(SysOp::Read { fd, bufs, offset: s.offset, flags: s.flags })
}

fn finish_read<B: IoBufMut>(
  cqe: Cqe,
  mut s: ReadState<B>,
  _fh: Option<Handle>,
  _fctx: &FinishCtx<'_>,
) -> BufResult<usize, B> {
  if let Ok(n) = cqe.result {
    let init = n.min(s.buf.total_capacity());
    // SAFETY: backend reported `n` sequential bytes initialized in `s.buf`.
    unsafe { s.buf.set_init(init) };
  }
  (cqe.result, s.buf)
}

impl_leaf_op_generic!(
  Write<B: IoBuf>,
  WriteState<B>,
  BufResult<usize, B>,
  OpMask::WRITE,
  is_full_write::<B>
);

#[inline]
fn is_full_write<B: IoBuf>(out: &BufResult<usize, B>) -> bool {
  matches!(out.0, Ok(n) if n >= out.1.total_len())
}

impl<B: IoBuf + 'static> Write<B> {
  pub(crate) fn new(file: Handle, buf: B, offset: Option<u64>) -> Self {
    Self::with_flags(file, buf, offset, WriteFlags::empty())
  }

  pub(crate) fn with_flags(
    file: Handle,
    buf: B,
    offset: Option<u64>,
    flags: WriteFlags,
  ) -> Self {
    Self(Leaf::new(
      WriteState { file, buf, scratch: None, offset, flags },
      build_write,
      |cqe, s, _, _| (cqe.result, s.buf),
      HandleMode::None,
    ))
  }
}

fn build_write<'a, B: IoBuf>(
  s: &'a mut WriteState<B>,
  bctx: &BuildCtx<'a>,
) -> Result<SysOp<'a>> {
  if !is_valid_file_offset(s.offset) {
    return Err(Error::with_reason(
      ErrorKind::InvalidInput,
      Reason::OffsetOverflow,
    ));
  }
  let fd = bctx.check_target(&s.file)?;
  let alloc = bctx.alloc();
  let scratch = s.scratch.get_or_insert_with(|| B::Scratch::new_in(alloc));
  let bufs = s.buf.fill_slices(scratch);
  Ok(SysOp::Write { fd, bufs, offset: s.offset, flags: s.flags })
}

impl_leaf_op!(Fsync, FsyncState, Result<()>, OpMask::FSYNC);

impl Fsync {
  pub(crate) fn new(file: Handle, data_only: bool) -> Self {
    Self(Leaf::new(
      FsyncState { file, data_only },
      |s, bctx| {
        let fd = bctx.check_target(&s.file)?;
        Ok(SysOp::Fsync { fd, data_only: s.data_only })
      },
      finish_unit,
      HandleMode::None,
    ))
  }
}

impl_leaf_op!(Ftruncate, FtruncateState, Result<()>, OpMask::FTRUNCATE);

impl Ftruncate {
  pub(crate) fn new(file: Handle, len: u64) -> Self {
    Self(Leaf::new(
      FtruncateState { file, len },
      |s, bctx| {
        if !is_valid_file_offset(Some(s.len)) {
          return Err(Error::with_reason(
            ErrorKind::InvalidInput,
            Reason::OffsetOverflow,
          ));
        }
        let fd = bctx.check_target(&s.file)?;
        Ok(SysOp::Ftruncate { fd, len: s.len })
      },
      finish_unit,
      HandleMode::None,
    ))
  }
}

impl_leaf_op!(OpenAt, OpenAtState, Result<Handle>, OpMask::OPEN_AT);

impl OpenAt {
  pub(crate) fn new(
    dir: Result<DirHandle>,
    path: Result<CPath>,
    flags: Result<OpenFlags>,
    mode: FileMode,
  ) -> Self {
    let handle_mode = match flags {
      Ok(f) if f.contains(OpenFlags::DIRECTORY) => HandleMode::CreateOs,
      _ => HandleMode::CreateAutoFixed,
    };
    Self(Leaf::new(
      OpenAtState { dir, path, flags, mode },
      build_openat,
      finish_created,
      handle_mode,
    ))
  }

  #[inline]
  pub fn os_handle(mut self) -> Self {
    self.0.set_handle_mode(HandleMode::CreateOs);
    self
  }
}

impl<D> Io<OpenAt, D> {
  #[inline]
  pub fn os_handle(mut self) -> Self {
    self.model_mut().0.set_handle_mode(HandleMode::CreateOs);
    self
  }
}

fn build_openat<'a>(
  s: &'a mut OpenAtState,
  _bctx: &BuildCtx<'a>,
) -> Result<SysOp<'a>> {
  let dir = s.dir.as_ref().map_err(|e| *e)?.raw();
  let path = s.path.as_ref().map_err(|e| *e)?.as_cstr();
  let flags = s.flags?;
  Ok(SysOp::OpenAt { dir, path, flags, mode: s.mode })
}

pub(crate) enum TargetSpec {
  Fd(Handle),
  Path { dir: Result<DirHandle>, path: Result<CPath>, follow_symlinks: bool },
}

fn resolve_target<'a>(
  spec: &'a TargetSpec,
  bctx: &BuildCtx<'a>,
) -> Result<PathOrFd<'a>> {
  match spec {
    TargetSpec::Fd(h) => Ok(PathOrFd::Fd(bctx.check_target(h)?)),
    TargetSpec::Path { dir, path, follow_symlinks } => {
      let raw = dir.as_ref().map_err(|e| *e)?.raw();
      let cstr = path.as_ref().map_err(|e| *e)?.as_cstr();
      Ok(PathOrFd::Path {
        dir: raw,
        path: cstr,
        follow_symlinks: *follow_symlinks,
      })
    }
  }
}

impl_leaf_op!(Stat, StatState, Result<FileStat>, OpMask::STAT);

impl Stat {
  pub(crate) fn new(target: TargetSpec) -> Self {
    Self(Leaf::new(
      StatState { target, out: FileStat::zeroed() },
      |s, bctx| {
        let target = resolve_target(&s.target, bctx)?;
        Ok(SysOp::Stat {
          target,
          out: crate::backend::sys::OutMut::new(&mut s.out),
        })
      },
      |cqe, s, _, _| cqe.result.map(|_| s.out),
      HandleMode::None,
    ))
  }
}

impl_leaf_op!(ReadDir, ReadDirState, Result<ReadDirBuf>, OpMask::READ_DIR);

impl ReadDir {
  pub(crate) fn new(dir: Handle, buf: ReadDirBuf) -> Self {
    Self(Leaf::new(
      ReadDirState { dir, buf },
      |s, bctx| {
        let fd = bctx.check_target(&s.dir)?;
        Ok(SysOp::ReadDir {
          fd,
          buf: crate::backend::sys::OutMut::new(&mut s.buf),
        })
      },
      |cqe, s, _, _| cqe.result.map(|_| s.buf),
      HandleMode::None,
    ))
  }
}

impl_leaf_op_generic!(
  ReadlinkAt<B: IoBytesMut>,
  ReadlinkAtState<B>,
  BufResult<usize, B>,
  OpMask::READLINK_AT
);

impl<B: IoBytesMut + 'static> ReadlinkAt<B> {
  pub(crate) fn new(
    dir: Result<DirHandle>,
    path: Result<CPath>,
    buf: B,
  ) -> Self {
    Self(Leaf::new(
      ReadlinkAtState { dir, path, buf },
      |s, _| {
        let dir = s.dir.as_ref().map_err(|e| *e)?.raw();
        let path = s.path.as_ref().map_err(|e| *e)?.as_cstr();
        let buf = BufSliceMut::from_uninit(s.buf.as_uninit_mut());
        Ok(SysOp::ReadlinkAt { dir, path, buf })
      },
      finish_bytes_mut_readlink,
      HandleMode::None,
    ))
  }
}

fn finish_bytes_mut_readlink<B: IoBytesMut>(
  cqe: Cqe,
  mut s: ReadlinkAtState<B>,
  _fh: Option<Handle>,
  _fctx: &FinishCtx<'_>,
) -> BufResult<usize, B> {
  if let Ok(n) = cqe.result {
    let init = n.min(s.buf.capacity());
    // SAFETY: backend reported `n` bytes written into `s.buf`.
    unsafe { s.buf.set_init(init) };
  }
  (cqe.result, s.buf)
}

impl_leaf_op_generic!(
  GetCwd<B: IoBytesMut>,
  GetCwdState<B>,
  BufResult<usize, B>,
  OpMask::GET_CWD
);

impl<B: IoBytesMut + 'static> GetCwd<B> {
  pub(crate) fn new(buf: B) -> Self {
    Self(Leaf::new(
      GetCwdState { buf },
      |s, _| {
        let buf = BufSliceMut::from_uninit(s.buf.as_uninit_mut());
        Ok(SysOp::GetCwd { buf })
      },
      finish_bytes_mut_getcwd,
      HandleMode::None,
    ))
  }
}

fn finish_bytes_mut_getcwd<B: IoBytesMut>(
  cqe: Cqe,
  mut s: GetCwdState<B>,
  _fh: Option<Handle>,
  _fctx: &FinishCtx<'_>,
) -> BufResult<usize, B> {
  if let Ok(n) = cqe.result {
    let init = n.min(s.buf.capacity());
    // SAFETY: backend reported `n` bytes written into `s.buf`.
    unsafe { s.buf.set_init(init) };
  }
  (cqe.result, s.buf)
}

impl_leaf_op!(MkdirAt, MkdirAtState, Result<()>, OpMask::MKDIR_AT);

impl MkdirAt {
  pub(crate) fn new(
    dir: Result<DirHandle>,
    path: Result<CPath>,
    mode: FileMode,
  ) -> Self {
    Self(Leaf::new(
      MkdirAtState { dir, path, mode },
      |s, _| {
        let dir = s.dir.as_ref().map_err(|e| *e)?.raw();
        let path = s.path.as_ref().map_err(|e| *e)?.as_cstr();
        Ok(SysOp::MkdirAt { dir, path, mode: s.mode })
      },
      finish_unit,
      HandleMode::None,
    ))
  }
}

impl_leaf_op!(UnlinkAt, UnlinkAtState, Result<()>, OpMask::UNLINK_AT);

impl UnlinkAt {
  pub(crate) fn new(
    dir: Result<DirHandle>,
    path: Result<CPath>,
    kind: UnlinkKind,
  ) -> Self {
    Self(Leaf::new(
      UnlinkAtState { dir, path, kind },
      |s, _| {
        let dir = s.dir.as_ref().map_err(|e| *e)?.raw();
        let path = s.path.as_ref().map_err(|e| *e)?.as_cstr();
        Ok(SysOp::UnlinkAt { dir, path, kind: s.kind })
      },
      finish_unit,
      HandleMode::None,
    ))
  }
}

impl_leaf_op!(RenameAt, RenameAtState, Result<()>, OpMask::RENAME_AT);

impl RenameAt {
  pub(crate) fn new(
    old_dir: Result<DirHandle>,
    old_path: Result<CPath>,
    new_dir: Result<DirHandle>,
    new_path: Result<CPath>,
  ) -> Self {
    Self(Leaf::new(
      RenameAtState { old_dir, old_path, new_dir, new_path },
      |s, _| {
        let old_dir = s.old_dir.as_ref().map_err(|e| *e)?.raw();
        let old_path = s.old_path.as_ref().map_err(|e| *e)?.as_cstr();
        let new_dir = s.new_dir.as_ref().map_err(|e| *e)?.raw();
        let new_path = s.new_path.as_ref().map_err(|e| *e)?.as_cstr();
        Ok(SysOp::RenameAt { old_dir, old_path, new_dir, new_path })
      },
      finish_unit,
      HandleMode::None,
    ))
  }
}

impl_leaf_op!(LinkAt, LinkAtState, Result<()>, OpMask::LINK_AT);

impl LinkAt {
  pub(crate) fn new(
    source_dir: Result<DirHandle>,
    source_path: Result<CPath>,
    new_dir: Result<DirHandle>,
    new_path: Result<CPath>,
    kind: LinkKind,
  ) -> Self {
    Self(Leaf::new(
      LinkAtState { source_dir, source_path, new_dir, new_path, kind },
      |s, _| {
        let source_dir = s.source_dir.as_ref().map_err(|e| *e)?.raw();
        let source_path = s.source_path.as_ref().map_err(|e| *e)?.as_cstr();
        let new_dir = s.new_dir.as_ref().map_err(|e| *e)?.raw();
        let new_path = s.new_path.as_ref().map_err(|e| *e)?.as_cstr();
        Ok(SysOp::LinkAt {
          kind: s.kind,
          source_dir,
          source_path,
          new_dir,
          new_path,
        })
      },
      finish_unit,
      HandleMode::None,
    ))
  }
}

impl_leaf_op!(SetTimes, SetTimesState, Result<()>, OpMask::SET_TIMES);

impl SetTimes {
  pub(crate) fn new(
    target: TargetSpec,
    accessed: FileTimeUpdate,
    modified: FileTimeUpdate,
  ) -> Self {
    Self(Leaf::new(
      SetTimesState { target, accessed, modified },
      |s, bctx| {
        if !is_valid_file_time(s.accessed) || !is_valid_file_time(s.modified) {
          return Err(Error::with_reason(
            ErrorKind::InvalidInput,
            Reason::InvalidTimestamp,
          ));
        }
        let target = resolve_target(&s.target, bctx)?;
        Ok(SysOp::SetTimes {
          target,
          accessed: s.accessed,
          modified: s.modified,
        })
      },
      finish_unit,
      HandleMode::None,
    ))
  }
}

impl_leaf_op!(Spawn, SpawnState, Result<Pid>, OpMask::SPAWN);

impl Spawn {
  pub(crate) fn new(spec: Result<SpawnSpec>) -> Self {
    Self(Leaf::new(
      SpawnState {
        spec,
        args_ptrs: Vec::new_in(AllocHandle::global()),
        env_ptrs: Vec::new_in(AllocHandle::global()),
      },
      build_spawn,
      |cqe, _, _, _| cqe.result.map(|raw| Pid::from_raw(raw as i64)),
      HandleMode::None,
    ))
  }
}

fn build_spawn<'a>(
  s: &'a mut SpawnState,
  bctx: &BuildCtx<'a>,
) -> Result<SysOp<'a>> {
  let spec = s.spec.as_ref().map_err(|e| *e)?;
  if s.args_ptrs.is_empty() && !spec.args.is_empty() {
    s.args_ptrs = Vec::with_capacity_in(spec.args.len(), bctx.alloc());
    for arg in &spec.args {
      // SAFETY: `spec` is pinned in `SpawnState` alongside `args_ptrs` until CQE.
      let cstr: &'static CStr = unsafe { core::mem::transmute(arg.as_cstr()) };
      s.args_ptrs.push(cstr);
    }
  }
  let env = if let Some(env_list) = &spec.env {
    if s.env_ptrs.is_empty() && !env_list.is_empty() {
      s.env_ptrs = Vec::with_capacity_in(env_list.len(), bctx.alloc());
      for entry in env_list {
        // SAFETY: `spec` is pinned in `SpawnState` alongside `env_ptrs` until CQE.
        let cstr: &'static CStr =
          unsafe { core::mem::transmute(entry.as_cstr()) };
        s.env_ptrs.push(cstr);
      }
    }
    // SAFETY: `s.env_ptrs` lives for `'a` and borrows strings pinned in `s.spec`.
    let slice: &'a [&'a CStr] =
      unsafe { core::mem::transmute(s.env_ptrs.as_slice()) };
    Some(slice)
  } else {
    None
  };
  // SAFETY: `s.args_ptrs` lives for `'a` and borrows strings pinned in `s.spec`.
  let args: &'a [&'a CStr] =
    unsafe { core::mem::transmute(s.args_ptrs.as_slice()) };
  Ok(SysOp::Spawn { program: spec.program.as_cstr(), args, env })
}

struct MultiAcceptSlot {
  listener: Handle,
  allocate_fixed: bool,
}

unsafe fn build_accept_multi(
  ptr: *mut u8,
  lease_id: *const (),
  _alloc: &AllocHandle,
) -> Result<SysOp<'static>> {
  // SAFETY: `ptr` points to `MultiAcceptSlot` pinned in `OpSlot`.
  let slot = unsafe { &mut *ptr.cast::<MultiAcceptSlot>() };
  let fd = slot.listener.checked_target(lease_id)?;
  Ok(SysOp::AcceptMulti { fd, allocate_fixed: slot.allocate_fixed })
}

enum AcceptMultiMode {
  Idle,
  Multi { ticket: MultiTicket<MultiAcceptSlot>, fixed: bool },
  Fallback(AcceptAddr),
  Ended,
}

#[must_use = "a stream does nothing until it is started or polled"]
pub struct AcceptMulti {
  listener: Handle,
  prefer_fixed: bool,
  cancelled: bool,
  mode: AcceptMultiMode,
}

impl AcceptMulti {
  pub(crate) fn new(listener: Handle) -> Self {
    Self {
      listener,
      prefer_fixed: true,
      cancelled: false,
      mode: AcceptMultiMode::Idle,
    }
  }

  #[inline]
  pub fn os_handle(mut self) -> Self {
    self.prefer_fixed = false;
    self
  }

  pub fn cancel(&mut self) {
    self.cancelled = true;
    match &mut self.mode {
      AcceptMultiMode::Idle => self.mode = AcceptMultiMode::Ended,
      AcceptMultiMode::Multi { ticket, .. } => ticket.cancel(),
      AcceptMultiMode::Fallback(accept) => crate::model::Atomic::cancel(accept),
      AcceptMultiMode::Ended => {}
    }
  }

  fn make_fallback(&self) -> AcceptAddr {
    let op = AcceptAddr::new(self.listener.clone());
    if self.prefer_fixed { op } else { op.os_handle() }
  }

  fn arm_multi<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Result<()>> {
    let caps = cx.caps();
    let fixed = self.prefer_fixed && caps.flags.contains(CapFlags::FIXED_FILES);
    let cleanup = if fixed {
      RacedCleanup::CloseAllocatedFixed
    } else {
      RacedCleanup::CloseRawHandle
    };
    let res = {
      let mut d = cx.driver().borrow_mut();
      let task = cx.task_key_in(&mut d);
      if !d.ops.can_alloc(1) {
        d.tasks.push_op_waiter(task);
        drop(d);
        return Step::Pending(cx.park());
      }
      d.submit_multi_in_slot(
        MultiAcceptSlot {
          listener: self.listener.clone(),
          allocate_fixed: fixed,
        },
        build_accept_multi,
        cleanup,
        task,
      )
    };
    match res {
      Ok(key) => {
        let ticket = MultiTicket::new(key, WeakDriver::from_rc(cx.driver()));
        self.mode = AcceptMultiMode::Multi { ticket, fixed };
        Step::Done(Ok(()), cx)
      }
      Err((err, _)) => {
        self.mode = AcceptMultiMode::Ended;
        Step::Done(Err(err), cx)
      }
    }
  }
}

impl<D> IoStream<AcceptMulti, D> {
  #[inline]
  pub fn os_handle(mut self) -> Self {
    self.stream_mut().prefer_fixed = false;
    self
  }

  #[inline]
  pub fn cancel(&mut self) {
    self.stream_mut().cancel();
  }
}

enum MultiPoll<'a> {
  Rearm(Cx<'a>),
  Yield(Next<'a, Result<Handle>>),
}

fn step_accept_multi<'a>(
  ticket: &mut MultiTicket<MultiAcceptSlot>,
  is_fixed: bool,
  cancelled: bool,
  cx: Cx<'a>,
) -> (MultiPoll<'a>, Option<AcceptMultiMode>) {
  match ticket.poll_next(cx) {
    MultiStep::Pending(p) => (MultiPoll::Yield(Next::Pending(p)), None),
    MultiStep::More(cqe, next_cx) => {
      let fctx = next_cx.finish_ctx();
      let item = cqe.result.map(|val| {
        if is_fixed {
          fctx.adopt_allocated_fixed(val)
        } else {
          fctx.adopt_raw_handle(val)
        }
      });
      (MultiPoll::Yield(Next::Item(item, next_cx)), None)
    }
    MultiStep::Done(cqe, _slot, next_cx) => match cqe.result {
      Ok(val) => {
        let fctx = next_cx.finish_ctx();
        let h = if is_fixed {
          fctx.adopt_allocated_fixed(val)
        } else {
          fctx.adopt_raw_handle(val)
        };
        let next_mode = if cancelled {
          AcceptMultiMode::Ended
        } else {
          AcceptMultiMode::Idle
        };
        (MultiPoll::Yield(Next::Item(Ok(h), next_cx)), Some(next_mode))
      }
      Err(err) if err.kind() == ErrorKind::Cancelled => {
        if cancelled {
          (MultiPoll::Yield(Next::End(next_cx)), Some(AcceptMultiMode::Ended))
        } else {
          (MultiPoll::Rearm(next_cx), Some(AcceptMultiMode::Idle))
        }
      }
      Err(err) => (
        MultiPoll::Yield(Next::Item(Err(err), next_cx)),
        Some(AcceptMultiMode::Ended),
      ),
    },
  }
}

impl OpStream for AcceptMulti {
  type Item = Result<Handle>;

  fn poll_next<'a>(&mut self, mut cx: Cx<'a>) -> Next<'a, Self::Item> {
    loop {
      if matches!(self.mode, AcceptMultiMode::Idle) {
        if cx.caps().flags.contains(CapFlags::ACCEPT_MULTI) {
          if let Err(err) = crate::ready_in_stream!(cx, ArmAcceptMulti(self)) {
            return Next::Item(Err(err), cx);
          }
        } else {
          self.mode = AcceptMultiMode::Fallback(self.make_fallback());
        }
      }
      match &mut self.mode {
        AcceptMultiMode::Idle => unreachable!(),
        AcceptMultiMode::Ended => return Next::End(cx),
        AcceptMultiMode::Fallback(accept) => {
          match crate::ready_in_stream!(cx, *accept) {
            Ok((conn, _)) => {
              if self.cancelled {
                self.mode = AcceptMultiMode::Ended;
              } else {
                let fresh = AcceptAddr::new(self.listener.clone());
                *accept =
                  if self.prefer_fixed { fresh } else { fresh.os_handle() };
              }
              return Next::Item(Ok(conn), cx);
            }
            Err(err)
              if self.cancelled && err.kind() == ErrorKind::Cancelled =>
            {
              self.mode = AcceptMultiMode::Ended;
              return Next::End(cx);
            }
            Err(err) => {
              self.mode = AcceptMultiMode::Ended;
              return Next::Item(Err(err), cx);
            }
          }
        }
        AcceptMultiMode::Multi { ticket, fixed } => {
          let (poll, next_mode) =
            step_accept_multi(ticket, *fixed, self.cancelled, cx);
          if let Some(m) = next_mode {
            self.mode = m;
          }
          match poll {
            MultiPoll::Rearm(next_cx) => cx = next_cx,
            MultiPoll::Yield(out) => return out,
          }
        }
      }
    }
  }
}

struct ArmAcceptMulti<'m>(&'m mut AcceptMulti);

impl OpModel for ArmAcceptMulti<'_> {
  type Item = Result<()>;

  #[inline]
  fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Result<()>> {
    self.0.arm_multi(cx)
  }
}

struct MultiRecvSlot {
  socket: Handle,
  buf_group: u16,
  flags: RecvFlags,
}

unsafe fn build_recv_multi(
  ptr: *mut u8,
  lease_id: *const (),
  _alloc: &AllocHandle,
) -> Result<SysOp<'static>> {
  // SAFETY: `ptr` points to `MultiRecvSlot` pinned in `OpSlot`.
  let slot = unsafe { &mut *ptr.cast::<MultiRecvSlot>() };
  let fd = slot.socket.checked_target(lease_id)?;
  Ok(SysOp::RecvMulti { fd, buf_group: slot.buf_group, flags: slot.flags })
}

enum RecvMultiMode {
  Idle,
  Multi(MultiTicket<MultiRecvSlot>),
  Ended,
}

#[must_use = "a stream does nothing until it is started or polled"]
pub struct RecvMulti {
  socket: Handle,
  buf_group: u16,
  flags: RecvFlags,
  mode: RecvMultiMode,
}

impl RecvMulti {
  pub(crate) fn new(socket: Handle, buf_group: u16, flags: RecvFlags) -> Self {
    Self { socket, buf_group, flags, mode: RecvMultiMode::Idle }
  }

  pub fn cancel(&mut self) {
    match &mut self.mode {
      RecvMultiMode::Idle => self.mode = RecvMultiMode::Ended,
      RecvMultiMode::Multi(ticket) => ticket.cancel(),
      RecvMultiMode::Ended => {}
    }
  }

  fn arm_multi<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Result<()>> {
    if !cx.caps().flags.contains(CapFlags::RECV_MULTI) {
      self.mode = RecvMultiMode::Ended;
      return Step::Done(Err(Error::unsupported()), cx);
    }
    let res = {
      let mut d = cx.driver().borrow_mut();
      let task = cx.task_key_in(&mut d);
      if !d.ops.can_alloc(1) {
        d.tasks.push_op_waiter(task);
        drop(d);
        return Step::Pending(cx.park());
      }
      d.submit_multi_in_slot(
        MultiRecvSlot {
          socket: self.socket.clone(),
          buf_group: self.buf_group,
          flags: self.flags,
        },
        build_recv_multi,
        RacedCleanup::ReplenishBuf { group: self.buf_group },
        task,
      )
    };
    match res {
      Ok(key) => {
        let ticket = MultiTicket::new(key, WeakDriver::from_rc(cx.driver()));
        self.mode = RecvMultiMode::Multi(ticket);
        Step::Done(Ok(()), cx)
      }
      Err((err, _)) => {
        self.mode = RecvMultiMode::Ended;
        Step::Done(Err(err), cx)
      }
    }
  }
}

impl<D> IoStream<RecvMulti, D> {
  #[inline]
  pub fn cancel(&mut self) {
    self.stream_mut().cancel();
  }
}

struct ArmRecvMulti<'m>(&'m mut RecvMulti);

impl OpModel for ArmRecvMulti<'_> {
  type Item = Result<()>;

  #[inline]
  fn poll<'a>(&mut self, cx: Cx<'a>) -> Step<'a, Result<()>> {
    self.0.arm_multi(cx)
  }
}

impl OpStream for RecvMulti {
  type Item = Result<RecvBuf>;

  fn poll_next<'a>(&mut self, mut cx: Cx<'a>) -> Next<'a, Self::Item> {
    if matches!(self.mode, RecvMultiMode::Idle)
      && let Err(err) = crate::ready_in_stream!(cx, ArmRecvMulti(self))
    {
      return Next::Item(Err(err), cx);
    }
    let group = self.buf_group;
    match &mut self.mode {
      RecvMultiMode::Idle => unreachable!(),
      RecvMultiMode::Ended => Next::End(cx),
      RecvMultiMode::Multi(ticket) => match ticket.poll_next(cx) {
        MultiStep::Pending(p) => Next::Pending(p),
        MultiStep::More(cqe, next_cx) => {
          let res = next_cx.finish_ctx().resolve_recv_buf(group, cqe);
          Next::Item(res, next_cx)
        }
        MultiStep::Done(cqe, _, next_cx) => match cqe.result {
          Ok(0) => {
            let _ = next_cx.finish_ctx().resolve_recv_buf(group, cqe);
            self.mode = RecvMultiMode::Ended;
            Next::End(next_cx)
          }
          Ok(_) => {
            let res = next_cx.finish_ctx().resolve_recv_buf(group, cqe);
            self.mode = RecvMultiMode::Idle;
            Next::Item(res, next_cx)
          }
          Err(err) if err.kind() == ErrorKind::Cancelled => {
            self.mode = RecvMultiMode::Ended;
            Next::End(next_cx)
          }
          Err(err) => {
            self.mode = RecvMultiMode::Ended;
            Next::Item(Err(err), next_cx)
          }
        },
      },
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::Lio;
  use crate::api;
  use crate::backend::Checked;
  use crate::backend::sys::{Caps, CqeFlags, FileTime, OpId};
  use crate::backend::testing::{POISON, ScriptedBackend};
  use alloc_crate::rc::Rc;
  use core::cell::RefCell;

  #[test]
  fn leaf_ops_submit_expected_masks_and_validate_inputs() {
    let backend = ScriptedBackend::auto(Ok(3));
    let lio = Lio::new_with_backend(Checked::new(backend), 8).unwrap();
    let fd = Handle::stdin();
    let cwd = DirHandle::cwd();
    let addr: SocketAddr = "127.0.0.1:4000".parse().unwrap();

    lio.block_on(api::nop()).unwrap().unwrap();
    lio.block_on(api::bind(&fd, addr)).unwrap().unwrap();
    lio.block_on(api::connect(&fd, addr)).unwrap().unwrap();
    lio.block_on(api::listen(&fd, 8)).unwrap().unwrap();
    lio.block_on(api::shutdown(&fd, ShutdownHow::Write)).unwrap().unwrap();
    lio.block_on(api::fsync(&fd)).unwrap().unwrap();
    lio.block_on(api::fdatasync(&fd)).unwrap().unwrap();
    lio.block_on(api::ftruncate(&fd, 64)).unwrap().unwrap();
    lio
      .block_on(api::mkdirat(&cwd, "dir", FileMode::empty()))
      .unwrap()
      .unwrap();
    lio.block_on(api::unlinkat(&cwd, "f", UnlinkKind::File)).unwrap().unwrap();
    lio.block_on(api::renameat(&cwd, "a", &cwd, "b")).unwrap().unwrap();
    lio
      .block_on(api::linkat(&cwd, "a", &cwd, "b", LinkKind::Soft))
      .unwrap()
      .unwrap();
    lio.block_on(api::fstat(&fd)).unwrap().unwrap();
    lio.block_on(api::statat(&cwd, "a", true)).unwrap().unwrap();
    lio.block_on(api::readdir(&fd, ReadDirBuf::default())).unwrap().unwrap();
    let (rl_res, rl_buf) = lio
      .block_on(api::readlinkat(&cwd, "lnk", Vec::<u8>::with_capacity(8)))
      .unwrap();
    assert_eq!(rl_res.unwrap(), 3);
    assert_eq!(rl_buf, [POISON; 3]);
    let (cwd_res, cwd_buf) =
      lio.block_on(api::getcwd(Vec::<u8>::with_capacity(8))).unwrap();
    assert_eq!(cwd_res.unwrap(), 3);
    assert_eq!(cwd_buf.len(), 3);
    let pid =
      lio.block_on(api::spawn("/bin/true", ["true"], None)).unwrap().unwrap();
    assert_eq!(pid.as_raw(), 3);
  }

  #[test]
  fn vectored_rw_and_invalid_offsets_or_timestamps_or_nul_paths() {
    let backend = ScriptedBackend::auto(Ok(5));
    let lio = Lio::new_with_backend(Checked::new(backend.clone()), 8).unwrap();
    let fd = Handle::stdin();

    let bufs = (Vec::<u8>::with_capacity(3), Vec::<u8>::with_capacity(4));
    let (res, (b0, b1)) = lio.block_on(api::read(&fd, bufs)).unwrap();
    assert_eq!(res.unwrap(), 5);
    assert_eq!((b0.len(), b1.len()), (3, 2));

    let (bad_r, rbuf) = lio
      .block_on(api::read_at(&fd, Vec::<u8>::with_capacity(4), u64::MAX))
      .unwrap();
    assert_eq!(bad_r.unwrap_err().reason(), Some(Reason::OffsetOverflow));
    assert_eq!(rbuf.capacity(), 4);

    let bad_trunc = lio.block_on(api::ftruncate(&fd, u64::MAX)).unwrap();
    assert_eq!(bad_trunc.unwrap_err().reason(), Some(Reason::OffsetOverflow));

    let bad_time =
      FileTimeUpdate::At(FileTime { secs: 0, nanos: 1_000_000_000 });
    let t_err = lio
      .block_on(api::futimens(&fd, bad_time, FileTimeUpdate::Omit))
      .unwrap()
      .unwrap_err();
    assert_eq!(t_err.reason(), Some(Reason::InvalidTimestamp));

    let nul_err = lio
      .block_on(api::statat(&DirHandle::cwd(), "bad\0path", true))
      .unwrap()
      .unwrap_err();
    assert_eq!(nul_err.reason(), Some(Reason::InteriorNul));
  }

  #[test]
  fn accept_multi_rearms_on_cancelled_and_falls_back_when_unsupported() {
    let caps = Caps {
      flags: CapFlags::ACCEPT_MULTI | CapFlags::FIXED_FILES,
      fixed_files: 4,
      ..Caps::NONE
    };
    let backend = ScriptedBackend::new().with_caps(caps);
    let lio = Lio::new_with_backend(Checked::new(backend.clone()), 8).unwrap();
    let seen = Rc::new(RefCell::new(Vec::new()));
    let sink = seen.clone();
    let task = api::accept_multi(&Handle::stdin())
      .with_lio(&lio)
      .for_each(move |item| sink.borrow_mut().push(item));
    assert_eq!(backend.in_flight().len(), 1);
    let id0 = backend.in_flight()[0];
    backend.complete_with_flags(id0, Ok(2), CqeFlags::MORE, 0);
    backend.complete_with_flags(
      id0,
      Err(Error::cancelled()),
      CqeFlags::empty(),
      0,
    );
    lio.try_run().unwrap();
    assert_eq!(seen.borrow().len(), 1);
    assert!(seen.borrow()[0].as_ref().unwrap().is_fixed());
    assert_eq!(backend.in_flight().len(), 1);

    let id1 = backend.in_flight()[0];
    backend.complete_err(id1, Error::from_os(ErrorKind::Other, 5));
    lio.try_run().unwrap();
    assert_eq!(seen.borrow().len(), 2);
    assert!(seen.borrow()[1].is_err());
    seen.borrow_mut().clear();
    assert!(!task.cancel());

    let fb_backend = ScriptedBackend::new();
    let fb_lio =
      Lio::new_with_backend(Checked::new(fb_backend.clone()), 4).unwrap();
    let fb_seen = Rc::new(RefCell::new(Vec::new()));
    let fb_sink = fb_seen.clone();
    let _t = api::accept_multi(&Handle::stdin())
      .with_lio(&fb_lio)
      .for_each(move |item| fb_sink.borrow_mut().push(item));
    fb_backend.complete_err(OpId(0), Error::from_os(ErrorKind::Other, 5));
    fb_lio.try_run().unwrap();
    assert_eq!(fb_seen.borrow().len(), 1);
    assert!(fb_seen.borrow()[0].is_err());
  }

  #[test]
  fn unix_addr_decodes_unnamed_named_and_rejects_ip() {
    assert!(UnixAddr::from_net_addr(None).unwrap().is_unnamed());
    assert!(
      UnixAddr::from_net_addr(Some(NetAddr::unix(b"\0abstract").unwrap()))
        .unwrap()
        .is_unnamed()
    );
    let named =
      UnixAddr::from_net_addr(Some(NetAddr::unix(b"/tmp/s.sock\0").unwrap()))
        .unwrap();
    assert_eq!(named.as_bytes(), Some(&b"/tmp/s.sock"[..]));
    let ip: NetAddr = "127.0.0.1:80".parse::<SocketAddr>().unwrap().into();
    assert_eq!(
      UnixAddr::from_net_addr(Some(ip)).unwrap_err().kind(),
      ErrorKind::Unsupported
    );
  }
}
